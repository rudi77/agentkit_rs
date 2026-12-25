//! agentkit als Server: `mcp-serve` (MCP über stdio) und `acp` (Editoren).

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use agentkit::coding::ApproveFn;
use agentkit::{classify_outcome, Agent, ExitCode, ToolRegistry};
use agentkit_app::acp_netz;

use super::args::{exit_usage_error, meta_option_pos, nimm_option, parse_duration};
use super::aufbau::{
    apply_hooks_flag, apply_model_override, build_agent, build_llm, build_mcp_hub,
    graph_session_end, resolve_graph, try_build_agent,
};
use super::ausfuehren::{run_task, TokenBudget};
use super::freigabe::policy_ohne_rueckfrage;
use super::render::Renderer;
use super::sitzung::restore_history;
use super::{install_ctrlc_handler, start, Pal, CURRENT_CANCEL, INT_COUNT, VERSION};

/// `agentkit acp` over stdio: the end of stdin stops the current run.
pub(super) const CANCEL_ON_DISCONNECT: &str = "--cancel-on-disconnect";

/// `agentkit acp`: how long a permission request waits for its answer.
pub(super) const PERMISSION_TIMEOUT: &str = "--permission-timeout";

/// These options belong to a single run. A server has to refuse them: it would
/// run without the limit, the file or the copy the user has asked for. The chat
/// gateway asks here too, before it starts its servers.
pub(super) fn check_single_run_options(args: &super::Args) -> Result<(), String> {
    if !args.images.is_empty() {
        return Err(
            "--image is for one-shot prompts. Send images in ACP prompt blocks or in the chat."
                .to_string(),
        );
    }
    let promises = super::pipe::one_shot_promises(args);
    if !promises.is_empty() {
        return Err(format!(
            "{} works only in a one-shot run, not on a server (acp, mcp-serve, gateway).",
            promises.join(", ")
        ));
    }
    let name = if args.timeout.is_some() {
        "--timeout (or \"timeout\" in a profile)"
    } else if args.trace.is_some() {
        "--trace"
    } else if args.usage_file.is_some() {
        "--usage-file"
    } else {
        return Ok(());
    };
    Err(format!(
        "{name} has no effect on a server (acp, mcp-serve, gateway). A limit for each \
         task is --token-limit."
    ))
}

fn reject_single_run_options(args: &super::Args) {
    if let Err(e) = check_single_run_options(args) {
        exit_usage_error(&e);
    }
}

/// Direct tool access and publication of skill text are separate opt-ins.
pub(super) fn run_mcp_serve(
    rest: &[String],
    command: Option<&serde_json::Value>,
) -> std::io::Result<()> {
    let mut rest = rest.to_vec();
    let mut take_flag = |flag| {
        let mut found = false;
        while let Some(pos) = meta_option_pos(&rest, flag) {
            rest.remove(pos);
            found = true;
        }
        found
    };
    let expose = take_flag("--expose-tools");
    let publish = take_flag("--expose-skills");
    let mut args = start::args_aus_argv(&rest, command, |_| ());
    reject_single_run_options(&args);
    // Installed skills belong to the delegated agent. Only explicitly
    // selected roots may be read directly by a client.
    let skills = publish.then(|| {
        let dirs = args
            .skills
            .as_deref()
            .filter(|s| s.split(';').any(|p| !p.trim().is_empty()))
            .unwrap_or_else(|| {
                exit_usage_error(
                    "--expose-skills requires --skills DIR or a skills profile setting",
                )
            });
        agentkit::Skills::new(dirs)
    });
    start::resolve_swarm(&mut args);
    resolve_graph(&mut args, false);
    let args = Arc::new(args);
    apply_hooks_flag(&args);
    if !args.yes {
        eprintln!(
            "[INFO] mcp-serve: run_shell läuft nur für Programme aus der allow-Liste — \
             stdin gehört dem Protokoll, eine Rückfrage ist nicht möglich. -y erlaubt alles."
        );
    }
    let pal = Pal::plain();
    let hub = build_mcp_hub(&args, false);
    let approve = policy_ohne_rueckfrage(args.yes);
    let mut registry = if expose {
        build_agent(&args, pal, hub.clone(), Some(approve.clone()))
            .agent
            .tools
    } else {
        ToolRegistry::new()
    };
    let delegate_args = args.clone();
    registry.add(
        "agentkit",
        "Delegiert eine Aufgabe an den agentkit-Coding-Agenten. Er arbeitet \
         selbstständig im Workspace (Dateien lesen/ändern, Shell, Git, Sub-Agenten) \
         und liefert seine abschließende Antwort. Jeder Aufruf beginnt ohne Gedächtnis.",
        serde_json::json!({"type": "object", "properties": {
            "prompt": {"type": "string", "description": "Der Auftrag, vollständig formuliert."}},
            "required": ["prompt"]}),
        move |v: serde_json::Value| {
            let task = v["prompt"].as_str().unwrap_or("").trim().to_string();
            if task.is_empty() {
                return Err("'prompt' fehlt".to_string());
            }
            let agent =
                try_build_agent(&delegate_args, pal, hub.clone(), Some(approve.clone()))?.agent;
            // Die Spur des Agenten geht auf stderr — stdout gehört dem Protokoll.
            let mut renderer = Renderer {
                show_steps: false,
                quiet: false,
                streaming: false,
                pal,
                to_stderr: true,
                md: None,
                spinner: false,
                stream_json: false,
            };
            // Set by the client or by Ctrl-C.
            let cancel =
                agentkit::mcp_server::current_cancel().unwrap_or_else(agentkit::new_cancel);
            *CURRENT_CANCEL.lock().unwrap() = Some(cancel.clone());
            let (_, final_, hard_error, _, _) = run_task(
                agent,
                (&task, Default::default(), Box::new(|| {})),
                &mut renderer,
                None,
                agentkit::strategy::TurnSource::Model(delegate_args.run_strategy),
                &TokenBudget::new(delegate_args.token_limit),
                Some(&cancel),
            );
            *CURRENT_CANCEL.lock().unwrap() = None;
            INT_COUNT.store(0, Ordering::SeqCst);
            let final_ = final_?;
            match classify_outcome(&final_, hard_error) {
                Some(_) => Err(final_),
                None => Ok(final_),
            }
        },
    );
    install_ctrlc_handler();
    // The server is one session: it ends when the client closes stdin.
    let session_hooks = agentkit::WorkspaceHooks::start_session(&args.workspace)?;
    let result = agentkit::mcp_server::serve_with_cancel(
        &registry,
        skills.as_ref(),
        std::io::stdin().lock(),
        std::io::stdout(),
        VERSION,
    );
    session_hooks.session_end();
    result
}

/// `agentkit acp [OPTIONEN]`: agentkit als Agent für Editoren, die das Agent
/// Client Protocol sprechen (z. B. Zed). Jede Editor-Sitzung bekommt ihren
/// eigenen Agenten im Projektverzeichnis des Editors; Shell-Freigaben fragt der
/// Editor (außer bei `-y` bzw. für Programme aus der allow-Liste).
///
/// Ohne weitere Angabe läuft das Protokoll über stdio. `--listen ADDR:PORT`
/// macht daraus einen Server (`-w` ist dann die Wurzel, unter der jede Sitzung
/// arbeitet), `--connect HOST:PORT [--dir PFAD]` die Brücke, die der Editor an
/// seiner Stelle startet — siehe [`agentkit_app::acp_netz`].
///
/// `command` ist das Profil eines eigenen Befehls (`agentkit run NAME acp`) —
/// so bekommt ein Editor z. B. den Dokumentmodus eines Plugins.
pub(super) fn run_acp(rest: &[String], command: Option<&serde_json::Value>) -> std::io::Result<()> {
    let mut rest = rest.to_vec();
    let abbruch = |e: String| -> ! {
        eprintln!("[ERROR] acp: {e}");
        std::process::exit(ExitCode::ContextError.code());
    };
    // Before the general parser: these options exist only here.
    let mut nimm = |name: &str| nimm_option(&mut rest, name).unwrap_or_else(|e| abbruch(e));
    let (listen, connect, dir) = (nimm("--listen"), nimm("--connect"), nimm("--dir"));
    let permission_timeout = nimm(PERMISSION_TIMEOUT).map(|value| {
        parse_duration(&value).unwrap_or_else(|| {
            abbruch(format!(
                "{PERMISSION_TIMEOUT} {value}: not a duration (such as 90s, 10m or 1h)."
            ))
        })
    });
    if permission_timeout.is_some() && connect.is_some() {
        abbruch(format!(
            "{PERMISSION_TIMEOUT} belongs to the server, not to --connect."
        ));
    }
    // Set by the chat gateway: without it, a run would go on unattended after
    // the end of the gateway, and nobody could stop it.
    let pos = meta_option_pos(&rest, CANCEL_ON_DISCONNECT);
    let cancel_on_disconnect = pos.map(|pos| rest.remove(pos)).is_some();
    if listen.is_some() && connect.is_some() {
        abbruch("--listen und --connect schließen sich aus.".to_string());
    }
    if dir.is_some() && connect.is_none() {
        abbruch("--dir gehört zu --connect (beim Server ist -w die Wurzel).".to_string());
    }
    if let Some(addr) = connect {
        // Die Brücke baut keinen Agenten — Modell, Werkzeuge und Freigaben
        // gehören dem Server.
        if !rest.is_empty() {
            abbruch(format!(
                "--connect nimmt außer --dir keine Optionen (zu viel: {}).",
                rest.join(" ")
            ));
        }
        let ergebnis = acp_netz::token_laden().and_then(|token| {
            acp_netz::verbinde(
                &addr,
                &token,
                dir.as_deref(),
                std::io::stdin(),
                std::io::stdout(),
            )
        });
        if let Err(e) = ergebnis {
            eprintln!("[ERROR] acp --connect {addr}: {e}");
            std::process::exit(ExitCode::ApiError.code());
        }
        return Ok(());
    }

    let mut args = start::args_aus_argv(&rest, command, |_| ());
    reject_single_run_options(&args);
    start::resolve_swarm(&mut args);
    // Erst prüfen, dann bauen: ein Server ohne Wurzel oder Port soll nicht
    // erst MCP-Server starten.
    let netz = listen.map(|addr| {
        let wurzel = agentkit::coding::kanonisch(Path::new(&args.workspace))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| abbruch(format!("{} ist kein Verzeichnis.", args.workspace)));
        let listener = std::net::TcpListener::bind(&addr)
            .unwrap_or_else(|e| abbruch(format!("--listen {addr}: {e}")));
        let token = acp_netz::token_laden_oder_anlegen().unwrap_or_else(|e| abbruch(e));
        (listener, wurzel, token, args.yes)
    });
    apply_hooks_flag(&args);
    let hub = build_mcp_hub(&args, false);
    let strategy = args.run_strategy;
    // ACP initializes before the first session. Use the same offline provider
    // selection as the session factory, including automatic fallback to demo.
    apply_model_override(&args);
    let (_, label) = build_llm(
        &args.provider,
        args.demo,
        None,
        args.reasoning_effort.as_deref(),
    );
    let images = !label.starts_with("demo");
    let options = agentkit::acp::ServerOptions {
        images,
        cancel_on_disconnect,
        permission_timeout,
        stored_sessions: true,
    };
    let factory: agentkit::acp::SessionFactory = Arc::new(
        move |session: agentkit::acp::SessionRequest| -> Result<(Agent, Option<PathBuf>), String> {
            let frage = session.approve;
            let mut sitzung = args.clone();
            sitzung.workspace = session.cwd.to_string();
            // The file decides where the context, the working scope of the
            // graph and the history of this session are, as in the REPL.
            let file = agentkit::session_path(session.cwd, session.id);
            if session.resume && !file.as_ref().is_some_and(|file| file.is_file()) {
                return Err(format!(
                    "There is no stored session '{}' for this directory.",
                    session.id
                ));
            }
            sitzung.session = file.as_ref().map(|f| f.to_string_lossy().into_owned());
            // Je Sitzung: das Projekt-Bundle hängt am Arbeitsverzeichnis, das
            // der Editor nennt.
            resolve_graph(&mut sitzung, false);
            let policy = policy_ohne_rueckfrage(args.yes);
            let approve: ApproveFn = Arc::new(move |cmd: &str| policy(cmd) || frage(cmd));
            let mut agent =
                try_build_agent(&sitzung, Pal::plain(), hub.clone(), Some(approve))?.agent;
            if let Some(path) = sitzung.session.as_deref().filter(|_| session.resume) {
                // Unlike `load_session`: a damaged file must not be
                // overwritten by an empty history.
                restore_history(&mut agent, path)?;
            }
            agent.turn_token_limit = sitzung.token_limit;
            // Each editor session is a session of its own, in its directory.
            let session_hooks = agentkit::WorkspaceHooks::start_session(&sitzung.workspace)
                .map_err(|e| format!("Could not start hook session: {e}"))?;
            // Schließt der Editor die Verbindung, endet die Sitzung — dann
            // geschieht mit dem Gedächtnis dasselbe wie am Ende einer
            // REPL-Sitzung.
            agent.on_session_end = Some(Arc::new(move |agent: &Agent| {
                graph_session_end(&sitzung, Pal::plain(), agent);
                session_hooks.session_end();
            }));
            Ok((agent, file))
        },
    );
    if let Some((listener, wurzel, token, yes)) = netz {
        let adresse = listener.local_addr()?;
        eprintln!(
            "[INFO] acp: lauscht auf {adresse}, Wurzel {}",
            wurzel.display()
        );
        match acp_netz::token_datei().filter(|_| std::env::var_os(acp_netz::TOKEN_ENV).is_none()) {
            Some(datei) => eprintln!("[INFO] acp: Token in {}", datei.display()),
            None => eprintln!("[INFO] acp: Token aus {}", acp_netz::TOKEN_ENV),
        }
        if !adresse.ip().is_loopback() {
            eprintln!(
                "[WARN] acp: {adresse} ist von anderen Rechnern erreichbar, und die Verbindung \
                 ist unverschlüsselt — Token und Sitzung laufen im Klartext. Nur in einem VPN \
                 oder vertrauten Netz betreiben."
            );
        }
        if yes {
            eprintln!("[WARN] acp: -y gilt für jede Verbindung — run_shell läuft ohne Rückfrage.");
        }
        acp_netz::listen(listener, token, wurzel, strategy, VERSION, factory, options);
        return Ok(());
    }
    agentkit::acp::serve_sessions(
        factory,
        strategy,
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        VERSION,
        options,
    );
    Ok(())
}
