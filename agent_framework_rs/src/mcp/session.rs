//! One connection to an MCP server: the session over either transport, its
//! handshake, and the link that starts a dead stdio server or an ended HTTP
//! session again (rules: see the documentation of [`super`]).

use super::{resolve_command, sanitize_tools, tool_name, McpServerSpec};
use crate::agent::{stopped, Cancel};
use crate::child_process::{self, Lifeline};
use crate::coding::ApproveFn;
use crate::jsonrpc::{self, Peer, RpcError};
use serde_json::{json, Value};
use std::collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::hash::{Hash, Hasher};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

// Bound the server-controlled data echoed in a stdio continuation request.
pub(super) const MAX_STDIO_CURSOR_BYTES: usize = 2048;

pub(super) fn stdio_cursor_fits(cursor: &str) -> bool {
    // Exclude the two JSON string quotes. Check the raw size first so we
    // never serialize a large server-supplied value just to reject it.
    cursor.len() <= MAX_STDIO_CURSOR_BYTES
        && serde_json::to_string(cursor).unwrap().len() <= MAX_STDIO_CURSOR_BYTES + 2
}

/// Wie lange auf die Antwort auf einen Handshake-Request gewartet wird. Kurz:
/// wer sich nicht zügig meldet, darf den Start des Agenten nicht aufhalten.
/// Per `AGENTKIT_MCP_HANDSHAKE_TIMEOUT` (Sekunden) überschreibbar — ein per
/// Paketmanager gestarteter Server (`uv run`, `npx -y`) löst beim ERSTEN Start
/// Abhängigkeiten auf, das dauert deutlich länger als der Warmstart.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Wie lange auf das Ergebnis eines `tools/call` gewartet wird. Großzügig — ein
/// MCP-Tool darf echte Arbeit tun (dieselbe Größenordnung wie `run_shell`).
/// Per `AGENTKIT_MCP_CALL_TIMEOUT` (Sekunden) überschreibbar.
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

/// Obergrenze für einen aus der Umgebung gelesenen Timeout-Wert (1 Tag). Ohne sie
/// würde ein sehr großer, aber syntaktisch gültiger Wert (Tippfehler, z. B. eine
/// Ziffer zu viel) als `Duration` bis in `Inner::rpc` durchgereicht, wo
/// `Instant::now() + timeout` bei einer zu großen `Duration` mit Overflow paniert.
pub(super) const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// Parst den Sekundenwert einer Timeout-Umgebungsvariable. Leer, fehlend, nicht als
/// Ganzzahl lesbar, `0` oder größer als [`MAX_TIMEOUT_SECS`] -> still `default` (ein
/// Tippfehler in der Variable soll den Server-Start nicht verhindern, ein Zahlendreher
/// nicht in den `Instant`-Overflow laufen). Nimmt den Wert als `Option<&str>` entgegen
/// statt selbst `std::env::var` aufzurufen — Env-Variablen sind prozessglobal, das
/// hält die Parse-Logik ohne `set_var` testbar.
pub(super) fn parse_timeout_secs(value: Option<&str>, default: Duration) -> Duration {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&secs| (1..=MAX_TIMEOUT_SECS).contains(&secs))
        .map(Duration::from_secs)
        .unwrap_or(default)
}

/// Liest eine Timeout-Umgebungsvariable und fällt auf `default` zurück. Wird pro
/// `connect`/Aufruf neu gelesen — kein globaler Cache nötig, da `connect` einmal
/// pro Server läuft und ein Tool-Call kein heißer Pfad ist.
fn timeout_from_env(var: &str, default: Duration) -> Duration {
    parse_timeout_secs(std::env::var(var).ok().as_deref(), default)
}

/// Tool calls, resource requests and prompt requests share one timeout setting.
pub(super) fn call_timeout() -> Duration {
    timeout_from_env("AGENTKIT_MCP_CALL_TIMEOUT", CALL_TIMEOUT)
}

/// Ergänzt eine Handshake-Timeout-Meldung (erkannt am Marker [`TIMEOUT_MARKER`] aus
/// `Inner::rpc`) um Ursache und Ausweg. Andere Fehler (z. B. `CLOSED`) bleiben
/// unverändert — der Hinweis gehört nur zum Handshake, nicht zu jedem `tools/call`.
pub(super) fn mit_kaltstart_hinweis(err: String) -> String {
    if err.contains(TIMEOUT_MARKER) {
        format!(
            "{err} — vermutlich Kaltstart eines paketmanager-gestarteten Servers \
             ('uv run'/'npx -y' löst beim ersten Start Abhängigkeiten auf): Server \
             einmal manuell starten oder AGENTKIT_MCP_HANDSHAKE_TIMEOUT hochsetzen"
        )
    } else {
        err
    }
}

/// Eine Meldung für "der Server ist weg", egal ob es beim Schreiben oder beim
/// Lesen auffällt.
pub(super) const CLOSED: &str = "MCP-Server hat die Verbindung geschlossen";

/// A call the run's cancel flag stopped, also while it waited for a restart.
pub(super) const CANCELLED: &str = "MCP request cancelled";

/// Fester Teilstring der Timeout-Meldung aus [`Inner::rpc`]. AN EINER STELLE
/// definiert und sowohl beim Formatieren dort als auch beim Erkennen in
/// [`mit_kaltstart_hinweis`] verwendet — sonst könnten Erzeugung und Erkennung
/// unbemerkt auseinanderlaufen (z. B. bei einer künftigen Umformulierung).
pub(super) const TIMEOUT_MARKER: &str = "MCP-Timeout";

/// The client's reply to a message of the server that carries a `method`.
/// `ping` gets an empty result (MCP spec, basic utilities). The client offers
/// no other capability (no roots, sampling, elicitation), so every other
/// request gets JSON-RPC `-32601`; without a reply the server would wait for
/// its own deadline. A notification (no `id`) gets no reply, nor does a line
/// that is no JSON-RPC 2.0 request (a server logging JSON on stdout). Used by
/// both transports: the stdio reader and `mcp_http.rs` for requests inside an
/// event-stream reply.
pub(crate) fn server_request_reply(msg: &Value) -> Option<Value> {
    let id = msg
        .get("id")
        .filter(|id| id.is_number() || id.is_string())?;
    if msg["jsonrpc"] != "2.0" {
        return None;
    }
    Some(if msg["method"] == "ping" {
        jsonrpc::result_msg(id, json!({}))
    } else {
        jsonrpc::error_msg(id, -32601, "Method not found")
    })
}

pub(super) enum Inner {
    Stdio(Session),
    #[cfg(feature = "mcp-http")]
    Http(crate::mcp_http::HttpSession),
}

pub(super) struct Session {
    /// Line to the server. A thread of its own reads stdout instead of a direct
    /// `read_line`: only that makes waiting limitable at all — `ChildStdout`
    /// has no portable read timeout. No lock is held while waiting: requests
    /// from several threads are in flight at once, the reader matches the
    /// replies by `id`.
    peer: Peer,
    /// In a `Mutex` because `try_wait` needs `&mut`: a call checks whether the
    /// process exited, also while a child of it still holds stdout open.
    child: Mutex<Child>,
    /// Ends the whole process tree of the server, also when agentkit exits by
    /// force. `None` if the system refused it.
    lifeline: Mutex<Option<Lifeline>>,
}

/// How long a server gets to exit after its stdin is closed before it is killed.
pub(super) const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// How long to wait after the kill until no process of the server is left. A
/// replacement may need the port or file they held.
const TREE_END_LIMIT: Duration = Duration::from_secs(2);

/// Orderly stdio shutdown (MCP lifecycle): close stdin, wait a bounded time,
/// then kill. `Child::drop` neither waits nor kills, so without this every
/// server that ignores EOF on stdin would be orphaned, also when the handshake
/// fails after the spawn.
impl Drop for Session {
    fn drop(&mut self) {
        self.shut_down();
    }
}

impl Session {
    /// Closes stdin, waits at most [`SHUTDOWN_GRACE`] for the exit, then ends
    /// what is left of the process tree: a server started through a wrapper
    /// (`sh -c`, `npx`, `uvx`) is not the direct child. Waits at most
    /// [`TREE_END_LIMIT`] for the end of the tree. Without a lifeline this is
    /// best effort: a wrapper that still runs is ended with its tree, what an
    /// already dead one left behind is not. Safe to repeat: an exited process
    /// stays exited.
    pub(super) fn shut_down(&self) {
        self.peer.close();
        let mut child = self.child.lock().unwrap_or_else(|p| p.into_inner());
        let mut lifeline = self.lifeline.lock().unwrap_or_else(|p| p.into_inner());
        child_process::shut_down(
            &mut child,
            lifeline.as_mut(),
            SHUTDOWN_GRACE,
            TREE_END_LIMIT,
        );
    }

    /// The process exited, or the reader saw the end of its stdout. Checks
    /// both: a background child of the server can keep stdout open after the
    /// server itself exited.
    fn is_dead(&self) -> bool {
        self.peer.is_closed()
            || matches!(
                self.child
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .try_wait(),
                Ok(Some(_))
            )
    }
}

impl Inner {
    /// Takes over a started server process: stdin becomes the line, a thread
    /// of its own reads stdout. That reader answers server requests
    /// ([`server_request_reply`]) and drops notifications.
    fn start_tied(mut child: Child, lifeline: Option<Lifeline>) -> Result<Self, String> {
        let stdin = child.stdin.take().ok_or("kein stdin")?;
        let stdout = child.stdout.take().ok_or("kein stdout")?;
        let peer = Peer::new(stdin);
        jsonrpc::spawn_answering_reader(BufReader::new(stdout), &peer, server_request_reply);
        Ok(Inner::Stdio(Session {
            peer,
            child: Mutex::new(child),
            lifeline: Mutex::new(lifeline),
        }))
    }

    /// [`Inner::start_tied`] for a process a test started itself.
    #[cfg(all(test, unix))]
    pub(super) fn start(child: Child) -> Result<Self, String> {
        Inner::start_tied(child, None)
    }

    /// A stdio server that exited or whose stdout ended is gone; an HTTP
    /// session is gone once the server ended it (see `mcp_http.rs`).
    pub(super) fn is_closed(&self) -> bool {
        match self {
            Inner::Stdio(session) => session.is_dead(),
            #[cfg(feature = "mcp-http")]
            Inner::Http(http) => http.is_expired(),
        }
    }

    /// Whether the call that failed with `err` failed because the server went
    /// away. A dead stdio server fails every call in flight; an HTTP session
    /// ends with the one `404` that carried [`crate::mcp_http::SESSION_ENDED`],
    /// so a concurrent `500` on the same session stays a plain error.
    #[cfg_attr(not(feature = "mcp-http"), allow(unused_variables))]
    fn ended_during(&self, err: &str) -> bool {
        match self {
            Inner::Stdio(session) => session.is_dead(),
            #[cfg(feature = "mcp-http")]
            Inner::Http(http) => http.is_expired() && err.contains(crate::mcp_http::SESSION_ENDED),
        }
    }

    /// A new, not yet initialized session to the same server: `launch`
    /// starts a new process; an HTTP session starts over on its URL and
    /// headers.
    fn successor(&self, launch: Option<&Launch>) -> Result<Inner, String> {
        match (launch, self) {
            (Some(launch), _) => launch.spawn(),
            #[cfg(feature = "mcp-http")]
            (None, Inner::Http(http)) => Ok(Inner::Http(http.renewed())),
            (None, Inner::Stdio(_)) => Err("no command to start the server again".to_string()),
        }
    }

    /// Ends a stdio server with its process tree before its replacement starts
    /// (bounded, see [`Session::shut_down`]), so the two never run at once. An HTTP session
    /// is only replaced once the server ended it; a live one sends its
    /// `DELETE` when it is dropped (see `mcp_http.rs`).
    pub(super) fn shut_down(&self) {
        match self {
            Inner::Stdio(session) => session.shut_down(),
            #[cfg(feature = "mcp-http")]
            Inner::Http(_) => {}
        }
    }

    /// Server notifications do not extend the request deadline. Only the
    /// stdio tests call it; the client passes its run's cancel flag.
    #[cfg(all(test, unix))]
    pub(super) fn rpc(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.rpc_with_cancel(method, params, timeout, None)
    }

    pub(super) fn rpc_with_cancel(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&Cancel>,
    ) -> Result<Value, String> {
        let start = Instant::now();
        let reply = match self {
            Inner::Stdio(session) => {
                let peer = &session.peer;
                let notify = |id: u64, reason: &str| {
                    if method != "initialize" {
                        let _ = peer.send(&jsonrpc::notification(
                            "notifications/cancelled",
                            json!({"requestId": id, "reason": reason}),
                        ));
                    }
                };
                peer.request_interruptible(method, params, Some(timeout), cancel, notify)
            }
            #[cfg(feature = "mcp-http")]
            Inner::Http(http) => http.request_with_cancel(method, params, timeout, cancel),
        };
        reply.map_err(|e| match e {
            RpcError::Cancelled => CANCELLED.to_string(),
            RpcError::Closed => self.with_stdout_clues(CLOSED.to_string(), start),
            RpcError::Timeout => self.with_stdout_clues(
                format!(
                    "{TIMEOUT_MARKER} nach {}s bei '{method}'",
                    timeout.as_secs()
                ),
                start,
            ),
            RpcError::Remote(err) => err.to_string(),
        })
    }

    /// Appends what the reader could not hand to a request to an error about a
    /// silent server: a server that prints a banner or broken JSON on stdout,
    /// or rejects a request without naming it, otherwise looks like one that
    /// just does not answer. `start` is when the failed request started: only
    /// an error that arrived while it waited is quoted. Over HTTP such an error
    /// is the result of its request.
    fn with_stdout_clues(&self, mut msg: String, start: Instant) -> String {
        let peer = match self {
            Inner::Stdio(session) => &session.peer,
            #[cfg(feature = "mcp-http")]
            Inner::Http(_) => return msg,
        };
        if let Some((count, first)) = peer.invalid_lines() {
            msg.push_str(&format!(
                " (the server wrote {count} stdout line(s) that are not JSON-RPC, first: {first:?})"
            ));
        }
        if let Some(error) = peer.unassigned_error(start) {
            msg.push_str(&format!(
                " (meanwhile the server sent an error without a request id: {} {})",
                error["code"], error["message"]
            ));
        }
        msg
    }

    #[cfg(all(test, unix))]
    pub(super) fn list_tools(&self, timeout: Duration) -> Result<Vec<Value>, String> {
        self.list_tools_with_cancel(timeout, None)
    }

    fn list_tools_with_cancel(
        &self,
        timeout: Duration,
        cancel: Option<&Cancel>,
    ) -> Result<Vec<Value>, String> {
        self.list_all("tools", timeout, cancel)
    }

    pub(super) fn list_all(
        &self,
        kind: &str,
        timeout: Duration,
        cancel: Option<&Cancel>,
    ) -> Result<Vec<Value>, String> {
        let mut items = Vec::new();
        self.list(kind, timeout, cancel, |item, _| {
            items.push(item);
            true
        })?;
        Ok(items)
    }

    /// Opaque cursors belong to one session. All pages share a deadline,
    /// and a bounded consumer can stop before requesting another page.
    /// The visitor's second argument signals an advertised continuation.
    pub(super) fn list(
        &self,
        kind: &str,
        timeout: Duration,
        cancel: Option<&Cancel>,
        mut visit: impl FnMut(Value, bool) -> bool,
    ) -> Result<(), String> {
        let method = format!("{kind}/list");
        let start = Instant::now();
        let mut remaining = timeout;
        let mut seen = BTreeSet::new();
        let mut params = json!({});
        loop {
            let mut page = self.rpc_with_cancel(&method, params, remaining, cancel)?;
            let has_next_page = !page["nextCursor"].is_null();
            let batch = page
                .get_mut(kind)
                .and_then(Value::as_array_mut)
                .ok_or_else(|| format!("MCP {method}: expected a {kind} array"))?;
            for item in batch.drain(..) {
                if kind == "prompts" && item["name"].as_str().unwrap_or_default().trim().is_empty()
                {
                    return Err("MCP prompts/list: expected a non-empty prompt name".into());
                }
                if !visit(item, has_next_page) {
                    return Ok(());
                }
            }
            let cursor = match page.get("nextCursor") {
                None | Some(Value::Null) => return Ok(()),
                Some(Value::String(cursor)) => cursor,
                _ => return Err(format!("MCP {method}: invalid nextCursor")),
            };
            if matches!(self, Inner::Stdio(_)) && !stdio_cursor_fits(cursor) {
                return Err(format!(
                    "MCP {method}: nextCursor exceeds {MAX_STDIO_CURSOR_BYTES} encoded bytes"
                ));
            }
            if !seen.insert(cursor.clone()) {
                return Err(format!("MCP {method}: repeated nextCursor"));
            }
            params = json!({ "cursor": cursor });
            remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(format!("{TIMEOUT_MARKER} during {method} pagination"));
            }
        }
    }

    /// The handshake must finish writing even when there is no tools/list request.
    fn notify(&self, method: &str, params: Value, timeout: Duration) -> Result<(), String> {
        match self {
            Inner::Stdio(session) => session
                .peer
                .send_with_confirmation(&jsonrpc::notification(method, params), Some(timeout))
                .map_err(|e| e.to_string()),
            #[cfg(feature = "mcp-http")]
            Inner::Http(http) => http.notify(method, params),
        }
    }
}

/// Streamable HTTP requires a newer revision than our stdio transport.
pub(super) const STDIO_PROTOCOL_VERSION: &str = "2024-11-05";

/// What the server announced in its `InitializeResult`.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct ServerHandshake {
    /// Negotiated `protocolVersion`; `None` when the server omitted it.
    pub(super) protocol_version: Option<String>,
    /// `capabilities` object; `Null` when the server omitted it.
    pub(super) capabilities: Value,
    /// `serverInfo` object; `Null` when the server omitted it.
    pub(super) server_info: Value,
}

impl ServerHandshake {
    #[cfg(test)]
    pub(super) fn parse(result: &Value) -> Result<Self, String> {
        Self::parse_for(result, STDIO_PROTOCOL_VERSION)
    }

    /// Legacy servers can omit `protocolVersion` and `capabilities` or send
    /// null for either. The result itself must still be an object.
    pub(super) fn parse_for(result: &Value, supported: &str) -> Result<Self, String> {
        if !result.is_object() {
            return Err("MCP initialize result must be an object".to_string());
        }
        let protocol_version = match result.get("protocolVersion") {
            None | Some(Value::Null) => None,
            Some(Value::String(v)) if v.as_str() == supported => Some(v.clone()),
            Some(other) => {
                let offered = other
                    .as_str()
                    .map_or_else(|| other.to_string(), str::to_string);
                return Err(format!(
                    "MCP server uses unsupported protocol version '{offered}' \
                     (supported: {supported})"
                ));
            }
        };
        Ok(ServerHandshake {
            protocol_version,
            capabilities: result.get("capabilities").cloned().unwrap_or(Value::Null),
            server_info: result.get("serverInfo").cloned().unwrap_or(Value::Null),
        })
    }

    /// An explicit capability requires an object, even if it is empty.
    /// Only servers without capabilities get the legacy fallback.
    pub(super) fn offers_tools(&self) -> bool {
        self.capabilities.is_null() || self.capabilities["tools"].is_object()
    }

    /// Resources are used only when the server announces them; a legacy
    /// server without capabilities gets no `resources/*` request.
    pub(super) fn offers_resources(&self) -> bool {
        self.capabilities["resources"].is_object()
    }

    pub(super) fn offers_prompts(&self) -> bool {
        self.capabilities["prompts"].is_object()
    }
}

/// How often in a row one client starts a dead stdio server again, or starts a
/// new session to a URL server that ended its own, before it stays down. Bounds
/// a server that crashes (or drops the session) on every call. A successful
/// call (tool, resource or prompt) starts the count over: a hosted server may end idle sessions as
/// often as it likes.
pub(super) const MAX_RESTARTS: u32 = 3;

/// Environment variable with the stdio servers above this process, outermost
/// first: one [`Launch::mark`] each, separated by commas. A server that is an
/// agentkit itself reads the same `.mcp.json` as its parent; the chain tells
/// it which of the listed servers it is running in. A project `.env` cannot
/// set it (`DOTENV_GESPERRT`).
pub(crate) const CHAIN_VAR: &str = "AGENTKIT_MCP_CHAIN";

/// This many servers deep, agentkit starts no further agentkit. Without it,
/// several different entries for agentkit would each start all the others: the
/// number of processes would grow with the factorial of the entries.
const MAX_NESTED_AGENTKITS: usize = 2;

/// Hex digits of one [`Launch::mark`].
const MARK_DIGITS: usize = 16;

/// The marks of an inherited chain. Empty unless the whole value has the
/// format this module writes, so foreign text is never passed on.
fn chain_marks(inherited: Option<&str>) -> Vec<&str> {
    let marks: Vec<&str> = inherited.unwrap_or_default().split(',').collect();
    let hex = |c: char| c.is_ascii_hexdigit() && !c.is_ascii_uppercase();
    let valid = |mark: &&str| mark.len() == MARK_DIGITS && mark.chars().all(hex);
    if marks.iter().all(valid) {
        marks
    } else {
        Vec::new()
    }
}

/// The chain for the server `mark` about to start below the `inherited` one.
/// `Err` when agentkit would start itself without end: the server is already
/// part of the chain, or it is one more agentkit (`own_program`) too deep.
fn chain_with(inherited: Option<&str>, mark: &str, own_program: bool) -> Result<String, String> {
    let mut chain = chain_marks(inherited);
    if chain.contains(&mark) {
        return Err(
            "not started: this agentkit already runs inside this MCP server, which would \
             start itself again without end"
                .to_string(),
        );
    }
    if own_program && chain.len() >= MAX_NESTED_AGENTKITS {
        return Err(format!(
            "not started: this agentkit already runs {} MCP servers deep and starts no \
             further agentkit there, which could go on without end",
            chain.len()
        ));
    }
    chain.push(mark);
    Ok(chain.join(","))
}

/// Whether starting `program` (from [`resolve_command`]) runs this executable.
/// A bare name is looked up in the `PATH` the server gets, then beside this
/// executable, where Windows looks as well.
fn is_own_program(program: &OsStr, env: Option<&[(String, String)]>) -> bool {
    let Ok(own) = std::env::current_exe().and_then(|exe| exe.canonicalize()) else {
        return false;
    };
    let mut program = PathBuf::from(program);
    if program.extension().is_none() {
        program.set_extension(std::env::consts::EXE_EXTENSION);
    }
    let found = if program.components().count() > 1 {
        Some(program)
    } else {
        let is_path =
            |name: &str| name == "PATH" || cfg!(windows) && name.eq_ignore_ascii_case("PATH");
        let path = env
            .and_then(|env| env.iter().find(|(name, _)| is_path(name)))
            .map(|(_, value)| OsString::from(value))
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        std::env::split_paths(&path)
            .chain(own.parent().map(Path::to_path_buf))
            .map(|dir| dir.join(&program))
            .find(|candidate| candidate.is_file())
    };
    found
        .and_then(|program| program.canonicalize().ok())
        .is_some_and(|program| program == own)
}

/// How a stdio server was started, kept to start it again after it exited.
pub(super) struct Launch {
    pub(super) command: String,
    pub(super) args: Vec<String>,
    pub(super) env: Option<Vec<(String, String)>>,
}

impl Launch {
    /// The launch of a child-process server as `spec` declares it.
    pub(super) fn of(spec: &McpServerSpec) -> Self {
        Launch {
            command: spec.command.clone(),
            args: spec.args.clone(),
            env: (!spec.env.is_empty()).then(|| spec.env.clone()),
        }
    }

    /// Identifies this server in [`CHAIN_VAR`] by command, arguments and
    /// configured env, as a hash: all of them can hold secrets.
    /// `DefaultHasher` may differ between two agentkit builds; the chain then
    /// ends one level later, where the same build started both.
    fn mark(&self) -> String {
        let mut hasher = DefaultHasher::new();
        (&self.command, &self.args, &self.env).hash(&mut hasher);
        format!("{:0width$x}", hasher.finish(), width = MARK_DIGITS)
    }

    /// Starts the server process; the handshake is up to the caller. It runs
    /// in a process group of its own: a Ctrl-C in the terminal is meant for the
    /// current turn and must not end the server. A forced exit of agentkit
    /// still ends it, unless the system refused the [`Lifeline`]. A server that
    /// would start agentkit without end is refused ([`chain_with`]).
    pub(super) fn spawn(&self) -> Result<Inner, String> {
        let env = self.env.as_deref();
        let program = resolve_command(&self.command, env);
        let inherited = std::env::var(CHAIN_VAR).ok();
        let own_program = is_own_program(&program, env);
        let chain = chain_with(inherited.as_deref(), &self.mark(), own_program)?;
        let mut cmd = Command::new(program);
        cmd.args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // Before the configured env, so a key the user passes to a server
        // explicitly still reaches it.
        crate::coding::scrub_provider_keys(&mut cmd);
        for (k, v) in env.unwrap_or_default() {
            cmd.env(k, v);
        }
        // After the configured env, which must not cut the chain.
        cmd.env(CHAIN_VAR, chain);
        let (child, lifeline) = child_process::spawn_server(&mut cmd)?;
        Inner::start_tied(child, lifeline)
    }

    /// Command and arguments as one shell line, for the restart approval.
    /// The env is left out: it can hold secrets.
    pub(super) fn command_line(&self) -> String {
        std::iter::once(&self.command)
            .chain(&self.args)
            .map(|word| shell_word(word))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Scheme and host of `url`, without credentials, path, query and fragment.
#[cfg(feature = "mcp-http")]
pub(super) fn url_origin(url: &str) -> String {
    let shown = crate::config::url_for_display(url);
    let host_start = match shown.find("://") {
        Some(i) => i + 3,
        None if shown.starts_with("//") => 2,
        None => 0,
    };
    match shown[host_start..].find(['/', '\\']) {
        Some(i) => shown[..host_start + i].to_string(),
        None => shown,
    }
}

/// Asks whether the server with this command line may start again.
pub(super) fn ask_to_start(approve: &ApproveFn, line: &str) -> bool {
    crate::ApprovalRequest::new("mcp_server", line).ask(approve, line)
}

/// `word` quoted for a POSIX shell unless it is plainly safe.
fn shell_word(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Handshake: initialize -> initialized -> tools/list. Returns the sanitized
/// tools. `cancel` stops it during the requests, on stdio only: an HTTP
/// renewal finishes even after a stop, so the next call can use the session.
pub(super) fn handshake(
    inner: &Inner,
    cancel: Option<&Cancel>,
) -> Result<(ServerHandshake, Vec<Value>), String> {
    let (protocol_version, cancel) = match inner {
        Inner::Stdio(_) => (STDIO_PROTOCOL_VERSION, cancel),
        #[cfg(feature = "mcp-http")]
        Inner::Http(_) => (crate::mcp_http::PROTOCOL_VERSION, None),
    };
    let handshake_timeout = timeout_from_env("AGENTKIT_MCP_HANDSHAKE_TIMEOUT", HANDSHAKE_TIMEOUT);
    let init_result = inner
        .rpc_with_cancel(
            "initialize",
            json!({
                "protocolVersion": protocol_version,
                // Resources, prompts and tools are server features. A client
                // declares only what it offers itself (roots, sampling,
                // elicitation), and this one offers none of them.
                "capabilities": {},
                "clientInfo": {"name": "agentkit-rs", "version": "0.1.0"},
            }),
            handshake_timeout,
            cancel,
        )
        .map_err(mit_kaltstart_hinweis)?;
    let handshake = ServerHandshake::parse_for(&init_result, protocol_version)?;
    inner.notify("notifications/initialized", json!({}), handshake_timeout)?;
    let tools = if handshake.offers_tools() {
        inner
            .list_tools_with_cancel(handshake_timeout, cancel)
            .map_err(mit_kaltstart_hinweis)?
    } else {
        Vec::new()
    };
    Ok((handshake, sanitize_tools(tools)))
}

/// The session to one server and what restarting it needs. Registered tools
/// hold the link, not the session, so one restart serves all of them.
pub(super) struct Link {
    /// Names the server in errors: its config name, else its command, or the
    /// scheme and host of its URL (errors reach the model; a path can carry a
    /// credential).
    label: String,
    /// `None` for HTTP: there is no process to start again; a new session
    /// starts on the same URL instead ([`Inner::successor`]).
    pub(super) launch: Option<Launch>,
    /// Tool definitions from the handshake at connect, by name. The registry
    /// and its checks (dry run, read-only roles) were built from these.
    pub(super) connected: BTreeMap<String, Value>,
    /// Asked with the command line before a restart, like `run_shell`, when
    /// the call brings no approval of its own ([`Caller::approve`]). `None`:
    /// such a call does not start a dead server again.
    pub(super) approve: Mutex<Option<ApproveFn>>,
    /// Restarts started since the last successful call, bounded by
    /// [`MAX_RESTARTS`]. Outside `state`, so an error message can read it while
    /// another call holds the lock for a restart.
    pub(super) restarts: AtomicU32,
    /// All restarts started so far, never reset: tells a failed call whether
    /// another one already replaced its session.
    generation: AtomicU32,
    /// Registration must not wait for a restart approval while building a
    /// delegate's registry. Publish the last completed handshake separately.
    pub(super) resources: AtomicBool,
    pub(super) state: Mutex<LinkState>,
}

pub(super) struct LinkState {
    pub(super) session: Arc<Inner>,
    /// Prompt access is checked only when using this session, never at tool registration.
    prompts: bool,
    /// Tool definitions the server offered at its latest restart, by name;
    /// `None` before the first one. The registered tools stay as loaded at
    /// connect (no `list_changed` handling), so a call to a tool that vanished
    /// or changed its contract must fail here.
    offered: Option<BTreeMap<String, Value>>,
}

pub(super) enum Operation<'a> {
    Tool(&'a str),
    Resources,
    Prompts,
}

/// Tools by name.
fn by_name(tools: &[Value]) -> BTreeMap<String, Value> {
    tools
        .iter()
        .map(|t| (tool_name(t).to_string(), t.clone()))
        .collect()
}

/// Whether `now` keeps what the registry relied on at connect: the safety
/// annotations (dry run, read-only roles) and the input schema.
pub(super) fn same_contract(now: &Value, at_connect: Option<&Value>) -> bool {
    at_connect.is_some_and(|then| {
        now.get("annotations") == then.get("annotations")
            && now.get("inputSchema") == then.get("inputSchema")
    })
}

/// Who a request belongs to. The link is shared by every agent on the hub,
/// so the run's cancel flag and its approval travel with the request.
#[derive(Clone, Copy, Default)]
pub(super) struct Caller<'a> {
    pub(super) cancel: Option<&'a Cancel>,
    /// Asked before a restart instead of the link's own approval
    /// ([`Link::approve`]).
    pub(super) approve: Option<&'a ApproveFn>,
}

impl Link {
    pub(super) fn new(
        label: String,
        launch: Option<Launch>,
        session: Inner,
        tools: &[Value],
        handshake: &ServerHandshake,
    ) -> Self {
        Link {
            label,
            launch,
            connected: by_name(tools),
            approve: Mutex::new(None),
            restarts: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            resources: AtomicBool::new(handshake.offers_resources()),
            state: Mutex::new(LinkState {
                session: Arc::new(session),
                prompts: handshake.offers_prompts(),
                offered: None,
            }),
        }
    }

    /// Calls `tool`. A server that died before the call is started again
    /// first; one that dies during the call is reported, never re-called. Only
    /// a successful call resets the restart count, not a handshake: a server
    /// that comes up and then fails every call must stay down in the end.
    pub(super) fn call_tool_for(
        &self,
        caller: Caller<'_>,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        let (result, generation) = self.on_session(Operation::Tool(tool), caller, |session| {
            session.rpc_with_cancel(
                "tools/call",
                json!({"name": tool, "arguments": args}),
                call_timeout(),
                caller.cancel,
            )
        })?;
        if result["isError"] != true {
            self.succeeded(generation);
        }
        Ok(result)
    }

    /// A successful call resets the restart count, but only from the current
    /// session: a late reply of a replaced one says nothing about the server's
    /// state now. A restart raises `generation` before `restarts`, so one that
    /// starts meanwhile makes the exchange fail or counts from 0.
    fn succeeded(&self, generation: u32) {
        let restarts = self.restarts.load(Ordering::SeqCst);
        if self.generation.load(Ordering::SeqCst) == generation {
            let _ = self
                .restarts
                .compare_exchange(restarts, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    /// [`Link::call_tool_for`] under the link's own approval.
    #[cfg(all(test, any(unix, feature = "mcp-http")))]
    pub(super) fn call_tool(
        &self,
        tool: &str,
        args: Value,
        cancel: Option<&Cancel>,
    ) -> Result<Value, String> {
        let caller = Caller {
            cancel,
            approve: None,
        };
        self.call_tool_for(caller, tool, args)
    }

    /// [`Link::on_session`] for a request whose every reply is a success.
    pub(super) fn with_session<T>(
        &self,
        operation: Operation<'_>,
        caller: Caller<'_>,
        request: impl FnOnce(&Inner) -> Result<T, String>,
    ) -> Result<T, String> {
        let (reply, generation) = self.on_session(operation, caller, request)?;
        self.succeeded(generation);
        Ok(reply)
    }

    /// Runs `request` on the live session; also returns the generation of that
    /// session. Restart only before the operation. In particular, never forward
    /// a cursor from one session to its replacement.
    fn on_session<T>(
        &self,
        operation: Operation<'_>,
        caller: Caller<'_>,
        request: impl FnOnce(&Inner) -> Result<T, String>,
    ) -> Result<(T, u32), String> {
        let (session, generation) = self.live_session(operation, caller)?;
        let reply = request(&session).map_err(|err| {
            if !session.ended_during(&err) {
                return err;
            }
            let restarts = self.restarts.load(Ordering::SeqCst);
            let left = MAX_RESTARTS.saturating_sub(restarts);
            let replaced = self.generation.load(Ordering::SeqCst) > generation;
            if self.launch.is_none() {
                let next = if replaced {
                    "another call already started a new session".to_string()
                } else if left == 0 {
                    "no new session is started, the limit is reached".to_string()
                } else {
                    format!("the next call starts a new session ({left} left)")
                };
                return format!(
                    "MCP server '{}' ended the session during this call ({err}); the call \
                     is not repeated, {next}",
                    self.label
                );
            }
            let next = if replaced {
                "another call already started the server again".to_string()
            } else if left == 0 {
                "it is not started again, the restart limit is reached".to_string()
            } else {
                format!("the next call starts the server again ({left} restart(s) left)")
            };
            format!(
                "MCP server '{}' stopped during this call ({err}); the call is not \
                 repeated, {next}",
                self.label
            )
        })?;
        Ok((reply, generation))
    }

    /// The state lock. With a cancel flag the wait ends when the run is
    /// cancelled: another call may hold the lock for a whole restart.
    fn lock_state(&self, cancel: Option<&Cancel>) -> Result<MutexGuard<'_, LinkState>, String> {
        let Some(cancel) = cancel else {
            return Ok(self.state.lock().unwrap());
        };
        loop {
            if cancel.load(Ordering::SeqCst) {
                return Err(CANCELLED.to_string());
            }
            match self.state.try_lock() {
                Ok(state) => return Ok(state),
                Err(TryLockError::Poisoned(state)) => return Ok(state.into_inner()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// The running session for an operation, restarted if the server
    /// exited or ended its HTTP session. The lock is held during a restart so
    /// concurrent calls do not start the server twice; calls in flight hold
    /// their own `Arc`. Also returns the generation of the session, so a failed call can tell whether another one already
    /// replaced it. A run cancelled meanwhile gets no session: an HTTP
    /// handshake does not watch the cancel flag, so it is checked again here.
    fn live_session(
        &self,
        operation: Operation<'_>,
        caller: Caller<'_>,
    ) -> Result<(Arc<Inner>, u32), String> {
        let mut state = self.lock_state(caller.cancel)?;
        if state.session.is_closed() {
            self.restart(&mut state, caller)?;
        }
        if stopped(caller.cancel) {
            return Err(CANCELLED.to_string());
        }
        if matches!(operation, Operation::Resources) && !self.resources.load(Ordering::Relaxed) {
            return Err(format!(
                "MCP server '{}' does not offer resources",
                self.label
            ));
        }
        if matches!(operation, Operation::Prompts) && !state.prompts {
            return Err(format!(
                "MCP server '{}' does not offer prompts",
                self.label
            ));
        }
        if let (Operation::Tool(tool), Some(offered)) = (operation, &state.offered) {
            match offered.get(tool) {
                None => {
                    return Err(format!(
                        "MCP server '{}' no longer offers tool '{tool}' after its restart",
                        self.label
                    ))
                }
                Some(now) if !same_contract(now, self.connected.get(tool)) => {
                    return Err(format!(
                        "MCP server '{}': tool '{tool}' changed after restart (annotations \
                         or input schema); it is not called, start a new session to load it",
                        self.label
                    ))
                }
                Some(_) => {}
            }
        }
        Ok((
            state.session.clone(),
            self.generation.load(Ordering::SeqCst),
        ))
    }

    /// Starts the dead server again, after the same approval `run_shell`
    /// gets: its code may have changed since connect (an agent can edit it).
    /// The old process tree is ended first, also the part a dead wrapper left
    /// behind, so two servers do not run at once. Exceptions: on Unix a process
    /// that left its group, a server without a [`Lifeline`], and a process that
    /// takes longer than [`TREE_END_LIMIT`] to end. A URL server gets a new session
    /// instead, without approval: no local code runs, and URL and headers are
    /// the ones the user configured.
    fn restart(&self, state: &mut LinkState, caller: Caller<'_>) -> Result<(), String> {
        let cancel = caller.cancel;
        if stopped(cancel) {
            return Err(CANCELLED.to_string());
        }
        let label = &self.label;
        if self.restarts.load(Ordering::SeqCst) >= MAX_RESTARTS {
            return Err(if self.launch.is_none() {
                format!(
                    "MCP server '{label}' ended the session and already got {MAX_RESTARTS} \
                     new ones; it stays down for this session"
                )
            } else {
                format!(
                    "MCP server '{label}' stopped and was already started again {MAX_RESTARTS} \
                     times; it stays down for this session"
                )
            });
        }
        if let Some(launch) = &self.launch {
            self.approve_restart(launch, caller.approve)?;
        }
        // Can take seconds, so a stop may arrive meanwhile: it starts nothing and
        // counts as no restart. The next call shuts down again, which is safe.
        state.session.shut_down();
        if stopped(cancel) {
            return Err(CANCELLED.to_string());
        }
        // This order: see `succeeded`.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.restarts.fetch_add(1, Ordering::SeqCst);
        let session = state
            .session
            .successor(self.launch.as_ref())
            .and_then(|session| {
                let (handshake, tools) = handshake(&session, cancel)?;
                Ok((session, handshake, tools))
            });
        let (session, handshake, tools) = session.map_err(|e| {
            if e == CANCELLED {
                e
            } else if self.launch.is_none() {
                format!("MCP server '{label}' ended the session; a new session failed: {e}")
            } else {
                format!("MCP server '{label}' stopped; restart failed: {e}")
            }
        })?;
        state.session = Arc::new(session);
        state.prompts = handshake.offers_prompts();
        self.resources
            .store(handshake.offers_resources(), Ordering::Relaxed);
        state.offered = Some(by_name(&tools));
        Ok(())
    }

    /// Asks the restart approval with the server's command line: the
    /// caller's, else the one set on the link.
    fn approve_restart(&self, launch: &Launch, caller: Option<&ApproveFn>) -> Result<(), String> {
        let label = &self.label;
        let line = launch.command_line();
        let approve = caller
            .cloned()
            .or_else(|| self.approve.lock().unwrap().clone());
        match approve {
            None => Err(format!(
                "MCP server '{label}' stopped; it is not started again: a restart \
                 needs approval, and this session has no approval callback"
            )),
            Some(approve) if !ask_to_start(&approve, &line) => Err(format!(
                "MCP server '{label}' stopped; restart not approved: {line}"
            )),
            Some(_) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    /// Names the directory of the test to [`lingering_server`].
    const DIR_VAR: &str = "AGENTKIT_TEST_LINGERING_DIR";

    /// Not a test: the MCP server of the test below, as a process of this test
    /// binary. Notes its start, answers every request with an empty result
    /// and, on its first start, runs on for a while after its stdin closed.
    #[test]
    #[ignore = "helper process of a_stop_during_the_shutdown_starts_no_server"]
    fn lingering_server() {
        let Some(dir) = std::env::var_os(DIR_VAR).map(PathBuf::from) else {
            return;
        };
        let first = !dir.join("starts").exists();
        let mut starts = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("starts"))
            .unwrap();
        starts.write_all(b"x").unwrap();
        // Ends the line libtest may have begun on stdout.
        println!();
        for line in std::io::stdin().lines() {
            let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if msg.get("id").is_some() {
                let reply = jsonrpc::result_msg(&msg["id"], json!({"capabilities": {}}));
                jsonrpc::write_line(&mut std::io::stdout(), &reply).unwrap();
            }
        }
        if first {
            std::fs::write(dir.join("eof"), "").unwrap();
            std::thread::sleep(SHUTDOWN_GRACE * 2);
        }
    }

    /// The stop arrives while the restart waits for the old server to exit.
    #[test]
    fn a_stop_during_the_shutdown_starts_no_server() {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let name = format!("agentkit_mcp_shutdown_stop_{}_{now}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        // Fails when it exists: nobody else may have prepared it.
        std::fs::create_dir(&dir).unwrap();
        let launch = Launch {
            command: std::env::current_exe().unwrap().display().to_string(),
            args: [
                "mcp::session::tests::lingering_server",
                "--exact",
                "--ignored",
                "--nocapture",
                "--quiet",
            ]
            .map(String::from)
            .to_vec(),
            env: Some(vec![(DIR_VAR.to_string(), dir.display().to_string())]),
        };
        let session = launch.spawn().unwrap();
        let (offer, tools) = handshake(&session, None).unwrap();
        let link = Link::new("demo".into(), Some(launch), session, &tools, &offer);
        *link.approve.lock().unwrap() = Some(Arc::new(|_: &str| true));
        let starts = || std::fs::metadata(dir.join("starts")).unwrap().len();
        let mut state = link.state.lock().unwrap();

        let cancel = crate::new_cancel();
        let caller = Caller {
            cancel: Some(&cancel),
            approve: None,
        };
        let stopped_restart = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !dir.join("eof").exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                cancel.store(true, Ordering::SeqCst);
            });
            link.restart(&mut state, caller)
        });
        assert_eq!(stopped_restart, Err(CANCELLED.to_string()));
        assert_eq!(starts(), 1, "a server was started after the stop");
        assert_eq!(link.restarts.load(Ordering::SeqCst), 0);

        link.restart(&mut state, Caller::default()).unwrap();
        assert_eq!(starts(), 2);
        assert_eq!(link.restarts.load(Ordering::SeqCst), 1);

        drop(state);
        drop(link);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn launch(args: &[&str], env: &[(&str, &str)]) -> Launch {
        let pair = |(k, v): &(&str, &str)| (k.to_string(), v.to_string());
        Launch {
            command: "agentkit".to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: Some(env.iter().map(pair).collect()),
        }
    }

    #[test]
    fn a_server_is_refused_only_below_itself() {
        let own = launch(&["mcp-serve", "-w", "dir"], &[("KEY", "secret")]).mark();
        let first = chain_with(None, &own, false).unwrap();
        assert_eq!(first, own);
        assert_eq!(first.len(), MARK_DIGITS);

        // The same program with other arguments or another env is another
        // server. Arguments do not run into each other.
        let others = [
            launch(&["mcp-serve", "-w", "dir"], &[("KEY", "other")]),
            launch(&["mcp-serve", "-wdir"], &[("KEY", "secret")]),
        ];
        for other in others {
            let both = chain_with(Some(&first), &other.mark(), false).unwrap();
            assert_eq!(both, format!("{first},{}", other.mark()));
            // Directly below itself and further down the chain.
            for chain in [&first, &both] {
                let err = chain_with(Some(chain), &own, false).unwrap_err();
                assert!(err.contains("already runs inside"), "{err}");
            }
        }
    }

    #[test]
    fn two_servers_deep_only_a_further_agentkit_is_refused() {
        let marks = ["1", "2", "3"].map(|n| n.repeat(MARK_DIGITS));
        let one = Some(marks[0].as_str());
        let two = marks[..2].join(",");
        assert!(chain_with(None, &marks[2], true).is_ok());
        assert!(chain_with(one, &marks[2], true).is_ok());
        let err = chain_with(Some(&two), &marks[2], true).unwrap_err();
        assert!(err.contains("2 MCP servers deep"), "{err}");
        assert!(chain_with(Some(&two), &marks[2], false).is_ok());
    }

    #[test]
    fn an_inherited_chain_in_another_format_counts_as_absent() {
        let mark = "0123456789abcdef";
        assert_eq!(chain_marks(Some(&format!("{mark},{mark}"))), [mark, mark]);
        let upper = mark.to_uppercase();
        let mixed = format!("{mark},my secret");
        let open = format!("{mark},");
        for foreign in ["", "secret", &upper, &mixed, &open] {
            assert_eq!(chain_with(Some(foreign), mark, true).unwrap(), mark);
        }
    }

    #[test]
    fn the_own_program_is_found_by_path_and_by_name() {
        let own = std::env::current_exe().unwrap();
        assert!(is_own_program(own.as_os_str(), None));
        let dir = own.parent().unwrap().display().to_string();
        let env = [("PATH".to_string(), dir)];
        assert!(is_own_program(own.file_stem().unwrap(), Some(&env)));
        assert!(!is_own_program(OsStr::new("no-such-program"), Some(&env)));
        assert!(!is_own_program(OsStr::new("cargo"), None));
    }
}
