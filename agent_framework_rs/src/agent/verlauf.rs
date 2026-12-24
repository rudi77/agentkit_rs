//! Die Historie des Agenten als eine Fassade über ihre zwei Senken.
//!
//! Der Verlauf wird doppelt geführt: `ShortTermMemory` immer (für Frontends
//! der Spiegel, ohne ctxman zugleich die Wahrheit), mit Feature `ctxman` und
//! gesetztem Kontext zusätzlich der `ManagedContext`, der dann die
//! Provider-Messages rendert. Jede Schreibstelle muss BEIDE bedienen — wer
//! eine vergisst, merkt es nur mit eingeschaltetem Feature. Deshalb schreibt,
//! rendert und verwaltet hier eine einzige Stelle, und die `#[cfg]`-Weichen
//! stehen nur in diesem Modul.
//!
//! Eine borgende Sicht statt eines eigenen Besitzers: `Agent::memory` und
//! `Agent::context` sind öffentliche Felder, die Frontends direkt lesen; sie
//! bleiben, wo sie sind. Und kein Trait: beide Senken werden gleichzeitig
//! beschrieben, nicht wahlweise.

#[cfg(feature = "ctxman")]
use crate::context::{ManagedContext, RenderError};
use crate::llm::{Llm, ModelUsage};
use crate::memory::{call_ids, is_system_prompt, ShortTermMemory, ABGEBROCHEN_ERGEBNIS};
use crate::tools::CarrierId;
use serde_json::{json, Value};
use std::collections::HashSet;

use super::{to_assistant_dict, COMPACT_KEEP_LAST};

/// Schreib- und Lesezugriff auf beide Senken für die Dauer eines Aufrufs
/// (gebaut von `Agent::verlauf`).
pub(super) struct Verlauf<'a> {
    pub(super) memory: &'a mut ShortTermMemory,
    #[cfg(feature = "ctxman")]
    pub(super) context: Option<&'a ManagedContext>,
}

/// Womit ein Schritt das Modell fragt — das Ergebnis von [`Verlauf::render`].
///
/// Ohne Feature `ctxman` entsteht nur `Roh`; die übrigen Fälle bleiben im Typ,
/// damit `drive_inner` ohne `#[cfg]` auskommt.
#[cfg_attr(not(feature = "ctxman"), allow(dead_code))]
pub(super) enum Render {
    /// Kein verwalteter Kontext: die rohe Historie aus `memory`.
    Roh,
    /// Die von ctxman gerenderten Provider-Messages.
    Verwaltet(Vec<Value>),
    /// Die GC kann nichts mehr freigeben; der Schritt weicht auf die rohe
    /// Historie aus (Begründung beim Aufrufer). Trägt die Meldung.
    UeberBudget(String),
    /// Der Render ist gescheitert; der Lauf endet.
    Fehler(String),
}

impl Verlauf<'_> {
    /// A new run starts; its task is the next user message.
    pub(super) fn begin_run(&self) {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            ctx.begin_run();
        }
    }

    /// Hängt eine User-Nachricht an (Auftrag oder Einwurf des Harness).
    pub(super) fn add_user(&mut self, text: &str) {
        self.memory.add_user(text);
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            ctx.add_user(text);
        }
    }

    /// The IDs of all tool calls so far. The managed context may know more than
    /// `memory`: it can be resumed without a session file.
    pub(super) fn call_ids(&self) -> HashSet<String> {
        #[allow(unused_mut)]
        let mut ids = call_ids(&self.memory.messages);
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            ids.extend(ctx.call_ids());
        }
        ids
    }

    /// Hängt einen Assistant-Zug an (Text und/oder Tool-Aufrufe).
    pub(super) fn add_assistant(&mut self, content: Option<&str>, tool_calls: &[Value]) {
        self.memory.add(to_assistant_dict(content, tool_calls));
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            ctx.add_assistant(content, tool_calls);
        }
    }

    /// Appends the result of the tool call `id`. `carrier`: it carries
    /// something a tool must know the model still sees.
    pub(super) fn add_tool_result(
        &mut self,
        id: &str,
        name: &str,
        result: &str,
        carrier: Option<CarrierId>,
    ) {
        self.memory
            .add(json!({"role": "tool", "tool_call_id": id, "content": result}));
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            ctx.add_tracked_result(id, name, result, carrier);
        }
        #[cfg(not(feature = "ctxman"))]
        let _ = (name, carrier);
    }

    /// Gibt jedem dieser (wegen eines Abbruchs nie ausgeführten) Tool-Aufrufe ein
    /// Platzhalter-Ergebnis. Ohne das bliebe eine Assistant-Nachricht mit
    /// `tool_calls` ohne `tool`-Antworten im Verlauf, und der Provider lehnte
    /// jede Folgeanfrage der Sitzung mit HTTP 400 ab.
    pub(super) fn aufrufe_abschliessen(&mut self, tool_calls: &[Value]) {
        for tc in tool_calls {
            let id = tc["id"].as_str().unwrap_or("");
            let name = tc["function"]["name"].as_str().unwrap_or("");
            self.add_tool_result(id, name, ABGEBROCHEN_ERGEBNIS, None);
        }
    }

    /// Rendert die Provider-Messages, falls ctxman den Kontext führt.
    pub(super) fn render(&self) -> Render {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            return match ctx.render() {
                Ok(m) => Render::Verwaltet(m),
                Err(RenderError::OverBudget(e)) => Render::UeberBudget(e),
                Err(e) => Render::Fehler(e.to_string()),
            };
        }
        Render::Roh
    }

    /// Was die Kontextverwaltung seit dem letzten Abholen entschieden hat
    /// (GC, Watermark) — leer ohne verwalteten Kontext.
    pub(super) fn take_ctx_events(&self) -> Vec<Value> {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            return ctx.take_events();
        }
        Vec::new()
    }

    /// The carriers whose full result the managed context no longer shows,
    /// since the last call. Empty without a managed context.
    pub(super) fn take_left_carriers(&self) -> Vec<CarrierId> {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            return ctx.take_left_carriers();
        }
        Vec::new()
    }

    /// The managed context's compaction and fact-extraction calls since the
    /// last call, `None` for one without a usage entry of its own. Empty
    /// without a managed context.
    pub(super) fn take_ctx_calls(&self) -> Vec<Option<ModelUsage>> {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            let mut calls: Vec<Option<ModelUsage>> =
                ctx.take_model_usage().into_iter().map(Some).collect();
            calls.resize(calls.len().max(ctx.take_call_count()), None);
            return calls;
        }
        Vec::new()
    }

    /// Jedes Segment des verwalteten Kontexts einzeln, für den
    /// Kontext-Datensatz — `None` ohne verwalteten Kontext.
    pub(super) fn segment_details(&self) -> Option<Value> {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            return Some(ctx.segment_details());
        }
        None
    }

    /// Sichert den Snapshot des verwalteten Kontexts (ohne ihn: nichts zu tun).
    pub(super) fn speichern(&self) -> Result<(), String> {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            ctx.mirrors(&self.memory.messages);
            return ctx.save();
        }
        Ok(())
    }

    /// Vergisst die Unterhaltung in beiden Senken; der System-Prompt bleibt.
    pub(super) fn zuruecksetzen(self) -> Result<(), String> {
        let system = self
            .memory
            .messages
            .iter()
            .find(|m| is_system_prompt(m))
            .and_then(|m| m["content"].as_str())
            .map(str::to_string);
        *self.memory = ShortTermMemory::new(system.as_deref());
        #[cfg(feature = "ctxman")]
        if let Some(context) = self.context {
            context.reset()?;
        }
        Ok(())
    }

    /// Baut den verwalteten Kontext aus dem (gerade gekürzten) Spiegel neu
    /// auf — ctxman hat keine Kürzungs-API.
    pub(super) fn neu_aufbauen(&self) -> Result<(), String> {
        #[cfg(feature = "ctxman")]
        if let Some(context) = self.context {
            return context.rebuild_from(&self.memory.messages);
        }
        Ok(())
    }

    /// Übernimmt einen geladenen Verlauf als neuen Zustand beider Senken.
    pub(super) fn uebernehmen(self, memory: ShortTermMemory) {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            ctx.replay(&memory.messages);
        }
        *self.memory = memory;
    }

    /// Verdichtet auf Kommando: mit ctxman dessen GC, sonst die naive
    /// Zusammenfassung über `memory` (dort lenkt `hint` sie).
    pub(super) fn verdichten_jetzt(self, llm: &dyn Llm, hint: Option<&str>) -> bool {
        #[cfg(feature = "ctxman")]
        if let Some(ctx) = self.context {
            return ctx.compact_now();
        }
        // A run that ended at its step limit leaves results the model has not
        // seen yet.
        let keep = COMPACT_KEEP_LAST.max(self.memory.unseen().unwrap_or(0));
        self.memory.compact_with_hint(llm, keep, hint)
    }
}
