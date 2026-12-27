//! The value of a `work` option through the whole executable (#390): once a
//! token is a value, nothing may read an option out of it again.

#![cfg(all(feature = "work", feature = "openai"))]

mod shell_model;

use std::path::{Path, PathBuf};
use std::process::Output;

use shell_model::agentkit;

/// A workspace, removed also when an assertion fails.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A workspace with project `demo` below `projects`; its item `W-1` has one
/// acceptance criterion and one attempt.
fn workspace(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_arguments_{name}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("items.json"),
        r#"[{"title": "Item", "description": "Synthetic.", "kind": "implementation",
             "acceptance_criteria": ["Keep me"]}]"#,
    )
    .unwrap();
    let created = work(
        &dir,
        "http://127.0.0.1:9",
        &[
            "create",
            "--title",
            "Demo",
            "--objective",
            "Synthetic.",
            "--dir",
            "projects",
            "--items",
            "items.json",
            "--max-attempts",
            "1",
            "--max-steps",
            "2",
        ],
    );
    assert!(created.status.success(), "{created:?}");
    TempDir(dir)
}

fn work(dir: &Path, url: &str, args: &[&str]) -> Output {
    agentkit(dir, url, &[&["work"], args].concat())
        .output()
        .unwrap()
}

fn journal(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("projects/demo/work.jsonl")).unwrap()
}

#[test]
fn a_title_cannot_clear_the_acceptance_criteria() {
    let dir = workspace("criteria");
    let edit = ["edit-item", "W-1", "-p", "demo", "--dir", "projects"];
    for title in [
        &["--title=--ctx=--clear-criteria"][..],
        &["--title", "--ctx=--clear-criteria"],
        // A frontend flag takes no attached text, so nothing hides in it.
        &["--title=T", "--no-graph=--clear-criteria"],
    ] {
        let _ = work(&dir.0, "http://127.0.0.1:9", &[&edit[..], title].concat());
        let journal = journal(&dir.0);
        let edited: Vec<&str> = journal
            .lines()
            .filter(|l| l.contains("WorkItemEdited") || l.contains("work_item_edited"))
            .collect();
        assert!(
            edited
                .iter()
                .all(|l| !l.contains("\"acceptance_criteria\":[]")),
            "{title:?}: {edited:?}"
        );
    }
    assert!(
        journal(&dir.0).contains("\"--ctx=--clear-criteria\""),
        "the attached title did not arrive as written"
    );
}

/// `--yes` hidden in a value would start shell commands without approval.
/// Stdin is empty, so every prompt is refused.
#[test]
fn a_directory_value_cannot_approve_shell_commands() {
    let url = shell_model::serve();
    let dir = workspace("approval");
    let marker = dir.0.join("marker.txt");
    for value in [&["--dir", "--system=--yes"][..], &["--dir=--system=--yes"]] {
        let args = [&["run", "demo"], value, &["--dir", "projects"]].concat();
        let o = work(&dir.0, &url, &args);
        assert!(!marker.exists(), "{value:?} approved a command: {o:?}");
    }

    // The same run with a real `-y` does create the file.
    let dir = workspace("approval_control");
    let o = work(&dir.0, &url, &["run", "demo", "--dir", "projects", "-y"]);
    assert!(dir.0.join("marker.txt").exists(), "{o:?}");
}

/// A frontend option without its value must not swallow `--dry-run` (#394).
#[test]
fn a_frontend_option_without_a_value_stops_the_run() {
    let url = shell_model::serve();
    let dir = workspace("missing_frontend_value");
    let before = journal(&dir.0);
    for option in ["--trace", "--ctx", "--protect-paths", "--system-file"] {
        for verb in ["run", "resume"] {
            let args = [verb, "demo", "--dir", "projects", "-y", option, "--dry-run"];
            let o = work(&dir.0, &url, &args);
            let err = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(1), "{args:?}: {err}");
            assert!(
                err.contains(&format!("Missing value for '{option}'")),
                "{args:?}: {err}"
            );
        }
    }
    assert_eq!(before, journal(&dir.0), "a run started");
    assert!(!dir.0.join("marker.txt").exists());
}

#[test]
fn a_wrong_or_missing_frontend_value_stops_the_run() {
    let url = shell_model::serve();
    let dir = workspace("wrong_frontend_value");
    let before = journal(&dir.0);
    let args = ["run", "demo", "--dir", "projects", "-y"];
    for wrong in [&["--ctx-budget", "abc"][..], &["--protect-paths"]] {
        let o = work(&dir.0, &url, &[&args[..], wrong].concat());
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(1), "{wrong:?}: {err}");
        assert!(err.contains(wrong[0]), "{wrong:?}: {err}");
    }
    assert_eq!(before, journal(&dir.0), "a run started");
}

#[test]
fn an_unreadable_system_file_stops_the_run() {
    let url = shell_model::serve();
    let dir = workspace("system_file");
    let before = journal(&dir.0);
    let args = ["run", "demo", "--dir", "projects", "-y"];
    let o = work(
        &dir.0,
        &url,
        &[&args[..], &["--system-file", "gone.txt"]].concat(),
    );
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(1), "{err}");
    assert!(err.contains("gone.txt"), "{err}");
    assert_eq!(before, journal(&dir.0), "a run started");
}

/// The scans for process flags run before the `work` verb is dispatched.
#[test]
fn process_flags_inside_work_option_values_do_nothing() {
    let dir = workspace("process_flags");
    for flag in ["--version", "-V", "--upgrade", "--sandbox"] {
        for title in [vec!["--title", flag], vec![&format!("--title={flag}")]] {
            let args = [&["create"], &title[..], &["--objective", "Synthetic."]].concat();
            let o = work(&dir.0, "http://127.0.0.1:9", &args);
            let out = String::from_utf8_lossy(&o.stdout);
            assert!(
                !out.starts_with("agentkit "),
                "{args:?} printed the version"
            );
            if o.status.success() {
                assert!(out.starts_with(flag.trim_start_matches('-').to_lowercase().as_str()));
            } else {
                // Refused by the work CLI, not by an earlier scan.
                let err = String::from_utf8_lossy(&o.stderr);
                assert!(err.contains("'--title'"), "{args:?}: {err}");
            }
        }
    }
}
