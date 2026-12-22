//! A model on loopback for tests that drive the real executable: it answers
//! every request with the same `run_shell` call.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};

/// Starts the server and returns its base URL. Every answer asks to create
/// `marker.txt` in the workspace, so the file shows whether a command ran.
/// The thread ends with the test process.
pub fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let call = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
        "index": 0,
        "id": "call-1",
        "type": "function",
        "function": {
            "name": "run_shell",
            "arguments": "{\"command\": \"echo x > marker.txt\"}",
        },
    }]}}]});
    let body = format!("data: {call}\n\ndata: [DONE]\n\n");
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.unwrap();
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
            reader.read_exact(&mut vec![0; length]).unwrap();
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

/// The executable in `dir`, with an isolated home, the model at `url` and an
/// empty stdin.
pub fn agentkit(dir: &Path, url: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.args(args)
        .current_dir(dir)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env("AGENTKIT_PROVIDER", "openai")
        .env("OPENAI_BASE_URL", url)
        .env("OPENAI_API_KEY", "dummy")
        .env_remove("OPENAI_WIRE_API")
        .env_remove("AGENTKIT_ALLOW")
        .env_remove("AGENTKIT_SANDBOX")
        .stdin(Stdio::null());
    cmd
}
