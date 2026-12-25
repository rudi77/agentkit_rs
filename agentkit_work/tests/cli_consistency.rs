//! The verbs of the work CLI treat the same thing the same way.

use std::path::PathBuf;
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, Chunk, ExitCode, Llm};
use agentkit_work::{dispatch_with_io, LlmBuilder, WorkCliDeps};
use serde_json::{json, Value};

/// A workspace of its own, removed at the end.
struct Workspace(PathBuf);

impl Workspace {
    fn new(name: &str) -> Self {
        let name = format!("agentkit_work_same_{name}_{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        Workspace(dir)
    }

    /// Writes an `--items` file and returns its path.
    fn items(&self, name: &str, items: Value) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, items.to_string()).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// The project `demo` with the item W-1.
    fn demo(&self, more: &[&str]) {
        let one = json!([{"title": "One", "description": "Do it.", "kind": "implementation"}]);
        let items = self.items("one.json", one);
        let mut args = vec![
            "create",
            "--title",
            "demo",
            "--objective",
            "x",
            "--items",
            &items,
        ];
        args.extend(more);
        self.ok(&args);
    }

    fn cli(&self, args: &[&str], script: Vec<Vec<Chunk>>) -> (ExitCode, String, String) {
        let llm: Arc<dyn Llm> = Arc::new(FakeLlm::new(script));
        let build: &'static LlmBuilder<'static> =
            Box::leak(Box::new(move |_: &str, _| Ok(llm.clone())));
        let deps = WorkCliDeps {
            llm: build,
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
        let mut args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        args.extend(["-w".to_string(), self.0.to_string_lossy().into_owned()]);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = dispatch_with_io(&args, deps, &mut out, &mut err);
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (code, text(out), text(err))
    }

    /// Stdout of a command that must work.
    fn ok(&self, args: &[&str]) -> String {
        let (code, out, err) = self.cli(args, vec![]);
        assert_eq!(code, ExitCode::Success, "{args:?}: {err}");
        out
    }

    /// Stderr of a command that must be refused.
    fn refused(&self, args: &[&str]) -> String {
        let (code, out, err) = self.cli(args, vec![]);
        assert_eq!(code, ExitCode::GeneralError, "{args:?}: {out}");
        err
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// #681: an item an agent adds gets the attempts of the budget, not those of
/// the item it works on.
#[test]
fn an_added_item_gets_the_attempts_of_the_budget() {
    for (budget, extra, expected) in [("5", None, 5), ("1", Some("4"), 1)] {
        let ws = Workspace::new("attempts");
        ws.demo(&["--max-attempts", "1"]);
        ws.ok(&["budget", "demo", "--max-attempts", budget]);
        if let Some(extra) = extra {
            // Fails its only attempt first.
            ws.cli(&["run", "demo"], vec![]);
            ws.ok(&["retry", "W-1", "-p", "demo", "--extra-attempts", extra]);
        }
        let new = json!({"title": "Two", "description": "More.", "kind": "analysis"});
        let script = vec![
            vec![Chunk::tool(0, "c1", "work_add_item", &new.to_string())],
            vec![Chunk::text("done")],
            vec![Chunk::text("done")],
        ];
        ws.cli(&["run", "demo"], script);
        let items = ws.json(&["items", "demo", "--format", "json"]);
        assert_eq!(items[1]["title"], "Two", "{items}");
        assert_eq!(items[1]["max_attempts"], expected, "{items}");
    }
}

/// #682: nothing brings a canceled item back, so nothing may wait for it.
#[test]
fn a_canceled_item_is_refused_as_a_dependency() {
    let ws = Workspace::new("canceled");
    ws.ok(&["create", "--title", "demo", "--objective", "x"]);
    let planned = json!({"title": "Two", "description": "More.", "kind": "analysis"});
    let script = vec![
        vec![Chunk::tool(0, "c1", "work_add_item", &planned.to_string())],
        vec![Chunk::text("planned")],
    ];
    ws.cli(&["run", "demo", "--mode", "plan"], script);
    // Added by hand meanwhile, so the rejection does not cancel it.
    let waiting =
        json!([{"title": "Waits", "description": "x", "kind": "analysis", "depends_on": ["W-2"]}]);
    let items = ws.items("waits.json", waiting);
    ws.ok(&["add-items", "demo", "--items", &items]);
    ws.ok(&["reject", "W-1", "-p", "demo", "--reason", "no"]);
    let before = ws.json(&["items", "demo", "--format", "json"]);
    assert_eq!(before[1]["status"], "canceled", "{before}");

    for (on, expected) in [
        ("W-2", "dependency 'W-2' is canceled"),
        ("W-3", "dependency 'W-3' waits for 'W-2', which is canceled"),
    ] {
        let entry =
            json!([{"title": "Late", "description": "x", "kind": "analysis", "depends_on": [on]}]);
        let items = ws.items("late.json", entry);
        let error = ws.refused(&["add-items", "demo", "--items", &items]);
        assert!(error.contains(expected), "{error}");
    }
    assert_eq!(ws.json(&["items", "demo", "--format", "json"]), before);
}

/// #683: an argument no verb would act on is an error.
#[test]
fn an_argument_too_many_is_refused() {
    let ws = Workspace::new("arguments");
    let error = ws.refused(&[
        "create",
        "--title",
        "My",
        "Project",
        "--objective",
        "Build",
        "a",
        "REST",
        "API",
    ]);
    assert!(error.contains("'Project' in 'work create'"), "{error}");
    assert_eq!(ws.json(&["list", "--format", "json"]), json!([]));

    ws.demo(&[]);
    for args in [
        &["approve", "W-1", "W-2", "-p", "demo"][..],
        &["reject", "W-1", "W-2", "-p", "demo", "--reason", "no"],
        &["retry", "W-1", "W-2", "-p", "demo"],
        &["edit-item", "W-1", "W-2", "-p", "demo", "--title", "x"],
        &["delete-item", "W-1", "W-2", "-p", "demo"],
        &["run", "demo", "W-2"],
        &["budget", "demo", "W-2", "--max-steps", "3"],
        &["status", "demo", "W-2"],
        &["items", "demo", "W-2"],
        &["events", "demo", "W-2"],
        &["watch", "demo", "W-2"],
        &["pause", "demo", "W-2"],
        &["cancel", "demo", "W-2"],
        &["cleanup", "demo", "W-2"],
        &["migrate", "demo", "W-2"],
        &["add-items", "demo", "W-2", "--items", "x"],
    ] {
        let error = ws.refused(args);
        assert!(
            error.contains("Unexpected argument 'W-2'"),
            "{args:?}: {error}"
        );
    }
    assert!(ws
        .refused(&["list", "demo"])
        .contains("'demo' in 'work list'"));
}

/// #684: a script that asks for JSON must not get text because of a typo.
#[test]
fn an_unknown_format_is_refused_everywhere() {
    let ws = Workspace::new("format");
    let bad = ["--format", "jason"];
    let create = ["create", "--title", "demo", "--objective", "x"];
    let error = ws.refused(&[&create[..], &bad].concat());
    assert!(error.contains("'work create --format'"), "{error}");
    ws.demo(&[]);
    for verb in [
        "run", "budget", "status", "items", "events", "watch", "cleanup", "migrate",
    ] {
        let error = ws.refused(&[&[verb, "demo"][..], &bad].concat());
        let expected = format!("Expected 'json' or 'text' for 'work {verb} --format'.");
        assert!(error.contains(&expected), "{error}");
    }
    assert!(ws
        .refused(&[&["list"][..], &bad].concat())
        .contains("'work list --format'"));
    assert!(ws
        .ok(&["status", "demo", "--format", "JSON"])
        .starts_with('{'));
    assert!(ws
        .ok(&["status", "demo", "--format", "text"])
        .contains("demo"));
}

/// #685: the status of a project follows its run.
#[test]
fn the_status_of_a_project_follows_its_run() {
    let shown = |ws: &Workspace, expected: &str| {
        let list = ws.json(&["list", "--format", "json"]);
        assert_eq!(list[0]["status"], expected, "{list}");
        let line = format!("demo\t{expected}\tdemo");
        assert!(ws.ok(&["list"]).contains(&line), "{line}");
        let status = ws.json(&["status", "demo", "--format", "json"]);
        assert_eq!(status["status"], expected, "{status}");
        let watch = ws.json(&["watch", "demo", "--format", "json"]);
        assert_eq!(watch["status"], expected, "{watch}");
    };
    let ws = Workspace::new("completed");
    ws.demo(&[]);
    shown(&ws, "active");
    ws.cli(&["run", "demo"], vec![vec![Chunk::text("done")]]);
    shown(&ws, "completed");

    let ws = Workspace::new("retried");
    ws.demo(&["--max-attempts", "1"]);
    ws.cli(&["run", "demo"], vec![]);
    shown(&ws, "completed");
    ws.ok(&["retry", "W-1", "-p", "demo", "--extra-attempts", "1"]);
    shown(&ws, "active");

    let ws = Workspace::new("canceled_project");
    ws.demo(&[]);
    ws.ok(&["cancel", "demo"]);
    shown(&ws, "canceled");
}

/// #686: next to the limit stands what counts against it. The planning item
/// does not.
#[test]
fn the_number_next_to_the_item_limit_is_the_one_that_counts() {
    let ws = Workspace::new("limit");
    ws.ok(&[
        "create",
        "--title",
        "demo",
        "--objective",
        "x",
        "--max-items",
        "1",
    ]);
    let planned = json!({"title": "Two", "description": "More.", "kind": "analysis"});
    let script = vec![
        vec![Chunk::tool(0, "c1", "work_add_item", &planned.to_string())],
        vec![Chunk::text("planned")],
    ];
    ws.cli(&["run", "demo", "--mode", "plan"], script);
    let items = ws.json(&["items", "demo", "--format", "json"]);
    assert_eq!(items.as_array().unwrap().len(), 2, "{items}");
    let text = ws.ok(&["status", "demo"]);
    assert!(text.contains("Items gesamt  : 1 / 1"), "{text}");
    let watch = ws.ok(&["watch", "demo"]);
    assert!(watch.contains("Items      : 1 / 1"), "{watch}");
    // Without a limit it is simply the number of items.
    let ws = Workspace::new("no_limit");
    ws.demo(&[]);
    assert!(ws.ok(&["status", "demo"]).contains("Items gesamt  : 1 / -"));
}
