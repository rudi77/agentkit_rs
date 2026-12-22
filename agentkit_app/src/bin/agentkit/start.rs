//! Startschritte, die mehrere Einstiege teilen: argv → [`Args`] und das Öffnen
//! des Wissensgraphen. Den Agenten bauen die Einstiege weiterhin selbst.

use super::args::Args;
use super::aufbau::{apply_reasoning_effort, apply_wire_api, use_configured_model};
use super::terminal::eprintln;

/// Kommandozeile (samt Profil eines eigenen Befehls) → fertige [`Args`], mit
/// Reasoning-Effort und Leitungsformat in der Umgebung und aufgelöstem
/// Modell-Eintrag aus der Config. Was danach kommt (`-q`, Graph-Wahl, Hooks),
/// unterscheidet sich je Einstieg und bleibt beim Aufrufer.
pub(super) fn args_aus_argv(argv: &[String], command: Option<&serde_json::Value>) -> Args {
    let mut args = Args::parse_with(argv, command);
    apply_reasoning_effort(&args);
    apply_wire_api(&args);
    use_configured_model(&mut args, &agentkit::configured_models());
    args
}

/// Öffnet das Projekt-Bundle unter `dir`. Ein nicht öffenbarer Graph beendet
/// den Prozess (Exit 1): wer `--graph` setzt, will ihn, und ein kaputtes
/// Bundle unbemerkt zu überschreiben wäre der schlechteste Ausgang.
#[cfg(feature = "graph")]
pub(super) fn graph_oeffnen_oder_beenden(
    dir: &str,
    run_id: &str,
    read_only: bool,
    owner_key: Option<&str>,
) -> agentkit_app::GraphSetup {
    agentkit_app::open_graph(dir, run_id, read_only, owner_key).unwrap_or_else(|e| {
        eprintln!("[FEHLER] --graph: {e}");
        std::process::exit(agentkit::ExitCode::GeneralError.code());
    })
}

/// The frontend tools with the swarm limits from config.json. A wrong limit
/// ends the process (exit 3, like a wrong option value) instead of running
/// without it; while the `swarm` tool is off it does not matter.
pub(super) fn build_frontend_tools(
    extras: agentkit_app::FrontendTools,
) -> Option<agentkit::ExtraTools> {
    if !extras.swarm {
        return extras.build();
    }
    let limits = agentkit_app::configured_swarm_limits().unwrap_or_else(|e| {
        eprintln!("[ERROR] {e}");
        std::process::exit(agentkit::ExitCode::ContextError.code());
    });
    extras.build_with_swarm_limits(limits)
}

/// `--graph` in einem Build ohne Feature `graph`: Warnung statt Abbruch.
#[cfg(not(feature = "graph"))]
pub(super) fn warne_graph_ohne_feature() {
    eprintln!(
        "[WARN] --graph ignoriert — Binary ohne Feature `graph` gebaut \
         (cargo build --features graph)."
    );
}
