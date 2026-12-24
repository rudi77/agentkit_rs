//! Options of a single run on the servers `acp`, `mcp-serve` and `gateway`
//! (issue #589).
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, serve, setup, sse, stderr};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

#[test]
fn an_option_without_effect_is_refused() {
    let dir = setup("server_options", "{}");
    let profile = dir.join("profile.json");
    std::fs::write(&profile, r#"{"timeout": "5m"}"#).unwrap();
    let profile = profile.to_str().unwrap();
    let mut verbs = vec!["acp", "mcp-serve"];
    if cfg!(feature = "gateway") {
        verbs.push("gateway");
    }
    for verb in verbs {
        for (option, value) in [
            ("--timeout", "3s"),
            ("--trace", "trace"),
            ("--usage-file", "usage.json"),
            ("--profile", profile),
        ] {
            let out = command(&dir, None, &[verb, "--demo", option, value])
                .output()
                .unwrap();
            let error = stderr(&out);
            assert_eq!(out.status.code(), Some(3), "{verb} {option}: {error}");
            assert!(
                error.contains("has no effect on a server"),
                "{verb} {option}: {error}"
            );
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Each answer uses 1010 tokens and asks for one more step.
#[test]
fn the_token_limit_stops_a_turn_over_acp() {
    let call = json!({"tool_calls": [{"index": 0, "id": "c1",
        "function": {"name": "list_files", "arguments": "{}"}}]});
    over_the_limit("calls", call);
}

/// The first answer is the result, and over the limit already.
#[test]
fn a_finished_turn_over_the_limit_says_so() {
    over_the_limit("answer", json!({"content": "done"}));
}

fn over_the_limit(name: &str, answer: Value) {
    let dir = setup(&format!("acp_token_limit_{name}"), "{}");
    // The stop can come a step late, so there are more answers than needed.
    let (url, _server) = serve(vec![(200, sse(answer, Some((1000, 10)))); 10]);
    let args = ["acp", "--no-graph", "--no-ctx", "--token-limit", "500"];
    let mut child = command(&dir, Some(&url), &args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut ask = |id: u32, method: &str, params: Value| -> (Value, String) {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{request}").unwrap();
        let mut text = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "server ended");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return (message, text);
            }
            let update = &message["params"]["update"];
            text.push_str(update["content"]["text"].as_str().unwrap_or(""));
        }
    };
    ask(1, "initialize", json!({"protocolVersion": 1}));
    let new = json!({"cwd": dir.join("ws"), "mcpServers": []});
    let session = ask(2, "session/new", new).0["result"]["sessionId"].clone();
    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "go"}]});
    let (reply, text) = ask(3, "session/prompt", prompt);
    assert_eq!(reply["result"]["stopReason"], "max_tokens", "{reply}");
    assert!(text.contains("the limit is 500"), "{text}");
    drop(ask);
    drop(stdin);
    child.wait().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}
