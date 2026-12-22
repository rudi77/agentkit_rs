//! agentkit TUI — ein interaktives Terminal-UI im Look-and-Feel der Google
//! Antigravity CLI (`agy`).
//!
//! Liegt als Library-Modul vor (Feature `tui`), damit die Executable `agentkit`
//! (`--tui`) es starten kann. Der Agent läuft in einem
//! Worker-Thread und publiziert [`AgentEvent`]s auf einen [`EventBus`]; das UI ist
//! genau ein weiterer Consumer dieses Stroms und rendert die Events live.
//!
//! Architektur (ohne async-Runtime, nur `ratatui` + re-exportiertes `crossterm`):
//! - [`theme`]: Antigravity-Farbpalette, Themes (`/theme`) und Tipps (`/tips`).
//! - [`input`]: Mehrzeiliger Eingabepuffer, Prompt-Historie, Windows-Paste-Erkennung.
//! - [`autocomplete`]: Schwebende `/`-Befehls- und `@`-Datei-Popups sowie Git-Helfer.
//! - [`markdown`]: Willkommens-Banner, Markdown, Code-/JSON-/Diff-Highlighting, Tools.
//! - [`render`]: Rahmenloses Cockpit-Layout, Composer, Statuszeile und Modals.

mod autocomplete;
mod input;
mod markdown;
mod render;
mod theme;
mod transcript;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::style::Color;
use ratatui::text::{Line, Span};
use ratatui::{DefaultTerminal, Frame};

use crate::coding::ApproveFn;
use crate::demo::{build_llm, demo_tools};
use crate::events::{AgentEvent, EventData};
use crate::memory::one_line;
use crate::{
    build_coding_agent, context_report, new_cancel, render_steps, Agent, Cancel, CodingAgentConfig,
    EventBus, McpHub, Strategy, ToolRegistry,
};

use self::autocomplete::{
    collect_git_diff, compute_popup, detect_git_branch, scan_workspace_files, shorten_workspace,
    AutocompletePopup, PopupKind, BUILTIN_SLASH, TUI_ALIASES,
};
use self::input::{
    coalesce_paste, ist_altgr_zeichen, ist_tastendruck, InputBuffer, PromptHistory, MAX_BURST,
    PASTE_NACHLAUF,
};
use self::markdown::{
    args_kurz, bericht_zeilen, context_lines, ergebnis_kurz, error_line, help_lines,
    nachrichten_zeilen, note_line, plan_fortschritt_line, plan_lines, render_markdown_block,
    session_lines, shell_output_lines, step_line, thinking_line, tool_line, toolcall_lines,
    toolresult_lines, turn_lines, user_lines, ToolStatus,
};
use self::render::{draw_app, APPROVAL_CHOICES};
use self::theme::{bold, fg, Theme, ThemeKind};
use self::transcript::Transcript;

/// Ein Slash-Befehl, den nicht das TUI selbst kennt, sondern das Frontend
/// mitbringt — dieselbe Idee wie [`crate::ExtraTools`] für Werkzeuge. Heute
/// `/graph`: der Kern kennt den Wissensgraphen nicht.
#[derive(Clone)]
pub struct TuiCommand {
    /// Ohne führenden Schrägstrich, z. B. `graph`.
    pub name: String,
    /// Eine Zeile für `/help` und Autocomplete.
    pub help: String,
    /// Bekommt die Wörter nach dem Befehl und liefert den anzuzeigenden Text.
    pub run: TuiCommandFn,
}

/// Die Funktion hinter einem [`TuiCommand`].
pub type TuiCommandFn = Arc<dyn Fn(&[&str]) -> String + Send + Sync>;

/// Konfiguration fürs TUI (vom CLI befüllt).
pub struct TuiConfig {
    pub strategy: Strategy,
    /// Wie ein Auftrag ausgeführt wird (`-s plan_execute` → Phasen-Treiber,
    /// siehe [`crate::strategy`]); `strategy` bleibt das Preamble der Läufe.
    pub run_strategy: crate::RunStrategy,
    pub force_demo: bool,
    /// `azure` | `openai` | `openai/responses` | `anthropic` legt den Anbieter
    /// fest (`--provider`, oder ein per `--model NAME` gewählter Eintrag); alles
    /// andere wählt automatisch. `openai/responses` spricht fest die Responses
    /// API; ein ausdrückliches `--wire-api chat` dazu ist ein Fehler.
    pub provider: String,
    pub workspace: String,
    pub skills: Option<String>,
    pub agents: Option<String>,
    /// `--agents-only`: geladene Rollen ERSETZEN die eingebauten.
    pub agents_only: bool,
    /// `--protect-paths`: schreibgeschützte Pfadmuster.
    pub protect_paths: Vec<String>,
    /// `--allow-read`: zusätzliche NUR-LESBARE Sandbox-Wurzeln.
    pub allow_read: Vec<String>,
    /// `--add-dir`: zusätzliche Arbeitsverzeichnisse (Lesen und Schreiben).
    pub add_dirs: Vec<String>,
    /// Name des geladenen Workspace (`--ws NAME`).
    pub workspace_name: Option<String>,
    pub memory: Option<String>,
    pub subagents: bool,
    pub max_steps: usize,
    /// Anfangsmodus der Shell-Freigabe: `true` = nachfragen, `false` = auto.
    pub ask_approval: bool,
    /// Pfad zur `.mcp.json` (sonst Auto-Discovery im Workspace/CWD).
    pub mcp_config: Option<String>,
    /// Allowlist initial aktiver MCP-Server (leer = alle nicht-`disabled`).
    pub mcp_enable: Vec<String>,
    /// MCP komplett aus.
    pub no_mcp: bool,
    /// Arbeitsanweisung (aus `--system`/`--system-file`/`--profile`).
    pub system: Option<String>,
    /// Werkzeug-Erklärungen des Frontends (Schwarm, Graph).
    pub tool_system: Option<String>,
    /// ctxman-Zustandsverzeichnis (`--ctx DIR`, nur mit Feature `ctxman`).
    pub ctx: Option<String>,
    /// Flüchtiges Kontext-Management (Default ohne Sitzungsdatei).
    pub ctx_ephemeral: bool,
    /// Kontext-Budget B in Tokens für `--ctx` (Default: 100 000).
    pub ctx_budget: u32,
    /// Partielles Policy-Overlay als JSON-Datei (`--ctx-policy FILE`).
    pub ctx_policy: Option<String>,
    /// Separates Compaction-LLM (`--ctx-compaction-model NAME`).
    pub ctx_compaction_model: Option<String>,
    /// Zusätzliche Tools des Frontends (siehe [`crate::ExtraTools`]).
    pub extra_tools: Option<crate::ExtraTools>,
    /// Siehe [`crate::TurnContext`] — wird dem gebauten Agenten mitgegeben.
    pub turn_context: Option<crate::TurnContext>,
    /// Slash-Befehle, die das Frontend mitbringt (siehe [`TuiCommand`]).
    pub extra_commands: Vec<TuiCommand>,
    /// Custom slash commands that send a prompt (`commands/*.md`); a built-in
    /// or frontend command of the same name wins.
    pub prompt_commands: Vec<crate::PromptCommand>,
    /// Siehe [`crate::FactListener`] — nur mit `--ctx` wirksam.
    pub fact_listener: Option<crate::FactListener>,
    /// Läuft nach dem Schließen des TUI mit dem Agenten in seinem Schlusszustand.
    pub on_exit: Option<crate::SessionEndFn>,
    /// Sitzungsdatei (`--session`): Verlauf wird geladen und nach jedem Zug gesichert.
    pub session: Option<String>,
    /// Where the `/undo` stack is also kept on disk (opt-in, see
    /// [`crate::CodingTools::persist_checkpoints`]); `None` = in memory only.
    pub undo_dir: Option<std::path::PathBuf>,
    /// Projekt-Instruktionen laden?
    pub project_instructions: bool,
    /// Trace-Schreiber (`--trace DIR`) für `agentkit viz`.
    pub trace: Option<Arc<crate::trace::TraceWriter>>,
    /// `--dry-run`, siehe [`CodingAgentConfig::dry_run`].
    pub dry_run: bool,
    /// `--verify`, siehe [`CodingAgentConfig::verify`].
    pub verify: bool,
    /// `--shell-timeout` in Sekunden, siehe [`CodingAgentConfig::shell_timeout`].
    pub shell_timeout: u64,
    /// Siehe [`CodingAgentConfig::helper_ctx_budget`].
    pub helper_ctx_budget: Option<u32>,
    /// `--tools none|LISTE`: nur diese Werkzeuge (`None` = alle). `read_only`
    /// ist eine Schreib- und Ausführungssperre — still verworfen schriebe der
    /// Agent trotzdem.
    pub tools: Option<String>,
}

impl Default for TuiConfig {
    fn default() -> Self {
        TuiConfig {
            strategy: Strategy::React,
            run_strategy: crate::RunStrategy::Direct(Strategy::React),
            force_demo: false,
            provider: "auto".to_string(),
            workspace: ".".to_string(),
            skills: None,
            agents: None,
            agents_only: false,
            protect_paths: Vec::new(),
            allow_read: Vec::new(),
            add_dirs: Vec::new(),
            workspace_name: None,
            memory: None,
            subagents: true,
            max_steps: 160,
            ask_approval: true,
            mcp_config: None,
            mcp_enable: Vec::new(),
            no_mcp: false,
            system: None,
            tool_system: None,
            ctx: None,
            ctx_ephemeral: false,
            ctx_budget: 100_000,
            ctx_policy: None,
            ctx_compaction_model: None,
            extra_tools: None,
            turn_context: None,
            extra_commands: Vec::new(),
            prompt_commands: Vec::new(),
            fact_listener: None,
            on_exit: None,
            session: None,
            undo_dir: None,
            project_instructions: true,
            trace: None,
            dry_run: false,
            verify: false,
            shell_timeout: 120,
            helper_ctx_budget: None,
            tools: None,
        }
    }
}

/// Wie oft der Spinner weiterrückt. Ein Vielfaches des 50-ms-Polls.
const SPINNER_INTERVAL: Duration = Duration::from_millis(100);

/// Zeitfenster für doppeltes `Ctrl+D` zum Beenden (wie in `agy`).
const CTRL_D_WINDOW: Duration = Duration::from_secs(2);

/// Lebensdauer einer kurzen Status-Meldung (Toast) in der Fußzeile.
const TOAST_TTL: Duration = Duration::from_secs(3);

/// Wie viele fremde Agenten die Aktivitätszone höchstens gleichzeitig zeigt.
pub(crate) const AKTIV_MAX: usize = 5;

/// Eine wartende Shell-Freigabe: der Befehl + der Antwortkanal zum Worker.
type ApprovalReq = (String, Sender<bool>);

/// Startet das TUI: baut LLM + Agent im Hintergrund, initialisiert das Terminal
/// und rendert das Antigravity-Cockpit, bis der Nutzer beendet.
pub fn run(cfg: TuiConfig) -> std::io::Result<()> {
    let approval_mode = Arc::new(AtomicBool::new(cfg.ask_approval));
    let (req_tx, req_rx) = mpsc::channel::<ApprovalReq>();

    if cfg.project_instructions && cfg.ask_approval && !cfg.force_demo {
        use std::io::IsTerminal;
        crate::app::klaere_projekt_allow(&cfg.workspace, std::io::stdin().is_terminal());
    }

    let cfg = Arc::new(cfg);
    let (start_tx, start_rx) = mpsc::channel();
    {
        let (cfg, approval_mode) = (cfg.clone(), approval_mode.clone());
        thread::spawn(move || {
            let hub = build_mcp_hub(&cfg);
            let (mut agent, model_label, mut mcp_base, mut notes, coding, model) =
                build_agent(&cfg, approval_mode, req_tx, hub.clone());
            if let Some(auswahl) = &cfg.tools {
                notes.extend(restrict_tools(&mut agent, &mut mcp_base, &hub, auswahl));
            }
            if let Some(pfad) = &cfg.session {
                notes.push(load_session(&mut agent, pfad));
            }
            let _ = start_tx.send(Startup {
                agent,
                model_label,
                model: Some(model),
                hub,
                mcp_base,
                notes,
                coding,
            });
        });
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));
    let terminal = init_terminal();

    let mut app = App::leer(approval_mode, req_rx);
    app.starting = Some(start_rx);
    app.set_workspace(&cfg.workspace);
    if let Some(writer) = cfg.trace.clone() {
        app.bus = EventBus::with_trace(writer);
        app.events = app.bus.subscribe();
    }
    app.session = cfg.session.clone();
    if matches!(cfg.run_strategy, crate::RunStrategy::Planning(_)) {
        app.set_mode(crate::SessionMode::Plan);
    } else {
        app.run_strategy = cfg.run_strategy;
    }
    app.extra_commands = cfg.extra_commands.clone();
    app.set_prompt_commands(cfg.prompt_commands.clone());
    app.workspace_name = cfg.workspace_name.clone();

    let result = app.run(terminal);
    restore_terminal();
    // Held back while the TUI owned the screen (a failing checkpoint disk).
    for warning in crate::coding::take_deferred_warnings() {
        eprintln!("[WARN] {warning}");
    }
    let agent = result?;
    if let (Some(on_exit), Some(agent)) = (&cfg.on_exit, agent.as_ref()) {
        on_exit(agent);
    }
    Ok(())
}

/// Läuft das Vollbild-TUI gerade? Dann darf niemand auf stderr schreiben
/// (siehe den Wechsel zur Responses API in `llm.rs`).
pub(crate) static TERMINAL_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn init_terminal() -> DefaultTerminal {
    TERMINAL_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    let terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture);
    terminal
}

/// Stellt das Terminal vollständig wieder her: Mouse Capture und Bracketed Paste
/// aus, Raw-Mode und Alternate-Screen zurück. Öffentlich für Signal-Handler.
pub fn restore_terminal() {
    let _ = execute!(
        std::io::stdout(),
        DisableMouseCapture,
        DisableBracketedPaste
    );
    ratatui::restore();
    TERMINAL_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Baut den MCP-Hub aus der TUI-Config (leer bei `--no-mcp` oder fehlender Config).
fn build_mcp_hub(cfg: &TuiConfig) -> Arc<McpHub> {
    if cfg.no_mcp {
        return Arc::new(McpHub::empty());
    }
    let hub = McpHub::from_config(
        &cfg.workspace,
        cfg.mcp_config.as_deref(),
        &cfg.mcp_enable,
        true,
    )
    .unwrap_or_else(|_| McpHub::empty());
    Arc::new(hub)
}

/// Lädt eine `--session`-Datei in den frisch gebauten Agenten.
fn load_session(agent: &mut Agent, pfad: &str) -> (String, Color) {
    let mut geladen = match crate::ShortTermMemory::load(pfad) {
        Ok(m) => m,
        Err(e) => return (format!("Sitzung nicht ladbar: {e}"), Color::Red),
    };
    if geladen.messages.is_empty() {
        return (
            format!("Sitzung leer, beginne neu: {pfad}"),
            Color::DarkGray,
        );
    }
    if !geladen.messages.iter().any(|m| m["role"] == "system") {
        if let Some(sys) = agent
            .memory
            .messages
            .iter()
            .find(|m| m["role"] == "system")
            .cloned()
        {
            geladen.messages.insert(0, sys);
        }
    }
    let n = geladen.messages.len();
    agent.adopt_history(geladen);
    (
        format!("Sitzung geladen: {pfad} ({n} Nachrichten)"),
        Color::DarkGray,
    )
}

/// Rückgabe von [`build_agent`] — eigener Alias, weil das Tupel sonst clippys
/// `type_complexity`-Lint auslöst.
type BuiltAgent = (
    Agent,
    String,
    ToolRegistry,
    Vec<(String, Color)>,
    Option<crate::CodingTools>,
    Arc<crate::SwitchLlm>,
);

/// Baut den Agenten: voller Coding-Agent (echter LLM) oder schlanker Demo-Agent.
fn build_agent(
    cfg: &TuiConfig,
    approval_mode: Arc<AtomicBool>,
    req_tx: Sender<ApprovalReq>,
    hub: Arc<McpHub>,
) -> BuiltAgent {
    let mut notes: Vec<(String, Color)> = Vec::new();
    let benannt = !cfg.force_demo && crate::demo::NAMED_PROVIDERS.contains(&cfg.provider.as_str());
    let gebaut = benannt
        .then(|| crate::demo::build_llm_provider(&cfg.provider, None, None))
        .and_then(|r| {
            r.map_err(|e| {
                notes.push((
                    format!(
                        "Anbieter »{}« ist nicht eingerichtet ({e}) — weiter mit der \
                         automatischen Auswahl.",
                        cfg.provider
                    ),
                    Color::Yellow,
                ))
            })
            .ok()
        });
    let (llm, label) = gebaut.unwrap_or_else(|| build_llm(cfg.force_demo));
    // Die Hülle statt des LLM selbst weiterreichen: `/model` tauscht darin
    // das Ziel, und Sub-Agenten, Schwarm und Verdichtung folgen mit.
    let model = Arc::new(crate::SwitchLlm::new(llm, label.clone()));
    let llm: Arc<dyn crate::Llm> = model.clone();

    if cfg.dry_run {
        notes.push((crate::app::DRY_RUN_NOTICE.to_string(), Color::Yellow));
    }
    if label.starts_with("demo") {
        let mut agent = Agent::builder(llm.clone())
            .tools(demo_tools())
            .strategy(cfg.strategy)
            .max_steps(cfg.max_steps)
            .build();
        let hooks = crate::WorkspaceHooks::from_env(&cfg.workspace);
        agent.hooks = (!hooks.is_empty()).then_some(hooks);
        let mut mcp_base = crate::app::attach_mcp_tools(&mut agent, &hub, cfg.dry_run);
        notes.extend(attach_ctx_notes(
            &mut agent,
            &mut mcp_base,
            cfg,
            llm,
            &label,
        ));
        return (agent, label, mcp_base, notes, None, model);
    }

    let approve: ApproveFn = {
        let mode = approval_mode;
        let allow = crate::config::allow_liste();
        Arc::new(move |cmd: &str| {
            if !mode.load(Ordering::Relaxed) {
                return true;
            }
            if crate::config::ohne_rueckfrage(cmd, |p| allow.contains(p)) {
                return true;
            }
            let (resp_tx, resp_rx) = mpsc::channel();
            if req_tx.send((cmd.to_string(), resp_tx)).is_err() {
                return false;
            }
            resp_rx.recv().unwrap_or(false)
        })
    };

    let (mut agent, _plan, _skills, _roles, mut mcp_base, coding) =
        build_coding_agent(llm.clone(), &coding_config(cfg), approve, hub);
    agent.turn_context = Some(crate::add_dir_turn_context(
        coding.clone(),
        cfg.turn_context.clone(),
    ));
    notes.extend(attach_ctx_notes(
        &mut agent,
        &mut mcp_base,
        cfg,
        llm,
        &label,
    ));
    for dir in &cfg.add_dirs {
        if let Err(e) = coding.add_dir(dir) {
            notes.push((format!("--add-dir: {e} — übersprungen"), Color::Yellow));
        }
    }
    if let (Some(dir), Some(session)) = (&cfg.undo_dir, &cfg.session) {
        match coding.persist_checkpoints(dir, std::path::Path::new(session)) {
            Ok(warnings) => {
                notes.extend(warnings.into_iter().map(|w| (w, Color::Yellow)));
                let n = coding.checkpoint_count();
                if n > 0 {
                    notes.push((
                        format!("/undo: {n} change(s) restored from an earlier run"),
                        Color::DarkGray,
                    ));
                }
            }
            Err(e) => notes.push((
                format!("persist_undo: {e} — /undo stays in memory"),
                Color::Yellow,
            )),
        }
    }
    #[cfg(feature = "ctxman")]
    if let (Some(listener), Some(context)) = (&cfg.fact_listener, &agent.context) {
        context.set_fact_listener(listener.clone());
    }
    (agent, label, mcp_base, notes, Some(coding), model)
}

/// `--tools`: wie im CLI nur die genannten Werkzeuge — im Agenten, in der
/// Basis und im Hub, weil das MCP-Panel aus der MCP-freien Basis plus den
/// aktiven Servern neu verdrahtet; ohne den Filter im Hub kämen die MCP-Tools
/// beim ersten Umschalten alle zurück. Liefert eine Notiz für unbekannte Namen.
fn restrict_tools(
    agent: &mut Agent,
    mcp_base: &mut ToolRegistry,
    hub: &McpHub,
    auswahl: &str,
) -> Option<(String, Color)> {
    let keep = if auswahl.trim().eq_ignore_ascii_case("none") {
        Vec::new()
    } else {
        crate::parse_tools_field(Some(auswahl)).unwrap_or_default()
    };
    let vorhanden = agent.tools.names();
    let unbekannt: Vec<&str> = keep
        .iter()
        .filter(|n| !vorhanden.contains(n))
        .map(String::as_str)
        .collect();
    let notiz = (!unbekannt.is_empty()).then(|| {
        (
            format!("--tools: unbekannt und ignoriert: {}", unbekannt.join(", ")),
            Color::Yellow,
        )
    });
    let behalten = move |n: &str| keep.iter().any(|k| k == n);
    agent.tools.retain(&behalten);
    mcp_base.retain(&behalten);
    hub.retain_tools(behalten);
    notiz
}

/// Die Konfiguration des Coding-Agenten aus der des TUI. Eigene Funktion,
/// damit sie ohne Terminal und ohne echtes LLM prüfbar ist.
fn coding_config(cfg: &TuiConfig) -> CodingAgentConfig<'_> {
    CodingAgentConfig {
        workspace: &cfg.workspace,
        strategy: cfg.strategy,
        max_steps: cfg.max_steps,
        skills: cfg.skills.as_deref(),
        agents: cfg.agents.as_deref(),
        agents_only: cfg.agents_only,
        protect_paths: &cfg.protect_paths,
        allow_read: &cfg.allow_read,
        memory: cfg.memory.as_deref(),
        subagents: cfg.subagents,
        system: cfg.system.as_deref(),
        tool_system: cfg.tool_system.as_deref(),
        verify: cfg.verify,
        shell_timeout: cfg.shell_timeout,
        dry_run: cfg.dry_run,
        extra_tools: cfg.extra_tools.clone(),
        helper_ctx_budget: cfg.helper_ctx_budget,
        project_instructions: cfg.project_instructions,
    }
}

#[cfg(feature = "ctxman")]
fn attach_ctx_notes(
    agent: &mut Agent,
    mcp_base: &mut ToolRegistry,
    cfg: &TuiConfig,
    llm: Arc<dyn crate::Llm>,
    model_label: &str,
) -> Vec<(String, Color)> {
    let Some(dir) = cfg.ctx.as_deref() else {
        if cfg.ctx_ephemeral {
            if let Err(e) = crate::attach_ephemeral_context(agent, mcp_base, cfg.ctx_budget, llm) {
                return vec![(
                    format!("Kontext-Management nicht aktiv: {e}"),
                    Color::Yellow,
                )];
            }
        }
        return Vec::new();
    };
    let mut notes: Vec<(String, Color)> = Vec::new();
    let mut mc = crate::ManagedContextConfig::new(dir);
    mc.budget_tokens = cfg.ctx_budget;
    if let Some(mem) = cfg.memory.as_deref() {
        mc.facts_path = Some(std::path::PathBuf::from(mem));
    }
    if let Some(path) = cfg.ctx_policy.as_deref() {
        match std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string()))
        {
            Ok(overlay) => mc.policy_overlay = Some(overlay),
            Err(e) => {
                notes.push((
                    format!("--ctx-policy {path}: {e} — ctxman NICHT aktiviert."),
                    Color::Red,
                ));
                return notes;
            }
        }
    }
    match cfg.ctx_compaction_model.as_deref() {
        Some(name) => match crate::app::compaction_llm_for_provider(name, &cfg.provider) {
            Ok(cllm) => {
                mc.compaction_llm = Some(cllm);
                mc.compaction_model_label = Some(name.to_string());
            }
            Err(e) => notes.push((
                format!(
                    "--ctx-compaction-model {name}: {e} — Compaction läuft über das Agent-LLM."
                ),
                Color::Yellow,
            )),
        },
        None => mc.compaction_model_label = Some(model_label.to_string()),
    }
    match crate::app::attach_managed_context(agent, mcp_base, mc, llm) {
        Ok(info) => {
            notes.push((
                format!(
                    "ctxman: Kontext-Management aktiv ({dir}, Budget {}, Tokenizer {}) — \
                     /context zeigt die Segment-Statistik.",
                    cfg.ctx_budget, info.tokenizer
                ),
                Color::Magenta,
            ));
            if info.resumed {
                notes.push((
                    "ctxman: Session aus Snapshot fortgesetzt — die eingefrorene Policy gilt; \
                     --ctx-policy/--ctx-budget wirken erst auf eine neue Session."
                        .to_string(),
                    Color::Yellow,
                ));
            }
        }
        Err(e) => notes.push((format!("ctxman nicht aktiviert: {e}"), Color::Red)),
    }
    notes
}

#[cfg(not(feature = "ctxman"))]
fn attach_ctx_notes(
    _agent: &mut Agent,
    _mcp_base: &mut ToolRegistry,
    cfg: &TuiConfig,
    _llm: Arc<dyn crate::Llm>,
    _model_label: &str,
) -> Vec<(String, Color)> {
    if cfg.ctx.is_some() {
        vec![(
            "--ctx ignoriert — Binary ohne Feature `ctxman` gebaut \
             (cargo build --features \"tui ctxman\")."
                .to_string(),
            Color::Yellow,
        )]
    } else {
        Vec::new()
    }
}

// ------------------------------------------------------------------------- App

pub(crate) struct Running {
    pub done: Receiver<Agent>,
    pub cancel: Cancel,
    pub started: Instant,
    pub step: usize,
}

/// Ergebnis eines direkten `!`-Shell-Befehls aus dem Worker-Thread.
pub(crate) enum ShellOutcome {
    Done { code: Option<i32>, output: String },
    Cancelled,
    Timeout,
    Error(String),
}

/// Laufender direkter `!`-Shell-Befehl außerhalb der UI-Event-Schleife, damit
/// das TUI flüssig bleibt und `Esc`/`Ctrl+C` den Prozessbaum abbrechen können.
pub(crate) struct ShellRunning {
    pub cmd: String,
    pub done: Receiver<ShellOutcome>,
    pub cancel: Cancel,
    pub started: Instant,
}

/// An MCP connect retry on its own thread: the handshake can take as long as
/// the handshake timeout, the UI must not wait for it.
struct McpRetryRunning {
    /// The retry before a run: an empty result is no news then.
    before_run: bool,
    /// The run that waits for the retry before a run, its task and strategy
    /// already resolved by `plan_flow`, so nothing during the retry (such as
    /// choosing Auto in its approval) changes how it runs.
    waiting: Option<(String, crate::RunStrategy)>,
    /// Esc or Ctrl+C dropped the waiting run; the handshake itself cannot be
    /// stopped and finishes in the background. A second press quits.
    cancelled: bool,
    done: Receiver<Result<Vec<crate::McpRetry>, String>>,
}

pub(crate) struct Startup {
    agent: Agent,
    model_label: String,
    /// Die LLM-Hülle des Agenten für `/model` (`None` nur in Tests).
    model: Option<Arc<crate::SwitchLlm>>,
    hub: Arc<McpHub>,
    mcp_base: ToolRegistry,
    notes: Vec<(String, Color)>,
    coding: Option<crate::CodingTools>,
}

struct OffenerAufruf {
    zeile: usize,
    name: String,
    kurz: String,
    fehler: bool,
}

pub(crate) struct Aktivitaet {
    pub source: String,
    pub started: Instant,
    pub step: usize,
    pub tools: usize,
    pub zuletzt: String,
}

/// Aktives Vollbild-/Zentral-Overlay über dem Verlauf.
pub(crate) enum Overlay {
    Mcp,
    Diff {
        content: String,
        files: usize,
        scroll: usize,
    },
    Help {
        scroll: usize,
    },
}

#[derive(Default)]
struct GesehenerKontext {
    messages: Vec<Value>,
    report: Option<Value>,
}

impl GesehenerKontext {
    fn uebernimm(&mut self, payload: &Value) {
        let ab = payload
            .get("messages_from")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        self.messages.truncate(ab.min(self.messages.len()));
        if let Some(neu) = payload.get("messages").and_then(Value::as_array) {
            self.messages.extend(neu.iter().cloned());
        }
        self.report = payload.get("report").cloned();
    }
}

pub(crate) struct App {
    pub agent: Option<Agent>,
    pub starting: Option<Receiver<Startup>>,
    pub model_label: String,
    model: Option<Arc<crate::SwitchLlm>>,
    pub usage: crate::llm::Usage,
    pub bus: EventBus,
    pub events: Receiver<AgentEvent>,
    pub running: Option<Running>,
    message_target: Option<crate::RunHandle>,
    pub shell_running: Option<ShellRunning>,

    pub approval_mode: Arc<AtomicBool>,
    pub approval_rx: Receiver<ApprovalReq>,
    pub allow_anzahl: usize,
    pub pending: Option<ApprovalReq>,
    pub approval_sel: usize,
    pub approval_armed: bool,
    pub approval_page: u16,

    pub input: InputBuffer,
    pub history: PromptHistory,
    images: crate::PromptImages,
    pub paste_bis: Option<Instant>,
    pub queue: std::collections::VecDeque<String>,
    pub tick: usize,
    pub session: Option<String>,
    pub run_strategy: crate::RunStrategy,
    pub extra_commands: Vec<TuiCommand>,
    /// Custom slash commands, without the ones a built-in shadows.
    pub prompt_commands: Vec<crate::PromptCommand>,
    pub coding: Option<crate::CodingTools>,
    pub workspace_dir: String,
    pub workspace_short: String,
    pub workspace_name: Option<String>,
    pub git_branch: Option<String>,
    /// Zwischengespeicherte Dateien des Workspace für das `@`-Popup.
    workspace_files: Option<Vec<String>>,

    pub plan_mode: bool,
    pub planning_task: Option<String>,
    pub pending_plan: Option<(String, String)>,

    pub lines: Transcript,
    pub detail_lines: Transcript,
    pub details: bool,
    offen: std::collections::HashMap<String, OffenerAufruf>,
    pub aktiv: Vec<Aktivitaet>,
    plan_schritte: Vec<String>,
    assistant_start: Option<(usize, usize)>,
    assistant_buf: String,
    /// An intervening thought starts a new paragraph only in the detailed view.
    detail_text_offset: usize,
    /// Length of the detail transcript after the last thought and whether
    /// it ended in a newline. Other agents can append lines between deltas.
    thinking_tail: Option<(usize, bool)>,

    pub scroll: usize,
    pub follow: bool,
    pub last_viewport_h: usize,
    pub should_quit: bool,

    pub hub: Arc<McpHub>,
    pub mcp_base: ToolRegistry,
    pub mcp_sel: usize,
    pub mcp_dirty: bool,
    pub mcp_tool_sel: Option<usize>,
    /// A running MCP connect retry (`/mcp retry`, or the one before a run).
    mcp_retry: Option<McpRetryRunning>,

    /// Antigravity-UI-Zustände: Theme, Willkommens-Banner, Tipps, Popups, Modals.
    pub theme: Theme,
    pub show_welcome: bool,
    pub hide_logo: bool,
    pub show_tips: bool,
    pub ctx_usage: Option<(usize, usize)>,
    pub popup: Option<AutocompletePopup>,
    popup_dismissed: bool,
    pub overlay: Option<Overlay>,
    pub toast: Option<(String, Instant)>,
    ctrl_d_until: Option<Instant>,
    needs_redraw: bool,
    open_editor: bool,

    kontexte: std::collections::BTreeMap<String, GesehenerKontext>,
}

impl App {
    #[cfg(test)]
    fn new(
        agent: Agent,
        model_label: String,
        approval_mode: Arc<AtomicBool>,
        approval_rx: Receiver<ApprovalReq>,
        hub: Arc<McpHub>,
        mcp_base: ToolRegistry,
    ) -> Self {
        let mut app = App::leer(approval_mode, approval_rx);
        app.uebernimm_start(Startup {
            agent,
            model_label,
            model: None,
            hub,
            mcp_base,
            notes: Vec::new(),
            coding: None,
        });
        app
    }

    fn leer(approval_mode: Arc<AtomicBool>, approval_rx: Receiver<ApprovalReq>) -> Self {
        let bus = EventBus::new();
        let events = bus.subscribe();
        let hide_logo = std::env::var("AGENTKIT_HIDE_LOGO")
            .or_else(|_| std::env::var("AGY_CLI_HIDE_LOGO"))
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        App {
            agent: None,
            starting: None,
            model_label: "…".to_string(),
            model: None,
            usage: crate::llm::Usage::default(),
            bus,
            events,
            running: None,
            message_target: None,
            shell_running: None,
            approval_mode,
            approval_rx,
            allow_anzahl: crate::config::allow_liste().len(),
            pending: None,
            approval_sel: 0,
            approval_armed: false,
            approval_page: 0,
            input: InputBuffer::default(),
            history: PromptHistory::default(),
            images: Default::default(),
            paste_bis: None,
            queue: std::collections::VecDeque::new(),
            tick: 0,
            session: None,
            run_strategy: crate::RunStrategy::default(),
            extra_commands: Vec::new(),
            prompt_commands: Vec::new(),
            coding: None,
            workspace_dir: ".".to_string(),
            workspace_short: ".".to_string(),
            workspace_name: None,
            git_branch: None,
            workspace_files: None,
            plan_mode: false,
            planning_task: None,
            pending_plan: None,
            lines: Transcript::default(),
            detail_lines: Transcript::default(),
            details: false,
            offen: std::collections::HashMap::new(),
            aktiv: Vec::new(),
            plan_schritte: Vec::new(),
            assistant_start: None,
            assistant_buf: String::new(),
            detail_text_offset: 0,
            thinking_tail: None,
            scroll: 0,
            follow: true,
            last_viewport_h: 20,
            should_quit: false,
            hub: Arc::new(McpHub::empty()),
            mcp_base: ToolRegistry::new(),
            mcp_sel: 0,
            mcp_dirty: false,
            mcp_retry: None,
            mcp_tool_sel: None,
            theme: Theme::default(),
            show_welcome: true,
            hide_logo,
            show_tips: true,
            ctx_usage: None,
            popup: None,
            popup_dismissed: false,
            overlay: None,
            toast: None,
            ctrl_d_until: None,
            needs_redraw: false,
            open_editor: false,
            kontexte: std::collections::BTreeMap::new(),
        }
    }

    fn set_workspace(&mut self, workspace: &str) {
        self.workspace_dir = workspace.to_string();
        self.workspace_short = shorten_workspace(workspace);
        self.git_branch = detect_git_branch(workspace);
        self.workspace_files = None;
    }

    pub(crate) fn mode_short_label(&self) -> String {
        if self.plan_mode && self.plan_mode_changed() {
            return "Plan next turn · current tools unchanged".into();
        }
        match self.mode() {
            crate::SessionMode::Ask => "Nachfragen · Shift+Tab zum Wechseln".to_string(),
            crate::SessionMode::Auto => "Auto · Shell ohne Rückfrage".to_string(),
            crate::SessionMode::Plan => "Plan · nur lesen & planen".to_string(),
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + TOAST_TTL));
    }

    /// Aktualisiert den zwischengespeicherten Kontext-Füllstand für die Fußzeile.
    fn refresh_ctx_usage(&mut self) {
        if let Some(agent) = self.agent.as_ref() {
            let r = context_report(agent);
            self.ctx_usage = Some((r.total, r.budget));
        }
    }

    fn uebernimm_start(&mut self, start: Startup) {
        self.agent = Some(start.agent);
        self.model_label = start.model_label;
        self.model = start.model;
        self.hub = start.hub;
        self.mcp_base = start.mcp_base;
        self.coding = start.coding;
        self.refresh_ctx_usage();
        if !self.hub.is_empty() {
            let on = self.hub.servers.iter().filter(|s| s.is_enabled()).count();
            self.push(note_line(
                &format!(
                    "{} MCP-Server geladen ({on} aktiv) — F2 oder /mcp öffnet das MCP-Panel.",
                    self.hub.servers.len()
                ),
                self.theme.violet,
            ));
        }
        for w in &self.hub.shadow_warnings.clone() {
            self.push(note_line(w, self.theme.warning));
        }
        for (msg, color) in start.notes {
            self.push(note_line(&msg, color));
        }
        self.start_queued();
    }

    fn poll_start(&mut self) -> bool {
        let Some(rx) = self.starting.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok(start) => {
                self.starting = None;
                self.uebernimm_start(start);
                true
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.starting = None;
                self.push(note_line(
                    "Der Start ist abgestürzt — kein Agent verfügbar. Mit Ctrl+C beenden.",
                    self.theme.error,
                ));
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }

    fn run(mut self, mut terminal: DefaultTerminal) -> std::io::Result<Option<Agent>> {
        let mut dirty = true;
        let mut last_tick = Instant::now();
        let mut batch: Vec<Event> = Vec::new();
        while !self.should_quit {
            if self.open_editor {
                self.open_editor = false;
                self.run_external_editor(&mut terminal);
                dirty = true;
            }
            if self.needs_redraw {
                self.needs_redraw = false;
                let _ = terminal.clear();
                dirty = true;
            }
            if dirty {
                terminal.draw(|f| self.draw(f))?;
                dirty = false;
            }

            if event::poll(Duration::from_millis(50))? {
                batch.clear();
                batch.push(event::read()?);
                while batch.len() < MAX_BURST && event::poll(Duration::ZERO)? {
                    batch.push(event::read()?);
                }
                dirty |= self.on_events(&batch);
            }

            dirty |= self.poll_start();
            dirty |= self.drain_events();
            dirty |= self.drain_approvals();
            dirty |= self.reclaim_agent();
            dirty |= self.reclaim_shell();
            dirty |= self.reclaim_mcp_retry();

            // Abgelaufenen Toast aufräumen.
            if self
                .toast
                .as_ref()
                .is_some_and(|(_, bis)| Instant::now() >= *bis)
            {
                self.toast = None;
                dirty = true;
            }
            if self.ctrl_d_until.is_some_and(|bis| Instant::now() >= bis) {
                self.ctrl_d_until = None;
            }

            if self.is_busy() && last_tick.elapsed() >= SPINNER_INTERVAL {
                self.tick = self.tick.wrapping_add(1);
                last_tick = Instant::now();
                dirty = true;
            }
        }
        Ok(self.agent.take())
    }

    /// Öffnet den aktuellen Entwurf im externen `$VISUAL`/`$EDITOR` (`Ctrl+G`).
    fn run_external_editor(&mut self, terminal: &mut DefaultTerminal) {
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| {
                if cfg!(windows) {
                    "notepad".to_string()
                } else {
                    "vi".to_string()
                }
            });
        let path = std::env::temp_dir().join(format!("agentkit_prompt_{}.md", std::process::id()));
        if std::fs::write(&path, self.input.text()).is_err() {
            self.set_toast("Temporäre Editor-Datei konnte nicht geschrieben werden");
            return;
        }
        restore_terminal();
        let status = std::process::Command::new(&editor).arg(&path).status();
        *terminal = init_terminal();
        let _ = terminal.clear();

        match status {
            Ok(s) if s.success() => {
                if let Ok(edited) = std::fs::read_to_string(&path) {
                    let clean = edited
                        .replace("\r\n", "\n")
                        .trim_end_matches('\n')
                        .to_string();
                    self.input.set_text(&clean);
                    self.refresh_popup();
                    self.set_toast("Eingabe aus Editor übernommen");
                }
            }
            Ok(_) => self.set_toast(format!("Editor '{editor}' abgebrochen")),
            Err(e) => self.set_toast(format!("Editor '{editor}' nicht startbar: {e}")),
        }
        let _ = std::fs::remove_file(&path);
    }

    // -------------------------------------------------------------- Eingabe

    fn dialog_offen(&self) -> bool {
        self.pending.is_some() || self.overlay.is_some()
    }

    fn on_events(&mut self, batch: &[Event]) -> bool {
        let mut dirty = false;
        let dialog_offen = self.dialog_offen();

        let mut tasten: Vec<KeyEvent> = Vec::new();
        let mut echtes_paste = false;
        for event in batch {
            match event {
                Event::Key(k) if ist_tastendruck(k) => tasten.push(*k),
                Event::Paste(_) => echtes_paste = true,
                _ => {}
            }
        }
        let im_nachlauf = self.paste_bis.is_some_and(|bis| Instant::now() < bis);
        let paste = if echtes_paste {
            None
        } else {
            coalesce_paste(&tasten, im_nachlauf)
        };
        if let Some(text) = &paste {
            self.paste_bis = Some(Instant::now() + PASTE_NACHLAUF);
            if !dialog_offen {
                self.on_paste(text);
                dirty = true;
            }
        }

        for event in batch {
            match event {
                Event::Key(key) if ist_tastendruck(key) => {
                    if paste.is_some() {
                        continue;
                    }
                    // A selection must be drawn before a separate Enter can confirm it.
                    if self.pending.is_some()
                        && key.code == KeyCode::Enter
                        && (key.kind != KeyEventKind::Press || tasten.len() != 1)
                    {
                        continue;
                    }
                    self.on_key(key.code, key.modifiers);
                    dirty = true;
                    if self.should_quit {
                        break;
                    }
                }
                Event::Paste(text) => {
                    self.on_paste(text);
                    dirty = true;
                }
                Event::Mouse(m) => {
                    dirty |= self.on_mouse(m.kind);
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
        dirty
    }

    fn on_mouse(&mut self, kind: MouseEventKind) -> bool {
        let delta = match kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return false,
        };
        match &mut self.overlay {
            Some(Overlay::Diff { scroll, .. }) | Some(Overlay::Help { scroll }) => {
                *scroll = (*scroll as i32 + delta).max(0) as usize;
                true
            }
            Some(Overlay::Mcp) => false,
            None => {
                self.scroll_by(delta);
                true
            }
        }
    }

    fn on_key(&mut self, code: KeyCode, mods: KeyModifiers) {
        let ctrl = mods.contains(KeyModifiers::CONTROL)
            && !matches!(code, KeyCode::Char(c) if ist_altgr_zeichen(c, mods));

        // 1) Offene Freigabe-Karte hat absoluten Vorrang.
        if self.pending.is_some() {
            if ctrl && code == KeyCode::Char('c') {
                self.answer_approval(false);
                self.should_quit = true;
                return;
            }
            self.on_approval_key(code);
            return;
        }

        // 2) Offenes Voll-/Zentral-Overlay (MCP, Diff, Hilfe).
        if self.overlay.is_some() {
            if ctrl && code == KeyCode::Char('c') {
                self.overlay = None;
                return;
            }
            self.on_overlay_key(code, ctrl);
            return;
        }

        // 3) Globale Ctrl-/F-Tasten.
        if ctrl && code == KeyCode::Char('c') {
            self.on_ctrl_c();
            return;
        }
        if ctrl && code == KeyCode::Char('d') {
            self.on_ctrl_d();
            return;
        }
        // Jede andere Taste bricht ein offenes Ctrl+D-Bestätigungsfenster ab.
        self.ctrl_d_until = None;

        if ctrl && code == KeyCode::Char('l') {
            self.needs_redraw = true;
            self.follow = true;
            self.set_toast("Ansicht aktualisiert");
            return;
        }
        if ctrl && code == KeyCode::Char('g') {
            self.open_editor = true;
            return;
        }
        if ctrl && code == KeyCode::Char('r') {
            self.open_diff_overlay();
            return;
        }
        if ctrl && code == KeyCode::Char('p') {
            self.input.set_text("/");
            self.popup_dismissed = false;
            self.refresh_popup();
            return;
        }
        if code == KeyCode::F(2) {
            self.open_mcp_overlay();
            return;
        }
        if code == KeyCode::F(4) {
            self.inject_message();
            return;
        }
        if (mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Tab)
            || code == KeyCode::BackTab
        {
            let next = self.mode().next();
            self.set_mode(next);
            let description = if self.plan_mode_changed() {
                "Plan mode changes apply to the next turn. F4 is unavailable."
            } else {
                next.describe()
            };
            self.set_toast(description);
            self.push(note_line(description, self.theme.warning));
            return;
        }
        if code == KeyCode::F(3) || (ctrl && code == KeyCode::Char('o')) {
            self.details = !self.details;
            self.follow = true;
            self.set_toast(if self.details {
                "Ansicht: ausführlich (Ctrl+O für kompakt)"
            } else {
                "Ansicht: kompakt (Ctrl+O für Details)"
            });
            return;
        }

        // 4) Schwebendes Autocomplete-Popup (`/` oder `@`).
        if self.popup.is_some() && self.on_popup_key(code, mods) {
            return;
        }

        // 5) `?` bei leerer Eingabe öffnet das interaktive Tastenkürzel-Modal.
        if code == KeyCode::Char('?') && !ctrl && self.input.is_empty() {
            self.overlay = Some(Overlay::Help { scroll: 0 });
            return;
        }

        // 6) Composer- & Transcript-Steuerung.
        match code {
            KeyCode::PageUp => {
                let step = self.last_viewport_h.saturating_sub(2).max(6) as i32;
                self.scroll_by(-step);
            }
            KeyCode::PageDown => {
                let step = self.last_viewport_h.saturating_sub(2).max(6) as i32;
                self.scroll_by(step);
            }
            KeyCode::Up if mods.contains(KeyModifiers::SHIFT) => self.scroll_by(-3),
            KeyCode::Down if mods.contains(KeyModifiers::SHIFT) => self.scroll_by(3),
            KeyCode::Up if mods.contains(KeyModifiers::ALT) => self.scroll_by(-1),
            KeyCode::Down if mods.contains(KeyModifiers::ALT) => self.scroll_by(1),
            KeyCode::Up => {
                if self.input.has_newline() && self.input.move_up_line() {
                    self.refresh_popup();
                } else if !self.history.is_empty()
                    && (self.input.is_empty() || self.history.is_browsing())
                {
                    if let Some(prev) = self.history.prev(&self.input.text()) {
                        self.input.set_text(&prev);
                        self.popup = None;
                    }
                } else {
                    self.scroll_by(-1);
                }
            }
            KeyCode::Down => {
                if self.input.has_newline() && self.input.move_down_line() {
                    self.refresh_popup();
                } else if self.history.is_browsing() {
                    if let Some(next) = self.history.next() {
                        self.input.set_text(&next);
                        self.popup = None;
                    }
                } else {
                    self.scroll_by(1);
                }
            }
            KeyCode::End if ctrl || self.input.is_empty() => self.follow = true,
            KeyCode::Home if ctrl || self.input.is_empty() => {
                self.scroll = 0;
                self.follow = false;
            }
            KeyCode::End => self.input.end_of_line(),
            KeyCode::Home => self.input.home(),
            KeyCode::Esc => self.on_esc(),
            // Mehrzeilige Eingabe: Shift+Enter, Alt+Enter oder Ctrl+J.
            KeyCode::Enter
                if mods.contains(KeyModifiers::ALT) || mods.contains(KeyModifiers::SHIFT) =>
            {
                self.input.insert('\n');
                self.history.reset_nav();
                self.refresh_popup();
            }
            KeyCode::Char('j') if ctrl => {
                self.input.insert('\n');
                self.history.reset_nav();
                self.refresh_popup();
            }
            KeyCode::Enter => {
                if self.input.consume_trailing_backslash() {
                    self.history.reset_nav();
                    self.refresh_popup();
                } else {
                    self.submit();
                }
            }
            KeyCode::Left if ctrl => {
                self.input.word_left();
                self.refresh_popup();
            }
            KeyCode::Right if ctrl => {
                self.input.word_right();
                self.refresh_popup();
            }
            KeyCode::Left => {
                self.input.left();
                self.refresh_popup();
            }
            KeyCode::Right => {
                self.input.right();
                self.refresh_popup();
            }
            KeyCode::Backspace => {
                self.input.backspace();
                self.history.reset_nav();
                self.popup_dismissed = false;
                self.refresh_popup();
            }
            KeyCode::Delete => {
                self.input.delete();
                self.history.reset_nav();
                self.refresh_popup();
            }
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end_of_line(),
            KeyCode::Char('w') if ctrl => {
                self.input.delete_word_back();
                self.history.reset_nav();
                self.refresh_popup();
            }
            KeyCode::Char('u') if ctrl => {
                self.input.kill_line_start();
                self.history.reset_nav();
                self.popup_dismissed = false;
                self.refresh_popup();
            }
            KeyCode::Char('k') if ctrl => {
                self.input.kill_line_end();
                self.history.reset_nav();
                self.refresh_popup();
            }
            KeyCode::Char(c) if !ctrl => {
                self.input.insert(c);
                self.history.reset_nav();
                self.popup_dismissed = false;
                self.refresh_popup();
            }
            _ => {}
        }
    }

    fn is_busy(&self) -> bool {
        self.running.is_some()
            || self.starting.is_some()
            || self.shell_running.is_some()
            || self.mcp_retry.is_some()
    }

    fn on_ctrl_c(&mut self) {
        if let Some(run) = &self.running {
            if run.cancel.load(Ordering::Relaxed) {
                self.should_quit = true;
            } else {
                self.cancel_running();
                self.set_toast("Abbruch läuft — Ctrl+C erneut zum Beenden");
            }
        } else if let Some(sh) = &self.shell_running {
            if sh.cancel.load(Ordering::Relaxed) {
                self.should_quit = true;
            } else {
                self.cancel_shell();
                self.set_toast("Shell-Abbruch läuft — Ctrl+C erneut zum Beenden");
            }
        } else if let Some(retry) = &self.mcp_retry {
            if retry.cancelled {
                self.should_quit = true;
            } else {
                self.cancel_mcp_retry();
                self.set_toast("Cancelled; Ctrl+C again to quit");
            }
        } else if !self.input.is_empty() {
            self.input.clear();
            self.popup = None;
            self.history.reset_nav();
            self.set_toast("Eingabe geleert — Ctrl+C erneut zum Beenden");
        } else {
            self.should_quit = true;
        }
    }

    fn on_ctrl_d(&mut self) {
        if !self.input.is_empty() {
            self.input.delete();
            self.refresh_popup();
            return;
        }
        if self.ctrl_d_until.is_some_and(|bis| Instant::now() < bis) {
            self.should_quit = true;
        } else {
            self.ctrl_d_until = Some(Instant::now() + CTRL_D_WINDOW);
            self.set_toast("Ctrl+D erneut drücken zum Beenden");
        }
    }

    fn on_esc(&mut self) {
        if let Some(run) = &self.running {
            if run.cancel.load(Ordering::Relaxed) {
                self.should_quit = true;
            } else {
                self.cancel_running();
            }
        } else if let Some(sh) = &self.shell_running {
            if sh.cancel.load(Ordering::Relaxed) {
                self.should_quit = true;
            } else {
                self.cancel_shell();
            }
        } else if let Some(retry) = &self.mcp_retry {
            if retry.cancelled {
                self.should_quit = true;
            } else {
                self.cancel_mcp_retry();
            }
        } else if !self.input.is_empty() {
            self.input.clear();
            self.popup = None;
            self.history.reset_nav();
            self.set_toast("Eingabe geleert");
        } else {
            self.set_toast("Zum Beenden: Ctrl+D Ctrl+D, Ctrl+C oder /exit");
        }
    }

    fn cancel_shell(&mut self) {
        if let Some(sh) = &self.shell_running {
            sh.cancel.store(true, Ordering::Relaxed);
            self.push(note_line(
                "⏸ breche Shell-Befehl ab … (Esc erneut: TUI sofort beenden)",
                self.theme.warning,
            ));
            if !self.queue.is_empty() {
                self.push(note_line(
                    &format!("{} vorgemerkte Eingabe(n) verworfen.", self.queue.len()),
                    self.theme.warning,
                ));
                self.queue.clear();
            }
        }
    }

    /// Drops the run waiting for an MCP retry and the queued input. The
    /// handshake runs on; its result is still shown.
    fn cancel_mcp_retry(&mut self) {
        let Some(retry) = self.mcp_retry.as_mut() else {
            return;
        };
        retry.cancelled = true;
        if retry.waiting.take().is_some() {
            self.planning_task = None;
        }
        self.push(note_line(
            "⏸ cancelled; the MCP handshake finishes in the background (Esc again: quit the TUI)",
            self.theme.warning,
        ));
        if !self.queue.is_empty() {
            self.push(note_line(
                &format!("{} queued input(s) dropped.", self.queue.len()),
                self.theme.warning,
            ));
            self.queue.clear();
        }
    }

    fn cancel_running(&mut self) {
        if let Some(run) = &self.running {
            run.cancel.store(true, Ordering::Relaxed);
            self.push(note_line(
                "⏸ breche ab … (Esc erneut: TUI sofort beenden)",
                self.theme.warning,
            ));
            if !self.queue.is_empty() {
                self.push(note_line(
                    &format!("{} vorgemerkte Eingabe(n) verworfen.", self.queue.len()),
                    self.theme.warning,
                ));
                self.queue.clear();
            }
        }
    }

    fn on_approval_key(&mut self, code: KeyCode) {
        let n = APPROVAL_CHOICES.len();
        match code {
            KeyCode::Esc => self.answer_approval(false),
            KeyCode::PageUp => self.approval_page = self.approval_page.saturating_sub(1),
            KeyCode::PageDown => self.approval_page = self.approval_page.saturating_add(1),
            KeyCode::Up | KeyCode::Down => {
                self.approval_armed = true;
                self.approval_sel = if code == KeyCode::Up {
                    self.approval_sel.saturating_sub(1)
                } else {
                    (self.approval_sel + 1).min(n - 1)
                };
            }
            // A prompt can arrive while the user is still typing, even just before Enter.
            KeyCode::Enter if self.approval_armed => match self.approval_sel {
                0 => self.answer_approval(true),
                1 => {
                    self.set_mode(crate::SessionMode::Auto);
                    self.set_toast("Auto mode enabled");
                    self.answer_approval(true);
                }
                _ => self.answer_approval(false),
            },
            KeyCode::Char(_) => {
                self.approval_armed = false;
                self.approval_sel = 0;
            }
            _ => {}
        }
    }

    fn on_overlay_key(&mut self, code: KeyCode, ctrl: bool) {
        match &mut self.overlay {
            // Ctrl+R is the diff shortcut, not the panel's `r`.
            Some(Overlay::Mcp) if ctrl => {}
            Some(Overlay::Mcp) => self.on_mcp_key(code),
            Some(Overlay::Diff { scroll, .. }) => match code {
                KeyCode::Esc | KeyCode::Char('q') => self.overlay = None,
                KeyCode::Char('r') if ctrl => self.overlay = None,
                KeyCode::Char('r') => self.open_diff_overlay(),
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(15),
                KeyCode::PageDown => *scroll = scroll.saturating_add(15),
                KeyCode::Home => *scroll = 0,
                KeyCode::End => *scroll = usize::MAX / 2,
                _ => {}
            },
            Some(Overlay::Help { scroll }) => match code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => self.overlay = None,
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(12),
                KeyCode::PageDown => *scroll = scroll.saturating_add(12),
                KeyCode::Home => *scroll = 0,
                KeyCode::End => *scroll = usize::MAX / 2,
                _ => {}
            },
            None => {}
        }
    }

    /// Verarbeitet Tasten für das schwebende Autocomplete-Popup. Gibt `true`
    /// zurück, wenn die Taste vom Popup konsumiert wurde.
    fn on_popup_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        match code {
            KeyCode::Up => {
                if let Some(p) = self.popup.as_mut() {
                    p.move_sel(-1);
                }
                true
            }
            KeyCode::Down => {
                if let Some(p) = self.popup.as_mut() {
                    p.move_sel(1);
                }
                true
            }
            KeyCode::Esc => {
                self.popup = None;
                self.popup_dismissed = true;
                true
            }
            KeyCode::Tab => {
                self.accept_popup(false);
                true
            }
            KeyCode::Enter
                if !mods.contains(KeyModifiers::SHIFT) && !mods.contains(KeyModifiers::ALT) =>
            {
                self.accept_popup(true);
                true
            }
            _ => false,
        }
    }

    fn accept_popup(&mut self, execute_if_ready: bool) {
        let Some(popup) = self.popup.take() else {
            return;
        };
        let Some(item) = popup.current().cloned() else {
            return;
        };
        let cursor = self.input.cursor;
        self.input.replace_range(popup.start, cursor, &item.insert);
        self.popup_dismissed = true;
        if execute_if_ready && popup.kind == PopupKind::Slash && !item.complete_only {
            self.submit();
        }
    }

    fn refresh_popup(&mut self) {
        if self.popup_dismissed {
            self.popup = None;
            return;
        }
        let before = self.input.text_before_cursor();
        // Workspace-Dateien erst scannen, wenn der Nutzer wirklich `@` tippt.
        if before.contains('@') && self.workspace_files.is_none() {
            self.workspace_files = Some(scan_workspace_files(&self.workspace_dir));
        }
        let files = self.workspace_files.as_deref().unwrap_or(&[]);
        self.popup = compute_popup(&before, &self.extra_commands, &self.prompt_commands, files);
    }

    fn open_mcp_overlay(&mut self) {
        self.mcp_sel = mcp_move_sel(self.mcp_sel, self.hub.servers.len(), 0);
        self.mcp_tool_sel = None;
        self.overlay = Some(Overlay::Mcp);
    }

    fn open_diff_overlay(&mut self) {
        let (content, files) = collect_git_diff(&self.workspace_dir);
        self.overlay = Some(Overlay::Diff {
            content,
            files,
            scroll: 0,
        });
    }

    fn on_paste(&mut self, text: &str) {
        if self.dialog_offen() {
            return;
        }
        self.input
            .insert_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
        self.history.reset_nav();
        self.refresh_popup();
    }

    fn answer_approval(&mut self, ok: bool) {
        if let Some((cmd, resp)) = self.pending.take() {
            self.approval_sel = 0;
            self.approval_armed = false;
            self.approval_page = 0;
            let _ = resp.send(ok);
            let short: String = cmd.chars().take(60).collect();
            let (text, color) = if ok {
                (format!("✓ Freigabe erteilt: {short}"), self.theme.success)
            } else {
                (format!("⨯ Freigabe abgelehnt: {short}"), self.theme.error)
            };
            self.end_assistant();
            self.push(note_line(&text, color));
        }
    }

    // ----------------------------------------------------------- MCP-Panel

    fn on_mcp_key(&mut self, code: KeyCode) {
        match self.mcp_tool_sel {
            Some(sel) => self.on_mcp_tools_key(code, sel),
            None => self.on_mcp_servers_key(code),
        }
    }

    fn on_mcp_servers_key(&mut self, code: KeyCode) {
        let n = self.hub.servers.len();
        match code {
            KeyCode::Up => self.mcp_sel = mcp_move_sel(self.mcp_sel, n, -1),
            KeyCode::Down => self.mcp_sel = mcp_move_sel(self.mcp_sel, n, 1),
            KeyCode::Char(' ') => self.toggle_selected_mcp(),
            KeyCode::Char('r') => self.retry_selected_mcp(),
            KeyCode::Enter | KeyCode::Right => {
                let verbunden = self
                    .hub
                    .servers
                    .get(self.mcp_sel)
                    .is_some_and(|s| s.is_connected());
                if let Some(sel) = mcp_enter_ebene2(verbunden) {
                    self.mcp_tool_sel = Some(sel);
                }
            }
            KeyCode::Esc | KeyCode::F(2) | KeyCode::Char('q') => self.overlay = None,
            _ => {}
        }
    }

    fn on_mcp_tools_key(&mut self, code: KeyCode, sel: usize) {
        let n = self
            .hub
            .servers
            .get(self.mcp_sel)
            .map_or(0, |s| s.tool_names().len());
        match code {
            KeyCode::Up => self.mcp_tool_sel = Some(mcp_move_sel(sel, n, -1)),
            KeyCode::Down => self.mcp_tool_sel = Some(mcp_move_sel(sel, n, 1)),
            KeyCode::Char(' ') | KeyCode::Enter => self.toggle_selected_mcp_tool(sel),
            KeyCode::Esc | KeyCode::Left => self.mcp_tool_sel = None,
            _ => {}
        }
    }

    fn toggle_selected_mcp(&mut self) {
        let Some((name, new_on)) = self
            .hub
            .servers
            .get(self.mcp_sel)
            .map(|s| (s.name().to_string(), !s.is_enabled()))
        else {
            return;
        };
        match self.hub.set_enabled(&name, new_on) {
            Ok(_) => {
                self.rewire_or_mark_dirty();
                let state = if new_on { "aktiv" } else { "aus" };
                self.push(note_line(
                    &format!("MCP '{name}': {state}"),
                    self.theme.warning,
                ));
            }
            Err(e) => self.push(note_line(&format!("MCP: {e}"), self.theme.error)),
        }
    }

    /// `r` in the MCP panel: retries the selected server between runs; while
    /// a run is in progress the retry would change the tools of sub-agents
    /// it spawns, so it waits like a queued `/mcp retry`.
    fn retry_selected_mcp(&mut self) {
        let Some(name) = self
            .hub
            .servers
            .get(self.mcp_sel)
            .map(|s| s.name().to_string())
        else {
            return;
        };
        let command = format!("/mcp retry {name}");
        if self.is_busy() {
            self.push(note_line(
                &format!("⏳ queued ({}): {command}", self.queue.len() + 1),
                self.theme.muted,
            ));
            self.queue.push_back(command);
        } else {
            self.start_mcp_retry(Some(name), None);
        }
    }

    fn toggle_selected_mcp_tool(&mut self, sel: usize) {
        let Some(server) = self.hub.servers.get(self.mcp_sel) else {
            return;
        };
        let name = server.name().to_string();
        let Some(tool) = server.tool_names().get(sel).cloned() else {
            return;
        };
        let new_on = !server.is_tool_enabled(&tool);
        match self.hub.set_tool_enabled(&name, &tool, new_on) {
            Ok(()) => {
                self.rewire_or_mark_dirty();
                let state = if new_on { "aktiv" } else { "aus" };
                self.push(note_line(
                    &format!("MCP '{name}' Tool '{tool}': {state}"),
                    self.theme.warning,
                ));
            }
            Err(e) => self.push(note_line(&format!("MCP: {e}"), self.theme.error)),
        }
    }

    /// Connects MCP servers that are not connected again on a worker thread:
    /// `name` or all, or, with a `waiting` run, the retry before that run
    /// ([`McpHub::retry_before_run`]). The result arrives in
    /// [`App::reclaim_mcp_retry`], which then starts the waiting run.
    fn start_mcp_retry(
        &mut self,
        name: Option<String>,
        waiting: Option<(String, crate::RunStrategy)>,
    ) {
        let before_run = waiting.is_some();
        let hub = self.hub.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let result = if before_run {
                Ok(hub.retry_before_run())
            } else {
                hub.retry(name.as_deref())
            };
            let _ = tx.send(result);
        });
        if !before_run {
            self.push(note_line(
                "Connecting MCP servers again …",
                self.theme.muted,
            ));
        }
        self.mcp_retry = Some(McpRetryRunning {
            before_run,
            waiting,
            cancelled: false,
            done: rx,
        });
    }

    /// Shows the result of an MCP connect retry once it is there. A server
    /// that connected joins the main agent now, between runs.
    fn reclaim_mcp_retry(&mut self) -> bool {
        let Some(retry) = self.mcp_retry.as_ref() else {
            return false;
        };
        let result = match retry.done.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("the MCP retry thread crashed".to_string())
            }
        };
        let before_run = retry.before_run;
        let waiting = self.mcp_retry.take().and_then(|r| r.waiting);
        match result {
            Ok(results) if results.is_empty() && !before_run => {
                self.push(note_line(
                    "All MCP servers are connected.",
                    self.theme.muted,
                ));
            }
            Ok(results) => {
                if results.iter().any(crate::McpRetry::connected) {
                    self.rewire_or_mark_dirty();
                }
                for r in results {
                    let color = if r.connected() {
                        self.theme.success
                    } else {
                        self.theme.error
                    };
                    self.push(note_line(&r.message(), color));
                }
            }
            Err(e) => self.push(note_line(&format!("MCP: {e}"), self.theme.error)),
        }
        if let Some((task, strategy)) = waiting {
            match self.agent.take() {
                Some(agent) => self.launch_run(agent, task, strategy),
                None => self.push(note_line(
                    "Kein Agent mehr vorhanden (abgestürzter Lauf) — bitte neu starten.",
                    self.theme.error,
                )),
            }
        }
        self.start_queued();
        true
    }

    fn rewire_or_mark_dirty(&mut self) {
        if self.agent.is_some() {
            self.rewire_main();
        } else {
            self.mcp_dirty = true;
        }
    }

    fn rewire_main(&mut self) {
        if let Some(agent) = self.agent.as_mut() {
            self.hub.rewire(agent, &self.mcp_base);
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        self.scroll = (self.scroll as i32 + delta).max(0) as usize;
        self.follow = false;
    }

    fn mode(&self) -> crate::SessionMode {
        if self.plan_mode {
            crate::SessionMode::Plan
        } else if self.approval_mode.load(Ordering::Relaxed) {
            crate::SessionMode::Ask
        } else {
            crate::SessionMode::Auto
        }
    }

    fn set_mode(&mut self, mode: crate::SessionMode) {
        self.plan_mode = mode == crate::SessionMode::Plan;
        self.approval_mode
            .store(mode != crate::SessionMode::Auto, Ordering::Relaxed);
        if !self.plan_mode && self.pending_plan.take().is_some() {
            self.push(note_line("Offener Plan verworfen.", self.theme.muted));
        }
    }

    /// [`Self::plan_flow_for`] for typed text — the form the older tests use.
    #[cfg(test)]
    fn plan_flow(&mut self, task: String) -> Option<(String, crate::RunStrategy)> {
        self.plan_flow_for(task, false)
    }

    /// Answers a pending plan or starts a task (PLAN mode plans it).
    /// `from_command` = `task` is a custom command's prompt, which never
    /// approves a pending plan (see [`crate::plan_reply_to`]).
    fn plan_flow_for(
        &mut self,
        task: String,
        from_command: bool,
    ) -> Option<(String, crate::RunStrategy)> {
        let planning = crate::RunStrategy::Planning(crate::PlanningParams::default());
        if let Some((original, plan)) = self.pending_plan.take() {
            return match crate::plan_reply_to(&task, from_command) {
                crate::PlanReply::Execute { auto } => {
                    self.set_mode(if auto {
                        crate::SessionMode::Auto
                    } else {
                        crate::SessionMode::Ask
                    });
                    self.push(note_line(
                        &format!("Plan freigegeben. {}", self.mode().describe()),
                        self.theme.success,
                    ));
                    Some((crate::planned_task(&original, &plan), self.run_strategy))
                }
                crate::PlanReply::Discard => {
                    self.push(note_line("Plan verworfen.", self.theme.muted));
                    None
                }
                crate::PlanReply::Revise(feedback) => {
                    let prompt = crate::revise_plan_task(&original, &plan, &feedback);
                    self.planning_task = Some(original);
                    Some((prompt, planning))
                }
            };
        }
        if self.plan_mode {
            self.planning_task = Some(task.clone());
            return Some((task, planning));
        }
        Some((task, self.run_strategy))
    }

    fn plan_mode_changed(&self) -> bool {
        self.message_target.is_some() && self.plan_mode != self.planning_task.is_some()
    }

    fn inject_message(&mut self) {
        let Some(run) = &self.message_target else {
            self.set_toast("F4 needs an active agent run.");
            return;
        };
        if self.plan_mode_changed() {
            self.set_toast("Plan mode changed. Use Enter to queue a separate turn.");
            return;
        }
        let input = self.input.text();
        let text = input.trim();
        if text.starts_with(['/', '!']) {
            self.set_toast(
                "Use Enter for commands. /undo, /rewind and /fork require an idle agent.",
            );
            return;
        }
        if let Err(error) = run.inject_user_message(text) {
            self.set_toast(error);
            return;
        }
        self.history.push(text);
        self.input.clear();
        self.popup = None;
        self.popup_dismissed = false;
        self.set_toast("Message queued for the current run.");
    }

    fn submit(&mut self) {
        let task = self.input.text().trim().to_string();
        if task.is_empty() {
            return;
        }
        self.input.clear();
        self.popup = None;
        self.popup_dismissed = false;
        self.history.push(&task);

        if self.is_busy() {
            // A queued undo or rewind would target a different history by
            // the time it runs. Reject it before it enters the type-ahead queue.
            let command = task
                .strip_prefix('/')
                .and_then(|s| s.split_whitespace().next())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if matches!(command.as_str(), "undo" | "rewind" | "fork") {
                self.push(note_line(
                    &format!("A run is in progress — /{command} works between turns."),
                    self.theme.warning,
                ));
                return;
            }
            self.push(note_line(
                &format!(
                    "⏳ vorgemerkt ({}): {}",
                    self.queue.len() + 1,
                    one_line(&task, 60)
                ),
                self.theme.muted,
            ));
            self.queue.push_back(task);
            return;
        }
        self.start_task(task);
    }

    fn start_task(&mut self, task: String) {
        self.end_assistant();
        self.push(Line::default());
        self.push_lines(user_lines(&task, &self.theme));
        self.follow = true;

        // Direkte Shell-Ausführung (`! <befehl>`), genau wie in der Antigravity CLI.
        if let Some(rest) = task.strip_prefix('!') {
            self.run_direct_shell(rest.trim());
            return;
        }

        // Lokale Slash-Befehle.
        if task.starts_with('/') && self.handle_slash(&task) {
            return;
        }
        let (task, from_command) = match self.expand_prompt_command(&task) {
            Some(prompt) => (prompt, true),
            None => (task, false),
        };

        let Some(agent) = self.agent.take() else {
            self.push(note_line(
                "Kein Agent mehr vorhanden (abgestürzter Lauf) — bitte neu starten.",
                self.theme.error,
            ));
            return;
        };
        let Some((task, strategy)) = self.plan_flow_for(task, from_command) else {
            self.agent = Some(agent);
            return;
        };
        // A run first gets the retry before a run; it starts once that is
        // done, with the tool list fixed for the whole run.
        if self.hub.retry_before_run_due() {
            self.agent = Some(agent);
            self.start_mcp_retry(None, Some((task, strategy)));
            return;
        }
        self.launch_run(agent, task, strategy);
    }

    /// Runs `task` on a worker thread with the main agent.
    fn launch_run(&mut self, agent: Agent, task: String, strategy: crate::RunStrategy) {
        let cancel = new_cancel();
        let images = std::mem::take(&mut self.images);
        self.message_target = Some(strategy.prepare_input(&agent, &cancel));
        let bus = self.bus.clone();
        let (tx, rx) = mpsc::channel();
        let cancel_thread = cancel.clone();
        thread::spawn(move || {
            let mut agent = agent;
            agent.with_prompt_images(images, |agent| {
                crate::run_with_strategy(agent, &task, &bus, 0, Some(&cancel_thread), &strategy);
            });
            let _ = tx.send(agent);
        });
        self.running = Some(Running {
            done: rx,
            cancel,
            started: Instant::now(),
            step: 0,
        });
    }

    /// Startet `! <cmd>` in einem Worker-Thread im Workspace (mit kooperativem
    /// Abbruch via `Esc`/`Ctrl+C`), ohne die UI-Schleife zu blockieren.
    fn run_direct_shell(&mut self, cmd: &str) {
        if cmd.is_empty() {
            self.push(note_line(
                "Verwendung: !<shell-befehl>  (z. B. !git status)",
                self.theme.muted,
            ));
            return;
        }
        let cancel = new_cancel();
        let cancel_thread = cancel.clone();
        let workspace = self.workspace_dir.clone();
        let cmd_owned = cmd.to_string();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut proc = crate::coding::user_shell_command(&cmd_owned);
            proc.current_dir(&workspace);
            let outcome = match crate::coding::run_with_timeout(proc, 3600, Some(&cancel_thread)) {
                Ok(crate::coding::RunOutcome::Done(out)) => {
                    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if !stderr.trim().is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&stderr);
                    }
                    ShellOutcome::Done {
                        code: out.status.code(),
                        output: combined,
                    }
                }
                Ok(crate::coding::RunOutcome::Cancelled) => ShellOutcome::Cancelled,
                Ok(crate::coding::RunOutcome::Timeout) => ShellOutcome::Timeout,
                Err(e) => ShellOutcome::Error(e),
            };
            let _ = tx.send(outcome);
        });
        self.shell_running = Some(ShellRunning {
            cmd: cmd.to_string(),
            done: rx,
            cancel,
            started: Instant::now(),
        });
    }

    /// Holt das Ergebnis eines direkten `!`-Shell-Befehls ab, sobald fertig.
    fn reclaim_shell(&mut self) -> bool {
        let Some(sh) = self.shell_running.as_ref() else {
            return false;
        };
        match sh.done.try_recv() {
            Ok(outcome) => {
                let cmd = self.shell_running.take().map(|s| s.cmd).unwrap_or_default();
                match outcome {
                    ShellOutcome::Done { code, output } => {
                        let lines = shell_output_lines(&cmd, code, &output, &self.theme);
                        self.push_lines(lines);
                    }
                    ShellOutcome::Cancelled => {
                        self.push(note_line(
                            &format!("⨯ Shell abgebrochen: $ {cmd}"),
                            self.theme.warning,
                        ));
                    }
                    ShellOutcome::Timeout => {
                        self.push(note_line(
                            &format!("⨯ Shell-Zeitlimit erreicht: $ {cmd}"),
                            self.theme.error,
                        ));
                    }
                    ShellOutcome::Error(e) => {
                        let lines = shell_output_lines(&cmd, None, &e, &self.theme);
                        self.push_lines(lines);
                    }
                }
                self.follow = true;
                self.start_queued();
                true
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let cmd = self.shell_running.take().map(|s| s.cmd).unwrap_or_default();
                self.push(note_line(
                    &format!("⨯ Shell-Worker unerwartet beendet: $ {cmd}"),
                    self.theme.error,
                ));
                self.start_queued();
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }

    fn start_queued(&mut self) {
        while self.running.is_none() && self.shell_running.is_none() && self.mcp_retry.is_none() {
            let Some(task) = self.queue.pop_front() else {
                break;
            };
            self.start_task(task);
        }
    }

    fn save_session(&mut self) {
        let (Some(pfad), Some(agent)) = (self.session.clone(), self.agent.as_ref()) else {
            return;
        };
        if let Err(e) = agent.memory.save(&pfad) {
            self.push(note_line(
                &format!("Sitzung nicht speicherbar: {e}"),
                self.theme.error,
            ));
        }
    }

    /// Keeps the custom commands no built-in or frontend command shadows and
    /// says once which ones were dropped.
    fn set_prompt_commands(&mut self, commands: Vec<crate::PromptCommand>) {
        let extra = &self.extra_commands;
        let (kept, warnings) = crate::drop_shadowed(commands, |name| {
            TUI_ALIASES.contains(&name)
                || BUILTIN_SLASH.iter().any(|s| s.name == name)
                || extra.iter().any(|c| c.name == name)
        });
        self.prompt_commands = kept;
        for w in warnings {
            self.push(note_line(&w, self.theme.warning));
        }
    }

    /// `/name args` of a custom command becomes its prompt; `None` for any
    /// other input. Runs after [`Self::handle_slash`], so a built-in wins even
    /// for a name `set_prompt_commands` let through.
    fn expand_prompt_command(&mut self, task: &str) -> Option<String> {
        let (cmd, args) = crate::find_prompt_command(&self.prompt_commands, task)?;
        let (prompt, notice) = (cmd.prompt(args), cmd.settings_notice());
        if let Some(notice) = notice {
            self.push(note_line(&notice, self.theme.muted));
        }
        Some(prompt)
    }

    /// Lokale Slash-Befehle des TUI. `true` = erledigt, nicht ans Modell geben.
    fn handle_slash(&mut self, task: &str) -> bool {
        let mut teile = task[1..].split_whitespace();
        let kopf = teile.next().unwrap_or("").to_lowercase();
        let rest: Vec<&str> = teile.collect();
        match kopf.as_str() {
            "context" | "ctx" => self.show_context(&rest),
            "image" => self.handle_image(task[1..].trim_start()[kopf.len()..].trim()),
            "help" => {
                let lines = help_lines(&self.extra_commands, &self.prompt_commands, &self.theme);
                self.push_lines(lines);
            }
            "keybindings" | "keys" => {
                self.overlay = Some(Overlay::Help { scroll: 0 });
            }
            "clear" | "new" => {
                self.images = Default::default();
                self.lines.clear();
                self.detail_lines.clear();
                self.offen.clear();
                self.plan_schritte.clear();
                self.pending_plan = None;
                self.planning_task = None;
                self.end_assistant();
                self.show_welcome = true;
                self.scroll = 0;
                self.follow = true;
                if let Some(agent) = self.agent.as_mut() {
                    let _ = agent.reset_conversation();
                }
                self.refresh_ctx_usage();
                self.save_session();
                self.set_toast("Neue Unterhaltung gestartet");
            }
            "exit" | "quit" => {
                self.should_quit = true;
            }
            "mcp" => match rest.as_slice() {
                ["retry"] => self.start_mcp_retry(None, None),
                ["retry", name] => self.start_mcp_retry(Some(name.to_string()), None),
                _ => self.open_mcp_overlay(),
            },
            "diff" => {
                self.open_diff_overlay();
            }
            "mode" => self.handle_mode(&rest),
            "plan" => {
                self.set_mode(crate::SessionMode::Plan);
                let aufgabe = rest.join(" ");
                if !aufgabe.is_empty() {
                    self.start_task(aufgabe);
                } else {
                    self.set_toast("Plan-Modus aktiv");
                    self.push(note_line(self.mode().describe(), self.theme.violet));
                }
            }
            "theme" => self.handle_theme(&rest),
            "model" => self.handle_model(&rest),
            "tips" => {
                self.show_tips = !self.show_tips;
                let state = if self.show_tips { "an" } else { "aus" };
                self.set_toast(format!("Tipps: {state}"));
                self.push(note_line(
                    &format!("Rotierende Tipps unter dem Spinner: {state}"),
                    self.theme.muted,
                ));
            }
            "status" => self.show_status(),
            "tools" => {
                let namen = match self.agent.as_ref() {
                    Some(a) => {
                        let mut n = a.tools.names();
                        n.sort();
                        n.join(", ")
                    }
                    None => "(Agent arbeitet)".to_string(),
                };
                self.push(note_line(&format!("Werkzeuge: {namen}"), self.theme.cyan));
            }
            "reset" => {
                self.images = Default::default();
                self.pending_plan = None;
                self.planning_task = None;
                self.plan_schritte.clear();
                let ergebnis = match self.agent.as_mut() {
                    Some(agent) => agent.reset_conversation(),
                    None => Err("der Agent arbeitet gerade".to_string()),
                };
                self.refresh_ctx_usage();
                self.save_session();
                match ergebnis {
                    Ok(()) => {
                        self.push(note_line("Unterhaltung zurückgesetzt.", self.theme.success))
                    }
                    Err(e) => self.push(note_line(
                        &format!("Zurücksetzen unvollständig: {e}"),
                        self.theme.warning,
                    )),
                }
            }
            "export" => self.handle_export(&rest),
            "compact" => self.handle_compact(&rest),
            "add-dir" | "workspace" => self.handle_workspace(&kopf, &rest),
            "undo" => self.handle_undo(&rest),
            "rewind" | "fork" => self.handle_rewind(&kopf, &rest),
            "sessions" => self.show_sessions(),
            "permissions" | "perms" => self.show_permissions(),
            "init" => self.handle_init(),
            _ => {
                let Some(cmd) = self.extra_commands.iter().find(|c| c.name == kopf) else {
                    return false;
                };
                let text = (cmd.run)(&rest);
                for zeile in text.lines() {
                    self.push(note_line(zeile, self.theme.cyan));
                }
            }
        }
        true
    }

    fn handle_image(&mut self, path: &str) {
        match path {
            "" => self.push(note_line(
                "Use /image PATH to attach a file or /image clear to remove all images.",
                self.theme.muted,
            )),
            "clear" => {
                self.images = Default::default();
                self.set_toast("Images removed.");
            }
            _ if self.model_label.starts_with("demo") => {
                self.push(note_line("Select a vision-capable model before attaching images. Demo mode only accepts text.", self.theme.error));
            }
            _ => {
                let path = std::path::Path::new(&self.workspace_dir).join(path);
                match self.images.add_file(&path) {
                    Ok(()) => self.set_toast("Image attached to the next prompt."),
                    Err(e) => self.push(note_line(&e, self.theme.error)),
                }
            }
        }
    }

    fn handle_mode(&mut self, rest: &[&str]) {
        if let Some(arg) = rest.first() {
            if let Some(m) = crate::SessionMode::parse(arg) {
                self.set_mode(m);
                self.set_toast(m.describe());
                self.push(note_line(m.describe(), self.theme.warning));
            } else {
                self.push(note_line(
                    &format!("Unbekannter Modus '{arg}' (erlaubt: nachfragen | auto | plan)"),
                    self.theme.warning,
                ));
            }
        } else {
            self.push(note_line(
                &format!("{}  (Shift+Tab schaltet weiter)", self.mode().describe()),
                self.theme.accent,
            ));
        }
    }

    /// `/model` zeigt das aktive Modell und die Auswahl aus `config.json`;
    /// `/model NAME` wechselt — auch während ein Lauf arbeitet, dann ab
    /// dessen nächstem Modell-Aufruf.
    fn handle_model(&mut self, rest: &[&str]) {
        let models = crate::configured_models();
        let Some(name) = rest.first() else {
            let auswahl = if models.is_empty() {
                "keine Auswahl (config.json nennt unter \"models\" keine Modelle)".to_string()
            } else {
                let namen: Vec<String> = models
                    .iter()
                    .map(|m| format!("{} ({}:{})", m.name, m.provider, m.model))
                    .collect();
                format!("{} — Wechsel per /model <name>", namen.join(" · "))
            };
            self.push(note_line(
                &format!("Modell: {} — {auswahl}", self.model_label),
                self.theme.accent,
            ));
            return;
        };
        let Some(model) = self.model.clone() else {
            self.push(note_line("Der Agent startet noch.", self.theme.warning));
            return;
        };
        match crate::demo::switch_model(&model, &models, name, None) {
            Ok(label) => {
                self.set_toast(format!("Modell: {label}"));
                self.push(note_line(
                    &format!("Modell gewechselt auf: {label}"),
                    self.theme.accent,
                ));
                self.model_label = label;
            }
            Err(e) => self.push(note_line(&e, self.theme.warning)),
        }
    }

    fn handle_theme(&mut self, rest: &[&str]) {
        if let Some(arg) = rest.first() {
            if let Some(kind) = ThemeKind::parse(arg) {
                self.theme = kind.palette();
                self.set_toast(format!("Theme: {}", kind.name()));
                self.push(note_line(
                    &format!("Farbschema gewechselt auf: {}", kind.name()),
                    self.theme.accent,
                ));
            } else {
                let alle: Vec<&str> = ThemeKind::ALL.iter().map(|k| k.name()).collect();
                self.push(note_line(
                    &format!("Unbekanntes Theme '{arg}' (verfügbar: {})", alle.join(", ")),
                    self.theme.warning,
                ));
            }
        } else {
            let alle: Vec<String> = ThemeKind::ALL
                .iter()
                .map(|k| {
                    if *k == self.theme.kind {
                        format!("{} (aktiv)", k.name())
                    } else {
                        k.name().to_string()
                    }
                })
                .collect();
            self.push(note_line(
                &format!("Themes: {} — Wechsel per /theme <name>", alle.join(" · ")),
                self.theme.accent,
            ));
        }
    }

    fn show_status(&mut self) {
        let t = self.theme;
        let branch = self.git_branch.as_deref().unwrap_or("—");
        let tools_n = self.agent.as_ref().map_or(0, |a| a.tools.names().len());
        let mcp_on = self.hub.servers.iter().filter(|s| s.is_enabled()).count();
        let row = |k: &str, v: String, col: Color| -> Line<'static> {
            Line::from(vec![
                Span::styled(format!("    {k:<12} "), fg(t.muted)),
                Span::styled(v, fg(col)),
            ])
        };
        let lines = vec![
            Line::from(vec![
                Span::styled("  ✦ ", bold(t.accent)),
                Span::styled("Sitzungsstatus", bold(t.text)),
            ]),
            row("Modell", self.model_label.clone(), t.cyan),
            row(
                "Workspace",
                format!("{} ({branch})", self.workspace_short),
                t.text,
            ),
            row("Modus", self.mode().describe().to_string(), t.accent),
            row("Theme", self.theme.kind.name().to_string(), t.text_dim),
            row("Werkzeuge", format!("{tools_n} registriert"), t.text_dim),
            row(
                "MCP-Server",
                format!("{mcp_on}/{} aktiv", self.hub.servers.len()),
                t.violet,
            ),
            row(
                "Verbrauch",
                if self.usage.total() > 0 {
                    crate::fmt_usage(&self.usage)
                } else {
                    "noch kein Aufruf".to_string()
                },
                t.text_dim,
            ),
        ];
        self.push_lines(lines);
    }

    fn handle_workspace(&mut self, kopf: &str, rest: &[&str]) {
        let Some(coding) = self.coding.clone() else {
            self.push(note_line(
                "Noch keine Datei-Werkzeuge (Start läuft oder Demo-Modus).",
                self.theme.warning,
            ));
            return;
        };
        let config_dir = crate::config::config_dir();
        let ergebnis = if kopf == "add-dir" {
            crate::workspaces::add_dir_command(
                rest,
                &coding,
                self.workspace_name.as_deref(),
                config_dir.as_deref(),
            )
        } else {
            crate::workspaces::workspace_command(
                rest,
                &coding,
                &mut self.workspace_name,
                config_dir.as_deref(),
            )
        };
        match ergebnis {
            Ok(zeilen) => {
                for zeile in zeilen {
                    let farbe = if zeile.starts_with('✓') {
                        self.theme.success
                    } else {
                        self.theme.cyan
                    };
                    self.push(note_line(&zeile, farbe));
                }
            }
            Err(e) => self.push(note_line(&e, self.theme.warning)),
        }
    }

    fn handle_compact(&mut self, rest: &[&str]) {
        let Some(agent) = self.agent.as_mut() else {
            self.push(note_line("Der Agent arbeitet gerade.", self.theme.warning));
            return;
        };
        let hinweis = rest.join(" ");
        let hinweis_verpufft = !hinweis.is_empty() && agent.context_managed();
        let vorher = context_report(agent).total;
        let bewegt = agent.compact_now(Some(hinweis.as_str()));
        let nachher = self.agent.as_ref().map(|a| context_report(a).total);
        self.refresh_ctx_usage();
        if hinweis_verpufft {
            self.push(note_line(
                "Hinweis ohne Wirkung: mit --ctx verdichtet ctxman, dessen \
                 Compaction nimmt keinen Hinweis entgegen.",
                self.theme.warning,
            ));
        }
        let (text, farbe) = match (bewegt, nachher) {
            (true, Some(n)) => (
                format!("Kontext kompaktiert (~{vorher} → ~{n} Tokens)"),
                self.theme.success,
            ),
            _ => (
                "Nichts zu kompaktieren — der Verlauf ist noch kurz.".to_string(),
                self.theme.muted,
            ),
        };
        self.push(note_line(&text, farbe));
    }

    fn handle_export(&mut self, rest: &[&str]) {
        let als_json = rest.contains(&"--json");
        let ziel = rest.iter().find(|a| !a.starts_with("--")).copied();
        let Some(agent) = self.agent.as_ref() else {
            self.push(note_line("Der Agent arbeitet gerade.", self.theme.warning));
            return;
        };
        let Some(pfad) = ziel else {
            if als_json {
                self.push(note_line(
                    "Für JSON braucht es eine Datei: /export <datei> --json",
                    self.theme.warning,
                ));
                return;
            }
            let md = agent.memory.to_markdown(false);
            self.push_lines(render_markdown_block(&md, &self.theme));
            self.push(note_line(
                "Gekürzte Ansicht — /export <datei> schreibt den vollen Verlauf.",
                self.theme.muted,
            ));
            return;
        };
        let res = if als_json {
            agent.memory.save(pfad)
        } else {
            std::fs::write(pfad, agent.memory.to_markdown(true)).map_err(|e| e.to_string())
        };
        let (text, farbe) = match res {
            Ok(()) => (format!("Verlauf geschrieben: {pfad}"), self.theme.success),
            Err(e) => (format!("Export fehlgeschlagen: {e}"), self.theme.error),
        };
        self.push(note_line(&text, farbe));
    }

    /// `/undo` takes back the file changes of the file tools, newest first.
    /// Shell side effects are not tracked and not claimed.
    fn handle_undo(&mut self, rest: &[&str]) {
        let t = self.theme;
        // A running turn may write a file right now; undoing under its feet
        // would race with it.
        if self.is_busy() {
            self.push(note_line(
                "A run is in progress — /undo works between turns.",
                t.warning,
            ));
            return;
        }
        let Some(coding) = self.coding.clone() else {
            self.push(note_line(
                "No file tools in this session — nothing to undo.",
                t.muted,
            ));
            return;
        };
        if coding.checkpoint_count() == 0 {
            self.push(note_line("No file change to undo.", t.muted));
            return;
        }
        match rest {
            ["all" | "alle"] => {
                for msg in coding.undo_all() {
                    self.push(note_line(&msg, t.text));
                }
            }
            ["list" | "liste"] => {
                self.push(note_line("Can be undone (newest first):", t.accent));
                for path in coding.checkpoint_paths() {
                    self.push(note_line(&format!("  {path}"), t.cyan));
                }
            }
            [] => {
                if let Some(msg) = coding.undo_last() {
                    self.push(note_line(&msg, t.text));
                }
                let left = coding.checkpoint_count();
                if left > 0 {
                    self.push(note_line(
                        &format!("{left} more change(s) can be undone (/undo all)"),
                        t.muted,
                    ));
                }
            }
            _ => self.push(note_line("Usage: /undo [all|list]", t.warning)),
        }
    }

    /// `/rewind` and `/fork`: go back in the conversation. Without argument
    /// both list the turns; `<n>` cuts the history before turn n. The
    /// scrollback above stays visible, only the model's context shrinks.
    fn handle_rewind(&mut self, kopf: &str, rest: &[&str]) {
        let t = self.theme;
        if self.is_busy() {
            self.push(note_line(
                &format!("A run is in progress — /{kopf} works between turns."),
                t.warning,
            ));
            return;
        }
        let Some(agent) = self.agent.as_mut() else {
            self.push(note_line("The agent is not ready yet.", t.warning));
            return;
        };
        let Some(arg) = rest.first() else {
            let texts: Vec<String> = agent
                .memory
                .turn_starts()
                .iter()
                .map(|&i| crate::memory::content(&agent.memory.messages[i]).to_string())
                .collect();
            if texts.is_empty() {
                self.push(note_line("(no turns in the history yet)", t.muted));
            } else {
                self.push_lines(turn_lines(&texts, &t));
                self.push(note_line(
                    &format!("/{kopf} <n> goes back to before turn n"),
                    t.muted,
                ));
            }
            return;
        };
        if kopf == "rewind" && rest.len() > 1 {
            self.push(note_line("Usage: /rewind [<turn-number>]", t.warning));
            return;
        }
        let Ok(turn) = arg.parse::<usize>() else {
            self.push(note_line(
                &format!("Usage: /{kopf} [<turn-number>]"),
                t.warning,
            ));
            return;
        };
        let fork_to = (kopf == "fork").then(|| match rest.get(1) {
            Some(_) => rest[1..].join(" "),
            None => crate::free_fork_path(turn),
        });
        let outcome = rewind_agent(agent, turn, fork_to.as_deref());
        match outcome {
            Ok(done) => {
                // Never execute a plan from the discarded branch.
                self.pending_plan = None;
                self.planning_task = None;
                self.plan_schritte.clear();
                if let Some(path) = &done.saved_to {
                    self.push(note_line(
                        &format!("✓ Previous branch saved: {path}"),
                        t.success,
                    ));
                }
                self.push(note_line(
                    &format!(
                        "✓ Back before turn {turn} ({} messages dropped, {} left)",
                        done.removed, done.left
                    ),
                    t.success,
                ));
                if done.context_rebuild_failed {
                    self.push(note_line(
                        "The history is cut, but the managed context could not be rebuilt. \
                         /fork saved the old branch; otherwise restart with --no-ctx.",
                        t.warning,
                    ));
                }
                self.refresh_ctx_usage();
                // Write the shortened history now, else the next start would
                // load the old one again.
                self.save_session();
            }
            Err(msg) => self.push(note_line(&msg, t.warning)),
        }
    }

    fn show_sessions(&mut self) {
        let sessions = crate::list_sessions(&self.workspace_dir);
        if sessions.is_empty() {
            self.push(note_line(
                "(no saved sessions for this project yet)",
                self.theme.muted,
            ));
        } else {
            self.push_lines(session_lines(&sessions, &self.theme));
            self.push(note_line(
                "Resume: agentkit --continue (latest) or --resume",
                self.theme.muted,
            ));
        }
        if let Some(path) = self.session.clone() {
            self.push(note_line(&format!("Current: {path}"), self.theme.muted));
        }
    }

    /// `/permissions` is read-only here: the approval mode and the persistent
    /// allow list (`AGENTKIT_ALLOW`, filled from `config.json`). Project
    /// guardrails and approvals given during the session are not listed.
    fn show_permissions(&mut self) {
        let t = self.theme;
        self.push(note_line(self.mode().describe(), t.accent));
        let allow = crate::config::allow_liste();
        if allow.is_empty() {
            self.push(note_line(
                "Every shell command that is not covered by the mode is asked for one by one.",
                t.muted,
            ));
        } else {
            let progs: Vec<String> = allow.into_iter().collect();
            self.push(note_line(
                &format!(
                    "Persistent allow list (AGENTKIT_ALLOW): {}",
                    progs.join(", ")
                ),
                t.cyan,
            ));
        }
    }

    fn handle_init(&mut self) {
        let t = self.theme;
        match crate::init_project_instructions(&self.workspace_dir) {
            Ok(crate::InitOutcome::Created(path)) => self.push(note_line(
                &format!("✓ {} created — fill it in and restart.", path.display()),
                t.success,
            )),
            Ok(crate::InitOutcome::Exists(path)) => self.push(note_line(
                &format!("{} already exists — nothing changed.", path.display()),
                t.warning,
            )),
            Err(e) => self.push(note_line(
                &format!("Creating the file failed: {e}"),
                t.error,
            )),
        }
    }

    fn show_context(&mut self, rest: &[&str]) {
        let (ziel, rest) = match rest.split_first() {
            Some((kopf, schwanz)) if self.kontexte.contains_key(*kopf) => {
                (Some(kopf.to_string()), schwanz)
            }
            _ => (None, rest),
        };
        let wahl = rest.first().copied().unwrap_or("");

        let (messages, report): (Vec<Value>, Option<Vec<Line<'static>>>) = match &ziel {
            Some(label) => {
                let k = &self.kontexte[label];
                (
                    k.messages.clone(),
                    k.report.as_ref().map(|r| bericht_zeilen(r, &self.theme)),
                )
            }
            None => match self.agent.as_ref() {
                Some(agent) => (
                    agent.memory.messages.clone(),
                    Some(context_lines(&context_report(agent), &self.theme)),
                ),
                None => {
                    return self.push(note_line(
                        "Der Agent arbeitet gerade — /context ist verfügbar, sobald der Lauf \
                         beendet ist.",
                        self.theme.warning,
                    ))
                }
            },
        };
        let wer = ziel.clone().unwrap_or_else(|| "(Haupt-Agent)".to_string());

        if let Ok(n) = wahl.parse::<usize>() {
            return match messages.get(n) {
                Some(m) => {
                    let roh = serde_json::to_string_pretty(m).unwrap_or_default();
                    let mut zeilen = vec![Line::from(Span::styled(
                        format!("  ⛁ {wer} · Nachricht {n} von {}", messages.len()),
                        bold(self.theme.text),
                    ))];
                    zeilen.extend(roh.lines().map(|l| Line::from(format!("  {l}"))));
                    self.push_lines(zeilen)
                }
                None => self.push(note_line(
                    &format!("{wer} hat keine Nachricht {n} (0…{}).", messages.len()),
                    self.theme.warning,
                )),
            };
        }

        if wahl.eq_ignore_ascii_case("alles") || wahl.eq_ignore_ascii_case("alle") {
            let mut zeilen = vec![Line::from(Span::styled(
                format!("  ⛁ {wer} · {} Nachrichten", messages.len()),
                bold(self.theme.text),
            ))];
            zeilen.extend(nachrichten_zeilen(&messages, &self.theme));
            let hinweis = match &ziel {
                Some(label) => format!("/context {label} <n> zeigt eine Nachricht vollständig"),
                None => "/context <n> zeigt eine Nachricht vollständig".to_string(),
            };
            zeilen.push(Line::from(Span::styled(
                format!("   {hinweis}"),
                fg(self.theme.muted),
            )));
            return self.push_lines(zeilen);
        }

        let mut zeilen = report.unwrap_or_default();
        zeilen.push(Line::from(""));
        zeilen.push(Line::from(Span::styled(
            format!(
                "   {} zeigt die Nachrichten selbst",
                match &ziel {
                    Some(label) => format!("/context {label} alles"),
                    None => "/context alles".to_string(),
                }
            ),
            fg(self.theme.muted),
        )));
        if ziel.is_none() && !self.kontexte.is_empty() {
            zeilen.push(Line::from(Span::styled(
                "   Weitere Kontexte (Sub-Agenten, Schwarm):",
                fg(self.theme.muted),
            )));
            for (label, k) in &self.kontexte {
                zeilen.push(Line::from(vec![
                    Span::styled(format!("     /context {label}"), fg(self.theme.cyan)),
                    Span::styled(
                        format!("  · {} Nachrichten", k.messages.len()),
                        fg(self.theme.muted),
                    ),
                ]));
            }
        }
        self.push_lines(zeilen);
    }

    // -------------------------------------------------------------- Events

    fn drain_events(&mut self) -> bool {
        let mut any = false;
        while let Ok(ev) = self.events.try_recv() {
            self.apply_event(ev);
            any = true;
        }
        any
    }

    fn drain_approvals(&mut self) -> bool {
        if self.pending.is_some() {
            return false;
        }
        if let Ok((cmd, resp)) = self.approval_rx.try_recv() {
            self.end_assistant();
            self.push(note_line("⚠ Shell approval requested", self.theme.warning));
            for line in cmd.split('\n') {
                self.push(note_line(line, self.theme.warning));
            }
            self.pending = Some((cmd, resp));
            self.follow = true;
            true
        } else {
            false
        }
    }

    fn reclaim_agent(&mut self) -> bool {
        let Some(running) = self.running.as_ref() else {
            return false;
        };
        match running.done.try_recv() {
            Ok(agent) => {
                self.agent = Some(agent);
                self.running = None;
                self.message_target = None;
                if self.mcp_dirty {
                    self.rewire_main();
                    self.mcp_dirty = false;
                }
                self.refresh_ctx_usage();
                self.save_session();
                self.start_queued();
                true
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.running = None;
                self.message_target = None;
                self.end_assistant();
                self.push(note_line(
                    "Der Agenten-Thread ist abgestürzt — die Sitzung lässt sich nicht \
                     fortsetzen. Mit Ctrl+C beenden und neu starten.",
                    self.theme.error,
                ));
                if !self.queue.is_empty() {
                    self.push(note_line(
                        &format!("{} vorgemerkte Eingabe(n) verworfen.", self.queue.len()),
                        self.theme.error,
                    ));
                    self.queue.clear();
                }
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
        }
    }

    fn apply_event(&mut self, ev: AgentEvent) {
        if let Some(t) = ev.thinking_text() {
            if crate::strategy::is_main_agent(&ev.source, ev.task_id) {
                self.stream_thinking(t);
            }
            return;
        }
        let fremd = !ev.source.is_empty();
        match ev.data {
            EventData::Step { step } => {
                if fremd {
                    self.aktivitaet(&ev.source).step = step;
                } else if let Some(run) = self.running.as_mut() {
                    run.step = step;
                }
                self.end_assistant();
                self.detail_lines.push(step_line(step, &self.theme));
            }
            EventData::ToolCall { name, args } => {
                self.end_assistant();
                self.detail_lines
                    .extend(toolcall_lines(&name, &args, &ev.source, &self.theme));
                let kurz = args_kurz(&args);
                if fremd {
                    let a = self.aktivitaet(&ev.source);
                    a.tools += 1;
                    a.zuletzt = format!("{name} {kurz}");
                } else {
                    self.lines.push(tool_line(
                        ToolStatus::Laeuft,
                        &name,
                        &kurz,
                        None,
                        &self.theme,
                    ));
                    if !ev.call_id.is_empty() {
                        let zeile = self.lines.len() - 1;
                        self.offen.insert(
                            ev.call_id,
                            OffenerAufruf {
                                zeile,
                                name,
                                kurz,
                                fehler: false,
                            },
                        );
                    }
                }
            }
            EventData::ToolResult { name, result } => {
                self.end_assistant();
                self.detail_lines
                    .extend(toolresult_lines(&name, &result, &self.theme));
                let ergebnis = ergebnis_kurz(&result);
                if fremd {
                    if ev.call_id.is_empty() {
                        if let Some(a) = self.aktiv.iter_mut().find(|a| a.source == ev.source) {
                            a.zuletzt = ergebnis;
                        }
                    }
                } else if let Some(o) = self.offen.remove(&ev.call_id) {
                    let status = if o.fehler || result.starts_with("ERROR") {
                        ToolStatus::Fehler
                    } else {
                        ToolStatus::Ok
                    };
                    if let Some(zeile) = self.lines.get_mut(o.zeile) {
                        *zeile = tool_line(status, &o.name, &o.kurz, Some(&ergebnis), &self.theme);
                    }
                } else {
                    self.lines.push(Line::from(Span::styled(
                        format!("    ⎿ {name}: {ergebnis}"),
                        fg(self.theme.muted),
                    )));
                }
            }
            EventData::TextDelta(t) => {
                if !fremd {
                    self.stream_text(&t);
                }
            }
            EventData::Final(t) => {
                let ist_plan = self.pending_plan.as_ref().is_some_and(|(_, p)| *p == t);
                if !fremd && !ist_plan && self.assistant_start.is_none() && !t.is_empty() {
                    self.stream_text(&t);
                }
                self.end_assistant();
            }
            EventData::Plan(steps) => {
                self.end_assistant();
                self.detail_lines
                    .extend(plan_lines(&render_steps(&steps, "\n"), &self.theme));
                let texte: Vec<String> = steps.iter().map(|s| s.step.clone()).collect();
                if texte != self.plan_schritte {
                    self.lines
                        .extend(plan_lines(&render_steps(&steps, "\n"), &self.theme));
                    self.plan_schritte = texte;
                } else {
                    self.lines.push(plan_fortschritt_line(&steps, &self.theme));
                }
            }
            EventData::Planning(plan) => {
                self.end_assistant();
                let text = plan.render();
                self.push_lines(plan_lines(&text, &self.theme));
                if let Some(task) = self.planning_task.take() {
                    self.pending_plan = Some((task, text));
                    self.push(note_line(crate::PLAN_REPLY_HINT, self.theme.warning));
                }
            }
            EventData::Error { name, error } => {
                self.end_assistant();
                let zeile = error_line(name.as_deref(), &error, &self.theme);
                self.detail_lines.push(zeile.clone());
                if fremd {
                    // Sub-Agent sieht seinen Fehler selbst.
                } else if let Some(o) = self.offen.get_mut(&ev.call_id) {
                    o.fehler = true;
                } else {
                    self.lines.push(zeile);
                }
            }
            EventData::Cancelled { where_ } => {
                self.end_assistant();
                self.push(note_line(
                    &format!("⨯ abgebrochen ({where_})"),
                    self.theme.error,
                ));
            }
            EventData::BackgroundResult { id, kind, result } => {
                self.end_assistant();
                self.push(note_line(
                    &format!("⇠ Hintergrund-Ergebnis {id} ({kind}) eingespielt"),
                    self.theme.cyan,
                ));
                self.detail_lines
                    .extend(toolresult_lines(&id, &result, &self.theme));
            }
            EventData::Structured { kind, payload } if kind == crate::USER_MESSAGE => {
                if let Some(text) = payload["text"].as_str() {
                    self.end_assistant();
                    self.push_lines(user_lines(text, &self.theme));
                }
            }
            EventData::Structured { kind, payload } if kind == crate::CONTEXT_SNAPSHOT => {
                if fremd {
                    self.kontexte
                        .entry(ev.source.clone())
                        .or_default()
                        .uebernimm(&payload);
                }
            }
            EventData::Done if fremd => {
                if let Some(i) = self.aktiv.iter().position(|a| a.source == ev.source) {
                    let a = self.aktiv.remove(i);
                    self.push(Line::from(Span::styled(
                        format!(
                            "  ✓ {} fertig · {} Schritte · {} Tools · {}",
                            one_line(&a.source, 40),
                            a.step.max(1),
                            a.tools,
                            fmt_dauer(a.started)
                        ),
                        fg(self.theme.muted),
                    )));
                }
            }
            EventData::Done => {
                self.planning_task = None;
                self.aktiv.clear();
                for (_, o) in std::mem::take(&mut self.offen) {
                    if let Some(zeile) = self.lines.get_mut(o.zeile) {
                        *zeile =
                            tool_line(ToolStatus::Abgebrochen, &o.name, &o.kurz, None, &self.theme);
                    }
                }
            }
            EventData::TokenUsage(u) => self.usage.add(&u),
            EventData::Structured { kind, payload } if kind == crate::MODEL_FALLBACK => {
                if let Some(line) = crate::model_fallback_line(&payload) {
                    self.end_assistant();
                    self.push(note_line(&line, self.theme.warning));
                }
            }
            EventData::Structured { kind, payload } if kind == crate::CONNECT_RETRY => {
                if let Some(line) = crate::connect_retry_line(&payload) {
                    self.end_assistant();
                    self.push(note_line(&format!("⟳ {line}"), self.theme.warning));
                }
            }
            EventData::Structured { .. } | EventData::None => {}
        }
    }

    fn aktivitaet(&mut self, source: &str) -> &mut Aktivitaet {
        let i = match self.aktiv.iter().position(|a| a.source == source) {
            Some(i) => i,
            None => {
                self.aktiv.push(Aktivitaet {
                    source: source.to_string(),
                    started: Instant::now(),
                    step: 0,
                    tools: 0,
                    zuletzt: String::new(),
                });
                self.aktiv.len() - 1
            }
        };
        &mut self.aktiv[i]
    }

    /// Append directly to the last span so a long single line costs only
    /// one growing string, even when the detailed view is hidden.
    fn stream_thinking(&mut self, t: &str) {
        for part in t.split_inclusive('\n') {
            let tail = self
                .thinking_tail
                .filter(|(n, _)| *n == self.detail_lines.len());
            if !matches!(tail, Some((_, false))) {
                self.detail_lines
                    .push(thinking_line(tail.is_none(), &self.theme));
            }
            let line = self.detail_lines.last_mut().unwrap();
            let text = line.spans.last_mut().unwrap().content.to_mut();
            let terminated = part.ends_with('\n');
            text.push_str(part.strip_suffix('\n').unwrap_or(part));
            // A CRLF pair may straddle two provider chunks.
            if terminated && text.ends_with('\r') {
                text.pop();
            }
            self.thinking_tail = Some((self.detail_lines.len(), terminated));
        }
    }

    fn stream_text(&mut self, t: &str) {
        if self.thinking_tail.take().is_some() {
            if let Some((_, detail_start)) = &mut self.assistant_start {
                *detail_start = self.detail_lines.len();
                self.detail_text_offset = self.assistant_buf.len();
            }
        }
        if self.assistant_start.is_none() {
            self.assistant_start = Some((self.lines.len(), self.detail_lines.len()));
            self.assistant_buf.clear();
        }
        self.assistant_buf.push_str(t);
        self.rerender_assistant();
    }

    fn rerender_assistant(&mut self) {
        let Some((start, detail_start)) = self.assistant_start else {
            return;
        };
        let block = self.answer_lines(&self.assistant_buf);
        self.lines.truncate(start);
        self.detail_lines.truncate(detail_start);
        if self.detail_text_offset == 0 {
            self.detail_lines.extend(block.iter().cloned());
        } else {
            let tail = self.answer_lines(&self.assistant_buf[self.detail_text_offset..]);
            self.detail_lines.extend(tail);
        }
        self.lines.extend(block);
    }

    fn answer_lines(&self, text: &str) -> Vec<Line<'static>> {
        let raw_block = render_markdown_block(text, &self.theme);
        let mut block: Vec<Line<'static>> = Vec::with_capacity(raw_block.len());
        for (i, mut line) in raw_block.into_iter().enumerate() {
            let mut spans = if i == 0 {
                vec![Span::styled("  ✦ ", bold(self.theme.accent))]
            } else {
                vec![Span::raw("    ")]
            };
            spans.append(&mut line.spans);
            block.push(Line::from(spans));
        }
        block
    }

    fn end_assistant(&mut self) {
        self.assistant_start = None;
        self.assistant_buf.clear();
        self.detail_text_offset = 0;
        self.thinking_tail = None;
    }

    fn push(&mut self, line: Line<'static>) {
        self.detail_lines.push(line.clone());
        self.lines.push(line);
    }

    fn push_lines(&mut self, lines: Vec<Line<'static>>) {
        self.detail_lines.extend(lines.iter().cloned());
        self.lines.extend(lines);
    }

    fn draw(&mut self, f: &mut Frame) {
        draw_app(self, f);
        // `Paragraph` puts control characters into the cells, and the backend
        // prints the cells unchanged. Tool output must not steer the terminal.
        for cell in &mut f.buffer_mut().content {
            if cell.symbol().contains(char::is_control) {
                cell.set_symbol(" ");
            }
        }
    }
}

/// Verstrichene Zeit seit `seit` als `m:ss`.
pub(crate) fn fmt_dauer(seit: Instant) -> String {
    let s = seit.elapsed().as_secs();
    format!("{}:{:02}", s / 60, s % 60)
}

/// What a successful `/rewind` or `/fork` did, for display.
struct RewindDone {
    saved_to: Option<String>,
    removed: usize,
    left: usize,
    context_rebuild_failed: bool,
}

/// Cuts `agent` back to before `turn` (1-based); with `fork_to` the old branch
/// is saved to that file first. Check first, write second: the branch file is
/// only written when the cut will succeed, else a file would stay behind for a
/// rewind that never happened. `Err` is a message for the user.
fn rewind_agent(
    agent: &mut Agent,
    turn: usize,
    fork_to: Option<&str>,
) -> Result<RewindDone, String> {
    if turn == 0 || turn > agent.memory.turn_starts().len() {
        return Err(format!(
            "Turn {turn} does not exist — /rewind lists the turns."
        ));
    }
    let saved_to = match fork_to {
        Some(path) => {
            if std::path::Path::new(path).exists() {
                return Err(format!(
                    "{path} already exists — not overwriting an earlier branch, nothing changed."
                ));
            }
            agent
                .memory
                .save(path)
                .map_err(|e| format!("Saving the branch failed, nothing changed: {e}"))?;
            Some(path.to_string())
        }
        None => None,
    };
    let before = agent.memory.messages.len();
    let context_rebuild_failed = match agent.rewind_to_turn(turn) {
        crate::RewindOutcome::Done(_) => false,
        crate::RewindOutcome::ContextManaged => true,
        crate::RewindOutcome::NoSuchTurn => return Err("Rewind not executed.".to_string()),
    };
    let left = agent.memory.messages.len();
    Ok(RewindDone {
        saved_to,
        removed: before - left,
        left,
        context_rebuild_failed,
    })
}

/// Bewegt eine Panel-Auswahl um `delta` (±1), begrenzt auf `[0, len-1]`.
fn mcp_move_sel(sel: usize, len: usize, delta: i32) -> usize {
    if len == 0 {
        return 0;
    }
    let max = len - 1;
    if delta < 0 {
        sel.saturating_sub(delta.unsigned_abs() as usize)
    } else {
        (sel + delta as usize).min(max)
    }
}

/// Nur ein verbundener Server öffnet Ebene 2 (Index 0).
fn mcp_enter_ebene2(verbunden: bool) -> Option<usize> {
    verbunden.then_some(0)
}

#[cfg(test)]
mod tests {
    use super::input::PASTE_MIN_MIT_ENTER;
    use super::markdown::{
        highlight_json, is_table_separator, style_inline, style_markdown_spans, welcome_lines,
        CTX_COLS, CTX_ROWS, RESULT_MAX_LINES,
    };
    use super::*;
    use crate::app::{fmt_count, fmt_pct, fmt_tokens};
    use crate::ContextReport;
    use ratatui::style::Modifier;
    use ratatui::text::Text;
    use ratatui::widgets::{Paragraph, Wrap};

    fn text_of(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn buf(text: &str, cursor: usize) -> InputBuffer {
        InputBuffer {
            chars: text.chars().collect(),
            cursor,
        }
    }

    fn taste(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn render_to_string(app: &mut App, w: u16, h: u16) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..h {
            for x in 0..w {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn app_mit_laufendem_auftrag() -> (App, mpsc::Sender<Agent>) {
        let agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![]))).build();
        let (_tx, approval_rx) = mpsc::channel();
        let mut app = App::new(
            agent,
            "test".to_string(),
            Arc::new(AtomicBool::new(true)),
            approval_rx,
            Arc::new(McpHub::empty()),
            ToolRegistry::new(),
        );
        let (done_tx, done) = mpsc::channel();
        app.running = Some(Running {
            done,
            cancel: new_cancel(),
            started: Instant::now(),
            step: 0,
        });
        (app, done_tx)
    }

    #[test]
    fn f4_keeps_the_draft_when_plan_is_selected_during_execution() {
        let (mut app, _done) = app_mit_laufendem_auftrag();
        app.set_mode(crate::SessionMode::Auto);
        let run = app
            .run_strategy
            .prepare_input(app.agent.as_ref().unwrap(), &new_cancel());
        app.message_target = Some(run.clone());
        app.on_key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.mode(), crate::SessionMode::Plan);
        assert!(app.approval_mode.load(Ordering::Relaxed));
        app.input.set_text("plan this change");
        app.on_key(KeyCode::F(4), KeyModifiers::NONE);
        assert_eq!(app.input.text(), "plan this change");
        assert!(app.queue.is_empty());
        assert!(app.mode_short_label().contains("next turn"));
        run.release();
    }

    #[test]
    fn f4_injects_into_the_worker_and_leaves_type_ahead_alone() {
        let mut app = app_bereit();
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![
            vec![crate::Chunk::tool(0, "a", "wait", "{}")],
            vec![crate::Chunk::text("done")],
        ]));
        let (started, ready) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let gate = std::sync::Mutex::new(gate);
        let mut tools = ToolRegistry::new();
        tools.add("wait", "", serde_json::json!({}), move |_| {
            started.send(()).unwrap();
            gate.lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok("ready".into())
        });
        app.agent = Some(Agent::new(llm.clone(), tools));
        app.start_task("start".into());
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        app.input.set_text("later");
        app.submit();
        app.input.set_text("/reset");
        app.on_key(KeyCode::F(4), KeyModifiers::NONE);
        assert_eq!(app.input.text(), "/reset");
        app.input.set_text("use the new scope");
        app.on_key(KeyCode::F(4), KeyModifiers::NONE);
        assert!(app.input.is_empty());
        assert_eq!(app.queue, ["later"]);
        release.send(()).unwrap();
        app.running
            .as_ref()
            .unwrap()
            .done
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        app.drain_events();
        assert!(all_text(&app).contains("use the new scope"));
        assert_eq!(
            llm.seen_messages.lock().unwrap()[1].last().unwrap()["content"],
            "use the new scope"
        );
        app.input.set_text("too late");
        app.on_key(KeyCode::F(4), KeyModifiers::NONE);
        assert_eq!(app.input.text(), "too late");
    }

    fn app_bereit() -> App {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        app.running = None;
        app
    }

    fn tool_call(name: &str, args: Value, source: &str, id: &str) -> AgentEvent {
        AgentEvent::with_meta(
            crate::events::TOOL_CALL,
            EventData::ToolCall {
                name: name.to_string(),
                args,
            },
            0,
            source.to_string(),
        )
        .with_call_id(id)
    }

    fn tool_result(name: &str, result: &str, source: &str, id: &str) -> AgentEvent {
        AgentEvent::with_meta(
            crate::events::TOOL_RESULT,
            EventData::ToolResult {
                name: name.to_string(),
                result: result.to_string(),
            },
            0,
            source.to_string(),
        )
        .with_call_id(id)
    }

    #[test]
    fn tool_output_puts_no_control_characters_on_the_screen() {
        let text = "a\x1b[2Jb\x1b]0;title\x07c";
        for detail in [false, true] {
            let mut app = app_bereit();
            app.details = detail;
            app.apply_event(tool_result("run_shell", text, "", "c1"));
            app.apply_event(AgentEvent::with_meta(
                crate::events::ERROR,
                EventData::Error {
                    name: None,
                    error: text.to_string(),
                },
                0,
                String::new(),
            ));
            let screen = render_to_string(&mut app, 100, 40);
            assert_eq!(screen.matches("a [2Jb ]0;title c").count(), 2, "{screen}");
            assert!(!screen.replace('\n', "").contains(char::is_control));
        }
    }

    // --------------------------------------------------- Bestehende Verträge

    #[test]
    fn scroll_zaehlung_entspricht_ratatui_wrap() {
        let rows = |s: &str, w: u16| {
            Paragraph::new(Text::from(vec![Line::raw(s.to_string())]))
                .wrap(Wrap { trim: false })
                .line_count(w)
        };
        assert_eq!(rows(&"a".repeat(25), 10), 3);
        assert_eq!(rows("aaaaaa bbbbbb cccccc", 10), 3);
        assert_eq!(rows(&"🤖".repeat(8), 10), 2);
    }

    #[test]
    fn input_einfuegen_und_loeschen_am_cursor() {
        let mut b = buf("abc", 1);
        b.insert('x');
        assert_eq!(b.text(), "axbc");
        assert_eq!(b.cursor, 2);
        b.backspace();
        assert_eq!(b.text(), "abc");
        assert_eq!(b.cursor, 1);
        b.delete();
        assert_eq!(b.text(), "ac");
        let mut b = buf("a", 0);
        b.backspace();
        b.left();
        assert_eq!((b.text().as_str(), b.cursor), ("a", 0));
        b.right();
        b.right();
        assert_eq!(b.cursor, 1);
        b.delete();
        assert_eq!(b.text(), "a");
    }

    #[test]
    fn context_zeigt_nachrichten_und_fremde_agenten() {
        let mut app = app_bereit();
        app.agent
            .as_mut()
            .unwrap()
            .memory
            .add_user("MEINE-FRAGE an den Haupt-Agenten");

        app.apply_event(AgentEvent::structured(
            crate::CONTEXT_SNAPSHOT,
            serde_json::json!({
                "messages_from": 0,
                "messages_total": 2,
                "messages": [
                    {"role": "system", "content": "SUB-SYSTEM-PROMPT"},
                    {"role": "assistant", "content": "SUB-ANTWORT"},
                ],
                "report": {"segments": [{"label": "Verlauf", "tokens": 12, "count": 2}],
                           "total": 12, "budget": 100, "managed": false},
            }),
            -1,
            "explorer:Wien",
        ));

        let text = |app: &App, ab: usize| -> String {
            app.lines[ab..]
                .iter()
                .map(text_of)
                .collect::<Vec<_>>()
                .join("\n")
        };

        let ab = app.lines.len();
        app.show_context(&[]);
        let uebersicht = text(&app, ab);
        assert!(uebersicht.contains("/context alles"));
        assert!(uebersicht.contains("/context explorer:Wien"));

        let ab = app.lines.len();
        app.show_context(&["alles"]);
        assert!(text(&app, ab).contains("MEINE-FRAGE"));

        let ab = app.lines.len();
        app.show_context(&["explorer:Wien", "alles"]);
        let sub = text(&app, ab);
        assert!(sub.contains("SUB-SYSTEM-PROMPT"));
        assert!(sub.contains("SUB-ANTWORT"));

        let ab = app.lines.len();
        app.show_context(&["explorer:Wien", "1"]);
        let eine = text(&app, ab);
        assert!(eine.contains("SUB-ANTWORT"));
        assert!(!eine.contains("SUB-SYSTEM-PROMPT"));

        let ab = app.lines.len();
        app.show_context(&["explorer:Wien", "99"]);
        assert!(text(&app, ab).contains("keine Nachricht 99"));
    }

    #[test]
    fn eingabe_waehrend_des_laufs_wird_vorgemerkt() {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        app.input.insert_str("erste frage");
        app.submit();
        app.input.insert_str("zweite frage");
        app.submit();

        assert_eq!(app.queue.len(), 2);
        assert_eq!(app.queue[0], "erste frage");
        assert_eq!(app.queue[1], "zweite frage");
        assert!(app.input.is_empty());
        assert!(app.running.is_some());
    }

    #[test]
    fn tui_slash_befehle_werden_lokal_beantwortet() {
        let mut app = app_bereit();
        assert!(app.handle_slash("/help"));
        assert!(app.handle_slash("/tools"));
        assert!(app.handle_slash("/context"));
        assert!(app.handle_slash("/ctx"));
        assert!(app.handle_slash("/status"));
        assert!(app.handle_slash("/theme"));
        assert!(app.handle_slash("/tips"));
        assert!(app.handle_slash("/mode"));
        assert!(!app.handle_slash("/gibtsnicht"));
        assert!(!app.handle_slash("/wie geht das"));
    }

    #[test]
    fn tui_reset_behaelt_den_system_prompt() {
        let mut app = app_bereit();
        let agent = app.agent.as_mut().unwrap();
        agent.memory = crate::ShortTermMemory::new(Some("Testsystem"));
        agent.memory.add_user("eine frage");
        assert_eq!(app.agent.as_ref().unwrap().memory.messages.len(), 2);

        assert!(app.handle_slash("/reset"));

        let mem = &app.agent.as_ref().unwrap().memory;
        assert_eq!(mem.messages.len(), 1);
        assert_eq!(mem.messages[0]["content"], "Testsystem");
    }

    /// Baut den Coding-Agenten genau so, wie es das TUI tut — mit einem
    /// Skript-LLM statt des echten Anbieters.
    fn tui_coding_agent(cfg: &TuiConfig) -> (Agent, ToolRegistry) {
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![]));
        let approve: ApproveFn = Arc::new(|_| true);
        let (agent, _, _, _, mcp_base, _) =
            build_coding_agent(llm, &coding_config(cfg), approve, Arc::new(McpHub::empty()));
        (agent, mcp_base)
    }

    fn tui_test_workspace(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit_tui_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn demo_tui_reports_dry_run_and_keeps_it_on_rewire() {
        for dry_run in [false, true] {
            let cfg = TuiConfig {
                force_demo: true,
                dry_run,
                ..TuiConfig::default()
            };
            let hub = Arc::new(McpHub::empty());
            let mode = Arc::new(AtomicBool::new(true));
            let (mut agent, _, mut base, notes, _, _) =
                build_agent(&cfg, mode, mpsc::channel().0, hub.clone());
            let announced = notes.iter().any(|(s, _)| s == crate::app::DRY_RUN_NOTICE);
            assert_eq!(announced, dry_run);
            base.add("write_note", "", Value::Null, |_| Ok("ran".into()));
            hub.rewire(&mut agent, &base);
            let result = agent.tools.call("write_note", Value::Null).unwrap();
            assert_eq!(result.starts_with("[dry-run]"), dry_run);
        }
    }

    #[test]
    fn tui_reicht_dry_run_verify_und_shell_timeout_durch() {
        let dir = tui_test_workspace("dryrun");
        let cfg = TuiConfig {
            workspace: dir.to_str().unwrap().to_string(),
            subagents: false,
            project_instructions: false,
            dry_run: true,
            verify: true,
            shell_timeout: 900,
            helper_ctx_budget: Some(12_000),
            ..TuiConfig::default()
        };

        let acfg = coding_config(&cfg);
        assert!(acfg.dry_run && acfg.verify);
        assert_eq!(acfg.shell_timeout, 900);
        assert_eq!(acfg.helper_ctx_budget, Some(12_000));

        let (agent, mcp_base) = tui_coding_agent(&cfg);
        assert!(agent.verify_before_final);
        let args = serde_json::json!({"path": "neu.txt", "content": "hallo"});
        let antwort = agent.tools.call("write_file", args.clone()).unwrap();
        assert!(antwort.starts_with("[dry-run]"), "{antwort}");
        // Auch die Basis, aus der das MCP-Panel neu verdrahtet, bleibt gesperrt.
        let antwort = mcp_base.call("write_file", args).unwrap();
        assert!(antwort.starts_with("[dry-run]"), "{antwort}");
        assert!(!dir.join("neu.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tui_tools_auswahl_entfernt_schreibende_werkzeuge() {
        let dir = tui_test_workspace("tools");
        let cfg = TuiConfig {
            workspace: dir.to_str().unwrap().to_string(),
            subagents: false,
            project_instructions: false,
            ..TuiConfig::default()
        };
        let (mut agent, mut mcp_base) = tui_coding_agent(&cfg);
        assert!(agent.tools.has("write_file") && agent.tools.has("run_shell"));

        let notiz = restrict_tools(
            &mut agent,
            &mut mcp_base,
            &McpHub::empty(),
            "read_only,gibtsnicht",
        );
        // `read_only` ist kein Werkzeugname, sondern die Kurzform — wie im CLI
        // gilt das nur allein; in einer Liste ist es unbekannt.
        assert!(notiz.is_some());
        for reg in [&agent.tools, &mcp_base] {
            assert!(!reg.has("write_file") && !reg.has("run_shell"));
        }

        let (mut agent, mut mcp_base) = tui_coding_agent(&cfg);
        restrict_tools(&mut agent, &mut mcp_base, &McpHub::empty(), "read_only");
        for reg in [&agent.tools, &mcp_base] {
            assert!(reg.has("read_file") && !reg.has("write_file") && !reg.has("run_shell"));
        }

        let (mut agent, mut mcp_base) = tui_coding_agent(&cfg);
        assert!(restrict_tools(&mut agent, &mut mcp_base, &McpHub::empty(), "none").is_none());
        assert!(agent.tools.names().is_empty() && mcp_base.names().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// #148: `--tools` gilt auch nach dem Umschalten im MCP-Panel (F2). Ein
    /// MCP-Server als `sh`-Skript, der zwei Tools anbietet, zunächst aus.
    #[cfg(unix)]
    #[test]
    fn tui_tools_auswahl_gilt_nach_mcp_umschalten() {
        let skript = r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"tools/list"'*) r='{"tools":[{"name":"a","inputSchema":{"type":"object"}},{"name":"b","inputSchema":{"type":"object"}}]}' ;;
    *) r='{}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done"#;
        let spec = crate::McpServerSpec {
            name: "srv".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), skript.to_string()],
            env: Vec::new(),
            disabled: false,
            tools: Vec::new(),
        };
        let hub = Arc::new(McpHub::connect(vec![spec], |_| false, true));
        assert!(hub.servers[0].is_connected(), "{:?}", hub.servers[0].error);
        let dir = tui_test_workspace("tools_mcp");
        let cfg = TuiConfig {
            workspace: dir.to_str().unwrap().to_string(),
            subagents: false,
            project_instructions: false,
            ..TuiConfig::default()
        };
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![]));
        let approve: ApproveFn = Arc::new(|_| true);
        let (mut agent, _, _, _, mut mcp_base, _) =
            build_coding_agent(llm, &coding_config(&cfg), approve, hub.clone());

        restrict_tools(&mut agent, &mut mcp_base, &hub, "read_file,mcp__srv__a");
        hub.set_enabled("srv", true).unwrap();
        hub.rewire(&mut agent, &mcp_base);

        let mut namen = agent.tools.names();
        namen.sort();
        assert_eq!(namen, ["mcp__srv__a", "read_file"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tui_laedt_sitzung_und_ergaenzt_den_system_prompt() {
        let pfad =
            std::env::temp_dir().join(format!("agentkit_tuiload_{}.json", std::process::id()));
        let pfad = pfad.to_str().unwrap().to_string();
        let mut ohne_system = crate::ShortTermMemory::new(None);
        ohne_system.add_user("alte frage");
        ohne_system.save(&pfad).unwrap();

        let mut agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![])))
            .system("Testsystem")
            .build();
        let (text, _) = load_session(&mut agent, &pfad);

        assert!(text.starts_with("Sitzung geladen"), "{text}");
        assert_eq!(agent.memory.messages[0]["role"], "system");
        assert!(agent.memory.messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("Testsystem"));
        assert_eq!(agent.memory.messages[1]["content"], "alte frage");
        std::fs::remove_file(&pfad).ok();
    }

    #[test]
    fn tui_speichert_die_sitzung() {
        let pfad =
            std::env::temp_dir().join(format!("agentkit_tuises_{}.json", std::process::id()));
        let pfad = pfad.to_str().unwrap().to_string();
        std::fs::remove_file(&pfad).ok();

        let mut app = app_bereit();
        app.session = Some(pfad.clone());
        app.agent.as_mut().unwrap().memory.add_user("gemerkt");

        app.save_session();

        let geladen = crate::ShortTermMemory::load(&pfad).unwrap();
        assert!(geladen.messages.iter().any(|m| m["content"] == "gemerkt"));
        std::fs::remove_file(&pfad).ok();
    }

    #[test]
    fn reclaim_laesst_die_warteschlange_abfliessen() {
        let (mut app, done_tx) = app_mit_laufendem_auftrag();
        app.input.insert_str("/context");
        app.submit();
        app.input.insert_str("echte frage");
        app.submit();
        assert_eq!(app.queue.len(), 2);

        let agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![]))).build();
        done_tx.send(agent).unwrap();
        app.reclaim_agent();

        assert!(app.queue.is_empty());
        assert!(app.running.is_some());
    }

    #[test]
    fn absturz_verwirft_die_warteschlange() {
        let (mut app, done_tx) = app_mit_laufendem_auftrag();
        app.input.insert_str("kommt nie dran");
        app.submit();
        assert_eq!(app.queue.len(), 1);

        drop(done_tx);
        app.reclaim_agent();

        assert!(app.queue.is_empty());
        assert!(app.running.is_none());
        let text: String = app.lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(text.contains("verworfen"), "{text}");
    }

    #[test]
    fn abbruch_verwirft_die_warteschlange() {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        app.input.insert_str("kommt noch");
        app.submit();
        assert_eq!(app.queue.len(), 1);

        app.on_key(KeyCode::Esc, KeyModifiers::NONE);

        assert!(app.queue.is_empty());
        assert!(app.running.as_ref().unwrap().cancel.load(Ordering::Relaxed));
        assert!(!app.should_quit);
    }

    #[test]
    fn nachruecken_ueberschreibt_die_eingabe_nicht() {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        app.input.insert_str("vorgemerkt");
        app.submit();
        app.running = None;
        app.input.insert_str("halb getippt");

        app.start_queued();

        assert!(app.queue.is_empty());
        assert_eq!(app.input.text(), "halb getippt");
    }

    #[test]
    fn input_insert_str_fuegt_am_cursor_ein() {
        let mut b = buf("ad", 1);
        b.insert_str("b\nc");
        assert_eq!(b.text(), "ab\ncd");
        assert_eq!(b.cursor, 4);
    }

    #[test]
    fn input_home_end_beziehen_sich_auf_logische_zeile() {
        let mut b = buf("erste\nzweite zeile", 9);
        b.home();
        assert_eq!(b.cursor, 6);
        b.end_of_line();
        assert_eq!(b.cursor, 18);
        let mut b = buf("erste\nzweite", 2);
        b.end_of_line();
        assert_eq!(b.cursor, 5);
    }

    #[test]
    fn input_ctrl_w_und_ctrl_u_und_ctrl_k() {
        let mut b = buf("eins zwei  ", 11);
        b.delete_word_back();
        assert_eq!(b.text(), "eins ");
        let mut b = buf("a\nbc def", 8);
        b.kill_line_start();
        assert_eq!(b.text(), "a\n");
        assert_eq!(b.cursor, 2);
        let mut b = buf("hallo welt\nzweite", 5);
        b.kill_line_end();
        assert_eq!(b.text(), "hallo\nzweite");
    }

    #[test]
    fn input_layout_bricht_hart_um() {
        let b = buf(&"a".repeat(25), 25);
        let lay = b.layout(10);
        assert_eq!(lay.rows.len(), 3);
        assert_eq!(lay.rows[0].chars().count(), 10);
        assert_eq!((lay.cursor_row, lay.cursor_col), (2, 5));
    }

    #[test]
    fn input_layout_exakt_volle_zeile_hat_cursor_reserve() {
        let b = buf(&"a".repeat(10), 10);
        let lay = b.layout(10);
        assert_eq!(lay.rows.len(), 2);
        assert_eq!(lay.rows[1], "");
        assert_eq!((lay.cursor_row, lay.cursor_col), (1, 0));
    }

    #[test]
    fn input_layout_mehrzeilig_mit_cursor_in_erster_zeile() {
        let b = buf("kurz\nlang lang lang", 2);
        let lay = b.layout(80);
        assert_eq!(
            lay.rows,
            vec!["kurz".to_string(), "lang lang lang".to_string()]
        );
        assert_eq!((lay.cursor_row, lay.cursor_col), (0, 2));
        let b = buf("kurz\nx", 4);
        let lay = b.layout(80);
        assert_eq!((lay.cursor_row, lay.cursor_col), (0, 4));
    }

    #[test]
    fn input_layout_leer_und_endend_mit_newline() {
        let lay = buf("", 0).layout(10);
        assert_eq!(lay.rows, vec![String::new()]);
        assert_eq!((lay.cursor_row, lay.cursor_col), (0, 0));
        let lay = buf("ab\n", 3).layout(10);
        assert_eq!(lay.rows, vec!["ab".to_string(), String::new()]);
        assert_eq!((lay.cursor_row, lay.cursor_col), (1, 0));
    }

    #[test]
    fn input_layout_wraps_by_terminal_columns() {
        // Each CJK char is two columns wide: five fit into ten columns.
        let text = "\u{4f60}".repeat(6);
        let lay = buf(&text, 6).layout(10);
        assert_eq!(lay.rows.len(), 2);
        assert_eq!(lay.rows[0].chars().count(), 5);
        assert_eq!(lay.rows[1].chars().count(), 1);
        assert_eq!((lay.cursor_row, lay.cursor_col), (1, 2));
        // A wide char that does not fit the rest of the row starts the next one.
        let lay = buf("abcd\u{4f60}\u{4f60}", 4).layout(5);
        assert_eq!(lay.rows, vec!["abcd", "\u{4f60}\u{4f60}"]);
        assert_eq!((lay.cursor_row, lay.cursor_col), (1, 0));
        // A char wider than the field still lands in a row (no endless loop).
        let lay = buf("\u{4f60}", 1).layout(1);
        assert_eq!(lay.rows, vec!["\u{4f60}".to_string(), String::new()]);
        assert_eq!((lay.cursor_row, lay.cursor_col), (1, 0));
    }

    #[test]
    fn transcript_follows_the_tail_past_65535_wrapped_rows() {
        let mut app = app_bereit();
        app.show_welcome = false;
        // A `scroll as u16` cast wraps here and shows rows from the middle.
        app.lines = (0..70_000)
            .map(|i| Line::raw(format!("row-{i:05}")))
            .collect();
        let out = render_to_string(&mut app, 40, 12);
        assert!(out.contains("row-69999"), "tail of the transcript missing");
        assert!(!out.contains("row-04464"), "wrapped offset shows old rows");
        // Scrolled up by a few rows: still the right window, not a wrapped one.
        app.follow = false;
        app.scroll_by(-3);
        let out = render_to_string(&mut app, 40, 12);
        assert!(out.contains("row-69996"));
    }

    #[test]
    fn highlight_json_pretty_breaks_and_indents() {
        let t = Theme::default();
        let v = serde_json::json!({"a": 1, "b": [true, null]});
        let lines = highlight_json(&v, true, &t);
        assert!(lines.len() > 3);
        assert_eq!(text_of(&lines[0]), "{");
        assert!(text_of(&lines[1]).starts_with("  \"a\": 1"));
        assert_eq!(text_of(lines.last().unwrap()), "}");
    }

    #[test]
    fn highlight_json_compact_is_single_line() {
        let t = Theme::default();
        let v = serde_json::json!({"path": "inbox"});
        let lines = highlight_json(&v, false, &t);
        assert_eq!(lines.len(), 1);
        assert_eq!(text_of(&lines[0]), "{\"path\":\"inbox\"}");
    }

    #[test]
    fn toolcall_short_args_inline() {
        let t = Theme::default();
        let lines = toolcall_lines("list_files", &serde_json::json!({"path": "inbox"}), "", &t);
        assert_eq!(lines.len(), 1);
        assert!(text_of(&lines[0]).contains("list_files({\"path\":\"inbox\"})"));
    }

    #[test]
    fn toolcall_long_args_multiline() {
        let t = Theme::default();
        let big = serde_json::json!({
            "command": "pwsh -File tools/gobd-manifest.ps1 -Source 'inbox/x.pdf' -Dir 'out/BK'"
        });
        let lines = toolcall_lines("run_shell", &big, "", &t);
        assert!(lines.len() >= 3);
        assert!(text_of(&lines[0]).ends_with("run_shell("));
        assert_eq!(text_of(lines.last().unwrap()).trim(), ")");
    }

    #[test]
    fn toolresult_json_is_prettified() {
        let t = Theme::default();
        let out = r#"{"format":"zugferd","artefakte":5}"#;
        let lines = toolresult_lines("run_shell", out, &t);
        assert!(lines.len() > 1);
        assert!(text_of(&lines[0]).contains("run_shell:"));
    }

    #[test]
    fn toolresult_multiline_text_preserved() {
        let t = Theme::default();
        let lines = toolresult_lines("list_files", "a.pdf\nb.pdf\nc.xml", &t);
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn toolresult_capped() {
        let t = Theme::default();
        let many = (0..100)
            .map(|i| format!("zeile {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let lines = toolresult_lines("grep", &many, &t);
        assert_eq!(lines.len(), RESULT_MAX_LINES + 1);
        assert!(text_of(lines.last().unwrap()).contains("weitere Zeilen"));
    }

    #[test]
    fn markdown_bullet_gets_glyph() {
        let t = Theme::default();
        let spans = style_markdown_spans("- erster Punkt", &t);
        assert_eq!(spans[0].content.as_ref(), "• ");
    }

    #[test]
    fn markdown_ordered_keeps_number() {
        let t = Theme::default();
        let spans = style_markdown_spans("2. zweiter", &t);
        assert_eq!(spans[0].content.as_ref(), "2. ");
    }

    #[test]
    fn markdown_indented_bullet_keeps_indent() {
        let t = Theme::default();
        let spans = style_markdown_spans("    - eingerückt", &t);
        assert_eq!(spans[0].content.as_ref(), "    ");
        assert_eq!(spans[1].content.as_ref(), "• ");
    }

    #[test]
    fn inline_bold_and_code_split() {
        let t = Theme::default();
        let spans = style_inline("ein **fettes** `wort` *kursiv*", fg(t.text), &t);
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "ein fettes wort kursiv");
        assert!(spans.iter().any(
            |s| s.content.as_ref() == "fettes" && s.style.add_modifier.contains(Modifier::BOLD)
        ));
        assert!(spans
            .iter()
            .any(|s| s.content.as_ref() == "kursiv"
                && s.style.add_modifier.contains(Modifier::ITALIC)));
    }

    #[test]
    fn heading_is_stripped_and_bold() {
        let t = Theme::default();
        let spans = style_markdown_spans("## Titel", &t);
        assert_eq!(spans[0].content.as_ref(), "Titel");
        assert!(spans[0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn json_code_fence_is_highlighted() {
        let t = Theme::default();
        let md = "Hier:\n```json\n{\"a\": 1, \"b\": true}\n```\nfertig.";
        let lines = render_markdown_block(md, &t);
        let joined: String = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(!joined.contains("```"));
        assert!(joined.contains("\"a\": 1"));
        assert!(lines.iter().any(|l| text_of(l).contains("json")));
        assert!(lines.iter().any(|l| text_of(l).starts_with("▏ ")));
    }

    #[test]
    fn plain_code_fence_kept_verbatim() {
        let t = Theme::default();
        let md = "```\nls -la\necho hi\n```";
        let lines = render_markdown_block(md, &t);
        let joined: String = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("ls -la"));
        assert!(joined.contains("echo hi"));
        assert!(!joined.contains("```"));
    }

    #[test]
    fn markdown_table_renders_as_box() {
        let t = Theme::default();
        let md = "| A | B |\n|---|---|\n| eins | zwei |\n| x | y |";
        let lines = render_markdown_block(md, &t);
        let joined: String = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(joined.contains('┌') && joined.contains('┐'));
        assert!(joined.contains('│'));
        assert!(joined.contains("eins") && joined.contains("zwei"));
        assert!(!joined.contains("---"));
    }

    #[test]
    fn table_columns_are_aligned() {
        let t = Theme::default();
        let md = "| Kurz | Lang |\n|---|---|\n| a | bbbbbbbb |\n| cccc | d |";
        let lines = render_markdown_block(md, &t);
        let widths: Vec<usize> = lines.iter().map(|l| text_of(l).chars().count()).collect();
        assert!(widths.windows(2).all(|w| w[0] == w[1]));
    }

    #[test]
    fn is_table_separator_detects() {
        assert!(is_table_separator("|---|---|"));
        assert!(is_table_separator(" :---: | ---"));
        assert!(!is_table_separator("| a | b |"));
        assert!(!is_table_separator("kein trenner"));
    }

    #[test]
    fn context_zahlen_deutsch_formatiert() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(16190), "16.190");
        assert_eq!(fmt_tokens(1_234_567), "1.234.567");
        assert_eq!(fmt_pct(16_190, 100_000), "16,2 %");
        assert_eq!(fmt_pct(1, 0), "100,0 %");
        assert_eq!(fmt_count(1), "1 Eintrag");
        assert_eq!(fmt_count(5), "5 Einträge");
    }

    #[test]
    fn context_lines_raster_und_legende() {
        let t = Theme::default();
        let seg = |label: &str, tokens: usize| crate::ContextSegment {
            label: label.to_string(),
            tokens,
            count: 1,
            note: None,
        };
        let r = ContextReport {
            segments: vec![seg("System-Prompt", 2_480), seg("Tool-Ergebnisse", 8_400)],
            total: 10_880,
            budget: 100_000,
            managed: false,
        };
        let lines = context_lines(&r, &t);
        let texts: Vec<String> = lines.iter().map(text_of).collect();
        let joined = texts.join("\n");

        assert!(joined.contains("10.880 von 100.000 Tokens"));
        assert!(joined.contains("Schätzung: Zeichen/4"));
        let grid: Vec<&String> = texts
            .iter()
            .filter(|t| {
                t.trim_start().chars().all(|c| c == '█' || c == '░') && !t.trim().is_empty()
            })
            .collect();
        assert_eq!(grid.len(), CTX_ROWS);
        assert!(grid
            .iter()
            .all(|t| t.trim_start().chars().count() == CTX_COLS));
        let used: usize = grid
            .iter()
            .map(|t| t.chars().filter(|c| *c == '█').count())
            .sum();
        assert_eq!(used, 21);
        assert!(joined.contains("System-Prompt") && joined.contains("2.480 Tokens"));
        assert!(joined.contains("frei") && joined.contains("89.120 Tokens"));
    }

    #[test]
    fn context_lines_warnt_bei_ueberschrittenem_budget() {
        let t = Theme::default();
        let r = ContextReport {
            segments: vec![crate::ContextSegment {
                label: "Tool-Ergebnisse".to_string(),
                tokens: 12_000,
                count: 3,
                note: Some("1 ausgelagert".to_string()),
            }],
            total: 12_000,
            budget: 8_000,
            managed: true,
        };
        let joined: String = context_lines(&r, &t)
            .iter()
            .map(text_of)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Verwaltung: ctxman"));
        assert!(joined.contains("1 ausgelagert"));
        assert!(joined.contains("um 4.000 Tokens überschritten"));
        assert!(!joined.contains("frei"));
    }

    #[test]
    fn mcp_move_sel_klemmt_an_den_raendern() {
        assert_eq!(mcp_move_sel(1, 3, 1), 2);
        assert_eq!(mcp_move_sel(1, 3, -1), 0);
        assert_eq!(mcp_move_sel(2, 3, 1), 2);
        assert_eq!(mcp_move_sel(0, 3, -1), 0);
        assert_eq!(mcp_move_sel(0, 0, 1), 0);
        assert_eq!(mcp_move_sel(5, 0, -1), 0);
    }

    #[test]
    fn mcp_enter_ebene2_nur_bei_verbundenem_server() {
        assert_eq!(mcp_enter_ebene2(true), Some(0));
        assert_eq!(mcp_enter_ebene2(false), None);
    }

    #[test]
    fn coalesce_paste_erkennt_mehrzeiliges_json() {
        let json = "{\n  \"name\": \"Test\",\n  \"value\": 42\n}";
        let keys: Vec<KeyEvent> = json
            .chars()
            .map(|c| {
                taste(if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                })
            })
            .collect();
        assert_eq!(coalesce_paste(&keys, false), Some(json.to_string()));
    }

    #[test]
    fn coalesce_paste_einzelne_taste_ist_kein_paste() {
        assert_eq!(coalesce_paste(&[taste(KeyCode::Char('x'))], false), None);
    }

    #[test]
    fn coalesce_paste_mit_pfeiltaste_ist_kein_paste() {
        let keys = [
            taste(KeyCode::Char('a')),
            taste(KeyCode::Up),
            taste(KeyCode::Char('b')),
        ];
        assert_eq!(coalesce_paste(&keys, false), None);
    }

    #[test]
    fn coalesce_paste_mit_strg_c_ist_kein_paste() {
        let keys = [
            taste(KeyCode::Char('a')),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ];
        assert_eq!(coalesce_paste(&keys, false), None);
    }

    #[test]
    fn coalesce_paste_entfernt_bracketed_paste_marker() {
        let mut keys = vec![taste(KeyCode::Esc)];
        keys.extend("[200~".chars().map(|c| taste(KeyCode::Char(c))));
        keys.extend("hallo".chars().map(|c| taste(KeyCode::Char(c))));
        keys.push(taste(KeyCode::Esc));
        keys.extend("[201~".chars().map(|c| taste(KeyCode::Char(c))));
        assert_eq!(coalesce_paste(&keys, false), Some("hallo".to_string()));
    }

    #[test]
    fn coalesce_paste_esc_am_schwungende_ohne_marker_ist_kein_paste() {
        let keys = [
            taste(KeyCode::Char('a')),
            taste(KeyCode::Char('b')),
            taste(KeyCode::Esc),
        ];
        assert_eq!(coalesce_paste(&keys, false), None);
    }

    #[test]
    fn coalesce_paste_esc_am_schwungende_nach_marker_wird_verworfen() {
        let mut keys = vec![taste(KeyCode::Esc)];
        keys.extend("[200~".chars().map(|c| taste(KeyCode::Char(c))));
        keys.extend("hallo".chars().map(|c| taste(KeyCode::Char(c))));
        keys.push(taste(KeyCode::Esc));
        assert_eq!(coalesce_paste(&keys, false), Some("hallo".to_string()));
    }

    #[test]
    fn coalesce_paste_tab_und_shift_grossbuchstaben() {
        let keys = [
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
            taste(KeyCode::Tab),
            taste(KeyCode::Char('b')),
        ];
        assert_eq!(coalesce_paste(&keys, true), Some("A\tb".to_string()));
    }

    #[test]
    fn coalesce_paste_kurzer_schwung_mit_enter_ohne_nachlauf_ist_kein_paste() {
        let keys = [
            taste(KeyCode::Char('o')),
            taste(KeyCode::Char('k')),
            taste(KeyCode::Enter),
        ];
        assert_eq!(coalesce_paste(&keys, false), None);
    }

    #[test]
    fn coalesce_paste_kurzer_schwung_mit_enter_im_nachlauf_ist_paste() {
        let keys = [
            taste(KeyCode::Char('o')),
            taste(KeyCode::Char('k')),
            taste(KeyCode::Enter),
        ];
        assert_eq!(coalesce_paste(&keys, true), Some("ok\n".to_string()));
    }

    #[test]
    fn coalesce_paste_einzelnes_enter_im_nachlauf_ist_paste() {
        assert_eq!(
            coalesce_paste(&[taste(KeyCode::Enter)], true),
            Some("\n".to_string())
        );
    }

    #[test]
    fn coalesce_paste_einzelnes_enter_ohne_nachlauf_ist_kein_paste() {
        assert_eq!(coalesce_paste(&[taste(KeyCode::Enter)], false), None);
    }

    #[test]
    fn coalesce_paste_langer_schwung_mit_enter_ohne_nachlauf_ist_paste() {
        let text = "zeile eins\nzeile zwei";
        let keys: Vec<KeyEvent> = text
            .chars()
            .map(|c| {
                taste(if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                })
            })
            .collect();
        assert!(keys.len() >= PASTE_MIN_MIT_ENTER);
        assert_eq!(coalesce_paste(&keys, false), Some(text.to_string()));
    }

    #[test]
    fn typing_cannot_approve_a_shell_command_or_enable_auto_mode() {
        let mut app = app_bereit();
        let (tx, rx) = mpsc::channel();
        app.pending = Some(("cargo test".into(), tx));
        for c in "jJyYaAnN".chars() {
            app.on_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        app.on_key(KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.pending.is_some());
        assert_eq!(app.mode(), crate::SessionMode::Ask);
        let enter = Event::Key(taste(KeyCode::Enter));
        app.on_events(&[Event::Key(taste(KeyCode::Up)), enter.clone()]);
        assert!(app.pending.is_some());
        let mut repeat = taste(KeyCode::Enter);
        repeat.kind = KeyEventKind::Repeat;
        app.on_events(&[Event::Key(repeat)]);
        assert!(app.pending.is_some());
        render_to_string(&mut app, 50, 8);
        app.on_events(std::slice::from_ref(&enter));
        assert!(app.pending.is_some());
        render_to_string(&mut app, 80, 24);
        app.on_key(KeyCode::Up, KeyModifiers::NONE);
        render_to_string(&mut app, 80, 24);
        app.on_events(&[enter]);
        assert!(rx.try_recv().unwrap());
        assert_eq!(app.mode(), crate::SessionMode::Ask);
    }

    #[test]
    fn approval_preserves_line_breaks_and_pages_through_long_commands() {
        let mut app = app_bereit();
        let (tx, rx) = mpsc::channel();
        let cmd = format!("first\n{}\nlast", "x".repeat(400));
        app.pending = Some((cmd, tx));
        let first = render_to_string(&mut app, 50, 20);
        assert!(first.contains("first"));
        assert!(!first.contains("last"));
        for _ in 0..10 {
            app.on_key(KeyCode::PageDown, KeyModifiers::NONE);
        }
        let last = render_to_string(&mut app, 50, 20);
        assert!(last.contains("last"), "{last}");
        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!rx.try_recv().unwrap());
    }

    #[test]
    fn on_events_verwirft_eingefuegten_text_bei_offener_freigabe() {
        let mut app = app_bereit();
        let (resp_tx, _resp_rx) = mpsc::channel();
        app.pending = Some(("rm -rf /irgendwas".to_string(), resp_tx));

        let text = "src/main/java/App.java";
        let batch: Vec<Event> = text
            .chars()
            .map(|c| Event::Key(taste(KeyCode::Char(c))))
            .collect();

        app.on_events(&batch);

        assert!(app.pending.is_some());
        assert!(app.input.is_empty());
    }

    fn app_mit_offenem_mcp_panel() -> App {
        let mut app = app_bereit();
        app.overlay = Some(Overlay::Mcp);
        app
    }

    #[test]
    fn mcp_enter_ohne_server_bleibt_auf_ebene1() {
        let mut app = app_mit_offenem_mcp_panel();
        app.on_mcp_key(KeyCode::Enter);
        assert_eq!(app.mcp_tool_sel, None);
        app.on_mcp_key(KeyCode::Right);
        assert_eq!(app.mcp_tool_sel, None);
    }

    #[test]
    fn mcp_esc_und_links_verlassen_ebene2() {
        let mut app = app_mit_offenem_mcp_panel();
        app.mcp_tool_sel = Some(2);
        app.on_mcp_key(KeyCode::Esc);
        assert_eq!(app.mcp_tool_sel, None);
        assert!(matches!(app.overlay, Some(Overlay::Mcp)));
        app.mcp_tool_sel = Some(0);
        app.on_mcp_key(KeyCode::Left);
        assert_eq!(app.mcp_tool_sel, None);
    }

    #[test]
    fn mcp_esc_auf_ebene1_schliesst_das_panel() {
        let mut app = app_mit_offenem_mcp_panel();
        app.on_mcp_key(KeyCode::Esc);
        assert!(app.overlay.is_none());
    }

    #[test]
    fn mcp_navigation_auf_ebene2_ohne_server_bleibt_bei_null() {
        let mut app = app_mit_offenem_mcp_panel();
        app.mcp_tool_sel = Some(0);
        app.on_mcp_key(KeyCode::Down);
        assert_eq!(app.mcp_tool_sel, Some(0));
        app.on_mcp_key(KeyCode::Up);
        assert_eq!(app.mcp_tool_sel, Some(0));
    }

    #[test]
    fn mcp_toggle_tool_ohne_server_tut_nichts() {
        let mut app = app_mit_offenem_mcp_panel();
        app.mcp_tool_sel = Some(0);
        app.on_mcp_key(KeyCode::Char(' '));
        app.on_mcp_key(KeyCode::Enter);
        assert_eq!(app.mcp_tool_sel, Some(0));
        assert!(!app.mcp_dirty);
    }

    #[test]
    fn thinking_in_plan_mode_excludes_helpers_and_swarm_members() {
        let mut app = app_bereit();
        let start = app.detail_lines.len();
        for (source, id) in [("planung", 0), ("planung", 1), ("schritt 1/2:task", -1)] {
            app.apply_event(AgentEvent::with_meta(
                crate::THINKING_DELTA,
                EventData::thinking_delta("inspect".into()),
                id,
                source.into(),
            ));
        }
        assert_eq!(app.detail_lines.len(), start + 1);
        assert_eq!(text_of(&app.detail_lines[start]), "  ∴ inspect");
    }

    #[test]
    fn thinking_preserves_split_lines_and_intervening_output() {
        let mut app = app_bereit();
        let start = app.detail_lines.len();
        for part in ["one\r", "\n\nt", "wo", "\nthree\n"] {
            app.stream_thinking(part);
        }
        app.detail_lines.push(Line::from("other"));
        app.stream_thinking("four");
        let lines: Vec<_> = app.detail_lines[start..].iter().map(text_of).collect();
        assert_eq!(
            lines,
            [
                "  ∴ one",
                "    ",
                "    two",
                "    three",
                "other",
                "  ∴ four"
            ]
        );
    }

    /// Thinking shows only in the detailed view, as one block that grows with
    /// each delta; the compact transcript keeps its layout. A helper's
    /// thinking is not shown, like its text.
    #[test]
    fn thinking_streams_into_the_detailed_view_only() {
        let mut app = app_bereit();
        let (ab, detail_ab) = (app.lines.len(), app.detail_lines.len());
        let thinking = |t: &str, source: &str| {
            AgentEvent::with_meta(
                crate::events::THINKING_DELTA,
                EventData::thinking_delta(t.to_string()),
                0,
                source.to_string(),
            )
        };
        app.apply_event(thinking("Let me\n", ""));
        app.apply_event(thinking("check.", ""));
        app.apply_event(thinking("ignored", "explorer:a"));
        assert_eq!(app.lines.len(), ab);
        let detail: Vec<String> = app.detail_lines[detail_ab..].iter().map(text_of).collect();
        assert_eq!(detail, ["  ∴ Let me", "    check."]);

        app.apply_event(AgentEvent::new(
            crate::events::TEXT_DELTA,
            EventData::TextDelta("Answer".to_string()),
        ));
        assert_eq!(app.lines.len(), ab + 1);
        assert!(text_of(&app.lines[ab]).contains("Answer"));
        assert_eq!(app.detail_lines.len(), detail_ab + 3);
        assert!(text_of(&app.detail_lines[detail_ab + 2]).contains("Answer"));

        // After the answer a new thinking block starts; the answer stays.
        app.apply_event(thinking("again", ""));
        assert_eq!(app.detail_lines.len(), detail_ab + 4);
        assert!(text_of(&app.detail_lines[detail_ab + 2]).contains("Answer"));
        assert_eq!(text_of(&app.detail_lines[detail_ab + 3]), "  ∴ again");
        app.apply_event(AgentEvent::new(
            crate::TEXT_DELTA,
            EventData::TextDelta(" continued".into()),
        ));
        app.apply_event(thinking("last", ""));
        app.apply_event(AgentEvent::new(
            crate::FINAL,
            EventData::Final("Answer continued".into()),
        ));
        assert_eq!(app.lines.len(), ab + 1);
        assert!(text_of(&app.lines[ab]).contains("Answer continued"));
        assert_eq!(app.detail_lines.len(), detail_ab + 6);
        assert!(text_of(&app.detail_lines[detail_ab + 4]).contains("continued"));
        assert_eq!(text_of(&app.detail_lines[detail_ab + 5]), "  ∴ last");
    }

    #[test]
    fn kompakter_verlauf_zeigt_je_tool_aufruf_eine_zeile() {
        let mut app = app_bereit();
        let (ab, detail_ab) = (app.lines.len(), app.detail_lines.len());
        app.apply_event(AgentEvent::new(
            crate::events::STEP,
            EventData::Step { step: 1 },
        ));
        app.apply_event(tool_call(
            "read_file",
            serde_json::json!({"path": "src/main.rs"}),
            "",
            "c1",
        ));
        assert!(text_of(&app.lines[ab]).contains("⏺ read_file src/main.rs"));
        let lang = (1..=40)
            .map(|i| format!("zeile {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.apply_event(tool_result("read_file", &lang, "", "c1"));

        assert_eq!(app.lines.len(), ab + 1);
        let zeile = text_of(&app.lines[ab]);
        assert!(zeile.contains("✓ read_file src/main.rs → zeile 1 (+39 Zeilen)"));
        assert!(app.detail_lines.len() > detail_ab + 30);
    }

    #[test]
    fn kompakter_verlauf_ordnet_ergebnisse_ueber_die_call_id_zu() {
        let mut app = app_bereit();
        let ab = app.lines.len();
        app.apply_event(tool_call(
            "grep",
            serde_json::json!({"pattern": "a"}),
            "",
            "1",
        ));
        app.apply_event(tool_call(
            "grep",
            serde_json::json!({"pattern": "b"}),
            "",
            "2",
        ));
        app.apply_event(tool_result("grep", "ERROR: kaputt", "", "2"));
        app.apply_event(tool_result("grep", "treffer", "", "1"));
        assert_eq!(app.lines.len(), ab + 2);
        assert!(text_of(&app.lines[ab]).contains("✓ grep a → treffer"));
        assert!(text_of(&app.lines[ab + 1]).contains("✗ grep b → ERROR: kaputt"));
    }

    #[test]
    fn sub_agent_steht_im_agenten_feld_statt_im_verlauf() {
        let mut app = app_bereit();
        let ab = app.lines.len();
        let quelle = "explorer:suche";
        app.apply_event(AgentEvent::with_meta(
            crate::events::STEP,
            EventData::Step { step: 2 },
            0,
            quelle.to_string(),
        ));
        app.apply_event(tool_call(
            "grep",
            serde_json::json!({"pattern": "x"}),
            quelle,
            "s1",
        ));
        app.apply_event(tool_result("grep", "viel\nText", quelle, "s1"));
        assert_eq!(app.lines.len(), ab);
        assert_eq!(app.aktiv.len(), 1);
        assert_eq!(app.aktiv[0].step, 2);
        assert_eq!(app.aktiv[0].tools, 1);
        assert_eq!(app.aktiv[0].zuletzt, "grep x");

        app.apply_event(AgentEvent::with_meta(
            crate::events::DONE,
            EventData::Done,
            0,
            quelle.to_string(),
        ));
        assert!(app.aktiv.is_empty());
        assert_eq!(app.lines.len(), ab + 1);
        assert!(text_of(&app.lines[ab]).contains("explorer:suche fertig"));
    }

    #[test]
    fn auftragsende_raeumt_offene_aufrufe_ab() {
        let mut app = app_bereit();
        let ab = app.lines.len();
        app.apply_event(tool_call(
            "run_shell",
            serde_json::json!({"command": "sleep 9"}),
            "",
            "1",
        ));
        app.apply_event(tool_call(
            "grep",
            serde_json::json!({"pattern": "x"}),
            "sub",
            "2",
        ));
        app.apply_event(AgentEvent::new(crate::events::DONE, EventData::Done));
        assert!(app.aktiv.is_empty() && app.offen.is_empty());
        assert!(text_of(&app.lines[ab]).contains("⨯ run_shell"));
    }

    #[test]
    fn plan_wird_kompakt_nur_bei_aenderung_ganz_gezeigt() {
        let schritt = |text: &str, status: &str| crate::planning::Step {
            step: text.to_string(),
            status: status.to_string(),
        };
        let mut app = app_bereit();
        let ab = app.lines.len();
        app.apply_event(AgentEvent::new(
            crate::events::PLAN,
            EventData::Plan(vec![
                schritt("lesen", "in_progress"),
                schritt("bauen", "pending"),
            ]),
        ));
        assert_eq!(app.lines.len(), ab + 2);
        app.apply_event(AgentEvent::new(
            crate::events::PLAN,
            EventData::Plan(vec![
                schritt("lesen", "done"),
                schritt("bauen", "in_progress"),
            ]),
        ));
        assert_eq!(app.lines.len(), ab + 3);
        assert_eq!(text_of(&app.lines[ab + 2]).trim(), "◆ Plan 1/2 · bauen");
    }

    #[test]
    fn ctrl_o_schaltet_die_details_um() {
        let mut app = app_bereit();
        app.on_key(KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(app.details);
        assert!(app.input.is_empty());
        app.on_key(KeyCode::F(3), KeyModifiers::NONE);
        assert!(!app.details);
    }

    #[test]
    fn altgr_zeichen_landen_in_der_eingabe() {
        let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let mut app = app_bereit();
        for c in ['C', ':', '\\', '@', '{'] {
            let mods = if c == 'C' || c == ':' {
                KeyModifiers::SHIFT
            } else {
                altgr
            };
            app.on_key(KeyCode::Char(c), mods);
        }
        assert_eq!(app.input.text(), "C:\\@{");
        app.on_key(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(app.input.is_empty());
    }

    #[test]
    fn coalesce_paste_nimmt_altgr_zeichen_mit() {
        let mut keys: Vec<KeyEvent> = "C:".chars().map(|c| taste(KeyCode::Char(c))).collect();
        keys.push(KeyEvent::new(
            KeyCode::Char('\\'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        keys.extend("tmp".chars().map(|c| taste(KeyCode::Char(c))));
        assert_eq!(coalesce_paste(&keys, false).as_deref(), Some("C:\\tmp"));
    }

    #[test]
    fn eingabe_waehrend_des_starts_wird_vorgemerkt() {
        let (_tx, approval_rx) = mpsc::channel();
        let mut app = App::leer(Arc::new(AtomicBool::new(true)), approval_rx);
        let (start_tx, start_rx) = mpsc::channel();
        app.starting = Some(start_rx);
        assert!(!app.poll_start());

        app.input.insert_str("/help");
        app.submit();
        assert_eq!(app.queue.len(), 1);

        let agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![]))).build();
        start_tx
            .send(Startup {
                agent,
                model_label: "test".to_string(),
                model: None,
                hub: Arc::new(McpHub::empty()),
                mcp_base: ToolRegistry::new(),
                notes: vec![("Hinweis vom Start".to_string(), Color::Magenta)],
                coding: None,
            })
            .unwrap();
        assert!(app.poll_start());
        assert!(app.starting.is_none() && app.agent.is_some());
        assert!(app.queue.is_empty());
        assert_eq!(app.model_label, "test");
        let alles: String = app.lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(alles.contains("Hinweis vom Start"));
        assert!(alles.contains("Befehle"));
    }

    #[test]
    fn agenten_feld_und_titel_zeigen_laufende_sub_agenten() {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        app.apply_event(tool_call(
            "grep",
            serde_json::json!({"pattern": "x"}),
            "explorer:suche",
            "1",
        ));
        let bild = render_to_string(&mut app, 110, 24);
        assert!(bild.contains("Agent + 1 Sub-Agent"), "{bild}");
        assert!(bild.contains("Sub-Agenten (1)"), "{bild}");
        assert!(bild.contains("explorer:suche"), "{bild}");
        assert!(bild.contains("grep x"), "{bild}");
    }

    #[test]
    fn plan_modus_freigabe_ablauf() {
        let mut app = app_bereit();
        app.approval_mode.store(true, Ordering::Relaxed);
        app.on_key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.mode(), crate::SessionMode::Auto);
        app.on_key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.mode(), crate::SessionMode::Plan);

        let (prompt, strategy) = app.plan_flow("Parser fixen".to_string()).unwrap();
        assert_eq!(prompt, "Parser fixen");
        assert!(matches!(strategy, crate::RunStrategy::Planning(_)));

        let plan = crate::PlanningOutput::from_json(
            r#"{"approach":"klein","steps":[{"id":"a","step":"lesen"}]}"#,
            12,
        )
        .unwrap();
        let text = plan.render();
        app.apply_event(AgentEvent::new(
            crate::events::PLANNING,
            EventData::Planning(plan),
        ));
        assert_eq!(
            app.pending_plan,
            Some(("Parser fixen".to_string(), text.clone()))
        );
        let ab = app.lines.len();
        app.apply_event(AgentEvent::new(
            crate::events::FINAL,
            EventData::Final(text.clone()),
        ));
        app.apply_event(AgentEvent::new(crate::events::DONE, EventData::Done));
        assert_eq!(app.lines.len(), ab);

        let (prompt, strategy) = app.plan_flow("2".to_string()).unwrap();
        assert!(prompt.contains("Parser fixen") && prompt.contains("a: lesen"));
        assert!(!matches!(strategy, crate::RunStrategy::Planning(_)));
        assert_eq!(app.mode(), crate::SessionMode::Ask);
        assert!(app.pending_plan.is_none());

        app.set_mode(crate::SessionMode::Plan);
        app.pending_plan = Some(("x".to_string(), "y".to_string()));
        app.on_key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.mode(), crate::SessionMode::Ask);
        assert!(app.pending_plan.is_none());
    }

    // ---------------------------------------- Neue Antigravity-CLI-Funktionen

    #[test]
    fn slash_autocomplete_filtert_und_uebernimmt() {
        let mut app = app_bereit();
        for c in "/con".chars() {
            app.on_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        let popup = app.popup.as_ref().expect("Slash-Popup muss offen sein");
        assert_eq!(popup.kind, PopupKind::Slash);
        assert!(popup.items.iter().any(|i| i.label == "/context"));

        // Tab übernimmt den ausgewählten Befehl ins Eingabefeld.
        app.on_key(KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.input.text(), "/context");
        assert!(app.popup.is_none());
    }

    #[test]
    fn mention_autocomplete_filtert_workspace_dateien() {
        let mut app = app_bereit();
        app.workspace_files = Some(vec![
            "Cargo.toml".to_string(),
            "src/tui/mod.rs".to_string(),
            "src/agent.rs".to_string(),
        ]);
        for c in "lies @tui".chars() {
            app.on_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        let popup = app.popup.as_ref().expect("@-Popup muss offen sein");
        assert_eq!(popup.kind, PopupKind::Mention);
        assert_eq!(popup.items[0].label, "@src/tui/mod.rs");

        app.on_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.input.text(), "lies src/tui/mod.rs ");
        assert!(app.popup.is_none());
    }

    #[test]
    fn prompt_historie_blaettert_und_rettet_entwurf() {
        let mut app = app_bereit();
        app.history.push("erster prompt");
        app.history.push("zweiter prompt");
        app.input.set_text("entwurf");

        // Mit nicht-leerem Entwurf: History greift nach erstem Reset/Leer oder im Browse-Modus.
        app.input.clear();
        app.on_key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.input.text(), "zweiter prompt");
        app.on_key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.input.text(), "erster prompt");
        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.input.text(), "zweiter prompt");
        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.input.text(), "");
    }

    #[test]
    fn doppeltes_ctrl_d_beendet_nur_bei_leerer_eingabe() {
        let mut app = app_bereit();
        app.input.set_text("ab");
        app.input.cursor = 0;
        // Bei nicht-leerer Eingabe: Ctrl+D löscht vorwärts wie in agy.
        app.on_key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(app.input.text(), "b");
        assert!(!app.should_quit);

        // Bei leerer Eingabe: erst Hinweis, beim zweiten Ctrl+D Beenden.
        app.input.clear();
        app.on_key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(!app.should_quit);
        assert!(app.toast.is_some());
        app.on_key(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert!(app.should_quit);
    }

    #[test]
    fn ctrl_j_und_backslash_enter_fuegen_zeilenumbruch_ein() {
        let mut app = app_bereit();
        app.on_key(KeyCode::Char('a'), KeyModifiers::NONE);
        app.on_key(KeyCode::Char('j'), KeyModifiers::CONTROL);
        app.on_key(KeyCode::Char('b'), KeyModifiers::NONE);
        assert_eq!(app.input.text(), "a\nb");

        // Vertikale Navigation im Mehrzeiler.
        app.on_key(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(app.input.cursor, 1);
        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.input.cursor, 3);

        // Backslash + Enter → Zeilenumbruch statt Absenden.
        app.on_key(KeyCode::Char('\\'), KeyModifiers::NONE);
        app.on_key(KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.input.text(), "a\nb\n");
    }

    #[test]
    fn fragezeichen_oeffnet_und_schliesst_hilfe_overlay() {
        let mut app = app_bereit();
        app.on_key(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(matches!(app.overlay, Some(Overlay::Help { .. })));

        let bild = render_to_string(&mut app, 100, 30);
        assert!(bild.contains("Tastenkürzel & Befehle"), "{bild}");
        assert!(bild.contains("Shift+Tab"), "{bild}");

        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
    }

    #[test]
    fn freigabe_karte_unterstuetzt_pfeiltasten_und_auto_option() {
        let mut app = app_bereit();
        let (resp_tx, resp_rx) = mpsc::channel();
        app.pending = Some(("cargo test".to_string(), resp_tx));

        let bild = render_to_string(&mut app, 100, 24);
        assert!(bild.contains("Shell-Freigabe erforderlich"), "{bild}");
        assert!(bild.contains("cargo test"), "{bild}");

        // Pfeil runter auf Option 1 (Auto-Modus aktivieren & ausführen) + Enter.
        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.approval_sel, 1);
        app.on_key(KeyCode::Enter, KeyModifiers::NONE);

        assert_eq!(resp_rx.try_recv().ok(), Some(true));
        assert_eq!(app.mode(), crate::SessionMode::Auto);
    }

    #[test]
    fn theme_wechsel_und_clear_funktionieren() {
        let mut app = app_bereit();
        assert_eq!(app.theme.kind, ThemeKind::Antigravity);
        assert!(app.handle_slash("/theme tokyo-night"));
        assert_eq!(app.theme.kind, ThemeKind::TokyoNight);
        assert!(app.handle_slash("/theme ansi"));
        assert_eq!(app.theme.kind, ThemeKind::Ansi);

        assert!(app.handle_slash("/clear"));
        assert!(app.lines.is_empty());
        assert!(app.show_welcome);
    }

    #[test]
    fn welcome_banner_passt_sich_der_breite_an() {
        let t = Theme::default();
        let wide = welcome_lines(
            "gpt-4o",
            "~/repo",
            Some("main"),
            "Nachfragen",
            100,
            false,
            &t,
        );
        let wide_txt: String = wide.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(wide_txt.contains("╭"), "breites Banner braucht Info-Karte");
        assert!(wide_txt.contains("gpt-4o"));
        assert!(wide_txt.contains("~/repo (main)"));

        let narrow = welcome_lines(
            "gpt-4o",
            "~/repo",
            Some("main"),
            "Nachfragen",
            50,
            false,
            &t,
        );
        assert_eq!(narrow.len(), 2, "schmales Terminal bekommt Kompakt-Header");

        let hidden = welcome_lines(
            "gpt-4o",
            "~/repo",
            Some("main"),
            "Nachfragen",
            120,
            true,
            &t,
        );
        assert_eq!(hidden.len(), 2, "HIDE_LOGO erzwingt Kompakt-Header");
    }

    #[test]
    fn cockpit_rendert_sauber_in_breit_und_schmal() {
        let mut app = app_bereit();
        app.set_workspace(".");
        app.model_label = "gpt-4o".to_string();
        app.ctx_usage = Some((12_000, 100_000));
        let wide = render_to_string(&mut app, 110, 30);
        assert!(wide.contains("agentkit"), "{wide}");
        assert!(wide.contains("Nachfragen"), "{wide}");
        assert!(wide.contains("gpt-4o"), "{wide}");
        assert!(wide.contains("⛁ 12%"), "Kontext-Anzeige fehlt:\n{wide}");
        assert!(wide.contains("╭"), "abgerundeter Prompt-Composer fehlt");

        // Auch winzige Terminals dürfen nie paniken.
        let _tiny = render_to_string(&mut app, 20, 8);
        let _micro = render_to_string(&mut app, 5, 3);
    }

    #[test]
    fn ctrl_p_oeffnet_befehls_palette_und_rendert_popup() {
        let mut app = app_bereit();
        app.on_key(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert_eq!(app.input.text(), "/");
        assert!(app.popup.is_some());

        let bild = render_to_string(&mut app, 100, 28);
        assert!(bild.contains("Befehle ("), "{bild}");
        assert!(bild.contains("/help"), "{bild}");

        // Esc schließt das Popup wieder, ohne die Eingabe zu verlieren.
        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.popup.is_none());
    }

    #[test]
    fn diff_overlay_oeffnet_scrollt_und_schliesst() {
        let mut app = app_bereit();
        app.overlay = Some(Overlay::Diff {
            content: "diff --git a/x.rs b/x.rs\n@@ -1,2 +1,2 @@\n-alt\n+neu\n".to_string(),
            files: 1,
            scroll: 0,
        });
        let bild = render_to_string(&mut app, 100, 24);
        assert!(bild.contains("Git Diff · 1 geänderte Datei"), "{bild}");
        assert!(bild.contains("+neu"), "{bild}");

        app.on_key(KeyCode::Down, KeyModifiers::NONE);
        if let Some(Overlay::Diff { scroll, .. }) = app.overlay {
            assert_eq!(scroll, 1);
        } else {
            panic!("Diff-Overlay unerwartet geschlossen");
        }
        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(app.overlay.is_none());
    }

    #[test]
    fn shell_output_karte_formatiert_exit_code_und_zeilen() {
        let t = Theme::default();
        let ok = shell_output_lines("git status", Some(0), "clean\nzweite zeile", &t);
        let ok_txt: String = ok.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(ok_txt.contains("$ git status"));
        assert!(ok_txt.contains("✓ 0"));
        assert!(ok_txt.contains("⎿ clean"));

        let err = shell_output_lines("false", Some(1), "", &t);
        let err_txt: String = err.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(err_txt.contains("✗ 1"));
        assert!(err_txt.contains("(keine Ausgabe)"));
    }

    #[test]
    fn tui_add_dir_erweitert_die_sandbox() {
        let mut app = app_bereit();
        let base = std::env::temp_dir().join(format!("agentkit_tui_adddir_{}", std::process::id()));
        let (ws, extra) = (base.join("ws"), base.join("mit leerzeichen"));
        std::fs::create_dir_all(&extra).unwrap();

        assert!(app.handle_slash(&format!("/add-dir {}", extra.display())));
        let coding = crate::CodingTools::new(ws.to_str().unwrap(), false);
        app.coding = Some(coding.clone());
        assert!(coding.add_dirs().is_empty());

        assert!(app.handle_slash(&format!("/add-dir {}", extra.display())));
        let got: Vec<String> = coding
            .add_dirs()
            .into_iter()
            .map(|p| {
                let s = p.to_string_lossy().into_owned();
                s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
            })
            .collect();
        let want_raw = extra.canonicalize().unwrap().to_string_lossy().into_owned();
        let want = want_raw
            .strip_prefix(r"\\?\")
            .unwrap_or(&want_raw)
            .to_string();
        assert_eq!(got, vec![want]);
        assert!(app.handle_slash("/add-dir"));

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn clear_new_und_reset_verwerfen_offenen_plan() {
        for cmd in ["/clear", "/new", "/reset"] {
            let mut app = app_bereit();
            app.set_mode(crate::SessionMode::Plan);
            app.planning_task = Some("alter auftrag".to_string());
            app.pending_plan = Some(("alter auftrag".to_string(), "1. alt".to_string()));

            assert!(app.handle_slash(cmd), "{cmd} muss lokal greifen");
            assert!(app.pending_plan.is_none(), "{cmd} ließ pending_plan stehen");
            assert!(
                app.planning_task.is_none(),
                "{cmd} ließ planning_task stehen"
            );

            // Ein anschließendes "1" darf nicht den alten Plan ausführen.
            let (prompt, strategy) = app.plan_flow("1".to_string()).unwrap();
            assert_eq!(prompt, "1");
            assert!(matches!(strategy, crate::RunStrategy::Planning(_)));
        }
    }

    #[test]
    fn overlay_scroll_nach_end_laesst_sich_wieder_hochscrollen() {
        // 1) Diff-Overlay: viele Zeilen -> End -> Render klemmt -> Up bewegt hoch.
        let mut app = app_bereit();
        let many: String = (0..100).map(|i| format!("+zeile {i}\n")).collect();
        app.overlay = Some(Overlay::Diff {
            content: many,
            files: 1,
            scroll: 0,
        });
        app.on_key(KeyCode::End, KeyModifiers::NONE);
        let _ = render_to_string(&mut app, 100, 24);
        let max_after_end = match app.overlay {
            Some(Overlay::Diff { scroll, .. }) => scroll,
            _ => panic!("Diff-Overlay erwartet"),
        };
        assert!(max_after_end > 0 && max_after_end < 1000, "{max_after_end}");

        app.on_key(KeyCode::Up, KeyModifiers::NONE);
        let after_up = match app.overlay {
            Some(Overlay::Diff { scroll, .. }) => scroll,
            _ => panic!("Diff-Overlay erwartet"),
        };
        assert_eq!(after_up, max_after_end - 1);

        // 2) Hilfe-Overlay: gleicher Test.
        app.overlay = Some(Overlay::Help { scroll: 0 });
        app.on_key(KeyCode::End, KeyModifiers::NONE);
        let _ = render_to_string(&mut app, 100, 18);
        let help_max = match app.overlay {
            Some(Overlay::Help { scroll }) => scroll,
            _ => panic!("Hilfe-Overlay erwartet"),
        };
        assert!(help_max > 0 && help_max < 1000, "{help_max}");

        app.on_key(KeyCode::Up, KeyModifiers::NONE);
        let help_after_up = match app.overlay {
            Some(Overlay::Help { scroll }) => scroll,
            _ => panic!("Hilfe-Overlay erwartet"),
        };
        assert_eq!(help_after_up, help_max - 1);
    }

    #[test]
    fn direkte_shell_laeuft_nicht_blockierend_und_ist_abbrechbar() {
        let mut app = app_bereit();
        let (tx, rx) = mpsc::channel();
        let cancel = new_cancel();
        app.shell_running = Some(ShellRunning {
            cmd: "cargo test".to_string(),
            done: rx,
            cancel: cancel.clone(),
            started: Instant::now(),
        });
        assert!(app.is_busy());

        // UI rendert während laufendem Shell-Befehl ohne zu blockieren.
        let bild = render_to_string(&mut app, 100, 24);
        assert!(bild.contains("$ cargo test"), "{bild}");

        // Eingabe während laufendem Shell-Befehl wird vorgemerkt.
        app.input.insert_str("/status");
        app.submit();
        assert_eq!(app.queue.len(), 1);

        // Erstes Esc setzt den Abbruch-Schalter und verwirft die Warteschlange.
        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(app.queue.is_empty());
        assert!(!app.should_quit);

        // Ergebnis vom Worker wird sauber eingesammelt.
        tx.send(ShellOutcome::Cancelled).unwrap();
        assert!(app.reclaim_shell());
        assert!(app.shell_running.is_none());
        let text: String = app.lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(text.contains("Shell abgebrochen: $ cargo test"), "{text}");
    }

    fn all_text(app: &App) -> String {
        app.lines.iter().map(text_of).collect::<Vec<_>>().join("\n")
    }

    /// An app whose agent has `turns` user turns (with an answer each).
    fn app_mit_zuegen(turns: usize) -> App {
        let mut app = app_bereit();
        let agent = app.agent.as_mut().unwrap();
        agent.memory = crate::ShortTermMemory::new(Some("sys"));
        for n in 1..=turns {
            agent.memory.add_user(&format!("frage {n}"));
            agent
                .memory
                .add(serde_json::json!({"role": "assistant", "content": format!("antwort {n}")}));
        }
        app
    }

    fn tmp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit_tui_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tui_slash_paritaet_befehle_sind_registriert_und_lokal() {
        let mut app = app_bereit();
        for name in ["undo", "rewind", "fork", "sessions", "permissions", "init"] {
            assert!(
                autocomplete::BUILTIN_SLASH.iter().any(|s| s.name == name),
                "/{name} fehlt in BUILTIN_SLASH"
            );
        }
        // Nothing here may reach the model; `init` is left out, it writes a file.
        for cmd in ["/undo", "/rewind", "/fork", "/sessions", "/permissions"] {
            assert!(app.handle_slash(cmd), "{cmd} wurde nicht lokal beantwortet");
        }
    }

    #[test]
    fn tui_undo_nimmt_die_letzte_datei_aenderung_zurueck() {
        let mut app = app_bereit();
        let ws = tmp_dir("undo");
        let coding = crate::CodingTools::new(ws.to_str().unwrap(), false);
        std::fs::write(ws.join("a.txt"), "alt").unwrap();
        coding.write_file("a.txt", "neu").unwrap();
        coding.write_file("b.txt", "frisch").unwrap();
        app.coding = Some(coding.clone());

        assert!(app.handle_slash("/undo list"));
        assert_eq!(coding.checkpoint_count(), 2, "list must not undo");

        assert!(app.handle_slash("/undo"));
        assert!(!ws.join("b.txt").exists(), "new file removed again");
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "neu");

        assert!(app.handle_slash("/undo all"));
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "alt");
        assert_eq!(coding.checkpoint_count(), 0);

        assert!(app.handle_slash("/undo"));
        assert!(all_text(&app).contains("No file change to undo."));
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn tui_undo_wartet_auf_das_ende_des_laufs() {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        let ws = tmp_dir("undo_busy");
        let coding = crate::CodingTools::new(ws.to_str().unwrap(), false);
        coding.write_file("a.txt", "x").unwrap();
        app.coding = Some(coding.clone());

        assert!(app.handle_slash("/undo"));
        assert_eq!(coding.checkpoint_count(), 1, "nothing undone during a run");
        assert!(ws.join("a.txt").exists());
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn tui_rewind_listet_und_kuerzt_den_verlauf() {
        let mut app = app_mit_zuegen(3);

        assert!(app.handle_slash("/rewind"));
        let text = all_text(&app);
        assert!(
            text.contains("frage 1") && text.contains("frage 3"),
            "{text}"
        );
        assert_eq!(app.agent.as_ref().unwrap().memory.messages.len(), 7);

        assert!(app.handle_slash("/rewind 2"));
        let mem = &app.agent.as_ref().unwrap().memory;
        // system + turn 1 (user + assistant)
        assert_eq!(mem.messages.len(), 3);
        assert_eq!(mem.turn_starts().len(), 1);
        assert!(all_text(&app).contains("Back before turn 2"));
    }

    #[test]
    fn tui_rewind_auf_unbekannten_zug_aendert_nichts() {
        let mut app = app_mit_zuegen(2);
        for cmd in ["/rewind 0", "/rewind 3", "/rewind abc"] {
            assert!(app.handle_slash(cmd));
            assert_eq!(
                app.agent.as_ref().unwrap().memory.messages.len(),
                5,
                "{cmd}"
            );
        }
    }

    #[test]
    fn tui_fork_sichert_den_alten_ast_vor_dem_kuerzen() {
        let mut app = app_mit_zuegen(3);
        let dir = tmp_dir("fork");
        let file = dir.join("ast.json");

        assert!(app.handle_slash(&format!("/fork 2 {}", file.display())));

        let saved = crate::ShortTermMemory::load(file.to_str().unwrap()).unwrap();
        assert_eq!(saved.messages.len(), 7, "the old branch is complete");
        assert_eq!(app.agent.as_ref().unwrap().memory.messages.len(), 3);

        // A turn that does not exist writes no file.
        let other = dir.join("nie.json");
        assert!(app.handle_slash(&format!("/fork 9 {}", other.display())));
        assert!(!other.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tui_fork_ueberschreibt_keine_vorhandene_datei() {
        let mut app = app_mit_zuegen(3);
        let dir = tmp_dir("fork-exists");
        let file = dir.join("ast.json");
        std::fs::write(&file, "earlier branch").unwrap();

        assert!(app.handle_slash(&format!("/fork 2 {}", file.display())));

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "earlier branch");
        assert_eq!(app.agent.as_ref().unwrap().memory.messages.len(), 7);
        assert!(all_text(&app).contains("already exists"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn tui_rewind_waehrend_des_laufs_wird_abgelehnt() {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        assert!(app.handle_slash("/rewind 1"));
        assert!(all_text(&app).contains("A run is in progress"));
    }

    #[test]
    fn tui_init_legt_agents_md_an_und_ueberschreibt_nichts() {
        let mut app = app_bereit();
        let ws = tmp_dir("init");
        app.workspace_dir = ws.to_str().unwrap().to_string();
        let file = ws.join(crate::PROJECT_INSTRUCTIONS);

        assert!(app.handle_slash("/init"));
        let created = std::fs::read_to_string(&file).unwrap();
        assert!(created.contains("Guardrails"), "{created}");

        std::fs::write(&file, "meins").unwrap();
        assert!(app.handle_slash("/init"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "meins");
        assert!(all_text(&app).contains("already exists"));
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn tui_permissions_zeigt_den_modus() {
        let mut app = app_bereit();
        app.set_mode(crate::SessionMode::Auto);
        assert!(app.handle_slash("/permissions"));
        assert!(all_text(&app).contains(crate::SessionMode::Auto.describe()));
    }

    #[test]
    fn busy_submit_never_queues_history_changes() {
        let (mut app, _done_tx) = app_mit_laufendem_auftrag();
        for cmd in ["/UNDO all", "/rewind 1", "/fork 1"] {
            app.input.insert_str(cmd);
            app.submit();
            assert!(app.queue.is_empty(), "{cmd} was queued");
        }
        assert!(all_text(&app).contains("A run is in progress"));
    }

    #[test]
    fn invalid_undo_arguments_keep_the_checkpoint() {
        let mut app = app_bereit();
        let ws = tmp_dir("undo_invalid");
        let coding = crate::CodingTools::new(ws.to_str().unwrap(), false);
        coding.write_file("a.txt", "keep").unwrap();
        app.coding = Some(coding.clone());
        for cmd in ["/undo lsit", "/undo all extra"] {
            assert!(app.handle_slash(cmd));
            assert_eq!(coding.checkpoint_count(), 1);
            assert!(ws.join("a.txt").exists());
        }
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn rewind_clears_the_pending_plan_and_saves_the_shortened_session() {
        let mut app = app_mit_zuegen(2);
        let dir = tmp_dir("rewind_session");
        let file = dir.join("session.json");
        app.session = Some(file.to_str().unwrap().to_string());
        app.pending_plan = Some(("task".to_string(), "old plan".to_string()));
        assert!(app.handle_slash("/rewind 2"));
        assert!(app.pending_plan.is_none());
        let saved = crate::ShortTermMemory::load(file.to_str().unwrap()).unwrap();
        assert_eq!(saved.turn_starts().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn image_command_attaches_workspace_file_only_to_next_task() {
        use std::hash::BuildHasher;

        let mut app = app_bereit();
        let llm = Arc::new(crate::testing::FakeLlm::new(vec![vec![
            crate::Chunk::text("done"),
        ]]));
        app.agent = Some(Agent::new(llm.clone(), ToolRegistry::new()));
        let nonce = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
        let dir = std::env::temp_dir().join(format!("agentkit-tui-image-{nonce:x}"));
        std::fs::create_dir(&dir).unwrap();
        app.workspace_dir = dir.to_string_lossy().into_owned();
        std::fs::write(dir.join("a b.jpg"), [0xff, 0xd8, 0xff]).unwrap();
        assert!(app.handle_slash("/image missing"));
        assert!(app.images.is_empty());
        assert!(app.handle_slash("/image a b.jpg"));
        assert!(render_to_string(&mut app, 100, 25).contains("Images: 1"));
        assert!(app.handle_slash("/image clear"));
        assert!(app.images.is_empty());
        assert!(app.handle_slash("/image a b.jpg"));
        std::fs::remove_file(dir.join("a b.jpg")).unwrap();
        std::fs::remove_dir(dir).unwrap();
        app.start_task("what is this?".into());
        assert!(app.images.is_empty());
        let running = app.running.take().unwrap();
        running.done.recv_timeout(Duration::from_secs(5)).unwrap();
        let seen = llm.seen_messages.lock().unwrap();
        let parts = &seen[0].last().unwrap()["content"];
        assert_eq!(parts[0]["text"], "what is this?");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/jpeg;base64,/9j/");
    }

    // #331: `/mcp retry` and the retry before a run.

    fn hub_with_missing_server() -> Arc<McpHub> {
        let spec = crate::McpServerSpec {
            name: "late".to_string(),
            command: "agentkit-test-no-such-mcp-server-331".to_string(),
            args: Vec::new(),
            env: Vec::new(),
            disabled: false,
            tools: Vec::new(),
        };
        Arc::new(McpHub::connect(vec![spec], |_| true, true))
    }

    /// A hub with a failed server whose restart approval says yes and counts.
    fn hub_with_approved_retry() -> (Arc<McpHub>, Arc<std::sync::atomic::AtomicUsize>) {
        let hub = hub_with_missing_server();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = asked.clone();
        hub.set_restart_approval(Arc::new(move |_: &str| {
            counter.fetch_add(1, Ordering::SeqCst);
            true
        }));
        (hub, asked)
    }

    /// Polls like the event loop until the MCP retry thread has answered.
    fn wait_for_mcp_retry(app: &mut App) {
        let start = Instant::now();
        while !app.reclaim_mcp_retry() {
            assert!(start.elapsed() < Duration::from_secs(20), "retry hangs");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn all_lines(app: &App) -> String {
        transcript(app)
    }

    #[test]
    fn mcp_retry_command_reports_a_server_that_stays_down() {
        let mut app = app_bereit();
        app.hub = hub_with_missing_server();
        app.input.insert_str("/mcp retry late");
        app.submit();
        assert!(app.is_busy() && app.overlay.is_none());

        app.input.insert_str("/context");
        app.submit();
        assert_eq!(app.queue.len(), 1, "input waits for the retry");

        wait_for_mcp_retry(&mut app);
        assert!(!app.is_busy() && app.queue.is_empty());
        let text = all_lines(&app);
        assert!(text.contains("Connecting MCP servers again"), "{text}");
        assert!(
            text.contains("MCP server 'late' is still not connected:"),
            "{text}"
        );
    }

    #[test]
    fn mcp_retry_without_failed_servers_says_so_and_unknown_names_fail() {
        let mut app = app_bereit();
        app.input.insert_str("/mcp retry");
        app.submit();
        wait_for_mcp_retry(&mut app);
        assert!(all_lines(&app).contains("All MCP servers are connected."));

        app.input.insert_str("/mcp retry nope");
        app.submit();
        wait_for_mcp_retry(&mut app);
        assert!(all_lines(&app).contains("MCP: unknown MCP server 'nope'"));
    }

    #[test]
    fn mcp_panel_r_retries_the_selected_server() {
        let mut app = app_mit_offenem_mcp_panel();
        app.hub = hub_with_missing_server();
        app.on_mcp_key(KeyCode::Char('r'));
        assert!(app.mcp_retry.is_some());
        wait_for_mcp_retry(&mut app);
        assert!(all_lines(&app).contains("MCP server 'late' is still not connected:"));
    }

    #[test]
    fn ctrl_r_in_the_mcp_panel_does_not_retry() {
        let mut app = app_mit_offenem_mcp_panel();
        app.hub = hub_with_missing_server();
        app.on_key(KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(app.mcp_retry.is_none());
    }

    #[test]
    fn task_starts_after_the_retry_before_run_and_only_one_is_made() {
        let mut app = app_bereit();
        let (hub, asked) = hub_with_approved_retry();
        app.hub = hub;

        app.input.insert_str("first question");
        app.submit();
        assert!(app.running.is_none(), "the run waits for the retry");
        assert!(app.is_busy());

        wait_for_mcp_retry(&mut app);
        assert!(app.running.is_some(), "the task started after the retry");
        assert!(app.queue.is_empty());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(all_lines(&app).contains("MCP server 'late' is still not connected:"));
        assert!(!app.hub.retry_before_run_due(), "once per session");
    }

    #[test]
    fn plan_task_keeps_its_strategy_when_auto_is_chosen_during_the_retry() {
        let mut app = app_bereit();
        let (hub, _) = hub_with_approved_retry();
        app.hub = hub;

        app.input.insert_str("/plan fix the parser");
        app.submit();
        let waiting = app.mcp_retry.as_ref().and_then(|r| r.waiting.clone());
        let (task, strategy) = waiting.expect("the plan run waits for the retry");
        assert_eq!(task, "fix the parser");
        assert!(matches!(strategy, crate::RunStrategy::Planning(_)));

        // What choosing Auto in the retry's approval does.
        app.set_mode(crate::SessionMode::Auto);
        let waiting = app.mcp_retry.as_ref().and_then(|r| r.waiting.clone());
        assert!(matches!(
            waiting,
            Some((_, crate::RunStrategy::Planning(_)))
        ));
        wait_for_mcp_retry(&mut app);
        assert!(app.running.is_some());
    }

    #[test]
    fn slash_input_that_goes_to_the_model_gets_the_retry_before_run() {
        let mut app = app_bereit();
        let (hub, asked) = hub_with_approved_retry();
        app.hub = hub;
        app.input.insert_str("/usr/bin/tool fails, why?");
        app.submit();
        assert!(app.mcp_retry.as_ref().is_some_and(|r| r.waiting.is_some()));
        wait_for_mcp_retry(&mut app);
        assert!(app.running.is_some());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn esc_during_the_retry_before_run_cancels_the_waiting_task() {
        let mut app = app_bereit();
        let (hub, _) = hub_with_approved_retry();
        app.hub = hub;
        app.input.insert_str("first question");
        app.submit();
        app.input.insert_str("second question");
        app.submit();
        assert_eq!(app.queue.len(), 1);

        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.should_quit);
        assert!(app.queue.is_empty(), "queued input dropped");
        wait_for_mcp_retry(&mut app);
        assert!(app.running.is_none(), "the cancelled task does not start");
        assert!(app.agent.is_some());
        assert!(all_lines(&app).contains("MCP server 'late' is still not connected:"));
    }

    #[test]
    fn ctrl_c_during_the_retry_cancels_first_and_quits_second() {
        let mut app = app_bereit();
        let (hub, _) = hub_with_approved_retry();
        app.hub = hub;
        app.input.insert_str("first question");
        app.submit();

        app.on_ctrl_c();
        assert!(!app.should_quit, "the first press cancels");
        app.on_ctrl_c();
        assert!(app.should_quit, "the second press quits");
        wait_for_mcp_retry(&mut app);
        assert!(app.running.is_none());
    }

    fn prompt_cmd(name: &str, template: &str) -> crate::PromptCommand {
        crate::PromptCommand {
            name: name.to_string(),
            help: format!("custom {name}"),
            template: template.to_string(),
            ignored_settings: Vec::new(),
        }
    }

    fn transcript(app: &App) -> String {
        app.lines.iter().map(text_of).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn custom_command_sends_its_prompt_to_the_agent() {
        let mut app = app_bereit();
        let mut review = prompt_cmd("review", "Review $ARGUMENTS for bugs.");
        review.ignored_settings = vec!["model".to_string()];
        app.set_prompt_commands(vec![review]);

        app.start_task("/review src/lib.rs".to_string());

        let running = app.running.take().expect("the command starts a run");
        let agent = running
            .done
            .recv_timeout(Duration::from_secs(10))
            .expect("run ends");
        let users: Vec<&str> = agent
            .memory
            .messages
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_str())
            .collect();
        assert_eq!(users, vec!["Review src/lib.rs for bugs."]);
        let shown = transcript(&app);
        assert!(shown.contains("/review src/lib.rs"), "{shown}");
        assert!(shown.contains("settings (model)"), "{shown}");
    }

    #[test]
    fn builtin_and_frontend_commands_shadow_custom_ones() {
        let (_tx, approval_rx) = mpsc::channel();
        let mut app = App::leer(Arc::new(AtomicBool::new(true)), approval_rx);
        app.extra_commands = vec![TuiCommand {
            name: "graph".to_string(),
            help: String::new(),
            run: Arc::new(|_: &[&str]| "graph".to_string()),
        }];
        app.set_prompt_commands(vec![
            prompt_cmd("help", "x"),
            prompt_cmd("ctx", "x"),
            prompt_cmd("graph", "x"),
            prompt_cmd("review", "y"),
        ]);
        let names: Vec<&str> = app
            .prompt_commands
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["review"]);
        let shown = transcript(&app);
        for name in ["/help", "/ctx", "/graph"] {
            assert!(
                shown.contains(&format!("Custom command {name} is hidden")),
                "{shown}"
            );
        }
        // The built-in still answers locally.
        assert!(app.handle_slash("/help"));
    }

    #[test]
    fn help_and_popup_list_custom_commands() {
        let mut app = app_bereit();
        app.set_prompt_commands(vec![
            prompt_cmd("review", "Review $ARGUMENTS"),
            prompt_cmd("explain", "Explain."),
        ]);
        assert!(app.handle_slash("/help"));
        let shown = transcript(&app);
        assert!(shown.contains("Custom commands"), "{shown}");
        assert!(
            shown.contains("/review") && shown.contains("custom review"),
            "{shown}"
        );

        let popup = compute_popup("/rev", &[], &app.prompt_commands, &[]).unwrap();
        assert_eq!(popup.items[0].label, "/review");
        assert_eq!(popup.items[0].insert, "/review ");
        assert!(popup.items[0].complete_only);
        let popup = compute_popup("/expl", &[], &app.prompt_commands, &[]).unwrap();
        assert_eq!(popup.items[0].insert, "/explain");
        assert!(!popup.items[0].complete_only);
    }

    #[test]
    fn a_custom_command_never_approves_a_pending_plan() {
        let mut app = app_bereit();
        app.set_mode(crate::SessionMode::Ask);
        app.set_prompt_commands(vec![prompt_cmd("go", "1")]);
        app.pending_plan = Some(("Fix the parser".to_string(), "a: read".to_string()));

        app.start_task("/go".to_string());

        assert_eq!(app.mode(), crate::SessionMode::Ask, "no auto approval");
        assert!(!transcript(&app).contains("Plan freigegeben"));
        assert_eq!(app.planning_task.as_deref(), Some("Fix the parser"));
        assert!(app.pending_plan.is_none());
        if let Some(running) = app.running.take() {
            running.done.recv_timeout(Duration::from_secs(10)).ok();
        }
    }

    #[test]
    fn the_popup_puts_the_exact_name_first_and_leaves_aliases_alone() {
        let custom = vec![prompt_cmd("un", "x"), prompt_cmd("quit-now", "y")];
        let popup = compute_popup("/un", &[], &custom, &[]).unwrap();
        assert_eq!(popup.items[0].label, "/un");
        assert!(popup.items.iter().any(|i| i.label == "/undo"));
        assert!(compute_popup("/quit", &[], &custom, &[]).is_none());
        assert!(compute_popup("/ctx", &[], &custom, &[]).is_none());
        let popup = compute_popup("/qu", &[], &custom, &[]).unwrap();
        assert_eq!(popup.items[0].label, "/quit-now");
    }
}
