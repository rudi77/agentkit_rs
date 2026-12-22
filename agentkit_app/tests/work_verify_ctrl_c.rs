//! Ctrl-C in a terminal reaches every process of the foreground process group.
//! A verification command must not take it as its own end: the exit status
//! after a SIGINT says nothing about the work (#416).
#![cfg(all(unix, feature = "work"))]

use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn work(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.arg("work")
        .args(args)
        .current_dir(home)
        .env("AGENTKIT_HOME", home.join("home"))
        .stdin(Stdio::null());
    cmd
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn ctrl_c_during_a_verification_command_costs_no_attempt() {
    let ws = std::env::temp_dir().join(format!("agentkit_verify_sigint_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("check.sh"), "echo x > started.txt\nsleep 60\n").unwrap();
    std::fs::write(
        ws.join("items.json"),
        r#"[{"title": "One", "description": "Do it.", "kind": "analysis"}]"#,
    )
    .unwrap();
    let created = work(
        &ws,
        &[
            "create",
            "--title",
            "Sigint",
            "--objective",
            "Test Ctrl-C.",
            "--max-attempts",
            "1",
            "--items",
            "items.json",
            "--verify-command",
            "sh check.sh",
        ],
    )
    .output()
    .unwrap();
    assert!(created.status.success(), "{}", text(&created));
    let id = String::from_utf8_lossy(&created.stdout).trim().to_string();

    let mut run = work(&ws, &["run", &id, "-y", "--demo"])
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ws.join("started.txt").exists() {
        assert!(Instant::now() < deadline, "the command never started");
        assert!(run.try_wait().unwrap().is_none(), "the run ended early");
        std::thread::sleep(Duration::from_millis(20));
    }
    let killed = Command::new("kill")
        .args(["-INT", "--", &format!("-{}", run.id())])
        .status()
        .unwrap();
    assert!(killed.success());
    let stopped = Instant::now();
    run.wait().unwrap();
    assert!(
        stopped.elapsed() < Duration::from_secs(30),
        "the command ran on"
    );

    let items = work(&ws, &["items", &id, "--format", "json"])
        .output()
        .unwrap();
    let items = text(&items);
    assert!(items.contains("awaiting_verification"), "{items}");
    assert!(!items.contains("\"failed\""), "{items}");
    std::fs::remove_dir_all(&ws).ok();
}
