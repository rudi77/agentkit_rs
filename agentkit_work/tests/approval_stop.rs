//! A stop request while an approval waits for its answer (#389): the frontend
//! refuses, and the runner must treat that as a stop, not as the operator's no.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, Cancel, ExitCode, Llm};
use agentkit_work::{
    dispatch_with_io, run_to_completion, AgentExecutor, AgentWorkPackage, AttemptStatus,
    CompletionReason, ExecutorKind, LlmBuilder, ProjectStatus, RunStatus, RunnerConfig,
    VerificationPolicy, WorkBudget, WorkCliDeps, WorkEvent, WorkItem, WorkItemKind, WorkItemStatus,
    WorkProject, WorkRun, WorkStore, WorkSubmission, WorkToolCtx,
};

/// A temporary directory, removed also when an assertion fails.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `agentkit work <verb> demo --dir <root>`, as from a second terminal.
fn work(verb: &str, root: &Path) -> ExitCode {
    let llm = |_: &str, _: bool| Ok(Arc::new(FakeLlm::new(vec![])) as Arc<dyn Llm>);
    let llm: &LlmBuilder<'_> = &llm;
    let deps = WorkCliDeps {
        llm,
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
    };
    let argv = [verb, "demo", "--dir", root.to_str().unwrap()].map(str::to_string);
    dispatch_with_io(&argv, deps, &mut Vec::new(), &mut Vec::new())
}

/// Submits its work; the approval of the verification command then waits until
/// a second terminal stops the run, as the prompt of the executable does.
struct WaitingApproval {
    root: PathBuf,
    verb: &'static str,
    cancel: Cancel,
}

impl AgentExecutor for WaitingApproval {
    fn execute(
        &self,
        _pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Done.".to_string(),
            criteria: vec![],
        });
        Ok("Done.".to_string())
    }

    fn approve_verify_command(&self, _command: &str) -> Result<(), String> {
        assert_eq!(work(self.verb, &self.root), ExitCode::Success);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.cancel.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "no stop request arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        Err("refused".to_string())
    }
}

/// Project `demo` below `root` with one item whose verification command was
/// set by an agent, so it needs an approval.
fn open_demo(root: &Path) -> Arc<WorkStore> {
    let store = Arc::new(WorkStore::open(root.join("demo")).unwrap());
    for event in [
        WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Test a stop during an approval.".into(),
                workspace: root.to_string_lossy().to_string(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget: WorkBudget::default(),
                git_isolation: false,
            },
        },
        WorkEvent::RunStarted {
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
        },
        WorkEvent::WorkItemAddedByAgent {
            item: WorkItem {
                id: "W-1".into(),
                run_id: "R-1".into(),
                title: "Item".into(),
                description: "Description".into(),
                kind: WorkItemKind::Implementation,
                status: WorkItemStatus::Pending,
                priority: 5,
                seq: 1,
                required_role: None,
                dependencies: vec![],
                acceptance_criteria: vec![],
                verification_policy: VerificationPolicy::AutomatedTests {
                    command: "cargo --version".to_string(),
                },
                verifies: None,
                claims_promoted: false,
                executor: ExecutorKind::SingleAgent,
                attempt_count: 0,
                max_attempts: 3,
                updated_at_ms: 0,
            },
            attempt: "A-0".to_string(),
        },
    ] {
        store.submit(event).unwrap();
    }
    store
}

#[test]
fn a_stop_during_the_approval_of_a_verification_command_does_not_complete_the_item() {
    for (verb, run_status, item_status) in [
        ("pause", RunStatus::Paused, WorkItemStatus::Pending),
        ("cancel", RunStatus::Canceled, WorkItemStatus::Canceled),
    ] {
        let root = TempDir(std::env::temp_dir().join(format!(
            "agentkit_work_approval_{verb}_{}",
            std::process::id()
        )));
        let _ = std::fs::remove_dir_all(&root.0);
        std::fs::create_dir_all(&root.0).unwrap();
        let store = open_demo(&root.0);
        let cancel = new_cancel();
        let executor = WaitingApproval {
            root: root.0.clone(),
            verb,
            cancel: cancel.clone(),
        };
        let cfg = RunnerConfig {
            workspace: root.0.to_string_lossy().to_string(),
            ..RunnerConfig::default()
        };

        let outcome =
            run_to_completion(&store, "R-1", &executor, &cfg, &cancel, &mut |_| {}).unwrap();

        assert_eq!(outcome.reason, CompletionReason::Canceled, "{verb}");
        let state = store.snapshot();
        assert_eq!(state.runs["R-1"].status, run_status, "{verb}");
        assert_eq!(state.items["W-1"].status, item_status, "{verb}");
        assert_eq!(state.items["W-1"].attempt_count, 0, "{verb}");
        assert_eq!(
            state.attempts["A-1"].status,
            AttemptStatus::Interrupted,
            "{verb}"
        );
        drop(store);
    }
}
