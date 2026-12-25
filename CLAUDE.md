# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

Read the following file for additional important information:
- [CLAUDE_BEHAVIORAL.md](CLAUDE_BEHAVIORAL.md)

## Wiki and blog editing

Before drafting, writing, updating or reviewing the AgentKit wiki, public
documentation in `website/`, or blog posts, read
[website/EDITORIAL_GUIDE.md](website/EDITORIAL_GUIDE.md) in full and apply it.
This includes page titles, excerpts and navigation. Read
[website/README.md](website/README.md) for the site workflow. Keep editorial rules
in the guide rather than duplicating them here. The public website and blog use
English; for all other text see "Language convention" below.

## Repository layout

Monorepo with nine loosely coupled components. There is **no Cargo workspace at the root** — the Rust crates have independent manifests, so from the repo root always use `--manifest-path` (or `cd` into the crate).

| Directory | What it is |
|---|---|
| `agent_framework_rs/` | **agentkit** — the agent itself: agentic loop, tools, skills, sub-agents, MCP, and the CLI/REPL/TUI *logic*. Library only (plus the `bench` binary). **Has its own `CLAUDE.md` — read it before working there**; it covers the architecture, feature flags, test conventions and the Python-port design constraint in detail. |
| `ctxman_rs/` | **ctxman** — context management as a standalone, synchronous library (watermark GC, content-addressed blob store, LLM-backed compaction, byte-stable render pipeline). Behavior-faithful port of a C#/.NET service; deliberate deviations are listed in its `README.md`. |
| `agentkit_swarm/` | **agentkit-swarm** — actor-based agent-to-agent system on top of agentkit: one thread + bounded mailbox per agent, peer-to-peer tools (`swarm_send` & co.), three completion rules (vote, one member decides, collect parts), a shared board (`src/board.rs`), plus the `swarm` tool that lets an agent build a swarm *at runtime* (`src/dynamic.rs`, its specification in `src/spec.rs`). Members cannot start swarms themselves, except in a tree (`topologie: baum`), within a limit for depth and number of agents. The agent core does not know the swarm; for the working copies (`src/copies.rs`) it offers `CodingTools::in_workspace` and `git_query`. Not a port (design decisions documented in its `README.md`). |
| `agentkit_graph/` | **agentkit-graph** — graph-based knowledge on top of agentkit: a Working Graph for the running task, a Canonical Graph for durable knowledge, mandatory provenance, `graph_*` tools and the recall limits (`RecallPolicy`) for the automatic recall via `Agent::turn_context`. Storage is an in-memory snapshot (`RwLock<Arc<GraphIndex>>`) plus an OKF v0.2 bundle on disk (Markdown documents with YAML frontmatter, one per entity) — **no storage dependency, no C compiler**. Two bundles form one view (`GraphFederation`): the project bundle and the user bundle in `<config_dir>/graph`, whose IDs carry a `u:` prefix at the tool boundary. Several processes may write one bundle (per-commit lock file). Owns the `agentkit graph …` CLI logic (`agentkit_graph::cli`). Not a port; design decisions in its `README.md`. |
| `agentkit_work/` | **agentkit-work** — persistent runtime for work that outlives a single agent run: `WorkProject`/`WorkRun`/`WorkItem` with dependencies, leases, attempts, artifacts, retry and budgets, driven by a synchronous coordinator loop that runs ordinary agentkit agents on up to `--parallel N` worker threads (`std::thread::scope`, default 1; all workers live in one process). Under `--git-isolation` every writing item works in its own Git worktree below the project directory; without it at most one writing item runs at a time. Storage is in-memory `RwLock<Arc<WorkState>>` plus an append-only JSONL journal whose compaction *is* the checkpoint; **no storage dependency, no C compiler**. (This used to be "the same pattern as agentkit_graph"; it no longer is — agentkit_graph moved to an OKF bundle, work keeps the journal because a work log is a chronology, not a knowledge corpus.) Owns the `agentkit work …` CLI logic. Not a port; design decisions and deviations from `docs/plans/agent-work-runtime.md` in its `README.md`. |
| `agentkit_viz/` | **agentkit-viz** — the observation tool: reads the NDJSON trace a run writes (`agentkit --trace DIR`, see `agentkit::trace`) and serves agents/history/context/timeline/swarm/graph/work as JSON plus one embedded HTML page. Hexagonal: `model`/`project`/`swarm` are the domain (no HTTP, no filesystem), `trace` and `server` are the adapters. Read-only, binds only to `127.0.0.1`, requires a start-time random token. Its `tiny_http` dependency (synchronous, no TLS) is the only new foreign crate in the repo and stays behind the `viz` feature. Owns the `agentkit viz …` CLI logic. Design decisions and the deliberate deviation from `docs/plans/agentkit-viz-plan.md` (polling instead of SSE) are in its `README.md`. |
| `agentkit_gateway/` | **agentkit-gateway** — talk to the agent from a chat client (`agentkit gateway`; Telegram so far). A client of `agentkit acp`, one child process per chat; the `Channel` trait is the seam for further chat clients. Offline core, `ureq` behind the feature `telegram`. Not a port; design decisions in its `README.md`. |
| `agentkit_app/` | The installable **`agentkit` executable** (CLI/REPL/TUI) — a thin wiring crate that depends on agentkit, agentkit-swarm *and* (features `graph`/`work`) agentkit-graph and agentkit-work. It exists only because a binary inside `agent_framework_rs` would be a Cargo package cycle. Owns installable skills and plugins (`agentkit skills|plugins …`, `src/packages.rs`; the first skill pack lives in `agentkit_app/skills/`; the `coding` plugin in `agentkit_app/plugins/coding/` carries copies of those skills, so they can be switched on and off as a group). |
| `agent_benchmarks/` | Python/uv harness running agentkit headless against SWE-bench Lite, Terminal-Bench 2.0 and Aider Polyglot (via Harbor). See its `README.md`. |

How they connect:

- agentkit consumes ctxman as a **path dependency** gated behind the Cargo feature `ctxman`. In the executable it is **on by default** (`ctx_ziel` in `agentkit_app/src/bin/agentkit/aufbau.rs`): with a session its state lives in `<config_dir>/ctx/<project>/<session>/` and resumes with it, without one it is ephemeral; `--ctx <dir>` picks another place, `--no-ctx` / `"ctx": false` / any `--tools` selection turn it off. A change to ctxman's public API can break agentkit — after touching `ctxman_rs/src`, also build/test agentkit with `--features ctxman`.
- agentkit_swarm consumes agentkit as a **path dependency** (`default-features = false`; `openai`/`ctxman` are passed through). The dependency direction between the *libraries* is one-way: the agent core does not know the swarm. A change to agentkit's public API (notably `run_on_bus`, `ToolRegistry`, `build_coding_agent`/`ExtraToolCtx`, the failure sentinels `"(abgebrochen)"`/`"(keine Antwort)"`/`"(max_steps erreicht)"`) can break agentkit_swarm — after touching `agent_framework_rs/src`, also run the swarm tests.
- agentkit_graph consumes agentkit as a **path dependency** (`default-features = false`). Same one-way direction as the swarm: the agent core does not know the graph. It uses `getrandom` for graph keys and nonces, alongside agentkit and serde. The default build stays offline and supports static musl builds.
- agentkit_work consumes agentkit as a **path dependency** (`default-features = false`). Same one-way direction as swarm and graph: the agent core does not know the work runtime. Its `AgentExecutor` trait is `Sync` — one executor is shared by all worker threads, so an implementation (including `SwarmWorkExecutor`/`DispatchingExecutor` in agentkit_app) must not keep per-attempt state. It builds one fresh agent per attempt through `build_coding_agent` and registers its own `work_*` tools through the `extra_tools` seam, chaining the frontend's closure behind its own — so a work-item agent can also get `swarm`/`graph_*`. It depends on agentkit's failure sentinels to classify an attempt (`"(abgebrochen)"`/`"(keine Antwort)"`/`"(max_steps erreicht)"`), so a change there breaks it. The `agentkit work …` CLI lives in `agentkit_work::cli`, not in the binary.
- agentkit_viz consumes **nothing from the agent side at all** — it reads a *file*. That is deliberate: the trace is the seam, so the viewer neither links the agent core nor depends on its release cycle (it defines its own mirror types with `String` instead of `&'static str`). It optionally consumes agentkit_work and agentkit_graph behind its own `work`/`graph` features, purely for their `open_read_only` read paths (plus `agentkit_graph::export`).
- The knowledge graph is **on by default** in the executable: project bundle at `<workspace>/.agentkit/graph` (created lazily on first write, skipped until confirmed if someone else created it), `--graph DIR` for another place, `--no-graph` / `"graph": false` to turn it off. `agentkit_app::choose_graph` makes that decision once; the automatic recall before each user turn goes through the one core seam `Agent::turn_context` (`agentkit::TurnContext`), which is the only reason that seam exists.
- agentkit_gateway consumes **nothing from the agent side** either: it starts `agentkit acp --cancel-on-disconnect --permission-timeout …` and speaks ACP over stdio. It keeps the session ID of each chat and continues it with `session/load`. A change to `agent_framework_rs/src/acp.rs` (message shapes, the error code `-32602` for a refused correction, `session/load`) can break it — then also run `cargo test --manifest-path agentkit_app/Cargo.toml --test gateway`. `gateway` is a default feature of agentkit_app, so every release variant contains it.
- agentkit_app is the only crate that knows all four. It builds the coding agent through `agentkit::build_coding_agent` and injects `agentkit_swarm::add_swarm_tool_with_preset` plus `agentkit_graph::register_graph_tools` through the `extra_tools` seam (`FrontendTools` in `agentkit_app/src/lib.rs`) — that seam is the *only* reason agentkit has an extension point at all. Dynamically created swarm members build their own registry, so the graph reaches them through `SwarmToolConfig::extra_member_tools`; a change to that field's shape breaks agentkit_app. The work-swarm executor (`agentkit_app/src/work_swarm.rs`) builds its members' registries through `agentkit_swarm::build_member_tools` (the one place that binds a member's tools and its `RunHandle` together), so a change to that function breaks agentkit_app too. The `work` verb dispatches into `agentkit_work::cli::dispatch`, handing it `build_llm`, the approval callback and `FrontendTools::build()` so work-item agents inherit the frontend's tools.
- Installed skills and plugins reach the agent core only as **directory lists**: `agentkit_app::packages::installed_dirs` appends `<config_dir>/skills` and the `skills/` of enabled plugins (`<config_dir>/plugins/<name>/`) to `--skills` and prepends their `agents/` to `--agents` (`;`-separated; explicit skills win by coming first, explicit roles by coming last), in `build_full_agent`, the one place that builds the agent for every frontend (REPL, one-shot, `--tui`, `acp`, `mcp-serve`) — not under a `--tools` selection. Plugin commands resolve in `agentkit run NAME` after `<config_dir>/commands`. A run started through a plugin's command loads, of everything installed, only that plugin's own skills (`only_plugin`; `find_command` passes the plugin directory through the profile key `plugin_dir`); roles and explicit `--skills` are unaffected. A plugin is text only: hooks, MCP servers, `.claude-plugin/` and unknown parts are rejected, and a plugin command may only set the keys in `packages::COMMAND_KEYS` (checked at install *and* load) — keep that list free of anything that skips approval, starts code, widens the sandbox or reads files outside the plugin.
- agentkit_app dispatches `agentkit viz …` into `agentkit_viz` behind the `viz` feature, the same verb-first pattern as `work` (including the "built without the feature" message). `work` and `graph` additionally enable `agentkit-viz?/work` / `agentkit-viz?/graph`, so a build with both gets the viewer's work and graph tabs.
- The benchmark harness builds agentkit_app as a **static x86_64-musl binary** (`make build-agent`) and uploads it into each benchmark's task container; it invokes `agentkit -p … -y` and depends on agentkit's **exit-code contract** (0 ok, 1 runtime/max-steps, 2 API, 3 context) and on non-TTY stdin being read to EOF (containers must pipe `</dev/null`).

## Language convention (repo-wide)

**The repository moves to English, step by step.** Older text is still German; it is not translated in bulk.

- **New text is English:** doc comments, inline comments, CLI output, READMEs, skills, docs, commit messages, pull-request and issue texts. Identifiers and types were always English.
- **Touched text becomes English:** when a change edits a German passage (a comment, a doc block, the messages of a function, a README section, a skill section), translate that passage in the same change. Leave untouched passages as they are; a file may be mixed for a while.
- **Asserted output:** a CLI message or help text that an existing test asserts (golden files, exact-message asserts) is translated together with its test. Changing an existing test needs the maintainer's approval, so say so in the pull request.
- **Prompts:** system prompts and tool descriptions steer the model. Translate them only in a change that is about them, and check the agent's behaviour afterwards.
- `website/` (editorial guide) is English already.

## Build and test

```bash
# agentkit — run this first, it needs no HTTP/TLS deps and no network
cargo test --manifest-path agent_framework_rs/Cargo.toml --no-default-features
cargo test --manifest-path agent_framework_rs/Cargo.toml   # default features: the LLM clients and MCP over HTTP (no service needed: servers on 127.0.0.1; two timeout tests address the reserved test address 192.0.2.1)
cargo test --manifest-path agent_framework_rs/Cargo.toml --no-default-features --features ctxman
cargo test --manifest-path agent_framework_rs/Cargo.toml --no-default-features --features tui   # the TUI tests
cargo test --manifest-path agent_framework_rs/Cargo.toml --no-default-features --features sandbox   # the Landlock shell sandbox (its enforcement tests run on Linux only)
cargo test --manifest-path agent_framework_rs/Cargo.toml --no-default-features --features web   # the web_fetch tool (offline: local addresses must be refused)
cargo test --manifest-path agent_framework_rs/Cargo.toml --no-default-features skills   # single test by substring

# agentkit_app — the executable, full build as released
cargo test  --manifest-path agentkit_app/Cargo.toml --no-default-features
cargo test  --manifest-path agentkit_app/Cargo.toml --features "tui pdf ctxman tiktoken graph work viz sandbox"   # the release combination

# ctxman
cargo test --manifest-path ctxman_rs/Cargo.toml                  # core, offline, incl. golden byte-comparison
cargo test --manifest-path ctxman_rs/Cargo.toml --all-features   # adds http/tiktoken compiles

# agentkit_swarm — offline by default (default = [], FakeLlm only)
cargo test --manifest-path agentkit_swarm/Cargo.toml
cargo build --manifest-path agentkit_swarm/Cargo.toml --features "openai ctxman"   # feature pass-through compile check

# agentkit_graph — offline, no storage dependency
cargo test --manifest-path agentkit_graph/Cargo.toml
cargo test --manifest-path agentkit_app/Cargo.toml --no-default-features --features graph   # the wiring

# agentkit_work — offline, no storage dependency (JSONL journal)
cargo test --manifest-path agentkit_work/Cargo.toml
cargo build --manifest-path agentkit_work/Cargo.toml --features "openai ctxman"             # feature pass-through
cargo test --manifest-path agentkit_app/Cargo.toml --no-default-features --features work    # the wiring

# agentkit_viz — offline; the server tests bind 127.0.0.1 on an OS-chosen port
cargo test --manifest-path agentkit_viz/Cargo.toml
cargo test --manifest-path agentkit_viz/Cargo.toml --features "work graph"
node --check agentkit_viz/src/assets/app.js   # the frontend — no Rust test sees it
cargo test --manifest-path agentkit_app/Cargo.toml --no-default-features --features "viz work graph"  # the wiring

# agentkit_gateway — offline; the Telegram tests use a server on 127.0.0.1
cargo test --manifest-path agentkit_gateway/Cargo.toml
cargo test --manifest-path agentkit_gateway/Cargo.toml --features telegram
cargo test --manifest-path agentkit_app/Cargo.toml --test gateway   # end to end with the real executable

# lint (per crate; add `-- -D warnings` as CI does). CI lints twice wherever a
# feature list is given: once with default features (the `cfg(not(feature))` branches)
# and once with the list below.
cargo clippy --manifest-path agent_framework_rs/Cargo.toml --all-targets
cargo clippy --manifest-path agent_framework_rs/Cargo.toml --all-targets --features "tui pdf ctxman tiktoken sandbox web"
cargo clippy --manifest-path ctxman_rs/Cargo.toml --all-targets --all-features
cargo clippy --manifest-path agentkit_swarm/Cargo.toml --all-targets
cargo clippy --manifest-path agentkit_swarm/Cargo.toml --all-targets --features "openai ctxman"
cargo clippy --manifest-path agentkit_graph/Cargo.toml --all-targets
cargo clippy --manifest-path agentkit_work/Cargo.toml --all-targets
cargo clippy --manifest-path agentkit_work/Cargo.toml --all-targets --features "openai ctxman"
cargo clippy --manifest-path agentkit_viz/Cargo.toml --all-targets
cargo clippy --manifest-path agentkit_viz/Cargo.toml --all-targets --features "work graph"
cargo clippy --manifest-path agentkit_gateway/Cargo.toml --all-targets
cargo clippy --manifest-path agentkit_gateway/Cargo.toml --all-targets --features telegram
cargo clippy --manifest-path agentkit_app/Cargo.toml --all-targets
cargo clippy --manifest-path agentkit_app/Cargo.toml --all-targets --features "tui pdf ctxman tiktoken graph work viz sandbox"
cargo fmt --manifest-path <crate>/Cargo.toml
```

CI additionally runs a Windows job (release feature combination built, tests of agent_framework_rs and agentkit_app).

No test in either crate touches the network. agentkit tests script `FakeLlm` (`src/testing.rs`); ctxman's `tests/orchestration.rs` reads as the behavioral spec and `tests/golden/` holds byte-exact conformance fixtures from the C# original — **never regenerate the golden fixtures to make a test pass**; a byte diff there means the render pipeline changed behavior.

Benchmarks (need Docker, uv, API keys — see `agent_benchmarks/README.md`):

```bash
cd agent_benchmarks
make setup build-agent
make swebench-demo    # plumbing test, no API cost
make smoke            # smoke runs of all three benchmarks
```

## Conventions shared by all crates

- **Issue tracking runs through the GitHub project.** All issues, feature requests and bugs are tracked in ["Projekt agentkit"](https://github.com/users/rudi77/projects/6). Create new issues with `gh issue create --repo rudi77/agentkit_rs --project "Projekt agentkit"` so they land on the board; issue texts are English (language convention). A `refactoring` label exists besides the GitHub defaults.
- **One problem per issue.** An issue describes exactly one bug, one feature or one measurement, small enough to be closed by one pull request. Several findings make several issues; link related ones ("Related: #N") instead of collecting them. When an issue turns out to hold more than one open point, split it: one new issue per open point, then close the old one with a comment that links them. A pull request that resolves an issue says `Closes #N`; "Part of #N" means the issue is too big and should be split.
- **The repository is public.** So are the website, commit messages and pull-request texts. Do not write anything specific to one machine into them: local user paths, host names, names of cloud resources, or details of a network setup. Use placeholders and neutral wording ("over a VPN", "a test document"). Shell scripts stay on LF line endings (`.gitattributes`), because a Windows checkout with `core.autocrlf` would otherwise break them under bash.
- **Coding guidelines are binding.** `CODING_GUIDELINES.md` at the repo root defines the design principles for all Rust code: simplicity first, abstraction only with ≥2 real users (rule of three), single responsibility per module/function, no over-engineering (YAGNI), why-comments only, measured performance claims, offline testability. Read it before writing or reviewing code; its review checklist applies to every change.
- **Synchronous, no async runtime.** No tokio anywhere; HTTP goes through `ureq` behind optional features (`openai` in agentkit, `http` in ctxman). ctxman's sync traits (`CompactionModel`, `PromotionSink`, `BlobStore`) exist because of this agentkit convention — keep new I/O interfaces synchronous.
- **Offline by default.** The library crates build and test without an HTTP client or TLS: by default, `agent_framework_rs` with `--no-default-features`. The default features of `agent_framework_rs` (`openai`) and `agentkit_app` (`openai`, `upgrade`, `web`, `gateway`) link `ureq` and `rustls`.
- **Ports with a reference implementation.** agentkit is a structural 1:1 port of a Python original, ctxman of a C# service. Deviations must be deliberate and documented in the respective README's differences section ("Bewusste Unterschiede …") — do not diverge silently. agentkit_swarm, agentkit_graph, agentkit_work and agentkit_viz are the exceptions: they are new designs, not ports; their explanatory decisions live in their READMEs' "Bewusste Design-Entscheidungen" sections (for agentkit_graph that section also records every deliberate deviation from its PRD, for agentkit_viz every deviation from `docs/plans/agentkit-viz-plan.md`).

## Releases

`.github/workflows/release.yml` runs on every `v*` tag or on manual dispatch with a `tag` input. It builds twelve binaries from `agentkit_app` on native runners. Linux x86_64/aarch64, Windows x86_64 and macOS x86_64/aarch64 each get two variants. Linux x86_64 also gets both variants as static musl builds. The `cli` variant enables `pdf ctxman tiktoken graph work viz sandbox`, and `voll` adds `tui`. The musl jobs set `target: x86_64-unknown-linux-musl`, install `musl-tools`, check static linking and start the binary on Alpine.

The workflow smoke-tests each binary with `--demo` and checks ctxman, the swarm and graph tools, `--no-graph`, and the `graph`, `work` and `viz` subcommands. The `cli` variant must reject `--tui`. It also packs and installs skills and plugins and runs `agentkit run` in a throwaway `AGENTKIT_HOME`. The workflow tests ctxman and packages it as a `.crate` archive. It also calls `ci.yml` on the same commit, and the `release` job needs that result, so nothing is published from a commit that fails CI.

Release assets include `agentkit-examples.zip`, `agentkit_setup.ps1`, `agentkit-skills.json` and `agentkit-plugins.json`. The workflow runs `agentkit skills pack` on `agentkit_app/skills` and `agentkit plugins pack` on `agent_framework_rs/examples/dokumente/plugin` and `agentkit_app/plugins/coding` together. For release downloads, `agentkit skills|plugins install NAME` resolves the latest stable tag once from the redirect of `releases/latest` (the GitHub API is only the fallback) and uses it for both the package and `SHA256SUMS`.

The release version comes from `agentkit_app/Cargo.toml`. Keep it in sync with `agent_framework_rs/Cargo.toml`. Asset names must stay stable and unversioned because `scripts/agentkit_setup.ps1` and `INSTALL.md` use `releases/latest/download/<asset>`. `upgrade::asset_name_for_libc` maps each build to `agentkit[-cli]-<os>-<arch>[-musl][.exe]`. A musl build (`cfg!(target_env = "musl")`) upgrades to its `-musl` asset. The composite GitHub Action in `action.yml` downloads the runner's `agentkit-cli-*` asset (Linux x64/ARM64, Windows, macOS x64/ARM64) from the action's own repository via `releases/latest/download/` or a pinned tag. Linux runners always use the glibc asset.

A tag containing `-` (for example `v0.33.0-rc.6`) is published as a pre-release. Both the latest release API and `releases/latest/download/` keep pointing at the last stable release, so the setup script, the action and `agentkit skills|plugins install NAME` do not see a candidate's assets. Version bumps touch `agentkit_app/Cargo.toml`, `agent_framework_rs/Cargo.toml` and six lockfiles (`agentkit_app`, `agent_framework_rs`, `agentkit_graph`, `agentkit_swarm`, `agentkit_viz`, `agentkit_work`). Publishing a candidate or stable release (version bump with `.claude/skills/release/set-version.sh`, release commit and tag on `main`, workflow and asset check) is the project skill `.claude/skills/release`; installing and testing a candidate is the project skill `.claude/skills/rc-test`; `.claude/skills/pr-abschluss` covers the way from a finished change to a merged pull request, and `.claude/skills/rueckschau` the review of a working session.
