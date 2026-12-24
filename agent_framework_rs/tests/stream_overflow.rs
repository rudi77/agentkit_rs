//! A provider can report a request that is too big as an event of the stream,
//! after the 200, as the Responses API does (issue #583).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentkit::llm::{ChunkStream, Message};
use agentkit::{Agent, Chunk, Llm};
use serde_json::Value;

const OVERFLOW: &str = "Fehler im Stream (context_length_exceeded): Your input is too long.";

/// Refuses more than `limit` messages with `error` inside the stream, after
/// `first`.
struct Window {
    error: &'static str,
    limit: usize,
    first: Option<&'static str>,
    requests: AtomicUsize,
    summaries: AtomicUsize,
}

impl Llm for Window {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        self.summaries.fetch_add(1, Ordering::SeqCst);
        Ok(Message {
            content: Some("summary".into()),
            tool_calls: Vec::new(),
        })
    }

    fn stream(&self, messages: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if messages.len() <= self.limit {
            return Ok(Box::new(std::iter::once(Ok(Chunk::text("done")))));
        }
        let first = self.first.map(|text| Ok(Chunk::text(text)));
        Ok(Box::new(first.into_iter().chain([Err(self.error.into())])))
    }
}

/// A run with 20 earlier messages: the answer, requests and summaries.
fn run(limit: usize, first: Option<&'static str>) -> (String, usize, usize) {
    run_with(OVERFLOW, limit, first)
}

fn run_with(
    error: &'static str,
    limit: usize,
    first: Option<&'static str>,
) -> (String, usize, usize) {
    let llm = Arc::new(Window {
        error,
        limit,
        first,
        requests: AtomicUsize::new(0),
        summaries: AtomicUsize::new(0),
    });
    let mut agent = Agent::builder(llm.clone()).retry_backoff_ms(0).build();
    for i in 0..20 {
        agent.memory.add_user(&format!("earlier {i}"));
    }
    let answer = agent.run("go");
    let count = |n: &AtomicUsize| n.load(Ordering::SeqCst);
    (answer, count(&llm.requests), count(&llm.summaries))
}

#[test]
fn an_overflow_in_the_stream_is_compacted_once() {
    assert_eq!(run(10, None), ("done".into(), 2, 1));
    let anthropic = "Anthropic-Fehler (invalid_request_error): prompt is too long";
    assert_eq!(run_with(anthropic, 10, None), ("done".into(), 2, 1));
}

/// The code says what is wrong, the type is generic.
#[cfg(feature = "openai")]
#[test]
fn an_overflow_is_known_by_its_code() {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim().to_lowercase();
            if let Some(n) = line.strip_prefix("content-length:") {
                length = n.trim().parse().unwrap();
            }
            if line.is_empty() {
                break;
            }
        }
        reader.read_exact(&mut vec![0; length]).unwrap();
        let event = "data: {\"error\": {\"type\": \"invalid_request_error\", \"code\": \
                     \"context_length_exceeded\", \"message\": \"too long\"}}\n\n";
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close";
        write!(reader.get_mut(), "{head}\r\n\r\n{event}").unwrap();
    });
    let llm = agentkit::OpenAiLlm::compatible(&url, "k", "m");
    let user = serde_json::json!({"role": "user", "content": "x"});
    let first = llm.stream(&[user], None).unwrap().next().unwrap();
    let error = first.err().unwrap();
    assert_eq!(
        error,
        "Fehler im Stream (context_length_exceeded): too long"
    );
    server.join().unwrap();
}

#[test]
fn an_overflow_that_stays_ends_the_run() {
    assert_eq!(run(0, None), ("(keine Antwort)".into(), 2, 1));
}

/// The user has read the start of the answer: no silent second one.
#[test]
fn an_overflow_after_the_first_text_ends_the_run() {
    assert_eq!(run(10, Some("The ")), ("(keine Antwort)".into(), 1, 0));
}
