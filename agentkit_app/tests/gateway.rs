//! `agentkit gateway` from end to end: the real executable with its real
//! `agentkit acp` child, between a scripted Telegram and a scripted model.
#![cfg(all(feature = "gateway", feature = "openai"))]

mod loopback;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Child;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use serde_json::{json, Value};

const TOKEN: &str = "SECRET-TOKEN";
const ME: i64 = 7;

struct Gateway(Child);

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A Telegram that hands out the updates of `Sender` and reports every other
/// call as (method, body). Like the real one it keeps an update until a later
/// poll confirms it with a higher `offset`: a gateway that is killed during
/// its poll does not take the update with it.
struct Telegram {
    api: String,
    updates: Sender<Value>,
    calls: Receiver<(String, String)>,
}

impl Telegram {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let (updates, queue) = channel();
        let (report, calls) = channel();
        std::thread::spawn(move || {
            let mut message_id = 0;
            let mut unconfirmed: Vec<Value> = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let Some((method, body)) = request(&stream) else {
                    continue;
                };
                let result = match method.as_str() {
                    "getUpdates" => {
                        let poll: Value = serde_json::from_str(&body).unwrap();
                        let offset = poll["offset"].as_i64().unwrap();
                        let open = |u: &Value| u["update_id"].as_i64().unwrap() >= offset;
                        if !unconfirmed.iter().any(open) {
                            unconfirmed.extend(queue.recv_timeout(Duration::from_millis(20)));
                        }
                        unconfirmed.retain(open);
                        json!(unconfirmed)
                    }
                    "getFile" => json!({"file_path": "documents/a.txt"}),
                    "a.txt" => {
                        reply(&mut stream, b"uploaded");
                        continue;
                    }
                    _ => {
                        message_id += 1;
                        let _ = report.send((method, body));
                        json!({"message_id": message_id, "username": "bot"})
                    }
                };
                let answer = json!({"ok": true, "result": result}).to_string();
                reply(&mut stream, answer.as_bytes());
            }
        });
        Telegram {
            api,
            updates,
            calls,
        }
    }

    /// The body of the next call of `method` that contains `text`.
    fn wait(&self, method: &str, text: &str) -> String {
        let mut seen = Vec::new();
        loop {
            match self.calls.recv_timeout(Duration::from_secs(60)) {
                Ok((name, body)) if name == method && body.contains(text) => return body,
                Ok(other) => seen.push(other),
                Err(_) => panic!("no {method} with {text:?}, but {seen:#?}"),
            }
        }
    }
}

/// (last part of the path, body), or `None` if the client ended before its
/// request was complete.
fn request(stream: &TcpStream) -> Option<(String, String)> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    if !first.ends_with('\n') {
        return None;
    }
    assert!(first.contains(TOKEN), "{first}");
    let path = first.split(' ').nth(1).unwrap();
    let method = path.rsplit('/').next().unwrap().to_string();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        if !line.ends_with('\n') {
            return None;
        }
        let line = line.trim_end().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(n) = line.strip_prefix("content-length:") {
            length = n.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some((method, String::from_utf8(body).unwrap()))
}

fn reply(stream: &mut TcpStream, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

#[test]
fn a_task_with_a_file_an_approval_and_a_file_in_return() {
    let dir = loopback::setup("gateway", "{}");
    let telegram = Telegram::start();
    // The command also proves that the token does not reach the agent.
    let command = if cfg!(windows) {
        "\"token=[$env:AGENTKIT_TELEGRAM_TOKEN]\" > out.txt"
    } else {
        "echo \"token=[$AGENTKIT_TELEGRAM_TOKEN]\" > out.txt"
    };
    let call = json!({"tool_calls": [{"index": 0, "id": "c1", "function":
        {"name": "run_shell", "arguments": json!({"command": command}).to_string()}}]});
    let (model, requests) = loopback::serve(vec![
        (200, loopback::sse(call, None)),
        (
            200,
            loopback::sse(
                json!({"content": "Here is **it**:\n[[file:out.txt]]"}),
                None,
            ),
        ),
    ]);
    let ws = dir.join("ws");
    let config = json!({"telegram": {"api": telegram.api, "users": [ME],
        "chats": {ME.to_string(): ws}}});
    std::fs::write(dir.join("home/gateway.json"), config.to_string()).unwrap();
    let mut gateway = loopback::command(
        &dir,
        Some(&model),
        &["gateway", "--provider", "openai", "--no-mcp", "--no-graph"],
    );
    gateway
        .env("AGENTKIT_TELEGRAM_TOKEN", TOKEN)
        .stderr(std::process::Stdio::inherit());
    let _gateway = Gateway(gateway.spawn().unwrap());

    let message = |update: i64, from: i64, text: &str| {
        json!({"update_id": update, "message": {"from": {"id": from}, "chat": {"id": ME},
            "caption": text, "document": {"file_id": "f", "file_name": "../a.txt"}}})
    };
    telegram.updates.send(message(1, 666, "stranger")).unwrap();
    telegram.updates.send(message(2, ME, "do it")).unwrap();

    let question = telegram.wait("sendMessage", "Shell: ");
    let question: Value = serde_json::from_str(&question).unwrap();
    assert!(question["text"].as_str().unwrap().contains(command));
    assert!(
        !ws.join("out.txt").exists(),
        "nothing runs before the click"
    );
    let buttons = question["reply_markup"]["inline_keyboard"].as_array();
    assert_eq!(buttons.unwrap().len(), 3);

    // The question is the newest message; older IDs are not questions.
    for (update, id) in (3..).zip(1..=6) {
        let click = json!({"update_id": update, "callback_query": {"id": "q",
            "from": {"id": ME}, "message": {"message_id": id, "chat": {"id": ME}}, "data": "0"}});
        telegram.updates.send(click).unwrap();
    }
    telegram.wait("editMessageText", "→");
    let answer = telegram.wait("sendMessage", "Here is");
    assert!(answer.contains("<b>it</b>") && !answer.contains("[[file"));
    let upload = telegram.wait("sendDocument", "out.txt");
    let written = if cfg!(windows) { "out.txt" } else { "token=[]" };
    assert!(upload.contains(written), "{upload}");

    let requests = requests.join().unwrap();
    assert!(requests[0].contains(".agentkit/chat/a.txt"));
    assert!(!requests[0].contains("stranger"));
    let stored = std::fs::read(ws.join(".agentkit/chat/a.txt")).unwrap();
    assert_eq!(stored, b"uploaded");
    drop(_gateway);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_wrong_setup_ends_before_anything_starts() {
    let dir = loopback::setup("gateway_setup", "{}");
    let run = |args: &[&str]| {
        let out = loopback::command(&dir, None, args).output().unwrap();
        (out.status.code(), loopback::stderr(&out))
    };
    let (code, error) = run(&["gateway"]);
    assert_eq!(code, Some(3));
    assert!(error.contains("gateway.json"), "{error}");

    let config = json!({"telegram": {"users": [1], "chats": {"1": dir.join("ws")}}});
    std::fs::write(dir.join("home/gateway.json"), config.to_string()).unwrap();
    let (code, error) = run(&["gateway"]);
    assert_eq!(code, Some(3));
    assert!(error.contains("no bot token"), "{error}");
    let (code, error) = run(&["gateway", "-y"]);
    assert_eq!(code, Some(3));
    assert!(error.contains("-y"), "{error}");
    std::fs::remove_dir_all(&dir).ok();
}

/// The gateway ends and starts again; the chat goes on where it was.
#[test]
fn a_chat_continues_after_a_restart_of_the_gateway() {
    let dir = loopback::setup("gateway_restart", "{}");
    let telegram = Telegram::start();
    let answer = |text: &str| (200, loopback::sse(json!({"content": text}), None));
    let (model, requests) = loopback::serve(vec![answer("I will."), answer("It was 4711.")]);
    let config = json!({"telegram": {"api": telegram.api, "users": [ME],
        "chats": {ME.to_string(): dir.join("ws")}}});
    std::fs::write(dir.join("home/gateway.json"), config.to_string()).unwrap();
    let start = || {
        let mut gateway = loopback::command(
            &dir,
            Some(&model),
            &["gateway", "--provider", "openai", "--no-mcp"],
        );
        gateway
            .env("AGENTKIT_TELEGRAM_TOKEN", TOKEN)
            .stderr(std::process::Stdio::inherit());
        Gateway(gateway.spawn().unwrap())
    };
    let write = |update: i64, text: &str| {
        let message = json!({"update_id": update, "message": {"from": {"id": ME},
            "chat": {"id": ME}, "text": text}});
        telegram.updates.send(message).unwrap();
    };

    let gateway = start();
    write(1, "remember the number 4711");
    telegram.wait("sendMessage", "New session in ws.");
    telegram.wait("sendMessage", "I will.");
    drop(gateway);

    let gateway = start();
    write(2, "which number was it?");
    telegram.wait("sendMessage", "Session continued in ws.");
    telegram.wait("sendMessage", "It was 4711.");
    drop(gateway);
    let requests = requests.join().unwrap();
    assert!(requests[1].contains("remember the number 4711"));
    assert!(requests[1].contains("I will."));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_wrong_permission_timeout_is_refused() {
    let dir = loopback::setup("permission_timeout", "{}");
    for args in [
        &["acp", "--permission-timeout", "soon"][..],
        &[
            "acp",
            "--connect",
            "127.0.0.1:9",
            "--permission-timeout",
            "1h",
        ],
        &["gateway", "--permission-timeout", "1h"],
    ] {
        let out = loopback::command(&dir, None, args).output().unwrap();
        assert_eq!(out.status.code(), Some(3), "{args:?}");
        let error = loopback::stderr(&out);
        assert!(error.contains("--permission-timeout"), "{error}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// The `env` section of `config.json` is read by the agent as well.
#[test]
fn a_token_from_the_user_configuration_does_not_reach_the_agent() {
    let config = json!({"env": {"AGENTKIT_TELEGRAM_TOKEN": TOKEN}});
    let dir = loopback::setup("gateway_config_env", &config.to_string());
    let telegram = Telegram::start();
    let command = if cfg!(windows) {
        "echo \"token=[$env:AGENTKIT_TELEGRAM_TOKEN]\""
    } else {
        "echo \"token=[$AGENTKIT_TELEGRAM_TOKEN]\""
    };
    let call = json!({"tool_calls": [{"index": 0, "id": "c1", "function":
        {"name": "run_shell", "arguments": json!({"command": command}).to_string()}}]});
    let (model, requests) = loopback::serve(vec![
        (200, loopback::sse(call, None)),
        (200, loopback::sse(json!({"content": "finished"}), None)),
    ]);
    let config = json!({"telegram": {"api": telegram.api, "users": [ME],
        "chats": {ME.to_string(): dir.join("ws")}}});
    std::fs::write(dir.join("home/gateway.json"), config.to_string()).unwrap();
    let mut gateway = loopback::command(
        &dir,
        Some(&model),
        &["gateway", "--provider", "openai", "--no-mcp", "--no-graph"],
    );
    let _gateway = Gateway(
        gateway
            .stderr(std::process::Stdio::inherit())
            .spawn()
            .unwrap(),
    );

    let task = json!({"update_id": 1, "message": {"from": {"id": ME}, "chat": {"id": ME},
        "text": "do it"}});
    telegram.updates.send(task).unwrap();
    telegram.wait("sendMessage", "Shell: ");
    for (update, id) in (2..).zip(1..=6) {
        let click = json!({"update_id": update, "callback_query": {"id": "q",
            "from": {"id": ME}, "message": {"message_id": id, "chat": {"id": ME}}, "data": "0"}});
        telegram.updates.send(click).unwrap();
    }
    telegram.wait("sendMessage", "finished");
    let requests = requests.join().unwrap();
    assert!(requests[1].contains("token=[]"), "{}", requests[1]);
    drop(_gateway);
    std::fs::remove_dir_all(&dir).ok();
}
