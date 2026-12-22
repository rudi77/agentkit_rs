//! `--usage-file` of the running binary, from the provider's answer over the
//! event booking to the written file.
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, serve, setup, sse, stderr};
use serde_json::{json, Value};
use std::io::Write;
use std::process::Stdio;

/// Two lines in one run: the first is answered by the main model, for the
/// second it is overloaded and the fallback answers.
#[test]
fn the_usage_file_splits_the_totals_by_model() {
    let dir = setup("usage_file", "{}");
    let (url, server) = serve(vec![
        (200, sse(json!({"content": "one"}), Some((100, 5)))),
        (429, "{}".to_string()),
        (200, sse(json!({"content": "two"}), Some((7, 1)))),
    ]);
    let mut child = command(
        &dir,
        Some(&url),
        &[
            "--model",
            "primary",
            "--tools",
            "none",
            "--timeout",
            "60",
            "--usage-file",
            "usage.json",
            "--each",
            "Say it",
        ],
    )
    .env("OPENAI_FALLBACK_MODELS", "backup")
    .stdin(Stdio::piped())
    .spawn()
    .unwrap();
    child.stdin.take().unwrap().write_all(b"a\nb\n").unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    server.join().unwrap();

    let text = std::fs::read_to_string(dir.join("ws/usage.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    let usage = |model: &str, input: u64, output: u64| {
        json!({"model": model, "input_tokens": input,
            "cached_input_tokens": 0, "output_tokens": output})
    };
    let mut expected = usage("primary", 107, 6);
    expected["models"] = json!([usage("primary", 100, 5), usage("backup", 7, 1)]);
    assert_eq!(report, expected);
    std::fs::remove_dir_all(&dir).ok();
}
