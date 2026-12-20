//! Connect-error retry (`Agent::connect_retry_budget`): offline, scripted failures
//! through a `Llm` that answers like the HTTP adapter does for a transport error.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentkit::events::STRUCTURED;
use agentkit::llm::{Chunk, ChunkStream};
use agentkit::testing::FakeLlm;
use agentkit::{
    connect_retry_line, new_cancel, Agent, Cancel, EventData, ToolRegistry, CONNECT_RETRY,
};
use serde_json::Value;

const CONNECT_ERROR: &str = "Netzwerkfehler (ConnectionFailed): timed out";

/// Fails the first `errors.len()` streams with the scripted texts, then answers.
struct ScriptedFailures {
    errors: Vec<String>,
    calls: AtomicUsize,
    cancel: Option<Cancel>,
    inner: FakeLlm,
}

impl ScriptedFailures {
    fn new(errors: Vec<&str>) -> Arc<Self> {
        Arc::new(Self {
            errors: errors.into_iter().map(String::from).collect(),
            calls: AtomicUsize::new(0),
            cancel: None,
            inner: FakeLlm::new(vec![vec![Chunk::text("answer after the outage")]]),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl agentkit::Llm for ScriptedFailures {
    fn complete(
        &self,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> Result<agentkit::Message, String> {
        self.inner.complete(messages, tools)
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        match self.errors.get(n) {
            Some(e) => {
                if let Some(c) = &self.cancel {
                    c.store(true, Ordering::Relaxed);
                }
                Err(e.clone())
            }
            None => self.inner.stream(messages, tools),
        }
    }
}

fn agent(llm: Arc<ScriptedFailures>, backoff_ms: u64, budget: Duration) -> Agent {
    Agent::builder(llm)
        .tools(ToolRegistry::new())
        .retry_backoff_ms(backoff_ms)
        .connect_retry_budget(budget)
        .build()
}

/// The `connect_retry` records of a run, in order.
fn run_collecting(agent: &mut Agent, cancel: Option<&Cancel>) -> (String, Vec<Value>, String) {
    let mut records = Vec::new();
    let mut error = String::new();
    let out = agent.run_with_events("hi", cancel, |ev| match ev.data {
        EventData::Structured { kind, payload } if kind == CONNECT_RETRY => {
            assert_eq!(ev.etype, STRUCTURED);
            records.push(payload);
        }
        EventData::Error { error: e, .. } => error = e,
        _ => {}
    });
    (out, records, error)
}

/// More connect errors than the three provider attempts: the run survives them,
/// the gap grows, and every pause is announced.
#[test]
fn connect_errors_are_retried_beyond_three_attempts() {
    let llm = ScriptedFailures::new(vec![CONNECT_ERROR; 5]);
    let mut agent = agent(llm.clone(), 2, Duration::from_secs(30));

    let (out, records, _) = run_collecting(&mut agent, None);

    assert_eq!(out, "answer after the outage");
    assert_eq!(llm.calls(), 6);
    let waits: Vec<u64> = records
        .iter()
        .map(|r| r["wait_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(waits, [2, 4, 8, 16, 32]);
    assert_eq!(records[0]["failures"], 1);
    assert_eq!(records[0]["budget_ms"], 30_000);
    assert!(records[0]["error"]
        .as_str()
        .unwrap()
        .starts_with("Netzwerkfehler"));
}

/// Default (no budget): unchanged, three attempts, no records.
#[test]
fn without_budget_connect_errors_give_up_after_three_attempts() {
    let llm = ScriptedFailures::new(vec![CONNECT_ERROR; 5]);
    let mut agent = agent(llm.clone(), 1, Duration::ZERO);

    let (out, records, error) = run_collecting(&mut agent, None);

    assert_eq!(out, "(keine Antwort)");
    assert_eq!(llm.calls(), 3);
    assert!(records.is_empty());
    assert!(error.starts_with("Netzwerkfehler"), "{error}");
}

/// A permanent outage ends when the budget is used up, with the usual failure
/// (`(keine Antwort)` plus the connect error), not a new kind of ending.
#[test]
fn exhausted_budget_ends_with_the_usual_failure() {
    let llm = ScriptedFailures::new(vec![CONNECT_ERROR; 10_000]);
    let mut agent = agent(llm.clone(), 5, Duration::from_millis(150));

    let start = Instant::now();
    let (out, records, error) = run_collecting(&mut agent, None);

    assert_eq!(out, "(keine Antwort)");
    assert!(error.starts_with("Netzwerkfehler"), "{error}");
    assert!(
        llm.calls() > 3,
        "budget was not used: {} calls",
        llm.calls()
    );
    assert!(!records.is_empty());
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

/// The budget is for connect errors only: a provider reply keeps its three
/// attempts, however large the budget is.
#[test]
fn provider_replies_do_not_use_the_connect_budget() {
    let llm = ScriptedFailures::new(vec!["HTTP 503: overloaded"; 10]);
    let mut agent = agent(llm.clone(), 1, Duration::from_secs(30));

    let (out, records, _) = run_collecting(&mut agent, None);

    assert_eq!(out, "(keine Antwort)");
    assert_eq!(llm.calls(), 3);
    assert!(records.is_empty());
}

/// Connect errors do not eat the attempts of provider replies: two outages and
/// two 429s in a row still end in an answer.
#[test]
fn connect_errors_leave_the_provider_attempts_intact() {
    let llm = ScriptedFailures::new(vec![
        CONNECT_ERROR,
        CONNECT_ERROR,
        "HTTP 429 (Rate-Limit): slow down",
        "HTTP 429 (Rate-Limit): slow down",
    ]);
    let mut agent = agent(llm.clone(), 1, Duration::from_secs(30));

    let (out, records, _) = run_collecting(&mut agent, None);

    assert_eq!(out, "answer after the outage");
    assert_eq!(llm.calls(), 5);
    assert_eq!(records.len(), 2);
}

/// `retry_backoff_ms == 0` keeps meaning "never wait": without a pause the
/// budget would never run down, so the old three attempts apply.
#[test]
fn zero_backoff_never_waits_even_with_a_budget() {
    let llm = ScriptedFailures::new(vec![CONNECT_ERROR; 10]);
    let mut agent = agent(llm.clone(), 0, Duration::from_secs(30));

    let (out, records, _) = run_collecting(&mut agent, None);

    assert_eq!(out, "(keine Antwort)");
    assert_eq!(llm.calls(), 3);
    assert!(records.is_empty());
}

/// Stop works during the long wait: the run ends right away, no further attempt.
#[test]
fn stop_button_ends_the_connect_wait() {
    let cancel = new_cancel();
    let llm = Arc::new(ScriptedFailures {
        errors: vec![CONNECT_ERROR.to_string(); 10],
        calls: AtomicUsize::new(0),
        cancel: Some(cancel.clone()),
        inner: FakeLlm::new(vec![]),
    });
    let mut agent = agent(llm.clone(), 5_000, Duration::from_secs(600));

    let start = Instant::now();
    let (out, _, _) = run_collecting(&mut agent, Some(&cancel));

    assert_eq!(out, "(keine Antwort)");
    assert_eq!(llm.calls(), 1);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn status_line_names_failure_count_wait_and_budget() {
    let payload = serde_json::json!({
        "failures": 3, "wait_ms": 4_000, "elapsed_ms": 12_500, "budget_ms": 300_000,
        "error": CONNECT_ERROR,
    });
    let line = connect_retry_line(&payload).unwrap();
    assert!(line.contains("(3x)") && line.contains("4.0s"), "{line}");
    assert!(
        line.contains("300s") && line.ends_with(CONNECT_ERROR),
        "{line}"
    );
    assert_eq!(connect_retry_line(&serde_json::json!({})), None);
}

#[test]
fn connect_pause_cannot_start_a_retry_after_the_budget_expires() {
    let llm = ScriptedFailures::new(vec![CONNECT_ERROR]);
    let mut agent = agent(llm.clone(), 500, Duration::from_millis(10));

    let (out, _, error) = run_collecting(&mut agent, None);

    assert_eq!(out, "(keine Antwort)");
    assert_eq!(error, CONNECT_ERROR);
    assert_eq!(llm.calls(), 1);
}
