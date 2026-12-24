//! When `--cache` may answer without the model.
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, serve, setup, sse, stderr};
use serde_json::{json, Value};
use std::path::Path;

fn answers(texts: &[&str]) -> String {
    let reply = |text: &&str| (200, sse(json!({"content": text}), None));
    serve(texts.iter().map(reply).collect()).0
}

fn ask(dir: &Path, url: &str, args: &[&str]) -> (String, String) {
    let mut all = vec![
        "-w",
        ".",
        "--no-graph",
        "--provider",
        "openai",
        "--cache",
        "c",
    ];
    all.extend(args);
    let out = command(dir, Some(url), &all).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let answer = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (answer, stderr(&out))
}

/// "continue" means something else in each conversation, and the turn has to
/// get into the session file.
#[test]
fn a_run_with_a_session_does_not_use_the_cache() {
    let dir = setup("cache_session", "{}");
    let url = answers(&["one", "two", "three"]);
    for (session, answer, messages) in [
        ("a.json", "one", 1),
        ("a.json", "two", 2),
        ("b.json", "three", 1),
    ] {
        let args = ["--tools", "none", "--session", session, "-p", "continue"];
        let (text, log) = ask(&dir, &url, &args);
        assert_eq!(text, answer);
        assert!(log.contains("Skipping --cache"), "{log}");
        let saved = std::fs::read_to_string(dir.join("ws").join(session)).unwrap();
        let saved: Value = serde_json::from_str(&saved).unwrap();
        let saved = saved.as_array().or(saved["messages"].as_array()).unwrap();
        let users = saved.iter().filter(|m| m["role"] == "user").count();
        assert_eq!(users, messages, "{saved:?}");
    }
    assert!(!dir.join("ws/c").exists(), "nothing is stored");

    // `--ctx` continues a conversation too.
    #[cfg(feature = "ctxman")]
    {
        let url = answers(&["one", "two"]);
        for answer in ["one", "two"] {
            let args = ["--tools", "none", "--ctx", "state", "-p", "continue"];
            let (text, log) = ask(&dir, &url, &args);
            assert_eq!(text, answer);
            assert!(log.contains("Skipping --cache"), "{log}");
        }
    }

    // Without a session the second run is a hit.
    let url = answers(&["fresh"]);
    for _ in 0..2 {
        assert_eq!(ask(&dir, &url, &["--tools", "none", "-p", "q"]).0, "fresh");
    }
    std::fs::remove_dir_all(&dir).ok();
}
