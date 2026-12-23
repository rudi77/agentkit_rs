//! Das `swarm`-Tool — ein Agent baut sich seinen Schwarm zur Laufzeit selbst.
//!
//! Bisher war ein Schwarm eine Compile-Zeit-Entscheidung: der Aufrufer baut
//! jeden [`Agent`] in Rust und verdrahtet die Topologie. Hier kommt beides aus
//! dem Modell: der Orchestrator beschreibt in EINEM Tool-Aufruf, welche
//! Mitglieder er braucht (System-Prompt, Tool-Teilmenge, Skills, Strategie),
//! wer mit wem reden darf und wann der Schwarm fertig ist. Das Tool baut daraus
//! einen frischen Schwarm, lässt ihn bis zum Abschluss laufen und gibt dessen
//! Ergebnis als Tool-Result zurück.
//!
//! Strukturell ist das die Schwester von agentkits `roles.rs::add_task_tool`:
//! eine freie Funktion, kein neuer Typ-Baum, und pro Aufruf frische Agenten aus
//! dem geteilten LLM. Der Unterschied ist die Ebene — statt EINES Sub-Agenten
//! entsteht ein Netz gleichrangiger Agenten mit Mailboxen und Konsens.
//!
//! Zwei Invarianten, die den Rest des Designs tragen:
//!
//! - **Keine Rekursion.** Die Registry eines Mitglieds wird von Grund auf aus
//!   [`CodingTools`] gebaut und enthält weder `swarm` noch `task` — genau wie
//!   Sub-Agenten in agentkit nie das `task`-Tool bekommen.
//! - **Der Lauf gehört dem Orchestrator.** Bus und Stop-Knopf kommen aus dessen
//!   [`RunHandle`], nicht aus der Registrierzeit: die Turns der Mitglieder
//!   landen live im selben Event-Strom (getaggt mit `source` = Agent-ID), und
//!   Esc im TUI beendet den Schwarm.

use crate::completion::{CompletionPolicy, CompletionReason, SwarmResult};
use crate::events::SwarmEvent;
use crate::member::build_member_tools_for_run;
use crate::runtime::{SwarmBuilder, DEFAULT_MAX_HOPS};
use crate::spec::{peers_of, pruefe, schema, AgentSpec, Geprueft, SwarmLimits, SwarmSpec};
use agentkit::coding::{CodingTools, HELPER_TOKEN_BUDGET, READ_ONLY_TOOLS};
use agentkit::events::{AgentEvent, EventBus, EventData, TOOL_RESULT};
use agentkit::llm::Llm;
use agentkit::{
    parse_tools_field, strategy_from_str, truncate, Agent, AgentRole, McpHub, RunHandle, Skills,
    Strategy, ToolRegistry, SKILL_SYSTEM,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::Duration;

/// Was der Schwarm-Baukasten von seinem Frontend braucht. Entspricht der
/// Parameterliste von agentkits `add_task_tool`, nur als Struct — die Liste
/// wäre sonst zehn Positionen lang.
pub struct SwarmToolConfig {
    /// Lauf-Kontext des Orchestrators (Bus + Stop-Knopf zur Laufzeit).
    pub run: RunHandle,
    /// Geteiltes LLM aller Mitglieder.
    pub llm: Arc<dyn Llm>,
    /// Die Sandbox-Tools des Orchestrators — jedes Mitglied bekommt einen Klon mit
    /// eigenem Lauf-Kontext; darin stecken Workspace, Freigabe-Callback und
    /// Shell-Timeout.
    pub coding: CodingTools,
    /// Skills-Verzeichnis des Frontends; Mitglieder fordern es per `skills: true` an.
    pub skills: Option<Skills>,
    /// Vordefinierte Rollen (`--agents DIR`) — im Spec per Name referenzierbar.
    pub roles: Vec<AgentRole>,
    /// Geteilter MCP-Hub; Mitglieder bekommen die beim Bau aktiven Server-Tools.
    pub mcp: Arc<McpHub>,
    /// `--dry-run` des Orchestrators: gilt für die fertige Registry jedes
    /// Mitglieds. Ein Schwarm darf nicht schreiben dürfen, was sein Erzeuger nicht darf.
    pub dry_run: bool,
    pub limits: SwarmLimits,
    /// Zusätzliche Tools für JEDES Mitglied, mit dessen Agent-ID aufgerufen.
    ///
    /// Der Schwarm weiß nicht, was darin registriert wird — er kennt genauso wenig
    /// den Wissensgraphen wie agentkit den Schwarm kennt. Nötig ist die Naht, weil
    /// Mitglieder ihre Registry hier gebaut bekommen und die Tools des
    /// Orchestrators deshalb nicht erben: ohne sie hätte der Erzeuger eines
    /// Schwarms Fähigkeiten, die seine Mitglieder nicht haben.
    ///
    /// Die Agent-ID geht mit, damit ein Tool den echten Autor kennt — dasselbe
    /// Prinzip wie bei `swarm_send`, wo `from` immer aus dem Kontext kommt.
    pub extra_member_tools: Option<ExtraMemberTools>,
    /// Token-Budget für einen verwalteten Kontext JE MITGLIED (ctxman), oder
    /// `None`. Kommt aus `ExtraToolCtx::helper_ctx_budget` des Erzeugers: ein
    /// Schwarm, dessen Orchestrator sein Kontext-Management hat, dessen
    /// Mitglieder aber nicht, hat das Problem nur verschoben. Ohne Feature
    /// `ctxman` wird der Wert ignoriert.
    pub helper_ctx_budget: Option<u32>,
}

/// Siehe [`SwarmToolConfig::extra_member_tools`].
pub type ExtraMemberTools = Arc<dyn Fn(&mut ToolRegistry, &str) + Send + Sync>;

/// Prompt-Fragment für den Orchestrator — anzuhängen, wenn das `swarm`-Tool
/// registriert ist (Gegenstück zu agentkits `SUBAGENT_SYSTEM`).
pub const SWARM_SYSTEM: &str = "Für Aufgaben, die mehrere gleichrangige Perspektiven \
brauchen, die MITEINANDER reden müssen (Entwurf ↔ Kritik ↔ Test, kontroverse Bewertungen, \
Aushandeln eines gemeinsamen Ergebnisses), kannst du mit dem Tool 'swarm' zur Laufzeit einen \
Agenten-Schwarm erzeugen: du legst Mitglieder, System-Prompts, Tool-Zugriff und Topologie \
selbst fest. Der Aufruf blockiert, bis der Schwarm per Konsens (oder an einem Limit) endet, \
und liefert dir das Ergebnis; DU fasst es anschließend für den Nutzer zusammen.\n\
Wähle bewusst:\n\
- Eine abgegrenzte Teilaufgabe, die EIN Spezialist allein erledigt -> nimm 'task', nicht 'swarm'.\n\
- Etwas, das du selbst schnell erledigst -> mach es selbst.\n\
- Erst wenn die Agenten einander brauchen (Antworten, Kritik, Abstimmung), lohnt 'swarm'.\n\
Halte den Schwarm klein (2-4 Mitglieder), gib jedem Mitglied eine klare, unterschiedliche \
Rolle und formuliere im 'auftrag', woran der Schwarm erkennt, dass er fertig ist. Gib jedem Mitglied zusätzlich einen 'charakter' — den Urteilsstil neben der Rolle — und mache die Charaktere bewusst UNTERSCHIEDLICH: ein Schwarm aus drei gleich tickenden Mitgliedern hat dieselben blinden Flecken wie ein einzelner Agent. \
Schreibzugriff bekommen Mitglieder nur, wenn du ihn ausdrücklich anforderst — mehrere \
schreibende Mitglieder teilen sich EINEN Workspace.";

/// Fester Teil des System-Prompts jedes Mitglieds: das Schwarm-Protokoll. Der
/// rollenspezifische Teil (vom Modell oder aus einer Rolle) kommt dahinter.
const MEMBER_PROTOCOL: &str = "Du bist Mitglied eines Agenten-Schwarms. Eingehende \
Nachrichten erreichen dich im Format [SWARM MESSAGE]; deine Werkzeuge dafür:\n\
- swarm_peers: mit wem du direkt reden darfst\n\
- swarm_send: Nachricht an einen Nachbarn (fire-and-forget; die Antwort kommt später als \
neue Nachricht bei dir an)\n\
- swarm_reply: dem Absender der Nachricht antworten, die du gerade bearbeitest\n\
- swarm_broadcast: an alle Nachbarn\n\
- swarm_propose: den Schwarm-Auftrag als erledigt vorschlagen (mit dem ERGEBNIS als Text)\n\
- swarm_vote: über einen fremden Vorschlag abstimmen\n\
Regeln: Antworte nie ins Leere — wer etwas von dir wollte, bekommt eine Antwort per \
swarm_reply. AUSNAHME ist die Initialaufgabe (Absender 'runtime'): die kommt von der Laufzeit, \
dort gibt es niemanden zum Antworten — verteile sie stattdessen mit swarm_send/swarm_broadcast \
an deine Nachbarn. Meldet ein Send \
'limit_erreicht', ist das Nachrichtenbudget aufgebraucht: schließe dann mit swarm_propose ab, \
Vorschläge und Stimmen zählen nicht gegen das Limit.\n\
Sparsam arbeiten: Finde Stellen mit glob_files/grep und lies mit read_file nur, was du \
wirklich brauchst — dein Gedächtnis bleibt über ALLE Nachrichten hinweg erhalten, jede \
gelesene Datei belastet also jeden weiteren Zug. Und was du verschickst, landet im Kontext \
deiner Nachbarn: schicke Befunde KOMPAKT (Pfade mit Zeilen, Kernaussagen), niemals ganze \
Dateiinhalte.\n\
ZUM ABSCHLUSS: Ein Vorschlag ist das Ergebnis des GANZEN Auftrags, nicht dein Anteil daran. \
Fehlt dir ein Teil, weil ihn ein anderes Mitglied bearbeitet, hol ihn dir mit swarm_send und \
WARTE auf die Antwort. Nur der Text des angenommenen Vorschlags wird zurückgegeben; alles, was \
nicht darin steht, ist verloren. Liegt bereits ein fremder Vorschlag vor, PRÜFE ihn und stimme \
mit swarm_vote darüber ab, statt einen konkurrierenden einzureichen.\n\
ABSTIMMEN heißt PRÜFEN, nicht durchwinken: swarm_vote kennt 'approve' true UND false. Deckt der \
Vorschlag den Auftrag ab und hält deiner Perspektive stand, stimme zu. Lehne ab, wenn Felder \
leer sind, Aussagen ohne Fundstelle dastehen oder deine Perspektive fehlt — und schreib in den \
'comment' KONKRET, was fehlt. Eine Ablehnung ist kein Affront, sondern der Grund, warum ein \
Schwarm besser wird als ein einzelner Agent.\n\
WIRD DEIN VORSCHLAG ABGELEHNT, bekommst du die Begründung als Nachricht: arbeite die Einwände \
ein, hol fehlende Teile bei den zuständigen Mitgliedern und reiche mit swarm_propose einen \
ÜBERARBEITETEN Vorschlag ein. Ein abgelehnter Vorschlag ist keine Sackgasse, sondern die \
nächste Runde.";

/// Der Ergebnis-Schema-Block für den Mitglieds-Prompt, oder leer.
///
/// Warum das mehr bringt als eine Ermahnung: ein Mitglied hat von sich aus nur
/// SEINEN Teil. In einem echten Lauf reichten zwei Mitglieder je ihre eigene
/// Perspektive als Abschluss ein — nicht aus Nachlässigkeit, sondern weil keines
/// wusste, wie ein vollständiges Ergebnis aussieht. Ein deklariertes Schema
/// macht die Lücke sichtbar: wer ein Feld nicht füllen kann, weiß, dass er
/// jemanden fragen muss.
fn ergebnis_schema_block(schema: Option<&Value>) -> String {
    let Some(schema) = schema else {
        return String::new();
    };
    // Ein String kommt roh, alles andere als lesbares JSON.
    let text = match schema.as_str() {
        Some(s) => s.to_string(),
        None => serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string()),
    };
    if text.trim().is_empty() {
        return String::new();
    }
    format!(
        "

Das Gesamtergebnis des Schwarms hat diese Gestalt — ein Abschluss-Vorschlag muss sie VOLLSTÄNDIG ausfüllen, auch die Teile, die andere Mitglieder beigetragen haben:
{text}"
    )
}

/// Der Charakter-Block für den Mitglieds-Prompt, oder leer.
///
/// Zweite Achse neben der Rolle: die ROLLE sagt, worauf ein Mitglied schaut
/// (Architektur, Features, Qualität), der CHARAKTER, wie es urteilt — was es
/// gewichtet, wie hartnäckig es nachbohrt, wann ihm etwas reicht. Beides in ein
/// Freitextfeld zu packen hieß in der Praxis, dass nur die Rolle beschrieben
/// wurde.
///
/// Der Belegmaßstab bleibt bewusst ausgenommen: ein Charakter darf die
/// Gewichtung ändern, nicht die Anforderung an Fundstellen. „Aus dem Bauch
/// heraus" soll heißen „gewichtet anders", nicht „behauptet unbelegt" — sonst
/// erzeugt Vielfalt nur Arbeit, die jemand anders widerlegen muss.
///
/// Steht ganz am ENDE des Prompts, direkt nach der Rolle: davor liegen rund
/// 2000 Zeichen Protokoll, und was hinten steht, prägt ein kleines Modell
/// stärker.
fn charakter_block(charakter: Option<&str>) -> String {
    let text = charakter.map(str::trim).filter(|s| !s.is_empty());
    let Some(text) = text else {
        return String::new();
    };
    format!(
        "\n\nSo urteilst du: {text}\n\
         Das ist dein Stil, nicht dein Maßstab — Behauptungen belegst du weiterhin mit \
         Datei und Zeile. Die anderen Mitglieder ticken bewusst anders als du: reibe dich \
         daran, statt dich anzugleichen. Widersprich, wo du etwas anders siehst, und sag \
         auch, was dir an einem fremden Befund fehlt."
    )
}

/// Generischer Mitglieds-Prompt, wenn weder `system` noch `rolle` gesetzt sind.
///
/// Bewusst so knapp gehalten wie `EXPLORER_SYS` bei den Sub-Agenten: ein
/// Schwarm-Mitglied ohne eigene Rolle hatte bisher keinerlei Sparsamkeits-Vorgabe
/// und las Repos in Gänze ein.
const GENERIC_MEMBER: &str =
    "Erledige deinen Teil des Schwarm-Auftrags gründlich und knapp und arbeite \
konstruktiv mit den anderen Mitgliedern zusammen. Liefere Ergebnisse als kompakte \
Zusammenfassung, nicht als Materialsammlung.";

/// Weicher Fehler ans Modell (kein `Err` — der Orchestrator soll die
/// Spezifikation selbst korrigieren, ohne dass ein ERROR-Event feuert).
fn soft(msg: impl std::fmt::Display) -> Result<String, String> {
    Ok(format!("ERROR: {msg}"))
}

// ------------------------------------------------------------ Mitglieder bauen

/// Tool-Teilmenge eines Mitglieds. Rangfolge: explizites `tools` > Rolle >
/// **read_only als Default** — bewusst enger als bei agentkit-Rollen (dort heißt
/// „nichts angegeben" = alle Tools): ein vom Modell erfundener Agent bekommt
/// Schreibrechte nur, wenn sie ausdrücklich verlangt wurden.
fn member_tools(spec: &AgentSpec, role: Option<&AgentRole>) -> Option<Vec<String>> {
    match spec.tools.as_deref().map(str::trim) {
        Some(s) if s.eq_ignore_ascii_case("alle") || s.eq_ignore_ascii_case("all") => None,
        Some(s) if !s.is_empty() => parse_tools_field(Some(s)),
        // Eine benannte Rolle bringt ihre eigene Teilmenge mit (auch „alle").
        _ => match role {
            Some(r) => r.tools.clone(),
            None => Some(READ_ONLY_TOOLS.iter().map(|s| s.to_string()).collect()),
        },
    }
}

/// System-Prompt eines Mitglieds: Protokoll + Identität/Nachbarn + Rolle.
///
/// `id` ist die GEPRÜFTE (getrimmte) Kennung, nicht `spec.id`: unter der ist das
/// Mitglied im Schwarm registriert, und genau die erwarten `swarm_send` & Co. Ein
/// `" architekt "` aus der Spezifikation hätte sonst einen Prompt ergeben, der
/// eine andere ID nennt als `swarm_peers` liefert.
fn member_system(
    spec: &AgentSpec,
    id: &str,
    role: Option<&AgentRole>,
    peers: &[String],
    ergebnis_schema: Option<&Value>,
) -> String {
    let own = spec
        .system
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| role.map(|r| r.system.clone()))
        .unwrap_or_else(|| GENERIC_MEMBER.to_string());
    let nachbarn = if peers.is_empty() {
        "niemandem (du kannst nur empfangen sowie vorschlagen/abstimmen)".to_string()
    } else {
        peers.join(", ")
    };
    let schema = ergebnis_schema_block(ergebnis_schema);
    let charakter = charakter_block(spec.charakter.as_deref());
    format!(
        "{MEMBER_PROTOCOL}{schema}\n\nDeine Agent-ID ist '{id}'. Du kannst direkt reden mit: {nachbarn}.\n\n{own}{charakter}"
    )
}

/// Baut EIN Mitglied: Tool-Teilmenge + MCP + optionale Skills, System-Prompt aus
/// Protokoll und Rolle. Die Registry entsteht von Grund auf aus [`CodingTools`] —
/// dadurch enthält sie strukturell weder `swarm` noch `task` (keine Rekursion).
fn build_member(
    spec: &AgentSpec,
    id: &str,
    peers: &[String],
    cfg: &SwarmToolConfig,
    ergebnis_schema: Option<&Value>,
) -> Agent {
    let role = spec
        .rolle
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .and_then(|name| cfg.roles.iter().find(|r| r.name == name));

    // Eigener Lauf-Kontext je Mitglied (siehe `build_member_tools`): ein Abbruch
    // des Orchestrators erreicht das Mitglied über `join_with_cancel`.
    let mut system = member_system(spec, id, role, peers, ergebnis_schema);
    let tools = member_tools(spec, role);
    #[allow(unused_mut)]
    let mut member = build_member_tools_for_run(
        &cfg.coding,
        tools.as_deref(),
        |reg, run| {
            cfg.mcp.register_enabled_for_run(reg, Some(run));
            // Frontend-Tools des Erzeugers (heute: der Wissensgraph) — VOR
            // `dry_run_blocking`, damit auch sie geblockt werden, wenn der
            // Orchestrator trocken läuft.
            if let Some(extra) = &cfg.extra_member_tools {
                extra(reg, id);
            }
            if spec.skills {
                if let Some(skills) = &cfg.skills {
                    skills.register(reg);
                    system.push_str("\n\n");
                    system.push_str(SKILL_SYSTEM);
                }
            }
        },
        cfg.dry_run,
    );

    let strategy = match spec
        .strategie
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => strategy_from_str(s),
        None => role.map(|r| r.strategy).unwrap_or(Strategy::React),
    };

    // Eigener, nicht persistenter ctxman-Kontext je Mitglied. Wichtiger als beim
    // Sub-Agenten: das Gedächtnis eines Mitglieds bleibt über ALLE Nachrichten
    // erhalten, sein Kontext wächst also über den ganzen Schwarm-Lauf.
    #[cfg(feature = "ctxman")]
    let kontext = cfg
        .helper_ctx_budget
        .and_then(|b| agentkit::ManagedContext::ephemeral(b, cfg.llm.clone()).ok());
    // `expand_context_ref` muss VOR dem Bau in die Registry — der Agent kopiert sie.
    #[cfg(feature = "ctxman")]
    if let Some(ctx) = &kontext {
        let _ = ctx.set_system(&system);
        ctx.register_tool(&mut member.registry);
    }

    #[allow(unused_mut)]
    let mut agent = member
        .into_builder(cfg.llm.clone())
        .system(&system)
        .strategy(strategy)
        .max_steps(cfg.limits.max_steps)
        .token_budget(HELPER_TOKEN_BUDGET)
        .build();
    #[cfg(feature = "ctxman")]
    {
        agent.context = kontext;
    }
    agent
}

// ------------------------------------------------------ Schwarm-Verkehr im TUI

/// `kind` eines strukturierten Schwarm-Ereignisses auf dem Agent-Bus.
/// Öffentlich, weil ein Betrachter (agentkit-viz) die Datensätze an genau
/// diesem Namen wiedererkennt.
pub const SWARM_EVENT_KIND: &str = "swarm_event";

/// `kind` des abschließenden Ergebnis-Datensatzes eines Schwarm-Laufs.
pub const SWARM_RESULT_KIND: &str = "swarm_result";

/// Übersetzt ein [`SwarmEvent`] in eine menschenlesbare Zeile für den
/// Agent-Event-Strom. `None` = für den Nutzer uninteressant.
///
/// Das `source`-Tag kommt aus [`event_agent`] — EINE Quelle für „zu wem gehört
/// dieses Ereignis", damit Textzeile und strukturierter Datensatz nie
/// auseinanderlaufen.
///
/// Bewusst KEIN neuer AgentEvent-Typ: ein neuer Typ zöge Änderungen im
/// CLI-Renderer und im TUI nach sich, obwohl ein Tool-Ergebnis die Information
/// genauso trägt (im TUI: `[coder] ↳ schwarm: …`).
fn swarm_event_line(event: &SwarmEvent) -> Option<String> {
    // Kurz halten: die Zeilen laufen live durchs Transcript.
    let kurz = |s: &str| truncate(&s.replace('\n', " "), 240);
    match event {
        SwarmEvent::MessageQueued { message } => Some(format!(
            "{} → {} ({}): {}",
            message.from,
            match &message.to {
                crate::Recipient::Agent(id) => id.clone(),
                crate::Recipient::Broadcast => "alle".to_string(),
            },
            message.kind.as_str(),
            kurz(&message.content)
        )),
        SwarmEvent::MessageRejected { message, result } => Some(format!(
            "nicht zugestellt ({}): {} → {:?}",
            result.status_str(),
            message.from,
            message.to
        )),
        SwarmEvent::TurnStarted { agent, message_id } => {
            Some(format!("{agent} bearbeitet {message_id}"))
        }
        SwarmEvent::ProposalCreated { message } => Some(format!(
            "Abschluss-Vorschlag {} von {}: {}",
            message.id,
            message.from,
            kurz(&message.content)
        )),
        SwarmEvent::VoteSubmitted { message } => Some(format!(
            "{} stimmt über {} ab: {}",
            message.from,
            message.correlation_id.as_deref().unwrap_or("?"),
            kurz(&message.content)
        )),
        SwarmEvent::ActorFailed { agent, error } => {
            Some(format!("Agent '{agent}' abgestürzt: {error}"))
        }
        SwarmEvent::SwarmCompleted { reason } => {
            Some(format!("Schwarm beendet: {}", reason_label(reason)))
        }
        // Lifecycle-Rauschen; die Turns der Mitglieder sieht der Nutzer ohnehin
        // über deren eigene AgentEvents.
        SwarmEvent::ActorStarted { .. }
        | SwarmEvent::ActorStopped { .. }
        | SwarmEvent::MessageDequeued { .. }
        | SwarmEvent::TurnCompleted { .. } => None,
    }
}

/// Der Agent (falls einer beteiligt ist), zu dem ein Schwarm-Ereignis gehört —
/// das `source`-Tag des gespiegelten Agent-Events, für die Textzeile wie für
/// den strukturierten Datensatz.
fn event_agent(event: &SwarmEvent) -> String {
    // Die Initialaufgabe kommt von der LAUFZEIT, nicht von einem Agenten
    // (`RUNTIME_SENDER`). Sie als `source` durchzureichen ließ in einem
    // Betrachter einen Agenten namens „runtime" erscheinen, den es nicht gibt;
    // im Sequenzdiagramm bleibt die Spalte, denn die kommt aus der Nachricht.
    let von = |m: &crate::SwarmMessage| {
        if m.from == crate::RUNTIME_SENDER {
            String::new()
        } else {
            m.from.clone()
        }
    };
    match event {
        SwarmEvent::ActorStarted { agent }
        | SwarmEvent::ActorStopped { agent }
        | SwarmEvent::MessageDequeued { agent, .. }
        | SwarmEvent::TurnStarted { agent, .. }
        | SwarmEvent::TurnCompleted { agent, .. }
        | SwarmEvent::ActorFailed { agent, .. } => agent.clone(),
        SwarmEvent::MessageQueued { message }
        | SwarmEvent::MessageRejected { message, .. }
        | SwarmEvent::ProposalCreated { message }
        | SwarmEvent::VoteSubmitted { message } => von(message),
        SwarmEvent::SwarmCompleted { .. } => String::new(),
    }
}

/// Spiegelt Schwarm-Events auf den Agent-Bus, bis `done` gesetzt ist und die
/// Queue leer läuft. `recv_timeout`-Takt wie überall im Crate: der Abschluss
/// darf nicht davon abhängen, dass der letzte `SwarmEventBus`-Klon fällt.
///
/// Legt JEDES Ereignis zweimal auf den Bus:
/// 1. als [`EventData::Structured`] mit `kind = `[`SWARM_EVENT_KIND`] —
///    verlustfrei, für den Trace und den Betrachter (wer schickte wem was,
///    welche `MessageKind`, welche Message-ID);
/// 2. zusätzlich als Textzeile im Tool-Ergebnis, wo [`swarm_event_line`] eine
///    liefert — die ist für den Menschen im laufenden Terminal.
///
/// Öffentlich, weil `agentkit_app::work_swarm` denselben Spiegel für einen
/// Work-Item-Schwarm braucht: ohne ihn wäre ein Schwarm-Work-Item im Betrachter
/// blind.
pub fn forward_swarm_events(
    rx: std::sync::mpsc::Receiver<SwarmEvent>,
    bus: EventBus,
    task_id: i64,
    done: Arc<AtomicBool>,
) {
    let publish = |event: &SwarmEvent| {
        let source = event_agent(event);
        match serde_json::to_value(event) {
            Ok(payload) => bus.publish(AgentEvent::structured(
                SWARM_EVENT_KIND,
                payload,
                task_id,
                &source,
            )),
            Err(e) => eprintln!("[WARN] Schwarm-Ereignis nicht serialisierbar: {e}"),
        }
        if let Some(text) = swarm_event_line(event) {
            bus.publish(AgentEvent::with_meta(
                TOOL_RESULT,
                EventData::ToolResult {
                    name: "schwarm".to_string(),
                    result: text,
                },
                task_id,
                source,
            ));
        }
    };
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => publish(&event),
            Err(_) if done.load(Ordering::SeqCst) => break,
            Err(_) => continue,
        }
    }
    // Nachzügler zwischen letztem Empfang und Abschluss noch mitnehmen.
    while let Ok(event) = rx.try_recv() {
        publish(&event);
    }
}

// ---------------------------------------------------------------- Ergebnis

fn reason_label(reason: &CompletionReason) -> &'static str {
    match reason {
        CompletionReason::Consensus { .. } => "konsens",
        CompletionReason::MessageLimitReached => "nachrichtenlimit",
        CompletionReason::MaxRuntimeReached => "laufzeitlimit",
        CompletionReason::TokenLimitReached { .. } => "token_limit",
        CompletionReason::ModelCallLimitReached { .. } => "model_call_limit",
        CompletionReason::Idle => "leerlauf",
        CompletionReason::ActorFailure { .. } => "actor_fehler",
        CompletionReason::Stopped => "abgebrochen",
    }
}

/// Das Tool-Ergebnis für den Orchestrator: deutsches JSON, weiche Fehler als
/// Werte. Bewusst NICHT dasselbe wie `serde_json::to_value(&result)` (das gibt
/// es seit dem Trace ebenfalls, siehe [`forward_swarm_events`]): hier stehen
/// deutsche Schlüssel und erklärende Hinweise FÜRS MODELL, dort die
/// vollständige Struktur für einen Betrachter.
fn render_result(result: &SwarmResult) -> String {
    // Die Abstimmung gehört ins Ergebnis, nicht nur der Text des Gewinners: in
    // einem echten Lauf reichten ZWEI Mitglieder konkurrierende Vorschläge ein
    // und ein drittes — das fleißigste — stimmte nie ab. Aus dem Ergebnis war
    // davon nichts zu sehen, und aus dem Trace ebenso wenig.
    let vorschlaege: Vec<Value> = result
        .proposals
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "von": p.from,
                "zustimmungen": p.approvals,
                "angenommen": p.accepted,
            })
        })
        .collect();
    let mut out = json!({
        "status": reason_label(&result.reason),
        "nachrichten": result.messages_sent,
        "unzustellbar": result.dead_letters.len(),
        "turns": result.turns.iter().map(|(k, v)| (k.clone(), json!(v))).collect::<serde_json::Map<_, _>>(),
        "abstimmung": {
            "erforderlich": result.required_approvals,
            "vorschlaege": vorschlaege,
        },
    });
    match &result.reason {
        CompletionReason::Consensus {
            proposal,
            approvals,
        } => {
            out["ergebnis"] = json!(proposal.content);
            out["zustimmungen"] = json!(approvals);
        }
        CompletionReason::MessageLimitReached => {
            out["hinweis"] = json!(
                "Das Nachrichtenlimit war erschöpft und die bereits zugestellte Arbeit ist \
                 abgearbeitet, ohne dass ein Vorschlag angenommen wurde. Fasse zusammen, was \
                 du hast, oder starte einen kleineren Schwarm bzw. einen mit mehr \
                 'max_nachrichten'."
            );
        }
        CompletionReason::MaxRuntimeReached if result.proposals.iter().any(|p| p.accepted) => {
            out["hinweis"] = json!("The runtime limit ended the grace period after consensus.");
        }
        CompletionReason::MaxRuntimeReached => {
            out["hinweis"] = json!(
                "Die Laufzeitgrenze wurde erreicht, ohne dass ein Vorschlag angenommen wurde. \
                 Enger fassen oder weniger Mitglieder."
            );
        }
        CompletionReason::TokenLimitReached { used, limit } => {
            out["hinweis"] = json!(usage_limit_hint(result, "token", *used, *limit));
        }
        CompletionReason::ModelCallLimitReached { used, limit } => {
            out["hinweis"] = json!(usage_limit_hint(result, "model-call", *used, *limit));
        }
        CompletionReason::Idle => {
            out["hinweis"] = json!(
                "Der Schwarm hat eine Weile nichts mehr getan, ohne dass ein Vorschlag                  angenommen wurde — die Mitglieder haben aufgehört zu arbeiten, statt                  mit swarm_propose abzuschließen. Fasse zusammen, was du hast, oder                  formuliere den Auftrag so, dass klar ist, woran der Schwarm sein Ende                  erkennt."
            );
        }
        CompletionReason::ActorFailure { agent, error } => {
            out["hinweis"] = json!(format!(
                "Der Agent '{agent}' ist abgestürzt ({error}); der Schwarm wurde beendet."
            ));
        }
        CompletionReason::Stopped => {
            out["hinweis"] = json!("Der Lauf wurde abgebrochen (Stop-Knopf des Nutzers).");
        }
    }
    out.to_string()
}

/// The hint for a swarm a token or model-call limit ended. A consensus that
/// came first keeps its reason (the limit only cuts its grace period short),
/// so an accepted proposal here was accepted while the limit ended the swarm.
fn usage_limit_hint(result: &SwarmResult, kind: &str, used: u64, limit: u64) -> String {
    if result.proposals.iter().any(|p| p.accepted) {
        return format!(
            "The {kind} limit of the swarm ({limit}, used {used}) was reached while a \
             proposal was being accepted; its text is not part of this result. Summarize \
             what you have; the limit is set by the user, not by this tool."
        );
    }
    format!(
        "The {kind} limit of the swarm ({limit}, used {used}) was reached before a proposal \
         was accepted; running turns were cancelled. Summarize what you have; the limit is \
         set by the user, not by this tool."
    )
}

// ------------------------------------------------------------------ Das Tool

/// Registriert das `swarm`-Tool in `registry`.
///
/// Jeder Aufruf baut aus der Spezifikation des Modells einen FRISCHEN Schwarm,
/// startet ihn, spiegelt seinen Verkehr in den Event-Strom des Orchestrators und
/// blockiert bis zum Abschluss (Konsens, Limit, Absturz oder Abbruch). Danach
/// existiert der Schwarm nicht mehr — es gibt keinen Zustand über Aufrufe hinweg.
///
/// Muss VOR `AgentBuilder::build()` registriert werden und derselbe
/// [`RunHandle`] muss an den Builder gehen; sonst sieht das Tool zur Laufzeit
/// weder Bus noch Stop-Knopf (siehe agentkits `RunHandle`-Vertrag).
pub fn add_swarm_tool(registry: &mut ToolRegistry, cfg: SwarmToolConfig) {
    let cfg = Arc::new(cfg);
    // Fortlaufende Nummer je Aufruf: eindeutiger Schwarm-Name und `task_id`,
    // damit Consumer parallele Schwärme auseinanderhalten können.
    let seq = Arc::new(AtomicI64::new(1));

    registry.add(
        "swarm",
        "Erzeugt zur Laufzeit einen Agenten-Schwarm: du legst Mitglieder, System-Prompts, \
         Tool-Zugriff und Topologie fest. Die Mitglieder reden peer-to-peer miteinander und \
         schließen per Abstimmung ab. Der Aufruf blockiert bis zum Ergebnis. Für eine \
         abgegrenzte Teilaufgabe an EINEN Spezialisten nimm stattdessen 'task'.",
        schema(),
        move |args: Value| run_swarm(&cfg, &seq, args),
    );
}

/// Baut den Schwarm aus der geprüften Spezifikation und startet ihn.
fn starte(
    spec: &SwarmSpec,
    geprueft: &Geprueft,
    cfg: &SwarmToolConfig,
    name: &str,
    agent_bus: EventBus,
) -> Result<crate::SwarmHandle, String> {
    let mut builder = SwarmBuilder::new(name)
        .completion(CompletionPolicy::Consensus {
            required_approvals: geprueft.quorum,
        })
        .mailbox_capacity(cfg.limits.mailbox_capacity)
        .max_messages(geprueft.max_messages)
        .max_hops(DEFAULT_MAX_HOPS)
        .max_idle(Duration::from_secs(cfg.limits.max_idle_s))
        .vote_window(Duration::from_secs(cfg.limits.vote_window_s))
        .agent_bus(agent_bus);

    if let Some(sekunden) = geprueft.max_runtime_s {
        builder = builder.max_runtime(Duration::from_secs(sekunden));
    }
    if let Some(limit) = cfg.limits.max_tokens {
        builder = builder.max_tokens(limit);
    }
    if let Some(limit) = cfg.limits.max_model_calls {
        builder = builder.max_model_calls(limit);
    }

    for (spec_agent, id) in spec.agenten.iter().zip(&geprueft.ids) {
        let peers = peers_of(&geprueft.edges, id);
        builder = builder.agent(
            id,
            build_member(spec_agent, id, &peers, cfg, spec.ergebnis_schema.as_ref()),
        );
    }
    for (a, b) in &geprueft.edges {
        builder = builder.connect_bidirectional(a, b);
    }

    builder
        .build()
        .map_err(|e| format!("Schwarm-Aufbau fehlgeschlagen: {e}"))?
        .start()
        .map_err(|e| format!("Schwarm-Start fehlgeschlagen: {e}"))
}

/// Der Tool-Rumpf: prüfen, starten, Verkehr spiegeln, auf das Ende warten, berichten.
fn run_swarm(cfg: &SwarmToolConfig, seq: &AtomicI64, args: Value) -> Result<String, String> {
    let spec: SwarmSpec = match serde_json::from_value(args) {
        Ok(spec) => spec,
        Err(e) => return soft(format!("Spezifikation nicht lesbar: {e}")),
    };
    let geprueft = match pruefe(&spec, &cfg.limits) {
        Ok(geprueft) => geprueft,
        Err(e) => return soft(e),
    };

    let nummer = seq.fetch_add(1, Ordering::SeqCst);
    let done = Arc::new(AtomicBool::new(false));
    let (agent_bus, relay) = member_bus(cfg, nummer, &done);
    let handle = match starte(&spec, &geprueft, cfg, &format!("swarm-{nummer}"), agent_bus) {
        Ok(handle) => handle,
        Err(e) => {
            finish_relay(&done, relay);
            return soft(e);
        }
    };

    // Vor `send_initial` abonnieren — frühere Events sieht ein neuer Subscriber nicht.
    let forwarder = cfg.run.bus().map(|bus| {
        let rx = handle.events();
        let done = done.clone();
        std::thread::Builder::new()
            .name(format!("swarm-{nummer}-events"))
            .spawn(move || forward_swarm_events(rx, bus, nummer, done))
    });

    if let Err(e) = handle.send_initial(&geprueft.start_agent, &geprueft.auftrag) {
        let _ = handle.stop();
        finish_relay(&done, relay);
        return soft(format!("Initialaufgabe nicht zustellbar: {e}"));
    }

    let result = match cfg.run.cancel() {
        Some(cancel) => handle.join_with_cancel(&cancel),
        None => handle.join(),
    };
    finish_relay(&done, relay);
    if let Some(Ok(forwarder)) = forwarder {
        let _ = forwarder.join();
    }
    // Das vollständige Ergebnis NACH dem Forwarder auf den Bus: es ist der
    // Abschluss dieses Schwarms im Ereignisstrom, und der Forwarder darf ihm
    // keine Nachzügler mehr hinterherschieben.
    if let Some(bus) = cfg.run.bus() {
        match serde_json::to_value(&result) {
            Ok(payload) => bus.publish(AgentEvent::structured(
                SWARM_RESULT_KIND,
                payload,
                nummer,
                "",
            )),
            Err(e) => eprintln!("[WARN] Schwarm-Ergebnis nicht serialisierbar: {e}"),
        }
    }
    Ok(render_result(&result))
}

/// The bus the members publish their agent events on, and the thread that
/// relays them to the run's bus.
///
/// Without a usage limit the members publish on the run's bus directly
/// (without one, e.g. under `Agent::run`, on a fresh bus nobody reads). With
/// a limit each swarm gets a bus of its own: the limit counts every call on
/// its bus, and on the run's bus that would include the orchestrator's other
/// calls and those of a second swarm started in parallel. The private bus
/// also takes the limit's subscription with it when the swarm ends, instead
/// of leaving it on the run's bus.
fn member_bus(
    cfg: &SwarmToolConfig,
    nummer: i64,
    done: &Arc<AtomicBool>,
) -> (EventBus, Option<std::thread::JoinHandle<()>>) {
    let limited = cfg.limits.max_tokens.is_some() || cfg.limits.max_model_calls.is_some();
    if !limited {
        return (cfg.run.bus().unwrap_or_default(), None);
    }
    let own = EventBus::new();
    let relay = cfg.run.bus().and_then(|run_bus| {
        // Subscribed before any member starts, so no event is lost.
        let rx = own.subscribe();
        let done = done.clone();
        std::thread::Builder::new()
            .name(format!("swarm-{nummer}-agent-events"))
            .spawn(move || relay_agent_events(rx, run_bus, done))
            .ok()
    });
    (own, relay)
}

/// Republishes the members' agent events on the run's bus until `done`.
fn relay_agent_events(
    rx: std::sync::mpsc::Receiver<AgentEvent>,
    bus: EventBus,
    done: Arc<AtomicBool>,
) {
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(event) => bus.publish(event),
            Err(RecvTimeoutError::Timeout) if !done.load(Ordering::SeqCst) => continue,
            // Done, or every member has dropped the bus.
            Err(_) => break,
        }
    }
    // Late events between the last receive and the end of the swarm.
    for event in rx.try_iter() {
        bus.publish(event);
    }
}

/// Sets `done` and waits for the relay; the swarm's members have ended by
/// then, so the relay publishes everything before the swarm's result.
fn finish_relay(done: &AtomicBool, relay: Option<std::thread::JoinHandle<()>>) {
    done.store(true, Ordering::SeqCst);
    if let Some(relay) = relay {
        let _ = relay.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::MESSAGES_PER_AGENT;

    #[test]
    fn runtime_limit_after_consensus_reports_the_accepted_proposal() {
        let result = SwarmResult {
            reason: CompletionReason::MaxRuntimeReached,
            messages_sent: 1,
            dead_letters: vec![],
            turns: Default::default(),
            proposals: vec![crate::ProposalOutcome {
                id: "p".into(),
                from: "worker".into(),
                approvals: vec![],
                accepted: true,
            }],
            required_approvals: 0,
        };
        let report: Value = serde_json::from_str(&render_result(&result)).unwrap();
        assert_eq!(report["status"], "laufzeitlimit");
        assert_eq!(report["abstimmung"]["vorschlaege"][0]["angenommen"], true);
        let hint = report["hinweis"].as_str().unwrap();
        assert!(hint.contains("after consensus"));
    }

    fn mesh(n: usize) -> SwarmSpec {
        let agenten: Vec<Value> = (0..n).map(|i| json!({"id": format!("a{i}")})).collect();
        serde_json::from_value(json!({"auftrag": "x", "agenten": agenten})).unwrap()
    }

    /// Ein Broadcast kostet eine Zustellung PRO Nachbar — ein fester Default
    /// hätte im Mesh mit jedem zusätzlichen Mitglied weniger Turns je Mitglied
    /// erlaubt (siehe [`MESSAGES_PER_AGENT`]).
    #[test]
    fn default_budget_skaliert_mit_der_mitgliederzahl() {
        let limits = SwarmLimits::default();
        for n in [2usize, 4, 6] {
            let geprueft = pruefe(&mesh(n), &limits).unwrap();
            assert_eq!(geprueft.max_messages, n * MESSAGES_PER_AGENT, "n={n}");
            assert!(geprueft.max_messages <= limits.max_messages, "n={n}");
        }
    }

    /// Explizites `max_nachrichten` gewinnt, bleibt aber unter der harten Grenze.
    #[test]
    fn explizites_budget_wird_auf_die_harte_grenze_gedeckelt() {
        let limits = SwarmLimits::default();
        let mut spec = mesh(2);
        spec.max_nachrichten = Some(99_999);
        assert_eq!(
            pruefe(&spec, &limits).unwrap().max_messages,
            limits.max_messages
        );
    }

    /// Im Mesh ist der Knotengrad `n-1`; das Default-Quorum war damit
    /// Einstimmigkeit und ein einziges enthaltenes Mitglied verhinderte jeden
    /// Konsens. Default ist jetzt die Mehrheit der Stimmberechtigten.
    #[test]
    fn default_quorum_im_mesh_ist_die_mehrheit() {
        let limits = SwarmLimits::default();
        assert_eq!(pruefe(&mesh(4), &limits).unwrap().quorum, 2);
        assert_eq!(pruefe(&mesh(3), &limits).unwrap().quorum, 1);
        // Solo-Schwarm: niemand kann abstimmen, der Vorschlag schließt sofort ab.
        assert_eq!(pruefe(&mesh(1), &limits).unwrap().quorum, 0);
    }

    /// Einstimmigkeit bleibt anforderbar — gedeckelt auf die möglichen Stimmen.
    #[test]
    fn explizites_quorum_schlaegt_den_default() {
        let limits = SwarmLimits::default();
        let mut spec = mesh(4);
        spec.erforderliche_zustimmungen = Some(3);
        assert_eq!(pruefe(&spec, &limits).unwrap().quorum, 3);
        spec.erforderliche_zustimmungen = Some(99);
        assert_eq!(pruefe(&spec, &limits).unwrap().quorum, 3);
    }
}
