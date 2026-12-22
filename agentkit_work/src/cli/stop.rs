//! `work pause` and `work cancel`.

use std::io::Write;

use agentkit::{printable_line, ExitCode};

use crate::control::ControlRequest;
use crate::event::WorkEvent;
use crate::model::{now_ms, RunStatus, WorkItemStatus};
use crate::state::WorkState;

use super::display::run_status_str;
use super::flags::{dir_override_of, parse_flags_checked, workspace_of};
use super::live_run::open_project_or_request;
use super::project::{latest_run_id, report_work_error, work_root};

pub(super) fn cmd_pause(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked("pause", args, &["-w", "--workspace", "--dir"], &[], err)
    {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(err, "[FEHLER] Nutzung: agentkit work pause <projekt-id>");
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let store = match open_project_or_request(&root, &project_id, ControlRequest::Pause, out, err) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let snapshot = store.snapshot();
    let Some(run_id) = latest_run_id(&snapshot) else {
        let _ = writeln!(err, "[FEHLER] Projekt '{project_id}' hat keinen Lauf.");
        return ExitCode::GeneralError;
    };
    let run = snapshot
        .runs
        .get(&run_id)
        .expect("run_id aus snapshot.runs");

    if run.status == RunStatus::Running {
        // This process holds the lock, so no runner is alive: the run was
        // created but never started, or it crashed. A crashed run's claimed
        // items need the recovery of the next start; a pause would only hide
        // that, so refuse as before #297.
        let _ = writeln!(
            err,
            "[ERROR] Run '{}' is marked running, but no process works on it (it was \
             not started yet, or its process crashed). 'work run'/'work resume' starts or \
             continues it; a live run is paused with 'work pause' while it runs.",
            printable_line(&run_id)
        );
        return ExitCode::GeneralError;
    }

    // Pausing a terminal run would let resume and add-items reopen it.
    if matches!(run.status, RunStatus::Completed | RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{}' is already {} and cannot be paused.",
            printable_line(&run_id),
            run_status_str(run.status)
        );
        return ExitCode::GeneralError;
    }

    match store.submit(WorkEvent::RunPaused {
        run: run_id.clone(),
        reason: "manuell pausiert (work pause)".to_string(),
        at_ms: now_ms(),
    }) {
        Ok(_) => {
            let _ = writeln!(out, "Lauf '{}' pausiert.", printable_line(&run_id));
            ExitCode::Success
        }
        Err(e) => {
            report_work_error(err, &e);
            ExitCode::GeneralError
        }
    }
}

/// Cancels the latest run of a project (`RunCanceled`, which cascades to every
/// open item, see `state::apply`). The exclusive project lock is the
/// cross-process guard: while a `work run` is alive, this process never
/// writes the journal; it leaves a request and the runner cancels itself
/// once its workers have stopped (#297).
pub(super) fn cmd_cancel(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked("cancel", args, &["-w", "--workspace", "--dir"], &[], err)
    {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(err, "[ERROR] Usage: agentkit work cancel <project-id>");
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let store = match open_project_or_request(&root, project_id, ControlRequest::Cancel, out, err) {
        Ok(store) => store,
        Err(code) => return code,
    };
    let before = store.snapshot();
    let Some(run_id) = latest_run_id(&before) else {
        let _ = writeln!(err, "[ERROR] Project '{project_id}' has no run.");
        return ExitCode::GeneralError;
    };
    let status = before.runs[&run_id].status;
    if matches!(status, RunStatus::Completed | RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{}' is already {} and cannot be canceled.",
            printable_line(&run_id),
            run_status_str(status)
        );
        return ExitCode::GeneralError;
    }

    if let Err(e) = store.submit(WorkEvent::RunCanceled {
        run: run_id.clone(),
        at_ms: now_ms(),
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    let canceled_in = |state: &WorkState| {
        state
            .items
            .values()
            .filter(|i| i.run_id == run_id && i.status == WorkItemStatus::Canceled)
            .count()
    };
    let newly_canceled = canceled_in(&store.snapshot()) - canceled_in(&before);
    let _ = writeln!(
        out,
        "Run '{}' canceled ({newly_canceled} open item(s) canceled).",
        printable_line(&run_id)
    );
    ExitCode::Success
}
