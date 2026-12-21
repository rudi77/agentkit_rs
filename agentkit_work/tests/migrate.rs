//! `agentkit work migrate` through the CLI, with the registry this build
//! ships. The upgrade of an older format itself is tested in
//! `src/store/journal.rs`: only there does a synthetic older version exist.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, ExitCode, Llm};
use agentkit_work::{dispatch_with_io, LlmBuilder, WorkCliDeps, JOURNAL_FILE};
use serde_json::Value;

fn tmp_dir(name: &str) -> std::path::PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_migrate_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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

fn run_cli(parts: &[&str]) -> (ExitCode, String, String) {
    let argv: Vec<String> = parts.iter().map(|s| s.to_string()).collect();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = dispatch_with_io(&argv, deps(), &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

/// Creates a project under `root` and returns its ID.
fn create(root: &str) -> String {
    let (code, out, err) = run_cli(&[
        "create",
        "--title",
        "Migrate me",
        "--objective",
        "o",
        "--dir",
        root,
    ]);
    assert_eq!(code, ExitCode::Success, "{err}");
    out.lines().next().unwrap().trim().to_string()
}

fn files_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn migrate_on_a_current_journal_changes_nothing() {
    let root = tmp_dir("current");
    let root_s = root.to_str().unwrap();
    let id = create(root_s);
    let journal = root.join(&id).join(JOURNAL_FILE);
    let before = std::fs::read(&journal).unwrap();
    let files_before = files_in(&root.join(&id));

    let (code, out, err) = run_cli(&["migrate", &id, "--dir", root_s]);
    assert_eq!(code, ExitCode::Success, "{err}");
    assert!(out.contains("already at schema_version '1'"), "{out}");
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    assert_eq!(
        files_in(&root.join(&id)),
        files_before,
        "no backup, no lock"
    );

    let (code, out, err) = run_cli(&["migrate", &id, "--dir", root_s, "--format", "json"]);
    assert_eq!(code, ExitCode::Success, "{err}");
    let doc: Value = serde_json::from_str(out.trim()).expect("exactly one JSON document");
    assert_eq!(doc["migrated"], false);
    assert_eq!(doc["to"], "1");
    assert_eq!(doc["backup"], Value::Null);
    assert_eq!(doc["from"], Value::Array(vec![]));
}

#[test]
fn migrate_refuses_an_unknown_version_like_every_other_command() {
    let root = tmp_dir("unknown");
    let root_s = root.to_str().unwrap();
    let id = create(root_s);
    let journal = root.join(&id).join(JOURNAL_FILE);
    let mut text = std::fs::read_to_string(&journal).unwrap();
    text.push_str(
        r#"{"schema_version":"99","seq":1000,"at":0,"event":{"kind":"from_the_future"}}"#,
    );
    text.push('\n');
    std::fs::write(&journal, &text).unwrap();

    let (code, _, err) = run_cli(&["migrate", &id, "--dir", root_s]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("schema_version '99' unknown"), "{err}");
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), text);
    assert!(
        !files_in(&root.join(&id))
            .iter()
            .any(|f| f.ends_with(".bak")),
        "no backup for a refused journal"
    );

    let (code, _, err) = run_cli(&["status", &id, "--dir", root_s]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("schema_version '99' unknown"), "{err}");
}

#[test]
fn migrate_needs_an_existing_project_and_exactly_one_id() {
    let root = tmp_dir("missing");
    let root_s = root.to_str().unwrap();

    let (code, _, err) = run_cli(&["migrate", "nope", "--dir", root_s]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("Project 'nope' not found"), "{err}");
    assert!(
        files_in(&root).is_empty(),
        "nothing created for a missing project"
    );

    let (code, _, err) = run_cli(&["migrate", "--dir", root_s]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("Usage: agentkit work migrate"), "{err}");
}

#[test]
fn migrate_never_touches_the_journal_of_a_locked_project() {
    let root = tmp_dir("locked");
    let root_s = root.to_str().unwrap();
    let id = create(root_s);
    let lock = root.join(&id).join("work.lock");
    std::fs::write(&lock, "4242").unwrap();

    let (code, _, err) = run_cli(&["migrate", &id, "--dir", root_s]);
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("4242"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&lock).unwrap(),
        "4242",
        "lock untouched"
    );
}

#[test]
fn help_lists_migrate() {
    let (code, out, _) = run_cli(&["--help"]);
    assert_eq!(code, ExitCode::Success);
    assert!(out.contains("migrate <project-id>"), "{out}");
}
