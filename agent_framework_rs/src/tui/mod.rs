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

use std::ops::Range;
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
use crate::events::{AgentEvent, EventData};
use crate::memory::one_line;
use crate::slash::{Rewind, SlashLine, Tone};
use crate::{
    context_report, new_cancel, render_steps, Agent, Cancel, EventBus, McpHub, ToolRegistry,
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

/// What the UI itself needs to know. How the agent is built is the caller's
/// business, see [`run`].
pub struct TuiConfig {
    pub workspace: String,
    /// Name of the loaded workspace (`--ws NAME`).
    pub workspace_name: Option<String>,
    /// How a task is run (`-s plan_execute` → phase driver, see
    /// [`crate::strategy`]).
    pub run_strategy: crate::RunStrategy,
    /// Initial shell approval mode: `true` = ask, `false` = auto.
    pub ask_approval: bool,
    /// Session file (`--session`): the history is saved after every turn.
    /// Loading it is part of the build.
    pub session: Option<String>,
    /// Slash commands of the frontend (see [`TuiCommand`]).
    pub extra_commands: Vec<TuiCommand>,
    /// Custom slash commands that send a prompt (`commands/*.md`); a built-in
    /// or frontend command of the same name wins.
    pub prompt_commands: Vec<crate::PromptCommand>,
    /// Runs after the TUI has closed, with the agent in its final state.
    pub on_exit: Option<crate::SessionEndFn>,
    /// Trace writer (`--trace DIR`) for `agentkit viz`.
    pub trace: Option<Arc<crate::trace::TraceWriter>>,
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

/// Runs the TUI until the user quits. `build` makes the agent on a background
/// thread, so that the window opens at once; it gets the approval callback of
/// the UI. It must not write to the terminal, which belongs to the TUI by then:
/// what it has to say goes into [`Startup::notes`].
pub fn run(
    cfg: TuiConfig,
    build: impl FnOnce(ApproveFn) -> Startup + Send + 'static,
) -> std::io::Result<()> {
    let approval_mode = Arc::new(AtomicBool::new(cfg.ask_approval));
    let (req_tx, req_rx) = mpsc::channel::<ApprovalReq>();
    let (start_tx, start_rx) = mpsc::channel();
    let approve = approve_in_ui(approval_mode.clone(), req_tx);
    let prev_hook = std::panic::take_hook();
    let ui = thread::current().id();
    std::panic::set_hook(Box::new(move |info| {
        if hold_back_panic(ui, TERMINAL_ACTIVE.load(Ordering::Relaxed)) {
            crate::coding::warn_user(&info.to_string());
        } else {
            restore_terminal();
            prev_hook(info);
        }
    }));
    // Before the agent: without a terminal nothing else is to start.
    let terminal = init_terminal()
        .map_err(|e| std::io::Error::new(e.kind(), format!("--tui needs a terminal: {e}")))?;
    thread::spawn(move || {
        let _ = start_tx.send(build(approve));
    });

    let mut app = App::leer(approval_mode, req_rx);
    app.starting = Some(start_rx);
    app.set_workspace(&cfg.workspace);
    if let Some(writer) = cfg.trace {
        app.bus = EventBus::with_trace(writer);
        app.events = app.bus.subscribe();
    }
    app.session = cfg.session;
    if matches!(cfg.run_strategy, crate::RunStrategy::Planning(_)) {
        app.set_mode(crate::SessionMode::Plan);
    } else {
        app.run_strategy = cfg.run_strategy;
    }
    app.extra_commands = cfg.extra_commands;
    app.set_prompt_commands(cfg.prompt_commands);
    app.workspace_name = cfg.workspace_name;

    let result = app.run(terminal);
    restore_terminal();
    // Held back while the TUI owned the screen (a failing checkpoint disk).
    for warning in crate::coding::take_deferred_warnings() {
        eprintln!("[WARN] {warning}");
    }
    let agent = result?;
    if let (Some(on_exit), Some(agent)) = (cfg.on_exit, agent.as_ref()) {
        on_exit(agent);
    }
    Ok(())
}

/// Is the panic of this thread to be reported only after the TUI has closed? Yes
/// for every thread but `ui`, as long as the TUI owns the screen: it runs on and
/// shows the failed tool or run itself.
fn hold_back_panic(ui: thread::ThreadId, screen_owned: bool) -> bool {
    screen_owned && thread::current().id() != ui
}

/// Läuft das Vollbild-TUI gerade? Dann darf niemand auf stderr schreiben
/// (siehe den Wechsel zur Responses API in `llm.rs`).
pub(crate) static TERMINAL_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn init_terminal() -> std::io::Result<DefaultTerminal> {
    TERMINAL_ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
    // `ratatui::init` installs a hook of its own that restores the terminal for
    // every panic, also for one that a worker thread catches. Ours stays.
    let hook = std::panic::take_hook();
    let terminal = ratatui::try_init();
    std::panic::set_hook(hook);
    let terminal = terminal.inspect_err(|_| {
        // Only if it got half of the way: without a terminal, the escape
        // sequence would end up in whatever takes the output.
        if ratatui::crossterm::terminal::is_raw_mode_enabled().unwrap_or(false) {
            let _ = ratatui::try_restore();
        }
        TERMINAL_ACTIVE.store(false, std::sync::atomic::Ordering::Relaxed);
    })?;
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableMouseCapture);
    Ok(terminal)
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

/// Whether the cursor is in a word with an `@`.
fn mentions_file(before: &str) -> bool {
    let word = before.rsplit(char::is_whitespace).next();
    word.is_some_and(|word| word.contains('@'))
}

/// Program and arguments of an `$EDITOR` such as `code --wait` or
/// `"C:\\Program Files\\x.exe" -n`. A full path to a file is the program as
/// a whole, also with spaces in it. Outside of Windows, where it separates
/// folders, `\\` takes the next character as it is.
fn editor_command(value: &str) -> (String, Vec<String>) {
    let value = value.trim();
    let path = std::path::Path::new(value);
    if path.is_absolute() && path.is_file() {
        return (value.to_string(), Vec::new());
    }
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None);
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match quote {
            _ if c == '\\' && !cfg!(windows) && quote != Some('\'') => {
                word.get_or_insert_with(String::new).extend(chars.next());
            }
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_with(String::new);
            }
            None if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    let program = if words.is_empty() {
        String::new()
    } else {
        words.remove(0)
    };
    (program, words)
}

/// The approval callback of the agent: it asks in the UI, unless the mode is
/// auto or the command is on the persistent allow list.
fn approve_in_ui(mode: Arc<AtomicBool>, req_tx: Sender<ApprovalReq>) -> ApproveFn {
    let allow = crate::config::allow_liste();
    Arc::new(move |cmd: &str| {
        if !mode.load(Ordering::Relaxed)
            || crate::config::ohne_rueckfrage(cmd, |p| allow.contains(p))
        {
            return true;
        }
        let (resp_tx, resp_rx) = mpsc::channel();
        if req_tx.send((cmd.to_string(), resp_tx)).is_err() {
            return false;
        }
        resp_rx.recv().unwrap_or(false)
    })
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

/// The finished agent with its companions, as [`run`] gets it from its caller.
pub struct Startup {
    pub agent: Agent,
    pub model_label: String,
    /// The switch around the agent's LLM for `/model` (`None` only in tests).
    pub model: Option<Arc<crate::SwitchLlm>>,
    pub hub: Arc<McpHub>,
    /// Registry without MCP tools, the base for switching servers.
    pub mcp_base: ToolRegistry,
    /// Messages of the build, shown at the start.
    pub notes: Vec<SlashLine>,
    /// The file tools hold the `/undo` stack; `None` in demo mode.
    pub coding: Option<crate::CodingTools>,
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
    /// The cursor is in a word with an `@`; `workspace_files` is kept that long.
    mentioning: bool,

    pub plan_mode: bool,
    pub planning_task: Option<String>,
    pub pending_plan: Option<(String, String)>,
    /// What was entered while `pending_plan` was on the screen and something
    /// still ran: commands and the reply to the plan, which comes last.
    plan_input: std::collections::VecDeque<String>,

    pub lines: Transcript,
    pub detail_lines: Transcript,
    pub details: bool,
    offen: std::collections::HashMap<String, OffenerAufruf>,
    pub aktiv: Vec<Aktivitaet>,
    plan_schritte: Vec<String>,
    /// The lines of the streaming answer in `lines` and in `detail_lines`. Others
    /// can append lines after them meanwhile: notices, background agents.
    answer: Option<(Range<usize>, Range<usize>)>,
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
            mentioning: false,
            plan_mode: false,
            planning_task: None,
            pending_plan: None,
            plan_input: std::collections::VecDeque::new(),
            lines: Transcript::default(),
            detail_lines: Transcript::default(),
            details: false,
            offen: std::collections::HashMap::new(),
            aktiv: Vec::new(),
            plan_schritte: Vec::new(),
            answer: None,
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

    /// After a run or a shell command, which may have changed the files and
    /// the branch.
    fn workspace_changed(&mut self) {
        self.git_branch = detect_git_branch(&self.workspace_dir);
        self.workspace_files = None;
        // An open list shows them at once.
        if self.popup.is_some() && mentions_file(&self.input.text_before_cursor()) {
            self.refresh_popup();
        }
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
        self.push_slash_lines(start.notes);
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
                self.run_external_editor(&mut terminal)?;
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
    fn run_external_editor(&mut self, terminal: &mut DefaultTerminal) -> std::io::Result<()> {
        let chosen = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        let editor = chosen("VISUAL").or_else(|| chosen("EDITOR"));
        let fallback = if cfg!(windows) { "notepad" } else { "vi" };
        let editor = editor.unwrap_or_else(|| fallback.to_string());
        let (program, args) = editor_command(&editor);
        let Ok(path) = prompt_file(self.input.text()) else {
            self.set_toast("Temporäre Editor-Datei konnte nicht geschrieben werden");
            return Ok(());
        };
        restore_terminal();
        let program = crate::mcp::resolve_command(&program, None);
        let mut command = std::process::Command::new(program);
        let status = command.args(args).arg(&path).status();
        // Before anything that can end the program: the prompt must not stay behind.
        let edited = std::fs::read_to_string(&path);
        let _ = std::fs::remove_file(&path);
        *terminal = init_terminal()?;
        let _ = terminal.clear();

        match status {
            Ok(s) if s.success() => {
                if let Ok(edited) = edited {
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
        Ok(())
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
            // The list needs the input field; a draft there is worth more.
            if !matches!(self.input.text().as_ref(), "" | "/") {
                self.set_toast("Ctrl+P needs an empty input field");
                return;
            }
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
            self.start_queued();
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
                        self.close_popup();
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
                        self.close_popup();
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
            self.close_popup();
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
            self.close_popup();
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
            let dropped = self.clear_queue();
            if dropped > 0 {
                self.push(note_line(
                    &format!("{dropped} vorgemerkte Eingabe(n) verworfen."),
                    self.theme.warning,
                ));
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
        let dropped = self.clear_queue();
        if dropped > 0 {
            self.push(note_line(
                &format!("{dropped} queued input(s) dropped."),
                self.theme.warning,
            ));
        }
    }

    fn cancel_running(&mut self) {
        if let Some(run) = &self.running {
            run.cancel.store(true, Ordering::Relaxed);
            self.push(note_line(
                "⏸ breche ab … (Esc erneut: TUI sofort beenden)",
                self.theme.warning,
            ));
            let dropped = self.clear_queue();
            if dropped > 0 {
                self.push(note_line(
                    &format!("{dropped} vorgemerkte Eingabe(n) verworfen."),
                    self.theme.warning,
                ));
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
        self.close_popup();
        self.popup_dismissed = true;
        if execute_if_ready && popup.kind == PopupKind::Slash && !item.complete_only {
            self.submit();
        }
    }

    /// ... because the input is another one now: the next `@` reads the files again.
    fn close_popup(&mut self) {
        self.popup = None;
        if std::mem::take(&mut self.mentioning) {
            self.workspace_files = None;
        }
    }

    fn refresh_popup(&mut self) {
        if self.popup_dismissed {
            self.popup = None;
            return;
        }
        let before = self.input.text_before_cursor();
        // Workspace-Dateien erst scannen, wenn der Nutzer wirklich `@` tippt, and
        // again with each new `@`: they may have changed meanwhile.
        let mentioned = std::mem::replace(&mut self.mentioning, mentions_file(&before));
        if mentioned && !self.mentioning {
            self.workspace_files = None;
        }
        if self.mentioning && self.workspace_files.is_none() {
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
        let (content, files) = collect_git_diff(self.coding.as_ref(), &self.workspace_dir);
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
        self.close_popup();
        self.popup_dismissed = false;
        self.set_toast("Message queued for the current run.");
    }

    fn submit(&mut self) {
        let task = self.input.text().trim().to_string();
        if task.is_empty() {
            return;
        }
        self.input.clear();
        self.close_popup();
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
            // The plan is on the screen already: up to the reply, the input is
            // for the plan, in the order in which it was entered.
            let replied = self
                .plan_input
                .back()
                .is_some_and(|last| !last.starts_with(['/', '!']));
            let for_plan = self.pending_plan.is_some() && !replied;
            self.push(note_line(
                &format!(
                    "⏳ vorgemerkt ({}): {}",
                    self.queue.len() + self.plan_input.len() + 1,
                    one_line(&task, 60)
                ),
                self.theme.muted,
            ));
            if for_plan {
                self.plan_input.push_back(task);
            } else {
                self.queue.push_back(task);
            }
            return;
        }
        self.start_task(task);
        // Unless that started a run, the queue no longer waits for a plan.
        self.start_queued();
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
                self.workspace_changed();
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

    /// Starts what was entered during a run. While a plan waits for its decision
    /// the queue waits too: its texts were written before the plan was there.
    fn start_queued(&mut self) {
        while !self.is_busy() {
            let next = match self.plan_input.pop_front() {
                None if self.pending_plan.is_none() => self.queue.pop_front(),
                next => next,
            };
            let Some(task) = next else {
                break;
            };
            self.start_task(task);
        }
    }

    /// Empties the queue and returns how much was in it.
    fn clear_queue(&mut self) -> usize {
        let count = self.queue.len() + self.plan_input.len();
        self.queue.clear();
        self.plan_input.clear();
        count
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

    fn push_slash(&mut self, (tone, text): SlashLine) {
        let t = self.theme;
        let color = match tone {
            Tone::Heading => t.accent,
            Tone::Info => t.cyan,
            Tone::Muted => t.muted,
            Tone::Success => t.success,
            Tone::Warning => t.warning,
            Tone::Error => t.error,
        };
        self.push(note_line(&text, color));
    }

    fn push_slash_lines(&mut self, lines: Vec<SlashLine>) {
        for line in lines {
            self.push_slash(line);
        }
    }

    fn handle_mode(&mut self, rest: &[&str]) {
        let (switched, line) = crate::slash::mode(self.mode(), rest);
        self.push_slash(line);
        if let Some(mode) = switched {
            self.set_mode(mode);
            self.set_toast(mode.describe());
        } else if rest.is_empty() {
            self.push(note_line("Shift+Tab switches it too.", self.theme.muted));
        }
    }

    /// `/model`, see [`crate::slash::model`]. During a run a switch counts from
    /// its next model call on.
    fn handle_model(&mut self, rest: &[&str]) {
        let Some(model) = self.model.clone() else {
            self.push(note_line(
                "The agent is still starting.",
                self.theme.warning,
            ));
            return;
        };
        let models = crate::configured_models();
        let (switched, lines) = crate::slash::model(&model, &models, rest, None);
        self.push_slash_lines(lines);
        if let Some(label) = switched {
            self.set_toast(format!("Model: {label}"));
            self.model_label = label;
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
        // It may have changed in another terminal.
        self.git_branch = detect_git_branch(&self.workspace_dir);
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
        let lines =
            crate::slash::workspace(kopf, rest, self.coding.as_ref(), &mut self.workspace_name);
        self.push_slash_lines(lines);
    }

    fn handle_compact(&mut self, rest: &[&str]) {
        let Some(agent) = self.agent.as_mut() else {
            self.push(note_line("The agent is working.", self.theme.warning));
            return;
        };
        let lines = crate::slash::compact(agent, rest);
        self.refresh_ctx_usage();
        self.push_slash_lines(lines);
    }

    fn handle_export(&mut self, rest: &[&str]) {
        let Some(agent) = self.agent.as_ref() else {
            self.push(note_line("The agent is working.", self.theme.warning));
            return;
        };
        let (preview, line) = crate::slash::export(&agent.memory, rest);
        if let Some(md) = preview {
            self.push_lines(render_markdown_block(&md, &self.theme));
        }
        self.push_slash(line);
    }

    fn handle_undo(&mut self, rest: &[&str]) {
        // A running turn may write a file right now; undoing under its feet
        // would race with it.
        if self.is_busy() {
            self.push(note_line(
                "A run is in progress — /undo works between turns.",
                self.theme.warning,
            ));
            return;
        }
        self.push_slash_lines(crate::slash::undo(self.coding.as_ref(), rest));
    }

    /// `/rewind` and `/fork`, see [`crate::slash::rewind`]. The scrollback above
    /// stays visible, only the model's context shrinks.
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
        match crate::slash::rewind(agent, kopf, rest) {
            Rewind::Turns(texts) => {
                self.push_lines(turn_lines(&texts, &t));
                self.push(note_line(
                    &format!("/{kopf} <n> goes back to before turn n"),
                    t.muted,
                ));
            }
            Rewind::Refused(line) => self.push_slash(line),
            Rewind::Done(lines) => {
                // Never execute a plan from the discarded branch.
                self.pending_plan = None;
                self.planning_task = None;
                self.plan_schritte.clear();
                self.push_slash_lines(lines);
                self.refresh_ctx_usage();
                self.save_session();
            }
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
        self.push_slash(crate::slash::init(&self.workspace_dir));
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
            // The run may have changed it, and the command may be a commit.
            self.git_branch = detect_git_branch(&self.workspace_dir);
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
        let done = running.done.try_recv();
        if !matches!(done, Err(mpsc::TryRecvError::Empty)) {
            // The end of the run belongs above the next task.
            self.drain_events();
        }
        match done {
            Ok(agent) => {
                self.agent = Some(agent);
                self.running = None;
                self.message_target = None;
                self.workspace_changed();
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
                let dropped = self.clear_queue();
                if dropped > 0 {
                    self.push(note_line(
                        &format!("{dropped} vorgemerkte Eingabe(n) verworfen."),
                        self.theme.error,
                    ));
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
                self.end_answer_before(fremd);
                self.detail_lines.push(step_line(step, &self.theme));
            }
            EventData::ToolCall { name, args } => {
                self.end_answer_before(fremd);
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
                self.end_answer_before(fremd);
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
                if !fremd {
                    // The last text of the run can be another one than the result,
                    // for example when the steps are used up.
                    let shown =
                        self.answer.is_some() && self.assistant_buf.trim_end().ends_with(t.trim());
                    if !ist_plan && !shown && !t.is_empty() {
                        self.end_assistant();
                        self.stream_text(&t);
                    }
                    self.end_assistant();
                }
            }
            EventData::Plan(steps) => {
                self.end_answer_before(fremd);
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
                self.end_answer_before(fremd);
                let text = plan.render();
                self.push_lines(plan_lines(&text, &self.theme));
                if let Some(task) = self.planning_task.take() {
                    self.pending_plan = Some((task, text));
                    // Entered for an earlier plan, not for this one.
                    while let Some(input) = self.plan_input.pop_back() {
                        self.queue.push_front(input);
                    }
                    self.push(note_line(crate::PLAN_REPLY_HINT, self.theme.warning));
                    if !self.queue.is_empty() {
                        let waiting = self.queue.len();
                        self.push(note_line(
                            &format!("{waiting} queued input(s) will start after your decision."),
                            self.theme.muted,
                        ));
                    }
                }
            }
            EventData::Error { name, error } => {
                self.end_answer_before(fremd);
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
                self.end_answer_before(fremd);
                self.push(note_line(
                    &format!("⨯ abgebrochen ({where_})"),
                    self.theme.error,
                ));
            }
            EventData::BackgroundResult { id, kind, result } => {
                self.end_answer_before(fremd);
                self.push(note_line(
                    &format!("⇠ Hintergrund-Ergebnis {id} ({kind}) eingespielt"),
                    self.theme.cyan,
                ));
                self.detail_lines
                    .extend(toolresult_lines(&id, &result, &self.theme));
            }
            EventData::Structured { kind, payload } if kind == crate::USER_MESSAGE => {
                if let Some(text) = payload["text"].as_str() {
                    self.end_answer_before(fremd);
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
                    self.end_answer_before(fremd);
                    self.push(note_line(&line, self.theme.warning));
                }
            }
            EventData::Structured { kind, payload } if kind == crate::CONNECT_RETRY => {
                if let Some(line) = crate::connect_retry_line(&payload) {
                    self.end_answer_before(fremd);
                    self.push(note_line(&format!("⟳ {line}"), self.theme.warning));
                }
            }
            EventData::Structured { .. } | EventData::None => {}
        }
    }

    /// Something else than text follows the answer. A background agent (`fremd`)
    /// reports while the main agent streams on and must not cut its answer.
    fn end_answer_before(&mut self, fremd: bool) {
        if !fremd {
            self.end_assistant();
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
        let end = self.detail_lines.len();
        if self.thinking_tail.take().is_some() {
            if let Some((_, detail)) = &mut self.answer {
                *detail = end..end;
                self.detail_text_offset = self.assistant_buf.len();
            }
        }
        if self.answer.is_none() {
            let start = self.lines.len();
            self.answer = Some((start..start, end..end));
            self.assistant_buf.clear();
        }
        self.assistant_buf.push_str(t);
        self.rerender_assistant();
    }

    /// Replaces the lines of the answer and leaves those after it alone.
    fn rerender_assistant(&mut self) {
        let Some((lines, detail)) = self.answer.take() else {
            return;
        };
        let block = self.answer_lines(&self.assistant_buf);
        let detail_block = if self.detail_text_offset == 0 {
            block.clone()
        } else {
            self.answer_lines(&self.assistant_buf[self.detail_text_offset..])
        };
        self.answer = Some((
            lines.start..lines.start + block.len(),
            detail.start..detail.start + detail_block.len(),
        ));
        self.lines.replace(lines, block);
        self.detail_lines.replace(detail, detail_block);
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
        self.answer = None;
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

/// The file with the prompt for the external editor. The caller removes it.
fn prompt_file(text: String) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write;
    let (path, mut file) = crate::config::private_temp_file("agentkit_prompt_", ".md")?;
    if let Err(e) = file.write_all(text.as_bytes()) {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(path)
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

    /// The prompt lies in a directory all users share (issue #632).
    #[test]
    fn the_prompt_for_the_editor_is_a_new_private_file() {
        let path = super::prompt_file("my prompt".into()).unwrap();
        let other = super::prompt_file("my prompt".into()).unwrap();
        assert_ne!(path, other);
        assert_eq!(path.extension().unwrap(), "md");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "my prompt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        for path in [path, other] {
            std::fs::remove_file(path).unwrap();
        }
    }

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

    #[test]
    fn only_a_panic_of_the_interface_restores_the_terminal() {
        let ui = thread::current().id();
        assert!(!hold_back_panic(ui, true));
        let in_worker = |owned| thread::spawn(move || hold_back_panic(ui, owned)).join();
        assert!(in_worker(true).unwrap());
        assert!(!in_worker(false).unwrap(), "nothing would show it later");
    }

    fn delta(text: &str) -> AgentEvent {
        AgentEvent::new(crate::events::TEXT_DELTA, EventData::TextDelta(text.into()))
    }

    /// A background agent reports while the main agent streams.
    #[test]
    fn a_foreign_event_does_not_cut_the_answer() {
        use crate::events::{FINAL, STEP};
        let answer = "```rust\nfn main() {}\n```\ndone **x**";
        let args = serde_json::json!({"pattern": "x"});
        let foreign = [
            AgentEvent::with_meta(STEP, EventData::Step { step: 1 }, 1, "explorer:x".into()),
            tool_call("grep", args, "explorer:x", "1"),
            AgentEvent::with_meta(
                FINAL,
                EventData::Final("other".into()),
                1,
                "explorer:x".into(),
            ),
        ];
        let transcript = |foreign: &[AgentEvent]| {
            let (mut app, _done) = app_mit_laufendem_auftrag();
            app.apply_event(delta(&answer[..13]));
            for event in foreign {
                app.apply_event(event.clone());
            }
            app.apply_event(delta(&answer[13..]));
            for event in foreign {
                app.apply_event(event.clone());
            }
            app.apply_event(AgentEvent::new(FINAL, EventData::Final(answer.into())));
            let lines: Vec<String> = app.lines.iter().map(text_of).collect();
            let details = app.detail_lines.iter().map(text_of).collect::<Vec<_>>();
            (lines, details.join("\n"))
        };
        let (expected, text) = transcript(&[]);
        let (lines, details) = transcript(&foreign);
        assert_eq!(lines, expected);
        assert!(details.starts_with(&text), "{details}");
        assert_eq!(details.matches("done").count(), 1, "{details}");
        assert!(details.contains("grep"), "{details}");
    }

    #[test]
    fn another_result_than_the_streamed_text_is_shown() {
        let (mut app, _done) = app_mit_laufendem_auftrag();
        app.apply_event(delta("Waiting for the checks."));
        let end = AgentEvent::new(
            crate::events::FINAL,
            EventData::Final("steps used up".into()),
        );
        app.apply_event(end);
        let text = app.lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        assert!(text.contains("Waiting for the checks."), "{text}");
        assert!(text.contains("steps used up"), "{text}");
    }

    /// The worker reports its last events and its end after the UI has read the
    /// events: they come before the next task all the same.
    #[test]
    fn the_end_of_a_run_comes_before_the_queued_task() {
        let (mut app, done) = app_mit_laufendem_auftrag();
        app.queue.push_back("/help".into());
        app.bus.publish(AgentEvent::new(
            crate::events::FINAL,
            EventData::Final("the answer".into()),
        ));
        let agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![]))).build();
        done.send(agent).unwrap();
        assert!(app.reclaim_agent());
        app.drain_events();
        let text = app.lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
        let at = |part: &str| text.find(part).unwrap_or_else(|| panic!("{part}: {text}"));
        assert!(at("the answer") < at("/help"), "{text}");
    }

    #[test]
    fn a_notice_during_the_answer_stays() {
        let (mut app, _done) = app_mit_laufendem_auftrag();
        app.apply_event(delta("Hello "));
        app.input.insert_str("next task");
        app.submit();
        app.apply_event(delta("wor"));
        app.push(note_line("another notice", app.theme.muted));
        app.apply_event(delta("ld\n\nmore"));
        for lines in [&app.lines, &app.detail_lines] {
            let text = lines.iter().map(text_of).collect::<Vec<_>>().join("\n");
            let at = |part: &str| text.find(part).unwrap_or_else(|| panic!("{part}: {text}"));
            assert!(at("Hello world") < at("more"), "{text}");
            assert!(at("more") < at("next task"), "{text}");
            assert!(at("next task") < at("another notice"), "{text}");
        }
    }

    /// The plan is visible, but something still runs: `/reset` and then "1" go
    /// in this order, Esc drops both, and "/…" can also be feedback.
    #[test]
    fn input_for_a_visible_plan_keeps_its_order() {
        let agent = || {
            let llm = crate::testing::FakeLlm::new(vec![]);
            Agent::builder(Arc::new(llm)).build()
        };
        let busy = |inputs: &[&str]| {
            let (mut app, done) = app_mit_laufendem_auftrag();
            app.plan_mode = true;
            app.pending_plan = Some(("fix the parser".into(), "a: read".into()));
            for input in inputs {
                app.input.insert_str(input);
                app.submit();
            }
            (app, done)
        };
        let (mut app, done) = busy(&["/reset", "1"]);
        done.send(agent()).unwrap();
        app.reclaim_agent();
        assert_eq!(app.planning_task.as_deref(), Some("1"), "a task of its own");
        assert_eq!(app.mode(), crate::SessionMode::Plan);

        let (mut app, done) = busy(&["1"]);
        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        done.send(agent()).unwrap();
        app.reclaim_agent();
        assert!(app.running.is_none() && app.pending_plan.is_some());

        let (mut app, done) = busy(&["/usr/bin/tool also needs updating"]);
        done.send(agent()).unwrap();
        app.reclaim_agent();
        assert!(app.running.is_some() && app.pending_plan.is_none());
        assert_eq!(app.planning_task.as_deref(), Some("fix the parser"));
    }

    #[test]
    fn a_mode_change_during_the_start_keeps_the_queue() {
        let (mut app, _done) = app_mit_laufendem_auftrag();
        let (_start, starting) = mpsc::channel();
        (app.running, app.starting) = (None, Some(starting));
        app.input.insert_str("first task");
        app.submit();
        app.on_key(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(app.queue, ["first task"]);
    }

    /// Ends the current run with a plan for `task` in the transcript.
    fn finish_with_plan(app: &mut App, done: mpsc::Sender<Agent>, reply: Option<&str>) {
        let json = r#"{"approach":"small","steps":[{"id":"a","step":"read"}]}"#;
        let plan = crate::PlanningOutput::from_json(json, 12).unwrap();
        app.apply_event(AgentEvent::new(
            crate::events::PLANNING,
            EventData::Planning(plan),
        ));
        if let Some(reply) = reply {
            app.input.insert_str(reply);
            app.submit();
        }
        app.apply_event(AgentEvent::new(crate::events::DONE, EventData::Done));
        let llm = crate::testing::FakeLlm::new(vec![]);
        done.send(Agent::builder(Arc::new(llm)).build()).unwrap();
        assert!(app.reclaim_agent());
    }

    /// What was queued before the plan was there does not answer it.
    #[test]
    fn a_queued_task_waits_for_the_decision_on_the_plan() {
        let busy_with_plan = |queued: &str| {
            let (mut app, done) = app_mit_laufendem_auftrag();
            app.set_mode(crate::SessionMode::Plan);
            app.planning_task = Some("fix the parser".to_string());
            app.input.insert_str(queued);
            app.submit();
            (app, done)
        };
        for queued in ["update the changelog", "1"] {
            // Rejected: the queued task runs next, as one of its own.
            let (mut app, done) = busy_with_plan(queued);
            finish_with_plan(&mut app, done, None);
            assert!(app.pending_plan.is_some() && app.running.is_none());
            assert_eq!(app.queue, [queued]);
            assert_eq!(app.mode(), crate::SessionMode::Plan);
            app.input.insert_str("3");
            app.submit();
            assert!(app.running.is_some() && app.queue.is_empty());
            assert_eq!(app.planning_task.as_deref(), Some(queued));

            // Approved: the plan runs first.
            let (mut app, done) = busy_with_plan(queued);
            finish_with_plan(&mut app, done, None);
            app.input.insert_str("2");
            app.submit();
            assert!(app.running.is_some() && app.pending_plan.is_none());
            assert_eq!(app.queue, [queued]);

            // A mode change discards the plan and frees the queue.
            let (mut app, done) = busy_with_plan(queued);
            finish_with_plan(&mut app, done, None);
            app.on_key(KeyCode::BackTab, KeyModifiers::SHIFT);
            assert!(app.running.is_some() && app.queue.is_empty());

            // Entered with the plan on the screen, it is the reply.
            let (mut app, done) = busy_with_plan(queued);
            finish_with_plan(&mut app, done, Some("2"));
            assert!(app.running.is_some() && app.pending_plan.is_none());
            assert_eq!(app.mode(), crate::SessionMode::Ask);
            assert_eq!(app.queue, [queued]);
        }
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

    #[test]
    fn shell_approval_asks_the_ui_only_in_ask_mode() {
        let mode = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel::<ApprovalReq>();
        let approve = approve_in_ui(mode.clone(), tx);
        let worker = {
            let approve = approve.clone();
            thread::spawn(move || approve("rm -r somewhere"))
        };
        let (cmd, answer) = rx.recv().unwrap();
        assert_eq!(cmd, "rm -r somewhere");
        answer.send(false).unwrap();
        assert!(!worker.join().unwrap());

        mode.store(false, Ordering::Relaxed);
        assert!(approve("rm -r somewhere"));
        // Without a UI the answer is no.
        mode.store(true, Ordering::Relaxed);
        drop(rx);
        assert!(!approve("rm -r somewhere"));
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

    /// Space must never switch something the user cannot see.
    #[test]
    fn the_mcp_panel_scrolls_with_the_selection() {
        let config = |i: usize| {
            (
                format!("srv{i:02}"),
                serde_json::json!({"command": "no-such"}),
            )
        };
        let servers: serde_json::Map<_, _> = (0..40).map(config).collect();
        let file = std::env::temp_dir().join(format!("agentkit_mcp40_{}.json", std::process::id()));
        std::fs::write(
            &file,
            serde_json::json!({"mcpServers": servers}).to_string(),
        )
        .unwrap();
        let specs = crate::mcp::load_mcp_config(file.to_str().unwrap()).unwrap();
        std::fs::remove_file(&file).ok();
        let mut hub = McpHub::connect(specs, |_| false, false);
        hub.servers[0].set_tool_names((0..40).map(|i| format!("tool_{i:02}")).collect());

        let mut app = app_mit_offenem_mcp_panel();
        app.hub = Arc::new(hub);
        for (names, on_tools) in [("srv", false), ("tool_", true)] {
            app.mcp_sel = 0;
            app.mcp_tool_sel = on_tools.then_some(0);
            let down = (0..40).map(|i| (i, KeyCode::Down));
            let up = (0..40).rev().map(|i| (i, KeyCode::Up));
            for (i, key) in down.chain(up) {
                let shown = render_to_string(&mut app, 90, 24);
                let row = shown.lines().find(|l| l.contains(" › "));
                let name = format!("{names}{i:02}");
                assert!(row.is_some_and(|r| r.contains(&name)), "{name}: {shown}");
                app.on_key(key, KeyModifiers::NONE);
            }
        }
    }

    /// A warning below the selected server can be longer than the panel.
    #[test]
    fn the_selected_row_counts_more_than_the_warning_below_it() {
        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let mut top_row = |warning: usize| {
            let lines = vec!["before".into(), "SEL".into(), "w".repeat(warning).into()];
            let block = ratatui::widgets::Block::default();
            let draw = |f: &mut Frame| render::draw_mcp_list(f, f.area(), block, lines, 1..3);
            terminal.draw(draw).unwrap();
            let buf = terminal.backend().buffer();
            (0..6).map(|x| buf[(x, 0)].symbol()).collect::<String>()
        };
        assert_eq!(top_row(20), "before");
        assert_eq!(top_row(80).trim_end(), "SEL");
        assert_eq!(top_row(400).trim_end(), "SEL");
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
                notes: vec![(Tone::Info, "Hinweis vom Start".to_string())],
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

    /// The diff view shows Git's own diff, whatever the repository configures.
    #[test]
    fn the_diff_view_does_not_use_an_external_diff() {
        let ws = std::env::temp_dir().join(format!("agentkit_diffview_{}", std::process::id()));
        std::fs::remove_dir_all(&ws).ok();
        std::fs::create_dir_all(&ws).unwrap();
        let git = |args: &[&str]| {
            let mut cmd = crate::git_command();
            cmd.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
            let out = cmd.args(args).current_dir(&ws).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        };
        std::fs::write(ws.join("a.txt"), "one\n").unwrap();
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "x"]);
        git(&["config", "diff.external", "no-such-program"]);
        std::fs::write(ws.join("a.txt"), "two\n").unwrap();

        let mut app = app_bereit();
        let mut diff_of = |workspace: &std::path::Path, tools| {
            app.workspace_dir = workspace.to_str().unwrap().to_string();
            app.coding = tools;
            app.open_diff_overlay();
            match app.overlay.take() {
                Some(Overlay::Diff { content, files, .. }) => (content, files),
                _ => panic!("no diff view"),
            }
        };
        // The stop of an earlier run does not stop the diff.
        let run = crate::RunHandle::new();
        run.prepare_input(Some(&Arc::new(AtomicBool::new(true))), 1);
        let tools = crate::CodingTools::new(ws.to_str().unwrap(), false).with_run_handle(run);
        for tools in [None, Some(tools)] {
            let (content, files) = diff_of(&ws, tools);
            assert_eq!(files, 1);
            assert!(content.contains("+two"), "{content}");
        }
        // Looking does not create a directory.
        assert_eq!(diff_of(&ws.join("missing"), None).1, 0);
        assert!(!ws.join("missing").exists());
        std::fs::remove_dir_all(&ws).ok();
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

    #[test]
    fn a_damaged_head_shows_no_branch() {
        let dir = std::env::temp_dir().join(format!("agentkit_head_{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        for (head, shown) in [
            ("aaaaaaéé", None),
            ("not a commit", None),
            ("abc", None),
            (
                "0123456789abcdef0123456789abcdef01234567\n",
                Some("detached@0123456"),
            ),
            ("ref: refs/heads/fix/ä\n", Some("fix/ä")),
        ] {
            std::fs::write(dir.join(".git/HEAD"), head).unwrap();
            let branch = detect_git_branch(dir.to_str().unwrap());
            assert_eq!(branch.as_deref(), shown, "{head}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_end_of_a_huge_diff_is_in_view() {
        let mut app = app_bereit();
        let content = (0..70_000).map(|n| format!("+line {n}\n")).collect();
        app.overlay = Some(Overlay::Diff {
            content,
            files: 1,
            scroll: 0,
        });
        let top = render_to_string(&mut app, 80, 24);
        assert!(top.contains("+line 0 "), "{top}");
        app.on_key(KeyCode::End, KeyModifiers::NONE);
        let end = render_to_string(&mut app, 80, 24);
        assert!(end.contains("+line 69999 "), "{end}");
    }

    /// What a run or a shell command wrote can be mentioned next.
    #[test]
    fn mentions_know_files_created_by_a_run() {
        let dir = std::env::temp_dir().join(format!("agentkit_mention_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("oldfile.txt"), "").unwrap();
        let (mut app, done) = app_mit_laufendem_auftrag();
        app.set_workspace(dir.to_str().unwrap());
        // Without a word in between, so the list is not read again for that.
        let found = |app: &mut App, name: &str| {
            app.input.clear();
            app.popup_dismissed = false;
            app.input.insert_str(&format!("@{name}"));
            app.refresh_popup();
            app.popup.is_some()
        };
        assert!(found(&mut app, "oldf"));

        std::fs::write(dir.join("fromrun.txt"), "").unwrap();
        std::fs::remove_file(dir.join("oldfile.txt")).unwrap();
        let llm = crate::testing::FakeLlm::new(vec![]);
        done.send(Agent::builder(Arc::new(llm)).build()).unwrap();
        assert!(app.reclaim_agent());
        // The list that was open during the run, then a new one.
        assert!(app.popup.is_none());
        assert!(found(&mut app, "fromr") && !found(&mut app, "oldf"));

        std::fs::write(dir.join("fromshell.txt"), "").unwrap();
        let (done, rx) = mpsc::channel();
        app.shell_running = Some(ShellRunning {
            cmd: "touch x".to_string(),
            done: rx,
            cancel: new_cancel(),
            started: Instant::now(),
        });
        done.send(ShellOutcome::Cancelled).unwrap();
        assert!(app.reclaim_shell());
        assert!(found(&mut app, "froms"));

        // Something else, such as another terminal or `/undo`.
        std::fs::write(dir.join("fromelse.txt"), "").unwrap();
        app.input.clear();
        app.refresh_popup();
        assert!(found(&mut app, "frome"));

        // The input is emptied while a file is mentioned.
        std::fs::write(dir.join("fromlast.txt"), "").unwrap();
        app.on_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(app.input.is_empty());
        app.input.insert_str("@froml");
        app.refresh_popup();
        assert!(app.popup.is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_branch_follows_a_checkout() {
        let dir = std::env::temp_dir().join(format!("agentkit_branch_{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let checkout = |branch: &str| {
            std::fs::write(dir.join(".git/HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        };
        checkout("one");
        let (mut app, done) = app_mit_laufendem_auftrag();
        app.set_workspace(dir.to_str().unwrap());

        checkout("two");
        let llm = crate::testing::FakeLlm::new(vec![]);
        done.send(Agent::builder(Arc::new(llm)).build()).unwrap();
        app.reclaim_agent();
        assert_eq!(app.git_branch.as_deref(), Some("two"));

        checkout("three");
        app.show_status();
        assert_eq!(app.git_branch.as_deref(), Some("three"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ctrl_p_keeps_a_draft() {
        let mut app = app_bereit();
        app.input.set_text("a long draft");
        app.on_key(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert_eq!(app.input.text(), "a long draft");
        assert!(app.popup.is_none() && app.toast.is_some());
        app.input.clear();
        // Twice is not a draft.
        for _ in 0..2 {
            app.on_key(KeyCode::Char('p'), KeyModifiers::CONTROL);
            assert_eq!(app.input.text(), "/");
            assert!(app.popup.is_some());
        }
    }

    #[test]
    fn an_editor_may_have_arguments() {
        let spaced = "C:/Program Files/ed.exe";
        let quoted = format!("\"{spaced}\" -n 'a b' ''");
        for (value, program, args) in [
            ("vim", "vim", &[][..]),
            (" code  --wait ", "code", &["--wait"]),
            ("emacs -nw -q", "emacs", &["-nw", "-q"]),
            (&quoted, spaced, &["-n", "a b", ""]),
        ] {
            let (got, rest) = editor_command(value);
            assert_eq!(got, program);
            assert_eq!(rest, args);
        }
        #[cfg(not(windows))]
        assert_eq!(
            editor_command(r"/opt/My\ Ed/x --wait"),
            ("/opt/My Ed/x".to_string(), vec!["--wait".to_string()])
        );
        // A path with a space that nobody quoted.
        let dir = std::env::temp_dir().join(format!("agentkit editor {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("my editor");
        std::fs::write(&program, "").unwrap();
        let value = program.to_str().unwrap();
        assert_eq!(editor_command(value), (value.to_string(), vec![]));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_approval_card_shows_hidden_characters() {
        let mut app = app_bereit();
        let (answer, _rx) = mpsc::channel();
        app.pending = Some(("rm a.txt # \u{202e}ohce".to_string(), answer));
        let card = render_to_string(&mut app, 80, 24);
        assert!(card.contains("rm a.txt # <U+202E>ohce"), "{card}");
    }
}
