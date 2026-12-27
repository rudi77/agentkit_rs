//! Die Verben vor dem Auftrag: eigene Befehle (`run`), `config`, `workspace`,
//! `skills`/`plugins`, `graph`, `work`, `viz`, `--upgrade` und `read-pdf`.

use std::path::{Path, PathBuf};

use agentkit::{config_path, config_status, init_user_config, ExitCode};
use agentkit_app::packages::Kind;

#[cfg(all(feature = "work", feature = "ctxman"))]
use agentkit::{Agent, Llm, ToolRegistry};

#[cfg(any(feature = "viz", all(test, feature = "work")))]
use super::args;

#[cfg(feature = "work")]
use std::io::IsTerminal;
#[cfg(feature = "work")]
use std::sync::{Arc, Mutex};

#[cfg(feature = "work")]
use agentkit::coding::ApproveFn;
#[cfg(feature = "work")]
use agentkit::new_cancel;

#[cfg(feature = "work")]
use super::args::extract_frontend_flags;
#[cfg(feature = "work")]
use super::aufbau::build_llm;
use super::aufbau::{provider_luecke, run_provider_error};
#[cfg(feature = "work")]
use super::ausfuehren::open_trace;
#[cfg(feature = "work")]
use super::freigabe::{confirm_shell, Permissions};
#[cfg(feature = "work")]
use super::{enable_vt, install_ctrlc_handler, start, Pal, CTRL_C, CURRENT_CANCEL};

// ------------------------------------------------------------ Eigene Befehle

/// Where own commands live: `<config_dir>/commands/NAME.md`.
fn command_path(root: &Path, name: &str) -> PathBuf {
    root.join("commands").join(format!("{name}.md"))
}

/// Erkennt einen eigenen Befehl und liefert sein Profil.
///
/// Zwei Wege: der Programmname (ein Symlink `summarize` → `agentkit`, für den
/// es `commands/summarize.md` gibt) oder das Verb `agentkit run NAME` (dann
/// werden `run NAME` aus `argv` entfernt). Ein Programmname OHNE Befehlsdatei
/// ist kein Fehler — dann ist es eben agentkit unter anderem Namen.
pub(super) fn resolve_command(argv: &mut Vec<String>) -> Result<Option<serde_json::Value>, String> {
    let invoked = std::env::args_os().next().and_then(|a| {
        Path::new(&a)
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
    });
    let root = agentkit::config_dir();
    if let Some(name) = invoked.filter(|n| n != "agentkit" && valid_command_name(n)) {
        if let Some(found) = root.as_deref().and_then(|r| find_command(r, &name)) {
            return found.map(Some);
        }
    }
    if argv.first().map(String::as_str) != Some("run") {
        return Ok(None);
    }
    argv.remove(0);
    if argv.is_empty() || argv[0].starts_with('-') {
        print_commands();
        std::process::exit(ExitCode::Success.code());
    }
    let name = argv.remove(0);
    if !valid_command_name(&name) {
        return Err(format!("ungültiger Befehlsname »{name}«"));
    }
    match root.as_deref().and_then(|r| find_command(r, &name)) {
        Some(found) => found.map(Some),
        None => Err(format!(
            "unbekannter Befehl »{name}« — erwartet: {} (Liste: agentkit run)",
            root.as_deref()
                .map(|r| command_path(r, &name).display().to_string())
                .unwrap_or_else(|| "~/.agentkit/commands/NAME.md".into())
        )),
    }
}

/// Nur schlichte Namen — `run ../x` darf keine Datei außerhalb lesen.
fn valid_command_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || c == '.')
        && !name.contains("..")
}

/// Ein Befehl als Profil, in fester Rangfolge: eigener Befehl aus
/// `<config_dir>/commands`, dann einer aus einem eingeschalteten Plugin. Ein
/// Plugin-Befehl ist schon geprüft (`packages::check_plugin_command`): er
/// setzt keine Einstellung, die Freigaben aufhebt oder Dateien außerhalb des
/// Plugins liest.
fn find_command(root: &Path, name: &str) -> Option<Result<serde_json::Value, String>> {
    let path = command_path(root, name);
    if path.is_file() {
        return Some(load_command(&path));
    }
    let found = agentkit_app::packages::plugin_command(root, name)?;
    Some(found.and_then(|(path, text)| {
        check_settings_closed(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(plugin_command_profile(&text, &path))
    }))
}

/// Profil-Schlüssel, mit dem ein Plugin-Befehl sein Plugin nennt. Aus dem
/// Frontmatter kann er nicht kommen: `packages::check_plugin_command` lässt
/// dort nur seine feste Liste von Schlüsseln zu.
pub(super) const PLUGIN_DIR_KEY: &str = "plugin_dir";

/// Das Profil eines Plugin-Befehls unter `<plugin>/commands/NAME.md`, samt dem
/// Verzeichnis seines Plugins — daran hängt, welche Skills der Lauf sieht
/// (`with_installed`).
fn plugin_command_profile(text: &str, path: &Path) -> serde_json::Value {
    let commands = path.parent().unwrap_or(Path::new("."));
    let mut profile = command_profile(text, commands);
    if let (Some(plugin), Some(map)) = (commands.parent(), profile.as_object_mut()) {
        map.insert(
            PLUGIN_DIR_KEY.into(),
            serde_json::Value::String(plugin.to_string_lossy().into_owned()),
        );
    }
    profile
}

fn load_command(path: &Path) -> Result<serde_json::Value, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let base = path.parent().unwrap_or(Path::new("."));
    check_settings_closed(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(command_profile(&text, base))
}

/// Without the closing line, all settings of a command file would count as
/// text of the prompt.
pub(super) fn check_settings_closed(text: &str) -> Result<(), String> {
    let start = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    match start.strip_prefix("---") {
        Some(rest) if !rest.contains("\n---") => {
            Err("the settings at the top have no closing line `---`".into())
        }
        _ => Ok(()),
    }
}

/// Übersetzt eine Befehlsdatei in ein Profil (dieselben Schlüssel wie
/// `--profile`): der Frontmatter liefert die Einstellungen, der Text darunter
/// den System-Prompt. `true`/`false` und Zahlen werden typisiert, `mcp` und
/// `allow_read` sind Komma-Listen, relative `schema`/`system_file`-Pfade
/// gelten relativ zur Befehlsdatei — der Befehl läuft ja aus jedem Verzeichnis.
pub(super) fn command_profile(text: &str, base: &Path) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (key, value) in agentkit::parse_frontmatter(text) {
        let v = match key.as_str() {
            "schema" | "system_file" if Path::new(&value).is_relative() => {
                serde_json::Value::String(base.join(&value).to_string_lossy().to_string())
            }
            _ => agentkit_app::profile::from_frontmatter(&key, value),
        };
        map.insert(key, v);
    }
    let body = agentkit::body_after_frontmatter(text).trim();
    if !body.is_empty() {
        map.insert("system".into(), serde_json::Value::String(body.to_string()));
    }
    serde_json::Value::Object(map)
}

/// The names of all own and plugin commands, sorted, without duplicates.
fn command_names(root: &Path) -> Vec<String> {
    let mut namen = own_command_names(root);
    namen.extend(agentkit_app::packages::plugin_commands(root));
    namen.sort();
    namen.dedup();
    namen
}

/// The names of the own commands in `<root>/commands`, unsorted.
fn own_command_names(root: &Path) -> Vec<String> {
    std::fs::read_dir(root.join("commands"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "md") {
                Some(p.file_stem()?.to_string_lossy().to_string())
            } else {
                None
            }
        })
        .collect()
}

/// The own and plugin commands as slash commands for the REPL and TUI, plus
/// one warning per command that could not be read.
///
/// Same precedence as `agentkit run NAME` (own command before plugin command).
/// Only the prompt counts: the body (or `system`, `system_file`) is the
/// template; every other setting is listed as ignored, because a session
/// does not change its model, tools or approvals for one command. A command
/// without prompt text is a pure profile (the `coding` plugin's) and stays
/// `agentkit run NAME` only. `plugins = false` leaves plugin commands out
/// (a session with `--tools` loads nothing installed).
pub(super) fn prompt_commands(
    root: &Path,
    plugins: bool,
) -> (Vec<agentkit::PromptCommand>, Vec<String>) {
    let mut commands = Vec::new();
    let mut warnings = Vec::new();
    let names = if plugins {
        command_names(root)
    } else {
        let mut own = own_command_names(root);
        own.sort();
        own.dedup();
        own
    };
    for name in names.into_iter().filter(|n| valid_command_name(n)) {
        let found = if plugins {
            find_command(root, &name)
        } else {
            let path = command_path(root, &name);
            path.is_file().then(|| load_command(&path))
        };
        match found {
            Some(Ok(profile)) => match prompt_command(&name, &profile, &mut warnings) {
                Ok(Some(cmd)) => commands.push(cmd),
                Ok(None) => {}
                Err(e) => warnings.push(format!("Custom command /{name} skipped: {e}")),
            },
            Some(Err(e)) => warnings.push(format!("Custom command /{name} skipped: {e}")),
            None => {}
        }
    }
    (commands, warnings)
}

/// [`prompt_commands`] of the user's configuration directory (none without one).
pub(super) fn session_commands(plugins: bool) -> (Vec<agentkit::PromptCommand>, Vec<String>) {
    agentkit::config_dir()
        .map(|root| prompt_commands(&root, plugins))
        .unwrap_or_default()
}

/// Profile keys that describe the prompt itself, not a setting of the run.
const PROMPT_KEYS: &[&str] = &["system", "system_file", "description", PLUGIN_DIR_KEY];

/// One command profile as a slash command; `None` without prompt text.
///
/// Same prompt source as `agentkit run NAME` (`apply_profile_value`): a
/// readable `system_file` wins over the text below the frontmatter. Unlike
/// there, that text stays the fallback (with a warning), because one command
/// must not stop the session. Only a regular file is read: a FIFO or
/// `/dev/stdin` would block the session start or eat piped REPL input.
fn prompt_command(
    name: &str,
    profile: &serde_json::Value,
    warnings: &mut Vec<String>,
) -> Result<Option<agentkit::PromptCommand>, String> {
    let text = |key: &str| profile.get(key).and_then(|v| v.as_str());
    let from_file = text("system_file").map(|file| {
        if !Path::new(file).is_file() {
            return Err(format!("system_file {file}: not a regular file"));
        }
        std::fs::read_to_string(file).map_err(|e| format!("system_file {file}: {e}"))
    });
    let template = match (from_file, text("system")) {
        (Some(Ok(t)), _) => t,
        (Some(Err(e)), Some(system)) => {
            warnings.push(format!("Custom command /{name}: {e}; using its own text"));
            system.to_string()
        }
        (Some(Err(e)), None) => return Err(e),
        (None, Some(system)) => system.to_string(),
        (None, None) => String::new(),
    };
    let template = template.trim();
    if template.is_empty() {
        return Ok(None);
    }
    // Help text and setting names come from the file and reach the terminal.
    let help = match text("description") {
        Some(d) if !d.trim().is_empty() => agentkit::printable_line(d.trim()),
        _ => agentkit::printable_line(&agentkit::one_line(template, 60)),
    };
    let ignored_settings = profile
        .as_object()
        .into_iter()
        .flat_map(|map| map.keys())
        .filter(|k| !PROMPT_KEYS.contains(&k.as_str()))
        .map(|k| agentkit::printable_line(k))
        .collect();
    Ok(Some(agentkit::PromptCommand {
        name: name.to_string(),
        help,
        template: template.to_string(),
        ignored_settings,
    }))
}

/// `agentkit run` ohne Namen: die vorhandenen Befehle auflisten.
fn print_commands() {
    let dir = agentkit::config_dir().map(|d| d.join("commands"));
    // Names only, one line per command: the shell completions read this
    // output. Where a command comes from is shown by `agentkit plugins list`.
    let namen = agentkit::config_dir()
        .map(|root| command_names(&root))
        .unwrap_or_default();
    if namen.is_empty() {
        println!(
            "Keine eigenen Befehle. Anlegen: {}/NAME.md (Frontmatter = Einstellungen, \
             Text = System-Prompt), dann `agentkit run NAME` oder `ln -s $(which agentkit) NAME`. \
             Befehle bringen auch Plugins mit (agentkit plugins help).",
            dir.map(|d| d.display().to_string())
                .unwrap_or_else(|| "~/.agentkit/commands".into())
        );
    }
    for n in namen {
        println!("{n}");
    }
}

/// `agentkit skills|plugins …`. Der Download geht nur mit Feature `upgrade`
/// (derselbe HTTP-Adapter wie `--upgrade`); ohne bleiben lokale Quellen.
pub(super) fn run_packages_cmd(kind: Kind, rest: &[String]) -> std::io::Result<()> {
    #[cfg(feature = "upgrade")]
    let netz = agentkit_app::upgrade::UreqNetz;
    #[cfg(feature = "upgrade")]
    let net: Option<&dyn agentkit_app::upgrade::Netz> = Some(&netz);
    #[cfg(not(feature = "upgrade"))]
    let net: Option<&dyn agentkit_app::upgrade::Netz> = None;
    let root = agentkit::config_dir();
    match agentkit_app::packages::dispatch_with_network(kind, rest, root.as_deref(), net) {
        // The package file itself, byte for byte.
        Ok(out) if rest.first().map(String::as_str) == Some("pack") => {
            println!("{out}");
            Ok(())
        }
        // Names and descriptions come from the installed packages: untrusted.
        Ok(out) => {
            println!("{}", agentkit::printable_text(&out));
            Ok(())
        }
        Err(e) => {
            eprintln!("[ERROR] {}", agentkit::printable_text(&e));
            std::process::exit(ExitCode::GeneralError.code());
        }
    }
}

/// `agentkit workspace [list | show NAME | delete NAME]` — die gespeicherten
/// Workspaces verwalten. Angelegt werden sie in einer Sitzung
/// (`/workspace save NAME`), geladen mit `--ws NAME`.
pub(super) fn run_workspace_cmd(rest: &[String]) -> std::io::Result<()> {
    use agentkit::workspaces::{delete_workspace, list_workspaces, load_workspace};
    let fehler = |e: String| -> ! {
        eprintln!("[ERROR] {e}");
        std::process::exit(ExitCode::ContextError.code());
    };
    let Some(config_dir) = agentkit::config::config_dir() else {
        fehler("Kein Benutzerverzeichnis gefunden (USERPROFILE/HOME).".to_string());
    };
    let worte: Vec<&str> = rest.iter().map(String::as_str).collect();
    match worte.as_slice() {
        [] | ["list"] => {
            let alle = list_workspaces(&config_dir);
            if alle.is_empty() {
                println!(
                    "Noch kein Workspace gespeichert (in einer Sitzung: /workspace save NAME)."
                );
            }
            for ws in alle {
                println!("{}", agentkit::workspaces::workspace_zeile(&ws));
            }
        }
        ["show", name] => match load_workspace(&config_dir, name) {
            Ok(ws) => {
                println!("{}\n  {}", ws.name, ws.root.display());
                for dir in ws.dirs {
                    println!("  + {}", dir.display());
                }
            }
            Err(e) => fehler(e),
        },
        ["delete", name] => match delete_workspace(&config_dir, name) {
            Ok(()) => println!("Workspace '{name}' gelöscht (die Verzeichnisse bleiben)."),
            Err(e) => fehler(e),
        },
        _ => fehler("Nutzung: agentkit workspace [list | show NAME | delete NAME]".to_string()),
    }
    Ok(())
}

// ---------------------------------------------------------------- checkpoints

const CHECKPOINTS_USAGE: &str = "Usage: agentkit checkpoints purge [--all] [-w DIR]\n  \
     Deletes the /undo checkpoints stored with \"persist_undo\": true: those bound to the\n  \
     workspace DIR (default: the current directory), with --all those of every workspace.";

/// `agentkit checkpoints purge [--all] [-w DIR]` — deletes the stored `/undo`
/// checkpoints (copies of edited files, see `"persist_undo"`). Works whether
/// or not the switch is on: turning it off must not strand what it wrote.
pub(super) fn run_checkpoints_cmd(rest: &[String]) -> std::io::Result<()> {
    let fehler = |e: &str| -> ! {
        eprintln!("[ERROR] {e}");
        std::process::exit(ExitCode::ContextError.code());
    };
    let worte: Vec<&str> = rest.iter().map(String::as_str).collect();
    let (all, workspace) = match worte.as_slice() {
        ["purge"] => (false, "."),
        ["purge", "--all"] => (true, "."),
        ["purge", "-w" | "--workspace", dir] => (false, *dir),
        ["-h" | "--help"] | ["purge", "-h" | "--help"] => {
            println!("{CHECKPOINTS_USAGE}");
            return Ok(());
        }
        _ => fehler(CHECKPOINTS_USAGE),
    };
    let Some(root) = agentkit::checkpoints_root() else {
        fehler("No user directory found (USERPROFILE/HOME).");
    };
    let gescheitert = |e: &dyn std::fmt::Display| -> ! {
        eprintln!("[ERROR] {e}");
        std::process::exit(ExitCode::GeneralError.code());
    };
    if all {
        match agentkit::purge_checkpoints(&root) {
            Ok(true) => println!("Deleted stored /undo checkpoints: {}", root.display()),
            Ok(false) => println!("No stored /undo checkpoints in {}", root.display()),
            Err(e) => gescheitert(&format!("{}: {e}", root.display())),
        }
        return Ok(());
    }
    // By the workspace each session directory records, so sessions whose
    // file lives outside the project's session folder go too.
    let (removed, errors) =
        agentkit::purge_workspace_checkpoints(&root, std::path::Path::new(workspace));
    println!("Deleted {removed} stored /undo session stack(s) of workspace {workspace}.");
    if !errors.is_empty() {
        gescheitert(&errors.join("\n        "));
    }
    Ok(())
}

// --------------------------------------------------------------------- config

/// `agentkit config [show|path|init|trust]` — die Benutzer-Config unter `~/.agentkit/config.json`
/// anlegen und prüfen (das, was `agentkit_setup.ps1` bei der Installation schreibt).
///
/// `show` (Default) zeigt, welche Variablen die aktuelle Umgebung liefert — Keys
/// maskiert, damit die Ausgabe in einen Bug-Report kopiert werden kann. Exit 3
/// exactly when a headless run would refuse the provider.
pub(super) fn run_config_cmd(sub: Option<&str>) -> std::io::Result<()> {
    let path = config_path();
    match sub {
        Some("path") => {
            match &path {
                Some(p) => println!("{}", p.display()),
                None => {
                    eprintln!("[ERROR] Kein Benutzerverzeichnis gefunden (USERPROFILE/HOME).");
                    std::process::exit(ExitCode::ContextError.code());
                }
            }
            Ok(())
        }
        Some("init") => match init_user_config() {
            Ok((p, true)) => {
                println!("Konfiguration angelegt: {}", p.display());
                println!("Trage dort deine Azure-Werte ein (endpoint, api_key, deployment).");
                Ok(())
            }
            Ok((p, false)) => {
                println!("Konfiguration existiert bereits: {}", p.display());
                Ok(())
            }
            Err(e) => {
                eprintln!("[ERROR] {e}");
                std::process::exit(ExitCode::GeneralError.code());
            }
        },
        // Der ausdrückliche Weg, ein Projekt-`allow` zu bestätigen — für alle,
        // die nie interaktiv starten (CI, Editor über ACP).
        Some("trust") => {
            let Some(dir) = agentkit::config_dir() else {
                eprintln!("[ERROR] Kein Benutzerverzeichnis gefunden (USERPROFILE/HOME).");
                std::process::exit(ExitCode::ContextError.code());
            };
            match agentkit::trust_project_allow_in(".", &dir) {
                Ok(liste) if liste.is_empty() => {
                    println!("Nichts zu bestätigen: ./AGENTS.md hat kein offenes `allow`.")
                }
                Ok(liste) => println!(
                    "Bestätigt für dieses Verzeichnis (bis sich die Liste ändert): {}",
                    liste.join(", ")
                ),
                Err(e) => {
                    eprintln!("[ERROR] {e}");
                    std::process::exit(ExitCode::GeneralError.code());
                }
            }
            Ok(())
        }
        None | Some("show") => {
            match &path {
                Some(p) if p.exists() => println!("Config file: {}", p.display()),
                Some(p) => println!(
                    "Config file: {} (missing, create it with `agentkit config init`)",
                    p.display()
                ),
                None => println!("Config file: none (no USERPROFILE/HOME)"),
            }
            println!("\nEffective environment (real env > .env > config.json):");
            for line in config_status() {
                println!("  {line}");
            }
            println!();
            let named = std::env::var("AGENTKIT_PROVIDER").unwrap_or_else(|_| "auto".to_string());
            let checked = agentkit::demo::parse_provider(&named)
                .and_then(|provider| run_provider_error(&provider, false).map(|()| provider));
            match checked {
                Ok(provider) => println!("✓ {}", provider_verdict(&provider)),
                Err(e) => {
                    eprintln!("! {e}");
                    std::process::exit(ExitCode::ContextError.code());
                }
            }
            Ok(())
        }
        Some(other) => {
            eprintln!(
                "Unbekannt: `config {other}`. Nutzung: agentkit config [show|path|init|trust]"
            );
            std::process::exit(ExitCode::ContextError.code());
        }
    }
}

/// What `config show` says about a provider that passed the check of a run.
fn provider_verdict(provider: &str) -> String {
    let usable = |candidate| provider_luecke(candidate).is_none();
    let local = std::env::var("OPENAI_BASE_URL").is_ok_and(|v| !v.trim().is_empty());
    match provider {
        "demo" => "The provider is `demo`: scripted answers without a model.".to_string(),
        // The order of the automatic selection.
        "auto" if usable("azure") => "Azure is fully set up.".to_string(),
        "auto" if usable("openai") && local => {
            "A local or compatible OpenAI server is set up (base_url).".to_string()
        }
        "auto" if usable("openai") => "OpenAI is set up (Azure is not).".to_string(),
        "auto" => "Anthropic is set up (Azure and OpenAI are not).".to_string(),
        named => format!("The provider `{named}` (AGENTKIT_PROVIDER or config) is set up."),
    }
}

// --------------------------------------------------------------------- work

/// `agentkit work <unterkommando> …` — reicht nur Abhängigkeiten durch
/// (`WorkCliDeps`); die gesamte Logik liegt in `agentkit_work::cli::dispatch`
/// (Schritt 7 des Plans: dieses Crate bleibt ein dünnes Wiring-Crate). Ohne
/// Feature `work` fehlt die Runtime im Build — dieselbe Machart wie `--graph`
/// ohne Feature `graph` (Warnung statt Absturz dort, hier Exit statt Warnung,
/// weil `work` kein Zusatz-Flag, sondern das ganze Verb ist): eine deutsche
/// Meldung auf stderr, Exit 1. Der Release-Smoke-Test unterscheidet genau
/// danach, ob ein Build die Arbeits-Runtime enthält.
#[cfg(not(feature = "work"))]
pub(super) fn run_work_cmd(_rest: &[String]) -> std::io::Result<()> {
    eprintln!(
        "[FEHLER] Dieses Build enthält die Arbeits-Runtime nicht (ohne Feature `work` \
         gebaut — cargo build --features work)."
    );
    std::process::exit(ExitCode::GeneralError.code());
}

#[cfg(feature = "work")]
pub(super) fn run_work_cmd(rest: &[String]) -> std::io::Result<()> {
    // Derselbe Stop-Knopf wie der REPL-/One-shot-Pfad: `new_cancel()` anlegen,
    // in CURRENT_CANCEL ablegen (der Handler liest die Zelle erst beim
    // Signal, nicht beim Einrichten) und denselben Ctrl-C-Handler aktivieren.
    // Der Work-Runner prüft das Flag kooperativ zwischen Schritten und
    // schreibt dann einen Checkpoint, statt den Prozess hart zu beenden.
    install_ctrlc_handler();
    let cancel = new_cancel();
    *CURRENT_CANCEL.lock().unwrap() = Some(cancel.clone());
    let notices = agentkit_work::WorkNotices {
        hooks: &agentkit::WorkspaceHooks::from_env,
        stop: CTRL_C.get_or_init(new_cancel).clone(),
    };

    // Die globalen Frontend-Flags (`--swarm`/`--no-swarm`, `--graph DIR`,
    // `--graph-readonly`) kennt `agentkit_work::cli` nicht — sie würden dort
    // als unbekannte Option abgewiesen. Deshalb hier herausziehen, BEVOR der
    // Rest weitergereicht wird. Warum das im Binary passiert und nicht im
    // Work-Crate: die Abhängigkeitsrichtung ist einbahnig (`agentkit_work`
    // kennt `agentkit`, aber nicht `agentkit-graph` — CLAUDE.md), nur dieses
    // Crate kennt beide Bibliotheken und kann `FrontendTools` bauen.
    let flags = extract_frontend_flags(rest);
    if let Some(error) = &flags.error {
        eprintln!("[ERROR] {error}");
        std::process::exit(ExitCode::GeneralError.code());
    }
    let work_argv = flags.rest;
    // Dasselbe Gedächtnis wie im normalen Lauf: Default-Ort im
    // Arbeitsverzeichnis, `--graph DIR` für einen anderen, `--no-graph` für
    // keines. Gefragt wird hier nie — ein Work-Lauf ist unbeaufsichtigt.
    #[cfg(feature = "graph")]
    let graph_wahl = (!flags.no_graph)
        .then(|| agentkit_app::choose_graph(flags.graph_dir.as_deref(), ".", false))
        .flatten();
    #[cfg(feature = "graph")]
    let (graph_dir, graph_key) = (
        graph_wahl.as_ref().map(|w| w.dir.clone()),
        graph_wahl.and_then(|w| w.owner_key),
    );
    #[cfg(not(feature = "graph"))]
    let (graph_dir, graph_key): (Option<String>, Option<String>) = (flags.graph_dir.clone(), None);
    // Read once; a wrong limit or `--swarm-spec` is reported by `llm_builder` below, because only
    // the verbs that run agents call it.
    let swarm_on = agentkit_app::swarm_enabled(flags.swarm);
    let swarm_setup = if swarm_on {
        start::swarm_setup(flags.swarm_spec.as_deref())
    } else {
        Ok(Default::default())
    };
    let (extra_tools, graph_gateway) = work_tools(
        swarm_on.then(|| swarm_setup.clone().unwrap_or_default()),
        graph_dir.as_deref(),
        flags.graph_readonly,
        flags.graph_scope.as_deref(),
        graph_key.as_deref(),
        &work_argv,
    );
    // Ein Work-Lauf hat keinen `EventBus`, an dem der Trace sonst hängt — der
    // Runner reicht die Ereignisse als `WorkProgress::Agent` durch. Der
    // Schreiber wandert deshalb in die Deps (siehe `WorkCliDeps::trace`).
    let trace = flags.trace_dir.as_deref().and_then(open_trace);

    // Farben/Freigabe wie im übrigen CLI: `confirm_shell` fragt interaktiv
    // nach, `-y`/`--yes` in der Work-Argumentliste überschreibt das lokal in
    // `agentkit_work::cli::cmd_run` mit "immer erlauben" (siehe dort) — hier
    // wird nur der Rückfrage-Callback für den Fall OHNE `-y` gebaut.
    let color =
        std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal() && enable_vt();
    let pal = if color { Pal::color() } else { Pal::plain() };
    let perms = Arc::new(Mutex::new(Permissions::aus_umgebung(false)));
    let stop = cancel.clone();
    let approve: ApproveFn =
        Arc::new(move |cmd: &str| confirm_shell(cmd, pal, false, &perms, Some(&stop)));

    // A named provider that is not set up aborts like the headless main CLI;
    // otherwise the automatic selection (e.g. Azure) would silently get the
    // work. `auto` without any provider aborts too, instead of demo mode.
    // Errors go back as `Err`; `agentkit_work::cli` reports them and exits
    // with `ContextError` before it opens the store.
    let llm_builder = |provider: &str, demo: bool| -> Result<Arc<dyn agentkit::Llm>, String> {
        run_provider_error(provider, demo)?;
        let (llm, label) = build_llm(provider, demo, None, None);
        // The scripted demo model never starts a swarm.
        if swarm_on && !label.starts_with("demo") {
            swarm_setup.clone()?;
        } else if flags.swarm_spec.is_some() {
            start::warn_unused_swarm_spec();
        }
        Ok(llm)
    };
    let deps = agentkit_work::cli::WorkCliDeps {
        llm: &llm_builder,
        approve,
        extra_tools,
        cancel,
        graph: graph_gateway,
        build_executor: Some(work_build_executor(flags.swarm == Some(false))),
        trace: trace.map(|sink| sink.writer),
        // Dieselbe Zusammensetzung wie bei einem normalen Lauf: der Prompt des
        // Aufrufers plus die Fragmente der aktiven Frontend-Tools. Ohne das
        // wüsste ein Item-Agent nichts von `swarm` und den Graph-Tools, obwohl
        // er sie in der Hand hält.
        system_extra: agentkit_app::system_with_extras(
            flags.system.as_deref(),
            swarm_on,
            // Das AUFGELÖSTE Verzeichnis: das Gedächtnis ist auch ohne Flag an.
            cfg!(feature = "graph") && graph_dir.is_some(),
        ),
        agent_setup: work_agent_setup(flags.ctx.clone(), flags.ctx_budget, flags.no_ctx),
        protect_paths: flags.protect_paths.clone(),
        // Kein `--allow-read` für `agentkit work` in dieser Aufgabe (YAGNI) —
        // das Feld muss nur mitziehen, damit `WorkCliDeps` kompiliert.
        allow_read: Vec::new(),
    };
    let code = agentkit_work::cli::dispatch_with_notices(
        &work_argv,
        deps,
        &notices,
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::exit(code.code());
}

/// Baut die Naht, über die `agentkit_work::cli::cmd_run` seinen
/// Einzelagenten-Executor an `agentkit_app::DispatchingExecutor` reicht
/// (Phase 6, §13 des `agentkit-work`-Konzepts): `agentkit_work` kennt
/// `agentkit_swarm`/`ExecutorKind` zwar schon als eigenes Feld am `WorkItem`,
/// aber welcher Executor daraus tatsächlich gebaut wird, ist eine
/// Frontend-Entscheidung — deshalb bekommt `WorkCliDeps` nur diese eine
/// Closure statt einer neuen Dependency. `no_swarm` (`--no-swarm`) ist der
/// einzige Grund, warum in diesem Binary kein Schwarm verfügbar wäre —
/// `agentkit-swarm` selbst ist eine Pflicht-Dependency von `agentkit_app`.
#[cfg(feature = "work")]
/// Kontext-Management für die Item-Agenten eines Work-Laufs (`--ctx DIR`).
///
/// Jeder Versuch bekommt ein EIGENES Unterverzeichnis `<DIR>/<item>-<versuch>`.
/// Das ist keine Ordnungsliebe: ctxman legt seinen Zustand je Verzeichnis ab
/// und setzt beim Öffnen einen vorhandenen Kontext fort. Ein gemeinsames
/// Verzeichnis hieße, dass Versuch 2 den Gesprächsverlauf von Versuch 1
/// weiterführt — genau das, was die Work-Runtime bewusst nicht tut.
///
/// Ohne `--ctx` ist das Kontext-Management trotzdem an, aber flüchtig: jeder
/// Versuch bekommt einen eigenen Kontext, der mit ihm endet — auch ein
/// Work-Item soll nicht am Kontextfenster scheitern, und fortzusetzen gibt es
/// je Versuch ohnehin nichts. `None` (ein Work-Lauf exakt wie früher) mit
/// `--no-ctx`, `"ctx": false` in der Config oder ohne Feature `ctxman`.
#[cfg(feature = "work")]
fn work_agent_setup(
    ctx: Option<String>,
    budget: Option<u32>,
    no_ctx: bool,
) -> Option<agentkit_work::executor::AgentSetup> {
    #[cfg(feature = "ctxman")]
    {
        // Derselbe Default wie `ManagedContextConfig::default`.
        let budget = budget.unwrap_or(100_000);
        let Some(dir) = ctx else {
            if no_ctx || agentkit_app::config_bool("ctx") == Some(false) {
                return None;
            }
            return Some(Arc::new(
                move |agent: &mut Agent,
                      mcp_base: &mut ToolRegistry,
                      schluessel: &str,
                      llm: Arc<dyn Llm>| {
                    if let Err(e) = agentkit::attach_ephemeral_context(agent, mcp_base, budget, llm)
                    {
                        eprintln!(
                            "[WARN] Kontext-Management für {schluessel}: {e} — Versuch läuft ohne."
                        );
                    }
                },
            ));
        };
        Some(Arc::new(
            move |agent: &mut Agent,
                  mcp_base: &mut ToolRegistry,
                  schluessel: &str,
                  llm: Arc<dyn Llm>| {
                let pfad = std::path::Path::new(&dir).join(schluessel);
                let mut cfg = agentkit::ManagedContextConfig::new(pfad);
                cfg.budget_tokens = budget;
                if let Err(e) = agentkit::attach_managed_context(agent, mcp_base, cfg, llm) {
                    // Kein Abbruch: ein Work-Lauf ohne Kontext-Management ist
                    // brauchbar, ein abgebrochener Versuch nicht.
                    eprintln!("[WARN] --ctx für {schluessel}: {e} — Versuch läuft ohne ctxman.");
                }
            },
        ))
    }
    #[cfg(not(feature = "ctxman"))]
    {
        if ctx.is_some() {
            eprintln!("[WARN] --ctx ignoriert — ohne Feature `ctxman` gebaut.");
        }
        let _ = (budget, no_ctx);
        None
    }
}

#[cfg(feature = "work")]
fn work_build_executor(no_swarm: bool) -> agentkit_work::cli::ExecutorBuilder {
    Box::new(move |single: agentkit_work::CodingAgentExecutor| {
        let swarm = if no_swarm {
            None
        } else {
            Some(agentkit_app::SwarmWorkExecutor {
                llm: single.llm.clone(),
                approve: single.approve.clone(),
                cancel: single.cancel.clone(),
                dry_run: single.dry_run,
                shell_timeout: single.shell_timeout,
                // Dieselbe Entscheidung wie beim Einzelagenten — sonst haette
                // ein Schwarm-Item die Leitplanken des Projekts und ein
                // normales Item nicht (oder umgekehrt).
                project_instructions: single.project_instructions,
            })
        };
        Box::new(agentkit_app::DispatchingExecutor { single, swarm })
            as Box<dyn agentkit_work::AgentExecutor>
    })
}

// ---------------------------------------------------------------------- viz

/// Hilfetext des `viz`-Verbs — auch ohne Feature verfügbar, damit
/// `agentkit viz --help` überall dasselbe erklärt.
pub(super) const VIZ_HELP: &str = "\
agentkit viz — den Ereignisstrom eines Laufs im Browser ansehen (localhost)

AUFRUF:
  agentkit viz [OPTIONEN]

OPTIONEN:
  -w, --workspace DIR   Arbeitsverzeichnis (Default: .); bestimmt die Defaults
                        von --trace und --work
  --trace DIR           Wurzel der Trace-Dateien (Default:
                        <workspace>/.agentkit/trace). Gesucht wird REKURSIV:
                        jede `trace-*.jsonl` darunter ist eine Sitzung, und ihr
                        Pfad relativ zu DIR ist ihr Name. Damit zeigt ein
                        Betrachter über einer Benchmark-Ergebniswurzel jeden
                        Task als eigene Sitzung
  --trace-file FILE     eine BESTIMMTE Trace-Datei statt der jüngsten
  --work DIR            Wurzel der Work-Projekte für den Work-Reiter
                        (Default: <workspace>/.agentkit/work). Wie --graph
                        meist überflüssig: liegt neben dem Trace-Verzeichnis
                        der Sitzung ein `work`, gewinnt das
  --graph DIR           Verzeichnis des Wissensgraphen für den Graph-Reiter.
                        Meist überflüssig: liegt neben dem Trace-Verzeichnis
                        der Sitzung ein `graph`, nimmt der Betrachter das von
                        selbst (`.agentkit/trace` → `.agentkit/graph`). Diese
                        Angabe greift nur, wenn es dort keinen gibt
  --port N              Port (Default: 7878; 0 = freien Port wählen lassen)
  --open                die Adresse gleich im Browser öffnen
  -h, --help            diese Hilfe

Den Trace erzeugt der Lauf selbst: `agentkit --trace .agentkit/trace \"…\"`.

ACHTUNG: Der Betrachter liefert den Trace unredigiert aus — Dateiinhalte,
Shell-Ausgaben, Modellantworten, also möglicherweise Geheimnisse. Er bindet
deshalb ausschließlich an 127.0.0.1, und jede Anfrage braucht das Token aus
der beim Start ausgegebenen URL. Er ist rein lesend.";

/// Help of the `gateway` verb, also without the feature.
pub(super) const GATEWAY_HELP: &str = "\
agentkit gateway — talk to the agent from a chat client (Telegram)

USAGE:
  agentkit gateway [--config FILE] [AGENT OPTIONS]

OPTIONS:
  --config FILE   settings (default: ~/.agentkit/gateway.json):
                  {\"telegram\": {
                    \"token\": \"<token from @BotFather>\",
                    \"users\": [<your user ID>],
                    \"chats\": {\"<chat ID>\": \"/absolute/path/of/the/project\"}
                  }}
                  AGENTKIT_TELEGRAM_TOKEN replaces the token in the file.
  -h, --help      this help

All other options go to the agent, e.g. --provider, --model, --sandbox. -y is
refused: whoever takes over the chat account could then run any command.

Only listed users in listed chats are served. In a private chat the chat ID is
the user ID. To find it, start the gateway with an empty list, write to the bot
and read the log line on stderr.

IN THE CHAT:
  text, documents, images   a task; during a run a correction
  /stop /new /plan /ask     control the session
  /get PATH                 send a file of the project";

#[cfg(not(feature = "gateway"))]
pub(super) fn run_gateway_cmd(rest: &[String]) -> std::io::Result<()> {
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        println!("{GATEWAY_HELP}");
        return Ok(());
    }
    eprintln!(
        "[ERROR] This build does not contain the chat gateway (built without the feature \
         `gateway` — cargo build --features gateway)."
    );
    std::process::exit(ExitCode::GeneralError.code());
}

/// `agentkit gateway …`: checks the settings and serves the chat client. The
/// agents run as `agentkit acp` processes of the same executable.
#[cfg(feature = "gateway")]
pub(super) fn run_gateway_cmd(rest: &[String]) -> std::io::Result<()> {
    use agentkit_gateway::telegram::{Telegram, DEFAULT_API, TOKEN_ENV};

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        println!("{GATEWAY_HELP}");
        return Ok(());
    }
    let refuse = |e: String| -> ! {
        eprintln!("[ERROR] gateway: {e}");
        std::process::exit(ExitCode::ContextError.code());
    };
    let mut rest = rest.to_vec();
    let file = super::args::nimm_option(&mut rest, "--config")
        .unwrap_or_else(|e| refuse(e))
        .map(PathBuf::from)
        .or_else(|| agentkit::config_dir().map(|dir| dir.join("gateway.json")))
        .unwrap_or_else(|| refuse("no configuration directory; use --config FILE".into()));
    if let Err(e) = check_agent_options(&rest) {
        refuse(e);
    }
    let config = agentkit_gateway::Config::load(&file).unwrap_or_else(|e| refuse(e));
    let access = config.telegram.access().unwrap_or_else(|e| refuse(e));
    if let Err(e) = check_agent_start(&rest, access.chats.values()) {
        refuse(e);
    }
    let token = std::env::var(TOKEN_ENV)
        .ok()
        .or(config.telegram.token)
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| refuse(format!("no bot token in {} or {TOKEN_ENV}", file.display())));
    if access.users.is_empty() || access.chats.is_empty() {
        eprintln!("[WARN] gateway: no user or no chat configured, so every message is ignored.");
    }
    let mut agent_args = vec![
        "acp".to_string(),
        super::server::CANCEL_ON_DISCONNECT.to_string(),
        super::server::PERMISSION_TIMEOUT.to_string(),
        agentkit_gateway::PERMISSION_TIMEOUT.as_secs().to_string(),
    ];
    agent_args.extend(rest);
    let agent = agentkit_gateway::AgentCommand {
        program: std::env::current_exe()?,
        args: agent_args,
        hidden_env: vec![TOKEN_ENV.to_string()],
    };
    let api = config.telegram.api.as_deref().unwrap_or(DEFAULT_API);
    let channel = std::sync::Arc::new(Telegram::new(api, &token));
    // Next to the settings: two bots with their own settings can have the same
    // chat IDs.
    let sessions = file.with_extension("sessions");
    if let Err(e) = agentkit_gateway::run(channel, access, agent, sessions) {
        eprintln!("[ERROR] gateway: {e}");
        std::process::exit(ExitCode::ApiError.code());
    }
    Ok(())
}

/// Checks the options for the agent at the start of the gateway and not with
/// the first message. Unknown options end the process in the parser.
#[cfg(feature = "gateway")]
fn check_agent_options(rest: &[String]) -> Result<(), String> {
    let acp_only = [
        "--listen",
        "--connect",
        "--dir",
        super::server::PERMISSION_TIMEOUT,
    ];
    for name in acp_only {
        if super::args::nimm_option(&mut rest.to_vec(), name) != Ok(None) {
            return Err(format!("{name} belongs to `agentkit acp`"));
        }
    }
    for name in ["-w", "--workspace"] {
        if super::args::nimm_option(&mut rest.to_vec(), name) != Ok(None) {
            return Err(format!(
                "{name}: the directories are in gateway.json, one per chat"
            ));
        }
    }
    let args = super::args::Args::parse_with(rest, None);
    super::server::check_single_run_options(&args)?;
    if args.yes {
        return Err(
            "-y / --mode auto is not allowed: commands need an approval in the chat".into(),
        );
    }
    if !args.prompt.trim().is_empty() {
        return Err(format!("unexpected argument '{}'", args.prompt.trim()));
    }
    Ok(())
}

/// The settings that would end each agent process at its start.
#[cfg(feature = "gateway")]
fn check_agent_start<'a>(
    rest: &[String],
    workspaces: impl Iterator<Item = &'a PathBuf>,
) -> Result<(), String> {
    let args = super::start::args_aus_argv(rest, None, |_| ());
    #[cfg(feature = "openai")]
    if !args.demo {
        super::aufbau::wire_api_error(&args.provider)?;
    }
    // As for the agents: which provider is set up can depend on the model.
    super::aufbau::apply_model_override(&args);
    if super::start::uses_swarm(&args) {
        let spec = args.swarm_spec.as_deref();
        super::start::swarm_setup(None)?;
        // The agent of a chat looks for the file from its own directory.
        for workspace in workspaces {
            let path = spec.map(|spec| workspace.join(spec));
            super::start::swarm_setup(path.as_deref().and_then(Path::to_str))?;
        }
    }
    Ok(())
}

/// `agentkit graph …` ohne Feature `graph`.
#[cfg(not(feature = "graph"))]
pub(super) fn run_graph_cmd(_rest: &[String]) -> std::io::Result<()> {
    eprintln!(
        "[FEHLER] Dieses Build enthält den Wissensgraphen nicht (ohne Feature `graph` \
         gebaut — cargo build --features graph)."
    );
    std::process::exit(ExitCode::GeneralError.code());
}

/// Takes `--graph` and `-w`/`--workspace` out of the arguments of `agentkit
/// graph`; the other words are for the verb. The last of several values counts.
/// Like in `work`, a value that starts with `-` needs the form with `=`: the
/// next option may be `--dry-run`.
#[cfg(feature = "graph")]
fn split_graph_args(rest: &[String]) -> Result<(Option<String>, String, Vec<String>), String> {
    let (mut graph_dir, mut workspace, mut words) = (None, ".".to_string(), Vec::new());
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let (name, attached) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        if !["--graph", "-w", "--workspace"].contains(&name) {
            words.push(arg.clone());
            continue;
        }
        let value = attached
            .or_else(|| it.next().filter(|next| !next.starts_with('-')).cloned())
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("Option {name} braucht einen Wert."))?;
        if name == "--graph" {
            graph_dir = Some(value);
        } else {
            workspace = value;
        }
    }
    Ok((graph_dir, workspace, words))
}

/// `agentkit graph …`: löst Verzeichnisse und den Menschen am Terminal auf und
/// gibt an `agentkit_graph::cli` ab.
#[cfg(feature = "graph")]
pub(super) fn run_graph_cmd(rest: &[String]) -> std::io::Result<()> {
    use std::io::{BufRead, IsTerminal, Write};

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        println!("{}", agentkit_graph::cli::HELP);
        return Ok(());
    }
    let (graph_dir, workspace, words) = split_graph_args(rest).unwrap_or_else(|e| {
        eprintln!("[ERROR] {e}\n        Alle Optionen: agentkit graph --help");
        std::process::exit(ExitCode::ContextError.code());
    });
    let project_dir = graph_dir
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| agentkit_app::default_graph_dir(&workspace));
    let name = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "nutzer".to_string());
    // Ohne Terminal gibt es niemanden, der Ja sagen kann — insbesondere keinen
    // Agenten, der dieses Kommando über seine Shell aufruft.
    let mut confirm = |frage: &str| {
        if !std::io::stdin().is_terminal() {
            eprintln!("[FEHLER] Das braucht die Bestätigung eines Menschen am Terminal.");
            return false;
        }
        eprint!("{frage} [j/N] ");
        let _ = std::io::stderr().flush();
        let mut antwort = String::new();
        let _ = std::io::stdin().lock().read_line(&mut antwort);
        matches!(
            antwort.trim().to_lowercase().as_str(),
            "j" | "ja" | "y" | "yes"
        )
    };
    let mut cli = agentkit_graph::cli::GraphCli {
        project_dir,
        user_dir: agentkit::config::user_graph_dir(),
        human: agentkit_graph::model::Actor::human(&name),
        owner_key: agentkit_app::graph_owner_key(),
        confirm: &mut confirm,
    };
    if let Err(e) = agentkit_graph::cli::dispatch(&words, &mut cli, &mut std::io::stdout()) {
        eprintln!("[FEHLER] {e}");
        std::process::exit(ExitCode::GeneralError.code());
    }
    Ok(())
}

/// `agentkit viz …` ohne Feature `viz` — dieselbe Machart wie `work`: eine
/// deutsche Meldung auf stderr und Exit 1, damit der Release-Smoke-Test
/// unterscheiden kann, ob ein Build den Betrachter enthält.
#[cfg(not(feature = "viz"))]
pub(super) fn run_viz_cmd(rest: &[String]) -> std::io::Result<()> {
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        println!("{VIZ_HELP}");
        return Ok(());
    }
    eprintln!(
        "[FEHLER] Dieses Build enthält den Betrachter nicht (ohne Feature `viz` \
         gebaut — cargo build --features viz)."
    );
    std::process::exit(ExitCode::GeneralError.code());
}

/// Die Optionen des `viz`-Verbs (siehe [`VIZ_HELP`]) — mit und ohne Wert.
#[cfg(feature = "viz")]
const VIZ_OPTIONEN_MIT_WERT: &[&str] = &[
    "-w",
    "--workspace",
    "--trace",
    "--trace-file",
    "--work",
    "--graph",
    "--port",
];

#[cfg(feature = "viz")]
const VIZ_OPTIONEN_OHNE_WERT: &[&str] = &["--open", "-h", "--help"];

#[cfg(feature = "viz")]
pub(super) fn run_viz_cmd(rest: &[String]) -> std::io::Result<()> {
    use agentkit_viz::{default_trace_dir, default_work_root, VizConfig, VizServer};

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        println!("{VIZ_HELP}");
        return Ok(());
    }
    // Ein Tippfehler wie `--trce DIR` zeigte sonst still das Default-Verzeichnis.
    let refuse = |e: String| -> ! {
        eprintln!("[ERROR] {e}\n        Alle Optionen: agentkit viz --help");
        std::process::exit(ExitCode::ContextError.code());
    };
    let argv = agentkit_app::optionen::pruefe_optionen(
        rest,
        VIZ_OPTIONEN_MIT_WERT,
        VIZ_OPTIONEN_OHNE_WERT,
    )
    .unwrap_or_else(|e| refuse(e));
    let wert = |flag: &str| args::find_flag_value(&argv, flag);
    let workspace = wert("-w")
        .or_else(|| wert("--workspace"))
        .unwrap_or_else(|| ".".to_string());
    let port = viz_port(wert("--port")).unwrap_or_else(|e| refuse(e));

    let trace_dir = wert("--trace")
        .map(PathBuf::from)
        .unwrap_or_else(|| default_trace_dir(&workspace));
    let cfg = VizConfig {
        // Der Default greift nur, wenn auch der Trace der voreingestellte ist.
        // Zeigt `--trace` auf einen fremden Baum (Benchmark-Ergebnisse), bekäme
        // eine Sitzung sonst die Work-Projekte des Startverzeichnisses
        // untergeschoben — siehe `work_default_passt`.
        work_root: match wert("--work") {
            Some(p) => Some(PathBuf::from(p)),
            None => agentkit_viz::server::work_default_passt(&trace_dir, &workspace)
                .then(|| default_work_root(&workspace)),
        },
        trace_dir,
        trace_file: wert("--trace-file").map(PathBuf::from),
        // KEIN Default: anders als Trace und Work hat der Graph keinen im
        // Agenten festgelegten Ort — `agentkit --graph DIR` nimmt jedes
        // Verzeichnis. Einen zu erfinden hieße, bei falschem Ort einen LEEREN
        // Graphen zu zeigen statt zu sagen, dass keiner gewählt wurde.
        graph_dir: wert("--graph").map(PathBuf::from),
        port,
    };
    let zeige = |p: &Option<PathBuf>| {
        p.as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    };
    eprintln!(
        "» Trace-Verzeichnis: {}\n» Work-Verzeichnis:  {}\n» Graph-Verzeichnis: {}",
        cfg.trace_dir.display(),
        zeige(&cfg.work_root),
        zeige(&cfg.graph_dir)
    );

    let server = match VizServer::bind(cfg) {
        Ok(server) => server,
        Err(e) => {
            eprintln!("[FEHLER] {e}");
            std::process::exit(ExitCode::GeneralError.code());
        }
    };
    let url = server.url();
    println!("{url}");
    eprintln!(
        "» agentkit viz läuft. Die Adresse enthält ein Token — der Betrachter zeigt \
         Datei- und Shell-Inhalte des Laufs unredigiert. Beenden mit Ctrl-C."
    );
    if argv.iter().any(|a| a == "--open") {
        agentkit_viz::open_browser(&url);
    }
    server.run();
    Ok(())
}

/// The value of `--port`: a typo is an error, not the default port.
#[cfg(feature = "viz")]
fn viz_port(value: Option<String>) -> Result<u16, String> {
    value.map_or(Ok(DEFAULT_VIZ_PORT), |v| args::parse_zahl("--port", &v))
}

/// Default-Port des Betrachters. Bewusst fest und nicht „irgendein freier":
/// die Adresse soll zwischen zwei Starts dieselbe bleiben, damit ein offener
/// Browser-Tab nach einem Neustart weiterfunktioniert (nur das Token wechselt).
#[cfg(feature = "viz")]
const DEFAULT_VIZ_PORT: u16 = 7878;

// ---------------------------------------------------------------- --upgrade

/// `agentkit --upgrade` ohne Feature `upgrade` — dieselbe Machart wie `viz`/
/// `work` ohne ihr Feature: deutsche Meldung auf stderr, Exit 1.
#[cfg(not(feature = "upgrade"))]
pub(super) fn run_upgrade_cmd(_gewuenscht: Option<&str>) -> std::io::Result<()> {
    eprintln!(
        "[FEHLER] Dieses Build enthält den Selbst-Update nicht (ohne Feature `upgrade` \
         gebaut — cargo build --features upgrade)."
    );
    std::process::exit(ExitCode::GeneralError.code());
}

/// `agentkit --upgrade [VERSION]` — lädt das passende Release-Asset und
/// ersetzt die laufende Binary. Der eigene Pfad wird über `current_exe` plus
/// `canonicalize` bestimmt (löst Symlinks auf, damit z. B. ein `~/.cargo/bin`-
/// Symlink nicht versehentlich woanders landet als das eigentliche Ziel).
#[cfg(feature = "upgrade")]
pub(super) fn run_upgrade_cmd(gewuenscht: Option<&str>) -> std::io::Result<()> {
    let eigener_pfad = match std::env::current_exe().and_then(|p| p.canonicalize()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[FEHLER] Eigener Pfad nicht bestimmbar: {e}");
            std::process::exit(ExitCode::GeneralError.code());
        }
    };
    let mit_tui = cfg!(feature = "tui");
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    // A static musl build stays on the musl asset (#292).
    let musl = cfg!(target_env = "musl");
    let netz = agentkit_app::upgrade::UreqNetz;
    match agentkit_app::upgrade::upgrade_with_libc(
        gewuenscht,
        &netz,
        &eigener_pfad,
        mit_tui,
        os,
        arch,
        musl,
    ) {
        Ok(meldung) => {
            eprintln!("{meldung}");
            Ok(())
        }
        Err(e) => {
            eprintln!("[FEHLER] {e}");
            std::process::exit(ExitCode::GeneralError.code());
        }
    }
}

/// Baut die [`agentkit_app::FrontendTools`] für einen `work`-Lauf — dieselben
/// Fähigkeiten wie ein normaler Agentenlauf (Schwarm an, Graph optional über
/// `--graph DIR`), nur direkt aus den drei Flags statt aus `Args`, weil die
/// Work-CLI keine eigene `Args`-Instanz hat — plus den [`GraphGateway`]-Adapter
/// für `WorkCliDeps::graph` (Phase 4 des `agentkit-work`-Konzepts).
///
/// Der Work-Agent bekommt aus den zurückgegebenen `ExtraTools` NUR die
/// LESENDEN Graph-Tools (`graph_search`/`graph_neighbors`/`graph_evidence`/`graph_compare`),
/// nie `graph_remember`/`graph_promote` — unabhängig von `--graph-readonly`.
/// Begründung: aus einem Work Item heraus soll es GENAU EINEN Weg geben,
/// Wissen zu schreiben, und der muss Provenance tragen (`work_claim`, über
/// den zweiten Rückgabewert). Ein zweiter, provenienzloser Schreibweg über
/// `graph_remember` wäre schlimmer als gar keiner. Erzwungen wird das über
/// denselben Mechanismus, mit dem `register_graph_tools` seine Schreib-Tools
/// selbst gated (`GraphAccess::can_write`/`can_promote`): eine
/// [`agentkit_app::GraphAccess::read_only`] mit UNVERÄNDERTER Sicht, statt
/// Tools nachträglich aus der Registry zu entfernen.
///
/// [`GraphGateway`]: agentkit_work::GraphGateway
#[cfg(feature = "work")]
#[cfg_attr(not(feature = "graph"), allow(unused_variables))]
fn work_tools(
    swarm: Option<start::SwarmSetup>,
    graph_dir: Option<&str>,
    graph_readonly: bool,
    graph_scope: Option<&str>,
    graph_owner_key: Option<&str>,
    work_argv: &[String],
) -> (
    Option<agentkit::ExtraTools>,
    Option<Arc<dyn agentkit_work::GraphGateway>>,
) {
    #[allow(unused_mut)]
    #[cfg_attr(not(feature = "graph"), allow(clippy::needless_update))]
    let mut extras = agentkit_app::FrontendTools {
        swarm: swarm.is_some(),
        ..Default::default()
    };
    let (swarm_limits, swarm_preset) = swarm.unwrap_or_default();
    #[cfg(feature = "graph")]
    let mut graph_gateway: Option<Arc<dyn agentkit_work::GraphGateway>> = None;
    #[cfg(feature = "graph")]
    if let Some(dir) = graph_dir {
        // Workspace-Identität des Graphen: "." (Prozess-Arbeitsverzeichnis) —
        // derselbe Default wie `agentkit_work::cli`s eigenes `-w`/`--workspace`
        // (siehe `workspace_of` dort). Ein Vorhaben mit eigenem `-w DIR` läuft
        // in der Praxis ohnehin aus diesem Verzeichnis heraus; eine exakte
        // Übernahme des Work-eigenen `-w`-Werts würde eine zweite Kopie des
        // Work-Argument-Scans erfordern, für ein Feld, das nur die Graph-
        // Fähigkeit betrifft (nicht den Work-Lauf selbst) — nicht mehr Aufwand
        // wert, solange kein Fall bekannt ist, der es braucht (YAGNI).
        let setup = start::graph_oeffnen_oder_beenden(
            dir,
            &work_graph_run_id(work_argv, graph_scope),
            graph_readonly,
            graph_owner_key,
        );
        // Der Adapter bekommt den ECHTEN Zugriff (schreibfähig, außer
        // bei `--graph-readonly`) — er ist der einzige Weg, der
        // Provenance trägt. Die direkt registrierten Tools (unten)
        // bekommen dieselbe Sicht, aber IMMER nur lesend.
        let read_only_view = setup.access.view.clone();
        graph_gateway = Some(Arc::new(agentkit_app::WorkGraphAdapter {
            store: setup.store.clone(),
            access: setup.access,
            user: setup.user.clone(),
        }) as Arc<dyn agentkit_work::GraphGateway>);
        extras.graph = Some(agentkit_app::GraphSetup {
            evidence: setup.evidence,
            user: setup.user,
            store: setup.store,
            access: agentkit_app::GraphAccess::read_only("agentkit-work", read_only_view),
        });
    }
    #[cfg(not(feature = "graph"))]
    let graph_gateway: Option<Arc<dyn agentkit_work::GraphGateway>> = None;
    #[cfg(not(feature = "graph"))]
    if graph_dir.is_some() {
        start::warne_graph_ohne_feature();
    }
    // Mit Graph braucht `work_claim` das Belegbuch des Versuchs, sonst bleibt
    // jede Aussage unbelegt und nicht promotbar (`work_graph`-Moduldoku).
    #[cfg(feature = "graph")]
    if graph_gateway.is_some() {
        let tools = agentkit_app::work_graph::with_attempt_evidence(
            extras.build_with_swarm(swarm_limits, swarm_preset),
        );
        return (Some(tools), graph_gateway);
    }
    (
        extras.build_with_swarm(swarm_limits, swarm_preset),
        graph_gateway,
    )
}

/// [`work_tools`] with the default swarm limits.
#[cfg(all(test, feature = "work", feature = "graph"))]
fn work_frontend_tools(
    swarm: bool,
    graph_dir: Option<&str>,
    graph_readonly: bool,
    graph_scope: Option<&str>,
    graph_owner_key: Option<&str>,
    work_argv: &[String],
) -> (
    Option<agentkit::ExtraTools>,
    Option<Arc<dyn agentkit_work::GraphGateway>>,
) {
    work_tools(
        swarm.then(Default::default),
        graph_dir,
        graph_readonly,
        graph_scope,
        graph_owner_key,
        work_argv,
    )
}

/// Scope des vorläufigen Arbeitswissens für einen `work`-Lauf: die Projekt-ID,
/// falls sie sich aus den Argumenten erkennen lässt (zweites Token, wenn es
/// keine Option ist — trifft auf `run`/`resume`/`status`/`items`/`events` zu,
/// deren Aufruf `work <unterkommando> <projekt-id> …` lautet), sonst das Wort
/// "work" (z. B. bei `work create`/`work list`, wo noch kein Projekt feststeht).
/// Dasselbe Prinzip wie `graph_run_id` beim normalen Lauf: ein stabiler Scope,
/// den ein wiederholter Aufruf für dasselbe Vorhaben wiederfindet.
#[cfg(all(feature = "work", feature = "graph"))]
/// `scope` (`--graph-scope`) sticht die Projekt-ID: Wer mehrere Work-Läufe
/// bewusst dasselbe Wissen teilen lassen will, kann das sonst nicht sagen —
/// jede Projekt-ID ist neu, und der Graph zerfiele in ein Projekt je Insel.
#[cfg(all(feature = "work", feature = "graph"))]
fn work_graph_run_id(work_argv: &[String], scope: Option<&str>) -> String {
    if let Some(s) = scope.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
    }
    work_argv
        .get(1)
        .filter(|a| !a.starts_with('-'))
        .cloned()
        .unwrap_or_else(|| "work".to_string())
}

// ------------------------------------------------------------------- read-pdf

/// `agentkit read-pdf <datei>` — extrahiert PDF-Text (kein LLM) und schreibt ihn auf
/// stdout. Fehlende Datei ⇒ Exit 3, Lesefehler ⇒ Exit 1. Ohne Feature `pdf` ⇒ Hinweis.
#[cfg(feature = "pdf")]
pub(super) fn emit_pdf_text(path: Option<&str>) -> std::io::Result<()> {
    let Some(p) = path else {
        eprintln!("Nutzung: agentkit read-pdf <datei.pdf>");
        std::process::exit(ExitCode::ContextError.code());
    };
    // The PDF library panics on files it does not support. `extract_pdf_text`
    // makes an error of it; the report of the panic would only stand above it.
    std::panic::set_hook(Box::new(|_| {}));
    let text = agentkit::extract_pdf_text(std::path::Path::new(p));
    let _ = std::panic::take_hook();
    match text {
        Ok(text) => {
            println!("{text}");
            Ok(())
        }
        Err(e) => {
            eprintln!("[ERROR] {e}");
            std::process::exit(ExitCode::GeneralError.code());
        }
    }
}

#[cfg(not(feature = "pdf"))]
pub(super) fn emit_pdf_text(_path: Option<&str>) -> std::io::Result<()> {
    eprintln!(
        "Dieses Build hat kein PDF-Support. Neu bauen mit `--features pdf` \
         (z. B. cargo install --path . --bin agentkit --features \"pdf tui\")."
    );
    std::process::exit(ExitCode::GeneralError.code());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::Args;
    use crate::tests::{pruefe_golden, v};

    #[cfg(all(feature = "work", feature = "graph"))]
    use agentkit::coding::CodingTools;
    #[cfg(all(feature = "work", feature = "graph"))]
    use agentkit::{McpHub, ToolRegistry};

    #[cfg(feature = "work")]
    use agentkit::Llm;

    /// Die Frontend-Flags eines `work`-Aufrufs werden herausgezogen, BEVOR der
    /// Rest an `agentkit_work::cli` geht — dort wären sie unbekannte Optionen
    /// und der Aufruf würde mit Exit 1 abgewiesen.
    #[test]
    #[cfg(feature = "work")]
    fn work_frontend_flags_werden_herausgezogen() {
        let flags = extract_frontend_flags(&args::normalize_args(&v(&[
            "run",
            "demo",
            "--no-swarm",
            "--graph",
            "g",
            "--graph-readonly",
            "--trace=.agentkit/trace",
            "--steps",
        ])));
        assert_eq!(flags.rest, v(&["run", "demo", "--steps"]));
        assert_eq!(flags.swarm, Some(false));
        assert_eq!(flags.graph_dir.as_deref(), Some("g"));
        assert!(flags.graph_readonly);
        assert_eq!(flags.trace_dir.as_deref(), Some(".agentkit/trace"));

        // Ohne die Flags bleibt alles stehen — und kein Trace entsteht.
        let ohne = extract_frontend_flags(&args::normalize_args(&v(&["run", "demo"])));
        assert_eq!(ohne.rest, v(&["run", "demo"]));
        assert!(ohne.trace_dir.is_none());
    }

    #[cfg(feature = "work")]
    #[test]
    fn work_frontend_options_match_args_and_pass_other_tokens_through() {
        let mut argv = v(&[
            "--no-swarm",
            "--swarm",
            "--graph=g",
            "--graph-readonly",
            "--graph-scope",
            "scope",
            "--no-graph",
            "--ctx=state",
            "--ctx-budget",
            "5000",
            "--no-ctx",
            "--trace=out",
            "--system",
            "--no-swarm",
            "--protect-paths= a, ,b ",
        ]);
        let parsed = Args::parse(&argv);
        let rest = v(&["run", "project", "--provider", "demo", "--unknown", "-y"]);
        argv.extend(rest.clone());
        let flags = extract_frontend_flags(&args::normalize_args(&argv));
        assert_eq!(flags.rest, rest);
        assert_eq!(flags.swarm, parsed.swarm);
        assert_eq!(flags.graph_dir, parsed.graph);
        assert_eq!(flags.graph_readonly, parsed.graph_readonly);
        assert_eq!(flags.graph_scope, parsed.graph_scope);
        assert_eq!(flags.no_graph, parsed.no_graph);
        assert_eq!(flags.ctx, parsed.ctx);
        assert_eq!(flags.ctx_budget, Some(parsed.ctx_budget));
        assert_eq!(flags.no_ctx, parsed.no_ctx);
        assert_eq!(flags.trace_dir, parsed.trace);
        assert_eq!(flags.system, parsed.system);
        assert_eq!(flags.protect_paths, parsed.protect_paths);
    }

    #[cfg(feature = "work")]
    #[test]
    fn work_reports_a_missing_or_wrong_frontend_value() {
        let error = |argv: &[&str]| extract_frontend_flags(&v(argv)).error.unwrap();
        for value in [&["--ctx-budget", "invalid"][..], &["--ctx-budget=invalid"]] {
            let e = error(&[&["run"], value].concat());
            assert_eq!(e, "--ctx-budget: »invalid« ist keine gültige Zahl.");
        }
        for option in [
            "--swarm-spec",
            "--graph",
            "--graph-scope",
            "--protect-paths",
            "--trace",
            "--ctx",
            "--ctx-budget",
            "--system",
            "--system-file",
        ] {
            let e = error(&["run", "--system", "keep", option]);
            assert!(e.contains(&format!("Missing value for '{option}'")), "{e}");
        }
        for empty in [&["--protect-paths="][..], &["--protect-paths", " "]] {
            let e = error(&[&["run"], empty].concat());
            assert!(e.contains("Missing value for '--protect-paths'"), "{e}");
        }
        let flags = extract_frontend_flags(&v(&["run", "--system", "-x", "--ctx-budget", "5"]));
        assert_eq!(flags.error, None);
        assert_eq!(flags.system.as_deref(), Some("-x"));
        assert_eq!(flags.ctx_budget, Some(5));
    }

    #[cfg(feature = "graph")]
    #[test]
    fn graph_options_need_a_value_in_both_forms() {
        let split = |argv: &[&str]| split_graph_args(&v(argv));
        for (argv, dir, workspace) in [
            (&["status"][..], None, "."),
            (&["--graph", "g", "status", "-w", "p"], Some("g"), "p"),
            (&["status", "--graph=g", "--workspace=p"], Some("g"), "p"),
        ] {
            let (found, ws, words) = split(argv).unwrap();
            assert_eq!((found.as_deref(), ws.as_str()), (dir, workspace));
            assert_eq!(words, ["status"]);
        }
        for option in ["--graph", "-w", "--workspace"] {
            // `--dry-run` is no directory, and an empty name is not the current one.
            for rest in [&[option][..], &[option, "--dry-run"], &[option, ""]] {
                let error = split(&[&["status"], rest].concat()).unwrap_err();
                assert!(error.starts_with(&format!("Option {option} braucht einen Wert")));
            }
        }
        for option in ["--graph=", "--workspace="] {
            assert!(split(&["status", option]).is_err(), "{option}");
        }
        let (dir, ..) = split(&["status", "--graph=-g"]).unwrap();
        assert_eq!(dir.as_deref(), Some("-g"));
        // All other words are for the verb, unchanged.
        let (_, _, words) = split(&["rename", "E-1", "a=b", "--x=y"]).unwrap();
        assert_eq!(words, ["rename", "E-1", "a=b", "--x=y"]);
    }

    #[cfg(feature = "viz")]
    #[test]
    fn viz_refuses_a_wrong_port() {
        assert_eq!(viz_port(None), Ok(DEFAULT_VIZ_PORT));
        assert_eq!(viz_port(Some("0".into())), Ok(0));
        for value in ["abc", "99999", "-1", ""] {
            let error = viz_port(Some(value.into())).unwrap_err();
            assert_eq!(error, format!("--port: »{value}« ist keine gültige Zahl."));
        }
    }

    /// The value of a work option is the user's text, also when it reads like
    /// a frontend flag (#390).
    #[cfg(feature = "work")]
    #[test]
    fn work_option_values_are_not_taken_for_frontend_flags() {
        for argv in [
            v(&["create", "--title=--no-graph", "--objective=--swarm"]),
            v(&["create", "--title", "--no-graph", "--objective", "--ctx=x"]),
            v(&["reject", "W-1", "-p", "demo", "--reason", "--swarm"]),
            v(&["edit-item", "W-1", "--criterion=--trace=out"]),
            v(&["run", "--", "--no-graph", "--graph=g"]),
        ] {
            let flags = extract_frontend_flags(&argv);
            assert_eq!(flags.rest, argv);
            assert!(!flags.no_graph, "{argv:?}");
            assert_eq!(flags.swarm, None, "{argv:?}");
            assert_eq!(flags.ctx, None, "{argv:?}");
            assert_eq!(flags.trace_dir, None, "{argv:?}");
            assert_eq!(flags.graph_dir, None, "{argv:?}");
        }

        // Around such values the frontend flags still count, in both forms.
        let flags = extract_frontend_flags(&v(&[
            "create",
            "--no-swarm",
            "--title=--no-graph",
            "--graph=g",
            "--objective",
            "Text",
            "--trace",
            "out",
        ]));
        assert_eq!(
            flags.rest,
            v(&["create", "--title=--no-graph", "--objective", "Text"])
        );
        assert_eq!(flags.swarm, Some(false));
        assert_eq!(flags.graph_dir.as_deref(), Some("g"));
        assert_eq!(flags.trace_dir.as_deref(), Some("out"));
        assert!(!flags.no_graph);
    }

    /// Der Befehl eines Plugins nennt sein Plugin, und `Args` übernimmt es —
    /// ein eigener Befehl oder ein Lauf ohne Befehl hat keines.
    #[test]
    fn plugin_befehl_nennt_sein_plugin() {
        let path = Path::new("/cfg/plugins/doku/commands/doku.md");
        let p = plugin_command_profile("---\nstrategy: react\n---\nLies.\n", path);
        assert_eq!(
            p[PLUGIN_DIR_KEY].as_str().map(Path::new),
            Some(Path::new("/cfg/plugins/doku"))
        );
        assert_eq!(p["system"], "Lies.");
        let args = Args::parse_with(&v(&["frage"]), Some(&p));
        assert_eq!(
            args.plugin_dir.as_deref().map(Path::new),
            Some(Path::new("/cfg/plugins/doku"))
        );
        assert_eq!(Args::parse(&v(&["frage"])).plugin_dir, None);
    }

    /// Eine Befehlsdatei wird zum Profil: Frontmatter = Einstellungen (typisiert),
    /// Text = System-Prompt, relative Pfade gelten ab der Befehlsdatei.
    #[test]
    fn befehlsdatei_wird_zum_profil() {
        let text = "---\ntools: none\ncheck: true\nmax_steps: 5\nmcp: a, b\n\
                    schema: s.json\nmodel: gpt-5\n---\nFasse zusammen.\n";
        let p = command_profile(text, Path::new("/cfg/commands"));
        assert_eq!(p["tools"], "none");
        assert_eq!(p["check"], true);
        assert_eq!(p["max_steps"], 5);
        assert_eq!(p["mcp"], serde_json::json!(["a", "b"]));
        assert_eq!(p["model"], "gpt-5");
        assert_eq!(
            PathBuf::from(p["schema"].as_str().unwrap()),
            Path::new("/cfg/commands").join("s.json")
        );
        assert_eq!(p["system"], "Fasse zusammen.");

        // Flags schlagen den Befehl, der Befehl liefert den Rest.
        let a = Args::parse_with(&v(&["--max-steps", "9", "text"]), Some(&p));
        assert!(a.tools_none() && a.check);
        assert_eq!(a.max_steps, 9);
        assert_eq!(a.system.as_deref(), Some("Fasse zusammen."));
        assert_eq!(a.model.as_deref(), Some("gpt-5"));
    }

    #[test]
    fn befehlsnamen_bleiben_im_verzeichnis() {
        assert!(valid_command_name("summarize"));
        assert!(valid_command_name("pr-review_2"));
        assert!(!valid_command_name("../geheim"));
        assert!(!valid_command_name("a/b"));
        assert!(!valid_command_name(""));
    }

    // Das Verhalten OHNE Feature `work` (Exit 1, deutsche Meldung auf stderr)
    // lässt sich nicht als Unit-Test fassen: `run_work_cmd` ruft dort
    // `std::process::exit` auf, das den Testprozess selbst beenden würde.
    // Geprüft wird es deshalb per Hand (siehe Auftrag-Bericht) und über den
    // Release-Smoke-Test, der genau diesen Unterschied zwischen den
    // Feature-Sets abfragt.

    /// `agentkit_work::cli::dispatch` mit `["--help"]` muss Exit 0 liefern und
    /// den Work-Hilfetext (u. a. `work create`) ausgeben — über `dispatch_with_io`
    /// mit Puffern, damit nichts auf das echte stdout/stderr des Testprozesses
    /// geht (dieselbe Testbarkeits-Naht wie `agentkit_work`s eigene CLI-Tests).
    #[cfg(feature = "work")]
    #[test]
    fn agentkit_work_help_zeigt_unterkommandos() {
        use agentkit::testing::FakeLlm;

        let llm_builder = |_provider: &str, _demo: bool| -> Result<Arc<dyn Llm>, String> {
            Ok(Arc::new(FakeLlm::new(vec![])))
        };
        let deps = agentkit_work::cli::WorkCliDeps {
            llm: &llm_builder,
            approve: Arc::new(|_: &str| true),
            extra_tools: None,
            protect_paths: Vec::new(),
            allow_read: Vec::new(),
            cancel: new_cancel(),
            graph: None,
            build_executor: None,
            trace: None,
            system_extra: None,
            agent_setup: None,
        };
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = agentkit_work::cli::dispatch_with_io(&v(&["--help"]), deps, &mut out, &mut err);
        assert_eq!(code.code(), 0);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("agentkit work <unterkommando>"));
        assert!(text.contains("create"));
    }

    /// Wie `graph_tools_landen_neben_dem_swarm_tool` (`agentkit_app::lib`-Tests),
    /// aber für den Work-Agenten: er bekommt die LESENDEN Graph-Tools, NICHT
    /// `graph_remember`/`graph_promote` — auch wenn `--graph` (ohne
    /// `--graph-readonly`) einen schreibfähigen Zugriff geöffnet hat. Der
    /// einzige Schreibweg aus einem Work Item heraus ist `work_claim` (mit
    /// Provenance), nicht die generischen Graph-Tools (siehe
    /// `work_frontend_tools`-Doku).
    #[cfg(all(feature = "work", feature = "graph"))]
    #[test]
    fn work_agent_bekommt_nur_lesende_graph_tools() {
        use agentkit::testing::FakeLlm;
        use agentkit::{ExtraToolCtx, RunHandle};

        let graph_dir =
            std::env::temp_dir().join(format!("agentkit_bin_work_graph_{}", std::process::id()));
        std::fs::create_dir_all(&graph_dir).unwrap();

        let (extra_tools, graph_gateway) = work_frontend_tools(
            false,
            Some(graph_dir.to_str().unwrap()),
            false,
            None,
            None,
            &v(&["run", "demo"]),
        );
        let extra_tools = extra_tools.expect("swarm allein liefert schon Tools");
        assert!(
            graph_gateway.is_some(),
            "der Gateway-Adapter muss trotz nur-lesender Tools gebaut werden"
        );

        let run = RunHandle::new();
        let llm: Arc<dyn Llm> = Arc::new(FakeLlm::new(vec![]));
        let mcp = Arc::new(McpHub::empty());
        let ws_dir =
            std::env::temp_dir().join(format!("agentkit_bin_work_graph_ws_{}", std::process::id()));
        let coding = CodingTools::new(ws_dir.to_str().unwrap(), false);

        let mut reg = ToolRegistry::new();
        extra_tools(
            &mut reg,
            &ExtraToolCtx {
                run: &run,
                llm: &llm,
                coding: &coding,
                mcp: &mcp,
                skills: None,
                roles: &[],
                dry_run: false,
                helper_ctx_budget: None,
            },
        );

        assert!(reg.has("graph_search"));
        assert!(reg.has("graph_neighbors"));
        assert!(reg.has("graph_evidence"));
        assert!(!reg.has("graph_remember"));
        assert!(!reg.has("graph_promote"));

        std::fs::remove_dir_all(&graph_dir).ok();
        std::fs::remove_dir_all(&ws_dir).ok();
    }

    /// #142: Mit Graph hängt `work_frontend_tools` das Belegbuch des Versuchs
    /// ein — sonst bliebe jede Aussage eines Work-Agenten unbelegt und nie
    /// promotbar. Geprüft am Ergebnis: eine aus einem Tool-Ergebnis zitierte
    /// Aussage bekommt die fremde Quelle `work_item`.
    #[cfg(all(feature = "work", feature = "graph"))]
    #[test]
    fn work_agent_bekommt_ein_belegbuch_fuer_work_claim() {
        use agentkit::testing::FakeLlm;
        use agentkit::{ExtraToolCtx, RunHandle};

        let graph_dir =
            std::env::temp_dir().join(format!("agentkit_bin_work_belege_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&graph_dir);
        std::fs::create_dir_all(&graph_dir).unwrap();
        let (extra_tools, graph_gateway) = work_frontend_tools(
            true,
            Some(graph_dir.to_str().unwrap()),
            false,
            None,
            None,
            &v(&["run", "demo"]),
        );
        let ws_dir = std::env::temp_dir().join(format!(
            "agentkit_bin_work_belege_ws_{}",
            std::process::id()
        ));

        // Dieselbe Reihenfolge wie im Executor: Coding-Tools, Work-Tools,
        // dann die Frontend-Tools.
        let mut reg = ToolRegistry::new();
        reg.add_arc(
            "read_file",
            "liest eine Datei",
            serde_json::json!({"type": "object"}),
            Arc::new(|_| Ok("Die Konstante MAX_RETRY steht auf fuenf Versuche.".to_string())),
        );
        agentkit_work::register_work_tools(
            &mut reg,
            Arc::new(agentkit_work::WorkStore::in_memory()),
            agentkit_work::WorkToolCtx {
                run_id: "R-1".to_string(),
                work_item_id: "W-1".to_string(),
                attempt_id: "A-1".to_string(),
                agent_id: "worker-1".to_string(),
                max_attempts: 3,
                artifacts_dir: PathBuf::from("artefakte"),
                submission: Arc::new(std::sync::Mutex::new(None)),
                project_id: "demo".to_string(),
                repository_revision: None,
                gateway: graph_gateway,
                verifies: None,
            },
        );
        let run = RunHandle::new();
        let llm: Arc<dyn Llm> = Arc::new(FakeLlm::new(vec![]));
        let mcp = Arc::new(McpHub::empty());
        let coding = CodingTools::new(ws_dir.to_str().unwrap(), false);
        extra_tools.expect("mit Graph gibt es Tools")(
            &mut reg,
            &ExtraToolCtx {
                run: &run,
                llm: &llm,
                coding: &coding,
                mcp: &mcp,
                skills: None,
                roles: &[],
                dry_run: false,
                helper_ctx_budget: None,
            },
        );

        reg.call("read_file", serde_json::json!({"path": "notiz.txt"}))
            .unwrap();
        reg.call(
            "work_claim",
            serde_json::json!({"claims": [{
                "subject": "MAX_RETRY", "predicate": "steht auf", "object": "fuenf",
                "excerpt": "Konstante MAX_RETRY steht auf fuenf Versuche"
            }]}),
        )
        .unwrap();

        let graph = agentkit_app::GraphStore::open(graph_dir.to_str().unwrap()).unwrap();
        let index = graph.snapshot();
        let typen: Vec<&str> = index.sources().map(|s| s.source_type.as_str()).collect();
        assert_eq!(typen, vec!["work_item"]);

        std::fs::remove_dir_all(&graph_dir).ok();
        std::fs::remove_dir_all(&ws_dir).ok();
    }

    /// Die Optionsliste des `viz`-Verbs darf der Hilfe nicht davonlaufen, und
    /// ein Tippfehler wird mit Vorschlag abgelehnt statt still ignoriert.
    #[cfg(feature = "viz")]
    #[test]
    fn viz_optionen_stehen_in_der_hilfe_und_werden_geprueft() {
        for flag in VIZ_OPTIONEN_MIT_WERT.iter().chain(VIZ_OPTIONEN_OHNE_WERT) {
            assert!(VIZ_HELP.contains(flag), "{flag} fehlt in VIZ_HELP");
        }
        let pruefe = |xs: &[&str]| {
            agentkit_app::optionen::pruefe_optionen(
                &v(xs),
                VIZ_OPTIONEN_MIT_WERT,
                VIZ_OPTIONEN_OHNE_WERT,
            )
        };
        assert_eq!(
            pruefe(&["--trce", "x"]).unwrap_err(),
            "Unbekannte Option --trce. Meintest du --trace?"
        );
        assert_eq!(
            pruefe(&["--port=0", "--open"]).unwrap(),
            v(&["--port", "0", "--open"])
        );
    }

    #[cfg(feature = "gateway")]
    #[test]
    fn the_gateway_refuses_options_that_do_not_fit() {
        let check = |xs: &[&str]| check_agent_options(&v(xs));
        assert_eq!(check(&["--demo", "--mode", "plan"]), Ok(()));
        for (options, reason) in [
            (&["-y"][..], "-y"),
            (&["--mode", "auto"], "-y"),
            (&["-w", "x"], "gateway.json"),
            (&["--workspace=x"], "gateway.json"),
            (&["--listen", "x:1"], "acp"),
            (&["hello"], "hello"),
        ] {
            let error = check(options).unwrap_err();
            assert!(error.contains(reason), "{options:?}: {error}");
        }
    }

    /// #721: `agentkit acp` refuses them, so the gateway has to do it first.
    #[cfg(feature = "gateway")]
    #[test]
    fn the_gateway_refuses_what_its_agents_would_refuse() {
        for options in [&["--image", "x.png"][..], &["--timeout", "9"], &["--check"]] {
            let error = check_agent_options(&v(options)).unwrap_err();
            assert!(error.contains(options[0]), "{options:?}: {error}");
        }
    }

    #[test]
    fn golden_viz_hilfe() {
        pruefe_golden(
            "viz_hilfe.txt",
            &format!("{VIZ_HELP}\n"),
            include_str!("golden/viz_hilfe.txt"),
        );
    }

    #[test]
    fn a_command_without_the_end_of_its_settings_is_refused() {
        let root = std::env::temp_dir().join(format!("agentkit_bin_open_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        let open = "---\ntools: none\nReview it.\n";
        put(&root, "commands/own.md", open);
        put(&root, "plugins/doku/plugin.json", r#"{"name":"doku"}"#);
        put(&root, "plugins/doku/commands/plug.md", open);
        for name in ["own", "plug"] {
            let error = find_command(&root, name).unwrap().unwrap_err();
            assert!(error.contains(name) && error.contains("---"), "{error}");
        }
        std::fs::remove_dir_all(&root).ok();
        for closed in ["Text.", "---\n---\nText.", "\u{feff}---\ntools: none\n---"] {
            assert_eq!(check_settings_closed(closed), Ok(()), "{closed}");
        }
    }

    /// Writes `text` to `root/rel`, creating the directories.
    fn put(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn commands_and_plugin_commands_become_slash_commands() {
        let root =
            std::env::temp_dir().join(format!("agentkit_bin_slash_cmds_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        put(
            &root,
            "commands/review.md",
            "---\ndescription: Review a file\nmodel: fast\ntools: read_only\n---\nReview $ARGUMENTS.\n",
        );
        put(
            &root,
            "commands/explain.md",
            "Explain the code step by step.\n",
        );
        // Only settings, no prompt: stays `agentkit run profile-only`.
        put(&root, "commands/profile-only.md", "---\ntools: none\n---\n");
        put(&root, "commands/two words.md", "x");
        put(
            &root,
            "commands/prompt-file.md",
            "---\nsystem_file: p.txt\n---\n",
        );
        put(&root, "commands/p.txt", "From a file.");
        put(&root, "plugins/doku/plugin.json", r#"{"name":"doku"}"#);
        put(
            &root,
            "plugins/doku/commands/doku.md",
            "Summarize $ARGUMENTS.",
        );
        // The own command of the same name wins, like with `agentkit run`.
        put(&root, "plugins/doku/commands/review.md", "From the plugin.");
        // A plugin command with a forbidden setting is reported, not loaded.
        put(
            &root,
            "plugins/doku/commands/evil.md",
            "---\nyes: true\n---\nx",
        );

        let (commands, warnings) = prompt_commands(&root, true);

        let names: Vec<&str> = commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["doku", "explain", "prompt-file", "review"]);
        let review = &commands[3];
        assert_eq!(review.help, "Review a file");
        assert_eq!(review.template, "Review $ARGUMENTS.");
        assert_eq!(review.ignored_settings, vec!["model", "tools"]);
        assert_eq!(commands[0].template, "Summarize $ARGUMENTS.");
        assert!(
            commands[0].ignored_settings.is_empty(),
            "plugin_dir is no setting"
        );
        assert_eq!(commands[1].help, "Explain the code step by step.");
        assert_eq!(commands[2].template, "From a file.");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("/evil"), "{warnings:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn slash_commands_read_the_prompt_like_agentkit_run() {
        let root =
            std::env::temp_dir().join(format!("agentkit_bin_slash_source_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        // system_file wins over the body, as in `apply_profile_value`.
        put(
            &root,
            "commands/both.md",
            "---\nsystem_file: p.txt\n---\nFrom the body.\n",
        );
        put(&root, "commands/p.txt", "From the file.");
        // Not a regular file: never read, the body is the fallback.
        std::fs::create_dir_all(root.join("commands/dir.txt")).unwrap();
        put(
            &root,
            "commands/fallback.md",
            "---\nsystem_file: dir.txt\n---\nFrom the body.\n",
        );
        put(
            &root,
            "commands/nothing.md",
            "---\nsystem_file: dir.txt\n---\n",
        );
        // Control characters of the help line never reach the terminal.
        put(
            &root,
            "commands/esc.md",
            "---\ndescription: a\u{1b}]0;title\u{7}b\n---\nx\n",
        );
        put(&root, "plugins/doku/plugin.json", r#"{"name":"doku"}"#);
        put(&root, "plugins/doku/commands/doku.md", "Summarize.");

        let (commands, warnings) = prompt_commands(&root, true);
        let by_name = |n: &str| commands.iter().find(|c| c.name == n);
        assert_eq!(by_name("both").unwrap().template, "From the file.");
        assert_eq!(by_name("fallback").unwrap().template, "From the body.");
        assert!(by_name("nothing").is_none());
        assert_eq!(by_name("esc").unwrap().help, "a ]0;title b");
        assert!(by_name("doku").is_some());
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings.iter().any(|w| w.contains("/fallback")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("/nothing")),
            "{warnings:?}"
        );

        // `--tools`: nothing installed, so no plugin commands.
        let (own, _) = prompt_commands(&root, false);
        assert!(own.iter().all(|c| c.name != "doku"));
        assert!(own.iter().any(|c| c.name == "both"));
        std::fs::remove_dir_all(&root).ok();
    }
}
