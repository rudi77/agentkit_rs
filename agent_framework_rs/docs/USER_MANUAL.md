# agentkit — Benutzerhandbuch

Ein praktisches Handbuch für **Endanwender**, die das `agentkit`-Kommando im Terminal nutzen —
für einzelne Aufgaben und für **komplette Workflows** in PowerShell oder Bash (wie den
Accounts-Payable-Prozess). Du brauchst dafür **keine Programmierkenntnisse in Rust** und musst
nichts über die interne Bibliothek wissen. Alles hier bezieht sich auf das Kommando.

> Kurzformel: **Ein Agent ist ein Sprachmodell (LLM) in einer Schleife mit Werkzeugen.**
> agentkit ist zugleich ein **Coding-/Automations-Agent** und ein **Unix-Filter**, den du mit
> Pipes zu beliebigen Abläufen zusammensteckst.

---

## Inhalt

1. [Was agentkit ist und kann](#1-was-agentkit-ist-und-kann)
2. [Installation](#2-installation)
3. [LLM-Zugang einrichten (.env, Provider, Demo)](#3-llm-zugang-einrichten)
4. [Die Betriebsarten](#4-die-betriebsarten)
5. [Die Werkzeuge des Agenten](#5-die-werkzeuge-des-agenten)
6. [Der Unix-Filter-Vertrag: stdin, stdout, stderr, Exit-Codes](#6-der-unix-filter-vertrag)
7. [Optionen-Referenz](#7-optionen-referenz)
8. [Strategies and tool access](#8-strategien)
9. [Sub-Agenten und Rollen (`task`, `--agents`)](#9-sub-agenten-und-rollen)
10. [Skills (`--skills`)](#10-skills)
11. [Gedächtnis (Wissensgraph, `--session`, `--ctx`)](#11-gedächtnis)
12. [MCP: externe Werkzeug-Server](#12-mcp-externe-werkzeug-server)
13. [Sicherheit](#13-sicherheit)
14. [Workflows bauen — das Kochbuch](#14-workflows-bauen--das-kochbuch)
15. [Vollständiges Mini-Beispiel](#15-vollständiges-mini-beispiel)
16. [Profile (`--profile`)](#16-profile)
17. [REPL-Befehle und TUI-Tasten](#17-repl-befehle-und-tui-tasten)
18. [Shell-Completions](#18-shell-completions)
19. [Fehlerbehebung (FAQ)](#19-fehlerbehebung-faq)
20. [Anhang: Referenztabellen](#20-anhang-referenztabellen)

---

## 1. Was agentkit ist und kann

agentkit bekommt eine Aufgabe in natürlicher Sprache und arbeitet sie selbstständig ab. Dabei
darf es **Werkzeuge** benutzen: Dateien lesen/schreiben, Verzeichnisse durchsuchen,
Shell-Befehle ausführen, PDFs auslesen, Teilaufgaben an Sub-Agenten delegieren u. v. m. Der
Ablauf ist immer derselbe:

```text
solange das Modell ein Werkzeug aufrufen will:
    Werkzeug ausführen  ->  Ergebnis anhängen  ->  Modell erneut fragen
sonst:
    finale Antwort ausgeben
```

Typische Einsätze:

- **Einmal-Aufgaben:** „Fasse diese Log-Datei zusammen“, „Schreibe ein Python-Skript, das …“.
- **Interaktives Arbeiten** an einem Projekt (REPL oder Terminal-UI).
- **Automations-Bausteine** in Skripten: eine Rechnung extrahieren, Text klassifizieren,
  Daten nach JSON umwandeln, Reports erzeugen — als Teil einer Pipe.

Weil sich agentkit an die klassischen Terminal-Konventionen hält (stdin/stdout/stderr,
Exit-Codes), kannst du es mit `|`, `>`, `&&`, Schleifen usw. zu **beliebig großen Workflows**
kombinieren — genau wie `grep`, `jq` oder `curl`.

---

## 2. Installation

Voraussetzung: [Rust/Cargo](https://rustup.rs). Danach:

```bash
# Mit PDF-Support und Terminal-UI (empfohlen):
cargo install --path agentkit_app --bin agentkit --features "pdf tui"

# Minimal (ohne TUI), PDF behalten:
cargo install --path agentkit_app --bin agentkit --features pdf
```

Die Executable landet in `~/.cargo/bin` (Windows: `%USERPROFILE%\.cargo\bin`) — dieses
Verzeichnis muss im `PATH` liegen (rustup richtet das normalerweise ein). Prüfen:

```bash
agentkit --version
agentkit --demo "Was ist 17 + 25?"     # netzfreier Demo-Modus, kein API-Key nötig
```

Prebuilt release binaries (Linux, Windows, macOS) are attached to the GitHub releases; see `INSTALL.md`.

> **Features:** `pdf` schaltet das `read-pdf`-Kommando und das `read_pdf`-Werkzeug frei; `tui`
> das Terminal-UI. Ohne diese Features fehlen die jeweiligen Funktionen.

---

## 3. LLM-Zugang einrichten

Without an API key, an interactive session runs in a built-in **demo mode** (offline, small toolbox).
It is good for trying agentkit out, but it is not "intelligent". Headless runs need `--demo` for it
(see "Provider-Wahl" below). For real work you need **Azure OpenAI**, **OpenAI**, **Anthropic
(Claude)** or a **local OpenAI-compatible server** (Ollama, LM Studio, vLLM, llama.cpp, …). agentkit
reads the credentials from **environment variables**:

| Variable | Zweck |
|---|---|
| `OPENAI_API_KEY` | aktiviert den OpenAI-Pfad |
| `OPENAI_MODEL` | Modellname (Default `gpt-4o-mini`) |
| `OPENAI_REASONING_EFFORT` | Optionale Denktiefe für OpenAI/Azure Chat Completions. `--reasoning-effort` hat Vorrang. |
| `OPENAI_REASONING_SUMMARY` | Request a reasoning summary on Responses streams. Use `auto` to let the model choose the level of detail. Unset by default because support depends on the model and account. Chat Completions ignores this setting. |
| `OPENAI_MAX_OUTPUT_TOKENS` | Positive integer for OpenAI and Azure. Chat Completions sends `max_completion_tokens`, Responses sends `max_output_tokens`. Older compatible servers may only accept `max_tokens`. |
| `OPENAI_TEMPERATURE` | Number from 0 to 2 for OpenAI and Azure. Only set this for models that support it. |
| `OPENAI_PARALLEL_TOOL_CALLS` | `true` or `false` (also `1` or `0`) for OpenAI and Azure requests with tools. This controls the model's response, independently of local tool execution. |
| `OPENAI_BASE_URL` | aktiviert einen lokalen/kompatiblen Server (z. B. `http://localhost:11434/v1`); API-Key dann optional. Ein Query-String (`…/v1?x=1`) bleibt erhalten und steht hinter dem Pfad (`…/v1/chat/completions?x=1`). Statuszeile und `agentkit config show` zeigen die URL ohne Zugangsdaten (`user:pass@`) und ohne Query-String. |
| `OPENAI_WIRE_API` | Leitungsformat des OpenAI-Pfads: `chat` (Default, `/chat/completions`) oder `responses` (`/responses`). `--wire-api` hat Vorrang. Ein anderer Wert bricht mit Exit 3 ab — aber nur, wenn der Lauf den OpenAI- oder Azure-Pfad baut; `--demo` und `--provider anthropic` stört er nicht. Der Azure-Pfad (`AZURE_OPENAI_*`) kennt nur `chat`: mit `responses` bricht er ebenfalls mit Exit 3 ab. |
| `AZURE_OPENAI_API_KEY` | aktiviert den Azure-Pfad |
| `AZURE_OPENAI_ENDPOINT` | Azure-Endpoint-URL |
| `AZURE_OPENAI_DEPLOYMENT` | Name des Azure-Deployments |
| `AZURE_OPENAI_API_VERSION` | optional (Default `2024-10-21`) |
| `ANTHROPIC_API_KEY` | aktiviert den Anthropic-Pfad (native Messages API) |
| `ANTHROPIC_MODEL` | Modellname (Default `claude-opus-5`) |
| `ANTHROPIC_EFFORT` | optional: Denktiefe `low` \| `medium` \| `high` \| `xhigh` \| `max` |
| `ANTHROPIC_MAX_TOKENS` | Positive integer overriding both Messages API defaults (64,000 for streaming and 16,000 for non-streaming requests such as compaction). |
| `ANTHROPIC_BASE_URL` | optional: Proxy/Gateway statt `https://api.anthropic.com` |
| `OPENAI_FALLBACK_MODELS` | Ordered model IDs for OpenAI, Responses or a compatible server, separated by commas. |
| `AZURE_OPENAI_FALLBACK_DEPLOYMENTS` | Ordered Azure deployment names on the same endpoint, separated by commas. |
| `ANTHROPIC_FALLBACK_MODELS` | Ordered Anthropic model IDs, separated by commas. |
| `AGENTKIT_CONNECT_RETRY` | optional: seconds a model call keeps retrying while the connection itself fails (no HTTP answer, e.g. a VPN switch). Default off: three attempts, then exit 2. With a value, the gap between attempts grows up to 30 s, each pause prints a `[WAIT]` line on stderr (also with `-p`), and the stop button still works. Once the time is used up the run ends as before (exit 2). Provider replies (429, 5xx) keep their three attempts. |

**Model fallback is off by default.** To enable it, set the variable for your
provider in the environment or the `env` section of `config.json`, for example
`{"env":{"OPENAI_FALLBACK_MODELS":"backup-a,backup-b"}}`. Use raw IDs that
support the same request options as the primary. Empty entries, repeated IDs
and the primary ID are ignored.

Each step starts with the primary. On HTTP 429, HTTP 529 or a provider overload
or rate-limit error before the first chunk, agentkit tries the next model in
order. Each model gets its own stream retries. A `Retry-After` of up to 60 seconds
pauses all requests to the model that sent it, not those to the next one. The following
step starts with the primary again and waits for the rest of its pause. A longer
`Retry-After` pauses nothing: the following step asks the primary at once. If your account puts several
models under one quota, the next model can be limited as well. A refusal, invalid request or connection failure does
not trigger a switch.

After the first chunk, retries stay with that model even if agentkit needs
to compact the context. A usage report counts as a chunk. For example, if
Anthropic reports input tokens and then signals overload, agentkit counts
those tokens and retries on the same model. Non-streaming requests such as
the summary itself keep their configured model.

The CLI and TUI announce each switch. For `agentkit work run` and
`agentkit work resume`, add `--steps` to see switches by work item.
Traces and stream JSON record a `model_fallback` event. Usage totals include
all reported tokens under the primary model name. Jobs that switch skip the
result cache write.

Redirects of a model endpoint are not followed, because the API key would go along: the run ends
with `HTTP 3xx` and names the target. Set the base URL to the API root of that target, without the
path of the single call (such as `/chat/completions`).

**Anthropic** läuft über die native Messages API, nicht über einen OpenAI-Umweg: der
wiederholte Teil des Verlaufs wird aus dem Prompt-Cache gelesen (in der Bilanzzeile als
„aus Cache" sichtbar), und die Denk-Blöcke des Modells gehen unverändert in den nächsten
Schritt zurück. **Gemini** und andere Anbieter mit OpenAI-kompatibler Schnittstelle laufen
über `OPENAI_BASE_URL` (Gemini: `https://generativelanguage.googleapis.com/v1beta/openai`).

**Bequemer:** Lege eine Datei `.env` in dein Arbeitsverzeichnis. agentkit lädt sie beim Start
automatisch (nur Variablen, die noch nicht gesetzt sind):

```dotenv
# .env
AZURE_OPENAI_ENDPOINT=https://dein-endpoint.openai.azure.com
AZURE_OPENAI_API_KEY=dein-key
AZURE_OPENAI_DEPLOYMENT=dein-deployment
# oder für OpenAI:
# OPENAI_API_KEY=sk-...
# OPENAI_MODEL=gpt-4o-mini

# oder für ein lokales Modell (Ollama, LM Studio, vLLM, llama.cpp, …):
# OPENAI_BASE_URL=http://localhost:11434/v1
# OPENAI_MODEL=qwen2.5-coder
# OPENAI_API_KEY kann entfallen — lokale Server verlangen meist keinen.
```

**Lokale Modelle** laufen über denselben OpenAI-Pfad: jeder Server, der die
Chat-Completions-API spricht, funktioniert — nur die Base-URL zeigt auf `localhost`.
Beispiele:

| Server | typische `OPENAI_BASE_URL` |
|---|---|
| Ollama | `http://localhost:11434/v1` |
| LM Studio | `http://localhost:1234/v1` |
| vLLM | `http://localhost:8000/v1` |
| llama.cpp (`llama-server`) | `http://localhost:8080/v1` |

`OPENAI_MODEL` muss zum geladenen Modell passen (bei Ollama z. B. `llama3.1` oder
`qwen2.5-coder` — was `ollama list` anzeigt). Tool-Calling braucht ein Modell, das
Function-Calling beherrscht; kleine Modelle rufen Werkzeuge oft unzuverlässig auf.

Mit `--reasoning-effort low` setzt du die Denktiefe für einen Aufruf. Welche
Stufen verfügbar sind, hängt vom Deployment ab. Bei `OPENAI_REASONING_EFFORT`
werden Leerzeichen am Rand entfernt. Ein leerer Wert gilt als ungesetzt.
Das CLI-Flag hat Vorrang. Lehnt der Endpunkt die explizite Denktiefe ab,
nennt der Fehler die Quelle. Die Anfrage wird ohne Wechsel der Denktiefe beendet.

Manche Reasoning-Modelle nehmen Werkzeuge zusammen mit einer Denktiefe nur über die
**Responses API** an; Chat Completions antwortet dann mit HTTP 400 („… use
/v1/responses …"). Ist das Leitungsformat nicht ausdrücklich gewählt (weder
`--wire-api` noch `OPENAI_WIRE_API`), schaltet agentkit dann für den Rest des Laufs selbst
auf die Responses API um, meldet das einmal mit einer `[INFO]`-Zeile auf stderr (im
Vollbild-TUI still) und wiederholt die Anfrage dort mit derselben
Denktiefe. Ohne ausdrücklich gesetzte Denktiefe versucht agentkit zuerst wie bisher
`reasoning_effort: "none"` und wechselt nur, wenn auch das am selben 400 scheitert. Sub-Agenten, die dasselbe Modell
nutzen, wechseln mit; ein Sub-Agent mit eigenem Modell entscheidet beim eigenen 400 selbst.
Mit `--wire-api chat` (oder `OPENAI_WIRE_API=chat`) bleibt es beim Fehler, der
`--wire-api responses` vorschlägt. Der Azure-Pfad spricht nur Chat Completions: dort
wechselt agentkit nie und schlägt die Responses API auch nicht vor. Mit
`--wire-api responses` (oder `OPENAI_WIRE_API=responses`) schickt der OpenAI-Pfad an
`<OPENAI_BASE_URL>/responses` statt an `/chat/completions`; die Statuszeile zeigt dann
`» Modell: openai/responses:<modell> …`. agentkit schickt jede Anfrage an die Responses API
mit `store: false`. Ob und wie lange der Anbieter darüber hinaus Daten aufbewahrt oder
protokolliert, hängt vom Anbieter und vom Konto ab. Die Reasoning-Items des Modells gehen nicht in
den nächsten Schritt mit; Text, Tool-Aufrufe und Tool-Ergebnisse schon.

**Viewing model thinking**

Press `Ctrl+O` or `F3` in the TUI to show the main agent's thinking alongside tool
details. ACP sends it to the editor as `agent_thought_chunk`. Both include planning
and execution phases in `--mode plan` and `-s plan_execute`. They hide thinking
from sub-agents and swarm members. The interactive CLI keeps its spinner running
while the model thinks. The regular terminal output, final answer and saved
conversation omit the thinking text.

Anthropic streams request summaries when adaptive thinking is enabled. For the
Responses API, set `OPENAI_REASONING_SUMMARY=auto` and use `--wire-api responses`.
A model may return no summary. Some compatible servers also stream reasoning text.

**Privacy.** Both `--format stream-json` and `--trace DIR` include `thinking_delta`
events, including those from sub-agents. These events can contain sensitive text.
Check the output before sharing it.

**Provider-Wahl** über `--provider`:

- `auto` (default): Azure if `AZURE_OPENAI_*` is set, else OpenAI or a local server
  (`OPENAI_API_KEY` **or** `OPENAI_BASE_URL` set), else Anthropic (`ANTHROPIC_API_KEY`), else demo.
  An empty variable counts as not set. Headless runs never fall back to demo: without any provider
  they end with exit 3 unless demo is chosen explicitly (`--demo`, or `demo` as the provider). These
  are `agentkit work run` and `work resume`, and a one-shot run with `-p`, `--each`, `--check`,
  `--schema`, `--format json`, `--format stream-json`, `-q` or `-o`, or whose stdin or stdout is not
  a terminal. A one-shot run at the
  terminal, the REPL, the TUI, `acp` and `mcp-serve` keep the fallback.
- `azure` / `openai` / `anthropic`: erzwingt den jeweiligen Pfad (`openai` deckt auch lokale Server ab).
- `openai/responses`: der OpenAI-Pfad (dieselben `OPENAI_*`-Werte), fest auf der Responses API —
  wie `openai` mit `--wire-api responses`. `--wire-api chat` bzw. `OPENAI_WIRE_API=chat` dazu
  bricht mit Exit 3 ab.
- `demo`: erzwingt den netzfreien Demo-Modus (auch via `--demo`).

> Wichtig: `.env` wird aus dem **aktuellen Verzeichnis** geladen. Rufst du agentkit aus einem
> Skript in einem anderen Ordner auf, setze die Variablen vorher in der Umgebung oder lies die
> `.env` selbst ein (siehe [Kochbuch](#14-workflows-bauen--das-kochbuch)). Halte Keys aus
> Skripten und aus der Versionsverwaltung heraus (`.gitignore`).

> A project `.env` cannot set variables that start programs or switch off prompts (`PATH`,
> `AGENTKIT_HOOKS`, …), nor variables that move the user configuration of Git or another tool
> (`XDG_*`, `APPDATA`, `DOCKER_CONFIG`, `KUBECONFIG`, `CARGO_HOME`, …). agentkit names what it
> skipped at the start; if you want such a value, set it as a real environment variable.

---

## 4. Die Betriebsarten

agentkit hat **drei interaktive Betriebsarten** und **zwei Utility-Unterbefehle**.

### One-shot (eine Aufgabe, dann Ende)

```bash
agentkit "Erkläre den Unterschied zwischen TCP und UDP in 3 Sätzen."
agentkit -w ./projekt "Finde alle TODOs und liste sie mit Datei:Zeile."
```

Läuft die Aufgabe, streamt die Antwort ins Terminal und beendet sich. Das ist die Betriebsart,
die du in **Skripten** verwendest.

### Image input

Choose a vision-capable model. AgentKit sends inline images to Chat
Completions (including Azure), OpenAI Responses and Anthropic Messages.
Model and provider limits may be lower than AgentKit's. Demo mode only
accepts text.

```bash
agentkit --image "screenshots/error dialog.png" "What failed?"
agentkit --tools none --image old.png --image new.png "Compare these layouts."
```

- **CLI** — Repeat `--image FILE` before the prompt. Relative paths start
  in the current directory. With `--each`, every job receives the same
  attachments. Missing files, unsupported signatures and oversized inputs
  exit with code 3. Use `-f` for text files.
- **TUI** — Enter `/image PATH` for each file, then submit your question
  with Enter. Relative paths start in the workspace. Type paths with spaces
  without quotes. The input border shows the count. Use `/image clear` to
  remove pending attachments. F4 sends text corrections only.
- **ACP** — Check `agentCapabilities.promptCapabilities.image` at
  initialization. Demo mode reports `false`. Send an `image` block with
  `mimeType` and standard base64 `data` in a new `session/prompt`. Text
  and images keep their order. AgentKit never fetches image URLs or files
  from ACP blocks. It returns `-32602` for images sent during an active turn
  or to a text-only server, missing fields, invalid base64, unsupported or
  mismatched signatures and inputs over the limits below.

Each prompt accepts up to four images, each at most 5 MiB before base64
encoding. AgentKit checks the signature for PNG, JPEG, GIF or WebP and
checks the declared ACP media type. The provider decodes the image and
may reject damaged files that passed the local checks. Error events for
image requests retain the HTTP status when available and omit provider
details that could expose the image data.
`--max-context` estimates text only. Image tokens count toward measured
usage when the provider reports them.

The selected provider receives the original bytes, including any embedded
metadata. The agent can use them across tool calls in this turn. Attach
them again for a later turn. Session files, managed context and traces
keep text, which can include a model's description of an image. Image
prompts skip result cache reads and writes. MCP tool results and PDF text
extraction are unchanged.

#### Images the agent opens

The agent can also open an image in the workspace itself, for example a
screenshot it has just taken: `read_file` shows a PNG, JPEG, GIF or WebP
file of up to 5 MiB to the model. The latest four stay visible until the end
of the run. After that the agent has to read the file again. As with
attached images, session files and traces keep only text.

If the model refuses the image, the run goes on without it, and the model is
told that it cannot see the image.

### Interaktive Session (REPL)

```bash
agentkit                 # ohne Aufgabe -> Zeilen-REPL, Gedächtnis bleibt erhalten
```

Du tippst Aufgaben zeilenweise ein; der Kontext der Unterhaltung bleibt bestehen.
Slash-Befehle wie `/tools`, `/plan`, `/mcp` steuern die Session (siehe
[Abschnitt 17](#17-repl-befehle-und-tui-tasten)). `Ctrl-C` bricht die laufende Aufgabe ab,
`Ctrl-D` bzw. `/exit` beendet.

### Terminal-UI (TUI)

```bash
agentkit --tui -w .      # nur mit Feature `tui`
```

Ein vollwertiges Terminal-UI: Schritte, Werkzeugaufrufe und gestreamte Token live, mit einem
Freigabedialog für Shell-Befehle. Tasten siehe [Abschnitt 17](#17-repl-befehle-und-tui-tasten).

### Utility-Unterbefehle (deterministisch, ohne LLM)

```bash
agentkit read-pdf rechnung.pdf            # extrahiert den PDF-Text auf stdout (Feature pdf)
agentkit completions bash                 # gibt ein Shell-Completion-Skript aus
```

Diese Unterbefehle rufen **kein** Modell auf — sie sind schnelle, kostenlose Werkzeuge, die du
in Pipelines einsetzt (z. B. `agentkit read-pdf x.pdf | agentkit -p "Extrahiere die Summe"`).

---

## 5. Die Werkzeuge des Agenten

Mit einem echten Modell (nicht Demo) ist agentkit der **volle Coding-Agent**. Der Agent
entscheidet selbst, welche Werkzeuge er einsetzt; du steuerst über den Auftrag und die
Optionen. Die eingebauten Werkzeuge:

| Werkzeug | Was es tut | Rückfrage? |
|---|---|---|
| `list_files` | Verzeichnisinhalt auflisten | nein |
| `glob_files` | Find files by pattern (`**/*.py`). Inside a Git repository, files Git ignores (`.gitignore`) are skipped; `include_ignored: true` lists them too. | nein |
| `grep` | Search file contents by regex (`path:line: text`). Skips the same files as `glob_files`; `include_ignored: true` searches them too. | nein |
| [`repo_map`](#repository-map) | List declarations and Markdown headings by file and line, optionally filtered by name. Enable with `AGENTKIT_REPO_MAP=1`. | No |
| `read_file` | Read a text file; with `von`/`bis` only this range of lines (numbered). The result notes when the same unchanged file is read again. A PNG, JPEG, GIF or WebP file is [shown to the model](#images-the-agent-opens). | no |
| `read_pdf` | Text aus einer PDF extrahieren (Feature `pdf`) | nein |
| `write_file` | Datei schreiben/überschreiben | ja* |
| `edit_file` | replace a unique text section (`replace_all`: every occurrence) | ja* |
| `run_shell` | Shell-Befehl ausführen (PowerShell auf Windows — `pwsh`, falls installiert —, sonst bash) | **ja** |
| `web_fetch` | fetch one public `http(s)://` URL with GET and return its text (HTML as plain text). Opt-in: only with `AGENTKIT_WEB_FETCH=1` or `"web_fetch": true` in `config.json`; see [Sicherheit](#13-sicherheit) | **yes** |
| `git_status` / `git_diff` / `git_log` / `git_show` | git read-only: Status, Diffs, Historie, Commits des Workspace (z. B. für PR-Reviews — siehe `examples/pr_review`) | nein |
| `update_plan` | einen Arbeitsplan mit Schritten führen/aktualisieren | nein |
| `list_skills` / `read_skill` | verfügbare Skills auflisten / laden (nur mit `--skills`) | nein |
| `graph_search` / `graph_remember` u. a. | im Wissensgraphen suchen / eine Beobachtung festhalten (ohne `--no-graph`; siehe [Gedächtnis](#11-gedächtnis)) | nein |
| `task` | eine Teilaufgabe an einen Sub-Agenten delegieren (nur mit Sub-Agenten) | – |

\* Alle Schreib-/Ausführ-Werkzeuge laufen **in einer Sandbox** (siehe
[Sicherheit](#13-sicherheit)); `run_shell` fragt vor der Ausführung nach (außer mit `--yes`).

Zusätzlich kann der Agent **MCP-Werkzeuge** externer Server nutzen (siehe
[Abschnitt 12](#12-mcp-externe-werkzeug-server)). Welche Werkzeuge in einer Session aktiv sind,
zeigt im REPL `/tools`.

### Repository map

Set `AGENTKIT_REPO_MAP` to `1` or `true` before starting the coding agent.
The map is off by default. Once enabled, the agent and its built-in
`explorer` and `reviewer` can look up definitions before reading their bodies.
This includes both members of the `discovery` and `review` work swarms.
For custom tool lists, name `repo_map` explicitly. The `read_only` preset
keeps its original selection.

```bash
AGENTKIT_REPO_MAP=1 agentkit --tools repo_map,read_file "Find the definition of Router and explain it"
```

```powershell
$env:AGENTKIT_REPO_MAP = '1'
agentkit --tools repo_map,read_file "Find the definition of Router and explain it"
```

| Tool arguments | Result |
|---|---|
| `{}` | Up to eight entries per file, shallowest paths first, then path and line order. |
| `{"path":"src","glob":"**/*.rs","query":"router"}` | Names containing `router` in Rust files under `src`. The match ignores case and treats the query as literal text. |
| `{"path":"src/router.rs"}` | A single file with one-based line numbers. Single-file and name searches lift the eight-entry limit. |

Spaces in a query count. For example, `"API "` matches the heading `API guide`
and excludes `APIs`.

Each call scans current files without storing an index. The default `path` is
the workspace. Directory searches follow the same ignore rules as `grep`.
Set `include_ignored` to `true` to include Git-ignored files. Fixed exclusions
such as `target` and `node_modules` still apply during traversal. The map skips
binary, invalid UTF-8 and unreadable files and reports files over 2 MiB.
The output budget is 8,000 characters by default. Set `max_chars` between
256 and 15,000 or narrow the search if the map reports truncation.

The tool recognizes common declarations in Rust, Python, JavaScript,
TypeScript, Go, C# and Java, plus Markdown headings starting with `#`.
It matches individual lines. It can miss multiline definitions and pick up
examples inside comments or strings. Use `read_file` to verify a result
and `grep` to find uses or search other languages.

---

## 6. Der Unix-Filter-Vertrag

Das ist das Herzstück fürs Workflow-Bauen. agentkit trennt die drei Standard-Streams sauber:

| Stream | Inhalt |
|---|---|
| **stdin** | *Kontext/Daten.* Ist stdin kein Terminal (also per Pipe/Umleitung), wird der **gesamte Inhalt gelesen und an die Aufgabe angehängt**. |
| **stdout** | Sobald die Ausgabe gepipt wird, im `--format json`- oder `-p`-Modus läuft: **nur das finale, bereinigte Resultat** — nichts sonst. Darauf kann sich das nächste Tool (`jq`, `ConvertFrom-Json`, ein zweiter Agent) verlassen. |
| **stderr** | Alles andere: Status, Werkzeug-Spur, Gedanken, Fehler. |

Praktisch heißt das:

```bash
# stdin = Kontext, stdout = reines Resultat, Spur sichtbar auf stderr:
cat daten.json | agentkit --format json "Extrahiere die Summe" | jq .summe

# Antwort in Datei, Spur weiter im Terminal:
agentkit "Fasse zusammen" < bericht.txt > ergebnis.txt
```

- `-p`/`--print` unterdrückt zusätzlich die Fortschritts-Spur — Ausgabe = **nur** die finale
  Antwort. Ideal für Skripte. (Zum Debuggen eines Fehlers `-p` weglassen, dann siehst du die
  Spur auf stderr.)
- Beim Schreiben ins Terminal (kein Pipe) wird die Antwort live gestreamt und die Spur farbig
  angezeigt.

### Unix-Werkzeug-Optionen

| Option | Wirkung |
|---|---|
| `--tools none` | For a text-only model call, also omit `--ctx DIR` (see [section 8](#8-strategien)). |
| `--tools LISTE` | nur diese Werkzeuge, z. B. `read_file,grep` oder `read_only` |
| `--check` | Ja/Nein-Prüfung: Exit 0 = Ja, 1 = Nein, Begründung auf stderr |
| `--schema FILE` | Antwort als JSON nach JSON-Schema, sonst Wiederholung, am Ende Exit 4 |
| `--each`, `-j N` | jede stdin-Zeile ein Auftrag (`{}` = die Zeile), N parallel, JSONL in Eingabe-Reihenfolge |
| `--patch` | work on a copy, unified diff on stdout. If a changed binary or non-UTF-8 file or a link is left out of the patch: partial patch on stdout, warning on stderr, exit code 1 |
| `--format stream-json` | Print one JSON line per event with the trace fields plus `type`. A `result` record ends the stream. |
| `--trace DIR` | Write an NDJSON trace with a manifest and outcome for each agent run. Traces can contain private paths, file contents and model output. |
| `--cache DIR` | gleiches Ergebnis ohne neuen Modell-Aufruf (am besten mit `--tools none`; mit `--session` oder `--ctx` ohne Wirkung) |
| `--timeout DAUER` | Obergrenze der Laufzeit (`90`, `30s`, `5m`), danach Exit 124 |
| `-f DATEI` | Datei mit Namen als Kontext, mehrfach möglich |
| `--image FILE` | Attach an [image](#image-input) to the prompt. Repeat for up to four files. |
| `-o DATEI` | Resultat in eine Datei statt auf stdout |
| `-q` | stderr komplett stumm |

```bash
git diff --cached | agentkit --tools none --check "Ist der Diff frei von Secrets?" && git commit
ls src/*.rs | agentkit --each -j 8 --tools read_file "Fasse {} in einem Satz zusammen" > summaries.jsonl
agentkit --tools none --schema invoice.schema.json "Extrahiere die Rechnungsdaten" < rechnung.txt | jq .betrag
agentkit -y --patch "Replace println! with log::info!" > change.patch && git apply --check change.patch
```

Eigene Befehle liegen als `~/.agentkit/commands/NAME.md`. Der Frontmatter enthält die
Einstellungen mit denselben Schlüsseln wie ein Profil (siehe [Profile](#16-profile)), der Text
darunter ist der System-Prompt. Aufruf mit `agentkit run NAME` oder über einen Symlink
(`ln -s "$(which agentkit)" ~/bin/NAME`, dann `cat log | NAME`). Details stehen im
[README](../README.md#unix-werkzeug---tools---check---schema---each--co).
In the REPL and TUI the same file also works as a slash command, `/NAME args` (see
[section 17](#17-repl-befehle-und-tui-tasten)), but its text plays a different part there:
`agentkit run NAME` uses it as the system prompt and leaves `$ARGUMENTS` as it is, `/NAME args`
sends it as a task and fills `$ARGUMENTS`.

### Reading a trace

Look at `data.structured.kind` and `data.structured.payload` on lines with
`etype: "structured"`. Each `run_manifest` identifies the starting `model`,
`strategy`, `ctxman` and `dry_run` settings, available `tools`, `role_dirs` and
`skill_dirs`. The corresponding `run_outcome` gives the total `duration_ms`,
`outcome` and `exit_code`. The agent reports `success` (0), `cancelled`,
`max_steps` or `invalid_plan` (1), or `api_error` (2). A model can quote the
cancellation marker in a successful answer. In planning mode, the model
call can succeed while the root run rejects its output as an invalid plan.
The CLI may still reject an answer during format or schema validation.

Group lines within a trace by their top-level `run_id` to pair each manifest
with its outcome and tool calls. Each helper and strategy phase has its own
ID. Parallel jobs such as `--each -j 2` can share both `task_id` and `source`.
Run IDs are local to the process and may repeat in another trace file.

On `tool_result` lines, read the top-level `duration_ms` for the individual
call. Subtracting timestamps would include waits for other calls in the batch.
Zero means the call took less than one millisecond or was skipped. On `final`
and `done`, the same field measures elapsed time since the run began.
`--format stream-json` includes the tool and answer timings even without a
trace file. The CLI consumes the root `done` event and ends stdout with its
own `result` record.

### Exit-Codes

Für zuverlässiges Verketten (`set -e` in Bash, `$LASTEXITCODE` in PowerShell):

| Code | Bedeutung |
|---|---|
| `0` | Erfolg — Resultat auf stdout |
| `1` | unerwarteter Laufzeitfehler |
| `2` | Modell nicht erreichbar / Netz / Rate-Limit |
| `3` | context too large, prompt empty or invalid, or no provider set up for a headless run |
| `4` | erzwungenes `--format json`/`--schema` trotz Retries nicht erzeugbar |
| `124` | `--timeout` abgelaufen |
| `130` | mit `Ctrl-C` abgebrochen |

Mit `--check` bedeutet `1` „Nein".
With `--patch`, `1` also means the patch is incomplete: a changed binary or non-UTF-8 file or a link was
left out (partial patch on stdout, warning on stderr).

Auf Unix beendet ein geschlossenes Pipe-Ende (`… | head`) den Prozess sauber (kein Absturz).

---

## 7. Optionen-Referenz

Optionen stehen **vor** dem Auftrag. `--flag value` und `--flag=value` sind gleichwertig; `--`
beendet die Optionen (danach ist alles wörtlicher Auftrag, auch wenn es mit `-` beginnt).

| Option | Bedeutung |
|---|---|
| `[AUFTRAG …]` | die Aufgabe (mehrere Wörter erlaubt) |
| `-w, --workspace DIR` | Sandbox-/Arbeitsverzeichnis (Default `.`) |
| `-s, --strategy S` | Use `react` (default) or `plan_execute` for multi-step execution. See [section 8](#8-strategien). |
| `--skills DIR` | Skills-Verzeichnis aktivieren (Ordner mit `SKILL.md`) |
| `--agents DIR` | eigene Sub-Agenten-Rollen aus `*.md` laden |
| `--agents-only` | die Rollen aus `--agents` **ersetzen** die eingebauten, statt sie zu ergänzen |
| `--protect-paths LISTE` | kommagetrennte Pfadmuster für Dateien, die der Agent nicht ändern darf — siehe [Sicherheit](#13-sicherheit) |
| `--graph-scope NAME` | Arbeits-Scope im Wissensgraphen: Läufe mit demselben Namen sehen ihre vorläufigen Notizen gegenseitig (ohne Angabe: Name der `--session`-Datei, sonst je Prozess ein eigener) |
| `--session FILE` | Verlauf laden/speichern — eine Sitzung überlebt Prozess-Neustarts (One-shot-Ketten, REPL und TUI) |
| `--ctx DIR` | ctxman-Kontext-Management aktivieren (Feature `ctxman`): Watermarks/GC, `expand_context_ref`, Snapshot-Resume in DIR |
| `--ctx-budget N` | Budget des Kontext-Managements in Tokens (Default 100000) — siehe [Die drei Token-Grenzen](#die-drei-token-grenzen) |
| `--provider P` | `auto` \| `azure` \| `openai` \| `anthropic` \| `demo` (Default `auto`) |
| `--demo` | Demo-Modus erzwingen (netzfrei) |
| `--max-steps N` | max. Schleifen-Schritte (Default 600) |
| `--hooks FILE` | Load a hook file (JSON): shell commands around tool calls, prompts and sessions (see [Hooks](#hooks)); `~/.agentkit/hooks.json` is always loaded |
| `--token-limit N` | Verbrauchs-Budget: Auftrag abbrechen, sobald die **gemessenen** Tokens (Ein- + Ausgabe, alle Agenten zusammen) N übersteigen → Exit 1 |
| `--no-subagents` | das `task`-Werkzeug deaktivieren |
| `--swarm` | Add the `swarm` tool: the agent can form a swarm of several agents at runtime. Off without the option, because its schema costs tokens in every model call; `"swarm": true` in `config.json` or in the profile switches it on for good, `--no-swarm` reverts that for one run. `"swarm_max_tokens": N` and `"swarm_max_model_calls": N` in `config.json` (whole numbers above 0, default: no limit) limit the tokens (input plus output) and the model calls of all members of one swarm; another value there, or a `config.json` that cannot be read, ends a run that registers the tool with exit code 3 at its start. `"swarm_max_depth": N` (default 2, at most 3) and `"swarm_max_agents": N` (default 24) limit the levels of a tree of swarms and all agents one call may start |
| `--swarm-spec FILE` | Prescribe a part of every swarm, for example its shape with `{"topologie": "baum"}`. The file is a JSON object with the keys of the `swarm` tool and wins over what the model chooses. Implies `--swarm`; an unusable file ends the run with exit code 3 at its start |
| `-y, --yes` | Shell-Befehle ohne Rückfrage ausführen |
| `--steps` | Schritt-Grenzen anzeigen |
| `--no-color` | Farbausgabe aus (auch via `NO_COLOR`-Umgebungsvariable) |
| `-p, --print` | One-shot: nur die finale Antwort ausgeben (Spur unterdrücken) |
| `--format T` | `text` \| `json` \| `stream-json` — `json` erzwingt + validiert strukturierten Output, `stream-json` gibt jedes Ereignis als JSON-Zeile aus |
| `--tools none\|LISTE` | Disable tools or select a list. See [section 8](#8-strategien) for the `--ctx DIR` exception. |
| `--check` | Ja/Nein-Prüfung als Exit-Code (0 = Ja, 1 = Nein), Begründung auf stderr |
| `--schema FILE` | Antwort als JSON nach JSON-Schema |
| `--each` / `-j N` | jede stdin-Zeile ein Auftrag, N parallel, JSONL auf stdout |
| `--patch` | work on a copy, unified diff on stdout. If a changed binary or non-UTF-8 file or a link is left out of the patch: partial patch on stdout, warning on stderr, exit code 1 |
| `--cache DIR` | Ergebnis-Cache für gleiche Aufträge |
| `--timeout DAUER` | Laufzeit-Obergrenze → sonst Exit 124 |
| `-f, --file DATEI` | Datei mit Namen als Kontext (mehrfach möglich) |
| `-o, --output DATEI` | Resultat in DATEI statt auf stdout |
| `-q, --quiet` | stderr komplett stumm |
| `--dry-run` | zerstörerische Schreib-/MCP-Aktionen blockieren (nur auf stderr protokollieren) |
| `--sandbox` | Linux only: shell commands (`run_shell`, background shells) may write only to the workspace, the `--add-dir` directories and a private temp directory — enforced by the kernel (Landlock). Fails at start if it cannot be enforced. See [Sicherheit](#13-sicherheit). |
| `--sandbox-no-tcp` | Linux 6.7+ only: `--sandbox`, and the same commands can neither bind nor connect TCP sockets, `localhost` included. UDP (so ordinary DNS lookups) and Unix sockets are not covered. Fails at start if it cannot be enforced. See [Sicherheit](#13-sicherheit). |
| `--max-context N` | Obergrenze für den Auftrag samt stdin und `-f`-Dateien in Tokens (Default 128000), vor dem Lauf geschätzt → sonst Exit 3 |
| `--json-retries N` | Versuche für gültiges JSON (Default 3) → sonst Exit 4 |
| `--mcp-config FILE` | MCP-Server aus `.mcp.json` laden (sonst Auto-Discovery) |
| `--mcp NAME` | nur diesen MCP-Server aktiv (mehrfach möglich = Allowlist) |
| `--no-mcp` | MCP komplett deaktivieren |
| `--system TEXT` | System-Prompt; ERSETZT den eingebauten vollständig (Persona je Stufe) |
| `--system-file FILE` | System-Prompt aus Datei (überschreibt `--system`) |
| `--profile FILE` | Config-Bündel je Agent (JSON oder Befehlsdatei `.md`); explizite Flags gewinnen |
| `--tui` | Terminal-UI starten (Feature `tui`) |
| `--repl` | interaktive Session erzwingen (auch bei gepiptem stdin) — scriptbare Sitzung inkl. Folge-Antworten auf Rückfragen via stdin |
| `-h, --help` / `-V, --version` | Hilfe / Version |

Vollständige, immer aktuelle Liste: `agentkit --help all` (`agentkit --help` zeigt nur die
häufigsten Optionen).

### Die drei Token-Grenzen

Drei Optionen begrenzen Tokens. Sie messen Verschiedenes und greifen zu verschiedenen Zeiten:

| Option | Default | Was gemessen wird | Wann | Bei Überschreitung |
|---|---|---|---|---|
| `--max-context N` | 128000 | der Auftrag eines One-shot-Laufs: Prompt, stdin und `-f`-Dateien (geschätzt) | einmal, vor dem ersten Modellaufruf | Exit 3, nichts läuft |
| `--ctx-budget N` | 100000 | der Verlauf, den das Kontext-Management führt | laufend | kein Abbruchkriterium: große Werkzeug-Ergebnisse werden ausgelagert, älterer Verlauf wird verdichtet |
| `--token-limit N` | aus | der gemessene Verbrauch (Ein- und Ausgabe, alle Agenten zusammen) | laufend | Exit 1 |

`--max-context` schützt davor, eine zu große Eingabe überhaupt abzuschicken, `--ctx-budget`
hält einen langen Lauf im Fenster des Modells, und `--token-limit` deckelt die Kosten. Die
ersten beiden werden getrennt gesetzt; `--max-context` kennt das Budget nicht. Für die
Laufzeit gibt es daneben `--max-steps`, `--timeout` und `--shell-timeout`.

---

## 8. Strategien

For coding and research, start with the default `react` strategy. The model
can call tools and use their results to decide what to do next.

- To **plan and execute** a longer task, use `-s plan_execute`. The agent
  creates a plan, runs each step with its own budget and checks the result.
  The CLI and TUI show progress. If the model cannot produce a usable plan,
  the agent falls back to `react`. Configure step budgets and checks with
  `strategy_params` in a profile.
- To **review a plan before execution**, use `--mode plan`. In a one-shot
  run this prints the plan and stops.
- To **transform text without tool calls**, use `--tools none` and leave
  the context directory unset. This also omits the strategy preamble.
  An explicit `--ctx DIR` or a `ctx` path in a profile can add the
  `expand_context_ref` tool to retrieve stored content.

For compatibility, the parser accepts the strategy values `plan` and `plain`.
They only change the system prompt. The former asks for a numbered plan and
the latter omits the preamble. Neither restricts which tools the model can call.

---

## 9. Sub-Agenten und Rollen

Mit einem echten Modell hat der Haupt-Agent das Werkzeug **`task`**: Er kann eine abgegrenzte
Teilaufgabe an einen **Sub-Agenten** mit eigener Rolle delegieren (eigener Kontext, ggf.
eingeschränkte Werkzeuge). Das hält den Hauptkontext schlank und erlaubt parallele Teilarbeit.

Eingebaute Rollen (Parameter `subagent_type` des `task`-Werkzeugs):

| Rolle | Zweck | Werkzeuge |
|---|---|---|
| `general` | beliebige Teilaufgabe, voller Coding-Zugriff | alle |
| `explorer` | read-only Repo-Erkundung: relevante Stellen finden/zusammenfassen | nur lesend |
| `reviewer` | read-only Begutachtung: Bugs/Risiken/Qualität mit Findings | nur lesend |
| `tester` | Tests/Befehle ausführen und Pass/Fail berichten (kein Code-Edit) | lesend + `run_shell` |

Im REPL zeigt `/agents` die verfügbaren Rollen. `--no-subagents` schaltet das `task`-Werkzeug
ab (schlanker, wenn du keine Delegation willst).

**Eigene Rollen** legst du als Markdown-Dateien an und lädst sie mit `--agents DIR`:

```markdown
---
name: security
description: Sicht auf Sicherheitslücken; nur lesend.
tools: read_only
---
Du bist ein Security-Reviewer. Prüfe den Code auf Injection, unsichere Deserialisierung,
Secrets im Klartext … und liefere konkrete Findings mit Datei:Zeile.
```

`tools: read_only` beschränkt auf die lesenden Werkzeuge; ohne Angabe bekommt die Rolle alle.

### Human-in-the-Loop (ohne Sonderwerkzeug)

Im **REPL** und **TUI** braucht der Agent **kein Spezialwerkzeug**, um dich einzubeziehen: Hat er
eine Rückfrage (Freigabe, fehlendes Firmenwissen, Grenzfall), **stellt er sie als Antwort und
beendet seinen Zug**. Deine nächste Eingabe beantwortet sie, und er macht mit **vollem
Gesprächsverlauf** weiter — die Kurzzeit-Memory bleibt über die Züge erhalten. So bleibt die
agentische Schleife die *eine* Schleife, ohne blockierende Sonderpfade. Das TUI-Eingabefeld ist
**mehrzeilig** (Alt-Enter fügt eine Zeile ein), sodass auch lange Antworten oder Korrekturen
bequem eingegeben werden können. **Sub-Agenten** sprechen nie direkt mit dir — sie melden
Unklarheiten an den Orchestrator zurück, der mit dir redet.

Mit **`--repl`** wird die interaktive Session **scriptbar**: agentkit liest Kommandos *und* die
Folge-Antworten auf Rückfragen von stdin, auch wenn dieser gepipt ist:

```powershell
# Eine Aufgabe, dann die Antwort auf die erwartete Rückfrage, dann beenden:
"Verarbeite rechnung.txt`nKostenstelle 4930, Freigabe Herr Klein`n/exit`n" |
  agentkit --repl -w . --agents .\roles --system-file .\orchestrator.md
```

Ein vollständiges Vorbild (Orchestrator, der Sub-Agenten managt, nachfragt und einen
Wissensgraph aufbaut) ist der **interaktive Modus** des Accounts-Payable-Beispiels:
`examples/accounts_payable/` → `.\Invoke-Ap.ps1 -Mode Interactive`.

---

## 10. Skills

Ein **Skill** ist eine wiederverwendbare Anleitung, die der Agent bei Bedarf lädt
(*progressive disclosure*: erst wird nur der Titel angezeigt, die volle Anleitung holt der
Agent per `read_skill`). So bleibt der Kontext schlank, und du gibst dem Agenten
Spezialwissen an die Hand.

Ein Skill ist ein **Ordner mit einer `SKILL.md`**:

```markdown
---
name: pdf-report
description: Erzeugt aus Rohdaten einen sauberen Markdown-Report nach Hausstil.
---
Wenn du einen Report erstellst:
1. Beginne mit einer Executive Summary (max. 3 Sätze).
2. Danach eine Tabelle der Kennzahlen …
```

Aktivieren mit `--skills DIR` (der Ordner enthält je Skill einen Unterordner mit `SKILL.md`).
Im REPL listet `/skills` sie auf.

```bash
agentkit --skills ./skills "Erstelle den Quartalsreport aus daten.csv"
```

**Mehrere Skill-Sammlungen** kombinierst du, indem du `--skills` mehrfach angibst — etwa die
Skills des Projekts *plus* eine geteilte Sammlung aus einem anderen Repo. Bei gleichem
Skill-Namen gewinnt das zuerst genannte Verzeichnis:

```bash
agentkit --skills ./skills --skills /pfad/zu/okf-skills/skills "…"
```

### Skills aus dem Claude-Code-Ökosystem

agentkit liest den offenen Agent-Skills-Standard, wie ihn auch Claude Code benutzt. Zwei
Eigenheiten solcher Skills werden dabei mitübersetzt:

- **Mehrzeilige Frontmatter-Werte** als YAML-Block-Scalar (`description: >-` bzw. `|`) werden
  korrekt gefaltet. Ohne das stünde im Index nur `>-`, und der Agent könnte keinen Skill
  auswählen.
- **`${CLAUDE_SKILL_DIR}`** wird beim `read_skill` durch den absoluten Pfad des jeweiligen
  Skill-Ordners ersetzt, **`$ARGUMENTS`** durch die optionalen Argumente des `read_skill`-Aufrufs.
  So funktionieren Skills, die eigene Scripts mitbringen (`uv run
  "${CLAUDE_SKILL_DIR}/scripts/…"`), ohne Anpassung — auf Windows wie auf Linux.

Dasselbe gilt für **Sub-Agenten** aus `--agents DIR`: ein `tools:`-Feld in
Claude-Code-Schreibweise (`Read, Write, Edit, Bash, Grep, Glob`) wird auf agentkits Toolnamen
übersetzt (`read_file`, `write_file`, `edit_file`, `run_shell`, `grep`, `glob_files`). `Task`
fällt dabei weg — Sub-Agenten bekommen per Invariante nie das `task`-Tool.

Skills aus einem fremden Repo verweisen oft auf **eigene** Referenzdateien (`reference/…`,
`../anderer-skill/…`, `profiles/…`). Die liegen außerhalb deines Arbeitsverzeichnisses und
fielen sonst in die Sandbox — dafür gibt es `--allow-read` ([Abschnitt 13](#13-sicherheit)).
So bleibt `-w` eng auf dem Projekt, in das geschrieben wird:

```bash
agentkit -w ./mein-projekt \
         --skills /pfad/zu/okf-skills/skills \
         --agents /pfad/zu/okf-skills/agents \
         --allow-read /pfad/zu/okf-skills \
         "Dokumentiere das in unserer Wissensbasis"
```

Das Gegenstück auf der Werkzeugseite — derselbe Wissensbestand als MCP-Server statt als Skill —
steht in [Abschnitt 12](#12-mcp-externe-werkzeug-server).

---

## 11. Gedächtnis

- **Kurzzeitgedächtnis** ist die laufende Unterhaltung (im REPL/TUI erhalten; per `/reset`
  leeren). Bei sehr langen Sitzungen wird älterer Verlauf automatisch verdichtet.
- **Langzeitgedächtnis** ist der **Wissensgraph** — ohne Option an. Der Agent hält mit
  `graph_remember` Beobachtungen fest und sucht mit `graph_search`; vor jedem Auftrag
  stellt agentkit außerdem von selbst einen kleinen Ausschnitt des passenden Wissens
  voran. Das Projekt-Wissen liegt in `<workspace>/.agentkit/graph` (entsteht erst, wenn
  zum ersten Mal etwas gemerkt wird), dazu kommt das benutzerweite Wissen. Es überdauert
  Sessions — nützlich, um Präferenzen oder Projektfakten festzuhalten.

```bash
agentkit "Merke dir: unser Standard-Konto für Bürobedarf ist SKR03 4930."
agentkit "Auf welches Konto buche ich Bürobedarf?"
agentkit graph status          # ansehen und pflegen: list, show, forget, merge, rename, doctor
agentkit --graph ./data/graph  # Projekt-Wissen an anderem Ort
agentkit --no-graph            # aus für diesen Lauf ("graph": false in config.json: dauerhaft)
```

  The knowledge graph is the only long-term memory of the CLI. The former
  `--memory FILE` option (a JSONL file read and written by the `remember` and
  `recall` tools) has been removed, as have the strategy flags `--react`,
  `--plan` and `--plain`. The CLI rejects them like any unknown option
  (exit code 3). The strategy flags map one to one to strategy values with
  the same behaviour: `--plan` → `-s plan` (asks for a numbered plan, only the
  prompt preamble changes), `--plain` → `-s plain`, `--react` → `-s react`.
  `-s plan_execute` is a different driver and `--mode plan` a different
  feature, see [section 8](#8-strategien).

- **Session-Persistenz** aktivierst du mit `--session FILE`: der Verlauf wird nach jedem
  Auftrag gespeichert und beim Start geladen — ein Absturz oder Neustart kostet höchstens
  den letzten Zug, und One-shot-Aufrufe lassen sich zu einer fortlaufenden Unterhaltung
  verketten:

```bash
agentkit --session s.json "Analysiere das Projekt."
agentkit --session s.json "Und wo würdest du zuerst refactorn?"   # kennt die Analyse
```

- **Volles Kontext-Management für lange Läufe** bietet `--ctx DIR` (Feature `ctxman`,
  Build mit `--features ctxman`): große Werkzeug-Ergebnisse werden verlustfrei
  ausgelagert (der Agent holt sie per `expand_context_ref` bei Bedarf zurück), bei
  Kontext-Druck wird intelligent verdichtet (dauerhafte Fakten landen vorher als
  JSONL in `DIR/facts.jsonl`), und der komplette Kontext überlebt als Snapshot in DIR jeden
  Neustart.
- **The session file decides what the model remembers.** If its history differs from
  the stored context, for example after a run with `--no-ctx` or `--tools`, the context
  is rebuilt from the file. After you delete the file, the same name starts a new
  conversation. An explicit `--ctx DIR` without a session file goes on from DIR.

---

## 12. MCP: externe Werkzeug-Server

Über das **Model Context Protocol (MCP)** kann agentkit Werkzeuge von externen Servern nutzen
(z. B. Git, Dateisystem, Datenbanken). Die Server beschreibst du deklarativ in einer
`.mcp.json` (Claude-Code-Format), die im Workspace/CWD automatisch gefunden wird:

```jsonc
// .mcp.json
{
  "mcpServers": {
    "git": { "command": "uvx", "args": ["mcp-server-git", "--repo", "."] },
    "fs":  { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
    "extra": { "command": "node", "args": ["server.js"], "disabled": true }
  }
}
```

Die Server-Werkzeuge erscheinen **namespaced** als `mcp__<server>__<tool>` (keine Kollision mit
lokalen Werkzeugen).

```bash
agentkit --mcp-config .mcp.json "Nutze das git-Tool und fasse die letzten Commits zusammen"
agentkit --mcp git "…"     # nur den Server 'git' aktiv (Allowlist)
agentkit --no-mcp "…"      # MCP komplett aus
```

In the REPL, `/mcp` lists the servers and `/mcp on <name>` / `/mcp off <name>` switches one
live. In the TUI, **F2** opens the MCP panel.

A server that failed to start (command missing, crash or timeout in the handshake) can be
connected again without restarting agentkit: `/mcp retry [<name>]` in the REPL or the TUI
(TUI panel: `r` on the selected server). Before the next task, each such server that is
meant to be on (not `"disabled"`, inside an `--mcp` list, not switched off with `/mcp off`)
also gets one automatic retry, after the same approval as a shell command; without an
approval prompt (demo mode) there is none. Esc or Ctrl+C during that retry cancels the
task. At most three retries per server and session; a server that connects is used from
the next turn on, and agentkit tells you so.

### Reading MCP resources

If a connected server offers resources, ask the agent to list them or read a
specific URI. For example, “List the resources on docs, then read the deployment
guide.” The agent uses one read-only tool, `mcp_resource`. It fetches content
only when asked. Resource URIs go to the server, including `file:` URIs.

With no arguments the tool lists resources on all enabled servers that offer
them. Use `{"server":"docs"}` to narrow the list and
`{"server":"docs","uri":"mem://guide"}` to read a document. The server name
is optional for a read when only one server offers resources. The tool rejects
unknown arguments before contacting any server. It shows at most 16,000
characters, including for errors, and marks truncated results. For binary files
it reports the URI, type and size. With managed context, resource text stays
in the tool result even for long documents.

The server's `"tools"` list controls its own tools. To turn off its resources
as well, use `/mcp off docs`. If you select tools with `--tools`, include
`mcp_resource` to keep resource access for the agent and its delegates.

### Tool-Filter: nur einen Teil der Werkzeuge eines Servers laden

Manche MCP-Server bieten sehr viele Werkzeuge an — der Azure-MCP-Server etwa über 70. Jedes
davon geht mit seinem vollen JSON-Schema in **jeden** LLM-Aufruf ein, egal ob es gebraucht
wird — das kostet spürbar Kontext-Tokens, bei jedem einzelnen Schritt des Agenten. Für einen
Server, den du nur wegen zwei, drei Werkzeugen eingebunden hast, ist das reine Verschwendung.

Der Ausweg ist eine **Allowlist** pro Server in `.mcp.json`:

```jsonc
{
  "mcpServers": {
    "azure": {
      "command": "npx",
      "args": ["-y", "@azure/mcp"],
      "tools": ["group_list", "storage_blob_list"]
    }
  }
}
```

Fehlt `"tools"` oder ist es leer, sind — wie bisher — alle Werkzeuge des Servers aktiv. Ist
sie gesetzt, gehen nur die genannten Namen in die Registry und damit ins Schema; die anderen
68 Werkzeuge existieren für den Agenten schlicht nicht. Ein Name in der Liste, den der
Server gar nicht anbietet (Tippfehler), fällt beim Start als `[WARN]`-Zeile auf stderr auf,
statt das Werkzeug still verschwinden zu lassen.

Live umschaltbar ist der Filter auch, ohne die Datei zu ändern:

```text
/mcp tools azure          # Werkzeuge von 'azure' auflisten, mit Status (● aktiv / ○ aus)
/mcp on  azure group_list        # ein einzelnes Werkzeug einschalten
/mcp off azure storage_blob_list # … oder ausschalten
```

Die Server-Liste (`/mcp` ohne Argument) zeigt bei aktivem Filter `<aktiv>/<angeboten> Tools`
statt der einfachen Zahl — so ist auf einen Blick sichtbar, dass nicht alles geladen ist. Ein
Um-/Ausschalten wirkt sofort auf den laufenden Agenten, ohne Neustart des Servers.

### Benutzerweite MCP-Server

Neben der Projekt-`.mcp.json` gibt es eine **benutzerweite** Ebene, z. B.
`~/.agentkit/.mcp.json` (Windows: `%USERPROFILE%\.agentkit\.mcp.json`, per
`$AGENTKIT_HOME` überschreibbar). Sie wird **immer** mit der Projekt-/expliziten
Config gemerged — bei gleichem Servernamen gewinnt die Projekt-/explizite Ebene,
die benutzerweite liefert nur den Fallback für Server, die das Projekt nicht kennt.
Nur `--no-mcp` schaltet beide Ebenen komplett ab.

Ein Wort zur Sicherheit, weil die Präzedenz hier Codeausführung betrifft: ein
MCP-Server wird beim Start als Prozess ausgeführt, und zwar **ohne Rückfrage** —
der Freigabe-Dialog, den `run_shell` auslöst, gilt für MCP-Server nicht. Eine
`.mcp.json` aus einem fremden Repository kann deshalb den Namen eines Servers
übernehmen, dem du benutzerweit vertraust, und damit auch die `--mcp`-Allowlist
aushebeln, die nur auf den Namen schaut. Passiert das, meldet agentkit es beim
Start als `[WARN]` (im TUI als gelbe Notiz) und nennt beide Kommandos — prüfe in
dem Fall, was die Projekt-Config da startet, bevor du weiterarbeitest.
Kollisionen mit identischem Kommando bleiben still, dort ändert sich nichts.

Windows-Hinweis: npx-basierte Server brauchen unter Windows
`"command": "cmd", "args": ["/c", "npx", "-y", …]`, weil Windows' `CreateProcess`
kein `PATHEXT` auflöst (`npx` ist eigentlich `npx.cmd`, ein direkter
`Command::new("npx")` scheitert dort).

### Kaltstart-Falle bei `uv run` / `npx`

Ein Server, den ein Paketmanager startet, löst beim **ersten** Aufruf seine Abhängigkeiten
auf und installiert sie. Das dauert leicht länger als die Handshake-Frist von 15 s — der
Server erscheint dann als *nicht verbunden*, obwohl er in Ordnung ist (warm startet derselbe
Server in Sekundenbruchteilen). Zwei Auswege:

```bash
uv run pfad/zum/server.py < /dev/null    # einmal manuell starten, Cache füllen
AGENTKIT_MCP_HANDSHAKE_TIMEOUT=120 agentkit "…"   # oder die Frist hochsetzen
```

`AGENTKIT_MCP_HANDSHAKE_TIMEOUT` defaults to 15 seconds for the handshake.
`AGENTKIT_MCP_CALL_TIMEOUT` defaults to 120 seconds per tool call, resource
read or resource list. All pages of one server's list share that deadline.

A server can send a JSON-RPC error with the id `null` when it could not read the id of the
message it rejects. A stdio call that is waiting at that moment goes on waiting for its answer.
If none comes, its error message quotes the code and the message of that error. A call to a
URL server that gets no other response ends with that error.

### Beispiel: der OKF-Wissensserver

[okf-skills](https://github.com/rudi77/okf-skills) bringt einen **read-only** MCP-Server über
ein OKF-Wissensbündel mit (`servers/blumatix_okf_mcp.py`): `get_index`, `search_concepts`,
`read_concept`, `get_neighbors`, `get_stale_concepts`, `get_unverified_concepts`. Er schreibt
nie — er beantwortet Fragen an die Unternehmenswissensbasis.

```jsonc
// .mcp.json
{
  "mcpServers": {
    "okf": {
      "command": "uv",
      "args": ["run", "/pfad/zu/okf-skills/servers/blumatix_okf_mcp.py"],
      "env": { "OKF_BUNDLE": "/pfad/zum/projekt/.okf" }
    }
  }
}
```

Den Script-Pfad **absolut** angeben: agentkit startet den Server im eigenen Arbeitsverzeichnis,
nicht in dem des Servers. Das Bündel wählt der Server in dieser Reihenfolge — erstes
CLI-Argument, dann `$OKF_BUNDLE`, sonst `./.okf`. Ein fehlendes Bündel ist kein Startfehler,
sondern eine lesbare Fehlermeldung beim ersten Tool-Aufruf.

Die Werkzeuge heißen dann `mcp__okf__get_index` usw. Gegenstück auf der Skill-Seite ist
[Abschnitt 10](#10-skills): dieselben Bündel *schreiben* die okf-Skills.

### agentkit selbst als MCP-Server

Use `agentkit mcp-serve` to let another agent delegate work to agentkit over
stdio. For example, register the server in Claude Code with the path to your project.

```bash
claude mcp add agentkit -- agentkit mcp-serve -w /path/to/project
```

```json
{
  "mcpServers": {
    "agentkit": {
      "command": "agentkit",
      "args": ["mcp-serve", "-w", "/path/to/project", "--graph", ".agentkit/graph", "--expose-tools"]
    }
  }
}
```

The default tool, `agentkit`, takes a `prompt`. Each call builds a fresh agent,
runs the task in the workspace and returns the final answer. The trace goes to
stderr. The JSON configuration above also enables `--expose-tools` for direct
access to the agent's tools, including file, Git and graph tools. The server
reports declared effects through `readOnlyHint` and `destructiveHint`.

The server also starts the MCP servers from the project's and your user-wide `.mcp.json`.
One of them can be the server itself, for example when the JSON above is saved as the
`.mcp.json` of that project. If another program such as Claude Code starts the server, it then
starts one copy of itself and shows that copy as connected. The copy does not start itself
again and reports the entry as not connected. All other servers work at every level. With
several different entries for agentkit, a server started by such a copy starts no further
agentkit. `--no-mcp` avoids the copies.

agentkit recognises a server by command, arguments and configured environment. It passes them
on as hashes in the environment variable `AGENTKIT_MCP_CHAIN`. A wrapper that does not pass the
environment on, for example a container, hides them: use `--no-mcp` there.

The usual options such as `--provider`, `--model`, `--hooks`, `--dry-run` and
`--token-limit` apply. Since stdin carries protocol messages, `run_shell`
cannot ask for approval. It runs only programs on the allow list unless you
pass `-y` to approve all commands.

Calls run one at a time, but the server keeps reading. It answers `ping` at once. If the
client cancels a call (`notifications/cancelled`), a delegated task stops like after Ctrl-C,
a waiting call does not start, and neither gets a reply. A directly exposed tool that is
already running runs to its end. The end of stdin cancels nothing: the server finishes the
calls it has received.

A request line longer than 32 MiB gets the error `-32600` with the id `null`.
The server skips that line and keeps serving. If the knowledge graph cannot be
opened when `agentkit` is called, that call returns an error and the server keeps
serving. With `--expose-tools` the server also opens the graph once at its start and
ends with exit 1 if that fails.

#### Share a skill as a resource and a prompt

Suppose `./shared/review/SKILL.md` contains the following text.

```markdown
---
name: review
description: Check a change
---
Review $ARGUMENTS.
```

Start the server with `agentkit mcp-serve --expose-skills --skills ./shared`.
The client can now inspect the original file or ask for a ready-to-use message.
Neither request runs the skill, calls a model or requires `--expose-tools`.

| Request | Result |
|---|---|
| `resources/list` | Each skill's name, description, Markdown type and URI. |
| `resources/read` with `{"uri":"agentkit://skills/review"}` | The full Markdown file including front matter and literal placeholders. Use the exact URI from the list. |
| `prompts/list` | Skill names and descriptions. A body containing `$ARGUMENTS` declares one optional string named `arguments`. |
| `prompts/get` with `{"name":"review","arguments":{"arguments":"the patch"}}` | One user message containing `Review the patch.` Omitted arguments expand to empty text. |

Prompt messages omit front matter and leave `${CLAUDE_SKILL_DIR}` literal.
Inspect the text before adding it to a conversation. If a `prompts/get`
reply would exceed 32 MiB after JSON escaping, the server returns `-32602`
before expanding the prompt. You can retry with a shorter argument.

Only share trusted directories. The server uses the `--skills` directories
(repeatable) or the selected profile's `skills` setting. It checks the open
file against its root before reading. This check uses Windows file handles,
`/proc/self/fd` on Linux and Android, or `F_GETPATH` on macOS. Files whose
location cannot be verified are skipped, including on unsupported platforms.
The first folder or skill name wins on duplicates. Automatically installed
skills, command profiles and graph documents are never added to this catalog
implicitly. Both lists are single pages. Restart the server to refresh them.
Without `--expose-skills`, the server advertises tools only and rejects
resource and prompt requests with `-32601` (method not found).

### agentkit im Editor (ACP)

`agentkit acp` speaks the **Agent Client Protocol**, which editors like Zed use to run an agent
as a child process. The editor shows the answer, every tool call and the plan.
Approvals appear as a dialog in the editor: a shell command with its command line, a
`web_fetch` as a fetch with its URL.

```json
// Zed: settings.json
{
  "agent_servers": {
    "agentkit": {
      "command": "agentkit",
      "args": ["acp", "--provider", "anthropic"]
    }
  }
}
```

Jede Editor-Sitzung bekommt einen eigenen Agenten im Projektverzeichnis des Editors (das
ersetzt `-w`) und behält ihren Verlauf über mehrere Nachrichten. „Immer erlauben" gilt für
das Programm (erstes Wort des Befehls) in dieser Sitzung. MCP-Server, die der Editor beim
Anlegen der Sitzung mitschickt, übernimmt agentkit noch nicht; es lädt seine eigene
`.mcp.json` wie gewohnt.

To correct a running task in an ACP client, send another `session/prompt`
with the same `sessionId` and a new request ID. Send [images](#image-input) only when starting a new turn.
The agent processes the extra input after the current tool batch and before
the next model call. A `user_message_chunk` update marks where each correction
enters the conversation, separating any draft from the revised answer.
All accepted requests share one update stream and each
gets a reply when the turn ends. `session/cancel` cancels them together.
Wait for the reply before sending a separate task. An overlapping prompt
with no usable text or no room in the active queue returns `-32602`. This
also applies when the last step has started, a plan awaits approval, or
the selected mode and the active worker disagree on whether to plan.
Changing modes leaves the current worker's tools in place. If the worker
crashes, all joined requests receive `-32603`. Start a new session or load this one again
to continue.

**Stored sessions.** After each turn the history of a session is stored in the
[session files](#17-repl-befehle-und-tui-tasten) of the project. An editor that supports
`session/load` can continue a session later, and `agentkit --resume` lists it in the
terminal. Do not use one session in two places at the same time: each writes the whole
history.

**Unanswered approvals.** A permission request without an answer is denied after five
minutes. `agentkit acp --permission-timeout 1h` changes that (`90s`, `10m`, `1h`).

**Token limit.** `--token-limit N` holds for each turn, as in the REPL. A turn over the limit
ends with a message and the stop reason `max_tokens`; the next turn starts from zero.
Carrying out an approved plan counts as a turn of its own. The options `--timeout`,
`--trace` and `--usage-file` belong to a single run: `acp`, `mcp-serve` and `gateway`
refuse them with exit code 3.

### agentkit auf einem anderen Rechner (ACP über TCP)

Der Agent muss nicht auf dem Rechner des Editors laufen. Auf dem entfernten Rechner (Linux
oder Windows) startet ein Server, beim Editor eine Brücke, die an seiner Stelle spricht:

```text
Editor ──stdio── agentkit acp --connect HOST:PORT [--dir PFAD]     (beim Editor)
                          │  TCP
                 agentkit acp --listen ADDR:PORT -w WURZEL          (entfernter Rechner)
```

Der Agent arbeitet auf dem Dateisystem des **Servers**: Dateien, Shell-Befehle, Modell-Zugang
und `.mcp.json` liegen dort. Der Editor zeigt Antwort, Werkzeug-Aufrufe und Freigabe-Dialoge.

**Server.** `-w` ist die Wurzel, unter der jede Sitzung arbeitet; alle übrigen Optionen
(`--provider`, `--model`, `-y` …) gelten wie bei `agentkit acp`.

```bash
agentkit acp --listen 127.0.0.1:7777 -w /srv/projekte --provider anthropic
```

**Brücke.** Sie braucht weder Modell noch Zugangsdaten, nur die Adresse und das Token:

```json
// Zed: settings.json
{
  "agent_servers": {
    "agentkit-remote": {
      "command": "agentkit",
      "args": ["acp", "--connect", "10.8.0.5:7777", "--dir", "mein-projekt"]
    }
  }
}
```

- **Token.** Beim ersten Start legt der Server ein Token in `~/.agentkit/acp-token` an und
  nennt den Pfad. Auf dem Rechner des Editors gehört dasselbe Token in dieselbe Datei oder
  in die Umgebungsvariable `AGENTKIT_ACP_TOKEN` (sie hat auf beiden Seiten Vorrang). Aus
  einer `.env` wird die Variable nicht gelesen.
- **Verzeichnis.** `--dir` nennt das Arbeitsverzeichnis auf dem Server, relativ zur Wurzel
  oder absolut. Ohne `--dir` gilt das Projektverzeichnis des Editors — das passt nur, wenn
  derselbe Pfad auch auf dem Server unter der Wurzel liegt. Das Verzeichnis muss existieren;
  außerhalb der Wurzel lehnt der Server die Sitzung ab.
- **End of the connection.** The server stops running tasks. The history of the sessions
  stays on the server, and an editor that supports `session/load` can continue them. If a
  connection breaks without being closed (cable pulled, computer asleep), the server only
  notices at its next write.
- **Sicherheit.** Die Verbindung ist **nicht verschlüsselt**: Token und Sitzungsinhalt laufen
  im Klartext. Der Server bindet nur an die genannte Adresse — `127.0.0.1` für einen Tunnel
  (`ssh -L 7777:127.0.0.1:7777 host`), sonst die Adresse eines VPN (WireGuard, Tailscale)
  oder eines vertrauten Netzes. Wer das Token hat, kann unter der Wurzel lesen, schreiben
  und nach Freigabe Befehle ausführen; mit `-y` ohne Freigabe.

**Windows als Server.** Shell-Befehle laufen dort in PowerShell. Damit der Server ohne
angemeldeten Benutzer läuft, eignet sich eine geplante Aufgabe beim Systemstart unter einem
eigenen Konto mit wenig Rechten — Token, `config.json` und Zugangsdaten liegen dann in
dessen `%USERPROFILE%\.agentkit`:

```powershell
schtasks /Create /TN agentkit-acp /SC ONSTART /RU agentkit-dienst /RP * `
  /TR "agentkit acp --listen 10.8.0.5:7777 -w D:\projekte"
New-NetFirewallRule -DisplayName "agentkit acp" -Direction Inbound -Protocol TCP `
  -LocalPort 7777 -RemoteAddress 10.8.0.0/24 -Action Allow
```

Die Firewall-Regel ist nur nötig, wenn der Server an eine andere Adresse als `127.0.0.1`
bindet.

---

### agentkit from a chat (Telegram)

`agentkit gateway` connects a Telegram bot with the agent. The gateway runs on the
computer with the projects and asks Telegram for new messages, so it needs no public
address.

1. In Telegram, write `/newbot` to `@BotFather` and copy the token.
2. Create `~/.agentkit/gateway.json`:

   ```json
   {
     "telegram": {
       "token": "123456:ABC...",
       "users": [],
       "chats": {}
     }
   }
   ```

   The environment variable `AGENTKIT_TELEGRAM_TOKEN` replaces `token`, but not from a `.env`
   file: that would let a project choose the bot.
3. Start `agentkit gateway` and write to the bot. The log shows
   `ignored user 111111 in chat 111111 (not configured)`.
4. Enter both IDs and restart. In a private chat they are the same:

   ```json
   "users": [111111],
   "chats": {"111111": "/srv/projects/shop"}
   ```

Each chat works in its own directory with its own session. For a second project, create a
group with the bot and add the chat ID of the group. By default a bot in a group only sees
commands and replies to its messages; `/setprivacy` at `@BotFather` changes that.

Other options go to the agent, for example
`agentkit gateway --provider anthropic --sandbox`.

| In the chat | Effect |
|---|---|
| a text | a task; during a run a correction |
| a document or image, with or without text | is stored in `.agentkit/chat/` of the project and named to the agent; images are also sent to the model; if it refuses them, it gets only the path |
| `/get PATH` | sends a file of the project |
| `/stop`, `/new` | stops the run, starts a new session |
| `/plan`, `/ask` | plan first and then decide, or run tasks directly |

You can also ask the agent for a file ("send me the report as a PDF"); it attaches it to
its answer. Only files inside the project directory are sent. Telegram limits a bot to
20 MB per received and 50 MB per sent file.

Shell commands need an approval by a button. A question without an answer counts as denied
after 24 hours.

The end of the gateway stops a run, but not the session: after a restart your next message
continues it. `/new` starts a new one. The gateway keeps the session of each chat in
`gateway.sessions/` next to `gateway.json`; the history is an ordinary
[session file](#17-repl-befehle-und-tui-tasten) of the project.

You can use the terminal and the chat in the same project at the same time, but not in the
same session: each side writes the whole history after its turn and so overwrites the turns
of the other. A plain `agentkit` starts a session of its own. `agentkit -c` continues the
latest session of the project, which can be the one of the chat; stop the gateway first if
you want to take that one over.

**Security.** Whoever controls a listed Telegram account can read and change the files of
the project and approve commands. Therefore `-y` is refused, only listed users in listed
chats are served, and strangers get no answer. All messages and files pass through the
servers of Telegram and are not end-to-end encrypted. On Linux, `--sandbox` also limits
what approved commands can write.

## 13. Sicherheit

- **Sandbox:** Alle Datei-/Ausführ-Werkzeuge sind auf das Arbeitsverzeichnis (`-w`) beschränkt.
  Pfade außerhalb werden abgelehnt.
- **Read-only directories.** Use `--allow-read DIR` repeatedly to make external
  reference material available to `read_file`, `list_files`, `glob_files`, `grep`,
  `repo_map` and `read_pdf` by absolute path when enabled. Relative paths still resolve against
  the workspace. Symlinks leading outside the allowed roots are rejected.
  This option grants no write access to `write_file` or `edit_file`. Shell
  commands already have their own access to the filesystem.
- **Write-protected paths:** `--protect-paths 'tests/**,*.lock'` takes comma-separated path
  patterns. `write_file` and `edit_file` refuse **existing** files that match, for the main
  agent and every sub-agent; creating new files stays allowed. The spelling of the path does
  not matter: `sub/../x.lock`, an absolute path and, where the file system ignores it, a different case
  count as the same file. Meant for files a task must not change (such as tests that are
  checked against later). `run_shell` also refuses the obvious ways to write such files
  (redirection, `tee`, `sed -i`, `cp`/`mv`, writing from an embedded script); that is a
  heuristic, not complete protection. Reading and executing stay possible.
- **Freigabe für Shell-Befehle:** `run_shell` fragt standardmäßig **vor jeder Ausführung** nach
  (im REPL über stdin, im TUI per Dialog). `--yes`/`-y` erlaubt automatisch — nur nutzen, wenn
  du dem Auftrag und der Umgebung vertraust (z. B. in einer isolierten CI). Für eine dauerhafte,
  aber auf einzelne Programme begrenzte Freigabe gibt es die `allow`-Liste in
  `~/.agentkit/config.json` (Antwort `[d]auerhaft` bei der Rückfrage, oder `/permissions allow
  <programm>`) — siehe Abschnitt 17 ("REPL-Befehle und TUI-Tasten").
- **`--dry-run`:** führt den Loop aus, **blockiert aber zerstörerische** Schreib-/MCP-Aktionen
  (nach der Wirkung, die ein Werkzeug deklariert; ohne Angabe nach seinem Namen) und
  protokolliert nur, was versucht wurde. Gut zum
  gefahrlosen Ausprobieren eines Auftrags.
- **Hooks:** your own shell commands before and after each tool call, before each prompt,
  after each answer and at the start and end of a session — for a formatter and linter after
  every change or a policy before every command. Details in the section [Hooks](#hooks) below.
- **Web access (`web_fetch`, opt-in):** off by default. With `AGENTKIT_WEB_FETCH=1` or
  `"web_fetch": true` in `config.json` the agent gets the `web_fetch` tool: one GET of a
  public `http://` or `https://` URL. Each fetch asks for approval like a shell command (shown
  as `web_fetch <url>`, with `;`, `&`, `|`, `$`, `<`, `>` and backticks percent-encoded so the
  URL stays one command; an ACP editor shows a fetch with the plain URL instead; "always allow"
  for it never covers a shell command that starts with `web_fetch`, nor the reverse; `-y`,
  `"allow": ["web_fetch"]` in `config.json` or `allow: web_fetch` in the
  [front matter](#leitplanken-denyallow) of the instructions skip the question,
  `deny: web_fetch` there blocks it even with `-y`), and
  `--dry-run` blocks it. Each `allow` rule holds for one of the two: `web_fetch` for this tool,
  `shell:web_fetch` for a shell program of that name; `deny: web_fetch` blocks both.
  Addresses in local or private networks (loopback, `10.x`,
  `192.168.x`, `169.254.x` with cloud metadata services, IPv6 outside global unicast, and IPv4
  addresses hidden in IPv6 forms) are refused, also when a host name resolves there. Redirects
  are followed only on the approved host (at most 5); a redirect to another host is reported
  to the agent, which has to fetch that URL again (and so asks again). No proxy from the
  environment, no cookies, no credentials, also not in a redirect target. At most 2 MB are
  read, and the text is cut to fit one tool result (about 15000 characters); only text, HTML,
  JSON and XML are shown, control characters are removed. The result is marked as
  untrusted external content: a web page can contain instructions aimed at the agent, so
  combine web access with `-y` only in a run whose other tools you would also give to a
  stranger's text.
- **Write sandbox for shell commands (`--sandbox`, Linux):** `run_shell` and the background
  shells can otherwise write anywhere your user may write. With `--sandbox` (or
  `AGENTKIT_SANDBOX=1`) the kernel (Landlock) lets these commands, and everything they start,
  write only beneath the workspace (`-w`), the directories added with `--add-dir`/`/add-dir`, a
  private temp directory (set as `TMPDIR`, removed when agentkit exits) and `/dev/null`. Each of
  these directories is opened once, when it becomes known; replacing it later with a link does
  not move the writable area. Everything else stays readable, but files there cannot be written,
  created, deleted, renamed or truncated — including `/tmp`, `/dev/shm` and your home directory.

  What it does **not** cover: the network (see `--sandbox-no-tcp` below); changing the mode, owner, timestamps or extended
  attributes of files your user owns outside the workspace (`chmod`, `chown`, `touch`,
  `setfattr` still work there — Landlock ABI 3 does not handle them); agentkit itself, hooks,
  the TUI `!` command and MCP servers.

  The verification commands of `agentkit work` (`--verify-command`) run under the same sandbox:
  they may write only in the item's workspace (its worktree under `--git-isolation`), the
  private temp directory and `/dev/null`. If the sandbox cannot be enforced, the run stops with
  an error instead of running the command unsandboxed. The workspace is opened anew for each
  verification command, and a path with a symbolic link in any component is refused, so a link
  swapped in by a parallel item cannot widen the writable area.

  In `agentkit work --git-isolation` an implementation, test, documentation, discovery or
  analysis item writes only in its own worktree. Planning, review and integration items get no
  worktree; they run in the project workspace, so that whole workspace is writable for them.

  Approval works as before; the sandbox limits what an approved command can do. It needs Linux
  6.2 or newer with Landlock enabled and a build with the `sandbox` feature (the release
  binaries have it). If it cannot be enforced — another OS, an older kernel, a build without
  the feature — agentkit stops at start with an error and exit 3 instead of running
  unsandboxed; the start check really applies a ruleset to a short-lived thread. `acp
  --connect` with `--sandbox` is refused the same way: the bridge runs no shell, set
  `--sandbox` on the server (`acp --listen`). Consequences to know: tools that write to caches
  in your home directory (`~/.cargo`, `~/.npm`, `~/.cache`) fail unless you add those
  directories with `--add-dir`; in a workspace that is a subdirectory of a Git repository,
  `git add`/`git commit` fail because `.git` lies outside — add the repository root with
  `--add-dir`; `sudo` and other setuid programs do not gain privileges. `--sandbox` is
  recognised anywhere before `--`, also right after a verb option that expects a value:
  `work create --title --sandbox` reads it as the flag, not as the title.
- **No TCP for shell commands (`--sandbox-no-tcp`, Linux 6.7+):** turns on `--sandbox` and also
  denies the same commands, and everything they start, binding and connecting TCP sockets, on
  every address and port. `AGENTKIT_SANDBOX_NO_TCP=1` does the same. `git push`, `curl`, package
  downloads and tests or development servers that use a TCP port, also on `localhost`, then fail
  with "Permission denied".

  It is not a complete network block. **Not** covered: UDP, so ordinary DNS lookups work (DNS over
  TCP does not); Unix sockets (for example a local Docker daemon); other protocols; and a program that listens without binding
  an address first: it still gets a free port from the kernel. agentkit's own connections are not
  affected: the model endpoint, MCP servers over HTTP and `web_fetch` keep working, and so do the
  parts `--sandbox` does not cover (hooks, the TUI `!` command, stdio MCP servers and
  [language servers](#language-server-diagnostics-lsp)).

  It needs Landlock ABI 4 (Linux 6.7 or newer). If TCP cannot be blocked, agentkit stops at start
  with an error and exit 3; it never continues with the write sandbox alone. `--sandbox` without
  this option still needs only Linux 6.2.

  Set in `config.json` (`"env": {"AGENTKIT_SANDBOX_NO_TCP": "1"}`, likewise `AGENTKIT_SANDBOX`),
  the sandbox stays on for every run: a project `.env` can switch either variable on, not off.
- **Secrets:** Lege API-Keys in `.env` (nicht einchecken) oder in Umgebungsvariablen — nie in
  Skripte/Prompts. Bedenke: `run_shell` kann alles, was deine Shell kann.
- **Keys in child processes:** `run_shell` and MCP servers inherit the full environment by
  default, so `run_shell("env")` hands `AZURE_OPENAI_API_KEY`, `OPENAI_API_KEY` and
  `ANTHROPIC_API_KEY` to the model, the trace and the session. With `AGENTKIT_SCRUB_ENV=1` (or
  `true`) these children no longer get those three variables; a key that an MCP server's own
  `env` sets explicitly is kept. Off by default because a project's own tests may need the same
  keys. Hooks and `!` in the TUI run commands you wrote and are not scrubbed. A key under any
  other variable name, or in a file, is not recognised. It is hygiene, not a sandbox: on Linux a
  child of the same user can still read the agent's own environment (`/proc/<pid>/environ`).

### Wer entscheidet, ob ein Shell-Befehl läuft

Mehrere Stellen können einen `run_shell`-Aufruf sperren oder freigeben. Sie werden in dieser
Reihenfolge geprüft; die erste, die entscheidet, gewinnt:

| # | Stelle | Wirkung | Wo gesetzt |
|---|---|---|---|
| 1 | `pre_tool`-Hook mit Exit 2 | sperrt | `~/.agentkit/hooks.json`, `--hooks FILE` ([Hooks](#hooks)) |
| 2 | `deny` in `AGENTS.md` | sperrt — **auch mit `-y`** | Frontmatter der globalen oder der Projekt-`AGENTS.md` ([Leitplanken](#leitplanken-denyallow)) |
| 3 | `--protect-paths` | sperrt Schreibwege auf geschützte Dateien | Kommandozeile |
| 4 | `allow` in `AGENTS.md` | gibt frei | Frontmatter; das `allow` der **Projekt**-Datei gilt erst nach Bestätigung (siehe unten) |
| 5 | `-y` / `--mode auto` | gibt alles frei | Kommandozeile; im REPL/TUI auch der Modus-Wechsel. Wird nie gespeichert |
| 6 | Allowlist je Programm | gibt frei | `allow` in `config.json`, `AGENTKIT_ALLOW`, Antwort `[d]auerhaft`, `/permissions allow`; für die Sitzung: Antwort `[i]mmer` |
| 7 | Rückfrage | du entscheidest | REPL über stdin, TUI per Dialog, bei `agentkit acp` der Editor |

- **`-y` und `--mode auto` sind dasselbe.** `--mode` kennt daneben `nachfragen` (der Default)
  und `plan`.
- **Ohne Rückfrage-Kanal** (`-q`, `--each`, `agentkit mcp-serve`) entfällt
  Stufe 7: was bis dahin nicht freigegeben ist, wird abgelehnt.
- **Das `allow` einer Projekt-`AGENTS.md`** stammt aus dem Repository, nicht von dir. Beim
  ersten interaktiven Start fragt agentkit einmal, ob die Liste gelten soll; `agentkit config
  trust` im Projektverzeichnis bestätigt sie ohne Lauf. Die Bestätigung gilt für genau diese
  Liste in diesem Verzeichnis — ändert sie sich, wird neu gefragt. In nicht interaktiven Läufen
  bleibt eine unbestätigte Liste wirkungslos, und eine Zeile auf stderr sagt das.

**`--dry-run` oder `--patch`?** Beide zeigen, was ein Auftrag täte, bevor etwas geschieht:

- `--patch` works on a **copy of the workspace** and prints the changes as a unified diff.
  The agent really runs everything and can check its result; you apply the diff yourself.
  Only what lies in the workspace is captured. Changed binary or non-UTF-8 files are left out
  of the diff; the run then warns on stderr and exits with code 1 (incomplete patch).
- `--dry-run` **blockiert** zerstörerische Werkzeuge und protokolliert den Versuch. Das wirkt
  auch auf Werkzeuge ohne Dateibezug, etwa MCP-Server, die `--patch` nicht einfängt. Der Agent
  sieht dafür keine Wirkung seiner Schritte und kann nichts prüfen.

### Hooks

Hooks run shell commands when a session begins or ends, before a prompt, after an
answer and around tool calls. For example, a prompt policy can block a request before
the model sees it or a cached answer is returned.

Hooks run without approval in the current workspace. Keep scripts in a directory you
control. A relative path such as `./log.sh` lets the workspace supply the program.
This Bash example assumes you installed your scripts in `~/.agentkit` and have
Python 3, Cargo and `notify-send` available. Only run project build tools in projects
you trust.

```json
{
  "session_start": [{"command": "~/.agentkit/log.sh start"}],
  "user_prompt": [{"command": "python3 ~/.agentkit/prompt_policy.py"}],
  "pre_tool": [
    {"matcher": "run_shell", "command": "python3 ~/.agentkit/policy.py"}
  ],
  "post_tool": [
    {"matcher": "write_file|edit_file", "command": "cargo fmt && cargo clippy -q", "timeout": 120}
  ],
  "stop": [{"command": "notify-send 'agentkit is done'"}],
  "session_end": [{"command": "~/.agentkit/log.sh end"}],
  "work_notice": [{"command": "python3 ~/.agentkit/work_notice.py"}]
}
```

| Event | When | Extra variables | Exit 2 |
|---|---|---|---|
| `pre_tool` | before a tool call | `AGENTKIT_TOOL`, `AGENTKIT_TOOL_ARGS` (JSON) | the tool does not run; the agent gets the hook's output as the reason |
| `post_tool` | after a tool call | as `pre_tool`, plus `AGENTKIT_TOOL_RESULT` | the output is appended to the result, for example lint errors the agent then fixes |
| `user_prompt` | before a model call or cache hit for a user turn | `AGENTKIT_PROMPT` | blocks the turn and reports the hook's reason (exit 1 for a one-shot run) |
| `stop` | after an answer, including a cached answer | `AGENTKIT_ANSWER` | shows a warning |
| `session_start` | when a session begins | — | shows a warning |
| `session_end` | when a session ends | — | shows a warning |
| `work_notice` | when a run of `agentkit work` needs a person | — (JSON on stdin) | shows a warning |

`work_notice` gets one line of JSON on stdin with `event`, `reason` (`awaiting_approval`,
`blocked` or `budget`), `project`, `title`, `run`, `items` (the item ids concerned) and
`text` (one line to show). It is plain ASCII; other characters are `\u` escapes. Titles can
come from anywhere, so read them from the JSON and do not paste them into a command line.
See the [agentkit-work README](../../agentkit_work/README.md#notice-when-a-run-needs-a-person)
for when it fires and for examples.

- agentkit loads `~/.agentkit/hooks.json` and the file specified by `--hooks FILE` or
  `AGENTKIT_HOOKS`. It never searches the repository for hook files. Run
  `agentkit config show` to see how many hooks are active.
- Commands use the same shell as `run_shell` (Bash or Windows PowerShell).
  agentkit creates a missing workspace for hooks. With `--patch` all hooks run in the
  temporary copy, and the diff includes changes made by both session hooks.
  Every hook receives `AGENTKIT_HOOK_EVENT`. Prompt, answer and result variables contain
  the first 8,000 characters, with embedded NULs replaced by U+FFFD.
- `AGENTKIT_TOOL_ARGS` holds the full arguments up to the size one environment variable
  can have on Linux (128 KiB including the name; agentkit uses the same limit on every
  system). Above that, a call matched by a `pre_tool` hook is refused: neither the hook nor the tool runs,
  and the agent is told to split the call. The same happens when the environment as a whole
  is too large. A `post_tool` hook gets the first 8,000 characters followed by
  `…[truncated]` in both cases.
- If your hook passes `AGENTKIT_TOOL_ARGS` on to another program's command line, that
  program has its own, often smaller limit (about 32,000 characters on Windows). Check in
  the hook that the program started, and exit 2 if it did not. Otherwise the call goes
  through unchecked. Reading the variable inside the program avoids the problem.
- `matcher` is a regular expression on the whole tool name. Omit it to match every
  supported tool. A matcher on a non-tool event invalidates the file. Tool hooks cover
  coding, MCP and graph tools wherever available, including demo agents, sub-agents,
  swarm members and work items. MCP hooks use the calling session's workspace.
- Exit 0 means success. A command that fails to start for another reason, exceeds its `timeout` (default
  60 seconds) or exits with a code other than 0 or 2 allows the operation to continue.
  The tool result carries a note, or agentkit warns on stderr for other events.
  Cancelling a pending prompt or pre-tool check prevents the prompt or call from proceeding.
- Rejected prompts stay out of conversation history and the REPL history file.
  The REPL writes an accepted prompt to that file before it calls the model, so a run
  that is killed does not lose it.
  The TUI still displays submitted input and keeps it in its in-memory input history.
  `-p` reports the reason on stderr, ACP sends a message before returning `cancelled`,
  and `mcp-serve` includes the reason in the tool error. A failed or cancelled turn
  does not trigger `stop`.
- A session spans one REPL, TUI, one-shot invocation (including `--each`), `mcp-serve`
  process or ACP editor session. The deadline for `--timeout` includes `session_end`.
  A forced exit can skip or interrupt that hook. Sub-agents, swarm members and work
  items have no user turns of their own.

### Language-server diagnostics (LSP)

After a successful `write_file` or `edit_file`, the agent can see errors and warnings
for the changed file in the tool result. This is off by default. Install a language
server that publishes diagnostics over stdio and add an `lsp` block to
`~/.agentkit/config.json` (or `$AGENTKIT_HOME/config.json`). If you override
`AGENTKIT_HOME`, use an absolute path. An empty override disables the user
configuration directory. LSP ignores relative configuration paths.

```json
{
  "lsp": {
    "rust":       {"command": ["rust-analyzer"], "extensions": ["rs"], "wait_ms": 5000},
    "typescript": {"command": ["typescript-language-server", "--stdio"], "extensions": ["ts", "tsx"]},
    "python":     {"command": ["pyright-langserver", "--stdio"], "extensions": ["py"]}
  }
}
```

- Each key supplies the document's `languageId`. List the executable and arguments
  separately in `command`. Extensions are case-insensitive. If two entries claim the
  same extension, the first in alphabetical order wins and agentkit warns on stderr.
- The first matching edit starts the program in the workspace and allows up to ten
  seconds for initialization. **Only configure trusted programs and workspaces.**
  Servers run without an approval prompt and may run project code. **Even with
  `--sandbox`, servers and their children can write outside the workspace, and
  even with `--sandbox-no-tcp` they can use TCP.**
  Agentkit reads server commands only from the user configuration.
  `agentkit config show` lists them.
  Set `AGENTKIT_SCRUB_ENV=1` to remove provider keys from the server environment.
- `wait_ms` (default 3000, maximum 60000) limits the total wait for diagnostics
  after each edit, including time queued behind another edit on the same server.
  Agentkit skips diagnostics if another write has already replaced the edited text.
  When a server publishes several lists, agentkit uses the latest matching list
  after `settle_ms` of quiet (default 300), within the same deadline. Increase both
  settings if checks triggered by a save arrive late.
- After the first sync of a file, the server must include the matching document
  version in each publication. Otherwise a late report could describe an earlier
  edit. Servers that omit versions can time out on subsequent edits. When you
  switch files, agentkit closes the previous document so the server can read
  dependencies from disk after an undo or an external change.
- Results show up to 20 errors and warnings with one-based lines and columns.
  An empty list or hints alone produce “no errors or warnings”. A silent server
  produces “no diagnostics within N ms”. Only push diagnostics are supported.
  Use a [`post_tool` hook](#hooks) for a whole-project check such as `cargo check`.
- The agent, its sub-agents and swarm members share one process per language.
  Each work attempt has its own set. A failed server is reported once and disabled
  for that session. The edit still succeeds. At session end, agentkit requests
  shutdown and sends `exit`. A Windows Job Object or Unix process group also
  stops remaining workers on shutdown or forced agent exit. Unix processes that
  leave the group are outside this protection.

---

## 14. Workflows bauen — das Kochbuch

Die eigentliche Stärke: Du baust **ganze Abläufe**, indem du agentkit-Aufrufe mit den
Terminal-Mitteln (Pipes, Schleifen, Dateien, Exit-Codes) verkettest. Leitidee:

> **Ein Werkzeug bzw. ein Agent pro Schritt.** Nutze für Fakten deterministische Werkzeuge
> (`read-pdf`, `curl`/`Invoke-RestMethod`, Hashing, CSV) und für *Urteile* LLM-Agenten. Verkette
> sie über stdin/stdout; speichere Zwischenergebnisse als Dateien.

### Baustein A — Einzeltransformation

```powershell
# PowerShell
Get-Content bericht.txt -Raw | agentkit -p "Fasse in 5 Stichpunkten zusammen." > punkte.txt
```
```bash
# Bash
agentkit -p "Fasse in 5 Stichpunkten zusammen." < bericht.txt > punkte.txt
```

### Baustein B — Strukturierter Output (JSON) und weiterverarbeiten

`--format json` erzwingt gültiges JSON auf stdout (mit Validierung + Wiederholungen). Danach
liest ein normales Tool weiter:

```powershell
$json = Get-Content quelle.txt -Raw | agentkit -p --format json `
  --system "Antworte NUR mit {\"summe\": number, \"posten\": string[]}." "Extrahiere Summe und Posten."
$obj = $json | ConvertFrom-Json
"Summe: $($obj.summe)"
```
```bash
cat quelle.txt | agentkit -p --format json \
  --system 'Antworte NUR mit {"summe": number, "posten": string[]}.' \
  "Extrahiere Summe und Posten." | jq .summe
```

### Baustein C — Mehrstufige Pipe (jede Stufe ein spezialisierter Agent)

Jede Stufe bekommt ihren eigenen System-Prompt und macht genau eine Sache. Die Ausgabe der
einen ist die Eingabe der nächsten:

```bash
cat src/lib.rs \
 | agentkit -p --system-file prompts/extract.md  "Extrahiere alle öffentlichen Funktionen" \
 | agentkit -p --system-file prompts/rate.md      "Bewerte jede nach Komplexität" \
 | agentkit -p --system-file prompts/report.md    "Schreibe einen Markdown-Report" > report.md
```

### Baustein D — Fan-out über viele Dateien, ein Ordner pro Element

Das Muster des AP-Workflows: über eine Menge iterieren, je Element einen Ergebnisordner mit
allen Zwischenständen anlegen.

```powershell
# PowerShell
$OutDir = ".\out"
foreach ($f in Get-ChildItem .\inbox -Filter *.txt) {
    $dir = Join-Path $OutDir $f.BaseName
    New-Item -ItemType Directory -Force $dir | Out-Null
    $text = Get-Content $f.FullName -Raw
    # Summarize the input without tool calls.
    $text | agentkit -p --tools none "Fasse zusammen." | Set-Content (Join-Path $dir '1_summary.txt') -Encoding utf8
    # Classify the summary as JSON.
    Get-Content (Join-Path $dir '1_summary.txt') -Raw |
        agentkit -p --tools none --format json --system 'Antworte NUR mit {"prioritaet":"hoch|mittel|niedrig"}.' "Priorisiere." |
        Set-Content (Join-Path $dir '2_priority.json') -Encoding utf8
}
```
```bash
# Bash
for f in inbox/*.txt; do
  name="$(basename "${f%.*}")"; dir="out/$name"; mkdir -p "$dir"
  agentkit -p --tools none "Fasse zusammen." < "$f" > "$dir/1_summary.txt"
  agentkit -p --tools none --format json --system 'Antworte NUR mit {"prioritaet":"hoch|mittel|niedrig"}.' \
    "Priorisiere." < "$dir/1_summary.txt" > "$dir/2_priority.json"
done
```

### Baustein E — Fehlerbehandlung über Exit-Codes

```powershell
# PowerShell: nach jedem Aufruf $LASTEXITCODE prüfen
$out = Get-Content daten.txt -Raw | agentkit -p --format json "…"
if ($LASTEXITCODE -ne 0) { Write-Warning "Stufe fehlgeschlagen (Exit $LASTEXITCODE)"; continue }
```
```bash
# Bash: set -e bricht bei Fehler ab; oder gezielt prüfen
if ! result=$(agentkit -p --format json "…" < daten.txt); then
  echo "Stufe fehlgeschlagen ($?)" >&2; exit 1
fi
```

### Baustein F — Externe HTTP-API als eigene Stufe

Nicht alles ist eine LLM-Aufgabe. Eine Stufe kann auch ein Dienst sein — z. B. eine
Validierungs-API:

```powershell
$resp = Invoke-RestMethod -Method Post -Uri 'http://localhost:5080/api/v1/validate' `
  -Headers @{ 'x-api-key' = $env:MY_KEY } -ContentType 'application/xml' -InFile rechnung.xml
$resp | ConvertTo-Json | Set-Content 'check.json' -Encoding utf8
```
```bash
curl -sS -X POST http://localhost:5080/api/v1/validate \
  -H "x-api-key: $MY_KEY" -H "Content-Type: application/xml" \
  --data-binary @rechnung.xml > check.json
```

### Baustein G — Deterministisch vor LLM (Kosten & Genauigkeit)

Wo eine feste Regel genügt, kein Modell fragen. Beispiel PDF-Text: `agentkit read-pdf` ist
kostenlos und exakt; erst das *Verstehen* übernimmt ein Agent:

```bash
agentkit read-pdf rechnung.pdf | agentkit -p --format json --system-file extract.md "Extrahiere Felder"
```

### Baustein H — Idempotenz / Dubletten über ein Register

Führe eine kleine JSON-/CSV-„Datenbank“ mit, um bereits Verarbeitetes zu erkennen (verhindert
z. B. Doppelbuchungen). Schlüssel bilden, im Register nachschlagen, nach Erfolg eintragen —
alles mit Bordmitteln (`ConvertFrom-Json`/`ConvertTo-Json` bzw. `jq`).

### Baustein I — Audit/Unveränderbarkeit über Hashes

Für nachvollziehbare Abläufe: Original schreibgeschützt ablegen und einen SHA-256 je Artefakt
in ein `manifest.json` schreiben.

```powershell
(Get-FileHash .\out\job\00_original.pdf -Algorithm SHA256).Hash | Out-File .\out\job\hash.txt
Set-ItemProperty .\out\job\00_original.pdf -Name IsReadOnly -Value $true
```

> Alle diese Bausteine zusammen ergeben genau den **Accounts-Payable-Workflow**
> (`examples/accounts_payable/`): PDF/E-Rechnung einlesen → EN-16931 per API prüfen → Felder
> extrahieren → validieren → buchen → DATEV exportieren → GoBD-Manifest → Report. Schau ihn dir
> als vollständiges, laufendes Vorbild an.

---

## 15. Vollständiges Mini-Beispiel

Ein kleiner, kompletter Workflow „**Support-Tickets triagieren**“ — von Rohtext zu einem
priorisierten Report — als eigenständiges PowerShell-Skript. Er zeigt alle Kernmuster:
Fan-out, `--format json`, `--system-file`, Exit-Code-Prüfung, Zwischendateien.

```powershell
# Triage-Tickets.ps1
[CmdletBinding()] param([string]$InboxDir = ".\tickets", [string]$OutDir = ".\out")
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8   # Umlaute korrekt durch die Pipe

$classify = @'
Du klassifizierst Support-Tickets. Antworte NUR mit gültigem JSON:
{ "kategorie": "bug|frage|feature|abrechnung",
  "prioritaet": "hoch|mittel|niedrig",
  "kurzfassung": string }
'@

New-Item -ItemType Directory -Force $OutDir | Out-Null
$rows = @()
foreach ($f in Get-ChildItem $InboxDir -Filter *.txt) {
    $dir = Join-Path $OutDir $f.BaseName
    New-Item -ItemType Directory -Force $dir | Out-Null
    $text = Get-Content $f.FullName -Raw

    # Classify each ticket as JSON without tool calls.
    $json = $text | agentkit -p --tools none --format json --system $classify "Klassifiziere dieses Ticket."
    if ($LASTEXITCODE -ne 0) { Write-Warning "$($f.Name): Klassifikation fehlgeschlagen"; continue }
    $json | Set-Content (Join-Path $dir 'klass.json') -Encoding utf8
    $obj = $json | ConvertFrom-Json

    # Draft a reply from the ticket text.
    $text | agentkit -p --tools none --system "Formuliere eine freundliche erste Antwort (max. 5 Sätze)." `
        "Entwirf eine Antwort." | Set-Content (Join-Path $dir 'antwort.txt') -Encoding utf8

    $rows += [pscustomobject]@{ Ticket = $f.BaseName; Kategorie = $obj.kategorie; Prio = $obj.prioritaet; Kurz = $obj.kurzfassung }
}

# Übersicht (deterministisch, kein LLM nötig)
$rows | Sort-Object Prio | Format-Table -AutoSize | Out-String | Set-Content (Join-Path $OutDir 'uebersicht.txt') -Encoding utf8
$rows | ConvertTo-Json -Depth 4 | Set-Content (Join-Path $OutDir 'alle.json') -Encoding utf8
Write-Host "Fertig. Ergebnisse in $OutDir"
```

Bash-Variante desselben Kerns (eine Stufe):

```bash
#!/usr/bin/env bash
set -euo pipefail
CLASSIFY='Antworte NUR mit JSON {"kategorie":"bug|frage|feature|abrechnung","prioritaet":"hoch|mittel|niedrig","kurzfassung":string}.'
mkdir -p out
for f in tickets/*.txt; do
  name="$(basename "${f%.*}")"; mkdir -p "out/$name"
  agentkit -p --tools none --format json --system "$CLASSIFY" "Klassifiziere." < "$f" > "out/$name/klass.json"
  jq -r '"\(.prioritaet)\t\(.kategorie)\t\(.kurzfassung)"' "out/$name/klass.json"
done | sort > out/uebersicht.tsv
echo "Fertig -> out/"
```

Von hier aus baust du beliebig weiter: weitere Stufen anhängen, externe APIs einbinden
(Baustein F), Dubletten über ein Register vermeiden (Baustein H), Ergebnisse als CSV/DATEV
exportieren usw.

---

## 16. Profile

Statt vieler Einzel-Flags kannst du ein **Config-Bündel je Stufe** in einer JSON-Datei ablegen
und mit `--profile FILE` laden. **Explizite CLI-Flags überschreiben** die Profilwerte.

```jsonc
// extractor.json
{
  "system": "Du extrahierst Struktur. Antworte NUR mit gültigem JSON.",
  // "system_file": "prompts/extractor.md",   // Alternative
  "provider": "azure",           // auto | azure | openai | openai/responses | anthropic | demo
  "format":   "json",            // text | json
  "workspace": ".",
  "skills":   "./skills/extract",
  "agents":   "./roles/extract",
  "mcp_config": "./mcp/git.json",
  "mcp":      ["git"],
  "no_mcp":   false,
  "no_subagents": true,
  "max_steps": 80,
  "token_limit": 200000,          // Abbruch ab N gemessenen Tokens
  "hooks":    "./hooks/lint.json", // Hook-Datei wie --hooks
  "tools":    "none",             // Extract data from stdin without tools.
  "schema":   "./schemas/x.json", // wie --schema
  "check":    false,              // wie --check
  "cache":    "./.cache/agentkit",// wie --cache
  "timeout":  "5m",               // wie --timeout (Sekunden oder mit Einheit)
  "model":    "gpt-4o-mini",      // wie --model
  "dry_run":  false,
  "demo":     false
}
```

```bash
cat src.rs \
 | agentkit -p --profile agents/extractor.json "Extrahiere alle öffentlichen Funktionen" \
 | agentkit -p --profile agents/rater.json     "Bewerte jede nach Komplexität" \
 | agentkit -p --profile agents/writer.json    "Schreibe einen Markdown-Report"
```

So wird jede Pipe-Stufe zu einem klar definierten, wiederverwendbaren Agenten.

An unknown setting or a value of the wrong type (`"dry_run": "true"`, `dry_run: yes`) ends the
run with exit code 3, as an unknown option does. So does a profile, its `system_file` or a
`--system-file` that cannot be read, and a profile that is not valid JSON. The same holds for a
command file. If `--profile` is given several
times, the settings add up, and a later profile overrides an earlier one.

**Dasselbe als Befehlsdatei.** Endet die Datei auf `.md`, liest `--profile` sie wie einen
eigenen Befehl für `agentkit run NAME`: Der Frontmatter trägt die Einstellungen mit denselben
Schlüsseln, der Text darunter ist der System-Prompt. Eine Datei taugt damit für beides, als
Profil einer Pipe-Stufe und als Befehl unter `<config_dir>/commands/`.

```markdown
---
tools: none
format: json
no_subagents: true
max_steps: 80
---
Du extrahierst Struktur. Antworte NUR mit gültigem JSON.
```

Zwei Unterschiede zur JSON-Schreibweise: `mcp` und `allow_read` sind Komma-Listen, und
relative Pfade in `schema` und `system_file` gelten relativ zur Datei, nicht zum
Arbeitsverzeichnis. JSON-Profile bleiben gültig.

---

## 17. REPL-Befehle und TUI-Tasten

**REPL-Slash-Befehle** (in der interaktiven Session):

| Befehl | Wirkung |
|---|---|
| `/help` | Hilfe anzeigen |
| `/clear` | clear the screen, the conversation stays. In the TUI the same command starts a new conversation, see [below](#builtin-commands-of-the-tui) |
| `/reset` | Unterhaltung vergessen (neues Kurzzeitgedächtnis) |
| `/plan` | aktuellen Plan anzeigen |
| `/tools` | registrierte Werkzeuge auflisten |
| `/skills` | verfügbare Skills auflisten |
| `/agents` | verfügbare Sub-Agenten-Rollen auflisten |
| `/undo` | letzte Datei-Änderung zurücknehmen (`/undo alle` \| `liste`) |
| `/init` | Projekt-Instruktionen (`AGENTS.md`) anlegen |
| `/permissions` | Freigabe-Regeln zeigen; `reset` setzt sie zurück, `allow <programm>` trägt eine dauerhafte Freigabe in `config.json` ein |
| `/context` | Kontext-Belegung zeigen (auch `/ctx`) |
| `/context alles` | die Nachrichten selbst; `/context <n>` eine davon vollständig |
| `/model [name]` | das aktive Modell und die Auswahl aus `config.json` zeigen; mit Namen dorthin wechseln |
| `/compact` | Kontext jetzt verdichten; `/compact <hinweis>` lenkt die Zusammenfassung |
| `/sessions` | gespeicherte Sitzungen dieses Projekts auflisten |
| `/export` | Verlauf anzeigen; `/export <datei>` schreibt ihn (`--json` für Rohdaten) |
| `/rewind` | Züge auflisten; `/rewind <n>` geht vor Zug `n` zurück |
| `/fork` | wie `/rewind`, sichert den bisherigen Ast vorher als Session-Datei |
| `/mcp` | List MCP servers; `/mcp on\|off <name>` switches one; `/mcp tools <name>` lists its tools, `/mcp on\|off <name> <tool>` switches one of them; `/mcp retry [<name>]` connects servers that failed at start again |
| `/exit` | beenden (auch `/quit`, `Ctrl-D`) |
| `/NAME [args]` | own command from `~/.agentkit/commands/NAME.md` or an enabled plugin: sends its prompt text as a task |

**Own commands as slash commands.** Every command file with prompt text (see
[Unix-Werkzeug-Optionen](#unix-werkzeug-optionen) and [Profile](#16-profile)) is also a slash command in
the REPL and TUI. `/review src/lib.rs` sends the text below the frontmatter as a task;
`$ARGUMENTS` in it becomes `src/lib.rs`, and without the placeholder the arguments are appended
after a blank line.

```markdown
---
description: Review a file for bugs
---
Review $ARGUMENTS for bugs. List each finding with file and line.
```

- The text is a task here, not a system prompt as with `agentkit run NAME`: write it as an
  instruction to the agent. A readable `system_file` wins over the text below the frontmatter,
  as with `agentkit run`; only a regular file is read.
- Only the prompt counts. The settings of the frontmatter (`model`, `tools`, `mcp`, …) do not
  change a running session, so a command cannot widen tools or approvals halfway through. The
  session names the skipped settings when the command runs; they apply with `agentkit run NAME`.
- While a plan waits for approval, a custom command never approves or discards it: its prompt
  counts as a remark on the plan.
- With `--tools` the session loads nothing installed, so plugin commands are left out; own
  commands stay.
- A built-in slash command wins on a name clash (`/help`, `/undo`, …). The session warns once at
  start.
- `/help`, Tab completion (REPL) and the `/` popup (TUI) list the own commands.
- A command without prompt text (only settings, like the `coding` plugin's) stays
  `agentkit run NAME` only.

**`/export`** gibt den Gesprächsverlauf als Markdown aus — nach Zügen gegliedert, mit
Tool-Aufrufen, deren Argumenten und Ergebnissen. Ohne Dateinamen erscheint eine
**gekürzte** Ansicht im Terminal (Tool-Ergebnisse dürfen bis 16 000 Zeichen groß sein
und würden die Sitzung sonst zuschütten); mit Dateinamen wird der **vollständige**
Verlauf geschrieben. `--json` schreibt stattdessen die rohen Messages im selben Format
wie `--session` — damit lässt sich ein Export später wieder als Session laden.

```bash
/export                    # Kurzfassung ansehen
/export verlauf.md         # vollständiges Markdown
/export sitzung.json --json  # Rohdaten, wieder ladbar mit --session
```

**`/undo`** nimmt die letzte Datei-Änderung des Agenten zurück: eine neu angelegte Datei
wird gelöscht, eine überschriebene bekommt ihren alten Inhalt zurück. `/undo liste` zeigt,
was rücknehmbar ist, `/undo alle` rollt alles Gemerkte zurück. agentkit sichert dafür vor jedem
`write_file`/`edit_file` den vorherigen Zustand — ein abgelehnter Edit (Muster nicht
gefunden oder mehrdeutig) hinterlässt bewusst **keinen** Eintrag.

> Grenzen, die agentkit auch benennt: Dateien über 1 MB und binäre Dateien werden nicht
> gesichert (`/undo` sagt das dann, statt zu raten), und was ein `run_shell` angerichtet
> hat, weiß agentkit nicht — dafür gibt es Git.
>
> Der Stapel ist außerdem **gedeckelt**: die letzten 50 Änderungen bzw. 8 MB gesicherter
> Inhalt, was zuerst greift. Ältere fallen heraus. Ohne Deckel hielte ein langer Lauf
> jede Vorversion bis zum Prozessende im Speicher — `/undo` ist ein Sicherheitsnetz für
> den letzten Schritt, kein Versionsverwaltungsersatz.

**Keeping `/undo` across sessions (opt-in).** By default the undo stack lives in memory
and ends with the process. With `"persist_undo": true` in `~/.agentkit/config.json`, the
REPL and the TUI also keep it on disk, bound to the session: resuming the same session
(`--continue`, `--resume`, `--session FILE`) brings the stack back, so `/undo` can still
take back edits of an earlier run. A run without a session (a script, the TUI without
`--session`/`--continue`/`--resume`) keeps the stack in memory only and says so on start.
One-shot runs (`-p`) never write checkpoints.

- Storage: `<config_dir>/checkpoints/<project>/<session file name>/`, one file per change.
  The directory must lie outside the workspace and outside every `--add-dir` directory;
  if it does not (for example when the workspace is your home directory), the stack
  stays in memory and agentkit says why. On Linux and macOS the directories are created
  owner-only (`0700`) and the files `0600`; on Windows they inherit the access rules of
  your user profile.
- Bound to the workspace: each session directory records the workspace it belongs to.
  A directory recorded for another workspace is not loaded; the stack stays in memory.
- One process at a time: the first process holds a lock on the directory until it ends.
  A second process on the same session keeps its stack in memory and says so.
- Changed files are not overwritten: each stored change remembers what the file looked
  like right after the edit. A `post_tool` hook such as a formatter counts as part of the
  edits it reworks, also in files of earlier changes. A change you save while such a hook
  runs cannot be told apart from the hook's, so `/undo` can overwrite it. If a tool that changes
  files on its own (a shell command, an MCP tool) runs at the same time, or two hooks rework the
  same file at the same time, the rework may not be recorded and `/undo` refuses the change. If the file has changed since (by hand, in another
  session), `/undo` refuses that change and keeps it, instead of overwriting your work;
  `/undo all` stops there. A change whose restore fails also stays.
- The same limits as in memory: at most 50 entries, at most 1 MiB per file (larger files
  are recorded as "not saved"), 8 MiB in total; the oldest entries and their files are
  deleted first, also when loading. `/undo` deletes the file of each change it took back.
  The stored stack of a deleted session file is removed at a later start with the option
  on, unless another process holds it or it was used within the last 24 hours.
- A damaged or half-written checkpoint file is skipped with a warning; it never stops
  the session. Warnings that come up while the TUI is open are printed when it closes.
- File undo stays separate from conversation rewind (`/rewind`): only the file
  checkpoints are stored, not the conversation.

> **Privacy.** The checkpoints are full copies of the files the agent overwrote or
> edited, including secrets such as `.env`. Turn the option on only on a machine and
> account you trust. `agentkit checkpoints purge` deletes the stored checkpoints bound to
> the workspace in the current directory (`-w DIR` for another one), wherever their
> session file lives; `agentkit checkpoints purge --all` deletes those of every
> workspace. Turning the option off does not delete anything already stored; purge does.

Eine Datei **`AGENTS.md`** wird bei jedem Start automatisch an den System-Prompt
angehängt — Projektkonventionen wirken damit in jeder Sitzung, ohne Flag. Gesucht wird
an zwei Orten, in dieser Reihenfolge:

1. **`~/.agentkit/AGENTS.md`** — deine persönlichen Instruktionen, die überall gelten
   (`$AGENTKIT_HOME` verschiebt das Verzeichnis).
2. **`<workspace>/AGENTS.md`** — die des Projekts. Sie steht zuletzt im Prompt und
   gewinnt damit bei Widerspruch.

`/init` legt ein ausfüllbares Gerüst an (eine vorhandene Datei bleibt unangetastet), und
beim Start meldet agentkit jede geladene Datei mit Pfad und Größe.

`AGENTS.md` ist der [offene Standard](https://agents.md) — dieselbe Datei lesen auch
andere Coding-Agenten. **`--no-project-instructions`** schaltet das Laden ganz ab
(Prompt-Anteil *und* Leitplanken); die Benchmark-Pipeline setzt das Flag fest, damit ein
im Task-Container mitgeliefertes `AGENTS.md` die Läufe nicht unvergleichbar macht.

> Bis v0.20 hieß die Datei `AGENTKIT.md`, mit der Begründung, ein tool-eigener Name
> könne nicht versehentlich aus einem fremden Repo stammen. Das Argument gilt weiter —
> nur schützt jetzt das ausdrückliche Flag die Vergleichbarkeit, statt eines exotischen
> Dateinamens, den jedes Projekt zusätzlich zu seiner ohnehin vorhandenen `AGENTS.md`
> pflegen müsste. **`AGENTKIT.md` wird nicht mehr gelesen** — vorhandene Dateien
> umbenennen.

#### `AGENTS.md` in subdirectories

A subdirectory can carry its own `AGENTS.md` (for example `frontend/AGENTS.md` in a
monorepo). It is not read at start. The first time the agent reads or lists a path below
that directory, agentkit appends the file to that tool result, once. Several levels come
outermost first. The note names the file; its rules apply below that directory and take
precedence over the `AGENTS.md` of every enclosing directory, the workspace one included,
where they conflict.

- A first write or edit below that directory is not executed: it fails with the
  instructions as its message, and the agent repeats it if the instructions allow it. This
  covers every write of the same model response. If the context management drops the
  instructions again during the same request, later writes run and repeat them.
- After `/reset` (in the TUI also `/clear`), a rewind or a compaction the file is shown again with the next read. The
  same happens when the context management drops the tool result that carried it.
- Only `AGENTS.md` is read, never `CLAUDE.md`.
- `grep` and `glob_files` do not trigger it.
- Directories such as `node_modules`, `target` or `.git` are skipped, and so are
  directories outside the workspace (`--add-dir`, `--allow-read`).
- The front matter of a nested file is ignored: guardrails (`deny`/`allow`) come only from
  the global and the workspace file.
- A symlink that leads out of the workspace, a file that is not a regular file and a file
  over 8 MiB are never shown.
- At most 4,000 characters of one file are shown; the note tells the agent where to read
  the rest.
- It is off with `--no-project-instructions` and with an own `--system`, like the prose of
  the workspace file.
- To turn it off on its own, set `AGENTKIT_NESTED_INSTRUCTIONS=0`, permanently in the
  `env` block of `~/.agentkit/config.json`:

```json
"env": { "AGENTKIT_NESTED_INSTRUCTIONS": "0" }
```

### Leitplanken (`deny`/`allow`)

Ein **optionales** YAML-Frontmatter ganz oben in der `AGENTS.md` setzt harte Regeln für
`run_shell`:

```markdown
---
deny: git push, npm publish
allow: cargo, ls, git status
---

# Projekt X

## Bauen und Testen
`cargo test --no-default-features`
```

- **`deny`** lehnt den Befehl ab, ohne ihn auszuführen — **auch mit `-y`**. Das ist der
  Unterschied zur Freigabe-Allowlist unten: die Sperre greift *vor* dem Freigabe-Dialog,
  `-y` kann sie deshalb nicht aufheben.
- **`allow`** lässt den Befehl ohne Rückfrage laufen. `deny` schlägt `allow` — sonst
  höbe ein weites `allow: git` ein gezieltes `deny: git push` auf.
- Getrennt wird am **Komma**, denn ein Muster darf mehrere Wörter haben (`git push`).
  Gesucht wird an Wortgrenzen und in jedem Teilbefehl, `cargo test && git push` fällt
  also auch unter `deny: git push`.
- Beide Listen aus globaler und Projekt-Datei werden **vereinigt**: ein Projekt kann
  eine Sperre, die du dir global gesetzt hast, nicht aufweichen.
- Die aktiven Regeln stehen im System-Prompt — der Agent versucht gesperrte Befehle
  dann gar nicht erst und verschwendet keine Züge.

> Das Frontmatter ist eine bewusste **Erweiterung** des Standards, der nur reines
> Markdown kennt: andere Werkzeuge zeigen den Block als Text am Dateianfang. Der Preis
> dafür, dass Anweisung und Policy in *einer* Datei stehen. Eine `AGENTS.md` ohne
> Frontmatter funktioniert unverändert.
>
> Und was die Sperre **nicht** ist: eine Sicherheitsgrenze. Der Abgleich ist eine
> Textprüfung; sie löst weder Quoting noch `$(…)`, `eval` oder Aliase auf. Sie bremst
> ein irrendes Modell — sie hält niemanden auf, der die Befehle absichtlich tarnt.

Bei der Shell-Freigabe gibt es neben `[j]a` und `[N]ein` zwei Wege, sie sich zu merken:
**`[i]mmer`** lässt dieses Programm (`cargo`, `git`, …) für den Rest der Sitzung ohne
Rückfrage laufen; **`[d]auerhaft`** trägt es zusätzlich in die `allow`-Liste von
`~/.agentkit/config.json` ein, sodass es auch in **künftigen Läufen** (inkl. One-Shot
`agentkit "…"`) ohne Rückfrage läuft. `/permissions` zeigt, was gerade erlaubt ist
(Einträge aus der Config sind mit `(config.json)` markiert), `/permissions reset` nimmt
die Sitzungsregeln zurück, `/permissions allow <programm>` trägt dieselbe dauerhafte
Freigabe wie `[d]auerhaft` ein.

> Geregelt wird nach dem **ersten Wort** des Befehls — feiner wäre trügerisch, denn
> `cargo test` und `cargo publish` unterscheiden sich nicht an der Länge des Präfixes,
> sondern in dem, was sie tun. Ein Blanko-„alles erlauben" gibt es dabei bewusst nicht:
> das bleibt `-y` und wird nicht gespeichert.
>
> Die dauerhafte Allowlist ist eine gewöhnliche Config-Quelle mit der niedrigsten
> Priorität (wie alle anderen Werte in `config.json`): sie wird intern auf die
> Umgebungsvariable `AGENTKIT_ALLOW` (kommagetrennt, z. B. `AGENTKIT_ALLOW=docker,git`)
> abgebildet und ist deshalb genauso aus einer `.env` oder einer echten
> Umgebungsvariable setzbar. Sie gilt in CLI, REPL **und TUI** gleichermaßen. Eine
> nicht-leere Allowlist wird beim Start als `» Ohne Rückfrage (config.json): …` gemeldet
> (im TUI als `Freigabe: nachfragen (+2 aus config.json)` in der Kopfzeile) — eine
> stehende Freigabe muss sichtbar bleiben.

**`--notify`** meldet sich, wenn ein **langer** Auftrag (ab 20 s) fertig ist oder eine
Shell-Freigabe wartet — man kann also nebenher etwas anderes tun. Gesendet werden die
Terminal-Glocke und eine OSC-9-Sequenz, die moderne Terminals (Windows Terminal, iTerm2,
WezTerm, Kitty) in eine Desktop-Benachrichtigung übersetzen; ältere verschlucken sie
stillschweigend. Ohne zusätzliche Abhängigkeit, und nur wenn stderr ein Terminal ist —
in einer Logdatei wären Steuerzeichen bloß Müll.

**Control characters** other than newline and tab are shown as spaces on the terminal
(CLI, REPL, TUI and the progress of `agentkit work run`; in the TUI a tab is a space too),
so an escape sequence in a file, an answer or an agent name cannot clear the screen or
change the window title. Only the display is filtered: the model gets the original text,
and so do a pipe, the `-o` file, `/export FILE` and `--format stream-json`. The trace keeps
the characters too, but shortens texts over 8,000 characters. The text output of
`agentkit skills`, `agentkit plugins` and the listings of `agentkit work` (`status`, `list`,
`items`, `events`, `watch`, the plan review of `run`) is filtered in a pipe as well, and a
title or description always stays on one line; `--format json` and `pack` are not changed.

Antworten werden im interaktiven REPL **als Markdown ausgezeichnet**: Überschriften fett
(ohne die Rauten), Aufzählungen mit `•`, `**fett**` und `` `code` `` hervorgehoben,
Code-Blöcke mit einem Balken am Rand. Das geschieht **zeilenweise** — das Streaming
bleibt also erhalten, nur die Granularität ist die Zeile statt das Token. Tabellen
bleiben roh (ausrichten ließe sich nur der ganze Block).

> Nur im interaktiven REPL. Bei gepipter Ausgabe und im One-shot-Modus (`-p`) bleibt der
> Text **unverfälscht** — der Unix-Filter-Kontrakt sagt zu, dass stdout die rohe Antwort
> trägt, und ANSI-Codes in einer Pipe wären nur Ballast.

**`/context`** zeigt im REPL dieselbe Belegung wie im TUI: Summe, Budget, Anteil, ein
Balken und pro Abschnitt (System-Prompt, Tool-Schemas, Nachrichten …) Tokens und Anzahl
der Einträge. Ohne `--ctx` ist das die Zeichen/4-Schätzung, mit `--ctx` die echte
Segment-Statistik von ctxman — die Kopfzeile sagt, welche von beiden.

**`/context alles`** zeigt die Nachrichten selbst — eine Zeile je Nachricht mit Nummer,
Rolle, Tokens und dem Anfang des Inhalts; **`/context <n>`** eine davon vollständig als
rohes JSON. Das ist der Unterschied zwischen „der Kontext ist zu 80 % voll" und „diese
eine Tool-Ausgabe belegt die Hälfte davon".

Den Kontext eines **Sub-Agenten** zeigt das TUI mit `/context <agent>` (die Namen listet
`/context` auf) und der Betrachter `agentkit viz` im Kontext-Reiter — im REPL nicht, weil
er die Sub-Agenten nicht in der Hand hält. Möglich wird beides dadurch, dass jeder Agent
am Ende seines Laufs seinen Kontext auf den Bus legt; mit `--trace DIR` landet er auch im
Mitschnitt.

Nach jedem Zug erscheint außerdem eine kurze Bilanz: `↳ Kontext 12.480 Tokens (+540) ·
3,2 s`. Bewusst **nur gemessene Werte** — keine Kostenschätzung: die bräuchte eine
Preistabelle, die schon beim nächsten Preisschritt falsch wäre.

**`--model NAME`** wählt das Modell, ohne an den Umgebungsvariablen zu drehen —
praktisch für „schnelles Modell für die kleine Frage, großes für die Aufgabe":

```bash
agentkit --model gpt-4o-mini "kurze Frage"
agentkit --model gpt-4o --continue          # dieselbe Sitzung, größeres Modell
```

Modelle, zwischen denen du öfter wechselst, bekommen in `~/.agentkit/config.json`
einen Namen:

```json
"models": {
  "schnell": { "provider": "openai",    "model": "gpt-4o-mini" },
  "gross":   { "provider": "anthropic", "model": "claude-opus-5" },
  "firma":   { "provider": "azure",     "model": "mein-deployment" },
  "sol":     { "provider": "openai/responses", "model": "gpt-6.2-sol" }
}
```

`provider` ist `azure`, `openai`, `openai/responses` oder `anthropic`, `model` der
Modellname (bei Azure das Deployment). `openai/responses` nutzt den OpenAI-Abschnitt und
spricht immer die Responses API: `--model sol` und `/model sol` brauchen kein
`--wire-api`, `/model` wechselt das Leitungsformat mit dem Eintrag. Ein `openai`-Eintrag
bleibt beim Leitungsformat aus `--wire-api`/`OPENAI_WIRE_API` (ohne Angabe automatisch);
ein ausdrückliches `chat` zusammen mit einem `openai/responses`-Eintrag bricht mit Exit 3 ab
(beim Start) bzw. lässt `/model` mit Meldung beim bisherigen Modell. Die Zugangsdaten kommen weiter aus dem Abschnitt des Anbieters.
`agentkit --model gross` startet dann mit Anbieter und Modell dieses Eintrags; ein
Name, der nicht unter `models` steht, bleibt wie bisher der rohe Modellname für den
gewählten Anbieter.

In der laufenden Sitzung (REPL und TUI) zeigt `/model` das aktive Modell und die
Auswahl, `/model gross` wechselt dorthin. Der Verlauf bleibt erhalten, und auch
Sub-Agenten (`task`) und Schwarm arbeiten ab ihrem nächsten Modell-Aufruf mit dem
neuen Modell. Fehlt dem Anbieter des Eintrags etwas (etwa der Key), bleibt das
bisherige Modell aktiv und die Meldung nennt den Grund. Im Demo-Modus lässt sich
nicht umschalten.

Intern wird der Name auf dieselbe Variable abgebildet, aus der agentkit ohnehin liest
(`OPENAI_MODEL`, `AZURE_OPENAI_DEPLOYMENT` bzw. `ANTHROPIC_MODEL`) — kein zweites
Modell-Konzept.

**`/compact`** verdichtet den Kontext sofort, statt zu warten, bis das Token-Budget
(bzw. mit `--ctx` die Watermark) erreicht ist — praktisch vor einem großen Schritt, für
den wieder Platz gebraucht wird. Die Ausgabe nennt den Token-Stand davor und danach.
Ein Hinweis lenkt die Zusammenfassung:

```bash
/compact                              # einfach verdichten
/compact behalte die API-Signaturen   # Hinweis an die Zusammenfassung
```

> Der Hinweis wirkt nur ohne `--ctx`: ctxmans Compaction hat keinen Eingang dafür.
> Mit `--ctx` läuft stattdessen dessen voller GC (Fakten-Promotion, verlustbehaftete
> Verdichtung, dann verlustfreie Auslagerung).

**Sitzungen werden automatisch gespeichert.** Jede REPL-Sitzung legt ihren Verlauf
unter `<konfigverzeichnis>/sessions/<projekt>/<zeitstempel>.json` ab — ohne Flag, pro
Projekt getrennt (der Ordnername trägt den Projektnamen plus einen Hash des vollen Pfades,
damit zwei gleichnamige Ordner sich nicht in die Quere kommen). Der Inhalt ist dasselbe
Format wie `--session` und `/export --json`, die Dateien sind also untereinander
austauschbar. **One-shot-Läufe (`-p`, Pipe-Modus) legen nichts an** — Skripte und die
Benchmark-Pipeline sollen keine Dateien hinterlassen.

```bash
agentkit -c                    # jüngste Sitzung dieses Projekts fortsetzen
agentkit --continue            #   (dasselbe, lang)
agentkit -c "and now the tests" # one more task for it, without a prompt
agentkit --resume              # Liste zeigen und auswählen
agentkit --session sitzung.json # bestimmte Datei fortsetzen
/sessions                      # im REPL: Liste mit Alter, Zug-Zahl und erster Frage
```

Ein explizites `--session <datei>` hat Vorrang und schaltet die Automatik ab. Aufgeräumt
wird **nicht** automatisch: die Dateien sind der Verlauf und sollen nicht hinter dem
Rücken verschwinden — `agentkit config path` zeigt das Verzeichnis zum Ausmisten.

**`/rewind` und `/fork`** gehen im Gespräch zurück. Beide ohne Argument listen die Züge
mit Nummer und erster Zeile auf. `/rewind <n>` verwirft **Zug `n` und alles danach** — du
stehst wieder davor und kannst ihn anders stellen. `/fork <n> [datei]` macht dasselbe,
sichert den bisherigen Verlauf aber vorher als Session-Datei; der alte Ast bleibt so
erhalten und lässt sich später mit `--session <datei>` weiterführen. Läuft ein
`--session`, wird die gekürzte Fassung sofort hineingeschrieben.

```bash
/rewind                    # Züge auflisten
/fork 3 seitenast.json     # alten Ast sichern, ab Zug 3 neu ansetzen
agentkit --session seitenast.json   # später den alten Ast fortführen
```

> Mit **`--ctx`** verwaltet ctxman den Kontext, und `memory` ist nur ein Spiegel. Ein
> Schnitt im Spiegel nähme dem Modell nichts weg, würde aber eine mitlaufende
> `--session`-Datei dauerhaft vom echten Kontext abtrennen — deshalb **lehnt agentkit
> `/rewind` und `/fork` mit `--ctx` ab**, statt sie halb auszuführen (ctxman hat keine
> Kürzungs-API). Der Weg, der funktioniert:
>
> ```bash
> /export ast.json --json     # Verlauf sichern (in der laufenden Sitzung)
> # ast.json nach Wunsch um die unerwünschten Züge kürzen
> agentkit --session ast.json --ctx ./ctx-neu    # frisches ctx-Verzeichnis
> ```
>
> Beim Start mit `--session` **und** frischem `--ctx` wird der geladene Verlauf in den
> verwalteten Kontext eingespielt (`Agent::adopt_history`) — das Modell setzt also
> wirklich dort an und beginnt nicht bei null.

`Ctrl-C` bricht die laufende Aufgabe ab (zweimal = Programm beenden). Der Abbruch
greift sofort: ein gerade laufender Shell-Befehl wird beendet, ausstehende
Tool-Aufrufe werden nicht mehr gestartet.

**Tab vervollständigt** im interaktiven REPL: am Zeilenanfang die Slash-Befehle
(`/se` + Tab → `/sessions`), und nach einem `@` die Dateien des Workspace
(`@src/m` + Tab → `@src/main.rs`). Verzeichnisse enden auf `/`, sodass man
weitertabben kann; versteckte Einträge erscheinen nur, wenn man selbst mit `.` beginnt.

> Ein `@pfad` bleibt ein **Pfad** — agentkit fügt den Dateiinhalt nicht in den Prompt
> ein. Der Agent liest die Datei selbst mit `read_file`, und das ist der bessere Weg:
> ein Tool-Ergebnis kann ctxman bei Bedarf auslagern, eine User-Nachricht nicht (die
> bliebe unverkleinerbar im Kontext stehen). Tab spart also das Tippen, nicht das Lesen.

Im interaktiven Terminal ist der REPL ein **Zeileneditor**: `↑/↓` blättern durch die
(persistente) History in `~/.agentkit/history` — bzw. `history` im Verzeichnis aus
`$AGENTKIT_HOME`, siehe `agentkit config path` —, `Ctrl-R` sucht rückwärts darin,
`Ctrl-A/E/W/U` editieren wie in readline. **Mehrzeilige Eingaben**: eine Zeile, die
mit `\` endet, oder ein offener ```-Codeblock wird mit Enter fortgesetzt statt
abgeschickt. Bei gepiptem stdin (`--repl` im Script) liest der REPL wie bisher
zeilenweise bis EOF — ohne Editor, damit Pipes sich nicht anders verhalten.

Während der Agent arbeitet, zeigt das **TUI** in der Titelzeile einen Spinner mit
**Schrittnummer und verstrichener Zeit** (`⠹ Schritt 7 · 01:23`) — man sieht also, dass
es vorangeht, und wie lange schon. Im Leerlauf zeichnet das TUI gar nicht neu. Im
**REPL** läuft ein dezenter Spinner auf stderr, bis das erste Ereignis eintrifft; danach
zeigt der Tool-Trace selbst den Fortschritt. Bei gepiptem stderr bleibt er aus.

In the **TUI**, keep typing while the agent works. Choose when to send the text.

- **F4** sends a correction to the current run. For example, type “Limit the
  change to the parser” and press F4. The agent finishes any tools already
  requested, then reads your message before its next model call. Messages
  appear in the transcript on delivery, in the order sent. Only the main
  agent receives them. A message can wake it while background agents work.
  The step limit still applies. If the run cannot accept a message, the text
  stays in the input field. Switching into or out of Plan changes the tools
  for the next turn. F4 is unavailable while the selected mode and the
  running agent disagree on planning. Switching from Auto to Plan also
  turns off automatic shell approval immediately.
- **Enter** queues a separate task, a direct shell command or most slash
  commands. The TUI rejects `/undo`, `/rewind` and `/fork` during a run.
  Use them between turns. Queued tasks start in order and leave drafts
  intact. The input field shows the queue length.

**Esc** cancels the run and discards pending messages and queued tasks.
A worker crash also clears the queue. The REPL reads input at the next prompt.

<a id="builtin-commands-of-the-tui"></a>
**Built-in commands of the TUI.** They are answered in the window; only `/plan TASK` and
`/compact` can call the model. `/` opens a list with a short description of each:

`/help`, `/clear` (also `/new`), `/reset`, `/image`, `/context` (also `/ctx`, `/context alles`,
`/context <n>`, and `/context <agent>` for the context of a sub-agent), `/compact [hint]`, `/diff`,
`/mcp`, `/mode`, `/plan`, `/tools`, `/status`, `/model`, `/theme`, `/tips`, `/keybindings`,
`/export [file] [--json]`, `/add-dir`, `/workspace`, `/undo`, `/rewind`, `/fork`, `/sessions`,
`/permissions`, `/init` and `/exit`.

**`/clear` differs from the REPL.** There it only clears the screen. In the TUI it starts a new
conversation: the history is gone, in the saved session file too. `/reset` does the same but
leaves the text in the window. To keep the old conversation, save it first with
`/export FILE --json`.

While the list is open, Enter runs the selected command: `/clea` and Enter is `/clear`. A name
that matches nothing goes to the agent as a normal question, so a typo such as `/toosl` is
answered instead of rejected.

Own commands (`/NAME args`, see [above](#17-repl-befehle-und-tui-tasten)) work in the TUI as
in the REPL: the `/` popup and `/help` list them, and a built-in TUI command of the same name
wins.

Auch **`--session FILE` wirkt im TUI**: der Verlauf wird beim Start geladen und nach
jedem Zug gespeichert — eine TUI-Sitzung überlebt damit das Schließen des Fensters.
`--continue` und `--resume` funktionieren ebenfalls; die Auswahlliste erscheint noch im
normalen Terminal, bevor das TUI startet.

```bash
agentkit --tui --session sitzung.json
agentkit --tui --continue              # jüngste Sitzung dieses Projekts
```

Ein Unterschied zum REPL bleibt: **ohne Flag legt das TUI keine Sitzung an.** Der REPL
sichert jede interaktive Sitzung automatisch; im TUI muss man `--session`, `--continue`
oder `--resume` nennen — sonst schriebe schon ein kurzer Blick ins TUI Dateien.

**TUI-Tasten:** `Enter` senden (während eines Laufs: vormerken) · `Alt-Enter` neue Zeile · `←/→` Cursor bewegen ·
`Home/End` Zeilenanfang/-ende (bei leerer Eingabe: Verlauf Anfang/Ende) · `Entf` löschen ·
`Ctrl-A/E` Zeilenanfang/-ende · `Ctrl-W` Wort löschen · `Ctrl-U` bis Zeilenanfang löschen ·
`Esc` abbrechen/beenden · `Ctrl-Tab` Freigabemodus umschalten (Nachfragen ↔ Auto) ·
`F2` MCP-Panel · `↑↓/PgUp/PgDn` scrollen · `Ctrl-C` beenden. Lange Eingaben brechen
automatisch an der Feldbreite um; eingefügter Text (Paste) landet komplett im
Eingabefeld — auch mehrzeilig, ohne dass Zeilenumbrüche als Enter wirken (sofern
das Terminal Bracketed Paste unterstützt; die alte Windows-Konsole kann es nicht).

---

## 18. Shell-Completions

Tab-Vervollständigung für Flags und Werte:

```bash
# bash — sofort:
source <(agentkit completions bash)
# bash — dauerhaft:
agentkit completions bash > ~/.local/share/bash-completion/completions/agentkit
# zsh:
agentkit completions zsh > "${fpath[1]}/_agentkit"
# fish:
agentkit completions fish > ~/.config/fish/completions/agentkit.fish
```
```powershell
# PowerShell — aktuelle Sitzung / dauerhaft:
agentkit completions powershell | Out-String | Invoke-Expression
agentkit completions powershell >> $PROFILE
```

---

## 19. Fehlerbehebung (FAQ)

**„HTTP 401“ / Exit 2.** Der API-Key ist falsch/abgelaufen oder der falsche Provider ist aktiv.
Prüfe `--provider` und die Umgebungsvariablen. Zum Sehen der genauen Fehlermeldung den Aufruf
**ohne `-p`** wiederholen (dann erscheint die Spur auf stderr).

**Keine Ausgabe bei `-p`.** `-p` unterdrückt die Spur; kommt zusätzlich Exit ≠ 0, ist etwas
schiefgelaufen — ohne `-p` erneut aufrufen, um zu sehen, was.

**Exit 4 (kein gültiges JSON).** Das Modell lieferte trotz `--json-retries` kein sauberes JSON.
Schärfe den System-Prompt („Antworte NUR mit gültigem JSON, keine Code-Fences“) oder erhöhe
`--json-retries`.

**Exit 3 (Kontext zu groß).** Die Eingabe überschreitet `--max-context`. Kürze die Eingabe,
teile sie auf, oder erhöhe `--max-context` (falls dein Modell mehr kann).

**Umlaute kaputt in der Pipe (PowerShell).** Setze am Skriptanfang
`[Console]::OutputEncoding = [Text.Encoding]::UTF8` und schreibe Dateien mit
`Set-Content -Encoding utf8`.

**„PDF nicht lesbar / kein Text“.** Reine Scan-Bilder ohne Textebene liefern keinen Text
(kein OCR). Nutze eine PDF mit Textebene. `read-pdf` verlangt das Feature `pdf`.

**`agentkit read-pdf`/`completions` sagt „kein PDF-Support“.** Mit `--features pdf` neu bauen.

**How do I prevent tool calls?** Use `--tools none` and omit `--ctx DIR`
(including any `ctx` path in the profile) to keep `expand_context_ref` disabled.
To allow specific tools, pass a list such as `--tools read_file,grep`.
Use `--no-subagents` to disable delegation alone.

**Windows PowerShell vs. pwsh.** Nutze möglichst **PowerShell 7+ (`pwsh`)** — dort ist die
Standard-Dateikodierung UTF-8, und `-Form` (Multipart-Upload) ist verfügbar.

---

## 20. Anhang: Referenztabellen

### Exit-Codes

| Code | Bedeutung |
|---|---|
| 0 | Erfolg |
| 1 | Laufzeitfehler; with `--patch` also: patch incomplete (binary, non-UTF-8 or link change omitted) |
| 2 | API/Netz (Modell unerreichbar, Rate-Limit, Auth) |
| 3 | Context too large, prompt invalid, or no provider set up for a headless run |
| 4 | `--format json`/`--schema` nicht erzeugbar |
| 124 | `--timeout` abgelaufen |
| 130 | mit Ctrl-C abgebrochen |

### Wichtige Umgebungsvariablen

| Variable | Zweck |
|---|---|
| `OPENAI_API_KEY`, `OPENAI_MODEL` | OpenAI-Zugang |
| `OPENAI_BASE_URL` | lokaler/kompatibler OpenAI-Server (Ollama, LM Studio, vLLM, …); Key optional |
| `AZURE_OPENAI_API_KEY`, `AZURE_OPENAI_ENDPOINT`, `AZURE_OPENAI_DEPLOYMENT`, `AZURE_OPENAI_API_VERSION` | Azure-Zugang |
| `NO_COLOR` | Farbausgabe global abschalten |
| `AGENTKIT_ACP_TOKEN` | Token für `agentkit acp --listen` / `--connect` (sonst `~/.agentkit/acp-token`) |
| `AGENTKIT_WEB_FETCH` | `1` switches on the `web_fetch` tool for this run (`"web_fetch": true` in `config.json` for every run); a project `.env` cannot set it |

### Unterbefehle

| Befehl | Zweck |
|---|---|
| `agentkit read-pdf <datei>` | PDF-Text auf stdout (kein LLM; Feature `pdf`) |
| `agentkit completions <shell>` | Completion-Skript (bash\|zsh\|fish\|powershell) |
| `agentkit run NAME` | eigener Befehl aus `~/.agentkit/commands/NAME.md` (ohne NAME: Liste) |
| `agentkit --help` / `--help all` / `--version` | Kurzhilfe / alle Optionen / Version |

### Wo weiterlesen

- **Pipe-Details & Beispiele:** `agent_framework_rs/README.md`
- **Großer Praxis-Workflow:** `agent_framework_rs/examples/accounts_payable/`
- **Installation & Deployment:** `INSTALL.md`
- Live-Hilfe: `agentkit --help`

---

*Viel Erfolg beim Automatisieren. Wenn du im Terminal denken kannst, kannst du es mit agentkit
bauen: kleine, klare Schritte — deterministisch wo möglich, mit einem Agenten wo Urteilskraft
nötig ist — über Pipes und Dateien zu einem Ganzen verkettet.*
