//! `agentkit work run --provider openai` without OpenAI configuration but with
//! Azure variables set: exits 3 like the main CLI headless, instead of the
//! automatic selection silently handing the work to Azure. No network: the exit
//! comes before the first model call and before `WorkStore::open`.

#![cfg(all(feature = "work", feature = "openai"))]

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Runs agentkit in `dir` with an isolated home, without any OpenAI/Anthropic
/// variables and with dummy Azure variables (synthetic, never used).
fn run(dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.args(args)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env_remove("AGENTKIT_PROVIDER")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_BASE_URL")
        .env_remove("OPENAI_MODEL")
        .env_remove("OPENAI_WIRE_API")
        .env_remove("ANTHROPIC_API_KEY")
        .env("AZURE_OPENAI_ENDPOINT", "http://127.0.0.1:9")
        .env("AZURE_OPENAI_API_KEY", "dummy")
        .env("AZURE_OPENAI_DEPLOYMENT", "dummy")
        .current_dir(dir)
        .stdin(Stdio::null());
    cmd.output().expect("agentkit startet")
}

#[test]
fn work_run_with_unconfigured_named_provider_exits_3() {
    let dir =
        std::env::temp_dir().join(format!("agentkit_work_provider_gap_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = dir.to_string_lossy().to_string();

    let created = run(
        &dir,
        &[
            "work",
            "create",
            "--title",
            "Anbieter",
            "--objective",
            "Synthetisches Vorhaben.",
            "-w",
            &ws,
        ],
    );
    let stderr = String::from_utf8_lossy(&created.stderr);
    assert_eq!(created.status.code(), Some(0), "{stderr}");
    let project_id = String::from_utf8_lossy(&created.stdout).trim().to_string();

    let o = run(
        &dir,
        &[
            "work",
            "run",
            &project_id,
            "-w",
            &ws,
            "-y",
            "--provider",
            "openai",
        ],
    );
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("[ERROR] Anbieter »openai« ist nicht eingerichtet:"),
        "{stderr}"
    );
    let locks: Vec<_> = walk(&dir)
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "work.lock"))
        .collect();
    assert!(locks.is_empty(), "work.lock left behind: {locks:?}");
    std::fs::remove_dir_all(&dir).ok();
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(walk(&path));
        } else {
            found.push(path);
        }
    }
    found
}
