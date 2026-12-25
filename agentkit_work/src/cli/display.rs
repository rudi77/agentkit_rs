//! Names and figures that more than one verb shows.

use std::io::Write;

use serde_json::{json, Value};

use super::project::latest_run_id;
use crate::model::{
    id_order, is_item_branch_of, item_branch_name, now_ms, ArtifactKind, CompletionReason,
    ExecutorKind, ProjectStatus, RunStatus, VerificationPolicy, WorkBudget, WorkItem, WorkItemId,
    WorkItemStatus, WorkProject, WorkRun,
};
use crate::state::{UsageTotals, WorkState};

/// A writer for text a person reads: every write goes through the filter of
/// [`write_printable`].
pub(super) struct Printable<'a>(pub(super) &'a mut dyn Write);

impl Write for Printable<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let text = agentkit::printable_text(&String::from_utf8_lossy(buf));
        self.0.write_all(text.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// An untrusted text that may have several lines. The later ones are
/// indented, so none of them looks like a line of the CLI itself.
pub(super) fn indented(text: &str) -> String {
    text.replace('\n', "\n    ")
}

/// Stored IDs or names as one printable list.
pub(super) fn joined(ids: &[String], separator: &str) -> String {
    agentkit::printable_line(&ids.join(separator))
}

/// Writes a finished text whose titles, commands and results are untrusted:
/// control characters other than newline and tab become spaces. Not for JSON
/// and not for the screen control of `work watch`.
pub(super) fn write_printable(out: &mut dyn Write, text: &[u8]) {
    let _ = Printable(out).write_all(text);
}

/// The status of the project as shown: that of its latest run. The journal only
/// ever says `active` for the project itself.
pub(super) fn project_status_str(state: &WorkState) -> &'static str {
    let run = latest_run_id(state).and_then(|id| state.runs.get(&id));
    // A run stays completed when `work retry` opens a failed item of it again.
    let open = state.items.values().any(|item| {
        run.is_some_and(|run| run.id == item.run_id)
            && matches!(
                item.status,
                WorkItemStatus::Pending
                    | WorkItemStatus::Running
                    | WorkItemStatus::AwaitingVerification
            )
    });
    let status = match run.map(|run| run.status) {
        Some(RunStatus::Completed) if !open => ProjectStatus::Completed,
        Some(RunStatus::Canceled) => ProjectStatus::Canceled,
        _ => ProjectStatus::Active,
    };
    match status {
        ProjectStatus::Active => "active",
        ProjectStatus::Completed => "completed",
        ProjectStatus::Canceled => "canceled",
    }
}

pub(super) fn run_status_str(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Running => "running",
        RunStatus::Paused => "paused",
        RunStatus::Completed => "completed",
        RunStatus::Canceled => "canceled",
    }
}

pub(super) fn completion_reason_str(r: CompletionReason) -> &'static str {
    match r {
        CompletionReason::AllItemsDone => "all_items_done",
        CompletionReason::BudgetExceeded => "budget_exceeded",
        CompletionReason::Blocked => "blocked",
        CompletionReason::Canceled => "canceled",
        CompletionReason::AwaitingVerification => "awaiting_verification",
    }
}

/// Anzeige einer [`VerificationPolicy`] für `status`/`items` — knapp und
/// eindeutig, kein Roundtrip zum `--items`-Wire-Format nötig (das ist eine
/// EINGABE-Form, keine Anzeige-Form).
pub(super) fn verification_policy_str(p: &VerificationPolicy) -> String {
    match p {
        VerificationPolicy::None => "none".to_string(),
        VerificationPolicy::HumanApproval => "human_approval".to_string(),
        VerificationPolicy::IndependentAgent => "independent_agent".to_string(),
        VerificationPolicy::AutomatedTests { command } => format!("automated_tests({command})"),
        VerificationPolicy::PeerReview => "peer_review".to_string(),
        VerificationPolicy::Composite(checks) => {
            let parts: Vec<String> = checks.iter().map(verification_policy_str).collect();
            format!("composite({})", parts.join(", "))
        }
    }
}

/// Anzeige eines [`ExecutorKind`] für `status`/`items` (Phase 6, §13) — knapp,
/// analog zu [`verification_policy_str`].
pub(super) fn executor_kind_str(e: &ExecutorKind) -> String {
    match e {
        ExecutorKind::SingleAgent => "single_agent".to_string(),
        ExecutorKind::Swarm { template } => format!("swarm:{template}"),
    }
}

/// Branch- und letzter-Commit-Anzeige für ein Item unter Git-Isolation
/// (Phase 7, §19) — `None`, wenn Isolation aus ist oder das Item nicht
/// schreibt (siehe `WorkItemKind::writes_workspace`). Der Branchname selbst
/// ist deterministisch aus Projekt- und Item-ID ableitbar (`runner.rs`
/// benutzt dasselbe Schema), der Commit kommt aus dem letzten journalten
/// `ArtifactKind::GitCommit`-Artefakt dieses Items — `None`, wenn noch keiner
/// existiert (z. B. der Versuch hat nichts geändert).
pub(super) fn git_item_display(
    snapshot: &WorkState,
    project: &WorkProject,
    item: &WorkItem,
) -> Option<(String, Option<String>)> {
    if !project.git_isolation || !item.kind.writes_workspace() {
        return None;
    }
    let branch = item_branch_name(&project.id, &item.id);
    let commit = snapshot
        .artifacts
        .values()
        .filter(|a| a.work_item_id == item.id && a.kind == ArtifactKind::GitCommit)
        .max_by_key(|a| id_order(&a.id))
        .and_then(|a| a.commit_id.clone());
    Some((branch, commit))
}

/// Hint for `status`/`watch` (finding 1 of the hands-on test): the repository
/// is on an item branch of THIS project although no run is active any more —
/// the footprint of a crashed process. `run`/`resume` clean this up
/// themselves, but only at the next start (see `cmd_run`); in between the
/// user often calls `status`/`watch` (the very reason for the lock-free
/// reading from phase 8) and should not have to wait for the next run to
/// learn the state.
///
/// `None` if git isolation is off, an attempt really is running (lease not
/// expired — then an item branch is the normal, active state and needs no
/// hint), or the current branch is not an item branch of THIS project at all.
/// A FOREIGN branch (not `work/<project-id>/…`) is deliberately NOT a hint:
/// it can be a deliberate choice of the user (see the warning, not
/// correction, in `cmd_run` for exactly this case) — `status` should not
/// flash up on every manual checkout.
///
/// A SIGKILL bypasses `runner::finish_run`, so a crashed run can remain
/// `Running` indefinitely. Check the lease instead of the run status.
pub(super) fn git_stray_item_branch_note(
    project: &WorkProject,
    running: Option<&RunningItemInfo>,
) -> Option<String> {
    if !project.git_isolation {
        return None;
    }
    if running.is_some_and(|r| r.lease_remaining_secs >= 0) {
        return None;
    }
    let current = crate::git::current_branch(&project.workspace).ok()?;
    if !is_item_branch_of(&project.id, &current) {
        return None;
    }
    Some(format!(
        "Repository steht auf Item-Branch '{current}', obwohl kein Lauf aktiv ist — vermutlich \
         ein abgestürzter Prozess. 'agentkit work run/resume {}' wechselt beim nächsten Start \
         automatisch zurück auf den Ausgangsbranch.",
        project.id
    ))
}

pub(super) fn budget_json(b: &WorkBudget) -> Value {
    json!({
        "max_wall_time_secs": b.max_wall_time_secs,
        "max_work_items": b.max_work_items,
        "max_attempts_per_item": b.max_attempts_per_item,
        "max_steps_per_attempt": b.max_steps_per_attempt,
        "max_parallel_agents": b.max_parallel_agents,
        "retry_backoff_secs": b.retry_backoff_secs,
        "max_tokens": b.max_tokens,
        "max_model_calls": b.max_model_calls,
        "max_tool_calls": b.max_tool_calls,
    })
}

/// Kompakte einzeilige Anzeige des Budgets — für `status` (dort ist jedes
/// Feld ohnehin nur eine von mehreren Zeilen) und als eine der beiden
/// Text-Formen von `work budget`.
pub(super) fn budget_text(b: &WorkBudget) -> String {
    let opt = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string());
    format!(
        "max_wall_time_secs={} max_work_items={} max_attempts_per_item={} max_steps_per_attempt={} max_parallel_agents={} retry_backoff_secs={} max_tokens={} max_model_calls={} max_tool_calls={}",
        opt(b.max_wall_time_secs),
        b.max_work_items.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string()),
        b.max_attempts_per_item,
        b.max_steps_per_attempt,
        b.max_parallel_agents,
        b.retry_backoff_secs,
        opt(b.max_tokens),
        opt(b.max_model_calls),
        opt(b.max_tool_calls),
    )
}

/// Budgetverbrauch eines Laufs — gemeinsame Berechnung für `status` (Auftrag
/// B) und `watch` (Auftrag A): beide zeigen denselben Verbrauch, es soll
/// keine zweite, unabhängig gepflegte Kopie derselben Rechnung geben.
pub(super) struct BudgetUsage {
    /// Wandzeit seit `WorkRun::started_at_ms`, in Sekunden — dieselbe
    /// Rechnung wie `scheduler::decide` für `max_wall_time_secs`, hier aber
    /// nur zur Anzeige (kein Bezug zu `budget.max_wall_time_secs` selbst).
    pub(super) elapsed_wall_secs: u64,
    /// Anzahl Items im aktiven Lauf.
    pub(super) item_count: usize,
    /// The number next to `max_work_items`: with a limit the items that count
    /// against it, otherwise all.
    pub(super) limited_items: usize,
    pub(super) attempts_total: usize,
    pub(super) artifacts_total: usize,
    /// Tokens, model and tool calls of the whole project — the same sums
    /// `scheduler::decide` checks against the budget.
    pub(super) totals: UsageTotals,
}

pub(super) fn budget_usage(
    snapshot: &WorkState,
    run_id: Option<&str>,
    run: Option<&WorkRun>,
) -> BudgetUsage {
    let elapsed_wall_secs = run
        .map(|r| now_ms().saturating_sub(r.started_at_ms) / 1000)
        .unwrap_or(0);
    let item_count = match run_id {
        Some(rid) => snapshot
            .items
            .values()
            .filter(|it| it.run_id == rid)
            .count(),
        None => 0,
    };
    let limit = snapshot.project.as_ref();
    let limited_items = match (run_id, limit.and_then(|p| p.budget.max_work_items)) {
        (Some(rid), Some(_)) => snapshot.planned_items(rid) as usize,
        _ => item_count,
    };
    let attempts_total = match run_id {
        Some(rid) => snapshot
            .attempts
            .values()
            .filter(|a| {
                // Attempts of a deleted item were spent all the same.
                snapshot
                    .items
                    .get(&a.work_item_id)
                    .or_else(|| snapshot.deleted_items.get(&a.work_item_id))
                    .is_some_and(|it| it.run_id == rid)
            })
            .count(),
        None => 0,
    };
    BudgetUsage {
        elapsed_wall_secs,
        item_count,
        limited_items,
        attempts_total,
        artifacts_total: snapshot.artifacts.len(),
        totals: snapshot.usage_totals(),
    }
}

/// Label and value of the `status`/`watch` lines for tokens, model and
/// tool calls against their limits (`-` = no limit).
pub(super) fn usage_lines(
    totals: &UsageTotals,
    budget: &WorkBudget,
) -> [(&'static str, String); 3] {
    let line = |used: u64, limit: Option<u64>| {
        let limit = limit
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".to_string());
        format!("{used} / {limit}")
    };
    [
        ("Tokens", line(totals.tokens, budget.max_tokens)),
        (
            "Model calls",
            line(totals.model_calls, budget.max_model_calls),
        ),
        ("Tool calls", line(totals.tool_calls, budget.max_tool_calls)),
    ]
}

/// Die gerade laufenden Items eines Laufs (Status `Running`) samt Agent,
/// aktuellem Versuch und verbleibender Lease-Zeit, sortiert nach `seq` —
/// leer, wenn gerade nichts läuft. Mit mehreren Workern
/// (`max_parallel_agents > 1`) sind es entsprechend mehrere.
///
/// `lease_remaining_secs` ist bewusst `i64`, nicht `u64`: ein abgelaufenes,
/// aber noch nicht von `recovery::recover_all` aufgeräumtes Lease (z. B.
/// während `watch` gerade zwischen zwei Aufrufen von `agentkit work
/// run`/`resume` liegt) soll als NEGATIVE verbleibende Zeit sichtbar sein,
/// nicht auf 0 zusammenklappen — der Unterschied zwischen "läuft seit 3
/// Minuten ab" und "läuft normal" ist genau die Information, die Auftrag A
/// hier verlangt.
pub(super) struct RunningItemInfo {
    pub(super) item_id: WorkItemId,
    pub(super) title: String,
    pub(super) agent_id: String,
    pub(super) attempt_number: u32,
    pub(super) max_attempts: u32,
    pub(super) lease_remaining_secs: i64,
}

pub(super) fn running_items_info(
    snapshot: &WorkState,
    run_id: &str,
    now_ms: u64,
) -> Vec<RunningItemInfo> {
    let mut running: Vec<&WorkItem> = snapshot
        .items
        .values()
        .filter(|it| it.run_id == run_id && it.status == WorkItemStatus::Running)
        .collect();
    running.sort_by_key(|it| it.seq);
    running
        .into_iter()
        .filter_map(|item| {
            let lease = snapshot.leases.get(&item.id)?;
            Some(RunningItemInfo {
                item_id: item.id.clone(),
                title: item.title.clone(),
                agent_id: lease.agent_id.clone(),
                attempt_number: item.attempt_count + 1,
                max_attempts: item.max_attempts,
                lease_remaining_secs: (lease.expires_at_ms as i64 - now_ms as i64) / 1000,
            })
        })
        .collect()
}

/// JSON-Form eines laufenden Items — gemeinsam für `status` und `watch`.
pub(super) fn running_item_json(r: &RunningItemInfo) -> Value {
    json!({
        "id": r.item_id,
        "title": r.title,
        "agent_id": r.agent_id,
        "attempt": r.attempt_number,
        "max_attempts": r.max_attempts,
        "lease_remaining_secs": r.lease_remaining_secs,
    })
}

/// Ein Satz dazu, wie viele Agenten der Plan beschäftigen kann — die Grundlage
/// für die Wahl von `--parallel N` (siehe `WorkState::plan_shape`). `None` für
/// einen Lauf ohne geplante Items.
///
/// Ohne Git-Isolation steht der Vorbehalt dabei: der Scheduler lässt dann
/// höchstens ein schreibendes Item zur selben Zeit laufen, die Breite des
/// Plans wird also nur von lesenden Items ausgeschöpft.
pub(super) fn plan_shape_line(snapshot: &WorkState, run_id: &str) -> Option<String> {
    let shape = snapshot.plan_shape(run_id);
    if shape.stages == 0 {
        return None;
    }
    let items = if shape.parallel == 1 { "Item" } else { "Items" };
    let stages = if shape.stages == 1 { "Stufe" } else { "Stufen" };
    let mut line = format!(
        "Bis zu {} {items} gleichzeitig, {} {stages} nacheinander.",
        shape.parallel, shape.stages
    );
    let isolated = snapshot.project.as_ref().is_some_and(|p| p.git_isolation);
    if shape.parallel > 1 && !isolated {
        line.push_str(
            " Ohne --git-isolation läuft höchstens ein schreibendes Item zur selben Zeit.",
        );
    }
    Some(line)
}

/// Anzeige der verbleibenden Lease-Zeit — negativ heißt "abgelaufen, aber
/// noch nicht von `recovery::recover_all` aufgeräumt" (siehe
/// `RunningItemInfo`-Doku), nicht "0 Sekunden".
pub(super) fn format_lease_remaining(secs: i64) -> String {
    if secs >= 0 {
        format!("{secs}s verbleibend")
    } else {
        format!("seit {}s abgelaufen", -secs)
    }
}
