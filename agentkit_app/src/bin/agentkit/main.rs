//! agentkit — die installierbare Kommandozeilen-/TUI-Anwendung (Claude-Code-Stil),
//! zugleich ein pipe-tauglicher Unix-Filter.
//!
//! Derselbe Agent-Loop wie sonst, mit einer Konsolen-Oberfläche drumherum:
//!
//! ```bash
//! agentkit "Was ist 17 + 25?"        # One-shot: Auftrag ausführen, Antwort streamen
//! cat daten.json | agentkit -p "Fasse zusammen" | jq .   # stdin = Kontext, stdout = Resultat
//! agentkit --format json "…"          # strukturierter Output (Validierung + Retries)
//! agentkit --dry-run "…"              # zerstörerische Schreibvorgänge blockieren
//! agentkit                            # interaktive Session (REPL)
//! agentkit --tui                      # interaktives Terminal-UI (nur mit Feature `tui`)
//! ```
//!
//! Unix-I/O-Adapter (hexagonale Architektur): **stdin** trägt gepipten Kontext (wird
//! an die Query angehängt); **stdout** trägt — sobald die Ausgabe gepipt wird, im
//! JSON- oder `--print`-Modus — *nur* das finale, bereinigte Resultat; **stderr**
//! trägt Status, Tool-Spur, ReAct-Gedanken und Fehler. Exit-Codes: `0` Erfolg ·
//! `1` Laufzeitfehler · `2` API/Netz · `3` Kontext/Prompt · `4` Format.
//!
//! Mit echtem LLM (Azure/OpenAI) ist es der volle Coding-Agent — Sandbox-Tools
//! (inkl. glob/grep), Skills, Plan und das `task`-Tool für Sub-Agenten. Ohne API-Key
//! läuft ein netzfreier Demo-Modus mit kleinem Werkzeugkasten.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use agentkit::coding::CodingTools;
use agentkit::{
    load_dotenv, load_user_config, read_stdin_context, run_strategy_from_str, Agent, AgentRole,
    ExitCode, McpHub, Plan, RewindOutcome, RunStrategy, Skills, Strategy, ToolRegistry, Usage,
};
use agentkit_app::packages::Kind;

#[cfg(all(feature = "tui", feature = "graph"))]
use std::sync::Arc;

mod args;
mod aufbau;
mod ausfuehren;
mod completions;
mod freigabe;
mod hilfe;
mod pipe;
mod render;
mod server;
mod sitzung;
mod start;
mod verben;

use args::{meta_option_pos, Args};
use aufbau::{
    apply_hooks_flag, apply_model_override, build_agent, build_mcp_hub, graph_active,
    graph_session_end, ist_headless, provider_luecke, resolve_graph, Built,
};
use ausfuehren::{build_dummy, open_trace, run_task, TokenBudget, TraceSink};
use completions::emit_completions;
use freigabe::{handle_permissions, Permissions};
use hilfe::{cli_help_kurz, cli_help_text};
use pipe::{check_pipe_flags, flush_usage_file, run_each, run_oneshot, run_patch, start_watchdog};
use render::{abbrev, notify, MarkdownStream, Renderer, NOTIFY_AFTER};
use server::{run_acp, run_mcp_serve};
use sitzung::{chosen_session, load_session, print_sessions, resolve_session, save_session};
use verben::{
    emit_pdf_text, resolve_command, run_config_cmd, run_graph_cmd, run_packages_cmd,
    run_upgrade_cmd, run_viz_cmd, run_work_cmd, run_workspace_cmd,
};

#[cfg(all(feature = "tui", feature = "ctxman"))]
use aufbau::{ctx_ziel, CtxZiel};

#[cfg(feature = "tui")]
use aufbau::{frontend_tools, helper_ctx_budget, with_installed};

const VERSION: &str = env!("CARGO_PKG_VERSION");

// --- Globaler Ctrl-C-Zustand: der Handler setzt den Stop-Knopf des laufenden Tasks.
static INT_COUNT: AtomicUsize = AtomicUsize::new(0);
static CURRENT_CANCEL: Mutex<Option<agentkit::Cancel>> = Mutex::new(None);
/// `--timeout` ist abgelaufen — setzt der Wächter-Thread, der Exit-Code wird dann 124.
static TIMED_OUT: AtomicBool = AtomicBool::new(false);
/// Gemessener Verbrauch aller Läufe dieses Prozesses (Haupt-Agent, Sub-Agenten,
/// Wiederholungen, `--each`-Zeilen) — Grundlage für `--usage-file`.
static RUN_USAGE: Mutex<Usage> = Mutex::new(Usage {
    input_tokens: 0,
    output_tokens: 0,
    cached_input_tokens: 0,
});
/// `--usage-file`: Zielpfad, gesetzt vor dem ersten Modell-Call. Auch der
/// Timeout-Wächter schreibt die Datei, bevor er den Prozess hart beendet.
static USAGE_FILE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// Das tatsächlich gebaute Modell (aus Flag, Umgebung, `.env` oder Config),
/// wie es die Modell-Meldung zeigt — für `model` in `--usage-file`.
static BUILT_MODEL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
/// `-o DATEI`: wohin das Resultat geht (`None` = stdout). Die Datei wird erst
/// beim ersten Schreiben angelegt — ein gescheiterter Lauf lässt eine
/// vorhandene Datei unangetastet, wie `sort -o`.
static OUTPUT: Mutex<Option<OutputFile>> = Mutex::new(None);

struct OutputFile {
    path: String,
    file: Option<std::fs::File>,
}

fn main() -> std::io::Result<()> {
    // Sauberer Unix-Filter: bei `… | head` soll SIGPIPE den Prozess beenden statt eines
    // Broken-Pipe-Panics (Rust setzt SIGPIPE beim Start auf SIG_IGN). No-op außer Unix.
    reset_sigpipe();

    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    // Eigener Befehl: als Symlink (`summarize` → agentkit) oder `agentkit run NAME`.
    // Vor allem anderen, weil `run NAME` die ersten beiden Tokens verbraucht.
    let command = match resolve_command(&mut argv) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[ERROR] {e}");
            std::process::exit(ExitCode::ContextError.code());
        }
    };
    // Nur als OPTION: hinter `--` oder als Wert einer anderen Option ist
    // `--upgrade` Auftragstext, kein Selbst-Update.
    let has = |flag: &str| meta_option_pos(&argv, flag).is_some();

    // `agentkit completions <shell>` — Shell-Vervollständigungen ausgeben (bash/zsh/fish/
    // PowerShell). Muss VOR dem normalen Parsen laufen (eigenes Verb, kein Auftrag).
    if argv.first().map(String::as_str) == Some("completions") {
        return emit_completions(argv.get(1).map(String::as_str));
    }

    // `agentkit read-pdf <datei>` — deterministische, tokenfreie PDF-Textextraktion auf
    // stdout (komponierbar: `agentkit read-pdf x.pdf > text.txt`). Nur mit Feature `pdf`.
    if argv.first().map(String::as_str) == Some("read-pdf") {
        return emit_pdf_text(argv.get(1).map(String::as_str));
    }

    // `work` und `viz` haben ihre EIGENE Hilfe (im jeweiligen Verb-Dispatch) —
    // der globale Scan hier würde sonst `agentkit work --help` abfangen, BEVOR
    // der Verb-Dispatch weiter unten überhaupt läuft.
    let eigenes_help_verb = matches!(
        argv.first().map(String::as_str),
        Some("work") | Some("viz") | Some("graph") | Some("skills") | Some("plugins")
    );
    if !eigenes_help_verb {
        if let Some(pos) = meta_option_pos(&argv, "-h").or(meta_option_pos(&argv, "--help")) {
            // Zweistufig: ohne Zusatz die Alltags-Optionen, mit `all` alles.
            // Die vollständige Liste hat über 70 Einträge — als erste Antwort
            // auf `--help` verdeckt sie die fünfzehn, die man täglich braucht.
            if argv.get(pos + 1).map(String::as_str) == Some("all") {
                println!("{}", cli_help_text());
            } else {
                println!("{}", cli_help_kurz());
            }
            return Ok(());
        }
    }
    if has("-V") || has("--version") {
        println!("agentkit {VERSION}");
        return Ok(());
    }

    // `agentkit --upgrade [VERSION]` — Selbst-Update der installierten Binary.
    // Wie `-V`/`--version` ein reines Prozess-Kommando, kein Auftrag an das
    // Modell — muss also ebenfalls VOR `Args::parse` laufen. Das optionale
    // Versions-Argument ist nur das UNMITTELBAR folgende Token, wenn es nicht
    // mit `-` beginnt (sonst wäre `agentkit --upgrade --dry-run` mehrdeutig).
    if let Some(pos) = meta_option_pos(&argv, "--upgrade") {
        let gewuenscht = argv
            .get(pos + 1)
            .filter(|a| !a.starts_with('-'))
            .map(String::as_str);
        return run_upgrade_cmd(gewuenscht);
    }

    // Konfigurationsquellen, absteigende Priorität: echte Umgebung > `.env` im
    // Arbeitsverzeichnis > `~/.agentkit/config.json`. Beide Lader setzen nur, was noch
    // nicht gesetzt ist — die Reihenfolge hier *ist* die Rangfolge. Muss vor
    // `Args::parse` laufen, weil der Provider-Default aus der Umgebung kommt.
    load_dotenv();
    load_user_config();

    // `agentkit config [path|init|show|trust]` — die Benutzer-Config anlegen/prüfen. Eigenes
    // Verb, kein Auftrag; braucht die geladene Umgebung (daher nach den Ladern).
    if argv.first().map(String::as_str) == Some("config") {
        return run_config_cmd(argv.get(1).map(String::as_str));
    }

    // `agentkit work <unterkommando>` — die persistente Arbeits-Runtime
    // (agentkit-work, Feature `work`). Eigenes Verb, kein Auftrag; braucht die
    // geladene Umgebung wie `config` (Provider-Default), und muss VOR
    // `Args::parse` laufen, weil die Work-CLI eine eigene, unabhängige
    // Argument-Grammatik hat (siehe `agentkit_work::cli`) statt der von `Args`.
    if argv.first().map(String::as_str) == Some("work") {
        return run_work_cmd(&argv[1..]);
    }

    // `agentkit viz` — der Betrachter für den `--trace`-Ereignisstrom
    // (agentkit-viz, Feature `viz`). Wie `work` ein eigenes Verb mit eigener
    // Argument-Grammatik, also vor `Args::parse`.
    if argv.first().map(String::as_str) == Some("viz") {
        return run_viz_cmd(&argv[1..]);
    }

    // `agentkit workspace …` — die gespeicherten Workspaces verwalten. Eigenes
    // Verb wie `config`, kein Auftrag.
    if argv.first().map(String::as_str) == Some("workspace") {
        return run_workspace_cmd(&argv[1..]);
    }

    // `agentkit skills …` / `agentkit plugins …` — installierbare Skills und
    // Plugins (`agentkit_app::packages`). Eigene Verben, kein Auftrag.
    match argv.first().map(String::as_str) {
        Some("skills") => return run_packages_cmd(Kind::Skills, &argv[1..]),
        Some("plugins") => return run_packages_cmd(Kind::Plugins, &argv[1..]),
        _ => {}
    }

    // `agentkit graph …` — der Zugang des Menschen zum Wissensgraphen
    // (agentkit-graph, Feature `graph`). Dieselbe Machart wie `work` und `viz`.
    if argv.first().map(String::as_str) == Some("graph") {
        return run_graph_cmd(&argv[1..]);
    }

    // `agentkit mcp-serve` / `agentkit acp` — agentkit als Server für andere
    // Agenten bzw. Editoren. Eigene Verben, aber mit der gewohnten
    // Options-Grammatik (Workspace, Provider, Graph, …) — daher nach den
    // Konfigurations-Ladern und mit `Args::parse` auf dem Rest.
    if argv.first().map(String::as_str) == Some("mcp-serve") {
        return run_mcp_serve(&argv[1..], command.as_ref());
    }
    if argv.first().map(String::as_str) == Some("acp") {
        return run_acp(&argv[1..], command.as_ref());
    }

    let mut args = start::args_aus_argv(&argv, command.as_ref());
    // `-q` als Erstes: ab hier soll keine Zeile mehr auf stderr landen.
    if args.quiet {
        silence_stderr();
    }
    // Die Vertrauensfrage zu einem fremden Projekt-Graphen stellt nur, wer
    // einen Menschen vor sich hat und dessen stdin nicht als Eingabe braucht.
    let graph_fragbar = !args.quiet
        && !args.print_mode
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal();
    resolve_graph(&mut args, graph_fragbar);
    apply_hooks_flag(&args);
    if let Some(path) = args.output.clone() {
        *OUTPUT.lock().unwrap() = Some(OutputFile { path, file: None });
    }

    // Farben: nur, wenn ein Terminal vorliegt und nicht --no-color (auf Windows VT aktivieren).
    // `NO_COLOR` (https://no-color.org/) schaltet Farben unabhängig vom Terminal ab.
    let color = !args.no_color
        && std::env::var_os("NO_COLOR").is_none()
        && std::io::stdout().is_terminal()
        && enable_vt();
    let pal = if color { Pal::color() } else { Pal::plain() };

    // One-shot (`-p`) hat keinen Verlauf zum Fortsetzen — ein still ignoriertes
    // Flag wäre schlimmer als eine Absage.
    if (args.continue_last || args.resume) && args.print_mode {
        eprintln!("[WARN] --continue/--resume wirken nur interaktiv — hier ignoriert.");
    }

    if args.tui {
        // Auswahl VOR ratatui::init(), solange das Terminal noch normal ist:
        // `--resume` druckt eine Liste und liest eine Zahl. Bewusst nur die
        // *gewählte* Datei — das TUI legt ohne Flag keine Sitzung an.
        if args.session.is_none() && std::io::stdin().is_terminal() {
            args.session = chosen_session(&args, pal);
            if args.session.is_none() && (args.continue_last || args.resume) {
                eprintln!("» Keine frühere Sitzung gefunden — starte ohne Verlauf.");
            }
        }
        // Das TUI behandelt Ctrl-C selbst als Taste (Raw-Mode); der REPL-Handler unten
        // würde dort nur bei einem externen SIGINT feuern und den Prozess beenden, OHNE
        // das Terminal wiederherzustellen. Stattdessen: wiederherstellen, dann Exit 130.
        #[cfg(feature = "tui")]
        let _ = ctrlc::set_handler(|| {
            agentkit::tui::restore_terminal();
            std::process::exit(130);
        });
        return launch_tui(&args);
    }

    // Stop-Knopf: Ctrl-C bricht die laufende Aufgabe kooperativ ab (zweimal = beenden).
    install_ctrlc_handler();

    // Trace-Sink: schreibt den kompletten Ereignisstrom als NDJSON mit. Wird
    // EINMAL für den ganzen Prozess angelegt (One-shot wie REPL), damit ein
    // Betrachter alle Züge einer Sitzung in einer Datei findet.
    let trace = args.trace.as_deref().and_then(open_trace);

    // One-shot-/Pipe-Pfad: gepipter stdin wird als Kontext an die Query gehängt.
    // Ausnahme: `--repl` erzwingt die interaktive Session und liest Kommandos (und
    // Folge-Antworten auf Rückfragen des Agenten) von stdin — auch wenn es kein
    // Terminal ist (scriptbar).
    let stdin_is_tty = std::io::stdin().is_terminal();
    let stdin_ctx = if stdin_is_tty || args.repl {
        None
    } else {
        read_stdin_context()?
    };
    let have_task = !args.prompt.trim().is_empty() || stdin_ctx.is_some() || !args.files.is_empty();
    if !args.repl && (have_task || args.print_mode || args.each) {
        if let Err(e) = check_pipe_flags(&args) {
            eprintln!("[ERROR] {e}");
            std::process::exit(ExitCode::ContextError.code());
        }
        // Vor dem Lückentest: `--model` liefert z. B. das Azure-Deployment.
        apply_model_override(&args);
        let luecke = (!args.demo)
            .then(|| provider_luecke(&args.provider))
            .flatten();
        if let Some(grund) = luecke {
            if ist_headless(&args, stdin_is_tty, std::io::stdout().is_terminal()) {
                eprintln!(
                    "[ERROR] Anbieter »{}« ist nicht eingerichtet: {grund}.\n        \
                     Einrichten: agentkit config init — oder ausdrücklich --demo für den \
                     Demo-Modus.",
                    args.provider
                );
                std::process::exit(ExitCode::ContextError.code());
            }
        }
        if let Some(path) = args.usage_file.as_deref() {
            // Eine Datei eines früheren Laufs darf nicht als dieser gelten:
            // endet dieser Lauf, bevor er schreibt, fehlt die Datei lieber.
            let _ = std::fs::remove_file(path);
            let _ = USAGE_FILE.set(path.to_string());
        }
        start_watchdog(args.timeout);
        let code = if args.each {
            run_each(&args, pal, stdin_ctx, trace.as_ref())
        } else if args.patch {
            run_patch(&args, pal, stdin_ctx, trace.as_ref())
        } else {
            run_oneshot(&args, pal, stdin_ctx, trace.as_ref())
        };
        // Ein abgelaufenes `--timeout` gewinnt: der Lauf endete deshalb, egal
        // wie der abgebrochene Auftrag sich selbst eingeordnet hat.
        let code = if TIMED_OUT.load(Ordering::SeqCst) {
            ExitCode::Timeout
        } else {
            code
        };
        flush_usage_file();
        std::process::exit(code.code());
    }

    // Ohne Auftrag und ohne Terminal (leere Pipe) gibt es nichts zu tun -> Exit 3
    // (der REPL braucht ein interaktives stdin, außer bei erzwungenem --repl).
    if !stdin_is_tty && !args.repl {
        eprintln!("[ERROR] Kein Prompt übergeben und stdin lieferte keine Daten.");
        std::process::exit(ExitCode::ContextError.code());
    }

    // Sitzung JETZT festlegen — vor build_agent: `graph_run_id` bindet den
    // Graph-Arbeitsstand an `args.session`, und ein `--continue`-Lauf soll
    // seinen Stand wiederfinden. Genau EIN Feld trägt die Antwort.
    args.session = resolve_session(&args, pal, stdin_is_tty);

    // Interaktive Session (stdin ist ein Terminal, kein Auftrag). MCP interaktiv:
    // alle Server vorverbinden (connect_all), damit `/mcp on …` ohne Reconnect greift.
    let hub = build_mcp_hub(&args, true);
    let Built {
        mut agent,
        plan,
        skills,
        roles,
        hub,
        mcp_base,
        model,
        perms,
        coding,
        ..
    } = build_agent(&args, pal, hub, None);
    let mut renderer = Renderer {
        show_steps: args.steps,
        quiet: false,
        streaming: false,
        pal,
        to_stderr: false,
        // `color` ist nur wahr, wenn stdout ein Terminal ist und Farben
        // erlaubt sind — genau die Bedingung, unter der ANSI-Auszeichnung
        // Sinn ergibt.
        md: color.then(|| MarkdownStream::new(pal)),
        spinner: true,
        stream_json: false,
    };
    println!("{}", banner(&args, pal));
    if let Some(path) = args.session.as_deref() {
        load_session(&mut agent, path);
    }
    let ctx = ReplCtx {
        plan: &plan,
        skills: skills.as_ref(),
        roles: &roles,
        hub: &hub,
        mcp_base: &mcp_base,
        pal,
        session: args.session.as_deref(),
        workspace: &args.workspace,
        model: &model,
        reasoning_effort: args.reasoning_effort.as_deref(),
        notify: args.notify,
        perms: &perms,
        coding: coding.as_ref(),
        trace: trace.as_ref(),
        // `--mode plan` (bzw. `-s planning`) heißt im REPL: im Modus PLAN
        // starten; die Strategie bleibt die der Umsetzung.
        run_strategy: if matches!(args.run_strategy, RunStrategy::Planning(_)) {
            RunStrategy::default()
        } else {
            args.run_strategy
        },
        plan_mode: std::cell::Cell::new(matches!(args.run_strategy, RunStrategy::Planning(_))),
        pending_plan: std::cell::RefCell::new(None),
        token_limit: args.token_limit,
        graph_dir: args.graph.as_deref().filter(|_| graph_active(&args)),
        ws_name: std::cell::RefCell::new(args.ws_name.clone()),
    };
    // `stdin_is_tty` kommt von oben: die Entscheidung „Skript oder Mensch"
    // gehört zum stdin-Kontrakt und wird nur EINMAL getroffen.
    repl(&mut agent, &mut renderer, &ctx, stdin_is_tty);
    graph_session_end(&args, pal, &agent);
    Ok(())
}

/// Richtet den Stop-Knopf ein: Ctrl-C bricht die laufende Aufgabe kooperativ ab
/// (zweimal = Prozess sofort beenden, Exit 130). Zwei Aufrufstellen teilen sich
/// diese Closure — der REPL-/One-shot-Pfad in `main` und `run_work_cmd` (der
/// Work-Runner reagiert kooperativ auf denselben Stop-Knopf und schreibt dann
/// einen Checkpoint) — deshalb eine Funktion statt zweier Kopien.
fn install_ctrlc_handler() {
    let _ = ctrlc::set_handler(|| {
        let n = INT_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(c) = CURRENT_CANCEL.lock().unwrap().clone() {
            c.store(true, Ordering::Relaxed);
        }
        if n >= 2 {
            std::process::exit(130);
        }
        eprintln!("\n⏸  unterbreche … (nochmal Ctrl-C zum Beenden)");
    });
}

/// `-q`: stderr auf das Null-Gerät umlenken. Auf Ebene des Dateideskriptors
/// statt über ein Flag an jedem `eprintln!` — so bleibt auch keine Meldung aus
/// einer Bibliothek, einem Tool oder einem Panic übrig.
#[cfg(unix)]
fn silence_stderr() {
    extern "C" {
        fn open(path: *const std::ffi::c_char, flags: i32, ...) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
    }
    const O_WRONLY: i32 = 1;
    unsafe {
        let fd = open(b"/dev/null\0".as_ptr().cast(), O_WRONLY);
        if fd >= 0 {
            dup2(fd, 2);
        }
    }
}

/// Windows: Rusts stderr holt den Handle bei jedem Schreiben neu
/// (`GetStdHandle`) — ihn auf `NUL` umzusetzen reicht.
#[cfg(windows)]
fn silence_stderr() {
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const std::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: isize,
        ) -> isize;
        fn SetStdHandle(which: u32, handle: isize) -> i32;
    }
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x3;
    const OPEN_EXISTING: u32 = 3;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // -12
    let name: Vec<u16> = "NUL\0".encode_utf16().collect();
    unsafe {
        let h = CreateFileW(
            name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_READ_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if h != -1 {
            SetStdHandle(STD_ERROR_HANDLE, h);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn silence_stderr() {}

/// Auf Unix: SIGPIPE auf das Standardverhalten (SIG_DFL) zurücksetzen, damit ein
/// nachgeschaltetes `head`/`grep -q`, das die Pipe früh schließt, den Prozess sauber
/// per Signal beendet (Exit 141) statt eines Broken-Pipe-Panics beim nächsten Schreiben.
/// Rust setzt SIGPIPE beim Start auf SIG_IGN — für einen Unix-Filter ist SIG_DFL richtig.
#[cfg(unix)]
fn reset_sigpipe() {
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGPIPE: i32 = 13;
    const SIG_DFL: usize = 0;
    unsafe {
        signal(SIGPIPE, SIG_DFL);
    }
}

#[cfg(not(unix))]
fn reset_sigpipe() {}

// --------------------------------------------------------------------- Farben

#[derive(Clone, Copy)]
struct Pal {
    reset: &'static str,
    bold: &'static str,
    red: &'static str,
    green: &'static str,
    yellow: &'static str,
    magenta: &'static str,
    cyan: &'static str,
    gray: &'static str,
}

impl Pal {
    fn color() -> Self {
        Pal {
            reset: "\x1b[0m",
            bold: "\x1b[1m",
            red: "\x1b[31m",
            green: "\x1b[32m",
            yellow: "\x1b[33m",
            magenta: "\x1b[35m",
            cyan: "\x1b[36m",
            gray: "\x1b[90m",
        }
    }
    fn plain() -> Self {
        Pal {
            reset: "",
            bold: "",
            red: "",
            green: "",
            yellow: "",
            magenta: "",
            cyan: "",
            gray: "",
        }
    }
}

/// Aktiviert ANSI-Verarbeitung auf der Windows-Konsole (Virtual Terminal). Auf
/// anderen Plattformen (und in Windows Terminal) immer `true`.
#[cfg(windows)]
fn enable_vt() -> bool {
    extern "system" {
        fn GetStdHandle(n: u32) -> isize;
        fn GetConsoleMode(h: isize, m: *mut u32) -> i32;
        fn SetConsoleMode(h: isize, m: u32) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // -11
    const ENABLE_VT: u32 = 0x0004;
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0u32;
        if GetConsoleMode(h, &mut mode) == 0 {
            return false;
        }
        SetConsoleMode(h, mode | ENABLE_VT) != 0
    }
}

#[cfg(not(windows))]
fn enable_vt() -> bool {
    true
}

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
            while let Some(meldung) = coding.undo_last() {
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

/// `/init` — legt ein Grundgerüst für die Projekt-Instruktionen an.
///
/// Nur ein Gerüst mit Fragen, kein generierter Inhalt: was ein Projekt
/// ausmacht, weiß der Mensch — eine erfundene Beschreibung wäre schlimmer als
/// eine leere. Eine vorhandene Datei wird NICHT überschrieben.
fn handle_init(workspace: &str, pal: Pal) {
    let pfad = std::path::Path::new(workspace).join(agentkit::PROJECT_INSTRUCTIONS);
    if pfad.exists() {
        println!(
            "{}{} gibt es schon — nichts geändert.{}",
            pal.yellow,
            pfad.display(),
            pal.reset
        );
        return;
    }
    let vorlage = "# Projekt-Instruktionen für Coding-Agenten\n\n\
         Diese Datei wird bei jedem Start in diesem Verzeichnis an den System-Prompt\n\
         angehängt. Halte sie kurz — sie kostet in jedem Zug Kontext.\n\n\
         ## Was ist das hier?\n\n\
         (Ein bis zwei Sätze: Zweck des Projekts, Sprache, Aufbau.)\n\n\
         ## Bauen und Testen\n\n\
         (Die Befehle, die wirklich laufen — z. B. `cargo test`, `npm test`.)\n\n\
         ## Konventionen\n\n\
         (Was der Agent beachten muss: Stil, Sprache der Kommentare, verbotene Pfade.)\n\n\
         ## Leitplanken\n\n\
         Ein Frontmatter GANZ OBEN in dieser Datei setzt harte Regeln für `run_shell`.\n\
         `deny` lehnt einen Befehl ab, ohne zu fragen — auch mit `-y`; `allow` spart die\n\
         Rückfrage. Getrennt wird am Komma, ein Muster darf mehrere Wörter haben.\n\
         Zum Aktivieren die vier Zeilen an den Anfang der Datei verschieben:\n\n\
         ```\n\
         ---\n\
         deny: git push, npm publish\n\
         allow: cargo, ls, git status\n\
         ---\n\
         ```\n";
    match std::fs::write(&pfad, vorlage) {
        Ok(()) => println!(
            "{}✓ {} angelegt — ausfüllen und neu starten.{}",
            pal.green,
            pfad.display(),
            pal.reset
        ),
        Err(e) => println!("{}Anlegen fehlgeschlagen: {e}{}", pal.red, pal.reset),
    }
}

// -------------------------------------------------------------- Slash-Befehle

/// Das Eingabe-Zeichen des REPL. Eine Quelle für beide Schleifen: rustyline
/// misst die Cursorspalte am übergebenen Prompt, ein Auseinanderlaufen mit der
/// gepipten Variante würde den Cursor verschieben.
const PROMPT: &str = "› ";

/// Alles, was der REPL zum Abarbeiten einer Eingabe braucht und dabei NICHT
/// verändert. Gebündelt, weil sonst dieselben sieben Parameter durch vier
/// Ebenen gereicht würden (`agent` und `renderer` bleiben separat: `&mut`).
struct ReplCtx<'a> {
    plan: &'a Plan,
    skills: Option<&'a Skills>,
    roles: &'a [AgentRole],
    hub: &'a McpHub,
    mcp_base: &'a ToolRegistry,
    pal: Pal,
    session: Option<&'a str>,
    /// Für `/sessions`: die Sitzungen sind projektbezogen abgelegt.
    workspace: &'a str,
    /// Für `/model`: die LLM-Hülle des Agenten — zeigt und wechselt das Modell.
    model: &'a agentkit::SwitchLlm,
    /// `--reasoning-effort`: gilt auch für ein per `/model` gewähltes Modell.
    reasoning_effort: Option<&'a str>,
    /// `--notify`: bei langen Läufen melden.
    notify: bool,
    /// Freigabe-Regeln dieser Sitzung (`/permissions`).
    perms: &'a Mutex<Permissions>,
    /// Für `/undo`: hält die Checkpoints der Datei-Änderungen.
    coding: Option<&'a CodingTools>,
    /// `--trace DIR`: der Ereignisstrom wird zusätzlich als NDJSON mitgeschrieben.
    trace: Option<&'a TraceSink>,
    /// `-s plan_execute`: Aufträge dieser REPL-Sitzung laufen über den
    /// Phasen-Treiber statt als einzelner Loop-Durchlauf — auch die Umsetzung
    /// eines freigegebenen Plans.
    run_strategy: RunStrategy,
    /// Modus PLAN (`/mode plan`): Aufträge werden nur geplant. Die
    /// Shell-Freigabe steckt daneben in `perms` und gilt für die Umsetzung.
    plan_mode: std::cell::Cell<bool>,
    /// Ein fertiger Plan, der auf Freigabe wartet: (Auftrag, Plan-Text).
    pending_plan: std::cell::RefCell<Option<(String, String)>>,
    /// `--token-limit`: gilt je Auftrag, nicht für die ganze Sitzung.
    token_limit: Option<u64>,
    /// Das Projekt-Bundle dieser Sitzung (`/graph`); `None` ohne Gedächtnis.
    graph_dir: Option<&'a str>,
    /// Name des Workspace dieser Sitzung (`--ws`, `/workspace save`): `/add-dir`
    /// führt dann dessen gespeicherten Stand nach.
    ws_name: std::cell::RefCell<Option<String>>,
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
fn repl_plan_flow(user: &str, ctx: &ReplCtx) -> Option<(String, RunStrategy, Option<String>)> {
    let pal = ctx.pal;
    let planning = run_strategy_from_str("planning");
    let pending = ctx.pending_plan.borrow_mut().take();
    if let Some((original, plan)) = pending {
        return match agentkit::plan_reply(user) {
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

/// Verarbeitet EINE REPL-Eingabe (Slash-Befehl oder Auftrag). `false` = beenden.
fn repl_dispatch(user: &str, agent: &mut Agent, renderer: &mut Renderer, ctx: &ReplCtx) -> bool {
    let pal = ctx.pal;
    if user.starts_with('/') {
        if !handle_slash(user, agent, ctx) {
            println!("{}Tschüss.{}", pal.gray, pal.reset);
            return false;
        }
        return true;
    }
    let Some((prompt, strategy, plan_for)) = repl_plan_flow(user, ctx) else {
        return true;
    };
    // Agent kurz herausnehmen, auf dem Worker laufen lassen, zurückholen.
    let vorher = agentkit::context_report(agent).total;
    let start = std::time::Instant::now();
    let taken = std::mem::replace(agent, build_dummy());
    let (back, final_text, _hard, usage) = run_task(
        taken,
        &prompt,
        renderer,
        ctx.trace,
        strategy,
        &TokenBudget::new(ctx.token_limit),
        None,
    );
    *agent = back;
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
    true
}

fn repl(agent: &mut Agent, renderer: &mut Renderer, ctx: &ReplCtx, stdin_is_tty: bool) {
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
            println!("\n{}Tschüss.{}", pal.gray, pal.reset);
            return;
        }
        let user = line.trim();
        if user.is_empty() {
            continue;
        }
        if !repl_dispatch(user, agent, renderer, ctx) {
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

/// Vervollständigt an der Cursorposition: `/befehl` am Zeilenanfang aus
/// [`COMMANDS`], `@pfad` überall aus dem Workspace.
///
/// Gibt den Startindex des zu ersetzenden Stücks und die Kandidaten zurück
/// (rustylines `Completer`-Kontrakt). Reine Funktion — deshalb testbar, ohne
/// ein Terminal zu bauen.
fn complete_at(line: &str, pos: usize, workspace: &Path) -> (usize, Vec<String>) {
    let bis_cursor = &line[..pos.min(line.len())];

    // Slash-Befehl: nur am Anfang der Eingabe und solange kein Leerzeichen kam
    // (danach sind es Argumente, z. B. `/rewind 2`).
    if let Some(rest) = bis_cursor.strip_prefix('/') {
        if !rest.contains(char::is_whitespace) {
            let treffer = COMMANDS
                .iter()
                .map(|(c, _)| *c)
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
        Ok(complete_at(line, pos, &self.workspace))
    }
}

impl rustyline::hint::Hinter for ReplHelper {
    type Hint = String;
}

impl rustyline::highlight::Highlighter for ReplHelper {}

impl rustyline::Helper for ReplHelper {}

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
    }));

    // Persistente History über Sessions hinweg (Pfeiltasten, Ctrl-R).
    let history = agentkit::config::history_path();
    if let Some(p) = &history {
        let _ = rl.load_history(p);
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
                let _ = rl.add_history_entry(raw);
                // Anhängen statt Neuschreiben: zwei parallele REPLs überschreiben
                // sich sonst gegenseitig die History.
                if let Some(p) = &history {
                    let _ = rl.append_history(p);
                }
                // `\`-Fortsetzungen: der Backslash war nur der Umbruch-Marker.
                let user = raw.replace("\\\n", "\n");
                if !repl_dispatch(&user, agent, renderer, ctx) {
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
                println!("{}Tschüss.{}", pal.gray, pal.reset);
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
        "help" => println!("{}", help_text(pal)),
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
            None => freier_ast_pfad(turn),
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

/// Ein noch freier Dateiname für den gesicherten Ast von `/fork`. Ohne die
/// Kollisionsprüfung überschriebe ein zweiter Fork am selben Zug den ersten —
/// bei einem Befehl, dessen ganzer Zweck das Bewahren des alten Astes ist.
fn freier_ast_pfad(turn: usize) -> String {
    let kandidat = format!("agentkit-ast-zug{turn}.json");
    if !std::path::Path::new(&kandidat).exists() {
        return kandidat;
    }
    for n in 2..100 {
        let kandidat = format!("agentkit-ast-zug{turn}-{n}.json");
        if !std::path::Path::new(&kandidat).exists() {
            return kandidat;
        }
    }
    kandidat
}

/// `/mcp` — MCP-Server auflisten bzw. für den Agenten ein-/ausschalten, sowie
/// (`tools`) die Tools eines Servers auflisten bzw. einzeln umschalten.
/// `/mcp` (Liste) · `/mcp on|off <name>` · `/mcp tools <name>` ·
/// `/mcp on|off <name> <tool>`.
fn handle_mcp(rest: &[&str], agent: &mut Agent, hub: &McpHub, mcp_base: &ToolRegistry, pal: Pal) {
    if hub.is_empty() {
        println!(
            "{}(keine MCP-Server — .mcp.json anlegen oder --mcp-config <datei> nutzen){}",
            pal.gray, pal.reset
        );
        return;
    }
    match rest {
        [] => {
            println!("{}MCP-Server:{}", pal.bold, pal.reset);
            for s in &hub.servers {
                let (mark, col) = if s.is_enabled() {
                    ("●", pal.green)
                } else if s.is_connected() {
                    ("○", pal.gray)
                } else {
                    ("✖", pal.red)
                };
                let info = match &s.error {
                    Some(e) => format!("nicht verbunden: {e}"),
                    None => agentkit::tool_count_label(s.active_tool_count(), s.tool_count()),
                };
                println!("  {}{}{} {} — {}", col, mark, pal.reset, s.name(), info);
            }
            println!(
                "{}  /mcp on <name>  ·  /mcp off <name>  ·  /mcp tools <name>  ·  \
                 /mcp on <name> <tool>  ·  /mcp off <name> <tool>{}",
                pal.gray, pal.reset
            );
        }
        ["tools", name] => match hub.find(name) {
            None => println!("{}✖ unbekannter MCP-Server '{name}'{}", pal.red, pal.reset),
            Some(s) if !s.is_connected() => println!(
                "{}({name} ist nicht verbunden — keine Tools verfügbar){}",
                pal.gray, pal.reset
            ),
            Some(s) => {
                println!("{}Tools von '{name}':{}", pal.bold, pal.reset);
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
                    let state = if on { "aktiv" } else { "aus" };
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
                    let state = if on { "aktiv" } else { "aus" };
                    println!(
                        "{}✓ MCP-Tool '{name}/{tool}' {state}.{}",
                        pal.green, pal.reset
                    );
                }
                Err(e) => println!("{}✖ {e}{}", pal.red, pal.reset),
            }
        }
        _ => println!(
            "{}Nutzung: /mcp [on|off <name>] [tools <name>] [on|off <name> <tool>]{}",
            pal.yellow, pal.reset
        ),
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
        "MCP-Server auflisten/umschalten (/mcp on|off <name>); Tools eines Servers \
         auflisten (/mcp tools <name>) oder einzeln umschalten (/mcp on|off <name> <tool>)",
    ),
    ("/exit", "beenden (auch /quit, Ctrl-D)"),
];

fn help_text(p: Pal) -> String {
    let width = COMMANDS.iter().map(|(c, _)| c.len()).max().unwrap_or(0);
    let mut out = format!("{}Befehle{}\n", p.bold, p.reset);
    for (cmd, what) in COMMANDS {
        out.push_str(&format!("  {}{cmd:<width$}{}  {what}\n", p.cyan, p.reset));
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

fn banner(args: &Args, p: Pal) -> String {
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

/// Startet das TUI — nur, wenn das Binary mit Feature `tui` gebaut wurde.
fn launch_tui(args: &Args) -> std::io::Result<()> {
    #[cfg(feature = "tui")]
    {
        // Das TUI baut sein LLM aus der Umgebung — `--model` muss dort stehen,
        // bevor es startet, sonst liefe das Standardmodell des Anbieters.
        apply_model_override(args);
        // Dieselbe Entscheidung wie im CLI (siehe `ctx_ziel`).
        #[cfg(feature = "ctxman")]
        let tui_ctx = match ctx_ziel(args) {
            CtxZiel::Keins => (None, false),
            CtxZiel::Fluechtig => (None, true),
            CtxZiel::Verzeichnis { dir, .. } => (Some(dir), false),
        };
        #[cfg(not(feature = "ctxman"))]
        let tui_ctx = (args.ctx.clone(), false);
        let extras = frontend_tools(args);
        #[cfg(feature = "graph")]
        let (graph_fakten, graph_ende) = {
            let ende_args = args.clone();
            let ende: agentkit::SessionEndFn =
                Arc::new(move |agent: &Agent| graph_session_end(&ende_args, Pal::plain(), agent));
            (
                extras
                    .graph
                    .as_ref()
                    .and_then(agentkit_app::graph_fact_listener),
                Some(ende),
            )
        };
        #[cfg(not(feature = "graph"))]
        let (graph_fakten, graph_ende) = (None, None);
        #[cfg(feature = "graph")]
        let (graph_recall, graph_commands) = (
            extras.graph.as_ref().map(agentkit_app::graph_turn_context),
            args.graph
                .as_deref()
                .map(agentkit_app::graph_tui_command)
                .into_iter()
                .collect::<Vec<_>>(),
        );
        #[cfg(not(feature = "graph"))]
        let (graph_recall, graph_commands) = (None, Vec::new());
        let (skills, agents) = with_installed(args);
        agentkit::tui::run(agentkit::tui::TuiConfig {
            strategy: args.strategy,
            run_strategy: args.run_strategy,
            force_demo: args.demo,
            provider: args.provider.clone(),
            workspace: args.workspace.clone(),
            skills,
            agents,
            agents_only: args.agents_only,
            protect_paths: args.protect_paths.clone(),
            allow_read: args.allow_read.clone(),
            add_dirs: args.add_dirs.clone(),
            workspace_name: args.ws_name.clone(),
            sub_rules: args.sub_rules.clone(),
            memory: args.memory.clone(),
            subagents: !args.no_subagents,
            max_steps: args.max_steps,
            ask_approval: !args.yes,
            mcp_config: args.mcp_config.clone(),
            mcp_enable: args.mcp_enable.clone(),
            // `--tools none`: wie im CLI auch keine MCP-Server starten.
            no_mcp: args.no_mcp || args.tools_none(),
            system: args.system.clone(),
            tool_system: agentkit_app::tool_system(!args.no_swarm, graph_active(args)),
            ctx: tui_ctx.0,
            ctx_ephemeral: tui_ctx.1,
            ctx_budget: args.ctx_budget,
            ctx_policy: args.ctx_policy.clone(),
            ctx_compaction_model: args.ctx_compaction_model.clone(),
            turn_context: graph_recall,
            extra_commands: graph_commands,
            fact_listener: graph_fakten,
            on_exit: graph_ende,
            extra_tools: extras.build(),
            session: args.session.clone(),
            project_instructions: args.project_instructions,
            // Die Warnung über den Inhalt (Geheimnisse!) schreibt `open_trace`
            // auf stderr, BEVOR das TUI den Bildschirm übernimmt.
            trace: args
                .trace
                .as_deref()
                .and_then(open_trace)
                .map(|sink| sink.writer),
            dry_run: args.dry_run,
            verify: args.verify,
            shell_timeout: args.shell_timeout,
            helper_ctx_budget: helper_ctx_budget(args),
            tools: args.tools.clone(),
        })
    }
    #[cfg(not(feature = "tui"))]
    {
        let _ = args;
        eprintln!(
            "Dieses Build enthält kein TUI. Neu bauen mit `--features tui` \
             oder den REPL-/One-shot-Modus nutzen."
        );
        Ok(())
    }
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
    use crate::args::{Sicht, META_OPTIONEN, OPTIONEN};
    use crate::completions::{
        COMPLETIONS_BASH, COMPLETIONS_FISH, COMPLETIONS_PWSH, COMPLETIONS_ZSH,
    };
    use crate::verben::VIZ_HELP;

    pub(super) fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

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

    /// Hilfe und alle vier Completions kennen die Unix-Werkzeug-Optionen.
    #[test]
    fn hilfe_und_completions_kennen_unix_optionen() {
        let hilfe = cli_help_text();
        for opt in [
            "--tools",
            "--check",
            "--schema",
            "--each",
            "--jobs",
            "--patch",
            "--cache",
            "--timeout",
            "--file",
            "--output",
            "--quiet",
            "stream-json",
            "agentkit run",
        ] {
            assert!(hilfe.contains(opt), "Hilfe kennt {opt} nicht");
        }
        for (name, script) in [
            ("bash", COMPLETIONS_BASH),
            ("zsh", COMPLETIONS_ZSH),
            ("fish", COMPLETIONS_FISH),
            ("powershell", COMPLETIONS_PWSH),
        ] {
            for opt in [
                "--tools",
                "--check",
                "--schema",
                "--each",
                "--patch",
                "--cache",
                "--timeout",
                "stream-json",
                "run",
            ] {
                // fish schreibt Lang-Optionen als `-l tools`.
                let wort = opt.trim_start_matches('-');
                assert!(script.contains(wort), "{name}-Completion kennt {opt} nicht");
            }
        }
    }

    // ---------------------------------------------------------- work (Schritt 7/8)

    /// Das `viz`-Verb muss in der Hilfe stehen und seinen eigenen Hilfetext
    /// haben — er ist auch OHNE Feature `viz` einkompiliert, damit
    /// `agentkit viz --help` überall dasselbe erklärt.
    #[test]
    fn hilfe_erklaert_das_viz_verb() {
        let text = cli_help_text();
        assert!(text.contains("agentkit viz"));
        assert!(text.contains("agentkit viz --help"));
        assert!(VIZ_HELP.contains("--trace DIR"));
        assert!(VIZ_HELP.contains("--port N"));
        // Die Warnung gehört in den Hilfetext, nicht nur ins README: der Trace
        // wird unredigiert ausgeliefert.
        assert!(VIZ_HELP.contains("127.0.0.1"));
        assert!(VIZ_HELP.contains("Token"));
    }

    /// Die Netz-Optionen von `acp` stehen in der Hilfe und in allen vier
    /// Completion-Skripten.
    #[test]
    fn hilfe_und_completions_kennen_acp_ueber_tcp() {
        for (name, text) in [
            ("hilfe", cli_help_text().as_str()),
            ("bash", COMPLETIONS_BASH),
            ("zsh", COMPLETIONS_ZSH),
            ("fish", COMPLETIONS_FISH),
            ("powershell", COMPLETIONS_PWSH),
        ] {
            for option in ["--listen", "--connect", "--dir"] {
                assert!(text.contains(option), "{name} kennt '{option}' nicht");
            }
        }
    }

    /// Angenommen, aber nicht mehr beworben: `--memory` und die Kurzformen.
    #[test]
    fn hilfe_bewirbt_memory_und_strategie_kurzformen_nicht() {
        for text in [cli_help_text(), cli_help_kurz()] {
            for option in ["--memory", "--react", "--plain", "--plan/"] {
                assert!(!text.contains(option), "{option} steht noch in der Hilfe");
            }
        }
        assert_eq!(
            Args::parse(&v(&["--memory", "m.jsonl", "--plain", "x"]))
                .memory
                .as_deref(),
            Some("m.jsonl")
        );
    }

    // ------------------------------------------- Vertrag der Kommandozeile
    //
    // Eingefroren vor dem Zerlegen dieser Datei: Hilfe, Completions und
    // Parser müssen danach byte- bzw. feldgenau dasselbe liefern. Die
    // Fixtures stammen einmalig aus der gebauten Binary und werden nie
    // neu erzeugt, um einen Test grün zu machen.

    /// Vergleicht byte-genau und nennt die erste abweichende Zeile — ein
    /// `assert_eq!` über 11 KB Text wäre unlesbar.
    pub(super) fn pruefe_golden(fixture: &str, ist: &str, soll: &str) {
        // `.gitattributes` legt für `.txt` keine Zeilenenden fest; ein
        // Windows-Checkout mit `core.autocrlf` liefert die Fixture mit CRLF.
        let soll = soll.replace("\r\n", "\n");
        if ist == soll {
            return;
        }
        let (mut ist_z, mut soll_z) = (ist.split('\n'), soll.split('\n'));
        for nr in 1.. {
            match (ist_z.next(), soll_z.next()) {
                (Some(a), Some(b)) if a == b => continue,
                (a, b) => panic!(
                    "{fixture} weicht in Zeile {nr} ab:\n  ist:  {a:?}\n  soll: {b:?}\n\
                     Ist die Änderung gewollt, ist das eine Verhaltensänderung der CLI."
                ),
            }
        }
    }

    /// Die Wörter eines Textes, die wie eine Option aussehen.
    fn options_woerter(text: &str) -> std::collections::BTreeSet<String> {
        text.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
            .filter(|w| w.len() > 1 && w.starts_with('-') && !w.trim_start_matches('-').is_empty())
            .map(str::to_string)
            .collect()
    }

    /// Der Text zwischen `von` und dem nächsten `bis` dahinter.
    fn abschnitt<'a>(text: &'a str, von: &str, bis: &str) -> &'a str {
        let start = text.find(von).expect(von) + von.len();
        let ende = text[start..].find(bis).expect(bis);
        &text[start..start + ende]
    }

    /// fish nennt Optionen als `-s X` und `-l NAME`.
    fn fish_optionen() -> std::collections::BTreeSet<String> {
        let mut out = std::collections::BTreeSet::new();
        for zeile in COMPLETIONS_FISH.lines() {
            let w: Vec<&str> = zeile.split_whitespace().collect();
            if !zeile.starts_with("complete -c agentkit") {
                continue;
            }
            for paar in w.windows(2) {
                match paar[0] {
                    "-s" => out.insert(format!("-{}", paar[1])),
                    "-l" => out.insert(format!("--{}", paar[1])),
                    _ => false,
                };
            }
        }
        out
    }

    /// Welche Parser-Option fehlt heute in welcher Sicht. Die Listen sind
    /// gemessen und gelten in beide Richtungen: eine neue Lücke macht den
    /// Test rot, eine geschlossene auch (dann die Liste hier kürzen).
    #[test]
    fn abweichungs_inventar_optionen() {
        // Fehlt in allen vier Completions.
        const COMPLETIONS_LUECKE: &[&str] = &[
            "--add-dir",
            "--agents-only",
            "--allow-read",
            "--graph-scope",
            "--protect-paths",
            "--sub-rules",
            "--usage-file",
            "--ws",
        ];
        let versteckt: Vec<&str> = OPTIONEN
            .iter()
            .filter(|o| matches!(o.sicht, Sicht::Versteckt))
            .flat_map(|o| o.namen.iter().copied())
            .collect();
        let erwartet: &[(&str, &[&str], &[&str])] = &[
            (
                "--help all",
                &[
                    // Widerspruch: angenommen, aber nirgends erklärt.
                    "--agents-only",
                    "--graph-scope",
                    "--protect-paths",
                    "--sub-rules",
                ],
                // Bewusst (siehe Doku an `cli_help_text`).
                &versteckt,
            ),
            ("bash", COMPLETIONS_LUECKE, &[]),
            ("zsh", COMPLETIONS_LUECKE, &[]),
            (
                "fish",
                COMPLETIONS_LUECKE,
                &["--consolidate", "--mode", "--no-ctx", "--no-graph"],
            ),
            ("powershell", COMPLETIONS_LUECKE, &[]),
        ];
        let sichten = [
            options_woerter(&cli_help_text()),
            options_woerter(abschnitt(COMPLETIONS_BASH, "opts=\"", "\"")),
            options_woerter(abschnitt(COMPLETIONS_ZSH, "\n    opts=(", "\n    )")),
            fish_optionen(),
            options_woerter(abschnitt(COMPLETIONS_PWSH, "$opts = @(", "\n    )")),
        ];
        let alle: Vec<&str> = OPTIONEN
            .iter()
            .flat_map(|o| o.namen.iter().copied())
            .chain(META_OPTIONEN.iter().copied())
            .collect();
        for ((sicht, gemeinsam, eigen), woerter) in erwartet.iter().zip(&sichten) {
            let mut soll: Vec<&str> = gemeinsam.iter().chain(eigen.iter()).copied().collect();
            soll.sort_unstable();
            let mut ist: Vec<&str> = alle
                .iter()
                .copied()
                .filter(|o| !woerter.contains(*o))
                .collect();
            ist.sort_unstable();
            assert_eq!(ist, soll, "fehlende Optionen in {sicht}");
        }
    }

    /// Dasselbe für die Verben, die `main` vor dem Parsen abfängt.
    #[test]
    fn abweichungs_inventar_verben() {
        const VERBEN: &[&str] = &[
            "completions",
            "read-pdf",
            "config",
            "work",
            "viz",
            "graph",
            "workspace",
            "skills",
            "plugins",
            "mcp-serve",
            "acp",
            "run",
        ];
        let zeile = |text: &'static str, marke: &str| {
            text.lines()
                .find(|z| z.contains(marke))
                .unwrap_or_else(|| panic!("{marke}"))
                .split(|c: char| !(c.is_alphanumeric() || c == '-'))
                .collect::<std::collections::BTreeSet<&str>>()
        };
        let fish: std::collections::BTreeSet<&str> = COMPLETIONS_FISH
            .lines()
            .filter(|z| z.contains("__fish_use_subcommand"))
            .filter_map(|z| z.split(" -a ").nth(1)?.split_whitespace().next())
            .collect();
        let hilfe = cli_help_text();
        let fehlt = |hat: &dyn Fn(&str) -> bool| -> Vec<&str> {
            VERBEN.iter().copied().filter(|verb| !hat(verb)).collect()
        };
        let bash = zeile(COMPLETIONS_BASH, "compgen -W \"completions");
        let zsh = zeile(COMPLETIONS_ZSH, "'1:verb:(");
        let pwsh = zeile(COMPLETIONS_PWSH, "'completions',");
        let leer: Vec<&str> = Vec::new();
        assert_eq!(
            fehlt(&|verb| hilfe.contains(&format!("agentkit {verb} "))),
            leer,
            "--help all"
        );
        assert_eq!(fehlt(&|verb| bash.contains(verb)), leer, "bash");
        assert_eq!(fehlt(&|verb| zsh.contains(verb)), leer, "zsh");
        assert_eq!(fehlt(&|verb| pwsh.contains(verb)), leer, "powershell");
        // Widerspruch: fish bietet `graph` nicht an.
        assert_eq!(fehlt(&|verb| fish.contains(verb)), vec!["graph"], "fish");
    }
}
