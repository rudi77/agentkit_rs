//! Projections turn a flat event stream into agent histories, timelines and context views.
//!
//! This module takes [`TraceEvent`]s and returns serializable structures.
//! The file reader (`trace.rs`) and HTTP server (`server.rs`) handle I/O.
//!
//! [`TraceState`] keeps the selected trace in memory so projections can revisit
//! earlier events. See "Trace memory use" in the README for the cost of loading
//! the trace and serving the first full events response.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{json, Value};

use crate::model::{agent_label, AgentKind, TokenUsage, TraceData, TraceEvent};

/// `kind` des Kontext-Datensatzes, den die CLI nach jedem Zug schreibt.
///
/// Ein Vertrag über die Datei, kein geteilter Typ — der Betrachter hängt
/// bewusst nicht am agentkit-Crate (siehe README). Läuft der Name auseinander,
/// zeigt der Betrachter für den Haupt-Agenten `rekonstruiert: true` statt einen
/// Fehler; das ist die sichtbare Folge, an der man es merkt.
pub const CONTEXT_SNAPSHOT_KIND: &str = "context_snapshot";

/// Der gelesene Trace, aus dem alle Sichten entstehen.
#[derive(Default)]
pub struct TraceState {
    events: Vec<TraceEvent>,
}

/// Ein Agent, wie er im Ereignisstrom erscheint.
#[derive(Debug, Clone, Serialize)]
pub struct AgentView {
    /// Das `source`-Tag; leer für den Haupt-Agenten.
    pub id: String,
    pub label: String,
    pub kind: AgentKind,
    pub events: usize,
    pub steps: usize,
    pub tool_calls: usize,
    pub errors: usize,
    /// Summe der gemessenen `token_usage`-Ereignisse dieses Agenten (0 bei
    /// Traces von vor ihrer Einführung oder Providern ohne Verbrauchsangabe).
    pub tokens: TokenUsage,
    pub first_at_ms: u64,
    pub last_at_ms: u64,
    /// „läuft", „fertig", „abgebrochen" oder „fehler" — siehe [`status_after`].
    pub status: &'static str,
}

/// Ein Eintrag der Zeitleiste: das Wesentliche einer Zeile in einem Satz.
#[derive(Debug, Clone, Serialize)]
pub struct TimelineEntry {
    pub seq: u64,
    pub at_ms: u64,
    pub source: String,
    pub etype: String,
    pub label: String,
}

/// „Was steht im Kontext dieses Agenten."
#[derive(Debug, Clone, Serialize)]
pub struct ContextView {
    pub agent: String,
    /// Die Nachrichten des Agenten, aus den `context_snapshot`-Datensätzen
    /// zusammengesetzt (bzw. rekonstruiert, siehe `rekonstruiert`).
    pub messages: Vec<Value>,
    /// Der `ContextReport` des letzten Datensatzes (Segmente, Tokens, Budget) —
    /// `null` für rekonstruierte Kontexte.
    pub report: Option<Value>,
    /// true ⇔ es gibt keine `context_snapshot`-Datensätze für diesen Agenten,
    /// die Nachrichten sind also aus dem Ereignisstrom REKONSTRUIERT.
    ///
    /// Das ist die dokumentierte Grenze aus dem Plan: auf die `memory` von
    /// Sub-Agenten und Schwarm-Mitgliedern hat der schreibende Prozess keinen
    /// Zugriff. Die Rekonstruktion zeigt, was der Agent GETAN hat, nicht seinen
    /// System-Prompt und nicht, was eine Verdichtung aus ihm gemacht hat.
    pub rekonstruiert: bool,
    /// true ⇔ ein Datensatz setzte HINTER dem an, was der Betrachter hat
    /// (`messages_from` > bisherige Anzahl). Dann fehlt ein Stück in der Mitte:
    /// die gezeigten Nachrichten stimmen, ihre POSITIONEN nicht mehr. Sichtbar
    /// machen statt glattbügeln — eine unbemerkte Lücke im Kontext ist genau
    /// der Befund, für den es dieses Werkzeug gibt.
    pub unvollstaendig: bool,
    /// Sequenznummer des Datensatzes, dessen Stand gezeigt wird — bei einer
    /// Zeitreise (`bis`) der letzte bis dahin, sonst der jüngste.
    pub seq: Option<u64>,
    /// Der Schritt dieses Datensatzes (`None` = Abschluss eines Laufs).
    pub step: Option<u64>,
    /// Mit ctxman: jedes Segment einzeln samt Policy (`budget`, `watermarks`,
    /// `segments`) — die Grundlage der Speicherkarte. `null` ohne ctxman.
    pub ctx: Option<Value>,
    /// Die Tool-Schemas, die das Modell angeboten bekam — der letzte Stand bis
    /// zum gezeigten Datensatz (der Agent schickt sie nur bei Änderung).
    /// `null` bei Traces, die sie noch nicht tragen.
    pub tools: Option<Value>,
    /// ALLE Kontext-Datensätze dieses Agenten als Punkte, unabhängig von `bis`
    /// — die Zeitleiste zeigt den ganzen Lauf und markiert den gewählten Stand.
    pub verlauf: Vec<KontextPunkt>,
    /// Der gemessene Verbrauch je Modell-Call (`token_usage`) — die Prompt-
    /// Größe, wie der Provider sie gezählt hat, statt der Schätzung.
    pub usage: Vec<UsagePunkt>,
    /// Die ctxman-Ereignisse dieses Agenten (`ctx_events`), flach und in
    /// Reihenfolge, jedes mit `seq`/`at_ms`/`step` des Trace-Datensatzes.
    pub ctx_events: Vec<Value>,
}

/// Ein Kontext-Datensatz als Punkt der Token-Zeitleiste.
#[derive(Debug, Clone, Serialize)]
pub struct KontextPunkt {
    pub seq: u64,
    pub at_ms: u64,
    pub step: Option<u64>,
    /// Summe des Reports (geschätzt bzw. von ctxman gezählt).
    pub total: u64,
    pub budget: u64,
    pub messages_total: u64,
    /// true ⇔ der Datensatz schickte den Verlauf neu (`messages_from = 0`),
    /// obwohl vorher schon einer da war — die Spur einer Verdichtung.
    pub neu_geschrieben: bool,
}

/// Ein gemessener Modell-Call.
#[derive(Debug, Clone, Serialize)]
pub struct UsagePunkt {
    pub seq: u64,
    pub at_ms: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

/// `kind` des Datensatzes mit den ctxman-Ereignissen eines Schritts
/// (`agentkit::CTX_EVENTS`) — derselbe Vertrag über die Datei wie
/// [`CONTEXT_SNAPSHOT_KIND`].
pub const CTX_EVENTS_KIND: &str = "ctx_events";

impl TraceState {
    pub fn new() -> TraceState {
        TraceState::default()
    }

    pub fn extend(&mut self, events: impl IntoIterator<Item = TraceEvent>) {
        self.events.extend(events);
    }

    pub fn events(&self) -> &[TraceEvent] {
        &self.events
    }

    /// Höchste gesehene Sequenznummer — der Stand, ab dem ein Browser weiterfragt.
    pub fn last_seq(&self) -> u64 {
        self.events.last().map(|e| e.seq).unwrap_or(0)
    }

    /// Ereignisse ab (ausschließlich) einer Sequenznummer — die Naht für das
    /// Nachladen im Browser.
    pub fn since(&self, seq: u64) -> impl Iterator<Item = &TraceEvent> {
        self.events.iter().filter(move |e| e.seq > seq)
    }

    /// Die Agenten des Laufs, gruppiert über `source`. Haupt-Agent zuerst,
    /// danach alphabetisch — eine stabile Reihenfolge ist wichtiger als eine
    /// nach Aktivität sortierte, die bei jedem Nachladen springt.
    pub fn agents(&self) -> Vec<AgentView> {
        let mut nach_id: BTreeMap<&str, AgentView> = BTreeMap::new();
        // Runs with the same source can overlap.
        let mut runs: BTreeMap<&str, BTreeMap<Option<u64>, &'static str>> = BTreeMap::new();
        for ev in &self.events {
            let eintrag = nach_id.entry(&ev.source).or_insert_with(|| AgentView {
                id: ev.source.clone(),
                label: agent_label(&ev.source).to_string(),
                kind: AgentKind::of(&ev.source),
                events: 0,
                steps: 0,
                tool_calls: 0,
                errors: 0,
                tokens: TokenUsage::default(),
                first_at_ms: ev.at_ms,
                last_at_ms: ev.at_ms,
                status: "läuft",
            });
            eintrag.events += 1;
            eintrag.last_at_ms = ev.at_ms;
            match &ev.data {
                TraceData::Step { .. } => eintrag.steps += 1,
                TraceData::ToolCall { .. } => eintrag.tool_calls += 1,
                TraceData::Error { .. } => eintrag.errors += 1,
                TraceData::TokenUsage(u) => {
                    eintrag.tokens.input_tokens += u.input_tokens;
                    eintrag.tokens.output_tokens += u.output_tokens;
                    eintrag.tokens.cached_input_tokens += u.cached_input_tokens;
                }
                _ => {}
            }
            let runs = runs.entry(&ev.source).or_default();
            let current = runs.get(&ev.run_id).copied().unwrap_or("läuft");
            if let Some(status) = status_after(current, &ev.data) {
                runs.insert(ev.run_id, status);
                eintrag.status = match runs.values().any(|s| *s == "läuft") {
                    true => "läuft",
                    false => status,
                };
            }
        }
        let mut out: Vec<AgentView> = nach_id.into_values().collect();
        out.sort_by(|a, b| a.kind.cmp(&b.kind).then(a.id.cmp(&b.id)));
        out
    }

    /// Der Verlauf EINES Agenten in Reihenfolge — die Ereignisse mit diesem
    /// `source`-Tag, jeweils mit `label` angereichert.
    ///
    /// Das Label kommt aus [`label_of`], damit die Kopfzeile eines Ereignisses
    /// GENAU EINMAL formuliert ist: die Zeitleiste und der Verlauf zeigen
    /// dieselben Worte, und ein neuer Ereignistyp braucht keine zweite,
    /// mitzupflegende Übersetzung im Browser.
    pub fn history(&self, agent: &str) -> Vec<Value> {
        self.events
            .iter()
            .filter(|e| e.source == agent)
            .map(with_label)
            .collect()
    }

    /// Die Zeitleiste des ganzen Laufs, eine Zeile je Ereignis.
    pub fn timeline(&self) -> Vec<TimelineEntry> {
        self.events
            .iter()
            .map(|e| TimelineEntry {
                seq: e.seq,
                at_ms: e.at_ms,
                source: e.source.clone(),
                etype: e.etype.clone(),
                label: label_of(&e.data),
            })
            .collect()
    }

    /// „Was steht im Kontext dieses Agenten."
    ///
    /// Für den Haupt-Agenten aus den `context_snapshot`-Datensätzen
    /// zusammengesetzt: jeder trägt `messages_from` (ab welchem Index seine
    /// Nachrichten gelten) und die Nachrichten selbst. `messages_from = 0`
    /// ersetzt den bisherigen Stand vollständig — so schreibt die CLI es nach
    /// einer Verdichtung oder bei einem frischen Agenten.
    ///
    /// Für alle anderen wird der Kontext aus dem Ereignisstrom REKONSTRUIERT
    /// (siehe [`ContextView::rekonstruiert`]).
    pub fn context(&self, agent: &str) -> ContextView {
        self.context_bis(agent, None)
    }

    /// Wie [`TraceState::context`], aber der Stand NACH dem letzten Datensatz
    /// mit `seq <= bis` — die Zeitreise der Kontext-Ansicht: was stand in
    /// Schritt 7 im Kontext, bevor der GC zuschlug?
    ///
    /// `verlauf`, `usage` und `ctx_events` bleiben vollständig; sie zeichnen
    /// den ganzen Lauf, in dem der gewählte Stand markiert wird.
    pub fn context_bis(&self, agent: &str, bis: Option<u64>) -> ContextView {
        let mut messages: Vec<Value> = Vec::new();
        let mut report: Option<Value> = None;
        let mut ctx: Option<Value> = None;
        let mut tools: Option<Value> = None;
        let mut seq = None;
        let mut step = None;
        let mut gesehen = false;
        let mut unvollstaendig = false;
        let mut verlauf = Vec::new();
        let mut usage = Vec::new();
        let mut ctx_events = Vec::new();
        for ev in self.events.iter().filter(|e| e.source == agent) {
            if let TraceData::TokenUsage(u) = &ev.data {
                usage.push(UsagePunkt {
                    seq: ev.seq,
                    at_ms: ev.at_ms,
                    input_tokens: u.input_tokens,
                    cached_input_tokens: u.cached_input_tokens,
                    output_tokens: u.output_tokens,
                });
                continue;
            }
            if let Some(payload) = ev.structured_of(CTX_EVENTS_KIND) {
                let schritt = payload.get("step").cloned().unwrap_or(Value::Null);
                for e in payload
                    .get("events")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    ctx_events.push(json!({
                        "seq": ev.seq,
                        "at_ms": ev.at_ms,
                        "step": schritt,
                        "event_type": e.get("event_type").cloned().unwrap_or(Value::Null),
                        "payload": e.get("payload").cloned().unwrap_or(Value::Null),
                    }));
                }
                continue;
            }
            let Some(payload) = ev.structured_of(CONTEXT_SNAPSHOT_KIND) else {
                continue;
            };
            let zahl = |v: &Value, k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
            let rep = payload.get("report").cloned().unwrap_or(Value::Null);
            verlauf.push(KontextPunkt {
                seq: ev.seq,
                at_ms: ev.at_ms,
                step: payload.get("step").and_then(Value::as_u64),
                total: zahl(&rep, "total"),
                budget: zahl(&rep, "budget"),
                messages_total: zahl(payload, "messages_total"),
                neu_geschrieben: !verlauf.is_empty() && zahl(payload, "messages_from") == 0,
            });
            if bis.is_some_and(|b| ev.seq > b) {
                continue;
            }
            gesehen = true;
            seq = Some(ev.seq);
            step = payload.get("step").and_then(Value::as_u64);
            ctx = payload.get("ctx").cloned();
            if let Some(t) = payload.get("tools") {
                tools = Some(t.clone());
            }
            let ab = payload
                .get("messages_from")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            // Setzt der Datensatz HINTER dem an, was hier steht, fehlt ein
            // Stück (eine verlorene Zeile im Trace). Angehängt wird trotzdem —
            // die Ereignisse sind echt —, aber die Ansicht sagt es dann.
            if ab > messages.len() {
                unvollstaendig = true;
            }
            messages.truncate(ab.min(messages.len()));
            if let Some(neu) = payload.get("messages").and_then(Value::as_array) {
                messages.extend(neu.iter().cloned());
            }
            report = payload.get("report").cloned();
        }
        if gesehen {
            return ContextView {
                agent: agent.to_string(),
                messages,
                report,
                rekonstruiert: false,
                unvollstaendig,
                seq,
                step,
                ctx,
                tools,
                verlauf,
                usage,
                ctx_events,
            };
        }
        ContextView {
            agent: agent.to_string(),
            messages: self.rekonstruiere(agent),
            report: None,
            rekonstruiert: true,
            unvollstaendig: false,
            seq: None,
            step: None,
            ctx: None,
            tools: None,
            verlauf,
            usage,
            ctx_events,
        }
    }

    /// Nachrichten eines Agenten aus dem Ereignisstrom nachbauen — so weit, wie
    /// der Strom es hergibt: Tool-Aufrufe, Tool-Ergebnisse und die finale
    /// Antwort. System-Prompt und User-Nachricht stehen dort nicht.
    fn rekonstruiere(&self, agent: &str) -> Vec<Value> {
        let mut out = Vec::new();
        for ev in self.events.iter().filter(|e| e.source == agent) {
            match &ev.data {
                // Mit der Korrelations-ID wird die Rekonstruktion genauer: der
                // Agent legt seine Tool-Antworten mit `tool_call_id` ab, und
                // erst damit ist auch hier ablesbar, welches Ergebnis zu
                // welchem Aufruf gehört. Leer bei Traces von vor der ID.
                TraceData::ToolCall { name, args } => out.push(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{"id": ev.call_id, "type": "function", "function": {"name": name, "arguments": args.to_string()}}],
                })),
                TraceData::ToolResult { name, result } => out.push(json!({
                    "role": "tool",
                    "tool_call_id": ev.call_id,
                    "name": name,
                    "content": result,
                })),
                // Der Agent spielt das Ergebnis als User-Nachricht ein — dieselbe
                // Form wie `agentkit::background::render_finished`.
                TraceData::BackgroundResult { id, kind, result } => out.push(json!({
                    "role": "user",
                    "content": format!("[Hintergrund] Sub-Agent {id} ({kind}) ist fertig. Sein Ergebnis:\n\n{result}"),
                })),
                TraceData::Final(text) if !text.is_empty() => out.push(json!({
                    "role": "assistant",
                    "content": text,
                })),
                _ => {}
            }
        }
        out
    }
}

/// Ein Ereignis als JSON, um sein `label` ergänzt — die Form, in der Verlauf
/// (`/api/agents/<id>/history`) und Nachschub (`/api/events`) es ausliefern.
/// Beide MÜSSEN dieselbe Form haben: der Browser hängt den Nachschub direkt an
/// die Verlaufsliste an, statt sie neu zu bauen.
pub fn with_label(event: &TraceEvent) -> Value {
    let mut wert = serde_json::to_value(event).unwrap_or_else(|_| json!({}));
    wert["label"] = json!(label_of(&event.data));
    wert
}

/// `kind` of the records that open and close a run (`agentkit::RUN_MANIFEST`,
/// `agentkit::RUN_OUTCOME`).
const RUN_MANIFEST_KIND: &str = "run_manifest";
const RUN_OUTCOME_KIND: &str = "run_outcome";

/// Ereignisse, die den Zustand eines Agenten festlegen. `None` = ändert nichts.
/// A session has several runs in one trace, so a new one starts over. The steps
/// can have another source than its manifest (`planning`, `plan_execute`).
fn status_after(current: &str, data: &TraceData) -> Option<&'static str> {
    match data {
        TraceData::Step { .. } => Some("läuft"),
        TraceData::Structured { kind, .. } if kind == RUN_MANIFEST_KIND => Some("läuft"),
        TraceData::Cancelled { .. } => Some("abgebrochen"),
        // With a name it is the error of a tool, and the agent goes on.
        TraceData::Error { name: None, .. } => Some("fehler"),
        TraceData::Structured { kind, payload } if kind == RUN_OUTCOME_KIND => {
            match payload.get("outcome").and_then(Value::as_str)? {
                "success" => Some("fertig"),
                "cancelled" => Some("abgebrochen"),
                _ => Some("fehler"),
            }
        }
        // Also closes a failed run. Traces of older versions have no outcome.
        TraceData::Done if current == "läuft" => Some("fertig"),
        _ => None,
    }
}

/// Eine Zeile Klartext für ein Ereignis — für die Zeitleiste.
pub fn label_of(data: &TraceData) -> String {
    match data {
        TraceData::Step { step } => format!("Schritt {step}"),
        TraceData::TextDelta(t) => kurz(t, 80),
        TraceData::ThinkingDelta(t) => format!("thinking: {}", kurz(t, 80)),
        TraceData::ToolCall { name, args } => format!("{name}({})", kurz(&args.to_string(), 60)),
        TraceData::ToolResult { name, result } => format!("{name} → {}", kurz(result, 80)),
        TraceData::Error { name, error } => match name {
            Some(n) => format!("Fehler in {n}: {}", kurz(error, 80)),
            None => format!("Fehler: {}", kurz(error, 80)),
        },
        TraceData::Plan(steps) => format!("Plan mit {} Schritt(en)", steps.len()),
        TraceData::Planning(p) => format!(
            "Planung mit {} Schritt(en): {}",
            p.steps.len(),
            kurz(&p.approach, 80)
        ),
        TraceData::Final(t) => kurz(t, 100),
        TraceData::Cancelled { where_ } => format!("abgebrochen ({where_})"),
        TraceData::BackgroundResult { id, kind, result } => {
            format!("Hintergrund {id} ({kind}) → {}", kurz(result, 80))
        }
        TraceData::Structured { kind, .. } => kind.clone(),
        TraceData::TokenUsage(u) => format!(
            "Tokens: {} ein ({} aus Cache) · {} aus",
            u.input_tokens, u.cached_input_tokens, u.output_tokens
        ),
        TraceData::Done => "fertig".to_string(),
        TraceData::None => String::new(),
        TraceData::Unbekannt(_) => "(unbekannter Ereignistyp)".to_string(),
    }
}

/// Auf eine Zeile bringen und kürzen — die Zeitleiste hat eine Zeile je Eintrag.
///
/// Gleicht `agentkit::one_line`, ist aber bewusst eigener Code: acht Zeilen
/// sind der Preis dafür, dass dieses Crate NICHT am agentkit-Crate hängt (siehe
/// README, „Bewusste Design-Entscheidungen") — die Naht zum Agenten ist die
/// Datei, nicht ein gemeinsamer Typ.
fn kurz(s: &str, max: usize) -> String {
    let flach: String = s
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    if flach.chars().count() > max {
        format!("{}…", flach.chars().take(max).collect::<String>())
    } else {
        flach
    }
}
