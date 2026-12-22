//! Changes to a project that already runs: `work edit-item`, `delete-item`,
//! `retry` and `budget`.

use std::io::Write;

use agentkit::{ExitCode, OutputFormat};

use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::model::{now_ms, WorkItemId, WorkItemKind, WorkItemStatus};
use crate::store::WorkStore;

use super::display::{budget_json, budget_text};
use super::flags::{
    apply_budget_flags, dir_override_of, parse_flags_checked, parse_format, parse_opt,
    workspace_of, Flags,
};
use super::project::{open_project, report_work_error, work_root};

/// The message of a refused edit or delete. `WorkState::check_editable`/
/// `check_deletable` hold the rules; their message is printed without the
/// error-kind prefix of `WorkError`'s `Display`.
fn report_item_change_error(err: &mut dyn Write, e: &WorkError) {
    match e {
        WorkError::Invalid(m) | WorkError::NotFound(m) => {
            let _ = writeln!(err, "[ERROR] {m}");
        }
        other => report_work_error(err, other),
    }
}

/// Parses the shared `<work-item-id> -p <project-id>` part of `edit-item` and
/// `delete-item` and opens the project with its lock.
fn open_item_project(
    cmd: &str,
    flags: &Flags,
    err: &mut dyn Write,
) -> Option<(WorkStore, WorkItemId)> {
    let ([item_id], Some(project_id)) = (
        flags.positionals.as_slice(),
        flags.value(&["-p", "--project"]),
    ) else {
        let _ = writeln!(
            err,
            "[ERROR] Usage: agentkit work {cmd} <work-item-id> -p <project-id> (see \
             'agentkit work --help')"
        );
        return None;
    };
    let root = work_root(&workspace_of(flags), dir_override_of(flags).as_deref());
    let store = open_project(&root, &project_id, err)?;
    Some((store, item_id.clone()))
}

/// Changes title, description or acceptance criteria of a pending or failed
/// item (`WorkItemEdited`). The rules live in `WorkState::check_editable`, so
/// the journal refuses what the CLI would refuse.
pub(super) fn cmd_edit_item(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "edit-item",
        args,
        &[
            "-p",
            "--project",
            "-w",
            "--workspace",
            "--dir",
            "--title",
            "--description",
            "--criterion",
        ],
        &["--clear-criteria"],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let criteria = flags.all("--criterion");
    if !criteria.is_empty() && flags.has(&["--clear-criteria"]) {
        let _ = writeln!(
            err,
            "[ERROR] --criterion and --clear-criteria exclude each other."
        );
        return ExitCode::GeneralError;
    }
    let trimmed = |v: Option<String>| v.map(|v| v.trim().to_string());
    let title = trimmed(flags.value(&["--title"]));
    let description = trimmed(flags.value(&["--description"]));
    let acceptance_criteria = if flags.has(&["--clear-criteria"]) {
        Some(Vec::new())
    } else if criteria.is_empty() {
        None
    } else {
        let list: Vec<String> = criteria.iter().map(|c| c.trim().to_string()).collect();
        if list.iter().any(String::is_empty) {
            let _ = writeln!(err, "[ERROR] --criterion must not be empty.");
            return ExitCode::GeneralError;
        }
        Some(list)
    };
    let changed: Vec<&str> = [
        ("title", title.is_some()),
        ("description", description.is_some()),
        ("acceptance criteria", acceptance_criteria.is_some()),
    ]
    .into_iter()
    .filter_map(|(name, set)| set.then_some(name))
    .collect();
    if changed.is_empty() {
        let _ = writeln!(
            err,
            "[ERROR] Nothing to edit: give --title, --description, --criterion or \
             --clear-criteria."
        );
        return ExitCode::GeneralError;
    }
    let Some((store, item_id)) = open_item_project("edit-item", &flags, err) else {
        return ExitCode::GeneralError;
    };
    match store.submit(WorkEvent::WorkItemEdited {
        item: item_id.clone(),
        title,
        description,
        acceptance_criteria,
        at_ms: now_ms(),
    }) {
        Ok(_) => {
            let _ = writeln!(
                out,
                "Work item '{item_id}' updated ({}).",
                changed.join(", ")
            );
            ExitCode::Success
        }
        Err(e) => {
            report_item_change_error(err, &e);
            ExitCode::GeneralError
        }
    }
}

/// Deletes a pending, failed or canceled item (`WorkItemDeleted`, a
/// tombstone). The rules live in `WorkState::check_deletable`.
pub(super) fn cmd_delete_item(
    args: &[String],
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let flags = match parse_flags_checked(
        "delete-item",
        args,
        &["-p", "--project", "-w", "--workspace", "--dir"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some((store, item_id)) = open_item_project("delete-item", &flags, err) else {
        return ExitCode::GeneralError;
    };
    if let Err(e) = store.submit(WorkEvent::WorkItemDeleted {
        item: item_id.clone(),
        at_ms: now_ms(),
    }) {
        report_item_change_error(err, &e);
        return ExitCode::GeneralError;
    }
    let snapshot = store.snapshot();
    let attempts = snapshot
        .attempts
        .values()
        .filter(|a| a.work_item_id == item_id)
        .count();
    let artifacts = snapshot
        .artifacts
        .values()
        .filter(|a| a.work_item_id == item_id)
        .count();
    let _ = writeln!(
        out,
        "Work item '{item_id}' deleted. Its {attempts} attempt(s) and {artifacts} artifact(s) \
         stay as history."
    );
    ExitCode::Success
}

pub(super) fn cmd_retry(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "retry",
        args,
        &[
            "-p",
            "--project",
            "-w",
            "--workspace",
            "--dir",
            "--extra-attempts",
        ],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(item_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work retry <work-item-id> -p <projekt-id> \
             [--extra-attempts N]"
        );
        return ExitCode::GeneralError;
    };
    let extra_attempts = match parse_opt::<u32>(&flags, "--extra-attempts") {
        Ok(Some(0)) => {
            let _ = writeln!(err, "[FEHLER] --extra-attempts must be at least 1.");
            return ExitCode::GeneralError;
        }
        Ok(n) => n,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let Some(project_id) = flags.value(&["-p", "--project"]) else {
        let _ = writeln!(err, "[FEHLER] -p <projekt-id> ist erforderlich.");
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    let snapshot = store.snapshot();
    let Some(item) = snapshot.items.get(&item_id) else {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' existiert nicht in Projekt '{project_id}'."
        );
        return ExitCode::GeneralError;
    };
    if item.status != WorkItemStatus::Failed {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' ist nicht 'failed' (aktuell: '{}') — nur gescheiterte \
             Items können erneut versucht werden.",
            item.status
        );
        return ExitCode::GeneralError;
    }
    // Integration is a one-shot runtime merge. Releasing it would schedule
    // an ordinary agent, and retrying an earlier item would skip its merge.
    if snapshot
        .items
        .values()
        .any(|it| it.run_id == item.run_id && it.kind == WorkItemKind::Integration)
    {
        let _ = writeln!(
            err,
            "[ERROR] Git integration has already started. Resolve merge conflicts manually."
        );
        return ExitCode::GeneralError;
    }
    if item.attempt_count >= item.max_attempts && extra_attempts.is_none() {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' has used up its {} attempts. Retry it with \
             '--extra-attempts N' to raise its limit, or add a new work item instead (e.g. \
             through the agent with 'work_add_item').",
            item.max_attempts
        );
        return ExitCode::GeneralError;
    }
    // Raise the limit BEFORE the release: a crash in between leaves a `Failed`
    // item with attempts left, which `recovery::recover_all` releases on the
    // next run (the same gap as between `WorkItemFailed` and its release).
    if let Some(extra_attempts) = extra_attempts {
        if let Err(e) = store.submit(WorkEvent::WorkItemAttemptsExtended {
            item: item_id.clone(),
            extra_attempts,
            at_ms: now_ms(),
        }) {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
        let _ = writeln!(
            out,
            "Work Item '{item_id}': attempt limit raised by {extra_attempts} to {}.",
            store.snapshot().items[&item_id].max_attempts
        );
    }

    match store.submit(WorkEvent::WorkItemReleased {
        item: item_id.clone(),
        reason: "manueller Retry (work retry)".to_string(),
        at_ms: now_ms(),
    }) {
        Ok(_) => {
            let _ = writeln!(out, "Work Item '{item_id}' zurückgesetzt auf 'pending'.");
            ExitCode::Success
        }
        Err(e) => {
            report_work_error(err, &e);
            ExitCode::GeneralError
        }
    }
}

/// Zeigt das aktuelle Budget an oder überschreibt die angegebenen Felder.
/// Der Weg aus einem wegen `BudgetExceeded` pausierten Lauf (siehe
/// `runner::run_to_completion`, `Decision::BudgetExhausted`): ohne dieses
/// Unterkommando konnte ein Nutzer das Budget bisher nirgends ändern, obwohl
/// genau das die dokumentierte Erwartung war.
///
/// Ohne jedes der Werte-Flags journalt diese Funktion NICHTS — reines
/// Anzeigen darf die Sequenznummer nicht bewegen.
pub(super) fn cmd_budget(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "budget",
        args,
        &[
            "-w",
            "--workspace",
            "--dir",
            "--max-wall-time",
            "--max-items",
            "--max-attempts",
            "--max-steps",
            "--max-parallel",
            "--retry-backoff",
            "--max-tokens",
            "--max-model-calls",
            "--max-tool-calls",
            "--format",
        ],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work budget <projekt-id> [optionen]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    let snapshot = store.snapshot();
    let Some(project) = &snapshot.project else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };

    let mut budget = project.budget.clone();
    let changed = match apply_budget_flags(&flags, &mut budget) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };

    if changed {
        if let Err(e) = store.submit(WorkEvent::BudgetUpdated {
            budget: budget.clone(),
            at_ms: now_ms(),
        }) {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    }

    match format {
        OutputFormat::Json => {
            let _ = writeln!(out, "{}", budget_json(&budget));
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "{}", budget_text(&budget));
        }
    }
    ExitCode::Success
}
