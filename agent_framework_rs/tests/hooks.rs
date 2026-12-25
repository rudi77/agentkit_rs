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

#[test]
fn nul_in_prompt_cannot_skip_a_blocking_hook() {
    let ws = tmp("nul");
    let llm = Arc::new(FakeLlm::new(vec![]));
    let mut agent = agent_with(
        llm.clone(),
        json!({
            "user_prompt": [{"command": "echo denied; exit 2"}]
        }),
        &ws,
    );
    let answer = run_with_strategy(
        &mut agent,
        "hello\0world",
        &EventBus::new(),
        -1,
        None,
        &RunStrategy::default(),
    );
    assert_eq!(answer, "(abgebrochen)");
    assert_eq!(llm.calls(), 0);
}

fn slow_check() -> &'static str {
    if cfg!(windows) {
        "Set-Content checking started; Start-Sleep -Seconds 30"
    } else {
        "echo started > checking; sleep 30"
    }
}

fn cancel_during_check(ws: &Path, cancel: agentkit::Cancel) -> std::thread::JoinHandle<()> {
    let marker = ws.join("checking");
    std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while !marker.exists() && start.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(marker.exists(), "the policy check never started");
    })
}

#[test]
fn cancelling_a_prompt_check_keeps_the_input_out_of_history() {
    let ws = tmp("cancel_prompt");
    let llm = Arc::new(FakeLlm::new(vec![]));
    let mut agent = agent_with(
        llm.clone(),
        json!({
            "user_prompt": [{"command": slow_check()}]
        }),
        &ws,
    );
    let cancel = agentkit::new_cancel();
    let worker = cancel_during_check(&ws, cancel.clone());
    let answer = run_with_strategy(
        &mut agent,
        "unchecked",
        &EventBus::new(),
        -1,
        Some(&cancel),
        &RunStrategy::default(),
    );
    worker.join().unwrap();
    assert_eq!(answer, "(abgebrochen)");
    assert_eq!(llm.calls(), 0);
    assert!(agent.memory.messages.iter().all(|m| m["role"] != "user"));
}

#[test]
fn cancelling_a_pre_hook_prevents_the_write() {
    let ws = tmp("cancel_tool");
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::tool(
        0,
        "id",
        "graph_remember",
        "{}",
    )]]));
    let run = agentkit::RunHandle::new();
    let policy = hooks(json!({"pre_tool": [{"command": slow_check()}]}));
    let written = ws.join("written");
    let mut reg = ToolRegistry::new();
    reg.add("graph_remember", "", json!({"type": "object"}), move |_| {
        std::fs::write(&written, "tool ran").unwrap();
        Ok("saved".into())
    });
    let coding = CodingTools::new(ws.to_str().unwrap(), false)
        .with_run_handle(run.clone())
        .with_hooks(policy);
    coding.apply_hooks(&mut reg, &[]);
    let mut agent = Agent::builder(llm).tools(reg).run_handle(run).build();
    let cancel = agentkit::new_cancel();
    let worker = cancel_during_check(&ws, cancel.clone());
    agent.run_on_bus("remember", &EventBus::new(), -1, Some(&cancel), "");
    worker.join().unwrap();
    assert!(!ws.join("written").exists());
}

#[test]
fn stop_skips_failed_turns() {
    let ws = tmp("failed");
    let mut agent = agent_with(
        Arc::new(FakeLlm::new(vec![])),
        json!({
            "stop": [{"command": "echo ran > notified"}]
        }),
        &ws,
    );
    agent.max_steps = 0;
    let answer = run_with_strategy(
        &mut agent,
        "question",
        &EventBus::new(),
        -1,
        None,
        &RunStrategy::default(),
    );
    assert_eq!(answer, "(max_steps erreicht)");
    assert!(!ws.join("notified").exists());
}

/// A typo must not switch a policy off or widen it without a word (issue #609).
#[test]
fn a_misspelled_hook_file_is_an_error() {
    let hook = |extra: &str| format!(r#"{{"pre_tool":[{{"command":"exit 2"{extra}}}]}}"#);
    for (file, reason) in [
        (
            r#"{"pre_tools":[{"command":"exit 2"}]}"#.to_string(),
            "unknown event 'pre_tools'",
        ),
        ("[]".to_string(), "must be a JSON object"),
        (
            hook(r#","matcher":["run_shell"]"#),
            "'matcher' must be a string",
        ),
        (
            hook(r#","matchre":"run_shell""#),
            "'pre_tool': unknown field 'matchre'",
        ),
        (hook(r#","timeout":"5""#), "'timeout' must be whole seconds"),
        (hook(r#","timeout":0.5"#), "'timeout' must be whole seconds"),
    ] {
        let err = Hooks::from_json(&file).err().unwrap();
        assert!(err.contains(reason), "{file}: {err}");
    }
    for file in [
        hook(""),
        hook(r#","matcher":null,"timeout":null"#),
        hook(r#","_comment":"y""#),
        r#"{"$schema":"x","_comment":"y","stop":[{"command":"exit 0"}]}"#.to_string(),
    ] {
        assert_eq!(Hooks::from_json(&file).unwrap().len(), 1, "{file}");
    }
}
