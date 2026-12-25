//! agentkit (Rust) — ein ganz einfaches Agent-Framework, portiert aus dem
//! Python-`agentkit` ("AI Agents under the Hood").
//!
//! Ein Agent ist ein LLM in einer Schleife mit Tools. Dieses Crate bündelt die
//! Bausteine strukturgleich zum Python-Original — ohne unnötige Abstraktion:
//!
//! ```no_run
//! use std::sync::Arc;
//! use agentkit::{Agent, ToolRegistry};
//! use agentkit::testing::FakeLlm;
//! use agentkit::llm::Chunk;
//! use serde_json::json;
//!
//! let mut tools = ToolRegistry::new();
//! tools.add(
//!     "add",
//!     "Addiert zwei Zahlen.",
//!     json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]}),
//!     |args| {
//!         let a = args["a"].as_i64().unwrap_or(0);
//!         let b = args["b"].as_i64().unwrap_or(0);
//!         Ok((a + b).to_string())
//!     },
//! );
//!
//! // Ohne Netz: ein FakeLlm spielt zwei Turns ab.
//! let llm = Arc::new(FakeLlm::new(vec![
//!     vec![Chunk::tool(0, "c1", "add", "{\"a\":17,\"b\":25}")],
//!     vec![Chunk::text("Das Ergebnis ist 42.")],
//! ]));
//! let mut agent = Agent::new(llm, tools);
//! println!("{}", agent.run("Was ist 17 + 25?"));
//! ```

pub mod acp;
pub mod agent;
pub mod app;
mod background;
mod child_process;
pub mod cli;
pub mod coding;
pub mod config;
// Context-Management über ctxman — nur mit Feature `ctxman` (zieht ../ctxman_rs).
#[cfg(feature = "ctxman")]
pub mod context;
pub mod demo;
pub mod documents;
pub mod events;
pub mod file_lock;
pub mod hooks;
mod images;
pub use images::PromptImages;
mod jsonrpc;
pub mod llm;
pub mod lsp;
pub mod mcp;
#[cfg(feature = "mcp-http")]
mod mcp_http;
pub mod mcp_server;
pub mod memory;
pub mod planning;
pub mod prompt_commands;
pub mod roles;
pub mod sandbox;
pub mod schema;
pub mod sessions;
pub mod skills;
pub mod slash;
pub mod strategy;
pub mod testing;
pub mod tools;
pub mod trace;
pub mod workspaces;

// Interaktives Terminal-UI — nur mit Feature `tui` (zieht `ratatui`).
#[cfg(feature = "tui")]
pub mod tui;

// Kern
pub use agent::{
    new_cancel, to_assistant_dict, Agent, AgentBuilder, Cancel, FactListener, RewindOutcome,
    RunHandle, SessionEndFn, Strategy, TurnContext, DELEGATE_NUDGE, PLAN_PREAMBLE, REACT_PREAMBLE,
};
pub use hooks::{Hooks, WorkspaceHooks, HOOKS_ENV};
pub use strategy::{
    is_plan, plan_reply, planned_task, revise_plan_task, run_strategy_from_str, run_with_strategy,
    PlanExecuteParams, PlanReply, PlanningParams, RunStrategy, NO_PLAN, PLAN_REPLY_HINT,
};
pub use tools::{is_likely_destructive, ContextReset, ToolEffect, ToolFn, ToolRegistry};

// CLI-Adapter: Unix-Pipe-Bausteine (Exit-Codes, Format, Stream-/JSON-Helfer).
pub use cli::{
    attach_files, build_task, cache_key, cache_load, cache_store, check_schema, check_verdict,
    classify_outcome, expand_template, extract_json, read_stdin_context, schema_system, ExitCode,
    OutputFormat, CHECK_SYSTEM, JSON_SYSTEM,
};

// LLM
pub use llm::{Chunk, Delta, Llm, Message, MeteredReply, SwitchLlm, ToolCallDelta, Usage};

// Memory
pub use memory::{count_tokens_text, one_line, truncate, LongTermMemory, ShortTermMemory};
pub use sessions::{
    checkpoint_dir_for, checkpoints_root, context_dir_for, free_fork_path, latest_session,
    list_sessions, new_session_path, relatives_alter, session_path, sweep_checkpoint_dirs,
    sweep_context_dirs, SessionInfo,
};

// Planning
pub use planning::{Plan, PlanningOutput, PlanningStep, Step};

// Coding-Tools
#[cfg(feature = "pdf")]
pub use coding::extract_pdf_text;
pub use coding::{
    coding_system, git_command, purge_checkpoints, purge_workspace_checkpoints,
    without_nested_instructions, ApprovalRequest, ApproveFn, CodingTools, Guardrails,
    CODING_TOKEN_BUDGET, HELPER_TOKEN_BUDGET, READ_ONLY_TOOLS,
};

// Skills
pub use skills::{body_after_frontmatter, parse_frontmatter, SkillInfo, Skills, SKILL_SYSTEM};

// Custom slash commands of REPL and TUI
pub use prompt_commands::{
    drop_shadowed, find_prompt_command, plan_reply_to, printable_line, printable_text,
    visible_text, PromptCommand,
};

// Sub-Agent-Rollen + task-Tool (Claude-Code-Stil)
pub use roles::{
    add_task_tool, builtin_roles, load_roles_from_dir, merge_roles, parse_tools_field,
    strategy_from_str, AgentRole, TaskToolConfig, GENERAL_SUBAGENT_SYSTEM, SUBAGENT_MAX_STEPS,
    SUBAGENT_SYSTEM,
};

// Gemeinsame Frontend-Bausteine (CLI + TUI)
pub use app::{
    add_dir_turn_context, build_coding_agent, context_report, fmt_count, fmt_pct, fmt_tokens,
    fmt_usage, init_project_instructions, klaere_projekt_allow, load_dotenv,
    load_project_instructions, load_project_instructions_in, plan_with_bus_updates, render_steps,
    trust_project_allow_in, CodingAgentConfig, ContextReport, ContextSegment, ExtraToolCtx,
    ExtraTools, InitOutcome, ProjectInstructions, SessionMode, NESTED_INSTRUCTIONS_ENV,
    PROJECT_INSTRUCTIONS,
};

// Benutzer-Konfiguration (~/.agentkit/config.json)
pub use config::{
    add_allow_entry, allow_aus_liste, allow_liste, config_dir, config_env_pairs, config_path,
    config_status, configured_models, init_user_config, load_user_config, models_from,
    ohne_rueckfrage, shell_programm, shell_programme, ModelEntry, CONFIG_TEMPLATE,
};

// Events
pub use events::{
    connect_retry_line, model_fallback_line, AgentEvent, EventBus, EventData, ModelCallCount,
    BACKGROUND_RESULT, CANCELLED, CONNECT_RETRY, CONTEXT_SNAPSHOT, CTX_EVENTS, DONE, ERROR, FINAL,
    MODEL_CALL, MODEL_CALL_SKIPPED, MODEL_FALLBACK, PLAN, PLANNING, RUN_MANIFEST, RUN_OUTCOME,
    STEP, STRUCTURED, TEXT_DELTA, THINKING_DELTA, TOKEN_USAGE, TOOL_CALL, TOOL_RESULT,
    USER_MESSAGE,
};

// Trace — der Ereignisstrom eines Laufs als NDJSON (`--trace DIR`)
pub use trace::TraceWriter;

// MCP
pub use mcp::{
    discover_mcp_config, load_mcp_config, mcp_prefix, mcp_tools_to_schemas, tool_count_label,
    user_mcp_config, MCPClient, McpHub, McpRetry, McpServer, McpServerSpec, ToolResultListener,
};

#[cfg(feature = "openai")]
pub use llm::{
    anthropic_from_env, azure_from_env, openai_from_env, openai_responses_from_env, AnthropicLlm,
    OpenAiLlm, WireApi, ANTHROPIC_DEFAULT_MODEL,
};

// Context-Management (Feature `ctxman`)
#[cfg(feature = "ctxman")]
pub use app::{
    attach_ephemeral_context, attach_ephemeral_context_with, attach_managed_context,
    compaction_llm_for_provider, compaction_llm_from_env, AttachedContextInfo,
};
#[cfg(feature = "ctxman")]
pub use context::{ManagedContext, ManagedContextConfig, RenderError, SegmentStat};
