//! What a run with many model calls keeps in its managed context.
#![cfg(feature = "ctxman")]

use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, ManagedContext, ToolRegistry};
use serde_json::json;

/// More model calls than the 40 turns after which the ctxman spec evicts user
/// messages, with results that keep the context above Soft.
#[test]
fn the_task_stays_in_every_request_of_a_long_run() {
    let calls = 60;
    let mut turns: Vec<Vec<Chunk>> = (0..calls)
        .map(|i| vec![Chunk::tool(0, &format!("c{i}"), "read_file", "{}")])
        .collect();
    turns.push(vec![Chunk::text("done")]);
    let llm = Arc::new(FakeLlm::new(turns));
    let mut tools = ToolRegistry::new();
    tools.add("read_file", "", json!({"type": "object"}), |_| {
        Ok("some file text here. ".repeat(300))
    });
    let mut agent = Agent::builder(llm.clone())
        .tools(tools)
        .managed_context(ManagedContext::ephemeral(33_333, llm.clone()).unwrap())
        .max_steps(100)
        .build();
    let answer = agent.run("Rename foo to bar, but never touch vendor/.");
    assert_eq!(answer, "done");

    let requests = llm.seen_messages.lock().unwrap();
    assert_eq!(requests.len(), calls + 1, "no compaction, only model steps");
    for (i, request) in requests.iter().enumerate() {
        let kept = request.iter().any(|m| {
            m["role"] == "user"
                && m["content"]
                    .as_str()
                    .unwrap()
                    .contains("never touch vendor/")
        });
        assert!(kept, "the task is missing in model call {}", i + 1);
    }
}
