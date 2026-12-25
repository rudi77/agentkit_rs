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

/// `--tui` in a build without the TUI fails like every other missing feature,
/// and the refused start is no session: no hook runs.
#[cfg(not(feature = "tui"))]
#[test]
fn tui_in_a_build_without_it_exits_1_before_the_session_hooks() {
    let dir = tmp("no_tui");
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(
        dir.join("home/hooks.json"),
        r#"{"session_start": [{"command": "echo x > started.txt"}]}"#,
    )
    .unwrap();
    let o = agentkit(&dir, &["--demo", "--tui"]);
    assert_eq!(o.status.code(), Some(1), "{}", stderr(&o));
    assert_eq!(stdout(&o), "");
    assert!(stderr(&o).contains("kein TUI"), "{}", stderr(&o));
    assert!(!dir.join("started.txt").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// An unknown name in `--tools` is reported, not swallowed.
#[test]
fn tools_reports_unknown_names_on_stderr() {
    let dir = tmp("tools_unknown");
    let o = agentkit(
        &dir,
        &["--demo", "--tools", "calculator,gibtsnicht", "-p", "hi"],
    );
    assert!(stderr(&o).contains("--tools"), "{}", stderr(&o));
    assert!(stderr(&o).contains("gibtsnicht"), "{}", stderr(&o));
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

/// JSON retry with `--session`: every attempt starts from the original session
/// state. The demo model never answers in JSON, so both attempts fail and the
/// file ends up with the original history plus the LAST attempt only.
#[test]
fn json_retry_with_session_starts_from_original_state() {
    let dir = tmp("json_retry_session");
    let session = dir.join("session.json");
    let session = session.to_str().unwrap();

    let o = agentkit(&dir, &["--demo", "-p", "first", "--session", session]);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let user_messages = |path: &str| -> Vec<String> {
        let text = std::fs::read_to_string(path).expect("session file");
        let doc: serde_json::Value = serde_json::from_str(&text).expect("session json");
        let list = doc.get("messages").unwrap_or(&doc);
        list.as_array()
            .expect("message list")
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    assert_eq!(user_messages(session).len(), 1);

    let o = agentkit(
        &dir,
        &[
            "--demo",
            "--format",
            "json",
            "--json-retries",
            "2",
            "--session",
            session,
            "-p",
            "second",
        ],
    );
    assert_eq!(o.status.code(), Some(4), "{}", stderr(&o));
    let users = user_messages(session);
    assert_eq!(users.len(), 2, "original + last attempt only: {users:?}");
    assert!(users[0].contains("first"), "{users:?}");
    assert!(
        users[1].contains("second") && users[1].contains("kein gültiges JSON"),
        "the last attempt carries the retry feedback: {users:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Without a session the context is managed too, so its options count as well.
#[cfg(feature = "ctxman")]
#[test]
fn context_options_are_read_without_a_session() {
    let dir = tmp("ctx_options");
    std::fs::write(dir.join("unknown.json"), r#"{"watermark": 1}"#).unwrap();
    for (file, message) in [
        ("missing.json", "[WARN] --ctx-policy missing.json"),
        ("unknown.json", "unbekanntes Feld 'watermark'"),
    ] {
        let o = agentkit(&dir, &["--demo", "--ctx-policy", file, "-p", "hi"]);
        assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
        assert!(stderr(&o).contains(message), "{}", stderr(&o));
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(feature = "ctxman")]
#[test]
fn json_retry_keeps_rejected_turns_out_of_the_context_snapshot() {
    let dir = tmp("json_retry_ctx");
    let o = agentkit(
        &dir,
        &[
            "--demo",
            "--ctx",
            "context",
            "--session",
            "session.json",
            "--format",
            "json",
            "--json-retries",
            "2",
            "-p",
            "snapshot retry marker",
        ],
    );
    assert_eq!(o.status.code(), Some(4), "{}", stderr(&o));
    let bytes = std::fs::read(dir.join("context/snapshot.json")).unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let users: Vec<_> = snapshot["segments"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == "user_msg")
        .map(|s| s["content"].as_str().unwrap())
        .collect();
    assert_eq!(users.len(), 1, "{users:?}");
    assert!(users[0].contains("kein gültiges JSON"), "{users:?}");
    std::fs::remove_dir_all(&dir).ok();
}

/// In a session these options would be ignored, and with `--patch` the agent
/// would work on the real files.
#[test]
fn one_shot_options_are_refused_in_a_session() {
    let dir = tmp("one_shot_only");
    for option in [
        &["--patch"][..],
        &["--check"],
        &["--schema", "s.json"],
        &["--each"],
        &["-o", "out.txt"],
    ] {
        let args = [&["--demo", "--repl"], option].concat();
        let o = agentkit(&dir, &args);
        assert_eq!(o.status.code(), Some(3), "{args:?}: {}", stderr(&o));
        assert!(stderr(&o).contains(option[0]), "{}", stderr(&o));
        assert_eq!(stdout(&o), "");
        // The servers work on the real files as well.
        for verb in ["acp", "mcp-serve"] {
            let args = [&[verb, "--demo"], option].concat();
            let o = agentkit(&dir, &args);
            assert_eq!(o.status.code(), Some(3), "{args:?}: {}", stderr(&o));
            assert!(stderr(&o).contains(option[0]), "{}", stderr(&o));
        }
    }
    for option in [["--timeout", "60"], ["--format", "stream-json"]] {
        let o = agentkit(&dir, &[&["--demo", "--repl"], &option[..]].concat());
        assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
        let warning = format!("[WARN] {}", option[0]);
        assert!(stderr(&o).contains(&warning), "{}", stderr(&o));
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// #634: a task that no session would start is refused, not dropped.
#[test]
fn a_task_for_an_interactive_session_is_refused() {
    let dir = tmp("task_session");
    std::fs::write(dir.join("a.txt"), "text").unwrap();
    for task in [&["do it"][..], &["-f", "a.txt"]] {
        let o = agentkit(&dir, &[&["--demo", "--repl"], task].concat());
        assert_eq!(o.status.code(), Some(3), "{task:?}: {o:?}");
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(stderr.contains("interactive session"), "{stderr}");
    }
}

/// #637: stdin that is not UTF-8 is an input error like the same file with `-f`.
#[test]
fn stdin_that_is_not_utf8_is_an_input_error() {
    use std::io::Write;
    let dir = tmp("stdin_utf8");
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .args(["--demo", "-p", "x"])
        .current_dir(&dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"abc \xff\xfe")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(o.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("[ERROR] stdin: "), "{stderr}");
    assert!(!stderr.contains("InvalidData"), "{stderr}");
}
