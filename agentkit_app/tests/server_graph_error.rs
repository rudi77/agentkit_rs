//! A knowledge graph that cannot be opened fails one request of a running
//! server (`acp`, `mcp-serve`), not the server; a one-shot run still ends with
//! exit 1. Offline: demo model, stdio.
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

fn agentkit(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.args(args)
        .args(["--demo", "--no-mcp", "--graph", "graph"])
        .current_dir(dir)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env_remove("AGENTKIT_HOOKS")
        .env_remove("AGENTKIT_PROVIDER")
        .stdin(Stdio::null());
    cmd
}

/// Damages the bundle a session has created: a document whose unknown layer
/// the strict loader rejects and quotes.
fn break_bundle(dir: &Path) {
    let bundle = dir.join("graph");
    assert!(bundle.join("index.md").is_file(), "no bundle to damage");
    let layer = "x".repeat(100_000);
    let text = format!("---\ntype: thing\ntitle: T\nagentkit:\n  id: E-1\n  layer: {layer}\n---\n");
    std::fs::create_dir_all(bundle.join("working")).unwrap();
    std::fs::write(bundle.join("working/broken.md"), text).unwrap();
}

/// The error a client gets names the graph and stays short.
fn assert_graph_error(message: &str) {
    assert!(message.contains("knowledge graph"), "{message}");
    assert!(message.contains("broken.md"), "{message}");
    assert!(message.len() < 2_000, "{} bytes", message.len());
}

/// A server process whose answers are read line by line.
struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Value>,
}

impl Server {
    fn start(dir: &Path, verb: &str) -> Server {
        let mut child = agentkit(dir, &[verb])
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
    assert_graph_error(refused["error"]["message"].as_str().unwrap());

    let prompt = json!({"sessionId": session, "prompt": [{"type": "text", "text": "hi"}]});
    let turn = server.call(4, "session/prompt", prompt);
    assert_eq!(turn["result"]["stopReason"], "end_turn", "{turn}");
    assert_eq!(server.finish(), Some(0));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn mcp_serve_answers_a_broken_graph_with_a_tool_error() {
    let dir = workspace("mcp");
    let mut server = Server::start(&dir, "mcp-serve");
    let task = json!({"name": "agentkit", "arguments": {"prompt": "hi"}});
    let first = server.call(3, "tools/call", task.clone());
    assert_ne!(first["result"]["isError"], true, "{first}");
    break_bundle(&dir);
    let reply = server.call(1, "tools/call", task);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert_graph_error(reply["result"]["content"][0]["text"].as_str().unwrap());
    let tools = server.call(2, "tools/list", json!({}));
    assert_eq!(tools["result"]["tools"][0]["name"], "agentkit", "{tools}");
    assert_eq!(server.finish(), Some(0));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_one_shot_run_with_a_broken_graph_exits_1() {
    let dir = workspace("oneshot");
    let intact = agentkit(&dir, &["-p", "hi"]).output().unwrap();
    assert_eq!(intact.status.code(), Some(0), "{intact:?}");
    break_bundle(&dir);
    let o = agentkit(&dir, &["-p", "hi"]).output().unwrap();
    assert_eq!(o.status.code(), Some(1), "{o:?}");
    assert!(o.stdout.is_empty());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("knowledge graph"), "{err}");
    std::fs::remove_dir_all(&dir).ok();
}
