//! Servers that send no tool call ID or repeat one: every result stays with its
//! own call (issue #574).

use std::collections::HashSet;
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, ToolRegistry};
use serde_json::{json, Value};

fn echo() -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.add("echo", "Echo.", json!({"type": "object"}), |args| {
        Ok(format!("result {}", args["n"]))
    });
    tools
}

/// Two steps with two calls each, all with `ids`, then a second run with one.
fn turns(ids: [Option<&str>; 2]) -> Vec<Vec<Chunk>> {
    let call = |index: usize, id: Option<&str>, n: usize| {
        Chunk::tool_delta(index, id, Some("echo"), Some(&format!(r#"{{"n": {n}}}"#)))
    };
    vec![
        vec![call(0, ids[0], 1), call(1, ids[1], 2)],
        vec![call(0, ids[0], 3), call(1, ids[1], 4)],
        vec![Chunk::text("done")],
        vec![call(0, ids[0], 5)],
        vec![Chunk::text("done")],
    ]
}

fn assert_paired(messages: &[Value]) {
    let mut seen = HashSet::new();
    let mut n = 0;
    for (at, message) in messages.iter().enumerate() {
        let Some(calls) = message["tool_calls"].as_array() else {
            continue;
        };
        for (i, call) in calls.iter().enumerate() {
            n += 1;
            let id = call["id"].as_str().unwrap();
            assert!(
                !id.is_empty() && seen.insert(id.to_string()),
                "{messages:#?}"
            );
            let result = &messages[at + 1 + i];
            assert_eq!(result["tool_call_id"], id);
            assert_eq!(result["content"], format!("result {n}"));
        }
    }
    assert_eq!(n, 5, "{messages:#?}");
}

const IDS: [[Option<&str>; 2]; 4] = [
    [Some("c1"), Some("c2")],
    [Some("c1"), Some("c1")],
    [Some(""), Some("")],
    [None, Some("call_0")],
];

#[test]
fn every_result_stays_with_its_call() {
    for ids in IDS {
        let llm = Arc::new(FakeLlm::new(turns(ids)));
        let mut agent = Agent::builder(llm.clone()).tools(echo()).build();
        assert_eq!(agent.run("one"), "done");
        assert_eq!(agent.run("two"), "done");
        assert_paired(llm.seen_messages.lock().unwrap().last().unwrap());
    }
}

#[cfg(feature = "ctxman")]
#[test]
fn every_result_stays_with_its_call_under_ctxman() {
    for ids in IDS {
        let llm = Arc::new(FakeLlm::new(turns(ids)));
        let context = agentkit::ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm.clone())
            .tools(echo())
            .managed_context(context)
            .build();
        assert_eq!(agent.run("one"), "done");
        assert_eq!(agent.run("two"), "done");
        assert_paired(llm.seen_messages.lock().unwrap().last().unwrap());
    }
}

/// The managed context goes on without a session file (`--ctx DIR` alone).
#[cfg(feature = "ctxman")]
#[test]
fn a_resumed_context_knows_its_calls() {
    let dir = std::env::temp_dir().join(format!("agentkit-call-ids-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    let mut turns = turns(IDS[0]);
    let second = turns.split_off(3);
    let mut last = Vec::new();
    for turns in [turns, second] {
        let llm = Arc::new(FakeLlm::new(turns));
        let config = agentkit::ManagedContextConfig::new(dir.to_str().unwrap());
        let context = agentkit::ManagedContext::new(config, llm.clone()).unwrap();
        let mut agent = Agent::builder(llm.clone())
            .tools(echo())
            .managed_context(context)
            .build();
        assert_eq!(agent.run("go"), "done");
        last = llm.seen_messages.lock().unwrap().last().unwrap().clone();
    }
    assert_paired(&last);
    std::fs::remove_dir_all(&dir).ok();
}

/// A session saved by a version that kept the IDs of the server.
#[test]
fn a_saved_session_with_repeated_ids_is_repaired() {
    let file = std::env::temp_dir().join(format!("agentkit-call-ids-{}.json", std::process::id()));
    for id in [json!("c1"), json!(""), json!(null)] {
        let call = |n: usize| {
            let function = json!({"name": "echo", "arguments": format!(r#"{{"n": {n}}}"#)});
            json!({"id": id, "type": "function", "function": function})
        };
        let result = |n: usize| {
            let id = id.as_str().unwrap_or("");
            json!({"role": "tool", "tool_call_id": id, "content": format!("result {n}")})
        };
        let session = json!([
            {"role": "user", "content": "one"},
            {"role": "assistant", "content": "", "tool_calls": [call(1), call(2)]},
            result(1),
            result(2),
            {"role": "assistant", "content": "", "tool_calls": [call(3), call(4)]},
            result(3),
            result(4),
            {"role": "assistant", "content": "", "tool_calls": [call(5)]},
            result(5),
        ]);
        std::fs::write(&file, session.to_string()).unwrap();
        let loaded = agentkit::ShortTermMemory::load(file.to_str().unwrap()).unwrap();
        assert_paired(&loaded.messages);
    }
    std::fs::remove_file(&file).ok();
}
