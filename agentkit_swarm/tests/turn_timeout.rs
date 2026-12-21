//! Per-turn timeout (`SwarmBuilder::turn_timeout`). Offline, with a scripted
//! `FakeLlm` and a local tool that blocks for a while.

use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{Agent, Strategy};
use agentkit_swarm::{SwarmBuilder, SwarmEvent};
use serde_json::json;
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
