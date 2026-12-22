//! Two sessions with separate graphs on one MCP hub (`agentkit acp`): the
//! result of an MCP tool counts as evidence only for the session whose agent
//! called it. The server is this agentkit binary itself (`mcp-serve
//! --demo --expose-tools`), so the test runs on every platform. Offline: the
//! models are scripted.
#![cfg(feature = "graph")]

use std::sync::Arc;

use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{build_coding_agent, Agent, CodingAgentConfig, McpHub, McpServerSpec, Strategy};
use agentkit_app::{FrontendTools, GraphSetup};
use agentkit_graph::{GraphAccess, GraphEvidence, GraphStore};
use serde_json::json;

/// The demo tool `reverse`: gives `text` back reversed.
const REVERSE: &str = "mcp__demo__reverse";

/// An agent with its own graph. Its sub-agent makes one MCP call.
fn session(hub: &Arc<McpHub>, workspace: &str, run: &str) -> (Agent, GraphEvidence) {
    let evidence = GraphEvidence::default();
    let tools = FrontendTools {
        swarm: false,
        graph: Some(GraphSetup {
            store: Arc::new(GraphStore::in_memory()),
            access: GraphAccess::session("agentkit", "ws", run),
            user: None,
            evidence: evidence.clone(),
        }),
    };
    let cfg = CodingAgentConfig {
        workspace,
        strategy: Strategy::Plain,
        max_steps: 5,
        skills: None,
        agents: None,
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: true,
        system: None,
        tool_system: None,
        verify: false,
        shell_timeout: 10,
        dry_run: false,
        extra_tools: tools.build(),
        helper_ctx_budget: None,
        project_instructions: false,
    };
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "t",
            REVERSE,
            r#"{"text": "etageled eht morf"}"#,
        )],
        vec![Chunk::text("done")],
    ]));
    let agent = build_coding_agent(llm, &cfg, Arc::new(|_: &str| false), hub.clone()).0;
    (agent, evidence)
}

#[test]
fn mcp_results_are_evidence_only_for_the_calling_session() {
    let dir = std::env::temp_dir().join(format!("agentkit_mcp_evidence_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let workspace = dir.display().to_string();
    let hub = Arc::new(McpHub::connect(
        vec![McpServerSpec {
            name: "demo".to_string(),
            command: env!("CARGO_BIN_EXE_agentkit").to_string(),
            args: [
                "mcp-serve",
                "--demo",
                "--no-mcp",
                "--expose-tools",
                "-w",
                &workspace,
            ]
            .map(String::from)
            .to_vec(),
            env: vec![(
                "AGENTKIT_HOME".to_string(),
                dir.join("home").display().to_string(),
            )],
            disabled: false,
            tools: Vec::new(),
        }],
        |_| true,
        true,
    ));
    assert!(
        hub.servers[0].is_connected(),
        "{:?}",
        hub.servers[0].last_error()
    );

    let (a, evidence_a) = session(&hub, &workspace, "run-a");
    let (b, evidence_b) = session(&hub, &workspace, "run-b");

    let direct = json!({"text": "llac tcerid eht"});
    a.tools.call(REVERSE, direct.clone()).unwrap();
    assert!(evidence_a.confirms("the direct call"));
    assert!(!evidence_b.confirms("the direct call"));

    // The delegate's MCP tools are registered now, after session B started.
    a.tools.call("task", json!({"prompt": "go"})).unwrap();
    assert!(evidence_a.confirms("from the delegate"));
    assert!(!evidence_b.confirms("from the delegate"));

    b.tools.call(REVERSE, direct).unwrap();
    assert!(evidence_b.confirms("the direct call"));

    // Ends the server process, so the directory can be removed.
    drop((a, b, hub));
    std::fs::remove_dir_all(&dir).ok();
}
