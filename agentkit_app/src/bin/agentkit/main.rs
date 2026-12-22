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

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

use agentkit::{load_dotenv, load_user_config, read_stdin_context, ExitCode, RunStrategy};
use agentkit_app::packages::Kind;

#[cfg(all(feature = "tui", feature = "graph"))]
use std::sync::Arc;

#[cfg(all(feature = "tui", feature = "graph"))]
use agentkit::Agent;

mod args;
mod aufbau;
mod ausfuehren;
mod completions;
mod freigabe;
mod hilfe;
mod pipe;
mod render;
mod repl;
mod server;
mod sitzung;
mod start;
mod terminal;
mod verben;

use args::{meta_option_pos, Args};
use aufbau::{
    apply_hooks_flag, apply_model_override, apply_sandbox_flag, build_agent, build_mcp_hub,
    check_sandbox, graph_active, graph_session_end, ist_headless, resolve_graph, Built,
};
use ausfuehren::open_trace;
use completions::emit_completions;
use hilfe::{cli_help_kurz, cli_help_text};
use pipe::{check_pipe_flags, flush_usage_file, run_each, run_oneshot, run_patch, start_watchdog};
use render::{MarkdownStream, Renderer};
use repl::{banner, repl, ReplCtx};
use server::{run_acp, run_mcp_serve};
use sitzung::{load_session, resolve_session};
use terminal::{eprintln, println};
use verben::{
    emit_pdf_text, resolve_command, run_checkpoints_cmd, run_config_cmd, run_graph_cmd,
    run_packages_cmd, run_upgrade_cmd, run_viz_cmd, run_work_cmd, run_workspace_cmd,
    session_commands,
};

#[cfg(all(feature = "tui", feature = "ctxman"))]
use aufbau::{ctx_ziel, CtxZiel};

#[cfg(feature = "tui")]
use aufbau::{frontend_tools, helper_ctx_budget, swarm_active, with_installed};

#[cfg(feature = "tui")]
use sitzung::chosen_session;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// --- Globaler Ctrl-C-Zustand: der Handler setzt den Stop-Knopf des laufenden Tasks.
static INT_COUNT: AtomicUsize = AtomicUsize::new(0);
static CURRENT_CANCEL: Mutex<Option<agentkit::Cancel>> = Mutex::new(None);
/// Set only by Ctrl-C, unlike `CURRENT_CANCEL`, which a run may set itself
/// (`agentkit work`: wall-time budget, `work pause`). `None` outside `work`.
static CTRL_C: std::sync::OnceLock<agentkit::Cancel> = std::sync::OnceLock::new();
/// `--timeout` ist abgelaufen — setzt der Wächter-Thread, der Exit-Code wird dann 124.
static TIMED_OUT: AtomicBool = AtomicBool::new(false);
/// Gemessener Verbrauch aller Läufe dieses Prozesses (Haupt-Agent, Sub-Agenten,
/// Wiederholungen, `--each`-Zeilen) — Grundlage für `--usage-file`.
static RUN_USAGE: Mutex<pipe::RunUsage> = Mutex::new(pipe::RunUsage::new());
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
    // `--sandbox` first: `agentkit --sandbox run NAME` must still find `run`.
    apply_sandbox_flag(&mut argv);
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
        Some("work")
            | Some("viz")
            | Some("graph")
            | Some("skills")
            | Some("plugins")
            | Some("checkpoints")
    );
    if !eigenes_help_verb {
        if let Some(pos) = meta_option_pos(&argv, "-h").or(meta_option_pos(&argv, "--help")) {
            if argv.get(pos + 1).map(String::as_str) == Some("all") {
                println!("{}", cli_help_text());
            } else if argv.first().map(String::as_str) == Some("mcp-serve") {
                println!(
                    "Usage: agentkit mcp-serve [--expose-tools] [--expose-skills --skills DIR] [OPTIONS]\n\
                     Serve the agentkit delegation tool over stdio.\n\
                     --expose-tools   Also offer the agent's tools directly.\n\
                     --expose-skills  Publish selected SKILL.md files as resources and prompts.\n\
                     Select trusted directories with --skills (repeatable) or the profile's skills setting.\n\
                     Restart to refresh the snapshot. See agentkit mcp-serve --help all for common options."
                );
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
        if let Err(e) = args::check_option_names(&argv) {
            args::exit_usage_error(&e);
        }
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
    // After the loaders (an `AGENTKIT_SANDBOX` there counts too), before the
    // verbs, so `work`, `acp` and `mcp-serve` runs get it.
    check_sandbox(&argv);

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

    // `agentkit checkpoints purge …` — delete the stored `/undo` checkpoints
    // (`"persist_undo"`). Own verb like `workspace`, not a task.
    if argv.first().map(String::as_str) == Some("checkpoints") {
        return run_checkpoints_cmd(&argv[1..]);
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
    // Before anything with an effect (trust question, session, hooks): a start
    // that is refused must leave no trace of a session. The release workflow,
    // `scripts/build.ps1` and the `rc-test` skill look for the words "kein TUI".
    #[cfg(not(feature = "tui"))]
    if args.tui {
        eprintln!(
            "[ERROR] This build has no terminal UI (kein TUI). Rebuild with `--features tui`, \
             or use the REPL or a one-shot run."
        );
        std::process::exit(ExitCode::GeneralError.code());
    }
    start::resolve_swarm(&mut args);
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

    #[cfg(feature = "tui")]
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
        let _ = ctrlc::set_handler(|| {
            agentkit::tui::restore_terminal();
            std::process::exit(130);
        });
        let session_hooks = agentkit::WorkspaceHooks::start_session(&args.workspace)?;
        let result = launch_tui(&args);
        session_hooks.session_end();
        return result;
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
    let have_task = !args.prompt.trim().is_empty()
        || stdin_ctx.is_some()
        || !args.files.is_empty()
        || !args.images.is_empty();
    if !args.repl && (have_task || args.print_mode || args.each) {
        if let Some(path) = args.usage_file.as_deref() {
            // The file of an earlier run must not count as that of this one: if
            // this run ends before it writes, also in a check below, there is none.
            let _ = std::fs::remove_file(path);
            let _ = USAGE_FILE.set(path.to_string());
        }
        if let Err(e) = check_pipe_flags(&args) {
            eprintln!("[ERROR] {e}");
            std::process::exit(ExitCode::ContextError.code());
        }
        // Vor dem Lückentest: `--model` liefert z. B. das Azure-Deployment.
        apply_model_override(&args);
        #[cfg(feature = "openai")]
        if !args.demo {
            aufbau::exit_on_wire_api_error(&args.provider);
        }
        if ist_headless(&args, stdin_is_tty, std::io::stdout().is_terminal()) {
            aufbau::exit_if_provider_missing(&args.provider, args.demo);
        }
        start_watchdog(args.timeout);
        let code = if args.patch {
            // The session belongs to the temporary copy, including both hooks.
            run_patch(&args, pal, stdin_ctx, trace.as_ref())
        } else {
            let session_hooks = agentkit::WorkspaceHooks::start_session(&args.workspace)?;
            let code = if args.each {
                run_each(&args, pal, stdin_ctx, trace.as_ref())
            } else {
                run_oneshot(&args, pal, stdin_ctx, trace.as_ref())
            };
            session_hooks.session_end();
            code
        };
        // The deadline includes session_end, even during the watchdog grace period.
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
    aufbau::persist_undo(coding.as_ref(), &args);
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
    if args.dry_run {
        eprintln!("[INFO] {}", agentkit::app::DRY_RUN_NOTICE);
    }
    println!("{}", banner(&args, pal));
    if let Some(path) = args.session.as_deref() {
        load_session(&mut agent, path);
    }
    let (prompt_commands, warnings) = session_commands(args.tools.is_none());
    for w in warnings {
        println!("{}{w}{}", pal.yellow, pal.reset);
    }
    let prompt_commands = repl::drop_shadowed_commands(prompt_commands, pal);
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
        prompt_commands: &prompt_commands,
    };
    // `stdin_is_tty` kommt von oben: die Entscheidung „Skript oder Mensch"
    // gehört zum stdin-Kontrakt und wird nur EINMAL getroffen.
    let session_hooks = agentkit::WorkspaceHooks::start_session(&args.workspace)?;
    repl(&mut agent, &mut renderer, &ctx, stdin_is_tty);
    graph_session_end(&args, pal, &agent);
    session_hooks.session_end();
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
        if let Some(stop) = CTRL_C.get() {
            stop.store(true, Ordering::SeqCst);
        }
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

/// Starts the TUI. Without the feature `tui`, `main` refuses `--tui` itself.
#[cfg(feature = "tui")]
fn launch_tui(args: &Args) -> std::io::Result<()> {
    // Das TUI baut sein LLM aus der Umgebung — `--model` muss dort stehen,
    // bevor es startet, sonst liefe das Standardmodell des Anbieters.
    apply_model_override(args);
    // Vor dem Terminal: Leitungsformat-Konflikt beendet mit Exit 3.
    #[cfg(feature = "openai")]
    if !args.demo {
        aufbau::exit_on_wire_api_error(&args.provider);
    }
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
    // Before the TUI owns the screen; the TUI itself reports the commands
    // a built-in shadows (it knows its own built-ins).
    let (prompt_commands, warnings) = session_commands(args.tools.is_none());
    for w in warnings {
        eprintln!("[WARN] {w}");
    }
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
        // As in `build_full_agent`: the memory is the knowledge graph.
        memory: None,
        subagents: !args.no_subagents,
        max_steps: args.max_steps,
        ask_approval: !args.yes,
        mcp_config: args.mcp_config.clone(),
        mcp_enable: args.mcp_enable.clone(),
        // `--tools none`: wie im CLI auch keine MCP-Server starten.
        no_mcp: args.no_mcp || args.tools_none(),
        system: args.system.clone(),
        tool_system: agentkit_app::tool_system(swarm_active(args), graph_active(args)),
        ctx: tui_ctx.0,
        ctx_ephemeral: tui_ctx.1,
        ctx_budget: args.ctx_budget,
        ctx_policy: args.ctx_policy.clone(),
        ctx_compaction_model: args.ctx_compaction_model.clone(),
        turn_context: graph_recall,
        extra_commands: graph_commands,
        prompt_commands,
        fact_listener: graph_fakten,
        on_exit: graph_ende,
        extra_tools: extras.build_with_swarm_limits(args.swarm_limits.clone()),
        session: args.session.clone(),
        // Demo mode builds no file tools; the TUI then ignores the directory.
        undo_dir: aufbau::undo_dir(args),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{META_OPTIONEN, OPTIONEN};
    use crate::completions::{
        COMPLETIONS_BASH, COMPLETIONS_FISH, COMPLETIONS_PWSH, COMPLETIONS_ZSH,
    };
    use crate::verben::VIZ_HELP;

    pub(super) fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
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

    /// `--sandbox` (#255) and `checkpoints purge` (#256) are in the help and
    /// in all four completion scripts, although `--sandbox` is not in OPTIONEN.
    #[test]
    fn help_and_completions_know_sandbox_and_checkpoints() {
        for (name, text) in [
            ("hilfe", cli_help_text().as_str()),
            ("bash", COMPLETIONS_BASH),
            ("zsh", COMPLETIONS_ZSH),
            ("fish", COMPLETIONS_FISH),
            ("powershell", COMPLETIONS_PWSH),
        ] {
            for word in ["sandbox", "checkpoints", "purge", "--all"] {
                assert!(text.contains(word), "{name} lacks '{word}'");
            }
        }
        assert!(cli_help_text().contains("\"persist_undo\": true"));
    }

    /// Removed in #125/#126: neither help nor any completion script offers
    /// `--memory` or the strategy short forms (the parser rejects them, see
    /// `removed_options_are_unknown` in `args.rs`).
    #[test]
    fn removed_options_are_not_offered() {
        for (name, text) in [
            ("hilfe", cli_help_text()),
            ("kurz", cli_help_kurz()),
            ("bash", COMPLETIONS_BASH.to_string()),
            ("zsh", COMPLETIONS_ZSH.to_string()),
            ("fish", COMPLETIONS_FISH.to_string()),
            ("powershell", COMPLETIONS_PWSH.to_string()),
        ] {
            let mut woerter = options_woerter(&text);
            // fish names long options as `-l NAME`.
            if name == "fish" {
                woerter.extend(fish_optionen());
            }
            for option in ["--memory", "--react", "--plain", "--plan"] {
                assert!(!woerter.contains(option), "{name} still offers '{option}'");
            }
        }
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
            "--allow-read",
            "--usage-file",
            "--wire-api",
            "--ws",
        ];
        let fish_luecke: &[&str] = &["--consolidate", "--mode", "--no-ctx", "--no-graph"];
        let erwartet: &[(&str, &[&str], &[&str])] = &[
            ("--help all", &[], &[]),
            ("bash", COMPLETIONS_LUECKE, &[]),
            ("zsh", COMPLETIONS_LUECKE, &[]),
            ("fish", COMPLETIONS_LUECKE, fish_luecke),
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
