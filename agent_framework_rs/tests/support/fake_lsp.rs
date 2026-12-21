//! A fake language server for `tests/lsp.rs`: speaks just enough LSP over
//! stdio (`Content-Length` framing) to test the client in `src/lsp.rs`.
//!
//! Usage: `fake_lsp MODE LOG`. Every received message is logged to LOG as one
//! line (`method` for requests and notifications, `reply <id> <result>` or
//! `reply <id> error <code>` for an answer to one of the server's own
//! requests, `pid <n>` at start).
//!
//! Diagnostics: every line of a synced text that contains `ERR` gets an error,
//! `WARN` a warning, `HINT` a hint. Each sync publishes an empty list first,
//! then the real one (a client must take the last), plus an error for another
//! file (a client must ignore it).
//!
//! Modes:
//! - `normal`: as described; exits on `exit` or at the end of stdin.
//! - `silent`: never publishes.
//! - `crash`: exits with code 3 on the first `didOpen`.
//! - `stubborn`: ignores `shutdown`, `exit` and the end of stdin and writes a
//!   heartbeat (one byte every 50 ms) to `LOG.beat` until it is killed.

use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

use serde_json::{json, Value};

fn read(input: &mut impl BufRead) -> Option<Value> {
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            length = v.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn write(msg: &Value) {
    let body = msg.to_string();
    let mut out = std::io::stdout().lock();
    write!(out, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    out.flush().unwrap();
}

fn publish(uri: &str, version: i64, diagnostics: Value) {
    write(
        &json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
        "params": {"uri": uri, "version": version, "diagnostics": diagnostics}}),
    );
}

fn diagnostics(text: &str) -> Value {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        for (marker, severity) in [("ERR", 1), ("WARN", 2), ("HINT", 4)] {
            if let Some(col) = line.find(marker) {
                out.push(json!({
                    "range": {"start": {"line": i, "character": col},
                              "end": {"line": i, "character": col + marker.len()}},
                    "severity": severity, "code": "F1", "source": "fake",
                    "message": format!("found {marker}")}));
            }
        }
    }
    Value::Array(out)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(mode), Some(log_path)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: fake_lsp MODE LOG");
        std::process::exit(2);
    };
    let mode = mode.as_str();
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .unwrap();
    let mut note = |line: &str| {
        writeln!(log, "{line}").unwrap();
        log.flush().unwrap();
    };
    note(&format!("pid {}", std::process::id()));
    if mode == "orphan" {
        // The worker outlives a graceful server exit and owns no protocol pipe.
        let log_path = log_path.clone();
        std::thread::spawn(move || {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["worker", &log_path])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
        });
    }
    if matches!(mode, "stubborn" | "worker") {
        let beat = format!("{log_path}.beat");
        std::thread::spawn(move || loop {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&beat)
            {
                let _ = f.write_all(b".");
            }
            std::thread::sleep(Duration::from_millis(50));
        });
    }
    if mode == "worker" {
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    let mut input = BufReader::new(std::io::stdin().lock());
    while let Some(msg) = read(&mut input) {
        let method = msg["method"].as_str().unwrap_or("");
        if method.is_empty() {
            let answer = match msg.get("error") {
                Some(e) => format!("error {}", e["code"]),
                None => msg["result"].to_string(),
            };
            note(&format!("reply {} {answer}", msg["id"]));
            continue;
        }
        note(method);
        let params = &msg["params"];
        match method {
            "initialize" => {
                // Hold the first writer in the handshake until its clone commits.
                if mode == "race" {
                    let start = std::time::Instant::now();
                    while std::fs::read_to_string("a.fk").as_deref().ok() != Some("latest") {
                        assert!(start.elapsed() < Duration::from_secs(5));
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                // Server requests before the answer, as real servers send them.
                write(
                    &json!({"jsonrpc": "2.0", "id": "cfg", "method": "workspace/configuration",
                    "params": {"items": [{"section": "fake"}]}}),
                );
                write(&json!({"jsonrpc": "2.0", "id": "other", "method": "fake/unknown"}));
                write(&json!({"jsonrpc": "2.0", "method": "window/logMessage",
                    "params": {"type": 3, "message": "hello"}}));
                let sync = match mode {
                    "incremental" => {
                        json!({"openClose": true, "change": 2, "save": {"includeText": true}})
                    }
                    "no-save" => json!(1),
                    _ => json!({"openClose": true, "change": 1, "save": true}),
                };
                write(&json!({"jsonrpc": "2.0", "id": msg["id"],
                    "result": {"capabilities": {"textDocumentSync": sync}}}));
                if mode == "blocked" {
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }
            }
            "textDocument/didOpen" | "textDocument/didChange" => {
                if mode == "crash" {
                    std::process::exit(3);
                }
                if mode == "silent" || mode == "stubborn" {
                    continue;
                }
                let doc = &params["textDocument"];
                let uri = doc["uri"].as_str().unwrap_or("");
                let version = doc["version"].as_i64().unwrap_or(0);
                let text = if method == "textDocument/didOpen" {
                    doc["text"].as_str().unwrap_or("")
                } else {
                    if mode == "incremental" {
                        note(&format!("range {}", params["contentChanges"][0]["range"]));
                    }
                    params["contentChanges"][0]["text"].as_str().unwrap_or("")
                };
                if mode == "late" {
                    if version > 1 {
                        write(
                            &json!({"jsonrpc":"2.0", "method":"textDocument/publishDiagnostics",
                            "params":{"uri": uri, "diagnostics": diagnostics("ERR")}}),
                        );
                    }
                    continue;
                }
                publish(uri, version, json!([]));
                publish(
                    "file:///elsewhere/other.rs",
                    1,
                    json!([{"range": {"start": {"line": 0, "character": 0}},
                            "severity": 1, "message": "foreign"}]),
                );
                publish(uri, version, diagnostics(text));
            }
            "textDocument/didSave" if mode == "incremental" => {
                note(&format!("saved {}", params["text"]));
            }
            "shutdown" if mode != "stubborn" => {
                write(&json!({"jsonrpc": "2.0", "id": msg["id"], "result": null}));
            }
            "exit" if mode != "stubborn" => std::process::exit(0),
            _ => {}
        }
    }
    if mode == "stubborn" {
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}
