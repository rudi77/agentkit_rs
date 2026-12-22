//! Pausing and canceling a live run from another process (#297): `work pause`
//! and `work cancel` leave a request next to the journal while a `work run`
//! holds the lock, and the runner stops like Ctrl-C. The "other process" is
//! the CLI called from inside an attempt, while the runner holds the store.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, Cancel, Chunk, EventData, ExitCode, Llm};
use agentkit_work::control::{runner_listening, CONTROL_FILE};
use agentkit_work::{
    dispatch_with_io, run_to_completion, AgentExecutor, AgentWorkPackage, AttemptStatus,
    CodingAgentExecutor, CompletionReason, ExecutorKind, LlmBuilder, ProjectStatus, RunStatus,
    RunnerConfig, VerificationPolicy, WorkBudget, WorkCliDeps, WorkEvent, WorkItem, WorkItemKind,
    WorkItemStatus, WorkProgress, WorkProject, WorkRun, WorkStore, WorkSubmission, WorkToolCtx,
};
use serde_json::json;

// ------------------------------------------------------------------ helpers

fn tmp_dir(name: &str) -> PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_control_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn deps(llm: Arc<dyn Llm>) -> WorkCliDeps<'static> {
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

fn cli(argv: &[&str]) -> (ExitCode, String, String) {
    cli_with(argv, Arc::new(FakeLlm::new(vec![])))
}

fn cli_with(argv: &[&str], llm: Arc<dyn Llm>) -> (ExitCode, String, String) {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = dispatch_with_io(&argv, deps(llm), &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn item(id: &str, seq: u64) -> WorkItem {
    WorkItem {
        id: id.into(),
        run_id: "R-1".into(),
        title: format!("Item {id}"),
        description: "Description".into(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority: 5,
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

/// Opens project `demo` below `root` (what `--dir root` finds) with run
/// `R-1` and the two independent items `W-1` and `W-2`.
fn open_demo(root: &Path) -> Arc<WorkStore> {
    let store = Arc::new(WorkStore::open(root.join("demo")).unwrap());
    store
        .submit(WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Test the stop requests.".into(),
                workspace: root.to_string_lossy().to_string(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget: WorkBudget::default(),
                git_isolation: false,
            },
        })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted {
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
    for (n, id) in ["W-1", "W-2"].iter().enumerate() {
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item(id, n as u64 + 1),
            })
            .unwrap();
    }
    store
}

fn cfg(root: &Path) -> RunnerConfig {
    RunnerConfig {
        workspace: root.to_string_lossy().to_string(),
        ..RunnerConfig::default()
    }
}

/// What the CLI said when the attempt called it.
type CliResult = Mutex<Option<(ExitCode, String, String)>>;

/// Calls `agentkit work <verb> demo --dir <root>` from inside its attempt,
/// then works like an agent: until the stop switch is set, then it answers
/// with the core's cancel sentinel. Without a request it would give up after
/// ten seconds with a plain answer.
struct RequestingExecutor {
    root: PathBuf,
    verb: &'static str,
    cancel: Cancel,
    calls: AtomicUsize,
    runner_was_listening: Mutex<Option<bool>>,
    cli: CliResult,
    /// Sets the stop switch before the request, as a Ctrl-C would.
    ctrl_c_first: bool,
}

impl AgentExecutor for RequestingExecutor {
    fn execute(
        &self,
        _pkg: &AgentWorkPackage,
        _ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.runner_was_listening.lock().unwrap() =
            Some(runner_listening(&self.root.join("demo")));
        on_event(&AgentEvent::new(
            agentkit::STEP,
            EventData::Step { step: 1 },
        ));
        if self.ctrl_c_first {
            self.cancel.store(true, Ordering::SeqCst);
        }
        let root = self.root.to_string_lossy().to_string();
        *self.cli.lock().unwrap() = Some(cli(&[self.verb, "demo", "--dir", &root]));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.cancel.load(Ordering::SeqCst) {
            if Instant::now() > deadline {
                return Ok("no stop request arrived".to_string());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok("(abgebrochen)".to_string())
    }
}

fn requesting(root: &Path, verb: &'static str, cancel: &Cancel) -> RequestingExecutor {
    RequestingExecutor {
        root: root.to_path_buf(),
        verb,
        cancel: cancel.clone(),
        calls: AtomicUsize::new(0),
        runner_was_listening: Mutex::new(None),
        cli: Mutex::new(None),
        ctrl_c_first: false,
    }
}

/// Completes every attempt with `work_submit`.
struct Succeeding;

impl AgentExecutor for Succeeding {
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
}

/// Runs `R-1` and collects the notes the runner reports.
fn run(
    store: &Arc<WorkStore>,
    executor: &dyn AgentExecutor,
    root: &Path,
    cancel: &Cancel,
) -> (agentkit_work::RunOutcome, Vec<String>) {
    let mut notes = Vec::new();
    let outcome = run_to_completion(store, "R-1", executor, &cfg(root), cancel, &mut |p| {
        if let WorkProgress::Note(note) = p {
            notes.push(note);
        }
    })
    .unwrap();
    (outcome, notes)
}

// ------------------------------------------------------- runner and CLI

#[test]
fn work_pause_stops_a_live_run_and_resume_continues_it() {
    let root = tmp_dir("pause_live");
    let dir = root.join("demo");
    let store = open_demo(&root);
    let cancel = new_cancel();
    let executor = requesting(&root, "pause", &cancel);

    let (outcome, notes) = run(&store, &executor, &root, &cancel);

    let (code, out, err) = executor.cli.lock().unwrap().take().unwrap();
    assert_eq!(code, ExitCode::Success, "{err}");
    assert!(out.contains("pause requested"), "{out}");
    assert_eq!(*executor.runner_was_listening.lock().unwrap(), Some(true));
    assert_eq!(
        executor.calls.load(Ordering::SeqCst),
        1,
        "W-2 never started"
    );
    assert_eq!(outcome.reason, CompletionReason::Canceled);
    assert!(notes.iter().any(|n| n.contains("work pause")), "{notes:?}");

    let state = store.snapshot();
    assert_eq!(state.runs["R-1"].status, RunStatus::Paused);
    assert_eq!(state.runs["R-1"].completion_reason, None);
    let w1 = &state.items["W-1"];
    assert_eq!(w1.status, WorkItemStatus::Pending);
    assert_eq!(w1.attempt_count, 0, "an interrupted attempt does not count");
    let attempt = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-1")
        .unwrap();
    assert_eq!(attempt.status, AttemptStatus::Interrupted);
    assert!(
        !dir.join(CONTROL_FILE).exists(),
        "removed when the run ends"
    );

    // Paused, not ended: the next run does the work.
    let cancel = new_cancel();
    let (outcome, _) = run(&store, &Succeeding, &root, &cancel);
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    drop(store);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn work_cancel_ends_a_live_run_for_good() {
    let root = tmp_dir("cancel_live");
    let store = open_demo(&root);
    let cancel = new_cancel();
    let executor = requesting(&root, "cancel", &cancel);

    let (outcome, notes) = run(&store, &executor, &root, &cancel);

    let (code, out, err) = executor.cli.lock().unwrap().take().unwrap();
    assert_eq!(code, ExitCode::Success, "{err}");
    assert!(out.contains("cancel requested"), "{out}");
    assert_eq!(
        executor.calls.load(Ordering::SeqCst),
        1,
        "W-2 never started"
    );
    assert_eq!(outcome.reason, CompletionReason::Canceled);
    assert!(notes.iter().any(|n| n.contains("work cancel")), "{notes:?}");

    let state = store.snapshot();
    let run = &state.runs["R-1"];
    assert_eq!(run.status, RunStatus::Canceled);
    assert_eq!(run.completion_reason, Some(CompletionReason::Canceled));
    for id in ["W-1", "W-2"] {
        assert_eq!(state.items[id].status, WorkItemStatus::Canceled, "{id}");
    }
    let attempt = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-1")
        .unwrap();
    assert_eq!(attempt.status, AttemptStatus::Interrupted);
    assert!(state.leases.is_empty());

    drop(store);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn work_cancel_after_ctrl_c_still_cancels_for_good() {
    let root = tmp_dir("ctrl_c_then_cancel");
    let store = open_demo(&root);
    let cancel = new_cancel();
    let mut executor = requesting(&root, "cancel", &cancel);
    executor.ctrl_c_first = true;

    let (outcome, _) = run(&store, &executor, &root, &cancel);

    assert_eq!(outcome.reason, CompletionReason::Canceled);
    assert_eq!(store.snapshot().runs["R-1"].status, RunStatus::Canceled);
    drop(store);
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_request_left_before_the_run_started_is_ignored() {
    let root = tmp_dir("stale_request");
    let dir = root.join("demo");
    let store = open_demo(&root);
    // A request for a runner that crashed before it read it.
    std::fs::write(dir.join(CONTROL_FILE), "cancel\n").unwrap();

    let cancel = new_cancel();
    let (outcome, _) = run(&store, &Succeeding, &root, &cancel);

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert!(!cancel.load(Ordering::SeqCst));
    assert!(!dir.join(CONTROL_FILE).exists());
    drop(store);
    std::fs::remove_dir_all(&root).ok();
}

// ------------------------------------------------------------------ CLI only

/// Creates a project through the CLI and returns `(workspace, project id,
/// project directory)`.
fn create_project(name: &str) -> (PathBuf, String, PathBuf) {
    let ws = tmp_dir(name);
    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = cli(&[
        "create",
        "--title",
        "StopDemo",
        "--objective",
        "Goal",
        "-w",
        &ws_str,
    ]);
    assert_eq!(code, ExitCode::Success, "{err}");
    let project_id = out.trim().to_string();
    let dir = ws.join(".agentkit").join("work").join(&project_id);
    (ws, project_id, dir)
}

#[test]
fn pause_does_not_leave_a_request_for_a_lock_holder_that_is_no_runner() {
    let (ws, project_id, dir) = create_project("foreign_lock");
    let ws_str = ws.to_string_lossy().to_string();
    // A short writer such as `approve` holds the lock; it reads no requests.
    let holder = WorkStore::open(&dir).unwrap();
    let (code, _out, err) = cli(&["pause", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("work.lock"), "{err}");
    assert!(!dir.join(CONTROL_FILE).exists());
    drop(holder);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn a_live_runner_of_an_ended_run_gets_no_request() {
    let (ws, project_id, dir) = create_project("ended_run");
    let ws_str = ws.to_string_lossy().to_string();
    let (code, _, err) = cli(&["cancel", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::Success, "{err}");

    // A live runner: it holds the lock and created the empty request file.
    let holder = WorkStore::open(&dir).unwrap();
    std::fs::write(dir.join(CONTROL_FILE), "").unwrap();
    for verb in ["pause", "cancel"] {
        let (code, _out, err) = cli(&[verb, &project_id, "-w", &ws_str]);
        assert_eq!(code, ExitCode::GeneralError, "{verb}");
        assert!(err.contains("already canceled"), "{verb}: {err}");
    }
    assert_eq!(std::fs::read_to_string(dir.join(CONTROL_FILE)).unwrap(), "");
    drop(holder);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn a_request_file_without_the_lock_is_stale_and_cancel_acts_directly() {
    let (ws, project_id, dir) = create_project("stale_marker");
    let ws_str = ws.to_string_lossy().to_string();
    // Left by a runner that was killed; its lock was removed by hand.
    std::fs::write(dir.join(CONTROL_FILE), "").unwrap();
    let (code, out, err) = cli(&["cancel", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::Success, "{err}");
    assert!(out.contains("canceled ("), "{out}");
    assert!(!runner_listening(&dir), "the stale request file is removed");
    let state = WorkStore::open_read_only(&dir).unwrap();
    assert_eq!(state.runs["R-1"].status, RunStatus::Canceled);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn pause_after_a_pending_cancel_says_the_run_is_canceled() {
    let (ws, project_id, dir) = create_project("pause_after_cancel");
    let ws_str = ws.to_string_lossy().to_string();
    // A live runner: it holds the lock and created the empty request file.
    let holder = WorkStore::open(&dir).unwrap();
    std::fs::write(dir.join(CONTROL_FILE), "").unwrap();
    let (code, out, err) = cli(&["cancel", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::Success, "{err}");
    assert!(out.contains("cancel requested"), "{out}");
    let (code, out, err) = cli(&["pause", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::Success, "{err}");
    assert!(out.contains("a cancel is already requested"), "{out}");
    assert!(!out.contains("pause requested"), "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.join(CONTROL_FILE)).unwrap(),
        "cancel\n"
    );
    drop(holder);
    std::fs::remove_dir_all(&ws).ok();
}

/// A runner killed without cleanup left its request file; its lock was
/// removed by hand and a short writer holds the new one. `pause` must fail
/// on that lock instead of leaving a request nobody reads.
#[test]
fn a_stale_request_file_is_removed_by_the_next_lock_holder() {
    let (ws, project_id, dir) = create_project("stale_then_short_writer");
    let ws_str = ws.to_string_lossy().to_string();
    std::fs::write(dir.join(CONTROL_FILE), "").unwrap();
    let holder = WorkStore::open(&dir).unwrap();
    assert!(!runner_listening(&dir));
    let (code, _out, err) = cli(&["cancel", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("work.lock"), "{err}");
    drop(holder);
    std::fs::remove_dir_all(&ws).ok();
}

/// Right after `create` the run is marked running, but no process has
/// started it yet: `pause` refuses without calling it a crash.
#[test]
fn pause_of_a_run_never_started_names_both_causes() {
    let (ws, project_id, _dir) = create_project("never_started");
    let ws_str = ws.to_string_lossy().to_string();
    let (code, _out, err) = cli(&["pause", &project_id, "-w", &ws_str]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(
        err.contains("not started yet, or its process crashed"),
        "{err}"
    );
    std::fs::remove_dir_all(&ws).ok();
}

/// The request file sits in the agent's workspace like the journal. An item
/// agent must not cancel its own run by writing it.
#[test]
fn item_agent_cannot_write_a_request() {
    let (ws, project_id, dir) = create_project("agent_writes_request");
    let ws_str = ws.to_string_lossy().to_string();
    let rel = format!(".agentkit/work/{project_id}/{CONTROL_FILE}");
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "c1",
            "write_file",
            &json!({"path": rel, "content": "cancel"}).to_string(),
        )],
        vec![Chunk::text("Done.")],
    ]));
    let (_code, _out, err) = cli_with(&["run", &project_id, "-w", &ws_str, "-y", "--steps"], llm);
    assert!(err.contains("Tool-Ergebnis write_file"), "{err}");
    assert!(!err.contains("cancel requested"), "{err}");

    let state = WorkStore::open_read_only(&dir).unwrap();
    assert_ne!(state.runs["R-1"].status, RunStatus::Canceled);
    std::fs::remove_dir_all(&ws).ok();
}

// ------------------------------------------------- wall-time budget (#392)

/// Streams text without end, slowly. Only a stop ends a turn on it.
struct EndlessLlm;

impl Llm for EndlessLlm {
    fn complete(
        &self,
        _: &[serde_json::Value],
        _: Option<&[serde_json::Value]>,
    ) -> Result<agentkit::Message, String> {
        Err("not used".to_string())
    }

    fn stream(
        &self,
        _: &[serde_json::Value],
        _: Option<&[serde_json::Value]>,
    ) -> Result<Box<dyn Iterator<Item = Result<Chunk, String>> + Send>, String> {
        // Bounded, so a missing stop fails the test instead of hanging it.
        Ok(Box::new((0..600).map(|_| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(Chunk::text("."))
        })))
    }
}

/// Project `demo` with a run that starts now and has `wall_secs` seconds.
fn open_with_wall_time(root: &Path, wall_secs: u64) -> Arc<WorkStore> {
    let store = open_demo(root);
    start_second_run(
        &store,
        WorkBudget {
            max_wall_time_secs: Some(wall_secs),
            max_parallel_agents: 2,
            ..WorkBudget::default()
        },
    );
    store
}

#[test]
fn wall_time_stops_a_running_single_agent_attempt_and_the_run_stays_resumable() {
    let root = tmp_dir("wall_agent");
    let store = open_with_wall_time(&root, 2);
    add_reader(&store, "W-3", 3, VerificationPolicy::None);
    let cancel = new_cancel();
    let executor = CodingAgentExecutor {
        llm: Arc::new(EndlessLlm),
        approve: Arc::new(|_: &str| true),
        extra_tools: None,
        cancel: cancel.clone(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::RunStrategy::default(),
    };

    let started = Instant::now();
    let outcome =
        run_to_completion(&store, "R-2", &executor, &cfg(&root), &cancel, &mut |_| {}).unwrap();

    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(outcome.reason, CompletionReason::BudgetExceeded);
    let state = store.snapshot();
    assert_eq!(state.runs["R-2"].status, RunStatus::Paused);
    let attempt = state.attempts.values().next().expect("one attempt");
    assert_eq!(attempt.status, AttemptStatus::Interrupted);
    let reason = &attempt.failure.as_ref().unwrap().message;
    assert!(reason.contains("max_wall_time_secs"), "{reason}");
    assert_eq!(state.items["W-3"].status, WorkItemStatus::Pending);
    assert_eq!(state.items["W-3"].attempt_count, 0);

    // With a higher budget the same run goes on and finishes.
    store
        .submit(WorkEvent::BudgetUpdated {
            budget: WorkBudget {
                max_wall_time_secs: Some(3600),
                ..WorkBudget::default()
            },
            at_ms: 0,
        })
        .unwrap();
    let outcome = run_to_completion(
        &store,
        "R-2",
        &Succeeding,
        &cfg(&root),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn wall_time_stops_a_running_verification_command() {
    let root = tmp_dir("wall_command");
    let store = open_with_wall_time(&root, 2);
    let command = if cfg!(windows) {
        "ping -n 60 127.0.0.1"
    } else {
        "sleep 60"
    };
    add_reader(
        &store,
        "W-3",
        3,
        VerificationPolicy::AutomatedTests {
            command: command.to_string(),
        },
    );

    let started = Instant::now();
    let outcome = run_to_completion(
        &store,
        "R-2",
        &Succeeding,
        &cfg(&root),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();

    assert!(started.elapsed() < Duration::from_secs(30));
    assert_eq!(outcome.reason, CompletionReason::BudgetExceeded);
    let state = store.snapshot();
    assert_eq!(state.items["W-3"].attempt_count, 0);
    assert_eq!(state.attempts["A-1"].verification, None);
    let _ = std::fs::remove_dir_all(&root);
}

// ------------------------------------------------- stops after a hard error

/// Starts run `R-2`, now, with `budget`.
fn start_second_run(store: &WorkStore, budget: WorkBudget) {
    store
        .submit(WorkEvent::BudgetUpdated { budget, at_ms: 0 })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted {
            run: WorkRun {
                id: "R-2".into(),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: agentkit_work::now_ms(),
                completed_at_ms: None,
                base_revision: None,
                base_branch: None,
                completion_reason: None,
            },
        })
        .unwrap();
}

/// Adds a read-only item, so two of them run at the same time.
fn add_reader(store: &WorkStore, id: &str, seq: u64, policy: VerificationPolicy) {
    store
        .submit(WorkEvent::WorkItemCreated {
            item: WorkItem {
                run_id: "R-2".into(),
                kind: WorkItemKind::Review,
                verification_policy: policy,
                ..item(id, seq)
            },
        })
        .unwrap();
}

/// `W-3` succeeds at once. `W-4` waits for the end of that attempt and a
/// moment longer, does what `then` says, and works until it is stopped.
struct AfterFirstEnded<F: Fn() + Sync> {
    cancel: Cancel,
    then: F,
    stopped: Mutex<bool>,
}

impl<F: Fn() + Sync> AgentExecutor for AfterFirstEnded<F> {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        if pkg.item.id == "W-3" {
            return Succeeding.execute(pkg, ctx, store, on_event);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let first_ended = || {
            let state = store.snapshot();
            let mut attempts = state.attempts.values();
            attempts.any(|a| a.work_item_id == "W-3" && a.finished_at_ms.is_some())
        };
        while !first_ended() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // Its verification command fails to start right after that.
        std::thread::sleep(Duration::from_millis(500));
        (self.then)();
        while Instant::now() < deadline {
            if self.cancel.load(Ordering::SeqCst) {
                *self.stopped.lock().unwrap() = true;
                return Ok("(abgebrochen)".to_string());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok("never stopped".to_string())
    }
}

/// A verification command that does not start: a hard error of the run.
fn not_startable() -> VerificationPolicy {
    VerificationPolicy::AutomatedTests {
        command: "agentkit-work-no-such-command".to_string(),
    }
}

/// A hard error only keeps new attempts from starting. A request after it
/// still stops the running ones; the error stays the result.
#[test]
fn a_request_after_a_hard_error_still_stops_the_other_attempts() {
    for verb in ["pause", "cancel"] {
        let root = tmp_dir("stop_after_error");
        let store = open_demo(&root);
        start_second_run(
            &store,
            WorkBudget {
                max_parallel_agents: 2,
                ..WorkBudget::default()
            },
        );
        add_reader(&store, "W-3", 3, not_startable());
        add_reader(&store, "W-4", 4, VerificationPolicy::None);
        let cancel = new_cancel();
        let dir = root.to_string_lossy().to_string();
        let executor = AfterFirstEnded {
            cancel: cancel.clone(),
            then: || {
                cli(&[verb, "demo", "--dir", &dir]);
            },
            stopped: Mutex::new(false),
        };

        let result = run_to_completion(&store, "R-2", &executor, &cfg(&root), &cancel, &mut |_| {});

        let err = result.err().expect("the hard error is the result");
        assert!(err.to_string().contains("agentkit-work-no-such-command"));
        assert!(*executor.stopped.lock().unwrap(), "{verb} reached nobody");
        assert_eq!(store.snapshot().items["W-4"].attempt_count, 0);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// The wall time ends the attempts that still run after a hard error, too.
#[test]
fn wall_time_after_a_hard_error_still_stops_the_other_attempts() {
    let root = tmp_dir("wall_after_error");
    let store = open_with_wall_time(&root, 3);
    add_reader(&store, "W-3", 3, not_startable());
    add_reader(&store, "W-4", 4, VerificationPolicy::None);
    let cancel = new_cancel();
    let executor = AfterFirstEnded {
        cancel: cancel.clone(),
        then: || {},
        stopped: Mutex::new(false),
    };

    let result = run_to_completion(&store, "R-2", &executor, &cfg(&root), &cancel, &mut |_| {});

    let err = result.err().expect("the hard error is the result");
    assert!(err.to_string().contains("agentkit-work-no-such-command"));
    assert!(*executor.stopped.lock().unwrap());
    let state = store.snapshot();
    assert_eq!(state.items["W-4"].attempt_count, 0);
    let mut attempts = state.attempts.values();
    let stopped = attempts.find(|a| a.work_item_id == "W-4").unwrap();
    let reason = &stopped.failure.as_ref().unwrap().message;
    assert!(reason.contains("max_wall_time_secs"), "{reason}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Works until the stop, then ends with `answer`.
struct EndsWith {
    cancel: Cancel,
    answer: Result<String, String>,
}

impl AgentExecutor for EndsWith {
    fn execute(
        &self,
        _: &AgentWorkPackage,
        _: WorkToolCtx,
        _: Arc<WorkStore>,
        _: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !self.cancel.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.answer.clone()
    }
}

/// The agent does not always report a stop as one: a retry backoff ends with
/// "(keine Antwort)", the last allowed step with "(max_steps erreicht)".
#[test]
fn a_stop_never_costs_an_attempt_whatever_the_agent_ends_with() {
    for answer in [
        Ok("(keine Antwort)"),
        Ok("(max_steps erreicht)"),
        Ok(""),
        Err("connection closed"),
    ] {
        let root = tmp_dir("wall_sentinel");
        let store = open_with_wall_time(&root, 1);
        add_reader(&store, "W-3", 3, VerificationPolicy::None);
        let cancel = new_cancel();
        let executor = EndsWith {
            cancel: cancel.clone(),
            answer: answer.map(str::to_string).map_err(str::to_string),
        };

        let outcome =
            run_to_completion(&store, "R-2", &executor, &cfg(&root), &cancel, &mut |_| {}).unwrap();

        assert_eq!(outcome.reason, CompletionReason::BudgetExceeded);
        let state = store.snapshot();
        assert_eq!(state.items["W-3"].attempt_count, 0, "{answer:?}");
        let attempt = state.attempts.values().next().unwrap();
        assert_eq!(attempt.status, AttemptStatus::Interrupted, "{answer:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// A result that arrives after the deadline is kept, but no check starts for
/// it any more: this command would end the run with an error.
#[test]
fn no_verification_command_starts_after_the_wall_time() {
    let root = tmp_dir("wall_first_check");
    let store = open_with_wall_time(&root, 1);
    add_reader(&store, "W-3", 3, not_startable());
    let cancel = new_cancel();
    let executor = EndsWith {
        cancel: cancel.clone(),
        answer: Ok("done".to_string()),
    };

    let outcome =
        run_to_completion(&store, "R-2", &executor, &cfg(&root), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::BudgetExceeded);
    let state = store.snapshot();
    assert_eq!(
        state.items["W-3"].status,
        WorkItemStatus::AwaitingVerification
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// #383: a parallel attempt used up the budget after this one was claimed,
/// and the executor let nobody begin. The item is released, and the run
/// pauses for the budget, not as if somebody had stopped it.
#[test]
fn an_attempt_that_found_the_budget_used_up_is_not_counted() {
    /// Books the usage itself, in place of the parallel attempt.
    struct BudgetGone;
    impl AgentExecutor for BudgetGone {
        fn execute(
            &self,
            _: &AgentWorkPackage,
            ctx: WorkToolCtx,
            store: Arc<WorkStore>,
            _: &mut dyn FnMut(&AgentEvent),
        ) -> Result<String, String> {
            store
                .submit(WorkEvent::AttemptUsageRecorded {
                    attempt: ctx.attempt_id,
                    usage: agentkit_work::AttemptUsage {
                        input_tokens: 100,
                        ..Default::default()
                    },
                    at_ms: 0,
                })
                .unwrap();
            Ok("(max_steps erreicht)".to_string())
        }
    }
    let root = tmp_dir("budget_gone");
    let store = open_demo(&root);
    start_second_run(
        &store,
        WorkBudget {
            max_tokens: Some(100),
            ..WorkBudget::default()
        },
    );
    add_reader(&store, "W-3", 3, VerificationPolicy::None);

    let outcome = run_to_completion(
        &store,
        "R-2",
        &BudgetGone,
        &cfg(&root),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::BudgetExceeded);
    let state = store.snapshot();
    assert_eq!(state.items["W-3"].status, WorkItemStatus::Pending);
    assert_eq!(state.items["W-3"].attempt_count, 0);
    let _ = std::fs::remove_dir_all(&root);
}
