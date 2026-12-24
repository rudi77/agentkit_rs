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
//! The retry backoff (`WorkBudget::retry_backoff_secs`) is a rule about time,
//! not about the content of an item: step 4 skips an item until its wait is
//! over ([`retry_due_ms`], derived from the journal and `now_ms`), and step 5
//! returns [`Decision::RetryBackoff`] when such a wait is all that holds the
//! run (a pending approval pauses the run first). While a failed planning
//! item waits, the items agents added stay held, as they would be without
//! the wait.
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
    id_order, AttemptStatus, AttemptVerification, VerificationPolicy, WorkBudget, WorkItem,
    WorkItemId, WorkItemKind, WorkItemStatus, RETRY_BACKOFF_CAP_SECS,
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
    /// Nothing runs and nothing else can start, but `items` wait out their
    /// retry backoff (`WorkBudget::retry_backoff_secs`) and become ready at
    /// `until_ms`, the earliest due time. The runner sleeps until then and
    /// asks again; the run is neither blocked nor paused.
    RetryBackoff {
        items: Vec<WorkItemId>,
        until_ms: u64,
    },
    /// Es gibt offene Items, aber keins davon kann je laufen.
    Blocked(Vec<WorkItemId>),
    /// Everything else is done, but the runtime's own integration item is still
    /// open: the process ended before the merge was finished. The runner merges
    /// (again) itself; this item never goes to an agent.
    Integrate(WorkItemId),
    /// Alle Items des Laufs sind terminal — fertig.
    Done,
}

/// When the wall-time budget of a run started at `started_at_ms` is used up;
/// `None` without a wall-time budget.
fn wall_time_end_ms(budget: &WorkBudget, started_at_ms: u64) -> Option<u64> {
    budget
        .max_wall_time_secs
        .map(|secs| started_at_ms.saturating_add(secs.saturating_mul(1000)))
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
    //
    // An integration item that waits is not open work for an agent: the merge
    // was interrupted, and only the runtime may finish it.
    let pending_integration = state.items.values().find(|it| {
        it.run_id == run_id
            && it.kind == WorkItemKind::Integration
            && it.status == WorkItemStatus::Pending
    });
    let is_open = |it: &WorkItem| {
        it.run_id == run_id
            && !matches!(
                it.status,
                WorkItemStatus::Completed | WorkItemStatus::Failed | WorkItemStatus::Canceled
            )
            && !(it.kind == WorkItemKind::Integration && it.status == WorkItemStatus::Pending)
    };
    if !state.items.values().any(is_open) {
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
        return match pending_integration {
            Some(it) => Decision::Integrate(it.id.clone()),
            None => Decision::Done,
        };
    }

    // 2. Budget VOR der Item-Auswahl: ein überzogener Lauf darf keinen
    // weiteren Versuch mehr starten, auch wenn gerade ein Item bereit wäre.
    //
    // The same moment stops the attempts already running
    // (`runner::stop_at_wall_time`).
    if let Some(end_ms) = wall_time_end_ms(budget, started_at_ms) {
        if now_ms >= end_ms {
            return Decision::BudgetExhausted(format!(
                "max_wall_time_secs ({}s) exceeded: the run started {}s ago",
                (end_ms - started_at_ms) / 1000,
                (now_ms - started_at_ms) / 1000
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
    // An item in its retry backoff is skipped, not waited for (step 4): the
    // next ready item starts instead, so one failing item does not stall the
    // rest.
    let backing_off =
        |it: &WorkItem| retry_due_ms(state, it, budget).is_some_and(|due| due > now_ms);
    // A planning item that failed and waits out its backoff holds the items
    // it created, in every mode: without the backoff its retry would start
    // first and run exclusively (step 3c), so they would not run on a plan
    // that failed half-way either.
    let planning_backs_off = state
        .items
        .values()
        .any(|it| it.run_id == run_id && it.kind == WorkItemKind::Planning && backing_off(it));
    // The same in every mode while the planning item that added it is not
    // `Completed`: its next attempt replaces the item, and if there is none,
    // the item is a part of a plan that nobody finished.
    let held_by_plan = |it: &WorkItem| {
        ((unapproved_plan.is_some() || planning_backs_off) && state.is_agent_added(&it.id))
            || state.unfinished_plan_of(&it.id).is_some()
    };
    // Failed for good, as in `blocked_by`: no attempt left. A `Failed` item
    // with attempts left is released to `Pending` right after.
    let failed_for_good = |p: &WorkItem| {
        p.status == WorkItemStatus::Canceled
            || (p.status == WorkItemStatus::Failed && p.attempt_count >= p.max_attempts)
    };
    let plan_failed = unapproved_plan.is_some_and(failed_for_good);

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
    //
    // An item in `AwaitingVerification` with a synchronous check
    // (`AutomatedTests`, `PeerReview`, `Composite`) still holds the
    // workspace: its attempt is checking the files right now, inside the same
    // worker. A second writer would change them under the test command or
    // the peer reviewer. After a crash such an item is released by recovery
    // before the first decision, so it never holds the workspace for good.
    let isolated = state.project.as_ref().is_some_and(|p| p.git_isolation);
    let writer_running = !isolated
        && state.items.values().any(|it| {
            it.run_id == run_id
                && it.kind.writes_workspace()
                && (it.status == WorkItemStatus::Running
                    || (it.status == WorkItemStatus::AwaitingVerification
                        && !it.verification_policy.sync_checks().is_empty()))
        });
    if let Some(item) = state.ready_items(run_id).into_iter().find(|it| {
        it.kind != WorkItemKind::Integration
            && !(writer_running && it.kind.writes_workspace())
            && !held_by_plan(it)
            && !backing_off(it)
    }) {
        return Decision::Run(item.id.clone());
    }

    // 5. Nichts darf starten, der Lauf ist aber laut Schritt 1 nicht fertig
    // und laut Schritt 3 nicht an der Kapazitätsgrenze (sonst wäre schon
    // `AtCapacity` zurückgekommen). Jedes offene Item wartet also entweder
    // auf einen endgültig blockierten Vorgänger — dann kommt der Lauf nie
    // mehr voran — oder auf ein Item, das gerade noch läuft und irgendwann
    // fertig wird (als Vorgänger oder als der eine Schreiber aus Schritt 4).
    let open: Vec<&WorkItem> = state.items.values().filter(|it| is_open(it)).collect();

    let all_permanently_blocked = open.iter().all(|it| {
        !state.blocked_by(&it.id).is_empty()
            || it.attempt_count >= it.max_attempts
            || (plan_failed && held_by_plan(it))
            || state
                .unfinished_plan_of(&it.id)
                .is_some_and(failed_for_good)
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
        // Nothing runs, but at least one open item waits in
        // AwaitingVerification: the run pauses for the human decision, it is
        // not blocked (phase 5a, §10/§20). Every other open item that is not
        // blocked for good waits (transitively) on such a gate or on its
        // retry backoff; otherwise step 4 would have returned `Run`. The
        // pause comes before the backoff wait: a waiting `work run` holds the
        // project lock, and `work approve`/`reject` need it. A retry still in
        // its backoff goes on with the next `work run`.
        if !something_running && !awaiting_verification.is_empty() {
            return Decision::AwaitingVerification(awaiting_verification);
        }
        // Nothing runs, but an item waits out its retry backoff: the run
        // continues on its own once it is due, so it does not block.
        let backoff: Vec<&WorkItem> = open
            .iter()
            .copied()
            .filter(|it| {
                backing_off(it)
                    && state.blocked_by(&it.id).is_empty()
                    && it.attempt_count < it.max_attempts
                    && !(plan_failed && held_by_plan(it))
            })
            .collect();
        if !something_running && !backoff.is_empty() {
            let until_ms = backoff
                .iter()
                .filter_map(|it| retry_due_ms(state, it, budget))
                .min()
                .unwrap_or(now_ms);
            return Decision::RetryBackoff {
                items: backoff.iter().map(|it| it.id.clone()).collect(),
                until_ms,
            };
        }
        // At least one open item waits on an item that is (still) running or
        // retryable; only progress of a running attempt resolves that, not
        // asking again.
        Decision::AtCapacity
    }
}

/// Wait before the `failed_attempts + 1`-th attempt of an item, in
/// milliseconds: `base_secs`, doubled per further failed attempt, capped at
/// [`RETRY_BACKOFF_CAP_SECS`]. 0 for `base_secs == 0` or no failed attempt.
pub fn retry_delay_ms(base_secs: u64, failed_attempts: u32) -> u64 {
    if base_secs == 0 || failed_attempts == 0 {
        return 0;
    }
    let factor = 1u64.checked_shl(failed_attempts - 1).unwrap_or(u64::MAX);
    base_secs
        .saturating_mul(factor)
        .min(RETRY_BACKOFF_CAP_SECS)
        .saturating_mul(1000)
}

/// When `item` may start its next attempt, if its retry backoff applies:
/// a `Pending` item whose latest attempt failed (status `Failed`, or a
/// successful attempt whose verification was rejected) waits
/// [`retry_delay_ms`] after that attempt finished. `None` when nothing holds
/// it back: no backoff configured, no failed attempt yet, or the latest
/// attempt was interrupted (an interruption is not a failure, it does not
/// count against `max_attempts` either).
///
/// Derived from the journal instead of stored: the anchor is the end of the
/// failed attempt, so an item released long after that end by a human
/// (`work retry`, `work reject`) is due at once, and a journal written before
/// the backoff existed needs no new field. The delay leaves the item's
/// attempt limit and the project budget checks unchanged.
pub fn retry_due_ms(state: &WorkState, item: &WorkItem, budget: &WorkBudget) -> Option<u64> {
    if budget.retry_backoff_secs == 0
        || item.status != WorkItemStatus::Pending
        || item.attempt_count == 0
    {
        return None;
    }
    let latest = state
        .attempts
        .values()
        .filter(|a| a.work_item_id == item.id)
        .max_by_key(|a| id_order(&a.id))?;
    let failed = latest.status == AttemptStatus::Failed
        || matches!(
            latest.verification,
            Some(AttemptVerification::Rejected { .. })
        );
    if !failed {
        return None;
    }
    let finished = latest.finished_at_ms?;
    Some(finished.saturating_add(retry_delay_ms(
        budget.retry_backoff_secs,
        item.attempt_count,
    )))
}

/// Earliest time after `now_ms` at which an item of `run_id` leaves its retry
/// backoff, if any waits. The runner wakes up then even while other attempts
/// run, so a due retry takes a free worker slot without waiting for them.
pub fn next_retry_due_ms(
    state: &WorkState,
    run_id: &str,
    budget: &WorkBudget,
    now_ms: u64,
) -> Option<u64> {
    if budget.retry_backoff_secs == 0 {
        return None;
    }
    state
        .items
        .values()
        .filter(|it| it.run_id == run_id)
        .filter_map(|it| retry_due_ms(state, it, budget))
        .filter(|&due| due > now_ms)
        .min()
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
