//! #331, end to end: an MCP server that is missing at start connects on
//! `McpHub::retry`, and its tools reach the agent only through the rewire the
//! frontend does between turns. The server is this agentkit binary itself
//! (`mcp-serve`), copied into place after the failed start, so the test runs
//! on every platform. Offline: nothing calls a model.
//!
//! Also here: a server whose own configuration lists it does not start itself
//! again.

use std::io::Write;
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

/// The most starts [`self_listing_server`] allows, so a broken guard ends in a
/// failed test and not in processes without limit.
const MAX_STARTS: u64 = 3;

/// Names the directory of the test to [`self_listing_server`].
const DIR_VAR: &str = "AGENTKIT_TEST_SELF_LISTING_DIR";

/// Not a test: the MCP server of the test below, which starts this test binary
/// with exactly this function. Counts its start in a file, then hands stdin and
/// stdout to `agentkit mcp-serve`, whose project configuration lists this
/// command again.
#[test]
#[ignore = "helper process of a_server_that_lists_itself_is_not_started_again"]
fn self_listing_server() {
    let Some(dir) = std::env::var_os(DIR_VAR).map(PathBuf::from) else {
        return;
    };
    let mut starts = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("starts"))
        .unwrap();
    starts.write_all(b"x").unwrap();
    if starts.metadata().unwrap().len() > MAX_STARTS {
        return;
    }
    std::process::Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .args(["mcp-serve", "-w"])
        .arg(&dir)
        .status()
        .unwrap();
}

#[test]
fn a_server_that_lists_itself_is_not_started_again() {
    let dir = temp_dir("self");
    let config = dir.join(".mcp.json");
    let server = serde_json::json!({"mcpServers": {"self": {
        "command": std::env::current_exe().unwrap(),
        "args": ["self_listing_server", "--exact", "--ignored", "--nocapture"],
        "env": {DIR_VAR: dir, "AGENTKIT_HOME": dir.join("home")},
    }}});
    std::fs::write(&config, server.to_string()).unwrap();
    let specs = agentkit::load_mcp_config(config.to_str().unwrap()).unwrap();

    let hub = McpHub::connect(specs, |_| true, true);
    assert_eq!(hub.servers[0].last_error(), None);
    assert_eq!(hub.servers[0].tool_names(), ["agentkit"]);
    let starts = std::fs::metadata(dir.join("starts")).unwrap().len();
    assert_eq!(
        starts, 1,
        "the nested agentkit started its own server again"
    );

    // Ends the process tree before its directory goes.
    drop(hub);
    std::fs::remove_dir_all(&dir).ok();
}
