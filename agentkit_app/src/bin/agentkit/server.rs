//! agentkit als Server: `mcp-serve` (MCP über stdio) und `acp` (Editoren).

use std::path::Path;
use std::sync::Arc;

use agentkit::coding::ApproveFn;
use agentkit::{classify_outcome, Agent, ExitCode, ToolRegistry};
use agentkit_app::acp_netz;

use super::args::nimm_option;

use super::aufbau::{
    apply_hooks_flag, apply_model_override, build_agent, build_llm, build_mcp_hub,
    graph_session_end, resolve_graph,
};
use super::ausfuehren::{run_task, TokenBudget};
use super::freigabe::policy_ohne_rueckfrage;
use super::render::Renderer;
use super::{install_ctrlc_handler, start, Pal, VERSION};

fn reject_image_flag(args: &super::Args) {
    if !args.images.is_empty() {
        super::args::exit_usage_error(
            "--image is for one-shot prompts. Send images in ACP prompt blocks.",
        );
    }
}

/// `agentkit mcp-serve [--expose-tools] [OPTIONEN]`: agentkit als MCP-Server
/// auf stdio. Standardmäßig EIN Tool — `agentkit`, das einen Auftrag an einen
/// frisch gebauten Coding-Agenten delegiert. `--expose-tools` stellt zusätzlich
/// dessen Werkzeuge direkt bereit (Sandbox, Git, mit `--graph` der Graph).
pub(super) fn run_mcp_serve(
    rest: &[String],
    command: Option<&serde_json::Value>,
) -> std::io::Result<()> {
    let expose = rest.iter().any(|a| a == "--expose-tools");
    let rest: Vec<String> = rest
        .iter()
        .filter(|a| *a != "--expose-tools")
        .cloned()
        .collect();
    let mut args = start::args_aus_argv(&rest, command);
    reject_image_flag(&args);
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
            let agent = build_agent(&delegate_args, pal, hub.clone(), Some(approve.clone())).agent;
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
            let (_, final_, hard_error, _, _) = run_task(
                agent,
                (&task, Default::default()),
                &mut renderer,
                None,
                agentkit::strategy::TurnSource::Model(delegate_args.run_strategy),
                &TokenBudget::new(delegate_args.token_limit),
                None,
            );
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
    let result = agentkit::mcp_server::serve(
        &registry,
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
    // Vor dem allgemeinen Parser: die drei Optionen gibt es nur hier.
    let mut nimm = |name: &str| nimm_option(&mut rest, name).unwrap_or_else(|e| abbruch(e));
    let (listen, connect, dir) = (nimm("--listen"), nimm("--connect"), nimm("--dir"));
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

    let args = start::args_aus_argv(&rest, command);
    reject_image_flag(&args);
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
    let factory: agentkit::acp::AgentFactory = Arc::new(
        move |cwd: &str, frage: ApproveFn| -> Result<Agent, String> {
            let mut sitzung = args.clone();
            sitzung.workspace = cwd.to_string();
            // Je Sitzung: das Projekt-Bundle hängt am Arbeitsverzeichnis, das
            // der Editor nennt.
            resolve_graph(&mut sitzung, false);
            let policy = policy_ohne_rueckfrage(args.yes);
            let approve: ApproveFn = Arc::new(move |cmd: &str| policy(cmd) || frage(cmd));
            let mut agent = build_agent(&sitzung, Pal::plain(), hub.clone(), Some(approve)).agent;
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
            Ok(agent)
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
        acp_netz::listen_with_images(listener, token, wurzel, strategy, VERSION, factory, images);
        return Ok(());
    }
    agentkit::acp::serve_with_options(
        factory,
        strategy,
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        VERSION,
        agentkit::acp::ServerOptions {
            images,
            ..Default::default()
        },
    );
    Ok(())
}
