# agentkit-swarm

Ein Actor-basiertes Agent-to-Agent-System auf [`agentkit`](../agent_framework_rs). Kernprinzip:

> **Ein Schwarm-Agent ist ein normaler `agentkit::Agent`, der exklusiv von einem Actor besessen wird. Der Actor fügt Mailbox, Identität und Peer-Kommunikation hinzu, ohne den Agent-Loop zu verändern.**

Es gibt keinen zentralen Agenten, der die Zusammenarbeit semantisch steuert: Agenten kommunizieren peer-to-peer über Tools, jeder besitzt eine eigene Mailbox, keiner greift auf den Zustand eines anderen zu. Der Agent-Kern (`agent_framework_rs`) bleibt vollständig unverändert — `agentkit_swarm` hängt von `agentkit` ab, nie umgekehrt.

Ein Schwarm kann **statisch** in Rust gebaut werden (Schnellstart unten) oder **dynamisch zur Laufzeit** von einem Agenten selbst — dafür gibt es das `swarm`-Tool ([eigener Abschnitt](#dynamischer-schwarm-zur-laufzeit--das-swarm-tool)), das in der `agentkit`-Executable ab Werk verdrahtet ist.

## Architektur

```text
SwarmRuntime (Builder → Start → Monitor → Shutdown)
    │  erstellt Mailboxes, verteilt erlaubte ActorRefs, injiziert Tools
    ▼
AgentActor "architect"        AgentActor "developer"        AgentActor "tester"
├── Agent (LLM-Loop, Memory)  ├── Agent                     ├── Agent
├── Mailbox (bounded)         ├── Mailbox                   ├── Mailbox
└── erlaubte Peers ───────────┴──── swarm_send / reply ─────┘
                                     │
                 swarm_propose / swarm_vote
                                     ▼
                              CompletionActor (zählt Votes, kein LLM)

Zwei Event-Ebenen:  agentkit::EventBus   → AgentEvents (Steps, Tools, Deltas; source = Agent-ID)
                    SwarmEventBus        → SwarmEvents (Lifecycle, Zustellungen, Abschluss)
```

Ein Actor = ein OS-Thread = ein `&mut Agent`: pro Agent wird immer genau eine Nachricht gleichzeitig verarbeitet (nicht reentrant). Neue Nachrichten sammeln sich währenddessen in der Mailbox. Die Agent-Memory persistiert über alle Nachrichten — jeder Turn ist für den Agenten einfach die nächste User-Nachricht im `[SWARM MESSAGE]`-Format.

## Schnellstart

```rust
use agentkit_swarm::{CompletionPolicy, SwarmBuilder};

let handle = SwarmBuilder::new("coding-swarm")
    .agent("architect", architect)          // fertige agentkit::Agents (Move!)
    .agent("developer", developer)
    .agent("tester", tester)
    .connect_bidirectional("architect", "developer")
    .connect_bidirectional("developer", "tester")
    .completion(CompletionPolicy::Consensus { required_approvals: 2 })
    .mailbox_capacity(32)
    .max_messages(100)
    .build()?
    .start()?;

handle.send_initial("architect", "Finde und behebe die Race Condition im MCP-Client.")?;
let result = handle.join();                 // blockiert bis Konsens/Limit/Fehler
```

Nach `.agent(id, agent)` gehört der Agent der Laufzeit (Move-Semantik); ab `start()` besitzt ihn exklusiv sein Actor-Thread.

Lauffähige Beispiele liegen in [`examples/`](examples/README.md) — alle offline, ohne Key. Wer wissen will, **wann** sich ein Schwarm überhaupt lohnt, fängt bei diesen dreien an:

| Beispiel | Grund für einen Schwarm |
|---|---|
| `parallel_research_swarm` | **Zeit** — drei Spezialisten arbeiten echt gleichzeitig (ein Actor = ein OS-Thread); das Beispiel misst 1350 ms Arbeit in ~600 ms Wanduhrzeit |
| `red_team_swarm` | **Qualität** — der Abschluss hängt an einem Quorum, das der Autor nicht selbst öffnen kann: die erste Fassung fällt durch |
| `codemod_swarm` | **Durchsatz** — echte Datei-Werkzeuge im geteilten Workspace, disjunkt aufgeteilt, mit eigenem Prüfer |

Dazu die Mechanik-Beispiele: `discussion_swarm` (Broadcast & Konsens), `dev_team_swarm` (Ketten-Topologie), `dynamic_swarm` (das `swarm`-Tool) und `openai_swarm --features openai` (echtes LLM).

## Nachrichtenmodell & Tools

The agent sees the swarm only through its tools; the `AgentActorRef`s are inside the tool closures. A member gets only the tools it can use: `swarm_propose` and `swarm_vote` only in a swarm that votes, `swarm_submit` only as the deciding member, the `board_*` tools only with a board, and none for talking where the members are not connected. `from` setzt immer die Closure — ein Agent kann sich nicht als anderer ausgeben. Alle Sendepfade sind fire-and-forget: das Tool liefert sofort ein Status-JSON, Antworten treffen später als neue Nachrichten ein.

| Tool | Zweck |
|---|---|
| `swarm_peers` | List the neighbours: `{"peers": ["architect", "tester"], "descriptions": {"tester": "Checks …"}}`. A member without a description is only in `peers`; without any there is no `descriptions`. Set one with `SwarmBuilder::describe(id, text)` or `agenten[].beschreibung`; it is cut to one line of 160 characters, or less with very many neighbours. The system prompt of a member is never shown |
| `swarm_send` | Nachricht an einen Nachbarn (`to`, `content`, `kind?`, `correlation_id?`) |
| `swarm_reply` | Dem Absender der gerade bearbeiteten Nachricht antworten |
| `swarm_broadcast` | Nachricht an alle Nachbarn (jede Zustellung zählt gegen das Limit) |
| `swarm_propose` | Abschluss vorschlagen (geht an Peers **und** CompletionActor) |
| `swarm_vote` | Über den Vorschlag eines ANDEREN Mitglieds abstimmen (geht **nur** an den CompletionActor — **außer** bei Ablehnung, siehe unten) |
| `swarm_submit` | Submit the result of the swarm and end it (only the deciding member) |
| `board_add`, `board_read` | Post a task, a finding or a question on the shared board; read it |
| `board_claim`, `board_update` | Take an open task (atomic); finish it, give it back, or answer a question |

Statuswerte im Tool-Ergebnis (`DeliveryResult`): `zugestellt`, `postfach_voll` (retryable), `empfaenger_weg`, `nicht_erlaubt`, `limit_erreicht`, `schwarm_beendet` — weiche Fehler als Werte, das Modell korrigiert sich selbst. Bei `limit_erreicht` kommt ein `hinweis` dazu, der auf den budgetfreien Abschluss über `swarm_propose` verweist. Topologie ist als **Capability** umgesetzt: wer keinen `ActorRef` bekommen hat, kann nicht senden — stärker als jede Laufzeitprüfung.

Sonderfall Kickoff: die Initialaufgabe kommt von der Laufzeit (`from: "runtime"`), und die steht in keiner PeerDirectory — ein `swarm_reply` darauf *kann* nicht ankommen. Der gerenderte Prompt der Initialaufgabe nennt deshalb `swarm_send`/`swarm_broadcast`/`swarm_propose` statt `swarm_reply`, und ein Reply darauf liefert den erklärenden Status `initialaufgabe_ohne_absender` statt eines irreführenden `nicht_erlaubt`.

## Completion & Limits

Der Schwarm endet deterministisch, nie „semantisch":

- **Three rules** (`CompletionPolicy`): `Consensus` is a vote and works as described below. `Decider { agent }`: one member submits the result with `swarm_submit`, which ends the swarm. `Collect`: the members have no connections, each one works on its own part, and the final answer of its turn is that part; the swarm ends once all parts are in, and the caller combines them. The part of a failed turn is marked as failed instead of blocking the others.
- **A decider is reminded.** If no member works any more and nothing was submitted, the runtime asks the deciding member for the result. After three reminders without any progress in between, the swarm ends with `Idle`. If the work never reached it, the reminder contains the task, and it names the members without a result (also `ohne_beitrag` in the tool result, `SwarmResult::without_result`). This also works at the message limit, because messages of the runtime are free of the budget.
- **Konsens**: `CompletionPolicy::Consensus { required_approvals }` — der CompletionActor zählt zustimmende Votes je Proposal (doppelte Stimmen desselben Agenten zählen einfach). Votes und Proposal-Einreichung sind budgetfrei, damit der Abschluss nicht am Nachrichtenlimit scheitert.
- **Abstimmungsfrist** (`vote_window`, Default 20 s): Das Erreichen des Quorums beendet den Schwarm NICHT sofort. Danach werden weiter Stimmen gesammelt, bis entweder jedes Mitglied vorgeschlagen oder abgestimmt hat (votes on a rival proposal do not stand in for a silent member) oder die Frist abläuft; dann gewinnt der **bestunterstützte** Vorschlag, nicht der schnellste. Ohne die Frist entschied die allererste Stimme: in einem echten Lauf mit drei Mitgliedern (Quorum 1) trafen danach noch zwei Vorschläge und drei Stimmen ein, darunter sämtliche des Mitglieds, das am meisten gearbeitet hatte. `Duration::ZERO` stellt das alte Verhalten wieder her.
- **Vote withdrawal**: a member's latest vote on a proposal counts. Calling `swarm_vote` again on the same proposal with `approve=false` withdraws an earlier approval (`SwarmResult::proposals` then no longer lists it); `approve=true` approves again. This works only until the decision: once `SwarmCompleted` is published, the decision is final. If a withdrawal leaves no proposal at quorum, the vote window stops and the next approval that reaches quorum starts a new one. A withdrawal that arrives after an expired window is too late: the window decides first. Several `swarm_vote` calls in one model response apply in call order, also with parallel tools (`ToolRegistry::declare_sequential`). Re-voting adds no new tool and no new message kind.
- **Ablehnung geht an den Urheber zurück** (`MessageKind::Critique`, budgetfrei). Eine Stimme geht sonst ausschließlich an den CompletionActor — der Vorschlagende erführe also nie, DASS und WARUM er abgelehnt wurde, und eine Protokollregel „arbeite die Einwände ein" wäre eine Anweisung zu etwas Unmöglichem. Jedes Mitglied merkt sich dafür die Urheber der Vorschläge, die es gesehen hat (`SwarmToolContext::gesehene_vorschlaege`); das Tool-Ergebnis meldet unter `einwand_an_urheber` unterscheidbar `zugestellt`, `kein_nachbar` (Urheber außerhalb der Topologie), `urheber_unbekannt` oder `entfällt` (bei Zustimmung gibt es nichts zuzustellen). In einem echten Lauf ging so eine von zwei Ablehnungen verloren — sichtbar nur, weil der Status den Unterschied benennt. Erst damit ist die Ablehnung eine Runde und keine Sackgasse — der bis dahin gemessene Effekt war, dass Mitglieder pauschal zustimmten, weil ein Nein den Schwarm nur ins Limit laufen ließ.
- **Limits**: `max_messages` (globales Zustellbudget über einen geteilten Zähler, kein zentraler Router; gezählt werden nur **erfolgreiche** Zustellungen — abgewiesene, z. B. `postfach_voll`, werden erstattet), `max_hops` (Länge einer Reply-/Send-Kette), `mailbox_capacity` (Backpressure).
- **No runtime limit by default, an idle limit instead.** `max_runtime` is optional and OFF by default: a swarm may work as long as it likes, as long as it works. The scarce resource is the model quota, not wall-clock time. The protection against hanging is `max_idle` (default 300 s): if the members fall silent without proposing, no other end applies (no consensus, no exhausted budget) and `join()` would wait forever. Idle means "nothing in progress AND no event": a member in an LLM stream publishes no swarm events, and a pure silence detector would take it for inactive. A proposal that already has its quorum is kept: the swarm then ends with that consensus instead of `Idle`, without the rest of the vote window. If you need a hard deadline, set `max_runtime` or `max_laufzeit_s` yourself.
- **An exhausted message budget is a brake, not an emergency stop**: the first delivery over budget returns `limit_erreicht` and stops further sends, but does not end the swarm. The monitor waits until everything already delivered is processed (balance of `MessageQueued`/`TurnCompleted`); until then the swarm can still end by consensus through the budget-free `swarm_propose`/`swarm_vote`. Once nothing is pending, no further vote can come: a proposal that has its quorum wins at once, without the rest of the vote window, otherwise the swarm reports `MessageLimitReached`. If a turn hangs forever, `max_runtime` applies if set (see above), otherwise only the stop button remains.
- **Token and model-call limits** (`SwarmBuilder::max_tokens`, `SwarmBuilder::max_model_calls`, default off): optional limits on the model usage of all members together, next to the message budget. Tokens are input plus output tokens from the `token_usage` events. Model calls are counted per event source (each member and each helper): a streamed call is one `token_usage` event, but at least one per agent step, and every `complete()` call (compaction, fact extraction) is one `model_call` record (`agentkit::ModelCallCount`), so a provider that reports no usage is limited too; its streamed call counts as finished once the response produced a tool call, a final answer, an error or the end of the turn. Both are counted on the swarm's agent bus, so the helpers of a member count as well. Reached means `used >= limit` (for model calls: the finished calls make the limit, or more calls have started than it allows); the swarm then ends with `TokenLimitReached { used, limit }` or `ModelCallLimitReached { used, limit }` and running turns are cancelled. A proposal that has its quorum is kept: the limit stops the members, ends the vote window at once, and the swarm completes with that consensus. The votes cast when the limit was seen decide; a later vote or withdrawal changes nothing. After a consensus the limit only cuts the grace period short. The check runs on the monitor's 100 ms tick, while `join` runs, and calls in flight still report, so `used` may end somewhat above the limit. A limit of 0 lets no member begin a turn. There is no monetary limit: the crate has no price source.
- **Fehler**: Panict ein Actor-Thread, stoppt der Supervisor den ganzen Schwarm kontrolliert (`ActorFailure`). Ein fehlgeschlagener *Turn* (Abbruch, kein Stream, `max_steps`) stoppt dagegen nichts: `TurnCompleted { success: false }`, der Actor verarbeitet die nächste Nachricht.
- **Per-turn timeout** (`SwarmBuilder::turn_timeout`, default off): a member turn that runs longer than the limit is cancelled through the same cooperative cancel flag as a shutdown and reported as `TurnCompleted { success: false, timed_out: true }`. The member stays in the swarm and processes its next message normally. Cooperative means the agent stops at its next cancel check: a blocking tool call finishes first unless the tool reads the cancel flag itself. Without the option, turns are unbounded as before (`max_runtime` and `stop` remain the outer bounds).
- **Dead Letters**: abgelehnte Zustellungen, beim Shutdown gedrainte Mailboxen und Votes auf unbekannte Proposals landen im `SwarmResult` — nichts geht stillschweigend verloren. Sends NACH dem Abschluss sind davon ausgenommen: sie liefern `schwarm_beendet` und gelten nicht als Fehlzustellung. Ein Mitglied, das seinen Turn zu Ende bringt, während der Konsens schon steht, hat nichts falsch gemacht.
- **Ausklingen statt Abschneiden**: ein PLANMÄSSIGES Ende (Konsens, Nachrichtenlimit) lässt laufende Turns bis zu `QUIESCE_GRACE` (20 s) zu Ende laufen, bevor abgebrochen wird. Vorher riss der Konsens jeden gerade laufenden LLM-Stream mitten im Satz ab; im Trace stand ein „⛔ abgebrochen" direkt neben dem Erfolg und sah aus wie ein Fehler. Ausklingen gilt nur für Turns, die beim Abschluss schon LAUFEN: was noch ungelesen in einer Mailbox liegt, beginnt keinen Turn mehr und wird als Dead Letter abgelegt (`empfaenger_weg`). Ein Abbruch durch den Nutzer (`stop`) und ein Actor-Absturz klingen NICHT aus — dort ist Sofortigkeit der Zweck.

Deadlock-frei by construction: alle Sendepfade sind `try_send` (blockieren nie), volle Mailboxen erzeugen Dead Letters, und der Shutdown erreicht jeden Actor über den `recv_timeout`-Takt — selbst mit voller Mailbox. Einziger blockierender Send ist `send_initial` auf die garantiert leere Mailbox beim Kickoff.

## The board

Members share three things, on purpose kept apart:

| Layer | Holds | Lives |
|---|---|---|
| Private history | everything a member read, thought and received | as long as the swarm, only for that member |
| Board (`Board`, `SwarmBuilder::board`) | who does what, findings, open questions, results of tasks | as long as the swarm |
| Knowledge graph (`agentkit-graph`, if on) | durable knowledge | beyond the swarm |

The board does not push its content into every context: a message carries a short note about entries that others changed since the member's last turn, and `board_read` shows the rest. A swarm that ends without a result returns the board and the partial results. Limits: 200 entries, 4000 characters each.

**Task pool** (`SwarmBuilder::task_pool`, needs a decider): the decider posts tasks, and the runtime wakes one member without work per open task, first those whose last turn did not fail. Claiming is atomic, so a task has one owner. A member that gives a task back is not offered it again. If its owner fails or ends its turn without finishing, the task is open again; after three such claims, or if nobody takes it, it counts as failed. `swarm_submit` is refused while a task is open or taken.

## Dynamischer Schwarm zur Laufzeit — das `swarm`-Tool

Der Schnellstart oben ist die *statische* Variante: der Schwarm steht im Rust-Code. Mit
`add_swarm_tool` bekommt ein ganz normaler agentkit-Agent stattdessen **ein Tool**, mit dem
er sich seinen Schwarm zur Laufzeit selbst baut — Mitglieder, System-Prompts, Tool-Zugriff,
Topologie und Quorum kommen aus dem Modell. In der Executable ist das verdrahtet und wird auf
Wunsch zugeschaltet (das Schema des Tools kostet sonst in jedem Modellaufruf Tokens):

```bash
agentkit --swarm --tui   # der Agent im TUI kann jetzt Schwärme erzeugen
agentkit --tui           # ohne --swarm gibt es das Tool nicht (dauerhaft an: "swarm": true in config.json)
```

Verdrahtung als Bibliothek (siehe `../agentkit_app/src/lib.rs`):

```rust
use agentkit_swarm::{add_swarm_tool, SwarmLimits, SwarmToolConfig};

add_swarm_tool(&mut registry, SwarmToolConfig {
    run: run.clone(),          // Lauf-Kontext des Orchestrators: Bus + Stop-Knopf
    llm: llm.clone(),          // ein Modell für alle Mitglieder
    workspace: ws.to_string(),
    approve: Some(approve),    // Freigabe-Callback für run_shell
    shell_timeout: 120,
    skills: None,
    roles: Vec::new(),         // vordefinierte Rollen, im Spec per Name referenzierbar
    mcp: mcp.clone(),
    limits: SwarmLimits::default(),
});
```

Registrierung **vor** `AgentBuilder::build()`, und derselbe `RunHandle` an den Builder —
sonst sieht das Tool zur Laufzeit weder Bus noch Stop-Knopf (agentkits `RunHandle`-Vertrag).

Was das Modell schreibt (Tool-Argumente, gekürzt):

```json
{
  "auftrag": "Legt das Retry-Verhalten fest und einigt euch auf eine Empfehlung.",
  "topologie": "kette",
  "agenten": [
    {"id": "architekt", "system": "Du entwirfst die Lösung."},
    {"id": "kritiker",  "system": "Du suchst Schwachstellen.", "tools": "read_only"}
  ],
  "erforderliche_zustimmungen": 1
}
```

| Feld | Bedeutung |
|---|---|
| `auftrag` | the mission of the swarm; goes as the first message to `start_agent` (default: the first member), in a `baum` to every member |
| `agenten[].system` / `.rolle` | eigener System-Prompt oder Name einer vordefinierten Rolle (`--agents DIR`); eigener Prompt gewinnt |
| `agenten[].tools` | `read_only` (**Default**), `alle` oder Komma-Liste — dieselbe Schreibweise wie im Rollen-Markdown |
| `agenten[].charakter` | Urteilsstil NEBEN der Rolle: was ein Mitglied gewichtet, wie hartnäckig es nachbohrt, wann ihm etwas reicht. Steht am Ende des Prompts, direkt nach der Rolle. Bewusst als eigene Achse: in einem Freitextfeld beschrieb das Modell praktisch immer nur die Rolle. Der Belegmaßstab bleibt für alle gleich — der Charakter ändert die Gewichtung, nicht die Sorgfalt |
| `agenten[].beschreibung` | one line that the neighbours see in `swarm_peers`; default: the description of the `rolle` |
| `agenten[].strategie`, `.skills` | Strategie (Default `react`) bzw. Skills-Werkzeuge dazugeben |
| `agenten[].aufgabe` | this member's own part of the task; without it every member of a `baum` does the whole task |
| `topologie` / `verbindungen` | the shape, see the next table — or explicit pairs, which win over `mesh`, `kette` and `stern`; `baum` and `pool` have fixed connections |
| `abschluss`, `entscheider` | completion rule `abstimmung`, `entscheider` or `sammeln`, and who decides; without them the shape sets the rule. `erforderliche_zustimmungen` above 0 asks for a vote |
| `brett` | the shared board; on by default except where members vote or a member is alone |
| `arbeitskopien` | a working copy for each writing member of a `baum` or `pool` |
| `erforderliche_zustimmungen` | Quorum; **Obergrenze** sind die Nachbarn des am schwächsten verbundenen Mitglieds (ein Vorschlag geht nur an direkte Nachbarn — bei `mesh` also alle anderen, bei `kette`/`stern` weniger). **Default** ist die Mehrheit davon, nicht das Maximum: im Mesh wäre das Maximum Einstimmigkeit, und ein einziges enthaltenes Mitglied hätte jeden Konsens verhindert |
| `ergebnis_schema` | Gestalt des erwarteten GESAMTergebnisses (JSON oder Text). Steht im Prompt JEDES Mitglieds, das einen Abschluss-Vorschlag damit vollständig ausfüllen muss. Dringend empfohlen bei mehreren Perspektiven: ohne Schema kennt ein Mitglied nur seinen eigenen Teil und schlägt genau den als Abschluss vor — beobachtet als zwei konkurrierende Teilvorschläge statt einer Synthese |
| `max_nachrichten`, `max_laufzeit_s` | eigene Limits, gedeckelt auf `SwarmLimits`; Default von `max_nachrichten` sind **120 Zustellungen je Mitglied** (ein Broadcast kostet eine Zustellung pro Nachbar, im Mesh also n-1 je Turn — ein fester Wert hätte mit jedem Mitglied weniger Turns erlaubt) |

| Shape | Connections | Ends with | For |
|---|---|---|---|
| `mesh` (default) | everyone with everyone | vote | debate, review, disputed decisions |
| `kette` | in order | the last member submits | fixed steps |
| `stern` | the first with all others | the first member submits | a coordinator with specialists |
| `baum` | none | all parts are collected | a large problem with independent parts |
| `pool` | everyone with everyone | the first member submits once no task is open | many independent tasks |
| `verbindungen` | the given pairs | vote | anything else |

**Trees.** A member of a `baum` has a `swarm` tool of its own while levels are left (`SwarmLimits::max_depth`, default 2, at most 3) and the tree may still start agents (`max_tree_agents`, default 24, counted over the whole tree of one call). Its members are named `parent/child` and never get more coding tools than the parent. Token and model-call limits of the outermost swarm count every level.

**Working copies.** With `arbeitskopien`, every writing member works in a directory of its own outside the workspace. It holds the files of the whole repository as they are, uncommitted and untracked ones included. At the end the changes are applied to the workspace one member after another, uncommitted; changes in different places of the same text file are combined. If a member's changes do not fit, none of them is applied: the copy stays and the result names it as `kept_in`, under `arbeitskopien`. Limits:

- Files Git ignores (`target/`, `.env`) are missing in a copy and are not taken over at the end. The result names those a member wrote under `left_out` (the first 15, with the total); once the changes are merged, they are deleted with the copy. The same holds for the history of a repository a member created; its files arrive.
- Nothing behind a symbolic link is copied or changed, only the link itself.
- After a stop, what the members wrote so far is merged as well.
- A copy is not a Git repository, so `git_*` tools and `git` in the shell do not work there. Submodules and nested repositories are missing.
- Background shells that a member started in its copy end with the swarm, before the changes are applied. The result names the commands that still ran under `stopped_shells`.
- `/undo` covers neither merged changes nor what a member writes to `--add-dir` from its copy. Language servers are off in the copies.
- Kept copies are in the system's temporary directory. After a killed process all copies of its swarm stay there.

**Prescribed by the user.** `add_swarm_tool_with_preset` (in the executable `--swarm-spec FILE`) takes a JSON object with any keys of this table. They win over what the model writes and disappear from the tool's schema. Swarms inside a tree are not affected.

Das Ergebnis enthält neben dem Text des Gewinners auch die **Abstimmung**: alle eingereichten Vorschläge mit Urheber, Zustimmenden und der Angabe, welcher angenommen wurde (`SwarmResult::proposals`, im Tool-JSON unter `abstimmung`). Ohne das ist ein Lauf nicht nachvollziehbar — in einem echten Lauf reichten ZWEI Mitglieder konkurrierende Vorschläge ein, ein drittes arbeitete am meisten und stimmte nie ab; im Ergebnis stand davon nichts.

The call **blocks** until the swarm ends and returns JSON with German keys:
`{"status":"konsens","ergebnis":"…","zustimmungen":1,"turns":{…},"nachrichten":4,"unzustellbar":0}`,
or the status `entschieden` with `ergebnis` and `entschieden_von`, `gesammelt` with `beitraege`,
or `nachrichtenlimit`, `laufzeitlimit`, `token_limit`, `model_call_limit`,
`leerlauf`, `actor_fehler` or `abgebrochen` together with a `hinweis` and, if there are any, the
proposal texts or `teilergebnisse` and the `brett`.
Fehlerhafte Spezifikationen sind **weiche Fehler** (`ERROR: …`), das Modell korrigiert sich selbst.

Grenzen, die nicht verhandelbar sind (`SwarmLimits`, Default): höchstens 6 Mitglieder,
höchstens 2000 Zustellungen (Regelwert: 120 je Mitglied), 300 s Leerlauf (eine
Gesamtlaufzeit gibt es ab Werk nicht, siehe „Completion & Limits"), höchstens 20
Abschluss-Vorschläge je Mitglied und so viele Loop-Schritte je Nachricht wie ein
Sub-Agent (`SUBAGENT_MAX_STEPS`). **No recursion, except in a tree:** a member's
registry is built from the coding tools and holds neither `swarm` nor `task`, the same
invariant as for agentkit's sub-agents. Only a member of a `baum` gets `swarm`, within the limits above. Gebaut wird sie
mit `build_member_tools` (`src/member.rs`): Coding-Tools mit eigenem Run-Handle, dann
MCP, Frontend-Tools und Skills, zuletzt `--dry-run`. All members
share **one** workspace; the `read_only` default is the answer to that, and `arbeitskopien` for several writers.

`SwarmLimits::max_tokens` and `SwarmLimits::max_model_calls` (default `None`, no limit)
set a token and a model-call limit for every swarm the tool starts (see "Completion &
Limits"). Only the application that registers the tool sets them (the `agentkit`
executable from `swarm_max_tokens` and `swarm_max_model_calls` in `config.json`); the
tool schema has no parameter for them, so the model can neither choose nor raise them. With a limit set, each swarm's members publish on a bus of their own
and the tool relays their events to the run's bus: the limit counts only that swarm's calls,
not the orchestrator's other calls or those of a second swarm started in parallel.

Lauffähig ohne Netz: `cargo run --example dynamic_swarm`.

## Bewusste Design-Entscheidungen

Dieses Crate ist **kein Port** — es gibt kein Python-/C#-Gegenstück, das Design stammt aus dem agentkit_swarm-Designdokument. Abweichungen und Festlegungen, die erklärungsbedürftig sind:

- **A vote is not the default everywhere.** `kette` and `stern` have a natural decider, and a vote there only cost turns. They end when that member submits; `"abschluss": "abstimmung"` brings the vote back.
- **Collecting forbids connections.** A member's part is the answer of its one turn. A message after that would reach a member whose part is already taken, so the build refuses the combination.
- **The voting protocol of a member is unchanged German text**, the protocols of the other rules (`src/protocol.rs`) are new and English. Rewording a prompt changes behaviour and has to be measured.
- **Nested swarms publish on the bus of the swarm around them.** That is how its limits count them without a second mechanism. IDs in the form `parent/child` keep the event sources apart, so `/` is not allowed in the IDs of a tree.
- **Working copies are plain directories, not Git worktrees** (`src/copies.rs`). A swarm starts without an approval for its Git calls, so the repository's configuration must not start programs. With worktrees it could: through filters only a worktree sees, a lazy fetch, or a `.git` entry the member replaced. Now Git only lists names, through `CodingTools::git_query`, always with the repository of the workspace, and the swarm compares and copies files itself. The price is that members have no Git in their copy.
- **Long results are shortened by the swarm, evenly.** The agent keeps about 16,000 characters of a tool result and cuts out the middle. Whole parts of a tree, proposals of a failed vote or tasks of a board would vanish unnoticed. So all parts together get at most 12,000 characters, counted as JSON and less if the other fields are long; in a tree each member is told its share; of more than 16 proposals only the number of the others is given; and `board_read` shows a long board in pages with shortened texts and single entries in full.

- **Threads & Channels trotz Guidelines §4.** Die Guidelines verbieten Nebenläufigkeit „auf Vorrat" — hier ist das Actor-Modell der konkrete heutige Bedarf: ein Actor = ein Thread = ein `&mut Agent` ist zugleich das Nicht-Reentranz-Argument (keine Mutexe um Agenten, keine verschachtelten Runs, deterministischer Verlauf pro Agent). Kein Tokio, kein Async-Framework: agentkit ist durchgehend synchron, ein async Actor-System müsste den Agenten permanent über `spawn_blocking` schieben.
- **Sentinel-basierte Turn-Fehlererkennung.** `Agent::run_on_bus` liefert `String`, kein `Result`; die Rückgaben `"(abgebrochen)"`, `"(keine Antwort)"` und `"(max_steps erreicht)"` sind agentkits stabile Verhaltenskontrakte. Exact-Match darauf ist die einfachste robuste Erkennung; das theoretische Restrisiko (ein Modell antwortet wortwörtlich so) ist akzeptiert. Die Alternative — ERROR-Events vom geteilten Agent-Bus nach `source` filtern — wäre schwerer und racy.
- **`recv_timeout`-Polling statt Sender-Drop als Shutdown-Signal.** Peer-Refs leben in den Tool-Closures der anderen Agenten; alle Sender zu droppen ist unmöglich, und ein `Shutdown`-Kommando passt nicht in eine volle Mailbox. Der 100-ms-Takt ist die langweilige Antwort, `Shutdown` bleibt der schnelle Pfad.
- **`default = []` statt `default = ["openai"]`** (Abweichung vom Designdokument): Repo-Konvention „offline by default" — `cargo test` läuft ohne HTTP/TLS-Abhängigkeiten; `openai`/`ctxman` werden nur an agentkit durchgereicht.
- **Tool descriptions are moving to English**: the repository's language rule now asks for English in new and changed text. Descriptions that were rewritten since (for example `swarm_vote`) are English; untouched ones are still German until they change. Identifiers stay English as before.
- **Kein `panic = "abort"`** im Release-Profil (anders als agentkits eigenes Profil): der Supervisor erkennt Actor-Panics über Thread-Unwinding.
- **`DeliveryResult::LimitReached`** als fünfte Variante (das Designdokument nennt vier): hält das Status-JSON ehrlich, statt das Limit unter `NotAllowed` zu verstecken.
- **Broadcast-Budget pro Zustellung**: `max_messages` deckelt echten Traffic, nicht logische Nachrichten — und nur erfolgreichen: fehlgeschlagene Zustellversuche geben ihr Budget zurück. Weil die Einheit damit eine Zustellung ist und nicht eine Konversation, muss der *Default* mit der Mitgliederzahl skalieren (`MESSAGES_PER_AGENT = 120`): im Mesh kostet jeder Turn n-1, ein fester Wert hätte den Spielraum je Mitglied mit jedem zusätzlichen Mitglied gedrittelt. Die harte Obergrenze (`SwarmLimits::max_messages`) bleibt fest.
- **Erschöpftes Budget bremst, es tötet nicht.** Die erste Zustellung über Budget setzt nur eine Flagge; der Monitor beendet den Schwarm erst, wenn nichts Zugestelltes mehr aussteht. Vorher publizierte der Sendepfad sofort `SwarmCompleted{MessageLimitReached}` — damit brach der Shutdown jeden laufenden Turn ab und verwarf alle Mailboxen als Dead Letters, also genau die Arbeit, die das Budget gerade bezahlt hatte, und der Orchestrator bekam statt eines Ergebnisses einen Hinweistext. Ausstehende Arbeit wird über die Bilanz `MessageQueued` minus `TurnCompleted` gezählt (abgewiesene Zustellungen publizieren beides nicht, die Bilanz geht auf); ein hängender Turn läuft in `max_runtime`.
- **Peer-Kopien eines `swarm_propose` sind budgetfrei**, nicht nur der Weg zum CompletionActor. Abstimmen kann nur, wer den Vorschlag sieht — schluckte das Limit die Kopien, wäre der Abschluss ausgerechnet am Limit unmöglich. Missbrauch bleibt begrenzt: jede Kopie muss weiterhin in eine endliche Mailbox passen, jedes Mitglied darf höchstens 20 Vorschläge einreichen (siehe oben), und `max_runtime` ist — sofern gesetzt — die äußere Schranke.
- **Die eigene Stimme zählt nicht.** Ein Vorschlag braucht die Zustimmung ANDERER: `swarm_vote` auf den eigenen Vorschlag liefert den weichen Status `eigener_vorschlag` samt Hinweis, stattdessen über den Vorschlag eines anderen Mitglieds abzustimmen, und der CompletionActor zählt eine solche Stimme weder als Zustimmung noch als „hat geantwortet". Vorher öffnete der Vorschlagende das Quorum selbst — bei Quorum 1 (Zweier-Schwarm, Dreier-Mesh) stand der Konsens, ohne dass irgendjemand geprüft hatte. Am Zweier-Schwarm ändert sich sonst nichts: eine Stimme des anderen schließt ab.
- **Gleichstand gewinnt der frühere Vorschlag** (kleinere Nachrichten-Sequenz). Die Vorschläge liegen in einer `HashMap`; ohne Tie-Break entschied deren Iterationsreihenfolge, derselbe Lauf konnte also verschieden ausgehen.
- **Höchstens 20 Abschluss-Vorschläge je Mitglied** (`tools::MAX_PROPOSALS_PER_AGENT`), danach der weiche Status `vorschlagslimit_erreicht`. Vorschläge und Ablehnungen sind budgetfrei und setzen den Hop-Zähler zurück; ohne `max_runtime` hielt deshalb nichts eine Schleife „Vorschlag — Ablehnung — neuer Vorschlag" auf. Die Grenze liegt bewusst weit über dem, was ein arbeitender Schwarm braucht. Abstimmen bleibt unbegrenzt möglich.
- **Ein verworfenes `SwarmHandle` stoppt seinen Schwarm** (`Drop` setzt Stop-Flag und Abbruch). Die Actors halten die Sender ihrer Nachbarn selbst, ohne `join`/`stop` liefen ihre Threads sonst bis zum Prozessende. Kein Join im `Drop`: wer das Ergebnis will, ruft `join`/`stop`.
- **Nach dem Abschluss beginnt kein Turn mehr.** Das Ausklingen zählt laufende Turns (`TurnStarted` minus `TurnCompleted`), nicht zugestellte Nachrichten. Vorher arbeiteten die Mitglieder nach dem Konsens bis zu 20 s lang ihre Mailboxen weiter ab — frische LLM-Turns, deren Sends alle `schwarm_beendet` bekamen. Grund, Gewinner und Abstimmung im Ergebnis bleiben gleich; die Turn-Zahlen enthalten diese Nacharbeit nicht mehr, und was liegen blieb, steht in den Dead Letters.
- **Nur die erste Ablehnung eines Vorschlags geht als Einwand an den Urheber.** Lehnt dasselbe Mitglied denselben Vorschlag erneut ab, zählt die Stimme weiter, `einwand_an_urheber` meldet aber `bereits_zugestellt`. Der Einwand ist budgetfrei und setzt den Hop-Zähler zurück; wiederholt zugestellt konnten sich zwei Mitglieder damit ohne jede Bremse gegenseitig wecken.
- **Token and model-call limits stop hard; the message budget only brakes.** An exhausted message budget lets delivered work finish, because that work is already paid for. A usage limit is about the cost of model calls, and every turn allowed to finish would spend more of exactly that. So a usage limit ends the swarm like `max_runtime`: running turns are cancelled, without the grace period of a consensus. A limit reached during that grace period cuts it short but keeps the consensus as the reason, and a proposal that has its quorum when the limit is seen wins as well, without the rest of the vote window: the step that reaches the limit is often the one that proposes or votes. The limits are counted on the agent bus rather than per member, because a member's helpers cost the same and publish there; a bus shared with agents outside the swarm counts their calls too, which ends the swarm early rather than late (the `swarm` tool therefore gives each limited swarm a bus of its own). `SwarmResult` has no usage totals yet; the reason carries the numbers that ended the run.
- **Eine Erstattung löscht die Erschöpft-Flagge des Budgets.** Sonst genügte ein Sender, der zwischen Verbrauch und Erstattung eines anderen am Limit abprallte, um den Schwarm mit `nachrichtenlimit` zu beenden, obwohl wieder Budget frei war.
- **Quorum über den kleinsten Knotengrad statt je Vorschlagendem, und die Mehrheit davon statt des Maximums.** Abstimmen kann nur, wer einen Vorschlag sieht, und `swarm_propose` stellt ihn ausschließlich den direkten Nachbarn zu. Die *Obergrenze* ist deshalb der kleinste Knotengrad des Graphen — so ist das Quorum erfüllbar, ganz gleich wer vorschlägt, und ein Schwarm läuft nie stumm bis zur Laufzeitgrenze. Der *Default* ist die Mehrheit davon: im Mesh ist der Knotengrad `n-1`, das Maximum als Default hieß also Einstimmigkeit, und ein einziges Mitglied, das sich enthält oder gerade in einem langen Turn steckt, machte jeden Konsens unmöglich — der Schwarm lief zwangsläufig in ein Limit statt in ein Ergebnis. Einstimmigkeit bleibt über `erforderliche_zustimmungen` anforderbar. Bewusst in Kauf genommen: bei `stern` gilt für den gut verbundenen Nabe dieselbe niedrige Schwelle wie für ein Blatt, und ein per `verbindungen` isoliertes Mitglied (Grad 0) senkt das Quorum für alle auf 0. Die genaue Variante wäre ein Quorum je Vorschlagendem im CompletionActor (dem `msg.from` vorliegt); das kostet einen Grad-Map-Durchstich durch die Completion-Policy und ist erst nötig, wenn jemand nicht-vermaschte Topologien wirklich fährt.
- **Die Initialaufgabe ist kein Reply-Ziel.** `send_initial` setzt `from: "runtime"`, und die Laufzeit steht in keiner `PeerDirectory` — ein `swarm_reply` darauf kann strukturell nicht ankommen. Das Mitgliedsprotokoll verlangt aber „antworte nie ins Leere"; der Kickoff führte das Startmitglied damit ausgerechnet bei seiner ersten Nachricht in den einen Sendepfad, der nicht funktionieren *kann*. Statt „runtime" künstlich zu einem Peer zu machen (das hieße: ein Mitglied könnte an die Laufzeit senden, die niemanden hat, der zuhört), rendert der Kickoff einen eigenen Hinweis und `swarm_reply` liefert darauf den erklärenden Status `initialaufgabe_ohne_absender`.
- **`join_with_cancel` statt eines zweiten Abbruchpfads.** Das `swarm`-Tool blockiert im Tool-Thread des Orchestrators; der Stop-Knopf des Nutzers (Esc im TUI) muss dort ankommen. Die Prüfung sitzt im vorhandenen 100-ms-Takt des Monitors — vor Laufzeit- und Fehlerprüfung, damit ein extern gestoppter Schwarm `Stopped` meldet und nicht zufällig `MaxRuntimeReached`. `join()` ist derselbe Loop mit `None`.
- **Schwarm-Verkehr wird auf VORHANDENE `AgentEvent`-Typen gespiegelt** (`tool_result` namens `"schwarm"`, `source` = Agent-ID), statt einen neuen Event-Typ einzuführen. Ein neuer Typ ist in agentkit ein Verhaltenskontrakt: er zöge Änderungen im CLI-`Renderer` und im TUI nach sich, obwohl ein Tool-Ergebnis dieselbe Information trägt und im TUI schon richtig gerendert wird (`[coder] ↳ schwarm: …`).
- **`read_only` als Tool-Default der Mitglieder** — Abweichung von agentkits Rollen-Semantik, wo „kein `tools`-Feld" *alle* Tools bedeutet. Ein vom Modell erfundener Agent soll Schreibrechte nur bekommen, wenn sie ausdrücklich verlangt wurden; eine benannte Rolle bringt weiterhin ihre eigene Teilmenge mit.
- **`SwarmResult` bleibt serde-frei.** Das `swarm`-Tool formatiert sein Ergebnis-JSON selbst. Ein `Serialize` auf den Laufzeit-Typen hätte heute genau einen Nutzer und würde sie an ein Ausgabeformat binden.
- **`SwarmToolConfig::extra_member_tools` statt Vererbung der Orchestrator-Registry.** Ein dynamisch erzeugtes Mitglied baut seine Registry in `build_member` von Grund auf aus `CodingTools` — das ist die Nicht-Rekursions-Invariante (kein `swarm`, kein `task` in Mitgliedern) und bleibt so. Damit erbt ein Mitglied aber auch die *Frontend*-Tools des Erzeugers nicht, und mit dem Wissensgraphen (`agentkit-graph`) gab es erstmals eine Fähigkeit, die genau dort hingehört: ein Schwarm, dessen Erzeuger ein gemeinsames Gedächtnis hat, dessen Mitglieder aber nicht, ist das Gegenteil von dem, wofür ein Schwarm da ist. Die Naht ist deshalb eine Closure `(&mut ToolRegistry, &str)` — der Schwarm weiß nicht, was registriert wird, genauso wenig wie agentkit den Schwarm kennt. Die Agent-ID geht mit, damit ein Tool den echten Autor kennt (dasselbe Prinzip wie `from` bei `swarm_send`); aufgerufen wird sie VOR `dry_run_blocking`, damit `--dry-run` auch für sie gilt.
- **`build_member_tools` als öffentliche Baufunktion, und nur für die Registry.** Mitglieder entstehen an zwei Stellen: im `swarm`-Tool und im Schwarm-Executor von agentkit-work (`agentkit_app/src/work_swarm.rs`). Beide brauchen je Mitglied einen eigenen `RunHandle`, der an die Coding-Tools UND an den Agent-Builder geht — ein abweichender Handle am Agenten hieß, dass das Ende des Schwarms einen laufenden Shell-Befehl nicht beendet (#143). Die Funktion gibt den Handle deshalb nicht heraus, sondern nur zusammen mit der Registry über `MemberTools::into_builder`. Alles andere — woher die Tool-Teilmenge kommt, System-Prompt, Strategie, Budgets, ctxman — unterscheidet sich zwischen den beiden Erbauern bewusst und bleibt bei ihnen. Die Registry ist ein offenes Feld, weil das `swarm`-Tool unter `ctxman` nach dem Dry-Run noch `expand_context_ref` registriert.
- **Eine eigene Testdatei `tests/dynamic.rs`** (statt alles in `integration.rs`): sie bringt mit `PerAgentLlm` ein eigenes Test-Modell mit, das je Agent-ID skriptet — `FakeLlm` zählt Turns global, was bei nebenläufigen Actors nicht deterministisch ist. Erkannt wird der Fragesteller an der Zeile „Deine Agent-ID ist '…'" aus seinem System-Prompt; das braucht **keine** Test-Naht im Produktivcode.

## Nicht im Umfang

Tokio, Remote-Actors, Cluster, A2A-Protokoll, Actor-Restart mit Memory-Recovery,
Prioritäts-Mailboxen, Message-Persistenz, verteilte Konsens-Verfahren, mehrere gleichzeitige
Turns pro Agent.

**Dynamische Topologie** heißt hier weiterhin: ein *laufender* Schwarm ändert seine Topologie
nicht — die `PeerDirectory` jedes Agenten wird beim Start in Capabilities übersetzt und danach
nie neu gelesen. Dass pro `swarm`-Tool-Aufruf ein frisch spezifizierter Schwarm entsteht, ist
davon unberührt und ausdrücklich vorgesehen.

## Build & Test

```bash
cargo test  --manifest-path agentkit_swarm/Cargo.toml                       # offline, kein Netz
cargo test  --manifest-path agentkit_swarm/Cargo.toml --test dynamic        # nur das swarm-Tool
cargo build --manifest-path agentkit_swarm/Cargo.toml --features "openai ctxman"
cargo run   --manifest-path agentkit_swarm/Cargo.toml --example parallel_research_swarm
cargo run   --manifest-path agentkit_swarm/Cargo.toml --example red_team_swarm
cargo run   --manifest-path agentkit_swarm/Cargo.toml --example codemod_swarm
cargo run   --manifest-path agentkit_swarm/Cargo.toml --example discussion_swarm
cargo run   --manifest-path agentkit_swarm/Cargo.toml --example dynamic_swarm
```

Alle Beispiele und die Entscheidungshilfe „wann Schwarm, wann Sub-Agenten, wann Pipeline": [`examples/README.md`](examples/README.md).
