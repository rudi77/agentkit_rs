//! What a run shows: progress on stderr, plan review and outcome on stdout.

use std::io::Write;

use agentkit::{one_line, printable_line, AgentEvent, EventData, OutputFormat};
use serde_json::json;

use crate::model::{id_order, WorkItem, WorkItemKind, WorkItemStatus};
use crate::runner::{RunOutcome, WorkProgress};
use crate::state::WorkState;

use super::display::{completion_reason_str, indented, joined, plan_shape_line, write_printable};

/// Fortschritt eines Laufs nach stderr — nur `ItemStarted`/`ItemDone`/
/// `Note`/`Checkpoint`/`Recovered` standardmäßig; einzelne `Agent(..)`-Events
/// nur mit `--steps` (siehe Kontrakt in der Moduldoku).
pub(super) fn render_progress(err: &mut dyn Write, progress: WorkProgress, show_steps: bool) {
    let mut text = Vec::new();
    write_progress(&mut text, progress, show_steps);
    write_printable(err, &text);
}

fn write_progress(err: &mut dyn Write, progress: WorkProgress, show_steps: bool) {
    match progress {
        WorkProgress::ItemStarted {
            item,
            title,
            attempt,
            max_attempts,
        } => {
            let (item, title) = (printable_line(&item), printable_line(&title));
            let _ = writeln!(
                err,
                "[work] {item} '{title}' — Versuch {attempt}/{max_attempts} gestartet."
            );
        }
        // Mit der Item-ID vorweg: laufen mehrere Versuche gleichzeitig,
        // mischen sich ihre Zeilen.
        WorkProgress::Agent { item, event, .. } => {
            if show_steps {
                if let Some(line) = format_agent_event(&event) {
                    let item = printable_line(&item);
                    let _ = writeln!(err, "  [{item}] {}", indented(&line));
                }
            }
        }
        WorkProgress::ItemDone { item, ok, summary } => {
            let status = if ok { "erledigt" } else { "gescheitert" };
            let (item, summary) = (printable_line(&item), indented(&summary));
            let _ = writeln!(err, "[work] {item} {status}: {summary}");
        }
        WorkProgress::Recovered { released } => {
            let _ = writeln!(
                err,
                "[work] Wiederaufnahme: {released} Item(s) freigegeben."
            );
        }
        WorkProgress::Checkpoint { seq } => {
            let _ = writeln!(err, "[work] Checkpoint (seq {seq}).");
        }
        WorkProgress::Note(msg) => {
            let _ = writeln!(err, "[work] Hinweis: {}", indented(&msg));
        }
        // For the `work_notice` hooks; the terminal shows the same state
        // through the notes and the outcome of the run.
        WorkProgress::NeedsPerson { .. } => {}
    }
}

fn format_agent_event(ev: &AgentEvent) -> Option<String> {
    match &ev.data {
        EventData::Step { step } => Some(format!("Schritt {step}")),
        EventData::ToolCall { name, .. } => Some(format!("Tool-Aufruf: {name}")),
        EventData::ToolResult { name, result } => {
            Some(format!("Tool-Ergebnis {name}: {}", one_line(result, 80)))
        }
        EventData::Error { name, error } => Some(format!(
            "Fehler{}: {error}",
            name.as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default()
        )),
        EventData::BackgroundResult { id, kind, result } => Some(format!(
            "Hintergrund-Ergebnis {id} ({kind}): {}",
            one_line(result, 80)
        )),
        EventData::Structured { kind, payload } if kind == agentkit::MODEL_FALLBACK => {
            agentkit::model_fallback_line(payload)
        }
        // Other structured events stay in the trace. Swarm events already
        // have a human-readable tool line.
        EventData::Structured { .. }
        | EventData::TokenUsage(_)
        | EventData::TextDelta(_)
        | EventData::Plan(_)
        | EventData::Planning(_)
        | EventData::Final(_)
        | EventData::Cancelled { .. }
        | EventData::Done
        | EventData::None => None,
    }
}

/// Wartet die Zerlegung auf Freigabe (`--mode plan`), zeigt das den Plan — die
/// angelegten Items mit Abhängigkeiten und Akzeptanzkriterien — und wie es
/// weitergeht. Sonst nichts.
pub(super) fn print_plan_review(
    out: &mut dyn Write,
    snapshot: &WorkState,
    run_id: &str,
    project_id: &str,
) {
    let Some(plan) = snapshot.items.values().find(|it| {
        it.run_id == run_id
            && it.kind == WorkItemKind::Planning
            && it.status == WorkItemStatus::AwaitingVerification
    }) else {
        return;
    };
    let mut items: Vec<&WorkItem> = snapshot
        .items
        .values()
        .filter(|it| {
            it.run_id == run_id && it.id != plan.id && it.status == WorkItemStatus::Pending
        })
        .collect();
    items.sort_by_key(|it| id_order(&it.id));
    let mut text = Vec::new();
    let _ = writeln!(text, "\nPlan zur Freigabe ({} Items):", items.len());
    for it in &items {
        let deps = if it.dependencies.is_empty() {
            String::new()
        } else {
            format!(" <- {}", joined(&it.dependencies, ", "))
        };
        let kind = crate::executor::kind_label(it.kind);
        let title = printable_line(&it.title);
        let _ = writeln!(text, "  {}{deps}: {title} [{kind}]", printable_line(&it.id));
        for criterion in &it.acceptance_criteria {
            let _ = writeln!(text, "      - {}", printable_line(criterion));
        }
    }
    if let Some(line) = plan_shape_line(snapshot, run_id) {
        let _ = writeln!(text, "\n{line}");
    }
    let _ = writeln!(
        text,
        "\nUmsetzen:  agentkit work approve {id} -p {project_id} && agentkit work run {project_id}\n\
         Anpassen:  agentkit work reject {id} -p {project_id} --reason \"<was anders sein soll>\" \
         && agentkit work run {project_id}",
        id = printable_line(&plan.id)
    );
    write_printable(out, &text);
}

pub(super) fn print_run_outcome(out: &mut dyn Write, format: OutputFormat, res: &RunOutcome) {
    match format {
        OutputFormat::Json => {
            let doc = json!({
                "reason": completion_reason_str(res.reason),
                "completed": res.completed,
                "failed": res.failed,
                "attempts": res.attempts,
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "Lauf beendet: {}", completion_reason_str(res.reason));
            let _ = writeln!(out, "Versuche: {}", res.attempts);
            let _ = writeln!(out, "Abgeschlossen: {}", joined(&res.completed, ", "));
            if !res.failed.is_empty() {
                let _ = writeln!(out, "Endgültig gescheitert: {}", joined(&res.failed, ", "));
            }
        }
    }
}
