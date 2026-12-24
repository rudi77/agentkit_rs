//! Den Agenten bauen: Modell, MCP-Hub, Werkzeuge, Wissensgraph und
//! Kontext-Management.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::coding::{ApproveFn, CodingTools};
use agentkit::demo::demo_tools;
use agentkit::{
    build_coding_agent, Agent, AgentRole, CodingAgentConfig, Llm, McpHub, Plan, Skills, Strategy,
    ToolRegistry,
};

use super::args::Args;
use super::freigabe::{confirm_shell, Permissions};
use super::pipe::{load_schema, model_from_label};
use super::terminal::eprintln;
use super::{start, Pal, BUILT_MODEL};

/// Legt `--hooks FILE` als `AGENTKIT_HOOKS` in die Umgebung — daraus lesen
/// alle Bauwege der Coding-Tools (siehe `agentkit::hooks`).
pub(super) fn apply_hooks_flag(args: &Args) {
    if let Some(hooks) = args.hooks.as_deref() {
        // Absolut machen: der Workspace (`-w`) ist nicht das Verzeichnis, in
        // dem der Nutzer den Pfad getippt hat.
        let pfad = std::fs::canonicalize(hooks).unwrap_or_else(|_| PathBuf::from(hooks));
        if !pfad.is_file() {
            eprintln!("[WARN] --hooks: Datei nicht gefunden ({hooks})");
        }
        std::env::set_var(agentkit::HOOKS_ENV, pfad);
    }
}

/// `--sandbox` (#87, see `agentkit::sandbox`): taken out of `argv` before
/// anything else reads it, also before the resolution of a custom command
/// (`agentkit --sandbox run NAME`), and passed on as `AGENTKIT_SANDBOX=1` like
/// `--hooks`, so every build path of the coding tools (REPL, TUI, `work`,
/// `acp`, `mcp-serve`) gets it. Set before the loaders, so a `.env` cannot
/// switch it off. `--sandbox-no-tcp` (#312) works the same way through
/// `AGENTKIT_SANDBOX_NO_TCP=1`, which implies the sandbox.
///
/// Not in the option table: both options are gone before the parser runs. The
/// help and the completions list them by hand.
pub(super) fn apply_sandbox_flag(argv: &mut Vec<String>) {
    if take_sandbox_flag(argv) {
        std::env::set_var(agentkit::sandbox::SANDBOX_ENV, "1");
    }
    if take_flag(argv, "--sandbox-no-tcp") {
        std::env::set_var(agentkit::sandbox::NO_TCP_ENV, "1");
    }
}

/// A requested sandbox (flag or variable) that cannot be enforced, or that
/// would have no effect, ends the start with exit 3, like an invalid option:
/// never a run without it.
pub(super) fn check_sandbox(argv: &[String]) {
    if !agentkit::sandbox::requested() {
        return;
    }
    let result = match sandbox_problem(argv) {
        Some(problem) => Err(problem),
        None => agentkit::sandbox::check(),
    };
    if let Err(e) = result {
        eprintln!("[ERROR] {e}");
        std::process::exit(agentkit::ExitCode::ContextError.code());
    }
}

/// A combination in which a requested sandbox would silently do nothing.
/// `acp --connect` is only the bridge to a server that runs the agent and
/// its shells; the sandbox belongs on that server.
fn sandbox_problem(argv: &[String]) -> Option<String> {
    let flag = if agentkit::sandbox::no_tcp_requested() {
        "--sandbox-no-tcp"
    } else {
        "--sandbox"
    };
    sandbox_problem_for(argv, flag)
}

/// [`sandbox_problem`] with the requested option passed in, for its message.
fn sandbox_problem_for(argv: &[String], flag: &str) -> Option<String> {
    let acp_bridge = argv.first().map(String::as_str) == Some("acp")
        && argv
            .iter()
            .take_while(|a| *a != "--")
            .any(|a| a == "--connect" || a.starts_with("--connect="));
    acp_bridge.then(|| {
        format!(
            "{flag} has no effect on `acp --connect`: the bridge runs no shell. Start the \
             server (`agentkit acp --listen ...`) with {flag} instead."
        )
    })
}

/// Removes every `--sandbox`, see [`take_flag`].
fn take_sandbox_flag(argv: &mut Vec<String>) -> bool {
    take_flag(argv, "--sandbox")
}

/// Removes every `flag` that stands as an option; `true` if there was one.
/// Behind `--` or as the value of another option it is prompt text and stays.
fn take_flag(argv: &mut Vec<String>, flag: &str) -> bool {
    let mut found = false;
    while let Some(pos) = super::args::meta_option_pos(argv, flag) {
        argv.remove(pos);
        found = true;
    }
    found
}

/// `(--skills, --agents)` samt allem Installierten (`packages::installed_dirs`).
/// Unter `--tools` nur das Ausdrückliche: dann ist der Lauf ein Werkzeug in
/// einer Pipeline, und ein Skill-Hinweis im Prompt würde ihn verändern —
/// dieselbe Regel wie beim Kontext-Management.
///
/// Der Befehl eines Plugins sieht von den installierten Skills nur die seines
/// Plugins: ein Befehl für Dokumente soll dem Modell keine Coding-Skills
/// anbieten.
fn with_installed(args: &Args) -> (Option<String>, Option<String>) {
    if args.tools.is_some() {
        return (args.skills.clone(), args.agents.clone());
    }
    agentkit_app::packages::installed_dirs(
        args.skills.as_deref(),
        args.agents.as_deref(),
        args.agents_only,
        agentkit::config_dir().as_deref(),
        args.plugin_dir.as_deref().map(Path::new),
    )
}

// --------------------------------------------------------------------- Setup

/// Vererbt den CLI-Wert an gestartete Prozesse.
pub(super) fn apply_reasoning_effort(args: &Args) {
    if let Some(effort) = &args.reasoning_effort {
        std::env::set_var("OPENAI_REASONING_EFFORT", effort);
    }
}

/// `--wire-api` schlägt `OPENAI_WIRE_API` aus Umgebung, `.env` und Config —
/// und gilt so auch für Sub-Agenten, `/model` und gestartete Prozesse.
pub(super) fn apply_wire_api(args: &Args) {
    if let Some(wire) = &args.wire_api {
        std::env::set_var("OPENAI_WIRE_API", wire);
    }
}

/// Fail before provider auto-selection could silently switch providers
/// or fall back to demo on a bad wire format or request option.
#[cfg(feature = "openai")]
pub(super) fn exit_on_wire_api_error(provider: &str) {
    if let Err(e) = wire_api_error(provider) {
        eprintln!("[ERROR] {e}");
        std::process::exit(agentkit::ExitCode::ContextError.code());
    }
}

/// The check behind [`exit_on_wire_api_error`], without exiting: `Err` carries
/// the message (without the `[ERROR]` prefix). Used by `agentkit work`, whose
/// library reports the error itself.
#[cfg(feature = "openai")]
pub(super) fn wire_api_error(provider: &str) -> Result<(), String> {
    let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.trim().is_empty());
    let selected = match provider {
        "auto" if set("AZURE_OPENAI_API_KEY") => "azure",
        "auto" if set("OPENAI_API_KEY") || set("OPENAI_BASE_URL") => "openai",
        "auto" if set("ANTHROPIC_API_KEY") => "anthropic",
        other => other,
    };
    match selected {
        "azure" => agentkit::WireApi::from_env()?.check_azure()?,
        "openai" => {
            agentkit::WireApi::from_env()?;
        }
        "openai/responses" => agentkit::WireApi::from_env()?.check_responses_provider()?,
        _ => {}
    }
    agentkit::llm::validate_request_env(selected)
}

/// `--model NAME` mit einem Namen aus dem `models`-Block der `config.json`:
/// der Eintrag bestimmt Anbieter UND Modell. Jeder andere Name bleibt, was er
/// war — der rohe Modellname für den gewählten Anbieter.
pub(super) fn use_configured_model(args: &mut Args, models: &[agentkit::ModelEntry]) {
    let Some(entry) = args
        .model
        .as_deref()
        .and_then(|name| models.iter().find(|m| m.name == name.trim()))
    else {
        return;
    };
    args.provider = entry.provider.clone();
    args.model = Some(entry.model.clone());
}

/// Bildet `--model NAME` auf die Umgebungsvariable ab, aus der `build_llm` das
/// Modell ohnehin liest — je nach Anbieter `AZURE_OPENAI_DEPLOYMENT`,
/// `OPENAI_MODEL` oder `ANTHROPIC_MODEL`. Kein zweites Modell-Konzept: genau so verfährt schon
/// `~/.agentkit/config.json`. Bei `auto` wird beides gesetzt, damit der Name
/// greift, egal welcher Anbieter gewinnt.
pub(super) fn apply_model_override(args: &Args) {
    let Some(name) = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    else {
        return;
    };
    match args.provider.as_str() {
        "azure" => std::env::set_var("AZURE_OPENAI_DEPLOYMENT", name),
        "openai" | "openai/responses" => std::env::set_var("OPENAI_MODEL", name),
        "anthropic" => std::env::set_var("ANTHROPIC_MODEL", name),
        _ => {
            std::env::set_var("AZURE_OPENAI_DEPLOYMENT", name);
            std::env::set_var("OPENAI_MODEL", name);
            std::env::set_var("ANTHROPIC_MODEL", name);
        }
    }
}

/// `schema`: ein Antwort-Schema, das der Anbieter selbst erzwingen soll
/// (`--schema`/`--check`, nur wenn [`agentkit::schema::native_compatible`]).
#[cfg_attr(not(feature = "openai"), allow(unused_variables))]
pub(super) fn build_llm(
    provider: &str,
    force_demo: bool,
    schema: Option<&serde_json::Value>,
    reasoning_effort: Option<&str>,
) -> (Arc<dyn Llm>, String) {
    if force_demo || provider == "demo" {
        return agentkit::demo::build_llm(true);
    }
    #[cfg(feature = "openai")]
    exit_on_wire_api_error(provider);
    #[cfg(feature = "openai")]
    if agentkit::demo::NAMED_PROVIDERS.contains(&provider) {
        match agentkit::demo::build_llm_provider(provider, schema, reasoning_effort) {
            Ok(gebaut) => return gebaut,
            Err(e) => melde_provider_rueckfall(provider, &e),
        }
    }
    // auto (oder Feature `openai` aus): Azure -> OpenAI -> Anthropic -> Demo.
    agentkit::demo::build_llm_for_cli(false, schema, reasoning_effort)
}

/// Der ausdrücklich gewählte Anbieter ist nicht eingerichtet — interaktiv geht
/// es mit der automatischen Auswahl weiter (Einsteiger sollen etwas sehen),
/// aber nicht kommentarlos.
#[cfg(feature = "openai")]
fn melde_provider_rueckfall(provider: &str, grund: &str) {
    eprintln!(
        "[WARN] Anbieter »{provider}« ist nicht eingerichtet ({grund}) — weiter mit der \
         automatischen Auswahl, ohne anderen Anbieter im DEMO-MODUS (geskriptete \
         Antworten, kein echtes Modell). Einrichten: agentkit config init"
    );
}

/// Was dem AUSDRÜCKLICH gewählten Anbieter fehlt — `None`, wenn er nutzbar
/// ist oder keiner verlangt wurde (`auto`, `demo`).
pub(super) fn provider_luecke(provider: &str) -> Option<String> {
    if !agentkit::demo::NAMED_PROVIDERS.contains(&provider) {
        return None;
    }
    #[cfg(feature = "openai")]
    {
        match provider {
            "azure" => agentkit::azure_from_env().err(),
            "openai" => agentkit::openai_from_env().err(),
            "openai/responses" => agentkit::openai_responses_from_env().err(),
            _ => agentkit::anthropic_from_env().err(),
        }
    }
    #[cfg(not(feature = "openai"))]
    {
        Some("this build contains no real provider (built without the feature `openai`)".into())
    }
}

/// Will [`build_llm`] end at the demo model? Then there is no coding agent and
/// no `swarm` tool.
pub(super) fn selects_demo(args: &Args) -> bool {
    let provider = args.provider.as_str();
    let named = agentkit::demo::NAMED_PROVIDERS
        .contains(&provider)
        .then_some(provider);
    // The automatic selection also follows a named provider that is not set up.
    args.demo
        || provider == "demo"
        || named
            .into_iter()
            .chain(["azure", "openai", "anthropic"])
            .all(|p| provider_luecke(p).is_some())
}

/// Headless abort of the main CLI: ends the run with `ContextError` when
/// [`headless_provider_error`] finds no provider for it.
pub(super) fn exit_if_provider_missing(provider: &str, demo: bool) {
    if let Err(e) = headless_provider_error(provider, demo) {
        eprintln!("[ERROR] {e}");
        std::process::exit(agentkit::ExitCode::ContextError.code());
    }
}

/// A provider named explicitly must be set up. `Err` carries the message
/// (without the `[ERROR]` prefix).
fn provider_missing_error(provider: &str, demo: bool) -> Result<(), String> {
    match (!demo).then(|| provider_luecke(provider)).flatten() {
        Some(reason) => Err(format!(
            "Anbieter »{provider}« ist nicht eingerichtet: {reason}.\n        \
             Einrichten: agentkit config init — oder ausdrücklich --demo für den \
             Demo-Modus."
        )),
        None => Ok(()),
    }
}

/// All a run without a human in front of it checks before it starts, in its
/// order. `agentkit config show` reports the same verdict.
pub(super) fn run_provider_error(provider: &str, demo: bool) -> Result<(), String> {
    headless_provider_error(provider, demo)?;
    #[cfg(feature = "openai")]
    if !demo {
        wire_api_error(provider)?;
    }
    Ok(())
}

/// The provider check of every run without a human in front of it (headless
/// one-shot, `agentkit work run`/`resume`): like [`provider_missing_error`],
/// and `auto` needs a provider it can select too. Its fallback is demo mode,
/// whose scripted answer a script would take for a result with exit 0.
pub(super) fn headless_provider_error(provider: &str, demo: bool) -> Result<(), String> {
    if cfg!(not(feature = "openai")) && !demo && provider != "demo" {
        return Err(
            "No model provider is set up: this build contains none (built without the feature \
             `openai`).\n        Rebuild with it, or pass --demo for scripted answers without a \
             model."
                .to_string(),
        );
    }
    provider_missing_error(provider, demo)?;
    if demo || provider != "auto" {
        return Ok(());
    }
    // The candidates of the automatic selection (`agentkit::demo`), in its order.
    let mut gaps = Vec::new();
    for candidate in ["azure", "openai", "anthropic"] {
        match provider_luecke(candidate) {
            Some(reason) => gaps.push(format!("{candidate}: {reason}")),
            None => return Ok(()),
        }
    }
    Err(format!(
        "No model provider is set up ({}).\n        Set one up with 'agentkit config init', or \
         pass --demo for scripted answers without a model.",
        gaps.join("; ")
    ))
}

/// Läuft der Auftrag ohne Menschen davor? Dann wäre eine Demo-Antwort mit
/// Exit 0 ein stiller Fehler in der Pipeline statt einer Einstiegshilfe.
pub(super) fn ist_headless(args: &Args, stdin_is_tty: bool, stdout_is_tty: bool) -> bool {
    args.print_mode
        || args.each
        || args.quiet
        || args.stream_json
        || args.structured()
        || args.output.is_some()
        || !stdin_is_tty
        || !stdout_is_tty
}

/// Das Ergebnis von [`build_agent`]: der Agent plus die Begleitobjekte für die
/// Slash-Befehle und die MCP-Laufzeit-Umschaltung.
pub(super) struct Built {
    pub(super) agent: Agent,
    pub(super) plan: Plan,
    pub(super) skills: Option<Skills>,
    pub(super) roles: Vec<AgentRole>,
    /// Geteilter MCP-Hub (auch fürs `task`-Tool); umschaltbar via `/mcp`.
    pub(super) hub: Arc<McpHub>,
    /// MCP-freie Basis-Registry des Haupt-Agenten (Grundlage fürs Neu-Verdrahten).
    pub(super) mcp_base: ToolRegistry,
    /// Anzeigename des Modells beim Start (`azure:…`, `openai:…`, `demo`).
    pub(super) model_label: String,
    /// Die Hülle um das LLM, die Agent, Sub-Agenten und Schwarm teilen —
    /// `/model NAME` tauscht darin das Ziel.
    pub(super) model: Arc<agentkit::SwitchLlm>,
    /// Freigabe-Regeln dieser Sitzung — geteilt mit dem Approve-Callback.
    pub(super) perms: Arc<Mutex<Permissions>>,
    /// Die Sandbox-Tools — halten die Checkpoints für `/undo`. `None` im
    /// Demo-Zweig: dort gibt es keine schreibenden Werkzeuge.
    pub(super) coding: Option<CodingTools>,
}

/// Baut den MCP-Hub aus `.mcp.json` (explizit via `--mcp-config` oder per Discovery im
/// Workspace/CWD). `--no-mcp` -> leerer Hub (MCP ist sonst auch im Demo-Modus aktiv).
/// `connect_all` (REPL/TUI) verbindet auch deaktivierte Server vor, damit sie später ohne
/// Reconnect zuschaltbar sind; im One-shot (`false`) werden nur die aktiven verbunden.
/// Ergebnisse gehen nach stderr.
pub(super) fn build_mcp_hub(args: &Args, connect_all: bool) -> Arc<McpHub> {
    // MCP ist unabhängig vom LLM — auch im Demo-Modus nutzbar; nur --no-mcp schaltet ab.
    // `--tools none`: auch keine MCP-Werkzeuge — und keine Server starten.
    if args.no_mcp || args.tools_none() {
        return Arc::new(McpHub::empty());
    }
    let hub = match McpHub::from_config(
        &args.workspace,
        args.mcp_config.as_deref(),
        &args.mcp_enable,
        connect_all,
    ) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("[WARN] MCP-Config: {e}");
            McpHub::empty()
        }
    };
    if hub.is_empty() {
        if !args.mcp_enable.is_empty() {
            eprintln!("[WARN] --mcp gesetzt, aber keine MCP-Server geladen.");
        }
        return Arc::new(hub);
    }
    // Zuerst, nicht zwischen den Serverzeilen: eine übernommene Server-Identität
    // ist das Wichtigste an dieser Ausgabe (MCP-Server starten ohne Rückfrage).
    for w in &hub.shadow_warnings {
        eprintln!("[WARN] {w}");
    }
    eprintln!("» MCP: {} Server", hub.servers.len());
    for s in &hub.servers {
        match (&s.client, &s.error) {
            (Some(_), _) => eprintln!(
                "  ⏺ {} — {}{}",
                s.name(),
                agentkit::tool_count_label(s.active_tool_count(), s.tool_count()),
                if s.is_enabled() { ", aktiv" } else { " (aus)" }
            ),
            (None, Some(e)) => eprintln!("  ✖ {} — nicht verbunden: {e}", s.name()),
            (None, None) => {}
        }
        let unbekannt = s.unknown_tools();
        if !unbekannt.is_empty() {
            eprintln!(
                "  [WARN] MCP '{}': unbekannte Tools in 'tools'-Allowlist (Tippfehler?): {}",
                s.name(),
                unbekannt.join(", ")
            );
        }
    }
    Arc::new(hub)
}

/// Builds the agent: the full coding agent (real LLM) or the slim demo agent.
/// The `hub` (MCP) is passed in, so that a one-shot run builds it ONCE and uses
/// it again for its JSON retries (no reconnect per attempt). `approve` replaces
/// the question on stdin, for `mcp-serve` and `acp`, where stdin belongs to the
/// protocol. `None` = the usual question in the terminal.
///
/// A knowledge graph that cannot be opened ends the process; a server that is
/// already answering uses [`try_build_agent`].
pub(super) fn build_agent(
    args: &Args,
    pal: Pal,
    hub: Arc<McpHub>,
    approve: Option<ApproveFn>,
) -> Built {
    try_build_agent(args, pal, hub, approve).unwrap_or_else(|e| start::exit_on_graph_error(e))
}

/// [`build_agent`] for a running server: a knowledge graph that cannot be
/// opened fails this one request, the other sessions go on.
pub(super) fn try_build_agent(
    args: &Args,
    pal: Pal,
    hub: Arc<McpHub>,
    approve: Option<ApproveFn>,
) -> Result<Built, String> {
    build_agent_with(args, pal, hub, approve, None)
}

/// `extras`: the frontend tools if they exist already, `None` = make them here.
fn build_agent_with(
    args: &Args,
    pal: Pal,
    hub: Arc<McpHub>,
    approve: Option<ApproveFn>,
    extras: Option<agentkit_app::FrontendTools>,
) -> Result<Built, String> {
    if args.tools_none() {
        return Ok(build_bare_agent(args, pal));
    }
    let mut built = build_full_agent(args, pal, hub, approve, extras)?;
    if let Some(selection) = args.tools.as_deref() {
        restrict_tools(&mut built, selection);
    }
    Ok(built)
}

/// The agent for the TUI, built like for every other frontend. The terminal
/// belongs to the TUI by now, so the messages become notes. Whatever asks a
/// question or can end the process has to happen before: see `launch_tui`.
#[cfg(feature = "tui")]
pub(super) fn build_for_tui(
    args: &Args,
    approve: ApproveFn,
    extras: agentkit_app::FrontendTools,
) -> agentkit::tui::Startup {
    use agentkit::slash::Tone;

    let (built, messages) = super::terminal::collect_stderr(|| {
        let hub = build_mcp_hub(args, true);
        let mut built = build_agent_with(args, Pal::plain(), hub, Some(approve), Some(extras))
            .expect("only opening the graph can fail, and it is open");
        persist_undo(built.coding.as_ref(), args);
        if let Some(path) = args.session.as_deref() {
            super::sitzung::load_session(&mut built.agent, path);
        }
        built
    });
    let mut notes = Vec::new();
    if args.dry_run {
        notes.push((Tone::Warning, agentkit::app::DRY_RUN_NOTICE.to_string()));
    }
    for message in messages {
        let warning = ["[WARN]", "[ERROR]", "✖"]
            .iter()
            .any(|mark| message.trim_start().starts_with(mark));
        let tone = if warning { Tone::Warning } else { Tone::Muted };
        notes.extend(message.lines().map(|line| (tone, line.to_string())));
    }
    agentkit::tui::Startup {
        agent: built.agent,
        model_label: built.model_label,
        model: Some(built.model),
        hub: built.hub,
        mcp_base: built.mcp_base,
        notes,
        coding: built.coding,
    }
}

/// Gibt eine Statusmeldung beim Bauen nur beim ERSTEN Agenten des Prozesses
/// aus: `--each` und JSON-Wiederholungen bauen viele — dieselben Zeilen
/// hundertfach auf stderr wären nur Rauschen.
static AGENT_ANGEKUENDIGT: AtomicBool = AtomicBool::new(false);

fn announce_once() -> bool {
    !AGENT_ANGEKUENDIGT.swap(true, Ordering::SeqCst)
}

/// Das Schema, das der Anbieter selbst erzwingen soll — `None`, wenn es keins
/// gibt oder die Anbieter es nicht annehmen würden (dann prüft agentkit selbst).
fn native_schema(args: &Args) -> Option<serde_json::Value> {
    let schema = load_schema(args).ok().flatten()?;
    agentkit::schema::native_compatible(&schema).then_some(schema)
}

/// LLM bauen und das Modell (einmal) melden.
fn build_announced_llm(args: &Args, pal: Pal) -> (Arc<agentkit::SwitchLlm>, String) {
    apply_model_override(args);
    let (llm, label) = build_llm(
        &args.provider,
        args.demo,
        native_schema(args).as_ref(),
        args.reasoning_effort.as_deref(),
    );
    if announce_once() {
        eprintln!("{}» Modell: {label}{}", pal.gray, pal.reset);
    }
    let _ = BUILT_MODEL.set(model_from_label(&label));
    (
        Arc::new(agentkit::SwitchLlm::new(llm, label.clone())),
        label,
    )
}

/// `--tools none`: ein reiner Modell-Aufruf — keine Werkzeuge, keine
/// Sandbox, keine Projekt-Instruktionen, keine Rückfrage. Nur der
/// Zusatz-System-Prompt (`--system`/Befehl) bleibt.
fn build_bare_agent(args: &Args, pal: Pal) -> Built {
    let (model, label) = build_announced_llm(args, pal);
    let llm: Arc<dyn Llm> = model.clone();
    let mut builder = Agent::builder(llm.clone())
        .tools(ToolRegistry::new())
        .strategy(Strategy::Plain)
        .max_steps(args.max_steps)
        .connect_retry_budget(agentkit::config::connect_retry_budget());
    if let Some(sys) = args
        .system
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder.system(sys);
    }
    let mut agent = builder.build();
    let hooks = agentkit::WorkspaceHooks::from_env(&args.workspace);
    agent.hooks = (!hooks.is_empty()).then_some(hooks);
    let mut mcp_base = ToolRegistry::new();
    attach_ctx(&mut agent, &mut mcp_base, args, llm, &label);
    Built {
        agent,
        plan: Plan::new(),
        skills: None,
        roles: Vec::new(),
        hub: Arc::new(McpHub::empty()),
        mcp_base,
        model_label: label,
        model,
        perms: Arc::new(Mutex::new(Permissions::aus_umgebung(args.yes))),
        coding: None,
    }
}

/// `--tools NAME,…`: nur diese Werkzeuge behalten. Die Liste versteht dieselbe
/// Schreibweise wie eine Rolle (`read_only`, Claude-Code-Namen wie `Read`).
/// Unbekannte Namen werden gemeldet, nicht still verschluckt.
fn restrict_tools(built: &mut Built, auswahl: &str) {
    let keep = agentkit::parse_tools_field(Some(auswahl)).unwrap_or_default();
    let vorhanden = built.agent.tools.names();
    let unbekannt: Vec<&String> = keep.iter().filter(|n| !vorhanden.contains(n)).collect();
    if !unbekannt.is_empty() && announce_tools_once() {
        eprintln!(
            "[WARN] --tools: unbekannt und ignoriert: {}",
            unbekannt
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    let behalten = move |n: &str| keep.iter().any(|k| k == n);
    built.agent.tools.retain(&behalten);
    built.mcp_base.retain(&behalten);
    // Die Basis hat keine MCP-Tools — `/mcp on|off` brächte sonst alle zurück.
    built.hub.retain_tools(behalten);
}

static TOOLS_GEWARNT: AtomicBool = AtomicBool::new(false);

fn announce_tools_once() -> bool {
    !TOOLS_GEWARNT.swap(true, Ordering::SeqCst)
}

/// Shows which approvals and project instructions hold, once per process, and
/// settles an unconfirmed `allow` of the project first (`interactive`: with a
/// question on the terminal).
pub(super) fn announce_approvals(args: &Args, pal: Pal, interactive: bool) {
    if MELDUNGEN_GEZEIGT.swap(true, Ordering::SeqCst) {
        return;
    }
    // Eine stehende Freigabe muss sichtbar sein — sonst merkt niemand, dass
    // `config.json` hier schon Programme ohne Rückfrage laufen lässt.
    let erlaubt = agentkit::config::allow_liste();
    if !erlaubt.is_empty() {
        eprintln!(
            "{}» Ohne Rückfrage (config.json): {}{}",
            pal.gray,
            erlaubt.into_iter().collect::<Vec<_>>().join(", "),
            pal.reset
        );
    }
    // Sichtbar machen, WELCHE Datei den System-Prompt ergänzt und welche Regeln
    // daraus gelten — eine still wirkende Datei wäre ein Rätsel bei unerwartetem
    // Verhalten, und seit der Standardname `AGENTS.md` gilt, kann sie auch aus
    // einem fremden Repo stammen.
    if args.project_instructions {
        // An `allow` from the project's `AGENTS.md` counts only once confirmed.
        // Settled BEFORE it is loaded, so that this line and the agent see the
        // same. With `-y` the question has no point.
        if !args.yes {
            agentkit::klaere_projekt_allow(&args.workspace, interactive);
        }
        if let Some(instr) = agentkit::load_project_instructions(&args.workspace) {
            for pfad in &instr.sources {
                let groesse = std::fs::metadata(pfad).map(|m| m.len()).unwrap_or(0);
                eprintln!(
                    "{}» Projekt-Instruktionen geladen: {} ({} Bytes){}",
                    pal.gray,
                    pfad.display(),
                    groesse,
                    pal.reset
                );
            }
            if !instr.guardrails.deny.is_empty() {
                eprintln!(
                    "{}»   gesperrt (auch mit -y): {}{}",
                    pal.yellow,
                    instr.guardrails.deny.join(", "),
                    pal.reset
                );
            }
            if !instr.wirksam.allow.is_empty() {
                eprintln!(
                    "{}»   ohne Rückfrage: {}{}",
                    pal.gray,
                    instr.wirksam.allow.join(", "),
                    pal.reset
                );
            }
        }
    }
}

/// The full agent (coding agent or demo) with all tools. `Err` only when the
/// knowledge graph cannot be opened.
fn build_full_agent(
    args: &Args,
    pal: Pal,
    hub: Arc<McpHub>,
    approve: Option<ApproveFn>,
    extras: Option<agentkit_app::FrontendTools>,
) -> Result<Built, String> {
    let (model, label) = build_announced_llm(args, pal);
    let llm: Arc<dyn Llm> = model.clone();
    // `approve` is empty only in the interactive session and in a one-shot run
    // at the terminal; every other way (mcp-serve, acp, `-q`) can ask nobody.
    let interactive = approve.is_none()
        && !ist_headless(
            args,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        );
    announce_approvals(args, pal, interactive);
    let extras = || extras.map_or_else(|| try_frontend_tools(args), Ok);

    // The demo model runs offline but can still use MCP and graph tools.
    if label.starts_with("demo") {
        let mut builder = Agent::builder(llm.clone())
            .tools(demo_tools())
            .strategy(args.strategy)
            .max_steps(args.max_steps);
        if let Some(sys) = args
            .system
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            builder = builder.system(sys);
        }
        let mut agent = builder.build();
        let hooks = agentkit::WorkspaceHooks::from_env(&args.workspace);
        #[cfg(feature = "graph")]
        if let Some(setup) = extras()?.graph {
            let before = agent.tools.names();
            let run = agent.run_handle();
            agentkit_graph::register_federated_graph_tools(&mut agent.tools, setup.federation());
            hooks.wrap_new(&mut agent.tools, &before, &run);
            agent.turn_context = Some(agentkit_app::graph_turn_context(&setup));
        }
        agent.hooks = (!hooks.is_empty()).then_some(hooks);
        let mut mcp_base = agentkit::app::attach_mcp_tools(&mut agent, &hub, args.dry_run);
        attach_ctx(&mut agent, &mut mcp_base, args, llm, &label);
        return Ok(Built {
            agent,
            plan: Plan::new(),
            skills: None,
            roles: Vec::new(),
            hub,
            mcp_base,
            model_label: label,
            model,
            // Im Demo-Zweig gibt es keine Shell — `/permissions` soll trotzdem
            // die Wahrheit sagen, statt `-y` zu unterschlagen.
            perms: Arc::new(Mutex::new(Permissions::aus_umgebung(args.yes))),
            coding: None,
        });
    }

    // Freigabe-Policy steckt im Callback: bei `--yes` immer erlauben, sonst nachfragen.
    let yes = args.yes;
    let notify_on = args.notify;
    // Die Regeln leben in EINEM geteilten Objekt: der Approve-Callback fragt
    // sie, `/permissions` zeigt und ändert sie.
    let perms = Arc::new(Mutex::new(Permissions::aus_umgebung(yes)));
    let perms_cb = perms.clone();
    let approve: ApproveFn = approve.unwrap_or_else(|| {
        Arc::new(move |cmd: &str| confirm_shell(cmd, pal, notify_on, &perms_cb, None))
    });

    // Frontend-eigene Fähigkeiten: das `swarm`-Tool aus agentkit-swarm und die
    // Graph-Tools aus agentkit-graph, plus die Prompt-Zusätze, die dem Modell
    // erklären, wann sie sich lohnen.
    let extras = extras()?;
    // Recall und Tools teilen sich DENSELBEN Store — sonst sähe der Recall
    // nicht, was die Tools in dieser Sitzung schon geschrieben haben.
    #[cfg(feature = "graph")]
    let recall = extras.graph.as_ref().map(agentkit_app::graph_turn_context);
    #[cfg(all(feature = "graph", feature = "ctxman"))]
    let fakten = extras
        .graph
        .as_ref()
        .and_then(agentkit_app::graph_fact_listener);
    let werkzeug_doku = agentkit_app::tool_system(swarm_active(args), graph_active(args));
    let (skills, agents) = with_installed(args);
    let cfg = CodingAgentConfig {
        workspace: &args.workspace,
        strategy: args.strategy,
        max_steps: args.max_steps,
        skills: skills.as_deref(),
        agents: agents.as_deref(),
        agents_only: args.agents_only,
        protect_paths: &args.protect_paths,
        allow_read: &args.allow_read,
        // The executable's memory is the knowledge graph; the library's
        // `LongTermMemory` (remember/recall) stays for library users only.
        memory: None,
        subagents: !args.no_subagents,
        system: args.system.as_deref(),
        tool_system: werkzeug_doku.as_deref(),
        verify: args.verify,
        shell_timeout: args.shell_timeout,
        dry_run: args.dry_run,
        extra_tools: extras.build_with_swarm(args.swarm_limits.clone(), args.swarm_preset.clone()),
        helper_ctx_budget: helper_ctx_budget(args),
        project_instructions: args.project_instructions,
    };
    let (mut agent, plan, skills, roles, mut mcp_base, coding) =
        build_coding_agent(llm.clone(), &cfg, approve, hub.clone());
    attach_ctx(&mut agent, &mut mcp_base, args, llm, &label);
    for dir in &args.add_dirs {
        if let Err(e) = coding.add_dir(dir) {
            eprintln!("{}» --add-dir: {e} — übersprungen{}", pal.yellow, pal.reset);
        }
    }
    #[cfg(not(feature = "graph"))]
    let recall = None;
    agent.turn_context = Some(agentkit::add_dir_turn_context(coding.clone(), recall));
    #[cfg(all(feature = "graph", feature = "ctxman"))]
    if let (Some(listener), Some(context)) = (fakten, &agent.context) {
        context.set_fact_listener(listener);
    }
    Ok(Built {
        agent,
        plan,
        skills,
        roles,
        hub,
        mcp_base,
        model_label: label,
        model,
        perms,
        coding: Some(coding),
    })
}

/// Wie [`AGENT_ANGEKUENDIGT`], für die übrigen Startmeldungen des vollen Agenten.
static MELDUNGEN_GEZEIGT: AtomicBool = AtomicBool::new(false);

/// End of a session for the memory: consolidation (only with `--consolidate`
/// or the config, never in demo mode) and removal of old working scopes. Prints
/// grey lines at most and never fails: a bundle damaged during the session must
/// not end a server that still has other sessions.
#[cfg(feature = "graph")]
pub(super) fn graph_session_end(args: &Args, pal: Pal, agent: &Agent) {
    if !graph_active(args) || args.graph_readonly {
        return;
    }
    let setup = match try_frontend_tools(args) {
        Ok(extras) => extras.graph,
        Err(e) => {
            eprintln!("{}» {e}{}", pal.gray, pal.reset);
            return;
        }
    };
    let Some(setup) = setup else {
        return;
    };
    let will = (args.consolidate || agentkit_app::graph_consolidate_in_config()) && !args.demo;
    let llm = will.then(|| {
        build_llm(
            &args.provider,
            args.demo,
            None,
            args.reasoning_effort.as_deref(),
        )
        .0
    });
    for note in agentkit_app::graph_session_end(&setup, &agent.memory.messages, llm.as_deref()) {
        eprintln!("{}» {note}{}", pal.gray, pal.reset);
    }
}

#[cfg(not(feature = "graph"))]
pub(super) fn graph_session_end(_args: &Args, _pal: Pal, _agent: &Agent) {}

/// Die Startzeile des Gedächtnisses steht nur einmal je Prozess auf stderr.
#[cfg(feature = "graph")]
static GRAPH_GEMELDET: AtomicBool = AtomicBool::new(false);

/// Is the `swarm` tool on in this run? `--no-subagents` wins over `--swarm` and
/// `"swarm": true` in config.json: the flag promises a run without delegation,
/// and a swarm is delegation. Without this the agent just delegated through
/// `swarm` instead of `task` (benchmark report, round 4: 309 `swarm_*` calls).
pub(super) fn swarm_active(args: &Args) -> bool {
    !args.no_subagents && agentkit_app::swarm_enabled(args.swarm)
}

/// [`try_frontend_tools`] for the TUI: an error ends the process.
#[cfg(any(feature = "tui", test))]
pub(super) fn frontend_tools(args: &Args) -> agentkit_app::FrontendTools {
    try_frontend_tools(args).unwrap_or_else(|e| start::exit_on_graph_error(e))
}

/// Builds the frontend's tool bundle: the swarm tool and (with a graph) the
/// graph tools. `Err` when the graph cannot be opened, see
/// [`start::open_graph`].
fn try_frontend_tools(args: &Args) -> Result<agentkit_app::FrontendTools, String> {
    #[allow(unused_mut)]
    #[cfg_attr(not(feature = "graph"), allow(clippy::needless_update))]
    let mut extras = agentkit_app::FrontendTools {
        swarm: swarm_active(args),
        ..Default::default()
    };
    #[cfg(feature = "graph")]
    if let Some(dir) = args.graph.as_deref() {
        let setup = start::open_graph(
            dir,
            &graph_run_id(args),
            args.graph_readonly,
            args.graph_owner_key.as_deref(),
        )?;
        // Einmal je Prozess: `--each` baut viele Agenten.
        if !GRAPH_GEMELDET.swap(true, Ordering::SeqCst) {
            let stats = setup.store.stats();
            eprintln!(
                "» {} — {dir}, Revision {}{}",
                agentkit_app::graph_summary(&setup),
                stats.revision,
                if args.graph_readonly {
                    " (nur lesend)"
                } else {
                    ""
                }
            );
        }
        extras.graph = Some(setup);
    }
    #[cfg(not(feature = "graph"))]
    if args.graph.is_some() {
        start::warne_graph_ohne_feature();
    }
    Ok(extras)
}

/// Scope des vorläufigen Arbeitswissens. An `--session` gebunden, damit ein
/// wiederaufgenommener Lauf seinen Arbeitsstand wiederfindet; sonst pro Prozess.
#[cfg(feature = "graph")]
fn graph_run_id(args: &Args) -> String {
    // Reihenfolge: ausdrücklicher Wunsch > Sitzungsdatei > Notnagel.
    //
    // `--graph-scope` gibt es, weil der Notnagel als Default nicht trug: Er war
    // `pid-<id>`, und Prozess-IDs kollidieren. Im Benchmark-Lauf 2026-08-08
    // verteilten sich 81 Task-Läufe — jeder in einem frischen Container, jeder
    // mit kleiner, vorhersagbarer PID — auf ganze 13 Scopes: `poker`,
    // `book-store`, `bowling` und `dot-dsl` liefen alle als PID 73 und lasen
    // deshalb einander, `grade-school` lief als PID 72 und sah nichts davon.
    // Wer wessen Wissen erbt, war damit ausgelost. Wer Tasks bewusst
    // zusammenschalten will, sagt es jetzt: `--graph-scope lauf-7`.
    if let Some(scope) = args.graph_scope.as_deref().map(str::trim) {
        if !scope.is_empty() {
            return scope.to_string();
        }
    }
    if let Some(stem) = args
        .session
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_stem())
    {
        return stem.to_string_lossy().to_string();
    }
    // Ohne Angabe: EIGENER Scope, nicht der eines fremden Prozesses. Lieber
    // nichts erben als zufällig etwas.
    format!("run-{}-{}", std::process::id(), zeitstempel_suffix())
}

/// Millisekunden seit Epoch als Suffix — genug, um zwei Läufe auf demselben
/// Host auseinanderzuhalten, ohne eine Zufallszahlen-Abhängigkeit einzuführen.
/// Einziger Aufrufer ist [`graph_run_id`], also dasselbe Feature.
#[cfg(feature = "graph")]
fn zeitstempel_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// true ⇔ der Graph ist wirklich aktiv — nach [`resolve_graph`] heißt das:
/// `args.graph` nennt das Projekt-Bundle dieses Laufs.
pub(super) fn graph_active(args: &Args) -> bool {
    cfg!(feature = "graph") && args.graph.is_some()
}

/// Legt EINMAL fest, ob und wo dieser Lauf ein Gedächtnis hat, und schreibt
/// das Ergebnis nach `args.graph`. Danach fragt niemand mehr nach Flags:
/// alles Weitere liest nur noch `args.graph`.
///
/// Reihenfolge: `--no-graph` und eine `--tools`-Auswahl ohne Graph-Tools
/// schalten ab (weder Tools noch Recall); sonst entscheidet
/// [`agentkit_app::choose_graph`] — ausdrückliches `--graph DIR`, Config,
/// Default-Ort samt Vertrauensfrage.
#[cfg(feature = "graph")]
pub(super) fn resolve_graph(args: &mut Args, interaktiv: bool) {
    let tools_wollen_graph = match args.tools.as_deref() {
        None => true,
        Some(auswahl) => agentkit::parse_tools_field(Some(auswahl))
            .unwrap_or_default()
            .iter()
            .any(|name| name.starts_with("graph_")),
    };
    if args.no_graph || !tools_wollen_graph {
        args.graph = None;
        return;
    }
    let wahl = agentkit_app::choose_graph(args.graph.as_deref(), &args.workspace, interaktiv);
    args.graph = wahl.as_ref().map(|w| w.dir.clone());
    args.graph_owner_key = wahl.and_then(|w| w.owner_key);
}

/// Without the feature `graph` there is nothing to decide: [`try_frontend_tools`]
/// reports `--graph`, and `--no-graph` simply holds.
#[cfg(not(feature = "graph"))]
pub(super) fn resolve_graph(_args: &mut Args, _interaktiv: bool) {}

/// Where the `/undo` stack of this interactive run is also kept on disk —
/// `None` = in memory only, exactly as without the feature.
///
/// Opt-in with `"persist_undo": true` in `config.json` (operator decision on
/// #88): the entries are copies of edited files, `.env` included. Bound to the
/// session, because only a resumed session has edits of an earlier process to
/// undo; a run without one says so instead of silently ignoring the switch.
fn undo_dir(args: &Args) -> Option<PathBuf> {
    undo_dir_for(
        agentkit_app::config_bool("persist_undo") == Some(true),
        args,
    )
}

fn undo_dir_for(on: bool, args: &Args) -> Option<PathBuf> {
    if !on {
        return None;
    }
    let Some(session) = args.session.as_deref() else {
        eprintln!("» persist_undo: this run has no session — /undo stays in memory.");
        return None;
    };
    // Copies of sessions that no longer exist go with them.
    agentkit::sweep_checkpoint_dirs(&args.workspace);
    agentkit::checkpoint_dir_for(Path::new(session))
}

/// Turns on the persistent `/undo` stack of an interactive session and reports
/// what it found on stderr.
pub(super) fn persist_undo(coding: Option<&CodingTools>, args: &Args) {
    // Demo mode has no file tools and nothing to undo.
    let Some(coding) = coding else {
        return;
    };
    let (Some(dir), Some(session)) = (undo_dir(args), args.session.as_deref()) else {
        return;
    };
    match coding.persist_checkpoints(&dir, Path::new(session)) {
        Ok(warnings) => {
            for w in warnings {
                eprintln!("[WARN] {w}");
            }
            let n = coding.checkpoint_count();
            if n > 0 {
                eprintln!("» /undo: {n} change(s) restored from an earlier run.");
            }
        }
        Err(e) => eprintln!("[WARN] persist_undo: {e} — /undo stays in memory."),
    }
}

/// Wo der Zustand des Kontext-Managements dieses Laufs liegt.
#[cfg(feature = "ctxman")]
enum CtxZiel {
    /// Kein Kontext-Management.
    Keins,
    /// Nur für diesen Prozess — ein Lauf ohne Sitzung hat nichts fortzusetzen.
    Fluechtig,
    Verzeichnis {
        dir: String,
        /// `--ctx DIR` statt des Default-Orts.
        ausdruecklich: bool,
    },
}

/// Entscheidet über das Kontext-Management: `--ctx DIR` gilt immer. Sonst ist
/// es an, außer mit `--no-ctx`, `"ctx": false` in der Config oder einer
/// `--tools`-Auswahl — eine Stufe mit eigener Werkzeugauswahl ist ein Filter
/// in einer Pipeline, und `expand_context_ref` fiele der Auswahl ohnehin zum
/// Opfer. Mit Sitzung liegt der Zustand neben ihr (und wird mit ihr
/// fortgesetzt), ohne Sitzung lebt er nur für den Lauf.
#[cfg(feature = "ctxman")]
fn ctx_ziel(args: &Args) -> CtxZiel {
    if let Some(dir) = args.ctx.clone() {
        return CtxZiel::Verzeichnis {
            dir,
            ausdruecklich: true,
        };
    }
    if args.no_ctx || args.tools.is_some() || agentkit_app::config_bool("ctx") == Some(false) {
        return CtxZiel::Keins;
    }
    let neben_der_sitzung = args
        .session
        .as_deref()
        .and_then(|pfad| agentkit::context_dir_for(Path::new(pfad)));
    match neben_der_sitzung {
        Some(dir) => {
            // Zustand von Sitzungen, die es nicht mehr gibt, geht mit ihnen.
            agentkit::sweep_context_dirs(&args.workspace);
            CtxZiel::Verzeichnis {
                dir: dir.to_string_lossy().to_string(),
                ausdruecklich: false,
            }
        }
        None => CtxZiel::Fluechtig,
    }
}

/// true ⇔ dieser Lauf hat ein Kontext-Management.
#[cfg(feature = "ctxman")]
fn ctx_aktiv(args: &Args) -> bool {
    !matches!(ctx_ziel(args), CtxZiel::Keins)
}

#[cfg(not(feature = "ctxman"))]
fn ctx_aktiv(_args: &Args) -> bool {
    false
}

/// Mit Kontext-Management bekommt JEDER Helfer (Sub-Agent, Schwarm-Mitglied) einen
/// eigenen, nicht persistenten Kontext. Ohne das hätte der Orchestrator
/// sein Kontext-Management und die Helfer nicht — die Arbeit, die den
/// Kontext wirklich aufbläht, machen aber sie. Enger als das Budget des
/// Haupt-Agenten: ein Helfer erledigt eine abgegrenzte Aufgabe.
fn helper_ctx_budget(args: &Args) -> Option<u32> {
    ctx_aktiv(args).then(|| (args.ctx_budget / 3).max(8_000))
}

/// The options of the context management, the same with and without a state
/// directory. `None` after a message: a policy file that cannot be read never
/// means the default policy, because the user asked for another one.
#[cfg(feature = "ctxman")]
fn ctx_config(args: &Args, label: &str) -> Option<agentkit::ManagedContextConfig> {
    let mut cfg = agentkit::ManagedContextConfig::new("");
    cfg.budget_tokens = args.ctx_budget;
    if let Some(path) = args.ctx_policy.as_deref() {
        match std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).map_err(|e| e.to_string()))
        {
            Ok(overlay) => cfg.policy_overlay = Some(overlay),
            Err(e) => {
                eprintln!("[WARN] --ctx-policy {path}: {e} — ctxman NICHT aktiviert.");
                return None;
            }
        }
    }
    // Separates Compaction-LLM; scheitert der Bau, übernimmt sichtbar das Agent-LLM.
    let provider = if args.demo { "demo" } else { &args.provider };
    match args.ctx_compaction_model.as_deref() {
        Some(name) => match agentkit::compaction_llm_for_provider(name, provider) {
            Ok(cllm) => {
                cfg.compaction_llm = Some(cllm);
                cfg.compaction_model_label = Some(name.to_string());
            }
            Err(e) => eprintln!(
                "[WARN] --ctx-compaction-model {name}: {e} — Compaction läuft über das Agent-LLM."
            ),
        },
        None => cfg.compaction_model_label = Some(label.to_string()),
    }
    Some(cfg)
}

/// Attaches ctxman as the context manager (`--ctx DIR`, feature `ctxman`) through
/// [`agentkit::attach_managed_context`]; only the config (policy file, compaction
/// LLM) and the messages on stderr are made here.
/// `label` ist das Label des Agent-LLM (ehrliches `compaction.model`-Metadatum,
/// solange kein separates Compaction-Modell konfiguriert ist).
#[cfg(feature = "ctxman")]
fn attach_ctx(
    agent: &mut Agent,
    mcp_base: &mut ToolRegistry,
    args: &Args,
    llm: std::sync::Arc<dyn Llm>,
    label: &str,
) {
    let ziel = ctx_ziel(args);
    match &ziel {
        CtxZiel::Keins => return,
        // The state next to a session belongs to its file: without the file (deleted,
        // or never written) this is a new conversation. An explicit `--ctx DIR` is a
        // session of its own and goes on.
        CtxZiel::Verzeichnis {
            dir,
            ausdruecklich: false,
        } => {
            let session = args.session.as_deref().map(Path::new);
            if session.is_some_and(|file| matches!(file.try_exists(), Ok(false))) {
                if let Err(e) = agentkit::ManagedContext::discard_snapshot(Path::new(dir)) {
                    eprintln!("[WARN] --ctx: {dir}: {e}");
                    return;
                }
            }
        }
        _ => {}
    }
    let Some(mut cfg) = ctx_config(args, label) else {
        return;
    };
    let CtxZiel::Verzeichnis { dir, ausdruecklich } = ziel else {
        if let Err(e) = agentkit::attach_ephemeral_context_with(agent, mcp_base, cfg, llm) {
            eprintln!("[WARN] Kontext-Management nicht aktiv: {e}");
        }
        return;
    };
    cfg.state_dir = dir.clone().into();
    match agentkit::attach_managed_context(agent, mcp_base, cfg, llm) {
        // Am Default-Ort still: das Kontext-Management ist dann der Normalfall,
        // keine Meldung wert. `/context` zeigt den Stand.
        Ok(_) if !ausdruecklich => {}
        Ok(info) => {
            eprintln!(
                "» ctxman: Kontext-Management aktiv ({dir}, Budget {}, Tokenizer {})",
                args.ctx_budget, info.tokenizer
            );
            if info.resumed {
                eprintln!(
                    "» ctxman: Session aus Snapshot fortgesetzt — die eingefrorene Policy gilt; \
                     --ctx-policy/--ctx-budget wirken erst auf eine neue Session."
                );
            }
        }
        Err(e) => eprintln!("[WARN] --ctx: {e}"),
    }
}

/// Ohne Feature `ctxman` ist `--ctx` ein sichtbarer No-op (Hinweis statt stillem Ignorieren).
#[cfg(not(feature = "ctxman"))]
fn attach_ctx(
    _agent: &mut Agent,
    _mcp_base: &mut ToolRegistry,
    args: &Args,
    _llm: std::sync::Arc<dyn Llm>,
    _label: &str,
) {
    if args.ctx.is_some() {
        eprintln!("[WARN] --ctx ignoriert — Binary ohne Feature `ctxman` gebaut (cargo build --features ctxman).");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::v;

    /// Without `"persist_undo": true` the undo stack stays in memory, session
    /// or not — the opt-in is the only way to get file copies on disk.
    #[test]
    fn undo_stays_in_memory_without_the_opt_in() {
        let with_session = Args::parse(&v(&["--session", "s.json"]));
        assert_eq!(undo_dir_for(false, &with_session), None);
        assert_eq!(undo_dir_for(false, &Args::parse(&v(&[]))), None);
        // Switched on but without a session: nothing to bind the files to.
        assert_eq!(undo_dir_for(true, &Args::parse(&v(&[]))), None);
    }

    /// The production path end to end, in a throwaway config dir: without
    /// `"persist_undo": true` nothing is written there, with it the edit lands
    /// in the session's checkpoint directory.
    #[test]
    fn persist_undo_writes_only_with_the_opt_in() {
        let home =
            std::env::temp_dir().join(format!("agentkit_persist_home_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let ws = home.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let session = home.join("sessions").join("p-0000abcd").join("s.json");
        let args = Args::parse(&v(&[
            "-w",
            ws.to_str().unwrap(),
            "--session",
            session.to_str().unwrap(),
        ]));
        let previous = std::env::var_os("AGENTKIT_HOME");
        std::env::set_var("AGENTKIT_HOME", &home);

        let off = CodingTools::new(ws.to_str().unwrap(), false);
        persist_undo(Some(&off), &args);
        off.write_file("a.txt", "x").unwrap();
        let off_wrote = home.join("checkpoints").exists();

        std::fs::write(home.join("config.json"), r#"{"persist_undo": true}"#).unwrap();
        let on = CodingTools::new(ws.to_str().unwrap(), false);
        persist_undo(Some(&on), &args);
        on.write_file("b.txt", "y").unwrap();
        let dir = agentkit::checkpoint_dir_for(&session);

        match previous {
            Some(p) => std::env::set_var("AGENTKIT_HOME", p),
            None => std::env::remove_var("AGENTKIT_HOME"),
        }
        drop(on);
        assert!(!off_wrote, "opt-out wrote to the config dir");
        let dir = dir.unwrap();
        assert!(
            dir.starts_with(home.join("checkpoints")),
            "{}",
            dir.display()
        );
        assert!(dir.join(format!("{:020}.json", 0)).exists());
        std::fs::remove_dir_all(&home).ok();
    }

    /// `--sandbox` is taken out wherever it stands as an option, also in
    /// front of a verb's own arguments; as prompt text it stays.
    #[test]
    fn sandbox_flag_is_taken_only_as_an_option() {
        let take = |argv: &[&str]| {
            let mut argv = v(argv);
            let found = take_sandbox_flag(&mut argv);
            (found, argv)
        };
        assert_eq!(take(&["--sandbox", "-p", "x"]), (true, v(&["-p", "x"])));
        assert_eq!(
            take(&["work", "run", "--sandbox", "p"]),
            (true, v(&["work", "run", "p"]))
        );
        assert_eq!(take(&["--sandbox", "x", "--sandbox"]), (true, v(&["x"])));
        assert_eq!(take(&["x"]), (false, v(&["x"])));
        assert_eq!(take(&["--", "--sandbox"]), (false, v(&["--", "--sandbox"])));
        assert_eq!(
            take(&["--system", "--sandbox", "x"]),
            (false, v(&["--system", "--sandbox", "x"]))
        );
        // The rest still parses: the flag never reaches the option table.
        let mut argv = v(&["--sandbox", "-w", "ws", "x"]);
        assert!(take_sandbox_flag(&mut argv));
        assert_eq!(Args::parse(&argv).workspace, "ws");
    }

    /// `--sandbox-no-tcp` is an option of its own under the same rules, and
    /// neither flag is taken for the other.
    #[test]
    fn no_tcp_flag_is_taken_only_as_an_option() {
        let mut argv = v(&["work", "run", "--sandbox-no-tcp", "p"]);
        assert!(!take_sandbox_flag(&mut argv));
        assert!(take_flag(&mut argv, "--sandbox-no-tcp"));
        assert_eq!(argv, v(&["work", "run", "p"]));
        let mut argv = v(&["--sandbox", "--", "--sandbox-no-tcp"]);
        assert!(!take_flag(&mut argv, "--sandbox-no-tcp"));
        assert_eq!(argv, v(&["--sandbox", "--", "--sandbox-no-tcp"]));
    }

    /// `agentkit --sandbox run NAME`: the flag is gone before the custom
    /// command is resolved, so `run NAME` stands first again.
    #[test]
    fn sandbox_flag_before_a_custom_command_keeps_the_command() {
        let mut argv = v(&["--sandbox", "run", "summarize", "x"]);
        assert!(take_sandbox_flag(&mut argv));
        assert_eq!(argv, v(&["run", "summarize", "x"]));
    }

    /// The ACP bridge runs no shell: `--sandbox` there would do nothing.
    #[test]
    fn sandbox_is_refused_on_the_acp_bridge_only() {
        let problem = |argv: &[&str]| sandbox_problem(&v(argv));
        let e = problem(&["acp", "--connect", "host:1"]).unwrap();
        assert!(e.contains("acp --listen"), "{e}");
        assert!(problem(&["acp", "--connect=host:1"]).is_some());
        assert!(problem(&["acp", "--listen", "127.0.0.1:1"]).is_none());
        assert!(problem(&["acp"]).is_none());
        assert!(problem(&["-p", "--", "acp --connect"]).is_none());
        assert!(problem(&["x"]).is_none());
    }

    /// The refusal names the option that was asked for, in both places.
    #[test]
    fn the_acp_bridge_refusal_names_the_requested_option() {
        let argv = v(&["acp", "--connect", "host:1"]);
        for flag in ["--sandbox", "--sandbox-no-tcp"] {
            let e = sandbox_problem_for(&argv, flag).unwrap();
            assert!(e.starts_with(&format!("{flag} has no effect")), "{e}");
            assert!(e.ends_with(&format!("with {flag} instead.")), "{e}");
        }
    }

    /// `--model NAME`: ein Name aus `models` bestimmt Anbieter und Modell,
    /// jeder andere bleibt der rohe Modellname für den gewählten Anbieter.
    #[test]
    fn model_name_aus_der_config_setzt_anbieter_und_modell() {
        let models = vec![agentkit::ModelEntry {
            name: "gross".into(),
            provider: "anthropic".into(),
            model: "claude-opus-5".into(),
        }];
        let mut a = Args::parse(&v(&["--provider", "openai", "--model", "gross", "x"]));
        use_configured_model(&mut a, &models);
        assert_eq!(a.provider, "anthropic");
        assert_eq!(a.model.as_deref(), Some("claude-opus-5"));

        let mut roh = Args::parse(&v(&["--provider", "openai", "--model", "gpt-5", "x"]));
        use_configured_model(&mut roh, &models);
        assert_eq!(roh.provider, "openai");
        assert_eq!(roh.model.as_deref(), Some("gpt-5"));
    }

    /// `--no-subagents` removes the `swarm` tool even when `--swarm` asks for it,
    /// and the system-prompt addendum that explains the tool goes with it.
    #[test]
    fn no_subagents_overrides_swarm() {
        let both = Args::parse(&v(&["--swarm", "--no-subagents", "x"]));
        assert!(!swarm_active(&both));
        assert!(!frontend_tools(&both).swarm);
        let only_swarm = Args::parse(&v(&["--swarm", "x"]));
        assert!(swarm_active(&only_swarm));
        assert!(frontend_tools(&only_swarm).swarm);
    }

    /// Demo-Rückfall nur vor einem Menschen: jede Form von Pipe oder
    /// maschinenlesbarer Ausgabe gilt als headless.
    #[test]
    fn headless_erkennung() {
        let am_terminal = Args::parse(&v(&["hallo"]));
        assert!(!ist_headless(&am_terminal, true, true));
        assert!(ist_headless(&am_terminal, false, true));
        assert!(ist_headless(&am_terminal, true, false));
        assert!(ist_headless(&Args::parse(&v(&["-p", "x"])), true, true));
        assert!(ist_headless(
            &Args::parse(&v(&["--format", "json", "x"])),
            true,
            true
        ));
        // Ohne ausdrücklichen Anbieter gibt es keine Lücke zu melden.
        assert_eq!(provider_luecke("auto"), None);
        assert_eq!(provider_luecke("demo"), None);
    }

    #[cfg(unix)]
    #[test]
    fn demo_blocks_mcp_writes_at_startup_and_after_rewire() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}' ;;
    *'"method":"tools/list"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}' ;;
    *'"method":"tools/call"'*) exit 1 ;;
  esac
done"#;
        let spec = agentkit::McpServerSpec {
            name: "notes".into(),
            command: "sh".into(),
            args: v(&["-c", script]),
            env: Vec::new(),
            disabled: false,
            tools: Vec::new(),
        };
        let hub = Arc::new(McpHub::connect(vec![spec], |_| true, true));
        let mut args = Args::parse(&v(&["--demo", "--dry-run"]));
        args.project_instructions = false;
        let mut built = build_agent(&args, Pal::plain(), hub.clone(), None);
        let name = "mcp__notes__write_note";
        let check = |agent: &Agent| {
            let result = agent.tools.call(name, serde_json::json!({})).unwrap();
            assert!(result.starts_with("[dry-run]"), "{result}");
        };
        check(&built.agent);
        hub.set_enabled("notes", false).unwrap();
        hub.rewire(&mut built.agent, &built.mcp_base);
        assert!(!built.agent.tools.has(name));
        hub.set_enabled("notes", true).unwrap();
        hub.rewire(&mut built.agent, &built.mcp_base);
        check(&built.agent);
    }

    /// #148: `--tools` gilt auch nach `/mcp on|off`. Ein MCP-Server als
    /// `sh`-Skript, der zwei Tools anbietet, zunächst aus.
    #[cfg(unix)]
    #[test]
    fn tools_auswahl_gilt_nach_mcp_umschalten() {
        let skript = r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"tools/list"'*) r='{"tools":[{"name":"a","inputSchema":{"type":"object"}},{"name":"b","inputSchema":{"type":"object"}}]}' ;;
    *) r='{}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done"#;
        let spec = agentkit::McpServerSpec {
            name: "srv".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), skript.to_string()],
            env: Vec::new(),
            disabled: false,
            tools: Vec::new(),
        };
        let hub = Arc::new(McpHub::connect(vec![spec], |_| false, true));
        assert!(hub.servers[0].is_connected(), "{:?}", hub.servers[0].error);
        let llm: Arc<dyn Llm> = Arc::new(agentkit::testing::FakeLlm::new(vec![]));
        let mut agent = Agent::builder(llm.clone()).build();
        let mcp_base = hub.apply(&mut agent);
        let mut built = Built {
            agent,
            plan: Plan::new(),
            skills: None,
            roles: Vec::new(),
            hub: hub.clone(),
            mcp_base,
            model_label: "test".to_string(),
            model: Arc::new(agentkit::SwitchLlm::new(llm, "test")),
            perms: Arc::new(Mutex::new(Permissions::default())),
            coding: None,
        };

        restrict_tools(&mut built, "mcp__srv__a");
        hub.set_enabled("srv", true).unwrap();
        hub.rewire(&mut built.agent, &built.mcp_base);

        assert_eq!(built.agent.tools.names(), ["mcp__srv__a"]);
    }

    #[cfg(feature = "tui")]
    fn tui_startup(args: &Args) -> agentkit::tui::Startup {
        build_for_tui(args, Arc::new(|_| true), frontend_tools(args))
    }

    #[cfg(feature = "tui")]
    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit_app_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(feature = "tui")]
    #[test]
    fn demo_tui_reports_dry_run_and_keeps_it_on_rewire() {
        for dry_run in [false, true] {
            let mut args = Args::parse(&v(&["--demo", "--no-mcp"]));
            args.dry_run = dry_run;
            let mut start = tui_startup(&args);
            let notice = agentkit::app::DRY_RUN_NOTICE;
            assert_eq!(start.notes.iter().any(|(_, t)| t == notice), dry_run);
            let null = serde_json::Value::Null;
            start
                .mcp_base
                .add("write_note", "", null.clone(), |_| Ok("ran".into()));
            start.hub.rewire(&mut start.agent, &start.mcp_base);
            let result = start.agent.tools.call("write_note", null).unwrap();
            assert_eq!(result.starts_with("[dry-run]"), dry_run);
        }
    }

    /// The options reach the coding agent of the TUI, and a loaded session
    /// without a system prompt gets the one of the fresh agent.
    #[cfg(all(feature = "tui", feature = "openai"))]
    #[test]
    fn tui_agent_follows_the_options() {
        let ws = tmp_dir("tui_options");
        let session = ws.join("s.json");
        let mut old = agentkit::ShortTermMemory::new(None);
        old.add_user("alte frage");
        old.save(session.to_str().unwrap()).unwrap();
        // Only builds the client; nothing is sent.
        let previous = std::env::var_os("OPENAI_API_KEY");
        std::env::set_var("OPENAI_API_KEY", "test");
        let build = |extra: &[&str]| {
            let common = ["-w", ws.to_str().unwrap(), "--provider", "openai"];
            let args = [&common[..], &["--no-mcp", "--no-subagents"], extra].concat();
            tui_startup(&Args::parse(&v(&args)))
        };
        let full = build(&[
            "--dry-run",
            "--verify",
            "--session",
            session.to_str().unwrap(),
        ]);
        let read_only = build(&["--tools", "read_only,gibtsnicht"]);
        let short_form = build(&["--tools", "read_only"]);
        let none = build(&["--tools", "none"]);
        match previous {
            Some(key) => std::env::set_var("OPENAI_API_KEY", key),
            None => std::env::remove_var("OPENAI_API_KEY"),
        }

        assert!(full.agent.verify_before_final && full.coding.is_some());
        let call = serde_json::json!({"path": "neu.txt", "content": "hallo"});
        // The base too, from which the MCP panel wires the tools again.
        for tools in [&full.agent.tools, &full.mcp_base] {
            let answer = tools.call("write_file", call.clone()).unwrap();
            assert!(answer.starts_with("[dry-run]"), "{answer}");
        }
        assert!(!ws.join("neu.txt").exists());
        let messages = &full.agent.memory.messages;
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["content"], "alte frage");
        assert!(full
            .notes
            .iter()
            .any(|(_, t)| t.contains("Session geladen")));

        // `read_only` is the short form only on its own; in a list it is unknown.
        for tools in [&read_only.agent.tools, &read_only.mcp_base] {
            assert!(!tools.has("write_file") && !tools.has("run_shell"));
        }
        for tools in [&short_form.agent.tools, &short_form.mcp_base] {
            assert!(tools.has("read_file"));
            assert!(!tools.has("write_file") && !tools.has("run_shell"));
        }
        assert!(none.agent.tools.names().is_empty() && none.mcp_base.names().is_empty());
        std::fs::remove_dir_all(&ws).ok();
    }

    #[cfg(feature = "tui")]
    #[test]
    fn tui_shows_a_broken_mcp_config() {
        let ws = tmp_dir("tui_mcp");
        let config = ws.join("broken.json");
        std::fs::write(&config, "{").unwrap();
        let config = config.to_str().unwrap();
        let start = tui_startup(&Args::parse(&v(&["--demo", "--mcp-config", config])));
        let warned = start.notes.iter().any(|(tone, text)| {
            *tone == agentkit::slash::Tone::Warning && text.contains("broken.json")
        });
        assert!(warned, "{:?}", start.notes);
        std::fs::remove_dir_all(&ws).ok();
    }

    #[cfg(all(feature = "tui", feature = "graph"))]
    #[test]
    fn demo_tui_has_the_system_prompt_and_the_graph() {
        let ws = tmp_dir("tui_demo_graph");
        let mut args = Args::parse(&v(&["--demo", "--no-mcp", "--system", "Be brief."]));
        args.graph = Some(ws.join("graph").to_str().unwrap().to_string());
        let start = tui_startup(&args);
        let system = start.agent.memory.messages[0]["content"].as_str().unwrap();
        assert!(system.contains("Be brief."), "{system}");
        assert!(start.agent.tools.has("graph_search"));
        assert!(start.agent.turn_context.is_some());
        std::fs::remove_dir_all(&ws).ok();
    }
}
