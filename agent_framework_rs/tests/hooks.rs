//! Hooks outside the coding tools: the turns of an agent (`user_prompt`,
//! `stop` through `run_with_strategy`) and other tools wrapped with
//! `CodingTools::apply_hooks`. The commands run in bash, on Windows in
//! PowerShell; both understand `echo …; exit 2`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentkit::events::{CANCELLED, DONE};
use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{
    run_with_strategy, Agent, CodingTools, EventBus, EventData, Hooks, RunStrategy, ToolRegistry,
    WorkspaceHooks,
};
use serde_json::{json, Value};

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_hooks_it_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn hooks(file: Value) -> Hooks {
    Hooks::from_json(&file.to_string()).unwrap()
}

fn agent_with(llm: Arc<FakeLlm>, file: Value, ws: &Path) -> Agent {
    let mut agent = Agent::builder(llm).retry_backoff_ms(0).build();
    agent.hooks = Some(WorkspaceHooks::new(Arc::new(hooks(file)), ws));
    agent
}

/// A blocked prompt ends the turn before the model: CANCELLED with the
/// reason, the root DONE, the cancel sentinel, and no trace in the history.
#[test]
fn blocked_prompt_never_reaches_the_model() {
    let ws = tmp("block");
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("never")]]));
    let mut agent = agent_with(
        llm.clone(),
        json!({"user_prompt": [{"command": "echo 'no deploys today'; exit 2"}]}),
        &ws,
    );
    let bus = EventBus::new();
    let rx = bus.subscribe();
    let answer = run_with_strategy(
        &mut agent,
        "deploy",
        &bus,
        -1,
        None,
        &RunStrategy::default(),
    );
    assert_eq!(answer, "(abgebrochen)");
    assert_eq!(llm.calls(), 0);
    assert!(agent.memory.messages.iter().all(|m| m["role"] != "user"));
    let events: Vec<_> = rx.try_iter().collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].etype, CANCELLED);
    match &events[0].data {
        EventData::Cancelled { where_ } => {
            assert!(where_.contains("blocked by user_prompt hook"), "{where_}");
            assert!(where_.ends_with("no deploys today"), "{where_}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(events[1].etype, DONE);
    assert!(events[1].source.is_empty());
}

/// A prompt the hook lets through runs as before; `stop` sees the answer.
#[test]
fn stop_hook_gets_the_answer_of_the_turn() {
    let ws = tmp("stop");
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("the answer")]]));
    let record = if cfg!(windows) {
        "Set-Content -Path answer.txt -Value $env:AGENTKIT_ANSWER"
    } else {
        "echo \"$AGENTKIT_ANSWER\" > answer.txt"
    };
    let mut agent = agent_with(
        llm.clone(),
        json!({"user_prompt": [{"command": "exit 0"}], "stop": [{"command": record}]}),
        &ws,
    );
    let answer = run_with_strategy(
        &mut agent,
        "question",
        &EventBus::new(),
        -1,
        None,
        &RunStrategy::default(),
    );
    assert_eq!(answer, "the answer");
    assert_eq!(llm.calls(), 1);
    let written = std::fs::read_to_string(ws.join("answer.txt")).unwrap();
    assert_eq!(written.trim(), "the answer");
}

/// `apply_hooks` wraps only the tools registered after `before`.
#[test]
fn apply_hooks_wraps_only_the_new_tools() {
    let ws = tmp("apply");
    let coding = CodingTools::new(ws.to_str().unwrap(), false).with_hooks(hooks(
        json!({"pre_tool": [{"command": "echo 'not now'; exit 2"}]}),
    ));
    let mut reg = ToolRegistry::new();
    let echo = |name: &'static str| move |_: Value| Ok(format!("{name} ran"));
    reg.add("old", "", json!({"type": "object"}), echo("old"));
    let before = reg.names();
    reg.add(
        "graph_search",
        "",
        json!({"type": "object"}),
        echo("graph_search"),
    );
    coding.apply_hooks(&mut reg, &before);
    assert_eq!(reg.call("old", json!({})).unwrap(), "old ran");
    let out = reg.call("graph_search", json!({})).unwrap();
    assert!(out.starts_with("ABGELEHNT durch Hook"), "{out}");
    assert!(out.ends_with("not now"), "{out}");
}
