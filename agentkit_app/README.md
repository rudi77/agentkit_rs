# agentkit-app

Die installierbare Executable **`agentkit`** (CLI, REPL, TUI, Unix-Filter). Dieses Crate enthält **keine Fachlogik**: es parst Argumente, rendert den
Event-Strom und verdrahtet die Bibliotheken.

## Warum es dieses Crate gibt

`agentkit-swarm` hängt von `agentkit` ab (ein Schwarm-Agent *ist* ein
`agentkit::Agent`). Die Executable braucht beide — sie klinkt das `swarm`-Tool in den
Coding-Agenten ein. Läge das Binary weiter in `agent_framework_rs`, wäre das ein
**Cargo-Paketzyklus**. Also:

```text
agentkit  ←  agentkit-swarm        (Bibliotheken: strikt einbahnig)
   ↖             ↗
    agentkit-app                   (nur dieses Crate kennt beide)
```

Der Agent-Kern kennt den Schwarm weiterhin nicht. Die einzige Naht ist
`agentkit::CodingAgentConfig::extra_tools` — eine Closure, die
`agentkit_swarm::add_swarm_tool` in die Registry des Haupt-Agenten registriert, bevor
der Agent gebaut wird. Sie steht samt Prompt-Fragment in `src/lib.rs`
(`swarm_extra_tools`, `system_with_swarm`); beide Binaries benutzen dieselben zwei
Funktionen.

Ergebnis: `agentkit`, `agentkit --repl` und `agentkit --tui` können zur Laufzeit
Agenten-Schwärme erzeugen — auf Wunsch: `--swarm` (oder `"swarm": true` in `config.json`
bzw. im Profil) gibt das Tool dazu, ohne das ist es aus. Der Grund ist der Preis: Schema
und Erklärung des Tools gehen in jedem Modellaufruf mit, auch wenn nie ein Schwarm entsteht
(`swarm_enabled` in `src/lib.rs`). `--no-swarm` hebt die Config für einen Lauf auf. Im Demo-Modus (ohne
LLM-Zugang) gibt es keinen Coding-Agenten und damit auch kein `swarm`-Tool — dieselbe
Grenze gilt dort schon fürs `task`-Tool.

## Sharing skills with an MCP client

From the repository root, run `agentkit mcp-serve --expose-skills --skills agentkit_app/skills`
to let a client read the bundled Markdown files and request their instructions
as user prompts. Use `agentkit mcp-serve --help` for the server options and
`agentkit mcp-serve --help all` for all common options.
Only explicitly selected directories enter the catalog. The server skips
files it cannot verify and rejects prompt replies over 32 MiB. Restart it to
pick up changes. See the [MCP server guide](../agent_framework_rs/docs/USER_MANUAL.md#agentkit-selbst-als-mcp-server)
for the request format and the difference between sharing skills and exposing tools.

## Bauen, testen, installieren

```bash
cargo test  --manifest-path agentkit_app/Cargo.toml --no-default-features
cargo build --manifest-path agentkit_app/Cargo.toml --features "tui pdf ctxman tiktoken"
cargo install --path agentkit_app --bin agentkit --features "tui pdf ctxman tiktoken"
```

| Feature | Default | Wirkung |
|---|---|---|
| `openai` | **ja** | echter Azure/OpenAI-Pfad (an beide Bibliotheken durchgereicht) |
| `tui` | nein | `agentkit --tui` (zieht `ratatui`) |
| `pdf` | nein | `read_pdf`-Tool + `agentkit read-pdf` |
| `ctxman` | nein | Context-Management (`--ctx DIR`), an beide Bibliotheken durchgereicht |
| `tiktoken` | nein | provider-genaue Token-Zählung; impliziert `ctxman` |

Release-Binaries: `voll` = `tui pdf ctxman tiktoken`, `cli` = `pdf ctxman tiktoken`.

## Bewusste Abweichung vom agentkit-Release-Profil

`[profile.release]` setzt hier **kein** `panic = "abort"`. agentkit tut das (spart
~1 MB Binary), der Schwarm-Supervisor braucht aber Thread-Unwinding: er erkennt einen
Actor-Panic daran, dass `JoinHandle::join` ein `Err` liefert, und beendet dann *den
Schwarm* kontrolliert. Mit `abort` würde stattdessen der ganze Prozess sterben. Da das
Release-Profil vom gebauten Top-Level-Paket kommt, entscheidet dieses Crate — und
entscheidet sich für Unwinding.

## Wo die Logik liegt

| Thema | Ort |
|---|---|
| Agent-Loop, Tools, Skills, Sub-Agenten, MCP | `../agent_framework_rs/src/` |
| Pipe-Bausteine (Exit-Codes, `--format json`, stdin) | `agentkit::cli` |
| Coding-Agent-Aufbau (gemeinsam für CLI und TUI) | `agentkit::app::build_coding_agent` |
| Terminal-UI | `agentkit::tui` |
| Schwarm-Laufzeit und das `swarm`-Tool | `../agentkit_swarm/src/` |
| Argument-Parsing, CLI-Renderer, Verdrahtung | `src/bin/agentkit/` (Einstieg `main.rs`) |
| Installierbare Skills und Plugins (`agentkit skills\|plugins …`, Mitladen in beiden Binaries) | `src/packages.rs` |
| Das erste Skill-Paket (Release-Asset `agentkit-skills.json`) | `skills/` |
| The `coding` plugin (release asset `agentkit-plugins.json`; copies of the skills in `skills/`, switched on and off as a group) | `plugins/coding/` |
