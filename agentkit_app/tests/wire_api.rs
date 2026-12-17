//! `OPENAI_WIRE_API` mit Tippfehler: der Prozess bricht ab, statt still beim
//! nächsten Anbieter oder im Demo-Modus zu landen. Kein Netz — der Abbruch
//! kommt vor dem ersten Modell-Aufruf.

#![cfg(feature = "openai")]

use std::process::{Command, Stdio};

/// Startet agentkit mit ungültigem `OPENAI_WIRE_API` in einem eigenen Ordner.
fn mit_tippfehler(name: &str, args: &[&str]) -> std::process::Output {
    let dir = std::env::temp_dir().join(format!("agentkit_wire_api_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .args(args)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env_remove("AGENTKIT_PROVIDER")
        .env("OPENAI_WIRE_API", "respones")
        // Der OpenAI-Pfad wäre eingerichtet; ohne die Prüfung liefe die
        // automatische Wahl an ihm vorbei.
        .env("OPENAI_BASE_URL", "http://127.0.0.1:9/v1")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .expect("agentkit startet");
    std::fs::remove_dir_all(&dir).ok();
    o
}

fn pruefe_abbruch(o: &std::process::Output) {
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(o.stdout, b"");
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stderr.contains("OPENAI_WIRE_API: unbekannter Wert »respones« (chat | responses)"),
        "{stderr}"
    );
}

#[test]
fn ungueltiges_openai_wire_api_exit_3() {
    pruefe_abbruch(&mit_tippfehler("haupt", &["-p", "hallo"]));
}

/// `agentkit work` läuft vor dem Hauptparser — die Prüfung gilt dort auch.
#[test]
fn ungueltiges_openai_wire_api_auch_bei_work() {
    pruefe_abbruch(&mit_tippfehler("work", &["work", "list"]));
}
