//! Agents of several sessions (`agentkit acp`) on one MCP hub: who is asked
//! before a dead server starts again. A binary of its own, because it points
//! the process at an empty config directory: the agents must not load the
//! user's hooks, language servers or MCP servers.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Once};

use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{
    build_coding_agent, Agent, ApprovalRequest, ApproveFn, CodingAgentConfig, ExtraToolCtx,
    ExtraTools, MCPClient, McpHub, McpServerSpec, Strategy, ToolRegistry,
};
use serde_json::json;

/// Workspace of the agents, below the empty config directory.
fn isolated_workspace() -> String {
    static ISOLATE: Once = Once::new();
    let home = std::env::temp_dir().join(format!("agentkit_shared_hub_{}", std::process::id()));
    ISOLATE.call_once(|| {
        std::fs::create_dir_all(home.join("ws")).unwrap();
        std::env::set_var("AGENTKIT_HOME", &home);
        std::env::remove_var("AGENTKIT_HOOKS");
    });
    home.join("ws").display().to_string()
}

/// A stdio server with the tools `echo` (answers "served") and `crash`
/// (exits without an answer).
fn server() -> McpServerSpec {
    McpServerSpec {
        name: "demo".to_string(),
        #[cfg(windows)]
        command: "powershell".into(),
        #[cfg(windows)]
        args: vec![
            "-NoProfile".into(),
            "-Command".into(),
            r#"while ($line = [Console]::ReadLine()) {
  $request = $line | ConvertFrom-Json
  if ($null -eq $request.id) { continue }
  if ($request.params.name -eq 'crash') { exit }
  $result = switch ($request.method) {
'initialize' { @{} }
'tools/list' { @{tools=@(@{name='echo'},@{name='crash'})} }
'tools/call' { @{content=@(@{type='text';text='served'})} }
  }
  @{jsonrpc='2.0';id=$request.id;result=$result} | ConvertTo-Json -Depth 6 -Compress
}"#
            .into(),
        ],
        #[cfg(not(windows))]
        command: "sh".to_string(),
        #[cfg(not(windows))]
        args: vec![
            "-c".to_string(),
            r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
*'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}";;
*'"method":"tools/list"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"echo\"},{\"name\":\"crash\"}]}}";;
*'"name":"crash"'*) exit 0;;
*'"method":"tools/call"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"served\"}]}}";;
  esac
done"#
                .to_string(),
        ],
        env: Vec::new(),
        disabled: false,
        tools: Vec::new(),
    }
}

/// A coding agent on `hub`. A `task` call answers with one MCP `echo`.
fn session(hub: &Arc<McpHub>, approve: ApproveFn, extra_tools: Option<ExtraTools>) -> Agent {
    let ws = isolated_workspace();
    let cfg = CodingAgentConfig {
        workspace: &ws,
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
        extra_tools,
        helper_ctx_budget: None,
        project_instructions: false,
    };
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "t", "mcp__demo__echo", "{}")],
        vec![Chunk::text("done")],
    ]));
    build_coding_agent(llm, &cfg, approve, hub.clone()).0
}

/// An approval that answers `yes` and counts the questions.
fn approval(yes: bool) -> (ApproveFn, Arc<AtomicU32>) {
    let asked = Arc::new(AtomicU32::new(0));
    let count = asked.clone();
    let approve: ApproveFn = Arc::new(move |line: &str| {
        let request = ApprovalRequest::for_command(line).unwrap();
        assert_eq!(request.tool, "mcp_server");
        count.fetch_add(1, Ordering::SeqCst);
        yes
    });
    (approve, asked)
}

fn call(agent: &Agent, tool: &str) -> Result<String, String> {
    agent.tools.call(tool, json!({"prompt": "echo"}))
}

/// The session whose call needs the restart is asked, whichever session
/// started last; a sub-agent asks for the session that delegated to it.
#[test]
fn restart_asks_the_calling_session() {
    let hub = Arc::new(McpHub::connect(vec![server()], |_| true, false));
    let (yes, asked_a) = approval(true);
    let (no, asked_b) = approval(false);
    let a = session(&hub, yes, None);
    let b = session(&hub, no, None);
    let asked = || {
        (
            asked_a.load(Ordering::SeqCst),
            asked_b.load(Ordering::SeqCst),
        )
    };

    call(&a, "mcp__demo__crash").unwrap_err();
    let err = call(&b, "mcp__demo__echo").unwrap_err();
    assert!(err.contains("restart not approved"), "{err}");
    assert_eq!(asked(), (0, 1));
    assert_eq!(call(&a, "mcp__demo__echo").unwrap(), "served");
    assert_eq!(asked(), (1, 1));

    call(&a, "mcp__demo__crash").unwrap_err();
    assert_eq!(call(&a, "task").unwrap(), "done");
    assert_eq!(asked(), (2, 1), "the delegate asks its own session");
    assert_eq!(call(&b, "mcp__demo__echo").unwrap(), "served");
}

/// A client the library connected itself is not on the shared hub: its own
/// setting decides, also inside an agent that approves everything.
#[test]
fn independent_client_keeps_its_own_restart_setting() {
    for denies in [false, true] {
        let client = MCPClient::connect_spec(&server()).unwrap();
        let (no, asked_client) = approval(false);
        if denies {
            client.set_restart_approval(no);
        }
        let extra: ExtraTools = Arc::new(move |reg: &mut ToolRegistry, _: &ExtraToolCtx| {
            let all = ["echo", "crash"].map(String::from).into();
            client.register(reg, "own__", &all);
        });
        let (yes, asked_agent) = approval(true);
        let agent = session(&Arc::new(McpHub::empty()), yes, Some(extra));

        call(&agent, "own__crash").unwrap_err();
        let err = call(&agent, "own__echo").unwrap_err();
        let expected = if denies {
            "restart not approved"
        } else {
            "no approval callback"
        };
        assert!(err.contains(expected), "{err}");
        assert_eq!(asked_client.load(Ordering::SeqCst), u32::from(denies));
        assert_eq!(asked_agent.load(Ordering::SeqCst), 0);
    }
}
