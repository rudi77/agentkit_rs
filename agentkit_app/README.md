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
`agentkit_swarm::add_swarm_tool_with_preset` in die Registry des Haupt-Agenten registriert, bevor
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

`--swarm-spec FILE` prescribes a part of every swarm, for example the shape. The file is a JSON
object with the keys of the [`swarm` tool](../agentkit_swarm/README.md); it wins over the model
and switches the tool on. An unusable file ends the run at its start with exit code 3:

```json
{ "topologie": "baum" }
```

The built-in `discovery` and `review` swarms of `agentkit work` ignore the file.

Two keys in `config.json` limit the size: `"swarm_max_depth"` (default 2, at most 3) counts the
levels of a tree, `"swarm_max_agents"` (default 24) all agents one call may start over all
levels. A single swarm has at most 6 members in any case.

Two more keys limit the usage of every swarm the tool starts. Both are off by default:

```json
{ "swarm": true, "swarm_max_tokens": 200000, "swarm_max_model_calls": 40 }
```

The limits count the tokens (input plus output) and the model calls of all members of
one swarm. All four must be whole numbers above 0. With another value (also `null`), or when
`config.json` cannot be read, a run that registers the `swarm` tool stops at its start with
exit code 3, before session hooks and the copy of `--patch`. Runs without the tool (demo
mode, a `--tools` list without `swarm`, `agentkit work` commands that start no agent)
ignore the keys. The values are read once at startup. The built-in `discovery` and `review` swarms of
`agentkit work` use the budget of the work project instead (`agentkit work budget`). See
[Completion & Limits](../agentkit_swarm/README.md).

## Image prompts

Run `agentkit --image screenshot.png "Explain the error"` with a vision-capable
model. Repeat `--image` for more files. In the TUI use `/image PATH`, then
enter the prompt. ACP clients can send inline `image` blocks at the start
of a turn when the server advertises image support. Demo mode accepts
text only. See the
[image input guide](../agent_framework_rs/docs/USER_MANUAL.md#image-input)
for supported formats, limits and how attachments are handled.

## Sharing skills with an MCP client

From the repository root, run `agentkit mcp-serve --expose-skills --skills agentkit_app/skills`
to let a client read the bundled Markdown files and request their instructions
as user prompts. Use `agentkit mcp-serve --help` for the server options and
`agentkit mcp-serve --help all` for all common options.
Only explicitly selected directories enter the catalog. The server skips
files it cannot verify and rejects prompt replies over 32 MiB. Restart it to
pick up changes. See the [MCP server guide](../agent_framework_rs/docs/USER_MANUAL.md#agentkit-selbst-als-mcp-server)
for the request format and the difference between sharing skills and exposing tools.

## Model fallback

Set `OPENAI_FALLBACK_MODELS`, `ANTHROPIC_FALLBACK_MODELS` or
`AZURE_OPENAI_FALLBACK_DEPLOYMENTS` to an ordered, comma-separated list of
alternatives on the same provider. The CLI and TUI can switch on overload
only before the first chunk, including a usage report. Retries after context
compaction keep the selected model. The CLI and TUI replace control characters
in switch notices. In `agentkit work`, add `--steps` to see notices by item.
Jobs that switch skip the `--cache` write.
See the [user manual](../agent_framework_rs/docs/USER_MANUAL.md#3-llm-zugang-einrichten).

## Hooks

Use `--hooks FILE` or `~/.agentkit/hooks.json` to check prompts and tool calls or
receive session and answer notifications. `agentkit work` does not take `--hooks`: its
hooks, including the `work_notice` event for a run that needs a person, come from
`~/.agentkit/hooks.json` and the file in `AGENTKIT_HOOKS`. The same prompt policy applies in demo mode
and on cache hits. With `--patch` the session hooks run in the copy before the diff
is generated. See the [hooks reference](../agent_framework_rs/docs/USER_MANUAL.md#hooks)
for exit codes, variables and examples.

## Installing skills and plugins

`agentkit skills install NAME` and `agentkit plugins install NAME` fetch a package
from the latest stable release. Both named installs and `install --all` read the
release tag once from the redirect of the `releases/latest` page and use it for the
package and `SHA256SUMS`. An unexpected redirect ends the install. Only if the page
cannot be reached does agentkit ask the GitHub API, which limits requests per IP address.
They require the default `upgrade` feature and a matching checksum entry.
If verification fails, agentkit leaves existing installations untouched.
Local directories and JSON packages work offline without this feature.
See the [installation guide](../INSTALL.md#installing-skills-and-plugins) for examples.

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
| `web` | **yes** | built-in `web_fetch` tool; registered only when a run switches it on (`AGENTKIT_WEB_FETCH=1` or `"web_fetch": true` in config.json) |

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
| Own and plugin commands as slash commands in REPL and TUI (`/NAME args`; loading, precedence, warnings) | `src/bin/agentkit/verben.rs` (`prompt_commands`); shared rules in `agentkit::prompt_commands` |
| Das erste Skill-Paket (Release-Asset `agentkit-skills.json`) | `skills/` |
| The `coding` plugin (release asset `agentkit-plugins.json`; copies of the skills in `skills/`, switched on and off as a group) | `plugins/coding/` |
