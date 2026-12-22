//! `work status`: a snapshot of project, run, budget and items.

use std::collections::BTreeMap;
use std::io::Write;

use agentkit::{printable_line, ExitCode, OutputFormat};
use serde_json::{json, Value};

use crate::model::{
    id_order, now_ms, ExecutorKind, RunId, VerificationPolicy, WorkItem, WorkItemId,
    WorkItemStatus, WorkProject, WorkRun,
};
use crate::state::WorkState;

use super::display::{
    budget_json, budget_text, budget_usage, completion_reason_str, format_lease_remaining,
    git_item_display, git_stray_item_branch_note, joined, plan_shape_line, project_status_str,
    run_status_str, running_item_json, running_items_info, usage_lines, verification_policy_str,
    write_printable, BudgetUsage, RunningItemInfo,
};
use super::flags::{dir_override_of, parse_flags_checked, parse_format, workspace_of};
use super::project::{latest_run_id, open_project_read_only, work_root};

/// What `work status` shows, read once and printed as text or JSON.
struct StatusView<'a> {
    snapshot: &'a WorkState,
    project: &'a WorkProject,
    run_id: Option<RunId>,
    run: Option<&'a WorkRun>,
    // Auftrag B: Budgetverbrauch (Wandzeit/Items gegen die Limits, Versuche,
    // Artefakte) und — falls eins läuft — die verbleibende Lease-Zeit.
    usage: BudgetUsage,
    running: Vec<RunningItemInfo>,
    git_stray_note: Option<String>,
    items: ItemOverview,
}

/// The items of the run, sorted into the groups `status` names.
struct ItemOverview {
    counts: BTreeMap<String, usize>,
    blocked_items: Vec<WorkItemId>,
    waiting_items: Vec<WorkItemId>,
    // Items in `AwaitingVerification` — je Item, worauf gewartet wird, damit
    // der Nutzer sieht, ob (und wie) er eingreifen muss (Policy
    // `human_approval`) oder ob eine automatisierte Prüfung nur kurz läuft.
    awaiting_verification_items: Vec<Value>,
    // Items mit `ExecutorKind::Swarm` (Phase 6, §13) — nur gesammelt, wenn es
    // welche gibt (siehe Anzeige unten): ein Vorhaben ohne Schwarm-Items soll
    // keine leere Zeile bekommen.
    swarm_items: Vec<(WorkItemId, String)>,
    // Items unter Git-Isolation (Phase 7, §19) mit Branch/letztem Commit —
    // analog zu `swarm_items`: nur gesammelt (und angezeigt), wenn es welche
    // gibt.
    git_items: Vec<(WorkItemId, String, Option<String>)>,
}

pub(super) fn cmd_status(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "status",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work status <projekt-id> [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());
    // Befund 0 (Handprobe): `status` liest nur — sperrfrei geöffnet, damit es
    // funktioniert, während `agentkit work run` im selben Verzeichnis die
    // Sperre hält.
    let Some(snapshot) = open_project_read_only(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    let Some(project) = &snapshot.project else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };
    let view = status_view(&snapshot, project);
    match format {
        OutputFormat::Json => print_status_json(out, &view),
        OutputFormat::Text => {
            let mut text = Vec::new();
            print_status_text(&mut text, &view);
            write_printable(out, &text);
        }
    }
    ExitCode::Success
}

fn status_view<'a>(snapshot: &'a WorkState, project: &'a WorkProject) -> StatusView<'a> {
    let run_id = latest_run_id(snapshot);
    let run = run_id.as_ref().and_then(|id| snapshot.runs.get(id));
    let running = run_id
        .as_deref()
        .map(|rid| running_items_info(snapshot, rid, now_ms()))
        .unwrap_or_default();
    StatusView {
        snapshot,
        project,
        run,
        usage: budget_usage(snapshot, run_id.as_deref(), run),
        git_stray_note: git_stray_item_branch_note(project, running.first()),
        running,
        items: item_overview(snapshot, project, run_id.as_deref()),
        run_id,
    }
}

fn item_overview(
    snapshot: &WorkState,
    project: &WorkProject,
    run_id: Option<&str>,
) -> ItemOverview {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for kind in [
        "pending",
        "running",
        "awaiting_verification",
        "completed",
        "failed",
        "canceled",
    ] {
        counts.insert(kind.to_string(), 0);
    }
    let mut blocked_items = Vec::new();
    let mut waiting_items = Vec::new();
    let mut awaiting_verification_items: Vec<Value> = Vec::new();
    let mut swarm_items: Vec<(String, String)> = Vec::new();
    let mut git_items: Vec<(String, String, Option<String>)> = Vec::new();
    if let Some(rid) = run_id {
        for item in snapshot.items.values().filter(|it| it.run_id == rid) {
            *counts.entry(item.status.to_string()).or_insert(0) += 1;
            if !snapshot.blocked_by(&item.id).is_empty() {
                blocked_items.push(item.id.clone());
            } else if !snapshot.waiting_on(&item.id).is_empty() {
                waiting_items.push(item.id.clone());
            }
            if let ExecutorKind::Swarm { template } = &item.executor {
                swarm_items.push((item.id.clone(), template.clone()));
            }
            if let Some((branch, commit)) = git_item_display(snapshot, project, item) {
                git_items.push((item.id.clone(), branch, commit));
            }
            if item.status == WorkItemStatus::AwaitingVerification {
                awaiting_verification_items.push(json!({
                    "id": item.id,
                    "policy": verification_policy_str(&item.verification_policy),
                    "hint": verification_hint(project, item),
                }));
            }
        }
    }
    swarm_items.sort_by_key(|(id, _)| id_order(id));
    git_items.sort_by_key(|(id, _, _)| id_order(id));
    ItemOverview {
        counts,
        blocked_items,
        waiting_items,
        awaiting_verification_items,
        swarm_items,
        git_items,
    }
}

/// What an item in `AwaitingVerification` waits for, or how to answer it.
fn verification_hint(project: &WorkProject, item: &WorkItem) -> String {
    match &item.verification_policy {
        VerificationPolicy::HumanApproval => {
            format!("agentkit work approve|reject {} -p {}", item.id, project.id)
        }
        VerificationPolicy::AutomatedTests { command } => {
            // `work.lock` sperrt das ganze Projektverzeichnis
            // während eines Laufs (auch für `status`) — dieser
            // Zustand ist hier also NIE "die Prüfung läuft gerade"
            // (das löst synchron im selben Versuch auf), sondern
            // immer ein Absturz mitten in der Prüfung (Befund des
            // Code-Reviews). `work run`/`resume` räumt ihn beim
            // nächsten Start automatisch auf (`recovery`).
            format!(
                "automatisierte Prüfung ('{command}') durch einen Absturz \
                 unterbrochen — 'agentkit work run/resume {}' räumt automatisch auf",
                project.id
            )
        }
        VerificationPolicy::IndependentAgent => format!(
            "wartet auf ein automatisch angelegtes Prüf-Item (Kind 'review') — \
             siehe 'agentkit work items {}'",
            project.id
        ),
        // Synchronous like `AutomatedTests`, but a peer review
        // can take minutes, and `status` reads the journal
        // without the run's lock: the check may be running right
        // now. Without a running `work run` it is the trace of a
        // crash or a stop during the check.
        VerificationPolicy::PeerReview | VerificationPolicy::Composite(_) => format!(
            "verification '{}' runs inside the attempt; if no 'agentkit work run' \
             is active, it was interrupted and 'agentkit work run/resume {}' \
             releases the item for a new attempt",
            verification_policy_str(&item.verification_policy),
            project.id
        ),
        VerificationPolicy::None => "-".to_string(),
    }
}

fn print_status_json(out: &mut dyn Write, view: &StatusView<'_>) {
    let items = &view.items;
    let doc = json!({
        "project_id": view.project.id,
        "title": view.project.title,
        "status": project_status_str(view.project.status),
        "run_id": view.run_id,
        "run_status": view.run.map(|r| run_status_str(r.status)),
        "completion_reason": view.run.and_then(|r| r.completion_reason).map(completion_reason_str),
        "budget": budget_json(&view.project.budget),
        "items_by_status": items.counts,
        "blocked_items": items.blocked_items,
        "waiting_items": items.waiting_items,
        "awaiting_verification_items": items.awaiting_verification_items,
        "swarm_items": items.swarm_items.iter().map(|(id, template)| json!({
            "id": id,
            "template": template,
        })).collect::<Vec<_>>(),
        "git_items": items.git_items.iter().map(|(id, branch, commit)| json!({
            "id": id,
            "branch": branch,
            "commit": commit,
        })).collect::<Vec<_>>(),
        "git_stray_branch_note": view.git_stray_note,
        "attempts_total": view.usage.attempts_total,
        "artifacts_total": view.usage.artifacts_total,
        "tokens": view.usage.totals.tokens,
        "model_calls": view.usage.totals.model_calls,
        "tool_calls": view.usage.totals.tool_calls,
        "elapsed_wall_secs": view.usage.elapsed_wall_secs,
        "item_count": view.usage.item_count,
        // `running_item` ist das erste laufende Item — der Schlüssel
        // aus der Zeit mit einem Worker bleibt für bestehende Leser.
        "running_item": view.running.first().map(running_item_json),
        "running_items": view.running.iter().map(running_item_json).collect::<Vec<_>>(),
        // Wie viele Items der Plan gleichzeitig beschäftigen kann und
        // wie viele Stufen er braucht (`WorkState::plan_shape`).
        "plan_shape": view.run_id.as_deref().map(|rid| {
            let shape = view.snapshot.plan_shape(rid);
            json!({ "parallel": shape.parallel, "stages": shape.stages })
        }),
    });
    let _ = writeln!(out, "{doc}");
}

fn print_status_text(out: &mut dyn Write, view: &StatusView<'_>) {
    print_project_and_run(out, view);
    print_item_groups(out, view);
    print_usage(out, view);
    print_running_items(out, &view.running);
}

fn print_project_and_run(out: &mut dyn Write, view: &StatusView<'_>) {
    let _ = writeln!(
        out,
        "Projekt       : {} ({})",
        printable_line(&view.project.title),
        printable_line(&view.project.id)
    );
    let _ = writeln!(
        out,
        "Status        : {}",
        project_status_str(view.project.status)
    );
    if let (Some(rid), Some(r)) = (&view.run_id, view.run) {
        let _ = writeln!(
            out,
            "Lauf          : {} — {}",
            printable_line(rid),
            run_status_str(r.status)
        );
        if let Some(reason) = r.completion_reason {
            let _ = writeln!(out, "Abschlussgrund: {}", completion_reason_str(reason));
        }
    }
    let _ = writeln!(out, "Budget        : {}", budget_text(&view.project.budget));
}

/// The item lines; a group without items gets none.
fn print_item_groups(out: &mut dyn Write, view: &StatusView<'_>) {
    let items = &view.items;
    let counts_line: Vec<String> = items
        .counts
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let _ = writeln!(out, "Items         : {}", counts_line.join(" "));
    if let Some(line) = view
        .run_id
        .as_deref()
        .and_then(|rid| plan_shape_line(view.snapshot, rid))
    {
        let _ = writeln!(out, "Plan          : {line}");
    }
    if !items.blocked_items.is_empty() {
        let _ = writeln!(
            out,
            "Blockiert     : {}",
            joined(&items.blocked_items, ", ")
        );
    }
    if !items.waiting_items.is_empty() {
        let _ = writeln!(
            out,
            "Wartend       : {}",
            joined(&items.waiting_items, ", ")
        );
    }
    if !items.awaiting_verification_items.is_empty() {
        let lines: Vec<String> = items
            .awaiting_verification_items
            .iter()
            .map(|v| {
                format!(
                    "{} ({})",
                    printable_line(v["id"].as_str().unwrap_or("?")),
                    printable_line(v["hint"].as_str().unwrap_or("?"))
                )
            })
            .collect();
        let _ = writeln!(out, "Wartet auf Freigabe: {}", lines.join("; "));
    }
    // Nur anzeigen, wenn es welche gibt (Phase 6, §13) — dieselbe
    // Zurückhaltung wie bei `Blockiert`/`Wartend` oben.
    if !items.swarm_items.is_empty() {
        let lines: Vec<String> = items
            .swarm_items
            .iter()
            .map(|(id, template)| printable_line(&format!("{id} ({template})")))
            .collect();
        let _ = writeln!(out, "Schwarm-Items : {}", lines.join(", "));
    }
    // Nur anzeigen, wenn es welche gibt (Phase 7, §19) — dieselbe
    // Zurückhaltung wie bei `Schwarm-Items` oben.
    if !items.git_items.is_empty() {
        let lines: Vec<String> = items
            .git_items
            .iter()
            .map(|(id, branch, commit)| match commit {
                Some(c) => format!("{id} ({branch} @ {c})"),
                None => format!("{id} ({branch}, noch kein Commit)"),
            })
            .collect();
        let _ = writeln!(out, "Git-Items     : {}", joined(&lines, ", "));
    }
    if let Some(note) = &view.git_stray_note {
        let _ = writeln!(out, "Hinweis       : {}", printable_line(note));
    }
}

fn print_usage(out: &mut dyn Write, view: &StatusView<'_>) {
    let wall_limit = view
        .project
        .budget
        .max_wall_time_secs
        .map(|n| n.to_string())
        .unwrap_or_else(|| "-".to_string());
    let item_limit = view
        .project
        .budget
        .max_work_items
        .map(|n| n.to_string())
        .unwrap_or_else(|| "-".to_string());
    let _ = writeln!(
        out,
        "Laufzeit      : {}s / {wall_limit}s",
        view.usage.elapsed_wall_secs
    );
    let _ = writeln!(
        out,
        "Items gesamt  : {} / {item_limit}",
        view.usage.item_count
    );
    let _ = writeln!(out, "Versuche      : {}", view.usage.attempts_total);
    let _ = writeln!(out, "Artefakte     : {}", view.usage.artifacts_total);
    for (label, value) in usage_lines(&view.usage.totals, &view.project.budget) {
        let _ = writeln!(out, "{label:<14}: {value}");
    }
}

fn print_running_items(out: &mut dyn Write, running: &[RunningItemInfo]) {
    for r in running {
        let _ = writeln!(
            out,
            "Aktuelles Item: {} '{}' — Agent {}, Versuch {}/{}, Lease {}",
            printable_line(&r.item_id),
            printable_line(&r.title),
            printable_line(&r.agent_id),
            r.attempt_number,
            r.max_attempts,
            format_lease_remaining(r.lease_remaining_secs),
        );
    }
}
