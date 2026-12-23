//! Sessions with separate graphs on one MCP hub (`agentkit acp`): the result
//! of an MCP tool counts as evidence once, and only for the session whose
//! agent called it. The server is this agentkit binary itself (`mcp-serve
//! --demo --expose-tools`), so the test runs on every platform. Offline: the
//! models are scripted. The test points its own process at an empty config
//! directory, so the agents load neither the user's hooks nor MCP servers.
#![cfg(feature = "graph")]

use std::sync::Arc;

use agentkit::llm::{chunk_stream, Chunk, ChunkStream, Llm, Message};
use agentkit::{
    build_coding_agent, Agent, ApproveFn, CodingAgentConfig, McpHub, McpServerSpec, Strategy,
};
use agentkit_app::{FrontendTools, GraphSetup};
use agentkit_graph::{GraphAccess, GraphEvidence, GraphStore};
use serde_json::{json, Value};

/// The demo tool `reverse`: gives `text` back reversed.
const REVERSE: &str = "mcp__demo__reverse";

/// The model of the helpers, told apart by their system prompt. The sub-agent
/// makes one MCP call. Of the two swarm members `a` makes one MCP call and
/// proposes, `b` agrees.
struct Helpers;

impl Llm for Helpers {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        Err("not scripted".into())
    }

    fn stream(&self, messages: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
        let system = messages[0]["content"].as_str().unwrap_or("");
        let turn = messages.iter().filter(|m| m["role"] == "assistant").count();
        let member = ["a", "b"]
            .into_iter()
            .find(|id| system.contains(&format!("Deine Agent-ID ist '{id}'")));
        let call = |name: &str, args: Value| Chunk::tool(0, "t", name, &args.to_string());
        let chunk = match (member, turn) {
            (None, 0) => call(REVERSE, json!({"text": "etageled eht morf"})),
            (Some("a"), 0) => call(REVERSE, json!({"text": "rebmem mraws eht morf"})),
            (Some("a"), 1) => call("swarm_propose", json!({"proposal": "agreed"})),
            // msg-1 is the task, msg-2 the proposal.
            (Some("b"), 0) => call(
                "swarm_vote",
                json!({"proposal_id": "msg-2", "approve": true, "comment": "ok"}),
            ),
            _ => Chunk::text("done"),
        };
        Ok(chunk_stream(vec![chunk]))
    }
}

/// An agent with its own graph and the `task` and `swarm` tools.
fn session(hub: &Arc<McpHub>, workspace: &str, run: &str) -> (Agent, GraphEvidence) {
    let evidence = GraphEvidence::default();
    let tools = FrontendTools {
        swarm: true,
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
    let approve: ApproveFn = Arc::new(|_: &str| false);
    let agent = build_coding_agent(Arc::new(Helpers), &cfg, approve, hub.clone()).0;
    (agent, evidence)
}

/// The evidence entry that proves `excerpt`, as the agent's graph names it:
/// `<tool>#<n>`, where `n` counts all entries of the session.
fn entry_of(agent: &Agent, excerpt: &str) -> String {
    let claim =
        json!({"subject": excerpt, "predicate": "is", "object": "seen", "excerpt": excerpt});
    let out = agent.tools.call("graph_remember", claim).unwrap();
    let start = out.find("C-").expect("a claim id");
    let id: String = out[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let sources = agent
        .tools
        .call("graph_evidence", json!({"claim_id": id}))
        .unwrap();
    let start = sources.find(REVERSE).expect("an MCP source");
    sources[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || "_#".contains(*c))
        .collect()
}

#[test]
fn mcp_results_are_evidence_once_and_only_for_the_calling_session() {
    let dir = std::env::temp_dir().join(format!("agentkit_mcp_evidence_{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    // The only test of this binary, so nothing reads the variables meanwhile.
    std::env::set_var("AGENTKIT_HOME", dir.join("home"));
    std::env::remove_var("AGENTKIT_HOOKS");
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
            env: Vec::new(),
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
    assert_eq!(entry_of(&a, "the direct call"), format!("{REVERSE}#1"));
    assert!(!evidence_b.confirms("the direct call"));

    // The helpers' MCP tools are registered now, after session B started.
    a.tools.call("task", json!({"prompt": "go"})).unwrap();
    assert_eq!(entry_of(&a, "from the delegate"), format!("{REVERSE}#2"));
    assert!(!evidence_b.confirms("from the delegate"));

    let swarm = json!({
        "auftrag": "go",
        "topologie": "kette",
        "abschluss": "abstimmung",
        "agenten": [{"id": "a", "system": "Call."}, {"id": "b", "system": "Vote."}],
    });
    a.tools.call("swarm", swarm).unwrap();
    assert_eq!(
        entry_of(&a, "from the swarm member"),
        format!("{REVERSE}#3")
    );
    assert!(!evidence_b.confirms("from the swarm member"));

    b.tools.call(REVERSE, direct).unwrap();
    assert_eq!(entry_of(&b, "the direct call"), format!("{REVERSE}#1"));
    assert!(evidence_a.confirms("the direct call"));

    // Ends the server process, so the directory can be removed.
    drop((a, b, hub));
    std::fs::remove_dir_all(&dir).ok();
}
