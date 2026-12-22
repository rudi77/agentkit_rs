//! What the work CLI refuses before it touches a project: project IDs that
//! lead out of the work root (#393) and options without their value (#394).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, ExitCode, Llm};
use agentkit_work::{dispatch_with_io, LlmBuilder, WorkCliDeps};

/// A temporary directory, removed also when an assertion fails.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NR: AtomicUsize = AtomicUsize::new(0);
        let nr = NR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "agentkit_work_args_{name}_{}_{nr}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs the CLI and also returns how often it asked for an LLM: `run` builds
/// it before the store opens, so 0 means no executor was started.
fn run_cli(argv: &[&str]) -> (ExitCode, String, String, usize) {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let llm_calls = AtomicUsize::new(0);
    let llm = |_: &str, _: bool| {
        llm_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(FakeLlm::new(vec![])) as Arc<dyn Llm>)
    };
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
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = dispatch_with_io(&argv, deps, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
        llm_calls.into_inner(),
    )
}

/// Creates a project under the work root `root` and returns its ID.
fn create(root: &Path, title: &str) -> String {
    let dir = root.to_str().unwrap();
    let (code, out, err, _) = run_cli(&[
        "create",
        &format!("--title={title}"),
        "--objective",
        "Synthetic project.",
        "--dir",
        dir,
    ]);
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    out.trim().to_string()
}

fn journal(project: &Path) -> Vec<u8> {
    std::fs::read(project.join("work.jsonl")).unwrap()
}

/// `../x` and an absolute path name a real project outside the work root, so
/// only the check on the ID can refuse them.
#[test]
fn every_subcommand_refuses_a_project_id_that_leaves_the_work_root() {
    let tmp = TempDir::new("escape");
    let outside = tmp.0.join("outside");
    let root = tmp.0.join("root");
    std::fs::create_dir_all(&root).unwrap();
    let id = create(&outside, "Demo");
    let project = outside.join(&id);
    let before = journal(&project);

    let relative = format!("../outside/{id}");
    let absolute = project.to_str().unwrap().to_string();
    let root = root.to_str().unwrap();
    for bad in [relative.as_str(), absolute.as_str()] {
        let by_position: [&[&str]; 11] = [
            // `--demo`: AGENTKIT_PROVIDER of the environment plays no part.
            &["run", "-y", "--demo"],
            &["resume", "-y", "--demo"],
            &["status"],
            &["items"],
            &["events"],
            &["watch", "--format", "json"],
            &["pause"],
            &["cancel"],
            &["cleanup", "--dry-run"],
            &["budget", "--max-steps", "3"],
            &["migrate"],
        ];
        let mut calls: Vec<Vec<&str>> = by_position
            .iter()
            .map(|c| [&c[..1], &[bad], &c[1..]].concat())
            .collect();
        calls.push(vec!["add-items", bad, "--items", "missing.json"]);
        for cmd in ["retry", "approve", "delete-item"] {
            calls.push(vec![cmd, "W-1", "-p", bad]);
        }
        calls.push(vec!["reject", "W-1", "-p", bad, "--reason", "r"]);
        calls.push(vec!["edit-item", "W-1", "-p", bad, "--title", "t"]);

        for call in calls {
            let argv = [call.as_slice(), &["--dir", root]].concat();
            let (code, out, err, llm_calls) = run_cli(&argv);
            assert_eq!(code, ExitCode::GeneralError, "{argv:?}");
            assert!(out.is_empty(), "{argv:?} stdout: {out}");
            assert!(
                err.contains(&format!("Invalid project ID '{bad}'")),
                "{argv:?} stderr: {err}"
            );
            assert_eq!(llm_calls, 0, "{argv:?}");
        }
    }
    assert_eq!(before, journal(&project), "the outside project changed");
}

#[test]
fn every_id_that_create_assigns_can_be_opened() {
    let tmp = TempDir::new("created_ids");
    let root = tmp.0.to_str().unwrap();
    for (title, expected) in [
        ("Größe & Öko", "gr-e-ko"),
        ("Größe & Öko", "gr-e-ko-2"),
        ("---", "projekt"),
        ("Release 1.2", "release-1-2"),
    ] {
        let id = create(&tmp.0, title);
        assert_eq!(id, expected);
        let (code, _, err, _) = run_cli(&["status", &id, "--dir", root]);
        assert_eq!(code, ExitCode::Success, "{id} stderr: {err}");
    }
}

/// A forgotten value must not swallow the switch behind it: `--dry-run` would
/// be lost and the run would start with writing tools.
#[test]
fn run_and_resume_refuse_a_missing_option_value_before_the_project_opens() {
    let tmp = TempDir::new("missing_value");
    let root = tmp.0.to_str().unwrap();
    let id = create(&tmp.0, "Demo");
    let before = journal(&tmp.0.join(&id));
    for verb in ["run", "resume"] {
        for option in [
            "--format",
            "--max-steps",
            "--parallel",
            "--strategy",
            "--mode",
            "--provider",
            "-w",
        ] {
            let argv = [verb, &id, "--dir", root, option, "--dry-run"];
            let (code, out, err, llm_calls) = run_cli(&argv);
            assert_eq!(code, ExitCode::GeneralError, "{argv:?}");
            assert!(out.is_empty(), "{argv:?} stdout: {out}");
            assert!(
                err.contains(&format!("Missing value for '{option}'")),
                "{argv:?} stderr: {err}"
            );
            assert_eq!(llm_calls, 0, "{argv:?} started an executor");
        }
    }
    assert_eq!(before, journal(&tmp.0.join(&id)));
}

#[test]
fn other_subcommands_refuse_a_missing_option_value_too() {
    for argv in [
        &["create", "--title", "--objective", "Goal"][..],
        &["reject", "W-1", "-p", "demo", "--reason", "--swarm"],
        &["status", "demo", "--format", "--dir"],
        &["list", "--dir"],
    ] {
        let (code, out, err, _) = run_cli(argv);
        assert_eq!(code, ExitCode::GeneralError, "{argv:?}");
        assert!(out.is_empty(), "{argv:?} stdout: {out}");
        assert!(err.contains("Missing value"), "{argv:?} stderr: {err}");
    }
}

/// The attached form is explicit, so the value may start with a dash.
#[test]
fn an_attached_value_may_start_with_a_dash() {
    let tmp = TempDir::new("attached_value");
    let dir = format!("--dir={}", tmp.0.display());
    let (code, out, err, _) = run_cli(&["create", "--title=--no-graph", "--objective=-a=b", &dir]);
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert_eq!(out.trim(), "no-graph");
    let state = agentkit_work::WorkStore::open_read_only(tmp.0.join("no-graph")).unwrap();
    let project = state.project.unwrap();
    assert_eq!(project.title, "--no-graph");
    assert_eq!(project.objective, "-a=b");
}

/// `--yes=--dry-run` must not run with approval and without the dry run.
#[test]
fn a_switch_with_a_value_and_an_empty_value_are_refused_before_the_project_opens() {
    let tmp = TempDir::new("switch_value");
    let root = tmp.0.to_str().unwrap();
    let id = create(&tmp.0, "Demo");
    let before = journal(&tmp.0.join(&id));
    for (option, message) in [
        (
            &["--yes=--dry-run"][..],
            "Option '--yes' in 'work run' takes no value",
        ),
        (
            &["--dry-run=false"],
            "Option '--dry-run' in 'work run' takes no value",
        ),
        (&["--format="], "Missing value for '--format'"),
        (&["--format", ""], "Missing value for '--format'"),
        (&["--strategy="], "Missing value for '--strategy'"),
        (&["--workspace= "], "Missing value for '--workspace'"),
    ] {
        let argv = [&["run", &id, "--dir", root], option].concat();
        let (code, _, err, llm_calls) = run_cli(&argv);
        assert_eq!(code, ExitCode::GeneralError, "{argv:?}");
        assert!(err.contains(message), "{argv:?} stderr: {err}");
        assert_eq!(llm_calls, 0, "{argv:?}");
    }
    assert_eq!(before, journal(&tmp.0.join(&id)));
}
