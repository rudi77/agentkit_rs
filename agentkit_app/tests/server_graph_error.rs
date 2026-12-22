//! A knowledge graph that cannot be opened fails one request of a running
//! server (`acp`, `mcp-serve`), not the server. Offline: demo model, stdio.
#![cfg(feature = "graph")]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use serde_json::{json, Value};

fn workspace(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("agentkit_srv_graph_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

/// An empty graph document, which the strict loader rejects, as after a slip in
/// a manual edit.
fn break_bundle(dir: &Path) {
    let bundle = dir.join("graph/working");
    std::fs::create_dir_all(&bundle).unwrap();
    std::fs::write(bundle.join("broken.md"), "").unwrap();
}

/// A server process whose answers are read line by line.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Value>,
}

impl Server {
    fn start(dir: &Path, verb: &str) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agentkit"))
            .args([verb, "--demo", "--no-mcp", "--graph", "graph"])
            .current_dir(dir)
            .env("AGENTKIT_HOME", dir.join("home"))
            .env_remove("AGENTKIT_PROVIDER")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        Server {
            stdin: child.stdin.take().unwrap(),
            child,
            lines,
        }
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{request}").unwrap();
        loop {
            let reply = self
                .lines
                .recv_timeout(Duration::from_secs(60))
                .expect("the server must still answer");
            if reply["id"] == id {
                return reply;
            }
        }
    }

    /// Closes stdin, which ends every session, and returns the exit code.
    fn finish(self) -> Option<i32> {
        let Server {
            mut child, stdin, ..
        } = self;
        drop(stdin);
        child.wait().unwrap().code()
    }
}

/// The second session is refused, the first one still answers, and closing it
/// with the damaged bundle ends the server normally.
#[test]
fn acp_answers_a_broken_graph_with_an_error_and_keeps_the_other_session() {
    let dir = workspace("acp");
    let mut server = Server::start(&dir, "acp");
    server.call(1, "initialize", json!({"protocolVersion": 1}));
    let new = json!({"cwd": dir, "mcpServers": []});
    let first = server.call(2, "session/new", new.clone());
    let session = first["result"]["sessionId"].as_str().unwrap().to_string();

    break_bundle(&dir);
    let refused = server.call(3, "session/new", new);
    assert_eq!(refused["error"]["code"], -32603, "{refused}");
    let message = refused["error"]["message"].as_str().unwrap();
    assert!(message.contains("knowledge graph"), "{message}");

    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "hi"}]});
    let turn = server.call(4, "session/prompt", prompt);
    assert_eq!(turn["result"]["stopReason"], "end_turn", "{turn}");
    assert_eq!(server.finish(), Some(0));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn mcp_serve_answers_a_broken_graph_with_a_tool_error() {
    let dir = workspace("mcp");
    break_bundle(&dir);
    let mut server = Server::start(&dir, "mcp-serve");
    let task = json!({"name": "agentkit", "arguments": {"prompt": "hi"}});
    let reply = server.call(1, "tools/call", task);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("knowledge graph"), "{text}");
    let tools = server.call(2, "tools/list", json!({}));
    assert_eq!(tools["result"]["tools"][0]["name"], "agentkit", "{tools}");
    assert_eq!(server.finish(), Some(0));
    std::fs::remove_dir_all(&dir).ok();
}
