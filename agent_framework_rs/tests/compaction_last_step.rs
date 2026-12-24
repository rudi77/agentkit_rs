//! The compaction without ctxman keeps what the model has not seen yet: the
//! results of the last step (issue #573).

use std::sync::Arc;

use agentkit::llm::{ChunkStream, Message};
use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, Llm, ToolRegistry};
use serde_json::{json, Value};

const CALLS: usize = 5;

fn text(message: &Value) -> &str {
    message["content"].as_str().unwrap_or("")
}

fn size(messages: &[Value]) -> usize {
    messages.iter().map(|m| text(m).len()).sum()
}

/// Refuses requests with more than `window` characters, like a real model.
struct Window {
    llm: FakeLlm,
    window: usize,
}

impl Llm for Window {
    fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String> {
        self.llm.complete(messages, tools)
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        if size(messages) > self.window {
            return Err("HTTP 400: context_length_exceeded".into());
        }
        self.llm.stream(messages, tools)
    }
}

/// An agent whose model makes [`CALLS`] parallel calls, each with a big result,
/// and then answers.
fn agent(window: usize, max_steps: usize) -> (Agent, Arc<Window>) {
    let mut calls = Vec::new();
    for i in 0..CALLS {
        let args = format!(r#"{{"part": {i}}}"#);
        calls.push(Chunk::tool(i, &format!("c{i}"), "big", &args));
    }
    let llm = FakeLlm::new(vec![calls, vec![Chunk::text("done")]]);
    let model = Arc::new(Window { llm, window });
    let mut tools = ToolRegistry::new();
    tools.add("big", "Big.", json!({"type": "object"}), |args| {
        Ok(format!("part {} {}", args["part"], "x".repeat(15_000)))
    });
    let agent = Agent::builder(model.clone())
        .tools(tools)
        .token_budget(8000)
        .retry_backoff_ms(0)
        .max_steps(max_steps)
        .build();
    (agent, model)
}

/// One run. Returns the answer and the requests that reached the model.
fn run(window: usize, earlier: usize) -> (String, Vec<Vec<Value>>) {
    let (mut agent, model) = agent(window, 10);
    for i in 0..earlier {
        agent.memory.add_user(&format!("earlier {i}"));
    }
    let answer = agent.run("the task");
    let seen = model.llm.seen_messages.lock().unwrap().clone();
    (answer, seen)
}

fn assert_all_results(request: &[Value]) {
    let step = &request[request.len() - CALLS - 1..];
    assert_eq!(step[0]["tool_calls"].as_array().unwrap().len(), CALLS);
    for (i, result) in step[1..].iter().enumerate() {
        assert_eq!(result["tool_call_id"], format!("c{i}"));
        assert!(text(result).starts_with(&format!("part {i} ")));
    }
}

#[test]
fn the_results_of_the_last_step_survive_the_compaction() {
    for earlier in [0, 10] {
        let (answer, seen) = run(usize::MAX, earlier);
        assert_eq!(answer, "done");
        let request = seen.last().unwrap();
        assert_all_results(request);
        assert!(size(&request[request.len() - CALLS..]) > CALLS * 15_000);
        assert!(request.iter().any(|m| text(m) == "the task"));
        // The older part was still compacted.
        assert!(!request.iter().any(|m| text(m) == "earlier 0"));
    }
}

/// The results alone do not fit into the window: shortened, but all there.
#[test]
fn results_too_big_for_the_model_are_shortened() {
    for earlier in [0, 10] {
        let (answer, seen) = run(20_000, earlier);
        assert_eq!(answer, "done");
        assert_all_results(seen.last().unwrap());
    }
}

/// `/compact` after a run that ended at its step limit.
#[test]
fn a_compaction_by_hand_keeps_the_unseen_results() {
    let (mut agent, _) = agent(usize::MAX, 1);
    agent.memory.add_user("earlier");
    agent.run("the task");
    agent.compact_now(None);
    assert_all_results(&agent.memory.messages);
}

/// Finished background agents report as user messages: unseen as well.
#[test]
fn messages_after_the_last_answer_stay() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("done")]]));
    let mut agent = Agent::builder(llm.clone()).token_budget(8000).build();
    agent.memory.add_user("old");
    let waiting = json!({"role": "assistant", "content": "waiting"});
    agent.memory.messages.push(waiting);
    for i in 0..CALLS {
        let report = format!("report {i} {}", "x".repeat(15_000));
        agent.memory.add_user(&report);
    }
    assert_eq!(agent.run("go on"), "done");
    let seen = llm.seen_messages.lock().unwrap();
    let texts: Vec<&str> = seen[0].iter().map(text).collect();
    assert!(!texts.contains(&"old"));
    for i in 0..CALLS {
        assert!(texts.iter().any(|t| t.starts_with(&format!("report {i} "))));
    }
}
