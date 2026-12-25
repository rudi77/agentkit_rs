//! Sitzungsdateien: wählen (`--resume`, `--continue`), laden und speichern.

use std::io::Write;

use agentkit::{Agent, ShortTermMemory};

use super::args::Args;
use super::terminal::{eprintln, println};
use super::Pal;

// --------------------------------------------------------- Session-Persistenz

/// Lädt eine `--session`-Datei in den Agenten (falls vorhanden und nicht leer).
/// Der gespeicherte Verlauf ersetzt das frische Gedächtnis KOMPLETT — inklusive
/// des damaligen System-Prompts, damit der Resume exakt dort weitermacht, wo die
/// letzte Sitzung endete. Fehlt in der Datei ein System-Prompt, bleibt der frische.
/// Welche Sitzungsdatei gilt für diesen interaktiven Lauf?
///
/// Reihenfolge: explizites `--session` schlägt alles (`--resume <datei>` landet
/// beim Parsen schon dort); `--resume` lässt aus der Liste wählen,
/// `--continue` nimmt die jüngste. Sonst wird automatisch eine neue angelegt —
/// aber **nur am Terminal**: Skripte (`-p`, oder `--repl` mit gepiptem stdin,
/// wie die Benchmark-Pipeline) sollen keine Dateien hinterlassen.
pub(super) fn resolve_session(args: &Args, pal: Pal, stdin_is_tty: bool) -> Option<String> {
    if args.session.is_some() {
        return args.session.clone();
    }
    if !stdin_is_tty {
        // Kein Mensch da: weder auswählen lassen noch stillschweigend anlegen.
        return None;
    }
    if let Some(pfad) = chosen_session(args, pal) {
        return Some(pfad);
    }
    if args.resume || args.continue_last {
        eprintln!("» Keine frühere Sitzung übernommen — eine neue wird angelegt.");
    }

    // Auto-Sitzung: der Verlauf ist damit auch ohne Flag wiederauffindbar.
    agentkit::new_session_path(&args.workspace).map(|p| p.to_string_lossy().to_string())
}

/// Die per `--resume`/`--continue` gewählte Sitzungsdatei — ohne den Rückfall
/// auf eine frisch angelegte. Getrennt von [`resolve_session`], weil das TUI
/// genau diesen Teil braucht: es soll eine *gewählte* Sitzung fortsetzen, aber
/// nicht ungefragt anfangen, Sitzungsdateien anzulegen.
pub(super) fn chosen_session(args: &Args, pal: Pal) -> Option<String> {
    if args.resume {
        let sitzungen = agentkit::list_sessions(&args.workspace);
        if sitzungen.is_empty() {
            return None;
        }
        print_sessions(&sitzungen, pal);
        frage_sitzung(&sitzungen, pal)
    } else if args.continue_last {
        agentkit::latest_session(&args.workspace).map(|p| p.to_string_lossy().to_string())
    } else {
        None
    }
}

/// `--continue` and `--resume` in a one-shot run. The latest session goes on
/// with the task. There is nobody to choose from a list, and the tasks of
/// `--each` have no common history.
pub(super) fn continue_one_shot(args: &mut Args) {
    if args.resume && !args.continue_last {
        eprintln!(
            "[WARN] --resume without a file works only in an interactive session and is \
             ignored here. --continue goes on with the latest session."
        );
    } else if args.continue_last && args.each {
        eprintln!("[WARN] --continue has no effect with --each: every task starts fresh.");
    } else if args.continue_last {
        let Some(path) = agentkit::latest_session(&args.workspace) else {
            eprintln!("[WARN] --continue: no earlier session here, so this run starts a new one.");
            return;
        };
        let path = path.to_string_lossy().into_owned();
        // Without its history the run would replace the file by a new one.
        if let Err(e) = ShortTermMemory::load(&path) {
            eprintln!("[ERROR] --continue: the latest session cannot be read: {e}");
            std::process::exit(agentkit::ExitCode::ContextError.code());
        }
        args.session = Some(path);
    }
}

/// Sitzungsliste ausgeben (`--resume`, `/sessions`).
pub(super) fn print_sessions(sitzungen: &[agentkit::SessionInfo], pal: Pal) {
    println!("{}Sitzungen dieses Projekts{}", pal.bold, pal.reset);
    for (n, s) in sitzungen.iter().enumerate() {
        let zuege = if s.turns == 1 { "Zug" } else { "Züge" };
        println!(
            "  {}{:>3}{}  {:<14} {:>3} {zuege:<5} {}",
            pal.cyan,
            n + 1,
            pal.reset,
            agentkit::relatives_alter(s.modified),
            s.turns,
            s.title
        );
    }
}

/// Nummer abfragen (leer = keine Auswahl). Nur sinnvoll am Terminal.
fn frage_sitzung(sitzungen: &[agentkit::SessionInfo], pal: Pal) -> Option<String> {
    eprint!("{}Nummer (Enter = neue Sitzung): {}", pal.gray, pal.reset);
    let _ = std::io::stderr().flush();
    let mut zeile = String::new();
    std::io::stdin().read_line(&mut zeile).ok()?;
    let n: usize = zeile.trim().parse().ok()?;
    sitzungen
        .get(n.checked_sub(1)?)
        .map(|s| s.path.to_string_lossy().to_string())
}

pub(super) fn load_session(agent: &mut Agent, path: &str) {
    match restore_history(agent, path) {
        Ok(true) => eprintln!("» Session geladen: {path}"),
        Ok(false) => {}
        Err(e) => eprintln!("[WARN] --session nicht ladbar: {e}"),
    }
}

/// [`load_session`] without its messages. `false` = the file is missing or
/// holds no history.
///
/// An existing file without messages still counts for the managed context,
/// which must not go on with an older conversation. A missing one does not: an
/// explicit `--ctx DIR` is resumed without it, and the default state of a
/// deleted session is gone already (`attach_ctx`).
pub(super) fn restore_history(agent: &mut Agent, path: &str) -> Result<bool, String> {
    let mut loaded = ShortTermMemory::load(path)?;
    let empty = loaded.messages.is_empty();
    if empty && !std::path::Path::new(path).exists() {
        return Ok(false);
    }
    // A file without a system prompt (such as an export shortened by hand)
    // gets the one of the new agent.
    let is_system = |m: &&serde_json::Value| m["role"] == "system";
    if !loaded.messages.iter().any(|m| is_system(&m)) {
        if let Some(system) = agent.memory.messages.iter().find(is_system) {
            loaded.messages.insert(0, system.clone());
        }
    }
    // Not `agent.memory = …`: a new managed context needs the history too, or
    // the model starts from nothing (see Agent::adopt_history).
    agent.adopt_history(loaded);
    Ok(!empty)
}

/// Speichert den Verlauf des Agenten in die `--session`-Datei (Warnung statt Abbruch).
pub(super) fn save_session(agent: &Agent, path: &str) {
    if let Err(e) = agent.memory.save(path) {
        eprintln!("[WARN] --session nicht speicherbar: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::v;

    /// Ohne `--continue`/`--resume` wählt `chosen_session` nichts aus. Das ist
    /// die Zusage des TUI-Pfades: ein kurzer Blick ins TUI legt keine
    /// Sitzungsdatei an (der REPL nutzt dafür `resolve_session`).
    #[test]
    fn chosen_session_ohne_flag_waehlt_nichts() {
        let a = Args::parse(&v(&["--tui"]));
        assert!(chosen_session(&a, Pal::plain()).is_none());
    }
}
