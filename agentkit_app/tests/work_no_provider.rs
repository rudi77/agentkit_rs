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

/// Starts agentkit in `dir` with an isolated home, `env` and no other provider
/// variable.
fn agentkit_with(dir: &Path, env: &[(&str, &str)], args: &[&str]) -> Output {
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
        .envs(env.iter().copied())
        .env("AGENTKIT_HOME", dir.join("home"))
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("agentkit starts")
}

fn agentkit(dir: &Path, args: &[&str]) -> Output {
    agentkit_with(dir, &[], args)
}

/// Creates a project in `dir` and returns its ID.
fn create(dir: &Path) -> String {
    let created = agentkit(
        dir,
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
    String::from_utf8_lossy(&created.stdout).trim().to_string()
}

/// An unfilled variable is no key, for every provider `auto` can choose.
#[cfg(feature = "openai")]
#[test]
fn empty_keys_count_as_missing() {
    let dir = TempDir(
        std::env::temp_dir().join(format!("agentkit_work_empty_keys_{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let id = create(&dir.0);
    let azure = [
        ("AZURE_OPENAI_ENDPOINT", "http://127.0.0.1:9"),
        ("AZURE_OPENAI_API_KEY", " "),
        ("AZURE_OPENAI_DEPLOYMENT", "d"),
    ];
    for env in [
        &[("OPENAI_API_KEY", "")][..],
        &[("OPENAI_API_KEY", ""), ("OPENAI_BASE_URL", "")],
        &[("ANTHROPIC_API_KEY", "")],
        &azure,
    ] {
        let o = agentkit_with(&dir.0, env, &["work", "run", &id, "-y"]);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert_eq!(o.status.code(), Some(3), "{env:?}: {stderr}");
        assert!(stderr.contains("No model provider is set up"), "{stderr}");
    }
}

#[test]
fn work_run_and_resume_without_a_provider_exit_3_unless_demo_is_asked_for() {
    let dir = TempDir(
        std::env::temp_dir().join(format!("agentkit_work_no_provider_{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();

    let id = create(&dir.0);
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

    // Each explicit choice starts the run by itself.
    let demo_env = [("AGENTKIT_PROVIDER", "demo")];
    for (env, demo) in [
        (&[][..], &["--demo"][..]),
        (&[], &["--provider", "demo"]),
        (&demo_env, &[]),
    ] {
        let id = create(&dir.0);
        let args = [&["work", "run", &id, "-y"], demo].concat();
        let o = agentkit_with(&dir.0, env, &args);
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(
            stderr.contains("[work] W-1"),
            "{env:?} {args:?} started no attempt: {stderr}"
        );
    }
}
