//! `agentkit work run`/`resume` without any model provider: exit 3 instead of
//! demo mode, whose scripted answers could complete items (#391). No network:
//! the check comes before the first model call.

#![cfg(feature = "work")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Removes the temp dir of the test even when an assertion fails.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// Starts agentkit in `dir` with an isolated home and no provider variable.
fn agentkit(dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_uppercase();
        if ["AZURE_OPENAI", "OPENAI", "ANTHROPIC", "AGENTKIT"]
            .iter()
            .any(|prefix| upper.starts_with(prefix))
        {
            cmd.env_remove(name);
        }
    }
    cmd.args(args)
        .env("AGENTKIT_HOME", dir.join("home"))
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("agentkit starts")
}

#[test]
fn work_run_and_resume_without_a_provider_exit_3_unless_demo_is_asked_for() {
    let dir = TempDir(
        std::env::temp_dir().join(format!("agentkit_work_no_provider_{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();

    let created = agentkit(
        &dir.0,
        &[
            "work",
            "create",
            "--title",
            "No provider",
            "--objective",
            "Synthetic project.",
        ],
    );
    let stderr = String::from_utf8_lossy(&created.stderr);
    assert_eq!(created.status.code(), Some(0), "{stderr}");
    let id = String::from_utf8_lossy(&created.stdout).trim().to_string();
    let project = dir.0.join(".agentkit").join("work").join(&id);
    let journal = || std::fs::read(project.join("work.jsonl")).unwrap();
    let before = journal();

    for verb in ["run", "resume"] {
        for provider in [&[][..], &["--provider", "auto"]] {
            let args = [&["work", verb, &id, "-y"], provider].concat();
            let o = agentkit(&dir.0, &args);
            let stderr = String::from_utf8_lossy(&o.stderr);
            assert_eq!(o.status.code(), Some(3), "{args:?}: {stderr}");
            assert!(o.stdout.is_empty(), "{args:?}");
            assert!(
                stderr.contains("[ERROR] No model provider is set up"),
                "{args:?}: {stderr}"
            );
        }
    }
    assert_eq!(before, journal(), "the project was touched");

    for demo in [&["--demo"][..], &["--provider", "demo"]] {
        let args = [&["work", "run", &id, "-y"], demo].concat();
        let o = agentkit(&dir.0, &args);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert_ne!(o.status.code(), Some(3), "{args:?}: {stderr}");
    }
    assert_ne!(before, journal(), "the demo run did not start");
}
