//! Prefix stability of the managed context above the Soft watermark (issue #315).
//!
//! Above Soft every render runs a Minor GC, and its TTL phase removes the tool
//! results that just outlived their TTL. Each removal changes the rendered
//! history somewhere in the middle, so the provider's prompt cache (a prefix
//! cache) can only reuse the part in front of it. This test drives a realistic
//! agent loop (one `read_file` round trip per model call) through
//! [`ManagedContext`] and counts, per turn above Soft:
//!
//! - turns whose `cache_prefix_hash` (`render_served` event; static region =
//!   system prompt and tool definitions) changes, and
//! - turns whose request is not an append-only extension of the previous one
//!   (the previous message list is no longer a prefix), which is what the
//!   provider cache actually keys on.
//!
//! Decision rule of the issue: batch TTL evictions only if the prefix changes
//! on more than a quarter of the turns above Soft. Measured without batching
//! (heuristic counter and tiktoken alike): the static hash never changes, the
//! message prefix breaks on 26 of 28 turns above Soft (93 %). So TTL evictions
//! are batched now (`TTL_EVICTION_BATCH_TURNS` in `src/context.rs`): 6 of 28
//! (21 %). These tests pin the result.
//!
//! Run with `--nocapture` to see the numbers.

#![cfg(feature = "ctxman")]

use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::ManagedContext;
use serde_json::{json, Value};

/// Model calls of the scenario. Stays below the `user_msg` TTL (40), so the
/// only TTL-driven evictions are the tool results.
const TURNS: usize = 38;

/// agentkit's `tool_result` TTL (`TOOL_RESULT_TTL` in `src/context.rs`).
const TTL: usize = 12;

/// One tool result, padded to the same length every turn. Small enough to stay
/// below the externalization threshold: only TTL eviction moves anything.
fn tool_output(turn: usize) -> String {
    let line = format!("fn item_{turn:03}() -> u32 {{ {turn} }} // body of file_{turn:03}.rs\n");
    line.repeat(16)
}

fn tool_call(turn: usize) -> Value {
    json!({
        "id": format!("call_{turn:03}"),
        "type": "function",
        "function": {
            "name": "read_file",
            "arguments": format!("{{\"path\":\"src/file_{turn:03}.rs\"}}"),
        },
    })
}

fn add_round_trip(ctx: &ManagedContext, turn: usize) {
    ctx.add_assistant(None, &[tool_call(turn)]);
    ctx.add_tool_result(&format!("call_{turn:03}"), "read_file", &tool_output(turn));
}

/// A large fixed system prompt, so the live tool results are a minority of the
/// context and the scenario sits between Soft and Hard with room to spare.
fn system_prompt() -> String {
    "You are a coding agent. Read files, change them, run the tests.\n".repeat(400)
}

/// Budget for which the steady state (TTL + 1 live round trips) fills `share`
/// of the context. Measured with the active token counter, so the scenario
/// holds for the heuristic and for tiktoken.
fn calibrated_budget(share: f64) -> u32 {
    let ctx = ManagedContext::ephemeral(1_000_000, Arc::new(FakeLlm::new(vec![]))).unwrap();
    ctx.set_system(&system_prompt()).unwrap();
    ctx.add_user("Refactor the item functions.");
    let base = ctx.tokens_total();
    add_round_trip(&ctx, 0);
    let unit = ctx.tokens_total() - base;
    assert!(unit > 0 && base > 0);
    ((base + (TTL as i64 + 1) * unit) as f64 / share).ceil() as u32
}

#[derive(Debug, Default)]
struct Measurement {
    turns_above_soft: usize,
    turns_above_hard: usize,
    hash_changes: usize,
    prefix_breaks: usize,
    unit_evictions: usize,
    gc_runs_with_eviction: usize,
    max_tool_results: usize,
    compaction_calls: usize,
}

fn measure(steady_share: f64) -> Measurement {
    let llm = Arc::new(FakeLlm::new(vec![]));
    let ctx = ManagedContext::ephemeral(calibrated_budget(steady_share), llm.clone()).unwrap();
    ctx.set_system(&system_prompt()).unwrap();
    ctx.add_user("Refactor the item functions.");

    let mut m = Measurement::default();
    let mut previous: Option<(Vec<Value>, String)> = None;
    for turn in 0..TURNS {
        add_round_trip(&ctx, turn);
        let messages = ctx.messages().unwrap();
        let events = ctx.take_events();

        // The first watermark of the turn is the one of the turn's own render,
        // before any GC re-render.
        let level = events
            .iter()
            .find(|e| e["event_type"] == "watermark_crossed")
            .and_then(|e| e["payload"]["level"].as_str())
            .unwrap_or("ok")
            .to_string();
        let hash = events
            .iter()
            .rev()
            .find(|e| e["event_type"] == "render_served")
            .and_then(|e| e["payload"]["cache_prefix_hash"].as_str())
            .expect("every render emits render_served")
            .to_string();
        let evicted = events
            .iter()
            .filter(|e| e["event_type"] == "unit_evicted")
            .count();
        m.unit_evictions += evicted;
        if evicted > 0 {
            m.gc_runs_with_eviction += 1;
        }
        m.max_tool_results = m
            .max_tool_results
            .max(messages.iter().filter(|msg| msg["role"] == "tool").count());

        if level != "ok" {
            m.turns_above_soft += 1;
            if level != "soft" {
                m.turns_above_hard += 1;
            }
            if let Some((prev_messages, prev_hash)) = &previous {
                if *prev_hash != hash {
                    m.hash_changes += 1;
                }
                if !messages.starts_with(prev_messages) {
                    m.prefix_breaks += 1;
                }
            }
        }
        previous = Some((messages, hash));
    }
    m.compaction_calls = llm.complete_calls();
    m
}

#[test]
fn ttl_evictions_above_soft_keep_the_prompt_prefix_stable() {
    // Steady state at 64 %: above Soft (60 %), with room below the batching
    // ceiling (70 %, half way to Hard at 80 %).
    let m = measure(0.64);
    eprintln!("issue #315 prefix stability: {m:?}");

    // The scenario really is what it claims to be.
    assert!(m.turns_above_soft >= 20, "{m:?}");
    assert_eq!(m.turns_above_hard, 0, "{m:?}");
    assert_eq!(
        m.compaction_calls, 0,
        "no compaction in this scenario: {m:?}"
    );
    assert!(
        m.unit_evictions >= TURNS - TTL - 6,
        "TTL still evicts: {m:?}"
    );

    // The static region never changes: TTL eviction only touches history.
    assert_eq!(m.hash_changes, 0, "{m:?}");

    // Decision rule of #315: at most a quarter of the turns above Soft may
    // break the request prefix.
    assert!(
        m.prefix_breaks * 4 <= m.turns_above_soft,
        "prefix breaks on more than a quarter of the turns above Soft: {m:?}"
    );
    // Every break is one batched GC run, not one per expired result.
    assert_eq!(m.prefix_breaks, m.gc_runs_with_eviction, "{m:?}");
    assert!(m.unit_evictions > m.gc_runs_with_eviction, "{m:?}");

    // Batching only delays an eviction by a bounded number of turns.
    assert!(
        m.max_tool_results <= TTL + 1 + 4,
        "expired results linger too long: {m:?}"
    );
}

#[test]
fn ttl_batching_stops_half_way_to_hard() {
    // Steady state at 74 %: above the batching ceiling (70 %). Expired results
    // go at once, as without batching, so waiting never pushes into Hard.
    let m = measure(0.74);
    eprintln!("issue #315 above the batching ceiling: {m:?}");

    assert!(m.turns_above_soft >= 20, "{m:?}");
    assert_eq!(m.turns_above_hard, 0, "{m:?}");
    assert_eq!(m.compaction_calls, 0, "{m:?}");
    // One eviction per GC run and no expired result left behind.
    assert_eq!(m.unit_evictions, m.gc_runs_with_eviction, "{m:?}");
    assert!(m.max_tool_results <= TTL + 1, "{m:?}");
}
