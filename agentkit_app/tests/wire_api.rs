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
