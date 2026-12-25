//! Hooks — own shell commands at fixed points of a session.
//!
//! What for: a formatter or linter after every file change (`cargo fmt`,
//! `ruff`), a company policy before every shell command or prompt, an audit
//! log, a notification when the agent is done. The model does not need to
//! know about them: tool hooks sit inside the tool function itself.
//!
//! ```json
//! {
//!   "session_start": [{"command": "~/.agentkit/log.sh start"}],
//!   "user_prompt": [{"command": "python3 ~/.agentkit/prompt_policy.py"}],
//!   "pre_tool":  [{"matcher": "run_shell", "command": "python3 ~/.agentkit/policy.py"}],
//!   "post_tool": [{"matcher": "write_file|edit_file", "command": "cargo fmt", "timeout": 120}],
//!   "stop": [{"command": "notify-send 'agentkit is done'"}],
//!   "session_end": [{"command": "~/.agentkit/log.sh end"}],
//!   "work_notice": [{"command": "python3 ~/.agentkit/work_notice.py"}]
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
//!   into conversation or persistent REPL history. The turn ends as cancelled
//!   with the hook's output as the reason. Cache hits use the same check.
//! - `stop` — after a successful answer, including a cache hit, with its
//!   text in `AGENTKIT_ANSWER`. Failure sentinels do not trigger this hook.
//! - `session_start` / `session_end` — when a session begins and ends.
//! - `work_notice` — when a run of `agentkit work` needs a person (an item
//!   waits for approval, the run is blocked, a budget is used up). Gets one
//!   line of JSON on stdin, no text in variables. A stop of the run ends the
//!   command.
//!
//! On every event exit `0` means: all right, nothing happens. Any other code
//! means the hook itself is broken: the tool or turn runs anyway, and a note
//! makes it visible. A broken script should not block a run, but it should
//! not disappear silently either. `stop`, `session_start`, `session_end` and
//! `work_notice` only notify: they cannot block or continue anything, exit `2` only shows
//! their output to the user. `matcher` is only allowed on the two tool events.
//!
//! Cancellation interrupts a pending policy check and prevents the prompt
//! or tool call from proceeding.
//!
//! The arguments travel in one environment variable, and the operating system
//! limits its size (see [`MAX_ENV_ARGS`]). A `pre_tool` hook never runs without
//! the full arguments: a matched call whose arguments do not fit is refused,
//! hook and tool do not run, and the agent is told to split the call. A
//! `post_tool` hook then gets the start of the arguments with a marker at the
//! end. Both also hold when only the environment as a whole is too large.
//! What the command does with the variable is its own business: a hook that
//! passes the arguments on to another program's command line, which has limits
//! of its own, must exit `2` itself when that program does not start.
//! In prompt, answer and result variables,
//! embedded NULs become U+FFFD so the shell can receive the rest of the text.
//!
//! **Where the hooks come from.** `<config_dir>/hooks.json` (user-wide) and
//! the file in `AGENTKIT_HOOKS` (`--hooks FILE`). A file in the repository is
//! deliberately NOT loaded automatically: a hook runs code without approval,
//! and a foreign repo must not be able to take that over through a file.
//!
//! **Reach.** The tool hooks hang on the coding tools ([`crate::CodingTools`])
//! and thereby reach everyone who shares them: main agent, sub-agents, swarm
//! members and work-item agents. The same hooks wrap the MCP tools (through
//! the agent's tool registry) and every tool a frontend wraps with
//! [`crate::CodingTools::apply_hooks`] (the executable: the graph tools).
//! `user_prompt` and `stop` belong to the top-level turns of an agent built
//! by [`crate::build_coding_agent`]; sub-agents, swarm members and work items
//! have no turns of a user.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use regex::Regex;
use serde_json::Value;

use crate::agent::{stopped, Cancel, RunHandle};
use crate::coding::{run_with_input, run_with_timeout, user_shell_command, RunOutcome};
use crate::tools::{ToolFn, ToolRegistry};

/// Umgebungsvariable mit dem Pfad einer zusätzlichen Hook-Datei (`--hooks`).
pub const HOOKS_ENV: &str = "AGENTKIT_HOOKS";

/// Timeout je Hook, wenn die Datei keinen nennt.
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// So much of a text (tool result, prompt, answer) goes into an environment
/// variable — Windows limits one variable to 32,767 characters.
const MAX_ENV_TEXT: usize = 8_000;

const ARGS_VAR: &str = "AGENTKIT_TOOL_ARGS";

/// Largest value of [`ARGS_VAR`] in bytes: Linux limits `NAME=value` with its
/// terminator to 128 KiB. The same everywhere: macOS has no limit per
/// variable, and on Windows a value of this size arrives in the hook (see the
/// test at the limit), although the documentation names 32,767 characters.
const MAX_ENV_ARGS: usize = 128 * 1024 - ARGS_VAR.len() - "=\0".len();

/// Ends an argument text that was cut for a `post_tool` hook.
const CUT_MARKER: &str = "…[truncated]";

/// Start of the [`Outcome::Failed`] text of a command that did not start.
const NOT_STARTED: &str = "could not run: ";

/// The events that carry a `matcher`: only tool calls have a name to match.
const TOOL_EVENTS: [&str; 2] = ["pre_tool", "post_tool"];

#[derive(Debug, Clone)]
struct Hook {
    /// `None` = gilt für jedes Tool.
    matcher: Option<Regex>,
    command: String,
    timeout: u64,
}

/// Called right before the first `post_tool` hook of a call; what it returns
/// is called after the last one, however they ended.
pub(crate) type PostObserver = Arc<dyn Fn() -> Box<dyn FnOnce()> + Send + Sync>;

/// Wraps a tool whose own changes to files the coding tools do not record.
pub(crate) type ToolTracker = Arc<dyn Fn(ToolFn) -> ToolFn + Send + Sync>;

enum Outcome {
    Ok,
    Block(String),
    Failed(String),
    Cancelled,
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
    work_notice: Vec<Hook>,
}

impl Hooks {
    /// Parses a hook file (format see the module doc).
    pub fn from_json(text: &str) -> Result<Hooks, String> {
        let v: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
        let keys = v.as_object().ok_or("must be a JSON object")?.keys();
        // A misspelled event would switch its policy off. `$schema` and
        // `_comment` stay possible.
        for key in keys.filter(|k| !k.starts_with(['$', '_'])) {
            if !EVENTS.contains(&key.as_str()) {
                return Err(format!(
                    "unknown event '{key}', expected one of: {}",
                    EVENTS.join(", ")
                ));
            }
        }
        Ok(Hooks {
            pre: parse_list(&v, "pre_tool")?,
            post: parse_list(&v, "post_tool")?,
            session_start: parse_list(&v, "session_start")?,
            session_end: parse_list(&v, "session_end")?,
            user_prompt: parse_list(&v, "user_prompt")?,
            stop: parse_list(&v, "stop")?,
            work_notice: parse_list(&v, "work_notice")?,
        })
    }

    /// Load the user-wide `hooks.json` and the file named by [`HOOKS_ENV`].
    /// Skip unreadable or invalid files. Report each once per process because
    /// session events and agent builds load the same files repeatedly.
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
                        eprintln!("[WARN] Ignoring hooks from {}: {e}", path.display());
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
        self.work_notice.extend(other.work_notice);
    }

    pub fn len(&self) -> usize {
        self.pre.len()
            + self.post.len()
            + self.session_start.len()
            + self.session_end.len()
            + self.user_prompt.len()
            + self.stop.len()
            + self.work_notice.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn has_post_tool(&self) -> bool {
        !self.post.is_empty()
    }

    /// Wrap matching tool calls. Cancelling a pre-hook skips the tool.
    /// Without a matching hook the original function is returned unchanged.
    pub fn wrap(&self, name: &str, inner: ToolFn, workspace: &Path, run: RunHandle) -> ToolFn {
        self.wrap_observed(name, inner, workspace, run, None)
    }

    /// [`Self::wrap`] with an observer of the `post_tool` hooks.
    pub(crate) fn wrap_observed(
        &self,
        name: &str,
        inner: ToolFn,
        workspace: &Path,
        run: RunHandle,
        observe: Option<PostObserver>,
    ) -> ToolFn {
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
            let env = |event: &'static str, args_text: String| {
                vec![
                    ("AGENTKIT_HOOK_EVENT", event.to_string()),
                    ("AGENTKIT_TOOL", name.clone()),
                    (ARGS_VAR, args_text),
                ]
            };
            let args_fit = args_json.len() <= MAX_ENV_ARGS;
            if let Some(h) = pre.first().filter(|_| !args_fit) {
                return Ok(too_large(&name, h));
            }
            let cancel = run.cancel();
            let mut vermerke = String::new();
            for h in &pre {
                match h.run(
                    &workspace,
                    cancel.as_ref(),
                    &env("pre_tool", args_json.clone()),
                ) {
                    Outcome::Ok => {}
                    Outcome::Block(grund) => {
                        return Ok(format!("ABGELEHNT durch Hook »{}«: {grund}", h.command));
                    }
                    Outcome::Failed(e) if environment_too_large(&e) => {
                        return Ok(too_large(&name, h));
                    }
                    Outcome::Failed(e) => vermerke.push_str(&failed_note(h, &e)),
                    Outcome::Cancelled => return Ok("ERROR: cancelled before tool call".into()),
                }
            }
            // Cancellation can race with a normal exit of the last pre-hook.
            if stopped(cancel.as_ref()) {
                return Ok("ERROR: cancelled before tool call".into());
            }
            let mut result = inner(args)?;
            let hooks_done = observe.as_ref().filter(|_| !post.is_empty()).map(|o| o());
            for h in &post {
                let run = |args_text: String| {
                    let mut env = env("post_tool", args_text);
                    env.push(("AGENTKIT_TOOL_RESULT", env_text(&result)));
                    h.run(&workspace, cancel.as_ref(), &env)
                };
                let cut = || env_text(&args_json) + CUT_MARKER;
                let outcome = if args_fit {
                    match run(args_json.clone()) {
                        Outcome::Failed(e) if environment_too_large(&e) => run(cut()),
                        outcome => outcome,
                    }
                } else {
                    run(cut())
                };
                match outcome {
                    Outcome::Ok => {}
                    Outcome::Cancelled => break,
                    Outcome::Block(meldung) => {
                        result.push_str(&format!("\n\n[Hook »{}« meldet]\n{meldung}", h.command));
                    }
                    Outcome::Failed(e) => vermerke.push_str(&failed_note(h, &e)),
                }
            }
            if let Some(done) = hooks_done {
                done();
            }
            result.push_str(&vermerke);
            Ok(result)
        })
    }
}

/// Hooks bound to the workspace they run in. The tool hooks of the coding
/// tools know their workspace; the MCP hub, the agent's turns and the
/// session events do not, so they carry it here.
#[derive(Clone)]
pub struct WorkspaceHooks {
    hooks: Arc<Hooks>,
    workspace: PathBuf,
    /// Set by the coding tools these hooks come from, `None` without any.
    observe: Option<(PostObserver, ToolTracker)>,
}

/// By hand: the observer is a closure.
impl std::fmt::Debug for WorkspaceHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceHooks")
            .field("hooks", &self.hooks)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

impl WorkspaceHooks {
    pub fn new(hooks: Arc<Hooks>, workspace: &Path) -> Self {
        WorkspaceHooks {
            hooks,
            workspace: workspace.to_path_buf(),
            observe: None,
        }
    }

    /// Reports the `post_tool` hooks of every tool wrapped from here on, and
    /// the running time of the tools themselves.
    pub(crate) fn observed(mut self, observe: PostObserver, track: ToolTracker) -> Self {
        self.observe = Some((observe, track));
        self
    }

    /// The hooks of [`Hooks::from_env`], run in `workspace`.
    pub fn from_env(workspace: &str) -> Self {
        let workspace = if workspace.trim().is_empty() {
            "."
        } else {
            workspace
        };
        Self::new(Arc::new(Hooks::from_env()), Path::new(workspace))
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// [`Hooks::wrap`] in this workspace.
    pub fn wrap(&self, name: &str, inner: ToolFn, run: RunHandle) -> ToolFn {
        let (inner, observe) = match &self.observe {
            Some((observe, track)) => (track(inner), Some(observe.clone())),
            None => (inner, None),
        };
        self.hooks
            .wrap_observed(name, inner, &self.workspace, run, observe)
    }

    /// Wrap tools added since the snapshot. MCP and graph registries can
    /// also belong to a demo agent without coding tools.
    pub fn wrap_new(&self, registry: &mut ToolRegistry, before: &[String], run: &RunHandle) {
        if self.is_empty() {
            return;
        }
        for name in registry.names().into_iter().filter(|n| !before.contains(n)) {
            registry.wrap(&name, |f| self.wrap(&name, f, run.clone()));
        }
    }

    /// Prepare a session before any command can fail to start because the
    /// working directory does not exist. A failed setup aborts the session.
    pub fn start_session(workspace: &str) -> std::io::Result<Self> {
        let hooks = Self::from_env(workspace);
        if !hooks.is_empty() {
            std::fs::create_dir_all(&hooks.workspace)?;
        }
        hooks.session_start();
        Ok(hooks)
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
    /// Cancelling a check also returns `Err` so the prompt stays out of history.
    pub fn user_prompt(&self, prompt: &str, cancel: Option<&Cancel>) -> Result<(), String> {
        let env = [
            ("AGENTKIT_HOOK_EVENT", "user_prompt".to_string()),
            ("AGENTKIT_PROMPT", env_text(prompt)),
        ];
        for h in &self.hooks.user_prompt {
            match h.run(&self.workspace, cancel, &env) {
                Outcome::Ok => {}
                Outcome::Block(reason) => {
                    return Err(format!("blocked by user_prompt hook: {reason}"));
                }
                Outcome::Cancelled => return Err("cancelled during user_prompt hook".into()),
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

    pub fn has_work_notice(&self) -> bool {
        !self.hooks.work_notice.is_empty()
    }

    /// Runs the `work_notice` hooks with `notice` as one line of JSON on
    /// stdin. `cancel` ends a running hook and skips the rest.
    pub fn work_notice(&self, notice: &Value, cancel: &Cancel) {
        let input = ascii_json(notice) + "\n";
        self.notify_with(
            &self.hooks.work_notice,
            "work_notice",
            Vec::new(),
            Some(&input),
            Some(cancel),
        );
    }

    /// Runs the hooks of an event that only notifies. Without a run there is
    /// no stop button; the hook's timeout bounds it.
    fn notify(&self, hooks: &[Hook], event: &'static str, env: Vec<(&str, String)>) {
        self.notify_with(hooks, event, env, None, None);
    }

    fn notify_with(
        &self,
        hooks: &[Hook],
        event: &'static str,
        mut env: Vec<(&str, String)>,
        input: Option<&str>,
        cancel: Option<&Cancel>,
    ) {
        env.push(("AGENTKIT_HOOK_EVENT", event.to_string()));
        for h in hooks {
            match h.run_with(&self.workspace, cancel, &env, input) {
                Outcome::Ok => {}
                Outcome::Block(text) => {
                    crate::coding::warn_user(&format!("{event} hook »{}«: {text}", h.command))
                }
                Outcome::Cancelled => break,
                Outcome::Failed(e) => warn_failed(event, h, &e),
            }
        }
    }
}

impl Hook {
    fn matches(&self, tool: &str) -> bool {
        self.matcher.as_ref().is_none_or(|re| re.is_match(tool))
    }

    /// Runs the command in `workspace` with `env`; `cancel` ends it early.
    fn run(&self, workspace: &Path, cancel: Option<&Cancel>, env: &[(&str, String)]) -> Outcome {
        self.run_with(workspace, cancel, env, None)
    }

    /// [`Self::run`] with `input` on stdin; `None` = empty stdin.
    fn run_with(
        &self,
        workspace: &Path,
        cancel: Option<&Cancel>,
        env: &[(&str, String)],
        input: Option<&str>,
    ) -> Outcome {
        if stopped(cancel) {
            return Outcome::Cancelled;
        }
        let mut cmd = user_shell_command(&self.command);
        cmd.current_dir(workspace);
        for (key, value) in env {
            cmd.env(key, value);
        }
        let outcome = match input {
            Some(input) => run_with_input(cmd, input, self.timeout, cancel),
            None => run_with_timeout(cmd, self.timeout, cancel),
        };
        if stopped(cancel) {
            return Outcome::Cancelled;
        }
        match outcome {
            Ok(RunOutcome::Done(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                // Prefer stderr, but accept a reason written to stdout too.
                let text = if stderr.is_empty() { stdout } else { stderr };
                match out.status.code() {
                    Some(0) => Outcome::Ok,
                    Some(2) if text.is_empty() => Outcome::Block("(no reason given)".into()),
                    Some(2) => Outcome::Block(text),
                    code => Outcome::Failed(format!(
                        "exit={} {}",
                        code.map_or("?".to_string(), |c| c.to_string()),
                        text
                    )),
                }
            }
            Ok(RunOutcome::Timeout) => {
                Outcome::Failed(format!("timed out after {}s", self.timeout))
            }
            Ok(RunOutcome::Cancelled) => Outcome::Cancelled,
            Err(e) => Outcome::Failed(format!("{NOT_STARTED}{e}")),
        }
    }
}

/// `value` as JSON in plain ASCII: Windows PowerShell 5.1 decodes stdin with
/// the console code page, which would garble any other character. Outside
/// ASCII, JSON has only string content, so `\u` escapes are always valid.
fn ascii_json(value: &Value) -> String {
    let mut out = String::new();
    for c in value.to_string().chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// The start of `text` that fits into an environment variable.
fn env_text(text: &str) -> String {
    // Environment strings cannot contain NUL. Keep the rest of the text
    // visible to the policy instead of failing to spawn the command.
    text.chars()
        .take(MAX_ENV_TEXT)
        .map(|c| if c == '\0' { '\u{fffd}' } else { c })
        .collect()
}

/// Did the command not start because arguments and environment together exceed
/// the limit of the system (`E2BIG`, 7 on every Unix)? Windows has no such total.
fn environment_too_large(failed: &str) -> bool {
    cfg!(unix) && failed.starts_with(NOT_STARTED) && failed.contains("(os error 7)")
}

/// The result of a call whose arguments a `pre_tool` hook cannot receive. It
/// must not run unchecked. Which hook it was only the user learns: the command
/// may contain what the model should not see.
fn too_large(tool: &str, h: &Hook) -> String {
    warn_failed("pre_tool", h, "arguments too large, call refused");
    format!(
        "ERROR: {tool} did not run: its arguments are too large to be checked by a \
         pre_tool hook. Split the call into smaller ones."
    )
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

/// The events a hook file can name.
const EVENTS: [&str; 7] = [
    "pre_tool",
    "post_tool",
    "session_start",
    "session_end",
    "user_prompt",
    "stop",
    "work_notice",
];

fn parse_list(v: &Value, key: &str) -> Result<Vec<Hook>, String> {
    let Some(list) = v.get(key) else {
        return Ok(Vec::new());
    };
    let list = list
        .as_array()
        .ok_or_else(|| format!("'{key}' must be a list"))?;
    list.iter()
        .map(|h| {
            let mut keys = h.as_object().into_iter().flat_map(|h| h.keys());
            // `matchre` would extend the hook to every tool.
            if let Some(field) = keys.find(|k| {
                !k.starts_with(['$', '_'])
                    && !["matcher", "command", "timeout"].contains(&k.as_str())
            }) {
                return Err(format!("'{key}': unknown field '{field}'"));
            }
            let command = h["command"]
                .as_str()
                .filter(|c| !c.trim().is_empty())
                .ok_or_else(|| format!("'{key}': entry missing 'command'"))?
                .to_string();
            // A matcher on another event would silently match nothing or
            // everything; say so instead.
            if !TOOL_EVENTS.contains(&key) && h.get("matcher").is_some() {
                return Err(format!(
                    "'{key}': 'matcher' only applies to pre_tool and post_tool"
                ));
            }
            let matcher = match &h["matcher"] {
                Value::Null => "",
                Value::String(m) => m.trim(),
                _ => return Err(format!("'{key}': 'matcher' must be a string")),
            };
            let matcher = match matcher {
                "" | "*" => None,
                // Verankert: `edit_file` soll nicht auch `multi_edit_file`
                // treffen, nur weil der Name darin steckt.
                m => Some(
                    Regex::new(&format!("^(?:{m})$"))
                        .map_err(|e| format!("'{key}': invalid matcher '{m}': {e}"))?,
                ),
            };
            let timeout = match &h["timeout"] {
                Value::Null => DEFAULT_TIMEOUT_SECS,
                t => t
                    .as_u64()
                    .ok_or_else(|| format!("'{key}': 'timeout' must be whole seconds"))?,
            };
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
        let command = format!("{}; exit 7", append("ran.txt", "checked"));
        let h = hooks(json!({"user_prompt": [{"command": command}]}), &ws);
        assert_eq!(h.user_prompt("ship it", None), Ok(()));
        assert_eq!(
            std::fs::read_to_string(ws.join("ran.txt")).unwrap().trim(),
            "checked"
        );
    }

    fn no_op() -> ToolFn {
        Arc::new(|_| Ok("tool ran".to_string()))
    }

    /// Reads what a hook wrote. Windows PowerShell 5.1 does not write UTF-8.
    fn read(path: PathBuf) -> String {
        String::from_utf8_lossy(&std::fs::read(path).unwrap()).into_owned()
    }

    /// Arguments of exactly `len` bytes, plain ASCII.
    fn args_of(len: usize) -> Value {
        let empty = json!({"content": ""}).to_string().len();
        json!({"content": "x".repeat(len - empty)})
    }

    /// Up to the limit the hook decides; above it the call is refused without
    /// asking a hook that could not see the arguments.
    #[test]
    fn pre_hook_never_lets_oversized_arguments_through() {
        let ws = tmp("large_pre");
        // The hook must receive every byte, not only start.
        let length = if cfg!(windows) {
            "$($env:AGENTKIT_TOOL_ARGS.Length)"
        } else {
            "${#AGENTKIT_TOOL_ARGS}"
        };
        let command = format!("{}; exit 2", append("ran.txt", length));
        let h = hooks(
            json!({"pre_tool": [{"matcher": "write_file", "command": command}]}),
            &ws,
        );
        let f = h.wrap("write_file", no_op(), RunHandle::new());

        let out = f(args_of(MAX_ENV_ARGS)).unwrap();
        assert!(out.starts_with("ABGELEHNT durch Hook"), "{out}");
        assert_eq!(read(ws.join("ran.txt")).trim(), MAX_ENV_ARGS.to_string());

        std::fs::remove_file(ws.join("ran.txt")).unwrap();
        for len in [MAX_ENV_ARGS + 1, 140_000] {
            let out = f(args_of(len)).unwrap();
            assert!(out.starts_with("ERROR: write_file did not run"), "{out}");
            assert!(!out.contains("ran.txt"), "names the command: {out}");
            assert!(!ws.join("ran.txt").exists());
        }
        // No hook matches: the size does not matter.
        let other = h.wrap("edit_file", no_op(), RunHandle::new());
        assert_eq!(other(args_of(140_000)).unwrap(), "tool ran");
    }

    /// After the call nothing is left to refuse: the hook runs with the start
    /// of the arguments and a marker.
    #[test]
    fn post_hook_gets_oversized_arguments_cut() {
        let ws = tmp("large_post");
        let command = append("args.txt", &var("AGENTKIT_TOOL_ARGS"));
        let h = hooks(json!({"post_tool": [{"command": command}]}), &ws);
        let f = h.wrap("write_file", no_op(), RunHandle::new());
        assert_eq!(f(args_of(140_000)).unwrap(), "tool ran");
        let seen = read(ws.join("args.txt"));
        assert!(seen.contains("xxx") && seen.len() < 10_000);
        assert!(seen.trim().ends_with("[truncated]"), "{seen}");

        std::fs::remove_file(ws.join("args.txt")).unwrap();
        f(args_of(40_000)).unwrap();
        assert_eq!(read(ws.join("args.txt")).trim().len(), 40_000);
    }

    /// The arguments fit, the environment as a whole does not: the same two
    /// answers. Runs in a child with a small limit (a quarter of the stack
    /// size on Linux) that is already mostly used up.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_environment_is_handled_like_oversized_arguments() {
        const FILLER: &str = "AGENTKIT_TEST_FILLER";
        if std::env::var_os(FILLER).is_none() {
            let status = std::process::Command::new("sh")
                .args(["-c", "ulimit -s 1024 && exec \"$0\" \"$@\""])
                .arg(std::env::current_exe().unwrap())
                .arg("--exact")
                .arg("hooks::event_tests::a_full_environment_is_handled_like_oversized_arguments")
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env(FILLER, "x".repeat(80_000))
                .env("AGENTKIT_TEST_FILLER_2", "x".repeat(80_000))
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let ws = tmp("full_env");
        let pre = hooks(json!({"pre_tool": [{"command": "exit 0"}]}), &ws);
        let f = pre.wrap("write_file", no_op(), RunHandle::new());
        assert_eq!(f(args_of(1_000)).unwrap(), "tool ran");
        let out = f(args_of(MAX_ENV_ARGS)).unwrap();
        assert!(out.starts_with("ERROR: write_file did not run"), "{out}");

        let command = append("args.txt", &var("AGENTKIT_TOOL_ARGS"));
        let post = hooks(json!({"post_tool": [{"command": command}]}), &ws);
        let f = post.wrap("write_file", no_op(), RunHandle::new());
        assert_eq!(f(args_of(MAX_ENV_ARGS)).unwrap(), "tool ran");
        assert!(read(ws.join("args.txt")).trim().ends_with(CUT_MARKER));
    }

    /// The environment as a whole has a limit too. Only that start failure is
    /// a refusal; any other broken hook still lets the call through.
    #[test]
    fn only_a_too_large_environment_counts_as_too_large() {
        assert!(!environment_too_large(
            "could not run: No such file (os error 2)"
        ));
        assert!(!environment_too_large("exit=1 failed (os error 7)"));
        #[cfg(unix)]
        {
            let mut cmd = std::process::Command::new("true");
            for i in 0..100 {
                cmd.env(format!("LARGE_{i}"), "x".repeat(MAX_ENV_ARGS));
            }
            let Err(e) = run_with_timeout(cmd, 10, None) else {
                panic!("13 MB of environment must not fit");
            };
            assert!(environment_too_large(&format!("{NOT_STARTED}{e}")), "{e}");
        }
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

    /// A command that copies its stdin to `file` in the workspace.
    fn save_stdin(file: &str) -> String {
        if cfg!(windows) {
            format!("[IO.File]::WriteAllText(\"$PWD\\{file}\", [Console]::In.ReadToEnd())")
        } else {
            format!("cat > '{file}'")
        }
    }

    /// The notice arrives as one line of JSON, unchanged in every shell, and
    /// a hook that fails or does not read keeps neither the next one nor
    /// agentkit from going on.
    #[test]
    fn work_notice_arrives_on_stdin() {
        let ws = tmp("notice");
        let h = hooks(
            json!({"work_notice": [
                {"command": "exit 7"},
                {"command": save_stdin("notice.json")},
            ]}),
            &ws,
        );
        assert!(h.has_work_notice());
        let notice = json!({"title": "Prüfung \"$(x)\" 🚀\nzwei", "text": "x".repeat(100_000)});
        h.work_notice(&notice, &crate::agent::new_cancel());
        let saved = std::fs::read_to_string(ws.join("notice.json")).unwrap();
        assert!(saved.is_ascii());
        assert_eq!(saved.lines().count(), 1);
        assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), notice);
    }

    #[test]
    fn work_notice_ends_at_its_timeout_and_with_a_stop() {
        let ws = tmp("notice_end");
        let sleep = if cfg!(windows) {
            "Start-Sleep 60"
        } else {
            "sleep 60"
        };
        let started = std::time::Instant::now();
        let h = hooks(
            json!({"work_notice": [{"command": sleep, "timeout": 1}]}),
            &ws,
        );
        h.work_notice(&json!({}), &crate::agent::new_cancel());

        let h = hooks(json!({"work_notice": [{"command": sleep}]}), &ws);
        let cancel = crate::agent::new_cancel();
        std::thread::scope(|s| {
            s.spawn(|| h.work_notice(&json!({}), &cancel));
            std::thread::sleep(std::time::Duration::from_millis(300));
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(started.elapsed().as_secs() < 30);
    }
}
