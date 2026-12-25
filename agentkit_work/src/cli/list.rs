//! `work list` and `work items`: one line per project or item.

use std::fs;
use std::io::Write;

use agentkit::{printable_line, ExitCode, OutputFormat};
use serde_json::{json, Value};

use crate::error::WorkError;
use crate::model::{ExecutorKind, WorkItemStatus, WorkProject};
use crate::store::WorkStore;

use super::display::{
    executor_kind_str, git_item_display, joined, project_status_str, verification_policy_str,
    write_printable,
};
use super::flags::{dir_override_of, parse_flags_checked, parse_format, workspace_of};
use super::project::{latest_run_id, open_project_read_only, report_work_error, work_root};

pub(super) fn cmd_list(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "list",
        args,
        &["-w", "--workspace", "--dir", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());

    // Befund 0 (Handprobe): sperrfrei geöffnet — vorher scheiterte jedes
    // gerade laufende Projekt hier mit `WorkError::Locked` und fehlte in der
    // Liste (mit einem Hinweis auf stderr, "gesperrt, läuft vermutlich
    // gerade"). Ein Leser braucht keine Sperre mehr, also gibt es diesen Fall
    // nicht mehr — nur ein Verzeichnis ohne lesbares Journal (echter
    // Datenmüll) wird weiterhin stillschweigend übersprungen.
    let mut projects: Vec<(WorkProject, &str)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            match WorkStore::open_read_only(entry.path()) {
                Ok(state) => {
                    let status = project_status_str(&state);
                    projects.extend(state.project.map(|p| (p, status)));
                }
                // Hidden, a project would seem lost after an upgrade.
                Err(e @ WorkError::Outdated(_)) => report_work_error(err, &e),
                Err(_) => {}
            }
        }
    }
    projects.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));

    match format {
        OutputFormat::Json => {
            let doc: Vec<Value> = projects
                .iter()
                .map(|(p, status)| {
                    json!({
                        "id": p.id,
                        "title": p.title,
                        "objective": p.objective,
                        "status": status,
                    })
                })
                .collect();
            let _ = writeln!(out, "{}", Value::Array(doc));
        }
        OutputFormat::Text => {
            let mut text = Vec::new();
            if projects.is_empty() {
                let _ = writeln!(text, "Keine Vorhaben unter '{}'.", root.display());
            }
            for (p, status) in &projects {
                let _ = writeln!(
                    text,
                    "{}\t{}\t{}",
                    printable_line(&p.id),
                    status,
                    printable_line(&p.title)
                );
            }
            write_printable(out, &text);
        }
    }
    ExitCode::Success
}

pub(super) fn cmd_items(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "items",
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
            "[FEHLER] Nutzung: agentkit work items <projekt-id> [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let root = work_root(&workspace, dir_override.as_deref());
    // Befund 0 (Handprobe): `items` liest nur — sperrfrei geöffnet, wie `status`.
    let Some(snapshot) = open_project_read_only(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    // Befund 3 des Code-Reviews: ein Projekt ohne Lauf (Absturz zwischen
    // 'ProjectCreated' und 'RunStarted' in `cmd_create`, bevor 'run' ihn
    // nachträgt) ist eine leere, aber gültige Liste — kein Fehler. `status`
    // behandelt denselben Fall schon so (`run_id: Option`).
    let run_id = latest_run_id(&snapshot);
    let mut items: Vec<_> = match &run_id {
        Some(rid) => snapshot
            .items
            .values()
            .filter(|it| &it.run_id == rid)
            .collect(),
        None => Vec::new(),
    };
    items.sort_by_key(|it| it.seq);

    // Für Branch/Commit je Item (Phase 7, §19) — `None`, wenn kein Projekt im
    // Journal steht (dann gäbe es auch keine Items, s.o.).
    let project = snapshot.project.clone();

    match format {
        OutputFormat::Json => {
            let doc: Vec<Value> = items
                .iter()
                .map(|it| {
                    let git = project
                        .as_ref()
                        .and_then(|p| git_item_display(&snapshot, p, it));
                    json!({
                        "id": it.id,
                        "status": it.status.to_string(),
                        "priority": it.priority,
                        "title": it.title,
                        "dependencies": it.dependencies,
                        "attempt_count": it.attempt_count,
                        "max_attempts": it.max_attempts,
                        "blocked": !snapshot.blocked_by(&it.id).is_empty(),
                        "verification_policy": verification_policy_str(&it.verification_policy),
                        "executor": executor_kind_str(&it.executor),
                        "branch": git.as_ref().map(|(b, _)| b.clone()),
                        "commit": git.as_ref().and_then(|(_, c)| c.clone()),
                    })
                })
                .collect();
            let _ = writeln!(out, "{}", Value::Array(doc));
        }
        OutputFormat::Text => {
            let mut text = Vec::new();
            if items.is_empty() {
                let _ = writeln!(text, "Keine Work Items im aktiven Lauf.");
            }
            for it in &items {
                let blocked = if !snapshot.blocked_by(&it.id).is_empty() {
                    " [BLOCKIERT]"
                } else if it.status == WorkItemStatus::AwaitingVerification {
                    " [WARTET AUF FREIGABE]"
                } else {
                    ""
                };
                // Nur anzeigen, wenn abweichend vom Regelfall (Phase 6, §13) —
                // ein Einzelagent ist keine Information wert, die in jeder
                // Zeile wiederholt wird.
                let executor = match &it.executor {
                    ExecutorKind::SingleAgent => String::new(),
                    ExecutorKind::Swarm { template } => {
                        format!(" [SCHWARM: {}]", printable_line(template))
                    }
                };
                // Nur anzeigen, wenn Git-Isolation an ist UND dieses Item
                // einen eigenen Branch bekommt (Phase 7, §19) — dieselbe
                // Zurückhaltung wie beim Schwarm-Marker oben.
                let git = project
                    .as_ref()
                    .and_then(|p| git_item_display(&snapshot, p, it))
                    .map(|(branch, commit)| match commit {
                        Some(c) => format!(" [GIT: {branch} @ {c}]"),
                        None => format!(" [GIT: {branch}]"),
                    })
                    .map(|marker| printable_line(&marker))
                    .unwrap_or_default();
                let deps = if it.dependencies.is_empty() {
                    "-".to_string()
                } else {
                    joined(&it.dependencies, ",")
                };
                let _ = writeln!(
                    text,
                    "{}\t{}\t{}\t{}\t{}\t{}/{}\t{}{blocked}{executor}{git}",
                    printable_line(&it.id),
                    it.status,
                    it.priority,
                    printable_line(&it.title),
                    deps,
                    it.attempt_count,
                    it.max_attempts,
                    printable_line(&verification_policy_str(&it.verification_policy)),
                );
            }
            write_printable(out, &text);
        }
    }
    ExitCode::Success
}
