//! `agentkit acp` with a prompt whose images are optional, as from the chat
//! gateway (issue #718).
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, serve, setup, sse};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

#[test]
fn a_model_that_refuses_an_image_gets_the_text() {
    let dir = setup("acp_optional_image", "{}");
    let (url, server) = serve(vec![
        (400, "no images".to_string()),
        (200, sse(json!({"content": "moved"}), None)),
    ]);
    let mut child = command(&dir, Some(&url), &["acp", "--no-graph", "--no-ctx"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    // The response and the updates before it.
    let mut ask = |id: u32, method: &str, params: Value| -> (Value, Vec<Value>) {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{request}").unwrap();
        let mut updates = Vec::new();
        loop {
            let mut line = String::new();
            assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "server ended");
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return (message, updates);
            }
            updates.push(message["params"]["update"].clone());
        }
    };
    ask(1, "initialize", json!({"protocolVersion": 1}));
    let (session, _) = ask(2, "session/new", json!({"cwd": dir, "mcpServers": []}));
    let (response, updates) = ask(
        3,
        "session/prompt",
        json!({"sessionId": session["result"]["sessionId"],
            "_meta": {"agentkit/imagesOptional": true},
            "prompt": [{"type": "text", "text": "move logo.jpg"},
                {"type": "image", "mimeType": "image/jpeg", "data": "/9j/"}]}),
    );
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let said: Vec<(bool, &str)> = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
        .map(|u| {
            let note = u["_meta"]["agentkit/note"] == true;
            (note, u["content"]["text"].as_str().unwrap())
        })
        .collect();
    assert!(said[0].0 && said[0].1.contains("did not take the image"));
    assert_eq!(said[1..], [(false, "moved")]);
    drop(stdin);
    let requests = server.join().unwrap();
    assert!(requests[0].contains("image_url") && !requests[1].contains("image_url"));
    assert_eq!(requests[1].matches("move logo.jpg").count(), 1);
    child.wait().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}
