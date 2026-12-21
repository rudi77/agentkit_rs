//! Hooks — own shell commands at fixed points of a session.
//!
//! What for: a formatter or linter after every file change (`cargo fmt`,
//! `ruff`), a company policy before every shell command or prompt, an audit
//! log, a notification when the agent is done. The model does not need to
//! know about them: tool hooks sit inside the tool function itself.
//!
//! ```json
//! {
//!   "session_start": [{"command": "./log.sh start"}],
//!   "user_prompt": [{"command": "python3 prompt_policy.py"}],
//!   "pre_tool":  [{"matcher": "run_shell", "command": "python3 policy.py"}],
//!   "post_tool": [{"matcher": "write_file|edit_file", "command": "cargo fmt", "timeout": 120}],
//!   "stop": [{"command": "notify-send 'agentkit is done'"}],
//!   "session_end": [{"command": "./log.sh end"}]
//! }
//! ```
//!
//! **Contract.** Every command runs in the shell of `run_shell` (bash or
//! PowerShell) in the workspace and gets `AGENTKIT_HOOK_EVENT` (the event
//! name). The events:
//!
//! - `pre_tool` / `post_tool` — before and after a tool call. `matcher` is a
//!   regex on the whole tool name (without one the hook applies to every
//!   tool). The command also gets `AGENTKIT_TOOL`, `AGENTKIT_TOOL_ARGS` (JSON)
//!   and, after the call, `AGENTKIT_TOOL_RESULT`. Exit `2` **before** the
//!   call: the tool does NOT run, the agent gets the hook's output as the
//!   reason. **After** the call: the output is appended to the result, so the
//!   agent reacts (for example fixes lint errors).
//! - `user_prompt` — before a turn of the user (REPL, TUI, one-shot, `acp`,
//!   `mcp-serve`) reaches the model; gets `AGENTKIT_PROMPT`. Exit `2` blocks
//!   the turn like a `pre_tool` hook blocks a call: the prompt does not go
//!   into the history, and the turn ends as cancelled with the hook's output
//!   as the reason.
//! - `stop` — after such a turn, with its answer in `AGENTKIT_ANSWER`.
//! - `session_start` / `session_end` — when a session begins and ends.
//!
//! On every event exit `0` means: all right, nothing happens. Any other code
//! means the hook itself is broken: the tool or turn runs anyway, and a note
//! makes it visible. A broken script should not block a run, but it should
//! not disappear silently either. `stop`, `session_start` and `session_end`
//! only notify: they cannot block or continue anything, exit `2` only shows
//! their output to the user. `matcher` is only allowed on the two tool events.
//!
//! The tool codes are the same as Claude Code's — existing hook scripts fit.
//!
//! **Where the hooks come from.** `<config_dir>/hooks.json` (user-wide) and
//! the file in `AGENTKIT_HOOKS` (`--hooks FILE`). A file in the repository is
//! deliberately NOT loaded automatically: a hook runs code without approval,
//! and a foreign repo must not be able to take that over through a file.
//!
//! **Reach.** The tool hooks hang on the coding tools ([`crate::CodingTools`])
//! and thereby reach everyone who shares them: main agent, sub-agents, swarm
//! members and work-item agents. The same hooks wrap the MCP tools (through
//! [`crate::McpHub::set_hooks`]) and every tool a frontend wraps with
//! [`crate::CodingTools::apply_hooks`] (the executable: the graph tools).
//! `user_prompt` and `stop` belong to the top-level turns of an agent built
//! by [`crate::build_coding_agent`]; sub-agents, swarm members and work items
//! have no turns of a user.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regex::Regex;
use serde_json::Value;

use crate::agent::{Cancel, RunHandle};
use crate::coding::{run_with_timeout, user_shell_command, RunOutcome};
use crate::tools::ToolFn;

/// Umgebungsvariable mit dem Pfad einer zusätzlichen Hook-Datei (`--hooks`).
pub const HOOKS_ENV: &str = "AGENTKIT_HOOKS";

/// Timeout je Hook, wenn die Datei keinen nennt.
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// So much of a text (tool result, prompt, answer) goes into an environment
/// variable — Windows limits one variable to 32,767 characters.
const MAX_ENV_TEXT: usize = 8_000;

/// The events that carry a `matcher`: only tool calls have a name to match.
const TOOL_EVENTS: [&str; 2] = ["pre_tool", "post_tool"];

#[derive(Debug, Clone)]
struct Hook {
    /// `None` = gilt für jedes Tool.
    matcher: Option<Regex>,
    command: String,
    timeout: u64,
}

/// Ausgang eines Hook-Laufs.
enum Outcome {
    Ok,
    /// Exit 2 — mit der Ausgabe des Hooks.
    Block(String),
    /// Der Hook ist selbst gescheitert (anderer Exit, Timeout, nicht startbar).
    Failed(String),
}

/// The loaded hooks, one list per event. `Default` = none.
#[derive(Debug, Clone, Default)]
pub struct Hooks {
    pre: Vec<Hook>,
    post: Vec<Hook>,
    session_start: Vec<Hook>,
    session_end: Vec<Hook>,
    user_prompt: Vec<Hook>,
    stop: Vec<Hook>,
}

impl Hooks {
    /// Parses a hook file (format see the module doc).
    pub fn from_json(text: &str) -> Result<Hooks, String> {
        let v: Value =
            serde_json::from_str(text).map_err(|e| format!("kein gültiges JSON: {e}"))?;
        Ok(Hooks {
            pre: parse_list(&v, "pre_tool")?,
            post: parse_list(&v, "post_tool")?,
            session_start: parse_list(&v, "session_start")?,
            session_end: parse_list(&v, "session_end")?,
            user_prompt: parse_list(&v, "user_prompt")?,
            stop: parse_list(&v, "stop")?,
        })
    }

    /// Lädt die benutzerweite `hooks.json` und die Datei aus [`HOOKS_ENV`].
    /// Eine unlesbare oder fehlerhafte Datei wird auf stderr gemeldet und
    /// übersprungen — ohne Meldung würde man sich über ausbleibende Hooks
    /// wundern, mit Abbruch wäre ein Tippfehler im Skript-Pfad fatal.
    ///
    /// Each broken file is reported once per process: the session events and
    /// every agent a session builds load the files again.
    pub fn from_env() -> Hooks {
        static REPORTED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
        let mut hooks = Hooks::default();
        for path in hook_files() {
            match std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|t| Hooks::from_json(&t))
            {
                Ok(h) => hooks.extend(h),
                Err(e) => {
                    if REPORTED.lock().unwrap().insert(path.clone()) {
                        eprintln!("[WARN] Hooks aus {} ignoriert: {e}", path.display());
                    }
                }
            }
        }
        hooks
    }

    fn extend(&mut self, other: Hooks) {
        self.pre.extend(other.pre);
        self.post.extend(other.post);
        self.session_start.extend(other.session_start);
        self.session_end.extend(other.session_end);
        self.user_prompt.extend(other.user_prompt);
        self.stop.extend(other.stop);
    }

    pub fn len(&self) -> usize {
        self.pre.len()
            + self.post.len()
            + self.session_start.len()
            + self.session_end.len()
            + self.user_prompt.len()
            + self.stop.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Hüllt die Funktion des Tools `name` in seine Hooks. Ohne passenden Hook
    /// kommt `inner` unverändert zurück.
    ///
    /// `run` liefert den Stop-Knopf des laufenden Auftrags: ein Hook, der
    /// hängt, wird beim Abbruch beendet wie ein `run_shell`-Kindprozess.
    pub fn wrap(&self, name: &str, inner: ToolFn, workspace: &Path, run: RunHandle) -> ToolFn {
        let pre: Vec<Hook> = self
            .pre
            .iter()
            .filter(|h| h.matches(name))
            .cloned()
            .collect();
        let post: Vec<Hook> = self
            .post
            .iter()
            .filter(|h| h.matches(name))
            .cloned()
            .collect();
        if pre.is_empty() && post.is_empty() {
            return inner;
        }
        let name = name.to_string();
        let workspace = workspace.to_path_buf();
        Arc::new(move |args: Value| {
            let args_json = args.to_string();
            let env = |event: &'static str| {
                vec![
                    ("AGENTKIT_HOOK_EVENT", event.to_string()),
                    ("AGENTKIT_TOOL", name.clone()),
                    ("AGENTKIT_TOOL_ARGS", args_json.clone()),
                ]
            };
            let mut vermerke = String::new();
            for h in &pre {
                match h.run(&workspace, run.cancel().as_ref(), &env("pre_tool")) {
                    Outcome::Ok => {}
                    Outcome::Block(grund) => {
                        return Ok(format!("ABGELEHNT durch Hook »{}«: {grund}", h.command));
                    }
                    Outcome::Failed(e) => vermerke.push_str(&failed_note(h, &e)),
                }
            }
            // Ein harter Tool-Fehler geht unverändert durch: für ihn gibt es
            // kein Ergebnis, das ein Post-Hook prüfen könnte.
            let mut result = inner(args)?;
            for h in &post {
                let mut env = env("post_tool");
                env.push(("AGENTKIT_TOOL_RESULT", env_text(&result)));
                match h.run(&workspace, run.cancel().as_ref(), &env) {
                    Outcome::Ok => {}
                    Outcome::Block(meldung) => {
                        result.push_str(&format!("\n\n[Hook »{}« meldet]\n{meldung}", h.command));
                    }
                    Outcome::Failed(e) => vermerke.push_str(&failed_note(h, &e)),
                }
            }
            result.push_str(&vermerke);
            Ok(result)
        })
    }
}

/// Hooks bound to the workspace they run in. The tool hooks of the coding
/// tools know their workspace; the MCP hub, the agent's turns and the
/// session events do not, so they carry it here.
#[derive(Debug, Clone)]
pub struct WorkspaceHooks {
    hooks: Arc<Hooks>,
    workspace: PathBuf,
}

impl WorkspaceHooks {
    pub fn new(hooks: Arc<Hooks>, workspace: &Path) -> Self {
        WorkspaceHooks {
            hooks,
            workspace: workspace.to_path_buf(),
        }
    }

    /// The hooks of [`Hooks::from_env`], run in `workspace`.
    pub fn from_env(workspace: &str) -> Self {
        Self::new(Arc::new(Hooks::from_env()), Path::new(workspace))
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// [`Hooks::wrap`] in this workspace.
    pub fn wrap(&self, name: &str, inner: ToolFn, run: RunHandle) -> ToolFn {
        self.hooks.wrap(name, inner, &self.workspace, run)
    }

    /// Runs the `session_start` hooks.
    pub fn session_start(&self) {
        self.notify(&self.hooks.session_start, "session_start", Vec::new());
    }

    /// Runs the `session_end` hooks.
    pub fn session_end(&self) {
        self.notify(&self.hooks.session_end, "session_end", Vec::new());
    }

    /// Runs the `user_prompt` hooks on `prompt`. `Err` carries the reason of
    /// the first hook that blocked (exit 2); the hooks after it do not run.
    /// `cancel` ends a hanging hook like a `run_shell` child.
    pub fn user_prompt(&self, prompt: &str, cancel: Option<&Cancel>) -> Result<(), String> {
        let env = [
            ("AGENTKIT_HOOK_EVENT", "user_prompt".to_string()),
            ("AGENTKIT_PROMPT", env_text(prompt)),
        ];
        for h in &self.hooks.user_prompt {
            match h.run(&self.workspace, cancel, &env) {
                Outcome::Ok => {}
                Outcome::Block(reason) => {
                    return Err(format!(
                        "blocked by user_prompt hook »{}«: {reason}",
                        h.command
                    ));
                }
                Outcome::Failed(e) => warn_failed("user_prompt", h, &e),
            }
        }
        Ok(())
    }

    /// Runs the `stop` hooks with the turn's `answer`.
    pub fn stop(&self, answer: &str) {
        self.notify(
            &self.hooks.stop,
            "stop",
            vec![("AGENTKIT_ANSWER", env_text(answer))],
        );
    }

    /// Runs the hooks of an event that only notifies. Without a run there is
    /// no stop button; the hook's timeout bounds it.
    fn notify(&self, hooks: &[Hook], event: &'static str, mut env: Vec<(&str, String)>) {
        env.push(("AGENTKIT_HOOK_EVENT", event.to_string()));
        for h in hooks {
            match h.run(&self.workspace, None, &env) {
                Outcome::Ok => {}
                Outcome::Block(text) => {
                    crate::coding::warn_user(&format!("{event} hook »{}«: {text}", h.command))
                }
                Outcome::Failed(e) => warn_failed(event, h, &e),
            }
        }
    }
}

impl Hook {
    fn matches(&self, tool: &str) -> bool {
        self.matcher.as_ref().map_or(true, |re| re.is_match(tool))
    }

    /// Runs the command in `workspace` with `env`; `cancel` ends it early.
    fn run(&self, workspace: &Path, cancel: Option<&Cancel>, env: &[(&str, String)]) -> Outcome {
        let mut cmd = user_shell_command(&self.command);
        cmd.current_dir(workspace);
        for (key, value) in env {
            cmd.env(key, value);
        }
        match run_with_timeout(cmd, self.timeout, cancel) {
            Ok(RunOutcome::Done(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                // Die Begründung steht üblicherweise auf stderr; wer sie auf
                // stdout schreibt, soll trotzdem gehört werden.
                let text = if stderr.is_empty() { stdout } else { stderr };
                match out.status.code() {
                    Some(0) => Outcome::Ok,
                    Some(2) if text.is_empty() => Outcome::Block("(ohne Begründung)".into()),
                    Some(2) => Outcome::Block(text),
                    code => Outcome::Failed(format!(
                        "exit={} {}",
                        code.map_or("?".to_string(), |c| c.to_string()),
                        text
                    )),
                }
            }
            Ok(RunOutcome::Timeout) => Outcome::Failed(format!("Timeout nach {}s", self.timeout)),
            Ok(RunOutcome::Cancelled) => Outcome::Failed("abgebrochen".to_string()),
            Err(e) => Outcome::Failed(format!("nicht startbar: {e}")),
        }
    }
}

/// The start of `text` that fits into an environment variable.
fn env_text(text: &str) -> String {
    text.chars().take(MAX_ENV_TEXT).collect()
}

fn failed_note(h: &Hook, e: &str) -> String {
    format!("\n[Hook »{}« fehlgeschlagen: {}]", h.command, e.trim())
}

/// A broken hook outside a tool call has no result to carry a note: the user
/// gets a warning instead.
fn warn_failed(event: &str, h: &Hook, e: &str) {
    crate::coding::warn_user(&format!(
        "{event} hook »{}« failed: {}",
        h.command,
        e.trim()
    ));
}

fn parse_list(v: &Value, key: &str) -> Result<Vec<Hook>, String> {
    let Some(list) = v.get(key) else {
        return Ok(Vec::new());
    };
    let list = list
        .as_array()
        .ok_or_else(|| format!("'{key}' muss eine Liste sein"))?;
    list.iter()
        .map(|h| {
            let command = h["command"]
                .as_str()
                .filter(|c| !c.trim().is_empty())
                .ok_or_else(|| format!("'{key}': Eintrag ohne 'command'"))?
                .to_string();
            // A matcher on another event would silently match nothing or
            // everything; say so instead.
            if !TOOL_EVENTS.contains(&key) && h.get("matcher").is_some() {
                return Err(format!(
                    "'{key}': 'matcher' only applies to pre_tool and post_tool"
                ));
            }
            let matcher = match h["matcher"].as_str().map(str::trim) {
                None | Some("") | Some("*") => None,
                // Verankert: `edit_file` soll nicht auch `multi_edit_file`
                // treffen, nur weil der Name darin steckt.
                Some(m) => Some(
                    Regex::new(&format!("^(?:{m})$"))
                        .map_err(|e| format!("'{key}': ungültiger matcher '{m}': {e}"))?,
                ),
            };
            let timeout = h["timeout"].as_u64().unwrap_or(DEFAULT_TIMEOUT_SECS);
            Ok(Hook {
                matcher,
                command,
                timeout,
            })
        })
        .collect()
}

/// Die Hook-Dateien in Ladereihenfolge: benutzerweit, dann `--hooks`.
fn hook_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(user) = crate::config::config_dir().map(|d| d.join("hooks.json")) {
        if user.is_file() {
            files.push(user);
        }
    }
    if let Some(p) = std::env::var_os(HOOKS_ENV).filter(|p| !p.is_empty()) {
        files.push(PathBuf::from(p));
    }
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("agentkit_hooks_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn echo_tool() -> ToolFn {
        Arc::new(|args: Value| Ok(format!("lief mit {args}")))
    }

    #[test]
    fn datei_wird_geparst_und_matcher_verankert() {
        let h = Hooks::from_json(
            r#"{"pre_tool": [{"matcher": "edit_file", "command": "x"}],
                "post_tool": [{"command": "y", "timeout": 5}]}"#,
        )
        .unwrap();
        assert_eq!(h.len(), 2);
        assert!(h.pre[0].matches("edit_file"));
        assert!(!h.pre[0].matches("multi_edit_file"));
        assert!(h.post[0].matches("irgendwas"));
        assert_eq!(h.post[0].timeout, 5);
        assert!(Hooks::from_json(r#"{"pre_tool": [{"matcher": "("}]}"#).is_err());
        assert!(Hooks::from_json(r#"{"pre_tool": [{"matcher": "x"}]}"#).is_err());
    }

    /// Exit 2 vor dem Aufruf blockiert — das Tool läuft nicht, die Begründung
    /// geht an den Agenten.
    #[cfg(unix)]
    #[test]
    fn pre_hook_mit_exit_2_blockiert() {
        let ws = tmp("block");
        let hooks = Hooks::from_json(
            r#"{"pre_tool": [{"matcher": "run_shell", "command": "echo \"kein $AGENTKIT_TOOL heute\" >&2; exit 2"}]}"#,
        )
        .unwrap();
        let f = hooks.wrap("run_shell", echo_tool(), &ws, RunHandle::new());
        let out = f(json!({"command": "ls"})).unwrap();
        assert!(out.starts_with("ABGELEHNT durch Hook"), "{out}");
        assert!(out.contains("kein run_shell heute"));
        // Ein nicht passender Name bleibt unberührt.
        let g = hooks.wrap("read_file", echo_tool(), &ws, RunHandle::new());
        assert!(g(json!({})).unwrap().starts_with("lief mit"));
    }

    /// Nach dem Aufruf: Exit 2 hängt die Meldung an, ein kaputter Hook hinterlässt
    /// einen Vermerk — das Ergebnis des Tools bleibt in beiden Fällen erhalten.
    #[cfg(unix)]
    #[test]
    fn post_hook_meldet_und_kaputter_hook_wird_vermerkt() {
        let ws = tmp("post");
        let hooks = Hooks::from_json(
            r#"{"post_tool": [
                {"command": "test -n \"$AGENTKIT_TOOL_RESULT\" && echo \"lint: $AGENTKIT_TOOL_ARGS\" && exit 2"},
                {"command": "exit 7"}
            ]}"#,
        )
        .unwrap();
        let f = hooks.wrap("write_file", echo_tool(), &ws, RunHandle::new());
        let out = f(json!({"path": "a.rs"})).unwrap();
        assert!(out.starts_with("lief mit"), "{out}");
        assert!(out.contains("meldet]\nlint: {\"path\":\"a.rs\"}"), "{out}");
        assert!(out.contains("fehlgeschlagen: exit=7"), "{out}");
    }

    /// Der Hook läuft im Workspace.
    #[cfg(unix)]
    #[test]
    fn hook_laeuft_im_workspace() {
        let ws = tmp("cwd");
        let hooks =
            Hooks::from_json(r#"{"post_tool": [{"command": "touch hook-war-hier"}]}"#).unwrap();
        let f = hooks.wrap("x", echo_tool(), &ws, RunHandle::new());
        f(json!({})).unwrap();
        assert!(ws.join("hook-war-hier").exists());
    }
}

#[cfg(test)]
mod event_tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentkit_hook_events_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `name` read in the shell the hooks run in (PowerShell on Windows).
    fn var(name: &str) -> String {
        if cfg!(windows) {
            format!("${{env:{name}}}")
        } else {
            format!("${{{name}}}")
        }
    }

    /// A command that appends the line `text` to `file` in the workspace.
    fn append(file: &str, text: &str) -> String {
        if cfg!(windows) {
            format!("Add-Content -Path '{file}' -Value \"{text}\"")
        } else {
            format!("echo \"{text}\" >> '{file}'")
        }
    }

    fn hooks(file: Value, ws: &Path) -> WorkspaceHooks {
        WorkspaceHooks::new(Arc::new(Hooks::from_json(&file.to_string()).unwrap()), ws)
    }

    #[test]
    fn new_events_are_parsed_and_matcher_belongs_to_tool_events() {
        let h = Hooks::from_json(
            r#"{"session_start": [{"command": "a"}], "session_end": [{"command": "b"}],
                "user_prompt": [{"command": "c"}], "stop": [{"command": "d", "timeout": 5}],
                "pre_tool": [{"matcher": "x", "command": "e"}]}"#,
        )
        .unwrap();
        assert_eq!(h.len(), 5);
        assert_eq!(h.stop[0].timeout, 5);
        for event in ["session_start", "session_end", "user_prompt", "stop"] {
            let err = Hooks::from_json(&format!(
                r#"{{"{event}": [{{"matcher": "x", "command": "y"}}]}}"#
            ))
            .unwrap_err();
            assert!(
                err.contains("only applies to pre_tool and post_tool"),
                "{err}"
            );
        }
    }

    /// Exit 2 blocks the prompt; the reason is the hook's output, which saw
    /// the prompt.
    #[test]
    fn user_prompt_hook_with_exit_2_blocks() {
        let ws = tmp("block");
        let command = format!("echo \"no: {}\"; exit 2", var("AGENTKIT_PROMPT"));
        let h = hooks(json!({"user_prompt": [{"command": command}]}), &ws);
        let err = h.user_prompt("ship it", None).unwrap_err();
        assert!(err.starts_with("blocked by user_prompt hook"), "{err}");
        assert!(err.ends_with("no: ship it"), "{err}");
    }

    /// A broken hook must not block the prompt.
    #[test]
    fn broken_user_prompt_hook_lets_the_prompt_through() {
        let ws = tmp("broken");
        let h = hooks(json!({"user_prompt": [{"command": "exit 7"}]}), &ws);
        assert_eq!(h.user_prompt("ship it", None), Ok(()));
    }

    /// The notifying events run in the workspace, each with its name and
    /// `stop` with the answer.
    #[test]
    fn session_and_stop_hooks_run_in_the_workspace() {
        let ws = tmp("notify");
        let line = append(
            "log.txt",
            &format!("{} {}", var("AGENTKIT_HOOK_EVENT"), var("AGENTKIT_ANSWER")),
        );
        let h = hooks(
            json!({
                "session_start": [{"command": line}],
                "stop": [{"command": line}],
                "session_end": [{"command": line}],
            }),
            &ws,
        );
        h.session_start();
        h.stop("the answer");
        h.session_end();
        let log = std::fs::read_to_string(ws.join("log.txt")).unwrap();
        let lines: Vec<&str> = log.lines().map(str::trim).collect();
        assert_eq!(lines, ["session_start", "stop the answer", "session_end"]);
    }
}
