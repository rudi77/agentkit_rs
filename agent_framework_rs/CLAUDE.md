# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`agentkit` (Rust) — a small agent framework built on one idea: **an agent is an LLM in a loop with tools.**

```text
while the model calls a tool:
    run tool -> append result -> ask model again
else:
    final answer
```

It is a **structural port of the Python `agentkit`** in `agent_framework/` of the [fsod repo](https://github.com/rudi77/fsod) (part of the "AI Agents under the Hood" material; the Python original is no longer in this repo). Keeping the two ports comparable is a *design constraint*, not an accident: module names, event type strings, tool names and behaviour are deliberately 1:1. Before restructuring anything, check the Python counterpart — `src/agent.rs` ↔ `agent.py`, `src/tools.rs` ↔ `tools.py`, and so on. Deviations that already exist are listed in `README.md` ("Bewusste Unterschiede zu Python") and each is justified; add to that list rather than diverging silently.

The crate ships the library (including `src/tui.rs`, the whole UI). The `agentkit` executable — interactive coding agent (CLI/REPL/TUI) and Unix filter — lives in the sibling crate `../agentkit_app`, which depends on this crate *and* on `agentkit-swarm` to wire in the `swarm` tool; a binary here would be a Cargo package cycle. `src/bin/` keeps only `bench`.

## Language convention

See the root `CLAUDE.md`, "Language convention": new and touched text is English, older German text is translated when it is changed, identifiers are English. System prompts and tool descriptions are translated only in a change that is about them.

## Build, test, run

```bash
cargo test --no-default-features         # tests — no HTTP/TLS deps needed, always run this
cargo test --no-default-features --features ctxman  # includes the ctxman integration tests
cargo test --no-default-features --features web     # web_fetch: resolver, HTML-to-text, blocked local server
cargo test --no-default-features skills  # single test / filter by substring
cargo build                              # default features = `openai` (pulls ureq + rustls)
cargo clippy --all-targets
cargo fmt

cargo run --example react_fake --no-default-features
cargo run --bin bench --release --no-default-features  # framework-overhead microbenchmarks
cargo run --bin bench --release --no-default-features --features ctxman -- snapshot  # cost of the per-step context record
cargo test --release --no-default-features --features tui --lib frame_time -- --ignored --nocapture  # TUI frame time at 1k/10k/50k transcript lines
# the `agentkit` binary lives in ../agentkit_app (see below):
cargo run --manifest-path ../agentkit_app/Cargo.toml --features tui -- --tui
# (the Rust-vs-Python comparison script benchmarks/compare.py lives in the fsod repo)
```

Tests live in one file, `tests/integration.rs`, and use `FakeLlm` from `src/testing.rs` — **no test touches the network.** Keep it that way: a new feature is tested by scripting `FakeLlm` with the chunk sequence the model would have produced.

### Feature flags

| Feature | Default | Effect |
|---|---|---|
| `openai` | **yes** | real Azure/OpenAI path via `ureq` (sync HTTP, SSE parsed line-by-line). Without it the whole core builds with zero HTTP/TLS deps. |
| `mcp-http` | via `openai` | MCP servers by URL (Streamable HTTP, `"url"` + `"headers"` in `.mcp.json`) in `src/mcp_http.rs`, over the same optional `ureq`. `openai` enables it; alone it adds HTTP to the stdio-only core. A URL server is stored in `McpServerSpec::command` (`McpServerSpec::url()` tells it apart) with its headers in `env`, because a new struct field would break the literal specs in existing tests. Without the feature a URL entry fails with a message. |
| `tui` | no | `ratatui` terminal UI; gates `src/tui.rs` (`agentkit --tui`). crossterm comes re-exported via `ratatui::crossterm` — do not add a second crossterm dependency. |
| `pdf` | no | `read_pdf` tool + `agentkit read-pdf` subcommand via `pdf-extract`. |
| `ctxman` | no | full context management via the sibling crate `../ctxman_rs` (path dependency): `src/context.rs` (`ManagedContext`), the `expand_context_ref` tool, snapshot resume, `--ctx DIR`/`--no-ctx`/`--ctx-budget N`/`--ctx-policy FILE`/`--ctx-compaction-model NAME` (CLI and TUI; wired via `attach_managed_context` / `attach_ephemeral_context` in `src/app.rs`). The executable turns it on by default; this library never does on its own. |
| `tiktoken` | no | provider-accurate token counting for ctxman (`tokenizer: "o200k"` becomes the policy default and actually selects the counter). Implies `ctxman`. |
| `web` | no | built-in `web_fetch` tool (`src/coding/web.rs`) over the same optional `ureq`. Building it in does not switch it on: `CodingTools::with_web_fetch`, set by `build_coding_agent` from `AGENTKIT_WEB_FETCH=1` (`"web_fetch": true` in config.json maps onto it; a project `.env` cannot set it). SSRF guard = a ureq `Resolver` that drops non-public addresses on every connect, literal IPs included; redirects followed by `web_fetch` itself, same host only, each target re-checked; approval and guardrails see `web_fetch <url>` with shell separators percent-encoded; no env proxy, no cookies. agentkit_app turns the feature on by default. |
| `sandbox` | no | opt-in write sandbox for `run_shell` and background shells (`--sandbox` / `AGENTKIT_SANDBOX=1`) via `landlock`, a `cfg(target_os = "linux")` dependency: other targets pull nothing, and a requested sandbox fails at start. See `src/sandbox.rs`. |

Release binaries and `cargo install` use `--features "tui pdf ctxman tiktoken sandbox"`, plus `web` through agentkit_app's default features.

## Architecture

### The loop and its harness

`Agent::drive` (`src/agent.rs`) is the single core; `run`, `run_cb`, `run_with_events` and `run_on_bus` are thin wrappers over it. Python's `run_iter` generator becomes a `FnMut(AgentEvent)` sink. The harness around the loop: `max_steps`, stream retries (3× with exponential backoff, `retry_backoff_ms`, cancellable while waiting), soft tool errors, memory compaction on `token_budget`, and cooperative cancellation via `Cancel = Arc<AtomicBool>`.

`drive_inner` is the step loop. The model turn of a step is one method, `Agent::modell_zug`: keep the context small (`kontext_klein_halten`, the naive compaction), emit STEP, render, emit ctx events and the per-step context snapshot, ask the model (`modell_fragen`: `stream_with_retry` for connecting, plus up to `MAX_STREAM_ABRISSE` retries of a stream that broke mid-way) and write the answer into the history. It returns a `ModellAntwort` (`content`, `tool_calls`, `truncated`, `abgebrochen`) or `Err(sentinel)`, which ends the run with the ERROR already emitted. If the answer has tool calls, `aufrufe_parsen` turns them into `Aufruf { id, name, args, fehler }` (broken arguments become a soft `fehler` result instead of being run) and `Agent::tool_zug` emits TOOL_CALL for all of them, runs them (`execute_tools(&[Aufruf])`, parallel under `parallel_tools`), emits ERROR/TOOL_RESULT per call, writes the results into the history and only then adds the delegate/repetition nudges. What remains in `drive_inner` are the decisions per step: cancel, wait for background sub-agents, truncation nudge, verify nudge, final answer, tools. State that lives across the steps of one run (measured prompt size, compaction pause, schema size, `read_file` count, repetition counters, which nudges already fired) is in `Laufstand`, not in loose locals.

With feature `ctxman` an optional `ManagedContext` (`src/context.rs`) takes over context management (`Agent::reset_conversation` and `Agent::rewind_to_turn` keep it and the `memory` mirror in step — never reset or cut `memory` directly; if a render stays over budget after GC, that step falls back to the raw `memory` instead of ending the run): it renders the provider messages (watermark-driven GC, lossless externalization of big tool results, `expand_context_ref` page-fault tool, snapshot persistence) while `memory` keeps running as a mirror for frontends. The naive compaction is skipped when it is active. `drive` saves the snapshot after every run. Both sinks are reached through one facade, `src/agent/verlauf.rs`: `Agent::verlauf()` hands out a short-lived borrowing view (`Verlauf`, `&mut memory` + `Option<&ManagedContext>`) whose methods write to both sinks at once (`add_user`/`add_assistant`/`add_tool_result`/`aufrufe_abschliessen`), render (`Render::{Roh, Verwaltet, UeberBudget, Fehler}`) and run the admin actions (reset, rebuild, adopt, compact, save, ctx events, segment details). **Every write to the history goes through it** — `drive_inner` contains no `#[cfg(feature = "ctxman")]`; a new write site that touches `memory` directly would silently skip the managed context. `memory` and `context` stay public fields (frontends read them).

Cancellation is decided at four places in `drive_inner` (before a step, mid-stream — `modell_zug` reads the flag after the stream and hands it up as `abgebrochen` —, while waiting for background sub-agents, before tool execution), but the `cancelled` event is built in exactly one: `Agent::abbrechen(wo, offen, on_event)` closes the open tool calls through the facade, emits CANCELLED and returns the sentinel. *Whether* to cancel stays at the call site (the wait reacts to `wait_background` returning `None`, not to the flag). The silent checks (inside `consume_stream`, the retry backoff) end with `(keine Antwort)` + ERROR, never CANCELLED. The failure sentinels are `pub(crate)` consts in `src/agent.rs` (`ABGEBROCHEN`, `KEINE_ANTWORT`, `MAX_STEPS_ERREICHT`), used by `agent.rs` and `strategy.rs`; their string values are a contract with the frontends, agentkit-swarm and agentkit-work. Loop, tool execution and the strategy drivers read the cancel flag only through `stopped(..)`.

The bookkeeping of the verify obligation (`verify_before_final`: `VERIFY_NUDGE`, `KEINE_AENDERUNG_NUDGE`) lives in `src/agent/pruefpflicht.rs`: `Pruefpflicht` holds whether a check is open, whether a green run happened since the last change, the write count and the nudge counters, plus a `RunHandle` clone for `geprueft`. The loop only reports events to it — `fremd_geaendert` (background result), `vor_ausfuehrung` (counts own writes before the tools run), `nach_delegation` (signals from `task`), `werkzeug_ergebnis` (shell results: failed, silent, discarded, is-a-check) — and asks `einwurf` before finishing. The transitions run even when the switch is off (a sub-agent's `geprueft` is read by the orchestrator's `task` tool); the switch only gates the nudges. The registry supplies verification roles through `ToolRegistry::declare_verification` independently of dry-run effects. The `read_file` count for `DELEGATE_NUDGE` lives in `Laufstand`.

**Strategy has two layers.** `Strategy::{React, Plan, Plain}` is only a system-prompt preamble — no separate execution path, faithful to the Python original. On top of it, `src/strategy.rs` adds `RunStrategy` (a documented deviation): `Direct(Strategy)` is exactly the old behaviour, `PlanExecute` is a *driver around* `run_on_bus` (plan phase → one ReAct run per step → optional reflection with bounded rework → bounded replanning: the reflection may answer "NEUER PLAN: [...]", and after a failed step the driver asks once whether the remaining steps still make sense — both replace the *remaining* steps, capped by `max_replans`). The driver never touches `Agent::drive`; its phase runs carry a non-empty event `source` ("plan", "schritt 1/3", …) and it emits the single root FINAL/DONE itself — frontends stop on the first empty-`source` DONE, so keep that contract. Failure sentinels pass through verbatim (swarm/work depend on them).

**Error contract:** an unknown tool returns `Ok("ERROR: …")` (soft — the model self-corrects, no ERROR event); a tool that fails returns `Err` and *also* emits an ERROR event. Preserve this distinction.

### Events decouple the loop from every frontend

`src/events.rs`: the loop publishes typed `AgentEvent`s (`step`, `text_delta`, `tool_call`, `tool_result`, `plan`, `final`, `error`, `cancelled`, `done`, plus the Rust-only `thinking_delta`, `structured`, `token_usage` and `background_result`). CLI, TUI and sub-agent forwarding are *just consumers* of the same stream — that is why adding a frontend never touches `agent.rs`. `EventData` is an enum (Python's `data: Any`), but the `type` strings stay identical to Python.

`EventData::Plan` carries the structured `Vec<Step>`, not a pre-rendered string; each frontend renders it itself via `render_steps` (CLI multi-line, TUI single-line).

### RunHandle — how tools reach the live run

`ToolRegistry` is `Clone` and gets **copied** when the agent is built. So a tool that needs the *currently active* `EventBus`/`Cancel` (notably the `task` tool) cannot capture them at registration time. It holds a `RunHandle` instead — an `Arc`-shared cell that `drive()` overwrites at the start of every run. Consequence: a tool needing the run context must be registered **before** `build()`, and the same `RunHandle` must be passed to `AgentBuilder::run_handle`. `app.rs::build_coding_agent` shows the canonical wiring.

### Tools

`src/tools.rs`: a tool is a JSON schema plus a `Fn(Value) -> Result<String, String>`. Rust has no runtime reflection, so **schemas are written out explicitly** in `registry.add(...)` (`add_typed` deserializes args into a struct but still takes the schema). `ToolFn` is an `Arc`, which makes the registry cheap to clone and `Send + Sync` — that is what allows parallel tool execution (`std::thread::scope`) and sub-agents owning their own registry copy.

`src/coding.rs` — sandboxed coding tools (`list_files`, `glob_files`, `grep`, `read_file`, `read_pdf`, `doc_ingest`, `write_file`, `edit_file`, `run_shell`) plus read-only git tools (`git_status`, `git_diff`, `git_log`, `git_show` — structured args, option-like refs/paths rejected as soft errors, no approval needed). Two safety nets: every path is confined to the workspace (`safe()`) plus the directories the user added (`--add-dir` / `/add-dir`, `CodingTools::add_dir` — a shared `RwLock` list, so a directory added at runtime reaches every clone and already-registered tool; the model learns about them through `add_dir_turn_context`; `src/workspaces.rs` persists root + added directories under a name in `<config_dir>/workspaces/<name>.json` — `/workspace save NAME`, loaded at startup with `--ws NAME` — and holds the shared logic of the `/add-dir` and `/workspace` slash commands for REPL and TUI), and `run_shell` goes through an `ApproveFn` callback. `READ_ONLY_TOOLS` (incl. the git tools) is the subset handed to read-only sub-agent roles. Nested `AGENTS.md` (`src/coding/nested_instructions.rs`): with `CodingTools::with_nested_instructions` (set by `build_coding_agent` when the workspace file's prose is loaded), `register` wraps `read_file`/`list_files`/`read_pdf`/`doc_ingest` inside the hooks so the first result below a subdirectory with an `AGENTS.md` carries it once, and `write_file`/`edit_file` so a first write there fails with it instead of running; the seen-set is per `register` call, i.e. per agent, and is cleared through `ToolRegistry::on_context_reset` when the `Agent` resets, rewinds or compacts. `run_shell` itself is not path-confined; on Linux `--sandbox` (`src/sandbox.rs`, feature `sandbox`) adds a kernel-enforced write limit for its children and the background shells: workspace, added directories, a private `TMPDIR`, `/dev/null`. It is applied in `CodingTools::sandbox_shell` at every spawn (so `/add-dir` counts at once) through the root handles in `sandbox::Roots`, opened once when a root becomes known (never reopened by path), and read from `AGENTKIT_SANDBOX`, so every clone and every build path gets it. Requested but not enforceable is an `Err` from the tool, never an unsandboxed run.

`doc_ingest` (`src/documents.rs` holds the pure splitting/writing logic, `coding.rs` only the sandbox checks) turns a PDF/Markdown/text file into a directory of section files plus `index.md` — an OKF bundle with the verbatim text. It has no Python counterpart (listed in README's "Bewusste Unterschiede zu Python"). Two invariants: the split is **deterministic and lossless** (agentkit_graph's evidence check matches excerpts verbatim against `read_file` results, so any rewriting would break citations), and a section stays under `memory::TRUNCATE_LIMIT` (`MAX_SECTION_CHARS`), otherwise the model never sees the tail it is supposed to cite. Determinism is also what makes it **repeatable without a state file**: `render_bundle` builds the bundle in memory and `bundle_state` compares it with the target — identical → no-op, a bundle of the *same source* (`# <source>` line in `index.md`, normalized by `normalize_source`) with different content → only its bundle files (`index.md`, `NNN-<slug>.md`) are removed and rewritten, anything else non-empty → soft error, nothing deleted.

`--dry-run` works by rebuilding the registry with `dry_run_blocking(is_likely_destructive)`: destructive tools become no-ops that report themselves, **but the schemas stay identical** so the model sees the same toolbox and the loop is unchanged. It is applied to *every* registry, not just the orchestrator's: `CodingAgentConfig::dry_run` is passed on to `add_task_tool` and (via `ExtraToolCtx::dry_run`) to the swarm, each of which blocks its own freshly built sub-registry — otherwise a sub-agent would write what the orchestrator may not.

### Sub-agents and roles

`src/roles.rs` gives the agent one `task` tool (Claude-Code style) with a `subagent_type` parameter: `general`, `explorer`, `reviewer`, `tester`, plus custom roles loaded from `*.md` files (`--agents DIR`, several directories separated by `;` like `--skills`, later ones override; frontmatter = metadata, body = system prompt — same format as skills). The executable appends the roles of installed plugins this way (`../agentkit_app/src/packages.rs`); this crate knows nothing about plugins. A role is pure data: system prompt + tool subset + strategy.

Hard limits, by design: sub-agents **never** get the `task` tool (exactly one level deep, no recursion), and they share the one workspace. Multiple `task` calls in a single model response run in parallel and forward all their events into the same bus, tagged with `source`.

`task` with `run_in_background: true` returns immediately with an id and runs the sub-agent on its own thread; the result goes into a per-run mailbox in the `RunHandle` (`src/background.rs` — the swarm's actor pattern, not its code, because the core must not depend on the swarm). `drive` injects finished results as user messages at every step boundary, and when the model ends its turn without a tool call while background work is open it **blocks** (cancellable, 100 ms tick) instead of finishing — ending the turn *is* the wait. The mailbox is reset at the start of every run. Each injection also emits a `background_result` event under the orchestrator's `source`.

One level up there is `swarm` (in `../agentkit_swarm/src/dynamic.rs`, injected by `../agentkit_app` — not part of this crate): the agent describes a whole peer-to-peer swarm at runtime instead of one sub-agent. Same invariant, same mechanism — swarm members get neither `task` nor `swarm`, and their events flow into the orchestrator's bus tagged with the member id.

### MCP

`src/mcp.rs` uses synchronous JSON-RPC over stdio. The writer locks only while sending. The reader thread routes each reply by ID, so several requests can be in flight on one connection. It answers JSON-RPC 2.0 server requests (`spawn_answering_reader`, `server_request_reply`): `ping` gets `{}`, every other request gets `-32601` ("Method not found"); notifications are dropped. A reply thread writes the replies (bounded queue, full = drop), so the reader never blocks on a write; a reply may follow a later own request. A message with `method` is never a response. Invalid lines are skipped, counted and reported on a timeout or closed connection (`Peer::invalid_lines`). A request that hits its deadline is followed by a best-effort `notifications/cancelled` (`requestId`, `reason: "timeout"`) so the server can stop the late work; `initialize` is never cancelled (the lifecycle spec forbids it). Dropping a stdio session (including after a failed handshake) shuts the server down in order: `Peer::close` drops stdin, then up to `SHUTDOWN_GRACE` (2 s) of waiting for the exit, then `kill` + `wait` — `Child::drop` alone would orphan the process.

HTTP servers use `url` and `headers` in the configuration file. A URL in `command` is rejected to keep process environment variables out of request headers.

`ServerHandshake` checks the `initialize` result. The server must return an object. The version must match the transport (`2024-11-05` for stdio, `2025-03-26` for Streamable HTTP). Legacy servers can omit the version or capabilities. When capabilities are present, `tools/list` is sent only if `tools` is an object. The client exposes `protocol_version`, `server_capabilities` and `server_info`.

`spawn_reader` closes the connection if a line exceeds 32 MiB. The ACP reader blocks when its queue reaches 256 entries. The MCP client drops empty names, names outside `[A-Za-z0-9_-]` and names exceeding 64 characters including the server prefix. Descriptions are shortened after 4096 characters.

Servers are declared in `.mcp.json` (Claude Code format, auto-discovered in workspace then CWD). Tools appear namespaced as `mcp__<server>__<tool>`. `McpHub::from_config` additionally always merges in a user-wide `<config_dir>/.mcp.json` (`user_mcp_config`); on a name collision the project/explicit level wins. Because an MCP server is *executed* at startup with no `ApproveFn` gate, a collision that changes the command is surfaced as a warning (`shadow_warnings`, carried on `McpHub`, printed by each frontend) — silently letting a repo-local file take over a name the user trusts would also defeat the `--mcp` allowlist, which matches on the name alone. `McpHub::connect` runs the handshakes in parallel (one thread per server), and the TUI builds hub and agent on a background thread (`Startup` in `src/tui.rs`) so the UI is up immediately — input typed before the agent exists goes through the type-ahead queue.

Live enable/disable (REPL `/mcp on|off`, TUI F2) works by keeping a **MCP-free base registry**: `McpHub::apply(&mut agent)` returns it, and `McpHub::rewire(&mut agent, &base)` rebuilds `agent.tools` from `base.clone()` + the currently enabled servers. Only an atomic `enabled` flag flips; sessions are never torn down (they end with the drop above). Under `--dry-run`, `build_coding_agent` also calls `McpHub::enable_dry_run`, so `rewire` blocks the freshly registered MCP tools itself — no frontend has to remember it. Likewise both `restrict_tools` (`--tools`) hand their name filter to `McpHub::retain_tools`, which `rewire` applies to the rebuilt registry — the base holds no MCP tools, so without it the first toggle would bring back every tool of the enabled servers.

A server whose first connect failed is tried again only between runs: `/mcp retry [<name>]` (REPL; TUI also `r` in the F2 panel) calls `McpHub::retry`, and REPL/TUI call `McpHub::retry_before_run` before a user run, after `plan_flow` fixed its prompt and strategy (once per server and session, only servers that failed at start and are still wanted: `wanted` starts as the start configuration and follows `set_enabled`; only with the restart approval). Both share a bound of `MAX_CONNECT_RETRIES` (3) per server. A success fills the server's `late` cell (set once, so `connection()`/`tool_names()` still hand out plain references); the public fields `client`/`error` keep the start result because existing tests read them, so frontends read `connection()`/`last_error()`. The frontend rewires afterwards; the TUI runs the retry on a worker thread (`mcp_retry`, counts as busy, holds the waiting run in `waiting`; Esc/Ctrl+C drop it, the handshake runs on). `reconnect` reads the restart approval under the hub's approval lock after the handshake, so a concurrent `set_restart_approval` is never lost.

A server can additionally carry a per-tool **allowlist** (`"tools": [...]` in `.mcp.json`, empty/absent = all tools — the lever against a server with dozens of tools costing schema tokens on every call); it is toggleable at runtime the same way as the server flag (REPL `/mcp tools <server>` / `/mcp on|off <server> <tool>`), via `McpHub::set_tool_enabled` + the same `rewire`.

### Frontends

`src/app.rs` holds everything CLI and TUI share (`build_coding_agent`, `.env` loading, plan rendering, the platform-specific `run_shell` hint). The *only* real difference between the frontends is the approval callback — CLI asks on stdin, TUI opens a dialog — so it is passed in.

Two more frontends expose agentkit to *other* programs over stdio JSON-RPC: `src/mcp_server.rs` serves any `ToolRegistry` as an MCP server (`agentkit mcp-serve`, sync, one request at a time) and `src/acp.rs` speaks the Agent Client Protocol for editors like Zed (`agentkit acp`; a reader thread routes responses to pending `session/request_permission` calls, each prompt runs on its own thread). The JSON-RPC mechanics they share with each other and with the MCP client (`src/mcp.rs`) live in the crate-private `src/jsonrpc.rs`: the message builders and `write_line` (used by both), plus `Peer` (writer, id counter, pending map; `request` with an optional deadline) and `spawn_reader` (a response is a message *without* `method`; requests and notifications go to an optional inbound channel; EOF wakes every waiter with `RpcError::Closed`). Each caller maps `RpcError` onto its own error text. `acp::serve` is generic over `BufRead`/`Write`; the executable runs it over TCP as well (`agentkit acp --listen` / `--connect`, `../agentkit_app/src/acp_netz.rs` — one token preamble line, then unchanged ACP) through `acp::serve_netz`, which cancels running prompts when the connection ends. In both, **stdout belongs to the protocol** — anything else must go to stderr, and the approval callback cannot read stdin (the executable passes `build_agent` an `approve` override).

Custom slash commands (`/NAME args` in REPL and TUI) are `PromptCommand`s (`src/prompt_commands.rs`): name, help line, prompt template (`$ARGUMENTS`). The module holds only the rules both frontends share (`find_prompt_command`, `PromptCommand::prompt`, `drop_shadowed` — a built-in name wins); the executable loads them from `commands/*.md` and plugins and hands them over (`TuiConfig::prompt_commands`, the REPL's `ReplCtx`). A command never changes session settings, it only supplies the prompt.

`src/cli.rs` holds the decoupled, testable pipe primitives (exit codes, `OutputFormat`, `read_stdin_context`, `extract_json`, `classify_outcome`); argument parsing itself lives in `../agentkit_app/src/bin/agentkit/args.rs`.

`src/config.rs` — the installed executable must run outside the repo, so credentials live in `~/.agentkit/config.json` (written by `scripts/agentkit_setup.ps1`, or `agentkit config init`). It is **not** a new config system: the file is mapped onto the same `AZURE_OPENAI_*` / `OPENAI_*` env vars and only sets what is unset, which makes it the bottom of a three-level chain — real env > `.env` in CWD > user config. Everything else (`azure_from_env` & co.) keeps reading the environment. Placeholders (`<…>`) count as unset, so a fresh template falls back to demo mode instead of 401-ing against a bogus endpoint. There is no Python counterpart for this (add it to README's "Bewusste Unterschiede zu Python" if that list is revisited).

### The executable as a Unix filter

Stream contract (hexagonal — the agent core is untouched): **stdin** = context only (piped input is appended to the query); **stdout** = only the final, cleaned result when piped / `-p` / `--format json`; **stderr** = everything else (status, tool trace, ReAct thoughts). Exit codes: `0` ok, `1` runtime error (and "no" under `--check`), `2` API/network, `3` context too large or prompt invalid, `4` `--format`/`--schema` not satisfiable after retries, `124` `--timeout` expired. Keep these stable — pipelines in `examples/accounts_payable` depend on them.

Two behaviours that surprise people scripting the CLI:

- **`-p` silences the whole tool trace.** `Renderer::handle` returns early on `quiet`, and `quiet = print_mode` — so with `-p` you get no `tool_call`/`tool_result` lines on stderr *even with `--steps`*. To keep stdout clean **and** see the trace, drop `-p` and use `--format json --steps`: `clean_stdout` is already true in JSON mode, so the result still goes to stdout alone. `examples/win_triage` relies on this to show what `--dry-run` blocked.
- **`--dry-run` blocks by declared effect, then by tool *name*.** A tool can declare `ToolEffect::ReadOnly`/`Destructive` (`ToolRegistry::declare`); the coding tools derive theirs from `READ_ONLY_TOOLS`, `update_plan`/skills/`recall` declare read-only, MCP tools map their `readOnlyHint`/`destructiveHint` annotations. Only undeclared tools fall back to `is_likely_destructive`, which matches verb markers at the start of a `_`-separated name segment (the segment rule is what keeps `read_skill` working: "kill" is a substring of "skill", but not a segment prefix).

Piped stdin is not optional in a script: when stdin is not a TTY, `read_stdin_context` reads it to EOF. A background/non-interactive invocation with an inherited-but-never-closed stdin **hangs**. Always pipe something (even an empty string).

**Hooks** (`src/hooks.rs`) come from `<config_dir>/hooks.json` and `AGENTKIT_HOOKS` (`--hooks FILE`). Never discover them in a repository because they run without approval. `CodingTools::register` binds the workspace hooks to each registry so later MCP registrations, including sub-agents, swarm members and toggles, use the correct session even with a shared hub. `WorkspaceHooks::wrap_new` wraps MCP and graph tools, including those exposed in demo mode. Exit 2 blocks a `pre_tool` call or adds feedback to a `post_tool` result.

`strategy::run_user_turn` checks `user_prompt` before the model or a cached answer and fires `stop` only for an answer. It returns a prompt rejection as `Err(reason)` so frontends can report it and omit the input from persistent history. `run_with_strategy` maps this to the usual cancellation sentinel. Only top-level turns use `Agent::hooks`. The work executor clears this field. The executable starts and ends each hook session in its workspace, including the temporary copy under `--patch`.

**LSP diagnostics** (`src/lsp.rs`, opt-in) come from the `lsp` block of the user configuration. Servers run without approval, like hooks. `CodingTools::with_lsp` shares a lazy process per language across clones. Successful `write_file` and `edit_file` calls append push diagnostics for the edited file. The synchronous client uses separate reader and writer threads for framed JSON-RPC so a blocked pipe cannot stall an edit. Cargo builds the `fake_lsp` test helper in `tests/support/fake_lsp.rs` automatically, including for a targeted `--test lsp` run. The app does not ship it.

The Unix-tool options (`--tools none|LIST`, `--check`, `--schema`, `--each -j N`, `--patch`, `--format stream-json`, `--cache`, `--timeout`, `-f`, `-o`, `-q`, own commands via `agentkit run NAME`/symlink) all live in the binary; one job runs through `run_job`, which One-shot, `--each` and `--patch` share. Library pieces: `src/schema.rs` (dependency-free schema validation + `native_compatible`), pipe helpers in `src/cli.rs`, `ToolRegistry::retain`, `AnthropicLlm::with_output_schema`, `demo::build_llm_with_schema`; the workspace copy + unified diff for `--patch` is `../agentkit_app/src/patch.rs`. `stream-json` is deliberately a binary-side flag, not an `OutputFormat` variant — agentkit-work matches that enum exhaustively.

`--profile FILE` bundles per-stage config (system prompt, strategy, tools, skills, MCP allowlist, …) as JSON; explicit CLI flags override profile values.

`examples/accounts_payable/` is the worked example of the composition principle: a PowerShell pipeline of one agent (or one deterministic tool) per step — deterministic `read-pdf`/xcheck for facts, LLM agents for judgement.

## Adding things

- **A tool:** `registry.add(name, german_description, json!(schema), closure)`. If it needs the live bus/cancel, take a `RunHandle` clone and register before `build()`.
- **An event type:** add the `&'static str` const *and* an `EventData` variant, then handle it in the CLI `Renderer` and the TUI — the compiler will point at both.
- **A sub-agent role:** one `AgentRole` entry in `builtin_roles()`, or just drop a `.md` file in the `--agents` directory (no code).
- **A frontend:** subscribe to the `EventBus`; do not add anything to `agent.rs`.
- **A tool that only the executable should have** (something this crate must not depend on): register it through `CodingAgentConfig::extra_tools` / `TuiConfig::extra_tools` from `../agentkit_app`. The closure gets an `ExtraToolCtx` (run handle, llm, the shared `CodingTools`, mcp, skills, roles, dry_run) and is called before `build()` *and* before `mcp.apply`, so the tool also lands in the MCP-free base registry. `agentkit_swarm`'s `swarm` tool is the one real user.
