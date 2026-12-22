//! What the work CLI refuses before it touches a project: project IDs that
//! lead out of the work root (#393).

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
        "--title",
        title,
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
