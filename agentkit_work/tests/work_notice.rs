//! The `work_notice` hook event (#299): a run that needs a person tells it once
//! per state, through a real command that saves its stdin.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, Cancel, ExitCode, Hooks, Llm, WorkspaceHooks};
use agentkit_work::{
    dispatch_with_io, dispatch_with_notices, AgentExecutor, AgentWorkPackage, LlmBuilder,
    WorkCliDeps, WorkNotices, WorkStore, WorkSubmission, WorkToolCtx,
};
use serde_json::{json, Value};

/// Upper bound for everything that must not wait for a hanging hook.
const SOON: Duration = Duration::from_secs(40);

/// What the hooks do depends on marker files in the workspace: `fail` breaks
/// the first hook, `hang-<n>` makes the last ones run into their timeout. The
/// long one writes to `beat.txt` as long as it lives.
fn test_hooks(workspace: &str) -> WorkspaceHooks {
    let (fail, save, short, long) = if cfg!(windows) {
        (
            "if (Test-Path fail) { exit 7 }",
            "[IO.File]::AppendAllText(\"$PWD\\notices.jsonl\", [Console]::In.ReadToEnd())",
            "if (Test-Path hang-short) { Start-Sleep 300 }",
            "if (Test-Path hang-long) { 1..1500 | ForEach-Object { \
             [IO.File]::AppendAllText(\"$PWD\\beat.txt\", 'x'); Start-Sleep -Milliseconds 200 } }",
        )
    } else {
        (
            "if [ -e fail ]; then exit 7; fi",
            "cat >> notices.jsonl",
            "if [ -e hang-short ]; then sleep 300; fi",
            "if [ -e hang-long ]; then for i in $(seq 1500); do printf x >> beat.txt; sleep 0.2; done; fi",
        )
    };
    let hooks = json!({"work_notice": [
        {"command": fail},
        {"command": save},
        {"command": short, "timeout": 3},
        {"command": long, "timeout": 300},
    ]});
    let hooks = Hooks::from_json(&hooks.to_string()).unwrap();
    WorkspaceHooks::new(Arc::new(hooks), Path::new(workspace))
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < SOON, "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Decides by the title of the item: `fail` fails, `wait` works until the stop
/// switch is set, `hold` until the file `release` exists, everything else
/// succeeds. An independent review always fails.
struct ByTitle(Cancel);

impl AgentExecutor for ByTitle {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        if pkg.item.verifies.is_some() {
            return Err("no verdict".to_string());
        }
        match pkg.item.title.as_str() {
            "fail" => return Err("does not work".to_string()),
            "wait" => {
                wait_for("a stop", || self.0.load(Ordering::SeqCst));
                return Ok("(abgebrochen)".to_string());
            }
            "hold" => {
                let release = Path::new(&pkg.workspace).join("release");
                wait_for("release", || release.exists());
            }
            _ => {}
        }
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Done.".to_string(),
            criteria: vec![],
        });
        Ok("Done.".to_string())
    }
}

struct Project {
    ws: PathBuf,
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.ws);
    }
}

impl Project {
    /// Project `demo` with `items` and the extra `create` flags.
    fn new(items: Value, flags: &[&str]) -> Self {
        Self::create(Some(items), flags)
    }

    /// Project `demo` without items: the first attempt plans them.
    fn empty() -> Self {
        Self::create(None, &[])
    }

    fn create(items: Option<Value>, flags: &[&str]) -> Self {
        static NR: AtomicUsize = AtomicUsize::new(0);
        let ws = std::env::temp_dir().join(format!(
            "agentkit_work_notice_{}_{}",
            std::process::id(),
            NR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let project = Project { ws };
        let file = project.ws.join("items.json");
        let mut create = vec!["create", "--title", "Demo", "--objective", "O"];
        if let Some(items) = items {
            std::fs::write(&file, items.to_string()).unwrap();
            create.extend(["--items", file.to_str().unwrap()]);
        }
        create.extend(flags);
        let (code, out) = project.work(&create, &new_cancel());
        assert_eq!(code, ExitCode::Success, "{out}");
        project
    }

    fn work(&self, args: &[&str], cancel: &Cancel) -> (ExitCode, String) {
        self.work_until(args, cancel, &new_cancel())
    }

    /// `ctrl_c` ends the hooks; the frontend sets it together with `cancel`.
    fn work_until(&self, args: &[&str], cancel: &Cancel, ctrl_c: &Cancel) -> (ExitCode, String) {
        let notices = WorkNotices {
            hooks: &test_hooks,
            stop: ctrl_c.clone(),
        };
        self.dispatch(args, cancel, Some(&notices))
    }

    fn dispatch(
        &self,
        args: &[&str],
        cancel: &Cancel,
        notices: Option<&WorkNotices<'_>>,
    ) -> (ExitCode, String) {
        let llm = |_: &str, _: bool| Ok(Arc::new(FakeLlm::new(vec![])) as Arc<dyn Llm>);
        let llm: &LlmBuilder<'_> = &llm;
        let executor_cancel = cancel.clone();
        let deps = WorkCliDeps {
            llm,
            approve: Arc::new(|_: &str| false),
            extra_tools: None,
            cancel: cancel.clone(),
            graph: None,
            build_executor: Some(Box::new(move |_| {
                Box::new(ByTitle(executor_cancel.clone()))
            })),
            system_extra: None,
            agent_setup: None,
            protect_paths: Vec::new(),
            allow_read: Vec::new(),
            trace: None,
        };
        let args: Vec<String> = [args, &["-w", self.ws.to_str().unwrap()]]
            .concat()
            .iter()
            .map(|a| a.to_string())
            .collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = match notices {
            Some(notices) => dispatch_with_notices(&args, deps, notices, &mut out, &mut err),
            None => dispatch_with_io(&args, deps, &mut out, &mut err),
        };
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (code, text(out) + &text(err))
    }

    fn run(&self) -> String {
        let (code, out) = self.work(&["run", "demo"], &new_cancel());
        assert_eq!(code, ExitCode::GeneralError, "{out}");
        out
    }

    /// The notices since the last call.
    fn notices(&self) -> Vec<Value> {
        let file = self.ws.join("notices.jsonl");
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(&file);
        text.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Waits until the hanging hook runs.
    fn wait_for_beat(&self) {
        wait_for("beat of the hook", || self.ws.join("beat.txt").exists());
    }

    /// Waits until the hanging hook is gone: it writes five times a second.
    fn wait_for_silence(&self) {
        let beats = || std::fs::metadata(self.ws.join("beat.txt")).unwrap().len();
        wait_for("end of the hook", || {
            let before = beats();
            std::thread::sleep(Duration::from_secs(2));
            beats() == before
        });
    }

    fn mark(&self, marker: &str) {
        std::fs::write(self.ws.join(marker), "").unwrap();
    }
}

fn needs_approval(title: &str) -> Value {
    json!({"title": title, "description": "D", "kind": "implementation",
           "verification": "human_approval"})
}

fn failing_with_dependent() -> Value {
    json!([
        {"title": "fail", "description": "D", "kind": "implementation"},
        {"title": "after", "description": "D", "kind": "implementation", "depends_on": ["W-1"]},
    ])
}

/// Each item is reported once when it starts to wait; not again when the run
/// then pauses for it. The next `work run` reports what still waits in one
/// notice.
#[test]
fn waiting_for_approval_is_reported_once_per_item_and_run() {
    let project = Project::new(json!([needs_approval("one"), needs_approval("two")]), &[]);

    project.run();
    let notices = project.notices();
    let mut items: Vec<&str> = Vec::new();
    for notice in &notices {
        assert_eq!(notice["reason"], "awaiting_approval", "{notice}");
        items.extend(
            notice["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str),
        );
    }
    assert_eq!(items, ["W-1", "W-2"], "{notices:?}");

    project.run();
    assert_eq!(
        project.notices(),
        [json!({
            "event": "work_notice",
            "reason": "awaiting_approval",
            "project": "demo",
            "title": "Demo",
            "run": "R-1",
            "items": ["W-1", "W-2"],
            "text": "Run R-1 waits for approval of W-1, W-2.",
        })]
    );
}

#[test]
fn a_blocked_run_is_reported_once_with_the_failed_item() {
    let project = Project::new(failing_with_dependent(), &["--max-attempts", "1"]);
    project.run();
    let notices = project.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["reason"], "blocked");
    assert_eq!(notices[0]["items"], json!(["W-1", "W-2"]));
}

/// The wall-time budget stops the attempts through the switch that a stop
/// request uses too. The notice must get out all the same.
#[test]
fn a_run_stopped_at_the_wall_time_budget_is_reported_once() {
    let items = json!([{"title": "wait", "description": "D", "kind": "implementation"}]);
    let project = Project::new(items, &["--max-wall-time", "1"]);
    project.run();
    let notices = project.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["reason"], "budget");
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("max_wall_time_secs"), "{text}");
}

#[test]
fn a_finished_run_is_not_reported() {
    let items = json!([{"title": "one", "description": "D", "kind": "implementation"}]);
    let project = Project::new(items, &[]);
    let (code, out) = project.work(&["run", "demo"], &new_cancel());
    assert_eq!(code, ExitCode::Success, "{out}");
    assert_eq!(project.notices(), Vec::<Value>::new());
}

/// A hook that fails and one that runs into its timeout: same outcome of the
/// run, and the hooks after the failing one still run.
#[test]
fn broken_and_slow_hooks_do_not_change_the_run() {
    let plain = Project::new(failing_with_dependent(), &["--max-attempts", "1"]);
    let broken = Project::new(failing_with_dependent(), &["--max-attempts", "1"]);
    broken.mark("fail");
    broken.mark("hang-short");
    let started = Instant::now();
    assert_eq!(broken.run(), plain.run());
    assert!(started.elapsed() < SOON, "{:?}", started.elapsed());
    let notices = plain.notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(broken.notices(), notices);
}

/// While the last hook hangs, the project is already unlocked for the person
/// who reacts.
#[test]
fn a_hanging_hook_holds_no_lock() {
    let project = Project::new(json!([needs_approval("one")]), &[]);
    project.mark("hang-long");
    let ctrl_c = new_cancel();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| project.work_until(&["run", "demo"], &new_cancel(), &ctrl_c));
        project.wait_for_beat();
        wait_for("approval", || {
            let approve = ["approve", "W-1", "-p", "demo"];
            project.work(&approve, &new_cancel()).0 == ExitCode::Success
        });
        assert!(!run.is_finished(), "the hook did not hang");
        ctrl_c.store(true, Ordering::SeqCst);
        wait_for("end of the run", || run.is_finished());
    });
}

/// The wall-time budget has already set the switch of the run; Ctrl-C still
/// ends the hook that reports the budget.
#[test]
fn ctrl_c_ends_a_hook_after_the_wall_time_budget() {
    let items = json!([{"title": "wait", "description": "D", "kind": "implementation"}]);
    let project = Project::new(items, &["--max-wall-time", "1"]);
    project.mark("hang-long");
    let (cancel, ctrl_c) = (new_cancel(), new_cancel());
    std::thread::scope(|scope| {
        let run = scope.spawn(|| project.work_until(&["run", "demo"], &cancel, &ctrl_c));
        project.wait_for_beat();
        assert!(cancel.load(Ordering::SeqCst), "not stopped by the budget");
        assert!(!run.is_finished());
        ctrl_c.store(true, Ordering::SeqCst);
        wait_for("end of the run", || run.is_finished());
    });
}

/// `one` waits for approval while the review item `title` is still at work.
fn waiting_beside(title: &str) -> Project {
    let review = json!({"title": title, "description": "D", "kind": "review"});
    let items = json!([needs_approval("one"), review]);
    let project = Project::new(items, &["--max-parallel", "2"]);
    project.mark("hang-long");
    project
}

/// Ctrl-C ends the hook while an attempt still runs, not only after the run.
#[test]
fn ctrl_c_ends_a_hook_before_the_attempts_end() {
    let project = waiting_beside("hold");
    let ctrl_c = new_cancel();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| project.work_until(&["run", "demo"], &new_cancel(), &ctrl_c));
        project.wait_for_beat();
        ctrl_c.store(true, Ordering::SeqCst);
        project.wait_for_silence();
        assert!(!run.is_finished(), "the attempt did not hold the run");
        project.mark("release");
        wait_for("end of the run", || run.is_finished());
    });
}

/// `work cancel` from another process: nobody pressed Ctrl-C here, the end of
/// the run as canceled ends the hook.
#[test]
fn work_cancel_ends_a_hook() {
    let project = waiting_beside("wait");
    std::thread::scope(|scope| {
        let run = scope.spawn(|| project.work(&["run", "demo"], &new_cancel()));
        project.wait_for_beat();
        let (code, out) = project.work(&["cancel", "demo"], &new_cancel());
        assert_eq!(code, ExitCode::Success, "{out}");
        wait_for("end of the run", || run.is_finished());
    });
}

/// The review failed and waits for its retry, so the run pauses without a
/// verdict on W-1. `work approve` refuses that item: no approval notice.
#[test]
fn an_item_without_a_review_verdict_is_reported_as_blocked() {
    let items = json!([{"title": "one", "description": "D", "kind": "implementation",
                        "verification": "independent_agent"}]);
    let project = Project::new(items, &["--retry-backoff", "600"]);
    let out = project.run();
    let notices = project.notices();
    assert_eq!(notices.len(), 1, "{out}\n{notices:?}");
    assert_eq!(notices[0]["reason"], "blocked", "{out}");
    assert_eq!(notices[0]["items"], json!(["W-1", "W-2"]), "{out}");
    let text = notices[0]["text"].as_str().unwrap();
    assert!(
        text.contains("W-1 waits for an independent review"),
        "{text}"
    );
}

/// A plan that creates no items: the planning item is completed, so it is
/// neither failed nor stuck.
#[test]
fn a_plan_without_items_is_reported_without_the_completed_item() {
    let project = Project::empty();
    let out = project.run();
    let notices = project.notices();
    assert_eq!(notices.len(), 1, "{out}\n{notices:?}");
    assert_eq!(notices[0]["reason"], "blocked");
    assert_eq!(notices[0]["items"], json!([]));
    let text = notices[0]["text"].as_str().unwrap();
    assert!(text.contains("no item is left to run"), "{text}");
}

/// `dispatch` and `dispatch_with_io` never run commands of the user's
/// configuration on their own.
#[test]
fn the_plain_entry_point_sends_no_notice() {
    let project = Project::new(json!([needs_approval("one")]), &[]);
    let (code, out) = project.dispatch(&["run", "demo"], &new_cancel(), None);
    assert_eq!(code, ExitCode::GeneralError, "{out}");
    assert_eq!(project.notices(), Vec::<Value>::new());
}
