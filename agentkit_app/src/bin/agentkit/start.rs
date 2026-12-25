//! Startschritte, die mehrere Einstiege teilen: argv → [`Args`] und das Öffnen
//! des Wissensgraphen. Den Agenten bauen die Einstiege weiterhin selbst.

use super::args::{exit_usage_error, Args};
use super::aufbau::{apply_reasoning_effort, apply_wire_api, use_configured_model};
use super::terminal::eprintln;
use std::io::IsTerminal;

/// Kommandozeile (samt Profil eines eigenen Befehls) → fertige [`Args`], mit
/// Reasoning-Effort und Leitungsformat in der Umgebung und aufgelöstem
/// Modell-Eintrag aus der Config. Was danach kommt (`-q`, Graph-Wahl, Hooks),
/// unterscheidet sich je Einstieg und bleibt beim Aufrufer. `on_refusal` runs
/// before the process ends because of an entry in config.json.
pub(super) fn args_aus_argv(
    argv: &[String],
    command: Option<&serde_json::Value>,
    on_refusal: impl FnOnce(&Args),
) -> Args {
    let mut args = Args::parse_with(argv, command);
    apply_reasoning_effort(&args);
    apply_wire_api(&args);
    use_configured_model(&mut args, &agentkit::configured_models());
    // The entry of a configured model names its own provider: an unknown one is
    // the same mistake as an unknown `--provider`.
    match agentkit::demo::parse_provider(&args.provider) {
        Ok(provider) => args.provider = provider,
        Err(e) => {
            on_refusal(&args);
            exit_usage_error(&format!("models in config.json: {e}"))
        }
    }
    args
}

/// The `--usage-file` of an earlier run must not count as that of this one: if
/// this run is refused or ends before it writes, there is none. So this comes
/// before the checks of the configuration. A command line that cannot be read
/// starts no run and leaves the file.
pub(super) fn remove_old_usage_file(args: &Args) {
    if let Some(path) = args.usage_file.as_deref() {
        if !is_session(args, std::io::stdin().is_terminal()) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Does this start open the REPL or the TUI? They write no usage file. Known
/// before stdin is read: without a terminal it is a one-shot run or a refusal.
fn is_session(args: &Args, stdin_is_tty: bool) -> bool {
    let has_task = args.print_mode
        || args.each
        || !args.prompt.trim().is_empty()
        || !args.files.is_empty()
        || !args.images.is_empty();
    args.repl || args.tui || (stdin_is_tty && !has_task)
}

/// Ends the process (exit 1) because the knowledge graph cannot be opened. For
/// runs that serve one user; a server answers the request with the error instead.
pub(super) fn exit_on_graph_error(e: String) -> ! {
    eprintln!("[ERROR] {e}");
    std::process::exit(agentkit::ExitCode::GeneralError.code());
}

/// Opens the project bundle in `dir`. A graph that cannot be opened is an
/// error, never a run without it: whoever sets `--graph` wants it, and
/// silently overwriting a broken bundle would be the worst outcome. The error
/// may quote the document, so it is cut: a server sends it to its client.
#[cfg(feature = "graph")]
pub(super) fn open_graph(
    dir: &str,
    run_id: &str,
    read_only: bool,
    owner_key: Option<&str>,
) -> Result<agentkit_app::GraphSetup, String> {
    agentkit_app::open_graph(dir, run_id, read_only, owner_key).map_err(|e| {
        let e = agentkit::one_line(&e, 500);
        format!("Could not open the knowledge graph in {dir}: {e}")
    })
}

/// [`open_graph`] for `work`: an error ends the process.
#[cfg(all(feature = "graph", feature = "work"))]
pub(super) fn graph_oeffnen_oder_beenden(
    dir: &str,
    run_id: &str,
    read_only: bool,
    owner_key: Option<&str>,
) -> agentkit_app::GraphSetup {
    open_graph(dir, run_id, read_only, owner_key).unwrap_or_else(|e| exit_on_graph_error(e))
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
    let registered = uses_swarm(args);
    args.swarm = Some(registered);
    if !registered {
        if args.swarm_spec.is_some() {
            warn_unused_swarm_spec();
        }
        return;
    }
    let swarm = swarm_setup(args.swarm_spec.as_deref());
    (args.swarm_limits, args.swarm_preset) = swarm.unwrap_or_else(|e| {
        eprintln!("[ERROR] {e}");
        std::process::exit(agentkit::ExitCode::ContextError.code());
    });
}

/// Does a run with these options have the `swarm` tool?
pub(super) fn uses_swarm(args: &Args) -> bool {
    swarm_selected(args) && super::aufbau::swarm_active(args) && !super::aufbau::selects_demo(args)
}

/// What the `swarm` tool is registered with: its limits and what `--swarm-spec`
/// prescribes.
pub(super) type SwarmSetup = (
    agentkit_swarm::SwarmLimits,
    Option<agentkit_swarm::SwarmPreset>,
);

pub(super) fn warn_unused_swarm_spec() {
    eprintln!("[WARN] --swarm-spec has no effect: this run has no 'swarm' tool");
}

pub(super) fn swarm_setup(spec: Option<&str>) -> Result<SwarmSetup, String> {
    let limits = agentkit_app::configured_swarm_limits()?;
    let preset = spec
        .map(|path| agentkit_app::load_swarm_preset(path, &limits))
        .transpose()?;
    Ok((limits, preset))
}

/// Does the tool selection leave `swarm` in? `--tools` counts in every frontend,
/// the TUI included.
fn swarm_selected(args: &Args) -> bool {
    args.tools.as_deref().is_none_or(|list| {
        agentkit::parse_tools_field(Some(list))
            .is_some_and(|names| names.iter().any(|n| n == "swarm"))
    })
}

/// `--graph` in einem Build ohne Feature `graph`: Warnung statt Abbruch.
#[cfg(not(feature = "graph"))]
pub(super) fn warne_graph_ohne_feature() {
    eprintln!(
        "[WARN] --graph ignoriert — Binary ohne Feature `graph` gebaut \
         (cargo build --features graph)."
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_start_without_a_task_at_a_terminal_is_a_session() {
        let cases: [(&[&str], bool, bool); 9] = [
            (&[], true, true),
            (&[], false, false),
            (&["hi"], true, false),
            (&["-p"], true, false),
            (&["--each"], true, false),
            (&["-f", "a.txt"], true, false),
            (&["--image", "a.png"], true, false),
            (&["--repl", "hi"], false, true),
            (&["--tui"], true, true),
        ];
        for (argv, stdin_is_tty, session) in cases {
            let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            let args = Args::parse(&argv);
            assert_eq!(is_session(&args, stdin_is_tty), session, "{argv:?}");
        }
    }

    #[test]
    fn the_tools_list_decides_about_the_swarm_in_the_tui_too() {
        for tui in [false, true] {
            for (tools, selected) in [
                (None, true),
                (Some("read_file, swarm"), true),
                (Some("read_file, grep"), false),
            ] {
                let mut args = Args::parse(&[]);
                args.tools = tools.map(str::to_string);
                args.tui = tui;
                assert_eq!(swarm_selected(&args), selected, "{tools:?}, tui: {tui}");
            }
        }
    }
}
