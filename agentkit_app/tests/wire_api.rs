//! `OPENAI_WIRE_API` beim Start: ein Tippfehler oder `responses` auf dem
//! Azure-Pfad bricht ab, statt still beim nächsten Anbieter, im Demo-Modus oder
//! bei Chat Completions zu landen — aber nur, wenn der OpenAI- bzw. Azure-Pfad
//! überhaupt gebaut wird. Kein Netz: der Abbruch kommt vor dem ersten
//! Modell-Aufruf, der Demo-Lauf braucht keins.

#![cfg(feature = "openai")]

use std::process::{Command, Stdio};

/// Startet agentkit in einem eigenen Ordner mit genau diesen Variablen.
fn run(name: &str, env: &[(&str, &str)], args: &[&str]) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!("agentkit_wire_api_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.args(args)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env_remove("AGENTKIT_PROVIDER")
        .current_dir(&dir)
        .stdin(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let o = cmd.output().expect("agentkit startet");
    std::fs::remove_dir_all(&dir).ok();
    o
}

/// Tippfehler im Leitungsformat; der OpenAI-Pfad wäre eingerichtet — ohne die
/// Prüfung liefe die automatische Wahl an ihm vorbei.
const TYPO: &[(&str, &str)] = &[
    ("OPENAI_WIRE_API", "respones"),
    ("OPENAI_BASE_URL", "http://127.0.0.1:9/v1"),
];

fn assert_exit_3(o: &std::process::Output, message: &str) {
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(3), "{stderr}");
    assert_eq!(o.stdout, b"");
    assert!(stderr.contains(message), "{stderr}");
}

#[test]
fn invalid_openai_wire_api_exits_3() {
    assert_exit_3(
        &run("main", TYPO, &["-p", "hallo"]),
        "OPENAI_WIRE_API: unbekannter Wert »respones« (chat | responses)",
    );
}

/// Der Demo-Modus baut keinen OpenAI-Pfad — der Tippfehler stört ihn nicht.
#[test]
fn invalid_openai_wire_api_does_not_stop_demo() {
    let o = run("demo", TYPO, &["--demo", "-p", "hallo"]);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Azure spricht nur Chat Completions: `--wire-api responses` bricht ab statt
/// still Chat zu senden.
#[test]
fn azure_with_responses_exits_3() {
    let env = [
        ("AZURE_OPENAI_ENDPOINT", "http://127.0.0.1:9"),
        ("AZURE_OPENAI_API_KEY", "k"),
        ("AZURE_OPENAI_DEPLOYMENT", "d"),
    ];
    let args = [
        "--provider",
        "azure",
        "--wire-api",
        "responses",
        "-p",
        "hallo",
    ];
    assert_exit_3(&run("azure", &env, &args), "Azure-Pfad");
}

/// Anbieter `openai/responses` ist fest auf der Responses API: ein
/// ausdrückliches `--wire-api chat` dazu bricht ab statt still zu überstimmen.
#[test]
fn openai_responses_with_wire_api_chat_exits_3() {
    let env = [("OPENAI_BASE_URL", "http://127.0.0.1:9/v1")];
    let args = [
        "--provider",
        "openai/responses",
        "--wire-api",
        "chat",
        "-p",
        "hallo",
    ];
    assert_exit_3(&run("responses_chat", &env, &args), "openai/responses");
}

/// Derselbe Widerspruch über einen Modell-Eintrag der Config (`--model sol`).
#[test]
fn model_entry_openai_responses_with_wire_api_chat_exits_3() {
    let dir = std::env::temp_dir().join(format!("agentkit_wire_api_home_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.json"),
        r#"{"models": {"sol": {"provider": "openai/responses", "model": "m-sol"}}}"#,
    )
    .unwrap();
    let home = dir.to_string_lossy().to_string();
    let env = [
        ("OPENAI_BASE_URL", "http://127.0.0.1:9/v1"),
        ("AGENTKIT_HOME", home.as_str()),
    ];
    let args = ["--model", "sol", "--wire-api", "chat", "-p", "hallo"];
    let o = run("model_entry", &env, &args);
    std::fs::remove_dir_all(&dir).ok();
    assert_exit_3(&o, "openai/responses");
}

/// Das TUI prüft vor dem Terminal: derselbe Widerspruch endet mit Exit 3,
/// statt das Terminal zu übernehmen.
#[cfg(feature = "tui")]
#[test]
fn tui_openai_responses_with_wire_api_chat_exits_3() {
    let env = [("OPENAI_BASE_URL", "http://127.0.0.1:9/v1")];
    let args = [
        "--tui",
        "--provider",
        "openai/responses",
        "--wire-api",
        "chat",
    ];
    assert_exit_3(&run("tui", &env, &args), "openai/responses");
}

/// Removes the temp dir of a test even when an assertion fails.
#[cfg(feature = "work")]
struct TempDir(std::path::PathBuf);

#[cfg(feature = "work")]
impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// `agentkit work run --provider openai` without OpenAI configuration but with
/// Azure variables set: exits 3 like the main CLI headless, instead of the
/// automatic selection silently handing the work to Azure. No network: the exit
/// comes before the first model call and before `WorkStore::open`.
#[cfg(feature = "work")]
#[test]
fn work_run_with_unconfigured_named_provider_exits_3() {
    let dir = TempDir(
        std::env::temp_dir().join(format!("agentkit_work_provider_gap_{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&dir.0);
    std::fs::create_dir_all(&dir.0).unwrap();
    let ws = dir.0.to_string_lossy().to_string();
    // Isolated home, no OpenAI/Anthropic variables, dummy Azure variables
    // (synthetic, never used).
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_agentkit"))
            .args(args)
            .env("AGENTKIT_HOME", dir.0.join("home"))
            .env_remove("AGENTKIT_PROVIDER")
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENAI_BASE_URL")
            .env_remove("OPENAI_MODEL")
            .env_remove("OPENAI_WIRE_API")
            .env_remove("ANTHROPIC_API_KEY")
            .env("AZURE_OPENAI_ENDPOINT", "http://127.0.0.1:9")
            .env("AZURE_OPENAI_API_KEY", "dummy")
            .env("AZURE_OPENAI_DEPLOYMENT", "dummy")
            .current_dir(&dir.0)
            .stdin(Stdio::null())
            .output()
            .expect("agentkit startet")
    };

    let created = run(&[
        "work",
        "create",
        "--title",
        "Anbieter",
        "--objective",
        "Synthetisches Vorhaben.",
        "-w",
        &ws,
    ]);
    let stderr = String::from_utf8_lossy(&created.stderr);
    assert_eq!(created.status.code(), Some(0), "{stderr}");
    let project_id = String::from_utf8_lossy(&created.stdout).trim().to_string();

    let o = run(&[
        "work",
        "run",
        &project_id,
        "-w",
        &ws,
        "-y",
        "--provider",
        "openai",
    ]);
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("[ERROR] Anbieter »openai« ist nicht eingerichtet:"),
        "{stderr}"
    );
    let work_dir = dir.0.join(".agentkit").join("work");
    assert!(
        work_dir.is_dir(),
        "work store missing: {}",
        work_dir.display()
    );
    let project_dir = work_dir.join(&project_id);
    assert!(
        project_dir.is_dir(),
        "project dir missing: {}",
        project_dir.display()
    );
    assert!(
        !project_dir.join("work.lock").exists(),
        "work.lock left behind"
    );
}
