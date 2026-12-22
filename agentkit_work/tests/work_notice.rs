//! The `work_notice` hook event (#299): a run that needs a person tells it once
//! per state, through a real command that saves its stdin.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, Cancel, ExitCode, Llm};
use agentkit_work::{
    dispatch_with_io, AgentExecutor, AgentWorkPackage, LlmBuilder, WorkCliDeps, WorkStore,
    WorkSubmission, WorkToolCtx,
};
use serde_json::{json, Value};

/// Upper bound for everything that must not wait for a hanging hook.
const SOON: Duration = Duration::from_secs(40);

/// One hook file for the whole process, because the environment is shared.
/// What the hooks do depends on marker files in the workspace: `fail` breaks
/// the first hook, `hang-<n>` makes the last one sleep into its timeout.
fn use_test_hooks() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let home =
            std::env::temp_dir().join(format!("agentkit_notice_home_{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let (fail, save) = if cfg!(windows) {
            (
                "if (Test-Path fail) { exit 7 }",
                "[IO.File]::AppendAllText(\"$PWD\\notices.jsonl\", [Console]::In.ReadToEnd())",
            )
        } else {
            ("if [ -e fail ]; then exit 7; fi", "cat >> notices.jsonl")
        };
        let hang = |marker: &str| {
            if cfg!(windows) {
                format!("if (Test-Path {marker}) {{ Start-Sleep 300 }}")
            } else {
                format!("if [ -e {marker} ]; then sleep 300; fi")
            }
        };
        let hooks = json!({"work_notice": [
            {"command": fail},
            {"command": save},
            {"command": hang("hang-short"), "timeout": 3},
            {"command": hang("hang-long"), "timeout": 300},
        ]});
        std::fs::write(home.join("hooks.json"), hooks.to_string()).unwrap();
        std::env::set_var("AGENTKIT_HOME", &home);
        std::env::remove_var("AGENTKIT_HOOKS");
    });
}

/// Decides by the title of the item: `fail` fails, `wait` works until the stop
/// switch is set, everything else succeeds.
struct ByTitle(Cancel);

impl AgentExecutor for ByTitle {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        match pkg.item.title.as_str() {
            "fail" => return Err("does not work".to_string()),
            "wait" => {
                let deadline = Instant::now() + SOON;
                while !self.0.load(Ordering::SeqCst) {
                    assert!(Instant::now() < deadline, "no stop");
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Ok("(abgebrochen)".to_string());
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
        use_test_hooks();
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
        std::fs::write(&file, items.to_string()).unwrap();
        let file = file.to_str().unwrap();
        let create = [
            "create",
            "--title",
            "Demo",
            "--objective",
            "O",
            "--items",
            file,
        ];
        let (code, out) = project.work(&[&create, flags].concat(), &new_cancel());
        assert_eq!(code, ExitCode::Success, "{out}");
        project
    }

    fn work(&self, args: &[&str], cancel: &Cancel) -> (ExitCode, String) {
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
        let code = dispatch_with_io(&args, deps, &mut out, &mut err);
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
    assert_eq!(broken.notices(), plain.notices());
}

/// While the last hook hangs, the project is already unlocked for the person
/// who reacts, and a stop request ends the hook.
#[test]
fn a_hanging_hook_holds_no_lock_and_ends_with_a_stop() {
    let project = Project::new(json!([needs_approval("one")]), &[]);
    project.mark("hang-long");
    let cancel = new_cancel();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| project.work(&["run", "demo"], &cancel));
        let started = Instant::now();
        // Not earlier: `approve` takes the lock too, and the run would find it.
        while !project.ws.join("notices.jsonl").exists() {
            assert!(started.elapsed() < SOON, "no notice");
            std::thread::sleep(Duration::from_millis(20));
        }
        let approve = ["approve", "W-1", "-p", "demo"];
        loop {
            let (code, out) = project.work(&approve, &new_cancel());
            if code == ExitCode::Success {
                break;
            }
            assert!(started.elapsed() < SOON, "not approved: {out}");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!run.is_finished(), "the hook did not hang");
        cancel.store(true, Ordering::SeqCst);
        while !run.is_finished() {
            assert!(
                started.elapsed() < 2 * SOON,
                "the stop did not end the hook"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// The hooks of the item agents and of the notices come from the same place;
/// a file in the workspace is never one of them.
#[test]
fn a_hook_file_in_the_workspace_is_ignored() {
    let project = Project::new(json!([needs_approval("one")]), &[]);
    let hooks = json!({"work_notice": [{"command": "echo x > foreign.txt"}]}).to_string();
    let config: &Path = &project.ws.join(".agentkit");
    std::fs::create_dir_all(config).unwrap();
    std::fs::write(config.join("hooks.json"), &hooks).unwrap();
    std::fs::write(project.ws.join("hooks.json"), &hooks).unwrap();
    project.run();
    assert_eq!(project.notices().len(), 1);
    assert!(!project.ws.join("foreign.txt").exists());
}
