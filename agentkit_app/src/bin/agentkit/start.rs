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

/// Decides once per process whether this run registers the `swarm` tool, and
/// loads its limits. A limit that cannot be used ends the process (exit 3, like
/// a wrong option value) instead of running without it, so this must run before
/// session hooks, a workspace copy or a server exist. The decision is fixed in
/// `args`: a later edit of config.json can neither switch the tool on without
/// its limits nor stop a running server.
pub(super) fn resolve_swarm(args: &mut Args) {
    // The provider check needs the model, e.g. the Azure deployment.
    super::apply_model_override(args);
    // The TUI has no tool selection; it always builds the full set.
    let selected = args.tui
        || args.tools.as_deref().map_or(true, |list| {
            agentkit::parse_tools_field(Some(list))
                .is_some_and(|names| names.iter().any(|n| n == "swarm"))
        });
    let registered =
        selected && super::aufbau::swarm_active(args) && !super::aufbau::selects_demo(args);
    args.swarm = Some(registered);
    if registered {
        args.swarm_limits = agentkit_app::configured_swarm_limits().unwrap_or_else(|e| {
            eprintln!("[ERROR] {e}");
            std::process::exit(agentkit::ExitCode::ContextError.code());
        });
    }
}

/// `--graph` in einem Build ohne Feature `graph`: Warnung statt Abbruch.
#[cfg(not(feature = "graph"))]
pub(super) fn warne_graph_ohne_feature() {
    eprintln!(
        "[WARN] --graph ignoriert — Binary ohne Feature `graph` gebaut \
         (cargo build --features graph)."
    );
}
