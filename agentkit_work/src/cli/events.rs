//! `work events`: the journal as readable lines.

use std::fs;
use std::io::Write;
use std::path::Path;

use agentkit::{printable_line, ExitCode, OutputFormat};
use serde_json::Value;

use crate::store::JOURNAL_FILE;

use super::flags::{dir_override_of, parse_flags_checked, parse_format, parse_opt, workspace_of};
use super::project::{project_dir, work_root};

/// Liest `work.jsonl` zeilenweise SELBST, statt über `WorkStore` zu gehen:
/// `WorkStore` materialisiert nur den aktuellen ZUSTAND, keine Zeitleiste
/// vergangener Ereignisse (die werden beim Replay konsumiert und beim
/// Checkpoint sogar überschrieben). Das Journalformat selbst ist Teil des
/// dokumentierten, stabilen Layouts (siehe Plan „Journal-Format") — ein
/// Lesezugriff hier verletzt keine Kapselung von `store/journal.rs`, das für
/// SCHREIBEN und Replay zuständig bleibt; dieser Befehl liest nur an, ohne
/// `state.rs`/`store/mod.rs` anzufassen (die gehören dem parallelen Schritt).
pub(super) fn cmd_events(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "events",
        args,
        &["-w", "--workspace", "--dir", "--tail", "--format"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work events <projekt-id> [--tail N] [--format json]"
        );
        return ExitCode::GeneralError;
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));
    let tail = match parse_opt::<usize>(&flags, "--tail") {
        Ok(v) => v.unwrap_or(50),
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

    let journal_path = dir.join(JOURNAL_FILE);
    let tail_entries = match read_tail_events(&journal_path, tail) {
        Ok(entries) => entries,
        Err(e) => {
            let _ = writeln!(
                err,
                "[FEHLER] Journal '{}' nicht lesbar: {e}",
                journal_path.display()
            );
            return ExitCode::GeneralError;
        }
    };

    match format {
        OutputFormat::Json => {
            let _ = writeln!(out, "{}", Value::Array(tail_entries));
        }
        OutputFormat::Text => {
            if tail_entries.is_empty() {
                let _ = writeln!(out, "Keine Ereignisse.");
            }
            for entry in &tail_entries {
                let at = entry.get("at").and_then(Value::as_u64).unwrap_or(0);
                let line = printable_line(&format_event_line(entry));
                let _ = writeln!(out, "[{at}] {line}");
            }
        }
    }
    ExitCode::Success
}

/// Liest die letzten `tail` Journal-Zeilen als rohe JSON-Werte — gemeinsamer
/// Kern von `cmd_events` und dem Zeitleisten-Abschnitt von `cmd_watch` (siehe
/// Moduldoku dort: reine Anzeige, keine Zustands-Autorität, deshalb dieselbe
/// Toleranz gegenüber kaputten/abgeschnittenen Zeilen — JEDE, nicht nur die
/// letzte). Ein fehlendes Journal (frisches Projekt) ist kein Fehler, nur ein
/// echter I/O-Fehler ist einer.
pub(super) fn read_tail_events(journal_path: &Path, tail: usize) -> std::io::Result<Vec<Value>> {
    let bytes = match fs::read(journal_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    // Line by line: one that is not valid UTF-8, such as a last line cut
    // inside a character, is one more broken line and hides no other.
    let entries: Vec<Value> = bytes
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    let start = entries.len().saturating_sub(tail);
    Ok(entries[start..].to_vec())
}

/// Der Ereignis-Name einer Journal-Zeile für die Anzeige — gemeinsamer Kern
/// von `cmd_events` und `cmd_watch`. Eine Snapshot-Zeile hat kein
/// "event.kind"-Feld (sie trägt den ganzen `WorkState`, kein einzelnes
/// Ereignis), aber ihr einziger Erzeuger ist `WorkStore::checkpoint` —
/// "checkpoint_created" ist hier also keine Erfindung, sondern der Name des
/// Ereignisses, das diese Zeile ausgelöst hat.
pub(super) fn journal_entry_kind(entry: &Value) -> &str {
    entry
        .get("event")
        .and_then(|e| e.get("kind"))
        .and_then(Value::as_str)
        .or_else(|| entry.get("snapshot").map(|_| "checkpoint_created"))
        .unwrap_or("?")
}

/// Anzeigezeile für EIN Ereignis in `agentkit work events` (Text-Format).
/// Code-Review-Befund 1: ein `artifact_created` mit `artifact.kind ==
/// "git_commit"` (siehe `runner::record_git_commit`) bekommt hier eine
/// sprechende Zeile mit Commit und Branch, statt der generischen
/// `journal_entry_kind`-Zeile — Anzeigelogik gehört in die Anzeige, nicht in
/// ein eigenes Journal-Ereignis (das frühere `WorkEvent::GitCommitted` war
/// ein No-op in `state::apply` und duplizierte nur das Artefakt). Jedes
/// andere Ereignis bleibt bei `journal_entry_kind` unverändert — insbesondere
/// `cmd_watch`s Zeitleiste, die diese Funktion bewusst NICHT verwendet.
fn format_event_line(entry: &Value) -> String {
    let kind = journal_entry_kind(entry);
    if kind == "artifact_created" {
        if let Some(artifact) = entry.get("event").and_then(|e| e.get("artifact")) {
            if artifact.get("kind").and_then(Value::as_str) == Some("git_commit") {
                let commit = artifact
                    .get("commit_id")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                let branch = artifact
                    .get("rel_path")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                return format!("git_commit: Commit {commit} auf Branch '{branch}'");
            }
        }
    }
    kind.to_string()
}
