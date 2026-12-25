//! `--continue` and `--resume` with a task on the command line. A file of its
//! own, because the test sets `AGENTKIT_HOME` for its whole process.

use std::process::{Command, Output, Stdio};

/// #706: the latest session goes on. Where that is not possible, the run says so.
#[test]
fn a_task_continues_the_latest_session() {
    let dir = std::env::temp_dir().join(format!("agentkit_continue_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("AGENTKIT_HOME", dir.join("home"));
    let run_to = |code: i32, args: &[&str]| -> String {
        let Output { status, stderr, .. } = Command::new(env!("CARGO_BIN_EXE_agentkit"))
            .args(["--demo", "--no-graph"])
            .args(args)
            .env_remove("AGENTKIT_PROVIDER")
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&stderr).into_owned();
        assert_eq!(status.code(), Some(code), "{stderr}");
        stderr
    };
    let run = |args: &[&str]| run_to(0, args);
    assert!(run(&["-c", "first"]).contains("no earlier session"));

    let session = agentkit::new_session_path(dir.to_str().unwrap()).unwrap();
    let tasks = || {
        let text = std::fs::read_to_string(&session).unwrap();
        let file: serde_json::Value = serde_json::from_str(&text).unwrap();
        let messages = file.get("messages").unwrap_or(&file).as_array().unwrap();
        messages.iter().filter(|m| m["role"] == "user").count()
    };
    run(&["--session", session.to_str().unwrap(), "first"]);
    assert_eq!(tasks(), 1);
    run(&["-c", "second"]);
    assert_eq!(tasks(), 2);
    run(&["-p", "--continue", "third"]);
    assert_eq!(tasks(), 3);

    assert!(run(&["--resume", "--", "fourth"]).contains("--resume without a file"));
    assert_eq!(tasks(), 3);
    run(&["-c", "--resume", "--", "fourth"]);
    assert_eq!(tasks(), 4);

    // A damaged file stays as it is.
    std::fs::write(&session, "[{\"role\"").unwrap();
    assert!(run_to(3, &["-c", "fifth"]).contains("cannot be read"));
    assert_eq!(std::fs::read_to_string(&session).unwrap(), "[{\"role\"");
    std::fs::remove_dir_all(&dir).ok();
}
