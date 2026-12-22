//! #331, end to end: an MCP server that is missing at start connects on
//! `McpHub::retry`, and its tools reach the agent only through the rewire the
//! frontend does between turns. The server is this agentkit binary itself
//! (`mcp-serve`), copied into place after the failed start, so the test runs
//! on every platform. Offline: nothing calls a model.

use std::path::PathBuf;
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{Agent, McpHub, McpServerSpec};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_mcp_retry_{tag}_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    dir
}

fn mcp_tools(agent: &Agent) -> Vec<String> {
    agent
        .tools
        .names()
        .into_iter()
        .filter(|n| n.starts_with("mcp__"))
        .collect()
}

#[test]
fn server_missing_at_start_connects_on_retry_and_joins_after_the_rewire() {
    let dir = temp_dir("late");
    let exe = dir.join(format!("late-server{}", std::env::consts::EXE_SUFFIX));
    let spec = McpServerSpec {
        name: "late".to_string(),
        command: exe.display().to_string(),
        args: vec![
            "mcp-serve".to_string(),
            "--no-mcp".to_string(),
            "-w".to_string(),
            dir.display().to_string(),
        ],
        env: vec![(
            "AGENTKIT_HOME".to_string(),
            dir.join("home").display().to_string(),
        )],
        disabled: false,
        tools: Vec::new(),
    };
    let hub = Arc::new(McpHub::connect(vec![spec], |_| true, true));
    assert!(!hub.servers[0].is_connected());
    assert!(hub.servers[0].last_error().is_some());

    let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![]))).build();
    let base = hub.apply(&mut agent);
    assert!(mcp_tools(&agent).is_empty());

    std::fs::copy(env!("CARGO_BIN_EXE_agentkit"), &exe).unwrap();
    let results = hub.retry(None).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].outcome, Ok(true), "{}", results[0].message());
    assert!(hub.servers[0].is_connected() && hub.servers[0].is_enabled());
    assert_eq!(hub.servers[0].tool_names(), ["agentkit"]);

    // Fixed until the frontend rewires between turns.
    assert!(mcp_tools(&agent).is_empty());
    hub.rewire(&mut agent, &base);
    assert_eq!(mcp_tools(&agent), ["mcp__late__agentkit"]);

    // Ends the server process, so its copied binary can be removed.
    drop(agent);
    drop(base);
    drop(hub);
    std::fs::remove_dir_all(&dir).ok();
}
