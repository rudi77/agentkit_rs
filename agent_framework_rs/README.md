# agentkit (Rust)

Rust-Port des Python-`agentkit` (aus dem [fsod-Repo](https://github.com/rudi77/fsod),
`agent_framework/`) — **so strukturgleich wie möglich**, damit sich Rust und Python
direkt vergleichen lassen. Kernidee bleibt: **Ein Agent ist ein LLM in einer Schleife mit Tools.**

```text
solange das Modell ein Tool aufruft:
    Tool ausführen -> Ergebnis anhängen -> Modell erneut fragen
sonst:
    finale Antwort
```

## Was drin ist (1:1 zum Python-Original)

| Baustein | Datei | Python-Pendant |
|---|---|---|
| **Agentic Loop** | `src/agent.rs` | `agentkit/agent.py` — streamend, event-basiert; ReAct/Plan/Plain über `Strategy`; parallele Tool-Calls; Harness (max_steps, Retries, Fehlertoleranz, Compaction, Stop-Knopf) |
| **Tools** | `src/tools.rs` | `tools.py` — `ToolRegistry` (Schema explizit; Rust hat keine Laufzeit-Reflection) |
| **Coding-Tools** | `src/coding.rs` | `coding.py` — `CodingTools` mit Sandbox + Approval; `glob_files`/`grep` (read-only Suche), `READ_ONLY_TOOLS`-Teilmenge, `register(only)` |
| **Skills** | `src/skills.rs` | `skills.py` — `Skills` + `list_skills`/`read_skill`, progressive disclosure, `body_after_frontmatter` |
| **Planning** | `src/planning.rs` | `planning.py` — `Plan` + `update_plan` |
| **Rollen / task-Tool** | `src/roles.rs` | `roles.py` — `AgentRole`, `builtin_roles` (explorer/reviewer/tester/general), `add_task_tool`, `load_roles_from_dir` (Claude-Code-Stil) |
| **Events** | `src/events.rs` | `events.py` — `AgentEvent` + `EventBus` (mpsc-Kanäle) |
| **Memory** | `src/memory.rs` | `memory.py` — `ShortTermMemory` + `LongTermMemory` |
| **MCP** | `src/mcp.rs` | `mcp.py` — `MCPClient` (synchrone stdio-Session, ohne async-Runtime) |
| **LLM** | `src/llm.rs` | `llm.py` — `Llm`-Trait + `OpenAiLlm` (Azure/OpenAI über `ureq`) |
| **FakeLlm** | `src/testing.rs` | der `FakeLLM` aus den Python-Tests |

### Bewusste Unterschiede zu Python

- **Image prompts** (`src/images.rs`). The Python loop accepts a string task.
  Rust callers can load files with `PromptImages::add_file` and wrap a run
  with `Agent::with_prompt_images`. Only the provider request gets image
  blocks. The text history stays usable for context management, session
  files and traces without copying image data into them. If a provider
  rejects an image request, error events omit its response body because
  it may quote the attachment. ACP library users can opt in with
  `acp::serve_with_options` and `ServerOptions.images`. The original
  `serve` and `serve_netz` entry points remain text-only.

- **[Repository map](docs/USER_MANUAL.md#repository-map) (`repo_map`, Rust only).**
  Enable with `AGENTKIT_REPO_MAP=1` or call `CodingTools::with_repo_map(true)`
  before registering tools. This keeps the default tool list and its prompt
  cost unchanged. The environment setting also enables the map for members
  of the `discovery` and `review` work swarms.
  Ask for a directory overview or find declarations by name
  before reading their bodies. The tool shares the file walk, sandbox and size limit with
  `grep`. It uses the existing regex crate to keep the offline build free of
  native grammar dependencies. Only the patterns are cached. Each call reads
  the current files, so edits outside the agent are visible and no source
  index is written to disk. The outline is approximate and has no call graph
  or reference resolution.
- **`doc_ingest` — große Dokumente als Abschnitte (`src/documents.rs`).** Das Original
  kennt kein Pendant. Das Tool zerlegt ein PDF (Feature `pdf`), Markdown oder Text an
  den Überschriften deterministisch in Abschnitte von höchstens 12.000
  Zeichen und legt sie als Verzeichnis ab — eine Datei je Abschnitt mit dem Wortlaut der
  Quelle und der Fundstelle im Frontmatter, dazu `index.md`. Kein Modell fasst zusammen,
  kein Index, keine Embeddings: gelesen und gesucht wird mit `read_file` und `grep`. Das
  Layout ist ein OKF-Bundle, damit dieselben Werkzeuge wie für den Wissensgraphen darauf
  arbeiten. Siehe „Dokumente auswerten — `doc_ingest`".
- **Kein `add_subagent` (`subagents.py`).** Das Original registriert einen Sub-Agenten
  als Tool einer Registry; hier fehlt die Funktion, weil sie keinen Aufrufer hatte.
  Sub-Agenten laufen über das `task`-Tool und Rollen (`src/roles.rs`); ein Sub-Agent
  ist ein normaler `Agent` und wird über `Agent::run_as_subagent` ausgeführt.
- **Keine Komfort-Helfer `coding_tools` und `skills_tools`.** Sie registrierten
  `CodingTools` bzw. `Skills` in einer frischen `ToolRegistry`. Niemand rief sie auf:
  die Executable baut über `build_coding_agent`, Bibliotheksnutzer nehmen
  `CodingTools::register` und `Skills::register` direkt.
- **MCP resources** (`src/mcp/resource.rs`). The Python client supports tools only.
  The Rust client also lets agents discover and read resources on demand through
  one read-only tool, `mcp_resource`. This keeps documents out of the prompt until
  the model requests them.
- **MCP prompts** (`src/mcp.rs`). Only the Rust client exposes `list_prompts`
  and `get_prompt`. Callers decide which server messages to use. Fetching a
  prompt never adds instructions to a conversation.
- **Serving skills over MCP** (`src/mcp_server.rs`, Rust only).
  `mcp_server::serve_with_skills` accepts a tool registry and an optional
  `&Skills`. With a skill source, it snapshots Markdown resources and prompt
  templates at startup. It checks each open file against its selected root
  and skips files whose location it cannot verify. Before substituting
  arguments, it checks that the JSON reply fits the client's 32 MiB line
  limit. Existing callers of `serve` still offer tools only.
  The executable opts in with
  [`mcp-serve --expose-skills --skills DIR`](docs/USER_MANUAL.md#agentkit-selbst-als-mcp-server).
- **MCP-Kommandos unter Windows über `PATHEXT`** (`src/mcp.rs`). `"command": "npx"`
  startet dort `npx.cmd`: ein Name ohne Endung wird wie in der Shell über `PATH` und
  `PATHEXT` gesucht (nur `.com`, `.exe`, `.bat`, `.cmd`; ein `PATH` im `env`-Block des
  Servers geht vor). Ohne das hängt Windows nur `.exe` an, und eine `.mcp.json` im
  üblichen Format endet mit „program not found". Auf anderen Systemen ändert sich nichts.
- **`--agents` nimmt mehrere Verzeichnisse** (`;`-getrennt wie `--skills`, das später
  genannte gewinnt). So hängt die Executable die Rollen installierter Plugins an, ohne dass
  der Kern Plugins kennt (siehe „Skills und Plugins installieren").
- **`TurnContext`** lets a frontend prefix tasks and corrections with context
  while keeping the system prompt stable for caching. `run_with_strategy` passes
  the initial task to `Agent::turn_context`. The loop passes each correction
  to the same hook on delivery. The executable uses the original user text
  for graph evidence and recall. Frontends can also register slash commands
  such as `/graph` through `TuiCommand` and session cleanup through `TuiConfig::on_exit`.
- **Verwalteter Kontext folgt `/reset`, `/rewind` und `/fork`.**
  `Agent::reset_conversation` leert Spiegel UND ctxman-Kontext (vorher sah das Modell
  nach `/reset` weiter den ganzen Verlauf); `Agent::rewind_to_turn` baut den
  ctxman-Kontext aus dem gekürzten Spiegel neu auf, statt abzulehnen. Bleibt ein Render
  trotz Minor und Major GC über dem Budget, fragt der Schritt mit dem ungekürzten
  Verlauf weiter, statt mit „(keine Antwort)" zu enden — das Budget ist eine selbst
  gesetzte Grenze, nicht das Fenster des Modells. Im Strom steht dann das Ereignis
  `render_over_budget`.
- **Historie über eine Fassade (`src/agent/verlauf.rs`).** Das Original führt eine
  einzige Historie. Hier gibt es mit Feature `ctxman` zwei Senken — `memory` als Spiegel
  und den verwalteten Kontext —, und jedes Schreiben, das Rendern der Provider-Messages
  sowie Reset, Rewind, Übernahme, Verdichten und Speichern laufen über die borgende Sicht
  `Verlauf`, die beide zugleich bedient. Die `#[cfg(feature = "ctxman")]`-Weichen stehen
  damit dort statt im Loop; `Agent::memory` und `Agent::context` bleiben öffentlich.
- **Two seams for listening and closing.** `CodingTools::on_mcp_tool_result` reports the
  successful MCP tool results of one agent and its delegates to a listener. MCP tools join
  the registry after the frontend's tools and again on every toggle, so the registry is no
  place to listen. `McpHub::on_tool_result` does the same for the whole hub, but only for
  agents without a listener of their own. The ACP frontend calls `Agent::on_session_end`
  when the editor closes the connection; the core itself never calls it.
- **`FactListener` — Fakten des Kontext-Managements an einen zweiten Empfänger.**
  `ManagedContext::set_fact_listener` meldet jeden promoteten Fakt zusätzlich zur
  Fakten-Datei weiter. Der Kern weiß nicht, wohin (die Executable: in den Graphen).
- **Tool-Schemas explizit.** Python leitet das Schema per `@tool()` aus Typ-Hints
  + Docstring ab. Rust hat keine Laufzeit-Reflection — das Schema wird als
  `serde_json::Value` übergeben (`registry.add(...)`). `add_typed` deserialisiert
  die Argumente typsicher.
- **Events typisiert.** Statt `data: Any` eine `EventData`-Enum; die `type`-Strings
  (`"step"`, `"tool_call"`, …) sind identisch.
- **Streaming per Callback statt Generator.** `run_iter` (Python-Generator) wird zu
  `run_with_events(task, cancel, |ev| ...)`. Darauf bauen `run`, `run_cb` und
  `run_on_bus` auf.
- **Parallele Tools** über `std::thread::scope` (Python: `ThreadPoolExecutor`).
- **Synchronous MCP.** The Rust client uses a reader thread and a writer thread
  for line-delimited JSON-RPC over stdio. This lets callers enforce deadlines
  even when a server stops reading its input.
- **Größeres Tool-Output-Limit.** `ShortTermMemory`-`TRUNCATE_LIMIT` ist `16000`
  Zeichen statt der `2000` des Python-Originals — großzügig gewählt, damit der
  Coding-Agent ganze Dateien sowie `grep`-/`tree`-Ausgaben sieht, statt nach ~500
  Tokens abzubrechen.
- **PLAN-Event trägt strukturierte Daten.** Statt eines vorgerenderten Strings
  überträgt `EventData::Plan` die Schrittliste (`Vec<Step>`); das jeweilige Frontend
  rendert sie selbst (CLI mehrzeilig, TUI einzeilig) via `render_steps`.
- **Cancellation reaches into tool execution.** The Python original checks its
  `threading.Event` only between loop steps. Here the stop button also ends a RUNNING
  `run_shell`/`git` child with its whole process tree at once (`run_with_timeout` polls the
  cancel; details below, "Timeout and cancellation end the whole process tree") and skips
  the tool calls still outstanding with a soft `ERROR: abgebrochen.`, so every `tool_call`
  id keeps its result. The same holds for a cancellation in the middle of the stream: the
  text already streamed stays in the history, a tool call with cut-off arguments is dropped,
  a complete one that no longer ran gets `(abgebrochen — kein Ergebnis geliefert)`;
  otherwise the provider would reject every further request of the session with HTTP 400.
  Four places in the loop report the cancellation (before a step, mid-stream, while waiting
  for background sub-agents, before a tool call); only `Agent::abbrechen` builds the
  `cancelled` event and the sentinel `(abgebrochen)`. The three sentinels are constants in
  `src/agent.rs`; their values are a contract with frontends, agentkit-swarm and
  agentkit-work.
- **Kindprozesse von Tools und Hooks erben kein stdin; Windows bevorzugt `pwsh`.**
  `run_with_timeout` setzt stdin auf null — im ACP-/MCP-Server-Modus wäre es sonst die
  Protokoll-Pipe (PowerShell wartet dort nach `-Command` auf ein EOF, das nie kommt).
  Unter Windows nutzt `shell_command` `pwsh` (PowerShell 7), falls auf dem PATH, sonst
  `powershell`, jeweils mit `-NoProfile -NonInteractive`. Kein Python-Pendant.
- **Timeout and cancellation end the whole process tree, on Windows too.** On Unix the child's
  process group gets SIGKILL. On Windows a foreground command runs in the same kind of Job
  Object as a background shell (`src/child_process.rs`), so closing the job ends every
  descendant, including one whose parent already exited, and so does a forced exit of agentkit.
  A command that ends regularly releases its job first: a server it left running stays alive.
  If the job cannot be set up, `taskkill /T /F` ends the tree as before; when that fails, or when
  the command is still there two seconds after the kill (on every system), the tool result and a warning to the user say that processes may still be running. No
  dependency for either.
- **Suche überspringt mehr Ordner und ist abbrechbar.** Die Ignore-Liste von `glob_files`/`grep`
  enthält zusätzlich `target`, `.codegraph` und `.claude/worktrees` (Repo-Kopien paralleler
  Sessions; `.claude` selbst bleibt durchsuchbar) — ein `grep **/*` über GB an Build-Artefakten
  ließ ACP-Clients in ihre Leerlauf-Frist laufen. Außerdem prüfen Walk und `grep` den Stop-Knopf
  je Verzeichnis/Datei und enden mit `ERROR: abgebrochen.`; `agentkit acp` sendet für offene
  Tool-Aufrufe alle 30 s ein `tool_call_update` (`in_progress`) als Lebenszeichen.
- **Search honours `.gitignore`.** Inside a Git work tree, `glob_files` and `grep` skip what
  Git ignores (`.gitignore` at every level with negation, `.git/info/exclude`, the global
  excludes file). Git itself answers (`git check-ignore -q .`, then `git ls-files -z --cached
  --others --exclude-standard`, with the same hardening as the `git_*` tools), so there is no
  parser of our own and no new dependency. Tracked files stay visible even if a pattern
  matches them (Git semantics; ripgrep hides them). Nested repositories and submodules are
  listed by Git as one entry and searched unfiltered. Outside a work tree, without Git, on a
  Git error or timeout, for a listing too large for the output buffer, and for a search root
  that is ignored itself, the walk is unfiltered as before. Inherited `GIT_DIR`,
  `GIT_WORK_TREE` and the other repository-location variables are dropped for these Git
  calls, so the search root decides the repository. `include_ignored: true` turns the filter off for one call; the fixed ignore list
  (`.git`, `target`, `node_modules`, …) applies either way. Python's `glob_files` walks the
  whole tree.
- **Skills aus dem Claude-Code-Ökosystem lesbar** (`src/skills.rs`, `src/roles.rs`; kein
  Python-Pendant). Drei Zugeständnisse an Skill-Sammlungen, die für Claude Code geschrieben
  wurden — jedes behebt einen *stillen* Fehlschlag, keinen sichtbaren:
  - `parse_frontmatter` versteht **YAML-Block-Scalars** (`>`, `>-`, `>+`, `|`, `|-`, `|+`).
    Vorher las die einzeilige Variante bei `description: >-` den Wert als `">-"` und die
    Folgezeilen als eigene Schlüssel — der Skill-Index war damit unbrauchbar, ohne dass
    irgendwo ein Fehler entstand. Bewusst kein YAML-Crate: die Abhängigkeitsfreiheit des
    Kerns ist teurer als die paar Zeilen Faltlogik, und Frontmatter ist kein YAML-Dokument.
  - `read_skill` ersetzt **`${CLAUDE_SKILL_DIR}`** durch den absoluten Pfad des Skill-Ordners
    und **`$ARGUMENTS`** durch die (optionalen) Argumente des Aufrufs. Skills, die eigene
    Scripts mitbringen, sind sonst unbenutzbar — und auf Windows besonders tückisch, weil
    PowerShell `${…}` als *eigene* Variablensyntax zu Leerstring expandiert statt zu
    scheitern. Der eingesetzte Pfad nutzt Forward-Slashes, die beide `run_shell`-Shells
    akzeptieren.
  - `parse_tools_field` translates **Claude Code tool names** (`Read`, `Write`, `Edit`,
    `MultiEdit`, `Bash`, `Grep`, `Glob`, `LS`, `WebFetch`) to agentkit's names; `Task`,
    `TodoWrite`, `WebSearch`, `NotebookEdit` are dropped (`Task` because of the one-level
    invariant). `WebFetch` grants nothing by itself: the role gets `web_fetch` only in a run
    that switched the tool on, otherwise a warning names it and the role keeps its other
    tools. Without the translation no name matched and the role got an empty registry. A
    non-empty `tools:` field therefore never yields `None`: `None` would mean "all tools",
    and a selection that cannot be resolved must not *add* rights.
- **Mehrere Skill-Wurzelverzeichnisse.** `--skills` ist mehrfach angebbar, `Skills::new`
  nimmt eine mit `;` getrennte Liste (nicht `:` — das zerrisse `D:/pfad`); bei Namensgleichheit
  gewinnt das zuerst genannte Verzeichnis. Der `;`-String statt eines `Vec<String>` ist eine
  bewusste Entscheidung gegen Rippeln: `AppConfig::skills`, das TUI und die Profil-JSON tragen
  alle EINEN String, und ein typisierter Slice hätte vier Crates angefasst, ohne dass ein
  Nutzer davon etwas merkt.
- **Zusätzliche Arbeitsverzeichnisse** (`--add-dir DIR`, wiederholbar; im REPL und TUI zur
  Laufzeit `/add-dir <pfad>`, ohne Pfad die Liste; kein Python-Pendant). Ein Workspace war
  genau ein Ordner; wer an zwei nebeneinanderliegenden Projekten arbeitete, musste `-w` über
  den gemeinsamen Elternordner aufziehen. `CodingTools::add_dir` nimmt weitere Wurzeln auf,
  in denen gelesen UND geschrieben werden darf (das Gegenstück zu den nur-lesbaren
  `read_roots` unten). Die Liste ist ein geteiltes `RwLock` statt eines Builder-Werts, weil
  sie zur Laufzeit wächst: `register()` klont das Struct in jede Tool-Closure, Sub-Agenten
  und Schwarm-Mitglieder halten eigene Klone — eine Freigabe mitten in der Sitzung muss bei
  allen ankommen. `safe()` prüft den AUFGELÖSTEN Pfad gegen Workspace und Zusatzverzeichnisse
  (derselbe `unter_wurzel`-Test samt Symlink-Prüfung); neben dem absoluten Pfad gilt deshalb
  auch `../nachbar/x`. Relative Pfade lösen weiter nur gegen den Workspace auf, und
  `run_shell` startet weiter dort. Aufgenommen wird nur ein existierendes Verzeichnis
  (kanonisiert) — ein leerer Pfad, der Präfix von allem wäre, kann so nicht in die Liste
  geraten. Freigeben kann nur der Mensch (Flag oder Slash-Befehl), ein Tool dafür gibt es
  nicht. Das Modell erfährt die Verzeichnisse über die `TurnContext`-Naht vor jedem Auftrag
  (`add_dir_turn_context`), nicht über den System-Prompt: der bleibt byte-gleich, und nach
  `/reset` oder einer Verdichtung ist die Ansage nicht verloren. Die Liste gilt für den
  laufenden Prozess — dauerhaft wird sie über einen benannten Workspace (nächster Punkt).
  `agentkit work` und `--patch` kennen sie nicht.
- **Benannte Workspaces** (`src/workspaces.rs`; `/workspace save NAME`, `--ws NAME`,
  `agentkit workspace [list | show NAME | delete NAME]`; kein Python-Pendant). Ein Workspace
  aus mehreren Ordnern müsste sonst bei jedem Start neu zusammengetippt werden. Gespeichert
  wird eine Datei je Name, `<config_dir>/workspaces/<name>.json`, mit `name`, `root` (der
  Ordner, den sonst `-w` nennt) und `dirs` (die Zusatzverzeichnisse) — benutzerweit statt
  im Projekt, weil der Name von überall aus gelten soll und ein Workspace mehrere Projekte
  umfasst. `--ws NAME` setzt beim Start den Ordner und stellt die gespeicherten Verzeichnisse
  vor die per `--add-dir` genannten; fehlt der Name oder der Ordner, bricht der Start ab
  (Exit 3), statt in einem leeren Ordner zu arbeiten. Eine Sitzung mit Namen (geladen oder
  per `/workspace save`) führt ihren Eintrag bei jedem `/add-dir` nach; ein `--add-dir`
  beim Start gilt dagegen nur für diesen Lauf. Geladen wird nur beim Start, nicht mitten in
  der Sitzung: am Workspace-Ordner hängen Sandbox, Sitzungsdatei und Gedächtnis. Der Name
  wird zum Dateinamen und darf deshalb nur aus Buchstaben, Ziffern, `-`, `_` und `.`
  bestehen. Die Logik von `/add-dir` und `/workspace` liegt in diesem Modul und liefert
  Zeilen zurück — REPL und TUI zeigen sie nur an.
- **Nur-lesbare Zusatz-Wurzeln der Sandbox** (`--allow-read DIR`, wiederholbar; kein
  Python-Pendant). Bisher prüfte `CodingTools::safe()` jeden Pfad gegen GENAU EINE Wurzel und
  wurde von lesenden wie schreibenden Werkzeugen benutzt. Skills aus fremden Sammlungen
  verweisen aber auf eigene Referenzdateien außerhalb des Workspace, und der einzige Ausweg
  war, `-w` über einen gemeinsamen Elternordner aufzuziehen — was die **Schreib**-Sandbox
  unnötig weit macht. Jetzt trennt `safe_read()` (Workspace + `read_roots`) von `safe_write()`
  (nur Workspace); `in_read_root()` ist der EINE Ort, der über die Zugehörigkeit entscheidet,
  und `unter_wurzel()` wendet die Einzel-Wurzel-Prüfung inklusive `real_ancestor`-Symlink-Test
  auf Workspace und Lese-Wurzeln identisch an. Es entscheidet der REALE Ort: Symlinks, die
  im Workspace bleiben, funktionieren; ein Link nach außen wird abgelehnt (auch ein
  hängender, an dessen Ziel `write_file` sonst eine Datei anlegte), und die Meldung nennt,
  wohin er führt. Ein Workspace, der selbst über einen Link erreichbar ist (`/tmp` unter
  macOS), nimmt absolute Pfade in beiden Schreibweisen an. Relative Pfade lösen weiterhin ausschließlich
  gegen den Workspace auf (sonst wäre `read_file("README.md")` mehrdeutig). Das ist keine neue
  Angriffsfläche: `run_shell` war nie pfadbeschränkt, eine Shell konnte diese Dateien immer
  schon lesen.
  Ein **leerer** Wurzel-Eintrag wird verworfen, und zwar in `with_read_roots` statt nur beim
  Aufrufer: ein `Path` ohne Komponenten ist Präfix von *jedem* Pfad, ein einziger leerer
  Eintrag (Tippfehler in einer Profil-Datei, leere Variable in einem Skript) hätte die
  Lese-Sandbox vollständig aufgehoben. Aus demselben Grund fällt ein leerer **Workspace** auf
  `"."` zurück — `agentkit -w` ohne Wert am Zeilenende machte sonst das ganze Dateisystem
  les- und schreibbar.
  Nebenbei behoben: `safe()` lehnte unter Windows **absolute** Pfade *innerhalb* des Workspace
  ab, weil `canonicalize()` dem Workspace-Feld das Präfix `\\?\` gab, ein vom Modell
  übergebenes `D:\…` es aber nie trägt — `starts_with` schlug fehl. `kanonisch()` entfernt das
  Präfix an allen drei Stellen.
- **`run_shell`-Timeout nennt seinen Ausweg.** Die Meldung war `ERROR: Timeout nach 120s.` —
  eine Sackgasse, das Modell probierte dasselbe Kommando erneut. Sie nennt jetzt
  `--shell-timeout`, dieselbe Linie wie der MCP-Kaltstart-Hinweis.
- **MCP-Fristen per Umgebung.** `AGENTKIT_MCP_HANDSHAKE_TIMEOUT` und
  `AGENTKIT_MCP_CALL_TIMEOUT` (Sekunden) überschreiben die Defaults 15 s / 120 s. Anlass: ein
  per `uv run`/`npx -y` gestarteter Server löst beim ERSTEN Start Abhängigkeiten auf und
  überschreitet die 15 s deutlich — er erschien dann als „nicht verbunden", obwohl warm
  derselbe Server in Sekundenbruchteilen antwortet. Die Timeout-Meldung des Handshakes nennt
  seitdem den Kaltstart und den Ausweg.
- **Benutzer-Config `~/.agentkit/config.json`** (`src/config.rs`, kein Python-Pendant).
  Die Rust-Variante wird als Executable *installiert* und läuft damit außerhalb des
  Projektverzeichnisses, wo keine `.env` liegt. Kein zweites Config-System: die Datei
  wird auf dieselben `AZURE_OPENAI_*`-Variablen abgebildet und setzt nur, was noch nicht
  gesetzt ist — echte Umgebung > `.env` > User-Config. Die `.env` gehört zum Projekt und
  darf deshalb zweierlei nicht (`load_dotenv` in `src/app.rs`): Variablen setzen, die
  Programme starten oder Rückfragen abschalten (`AGENTKIT_HOOKS`/`_ALLOW`/`_HOME`, `PATH`,
  `LD_PRELOAD`, `BASH_ENV`, … — sie werden mit Hinweis übersprungen; likewise variables that
  move the user configuration of Git or another tool, e.g. `XDG_CONFIG_HOME`, and a value that
  switches `AGENTKIT_SANDBOX` or `AGENTKIT_SANDBOX_NO_TCP` off), und dem Key aus der
  User-Config einen fremden Endpunkt unterschieben (kommt nur der Endpunkt aus der `.env`,
  wird der Config-Key nur für `localhost` ergänzt).
- **Scriptbare interaktive Session (`--repl`) + mehrzeilige TUI-Eingabe.** Über die Python-Vorlage
  hinaus erzwingt `--repl` die interaktive Session auch bei gepiptem stdin (Kommandos und
  Folge-Antworten von stdin — für Automatisierung/Tests), und das TUI-Eingabefeld ist mehrzeilig
  (Alt-Enter fügt eine Zeile ein). **Human-in-the-Loop braucht kein Sonderwerkzeug:** der Agent
  stellt eine Rückfrage, indem er seinen Zug beendet; die nächste Eingabe beantwortet sie, und er
  macht mit vollem Gesprächsverlauf weiter. Motiviert vom interaktiven Accounts-Payable-Orchestrator
  (siehe unten).
- **Echte Ausführungs-Strategie `plan_execute`** (`src/strategy.rs`, kein Python-Pendant —
  dort ist Strategie NUR ein System-Prompt-Preamble). `-s plan_execute` (CLI, REPL, TUI;
  im Profil `"strategy": "plan_execute"` + optionales `strategy_params`-Objekt) schaltet
  einen Treiber UM die unveränderte Loop-Primitive: eine Plan-Phase (JSON-Schrittliste,
  bei Parse-Fehler stiller Rückfall auf den Direktlauf), je Schritt ein voller
  ReAct-Durchlauf mit eigenem Schritt-Budget, optional eine kurze Erledigt-Prüfung mit
  begrenzter Nacharbeit (`reflect`, `max_rework_per_step`) — und begrenzter **Umplanung**
  (`max_replans`, Default 2): erweist sich der Plan als nicht zielführend, ersetzt der
  Treiber die VERBLEIBENDEN Schritte. Zwei Auslöser: die Erledigt-Prüfung darf statt
  ERLEDIGT/NACHARBEIT mit „NEUER PLAN: [JSON-Array]" antworten (kostenlos — die Prüfung
  läuft ohnehin), und nach einem gescheiterten Schritt (Budget erschöpft/keine Antwort)
  fragt der Treiber einmal nach („WEITER" oder neues JSON-Array der Restschritte).
  Entspricht pytaskforce'
  `plan_and_react`; `Agent::drive` und die bisherigen Strategien bleiben unangetastet,
  die Phasen erscheinen als `source`-getaggte Event-Ströme („plan", „schritt 1/3",
  „umplanung 1/2", …) und der Treiber schließt mit genau einem FINAL/DONE ohne `source` ab.
  Mit `--verify` gelten dessen Einwürfe nur in den Schritt- und Nacharbeits-Läufen; Plan,
  Reflexion, Umplanung und Abschluss antworten nur und laufen ohne sie — sonst zählte ein
  „NACHARBEIT" nach dem Einwurf still als ERLEDIGT.
- **Modus PLAN** (`RunStrategy::Planning` in `src/strategy.rs`, `SessionMode` in
  `src/app.rs`, kein Python-Pendant). Neben den Freigabe-Modi *nachfragen* und *auto*
  gibt es einen dritten Sitzungs-Modus: TUI `Shift-Tab` (reihum nachfragen → auto →
  plan), REPL `/mode plan`, beim Start `--mode plan`. Ein Auftrag erzeugt dann NUR einen
  Plan (Ansatz, Constraints, Regeln, Schritte mit `depends_on`, als DAG validiert). Das ist
  eine harte Grenze, keine Prompt-Bitte: der Planungslauf sieht ausschließlich Tools,
  die sich als `ToolEffect::ReadOnly` deklarieren — undeklarierte (auch `task`) und
  `update_plan` fallen für diesen Lauf weg. Danach fragt das Frontend: `1` umsetzen mit
  Freigabe *auto*, `2` umsetzen mit *nachfragen*, `3` verwerfen, jeder andere Text ist eine
  Anmerkung und führt zu einem überarbeiteten Plan. Die Umsetzung ist ein normaler Auftrag
  mit dem Plan als Vorgabe (`planned_task`) und der Sitzungs-Strategie — mit
  `-s plan_execute` also der Phasen-Treiber. Über ACP (Zed & Co.) meldet `session/new` die
  drei Modi, der Editor wechselt per `session/set_mode`; nach dem Plan fragt der Agent per
  `session/request_permission` (ja automatisch / ja mit Rückfrage / weiter planen) und
  meldet seinen eigenen Moduswechsel als `current_mode_update`. Headless (`--mode plan -p …`) gibt nur den
  Plan auf stdout aus. agentkit-work lehnt `--strategy planning` ab: ein Item, das nur
  plant, käme nie zu `work_submit`.
- **Zeileneditor im REPL** (`repl_editor` in `agentkit_app`, kein Python-Pendant). Das
  nackte `read_line` wich `rustyline` — Pfeiltasten-History über Sitzungen hinweg,
  Ctrl-R-Rückwärtssuche, readline-Kürzel, mehrzeilige Eingaben (`\` am Zeilenende oder
  offener ```-Block) und Tab-Vervollständigung für Slash-Befehle und `@pfad`.
  **Die einzige neue Fremdabhängigkeit** dieses Bereichs, und bewusst eine etablierte
  statt einer eigenen Terminal-Zustandsmaschine (CODING_GUIDELINES: Einfachheit zuerst).
  `rustyline 17`, nicht 18: 18 verlangt `unicode-width ^0.2.2`, ratatui 0.29 pinnt
  `=0.2.0` — die Versionen ließen sich nicht gemeinsam auflösen. Sie liegt in
  `agentkit_app`, nicht im Kern: der Agent-Kern bleibt frei davon. Zwei Rückfallpfade
  bleiben ohne Editor: gepipter stdin (`--repl` im Skript) liest wie bisher zeilenweise
  bis EOF, damit Pipes sich nicht anders verhalten, und ein Terminal, auf dem der Editor
  nicht startet, fällt mit Hinweis auf denselben schlichten Loop zurück.
- **Freigabe-Regeln pro Programm + `/permissions`** (`Permissions` in `agentkit_app`,
  kein Python-Pendant). Die `run_shell`-Rückfrage kennt neben Ja/Nein zwei Wege, sie sich
  zu merken: **„[i]mmer erlauben"**, das sich das *erste Wort* des Befehls nur für die
  Sitzung merkt (`cargo test` freigeben heißt danach jedes `cargo`, nicht jedes beliebige
  Kommando; bei einer Kette wie `cd x && cargo build` die ersten Wörter aller
  Teilbefehle), und **„[d]auerhaft"**, das denselben Eintrag zusätzlich in die `allow`-Liste
  von `~/.agentkit/config.json` schreibt (Env-Quelle niedrigster Priorität, abgebildet auf
  `AGENTKIT_ALLOW` — siehe `agent_framework_rs/src/config.rs`) und damit auch in
  künftigen Läufen inkl. One-Shot **und im TUI** gilt; `/permissions allow <programm>`
  geht denselben Weg.
  `/permissions` zeigt die Liste (Config-Einträge markiert mit `(config.json)`),
  `/permissions reset` leert die Sitzungsregeln. Eine Kette (`;`, `&&`, `||`, `|`, `&`,
  Zeilenumbruch) läuft nur ohne Rückfrage, wenn JEDER Teilbefehl freigegeben ist, ein
  Befehl mit Kommandosubstitution (`$(…)`, Backticks, `<(…)`) oder (außer unter Windows) escapetem Operator (`\;`) nie, on Windows (PowerShell) also none with `(` or `{` — dieselbe Regel gilt
  in CLI, TUI, ACP und für `allow:` in `AGENTS.md` (`ohne_rueckfrage` in `src/config.rs`).
  Ein Blanko-„alles erlauben" bleibt
  bewusst `-y` und wird nicht gespeichert — nur einzelne Programme lassen sich dauerhaft
  freigeben, das bleibt eine bewusste, sichtbare Entscheidung (Startmeldung `» Ohne
  Rückfrage (config.json): …`). Bewusst auch **kein** Gate für `write_file`/`edit_file`:
  dafür gibt es `/undo` (siehe unten), und eine Rückfrage pro Datei machte den Agenten
  unbenutzbar.
- **Benachrichtigung `--notify`** (`notify` in `agentkit_app`, kein Python-Pendant).
  Terminal-Bell plus OSC-9-Notification, wenn ein Lauf länger als `NOTIFY_AFTER` (20 s)
  gedauert hat oder eine Shell-Freigabe wartet — man kann weg-alt-tabben, ohne den
  Abschluss zu verpassen. Nur auf Verlangen (`--notify`) und nur interaktiv: eine
  Pipeline, die still laufen soll, darf nicht piepen. Über Escape-Sequenzen statt
  `notify-send`/PowerShell-Toast, damit kein Prozess gestartet wird und der statische
  musl-Build nichts dazulernt.
- **Kontext-Anzeige `/context` in TUI und REPL** (`context_report` in `src/app.rs`, kein
  Python-Pendant; die Zahlenformatierung `fmt_tokens`/`fmt_pct`/`fmt_count` teilen sich
  beide Frontends). Zeigt die Belegung des Agenten-Kontexts als farbiges Raster plus
  Legende mit Tokens pro Abschnitt (System-Prompt, Tool-Schemas, Nachrichten, …),
  Summe und Budget — ohne ctxman per Zeichen/4-Heuristik über die `ShortTermMemory`,
  mit ctxman aus den Segment-Statistiken (`ManagedContext::segment_stats`).
- **Verlaufs-Export `/export`** (`ShortTermMemory::to_markdown` in `src/app.rs`, kein
  Python-Pendant). Rendert den Gesprächsverlauf als Markdown — nach Zügen gegliedert,
  mit Tool-Aufrufen, Argumenten und Ergebnissen. Zwei Detailgrade an EINEM Schalter:
  ins Terminal gekürzt (ein Coding-Verlauf mit Ergebnissen bis `TRUNCATE_LIMIT` würde
  die Sitzung sonst zuschütten), in eine Datei vollständig. `--json` schreibt
  stattdessen die rohen Messages — dasselbe Format wie `--session`, also wieder ladbar.
- **Verlaufs-Branching `/rewind` und `/fork`** (`ShortTermMemory::turn_starts`/`rewind_to_turn`,
  kein Python-Pendant). Der Verlauf lässt sich vor einem Zug abschneiden, um ihn anders zu
  stellen; `/fork` sichert den bisherigen Ast vorher als Session-Datei, die sich mit
  `--session` weiterführen lässt. Grenze: mit `--ctx` rendert ctxman die Provider-Messages
  und `memory` ist nur ein Spiegel — ein Schnitt im Spiegel nähme dem Modell nichts weg,
  träfe aber eine mitlaufende `--session`-Datei dauerhaft vom echten Kontext ab. ctxman hat
  keine Kürzungs-API, also **lehnt** `Agent::rewind_to_turn` mit verwaltetem Kontext ab
  (`RewindOutcome::ContextManaged`), statt halb auszuführen; der Weg dorthin ist ein
  Neustart mit gekürzter Session-Datei und frischem `--ctx` (siehe nächster Punkt).
- **`Agent::adopt_history` spielt `--session` in einen frischen `--ctx` ein.** Ein
  geladener Verlauf landete bisher nur im Spiegel `memory`; der verwaltete Kontext blieb
  leer, das Modell begann trotz angezeigter Historie bei null. `adopt_history` setzt
  beides zusammen (`ManagedContext::replay`). A context resumed from a snapshot is left
  alone only if the snapshot mirrors exactly the loaded history; otherwise it is rebuilt
  from the session file.
- **Checkpoints + `/undo` für Datei-Änderungen** (`CodingTools::store_checkpoint`/`undo_last`,
  kein Python-Pendant). Vor jedem `write_file`/`edit_file` wird der vorherige Zustand
  gesichert; `/undo` nimmt die jüngste Änderung zurück (neu angelegte Datei löschen,
  überschriebene wiederherstellen), `/undo alle` alles. Der Stapel ist Arc-geteilt, also
  schreiben auch Sub-Agenten und Schwarm-Mitglieder hinein. Ein abgelehnter `edit_file`
  erzeugt KEINEN Eintrag. Grenzen werden benannt statt geraten: Dateien über 1 MB und
  binäre bleiben ungesichert, und `run_shell`-Folgen kennt agentkit nicht. Der Stapel ist
  gedeckelt (50 Einträge bzw. 8 MB, `trim_checkpoints`) — ohne Deckel hielte ein
  `-p`-Lauf mit hunderten Schreibvorgängen jede Vorversion bis zum Prozessende im
  Speicher, und dort ist `/undo` nicht einmal erreichbar. Zwei Grenzen, weil die
  Byte-Grenze wenige große Dateien bremst und die Anzahl-Grenze viele kleine.
- **Persistent `/undo` checkpoints, opt-in** (`CodingTools::persist_checkpoints`,
  `src/coding/checkpoint_store.rs`, no Python counterpart; decided on #88). With
  `"persist_undo": true` in `config.json` and a session, REPL and TUI also keep the undo
  stack in `<config_dir>/checkpoints/<project>/<session file name>/` (owner-only on unix,
  refused inside the workspace or an added directory), one JSON file per entry, written
  via temp file + rename. `binding.json` records workspace and session (another
  workspace's directory is not loaded; purge and orphan sweep find directories by it),
  an OS file lock (`File::try_lock`) keeps a second process out. Each entry stores a
  length + FNV-1a fingerprint of the file after the edit; files `post_tool` hooks rework afterwards are
  recorded again, whichever tool the hook belongs to (coding, MCP or graph tool). `/undo` of a stored entry
  refuses when the file changed since and removes the entry only after the restore
  worked. In memory nothing of that applies, the behaviour is unchanged. The in-memory
  stack stays the authority: the store follows its pushes, pops and trims, so the limits
  above hold on disk too. Broken files are skipped with a warning. `agentkit checkpoints
  purge [--all]` deletes them; the entries are copies of edited files, `.env` included.
- **Projekt-Instruktionen `AGENTS.md` + `/init`** (`load_project_instructions` in
  `src/app.rs`, kein Python-Pendant). Gelesen werden `~/.agentkit/AGENTS.md` (deine
  persönlichen) und `<workspace>/AGENTS.md` (die des Projekts, gewinnt); der Prosateil
  wird beim Bau an den eingebauten System-Prompt angehängt — nicht bei eigenem
  `--system`, der ersetzt den ganzen Prompt. Ein optionales Frontmatter (`deny:`/
  `allow:`) trägt **Leitplanken** für `run_shell`: `deny` lehnt ab, bevor der
  Freigabe-Callback gefragt wird, und ist deshalb auch mit `-y` nicht aufhebbar; als
  Werkzeug-Erklärung überleben die Leitplanken — anders als der Prosateil — ein eigenes
  `--system`. Der Standardname löst das frühere `AGENTKIT.md` ab: der Schutz der
  Benchmark-Vergleichbarkeit hängt jetzt an `--no-project-instructions` (schaltet beides
  ab, die Pipeline setzt es fest) statt an einem exotischen Dateinamen. Der Start meldet
  jede geladene Datei mit Pfad und Größe. **`allow:` aus der PROJEKT-Datei gilt erst nach
  einmaliger Bestätigung** (`klaere_projekt_allow`, #57): die Datei gehört zum Repository —
  auch zu einem fremden — und der Agent kann sie selbst schreiben. REPL, One-shot am
  Terminal und TUI fragen beim Start einmal (Einträge vollständig, Vorgabe Nein); Ja wird
  in `~/.agentkit/config.json` gemerkt (`trusted_project_allow`: Hash aus Workspace-Pfad
  und Liste), eine geänderte Liste oder ein anderer Workspace fragt neu. Ein Nein gilt nur
  für den Lauf. Ohne Terminal (`-p`, Pipe, `--format`, `--each`, `mcp-serve`, `acp`, Work)
  wird nie gefragt: eine unbestätigte Liste bleibt unwirksam, eine Hinweiszeile nennt den
  Weg (`agentkit config trust` im Projektverzeichnis). `deny:` gilt immer sofort, `allow:`
  aus `~/.agentkit/AGENTS.md` wie bisher, und mit `-y` entfällt die Frage.
- **Nested `AGENTS.md`** (`src/coding/nested_instructions.rs`, issue #277, no Python
  counterpart). An `AGENTS.md` in a subdirectory of the workspace is not read at start: a
  monorepo can carry many, and most never matter for the task. When `read_file`,
  `list_files`, `read_pdf` or `doc_ingest` first reach a path below such a directory, its
  body is appended to that tool result once, outermost directory first, with a header that
  names the file and says it takes precedence over the `AGENTS.md` of every enclosing
  directory. `write_file` and `edit_file` check before they run: with an unseen file on the
  way the call is not executed and fails with the instructions as its message, so the rules
  arrive before the first change in that directory. `grep` and `glob_files` do not load it
  (one call covers a whole tree). Only `AGENTS.md` counts, never `CLAUDE.md`; directories
  that the search tools skip (`node_modules`, `target`, `.git`, …) are skipped here too, and
  so are `--add-dir`/`--allow-read` roots. The file is read with the checks of `read_file`
  (inside the workspace after resolving symlinks, a regular file, at most 8 MiB). Same trust
  as the workspace file's prose, so the same switches: off with `--no-project-instructions`
  and under an own `--system`. The front matter of a nested file is ignored; guardrails come
  only from the files loaded at start, so a file found mid-run cannot change the shell
  policy or skip the `allow` confirmation. Each file shows at most 4,000 characters, one
  note at most 8,000, and a result that would fit uncut into `TRUNCATE_LIMIT` keeps fitting;
  a file that does not fit comes with the next call that reaches it. "Once" means once per
  conversation of one agent (registry): a sub-agent has its own context and gets the note
  again, and `/reset`, in the TUI also `/clear`, a rewind or a compaction by the agent
  (`ToolRegistry::on_context_reset`)
  shows it again. When ctxman externalizes, evicts or compacts single results on its own, only
  the directories whose note came with those results are shown again (issue #379). The agent
  remembers which call carried which note (`tools::track_carrier`); the text of a result never
  decides. A full `read_file` of the `AGENTS.md` itself is a carrier too. A directory
  counts as seen from the next model step on: several writes of one response into a new
  directory are all refused (issue #421). Per directory and user turn, writes are refused in
  at most one model step: if the note is needed again later in the turn, the write runs and
  the note comes with its result, so a small context cannot block it. Graph evidence
  (`agentkit_graph`) attributes only the file content to the file read, never the appended
  note (`without_nested_instructions`). `AGENTKIT_NESTED_INSTRUCTIONS=0` (or
  `false`/`off`/`no`, also via the `env` block of `config.json`) turns it off — an
  environment variable for the same reason as `AGENTKIT_BACKGROUND_SHELLS`.
- **Markdown-Auszeichnung im REPL** (`MarkdownStream` in `agentkit_app`, kein
  Python-Pendant). Zeichnet die gestreamte Antwort zeilenweise aus (Überschriften,
  Aufzählungen, `**fett**`, `` `code` ``, Code-Fences) — zeilenweise, weil ein
  Block-Renderer erst am Ende rendern könnte und der gestreamte Rohtext dann doppelt
  dastünde. Greift NUR im interaktiven REPL: bei gepipter Ausgabe und mit `-p` bleibt
  stdout unverfälscht (Unix-Filter-Kontrakt). Der TUI-Renderer bleibt getrennt — er
  erzeugt ratatui-`Line`s und ließe sich nur über eine Abstraktion teilen, die zwei
  sehr verschiedene Ausgabemodelle über einen Kamm schert.
- **Modellwahl `--model NAME` + `/model`** (kein Python-Pendant). `config.json` kann
  unter `models` benannte Modelle führen (`"gross": {"provider": "anthropic", "model":
  "claude-opus-5"}`); `--model gross` wählt Anbieter und Modell des Eintrags, jeder
  andere Name bleibt der rohe Modellname. Abgebildet wird beides auf dieselbe Variable,
  aus der agentkit ohnehin liest (`OPENAI_MODEL`/`AZURE_OPENAI_DEPLOYMENT`/
  `ANTHROPIC_MODEL`), also kein zweites Konzept; die Zugangsdaten bleiben die des
  Anbieter-Abschnitts. `/model NAME` wechselt im REPL und im TUI zur Laufzeit: das LLM
  steckt beim Bau auch in den Sub-Agenten (`task`), im Schwarm-Werkzeug und in der
  Kontext-Verdichtung, deshalb halten alle dieselbe Hülle (`SwitchLlm`, `src/llm.rs`),
  und der Wechsel tauscht deren Ziel — sonst liefen die übrigen still auf dem alten
  Modell weiter. Im Demo-Modus wird nicht umgeschaltet (der Demo-Agent hat nur die
  Demo-Werkzeuge).
- **Input during a run** (Rust only). In the TUI, press **F4** to send a correction
  to the current run. **Enter** queues a separate task for later. The TUI starts
  those tasks in order without overwriting an unfinished draft. `/undo`,
  `/rewind` and `/fork` only work between turns. The REPL waits for the current
  run to finish. In ACP, another text prompt for the same session joins
  the active run. Send images only at the start of a new turn. An overlapping
  `session/prompt` containing an image returns `-32602`.
  A `user_message_chunk` marks each delivered correction.
  Each accepted request gets its own reply with the shared stop reason or
  error. A worker panic ends that session and requires a new `session/new`.
  Switching into or out of Plan does not replace a running worker's tools.
  While the selected mode and the worker disagree on planning, F4 keeps
  the draft and ACP rejects overlapping prompts with `-32602`.
  Library callers can clone `agent.run_handle()` before moving the agent to a
  worker and call `handle.inject_user_message(text)` during a run. The queue
  holds up to 64 pending messages. The loop appends each as a user message in
  arrival order before the next model step, after the whole tool batch, and
  emits a structured `user_message` event with the original text. Automatic
  history compaction keeps the entire new batch for that step. A correction during a
  tool-free answer triggers another step within the existing budget. It can
  also wake the parent while background work continues. Delegated agents have
  independent queues. The last step closes input before calling the model.
  A zero-step run never opens input. Cancellation and errors discard
  undelivered messages, including the rest of a batch.
- **Aufgeräumtes TUI: kompakter Verlauf, Agenten-Feld, Start im Hintergrund** (`App::apply_event`,
  `App::draw_aktiv`, `Startup` in `src/tui.rs`, kein Python-Pendant). Das TUI führt zwei
  Verläufe parallel: den kompakten (Vorgabe — Gespräch, je Tool-Aufruf des Haupt-Agenten EINE
  Zeile, die beim Ergebnis über die `call_id` fortgeschrieben wird; der Plan nur bei
  inhaltlicher Änderung ganz, sonst als Fortschrittszeile) und den ausführlichen (alles wie
  bisher). `Ctrl-O`/`F3` schaltet um — auch rückwirkend, deshalb zwei Puffer statt eines
  Schalters für Künftiges. Events fremder Agenten (nicht-leere `source`: Sub-Agenten,
  Schwarm-Mitglieder, `plan_execute`-Phasen) stehen kompakt nicht im Verlauf, sondern als je
  eine Zeile im Agenten-Feld über der Eingabe (Schritt, Tool-Zahl, Dauer, letzte Aktion); ihr
  `done` hinterlässt eine Abschlusszeile, die Titelzeile nennt „Agent + N Sub-Agenten".
  Agent und MCP-Hub entstehen in einem eigenen Thread, die Oberfläche steht sofort; Eingaben
  bis dahin laufen über dieselbe Warteschlange wie das Type-ahead. Zusätzlich verbindet
  `McpHub::connect` die Server parallel (ein Thread je Handshake) — das gilt für alle
  Frontends: die Startzeit bestimmt der langsamste Server, nicht die Summe. Und AltGr-Zeichen
  (`\`, `@`, `{` — die Windows-Konsole meldet AltGr als Ctrl+Alt) gelten als Text, getippt wie
  eingefügt (`ist_altgr_zeichen`); vorher verschluckte sie der Ctrl-Kürzel-Zweig.
- **Kompaktierung auf Kommando `/compact`** (`Agent::compact_now`, kein Python-Pendant).
  Verdichtet sofort, statt zu warten, bis das Token-Budget (bzw. mit `--ctx` die
  Watermark) erreicht ist — nützlich vor einem großen Schritt. Ein Hinweis lenkt die
  Zusammenfassung (`ShortTermMemory::compact_with_hint`); mit `--ctx` läuft stattdessen
  ctxmans voller GC, der keinen Hinweis-Eingang hat — der Befehl sagt das dann auch.
  Die Anzeige „vorher → nachher" kommt aus `context_report`, nicht aus `memory`, sonst
  meldete sie mit ctxman stur unveränderte Zahlen.
- **Automatisch verwaltete Sitzungen** (`src/sessions.rs`, kein Python-Pendant). Eine
  REPL-Sitzung am Terminal schreibt ihren Verlauf ohne Flag nach
  `<config_dir>/sessions/<projekt>/<UTC-Zeitstempel>.json`; `--continue` setzt die jüngste
  fort (also with a task on the command line), `--resume` lässt aus der Liste wählen, `/sessions` zeigt sie. Bewusst **keine**
  Index-Datei: Titel, Zug-Zahl und Alter kommen aus der Datei selbst (mtime + erste
  User-Nachricht) — ein zweiter, parallel zu pflegender Index wäre nur eine weitere
  Fehlerquelle. Das Format ist dasselbe wie `--session` und `/export --json`, die Dateien
  sind also austauschbar. **Skripte legen nichts an**: weder `-p` noch `--repl` mit
  gepiptem stdin (die Benchmark-Pipeline ruft agentkit tausendfach auf). Aufgeräumt wird
  nicht automatisch — der Verlauf soll nicht hinter dem Rücken verschwinden.
- **Read-only git tools** (`git_status`, `git_diff`, `git_log`, `git_show` in `src/coding/git.rs`,
  no Python counterpart). Bound to the workspace, no approval (only reading subcommands,
  structured arguments instead of shell strings; refs/paths that look like options are
  refused). Because they run without asking, the repository's own configuration cannot
  choose a program Git starts, no remote is contacted (an object only a remote has is an
  error), and Git changes no content in the repository. `GIT_CONFIG`, `GIT_CONFIG_GLOBAL` and
  `GIT_CONFIG_SYSTEM` are ignored, and so is `XDG_CONFIG_HOME` (Windows: also `APPDATA`) if it
  is relative or leads into the workspace. With `--sandbox` they have the same
  write limit as `run_shell`. Consequences: content filters defined in the repository's
  configuration are off, those in the user's stay on; changes inside a submodule show only
  with `dir` set to it; a file whose timestamp alone changed may appear in `git_diff`
  without content; bare repositories are refused. The user's and system's Git configuration
  is trusted. Needs Git 2.26, older versions get an error. `write_file`/`edit_file` do not
  write below `.git/`. Inherited `GIT_DIR`,
  `GIT_WORK_TREE` and the other repository-location variables (an agent started from a Git
  hook) are dropped, so they report on the repository the workspace belongs to; if the
  workspace is a folder inside a larger repository, that includes changes outside the
  folder. `git_command` does the same for the other Git calls of the crates. Part of `READ_ONLY_TOOLS`, so
  the `reviewer`/`explorer` roles see diffs and history without `run_shell` approvals. Basis
  of the PR review example (`examples/pr_review`).
- **Invalid UTF-8** (`src/coding.rs`). Unlike Python's lossy reads, `read_file`
  (including line ranges) and `edit_file` both return a soft `ERROR:` for invalid
  UTF-8. This prevents a read and rewrite from silently replacing original bytes.
- **`read_file` shows images** (`src/images.rs`). The Python original reads only text.
  The result in the history is one line with path, type and size; the image itself exists
  only in the requests of the current run (the latest four, 5 MiB each). It travels in a
  user message behind the tool results, because Chat Completions takes only text in a
  tool result. If the model refuses it, a line that says so takes its place. Images count
  neither for `--max-context` nor for the context estimate until the provider reports the
  tokens.
- **`edit_file`/`read_file` beyond the original** (`src/coding.rs`). `edit_file`
  also finds an `old` containing `\n` in a CRLF file, inserts `new` with the file's line
  endings and writes atomically (temp file + `rename`, permissions and, where allowed, the owner
  kept; on Unix a file with a second hard link, a mounted one or one in a read-only directory is written in place). The optional
  `replace_all` argument replaces every occurrence of `old` instead of failing on a
  repeated one (an empty `old` is rejected then). `read_file` knows `von`/`bis` (`bis`
  alone = the first lines); the "already read" hint applies per range read.
- **Eingeschränkte Rollen bekommen nur lesende MCP-Tools** (`src/roles.rs`). Eine Rolle
  mit Tool-Auswahl (`explorer`, `reviewer`, `tester`, Custom-Rollen mit `tools:`) erhält
  MCP-Tools nach der Regel von `--dry-run`: ausgeschlossen ist, was der Server als
  schreibend deklariert oder — ohne Deklaration — was `is_likely_destructive` am Namen
  erkennt. `general` und Rollen ohne `tools:` bekommen weiter alle. Ein unbekannter
  `subagent_type` ist ein weicher Fehler mit der Liste der gültigen Typen, kein stiller
  `general`. Frontmatter wird auch hinter einem UTF-8-BOM oder Leerzeilen erkannt.
- **Verification with `--verify`** (`AgentBuilder::verify_before_final`, Rust only).
  After `write_file` or `edit_file` the agent asks for a check before finishing.
  A successful test command via `run_shell` counts. A directory listing does
  not. The agent can repeat the reminder up to three times in total, never on
  the last step. Verification is off by default.
  To use other tools, import `agentkit::tools::VerificationRole` and call
  `tools.declare_verification("apply_patch", VerificationRole::Write)` or
  `tools.declare_verification("lint", VerificationRole::Check)`. Dedicated checks
  should return a nonempty result on success and report failure with `Err`,
  `ERROR:` or a nonzero `exit=` status. Use `Shell` for a tool with the same
  command and result format as `run_shell`, or `Ignore` to remove a built-in role.
  In a batch using a custom write, check or shell role, a check counts only
  if it runs sequentially after the last write. With built-in roles alone,
  the original behavior applies and a successful test in the same batch
  counts regardless of order. Dry-run placeholders never count as checks.
  These settings do not change dry-run permissions.
- **Delegation als Default statt Selbst-Lesen** (kein Python-Pendant), auf zwei Ebenen:
  1. Der Coding-Prompt ist keine Konstante mehr, sondern `coding::coding_system(delegierend)`.
     Mit vorhandenem `task`-Tool ersetzt die delegierende Orientierungsregel die alte
     („verschaffe dir zuerst mit list_files/glob_files/grep/read_file einen Überblick"),
     statt sie nur zu ergänzen. Der Grund ist gemessen: mit beiden Absätzen im Prompt hat
     ein Modell die frühere, konkretere Anweisung befolgt — `list_files`, `glob_files`,
     `grep`, dann vier `read_file` auf einmal — und den Delegations-Hinweis weiter unten
     ignoriert. Ein „das gilt vorrangig" hinten schlägt eine Anweisung vorn nicht; der
     Widerspruch muss weg, nicht überstimmt werden.
  2. `DELEGATE_NUDGE` als Rückfalllinie: liest der Orchestrator in EINEM Lauf vier oder
     mehr Dateien selbst, wirft der Loop einmalig eine User-Nachricht ein, die auf einen
     `explorer`-Sub-Agenten verweist — dasselbe Muster wie `VERIFY_NUDGE`, weil
     Instruktionstreue modellabhängig ist, ein Mechanismus aber nicht. Nur aktiv, wenn die
     Registry ein `task`-Tool hat; Sub-Agenten und Schwarm-Mitglieder haben es nie und
     sehen den Einwurf deshalb auch nie.
  Der Zweck ist Kontext-Hygiene: was ein Sub-Agent liest, bleibt in SEINEM Kontext, und
  nur seine finale Antwort kommt zurück. Der Preis ist ehrlich zu nennen — in Summe mehr
  Tokens und mehr parallele Anfragen; auf einem knapp bemessenen Deployment steigt dadurch
  der Rate-Limit-Druck.
- **Distinct sub-agent sources.** Python labels each helper with its role and the
  first 24 characters of its normalized prompt. Rust keeps the first such label
  on an event bus and numbers collisions (e.g. `explorer:[2]Read only`). This keeps
  context snapshots and token counts separate in traces for both synchronous and
  background tasks. The number is independent of the background job ID.
- **Hintergrund-Sub-Agenten** (`task` mit `run_in_background: true`, `src/background.rs`,
  kein Python-Pendant). Der Aufruf kehrt sofort mit einer ID zurück (`bg-1`, …), der
  Sub-Agent läuft in einem eigenen Thread, und sein Ergebnis landet in einer Mailbox des
  Orchestrator-Laufs (im `RunHandle`) — dasselbe Muster wie ein Actor im Schwarm
  (`agentkit_swarm`), aber ohne dessen Code: der Kern darf den Schwarm nicht kennen. Der
  Loop holt Ergebnisse an zwei Stellen ab: an jeder Schrittgrenze (dann kommen sie, während
  der Orchestrator noch anderes tut) und **blockierend**, wenn das Modell seinen Zug ohne
  Tool-Aufruf beendet, solange noch Hintergrund-Arbeit offen ist. „Warten" ist also kein
  eigenes Werkzeug, sondern einfach Zugende — das Modell entscheidet über Abhängigkeiten,
  der Harness hält den Lauf am Leben. Jedes Ergebnis kommt als User-Nachricht
  `[Hintergrund] Sub-Agent bg-N (rolle) ist fertig …` und setzt die Prüfpflicht von
  `--verify` neu (der Sub-Agent kann nach dem letzten Check geschrieben haben). Das Warten
  prüft den Stop-Knopf im 100-ms-Takt wie der Schwarm-Actor; ein panickender Sub-Agent
  meldet trotzdem ein Ergebnis, statt den Orchestrator ewig warten zu lassen. Die Mailbox
  gilt pro Lauf: ein Sub-Agent, der einen abgebrochenen Lauf überlebt, schreibt in die
  verworfene. Endet der Zug im letzten erlaubten Schritt, während noch etwas läuft, ist die
  Zwischenmeldung keine Antwort — der Lauf liefert `(max_steps erreicht)`. Und endet ein Lauf
  ohne seine Hintergrund-Agenten (Abbruch, Budget, Modellfehler), hält `drive` sie über
  einen eigenen Stop-Knopf der Mailbox an, damit sie nach dem gemeldeten Ende nicht weiter
  im geteilten Workspace schreiben. Ohne `run_in_background` ist `task` unverändert synchron. Jedes Einspielen
  erscheint zusätzlich als Ereignis `background_result` (`EventData::BackgroundResult`
  mit ID, Rolle und Ergebnis, unter der `source` des Orchestrators): CLI und TUI zeigen
  eine eigene Zeile, ACP meldet es als sofort fertigen Eintrag unter der Hintergrund-ID,
  und agentkit-viz führt es in der Zeitleiste und im rekonstruierten Kontext.
- **ctxman auch für HELFER, ohne Persistenz** (kein Python-Pendant). Mit `--ctx` bekommt
  nicht nur der Haupt-Agent einen verwalteten Kontext, sondern auch jeder Sub-Agent
  (`task`) und jedes Schwarm-Mitglied — über `ManagedContext::ephemeral`: Blobs im
  Speicher, kein Snapshot, keine Fact-Promotion. Ein Helfer lebt einen Auftrag lang und
  resumt nie; ein Snapshot wäre reine Schreiblast, und ein GEMEINSAMES `state_dir` wäre
  ein Korrektheitsfehler (parallele Helfer überschrieben sich `snapshot.json`). Was
  bleibt, ist das Einzige, was zählt: Watermark-GC und verlustfreie Externalisierung
  großer Tool-Ergebnisse — genau das, was die Anfragen klein hält. Motiviert davon, dass
  die Arbeit, die den Kontext aufbläht, überwiegend in den Helfern passiert: in einem
  gemessenen Lauf lasen drei Sub-Agenten 61 Dateien, während der Orchestrator drei las.
  Das Budget je Helfer ist ein Drittel von `--ctx-budget` (mindestens 8000).
- **Exponentieller Backoff bei Stream-Retries, aber `Retry-After` gewinnt.** Die 3 Retries
  beim Stream-Aufbau warten `retry_backoff_ms` (Default 500 ms, verdoppelt pro Versuch)
  statt sofort zu hämmern — gegen Rate-Limits (429) und kurze Netz-Aussetzer; der
  ureq-Pfad meldet dazu HTTP-Status, `Retry-After` und Body-Anfang statt nur "status code".
  Nennt der Provider ein `Retry-After`, bestimmt **dieses** die Wartezeit (`retry_after_ms`
  in `src/agent.rs`), gedeckelt auf 60 s; ein längeres Fenster bricht sofort mit dem Fehler
  ab, statt zwei weitere Anfragen gegen dasselbe Limit zu schicken. Ohne das war der Retry
  gegen echte Rate-Limits wirkungslos: Azure nennt typischerweise 30 s, der Backoff kam auf
  0 + 500 ms + 1 s und verbrannte alle drei Versuche im selben Fenster — der Lauf endete
  mit `"(keine Antwort)"`. Für den Schwarm (`../agentkit_swarm`) wiegt das doppelt: N
  Mitglieder teilen sich eine Deployment-Quota, und ein 429 im Mitglieds-Turn ist dort ein
  Fehler-Sentinel, nach dem das Mitglied verstummt. Die Wartezeit wird aus dem Fehlertext
  gelesen — ein String-Vertrag statt eines Fehler-Enums, das durch jede `Llm`-Implementierung
  müsste; `agent::tests::retry_after_wird_geparst` pinnt ihn. `retry_backoff_ms = 0` heißt
  weiterhin "gar nicht warten" (Tests). Der Stop-Knopf greift auch während des Wartens.
  It also ends a model call while the provider is still silent, before the answer
  starts or between two chunks (`src/agent/open_stream.rs`).
  Ein HTTP-4xx außer 408/429 (falscher Key, unbekanntes Modell, zu großer Kontext) wird
  gar nicht wiederholt — er wäre beim nächsten Versuch derselbe; erkannt am `HTTP <code>`
  am Anfang des Fehlertexts (`agent::wiederholbar`, derselbe String-Vertrag).
  The one exception is a context overflow (HTTP 400/413, or an error event in the stream
  before the first text, naming `context_length_exceeded`,
  "maximum context length", "context window" or "prompt is too long";
  `agent::ist_kontext_ueberlauf`): the loop compacts the history once, ignoring the
  `COMPACT_PAUSE` and the budget check, and asks again. If the model still refuses, the
  results of the last step are shortened to the token budget for one more try. If that does
  not help either, the run ends with `"(keine Antwort)"` as before. Not with ctxman,
  whose GC owns the history size. Stored `tool_calls.arguments` are capped as well:
  string values over `TRUNCATE_LIMIT` characters are cut in the history copy only
  (`memory::kuerze_tool_call`). If the serialized arguments still exceed twice that
  limit, the history keeps a JSON object with a `truncated_arguments` excerpt.
  The tool still receives the full arguments.
- **Connect errors can be retried longer, opt-in.** A failing connection (no HTTP answer,
  error text starts with `Netzwerkfehler`, e.g. after a VPN switch) used up the three
  attempts in about 65 s and ended the run. With `AgentBuilder::connect_retry_budget` (CLI
  and TUI: `AGENTKIT_CONNECT_RETRY=<seconds>`) such errors no longer count against the three
  attempts: they are retried with a gap that doubles from `retry_backoff_ms` up to 30 s,
  until the budget since the first failure is used up; then the run ends as before
  (`"(keine Antwort)"`, exit 2). Provider replies keep their own three attempts, and
  `retry_backoff_ms = 0` still means "never wait". Every pause publishes a `structured`
  event with `kind` `connect_retry` (`events::CONNECT_RETRY`; no new event type, the
  `type` strings stay a contract) that the CLI prints as a `[WAIT]` line on stderr and the TUI
  as a note line. Deliberately off by default: a long wait changes how CI and benchmark runs
  behave on an outage. Streams that break mid-answer keep their separate, short retry
  (`MAX_STREAM_ABRISSE`). Sub-agents and swarm members do not get the budget.
- **Non-streaming `complete()` retries too** (OpenAI path and `AnthropicLlm`). Compaction,
  fact extraction and graph consolidation each make one blocking `complete()` call. It now
  follows the stream path's rules (`agent::retry_request_to`): at most three attempts, only
  errors `agent::wiederholbar` accepts, `Retry-After` over the doubled 500 ms backoff, the
  model's rate-limit gate before every attempt and again after every pause, and a
  `Retry-After` it receives closes the gate for all agents on that model. No stop button and no connect
  budget: the callers block anyway. One attempt can contain more than one HTTP request,
  because a provider's own fallbacks run inside it (OpenAI path: after a matching 400,
  the request is repeated without reasoning or over the Responses API). A failed budget
  compaction followed by a context overflow triggers the emergency compaction, whose
  summary call has its own three attempts. An error inside a 200 body is final; unlike a
  stream that breaks mid-answer, which the loop retries (`MAX_STREAM_ABRISSE`).
- **Harness für lange Läufe** (kein Python-Pendant). Mehrere Stellen, an denen ein langer
  Lauf vorher still Genauigkeit verlor oder komplett scheiterte:
  1. *Kompaktierung* (`ShortTermMemory::compact_keeping_task`). Eine frühere Notiz geht
     in den Digest und damit in die neue Zusammenfassung ein; vorher fiel sie bei der
     zweiten Kompaktierung ersatzlos weg. Scheitert der Zusammenfassungs-Call, bleibt
     der Verlauf unverändert; vorher ersetzte eine leere Notiz alles. Der Digest enthält
     die Tool-Aufrufe (Name + Argumente); vorher sah die Zusammenfassung nicht, welche
     Dateien geschrieben wurden. Der Auftrag des laufenden Laufs bleibt wörtlich
     erhalten. So do all results of the last step: the model has not seen them yet.
     Die Zusammenfassung ist gegliedert (Ziel, geänderte Dateien,
     Erkenntnisse, Fehlversuche, Plan, Offenes) statt „3-5 Stichpunkte". Ausgelöst wird
     auch dann, wenn die vom Provider **gemessene** Prompt-Größe (abzüglich der
     Tool-Schemas) das Budget überschreitet — Zeichen/4 unterschätzt Code deutlich.
     Nach einem Versuch (auch einem gescheiterten) pausiert die automatische
     Kompaktierung, bis acht neue Nachrichten dazugekommen sind (`COMPACT_PAUSE`):
     liegen schon die behaltenen Nachrichten über dem Budget, lief sie sonst in jedem
     Schritt (gemessen 7 Zusammenfassungs-Calls in 9 Schritten, jetzt 2).
  2. *Kürzung an der Mitte* (`memory::kuerze_mitte`). Tool-Ergebnisse behalten Anfang
     und Ende. `run_shell` teilt den Platz zwischen STDOUT und STDERR auf, STDERR
     bekommt bis zur Hälfte; vorher schnitt es still bei 16000 Zeichen ab, und bei langer
     Ausgabe fiel STDERR mitsamt dem Fehler komplett weg.
  3. *Abgeschnittene Antworten* (`Chunk::truncated`, aus `finish_reason: "length"` bzw.
     `stop_reason: "max_tokens"` or `"model_context_window_exceeded"`). Ein Tool-Aufruf mit unvollständigen Argumenten wird
     nicht ausgeführt, sondern bekommt `ABGESCHNITTENER_AUFRUF` als weiches Ergebnis;
     kaputtes JSON ohne Abschneiden bekommt den Parser-Fehler. Vorher wurde beides still
     zu `{}`. Eine abgeschnittene Antwort ohne Tool-Aufruf wird einmal nachgefordert
     (`ABGESCHNITTEN_NUDGE`).
  4. *Abriss mitten im Stream* wird bis zu zweimal wiederholt (`MAX_STREAM_ABRISSE`,
     gefahrlos, weil im Schritt noch kein Tool lief); vorher endete der Lauf sofort mit
     `"(keine Antwort)"`. Bereits gestreamte Text-Deltas erscheinen im Frontend dann
     doppelt — die Antwort im Verlauf nicht. Scheitert der Schritt endgültig, bleibt
     der zuletzt gestreamte Text als Assistant-Nachricht im Verlauf (die nächste
     Eingabe kann daran anknüpfen); das Ergebnis des Laufs bleibt `"(keine Antwort)"`.
     Der OpenAI-Pfad meldet dabei zwei Fälle als Fehler, die vorher als leeres Delta
     durchgingen: ein `{"error": …}`-Payload mitten im Stream (wird wie ein Abriss
     wiederholt) und `finish_reason: "content_filter"` (wird wie eine Ablehnung NICHT
     wiederholt; Meldung „Der Inhaltsfilter des Anbieters hat die Antwort
     abgeschnitten", Exit 2). `data:`-Zeilen gelten auch ohne Leerzeichen.
     Alle drei HTTP-Adapter (Chat Completions, Responses API, Anthropic) teilen
     eine SSE-Schleife (`llm::sse_event_stream`); ein `data:`-Payload, der kein
     JSON oder nicht von der erwarteten Form ist, bricht den Stream ab (Meldung
     mit Ereignistyp, nie mit Inhalt; wird wie ein Abriss wiederholt) statt
     still übersprungen zu werden. Ein leerer `data:`-Payload gilt als Keep-Alive. Ein
     Lesefehler beendet jetzt auch im Chat-Pfad den Stream (vorher las der
     Chat-Pfad danach weiter).
  5. *Repetition reminder* (`WIEDERHOLUNG_NUDGE`). The agent tracks each tool name
     and argument combination separately. Three identical results for the same call
     trigger a reminder at most once per run, even if other calls occur in between.
     A changed result starts a new count for that call at one.
- **Session-Persistenz (`--session FILE`).** Der Verlauf wird nach jedem Auftrag als JSON
  gespeichert und beim Start geladen — Resume über Prozessgrenzen für One-shot-Ketten,
  REPL und TUI (`ShortTermMemory::save`/`load`). Geschrieben wird atomar (Temp-Datei +
  `rename`, ebenso die `allow`-Liste der `config.json`), damit ein Abbruch mitten im
  Schreiben keine halbe Datei hinterlässt; `load` schließt offene Tool-Aufrufe einer
  früher kaputt gespeicherten Sitzung.
- **REPL and TUI share their slash commands** (`src/slash.rs`, no Python counterpart):
  `/undo`, `/rewind`, `/fork`, `/compact`, `/export`, `/init`, `/mode`, `/model`, `/add-dir`
  and `/workspace` decide and act in one place and return lines with a tone; each frontend
  picks the colors. An unknown `/` input in the TUI goes to the model as a normal question,
  because a `/` at the start of a line is often just a path. A session is loaded with
  `Agent::adopt_history`, so that a fresh `--ctx` gets the history too.
- **The TUI gets a finished agent** (`tui::run(cfg, build)`, `src/tui/mod.rs`, no Python
  counterpart). `TuiConfig` holds only what the UI needs; `agentkit_app` builds the agent
  exactly as for the REPL, so an option is wired once. The build runs on a background thread
  and may not write to the terminal: its messages arrive as `Startup::notes`.
  `--continue`/`--resume` work here too: the choice runs before `ratatui::init()`, while the
  terminal is still normal. Only the *chosen* file counts: unlike the REPL, the TUI creates
  no session without a flag (`chosen_session` instead of `resolve_session`), else a short
  look into the TUI would silently write files.
- **agentkit als MCP-Server und als ACP-Agent** (`src/mcp_server.rs`, `src/acp.rs`,
  `agentkit mcp-serve` / `agentkit acp`, kein Python-Pendant). Zwei weitere Frontends —
  wie CLI und TUI nur Konsumenten des Event-Busses, der Agent-Kern bleibt unberührt.
  `mcp_server` stellt eine beliebige `ToolRegistry` über stdio bereit (synchron, eine
  Anfrage nach der anderen; `serve_with_cancel` also listens for a cancellation while a call
  runs, the tool reads it from `mcp_server::current_cancel`); welche Tools, entscheidet die Executable (Standard: ein
  `agentkit`-Tool, das einen Auftrag an einen frischen Coding-Agenten delegiert). `acp`
  braucht dagegen Threads: während ein Auftrag läuft, muss es weiter auf `session/cancel`
  und die Antwort zur eigenen Freigabe-Frage (`session/request_permission`) hören — ein
  Lese-Thread verteilt die Zeilen, jeder Auftrag läuft auf einem eigenen Thread wie der
  Worker der CLI. Keine async-Runtime. `acp::serve` nimmt beliebige `BufRead`/`Write`;
  darauf setzt die Executable ACP über TCP (`agentkit acp --listen` / `--connect`,
  `agentkit_app/src/acp_netz.rs`): eine Vorspann-Zeile mit Token vor dem Protokoll, danach
  dieselben Nachrichten wie über stdio. Der Server ruft `acp::serve_netz`, das laufende
  Aufträge am Ende der Verbindung abbricht — über stdio endet mit dem Editor auch der
  Agent, ein Server liefe sonst unbeaufsichtigt weiter. Kein TLS (keine neue Abhängigkeit);
  gedacht für Loopback, Tunnel oder VPN.
  `acp::serve_sessions` takes a factory that names a history file per session. The server
  writes it after each turn and offers `session/load`. The executable puts it among the
  session files of the project, so ctxman state and graph scope resume with it as in the
  REPL. `ServerOptions::permission_timeout` replaces the five minutes for an approval.
  `Agent::turn_token_limit` stops a turn that uses more tokens (stop reason `max_tokens`).
- **Declared tool effects** (`ToolEffect`, `ToolRegistry::declare` in `src/tools.rs`, Rust only).
  `dry_run_blocking` uses each tool's declared effect and falls back to its name
  (`is_likely_destructive`) only when no effect is declared. This lets `update_plan`
  run under `--dry-run` despite its name. Coding tools in `READ_ONLY_TOOLS` and the
  optional `repo_map` are read-only. Classifying `repo_map` separately keeps the
  `read_only` role preset unchanged. MCP tools use the server's `readOnlyHint`
  and `destructiveHint` annotations.
- **Hooks around tools, prompts and sessions** (`src/hooks.rs`, no Python counterpart).
  Shell commands come from `~/.agentkit/hooks.json` or `--hooks FILE` (`AGENTKIT_HOOKS`).
  They run without approval, so agentkit never discovers them in a repository.
  Exit 2 blocks a `pre_tool` call or adds feedback to a `post_tool` result.
  A `pre_tool` call whose arguments do not fit into an environment variable is refused.
  Each registry keeps its workspace hooks for MCP tools, including those registered by
  sub-agents and swarm members or added after a toggle. Graph tools use the same hooks.
  The CLI and TUI also install hooks in demo mode.
  `strategy::run_user_turn` checks `user_prompt` before a live or cached answer.
  A rejection or interrupted check keeps the prompt out of the conversation and the
  persistent REPL history. Only a completed answer triggers `stop`. The work executor
  clears `Agent::hooks` because work items have no user turns.
  The executable runs `session_start` and `session_end` in the session workspace
  (the temporary copy with `--patch`). These events and `stop` only notify.
  `work_notice` reports on stdin that a run of `agentkit work` needs a person.
  See the [hooks reference](docs/USER_MANUAL.md#hooks) for the event variables.
- **LSP diagnostics after edits** (`src/lsp.rs`, opt-in, no Python counterpart, #273).
  Configure [language servers](docs/USER_MANUAL.md#language-server-diagnostics-lsp)
  under `lsp` in the user config or use `CodingTools::with_lsp` in library code.
  After a successful `write_file` or `edit_file`, the result includes up to 20 errors
  and warnings published for that file. A timeout or server failure leaves the edit
  intact. The synchronous client uses LSP framing over stdio and supports full and
  incremental document sync, optional save notifications and push diagnostics.
  Clones share a lazy process per language. Queueing counts against the
  diagnostic deadline. After the first sync of a file, results must carry
  the matching document version. Switching files closes the prior document
  so imports reflect changes on disk. A process guard also stops workers
  left behind after shutdown or forced exit.
  Use an absolute user configuration path. Language servers and any project
  code they run are outside the shell sandbox: even with `--sandbox` they can
  write anywhere, even with `--sandbox-no-tcp` they can use TCP.
- **Background shells** (`src/coding/shells.rs`, opt-in, no Python counterpart). With
  `AGENTKIT_BACKGROUND_SHELLS=1` the coding tools add `shell_start` (a long-running command such
  as a dev server or watcher; returns `shell-N` at once), `shell_output` (running or exit code,
  plus only the output since the last call) and `shell_stop` (kills the whole process tree).
  `shell_start` goes through the same guardrails, protected paths and approval as `run_shell`.
  Off by default so the tool list the model sees stays unchanged; switched by an environment
  variable instead of a flag for the same reason as `AGENTKIT_HOOKS`: every build path reads
  it, and the CLI help and completions stay as they are. Each tool set keeps up to 8 shells.
  Starting another evicts the oldest finished shell and its unread output. If all 8 are
  running, stop one first. Shell IDs are never reused within a tool set.
  The table is shared by all clones of `CodingTools` (a sub-agent can poll its parent's
  server), except in a working copy of a swarm member, whose shells end with the swarm; when the last clone is dropped, still-running shells are killed. A hard
  `process::exit` (second Ctrl-C, `--timeout` watchdog) skips that, so each shell's tree is
  also tied to a lifeline (`src/child_process.rs`) that the operating system closes
  on any exit: a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` on Windows (it also
  catches grandchildren whose parent already exited, which `taskkill /T` misses); on Unix a
  guard process that starts first, leads the process group the shell joins, ignores catchable
  signals and kills the group once agentkit's end of a socket pair closes. `shell_stop` cuts
  the lifeline (the entry stays, with its output), and so does dropping an entry (eviction,
  last clone), so a shell that exited but left `server &` running takes it along. Limits: on
  Unix a descendant that leaves the process group (`setsid`) escapes, and a SIGKILL to the
  group (`kill -KILL 0`) takes the guard with it; on Windows a forced exit in the moment
  between `CreateProcess` and `AssignProcessToJobObject` leaves a suspended shell that ran no
  code (closing that window needs a hand-written `CreateProcess` with
  `PROC_THREAD_ATTRIBUTE_JOB_LIST`). Hooks and `--dry-run`
  treat the three tools like any other coding tool.
- **Built-in `web_fetch`** (`src/coding/web.rs`, feature `web`, opt-in, no Python counterpart,
  #270). With `AGENTKIT_WEB_FETCH=1` (or `"web_fetch": true` in config.json; a project `.env`
  cannot set it) the coding tools add `web_fetch`: one GET of a public `http://`/`https://`
  URL, returned as text. It goes through the guardrails and the approval like `run_shell`, as
  the command `web_fetch <url>` (shell separators and `$<>` percent-encoded, so the approval
  path sees one command with the program `web_fetch`; a callback learns the asking tool and the
  plain URL from `ApprovalRequest::for_command`, which ACP uses to show a fetch instead of a
  shell command; a shell program of the same name has the rule name `shell:web_fetch`, also in
  the guardrail `allow`, so allowing one never allows the other), and is declared destructive, so
  `--dry-run` blocks it and read-only roles do not get it. SSRF guard: a custom ureq resolver
  drops every non-public address (loopback, private, link-local incl. cloud metadata, CGN,
  multicast, documentation and benchmark nets, IPv6 outside `2000::/3`, `2001::/23`,
  IPv4-mapped/compatible, NAT64, 6to4 forms); ureq connects only to what it returns, also for
  literal IPs, so DNS rebinding is refused before a connection. Redirects are followed by
  `web_fetch`, not by ureq: each target is checked again (ureq would send `user:pw@` of a
  target as Basic auth), only targets on the approved host are followed (at most 5), and a
  redirect to another host is returned to the model as a note. No proxy from the environment
  (it would bypass the resolver), no cookies, no credentials. Limits: connect 10 s, 30 s for
  the whole fetch incl. redirects and body, 35 s overall wait (ureq has no DNS deadline; the
  stop button ends the wait), 2 MB body after gzip decoding, text cut so the result fits
  `TRUNCATE_LIMIT` (the agent loop would otherwise cut its middle). Control characters are
  removed. Shown are only `text/*`, JSON and XML (incl. `+json`/`+xml`); other types give one
  line with the size.
  HTML becomes text through a small hand-written converter (`src/coding/web/html.rs`: drops
  script/style bodies, block elements become lines, links keep their target, common character
  references decoded); `html2text` would add 15 crates. Every result starts with a line that
  marks it as untrusted external content. Non-UTF-8 bodies are decoded lossily.
- **Write sandbox for shell commands** (`src/sandbox.rs`, feature `sandbox`, opt-in with
  `--sandbox` or `AGENTKIT_SANDBOX=1`, Linux only, no Python counterpart, #87). Landlock lets
  the `run_shell` and background-shell children (and the git children of the read-only
  tools) write only beneath the workspace, the
  `--add-dir` directories, a private temp directory (`TMPDIR`, mode 0700, one per process) and
  `/dev/null`; reading stays unrestricted, so does the network without the switch below, and ABI 3 does not handle mode, owner,
  timestamps or extended attributes. Each root is opened once (`O_PATH | O_NOFOLLOW`) when it
  becomes known and that handle is reused, so swapping a root for a link later changes nothing;
  the private temp directory is removed at exit (`atexit`). The rules are built in the parent and
  applied between fork and exec (`pre_exec`), so agentkit itself stays
  unrestricted and every grandchild inherits them. Landlock ABI 3 (Linux 6.2) is a hard
  requirement: below it truncation outside the workspace would still be possible. Requested but
  not enforceable fails twice: `agentkit` stops at start (exit 3), and each shell command fails
  instead of running unsandboxed. Switched by an environment variable like `AGENTKIT_HOOKS`, so
  sub-agents, swarm members and work items get it without a new `CodingAgentConfig` field.
  The `work` verification commands get the same limit (`sandbox::restrict_command`, writable:
  the item's workspace). Hooks, the TUI `!` command and MCP servers are not sandboxed.
  `--sandbox-no-tcp` or `AGENTKIT_SANDBOX_NO_TCP=1` (#312) implies the sandbox and also denies the
  same commands binding and connecting TCP sockets, `localhost` included. It needs Landlock ABI 4
  (Linux 6.7), checked on its own: without it agentkit stops at start (exit 3) and never falls back
  to the write sandbox alone. Not covered: UDP (ordinary DNS lookups work, DNS over TCP does not),
  Unix sockets, other protocols and `listen` without a `bind`. agentkit's own connections (model, MCP over HTTP, `web_fetch`) are not affected, so there is no allow-list.
  `landlock` (and `libc`, already in its tree) are Linux-only target dependencies,
  so other builds pull nothing new.
- **Native Anthropic connection** (`AnthropicLlm` in `src/llm/anthropic.rs`, `--provider
  anthropic`, no Python counterpart). No OpenAI shim but the Messages API directly,
  because only it delivers three things an agent loop depends on: prompt caching (three
  `cache_control` marks: last tool, system, last block; the loop sends the whole history
  on every step, and the repeated part then costs the cache price), thinking blocks sent
  back unchanged (otherwise the model loses its reasoning in the middle of a tool round),
  and the measured usage including the cached share. The history stays in the OpenAI
  format; translation happens only on the wire. Because that format has no place for
  thinking blocks, the adapter remembers the original answers and puts them back in on
  the next request. Key: the tool-call IDs of the answer; for an answer without tool
  calls, a hash (FNV-1a, 64 bit) over the conversation before it (role, text, tool-call
  IDs of every earlier message) plus its text. So two identical answers ("Done.") in
  different turns, or in sub-agents that share one LLM, keep their own thinking blocks.
  If a compaction changes the history, the prefix no longer matches: the answer goes out
  rebuilt from the history, and stale blocks that still slip through are dropped by the
  API (`prefix_mismatch_behavior: "drop_block"`) instead of the request being rejected.
  Depends on the `openai` feature (same `ureq`), in `auto` behind Azure and OpenAI.
  A refusal ends as an error with a hint to `--model`.
- **Model fallback on overload** (Rust agent loop, opt-in). Set an ordered,
  comma-separated list of model IDs in `OPENAI_FALLBACK_MODELS` (also for
  Responses and compatible servers) or `ANTHROPIC_FALLBACK_MODELS`. Azure uses
  deployment names in `AZURE_OPENAI_FALLBACK_DEPLOYMENTS`. For example,
  `OPENAI_FALLBACK_MODELS=backup-a,backup-b` tries those models in that order.
  Empty entries, duplicates and the primary are skipped. The CLI builders keep
  the provider, credentials, wire selection, schema and explicit request options.
  Each model has its own adapter state, including Anthropic thinking blocks.
  Library implementations can supply alternatives through `Llm::stream_fallbacks`.

  Each step starts with the primary. HTTP 429 or 529 while opening the stream,
  or a first stream error of kind `overloaded`, `overloaded_error`,
  `rate_limit_error` or `rate_limit_exceeded`, advances to the next model.
  A `Retry-After` of up to 60 s closes the rate-limit gate of the model that sent it, for all agents
  of the process; the next model answers at once. The next step starts with the primary
  again and waits for the rest of its window. A longer `Retry-After` closes no gate. The
  gate is kept per endpoint (without credentials and API version) and model or
  deployment (`Llm::rate_limit_key`; models without a key share one). If your account puts
  several models under one quota, a fallback can run into the same limit: its own 429
  advances to the next model as well, only the last one waits for its window. Each model gets its own stream
  retry budget. The last model keeps the usual overload retry policy.
  `SwitchLlm` selects the primary and its alternatives together for the step.
  A call to `set` affects the next step, even if a retry is pending. Any
  successful chunk, including usage or an empty delta, pins the model for
  the rest of the answer. Emergency compaction preserves that choice. The
  non-streaming summary call still uses its separately configured model.
  If Anthropic reports usage before a provider error, the adapter emits that
  usage before the error. It counts toward the token limit and pins retries.

  A `model_fallback` structured event names each alternative before the request.
  The CLI and TUI display a single line with control characters replaced.
  In `agentkit work`, use `--steps` to see these notices with the item ID.
  Usage totals cover all models under the primary label.
  A job that switches models skips the `--cache` write, so its
  result can never be served as a primary-model answer.
- **Responses API als zweites Leitungsformat des OpenAI-Pfads** (`src/llm/responses.rs`,
  `OPENAI_WIRE_API=responses` bzw. `--wire-api responses`, kein Python-Pendant). Manche
  Reasoning-Modelle nehmen Function-Tools mit Denktiefe nur über `/v1/responses` an;
  Chat Completions antwortet dann mit HTTP 400. Default `chat`; ohne ausdrückliche Wahl
  (`OPENAI_WIRE_API` leer) schaltet der erste solche 400 das LLM-Objekt für den Rest des
  Laufs auf die Responses API um (`WireApi::Auto`; `[INFO]`-Zeile auf stderr, außer im
  Vollbild-TUI; Wiederholung mit derselben Denktiefe). Ohne ausdrückliche Denktiefe kommt
  zuerst die alte Wiederholung mit `none`, der Wechsel erst, wenn auch sie scheitert. Mit `chat` ausdrücklich gewählt und auf dem Azure-Pfad kein Wechsel; der 400
  nennt dann den Ausweg. Wie beim Anthropic-Adapter bleibt
  der Verlauf im Chat-Format, übersetzt wird nur an der Leitung: führende
  System-Nachrichten → `instructions`, spätere → `developer`-Nachricht an ihrer Stelle,
  Tool-Aufrufe/-Ergebnisse → `function_call`/`function_call_output`, Tools flach mit
  `strict: false`, Denktiefe → `reasoning.effort`. Immer `store: false`, damit die
  Responses API Anfrage und Antwort nicht als Zustand ablegt (weitere Aufbewahrung oder
  Protokollierung regeln Anbieter und Konto). Reasoning-Items werden deshalb verworfen statt verschlüsselt zurückgespielt (dafür fehlte im Verlauf der
  Platz; ein Merkspeicher wie bei Anthropic wäre Zustand ohne gemessenen Nutzen). Nur
  `openai`/`compatible`; die Azure-Deployment-URL (`--provider azure`) spricht nur Chat —
  mit `responses` bricht der Start mit Exit 3 ab statt still Chat zu senden.
- **Token usage events** (Rust only, `Usage` in `src/llm.rs`). At the end of a
  stream, OpenAI and Azure report usage through `stream_options.include_usage`
  and Anthropic through `message_delta`. `consume_stream` emits one `token_usage`
  event per reported call. Traces, agentkit-viz, the TUI and the CLI use these
  counts. `--token-limit N` requests a cooperative stop. The CLI reports tokens
  without estimating costs because provider prices change.
  Non-streamed `complete()` calls for compaction and fact extraction use
  `Llm::complete_with_usage`. The agent emits any reported usage in the same step,
  even for a failed reply such as a refusal. The next run reports a `/compact`
  requested between runs.
  `AgentEvent::model` (the top-level `model` field in NDJSON traces and
  `--format stream-json`) identifies the model that used the tokens. This lets
  `--usage-file` report separate totals for a compaction model
  (`--ctx-compaction-model`) or a fallback model. `Usage` holds only counts.
  Every `complete()` call also emits a `structured` event of kind `model_call`
  (`events::MODEL_CALL`, payload `{"usage_reported": bool}`). This lets
  `events::ModelCallCount` count calls toward agentkit-work's `max_model_calls`
  even when a provider reports no usage. A step stopped before sending its
  request emits `model_call_skipped` (`{"step": n}`).
- **Tool and run timing** (Rust only). `AgentEvent::duration_ms` is an optional
  top-level field in both NDJSON traces and `--format stream-json`. A `tool_result`
  measures its own call, including failures, even when the agent publishes a batch
  in call order. Skipped calls and calls shorter than a millisecond report zero.
  `final` measures time to the answer and `done` includes end-of-run work.
  All three use a monotonic clock. The existing `data` payloads stay unchanged.
  The CLI consumes the root `done` event before it reaches stdout.
- **Run manifests** (Rust only). `EventBus::with_trace` publishes two structured
  records per run, including sub-agents and strategy phases. Match records
  within a trace by the top-level `run_id`. Each invocation gets its own ID,
  even when parallel jobs share a `task_id` and `source`.
  `run_manifest` records the starting
  model or deployment label (`null` for an unlabelled model), strategy, active
  `ctxman` and `dry_run` flags, sorted tool names and configured role and skill
  directories. `run_outcome` precedes `done` and records elapsed milliseconds,
  the agent outcome and its numeric exit code. Quoting the cancellation
  marker in an answer does not cancel a run. A planning-only run without
  a valid plan reports `invalid_plan` (1). CLI output validation happens
  later. Forwarders such as the work runner can request these records with
  `EventBus::with_run_manifests` or `Agent::run_with_trace_events`. Plain buses
  and callbacks keep their existing event sequence.
- **Thinking as an event** (`thinking_delta`, `EventData::ThinkingDelta`, no Python
  counterpart). The loop emits visible reasoning separately from `text_delta`. It never
  adds reasoning to the final answer or conversation history. The Anthropic adapter
  requests summarized thinking for adaptive streams and keeps the original blocks for
  replay. Set `OPENAI_REASONING_SUMMARY=auto` to request summaries on Responses streams.
  The adapters also accept `response.reasoning_text.delta` and the Chat Completions
  fields `reasoning_content` and `reasoning` from compatible servers.
  The TUI shows the main agent's thinking in the detailed view (`Ctrl+O` or `F3`).
  ACP forwards it as `agent_thought_chunk`. Both include the main agent's phases
  in `--mode plan` and `-s plan_execute` and hide thinking from helpers and swarm
  members. The regular CLI keeps the spinner running while it hides thinking.
  Both `--format stream-json` and `--trace DIR` include thinking from all agents
  with their `source` tags. Treat these outputs as sensitive.

  **Library migration.** The new public `Delta::thinking` field breaks existing
  two-field struct literals. Custom `Llm` implementations can use
  `Delta { content, tool_calls, ..Delta::default() }` when they have no thinking
  to report. Use `Chunk::thinking(text)` for a standalone fragment. Exhaustive
  matches on `EventData` must also handle `ThinkingDelta`.

- **Schema-Prüfung ohne Abhängigkeit** (`src/schema.rs`, kein Python-Pendant). `--schema`
  und `--check` der CLI prüfen die Antwort gegen die Teilmenge von JSON Schema, die
  Extraktions-Schemas tatsächlich nutzen (`type`, `enum`, `const`, `properties`,
  `required`, `additionalProperties`, `items`, Längen- und Zahlengrenzen, `anyOf`/`oneOf`/
  `allOf`, lokale `$ref`). Unbekannte Schlüsselwörter werden ignoriert statt abgelehnt.
  `native_compatible` entscheidet, ob der Anbieter das Schema selbst erzwingen darf, und
  zwar als Schnittmenge der Regeln von OpenAI (strikt) und Anthropic: lieber ein Versuch
  mehr als ein HTTP 400.
- **Erweiterungspunkt `extra_tools`** (`CodingAgentConfig`, `ExtraToolCtx` in
  `src/app.rs`, kein Python-Pendant). Eine Closure, die beim Bau des Coding-Agenten die
  Registry und den Lauf-Kontext bekommt und eigene Tools registrieren darf. Sie existiert
  für genau einen realen Nutzer: das `swarm`-Tool aus `../agentkit_swarm`, das der
  Agent-Kern **nicht** kennen darf (die Abhängigkeit läuft nur in eine Richtung). Ein
  Datenfeld genügte nicht — `RunHandle`, `ApproveFn` und im TUI auch das LLM entstehen erst
  *in* `build_coding_agent`, und eine `ToolRegistry` lässt sich nicht mit einer zweiten
  verschmelzen. Der Aufruf sitzt vor `mcp.apply`, damit das Tool automatisch Teil der
  MCP-freien Basis-Registry ist und ein `/mcp`-Toggle überlebt.
- **Managed context with ctxman** (feature `ctxman`, `--ctx DIR`). The
  [ctxman library](../ctxman_rs) can move large tool results into a blob
  store and let the model fetch them with `expand_context_ref`. It can also
  summarize older context and promote facts before replacing the source
  segments. Persistent sessions store a snapshot and write promoted facts
  to `DIR/facts.jsonl` by default. See [the adapter](src/context.rs).

## In 12 Zeilen (ohne Netz, FakeLlm)

```rust
use std::sync::Arc;
use agentkit::{Agent, ToolRegistry};
use agentkit::testing::FakeLlm;
use agentkit::llm::Chunk;
use serde_json::json;

let mut tools = ToolRegistry::new();
tools.add("add", "Addiert zwei Zahlen.",
    json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]}),
    |args| Ok((args["a"].as_i64().unwrap() + args["b"].as_i64().unwrap()).to_string()));

let llm = Arc::new(FakeLlm::new(vec![
    vec![Chunk::tool(0, "c1", "add", "{\"a\":17,\"b\":25}")],
    vec![Chunk::text("Das Ergebnis ist 42.")],
]));
let mut agent = Agent::new(llm, tools);
println!("{}", agent.run("Was ist 17 + 25?"));
```

Mit echtem Modell (Feature `openai`, Default an):

```rust
let llm = std::sync::Arc::new(agentkit::azure_from_env()?); // oder openai_from_env()
let mut agent = agentkit::Agent::new(llm, tools);
```

## Bauen, Testen, Beispiele

```bash
cargo test --no-default-features          # Tests ohne Netz/TLS-Abhängigkeiten
cargo test --no-default-features --features ctxman   # inkl. ctxman-Integration
cargo test --no-default-features --features web      # web_fetch (offline; local addresses must be refused)
cargo build                               # mit Feature `openai` (ureq + rustls)
cargo run --example react_fake --no-default-features
cargo run --example coding_swarm --no-default-features
```

## Benutzerhandbuch

Für Endanwender, die nur das `agentkit`-Kommando nutzen (kein Rust nötig), gibt es ein
vollständiges **[Benutzerhandbuch](docs/USER_MANUAL.md)** — inkl. Kochbuch zum Bauen ganzer
Workflows in PowerShell/Bash.

## Als Executable `agentkit` installieren

Die installierbare Executable `agentkit` (CLI + optionales TUI) liegt im Schwester-Crate
[`../agentkit_app`](../agentkit_app) — dort, weil sie zusätzlich das `swarm`-Tool aus
`agentkit-swarm` einklinkt und ein Binary hier ein Cargo-Paketzyklus wäre. Die gesamte
Logik bleibt in diesem Crate. Mit echtem LLM ist die Executable der **volle Coding-Agent**
(Sandbox-Tools inkl. `glob`/`grep`, Skills, Plan, `task`-Tool für Sub-Agenten, dynamische
Schwärme), ohne Key ein netzfreier Demo-Modus:

```powershell
# Windows, no Rust toolchain: fetch the release binary, add it to PATH, create the config
irm https://github.com/rudi77/agentkit_rs/releases/latest/download/agentkit_setup.ps1 | iex
```

```bash
cargo install --path ../agentkit_app --bin agentkit --features "pdf tui"   # nach ~/.cargo/bin
agentkit "Was ist 17 + 25?"          # One-shot im aktuellen Verzeichnis
agentkit                             # interaktive Session (REPL)
agentkit --tui                       # interaktives Terminal-UI (Feature `tui`)
agentkit --demo "3 + 4"              # Demo-Modus erzwingen (kein Key nötig)
agentkit config show                 # Konfiguration prüfen (~/.agentkit/config.json)
```

Common options include `-w/--workspace`, `-s/--strategy` (`react` or `plan_execute`),
`--skills DIR`, `--agents DIR` (custom roles in `*.md` files), `--session FILE`
(save and resume history across processes), `--ctx DIR` and `--ctx-budget N`
(managed context with the `ctxman` feature). Use `--tools none` to disable tools.
Choose a provider with `--provider auto|azure|openai|openai/responses|anthropic|demo`.
The `openai/responses` provider requires the Responses API and rejects `--wire-api chat`.
Set limits with `--max-steps N` and `--token-limit N`. Use `--no-subagents` to
disable delegation or `--swarm` to enable [dynamic swarms](../agentkit_swarm/README.md#dynamischer-schwarm-zur-laufzeit--das-swarm-tool).
Other options include `-y/--yes` (skip approval prompts), `--steps`, `--no-color`,
`-p/--print`, `--mcp-config FILE`, `--mcp NAME` (repeatable), `--no-mcp`,
`--system TEXT`, `--system-file FILE` and `--profile FILE` (settings for one pipeline stage).

Slash commands in the session: `/help /clear /reset /plan /tools /skills /agents /export /context /model /compact
/sessions /rewind /fork /mcp /exit`, plus own commands as `/NAME args` (see "Eigene Befehle").
In the REPL `/clear` only clears the screen; in the TUI it starts a new conversation, like `/reset`,
and the saved session is emptied too.
`Ctrl-C` bricht die laufende Aufgabe kooperativ ab (zweimal = beenden).

**Configuration** (`agentkit config init|path|show|trust`, see [`src/config.rs`](src/config.rs)):
the credentials are in `~/.agentkit/config.json` (Windows: `%USERPROFILE%\.agentkit\`), so that the
installed executable works everywhere, not only in the project directory. This file is the lowest
level of a chain; every level above it wins:

```text
real environment variable  >  .env in the working directory  >  ~/.agentkit/config.json
```

All three set the same variables (`AZURE_OPENAI_*` / `OPENAI_API_KEY` / `OPENAI_BASE_URL` /
`ANTHROPIC_*`); the rest of the code reads only the environment. Placeholders (`<…>`) in the config
count as *not set*. With a fresh template, an interactive session therefore
runs in demo mode, and a headless run (`-p`, a pipe, `--format json`, …) ends with exit 3.

Zwei Ausnahmen bei der `.env`, weil sie zum Projekt gehört (auch zu einem fremden, frisch
geklonten): Variablen, die Programme starten oder Rückfragen abschalten
(`AGENTKIT_HOOKS`, `AGENTKIT_ALLOW`, `AGENTKIT_HOME`, `PATH`, `LD_PRELOAD`, `BASH_ENV`, …),
werden von dort nicht übernommen — agentkit nennt sie beim Start; setze sie als echte
Umgebungsvariable (Hooks auch per `--hooks`). The same holds for variables that move the user
configuration of Git or another tool (`XDG_*`, `APPDATA`, `DOCKER_CONFIG`, `KUBECONFIG`,
`CARGO_HOME`, …). A `.env` can switch the shell sandbox on
(`AGENTKIT_SANDBOX=1`, `AGENTKIT_SANDBOX_NO_TCP=1`) but not off. Und steht in der `.env` nur ein Endpunkt
(`OPENAI_BASE_URL` & Co.) ohne Key, ergänzt agentkit den Key aus der `config.json` nur für
`localhost` — sonst den Key mit in die `.env` schreiben oder exportieren. Alle anderen
Variablen der `.env` gelten wie bisher und werden an `run_shell` vererbt.

**Lokale Modelle** (Ollama, LM Studio, vLLM, llama.cpp, …) laufen über denselben
OpenAI-Pfad: `OPENAI_BASE_URL` auf den lokalen Server zeigen lassen (z. B.
`http://localhost:11434/v1` für Ollama) und `OPENAI_MODEL` auf das geladene Modell —
ein API-Key ist dann optional. Details: [USER_MANUAL](docs/USER_MANUAL.md#3-llm-zugang-einrichten).

Setup-Skript, Install-Skripte (Windows & Linux) und fertige CI-Release-Binaries:
siehe **[../INSTALL.md](../INSTALL.md)**.

## Unix-Pipe-Kompatibilität — `agentkit` als nativer Filter

Zusätzlich zum interaktiven Coding-CLI verhält sich die `agentkit`-Executable wie ein
ordentlicher Unix-Filter. Die Standard-Streams sind die primären I/O-Adapter
(hexagonale Architektur — der Agent-Kern bleibt unberührt):

| Stream | Inhalt |
|---|---|
| **`stdin`** | *nur* Kontext/Datenströme. Ist `stdin` nicht interaktiv (Pipe/Umleitung), wird der gesamte Inhalt gelesen und an die Query angehängt. |
| **`stdout`** | sobald die Ausgabe gepipt wird, im `--format json`- oder `-p/--print`-Modus läuft: *nur* das finale, bereinigte Resultat — bei `--format json` **genau ein** JSON-Dokument. So kann ein nachfolgendes `jq`/`awk`/ein zweiter Agent sich auf Format-Treue verlassen. In diesen Modi wird die Antwort auch NICHT mehr live auf `stderr` mitgeschrieben: sie stand sonst zweimal im Terminal (gestreamt auf stderr, fertig auf stdout) und sah bei `--format json` wie zwei aufeinanderfolgende JSON-Dokumente aus. Der Tool-Trace (`--steps`) bleibt davon unberührt. |
| **`stderr`** | alles andere: Status, Tool-Spur, ReAct-Gedanken, Fehler. |

```bash
# stdin = Kontext, stdout = reines Resultat, Denkprozess sichtbar auf stderr:
cat daten.json | agentkit --format json "Extrahiere die Summe" | jq .summe

# In einer Pipe streamt die Spur auf stderr (beobachtbar), stdout bleibt sauber:
agentkit -p "Fasse zusammen" < bericht.txt > ergebnis.txt
```

### Image prompts

```bash
agentkit --tools none --image before.png --image after.png "What moved?"
```

Use a vision-capable model with Chat Completions, Responses or Anthropic
Messages. Attach up to four PNG, JPEG, GIF or WebP files of up to 5 MiB
each. In the TUI, enter `/image PATH` before your question. ACP clients
can send inline image blocks when the server advertises image support.
Demo mode accepts text only. Images apply to one turn and bypass
`--cache`. See [Image input](docs/USER_MANUAL.md#image-input) for details.

### Pipe-Parameter

| Parameter | Bedeutung |
|---|---|
| `[AUFTRAG]…` | Hauptargument (mehrere Wörter ok). Optionen stehen **vor** dem Prompt. |
| `--format <text\|json>` | Erzwingt das Ausgabeformat. `json` aktiviert den OpenAI/Azure JSON-Mode plus Validierung; gelingt das trotz `--json-retries` nicht, Exit-Code 4. |
| `--dry-run` | Führt den Loop aus, blockiert aber zerstörerische Schreib-/MCP-Vorgänge (deklarierte Tool-Wirkung, sonst Heuristik per Tool-Name) und loggt die versuchten Aktionen nur auf `stderr`. |
| `--max-context <TOKENS>` | Kontext-Limit (Default 128000); größer ⇒ Exit-Code 3. |
| `-p`/`--print` | One-shot: nur die finale Antwort auf `stdout`. |
| `--system <TEXT>` | System-Prompt; ERSETZT den eingebauten vollständig. |
| `--system-file <FILE>` | Wie `--system`, aber aus Datei (überschreibt `--system`). |
| `--profile <FILE>` | **Config-Bündel je Agent** (JSON oder Befehlsdatei `.md`) — siehe unten. Explizite Flags gewinnen. |

### Unix-Werkzeug: `--tools`, `--check`, `--schema`, `--each` & Co.

Diese Optionen machen agentkit zu einem Baustein wie `grep`, `jq` oder `xargs`.

`--patch`, `--check`, `--schema`, `--each` and `-o` need a task. An interactive session (REPL, TUI)
and the servers (`acp`, `mcp-serve`, `gateway`) refuse them with exit 3. `--timeout`, `--cache`,
`--format` and `--print` have no effect in a session, and a warning says so.

| Option | Wirkung |
|---|---|
| `--tools none` | Run a text filter without coding tools, MCP servers or project instructions. Omit `--ctx DIR` as well, since it can register `expand_context_ref`. |
| `--tools LISTE` | Nur diese Werkzeuge, zum Beispiel `read_file,grep,glob_files` oder `read_only`. Die Schreibweise ist dieselbe wie bei Rollen, Claude-Code-Namen (`Read`, `Grep`) werden übersetzt. Unbekannte Namen stehen als Warnung auf stderr. |
| `--check` | Ja/Nein-Prüfung. Exit `0` heißt Ja, Exit `1` heißt Nein, die Begründung steht auf stderr, stdout bleibt leer wie bei `grep -q`. Intern ist es ein festes Schema `{ergebnis, begruendung}`. |
| `--schema FILE` | Antwort als JSON nach einem JSON-Schema. Erfüllt das Schema die Regeln der Anbieter (jedes Objekt `additionalProperties: false`, alle Felder in `required`, keine Zahlen- oder Längengrenzen), erzwingt der Anbieter die Struktur selbst: OpenAI/Azure über `response_format` (`json_schema`, strikt), Anthropic über `output_config.format`. Sonst prüft agentkit die Antwort (`src/schema.rs`) und wiederholt sie bis zu `--json-retries` Mal, jeweils mit den Verstößen als Rückmeldung. Gelingt das nicht, endet der Lauf mit Exit `4`. |
| `--each` | Jede nicht leere stdin-Zeile ist ein eigener Auftrag. `{}` im Prompt wird durch die Zeile ersetzt, ohne `{}` hängt sie als Kontext an. Auf stdout steht JSONL in Eingabe-Reihenfolge, je Zeile `index`, `input`, `exit`, `result` und `usage`. Der Exit-Code ist `0`, wenn alle Zeilen gelangen, sonst der Code der ersten fehlgeschlagenen. Kann die Ausgabe nicht geschrieben werden, enden die übrigen Aufträge und der Exit-Code ist `1`. |
| `-j N` / `--jobs N` | Mit `--each` laufen N Aufträge gleichzeitig. `--token-limit` und `--timeout` gelten für den ganzen Lauf. |
| `--patch` | Der Agent arbeitet auf einer Kopie des Workspaces. Auf stdout steht ein Unified Diff für `git apply`, die Antwort des Agenten geht auf stderr, das Original bleibt unberührt. The diff starts from the state at the beginning of the run: edits of your own in the meantime are not in it, and a warning names each file that both of you changed. Im Git-Repo wird kopiert, was Git kennt oder nicht ignoriert, and the paths in the diff start at the root of the repository, as in `git diff`. Links and submodules are not in the copy, and a warning names them. If the agent makes a link or writes where the workspace has one, that change is left out and the exit code is `1`. `run_shell` läuft in der Kopie, ist aber keine Sandbox. |
| `--format stream-json` | Print one unabridged JSON line per event, including `text_delta`. Each line uses the trace fields (`schema_version`, `seq`, `at_ms`, `task_id`, `source`, `etype`, `data` and, when available, `run_id`, `call_id`, `duration_ms` and, on `token_usage`, `model`) plus `type`, equal to `etype`. The last line has type `result` with `exit`, `result` and `usage`. |
| `--cache DIR` | Reuse successful results for the same model, prompt, tools, strategy, format, schema, task and explicitly set reasoning effort. Jobs that use a fallback model skip the write; runs with `--session` or `--ctx` skip the cache. Best with `--tools none`, since the key excludes workspace state. |
| `--timeout DAUER` | Obergrenze der Laufzeit (`90`, `30s`, `5m`, `1h`). Danach wird der Lauf abgebrochen und endet mit Exit `124` wie bei `timeout(1)`. Reagiert er nach zwei Sekunden nicht, endet der Prozess hart. |
| `-f DATEI` | Datei mit Namen als Kontext (`--- Datei: NAME ---`), mehrfach möglich. |
| `--image FILE` | Attach an [image](#image-prompts) to the prompt. Repeat for up to four files. |
| `-o DATEI` | Das Resultat geht in DATEI statt auf stdout. Die Datei wird erst beim ersten Schreiben angelegt, ein gescheiterter Lauf lässt sie also unverändert. |
| `--usage-file DATEI` | After the run, DATEI holds only the measured token usage as JSON: `{"model", "input_tokens", "cached_input_tokens", "output_tokens", "models"}`, all agents and retries together (with `--each`, all lines). `models` splits the totals into one entry per model, with the same four fields: a separate compaction model (`--ctx-compaction-model`) and fallback models have their own entry. Models with the same name share one, whatever the endpoint. No content, unlike `--trace`: for cost accounting where no trace should exist. Applies to one-shot, `-p`, `--each` and `--patch`, not to REPL/TUI. `model` is the model actually built (also from the environment or `.env`). Compaction and fact-extraction calls count too. An existing file is deleted at the start; if the run ends before writing (a `--timeout` still writes), it is missing. |
| `-q` | stderr ist komplett stumm, der Exit-Code trägt die Information. Shell-Befehle laufen nur mit `-y` oder über die allow-Liste, weil niemand eine Rückfrage sähe. |

```bash
# Ja/Nein als Exit-Code, ideal für Git-Hooks und CI
git diff --cached | agentkit --tools none --check "Ist der Diff frei von Secrets und Debug-Ausgaben?" && git commit
# LLM-xargs: eine Zeile je Auftrag, acht parallel, JSONL in Eingabe-Reihenfolge
ls src/*.rs | agentkit --each -j 8 --tools read_file "Fasse {} in einem Satz zusammen" > summaries.jsonl
# Verlässliche Struktur für jq
agentkit --tools none --schema invoice.schema.json "Extrahiere die Rechnungsdaten" < rechnung.txt | jq .betrag
# Erst ansehen, dann anwenden
agentkit -y --patch "Ersetze println! durch log::info!" > fix.diff && git apply --check fix.diff
```

#### Eigene Befehle: `agentkit run NAME` und Symlinks

Eine Datei `~/.agentkit/commands/NAME.md` (bzw. `$AGENTKIT_HOME/commands/`) definiert einen
eigenen Befehl. Der Frontmatter enthält die Einstellungen mit denselben Schlüsseln wie
`--profile`, der Text darunter ist der System-Prompt.

```markdown
---
tools: none
format: text
---
Fasse den Text in genau einem Satz zusammen.
```

Aufruf: `agentkit run summarize` oder als Symlink `ln -s "$(which agentkit)" ~/bin/summarize`,
dann funktioniert `cat log | summarize`. Explizite Flags schlagen `--profile`, und `--profile`
schlägt den Befehl. `true`/`false` und Zahlen werden typisiert, `mcp` und `allow_read` sind
Komma-Listen, relative Pfade in `schema` und `system_file` gelten ab der Befehlsdatei.
`agentkit run` ohne Namen listet die vorhandenen Befehle. `agentkit run NAME acp` bzw.
`agentkit run NAME mcp-serve` wendet das Befehlsprofil auch auf diese Server an — so bekommt
ein Editor einen eigenen Modus.

**In the REPL and TUI** every command with prompt text is also a slash command: `/NAME args`
sends the text below the frontmatter (or `system`/`system_file`, with the same precedence as
`agentkit run`) as a task to the running session — as a task, not as the system prompt that
`agentkit run NAME` makes of it. `$ARGUMENTS` in the text is replaced by `args`; without the
placeholder, `args` is appended after a blank line. A custom command never approves or discards
a plan that waits for approval; its prompt counts as a remark on the plan. Only the prompt
counts: the settings of the frontmatter (`model`, `tools`, `mcp`, …) do not change a running
session — a command can never widen its tools or approvals halfway through; the session says
which settings it skipped. They apply with `agentkit run NAME`. A built-in slash command wins
on a name clash (`/help`, `/undo`, …); the session warns once at start. Commands of enabled
plugins count as well, with the same precedence as `agentkit run` (own command first); with
`--tools` they are left out, like everything installed. `/help`, Tab completion and the TUI
popup list them. A command without prompt text (only settings, like the `coding` plugin's)
stays `agentkit run NAME` only. The shared rules live in `src/prompt_commands.rs`; loading the
files is the executable's job.

#### Skills und Plugins installieren: `agentkit skills …`, `agentkit plugins …`

Installierte Skills lädt jeder Lauf mit, ohne `--skills`. Das gilt für REPL, One-shot,
`--tui`, `acp` und `mcp-serve`.

```bash
agentkit skills install fehlersuche       # aus dem Release-Paket agentkit-skills.json
agentkit skills install --all
agentkit skills install ./mein-skill      # Ordner mit SKILL.md, Ordner voller Skills oder .json-Paket
agentkit skills list | remove NAME | pack DIR…

agentkit plugins install dokumente        # aus agentkit-plugins.json
agentkit plugins install coding           # the coding skills as a group, also from agentkit-plugins.json
agentkit plugins list | remove NAME | enable NAME | disable NAME | pack DIR…
agentkit run dokumente                    # der Befehl, den das Plugin mitbringt
```

Ein **Plugin** bündelt Skills, Befehle und Rollen und besteht nur aus Text:

```text
<plugin>/
  plugin.json          name, version, description (optional author, license, homepage)
  README.md            optional
  skills/<s>/SKILL.md  wie bei --skills
  commands/<b>.md      wie ~/.agentkit/commands/<b>.md: Frontmatter = Einstellungen, Text = System-Prompt
  agents/<r>.md        wie bei --agents
```

Abgelegt wird alles unter `<config_dir>/skills/<name>/` bzw. `<config_dir>/plugins/<name>/`.
Ein ausgeschaltetes Plugin liegt in `plugins-disabled/`. Für die Reihenfolge gilt:

- **Skills:** zuerst die aus `--skills`, dann die installierten, dann die der Plugins. Bei
  gleichem Namen gewinnt der zuerst gefundene.
- **Rollen:** die Rollen der Plugins werden zuerst geladen, `--agents` danach. `--agents`
  nimmt dafür mehrere Verzeichnisse mit `;`, und bei gleichem Namen überschreibt das später
  geladene. Mit `--agents-only` gelten nur die Rollen aus `--agents`.
- **Befehle:** eigene Befehle aus `~/.agentkit/commands` gehen vor die eines Plugins.
- **Skills im Befehl eines Plugins:** `agentkit run NAME` für einen Plugin-Befehl lädt von
  den installierten Skills nur die seines Plugins. Lose installierte Skills und die anderer
  Plugins bleiben weg, damit ein Befehl für Dokumente dem Modell keine Coding-Skills
  anbietet. `--skills` auf der Kommandozeile gilt weiterhin, und die Rollen sind davon
  nicht berührt.

Sobald `--tools` eine Auswahl trifft, wird nichts Installiertes mitgeladen. Ein solcher Lauf
ist ein Werkzeug in einer Pipeline, und ein Skill-Hinweis im Prompt würde ihn verändern.

Für die Sicherheit gelten diese Regeln:

- **Quellen:** nur das eigene Release (`releases/latest/download/…`, über den HTTP-Adapter
  von `--upgrade`, Feature `upgrade`) oder ein lokaler Pfad.
- **Paketformat:** JSON, je Eintrag relative Pfade auf UTF-8-Text. Ein Archiv gibt es nicht,
  Symlinks und Binärdaten kann das Format also gar nicht darstellen.
- **Pfade:** jeder Pfadbestandteil muss `[A-Za-z0-9._-]` sein, ohne führenden oder
  abschließenden Punkt. Das schließt `..`, absolute Pfade, `\`, versteckte Dateien und
  reservierte Windows-Namen aus.
- **Namen:** nur `[a-z0-9-]`.
- **Schreiben:** nur unter dem Config-Verzeichnis. Die Dateien landen zuerst in einer
  Zwischenablage, dann wird getauscht, und sie werden nie ausführbar angelegt.
- **Ausführbares wird abgelehnt, nicht übergangen:** Hooks (`hooks/`, `hooks.json`,
  `"hooks"`), MCP-Server (`.mcp.json`, `"mcpServers"`), Claude-Code-Plugins
  (`.claude-plugin/`) und unbekannte Bestandteile.
- **Plugin-Befehle** dürfen nur unkritische Einstellungen setzen: `strategy`, `max_steps`,
  `token_limit`, `model`, `format`, `dry_run`, `verify`, `check`, `shell_timeout`,
  `timeout`, `no_subagents`, `no_swarm`, `system` sowie
  `graph`/`ctx` nur als `false`. Gesperrt ist alles, was Freigaben aufhebt (`yes`), Code
  startet (`hooks`, `mcp_config`, `mcp`), die Sandbox erweitert (`allow_read`, `workspace`)
  oder Dateien außerhalb des Plugins liest; ebenso `no_project_instructions`, das die
  `deny:`-Leitplanken des Projekts abschalten würde. Gesperrt ist auch `tools`: eine
  Werkzeug-Auswahl schaltet das Mitladen installierter Skills ab, und der Befehl verlöre so
  die Skills seines eigenen Plugins. Geprüft wird bei der Installation und bei jedem Laden.

Wie weit das zu Claude Code passt: Skills (`SKILL.md`, `${CLAUDE_SKILL_DIR}`) und Rollen
(Claude-Code-Toolnamen werden übersetzt) haben dasselbe Format. Befehle haben es **nicht**:
bei Claude Code ist ihr Text ein Nutzer-Prompt, hier ein System-Prompt. Ein Claude-Code-Plugin
lässt sich deshalb nicht direkt installieren.

Das erste Plugin ist [`examples/dokumente/plugin`](examples/dokumente/plugin). Das erste
Skill-Paket liegt in [`../agentkit_app/skills`](../agentkit_app/skills).

### Pro-Agent-Config: `--profile` (eine Datei je Pipe-Stage)

Damit jede Stage einer Pipe *ein* eigenes Config-Bündel bekommt (eigener System-Prompt,
Tools/Skills, MCP-Server, Strategie …), statt vieler Einzel-Flags, liest `--profile FILE`
eine JSON-Datei. **Explizite CLI-Flags überschreiben** die Profilwerte (Profil = Basis).
Endet die Datei auf `.md`, wird sie stattdessen wie eine Befehlsdatei für `agentkit run NAME`
gelesen (Frontmatter = Einstellungen, Text = System-Prompt); eine Datei taugt so für beides.

```jsonc
// extractor.json — eine spezialisierte Pipe-Stage
{
  "system": "Du extrahierst Struktur. Antworte NUR mit gültigem JSON, keine Prosa.",
  // "system_file": "prompts/extractor.md",   // Alternative: Prompt aus Datei
  // nur für plan_execute (alle optional): Feintuning des Phasen-Treibers
  // "strategy_params": { "max_plan_steps": 12, "plan_max_steps": 4,
  //                      "step_max_steps": 20, "reflect": true,
  //                      "max_rework_per_step": 1, "max_replans": 2 },
  "provider": "azure",           // auto | azure | openai | openai/responses | anthropic | demo
  "skills":   "./skills/extract",
  "agents":   "./roles/extract", // Custom-Sub-Agent-Rollen (*.md)
  "mcp_config": "./mcp/git.json",
  "mcp":      ["git"],           // Allowlist aktiver MCP-Server
  "no_mcp":   false,
  "no_subagents": false,
  "workspace": ".",
  "max_steps": 80,
  "format":   "json",            // text | json | stream-json
  "dry_run":  false,
  // Unix-Werkzeug (siehe oben): tools ("none" oder Liste), schema, check,
  // cache, timeout (Sekunden oder "5m"), model
  "tools":    "none"
}
```

Alle Felder sind optional. An unknown field or a value of the wrong type ends the run with
exit code 3. Damit wird die Pipe zu einer Kette klar getrennter Agenten:

```bash
cat src/lib.rs \
 | agentkit -p --profile agents/extractor.json "Extrahiere alle öffentlichen Funktionen" \
 | agentkit -p --profile agents/rater.json     "Bewerte jede nach Komplexität" \
 | agentkit -p --profile agents/writer.json    "Schreibe einen Markdown-Report"
```

An explicit system prompt (`--system`, `--system-file` or the profile's `system`
field) replaces the built-in coding instructions, shell hints, subagent guidance
and prose from `AGENTS.md`. Tool guardrails still apply. For text transformations,
use `"tools": "none"` in the profile or `--tools none` on the command line.
Leave the context directory unset to keep `expand_context_ref` out of the tool list.
If the stage needs tools, describe how to use them in the prompt.

Die übrigen Optionen (`--workspace`, `--provider`, `--skills`, `--agents`,
`--max-steps`, `--no-subagents`, `-y`, `--steps`, `--no-color`, `--demo`, `--tui`) sind
unter `agentkit --help all` dokumentiert; `agentkit --help` zeigt nur die häufigsten.

### Exit-Codes (für `set -e`-Pipelines)

| Code | Bedeutung |
|---|---|
| `0` | Erfolg — Resultat auf `stdout` geflusht. |
| `1` | Unerwarteter Laufzeitfehler. |
| `2` | API/Netz (Modell unerreichbar, Rate-Limit) — **beim Orchestrator**. |
| `3` | Context too large, prompt invalid or empty, or no provider set up for a headless run. |
| `4` | Erzwungenes `--format` bzw. `--schema` trotz Retries nicht erzeugbar. |
| `124` | `--timeout` abgelaufen (wie `timeout(1)`). |

Mit `--check` bedeutet `1` „Nein". Ein Laufzeitfehler ergibt ebenfalls `1`, ein Skript mit
`… --check … || fallback` fällt also auf die sichere Seite. Die Unterscheidung steht auf stderr.

Code `2` zählt nur Modellfehler des **Orchestrators** (Events mit leerer `source`,
`ist_harter_fehler` im `agentkit`-Binary) — dieselbe Unterscheidung wie beim `DONE`.
Ein transienter Fehler in einem Sub-Agenten (`task`) oder Schwarm-Mitglied
(`../agentkit_swarm`) beendet den Lauf nicht: sonst verwirft ein einzelner 429 in
einem von N Mitgliedern das fertige Ergebnis des Orchestrators, und `stdout` bliebe
leer, obwohl der Lauf erfolgreich war. Beobachtet an einem Schwarm-Lauf, der per
Konsens abschloss und trotzdem mit Code 2 und leerem `stdout` endete.

Die Pipe-Bausteine (Exit-Codes, Format, stdin-/JSON-Helfer) liegen entkoppelt und
testbar in `src/cli.rs`; das Argument-Parsing selbst im `agentkit`-Binary.

### Argument-Konventionen (GNU/POSIX)

`agentkit` hält sich an die üblichen Shell-Konventionen, damit es sich wie ein natives
Kommando anfühlt:

- **`--flag=value`** und **`--flag value`** sind gleichwertig (`--workspace=/tmp` ⇔
  `--workspace /tmp`).
- **`--`** beendet die Optionen — alles danach ist wörtlicher Auftrag, auch wenn es mit
  `-` beginnt: `agentkit -- "-p ist hier nur Text"`.
- **Unbekannte Optionen, fehlende und ungültige Werte** beenden den Aufruf mit Exit 3
  und einer Meldung auf `stderr` — bei einem Tippfehler samt Vorschlag
  (`Unbekannte Option --dry-rnu. Meintest du --dry-run?`). Ein Lauf ohne den verlangten
  Schutz wäre schlimmer als eine Absage.
- **Broken Pipe:** In einer Pipe wie `agentkit … | head -1` endet der Prozess sauber
  (SIGPIPE) statt mit einem Panic — ein ordentlicher Unix-Filter.

### Shell-Completions

Tab-Vervollständigung für **bash, zsh, fish und PowerShell** — das Skript wird zur
Laufzeit erzeugt und auf `stdout` ausgegeben:

```bash
agentkit completions bash        # bash
agentkit completions zsh         # zsh
agentkit completions fish        # fish
agentkit completions powershell  # PowerShell (auch pwsh)
```

Einbinden:

```bash
# bash — sofort in der aktuellen Shell:
source <(agentkit completions bash)
# bash — dauerhaft (User-Verzeichnis, XDG):
agentkit completions bash > ~/.local/share/bash-completion/completions/agentkit

# zsh — in einen fpath-Ordner legen, dann `compinit`:
agentkit completions zsh > "${fpath[1]}/_agentkit"

# fish:
agentkit completions fish > ~/.config/fish/completions/agentkit.fish
```

```powershell
# PowerShell — aktuelle Sitzung:
agentkit completions powershell | Out-String | Invoke-Expression
# PowerShell — dauerhaft:
agentkit completions powershell >> $PROFILE
```

The scripts suggest options, values and paths for flags such as
`--workspace`, `--skills`, `--profile` and `--mcp-config`. Suggestions vary
by shell. The `install.sh` and `install.ps1` scripts try to set up completions
during the Rust build.

### PDF lesen — `read-pdf` (Feature `pdf`)

Mit dem Feature `pdf` bringt agentkit die PDF-Textextraktion mit — in zwei Formen:

- **`agentkit read-pdf <datei.pdf>`** — ein deterministisches, tokenfreies Utility, das den
  reinen Text auf `stdout` schreibt. Perfekt komponierbar: `agentkit read-pdf rg.pdf > rg.txt`.
- **`read_pdf`-Tool** — dasselbe innerhalb der Sandbox, damit Agenten PDFs lesen können
  (read-only, Teil der `READ_ONLY_TOOLS`).

```bash
cargo build --release --manifest-path ../agentkit_app/Cargo.toml --bin agentkit --features pdf   # oder: --features "pdf tui"
agentkit read-pdf rechnung.pdf | agentkit -p --format json --system-file extract.md "Extrahiere Felder"
```

### Dokumente auswerten — `doc_ingest`

`read_pdf` liefert ein Dokument am Stück. Für eine Rechnung reicht das; ein Vertrag mit 80
Seiten passt in kein Tool-Ergebnis, und wer ihn am Stück liest, kann keine Fundstelle nennen.
`doc_ingest` legt ein Dokument deshalb einmal als Verzeichnis ab:

```text
doc_ingest(path: "vertrag.pdf")        → .agentkit/docs/vertrag/
  index.md                               Gliederung: Titel, Fundstelle, Größe je Abschnitt
  001-anfang.md                          Text vor der ersten Überschrift
  002-1-vertragsgegenstand.md            „§ 1 Vertragsgegenstand" mit seinem Text, wörtlich
  003-2-laufzeit-und-kuendigung.md
  …
```

Ein Abschnitt ist immer **eine Überschrift mit ihrem Text**; `parent` nennt die Überschriften
darüber. Nur die Fundstelle unterscheidet sich:

| Quelle | Was als Überschrift gilt | Fundstelle im Frontmatter |
|---|---|---|
| Markdown, Text | `#` bis `######` | `lines: "120-180"` |
| PDF (Feature `pdf`) | eine kurze Zeile, die größer gesetzt ist als der Fließtext oder mit einer Gliederungsnummer beginnt (`§ 7`, `3.2 Titel`, `Artikel 5`, `Anlage 2`) | `pages: "12-13"` |

Ein PDF kennt keine Gliederung, nur Zeichen an Positionen — die Überschriften werden also
**erkannt**, nicht ausgelesen (`documents::split_pdf_lines`):

- Ein Abschnitt läuft über den Seitenumbruch hinweg; die Seiten sind nur noch die Fundstelle.
- Was sich auf vielen Seiten wiederholt (Kopf- und Fußzeilen), ist keine Überschrift. Der Text
  bleibt aber stehen — entfernt wird nichts.
- **Fett allein wird nicht erkannt**: die Extraktion liefert Schriftgröße und Position, nicht
  den Schriftschnitt. Eine fette Überschrift in Textgröße zählt nur mit Gliederungsnummer.
- Eine einzelne Zahl (`1. Äpfel`) zählt nicht als Nummer — das ist ebenso oft ein Listenpunkt.
- Erkennt das nichts (eine Rechnung, ein Brief), bleibt es bei **einem Abschnitt je Seite**.

Regeln, die man kennen sollte:

- **Verlustfrei und deterministisch.** Der Text eines Abschnitts steht wörtlich da; dieselbe
  Quelle ergibt dieselben Dateien. Erst das macht ein Zitat daraus zu einem Beleg — der
  Wissensgraph erkennt eine Belegstelle nur an, wenn sie wörtlich in einem Tool-Ergebnis steht.
- **Höchstens 12.000 Zeichen je Abschnitt** (`documents::MAX_SECTION_CHARS`). Größere werden an
  Absätzen geteilt (`… (Teil 2/3)`). Die Grenze liegt unter der Kürzung von Tool-Ergebnissen,
  damit das Modell jeden Abschnitt ganz sieht.
- **Wiederholbar.** Das Bundle wird im Speicher gerendert und mit dem Ziel verglichen — ohne
  Zustandsdatei, weil die Zerlegung deterministisch ist. Gleich: nichts geschieht. Ein Bundle
  derselben Quelle (Zeile `# <quelle>` in `index.md`) mit anderem Inhalt: die Quelle hat sich
  geändert, ihre Bundle-Dateien (`index.md`, `NNN-<titel>.md`, sonst nichts) werden entfernt
  und neu geschrieben, und das Ergebnis sagt dem Modell, dass früher Gelesenes nicht mehr gilt.
  Jedes andere nicht leere Ziel bleibt unangetastet und ist ein weicher Fehler.
- **Fundstelle im Ergebnis.** Das Tool-Ergebnis weist das Modell an, jede Aussage mit Seite bzw.
  Zeilen aus dem Abschnittskopf zu nennen. Die Anweisung steht dort statt im gemessenen
  Coding-System-Prompt und gilt so genau dann, wenn ein Dokument im Spiel ist. Aus demselben
  Grund verweist die Beschreibung von `read_pdf` für große PDFs auf `doc_ingest`.
- **Kein OCR.** Ein gescanntes PDF ohne Text-Ebene ist ein weicher Fehler.
- Eine Überschrift, auf die direkt eine tiefere folgt, wird kein eigener Abschnitt; sie steht
  als `parent` an ihren Kindern.

Das Verzeichnis ist ein OKF-Bundle (`index.md` mit `okf_version`, je Abschnitt `type`, `title`,
`description`, `resource`; das Eigene unter `agentkit:`) und besteht den Referenz-Validator aus
okf-skills. Die Auswertung selbst — Aussagen mit Fundstelle festhalten, Dokumente
gegenüberstellen — ist Sache des Wissensgraphen (`graph_remember`, `graph_compare`) und der
Skills in [`examples/dokumente`](examples/dokumente).

### Beispiel: Accounts-Payable-Pipeline (Kompositionsprinzip)

Ein vollständiges, praxisnahes Beispiel — Eingangsrechnungen (Papier-PDF, **XRechnung** und
**ZUGFeRD**) einlesen, bei E-Rechnungen die **EN-16931-Konformität** über die
**xcheck-API** (separates Repo `rudi77/xcheck`) prüfen, §14-UStG-Merkmale extrahieren, validieren, nach SKR03
verbuchen, einen **DATEV-Buchungsstapel** exportieren, **GoBD-konform** (SHA-256-Manifest,
schreibgeschützt) ablegen und Dubletten erkennen — als **PowerShell-Pipeline aus einzelnen
agentkit-Agenten** (ein Agent bzw. Werkzeug pro Schritt) liegt unter
[`examples/accounts_payable`](examples/accounts_payable/README.md). Es zeigt Komposition,
`--format json`-Format-Treue zwischen Stufen und „das richtige Werkzeug pro Schritt“
(deterministisches `read-pdf`/xcheck fürs Faktische, LLM-Agenten fürs Urteilen).

### Beispiel: interaktiver AP-Orchestrator (Human-in-the-Loop + lernender Wissensgraph)

Dasselbe Beispiel läuft in **zwei Modi** (`.\Invoke-Ap.ps1 -Mode Batch|Interactive|Repl`), die
sich Fach-Logik, Compliance-Werkzeuge und Seeds teilen. Im **interaktiven** Modus managt ein
**Orchestrator-Agent** („Leiterin der Buchhaltung“) die Fach-Agenten
(`extractor`/`validator`/`booker`) über das `task`-Werkzeug, **ruft dieselben deterministischen
Compliance-Werkzeuge** (xcheck/GoBD/DATEV/Dublette) auf, **fragt bei Unklarheiten beim Menschen
nach** (indem er seinen Zug mit der Frage beendet — die nächste Eingabe beantwortet sie) und baut
dabei einen **Company Knowledge Graph im OKF-Format** (Markdown-Entitäten mit Frontmatter +
`[[links]]`) auf — die Buchhaltung **lernt dazu** und fragt bekannte Lieferanten kein zweites Mal.
Läuft im TUI (mehrzeilige Eingabe) oder im scriptbaren `--repl` und ist damit ein **Superset** der
Batch-Fähigkeiten.

### Beispiel: Coding-Swarm — ein Software-Dev-Team als Agent-Schwarm

[`examples/coding_swarm`](examples/coding_swarm/README.md) baut aus dem `task`-Tool und
Markdown-Rollen (`--agents`) ein ganzes Entwicklungsteam: ein **Tech-Lead-Orchestrator**
delegiert an **architect** (read-only Analyse), **developer** (Umsetzung),
**tester** und **reviewer** (parallel, beide read-only) und iteriert auf deren Befunde —
komplett aus Daten, ohne neuen Framework-Code. Dasselbe Team läuft headless gegen die
Benchmarks in [`../agent_benchmarks`](../agent_benchmarks/README.md) (SWE-bench Lite,
Terminal-Bench 2.0, Aider Polyglot) via `AGENTKIT_SWARM=1`. Eine Offline-Demo der
kompletten Verdrahtung: `cargo run --example coding_swarm --no-default-features`. Das
README diskutiert auch die Alternativen (deterministische Pipeline, fester Peer-Schwarm
in eigenem Code) und wann welche Form die richtige ist.

### Beispiel: GitHub Action — Review und Issue-Fix im Workflow

[`examples/github_action/`](examples/github_action/README.md): die Action aus `action.yml` im
Repo-Wurzelverzeichnis lädt das Release-Binary und führt einen Auftrag im Workflow aus. Zwei
Workflows zum Kopieren: ein nur lesendes PR-Review als Kommentar und ein Issue-Fix, der per
Label startet und einen Pull Request öffnet.

### Beispiel: PR-Review — GitHub und Azure DevOps

[`examples/pr_review`](examples/pr_review/README.md) zeigt PR-Reviews mit agentkit:
lokal über die eingebauten read-only **git-Tools** (`git_status`/`git_diff`/`git_log`/
`git_show` — ohne Shell-Freigaben), für PR-Metadaten und Kommentare über MCP — den
offiziellen **GitHub MCP Server** oder Microsofts **Azure DevOps MCP Server**
(`@azure-devops/mcp`). Dazu eine `pr-reviewer`-Rolle für das `task`-Tool und ein
`--profile` für strukturierte JSON-Reviews in Pipelines.

## Context-Management für lange Läufe — ctxman (Feature `ctxman`)

Für lange Coding-Sessions und große Reviews reicht die naive Compaction nicht: sie ist
verlustbehaftet und wirft irgendwann Relevantes weg. Mit dem Feature `ctxman` übernimmt
der Rust-Port aus [`../ctxman_rs`](../ctxman_rs) das Kontext-Management
(`--ctx DIR`, Budget via `--ctx-budget N`):

- **Watermarks.** By default, minor collection starts at 60% of the budget.
  It moves large tool results into a blob store and leaves a summary and
  reference in the context. At 80%, major collection summarizes older content.
  With `--ctx DIR`, promoted facts go to `DIR/facts.jsonl` in the
  `LongTermMemory` format.
- **Page Fault:** über das Tool `expand_context_ref` holt sich das Modell ausgelagerte
  Inhalte bei Bedarf vollständig zurück.
- **Snapshot-Resume:** der komplette Kontext (inkl. Blob-Referenzen) liegt als
  `DIR/snapshot.json` — ein Neustart macht exakt dort weiter. Die Policy ist dabei
  **eingefroren** (ctxman-Spec): `--ctx-policy`/`--ctx-budget` wirken nur auf eine
  NEUE Session; bei Resume weist eine Meldung darauf hin.
- **With `--session`, the session file decides.** `DIR/snapshot.history.json` notes which
  message history the snapshot mirrors. If the file holds another one (after a run
  with `--no-ctx` or `--tools`, an edit, or state of an older version without the
  note), the context is rebuilt from the file in full; earlier summaries and
  externalizations are lost. If the session file is missing, the state agentkit
  keeps for the session itself starts fresh, while an explicit `--ctx DIR` goes on.
- **Eigene Lebensdauer für Tool-Ergebnisse:** `tool_result` lebt 12 Züge statt der
  2 aus der ctxman-Spec-Policy. Die Spec-Zahl stammt aus einer anderen Domäne; ein
  Coding-Agent liest eine Datei und arbeitet mehrere Züge daran, und war der Inhalt
  dann weg, las er sie erneut. Gemessen im SWE-bench-Lauf `ctxfix-25`: 280
  wiederholte `read_file`-Aufrufe auf dieselbe Datei, Median-Abstand 3 Züge, 56 %
  jenseits der alten TTL; in einem Explorer waren 567 von 649 KiB Kontext
  Dubletten. Teurer wird der Kontext dadurch nicht — `tool_result` ist
  externalisierbar, große Ergebnisse wandern weiter in den Blob Store und bleiben
  als Ref-Hinweis erreichbar, statt ganz zu verschwinden. Über `--ctx-policy`
  überschreibbar.
- **The task of a run does not expire.** The ctxman spec evicts user messages
  after 40 turns. A turn is one model call, so a run with more calls than that
  lost its own task, without a summary. The user messages of the current run now
  leave only through the Major GC, which summarizes them. Those of earlier runs
  expire as in the spec, together with the answers to them.
- **TTL evictions in batches.** Between Soft and half way to Hard, agentkit
  does not evict each expired result on the turn it expires. It waits until
  the oldest expired segment is 4 turns past its TTL and then evicts all
  expired ones in one Minor GC. Every eviction changes the history in the
  middle, so the provider's prompt cache can only reuse what comes before it.
  Measured in `tests/ctx_prefix_stability.rs`: without batching the request
  prefix broke on 26 of 28 turns above Soft, with batching on 6 of 28. An
  expired result stays at most 3 turns longer, never shorter. Lossless
  externalization still runs at once, and that GC run also evicts every
  expired segment; a large result on every turn therefore still changes the
  history every turn. From half way to Hard on, and at Emergency, `/compact`
  or over budget, expired segments go at once. A turn that jumps into Hard
  first evicts the deferred segments; the lossy Major GC runs only if the
  context is still at Hard after that.
- **Policy konfigurierbar (`--ctx-policy FILE`):** ein partielles JSON-Overlay über
  die Default-Policy — nur die angegebenen Felder werden überschrieben, Objekte
  rekursiv gemergt. Unbekannte Felder und inkonsistente Watermarks (soft < hard <
  emergency ≤ 1) sind harte Fehler statt stiller No-ops. Beispiel:

  ```json
  { "watermarks": { "soft": 0.5 },
    "kinds": { "tool_result": { "ttl_turns": 5 } },
    "compaction": { "max_share": 0.4 },
    "tokenizer": "o200k" }
  ```

- **Echte Token-Zählung (Feature `tiktoken`):** der Policy-Wert `tokenizer` wählt
  den Counter wirklich aus — `heuristic` (Zeichen/4), `o200k` (GPT-4o/5-Familie)
  oder `cl100k`. Mit Feature `tiktoken` ist `o200k` der Default (Release-Builds
  aktivieren es); ohne Feature bleibt es ehrlich bei `heuristic`.
- **Separates Compaction-LLM (`--ctx-compaction-model NAME`):** Summarization und
  Fact-Extraction laufen über ein eigenes (günstiges) Modell — bei Azure der
  Deployment-Name, sonst der OpenAI- bzw. Anthropic-Modellname, aus derselben
  Provider-Umgebung. A provider named with `--provider` also gets the compaction.
  It applies to the main agent, with and without a session; helpers compact with
  their own model. Ohne das Flag übernimmt das Agent-LLM, und `compaction.model` in der Policy
  trägt dessen echtes Label (die irreführenden Beispielwerte der Spec-Vorlage —
  `"claude"`-Tokenizer, `"claude-haiku"`-Modell — werden nicht mehr geschrieben).
- **Retention by content type.** For successful `read_skill` and `task` results
  of at least 400 characters, ctxman keeps a small `tool_result` paired with the
  call and stores the content separately. The default policy can evict
  `skill_content` after eight turns. Sub-agent results (`task`) have no expiry
  because they are expensive to reproduce. MCP resources stay in the paired
  tool result at every size so the model sees external text as tool output.
  Hosts can use `decision` for their own segments.

```bash
cargo install --path ../agentkit_app --bin agentkit --features "pdf tui ctxman tiktoken"
agentkit --ctx .agentkit-ctx "Reviewe main..HEAD, Datei für Datei."
agentkit --ctx .agentkit-ctx --ctx-policy policy.json --ctx-compaction-model gpt-5.4-nano --tui
```

Ohne das Feature bleibt alles beim Alten (naive Compaction + `--session`-Persistenz);
`--ctx` weist dann per Warnung auf das fehlende Feature hin. Nicht verdrahtet (bewusst):
die `retention`-Felder der Policy — der Blob-Sweep ist im ctxman-Port nicht enthalten
(siehe dessen README, „Bewusste Unterschiede").

## MCP — Tools über das Model Context Protocol

Der Agent kann Tools von externen **MCP-Servern** beziehen (stdio-Transport, JSON-RPC) —
für den Haupt-Agenten **und** die Sub-Agenten (`task`-Tool). Die Server werden
deklarativ in einer `.mcp.json` beschrieben (Claude-Code-Format) und je Agent
**ein-/ausschaltbar** — statisch per Flag im Pipe-Modus, live im REPL/TUI.

```jsonc
// .mcp.json (im Workspace oder CWD — wird automatisch gefunden)
{
  "mcpServers": {
    "git":  { "command": "uvx", "args": ["mcp-server-git", "--repo", "."] },
    "fs":   { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."],
              "env": { "FOO": "bar" } },
    "extra":{ "command": "node", "args": ["server.js"], "disabled": true },
    "azure":{ "command": "npx", "args": ["-y", "@azure/mcp"],
              "tools": ["group_list", "storage_blob_list"] }
  }
}
```

Die Server-Tools erscheinen **namespaced** als `mcp__<server>__<tool>` (keine Kollision
mit lokalen Tools). Auto-Discovery sucht `.mcp.json` (dann `mcp.json`) im Workspace und
CWD; ein expliziter Pfad geht via `--mcp-config FILE`.

**Resources.** When an enabled server advertises `resources` during initialization,
the hub adds one read-only tool, `mcp_resource`, shared by all such servers.
No documents or catalogs are fetched at startup.

| Tool arguments | Result |
|---|---|
| `{}` | List resources by server. If one server fails, its error appears alongside the other results. |
| `{"server":"docs"}` | List just the resources from `docs`, including URIs and available metadata. |
| `{"server":"docs","uri":"mem://guide"}` | Read the URI on `docs`. You can omit `server` if only one server offers resources. |

The tool rejects unknown arguments before contacting a server. It returns text
in server order. For binary items it shows the URI, MIME type and decoded size.
The 16,000-character limit applies to lists, reads and errors. A truncated
result keeps the beginning and ends in `…[truncated]`.
Listing stops fetching pages once the result fills up. To narrow a long list,
specify a server. Dry runs and read-only roles can use the tool. A server's
`"tools"` filter applies to its own tools. Use `/mcp off <name>` to remove that
server's resources or omit `mcp_resource` from a `--tools` selection to hide the
tool from the agent and its delegates. After a reconnect, the hub uses the latest
capabilities when it rebuilds a registry. Retry reports count the shared tool
when the server provides resource access through it.

For library callers, `MCPClient::list_resources()` returns the raw descriptors
from all pages of `resources/list`. `MCPClient::read_resource(uri)` returns the
raw `contents` array from `resources/read`, including base64 blobs. Both check
the current session's resource capability and follow the restart rules below.
Resource templates, subscriptions and `list_changed` notifications are unsupported.

**Prompts.** Library callers can use either transport when the current server
session advertises a `prompts` object. The client checks this capability again
after a restart. It fetches no prompts at startup and registers no prompt tool.

- `MCPClient::list_prompts()` returns raw `prompts/list` descriptors in server order. All pages
  share one deadline. A missing, non-string or blank name stops the list before
  the client follows the next cursor.
- `MCPClient::get_prompt(name, &arguments)` calls `prompts/get` directly.
  Supply a `BTreeMap<String, String>` of argument values. An empty map omits
  `arguments`. The server checks required arguments. The result retains the
  optional description and the ordered `messages` array. The client checks
  for a `user` or `assistant` role and a string content type on each message.
  Inspect the server's block payloads before using them.

On stdio, tool, resource and prompt lists reject cursors longer than 2,048
bytes after JSON escaping, excluding the surrounding quotes. This bounds the
server-supplied data sent back with the next page request.

**Servers reached by URL** (Streamable HTTP) use `"url"` instead of `"command"`;
static request headers (for example a token) go into `"headers"`. The transport is
the Cargo feature `mcp-http`, which the default `openai` feature switches on (same
`ureq` dependency). A build without it reports a URL entry as unsupported instead of
trying to start the URL as a program.

```jsonc
{ "mcpServers": { "hosted": { "url": "https://example.com/mcp",
                              "headers": { "Authorization": "Bearer <token>" } } } }
```

The client does not support the legacy HTTP+SSE transport (`"type": "sse"`),
the optional server-to-client `GET` stream, resuming a broken event stream
(`Last-Event-ID`) or OAuth. Header values are sent as written (no
environment expansion) and never printed. `Mcp-Session-Id` and `MCP-Protocol-Version`
belong to the transport: configured values are not sent, and agentkit warns about them
at the start. A URL server answers each request as one
JSON body or as an event stream. The client answers server requests on both
transports the same way: `ping` with `{}`, every other request with `-32601` ("Method
not found"); notifications are dropped. Over HTTP the answer to a request inside an
event stream is a `POST` of its own, sent in the background while the stream is read
on, within the call's timeout (at most 8 answers in flight per session, more are
dropped). When the last handle on a URL server's session is gone (every clone of its
`MCPClient` and every tool it registered in a `ToolRegistry`), the client ends the
session with `DELETE` and the `Mcp-Session-Id`, waiting at most 2 seconds per server,
connect included; a `405` (the server does not let clients end sessions) and any
error are ignored. A session the server already ended gets no `DELETE`, nor does one
whose process exits without unwinding (for example the `agentkit --timeout` watchdog
or a second Ctrl-C); the server then ends it on its own expiry.

Pro Server lässt sich zusätzlich ein **Tool-Filter** setzen: `"tools": ["a", "b"]` ist
eine Allowlist — fehlt sie oder ist sie leer, sind alle Tools des Servers aktiv. Ein
Eintrag, den der Server gar nicht anbietet (Tippfehler), fällt beim Start als `[WARN]`
auf, statt still zu verschwinden.

Zusätzlich zur Projekt-/expliziten Config gibt es eine **benutzerweite** Ebene:
`<config_dir>/.mcp.json` (`~/.agentkit/.mcp.json` bzw.
`%USERPROFILE%\.agentkit\.mcp.json`, `$AGENTKIT_HOME` überschreibbar). Diese Ebene
wird **immer** mit der Projekt-/expliziten Config gemerged — bei gleichem
Servernamen gewinnt die Projekt-/explizite Ebene. Nur `--no-mcp` schaltet beide
Ebenen komplett ab.

```bash
agentkit --mcp-config .mcp.json "Nutze das git-Tool und fasse die letzten Commits zusammen"
agentkit --mcp git "…"        # Allowlist: nur den Server 'git' aktiv (mehrfach möglich)
agentkit --no-mcp "…"         # MCP komplett aus
```

**Enable/Disable**

- **Pipe/One-shot (statisch):** Ohne `--mcp` sind alle nicht als `"disabled": true`
  markierten Server aktiv. `--mcp NAME` schaltet eine **Allowlist** (nur die genannten),
  `--no-mcp` alles ab. `--dry-run` blockiert zusätzlich zerstörerische MCP-Aufrufe.
- **REPL (live):** `/mcp` lists the servers with their state (with an active tool filter
  as `<active>/<offered> tools`); `/mcp on <name>` and `/mcp off <name>` switch one for
  the running agent (no restart). `/mcp tools <name>` lists the tools of ONE server with
  their state; `/mcp on <name> <tool>` and `/mcp off <name> <tool>` switch a single tool;
  both take effect at once, without a reconnect. `/mcp retry [<name>]` connects servers
  that failed at start again (see below).
- **TUI (live):** **F2** opens the MCP panel: `↑↓` select, `Space` switches, `r` retries
  the selected server that is not connected; `/mcp retry [<name>]` does the same from the
  input line. The title bar shows `MCP <active>/<total>`.

Under the hood a shared `McpHub` holds one connection per server, set up at start;
toggling only flips an atomic `enabled` flag per server. The main agent is rewired from
its MCP-free base registry, newly spawned sub-agents read the current state directly. MCP
stays **synchronous** (no async runtime): the stdio transport is line-delimited JSON-RPC,
and a reader thread routes replies by `id`, so several requests to one server can be in
flight at once. A dedicated writer sends messages from a bounded queue.
The request timeout covers time in the queue, the write and the reply.
A request that times out while still queued is skipped. A write that has
already started may finish after the caller times out.

A stdio server does not get the Ctrl-C that stops the current turn: it runs in a process
group of its own. When agentkit is killed or exits by force, the operating system ends the
server too. Two exceptions: on Unix a process that left the group (`setsid`) lives on, and
if the system refuses the tie (guard process or Job Object), the server starts without it
and only sees the end of its stdin.

When a stdio server exits or closes stdout, the next tool, resource or prompt
request starts it again with the same command and a new handshake. The
server's code may have changed since the start (an agent can
edit it), so it needs the same approval as `run_shell`: the approval prompt shows the
command line, `-y` and the persistent allow list apply as for a shell command, and a
headless run without either keeps the server down with an error. Library callers
enable restarts with `MCPClient::set_restart_approval` or `McpHub::set_restart_approval`.
`build_coding_agent` passes its `run_shell` approval. When several agents share one
`McpHub` (the sessions of `agentkit acp`), the agent whose call needs the restart is
asked, also for calls of its sub-agents and swarm members. The restart limit is shared by
all of them, as they share the connection. A client registered with `MCPClient::register`
is asked only through its own `set_restart_approval`. Without approval the server
stays down. The old process and everything it started are ended before the new one
starts, so a server behind `npx`, `uvx` or `sh -c` does not stay behind; the client waits
up to 2 s for their end. Not covered: on Unix a process that left the process group
(`setsid`), and, if the system refused to tie the server to agentkit, what a wrapper left
running that has already exited. At most three restarts without a successful tool,
resource or prompt call in between, then the server stays down with an
error naming it. A cancelled run does not wait for or start a restart. The call that
was running when the server died returns an error and is never repeated, since it may
already have had an effect. The tool list stays as loaded at connect: a tool the
restarted server no longer offers, or offers with other annotations (`readOnlyHint`,
`destructiveHint`, ...) or another input schema, returns an error naming server and
tool, because dry run and read-only roles were decided from the old definition.
`serverInfo` and `capabilities` on `MCPClient` stay those of the first handshake.

A URL server (Streamable HTTP) signals an expired session with `404 Not Found`
on a request that carried its `Mcp-Session-Id`. The next tool, resource or prompt
request first runs a fresh `initialize` on the same URL with the same headers.
The call that got the `404` returns an error and is never sent again. No
approval is asked, since no local code runs. The bound (three new sessions without a
successful call in between, so ended idle sessions do not add up), the fixed tool
list and the cancel behaviour are those of a stdio restart; a run cancelled while the new session is negotiated sends no call. A stop
during a call returns at once, as on stdio: the server gets `notifications/cancelled`
and its late answer is dropped. A call that hits its timeout sends the same notification
with the reason `timeout`. While four stopped calls still wait for a server that does
not answer, further calls to it are refused with an error. Any other
HTTP error, also one that reaches a call in flight on the ended session, and a `404`
without a session id, stays a plain error of that call. Redirects are still not
followed, and errors carry only the status, never the URL or the server's error page.
Errors name a URL server by its configured name; `MCPClient::connect_http` without a
name uses scheme and host only, since a hosted server's path can carry a credential.

A server whose first connect failed (command missing, crash or timeout in the handshake)
has no tool list, so no call can reach it and no call starts it. It connects again in
two ways, both before a run and never during one, so a run's tool list stays fixed:

- **Explicitly:** `/mcp retry [<name>]` in the REPL and the TUI (TUI panel: `r`), for the
  named server or every server that failed at start and is not connected. The user's
  command is the approval. A server the start did not try (library hub built without
  `connect_all`) is not retried.
- **Once before the next run:** when the user starts a task, every server that failed
  at start and that is meant to be on (the start configuration wanted it and the user did
  not switch it off with `/mcp off`) gets one retry, after the same approval as a restart
  (command line shown, `-y` and the allow list apply; URL servers start no local code and
  are not asked for). Without an approval callback nothing is tried. The task's prompt and
  strategy (plan mode) are fixed before the retry, so an answer to its approval cannot
  change them. Esc or Ctrl+C (TUI), Ctrl-C (REPL) during the retry cancels the task; the
  handshake itself runs to its end.

Both count against one bound of three retries per server and session. A server that
connects joins with the same rules as at start: its `tools` allowlist applies, and it is
switched on only if it is meant to be on; the frontend rewires the agent, so its tools are
there from the next turn (with the retry before a run: in that run) and a line tells the
user, or says that none of its tools is active when the allowlist or the tool filter
leaves none. Nothing is replayed: no call to a never-connected server was ever
sent. Library users call `McpHub::retry` and `McpHub::retry_before_run` and rewire
afterwards; `McpServer::connection` and `McpServer::last_error` give the current state,
while the fields `client` and `error` keep the result of the start. One-shot runs,
`acp` and `mcp-serve` do not retry.

## TUI — interaktives Terminal-UI

Ein vollwertiges Terminal-UI für den Agenten (`agentkit --tui`, Feature `tui`). Es ist
**nur ein weiterer Consumer** des bestehenden Event-Stroms: Der Agent läuft in einem
Worker-Thread und ruft `run_on_bus`; das UI abonniert den `EventBus` und rendert
Schritte, Tool-Calls und gestreamte Tokens live. `Esc` setzt den kooperativen
Stop-Knopf (`Cancel`). Kein async-Runtime — nur `ratatui` als Extra-Abhängigkeit
(crossterm kommt re-exportiert über `ratatui::crossterm`), und nur wenn das Feature
aktiv ist; der Standard-Build bleibt schlank.

Mit echtem LLM ist das TUI der **volle Coding-Agent** (wie das CLI): Sandbox-Tools
inkl. `glob`/`grep`, Skills, Plan, das `task`-Tool für Sub-Agenten und das `swarm`-Tool,
mit dem der Agent sich zur Laufzeit einen ganzen Agenten-Schwarm baut (siehe
[`../agentkit_swarm`](../agentkit_swarm/README.md#dynamischer-schwarm-zur-laufzeit--das-swarm-tool)). Da `ratatui`
das Terminal belegt, läuft die `run_shell`-Freigabe nicht über stdin, sondern über
einen **In-TUI-Dialog**; mit **Shift-Tab** (oder `Ctrl-Tab`) schaltet man reihum zwischen
*Nachfragen*, *Auto-Freigabe* und *Plan* um — wie der Permission-Mode in der Claude-Code-CLI
(Modus PLAN: siehe „Bewusste Unterschiede zu Python").

Die Executable liegt in [`../agentkit_app`](../agentkit_app) (siehe oben), das UI selbst
in `src/tui.rs` dieses Crates:

```bash
cargo run --manifest-path ../agentkit_app/Cargo.toml --features tui -- --tui                        # mit Azure/OpenAI (Default)
cargo run --manifest-path ../agentkit_app/Cargo.toml --no-default-features --features tui -- --tui  # nur Demo-Modus (kein Netz)
cargo run --manifest-path ../agentkit_app/Cargo.toml --features tui -- --tui --demo                 # Demo-Modus erzwingen
# oder die installierte Executable:
agentkit --tui -w . --skills ./skills
```

Optionen wie im CLI: `-w/--workspace`, `--skills`, `--agents`,
`--no-subagents`, `--max-steps`, `-y/--yes` (Freigabe initial auf AUTO), `--mode
nachfragen|auto|plan` (Startmodus), `-s/--strategy`
sowie `--ctx DIR`/`--ctx-budget N`/`--ctx-policy FILE`/`--ctx-compaction-model NAME`
(ctxman-Kontext-Management, Feature `ctxman` — beim Start bestätigt eine Verlaufs-Notiz
die Aktivierung samt Tokenizer; bei Resume weist sie auf die eingefrorene Policy hin).
Konfiguration wie im CLI (`.env` im Arbeitsverzeichnis, sonst `~/.agentkit/config.json`).
LLM-Auswahl (ohne `--demo`): `AZURE_OPENAI_*` → Azure, sonst `OPENAI_API_KEY` oder
`OPENAI_BASE_URL` (+ optional `OPENAI_MODEL`) → OpenAI bzw. lokaler OpenAI-kompatibler
Server, sonst `ANTHROPIC_API_KEY` → Anthropic, sonst der netzfreie **Demo-LLM**.

Press `Enter` to submit a task or queue it for the next turn. Press `F4` to send
text to the running agent. Use `Esc` to cancel, `Shift-Tab` to change modes,
`Ctrl-C` to quit and `↑↓/PgUp/PgDn/End` to scroll. The TUI accepts `--mcp-config`,
`--mcp` and `--no-mcp`. Press `F2` to enable or disable MCP servers.

**`/context`** (Alias `/ctx`) zeigt die aktuelle **Kontext-Belegung** des Agenten —
visuell wie in der Claude-Code-CLI als farbiges Raster plus textuelle Legende: pro
Abschnitt (System-Prompt, Tool-Schemas, User-Nachrichten, Assistant-Antworten,
Tool-Aufrufe, Tool-Ergebnisse, …) die geschätzten Tokens, der Anteil am Budget und
die Anzahl der Einträge, dazu Summe, Budget und freier Platz. Ohne ctxman zählt die
Zeichen/4-Heuristik über die `ShortTermMemory`; mit aktivem Context-Management
(Feature `ctxman`, `--ctx`) kommen die Zahlen aus den ctxman-Segmenten — inklusive
Hinweisen, wie viele Segmente extern ausgelagert bzw. kompaktiert sind. Der Befehl
wird lokal beantwortet (kein Modell-Call). Datenbasis ist `context_report(&agent)`
aus `src/app.rs` — auch für eigene Frontends nutzbar.

Die Belegung sagt, WIE VIEL im Kontext steht. Was tatsächlich drinsteht, zeigen die
Erweiterungen desselben Befehls:

| Befehl | zeigt |
|---|---|
| `/context alles` | eine Zeile je Nachricht: Nummer, Rolle, Tokens, Anfang des Inhalts |
| `/context <n>` | Nachricht `n` vollständig und roh (JSON) |
| `/context <agent>` | dasselbe für einen **Sub-Agenten** oder ein Schwarm-Mitglied (nur TUI) |

Den Kontext eines Sub-Agenten gäbe es sonst nirgends: er stirbt mit dem Tool-Aufruf,
der ihn erzeugt hat. Deshalb legt **jeder** Agent am Ende seines Laufs einen
`context_snapshot`-Datensatz auf den Bus ([`CONTEXT_SNAPSHOT`], `Agent::run_on_bus`) —
das TUI schneidet ihn mit, der Trace schreibt ihn, und **agentkit-viz** zeigt ihn im
Kontext-Reiter für jeden Agenten des Laufs. Geschickt wird nur der Zuwachs seit dem
letzten Datensatz (`messages_from`), sonst wäre ein langes Gespräch quadratisch.

Der Datensatz kommt nicht nur am Ende, sondern auch **vor jedem Modell-Call** (mit
`step`) — erst damit sieht man, wie der Kontext während eines Laufs wächst und wann
eine Verdichtung ihn wieder schrumpfen lässt (nach einer Verdichtung geht der Verlauf
ab `messages_from = 0` neu raus). Mit ctxman trägt er zusätzlich jedes Segment
einzeln samt Zustand (live/ausgelagert/verdichtet/verdrängt) und Policy (`ctx`), und
die GC-Ereignisse der Session (`segment_externalized`, `compaction_completed`,
`watermark_crossed`, …) gehen je Schritt als [`CTX_EVENTS`]-Datensatz auf den Bus,
together with `compaction_failed` (`level`, `error`) from agentkit when a GC fails —
vorher landeten sie nur in `<ctx>/events.jsonl`, bei Helfern ohne `state_dir` nirgends.
Daraus baut der Kontext-Reiter von agentkit-viz Speicherkarte, Token-Verlauf und
GC-Strom. Python kennt beides nicht; es ist reine Diagnose neben dem Ereignisstrom und
ändert am Loop nichts.

The whole history also goes out again (`messages_from = 0`) after `/compact` without
ctxman and after a loaded history was adopted (`Agent::adopt_history`). Without ctxman the
record's `report` counts the whole history once at the start of a run and after that only
the messages that are new since the previous record, so a step no longer reads the whole
history (#313).

## Performance: Rust vs. Python

Die Benchmarks messen **reinen Framework-Overhead** mit einem FakeLlm (kein Netz —
bei echten Calls dominiert die LLM-Latenz und ist für beide identisch). Beide Seiten
fahren **dieselben Szenarien mit denselben Iterationszahlen**; die Token-Zählung
nutzt beidseitig den `len//4`-Fallback (kein tiktoken).

```bash
python3 ../benchmarks/compare.py          # baut Rust-Release + führt beide aus
python3 ../benchmarks/compare.py --scale 0.2   # schneller
```

Beispiel-Lauf (Linux, Python 3.11; vollständige Tabelle in
[`../benchmarks/RESULTS.md`](../benchmarks/RESULTS.md)):

| Szenario | Python | Rust | Speedup |
|---|---:|---:|---:|
| Agent-Loop (1 Tool + Antwort) | 17.6 µs | 6.4 µs | 2.8× |
| 8 parallele Tool-Calls | 876 µs | 261 µs | 3.4× |
| Tool-Dispatch (Registry.call) | 271 ns | 105 ns | 2.6× |
| Token-Zählung (20 Msgs) | 2.03 µs | 430 ns | 4.7× |
| Skill-Frontmatter parsen | 1.15 µs | 220 ns | 5.3× |
| JSON dump+parse | 4.72 µs | 1.18 µs | 4.0× |

**Geometrisches Mittel ≈ 3.6× schneller.** Einordnung:

- Rechenlastige, allokationsarme Pfade (Token-Zählung, Frontmatter-Parsing) profitieren
  am stärksten (~5×).
- Der volle Agent-Loop liegt niedriger (~2.8×): Ein großer Teil ist `serde_json`-Value-
  Allokation/-Klonen und Thread-Aufbau — beide Sprachen allozieren hier. Dafür ist
  die Speichernutzung in Rust deutlich kompakter und ohne GC-Pausen.
- Bei **echten** LLM-Calls verschwindet dieser Overhead im Netzwerk-Rauschen — der
  Rust-Vorteil zählt v. a. bei hohem Tool-/Event-Durchsatz, vielen parallelen
  Sub-Agents und vorhersagbarer Latenz (kein GC).

### Cost of the per-step context record (`bench snapshot`)

Every model step builds a `context_snapshot` record, whether or not anyone listens.
`bench snapshot` measures what that costs at 50, 500 and 2,000 history messages, next to
the non-LLM time of a whole step (a real coding agent against a scripted model that
serializes the request body like the HTTP clients do):

```bash
cargo run --bin bench --release --no-default-features -- snapshot                    # without ctxman
cargo run --bin bench --release --no-default-features --features ctxman -- snapshot  # adds the ctxman rows
```

It prints a table on stderr and one JSON line (`{"lang":"rust","snapshot":[...]}`) on stdout,
and checks the decision rule of #313 at 500 messages: optimize only if the record costs
more than 5 % of the non-LLM step or more than 10 ms at p95.

Example run (Windows, release build, p50 in µs; issue #313). `Step` is the non-LLM time of
a whole step, `Record` the time of the record in the loop, `Full count` what a full count of
the history (`context_report`) costs, which the record paid in every step before #313:

| Mode | Messages | Step | Record | Full count | Share of the step |
|---|---:|---:|---:|---:|---:|
| without ctxman | 50 | 218 | 28 | 41 | 13 % |
| without ctxman | 500 | 1,094 | 29 | 167 | 2.7 % |
| without ctxman | 2,000 | 4,249 | 43 | 648 | 1.0 % |
| ctxman | 50 | 549 | 216 | – | 39 % |
| ctxman | 500 | 4,139 | 1,702 | – | 41 % |
| ctxman | 2,000 | 18,692 | 7,107 | – | 38 % |

- The loop runs a few steps around each size (`range` in the table of `bench snapshot`);
  the parts are timed on an agent with exactly that many messages.
- Without ctxman the full count of the history was most of the record. It is now counted
  once per run and after that only for the new messages of a step, which brings the record
  below the threshold. At 50 messages the share is higher only because the whole step is
  short.
- The schema fingerprint costs about 10 µs per step (under 1 % of a step); it is not cached.
- With ctxman the record is dominated by the details of every segment (`ctx`, about
  1.6 ms at 500 messages, 148 KB of trace per step), and it is above the threshold of #313.
  Making that cheaper means sending only changed segments, which changes the per-step
  trace contract and the viewer; that is a separate decision, not part of this change.

### TUI frame time (#314)

The TUI redraws after every batch of agent events and key presses (the loop polls every
50 ms), and on every 100 ms spinner tick while the agent runs. Text deltas that queue up
between two frames are applied one after another, then drawn once. The transcript keeps
its whole scrollback. An ignored test measures one frame at about 1,000, 10,000 and 50,000
transcript lines (120x40, a session of streamed markdown answers and tool lines):

```bash
cargo test --release --no-default-features --features tui --lib frame_time -- --ignored --nocapture
```

Decision rule of #314: cache the wrapping only if a frame takes more than 16 ms (one frame
at 60 Hz) at 10,000 lines. Before the change every frame cloned and wrapped the whole
transcript to count its rows and to find the visible part. Measured on Windows, release
build, p50 in ms:

| Lines | Idle frame | Scrolled up | Previous transcript | Streaming frame |
|---:|---:|---:|---:|---:|
| 1,012 | 0.33 | 0.34 | 9.15 | 1.52 |
| 10,010 | 0.39 | 0.41 | 96.9 | 2.11 |
| 50,006 | 0.34 | 0.34 | 513 | 1.50 |

- `Previous transcript` is the transcript part of every frame before #314 on the same
  transcript, as the test still runs it: clone and wrap everything, and past 65,535 rows
  clone again and wrap the leading lines once more to drop the hidden ones. The rest of a
  frame costs about what `Idle frame` costs. At 10,000 lines its p95 was 122 ms, so the
  cache was built.
- The transcript (`src/tui/transcript.rs`) now keeps the running row count of every line
  for the last width. A frame wraps only lines that are new or changed since the previous
  frame and clones and renders only the lines in view. Every write to the transcript drops
  the cached rows from the first changed line on; a new width wraps everything once.
- `Streaming frame` appends one token to a 200-line answer at the end of the transcript
  (201 more lines) and draws: the answer is parsed as markdown again and its lines are
  wrapped again on every delta, so its cost grows with the length of the answer, not of
  the transcript. When several deltas queue up before a frame, each delta pays the parse
  once and the frame is drawn once.
- No line is dropped: the scrollback stays complete, and scrolling to the top still shows
  the first line.
