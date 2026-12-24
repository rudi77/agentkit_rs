//! An answer that was cut off right after the name of a tool: the call has no
//! arguments, and the tool must not run without them (issue #584).

use std::sync::{Arc, Mutex};

use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, ToolRegistry};
use serde_json::json;

#[test]
fn a_call_cut_before_its_arguments_does_not_run() {
    let ran = Arc::new(Mutex::new(Vec::new()));
    let mut tools = ToolRegistry::new();
    for name in ["whole", "cut"] {
        let ran = ran.clone();
        tools.add(name, "A tool.", json!({"type": "object"}), move |_| {
            ran.lock().unwrap().push(name);
            Ok("done".into())
        });
    }
    let llm = FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "c1", "whole", "{}"),
            Chunk::tool_delta(1, Some("c2"), Some("cut"), None),
            Chunk::truncated(),
        ],
        vec![Chunk::text("ok")],
    ]);
    let mut agent = Agent::builder(Arc::new(llm)).tools(tools).build();
    assert_eq!(agent.run("go"), "ok");
    assert_eq!(*ran.lock().unwrap(), ["whole"]);
    let mut messages = agent.memory.messages.iter();
    let result = messages.rfind(|m| m["role"] == "tool").unwrap();
    assert_eq!(result["content"], agentkit::agent::ABGESCHNITTENER_AUFRUF);
}
