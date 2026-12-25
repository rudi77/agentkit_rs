# agentkit-work

Persistente Runtime für Arbeit, die **einen einzelnen Agent-Lauf überlebt**: Vorhaben werden in
Work Items zerlegt, ein oder mehrere Worker arbeiten sie abhängigkeitsgerecht ab, und jeder Versuch, jedes
Artefakt und jeder Zustandswechsel landet in einem Journal. Stirbt der Prozess, kostet das
höchstens den laufenden Versuch — nicht das Projekt.

```text
agentkit          führt den LLM-/Tool-Loop aus
ctxman            verwaltet den Kontext EINES Agenten
agentkit-graph    speichert Wissen — dauerhaft und über Agenten hinweg
agentkit-swarm    verwaltet Agent-Actors und Peer-Kommunikation
agentkit-work     hält den ARBEITSZUSTAND am Leben — Items, Versuche, Leases, Artefakte
```

> Nicht ein Agent muss stundenlang leben. Der Arbeitszustand muss stundenlang leben.

Agenten und Schwärme dürfen kurzlebig sein. `agentkit-work` trifft keine fachlichen
Entscheidungen und löst keine Aufgaben — es weiß, welche Aufgabe offen ist, wer sie bearbeitet,
was sie erzeugt hat und wo nach einem Absturz weitergemacht wird.

## In 30 Sekunden

```bash
agentkit work create --title "Graceful Swarm Shutdown" \
  --objective "Analysiere den Lifecycle, implementiere einen kontrollierten Shutdown, ergänze Tests"
# → graceful-swarm-shutdown

agentkit work run graceful-swarm-shutdown -y      # arbeitet, bis fertig/blockiert/Budget/Ctrl-C
agentkit work run graceful-swarm-shutdown -y --parallel 4   # … mit bis zu vier Agenten gleichzeitig
agentkit work status graceful-swarm-shutdown      # Was ist offen? Was blockiert?
agentkit work watch graceful-swarm-shutdown       # Live-Ansicht in einem ZWEITEN Terminal
agentkit work resume graceful-swarm-shutdown      # nach Absturz oder Pause weiter
agentkit work pause graceful-swarm-shutdown       # pause a live run from another terminal
agentkit work add-items graceful-swarm-shutdown --items more.json   # Items nachlegen
agentkit work edit-item W-3 -p graceful-swarm-shutdown --title "…"  # change an open item
agentkit work delete-item W-4 -p graceful-swarm-shutdown           # drop an open item
agentkit work cancel graceful-swarm-shutdown      # Lauf endgültig abbrechen
agentkit work migrate graceful-swarm-shutdown     # upgrade a journal of an older format
```

An option whose value is missing or starts with a dash (`--format --dry-run`) stops every
subcommand with exit 1 before it opens the project. A value that really starts with a dash needs
the form `--title=--no-graph`. An empty value is refused too, except for free text such as
`--reason`, and so is a value for a switch (`--dry-run=x`). The same dash rule holds for the
options `agentkit` itself takes (`--trace --dry-run`); only `--system` accepts any next argument as
its text. A value always reaches the work CLI: `agentkit` takes its own flags
(`--no-graph`, `--swarm`, `--trace`, …) only from the places where an option can stand, and never
after `--`.

When [model fallback](../agent_framework_rs/docs/USER_MANUAL.md#3-llm-zugang-einrichten)
is configured, `work run` and `work resume` show each switch on stderr with
the work item ID if you pass `--steps`. Traces record switches even when
`--steps` is off.

With `--trace DIR`, match each `run_manifest` to its `run_outcome` by the
top-level `run_id`. This includes helpers started by `task` or `swarm` in
direct attempts. The runner counts each helper's steps, tool calls and
model usage once, with or without tracing. The source includes the work item
and attempt, for example `W-1#2` or `W-1#2/explorer-a`. Verification and
the work item decision follow the agent outcome.

Without a trace, progress callbacks receive no run manifests or outcomes.
Library callers can provide a trace callback through `AttemptEvents` in
`AgentExecutor::execute_with_events`.

Ablage, komplett unter dem Workspace:

```text
<workspace>/.agentkit/work/<projekt-id>/
    work.jsonl                  Event-Journal (+ Snapshot-Zeile nach einer Kompaktierung)
    work.lock                   lock of the one writer (a run, or a short command)
    work.lock.os                carries the operating system lock of that writer; stays
    work.control                only while a run is alive: request of work pause/cancel
    work.jsonl.pre-migrate-<unix-ms>.bak   only after 'work migrate': the journal before it
    artifacts/W-3/A-7/…         Ergebnisse der Versuche
```

A project ID is a directory name below the work root, never a path. Every subcommand accepts only
the form `create` assigns (lowercase ASCII letters and digits, joined by single dashes) and refuses
anything else, for example `../x` or an absolute path, with exit 1.

Der Versuch (`A-7`) steckt mit im Pfad, nicht nur das Item (`W-3`): so kollidiert ein
Wiederholungsversuch nie mit der Datei seines Vorgängers (Retry ist ein Kernfeature dieser
Laufzeit), und der Pfad trägt zugleich die Provenance — wer `artifacts/W-3/` ansieht, sieht direkt,
welcher Versuch was erzeugt hat.

Artefakte liegen bewusst **im** Workspace: so erreicht der nächste Agent sie mit dem vorhandenen
`read_file`-Tool, und es braucht kein eigenes Lese-Tool.

## Wann dieses Crate — und wann nicht

| Situation | Werkzeug |
|---|---|
| Ein klarer Auftrag, ein Agent, wenige Minuten | `agentkit` |
| Mehrere Perspektiven, kurze Zusammenarbeit | `agentkit-swarm` |
| Mehrere Arbeitsschritte, Wiederaufnahme, lange Laufzeit | **`agentkit-work`** |

Für „erklär mir diese Datei" oder „schreib diese kleine Funktion" ist es reiner Overhead.

## Die drei Tools, die der ausführende Agent bekommt

`register_work_tools` hängt sie in die Registry des Work-Agenten — dieselbe Naht, die
`agentkit-graph` benutzt, ohne eine Zeile im Agent-Kern zu ändern.

| Tool | Wozu |
|---|---|
| `work_add_item` | Vorhaben in abgegrenzte Teilaufgaben zerlegen (Abhängigkeiten, Akzeptanzkriterien) |
| `work_artifact` | Ergebnis als Datei ablegen statt in die Antwort zu schreiben |
| `work_submit` | Versuch abschließen und jedes Akzeptanzkriterium einzeln bewerten |

`run_id`, `work_item_id`, `attempt_id` und `agent_id` haben **kein Tool-Argument**: die Identität
setzt die Laufzeit, nie das Modell. Das ist strukturell erzwungen, nicht validiert.

Mit angeschlossenem Wissensgraph kommt ein viertes Tool dazu, `work_claim` (siehe nächster
Abschnitt).

## Graph-Anbindung (Phase 4)

`agentkit-work` speichert Arbeitszustand, `agentkit-graph` speichert Wissen (§11 des Konzepts) —
das bleibt getrennt. Verbunden werden beide über einen **Port statt einer Dependency**:
[`GraphGateway`](src/graph.rs) hat zwei Methoden (`recall`, `record_claims`) und lebt in diesem
Crate, ohne dass dieses Crate `agentkit_graph` je importiert — dieselbe Einbahnrichtung wie beim
Rest des Repos (`CLAUDE.md`): `agentkit_work` kennt `agentkit`, nicht seine Geschwister. Der
Adapter, der den Port über den echten Graphen implementiert, liegt in `agentkit_app`
(`src/work_graph.rs`, `#[cfg(all(feature = "work", feature = "graph"))]`) — dem einzigen Crate,
das beide Bibliotheken kennt (§25). Die zweite Implementierung ist `FakeGraph` in den Tests
(`tests/tools.rs`, `tests/graph.rs`); das erfüllt Guidelines §2 (ein Trait braucht ≥ 2 reale
Nutzer).

**`work_claim` ist der EINZIGE Schreibweg mit Provenance.** Er wird nur registriert, wenn ein
Gateway vorhanden ist (`WorkToolCtx::gateway`, dasselbe Gating-Muster wie
`agentkit_graph::register_graph_tools`/`GraphAccess::can_write`). Das Modell liefert nur den
Inhalt (`subject`/`predicate`/`object`/`confidence`/`excerpt`) — die
[`WorkProvenance`](src/graph.rs) (Projekt, Lauf, Item, Versuch, Agent, Artefaktpfade dieses
Versuchs, Repository-Revision) baut das Tool aus dem laufenden `WorkToolCtx`, nie aus einem
Modellargument. Deshalb bekommt ein Work-Agent aus `agentkit_app` auch nur die LESENDEN Graph-Tools
(`graph_search`/`graph_neighbors`/`graph_evidence`/`graph_compare`), nie `graph_remember`/`graph_promote` — ein
zweiter, provenienzloser Schreibweg wäre schlimmer als gar keiner. Die vergebenen Claim-IDs landen
über das Ereignis `ClaimsRecorded` am `WorkAttempt` (`claim_ids`, HÄNGT an statt zu ersetzen — ein
Versuch darf `work_claim` mehrfach aufrufen) und überleben damit Checkpoint und Neustart wie jedes
andere Ereignis.

**Promotbar ist nur eine belegte Aussage.** Tripel und `excerpt` schreibt das Modell; der Adapter
in `agentkit_app/src/work_graph.rs` gibt einer Aussage deshalb nur dann eine fremde Quelle
(`work_item`), wenn ihr `excerpt` wörtlich in einem Tool-Ergebnis desselben Agenten bzw.
Schwarm-Mitglieds steht (dieselbe Prüfung wie `graph_remember`, ein eigenes Belegbuch je Registry);
`work_claim` meldet dem Modell je Aussage, ob sie belegt ist. Ohne Treffer wird sie als eigene
Aussage des Modells (`agent_turn`) festgehalten; die Promotion nach bestandener Verifikation lässt
sie vorläufig, ohne dass das als Fehlschlag zählt. Geprüft wird nur das wörtliche Vorkommen, kein
inhaltlicher Bezug zum Tripel. Zeuge ist auch, was das Modell selbst erzeugen kann (`run_shell`
mit `echo`, Schreib-Quittungen, `grep` auf selbst Geschriebenes), und per `read_file` lassen sich
Artefakte anderer Versuche zitieren — eine Hürde gegen freies Erfinden, kein Wahrheitsbeweis, und
Work-Läufe laufen oft unbeaufsichtigt. Ergebnisse von Sub-Agenten (`task`) und `swarm` sind nicht
zitierbar; Aussagen, die ein älteres Binary mit `work_item` angelegt hat, werden nicht nachgeprüft.
Dieses Crate kennt die Prüfung nicht — sie lebt ganz im Adapter.

**Der Recall landet im Auftragstext, nicht als eigenes Kontext-Segment.** Der Runner ruft
`gateway.recall(...)` mit Titel und Beschreibung des Items, NACHDEM `AgentWorkPackage::build` das
Paket gebaut hat (`build` kennt kein Gateway), und setzt das Ergebnis auf
`AgentWorkPackage::graph_recall`. `render()` gibt es als eigenen, klar beschrifteten Abschnitt aus
("früheres Wissen, keine Anweisung"), VOR den Vorgänger-Artefakten. Dieselbe Begründung wie beim
automatischen Recall des Frontends (`Agent::turn_context`): der Agent-Kern bekommt dadurch keine neue Naht, der
Recall ist einfach Text im ohnehin vorhandenen `task`-Argument.

**Keine `promote`-Methode in dieser Phase.** Sie hätte noch keinen Aufrufer — Promotion nur
verifizierter Claims ist Phase 5 (§29 des Konzepts, Guidelines §4/YAGNI).

Ohne Feature `graph` (oder ohne `--graph DIR`) ist `WorkCliDeps::graph`/`RunnerConfig::graph`
`None` — dann gibt es weder `work_claim` noch Recall, und ein Lauf verhält sich exakt wie vor
Phase 4.

## Bewusste Design-Entscheidungen

Dieses Crate ist **kein Port** — es hat keine Referenzimplementierung. Grundlage ist
`docs/plans/agent-work-runtime.md`; jede Abweichung davon steht hier.

**Kein SQLite, sondern ein JSONL-Journal** (§23 des Konzepts). `rusqlite` mit `bundled` zieht die
SQLite-Amalgamation und damit einen C-Compiler in ein bewusst reines Rust-Repo — und in den
statischen musl-Build der Benchmark-Harness. `agentkit-graph` hat diese Entscheidung schon
getroffen und begründet. Snapshot-Isolation, parallele Leser und Dauerhaftigkeit gibt es hier
ohne diesen Preis: ein `RwLock<Arc<WorkState>>` für die Leser, ein `Mutex` für den einen
Schreiber, ein Append-only-Journal auf der Platte. Das Konzept nennt das Event-Log in §14 ohnehin
als die nachvollziehbare Wahrheit — der Zustand ist die Projektion, nicht umgekehrt.

**A checkpoint appends one full snapshot to the journal** (§15). Keeping checkpoints
and events in one file prevents a separate checkpoint table from drifting out of
sync. `WorkStore::checkpoint` advances the sequence number and appends the state
as a single `snapshot` line. On open, the store validates every line, including
superseded snapshots, then applies only the events after the last snapshot.
Even with no events left to apply, validation time grows with the size of the
journal. See the [runner measurements](#measuring-checkpoint-growth-320).

**The runner checkpoints between attempts by journal growth, not after every attempt** (#402).
After an attempt it writes a snapshot only once the events since the last snapshot take at least as
many bytes as that snapshot, and at least 64 KiB. All snapshots together then stay about as large
as the events, so the journal grows linearly with the number of attempts. The progress line
`[work] Checkpoint (seq …)` appears only when one was written. The end of a run always writes one:
completed, blocked, paused, canceled, waiting for approval or stopped by an error in an attempt. The
automatic integration item of a git-isolated run is followed by one too, at most once per run. Fewer
checkpoints lose nothing after a crash, because every event is journaled when it happens; the next
start only applies more events.

An earlier draft wrote through `Journal::rewrite` here — the function that today serves only real
compaction (see below) — and so REPLACED the whole journal with the one snapshot line at EVERY
checkpoint. The runner checkpointed after every finished work item, so after the first item
`agentkit work events` showed a single "snapshot" line — exactly the timeline this command is meant
to show according to the plan (§14: full auditability, debugging, timeline, metrics, replay of
failures) was gone. Real compaction — which gives up the history on purpose — has since happened
in one place only: `WorkStore::open`, when the journal file is at least `REWRITE_MIN_BYTES` (1 MiB)
and at least `REWRITE_FACTOR` (2) times the size of the snapshot line a rewrite would write. The
threshold counts bytes, not lines (#82): heartbeat lines (`LeaseRenewed`) add no record, so the
earlier line rule rewrote far too early, after a few hundred heartbeats of one long attempt. The measurement
behind the numbers is in the comment on the constants in `src/store/mod.rs`. This is the only
place in the crate that trades auditability for bounded growth on purpose.

**`Ready` und `Blocked` sind abgeleitete Sichten, keine gespeicherten Zustände** (§6.4).
Gespeichert werden nur `Pending | Running | Completed | Failed | Canceled`. Ein gespeichertes
`Ready` kann vom Abhängigkeitsgraphen abdriften — der Klassiker: ein Vorgänger wird
zurückgesetzt, der Nachfolger bleibt `Ready` stehen. `state::ready_items` rechnet es bei jeder
Abfrage neu und kann deshalb nicht falsch werden. Entsprechend gibt es kein `WorkItemReady`-Ereignis.

**Kein `Claimed` zwischen `Pending` und `Running`** (§6.4). Bei einem synchronen
Ein-Prozess-Worker sind Claim und Start derselbe Moment; ein Zwischenzustand hätte keine
beobachtbare Dauer. Ein erster Entwurf ließ die erste Lease-Verlängerung `Claimed → Running`
schalten — das war ein Fehler: ein Versuch, der in einem Zug fertig wird, erzeugt gar kein
Heartbeat-Ereignis und wäre auf `Claimed` hängen geblieben.

**Abhängigkeiten sind eine Liste, kein Typ** (§6.5). `dependencies: Vec<WorkItemId>` mit der
Semantik FinishToStart. `RequiresArtifact`/`RequiresDecision`/`RequiresVerification` hätten im
MVP keinen Erzeuger. Dafür werden Abhängigkeiten beim Anlegen **validiert**: unbekannte ID,
Selbstreferenz, Duplikat und Zyklus werden abgelehnt. Das ist keine Kosmetik — die Items kommen
vom Modell, und ein unbemerkter Zyklus macht `ready_items` dauerhaft leer und den Lauf lautlos
still.

**Zeit ist ein Parameter, `u64`-Millisekunden** (§6.3). `chrono` ist in keinem Manifest dieses
Repos, und Domänenfunktionen bekommen `now_ms` übergeben statt die Systemuhr zu lesen — nur so
sind Leases ohne `sleep` testbar. Kein `Clock`-Trait: er hätte genau eine Implementierung.

**Budget with tokens and calls, without cost** (§17). `max_wall_time_secs`, `max_work_items`,
`max_attempts_per_item`, `max_steps_per_attempt`, `max_parallel_agents`, `retry_backoff_secs`, and
since [#284](https://github.com/rudi77/agentkit_rs/issues/284) the optional `max_tokens`,
`max_model_calls` and `max_tool_calls` (`create`/`budget --max-tokens N --max-model-calls N
--max-tool-calls N`; a journal without them reads as "no limit").

- **What counts.** The runner sums the tokens of each attempt from the `token_usage` events and counts
  its `tool_call` events, whatever their `source`. The executor runs every strategy on an event bus,
  so the events of helper agents (`task` tool) reach the runner and count too, and so do those of
  every peer review. `max_tokens` counts input plus output tokens; cached input tokens count in full,
  because they are part of `input_tokens`.
- **Model calls** (`agentkit::ModelCallCount`). A streamed call is one `token_usage` event, but at
  least one per agent step. A `complete()` call (compaction, fact extraction) is counted from its
  `model_call` record. So a provider that reports no usage, and emits no `token_usage`, still counts
  its calls, though no tokens. A step that was stopped before its request went out counts nothing.
- **Where it is kept.** The usage (tokens, model calls, tool calls) is journaled as
  `AttemptUsageRecorded`: once as soon as the attempt's agent ends, before the lease check, the
  verification and the outcome, and once after every peer review, whatever its verdict, also when it
  was stopped or failed. The entries of an attempt add up, zero is not written, and a review can use
  up the budget. A separate event instead of new fields on `AttemptFinished`: that event is written in
  several places (recovery, verification, integration) that have no usage, and only after a
  verification that can take long. Failed and interrupted attempts count: their tokens were spent. If
  writing the usage fails, the run notes it and still records the outcome. An attempt whose process
  died while its agent was still working counts nothing: its usage was never journaled.
- **Per project, checked between attempts.** The limits count all attempts of the project
  (`WorkState::usage_totals`) and are checked in `scheduler::decide` right after the wall time,
  before an item is chosen: `used >= limit` pauses the run with `BudgetExceeded`, like the wall
  time. The runner checks them once more under the journal's writer lock when it claims the
  item, because a parallel attempt may journal usage in between. A single-agent attempt already
  running is not stopped (a swarm item is, see "The rest of the token and model-call budget" below),
  so a run may end above a limit by the usage of its last attempts (with `--parallel N`, of up to
  N). A limit of 0 lets no attempt start. The
  way out is the same as for the wall time: `agentkit work budget <projekt-id> --max-tokens N`,
  then `agentkit work run` again.
- **No cost limit (`max_cost`).** A monetary limit needs a price source and an accounting policy
  (price per model, cached versus uncached input, currency); agentkit has neither, and an
  invented price would make the limit a lie. The token limit is the measurable part of it.

`status` and `watch` show tokens, model and tool calls against their limits (JSON: `tokens`,
`model_calls`, `tool_calls`; in `watch` under `budget_usage` together with the limits).

**A budget change is its own event, `BudgetUpdated`, not a second
`ProjectCreated`.** An earlier draft let `agentkit work run --max-steps` change
the budget through a second `ProjectCreated`, because `state::apply` overwrote
the project unconditionally — the journal would then have claimed "project
created" twice for a project created once, and it bypassed the duplicate guard
that `RunStarted`/`WorkItemCreated`/`ArtifactCreated` already had.
`state::apply` therefore rejects a second `ProjectCreated` as well; a budget
change goes through `BudgetUpdated`, which replaces only `project.budget`. It is
also the way out of a run paused with `BudgetExceeded` (`agentkit work budget
<projekt-id> --max-wall-time SECONDS …`) — before, there was no command for it,
although the runner comment at `RunPaused` promised exactly that.

**Seven failure kinds instead of eleven** (§18): `ModelFailure`, `MaxSteps`, `InvalidOutput`,
`Interrupted`, `BudgetExceeded`, `VerificationFailure` (a verification rejected the attempt) and
`MergeConflict` (the integration item could not merge a branch). A retry is `attempt_count + 1` and
a return to `Pending`. What counts most in the retry concept is there: the **cause of the previous
failure is in the next work package** (§12).

**Exponential backoff between retries, off by default.** `retry_backoff_secs` in the project budget
(`work create|budget --retry-backoff SECONDS`, default 0 = retry at once, at most 3600) makes an
item wait after a failed attempt: the base after the first failure, twice as long after the second,
and so on, never more than 3600 seconds (`scheduler::retry_delay_ms`). A failed attempt is one with
status `Failed` or one whose verification was rejected; an interrupted attempt does not wait. The
wait is not stored but derived from the journal (`scheduler::retry_due_ms`): due = end of the
failed attempt + delay. So an old journal needs no new field, and the wait counts from the end of
the failed attempt, not from the release: an item that a human releases (`work retry`,
`work reject`) waits only what is left of the delay, and is due at once when it is over. The
scheduler skips a waiting item and starts the next ready one, so one failing item does not hold
back the others. Exception: while a failed planning item waits, the items that agents added stay
held as well, as they would without the wait (its retry would run first, and exclusively). When
nothing else can run, `decide` returns `Decision::RetryBackoff` and the runner sleeps until the
earliest due time (in steps of at most 200 ms, so Ctrl-C and the wall-time budget still act); while
other attempts run, the coordinator wakes at the due time to give the retry a free worker slot. An
item that awaits `approve`/`reject` comes first: then the run pauses as before and releases the
project lock, which `work approve`/`work reject` need; the waiting retry goes on with the next
`work run`.
The delay leaves each item's `max_attempts` unchanged. If a failed attempt exhausts a project
budget, the run pauses before waiting for a retry. The same backoff policy applies to all items
in the project.

**The way out of a `blocked` run is `retry --extra-attempts N`.** An item that used up its
attempts ends the run as `blocked`; `budget --max-attempts` only applies to items created later,
and a plain `retry` refuses an exhausted item. `agentkit work retry <item> -p <project>
--extra-attempts N` journals `WorkItemAttemptsExtended` (only `max_attempts` grows, `attempt_count`
stays) and then the usual `WorkItemReleased`; a following `agentkit work run` continues the run.
A distinct event, because `WorkItemReleased` is also written by recovery, where the limit must not
move. Without the flag nothing changes.

**Editing and deleting items are journal events, and a delete is a tombstone.** `agentkit work
edit-item <item> -p <project>` journals `WorkItemEdited` (title, description and acceptance
criteria; each given field replaces the old value), `agentkit work delete-item <item> -p
<project>` journals `WorkItemDeleted`. Both are refused by `state::apply` itself
(`WorkState::check_editable`/`check_deletable`), not only by the CLI, so the journal cannot hold an
edit the rules forbid. The rules:

- Edit only `Pending` and `Failed` items, of any kind. A running attempt or one awaiting
  verification already works from the old text; `Completed` and `Canceled` items are history. The
  next attempt of an edited item gets the new text in its work package. Editing a pending planning
  or review item changes the instructions its next attempt gets; that is the operator's call. A
  blank title, description or acceptance criterion is refused.
- Delete only `Pending`, `Failed` and `Canceled` items, never a planning, review (`verifies`) or
  integration item, whoever created it (the scheduler finds the plan-approval gate of `--mode plan`
  by kind, so a deleted planning item would open it; without the review item the reviewed item
  would wait forever), never an item another item depends on (that one would wait forever on a
  missing ID; delete it first), and never an item an open review item (not `Completed` or
  `Canceled`) still checks (a reviewer interrupted after its verdict runs again).
- A deleted item moves from `WorkState::items` to `WorkState::deleted_items`. Scheduling, `items`,
  `status` and `watch` read only `items`, so it is gone from all of them; `status` and `watch` still
  count its attempts in the run's usage. Its attempts and artifacts (records and files) stay; the
  ID is never given out again, and a new item cannot depend on it (refused by `state::apply` as
  well). Its earlier journal events stay until a compaction rewrites the journal into one snapshot
  line; the tombstone in `deleted_items` survives that.
- A run whose items were all deleted is not planned anew, and it ends `Blocked`, not
  `AllItemsDone`: without a completed item it did no work (the same rule as for a run whose items
  all failed).
- Old journals replay unchanged: they contain neither event, and a snapshot line without
  `deleted_items` loads as before (`#[serde(default)]`).

**Ein unterbrochener Versuch zählt nicht gegen `max_attempts`.** Ein gekillter Prozess ist kein
fachlicher Fehlversuch. Deshalb `WorkItemReleased` statt `WorkItemFailed` — die Regel steht genau
einmal im Code (`recovery::interrupt_attempt`) und wird von Runner und Recovery gemeinsam benutzt.

**Recovery VOLLENDET halb geschriebene Übergänge, statt sie zu verwerfen.** Stirbt ein Prozess
GENAU zwischen `AttemptFinished` und dem folgenden `WorkItemCompleted`/`WorkItemFailed`, steht der
Ausgang des Versuchs schon fest (Lease existiert noch, weil nur der zweite Schritt es entfernt).
`recovery::recover_matching` holt diesen zweiten Schritt jetzt nach — ein erfolgreich beendeter
Versuch macht das Item `Completed`, ein gescheiterter erhöht `attempt_count` und journalt
`WorkItemFailed`, genau wie ein regulärer (nicht abgestürzter) Fehlschlag. Vorher wurde das Item in
diesem Fall pauschal auf `Pending` zurückgeworfen und komplett neu ausgeführt — ein Widerspruch zum
Versprechen oben, dass ein Absturz höchstens den LAUFENDEN Versuch kostet.

**One writer per project, through a lock of the operating system.** Two `agentkit work run` on one
directory would each take IDs from their own snapshot and append the same ID twice. The replay
rejects such a journal, and it would do so for good. So `WorkStore::open` locks `work.lock.os` with
the operating system (`agentkit::file_lock`) for the lifetime of the store; a second `open` fails
with `WorkError::Locked`. The system releases the lock when the process ends, also after a crash or
SIGKILL, so the next run simply starts. No check of a PID is needed.

Beside it the holder creates `work.lock` with its PID and removes it at the end. The PID is for the
error message, and older agentkit versions know only the existence of this file. A `work.lock`
written by an older version (a bare PID) therefore still blocks: its run may be alive.
`agentkit work run/resume --force` removes both files without a check, as a decision of the
operator. On a file system without locks only `work.lock` counts, and a crash leaves it behind.

**Der Heartbeat läuft im Ereignis-Callback des Agenten**, nicht in einem eigenen Thread (§7). Das
braucht keinen zusätzlichen Thread je Versuch, und ein Agent, der keine Ereignisse mehr liefert,
ist genau der Fall, den das Lease abdecken soll. Ins Journal kommt nur eine echte Verlängerung — ein Eintrag
alle 30 Sekunden über Stunden wäre reiner Müll.

**`recover_all` gibt alle Leases frei, nicht nur abgelaufene** (§15). Alle Worker leben in EINEM
Prozess (`work.lock`); beim Start eines Laufs hat der noch keinen Versuch begonnen, ein vorhandenes
Lease kann dann nur von einem toten Prozess stammen. Ohne das müsste ein Neustart bis zum Ablauf
des Leases warten. Bei Workern in mehreren Prozessen wäre diese Annahme falsch — deshalb steht sie
ausdrücklich im Code.

**Flache Modulstruktur statt vier Schichten** (§24). Die hexagonale Trennung bleibt inhaltlich:
die Domäne (`model`, `event`, `state`) kennt weder Dateisystem noch LLM, die Adapter liegen außen
(`store`, `executor`, `cli`). Aber zwanzig Dateien für ein Crate, dessen Geschwister mit neun
auskommen, widerspricht den Coding-Guidelines §1/§3.

**ID-Vergabe nur innerhalb des Schreiber-Locks.** `WorkStore::submit_with` baut das Ereignis erst
im Lock aus dem dann gültigen Zustand. Der Grund ist konkret: der Agent-Kern führt mehrere
Tool-Aufrufe *einer* Modellantwort parallel aus, und zwei gleichzeitige `work_add_item` hätten
sonst dieselbe ID berechnet — das zweite Item hätte das erste überschrieben und wäre lautlos
verschwunden.

**Ein Prüfkommando des Modells braucht eine Freigabe, eines vom Bediener nicht.** Der Runner
startet ein `AutomatedTests`-Kommando direkt als Prozess. Setzt es das Modell (`work_add_item`,
`verify_command`), wäre das ein Weg an der Freigabe von `run_shell` und an `--dry-run` vorbei.
Deshalb fragt der Runner für solche Kommandos den Executor (`AgentExecutor::
approve_verify_command`): `CodingAgentExecutor` lehnt unter `--dry-run` ab und reicht das Kommando
sonst unverändert an dieselbe `ApproveFn` wie `run_shell` (Allowlist, `-y`, Rückfrage). Ein
Kommando aus `--items`/`--verify-command` läuft wie bisher ohne Rückfrage. Die Herkunft steht im
Journal: `work_add_item` journalt `WorkItemAddedByAgent` statt `WorkItemCreated` (wirkt gleich,
merkt sich das Item zusätzlich in `WorkState`). Ein eigenes Ereignis statt eines Feldes am Item,
weil Anlegen und Herkunft EIN Journal-Eintrag sein müssen. Ohne Freigabe schließt das Item OHNE
Prüfung ab — kein Fehlschlag, der Agent hat nichts falsch gemacht —, und der Grund steht in der
Zusammenfassung des Versuchs (also im Journal) und als Hinweis auf stderr. Der Default der
Trait-Methode lehnt ab: ein Executor ohne eigene Freigabe winkt nichts durch. Items aus einem
Journal von vor dieser Änderung gelten als vom Bediener angelegt.

**Journal and lock are write-protected for the item agent.** Both lie in the workspace the agent
may write to. `agentkit work run` therefore always adds `work.jsonl`, `work.lock` and
`work.lock.os` to the `protect_paths` of every item agent, as bare file names. The core compares them with the resolved
path, whatever its spelling, so `write_file`/`edit_file` are kept off reliably. For `run_shell` the
core's check is only a heuristic (redirections, `sed -i`, `cp`/`mv`, also below a dot directory such
as `.agentkit/`); it never recognises an `rm` or `git clean`. In addition `Journal::open` rejects an
event whose `seq` does not come after its predecessor: the store did not write such a line.

**Eine Submission sticht den Sentinel.** Hat der Versuch `work_submit` gerufen, wertet der Runner
die Submission aus; `"(abgebrochen)"`/`"(keine Antwort)"`/`"(max_steps erreicht)"` entscheiden
nur, wenn keine vorliegt. Vorher verwarf die Laufzeit fertige Arbeit, wenn der Agent `work_submit`
in seinem letzten erlaubten Schritt rief.

**`max_work_items` limits the creation of items, not their execution** (decided on
[#81](https://github.com/rudi77/agentkit_rs/issues/81)). It counts the planned items of a run
(`WorkState::item_limit_exceeded`): not the automatic planning item, not the review and
integration items the runtime creates, not the items of a rejected or discarded plan (`Canceled`). So
`status` and `watch` show the same count next to the limit, and
`--max-items N` allows a plan of N items; with `--max-items 0` the planner still runs, may create
nothing and the run ends blocked. The work tools and the CLI check it: `work_add_item` refuses with
a soft error once the run has reached the limit, and an `--items` file (`create`, `add-items`) that
would exceed it is refused as a whole before any entry is created. `create` validates the file
before it creates the project: a missing or invalid file, or one beyond the limit, leaves no
project behind. The store itself
(`WorkStore::submit`) does not check it; it accepts what it is given. The scheduler no longer
pauses a run because of its item count: a run exactly at its limit executes its items. Before, it
paused with `BudgetExceeded` as soon as the count reached the limit, so a project created with
`--max-items 2` and two items never ran, and the planning item took one slot of the plan it was
meant to create.

**Die Ausführungs-Strategie ist eine Executor-Eigenschaft, kein neues Konzept** (`work run
--strategy plan_execute`). `CodingAgentExecutor::strategy` legt agentkits vorhandenen
`plan_execute`-Phasen-Treiber (`agentkit::run_with_strategy`) um jeden Item-Versuch — planen,
Schritt für Schritt arbeiten, reflektieren, bei Bedarf umplanen; die Klassifikation des Runners
(Sentinels, `work_submit`) bleibt unverändert, weil der Treiber die Sentinels verbatim
durchreicht. Zwei bewusste Einschränkungen: **Planungs-Items laufen immer direkt** (ihr Auftrag
IST das Zerlegen — ein Treiber darum plante nur das Planen), und mit `plan_execute` begrenzen die
Phasen-Budgets des Treibers (`plan_max_steps`/`step_max_steps`) die Schrittzahl je Phase, nicht
`max_steps_per_attempt` je Versuch — das Wall-Time-Budget des Laufs greift unverändert. Technisch
braucht der Treiber einen `EventBus`, der Runner hört aber über einen Callback zu (Lease-
Verlängerung WÄHREND des Laufs): der Executor überbrückt das mit einem Scope-Thread und gibt den
`RunHandle` danach explizit frei (`RunHandle::release`), weil sonst der zuletzt aktive Bus einen
Sender am Leben hielte und der Event-Drain nie endete.

**Verifikation ist seit Phase 5a enthalten** (§10, siehe Abschnitt „Verifikation" unten) — **Human
Gates als eigenständiges Konzept, Swarm-Executor und Worktrees bleiben offen** (§13, §19, §20,
Phase 5b–7). `acceptance_criteria` wird ab Tag 1 mitgeführt und ins Arbeitspaket gerendert; das war
schon vor Phase 5a der Anker, an dem die Verifikation ansetzt.

## Verifikation (Phase 5a/5b)

Ein Agent ist Autor, nicht automatisch Prüfer seiner eigenen Arbeit (§31 des Konzepts). Jedes
`WorkItem` trägt dafür eine `VerificationPolicy`:

```rust
pub enum VerificationPolicy {
    None,
    AutomatedTests { command: String },
    IndependentAgent,
    HumanApproval,
    PeerReview,
    Composite(Vec<VerificationPolicy>),
}
```

- **`None`** (Default) — der Regelfall: ein erfolgreicher Versuch schließt das Item direkt ab, wie
  vor Phase 5a.
- **`AutomatedTests { command }`** — ein Kommando läuft SOFORT nach einem erfolgreichen Versuch im
  Workspace des Laufs, **ohne Shell** (`std::process::Command` direkt, naiv an Leerraum in Programm
  + Argumente gesplittet — keine Anführungszeichen-/Escaping-Unterstützung). Exit 0 schließt das
  Item ab; sonst gilt die letzte, gekürzte Ausgabezeile als Grund, und der Versuch wird wie ein
  regulärer fachlicher Fehlschlag behandelt (`attempt_count` steigt, `FailureKind::VerificationFailure`).
  Its own time limit (`VERIFY_COMMAND_TIMEOUT_SECS`, `runner.rs`) guards against a command that
  hangs. When the command ends, is stopped or times out, everything it started ends with it, so a
  check cannot leave a background process behind (a Job Object on Windows, a process group on Unix;
  on Unix a process that leaves the group is not covered). A command that is still there two seconds
  after it was ended stops the run with an error, because it may still change the workspace. The
  item stays in `awaiting_verification`, and the next `work run` releases it for a new attempt.
  It inherits stdin; only a terminal is not passed on under Unix.
- **`IndependentAgent`** (Phase 5b) — nach einem erfolgreichen Versuch legt die Laufzeit AUTOMATISCH
  ein eigenes Prüf-Item an (`runner::spawn_review_item`): Kind `Review`, hohe Priorität (kommt beim
  nächsten Scheduler-Durchlauf sofort dran, da es keine offene Abhängigkeit hat), Rolle `reviewer`
  (read-only, siehe `agent_framework_rs::roles::builtin_roles`) und — zwingend — selbst
  `verification_policy: None`. Letzteres ist keine Nebensächlichkeit: ein Prüf-Item, das seinerseits
  geprüft werden müsste, wäre ein unendlicher Regress. Das Prüf-Item bekommt außerdem bewusst KEINE
  Abhängigkeit auf das geprüfte Item — Abhängigkeiten sind FinishToStart auf `Completed`
  (`state::ready_items`), das geprüfte Item steht zu diesem Zeitpunkt aber erst auf
  `AwaitingVerification`; eine Abhängigkeit würde das Prüf-Item dauerhaft unbereit machen. Es entsteht
  ohnehin erst, wenn die zu prüfende Arbeit schon vorliegt. Die Beschreibung des Prüf-Items enthält
  die Akzeptanzkriterien des geprüften Items WÖRTLICH sowie die Artefaktpfade des geprüften Versuchs
  (mit dem Hinweis, sie über `read_file` zu lesen) und die ausdrückliche Ansage, dass NICHT der
  Gesprächsverlauf des Autors vorliegt (§26 Phase 6) — der Prüfer soll die Kriterien anhand der
  Artefakte beurteilen, nicht die Arbeit noch einmal machen. Sein Urteil meldet der Prüf-Agent über
  das Tool `work_verdict` (`{approved, reason}`, `reason` PFLICHT auch bei Zustimmung) — registriert
  NUR in einem Prüf-Item (`WorkItem::verifies` gesetzt), dasselbe Fähigkeit-bei-Registrierung-Muster
  wie `work_claim`/`ctx.gateway`. Zustimmung schließt das geprüfte Item ab (`Completed`); Ablehnung
  läuft über denselben Mechanismus wie jeder andere fachliche Fehlschlag
  (`recovery::finish_failed_attempt`, `FailureKind::VerificationFailure`). Ruft ein Prüf-Item
  `work_submit`, OHNE je `work_verdict` gerufen zu haben, bliebe das geprüfte Item sonst für immer in
  `AwaitingVerification` hängen — der Runner erkennt das nach dem Versuch und wertet es als Ablehnung
  mit dem Grund „Prüfer hat kein Urteil abgegeben".
- **`HumanApproval`** — der Runner rührt das Item nach einem erfolgreichen Versuch nicht mehr an; es
  wartet in `AwaitingVerification`, bis `agentkit work approve <item> -p <projekt>` oder
  `agentkit work reject <item> -p <projekt> --reason TEXT` entscheidet. Andere, unabhängige Items
  laufen währenddessen weiter; erst wenn NICHTS anderes mehr vorankommt, hält der Lauf mit
  `CompletionReason::AwaitingVerification` an (CLI-Exit ≠ 0 — der Auftrag ist nicht erledigt) und
  nennt genau die wartenden Items samt Freigabebefehl.
- **`PeerReview`** — right after a successful attempt a second agent reviews the result, as one
  more step of the same attempt (`runner::run_peer_review`); no review item is created. The
  reviewer is a fresh agent with the system prompt of the built-in `reviewer` role. Its brief
  holds the item description, the acceptance criteria word for word, the author's summary and
  the artifact paths of the attempt, but not the author's conversation. It runs as under
  `--dry-run`: every writing tool and the shell are replaced by a no-op, and it gets neither the
  work tools nor the frontend's extra tools (swarm, graph). It works in the attempt's workspace
  (the worktree under Git isolation) with the same step limit as the attempt. Its answer must
  end with exactly one of the lines `VERDICT: APPROVED` or `VERDICT: REJECTED`, and no other line
  may start with `VERDICT:`. The text above the line is the reason. Any other answer, including
  the sentinels for an exhausted step limit or a model error, counts as a rejection: an unclear
  review must not let an unreviewed result through. A rejection goes the same way as a failed
  test command (`FailureKind::VerificationFailure`, the reason appears in the next work
  package). A stop (Ctrl-C) during the review costs no attempt, whatever the reviewer's answer
  was (a stop during a provider retry ends it with the model-error sentinel): the run's stop
  switch decides. The item waits without a verdict, and the next `work run` releases it, like a
  crash during a test command. The artifact paths in the brief point below the attempt's
  artifact directory, so `read_file` reaches them from the workspace (absolute and readable
  under Git isolation). The reviewer's events appear in the trace and under `--steps` as part of
  the attempt, with the source `peer-review`. The executor port runs the reviewer
  (`AgentExecutor::peer_review`); its default refuses, so an executor that cannot start a
  reviewer stops the run instead of passing the item.
- **`Composite(checks)`** — every listed check must pass, in list order; the first rejection
  rejects the attempt and skips the rest. The checks may only be `AutomatedTests` and
  `PeerReview`, at least one, without nesting (`VerificationPolicy::validate`, enforced by
  `state::apply` for every new item). All checks pass → one `VerificationApproved` with
  `by: "composite"` and one line per check as reason; a rejection names the check that rejected
  (`by: "automated_tests"` or `"peer_review"`). A typical combination is tests first, then a peer
  review, so the reviewer only sees results that already pass the tests. A stop between two
  checks keeps the next one from starting. A command in the composite of an item an agent added
  needs the same approval as a single `AutomatedTests` command; refused, the whole verification
  is skipped and noted in the summary.
- **Under Git isolation the verifier sees the item's diff** (issue #305). The code of a
  git-isolated item lives only on its branch until the integration merges it. The verifier
  therefore gets the diff of the item branch against its starting point (the base revision
  with the branches of finished predecessors merged in, so their changes stay out), with a
  `--stat` summary first: the independent review item in its description, because it runs in
  the operator's workspace, where the branch is not checked out; the peer reviewer in its brief,
  next to the worktree it reads. On a retry the diff still starts there: a rejected
  attempt's commit stays on the branch and is merged with it, so the retry's diff shows it too
  (with predecessors the starting point is the parent of the first commit the item branch adds to
  them; a merge of a predecessor does not count as one, any other merge does).
  Git's output is read only up to 32 KiB (`REVIEW_DIFF_MAX_BYTES`, `runner.rs`) and cut at a
  line end; the cut names the `git diff` command for the full diff. The branch is named as
  `refs/heads/<branch>`, so a tag of the same name cannot stand in for it, and diff drivers and
  textconv filters stay off. A `git diff` that fails leaves a note in the brief instead of
  failing the attempt. For `HumanApproval` the waiting note names the same
  `git diff --no-ext-diff --no-textconv <start> refs/heads/<branch>` command. No extra
  worktree is created for this: the diff is text in the brief, so there is nothing to clean up.
  Without Git isolation nothing changes: the verifier reads the shared workspace, which holds
  the changes. The branch of a `GitCommit` artifact is no longer listed among the files the
  independent reviewer should read with `read_file`.
- **Synchronous checks hold the workspace.** Without Git isolation, an item whose test command
  or peer review is running counts as a writer for the scheduler, so no second writing item
  starts and changes the files under the check (`--parallel`).

**Choosing `verification` for `--items`.** The CLI sets the policy when you create the project.
Each entry in the `--items` file can set `verification` to `"none"`, `{"automated_tests": "…"}`,
`"human_approval"`, `"independent_agent"`, `"peer_review"` or `{"composite": [<check>, …]}`, for
example `{"composite": [{"automated_tests": "cargo test"}, "peer_review"]}`. An object that names
more than one form, or an unknown key, is an error. The command
`agentkit work create --verify-command "…"` sets `AutomatedTests` for every entry that omits
`verification`. An explicit `"none"` overrides this default.

The `acceptance_criteria` guide the agent. The runner fails an attempt if the final
`work_submit` reports `"met": false` for any criterion, but it does not check whether the
agent covered every criterion or assessed it correctly. Set `verification` to require
a test command, a peer review, an independent review, human approval or a composite of
a test command and a peer review.

Use `work_claim` to record claims. The runtime attempts promotion automatically after the
item passes verification and completes. With `"verification": "none"`, claims stay in the
working graph. Promotion also requires verified supporting evidence and a writable graph
target. There is no `work_promote` tool.

For follow-up items created at runtime, the agent can set `AutomatedTests` by passing
`verify_command` to `work_add_item`. Otherwise these items receive no automatic checks.
The tool rejects shell syntax such as `&&`, `$(…)` or quotes and programs missing from
`PATH`. It returns a recoverable error so the planner can correct the command when creating
the item. A command proposed by the model requires approval even if it passes these checks
(see the section on approval for model-generated commands above).

Like planning items, review items created by the scheduler do not count as project progress
(`scheduler::decide`, `has_real_progress`). Otherwise a successful review item could cause
the run to report `AllItemsDone` even if the item under review exhausted all attempts
and ended in `Failed`.

### Neuer Zustand `AwaitingVerification`, bewusst KEIN `Verified`

`AwaitingVerification` hat echte Dauer — ein Human-Gate oder ein automatisiertes Prüfkommando kann
Sekunden bis Tage offen bleiben. Ein `Verified`-Zwischenzustand hätte dagegen keine eigene Dauer:
die Prüfung schlägt entweder fehl (zurück nach `Pending`, ein neuer Versuch) oder das Item ist
fertig (`Completed`) — genau dieselbe Linie wie beim bereits entfernten `Claimed` zwischen `Pending`
und `Running` (siehe oben).

Die Übergangsmatrix bekommt `Running → AwaitingVerification` sowie `AwaitingVerification →
{Completed, Pending, Canceled}` — plus, über die vier im Konzept genannten Pfeile hinaus, bewusst
auch `AwaitingVerification → Failed`: eine ABGELEHNTE Prüfung ist fachlich derselbe
„Fehlschlag"-Mechanismus wie ein regulärer `WorkItemFailed` (`recovery::finish_failed_attempt`
entscheidet einheitlich, ob noch ein Versuch übrig ist — CLI `reject` und der Runner-Pfad für
`AutomatedTests` teilen sich denselben Code, statt die Entscheidung zweimal zu pflegen).

Ein Item in `AwaitingVerification` ist weder `ready` noch terminal: `state::ready_items` lässt es
aus (es ist nicht `Pending`), `state::is_run_complete` ebenso (es steht nicht in der
Terminal-Liste) — beide Funktionen brauchten dafür keine Änderung, die Eigenschaft ergibt sich
allein daraus, dass der neue Zustand in keiner der beiden Aufzählungen auftaucht. `scheduler::decide`
bekommt dagegen eine neue `Decision::AwaitingVerification(Vec<WorkItemId>)`: läuft nichts mehr und
ist nichts endgültig blockiert, aber mindestens ein offenes Item steckt in `AwaitingVerification`,
ist der Lauf weder `Done` noch `Blocked` — er wartet.

### Lease bleibt bewusst stehen

Anders als `WorkItemCompleted`/`WorkItemFailed`/`WorkItemReleased` entfernt
`WorkItemSubmittedForVerification` das Lease NICHT: solange ein Item wartet, ist das Lease der Weg,
den zugehörigen Versuch wiederzufinden (CLI `approve`/`reject`, der Recovery-Lückenschluss unten).
Damit ein tagelang legitim wartendes `HumanApproval`-Gate nie durch einen Zeitablauf zerstört wird,
schließt `recovery::recover_matching` Leases von `AwaitingVerification`-Items STRUKTURELL aus —
unabhängig von `expires_at_ms`, auch beim großzügigen `recover_all`, das sonst jedes Lease freigibt.

### Absturz-Lücken, die Recovery schließt

Derselbe Grundsatz wie überall in diesem Crate — Recovery VOLLENDET halb geschriebene Übergänge,
statt sie zu verwerfen — gilt auch für die Verifikation:

1. **Zwischen `WorkItemSubmittedForVerification` und dem Prüfergebnis.** Bei `AutomatedTests` löst
   die Prüfung SYNCHRON im selben Versuch auf — ein Item darf diesen Zustand über einen Neustart
   hinweg also nie mit `verification == None` erreichen. Taucht das doch auf, ist das die Spur
   eines Absturzes oder eines Stopps (Ctrl-C) mitten in der Prüfung: kein fachlicher Fehlschlag, also Freigabe nach
   `Pending` ohne `attempt_count`-Erhöhung (derselbe Grundsatz wie bei jedem anderen unterbrochenen
   Versuch). Bei `HumanApproval` ist `verification == None` dagegen der NORMALE, legitim wartende
   Fall — Recovery fasst ihn nicht an. Dasselbe gilt für `IndependentAgent`, solange ein Prüf-Item
   mit `verifies` auf dieses Item noch ein Urteil abgeben kann — es läuft gerade, oder der Scheduler
   würde es einplanen (`state::ready_items`, also `Pending` mit verbleibenden Versuchen): das Urteil
   kommt, sobald das Prüf-Item läuft; eine Freigabe würde den erfolgreichen Versuch verwerfen und
   beim nächsten Versuch ein weiteres Prüf-Item anlegen (#144). Gibt es kein solches Prüf-Item —
   Absturz vor dem Anlegen, Prüf-Item endgültig gescheitert, ohne Urteil beendet oder mit schon
   beim Anlegen erschöpften Versuchen (Budget `--max-attempts 0`) —, käme nie ein Urteil; dann gibt
   Recovery das Item wie bei `AutomatedTests` für einen neuen Versuch frei.
2. **Zwischen `VerificationApproved`/`VerificationRejected` und dem folgenden
   `WorkItemCompleted`/`WorkItemFailed`.** Recovery holt den fehlenden zweiten Schritt nach — ein
   genehmigter Versuch wird `Completed`, ein abgelehnter durchläuft
   `recovery::finish_failed_attempt`, genau wie ein regulärer (nicht abgestürzter) Fehlschlag.
3. **Zwischen `WorkItemCompleted` und `ClaimsPromoted` (Phase 5b).** Die Promotion war noch nicht
   einmal versucht — oder ein vorheriger Versuch ist am Gateway gescheitert (journalt bei einem
   Fehlschlag bewusst nichts, siehe oben). `recover_pending_promotions` erkennt das rein am Item
   (`Completed`, Policy `!= None`, `claims_promoted == false`), unabhängig von jedem Lease, und
   versucht die Promotion erneut. Bewusst eine EIGENE Funktion, nicht in `recover_all`
   verdrahtet: es bräuchte sonst ein `GraphGateway`-Argument, das seine bestehenden,
   graph-unabhängigen Aufrufer nicht betrifft — `agentkit work run`/`resume` ruft sie direkt NACH
   `recover_all` auf, nur wenn ein Graph angebunden ist.

### Promotion verifizierter Claims (§11, Phase 5b)

Ein Item, das eine ECHTE Verifikation durchlaufen hat (`verification_policy != None`, gleich
welche), promotet nach seinem `Completed` die Claim-IDs ALLER seiner Versuche in den Canonical
Graph — über `GraphGateway::promote(&self, claim_ids: &[String]) -> Result<usize, String>` und den
gemeinsamen Kern `graph::promote_after_completion`. Mit `VerificationPolicy::None` gab es nie eine
Prüfung, die eine Promotion rechtfertigt — dort promotet die Laufzeit strukturell NICHTS. Erfolg
journalt `WorkEvent::ClaimsPromoted` und setzt `WorkItem::claims_promoted`; ein Fehlschlag journalt
bewusst NICHTS (dieselbe Haltung wie beim Graph-Schreiben der Konsolidierung in `agentkit_graph`: ein nicht
erreichbarer oder nicht schreibbarer Graph — z. B. `--graph-readonly` — darf bereits abgeschlossene
Arbeit nicht entwerten) und erscheint stattdessen als Warnung (`WorkProgress::Note` im Runner, eine
stderr-Zeile in der CLI). Drei Aufrufer: der Runner selbst (`AutomatedTests`, `IndependentAgent` über
`work_verdict`), `agentkit work approve` (`HumanApproval`) und
`recovery::recover_pending_promotions` — letzteres schließt zwei weitere Absturzlücken, siehe unten.
Der Adapter in `agentkit_app/src/work_graph.rs` setzt `promote` über
`agentkit_graph::GraphWriteCommand::PromoteClaim` um; ohne Promotionsziel (`--graph-readonly`) ist
das ein sofortiger, weicher Fehlschlag, kein Absturz. `ClaimsPromoted` heißt
„Promotionsschritt abgeschlossen", nicht „alle kanonisch": liefert `promote` weniger als die Zahl
der IDs (der Adapter lässt unbelegte Aussagen vorläufig), wird trotzdem journalt — ein neuer
Versuch brächte kein anderes Urteil — und die Laufzeit meldet „k von n Aussage(n) nicht promotet"
auf demselben Weg wie eine Warnung.

### Plan freigeben: `work run --mode plan`

Derselbe Modus PLAN wie beim Einzelagenten (`agentkit --mode plan`), übertragen auf die
Zerlegung: das Planungs-Item entsteht mit `HumanApproval` (`ensure_reviewed_plan_item`), und
`scheduler::decide` startet kein Folge-Item, solange es auf Freigabe wartet. Ohne diesen Halt
liefen die angelegten Items sofort los — sie hängen nicht vom Planungs-Item ab. Der Lauf endet
mit `awaiting_verification` und zeigt den Plan: die angelegten Items mit Abhängigkeiten und
Akzeptanzkriterien.

The gate holds every item an agent created (`work_add_item`) until the planning item is
`Completed`, i.e. approved, not only while it waits: a planning attempt that creates items and
then fails must not leave them to run on a plan nobody approved. If the planning item fails for
good, those items stay held and the run ends blocked; `work retry` on the planning item lets it
plan again.

In every mode the next attempt of a planning item starts from scratch: before it runs, the items
that its earlier attempts added and that never ran are canceled (`WorkEvent::PlanDiscarded`), with a
note that names them. The planner is a new agent that does not know them, so the run would otherwise
carry out both plans. This also covers an attempt that was interrupted or whose process died. Items
that the operator added stay. Until the planning item is `Completed`, its items do not run, whatever
their priority. If it fails for good, the run ends blocked and `work retry` lets it plan again.

```bash
agentkit work run mein-vorhaben --mode plan       # zerlegt, zeigt den Plan, hält an
agentkit work approve W-1 -p mein-vorhaben        # freigeben …
agentkit work reject W-1 -p mein-vorhaben --reason "erst die Tests"   # … oder neu zerlegen lassen
agentkit work run mein-vorhaben                   # weiter
```

Ein `reject` verwirft die Items, die die Zerlegung angelegt hat (`Pending` → `Canceled`), als
Kaskade in `state::apply` an `VerificationRejected`. Es gibt also kein neues Ereignis, genau wie
der Laufabbruch an `RunCanceled` kaskadiert. Der nächste Planungsversuch bekommt die Begründung
über `previous_failures` und zerlegt neu. `--mode plan` wirkt nur beim ersten Lauf: die Policy
des Planungs-Items steht dann im Journal. `work run --strategy planning` lehnt die CLI ab, weil
ein Item, das nur plant, nie zu `work_submit` käme.

### `PeerReview` and `Composite`: synchronous on purpose

§10 of the concept also names `PeerReview` and `Composite(Vec<…>)`. Both were left out at first
(Guidelines §4, YAGNI), because no use needed them. The combination "tests plus review" for code
changes (§10's own example) is that use: with `AutomatedTests` and a review in place, a composite
is the only way to require both on one item.

- **`PeerReview` runs inside the attempt.** `IndependentAgent` already covers the review as its own
  work item, with its own lease, attempts and `work_verdict` tool. A peer review is the lighter
  form: one more agent call right after the attempt, like a test command. That keeps its crash
  handling the same as for `AutomatedTests` (an item that waits on a synchronous check after a
  restart is released without counting) and needs no new event and no new tool.
- **Strict verdict, fail closed.** The verdict is read from the reviewer's answer, not from a tool
  call, so the format is fixed and anything else rejects. A wrongly formatted approval costs one
  attempt; an accepted ambiguous answer would complete unreviewed work.
- **A composite holds only synchronous checks.** A gate (`HumanApproval`, `IndependentAgent`) in a
  composite would wait outside the attempt once the synchronous checks passed. The journal records
  no approval per check (recovery completes every approved attempt, so a per-check approval would
  complete a composite whose later checks never ran), so after a restart it could not tell "checks
  passed, waiting on the gate" from "crashed during the checks". Allowing that would need a new
  journal event per passed check; without a concrete use for it, the rule stays narrow and
  `validate` rejects gates in a composite.

## Schwarm-Anbindung (Phase 6)

Ein Work Item kann statt von einem einzelnen Agenten von einem kurzlebigen Schwarm bearbeitet
werden (§13 des Konzepts): „Der Schwarm bearbeitet eine begrenzte Arbeitsphase. `agentkit-work`
verwaltet das gesamte langfristige Vorhaben." Dafür trägt jedes `WorkItem` ein Feld

```rust
pub enum ExecutorKind {
    SingleAgent,
    Swarm { template: String },
}
```

mit `#[serde(default)]` (Default `SingleAgent`), damit ein Journal aus der Zeit vor Phase 6 weiter
lesbar bleibt.

**Auch hier: Port statt Dependency.** Dieses Crate importiert `agentkit_swarm` weiterhin NICHT
(CLAUDE.md, Einbahnrichtung) — der Kniff ist, dass der nötige Port schon existiert:
[`AgentExecutor`](src/executor.rs). Der Runner (`runner::run_attempt`) ruft ihn unverändert als
`&dyn AgentExecutor` auf und weiß nicht, ob dahinter ein einzelner Agent oder ein ganzer Schwarm
steckt — an `run_to_completion`/`run_attempt` ändert sich für Phase 6 nichts. Wer den Executor
tatsächlich baut, entscheidet `agentkit_app` (das einzige Crate, das sowohl `agentkit_work` als
auch `agentkit_swarm` kennt, §25): `SwarmWorkExecutor` (`agentkit_app/src/work_swarm.rs`) baut PRO
VERSUCH einen frischen Schwarm aus einer Vorlage und übersetzt das `SwarmResult` in die
Executor-Antwort; `DispatchingExecutor` wählt anhand von `pkg.item.executor` zwischen ihm und dem
gewöhnlichen `CodingAgentExecutor`. Die Naht dorthin ist `WorkCliDeps::build_executor`
(`cli.rs`) — eine optionale Closure, die `cmd_run`s Einzelagenten-Executor in den tatsächlich
benutzten überführt; `None` (z. B. in den Tests dieses Crates) lässt `cmd_run` exakt wie vor
Phase 6 laufen.

**Kein Tool-Argument dafür.** `work_add_item` (das Tool des ausführenden Agenten) bekommt KEIN
`executor`-Feld — welche Vorlagen es überhaupt gibt, weiß nur das Frontend, dieses Crate validiert
den Vorlagennamen nicht einmal. Ein Modell, das sich selbst einen Schwarm verordnen könnte, wäre
genau die Eskalation, die diese Laufzeit deterministisch halten soll (§31: „Deterministische
Runtime, agentische Problemlösung"). Ein zur Laufzeit erzeugtes Folge-Item bekommt deshalb immer
`SingleAgent` — der Executor wird ausschließlich vom OPERATOR gesetzt: über `--items`
(Feld `executor`: `"single_agent"` oder `{"swarm": "<vorlage>"}`) bzw. eine künftige CLI-Option.

**Die Vorlagen selbst liegen im Frontend, nicht hier.** Ob es die Vorlage `"review"` oder
`"architecture"` gibt, zwei Mitglieder oder vier, mesh oder Kette — das alles ist eine Entscheidung
von `agentkit_app::work_swarm`, nicht von `agentkit_work`. Genau wie beim Graph-Gateway
(„agentkit_work kennt seine Geschwister nicht") bliebe dieses Crate sonst an die Existenz und
Namensgebung von `agentkit_swarm`-Konzepten gekettet. Ein unbekannter Vorlagenname ist deshalb ein
Fehler des KOMPONIERENDEN Executors (`SwarmWorkExecutor`), nicht dieses Crates.

**Ehrliche Degradation statt Abbruch.** Ist kein Schwarm verfügbar (praktisch: `--no-swarm` des
Frontends), lässt `DispatchingExecutor` ein `Swarm`-Item NICHT scheitern — es läuft mit dem
Einzelagenten weiter und meldet die Degradation über die vorhandene `on_event`-Naht: der Runner
reicht jedes `AgentEvent` unverändert als `WorkProgress::Agent` an den Aufrufer weiter
(`runner::run_attempt`), unabhängig von der CLI-Anzeigeoption `--steps` — dieselbe Naht, über die
auch Schritte/Tool-Aufrufe für die Lease-Verlängerung gezählt werden. `agentkit_work` musste dafür
NICHTS Neues anbieten; das ist der Sinn von „sorge nur dafür, dass die Note-Naht dafür reicht".

**Verhaltenskontrakte des Kerns wiederverwendet, nicht neu erfunden.** `SwarmWorkExecutor`
übersetzt `CompletionReason::Consensus` in den Vorschlagstext (plus Zustimmungszahl) als
Versuchsergebnis, ein erreichtes Nachrichten-/Laufzeitlimit in den Sentinel `"(max_steps
erreicht)"` und einen Abbruch in `"(abgebrochen)"` — dieselben Sentinel-Strings, die
`CodingAgentExecutor`/`runner::run_attempt` schon für den Einzelagenten kennen (§ „Verhaltenskontrakte
sind API" in `CODING_GUIDELINES.md`). Kein zweiter Klassifikationspfad für „das Item ist am Limit
gescheitert" oder „wurde abgebrochen".

**Die Laufzeitgrenze kommt aus dem Budget des Vorhabens, nicht aus einer festen Konstanten**
(Befund 2 der Handprobe, §17/§28). `SwarmWorkExecutor` baute den Schwarm zuvor immer mit
`agentkit_swarm::dynamic::SwarmLimits::default().max_runtime_s` (900s) — einem Wert, der für den
GANZ ANDEREN Anwendungsfall des dynamischen `swarm`-Tools gedacht ist und das Budget des Vorhabens
(`WorkBudget::max_wall_time_secs`) vollständig ignorierte: ein einzelnes Schwarm-Item konnte damit
einen Lauf mit einem viel knapperen Budget klaglos überziehen. Ist `max_wall_time_secs` gesetzt,
trägt `AgentWorkPackage::remaining_wall_secs` jetzt die verbleibende RESTLAUFZEIT des Laufs (der
Runner setzt es aus `WorkRun::started_at_ms`/`WorkBudget`, bevor er den Executor ruft) — bewusst die
Restzeit, nicht das volle Budget, sonst könnte ein einzelnes Item es allein aufbrauchen. Das
Arbeitspaket ist dafür die passende Naht: `agentkit_work` muss `agentkit_swarm` dazu nicht
kennenlernen (CLAUDE.md, Einbahnrichtung), derselbe Mechanismus, über den auch der Wissensgraph-
Recall den Executor erreicht. Ohne Wall-Time-Budget gilt eine dokumentierte Obergrenze
(`SWARM_ITEM_FALLBACK_MAX_RUNTIME_SECS = 900s` in `agentkit_app::work_swarm`, dieselbe
Größenordnung wie `SwarmLimits::default()`, aber eine eigene, unabhängig begründete Konstante für
diesen Anwendungsfall) — ein Schwarm-Item soll auch OHNE jedes Budget nie unbegrenzt laufen. MIT
einem Budget ist die Grenze bewusst NICHT auf 900s gedeckelt (Befund des Code-Reviews: ein Deckel
`min(Restzeit, 900s)` hätte einem großzügig konfigurierten Lauf denselben Fehler wieder
eingebaut, den diese Korrektur beheben soll) — dann bestimmt allein die vom BEDIENER gewählte
`max_wall_time_secs` die Obergrenze, so groß wie er sie selbst gewählt hat; die 900s-Konstante
gilt nur, wenn er GAR keine Wahl getroffen hat.

When that limit runs out, the swarm reports `CompletionReason::MaxRuntimeReached`, which, like
`MessageLimitReached`, maps to the sentinel `"(max_steps erreicht)"`: a time limit counts as a limit,
not as a crash. Without a wall-time budget this uses up one of the `max_attempts`. With one, the time
of the run is up as well, the runner has set the stop switch (see "Wall-time budget" under the
parallel workers), and the attempt counts as interrupted.

**The rest of the token and model-call budget limits a swarm as well.** `SwarmWorkExecutor` passes
what is left of `max_tokens` and `max_model_calls` (`WorkState::remaining_usage`, read from the
store when the attempt starts) to the swarm, which stops its members once it is used up instead of
only after the attempt. It can end above the limit by the calls in flight and by those that start and
finish between two checks of its monitor (every 100 ms). A proposal that has its quorum or a result a
member has already submitted is kept. Otherwise the attempt ends like one at its step limit and uses
up one of the `max_attempts`; the swarm's own result in the trace names the usage limit. If the rest
is already 0, because a parallel attempt used it up after the claim, no member begins a turn, and the
item is released without counting the attempt. With `--parallel N` the usage of attempts still
running is not subtracted, because it is journaled only when they end.

**A limit of a single swarm waits for a pending shell approval.** The limit stops the members, but an
unanswered approval prompt ends only with an answer or when the run itself is stopped (Ctrl-C,
`work pause`, `work cancel`, the wall-time budget). An unattended run therefore needs `-y`, an allow
list that covers its commands, or a wall-time budget.

## Git-Isolation (Phase 7)

Under `--git-isolation` every writing work item gets its own Git branch and its own Git worktree, in
which its agent works (§19 of the concept). A successful attempt commits to the item branch, and a
failed one is rolled back to its starting commit. If the commit itself fails, for example because a
hook rejects it, the changes stay in the worktree for the next attempt. At the end a deterministic
integration step merges the branches of all completed items into the base branch. The operator's
working tree is not touched before that integration.

**Worktree statt Branchwechsel.** Die erste Fassung dieser Phase wechselte den Branch im EINEN
Arbeitsbaum und wieder zurück — das reichte, solange es genau einen Worker gab, ließ aber nie zwei
Schreiber gleichzeitig zu. Seit den parallelen Workern (Abschnitt unten) arbeitet jedes Item in
`<projektverzeichnis>/worktrees/<item-id>` (`runner::GitAttemptCtx`, `git::ensure_worktree`). Das
gilt bewusst auch mit einem einzigen Worker: zwei Isolationsmechanismen nebeneinander wären
doppelter Code und doppelte Tests für dasselbe Ergebnis. Die Branch-Namen sind dieselben geblieben,
ein älteres Vorhaben setzt nahtlos fort.

Der Grund, aus dem Worktrees zunächst zurückgestellt waren, ist damit gelöst: **die Artefakte der
Vorgänger liegen außerhalb des Worktrees**, und `read_file` ist auf den Workspace eingehegt. Der
Runner gibt dem Item-Agenten deshalb das Artefaktverzeichnis als nur lesbare Wurzel mit
(`AgentWorkPackage::read_roots` → `CodingTools::with_read_roots`) und nennt die Pfade der
Vorgänger-Artefakte im Arbeitspaket absolut.

### Zuschnitt

`WorkProject` bekommt ein Feld `git_isolation: bool` (`#[serde(default)]`, Default `false`) —
gesetzt über `agentkit work create --git-isolation`, nie nachträglich änderbar. Aus ist der
Default: ein Vorhaben, das nicht in einem Git-Repository liegt, darf davon nichts merken. `create`
prüft `git rev-parse --is-inside-work-tree` und lehnt sonst sofort ab (kein Verzeichnis entsteht),
`run`/`resume` prüfen dieselbe Bedingung noch einmal (`WorkProject::workspace` kann sich zwischen
Anlage und Lauf ändert haben) — beide Male mit einer klaren deutschen Meldung statt eines
kryptischen Git-Fehlers mitten im ersten Versuch.

Ist Isolation an, gilt für jedes Item, dessen Art NICHT rein lesend ist —
[`WorkItemKind::writes_workspace`](src/model.rs) schließt `Review` (bewertet nur) und `Planning`
(zerlegt nur) aus, dazu `Integration` selbst (siehe unten: es MERGT, statt etwas zu produzieren,
das seinerseits gemergt werden müsste). Alle anderen Arten (`Discovery`, `Analysis`,
`Implementation`, `Test`, `Documentation`) gelten als schreibend, auch wenn nicht jede von ihnen
tatsächlich Dateien ändert — die Entscheidung fällt an der Art, nicht am beobachteten Verhalten,
damit sie deterministisch und ohne Sonderfälle bleibt.

**Beim Start des Laufs und vor der Integration** (`runner::ensure_integration_target_ready`) muss
der Arbeitsbaum des Bedieners die Integration aufnehmen können — sonst ein harter, deutscher Fehler,
der den Lauf abbricht. Das ist ein Konfigurations-/Bedienungsfehler, kein fachlicher, und wird
deshalb nicht wie ein gescheiterter Versuch behandelt (kein Retry, kein `attempt_count`-Verbrauch):

- **Der Arbeitsbaum ist nicht sauber** (`git status --porcelain` nicht leer). Uncommittete
  Änderungen sähe kein Agent — ein Worktree startet auf einem Commit —, und der Merge am Ende
  könnte an ihnen scheitern. Geprüft wird beim Start, damit das nicht erst nach Stunden bei der
  Integration auffällt, und unmittelbar vor dem Merge noch einmal (der Bediener darf während des
  Laufs im eigenen Arbeitsbaum weiterarbeiten, muss ihn bis zur Integration aber committen). Die
  zweite Prüfung liegt VOR dem Anlegen des Integrations-Items: scheitert sie, versucht ein
  `resume` die Integration erneut.
- **Changes elsewhere in the repository that block the merge**, when the workspace is a subdirectory.
  `git merge` refuses over any staged change, and over an unstaged one in a file the item branches
  change too. The error names the files. Other unstaged changes beside the workspace are allowed.
- **Ein losgelöster HEAD.** Ohne ausgecheckten Branch gibt es nichts, wohinein die Integration
  mergen könnte. `create --git-isolation` lehnt das schon beim Anlegen ab.

Entfallen ist die frühere Prüfung „keine uncommittete Änderung im Repository AUSSERHALB des
Workspace": sie schützte davor, dass der Rollback eines Fehlversuchs (`git reset --hard`) fremde
Arbeit nebenan löscht. Der Rollback trifft jetzt nur noch den Worktree des Items.

**Die eigene Buchführung der Laufzeit (`.agentkit/`, siehe „Ablage" oben) ist von dieser Prüfung
UND vom Commit ausgenommen — bewusst, nicht nur beim Staging.** `agentkit work create` legt
`work.jsonl` schon VOR dem ersten Versuch im Workspace an, also innerhalb desselben Arbeitsbaums,
den die Sauberkeitsprüfung betrachtet — und dort liegen auch die Worktrees der Items. Ohne Ausnahme
wäre der Arbeitsbaum nie sauber, sobald ein Vorhaben existiert, und `--git-isolation` wäre ohne ein
vom Bediener selbst gepflegtes `.gitignore` für `.agentkit/` unbenutzbar — schon der Start schlüge
mit „Arbeitsbaum nicht sauber" fehl. `git::is_clean` und `git::commit_all` schließen `.agentkit` deshalb über dieselbe
Pathspec-Ausschlussregel aus (`git status`/`git add` mit `":(exclude).agentkit"`), nicht per
Nachfilterung der Textausgabe — das ist der Mechanismus, den `git status --porcelain` selbst dafür
anbietet, robuster als ein String-Filter auf die Statuszeilen. Ein Item-Commit enthält dadurch NUR
die fachliche Änderung, nie das Journal, das sie beschreibt — sonst würde jeder Commit um den
kompletten Laufzeitzustand wachsen, und zwei Item-Branches, die beide `work.jsonl` ändern, hätten
bei JEDEM Merge einen garantierten Konflikt im Journal.

**Before an attempt** (`runner::GitAttemptCtx::prepare`) the item's worktree is created on the branch
`work/<project-id>/<item-id>` (first attempt) or reused (retry, or continuing after a stop or a
crash). Uncommitted leftovers are discarded, except after a `CommitFailure` (see "A journaled
success implies the commit" below); the last commit of the branch stays. The agent works in the
worktree. If the project's workspace is a subdirectory of the repository, it works in the same
subdirectory of the worktree. The commit and the rollback of an attempt still cover the whole
worktree: a change that a command makes above the workspace, such as an updated lock file in the
root of a monorepo, belongs to the item. Without dependencies the first attempt starts at
`WorkRun::base_revision` (recorded with `git rev-parse HEAD` at `create`).

**Ein abhängiges Item startet auf dem Stand seiner Vorgänger** (Issue #79). Vorher startete JEDER
Item-Branch auf `base_revision`; ein Item „Tests für W-2" sah den Code von W-2 nicht, weil der bis
zur Integration nur auf dessen Branch lag — es baute ihn nach, und die Integration endete im
Konflikt. Jetzt mergt `prepare` die Branches der abgeschlossenen, git-isolierten Abhängigkeiten
in den Item-Branch, in Reihenfolge der Item-ID und mit Vorspulen (`git::merge_fast_forward`):

- Mit genau EINEM Vorgänger steht der Branch danach exakt auf dessen Stand, ohne eigenen
  Merge-Commit. Mit mehreren entsteht je weiterem Vorgänger ein Merge-Commit der Laufzeit.
- Transitiv braucht es keine eigene Suche: der Branch von B enthält A bereits. Durch eine nicht
  isolierte Abhängigkeit (`Review`, `Planning` — sie hat keinen Branch) wird hindurchgegriffen auf
  DEREN Abhängigkeiten.
- The merges run on every attempt in the same way and are no-ops from the second one on, so
  nothing about them is stored in the journal. Open items of an older project get their
  predecessors on their next attempt.
- **Widersprechen sich die Vorgänger** (Merge-Konflikt), bricht `prepare` den Merge ab
  (`git merge --abort`), wechselt zurück auf den Ausgangsbranch und lässt den Versuch scheitern,
  BEVOR ein Agent läuft: `FailureKind::MergeConflict` mit den betroffenen Dateien — derselbe
  Ausgang wie beim Integrations-Item, über denselben Mechanismus wie jeder fachliche Fehlschlag
  (`recovery::finish_failed_attempt`). Der Konflikt ist deterministisch, die verbleibenden
  Versuche scheitern also sofort ebenso; danach ist das Item `Failed`, alles davon Abhängige
  endgültig blockiert, und die Integration scheitert am selben Konflikt — der Lauf endet
  `Blocked`.
- Die Integration bleibt unverändert: sie mergt weiter alle abgeschlossenen Item-Branches in
  Erzeugungsreihenfolge. Ein Branch, der schon in einem Nachfolger steckt, kommt dabei zuerst
  dran; der Nachfolger bringt danach nur noch seine eigenen Commits mit.
- Eine automatisierte Prüfung (`AutomatedTests`) läuft wie bisher auf dem Item-Branch und sieht
  damit jetzt auch die Vorgänger.

**A retry starts at the tip of the item branch**, with and without dependencies alike. The commit of
an attempt that was rejected in its verification stays there, so the next attempt continues on that
work and corrects it. The tip at the start of an attempt, after the predecessor merges, is also its
rollback point (`ActiveGitAttempt::rollback_point`): a failed or interrupted attempt loses its own
changes and its own commits, never the commit of an earlier attempt. Only the changes of an attempt
that failed at its commit (`CommitFailure`) stay in the worktree for the next one.

**After a SUCCESSFUL attempt** (`runner::record_success`) everything except `.agentkit` is staged
and committed (`git::commit_all`), before any verification policy: the commit belongs to the
attempt itself, whatever a later check decides. `.agentkit` is explicitly excluded from staging and
from `git clean`, because it holds the runtime's own open journal; a commit or a `clean` that
touched it would pull the data from under the running process. The commit is recorded as an
artifact of the kind `ArtifactKind::GitCommit`. Its `rel_path` holds no file path, since no file
belongs to it, but the name of the item branch; the commit ID is in `WorkArtifact::commit_id`.
`AgentWorkPackage::build` leaves `GitCommit` artifacts out of the predecessor artifacts, which are
announced as files to read with `read_file`. There is no separate `WorkEvent` for the display (code
review finding 1): it would do nothing in `state::apply` and only repeat the artifact. The readable
line in `agentkit work events` comes from the display code instead (`cli::journal_entry_kind`
recognizes `artifact_created` with `kind == "git_commit"` and names commit and branch). If the
attempt changed nothing (`git diff --cached --quiet` finds nothing after staging), there is no
commit. That is no error, because an analysis often changes no files; it is reported as a
`WorkProgress::Note`.

**A journaled success implies the commit.** The runtime commits first, journals the `GitCommit`
artifact next and `AttemptFinished` with `succeeded` last. If the work does not reach the item
branch (a rejecting pre-commit hook, a signing problem, an agent that left the item branch), the
attempt is journaled as failed with the reason (`FailureKind::CommitFailure`), it counts against
`max_attempts`, and the run stops with that error: the cause usually needs the operator. The
coordinator stops the run before it releases the item, so a free worker does not start the next
attempt. The changes stay uncommitted in the item's worktree, and the next attempt continues on
them instead of starting clean. They are kept for that one attempt: if it fails or is interrupted
before its own commit, the rollback discards them. An attempt that delivers nothing but
leaves them exactly as it found them does not use them up: they stay for the attempt after it. That
covers a stop, a used-up budget, an executor error, a conflict between predecessors and a crash.
The runtime compares a fingerprint of the worktree (branch, commit and the tree of all files a
commit would record), taken before the agent starts. If the worktree is not on the item branch, the
next attempt creates it anew; the error names the worktree, so that its content can be saved first.

One check decides whether the work of an attempt is on the item branch (`delivery::check`), and
every path that submits or completes an item under Git isolation uses it: the runner after the
commit and again after the synchronous checks, the recovery for every verification policy, also for
an attempt that is already approved, `work approve`, and the `work_verdict` of an independent
review. A journaled commit must exist and be in the item branch. Without a journaled commit the
worktree must be on the item branch with nothing left to commit; for an item that waits for
`HumanApproval` or `IndependentAgent` the worktree may be gone. The runner also requires that the
synchronous checks leave every commit on the item branch that was there before them. This includes
the commits of earlier attempts, so a retry that changes nothing itself is not completed without
them. A check that rejects, is stopped or cannot run is held to the same rule: a lost commit stops
the run with its ID instead of starting a retry on the shortened branch. The check has three results:

- **The work is there:** the item continues.
- **The work is missing**, for example with a journal of an older version that recorded the success
  before the commit: the item is not completed. The recovery and `work_verdict` correct the attempt
  to `CommitFailure` and release the item. This never counts as an attempt, and `run`/`resume` print
  the reason and where the changes are. `work approve` refuses and leaves the release to the next
  `work run`.
- **Git fails:** the error is reported and nothing is completed or released.

An author item released this way can still have an open review item for the old attempt. That
review gives no verdict on a later attempt (`runner::reviews_other_attempt`; its brief names the
attempt it was made for). A process that dies between the commit and its journal entry leaves an
interrupted attempt; its commit stays on the branch and is part of the next attempt's diff.

**After a FAILED or interrupted attempt** (`record_failure`/`record_interrupted`) its changes are
discarded (`git reset --hard <rollback point>` + `git clean -fd -e .agentkit -- :/`), so that it does not
poison the next one. The diagnosis is in the journal (`FailureInfo` of the attempt) and in the
artifacts already stored, not in the working tree. The one exception is the `CommitFailure` above:
its changes are finished work and stay for the next attempt.

**After an attempt**, the runtime removes the worktree and its build directory with
`git worktree remove --force`. After an interruption or a failure with retries left, it
keeps the worktree so the next attempt can clean and reuse it. The branch stays available
for integration and inspection until you run `agentkit work cleanup`.

**Ein hart beendeter Prozess** (SIGKILL, Stromausfall, Absturz — in der Praxis auch das zweite,
ERZWUNGENE Ctrl-C dieses Programms) lässt die Worktrees der gerade laufenden Items liegen. Das ist
unkritisch: der Arbeitsbaum des Bedieners ist davon nicht berührt, die Lease-Recovery gibt die
Items beim nächsten `run`/`resume` frei, und ihr nächster Versuch übernimmt den Worktree und
verwirft die uncommitteten Reste. Wurde ein Worktree-Verzeichnis von Hand gelöscht, räumt
`git worktree prune` die Verwaltung auf, bevor es neu angelegt wird.

`recovery::recover_git_branch` und der Hinweis `git_stray_branch_note` in `status`/`watch` sind
geblieben, obwohl dieser Zustand im laufenden Betrieb nicht mehr entsteht: sie holen den
Arbeitsbaum des Bedieners von einem Item-Branch zurück auf den Ausgangsbranch
(`WorkRun::base_branch`). Dorthin gerät er nur noch von Hand — oder als Hinterlassenschaft eines
Laufs, der vor der Umstellung auf Worktrees hart abgebrochen ist. Ein solches älteres Vorhaben wäre
ohne die Rückholung nicht fortsetzbar: sein Item-Branch gälte Git als „schon ausgecheckt", und der
Worktree ließe sich nicht anlegen.

### Das Integrations-Item

Sind alle Items eines Laufs terminal und ist Isolation an, legt die Laufzeit — falls noch nicht
geschehen — ein abschließendes Integrations-Item an: eine neue Variante `WorkItemKind::Integration`.
Das ist KEIN Agenten-Item: ein Merge ist Mechanik, keine fachliche Entscheidung (§31
„Deterministische Runtime, agentische Problemlösung"), die Laufzeit führt es SELBST und
SOFORT aus (`runner::run_integration_item`), ohne je einen `AgentExecutor` zu rufen. Eingehängt
NICHT über die Executor-Naht (die ist für Agenten-/Schwarmversuche gedacht, die ein
`AgentWorkPackage` bekommen und Tools aufrufen — ein deterministischer Merge braucht beides
nicht und hätte über diese Naht nur einen Fake-Agenten vorgetäuscht), sondern direkt im Runner:
`run_to_completion` ruft die Funktion GENAU dann, wenn `scheduler::decide` als Nächstes
`Decision::Done` melden würde — also alle anderen Items terminal sind. Claim, Merge-Ausführung
und Abschluss laufen trotzdem über dieselben `WorkEvent`s wie ein normaler Versuch
(`WorkItemClaimed`, `AttemptFinished`, `WorkItemCompleted`/`WorkItemFailed`), nur mit der
Laufzeit selbst als Agent (`RUNTIME_AGENT_ID = "runtime"`, dieselbe Idee wie
`AUTOMATED_TESTS_BY`/`HUMAN_BY`) — damit `agentkit work items`/`events` es genauso anzeigen wie
jedes andere Item. Gemergt werden die Branches aller erfolgreich abgeschlossenen, schreibenden
Items, in Erzeugungsreihenfolge (`seq`), mit `git merge --no-ff` in den Ausgangsbranch. Zielbranch
und gemergte Item-IDs stehen in der `summary` des `AttemptFinished` dieses Versuchs — ein eigenes
`WorkEvent::IntegrationMerged` dafür gab es früher, war aber ebenfalls ein No-op in `state::apply`
(derselbe Befund 2 wie bei `GitCommitted` oben): der Statusübergang läuft ohnehin über das normale
`WorkItemCompleted`, und eine zweite, sonst ungenutzte `summary` wäre reine Duplikation gewesen.

**An interrupted integration is repeated by the runtime.** If the process ends between the start and
the end of the integration, the item goes back to `Pending` with the next `run`/`resume`. The
scheduler never hands it to an agent: once everything else is done it answers `Decision::Integrate`,
and the runtime claims the same item again and merges all branches again (a branch that is already
in is a no-op). If the process ended inside a merge, the run stops with a message until a person has
ended that merge with `git merge --abort`.

**Merge-Konflikt: kein automatischer Auflösungsversuch.** §28 nennt automatische Git-Merges
ausdrücklich als nicht im Umfang — ein Konflikt kann nur ein Mensch (oder ein Agent mit vollem
Kontext) sinnvoll auflösen, ein automatischer Versuch könnte fachlich falsche Ergebnisse
still-schweigend verschmelzen. Ein Konflikt bricht den Merge stattdessen ab (`git merge --abort`),
das Integrations-Item scheitert mit den betroffenen Dateien in der Fehlermeldung
(`FailureKind::MergeConflict`, eine neue, sechste Fehlerart mit einem echten Erzeuger — siehe
„Fünf Fehlerarten statt elf" oben, jetzt sechs), und der Lauf endet `Blocked` — nicht `AllItemsDone`,
selbst wenn jedes einzelne Work Item selbst erfolgreich war. `scheduler::decide` erkennt das
explizit: ein Integrations-Item mit Status `Failed` erzwingt `Decision::Blocked`, unabhängig vom
Fortschritt aller anderen Items. Das Integrations-Item hat `max_attempts: 1` — kein
automatischer zweiter Versuch, ein Merge-Konflikt ist eine Entscheidung für den Bediener, kein
Retry-Kandidat.

### Remove merged item branches

After a successful run with `--git-isolation`, you can inspect individual branches before
removing them. In the original project workspace, check out the base branch recorded when
you created the project. Replace `my-project` with the ID printed by `work create`.

```bash
agentkit work cleanup my-project --dry-run
agentkit work cleanup my-project
```

The preview lists eligible local branches without changing Git or the journal. The second
command takes the project lock and checks again. It considers only completed writing items
from the latest run. A failed integration leaves every branch available for manual conflict
resolution, even if some items merged before the conflict. Cleanup skips missing branches,
so you can run it again. A missing option value, including `--format --dry-run`, stops
cleanup before it opens the project. Use `--format text` (the default) or `--format json`.

Two storage roots can assign the same project ID. When the runtime creates an item branch,
it records the canonical project directory in the local Git setting
`branch.<name>.agentkit-owner`. A run refuses to reuse a branch marked for another directory.
Cleanup keeps branches with a different or missing marker, including branches created by
older versions. Use the same `--dir` as for `work create`. Git removes the marker when
it deletes the branch.

Cleanup keeps branches checked out in any worktree, symbolic refs, branches tracking an
upstream and tips outside the base branch's history. It checks all tips and recorded Git
commits, including retries, against the same base commit. If the commit of an earlier attempt is
missing from the base branch (older versions could discard it on a retry), cleanup keeps that
item's branch, gives the reason and removes the others. If the commit of an item's last attempt
is missing, the base branch has lost delivered work, and cleanup stops before any deletion. A Git
error also stops it. Before each `git branch -d`, cleanup rechecks the checkout, base commit, item
tip and owner. Git checks the merge against the full local base ref even if a tag has the same name
or the checkout changes.
With `--format json`, `branches` lists the proposed or deleted names, `dry_run` distinguishes
the two, and `skipped` gives reasons for retained branches. A deletion error returns exit
code 1 and leaves earlier deletions in place.

The journal keeps the original branch name in `WorkArtifact::rel_path`. After cleanup,
`agentkit work items my-project` still shows that name and the item's latest recorded
commit ID. Pass that ID to `git show <commit-id>` to inspect the change. For a branch that cleanup
deleted, the base branch's history keeps every recorded `WorkArtifact::commit_id` reachable. For a
branch it kept because of a discarded commit, Git may already have pruned that commit.

### Bewusst nicht gelöst in dieser Phase

- **Nicht verfolgte Dateien des Workspace fehlen im Worktree.** Ein Worktree enthält, was
  committet ist. Eine `AGENTS.md`, die nur lokal liegt, oder eine nicht eingecheckte
  Konfigurationsdatei sieht der Agent eines isolierten Items nicht — und damit auch nicht die
  Leitplanken aus einer solchen `AGENTS.md`. Was für die Agenten gelten soll, gehört ins Repository.
- **Jeder Worktree baut für sich.** Er ist eine volle Arbeitskopie mit eigenem Build-Verzeichnis
  (bei einem Rust-Projekt ein eigenes `target/`); der erste Build eines Items ist kalt. Worktrees
  terminaler Items werden entfernt, mehr unternimmt die Laufzeit nicht.
- **Ein Worktree bleibt liegen,** wenn ein unterbrochenes oder retrybares Item nie wieder
  aufgenommen wird. `git worktree remove <pfad>` entfernt ihn von Hand.

## Parallele Worker (Phase 9)

`agentkit work run <projekt-id> --parallel N` arbeitet bis zu N Work Items gleichzeitig ab. N ist
eine Obergrenze, kein Team: gestartet wird nur, was laut Abhängigkeiten bereit ist, und jedes Item
bekommt wie bisher einen frischen Agenten. Der Wert steht im Budget (`max_parallel_agents`, auch
über `create`/`budget --max-parallel N` setzbar) und gilt damit für spätere Läufe weiter. Der
Default ist 1 — dann läuft ein Vorhaben wie vor dieser Phase.

**Die Teamgröße folgt aus dem Plan, nicht umgekehrt.** Wie viele Agenten ein Vorhaben beschäftigen
kann, bestimmen die Abhängigkeiten seiner Items: zehn unabhängige Items beschäftigen zehn Agenten,
eine Kette aus zehn immer nur einen. Die Plan-Freigabe (`work run --mode plan`) und `work status`
nennen deshalb zwei Zahlen (`WorkState::plan_shape`):

```text
Bis zu 4 Items gleichzeitig, 3 Stufen nacheinander.
```

Die Stufe eines Items ist die Länge der längsten Abhängigkeitskette, die zu ihm führt;
„gleichzeitig" ist die Zahl der Items auf der vollsten Stufe. Das ist bewusst die einfache Rechnung
und nicht die exakte größte Menge voneinander unabhängiger Items — sie stimmt, wenn die Items einer
Stufe etwa gleich lang laufen, und ist für die Wahl von N genau genug. N selbst richtet sich nach
dem, was der Bediener sich leisten will: Modell-Kontingent, Kosten, Plattenplatz für die Worktrees.
Ein zu großes N bleibt ungenutzt. Die Planungsvorlage (`runner::create_plan_item`) zerlegt dazu
passend: unabhängige Arbeit in Items ohne Abhängigkeit, Items, die dieselben Dateien ändern, mit
Abhängigkeit untereinander.

### Ein Koordinator, N Worker

Der Koordinator ist der Thread, der `run_to_completion` aufruft. Nur er befragt den Scheduler,
claimt Items und ruft `on_progress`. Jeder Versuch läuft in einem eigenen Worker-Thread und meldet
Fortschritt und Ergebnis über einen `std::sync::mpsc`-Kanal zurück.

- **`std::thread::scope`, kein Pool, keine Runtime.** Ein Thread je laufendem Versuch, gestartet im
  Scope von `run_to_completion` — das Muster, das die Guidelines §4 für Nebenläufigkeit nennen. Der
  Scope garantiert, dass kein Worker den Aufruf überlebt. Auch mit N = 1 läuft der Versuch in einem
  eigenen Thread: ein Pfad statt zweier.
- **Der Claim bleibt beim Koordinator.** Er wird synchron journalt, bevor `scheduler::decide`
  erneut gefragt wird. Damit sieht die nächste Entscheidung das Item schon als laufend, und
  `decide` bleibt eine reine Funktion des Zustands — es gibt kein „schon vergeben"-Verzeichnis
  neben dem Journal. Deshalb ist `run_attempt` in drei benannte Schritte zerlegt: `claim_attempt`
  (Koordinator), `execute_attempt` und `record_attempt` (Worker).
- **Der Executor ist `Sync` und wird geteilt** (`AgentExecutor: Sync`). Alles Versuchsbezogene
  kommt als Argument; `CodingAgentExecutor`, `SwarmWorkExecutor` und `DispatchingExecutor` hielten
  ohnehin keinen Zustand je Versuch.
- **Jedes Agenten-Ereignis nennt sein Item** (`WorkProgress::Agent { item, attempt, event }`). Die
  CLI schloss das Item früher aus dem letzten `ItemStarted` — das geht nicht mehr, sobald sich die
  Ereignisse mehrerer Versuche mischen. Das Trace-Tag (`W-1#2`) ist dasselbe geblieben, der
  Betrachter (`agentkit_viz`) brauchte keine Änderung.
- **Jeder Worker hat eine eigene Kennung** (`worker-1` … `worker-N`), die im Journal am Versuch
  steht; `status`/`watch` zeigen alle laufenden Items (im JSON `running_items`; `running_item`
  bleibt für bestehende Leser das erste).

### What stops a run and what lets it drain

One rule holds for every decision of the scheduler except `Run`: while an attempt is running, the
coordinator waits for its end and asks again; the decision takes effect once none is running. A
decision therefore never throws away paid work. The stops do:

- **Wall-time budget:** once `max_wall_time_secs` is used up, the runner sets the same stop switch
  as Ctrl-C (`runner::stop_at_wall_time`): every running attempt ends at its next step, a running
  verification command at once, and no further check starts. The attempt is journaled as interrupted
  with the wall time as the reason and does not count against `max_attempts`, whatever the agent ended
  with. If the attempt had already succeeded and only its verification was stopped, it stays
  `Succeeded` without a verdict and its item stays in `AwaitingVerification`; the next `work run`
  releases the item without counting the attempt. The run pauses with `BudgetExceeded`; after raising
  the budget, `agentkit work run` continues it. An attempt that still submits its result keeps it, and
  if that was the last open item, the run is finished, not paused. While the runner works, it measures
  the time independently of the system clock.
- **Any other budget, a pending approval with nothing else ready, a blocked run:** the run pauses or ends only once no
  attempt is running any more.
- **Hard error** of an attempt (configuration, journal, Git): the others run to their end and are
  journaled, then the FIRST error is returned. A stop or the wall-time budget still ends them early.
- **Ctrl-C, `work pause`, `work cancel`:** the agents watch the same switch and end their attempts at
  their next step. Such an attempt is journaled as interrupted and does not count against
  `max_attempts`. If it had already succeeded and only its verification was stopped, the same applies
  as for the wall-time budget. `work resume` continues the run, except after `work cancel`.

`Decision::AtCapacity` hieß mit einem Worker „der Lauf steht" und pausierte ihn. Jetzt heißt es
„gerade kann nichts Weiteres starten"; ob der Lauf steht, entscheidet der Koordinator daran, ob in
seinem Prozess noch etwas läuft.

### Zwei Regeln des Schedulers

Beide sind reine Eigenschaften des Zustands und stehen deshalb in `scheduler::decide`:

- **Ohne Git-Isolation höchstens ein Schreiber.** Dann teilen sich alle Items einen Arbeitsbaum;
  zwei schreibende Agenten überschrieben einander die Dateien. Lesende Items (`Review`, `Planning`)
  dürfen daneben laufen (§19 des Konzepts: `max_parallel_writers = 1`). Ob ein Item als schreibend
  gilt, sagt `WorkItemKind::writes_workspace` — dieselbe Eigenschaft, an der unter Git-Isolation
  der eigene Worktree hängt. Echte Parallelität bei Code-Arbeit braucht also `--git-isolation`.
- **Eine laufende Zerlegung läuft exklusiv.** Die Items, die ein Planungs-Item anlegt, hängen nicht
  von ihm ab und wären sofort bereit. Ein zweiter Worker finge sonst an, einen halben Plan
  auszuführen, während der Planer noch Items und Abhängigkeiten ergänzt; scheitert der
  Planungsversuch danach, liefe Arbeit an einem Plan, den es so nie gab. (Im Plan zu dieser Phase
  stand stattdessen, die Prüfung „Planungsversuch hat nichts angelegt" solle nur eigene Items
  zählen. Mit der Exklusivität ist der vorhandene Vergleich der Item-Zahl wieder verlässlich und
  blieb unverändert.)

### Freigabe-Rückfragen

Ohne `-y` fragt jeder Agent vor einem Shell-Kommando nach. Mit mehreren Workern überlagerten sich
diese Fragen auf dem Terminal, und eine Antwort landete bei der falschen. `cmd_run` hüllt den
Callback bei N > 1 deshalb in einen `Mutex`: eine Frage zur Zeit. Welches Item fragt, zeigt die
Rückfrage dabei nicht — `ApproveFn` bekommt nur das Kommando. Für autonome Läufe ist `-y` oder eine
Allowlist ohnehin der Normalfall.

### Bewusst nicht gelöst in dieser Phase

- **No shared model scheduler.** Each agent retries a rate limit (HTTP 429) on its own with
  backoff; the token budget limits the total, not the rate. That holds for a small N and becomes
  the bottleneck for a large one. How large "large" is has not been measured: the flow is checked
  offline in `tests/parallel.rs` and through the executable with the demo model, not with a real
  model. Nobody has yet compared wall-clock time, 429 responses and integration conflicts under
  real load (`--parallel 1` against `--parallel 4`).
- **Konflikte zeigen sich erst bei der Integration.** Zwei parallele Items, die dieselbe Stelle
  ändern, mergen einzeln sauber und kollidieren am Ende des Laufs; der Lauf endet dann `Blocked`.
  Mit mehr parallelen Branches wird das wahrscheinlicher. Dagegen stehen heute nur die
  Abhängigkeiten, die der Planer setzt. Eine Integration nach jedem Item und eine automatische
  Auflösung sind eigene Schritte.
- **Kein Wachhund für hängende Worker.** Ein Versuch, der keine Ereignisse mehr erzeugt, blockiert
  wie bisher seinen Platz; sein Lease läuft ab, aber im laufenden Prozess gibt es niemand frei.
- **Ein Prozess.** `work.lock` bleibt: mehrere Prozesse oder Maschinen auf einem Projekt gibt es
  nicht. Deshalb bleibt auch `recovery::recover_all` beim Start richtig.
- **Keine Neuplanung im laufenden Vorhaben.** Der Plan steht nach der Zerlegung; Agenten können
  Items nachlegen, eine geordnete Überarbeitung gibt es nicht.

## Beobachten (Phase 8, §22)

Mehrstündige Läufe sollen ohne Rätselraten nachvollziehbar sein (§22 des Konzepts, „Mehrstündige
Runs sind für den Benutzer nachvollziehbar und steuerbar"). Zwei Bausteine dafür:

**Sperrfreies Lesen (`WorkStore::open_read_only`).** Vor dieser Phase nahm JEDER Aufruf von
`WorkStore::open` — auch die reinen Lesebefehle — dieselbe Sperrdatei wie ein Schreiber. Für eine
Laufzeit, deren erklärter Zweck stundenlange Läufe sind, war genau das der wichtigste Moment, in
dem `agentkit work status <projekt-id>` scheiterte: solange `agentkit work run` lief. Die Sperre
soll Schreiber gegen Schreiber schützen, nicht Leser aussperren. `status`/`items`/`events`/`list`/
`watch` lesen deshalb jetzt über `WorkStore::open_read_only`, das das Journal genauso abspielt wie
`WorkStore::open`, aber NIE `work.lock` anlegt. Schreibende Kommandos (`create`/`run`/`resume`/
`retry`/`approve`/`reject`/`budget`/`pause`) bleiben unverändert bei `WorkStore::open` — zwei
gleichzeitige Schreiber sind weiterhin der Fall, den `work.lock` verhindern muss.

Strukturell schreibgeschützt statt nur per Konvention: `open_read_only` gibt einen [`WorkState`]-
WERT zurück, keinen `WorkStore` — es gibt schlicht keine `submit`/`submit_with`/`checkpoint`-
Methode, die ein Aufrufer aufrufen könnte. Ein Versuch zu schreiben ist damit kein `WorkError` zur
Laufzeit, sondern ein Compile-Fehler — stärker als ein Wrapper-Typ mit einer internen
„schreibgeschützt"-Markierung, der bei jedem Aufruf erst zur Laufzeit prüfen müsste, ob er das
darf. Eine unvollständige letzte Journal-Zeile (ein Absturz — oder schlicht ein GERADE laufendes
`append` eines Schreibers) wird dabei genauso toleriert wie beim schreibenden Pfad (der Zustand bis
zur letzten VOLLSTÄNDIGEN Zeile kommt zurück), aber NICHT auf der Platte „repariert": nur der
schreibende Pfad darf die Datei fixen, ein Leser darf sie nie anfassen, während irgendwo noch ein
Schreiber leben könnte.

**`agentkit work watch <projekt-id>`** ist die Live-Ansicht für ein ZWEITES Terminal neben einem
laufenden `agentkit work run` (deshalb kam das sperrfreie Lesen zuerst). Sie zeigt Kopfzeile
(Projekt/Lauf/Status), das Work-Item-Board (Status/Priorität/Versuche/Executor/
Verifikationsrichtlinie), das gerade laufende Item (Agent, Versuch, verbleibende Lease-Zeit),
Budgetverbrauch (Wandzeit/Items gegen die Limits, Versuche, Artefakte), die letzten
Zeitleisten-Einträge und ausdrücklich, worauf der Lauf gerade wartet (Freigabe, Blockade, Budget —
über `scheduler::decide`, denselben deterministischen Kern, den auch der Runner je Runde befragt).
`--interval SEKUNDEN` (Default 2) bestimmt den Abstand zwischen zwei Aktualisierungen, `--tail N`
(Default 10) die Anzahl der Zeitleisten-Einträge.

**Bewusst KEIN ratatui.** Das hängt am Feature `tui`, das die schlanke `cli`-Release-Variante
bewusst NICHT hat (siehe `.github/workflows/release.yml`) — und gerade dort (Skripte, Server, CI)
laufen die langen Vorhaben, die `watch` beobachten soll. Eine schlichte, bei jedem Intervall
komplett neu gezeichnete ANSI-Ansicht (Bildschirm löschen + Cursor Zeile 1) genügt für dieses eine
Bild und funktioniert in beiden Release-Varianten, ohne eine neue Dependency einzuführen. Beendet
sich mit Ctrl-C sauber (derselbe kooperative Stop-Knopf wie `run`) und stellt den Cursor wieder her.

`--format json` gibt — wie jedes andere `--format json` dieser CLI (stdout-Kontrakt) — GENAU EIN
Dokument aus und kehrt zurück, KEINE Endlosschleife. Ist stdout kein Terminal (z. B. eine Pipe oder
Datei), verhält sich `watch` ebenfalls wie ein einmaliges `status`: ein Prozess, dessen stdout
umgeleitet ist, soll nicht endlos ANSI-Escape-Sequenzen in diese Senke schreiben — das wäre reiner
Müll für jeden nachgeschalteten Konsumenten.

## Stopping a live run from another process (#297)

A foreground `agentkit work run` used to stop only with Ctrl-C in its own terminal. `agentkit work
pause <project-id>` and `agentkit work cancel <project-id>` now reach it from any other terminal or
script:

- **Never through the lock.** The run holds `work.lock` for its whole life, and a second writer
  appending to the same journal is exactly what the lock prevents. So the two commands first try
  the lock as before. Only when it is held *and* `work.control` exists do they append a line
  `pause` or `cancel` to that file and return with exit 0. The runner journals the result itself.
  They open the file before they check the journal and never create it, so a request only reaches
  the runner they checked; one that ended in between leaves nothing behind for a later run.
- **`work.control` marks a live runner.** `run_to_completion` creates it empty when it starts and
  removes it when it returns, also on an error or a panic. A lock without the file belongs to a
  short writer such as `approve`; the commands then fail on the lock as before, instead of leaving
  a request nobody reads. Every process that takes the lock removes a file left by a runner that
  was killed, and the runner replaces it (never follows or truncates it) with a new empty file, so
  an old request is dropped. A run that is already `completed` or `canceled` gets no request (exit 1, same message as
  without a live run).
- **Polling, not a signal.** The coordinator reads the file before each scheduling round, on agent
  events at most every 500 ms, and every 500 ms while all workers are busy (`recv_timeout`
  instead of `recv`). Windows has no `SIGUSR1`, and a file needs no new dependency.
- **Pause = Ctrl-C, cancel = terminal.** On a request the runner sets the same stop switch as
  Ctrl-C, so every agent ends its attempt at its next step; an attempt stopped that way is
  journaled `Interrupted` and does not count against `max_attempts`. An attempt whose agent
  submitted its result before it saw the stop keeps that result (success or failure), as with
  Ctrl-C. A pause ends with `RunPaused` (reason
  `paused by 'work pause'`) and `work resume` continues the run. A cancel ends with `RunCanceled`:
  every open item becomes `Canceled`. A cancel also upgrades a pause or a Ctrl-C that is already
  winding down; a pause never weakens a pending cancel, not even one written at the same moment
  (lines are appended, never overwritten, and `cancel` anywhere in the file wins). A hard error
  still is the result of the run, but both also stop the attempts that go on after it.
- **The request stays until the run ends.** The runner reads it without removing it; acting twice
  changes nothing, so no request written in between can get lost.
- **An item agent cannot write it.** The file exists for the whole run and its name is in the
  protected paths next to the journal and the lock, so `write_file`/`edit_file` refuse it.
- **Limits.** `work run` reports `canceled` for both, as it does for Ctrl-C (exit 1). A request
  written after the runner's last check, while it finishes anyway, has no effect: the run ends as
  it would have, and `work status` shows how. A runner killed without cleanup no longer holds the
  lock, so `pause`/`cancel` act on the project directly. Only a runner of an older version (or on a
  file system without locks) leaves a `work.lock` that looks alive: then they report the request
  with exit 0, and their message says what to do if the process is gone.
- **Pending approvals.** In a run without `-y`, stopping the run with `work pause`, `work cancel`
  or Ctrl-C dismisses an unanswered shell prompt and prevents the command from running. If the
  prompt was for a verification command set by an agent, the runner interrupts the attempt so
  the item cannot complete without its check.
- **Running verification commands.** A stop ends the command and its child processes. If the
  command is still there two seconds later, the run ends with an error that says so. The runner
  records no verdict, regardless of the exit code. After a pause or Ctrl-C the item waits until
  the next `work run` releases it for a new attempt. The stopped attempt does not count against
  `max_attempts`. A cancel permanently cancels the item.

## Journal format and migration (#303)

Every journal line carries `schema_version` (today `"1"`, `SCHEMA_VERSION` in
`src/store/journal.rs`). A change of the line format bumps it and registers one step from the
previous version in `MIGRATIONS` next to it; until then the list is empty, because `"1"` is the
only format that ever shipped. A new kind of event does not bump it: a newer build reads the
journal as before, but an older build refuses one that contains an event it does not know
(`Journal beschädigt: … unknown variant`). So do not go back to an older agentkit with a project a
newer one has worked on.

- **Opening never migrates.** `WorkStore::open` and `open_read_only` refuse a journal of an older
  known version with `WorkError::Outdated`, whose message names `agentkit work migrate
  <project-id>`. `work list` prints that message instead of hiding the project; `work events`
  prints the raw lines without a version check. A reader such as
  `work watch` or `agentkit viz` must not rewrite a file that a writer may hold, and a writer
  upgrading on open would change the file without the operator asking for it.
- **An unknown version stays a hard error,** also for `migrate`: a journal from a newer build is
  never guessed at.
- **`agentkit work migrate <project-id>`** takes the project lock like every writer (so never
  during a live run), converts every older line through the registered steps, writes a migrated
  line in the current writer's shape, and keeps the content of current lines byte for byte (the
  file is written with one `\n` per line and no blank lines). If a request file `work.control`
  of a killed run is left, it is removed, as `WorkStore::open` does. Nothing changes
  unless every line converts and the result replays: the new journal goes to a synced temp file
  that is replayed first. Only then is the old file copied to
  `work.jsonl.pre-migrate-<unix-ms>.bak` (created new, never overwriting a backup) and the temp
  file renamed over `work.jsonl`. On Unix both get the permissions of the old journal. A failed
  backup write or rename removes the backup and the temp file again and leaves the journal as it
  was; on Windows the rename fails while another process has `work.jsonl` open. An incomplete
  final line, the trace of a crash during a write (a final line without its newline, also one
  cut inside a multibyte character), is left out with a warning, as opening would truncate it;
  the backup keeps it. Any other unreadable line is an error. A current journal is left alone
  (exit 0, no backup).
- **The backup is not removed.** Delete it once the migrated project has run. `work run` adds
  `work.jsonl.pre-migrate-*.bak` to the paths the item agent must not write, like the journal.
- **Steps work on whole lines** (header plus `event` or `snapshot` as JSON), so one step can
  rename a field, move the payload or change a unit. A journal holds one version in practice; a
  file with lines of several older versions is converted line by line all the same.

The unit tests in `src/store/journal.rs` add a synthetic version `"0"` (payload under `record`,
timestamp in seconds) to the real steps in `MIGRATIONS`, so the whole path is tested before a real
second format exists, and a real step later runs at the end of the synthetic chain.

## Running on a schedule

agentkit-work has **no daemon and no built-in scheduler**, on purpose. `agentkit work run` already
ends by itself when the run is done, blocked, out of budget or waiting for `work approve`;
the state lives in the journal, not in the process. So a recurring job needs only an external
scheduler that starts `agentkit work run` on each tick: cron, a systemd timer or the Windows Task
Scheduler. Each of them already has what a resident process would have to build again (start at
boot, catch up a missed tick, logging, stop, one instance at a time). A built-in cron parser would
also add a dependency (a cron crate brings nine new packages into this crate's lock file) for
behaviour the decision on #93 did not enable.

### Two patterns

**Resume one project.** Create the project once by hand; every tick continues it:

```bash
# once; prints the id, e.g. nightly-audit
agentkit work create --title "Nightly audit" --objective "…" --max-steps 40 --max-attempts 2
# on every tick
agentkit work run nightly-audit -y --provider openai
```

Each start first recovers what a crashed or killed process left behind (expired leases, pending
promotions, a stranded item branch), then works on. A run that is already finished or blocked ends
again at once with the same result. Do not bound this pattern with `--max-wall-time`: its clock
starts at `work create` and counts calendar time, including the hours between ticks. A project
created at noon with `--max-wall-time 3600` has no budget left at its first tick at 02:00, and
every tick ends with `budget_exceeded` until you raise it with
`agentkit work budget <id> --max-wall-time …`. Use `--max-steps` and `--max-attempts` instead.

**New project per tick.** `work create` prints only the project id on stdout (with
`--format json`: `{"project_id":…,"run_id":"R-1","dir":…}`). An id already taken gets a suffix
(`nightly-audit-2`, …), so every tick works in its own directory under `.agentkit/work/`; old ones
stay until you delete them.

```sh
#!/bin/sh
# nightly-audit.sh: one new project per tick
set -eu
cd /path/to/repo
id=$(agentkit work create --title "Nightly audit" --objective "…" --max-wall-time 3600)
exec agentkit work run "$id" -y --provider openai </dev/null
```

### Rules for unattended runs

- **`-y` is required.** Nobody is there to answer an approval prompt. `-y` approves every shell
  command of the item agents, so run the job in a checkout that exists for it, and bound it with a
  budget (`--max-steps`, `--max-attempts`, `--max-items`, `--max-wall-time` on `create`, or
  `work budget` later).
- **The budget is not a hard time limit.** When `--max-wall-time` runs out, running attempts are
  stopped like with Ctrl-C: at the next step or output chunk of the agent. A model call that hangs
  without any output can still delay shutdown. `--max-steps` limits how many steps an attempt
  can take. A single call can still take arbitrarily long, so set a generous time limit in the
  scheduler as a backstop. Each recipe below shows one.
- **Name the provider.** Pass `--provider <name>` (or set `AGENTKIT_PROVIDER`). The default `auto`
  takes the first provider that is set up, so another key in the account can change which one works.
  A named provider that is not set up, and `auto` without any provider, stop the run with exit code
  `3`. Demo mode (scripted answers, no real model) runs only when it is chosen: with `--demo` or
  with `demo` as the provider, from `--provider`, `AGENTKIT_PROVIDER` (also in the `.env` of the
  workspace) or `"provider"` in the user configuration. Check these before an unattended run.
- **Working directory = the workspace.** The project lives under `<workspace>/.agentkit/work/<id>/`
  and `work run` looks for it relative to the working directory (or `-w <workspace>`). A `.env` is
  read from the working directory too.
- **Keys come from the configuration, never from the schedule.** Put them into
  `~/.agentkit/config.json` of the account the job runs as (Windows:
  `%USERPROFILE%\.agentkit\config.json`; `agentkit config show` checks it), or into a `.env` in the
  workspace. Do not write keys into a crontab, a unit file (`Environment=`) or a task definition:
  those are readable by more people and tools (`systemctl show`, `schtasks /Query /V`) than the
  config file. `AGENTKIT_HOME` and `--provider` are not secrets and may stay there.
- **Never `--force` from a timer.** `--force` removes `work.lock` without checking that its owner
  is dead; that stays a decision for a person.
- **Stop with SIGINT, not SIGTERM.** agentkit treats SIGINT (Ctrl-C) as a clean stop: running
  attempts are journaled as interrupted and `work.lock` is released. SIGTERM, SIGKILL and
  "end task" stop the process without cleanup: the running attempts are lost, and the next tick
  recovers them. Send SIGINT once: a second SIGINT ends the process at once with exit
  code `130`, again without cleanup.

### Notice when a run needs a person

agentkit sends no mail and calls no webhook. Instead a run calls your own command: the event
`work_notice` of the [hooks](../agent_framework_rs/docs/USER_MANUAL.md#hooks). Like every hook it
comes from `~/.agentkit/hooks.json` or the file in `AGENTKIT_HOOKS` (`agentkit work` has no
`--hooks` option), never from the repository, and runs without approval in the workspace of the
project. Without such a hook nothing happens.

| `reason` | When | `items` |
|---|---|---|
| `awaiting_approval` | an item starts to wait for `work approve` or `work reject`; other items may still run | the items that wait |
| `blocked` | the run ended because no item can go on, or it stopped for an independent review without a verdict | the items that failed, cannot go on or wait for the review; empty if the plan created none |
| `budget` | the run paused at a budget | empty |

The command gets one line of JSON on stdin:

```json
{"event":"work_notice","items":["W-3"],"project":"nightly-audit","reason":"awaiting_approval","run":"R-1","text":"Run R-1 waits for approval of W-3.","title":"Nightly audit"}
```

- Each state is reported once per `work run`. Items that start to wait at the same moment share
  one notice. The next `work run` reports a state that still holds once more, so on a schedule
  you get one reminder per tick.
- The hook cannot change the run. Its exit code is ignored apart from a warning, and it does not
  hold up other items. At the end `work run` waits for hooks still running, up to their `timeout`
  (default 60 seconds); Ctrl-C, `work pause` and `work cancel` end them. The project is unlocked
  by then, so `work approve` works. During the run the lock is held: do not call `work approve`
  from the hook itself.
- A finished run, a stop by Ctrl-C, `work pause` or `work cancel`, and an error such as a failed
  commit send no notice; the exit code tells you about those.
- The title can come from anywhere. Read it from the JSON, never build a command line from it.

A desktop notification on Linux (needs `jq`):

```json
{"work_notice": [{"command": "notify-send -- agentkit \"$(jq -r .text)\""}]}
```

A message to a URL. If the URL is a secret, keep it in a file outside the workspace that only you
can read, not in an environment variable: the shell commands of the item agents inherit the
environment, and `AGENTKIT_SCRUB_ENV` removes only the provider keys. The file is no complete
protection either, because a shell command of an agent can read the files of your account.

```json
{"work_notice": [{"command": "~/.agentkit/post_notice.sh", "timeout": 20}]}
```

```sh
#!/bin/sh
# ~/.agentkit/post_notice.sh: sends the notice as it is. The URL goes to curl
# on a file descriptor, so it does not show up in the process list.
set -eu
url=$(cat "$HOME/.agentkit/notice_url")
curl --fail --silent --show-error --max-time 15 \
  --header 'Content-Type: application/json' --data-binary @- \
  --config /dev/fd/3 3<<EOF
url = "$url"
EOF
```

### Overlap and exit codes

`work.lock` refuses a second writer on the same project: the second `work run` exits with `1` and
`[ERROR] gesperrt: '…' is held by PID …` on stderr. It does not
protect anything across projects: with one project per tick, two overlapping ticks would work on
the same workspace at the same time. So keep overlap out at the scheduler (each recipe below does);
then a lock error only appears when someone runs the project by hand at the same time, and an alert
is what you want. A crashed process does not hold the lock. Look with `agentkit work status <id>`
first; `--force` is only for a `work.lock` that an older version left behind.

For the same reason there is no separate exit code for "locked". Exit codes of `work run`:

| Code | Meaning |
|---|---|
| `0` | the run is finished: every item reached an end state and at least one work item completed |
| `1` | anything else: blocked, budget used up, waiting for `work approve`, stopped with SIGINT, project locked, unknown `--provider` value, other errors |
| `3` | the provider named with `--provider` or `AGENTKIT_PROVIDER` is not set up, or `auto` finds none (checked before the project is touched, see "Name the provider") |
| `130` | a second SIGINT ended the process without cleanup |

A scheduler that alerts on a non-zero exit therefore also alerts when a run waits for a person,
which is intended. The [`work_notice` hook](#notice-when-a-run-needs-a-person) says why.

Exit code `0` does not mean that every item succeeded: items whose attempts ran out are `failed`,
and the run still counts as finished as long as another item completed. The output lists them
(`Endgültig gescheitert: …`, with `--format json` the `failed` array); a job that must notice
them checks that list or `agentkit work items <id>`.

### cron

```cron
# m h dom mon dow  command
0 2 * * *  cd /path/to/repo && flock -n -E 0 .agentkit/nightly-audit.cron.lock timeout --foreground -s INT -k 10m 6h /usr/local/bin/agentkit work run nightly-audit -y --provider openai </dev/null >>/path/to/logs/nightly-audit.log 2>&1
```

cron starts the next tick even if the previous one still runs; `flock -n` skips it instead, and
`-E 0` makes that skip exit with `0`, so it does not look like a failure. The lock file lies in the
workspace, not in a shared directory such as `/tmp`, so another job or user with the same recipe
cannot hold it and silently skip this one. `timeout` is the backstop: after 6 hours it sends SIGINT
(a clean stop), and SIGKILL 10 minutes later if the process is still there (the next tick then
recovers the attempts that were running). `--foreground` sends the signal to agentkit only,
which then ends the commands it started itself, a running verification command included.
cron has a short `PATH`, hence the full path of the binary. A tick missed while the machine was
off is not caught up (use `anacron` or a systemd timer for that).

### systemd service and timer

User units (`~/.config/systemd/user/`); `%h` is the home directory, so `~/.agentkit/config.json`
is found.

`agentkit-nightly-audit.service`:

```ini
[Unit]
Description=agentkit work run nightly-audit

[Service]
Type=oneshot
WorkingDirectory=%h/path/to/repo
ExecStart=%h/.local/bin/agentkit work run nightly-audit -y --provider openai
# Clean stop, see "Stop with SIGINT" above. `mixed` sends SIGINT only to agentkit,
# not to a verification command it is running; SIGKILL after the timeout goes to all.
KillSignal=SIGINT
KillMode=mixed
TimeoutStopSec=10min
# Backstop for an attempt that hangs; stops the run like `systemctl stop`.
RuntimeMaxSec=6h
```

`agentkit-nightly-audit.timer`:

```ini
[Unit]
Description=Nightly agentkit work run

[Timer]
OnCalendar=*-*-* 02:00
# Catch up a tick missed while the machine was off, once, at the next boot.
Persistent=true

[Install]
WantedBy=timers.target
```

```bash
systemctl --user daemon-reload
systemctl --user enable --now agentkit-nightly-audit.timer
systemctl --user list-timers                          # next and last tick
journalctl --user -u agentkit-nightly-audit.service   # output of the runs
loginctl enable-linger "$USER"                        # run even when the user is not logged in
```

The timer does not start the service again while it is still active, so ticks never overlap. Use
`TimeoutStopSec` to give running attempts time to end; after it, systemd sends SIGKILL and
the running attempts are lost. `RuntimeMaxSec=` stops the service with the same `KillSignal`, so set it
well above the time a normal run needs.

### Windows Task Scheduler

PowerShell:

```powershell
$action   = New-ScheduledTaskAction -Execute "C:\path\to\agentkit.exe" `
              -Argument "work run nightly-audit -y --provider openai" -WorkingDirectory "C:\path\to\repo"
$trigger  = New-ScheduledTaskTrigger -Daily -At 2am
$settings = New-ScheduledTaskSettingsSet -StartWhenAvailable -MultipleInstances IgnoreNew `
              -ExecutionTimeLimit (New-TimeSpan -Hours 12)
Register-ScheduledTask -TaskName "agentkit nightly-audit" -Action $action -Trigger $trigger -Settings $settings
```

Or as one `schtasks` line (no catch-up of a missed tick; the default 72-hour limit applies):

```bat
schtasks /Create /TN "agentkit nightly-audit" /SC DAILY /ST 02:00 /TR "cmd /c cd /d C:\path\to\repo && C:\path\to\agentkit.exe work run nightly-audit -y --provider openai >> C:\path\to\logs\nightly-audit.log 2>&1"
```

`-MultipleInstances IgnoreNew` (also the `schtasks` default) skips a tick while the last one still
runs; `-StartWhenAvailable` catches up a missed one. `-ExecutionTimeLimit` is the backstop for an
attempt that hangs: without it, `IgnoreNew` would skip every later tick for as long as the hung
run lives. The scheduler ends an overrunning task without cleanup, so the running attempts are
lost; set the limit well above the time a normal run needs.
Registered like this, the task runs only while the user is logged on; to run it without a logon,
register it with the account's credentials (`-User`/`-Password`) and start it once by hand
(`Start-ScheduledTask`) to check that it finds the config.

## Grenzen des heutigen Stands

- **`--dry-run` gilt auch für Work-Läufe.** `agentkit work run <projekt-id> --dry-run` reicht das
  Flag bis zu `CodingAgentExecutor`/`CodingAgentConfig::dry_run` durch — `build_coding_agent`
  wendet die Sperre (`ToolRegistry::dry_run_blocking(is_likely_destructive)`) auf JEDE Registry an,
  auch die von `task`/`swarm` erzeugten. Kein eigener Nachbau der Heuristik in diesem Crate.
- **Mehrere Worker nur in einem Prozess.** `max_parallel_agents` ist 1, solange niemand
  `--parallel N` setzt; was mit mehreren Workern offen bleibt, steht im Abschnitt „Parallele
  Worker".
- **`work.lock` sperrt nur noch SCHREIBER, seit Phase 8 (Beobachtung).** `create`/`run`/`resume`/
  `retry`/`approve`/`reject`/`budget`/`pause` nehmen weiterhin `WorkStore::open` und damit die
  Sperre — zwei Schreiber gleichzeitig blieben der Grund für `work.lock` (siehe oben). Die reinen
  Lesebefehle (`status`/`items`/`events`/`list`/`watch`) laufen dagegen über
  `WorkStore::open_read_only` und funktionieren jetzt AUCH während ein `agentkit work run` im
  selben Verzeichnis die Sperre hält — siehe Abschnitt „Beobachten" unten für die Begründung. A
  crashed writer holds no lock any more.
- **Ein zweiter Ctrl-C beendet den Prozess ohne Aufräumen.** Das erste Ctrl-C setzt den
  Cancel-Schalter (sauberer Lauf-Abbruch, `WorkStore::drop` gibt die Sperre normal frei); ein
  zweites erzwingt in `agentkit_app` einen sofortigen `std::process::exit`, der KEINE Destruktoren
  mehr laufen lässt, genau wie nach `SIGKILL`. Die Sperre gibt das Betriebssystem frei, der nächste
  `run`/`resume` startet einfach. Unter Git-Isolation bleiben dabei auch die Worktrees der
  laufenden Items liegen; der nächste Versuch übernimmt sie.
- **`work pause` and `work cancel` reach a live run only through a request.** While a `work run`
  holds the lock they leave a request for it and return at once; the run stops within about half
  a second plus the rest of each agent's current step; a running verification command ends at once (see
  "Stopping a live run from another process"). A run marked running with no process on it (never
  started, or crashed) is not paused (`work run`/`work resume` starts or continues it); `work cancel` works on it directly.
- **`work cancel`, `work add-items`, `work edit-item`, `work delete-item`.** `cancel` journals
  `RunCanceled` for the latest run: every open item becomes `Canceled` for good, `run` refuses the
  run afterwards. It never writes the journal of a live run; it leaves a request and the run
  cancels itself once its workers have stopped. Worktrees of items that were running stay behind
  (see "Ein Worktree bleibt liegen"). `add-items` appends the entries of an `--items` file to the
  latest run through the same loader as `create --items` (`depends_on` may also name existing
  items); a completed or canceled run refuses it. The loader validates the whole file before it
  creates the first item, so an invalid file adds nothing and the corrected file can be added as a
  whole. The message names the position of the invalid entry; a file that is not valid JSON or
  misses a required field is reported by line and column instead. This covers validation, not a
  write error: the items are journaled one by one, and if writing fails in between (for example a
  full disk), the items written so far stay in the project. `edit-item` and `delete-item` change
  existing items through their own journal events (see "Editing and deleting items" above); like
  every writer, they need the project lock.
- **No `fsync` when appending.** The journal is written and flushed, but not synchronized: a power
  loss can cut off the last line. Each line is written with its newline in ONE write; a cut-off last
  line is detected on open and removed (`set_len`, the valid lines before it are not rewritten), and
  a missing newline after a complete last line is added. A write that fails while the process lives
  (for example on a full disk) is cut back to the last complete line at once, so the next line never
  follows a fragment; if cutting back fails too, the store refuses every further write until the
  project is opened again. A broken line in the middle of the journal is a hard error. Compaction
  synchronizes its temp file before the rename (`sync_all`), because the whole journal would be at
  stake there.
- **Die Planungsvorlage steht im Code.** Sobald ein zweiter Planungsstil gebraucht wird, gehört
  sie in Daten (`WorkProject`/`RunnerConfig`) statt in weitere Zweige im Runner.
- **No cost budget** (see "Budget with tokens and calls, without cost" above).

## Measuring the cost of a state clone per event (#319)

Run the offline benchmark from the repository root with an optimized build.

```bash
cargo test --manifest-path agentkit_work/Cargo.toml --locked --release --test journal work_state_clone_and_event_append -- --ignored --exact --nocapture
```

The [benchmark](tests/journal.rs) creates one project and one run with short item
titles, empty descriptions, one running item and the rest pending. It first
times individual `WorkStore::submit(LeaseRenewed)` calls, then times deep
`WorkState::clone` calls on the final snapshot. Separate batches keep a
standalone clone and drop from warming the cache and allocator before every
submit. The clone timer excludes snapshot acquisition and destruction.
Submit includes event application, JSONL write and flush and snapshot
replacement; until #401 it also included the clone and disposal of the old
state. Each heartbeat updates the same item
and lease, keeping the map sizes constant. Setup and event construction are
outside the timers.

Each batch has 50 warm-ups and 501 timed samples per size and reports p50 and p95.
These are the ranges of medians and their per-run ratios across three release
runs on Windows x86-64 with Rust 1.100.1, before #401.

| Items | Clone (µs) | Journaled submit (µs) | Clone / submit |
|---:|---:|---:|---:|
| 10 | 2.6–2.7 | 9.1–9.5 | 27.4–29.3% |
| 100 | 23.9–35.2 | 38.1–38.3 | 62.7–92.1% |
| 1,000 | 191.6–252.8 | 344.0–361.4 | 55.7–70.0% |

At 1,000 items the median clone exceeded half the median submit time in every
run. Since #401 `submit` no longer clones per event. The writer keeps the
snapshot it replaced last, applies the one event that snapshot is missing, and
then applies the new event to it. The two states take turns. An event that
touches single records, such as the measured heartbeat, therefore costs about
the same at any number of items. An event that scans all items, such as
canceling a run, still grows with their number, and its scan now runs twice:
once per state. Median submit times of five runs each, old and new alternating
on a busy machine, with the full range in parentheses:

| Items | Submit before #401 (µs) | Submit since #401 (µs) |
|---:|---:|---:|
| 10 | 13.4 (9.4–14.3) | 7.0 (5.1–7.2) |
| 100 | 54.7 (34.4–58.3) | 5.1 (4.9–7.0) |
| 1,000 | 394.6 (295.1–477.2) | 5.1 (5.0–6.8) |

The last column of the benchmark now relates a full clone to a submit without
one. It was 50.7–71.0% at 10 items and exceeds 100% from 100 items on. A full
clone remains in three cases: the first commit after opening, the commit after
a rejected event or a failed journal write, and a commit whose spare state a
reader still holds. Shared map entries (`Arc` values) were the alternative.
They would still copy every key and map node per event and would change the
public field types of `WorkState`. The price of the chosen way is a second copy
of the state in memory.

## Measuring checkpoint growth (#320)

This measurement led to #402; the figures up to the first table are from
before it, the current ones follow [below](#checkpoints-by-journal-growth-402).

At 500 items the journal reached **120.36 MiB** and the median writable
`WorkStore::open` took **739.79 ms**. Both exceed the proposed thresholds
of 50 MiB or 100 ms. Five times as many items produced 23.1 times as many
bytes. Full snapshots accounted for 98.2% of the larger journal.

Run the [offline benchmark](tests/runner.rs) from the repository root.

```bash
cargo test --manifest-path agentkit_work/Cargo.toml --locked --release --test runner runner_checkpoint_growth -- --ignored --exact --nocapture
```

Each invocation creates three fresh projects per size. Each project starts
with all items pending. One worker runs them through `run_to_completion`
with a scripted executor, short descriptions and summaries, no artifacts
and one successful attempt per item. Setting `heartbeat_secs` to zero makes
20 scripted steps produce 20 lease renewals per attempt, matching the
workload used to size the rewrite threshold. The runner checkpointed after
each attempt and once more after recording completion.

The benchmark closes the writer and counts snapshot bytes (including
newlines) before compaction. It then times `open_read_only` and the first
writable `open` separately, checking both results against the original state
outside the timers. Both read a recently scanned file. The writable time
includes locking and compaction, which reduced the journals to 62,227 and
311,429 bytes respectively.

Three invocations on Windows x86-64 with Rust 1.100.1 gave nine samples per
size. Times are medians with the full range in parentheses.

| Items | Snapshots | Snapshot MiB | Journal MiB | Read-only open (ms) | Writable open (ms) |
|---:|---:|---:|---:|---:|---:|
| 100 | 101 | 4.79 | 5.21 | 29.39 (24.25–42.95) | 39.87 (29.48–60.20) |
| 500 | 501 | 118.22 | 120.36 | 667.17 (596.58–1,340.11) | 739.79 (573.38–1,670.38) |

Even the read-only path exceeded 100 ms in every 500-item sample.

### Checkpoints by journal growth (#402)

The same benchmark, nine samples per size and rule, both rules alternating on a
busy machine:

| Items | Checkpoints | Snapshots | Snapshot MiB | Journal MiB | Read-only open (ms) | Writable open (ms) |
|---:|---|---:|---:|---:|---:|---:|
| 100 | every attempt | 101 | 5.30 | 5.74 | 35.59 (27.40–41.89) | 45.42 (34.44–75.44) |
| 100 | by growth | 7 | 0.37 | 0.82 | 5.14 (5.01–8.23) | 5.90 (5.50–8.58) |
| 500 | every attempt | 501 | 130.39 | 132.64 | 725.22 (631.89–944.94) | 740.08 (693.49–991.95) |
| 500 | by growth | 10 | 2.58 | 4.82 | 31.98 (27.24–41.42) | 45.54 (35.13–56.26) |

The journal of 100 items now stays below the 1 MiB from which `open` compacts,
so it keeps its full history.

The price is a longer replay after an interruption. A second benchmark cuts each
journal where the most events follow the last checkpoint:

```bash
cargo test --manifest-path agentkit_work/Cargo.toml --locked --release --test runner replay_after_the_worst_interruption -- --ignored --exact --nocapture
```

| Items | Events to replay, every attempt | Events to replay, by growth | Read-only open of the cut journal, by growth (ms) |
|---:|---:|---:|---:|
| 100 | 126 | 384 | 4.61 (4.21–6.50) |
| 500 | 526 | 1,824 | 37.89 (26.51–40.85) |

With a checkpoint after every attempt the worst case is the first attempt, which
follows the events that created all items.

## Tests

Alles offline, kein Test berührt das Netz — der Agentenpfad läuft über `agentkit::testing::FakeLlm`.

```bash
cargo test --manifest-path agentkit_work/Cargo.toml
cargo clippy --manifest-path agentkit_work/Cargo.toml --all-targets -- -D warnings
cargo build --manifest-path agentkit_work/Cargo.toml --features "openai ctxman"   # Feature-Durchleitung
```

`control.rs` describes stopping a live run from another process: `work pause` and `work cancel`
called while the runner holds the lock (pause interrupts the attempt and is resumable, cancel ends
the run for good, a cancel after Ctrl-C still cancels), a request left from before the start is
ignored, no request for a lock holder that is no runner or for an ended run, a request file
without a lock is stale and removed, and an item agent cannot write the request file.

`migrate.rs` describes `work migrate` with the registry this build ships: a current journal is
left byte for byte without a backup, an unknown version is refused by `migrate` and `status`
alike, a missing project or a held lock changes nothing. The upgrade of an older format itself
(the error that points to `migrate`, backup, current writer's shape, torn tail, a failed step or
a result that does not replay writes nothing) is tested in `src/store/journal.rs` with the
synthetic version `"0"`.

`edit_delete_items.rs` describes editing and deleting items: which statuses and kinds are
refused, the tombstone keeps attempts and artifacts, replay, checkpoint and compaction on open, a
run that works the edited text and skips the deleted item, a run whose items were all deleted ends
`Blocked`, and the two CLI verbs.

`cli_output.rs` pins the wording and order of the output: the complete `status` text and JSON
for a journal with completed, failed, blocked, running, waiting and awaiting items (canceling ends
a whole run, so `canceled` stays 0; only elapsed and lease seconds are masked), and the refusals and hints `run` writes before the
first attempt.

Die Testdateien lesen sich als Spezifikation: `state.rs` (Statusmaschine, Readiness,
Abhängigkeitsprüfung, inklusive der neuen `AwaitingVerification`-Übergänge), `journal.rs` (Replay,
Kompaktierung, beschädigte Zeilen, parallele Leser, Vorwärtskompatibilität ohne
`verification_policy`, dazu Phase 8: `open_read_only` legt keine Sperrdatei an, ändert das Journal
nie — auch nicht bei einer abgeschnittenen letzten Zeile —, und gelingt, während ein anderer Store
schreibend offen ist), `recovery.rs` (abgelaufene Leases, halb geschriebene Fehlschläge, Idempotenz,
die beiden Verifikations-Absturzlücken, ein wartendes `HumanApproval`-Item übersteht `recover_all`
unangetastet), `scheduler.rs` (Reihenfolge, Budget, Blockade, `Decision::AwaitingVerification`),
`tools.rs` (was das Modell darf und was nicht, inklusive Pfadausbruch), `runner.rs` (vollständige
Läufe, Retry, Abbruch, Neustart mitten im Lauf, `AutomatedTests`/`HumanApproval`-Policies),
`cli.rs` (Argumente, stdout-Kontrakt, Exit-Codes, `approve`/`reject`, `--items`-Feld `executor`
inklusive unbekannter Formen, Anzeige in `items`/`status`, die `--git-isolation`-Ablehnung
außerhalb eines Git-Repos, sowie Phase 8: `status`/`items`/`events`/`list` funktionieren, während
ein anderer Store schreibend offen ist (`run` scheitert dabei weiterhin an der Sperre),
`watch --format json` liefert genau ein Dokument, `watch` ohne TTY verhält sich wie ein einmaliges
`status`, und der JSON-Inhalt von `status`/`watch` trägt Budgetverbrauch, Versuche und Artefakte
nach einem echten Lauf). Der Schwarm-Executor selbst (`SwarmWorkExecutor`/`DispatchingExecutor`)
hat keine Tests in diesem Crate — er lebt in `agentkit_app` (`tests/work_swarm.rs`), das einzige
Crate, das `agentkit_swarm` kennt. `git_dependencies.rs` beschreibt die Git-Isolation mit
Abhängigkeiten auf echten Repositories (Kette, Diamant, Konflikt zwischen Vorgängern, Rollback,
Integration, uncommittete Änderungen neben dem Workspace, losgelöster HEAD). `parallel.rs`
beschreibt die parallelen Worker: zwei Versuche laufen wirklich gleichzeitig (sie treffen sich an
einem gemeinsamen Punkt, statt zu schlafen), nie mehr als Worker, Abhängigkeiten gelten trotz
freiem Worker, die Schreiber-Regel ohne Git-Isolation, zwei gleichzeitige Schreiber in eigenen
Worktrees, ein Konflikt bei der Integration, und was Abbruch, harter Fehler und erschöpftes Budget
mit laufenden Versuchen machen. `hardening.rs` hält die Härtungen fest: Freigabe für
Prüfkommandos des Modells, Schutz von Journal und Sperre, Submission vor Sentinel, das Item-Budget
in `work_add_item` und die Absturzfälle des Journals.
`review_diff.rs` describes what a verifier sees under Git isolation, on real repositories: the
independent review item and the peer reviewer get the item diff, the diff leaves out the
predecessors' changes but keeps a rejected attempt's change on a retry, a tag named like the
branch does not replace it, the human approval note names the diff command, and without Git
isolation there is no diff section.

`budgets.rs` covers the token, model-call and tool-call budgets through the real CLI and executor
with usage-reporting `FakeLlm` streams: a reached limit pauses the run before the next attempt,
attempts each below a limit add up to it, raising a limit lets the run continue, a limit of 0
starts nothing, limits not reached do not stop a run, the usage of a helper agent (`task` tool)
counts, a provider without usage still counts model calls, `status`/`watch`/`budget` show the
values, and older journals still load.

`git.rs` hat eigene Unit-Tests (legen ein echtes `git init`-Repo in einem Temp-Verzeichnis an,
committen mit der Laufzeit-Identität, mergen und lassen Merges bewusst konfliktieren) — offline
und deterministisch, kein Netz und keine globale `user.name`/`user.email`-Konfiguration nötig. Die
Repo-Fixture selbst (`init_repo_with_commit`) ist `pub` hinter `cfg(test)`/Feature `test-support`
und wird auch von `tests/runner.rs` und `tests/cli.rs` aufgerufen — eine Stelle statt dreier
Kopien, siehe `Cargo.toml` für die selbstreferenzierende Dev-Dependency, die das Feature während
`cargo test` freischaltet.
`runner.rs` deckt die vollständige Git-Isolation ab (§19, Abschnitt „Git-Isolation" oben): ein
Lauf ohne `--git-isolation` bleibt unverändert, ein erfolgreicher Versuch committet und erzeugt
das `GitCommit`-Artefakt, ein Versuch ohne Änderung committet nichts, ein gescheiterter Versuch
verwirft seine Änderungen und der nächste startet sauber, der Agent arbeitet in einem eigenen
Worktree und lässt den Arbeitsbaum des Bedieners in Ruhe, ein abhängiges Item liest das Artefakt
seines Vorgängers aus dem Worktree heraus mit dem echten `read_file`, ein unsauberer Arbeitsbaum
wird vor dem ersten Versuch abgelehnt, zwei Items mit unterschiedlichen Dateien werden vom Integrations-Item
gemergt, und zwei Items mit einem echten Konflikt lassen die Integration scheitern (Lauf endet
`Blocked`, Konfliktdatei in der Fehlermeldung, Arbeitsbaum danach sauber und zurück auf dem
Ausgangsbranch).

Befund 1 der Handprobe (Ausgangsbranch übersteht einen harten Prozessabbruch) hat eigene Tests:
`journal.rs` prüft, dass ein Journal ohne `base_branch`-Feld weiter lädt (`None`, exakt das
Verhalten vor dieser Korrektur) und dass `base_branch` einen Neustart des Stores übersteht (steht
im Journal, nicht nur im Speicher). `cli.rs` stellt den Fußabdruck eines vor den Worktrees hart
abgebrochenen Laufs nach, indem der Item-Branch über die Test-Fixture `git::ensure_item_branch` im
Arbeitsbaum ausgecheckt wird, und deckt beide Fälle ab: ein Item-Branch DIESES Projekts wird beim nächsten `run` automatisch auf den Ausgangsbranch
zurückgeholt, ein FREMDER Branch bleibt stehen und `run` warnt nur.

Befund 2 der Handprobe (Laufzeitgrenze für Schwarm-Items aus dem Vorhabenbudget) hat Tests in
beiden betroffenen Crates: `agentkit_app::work_swarm` selbst (drei reine Unit-Tests für
`swarm_item_max_runtime_secs` — Restlaufzeit übernommen, Fallback-Konstante ohne Budget, eine
erschöpfte Restlaufzeit auf mindestens eine Sekunde geklemmt) und `agentkit_app/tests/work_swarm.rs`
(ein Schwarm ohne Konsens-Aktivität läuft mit `remaining_wall_secs = Some(1)` in
`CompletionReason::MaxRuntimeReached`, das auf den Sentinel `"(max_steps erreicht)"` abgebildet
wird — eine sehr kleine Grenze statt echter Minuten, damit der Test nicht selbst am Fallback-Wert
900s hängen bleibt, käme die Verdrahtung nicht an).
