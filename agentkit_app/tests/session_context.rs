//! A continued session shows the model what its session file holds, also when a
//! run in between had no context management or the file was deleted.
#![cfg(all(feature = "openai", feature = "ctxman"))]

mod loopback;

use loopback::{command, serve, setup, sse, stderr};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;

/// One run of the binary with `--provider openai`; the user messages of its
/// first request.
fn asked(dir: &Path, args: &[&str], stdin: &str, replies: usize) -> Vec<Vec<String>> {
    let reply = sse(json!({"content": "ok"}), None);
    let (url, server) = serve(vec![(200, reply); replies]);
    let mut all = vec!["-w", ".", "--no-graph", "--provider", "openai"];
    all.extend(args);
    let mut child = command(dir, Some(&url), &all)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let requests = server.join().unwrap();
    let users = |body: &String| {
        let body: Value = serde_json::from_str(body).unwrap();
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].as_str().unwrap().to_string())
            .collect()
    };
    requests.iter().map(users).collect()
}

fn ask(dir: &Path, args: &[&str]) -> Vec<String> {
    let mut all = vec!["-p"];
    all.extend(args);
    asked(dir, &all, "", 1).remove(0)
}

#[test]
fn a_run_without_context_management_is_not_forgotten() {
    for (name, unmanaged) in [
        ("no_ctx", &["--no-ctx"][..]),
        ("tools", &["--tools", "read_file"][..]),
    ] {
        let dir = setup(&format!("session_context_{name}"), "{}");
        ask(&dir, &["--session", "s.json", "one"]);
        ask(
            &dir,
            &[&["--session", "s.json"], unmanaged, &["two"]].concat(),
        );
        assert_eq!(
            ask(&dir, &["--session", "s.json", "three"]),
            ["one", "two", "three"],
            "{name}"
        );
        assert_eq!(
            ask(&dir, &["--session", "s.json", "four"]),
            ["one", "two", "three", "four"],
            "{name}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn a_deleted_session_file_starts_a_new_conversation() {
    let dir = setup("session_context_deleted", "{}");
    ask(&dir, &["--session", "s.json", "one"]);
    std::fs::remove_file(dir.join("ws/s.json")).unwrap();
    assert_eq!(
        ask(&dir, &["--session", "s.json", "fresh start"]),
        ["fresh start"]
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The state in an explicit `--ctx DIR` is a session of its own: it goes on
/// without a session file, and also when one is added later.
#[test]
fn an_explicit_context_directory_resumes_without_a_session_file() {
    let dir = setup("session_context_explicit", "{}");
    ask(&dir, &["--ctx", "state", "one"]);
    assert_eq!(ask(&dir, &["--ctx", "state", "two"]), ["one", "two"]);
    let with_file = ["--ctx", "state", "--session", "s.json"];
    assert_eq!(
        ask(&dir, &[&with_file[..], &["three"]].concat()),
        ["one", "two", "three"]
    );
    assert_eq!(
        ask(&dir, &[&with_file[..], &["four"]].concat()),
        ["one", "two", "three", "four"]
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// `/reset` at the end of a session holds for the next start as well.
#[test]
fn a_reset_conversation_stays_reset() {
    let dir = setup("session_context_reset", "{}");
    asked(&dir, &["--repl", "--session", "s.json"], "one\n/reset\n", 1);
    let file = std::fs::read_to_string(dir.join("ws/s.json")).unwrap();
    assert!(!file.contains("\"one\""), "{file}");
    assert_eq!(ask(&dir, &["--session", "s.json", "two"]), ["two"]);
    std::fs::remove_dir_all(&dir).ok();
}

/// The demo works offline, also when a compaction model is named and a real
/// provider is set up.
#[test]
fn the_demo_has_no_compaction_model() {
    let dir = setup("session_context_demo", "{}");
    let args = ["--ctx", "state", "--ctx-compaction-model", "small", "-p"];
    for demo in [&["--demo"][..], &["--provider", "demo"]] {
        let all = [demo, &args, &["hello"]].concat();
        let out = command(&dir, Some("http://127.0.0.1:9/v1"), &all)
            .output()
            .unwrap();
        assert!(
            stderr(&out).contains("--ctx-compaction-model small: the demo model works offline"),
            "{}",
            stderr(&out)
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// The same without a state directory.
#[test]
fn the_demo_has_no_compaction_model_without_a_session() {
    let dir = setup("session_context_demo_plain", "{}");
    let args = ["--demo", "--ctx-compaction-model", "small", "-p", "hello"];
    let out = command(&dir, Some("http://127.0.0.1:9/v1"), &args)
        .output()
        .unwrap();
    let log = stderr(&out);
    assert!(
        log.contains("--ctx-compaction-model small: the demo model works offline"),
        "{log}"
    );
    std::fs::remove_dir_all(&dir).ok();
}
