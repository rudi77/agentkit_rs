//! What a run with many model calls keeps in its managed context.
#![cfg(feature = "ctxman")]

use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, Llm, ManagedContext, Message, ToolRegistry};
use serde_json::{json, Value};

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

/// Reads a file once and then follows references until it sees the content.
struct FollowsReferences;

impl Llm for FollowsReferences {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        Err("no compaction expected".into())
    }

    fn stream(
        &self,
        messages: &[Value],
        tools: Option<&[Value]>,
    ) -> Result<agentkit::llm::ChunkStream, String> {
        let result = messages.iter().rev().find(|m| m["role"] == "tool");
        let result = result.map(|m| m["content"].as_str().unwrap());
        let reference = result.and_then(|text| {
            let id = text.split("segment_id=\"").nth(1)?;
            Some(json!({"segment_id": id.split('"').next()?}).to_string())
        });
        let reply = match (result, reference) {
            (None, _) => Chunk::tool(0, "read", "read_file", "{}"),
            (_, Some(args)) => {
                let id = format!("expand{}", messages.len());
                Chunk::tool(0, &id, "expand_context_ref", &args)
            }
            (Some(text), None) => Chunk::text(text),
        };
        FakeLlm::new(vec![vec![reply]]).stream(messages, tools)
    }
}

/// Above Soft, large results are moved out at once. What the model then asks
/// for by reference has to reach it.
#[test]
fn an_expanded_reference_is_readable_above_soft() {
    let llm = Arc::new(FollowsReferences);
    let file = "some file text here. ".repeat(600);
    let text = file.clone();
    let mut tools = ToolRegistry::new();
    tools.add("read_file", "", json!({"type": "object"}), move |_| {
        Ok(text.clone())
    });
    let mut agent = Agent::builder(llm.clone())
        .tools(tools)
        .system(&"rules and more rules. ".repeat(12_000))
        .managed_context(ManagedContext::ephemeral(100_000, llm).unwrap())
        .max_steps(12)
        .build();
    assert_eq!(agent.run("Read the file.").trim(), file.trim());
}
