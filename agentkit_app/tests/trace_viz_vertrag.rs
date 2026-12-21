//! Vertragstest zwischen dem Trace-Schreiber des Kerns (`agentkit::trace`) und
//! dem Betrachter (`agentkit-viz`).
//!
//! agentkit-viz hängt bewusst NICHT am Kern und spiegelt dessen Typen; eine
//! unbekannte `EventData`-Variante fällt dort still auf `TraceData::Unbekannt`.
//! Ohne diesen Test bliebe ein Umbenennen oder Umformen im Kern grün, und der
//! Betrachter zeigte erst zur Laufzeit Unsinn. agentkit-app ist das einzige
//! Crate, das beide kennt — deshalb liegt der Test hier.
#![cfg(feature = "viz")]

use std::collections::BTreeSet;
use std::path::PathBuf;

use agentkit::planning::{PlanningOutput, PlanningStep, Step};
use agentkit::trace::TraceWriter;
use agentkit::{AgentEvent, EventData, Usage};
use agentkit_viz::project::CTX_EVENTS_KIND;
use agentkit_viz::{TraceData, TraceReader, CONTEXT_SNAPSHOT_KIND};
use serde_json::{json, Value};

/// Ordnet jeder Kern-Variante einen Namen zu — bewusst OHNE Wildcard-Arm: eine
/// neue `EventData`-Variante bricht hier den Build und zwingt dazu, sie in
/// [`ALLE_VARIANTEN`] und in [`faelle`] nachzuziehen, statt den Test still zu
/// umgehen.
fn variante(d: &EventData) -> &'static str {
    match d {
        EventData::Step { .. } => "step",
        EventData::TextDelta(_) => "text_delta",
        EventData::ToolCall { .. } => "tool_call",
        EventData::ToolResult { .. } => "tool_result",
        EventData::Error { .. } => "error",
        EventData::Plan(_) => "plan",
        EventData::Planning(_) => "planning",
        EventData::Final(_) => "final",
        EventData::Cancelled { .. } => "cancelled",
        EventData::Structured { .. } => "structured",
        EventData::TokenUsage(_) => "token_usage",
        EventData::BackgroundResult { .. } => "background_result",
        EventData::Done => "done",
        EventData::None => "none",
    }
}

/// Alle Varianten, die [`variante`] kennt; [`faelle`] muss jede davon enthalten.
const ALLE_VARIANTEN: &[&str] = &[
    "step",
    "text_delta",
    "tool_call",
    "tool_result",
    "error",
    "plan",
    "planning",
    "final",
    "cancelled",
    "structured",
    "token_usage",
    "background_result",
    "done",
    "none",
];

/// Varianten, die der Schreiber absichtlich nicht in die Datei legt
/// (`TraceWriter::write_event` überspringt `text_delta`: ein Ereignis je Token).
const NICHT_GESCHRIEBEN: &[&str] = &["text_delta"];

/// Varianten, die der Betrachter (noch) nicht spiegelt und die deshalb als
/// `TraceData::Unbekannt` ankommen. Leer: eine neue Kern-Variante ohne Spiegel
/// gehört hier mit Begründung eingetragen, statt still zu verschwinden.
const BEKANNTE_LUECKEN: &[&str] = &[];

/// Ein Ereignis je Variante plus die Zusatz-Datensätze (`Structured` mit den
/// `kind`s, die der Kern an anderer Stelle definiert und der Betrachter als
/// Zeichenkette erwartet).
fn faelle() -> Vec<(&'static str, AgentEvent)> {
    let mk = |t: &'static str, d: EventData| AgentEvent::with_meta(t, d, 7, "explorer:wien".into());
    vec![
        ("step", mk(agentkit::STEP, EventData::Step { step: 3 })),
        (
            "text_delta",
            mk(agentkit::TEXT_DELTA, EventData::TextDelta("Hal".into())),
        ),
        (
            "tool_call",
            mk(
                agentkit::TOOL_CALL,
                EventData::ToolCall {
                    name: "read_file".into(),
                    args: json!({"path": "a.txt"}),
                },
            )
            .with_call_id("call-1"),
        ),
        (
            "tool_result",
            mk(
                agentkit::TOOL_RESULT,
                EventData::ToolResult {
                    name: "read_file".into(),
                    result: "Inhalt".into(),
                },
            )
            .with_call_id("call-1"),
        ),
        (
            "error",
            mk(
                agentkit::ERROR,
                EventData::Error {
                    name: Some("read_file".into()),
                    error: "kaputt".into(),
                },
            )
            .with_call_id("call-1"),
        ),
        (
            "plan",
            mk(
                agentkit::PLAN,
                EventData::Plan(vec![Step {
                    step: "bauen".into(),
                    status: "in_progress".into(),
                }]),
            ),
        ),
        (
            "planning",
            mk(
                agentkit::PLANNING,
                EventData::Planning(PlanningOutput {
                    approach: "klein anfangen".into(),
                    constraints: vec![],
                    rules: vec![],
                    steps: vec![PlanningStep {
                        id: "s1".into(),
                        step: "lesen".into(),
                        depends_on: vec![],
                    }],
                }),
            ),
        ),
        (
            "final",
            mk(agentkit::FINAL, EventData::Final("fertig".into())),
        ),
        (
            "cancelled",
            mk(
                agentkit::CANCELLED,
                EventData::Cancelled {
                    where_: "vor Schritt 2".into(),
                },
            ),
        ),
        (
            "structured",
            mk(
                agentkit::STRUCTURED,
                EventData::Structured {
                    kind: "swarm_event".into(),
                    payload: json!({"x": 1}),
                },
            ),
        ),
        (
            "token_usage",
            mk(
                agentkit::TOKEN_USAGE,
                EventData::TokenUsage(Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cached_input_tokens: 40,
                }),
            ),
        ),
        (
            "background_result",
            mk(
                agentkit::BACKGROUND_RESULT,
                EventData::BackgroundResult {
                    id: "bg-1".into(),
                    kind: "explorer".into(),
                    result: "Ergebnis".into(),
                },
            ),
        ),
        ("done", mk(agentkit::DONE, EventData::Done)),
        ("none", mk(agentkit::STRUCTURED, EventData::None)),
        // Zusatz-Datensätze: `kind` kommt aus dem Kern, der Betrachter erwartet
        // dieselbe Zeichenkette.
        (
            "structured",
            AgentEvent::structured(
                agentkit::CONTEXT_SNAPSHOT,
                json!({"step": 1, "messages_total": 2, "report": {"total": 5, "budget": 9}}),
                7,
                "explorer:wien",
            ),
        ),
        (
            "structured",
            AgentEvent::structured(
                agentkit::CTX_EVENTS,
                json!({"step": 1, "events": []}),
                7,
                "explorer:wien",
            ),
        ),
    ]
}

/// Eindeutiges Verzeichnis unter dem Temp-Ordner, am Ende weggeräumt.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "agentkit-trace-viz-vertrag-{}-{nanos}",
            std::process::id()
        ));
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Schreibt alle Fälle und liest sie mit dem Betrachter zurück. Liefert die
/// geschriebenen Fälle ohne die absichtlich ausgelassenen und die gelesenen
/// Ereignisse in gleicher Reihenfolge.
fn rundlauf() -> (
    Vec<(&'static str, AgentEvent)>,
    Vec<agentkit_viz::TraceEvent>,
) {
    let tmp = TempDir::new();
    let writer = TraceWriter::create(&tmp.0).expect("Trace-Verzeichnis anlegen");
    let faelle = faelle();
    for (_, ev) in &faelle {
        writer.write_event(ev);
    }
    let mut reader = TraceReader::open(writer.path());
    let nachschub = reader.read_new().expect("Trace lesbar");
    assert_eq!(reader.skipped(), 0, "keine Zeile darf übersprungen werden");
    let geschrieben: Vec<_> = faelle
        .into_iter()
        .filter(|(name, _)| !NICHT_GESCHRIEBEN.contains(name))
        .collect();
    (geschrieben, nachschub.events)
}

#[test]
fn liste_deckt_jede_ereignisvariante_ab() {
    let in_liste: BTreeSet<&str> = faelle().iter().map(|(_, e)| variante(&e.data)).collect();
    let erwartet: BTreeSet<&str> = ALLE_VARIANTEN.iter().copied().collect();
    assert_eq!(
        in_liste, erwartet,
        "faelle() und ALLE_VARIANTEN müssen jede EventData-Variante nennen"
    );
    for (name, ev) in faelle() {
        assert_eq!(
            name,
            variante(&ev.data),
            "Fallname passt nicht zur Variante"
        );
    }
}

#[test]
fn jede_variante_kommt_beim_betrachter_an() {
    let (geschrieben, gelesen) = rundlauf();
    assert_eq!(
        gelesen.len(),
        geschrieben.len(),
        "gleich viele Ereignisse gelesen wie geschrieben"
    );
    for (i, ((name, ev), gel)) in geschrieben.iter().zip(&gelesen).enumerate() {
        let ctx = format!("Ereignis {i} ({name})");
        // Umschlag
        assert_eq!(gel.seq, i as u64 + 1, "{ctx}: seq");
        assert_eq!(gel.etype, ev.etype, "{ctx}: etype");
        assert_eq!(gel.task_id, ev.task_id, "{ctx}: task_id");
        assert_eq!(gel.source, ev.source, "{ctx}: source");
        assert_eq!(gel.call_id, ev.call_id, "{ctx}: call_id");

        if BEKANNTE_LUECKEN.contains(name) {
            assert!(
                matches!(gel.data, TraceData::Unbekannt(_)),
                "{ctx}: bekannte Lücke, aber der Betrachter deutet sie jetzt"
            );
            continue;
        }
        // Nutzlast: Variante UND Feldwerte
        match (&ev.data, &gel.data) {
            (EventData::Step { step }, TraceData::Step { step: s }) => assert_eq!(s, step),
            (EventData::ToolCall { name, args }, TraceData::ToolCall { name: n, args: a }) => {
                assert_eq!((n, a), (name, args))
            }
            (
                EventData::ToolResult { name, result },
                TraceData::ToolResult { name: n, result: r },
            ) => {
                assert_eq!((n, r), (name, result))
            }
            (EventData::Error { name, error }, TraceData::Error { name: n, error: e }) => {
                assert_eq!((n, e), (name, error))
            }
            (EventData::Plan(p), TraceData::Plan(q)) => {
                assert_eq!(p.len(), q.len(), "{ctx}: Schrittzahl");
                assert_eq!((&p[0].step, &p[0].status), (&q[0].step, &q[0].status));
            }
            (EventData::Planning(p), TraceData::Planning(q)) => {
                assert_eq!(q.approach, p.approach, "{ctx}: approach");
                assert_eq!(q.steps.len(), p.steps.len(), "{ctx}: Schrittzahl");
                assert_eq!(
                    (&q.steps[0].id, &q.steps[0].step),
                    (&p.steps[0].id, &p.steps[0].step)
                );
            }
            (EventData::Final(t), TraceData::Final(u)) => assert_eq!(t, u),
            (EventData::Cancelled { where_ }, TraceData::Cancelled { where_: w }) => {
                assert_eq!(w, where_)
            }
            (
                EventData::Structured { kind, payload },
                TraceData::Structured {
                    kind: k,
                    payload: p,
                },
            ) => {
                assert_eq!((k, p), (kind, payload))
            }
            (EventData::TokenUsage(u), TraceData::TokenUsage(v)) => {
                assert_eq!(
                    (v.input_tokens, v.output_tokens, v.cached_input_tokens),
                    (u.input_tokens, u.output_tokens, u.cached_input_tokens)
                )
            }
            (
                EventData::BackgroundResult { id, kind, result },
                TraceData::BackgroundResult {
                    id: i2,
                    kind: k,
                    result: r,
                },
            ) => assert_eq!((i2, k, r), (id, kind, result)),
            (EventData::Done, TraceData::Done) | (EventData::None, TraceData::None) => {}
            (erwartet, erhalten) => {
                panic!("{ctx}: falsche Variante angekommen: {erwartet:?} -> {erhalten:?}")
            }
        }
    }
}

#[test]
fn nur_bekannte_luecken_fallen_auf_unbekannt() {
    let (geschrieben, gelesen) = rundlauf();
    for ((name, _), gel) in geschrieben.iter().zip(&gelesen) {
        let unbekannt = matches!(gel.data, TraceData::Unbekannt(_));
        assert_eq!(
            unbekannt,
            BEKANNTE_LUECKEN.contains(name),
            "Variante {name}: Unbekannt-Status weicht von BEKANNTE_LUECKEN ab \
             (Format im Kern und Spiegel im Betrachter laufen auseinander)"
        );
    }
}

#[test]
fn text_delta_wird_nicht_geschrieben() {
    // Der Betrachter verlässt sich darauf nicht, aber die Zählung oben schon.
    let tmp = TempDir::new();
    let writer = TraceWriter::create(&tmp.0).expect("Trace-Verzeichnis anlegen");
    writer.write_event(&AgentEvent::new(
        agentkit::TEXT_DELTA,
        EventData::TextDelta("x".into()),
    ));
    let inhalt = std::fs::read_to_string(writer.path()).unwrap();
    assert!(inhalt.is_empty(), "text_delta ist in die Datei gelangt");
}

#[test]
fn structured_kinds_des_kerns_stimmen_mit_dem_betrachter_ueberein() {
    assert_eq!(agentkit::CONTEXT_SNAPSHOT, CONTEXT_SNAPSHOT_KIND);
    assert_eq!(agentkit::CTX_EVENTS, CTX_EVENTS_KIND);

    let (geschrieben, gelesen) = rundlauf();
    let finde = |kind: &str| -> Option<&Value> {
        geschrieben
            .iter()
            .zip(&gelesen)
            .find_map(|(_, g)| g.structured_of(kind))
    };
    let snap = finde(CONTEXT_SNAPSHOT_KIND).expect("Kontext-Schnappschuss erkannt");
    assert_eq!(snap["messages_total"], 2);
    assert_eq!(snap["report"]["total"], 5);
    assert!(finde(CTX_EVENTS_KIND).is_some(), "ctx_events erkannt");
}

#[cfg(windows)]
#[test]
fn viewer_reads_a_live_trace_after_shared_directory_cleanup() {
    let mut tmp = TempDir::new();
    tmp.0.set_extension("cleanup");
    let writer = TraceWriter::create(&tmp.0).unwrap();
    writer.write_event(&AgentEvent::new(agentkit::DONE, EventData::Done));

    // Two runs started on the same clock tick can share a directory. Simulate
    // the other run finishing before the viewer opens this trace.
    drop(TempDir(tmp.0.clone()));

    let mut reader = TraceReader::open(writer.path());
    let batch = reader.read_new().unwrap();
    assert_eq!(batch.events.len(), 1);
    assert!(matches!(batch.events[0].data, TraceData::Done));
}
