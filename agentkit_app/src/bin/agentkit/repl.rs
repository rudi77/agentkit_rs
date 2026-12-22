//! Die interaktive Session: Eingabeschleife, Vervollständigung und
//! Slash-Befehle.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use agentkit::coding::CodingTools;
use agentkit::{
    run_strategy_from_str, Agent, AgentRole, McpHub, Plan, RewindOutcome, RunStrategy, Skills,
    Strategy, ToolRegistry,
};

use super::args::Args;
use super::ausfuehren::{build_dummy, run_task, OnAccepted, TokenBudget, TraceSink};
use super::freigabe::{handle_permissions, Permissions};
use super::render::{abbrev, notify, Renderer, NOTIFY_AFTER};
use super::sitzung::{print_sessions, save_session};
use super::terminal::{eprintln, println};
use super::{Pal, CURRENT_CANCEL, INT_COUNT};

/// `/add-dir` und `/workspace` — die Logik liegt in [`agentkit::workspaces`]
/// (geteilt mit dem TUI), hier werden nur die Zeilen gezeigt.
fn handle_workspace(kopf: &str, rest: &[&str], ctx: &ReplCtx) {
    let pal = ctx.pal;
    let Some(coding) = ctx.coding else {
        println!(
            "{}Im Demo-Modus gibt es keine Datei-Werkzeuge — kein Arbeitsbereich zu verwalten.{}",
            pal.gray, pal.reset
        );
        return;
    };
    let config_dir = agentkit::config::config_dir();
    let mut name = ctx.ws_name.borrow_mut();
    let ergebnis = if kopf == "add-dir" {
        agentkit::workspaces::add_dir_command(rest, coding, name.as_deref(), config_dir.as_deref())
    } else {
        agentkit::workspaces::workspace_command(rest, coding, &mut name, config_dir.as_deref())
    };
    match ergebnis {
        Ok(zeilen) => {
            for zeile in zeilen {
                let farbe = if zeile.starts_with('✓') {
                    pal.green
                } else {
                    pal.cyan
                };
                println!("{farbe}{zeile}{}", pal.reset);
            }
        }
        Err(e) => println!("{}{e}{}", pal.yellow, pal.reset),
    }
}

/// `/undo` — die jüngste Datei-Änderung zurücknehmen.
///
/// `/undo` nimmt eine zurück, `/undo alle` alle. Betrifft nur Dateien: was ein
/// `run_shell` angerichtet hat, weiß agentkit nicht und behauptet es auch nicht.
fn handle_undo(rest: &[&str], ctx: &ReplCtx) {
    let pal = ctx.pal;
    let Some(coding) = ctx.coding else {
        println!(
            "{}Im Demo-Modus gibt es keine Datei-Werkzeuge — nichts zurückzunehmen.{}",
            pal.gray, pal.reset
        );
        return;
    };
    if coding.checkpoint_count() == 0 {
        println!(
            "{}Keine Datei-Änderung zum Zurücknehmen.{}",
            pal.gray, pal.reset
        );
        return;
    }
    // Ohne Argument die Liste zeigen, mit `alle` alles zurücknehmen, sonst eine.
    match rest.first().copied() {
        Some("alle") | Some("all") => {
            for meldung in coding.undo_all() {
                println!("{}✓ {meldung}{}", pal.green, pal.reset);
            }
        }
        Some("liste") | Some("list") => {
            println!("{}Rücknehmbar (jüngste zuerst){}", pal.bold, pal.reset);
            for pfad in coding.checkpoint_paths() {
                println!("  {}{pfad}{}", pal.cyan, pal.reset);
            }
        }
        _ => {
            if let Some(meldung) = coding.undo_last() {
                println!("{}✓ {meldung}{}", pal.green, pal.reset);
            }
            let rest_n = coding.checkpoint_count();
            if rest_n > 0 {
                println!(
                    "{}Noch {rest_n} Änderung(en) rücknehmbar (/undo alle){}",
                    pal.gray, pal.reset
                );
            }
        }
    }
}

/// `/init` — creates a skeleton for the project instructions; an existing file
/// is never overwritten (see [`agentkit::init_project_instructions`]).
fn handle_init(workspace: &str, pal: Pal) {
    match agentkit::init_project_instructions(workspace) {
        Ok(agentkit::InitOutcome::Created(path)) => println!(
            "{}✓ {} created — fill it in and restart.{}",
            pal.green,
            path.display(),
            pal.reset
        ),
        Ok(agentkit::InitOutcome::Exists(path)) => println!(
            "{}{} already exists — nothing changed.{}",
            pal.yellow,
            path.display(),
            pal.reset
        ),
        Err(e) => println!("{}Creating the file failed: {e}{}", pal.red, pal.reset),
    }
}

// -------------------------------------------------------------- Slash-Befehle

/// `/name args` of a custom command: its prompt and the settings notice;
/// `None` for every other slash input. `commands` holds no name a built-in
/// answers, so checking them before [`handle_slash`] keeps the built-in first.
fn expand_prompt_command(
    user: &str,
    commands: &[agentkit::PromptCommand],
) -> Option<(String, Option<String>)> {
    let (cmd, args) = agentkit::find_prompt_command(commands, user)?;
    Some((cmd.prompt(args), cmd.settings_notice()))
}

/// Names [`handle_slash`] answers that [`COMMANDS`] does not list.
const ALIASES: &[&str] = &["quit", "q", "perms", "ctx"];

/// Whether `name` (lowercase, without `/`) is a built-in REPL command.
fn is_builtin(name: &str) -> bool {
    ALIASES.contains(&name)
        || COMMANDS
            .iter()
            .any(|(c, _)| c.split_whitespace().next() == Some(&format!("/{name}")))
}

/// Drops the custom commands a built-in shadows and prints one warning per
/// dropped one — called once at REPL start.
pub(super) fn drop_shadowed_commands(
    commands: Vec<agentkit::PromptCommand>,
    pal: Pal,
) -> Vec<agentkit::PromptCommand> {
    let (kept, warnings) = agentkit::drop_shadowed(commands, is_builtin);
    for w in warnings {
        println!("{}{w}{}", pal.yellow, pal.reset);
    }
    kept
}

/// Das Eingabe-Zeichen des REPL. Eine Quelle für beide Schleifen: rustyline
/// misst die Cursorspalte am übergebenen Prompt, ein Auseinanderlaufen mit der
/// gepipten Variante würde den Cursor verschieben.
const PROMPT: &str = "› ";

/// Alles, was der REPL zum Abarbeiten einer Eingabe braucht und dabei NICHT
/// verändert. Gebündelt, weil sonst dieselben sieben Parameter durch vier
/// Ebenen gereicht würden (`agent` und `renderer` bleiben separat: `&mut`).
pub(super) struct ReplCtx<'a> {
    pub(super) plan: &'a Plan,
    pub(super) skills: Option<&'a Skills>,
    pub(super) roles: &'a [AgentRole],
    pub(super) hub: &'a McpHub,
    pub(super) mcp_base: &'a ToolRegistry,
    pub(super) pal: Pal,
    pub(super) session: Option<&'a str>,
    /// Für `/sessions`: die Sitzungen sind projektbezogen abgelegt.
    pub(super) workspace: &'a str,
    /// Für `/model`: die LLM-Hülle des Agenten — zeigt und wechselt das Modell.
    pub(super) model: &'a agentkit::SwitchLlm,
    /// `--reasoning-effort`: gilt auch für ein per `/model` gewähltes Modell.
    pub(super) reasoning_effort: Option<&'a str>,
    /// `--notify`: bei langen Läufen melden.
    pub(super) notify: bool,
    /// Freigabe-Regeln dieser Sitzung (`/permissions`).
    pub(super) perms: &'a Mutex<Permissions>,
    /// Für `/undo`: hält die Checkpoints der Datei-Änderungen.
    pub(super) coding: Option<&'a CodingTools>,
    /// `--trace DIR`: der Ereignisstrom wird zusätzlich als NDJSON mitgeschrieben.
    pub(super) trace: Option<&'a TraceSink>,
    /// `-s plan_execute`: Aufträge dieser REPL-Sitzung laufen über den
    /// Phasen-Treiber statt als einzelner Loop-Durchlauf — auch die Umsetzung
    /// eines freigegebenen Plans.
    pub(super) run_strategy: RunStrategy,
    /// Modus PLAN (`/mode plan`): Aufträge werden nur geplant. Die
    /// Shell-Freigabe steckt daneben in `perms` und gilt für die Umsetzung.
    pub(super) plan_mode: std::cell::Cell<bool>,
    /// Ein fertiger Plan, der auf Freigabe wartet: (Auftrag, Plan-Text).
    pub(super) pending_plan: std::cell::RefCell<Option<(String, String)>>,
    /// `--token-limit`: gilt je Auftrag, nicht für die ganze Sitzung.
    pub(super) token_limit: Option<u64>,
    /// Das Projekt-Bundle dieser Sitzung (`/graph`); `None` ohne Gedächtnis.
    pub(super) graph_dir: Option<&'a str>,
    /// Name des Workspace dieser Sitzung (`--ws`, `/workspace save`): `/add-dir`
    /// führt dann dessen gespeicherten Stand nach.
    pub(super) ws_name: std::cell::RefCell<Option<String>>,
    /// Custom slash commands (`commands/*.md`), without the ones a built-in
    /// shadows (see [`drop_shadowed_commands`]).
    pub(super) prompt_commands: &'a [agentkit::PromptCommand],
}

/// Der aktuelle Sitzungs-Modus des REPL: PLAN oder die Shell-Freigabe.
fn repl_mode(ctx: &ReplCtx) -> agentkit::SessionMode {
    if ctx.plan_mode.get() {
        agentkit::SessionMode::Plan
    } else if ctx.perms.lock().unwrap().alles {
        agentkit::SessionMode::Auto
    } else {
        agentkit::SessionMode::Ask
    }
}

/// Setzt den Modus. PLAN lässt die Shell-Freigabe stehen; wer PLAN verlässt,
/// verwirft einen offenen Plan (dieselbe Regel wie im TUI).
fn set_repl_mode(ctx: &ReplCtx, mode: agentkit::SessionMode) {
    ctx.plan_mode.set(mode == agentkit::SessionMode::Plan);
    match mode {
        agentkit::SessionMode::Ask => ctx.perms.lock().unwrap().alles = false,
        agentkit::SessionMode::Auto => ctx.perms.lock().unwrap().alles = true,
        agentkit::SessionMode::Plan => {}
    }
    if mode != agentkit::SessionMode::Plan && ctx.pending_plan.borrow_mut().take().is_some() {
        println!("{}Offener Plan verworfen.{}", ctx.pal.gray, ctx.pal.reset);
    }
}

/// Was aus einer REPL-Eingabe wird: Prompt, Strategie und — wenn ein Plan
/// entstehen soll — der Original-Auftrag dazu. `None` = nichts starten.
/// `from_command` = `user` is a custom command's prompt, which never approves
/// a pending plan (see [`agentkit::plan_reply_to`]).
fn repl_plan_flow(
    user: &str,
    from_command: bool,
    ctx: &ReplCtx,
) -> Option<(String, RunStrategy, Option<String>)> {
    let pal = ctx.pal;
    let planning = run_strategy_from_str("planning");
    let pending = ctx.pending_plan.borrow_mut().take();
    if let Some((original, plan)) = pending {
        return match agentkit::plan_reply_to(user, from_command) {
            agentkit::PlanReply::Execute { auto } => {
                let mode = if auto {
                    agentkit::SessionMode::Auto
                } else {
                    agentkit::SessionMode::Ask
                };
                set_repl_mode(ctx, mode);
                println!(
                    "{}✓ Plan freigegeben. {}{}",
                    pal.green,
                    mode.describe(),
                    pal.reset
                );
                Some((
                    agentkit::planned_task(&original, &plan),
                    ctx.run_strategy,
                    None,
                ))
            }
            agentkit::PlanReply::Discard => {
                println!("{}Plan verworfen.{}", pal.gray, pal.reset);
                None
            }
            agentkit::PlanReply::Revise(feedback) => Some((
                agentkit::revise_plan_task(&original, &plan, &feedback),
                planning,
                Some(original),
            )),
        };
    }
    if ctx.plan_mode.get() {
        return Some((user.to_string(), planning, Some(user.to_string())));
    }
    Some((user.to_string(), ctx.run_strategy, None))
}

/// `/mode [nachfragen|auto|plan]` — ohne Wert den aktuellen Modus zeigen.
fn handle_mode(rest: &[&str], ctx: &ReplCtx) {
    let pal = ctx.pal;
    match rest {
        [] => println!(
            "{}Modus: {}{} (nachfragen | auto | plan)",
            pal.bold,
            repl_mode(ctx).label(),
            pal.reset
        ),
        [wert] => match agentkit::SessionMode::parse(wert) {
            Some(mode) => {
                set_repl_mode(ctx, mode);
                println!("{}✓ {}{}", pal.green, mode.describe(), pal.reset);
            }
            None => println!(
                "{}Unbekannter Modus '{wert}' (nachfragen | auto | plan){}",
                pal.yellow, pal.reset
            ),
        },
        _ => println!(
            "{}Nutzung: /mode [nachfragen|auto|plan]{}",
            pal.yellow, pal.reset
        ),
    }
}

enum Dispatch {
    Quit,
    Remember,
    Rejected,
}

/// `store` persists the input. It runs before anything that can end the
/// process, but a prompt that starts a run must pass the hooks first.
fn repl_dispatch(
    user: &str,
    agent: &mut Agent,
    renderer: &mut Renderer,
    ctx: &ReplCtx,
    store: OnAccepted,
) -> Dispatch {
    let pal = ctx.pal;
    let expanded;
    let from_command = user.starts_with('/');
    let user = if from_command {
        let Some((prompt, notice)) = expand_prompt_command(user, ctx.prompt_commands) else {
            store();
            if !handle_slash(user, agent, ctx) {
                println!("{}Bye.{}", pal.gray, pal.reset);
                return Dispatch::Quit;
            }
            return Dispatch::Remember;
        };
        if let Some(notice) = notice {
            println!("{}{notice}{}", pal.gray, pal.reset);
        }
        expanded = prompt;
        expanded.as_str()
    } else {
        user
    };
    let Some((prompt, strategy, plan_for)) = repl_plan_flow(user, from_command, ctx) else {
        store();
        return Dispatch::Remember;
    };
    // Before the run, so its tool list stays fixed while it runs.
    if ctx.hub.retry_before_run_due() && !repl_retry_before_run(agent, ctx) {
        store();
        return Dispatch::Remember;
    }
    // Agent kurz herausnehmen, auf dem Worker laufen lassen, zurückholen.
    let vorher = agentkit::context_report(agent).total;
    let start = std::time::Instant::now();
    let taken = std::mem::replace(agent, build_dummy());
    let (back, final_text, _hard, usage, _) = run_task(
        taken,
        (&prompt, Default::default(), store),
        renderer,
        ctx.trace,
        agentkit::strategy::TurnSource::Model(strategy),
        &TokenBudget::new(ctx.token_limit),
        None,
    );
    *agent = back;
    let Ok(final_text) = final_text else {
        return Dispatch::Rejected;
    };
    if let Some(task) = plan_for {
        if agentkit::is_plan(&final_text) {
            *ctx.pending_plan.borrow_mut() = Some((task, final_text));
            println!("{}{}{}", pal.yellow, agentkit::PLAN_REPLY_HINT, pal.reset);
        }
    }
    // Bilanz des Zuges: nur GEMESSENE Werte — belegter Kontext und Dauer.
    // Bewusst keine Kostenschätzung: die bräuchte eine Preistabelle, die schon
    // beim nächsten Preisschritt falsch wäre.
    let nachher = agentkit::context_report(agent).total;
    let pal = ctx.pal;
    // Nur bei langen Läufen melden — bei einer Antwort in zwei Sekunden sitzt
    // der Mensch ohnehin davor.
    if start.elapsed() >= NOTIFY_AFTER {
        notify("agentkit: Auftrag fertig", ctx.notify);
    }
    let dauer = format!("{:.1}", start.elapsed().as_secs_f64()).replace('.', ",");
    // Der Verbrauch ist gemessen (Provider-`usage`), der Kontext geschätzt —
    // beides nebeneinander, weil gerade die Differenz zeigt, was der Cache spart.
    let verbrauch = if usage.total() > 0 {
        format!(" · Tokens {}", agentkit::fmt_usage(&usage))
    } else {
        String::new()
    };
    println!(
        "{}  ↳ Kontext {} Tokens (+{}){verbrauch} · {dauer} s{}",
        pal.gray,
        agentkit::fmt_tokens(nachher),
        agentkit::fmt_tokens(nachher.saturating_sub(vorher)),
        pal.reset
    );
    // Nach jedem Auftrag sichern — ein Absturz kostet höchstens den letzten Zug.
    if let Some(path) = ctx.session {
        save_session(agent, path);
    }
    Dispatch::Remember
}

pub(super) fn repl(agent: &mut Agent, renderer: &mut Renderer, ctx: &ReplCtx, stdin_is_tty: bool) {
    // Interaktives Terminal -> Zeileneditor (History, Ctrl-A/E/W/U, Ctrl-R,
    // Mehrzeilen-Eingabe). Gepipter stdin -> schlichter Zeilen-Loop wie bisher:
    // der REPL bleibt scriptbar (liest Kommandos und Folge-Antworten bis EOF).
    if stdin_is_tty {
        repl_editor(agent, renderer, ctx);
    } else {
        repl_piped(agent, renderer, ctx);
    }
}

fn repl_piped(agent: &mut Agent, renderer: &mut Renderer, ctx: &ReplCtx) {
    use std::io::BufRead;
    let pal = ctx.pal;
    let stdin = std::io::stdin();
    loop {
        print!("\n{}{PROMPT}{}", pal.green, pal.reset);
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            println!("\n{}Bye.{}", pal.gray, pal.reset);
            return;
        }
        let user = line.trim();
        if user.is_empty() {
            continue;
        }
        let action = repl_dispatch(user, agent, renderer, ctx, Box::new(|| {}));
        if matches!(action, Dispatch::Quit) {
            return;
        }
    }
}

/// „Eingabe noch unvollständig?" — ein offener ```-Fence oder ein Zeilenende
/// mit `\` heißt: Enter fügt eine Zeile an, statt zu senden.
fn input_incomplete(input: &str) -> bool {
    input.matches("```").count() % 2 == 1 || input.ends_with('\\')
}

/// Wie viele Vorschläge höchstens — eine Bildschirmseite reicht, sonst
/// scrollt der Verlauf weg.
const MAX_CANDIDATES: usize = 50;

/// [`complete_with`] without custom commands — the form the older tests use.
#[cfg(test)]
fn complete_at(line: &str, pos: usize, workspace: &Path) -> (usize, Vec<String>) {
    complete_with(line, pos, workspace, &[])
}

/// Completes at the cursor: `/command` at the start of the line from
/// [`COMMANDS`] and then `custom` (the custom commands as `/name`), `@path`
/// anywhere from the workspace.
///
/// Returns the start index of the piece to replace and the candidates
/// (rustyline's `Completer` contract). A pure function, so it is testable
/// without building a terminal.
fn complete_with(
    line: &str,
    pos: usize,
    workspace: &Path,
    custom: &[String],
) -> (usize, Vec<String>) {
    let bis_cursor = &line[..pos.min(line.len())];

    // Slash-Befehl: nur am Anfang der Eingabe und solange kein Leerzeichen kam
    // (danach sind es Argumente, z. B. `/rewind 2`).
    if let Some(rest) = bis_cursor.strip_prefix('/') {
        if !rest.contains(char::is_whitespace) {
            let treffer = COMMANDS
                .iter()
                .map(|(c, _)| *c)
                .chain(custom.iter().map(String::as_str))
                .filter(|c| c.starts_with(bis_cursor))
                .map(|c| format!("{c} "))
                .collect();
            return (0, treffer);
        }
    }

    // `@pfad`: ab dem letzten `@` des aktuellen Wortes.
    if let Some(at) = bis_cursor.rfind('@') {
        let fragment = &bis_cursor[at + 1..];
        if !fragment.contains(char::is_whitespace) {
            return (at + 1, pfad_kandidaten(workspace, fragment));
        }
    }

    (pos, Vec::new())
}

/// Workspace-relative Pfade, die auf `fragment` passen. Verzeichnisse bekommen
/// ein `/`, damit man weitertabben kann; versteckte Einträge bleiben außen vor,
/// solange nicht ausdrücklich mit `.` gesucht wird.
fn pfad_kandidaten(workspace: &Path, fragment: &str) -> Vec<String> {
    let (rel_dir, prefix) = match fragment.rsplit_once('/') {
        Some((d, p)) => (d, p),
        None => ("", fragment),
    };
    let Ok(eintraege) = std::fs::read_dir(workspace.join(rel_dir)) else {
        return Vec::new();
    };
    let mut out: Vec<String> = eintraege
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with(prefix) || (name.starts_with('.') && !prefix.starts_with('.')) {
                return None;
            }
            let ist_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let voll = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            Some(if ist_dir { format!("{voll}/") } else { voll })
        })
        .collect();
    out.sort();
    out.truncate(MAX_CANDIDATES);
    out
}

/// Der rustyline-Helfer: Mehrzeilen-Erkennung ([`input_incomplete`]) und
/// Tab-Vervollständigung ([`complete_at`]). Hints und Highlighting bleiben leer.
struct ReplHelper {
    /// Ausgangspunkt der `@pfad`-Vervollständigung.
    ///
    /// Bewusst **ohne** Sandbox-Prüfung: der Vorschlag ist reine Tipphilfe,
    /// und tippen kann der Mensch ohnehin jeden Pfad. `@../x` oder `@/etc/x`
    /// lassen sich also vervollständigen — lesen kann der Agent sie trotzdem
    /// nicht, die Grenze zieht `CodingTools::safe` beim Werkzeugaufruf.
    workspace: PathBuf,
    /// The custom commands as `/name`, for completion.
    custom: Vec<String>,
}

impl rustyline::validate::Validator for ReplHelper {
    fn validate(
        &self,
        ctx: &mut rustyline::validate::ValidationContext,
    ) -> rustyline::Result<rustyline::validate::ValidationResult> {
        use rustyline::validate::ValidationResult;
        if input_incomplete(ctx.input()) {
            Ok(ValidationResult::Incomplete)
        } else {
            Ok(ValidationResult::Valid(None))
        }
    }
}

impl rustyline::completion::Completer for ReplHelper {
    type Candidate = String;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &rustyline::Context<'_>,
    ) -> rustyline::Result<(usize, Vec<String>)> {
        Ok(complete_with(line, pos, &self.workspace, &self.custom))
    }
}

impl rustyline::hint::Hinter for ReplHelper {
    type Hint = String;
}

impl rustyline::highlight::Highlighter for ReplHelper {}

impl rustyline::Helper for ReplHelper {}

/// The history file as the REPL writes it. The line editor only reads the file
/// at the start: it cannot move to the worker thread, and its own append may
/// rewrite the whole file, which would lose old entries if the process ends
/// halfway. The format is rustyline's `#V2`, one escaped entry per line.
struct HistoryFile {
    path: PathBuf,
    /// Entries of failed writes. They go out with the next one.
    unsaved: Mutex<Vec<String>>,
}

impl HistoryFile {
    fn new(path: PathBuf) -> Self {
        HistoryFile {
            path,
            unsaved: Mutex::new(Vec::new()),
        }
    }

    fn store(&self, entry: String) {
        let mut unsaved = self.unsaved.lock().unwrap();
        unsaved.push(entry);
        if self.append(&unsaved).is_ok() {
            unsaved.clear();
        }
    }

    /// Adds `entries` in one write in append mode, so sessions running side by
    /// side keep each other's entries.
    fn append(&self, entries: &[String]) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let mut options = std::fs::OpenOptions::new();
        options.read(true).append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&self.path)?;
        let mut text = String::new();
        if file.metadata()?.len() == 0 {
            text.push_str("#V2\n");
        } else {
            // An interrupted write may have left a line without its end.
            let mut last = [0];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
            if last != *b"\n" {
                text.push('\n');
            }
        }
        for entry in entries {
            text.push_str(&entry.replace('\\', "\\\\").replace('\n', "\\n"));
            text.push('\n');
        }
        file.write_all(text.as_bytes())
    }
}

/// One line from the editor: runs it and stores it in `history` as soon as
/// [`repl_dispatch`] accepts it.
fn submit_line(
    raw: &str,
    agent: &mut Agent,
    renderer: &mut Renderer,
    ctx: &ReplCtx,
    history: Option<&Arc<HistoryFile>>,
) -> Dispatch {
    let store: OnAccepted = match history.cloned() {
        Some(history) => {
            let entry = raw.to_string();
            Box::new(move || history.store(entry))
        }
        None => Box::new(|| {}),
    };
    // Check the expanded prompt before persisting the raw input,
    // including arguments of custom slash commands.
    let user = raw.replace("\\\n", "\n");
    repl_dispatch(&user, agent, renderer, ctx, store)
}

fn repl_editor(agent: &mut Agent, renderer: &mut Renderer, ctx: &ReplCtx) {
    use rustyline::error::ReadlineError;
    let pal = ctx.pal;

    let mut rl: rustyline::Editor<ReplHelper, rustyline::history::FileHistory> =
        match rustyline::Editor::new() {
            Ok(rl) => rl,
            Err(e) => {
                // Kein Editor möglich (exotisches Terminal) -> schlichter Loop.
                eprintln!(
                    "{}Zeileneditor nicht verfügbar ({e}) — einfacher Modus.{}",
                    pal.gray, pal.reset
                );
                return repl_piped(agent, renderer, ctx);
            }
        };
    rl.set_helper(Some(ReplHelper {
        workspace: PathBuf::from(ctx.workspace),
        custom: ctx
            .prompt_commands
            .iter()
            .map(|c| format!("/{}", c.name))
            .collect(),
    }));

    // Persistente History über Sessions hinweg (Pfeiltasten, Ctrl-R).
    let history = agentkit::config::history_path().map(|p| Arc::new(HistoryFile::new(p)));
    if let Some(h) = &history {
        let _ = rl.load_history(&h.path);
    }
    // Farbcodes im Prompt sind erlaubt: rustyline überspringt ANSI-Sequenzen
    // beim Messen der Cursorspalte.
    let prompt = format!("{}{PROMPT}{}", pal.green, pal.reset);

    loop {
        println!();
        match rl.readline(&prompt) {
            Ok(line) => {
                let raw = line.trim();
                if raw.is_empty() {
                    continue;
                }
                let action = submit_line(raw, agent, renderer, ctx, history.as_ref());
                if matches!(action, Dispatch::Rejected) {
                    continue;
                }
                // For the arrow keys; the file already has the entry.
                let _ = rl.add_history_entry(raw);
                if matches!(action, Dispatch::Quit) {
                    return;
                }
            }
            // Ctrl-C am Prompt: Zeile verworfen, weiter (Beenden via Ctrl-D//exit).
            Err(ReadlineError::Interrupted) => {
                println!(
                    "{}(Eingabe verworfen — Ctrl-D oder /exit beendet){}",
                    pal.gray, pal.reset
                );
            }
            Err(ReadlineError::Eof) => {
                println!("{}Bye.{}", pal.gray, pal.reset);
                return;
            }
            Err(e) => {
                eprintln!("{}Eingabefehler: {e}{}", pal.red, pal.reset);
                return;
            }
        }
    }
}

fn handle_slash(cmd: &str, agent: &mut Agent, ctx: &ReplCtx) -> bool {
    let ReplCtx {
        plan,
        skills,
        roles,
        hub,
        mcp_base,
        pal,
        ..
    } = *ctx;
    // In Kopf + Argumente zerlegen (für mehrwortige Befehle wie `/mcp on <name>`).
    let raw = cmd[1..].trim();
    let mut it = raw.split_whitespace();
    let head = it.next().unwrap_or("").to_lowercase();
    let rest: Vec<&str> = it.collect();
    match head.as_str() {
        "exit" | "quit" | "q" => return false,
        "help" => println!("{}", help_text(pal, ctx.prompt_commands)),
        "graph" => println!("{}", graph_slash(ctx.graph_dir, &rest)),
        "clear" => {
            let _ = std::process::Command::new(if cfg!(windows) { "cmd" } else { "clear" })
                .args(if cfg!(windows) {
                    vec!["/c", "cls"]
                } else {
                    vec![]
                })
                .status();
        }
        // Über den Agenten, nicht direkt auf `memory`: mit verwaltetem Kontext
        // sähe das Modell sonst weiter den ganzen Verlauf.
        "reset" => match agent.reset_conversation() {
            Ok(()) => println!("{}✓ Unterhaltung zurückgesetzt.{}", pal.green, pal.reset),
            Err(e) => println!("{}Zurücksetzen unvollständig: {e}{}", pal.yellow, pal.reset),
        },
        "plan" => println!("{}{}{}", pal.magenta, plan.render(), pal.reset),
        "mode" => handle_mode(&rest, ctx),
        "tools" => {
            let mut names = agent.tools.names();
            names.sort();
            println!("{}Tools:{} {}", pal.bold, pal.reset, names.join(", "));
        }
        "agents" => {
            if !agent.tools.has("task") {
                println!(
                    "{}(Sub-Agenten deaktiviert — ohne --no-subagents starten){}",
                    pal.gray, pal.reset
                );
            } else {
                println!(
                    "{}Sub-Agent-Rollen (task subagent_type=…):{}",
                    pal.bold, pal.reset
                );
                println!(
                    "  {}general{} — beliebige abgegrenzte Teilaufgabe (voller Coding-Zugriff)",
                    pal.cyan, pal.reset
                );
                for r in roles {
                    println!("  {}{}{} — {}", pal.cyan, r.name, pal.reset, r.description);
                }
            }
        }
        "skills" => match skills {
            None => println!(
                "{}(keine Skills aktiv — mit --skills <ordner> starten){}",
                pal.gray, pal.reset
            ),
            Some(s) => {
                let idx = s.index();
                if idx.is_empty() {
                    println!("{}(keine Skills gefunden){}", pal.gray, pal.reset);
                }
                for info in idx {
                    println!(
                        "  {}{}{} — {}",
                        pal.cyan, info.name, pal.reset, info.description
                    );
                }
            }
        },
        "export" => handle_export(&rest, agent, pal),
        "compact" => handle_compact(&rest, agent, pal),
        "model" => handle_model(&rest, ctx),
        "permissions" | "perms" => handle_permissions(&rest, ctx.perms, pal),
        "init" => handle_init(ctx.workspace, pal),
        "undo" => handle_undo(&rest, ctx),
        "add-dir" | "workspace" => handle_workspace(&head, &rest, ctx),
        "context" | "ctx" => handle_context(agent, &rest, pal),
        "rewind" | "fork" => handle_rewind(&head, &rest, agent, ctx),
        "sessions" => {
            let sitzungen = agentkit::list_sessions(ctx.workspace);
            if sitzungen.is_empty() {
                println!(
                    "{}(noch keine gespeicherten Sitzungen für dieses Projekt){}",
                    pal.gray, pal.reset
                );
            } else {
                print_sessions(&sitzungen, pal);
                println!(
                    "{}Fortsetzen: agentkit --continue (jüngste) oder --resume{}",
                    pal.gray, pal.reset
                );
            }
            if let Some(p) = ctx.session {
                println!("{}Aktuell: {p}{}", pal.gray, pal.reset);
            }
        }
        "mcp" => handle_mcp(&rest, agent, hub, mcp_base, pal),
        _ => println!(
            "{}Unbekannter Befehl: {cmd}{}  ({}/help{})",
            pal.red, pal.reset, pal.cyan, pal.reset
        ),
    }
    true
}

/// `/export` — den Gesprächsverlauf ausgeben oder schreiben.
///
/// `/export` (gekürzt ins Terminal) · `/export <datei>` (volles Markdown) ·
/// `/export <datei> --json` (die rohen Messages, wie `--session`).
fn handle_export(rest: &[&str], agent: &Agent, pal: Pal) {
    let as_json = rest.contains(&"--json");
    let path = rest.iter().find(|a| !a.starts_with("--"));

    let Some(path) = path else {
        if as_json {
            println!(
                "{}Für JSON braucht es eine Datei: /export <datei> --json{}",
                pal.yellow, pal.reset
            );
            return;
        }
        // Ohne Datei: gekürzte Ansicht, damit ein Coding-Verlauf mit großen
        // Tool-Ergebnissen nicht durchs Terminal rauscht.
        println!("{}", agent.memory.to_markdown(false));
        println!(
            "{}Gekürzte Ansicht — `/export <datei>` schreibt den vollen Verlauf.{}",
            pal.gray, pal.reset
        );
        return;
    };

    let result = if as_json {
        agent.memory.save(path)
    } else {
        std::fs::write(path, agent.memory.to_markdown(true)).map_err(|e| e.to_string())
    };
    match result {
        Ok(()) => println!(
            "{}✓ Verlauf geschrieben: {path}{} ({} Nachrichten)",
            pal.green,
            pal.reset,
            agent.memory.messages.len()
        ),
        Err(e) => println!("{}Export fehlgeschlagen: {e}{}", pal.red, pal.reset),
    }
}

/// `/context` — zeigt die Kontext-Belegung als Balken plus Abschnitts-Legende.
///
/// Dieselben Daten wie im TUI (`context_report`), nur als Text statt als
/// ratatui-Zeilen: ohne ctxman die Zeichen/4-Schätzung über die
/// `ShortTermMemory`, mit ctxman die echte Segment-Statistik.
fn handle_context(agent: &Agent, rest: &[&str], pal: Pal) {
    /// Breite des Belegungsbalkens in Zeichen.
    const BAR: usize = 40;

    // `/context alles` bzw. `/context <n>`: die Nachrichten statt der Belegung.
    let wahl = rest.first().copied().unwrap_or("");
    if !wahl.is_empty() {
        return handle_context_messages(agent, wahl, pal);
    }

    let r = agentkit::context_report(agent);
    let gefuellt = (BAR * r.total / r.budget.max(1)).min(BAR);
    let quelle = if r.managed {
        "Verwaltung: ctxman"
    } else {
        "Schätzung: Zeichen/4"
    };
    println!(
        "{}Kontext{}  {} von {} Tokens ({})  {}{}{}",
        pal.bold,
        pal.reset,
        agentkit::fmt_tokens(r.total),
        agentkit::fmt_tokens(r.budget),
        agentkit::fmt_pct(r.total, r.budget),
        pal.gray,
        quelle,
        pal.reset
    );
    println!(
        "  {}{}{}{}{}",
        pal.cyan,
        "█".repeat(gefuellt),
        pal.gray,
        "░".repeat(BAR - gefuellt),
        pal.reset
    );
    for seg in &r.segments {
        let note = seg
            .note
            .as_deref()
            .map(|n| format!(" — {n}"))
            .unwrap_or_default();
        println!(
            "  {:<22} {:>10} Tokens  {:>7}  {}{}{}",
            seg.label,
            agentkit::fmt_tokens(seg.tokens),
            agentkit::fmt_pct(seg.tokens, r.budget),
            pal.gray,
            format_args!("{}{note}", agentkit::fmt_count(seg.count)),
            pal.reset
        );
    }
    match r.budget.checked_sub(r.total) {
        Some(frei) => println!(
            "  {}{:<22} {:>10} Tokens{}",
            pal.gray,
            "frei",
            agentkit::fmt_tokens(frei),
            pal.reset
        ),
        None => println!(
            "  {}Budget um {} Tokens überschritten{}",
            pal.yellow,
            agentkit::fmt_tokens(r.total - r.budget),
            pal.reset
        ),
    }
    println!(
        "  {}/context alles zeigt die Nachrichten selbst{}",
        pal.gray, pal.reset
    );
}

/// `/context alles` und `/context <n>` — WAS im Kontext steht, nicht bloß wie
/// viel. Die Belegung allein reicht zum Debuggen nicht.
///
/// Nur der Haupt-Agent: der REPL hält die Sub-Agenten nicht (sie leben
/// innerhalb eines Tool-Aufrufs). Deren Kontext zeigt das TUI (`/context
/// <agent>`) und der Betrachter — beide bekommen ihn über den Bus bzw. den
/// Trace, wo der Agent ihn selbst ablegt.
fn handle_context_messages(agent: &Agent, wahl: &str, pal: Pal) {
    let messages = &agent.memory.messages;

    if let Ok(n) = wahl.parse::<usize>() {
        match messages.get(n) {
            Some(m) => println!(
                "{}Nachricht {n} von {}{}\n{}",
                pal.bold,
                messages.len(),
                pal.reset,
                serde_json::to_string_pretty(m).unwrap_or_default()
            ),
            None => println!(
                "{}Es gibt keine Nachricht {n} (0…{}).{}",
                pal.yellow,
                messages.len(),
                pal.reset
            ),
        }
        return;
    }

    println!(
        "{}Kontext{}  {} Nachrichten",
        pal.bold,
        pal.reset,
        messages.len()
    );
    for (i, m) in messages.iter().enumerate() {
        let rolle = m["role"].as_str().unwrap_or("?");
        let inhalt = m["content"].as_str().unwrap_or("");
        let text = match m["tool_calls"].as_array() {
            Some(calls) if !calls.is_empty() => {
                let namen: Vec<&str> = calls
                    .iter()
                    .map(|c| c["function"]["name"].as_str().unwrap_or("?"))
                    .collect();
                format!("→ {}  {inhalt}", namen.join(", "))
            }
            _ => inhalt.to_string(),
        };
        let flach: String = text
            .chars()
            .map(|c| if c == '\n' || c == '\r' { '⏎' } else { c })
            .take(100)
            .collect();
        println!(
            "  {:>3}  {}{:<10}{} {:>9} Tokens  {flach}",
            i,
            pal.cyan,
            rolle,
            pal.reset,
            agentkit::fmt_tokens(agentkit::count_tokens_text(&text)),
        );
    }
    println!(
        "  {}/context <n> zeigt eine Nachricht vollständig{}",
        pal.gray, pal.reset
    );
}

/// `/model` — zeigt das aktive Modell und die Auswahl aus `config.json`;
/// `/model NAME` wechselt dorthin.
///
/// Der Wechsel geschieht in der [`agentkit::SwitchLlm`]-Hülle, die auch
/// Sub-Agenten und Schwarm halten — sie folgen also mit, der Verlauf bleibt.
fn handle_model(rest: &[&str], ctx: &ReplCtx) {
    let pal = ctx.pal;
    let models = agentkit::configured_models();
    let Some(name) = rest.first() else {
        println!("{}Modell:{} {}", pal.bold, pal.reset, ctx.model.label());
        if models.is_empty() {
            println!(
                "{}Keine Auswahl: config.json nennt unter \"models\" keine Modelle.{}",
                pal.gray, pal.reset
            );
        }
        for m in &models {
            println!(
                "  {}{:<16}{} {}:{}",
                pal.cyan, m.name, pal.reset, m.provider, m.model
            );
        }
        if !models.is_empty() {
            println!("{}Wechseln: /model <name>{}", pal.gray, pal.reset);
        }
        return;
    };
    match agentkit::demo::switch_model(ctx.model, &models, name, ctx.reasoning_effort) {
        Ok(label) => println!("{}Modell:{} {label}", pal.bold, pal.reset),
        Err(e) => println!("{}{e}{}", pal.yellow, pal.reset),
    }
}

/// `/compact` — den Kontext sofort verdichten, statt auf das Token-Budget
/// (bzw. mit `--ctx` die Watermark) zu warten. Ein Hinweis lenkt die
/// Zusammenfassung: `/compact behalte die API-Details`.
fn handle_compact(rest: &[&str], agent: &mut Agent, pal: Pal) {
    let hint = rest.join(" ");
    // ctxmans Compaction kennt keinen Hinweis-Eingang. Das gehört gesagt —
    // sonst tippt man ihn und er verschwindet wortlos.
    if !hint.is_empty() && agent.context_managed() {
        println!(
            "{}Hinweis ohne Wirkung: mit --ctx verdichtet ctxman, dessen Compaction \
             nimmt keinen Hinweis entgegen.{}",
            pal.yellow, pal.reset
        );
    }
    // Über context_report, nicht memory.tokens(): mit ctxman ist `memory` nur
    // der Spiegel und bliebe unverändert — die Anzeige meldete dann stur
    // „vorher == nachher".
    let vorher = agentkit::context_report(agent).total;
    println!("{}Kompaktiere …{}", pal.gray, pal.reset);
    if agent.compact_now(Some(hint.as_str())) {
        let nachher = agentkit::context_report(agent).total;
        println!(
            "{}✓ Kontext kompaktiert{} (~{vorher} → ~{nachher} Tokens)",
            pal.green, pal.reset
        );
    } else {
        println!(
            "{}Nichts zu kompaktieren — der Verlauf ist noch kurz.{}",
            pal.gray, pal.reset
        );
    }
}

/// `/rewind` und `/fork` — im Gesprächsverlauf zurückgehen.
///
/// Ohne Argument listen beide die Züge auf. `/rewind <n>` verwirft Zug `n` und
/// alles danach, man steht also wieder davor und kann ihn anders stellen.
/// `/fork <n> [datei]` macht dasselbe, sichert den bisherigen Verlauf aber
/// vorher als Session-Datei — der alte Ast bleibt so erhalten.
fn handle_rewind(head: &str, rest: &[&str], agent: &mut Agent, ctx: &ReplCtx) {
    let pal = ctx.pal;
    let fork = head == "fork";

    let Some(arg) = rest.first() else {
        let starts = agent.memory.turn_starts();
        if starts.is_empty() {
            println!("{}(noch keine Züge im Verlauf){}", pal.gray, pal.reset);
            return;
        }
        println!("{}Züge{}", pal.bold, pal.reset);
        for (n, idx) in starts.iter().enumerate() {
            let text =
                agentkit::one_line(agentkit::memory::content(&agent.memory.messages[*idx]), 70);
            println!("  {}{:>3}{}  {text}", pal.cyan, n + 1, pal.reset);
        }
        println!("{}/{head} <n> geht vor Zug n zurück{}", pal.gray, pal.reset);
        return;
    };

    let Ok(turn) = arg.parse::<usize>() else {
        println!("{}Nutzung: /{head} [<zug-nummer>]{}", pal.yellow, pal.reset);
        return;
    };

    // Erst prüfen, dann schreiben: der Ast wird nur gesichert, wenn der Schnitt
    // danach auch wirklich gelingt — sonst bliebe eine Datei zu einem Rewind
    // liegen, der nie stattgefunden hat.
    let starts = agent.memory.turn_starts().len();
    if turn == 0 || turn > starts {
        println!(
            "{}Zug {turn} gibt es nicht — /{head} listet die Züge auf.{}",
            pal.yellow, pal.reset
        );
        return;
    }

    if fork {
        let path = match rest.get(1) {
            Some(p) => p.to_string(),
            None => agentkit::free_fork_path(turn),
        };
        if let Err(e) = agent.memory.save(&path) {
            println!(
                "{}Sichern fehlgeschlagen, nichts geändert: {e}{}",
                pal.red, pal.reset
            );
            return;
        }
        println!(
            "{}✓ Bisheriger Ast gesichert: {path}{}",
            pal.green, pal.reset
        );
    }

    match agent.rewind_to_turn(turn) {
        RewindOutcome::Done(removed) => {
            println!(
                "{}✓ Zurück vor Zug {turn}{} ({removed} Nachrichten verworfen, {} übrig)",
                pal.green,
                pal.reset,
                agent.memory.messages.len()
            );
            // Die gekürzte Fassung sofort in die Session schreiben, sonst
            // stünde beim nächsten Start wieder der alte Verlauf da.
            if let Some(path) = ctx.session {
                save_session(agent, path);
            }
        }
        // Oben schon abgefangen; hier nur der Vollständigkeit halber.
        RewindOutcome::NoSuchTurn => {
            println!("{}Rewind nicht ausgeführt.{}", pal.yellow, pal.reset)
        }
        RewindOutcome::ContextManaged => println!(
            "{}Der Verlauf ist gekürzt, der verwaltete Kontext ließ sich aber nicht neu \
             aufbauen. Sicherer Stand: /fork hat den alten Ast gesichert — sonst mit \
             --no-ctx neu starten.{}",
            pal.yellow, pal.reset
        ),
    }
}

/// `/mcp`: lists the MCP servers, switches one on or off for the agent, lists
/// or switches the tools of one, and retries servers that are not connected.
/// `/mcp` (list) · `/mcp on|off <name>` · `/mcp tools <name>` ·
/// `/mcp on|off <name> <tool>` · `/mcp retry [<name>]`.
fn handle_mcp(rest: &[&str], agent: &mut Agent, hub: &McpHub, mcp_base: &ToolRegistry, pal: Pal) {
    if hub.is_empty() {
        println!(
            "{}(no MCP servers: create a .mcp.json or use --mcp-config <file>){}",
            pal.gray, pal.reset
        );
        return;
    }
    match rest {
        [] => {
            println!("{}MCP servers:{}", pal.bold, pal.reset);
            for s in &hub.servers {
                let (mark, col) = if s.is_enabled() {
                    ("●", pal.green)
                } else if s.is_connected() {
                    ("○", pal.gray)
                } else {
                    ("✖", pal.red)
                };
                let info = match s.last_error() {
                    Some(e) => format!("not connected: {e}"),
                    None => agentkit::tool_count_label(s.active_tool_count(), s.tool_count()),
                };
                println!("  {}{}{} {} — {}", col, mark, pal.reset, s.name(), info);
            }
            println!(
                "{}  /mcp on <name>  ·  /mcp off <name>  ·  /mcp tools <name>  ·  \
                 /mcp on <name> <tool>  ·  /mcp off <name> <tool>  ·  /mcp retry [<name>]{}",
                pal.gray, pal.reset
            );
        }
        ["retry"] | ["retry", _] => {
            let name = rest.get(1).copied();
            match hub.retry(name) {
                Ok(results) if results.is_empty() => {
                    println!("{}All MCP servers are connected.{}", pal.gray, pal.reset)
                }
                Ok(results) => report_mcp_retries(&results, agent, hub, mcp_base, pal),
                Err(e) => println!("{}✖ {e}{}", pal.red, pal.reset),
            }
        }
        ["tools", name] => match hub.find(name) {
            None => println!("{}✖ unknown MCP server '{name}'{}", pal.red, pal.reset),
            Some(s) if !s.is_connected() => println!(
                "{}({name} is not connected, no tools available; /mcp retry {name} tries \
                 again){}",
                pal.gray, pal.reset
            ),
            Some(s) => {
                println!("{}Tools of '{name}':{}", pal.bold, pal.reset);
                for t in s.tool_names() {
                    let (mark, col) = if s.is_tool_enabled(t) {
                        ("●", pal.green)
                    } else {
                        ("○", pal.gray)
                    };
                    println!("  {}{}{} {}", col, mark, pal.reset, t);
                }
            }
        },
        [action, name]
            if matches!(
                action.to_lowercase().as_str(),
                "on" | "off" | "enable" | "disable"
            ) =>
        {
            let on = matches!(action.to_lowercase().as_str(), "on" | "enable");
            match hub.set_enabled(name, on) {
                Ok(_) => {
                    hub.rewire(agent, mcp_base);
                    let state = if on { "on" } else { "off" };
                    println!("{}✓ MCP '{name}' {state}.{}", pal.green, pal.reset);
                }
                Err(e) => println!("{}✖ {e}{}", pal.red, pal.reset),
            }
        }
        [action, name, tool]
            if matches!(
                action.to_lowercase().as_str(),
                "on" | "off" | "enable" | "disable"
            ) =>
        {
            let on = matches!(action.to_lowercase().as_str(), "on" | "enable");
            match hub.set_tool_enabled(name, tool, on) {
                Ok(()) => {
                    hub.rewire(agent, mcp_base);
                    let state = if on { "on" } else { "off" };
                    println!(
                        "{}✓ MCP tool '{name}/{tool}' {state}.{}",
                        pal.green, pal.reset
                    );
                }
                Err(e) => println!("{}✖ {e}{}", pal.red, pal.reset),
            }
        }
        _ => println!(
            "{}Usage: /mcp [on|off <name>] [tools <name>] [on|off <name> <tool>] \
             [retry [<name>]]{}",
            pal.yellow, pal.reset
        ),
    }
}

/// The MCP retry before a run ([`McpHub::retry_before_run`]), stoppable with
/// Ctrl-C like the run itself: the handshake cannot be interrupted and runs to
/// its end, but the task then does not start. `false` = cancelled.
fn repl_retry_before_run(agent: &mut Agent, ctx: &ReplCtx) -> bool {
    let cancel = agentkit::new_cancel();
    *CURRENT_CANCEL.lock().unwrap() = Some(cancel.clone());
    let retried = ctx.hub.retry_before_run();
    *CURRENT_CANCEL.lock().unwrap() = None;
    report_mcp_retries(&retried, agent, ctx.hub, ctx.mcp_base, ctx.pal);
    if !cancel.load(Ordering::Relaxed) {
        return true;
    }
    // As after a cancelled run: the next Ctrl-C at the prompt counts as the first.
    INT_COUNT.store(0, Ordering::SeqCst);
    println!("{}⏸ Task cancelled.{}", ctx.pal.yellow, ctx.pal.reset);
    false
}

/// Prints the results of MCP connect retries and rewires the agent when a
/// server connected, so its tools are there from the next run on.
fn report_mcp_retries(
    results: &[agentkit::McpRetry],
    agent: &mut Agent,
    hub: &McpHub,
    mcp_base: &ToolRegistry,
    pal: Pal,
) {
    if results.iter().any(agentkit::McpRetry::connected) {
        hub.rewire(agent, mcp_base);
    }
    for r in results {
        let (mark, col) = if r.connected() {
            ("✓", pal.green)
        } else {
            ("✖", pal.red)
        };
        println!("{col}{mark} {}{}", r.message(), pal.reset);
    }
}

/// Die Slash-Befehle des REPL: Name + Wirkung. Eine Liste statt eines
/// format!-Strings mit Dutzenden Positionsargumenten — ein neuer Befehl ist
/// eine Zeile, kein Abzählen von `{}`-Platzhaltern.
const COMMANDS: &[(&str, &str)] = &[
    ("/help", "diese Hilfe"),
    (
        "/graph",
        "Stand des Gedächtnisses; /graph list | show <ID> | doctor",
    ),
    ("/clear", "Bildschirm leeren"),
    (
        "/reset",
        "Unterhaltung vergessen (neues Kurzzeitgedächtnis)",
    ),
    ("/plan", "aktuelle Todo-Liste (update_plan) zeigen"),
    (
        "/mode",
        "Modus zeigen; /mode nachfragen | auto | plan wechselt (plan = erst planen, dann freigeben)",
    ),
    ("/tools", "registrierte Tools auflisten"),
    ("/skills", "verfügbare Skills auflisten"),
    (
        "/agents",
        "verfügbare Sub-Agent-Rollen (task-Tool) auflisten",
    ),
    (
        "/export",
        "Verlauf zeigen; /export <datei> [--json] schreibt ihn",
    ),
    (
        "/undo",
        "letzte Datei-Änderung zurücknehmen (/undo alle | liste)",
    ),
    (
        "/add-dir",
        "weiteres Arbeitsverzeichnis freigeben (/add-dir <pfad>; ohne Pfad: Liste)",
    ),
    (
        "/workspace",
        "Arbeitsbereich zeigen; save [NAME] speichert ihn (laden: --ws NAME), list zeigt alle",
    ),
    ("/init", "Projekt-Instruktionen (AGENTS.md) anlegen"),
    (
        "/model",
        "das aktive Modell und die Auswahl aus config.json zeigen; /model <name> wechselt",
    ),
    (
        "/permissions",
        "Freigabe-Regeln zeigen; reset setzt sie zurück, allow <programm> trägt eine dauerhafte Freigabe in config.json ein",
    ),
    ("/context", "Kontext-Belegung zeigen (auch /ctx)"),
    (
        "/context alles",
        "die Nachrichten selbst; /context <n> eine davon vollständig",
    ),
    (
        "/compact",
        "Kontext jetzt verdichten; /compact <hinweis> lenkt die Zusammenfassung",
    ),
    (
        "/sessions",
        "gespeicherte Sitzungen dieses Projekts auflisten",
    ),
    (
        "/rewind",
        "Züge auflisten; /rewind <n> geht vor Zug n zurück",
    ),
    (
        "/fork",
        "wie /rewind, sichert den bisherigen Ast vorher als Datei",
    ),
    (
        "/mcp",
        "list or switch MCP servers (/mcp on|off <name>); list the tools of one \
         (/mcp tools <name>) or switch one (/mcp on|off <name> <tool>); connect a \
         server that failed again (/mcp retry [<name>])",
    ),
    ("/exit", "beenden (auch /quit, Ctrl-D)"),
];

fn help_text(p: Pal, custom: &[agentkit::PromptCommand]) -> String {
    let width = COMMANDS.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    let mut out = format!("{}Befehle{}\n", p.bold, p.reset);
    for (cmd, what) in COMMANDS {
        out.push_str(&format!("  {}{cmd:<width$}{}  {what}\n", p.cyan, p.reset));
    }
    if !custom.is_empty() {
        out.push_str(&format!(
            "\n{}Custom commands{} (send their prompt; /NAME args)\n",
            p.bold, p.reset
        ));
    }
    for cmd in custom {
        let name = format!("/{}", cmd.name);
        out.push_str(&format!(
            "  {}{name:<width$}{}  {}\n",
            p.cyan, p.reset, cmd.help
        ));
    }
    out.push_str(
        "\nSonst: einfach eine Aufgabe eintippen. Ctrl-C bricht die laufende Aufgabe ab.\n\
         Tab vervollständigt Befehle (/se\u{2192}/sessions) und Dateien nach @ (@src/m\u{2192}…).\n\
         Editor: \u{2191}/\u{2193} History, Ctrl-R Suche, Ctrl-A/E/W/U wie readline; mehrzeilig\n\
         mit `\\` am Zeilenende oder in einem offenen ```-Block (History-Datei:\n\
         `history` im Konfigurationsverzeichnis, siehe `agentkit config path`).",
    );
    out
}

pub(super) fn banner(args: &Args, p: Pal) -> String {
    let ws = std::path::Path::new(&args.workspace)
        .canonicalize()
        .map(|x| x.display().to_string())
        .unwrap_or_else(|_| args.workspace.clone());
    let strat = match args.strategy {
        Strategy::React => "react",
        Strategy::Plan => "plan",
        Strategy::Plain => "plain",
    };
    format!(
        "{}== agentkit =={}  — ein LLM in einer Schleife mit Tools\n\
         {}Workspace:{} {}\n{}Strategie:{} {}\n\
         {}/help{} für Befehle, {}/exit{} zum Beenden",
        p.cyan,
        p.reset,
        p.gray,
        p.reset,
        abbrev(&ws, 60),
        p.gray,
        p.reset,
        strat,
        p.gray,
        p.reset,
        p.gray,
        p.reset
    )
}

/// `/graph` im REPL — siehe [`agentkit_app::graph_slash`].
#[cfg(feature = "graph")]
fn graph_slash(graph_dir: Option<&str>, rest: &[&str]) -> String {
    agentkit_app::graph_slash(graph_dir, rest)
}

#[cfg(not(feature = "graph"))]
fn graph_slash(_graph_dir: Option<&str>, _rest: &[&str]) -> String {
    "Dieses Build enthält den Wissensgraphen nicht (ohne Feature `graph` gebaut).".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Legt einen kleinen Workspace an und gibt seinen Pfad zurück.
    fn tmp_ws(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit_comp_{}_{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("README.md"), "x").unwrap();
        std::fs::write(dir.join("src/main.rs"), "x").unwrap();
        std::fs::write(dir.join("src/lib.rs"), "x").unwrap();
        std::fs::write(dir.join(".versteckt"), "x").unwrap();
        dir
    }

    /// The history on the terminal is filtered; the exported file is not.
    #[test]
    fn history_display_carries_no_control_characters() {
        let text = "a\x1b[2Jb\x1b]0;title\x07c";
        let mut agent =
            Agent::builder(std::sync::Arc::new(agentkit::testing::FakeLlm::new(vec![]))).build();
        agent.memory.add_user(text);
        let pal = Pal::plain();

        crate::terminal::take_captured();
        handle_export(&[], &agent, pal);
        handle_context(&agent, &["alles"], pal);
        let shown = crate::terminal::take_captured();
        assert_eq!(shown.matches("a [2Jb ]0;title c").count(), 2, "{shown:?}");
        assert_eq!(shown, agentkit::printable_text(&shown));

        let file = tmp_ws("export_original").join("history.md");
        handle_export(&[file.to_str().unwrap()], &agent, pal);
        assert!(std::fs::read_to_string(&file).unwrap().contains(text));
        std::fs::remove_dir_all(file.parent().unwrap()).ok();
    }

    #[test]
    fn completion_schlaegt_slash_befehle_vor() {
        let ws = tmp_ws("slash");
        let (start, treffer) = complete_at("/se", 3, &ws);
        assert_eq!(start, 0);
        assert_eq!(treffer, vec!["/sessions ".to_string()]);

        // Mehrere Treffer bei gemeinsamem Präfix.
        let (_, treffer) = complete_at("/", 1, &ws);
        assert!(treffer.len() > 5, "{treffer:?}");
        assert!(treffer.contains(&"/help ".to_string()));

        // Nach dem ersten Leerzeichen sind es Argumente, kein Befehl mehr.
        assert_eq!(complete_at("/rewind 2", 9, &ws).1, Vec::<String>::new());
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn completion_schlaegt_workspace_pfade_vor() {
        let ws = tmp_ws("pfad");
        // Verzeichnisse bekommen ein `/`, damit man weitertabben kann.
        let (start, treffer) = complete_at("lies @sr", 8, &ws);
        assert_eq!(start, 6, "ersetzt wird ab hinter dem @");
        assert_eq!(treffer, vec!["src/".to_string()]);

        // Eine Ebene tiefer, Präfix greift.
        let (start, treffer) = complete_at("lies @src/m", 11, &ws);
        assert_eq!(start, 6);
        assert_eq!(treffer, vec!["src/main.rs".to_string()]);

        // Versteckte Dateien nur auf ausdrücklichen Wunsch.
        assert!(!complete_at("@", 1, &ws)
            .1
            .contains(&".versteckt".to_string()));
        assert!(complete_at("@.", 2, &ws)
            .1
            .contains(&".versteckt".to_string()));

        // Unbekanntes Verzeichnis -> keine Vorschläge, kein Panik.
        assert!(complete_at("@gibtsnicht/x", 13, &ws).1.is_empty());
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn completion_bleibt_bei_normalem_text_stumm() {
        let ws = tmp_ws("stumm");
        assert!(complete_at("erklär mir den code", 19, &ws).1.is_empty());
        // `@` mit Leerzeichen dahinter ist keine Pfadangabe mehr.
        assert!(complete_at("mail@ firma", 11, &ws).1.is_empty());
        std::fs::remove_dir_all(&ws).ok();
    }

    #[test]
    fn input_incomplete_erkennt_fence_und_backslash() {
        assert!(input_incomplete("zeig mir ```rust"));
        assert!(input_incomplete("weiter geht's \\"));
        assert!(!input_incomplete("```rust\nfn main() {}\n```"));
        assert!(!input_incomplete("normale eingabe"));
        assert!(!input_incomplete(""));
    }

    fn prompt_cmd(name: &str) -> agentkit::PromptCommand {
        agentkit::PromptCommand {
            name: name.to_string(),
            help: format!("custom {name}"),
            template: "x".to_string(),
            ignored_settings: Vec::new(),
        }
    }

    #[test]
    fn builtins_and_aliases_shadow_custom_commands() {
        for name in [
            "help", "exit", "quit", "q", "ctx", "perms", "context", "graph", "fork",
        ] {
            assert!(is_builtin(name), "{name}");
        }
        assert!(!is_builtin("review"));
        assert!(
            !is_builtin("alles"),
            "an argument of /context alles is no command"
        );
        let kept =
            drop_shadowed_commands(vec![prompt_cmd("undo"), prompt_cmd("review")], Pal::plain());
        assert_eq!(kept, vec![prompt_cmd("review")]);
    }

    #[test]
    fn completion_and_help_include_custom_commands() {
        let ws = tmp_ws("custom");
        let custom = vec!["/review".to_string(), "/rename".to_string()];
        let (start, found) = complete_with("/re", 3, &ws, &custom);
        assert_eq!(start, 0);
        assert!(found.contains(&"/reset ".to_string()), "{found:?}");
        assert!(found.contains(&"/review ".to_string()), "{found:?}");
        assert!(found.contains(&"/rename ".to_string()), "{found:?}");
        assert_eq!(complete_with("/revi", 5, &ws, &custom).1, vec!["/review "]);
        std::fs::remove_dir_all(&ws).ok();

        let help = help_text(Pal::plain(), &[prompt_cmd("review")]);
        assert!(help.contains("Custom commands"), "{help}");
        assert!(
            help.contains("/review") && help.contains("custom review"),
            "{help}"
        );
        assert!(!help_text(Pal::plain(), &[]).contains("Custom commands"));
    }

    #[test]
    fn a_custom_command_line_becomes_its_prompt() {
        let mut review = prompt_cmd("review");
        review.template = "Review $ARGUMENTS.".to_string();
        review.ignored_settings = vec!["model".to_string()];
        let commands = vec![review];
        let (prompt, notice) = expand_prompt_command("/review src/a.rs", &commands).unwrap();
        assert_eq!(prompt, "Review src/a.rs.");
        assert!(notice.unwrap().contains("settings (model)"));
        assert!(expand_prompt_command("/help", &commands).is_none());
        assert!(expand_prompt_command("/reviewer", &commands).is_none());
    }

    /// Records what the history file holds when the model is called.
    struct HistoryProbe {
        inner: agentkit::testing::FakeLlm,
        history: PathBuf,
        seen: Mutex<Vec<String>>,
    }

    impl agentkit::Llm for HistoryProbe {
        fn complete(
            &self,
            messages: &[serde_json::Value],
            tools: Option<&[serde_json::Value]>,
        ) -> Result<agentkit::Message, String> {
            self.inner.complete(messages, tools)
        }

        fn stream(
            &self,
            messages: &[serde_json::Value],
            tools: Option<&[serde_json::Value]>,
        ) -> Result<agentkit::llm::ChunkStream, String> {
            let stored = std::fs::read_to_string(&self.history).unwrap_or_default();
            self.seen.lock().unwrap().push(stored);
            self.inner.stream(messages, tools)
        }
    }

    /// Hook check, then the history file, then the model. A rejected prompt
    /// reaches neither, and the hook runs once per prompt.
    #[test]
    fn a_prompt_is_stored_after_the_hook_and_before_the_model() {
        let ws = tmp_ws("history_order");
        let history = ws.join("history");
        let probe = std::sync::Arc::new(HistoryProbe {
            inner: agentkit::testing::FakeLlm::new(vec![vec![agentkit::Chunk::text("done")]]),
            history: history.clone(),
            seen: Mutex::new(Vec::new()),
        });
        let mut agent = Agent::builder(probe.clone()).build();
        let hook = if cfg!(windows) {
            "Add-Content hook.txt $env:AGENTKIT_PROMPT; \
             if ($env:AGENTKIT_PROMPT -eq 'secret') { exit 2 }"
        } else {
            "echo \"$AGENTKIT_PROMPT\" >> hook.txt; [ \"$AGENTKIT_PROMPT\" != secret ] || exit 2"
        };
        let hooks = serde_json::json!({"user_prompt": [{"command": hook}]}).to_string();
        agent.hooks = Some(agentkit::WorkspaceHooks::new(
            std::sync::Arc::new(agentkit::Hooks::from_json(&hooks).unwrap()),
            &ws,
        ));
        let mut renderer = Renderer {
            show_steps: false,
            quiet: true,
            streaming: false,
            pal: Pal::plain(),
            to_stderr: true,
            md: None,
            spinner: false,
            stream_json: false,
        };
        let model = agentkit::SwitchLlm::new(probe.clone(), "probe");
        let (plan, hub, mcp_base) = (Plan::new(), McpHub::default(), ToolRegistry::new());
        let perms = Mutex::new(Permissions::default());
        let ctx = ReplCtx {
            plan: &plan,
            skills: None,
            roles: &[],
            hub: &hub,
            mcp_base: &mcp_base,
            pal: Pal::plain(),
            session: None,
            workspace: ws.to_str().unwrap(),
            model: &model,
            reasoning_effort: None,
            notify: false,
            perms: &perms,
            coding: None,
            trace: None,
            run_strategy: RunStrategy::default(),
            plan_mode: std::cell::Cell::new(false),
            pending_plan: std::cell::RefCell::new(None),
            token_limit: None,
            graph_dir: None,
            ws_name: std::cell::RefCell::new(None),
            prompt_commands: &[],
        };
        let store = Arc::new(HistoryFile::new(history.clone()));
        let mut enter =
            |line: &'static str| submit_line(line, &mut agent, &mut renderer, &ctx, Some(&store));

        assert!(matches!(enter("secret"), Dispatch::Rejected));
        assert!(!history.exists(), "a rejected prompt is not stored");

        assert!(matches!(enter("hello"), Dispatch::Remember));
        assert!(matches!(enter("/mode"), Dispatch::Remember));
        let seen = probe.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].lines().any(|l| l == "hello"), "{seen:?}");
        let checked = std::fs::read_to_string(ws.join("hook.txt")).unwrap();
        assert_eq!(checked.lines().collect::<Vec<_>>(), ["secret", "hello"]);
        let stored = std::fs::read_to_string(&history).unwrap();
        let entries: Vec<_> = stored.lines().skip(1).collect();
        assert_eq!(entries, ["hello", "/mode"], "{stored}");
        std::fs::remove_dir_all(&ws).ok();
    }

    /// Existing entries stay byte for byte, the line editor reads back what was
    /// written, and an entry whose write failed goes out with the next one.
    #[test]
    fn history_file_only_grows_and_retries_failed_writes() {
        use rustyline::history::{FileHistory, History};
        let ws = tmp_ws("history_file");
        let path = ws.join("sub/history");
        let file = HistoryFile::new(path.clone());
        file.store("lost?".into());
        assert!(!path.exists(), "the directory does not exist yet");

        std::fs::create_dir(ws.join("sub")).unwrap();
        // More entries than the editor keeps, the last line cut off.
        let mut old = String::from("#V2\n");
        for i in 0..150 {
            old.push_str(&format!("old {i}\n"));
        }
        old.push_str("cut");
        std::fs::write(&path, &old).unwrap();
        file.store("C:\\new \\\nline".into());
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(stored.starts_with(&old), "{stored}");

        let mut editor = FileHistory::new();
        editor.load(&path).unwrap();
        let last: Vec<_> = editor.iter().rev().take(3).collect();
        assert_eq!(last, ["C:\\new \\\nline", "lost?", "cut"]);
        std::fs::remove_dir_all(&ws).ok();
    }
}
