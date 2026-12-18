//! Der Prozess-Vertrag der Kommandozeile: Exit-Code und Kanal (stdout oder
//! stderr) der gebauten Binary. Eingefroren vor dem Zerlegen von
//! `src/bin/agentkit.rs`; die Werte sind am Stand davor gemessen.
//! Eigenes `AGENTKIT_HOME`, eigenes Arbeitsverzeichnis, stdin geschlossen —
//! kein Netz.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn agentkit(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .args(args)
        .env("AGENTKIT_HOME", dir.join("home"))
        // Ein Anbieter aus der Umgebung des Testlaufs änderte das Parsen.
        .env_remove("AGENTKIT_PROVIDER")
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("agentkit startet")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_vertrag_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Die Fixture mit der Versionsnummer dieses Builds statt des Platzhalters.
fn golden(text: &str) -> String {
    text.replace("\r\n", "\n").replacen(
        "agentkit <VERSION> ",
        &format!("agentkit {} ", env!("CARGO_PKG_VERSION")),
        1,
    )
}

#[test]
fn unbekannte_option_exit_3_auf_stderr() {
    let dir = tmp("bogus");
    let o = agentkit(&dir, &["--bogus"]);
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(stdout(&o), "");
    assert_eq!(
        stderr(&o),
        "[ERROR] Unbekannte Option --bogus. (Gehört der Text zum Auftrag, ein `--` davor \
         setzen.)\n        Alle Optionen: agentkit --help\n"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn completions_ohne_bekannte_shell_exit_3_auf_stderr() {
    let dir = tmp("completions_xyz");
    let o = agentkit(&dir, &["completions", "xyz"]);
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(stdout(&o), "");
    assert_eq!(
        stderr(&o),
        "Nutzung: agentkit completions <bash|zsh|fish|powershell>\n\
         [ERROR] unbekannte Shell: xyz\n"
    );
    let o = agentkit(&dir, &["completions"]);
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(stdout(&o), "");
    assert_eq!(
        stderr(&o),
        "Nutzung: agentkit completions <bash|zsh|fish|powershell>\n"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn version_exit_0_auf_stdout() {
    let dir = tmp("version");
    for flag in ["-V", "--version"] {
        let o = agentkit(&dir, &[flag]);
        assert_eq!(o.status.code(), Some(0), "{flag}");
        assert_eq!(
            stdout(&o),
            format!("agentkit {}\n", env!("CARGO_PKG_VERSION")),
            "{flag}"
        );
        assert_eq!(stderr(&o), "", "{flag}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn hilfe_exit_0_auf_stdout() {
    let dir = tmp("hilfe");
    for (args, fixture) in [
        (
            &["--help"][..],
            include_str!("../src/bin/agentkit/golden/hilfe_kurz.txt"),
        ),
        (
            &["--help", "all"][..],
            include_str!("../src/bin/agentkit/golden/hilfe_alle.txt"),
        ),
    ] {
        let o = agentkit(&dir, args);
        assert_eq!(o.status.code(), Some(0), "{args:?}");
        assert!(stdout(&o) == golden(fixture), "{args:?}: stdout ≠ Fixture");
        assert_eq!(stderr(&o), "", "{args:?}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn completions_bash_exit_0_auf_stdout() {
    let dir = tmp("completions_bash");
    let o = agentkit(&dir, &["completions", "bash"]);
    assert_eq!(o.status.code(), Some(0));
    assert!(
        stdout(&o)
            == golden(include_str!(
                "../src/bin/agentkit/golden/completions_bash.txt"
            )),
        "stdout ≠ Fixture"
    );
    assert_eq!(stderr(&o), "");
    std::fs::remove_dir_all(&dir).ok();
}

/// Die Antwort auf stdout, der Status auf stderr — auch ohne Terminal.
#[test]
fn demo_one_shot_exit_0_antwort_auf_stdout() {
    let dir = tmp("demo");
    let o = agentkit(&dir, &["--demo", "-p", "hallo"]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(
        out.starts_with("Demo-Modus (kein Netz): Ich habe »hallo« erhalten."),
        "{out}"
    );
    assert!(
        !out.contains("» Modell"),
        "Status gehört nach stderr: {out}"
    );
    assert!(
        stderr(&o).contains("» Modell: demo (kein Netz)"),
        "{}",
        stderr(&o)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn repl_announces_dry_run_on_stderr() {
    let dir = tmp("repl_dry_run");
    let o = agentkit(&dir, &["--demo", "--repl", "--dry-run"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stderr(&o).contains("[INFO] Dry-run active"));
    assert!(!stdout(&o).contains("[INFO] Dry-run active"));
    std::fs::remove_dir_all(&dir).ok();
}
