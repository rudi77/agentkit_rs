//! Per-turn timeout (`SwarmBuilder::turn_timeout`). Offline, with a scripted
//! `FakeLlm` and a local tool that blocks for a while.

use agentkit::llm::{Chunk, ChunkStream, Llm, Message};
use agentkit::testing::FakeLlm;
use agentkit::{Agent, Strategy};
use agentkit_swarm::{SwarmBuilder, SwarmEvent};
use serde_json::{json, Value};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// An agent whose first turn calls the blocking `slow` tool and would then
/// answer; its second turn answers at once.
fn slow_agent(tool_ms: u64) -> Agent {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "s", "slow", "{}")],
        vec![Chunk::text("first turn done")],
        vec![Chunk::text("second turn done")],
    ]));
    let mut agent = Agent::builder(llm)
        .strategy(Strategy::Plain)
        .retry_backoff_ms(0)
        .build();
    agent.tools.add(
        "slow",
        "Blocks for a while.",
        json!({"type": "object", "properties": {}}),
        move |_| {
            std::thread::sleep(Duration::from_millis(tool_ms));
            Ok("slept".to_string())
        },
    );
    agent
}

/// Waits for the next `TurnCompleted` and returns `(success, timed_out)`.
fn next_turn(events: &Receiver<SwarmEvent>) -> (bool, bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(SwarmEvent::TurnCompleted {
            success, timed_out, ..
        }) = events.recv_timeout(Duration::from_millis(50))
        {
            return (success, timed_out);
        }
    }
    panic!("no TurnCompleted within 10 s");
}

/// A turn that exceeds the limit is cancelled and reported as timed out; the
/// member then processes its next message normally.
#[test]
fn turn_over_the_limit_is_cancelled_and_reported() {
    let handle = SwarmBuilder::new("turn-timeout")
        .agent("a", slow_agent(400))
        .turn_timeout(Duration::from_millis(100))
        .build()
        .unwrap()
        .start()
        .unwrap();
    let events = handle.events();

    handle.send_initial("a", "Work slowly.").unwrap();
    assert_eq!(next_turn(&events), (false, true));

    // The cancel flag is reset for the next turn: it runs to its answer.
    handle.send_initial("a", "Answer now.").unwrap();
    assert_eq!(next_turn(&events), (true, false));
    handle.stop();
}

/// Without a timeout (the default) the same slow turn runs to completion.
#[test]
fn without_timeout_a_slow_turn_completes() {
    let handle = SwarmBuilder::new("no-turn-timeout")
        .agent("a", slow_agent(300))
        .build()
        .unwrap()
        .start()
        .unwrap();
    let events = handle.events();

    handle.send_initial("a", "Work slowly.").unwrap();
    assert_eq!(next_turn(&events), (true, false));
    handle.stop();
}

/// A turn that finishes within the limit is neither cancelled nor reported as
/// timed out.
#[test]
fn turn_within_the_limit_is_not_timed_out() {
    let handle = SwarmBuilder::new("turn-within-limit")
        .agent("a", slow_agent(10))
        .turn_timeout(Duration::from_secs(5))
        .build()
        .unwrap()
        .start()
        .unwrap();
    let events = handle.events();

    handle.send_initial("a", "Work quickly.").unwrap();
    assert_eq!(next_turn(&events), (true, false));
    handle.stop();
}

/// An LLM whose stream always fails with a retryable error.
struct FailingLlm;

impl Llm for FailingLlm {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        Err("HTTP 503 unavailable".to_string())
    }

    fn stream(&self, _: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
        Err("HTTP 503 unavailable".to_string())
    }
}

/// A timeout that hits during a retry backoff still counts as timed out,
/// although agentkit then answers with a different sentinel than for a
/// cancelled step.
#[test]
fn timeout_during_retry_backoff_is_reported() {
    let agent = Agent::builder(Arc::new(FailingLlm))
        .strategy(Strategy::Plain)
        .retry_backoff_ms(5_000)
        .build();
    let handle = SwarmBuilder::new("turn-timeout-backoff")
        .agent("a", agent)
        .turn_timeout(Duration::from_millis(100))
        .build()
        .unwrap()
        .start()
        .unwrap();
    let events = handle.events();

    let started = Instant::now();
    handle.send_initial("a", "Answer.").unwrap();
    assert_eq!(next_turn(&events), (false, true));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "backoff was not cut"
    );
    handle.stop();
}

/// A shutdown that cancels the turn before the limit passes is not a
/// timeout, even when the blocking tool returns only after the limit.
#[test]
fn shutdown_before_the_limit_is_not_a_timeout() {
    let handle = SwarmBuilder::new("turn-timeout-shutdown")
        .agent("a", slow_agent(400))
        .turn_timeout(Duration::from_millis(200))
        .build()
        .unwrap()
        .start()
        .unwrap();
    let events = handle.events();

    handle.send_initial("a", "Work slowly.").unwrap();
    // Wait until the turn runs, then stop before the limit.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "turn did not start");
        if let Ok(SwarmEvent::TurnStarted { .. }) = events.recv_timeout(Duration::from_millis(50)) {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(50));
    let _ = handle.stop();
    let timed_out = events.try_iter().find_map(|event| match event {
        SwarmEvent::TurnCompleted { timed_out, .. } => Some(timed_out),
        _ => None,
    });
    assert_eq!(timed_out, Some(false));
}
