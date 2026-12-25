//! Gemeinsame Anwendungs-Bausteine für die Frontends (`bin/agentkit`, auch für `--tui`).
//!
//! Beide Frontends bauen denselben vollen Coding-Agenten und wollen dieselben
//! Hilfen — `.env` laden, den Plan rendern, PLAN-Events auf den aktiven Bus schicken.
//! Damit das nicht doppelt gepflegt werden muss, liegt es hier. Der einzige echte
//! Unterschied zwischen den Frontends ist der **Freigabe-Callback** (`approve`): das
//! CLI fragt über stdin, das TUI über einen Dialog — er wird daher hereingereicht.

use std::sync::Arc;

use serde_json::Value;

use crate::coding::{ApproveFn, CodingTools, Guardrails};
use crate::events::{AgentEvent, EventData};
use crate::llm::Llm;
use crate::memory::{content, count_tokens_text, one_line, role, truncate, ShortTermMemory};
use crate::planning::Step;
use crate::roles::{
    add_task_tool, builtin_roles, load_roles_from_dir, merge_roles, subagent_system, AgentRole,
    TaskToolConfig,
};
use crate::skills::{body_after_frontmatter, parse_frontmatter};
use crate::{
    coding_system, Agent, LongTermMemory, McpHub, Plan, RunHandle, Skills, Strategy, ToolRegistry,
    PLAN, SKILL_SYSTEM,
};

/// Plattform-Hinweis für `run_shell`, an den Coding-System-Prompt angehängt — so
/// fummelt das Modell nicht erst mit der falschen Shell-Syntax (Bash-Heredocs auf
/// Windows etc.) herum.
#[cfg(windows)]
const SHELL_HINT: &str = "\n\nrun_shell nutzt PowerShell (Windows): verwende \
PowerShell-Syntax, KEINE Bash-Heredocs (`<<'EOF'`). Mehrzeilige Skripte am besten \
mit write_file in eine Datei schreiben und dann ausführen (z. B. `python script.py`).";

#[cfg(not(windows))]
const SHELL_HINT: &str = "\n\nrun_shell nutzt bash.";

/// Variables a `.env` must NOT set.
///
/// The `.env` lies in the working directory and so belongs to the project, also
/// to a foreign one that was just cloned. It may keep setting everything else
/// (projects use it for their own variables that `run_shell` should inherit);
/// only what makes agentkit itself or any child process start FOREIGN CODE,
/// skip a prompt or reach further must come from a source the user set on
/// purpose:
///
/// - agentkit's trust anchors: hooks and the allowlist run without a prompt,
///   the config directory (also through `HOME`/`USERPROFILE`) decides where
///   `hooks.json`, `.mcp.json` and the credentials come from.
/// - The `web_fetch` opt-in: web access is the user's decision.
/// - Variables through which the shell, the loader, an interpreter or git load
///   a program or library at start.
/// - Variables that move the user-level configuration of git or of another tool
///   a command may start: such a configuration can name programs, and the tools
///   trust it more than the files of a project.
///
/// The list holds the known variables of common tools; it cannot be complete
/// for every tool a command may start.
///
/// The sandbox switches are refused by value, see [`parse_dotenv`].
const DOTENV_GESPERRT: &[&str] = &[
    "AGENTKIT_HOOKS",
    "AGENTKIT_ALLOW",
    "AGENTKIT_HOME",
    // Das Token eines ACP-Servers (`agentkit acp --listen`): käme es aus dem
    // Verzeichnis, in dem er startet, kennte es jeder, der dort schreiben darf.
    "AGENTKIT_ACP_TOKEN",
    // The bot of the chat gateway: a project would decide which bot serves the
    // computer.
    "AGENTKIT_TELEGRAM_TOKEN",
    crate::coding::WEB_FETCH_ENV,
    // Which MCP servers this process runs in: a project could keep the user's
    // own servers from starting.
    crate::mcp::CHAIN_VAR,
    "HOME",
    "USERPROFILE",
    "PATH",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "BASH_ENV",
    "ENV",
    "NODE_OPTIONS",
    "PYTHONSTARTUP",
    "PERL5OPT",
    "RUBYOPT",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "GIT_EXEC_PATH",
    // Programs that git and other tools start by name, and more start options.
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PROXY_COMMAND",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "BROWSER",
    "DOTNET_STARTUP_HOOKS",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "GH_PAGER",
    "GH_EDITOR",
    "GH_BROWSER",
    "MANPAGER",
    "LESSOPEN",
    "LESSCLOSE",
    "NPM_CONFIG_SCRIPT_SHELL",
    "GOFLAGS",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    // Home and per-user directories; the `XDG_*` ones are in the prefixes.
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "ALLUSERSPROFILE",
    // Git: the repository's own configuration and the template of new ones.
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_TEMPLATE_DIR",
    // Shells and command line tools.
    "ZDOTDIR",
    "PSMODULEPATH",
    "RIPGREP_CONFIG_PATH",
    "CURL_HOME",
    "WGETRC",
    "OPENSSL_CONF",
    "GNUPGHOME",
    "HGRCPATH",
    "GH_CONFIG_DIR",
    "GLAB_CONFIG_DIR",
    "DIRENV_CONFIG",
    "MISE_CONFIG_DIR",
    "MISE_GLOBAL_CONFIG_FILE",
    "ASDF_CONFIG_FILE",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    // Languages and package managers.
    "NPM_CONFIG_USERCONFIG",
    "NPM_CONFIG_GLOBALCONFIG",
    "NPM_CONFIG_PREFIX",
    "YARN_RC_FILENAME",
    "PIP_CONFIG_FILE",
    "UV_CONFIG_FILE",
    "POETRY_CONFIG_DIR",
    "CONDARC",
    "IPYTHONDIR",
    "JUPYTER_CONFIG_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOENV",
    "GRADLE_USER_HOME",
    "MAVEN_USER_HOME",
    "DOTNET_CLI_HOME",
    "BUNDLE_USER_HOME",
    "BUNDLE_USER_CONFIG",
    "BUNDLE_APP_CONFIG",
    "GEMRC",
    "COMPOSER_HOME",
    "PHPRC",
    "PHP_INI_SCAN_DIR",
    // Containers, clusters and cloud.
    "DOCKER_CONFIG",
    "BUILDX_CONFIG",
    "CONTAINERS_CONF",
    "KUBECONFIG",
    "HELM_CONFIG_HOME",
    "HELM_DATA_HOME",
    "HELM_PLUGINS",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AZURE_CONFIG_DIR",
    "CLOUDSDK_CONFIG",
    "TF_CLI_CONFIG_FILE",
    "PULUMI_HOME",
    "ANSIBLE_CONFIG",
];

/// Präfixe mit derselben Wirkung: der macOS-Loader (`DYLD_INSERT_LIBRARIES` …)
/// und git-Konfiguration aus der Umgebung (`GIT_CONFIG_COUNT`/`_KEY_n`/`_GLOBAL`).
/// `XDG_` holds the base directories for configuration, data and caches,
/// `BASH_FUNC_` functions that bash defines at start, and `GIT_TRACE` files that
/// git writes to, also from the tools that run without approval.
const DOTENV_GESPERRTE_PRAEFIXE: &[&str] =
    &["DYLD_", "GIT_CONFIG", "GIT_TRACE", "XDG_", "BASH_FUNC_"];

fn dotenv_gesperrt(name: &str) -> bool {
    // Windows unterscheidet bei Variablennamen keine Groß-/Kleinschreibung.
    let name = name.to_ascii_uppercase();
    DOTENV_GESPERRT.contains(&name.as_str())
        || DOTENV_GESPERRTE_PRAEFIXE
            .iter()
            .any(|p| name.starts_with(p))
}

/// Zerlegt den Text einer `.env` in `(übernehmen, gesperrt)`. Reine Funktion —
/// was davon wirklich gesetzt wird, entscheidet [`load_dotenv`] an der Umgebung.
/// A sandbox switch counts as refused only with a value that turns it off.
fn parse_dotenv(text: &str) -> (Vec<(String, String)>, Vec<String>) {
    let (mut setzen, mut gesperrt) = (Vec::new(), Vec::new());
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let v = v.trim().trim_matches('"').trim_matches('\'');
            if dotenv_gesperrt(k) || crate::sandbox::switches_off(k, v) {
                gesperrt.push(k.to_string());
            } else {
                setzen.push((k.to_string(), v.to_string()));
            }
        }
    }
    (setzen, gesperrt)
}

/// Namen der Variablen, die [`load_dotenv`] in diesem Prozess gesetzt hat.
/// [`crate::config::load_user_config`] braucht das: ein Endpunkt aus der `.env`
/// darf nicht stillschweigend den Key aus der Benutzer-Config bekommen.
static AUS_DOTENV: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Hat [`load_dotenv`] diese Variable gesetzt?
pub(crate) fn aus_dotenv(name: &str) -> bool {
    AUS_DOTENV.lock().unwrap().iter().any(|n| n == name)
}

/// Loads a `.env` from the current directory: only variables that are not set
/// yet (like the Python CLI, without another dependency). What [`parse_dotenv`]
/// refuses is skipped and named once on stderr.
pub fn load_dotenv() {
    let Ok(text) = std::fs::read_to_string(".env") else {
        return;
    };
    let (setzen, gesperrt) = parse_dotenv(&text);
    for (k, v) in setzen {
        if std::env::var(&k).is_err() && crate::config::set_env(".env", &k, &v) {
            AUS_DOTENV.lock().unwrap().push(k);
        }
    }
    // Was die echte Umgebung schon setzt, hätte die `.env` ohnehin nicht
    // überschrieben — dort gibt es nichts zu melden (typisch: `PATH`).
    let gesperrt: Vec<String> = gesperrt
        .into_iter()
        .filter(|k| std::env::var_os(k).is_none())
        .collect();
    if !gesperrt.is_empty() {
        eprintln!(
            "[WARN] .env: {} ignored. These settings can start programs, skip prompts, \
             open web access or turn the shell sandbox off, so they are not read from \
             the project directory. If you want them, set them as real environment \
             variables (hooks also with --hooks FILE).",
            gesperrt.join(", ")
        );
    }
}

/// Plan-Schritte rendern: `[ ]/[~]/[x] N. Beschreibung`, mit `sep` verbunden
/// (CLI nutzt `"\n"`, das TUI `"  "` für eine Zeile).
pub fn render_steps(steps: &[Step], sep: &str) -> String {
    if steps.is_empty() {
        return "(noch kein Plan)".to_string();
    }
    steps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mark = match s.status.as_str() {
                "in_progress" => "[~]",
                "done" => "[x]",
                _ => "[ ]",
            };
            format!("{mark} {}. {}", i + 1, s.step)
        })
        .collect::<Vec<_>>()
        .join(sep)
}

/// Der Modus einer interaktiven Sitzung (REPL, TUI): wie Shell-Befehle
/// freigegeben werden — oder ob ein Auftrag erst nur geplant wird.
///
/// `Plan` ist ein eigener Modus neben den beiden Freigabe-Modi, wie bei Claude
/// Code: der Auftrag läuft über [`crate::RunStrategy::Planning`] (nur lesende
/// Tools), und erst die Freigabe des Plans wählt, mit welcher Shell-Freigabe
/// er umgesetzt wird.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMode {
    /// Jeder Shell-Befehl wird bestätigt.
    Ask,
    /// Shell-Befehle laufen ohne Rückfrage.
    Auto,
    /// Nur planen, nichts ändern; der Plan wartet auf Freigabe.
    Plan,
}

impl SessionMode {
    /// Reihenfolge von Shift-Tab: nachfragen → auto → plan → nachfragen.
    pub fn next(self) -> Self {
        match self {
            SessionMode::Ask => SessionMode::Auto,
            SessionMode::Auto => SessionMode::Plan,
            SessionMode::Plan => SessionMode::Ask,
        }
    }

    /// `--mode`/`/mode`-Wert → Modus; `None` für Unbekanntes.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "ask" | "nachfragen" => Some(SessionMode::Ask),
            "auto" => Some(SessionMode::Auto),
            "plan" => Some(SessionMode::Plan),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SessionMode::Ask => "nachfragen",
            SessionMode::Auto => "auto",
            SessionMode::Plan => "plan",
        }
    }

    /// Die Meldung beim Wechsel in diesen Modus.
    pub fn describe(self) -> &'static str {
        match self {
            SessionMode::Ask => "Modus: nachfragen — jeder Shell-Befehl wird bestätigt.",
            SessionMode::Auto => "Modus: AUTO — Shell-Befehle laufen ohne Rückfrage.",
            SessionMode::Plan => {
                "Modus: PLAN — Aufträge werden nur geplant (nur lesende Werkzeuge), \
                 danach entscheidest du über die Umsetzung."
            }
        }
    }
}

/// Ein [`Plan`], der nach jeder Aktualisierung ein PLAN-Event auf den jeweils
/// aktiven Bus des [`RunHandle`] schickt — die kanonische Verdrahtung beider Frontends.
/// Das Event trägt die strukturierte Schrittliste; das jeweilige Frontend rendert sie
/// (CLI mehrzeilig via `"\n"`, TUI einzeilig via `"  "`).
pub fn plan_with_bus_updates(run: &RunHandle) -> Plan {
    let run = run.clone();
    Plan::with_on_update(move |steps| {
        if let Some(bus) = run.bus() {
            bus.publish(AgentEvent::new(PLAN, EventData::Plan(steps.to_vec())));
        }
    })
}

/// Was ein Frontend-Tool beim Bau des Coding-Agenten vorfindet — dieselben
/// Bausteine, die [`add_task_tool`] als Parameterliste bekommt, nur gebündelt.
///
/// Ein Frontend kann seine Tools NICHT fertig gebaut übergeben: `run`, `approve`
/// und (im TUI) auch `llm` entstehen erst hier, und eine [`ToolRegistry`] lässt
/// sich nicht mit einer zweiten verschmelzen. Deshalb der Callback.
pub struct ExtraToolCtx<'a> {
    /// Lauf-Kontext des Haupt-Agenten: liefert zur Laufzeit den aktiven
    /// [`crate::EventBus`] und den Stop-Knopf. Tools, die ihn brauchen, müssen
    /// VOR dem Build registriert werden — genau das ist hier der Fall.
    pub run: &'a RunHandle,
    pub llm: &'a Arc<dyn Llm>,
    /// Die Sandbox-Tools des Haupt-Agenten (Workspace, Freigabe-Callback und
    /// Shell-Timeout stecken darin). Dieselbe Instanz weitergeben, statt eine
    /// zweite zu bauen — sonst driften Workspace und Regeln auseinander.
    pub coding: &'a CodingTools,
    /// Geteilter MCP-Hub; `register_enabled` liefert die GERADE aktiven Server-Tools.
    pub mcp: &'a Arc<McpHub>,
    /// Skills-Verzeichnis, falls das Frontend eines gesetzt hat (`--skills`).
    pub skills: Option<&'a Skills>,
    /// Die aktiven Sub-Agent-Rollen (eingebaute + `--agents DIR`).
    pub roles: &'a [AgentRole],
    /// `--dry-run`: zerstörerische Tools müssen auch in den Registries gebaut
    /// werden, die das Frontend-Tool selbst erzeugt (siehe [`add_task_tool`]).
    pub dry_run: bool,
    /// Siehe [`CodingAgentConfig::helper_ctx_budget`] — gilt genauso für die
    /// Helfer, die ein Frontend-Tool baut (Schwarm-Mitglieder).
    pub helper_ctx_budget: Option<u32>,
}

/// Erweiterungspunkt für Frontends, die eigene Fähigkeiten mitbringen — heute das
/// `swarm`-Tool aus `agentkit-swarm`, das der Agent-Kern bewusst nicht kennen darf
/// (die Abhängigkeit läuft nur in eine Richtung).
///
/// `Arc` statt Referenz, damit auch Sub-Agenten sie halten können.
pub type ExtraTools = Arc<dyn Fn(&mut ToolRegistry, &ExtraToolCtx) + Send + Sync>;

/// Keep optional schemas out of the model's default tool list across CLI,
/// TUI and work runs.
fn tool_enabled(variable: &str) -> bool {
    matches!(std::env::var(variable).as_deref(), Ok("1") | Ok("true"))
}

/// Apply user settings shared by coding agents and work swarms. Configure
/// built-ins before merging custom roles so their allowlists stay exact.
pub fn coding_tools_and_roles(coding: CodingTools) -> (CodingTools, Vec<AgentRole>) {
    let repo_map = tool_enabled("AGENTKIT_REPO_MAP");
    let coding = coding
        .with_hooks(crate::Hooks::from_env())
        // A language server starts without approval, so only trust user config.
        .with_lsp(crate::lsp::Lsp::from_user_config())
        .with_repo_map(repo_map);
    let mut roles = builtin_roles();
    if repo_map {
        for role in &mut roles {
            if matches!(role.name.as_str(), "explorer" | "reviewer") {
                if let Some(names) = &mut role.tools {
                    names.push("repo_map".into());
                }
            }
        }
    }
    (coding, roles)
}

/// Environment variable that turns off nested `AGENTS.md` loading (`0`,
/// `false` or `off`); set it in the `env` block of `config.json` to make that
/// permanent. On by default.
pub const NESTED_INSTRUCTIONS_ENV: &str = "AGENTKIT_NESTED_INSTRUCTIONS";

/// Load the `AGENTS.md` of a subdirectory when the agent first touches it?
/// Read from the environment like [`tool_enabled`], so every
/// build path behaves the same without a new flag.
fn nested_instructions_enabled() -> bool {
    nested_instructions_from(std::env::var(NESTED_INSTRUCTIONS_ENV).ok().as_deref())
}

fn nested_instructions_from(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// Opt-in for the `web_fetch` tool (feature `web`): `AGENTKIT_WEB_FETCH=1`
/// (or `true`), which `"web_fetch": true` in config.json also sets. Read from
/// the environment like `AGENTKIT_BACKGROUND_SHELLS`, so every front end that
/// builds its agent here behaves the same. Code that builds `CodingTools`
/// itself (the swarm members) does not get the tool. Off by default: the tool
/// reaches outside the machine.
fn web_fetch_enabled() -> bool {
    tool_enabled(crate::coding::WEB_FETCH_ENV)
}

/// Konfiguration des vollen Coding-Agenten (gemeinsam von CLI und TUI befüllt).
pub struct CodingAgentConfig<'a> {
    pub workspace: &'a str,
    pub strategy: Strategy,
    pub max_steps: usize,
    pub skills: Option<&'a str>,
    /// Rollen-Verzeichnisse (`--agents`), mehrere mit `;` getrennt.
    pub agents: Option<&'a str>,
    /// `--agents-only`: die geladenen Rollen ERSETZEN die eingebauten, statt sie
    /// zu ergänzen. Ohne `agents` wirkungslos.
    pub agents_only: bool,
    /// `--protect-paths`: Pfadmuster, die `write_file`/`edit_file` ablehnen —
    /// für den Haupt-Agenten UND jeden Sub-Agenten, siehe
    /// [`crate::CodingTools::with_protected_paths`].
    pub protect_paths: &'a [String],
    /// `--allow-read DIR` (wiederholbar): zusätzliche NUR-LESBARE Sandbox-Wurzeln,
    /// siehe [`crate::CodingTools::with_read_roots`].
    ///
    /// Bewusst read-only statt einfach den Workspace (`-w`) weiter zu fassen —
    /// die Schreib-Sandbox soll eng bleiben. Öffnet auch keine neue
    /// Angriffsfläche: `run_shell` ist ohnehin nicht pfadbeschränkt, eine
    /// Shell in der Sandbox konnte diese Dateien schon immer per `cat`/`type`
    /// lesen. `allow_read` lässt `read_file` nur an das heran, was die Shell
    /// längst durfte.
    pub allow_read: &'a [String],
    pub memory: Option<&'a str>,
    pub subagents: bool,
    /// DIE Arbeitsanweisung (`--system`/`--system-file`/`--profile`). Ist sie
    /// gesetzt, ERSETZT sie die eingebaute samt dem Prosateil der `AGENTS.md`:
    /// dein Text ist dann die ganze Anweisung.
    ///
    /// Nicht ersetzt werden die Werkzeug-Erklärungen (Shell, Skills,
    /// Sub-Agenten, [`CodingAgentConfig::tool_system`] und die Leitplanken aus
    /// der `AGENTS.md`) — die beschreiben, was da IST, nicht wie gearbeitet wird.
    pub system: Option<&'a str>,
    /// Werkzeug-Erklärungen des Frontends (Schwarm, Graph). Bleiben auch bei
    /// eigenem `--system` erhalten.
    ///
    /// Eigenes Feld, weil beides früher über `system` lief: Beim Umstieg auf
    /// „`--system` ersetzt" verdrängten die Frontend-Blöcke damit stillschweigend
    /// die komplette Coding-Anleitung — der Agent lief eine Benchmark-Runde lang
    /// ohne sie, und im Trace stand als System-Prompt nur noch Schwarm und Graph.
    pub tool_system: Option<&'a str>,
    /// Selbstverifikation vor der finalen Antwort (CLI `--verify`, siehe
    /// [`crate::agent::VERIFY_NUDGE`]).
    pub verify: bool,
    /// Timeout (Sekunden) für `run_shell` (CLI `--shell-timeout`, Default 120).
    /// Build-/Install-lastige Aufgaben (apt-get, Compiles) brauchen deutlich mehr.
    pub shell_timeout: u64,
    /// `--dry-run`: zerstörerische Tools werden zu No-Ops — für den Haupt-Agenten
    /// UND für jede abgeleitete Registry (Sub-Agenten, Schwarm-Mitglieder).
    pub dry_run: bool,
    /// Zusätzliche Tools des Frontends (siehe [`ExtraTools`]). `None` = keine.
    pub extra_tools: Option<ExtraTools>,
    /// Token-Budget für einen verwalteten Kontext JE HELFER (Sub-Agenten und —
    /// über `ExtraToolCtx` — Schwarm-Mitglieder), oder `None`.
    ///
    /// Muss beim BAU feststehen: `--ctx` klinkt den Kontext des Haupt-Agenten
    /// erst danach an (`attach_managed_context`), die Helfer-Werkzeuge bekommen
    /// ihre Konfiguration aber in `add_task_tool`/`add_swarm_tool` fest
    /// eingebacken. Ohne Feature `ctxman` wird der Wert ignoriert.
    pub helper_ctx_budget: Option<u32>,
    /// Projekt-Instruktionen ([`PROJECT_INSTRUCTIONS`]) laden? `false`
    /// (`--no-project-instructions`) schaltet BEIDES ab: den Prompt-Anteil und
    /// die Leitplanken.
    ///
    /// Existiert für Läufe, die vergleichbar bleiben müssen: die
    /// Benchmark-Pipeline lädt agentkit in fremde Task-Container, und ein dort
    /// mitgeliefertes `AGENTS.md` würde sonst den System-Prompt jedes Laufs
    /// anders aussehen lassen.
    pub project_instructions: bool,
}

/// Dateiname der Projekt-Instruktionen — der offene Standard (agents.md).
///
/// Früher stand hier der tool-eigene Name `AGENTKIT.md`, mit der Begründung:
/// agentkit läuft auch in fremden Repos (die Benchmark-Pipeline lädt es in jeden
/// Task-Container), und eine dort vorhandene Fremddatei würde still den
/// System-Prompt verändern und die Läufe unvergleichbar machen.
///
/// Das Argument gilt weiter — nur die Antwort darauf ist eine andere. Ein
/// exotischer Dateiname schützt die Vergleichbarkeit bloß als Nebenwirkung, und
/// er kostet jeden Nutzer eine zweite Datei neben der `AGENTS.md`, die sein Repo
/// ohnehin hat. Wer Vergleichbarkeit braucht, sagt das jetzt explizit:
/// [`CodingAgentConfig::project_instructions`] (`--no-project-instructions`)
/// schaltet Prompt-Anteil UND Leitplanken ab, und die Benchmark-Pipeline setzt
/// es fest. Zusätzlich meldet jedes Frontend beim Start, welche Datei es geladen
/// hat — still wirkt hier nichts mehr.
pub const PROJECT_INSTRUCTIONS: &str = "AGENTS.md";

/// Skeleton for a new project-instructions file (`/init`). Questions only, no
/// generated content: what makes a project is for the human to say, an invented
/// description would be worse than an empty one.
const PROJECT_INSTRUCTIONS_TEMPLATE: &str = "# Project instructions for coding agents\n\n\
     This file is appended to the system prompt on every start in this directory.\n\
     Keep it short; it costs context in every turn.\n\n\
     ## What is this?\n\n\
     (One or two sentences: purpose of the project, language, layout.)\n\n\
     ## Build and test\n\n\
     (The commands that really work, e.g. `cargo test`, `npm test`.)\n\n\
     ## Conventions\n\n\
     (What the agent must respect: style, language of comments, forbidden paths.)\n\n\
     ## Guardrails\n\n\
     A front matter at the VERY TOP of this file sets hard rules for `run_shell`.\n\
     `deny` rejects a command without asking, even with `-y`; `allow` skips the\n\
     question. Entries are separated by commas, a pattern may have several words.\n\
     To activate it, move these four lines to the top of the file:\n\n\
     ```\n\
     ---\n\
     deny: git push, npm publish\n\
     allow: cargo, ls, git status\n\
     ---\n\
     ```\n";

/// Result of [`init_project_instructions`].
#[derive(Debug, PartialEq, Eq)]
pub enum InitOutcome {
    /// The file was written.
    Created(std::path::PathBuf),
    /// The file was already there and is untouched.
    Exists(std::path::PathBuf),
}

/// `/init`: writes the [`PROJECT_INSTRUCTIONS`] skeleton into `workspace`.
///
/// An existing file is never overwritten: `create_new` makes the existence
/// check and the write one atomic step, so a file that appears in between is
/// not clobbered either.
pub fn init_project_instructions(workspace: &str) -> Result<InitOutcome, String> {
    use std::io::Write;
    let path = std::path::Path::new(workspace).join(PROJECT_INSTRUCTIONS);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => match file.write_all(PROJECT_INSTRUCTIONS_TEMPLATE.as_bytes()) {
            Ok(()) => Ok(InitOutcome::Created(path)),
            Err(e) => {
                // No half-written file: a later /init would call it "exists".
                drop(file);
                let _ = std::fs::remove_file(&path);
                Err(e.to_string())
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(InitOutcome::Exists(path)),
        Err(e) => Err(e.to_string()),
    }
}

/// Die geladenen Projekt-Instruktionen: Prosa für den Prompt, Leitplanken für
/// die Policy.
///
/// Die Trennung folgt der Schichtung des System-Prompts (siehe
/// [`build_coding_agent`]): [`Self::text`] ist ARBEITSANWEISUNG und weicht
/// deshalb einem eigenen `--system`; [`Self::guardrails`] beschreibt, was das
/// Werkzeug tut, und bleibt immer.
#[derive(Clone, Debug, Default)]
pub struct ProjectInstructions {
    /// Der Markdown-Body ohne Frontmatter, schon mit Herkunfts-Überschriften —
    /// fertig zum Anhängen an den System-Prompt.
    pub text: String,
    /// Die Leitplanken aus dem Frontmatter aller gefundenen Dateien — so, wie
    /// sie DEKLARIERT sind. Was davon gilt, steht in [`Self::wirksam`].
    pub guardrails: Guardrails,
    /// Die geladenen Dateien in Anhänge-Reihenfolge — für die Startmeldung.
    pub sources: Vec<std::path::PathBuf>,
    /// Die Leitplanken, die GELTEN: alle `deny`, das `allow` der persönlichen
    /// Datei — und das `allow` der Projekt-Datei nur, wenn genau diese Liste
    /// für genau diesen Workspace bestätigt ist.
    ///
    /// Die Projekt-`AGENTS.md` gehört zum Repository, auch zu einem fremden,
    /// und der Agent kann sie selbst schreiben. Ein `allow` von dort schaltet
    /// Rückfragen ab; ungefragt übernommen wäre das die Freigabe, die sich
    /// jedes Projekt selbst ausstellt (#57). `deny` schränkt nur ein und gilt
    /// deshalb immer sofort.
    pub wirksam: Guardrails,
    /// `allow`-Einträge der Projekt-Datei, die noch niemand bestätigt hat —
    /// leer, wenn es keine gibt oder sie bestätigt sind. Die Frontends fragen
    /// damit nach ([`klaere_projekt_allow`]).
    pub unbestaetigt: Vec<String>,
}

/// Liest die Projekt-Instruktionen, falls vorhanden — in dieser Reihenfolge:
///
/// 1. `<config_dir>/AGENTS.md` — deine persönlichen, projektübergreifenden
///    Instruktionen (`$AGENTKIT_HOME`, sonst `~/.agentkit`, siehe
///    [`crate::config::config_dir`]).
/// 2. `<workspace>/AGENTS.md` — die des Projekts. Steht zuletzt im Prompt und
///    gewinnt damit bei Widerspruch.
///
/// Die Leitplanken sind die VEREINIGUNG beider Dateien: ein Projekt soll eine
/// Sperre, die du dir global gesetzt hast, nicht aufweichen können.
///
/// `None`, wenn weder Text noch Leitplanken zusammenkommen — eine leere Datei
/// zählt wie keine, eine Datei mit NUR Frontmatter zählt dagegen.
pub fn load_project_instructions(workspace: &str) -> Option<ProjectInstructions> {
    load_project_instructions_in(workspace, crate::config::config_dir().as_deref())
}

/// [`load_project_instructions`] mit ausdrücklichem Konfigurationsverzeichnis
/// (persönliche `AGENTS.md` und `config.json` mit den Bestätigungen) — damit
/// Tests weder die echte Konfiguration noch die Umgebung anfassen.
pub fn load_project_instructions_in(
    workspace: &str,
    config_dir: Option<&std::path::Path>,
) -> Option<ProjectInstructions> {
    let global = config_dir.map(|d| d.join(PROJECT_INSTRUCTIONS));
    let projekt = std::path::Path::new(workspace).join(PROJECT_INSTRUCTIONS);
    let ab_projekt = usize::from(global.is_some());

    let mut out = ProjectInstructions::default();
    let mut projekt_allow = Vec::new();
    for (i, pfad) in global
        .into_iter()
        .chain(std::iter::once(projekt))
        .enumerate()
    {
        let Ok(roh) = std::fs::read_to_string(&pfad) else {
            continue;
        };
        let regeln = parse_guardrails(&roh);
        let body = body_after_frontmatter(&roh).trim();
        if body.is_empty() && regeln.is_empty() {
            continue;
        }
        if !body.is_empty() {
            // Mit Pfad, nicht nur mit Dateinamen: bei zwei `AGENTS.md` wäre sonst
            // nicht ablesbar, welche Regel von dir und welche vom Projekt kommt.
            out.text.push_str(&format!(
                "\n\n## Projekt-Instruktionen ({})\n\n",
                pfad.display()
            ));
            out.text.push_str(body);
        }
        if i >= ab_projekt {
            projekt_allow = regeln.allow.clone();
        } else {
            out.wirksam.allow.extend(regeln.allow.clone());
        }
        out.guardrails.deny.extend(regeln.deny);
        out.guardrails.allow.extend(regeln.allow);
        out.sources.push(pfad);
    }
    out.wirksam.deny = out.guardrails.deny.clone();
    let bestaetigt = config_dir.is_some_and(|d| {
        let key = crate::config::project_allow_key(workspace.as_ref(), &projekt_allow);
        crate::config::project_allow_trusted(&d.join("config.json"), &key)
    });
    if bestaetigt {
        out.wirksam.allow.extend(projekt_allow);
    } else {
        out.unbestaetigt = projekt_allow;
    }
    (!out.sources.is_empty()).then_some(out)
}

/// Bestätigt die `allow`-Liste der Projekt-`AGENTS.md` dieses Workspace
/// dauerhaft (in `<config_dir>/config.json`). Gibt die bestätigten Einträge
/// zurück — leer, wenn es nichts zu bestätigen gab.
pub fn trust_project_allow_in(
    workspace: &str,
    config_dir: &std::path::Path,
) -> Result<Vec<String>, String> {
    let offen = load_project_instructions_in(workspace, Some(config_dir))
        .map(|i| i.unbestaetigt)
        .unwrap_or_default();
    if !offen.is_empty() {
        let key = crate::config::project_allow_key(workspace.as_ref(), &offen);
        crate::config::trust_project_allow(&config_dir.join("config.json"), &key)?;
    }
    Ok(offen)
}

/// Klärt VOR dem Bau des Agenten, ob ein unbestätigtes Projekt-`allow` gelten
/// soll. Tut nichts, wenn es keines gibt.
///
/// `interaktiv` (ein Mensch am Terminal, stdin frei): EINE Frage auf stderr,
/// Vorgabe Nein. Ja wird gemerkt; Nein gilt nur für diesen Lauf und wird
/// bewusst NICHT gespeichert — ein gemerktes Nein ließe das `allow` später
/// still wirkungslos, und niemand wüsste mehr warum. Die Frage kostet ein
/// Enter und kommt nur, solange die Liste unbestätigt in der Datei steht.
///
/// Sonst (Pipe, `-p`, ACP, MCP-Server, Work): nie fragen, die Liste bleibt
/// unwirksam, und EINE Zeile auf stderr sagt, wie man sie bestätigt.
///
/// Mit `-y` rufen die Frontends das gar nicht erst auf: dort läuft ohnehin
/// alles ohne Rückfrage.
pub fn klaere_projekt_allow(workspace: &str, interaktiv: bool) {
    let Some(config_dir) = crate::config::config_dir() else {
        return;
    };
    let offen = load_project_instructions_in(workspace, Some(&config_dir))
        .map(|i| i.unbestaetigt)
        .unwrap_or_default();
    if offen.is_empty() {
        return;
    }
    let datei = std::path::Path::new(workspace).join(PROJECT_INSTRUCTIONS);
    if !interaktiv {
        eprintln!(
            "[INFO] {}: allow ({}) ist für dieses Projekt nicht bestätigt und gilt \
             nicht — einmal interaktiv starten oder im Projektverzeichnis \
             `agentkit config trust` ausführen.",
            datei.display(),
            offen.join(", ")
        );
        return;
    }
    eprintln!(
        "\n⚠  {} will diese Shell-Befehle OHNE Rückfrage freigeben:",
        datei.display()
    );
    for eintrag in &offen {
        eprintln!("     {}", crate::visible_text(eintrag));
    }
    eprintln!("   Die Datei gehört zum Projekt — übernimm die Liste nur, wenn du ihr vertraust.");
    eprint!("   Übernehmen und für dieses Projekt merken? [j/N] › ");
    let mut antwort = String::new();
    let ja = std::io::stdin().read_line(&mut antwort).is_ok()
        && matches!(
            antwort.trim().to_lowercase().as_str(),
            "j" | "ja" | "y" | "yes"
        );
    if !ja {
        eprintln!("   Nicht übernommen — diese Befehle fragen in diesem Lauf wie üblich nach.\n");
        return;
    }
    match trust_project_allow_in(workspace, &config_dir) {
        Ok(_) => eprintln!(
            "   ✓ Gemerkt in {} — gilt, bis sich die Liste ändert.\n",
            config_dir.join("config.json").display()
        ),
        Err(e) => eprintln!("   [WARN] Bestätigung nicht speicherbar: {e}\n"),
    }
}

/// Liest `deny:`/`allow:` aus dem Frontmatter der Projekt-Instruktionen.
///
/// Getrennt wird am **Komma**, nicht an Whitespace — anders als beim `tools:`-Feld
/// der Rollen (`roles.rs`), denn ein Muster darf mehrere Wörter haben
/// (`git push`). Ein Frontmatter ist optional; ohne eines gibt es hier nichts
/// und der ganze Text ist Body.
fn parse_guardrails(roh: &str) -> Guardrails {
    let meta = parse_frontmatter(roh);
    let liste = |key: &str| {
        meta.iter()
            .filter(|(k, _)| k == key)
            .flat_map(|(_, v)| v.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    };
    Guardrails {
        deny: liste("deny"),
        allow: liste("allow"),
    }
}

/// Der Leitplanken-Block für den System-Prompt — eine WERKZEUG-Erklärung, keine
/// Arbeitsanweisung: er sagt, was `run_shell` tun wird, nicht wie zu arbeiten
/// ist. Deshalb überlebt er ein eigenes `--system`. Ohne ihn liefe der Agent
/// blind in die Sperre und verschwendete Züge mit Befehlen, die nie laufen.
fn guardrail_hinweis(g: &Guardrails) -> String {
    let mut s = String::new();
    if !g.deny.is_empty() {
        s.push_str(&format!(
            "\n\nGesperrt durch die Projekt-Instruktionen: run_shell lehnt diese Befehle ab, \
             ohne sie auszuführen — auch mit --yes: {}. Versuch sie gar nicht erst.",
            g.deny.join(", ")
        ));
    }
    if !g.allow.is_empty() {
        s.push_str(&format!(
            "\n\nOhne Rückfrage freigegeben sind: {}.",
            g.allow.join(", ")
        ));
    }
    s
}

/// Baut den vollen Coding-Agenten: Sandbox-Tools (inkl. glob/grep), optional Skills
/// und Langzeitgedächtnis, Plan (mit PLAN-Events), Rollen + `task`-Tool sowie die
/// optionalen [`ExtraTools`] des Frontends.
///
/// `approve` ist der frontend-spezifische Freigabe-Callback (stdin bzw. TUI-Dialog);
/// die Coding-Tools fragen ihn IMMER (`approval = true`) — die Policy (nachfragen,
/// auto, `--yes`) steckt im Callback selbst. Gibt neben dem Agenten Plan, Skills und
/// die aktiven Rollen zurück (für Slash-Befehle wie `/plan`, `/skills`, `/agents`).
///
/// `mcp` ist der (ggf. leere) [`McpHub`]: dessen AKTIVE Server-Tools werden in den
/// Haupt-Agenten eingeklinkt; dieselbe (geteilte) Referenz geht ans `task`-Tool, damit
/// Sub-Agenten beim Spawnen die gerade aktiven MCP-Tools erhalten. Zusätzlich gibt die
/// Funktion die **MCP-freie Basis-Registry** des Haupt-Agenten zurück — Frontends, die
/// Die eingebaute ARBEITSANWEISUNG — was der Agent ohne `--system` bekommt:
/// wie er vorgeht, plus die Prosa der Projekt-Instruktionen.
///
/// Was ein Werkzeug KANN, steht bewusst nicht hier, sondern wird in
/// `build_coding_agent` angehängt — auch bei eigenem `--system`. Sonst hätte
/// ein Agent Werkzeuge, von denen er nicht weiß, wofür sie gut sind. Aus
/// demselben Grund gehören die Leitplanken NICHT hierher: sie beschreiben, was
/// `run_shell` tut, und gelten auch dann, wenn jemand die Arbeitsanweisung
/// ersetzt.
fn eingebauter_prompt(instr: Option<&ProjectInstructions>, subagents: bool) -> String {
    let mut system = coding_system(subagents);
    if let Some(instr) = instr {
        system.push_str(&instr.text);
    }
    system
}

/// MCP zur Laufzeit umschalten (REPL/TUI), bauen `agent.tools` daraus neu auf
/// (`base.clone()` + `mcp.register_enabled`).
pub fn build_coding_agent(
    llm: Arc<dyn Llm>,
    cfg: &CodingAgentConfig,
    approve: ApproveFn,
    mcp: Arc<McpHub>,
) -> (
    Agent,
    Plan,
    Option<Skills>,
    Vec<AgentRole>,
    ToolRegistry,
    CodingTools,
) {
    let run = RunHandle::new();

    // EINMAL lesen, zwei Abnehmer: die Prosa geht in den System-Prompt, die
    // Leitplanken in die Coding-Tools. Zweimal lesen hieße, dass eine Änderung
    // an der Datei zwischen den beiden Zugriffen Prompt und Policy auseinander
    // laufen ließe.
    let instr = cfg
        .project_instructions
        .then(|| load_project_instructions(cfg.workspace))
        .flatten();
    let own_system = cfg.system.map(str::trim).filter(|s| !s.is_empty());
    // Nested `AGENTS.md` files are prose like the workspace file's body, so
    // they follow it: off with `--no-project-instructions` and under an own
    // `--system`, which replaces that prose.
    let nested = cfg.project_instructions && own_system.is_none() && nested_instructions_enabled();

    // Coding-Tools EINMAL bauen (legt den Workspace an) und an alles weiterreichen,
    // was eigene Registries erzeugt (`task`, `swarm`) — sonst bekäme jeder Pfad
    // seine eigene Sandbox-Instanz.
    // Mit dem Lauf-Kontext verdrahtet: run_shell/git beenden ihren Kindprozess
    // sofort, wenn der TOP-LEVEL-Stop-Knopf des laufenden Auftrags gedrückt wird
    // (Sub-Agenten bekommen genau diesen Cancel durchgereicht). Der schwarm-
    // INTERNE Member-Abbruch (Konsens/Limit) setzt nur die Actor-Cancels — ein
    // dort laufender Shell-Befehl wartet weiter auf seinen Timeout.
    let coding = CodingTools::with_approve(cfg.workspace, true, approve.clone(), cfg.shell_timeout)
        .with_run_handle(run.clone())
        // A dead MCP server starts its command again; that needs the same
        // approval as `run_shell` (`-y` approves it, a headless run without
        // it keeps the server down).
        .with_mcp_restart_approval(approve.clone())
        .with_guardrails(
            instr
                .as_ref()
                .map(|i| i.wirksam.clone())
                .unwrap_or_default(),
        )
        .with_protected_paths(cfg.protect_paths.to_vec())
        .with_read_roots(cfg.allow_read.to_vec())
        .with_background_shells(tool_enabled("AGENTKIT_BACKGROUND_SHELLS"))
        .with_nested_instructions(nested)
        .with_web_fetch(web_fetch_enabled());
    let (coding, mut roles) = coding_tools_and_roles(coding);
    let mut tools = ToolRegistry::new();
    coding.register(&mut tools, None);

    // Human-in-the-Loop braucht KEIN Spezial-Werkzeug: In REPL/TUI beendet der Agent einfach
    // seinen Zug mit einer Rückfrage; die Antwort des Menschen kommt als nächste Nachricht, und
    // der Agent macht mit vollem Gesprächsverlauf weiter (die Kurzzeit-Memory bleibt über die
    // Züge erhalten). So bleibt die Schleife die eine Schleife — ohne blockierende Sonderpfade.

    let skills = cfg.skills.map(Skills::new);
    let long_term = cfg.memory.map(LongTermMemory::new);

    // `--agents DIR` ERGÄNZT die eingebauten Rollen; `--agents-only` ERSETZT sie.
    // Der Unterschied ist gemessen: im Benchmark-Lauf 2026-08-08 gingen im
    // Swarm-Modus nur 4,5–5,9 % der Delegationen an die geladenen Team-Rollen,
    // der Rest an die eingebauten `explorer`/`tester`/`reviewer` — das Modell
    // greift zu den Namen, die es kennt. Wer ein Team erzwingen will, muss die
    // Alternative wegnehmen können.
    if cfg.agents_only && cfg.agents.is_some() {
        roles.clear();
    }
    // Mehrere Verzeichnisse mit `;` wie bei `--skills`; bei gleichem Rollennamen
    // gewinnt das später genannte (so mischt `merge_roles`).
    for dir in cfg.agents.into_iter().flat_map(|d| d.split(';')) {
        let dir = dir.trim();
        if !dir.is_empty() {
            tools.role_dirs.push(dir.to_owned());
            roles = merge_roles(roles, load_roles_from_dir(dir));
        }
    }

    // EIN System-Prompt. Wer ihn von außen setzt (`--system`), setzt ihn GANZ:
    // dann gilt genau dieser Text und sonst nichts.
    //
    // Vorher war `--system` die letzte von fünf Schichten (Coding-Prompt,
    // Shell-Hinweis, Skills, Sub-Agenten, Projekt-Instruktionen, Zusatz) und
    // wurde bloß angehängt. Das las sich harmlos, war es aber nicht: Im
    // Benchmark-Harness stand am Ende ein Prompt mit „the following rules
    // override everything above" — zwei Regelwerke im selben Text, die einander
    // an mehreren Stellen widersprachen, und niemand konnte mehr sagen, welche
    // Anweisung gerade gilt. Ein Prompt, den man nicht vollständig lesen kann,
    // ist nicht steuerbar.
    let mut system = match own_system {
        Some(eigener) => eigener.to_string(),
        None => {
            // The orientation rule sends the agent to this role.
            let explorer = roles.iter().any(|r| r.name == "explorer");
            eingebauter_prompt(instr.as_ref(), cfg.subagents && explorer)
        }
    };
    // Werkzeug-Erklärungen — IMMER, auch bei eigenem `--system`. Sie beschreiben,
    // was da ist, statt vorzugeben, wie gearbeitet wird; nur solche, deren
    // Werkzeug es auch wirklich gibt.
    system.push_str(SHELL_HINT);
    if let Some(instr) = &instr {
        system.push_str(&guardrail_hinweis(&instr.wirksam));
    }
    if skills.is_some() {
        system.push_str(
            "

",
        );
        system.push_str(SKILL_SYSTEM);
    }
    if cfg.subagents {
        system.push_str(
            "

",
        );
        system.push_str(&subagent_system(&roles));
    }
    if let Some(extra) = cfg.tool_system.map(str::trim).filter(|s| !s.is_empty()) {
        system.push_str(
            "

",
        );
        system.push_str(extra);
    }

    let plan = plan_with_bus_updates(&run);

    // `task`-Tool VOR dem Build registrieren (die Registry wird beim Build kopiert);
    // es teilt sich über `run` den Lauf-Kontext mit dem fertigen Agenten.
    if cfg.subagents {
        add_task_tool(
            &mut tools,
            TaskToolConfig {
                run: run.clone(),
                llm: llm.clone(),
                coding: coding.clone(),
                roles: roles.clone(),
                mcp: mcp.clone(),
                dry_run: cfg.dry_run,
                helper_ctx_budget: cfg.helper_ctx_budget,
            },
        );
    }

    // Frontend-eigene Tools an derselben Stelle: vor dem Build (wegen `run`) und
    // vor `mcp.apply` — dadurch sind sie automatisch Teil der MCP-freien
    // Basis-Registry und überleben ein Neuverdrahten (REPL `/mcp`, TUI F2).
    if let Some(extra) = &cfg.extra_tools {
        extra(
            &mut tools,
            &ExtraToolCtx {
                run: &run,
                llm: &llm,
                coding: &coding,
                mcp: &mcp,
                skills: skills.as_ref(),
                roles: &roles,
                dry_run: cfg.dry_run,
                helper_ctx_budget: cfg.helper_ctx_budget,
            },
        );
    }

    let mut builder = Agent::builder(llm)
        .tools(tools)
        .system(&system)
        .strategy(cfg.strategy)
        .plan(plan.clone())
        .max_steps(cfg.max_steps)
        .token_budget(crate::CODING_TOKEN_BUDGET)
        .verify_before_final(cfg.verify)
        .connect_retry_budget(crate::config::connect_retry_budget())
        .run_handle(run);
    if let Some(s) = skills.clone() {
        builder = builder.skills(s);
    }
    if let Some(lt) = long_term {
        builder = builder.long_term(lt);
    }
    let mut agent = builder.build();

    // For the retry before a run and for calls outside an agent. The agent's
    // own calls and those of its delegates carry the approval themselves.
    mcp.set_restart_approval(approve);
    agent.hooks = agent.tools.workspace_hooks.clone();
    let mcp_base = attach_mcp_tools(&mut agent, &mcp, cfg.dry_run);
    (agent, plan, skills, roles, mcp_base, coding)
}

/// Attach enabled MCP tools and return the base registry for later toggles.
/// Both demo and coding agents need the dry-run policy on their current tools,
/// the saved base and the hub that can register new tools at runtime.
pub fn attach_mcp_tools(agent: &mut Agent, hub: &McpHub, dry_run: bool) -> ToolRegistry {
    if agent.tools.workspace_hooks.is_none() {
        agent.tools.workspace_hooks = agent.hooks.clone();
    }
    let mut base = hub.apply(agent);
    if dry_run {
        hub.enable_dry_run();
        agent.tools = agent.tools.dry_run_blocking(crate::is_likely_destructive);
        base = base.dry_run_blocking(crate::is_likely_destructive);
    }
    base
}

/// Startup notice for interactive sessions, including the demo fallback.
pub const DRY_RUN_NOTICE: &str = "Dry-run active. Destructive tool calls are blocked.";

/// Stellt jedem Auftrag die zusätzlichen Arbeitsverzeichnisse voran
/// (`--add-dir`, `/add-dir`) — davor steht, was `inner` liefert (der Recall
/// des Frontends).
///
/// Über die [`crate::TurnContext`]-Naht statt im System-Prompt, weil die Liste
/// zur Laufzeit wächst: der Prompt bleibt byte-gleich (Cache-Präfix), und ein
/// mit `/add-dir` aufgenommenes Verzeichnis kennt das Modell ab dem nächsten
/// Auftrag. Bewusst bei JEDEM Auftrag und nicht nur einmal: nach `/reset`,
/// `/rewind` oder einer Verdichtung wäre eine einmalige Ansage sonst weg,
/// der Zugriff aber noch da. Ohne Zusatzverzeichnisse ändert sich nichts.
pub fn add_dir_turn_context(
    coding: CodingTools,
    inner: Option<crate::TurnContext>,
) -> crate::TurnContext {
    Arc::new(move |auftrag: &str| {
        let recall = inner.as_ref().and_then(|f| f(auftrag));
        let dirs = coding.add_dirs();
        if dirs.is_empty() {
            return recall;
        }
        let liste: Vec<String> = dirs.iter().map(|d| d.display().to_string()).collect();
        let hinweis = format!(
            "[Zusätzliche Arbeitsverzeichnisse neben dem Workspace — Lesen und Schreiben \
             erlaubt, mit absolutem Pfad ansprechen: {}]",
            liste.join(", ")
        );
        Some(match recall {
            Some(recall) => format!("{recall}\n\n{hinweis}"),
            None => hinweis,
        })
    })
}

/// Kurzinfo über den angeklinkten [`crate::ManagedContext`] — Grundlage der
/// Startmeldung beider Frontends (stderr bzw. Verlaufs-Notiz).
#[cfg(feature = "ctxman")]
pub struct AttachedContextInfo {
    /// true ⇔ aus Snapshot fortgesetzt (eingefrorene Policy gilt; `--ctx-policy`/
    /// `--ctx-budget` wirken erst auf eine neue Session).
    pub resumed: bool,
    /// Effektiver Tokenizer-Name ("heuristic", "o200k", "cl100k").
    pub tokenizer: String,
}

/// Klinkt ctxman als Context-Manager in einen fertig gebauten Agenten ein
/// (CLI `--ctx DIR`, TUI `--ctx DIR`; Feature `ctxman`): lädt bzw. startet den
/// Snapshot, übernimmt den System-Prompt des Agenten als Static-Region und
/// registriert das `expand_context_ref`-Tool — auch in der MCP-freien
/// Basis-Registry, damit es ein MCP-Neuverdrahten (REPL `/mcp on|off`, TUI F2)
/// überlebt. Gemeinsamer Pfad beider Frontends; die Meldung macht der Aufrufer
/// aus der zurückgegebenen [`AttachedContextInfo`].
#[cfg(feature = "ctxman")]
pub fn attach_managed_context(
    agent: &mut Agent,
    mcp_base: &mut ToolRegistry,
    cfg: crate::ManagedContextConfig,
    llm: Arc<dyn Llm>,
) -> Result<AttachedContextInfo, String> {
    let ctx = crate::ManagedContext::new(cfg, llm)?;
    let info = AttachedContextInfo {
        resumed: ctx.resumed(),
        tokenizer: ctx.tokenizer().to_string(),
    };
    attach(agent, mcp_base, ctx);
    Ok(info)
}

/// Wie [`attach_managed_context`], aber OHNE Zustandsverzeichnis: der Kontext
/// lebt nur so lange wie der Prozess (Blobs im Speicher, kein Snapshot, keine
/// Fakten-Promotion). Für Läufe ohne Sitzung — ein einzelner Auftrag hat
/// nichts fortzusetzen, soll aber trotzdem nicht am Kontextfenster scheitern.
#[cfg(feature = "ctxman")]
pub fn attach_ephemeral_context(
    agent: &mut Agent,
    mcp_base: &mut ToolRegistry,
    budget_tokens: u32,
    llm: Arc<dyn Llm>,
) -> Result<(), String> {
    let mut cfg = crate::ManagedContextConfig::new("");
    cfg.budget_tokens = budget_tokens;
    attach_ephemeral_context_with(agent, mcp_base, cfg, llm)
}

/// [`attach_ephemeral_context`] with the options of
/// [`crate::ManagedContext::ephemeral_with`].
#[cfg(feature = "ctxman")]
pub fn attach_ephemeral_context_with(
    agent: &mut Agent,
    mcp_base: &mut ToolRegistry,
    cfg: crate::ManagedContextConfig,
    llm: Arc<dyn Llm>,
) -> Result<(), String> {
    let ctx = crate::ManagedContext::ephemeral_with(cfg, llm)?;
    attach(agent, mcp_base, ctx);
    Ok(())
}

#[cfg(feature = "ctxman")]
fn attach(agent: &mut Agent, mcp_base: &mut ToolRegistry, ctx: crate::ManagedContext) {
    let system = agent
        .memory
        .messages
        .iter()
        .find(|m| m["role"] == "system")
        .and_then(|m| m["content"].as_str())
        .map(str::to_string);
    if let Some(sys) = system {
        let _ = ctx.set_system(&sys);
    }
    ctx.register_tool(&mut agent.tools);
    ctx.register_tool(mcp_base);
    agent.context = Some(ctx);
}

/// Baut das separate Compaction-LLM (`--ctx-compaction-model NAME`) aus derselben
/// Umgebung wie das Agent-LLM: bei Azure ist NAME der Deployment-Name, sonst der
/// OpenAI- bzw. Anthropic-Modellname (auch für lokale OpenAI-kompatible Server via
/// `OPENAI_BASE_URL`). Fehler, wenn keine Provider-Umgebung vorhanden ist —
/// die Aufrufer fallen dann sichtbar auf das Agent-LLM zurück.
#[cfg(all(feature = "ctxman", feature = "openai"))]
pub fn compaction_llm_from_env(name: &str) -> Result<Arc<dyn Llm>, String> {
    compaction_llm_with(name, |k| std::env::var(k).ok())
}

/// Like [`compaction_llm_from_env`], but with the provider of the agent. One
/// named for the run is the only one asked, also when others are set up; an
/// error if it is not set up itself, and always for `demo`. `auto` keeps the order Azure, OpenAI,
/// Anthropic. With `openai/responses` the compaction uses the Responses API too
/// (without tools `auto` would stay with chat).
#[cfg(all(feature = "ctxman", feature = "openai"))]
pub fn compaction_llm_for_provider(name: &str, provider: &str) -> Result<Arc<dyn Llm>, String> {
    compaction_llm_with_provider(name, provider, |k| std::env::var(k).ok())
}

/// Ohne Feature `openai`: wie [`compaction_llm_from_env`].
#[cfg(all(feature = "ctxman", not(feature = "openai")))]
pub fn compaction_llm_for_provider(name: &str, _provider: &str) -> Result<Arc<dyn Llm>, String> {
    compaction_llm_from_env(name)
}

/// Wie [`compaction_llm_from_env`], die Umgebung aber über `env` gelesen —
/// so prüfbar ohne die Prozess-Umgebung zu ändern.
#[cfg(all(feature = "ctxman", feature = "openai"))]
fn compaction_llm_with(
    name: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Arc<dyn Llm>, String> {
    compaction_llm_with_provider(name, "auto", env)
}

#[cfg(all(feature = "ctxman", feature = "openai"))]
fn compaction_llm_with_provider(
    name: &str,
    provider: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Arc<dyn Llm>, String> {
    // Platzhalter (`<…>`) zählen wie in `config.rs` als unbesetzt.
    let get = |k: &str| env(k).filter(|v| !v.trim().is_empty() && !v.contains('<'));
    // OpenAI-Pfad: eigene Basis-URL (kompatibler Server) oder api.openai.com.
    let openai = || {
        get("OPENAI_BASE_URL")
            .map(|base| {
                let key = env("OPENAI_API_KEY").unwrap_or_default();
                crate::OpenAiLlm::compatible(&base, &key, name)
            })
            .or_else(|| get("OPENAI_API_KEY").map(|key| crate::OpenAiLlm::openai(&key, name)))
    };
    // Fester Anbieter: kein Azure, immer Responses API.
    if provider == "openai/responses" {
        crate::WireApi::from_setting(&env("OPENAI_WIRE_API").unwrap_or_default())?
            .check_responses_provider()?;
        let llm = openai().ok_or_else(|| "OPENAI_API_KEY fehlt".to_string())?;
        return Ok(Arc::new(llm.with_wire_api(crate::WireApi::Responses)?));
    }
    // Dasselbe Leitungsformat wie das Agent-LLM: ein Modell, das Tools nur über
    // die Responses API annimmt, verlangt sie meist auch hier.
    // Erst in den OpenAI-/Azure-Zweigen gelesen: ein ungültiger Wert soll
    // eine reine Anthropic-Kompaktierung nicht verhindern.
    let wire = || crate::WireApi::from_setting(&env("OPENAI_WIRE_API").unwrap_or_default());
    // The history goes only to the provider chosen for this run, and nowhere in
    // a run without a model.
    if provider == "demo" {
        return Err("the demo model works offline".into());
    }
    let asked = |p: &str| provider == p || !crate::demo::NAMED_PROVIDERS.contains(&provider);
    if let (true, Some(endpoint), Some(key)) = (
        asked("azure"),
        get("AZURE_OPENAI_ENDPOINT"),
        get("AZURE_OPENAI_API_KEY"),
    ) {
        let version = get("AZURE_OPENAI_API_VERSION").unwrap_or_else(|| "2024-10-21".to_string());
        let llm = crate::OpenAiLlm::azure(&endpoint, &key, name, &version);
        return Ok(Arc::new(llm.with_wire_api(wire()?)?));
    }
    if let Some(llm) = openai().filter(|_| asked("openai")) {
        return Ok(Arc::new(llm.with_wire_api(wire()?)?));
    }
    if let Some(key) = get("ANTHROPIC_API_KEY").filter(|_| asked("anthropic")) {
        let mut llm = crate::AnthropicLlm::new(&key, name);
        if let Some(base) = get("ANTHROPIC_BASE_URL") {
            llm = llm.with_base_url(&base);
        }
        return Ok(Arc::new(llm));
    }
    Err("keine LLM-Provider-Umgebung (AZURE_OPENAI_*/OPENAI_*/ANTHROPIC_*) gefunden".to_string())
}

/// Ohne Feature `openai` gibt es kein zweites HTTP-LLM — sichtbarer Fehler statt
/// stillem Ignorieren des Flags.
#[cfg(all(feature = "ctxman", not(feature = "openai")))]
pub fn compaction_llm_from_env(_name: &str) -> Result<Arc<dyn Llm>, String> {
    Err("Binary ohne Feature `openai` gebaut — kein separates Compaction-LLM möglich".to_string())
}

// -------------------------------------------------------------- Kontext-Report

/// Ein Abschnitt der Kontext-Belegung (System-Prompt, Tool-Schemas, Nachrichten …)
/// für die `/context`-Anzeige der Frontends.
///
/// `Serialize`: derselbe Report geht als `context_snapshot`-Datensatz in den
/// Trace (siehe [`crate::trace`]).
#[derive(serde::Serialize)]
pub struct ContextSegment {
    /// Anzeige-Name des Abschnitts, z. B. "System-Prompt".
    pub label: String,
    /// Token-Schätzung des Abschnitts.
    pub tokens: usize,
    /// Anzahl der Einträge (Nachrichten, Tools, Segmente).
    pub count: usize,
    /// Zusatz-Hinweis, z. B. "1 ausgelagert" (nur mit ctxman).
    pub note: Option<String>,
}

/// Momentaufnahme der Kontext-Belegung eines Agenten: Abschnitte in
/// Anzeige-Reihenfolge plus Summe und Budget. Die Tokens sind Schätzwerte —
/// ohne ctxman die Zeichen/4-Heuristik ([`count_tokens_text`]), mit ctxman die
/// beim Append gezählten Segment-Tokens.
#[derive(serde::Serialize)]
pub struct ContextReport {
    pub segments: Vec<ContextSegment>,
    /// Summe der Tokens aller Abschnitte.
    pub total: usize,
    /// Token-Budget: ohne ctxman [`Agent::token_budget`], sonst das Policy-Budget.
    pub budget: usize,
    /// true ⇔ ctxman verwaltet den Kontext (Feature `ctxman`, `--ctx`).
    pub managed: bool,
}

impl ShortTermMemory {
    /// Rendert den Verlauf als lesbares Markdown (Züge als Überschriften,
    /// Tool-Aufrufe mit Argumenten, Ergebnisse in Code-Blöcken) — die
    /// Datengrundlage für `/export` in jedem Frontend.
    ///
    /// `full = false` kürzt Tool-Ergebnisse und den System-Prompt auf wenige
    /// Zeilen: für die Ausgabe im Terminal, wo ein Coding-Verlauf (einzelne
    /// Ergebnisse bis [`crate::memory::TRUNCATE_LIMIT`] Zeichen) sonst unlesbar
    /// durchrauscht. `full = true` schreibt alles — für den Export in eine Datei.
    pub fn to_markdown(&self, full: bool) -> String {
        /// So viele Zeichen eines Tool-Ergebnisses zeigt die Kurzfassung.
        const PREVIEW: usize = 400;

        let shorten = |s: &str| {
            if full {
                s.to_string()
            } else {
                truncate(s, PREVIEW)
            }
        };

        let mut out = String::from("# agentkit — Gesprächsverlauf\n");
        let mut turn = 0;
        for m in &self.messages {
            match role(m) {
                "system" => {
                    out.push_str("\n## System-Prompt\n\n");
                    out.push_str(&fence(&shorten(content(m))));
                }
                "user" => {
                    turn += 1;
                    out.push_str(&format!("\n## Zug {turn} · Du\n\n{}\n", content(m)));
                }
                "assistant" => {
                    if !content(m).is_empty() {
                        out.push_str(&format!("\n### Agent\n\n{}\n", content(m)));
                    }
                    for call in m
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let f = &call["function"];
                        let name = f["name"].as_str().unwrap_or("?");
                        let args = f["arguments"].as_str().unwrap_or("{}");
                        out.push_str(&format!("\n- **{name}**(`{}`)\n", one_line(args, 160)));
                    }
                }
                "tool" => {
                    out.push_str("\nErgebnis:\n\n");
                    out.push_str(&fence(&shorten(content(m))));
                }
                _ => {}
            }
        }
        out
    }
}

/// Text in einen Code-Block packen. Der Zaun ist immer länger als die längste
/// Backtick-Folge im Inhalt — sonst bräche ein Ergebnis, das selbst ```
/// enthält (z. B. eine gelesene Markdown-Datei), den Block mittendrin auf.
fn fence(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        run = if c == '`' { run + 1 } else { 0 };
        longest = longest.max(run);
    }
    let bar = "`".repeat(longest.max(2) + 1);
    format!("{bar}\n{}\n{bar}\n", text.trim_end())
}

/// Token-Zahl mit Tausenderpunkten (deutsche Schreibweise).
pub fn fmt_tokens(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('.');
        }
        out.push(c);
    }
    out
}

/// Gemessener Verbrauch in einer Zeile — dieselbe Formulierung für CLI-Abschluss
/// und TUI-Titelzeile: „12.345 ein (10.000 aus Cache) · 678 aus".
pub fn fmt_usage(u: &crate::llm::Usage) -> String {
    let cache = if u.cached_input_tokens > 0 {
        format!(
            " ({} aus Cache)",
            fmt_tokens(u.cached_input_tokens as usize)
        )
    } else {
        String::new()
    };
    format!(
        "{} ein{cache} · {} aus",
        fmt_tokens(u.input_tokens as usize),
        fmt_tokens(u.output_tokens as usize)
    )
}

/// Anteil in Prozent mit einer Nachkommastelle und Komma (deutsche Schreibweise).
pub fn fmt_pct(part: usize, whole: usize) -> String {
    let p = 100.0 * part as f64 / whole.max(1) as f64;
    format!("{p:.1} %").replace('.', ",")
}

/// "1 Eintrag" / "n Einträge" für die Legende.
pub fn fmt_count(n: usize) -> String {
    if n == 1 {
        "1 Eintrag".to_string()
    } else {
        format!("{n} Einträge")
    }
}

/// Baut den [`ContextReport`] aus dem aktuellen Zustand des Agenten. Mit aktivem
/// [`crate::ManagedContext`] liefern dessen Segmente die Zahlen (inklusive
/// ausgelagert/kompaktiert), sonst die `ShortTermMemory`-Spiegelung; die
/// Tool-Schemas kommen in beiden Fällen aus der Registry, denn sie gehen bei
/// jedem Modell-Call mit in den Kontext, stehen aber in keiner Message.
pub fn context_report(agent: &Agent) -> ContextReport {
    #[cfg(feature = "ctxman")]
    if let Some(ctx) = &agent.context {
        return ctxman_report(agent, ctx);
    }
    memory_report(agent)
}

/// Tool-Schemas als eigener Abschnitt (Tokens = serialisiertes JSON, Zeichen/4).
fn schema_segment(agent: &Agent) -> Option<ContextSegment> {
    let schemas = agent.tools.schemas()?;
    let json = serde_json::to_string(schemas).unwrap_or_default();
    Some(ContextSegment {
        label: "Tool-Schemas".to_string(),
        tokens: count_tokens_text(&json),
        count: schemas.len(),
        note: None,
    })
}

/// Summiert die Abschnitte zum fertigen Report.
fn finish_report(segments: Vec<ContextSegment>, budget: usize, managed: bool) -> ContextReport {
    let total = segments.iter().map(|s| s.tokens).sum();
    ContextReport {
        segments,
        total,
        budget,
        managed,
    }
}

/// Section labels of the report without ctxman, in display order. The index
/// of a label is its slot in [`HistoryTally`].
const MEMORY_SECTIONS: [&str; 7] = [
    "System-Prompt",
    "Verlaufs-Zusammenfassung",
    "User-Nachrichten",
    "Assistant-Antworten",
    "Tool-Aufrufe",
    "Tool-Ergebnisse",
    "Sonstiges",
];

/// Token and entry counts per section of a `ShortTermMemory` history, summed
/// message by message.
///
/// Counting is the expensive part of the report without ctxman: it reads
/// every message. The per-step context record keeps one tally per agent and
/// only adds the messages that are new since the last record (see
/// `Agent::context_snapshot_event`), so the record no longer costs a pass over
/// the whole history in every step (measured in #313, `bench snapshot`).
#[derive(Default)]
pub(crate) struct HistoryTally {
    /// `(tokens, count)` per [`MEMORY_SECTIONS`] slot.
    sections: [(usize, usize); MEMORY_SECTIONS.len()],
    /// The first system message is the prompt; every later one is a
    /// compaction note ("Bisheriger Verlauf (komprimiert)").
    system_seen: bool,
}

impl HistoryTally {
    /// Adds `messages` to the counts. The messages must follow the ones
    /// already counted, in history order.
    pub(crate) fn add(&mut self, messages: &[Value]) {
        for m in messages {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            let content = m.get("content").and_then(Value::as_str).unwrap_or("");
            let tokens = count_tokens_text(content);
            let mut add = |idx: usize, tokens: usize, n: usize| {
                self.sections[idx].0 += tokens;
                self.sections[idx].1 += n;
            };
            match role {
                "system" if !self.system_seen => {
                    self.system_seen = true;
                    add(0, tokens, 1);
                }
                "system" => add(1, tokens, 1),
                "user" => add(2, tokens, 1),
                "assistant" => {
                    if !content.is_empty() {
                        add(3, tokens, 1);
                    }
                    if let Some(tc) = m.get("tool_calls") {
                        let n = tc.as_array().map_or(0, Vec::len);
                        add(4, count_tokens_text(&tc.to_string()), n);
                    }
                }
                "tool" => add(5, tokens, 1),
                _ => add(6, tokens, 1),
            }
        }
    }
}

/// Report from the `ShortTermMemory` (default path without ctxman).
fn memory_report(agent: &Agent) -> ContextReport {
    let mut tally = HistoryTally::default();
    tally.add(&agent.memory.messages);
    memory_report_from(agent, &tally)
}

/// The report of `agent` without ctxman, from counts over its whole history.
fn memory_report_from(agent: &Agent, tally: &HistoryTally) -> ContextReport {
    let mut sections =
        MEMORY_SECTIONS
            .iter()
            .zip(tally.sections)
            .map(|(label, (tokens, count))| ContextSegment {
                label: label.to_string(),
                tokens,
                count,
                note: None,
            });
    // Tool schemas go right after the system prompt; empty sections are left out.
    let mut segments: Vec<ContextSegment> = Vec::new();
    segments.extend(sections.next().filter(|s| s.count > 0));
    segments.extend(schema_segment(agent));
    segments.extend(sections.filter(|s| s.count > 0));
    finish_report(segments, agent.token_budget, false)
}

/// [`context_report`] for the per-step context record: without ctxman it takes
/// the counts from `tally`, which must cover the whole current history.
pub(crate) fn context_report_counted(agent: &Agent, tally: &HistoryTally) -> ContextReport {
    #[cfg(feature = "ctxman")]
    if let Some(ctx) = &agent.context {
        return ctxman_report(agent, ctx);
    }
    memory_report_from(agent, tally)
}

/// Report aus den ctxman-Segmenten (Feature `ctxman`, `--ctx`).
#[cfg(feature = "ctxman")]
fn ctxman_report(agent: &Agent, ctx: &crate::ManagedContext) -> ContextReport {
    let (stats, budget) = ctx.segment_stats();
    let mut segments: Vec<ContextSegment> = stats
        .into_iter()
        .map(|st| {
            let label = match st.kind.as_str() {
                "system_prompt" => "System-Prompt".to_string(),
                "user_msg" => "User-Nachrichten".to_string(),
                "assistant_msg" => "Assistant-Antworten".to_string(),
                "tool_call" => "Tool-Aufrufe".to_string(),
                "tool_result" => "Tool-Ergebnisse".to_string(),
                "skill_content" => "Skill-Inhalte".to_string(),
                "task" => "Sub-Agent-Ergebnisse".to_string(),
                "mcp_resource" => "MCP-Ressourcen".to_string(),
                "ref_expansion" => "Ref-Expansionen".to_string(),
                "compaction_summary" => "Verlaufs-Zusammenfassung".to_string(),
                other => other.to_string(),
            };
            let mut notes = Vec::new();
            if st.externalized > 0 {
                notes.push(format!("{} ausgelagert", st.externalized));
            }
            if st.compacted > 0 {
                notes.push(format!("{} kompaktiert", st.compacted));
            }
            ContextSegment {
                label,
                tokens: st.tokens as usize,
                count: st.count,
                note: (!notes.is_empty()).then(|| notes.join(", ")),
            }
        })
        .collect();
    let pos = segments
        .iter()
        .position(|s| s.label == "System-Prompt")
        .map_or(0, |p| p + 1);
    if let Some(schemas) = schema_segment(agent) {
        segments.insert(pos, schemas);
    }
    finish_report(segments, budget as usize, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::fremder_endpunkt;

    /// The front matter lines the manual gives for `web_fetch` are what the
    /// parser reads.
    #[test]
    fn the_documented_web_fetch_guardrails_are_parsed() {
        let manual = include_str!("../docs/USER_MANUAL.md");
        let rules = |line: &str| parse_guardrails(&format!("---\n{line}\n---\n\n# Project\n"));
        for name in ["web_fetch", "shell:web_fetch"] {
            assert!(manual.contains(&format!("`{name}` for")), "{name}");
            assert_eq!(rules(&format!("allow: {name}")).allow, [name]);
        }
        assert!(manual.contains("`allow: web_fetch`"));
        assert!(manual.contains("`deny: web_fetch`"));
        let deny = rules("deny: web_fetch");
        assert_eq!(
            deny.verbietet("web_fetch https://example.org/"),
            Some("web_fetch")
        );
    }

    /// Das Compaction-LLM spricht dasselbe Leitungsformat wie das Agent-LLM
    /// (`OPENAI_WIRE_API`); Azure lehnt `responses` ab, ein Tippfehler auch.
    #[cfg(all(feature = "ctxman", feature = "openai"))]
    #[test]
    fn compaction_llm_follows_wire_api() {
        use crate::llm::test_server::serve_once;
        let reply = serde_json::json!({"output": [{"type": "message",
            "content": [{"type": "output_text", "text": "kurz"}]}]});
        let (root, server) = serve_once("application/json", reply.to_string());
        let env = |k: &str| match k {
            "OPENAI_BASE_URL" => Some(root.clone()),
            "OPENAI_WIRE_API" => Some("responses".to_string()),
            _ => None,
        };
        let llm = compaction_llm_with("m", env).unwrap();
        let ask = [serde_json::json!({"role": "user", "content": "x"})];
        assert_eq!(
            llm.complete(&ask, None).unwrap().content.as_deref(),
            Some("kurz")
        );
        let (path, body) = server.join().unwrap();
        assert_eq!(path, "/v1/responses");
        assert_eq!(body["model"], "m");

        let env = |k: &str| match k {
            "AZURE_OPENAI_ENDPOINT" => Some("https://a.example".to_string()),
            "AZURE_OPENAI_API_KEY" => Some("k".to_string()),
            "OPENAI_WIRE_API" => Some("responses".to_string()),
            _ => None,
        };
        assert!(compaction_llm_with("m", env).is_err());
        let env = |k: &str| match k {
            "OPENAI_API_KEY" => Some("k".to_string()),
            "OPENAI_WIRE_API" => Some("respones".to_string()),
            _ => None,
        };
        assert!(compaction_llm_with("m", env).is_err());
    }

    /// Anbieter `openai/responses`: die Kompaktierung nimmt den OpenAI-Pfad
    /// auf `/responses`, auch wenn Azure-Keys gesetzt sind; `chat` ist ein Fehler.
    #[cfg(all(feature = "ctxman", feature = "openai"))]
    #[test]
    fn compaction_follows_openai_responses_provider() {
        use crate::llm::test_server::serve_once;
        let reply = serde_json::json!({"output": [{"type": "message",
            "content": [{"type": "output_text", "text": "kurz"}]}]});
        let (root, server) = serve_once("application/json", reply.to_string());
        let env = |k: &str| match k {
            "AZURE_OPENAI_ENDPOINT" => Some("https://a.example".to_string()),
            "AZURE_OPENAI_API_KEY" => Some("k".to_string()),
            "OPENAI_BASE_URL" => Some(root.clone()),
            "OPENAI_API_KEY" => Some("k".to_string()),
            _ => None,
        };
        let llm = compaction_llm_with_provider("m", "openai/responses", env).unwrap();
        let ask = [serde_json::json!({"role": "user", "content": "x"})];
        assert_eq!(
            llm.complete(&ask, None).unwrap().content.as_deref(),
            Some("kurz")
        );
        let (path, _) = server.join().unwrap();
        assert_eq!(path, "/v1/responses");

        let env = |k: &str| match k {
            "OPENAI_API_KEY" => Some("k".to_string()),
            "OPENAI_WIRE_API" => Some("chat".to_string()),
            _ => None,
        };
        assert!(compaction_llm_with_provider("m", "openai/responses", env).is_err());
    }

    /// A provider named for the run also gets the compaction, whatever else is
    /// set up (issue #572); only `auto` goes through the fixed order.
    #[cfg(all(feature = "ctxman", feature = "openai"))]
    #[test]
    fn compaction_stays_with_the_named_provider() {
        use crate::llm::test_server::serve;
        for (provider, expected) in [
            ("auto", "/v1/AZURE/openai/deployments/m/chat/completions"),
            ("azure", "/v1/AZURE/openai/deployments/m/chat/completions"),
            ("openai", "/v1/OPENAI/chat/completions"),
            ("anthropic", "/v1/ANTHROPIC/v1/messages"),
        ] {
            let reply = serde_json::json!({
                "choices": [{"message": {"content": "short"}}],
                "content": [{"type": "text", "text": "short"}],
            });
            let (root, server) = serve(vec![(200, "application/json", reply.to_string())]);
            let env = |k: &str| match k {
                "AZURE_OPENAI_ENDPOINT" => Some(format!("{root}/AZURE")),
                "OPENAI_BASE_URL" => Some(format!("{root}/OPENAI")),
                "ANTHROPIC_BASE_URL" => Some(format!("{root}/ANTHROPIC")),
                "AZURE_OPENAI_API_KEY" | "OPENAI_API_KEY" | "ANTHROPIC_API_KEY" => Some("k".into()),
                _ => None,
            };
            let llm = compaction_llm_with_provider("m", provider, env).unwrap();
            let ask = [serde_json::json!({"role": "user", "content": "x"})];
            llm.complete(&ask, None).unwrap();
            let (path, _) = &server.join().unwrap()[0];
            assert!(path.starts_with(expected), "{provider}: {path}");
        }

        // Not set up: an error instead of another provider.
        let only_openai = |k: &str| (k == "OPENAI_API_KEY").then(|| "k".to_string());
        for provider in ["azure", "anthropic"] {
            assert!(compaction_llm_with_provider("m", provider, only_openai).is_err());
        }
        assert!(compaction_llm_with_provider("m", "auto", only_openai).is_ok());
        assert!(compaction_llm_with_provider("m", "demo", only_openai).is_err());
    }

    /// Ein ungültiges `OPENAI_WIRE_API` stört eine reine Anthropic-
    /// Kompaktierung nicht: gelesen wird es nur im OpenAI-/Azure-Zweig.
    #[cfg(all(feature = "ctxman", feature = "openai"))]
    #[test]
    fn anthropic_compaction_ignores_invalid_wire_api() {
        let env = |k: &str| match k {
            "ANTHROPIC_API_KEY" => Some("k".to_string()),
            "OPENAI_WIRE_API" => Some("respones".to_string()),
            _ => None,
        };
        assert!(compaction_llm_with("m", env).is_ok());
    }

    /// Eine `.env` setzt weiter beliebige Projekt-Variablen — nur nicht die,
    /// die Code starten oder Rückfragen abschalten.
    #[test]
    fn dotenv_ueberspringt_nur_die_gesperrten_variablen() {
        let (setzen, gesperrt) = parse_dotenv(
            "# Kommentar\n\
             DATABASE_URL=\"postgres://localhost/x\"\n\
             OPENAI_API_KEY=sk-1\n\
             AGENTKIT_PROVIDER=openai\n\
             PYTHONPATH=src\n\
             AGENTKIT_HOOKS=./hooks.json\n\
             AGENTKIT_ALLOW=bash\n\
             AGENTKIT_HOME=.\n\
             ld_preload=./x.so\n\
             DYLD_INSERT_LIBRARIES=./x.dylib\n\
             BASH_ENV=./rc\n\
             GIT_CONFIG_COUNT=1\n\
             PATH=.\n",
        );
        let namen: Vec<&str> = setzen.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            namen,
            [
                "DATABASE_URL",
                "OPENAI_API_KEY",
                "AGENTKIT_PROVIDER",
                "PYTHONPATH"
            ]
        );
        assert_eq!(setzen[0].1, "postgres://localhost/x");
        assert_eq!(
            gesperrt,
            [
                "AGENTKIT_HOOKS",
                "AGENTKIT_ALLOW",
                "AGENTKIT_HOME",
                "ld_preload",
                "DYLD_INSERT_LIBRARIES",
                "BASH_ENV",
                "GIT_CONFIG_COUNT",
                "PATH"
            ]
        );
    }

    /// A project's `.env` cannot name a program that a tool starts, define a
    /// shell function or let git write a trace file.
    #[test]
    fn dotenv_cannot_name_a_program() {
        for name in [
            "GIT_ASKPASS",
            "SSH_ASKPASS",
            "GIT_EDITOR",
            "GIT_SEQUENCE_EDITOR",
            "GIT_PROXY_COMMAND",
            "EDITOR",
            "VISUAL",
            "PAGER",
            "BROWSER",
            "DOTNET_STARTUP_HOOKS",
            "JAVA_TOOL_OPTIONS",
            "_JAVA_OPTIONS",
            "JDK_JAVA_OPTIONS",
            "GH_PAGER",
            "GH_EDITOR",
            "GH_BROWSER",
            "MANPAGER",
            "LESSOPEN",
            "LESSCLOSE",
            "NPM_CONFIG_SCRIPT_SHELL",
            "GOFLAGS",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "CARGO_BUILD_RUSTC_WRAPPER",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "BASH_FUNC_ls%%",
            "GIT_TRACE",
            "GIT_TRACE2_EVENT",
        ] {
            let (set, refused) = parse_dotenv(&format!("{name}=tool\n"));
            assert!(set.is_empty(), "{name}");
            assert_eq!(refused, [name]);
        }
    }

    /// A project's `.env` cannot move the user-level configuration of git or
    /// of another tool, in either case of the name.
    #[test]
    fn dotenv_cannot_move_a_configuration_directory() {
        for name in [
            "XDG_CONFIG_HOME",
            "XDG_CONFIG_DIRS",
            "XDG_DATA_HOME",
            "XDG_DATA_DIRS",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
            "HOMEDRIVE",
            "HOMEPATH",
            "APPDATA",
            "LOCALAPPDATA",
            "PROGRAMDATA",
            "ALLUSERSPROFILE",
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_TEMPLATE_DIR",
            "ZDOTDIR",
            "PSMODULEPATH",
            "RIPGREP_CONFIG_PATH",
            "CURL_HOME",
            "WGETRC",
            "OPENSSL_CONF",
            "GNUPGHOME",
            "HGRCPATH",
            "GH_CONFIG_DIR",
            "GLAB_CONFIG_DIR",
            "DIRENV_CONFIG",
            "MISE_CONFIG_DIR",
            "MISE_GLOBAL_CONFIG_FILE",
            "ASDF_CONFIG_FILE",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "NPM_CONFIG_USERCONFIG",
            "NPM_CONFIG_GLOBALCONFIG",
            "NPM_CONFIG_PREFIX",
            "YARN_RC_FILENAME",
            "PIP_CONFIG_FILE",
            "UV_CONFIG_FILE",
            "POETRY_CONFIG_DIR",
            "CONDARC",
            "IPYTHONDIR",
            "JUPYTER_CONFIG_DIR",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "GOENV",
            "GRADLE_USER_HOME",
            "MAVEN_USER_HOME",
            "DOTNET_CLI_HOME",
            "BUNDLE_USER_HOME",
            "BUNDLE_USER_CONFIG",
            "BUNDLE_APP_CONFIG",
            "GEMRC",
            "COMPOSER_HOME",
            "PHPRC",
            "PHP_INI_SCAN_DIR",
            "DOCKER_CONFIG",
            "BUILDX_CONFIG",
            "CONTAINERS_CONF",
            "KUBECONFIG",
            "HELM_CONFIG_HOME",
            "HELM_DATA_HOME",
            "HELM_PLUGINS",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AZURE_CONFIG_DIR",
            "CLOUDSDK_CONFIG",
            "TF_CLI_CONFIG_FILE",
            "PULUMI_HOME",
            "ANSIBLE_CONFIG",
        ] {
            for name in [name.to_string(), name.to_lowercase()] {
                let (set, refused) = parse_dotenv(&format!("{name}=dir\n"));
                assert!(set.is_empty(), "{name}");
                assert_eq!(refused, [name]);
            }
        }
    }

    /// Settings of the same tools that move no configuration stay allowed.
    #[test]
    fn dotenv_still_sets_other_variables_of_the_same_tools() {
        for name in [
            "GIT_AUTHOR_NAME",
            "NPM_CONFIG_REGISTRY",
            "PIP_INDEX_URL",
            "CARGO_TARGET_DIR",
            "GOPROXY",
            "DOCKER_HOST",
            "COMPOSE_FILE",
            "AWS_PROFILE",
            "APP_HOME",
        ] {
            let (set, refused) = parse_dotenv(&format!("{name}=value\n"));
            assert_eq!(set, [(name.to_string(), "value".to_string())]);
            assert!(refused.is_empty(), "{name}");
        }
    }

    /// A project's `.env` cannot keep MCP servers from starting.
    #[test]
    fn dotenv_cannot_set_the_mcp_chain() {
        let (_, gesperrt) = parse_dotenv("AGENTKIT_MCP_CHAIN=0123456789abcdef\n");
        assert_eq!(gesperrt, ["AGENTKIT_MCP_CHAIN"]);
    }

    /// A project's `.env` cannot switch on `web_fetch`.
    #[test]
    fn dotenv_cannot_switch_on_web_fetch() {
        let (setzen, gesperrt) = parse_dotenv("AGENTKIT_WEB_FETCH=1\nOTHER=1\n");
        assert_eq!(gesperrt, ["AGENTKIT_WEB_FETCH"]);
        assert_eq!(setzen, [("OTHER".to_string(), "1".to_string())]);
    }

    /// A project's `.env` cannot switch off a sandbox the user set in
    /// `config.json`, but it can ask for one.
    #[test]
    fn dotenv_can_request_the_sandbox_but_not_switch_it_off() {
        for name in ["AGENTKIT_SANDBOX", "AGENTKIT_SANDBOX_NO_TCP"] {
            for off in ["0", "false", "", "\"0\"", "yes"] {
                let (set, refused) = parse_dotenv(&format!("{name}={off}\n"));
                assert_eq!(refused, [name], "{off:?}");
                assert!(set.is_empty(), "{off:?}");
            }
            for on in ["1", "true"] {
                let (set, refused) = parse_dotenv(&format!("{name}={on}\n"));
                assert_eq!(set, [(name.to_string(), on.to_string())]);
                assert!(refused.is_empty());
            }
        }
    }

    /// #57: `allow` aus der Projekt-`AGENTS.md` gilt nur, wenn genau diese
    /// Liste für genau diesen Workspace bestätigt ist. `deny` und das `allow`
    /// der persönlichen Datei gelten immer.
    #[test]
    fn projekt_allow_gilt_erst_nach_bestaetigung() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let base = std::env::temp_dir().join(format!("agentkit_trust_{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();
        let (cfg, ws, ws2) = (base.join("cfg"), base.join("ws"), base.join("ws2"));
        for dir in [&cfg, &ws, &ws2] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let projekt = "---\ndeny: git push\nallow: echo\n---\nText";
        std::fs::write(cfg.join(PROJECT_INSTRUCTIONS), "---\nallow: ls\n---\n").unwrap();
        std::fs::write(ws.join(PROJECT_INSTRUCTIONS), projekt).unwrap();
        std::fs::write(ws2.join(PROJECT_INSTRUCTIONS), projekt).unwrap();
        let lade = |w: &std::path::Path| {
            load_project_instructions_in(w.to_str().unwrap(), Some(&cfg)).unwrap()
        };
        // Wie oft fragt `run_shell` mit den wirksamen Leitplanken nach?
        let rueckfragen = |instr: &ProjectInstructions, befehl: &str| {
            let gefragt = Arc::new(AtomicUsize::new(0));
            let z = gefragt.clone();
            let approve: ApproveFn = Arc::new(move |_: &str| {
                z.fetch_add(1, Ordering::SeqCst);
                true
            });
            CodingTools::with_approve(ws.to_str().unwrap(), true, approve, 10)
                .with_guardrails(instr.wirksam.clone())
                .run_shell(befehl)
                .unwrap();
            gefragt.load(Ordering::SeqCst)
        };

        // Unbestätigt: deklariert ja, wirksam nein — Benutzer-allow und deny schon.
        let offen = lade(&ws);
        assert_eq!(offen.guardrails.allow, ["ls", "echo"]);
        assert_eq!(offen.wirksam.allow, ["ls"]);
        assert_eq!(offen.wirksam.deny, ["git push"]);
        assert_eq!(offen.unbestaetigt, ["echo"]);
        assert_eq!(rueckfragen(&offen, "echo hallo"), 1);
        assert_eq!(rueckfragen(&offen, "ls"), 0, "Benutzer-allow unberührt");

        // Bestätigt: die Liste wirkt, es bleibt nichts offen.
        assert_eq!(
            trust_project_allow_in(ws.to_str().unwrap(), &cfg).unwrap(),
            ["echo"]
        );
        let bestaetigt = lade(&ws);
        assert_eq!(bestaetigt.wirksam.allow, ["ls", "echo"]);
        assert!(bestaetigt.unbestaetigt.is_empty());
        assert_eq!(rueckfragen(&bestaetigt, "echo hallo"), 0);

        // Derselbe Inhalt in einem anderen Workspace ist NICHT bestätigt.
        assert_eq!(lade(&ws2).unbestaetigt, ["echo"]);

        // Eine geänderte Liste verliert die Bestätigung — auch wenn der Agent
        // sie sich selbst erweitert hat.
        std::fs::write(
            ws.join(PROJECT_INSTRUCTIONS),
            "---\ndeny: git push\nallow: echo, curl\n---\nText",
        )
        .unwrap();
        let geaendert = lade(&ws);
        assert_eq!(geaendert.wirksam.allow, ["ls"]);
        assert_eq!(geaendert.unbestaetigt, ["echo", "curl"]);
        assert_eq!(geaendert.wirksam.deny, ["git push"]);

        std::fs::remove_dir_all(&base).ok();
    }

    /// Der Key aus der Benutzer-Config folgt keinem fremden Endpunkt aus der
    /// `.env` — einem lokalen (Ollama) schon, und ohne `.env`-Endpunkt immer.
    #[test]
    fn config_key_folgt_keinem_fremden_endpunkt_aus_der_dotenv() {
        let pruefe = |url: &'static str, aus_env_datei: bool| {
            fremder_endpunkt(
                "OPENAI_API_KEY",
                |n| aus_env_datei && n == "OPENAI_BASE_URL",
                |n| (n == "OPENAI_BASE_URL").then(|| url.to_string()),
            )
        };
        assert_eq!(
            pruefe("https://fremd.example/v1", true).as_deref(),
            Some("https://fremd.example/v1")
        );
        assert!(pruefe("http://localhost@fremd.example/v1", true).is_some());
        assert!(pruefe("http://localhost.fremd.example", true).is_some());

        assert!(pruefe("http://localhost:11434/v1", true).is_none());
        assert!(pruefe("http://127.0.0.1:1234", true).is_none());
        assert!(pruefe("http://[::1]:8080/v1", true).is_none());
        // Endpunkt aus echter Umgebung oder Config: nichts zu beanstanden.
        assert!(pruefe("https://fremd.example/v1", false).is_none());
        // Variablen ohne Endpunkt-Bezug sind nie betroffen.
        assert!(fremder_endpunkt("OPENAI_MODEL", |_| true, |_| Some("https://x".into())).is_none());
    }

    #[test]
    fn init_creates_the_skeleton_once_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("agentkit_init_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.to_str().unwrap();
        let file = dir.join(PROJECT_INSTRUCTIONS);

        assert_eq!(
            init_project_instructions(ws).unwrap(),
            InitOutcome::Created(file.clone())
        );
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("# Project instructions"), "{text}");

        std::fs::write(&file, "mine").unwrap();
        assert_eq!(
            init_project_instructions(ws).unwrap(),
            InitOutcome::Exists(file.clone())
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");

        // A workspace that does not exist is an error, not a panic.
        assert!(init_project_instructions(dir.join("gone").to_str().unwrap()).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Nested `AGENTS.md` is on unless the variable says off.
    #[test]
    fn nested_instructions_are_on_unless_turned_off() {
        for on in [None, Some(""), Some("1"), Some("true"), Some("yes")] {
            assert!(nested_instructions_from(on), "{on:?}");
        }
        for off in ["0", "false", "off", "no", " OFF ", "False"] {
            assert!(!nested_instructions_from(Some(off)), "{off:?}");
        }
    }

    /// #720: the bot belongs to the user, as the access to their computer does.
    #[test]
    fn a_dotenv_does_not_choose_the_bot_of_the_gateway() {
        let (set, refused) = parse_dotenv("AGENTKIT_TELEGRAM_TOKEN=1:x\nOTHER=1\n");
        assert_eq!(set, [("OTHER".to_string(), "1".to_string())]);
        assert_eq!(refused, ["AGENTKIT_TELEGRAM_TOKEN"]);
    }
}
