# agent_benchmarks — agentkit gegen öffentliche Benchmarks

Harness, um den Rust-Agent `agentkit` (../agent_framework_rs) gegen drei
öffentliche Agent-Benchmarks zu testen:

| Benchmark | Tasks | Integration | Metrik |
|---|---|---|---|
| **SWE-bench Lite** | 300 GitHub-Issues (Python) | eigener Driver → Patch-JSONL → sb-cli | % resolved |
| **Terminal-Bench 2.0** | 89 Terminal-Aufgaben | [Harbor](https://github.com/laude-institute/harbor)-Adapter | % Tasks gelöst |
| **Aider Polyglot** | 225 Exercism-Aufgaben, 6 Sprachen | derselbe Harbor-Adapter, Dataset `aider-polyglot@1.0` | Pass-Rate |

Der Agent läuft dabei immer **headless in den Task-Containern des jeweiligen
Benchmarks** (`agentkit … -y`), als statisch gelinktes
musl-Binary — lauffähig in jedem glibc/musl/alpine-Image.

Aktuelle Ergebnisse: siehe [`BENCHMARK_REPORT.md`](BENCHMARK_REPORT.md).

## Voraussetzungen

- Docker, Rust-Toolchain (`rustup`), [uv](https://docs.astral.sh/uv/), x86_64-Host
  (ARM geht per `--platform linux/amd64`-Emulation, nur langsamer)
- API access through OpenAI, Azure OpenAI, native Anthropic or a LiteLLM proxy

## Schnellstart

```bash
cd agent_benchmarks
cp .env.example .env          # Provider/Keys eintragen
make setup                    # uv sync (Python ≥3.12, holt uv bei Bedarf selbst)
make build-agent              # statisches Binary -> build/agentkit-x86_64-musl

# Optional: beliebige Modelle über LiteLLM (Alias "bench-model" in litellm/config.yaml)
# Vorher in .env ein eigenes Passwort als LITELLM_MASTER_KEY und denselben Wert
# als OPENAI_API_KEY setzen.
make litellm-up

# Verifikation, billig -> teuer:
make swebench-demo            # Plumbing ohne API-Kosten (--provider demo, 1 Task)
make swebench-gold            # Gold-Patches einreichen -> muss 5/5 resolved ergeben
make tb-hello                 # 1 Harbor-Task Ende-zu-Ende (hello-world@1.0)

# Smoke-Läufe (Defaults: 25 SWE-Tasks, TB-Subset, Polyglot python+rust):
make smoke                    # oder einzeln: swebench-smoke / tb-smoke / polyglot-smoke
make report                   # results/summary.md

# Vollläufe:
make swebench-full tb-full polyglot-full
```

## Provider-Konfiguration

agentkit liest exakt diese Env-Vars (`agent_framework_rs/src/llm.rs`):

| Variante | Env |
|---|---|
| LiteLLM-Proxy | `OPENAI_BASE_URL=http://localhost:4000/v1`, `OPENAI_API_KEY=$LITELLM_MASTER_KEY`, `OPENAI_MODEL=bench-model` |
| direkt OpenAI | `OPENAI_API_KEY`, `OPENAI_MODEL` (Base-URL leer) |
| Azure | `AZURE_OPENAI_ENDPOINT/-API_KEY/-DEPLOYMENT` + `AGENTKIT_PROVIDER=azure` |
| Native Anthropic | `AGENTKIT_PROVIDER=anthropic`, `ANTHROPIC_API_KEY`, optionally `ANTHROPIC_MODEL`, `ANTHROPIC_EFFORT`, `ANTHROPIC_BASE_URL` |
| offline | `AGENTKIT_PROVIDER=demo` (Plumbing-Tests, keine Kosten) |

Läuft der Proxy auf dem Host, schreibt `config.py::container_base_url()` die
URL automatisch auf eine container-sichtbare Adresse um (Docker Desktop:
`host.docker.internal`, Linux: Bridge-Gateway). Bei Custom-Netzwerken
`BENCH_CONTAINER_BASE_URL` und `LITELLM_BIND` auf die Host-LAN-IP setzen; der
Proxy ist dann im ganzen Netz erreichbar.

Ohne `LITELLM_BIND` öffnet `make litellm-up` Port 4000 nur auf `127.0.0.1`;
andere Rechner im Netz kommen nicht an den Proxy (Docker Engine ab 28). Unter
Docker Desktop reicht das auch für die Task-Container. Unter nativem Linux
erreichen sie `127.0.0.1` nicht; dort die Adresse des Bridge-Gateways (meist
`172.17.0.1`) in `.env` eintragen:
`LITELLM_BIND=172.17.0.1` und `OPENAI_BASE_URL=http://172.17.0.1:4000/v1`.

### Native Anthropic comparison

Supply the key through the host environment. Pin `ANTHROPIC_MODEL` and use a
fresh run ID for each comparison so SWE-bench does not resume a different arm.
The following example makes paid calls for **one** SWE-bench task. A single
task checks the setup and cannot establish a strategy winner.

```bash
make AGENTKIT_PROVIDER=anthropic SWEBENCH_LIMIT=1 RUN_ID=anthropic-$(date +%s) swebench-smoke
```

The same provider setting works with `tb-hello`, `tb-smoke` and `polyglot-smoke`.
Harbor's `-m anthropic/<model>` overrides the model within this arm. A custom
`ANTHROPIC_BASE_URL` must be reachable from the task container. The native
arm forwards the Anthropic key to the task agent, so use a dedicated key
and run only trusted tasks. Other arms keep the Anthropic key on the host.

## SWE-bench-Auswertung

Der Driver schreibt `results/swebench/<run_id>/preds.jsonl`
(`{"instance_id", "model_name_or_path", "model_patch"}`). Auswertung:

```bash
# Cloud (empfohlen, kein lokales Eval-Setup): einmalig Key holen
uv run sb-cli gen-api-key <email>
uv run sb-cli submit swe-bench_lite test --predictions_path results/swebench/<run_id>/preds.jsonl --run_id <run_id>
uv run sb-cli get-report swe-bench_lite test <run_id>

# Lokal (x86_64, ~120 GB Disk):
uv sync --extra local-eval
uv run python -m swebench.harness.run_evaluation \
    --dataset_name princeton-nlp/SWE-bench_Lite \
    --predictions_path results/swebench/<run_id>/preds.jsonl \
    --max_workers 8 --run_id <run_id>
```

Der Driver ist **resumierbar** (bereits gelaufene instance_ids in
`preds.jsonl` werden übersprungen) und sammelt Patches auch bei
agentkit-Exit-Code 1 (max-steps) ein — Teilarbeit zählt.

## Wie die Teile zusammenspielen

- `agentkit_bench/harbor_agent.py` — Harbor-`BaseInstalledAgent`: lädt das
  musl-Binary per `upload_file` in den Container (Fallback:
  `AGENTKIT_BINARY_URL`), startet agentkit mit `</dev/null` (agentkit liest
  non-TTY-stdin bis EOF!) und schluckt Exit 1, damit Teilarbeit verifiziert
  wird; API-/Kontextfehler (Exit 2/3) propagieren in Harbors Retry-Logik.
- `agentkit_bench/swebench/` — Driver + Docker-Wrapper für die offiziellen
  Per-Instance-Images (`swebench/sweb.eval.x86_64.<id>`); Diff-Capture via
  `git add -A && git diff --cached`.
- `umgebungshinweise()` in `agentkit_bench/swebench/run_swebench.py` — what only holds for a
  benchmark run: work in English, the shared graph, the instructions for the team. It is added
  to each task. agentkit keeps its own system prompt; no run uses `--system-file`.
- `agentkit_bench/report.py` — sammelt alle Läufe in `results/summary.md`.

## Swarm-Modus: ein Dev-Team statt eines Solo-Agenten

Mit `AGENTKIT_SWARM=1` läuft agentkit in jedem Task-Container als
**Software-Dev-Team** — ein Tech-Lead-Orchestrator delegiert über das
`task`-Tool an Rollen-Sub-Agents (architect → developer → tester ∥ reviewer),
definiert in
[`../agent_framework_rs/examples/coding_swarm`](../agent_framework_rs/examples/coding_swarm/README.md):

```bash
AGENTKIT_SWARM=1 AGENTKIT_MAX_STEPS=160 make swebench-smoke   # oder tb-smoke, …
```

Der Harness lädt dazu die Rollen-`*.md` mit in den Container, hängt die
englischen Team-Instruktionen (`teamlead_bench.md`) an den Auftrag
an und startet agentkit mit `--agents`. Overrides: `AGENTKIT_SWARM_ROLES=<dir>`
für ein eigenes Team. Der Modus kostet mehr Schritte/Tokens (Delegation läuft
über den Orchestrator) — `AGENTKIT_MAX_STEPS` entsprechend erhöhen. So lassen
sich Solo- und Team-Läufe desselben Modells direkt vergleichen
(`make report` trennt die Runs über ihre run_ids).

## Swarm comparison: does a swarm help, and which shape?

`make swarm-compare` runs three small tasks (figures from several reports, a decision with
requirements from several people, three independent bugs) with one agent, with sub-agents and
with every shape of the `swarm` tool. A deterministic check decides whether a result is right.
The table shows how often it was, how often the run ended normally, the median time and tokens,
and how often the agent really delegated:

```bash
make swarm-compare AGENTKIT_BIN=../agentkit_app/target/release/agentkit
uv run python -m agentkit_bench.swarm_compare --tasks reports --variants single baum --out r.jsonl
```

- The default is 3 repetitions, 63 runs in total. That shows large differences, not small ones.
- The tasks are small, so they favour one agent. They show whether the shapes work and what they
  cost, not where a swarm starts to pay off.
- The agent runs with `-y` directly on the machine, not in a container. Use a machine where
  that is acceptable.
- Offline test without a model: `python3 -m unittest tests.test_swarm_compare`.

## Zuschauen: jeder Task als Sitzung in `agentkit viz`

Jeder Task-Agent schreibt seinen eigenen NDJSON-Trace, und zwar neben seine
übrigen Artefakte:

| Benchmark | Im Container | Auf dem Host |
|---|---|---|
| Harbor (Terminal-Bench, Polyglot) | `/logs/agent/trace` | `<results>/<benchmark>/<job>/<trial>/agent/trace/` |
| SWE-bench | `/agentkit-out/trace` | `<results>/swebench/<run-id>/<instance>/trace/` |

Beides ist ein **Bind-Mount**, der Trace ist also schon *während* des Laufs auf
dem Host lesbar. Ein Betrachter über der Ergebniswurzel zeigt damit alle
Benchmarks auf einmal — er sucht rekursiv, und der relative Pfad einer
Trace-Datei ist der Name ihrer Sitzung:

```bash
agentkit viz --trace "$BENCH_RESULTS_DIR" --open
```

Oben rechts steht die Sitzungsauswahl (ein Eintrag je Task); der Graph-Reiter
folgt der gewählten Sitzung selbständig, weil `…/trace` und `…/graph`
nebeneinander liegen. Der Betrachter wechselt die Sitzung **nicht** von selbst:
bei mehreren parallelen Tasks würde er sonst im Sekundentakt zwischen ihnen
springen. Wer einem neuen Task zusehen will, wählt ihn aus.

`BENCH_TRACE=0` schaltet den Trace ab. Er ist **unredigiert** (Dateiinhalte,
Shell-Ausgaben, Modellantworten) und wächst auf einige hundert KB je Task.

## Lern-Messung: wird der zweite Durchgang billiger?

Die drei Benchmarks oben stellen jede Aufgabe in einem frischen Container — ein
Gedächtnis kann dort nichts beitragen, was über die Aufgabe hinausgeht. Die Frage,
für die es gebaut ist, misst ein eigener Treiber
(`agentkit_bench/learning/run_learning.py`): **zwei Aufgaben derselben Familie laufen
nacheinander im selben Workspace.**

Das Projekt dazu (`agentkit_bench/learning/fixture/`, reines Python ohne
Abhängigkeiten) hat Konventionen, die nirgends stehen und die jede Aufgabe braucht:
wie die Checks laufen (`python3 tools/check.py` — ein blankes `python -m unittest`
findet nichts), wo eine Regel registriert wird (`rules/manifest.txt`), wo ihre
Einstellungen liegen (`rules/limits.json`). Die drei Aufgaben
(`agentkit_bench/learning/tasks/`) fügen je eine Regel hinzu; geprüft wird mit einer
versteckten Spec, die der Treiber erst nach dem Lauf ins Projekt legt.

| Arm | Aufruf | Was er zeigt |
|---|---|---|
| `nograph` | `--no-graph` | wie viel der zweite Durchgang ohnehin spart |
| `graph` | (ohne Flag) | Gedächtnis an, das Modell merkt selbst |
| `consolidate` | `--consolidate` | dazu die Konsolidierung am Sitzungsende |

Jeder Versuch bekommt eine frische Kopie des Projekts und ein frisches
`AGENTKIT_HOME`; die Reihenfolge der Aufgaben wird durchgetauscht (sechs
Reihenfolgen), die Arme laufen abwechselnd. Gemessen werden je Durchgang Schritte,
Tool-Aufrufe und Tokens (aus dem `--trace`), Wandzeit und ob die versteckte Spec
besteht.

```bash
make learning-gold     # ohne Modell: die Referenzlösungen bestehen, ohne sie scheitert die Prüfung
make learning-demo     # Plumbing ohne API-Kosten
make learning          # 3 Arme × 6 Reihenfolgen × LEARNING_REPEATS (Default 3) = 54 Versuche
```

Das Binary kommt aus `AGENTKIT_BINARY_PATH`, sonst aus dem jüngsten lokalen Build
(`agentkit_app/target/release/agentkit`). Kein Docker: der Agent läuft mit `-y` in
einem Temp-Verzeichnis **auf dem Host**. Ergebnisse liegen unter
`results/learning/<run-id>/` (`trials.jsonl`, `summary.md`, je Versuch Trace und das
Graph-Bundle — dort steht, was der Agent sich gemerkt hat).

Der Befund ist die **Differenz** der Ersparnisse: lernt der Agent, spart der zweite
Durchgang in `graph`/`consolidate` mehr als in `nograph`, bei mindestens gleicher
Lösungsquote. Die Streuung von Lauf zu Lauf ist groß; unter drei Wiederholungen je
Reihenfolge ist die Tabelle ein Eindruck, keine Messung.

## Die Standard-Konfiguration und warum sie so ist

Alle Werte sind über `.env` bzw. Env-Vars überschreibbar; die Begründungen
stehen ausführlich in `agentkit_bench/config.py` und in
[`BENCHMARK_REPORT.md`](BENCHMARK_REPORT.md).

| Schalter | Default | Grund |
|---|---|---|
| `BENCH_AGENT_FLAGS` | `--strategy plan` | bester gemessener Aufbau: 67/89 gegen 58/89 für den früheren Default |
| `BENCH_GRAPH` | `0` | drei Messreihen ohne Vorteil, auch nach Reparatur des Mechanismus |
| `BENCH_WORK` | `0` | verliert bei Aufgaben dieser Größe (SWE 3/10 gegen 4/10); `max_steps` gilt je Versuch |
| `AGENTKIT_SWARM` | `0` | Team-Rollen brachten keinen Vorteil; mehr Delegation → mehr leere Patches |
| `BENCH_SHELL_TIMEOUT` | 60 s Polyglot, 600 s sonst | Exercism-Tests laufen in Millisekunden, Terminal-Bench *baut* |
| `BENCH_CTX` | `1` | unverändert; nie isoliert gemessen |

Der erste Eintrag ist der wichtigste Befund der Messreihen: `-s plan` existiert
in agentkit seit jeher und stand in acht Läufen in keiner einzigen
Kommandozeile. Es gewinnt in beiden Benchmarks und halbiert die Regressionen
(6 → 3).

`--no-subagents` stand kurzzeitig mit im Default und ist wieder heraus. Einzeln
gewinnt es gegen den alten Default (62/89 gegen 58/89), zusammen mit `-s plan`
verliert es aber (61/89 gegen 67/89). The traces show why: at that time the flag removed only
`task`, not the `swarm` tool, so on long tasks the agent built a swarm at runtime
(24 of 25 SWE instances) and delegated the more expensive way. Today `swarm` is off
unless `--swarm` is set, and `--no-subagents` turns off both.

Für einen Vergleichsarm: `BENCH_AGENT_FLAGS="--strategy react"` oder leer setzen
(`BENCH_AGENT_FLAGS=` in der `.env`) für den nackten Agenten.

Graph und Work brauchen ein Binary mit den Features `graph`/`work`;
`scripts/build_musl.sh` baut sie mit (Override: `AGENTKIT_BENCH_FEATURES`).

## Bekannte Grenzen / Risiken

- **Harbor-API-Drift**: `harbor` ist auf 0.20.0 gepinnt; bei Upgrade
  Adapter-Hooks gegen die installierte Source prüfen.
- **Disk**: jedes SWE-bench-Per-Instance-Image ist ~0,5–1 GB
  (25-Task-Smoke ≈ 15–25 GB) → `--cleanup-images` löscht nach jedem Task.
- **run_shell timeout**: 600 s per command for SWE-bench and Terminal-Bench, 60 s for Polyglot
  (`BENCH_SHELL_TIMEOUT` changes it for the last two); 120 s with `BENCH_WORK=1`.
- **Language**: each task asks for work in English. What is scored are files and tests, not
  prose.
- **Polyglot-Pass@2**: agentkit wird einmal pro Task aufgerufen; die
  Ergebnisse entsprechen effektiv pass@1.
