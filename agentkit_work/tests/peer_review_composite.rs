//! Verification policies `PeerReview` and `Composite`: the strict verdict
//! format, the shape rules of a composite, how the runner resolves both inside
//! the attempt, and the `--items` wire form.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, Chunk, ExitCode, Llm};
use agentkit_work::{
    dispatch_with_io, parse_peer_verdict, recover_all, run_to_completion, AgentExecutor,
    AgentWorkPackage, AttemptVerification, CodingAgentExecutor, CompletionReason, ExecutorKind,
    LlmBuilder, PeerReviewRequest, PeerVerdict, ProjectStatus, RunStatus, RunnerConfig,
    VerificationPolicy, WorkBudget, WorkCliDeps, WorkError, WorkEvent, WorkItem, WorkItemKind,
    WorkItemStatus, WorkProject, WorkRun, WorkState, WorkStore, WorkSubmission, WorkToolCtx,
};
use serde_json::json;

// ------------------------------------------------------------------ helpers

fn tmp_dir(name: &str) -> std::path::PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_peer_review_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn project() -> WorkProject {
    WorkProject {
        id: "demo".into(),
        title: "Demo".into(),
        objective: "Test the verification policies.".into(),
        workspace: ".".into(),
        status: ProjectStatus::Active,
        created_at_ms: 0,
        budget: WorkBudget::default(),
        git_isolation: false,
    }
}

fn run() -> WorkRun {
    WorkRun {
        id: "R-1".into(),
        project_id: "demo".into(),
        status: RunStatus::Running,
        started_at_ms: 0,
        completed_at_ms: None,
        base_revision: None,
        base_branch: None,
        completion_reason: None,
    }
}

fn item(policy: VerificationPolicy) -> WorkItem {
    WorkItem {
        id: "W-1".into(),
        run_id: "R-1".into(),
        title: "Write the parser".into(),
        description: "Parse the config file.".into(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority: 5,
        seq: 1,
        required_role: None,
        dependencies: vec![],
        acceptance_criteria: vec!["Empty input yields an empty config.".into()],
        verification_policy: policy,
        verifies: None,
        claims_promoted: false,
        executor: ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: 3,
        updated_at_ms: 0,
    }
}

fn store_with(policy: VerificationPolicy) -> Arc<WorkStore> {
    let store = Arc::new(WorkStore::in_memory());
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store.submit(WorkEvent::RunStarted { run: run() }).unwrap();
    store
        .submit(WorkEvent::WorkItemCreated { item: item(policy) })
        .unwrap();
    store
}

fn cfg(workspace: &std::path::Path) -> RunnerConfig {
    RunnerConfig {
        agent_id: "worker-1".to_string(),
        lease_secs: 600,
        heartbeat_secs: 30,
        workspace: workspace.to_string_lossy().to_string(),
        graph: None,
    }
}

fn tests_pass() -> VerificationPolicy {
    VerificationPolicy::AutomatedTests {
        command: "cargo --version".to_string(),
    }
}

fn tests_fail() -> VerificationPolicy {
    VerificationPolicy::AutomatedTests {
        command: "cargo this-subcommand-does-not-exist-xyz".to_string(),
    }
}

/// Every attempt submits successfully; every peer review returns the next
/// scripted answer. Records what the author and the reviewer were given.
struct ReviewedExecutor {
    reviews: Mutex<VecDeque<Result<String, String>>>,
    review_prompts: Mutex<Vec<String>>,
    author_failures: Mutex<Vec<Vec<String>>>,
}

impl ReviewedExecutor {
    fn new(reviews: Vec<Result<&str, &str>>) -> Self {
        ReviewedExecutor {
            reviews: Mutex::new(
                reviews
                    .into_iter()
                    .map(|r| r.map(str::to_string).map_err(str::to_string))
                    .collect(),
            ),
            review_prompts: Mutex::new(Vec::new()),
            author_failures: Mutex::new(Vec::new()),
        }
    }

    fn review_count(&self) -> usize {
        self.review_prompts.lock().unwrap().len()
    }
}

impl AgentExecutor for ReviewedExecutor {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.author_failures.lock().unwrap().push(
            pkg.previous_failures
                .iter()
                .map(|f| f.message.clone())
                .collect(),
        );
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Parser written, empty input handled.".to_string(),
            criteria: vec![],
        });
        Ok("done".to_string())
    }

    fn peer_review(
        &self,
        req: &PeerReviewRequest,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.review_prompts.lock().unwrap().push(req.prompt.clone());
        self.reviews
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(String::new()))
    }
}

/// An executor that keeps the refusing default of `peer_review`.
struct NoReviewer;

impl AgentExecutor for NoReviewer {
    fn execute(
        &self,
        _pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "done".to_string(),
            criteria: vec![],
        });
        Ok("done".to_string())
    }
}

fn run_once(store: &Arc<WorkStore>, executor: &dyn AgentExecutor, ws: &std::path::Path) {
    run_to_completion(store, "R-1", executor, &cfg(ws), &new_cancel(), &mut |_| {}).unwrap();
}

// ------------------------------------------------------------ verdict format

#[test]
fn verdict_approved_on_the_last_line_carries_the_text_above_as_reason() {
    let verdict = parse_peer_verdict("Criterion 1 met: test covers it.\n\nVERDICT: APPROVED\n\n");
    assert_eq!(
        verdict,
        PeerVerdict::Approved {
            reason: Some("Criterion 1 met: test covers it.".to_string())
        }
    );
}

#[test]
fn verdict_approved_without_text_has_no_reason() {
    assert_eq!(
        parse_peer_verdict("  VERDICT: APPROVED  "),
        PeerVerdict::Approved { reason: None }
    );
}

#[test]
fn verdict_rejected_carries_the_text_above_as_reason() {
    let verdict = parse_peer_verdict("Empty input panics.\nVERDICT: REJECTED");
    assert_eq!(
        verdict,
        PeerVerdict::Rejected {
            reason: "Empty input panics.".to_string()
        }
    );
}

#[test]
fn verdict_rejected_without_text_gets_a_fixed_reason() {
    let PeerVerdict::Rejected { reason } = parse_peer_verdict("VERDICT: REJECTED") else {
        panic!("expected a rejection");
    };
    assert!(reason.contains("without a reason"), "{reason}");
}

#[test]
fn every_other_answer_shape_is_a_rejection() {
    for answer in [
        "",
        "Looks good to me.",
        "VERDICT: APPROVED\nOne more remark after the verdict.",
        "VERDICT: REJECTED\nVERDICT: APPROVED",
        "**VERDICT: APPROVED**",
        "verdict: approved",
        "VERDICT: APPROVED.",
        "(max_steps erreicht)",
        "(keine Antwort)",
    ] {
        let verdict = parse_peer_verdict(answer);
        let PeerVerdict::Rejected { reason } = &verdict else {
            panic!("answer {answer:?} must be rejected, got {verdict:?}");
        };
        assert!(reason.contains("no valid verdict"), "{answer:?}: {reason}");
    }
}

// ------------------------------------------------------------ policy shape

#[test]
fn new_policies_serialize_in_the_journal_form_and_old_forms_still_load() {
    let composite =
        VerificationPolicy::Composite(vec![tests_pass(), VerificationPolicy::PeerReview]);
    let value = serde_json::to_value(&composite).unwrap();
    assert_eq!(
        value,
        json!({"composite": [{"automated_tests": {"command": "cargo --version"}}, "peer_review"]})
    );
    assert_eq!(
        serde_json::from_value::<VerificationPolicy>(value).unwrap(),
        composite
    );
    assert_eq!(
        serde_json::to_value(VerificationPolicy::PeerReview).unwrap(),
        json!("peer_review")
    );
    for (old, expected) in [
        (json!("none"), VerificationPolicy::None),
        (json!("human_approval"), VerificationPolicy::HumanApproval),
        (
            json!("independent_agent"),
            VerificationPolicy::IndependentAgent,
        ),
        (
            json!({"automated_tests": {"command": "cargo --version"}}),
            tests_pass(),
        ),
    ] {
        assert_eq!(
            serde_json::from_value::<VerificationPolicy>(old).unwrap(),
            expected
        );
    }
}

#[test]
fn composite_accepts_only_synchronous_checks_without_nesting() {
    assert!(
        VerificationPolicy::Composite(vec![tests_pass(), VerificationPolicy::PeerReview])
            .validate()
            .is_ok()
    );
    for bad in [
        VerificationPolicy::Composite(vec![]),
        VerificationPolicy::Composite(vec![tests_pass(), VerificationPolicy::HumanApproval]),
        VerificationPolicy::Composite(vec![VerificationPolicy::IndependentAgent]),
        VerificationPolicy::Composite(vec![VerificationPolicy::None]),
        VerificationPolicy::Composite(vec![VerificationPolicy::Composite(vec![tests_pass()])]),
    ] {
        assert!(bad.validate().is_err(), "{bad:?} must be rejected");
    }
}

#[test]
fn the_journal_refuses_an_item_with_an_invalid_composite() {
    let mut state = WorkState::default();
    state
        .apply(&WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    state.apply(&WorkEvent::RunStarted { run: run() }).unwrap();
    let r = state.apply(&WorkEvent::WorkItemCreated {
        item: item(VerificationPolicy::Composite(vec![
            VerificationPolicy::HumanApproval,
        ])),
    });
    assert!(matches!(r, Err(WorkError::Invalid(_))), "{r:?}");
    assert!(state.items.is_empty());
}

// ------------------------------------------------------------ peer review run

#[test]
fn approved_peer_review_completes_the_item_and_records_the_reason() {
    let ws = tmp_dir("peer_ok");
    let store = store_with(VerificationPolicy::PeerReview);
    let executor = ReviewedExecutor::new(vec![Ok("Empty input is handled.\nVERDICT: APPROVED")]);

    run_once(&store, &executor, &ws);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(
        state.attempts["A-1"].verification,
        Some(AttemptVerification::Approved {
            by: "peer_review".to_string(),
            reason: Some("Empty input is handled.".to_string()),
        })
    );
    let prompts = executor.review_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    assert!(
        prompt.contains("Empty input yields an empty config."),
        "{prompt}"
    );
    assert!(
        prompt.contains("Parser written, empty input handled."),
        "{prompt}"
    );
    assert!(prompt.contains("VERDICT: APPROVED"), "{prompt}");
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn rejected_peer_review_retries_the_item_with_the_reason_as_feedback() {
    let ws = tmp_dir("peer_reject");
    let store = store_with(VerificationPolicy::PeerReview);
    let executor = ReviewedExecutor::new(vec![
        Ok("Empty input panics.\nVERDICT: REJECTED"),
        Ok("VERDICT: APPROVED"),
    ]);

    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    let it = &state.items["W-1"];
    assert_eq!(it.status, WorkItemStatus::Completed);
    assert_eq!(
        it.attempt_count, 1,
        "the rejection counted as one failed attempt"
    );
    assert_eq!(
        state.attempts["A-1"].verification,
        Some(AttemptVerification::Rejected {
            by: "peer_review".to_string(),
            reason: "Empty input panics.".to_string(),
        })
    );
    let failures = executor.author_failures.lock().unwrap();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[1], vec!["Empty input panics.".to_string()]);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn unparseable_peer_answer_rejects_the_attempt() {
    let ws = tmp_dir("peer_unclear");
    let store = store_with(VerificationPolicy::PeerReview);
    let executor = ReviewedExecutor::new(vec![Ok("Looks fine overall."), Ok("VERDICT: APPROVED")]);

    run_once(&store, &executor, &ws);

    let state = store.snapshot();
    assert!(matches!(
        &state.attempts["A-1"].verification,
        Some(AttemptVerification::Rejected { by, reason })
            if by == "peer_review" && reason.contains("no valid verdict")
    ));
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(state.items["W-1"].attempt_count, 1);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn stopped_peer_review_costs_no_attempt_and_recovery_releases_the_item() {
    let ws = tmp_dir("peer_cancel");
    let store = store_with(VerificationPolicy::PeerReview);
    let executor = ReviewedExecutor::new(vec![Ok("(abgebrochen)")]);

    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::Canceled);
    let state = store.snapshot();
    assert_eq!(
        state.items["W-1"].status,
        WorkItemStatus::AwaitingVerification
    );
    assert_eq!(state.items["W-1"].attempt_count, 0);
    assert_eq!(state.attempts["A-1"].verification, None);

    let report = recover_all(&store, agentkit_work::now_ms()).unwrap();
    assert_eq!(report.released_items, vec!["W-1".to_string()]);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Pending);
    assert_eq!(state.items["W-1"].attempt_count, 0);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn executor_without_a_reviewer_stops_the_run_instead_of_passing_the_item() {
    let ws = tmp_dir("peer_unsupported");
    let store = store_with(VerificationPolicy::PeerReview);

    let r = run_to_completion(
        &store,
        "R-1",
        &NoReviewer,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    );

    let Err(err) = r else {
        panic!("a peer review that cannot run must stop the run");
    };
    assert!(
        err.to_string().contains("cannot run a peer review"),
        "{err}"
    );
    let state = store.snapshot();
    assert_eq!(
        state.items["W-1"].status,
        WorkItemStatus::AwaitingVerification
    );
    assert_eq!(state.items["W-1"].attempt_count, 0);
    std::fs::remove_dir_all(&ws).ok();
}

// ------------------------------------------------------------ composite run

#[test]
fn composite_completes_only_after_every_check_passed() {
    let ws = tmp_dir("composite_ok");
    let store = store_with(VerificationPolicy::Composite(vec![
        tests_pass(),
        VerificationPolicy::PeerReview,
    ]));
    let executor = ReviewedExecutor::new(vec![Ok("All criteria met.\nVERDICT: APPROVED")]);

    run_once(&store, &executor, &ws);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(
        state.attempts["A-1"].verification,
        Some(AttemptVerification::Approved {
            by: "composite".to_string(),
            reason: Some("automated_tests: passed\npeer_review: All criteria met.".to_string()),
        })
    );
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn composite_with_one_check_is_still_approved_as_composite() {
    let ws = tmp_dir("composite_single");
    let store = store_with(VerificationPolicy::Composite(vec![tests_pass()]));
    let executor = ReviewedExecutor::new(vec![]);

    run_once(&store, &executor, &ws);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(
        state.attempts["A-1"].verification,
        Some(AttemptVerification::Approved {
            by: "composite".to_string(),
            reason: Some("automated_tests: passed".to_string()),
        })
    );
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn composite_stops_at_the_first_rejection_and_skips_later_checks() {
    let ws = tmp_dir("composite_tests_fail");
    let mut it = item(VerificationPolicy::Composite(vec![
        tests_fail(),
        VerificationPolicy::PeerReview,
    ]));
    it.max_attempts = 1;
    let store = Arc::new(WorkStore::in_memory());
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store.submit(WorkEvent::RunStarted { run: run() }).unwrap();
    store
        .submit(WorkEvent::WorkItemCreated { item: it })
        .unwrap();
    let executor = ReviewedExecutor::new(vec![Ok("VERDICT: APPROVED")]);

    run_once(&store, &executor, &ws);

    assert_eq!(executor.review_count(), 0, "the peer review never ran");
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
    assert!(matches!(
        &state.attempts["A-1"].verification,
        Some(AttemptVerification::Rejected { by, .. }) if by == "automated_tests"
    ));
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn composite_rejected_by_the_peer_after_passing_tests_names_the_peer() {
    let ws = tmp_dir("composite_peer_reject");
    let store = store_with(VerificationPolicy::Composite(vec![
        tests_pass(),
        VerificationPolicy::PeerReview,
    ]));
    let executor = ReviewedExecutor::new(vec![
        Ok("Criterion not covered.\nVERDICT: REJECTED"),
        Ok("VERDICT: APPROVED"),
    ]);

    run_once(&store, &executor, &ws);

    let state = store.snapshot();
    assert_eq!(
        state.attempts["A-1"].verification,
        Some(AttemptVerification::Rejected {
            by: "peer_review".to_string(),
            reason: "Criterion not covered.".to_string(),
        })
    );
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(state.items["W-1"].attempt_count, 1);
    std::fs::remove_dir_all(&ws).ok();
}

// ------------------------------------------------ real agent as peer reviewer

/// The reviewer built by `CodingAgentExecutor` cannot write: its attempt to
/// create a file is blocked, and the approving verdict still completes the
/// item.
#[test]
fn coding_agent_peer_reviewer_is_read_only() {
    let ws = tmp_dir("peer_e2e");
    let store = store_with(VerificationPolicy::PeerReview);
    let llm = Arc::new(FakeLlm::new(vec![
        // Author, step 1: submit.
        vec![Chunk::tool(
            0,
            "a1",
            "work_submit",
            &json!({"summary": "Parser written.", "criteria": []}).to_string(),
        )],
        // Author, step 2: final answer.
        vec![Chunk::text("Done.")],
        // Reviewer, step 1: tries to write a file.
        vec![Chunk::tool(
            0,
            "r1",
            "write_file",
            &json!({"path": "reviewer_was_here.txt", "content": "x"}).to_string(),
        )],
        // Reviewer, step 2: verdict.
        vec![Chunk::text(
            "The parser handles empty input.\nVERDICT: APPROVED",
        )],
    ]));
    let executor = CodingAgentExecutor {
        llm,
        approve: Arc::new(|_: &str| true),
        extra_tools: None,
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::RunStrategy::default(),
    };

    run_once(&store, &executor, &ws);

    assert!(
        !ws.join("reviewer_was_here.txt").exists(),
        "the peer reviewer must not write"
    );
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert!(matches!(
        &state.attempts["A-1"].verification,
        Some(AttemptVerification::Approved { by, .. }) if by == "peer_review"
    ));
    std::fs::remove_dir_all(&ws).ok();
}

// ------------------------------------------------------------ --items file

fn deps() -> WorkCliDeps<'static> {
    let llm: Arc<dyn Llm> = Arc::new(FakeLlm::new(vec![]));
    let f: &'static LlmBuilder<'static> =
        Box::leak(Box::new(move |_p: &str, _demo: bool| Ok(llm.clone())));
    WorkCliDeps {
        llm: f,
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel: new_cancel(),
        graph: None,
        build_executor: None,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        trace: None,
    }
}

fn run_cli(argv: &[&str]) -> (ExitCode, String, String) {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = dispatch_with_io(&argv, deps(), &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn create_with_items(name: &str, items: serde_json::Value) -> (ExitCode, String, String) {
    let ws = tmp_dir(name);
    let items_file = ws.join("items.json");
    std::fs::write(&items_file, items.to_string()).unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let file_str = items_file.to_string_lossy().to_string();
    run_cli(&[
        "create",
        "--title",
        name,
        "--objective",
        "goal",
        "-w",
        &ws_str,
        "--items",
        &file_str,
    ])
}

#[test]
fn items_file_accepts_peer_review_and_composite() {
    let ws = tmp_dir("items_ok_ws");
    let items_file = ws.join("items.json");
    std::fs::write(
        &items_file,
        json!([
            {"title": "A", "description": "a", "kind": "implementation",
             "verification": "peer_review"},
            {"title": "B", "description": "b", "kind": "implementation",
             "verification": {"composite": [{"automated_tests": "cargo test"}, "peer_review"]}}
        ])
        .to_string(),
    )
    .unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let file_str = items_file.to_string_lossy().to_string();
    let (code, out, err) = run_cli(&[
        "create",
        "--title",
        "Reviewed",
        "--objective",
        "goal",
        "-w",
        &ws_str,
        "--items",
        &file_str,
    ]);
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();

    let store = WorkStore::open(ws.join(".agentkit").join("work").join(&project_id)).unwrap();
    let state = store.snapshot();
    assert_eq!(
        state.items["W-1"].verification_policy,
        VerificationPolicy::PeerReview
    );
    assert_eq!(
        state.items["W-2"].verification_policy,
        VerificationPolicy::Composite(vec![
            VerificationPolicy::AutomatedTests {
                command: "cargo test".to_string()
            },
            VerificationPolicy::PeerReview,
        ])
    );
    drop(store);

    let (code, out, err) = run_cli(&["items", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert!(out.contains("peer_review"), "{out}");
    assert!(
        out.contains("composite(automated_tests(cargo test), peer_review)"),
        "{out}"
    );
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn items_file_rejects_a_gate_inside_a_composite() {
    let (code, _out, err) = create_with_items(
        "items_gate",
        json!([{"title": "A", "description": "a", "kind": "implementation",
                "verification": {"composite": ["peer_review", "human_approval"]}}]),
    );
    assert_ne!(code, ExitCode::Success);
    assert!(
        err.contains("only list automated_tests and peer_review"),
        "{err}"
    );
}

#[test]
fn items_file_rejects_a_nested_or_empty_composite() {
    let (code, _out, err) = create_with_items(
        "items_nested",
        json!([{"title": "A", "description": "a", "kind": "implementation",
                "verification": {"composite": [{"composite": ["peer_review"]}]}}]),
    );
    assert_ne!(code, ExitCode::Success);
    assert!(err.contains("cannot be nested"), "{err}");

    let (code, _out, err) = create_with_items(
        "items_empty",
        json!([{"title": "A", "description": "a", "kind": "implementation",
                "verification": {"composite": []}}]),
    );
    assert_ne!(code, ExitCode::Success);
    assert!(err.contains("at least one check"), "{err}");
}

// ------------------------------------------------------------ review fixes

/// A peer reviewer driven by a closure, for the cancel and event cases.
struct ScriptedReviewer<F: Fn(&mut dyn FnMut(&AgentEvent)) -> Result<String, String> + Sync> {
    review: F,
    reviews: AtomicUsize,
}

impl<F: Fn(&mut dyn FnMut(&AgentEvent)) -> Result<String, String> + Sync> AgentExecutor
    for ScriptedReviewer<F>
{
    fn execute(
        &self,
        _pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "done".to_string(),
            criteria: vec![],
        });
        Ok("done".to_string())
    }

    fn peer_review(
        &self,
        _req: &PeerReviewRequest,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.reviews.fetch_add(1, Ordering::SeqCst);
        (self.review)(on_event)
    }
}

/// The brief names the artifact below the attempt's artifact directory, where
/// `read_file` finds it from the workspace, not under the journal-relative
/// `artifacts/…` path.
#[test]
fn peer_review_brief_names_artifacts_where_the_workspace_reaches_them() {
    struct ArtifactAuthor {
        prompts: Mutex<Vec<String>>,
    }
    impl AgentExecutor for ArtifactAuthor {
        fn execute(
            &self,
            _pkg: &AgentWorkPackage,
            ctx: WorkToolCtx,
            store: Arc<WorkStore>,
            _on_event: &mut dyn FnMut(&AgentEvent),
        ) -> Result<String, String> {
            store
                .submit(WorkEvent::ArtifactCreated {
                    artifact: agentkit_work::WorkArtifact {
                        id: "AR-1".into(),
                        work_item_id: ctx.work_item_id.clone(),
                        attempt_id: ctx.attempt_id.clone(),
                        kind: agentkit_work::ArtifactKind::Analysis,
                        rel_path: format!(
                            "artifacts/{}/{}/notes.md",
                            ctx.work_item_id, ctx.attempt_id
                        ),
                        summary: "Design notes".into(),
                        created_at_ms: 0,
                        commit_id: None,
                    },
                })
                .unwrap();
            *ctx.submission.lock().unwrap() = Some(WorkSubmission {
                summary: "done".to_string(),
                criteria: vec![],
            });
            Ok("done".to_string())
        }
        fn peer_review(
            &self,
            req: &PeerReviewRequest,
            _on_event: &mut dyn FnMut(&AgentEvent),
        ) -> Result<String, String> {
            self.prompts.lock().unwrap().push(req.prompt.clone());
            Ok("VERDICT: APPROVED".to_string())
        }
    }

    let ws = tmp_dir("peer_artifact_path");
    let store = store_with(VerificationPolicy::PeerReview);
    let executor = ArtifactAuthor {
        prompts: Mutex::new(Vec::new()),
    };
    run_once(&store, &executor, &ws);

    let prompts = executor.prompts.lock().unwrap();
    let expected = ws
        .join(".agentkit")
        .join("work-artifacts")
        .join("W-1")
        .join("A-1")
        .join("notes.md")
        .to_string_lossy()
        .replace('\\', "/");
    assert!(
        prompts[0].contains(&format!("`{expected}`: Design notes")),
        "{}",
        prompts[0]
    );
    assert!(!prompts[0].contains("`artifacts/W-1"), "{}", prompts[0]);
    std::fs::remove_dir_all(&ws).ok();
}

/// A command inside a composite of an agent-added item needs the same
/// approval as a single `automated_tests`: refused, it does not run, and
/// neither does the rest of the composite.
#[test]
fn composite_command_of_an_agent_added_item_needs_approval() {
    struct AddingExecutor {
        reviews: AtomicUsize,
    }
    impl AgentExecutor for AddingExecutor {
        fn execute(
            &self,
            pkg: &AgentWorkPackage,
            ctx: WorkToolCtx,
            store: Arc<WorkStore>,
            _on_event: &mut dyn FnMut(&AgentEvent),
        ) -> Result<String, String> {
            if pkg.item.id == "W-1" {
                let mut added = item(VerificationPolicy::Composite(vec![
                    VerificationPolicy::AutomatedTests {
                        command: "cargo --version".to_string(),
                    },
                    VerificationPolicy::PeerReview,
                ]));
                added.id = "W-2".into();
                added.seq = 2;
                store
                    .submit(WorkEvent::WorkItemAddedByAgent {
                        item: added,
                        attempt: ctx.attempt_id.clone(),
                    })
                    .unwrap();
            }
            *ctx.submission.lock().unwrap() = Some(WorkSubmission {
                summary: "done".to_string(),
                criteria: vec![],
            });
            Ok("done".to_string())
        }
        // `approve_verify_command` keeps the refusing default.
        fn peer_review(
            &self,
            _req: &PeerReviewRequest,
            _on_event: &mut dyn FnMut(&AgentEvent),
        ) -> Result<String, String> {
            self.reviews.fetch_add(1, Ordering::SeqCst);
            Ok("VERDICT: APPROVED".to_string())
        }
    }

    let ws = tmp_dir("composite_approval");
    let store = store_with(VerificationPolicy::None);
    let executor = AddingExecutor {
        reviews: AtomicUsize::new(0),
    };
    run_once(&store, &executor, &ws);

    let state = store.snapshot();
    assert_eq!(state.items["W-2"].status, WorkItemStatus::Completed);
    let attempt = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-2")
        .unwrap();
    assert_eq!(attempt.verification, None);
    assert!(
        attempt
            .summary
            .as_deref()
            .is_some_and(|s| s.contains("cargo --version")),
        "{:?}",
        attempt.summary
    );
    assert_eq!(executor.reviews.load(Ordering::SeqCst), 0);
    std::fs::remove_dir_all(&ws).ok();
}

/// A stop during the provider's retry backoff ends the reviewer with
/// "(keine Antwort)", not with the cancel sentinel. The run's stop switch
/// decides: no attempt is used up.
#[test]
fn stop_during_review_without_cancel_sentinel_costs_no_attempt() {
    let ws = tmp_dir("peer_cancel_backoff");
    let store = store_with(VerificationPolicy::PeerReview);
    let cancel = new_cancel();
    let flag = cancel.clone();
    let executor = ScriptedReviewer {
        review: move |_: &mut dyn FnMut(&AgentEvent)| {
            flag.store(true, Ordering::SeqCst);
            Ok("(keine Antwort)".to_string())
        },
        reviews: AtomicUsize::new(0),
    };

    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::Canceled);
    let state = store.snapshot();
    assert_eq!(
        state.items["W-1"].status,
        WorkItemStatus::AwaitingVerification
    );
    assert_eq!(state.items["W-1"].attempt_count, 0);
    assert_eq!(state.attempts["A-1"].verification, None);
    std::fs::remove_dir_all(&ws).ok();
}

/// A reviewer whose model literally answers "(abgebrochen)" (a root FINAL
/// with that text, no stop) gave no verdict: a rejection, not a pause.
#[test]
fn literal_cancel_text_from_the_reviewer_is_a_rejection() {
    let ws = tmp_dir("peer_literal_cancel");
    let mut it = item(VerificationPolicy::PeerReview);
    it.max_attempts = 1;
    let store = Arc::new(WorkStore::in_memory());
    store
        .submit(WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    store.submit(WorkEvent::RunStarted { run: run() }).unwrap();
    store
        .submit(WorkEvent::WorkItemCreated { item: it })
        .unwrap();
    let executor = ScriptedReviewer {
        review: |on_event: &mut dyn FnMut(&AgentEvent)| {
            on_event(&AgentEvent::new(
                agentkit::FINAL,
                agentkit::EventData::Final("(abgebrochen)".to_string()),
            ));
            Ok("(abgebrochen)".to_string())
        },
        reviews: AtomicUsize::new(0),
    };

    run_once(&store, &executor, &ws);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
    assert!(matches!(
        &state.attempts["A-1"].verification,
        Some(AttemptVerification::Rejected { by, .. }) if by == "peer_review"
    ));
    std::fs::remove_dir_all(&ws).ok();
}

/// A stop during the first check of a composite keeps the next check from
/// starting.
#[test]
fn stop_inside_a_composite_skips_the_remaining_checks() {
    let ws = tmp_dir("composite_cancel");
    let store = store_with(VerificationPolicy::Composite(vec![
        VerificationPolicy::PeerReview,
        VerificationPolicy::PeerReview,
    ]));
    let cancel = new_cancel();
    let flag = cancel.clone();
    let executor = ScriptedReviewer {
        review: move |_: &mut dyn FnMut(&AgentEvent)| {
            flag.store(true, Ordering::SeqCst);
            Ok("Fine.\nVERDICT: APPROVED".to_string())
        },
        reviews: AtomicUsize::new(0),
    };

    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::Canceled);
    assert_eq!(executor.reviews.load(Ordering::SeqCst), 1);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].attempt_count, 0);
    assert_eq!(state.attempts["A-1"].verification, None);
    std::fs::remove_dir_all(&ws).ok();
}

/// The reviewer's events reach `on_progress` as `WorkProgress::Agent`,
/// marked with the source `peer-review`.
#[test]
fn reviewer_events_reach_progress_with_their_own_source() {
    let ws = tmp_dir("peer_events");
    let store = store_with(VerificationPolicy::PeerReview);
    let executor = ScriptedReviewer {
        review: |on_event: &mut dyn FnMut(&AgentEvent)| {
            on_event(&AgentEvent::new(
                agentkit::FINAL,
                agentkit::EventData::Final("VERDICT: APPROVED".to_string()),
            ));
            Ok("VERDICT: APPROVED".to_string())
        },
        reviews: AtomicUsize::new(0),
    };
    let mut sources = Vec::new();
    run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |p| {
            if let agentkit_work::WorkProgress::Agent { event, .. } = p {
                sources.push(event.source.clone());
            }
        },
    )
    .unwrap();

    assert_eq!(sources, vec!["peer-review".to_string()]);
    assert_eq!(
        store.snapshot().items["W-1"].status,
        WorkItemStatus::Completed
    );
    std::fs::remove_dir_all(&ws).ok();
}

/// Without Git isolation, an item whose synchronous check is running still
/// holds the workspace: no second writer starts beside it. A gate does not.
#[test]
fn running_synchronous_check_keeps_a_second_writer_out() {
    let budget = WorkBudget {
        max_parallel_agents: 2,
        ..WorkBudget::default()
    };
    let state_with = |policy: VerificationPolicy| {
        let store = store_with(policy);
        let mut second = item(VerificationPolicy::None);
        second.id = "W-2".into();
        second.seq = 2;
        store
            .submit(WorkEvent::WorkItemCreated { item: second })
            .unwrap();
        let mut state = (*store.snapshot()).clone();
        state.items.get_mut("W-1").unwrap().status = WorkItemStatus::AwaitingVerification;
        state
    };

    for policy in [
        tests_pass(),
        VerificationPolicy::PeerReview,
        VerificationPolicy::Composite(vec![tests_pass(), VerificationPolicy::PeerReview]),
    ] {
        let state = state_with(policy.clone());
        assert_ne!(
            agentkit_work::decide(&state, "R-1", &budget, 0, 0),
            agentkit_work::Decision::Run("W-2".into()),
            "{policy:?}"
        );
    }
    let state = state_with(VerificationPolicy::HumanApproval);
    assert_eq!(
        agentkit_work::decide(&state, "R-1", &budget, 0, 0),
        agentkit_work::Decision::Run("W-2".into())
    );
}

/// After a review that was interrupted, the next attempt gets a fresh
/// context key: the interrupted attempt has no failure record, so counting
/// failures would hand it the key of the reviewed attempt again.
#[test]
fn attempt_after_an_interrupted_review_gets_a_new_context_key() {
    let ws = tmp_dir("peer_ctx_key");
    let store = store_with(VerificationPolicy::PeerReview);
    let stopped = ReviewedExecutor::new(vec![Ok("(abgebrochen)")]);
    run_to_completion(
        &store,
        "R-1",
        &stopped,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();
    recover_all(&store, agentkit_work::now_ms()).unwrap();

    let keys: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = keys.clone();
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "a1",
            "work_submit",
            &json!({"summary": "Parser written.", "criteria": []}).to_string(),
        )],
        vec![Chunk::text("Done.")],
        vec![Chunk::text("Fine.\nVERDICT: APPROVED")],
    ]));
    let executor = CodingAgentExecutor {
        llm,
        approve: Arc::new(|_: &str| true),
        extra_tools: None,
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
        system_extra: None,
        agent_setup: Some(Arc::new(
            move |_: &mut agentkit::Agent,
                  _: &mut agentkit::ToolRegistry,
                  key: &str,
                  _: Arc<dyn Llm>| {
                seen.lock().unwrap().push(key.to_string());
            },
        )),
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::RunStrategy::default(),
    };
    run_once(&store, &executor, &ws);

    assert_eq!(*keys.lock().unwrap(), vec!["W-1-2".to_string()]);
    assert_eq!(
        store.snapshot().items["W-1"].status,
        WorkItemStatus::Completed
    );
    std::fs::remove_dir_all(&ws).ok();
}

/// An object that names two forms is an error, not a silent first match.
#[test]
fn items_file_rejects_a_verification_object_with_two_forms() {
    let (code, _out, err) = create_with_items(
        "verification_two_forms",
        json!([{"title": "A", "description": "a", "kind": "implementation",
                "verification": {"automated_tests": "cargo test",
                                 "composite": ["peer_review"]}}]),
    );
    assert_ne!(code, ExitCode::Success, "{err}");
}

/// #388: a stop during a running verification command ends the command, not
/// after its own end or its 300 s limit. The attempt costs nothing and gets
/// no verdict; the next run releases the item.
#[test]
fn stop_ends_a_running_verification_command_without_costing_an_attempt() {
    let ws = tmp_dir("command_cancel");
    let command = if cfg!(windows) {
        "ping -n 60 127.0.0.1"
    } else {
        "sleep 60"
    };
    let store = store_with(VerificationPolicy::AutomatedTests {
        command: command.to_string(),
    });
    let executor = ReviewedExecutor::new(vec![]);
    let cancel = new_cancel();
    let flag = cancel.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        flag.store(true, Ordering::SeqCst);
    });

    let started = std::time::Instant::now();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();
    stopper.join().unwrap();

    assert!(
        started.elapsed().as_secs() < 30,
        "the command ran on after the stop"
    );
    assert_eq!(outcome.reason, CompletionReason::Canceled);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].attempt_count, 0);
    assert_eq!(state.attempts["A-1"].verification, None);

    let report = recover_all(&store, agentkit_work::now_ms()).unwrap();
    assert_eq!(report.released_items, vec!["W-1".to_string()]);
    std::fs::remove_dir_all(&ws).ok();
}

/// One model call of a scripted agent run, with or without reported usage.
fn model_call(on_event: &mut dyn FnMut(&AgentEvent), tokens: Option<u64>) {
    use agentkit::EventData;
    on_event(&AgentEvent::new(
        agentkit::STEP,
        EventData::Step { step: 1 },
    ));
    if let Some(input_tokens) = tokens {
        on_event(&AgentEvent::new(
            agentkit::TOKEN_USAGE,
            EventData::TokenUsage(agentkit::Usage {
                input_tokens,
                ..Default::default()
            }),
        ));
    }
}

/// #417: the reviews' usage is added to the attempt's, whatever the verdict,
/// and survives a reload of the journal.
#[test]
fn the_usage_of_every_peer_review_counts() {
    let ws = tmp_dir("peer_usage");
    let dir = ws.join("journal");
    let policy = VerificationPolicy::Composite(vec![
        VerificationPolicy::PeerReview,
        VerificationPolicy::PeerReview,
    ]);
    let store = Arc::new(WorkStore::open(&dir).unwrap());
    for event in [
        WorkEvent::ProjectCreated { project: project() },
        WorkEvent::RunStarted { run: run() },
        WorkEvent::WorkItemCreated { item: item(policy) },
    ] {
        store.submit(event).unwrap();
    }
    let nr = AtomicUsize::new(0);
    let executor = ScriptedReviewer {
        review: |on_event: &mut dyn FnMut(&AgentEvent)| {
            // The second reviewer's provider reports no usage for one call.
            model_call(on_event, Some(1_500));
            if nr.fetch_add(1, Ordering::SeqCst) == 1 {
                model_call(on_event, None);
            }
            Ok("VERDICT: APPROVED".to_string())
        },
        reviews: AtomicUsize::new(0),
    };
    run_once(&store, &executor, &ws);

    let expected = agentkit_work::UsageTotals {
        tokens: 3_000,
        model_calls: 3,
        tool_calls: 0,
    };
    assert_eq!(store.snapshot().usage_totals(), expected);
    drop(store);
    let reloaded = WorkStore::open(&dir).unwrap();
    assert_eq!(reloaded.snapshot().usage_totals(), expected);
    std::fs::remove_dir_all(&ws).ok();
}

/// A review that uses up the budget pauses the run before the next attempt,
/// also when it was rejected.
#[test]
fn a_peer_review_can_use_up_the_budget() {
    let ws = tmp_dir("peer_budget");
    let store = store_with(VerificationPolicy::PeerReview);
    let budget = WorkBudget {
        max_model_calls: Some(1),
        ..Default::default()
    };
    store
        .submit(WorkEvent::BudgetUpdated { budget, at_ms: 0 })
        .unwrap();
    let executor = ScriptedReviewer {
        review: |on_event: &mut dyn FnMut(&AgentEvent)| {
            model_call(on_event, None);
            Ok("VERDICT: REJECTED".to_string())
        },
        reviews: AtomicUsize::new(0),
    };
    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::BudgetExceeded);
    assert_eq!(executor.reviews.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(&ws).ok();
}
