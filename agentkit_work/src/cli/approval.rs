//! `work approve` and `work reject`.

use std::io::Write;

use agentkit::{printable_line, ExitCode};

use crate::event::{WorkEvent, HUMAN_BY};
use crate::model::{now_ms, VerificationPolicy, WorkItemStatus};
use crate::recovery;
use crate::state::WorkState;
use crate::store::WorkStore;

use super::display::{indented, verification_policy_str};
use super::flags::{dir_override_of, parse_flags_checked, workspace_of, Flags};
use super::project::{open_project, report_work_error, work_root};
use super::WorkCliDeps;

/// Prüft, dass `item` wirklich auf eine manuelle Freigabe wartet, und liefert
/// den dafür zuständigen Versuch (`attempt_id`). Gemeinsamer Kern von
/// `cmd_approve`/`cmd_reject`: beide dürfen nur auf Items in
/// `AwaitingVerification` mit Policy `HumanApproval` wirken (siehe Hilfetext)
/// — ein automatisiertes Prüfkommando läuft synchron im Runner und lässt
/// diesen Zustand nie so stehen, dass ein Mensch hier eingreifen könnte.
fn require_awaiting_human_approval<'a>(
    snapshot: &'a WorkState,
    item_id: &str,
    err: &mut dyn Write,
) -> Option<&'a str> {
    let Some(item) = snapshot.items.get(item_id) else {
        let _ = writeln!(err, "[FEHLER] Work Item '{item_id}' existiert nicht.");
        return None;
    };
    if item.status != WorkItemStatus::AwaitingVerification
        || !matches!(item.verification_policy, VerificationPolicy::HumanApproval)
    {
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}' wartet nicht auf eine manuelle Freigabe (Status: \
             '{}', Policy: '{}').",
            item.status,
            printable_line(&verification_policy_str(&item.verification_policy))
        );
        return None;
    }
    let Some(lease) = snapshot.leases.get(item_id) else {
        // Strukturell unerreichbar: `WorkItemSubmittedForVerification` lässt
        // das Lease bewusst stehen (siehe event.rs), solange das Item
        // `AwaitingVerification` ist. Trotzdem kein `panic!` auf einer reinen
        // Nutzereingabe — eine klare Fehlermeldung ist der sicherere Fehlerfall.
        let _ = writeln!(
            err,
            "[FEHLER] Work Item '{item_id}': kein offener Versuch gefunden (interner \
             Zustandsfehler)."
        );
        return None;
    };
    Some(lease.attempt_id.as_str())
}

/// Gemeinsamer erster Schritt von `cmd_approve`/`cmd_reject`: parst die (für
/// beide identischen) Flags und liest Item- und Projekt-ID. Getrennt vom
/// zweiten Schritt ([`open_and_require_awaiting`]), weil `reject` dazwischen
/// noch `--reason` prüfen muss, BEVOR das Projekt überhaupt geöffnet wird
/// (ein fehlender Pflicht-Parameter soll nicht erst nach einem Datei-I/O
/// auffallen) — `approve` braucht diesen Zwischenschritt nicht.
fn parse_approval_flags(
    cmd: &str,
    args: &[String],
    usage: &str,
    err: &mut dyn Write,
) -> Result<(Flags, String, String), ExitCode> {
    let flags = parse_flags_checked(
        cmd,
        args,
        &["-p", "--project", "-w", "--workspace", "--dir", "--reason"],
        &[],
        err,
    )?;
    let Some(item_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(err, "[FEHLER] Nutzung: {usage}");
        return Err(ExitCode::GeneralError);
    };
    let Some(project_id) = flags.value(&["-p", "--project"]) else {
        let _ = writeln!(err, "[FEHLER] -p <projekt-id> ist erforderlich.");
        return Err(ExitCode::GeneralError);
    };
    Ok((flags, item_id, project_id))
}

/// Zweiter gemeinsamer Schritt: öffnet das Projekt und validiert über
/// [`require_awaiting_human_approval`], dass das Item wirklich wartet. Gibt
/// den geöffneten Store und den zuständigen Versuch zurück.
fn open_and_require_awaiting(
    flags: &Flags,
    item_id: &str,
    project_id: &str,
    err: &mut dyn Write,
) -> Result<(WorkStore, String), ExitCode> {
    let workspace = workspace_of(flags);
    let dir_override = dir_override_of(flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, project_id, err) else {
        return Err(ExitCode::GeneralError);
    };
    let snapshot = store.snapshot();
    let Some(attempt_id) = require_awaiting_human_approval(&snapshot, item_id, err) else {
        return Err(ExitCode::GeneralError);
    };
    let attempt_id = attempt_id.to_string();
    Ok((store, attempt_id))
}

pub(super) fn cmd_approve(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let (flags, item_id, project_id) = match parse_approval_flags(
        "approve",
        args,
        "agentkit work approve <work-item-id> -p <projekt-id> [--reason TEXT]",
        err,
    ) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let (store, attempt_id) = match open_and_require_awaiting(&flags, &item_id, &project_id, err) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let workspace = store
        .snapshot()
        .project
        .as_ref()
        .map(|p| p.workspace.clone())
        .unwrap_or_default();
    match crate::delivery::check(&store, &workspace, &item_id, &attempt_id) {
        Ok(crate::delivery::Delivery::Present) => {}
        Ok(crate::delivery::Delivery::Missing(problem)) => {
            let _ = writeln!(
                err,
                "[ERROR] Work item '{item_id}' cannot be approved: {problem}. 'agentkit work run \
                 {project_id}' releases it for a new attempt."
            );
            return ExitCode::GeneralError;
        }
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    }
    let reason = flags.value(&["--reason"]);
    let at_ms = now_ms();
    // Für die Promotion unten gebraucht — VOR dem Statuswechsel gelesen, aber
    // die Policy selbst ändert sich durch `VerificationApproved`/
    // `WorkItemCompleted` nicht.
    let policy = store
        .snapshot()
        .items
        .get(&item_id)
        .map(|it| it.verification_policy.clone())
        .unwrap_or_default();

    if let Err(e) = store.submit(WorkEvent::VerificationApproved {
        item: item_id.clone(),
        attempt: attempt_id.clone(),
        by: HUMAN_BY.to_string(),
        reason,
        at_ms,
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    if let Err(e) = store.submit(WorkEvent::WorkItemCompleted {
        item: item_id.clone(),
        attempt: attempt_id,
        at_ms,
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    // Verifizierte Claims promoten (§11, Phase 5b) — ein Fehlschlag bricht
    // NICHT ab (siehe `graph::promote_after_completion`), nur eine Warnung.
    if let Some(msg) = crate::graph::promote_after_completion(
        &store,
        deps.graph.as_ref(),
        &item_id,
        &policy,
        at_ms,
    ) {
        let _ = writeln!(err, "[work] Warnung: {}", indented(&msg));
    }
    let _ = writeln!(out, "Work Item '{item_id}' freigegeben und abgeschlossen.");
    ExitCode::Success
}

pub(super) fn cmd_reject(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let (flags, item_id, project_id) = match parse_approval_flags(
        "reject",
        args,
        "agentkit work reject <work-item-id> -p <projekt-id> --reason TEXT",
        err,
    ) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let Some(reason) = flags.value(&["--reason"]).filter(|r| !r.trim().is_empty()) else {
        let _ = writeln!(
            err,
            "[FEHLER] --reason ist erforderlich (der Grund landet im nächsten Arbeitspaket)."
        );
        return ExitCode::GeneralError;
    };
    let (store, attempt_id) = match open_and_require_awaiting(&flags, &item_id, &project_id, err) {
        Ok(t) => t,
        Err(code) => return code,
    };
    let at_ms = now_ms();

    if let Err(e) = store.submit(WorkEvent::VerificationRejected {
        item: item_id.clone(),
        attempt: attempt_id.clone(),
        by: HUMAN_BY.to_string(),
        reason: reason.clone(),
        at_ms,
    }) {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }
    // Derselbe Mechanismus wie ein regulärer fachlicher Fehlschlag (siehe
    // `runner::record_verification_rejected`) — reuse statt einer zweiten,
    // unabhängig gepflegten Kopie der "ist max_attempts erschöpft?"-Entscheidung.
    let released = match recovery::finish_failed_attempt(
        &store,
        &item_id,
        &attempt_id,
        |item| {
            format!(
                "Wiederholung {}/{} (manuell abgelehnt: {reason})",
                item.attempt_count + 1,
                item.max_attempts
            )
        },
        at_ms,
    ) {
        Ok(r) => r,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    if released {
        let _ = writeln!(
            out,
            "Work Item '{item_id}' abgelehnt und zurückgesetzt auf 'pending'."
        );
    } else {
        let _ = writeln!(
            out,
            "Work Item '{item_id}' abgelehnt — Versuche ausgeschöpft, bleibt 'failed'."
        );
    }
    ExitCode::Success
}
