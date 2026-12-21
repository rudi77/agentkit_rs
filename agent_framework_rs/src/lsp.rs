//! LSP diagnostics after edits (opt-in, no Python counterpart).
//!
//! After `write_file` or `edit_file` changed a file, a language server
//! configured for its extension gets the new text (`didOpen` the first time,
//! then `didChange`, plus `didSave` when requested). The tool waits a bounded
//! time for `textDocument/publishDiagnostics` of that file and appends the
//! errors and warnings to its result, so the agent sees a compile error at
//! once instead of only at the next build.
//!
//! ```json
//! {
//!   "lsp": {
//!     "rust": {"command": ["rust-analyzer"], "extensions": ["rs"], "wait_ms": 5000}
//!   }
//! }
//! ```
//!
//! **Where the servers come from.** Only the `lsp` block of the user config
//! (`<config_dir>/config.json`). A file in the repository is never read: a
//! language server is a program that starts without approval, the same trust
//! class as hooks. Without the block nothing changes, not even the tool list.
//!
//! **Protocol.** A small synchronous client: `Content-Length` framing over the
//! server's stdin/stdout, messages as `serde_json::Value`. A reader thread
//! answers the server's own requests at once (`workspace/configuration` with
//! one `null` per item, capability registration and progress creation with
//! `null`, everything else `-32601`) and hands diagnostics and responses to the
//! waiting tool call. Only push diagnostics: the client does not announce pull
//! diagnostics. Pull-only servers will time out.
//!
//! **Lifecycle.** A server starts lazily at the first edit of a matching file,
//! in the workspace, with the provider keys scrubbed like an MCP server
//! (`AGENTKIT_SCRUB_ENV`). `initialize` → `initialized`, then one document
//! sync per edit. A server that cannot start, does not answer `initialize`
//! within [`INIT_TIMEOUT`] or exits is reported once in the tool result and
//! stays off for the rest of the session. Dropping the last clone of the
//! coding tools sends `shutdown` + `exit`; a server that has not exited after
//! [`SHUTDOWN_GRACE`] is killed together with its children.
//!
//! **Output.** Severity 1 and 2 only (a missing severity counts as an error),
//! at most [`MAX_LINES`] lines, only for the edited file. Diagnostics the server
//! publishes for other files during the wait are dropped.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::agent::{stopped, Cancel};
use crate::jsonrpc::{error_msg, notification, result_msg};

/// How long a tool call waits for the first diagnostics of the edited file
/// when the config names no `wait_ms`.
pub const DEFAULT_WAIT_MS: u64 = 3_000;

/// Upper bound for `wait_ms`: every edit of a matching file waits up to this
/// long, a typo with an extra zero must not stall the agent for minutes.
const MAX_WAIT_MS: u64 = 60_000;

/// After a publish, how long further publishes may replace it when the config
/// names no `settle_ms`. Servers often publish twice (an empty list first, or
/// syntax errors before type errors); the last one counts.
pub const DEFAULT_SETTLE_MS: u64 = 300;

/// How long `initialize` may take before the server counts as unavailable.
pub const INIT_TIMEOUT: Duration = Duration::from_secs(10);

/// At shutdown: how long to wait for the `shutdown` response, and again for
/// the process to exit, before it is killed.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// Diagnostic lines appended to one tool result.
pub const MAX_LINES: usize = 20;

/// Characters of one diagnostic message; longer ones are cut.
const MAX_MESSAGE_CHARS: usize = 200;

/// Size limit of one message body; a larger `Content-Length` ends the
/// connection instead of allocating it. Same bound as the JSON-RPC line reader.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Size limit of one header line.
const MAX_HEADER_BYTES: u64 = 1024;

/// A busy server can keep publishing project diagnostics between tool calls.
/// Bound the backlog without blocking replies to server requests.
const INBOX_CAPACITY: usize = 32;

/// One language server from the `lsp` block of the user config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspServerConfig {
    /// The key in the `lsp` block; also sent as the `languageId`.
    pub language: String,
    /// Program and arguments, started without a shell.
    pub command: Vec<String>,
    /// File extensions without the dot, lowercase.
    pub extensions: Vec<String>,
    /// Overall diagnostic budget per edit, including the settling period.
    pub wait: Duration,
    /// How long a later publication can supersede an earlier one.
    pub settle: Duration,
}

/// Parses the `lsp` block of the user config. Invalid entries are skipped
/// with a warning each, so one typo does not switch off the other servers.
/// An extension claimed twice stays with the first entry (entries in name
/// order).
pub fn parse_lsp_config(block: &Value) -> (Vec<LspServerConfig>, Vec<String>) {
    let mut servers: Vec<LspServerConfig> = Vec::new();
    let mut warnings = Vec::new();
    let Some(map) = block.as_object() else {
        if !block.is_null() {
            warnings.push("'lsp' must be an object".to_string());
        }
        return (servers, warnings);
    };
    for (name, entry) in map {
        match parse_entry(name, entry) {
            Ok(mut cfg) => {
                cfg.extensions.retain(|ext| {
                    let owner = servers.iter().find(|s| s.extensions.contains(ext));
                    if let Some(owner) = owner {
                        warnings.push(format!(
                            "lsp.{name}: extension '{ext}' already belongs to lsp.{}",
                            owner.language
                        ));
                    }
                    owner.is_none()
                });
                if !cfg.extensions.is_empty() {
                    servers.push(cfg);
                }
            }
            Err(e) => warnings.push(format!("lsp.{name}: {e}")),
        }
    }
    (servers, warnings)
}

fn parse_entry(name: &str, entry: &Value) -> Result<LspServerConfig, String> {
    if name.trim().is_empty() {
        return Err("empty language name".to_string());
    }
    let strings = |key: &str| -> Result<Vec<String>, String> {
        let list = entry[key]
            .as_array()
            .ok_or_else(|| format!("'{key}' must be a list of strings"))?;
        let items: Vec<String> = list
            .iter()
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            })
            .collect::<Option<_>>()
            .ok_or_else(|| format!("'{key}' must hold non-empty strings"))?;
        if items.is_empty() {
            return Err(format!("'{key}' must not be empty"));
        }
        Ok(items)
    };
    let command = strings("command")?;
    let extensions: Vec<_> = strings("extensions")?
        .into_iter()
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .collect();
    if extensions
        .iter()
        .any(|e| e.is_empty() || e.contains(['.', '/', '\\']))
    {
        return Err("'extensions' must contain file extensions".to_string());
    }
    let millis = |key: &str, default: u64| -> Result<Duration, String> {
        match &entry[key] {
            Value::Null => Ok(Duration::from_millis(default)),
            v => v
                .as_u64()
                .map(|ms| Duration::from_millis(ms.min(MAX_WAIT_MS)))
                .ok_or_else(|| format!("'{key}' must be a number of milliseconds")),
        }
    };
    Ok(LspServerConfig {
        language: name.trim().to_string(),
        command,
        extensions,
        wait: millis("wait_ms", DEFAULT_WAIT_MS)?,
        settle: millis("settle_ms", DEFAULT_SETTLE_MS)?,
    })
}

/// State of one configured server.
enum Slot {
    /// Not started yet: no matching file was edited.
    Idle,
    Running(Server),
    /// Failed once; the note went into one tool result.
    Off,
}

/// The configured language servers of one session, shared by every clone of
/// the coding tools. Each work attempt builds its own set for its workspace.
pub struct Lsp {
    configs: Vec<LspServerConfig>,
    /// Parallel to `configs`; one lock per server, so a slow server does not
    /// hold up edits in another language.
    slots: Vec<Mutex<Slot>>,
}

impl Lsp {
    /// `None` when `configs` is empty.
    pub fn new(mut configs: Vec<LspServerConfig>) -> Option<Lsp> {
        if configs.is_empty() {
            return None;
        }
        let limit = Duration::from_millis(MAX_WAIT_MS);
        for config in &mut configs {
            config.wait = config.wait.min(limit);
            config.settle = config.settle.min(config.wait);
        }
        let slots = configs.iter().map(|_| Mutex::new(Slot::Idle)).collect();
        Some(Lsp { configs, slots })
    }

    /// The servers from the `lsp` block of `<config_dir>/config.json`. A
    /// broken entry is reported on stderr and skipped (as with hooks: silence
    /// would leave the user wondering, aborting would make a typo fatal).
    pub fn from_user_config() -> Option<Lsp> {
        let path = crate::config::config_path()?;
        let text = std::fs::read_to_string(&path).ok()?;
        // A syntax error is already reported by `load_user_config`.
        let cfg: Value = serde_json::from_str(&text).ok()?;
        let (configs, warnings) = parse_lsp_config(&cfg["lsp"]);
        for w in warnings {
            eprintln!("[WARN] {}: {w}", path.display());
        }
        Lsp::new(configs)
    }

    /// The configured servers, in the order they are matched.
    pub fn configs(&self) -> &[LspServerConfig] {
        &self.configs
    }

    /// Syncs `text` (the new content of `file`) to the server for its
    /// extension and returns the note to append to the tool result: the
    /// diagnostics, "none", or once the reason the server went off. `None`
    /// when no server matches or the server is already off.
    ///
    /// `shown` is the path as the model wrote it, used in the diagnostic
    /// lines. Blocks up to the server's `wait` (plus `INIT_TIMEOUT` on the
    /// first call); `cancel` ends the wait early with what arrived so far.
    pub(crate) fn after_edit(
        &self,
        workspace: &Path,
        file: &Path,
        shown: &str,
        text: &str,
        cancel: Option<&Cancel>,
    ) -> Option<String> {
        let ext = file.extension()?.to_str()?.to_ascii_lowercase();
        let i = self
            .configs
            .iter()
            .position(|c| c.extensions.contains(&ext))?;
        let cfg = &self.configs[i];
        let mut slot = self.slots[i].lock().unwrap_or_else(|p| p.into_inner());
        if stopped(cancel) {
            return None;
        }
        if let Slot::Idle = *slot {
            match Server::start(cfg, workspace, cancel) {
                Ok(server) => *slot = Slot::Running(server),
                Err(_) if stopped(cancel) => return None,
                Err(e) => {
                    *slot = Slot::Off;
                    return Some(off_note(cfg, &e));
                }
            }
        }
        let Slot::Running(server) = &mut *slot else {
            return None;
        };
        match server.check(cfg, file, text, cancel) {
            Ok(diagnostics) => Some(render(cfg, shown, diagnostics.as_deref())),
            Err(e) => {
                // Replacing the slot drops the server: shutdown, then kill.
                *slot = Slot::Off;
                Some(off_note(cfg, &e))
            }
        }
    }
}

fn off_note(cfg: &LspServerConfig, reason: &str) -> String {
    format!(
        "\n\nLSP ({}): server unavailable, off for this session: {reason}",
        cfg.language
    )
}

/// The note for one edit. `None` = nothing arrived within the wait.
fn render(cfg: &LspServerConfig, shown: &str, diagnostics: Option<&[Value]>) -> String {
    let Some(diagnostics) = diagnostics else {
        return format!(
            "\n\nLSP ({}): no diagnostics within {} ms.",
            cfg.language,
            cfg.wait.as_millis()
        );
    };
    // A missing severity is up to the client (spec); an error is the safe read.
    let severity = |d: &Value| d["severity"].as_u64().unwrap_or(1);
    let position = |d: &Value| {
        let start = &d["range"]["start"];
        (
            start["line"].as_u64().unwrap_or(0),
            start["character"].as_u64().unwrap_or(0),
        )
    };
    let mut relevant: Vec<&Value> = diagnostics
        .iter()
        .filter(|d| matches!(severity(d), 1 | 2))
        .collect();
    relevant.sort_by_key(|d| (severity(d), position(d)));
    let errors = relevant.iter().filter(|d| severity(d) == 1).count();
    let warnings = relevant.len() - errors;
    if relevant.is_empty() {
        return format!("\n\nLSP ({}): no errors or warnings.", cfg.language);
    }
    let mut out = format!(
        "\n\nLSP ({}): {errors} error(s), {warnings} warning(s)",
        cfg.language
    );
    for d in relevant.iter().take(MAX_LINES) {
        let (line, col) = position(d);
        let kind = if severity(d) == 1 { "error" } else { "warning" };
        let full = d["message"].as_str().unwrap_or("").trim();
        let first_line = full.lines().next().unwrap_or("");
        let mut message: String = first_line.chars().take(MAX_MESSAGE_CHARS).collect();
        if message.len() < full.len() {
            message.push('…');
        }
        let code = match &d["code"] {
            Value::String(s) => format!(
                " [{}]",
                s.lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(64)
                    .collect::<String>()
            ),
            Value::Number(n) => format!(" [{n}]"),
            _ => String::new(),
        };
        out.push_str(&format!(
            "\n{shown}:{}:{}: {kind}: {message}{code}",
            line.saturating_add(1),
            col.saturating_add(1)
        ));
    }
    if relevant.len() > MAX_LINES {
        out.push_str(&format!("\n… {} more", relevant.len() - MAX_LINES));
    }
    out
}

/// One running language server.
struct Server {
    child: Child,
    out: Option<Arc<SyncSender<Value>>>,
    inbox: Receiver<Value>,
    /// Incremental sync needs the end of the previous text, not the text itself.
    documents: HashMap<String, (i64, Value)>,
    incremental: bool,
    save: bool,
    include_text: bool,
    /// `initialize` succeeded: only then does shutdown speak the protocol.
    initialized: bool,
}

impl Server {
    /// Starts the process and runs the handshake.
    fn start(
        cfg: &LspServerConfig,
        workspace: &Path,
        cancel: Option<&Cancel>,
    ) -> Result<Server, String> {
        let (program, args) = cfg.command.split_first().ok_or("empty command")?;
        let mut cmd = Command::new(crate::mcp::resolve_command(program, None));
        cmd.args(args)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::coding::scrub_provider_keys(&mut cmd);
        // Own process group so the kill at shutdown takes the server's
        // children along (see `kill_tree`).
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start '{program}': {e}"))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            crate::coding::kill_tree(&mut child);
            return Err("no stdio pipes".to_string());
        };
        let out = spawn_writer(stdin);
        let (tx, inbox) = sync_channel(INBOX_CAPACITY);
        spawn_reader(stdout, Arc::downgrade(&out), tx);
        // From here on `Drop` cleans up, also when the handshake fails.
        let mut server = Server {
            child,
            out: Some(out),
            inbox,
            documents: HashMap::new(),
            incremental: false,
            save: false,
            include_text: false,
            initialized: false,
        };
        server.initialize(workspace, cancel)?;
        Ok(server)
    }

    fn initialize(&mut self, workspace: &Path, cancel: Option<&Cancel>) -> Result<(), String> {
        let root = file_uri(workspace);
        let name = workspace
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "agentkit", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": root,
            "workspaceFolders": [{"uri": root, "name": name}],
            "capabilities": {
                "textDocument": {
                    "synchronization": {"didSave": true},
                    "publishDiagnostics": {"versionSupport": true}
                },
                "workspace": {"configuration": true}
            }
        });
        self.send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params}))?;
        let result = self
            .response(1, INIT_TIMEOUT, cancel)
            .map_err(|e| format!("initialize: {e}"))?;
        if !result["capabilities"].is_object() {
            return Err("initialize: missing server capabilities".into());
        }
        let sync = &result["capabilities"]["textDocumentSync"];
        match sync.as_u64().or_else(|| sync["change"].as_u64()) {
            Some(0) => return Err("server disabled document synchronization".into()),
            Some(2) => self.incremental = true,
            _ => {}
        }
        self.save = sync["save"] == true || sync["save"].is_object();
        self.include_text = sync["save"]["includeText"] == true;
        self.send(notification("initialized", json!({})))?;
        self.initialized = true;
        Ok(())
    }

    fn send(&self, msg: Value) -> Result<(), String> {
        self.out
            .as_ref()
            .ok_or("connection closed")?
            .try_send(msg)
            .map_err(|e| match e {
                std::sync::mpsc::TrySendError::Full(_) => "server stopped reading".into(),
                std::sync::mpsc::TrySendError::Disconnected(_) => "server exited".into(),
            })
    }

    /// Waits for the response to `id`; everything else that arrives meanwhile
    /// is dropped (diagnostics before the first edit concern no edit).
    fn response(
        &self,
        id: u64,
        timeout: Duration,
        cancel: Option<&Cancel>,
    ) -> Result<Value, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if stopped(cancel) {
                return Err("cancelled".into());
            }
            if left.is_zero() {
                return Err(format!("no answer within {} s", timeout.as_secs()));
            }
            let msg = match self
                .inbox
                .recv_timeout(left.min(Duration::from_millis(100)))
            {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err("server exited".to_string()),
            };
            if msg.get("method").is_none() && msg["id"].as_u64() == Some(id) {
                if let Some(error) = msg.get("error") {
                    let reason = error["message"].as_str().unwrap_or("unknown error");
                    return Err(format!(
                        "server error: {}",
                        reason.chars().take(MAX_MESSAGE_CHARS).collect::<String>()
                    ));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    /// One edit: drop stale messages, sync the text, wait for diagnostics.
    fn check(
        &mut self,
        cfg: &LspServerConfig,
        file: &Path,
        text: &str,
        cancel: Option<&Cancel>,
    ) -> Result<Option<Vec<Value>>, String> {
        self.drain()?;
        let uri = file_uri(file);
        let version = self.sync(&uri, &cfg.language, text)?;
        self.diagnostics(&uri_key(&uri), version, cfg, cancel)
    }

    /// Drops what arrived since the last edit: a publish from then describes
    /// an older text.
    fn drain(&self) -> Result<(), String> {
        for _ in 0..INBOX_CAPACITY {
            match self.inbox.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => return Err("server exited".to_string()),
            }
        }
        Ok(())
    }

    /// `didOpen` (first edit of the file) or `didChange` with the full text,
    /// then optional `didSave` (some servers, rust-analyzer's `cargo check` among them,
    /// only check on save). Returns the document version sent.
    fn sync(&mut self, uri: &str, language: &str, text: &str) -> Result<i64, String> {
        let key = uri_key(uri);
        let version = match self.documents.get(&key) {
            None => {
                self.send(notification(
                    "textDocument/didOpen",
                    json!({"textDocument": {
                        "uri": uri, "languageId": language, "version": 1, "text": text}}),
                ))?;
                1
            }
            Some((v, end)) => {
                let version = v + 1;
                let mut change = json!({"text": text});
                if self.incremental {
                    change["range"] = json!({"start": {"line": 0, "character": 0}, "end": end});
                }
                let mut params = json!({"textDocument": {"uri": uri, "version": version}});
                params["contentChanges"] = Value::Array(vec![change]);
                self.send(notification("textDocument/didChange", params))?;
                version
            }
        };
        let end = if self.incremental {
            document_end(text)
        } else {
            Value::Null
        };
        self.documents.insert(key, (version, end));
        if self.save {
            let mut params = json!({"textDocument": {"uri": uri}});
            if self.include_text {
                params["text"] = json!(text);
            }
            self.send(notification("textDocument/didSave", params))?;
        }
        Ok(version)
    }

    /// The last publish for `key` within the wait: after each publish, up to
    /// `settle` more for a newer one, never past `wait`. `None` = nothing came.
    fn diagnostics(
        &self,
        key: &str,
        version: i64,
        cfg: &LspServerConfig,
        cancel: Option<&Cancel>,
    ) -> Result<Option<Vec<Value>>, String> {
        let deadline = Instant::now() + cfg.wait;
        let mut latest = None;
        let mut settled = deadline;
        loop {
            let now = Instant::now();
            if now >= settled || stopped(cancel) {
                return Ok(latest);
            }
            // Short slices so the stop button ends the wait quickly.
            let slice = (settled - now).min(Duration::from_millis(100));
            match self.inbox.recv_timeout(slice) {
                Ok(msg) => {
                    if let Some(list) = published_for(&msg, key, version) {
                        latest = Some(list);
                        settled = (Instant::now() + cfg.settle).min(deadline);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err("server exited".to_string()),
            }
        }
    }
}

/// LSP positions default to UTF-16. CRLF counts as one line break.
fn document_end(text: &str) -> Value {
    let mut line = 0;
    let mut character = 0;
    let mut cr = false;
    for c in text.chars() {
        match c {
            '\n' if cr => {}
            '\r' | '\n' => {
                line += 1;
                character = 0;
            }
            _ => character += c.len_utf16(),
        }
        cr = c == '\r';
    }
    json!({"line": line, "character": character})
}

/// Accept only diagnostics for this file and, when supplied, this version.
fn published_for(msg: &Value, key: &str, version: i64) -> Option<Vec<Value>> {
    if msg["method"] != "textDocument/publishDiagnostics" {
        return None;
    }
    let params = &msg["params"];
    if uri_key(params["uri"].as_str()?) != key {
        return None;
    }
    if params["version"].as_i64().is_some_and(|v| v != version) {
        return None;
    }
    params["diagnostics"].as_array().cloned()
}

/// LSP shutdown: `shutdown` request, `exit` notification, close stdin, then
/// kill the process tree if it is still there. `Child::drop` alone would
/// leave the server running.
impl Drop for Server {
    fn drop(&mut self) {
        if self.initialized
            && self
                .send(json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown"}))
                .is_ok()
        {
            let _ = self.response(2, SHUTDOWN_GRACE, None);
            let _ = self.send(json!({"jsonrpc": "2.0", "method": "exit"}));
        }
        self.out.take();
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Only while unreaped: after `wait` the PID (= group id) may be reused.
        if matches!(self.child.try_wait(), Ok(None)) {
            crate::coding::kill_tree(&mut self.child);
        }
    }
}

/// A stopped server can fill its stdin pipe even on a single edit. Keep
/// writes off both the caller and the reader so deadlines and kill still work.
fn spawn_writer(mut stdin: ChildStdin) -> Arc<SyncSender<Value>> {
    let (tx, rx) = sync_channel(16);
    std::thread::spawn(move || {
        for msg in rx {
            if write_message(&mut stdin, &msg).is_err() {
                break;
            }
        }
    });
    Arc::new(tx)
}

/// Reads the server's stdout until it ends. Server requests are answered
/// here, so a server that waits for an answer is never blocked by a tool call
/// that is not running; responses and diagnostics go to `tx`, other
/// notifications (log messages, progress) are dropped. Holds only a weak
/// reference to the writer, so dropping the server still closes its stdin.
fn spawn_reader(stdout: ChildStdout, out: Weak<SyncSender<Value>>, tx: SyncSender<Value>) {
    std::thread::spawn(move || {
        let mut input = BufReader::new(stdout);
        while let Ok(Some(body)) = read_message(&mut input) {
            // A broken body is skipped: the framing still says where the next
            // message starts.
            let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
                continue;
            };
            match (msg.get("method"), msg.get("id")) {
                (Some(_), Some(_)) => {
                    let Some(out) = out.upgrade() else { return };
                    if out.try_send(reply_to(&msg)).is_err() {
                        return;
                    }
                }
                (Some(m), None) if m != "textDocument/publishDiagnostics" => {}
                _ => {
                    if let Err(std::sync::mpsc::TrySendError::Disconnected(_)) = tx.try_send(msg) {
                        return;
                    }
                }
            }
        }
    });
}

/// The answer to a request from the server. The client offers no features
/// beyond diagnostics, so the answers say "nothing" in the shape each method
/// expects.
fn reply_to(msg: &Value) -> Value {
    let id = &msg["id"];
    match msg["method"].as_str().unwrap_or("") {
        "workspace/configuration" => {
            let n = msg["params"]["items"].as_array().map_or(0, Vec::len);
            result_msg(id, Value::Array(vec![Value::Null; n]))
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest"
        | "workspace/diagnostic/refresh"
        | "workspace/semanticTokens/refresh"
        | "workspace/inlayHint/refresh"
        | "workspace/codeLens/refresh" => result_msg(id, Value::Null),
        "workspace/applyEdit" => result_msg(
            id,
            json!({"applied": false, "failureReason": "the client does not apply edits"}),
        ),
        _ => error_msg(id, -32601, "Method not found"),
    }
}

/// Writes one message with its `Content-Length` header and flushes.
pub(crate) fn write_message(out: &mut impl Write, msg: &Value) -> io::Result<()> {
    let body = msg.to_string();
    write!(out, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    out.flush()
}

/// Reads one message body. `Ok(None)` at the end of the input; `Err` for
/// broken framing (missing or oversized `Content-Length`, an overlong header
/// line), after which the stream cannot be resynchronised. Headers other than
/// `Content-Length` (`Content-Type`) are ignored.
pub(crate) fn read_message(input: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let invalid = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = input.by_ref().take(MAX_HEADER_BYTES).read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        if !line.ends_with('\n') {
            if n as u64 >= MAX_HEADER_BYTES {
                return Err(invalid("header line too long"));
            }
            return Ok(None);
        }
        let header = line.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        let (name, value) = header
            .split_once(':')
            .ok_or_else(|| invalid("header without ':'"))?;
        if name.trim().eq_ignore_ascii_case("content-length") {
            let n: usize = value
                .trim()
                .parse()
                .map_err(|_| invalid("invalid Content-Length"))?;
            length = Some(n);
        }
    }
    let length = length.ok_or_else(|| invalid("message without Content-Length"))?;
    if length > MAX_BODY_BYTES {
        return Err(invalid("message too large"));
    }
    let mut body = vec![0; length];
    match input.read_exact(&mut body) {
        Ok(()) => Ok(Some(body)),
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(e),
    }
}

/// `file://` URI of an absolute path. Everything but unreserved characters,
/// `/` and `:` is percent-encoded; Windows paths get forward slashes and a
/// leading `/` before the drive (`file:///C:/x`), UNC paths keep the host
/// (`file://server/share`).
pub(crate) fn file_uri(path: &Path) -> String {
    let path = path.to_string_lossy();
    let p = if cfg!(windows) || !path.starts_with('/') {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    };
    let mut uri = if p.starts_with("//") {
        String::from("file:")
    } else if p.starts_with('/') {
        String::from("file://")
    } else {
        String::from("file:///")
    };
    for b in p.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/:".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

/// A URI in the form used to compare it: percent-decoded, and on Windows
/// lowercased, because servers spell the same file differently
/// (`file:///c%3A/x` vs. `file:///C:/x`).
pub(crate) fn uri_key(uri: &str) -> String {
    let bytes = uri.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8_lossy(&out).into_owned();
    if cfg!(windows) {
        decoded.to_lowercase()
    } else {
        decoded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(language: &str) -> LspServerConfig {
        LspServerConfig {
            language: language.to_string(),
            command: vec!["x".to_string()],
            extensions: vec!["rs".to_string()],
            wait: Duration::from_millis(DEFAULT_WAIT_MS),
            settle: Duration::from_millis(DEFAULT_SETTLE_MS),
        }
    }

    #[test]
    fn framing_round_trips_and_ignores_other_headers() {
        let mut buf = Vec::new();
        write_message(&mut buf, &json!({"a": "ü"})).unwrap();
        let text = String::from_utf8(buf.clone()).unwrap();
        // The length counts bytes, not characters.
        assert!(text.starts_with("Content-Length: 10\r\n\r\n"), "{text}");
        let mut input = Vec::from(&b"Content-Type: application/vscode-jsonrpc\r\n"[..]);
        input.extend_from_slice(&buf);
        input.extend_from_slice(b"content-length: 2\r\n\r\n{}");
        let mut r = io::Cursor::new(input);
        let first = read_message(&mut r).unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&first).unwrap(),
            json!({"a": "ü"})
        );
        assert_eq!(read_message(&mut r).unwrap().unwrap(), b"{}");
        assert!(read_message(&mut r).unwrap().is_none());
    }

    #[test]
    fn broken_framing_is_an_error_and_a_cut_body_the_end() {
        let read = |s: &str| read_message(&mut io::Cursor::new(s.as_bytes().to_vec()));
        assert!(read("Content-Length: x\r\n\r\n").is_err());
        assert!(read("no colon\r\n\r\n").is_err());
        assert!(read("\r\n{}").is_err());
        assert!(read(&format!("Content-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1)).is_err());
        assert!(read(&format!("X: {}\r\n", "a".repeat(2000))).is_err());
        assert!(read("Content-Length: 10\r\n\r\n{}").unwrap().is_none());
    }

    #[test]
    fn config_entries_are_checked_one_by_one() {
        let (servers, warnings) = parse_lsp_config(&json!({
            "rust": {"command": ["rust-analyzer"], "extensions": [".RS"], "wait_ms": 999999},
            "python": {"command": [], "extensions": ["py"]},
            "rustfmt": {"command": ["other"], "extensions": ["rs", "ron"], "settle_ms": 50},
            "ts": {"command": "typescript-language-server", "extensions": ["ts"]}
        }));
        assert_eq!(servers.len(), 2, "{servers:?}");
        assert_eq!(servers[0].language, "rust");
        assert_eq!(servers[0].extensions, vec!["rs"]);
        assert_eq!(servers[0].wait, Duration::from_millis(MAX_WAIT_MS));
        assert_eq!(servers[0].settle, Duration::from_millis(DEFAULT_SETTLE_MS));
        // `rs` stays with the first entry, `ron` goes to the second.
        assert_eq!(servers[1].language, "rustfmt");
        assert_eq!(servers[1].extensions, vec!["ron"]);
        assert_eq!(servers[1].settle, Duration::from_millis(50));
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings
            .iter()
            .any(|w| w.starts_with("lsp.python: 'command'")));
        assert!(warnings.iter().any(|w| w.starts_with("lsp.ts: 'command'")));
        assert!(warnings.iter().any(|w| w.contains("'rs' already belongs")));
        assert!(parse_lsp_config(&Value::Null).0.is_empty());
        assert_eq!(parse_lsp_config(&json!([1])).1.len(), 1);
        assert!(Lsp::new(Vec::new()).is_none());
    }

    #[test]
    fn render_keeps_errors_and_warnings_sorted_and_capped() {
        let diag = |sev: Option<u64>, line: u64, msg: &str| {
            let mut d = json!({"range": {"start": {"line": line, "character": 4}},
                               "message": msg, "code": "E1"});
            if let Some(s) = sev {
                d["severity"] = json!(s);
            }
            d
        };
        let list = vec![
            diag(Some(2), 1, "unused"),
            diag(Some(3), 0, "info"),
            diag(None, 5, "no severity\nsecond line"),
            diag(Some(1), 2, "mismatched"),
        ];
        let out = render(&cfg("rust"), "src/a.rs", Some(&list));
        assert_eq!(
            out,
            "\n\nLSP (rust): 2 error(s), 1 warning(s)\n\
             src/a.rs:3:5: error: mismatched [E1]\n\
             src/a.rs:6:5: error: no severity… [E1]\n\
             src/a.rs:2:5: warning: unused [E1]"
        );
        let many: Vec<Value> = (0..25).map(|i| diag(Some(1), i, "x")).collect();
        let out = render(&cfg("rust"), "a.rs", Some(&many));
        assert_eq!(
            out.lines().filter(|l| l.starts_with("a.rs:")).count(),
            MAX_LINES
        );
        assert!(out.ends_with("\n… 5 more"), "{out}");
        assert!(
            render(&cfg("rust"), "a.rs", Some(&[diag(Some(4), 0, "hint")]))
                .ends_with("no errors or warnings.")
        );
        assert!(render(&cfg("rust"), "a.rs", None).ends_with("no diagnostics within 3000 ms."));
    }

    #[test]
    fn uris_are_encoded_and_compared_like_servers_spell_them() {
        assert_eq!(
            file_uri(Path::new("/home/u/a b#.rs")),
            "file:///home/u/a%20b%23.rs"
        );
        assert_eq!(file_uri(Path::new(r"C:\x\ä.rs")), "file:///C:/x/%C3%A4.rs");
        assert_eq!(
            file_uri(Path::new(r"\\server\share\a.rs")),
            "file://server/share/a.rs"
        );
        assert_eq!(
            uri_key("file:///x/%C3%A4%20.rs"),
            uri_key("file:///x/ä .rs")
        );
        // A cut escape stays as it is.
        assert_eq!(uri_key("file:///x%2"), "file:///x%2");
        if cfg!(windows) {
            assert_eq!(uri_key("file:///c%3A/X.rs"), uri_key("file:///C:/x.rs"));
        }
    }

    #[test]
    fn stale_or_foreign_publishes_are_ignored() {
        let publish = |uri: &str, version: Option<i64>| {
            let mut m = json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics",
                "params": {"uri": uri, "diagnostics": [{"message": "m"}]}});
            if let Some(v) = version {
                m["params"]["version"] = json!(v);
            }
            m
        };
        let key = uri_key("file:///a.rs");
        assert!(published_for(&publish("file:///a.rs", None), &key, 2).is_some());
        assert!(published_for(&publish("file:///a.rs", Some(2)), &key, 2).is_some());
        assert!(published_for(&publish("file:///a.rs", Some(1)), &key, 2).is_none());
        assert!(published_for(&publish("file:///a.rs", Some(3)), &key, 2).is_none());
        let mut malformed = publish("file:///a.rs", Some(2));
        malformed["params"]["diagnostics"] = Value::Null;
        assert!(published_for(&malformed, &key, 2).is_none());
        assert!(published_for(&publish("file:///b.rs", None), &key, 2).is_none());
        assert!(published_for(&json!({"id": 1, "result": null}), &key, 2).is_none());
    }

    #[test]
    fn server_requests_get_an_answer_of_the_expected_shape() {
        let req = |method: &str, params: Value| json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
        let r = reply_to(&req("workspace/configuration", json!({"items": [{}, {}]})));
        assert_eq!(r["result"], json!([null, null]));
        assert_eq!(r["id"], 7);
        let r = reply_to(&req("window/workDoneProgress/create", json!({"token": 1})));
        assert!(r["result"].is_null() && r.get("error").is_none());
        let r = reply_to(&req("workspace/applyEdit", json!({})));
        assert_eq!(r["result"]["applied"], false);
        let r = reply_to(&req("x/unknown", json!({})));
        assert_eq!(r["error"]["code"], -32601);
    }
}
