//! A client of the MCP server cancels a call (issue #590).

use std::io::{BufReader, Read, Result, Write};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentkit::mcp_server::{current_cancel, serve_with_cancel};
use agentkit::ToolRegistry;
use serde_json::{json, Value};

const WAIT: Duration = Duration::from_secs(20);

/// The lines of the client; the end of the channel is the end of the input.
struct Input(Receiver<Vec<u8>>);

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        let line = self.0.recv().unwrap_or_default();
        buf[..line.len()].copy_from_slice(&line);
        Ok(line.len())
    }
}

struct Output(Sender<Value>, Vec<u8>);

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.1.extend_from_slice(buf);
        while let Some(end) = self.1.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.1.drain(..=end).collect();
            let _ = self.0.send(serde_json::from_slice(&line).unwrap());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

struct Client {
    input: Sender<Vec<u8>>,
    replies: Receiver<Value>,
    /// The name of each `work` call that starts, and how it ends.
    events: Receiver<String>,
}

impl Client {
    fn connect() -> Client {
        let (input, lines) = channel();
        let (output, replies) = channel();
        let (log, events) = channel();
        let log = Arc::new(Mutex::new(log));
        let mut tools = ToolRegistry::new();
        tools.add("work", "", json!({"type": "object"}), move |args| {
            let say = |text: String| log.lock().unwrap().send(text).unwrap();
            let name = args["name"].as_str().unwrap();
            say(format!("{name} starts"));
            if name == "crash" {
                panic!("test")
            }
            let cancel = current_cancel().unwrap();
            while name == "long" && !cancel.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            say(format!("{name} ends"));
            Ok(name.to_string())
        });
        std::thread::spawn(move || {
            let input = BufReader::new(Input(lines));
            serve_with_cancel(&tools, None, input, Output(output, Vec::new()), "1").unwrap();
        });
        Client {
            input,
            replies,
            events,
        }
    }

    fn send(&self, message: Value) {
        self.input.send(format!("{message}\n").into()).unwrap();
    }

    fn call(&self, id: u64, name: &str) {
        let params = json!({"name": "work", "arguments": {"name": name}});
        self.send(json!({"id": id, "method": "tools/call", "params": params}));
    }

    fn cancel(&self, id: u64) {
        self.send(json!({"method": "notifications/cancelled", "params": {"requestId": id}}));
    }

    fn event(&self) -> String {
        self.events.recv_timeout(WAIT).expect("no event")
    }

    fn reply(&self) -> Value {
        self.replies.recv_timeout(WAIT).expect("no reply")
    }
}

/// `ping` does not wait for the call. The cancelled calls get no reply, the
/// waiting one does not even start, and the server goes on.
#[test]
fn a_cancelled_call_stops_and_gets_no_reply() {
    let client = Client::connect();
    client.call(1, "long");
    assert_eq!(client.event(), "long starts");
    client.call(2, "waiting");
    client.call(3, "next");
    client.send(json!({"id": 4, "method": "tools/list"}));
    client.send(json!({"id": 5, "method": "ping"}));
    assert_eq!(client.reply()["id"], 5);
    client.cancel(2);
    client.cancel(1);
    for event in ["long ends", "next starts", "next ends"] {
        assert_eq!(client.event(), event);
    }
    assert_eq!(client.reply()["id"], 3);
    assert_eq!(client.reply()["id"], 4);
}

#[test]
fn a_crash_of_a_tool_is_an_error_and_the_server_goes_on() {
    let client = Client::connect();
    client.call(1, "crash");
    let reply = client.reply();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    client.call(2, "next");
    assert_eq!(client.reply()["result"]["content"][0]["text"], "next");
}

/// A script may send its requests and close the input at once.
#[test]
fn the_end_of_the_input_does_not_cancel() {
    let client = Client::connect();
    client.call(1, "first");
    client.call(2, "second");
    drop(client.input);
    let ids: Vec<Value> = client.replies.iter().map(|r| r["id"].clone()).collect();
    assert_eq!(ids, [1, 2]);
}
