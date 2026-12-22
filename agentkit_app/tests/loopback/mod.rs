//! Runs the binary against a scripted OpenAI server on loopback, with nothing
//! of the caller's environment or home.
#![allow(dead_code)] // Each test binary uses its part.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::JoinHandle;

/// `<dir>/home/config.json` with `config`, and the working directory `<dir>/ws`.
pub fn setup(name: &str, config: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_{name}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    std::fs::write(dir.join("home/config.json"), config).unwrap();
    dir
}

/// Only what a process needs to start; no provider variable gets through.
pub fn command(dir: &Path, base_url: Option<&str>, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.env_clear();
    for name in ["PATH", "SystemRoot", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.env("AGENTKIT_HOME", dir.join("home"))
        .env("AGENTKIT_CONNECT_RETRY", "0")
        .current_dir(dir.join("ws"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(args);
    if let Some(url) = base_url {
        cmd.env("OPENAI_BASE_URL", url)
            .env("OPENAI_API_KEY", "dummy");
    }
    cmd
}

pub fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// One streamed answer, with its input and output tokens.
pub fn sse(delta: Value, tokens: Option<(u64, u64)>) -> String {
    let mut body = format!("data: {}\n\n", json!({"choices": [{"delta": delta}]}));
    if let Some((input, output)) = tokens {
        let usage = json!({"choices": [], "usage":
            {"prompt_tokens": input, "completion_tokens": output}});
        body.push_str(&format!("data: {usage}\n\n"));
    }
    body + "data: [DONE]\n\n"
}

/// Answers one request per reply (status, body), then stops. Returns the base
/// URL and the request bodies.
pub fn serve(replies: Vec<(u16, String)>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, reply) in replies {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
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
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            requests.push(String::from_utf8(body).unwrap());
            write!(
                socket,
                "HTTP/1.1 {status} X\r\nContent-Type: text/event-stream\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
        requests
    });
    (url, server)
}
