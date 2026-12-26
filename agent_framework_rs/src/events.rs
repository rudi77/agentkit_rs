//! Events & Event-Bus — *was passiert* entkoppelt von *wie es angezeigt wird*.
//!
//! Der Agent-Loop `publish`-t neutrale, typisierte [`AgentEvent`]s. Das ist der
//! ganze Trick hinter "Streaming" und "Event-basiert": ein Producer/Consumer-Muster
//! um denselben Loop. Mehrere Consumer (UI-Renderer, Metriken, Logger) abonnieren
//! denselben Strom.
//!
//! Anders als in Python gibt es hier kein dynamisches `data: Any`, sondern eine
//! typisierte [`EventData`]-Enum — strukturell aber dasselbe Event-Modell.

use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

// Event-Typen — als &'static str-Konstanten, damit `event.type` (wie in Python)
// vergleichbar bleibt.
pub const STEP: &str = "step"; // ein neuer Loop-Schritt beginnt
pub const TEXT_DELTA: &str = "text_delta"; // ein Stück der Antwort (Streaming-Token)
pub const THINKING_DELTA: &str = "thinking_delta"; // a piece of the model's thinking/reasoning (no Python counterpart)
pub const TOOL_CALL: &str = "tool_call"; // Agent ruft ein Tool auf
pub const TOOL_RESULT: &str = "tool_result"; // Ergebnis eines Tools
pub const PLAN: &str = "plan"; // der Agent hat seinen Plan / seine Todo-Liste aktualisiert
pub const PLANNING: &str = "planning"; // Modus PLAN: ein Plan wartet auf Freigabe
pub const FINAL: &str = "final"; // finale Antwort steht
pub const ERROR: &str = "error"; // ein Tool/Call ist schiefgegangen
pub const CANCELLED: &str = "cancelled"; // Auftrag wurde mittendrin abgebrochen
pub const DONE: &str = "done"; // Auftrag komplett abgearbeitet (auch nach Abbruch)
pub const STRUCTURED: &str = "structured"; // strukturierte Nutzlast eines Frontends/Erweiterungs-Crates
pub const TOKEN_USAGE: &str = "token_usage"; // gemessener Verbrauch eines Modell-Calls (kein Python-Pendant)
pub const BACKGROUND_RESULT: &str = "background_result"; // Ergebnis eines Hintergrund-Sub-Agenten eingespielt (kein Python-Pendant)

/// Configuration at the start of a traced run, before its first step.
pub const RUN_MANIFEST: &str = "run_manifest";
/// Outcome and elapsed time of the same run, immediately before `done`.
pub const RUN_OUTCOME: &str = "run_outcome";

/// `kind` des Kontext-Datensatzes, den [`crate::Agent::run_on_bus`] am Ende
/// jedes Laufs veröffentlicht: „was steht im Kontext DIESES Agenten".
///
/// Ein `kind`, kein eigener Ereignistyp — der Kern beschreibt damit nicht den
/// Verlauf, sondern legt Diagnose-Daten daneben. Die Frontends überspringen
/// `Structured` in ihrer Erzählung; wer den Namen kennt, deutet ihn (TUI:
/// `/context`, agentkit-viz: der Kontext-Reiter, der ihn als String spiegelt).
pub const CONTEXT_SNAPSHOT: &str = "context_snapshot";

/// `kind` des Datensatzes mit den ctxman-Ereignissen eines Schritts
/// (`segment_externalized`, `compaction_completed`, `watermark_crossed`, …) —
/// nur mit Feature `ctxman` und aktivem verwalteten Kontext. Er macht die
/// GC-Entscheidungen im Trace sichtbar, nicht nur in `<ctx>/events.jsonl`.
/// `compaction_failed` comes from agentkit and is only here.
pub const CTX_EVENTS: &str = "ctx_events";

/// `kind` of the record the agent publishes before every pause after a failed
/// connection to the model (only with [`crate::Agent::connect_retry_budget`]
/// set). Payload: `failures`, `wait_ms` (the pause that starts now),
/// `elapsed_ms` (since the first failure), `budget_ms` and `error`. A `kind`,
/// not a new event type - the `type` strings are a contract; the CLI and the
/// TUI show the record as one line.
pub const CONNECT_RETRY: &str = "connect_retry";

/// Emitted before trying another model on overload. `model` is the next
/// model's display label. No provider response body is included.
pub const MODEL_FALLBACK: &str = "model_fallback";
/// `kind` of the structured event before a request is repeated without the
/// images of the prompt or of `read_file`, because the model refused them.
pub(crate) const IMAGES_DROPPED: &str = "images_dropped";

/// `kind` of the record for every finished non-streamed model call
/// ([`crate::Llm::complete`]: compaction, fact extraction). Payload:
/// `usage_reported`; if true, the call's `token_usage` event is on the bus as
/// well. A provider without usage reports emits no `token_usage`, and such a
/// call belongs to no `step`, so this is the only trace of it. Streamed calls
/// have no such record; each belongs to a step.
pub const MODEL_CALL: &str = "model_call";

/// `kind` of the record for a step whose model call was never sent (payload:
/// `step`): the run was stopped after the step had begun, during a compaction
/// or the wait for the rate limit for example, or its context could not be
/// rendered. Comes before the step's `error` event if a stop ended that wait.
pub const MODEL_CALL_SKIPPED: &str = "model_call_skipped";

/// Counts the model calls of an event stream, also those of a provider that
/// reports no usage: every `complete()` call has a [`MODEL_CALL`] record, and
/// a streamed call is known from its `token_usage` or at least from its step.
#[derive(Debug, Clone, Default)]
pub struct ModelCallCount {
    /// `complete()` calls, and how many of them also have a `token_usage`.
    complete: u64,
    metered_complete: u64,
    /// All `token_usage` events.
    metered: u64,
    /// Steps, without those whose call was never sent.
    steps: u64,
}

impl ModelCallCount {
    /// Takes one event of the stream into account.
    pub fn observe(&mut self, event: &AgentEvent) {
        match &event.data {
            EventData::TokenUsage(_) => self.metered += 1,
            EventData::Step { .. } if event.etype == STEP => self.steps += 1,
            EventData::Structured { kind, payload } if kind == MODEL_CALL => {
                self.complete += 1;
                self.metered_complete += u64::from(payload["usage_reported"] == true);
            }
            EventData::Structured { kind, .. } if kind == MODEL_CALL_SKIPPED => {
                self.steps = self.steps.saturating_sub(1);
            }
            _ => {}
        }
    }

    /// The model calls so far. The last `open` steps are left out as long as
    /// no usage is reported for them (0 to count every call that started).
    pub fn calls(&self, open: u64) -> u64 {
        // The usage of a `complete()` call must not stand in for a step.
        let streamed = self.metered.saturating_sub(self.metered_complete);
        self.complete + streamed.max(self.steps.saturating_sub(open))
    }
}

/// A queued user message entered the history before a model step (`{"text": ...}`).
pub const USER_MESSAGE: &str = "user_message";

/// Render a switch notice on one terminal line. A project .env can supply
/// the label, so keep control characters out of the terminal.
pub fn model_fallback_line(payload: &Value) -> Option<String> {
    let model = payload
        .get("model")?
        .as_str()?
        .replace(char::is_control, "�");
    Some(format!("Model overloaded, trying {model}"))
}

/// The one status line for a [`CONNECT_RETRY`] payload (CLI and TUI share it):
/// that the connection failed, how long the next pause is and how much of the
/// budget is gone. `None` for a payload of another shape.
pub fn connect_retry_line(payload: &Value) -> Option<String> {
    let secs = |key: &str| Some(payload.get(key)?.as_u64()? as f64 / 1000.0);
    Some(format!(
        "model connection failed ({}x), retrying in {:.1}s; {:.0}s of {:.0}s used: {}",
        payload.get("failures")?.as_u64()?,
        secs("wait_ms")?,
        secs("elapsed_ms")?,
        secs("budget_ms")?,
        payload.get("error")?.as_str()?,
    ))
}

/// Die Nutzlast eines Events. Ersetzt Pythons dynamisches `data: Any` durch eine
/// typisierte Variante — die `type`-Strings bleiben dieselben.
///
/// `Serialize` (kein `Deserialize`): der Kern legt seinen Ereignisstrom als
/// NDJSON ab ([`crate::trace`]), liest ihn aber nie zurück — [`AgentEvent::etype`]
/// ist ein `&'static str` und wäre gar nicht deserialisierbar. Wer den Trace
/// liest, definiert eigene Spiegeltypen.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventData {
    Step {
        step: usize,
    },
    TextDelta(String),
    ToolCall {
        name: String,
        args: Value,
    },
    ToolResult {
        name: String,
        result: String,
    },
    Error {
        name: Option<String>,
        error: String,
    },
    /// Der aktualisierte Plan als strukturierte Schrittliste (nicht vorgerendert),
    /// damit Konsumenten ihn selbst darstellen oder auswerten können (Spec: „Daten =
    /// das Plan-Objekt selbst"). Rendern via [`crate::render_steps`].
    Plan(Vec<crate::planning::Step>),
    /// Ergebnis des nicht-ausführenden Planning Mode: minimaler Lösungsansatz,
    /// Constraints und ein validierter Abhängigkeitsgraph.
    Planning(crate::planning::PlanningOutput),
    Final(String),
    Cancelled {
        where_: String,
    },
    /// Strukturierte Nutzlast eines Frontends/Erweiterungs-Crates. Der Kern kennt
    /// den Inhalt bewusst NICHT — `kind` benennt ihn, `payload` trägt ihn. So kann
    /// z. B. agentkit-swarm seine Ereignisse verlustfrei über den Bus schicken,
    /// ohne dass der Agent-Kern den Schwarm kennenlernt (Abhängigkeitsrichtung).
    /// Für Renderer und TUI ist es eine einzelne kompakte Zeile; ausgewertet wird
    /// es erst von Konsumenten, die `kind` kennen.
    Structured {
        kind: String,
        payload: Value,
    },
    /// Verbrauch EINES Modell-Calls, so wie der Provider ihn gemeldet hat. Je
    /// Call höchstens einmal; wer Summen will (je Lauf, je Agent), addiert —
    /// über `source` getrennt, denn Sub-Agenten und Schwarm-Mitglieder
    /// melden in denselben Bus.
    TokenUsage(crate::llm::Usage),
    /// Ein Hintergrund-Sub-Agent (`task` mit `run_in_background`) ist fertig, und
    /// sein Ergebnis wurde gerade in den Verlauf des Orchestrators eingespielt.
    ///
    /// Ein eigenes Ereignis, weil das Einspielen sonst unsichtbar bliebe: die
    /// Events des Sub-Agenten selbst tragen SEINE `source` und enden mit seinem
    /// DONE, der Orchestrator aber erfährt das Ergebnis erst später, an einer
    /// Schrittgrenze — und genau diesen Moment zeigt erst dieses Ereignis.
    /// `source` ist die des Orchestrators. `result` ist der eingespielte Text,
    /// also gegebenenfalls wie ein Tool-Ergebnis gekürzt.
    BackgroundResult {
        id: String,
        kind: String,
        result: String,
    },
    Done,
    None,
}

impl EventData {
    /// Keep exhaustive matches on the public enum compatible. Thinking uses
    /// its own event type and a structured payload so answer consumers ignore it.
    pub fn thinking_delta(text: String) -> Self {
        Self::Structured {
            kind: THINKING_DELTA.into(),
            payload: Value::String(text),
        }
    }
}

/// Ein typisiertes Agenten-Event (entspricht `AgentEvent` aus Python).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AgentEvent {
    pub etype: &'static str,
    pub data: EventData,
    pub task_id: i64,
    /// leer = Haupt-Agent; bei Sub-Agents deren Label (z. B. "delegate:Wien").
    pub source: String,
    /// Die `tool_call_id` des Modells — verbindet `tool_call`, `tool_result`
    /// und ein etwaiges `error` DESSELBEN Aufrufs.
    ///
    /// Im Umschlag statt in der Nutzlast, weil sie dasselbe tut wie `task_id`
    /// und `source`: sie ordnet ein Ereignis zu, statt es zu beschreiben. Ohne
    /// sie ist die Zuordnung bei mehreren Tool-Aufrufen in EINEM Schritt
    /// Ratearbeit über die Reihenfolge — das Modell darf parallel aufrufen, und
    /// der Agent führt sie auch parallel aus.
    ///
    /// Leer bei allem, was nicht zu einem Tool-Aufruf gehört.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub call_id: String,
    /// Elapsed milliseconds for one tool invocation (`tool_result`) or
    /// since run start (`final`, `done`). Zero includes sub-millisecond calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Process-local identity shared by events of one traced agent invocation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<u64>,
    /// `token_usage` only: label of the model that used the tokens
    /// ([`crate::Llm::trace_label`]), which can be a fallback or a separate
    /// compaction model. `None` for a model without a label. Not part of
    /// [`crate::Usage`], which holds only counts that can be summed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl AgentEvent {
    pub fn new(etype: &'static str, data: EventData) -> Self {
        Self::with_meta(etype, data, -1, String::new())
    }

    pub fn with_meta(etype: &'static str, data: EventData, task_id: i64, source: String) -> Self {
        AgentEvent {
            etype,
            data,
            task_id,
            source,
            call_id: String::new(),
            duration_ms: None,
            run_id: None,
            model: None,
        }
    }

    /// The usage of one model call and the label of the model that ran it.
    pub(crate) fn token_usage((model, usage): crate::llm::ModelUsage) -> Self {
        AgentEvent {
            model,
            ..AgentEvent::new(TOKEN_USAGE, EventData::TokenUsage(usage))
        }
    }

    pub(crate) fn with_duration(mut self, duration: std::time::Duration) -> Self {
        self.duration_ms = Some(duration.as_millis() as u64);
        self
    }

    /// Die Korrelations-ID setzen (Builder, damit die bestehenden
    /// Konstruktoren unverändert bleiben).
    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = call_id.into();
        self
    }

    /// Ein [`EventData::Structured`]-Event bauen — die Abkürzung für
    /// Erweiterungs-Crates und den Trace, die sonst dreimal dieselbe Zeile
    /// schreiben müssten.
    pub fn structured(kind: &str, payload: Value, task_id: i64, source: &str) -> Self {
        AgentEvent::with_meta(
            STRUCTURED,
            EventData::Structured {
                kind: kind.to_string(),
                payload,
            },
            task_id,
            source.to_string(),
        )
    }

    /// Visible thinking from this agent or a helper. It never contributes to
    /// [`Self::text`], the final answer or the conversation history.
    pub fn thinking_text(&self) -> Option<&str> {
        match &self.data {
            EventData::Structured { kind, payload }
                if self.etype == THINKING_DELTA && kind == THINKING_DELTA =>
            {
                payload.as_str()
            }
            _ => None,
        }
    }

    /// Bequemer Zugriff auf den finalen/abschließenden Text, falls vorhanden.
    pub fn text(&self) -> Option<&str> {
        match &self.data {
            EventData::Final(s) | EventData::TextDelta(s) => Some(s),
            _ => None,
        }
    }
}

/// Minimaler Pub/Sub: ein `publish`, beliebig viele Subscriber-Queues.
///
/// Entspricht Pythons `EventBus` (mehrere `queue.Queue`-Subscriber). Hier über
/// `std::sync::mpsc`-Kanäle; `subscribe()` gibt den Empfänger zurück.
#[derive(Clone, Default)]
pub struct EventBus {
    subscribers: Arc<Mutex<Vec<Sender<AgentEvent>>>>,
    // Trace readers group by source even after DONE. Keep names reserved
    // for the lifetime of the bus, including all its clones.
    subagent_sources: Arc<Mutex<HashSet<String>>>,
    /// Optionaler Mitschnitt (`--trace DIR`). Sitzt am BUS, nicht an einem
    /// einzelnen Consumer: sonst hinge der Trace daran, dass ein bestimmtes
    /// Frontend gerade zuhört — Ereignisse nach dem Abschluss-DONE (Nachzügler
    /// eines Sub-Agenten) fehlten, und jedes weitere Frontend bräuchte seine
    /// eigene Verdrahtung.
    trace: Option<Arc<crate::trace::TraceWriter>>,
    run_manifests: bool,
    run_id: Option<u64>,
}

impl EventBus {
    pub fn new() -> Self {
        EventBus::default()
    }

    /// Ein Bus, der jedes Ereignis zusätzlich als NDJSON mitschreibt.
    pub fn with_trace(trace: Arc<crate::trace::TraceWriter>) -> Self {
        EventBus {
            trace: Some(trace),
            ..Self::with_run_manifests()
        }
    }

    /// Include run boundaries when a subscriber forwards events to a trace
    /// after adding its own metadata, such as a work item and attempt ID.
    pub fn with_run_manifests() -> Self {
        Self {
            run_manifests: true,
            ..Self::default()
        }
    }

    /// Separate buses can write to one trace (parallel CLI jobs). A clone
    /// keeps its own ID so helpers cannot overwrite their parent's identity.
    pub(crate) fn for_run(&self) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            run_id: self
                .run_manifests
                .then(|| NEXT.fetch_add(1, Ordering::Relaxed)),
            ..self.clone()
        }
    }

    pub(crate) fn run_id(&self) -> Option<u64> {
        self.run_id
    }

    /// Keep the role before ':' for ACP and put the counter near the front
    /// so the TUI can show it even when it clips a long prompt.
    pub(crate) fn reserve_subagent_source(&self, base: String) -> String {
        let mut used = self.subagent_sources.lock().unwrap();
        if used.insert(base.clone()) {
            return base;
        }
        let (role, prompt) = base.split_once(':').unwrap_or((&base, ""));
        let mut id = used.len() + 1;
        loop {
            let source = format!("{role}:[{id}]{prompt}");
            // A prompt may itself start with a counter.
            if used.insert(source.clone()) {
                return source;
            }
            id += 1;
        }
    }

    /// Neuen Subscriber anlegen — gibt den Empfänger (wie eine `queue.Queue`) zurück.
    ///
    /// **Wer blockierend liest, darf den Bus nicht selbst behalten.** Die
    /// Sender-Enden liegen IM Bus, nicht beim Empfänger: solange irgendein
    /// [`EventBus`]-Klon lebt, liefert `recv()` niemals `Disconnected`. Ein
    /// Consumer, der auf ein Abschluss-Event wartet und nebenbei einen eigenen
    /// Klon hält, hängt deshalb für immer, wenn der Producer-Thread stirbt
    /// (Panik in einem Tool) — das Event kommt nicht mehr, und der Kanal schließt
    /// nicht. Entweder den Bus per Move an den Producer geben (so macht es die
    /// CLI in `run_task`) oder nicht blockierend lesen (so macht es das TUI mit
    /// `try_recv` in seiner Render-Schleife).
    pub fn subscribe(&self) -> Receiver<AgentEvent> {
        let (tx, rx) = channel();
        self.subscribers.lock().unwrap().push(tx);
        rx
    }

    /// Sends the event to all current subscribers (and writes it to the trace).
    pub fn publish(&self, mut event: AgentEvent) {
        event.run_id = event.run_id.or(self.run_id);
        if let Some(trace) = &self.trace {
            trace.write_event(&event);
        }
        // A failed send means the receiver is gone for good. Dropping the sender
        // keeps a long-lived bus from cloning every event for past subscribers.
        self.subscribers
            .lock()
            .unwrap()
            .retain(|tx| tx.send(event.clone()).is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_removes_subscribers_whose_receiver_is_gone() {
        let bus = EventBus::new();
        let first = bus.subscribe();
        drop(bus.subscribe());
        let last = bus.clone().subscribe();
        assert_eq!(bus.subscribers.lock().unwrap().len(), 3);

        for text in ["one", "two"] {
            bus.publish(AgentEvent::new(FINAL, EventData::Final(text.into())));
            assert_eq!(bus.subscribers.lock().unwrap().len(), 2);
        }

        for rx in [first, last] {
            let texts: Vec<String> = rx
                .try_iter()
                .filter_map(|event| event.text().map(str::to_string))
                .collect();
            assert_eq!(texts, ["one", "two"]);
        }
    }
}
