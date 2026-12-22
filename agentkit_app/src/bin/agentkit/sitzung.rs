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
    match ShortTermMemory::load(path) {
        Ok(mut loaded) if !loaded.messages.is_empty() => {
            // Trägt die Datei keinen System-Prompt (z. B. ein von Hand
            // gekürzter Export), den frisch gebauten voranstellen.
            let has_system = loaded.messages.iter().any(|m| m["role"] == "system");
            if !has_system {
                if let Some(sys) = agent
                    .memory
                    .messages
                    .iter()
                    .find(|m| m["role"] == "system")
                    .cloned()
                {
                    loaded.messages.insert(0, sys);
                }
            }
            // adopt_history statt `agent.memory = …`: mit frischem --ctx muss
            // der Verlauf auch in den verwalteten Kontext, sonst begänne das
            // Modell bei null (siehe Agent::adopt_history).
            agent.adopt_history(loaded);
            eprintln!("» Session geladen: {path}");
        }
        Ok(_) => {}
        Err(e) => eprintln!("[WARN] --session nicht ladbar: {e}"),
    }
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
