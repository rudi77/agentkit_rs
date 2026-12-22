//! `work cancel` while `work run` waits for a shell approval nobody gives
//! (#389), through the real executable: its stdin stays open and silent. The
//! model is a loopback server that always asks for the same shell command.

#![cfg(all(feature = "work", feature = "openai"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Ends the run and removes its directory also when an assertion fails.
struct Cleanup {
    dir: PathBuf,
    run: Option<Child>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(run) = &mut self.run {
            let _ = run.kill();
            let _ = run.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Answers every request with a `run_shell` call that would create
/// `marker.txt`. The thread ends with the test process.
fn serve_shell_call() -> String {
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

fn agentkit(dir: &Path, url: &str, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.args(args)
        .current_dir(dir)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env("OPENAI_BASE_URL", url)
        .env("OPENAI_API_KEY", "dummy")
        .env_remove("OPENAI_WIRE_API")
        .env_remove("AGENTKIT_ALLOW")
        .stdin(Stdio::null());
    cmd
}

#[test]
fn work_cancel_ends_a_run_that_waits_for_a_shell_approval() {
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_approval_stop_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut guard = Cleanup {
        dir: dir.clone(),
        run: None,
    };
    let url = serve_shell_call();
    std::fs::write(
        dir.join("items.json"),
        r#"[{"title": "Item", "description": "Synthetic.", "kind": "implementation"}]"#,
    )
    .unwrap();
    let created = agentkit(
        &dir,
        &url,
        &[
            "work",
            "create",
            "--title",
            "Demo",
            "--objective",
            "Synthetic.",
            "--items",
            "items.json",
        ],
    )
    .output()
    .unwrap();
    assert!(created.status.success(), "{created:?}");

    let mut run = agentkit(&dir, &url, &["work", "run", "demo", "--provider", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Held open: end of input would be an answer.
    let _stdin = run.stdin.take().unwrap();
    let stderr = BufReader::new(run.stderr.take().unwrap());
    let run = guard.run.insert(run);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let mut seen = Vec::new();
    while !seen.iter().any(|l: &String| l.contains("marker.txt")) {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(line) => seen.push(line),
            Err(e) => panic!("no approval prompt ({e}): {seen:#?}"),
        }
    }

    let canceled = agentkit(&dir, &url, &["work", "cancel", "demo"])
        .output()
        .unwrap();
    assert!(canceled.status.success(), "{canceled:?}");

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = run.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the run still waits for the approval"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(1));
    assert!(!dir.join("marker.txt").exists(), "the command ran");
    let state = agentkit(&dir, &url, &["work", "status", "demo", "--format", "json"])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&state.stdout).to_string();
    assert!(state.contains("\"canceled\""), "{state}");
}
