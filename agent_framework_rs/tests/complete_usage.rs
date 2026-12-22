//! Usage of `complete()` calls (compaction, fact extraction) reaches the same
//! `token_usage` events — and with them the run totals and `--usage-file` —
//! as the usage of streamed calls. Offline, with `FakeLlm`.

use agentkit::events::TOKEN_USAGE;
use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{
    new_cancel, Agent, AgentEvent, EventData, Llm, Strategy, SwitchLlm, ToolRegistry, Usage,
};
use serde_json::json;
use std::sync::Arc;

/// What the fake model reports for each compaction call.
const COMPACTION: Usage = Usage {
    input_tokens: 777,
    output_tokens: 33,
    cached_input_tokens: 11,
};

/// The usage of every `token_usage` event of one run, in order.
fn usage_events(agent: &mut Agent, task: &str) -> (String, Vec<Usage>) {
    let mut usage = Vec::new();
    let answer = agent.run_cb(task, None, |ev: AgentEvent| {
        if let EventData::TokenUsage(u) = ev.data {
            assert_eq!(ev.etype, TOKEN_USAGE);
            usage.push(u);
        }
    });
    (answer, usage)
}

fn total(usage: &[Usage]) -> Usage {
    let mut sum = Usage::default();
    for u in usage {
        sum.add(u);
    }
    sum
}

fn noop_tools() -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.add(
        "noop",
        "nothing",
        json!({"type": "object", "properties": {}}),
        |_| Ok("ok".to_string()),
    );
    tools
}

/// The budget compaction of the loop: its usage is a `token_usage` event of
/// the same run and part of the run total, next to the stream usage.
#[test]
fn compaction_usage_reaches_run_totals() {
    let mut turns: Vec<Vec<Chunk>> = (0..5)
        .map(|i| {
            vec![
                Chunk::tool(0, &format!("c{i}"), "noop", "{}"),
                Chunk::usage(50_000, 10, 0),
            ]
        })
        .collect();
    turns.push(vec![Chunk::text("done"), Chunk::usage(50_000, 5, 0)]);
    let llm = Arc::new(FakeLlm::new(turns).with_complete_usage(COMPACTION));
    let mut agent = Agent::builder(llm.clone())
        .tools(noop_tools())
        .strategy(Strategy::Plain)
        .token_budget(10_000)
        .build();

    let (answer, usage) = usage_events(&mut agent, "work");

    assert_eq!(answer, "done");
    let compactions = llm.complete_calls();
    assert!(compactions >= 1, "no compaction ran");
    let from_compaction = usage.iter().filter(|u| **u == COMPACTION).count();
    assert_eq!(from_compaction, compactions, "{usage:?}");
    // Six streamed calls plus every compaction call.
    assert_eq!(usage.len(), 6 + compactions);
    let sum = total(&usage);
    assert_eq!(
        sum.input_tokens,
        6 * 50_000 + compactions as u64 * COMPACTION.input_tokens
    );
    assert_eq!(
        sum.output_tokens,
        55 + compactions as u64 * COMPACTION.output_tokens
    );
    assert_eq!(
        sum.cached_input_tokens,
        compactions as u64 * COMPACTION.cached_input_tokens
    );
}

/// `/compact` runs outside a run, with no event sink: its usage is emitted
/// by the next run, exactly once.
#[test]
fn manual_compaction_usage_is_emitted_by_the_next_run() {
    let llm = Arc::new(
        FakeLlm::new(vec![
            vec![Chunk::text("first"), Chunk::usage(10, 1, 0)],
            vec![Chunk::text("second"), Chunk::usage(10, 1, 0)],
        ])
        .with_complete_usage(COMPACTION),
    );
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .system("sys")
        .token_budget(1_000_000)
        .build();
    for i in 0..10 {
        agent.memory.add_user(&format!("question {i}"));
    }
    assert!(agent.compact_now(None));
    assert_eq!(llm.complete_calls(), 1);

    let (_, first) = usage_events(&mut agent, "go");
    assert_eq!(
        first.iter().filter(|u| **u == COMPACTION).count(),
        1,
        "{first:?}"
    );
    assert_eq!(first.len(), 2);

    let (_, second) = usage_events(&mut agent, "again");
    assert!(!second.contains(&COMPACTION), "reported twice: {second:?}");
}

/// A stop pressed on compaction usage (`--token-limit`) holds back the next
/// model request: the compaction's step sends none.
#[test]
fn stop_on_compaction_usage_prevents_the_next_request() {
    let turns: Vec<Vec<Chunk>> = (0..6)
        .map(|i| {
            vec![
                Chunk::tool(0, &format!("c{i}"), "noop", "{}"),
                Chunk::usage(50_000, 10, 0),
            ]
        })
        .collect();
    let llm = Arc::new(FakeLlm::new(turns).with_complete_usage(COMPACTION));
    let mut agent = Agent::builder(llm.clone())
        .tools(noop_tools())
        .strategy(Strategy::Plain)
        .token_budget(10_000)
        .build();
    let cancel = new_cancel();
    let stop = cancel.clone();
    let mut streams_at_stop = None;
    let probe = llm.clone();
    agent.run_cb("work", Some(&cancel), |ev: AgentEvent| {
        if matches!(ev.data, EventData::TokenUsage(u) if u == COMPACTION) {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            streams_at_stop.get_or_insert(probe.calls());
        }
    });
    let at_stop = streams_at_stop.expect("no compaction usage reported");
    assert_eq!(llm.calls(), at_stop, "a request went out after the stop");
}

/// A model without usage on `complete()` adds no `token_usage` event.
#[test]
fn compaction_without_reported_usage_adds_no_event() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]]));
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .system("sys")
        .build();
    for i in 0..10 {
        agent.memory.add_user(&format!("question {i}"));
    }
    assert!(agent.compact_now(None));
    let (_, usage) = usage_events(&mut agent, "go");
    assert!(usage.is_empty(), "{usage:?}");
}

/// The `usage_reported` flag of every `model_call` record of one run.
fn model_calls(agent: &mut Agent, task: &str) -> Vec<bool> {
    let mut calls = Vec::new();
    agent.run_cb(task, None, |ev: AgentEvent| {
        if let EventData::Structured { kind, payload } = ev.data {
            if kind == agentkit::MODEL_CALL {
                calls.push(payload["usage_reported"].as_bool().unwrap());
            }
        }
    });
    calls
}

/// Every `complete()` call is one `model_call` record, with or without usage
/// (#381); a streamed call has none.
#[test]
fn every_complete_call_is_one_model_call_record() {
    for reported in [false, true] {
        let mut llm = FakeLlm::new(vec![vec![Chunk::text("ok")]]);
        if reported {
            llm = llm.with_complete_usage(COMPACTION);
        }
        let mut agent = Agent::builder(Arc::new(llm))
            .strategy(Strategy::Plain)
            .system("sys")
            .build();
        for i in 0..10 {
            agent.memory.add_user(&format!("question {i}"));
        }
        assert!(agent.compact_now(None));
        assert_eq!(model_calls(&mut agent, "go"), vec![reported]);
    }
}

/// `SwitchLlm` (the wrapper every frontend uses) forwards the usage.
#[test]
fn switch_llm_forwards_complete_usage() {
    let inner = Arc::new(FakeLlm::new(vec![]).with_complete_usage(COMPACTION));
    let switch = SwitchLlm::new(inner, "fake");
    let (reply, usage) =
        switch.complete_with_usage(&[json!({"role": "user", "content": "x"})], None);
    assert!(reply.unwrap().content.is_some());
    assert_eq!(usage, Some(COMPACTION));
}

#[cfg(feature = "ctxman")]
mod ctxman {
    use super::*;
    use agentkit::{ManagedContext, ManagedContextConfig};

    fn context(name: &str, compaction_llm: Arc<FakeLlm>) -> (std::path::PathBuf, ManagedContext) {
        let dir = std::env::temp_dir().join(format!("agentkit_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let mut cfg = ManagedContextConfig::new(dir.clone());
        // Tiny budget: the major GC (fact extraction + summary) must run.
        cfg.budget_tokens = 1_000;
        cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
        cfg.compaction_llm = Some(compaction_llm);
        let ctx = ManagedContext::new(cfg, Arc::new(FakeLlm::new(vec![]))).unwrap();
        (dir, ctx)
    }

    /// ctxman's compaction and fact extraction: one usage entry per call,
    /// taken exactly once.
    #[test]
    fn ctx_compaction_usage_is_collected_per_call() {
        let compaction_llm = Arc::new(FakeLlm::new(vec![]).with_complete_usage(COMPACTION));
        let (dir, ctx) = context("ctxusage", compaction_llm.clone());
        for i in 0..6 {
            ctx.add_user(&format!("message {i}: {}", "z".repeat(800)));
        }
        let _ = ctx.messages();

        let calls = compaction_llm.complete_calls();
        let prompts: Vec<String> = compaction_llm
            .seen_completes
            .lock()
            .unwrap()
            .iter()
            .map(|m| m[0]["content"].as_str().unwrap_or("").to_string())
            .collect();
        // Fact extraction uses its own prompt (see `LlmCompactionModel`).
        let facts = prompts
            .iter()
            .filter(|p| p.starts_with("Extrahiere"))
            .count();
        assert!(facts >= 1, "no fact extraction ran");
        assert!(calls > facts, "no summary ran");
        assert_eq!(ctx.take_usage(), vec![COMPACTION; calls]);
        assert!(ctx.take_usage().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// In a run, the usage of ctxman's calls becomes `token_usage` events.
    #[test]
    fn ctx_compaction_usage_reaches_run_events() {
        let compaction_llm = Arc::new(FakeLlm::new(vec![]).with_complete_usage(COMPACTION));
        let (dir, ctx) = context("ctxrunusage", compaction_llm.clone());
        for i in 0..6 {
            ctx.add_user(&format!("message {i}: {}", "z".repeat(800)));
        }
        let llm = Arc::new(FakeLlm::new(vec![vec![
            Chunk::text("done"),
            Chunk::usage(100, 2, 0),
        ]]));
        let mut agent = Agent::builder(llm)
            .strategy(Strategy::Plain)
            .managed_context(ctx)
            .build();

        let (_, usage) = usage_events(&mut agent, "work");

        let calls = compaction_llm.complete_calls();
        assert!(calls >= 1, "no compaction ran");
        assert_eq!(usage.iter().filter(|u| **u == COMPACTION).count(), calls);
        assert_eq!(usage.len(), calls + 1, "{usage:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ctxman's calls are `model_call` records too when the model reports no
    /// usage.
    #[test]
    fn ctx_compaction_without_usage_reaches_run_events() {
        let compaction_llm = Arc::new(FakeLlm::new(vec![]));
        let (dir, ctx) = context("ctxnousage", compaction_llm.clone());
        for i in 0..6 {
            ctx.add_user(&format!("message {i}: {}", "z".repeat(800)));
        }
        let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![vec![Chunk::text("done")]])))
            .strategy(Strategy::Plain)
            .managed_context(ctx)
            .build();

        let recorded = model_calls(&mut agent, "work");

        let calls = compaction_llm.complete_calls();
        assert!(calls >= 1, "no compaction ran");
        assert_eq!(recorded, vec![false; calls]);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// A stop during a compaction prevents the request of the step that had
/// already begun: only the compaction is a model call.
#[test]
fn a_step_stopped_before_its_request_is_no_model_call() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("not sent")]]));
    let mut agent = Agent::builder(llm.clone())
        .strategy(Strategy::Plain)
        .system("sys")
        .build();
    for i in 0..10 {
        agent.memory.add_user(&format!("question {i}"));
    }
    assert!(agent.compact_now(None));
    let cancel = agentkit::new_cancel();
    let mut count = agentkit::ModelCallCount::default();
    agent.run_cb("go", Some(&cancel), |ev: AgentEvent| {
        count.observe(&ev);
        if matches!(&ev.data, EventData::Structured { kind, .. } if kind == agentkit::MODEL_CALL) {
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });
    assert_eq!((llm.complete_calls(), llm.calls()), (1, 0));
    assert_eq!(count.calls(0), 1);
}

/// A compaction with usage followed by a stream without: the usage of the
/// one must not stand in for the step of the other.
#[test]
fn a_metered_compaction_and_an_unmetered_stream_are_two_calls() {
    let llm = FakeLlm::new(vec![vec![Chunk::text("ok")]]).with_complete_usage(COMPACTION);
    let mut agent = Agent::builder(Arc::new(llm))
        .strategy(Strategy::Plain)
        .system("sys")
        .build();
    for i in 0..10 {
        agent.memory.add_user(&format!("question {i}"));
    }
    assert!(agent.compact_now(None));
    let mut count = agentkit::ModelCallCount::default();
    agent.run_cb("go", None, |ev: AgentEvent| count.observe(&ev));
    assert_eq!(count.calls(0), 2);
}
