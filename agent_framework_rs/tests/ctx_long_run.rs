//! What a run with many model calls keeps in its managed context.
#![cfg(feature = "ctxman")]

use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, ManagedContext, ToolRegistry};
use serde_json::json;

/// More than the 40 turns after which ctxman evicts a message. A turn is one
/// model call. The results keep the context above Soft.
const CALLS: usize = 60;

const TASK: &str = "Rename foo to bar, but never touch vendor/.";

/// Runs `short` tasks that are answered at once, and then `TASK` with many
/// calls. Returns the text of each request for `TASK`.
fn long_run(short: &[(&str, &str)]) -> Vec<Vec<String>> {
    let mut turns: Vec<Vec<Chunk>> = Vec::new();
    for (_, answer) in short {
        turns.push(vec![Chunk::text(answer)]);
    }
    for i in 0..CALLS {
        turns.push(vec![Chunk::tool(0, &format!("c{i}"), "read_file", "{}")]);
    }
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
    for (task, answer) in short {
        assert_eq!(agent.run(task), *answer);
    }
    assert_eq!(agent.run(TASK), "done");

    let requests = llm.seen_messages.lock().unwrap();
    let model_steps = short.len() + CALLS + 1;
    assert_eq!(requests.len(), model_steps, "no compaction");
    requests[short.len()..]
        .iter()
        .map(|request| {
            let text = |m: &serde_json::Value| m["content"].as_str().unwrap_or("").to_string();
            request.iter().map(text).collect()
        })
        .collect()
}

fn holds(request: &[String], text: &str) -> bool {
    request.iter().any(|message| message.contains(text))
}

#[test]
fn the_task_stays_in_every_request_of_a_long_run() {
    for (i, request) in long_run(&[]).iter().enumerate() {
        assert!(holds(request, TASK), "missing in model call {}", i + 1);
    }
}

/// Without its answer a finished task would look like one still to be done.
#[test]
fn an_earlier_task_never_stays_without_its_answer() {
    let requests = long_run(&[("Increment the version once.", "It is 1.2 now.")]);
    for (i, request) in requests.iter().enumerate() {
        assert!(holds(request, TASK), "missing in model call {}", i + 1);
        // The answer is one turn younger, so it may stay one call longer.
        let answered = holds(request, "It is 1.2 now.");
        assert!(
            answered || !holds(request, "Increment the version"),
            "model call {}",
            i + 1
        );
    }
    assert!(holds(&requests[0], "Increment the version"));
    assert!(!holds(&requests[CALLS], "Increment the version"));
}
