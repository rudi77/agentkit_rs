//! Tests für den Schwarm-Executor der Work-Runtime
//! (`agentkit_app::work_swarm`, Phase 6, §13 des `agentkit-work`-Konzepts).
//! Offline, mit einem PRO AGENT skriptierten LLM — Muster
//! `agentkit_swarm/tests/dynamic.rs::PerAgentLlm`: alle Schwarm-Mitglieder
//! teilen sich EIN `Arc<dyn Llm>`, und `agentkit::testing::FakeLlm` zählt
//! seine Turns global statt je Agent, was bei nebenläufigen Actors nicht
//! deterministisch wäre.
#![cfg(feature = "work")]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use agentkit::llm::{chunk_stream, Chunk, ChunkStream, Llm, Message};
use agentkit::{new_cancel, ApproveFn};
use agentkit_app::{DispatchingExecutor, SwarmWorkExecutor};
use agentkit_work::{
    AgentExecutor, AgentWorkPackage, CodingAgentExecutor, ExecutorKind, FailureInfo,
    VerificationPolicy, WorkItem, WorkItemKind, WorkItemStatus, WorkStore, WorkSubmission,
    WorkToolCtx,
};
use serde_json::Value;

// ------------------------------------------------------------------ Helfer

/// Wie `agentkit_swarm/tests/dynamic.rs::PerAgentLlm` — ein Skript je
/// Agent-ID, erkannt am System-Prompt ("Deine Agent-ID ist '…'", dieselbe
/// Zeile, die `work_swarm::SwarmWorkExecutor` jedem Mitglied mitgibt).
struct PerAgentLlm {
    scripts: Mutex<HashMap<String, VecDeque<Vec<Chunk>>>>,
    /// System-Prompt und angebotene Werkzeugnamen (sortiert) beim ERSTEN
    /// Aufruf je Mitglied — was ein Mitglied zu sehen bekommt.
    sicht: Mutex<HashMap<String, (String, Vec<String>)>>,
}

impl PerAgentLlm {
    fn new(scripts: Vec<(&str, Vec<Vec<Chunk>>)>) -> Arc<Self> {
        Arc::new(PerAgentLlm {
            scripts: Mutex::new(
                scripts
                    .into_iter()
                    .map(|(id, turns)| (id.to_string(), turns.into()))
                    .collect(),
            ),
            sicht: Mutex::new(HashMap::new()),
        })
    }

    /// System-Prompt und Werkzeugnamen, die ein Mitglied beim ersten Aufruf sah.
    fn sicht_of(&self, id: &str) -> (String, Vec<String>) {
        self.sicht
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_default()
    }
}

fn agent_id_from_system(system: &str) -> Option<String> {
    let rest = system.split_once("Deine Agent-ID ist '")?.1;
    Some(rest.split_once('\'')?.0.to_string())
}

impl Llm for PerAgentLlm {
    fn complete(&self, _messages: &[Value], _tools: Option<&[Value]>) -> Result<Message, String> {
        Ok(Message {
            content: Some("zusammengefasst".into()),
            tool_calls: Vec::new(),
        })
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        let system = messages
            .iter()
            .find(|m| m["role"] == "system")
            .and_then(|m| m["content"].as_str())
            .unwrap_or("");
        let Some(id) = agent_id_from_system(system) else {
            return Err("Prompt ohne Agent-ID — kein Schwarm-Mitglied?".into());
        };
        self.sicht
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_insert_with(|| {
                let mut namen: Vec<String> = tools
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                    .collect();
                namen.sort();
                (system.to_string(), namen)
            });
        let turn = self
            .scripts
            .lock()
            .unwrap()
            .get_mut(&id)
            .and_then(VecDeque::pop_front)
            .unwrap_or_default();
        Ok(chunk_stream(turn))
    }
}

/// Ein Workspace je Test (die Coding-Tools der Mitglieder legen ihn an).
fn workspace(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "agentkit_app_work_swarm_{name}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_str().unwrap().to_string()
}

fn swarm_item(template: &str) -> WorkItem {
    WorkItem {
        id: "W-1".to_string(),
        run_id: "R-1".to_string(),
        title: "Testitem".to_string(),
        description: "Beschreibung des Testitems.".to_string(),
        kind: WorkItemKind::Review,
        status: WorkItemStatus::Running,
        priority: 5,
        seq: 1,
        required_role: None,
        dependencies: vec![],
        acceptance_criteria: vec![],
        verification_policy: VerificationPolicy::None,
        verifies: None,
        claims_promoted: false,
        executor: ExecutorKind::Swarm {
            template: template.to_string(),
        },
        attempt_count: 0,
        max_attempts: 3,
        updated_at_ms: 0,
    }
}

fn single_agent_item() -> WorkItem {
    let mut it = swarm_item("discovery");
    it.executor = ExecutorKind::SingleAgent;
    it
}

/// `AgentWorkPackage`-Felder sind öffentlich (siehe `executor.rs`) — für
/// diese Tests reicht ein direkt gebautes Paket, ein ganzer `WorkState` wird
/// nicht gebraucht.
fn package(item: WorkItem, ws: &str) -> AgentWorkPackage {
    AgentWorkPackage {
        item,
        objective: "Testziel des Vorhabens.".to_string(),
        predecessor_artifacts: Vec::new(),
        previous_failures: Vec::<FailureInfo>::new(),
        workspace: ws.to_string(),
        max_steps: 20,
        graph_recall: None,
        remaining_wall_secs: None,
        read_roots: Vec::new(),
    }
}

fn tool_ctx(ws: &str) -> WorkToolCtx {
    WorkToolCtx {
        run_id: "R-1".to_string(),
        work_item_id: "W-1".to_string(),
        attempt_id: "A-1".to_string(),
        agent_id: "worker-1".to_string(),
        max_attempts: 3,
        artifacts_dir: std::path::Path::new(ws)
            .join(".agentkit")
            .join("work-artifacts"),
        submission: Arc::new(Mutex::new(None::<WorkSubmission>)),
        project_id: "demo".to_string(),
        repository_revision: None,
        gateway: None,
        verifies: None,
    }
}

fn allow_all() -> ApproveFn {
    Arc::new(|_: &str| true)
}

// ---------------------------------------------------------- SwarmWorkExecutor

/// Ein Schwarm-Versuch über die Vorlage `discovery`: das START-Mitglied
/// (`explorer-a`) schlägt einen Befund vor, `explorer-b` stimmt zu — der
/// Versuch endet über Konsens und liefert den Vorschlagstext samt
/// Zustimmungszahl zurück (der bindende Rückgabewert für den Runner).
#[test]
fn schwarm_versuch_liefert_bei_konsens_den_vorschlagstext() {
    let ws = workspace("konsens");
    let llm = PerAgentLlm::new(vec![
        (
            "explorer-a",
            vec![
                vec![Chunk::tool(
                    0,
                    "p1",
                    "swarm_propose",
                    r#"{"proposal":"Befund: X verursacht Y"}"#,
                )],
                vec![Chunk::text("Vorschlag eingereicht.")],
            ],
        ),
        (
            "explorer-b",
            vec![
                vec![Chunk::tool(
                    0,
                    "v1",
                    "swarm_vote",
                    r#"{"proposal_id":"msg-2","approve":true}"#,
                )],
                vec![Chunk::text("Zugestimmt.")],
            ],
        ),
    ]);
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(swarm_item("discovery"), &ws);

    let result = executor.execute(&pkg, tool_ctx(&ws), store, &mut |_ev| {});
    let answer = result.expect("ein Konsens-Versuch liefert Ok(...)");
    assert!(answer.contains("Befund: X verursacht Y"), "{answer}");
    assert!(answer.contains("Zustimmung"), "{answer}");

    std::fs::remove_dir_all(&ws).ok();
}

/// Die Ereignisse der Schwarm-Mitglieder erreichen `on_event` — die früher
/// dokumentierte MVP-Grenze („Mitglieder-Events gehen verloren") ist damit
/// aufgelöst. Das ist doppelt bindend: der Runner zählt in genau diesem
/// Callback Schritte und verlängert das Lease (`runner::run_attempt`), und der
/// Trace/Betrachter sieht sonst von einem Schwarm-Work-Item gar nichts.
#[test]
fn mitglieder_ereignisse_erreichen_den_runner_callback() {
    let ws = workspace("events");
    let llm = PerAgentLlm::new(vec![
        (
            "explorer-a",
            vec![
                vec![Chunk::tool(
                    0,
                    "p1",
                    "swarm_propose",
                    r#"{"proposal":"Befund steht"}"#,
                )],
                vec![Chunk::text("Vorschlag eingereicht.")],
            ],
        ),
        (
            "explorer-b",
            vec![
                vec![Chunk::tool(
                    0,
                    "v1",
                    "swarm_vote",
                    r#"{"proposal_id":"msg-2","approve":true}"#,
                )],
                vec![Chunk::text("Zugestimmt.")],
            ],
        ),
    ]);
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(swarm_item("discovery"), &ws);

    let mut events: Vec<agentkit::AgentEvent> = Vec::new();
    executor
        .execute(&pkg, tool_ctx(&ws), store, &mut |ev| {
            events.push(ev.clone())
        })
        .expect("ein Konsens-Versuch liefert Ok(...)");

    // 1. Die Turns der Mitglieder selbst, getaggt mit ihrer Agent-ID.
    assert!(
        events.iter().any(|e| e.source == "explorer-b"
            && matches!(&e.data, agentkit::EventData::ToolCall { name, .. } if name == "swarm_vote")),
        "kein tool_call von 'explorer-b' im Strom: {:?}",
        events.iter().map(|e| (&e.source, e.etype)).collect::<Vec<_>>()
    );
    // 2. Die Schwarm-Ebene selbst, strukturiert (wer schickte wem was).
    assert!(
        events.iter().any(|e| matches!(&e.data,
            agentkit::EventData::Structured { kind, .. } if kind == agentkit_swarm::SWARM_EVENT_KIND)),
        "keine strukturierten Schwarm-Ereignisse im Strom"
    );

    std::fs::remove_dir_all(&ws).ok();
}

/// Die Schwarm-Mitglieder erreichen `work_artifact` und `work_submit` — ohne
/// das könnte ein Schwarm sein Ergebnis nicht abliefern (Auftrag, „ohne das
/// ist Phase 6 wertlos"). Geprüft über eine ECHTE, erfolgreiche Nutzung
/// durch das Start-Mitglied, nicht nur über Tool-Präsenz: ein nicht
/// registriertes Tool würde hier als weicher „ERROR: unbekanntes Tool"-Text
/// zurückkommen und weder ein Artefakt noch eine Submission hinterlassen.
#[test]
fn schwarm_mitglieder_erreichen_work_artifact_und_work_submit() {
    let ws = workspace("work_tools");
    let llm = PerAgentLlm::new(vec![
        (
            "reviewer-a",
            vec![
                vec![Chunk::tool(
                    0,
                    "a1",
                    "work_artifact",
                    r#"{"kind":"analysis","filename":"befund.md","content":"Inhalt","summary":"Kurzfassung"}"#,
                )],
                vec![Chunk::tool(
                    0,
                    "s1",
                    "work_submit",
                    r#"{"summary":"Review abgeschlossen","criteria":[]}"#,
                )],
                vec![Chunk::tool(
                    0,
                    "p1",
                    "swarm_propose",
                    r#"{"proposal":"Angenommen"}"#,
                )],
                vec![Chunk::text("Vorschlag eingereicht.")],
            ],
        ),
        (
            "reviewer-b",
            vec![
                // `msg-1` ist die Initialaufgabe (`send_initial`); `work_artifact`
                // und `work_submit` erzeugen KEINE Schwarm-Nachrichten (sie
                // laufen nicht über `SwarmToolContext::new_message`) — der
                // Vorschlag von `reviewer-a` ist deshalb `msg-2`, genau wie im
                // Konsens-Test ohne Work-Tool-Aufrufe.
                vec![Chunk::tool(
                    0,
                    "v1",
                    "swarm_vote",
                    r#"{"proposal_id":"msg-2","approve":true}"#,
                )],
                vec![Chunk::text("Zugestimmt.")],
            ],
        ),
    ]);
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(swarm_item("review"), &ws);
    let ctx = tool_ctx(&ws);
    let submission_handle = ctx.submission.clone();

    let result = executor.execute(&pkg, ctx, store.clone(), &mut |_ev| {});
    assert!(result.is_ok(), "{}", result.unwrap_err());

    let snapshot = store.snapshot();
    let artifacts = &snapshot.artifacts;
    assert_eq!(artifacts.len(), 1, "genau ein Artefakt erwartet");
    assert!(artifacts.values().any(|a| a.summary == "Kurzfassung"));

    // `work_submit` schreibt in `ctx.submission` — das Feld wird von JEDEM
    // Mitglied geteilt (`WorkToolCtx::clone()` teilt den `Arc`), der Runner
    // liest es nach dem Versuch aus. Hier direkt geprüft, ohne den ganzen
    // Runner zu benötigen.
    let submission = submission_handle.lock().unwrap();
    assert_eq!(
        submission.as_ref().map(|s| s.summary.as_str()),
        Some("Review abgeschlossen")
    );

    std::fs::remove_dir_all(&ws).ok();
}

/// Ein unbekannter Vorlagenname liefert `Err` samt der erlaubten Namen —
/// kein Schwarm wird aufgebaut, kein LLM-Aufruf nötig.
#[test]
fn unbekannter_vorlagenname_liefert_fehler() {
    let ws = workspace("unbekannte_vorlage");
    let llm = PerAgentLlm::new(vec![]);
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(swarm_item("erfunden"), &ws);

    let err = executor
        .execute(&pkg, tool_ctx(&ws), store, &mut |_ev| {})
        .expect_err("unbekannte Vorlage muss scheitern");
    assert!(err.contains("erfunden"), "{err}");
    assert!(err.contains("discovery"), "{err}");
    assert!(err.contains("review"), "{err}");

    std::fs::remove_dir_all(&ws).ok();
}

/// Regressionstest zu Befund 2 der Handprobe: ein Schwarm-Item kannte bisher
/// keine Laufzeitgrenze aus dem Budget des Vorhabens (`SwarmWorkExecutor`
/// baute den Schwarm mit einem von `AgentWorkPackage` unabhängigen, festen
/// Wert). Weder Mitglied ruft hier `swarm_propose`/`swarm_vote` — der Schwarm
/// kommt nie zu einem Konsens und muss über die Laufzeitgrenze beendet
/// werden. `pkg.remaining_wall_secs = Some(1)` beweist, dass der Executor
/// diesen Wert tatsächlich als Grenze durchsetzt (eine sehr kleine Zahl statt
/// echter Minuten — `SWARM_ITEM_FALLBACK_MAX_RUNTIME_SECS` wäre 900s und
/// würde diesen Test eine Viertelstunde blockieren, käme die Verdrahtung
/// nicht an). Der `CompletionReason::MaxRuntimeReached` des Schwarms muss wie
/// ein Limit behandelt werden, nicht wie ein Absturz — derselbe Sentinel
/// (`"(max_steps erreicht)"`), den `runner::record_failure` schon für den
/// Einzelagenten am Schrittlimit kennt.
#[test]
fn zeitueberschreitung_wird_als_limit_klassifiziert_nicht_als_fehler() {
    let ws = workspace("timeout");
    let llm = PerAgentLlm::new(vec![("explorer-a", vec![]), ("explorer-b", vec![])]);
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let store = Arc::new(WorkStore::in_memory());
    let mut pkg = package(swarm_item("discovery"), &ws);
    pkg.remaining_wall_secs = Some(1);

    // Befund des Code-Reviews: OHNE die Verdrahtung an `pkg.remaining_wall_secs`
    // würde der Executor auf `SWARM_ITEM_FALLBACK_MAX_RUNTIME_SECS` (900s)
    // zurückfallen und `"(max_steps erreicht)"` trotzdem irgendwann liefern —
    // nur 15 Minuten später. Die reine Werteprüfung unten könnte diesen Test
    // also "richtig" bestehen lassen, selbst wenn die Verdrahtung kaputt wäre.
    // Die Wanduhr-Grenze macht genau das sichtbar: sie schlägt fehl, statt
    // eine Viertelstunde zu hängen.
    let start = std::time::Instant::now();
    let result = executor.execute(&pkg, tool_ctx(&ws), store, &mut |_ev| {});
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "sollte binnen ~1s über 'remaining_wall_secs' abbrechen, nicht binnen {elapsed:?} — \
         Hinweis auf einen Rückfall in die 900s-Konstante"
    );
    assert_eq!(
        result.as_deref(),
        Ok("(max_steps erreicht)"),
        "eine Zeitüberschreitung muss wie ein Limit behandelt werden, nicht wie ein Absturz: \
         {result:?}"
    );

    std::fs::remove_dir_all(&ws).ok();
}

/// Ctrl-C während eines Schwarm-Versuchs beendet auch einen LAUFENDEN Befehl
/// eines Mitglieds (#143). Die Vorlagen sind lesend, `run_shell` haben sie
/// nicht — aber die `git_*`-Tools starten genauso einen Kindprozess und lesen
/// denselben Stop-Knopf. Vorher bekamen die Mitglieder `CodingTools` ohne
/// Lauf-Kontext; das Herunterfahren wartete auf das git-Timeout (30 s).
///
/// Den hängenden Befehl erzeugt ein FIFO als `.git/index`: `git status` blockiert
/// beim Öffnen, bis ein Schreiber kommt — also nie. `#[cfg(unix)]`, weil es
/// `mkfifo` nur dort gibt.
#[test]
#[cfg(unix)]
fn ctrl_c_beendet_laufenden_befehl_eines_mitglieds() {
    let ws = workspace("ctrl_c");
    let git_init = std::process::Command::new("git")
        .args(["init", "-q", &ws])
        .status()
        .expect("git fehlt");
    assert!(git_init.success());
    let index = std::path::Path::new(&ws).join(".git").join("index");
    let _ = std::fs::remove_file(&index);
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(&index)
        .status()
        .expect("mkfifo fehlt");
    assert!(mkfifo.success());

    let llm = PerAgentLlm::new(vec![(
        "explorer-a",
        vec![
            vec![Chunk::tool(0, "g1", "git_status", "{}")],
            vec![Chunk::text("fertig")],
        ],
    )]);
    let cancel = new_cancel();
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: cancel.clone(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(swarm_item("discovery"), &ws);

    let flipper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(500));
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let start = std::time::Instant::now();
    let result = executor.execute(&pkg, tool_ctx(&ws), store, &mut |_ev| {});
    let dauer = start.elapsed();
    flipper.join().unwrap();

    assert_eq!(result.as_deref(), Ok("(abgebrochen)"), "{result:?}");
    assert!(
        dauer < std::time::Duration::from_secs(15),
        "Ctrl-C wartete {dauer:?} auf den laufenden Befehl eines Mitglieds"
    );

    std::fs::remove_dir_all(&ws).ok();
}

// -------------------------------------------------------- DispatchingExecutor

fn single_agent_executor(answer: &'static str) -> CodingAgentExecutor {
    CodingAgentExecutor {
        llm: Arc::new(agentkit::testing::FakeLlm::new(vec![vec![Chunk::text(
            answer,
        )]])),
        approve: allow_all(),
        extra_tools: None,
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        // Tests laufen in Wegwerf-Workspaces ohne AGENTS.md; `false` haelt sie
        // ausserdem von einer globalen Datei der Entwicklerin unabhaengig.
        project_instructions: false,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::RunStrategy::default(),
    }
}

/// Ein Item mit `ExecutorKind::SingleAgent` läuft über den Einzelagenten —
/// die Antwort ist die schlichte Textantwort des Fake-LLM, kein
/// Schwarm-Konsens-Text.
#[test]
fn dispatcher_waehlt_einzelagenten_bei_single_agent_executor() {
    let ws = workspace("dispatch_single");
    let dispatcher = DispatchingExecutor {
        single: single_agent_executor("Direkt erledigt."),
        swarm: Some(SwarmWorkExecutor {
            llm: PerAgentLlm::new(vec![]),
            approve: allow_all(),
            cancel: new_cancel(),
            dry_run: false,
            shell_timeout: 30,
            project_instructions: false,
        }),
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(single_agent_item(), &ws);

    let answer = dispatcher
        .execute(&pkg, tool_ctx(&ws), store, &mut |_ev| {})
        .expect("Einzelagent liefert eine Antwort");
    assert_eq!(answer, "Direkt erledigt.");

    std::fs::remove_dir_all(&ws).ok();
}

/// Ein Item mit `ExecutorKind::Swarm` läuft über den Schwarm-Executor, wenn
/// einer verfügbar ist — die Antwort trägt den Konsens-Vorschlag, nicht die
/// Einzelagenten-Antwort.
#[test]
fn dispatcher_waehlt_schwarm_bei_swarm_executor() {
    let ws = workspace("dispatch_swarm");
    let llm = PerAgentLlm::new(vec![
        (
            "explorer-a",
            vec![
                vec![Chunk::tool(
                    0,
                    "p1",
                    "swarm_propose",
                    r#"{"proposal":"Schwarm-Ergebnis"}"#,
                )],
                vec![Chunk::text("Vorschlag eingereicht.")],
            ],
        ),
        (
            "explorer-b",
            vec![
                vec![Chunk::tool(
                    0,
                    "v1",
                    "swarm_vote",
                    r#"{"proposal_id":"msg-2","approve":true}"#,
                )],
                vec![Chunk::text("Zugestimmt.")],
            ],
        ),
    ]);
    let dispatcher = DispatchingExecutor {
        single: single_agent_executor("sollte nicht benutzt werden"),
        swarm: Some(SwarmWorkExecutor {
            llm,
            approve: allow_all(),
            cancel: new_cancel(),
            dry_run: false,
            shell_timeout: 30,
            project_instructions: false,
        }),
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(swarm_item("discovery"), &ws);

    let answer = dispatcher
        .execute(&pkg, tool_ctx(&ws), store, &mut |_ev| {})
        .expect("Schwarm-Versuch liefert eine Antwort");
    assert!(answer.contains("Schwarm-Ergebnis"), "{answer}");
    assert!(!answer.contains("sollte nicht benutzt werden"));

    std::fs::remove_dir_all(&ws).ok();
}

/// Ohne verfügbaren Schwarm (`swarm: None`, praktisch `--no-swarm`)
/// degradiert der Dispatcher EHRLICH auf den Einzelagenten — das Item
/// scheitert nicht — und meldet die Degradation über die vorhandene
/// `on_event`-Naht (der Runner reicht jedes `AgentEvent` unverändert als
/// `WorkProgress::Agent` weiter, siehe `agentkit_work::runner::run_attempt`).
#[test]
fn ohne_schwarm_degradiert_der_dispatcher_auf_den_einzelagenten_und_meldet_es() {
    let ws = workspace("dispatch_degradiert");
    let dispatcher = DispatchingExecutor {
        single: single_agent_executor("Einzelagent hat übernommen."),
        swarm: None,
    };
    let store = Arc::new(WorkStore::in_memory());
    let pkg = package(swarm_item("review"), &ws);

    let mut events: Vec<agentkit::AgentEvent> = Vec::new();
    let answer = dispatcher
        .execute(&pkg, tool_ctx(&ws), store, &mut |ev| {
            events.push(ev.clone())
        })
        .expect("Degradation scheitert nicht");
    assert_eq!(answer, "Einzelagent hat übernommen.");

    let note = events
        .iter()
        .find_map(|ev| match &ev.data {
            agentkit::EventData::ToolResult { name, result } if name == "work_dispatch" => {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("Degradation muss über on_event gemeldet werden");
    assert!(note.contains("review"), "{note}");
    assert!(note.contains("Einzelagent"), "{note}");

    std::fs::remove_dir_all(&ws).ok();
}

/// Befund der Handprobe (Phase 3 des Viz-Plans): ein Mitglied liefert sein
/// Ergebnis mit `work_submit` ab und beendet seinen Zug — OHNE
/// `swarm_propose`. Der Schwarm läuft dann in den Leerlauf. Vorher meldete der
/// Executor dafür „(keine Antwort)", und `runner::run_attempt` prüft diesen
/// Sentinel VOR der Submission: der Versuch galt als gescheitert und wurde
/// wiederholt, obwohl das Ergebnis längst im Store lag.
#[test]
fn abgeliefertes_ergebnis_ueberlebt_einen_schwarm_ohne_konsens() {
    let ws = workspace("ohne_konsens");
    // Beide Mitglieder arbeiten, EINES liefert ab — niemand schlägt vor.
    let llm = PerAgentLlm::new(vec![
        (
            "explorer-a",
            vec![
                vec![Chunk::tool(
                    0,
                    "s1",
                    "work_submit",
                    r#"{"summary":"Befund: drei Lifecycle-Risiken","criteria":[]}"#,
                )],
                vec![Chunk::text("Abgeliefert.")],
            ],
        ),
        ("explorer-b", vec![vec![Chunk::text("Nichts zu tun.")]]),
    ]);
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let store = Arc::new(WorkStore::in_memory());
    let ctx = tool_ctx(&ws);
    let submission = ctx.submission.clone();
    // Kurzes Wall-Time-Budget: der Schwarm endet an der Laufzeit statt erst
    // nach der Leerlauf-Frist — derselbe Pfad, nur schneller im Test.
    let mut pkg = package(swarm_item("discovery"), &ws);
    pkg.remaining_wall_secs = Some(1);

    let antwort = executor
        .execute(&pkg, ctx, store, &mut |_ev| {})
        .expect("kein harter Fehler");
    assert_ne!(antwort, "(keine Antwort)", "die Arbeit war getan");
    assert_ne!(antwort, "(max_steps erreicht)", "die Arbeit war getan");
    assert!(
        antwort.contains("work_submit"),
        "die Antwort soll sagen, woher das Ergebnis kommt: {antwort}"
    );
    // Und die Submission liegt weiterhin bereit — NEHMEN tut sie der Runner.
    assert!(
        submission.lock().unwrap().is_some(),
        "der Executor darf die Submission nur sehen, nicht verbrauchen"
    );

    std::fs::remove_dir_all(&ws).ok();
}

/// #142: Auch ein Schwarm-Mitglied hat ein eigenes Belegbuch. Eine Aussage,
/// deren Belegstelle aus einer gelesenen Datei stammt, bekommt die fremde
/// Quelle `work_item` (promotbar); eine erfundene bleibt `agent_turn`.
#[cfg(feature = "graph")]
#[test]
fn schwarm_mitglied_belegt_aussagen_mit_gelesenen_dateien() {
    use agentkit_app::{GraphAccess, GraphStore, WorkGraphAdapter};

    let ws = workspace("belege");
    std::fs::write(
        std::path::Path::new(&ws).join("notiz.txt"),
        "Die Konstante MAX_RETRY steht auf fuenf Versuche.\n",
    )
    .unwrap();
    let graph = Arc::new(GraphStore::in_memory());
    let gateway: Arc<dyn agentkit_work::GraphGateway> = Arc::new(WorkGraphAdapter {
        store: graph.clone(),
        access: GraphAccess::project("agentkit", "work:demo/R-1", &[]),
        user: None,
    });
    let llm = PerAgentLlm::new(vec![
        (
            "explorer-a",
            vec![
                vec![Chunk::tool(0, "r1", "read_file", r#"{"path":"notiz.txt"}"#)],
                vec![Chunk::tool(
                    0,
                    "c1",
                    "work_claim",
                    r#"{"claims":[
                        {"subject":"MAX_RETRY","predicate":"steht auf","object":"fuenf",
                         "excerpt":"Konstante MAX_RETRY steht auf fuenf Versuche"},
                        {"subject":"Mond","predicate":"besteht aus","object":"Käse",
                         "excerpt":"Der Mond besteht nachweislich aus Käse."}]}"#,
                )],
                vec![Chunk::tool(
                    0,
                    "p1",
                    "swarm_propose",
                    r#"{"proposal":"Befund steht"}"#,
                )],
                vec![Chunk::text("Vorschlag eingereicht.")],
            ],
        ),
        (
            "explorer-b",
            vec![
                vec![Chunk::tool(
                    0,
                    "v1",
                    "swarm_vote",
                    r#"{"proposal_id":"msg-2","approve":true}"#,
                )],
                vec![Chunk::text("Zugestimmt.")],
            ],
        ),
    ]);
    let executor = SwarmWorkExecutor {
        llm,
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    let mut ctx = tool_ctx(&ws);
    ctx.gateway = Some(gateway);
    let result = executor.execute(
        &package(swarm_item("discovery"), &ws),
        ctx,
        Arc::new(WorkStore::in_memory()),
        &mut |_ev| {},
    );
    assert!(result.is_ok(), "{}", result.unwrap_err());

    let index = graph.snapshot();
    let quelltyp = |name: &str| {
        let entity = &index
            .entities()
            .find(|e| e.canonical_name == name)
            .unwrap_or_else(|| panic!("keine Entity '{name}'"))
            .id;
        let claim = index.claims().find(|c| &c.subject == entity).unwrap();
        index
            .source(&claim.source_ids[0])
            .unwrap()
            .source_type
            .clone()
    };
    assert_eq!(quelltyp("MAX_RETRY"), "work_item");
    assert_eq!(quelltyp("Mond"), agentkit_graph::SELF_SOURCE);

    std::fs::remove_dir_all(&ws).ok();
}

// ------------------------------------- Was ein Mitglied sieht (Charakterisierung)
//
// Diese Tests halten fest, was ein Mitglied eines Work-Schwarms beim ERSTEN
// Modellaufruf sieht: den System-Prompt (exakter Text) und die Namen der
// angebotenen Werkzeuge (sortiert, inklusive `work_*`). Die Erwartungswerte sind
// am Ist gemessen und laufen nur über `AgentExecutor`, damit ein Umbau des
// Mitgliederbaus sie unverändert bestehen muss.

/// Wörtliche Kopie des Protokolls aus `src/work_swarm.rs` (dort privat).
const WORK_PROTOKOLL: &str = "You and one peer share one work item. Incoming messages \
start with [SWARM MESSAGE]. Use 'swarm_peers', 'swarm_send', 'swarm_reply' and \
'swarm_broadcast' to coordinate.\n\
If you received the initial task from 'runtime', share the task and acceptance criteria \
with your peer. Gather their findings and call 'work_submit', then 'swarm_propose' with \
the full joint result. 'work_submit' alone does not end the swarm. If your peer rejects \
your proposal, address their objections, update the submission and propose again.\n\
If your peer asks for help, return your findings with 'swarm_reply' and end your turn. \
On a peer proposal, review the result and call 'swarm_vote' using its message ID as \
'proposal_id'. Set 'approve' to true only for a complete and correct result. Otherwise \
vote false and explain what is missing in 'comment'. End your turn after voting. \
Do not submit a competing proposal.";

/// System-Prompt der eingebauten Rolle `explorer`, wie ihn ein Mitglied sieht.
const EXPLORER: &str = "Du bist ein Explorer-Sub-Agent. Erkunde das Projekt mit \
list_files/glob_files/grep/read_file, finde die für den Auftrag relevanten Dateien und Stellen \
und gib eine KOMPAKTE Zusammenfassung zurück: relevante Pfade (mit Zeilen), \
Kernfunktionen/-klassen und wie sie zusammenhängen. Du änderst NICHTS.";

/// System-Prompt der eingebauten Rolle `reviewer`, wie ihn ein Mitglied sieht.
const REVIEWER: &str = "Du bist ein Reviewer-Sub-Agent. Du prüfst NICHT, ob der Code hübsch \
ist, sondern ob er die AUFGABE löst. Beantworte genau drei Fragen und belege jede mit \
Datei:Zeile:\n\
1. VOLLSTÄNDIGKEIT: Geh die Aufgabenbeschreibung Satz für Satz durch. Welche darin genannten \
Fälle, Bedingungen oder Beispiele deckt die Änderung NICHT ab? Ein Fix, der nur den wörtlich \
genannten Beispielfall trifft, ist meist zu eng — nenne konkret, was noch fehlt.\n\
2. NACHWEIS: Zeigt der verwendete Check das Problem wirklich? Wäre er auch OHNE die Änderung \
grün, beweist er nichts — sag das deutlich.\n\
3. RÜCKWIRKUNG: Suche mit grep die Stellen, die den geänderten Code aufrufen oder überschreiben \
(Funktions-/Methodenname, Klassenname, auch Vererbung). Welche davon verhalten sich jetzt \
anders? Nenne die riskanteste zuerst.\n\
Findest du nichts zu beanstanden, sag das kurz — erfinde keine Findings. Du änderst NICHTS.";

/// Erwarteter Prompt: ReAct-Präambel, Protokoll, Identität, Rolle.
fn erwarteter_prompt(id: &str, rolle: &str) -> String {
    format!(
        "{}\n\n{WORK_PROTOKOLL}\n\nDeine Agent-ID ist '{id}'.\n\n{rolle}",
        agentkit::REACT_PREAMBLE
    )
}

/// Erwartete Werkzeuge beider Vorlagen (lesende Rolle + Peer- + Work-Werkzeuge)
/// plus `zusatz`. `read_pdf` gibt es nur mit Feature `pdf`.
fn erwartete_werkzeuge(zusatz: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = [
        "git_diff",
        "git_log",
        "git_show",
        "git_status",
        "glob_files",
        "grep",
        "list_files",
        "read_file",
        "swarm_broadcast",
        "swarm_peers",
        "swarm_propose",
        "swarm_reply",
        "swarm_send",
        "swarm_vote",
        "work_add_item",
        "work_artifact",
        "work_submit",
    ]
    .iter()
    .chain(zusatz)
    .map(|s| s.to_string())
    .collect();
    if cfg!(feature = "pdf") {
        out.push("read_pdf".to_string());
    }
    out.sort();
    out
}

/// Ein Konsens-Versuch über `template`: das Start-Mitglied `a` ruft zuerst
/// `vorher` auf (falls gesetzt) und schlägt dann vor, `b` stimmt zu — so fragen
/// BEIDE Mitglieder das Modell. Liefert das LLM für die Sicht-Assertions.
fn konsens_versuch(
    template: &str,
    (a, b): (&str, &str),
    vorher: Option<(&str, &str)>,
    dry_run: bool,
    ctx: WorkToolCtx,
    store: Arc<WorkStore>,
    ws: &str,
) -> Arc<PerAgentLlm> {
    let mut start: Vec<Vec<Chunk>> = Vec::new();
    if let Some((werkzeug, args)) = vorher {
        start.push(vec![Chunk::tool(0, "w1", werkzeug, args)]);
    }
    start.push(vec![Chunk::tool(
        0,
        "p1",
        "swarm_propose",
        r#"{"proposal":"gesehen"}"#,
    )]);
    start.push(vec![Chunk::text("Vorschlag eingereicht.")]);
    let llm = PerAgentLlm::new(vec![
        (a, start),
        (
            b,
            vec![
                vec![Chunk::tool(
                    0,
                    "v1",
                    "swarm_vote",
                    r#"{"proposal_id":"msg-2","approve":true}"#,
                )],
                vec![Chunk::text("Zugestimmt.")],
            ],
        ),
    ]);
    let executor = SwarmWorkExecutor {
        llm: llm.clone(),
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run,
        shell_timeout: 30,
        project_instructions: false,
    };
    let answer = executor
        .execute(
            &package(swarm_item(template), ws),
            ctx,
            store,
            &mut |_ev| {},
        )
        .expect("ein Konsens-Versuch liefert Ok(...)");
    assert!(answer.contains("gesehen"), "{answer}");
    llm
}

#[test]
fn repo_map_opt_in_reaches_both_work_swarm_templates() {
    // Keep the opt-in local to this test so concurrent tests see the defaults.
    if std::env::var("AGENTKIT_REPO_MAP").as_deref() != Ok("1") {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "repo_map_opt_in_reaches_both_work_swarm_templates",
            ])
            .env("AGENTKIT_REPO_MAP", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    for (template, a, b) in [
        ("discovery", "explorer-a", "explorer-b"),
        ("review", "reviewer-a", "reviewer-b"),
    ] {
        let ws = workspace(&format!("map_{template}"));
        let llm = konsens_versuch(
            template,
            (a, b),
            None,
            true,
            tool_ctx(&ws),
            Arc::new(WorkStore::in_memory()),
            &ws,
        );
        for id in [a, b] {
            assert_eq!(
                llm.sicht_of(id).1,
                erwartete_werkzeuge(&["repo_map"]),
                "{id}"
            );
        }
        std::fs::remove_dir_all(&ws).unwrap();
    }
}

#[test]
fn sicht_der_mitglieder_in_der_vorlage_discovery() {
    let ws = workspace("sicht_discovery");
    let llm = konsens_versuch(
        "discovery",
        ("explorer-a", "explorer-b"),
        None,
        false,
        tool_ctx(&ws),
        Arc::new(WorkStore::in_memory()),
        &ws,
    );
    for id in ["explorer-a", "explorer-b"] {
        let (system, tools) = llm.sicht_of(id);
        assert_eq!(system, erwarteter_prompt(id, EXPLORER), "{id}");
        assert_eq!(tools, erwartete_werkzeuge(&[]), "{id}");
    }
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn sicht_der_mitglieder_in_der_vorlage_review() {
    let ws = workspace("sicht_review");
    let llm = konsens_versuch(
        "review",
        ("reviewer-a", "reviewer-b"),
        None,
        false,
        tool_ctx(&ws),
        Arc::new(WorkStore::in_memory()),
        &ws,
    );
    for id in ["reviewer-a", "reviewer-b"] {
        let (system, tools) = llm.sicht_of(id);
        assert_eq!(system, erwarteter_prompt(id, REVIEWER), "{id}");
        assert_eq!(tools, erwartete_werkzeuge(&[]), "{id}");
    }
    std::fs::remove_dir_all(&ws).ok();
}

/// Gemessenes Ist unter `dry_run`: die Vorlagen sind lesend, und keines der
/// `work_*`-Werkzeuge fällt unter die Heuristik `is_likely_destructive` oder
/// deklariert eine Wirkung. Die Sperre greift hier also bei KEINEM Werkzeug:
/// dieselbe Liste wie ohne `dry_run`, und `work_artifact` legt sein Artefakt
/// trotzdem an.
#[test]
fn dry_run_sperrt_in_den_vorlagen_kein_werkzeug() {
    let ws = workspace("sicht_dryrun");
    let store = Arc::new(WorkStore::in_memory());
    let llm = konsens_versuch(
        "discovery",
        ("explorer-a", "explorer-b"),
        Some((
            "work_artifact",
            r#"{"kind":"analysis","filename":"befund.md","content":"Inhalt","summary":"trocken"}"#,
        )),
        true,
        tool_ctx(&ws),
        store.clone(),
        &ws,
    );
    for id in ["explorer-a", "explorer-b"] {
        let (system, tools) = llm.sicht_of(id);
        assert_eq!(system, erwarteter_prompt(id, EXPLORER), "{id}");
        assert_eq!(tools, erwartete_werkzeuge(&[]), "{id}");
    }
    assert!(
        store
            .snapshot()
            .artifacts
            .values()
            .any(|a| a.summary == "trocken"),
        "work_artifact wurde unter dry_run gesperrt — das Ist hat sich geändert"
    );
    std::fs::remove_dir_all(&ws).ok();
}

/// Ein Schwarm-Mitglied mit Graph-Gateway bekommt `work_claim` — die übrigen
/// Werkzeuge bleiben dieselben.
#[cfg(feature = "graph")]
#[test]
fn sicht_der_mitglieder_mit_graph_gateway_enthaelt_work_claim() {
    use agentkit_app::{GraphAccess, GraphStore, WorkGraphAdapter};

    let ws = workspace("sicht_graph");
    let gateway: Arc<dyn agentkit_work::GraphGateway> = Arc::new(WorkGraphAdapter {
        store: Arc::new(GraphStore::in_memory()),
        access: GraphAccess::project("agentkit", "work:demo/R-1", &[]),
        user: None,
    });
    let mut ctx = tool_ctx(&ws);
    ctx.gateway = Some(gateway);
    let llm = konsens_versuch(
        "discovery",
        ("explorer-a", "explorer-b"),
        None,
        false,
        ctx,
        Arc::new(WorkStore::in_memory()),
        &ws,
    );
    for id in ["explorer-a", "explorer-b"] {
        let (system, tools) = llm.sicht_of(id);
        assert_eq!(system, erwarteter_prompt(id, EXPLORER), "{id}");
        assert_eq!(tools, erwartete_werkzeuge(&["work_claim"]), "{id}");
    }
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn dispatcher_only_requests_member_manifests_for_traced_attempts() {
    use agentkit::{AgentEvent, EventData, RUN_MANIFEST, RUN_OUTCOME};
    use agentkit_work::executor::AttemptEvents;

    let ws = workspace("member_manifests");
    for traced in [false, true] {
        let llm = PerAgentLlm::new(vec![
            (
                "explorer-a",
                vec![
                    vec![Chunk::tool(
                        0,
                        "p",
                        "swarm_propose",
                        r#"{"proposal":"done"}"#,
                    )],
                    vec![Chunk::text("Proposed")],
                ],
            ),
            (
                "explorer-b",
                vec![
                    vec![Chunk::tool(
                        0,
                        "v",
                        "swarm_vote",
                        r#"{"proposal_id":"msg-2","approve":true}"#,
                    )],
                    vec![Chunk::text("Approved")],
                ],
            ),
        ]);
        let dispatcher = DispatchingExecutor {
            single: single_agent_executor("unused"),
            swarm: Some(SwarmWorkExecutor {
                llm,
                approve: allow_all(),
                cancel: new_cancel(),
                dry_run: false,
                shell_timeout: 30,
                project_instructions: false,
            }),
        };
        let pkg = package(swarm_item("discovery"), &ws);
        let store = Arc::new(WorkStore::in_memory());
        let boundaries = std::cell::RefCell::new(Vec::new());
        let observe = |ev: &AgentEvent| {
            if let EventData::Structured { kind, .. } = &ev.data {
                if matches!(kind.as_str(), RUN_MANIFEST | RUN_OUTCOME) {
                    boundaries
                        .borrow_mut()
                        .push((ev.run_id.unwrap(), kind.clone()));
                }
            }
        };
        if traced {
            dispatcher
                .execute_with_events(
                    &pkg,
                    tool_ctx(&ws),
                    store,
                    AttemptEvents {
                        progress: &mut |_| {},
                        trace: Some(&observe),
                    },
                )
                .unwrap();
            let records = boundaries.into_inner();
            assert!(records.len() >= 4);
            for (id, kind) in &records {
                if kind == RUN_MANIFEST {
                    assert!(records
                        .iter()
                        .any(|(other, k)| other == id && k == RUN_OUTCOME));
                }
            }
        } else {
            dispatcher
                .execute(&pkg, tool_ctx(&ws), store, &mut |ev| observe(ev))
                .unwrap();
            assert!(boundaries.into_inner().is_empty());
        }
    }
    std::fs::remove_dir_all(&ws).unwrap();
}

/// A store whose project has `budget` and one finished attempt that used 60
/// tokens in 2 model calls.
fn store_with_usage(budget: agentkit_work::WorkBudget) -> Arc<WorkStore> {
    use agentkit_work::{AttemptUsage, ProjectStatus, RunStatus, WorkEvent, WorkProject, WorkRun};
    let store = Arc::new(WorkStore::in_memory());
    let mut earlier = single_agent_item();
    earlier.id = "W-0".to_string();
    earlier.status = WorkItemStatus::Pending;
    for event in [
        WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Test the swarm budget.".into(),
                workspace: ".".into(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget,
                git_isolation: false,
            },
        },
        WorkEvent::RunStarted {
            run: WorkRun {
                id: earlier.run_id.clone(),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: 0,
                completed_at_ms: None,
                base_revision: None,
                base_branch: None,
                completion_reason: None,
            },
        },
        WorkEvent::WorkItemCreated { item: earlier },
        WorkEvent::WorkItemClaimed {
            item: "W-0".into(),
            agent: "worker-1".into(),
            attempt: "A-0".into(),
            lease_expires_ms: 1,
            at_ms: 0,
        },
        WorkEvent::AttemptUsageRecorded {
            attempt: "A-0".into(),
            usage: AttemptUsage {
                model_calls: 2,
                input_tokens: 50,
                output_tokens: 10,
                ..AttemptUsage::default()
            },
            at_ms: 0,
        },
    ] {
        store.submit(event).unwrap();
    }
    store
}

/// Runs a swarm item whose first member would make 20 metered calls of 10
/// tokens; returns the answer, the reason in the swarm's result and the
/// number of steps the members began.
fn swarm_under_budget(
    name: &str,
    budget: agentkit_work::WorkBudget,
) -> (Result<String, String>, Value, usize) {
    use agentkit::EventData;
    let ws = workspace(name);
    let turns = (0..20)
        .map(|n| {
            vec![
                Chunk::tool(0, &format!("p{n}"), "swarm_peers", "{}"),
                Chunk::usage(8, 2, 0),
            ]
        })
        .collect();
    let executor = SwarmWorkExecutor {
        llm: PerAgentLlm::new(vec![("explorer-a", turns)]).slowed(),
        approve: allow_all(),
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        project_instructions: false,
    };
    // Only a missing limit gets this far.
    let mut pkg = package(swarm_item("discovery"), &ws);
    pkg.remaining_wall_secs = Some(20);
    let (mut reason, mut steps) = (Value::Null, 0);
    let answer = executor.execute(
        &pkg,
        tool_ctx(&ws),
        store_with_usage(budget),
        &mut |ev| match &ev.data {
            EventData::Step { .. } => steps += 1,
            EventData::Structured { kind, payload }
                if kind == agentkit_swarm::SWARM_RESULT_KIND =>
            {
                reason = payload["reason"].clone();
            }
            _ => {}
        },
    );
    std::fs::remove_dir_all(&ws).ok();
    (answer, reason, steps)
}

/// #383: a swarm item stops at what the project's budget has left, not at
/// the full budget and not only after the attempt.
#[test]
fn swarm_item_stops_at_the_remaining_project_budget() {
    let (answer, reason, steps) = swarm_under_budget(
        "budget_tokens",
        agentkit_work::WorkBudget {
            max_tokens: Some(90),
            ..Default::default()
        },
    );
    assert_eq!(answer.as_deref(), Ok("(max_steps erreicht)"));
    let reason = reason.to_string();
    assert!(reason.contains("token_limit_reached"), "{reason}");
    assert!(
        reason.contains("\"limit\":30"),
        "90 minus 60 used: {reason}"
    );
    assert!(steps < 20, "the member ran through all its turns");

    let (_, reason, _) = swarm_under_budget(
        "budget_calls",
        agentkit_work::WorkBudget {
            max_model_calls: Some(5),
            ..Default::default()
        },
    );
    let reason = reason.to_string();
    assert!(reason.contains("model_call_limit_reached"), "{reason}");
    assert!(reason.contains("\"limit\":3"), "5 minus 2 used: {reason}");
}

/// A used-up budget is a limit of 0 and lets no member begin; it must not
/// read as "no limit".
#[test]
fn swarm_item_without_remaining_budget_does_not_begin() {
    let (_, reason, steps) = swarm_under_budget(
        "budget_zero",
        agentkit_work::WorkBudget {
            max_tokens: Some(60),
            ..Default::default()
        },
    );
    let reason = reason.to_string();
    assert!(reason.contains("token_limit_reached"), "{reason}");
    assert_eq!(steps, 0);
}

/// Slows every model call of a [`PerAgentLlm`] down, so the swarm's monitor
/// (100 ms tick) sees a limit before the script has run out.
struct SlowedLlm(Arc<PerAgentLlm>);

impl PerAgentLlm {
    fn slowed(self: Arc<Self>) -> Arc<SlowedLlm> {
        Arc::new(SlowedLlm(self))
    }
}

impl Llm for SlowedLlm {
    fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String> {
        self.0.complete(messages, tools)
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        std::thread::sleep(std::time::Duration::from_millis(100));
        self.0.stream(messages, tools)
    }
}
