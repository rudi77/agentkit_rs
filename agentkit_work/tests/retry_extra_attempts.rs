//! `agentkit work retry --extra-attempts N`: the way out of a run that ended
//! `blocked` because an item used up its attempts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, ExitCode, Llm};
use agentkit_work::{
    dispatch_with_io, run_to_completion, AgentExecutor, AgentWorkPackage, CompletionReason,
    ExecutorKind, LlmBuilder, ProjectStatus, RunStatus, RunnerConfig, VerificationPolicy,
    WorkBudget, WorkCliDeps, WorkError, WorkEvent, WorkItem, WorkItemKind, WorkItemStatus,
    WorkProject, WorkRun, WorkState, WorkStore, WorkSubmission, WorkToolCtx,
};

fn tmp_dir(name: &str) -> std::path::PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_extra_attempts_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

fn item(id: &str, seq: u64, deps: &[&str], max_attempts: u32) -> WorkItem {
    WorkItem {
        id: id.into(),
        run_id: "R-1".into(),
        title: format!("Item {id}"),
        description: "description".into(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority: 5,
        seq,
        required_role: None,
        dependencies: deps.iter().map(|d| d.to_string()).collect(),
        acceptance_criteria: vec![],
        verification_policy: VerificationPolicy::None,
        verifies: None,
        claims_promoted: false,
        executor: ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts,
        updated_at_ms: 0,
    }
}

/// Fails the first `failures` calls, then submits a result.
struct FlakyExecutor {
    failures: usize,
    calls: AtomicUsize,
}

impl AgentExecutor for FlakyExecutor {
    fn execute(
        &self,
        _pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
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

fn state_with_failed_item(max_attempts: u32, attempt_count: u32) -> WorkState {
    let mut state = WorkState::default();
    state
        .apply(&WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Test".into(),
                workspace: ".".into(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget: WorkBudget::default(),
                git_isolation: false,
            },
        })
        .unwrap();
    state
        .apply(&WorkEvent::RunStarted {
            run: WorkRun {
                id: "R-1".into(),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: 0,
                completed_at_ms: None,
                base_revision: None,
                base_branch: None,
                completion_reason: None,
            },
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 1, &[], max_attempts),
        })
        .unwrap();
    for n in 0..attempt_count {
        let attempt = format!("A-{}", n + 1);
        state
            .apply(&WorkEvent::WorkItemClaimed {
                item: "W-1".into(),
                agent: "worker-1".into(),
                attempt: attempt.clone(),
                lease_expires_ms: 999_999_999,
                at_ms: 0,
            })
            .unwrap();
        state
            .apply(&WorkEvent::WorkItemFailed {
                item: "W-1".into(),
                attempt,
                at_ms: 0,
            })
            .unwrap();
        if n + 1 < attempt_count {
            state
                .apply(&WorkEvent::WorkItemReleased {
                    item: "W-1".into(),
                    reason: "retry".into(),
                    at_ms: 0,
                })
                .unwrap();
        }
    }
    state
}

#[test]
fn attempts_extended_raises_only_max_attempts() {
    let mut state = state_with_failed_item(1, 1);
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);

    state
        .apply(&WorkEvent::WorkItemAttemptsExtended {
            item: "W-1".into(),
            extra_attempts: 2,
            at_ms: 5,
        })
        .unwrap();

    let it = &state.items["W-1"];
    assert_eq!(it.max_attempts, 3);
    assert_eq!(it.attempt_count, 1, "attempts already made stay counted");
    assert_eq!(it.status, WorkItemStatus::Failed, "no status change");
}

#[test]
fn attempts_extended_for_unknown_item_is_an_error() {
    let mut state = state_with_failed_item(1, 1);
    let r = state.apply(&WorkEvent::WorkItemAttemptsExtended {
        item: "W-9".into(),
        extra_attempts: 1,
        at_ms: 0,
    });
    assert!(matches!(r, Err(WorkError::NotFound(_))), "{r:?}");
}

#[test]
fn blocked_run_continues_after_retry_with_extra_attempts() {
    let ws = tmp_dir("blocked_exit");
    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = run_cli(&args(&[
        "create",
        "--title",
        "Blocked",
        "--objective",
        "goal",
        "-w",
        &ws_str,
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();
    let project_dir = ws.join(".agentkit").join("work").join(&project_id);

    // W-1 may try once and fails; W-2 depends on it -> the run ends blocked.
    {
        let store = Arc::new(WorkStore::open(&project_dir).unwrap());
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item("W-1", 1, &[], 1),
            })
            .unwrap();
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item("W-2", 2, &["W-1"], 3),
            })
            .unwrap();
        let executor = FlakyExecutor {
            failures: 1,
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
        assert_eq!(outcome.reason, CompletionReason::Blocked);
        let state = store.snapshot();
        assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
        assert_eq!(state.items["W-2"].status, WorkItemStatus::Pending);
    }

    // Without the flag the exhausted item is still refused.
    let (code, _out, err) = run_cli(&args(&["retry", "W-1", "-p", &project_id, "-w", &ws_str]));
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("--extra-attempts"), "{err}");

    let (code, out, err) = run_cli(&args(&[
        "retry",
        "W-1",
        "-p",
        &project_id,
        "-w",
        &ws_str,
        "--extra-attempts",
        "2",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert!(out.contains("raised by 2 to 3"), "{out}");
    assert!(out.contains("'pending'"), "{out}");

    {
        let store = Arc::new(WorkStore::open(&project_dir).unwrap());
        let it = store.snapshot().items["W-1"].clone();
        assert_eq!(it.status, WorkItemStatus::Pending);
        assert_eq!(it.max_attempts, 3);
        assert_eq!(it.attempt_count, 1);

        let executor = FlakyExecutor {
            failures: 0,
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
        assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
        assert_eq!(state.items["W-2"].status, WorkItemStatus::Completed);
    }

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn retry_rejects_zero_and_invalid_extra_attempts() {
    let ws = tmp_dir("bad_flag");
    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = run_cli(&args(&[
        "create",
        "--title",
        "BadFlag",
        "--objective",
        "goal",
        "-w",
        &ws_str,
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();

    for value in ["0", "-1", "many"] {
        let (code, _out, err) = run_cli(&args(&[
            "retry",
            "W-1",
            "-p",
            &project_id,
            "-w",
            &ws_str,
            "--extra-attempts",
            value,
        ]));
        assert_eq!(code, ExitCode::GeneralError, "value {value}: {err}");
        assert!(err.contains("--extra-attempts"), "value {value}: {err}");
    }

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn attempt_limit_must_increase_by_the_full_requested_amount() {
    let mut state = state_with_failed_item(1, 1);
    for extra_attempts in [0, u32::MAX] {
        let result = state.apply(&WorkEvent::WorkItemAttemptsExtended {
            item: "W-1".into(),
            extra_attempts,
            at_ms: 5,
        });
        assert!(matches!(result, Err(WorkError::Invalid(_))));
        assert_eq!(state.items["W-1"].max_attempts, 1);
    }
}

#[test]
fn retry_cannot_turn_a_failed_runtime_merge_into_agent_work() {
    let ws = tmp_dir("merge_conflict");
    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = run_cli(&args(&[
        "create",
        "--title",
        "Integration",
        "--objective",
        "goal",
        "-w",
        &ws_str,
    ]));
    assert_eq!(code, ExitCode::Success, "{err}");
    let project_id = out.trim();
    let dir = ws.join(".agentkit").join("work").join(project_id);
    let store = WorkStore::open(&dir).unwrap();
    let mut merge = item("W-1", 1, &[], 1);
    merge.kind = WorkItemKind::Integration;
    store
        .submit(WorkEvent::WorkItemCreated { item: merge })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemClaimed {
            item: "W-1".into(),
            agent: "runtime".into(),
            attempt: "A-1".into(),
            lease_expires_ms: 999_999_999,
            at_ms: 0,
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemFailed {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 1,
        })
        .unwrap();
    let before = store.snapshot();
    drop(store);
    let (code, _, err) = run_cli(&args(&[
        "retry",
        "W-1",
        "-p",
        project_id,
        "-w",
        &ws_str,
        "--extra-attempts",
        "1",
    ]));
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("Git integration"), "{err}");
    assert_eq!(WorkStore::open(&dir).unwrap().snapshot(), before);
    std::fs::remove_dir_all(&ws).ok();
}
