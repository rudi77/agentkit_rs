# agentkit_rs

**agentkit** in Rust — ein Agent ist ein LLM in einer Schleife mit Tools. Dieses Repo
bündelt den Agent-Kern, das Context-Management und die Benchmark-Harness:

| Komponente | Verzeichnis | Was es ist |
|---|---|---|
| **agentkit** | [`agent_framework_rs/`](agent_framework_rs/) | Der Agent: agentic Loop, Tools, Skills, Sub-Agenten, MCP, TUI/REPL/One-shot, `read-pdf` — die Bibliothek |
| **ctxman** | [`ctxman_rs/`](ctxman_rs/) | Context-Management als eigenständige Bibliothek: Watermark-GC, content-addressed Blob Store, LLM-gestützte Compaction, byte-stabile Render-Pipeline |
| **agentkit-swarm** | [`agentkit_swarm/`](agentkit_swarm/) | Actor-based agent-to-agent swarm on top of agentkit: one mailbox per agent, peer tools, a shared board, and an end by vote, by one deciding member or by collecting parts. With the `swarm` tool an agent builds its own swarm at runtime, as a mesh, chain, star, tree or task pool |
| **agentkit-graph** | [`agentkit_graph/`](agentkit_graph/) | Graphbasiertes Wissen: Working Graph für den laufenden Auftrag, Canonical Graph für dauerhaftes Wissen, Provenance auf jeder Aussage — reines Rust, ohne Datenbank |
| **agentkit-work** | [`agentkit_work/`](agentkit_work/) | Persistente Runtime für Arbeit, die einen einzelnen Agent-Lauf überlebt: Work Items mit Abhängigkeiten, Leases, Versuche, Artefakte, Wiederaufnahme nach Absturz — Journal statt Datenbank |
| **agentkit-viz** | [`agentkit_viz/`](agentkit_viz/) | The viewer (`agentkit viz`): shows a recorded or running session in the browser, with agents, history, context, timeline, swarm, graph and work |
| **agentkit-gateway** | [`agentkit_gateway/`](agentkit_gateway/) | Tasks from a chat client (`agentkit gateway`; Telegram so far): each chat has its own agent process and its own session |
| **agentkit-app** | [`agentkit_app/`](agentkit_app/) | Die installierbare Executable `agentkit` — dünne Verdrahtung der Crates darüber |
| **agent_benchmarks** | [`agent_benchmarks/`](agent_benchmarks/) | Harness für SWE-bench Lite, Terminal-Bench 2.0 und Aider Polyglot — agentkit headless in den Task-Containern |

agentkit bindet ctxman über das Cargo-Feature `ctxman` ein (`agentkit --ctx <dir>`);
seit v0.13.1 ist es in allen Release-Binaries enthalten. Der Wissensgraph hängt am
Feature `graph` (`agentkit --graph <dir>`) und gibt dem Agenten — und jedem Mitglied
eines dynamisch erzeugten Schwarms — ein gemeinsames Gedächtnis über Sessions hinweg.
Die Arbeits-Runtime hängt am Feature `work` (`agentkit work create|run|status|resume`)
und ist für Vorhaben da, die länger laufen als ein Agent-Lauf: sie zerlegt das
Vorhaben in persistente Work Items und nimmt die Arbeit nach einem Absturz dort
wieder auf, wo sie stand.

Andere Agenten und Editoren binden agentkit direkt ein: `agentkit mcp-serve` macht es zum
MCP-Server (etwa für Claude Code), `agentkit acp` zum Agenten in Editoren mit Agent Client
Protocol (etwa Zed) — siehe
[Benutzerhandbuch](agent_framework_rs/docs/USER_MANUAL.md#agentkit-selbst-als-mcp-server).
Der ACP-Agent kann auch auf einem anderen Rechner laufen (`agentkit acp --listen` dort,
`agentkit acp --connect` beim Editor).

Kurze Auswahlregel: ein klarer Auftrag in wenigen Minuten → `agentkit`; mehrere
Perspektiven in einer kurzen Zusammenarbeit → das `swarm`-Tool (`agentkit --swarm`); mehrere
Arbeitsschritte, lange Laufzeit oder Wiederaufnahme → `agentkit work`.

Wann lohnt ein Schwarm — und wann tun es Sub-Agenten oder eine Pipeline? Die
Entscheidungshilfe samt lauffähiger Beispiele (alle offline, ohne API-Key) steht in
[`agentkit_swarm/examples/README.md`](agentkit_swarm/examples/README.md).

## Installation

Prebuilt binaries (Linux x86_64/aarch64, a static Linux x86_64 build for Alpine and other
systems without glibc, Windows x86_64, macOS Intel/Apple Silicon; with and without TUI)
are attached to every
[GitHub release](https://github.com/rudi77/agentkit_rs/releases). Details and all
ways (setup script, `cargo install`, install scripts) are in [INSTALL.md](INSTALL.md).
Before running a downloaded binary or setup script, you can
[verify its build provenance](INSTALL.md#verify-build-provenance) with the GitHub CLI.

Fastest way on Windows:

```powershell
irm https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1 | iex
```

Ohne API-Key läuft ein netzfreier Demo-Modus:

```bash
agentkit --demo "Was ist 17 + 25?"
```

Für ein echtes Modell (Azure OpenAI oder OpenAI-kompatibel) die Vorlage
[`agent_framework_rs/.env.example`](agent_framework_rs/.env.example) nach `.env`
kopieren und ausfüllen — oder global `~/.agentkit/config.json` nutzen (siehe
[INSTALL.md](INSTALL.md#konfiguration-agentkitconfigjson)); die Benchmarks haben
eine eigene Vorlage ([`agent_benchmarks/.env.example`](agent_benchmarks/.env.example)).

## GitHub Action

agentkit also runs as a step in a workflow, for example for PR reviews or issue fixes:

```yaml
- uses: actions/checkout@v4
- uses: rudi77/agentkit_rs@main
  with:
    provider: anthropic
    anthropic-api-key: ${{ secrets.ANTHROPIC_API_KEY }}
    comment: "true"
    prompt: "Reviewe die Änderungen dieses Pull Requests."
```

The shell is off by default (`allow-shell: "false"`) and the provider keys are kept from the
commands the agent runs (`scrub-env: "true"`, effective with the first agentkit release after
v0.33.0). A workflow that lets the agent run tests or builds
sets `allow-shell: "true"`. Inputs, example workflows and security notes:
[`agent_framework_rs/examples/github_action`](agent_framework_rs/examples/github_action/).

## Entwicklung

```bash
# Agent-Kern (Bibliothek)
cargo test  --manifest-path agent_framework_rs/Cargo.toml

# Executable bauen & testen
cargo build --manifest-path agentkit_app/Cargo.toml --features "tui pdf ctxman tiktoken"
cargo test  --manifest-path agentkit_app/Cargo.toml

# Schwarm (Bibliothek, offline)
cargo test --manifest-path agentkit_swarm/Cargo.toml
cargo run  --manifest-path agentkit_swarm/Cargo.toml --example parallel_research_swarm

# Wissensgraph (Bibliothek, offline)
cargo test --manifest-path agentkit_graph/Cargo.toml
cargo run  --manifest-path agentkit_graph/Cargo.toml --example shared_swarm_graph

# Arbeits-Runtime (Bibliothek, offline)
cargo test --manifest-path agentkit_work/Cargo.toml

# ctxman (Bibliothek)
cargo test --manifest-path ctxman_rs/Cargo.toml
cargo test --manifest-path ctxman_rs/Cargo.toml --features http
```

[`.github/workflows/release.yml`](.github/workflows/release.yml) builds the release on
every `v*` tag: twelve binaries (Linux x86_64/aarch64, static Linux x86_64 (musl), Windows
x86_64, macOS x86_64/aarch64, each `voll`/`cli`), the `ctxman` crate archive and `agentkit-examples.zip` with all
examples.

## Mitwirken

Planung und Tracking laufen zentral über das GitHub-Projekt
[**„Projekt agentkit"**](https://github.com/users/rudi77/projects/6): Alle Issues,
Feature-Requests und Bugs werden dort erfasst — neue Einträge bitte immer dem Projekt
zuordnen (`gh issue create --project "Projekt agentkit"`). Für Code-Beiträge gelten
die verbindlichen [Coding-Guidelines](CODING_GUIDELINES.md): Einfachheit zuerst,
Abstraktion nur bei nachgewiesenem Bedarf, Single Responsibility — inklusive
Review-Checkliste.

## Herkunft

Die Historie wurde per `git filter-repo` aus dem [fsod-Repo](https://github.com/rudi77/fsod)
extrahiert (Stand v0.13.1); dort liegt weiterhin das Python-Original (`agent_framework/`),
zu dem der Rust-Port strukturgleich gehalten ist.
