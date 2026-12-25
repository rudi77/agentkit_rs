//! `work watch`: a live view of a run for a second terminal.

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use agentkit::{printable_line, ExitCode, OutputFormat};
use serde_json::{json, Value};

use crate::model::{id_order, now_ms, WorkItem, WorkItemId};
use crate::scheduler::{self, Decision};
use crate::store::{WorkStore, JOURNAL_FILE};

use super::display::{
    budget_usage, executor_kind_str, format_lease_remaining, git_stray_item_branch_note,
    project_status_str, run_status_str, running_item_json, running_items_info, usage_lines,
    verification_policy_str, write_printable, RunningItemInfo,
};
use super::events::{journal_entry_kind, read_tail_events};
use super::flags::{dir_override_of, parse_flags_checked, parse_format, parse_opt, workspace_of};
use super::project::{latest_run_id, project_dir, report_work_error, work_root};
use super::WorkCliDeps;

/// Sortierte, komma-getrennte Anzeige einer Item-ID-Liste — gemeinsamer Kern
/// für alle `Decision`-Zweige unten, die eine Liste von IDs tragen
/// (`Blocked`/`AwaitingVerification`): `scheduler::decide` liefert sie in
/// keiner garantierten Reihenfolge, eine Anzeige soll aber stabil sein.
fn sorted_ids(ids: &[WorkItemId]) -> String {
    let mut v = ids.to_vec();
    v.sort_by_key(|id| id_order(id));
    v.join(", ")
}

/// Worauf der Lauf gerade wartet — Auftrag A verlangt das AUSDRÜCKLICH
/// (Freigabe, Blockade, Budget). Baut direkt auf `scheduler::decide` auf,
/// statt die Logik ein zweites Mal nachzubilden: derselbe deterministische
/// Kern, den auch `runner::run_to_completion` je Runde befragt.
///
/// `Decision::AtCapacity` heißt: entweder laufen gerade Versuche (dann zeigt
/// `running` sie), oder — falls
/// `watch` gerade läuft, während KEIN `agentkit work run`/`resume` aktiv ist
/// — alles Offene hängt an einem Item, das laut Zustand `Running` ist, aber
/// dessen Worker nicht mehr lebt (das räumt der nächste `run`/`resume` über
/// `recovery::recover_all` auf). `Decision::Run(id)` heißt: nichts läuft
/// gerade, `id` wäre das nächste, SOBALD ein Worker-Prozess läuft — reine
/// Vorschau, `watch` selbst startet nie etwas.
fn watch_waiting_str(
    decision: Option<&Decision>,
    running: &[RunningItemInfo],
    now_ms: u64,
) -> String {
    match decision {
        None => "-".to_string(),
        Some(Decision::Done) => "abgeschlossen — alle Items fertig".to_string(),
        Some(Decision::BudgetExhausted(msg)) => format!("Budget erschöpft: {msg}"),
        Some(Decision::Blocked(ids)) => format!("blockiert: {}", sorted_ids(ids)),
        Some(Decision::AwaitingVerification(ids)) => {
            format!("wartet auf Freigabe: {}", sorted_ids(ids))
        }
        Some(Decision::AtCapacity) if running.is_empty() => {
            "wartet — kein 'agentkit work run/resume' aktiv?".to_string()
        }
        Some(Decision::AtCapacity) => {
            let list: Vec<String> = running
                .iter()
                .map(|r| format!("{} (Agent {})", r.item_id, r.agent_id))
                .collect();
            format!("läuft: {}", list.join(", "))
        }
        Some(Decision::Integrate(id)) => {
            format!("ready: the runtime merges the item branches ({id}) with the next 'agentkit work run'")
        }
        Some(Decision::Run(id)) => {
            format!("bereit: {id} würde starten, sobald 'agentkit work run' läuft")
        }
        Some(Decision::RetryBackoff { items, until_ms }) => format!(
            "retry backoff: {} waiting, next retry due in {}s",
            sorted_ids(items),
            until_ms.saturating_sub(now_ms).div_ceil(1000)
        ),
    }
}

/// Baut GENAU EIN Dokument der Watch-Ansicht und schreibt es nach `out`/`err`
/// — der Kern von `cmd_watch`: sowohl die interaktive Schleife (Neuzeichnen
/// je Intervall) als auch der Einmal-Pfad (`--format json`, oder stdout ist
/// kein Terminal) rufen dieselbe Funktion, damit es nur EINE Stelle gibt, die
/// den Inhalt zusammensetzt.
fn render_watch_once(
    dir: &Path,
    project_id: &str,
    format: OutputFormat,
    tail_n: usize,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let snapshot = match WorkStore::open_read_only(dir) {
        Ok(s) => s,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
    let Some(project) = &snapshot.project else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };
    let run_id = latest_run_id(&snapshot);
    let run = run_id.as_ref().and_then(|id| snapshot.runs.get(id));
    let now = now_ms();
    let usage = budget_usage(&snapshot, run_id.as_deref(), run);
    let running = run_id
        .as_deref()
        .map(|rid| running_items_info(&snapshot, rid, now))
        .unwrap_or_default();
    let decision = match (&run_id, run) {
        (Some(rid), Some(r)) => Some(scheduler::decide(
            &snapshot,
            rid,
            &project.budget,
            r.started_at_ms,
            now,
        )),
        _ => None,
    };
    let waiting = watch_waiting_str(decision.as_ref(), &running, now);
    let tail_entries = read_tail_events(&dir.join(JOURNAL_FILE), tail_n).unwrap_or_default();
    let git_stray_note = git_stray_item_branch_note(project, running.first());

    let mut items: Vec<&WorkItem> = match &run_id {
        Some(rid) => snapshot
            .items
            .values()
            .filter(|it| &it.run_id == rid)
            .collect(),
        None => Vec::new(),
    };
    items.sort_by_key(|it| it.seq);

    match format {
        OutputFormat::Json => {
            let doc = json!({
                "project_id": project.id,
                "title": project.title,
                "status": project_status_str(&snapshot),
                "run_id": run_id,
                "run_status": run.map(|r| run_status_str(r.status)),
                "items": items.iter().map(|it| json!({
                    "id": it.id,
                    "title": it.title,
                    "status": it.status.to_string(),
                    "priority": it.priority,
                    "attempt_count": it.attempt_count,
                    "max_attempts": it.max_attempts,
                    "executor": executor_kind_str(&it.executor),
                    "verification_policy": verification_policy_str(&it.verification_policy),
                })).collect::<Vec<_>>(),
                "running_item": running.first().map(running_item_json),
                "running_items": running.iter().map(running_item_json).collect::<Vec<_>>(),
                "budget_usage": {
                    "elapsed_wall_secs": usage.elapsed_wall_secs,
                    "max_wall_time_secs": project.budget.max_wall_time_secs,
                    "item_count": usage.item_count,
                    "max_work_items": project.budget.max_work_items,
                    "attempts_total": usage.attempts_total,
                    "artifacts_total": usage.artifacts_total,
                    "tokens": usage.totals.tokens,
                    "max_tokens": project.budget.max_tokens,
                    "model_calls": usage.totals.model_calls,
                    "max_model_calls": project.budget.max_model_calls,
                    "tool_calls": usage.totals.tool_calls,
                    "max_tool_calls": project.budget.max_tool_calls,
                },
                "waiting": waiting,
                "events_tail": tail_entries,
                "git_stray_branch_note": git_stray_note,
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let mut text = Vec::new();
            let _ = writeln!(
                text,
                "Projekt : {} ({})",
                printable_line(&project.title),
                printable_line(&project.id)
            );
            let _ = writeln!(
                text,
                "Status  : {}{}",
                project_status_str(&snapshot),
                run.map(|r| format!(
                    " — Lauf {} {}",
                    printable_line(run_id.as_deref().unwrap_or("?")),
                    run_status_str(r.status)
                ))
                .unwrap_or_default()
            );
            let _ = writeln!(text, "\nWork Items:");
            if items.is_empty() {
                let _ = writeln!(text, "  (keine)");
            }
            for it in &items {
                let _ = writeln!(
                    text,
                    "  {}\t{}\tp{}\t{}/{}\t{}\t{}",
                    printable_line(&it.id),
                    it.status,
                    it.priority,
                    it.attempt_count,
                    it.max_attempts,
                    printable_line(&executor_kind_str(&it.executor)),
                    printable_line(&verification_policy_str(&it.verification_policy)),
                );
            }
            let _ = writeln!(text, "\nAktuelles Item:");
            for r in &running {
                let _ = writeln!(
                    text,
                    "  {} '{}' — Agent {}, Versuch {}/{}, Lease {}",
                    printable_line(&r.item_id),
                    printable_line(&r.title),
                    printable_line(&r.agent_id),
                    r.attempt_number,
                    r.max_attempts,
                    format_lease_remaining(r.lease_remaining_secs),
                );
            }
            if running.is_empty() {
                let _ = writeln!(text, "  — nichts läuft gerade —");
            }
            let wall_limit = project
                .budget
                .max_wall_time_secs
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            let item_limit = project
                .budget
                .max_work_items
                .map(|n| n.to_string())
                .unwrap_or_else(|| "-".to_string());
            // Labels padded to the longest one ("Model calls").
            let _ = writeln!(text, "\nBudget:");
            let _ = writeln!(
                text,
                "  Wall time  : {}s / {wall_limit}s",
                usage.elapsed_wall_secs
            );
            let _ = writeln!(
                text,
                "  Items      : {} / {item_limit}",
                usage.limited_items
            );
            let _ = writeln!(text, "  Attempts   : {}", usage.attempts_total);
            let _ = writeln!(text, "  Artifacts  : {}", usage.artifacts_total);
            for (label, value) in usage_lines(&usage.totals, &project.budget) {
                let _ = writeln!(text, "  {label:<11}: {value}");
            }
            let _ = writeln!(text, "\nWartet auf: {}", printable_line(&waiting));
            if let Some(note) = &git_stray_note {
                let _ = writeln!(text, "\nNote: {}", printable_line(note));
            }
            let _ = writeln!(text, "\nTimeline (last {tail_n}):");
            if tail_entries.is_empty() {
                let _ = writeln!(text, "  (keine)");
            }
            for entry in &tail_entries {
                let at = entry.get("at").and_then(Value::as_u64).unwrap_or(0);
                let _ = writeln!(
                    text,
                    "  [{at}] {}",
                    printable_line(journal_entry_kind(entry))
                );
            }
            write_printable(out, &text);
        }
    }
    ExitCode::Success
}

/// `agentkit work watch <projekt-id>` (§22 des Konzepts) — eine schlicht
/// neu gezeichnete Textansicht für ein ZWEITES Terminal neben einem
/// laufenden `agentkit work run`, deshalb sperrfrei (Befund 0 der Handprobe
/// hat genau deshalb Vorrang vor diesem Auftrag).
///
/// KEIN ratatui: das hängt am Feature `tui`, das die schlanke `cli`-
/// Release-Variante bewusst NICHT hat (siehe `.github/workflows/release.yml`)
/// — und gerade dort (Skripte, Server, CI) laufen die langen Vorhaben, die
/// `watch` beobachten soll. Eine simple, bei jedem Intervall komplett neu
/// gezeichnete ANSI-Ansicht (`\x1b[2J\x1b[H` löschen + Cursor Zeile 1) reicht
/// für dieses eine Bild und funktioniert in beiden Release-Varianten, ohne
/// eine neue Dependency einzuführen.
///
/// `--format json` gibt — wie bei jedem anderen `--format json` dieser CLI
/// (Moduldoku, stdout-Kontrakt) — GENAU EIN Dokument aus und kehrt zurück,
/// KEINE Endlosschleife. Ist stdout kein Terminal (z. B. eine Pipe), verhält
/// sich `watch` ebenfalls wie ein einmaliges `status`: ein Prozess, dessen
/// stdout gepiped oder in eine Datei umgeleitet ist, soll nicht endlos
/// ANSI-Escape-Sequenzen in diese Senke schreiben — das wäre reiner Müll für
/// jeden nachgeschalteten Konsumenten (`cat`, ein Logfile, …).
pub(super) fn cmd_watch(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let flags = match parse_flags_checked(
        "watch",
        args,
        &[
            "-w",
            "--workspace",
            "--dir",
            "--interval",
            "--tail",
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
            "[FEHLER] Nutzung: agentkit work watch <projekt-id> [--interval SEK] [--tail N] \
             [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let interval_secs = match parse_opt::<u64>(&flags, "--interval") {
        Ok(v) => v.unwrap_or(2).max(1),
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let tail_n = match parse_opt::<usize>(&flags, "--tail") {
        Ok(v) => v.unwrap_or(10),
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(dir) = project_dir(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return ExitCode::GeneralError;
    }

    if format == OutputFormat::Json {
        return render_watch_once(&dir, &project_id, format, tail_n, out, err);
    }
    // Der reale Prozess-stdout entscheidet, nicht der injizierte `out`-
    // Parameter (der in Tests ein `Vec<u8>` ist): ANSI-Redraw ist nur
    // sinnvoll, wenn tatsächlich ein Terminal dahinter sitzt. In Tests ist
    // das echte stdout nie ein Terminal — dieser Zweig ist damit deterministisch
    // testbar (siehe Tests unten), ohne ein TTY vortäuschen zu müssen.
    if !std::io::stdout().is_terminal() {
        return render_watch_once(&dir, &project_id, format, tail_n, out, err);
    }

    let _ = write!(out, "\x1b[?25l"); // Cursor verstecken
    let code = loop {
        if deps.cancel.load(Ordering::SeqCst) {
            break ExitCode::Success;
        }
        let _ = write!(out, "\x1b[2J\x1b[H"); // Bildschirm löschen, Cursor Zeile 1
        let code = render_watch_once(&dir, &project_id, format, tail_n, out, err);
        let _ = out.flush();
        if code != ExitCode::Success {
            break code;
        }
        let deadline = Instant::now() + Duration::from_secs(interval_secs);
        while Instant::now() < deadline {
            if deps.cancel.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let _ = write!(out, "\x1b[?25h"); // Cursor wiederherstellen
    let _ = out.flush();
    code
}
