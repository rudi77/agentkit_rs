//! Backoff between the automatic retries of a failed item
//! (`WorkBudget::retry_backoff_secs`, `agentkit work budget --retry-backoff`).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, ExitCode, Llm};
use agentkit_work::scheduler::{next_retry_due_ms, retry_delay_ms, retry_due_ms};
use agentkit_work::{
    decide, dispatch_with_io, run_to_completion, AgentExecutor, AgentWorkPackage, AttemptStatus,
    CompletionReason, Decision, ExecutorKind, LlmBuilder, ProjectStatus, RunStatus, RunnerConfig,
    VerificationPolicy, WorkBudget, WorkCliDeps, WorkEvent, WorkItem, WorkItemKind, WorkItemStatus,
    WorkProgress, WorkProject, WorkRun, WorkState, WorkStore, WorkSubmission, WorkToolCtx,
    HUMAN_BY,
};
use serde_json::{json, Value};

fn tmp_dir(name: &str) -> std::path::PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_retry_backoff_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn backoff(secs: u64) -> WorkBudget {
    WorkBudget {
        retry_backoff_secs: secs,
        ..WorkBudget::default()
    }
}

fn project(budget: WorkBudget) -> WorkProject {
    WorkProject {
        id: "demo".into(),
        title: "Demo".into(),
        objective: "Test".into(),
        workspace: ".".into(),
        status: ProjectStatus::Active,
        created_at_ms: 0,
        budget,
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

fn item(id: &str, seq: u64, priority: u8) -> WorkItem {
    WorkItem {
        id: id.into(),
        run_id: "R-1".into(),
        title: format!("Item {id}"),
        description: "description".into(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority,
        seq,
        required_role: None,
        dependencies: vec![],
        acceptance_criteria: vec![],
        verification_policy: VerificationPolicy::None,
        verifies: None,
        claims_promoted: false,
        executor: ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: 3,
        updated_at_ms: 0,
    }
}

fn apply_all(state: &mut WorkState, events: Vec<WorkEvent>) {
    for event in events {
        state.apply(&event).unwrap();
    }
}

fn base_state(budget: WorkBudget, items: Vec<WorkItem>) -> WorkState {
    let mut state = WorkState::default();
    apply_all(
        &mut state,
        vec![
            WorkEvent::ProjectCreated {
                project: project(budget),
            },
            WorkEvent::RunStarted { run: run() },
        ],
    );
    for item in items {
        state.apply(&WorkEvent::WorkItemCreated { item }).unwrap();
    }
    state
}

/// One attempt of `item` that ends at `finished_ms` with `status`; a
/// `Failed` attempt is counted and released for a retry, as the runner does.
fn attempt(state: &mut WorkState, item: &str, attempt: &str, status: AttemptStatus, end: u64) {
    apply_all(
        state,
        vec![
            WorkEvent::WorkItemClaimed {
                item: item.into(),
                agent: "worker-1".into(),
                attempt: attempt.into(),
                lease_expires_ms: u64::MAX,
                at_ms: end,
            },
            WorkEvent::AttemptFinished {
                attempt: attempt.into(),
                status,
                summary: None,
                failure: None,
                steps: 1,
                tool_calls: 0,
                at_ms: end,
            },
        ],
    );
    if status == AttemptStatus::Failed {
        apply_all(
            state,
            vec![
                WorkEvent::WorkItemFailed {
                    item: item.into(),
                    attempt: attempt.into(),
                    at_ms: end,
                },
                WorkEvent::WorkItemReleased {
                    item: item.into(),
                    reason: "retry".into(),
                    at_ms: end,
                },
            ],
        );
    }
}

#[test]
fn delay_doubles_per_failed_attempt_and_stops_at_the_cap() {
    assert_eq!(retry_delay_ms(0, 3), 0, "no backoff configured");
    assert_eq!(retry_delay_ms(10, 0), 0, "no failed attempt yet");
    assert_eq!(retry_delay_ms(10, 1), 10_000);
    assert_eq!(retry_delay_ms(10, 2), 20_000);
    assert_eq!(retry_delay_ms(10, 3), 40_000);
    assert_eq!(retry_delay_ms(10, 10), 3_600_000, "capped at one hour");
    assert_eq!(retry_delay_ms(3600, 1), 3_600_000);
    assert_eq!(retry_delay_ms(u64::MAX, u32::MAX), 3_600_000, "no overflow");
}

#[test]
fn failed_item_waits_until_due_then_runs() {
    let mut state = base_state(backoff(10), vec![item("W-1", 1, 5)]);
    attempt(&mut state, "W-1", "A-1", AttemptStatus::Failed, 1_000);
    let budget = backoff(10);

    assert_eq!(
        decide(&state, "R-1", &budget, 0, 5_000),
        Decision::RetryBackoff {
            items: vec!["W-1".into()],
            until_ms: 11_000,
        }
    );
    assert_eq!(
        next_retry_due_ms(&state, "R-1", &budget, 5_000),
        Some(11_000)
    );
    assert_eq!(
        decide(&state, "R-1", &budget, 0, 11_000),
        Decision::Run("W-1".into())
    );
    assert_eq!(next_retry_due_ms(&state, "R-1", &budget, 11_000), None);

    // The second failure doubles the wait.
    attempt(&mut state, "W-1", "A-2", AttemptStatus::Failed, 20_000);
    assert_eq!(
        decide(&state, "R-1", &budget, 0, 20_000),
        Decision::RetryBackoff {
            items: vec!["W-1".into()],
            until_ms: 40_000,
        }
    );
}

#[test]
fn without_backoff_a_failed_item_is_retried_at_once() {
    let mut state = base_state(WorkBudget::default(), vec![item("W-1", 1, 5)]);
    attempt(&mut state, "W-1", "A-1", AttemptStatus::Failed, 1_000);
    assert_eq!(
        decide(&state, "R-1", &WorkBudget::default(), 0, 1_000),
        Decision::Run("W-1".into())
    );
    assert_eq!(
        retry_due_ms(&state, &state.items["W-1"], &WorkBudget::default()),
        None
    );
}

#[test]
fn waiting_item_does_not_hold_back_other_ready_items() {
    // W-1 has the higher priority and would win without its backoff.
    let mut state = base_state(backoff(10), vec![item("W-1", 1, 9), item("W-2", 2, 1)]);
    attempt(&mut state, "W-1", "A-1", AttemptStatus::Failed, 1_000);
    assert_eq!(
        decide(&state, "R-1", &backoff(10), 0, 2_000),
        Decision::Run("W-2".into())
    );
}

#[test]
fn waiting_item_with_another_running_is_at_capacity() {
    let mut state = base_state(backoff(10), vec![item("W-1", 1, 9), item("W-2", 2, 1)]);
    attempt(&mut state, "W-1", "A-1", AttemptStatus::Failed, 1_000);
    state
        .apply(&WorkEvent::WorkItemClaimed {
            item: "W-2".into(),
            agent: "worker-1".into(),
            attempt: "A-2".into(),
            lease_expires_ms: u64::MAX,
            at_ms: 2_000,
        })
        .unwrap();
    let budget = WorkBudget {
        max_parallel_agents: 2,
        ..backoff(10)
    };
    assert_eq!(
        decide(&state, "R-1", &budget, 0, 2_000),
        Decision::AtCapacity
    );
    assert_eq!(
        next_retry_due_ms(&state, "R-1", &budget, 2_000),
        Some(11_000)
    );
}

#[test]
fn interrupted_latest_attempt_does_not_wait() {
    let mut state = base_state(backoff(10), vec![item("W-1", 1, 5)]);
    attempt(&mut state, "W-1", "A-1", AttemptStatus::Failed, 1_000);
    // The retry ran after its wait and was interrupted: no new wait.
    attempt(&mut state, "W-1", "A-2", AttemptStatus::Interrupted, 12_000);
    state
        .apply(&WorkEvent::WorkItemReleased {
            item: "W-1".into(),
            reason: "interrupted".into(),
            at_ms: 12_000,
        })
        .unwrap();
    assert_eq!(
        decide(&state, "R-1", &backoff(10), 0, 12_000),
        Decision::Run("W-1".into())
    );
}

#[test]
fn rejected_verification_waits_from_the_end_of_the_attempt() {
    let mut state = base_state(backoff(10), vec![item("W-1", 1, 5)]);
    attempt(&mut state, "W-1", "A-1", AttemptStatus::Succeeded, 1_000);
    apply_all(
        &mut state,
        vec![
            WorkEvent::WorkItemSubmittedForVerification {
                item: "W-1".into(),
                attempt: "A-1".into(),
                at_ms: 1_000,
            },
            WorkEvent::VerificationRejected {
                item: "W-1".into(),
                attempt: "A-1".into(),
                by: HUMAN_BY.into(),
                reason: "not good".into(),
                at_ms: 2_000,
            },
            WorkEvent::WorkItemFailed {
                item: "W-1".into(),
                attempt: "A-1".into(),
                at_ms: 2_000,
            },
            WorkEvent::WorkItemReleased {
                item: "W-1".into(),
                reason: "rejected".into(),
                at_ms: 2_000,
            },
        ],
    );
    let budget = backoff(10);
    assert_eq!(
        retry_due_ms(&state, &state.items["W-1"], &budget),
        Some(11_000)
    );
    // A human who rejects long after the attempt ended gets the retry at once.
    assert_eq!(
        decide(&state, "R-1", &budget, 0, 60_000),
        Decision::Run("W-1".into())
    );
}

#[test]
fn a_waiting_planner_holds_the_items_it_added() {
    // Without human approval, too: the planner's retry would come first and
    // run exclusively, so its items must not run on the failed plan.
    let budget = WorkBudget {
        max_parallel_agents: 2,
        ..backoff(10)
    };
    let planner = WorkItem {
        kind: WorkItemKind::Planning,
        ..item("W-1", 1, 5)
    };
    let mut state = base_state(budget.clone(), vec![planner]);
    apply_all(
        &mut state,
        vec![
            WorkEvent::WorkItemClaimed {
                item: "W-1".into(),
                agent: "worker-1".into(),
                attempt: "A-1".into(),
                lease_expires_ms: u64::MAX,
                at_ms: 500,
            },
            WorkEvent::WorkItemAddedByAgent {
                item: item("W-2", 2, 5),
                attempt: "A-1".into(),
            },
            WorkEvent::AttemptFinished {
                attempt: "A-1".into(),
                status: AttemptStatus::Failed,
                summary: None,
                failure: None,
                steps: 1,
                tool_calls: 0,
                at_ms: 1_000,
            },
            WorkEvent::WorkItemFailed {
                item: "W-1".into(),
                attempt: "A-1".into(),
                at_ms: 1_000,
            },
            WorkEvent::WorkItemReleased {
                item: "W-1".into(),
                reason: "retry".into(),
                at_ms: 1_000,
            },
        ],
    );
    assert_eq!(
        decide(&state, "R-1", &budget, 0, 5_000),
        Decision::RetryBackoff {
            items: vec!["W-1".into()],
            until_ms: 11_000
        }
    );
    assert_eq!(
        decide(&state, "R-1", &budget, 0, 11_000),
        Decision::Run("W-1".into())
    );
}

#[test]
fn a_pending_approval_pauses_instead_of_waiting_out_a_backoff() {
    // `work approve` needs the project lock, which a waiting run would hold.
    let budget = backoff(10);
    let mut state = base_state(
        budget.clone(),
        vec![
            WorkItem {
                verification_policy: VerificationPolicy::HumanApproval,
                ..item("W-1", 1, 5)
            },
            item("W-2", 2, 5),
        ],
    );
    attempt(&mut state, "W-1", "A-1", AttemptStatus::Succeeded, 500);
    apply_all(
        &mut state,
        vec![WorkEvent::WorkItemSubmittedForVerification {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 500,
        }],
    );
    attempt(&mut state, "W-2", "A-2", AttemptStatus::Failed, 1_000);
    assert_eq!(
        decide(&state, "R-1", &budget, 0, 2_000),
        Decision::AwaitingVerification(vec!["W-1".into()])
    );
}

#[test]
fn budget_without_the_field_loads_with_no_backoff() {
    let old: WorkBudget = serde_json::from_value(json!({
        "max_wall_time_secs": null,
        "max_work_items": null,
        "max_attempts_per_item": 3,
        "max_steps_per_attempt": 40,
        "max_parallel_agents": 1
    }))
    .unwrap();
    assert_eq!(old.retry_backoff_secs, 0);
    assert_eq!(old, WorkBudget::default());
}

/// Fails the first `failures` calls, then submits a result. Records the order
/// of the item IDs it was called with.
struct FlakyExecutor {
    failures: usize,
    calls: AtomicUsize,
    order: std::sync::Mutex<Vec<String>>,
}

impl FlakyExecutor {
    fn new(failures: usize) -> Self {
        FlakyExecutor {
            failures,
            calls: AtomicUsize::new(0),
            order: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl AgentExecutor for FlakyExecutor {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.order.lock().unwrap().push(pkg.item.id.clone());
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n < self.failures {
            return Err("boom".to_string());
        }
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "done".to_string(),
            criteria: vec![],
        });
        Ok("done".to_string())
    }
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

fn store_with(budget: WorkBudget, items: Vec<WorkItem>) -> Arc<WorkStore> {
    let store = Arc::new(WorkStore::in_memory());
    store
        .submit(WorkEvent::ProjectCreated {
            project: project(budget),
        })
        .unwrap();
    store.submit(WorkEvent::RunStarted { run: run() }).unwrap();
    for item in items {
        store.submit(WorkEvent::WorkItemCreated { item }).unwrap();
    }
    store
}

#[test]
fn runner_waits_out_the_backoff_before_the_retry() {
    let ws = tmp_dir("runner_wait");
    let store = store_with(backoff(1), vec![item("W-1", 1, 5)]);
    let executor = FlakyExecutor::new(1);
    let mut notes = Vec::new();
    let started = Instant::now();
    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |p| {
            if let WorkProgress::Note(n) = p {
                notes.push(n);
            }
        },
    )
    .unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert!(
        started.elapsed().as_millis() >= 900,
        "the retry started before its backoff was over: {:?}",
        started.elapsed()
    );
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    let first_end = state.attempts["A-1"].finished_at_ms.unwrap();
    let second_start = state.attempts["A-2"].started_at_ms;
    assert!(
        second_start >= first_end + 1_000,
        "A-2 started {second_start}, A-1 ended {first_end}"
    );
    assert_eq!(
        notes
            .iter()
            .filter(|n| n.starts_with("retry backoff: W-1 waiting"))
            .count(),
        1,
        "one note per wait: {notes:?}"
    );
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn runner_runs_other_items_while_one_waits() {
    let ws = tmp_dir("runner_other");
    // W-1 has the higher priority; without backoff its retry would come
    // before W-2.
    let store = store_with(backoff(1), vec![item("W-1", 1, 9), item("W-2", 2, 1)]);
    let executor = FlakyExecutor::new(1);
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
    assert_eq!(
        *executor.order.lock().unwrap(),
        vec!["W-1".to_string(), "W-2".to_string(), "W-1".to_string()]
    );
    std::fs::remove_dir_all(&ws).ok();
}

/// W-1 fails at once, W-2 runs long. W-1's retry must take the free worker
/// slot once its backoff is over, not only when W-2 ends.
struct SlowSecond {
    calls: AtomicUsize,
}

impl AgentExecutor for SlowSecond {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        if pkg.item.id == "W-1" && self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err("boom".to_string());
        }
        if pkg.item.id == "W-2" {
            std::thread::sleep(std::time::Duration::from_millis(3_000));
        }
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "done".to_string(),
            criteria: vec![],
        });
        Ok("done".to_string())
    }
}

#[test]
fn due_retry_takes_a_free_slot_while_another_attempt_runs() {
    let ws = tmp_dir("runner_parallel");
    let budget = WorkBudget {
        max_parallel_agents: 2,
        ..backoff(1)
    };
    // W-2 only reads: without Git isolation a second writer would wait for
    // the first anyway (`scheduler::decide`, step 4).
    let reader = WorkItem {
        kind: WorkItemKind::Review,
        ..item("W-2", 2, 1)
    };
    let store = store_with(budget, vec![item("W-1", 1, 9), reader]);
    let executor = SlowSecond {
        calls: AtomicUsize::new(0),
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
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    let w2 = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-2")
        .unwrap();
    let w1_retry = state
        .attempts
        .values()
        .filter(|a| a.work_item_id == "W-1")
        .max_by_key(|a| a.started_at_ms)
        .unwrap();
    let w1_first = state
        .attempts
        .values()
        .filter(|a| a.work_item_id == "W-1")
        .min_by_key(|a| a.started_at_ms)
        .unwrap();
    assert_eq!(w1_retry.status, AttemptStatus::Succeeded);
    assert!(
        w1_retry.started_at_ms >= w1_first.finished_at_ms.unwrap() + 1_000,
        "the retry ignored its backoff: retry {} vs first end {:?}",
        w1_retry.started_at_ms,
        w1_first.finished_at_ms
    );
    assert!(
        w1_retry.started_at_ms < w2.finished_at_ms.unwrap(),
        "the retry waited for W-2: retry {} vs W-2 end {:?}",
        w1_retry.started_at_ms,
        w2.finished_at_ms
    );
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cancel_ends_a_waiting_run_promptly() {
    let ws = tmp_dir("runner_cancel");
    let store = store_with(backoff(3600), vec![item("W-1", 1, 5)]);
    let executor = FlakyExecutor::new(1);
    let cancel = new_cancel();
    let flag = cancel.clone();
    let started = Instant::now();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |p| {
        if matches!(p, WorkProgress::Note(_)) {
            flag.store(true, Ordering::SeqCst);
        }
    })
    .unwrap();
    assert_eq!(outcome.reason, CompletionReason::Canceled);
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Pending);
    assert_eq!(state.items["W-1"].attempt_count, 1, "cancel came after A-1");
    std::fs::remove_dir_all(&ws).ok();
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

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

fn run_cli(argv: &[String]) -> (ExitCode, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = dispatch_with_io(argv, deps(), &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

#[test]
fn cli_sets_shows_and_bounds_the_backoff() {
    let ws = tmp_dir("cli");
    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = run_cli(&args(&[
        "create",
        "--title",
        "Backoff",
        "--objective",
        "goal",
        "-w",
        &ws_str,
        "--retry-backoff",
        "15",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();

    let (code, out, err) = run_cli(&args(&[
        "budget",
        &project_id,
        "-w",
        &ws_str,
        "--format",
        "json",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let doc: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(doc["retry_backoff_secs"], json!(15));

    let (code, out, err) = run_cli(&args(&[
        "budget",
        &project_id,
        "-w",
        &ws_str,
        "--retry-backoff",
        "3600",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert!(out.contains("retry_backoff_secs=3600"), "{out}");

    let (code, _out, err) = run_cli(&args(&[
        "budget",
        &project_id,
        "-w",
        &ws_str,
        "--retry-backoff",
        "3601",
    ]));
    assert_eq!(code, ExitCode::GeneralError);
    assert!(
        err.contains("--retry-backoff must be at most 3600"),
        "{err}"
    );

    let project_dir = ws.join(".agentkit").join("work").join(&project_id);
    let store = WorkStore::open(&project_dir).unwrap();
    assert_eq!(
        store
            .snapshot()
            .project
            .as_ref()
            .unwrap()
            .budget
            .retry_backoff_secs,
        3600,
        "the refused value changed nothing"
    );
    drop(store);
    std::fs::remove_dir_all(&ws).ok();
}
