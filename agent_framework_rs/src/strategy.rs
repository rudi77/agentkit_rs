//! Ausführungs-Strategien — Treiber UM die Loop-Primitive, keine neuen Loops.
//!
//! [`crate::Agent::drive`] bleibt der einzige Agent-Loop. Eine Strategie ist ein
//! Treiber, der diese Primitive mehrfach aufruft und die Phasen orchestriert —
//! dasselbe Muster wie in pytaskforce, wo vier Strategien eine gemeinsame
//! `_react_loop`-Primitive komponieren. `plan_execute` entspricht dort
//! `plan_and_react`: erst planen, dann je Schritt ein voller ReAct-Durchlauf.
//!
//! **Bewusste Abweichung vom Python-Original** (dort ist Strategie nur ein
//! System-Prompt-Preamble, siehe [`crate::Strategy`]): echte Phasen heben die
//! Qualität bei mehrstufigen Aufträgen, und der Preamble-Weg bleibt als
//! [`RunStrategy::Direct`] unverändert der Default. Eingetragen in der README
//! unter „Bewusste Unterschiede zu Python".
//!
//! **Event-Vertrag.** Die Frontends beenden ihre Anzeige beim ersten DONE mit
//! LEERER `source` (`run_task` im Binary, die TUI-Schleife). Deshalb laufen
//! alle Phasen-Runs mit nicht-leerer `source` („plan", „schritt 1/3", …) — sie
//! erscheinen wie Sub-Agenten-Streams — und der Treiber publiziert am Ende
//! selbst genau EIN `final` + `done` mit leerer `source`. Die
//! Failure-Sentinels `"(abgebrochen)"` / `"(keine Antwort)"` /
//! `"(max_steps erreicht)"` werden verbatim durchgereicht — agentkit-swarm und
//! agentkit-work klassifizieren daran.

use crate::agent::{
    stopped, Agent, BusRun, Cancel, Strategy, ABGEBROCHEN, KEINE_ANTWORT, MAX_STEPS_ERREICHT,
};
use crate::cli::extract_json;
use crate::events::{AgentEvent, EventBus, EventData, CANCELLED, PLAN, PLANNING};
use crate::planning::{PlanningOutput, Step};

const PLAN_PREFIX: &str = "Auftrag: ";

/// Parameter der `plan_execute`-Strategie. Alle Werte haben Defaults, ein
/// Profil überschreibt nur, was es nennt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanExecuteParams {
    /// Mehr Schritte liefert der Planner nicht — Überschuss wird abgeschnitten.
    pub max_plan_steps: usize,
    /// Loop-Budget der Plan-Phase (das Modell darf zum Planen kurz explorieren).
    pub plan_max_steps: usize,
    /// Loop-Budget je Plan-Schritt.
    pub step_max_steps: usize,
    /// Nach jedem Schritt kurz prüfen, ob er wirklich erledigt ist.
    pub reflect: bool,
    /// Wie oft ein als unfertig erkannter Schritt nachgearbeitet wird —
    /// begrenzt, damit Reflexion die Kosten nicht unbeschränkt vervielfacht.
    pub max_rework_per_step: usize,
    /// Wie oft der Treiber die VERBLEIBENDEN Schritte ersetzen darf, wenn sich
    /// der Plan als nicht zielführend erweist (Reflexions-Urteil „NEUER PLAN"
    /// oder Umplanungs-Prüfung nach einem gescheiterten Schritt) — begrenzt,
    /// damit ein Lauf nicht endlos umplant statt zu arbeiten. 0 schaltet die
    /// Umplanung ab.
    pub max_replans: usize,
}

impl Default for PlanExecuteParams {
    fn default() -> Self {
        PlanExecuteParams {
            max_plan_steps: 12,
            plan_max_steps: 4,
            // 8 war zu knapp für einen Umsetzungsschritt (ändern, rot/grün
            // nachweisen, prüfen). Gemessen 2026-11-21 mit dem Wert 8: 96 von
            // 358 Plan-Schritten (Polyglot) und 69 von 186 (SWE-bench Lite)
            // endeten am Budget und galten als gescheitert — in 62 von 64 bzw.
            // 25 von 25 Läufen, mit 78 bzw. 31 Umplanungs-Abfragen als Folge.
            // Die Verteilung war zweigipflig: fertig nach höchstens 4 Schritten
            // oder bei 8 abgeschnitten.
            step_max_steps: 20,
            reflect: true,
            max_rework_per_step: 1,
            max_replans: 2,
        }
    }
}

/// Budget des nicht-ausführenden Planning Mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanningParams {
    pub max_plan_steps: usize,
    /// Loop-Budget der Planung. Größer als in `plan_execute`: hier IST das
    /// Erkunden die Arbeit — ein Plan ohne Blick in den Code ist geraten.
    pub plan_max_steps: usize,
}

impl Default for PlanningParams {
    fn default() -> Self {
        Self {
            max_plan_steps: 12,
            plan_max_steps: 12,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RunStrategy {
    /// Ein einzelner Loop-Durchlauf; [`Strategy`] wählt nur das Preamble.
    Direct(Strategy),
    /// Plan-Phase, dann je Schritt ein ReAct-Durchlauf, optional mit Reflexion.
    PlanExecute(PlanExecuteParams),
    /// Erzeugt ausschließlich einen minimalen Plan samt Dependency-DAG.
    Planning(PlanningParams),
}

impl Default for RunStrategy {
    fn default() -> Self {
        RunStrategy::Direct(Strategy::React)
    }
}

impl RunStrategy {
    /// Frontends accept corrections before the worker starts. The first
    /// phase may override the agent's step budget.
    pub(crate) fn prepare_input(&self, agent: &Agent, cancel: &Cancel) -> crate::RunHandle {
        let steps = match self {
            Self::Direct(_) => agent.max_steps,
            Self::PlanExecute(params) => params.plan_max_steps,
            Self::Planning(params) => params.plan_max_steps,
        };
        let run = agent.run_handle();
        run.prepare_input(Some(cancel), steps);
        run
    }
}

/// Konfigurationswert → Strategie. Kennt die drei bisherigen Werte
/// (`react`/`plan`/`plain` → Direct) und `plan_execute`; Unbekanntes fällt wie
/// [`crate::roles::strategy_from_str`] auf ReAct zurück, damit ein Tippfehler
/// im Profil den Lauf nicht abbricht.
pub fn run_strategy_from_str(s: &str) -> RunStrategy {
    match s {
        "plan_execute" => RunStrategy::PlanExecute(PlanExecuteParams::default()),
        "planning" => RunStrategy::Planning(PlanningParams::default()),
        "plan" => RunStrategy::Direct(Strategy::Plan),
        "plain" => RunStrategy::Direct(Strategy::Plain),
        _ => RunStrategy::Direct(Strategy::React),
    }
}

/// Loop-Budget der Reflexions- und Nacharbeits-Prüfläufe — klein und fest: die
/// Prüffrage soll ein kurzer Blick sein, kein zweiter Arbeitsschritt.
const REFLECT_MAX_STEPS: usize = 3;

/// Strategy phases keep the frontend's task ID (0 in the TUI, -1 in ACP).
/// Swarm turns have positive IDs even if a member is named "plan", and
/// delegated tasks always carry a role and prompt separated by a colon.
pub(crate) fn is_main_agent(source: &str, task_id: i64) -> bool {
    if source.is_empty() {
        return true;
    }
    if task_id > 0 || source.contains(':') {
        return false;
    }
    matches!(source, "planung" | "plan" | "abschluss")
        || matches!(
            source.split_once(' '),
            Some(("schritt" | "reflexion" | "nacharbeit" | "umplanung", _))
        )
}

/// Check the user's prompt before adding turn context or running a strategy.
/// Rejection emits CANCELLED with the reason and a root DONE, then returns
/// `"(abgebrochen)"` without writing the prompt to conversation history.
/// Only a completed answer triggers `stop`, after the root DONE.
pub fn run_with_strategy(
    agent: &mut Agent,
    task: &str,
    bus: &EventBus,
    task_id: i64,
    cancel: Option<&Cancel>,
    strategy: &RunStrategy,
) -> String {
    run_user_turn(
        agent,
        task,
        bus,
        task_id,
        cancel,
        TurnSource::Model(*strategy),
    )
    .unwrap_or_else(|_| ABGEBROCHEN.to_string())
}

/// A cached answer still belongs to a user turn and must pass the current policy.
pub enum TurnSource {
    Model(RunStrategy),
    Cached(String),
}

/// Like [`run_with_strategy`], but returns the prompt hook's reason separately
/// so frontends can report it and omit rejected input from persistent history.
/// Model failures retain their usual sentinel values.
pub fn run_user_turn(
    agent: &mut Agent,
    task: &str,
    bus: &EventBus,
    task_id: i64,
    cancel: Option<&Cancel>,
    source: TurnSource,
) -> Result<String, String> {
    run_user_turn_with(agent, task, bus, task_id, cancel, source, || {})
}

/// Like [`run_user_turn`], and `on_accepted` runs once, after the hooks let the
/// prompt through and before the turn starts. A frontend stores the prompt
/// there, so an interrupted process cannot lose it.
pub fn run_user_turn_with(
    agent: &mut Agent,
    task: &str,
    bus: &EventBus,
    task_id: i64,
    cancel: Option<&Cancel>,
    source: TurnSource,
    on_accepted: impl FnOnce(),
) -> Result<String, String> {
    let hooks = agent.hooks.clone();
    if let Some(Err(reason)) = hooks.as_ref().map(|h| h.user_prompt(task, cancel)) {
        // ACP and the TUI can queue input before the worker reaches this hook.
        // A rejected turn never enters the loop that normally closes the queue.
        agent.run_handle().release();
        let strategy = match source {
            TurnSource::Model(strategy) => strategy,
            TurnSource::Cached(_) => RunStrategy::Direct(agent.strategy),
        };
        let root = BusRun::start(agent, bus, task_id, "", strategy);
        root.bus().publish(AgentEvent::with_meta(
            CANCELLED,
            EventData::Cancelled {
                where_: reason.clone(),
            },
            task_id,
            String::new(),
        ));
        root.finish(Some(ABGEBROCHEN));
        return Err(reason);
    }
    on_accepted();
    let answer = match source {
        TurnSource::Model(strategy) => run_strategy(agent, task, bus, task_id, cancel, &strategy),
        TurnSource::Cached(answer) => {
            let root = BusRun::start(agent, bus, task_id, "", RunStrategy::Direct(agent.strategy));
            root.publish_final(&answer);
            root.finish(None);
            answer
        }
    };
    if let Some(hooks) = hooks.filter(|_| !is_sentinel(&answer) && answer != NO_PLAN) {
        hooks.stop(&answer);
    }
    Ok(answer)
}

fn run_strategy(
    agent: &mut Agent,
    task: &str,
    bus: &EventBus,
    task_id: i64,
    cancel: Option<&Cancel>,
    strategy: &RunStrategy,
) -> String {
    let composed = agent.with_turn_context(task);
    agent.prompt_images.prepend(composed.len() - task.len());
    let task = composed.as_ref();
    match strategy {
        RunStrategy::Direct(_) => agent.run_on_bus(task, bus, task_id, cancel, ""),
        RunStrategy::PlanExecute(params) => {
            // A rejected correction must stop later phases even without a caller's flag.
            let local_cancel = (cancel.is_none() && agent.hooks.is_some()).then(crate::new_cancel);
            let cancel = cancel.or(local_cancel.as_ref());
            run_plan_execute(agent, task, bus, task_id, cancel, *params)
        }
        RunStrategy::Planning(params) => run_planning(agent, task, bus, task_id, cancel, *params),
    }
}

/// Erzeugt ausschließlich einen Plan und schließt den Root-Lauf danach ab. Der
/// Plan-Prompt verbietet ausdrücklich eine Umsetzung; damit kann ein Frontend
/// den DAG später an einen parallelen Executor übergeben.
fn run_planning(
    agent: &mut Agent,
    task: &str,
    bus: &EventBus,
    task_id: i64,
    cancel: Option<&Cancel>,
    params: PlanningParams,
) -> String {
    let original_max_steps = agent.max_steps;
    agent.max_steps = params.plan_max_steps;
    agent.prompt_images.prepend(PLAN_PREFIX.len());
    let prompt = format!(
        "{PLAN_PREFIX}{task}\n\nErstelle NUR den minimalen Plan, der notwendig ist, \
         um diesen Auftrag erfolgreich zu erledigen. Erkunde dafür mit den \
         lesenden Werkzeugen, was du wissen musst; Änderungen sind in diesem \
         Modus nicht möglich. \
         Berücksichtige nur notwendige Schritte, Lösungsansatz und Constraints. \
         Antworte ausschließlich mit JSON dieses Formats: \
         {{\"approach\":\"...\",\"constraints\":[\"...\"],\"rules\":[\"...\"],\"steps\":[{{\"id\":\"a\",\"step\":\"...\",\"depends_on\":[]}}]}}. \
         Nutze höchstens {max} Schritte. `depends_on` enthält nur IDs direkter \
         Vorgänger; unabhängige Schritte müssen keine künstliche Abhängigkeit haben.",
        max = params.max_plan_steps,
    );
    // Der Planning Mode ist eine harte Sicherheitsgrenze, nicht nur eine
    // Prompt-Konvention: Das Modell sieht nur Tools, die sich ausdrücklich als
    // lesend deklarieren (`ToolEffect::ReadOnly`). Undeklarierte fallen weg —
    // die Namens-Heuristik von `--dry-run` ist für eine Grenze zu weich, und
    // `task` startete Sub-Agenten mit eigenen Schreibwerkzeugen. `update_plan`
    // fehlt, weil das Ergebnis hier der JSON-Plan ist, keine Todo-Liste.
    let saved_tools = agent.tools.clone();
    agent.tools.retain(|name| {
        name != "update_plan"
            && saved_tools.effect(name) == Some(crate::tools::ToolEffect::ReadOnly)
    });
    let root = BusRun::start(agent, bus, task_id, "", RunStrategy::Planning(params));
    let bus = root.bus();
    let answer = agent.run_on_bus(&prompt, bus, task_id, cancel, "planung");
    agent.tools = saved_tools;
    agent.max_steps = original_max_steps;
    if is_sentinel(&answer) {
        // Preserve the driver's return value. Quoted cancellation text is
        // unusable as a plan, but no stop was requested.
        let failure = if answer == ABGEBROCHEN && !stopped(cancel) {
            NO_PLAN
        } else {
            &answer
        };
        root.finish(Some(failure));
        return answer;
    }
    let result = extract_json(&answer)
        .and_then(|json| PlanningOutput::from_json(&json, params.max_plan_steps).ok());
    let final_text = match result {
        Some(plan) => {
            let rendered = plan.render();
            bus.publish(AgentEvent::with_meta(
                PLANNING,
                EventData::Planning(plan),
                task_id,
                String::new(),
            ));
            rendered
        }
        None => NO_PLAN.to_string(),
    };
    root.publish_final(&final_text);
    root.finish((final_text == NO_PLAN).then_some(NO_PLAN));
    final_text
}

/// Antwort von [`RunStrategy::Planning`], wenn das Modell keinen gültigen
/// Plan geliefert hat — Frontends bieten dann keine Freigabe an.
pub const NO_PLAN: &str = "(kein gültiger Plan erzeugt)";

/// Ist `text` ein freigabefähiger Plan (kein Sentinel, kein [`NO_PLAN`])?
pub fn is_plan(text: &str) -> bool {
    !is_sentinel(text) && text != NO_PLAN && !text.trim().is_empty()
}

/// Was eine Eingabe bedeutet, während ein Plan auf Freigabe wartet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanReply {
    /// Umsetzen; `auto` = Shell-Befehle danach ohne Rückfrage.
    Execute { auto: bool },
    /// Plan verwerfen, nichts ausführen.
    Discard,
    /// Anmerkung zum Plan: neu planen und erneut vorlegen.
    Revise(String),
}

/// Die Freigabe-Frage, die REPL und TUI nach einem Plan zeigen.
pub const PLAN_REPLY_HINT: &str = "Plan umsetzen? 1 = ja, Befehle automatisch · \
2 = ja, Befehle bestätigen · 3 = verwerfen · alles andere = Anmerkung, neu planen";

/// Ordnet eine Eingabe bei offenem Plan zu (siehe [`PLAN_REPLY_HINT`]).
pub fn plan_reply(input: &str) -> PlanReply {
    match input.trim().to_lowercase().as_str() {
        "1" => PlanReply::Execute { auto: true },
        "2" => PlanReply::Execute { auto: false },
        "3" | "verwerfen" | "nein" | "n" => PlanReply::Discard,
        _ => PlanReply::Revise(input.trim().to_string()),
    }
}

/// Auftrag für die Umsetzung eines freigegebenen Plans. Läuft als normaler
/// Auftrag mit der Sitzungs-Strategie — der Plan ist Vorgabe, kein Treiber.
pub fn planned_task(task: &str, plan: &str) -> String {
    format!(
        "Auftrag: {task}\n\nDer Nutzer hat diesen Plan freigegeben:\n{plan}\n\n\
         Setze ihn jetzt um. Halte dich an Ansatz, Constraints und Regeln; \
         weiche nur ab, wenn ein Schritt sich als unmöglich erweist, und sage \
         dann, warum. Führe den Fortschritt mit update_plan mit."
    )
}

/// Auftrag für die Überarbeitung eines Plans nach einer Anmerkung.
pub fn revise_plan_task(task: &str, plan: &str, feedback: &str) -> String {
    revision_prompt(task, plan, feedback).0
}

/// ACP places inline images relative to the feedback in a plan revision.
pub(crate) fn revision_prompt(task: &str, plan: &str, feedback: &str) -> (String, usize) {
    let mut prompt = format!("{task}\n\nBisheriger Plan:\n{plan}\n\nAnmerkung des Nutzers dazu: ");
    let start = prompt.len();
    prompt.push_str(feedback);
    prompt.push_str("\nÜberarbeite den Plan entsprechend.");
    (prompt, start)
}

/// Ist der Rückgabetext eines Laufs eine der Sentinel-Antworten des Loops?
fn is_sentinel(text: &str) -> bool {
    matches!(text, ABGEBROCHEN | KEINE_ANTWORT | MAX_STEPS_ERREICHT)
}

/// Publiziert den aktuellen Plan-Stand als PLAN-Event mit leerer `source` —
/// dieselbe Nutzlast, die auch das `update_plan`-Tool erzeugt, damit CLI und
/// TUI ihn mit dem vorhandenen Rendering anzeigen.
fn publish_plan(bus: &EventBus, task_id: i64, steps: &[Step]) {
    bus.publish(AgentEvent::with_meta(
        PLAN,
        EventData::Plan(steps.to_vec()),
        task_id,
        String::new(),
    ));
}

/// Plan-Antwort des Modells → Schrittliste. Akzeptiert ein JSON-Array aus
/// Strings oder aus Objekten mit `step`-Feld (beides kommt vor, je nachdem wie
/// wörtlich das Modell das Schema nimmt). `None` heißt: kein brauchbarer Plan.
fn parse_plan(text: &str, max_steps: usize) -> Option<Vec<Step>> {
    let json = extract_json(text)?;
    let value: serde_json::Value = serde_json::from_str(&json).ok()?;
    let items = value.as_array()?;
    let steps: Vec<Step> = items
        .iter()
        .filter_map(|item| {
            let beschreibung = item
                .as_str()
                .or_else(|| item.get("step").and_then(|s| s.as_str()))?
                .trim();
            if beschreibung.is_empty() {
                return None;
            }
            Some(Step {
                step: beschreibung.to_string(),
                status: "pending".to_string(),
            })
        })
        .take(max_steps)
        .collect();
    if steps.is_empty() {
        None
    } else {
        Some(steps)
    }
}

/// Ein Phasenlauf, in dem der Agent nur ANTWORTEN soll (Plan, Reflexion,
/// Umplanung, Abschluss) — ohne die Einwürfe von `--verify`.
///
/// Die Einwürfe zählen je Lauf: in einer Phase, die bestimmungsgemäß nichts
/// schreibt, käme jedes Mal „du hast keine Datei geändert". Das kostete einen
/// der wenigen Schritte der Phase, und die zweite Antwort begann nicht mehr mit
/// dem verlangten Urteil — ein „NACHARBEIT: …" zählte dann still als ERLEDIGT.
/// Die Schritt- und Nacharbeits-Läufe behalten die Prüfpflicht.
fn run_phase(
    agent: &mut Agent,
    prompt: &str,
    bus: &EventBus,
    task_id: i64,
    cancel: Option<&Cancel>,
    source: &str,
) -> String {
    let verify = std::mem::replace(&mut agent.verify_before_final, false);
    let answer = agent.run_on_bus(prompt, bus, task_id, cancel, source);
    agent.verify_before_final = verify;
    answer
}

/// Der `plan_execute`-Treiber. Ein Agent-Objekt über alle Phasen: der Verlauf
/// akkumuliert, spätere Schritte sehen Plan und Ergebnisse der früheren im
/// Kontext — und ein angehängter ManagedContext (Feature `ctxman`) verwaltet
/// genau diesen Verlauf, ohne dass der Treiber davon weiß.
fn run_plan_execute(
    agent: &mut Agent,
    task: &str,
    bus: &EventBus,
    task_id: i64,
    cancel: Option<&Cancel>,
    params: PlanExecuteParams,
) -> String {
    let root = BusRun::start(agent, bus, task_id, "", RunStrategy::PlanExecute(params));
    let bus = root.bus();
    let original_max_steps = agent.max_steps;

    // ---- Plan-Phase -------------------------------------------------------
    agent.max_steps = params.plan_max_steps;
    // „So wenige Schritte wie nötig": jeder Plan-Schritt ist ein eigener Lauf
    // mit vollem Verlauf plus Reflexion. Gemessen 2026-11-21 (64
    // Polyglot-Aufgaben, je eine Funktion oder Klasse): im Mittel 5,5
    // Plan-Schritte, davon 191 von 350 nach drei Modellaufrufen fertig
    // („ansehen", „prüfen", „Review" als eigene Schritte) — 528.000
    // Eingabe-Tokens je Aufgabe gegen 185.000 mit `-s plan`, bei gleicher
    // Lösungsquote.
    agent.prompt_images.prepend(PLAN_PREFIX.len());
    let plan_prompt = format!(
        "{PLAN_PREFIX}{task}\n\n\
         Erstelle zuerst NUR einen Plan für diesen Auftrag. Erkunde dafür, wenn \
         nötig, kurz die Umgebung. Antworte am Ende ausschließlich mit einem \
         JSON-Array von höchstens {max} Schritten, jeder Schritt ein kurzer \
         Satz. Beispiel: [\"Erster Schritt\", \"Zweiter Schritt\"]. \
         Nimm so wenige Schritte wie nötig: ein Schritt ist ein Stück Arbeit, \
         das für sich umgesetzt und geprüft werden kann. Ansehen, Testen und \
         Review sind keine eigenen Schritte, sie gehören zu dem Schritt, den \
         sie betreffen. Eine kleine Aufgabe ist EIN Schritt. \
         Führe den Auftrag selbst noch NICHT aus.",
        max = params.max_plan_steps
    );
    let plan_answer = run_phase(agent, &plan_prompt, bus, task_id, cancel, "plan");
    // A model can quote the cancellation sentinel in any phase. Only the
    // stop flag can turn that text into an actual interruption.
    let interrupted = |text: &str| text == ABGEBROCHEN && stopped(cancel);
    let failed = |s: &str| interrupted(s) || matches!(s, KEINE_ANTWORT | MAX_STEPS_ERREICHT);
    if interrupted(&plan_answer) {
        agent.max_steps = original_max_steps;
        root.finish(Some(&plan_answer));
        return plan_answer;
    }

    let Some(mut steps) = parse_plan(&plan_answer, params.max_plan_steps) else {
        // A direct fallback completes the same root run, including time
        // already spent trying to plan.
        agent.max_steps = original_max_steps;
        return root.drive(agent, task, cancel);
    };
    publish_plan(bus, task_id, &steps);

    // ---- Execute-Phase ----------------------------------------------------
    // `while` statt `for`: eine Umplanung darf die Schrittliste hinter dem
    // aktuellen Schritt ersetzen, ihre Länge steht also nicht fest.
    let mut outcome: Option<String> = None;
    let mut replans = 0;
    let mut i = 0;
    while i < steps.len() {
        if stopped(cancel) {
            outcome = Some(ABGEBROCHEN.to_string());
            break;
        }
        let total = steps.len();
        steps[i].status = "in_progress".to_string();
        publish_plan(bus, task_id, &steps);

        let source = format!("schritt {}/{}", i + 1, total);
        // Die Sätze nach „NUR diesen Schritt" grenzen ab, was der System-Prompt
        // des Coding-Agenten für einen GANZEN Auftrag vorschreibt (planen,
        // erkunden lassen, vor dem Abschluss immer ein Review). Ohne sie lief
        // jeder Schritt dieses Programm im Kleinen ab. Gemessen 2026-11-21 an
        // `polyglot_rust_xorcism`: eigener Dreipunkteplan in jedem Schritt,
        // zehn explorer-Läufe, sieben von neun Schritten am Budget
        // (`step_max_steps`) gescheitert, zwei Umplanungen — 2,07 Mio.
        // Eingabe-Tokens gegen 0,23 Mio. mit `-s plan`.
        let step_prompt = format!(
            "Führe jetzt Schritt {}/{} des Plans aus: {}\n\
             Der Gesamtauftrag und die bisherigen Ergebnisse stehen in deinem \
             Verlauf. Bearbeite NUR diesen Schritt. Der Plan steht bereits: lege \
             mit update_plan keinen neuen an und zerlege den Schritt nicht \
             weiter. Erkunde nicht erneut, was dein Verlauf schon zeigt. Ein \
             Review durch einen Sub-Agenten gehört in den letzten Schritt, nicht \
             in jeden. Antworte knapp mit dem Ergebnis dieses Schritts.",
            i + 1,
            total,
            steps[i].step
        );
        agent.max_steps = params.step_max_steps;
        let mut step_answer = agent.run_on_bus(&step_prompt, bus, task_id, cancel, &source);
        if interrupted(&step_answer) {
            outcome = Some(step_answer);
            break;
        }

        // ---- Reflexion (optional) ----------------------------------------
        // Darf neben ERLEDIGT/NACHARBEIT auch „NEUER PLAN" antworten: der
        // Schritt gilt dann als erledigt, aber die VERBLEIBENDEN Schritte
        // werden ersetzt — die billigste Stelle für eine Kurskorrektur, weil
        // hier ohnehin schon geprüft wird.
        let mut neuer_rest: Option<Vec<Step>> = None;
        if params.reflect && !failed(&step_answer) {
            let mut rework = 0;
            while rework < params.max_rework_per_step {
                agent.max_steps = REFLECT_MAX_STEPS;
                let reflect_prompt = format!(
                    "Prüfe kurz: Ist Schritt {}/{} („{}\") damit wirklich \
                     erledigt? Antworte NUR mit ERLEDIGT, mit \
                     NACHARBEIT: <was konkret fehlt> — oder, falls die \
                     verbleibenden Planschritte so nicht mehr zielführend \
                     sind, mit NEUER PLAN: <JSON-Array der neuen \
                     verbleibenden Schritte>.",
                    i + 1,
                    total,
                    steps[i].step
                );
                let verdict = run_phase(
                    agent,
                    &reflect_prompt,
                    bus,
                    task_id,
                    cancel,
                    &format!("reflexion {}/{}", i + 1, total),
                );
                if interrupted(&verdict) {
                    outcome = Some(verdict);
                    break;
                }
                if let Some(rest) = verdict.trim().strip_prefix("NEUER PLAN") {
                    // Nur im Rahmen des Budgets — sonst zählt das Urteil wie
                    // ERLEDIGT, damit ein umplanungsfreudiges Modell den Lauf
                    // nicht in einer Planungsschleife festhält.
                    if replans < params.max_replans {
                        neuer_rest = parse_plan(rest, params.max_plan_steps);
                    }
                    break;
                }
                let Some(mangel) = verdict.trim().strip_prefix("NACHARBEIT") else {
                    break; // ERLEDIGT (oder Unklares) — nicht nachverhandeln.
                };
                rework += 1;
                agent.max_steps = params.step_max_steps;
                let rework_prompt = format!(
                    "Arbeite Schritt {}/{} nach. Es fehlt:{}",
                    i + 1,
                    total,
                    mangel.trim_start_matches([':', ' ']).trim_end(),
                );
                step_answer = agent.run_on_bus(
                    &rework_prompt,
                    bus,
                    task_id,
                    cancel,
                    &format!("nacharbeit {}/{}", i + 1, total),
                );
                if interrupted(&step_answer) {
                    outcome = Some(step_answer.clone());
                    break;
                }
            }
            if outcome.is_some() {
                break;
            }
        }

        // Budget erschöpft oder keine Antwort: Schritt als gescheitert
        // markieren und weitermachen — spätere Schritte scheitern nicht
        // automatisch mit, und der Abschluss benennt den Rest ehrlich.
        steps[i].status = if failed(&step_answer) {
            "failed".to_string()
        } else {
            "done".to_string()
        };
        if let Some(rest) = neuer_rest {
            replans += 1;
            steps.truncate(i + 1);
            steps.extend(rest);
        }
        publish_plan(bus, task_id, &steps);

        // ---- Umplanung nach einem gescheiterten Schritt -------------------
        // Genau der Fall „der Plan ist nicht zielführend": stur den nächsten
        // Schritt eines gescheiterten Plans abzuarbeiten verbrennt Budget.
        // Einmal nachfragen — WEITER lässt den Plan stehen, ein JSON-Array
        // ersetzt die verbleibenden Schritte. Schließt sich mit der
        // Reflexions-Umplanung oben aus: die läuft nur für nicht-gescheiterte
        // Schritte.
        if steps[i].status == "failed" && replans < params.max_replans {
            agent.max_steps = params.plan_max_steps;
            let replan_prompt = format!(
                "Schritt {}/{} („{}\") ist gescheitert ({}). Prüfe, ob die \
                 verbleibenden Planschritte noch zielführend sind. Antworte \
                 NUR mit WEITER — oder mit einem JSON-Array der neuen \
                 verbleibenden Schritte, wenn der Plan angepasst werden muss.",
                i + 1,
                total,
                steps[i].step,
                step_answer
            );
            let verdict = run_phase(
                agent,
                &replan_prompt,
                bus,
                task_id,
                cancel,
                &format!("umplanung {}/{}", replans + 1, params.max_replans),
            );
            if interrupted(&verdict) {
                outcome = Some(verdict);
                break;
            }
            // WEITER, ein Sentinel oder Unparsebares: Plan bleibt stehen.
            if !failed(&verdict) {
                if let Some(rest) = parse_plan(&verdict, params.max_plan_steps) {
                    replans += 1;
                    steps.truncate(i + 1);
                    steps.extend(rest);
                    publish_plan(bus, task_id, &steps);
                }
            }
        }
        i += 1;
    }

    // ---- Abschluss --------------------------------------------------------
    let final_text = match outcome {
        Some(sentinel) => sentinel,
        None => {
            agent.max_steps = params.step_max_steps;
            run_phase(
                agent,
                "Alle Planschritte sind bearbeitet. Fasse das Gesamtergebnis \
                 des ursprünglichen Auftrags zusammen — inklusive dessen, was \
                 offen geblieben oder gescheitert ist.",
                bus,
                task_id,
                cancel,
                "abschluss",
            )
        }
    };
    agent.max_steps = original_max_steps;
    let failure = failed(&final_text).then_some(final_text.as_str());
    if failure.is_none() {
        root.publish_final(&final_text);
    }
    root.finish(failure);
    final_text
}
