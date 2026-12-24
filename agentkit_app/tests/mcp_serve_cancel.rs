//! `agentkit mcp-serve`: the client cancels a delegated task (issue #590).
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, serve, setup, sse};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Stdio;
use std::sync::mpsc::channel;

/// The model asks for a file only after the task was cancelled.
#[test]
fn a_cancelled_task_writes_no_further_file() {
    let dir = setup("mcp_serve_cancel", "{}");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (asked_tx, asked) = channel();
    let (answer, may_answer) = channel::<()>();
    std::thread::spawn(move || {
        for _ in 0..5 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut length = 0;
            for line in reader.by_ref().lines() {
                let line = line.unwrap().to_ascii_lowercase();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            asked_tx.send(()).unwrap();
            let _ = may_answer.recv();
            let file = json!({"path": "late.txt", "content": "late"}).to_string();
            let body = sse(
                json!({"tool_calls": [{"index": 0, "id": "c1",
                    "function": {"name": "write_file", "arguments": file}}]}),
                None,
            );
            // The stopped run may be gone already.
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let mut child = command(&dir, Some(&url), &["mcp-serve", "--no-graph", "--no-ctx"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut replies = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut send = |message: Value| writeln!(stdin, "{message}").unwrap();
    let call = json!({"name": "agentkit", "arguments": {"prompt": "write"}});
    send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": call}));
    asked.recv().unwrap();
    let cancel = json!({"requestId": 1});
    send(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": cancel}));
    send(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"}));
    let reply: Value = serde_json::from_str(&replies.next().unwrap().unwrap()).unwrap();
    assert_eq!(reply["id"], 2);
    drop(answer);
    drop(stdin);
    assert!(child.wait().unwrap().success());
    assert!(replies.next().is_none(), "a reply to the cancelled call");
    assert!(!dir.join("ws/late.txt").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// The token limit presses the same stop button, but the client still waits.
#[test]
fn a_task_over_the_token_limit_gets_a_reply() {
    let dir = setup("mcp_serve_limit", "{}");
    let call = json!({"tool_calls": [{"index": 0, "id": "c1",
        "function": {"name": "list_files", "arguments": "{}"}}]});
    // The stop can come a step late, so there are more answers than needed.
    let (url, _server) = serve(vec![(200, sse(call, Some((1000, 10)))); 10]);
    let args = [
        "mcp-serve",
        "--no-graph",
        "--no-ctx",
        "--token-limit",
        "500",
    ];
    let mut child = command(&dir, Some(&url), &args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let task = json!({"name": "agentkit", "arguments": {"prompt": "go"}});
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": task});
    writeln!(stdin, "{request}").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    std::fs::remove_dir_all(&dir).ok();
}
