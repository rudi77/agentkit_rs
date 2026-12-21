//! Der Scheduler: rein, deterministisch, keine I/O. Zeit und Zustand kommen
//! als Parameter (siehe `model.rs`-Moduldoku), damit `decide` ohne Sleep und
//! ohne echten Store testbar ist.
//!
//! `decide` trifft dabei NICHT „keine fachliche Entscheidung" — das war einmal
//! wörtlich richtig, ist es aber seit den `WorkItemKind`-Sonderfällen unten
//! nicht mehr, und ein falscher Kommentar ist schlimmer als keiner. Zwei
//! bewusste, kind-basierte Regeln über den ABSCHLUSS stecken in `decide`:
//!
//! 1. Ein Planungs- oder ein automatisch angelegtes Prüf-Item (`Planning`,
//!    bzw. jedes Item mit `verifies.is_some()`) zählt NICHT als echter
//!    Projektfortschritt (`has_real_progress`) — sonst würde ein Lauf, der
//!    nur seine Zerlegung oder nur eine Prüfung erfolgreich abgeschlossen
//!    hat, fälschlich als `AllItemsDone` durchgehen.
//! 2. Ein gescheitertes `Integration`-Item erzwingt `Decision::Blocked`,
//!    unabhängig davon, wie viele andere Items erfolgreich waren — ein
//!    Merge-Konflikt braucht eine manuelle Entscheidung (§28), kein
//!    automatischer zweiter Versuch.
//!
//! Dazu kommen zwei Regeln über GLEICHZEITIGKEIT (Schritte 3c und 4 in
//! [`decide`]): eine laufende Zerlegung läuft exklusiv, und ohne
//! Git-Isolation läuft höchstens ein schreibendes Item zur selben Zeit.
//!
//! Alle vier sind trotzdem KEINE agentische Problemlösung (§31: „Deterministische
//! Runtime, agentische Problemlösung"): es sind reine, statische Eigenschaften
//! des bereits gespeicherten Zustands (`WorkItemKind`, `WorkItemStatus`), ohne
//! I/O und ohne eigenes Ermessen — der Scheduler LIEST diese Eigenschaft nur,
//! er ENTSCHEIDET nichts Fachliches über den Inhalt eines Items. Sie stehen
//! bewusst HIER und nicht im Runner: „ist dieser Lauf fertig/blockiert" ist
//! eine Eigenschaft des Zustands, die an GENAU einer Stelle geprüft werden
//! soll (Guidelines §3) — der Runner reicht nur die Entscheidung durch.

use crate::model::{
    VerificationPolicy, WorkBudget, WorkItem, WorkItemId, WorkItemKind, WorkItemStatus,
};
use crate::state::WorkState;

/// Was der Scheduler gerade zu tun empfiehlt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Dieses Item als Nächstes bearbeiten.
    Run(WorkItemId),
    /// Jetzt kann nichts Weiteres starten: entweder läuft schon so viel wie
    /// erlaubt, oder jedes offene Item wartet auf eines, das gerade läuft
    /// (als Vorgänger, als exklusive Zerlegung, als einziger Schreiber).
    /// Der Runner wartet dann auf das Ende eines laufenden Versuchs und fragt
    /// erneut. Läuft in SEINEM Prozess nichts mehr, kann sich die Lage nicht
    /// von selbst auflösen — dann steht der Lauf.
    AtCapacity,
    /// Ein Budgetlimit ist erreicht.
    BudgetExhausted(String),
    /// Nichts ist ausführbar, aber der Lauf ist NICHT blockiert (Phase 5a):
    /// mindestens eines der offenen Items wartet in `AwaitingVerification` auf
    /// eine menschliche Freigabe, und alles andere hängt (mittelbar) daran.
    /// Anders als `Blocked` kommt dieser Lauf weiter, sobald `agentkit work
    /// approve`/`reject` entscheidet — er ist nicht endgültig gescheitert.
    AwaitingVerification(Vec<WorkItemId>),
    /// Es gibt offene Items, aber keins davon kann je laufen.
    Blocked(Vec<WorkItemId>),
    /// Alle Items des Laufs sind terminal — fertig.
    Done,
}

/// Trifft die nächste Scheduling-Entscheidung für `run_id`. Reihenfolge ist
/// Teil des Vertrags (siehe Plan): fertig, dann Budget, dann Kapazität, dann
/// Auswahl, dann Blockade — niemals umsortiert, weil jede Stufe eine
/// vorherige voraussetzt (z. B. darf ein überzogenes Budget keinen weiteren
/// Versuch mehr zulassen, selbst wenn etwas bereit wäre).
pub fn decide(
    state: &WorkState,
    run_id: &str,
    budget: &WorkBudget,
    started_at_ms: u64,
    now_ms: u64,
) -> Decision {
    // 1. Ein Lauf ohne offene Items gilt als trivial fertig (so dokumentiert
    // in `state::is_run_complete`) — die Planungsphase davor behandelt der
    // Runner, hier zählt nur der Zustand.
    //
    // Ausnahme: ein Lauf, in dem AUSSER dem Planungs-Item nie ein Item
    // existierte, ist zwar terminal, aber nicht "erledigt" — die Zerlegung
    // hat nichts erzeugt, das Vorhaben blieb unbearbeitet. Ohne diese Prüfung
    // würde ein Planungsversuch, der erfolgreich abschließt, aber kein
    // einziges Folge-Item anlegt, den Lauf mit `AllItemsDone` beenden (Exit 0
    // in der CLI) — eine falsche Erfolgsmeldung für ein Skript, das nur den
    // Exit-Code sieht. Absichtlich HIER statt im Runner: die Regel ist eine
    // reine Eigenschaft des Zustands ("gibt es ein abgeschlossenes
    // Nicht-Planungs-Item"), keine Aktion, und soll — wie der Rest von
    // `decide` — ohne I/O und an GENAU einer Stelle geprüft werden.
    if state.is_run_complete(run_id) {
        let items_of_run: Vec<&WorkItem> = state
            .items
            .values()
            .filter(|it| it.run_id == run_id)
            .collect();
        // Ein gescheitertes Integrations-Item (Phase 7, git_isolation, §19)
        // beendet den Lauf BLOCKIERT, nicht "erledigt" — ein Merge-Konflikt
        // braucht eine manuelle Entscheidung (§28 nennt automatische
        // Konfliktauflösung ausdrücklich nicht im Umfang), es gibt keinen
        // automatischen zweiten Versuch. Das gilt unabhängig davon, wie viele
        // andere Items erfolgreich waren — das gemergte Ergebnis fehlt.
        if let Some(integration) = items_of_run
            .iter()
            .find(|it| it.kind == WorkItemKind::Integration)
        {
            if integration.status == WorkItemStatus::Failed {
                return Decision::Blocked(vec![integration.id.clone()]);
            }
        }
        // `it.verifies.is_none()` schließt automatisch angelegte Prüf-Items
        // aus (Phase 5b, `VerificationPolicy::IndependentAgent`) — dieselbe
        // Begründung wie beim Ausschluss von `Planning`: ein Prüf-Item
        // bewertet die Arbeit EINES ANDEREN Items, es leistet selbst keinen
        // Projektfortschritt. Ohne diesen Ausschluss würde ein geprüftes Item,
        // dessen Versuche vollständig ausgeschöpft sind (`Failed`), den Lauf
        // trotzdem als `AllItemsDone` melden — nur weil sein eigenes,
        // automatisch erzeugtes Prüf-Item erfolgreich abgeschlossen hat.
        let has_real_progress = items_of_run.iter().any(|it| {
            it.kind != WorkItemKind::Planning
                && it.verifies.is_none()
                && it.status == WorkItemStatus::Completed
        });
        // A run whose items the operator deleted (`WorkItemDeleted`) did no
        // work either: all deleted is "nothing done", not success. Deleted
        // items are never `Completed` (`WorkState::check_deletable`).
        let had_deleted_items = state.deleted_items.values().any(|it| it.run_id == run_id);
        if (!items_of_run.is_empty() || had_deleted_items) && !has_real_progress {
            return Decision::Blocked(items_of_run.iter().map(|it| it.id.clone()).collect());
        }
        return Decision::Done;
    }

    // 2. Budget VOR der Item-Auswahl: ein überzogener Lauf darf keinen
    // weiteren Versuch mehr starten, auch wenn gerade ein Item bereit wäre.
    if let Some(max_secs) = budget.max_wall_time_secs {
        let elapsed_secs = now_ms.saturating_sub(started_at_ms) / 1000;
        if elapsed_secs >= max_secs {
            return Decision::BudgetExhausted(format!(
                "max_wall_time_secs ({max_secs}s) überschritten: Lauf läuft seit {elapsed_secs}s"
            ));
        }
    }
    if let Some(msg) = usage_limit_reached(state, budget) {
        return Decision::BudgetExhausted(msg);
    }
    // `max_work_items` is deliberately not checked here: it limits the
    // creation of items (`WorkState::item_limit_exceeded`), not their
    // execution. A run exactly at its limit must still execute its items.

    // 3. Laufende Items zählen: mehr als erlaubt darf nicht gleichzeitig
    // arbeiten.
    let running = state
        .items
        .values()
        .filter(|it| it.run_id == run_id && it.status == WorkItemStatus::Running)
        .count() as u32;
    if running >= budget.max_parallel_agents {
        return Decision::AtCapacity;
    }

    // 3b. Freigabe-Halt der Zerlegung (`work run --mode plan`): solange ein
    // Planungs-Item auf `approve` wartet, startet kein Folge-Item — die
    // angelegten Items SIND der Plan, den der Mensch gerade prüft. Ohne diesen
    // Halt liefen sie sofort los (sie hängen nicht vom Planungs-Item ab).
    let plan_gates: Vec<WorkItemId> = state
        .items
        .values()
        .filter(|it| {
            it.run_id == run_id
                && it.kind == WorkItemKind::Planning
                && it.status == WorkItemStatus::AwaitingVerification
        })
        .map(|it| it.id.clone())
        .collect();
    if !plan_gates.is_empty() {
        return Decision::AwaitingVerification(plan_gates);
    }
    // The same gate when the plan never reaches `approve`: in plan mode an
    // item created by an agent (`work_add_item`) runs only once the planning
    // item is `Completed`, i.e. approved. A planning attempt can create items
    // and then fail; without this, they would run on a plan nobody approved.
    // A plan that failed for good holds them for good (step 5); `work retry`
    // on the planning item lets it plan again.
    let unapproved_plan = state.items.values().find(|it| {
        it.run_id == run_id
            && it.kind == WorkItemKind::Planning
            && it.verification_policy == VerificationPolicy::HumanApproval
            && it.status != WorkItemStatus::Completed
    });
    let held_by_plan = |it: &WorkItem| unapproved_plan.is_some() && state.is_agent_added(&it.id);
    // Failed for good, as in `blocked_by`: no attempt left. A `Failed` item
    // with attempts left is released to `Pending` right after.
    let plan_failed = unapproved_plan.is_some_and(|p| {
        p.status == WorkItemStatus::Canceled
            || (p.status == WorkItemStatus::Failed && p.attempt_count >= p.max_attempts)
    });

    // 3c. Eine laufende Zerlegung läuft exklusiv. Die Items, die sie anlegt,
    // hängen nicht von ihr ab und wären sofort bereit — ein zweiter Worker
    // finge also an, einen halben Plan auszuführen, während der Planer noch
    // Items und Abhängigkeiten ergänzt. Scheitert der Planungsversuch danach,
    // liefe Arbeit an einem Plan, den es so nie gab.
    let planning_running = state.items.values().any(|it| {
        it.run_id == run_id
            && it.kind == WorkItemKind::Planning
            && it.status == WorkItemStatus::Running
    });
    if planning_running {
        return Decision::AtCapacity;
    }

    // 4. Nächstes bereites Item — `ready_items` sortiert schon nach Priorität
    // (absteigend) dann Erzeugungsreihenfolge (aufsteigend, fair bei
    // Gleichstand); das erste ERLAUBTE Element ist die Wahl des Schedulers.
    //
    // Nicht erlaubt ist ein zweiter Schreiber im selben Arbeitsbaum: ohne
    // Git-Isolation teilen sich alle Items den Workspace, zwei schreibende
    // Agenten überschrieben einander die Dateien. Lesende Items (Review,
    // Planung) dürfen daneben laufen. Unter Git-Isolation hat jedes
    // schreibende Item seinen eigenen Worktree, die Regel entfällt.
    let isolated = state.project.as_ref().is_some_and(|p| p.git_isolation);
    let writer_running = !isolated
        && state.items.values().any(|it| {
            it.run_id == run_id
                && it.status == WorkItemStatus::Running
                && it.kind.writes_workspace()
        });
    if let Some(item) = state
        .ready_items(run_id)
        .into_iter()
        .find(|it| !(writer_running && it.kind.writes_workspace()) && !held_by_plan(it))
    {
        return Decision::Run(item.id.clone());
    }

    // 5. Nichts darf starten, der Lauf ist aber laut Schritt 1 nicht fertig
    // und laut Schritt 3 nicht an der Kapazitätsgrenze (sonst wäre schon
    // `AtCapacity` zurückgekommen). Jedes offene Item wartet also entweder
    // auf einen endgültig blockierten Vorgänger — dann kommt der Lauf nie
    // mehr voran — oder auf ein Item, das gerade noch läuft und irgendwann
    // fertig wird (als Vorgänger oder als der eine Schreiber aus Schritt 4).
    let open: Vec<&WorkItem> = state
        .items
        .values()
        .filter(|it| {
            it.run_id == run_id
                && !matches!(
                    it.status,
                    WorkItemStatus::Completed | WorkItemStatus::Failed | WorkItemStatus::Canceled
                )
        })
        .collect();

    let all_permanently_blocked = open.iter().all(|it| {
        !state.blocked_by(&it.id).is_empty()
            || it.attempt_count >= it.max_attempts
            || (plan_failed && held_by_plan(it))
    });

    if all_permanently_blocked {
        Decision::Blocked(open.iter().map(|it| it.id.clone()).collect())
    } else {
        // Nicht alles ist endgültig blockiert — irgendetwas könnte noch
        // voran kommen. Wenn dabei mindestens ein Item WIRKLICH läuft, ist
        // die alte Antwort weiter richtig: warten, bis dieser Versuch endet.
        let something_running = open.iter().any(|it| it.status == WorkItemStatus::Running);
        let awaiting_verification: Vec<WorkItemId> = open
            .iter()
            .filter(|it| it.status == WorkItemStatus::AwaitingVerification)
            .map(|it| it.id.clone())
            .collect();
        // Läuft nichts mehr, aber mindestens ein offenes Item wartet in
        // AwaitingVerification: JEDES andere offene, nicht endgültig
        // blockierte Item muss (transitiv) auf genau so ein Gate warten —
        // sonst wäre es entweder `ready_items` (Schritt 4, hätte schon
        // `Run` geliefert) oder `all_permanently_blocked` (oben behandelt).
        // Der Lauf steht also NICHT still, weil er blockiert wäre, sondern
        // weil er auf eine Freigabe wartet (Phase 5a, §10/§20).
        if !something_running && !awaiting_verification.is_empty() {
            Decision::AwaitingVerification(awaiting_verification)
        } else {
            // Mindestens ein offenes Item wartet auf ein Item, das (noch)
            // läuft oder retrybar ist — das kann sich nur durch Fortschritt
            // eines laufenden Versuchs auflösen, nicht durch erneutes Fragen.
            Decision::AtCapacity
        }
    }
}

/// The first of `max_tokens`, `max_model_calls`, `max_tool_calls` the project
/// has reached, as the pause reason. Reached means `used >= limit`, the same
/// rule as the wall time: a limit of 0 lets no attempt start. Also checked
/// by the runner under the journal's writer lock right before a claim
/// (`runner::claim_attempt`), because a parallel attempt may journal usage
/// between this decision and the claim.
pub(crate) fn usage_limit_reached(state: &WorkState, budget: &WorkBudget) -> Option<String> {
    let used = state.usage_totals();
    [
        ("max_tokens", budget.max_tokens, used.tokens, "tokens"),
        (
            "max_model_calls",
            budget.max_model_calls,
            used.model_calls,
            "model calls",
        ),
        (
            "max_tool_calls",
            budget.max_tool_calls,
            used.tool_calls,
            "tool calls",
        ),
    ]
    .into_iter()
    .find_map(|(name, limit, used, unit)| {
        let limit = limit?;
        (used >= limit).then(|| format!("{name} ({limit}) reached: the project used {used} {unit}"))
    })
}
