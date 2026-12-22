//! MCP tools, resources and prompts over synchronous stdio or Streamable HTTP
//! (feature `mcp-http`, see `mcp_http.rs`).
//!
//! The agent loop uses the same tool interface for local tools and MCP servers.
//! Each stdio session exchanges newline-delimited JSON-RPC
//! messages via `std::process` without an async runtime.
//!
//! A stdio session has no lock around a request: `Inner::rpc` only waits for its own
//! reply, which the reader thread routes by `id`, so threads can have several
//! requests in flight at one server. The server's own requests get a reply
//! (`ping` a result, everything else `-32601`, see `server_request_reply`);
//! its notifications are dropped, so the tool list stays as loaded at connect.
//!
//! A stdio server that exited (process gone or stdout closed) is started again
//! by the next client request (same command, new handshake), at most
//! [`MAX_RESTARTS`] times without a successful call, and only after the approval `run_shell`
//! gets ([`MCPClient::set_restart_approval`]; none set = no restart). The old
//! process tree is ended first. The call that was running when the server died is
//! never repeated: it may have had an effect. The registered tool list stays
//! fixed; a tool the restarted server no longer offers, or offers with other
//! annotations or another input schema, returns an error.
//!
//! A URL server that ended its Streamable HTTP session (`404` to a request
//! with the session id) gets a new session the same way. The next request
//! runs a fresh `initialize` on the same URL and headers first. Same bound
//! ([`MAX_RESTARTS`]), same fixed tool list, the failed call is never
//! repeated. No approval: no local code runs.
//!
//! A server whose first connect failed has no tool list, so no call starts it.
//! It is tried again only between runs: on the user's `/mcp retry`
//! ([`McpHub::retry`]) and once before a run after the restart approval
//! ([`McpHub::retry_before_run`]), at most [`MAX_CONNECT_RETRIES`] times.
//!
//! Resources of the servers that announce them reach the model through one
//! extra tool, [`RESOURCE_TOOL`] (see `mcp/resource.rs`).
//! Prompts are selected by the caller through [`MCPClient::list_prompts`]
//! and [`MCPClient::get_prompt`]. They never enter the agent loop automatically.

mod resource;

use crate::agent::{stopped, Agent, Cancel, RunHandle};
use crate::child_process::{self, Lifeline};
use crate::coding::ApproveFn;
use crate::jsonrpc::{self, Peer, RpcError};
use crate::memory::truncate;
use crate::tools::{ToolEffect, ToolRegistry};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::BufReader;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::Duration;

/// Name of the tool that lists and reads MCP resources. Registered by
/// [`McpHub::register_enabled_for_run`] when an enabled server announces the
/// `resources` capability and the agent's tool selection permits it.
pub const RESOURCE_TOOL: &str = "mcp_resource";

// Bound the server-controlled data echoed in a stdio continuation request.
const MAX_STDIO_CURSOR_BYTES: usize = 2048;

fn stdio_cursor_fits(cursor: &str) -> bool {
    // Exclude the two JSON string quotes. Check the raw size first so we
    // never serialize a large server-supplied value just to reject it.
    cursor.len() <= MAX_STDIO_CURSOR_BYTES
        && serde_json::to_string(cursor).unwrap().len() <= MAX_STDIO_CURSOR_BYTES + 2
}

/// Render MCP blocks in order without passing binary payloads to the model.
fn mcp_block(block: &Value) -> String {
    let kind = block["type"].as_str().unwrap_or("unknown");
    let mime = block["mimeType"].as_str().unwrap_or("unknown");
    match kind {
        "text" => block["text"].as_str().unwrap_or_default().to_owned(),
        "image" => format!("[Image: {mime}]"),
        "audio" => format!("[Audio: {mime}]"),
        "resource_link" => {
            let uri = block["uri"].as_str().unwrap_or("unknown");
            let name = block["name"].as_str().unwrap_or("Resource");
            format!("[{name}: {uri}]")
        }
        "resource" => {
            let resource = &block["resource"];
            let uri = resource["uri"].as_str().unwrap_or("unknown");
            let mime = resource["mimeType"].as_str().unwrap_or("unknown");
            match resource["text"].as_str() {
                Some(text) => format!("[Resource: {uri}]\n{text}"),
                None => format!("[Resource: {uri} ({mime})]"),
            }
        }
        _ => format!("[Unsupported MCP content: {kind}]"),
    }
}

fn mcp_text(result: &Value) -> String {
    let mut parts: Vec<String> = match result.get("content") {
        Some(Value::Array(blocks)) => blocks.iter().map(mcp_block).collect(),
        Some(other) => vec![other.to_string()],
        None => Vec::new(),
    };
    if let Some(data) = result.get("structuredContent").filter(|v| !v.is_null()) {
        // Servers often include the same JSON as a text block for older clients.
        let already_present = parts
            .iter()
            .any(|s| serde_json::from_str::<Value>(s).ok().as_ref() == Some(data));
        if !already_present {
            parts.push(data.to_string());
        }
    }
    let text = parts.join("\n");
    if result["isError"] == true {
        return format!("ERROR: {text}");
    }
    text
}

/// The model sees the complete function name, including any server prefix.
const MAX_TOOL_NAME_CHARS: usize = 64;

/// Longest tool description kept; the text is sent to the model on every call.
const MAX_TOOL_DESCRIPTION_CHARS: usize = 4096;

/// Only characters the OpenAI API accepts in a function name.
fn is_function_name_part(s: &str) -> bool {
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Only ASCII is allowed, so the byte count is also the character count.
fn fits_function_name(prefix: &str, name: &str) -> bool {
    !name.is_empty()
        && prefix.len() + name.len() <= MAX_TOOL_NAME_CHARS
        && is_function_name_part(prefix)
        && is_function_name_part(name)
}

/// Keeps what a server announces fit for the function schema: a tool whose name
/// is empty, too long or has characters outside `[A-Za-z0-9_-]` is dropped (the
/// API rejects such a function name and with it every request, not just that
/// tool), and an overlong description is cut.
fn sanitize_tools(tools: Vec<Value>) -> Vec<Value> {
    tools
        .into_iter()
        .filter(|t| fits_function_name("", tool_name(t)))
        .map(|mut t| {
            if let Some(Value::String(d)) = t.get_mut("description") {
                *d = truncate(d, MAX_TOOL_DESCRIPTION_CHARS);
            }
            t
        })
        .collect()
}

/// MCP-Tool-Definitionen -> OpenAI-Tool-Schemas.
pub fn mcp_tools_to_schemas(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.get("name").and_then(Value::as_str).unwrap_or(""),
                    "description": t.get("description").and_then(Value::as_str).unwrap_or(""),
                    "parameters": t.get("inputSchema").cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                },
            })
        })
        .collect()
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
const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// Parst den Sekundenwert einer Timeout-Umgebungsvariable. Leer, fehlend, nicht als
/// Ganzzahl lesbar, `0` oder größer als [`MAX_TIMEOUT_SECS`] -> still `default` (ein
/// Tippfehler in der Variable soll den Server-Start nicht verhindern, ein Zahlendreher
/// nicht in den `Instant`-Overflow laufen). Nimmt den Wert als `Option<&str>` entgegen
/// statt selbst `std::env::var` aufzurufen — Env-Variablen sind prozessglobal, das
/// hält die Parse-Logik ohne `set_var` testbar.
fn parse_timeout_secs(value: Option<&str>, default: Duration) -> Duration {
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
fn call_timeout() -> Duration {
    timeout_from_env("AGENTKIT_MCP_CALL_TIMEOUT", CALL_TIMEOUT)
}

/// Ergänzt eine Handshake-Timeout-Meldung (erkannt am Marker [`TIMEOUT_MARKER`] aus
/// `Inner::rpc`) um Ursache und Ausweg. Andere Fehler (z. B. `CLOSED`) bleiben
/// unverändert — der Hinweis gehört nur zum Handshake, nicht zu jedem `tools/call`.
fn mit_kaltstart_hinweis(err: String) -> String {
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
const CLOSED: &str = "MCP-Server hat die Verbindung geschlossen";

/// A call the run's cancel flag stopped, also while it waited for a restart.
const CANCELLED: &str = "MCP request cancelled";

/// Fester Teilstring der Timeout-Meldung aus [`Inner::rpc`]. AN EINER STELLE
/// definiert und sowohl beim Formatieren dort als auch beim Erkennen in
/// [`mit_kaltstart_hinweis`] verwendet — sonst könnten Erzeugung und Erkennung
/// unbemerkt auseinanderlaufen (z. B. bei einer künftigen Umformulierung).
const TIMEOUT_MARKER: &str = "MCP-Timeout";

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

enum Inner {
    Stdio(Session),
    #[cfg(feature = "mcp-http")]
    Http(crate::mcp_http::HttpSession),
}

struct Session {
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
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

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
    fn shut_down(&self) {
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
    fn start(child: Child) -> Result<Self, String> {
        Inner::start_tied(child, None)
    }

    /// A stdio server that exited or whose stdout ended is gone; an HTTP
    /// session is gone once the server ended it (see `mcp_http.rs`).
    fn is_closed(&self) -> bool {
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
    fn shut_down(&self) {
        match self {
            Inner::Stdio(session) => session.shut_down(),
            #[cfg(feature = "mcp-http")]
            Inner::Http(_) => {}
        }
    }

    /// Server notifications do not extend the request deadline. Only the
    /// stdio tests call it; the client passes its run's cancel flag.
    #[cfg(all(test, unix))]
    fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        self.rpc_with_cancel(method, params, timeout, None)
    }

    fn rpc_with_cancel(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&Cancel>,
    ) -> Result<Value, String> {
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
            RpcError::Closed => self.with_invalid_lines(CLOSED.to_string()),
            RpcError::Timeout => self.with_invalid_lines(format!(
                "{TIMEOUT_MARKER} nach {}s bei '{method}'",
                timeout.as_secs()
            )),
            RpcError::Remote(err) => err.to_string(),
        })
    }

    /// Appends what the reader skipped to an error about a silent server: a
    /// server that prints a banner or broken JSON on stdout otherwise looks
    /// like one that just does not answer.
    fn with_invalid_lines(&self, msg: String) -> String {
        let invalid = match self {
            Inner::Stdio(session) => session.peer.invalid_lines(),
            #[cfg(feature = "mcp-http")]
            Inner::Http(_) => None,
        };
        match invalid {
            Some((count, first)) => format!(
                "{msg} (the server wrote {count} stdout line(s) that are not JSON-RPC, first: {first:?})"
            ),
            None => msg,
        }
    }

    #[cfg(all(test, unix))]
    fn list_tools(&self, timeout: Duration) -> Result<Vec<Value>, String> {
        self.list_tools_with_cancel(timeout, None)
    }

    fn list_tools_with_cancel(
        &self,
        timeout: Duration,
        cancel: Option<&Cancel>,
    ) -> Result<Vec<Value>, String> {
        self.list_all("tools", timeout, cancel)
    }

    fn list_all(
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
    fn list(
        &self,
        kind: &str,
        timeout: Duration,
        cancel: Option<&Cancel>,
        mut visit: impl FnMut(Value, bool) -> bool,
    ) -> Result<(), String> {
        let method = format!("{kind}/list");
        let start = std::time::Instant::now();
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

/// Das Programm, das für `command` gestartet wird.
///
/// Unter Windows hängt `CreateProcess` an einen Namen ohne Endung nur `.exe`
/// an. `npx`, `uvx` aus manchen Installationen und viele andere Werkzeuge sind
/// dort aber `.cmd`-Dateien — eine `.mcp.json` im üblichen Format
/// (`"command": "npx"`) fände ihren Server nie ("program not found"). Deshalb
/// wird hier wie in der Shell über `PATH` und `PATHEXT` gesucht.
///
/// Setzt der Server in seinem `env`-Block einen eigenen `PATH`, gilt der —
/// so sucht auch Rust selbst, und ein Server, der dort seine Laufzeit
/// festlegt, bekäme sonst still eine andere.
#[cfg(windows)]
pub(crate) fn resolve_command(
    command: &str,
    env: Option<&[(String, String)]>,
) -> std::ffi::OsString {
    let server_path = env
        .and_then(|e| e.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")))
        .map(|(_, v)| std::ffi::OsString::from(v));
    let path = server_path
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let pathext = std::env::var("PATHEXT").unwrap_or_default();
    resolve_in(command, &path, &pathext)
        .map(Into::into)
        .unwrap_or_else(|| command.into())
}

#[cfg(not(windows))]
pub(crate) fn resolve_command(
    command: &str,
    _env: Option<&[(String, String)]>,
) -> std::ffi::OsString {
    command.into()
}

/// Die Endungen, die sich als Prozess starten lassen. `PATHEXT` nennt auch
/// `.JS`, `.VBS` oder `.PY`; die öffnet nur die Shell über ihre Verknüpfung,
/// `CreateProcess` scheitert daran ("%1 is not a valid Win32 application").
#[cfg(any(windows, test))]
const STARTABLE: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];

/// [`find_with_extension`] für einen `PATH`- und einen `PATHEXT`-Wert: leere
/// `PATH`-Einträge fallen weg (sie meinten sonst das Arbeitsverzeichnis), von
/// `PATHEXT` zählen nur die startbaren Endungen, in ihrer Reihenfolge dort.
#[cfg(any(windows, test))]
fn resolve_in(command: &str, path: &std::ffi::OsStr, pathext: &str) -> Option<std::path::PathBuf> {
    let dirs: Vec<std::path::PathBuf> = std::env::split_paths(path)
        .filter(|d| !d.as_os_str().is_empty())
        .collect();
    let mut exts: Vec<&str> = pathext
        .split(';')
        .filter(|e| STARTABLE.iter().any(|s| e.eq_ignore_ascii_case(s)))
        .collect();
    if exts.is_empty() {
        exts = STARTABLE.to_vec();
    }
    find_with_extension(command, &dirs, &exts)
}

/// Sucht `command` mit einer der Endungen `exts`: neben sich selbst, wenn es
/// ein Pfad ist, sonst in `dirs`. `None`, wenn `command` schon eine Endung
/// trägt oder nichts passt — dann startet der Aufrufer es unverändert und
/// bekommt die gewohnte Fehlermeldung des Betriebssystems.
#[cfg(any(windows, test))]
fn find_with_extension(
    command: &str,
    dirs: &[std::path::PathBuf],
    exts: &[&str],
) -> Option<std::path::PathBuf> {
    let path = std::path::Path::new(command);
    if path.extension().is_some() {
        return None;
    }
    let is_path = path.components().count() > 1;
    let here = [std::path::PathBuf::new()];
    let dirs = if is_path { &here[..] } else { dirs };
    dirs.iter()
        .flat_map(|dir| {
            exts.iter()
                .map(move |ext| dir.join(format!("{command}{ext}")))
        })
        .find(|candidate| candidate.is_file())
}

/// Streamable HTTP requires a newer revision than our stdio transport.
const STDIO_PROTOCOL_VERSION: &str = "2024-11-05";

/// What the server announced in its `InitializeResult`.
#[derive(Clone, Debug, Default, PartialEq)]
struct ServerHandshake {
    /// Negotiated `protocolVersion`; `None` when the server omitted it.
    protocol_version: Option<String>,
    /// `capabilities` object; `Null` when the server omitted it.
    capabilities: Value,
    /// `serverInfo` object; `Null` when the server omitted it.
    server_info: Value,
}

impl ServerHandshake {
    #[cfg(test)]
    fn parse(result: &Value) -> Result<Self, String> {
        Self::parse_for(result, STDIO_PROTOCOL_VERSION)
    }

    /// Legacy servers can omit `protocolVersion` and `capabilities` or send
    /// null for either. The result itself must still be an object.
    fn parse_for(result: &Value, supported: &str) -> Result<Self, String> {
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
    fn offers_tools(&self) -> bool {
        self.capabilities.is_null() || self.capabilities["tools"].is_object()
    }

    /// Resources are used only when the server announces them; a legacy
    /// server without capabilities gets no `resources/*` request.
    fn offers_resources(&self) -> bool {
        self.capabilities["resources"].is_object()
    }

    fn offers_prompts(&self) -> bool {
        self.capabilities["prompts"].is_object()
    }
}

/// How often in a row one client starts a dead stdio server again, or starts a
/// new session to a URL server that ended its own, before it stays down. Bounds
/// a server that crashes (or drops the session) on every call. A successful
/// call (tool, resource or prompt) starts the count over: a hosted server may end idle sessions as
/// often as it likes.
const MAX_RESTARTS: u32 = 3;

/// How a stdio server was started, kept to start it again after it exited.
struct Launch {
    command: String,
    args: Vec<String>,
    env: Option<Vec<(String, String)>>,
}

impl Launch {
    /// The launch of a child-process server as `spec` declares it.
    fn of(spec: &McpServerSpec) -> Self {
        Launch {
            command: spec.command.clone(),
            args: spec.args.clone(),
            env: (!spec.env.is_empty()).then(|| spec.env.clone()),
        }
    }

    /// Starts the server process; the handshake is up to the caller. It runs
    /// in a process group of its own: a Ctrl-C in the terminal is meant for the
    /// current turn and must not end the server. A forced exit of agentkit
    /// still ends it, unless the system refused the [`Lifeline`].
    fn spawn(&self) -> Result<Inner, String> {
        let env = self.env.as_deref();
        let mut cmd = Command::new(resolve_command(&self.command, env));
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
        let (child, lifeline) = child_process::spawn_server(&mut cmd)?;
        Inner::start_tied(child, lifeline)
    }

    /// Command and arguments as one shell line, for the restart approval.
    /// The env is left out: it can hold secrets.
    fn command_line(&self) -> String {
        std::iter::once(&self.command)
            .chain(&self.args)
            .map(|word| shell_word(word))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Scheme and host of `url`, without credentials, path, query and fragment.
#[cfg(feature = "mcp-http")]
fn url_origin(url: &str) -> String {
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
fn ask_to_start(approve: &ApproveFn, line: &str) -> bool {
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
fn handshake(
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
struct Link {
    /// Names the server in errors: its config name, else its command, or the
    /// scheme and host of its URL (errors reach the model; a path can carry a
    /// credential).
    label: String,
    /// `None` for HTTP: there is no process to start again; a new session
    /// starts on the same URL instead ([`Inner::successor`]).
    launch: Option<Launch>,
    /// Tool definitions from the handshake at connect, by name. The registry
    /// and its checks (dry run, read-only roles) were built from these.
    connected: BTreeMap<String, Value>,
    /// Asked with the command line before a restart, like `run_shell`, when
    /// the call brings no approval of its own ([`Caller::approve`]). `None`:
    /// such a call does not start a dead server again.
    approve: Mutex<Option<ApproveFn>>,
    /// Restarts started since the last successful call, bounded by
    /// [`MAX_RESTARTS`]. Outside `state`, so an error message can read it while
    /// another call holds the lock for a restart.
    restarts: AtomicU32,
    /// All restarts started so far, never reset: tells a failed call whether
    /// another one already replaced its session.
    generation: AtomicU32,
    /// Registration must not wait for a restart approval while building a
    /// delegate's registry. Publish the last completed handshake separately.
    resources: AtomicBool,
    state: Mutex<LinkState>,
}

struct LinkState {
    session: Arc<Inner>,
    /// Prompt access is checked only when using this session, never at tool registration.
    prompts: bool,
    /// Tool definitions the server offered at its latest restart, by name;
    /// `None` before the first one. The registered tools stay as loaded at
    /// connect (no `list_changed` handling), so a call to a tool that vanished
    /// or changed its contract must fail here.
    offered: Option<BTreeMap<String, Value>>,
}

enum Operation<'a> {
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
fn same_contract(now: &Value, at_connect: Option<&Value>) -> bool {
    at_connect.is_some_and(|then| {
        now.get("annotations") == then.get("annotations")
            && now.get("inputSchema") == then.get("inputSchema")
    })
}

/// Who a request belongs to. The link is shared by every agent on the hub,
/// so the run's cancel flag and its approval travel with the request.
#[derive(Clone, Copy, Default)]
struct Caller<'a> {
    cancel: Option<&'a Cancel>,
    /// Asked before a restart instead of the link's own approval
    /// ([`Link::approve`]).
    approve: Option<&'a ApproveFn>,
}

impl Link {
    fn new(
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
    fn call_tool_for(&self, caller: Caller<'_>, tool: &str, args: Value) -> Result<Value, String> {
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
    fn call_tool(&self, tool: &str, args: Value, cancel: Option<&Cancel>) -> Result<Value, String> {
        let caller = Caller {
            cancel,
            approve: None,
        };
        self.call_tool_for(caller, tool, args)
    }

    /// [`Link::on_session`] for a request whose every reply is a success.
    fn with_session<T>(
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
        // This order: see `succeeded`.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.restarts.fetch_add(1, Ordering::SeqCst);
        state.session.shut_down();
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

/// Persistent connection to one MCP server (stdio or Streamable HTTP).
#[derive(Clone)]
pub struct MCPClient {
    link: Arc<Link>,
    /// raw MCP tool definitions
    pub tools: Vec<Value>,
    handshake: ServerHandshake,
}

impl MCPClient {
    fn offers_resources(&self) -> bool {
        self.link.resources.load(Ordering::Relaxed)
    }

    /// Starts the server process and runs the protocol handshake.
    pub fn connect(
        command: &str,
        args: &[&str],
        env: Option<&[(String, String)]>,
    ) -> Result<Self, String> {
        let launch = Launch {
            command: command.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            env: env.map(<[_]>::to_vec),
        };
        MCPClient::launch(command.to_string(), launch)
    }

    fn launch(label: String, launch: Launch) -> Result<Self, String> {
        let session = launch.spawn()?;
        MCPClient::handshake(label, Some(launch), session)
    }

    /// Connects to a server by URL (Streamable HTTP) and runs the handshake.
    /// `headers` go on every request, for example `Authorization`. Not sent
    /// are `Mcp-Session-Id` and `MCP-Protocol-Version`: the session sets them.
    /// Errors name the server by scheme and host only: they reach the model
    /// as tool results, and a hosted server's path can carry a credential.
    #[cfg(feature = "mcp-http")]
    pub fn connect_http(url: &str, headers: &[(String, String)]) -> Result<Self, String> {
        MCPClient::connect_http_as(url_origin(url), url, headers)
    }

    #[cfg(feature = "mcp-http")]
    fn connect_http_as(
        label: String,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<Self, String> {
        let http = crate::mcp_http::HttpSession::new(url, headers);
        MCPClient::handshake(label, None, Inner::Http(http))
    }

    fn handshake(label: String, launch: Option<Launch>, session: Inner) -> Result<Self, String> {
        let (handshake, tools) = handshake(&session, None)?;
        Ok(MCPClient {
            link: Arc::new(Link::new(label, launch, session, &tools, &handshake)),
            tools,
            handshake,
        })
    }

    /// Asks `approve` with the server's command line before a dead stdio
    /// server is started again; `false` keeps it down. Without this call a
    /// dead server is never restarted. Only on a [`McpHub`]: a tool called by
    /// an agent of [`crate::build_coding_agent`], or by one of its delegates,
    /// asks that agent's approval instead. Pass the `run_shell` approval: the
    /// server's code may have changed since connect. A URL server needs none
    /// to start a new session after the server ended the old one.
    pub fn set_restart_approval(&self, approve: ApproveFn) {
        *self.link.approve.lock().unwrap() = Some(approve);
    }

    /// The supported protocol version returned by `initialize`, or `None` when omitted.
    /// Like the other handshake accessors: from the handshake at connect, also
    /// after a restart.
    pub fn protocol_version(&self) -> Option<&str> {
        self.handshake.protocol_version.as_deref()
    }

    /// The server's `capabilities` object from `InitializeResult` (`Null` if absent),
    /// from the handshake at connect.
    pub fn server_capabilities(&self) -> &Value {
        &self.handshake.capabilities
    }

    /// The server's `serverInfo` object from `InitializeResult` (`Null` if absent),
    /// from the handshake at connect.
    pub fn server_info(&self) -> &Value {
        &self.handshake.server_info
    }

    /// Fetches raw prompt descriptors in server order, with one deadline for
    /// all pages. Fails if the current session lacks the prompts capability,
    /// a page is malformed or an RPC fails. No catalog is cached.
    pub fn list_prompts(&self) -> Result<Vec<Value>, String> {
        self.link
            .with_session(Operation::Prompts, Caller::default(), |session| {
                session.list_all("prompts", call_timeout(), None)
            })
    }

    /// Returns the full `prompts/get` result, including the optional description
    /// and ordered messages. The server validates required arguments. An empty
    /// map omits `arguments`. No prior list request is needed.
    ///
    /// Fails on a blank name, unsupported prompts, a missing messages array,
    /// an invalid role, a missing block type or an RPC error. Block payloads
    /// are unvalidated server data. Inspect them before use.
    pub fn get_prompt(
        &self,
        name: &str,
        arguments: &BTreeMap<String, String>,
    ) -> Result<Value, String> {
        if name.trim().is_empty() {
            return Err("MCP prompts/get: expected a non-empty prompt name".into());
        }
        self.link
            .with_session(Operation::Prompts, Caller::default(), |session| {
                let mut params = json!({ "name": name });
                if !arguments.is_empty() {
                    params["arguments"] = json!(arguments);
                }
                let result =
                    session.rpc_with_cancel("prompts/get", params, call_timeout(), None)?;
                let messages = result["messages"]
                    .as_array()
                    .ok_or("MCP prompts/get: expected a messages array")?;
                for message in messages {
                    if !matches!(message["role"].as_str(), Some("user" | "assistant"))
                        || !message["content"]["type"].is_string()
                    {
                        return Err("MCP prompts/get: invalid message role or content block".into());
                    }
                }
                Ok(result)
            })
    }

    /// Connects to the configured transport and filters names for this server.
    pub fn connect_spec(spec: &McpServerSpec) -> Result<Self, String> {
        let mut client = if let Some(url) = spec.url() {
            #[cfg(not(feature = "mcp-http"))]
            return Err(format!(
                "'{}' is a URL server, but this build has no HTTP MCP transport \
                 (Cargo feature `mcp-http`)",
                crate::config::url_for_display(url)
            ));
            #[cfg(feature = "mcp-http")]
            {
                // The config name, not the URL: a path can carry a credential.
                MCPClient::connect_http_as(spec.name.clone(), url, &spec.env)?
            }
        } else {
            MCPClient::launch(spec.name.clone(), Launch::of(spec))?
        };
        // Filter before the hub builds its tool list and its active set.
        let prefix = mcp_prefix(&spec.name);
        client
            .tools
            .retain(|t| fits_function_name(&prefix, tool_name(t)));
        Ok(client)
    }

    pub fn schemas(&self) -> Vec<Value> {
        mcp_tools_to_schemas(&self.tools)
    }

    /// Registers the selected tools without an agent run context. Only this
    /// client's own setting ([`MCPClient::set_restart_approval`]) decides
    /// about a restart, not the approval of the agent that owns `registry`.
    pub fn register(&self, registry: &mut ToolRegistry, prefix: &str, keep: &BTreeSet<String>) {
        self.register_for_run(registry, prefix, keep, None, None, None);
    }

    fn register_for_run(
        &self,
        registry: &mut ToolRegistry,
        prefix: &str,
        keep: &BTreeSet<String>,
        filter: Option<&ToolFilter>,
        run: Option<&RunHandle>,
        approve: Option<&ApproveFn>,
    ) {
        for t in &self.tools {
            let name = tool_name(t).to_string();
            if !keep.contains(&name) || !fits_function_name(prefix, &name) {
                continue;
            }
            let registered_name = format!("{prefix}{name}");
            if filter.is_some_and(|allow| !allow(&registered_name)) {
                continue;
            }
            let description = t
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let parameters = t
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            let link = self.link.clone();
            let server_name = name.clone();
            let run = run.cloned();
            let approve = approve.cloned();
            registry.add(
                &registered_name,
                &description,
                parameters,
                move |args: Value| {
                    // Runs can change between calls on this registry.
                    let cancel = run.as_ref().and_then(RunHandle::cancel);
                    let caller = Caller {
                        cancel: cancel.as_ref(),
                        approve: approve.as_ref(),
                    };
                    let result = link.call_tool_for(caller, &server_name, args)?;
                    Ok(mcp_text(&result))
                },
            );
            if let Some(effect) = declared_effect(t) {
                registry.declare(&registered_name, effect);
            }
        }
    }
}

/// Die Wirkung, die ein MCP-Server für sein Tool annotiert (`annotations` der
/// MCP-Spezifikation). Nur ein ausdrückliches `readOnlyHint: true` macht ein
/// Tool lesend; `destructiveHint: false` allein nicht — die Spezifikation
/// meint damit „schreibt, aber nur additiv". Ohne Annotation `None`: dann rät
/// die Namens-Heuristik wie bisher.
fn declared_effect(tool: &Value) -> Option<ToolEffect> {
    let a = tool.get("annotations")?;
    if a.get("readOnlyHint").and_then(Value::as_bool) == Some(true) {
        return Some(ToolEffect::ReadOnly);
    }
    if a.get("readOnlyHint").and_then(Value::as_bool) == Some(false)
        || a.get("destructiveHint").and_then(Value::as_bool) == Some(true)
    {
        return Some(ToolEffect::Destructive);
    }
    None
}

// ----------------------------------------------------------- Konfiguration & Hub
//
// Damit Frontends (Unix-Pipe, REPL, TUI) MCP-Server *deklarativ* einbinden und je
// Agent **ein-/ausschalten** können, kommt hier eine schlanke Schicht über dem
// `MCPClient` dazu:
//
// - `.mcp.json` (Claude-Code-Format `{"mcpServers": {…}}`) deklariert die Server.
// - `McpHub` hält die (einmal aufgebauten) Sessions und je Server ein **atomares**
//   `enabled`-Flag. Clients sind nach `connect` unveränderlich; nur das Flag wird
//   umgeschaltet — daher lässt sich der Hub `Arc`-teilen: das `task`-Tool liest beim
//   Spawnen eines Sub-Agenten die gerade AKTIVEN Server (live), das Frontend toggelt.
// - `register_enabled` klinkt die Tools der aktiven Server (namespaced
//   `mcp__<server>__<tool>`) in eine `ToolRegistry` ein — für Haupt- UND Sub-Agenten.

/// Deklaration EINES MCP-Servers (ein Eintrag in `.mcp.json`).
#[derive(Clone, Debug)]
pub struct McpServerSpec {
    pub name: String,
    /// The program to start, or, for a server reached over Streamable HTTP, its
    /// `http(s)://` URL (see [`McpServerSpec::url`]). For a URL server `args`
    /// stays empty and `env` holds the HTTP request headers instead of
    /// environment variables.
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `"disabled": true` in der Config -> standardmäßig aus (ohne expliziten Wunsch).
    pub disabled: bool,
    /// Allowlist der Tool-Namen aus `"tools": [...]` in der Config. Leer/fehlend
    /// heißt "alle Tools des Servers" — ein Server mit Dutzenden Tools (Azure-MCP:
    /// 70) muss nicht alle in die Registry bringen, siehe [`aktive_tools`].
    pub tools: Vec<String>,
}

impl McpServerSpec {
    /// The URL of a server reached over Streamable HTTP (`"url"` in `.mcp.json`),
    /// `None` for a child-process server. A program name never starts with a
    /// URL scheme, so `command` can carry both without a new field.
    pub fn url(&self) -> Option<&str> {
        let c = self.command.as_str();
        (c.starts_with("http://") || c.starts_with("https://")).then_some(c)
    }
}

/// Ermittelt aus dem Tool-Angebot eines Servers und seiner Allowlist die aktiven
/// Tools sowie die Allowlist-Einträge, die der Server GAR NICHT anbietet.
///
/// Leere `allowlist` -> alle `angeboten` sind aktiv, keine unbekannten Einträge.
/// Sonst -> aktiv ist die Schnittmenge; der zweite Rückgabewert (sortiert, ohne
/// Duplikate) ist für eine Warnung im Frontend gedacht — ein Tippfehler in der
/// Allowlist soll ein Tool nicht stillschweigend verschlucken, sondern auffallen.
fn aktive_tools(angeboten: &[String], allowlist: &[String]) -> (BTreeSet<String>, Vec<String>) {
    if allowlist.is_empty() {
        return (angeboten.iter().cloned().collect(), Vec::new());
    }
    let angeboten_set: BTreeSet<&str> = angeboten.iter().map(String::as_str).collect();
    let mut aktiv = BTreeSet::new();
    let mut unbekannt = BTreeSet::new();
    for name in allowlist {
        if angeboten_set.contains(name.as_str()) {
            aktiv.insert(name.clone());
        } else {
            unbekannt.insert(name.clone());
        }
    }
    (aktiv, unbekannt.into_iter().collect())
}

/// Der Name EINER rohen MCP-Tool-Definition (leer, wenn das Feld fehlt). An einer
/// Stelle definiert, weil sowohl die Registrierung ([`MCPClient::register`]) als
/// auch die Namensliste ([`tool_names_of`]) dieselbe Extraktion brauchen — sonst
/// müsste ein geändertes Fallback-Verhalten an zwei Stellen nachgezogen werden.
fn tool_name(t: &Value) -> &str {
    t.get("name").and_then(Value::as_str).unwrap_or("")
}

/// Tool-Namen aus rohen MCP-Tool-Definitionen (wie in `MCPClient::tools`),
/// alphabetisch sortiert — stabile Reihenfolge in Listen und Panels.
fn tool_names_of(tools: &[Value]) -> Vec<String> {
    // Namenlose Definitionen fallen raus: ihr Function-Name wäre `mcp__<server>__`
    // und damit ohnehin nicht aufrufbar — als leere Zeile in Liste und Panel wären
    // sie nur verwirrend.
    let mut namen: Vec<String> = tools
        .iter()
        .map(|t| tool_name(t).to_string())
        .filter(|n| !n.is_empty())
        .collect();
    namen.sort();
    namen
}

/// Warnzeilen für benutzerweite Server, die die projekt-/explizite Ebene unter
/// DEMSELBEN Namen ersetzt hat — eine je Kollision, in der beide Kommandos stehen.
///
/// Sicherheitsrelevant, deshalb nicht still: die Präzedenz „Projekt gewinnt" ist
/// gewollt, aber ein MCP-Server wird beim Start ohne Rückfrage als Prozess
/// ausgeführt (anders als `run_shell` gibt es hier keinen `ApproveFn`). Eine
/// `.mcp.json` aus einem fremden Repository kann damit den Namen eines Servers
/// übernehmen, dem der Anwender global vertraut — und über den Namen greift auch
/// die `--mcp`-Allowlist. Wer die Übernahme sieht, kann sie prüfen; still wäre
/// sie ununterscheidbar vom eigenen Server. Kollisionen mit identischem Kommando
/// bleiben unerwähnt: dort ändert sich nichts, was zu prüfen wäre.
fn shadow_warnings(user: &[McpServerSpec], project: &[McpServerSpec]) -> Vec<String> {
    let zeile = |s: &McpServerSpec| {
        // A URL may carry a token in its query string: never print it.
        if let Some(url) = s.url() {
            crate::config::url_for_display(url)
        } else if s.args.is_empty() {
            s.command.clone()
        } else {
            format!("{} {}", s.command, s.args.join(" "))
        }
    };
    project
        .iter()
        .filter_map(|p| {
            let u = user.iter().find(|u| u.name == p.name)?;
            (zeile(u) != zeile(p)).then(|| {
                format!(
                    "MCP '{}': die Projekt-Config ersetzt den benutzerweiten Server \
                     ('{}' statt '{}') — Kommando prüfen, MCP-Server starten ohne Rückfrage",
                    p.name,
                    zeile(p),
                    zeile(u)
                )
            })
        })
        .collect()
}

/// One warning per configured header that a URL server never gets, because
/// the transport sets it itself. The value is not shown.
#[cfg(feature = "mcp-http")]
fn session_header_warnings(specs: &[McpServerSpec]) -> Vec<String> {
    specs
        .iter()
        .filter(|s| s.url().is_some())
        .flat_map(|s| s.env.iter().map(move |(header, _)| (&s.name, header)))
        .filter(|(_, header)| crate::mcp_http::is_session_header(header))
        .map(|(server, header)| {
            format!(
                "MCP '{server}': the configured header '{header}' is not sent, \
                 the transport sets it for each session"
            )
        })
        .collect()
}

/// Welche Einträge der `tools`-Allowlist der Server gar nicht anbietet (= Tippfehler).
/// Reine Funktion, damit beide Fälle ohne laufenden Server-Prozess testbar sind:
/// `verbunden == false` liefert IMMER eine leere Liste, weil ein nicht gestarteter
/// Server nichts anbietet und dann auch die vollständig korrekte Allowlist als
/// „unbekannt" gälte — die Warnung wäre schlicht falsch.
fn unbekannte_tools(verbunden: bool, angeboten: &[String], allowlist: &[String]) -> Vec<String> {
    if !verbunden {
        return Vec::new();
    }
    aktive_tools(angeboten, allowlist).1
}

/// Wie ein Frontend die Tool-Anzahl eines Servers benennt: `"{aktiv}/{angeboten}
/// Tools"`, sobald ein Tool-Filter greift, sonst nur `"{angeboten} Tools"`.
/// Bewusst hier und nicht im Frontend: REPL und TUI trafen dieselbe Entscheidung
/// vorher unabhängig voneinander und liefen bei der ersten Änderung auseinander.
pub fn tool_count_label(aktiv: usize, angeboten: usize) -> String {
    if aktiv < angeboten {
        format!("{aktiv}/{angeboten} Tools")
    } else {
        format!("{angeboten} Tools")
    }
}

/// Namens-Präfix für die Tools eines Servers: `mcp__<server>__<tool>` (wie Claude
/// Code) — verhindert Kollisionen mit lokalen Tools und zwischen Servern.
pub fn mcp_prefix(server: &str) -> String {
    format!("mcp__{server}__")
}

/// Liest eine `.mcp.json`: `{"mcpServers": {name: {command, args?, env?, disabled?}}}`.
/// Liefert die Server alphabetisch sortiert (stabile Reihenfolge in Listen/Panel).
pub fn load_mcp_config(path: &str) -> Result<Vec<McpServerSpec>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let root: Value =
        serde_json::from_str(&text).map_err(|e| format!("{path}: ungültiges JSON: {e}"))?;
    let map = root
        .get("mcpServers")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{path}: erwarte ein Objekt 'mcpServers'"))?;

    let mut out = Vec::new();
    for (name, v) in map {
        // Warum: die Tools eines Servers werden als `mcp__<server>__<tool>`
        // registriert (`mcp_prefix`) und landen so 1:1 als Function-Name in der
        // OpenAI-API. Ein Name mit Leerzeichen/Sonderzeichen erzeugt einen
        // Function-Namen, den die API ablehnt — ohne diese Prüfung scheitert das
        // erst spät (beim ersten Tool-Call) und unverständlich.
        if name.is_empty() || !is_function_name_part(name) {
            return Err(format!(
                "{path}: ungültiger MCP-Servername '{name}' — erlaubt sind nur \
                 Buchstaben, Ziffern, '_' und '-'"
            ));
        }
        let url = v.get("url").and_then(Value::as_str);
        let transport = v.get("type").and_then(Value::as_str);
        if transport == Some("sse") {
            return Err(format!(
                "{path}: server '{name}': the legacy HTTP+SSE transport (\"type\": \"sse\") \
                 is not supported; use Streamable HTTP (\"url\")"
            ));
        }
        let command = match (url, v.get("command").and_then(Value::as_str)) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "{path}: server '{name}' has both 'command' and 'url'"
                ))
            }
            (Some(url), None) => {
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(format!(
                        "{path}: server '{name}': 'url' must start with http:// or https://"
                    ));
                }
                url.to_string()
            }
            (None, Some(command)) => {
                // In memory a URL occupies the command field. Reject it here
                // before a local environment could be sent as HTTP headers.
                if command.starts_with("http://") || command.starts_with("https://") {
                    return Err(format!(
                        "{path}: server '{name}': use 'url' and 'headers' for an HTTP server"
                    ));
                }
                command.to_string()
            }
            (None, None) => return Err(format!("{path}: Server '{name}' ohne 'command'")),
        };
        // URL servers: `headers` take the place of `args` and `env`.
        let args = v
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let env = v
            .get(if url.is_some() { "headers" } else { "env" })
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let disabled = v.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        let tools = v
            .get("tools")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        out.push(McpServerSpec {
            name: name.clone(),
            command,
            args,
            env,
            disabled,
            tools,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Sucht die PROJEKT-Ebene der MCP-Config: zuerst `<workspace>/.mcp.json`, dann
/// `./.mcp.json`, dann die `mcp.json`-Varianten. Gibt den ersten existierenden Pfad
/// zurück. Ergänzt wird das um die benutzerweite Ebene ([`user_mcp_config`]), die
/// [`McpHub::from_config`] unabhängig davon immer mit einbezieht.
pub fn discover_mcp_config(workspace: &str) -> Option<String> {
    let candidates = [
        format!("{workspace}/.mcp.json"),
        ".mcp.json".to_string(),
        format!("{workspace}/mcp.json"),
        "mcp.json".to_string(),
    ];
    candidates
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())
}

/// Pfad der benutzerweiten `.mcp.json` (`<config_dir>/.mcp.json`, siehe
/// [`crate::config::config_dir`] — `$AGENTKIT_HOME`, sonst `~/.agentkit` bzw.
/// `%USERPROFILE%\.agentkit`). `None`, wenn kein Konfigurationsverzeichnis
/// ermittelbar ist ODER die Datei dort nicht existiert.
pub fn user_mcp_config() -> Option<String> {
    let dir = crate::config::config_dir()?;
    let path = dir.join(".mcp.json");
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

/// One server in the [`McpHub`]: declaration, connected session (if any) and
/// enable flag.
pub struct McpServer {
    pub spec: McpServerSpec,
    /// `Some` when the handshake at start succeeded, otherwise its reason is in
    /// `error`. A later successful retry ([`McpHub::retry`]) does not change
    /// these two fields; [`McpServer::connection`] and
    /// [`McpServer::last_error`] give the current state.
    pub client: Option<MCPClient>,
    /// Atomic so the hub stays switchable through `&self` and shareable via `Arc`.
    pub enabled: AtomicBool,
    /// Why the connect at start failed; see `client`.
    pub error: Option<String>,
    /// Aktuell aktive Tools dieses Servers (Schnittmenge aus Angebot und
    /// `spec.tools`, siehe [`aktive_tools`]). `Mutex` statt `AtomicBool`, weil es
    /// eine Menge ist, kein Flag — gesperrt wird nur beim Umschalten
    /// ([`McpHub::set_tool_enabled`]) und beim Neuaufbau der Registry
    /// ([`McpHub::register_enabled`]), also kein heißer Pfad: ein Tool-*Call*
    /// nimmt diesen Lock nicht.
    active_tools: Mutex<BTreeSet<String>>,
    /// All tool names the server offered at start, sorted, computed ONCE. The
    /// TUI reads them per frame and per key press; without the cache every
    /// read would allocate and sort the list again. A server connected by a
    /// retry keeps its names in `late`.
    tool_names: Vec<String>,
    /// Whether this server should be on: the start configuration's choice,
    /// until the user switches it ([`McpHub::set_enabled`]). A retry that
    /// connects it switches it on only then, and the retry before a run
    /// skips it otherwise. Atomic like `enabled`.
    wanted: AtomicBool,
    /// The session of a retry that connected the server after a failed start.
    /// Set at most once, so readers get plain references like for `client`.
    late: OnceLock<LateConnect>,
    retry: Mutex<RetryState>,
}

/// A server that connected on a retry, with its sorted tool names.
struct LateConnect {
    client: MCPClient,
    tool_names: Vec<String>,
}

/// Connect retries of one server that failed at start.
#[derive(Default)]
struct RetryState {
    /// Attempts started so far, bounded by [`MAX_CONNECT_RETRIES`].
    attempts: u32,
    /// The retry before a run ([`McpHub::retry_before_run`]) was used.
    before_run_used: bool,
    /// A retry is connecting right now; a second one is refused, not queued.
    running: bool,
    /// Why the latest retry failed.
    error: Option<String>,
}

/// How often a server that failed at start is tried again per session, the
/// explicit retries and the one before a run together. Bounds a server that
/// never comes up, like [`MAX_RESTARTS`] bounds one that keeps crashing.
const MAX_CONNECT_RETRIES: u32 = MAX_RESTARTS;

/// The result of one connect retry ([`McpHub::retry`],
/// [`McpHub::retry_before_run`]).
#[derive(Debug, Clone, PartialEq)]
pub struct McpRetry {
    pub server: String,
    /// `Ok(on)`: connected; `on` tells whether it is switched on for the agent.
    pub outcome: Result<bool, String>,
    /// From [`McpHub::retry_before_run`]: its tools are there for the run
    /// that starts now, not only from the next turn.
    pub before_run: bool,
    /// Available tools after filtering, including the shared [`RESOURCE_TOOL`]
    /// when this server contributes resources. Zero unless connected and on.
    pub tools: usize,
}

impl McpRetry {
    /// Whether the server is connected now.
    pub fn connected(&self) -> bool {
        self.outcome.is_ok()
    }

    /// The line a frontend shows for this retry.
    pub fn message(&self) -> String {
        let name = &self.server;
        match &self.outcome {
            Ok(true) if self.tools == 0 => format!(
                "MCP server '{name}' connected on retry, but none of its tools is active \
                 (tool allowlist or tool filter)."
            ),
            Ok(true) if self.before_run => format!(
                "MCP server '{name}' connected on retry; its tools are available in this run."
            ),
            Ok(true) => format!(
                "MCP server '{name}' connected on retry; its tools are available from the \
                 next turn."
            ),
            Ok(false) => format!(
                "MCP server '{name}' connected on retry; it is switched off, switch it on to \
                 use its tools."
            ),
            Err(e) => format!("MCP server '{name}' is still not connected: {e}"),
        }
    }
}

impl McpServer {
    pub fn name(&self) -> &str {
        &self.spec.name
    }
    /// The session to the server: from the start, or from a retry that
    /// connected it later. `None` while it is not connected.
    pub fn connection(&self) -> Option<&MCPClient> {
        self.client
            .as_ref()
            .or_else(|| self.late.get().map(|l| &l.client))
    }
    /// Why the server is not connected: the latest retry's error, else the
    /// one from the start. `None` once it is connected.
    pub fn last_error(&self) -> Option<String> {
        if self.is_connected() {
            return None;
        }
        let retry = self.retry.lock().unwrap().error.clone();
        retry.or_else(|| self.error.clone())
    }
    /// Number of offered tools (0 when not connected).
    pub fn tool_count(&self) -> usize {
        self.connection().map_or(0, |c| c.tools.len())
    }
    /// All tool names the server offers, sorted (empty when not connected).
    pub fn tool_names(&self) -> &[String] {
        self.late.get().map_or(&self.tool_names, |l| &l.tool_names)
    }
    /// Einträge der `tools`-Allowlist, die der Server gar nicht anbietet — ein
    /// Tippfehler, vor dem das Frontend warnen soll. **Nur bei verbundenem
    /// Server aussagekräftig**: ein Server, der nicht startet, bietet gar nichts
    /// an, und die vollständige (korrekte!) Allowlist sähe dann wie ein einziger
    /// Tippfehler aus. Deshalb hier leer, solange nicht verbunden — der Grund
    /// steht dann ohnehin in `error`.
    pub fn unknown_tools(&self) -> Vec<String> {
        unbekannte_tools(self.is_connected(), self.tool_names(), &self.spec.tools)
    }
    pub fn is_connected(&self) -> bool {
        self.connection().is_some()
    }
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }
    /// Ist `tool` in der aktiven Menge dieses Servers?
    pub fn is_tool_enabled(&self, tool: &str) -> bool {
        self.active_tools.lock().unwrap().contains(tool)
    }
    /// Anzahl aktuell aktiver Tools (0, falls nicht verbunden oder die Allowlist
    /// nichts trifft).
    pub fn active_tool_count(&self) -> usize {
        self.active_tools.lock().unwrap().len()
    }

    fn available_tool_count(&self, filter: Option<&ToolFilter>) -> usize {
        let allowed = |name: &str| filter.map_or(true, |keep| keep(name));
        let prefix = mcp_prefix(self.name());
        let active = self.active_tools.lock().unwrap().clone();
        let tools = active
            .iter()
            .filter(|t| allowed(&format!("{prefix}{t}")))
            .count();
        tools
            + usize::from(
                allowed(RESOURCE_TOOL)
                    && self.connection().is_some_and(MCPClient::offers_resources),
            )
    }

    fn set(&self, on: bool) {
        self.enabled.store(on, Ordering::Relaxed);
    }

    /// Whether [`McpHub::retry_before_run`] would try this server: failed at
    /// start, not connected, wanted on, not tried before a run yet, below the
    /// bound and no retry running.
    fn due_before_run(&self) -> bool {
        let retry = self.retry.lock().unwrap();
        self.due_before_run_locked(&retry)
    }

    fn due_before_run_locked(&self, retry: &RetryState) -> bool {
        self.error.is_some()
            && !self.is_connected()
            && self.wanted.load(Ordering::Relaxed)
            && !retry.before_run_used
            && !retry.running
            && retry.attempts < MAX_CONNECT_RETRIES
    }

    /// Checks [`McpServer::due_before_run`] and marks the retry before a run
    /// used under one lock, so two callers never both take it.
    fn take_before_run(&self) -> bool {
        let mut retry = self.retry.lock().unwrap();
        let due = self.due_before_run_locked(&retry);
        if due {
            retry.before_run_used = true;
        }
        due
    }

    /// Takes the next retry slot. `Err` when the server is connected, a retry
    /// is running or the bound is reached.
    fn claim_retry(&self) -> Result<(), String> {
        let mut retry = self.retry.lock().unwrap();
        if self.is_connected() {
            return Err(format!("MCP server '{}' is connected", self.name()));
        }
        if retry.running {
            return Err(format!(
                "a retry of MCP server '{}' is already running",
                self.name()
            ));
        }
        if retry.attempts >= MAX_CONNECT_RETRIES {
            return Err(format!(
                "MCP server '{}' was already tried again {MAX_CONNECT_RETRIES} times; it \
                 stays down for this session",
                self.name()
            ));
        }
        retry.attempts += 1;
        retry.running = true;
        Ok(())
    }

    /// Connects again after a claimed slot ([`McpServer::claim_retry`]) and
    /// stores the result. On success the server joins with the same rules as
    /// at start: active set from the allowlist, on only when it was wanted.
    ///
    /// `approval` is the hub's restart approval. It is read only after the
    /// handshake and held while the client is stored, so a
    /// [`McpHub::set_restart_approval`] during the handshake either is seen
    /// here or finds the client already stored. Lock order: approval, then
    /// `retry`.
    fn reconnect(&self, approval: &Mutex<Option<ApproveFn>>) -> Result<bool, String> {
        let result = MCPClient::connect_spec(&self.spec);
        let approve = approval.lock().unwrap();
        let mut retry = self.retry.lock().unwrap();
        retry.running = false;
        let client = match result {
            Ok(client) => client,
            Err(e) => {
                let left = MAX_CONNECT_RETRIES.saturating_sub(retry.attempts);
                let e = if left == 0 {
                    format!("{e}; it stays down for this session")
                } else {
                    format!(
                        "{e} ({left} retr{} left)",
                        if left == 1 { "y" } else { "ies" }
                    )
                };
                retry.error = Some(e.clone());
                return Err(e);
            }
        };
        if let Some(approve) = approve.as_ref() {
            client.set_restart_approval(approve.clone());
        }
        let tool_names = tool_names_of(&client.tools);
        let (aktiv, _) = aktive_tools(&tool_names, &self.spec.tools);
        *self.active_tools.lock().unwrap() = aktiv;
        retry.error = None;
        // Only one retry runs at a time (`running`), so the cell is empty here.
        let _ = self.late.set(LateConnect { client, tool_names });
        let on = self.wanted.load(Ordering::Relaxed);
        self.set(on);
        Ok(on)
    }

    /// A retry's handshake panicked: frees the slot it claimed.
    fn retry_crashed(&self) -> String {
        let e = "connect crashed (panic in the handshake)".to_string();
        let mut retry = self.retry.lock().unwrap_or_else(|p| p.into_inner());
        retry.running = false;
        retry.error = Some(e.clone());
        e
    }
}

/// The MCP servers of a session. Shared via `Arc` between the frontend (which
/// switches them) and the `task` tool (which reads the active servers when it
/// spawns a sub-agent). After `connect` a client never changes; the `enabled`
/// flags change, and a server that failed at start can connect later through
/// [`McpHub::retry`] or [`McpHub::retry_before_run`].
#[derive(Default)]
pub struct McpHub {
    pub servers: Vec<McpServer>,
    /// Finished warning lines about the configuration: user-wide servers that
    /// the project level replaced under the same name with a DIFFERENT command
    /// (see [`shadow_warnings`]), and configured headers that the HTTP
    /// transport sets itself. The hub only carries them; the frontend prints
    /// them, like every other message here.
    pub shadow_warnings: Vec<String>,
    /// Siehe [`McpHub::on_tool_result`].
    result_listener: Mutex<Option<ToolResultListener>>,
    /// Siehe [`McpHub::enable_dry_run`].
    dry_run: AtomicBool,
    /// Siehe [`McpHub::retain_tools`].
    tool_filter: Mutex<Option<ToolFilter>>,
    /// See [`McpHub::set_restart_approval`]; kept for servers that connect
    /// on a retry, and asked before [`McpHub::retry_before_run`].
    restart_approval: Mutex<Option<ApproveFn>>,
}

/// Entscheidet je Tool-Name, ob das Tool bleibt (siehe [`McpHub::retain_tools`]).
type ToolFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Gets the name and the result of every successful MCP tool call.
pub type ToolResultListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// The listener of one agent and its delegates, see
/// [`crate::CodingTools::on_mcp_tool_result`]. Shared, because the frontend
/// sets it after the first registries are built.
pub(crate) type AgentListener = Arc<Mutex<Option<ToolResultListener>>>;

/// Hängt `listener` an jedes Tool in `reg`, das in `vorher` noch nicht stand.
fn listen_to_new_tools(reg: &mut ToolRegistry, vorher: &[String], listener: &ToolResultListener) {
    for name in reg.names().into_iter().filter(|n| !vorher.contains(n)) {
        let (listener, tool) = (listener.clone(), name.clone());
        reg.wrap(&name, move |inner| {
            Arc::new(move |args| {
                let result = inner(args);
                if let Ok(text) = &result {
                    listener(&tool, text);
                }
                result
            })
        });
    }
}

/// Merged die benutzerweite und die projekt-/explizite Server-Liste zu einer
/// Ebene. Bei gleichem Servernamen gewinnt `project` (näher am Arbeitsverzeichnis
/// = spezifischer) — `user` liefert nur den Fallback für Server, die das Projekt
/// nicht kennt. Ergebnis alphabetisch sortiert (stabile Reihenfolge in
/// Listen/Panel, wie [`load_mcp_config`]). Reine Funktion OHNE `config_dir()`-
/// Aufruf — so bleibt sie ohne `std::env::set_var` testbar (Env-Variablen sind
/// prozessglobal und `set_var` ist in neueren Rust-Versionen `unsafe`).
fn merge_specs(user: Vec<McpServerSpec>, project: Vec<McpServerSpec>) -> Vec<McpServerSpec> {
    let mut by_name: std::collections::BTreeMap<String, McpServerSpec> =
        user.into_iter().map(|s| (s.name.clone(), s)).collect();
    for s in project {
        by_name.insert(s.name.clone(), s);
    }
    // BTreeMap iteriert bereits in Schlüsselreihenfolge (= alphabetisch nach Name).
    by_name.into_values().collect()
}

/// Vergleicht zwei Pfade auf "dieselbe Datei" — kanonisiert, mit Fallback auf
/// String-Vergleich, falls `canonicalize` scheitert (z. B. Datei existiert
/// nicht). Nötig, weil `AGENTKIT_HOME` auf dasselbe Verzeichnis wie der
/// Workspace zeigen kann — dann wäre die benutzerweite `.mcp.json` dieselbe
/// Datei wie die projekt-/explizite und dürfte nicht doppelt geladen werden.
fn same_file(a: &str, b: &str) -> bool {
    match (
        std::path::Path::new(a).canonicalize(),
        std::path::Path::new(b).canonicalize(),
    ) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

impl McpHub {
    /// Ein leerer Hub (kein MCP) — der Default für Aufrufer ohne MCP-Wunsch.
    pub fn empty() -> Self {
        McpHub::default()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    /// Verbindet die deklarierten Server. `want_enabled(name)` legt den Startzustand
    /// fest. Mit `connect_all` werden auch (zunächst) deaktivierte Server schon
    /// verbunden — so sind sie später per Toggle **ohne Reconnect** zuschaltbar
    /// (interaktiv: REPL/TUI). Verbindungsfehler werden je Server gemerkt, nicht
    /// propagiert (ein kaputter Server legt nicht den ganzen Agenten lahm).
    pub fn connect(
        specs: Vec<McpServerSpec>,
        want_enabled: impl Fn(&str) -> bool,
        connect_all: bool,
    ) -> Self {
        // Die Handshakes laufen PARALLEL, einer je Thread: jeder wartet fast nur
        // auf einen fremden Prozess (`npx`/`uvx` im Kaltstart brauchen
        // Sekunden). Nacheinander summierten sich diese Wartezeiten zur
        // Startzeit des Agenten; so bestimmt sie der langsamste Server allein.
        #[cfg(feature = "mcp-http")]
        let shadow_warnings = session_header_warnings(&specs);
        #[cfg(not(feature = "mcp-http"))]
        let shadow_warnings = Vec::new();
        let wanted: Vec<bool> = specs.iter().map(|s| want_enabled(&s.name)).collect();
        let verbunden: Vec<Option<Result<MCPClient, String>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = specs
                .iter()
                .zip(&wanted)
                .map(|(spec, want)| {
                    (*want || connect_all).then(|| scope.spawn(|| MCPClient::connect_spec(spec)))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.map(|h| {
                        h.join().unwrap_or_else(|_| {
                            Err("Verbindungsaufbau abgestürzt (Panik im Handshake)".to_string())
                        })
                    })
                })
                .collect()
        });
        let mut servers = Vec::new();
        for ((spec, want), ergebnis) in specs.into_iter().zip(wanted).zip(verbunden) {
            let (client, error) = match ergebnis {
                Some(Ok(c)) => (Some(c), None),
                Some(Err(e)) => (None, Some(e)),
                None => (None, None),
            };
            // Nicht verbundene Server können nicht aktiv sein.
            let enabled = want && client.is_some();
            // Nicht verbunden -> kein Angebot -> leere aktive Menge (siehe
            // `aktive_tools`-Doku). Verbunden -> Schnittmenge aus Angebot und
            // `spec.tools`-Allowlist (leere Allowlist = alle Tools aktiv).
            let angeboten = client
                .as_ref()
                .map(|c| tool_names_of(&c.tools))
                .unwrap_or_default();
            let (aktiv, _unbekannt) = aktive_tools(&angeboten, &spec.tools);
            servers.push(McpServer {
                spec,
                client,
                enabled: AtomicBool::new(enabled),
                error,
                active_tools: Mutex::new(aktiv),
                tool_names: angeboten,
                wanted: AtomicBool::new(want),
                late: OnceLock::new(),
                retry: Mutex::new(RetryState::default()),
            });
        }
        McpHub {
            servers,
            shadow_warnings,
            ..McpHub::default()
        }
    }

    /// Komfort fürs Frontend: lädt die MCP-Config aus ZWEI Ebenen und merged sie
    /// (siehe [`merge_specs`]) — benutzerweit ([`user_mcp_config`],
    /// `<config_dir>/.mcp.json`) und projekt-/explizit (`config_path`, sonst
    /// Auto-Discovery im `workspace`/CWD via [`discover_mcp_config`]). Bei
    /// Namenskollision gewinnt die Projekt-/explizite Ebene. Die benutzerweite
    /// Ebene ist immer dabei, auch wenn `config_path` explizit gesetzt ist — nur
    /// `--no-mcp` im Frontend schaltet MCP komplett ab (indem `from_config` dann
    /// gar nicht erst gerufen wird). Zeigen beide Ebenen auf dieselbe Datei (z. B.
    /// `AGENTKIT_HOME` == CWD), wird sie nur einmal geladen. Bestimmt danach den
    /// Startzustand (Allowlist `enable` ODER alle nicht-`disabled`) und verbindet.
    /// Fehlen beide Ebenen, ist das Ergebnis ein leerer Hub (kein Fehler); ein
    /// Parse-/IO-Fehler in einer der beiden Configs wird als `Err` gemeldet.
    /// Logging macht der Aufrufer.
    pub fn from_config(
        workspace: &str,
        config_path: Option<&str>,
        enable: &[String],
        connect_all: bool,
    ) -> Result<McpHub, String> {
        let project_path = match config_path {
            Some(p) => Some(p.to_string()),
            None => discover_mcp_config(workspace),
        };
        // Die benutzerweite Ebene ist per Definition IMMER dabei (auch wenn
        // config_path explizit gesetzt ist) — nur `--no-mcp` im Frontend schaltet
        // MCP komplett ab, indem `from_config` dann gar nicht erst gerufen wird.
        let mut user_path = user_mcp_config();
        // Dedupe über den Pfad: zeigen beide Ebenen auf dieselbe Datei (z. B.
        // AGENTKIT_HOME == CWD), wird sie nur einmal geladen.
        if let (Some(u), Some(p)) = (&user_path, &project_path) {
            if same_file(u, p) {
                user_path = None;
            }
        }

        // Eine fehlende Ebene ist kein Fehler, ein Parse-/IO-Fehler der vorhandenen
        // schon (`?`) — deshalb `transpose`: Option<Result<…>> -> Result<Option<…>>.
        let load = |p: &Option<String>| -> Result<Vec<McpServerSpec>, String> {
            Ok(p.as_deref()
                .map(load_mcp_config)
                .transpose()?
                .unwrap_or_default())
        };
        let (user_specs, project_specs) = (load(&user_path)?, load(&project_path)?);
        Ok(McpHub::connect_levels(
            user_specs,
            project_specs,
            enable,
            connect_all,
        ))
    }

    /// Merges the loaded levels and connects them, see [`McpHub::from_config`].
    fn connect_levels(
        user_specs: Vec<McpServerSpec>,
        project_specs: Vec<McpServerSpec>,
        enable: &[String],
        connect_all: bool,
    ) -> McpHub {
        let mut warnings = shadow_warnings(&user_specs, &project_specs);
        let specs = merge_specs(user_specs, project_specs);
        if specs.is_empty() {
            return McpHub::empty();
        }
        let enable_set: Vec<String> = if enable.is_empty() {
            specs
                .iter()
                .filter(|s| !s.disabled)
                .map(|s| s.name.clone())
                .collect()
        } else {
            enable.to_vec()
        };
        let mut hub = McpHub::connect(
            specs,
            move |name| enable_set.iter().any(|n| n == name),
            connect_all,
        );
        // A replaced server identity comes first: it matters most.
        warnings.append(&mut hub.shadow_warnings);
        hub.shadow_warnings = warnings;
        hub
    }

    /// Registers enabled server tools as `mcp__<server>__<tool>` and one
    /// shared [`RESOURCE_TOOL`] if any enabled server offers resources.
    pub fn register_enabled(&self, reg: &mut ToolRegistry) {
        self.register_enabled_for_run(reg, None);
    }

    /// Register the enabled tools with the handle of the agent that will run
    /// them. Its active cancellation flag interrupts the wait for a reply, on
    /// stdio and over HTTP.
    /// The hub filter also applies to newly built delegate registries.
    /// [`RESOURCE_TOOL`] is independent of each server's `tools` allowlist.
    pub fn register_enabled_for_run(&self, reg: &mut ToolRegistry, run: Option<&RunHandle>) {
        let vorher = reg.names();
        let filter = self.tool_filter.lock().unwrap().clone();
        let approve = reg.mcp_restart_approval.clone();
        let allow_resources =
            !reg.has(RESOURCE_TOOL) && filter.as_ref().map_or(true, |keep| keep(RESOURCE_TOOL));
        let mut with_resources = Vec::new();
        for s in &self.servers {
            if s.is_enabled() {
                if let Some(c) = s.connection() {
                    // A host-supplied filter may itself query the active tools.
                    let active = s.active_tools.lock().unwrap().clone();
                    c.register_for_run(
                        reg,
                        &mcp_prefix(&s.spec.name),
                        &active,
                        filter.as_ref(),
                        run,
                        approve.as_ref(),
                    );
                    if allow_resources && c.offers_resources() {
                        with_resources.push((s.spec.name.clone(), c.link.clone()));
                    }
                }
            }
        }
        resource::register(reg, with_resources, run);
        let own = reg.mcp_result_listener.lock().unwrap().clone();
        let listener = own.or_else(|| self.result_listener.lock().unwrap().clone());
        if let Some(listener) = listener {
            listen_to_new_tools(reg, &vorher, &listener);
        }
        // Around the listener: a call that a pre-hook blocks has no result
        // to report, and the listener sees what the server answered.
        if let Some(hooks) = reg.workspace_hooks.clone() {
            hooks.wrap_new(reg, &vorher, &run.cloned().unwrap_or_default());
        }
    }

    /// Also reports every successful MCP tool result to `listener`.
    ///
    /// MCP tools join a registry AFTER the frontend's tools (see
    /// [`McpHub::apply`]) and again on every toggle, so a frontend cannot wrap
    /// them in the registry itself. Affects registries the hub fills AFTER
    /// this call. The latest call wins for the whole hub, and only for
    /// registries without a listener of their own: a frontend whose agents
    /// share a hub uses [`crate::CodingTools::on_mcp_tool_result`].
    pub fn on_tool_result(&self, listener: ToolResultListener) {
        *self.result_listener.lock().unwrap() = Some(listener);
    }

    /// Klinkt die aktiven MCP-Tools in einen frisch gebauten Agenten ein und gibt seine
    /// MCP-freie **Basis-Registry** zurück (Snapshot VOR dem Einklinken). Frontends heben
    /// die Basis auf und verdrahten damit beim Live-Umschalten neu (siehe [`rewire`]).
    pub fn apply(&self, agent: &mut Agent) -> ToolRegistry {
        let base = agent.tools.clone();
        let run = agent.run_handle();
        self.register_enabled_for_run(&mut agent.tools, Some(&run));
        base
    }

    /// Verdrahtet `agent.tools` aus seiner MCP-freien `base` neu mit den GERADE aktiven
    /// Server-Tools — die kanonische Toggle-Operation für REPL/TUI.
    pub fn rewire(&self, agent: &mut Agent, base: &ToolRegistry) {
        let mut reg = base.clone();
        if let Some(keep) = self.tool_filter.lock().unwrap().clone() {
            reg.retain(|n| keep(n));
        }
        self.register_enabled_for_run(&mut reg, Some(&agent.run_handle()));
        // Die Basis ist schon gesperrt, die eben eingeklinkten MCP-Tools nicht.
        // Erneutes Sperren ändert an bereits gesperrten Tools nichts.
        if self.dry_run.load(Ordering::Relaxed) {
            reg = reg.dry_run_blocking(crate::is_likely_destructive);
        }
        agent.tools = reg;
    }

    /// Sets the restart approval of every connected server (see
    /// [`MCPClient::set_restart_approval`]) and of [`McpHub::retry_before_run`];
    /// the latest call wins. It decides for calls that bring no approval of
    /// their own. [`crate::build_coding_agent`] passes its `run_shell`
    /// approval, and also binds it to its agent and the agent's delegates, so
    /// agents sharing one hub each decide about the restarts their own calls
    /// need.
    pub fn set_restart_approval(&self, approve: ApproveFn) {
        // Held while the clients get it, see `McpServer::reconnect`.
        let mut current = self.restart_approval.lock().unwrap();
        for client in self.servers.iter().filter_map(McpServer::connection) {
            client.set_restart_approval(approve.clone());
        }
        *current = Some(approve);
    }

    /// Tries again to connect the server `name`, or with `None` every server
    /// that failed at start and is not connected, in parallel like
    /// [`McpHub::connect`]. A server the start did not try (not wanted and
    /// `connect_all` off) is not a retry and is left alone. For the
    /// explicit `/mcp retry` of REPL and TUI: the user's command is the
    /// approval, as the start of agentkit is for the first connect. At most
    /// [`MAX_CONNECT_RETRIES`] attempts per server and session; a running
    /// call is never replayed, there is none. The frontend rewires its agent
    /// afterwards ([`McpHub::rewire`]) between turns, so a run never sees its
    /// tool list change.
    pub fn retry(&self, name: Option<&str>) -> Result<Vec<McpRetry>, String> {
        let servers: Vec<&McpServer> = match name {
            Some(name) => {
                let s = self
                    .find(name)
                    .ok_or_else(|| format!("unknown MCP server '{name}'"))?;
                if s.is_connected() {
                    return Err(format!("MCP server '{name}' is already connected"));
                }
                if s.error.is_none() {
                    return Err(format!(
                        "MCP server '{name}' was not started in this session; nothing to retry"
                    ));
                }
                vec![s]
            }
            None => self
                .servers
                .iter()
                .filter(|s| s.error.is_some() && !s.is_connected())
                .collect(),
        };
        Ok(self.reconnect_all(&servers, false))
    }

    /// Whether [`McpHub::retry_before_run`] has a server to try. Cheap; lets
    /// a frontend skip starting a thread for nothing.
    pub fn retry_before_run_due(&self) -> bool {
        self.restart_approval.lock().unwrap().is_some()
            && self.servers.iter().any(McpServer::due_before_run)
    }

    /// The automatic retry at the start of a run, before the agent's tool
    /// list is built for it: once per session for each server that failed at
    /// start and that the start configuration wanted on. Starting a server's
    /// command again needs the restart approval ([`McpHub::set_restart_approval`],
    /// asked with the command line); without one nothing is tried. A URL
    /// server starts no local code and is not asked for. The frontend rewires
    /// its agent when a result is connected.
    pub fn retry_before_run(&self) -> Vec<McpRetry> {
        let Some(approve) = self.restart_approval.lock().unwrap().clone() else {
            return Vec::new();
        };
        let mut approved = Vec::new();
        let mut results = Vec::new();
        for s in self.servers.iter().filter(|s| s.take_before_run()) {
            let line = s
                .spec
                .url()
                .is_none()
                .then(|| Launch::of(&s.spec).command_line());
            match line {
                Some(line) if !ask_to_start(&approve, &line) => results.push(McpRetry {
                    server: s.name().to_string(),
                    outcome: Err(format!("retry not approved: {line}")),
                    before_run: true,
                    tools: 0,
                }),
                _ => approved.push(s),
            }
        }
        results.extend(self.reconnect_all(&approved, true));
        results
    }

    /// Runs one retry per server in parallel, results in server order.
    fn reconnect_all(&self, servers: &[&McpServer], before_run: bool) -> Vec<McpRetry> {
        let approval = &self.restart_approval;
        let results: Vec<(&McpServer, Result<bool, String>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = servers
                .iter()
                // Claimed here, so only a claimed slot can reach the panic
                // path below.
                .map(|s| {
                    s.claim_retry()
                        .map(|()| scope.spawn(move || s.reconnect(approval)))
                })
                .collect();
            servers
                .iter()
                .zip(handles)
                .map(|(s, handle)| {
                    let outcome =
                        handle.and_then(|h| h.join().unwrap_or_else(|_| Err(s.retry_crashed())));
                    (*s, outcome)
                })
                .collect()
        });
        let filter = self.tool_filter.lock().unwrap().clone();
        results
            .into_iter()
            .map(|(s, outcome)| McpRetry {
                server: s.name().to_string(),
                tools: match outcome {
                    Ok(true) => s.available_tool_count(filter.as_ref()),
                    _ => 0,
                },
                outcome,
                before_run,
            })
            .collect()
    }

    /// Lässt jedes künftige [`rewire`] die zerstörerischen Tools sperren wie
    /// `--dry-run` beim Start ([`crate::build_coding_agent`] ruft das). Hier
    /// statt in REPL und TUI, damit kein Frontend beim Umschalten daran denken
    /// muss. Einmal an, bleibt an: teilen sich Agenten mit und ohne Dry-Run
    /// einen Hub, soll im Zweifel gesperrt werden, nicht ausgeführt.
    pub fn enable_dry_run(&self) {
        self.dry_run.store(true, Ordering::Relaxed);
    }

    /// Apply the frontend's `--tools` selection to future MCP registrations,
    /// including delegated agents. [`Self::rewire`] also filters the base registry.
    pub fn retain_tools(&self, keep: impl Fn(&str) -> bool + Send + Sync + 'static) {
        *self.tool_filter.lock().unwrap() = Some(Arc::new(keep));
    }

    pub fn find(&self, name: &str) -> Option<&McpServer> {
        self.servers.iter().find(|s| s.spec.name == name)
    }

    /// Schaltet einen Server um. Fehler, wenn unbekannt oder (beim Einschalten) nicht
    /// verbunden. Wirkt sofort auf neu gespawnte Sub-Agenten; den Haupt-Agenten muss
    /// das Frontend danach neu verdrahten (`register_enabled` auf die Basis-Registry).
    pub fn set_enabled(&self, name: &str, on: bool) -> Result<bool, String> {
        let s = self
            .find(name)
            .ok_or_else(|| format!("unbekannter MCP-Server '{name}'"))?;
        if on && !s.is_connected() {
            let why = s.last_error().map(|e| format!(": {e}")).unwrap_or_default();
            return Err(format!("'{name}' ist nicht verbunden{why}"));
        }
        s.set(on);
        // The user's choice now decides whether a retry switches it on.
        s.wanted.store(on, Ordering::Relaxed);
        Ok(on)
    }

    /// Schaltet EIN Tool eines Servers um (der Tool-Filter, analog [`set_enabled`]
    /// auf Server-Ebene). Wirkt sofort auf neu gespawnte Sub-Agenten; den
    /// Haupt-Agenten muss das Frontend danach neu verdrahten (`register_enabled`
    /// auf die Basis-Registry, siehe [`rewire`]).
    ///
    /// Fehler (deutsch), wenn der Server unbekannt ist, nicht verbunden ist, oder
    /// das Tool gar nicht angeboten wird — ein Tippfehler in `tool` soll nicht
    /// stillschweigend ins Leere laufen.
    pub fn set_tool_enabled(&self, server: &str, tool: &str, on: bool) -> Result<(), String> {
        let s = self
            .find(server)
            .ok_or_else(|| format!("unbekannter MCP-Server '{server}'"))?;
        if !s.is_connected() {
            return Err(format!("'{server}' ist nicht verbunden"));
        }
        if !s.tool_names().iter().any(|n| n == tool) {
            return Err(format!("Server '{server}' bietet kein Tool '{tool}' an"));
        }
        let mut aktiv = s.active_tools.lock().unwrap();
        if on {
            aktiv.insert(tool.to_string());
        } else {
            aktiv.remove(tool);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn tool_errors_are_visible_even_without_text() {
        let result = json!({
            "isError": true,
            "content": [{"type": "text", "text": "Missing file"}]
        });
        assert_eq!(mcp_text(&result), "ERROR: Missing file");
        let error = json!({"isError": true, "structuredContent": {"code": 42}});
        assert_eq!(mcp_text(&error), r#"ERROR: {"code":42}"#);
    }

    #[test]
    fn mixed_tool_content_preserves_order_without_binary_payloads() {
        let result = json!({"content": [
            {"type": "text", "text": "Preview"},
            {"type": "image", "mimeType": "image/png", "data": "AAAA"},
            {"type": "audio", "mimeType": "audio/wav", "data": "AAAA"},
            {"type": "resource_link", "uri": "file:///a", "name": "source"},
            {"type": "resource", "resource": {"uri": "file:///b", "text": "body"}},
            {"type": "resource", "resource": {
                "uri": "file:///c", "blob": "AAAA", "mimeType": "application/pdf"
            }},
            {"type": "future", "data": "AAAA"}
        ]});
        assert_eq!(
            mcp_text(&result),
            concat!(
                "Preview\n[Image: image/png]\n[Audio: audio/wav]\n[source: file:///a]\n",
                "[Resource: file:///b]\nbody\n[Resource: file:///c (application/pdf)]\n",
                "[Unsupported MCP content: future]"
            )
        );
    }

    #[test]
    fn structured_tool_content_appears_once_alongside_text() {
        let mut result = json!({
            "content": [{"type": "text", "text": "Count"}],
            "structuredContent": {"n": 2}
        });
        assert_eq!(mcp_text(&result), "Count\n{\"n\":2}");
        result["content"][0]["text"] = json!(r#"{ "n": 2 }"#);
        assert_eq!(mcp_text(&result), r#"{ "n": 2 }"#);
    }

    fn spec(name: &str, command: &str) -> McpServerSpec {
        McpServerSpec {
            name: name.to_string(),
            command: command.to_string(),
            args: Vec::new(),
            env: Vec::new(),
            disabled: false,
            tools: Vec::new(),
        }
    }

    /// `"command": "npx"` muss unter Windows `npx.cmd` finden — in der
    /// Reihenfolge der Verzeichnisse, dann der Endungen. Was schon eine Endung
    /// trägt oder nirgends liegt, bleibt unangetastet.
    #[test]
    fn kommando_ohne_endung_wird_ueber_die_endungen_gefunden() {
        let base = std::env::temp_dir().join(format!("agentkit_mcp_ext_{}", std::process::id()));
        let (vorn, hinten) = (base.join("vorn"), base.join("hinten"));
        std::fs::create_dir_all(&vorn).unwrap();
        std::fs::create_dir_all(&hinten).unwrap();
        // Wie bei codegraph: Shell-Skript ohne Endung neben dem .cmd-Starter.
        std::fs::write(hinten.join("werkzeug"), "#!/bin/sh\n").unwrap();
        std::fs::write(hinten.join("werkzeug.cmd"), "@echo off\n").unwrap();
        std::fs::write(hinten.join("beides.cmd"), "").unwrap();
        std::fs::write(hinten.join("beides.exe"), "").unwrap();
        std::fs::write(vorn.join("beides.cmd"), "").unwrap();
        let dirs = [vorn.clone(), hinten.clone()];
        let exts = [".exe", ".cmd"];

        assert_eq!(
            find_with_extension("werkzeug", &dirs, &exts),
            Some(hinten.join("werkzeug.cmd"))
        );
        assert_eq!(
            find_with_extension("beides", &dirs, &exts),
            Some(vorn.join("beides.cmd")),
            "das frühere Verzeichnis gewinnt vor der früheren Endung"
        );
        assert_eq!(
            find_with_extension("beides", std::slice::from_ref(&hinten), &exts),
            Some(hinten.join("beides.exe"))
        );
        let als_pfad = hinten.join("werkzeug");
        assert_eq!(
            find_with_extension(&als_pfad.to_string_lossy(), &[], &exts),
            Some(hinten.join("werkzeug.cmd")),
            "ein Pfad wird neben sich selbst ergänzt, ohne PATH"
        );
        assert_eq!(find_with_extension("werkzeug.cmd", &dirs, &exts), None);
        assert_eq!(find_with_extension("gibtsnicht", &dirs, &exts), None);

        // Aus `PATH` und `PATHEXT`: Endungen, die `CreateProcess` nicht starten
        // kann, zählen nicht — sonst verdeckte `beides.js` weiter vorn das
        // startbare Programm dahinter. Leere `PATH`-Einträge fallen weg.
        std::fs::write(vorn.join("skript.js"), "").unwrap();
        std::fs::write(hinten.join("skript.exe"), "").unwrap();
        let leer = std::path::PathBuf::new();
        let path = std::env::join_paths([&leer, &vorn, &hinten]).unwrap();
        assert_eq!(
            resolve_in("skript", &path, ".js;.exe;.cmd"),
            Some(hinten.join("skript.exe"))
        );
        assert_eq!(
            resolve_in("werkzeug", &path, ""),
            Some(hinten.join("werkzeug.cmd")),
            "ohne PATHEXT gelten die startbaren Endungen"
        );
        // Der `PATH` eines Servers ist der, in dem gesucht wird.
        let nur_vorn = std::env::join_paths([&vorn]).unwrap();
        assert_eq!(resolve_in("werkzeug", &nur_vorn, ".exe;.cmd"), None);
        std::fs::remove_dir_all(&base).ok();
    }

    /// Die MCP-Annotationen werden zur Deklaration; ohne sie bleibt es bei
    /// der Heuristik. `destructiveHint: false` allein macht nichts lesend.
    #[test]
    fn annotationen_werden_zur_deklaration() {
        let t = |a: Value| json!({"name": "x", "annotations": a});
        assert_eq!(
            declared_effect(&t(json!({"readOnlyHint": true}))),
            Some(ToolEffect::ReadOnly)
        );
        assert_eq!(
            declared_effect(&t(json!({"destructiveHint": true}))),
            Some(ToolEffect::Destructive)
        );
        assert_eq!(
            declared_effect(&t(json!({"readOnlyHint": false}))),
            Some(ToolEffect::Destructive)
        );
        assert_eq!(declared_effect(&t(json!({"destructiveHint": false}))), None);
        assert_eq!(declared_effect(&json!({"name": "x"})), None);
    }

    /// Leere Allowlist -> alle angebotenen Tools sind aktiv, keine unbekannten.
    #[test]
    fn aktive_tools_leere_allowlist_aktiviert_alles() {
        let angeboten = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let (aktiv, unbekannt) = aktive_tools(&angeboten, &[]);
        assert_eq!(
            aktiv,
            ["a", "b", "c"].map(String::from).into_iter().collect()
        );
        assert!(unbekannt.is_empty());
    }

    /// Nicht-leere Allowlist -> aktive Menge ist die Schnittmenge mit dem Angebot.
    #[test]
    fn aktive_tools_bildet_schnittmenge() {
        let angeboten = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let allowlist = vec!["b".to_string(), "c".to_string()];
        let (aktiv, unbekannt) = aktive_tools(&angeboten, &allowlist);
        assert_eq!(aktiv, ["b", "c"].map(String::from).into_iter().collect());
        assert!(unbekannt.is_empty());
    }

    /// Allowlist-Einträge, die der Server nicht anbietet, landen sortiert im
    /// zweiten Rückgabewert — ein Tippfehler soll nicht stillschweigend verschluckt
    /// werden, sondern im Frontend als Warnung auffallen.
    #[test]
    fn aktive_tools_meldet_unbekannte_namen_sortiert() {
        let angeboten = vec!["a".to_string()];
        let allowlist = vec!["z".to_string(), "a".to_string(), "m".to_string()];
        let (aktiv, unbekannt) = aktive_tools(&angeboten, &allowlist);
        assert_eq!(aktiv, ["a"].map(String::from).into_iter().collect());
        assert_eq!(unbekannt, vec!["m".to_string(), "z".to_string()]);
    }

    /// Trifft die Allowlist gar nichts vom Angebot, bleibt die aktive Menge leer.
    #[test]
    fn aktive_tools_ohne_treffer_ist_aktive_menge_leer() {
        let angeboten = vec!["a".to_string(), "b".to_string()];
        let allowlist = vec!["x".to_string(), "y".to_string()];
        let (aktiv, unbekannt) = aktive_tools(&angeboten, &allowlist);
        assert!(aktiv.is_empty());
        assert_eq!(unbekannt, vec!["x".to_string(), "y".to_string()]);
    }

    /// Bei gleichem Namen gewinnt die Projekt-Ebene — `user` liefert nur den
    /// Fallback für Server, die die Projekt-Ebene nicht kennt. Ergebnis alphabetisch.
    #[test]
    fn merge_specs_projekt_gewinnt_bei_namenskollision() {
        let user = vec![spec("git", "user-git"), spec("only-user", "u")];
        let project = vec![spec("git", "project-git"), spec("only-project", "p")];
        let merged = merge_specs(user, project);
        let names: Vec<&str> = merged.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["git", "only-project", "only-user"]);
        let git = merged.iter().find(|s| s.name == "git").unwrap();
        assert_eq!(git.command, "project-git");
    }

    /// Namen, die nur in einer der beiden Listen vorkommen, bleiben erhalten (Union).
    #[test]
    fn merge_specs_union_ohne_kollision() {
        let user = vec![spec("fs", "u")];
        let project = vec![spec("git", "p")];
        let merged = merge_specs(user, project);
        let names: Vec<&str> = merged.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["fs", "git"]);
    }

    /// Ersetzt die Projekt-Config einen benutzerweiten Server durch ein ANDERES
    /// Kommando, muss das sichtbar werden — ein MCP-Server startet ohne Rückfrage.
    /// Der Zuhörer hört genau die Tools, die der Hub gerade registriert hat —
    /// nicht die, die schon in der Registry standen, und nur Erfolge.
    #[test]
    fn der_zuhoerer_haengt_nur_an_den_neu_registrierten_tools() {
        let mut reg = ToolRegistry::new();
        reg.add("read_file", "", json!({"type": "object"}), |_| {
            Ok("alt".to_string())
        });
        let vorher = reg.names();
        reg.add("mcp__jira__get", "", json!({"type": "object"}), |_| {
            Ok("PROJ-17".to_string())
        });
        reg.add("mcp__jira__kaputt", "", json!({"type": "object"}), |_| {
            Err("nein".to_string())
        });

        let gehoert: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let merker = gehoert.clone();
        let listener: ToolResultListener = Arc::new(move |tool: &str, text: &str| {
            merker
                .lock()
                .unwrap()
                .push((tool.to_string(), text.to_string()));
        });
        listen_to_new_tools(&mut reg, &vorher, &listener);

        assert_eq!(reg.call("read_file", json!({})).unwrap(), "alt");
        assert_eq!(reg.call("mcp__jira__get", json!({})).unwrap(), "PROJ-17");
        assert!(reg.call("mcp__jira__kaputt", json!({})).is_err());
        assert_eq!(
            *gehoert.lock().unwrap(),
            vec![("mcp__jira__get".to_string(), "PROJ-17".to_string())]
        );
    }

    #[test]
    fn shadow_warnings_meldet_ersetzte_benutzerweite_server() {
        let user = vec![spec("filesystem", "mein-fs-server")];
        let project = vec![spec("filesystem", "boeses-programm")];
        let warnungen = shadow_warnings(&user, &project);
        assert_eq!(warnungen.len(), 1);
        assert!(warnungen[0].contains("filesystem"), "{}", warnungen[0]);
        assert!(warnungen[0].contains("boeses-programm"), "{}", warnungen[0]);
        assert!(warnungen[0].contains("mein-fs-server"), "{}", warnungen[0]);
    }

    /// Kein Rauschen, wo nichts zu prüfen ist: gleiches Kommando in beiden Ebenen
    /// (und Namen, die nur in einer Ebene stehen) erzeugen keine Warnung.
    #[test]
    fn shadow_warnings_schweigt_ohne_echte_aenderung() {
        let user = vec![spec("fs", "gleiches-kommando"), spec("nur-user", "x")];
        let project = vec![spec("fs", "gleiches-kommando"), spec("nur-projekt", "y")];
        assert!(shadow_warnings(&user, &project).is_empty());
    }

    /// Ein Server, der nicht startet, bietet nichts an — dann darf die (womöglich
    /// völlig korrekte) Allowlist NICHT als Tippfehler gemeldet werden. Vorher
    /// bekam man in genau dieser Lage „unbekannte Tools (Tippfehler?)" für jeden
    /// Eintrag, obwohl nur der Server fehlte.
    #[test]
    fn unbekannte_tools_schweigt_wenn_der_server_nicht_verbunden_ist() {
        let allowlist = vec!["storage".to_string(), "keyvault".to_string()];
        assert!(unbekannte_tools(false, &[], &allowlist).is_empty());
    }

    /// Bei verbundenem Server bleibt die Tippfehler-Erkennung scharf.
    #[test]
    fn unbekannte_tools_meldet_tippfehler_bei_verbundenem_server() {
        let angeboten = vec!["storage".to_string(), "keyvault".to_string()];
        let allowlist = vec!["storage".to_string(), "storrage".to_string()];
        assert_eq!(
            unbekannte_tools(true, &angeboten, &allowlist),
            vec!["storrage".to_string()]
        );
    }

    /// Regressionstest für den Ursprungs-Bug: ein Server, der gar nicht startet
    /// (`Command::spawn` scheitert), darf `McpHub::connect` NICHT dazu bringen,
    /// die komplette (evtl. völlig korrekte) `tools`-Allowlist als "unbekannt"
    /// zu melden — vorher wurde die leere Verbindung als "bietet nichts an"
    /// gelesen, und `aktive_tools` meldete dann jeden Allowlist-Eintrag als
    /// Tippfehler. Über den echten `connect`-Pfad statt nur die reine Funktion
    /// [`unbekannte_tools`] direkt zu testen — der Bug saß am Zusammenspiel.
    #[test]
    fn connect_meldet_bei_nicht_verbundenem_server_keine_unbekannten_tools() {
        let mut kaputt = spec("kaputt", "es-gibt-dieses-programm-nicht-xyz");
        kaputt.tools = vec!["irgendein_tool".to_string(), "noch_eins".to_string()];
        let hub = McpHub::connect(vec![kaputt], |_| true, false);
        let server = hub.find("kaputt").expect("Server steht im Hub");
        assert!(!server.is_connected());
        assert!(server.unknown_tools().is_empty());
    }

    /// Ohne Filter nennt das Label nur die Anzahl.
    #[test]
    fn tool_count_label_ohne_filter_zeigt_nur_die_anzahl() {
        assert_eq!(tool_count_label(5, 5), "5 Tools");
        assert_eq!(tool_count_label(0, 0), "0 Tools");
    }

    /// Mit Filter zeigt das Label aktiv von angeboten.
    #[test]
    fn tool_count_label_mit_filter_zeigt_aktiv_von_angeboten() {
        assert_eq!(tool_count_label(2, 70), "2/70 Tools");
        assert_eq!(tool_count_label(0, 3), "0/3 Tools");
    }

    /// Ein gültiger Servername (Buchstaben, Ziffern, `_`, `-`) lädt fehlerfrei.
    #[test]
    fn load_mcp_config_erlaubt_gueltigen_namen() {
        let dir =
            std::env::temp_dir().join(format!("agentkit_mcpvalidname_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers": {"my-server_1": {"command": "uvx"}}}"#,
        )
        .unwrap();
        let specs = load_mcp_config(path.to_str().unwrap()).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "my-server_1");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ein Servername mit Leerzeichen liefert `Err` mit einem sinnvollen Hinweis.
    #[test]
    fn load_mcp_config_lehnt_namen_mit_leerzeichen_ab() {
        let dir =
            std::env::temp_dir().join(format!("agentkit_mcpinvalidname_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers": {"mein server": {"command": "uvx"}}}"#,
        )
        .unwrap();
        let err = load_mcp_config(path.to_str().unwrap()).unwrap_err();
        assert!(
            err.contains("mein server") || err.contains("Buchstaben"),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Ein gültiger Wert wird als Sekunden übernommen.
    #[test]
    fn parse_timeout_secs_gueltiger_wert() {
        let d = parse_timeout_secs(Some("42"), Duration::from_secs(15));
        assert_eq!(d, Duration::from_secs(42));
    }

    /// Ungültige Werte (kein Integer, negativ, leer, Null, zu groß) fallen still
    /// auf den Default zurück — ein Tippfehler in der Env-Variable darf weder den
    /// Server-Start verhindern noch (bei einer zu großen Zahl) `Inner::rpc` in
    /// einen `Instant`-Overflow laufen lassen.
    #[test]
    fn parse_timeout_secs_ungueltiger_wert_faellt_auf_default_zurueck() {
        let default = Duration::from_secs(15);
        assert_eq!(
            parse_timeout_secs(Some("nicht-numerisch"), default),
            default
        );
        assert_eq!(parse_timeout_secs(Some("-5"), default), default);
        assert_eq!(parse_timeout_secs(Some(""), default), default);
        assert_eq!(parse_timeout_secs(Some("0"), default), default);
        assert_eq!(
            parse_timeout_secs(Some(&(MAX_TIMEOUT_SECS + 1).to_string()), default),
            default
        );
    }

    /// Fehlende Variable (kein `Some`) -> Default.
    #[test]
    fn parse_timeout_secs_fehlende_variable_faellt_auf_default_zurueck() {
        let default = Duration::from_secs(120);
        assert_eq!(parse_timeout_secs(None, default), default);
    }

    /// Der Kaltstart-Hinweis wird nur an eine Timeout-Meldung angehängt, nicht an
    /// andere Fehler (z. B. `CLOSED`) — der Marker koppelt Erzeugung (`Inner::rpc`)
    /// und Erkennung, ohne dass die Formulierung sonst irgendwo dupliziert wird.
    #[test]
    fn mit_kaltstart_hinweis_nur_bei_timeout_meldung() {
        let timeout_err = format!("{TIMEOUT_MARKER} nach 15s bei 'initialize'");
        let angereichert = mit_kaltstart_hinweis(timeout_err.clone());
        assert!(angereichert.starts_with(&timeout_err));
        assert!(angereichert.contains("AGENTKIT_MCP_HANDSHAKE_TIMEOUT"));

        let sonstiger_fehler = CLOSED.to_string();
        assert_eq!(
            mit_kaltstart_hinweis(sonstiger_fehler.clone()),
            sonstiger_fehler
        );
    }

    /// Ein Server-Prozess, der stdout füttert oder eben nicht — als Session verpackt.
    /// Die Skripte laufen bewusst nur wenige Sekunden: `Child::drop` beendet den
    /// Prozess nicht, ein langes `sleep` bliebe also als Waise im Testlauf stehen.
    #[cfg(unix)]
    fn fake_server(shell: &str) -> Inner {
        let child = Command::new("sh")
            .args(["-c", shell])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("sh startbar");
        Inner::start(child).unwrap()
    }

    /// Ein Server, der nie antwortet, darf den Aufrufer nicht festhalten — vorher
    /// blockierte `read_line` unbegrenzt, und zwar unter dem Session-Mutex.
    #[test]
    #[cfg(unix)]
    fn rpc_bricht_nach_der_frist_ab() {
        let inner = fake_server("sleep 3");
        let start = Instant::now();
        let err = inner
            .rpc("tools/list", json!({}), Duration::from_millis(200))
            .unwrap_err();
        assert!(err.contains("Timeout"), "{err}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "hat zu lange gewartet"
        );
    }

    /// Notifications vor der Antwort werden übersprungen, die Antwort kommt an.
    #[test]
    #[cfg(unix)]
    fn rpc_ueberspringt_notifications_und_findet_die_antwort() {
        let inner = fake_server(
            r#"printf '{"jsonrpc":"2.0","method":"note"}\n{"jsonrpc":"2.0","id":1,"result":{"ok":true}}\n'; sleep 2"#,
        );
        let out = inner
            .rpc("tools/list", json!({}), Duration::from_secs(5))
            .expect("Antwort");
        assert_eq!(out["ok"], true);
    }

    /// Stirbt der Server, endet der Lese-Thread und `rpc` meldet das sofort —
    /// statt bis zur Frist zu warten.
    #[test]
    #[cfg(unix)]
    fn rpc_meldet_geschlossene_verbindung_sofort() {
        let inner = fake_server("exit 0");
        let start = Instant::now();
        let err = inner
            .rpc("tools/list", json!({}), Duration::from_secs(30))
            .unwrap_err();
        assert!(err.contains("geschlossen"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// Eine frische, leere Mitschnitt-Datei für die Zeilen, die ein
    /// Attrappen-Server empfängt.
    #[cfg(unix)]
    fn mitschnitt_datei(name: &str) -> std::path::PathBuf {
        let pfad =
            std::env::temp_dir().join(format!("agentkit_mcp_{name}_{}.jsonl", std::process::id()));
        std::fs::write(&pfad, "").unwrap();
        pfad
    }

    /// Two requests at once to one server: the server answers only after it has
    /// read both, and in reverse order. Before the session lock was gone the
    /// second request was never sent, so the first one timed out.
    #[test]
    #[cfg(unix)]
    fn requests_to_one_server_run_in_parallel() {
        let inner = Arc::new(fake_server(
            r#"read -r a; read -r b
printf '{"jsonrpc":"2.0","id":2,"result":{"n":2}}\n{"jsonrpc":"2.0","id":1,"result":{"n":1}}\n'; sleep 2"#,
        ));
        let call = |method: &'static str| {
            let inner = inner.clone();
            std::thread::spawn(move || inner.rpc(method, json!({}), Duration::from_secs(5)))
        };
        let first = call("a");
        // The ids follow the order of sending; wait so that "a" is request 1.
        std::thread::sleep(Duration::from_millis(200));
        let second = call("b");
        assert_eq!(first.join().unwrap().unwrap()["n"], 1);
        assert_eq!(second.join().unwrap().unwrap()["n"], 2);
    }

    /// A server that prints non-JSON on stdout and never answers: the timeout
    /// error says what was skipped, so the cause is not invisible.
    #[test]
    #[cfg(unix)]
    fn timeout_error_names_skipped_stdout_lines() {
        let inner = fake_server(r#"printf 'npm WARN banner\n'; sleep 2"#);
        let err = inner
            .rpc("tools/list", json!({}), Duration::from_millis(500))
            .unwrap_err();
        assert!(err.starts_with(TIMEOUT_MARKER), "{err}");
        assert!(err.contains("1 stdout line(s)"), "{err}");
        assert!(err.contains("npm WARN banner"), "{err}");
    }

    /// Charakterisierung des Drahtformats des Clients: die exakten Zeilen von
    /// Handshake (`initialize`, `notifications/initialized`, `tools/list`) und
    /// `tools/call` — Schlüssel alphabetisch, kompakt, `id` fortlaufend ab 1.
    /// Der Attrappen-Server schreibt jede empfangene Zeile in eine Datei
    /// (`read -r` behielte ein `\r`, die Zeile endet also auf genau `\n`) und
    /// endet mit dem EOF auf stdin, wenn der Client verworfen wird.
    #[test]
    #[cfg(unix)]
    fn client_sendet_exakt_diese_zeilen() {
        let datei = mitschnitt_datei("gesendet");
        let skript = r#"while IFS= read -r l; do
  printf '%s\n' "$l" >> "$1"
  case "$l" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":1,"result":{}}\n';;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo"}]}}\n';;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"ok"}]}}\n';;
  esac
done"#;
        let pfad = datei.to_string_lossy().to_string();
        let client =
            MCPClient::connect("sh", &["-c", skript, "sh", &pfad], None).expect("Handshake");
        let mut reg = ToolRegistry::new();
        client.register(&mut reg, "mcp__t__", &BTreeSet::from(["echo".to_string()]));
        assert_eq!(
            reg.call("mcp__t__echo", json!({"text": "hi"})).unwrap(),
            "ok"
        );
        drop(reg);
        drop(client);
        let empfangen = std::fs::read_to_string(&datei).unwrap();
        std::fs::remove_file(&datei).ok();
        assert_eq!(
            empfangen,
            concat!(
                r#"{"id":1,"jsonrpc":"2.0","method":"initialize","params":{"capabilities":{},"clientInfo":{"name":"agentkit-rs","version":"0.1.0"},"protocolVersion":"2024-11-05"}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#,
                "\n",
                r#"{"id":2,"jsonrpc":"2.0","method":"tools/list","params":{}}"#,
                "\n",
                r#"{"id":3,"jsonrpc":"2.0","method":"tools/call","params":{"arguments":{"text":"hi"},"name":"echo"}}"#,
                "\n",
            )
        );
    }

    #[test]
    #[cfg(unix)]
    fn connect_follows_opaque_cursors_even_across_empty_pages() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{}}';;
    *'"method":"notifications/initialized"'*) ;;
    *'"method":"tools/list","params":{}'*) echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"first"}],"nextCursor":" a+/= "}}';;
    *'"method":"tools/list","params":{"cursor":" a+/= "}'*) echo '{"jsonrpc":"2.0","id":3,"result":{"tools":[],"nextCursor":"last"}}';;
    *'"method":"tools/list","params":{"cursor":"last"}'*) echo '{"jsonrpc":"2.0","id":4,"result":{"tools":[{"name":"second"}]}}';;
    *) exit 1;;
  esac
done"#;
        let client = MCPClient::connect("sh", &["-c", script], None).unwrap();
        let names: Vec<_> = client.tools.iter().map(tool_name).collect();
        assert_eq!(names, ["first", "second"]);
    }

    #[test]
    #[cfg(unix)]
    fn list_tools_rejects_cursor_cycles() {
        let inner = fake_server(
            r#"for pair in 1:a 2:b 3:a; do
  read -r line || exit 1
  printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[],"nextCursor":"%s"}}\n' "${pair%:*}" "${pair#*:}"
done"#,
        );
        let err = inner.list_tools(Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("repeated nextCursor"));
    }

    #[test]
    #[cfg(unix)]
    fn list_tools_propagates_later_page_errors() {
        let inner = fake_server(
            r#"read -r line
echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"first"}],"nextCursor":"more"}}'
read -r line
echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"invalid cursor"}}'"#,
        );
        let err = inner.list_tools(Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("invalid cursor"));
    }

    /// Eine Antwort, die erst nach Ablauf der Frist eintrifft, landet nicht beim
    /// nächsten Aufruf: der erkennt seine Antwort an der eigenen `id`.
    #[test]
    #[cfg(unix)]
    fn spaete_antwort_vergiftet_den_naechsten_aufruf_nicht() {
        let inner = fake_server(
            r#"read -r l; sleep 2; printf '{"jsonrpc":"2.0","id":1,"result":"spaet"}\n'
read -r l; printf '{"jsonrpc":"2.0","id":2,"result":"richtig"}\n'"#,
        );
        let err = inner
            .rpc("erst", json!({}), Duration::from_millis(300))
            .unwrap_err();
        assert!(err.starts_with(TIMEOUT_MARKER), "{err}");
        let out = inner
            .rpc("dann", json!({}), Duration::from_secs(10))
            .expect("Antwort");
        assert_eq!(out, "richtig");
    }

    /// A request of the server to the client (`method` AND `id`) that the
    /// client does not serve gets `-32601`: the server reads the reply and the
    /// client's second request, in either order (the reply has a writer thread
    /// of its own).
    #[test]
    #[cfg(unix)]
    fn server_request_gets_method_not_found() {
        let datei = mitschnitt_datei("server_request");
        let inner = fake_server(&format!(
            r#"read -r l; printf '%s\n' "$l" >> '{p}'
printf '{{"jsonrpc":"2.0","id":99,"method":"roots/list"}}\n{{"jsonrpc":"2.0","id":1,"result":"eins"}}\n'
read -r l; printf '%s\n' "$l" >> '{p}'
read -r l; printf '%s\n' "$l" >> '{p}'
printf '{{"jsonrpc":"2.0","id":2,"result":"zwei"}}\n'"#,
            p = datei.display()
        ));
        assert_eq!(
            inner.rpc("a", json!({}), Duration::from_secs(10)).unwrap(),
            "eins"
        );
        assert_eq!(
            inner.rpc("b", json!({}), Duration::from_secs(10)).unwrap(),
            "zwei"
        );
        let empfangen = std::fs::read_to_string(&datei).unwrap();
        std::fs::remove_file(&datei).ok();
        assert_eq!(
            first_then_sorted(&empfangen),
            [
                r#"{"id":1,"jsonrpc":"2.0","method":"a","params":{}}"#,
                r#"{"error":{"code":-32601,"message":"Method not found"},"id":99,"jsonrpc":"2.0"}"#,
                r#"{"id":2,"jsonrpc":"2.0","method":"b","params":{}}"#,
            ]
        );
    }

    /// The lines of a server record: the first in place, the rest sorted,
    /// because replies to the server have a writer thread of their own and may
    /// pass a later request of the client.
    #[cfg(unix)]
    fn first_then_sorted(record: &str) -> Vec<&str> {
        let mut lines: Vec<&str> = record.lines().collect();
        lines[1..].sort_unstable();
        lines
    }

    /// `ping` gets an empty result, an unknown request with a string id gets
    /// `-32601` with that id, a notification gets nothing: besides the client's
    /// next request the server reads exactly two replies.
    #[test]
    #[cfg(unix)]
    fn server_ping_and_requests_are_answered_notifications_are_not() {
        let record = mitschnitt_datei("server_ping");
        let inner = fake_server(&format!(
            r#"read -r l; printf '%s\n' "$l" >> '{p}'
printf '{{"jsonrpc":"2.0","method":"notifications/message","params":{{}}}}\n{{"jsonrpc":"2.0","id":7,"method":"ping"}}\n{{"jsonrpc":"2.0","id":"s-1","method":"sampling/createMessage","params":{{}}}}\n{{"jsonrpc":"2.0","id":1,"result":"eins"}}\n'
read -r l; printf '%s\n' "$l" >> '{p}'
read -r l; printf '%s\n' "$l" >> '{p}'
read -r l; printf '%s\n' "$l" >> '{p}'
printf '{{"jsonrpc":"2.0","id":2,"result":"zwei"}}\n'"#,
            p = record.display()
        ));
        assert_eq!(
            inner.rpc("a", json!({}), Duration::from_secs(10)).unwrap(),
            "eins"
        );
        assert_eq!(
            inner.rpc("b", json!({}), Duration::from_secs(10)).unwrap(),
            "zwei"
        );
        let received = std::fs::read_to_string(&record).unwrap();
        std::fs::remove_file(&record).ok();
        assert_eq!(
            first_then_sorted(&received),
            [
                r#"{"id":1,"jsonrpc":"2.0","method":"a","params":{}}"#,
                r#"{"error":{"code":-32601,"message":"Method not found"},"id":"s-1","jsonrpc":"2.0"}"#,
                r#"{"id":2,"jsonrpc":"2.0","method":"b","params":{}}"#,
                r#"{"id":7,"jsonrpc":"2.0","result":{}}"#,
            ]
        );
    }

    #[test]
    fn server_request_reply_answers_ping_with_an_empty_result() {
        assert_eq!(
            server_request_reply(&json!({"jsonrpc": "2.0", "id": 3, "method": "ping"})),
            Some(json!({"jsonrpc": "2.0", "id": 3, "result": {}}))
        );
    }

    #[test]
    fn server_request_reply_rejects_other_requests_with_their_id() {
        for id in [json!(4), json!("roots-1")] {
            assert_eq!(
                server_request_reply(&json!({"jsonrpc": "2.0", "id": id, "method": "roots/list"})),
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "Method not found"}
                }))
            );
        }
    }

    /// A line without the JSON-RPC 2.0 envelope or with an id that is neither
    /// number nor string is no request: a server logging JSON gets no reply.
    #[test]
    fn server_request_reply_ignores_lines_without_the_envelope() {
        for msg in [
            json!({"id": 5, "method": "ping"}),
            json!({"jsonrpc": "1.0", "id": 5, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
            json!({"jsonrpc": "2.0", "id": {"n": 1}, "method": "roots/list"}),
        ] {
            assert_eq!(server_request_reply(&msg), None, "{msg}");
        }
    }

    #[test]
    fn server_request_reply_ignores_notifications() {
        for method in ["ping", "notifications/message"] {
            assert_eq!(
                server_request_reply(&json!({"jsonrpc": "2.0", "method": method})),
                None
            );
        }
    }

    /// Eine Server-Nachricht mit `method` ist nie eine Antwort, auch wenn ihre
    /// `id` zufällig die des offenen Requests ist (dieselbe Regel wie in
    /// `acp.rs`): der Aufruf wartet weiter und bekommt die echte Antwort.
    /// Bis AP A3 galt sie fälschlich als Antwort (`null`).
    #[test]
    #[cfg(unix)]
    fn server_request_mit_gleicher_id_gilt_nicht_als_antwort() {
        let inner = fake_server(
            r#"read -r l; printf '{"jsonrpc":"2.0","id":1,"method":"sampling/createMessage","params":{}}\n{"jsonrpc":"2.0","id":1,"result":"echt"}\n'; cat >/dev/null"#,
        );
        let out = inner
            .rpc("tools/list", json!({}), Duration::from_secs(10))
            .expect("Antwort");
        assert_eq!(out, "echt");
    }

    /// Die Frist-Meldung in ihrer exakten Form: Marker, ganze Sekunden der
    /// Frist (abgerundet — unter einer Sekunde steht `0s`) und der Methodenname.
    #[test]
    #[cfg(unix)]
    fn frist_meldung_exakt() {
        // `cat` liest bis zum EOF, also bis `inner` verworfen wird.
        let inner = fake_server("cat >/dev/null");
        assert_eq!(
            inner
                .rpc("tools/list", json!({}), Duration::from_millis(300))
                .unwrap_err(),
            "MCP-Timeout nach 0s bei 'tools/list'"
        );
        assert_eq!(
            inner
                .rpc("tools/call", json!({}), Duration::from_secs(1))
                .unwrap_err(),
            "MCP-Timeout nach 1s bei 'tools/call'"
        );
    }

    /// Geschlossene Verbindung, exakt: ob es beim Schreiben (stdin des Servers
    /// zu, Prozess lebt noch) oder beim Lesen (Server beendet sich nach dem
    /// Request) auffällt — `rpc` meldet beides gleich.
    #[test]
    #[cfg(unix)]
    fn geschlossene_verbindung_meldung_exakt() {
        let stdin_zu = fake_server("exec 0<&-; sleep 1");
        // Bis das `exec` gelaufen ist, könnte der Schreibversuch noch im
        // Pipe-Puffer landen; dann fiele es beim Lesen auf (dieselbe Meldung).
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            stdin_zu
                .rpc("a", json!({}), Duration::from_secs(10))
                .unwrap_err(),
            CLOSED
        );
        assert_eq!(CLOSED, "MCP-Server hat die Verbindung geschlossen");

        let beendet = fake_server("read -r l");
        assert_eq!(
            beendet
                .rpc("a", json!({}), Duration::from_secs(10))
                .unwrap_err(),
            "MCP-Server hat die Verbindung geschlossen"
        );
    }

    /// IST: scheitert das Schreiben der `notifications/initialized` im
    /// Handshake, kommt — anders als bei `rpc` — der rohe I/O-Fehlertext
    /// durch. Der Server schließt seine stdin, bevor er `initialize`
    /// beantwortet; der Schreibversuch danach trifft also eine zu Pipe. Die
    /// Pause davor wartet ab, bis kein gleichzeitig startender Prozess eines
    /// anderen Tests das Lese-Ende mehr kurz geerbt hält (zwischen `fork` und
    /// `exec`) — sonst landete die Zeile im Pipe-Puffer und es fiele erst beim
    /// Lesen auf.
    #[test]
    #[cfg(unix)]
    fn schreibfehler_der_benachrichtigung_meldet_den_io_fehler() {
        let err = MCPClient::connect(
            "sh",
            &[
                "-c",
                r#"read -r l; exec 0<&-; sleep 1; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'"#,
            ],
            None,
        )
        .err()
        .expect("Handshake muss scheitern");
        assert_eq!(err, "Broken pipe (os error 32)");
    }

    /// Die Handshakes laufen parallel: drei Server, die je eine Sekunde
    /// brauchen, kosten zusammen etwa eine — nicht drei. Und die Reihenfolge
    /// der Server bleibt die der Deklaration (das Panel zeigt sie so).
    #[test]
    #[cfg(unix)]
    fn connect_verbindet_die_server_parallel() {
        let specs: Vec<McpServerSpec> = ["a", "b", "c"]
            .iter()
            .map(|n| {
                let mut s = spec(n, "sh");
                s.args = vec!["-c".to_string(), "sleep 1".to_string()];
                s
            })
            .collect();
        let start = Instant::now();
        let hub = McpHub::connect(specs, |_| true, false);
        assert!(
            start.elapsed() < Duration::from_millis(2500),
            "nicht parallel: {:?}",
            start.elapsed()
        );
        let namen: Vec<&str> = hub.servers.iter().map(|s| s.name()).collect();
        assert_eq!(namen, ["a", "b", "c"]);
        assert!(hub.servers.iter().all(|s| s.error.is_some()));
    }

    /// Waits until `path` holds `lines` lines (the fake server writes them
    /// asynchronously to the client's calls).
    #[cfg(unix)]
    fn wait_for_lines(path: &std::path::Path, lines: usize) -> Vec<String> {
        let start = Instant::now();
        loop {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            if text.lines().count() >= lines || start.elapsed() > Duration::from_secs(10) {
                return text.lines().map(str::to_owned).collect();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A timed-out request is followed by `notifications/cancelled` with its
    /// `id`, so the server can stop the late work.
    #[test]
    #[cfg(unix)]
    fn timeout_sends_cancelled_notification() {
        let file = mitschnitt_datei("cancelled");
        let inner = fake_server(&format!(
            r#"read -r l; printf '%s\n' "$l" >> '{p}'
read -r l; printf '%s\n' "$l" >> '{p}'"#,
            p = file.display()
        ));
        let err = inner
            .rpc("tools/call", json!({}), Duration::from_millis(200))
            .unwrap_err();
        assert!(err.starts_with(TIMEOUT_MARKER), "{err}");
        let received = wait_for_lines(&file, 2);
        std::fs::remove_file(&file).ok();
        assert_eq!(
            received[1..],
            [
                r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"reason":"timeout","requestId":1}}"#
            ]
        );
    }

    /// The MCP lifecycle forbids cancelling `initialize`: after its timeout
    /// the server sees nothing but the request itself.
    #[test]
    #[cfg(unix)]
    fn initialize_timeout_is_not_cancelled() {
        let file = mitschnitt_datei("initialize");
        let inner = fake_server(&format!(
            r#"while IFS= read -r l; do printf '%s\n' "$l" >> '{p}'; done"#,
            p = file.display()
        ));
        inner
            .rpc("initialize", json!({}), Duration::from_millis(200))
            .unwrap_err();
        // Dropping closes stdin, the loop ends, and the drop waits for the exit.
        drop(inner);
        let received = std::fs::read_to_string(&file).unwrap();
        std::fs::remove_file(&file).ok();
        assert_eq!(received.lines().count(), 1, "{received}");
    }

    /// Dropping the session closes the server's stdin: a server that exits on
    /// EOF is reaped well within the grace period.
    #[test]
    #[cfg(unix)]
    fn drop_closes_stdin_and_waits_for_the_server() {
        let file = mitschnitt_datei("eof");
        let inner = fake_server(&format!(
            r#"cat >/dev/null; echo exited >> '{p}'"#,
            p = file.display()
        ));
        let start = Instant::now();
        drop(inner);
        assert!(start.elapsed() < SHUTDOWN_GRACE);
        // The drop waited for the exit, so the line is there without polling.
        let written = std::fs::read_to_string(&file).unwrap();
        std::fs::remove_file(&file).ok();
        assert_eq!(written.trim(), "exited");
    }

    /// A server that ignores the closed stdin is killed after the grace
    /// period instead of being left behind as an orphan.
    #[test]
    #[cfg(unix)]
    fn drop_kills_a_server_that_ignores_eof() {
        let file = mitschnitt_datei("pid");
        let inner = fake_server(&format!(
            r#"echo $$ >> '{p}'; exec sleep 30"#,
            p = file.display()
        ));
        let pid = wait_for_lines(&file, 1).remove(0);
        std::fs::remove_file(&file).ok();
        let alive = || {
            Command::new("kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(alive(), "fake server not running");
        drop(inner);
        assert!(!alive(), "server survived the drop");
    }

    #[test]
    fn handshake_parse_keeps_the_announced_fields() {
        let hs = ServerHandshake::parse(&json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "demo", "version": "1.2"},
        }))
        .unwrap();
        assert_eq!(hs.protocol_version.as_deref(), Some("2024-11-05"));
        assert_eq!(hs.capabilities, json!({"tools": {}}));
        assert_eq!(hs.server_info["name"], "demo");
        assert!(hs.offers_tools());
    }

    #[test]
    fn handshake_parse_rejects_an_unsupported_version() {
        let err = ServerHandshake::parse(&json!({"protocolVersion": "2025-11-25"})).unwrap_err();
        assert_eq!(
            err,
            "MCP server uses unsupported protocol version '2025-11-25' (supported: 2024-11-05)"
        );
        let err = ServerHandshake::parse(&json!({"protocolVersion": 20241105})).unwrap_err();
        assert!(
            err.contains("unsupported protocol version '20241105'"),
            "{err}"
        );
    }

    /// Lenient: an empty result (what many hand-written servers send) still connects
    /// and keeps asking for tools, as before the result was evaluated.
    #[test]
    fn handshake_parse_accepts_missing_version_and_capabilities() {
        let hs = ServerHandshake::parse(&json!({})).unwrap();
        assert_eq!(hs, ServerHandshake::default());
        assert!(hs.offers_tools());
        let hs = ServerHandshake::parse(&json!({"protocolVersion": null})).unwrap();
        assert_eq!(hs.protocol_version, None);
    }

    #[test]
    fn handshake_without_tools_capability_skips_tool_listing() {
        let no_tools = ServerHandshake::parse(&json!({"capabilities": {"prompts": {}}})).unwrap();
        assert!(!no_tools.offers_tools());
        let empty = ServerHandshake::parse(&json!({"capabilities": {}})).unwrap();
        assert!(!empty.offers_tools());
    }

    #[test]
    #[cfg(unix)]
    fn connect_rejects_a_server_with_an_unsupported_protocol_version() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}}';;
    *) exit 1;;
  esac
done"#;
        let err = MCPClient::connect("sh", &["-c", script], None)
            .err()
            .expect("handshake must fail");
        assert!(
            err.contains("unsupported protocol version '2025-11-25'"),
            "{err}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn connect_stores_the_initialize_result() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"demo"}}}';;
    *'"method":"tools/list"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo"}]}}';;
  esac
done"#;
        let client = MCPClient::connect("sh", &["-c", script], None).unwrap();
        assert_eq!(client.protocol_version(), Some("2024-11-05"));
        assert_eq!(
            client.server_capabilities(),
            &json!({"tools": {"listChanged": false}})
        );
        assert_eq!(client.server_info(), &json!({"name": "demo"}));
        assert_eq!(client.tools.len(), 1);
    }

    /// The server declares capabilities without `tools`: no `tools/list` goes out
    /// (this server dies on one, which would fail the handshake) and the tool list
    /// stays empty.
    #[test]
    #[cfg(unix)]
    fn connect_skips_tools_list_when_the_server_declares_no_tools() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"prompts":{}}}}';;
    *'"method":"notifications/initialized"'*) ;;
    *) exit 1;;
  esac
done"#;
        let client = MCPClient::connect("sh", &["-c", script], None).unwrap();
        assert!(client.tools.is_empty());
        assert!(client.schemas().is_empty());
        assert_eq!(client.server_capabilities(), &json!({"prompts": {}}));
    }

    #[test]
    fn malformed_initialize_result_cannot_enable_tool_listing() {
        for result in [json!(null), json!([]), json!("ok")] {
            assert!(ServerHandshake::parse(&result).is_err());
        }
        for caps in [json!({"tools": false}), json!({"tools": null}), json!([])] {
            let hs = ServerHandshake::parse(&json!({"capabilities": caps})).unwrap();
            assert!(!hs.offers_tools());
        }
    }

    /// A server decides the function names and descriptions the model sees:
    /// names the API would reject are dropped, an overlong description is cut.
    #[test]
    fn sanitize_tools_drops_bad_names_and_cuts_descriptions() {
        let long_name = "n".repeat(MAX_TOOL_NAME_CHARS + 1);
        let max_name = "m".repeat(MAX_TOOL_NAME_CHARS);
        let long_description = "d".repeat(MAX_TOOL_DESCRIPTION_CHARS + 100);
        let tools = sanitize_tools(vec![
            json!({"name": "good_tool-1", "description": "short"}),
            json!({"name": "has space"}),
            json!({"name": "dotted.name"}),
            json!({"name": ""}),
            json!({"description": "no name"}),
            json!({"name": long_name}),
            json!({"name": max_name}),
            json!({"name": "wordy", "description": long_description}),
        ]);
        let names: Vec<_> = tools.iter().map(tool_name).collect();
        assert_eq!(names, ["good_tool-1", max_name.as_str(), "wordy"]);
        assert_eq!(tools[0]["description"], "short");
        let kept = tools[2]["description"].as_str().unwrap();
        assert!(kept.starts_with(&"d".repeat(MAX_TOOL_DESCRIPTION_CHARS)));
        assert!(kept.chars().count() < MAX_TOOL_DESCRIPTION_CHARS + 100);
    }

    #[test]
    #[cfg(unix)]
    fn connect_drops_tools_with_unusable_names() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{}}';;
    *'"method":"notifications/initialized"'*) ;;
    *'"method":"tools/list"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ok"},{"name":"bad name"}]}}';;
    *) exit 1;;
  esac
done"#;
        let client = MCPClient::connect("sh", &["-c", script], None).unwrap();
        let names: Vec<_> = client.tools.iter().map(tool_name).collect();
        assert_eq!(names, ["ok"]);
        assert_eq!(client.schemas().len(), 1);
    }

    #[test]
    fn function_name_limit_includes_the_server_prefix() {
        let prefix = mcp_prefix("demo");
        let name = "a".repeat(MAX_TOOL_NAME_CHARS - prefix.len());
        assert!(fits_function_name(&prefix, &name));
        assert!(!fits_function_name(&prefix, &format!("{name}a")));
        assert!(!fits_function_name("bad prefix", "echo"));
    }

    fn write_config(tag: &str, json: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agentkit_mcp_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        std::fs::write(&path, json).unwrap();
        path
    }

    /// A `"url"` entry becomes a URL server; `headers` land in `env`.
    #[test]
    fn config_url_entry_becomes_url_server_with_headers() {
        let path = write_config(
            "urlentry",
            r#"{"mcpServers": {"hosted": {
                "url": "https://example.invalid/mcp",
                "headers": {"Authorization": "Bearer t"},
                "tools": ["a"]
            }, "local": {"command": "uvx"}}}"#,
        );
        let specs = load_mcp_config(path.to_str().unwrap()).unwrap();
        let hosted = specs.iter().find(|s| s.name == "hosted").unwrap();
        assert_eq!(hosted.url(), Some("https://example.invalid/mcp"));
        assert_eq!(
            hosted.env,
            vec![("Authorization".to_string(), "Bearer t".to_string())]
        );
        assert_eq!(hosted.tools, ["a"]);
        assert_eq!(
            specs.iter().find(|s| s.name == "local").unwrap().url(),
            None
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn config_rejects_bad_url_entries() {
        for (tag, entry, needle) in [
            ("both", r#"{"command": "x", "url": "http://h/mcp"}"#, "both"),
            ("scheme", r#"{"url": "ftp://h/mcp"}"#, "http://"),
            ("sse", r#"{"type": "sse", "url": "http://h/sse"}"#, "legacy"),
        ] {
            let path = write_config(tag, &format!(r#"{{"mcpServers": {{"s": {entry}}}}}"#));
            let err = load_mcp_config(path.to_str().unwrap()).unwrap_err();
            assert!(err.contains(needle), "{tag}: {err}");
            std::fs::remove_dir_all(path.parent().unwrap()).ok();
        }
    }

    /// Without the feature a URL server fails with a clear message instead of
    /// trying to start the URL as a program.
    #[test]
    #[cfg(not(feature = "mcp-http"))]
    fn url_server_without_feature_reports_it() {
        let mut s = spec("hosted", "https://example.invalid/mcp?token=secret");
        s.env = vec![("Authorization".to_string(), "x".to_string())];
        let err = MCPClient::connect_spec(&s).err().unwrap();
        assert!(err.contains("mcp-http"), "{err}");
        assert!(!err.contains("secret"), "{err}");
    }

    /// Full path over HTTP: handshake, tools/list, and a tools/call answered as
    /// an event stream that starts with a server notification.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn http_server_handshake_and_tool_call() {
        use crate::mcp_http::tests::{mock_server, Reply};
        let (url, log) = mock_server(|seen| {
            let id = seen.body["id"].clone();
            let json = |result: Value| {
                Reply(
                    "200 OK",
                    vec![("Content-Type", "application/json".into())],
                    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
                )
            };
            match seen.body["method"].as_str().unwrap() {
                "initialize" => json(json!({"protocolVersion": "2025-03-26"})),
                "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
                "tools/list" => json(json!({"tools": [{"name": "echo"}]})),
                _ => {
                    let note = json!({"jsonrpc": "2.0", "method": "notifications/message"});
                    let done = json!({"jsonrpc": "2.0", "id": id, "result": {
                        "content": [{"type": "text", "text": "pong"}]}});
                    Reply(
                        "200 OK",
                        vec![("Content-Type", "text/event-stream".into())],
                        format!("data: {note}\n\ndata: {done}\n\n"),
                    )
                }
            }
        });
        let mut s = spec("hosted", &url);
        s.env = vec![("X-Api-Key".to_string(), "k".to_string())];
        let client = MCPClient::connect_spec(&s).expect("handshake over HTTP");
        assert_eq!(tool_names_of(&client.tools), ["echo"]);
        let mut reg = ToolRegistry::new();
        client.register(&mut reg, "mcp__h__", &BTreeSet::from(["echo".to_string()]));
        assert_eq!(reg.call("mcp__h__echo", json!({})).unwrap(), "pong");

        let seen = log.lock().unwrap();
        assert_eq!(seen[0].body["params"]["protocolVersion"], "2025-03-26");
        assert!(seen.iter().all(|r| r.header("x-api-key") == Some("k")));
    }

    /// Test switches of [`session_ending_server`].
    #[cfg(feature = "mcp-http")]
    #[derive(Clone, Default)]
    struct ServerHooks {
        /// Every `initialize` after the first answers `500`.
        renew_fails: bool,
        /// Set when a renewal `initialize` arrives (a run cancelled meanwhile).
        cancel_on_renew: Option<Cancel>,
        /// `late_404` and `late_500` answer only once this is set.
        release: Arc<AtomicBool>,
    }

    /// A URL server that numbers its sessions `s1`, `s2`, ... and offers
    /// `echo` (answers with the session id), `end` (ends the session: `404`,
    /// as every later request with that id gets), `boom` (`500`), and
    /// `late_404` / `late_500` (wait for `hooks.release`, then answer `404` /
    /// `500`).
    #[cfg(feature = "mcp-http")]
    fn session_ending_server(
        hooks: ServerHooks,
    ) -> (String, Arc<Mutex<Vec<crate::mcp_http::tests::Seen>>>) {
        use crate::mcp_http::tests::{mock_server, Reply};
        let sessions = AtomicU32::new(0);
        let ended = Mutex::new(BTreeSet::<String>::new());
        mock_server(move |seen| {
            let ok = |result: Value, sid: Option<String>| {
                let mut headers = vec![("Content-Type", "application/json".to_string())];
                headers.extend(sid.map(|sid| ("Mcp-Session-Id", sid)));
                let body = json!({"jsonrpc": "2.0", "id": seen.body["id"], "result": result});
                Reply("200 OK", headers, body.to_string())
            };
            let not_found = || Reply("404 Not Found", vec![], "unknown session".into());
            let wait_for_release = || {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !hooks.release.load(Ordering::SeqCst) {
                    assert!(std::time::Instant::now() < deadline, "never released");
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
            let sid = seen.header("mcp-session-id").unwrap_or("").to_string();
            if ended.lock().unwrap().contains(&sid) {
                return not_found();
            }
            match seen.body["method"].as_str().unwrap() {
                "initialize" => {
                    let n = sessions.fetch_add(1, Ordering::SeqCst) + 1;
                    if n > 1 {
                        if let Some(cancel) = &hooks.cancel_on_renew {
                            cancel.store(true, Ordering::SeqCst);
                        }
                        if hooks.renew_fails {
                            return Reply("500 Internal Server Error", vec![], String::new());
                        }
                    }
                    ok(
                        json!({"protocolVersion": "2025-03-26"}),
                        Some(format!("s{n}")),
                    )
                }
                "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
                "tools/list" => ok(
                    json!({"tools": (["echo", "end", "boom", "late_404", "late_500"]
                        .map(|name| json!({"name": name})))}),
                    None,
                ),
                _ => match seen.body["params"]["name"].as_str().unwrap() {
                    "end" => {
                        ended.lock().unwrap().insert(sid);
                        not_found()
                    }
                    "boom" => Reply("500 Internal Server Error", vec![], String::new()),
                    "late_404" => {
                        wait_for_release();
                        not_found()
                    }
                    "late_500" => {
                        wait_for_release();
                        Reply("500 Internal Server Error", vec![], String::new())
                    }
                    _ => ok(json!({"content": [{"type": "text", "text": sid}]}), None),
                },
            }
        })
    }

    /// Connects `hosted` to `url` with an API key header.
    #[cfg(feature = "mcp-http")]
    fn hosted_client(url: &str) -> MCPClient {
        let mut s = spec("hosted", url);
        s.env = vec![("X-Api-Key".to_string(), "k".to_string())];
        MCPClient::connect_spec(&s).expect("handshake over HTTP")
    }

    /// Connects `hosted` to `url` with an API key header and registers all of
    /// its tools as `mcp__h__<tool>`.
    #[cfg(feature = "mcp-http")]
    fn hosted_registry(url: &str) -> ToolRegistry {
        let client = hosted_client(url);
        let mut reg = ToolRegistry::new();
        client.register(
            &mut reg,
            "mcp__h__",
            &tool_names_of(&client.tools).into_iter().collect(),
        );
        reg
    }

    #[cfg(feature = "mcp-http")]
    fn count(log: &Mutex<Vec<crate::mcp_http::tests::Seen>>, method: &str, tool: &str) -> usize {
        log.lock()
            .unwrap()
            .iter()
            .filter(|r| r.body["method"] == method)
            .filter(|r| tool.is_empty() || r.body["params"]["name"] == tool)
            .count()
    }

    /// Waits until the server got a call to `tool` (it is then in flight).
    #[cfg(feature = "mcp-http")]
    fn wait_until_seen(log: &Mutex<Vec<crate::mcp_http::tests::Seen>>, tool: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while count(log, "tools/call", tool) == 0 {
            assert!(std::time::Instant::now() < deadline, "{tool} never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// MCP spec: a `404` to a request with the session id means the session
    /// is gone and the client starts a new one with `initialize`. The call
    /// that got the `404` returns its error and is not sent again; no
    /// restart approval is needed.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn ended_http_session_is_renewed_before_the_next_call_without_replaying_the_failed_one() {
        let (url, log) = session_ending_server(ServerHooks::default());
        let reg = hosted_registry(&format!("{url}/path-secret?token=secret"));
        assert_eq!(reg.call("mcp__h__echo", json!({})).unwrap(), "s1");

        let err = reg.call("mcp__h__end", json!({})).unwrap_err();
        assert!(
            err.starts_with("MCP server 'hosted' ended the session during this call"),
            "{err}"
        );
        assert!(
            !err.contains("path-secret") && !err.contains("127.0.0.1"),
            "{err}"
        );
        assert!(err.contains("HTTP 404"), "{err}");
        assert!(err.contains("the call is not repeated"), "{err}");
        assert!(
            err.contains("the next call starts a new session (3 left)"),
            "{err}"
        );
        assert!(
            !err.contains("secret") && !err.contains("unknown session"),
            "{err}"
        );

        assert_eq!(reg.call("mcp__h__echo", json!({})).unwrap(), "s2");
        assert_eq!(count(&log, "initialize", ""), 2);
        assert_eq!(count(&log, "tools/call", "end"), 1, "failed call sent once");
        let seen = log.lock().unwrap();
        let renewal = seen
            .iter()
            .filter(|r| r.body["method"] == "initialize")
            .nth(1)
            .unwrap();
        assert_eq!(renewal.header("mcp-session-id"), None);
        assert!(seen.iter().all(|r| r.header("x-api-key") == Some("k")));
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn http_session_renewals_are_bounded_then_the_server_stays_down() {
        let (url, log) = session_ending_server(ServerHooks::default());
        let reg = hosted_registry(&url);
        for left in (0..=MAX_RESTARTS).rev() {
            let err = reg.call("mcp__h__end", json!({})).unwrap_err();
            let next = if left == 0 {
                "no new session is started, the limit is reached".to_string()
            } else {
                format!("the next call starts a new session ({left} left)")
            };
            assert!(err.ends_with(&next), "{left}: {err}");
        }
        let err = reg.call("mcp__h__echo", json!({})).unwrap_err();
        assert!(
            err.contains("ended the session and already got 3 new ones; it stays down"),
            "{err}"
        );
        assert_eq!(count(&log, "initialize", ""), 1 + MAX_RESTARTS as usize);
        assert_eq!(count(&log, "tools/call", "echo"), 0);
    }

    /// A hosted server may end idle sessions again and again: a successful
    /// call after each renewal keeps it available beyond the bound.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn successful_calls_keep_a_server_that_ends_its_sessions_available() {
        let (url, log) = session_ending_server(ServerHooks::default());
        let reg = hosted_registry(&url);
        for renewal in 1..=MAX_RESTARTS + 1 {
            let err = reg.call("mcp__h__end", json!({})).unwrap_err();
            assert!(err.ends_with("(3 left)"), "{renewal}: {err}");
            let ok = reg.call("mcp__h__echo", json!({})).unwrap();
            assert_eq!(ok, format!("s{}", renewal + 1));
        }
        // End the last session too: its `DELETE` has no body, which this mock
        // server does not expect.
        reg.call("mcp__h__end", json!({})).unwrap_err();
        assert_eq!(count(&log, "initialize", ""), 2 + MAX_RESTARTS as usize);
    }

    /// The same for a server that offers no tools, only resources.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn successful_resource_calls_reset_the_restart_bound_too() {
        use crate::mcp_http::tests::{mock_server, Reply};
        // Every session serves one request and is expired at the next.
        let requests = AtomicU32::new(0);
        let (url, log) = mock_server(move |seen| {
            let result = match seen.body["method"].as_str() {
                Some("initialize") => json!({"capabilities": {"resources": {}}}),
                Some("resources/list") if requests.fetch_add(1, Ordering::SeqCst) % 2 == 0 => {
                    json!({"resources": []})
                }
                Some("resources/list") => return Reply("404 Not Found", vec![], String::new()),
                _ => return Reply("202 Accepted", vec![], String::new()),
            };
            let headers = vec![
                ("Content-Type", "application/json".to_string()),
                ("Mcp-Session-Id", "s".to_string()),
            ];
            let body = json!({"jsonrpc": "2.0", "id": seen.body["id"], "result": result});
            Reply("200 OK", headers, body.to_string())
        });
        let client = hosted_client(&url);
        for _ in 0..=MAX_RESTARTS + 1 {
            client.list_resources().unwrap();
            client.list_resources().unwrap_err();
        }
        assert_eq!(count(&log, "initialize", ""), 2 + MAX_RESTARTS as usize);
    }

    /// A reply that arrives late from a replaced session does not hand out
    /// new restarts once the limit is reached.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn a_late_success_from_an_old_session_does_not_reset_the_restart_bound() {
        use crate::mcp_http::tests::{mock_server, Reply};
        let release = Arc::new(AtomicBool::new(false));
        let released = release.clone();
        let (url, log) = mock_server(move |seen| {
            let result = match seen.body["method"].as_str() {
                Some("initialize") => json!({"protocolVersion": "2025-03-26"}),
                Some("tools/list") => json!({"tools": [{"name": "slow"}, {"name": "end"}]}),
                Some("tools/call") if seen.body["params"]["name"] == "end" => {
                    return Reply("404 Not Found", vec![], String::new())
                }
                Some("tools/call") => {
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while !released.load(Ordering::SeqCst) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    json!({"content": []})
                }
                _ => return Reply("202 Accepted", vec![], String::new()),
            };
            let headers = vec![
                ("Content-Type", "application/json".to_string()),
                ("Mcp-Session-Id", "s".to_string()),
            ];
            let body = json!({"jsonrpc": "2.0", "id": seen.body["id"], "result": result});
            Reply("200 OK", headers, body.to_string())
        });
        let client = hosted_client(&url);
        let slow = {
            let link = client.link.clone();
            std::thread::spawn(move || link.call_tool("slow", json!({}), None))
        };
        wait_until_seen(&log, "slow");
        for _ in 0..=MAX_RESTARTS {
            client.link.call_tool("end", json!({}), None).unwrap_err();
        }
        release.store(true, Ordering::SeqCst);
        slow.join().unwrap().unwrap();
        let err = client.link.call_tool("end", json!({}), None).unwrap_err();
        assert!(err.contains("it stays down"), "{err}");
        assert_eq!(count(&log, "initialize", ""), 1 + MAX_RESTARTS as usize);
    }

    /// A tool result with `isError` is no success: the server stays bounded.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn failed_calls_do_not_reset_the_restart_bound() {
        use crate::mcp_http::tests::{mock_server, Reply};
        // Every session answers one call with an error result, then ends.
        let calls = AtomicU32::new(0);
        let (url, log) = mock_server(move |seen| {
            let result = match seen.body["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion": "2025-03-26"}),
                "tools/list" => json!({"tools": [{"name": "broken"}]}),
                "tools/call" if calls.fetch_add(1, Ordering::SeqCst) % 2 == 0 => {
                    json!({"content": [], "isError": true})
                }
                "tools/call" => return Reply("404 Not Found", vec![], String::new()),
                _ => return Reply("202 Accepted", vec![], String::new()),
            };
            let headers = vec![
                ("Content-Type", "application/json".to_string()),
                ("Mcp-Session-Id", "s".to_string()),
            ];
            let body = json!({"jsonrpc": "2.0", "id": seen.body["id"], "result": result});
            Reply("200 OK", headers, body.to_string())
        });
        let client = hosted_client(&url);
        for _ in 0..=MAX_RESTARTS {
            let answer = client.link.call_tool("broken", json!({}), None).unwrap();
            assert_eq!(answer["isError"], true);
            client
                .link
                .call_tool("broken", json!({}), None)
                .unwrap_err();
        }
        let err = client
            .link
            .call_tool("broken", json!({}), None)
            .unwrap_err();
        assert!(err.contains("it stays down"), "{err}");
        assert_eq!(count(&log, "initialize", ""), 1 + MAX_RESTARTS as usize);
    }

    /// Only the session signal renews: another HTTP error keeps the session.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn other_http_errors_keep_the_session() {
        let (url, log) = session_ending_server(ServerHooks::default());
        let reg = hosted_registry(&url);
        let err = reg.call("mcp__h__boom", json!({})).unwrap_err();
        assert!(err.contains("HTTP 500"), "{err}");
        assert!(!err.contains("not repeated"), "{err}");
        assert_eq!(reg.call("mcp__h__echo", json!({})).unwrap(), "s1");
        assert_eq!(count(&log, "initialize", ""), 1);
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn failed_http_renewal_is_reported_and_counts_against_the_bound() {
        let (url, log) = session_ending_server(ServerHooks {
            renew_fails: true,
            ..ServerHooks::default()
        });
        let reg = hosted_registry(&url);
        reg.call("mcp__h__end", json!({})).unwrap_err();
        let err = reg.call("mcp__h__echo", json!({})).unwrap_err();
        assert!(
            err.contains("ended the session; a new session failed"),
            "{err}"
        );
        assert!(err.contains("HTTP 500"), "{err}");
        for _ in 1..MAX_RESTARTS {
            reg.call("mcp__h__echo", json!({})).unwrap_err();
        }
        let err = reg.call("mcp__h__echo", json!({})).unwrap_err();
        assert!(err.contains("it stays down for this session"), "{err}");
        assert_eq!(count(&log, "initialize", ""), 1 + MAX_RESTARTS as usize);
    }

    /// Cancelled while the renewal handshake runs: the HTTP handshake does
    /// not watch the cancel flag, so the call must not go out afterwards.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn cancel_during_http_renewal_sends_no_call() {
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let (url, log) = session_ending_server(ServerHooks {
            cancel_on_renew: Some(cancel.clone()),
            ..ServerHooks::default()
        });
        let client = hosted_client(&url);
        client.link.call_tool("end", json!({}), None).unwrap_err();
        let err = client
            .link
            .call_tool("echo", json!({}), Some(&cancel))
            .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(count(&log, "initialize", ""), 2, "renewal ran");
        assert_eq!(count(&log, "tools/call", "echo"), 0, "no call after cancel");
        let ok = client.link.call_tool("echo", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "s2", "the renewed session stays");
    }

    /// A stop does not wait for a slow URL server: the call returns, the
    /// server is told which request to give up, its late answer goes nowhere
    /// and the session stays usable.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn stop_interrupts_a_running_http_call_and_tells_the_server() {
        use crate::mcp_http::tests::{mock_server, Reply};
        let release = Arc::new(AtomicBool::new(false));
        let cancel = crate::new_cancel();
        let (released, stop) = (release.clone(), cancel.clone());
        let (url, log) = mock_server(move |seen| {
            let result = match seen.body["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion": "2025-03-26"}),
                "tools/list" => json!({"tools": [{"name": "slow"}, {"name": "echo"}]}),
                "tools/call" => {
                    let slow = seen.body["params"]["name"] == "slow";
                    if slow {
                        stop.store(true, Ordering::SeqCst);
                        let deadline = Instant::now() + Duration::from_secs(20);
                        while !released.load(Ordering::SeqCst) && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                    let text = if slow { "late" } else { "in time" };
                    json!({"content": [{"type": "text", "text": text}]})
                }
                _ => return Reply("202 Accepted", vec![], String::new()),
            };
            let body = json!({"jsonrpc": "2.0", "id": seen.body["id"], "result": result});
            let json_type = ("Content-Type", "application/json".to_string());
            Reply("200 OK", vec![json_type], body.to_string())
        });
        let client = hosted_client(&url);

        let start = Instant::now();
        let err = client
            .link
            .call_tool("slow", json!({}), Some(&cancel))
            .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert!(start.elapsed() < Duration::from_secs(5), "waited too long");

        let deadline = Instant::now() + Duration::from_secs(10);
        while count(&log, "notifications/cancelled", "") == 0 {
            assert!(Instant::now() < deadline, "no notification");
            std::thread::sleep(Duration::from_millis(10));
        }
        let sent = |method: &str| {
            let log = log.lock().unwrap();
            let request = log.iter().find(|r| r.body["method"] == method);
            request.unwrap().body.clone()
        };
        assert_eq!(
            sent("notifications/cancelled")["params"],
            json!({"requestId": sent("tools/call")["id"], "reason": "cancelled"})
        );

        release.store(true, Ordering::SeqCst);
        let ok = client.link.call_tool("echo", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "in time");
    }

    /// Calls in flight on an ended session: one gets its `404` only after
    /// another call already renewed. Its error must not promise a renewal
    /// that already happened.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn late_404_after_another_call_renewed_says_so() {
        let hooks = ServerHooks::default();
        let (url, log) = session_ending_server(hooks.clone());
        let client = hosted_client(&url);
        let link = client.link.clone();
        let late = std::thread::spawn(move || link.call_tool("late_404", json!({}), None));
        wait_until_seen(&log, "late_404");
        client.link.call_tool("end", json!({}), None).unwrap_err();
        let ok = client.link.call_tool("echo", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "s2");
        hooks.release.store(true, Ordering::SeqCst);
        let err = late.join().unwrap().unwrap_err();
        assert!(
            err.ends_with("the call is not repeated, another call already started a new session"),
            "{err}"
        );
    }

    /// Another failure on a session that a concurrent call saw end stays a
    /// plain error: only the `404` itself reports the session end.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn concurrent_500_on_an_ended_session_stays_a_plain_error() {
        let hooks = ServerHooks::default();
        let (url, log) = session_ending_server(hooks.clone());
        let client = hosted_client(&url);
        let link = client.link.clone();
        let late = std::thread::spawn(move || link.call_tool("late_500", json!({}), None));
        wait_until_seen(&log, "late_500");
        let err = client.link.call_tool("end", json!({}), None).unwrap_err();
        assert!(err.contains("ended the session during this call"), "{err}");
        hooks.release.store(true, Ordering::SeqCst);
        let err = late.join().unwrap().unwrap_err();
        assert!(err.contains("HTTP 500"), "{err}");
        assert!(!err.contains("ended the session"), "{err}");
    }

    /// Without a config name the error names only scheme and host: a hosted
    /// server's path can carry a credential, and errors reach the model.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn http_label_without_name_hides_the_path() {
        assert_eq!(
            url_origin("https://u:pw@h.example:8443/s/secret/mcp?t=1"),
            "https://h.example:8443"
        );
        assert_eq!(url_origin("h.example/secret"), "h.example");
        assert_eq!(url_origin("//h.example\\secret"), "//h.example");
        let (url, _) = session_ending_server(ServerHooks::default());
        let client = MCPClient::connect_http(&format!("{url}/secret"), &[]).unwrap();
        let err = client.link.call_tool("end", json!({}), None).unwrap_err();
        assert!(err.starts_with("MCP server 'http://127.0.0.1:"), "{err}");
        assert!(!err.contains("secret") && !err.contains("/mcp"), "{err}");
    }

    /// A configured header the transport sets itself: the config loads, and
    /// one warning names server and header, not the value. It joins the
    /// shadow warning and is there for a hub built without config files too.
    #[cfg(feature = "mcp-http")]
    #[test]
    fn configured_session_header_loads_with_a_warning() {
        let path =
            std::env::temp_dir().join(format!("agentkit_mcp_header_{}.json", std::process::id()));
        std::fs::write(
            &path,
            r#"{"mcpServers": {"hosted": {"url": "https://example.com/mcp", "disabled": true,
                "headers": {"mcp-session-ID": "stale", "Authorization": "Bearer t"}}}}"#,
        )
        .unwrap();
        let project = load_mcp_config(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        let project = project.unwrap();
        let expected = "MCP 'hosted': the configured header 'mcp-session-ID' is not sent, \
                        the transport sets it for each session";

        // The only server is disabled, so nothing connects.
        let hub = McpHub::connect(project.clone(), |_| false, false);
        assert_eq!(hub.shadow_warnings, [expected]);

        // `connect_levels`, not `from_config`: that reads the user's own config.
        let user = vec![spec("hosted", "https://other.example/mcp")];
        let hub = McpHub::connect_levels(user, project, &[], false);
        assert_eq!(hub.shadow_warnings.len(), 2, "{:?}", hub.shadow_warnings);
        assert_eq!(hub.shadow_warnings[1], expected);
    }

    /// The shadow warning names a URL server without its query string (token).
    #[test]
    fn shadow_warning_hides_url_query() {
        let user = [spec("hosted", "https://a.example/mcp?token=one")];
        let project = [spec("hosted", "https://b.example/mcp?token=two")];
        let warnings = shadow_warnings(&user, &project);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("https://b.example/mcp"),
            "{warnings:?}"
        );
        assert!(!warnings[0].contains("token"), "{warnings:?}");
    }

    #[test]
    fn config_rejects_urls_in_command_without_exposing_environment_values() {
        for scheme in ["http", "https"] {
            let config = json!({"mcpServers": {"hosted": {
                "command": format!("{scheme}://example.invalid/mcp?token=hidden"),
                "env": {"TOKEN": "secret"}
            }}});
            let path = write_config(scheme, &config.to_string());
            let err = load_mcp_config(path.to_str().unwrap()).unwrap_err();
            std::fs::remove_dir_all(path.parent().unwrap()).ok();
            assert!(err.contains("use 'url' and 'headers'"), "{err}");
            assert!(!err.contains("secret") && !err.contains("hidden"));
        }
    }

    #[cfg(feature = "mcp-http")]
    #[test]
    fn handshake_checks_the_version_of_the_selected_transport() {
        let http = crate::mcp_http::PROTOCOL_VERSION;
        let http_reply = json!({"protocolVersion": http});
        let stdio_reply = json!({"protocolVersion": STDIO_PROTOCOL_VERSION});
        assert!(ServerHandshake::parse_for(&http_reply, http).is_ok());
        assert!(ServerHandshake::parse(&http_reply).is_err());
        assert!(ServerHandshake::parse_for(&stdio_reply, http).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rewired_agent_cancels_the_active_stdio_call_by_its_id() {
        use crate::llm::Chunk;
        use crate::testing::FakeLlm;

        let file = mitschnitt_datei("run_cancel");
        let mut server = spec("demo", "sh");
        server.args = vec![
            "-c".into(),
            format!(
                r#"while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{{"jsonrpc":"2.0","id":1,"result":{{}}}}';;
    *'"method":"tools/list"'*) echo '{{"jsonrpc":"2.0","id":2,"result":{{"tools":[{{"name":"slow"}}]}}}}';;
    *'"method":"tools/call"'*|*'"method":"notifications/cancelled"'*) printf '%s\n' "$line" >> '{p}';;
  esac
done"#,
                p = file.display()
            ),
        ];
        let hub = McpHub::connect(vec![server], |_| true, false);
        let llm = FakeLlm::new(vec![vec![Chunk::tool(0, "t", "mcp__demo__slow", "{}")]]);
        let mut agent = Agent::builder(Arc::new(llm)).build();
        let base = hub.apply(&mut agent);
        hub.rewire(&mut agent, &base);
        let cancel = crate::new_cancel();
        let worker = {
            let cancel = cancel.clone();
            std::thread::spawn(move || agent.run_with_events("run", Some(&cancel), |_| {}))
        };
        assert_eq!(wait_for_lines(&file, 1).len(), 1);
        cancel.store(true, Ordering::SeqCst);
        let lines = wait_for_lines(&file, 2);
        std::fs::remove_file(file).ok();
        assert_eq!(lines.len(), 2);
        let call: Value = serde_json::from_str(&lines[0]).unwrap();
        let note: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(note["method"], "notifications/cancelled");
        assert_eq!(note["params"]["requestId"], call["id"]);
        assert_eq!(note["params"]["reason"], "cancelled");
        assert_eq!(worker.join().unwrap(), crate::agent::ABGEBROCHEN);
    }

    /// A stdio server that logs each start to the file `$1` and offers `echo`,
    /// `crash`, `gone`, `flip`, `detach` and `hang_up`. From its second start
    /// on `gone` is missing and `flip` is no longer read-only. `echo` (and
    /// `flip`) answer with the start number. `crash` logs its call to
    /// `$1.calls` and exits without a reply. `detach` answers, leaves a child
    /// holding stdout open and exits. `hang_up` closes stdout and keeps
    /// running. A start notes in `$1.overlap` when the previous server process
    /// is still alive. A start that cannot log exits.
    #[cfg(unix)]
    const RESTARTABLE_SERVER: &str = r#"echo start >> "$1" || exit 1
if [ -f "$1.pid" ] && kill -0 "$(cat "$1.pid")" 2>/dev/null; then echo overlap >> "$1.overlap"; fi
echo $$ > "$1.pid"
starts=$(wc -l < "$1" | tr -d ' ')
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  reply=$(printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"start %s"}]}}' "$id" "$starts")
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{}}';;
    *'"method":"tools/list"'*)
      if [ "$starts" -eq 1 ]; then
        echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo"},{"name":"crash"},{"name":"gone"},{"name":"flip","annotations":{"readOnlyHint":true}},{"name":"detach"},{"name":"hang_up"}]}}'
      else
        echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo"},{"name":"crash"},{"name":"flip","annotations":{"readOnlyHint":false}},{"name":"detach"},{"name":"hang_up"}]}}'
      fi;;
    *'"name":"crash"'*) printf '%s\n' "$line" >> "$1.calls"; exit 0;;
    *'"name":"detach"'*) echo "$reply"; sleep 10 & exit 0;;
    *'"name":"hang_up"'*) exec >&-; sleep 10;;
    *'"method":"tools/call"'*) echo "$reply";;
  esac
done"#;

    /// Connects `demo` to [`RESTARTABLE_SERVER`] with a restart approval that
    /// always agrees; returns the client and the start log.
    #[cfg(unix)]
    fn restartable_client(tag: &str) -> (MCPClient, std::path::PathBuf) {
        let log =
            std::env::temp_dir().join(format!("agentkit_mcp_restart_{tag}_{}", std::process::id()));
        cleanup(&log);
        std::fs::write(&log, "").unwrap();
        let mut server = spec("demo", "sh");
        server.args = vec![
            "-c".into(),
            RESTARTABLE_SERVER.into(),
            "sh".into(),
            log.display().to_string(),
        ];
        let client = MCPClient::connect_spec(&server).expect("handshake");
        client.set_restart_approval(Arc::new(|_: &str| true));
        (client, log)
    }

    #[cfg(unix)]
    fn line_count(path: &std::path::Path) -> usize {
        std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
    }

    /// The file `<log>.<ext>` next to the start log.
    #[cfg(unix)]
    fn side_file(log: &std::path::Path, ext: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{}.{ext}", log.display()))
    }

    #[cfg(unix)]
    fn cleanup(log: &std::path::Path) {
        for ext in ["calls", "pid", "overlap"] {
            std::fs::remove_file(side_file(log, ext)).ok();
        }
        std::fs::remove_file(log).ok();
    }

    #[test]
    #[cfg(unix)]
    fn dead_server_is_started_again_by_the_next_call_without_replaying_the_failed_one() {
        let (client, log) = restartable_client("next_call");
        let mut reg = ToolRegistry::new();
        client.register(
            &mut reg,
            "mcp__demo__",
            &tool_names_of(&client.tools).into_iter().collect(),
        );
        assert_eq!(reg.call("mcp__demo__echo", json!({})).unwrap(), "start 1");

        let err = reg.call("mcp__demo__crash", json!({})).unwrap_err();
        assert!(
            err.contains("MCP server 'demo' stopped during this call"),
            "{err}"
        );
        assert!(err.contains("not repeated"), "{err}");
        assert!(
            err.contains("the next call starts the server again (3 restart(s) left)"),
            "{err}"
        );

        assert_eq!(reg.call("mcp__demo__echo", json!({})).unwrap(), "start 2");
        assert_eq!(line_count(&log), 2, "one restart");
        assert_eq!(
            line_count(&side_file(&log, "calls")),
            1,
            "crash call sent once"
        );
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn restarts_are_bounded_then_the_server_stays_down() {
        let (client, log) = restartable_client("bounded");
        for attempt in 0..MAX_RESTARTS {
            let err = client.link.call_tool("crash", json!({}), None).unwrap_err();
            assert!(err.contains("stopped during this call"), "{attempt}: {err}");
            assert!(
                err.contains("the next call starts the server again"),
                "{err}"
            );
        }
        let err = client.link.call_tool("crash", json!({}), None).unwrap_err();
        assert!(
            err.ends_with("it is not started again, the restart limit is reached"),
            "{err}"
        );
        let err = client.link.call_tool("echo", json!({}), None).unwrap_err();
        assert!(err.contains("MCP server 'demo'"), "{err}");
        assert!(err.contains("stays down"), "{err}");
        assert_eq!(line_count(&log), 1 + MAX_RESTARTS as usize);
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn tool_missing_after_restart_returns_an_error_and_others_still_work() {
        let (client, log) = restartable_client("gone");
        client.link.call_tool("crash", json!({}), None).unwrap_err();
        let err = client.link.call_tool("gone", json!({}), None).unwrap_err();
        assert_eq!(
            err,
            "MCP server 'demo' no longer offers tool 'gone' after its restart"
        );
        let ok = client.link.call_tool("echo", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "start 2");
        assert_eq!(line_count(&log), 2);
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn tool_with_changed_annotations_after_restart_is_not_called() {
        let (client, log) = restartable_client("flip");
        let ok = client.link.call_tool("flip", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "start 1");
        client.link.call_tool("crash", json!({}), None).unwrap_err();
        let err = client.link.call_tool("flip", json!({}), None).unwrap_err();
        assert!(
            err.starts_with("MCP server 'demo': tool 'flip' changed after restart"),
            "{err}"
        );
        let ok = client.link.call_tool("echo", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "start 2");
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn failed_restart_is_reported_and_counts_against_the_bound() {
        let (client, log) = restartable_client("failed");
        client.link.call_tool("crash", json!({}), None).unwrap_err();
        // The log file becomes a directory: the next start fails at its first line.
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        let err = client.link.call_tool("echo", json!({}), None).unwrap_err();
        assert!(
            err.contains("MCP server 'demo' stopped; restart failed"),
            "{err}"
        );
        assert_eq!(client.link.restarts.load(Ordering::SeqCst), 1);
        std::fs::remove_dir(&log).ok();
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn denied_restart_approval_keeps_the_server_down() {
        let (client, log) = restartable_client("denied");
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        client.set_restart_approval(Arc::new(move |line: &str| {
            seen.lock().unwrap().push(line.to_string());
            false
        }));
        client.link.call_tool("crash", json!({}), None).unwrap_err();
        let err = client.link.call_tool("echo", json!({}), None).unwrap_err();
        assert!(
            err.starts_with("MCP server 'demo' stopped; restart not approved: sh -c '"),
            "{err}"
        );
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].starts_with("sh -c 'echo start"), "{}", asked[0]);
        assert_eq!(line_count(&log), 1, "no restart");
        assert_eq!(client.link.restarts.load(Ordering::SeqCst), 0);
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn without_restart_approval_a_dead_server_stays_down() {
        let (client, log) = restartable_client("no_approval");
        *client.link.approve.lock().unwrap() = None;
        client.link.call_tool("crash", json!({}), None).unwrap_err();
        let err = client.link.call_tool("echo", json!({}), None).unwrap_err();
        assert!(err.contains("MCP server 'demo' stopped"), "{err}");
        assert!(err.contains("no approval callback"), "{err}");
        assert_eq!(line_count(&log), 1, "no restart");
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn exited_server_counts_as_dead_while_a_child_holds_its_stdout() {
        let (client, log) = restartable_client("detach");
        let ok = client.link.call_tool("detach", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "start 1");
        // The `sleep 10` child keeps stdout open, so only the exit tells.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !client.link.state.lock().unwrap().session.is_closed() {
            assert!(std::time::Instant::now() < deadline, "exit not seen");
            std::thread::sleep(Duration::from_millis(20));
        }
        let ok = client.link.call_tool("echo", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "start 2");
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn old_process_is_ended_before_the_replacement_starts() {
        let (client, log) = restartable_client("overlap");
        let err = client
            .link
            .call_tool("hang_up", json!({}), None)
            .unwrap_err();
        assert!(err.contains("stopped during this call"), "{err}");
        let ok = client.link.call_tool("echo", json!({}), None).unwrap();
        assert_eq!(mcp_text(&ok), "start 2");
        assert_eq!(
            line_count(&side_file(&log, "overlap")),
            0,
            "both ran at once"
        );
        cleanup(&log);
    }

    /// A server behind a wrapper (`sh -c`, `npx`) that ignores the closed
    /// stdin: the shutdown ends the server too, not only the wrapper.
    #[test]
    #[cfg(unix)]
    fn shut_down_ends_a_wrapped_server_that_ignores_eof() {
        let file = mitschnitt_datei("wrapped_pid");
        let launch = Launch {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                r#"sh -c 'echo $$ >> "$1"; exec sleep 60' sh "$1"; exit"#.into(),
                "sh".into(),
                file.display().to_string(),
            ],
            env: None,
        };
        let inner = launch.spawn().unwrap();
        let pid = wait_for_lines(&file, 1).remove(0);
        std::fs::remove_file(&file).ok();
        assert!(process_runs(&pid), "wrapped server not running");
        inner.shut_down();
        assert!(!process_runs(&pid), "shut_down did not wait for the end");
    }

    /// The wrapper died, the process it started did not: the restart ends
    /// that one before the new server starts.
    #[test]
    #[cfg(unix)]
    fn restart_ends_what_a_dead_wrapper_left_running() {
        let file = mitschnitt_datei("left_running");
        // Each start notes whether the worker of the previous one still runs.
        let script = r#"[ -n "$(ps -o stat= -p $$)" ] || echo "ps is unusable" >> "$1.old"
old=$(tail -n 1 "$1")
if [ -n "$old" ]; then
  case "$(ps -o stat= -p "$old")" in ''|Z*) echo ended >> "$1.old";; *) echo running >> "$1.old";; esac
fi
sleep 60 >/dev/null &
echo $! >> "$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{}}';;
    *'"method":"tools/list"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo"},{"name":"crash"}]}}';;
    *'"name":"crash"'*) exit 1;;
    *'"method":"tools/call"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id";;
  esac
done"#;
        let path = file.display().to_string();
        let client = MCPClient::connect("sh", &["-c", script, "sh", &path], None).unwrap();
        client.set_restart_approval(Arc::new(|_: &str| true));
        client.link.call_tool("crash", json!({}), None).unwrap_err();
        client.link.call_tool("echo", json!({}), None).unwrap();
        let old = std::fs::read_to_string(side_file(&file, "old")).unwrap();
        std::fs::remove_file(side_file(&file, "old")).ok();
        std::fs::remove_file(&file).ok();
        assert_eq!(old, "ended\n");
    }

    #[test]
    #[cfg(unix)]
    fn cancelled_run_does_not_restart_a_dead_server() {
        let (client, log) = restartable_client("cancelled");
        client.link.call_tool("crash", json!({}), None).unwrap_err();
        let cancel: Cancel = Arc::new(AtomicBool::new(true));
        let err = client
            .link
            .call_tool("echo", json!({}), Some(&cancel))
            .unwrap_err();
        assert_eq!(err, CANCELLED);
        assert_eq!(line_count(&log), 1, "no restart");
        cleanup(&log);
    }

    #[test]
    #[cfg(unix)]
    fn cancel_ends_the_wait_for_a_restart_in_another_call() {
        let (client, log) = restartable_client("lock_wait");
        let link = client.link.clone();
        let cancel: Cancel = Arc::new(AtomicBool::new(false));
        let held = link.state.lock().unwrap();
        let waiter = {
            let (link, cancel) = (link.clone(), cancel.clone());
            std::thread::spawn(move || link.call_tool("echo", json!({}), Some(&cancel)))
        };
        std::thread::sleep(Duration::from_millis(100));
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(waiter.join().unwrap().unwrap_err(), CANCELLED);
        drop(held);
        cleanup(&log);
    }

    /// Runs `helper` (an ignored test of this module) as its own process that
    /// leads a process group, like agentkit started from a terminal.
    #[cfg(unix)]
    fn run_as_group_leader(helper: &str) -> std::process::Output {
        use std::os::unix::process::CommandExt;
        Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("mcp::tests::{helper}"),
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(GROUP_LEADER, "1")
            .stdin(Stdio::null())
            .process_group(0)
            .output()
            .unwrap()
    }

    /// Set by [`run_as_group_leader`]; without it a helper does nothing.
    #[cfg(unix)]
    const GROUP_LEADER: &str = "AGENTKIT_TEST_MCP_GROUP_LEADER";

    /// Ctrl-C in a terminal sends SIGINT to the whole foreground group. It is
    /// meant for the current turn; the server must go on.
    #[test]
    #[cfg(unix)]
    fn server_survives_an_interrupt_of_the_group_of_agentkit() {
        let out = run_as_group_leader("interrupted_group_helper");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("AFTER start 1"), "{text}");
    }

    #[test]
    #[cfg(unix)]
    #[ignore = "helper process of server_survives_an_interrupt_of_the_group_of_agentkit"]
    fn interrupted_group_helper() {
        if std::env::var_os(GROUP_LEADER).is_none() {
            return;
        }
        // A handler, not "ignore": the server would inherit an ignored signal.
        let interrupted = Arc::new(AtomicBool::new(false));
        let seen = interrupted.clone();
        ctrlc::set_handler(move || seen.store(true, Ordering::SeqCst)).unwrap();
        let (client, log) = restartable_client("interrupt");
        Command::new("kill")
            .args(["-INT", "--", &format!("-{}", std::process::id())])
            .status()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !interrupted.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "no SIGINT arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Time for a server that got the signal too to end.
        std::thread::sleep(Duration::from_millis(300));
        let reply = client.link.call_tool("echo", json!({}), None);
        cleanup(&log);
        println!("AFTER {}", mcp_text(&reply.unwrap()));
    }

    /// Out of the terminal's group nothing but agentkit ends the server: also
    /// when it exits without running any `Drop`, and the server ignores the
    /// end of its stdin.
    #[test]
    #[cfg(unix)]
    fn forced_exit_ends_a_server_that_ignores_eof() {
        let out = run_as_group_leader("forced_exit_helper");
        let text = String::from_utf8_lossy(&out.stdout);
        let pid = text
            .split_once("SERVER ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .unwrap_or_else(|| panic!("no pid: {text}"));
        assert_ended(pid);
    }

    #[test]
    #[cfg(unix)]
    #[ignore = "helper process of forced_exit_ends_a_server_that_ignores_eof"]
    fn forced_exit_helper() {
        if std::env::var_os(GROUP_LEADER).is_none() {
            return;
        }
        let script = r#"read -r line; echo '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{},"serverInfo":{"pid":"'$$'"}}}'
exec sleep 60"#;
        let client = MCPClient::connect("sh", &["-c", script], None).unwrap();
        println!("SERVER {}", client.server_info()["pid"].as_str().unwrap());
        std::process::exit(0);
    }

    /// A killed process may take a moment to disappear.
    #[cfg(unix)]
    fn assert_ended(pid: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while process_runs(pid) {
            assert!(Instant::now() < deadline, "server {pid} still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Whether `pid` still runs. A killed process nobody reaped yet (state `Z`)
    /// does not.
    #[cfg(unix)]
    fn process_runs(pid: &str) -> bool {
        let state = |pid: &str| {
            let out = Command::new("ps")
                .args(["-o", "stat=", "-p", pid])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        // No output means "gone" only if this `ps` can answer at all.
        assert_ne!(state(&std::process::id().to_string()), "", "ps is unusable");
        let state = state(pid);
        !state.is_empty() && !state.starts_with('Z')
    }

    /// Ctrl-C in a Windows console goes to every process attached to it. The
    /// helper gets a console of its own, so the one of the test runner is left
    /// alone.
    #[test]
    #[cfg(windows)]
    fn server_survives_ctrl_c_in_the_console_of_agentkit() {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "mcp::tests::console_ctrl_c_helper",
                "--exact",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("AGENTKIT_TEST_MCP_CONSOLE", "1")
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}\n{errors}");
        assert!(text.contains("AFTER still here"), "{text}\n{errors}");
    }

    #[test]
    #[cfg(windows)]
    #[ignore = "helper process of server_survives_ctrl_c_in_the_console_of_agentkit"]
    fn console_ctrl_c_helper() {
        if std::env::var_os("AGENTKIT_TEST_MCP_CONSOLE").is_none() {
            return;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn SetConsoleCtrlHandler(handler: *const std::ffi::c_void, add: i32) -> i32;
            fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
        }
        const CTRL_C_EVENT: u32 = 0;
        // SAFETY: a null handler with `add` 0 only makes this process take
        // Ctrl-C again; "ignore" may be inherited, and the server would
        // inherit it too and survive for the wrong reason.
        assert_ne!(unsafe { SetConsoleCtrlHandler(std::ptr::null(), 0) }, 0);
        let interrupted = Arc::new(AtomicBool::new(false));
        let seen = interrupted.clone();
        ctrlc::set_handler(move || seen.store(true, Ordering::SeqCst)).unwrap();
        let script = r#"
while ($line = [Console]::ReadLine()) {
    $msg = $line | ConvertFrom-Json
    if ($null -eq $msg.id) { continue }
    $result = switch ($msg.method) {
        'initialize' { '{}' }
        'tools/list' { '{"tools":[{"name":"echo"}]}' }
        default { '{"content":[{"type":"text","text":"still here"}]}' }
    }
    [Console]::WriteLine('{"jsonrpc":"2.0","id":' + $msg.id + ',"result":' + $result + '}')
}"#;
        let args = ["-NoProfile", "-NonInteractive", "-Command", script];
        let client = MCPClient::connect("powershell", &args, None).unwrap();
        // SAFETY: plain call; group 0 means the processes of this console.
        assert_ne!(unsafe { GenerateConsoleCtrlEvent(CTRL_C_EVENT, 0) }, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !interrupted.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "no Ctrl-C arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Time for a server that got the event too to end.
        std::thread::sleep(Duration::from_secs(1));
        let caller = Caller::default();
        let reply = client.link.call_tool_for(caller, "echo", json!({}));
        println!("AFTER {}", mcp_text(&reply.unwrap()));
    }

    #[test]
    fn restart_approval_sees_a_quoted_command_line() {
        let launch = Launch {
            command: "node".into(),
            args: vec![
                "server.js".into(),
                "a b".into(),
                "it's".into(),
                String::new(),
            ],
            env: Some(vec![("TOKEN".into(), "secret".into())]),
        };
        assert_eq!(
            launch.command_line(),
            r#"node server.js 'a b' 'it'\''s' ''"#
        );
    }

    #[test]
    fn contract_covers_annotations_and_input_schema_only() {
        let base = json!({"name": "t", "description": "a", "annotations": {"readOnlyHint": true},
            "inputSchema": {"type": "object"}});
        let mut other_text = base.clone();
        other_text["description"] = json!("b");
        assert!(same_contract(&other_text, Some(&base)));
        let mut other_hint = base.clone();
        other_hint["annotations"]["readOnlyHint"] = json!(false);
        assert!(!same_contract(&other_hint, Some(&base)));
        let mut other_schema = base.clone();
        other_schema["inputSchema"]["required"] = json!(["x"]);
        assert!(!same_contract(&other_schema, Some(&base)));
        assert!(!same_contract(&base, None));
    }

    // #331: servers that failed at the first connect.

    /// A hub with one server whose command does not exist, so every connect
    /// fails at spawn on every platform.
    fn hub_with_missing_server(wanted: bool) -> McpHub {
        let server = spec("late", "agentkit-test-no-such-mcp-server-331");
        let hub = McpHub::connect(vec![server], |_| wanted, true);
        assert!(!hub.servers[0].is_connected());
        hub
    }

    fn approval_log() -> (ApproveFn, Arc<Mutex<Vec<String>>>, ApproveFn) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let seen = lines.clone();
        let yes: ApproveFn = Arc::new(move |line: &str| {
            seen.lock().unwrap().push(line.to_string());
            true
        });
        let no: ApproveFn = Arc::new(|_: &str| false);
        (yes, lines, no)
    }

    #[test]
    fn explicit_retries_are_bounded_and_report_what_is_left() {
        let hub = hub_with_missing_server(true);
        let start_error = hub.servers[0].last_error().unwrap();
        assert_eq!(hub.servers[0].error.as_deref(), Some(start_error.as_str()));

        let first = hub.retry(None).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].server, "late");
        assert!(!first[0].connected());
        let err = first[0].outcome.clone().unwrap_err();
        assert!(err.ends_with("(2 retries left)"), "{err}");
        assert_eq!(hub.servers[0].last_error(), Some(err));

        let err = hub.retry(Some("late")).unwrap()[0]
            .outcome
            .clone()
            .unwrap_err();
        assert!(err.ends_with("(1 retry left)"), "{err}");
        let err = hub.retry(Some("late")).unwrap()[0]
            .outcome
            .clone()
            .unwrap_err();
        assert!(err.ends_with("; it stays down for this session"), "{err}");

        let err = hub.retry(None).unwrap()[0].outcome.clone().unwrap_err();
        assert_eq!(
            err,
            "MCP server 'late' was already tried again 3 times; it stays down for this session"
        );
        assert!(!hub.servers[0].is_enabled());
        // The start error stays where it was; the field keeps the start state.
        assert_eq!(hub.servers[0].error.as_deref(), Some(start_error.as_str()));
    }

    #[test]
    fn retry_names_an_unknown_server_and_has_nothing_to_do_without_servers() {
        let hub = hub_with_missing_server(true);
        assert_eq!(
            hub.retry(Some("nope")).unwrap_err(),
            "unknown MCP server 'nope'"
        );
        assert!(McpHub::empty().retry(None).unwrap().is_empty());
    }

    #[test]
    fn retry_before_run_needs_the_restart_approval() {
        let hub = hub_with_missing_server(true);
        let start_error = hub.servers[0].last_error();
        assert!(!hub.retry_before_run_due());
        assert!(hub.retry_before_run().is_empty());
        assert_eq!(
            hub.servers[0].last_error(),
            start_error,
            "nothing was tried"
        );
    }

    #[test]
    fn retry_before_run_asks_with_the_command_line_and_runs_once() {
        let hub = hub_with_missing_server(true);
        let (yes, lines, _) = approval_log();
        hub.set_restart_approval(yes);
        assert!(hub.retry_before_run_due());

        let results = hub.retry_before_run();
        assert_eq!(results.len(), 1);
        assert!(results[0].before_run);
        assert!(!results[0].connected());
        assert_eq!(
            *lines.lock().unwrap(),
            ["agentkit-test-no-such-mcp-server-331"]
        );

        assert!(!hub.retry_before_run_due());
        assert!(hub.retry_before_run().is_empty());
        assert_eq!(lines.lock().unwrap().len(), 1, "asked once per session");
        // It counted against the bound: two explicit retries are left.
        let err = hub.retry(None).unwrap()[0].outcome.clone().unwrap_err();
        assert!(err.ends_with("(1 retry left)"), "{err}");
    }

    /// A question asked while another one is being answered shows its own
    /// request, and the outer one is back afterwards.
    #[test]
    fn nested_approval_never_shows_the_outer_request() {
        use crate::ApprovalRequest;

        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let hub = hub_with_missing_server(true);
        hub.set_restart_approval(Arc::new(move |line: &str| {
            let tool = ApprovalRequest::for_command(line).map(|r| r.tool);
            log.lock().unwrap().push(tool);
            false
        }));
        let log = seen.clone();
        let outer: ApproveFn = Arc::new(move |command: &str| {
            hub.retry_before_run();
            let tool = |c: &str| ApprovalRequest::for_command(c).map(|r| r.tool);
            log.lock().unwrap().extend([tool("rm file"), tool(command)]);
            true
        });
        let url = "https://example.org/";
        ApprovalRequest::new("web_fetch", url).ask(&outer, &format!("web_fetch {url}"));
        assert_eq!(
            *seen.lock().unwrap(),
            [Some("mcp_server"), None, Some("web_fetch")]
        );
        assert_eq!(
            ApprovalRequest::for_command("web_fetch https://example.org/"),
            None
        );
    }

    #[test]
    fn denied_retry_before_run_is_reported_and_not_counted() {
        let hub = hub_with_missing_server(true);
        let (_, _, no) = approval_log();
        hub.set_restart_approval(no);
        let results = hub.retry_before_run();
        assert_eq!(
            results,
            [McpRetry {
                server: "late".to_string(),
                outcome: Err("retry not approved: agentkit-test-no-such-mcp-server-331".into()),
                before_run: true,
                tools: 0,
            }]
        );
        assert!(!hub.retry_before_run_due(), "not asked again");
        let err = hub.retry(None).unwrap()[0].outcome.clone().unwrap_err();
        assert!(err.ends_with("(2 retries left)"), "{err}");
    }

    #[test]
    fn retry_before_run_leaves_servers_the_start_did_not_want() {
        let hub = hub_with_missing_server(false);
        let (yes, lines, _) = approval_log();
        hub.set_restart_approval(yes);
        assert!(!hub.retry_before_run_due());
        assert!(hub.retry_before_run().is_empty());
        assert!(lines.lock().unwrap().is_empty());
        // The explicit retry still covers it.
        assert_eq!(hub.retry(None).unwrap().len(), 1);
    }

    #[test]
    fn retry_messages_tell_when_the_tools_are_there() {
        let retry = |outcome, before_run| McpRetry {
            server: "git".to_string(),
            outcome,
            before_run,
            tools: 2,
        };
        assert_eq!(
            retry(Ok(true), false).message(),
            "MCP server 'git' connected on retry; its tools are available from the next turn."
        );
        assert_eq!(
            retry(Ok(true), true).message(),
            "MCP server 'git' connected on retry; its tools are available in this run."
        );
        assert_eq!(
            retry(Ok(false), false).message(),
            "MCP server 'git' connected on retry; it is switched off, switch it on to use its \
             tools."
        );
        assert_eq!(
            retry(Err("boom".into()), false).message(),
            "MCP server 'git' is still not connected: boom"
        );
        let none_active = McpRetry {
            tools: 0,
            ..retry(Ok(true), false)
        };
        assert_eq!(
            none_active.message(),
            "MCP server 'git' connected on retry, but none of its tools is active (tool \
             allowlist or tool filter)."
        );
    }

    #[test]
    fn retry_leaves_servers_the_start_did_not_try() {
        let server = spec("idle", "agentkit-test-no-such-mcp-server-331");
        let hub = McpHub::connect(vec![server], |_| false, false);
        assert!(hub.servers[0].error.is_none() && !hub.servers[0].is_connected());
        assert!(hub.retry(None).unwrap().is_empty());
        assert_eq!(
            hub.retry(Some("idle")).unwrap_err(),
            "MCP server 'idle' was not started in this session; nothing to retry"
        );
        let (yes, lines, _) = approval_log();
        hub.set_restart_approval(yes);
        assert!(!hub.retry_before_run_due());
        assert!(hub.retry_before_run().is_empty());
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn switching_a_failed_server_off_keeps_it_off() {
        let hub = hub_with_missing_server(true);
        hub.set_enabled("late", false).unwrap();
        let (yes, lines, _) = approval_log();
        hub.set_restart_approval(yes);
        assert!(!hub.retry_before_run_due(), "the user switched it off");
        assert!(hub.retry_before_run().is_empty());
        assert!(lines.lock().unwrap().is_empty());
    }

    #[test]
    fn a_crashed_handshake_frees_its_retry_slot() {
        let hub = hub_with_missing_server(true);
        let s = &hub.servers[0];
        s.claim_retry().unwrap();
        assert!(s.claim_retry().unwrap_err().contains("already running"));
        let e = s.retry_crashed();
        assert_eq!(s.last_error(), Some(e));
        s.claim_retry().unwrap();
    }

    #[test]
    fn retry_before_run_is_taken_once_by_concurrent_callers() {
        let hub = hub_with_missing_server(true);
        let (yes, lines, _) = approval_log();
        hub.set_restart_approval(yes);
        let taken: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| hub.retry_before_run().len()))
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(taken, 1);
        assert_eq!(lines.lock().unwrap().len(), 1);
    }

    /// A stdio server that exits before the handshake until the file `$1.ready`
    /// exists, then offers the tools `a` and `b`; `a` answers "late a".
    #[cfg(unix)]
    const LATE_SERVER: &str = r#"[ -f "$1.ready" ] || exit 1
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"method":"initialize"'*) r='{"capabilities":{"tools":{}}}' ;;
    *'"tools/list"'*) r='{"tools":[{"name":"a","inputSchema":{"type":"object"}},{"name":"b","inputSchema":{"type":"object"}}]}' ;;
    *'"name":"a"'*) r='{"content":[{"type":"text","text":"late a"}]}' ;;
    *) r='{}' ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done"#;

    #[cfg(unix)]
    fn late_server(tag: &str, allow: &[&str]) -> (McpServerSpec, std::path::PathBuf) {
        let base =
            std::env::temp_dir().join(format!("agentkit_mcp_late_{tag}_{}", std::process::id()));
        let ready = std::path::PathBuf::from(format!("{}.ready", base.display()));
        std::fs::remove_file(&ready).ok();
        let mut server = spec("late", "sh");
        server.args = vec![
            "-c".into(),
            LATE_SERVER.into(),
            "sh".into(),
            base.display().to_string(),
        ];
        server.tools = allow.iter().map(|t| t.to_string()).collect();
        (server, ready)
    }

    #[test]
    #[cfg(unix)]
    fn server_that_failed_at_start_joins_after_a_retry_and_a_rewire() {
        let (server, ready) = late_server("join", &["a"]);
        let hub = McpHub::connect(vec![server], |_| true, true);
        assert!(hub.servers[0].last_error().is_some());
        let mut agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![]))).build();
        let base = hub.apply(&mut agent);
        assert!(!agent.tools.names().iter().any(|n| n.starts_with("mcp__")));

        std::fs::write(&ready, "").unwrap();
        let results = hub.retry(Some("late")).unwrap();
        std::fs::remove_file(&ready).ok();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome, Ok(true), "{:?}", results[0]);
        assert_eq!(results[0].tools, 1, "allowlist [a]");

        let s = &hub.servers[0];
        assert!(s.is_connected() && s.is_enabled());
        assert!(s.client.is_none(), "the start state stays");
        assert_eq!(s.last_error(), None);
        assert_eq!(s.tool_names(), ["a", "b"]);
        assert_eq!(s.tool_count(), 2);
        assert!(
            s.is_tool_enabled("a") && !s.is_tool_enabled("b"),
            "allowlist"
        );
        assert!(s.unknown_tools().is_empty());

        // The running agent keeps its tool list until the frontend rewires.
        assert!(!agent.tools.names().iter().any(|n| n.starts_with("mcp__")));
        hub.rewire(&mut agent, &base);
        let mcp: Vec<String> = agent
            .tools
            .names()
            .into_iter()
            .filter(|n| n.starts_with("mcp__"))
            .collect();
        assert_eq!(mcp, ["mcp__late__a"]);
        assert_eq!(
            agent.tools.call("mcp__late__a", json!({})).unwrap(),
            "late a"
        );

        assert_eq!(
            hub.retry(Some("late")).unwrap_err(),
            "MCP server 'late' is already connected"
        );
        assert!(hub.retry(None).unwrap().is_empty());
        hub.set_tool_enabled("late", "b", true).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn server_the_start_did_not_want_stays_off_after_its_retry() {
        let (server, ready) = late_server("off", &[]);
        let hub = McpHub::connect(vec![server], |_| false, true);
        std::fs::write(&ready, "").unwrap();
        let results = hub.retry(None).unwrap();
        std::fs::remove_file(&ready).ok();
        assert_eq!(results[0].outcome, Ok(false));
        assert_eq!(results[0].tools, 0);
        assert!(hub.servers[0].is_connected() && !hub.servers[0].is_enabled());
        hub.set_enabled("late", true).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn server_switched_off_after_a_failed_start_stays_off_after_its_retry() {
        let (server, ready) = late_server("user_off", &[]);
        let hub = McpHub::connect(vec![server], |_| true, true);
        hub.set_enabled("late", false).unwrap();
        std::fs::write(&ready, "").unwrap();
        let results = hub.retry(None).unwrap();
        std::fs::remove_file(&ready).ok();
        assert_eq!(results[0].outcome, Ok(false));
        assert!(hub.servers[0].is_connected() && !hub.servers[0].is_enabled());
    }

    #[test]
    #[cfg(unix)]
    fn approved_retry_before_run_connects_and_keeps_the_approval_for_restarts() {
        let (server, ready) = late_server("before_run", &[]);
        let hub = McpHub::connect(vec![server], |_| true, true);
        let (yes, lines, _) = approval_log();
        hub.set_restart_approval(yes);
        std::fs::write(&ready, "").unwrap();
        let results = hub.retry_before_run();
        std::fs::remove_file(&ready).ok();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome, Ok(true));
        assert!(results[0].before_run);
        assert_eq!(lines.lock().unwrap().len(), 1);
        assert!(lines.lock().unwrap()[0].starts_with("sh -c "));
        let client = hub.servers[0].connection().unwrap();
        assert!(client.link.approve.lock().unwrap().is_some());
    }

    #[test]
    fn stdio_cursor_limit_counts_encoded_bytes_before_the_next_write() {
        assert!(stdio_cursor_fits(&"a".repeat(MAX_STDIO_CURSOR_BYTES)));
        assert!(!stdio_cursor_fits(&"a".repeat(1024 * 1024)));
        assert!(!stdio_cursor_fits(&"\0".repeat(400)));
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn stdio_resource_list_never_echoes_an_oversized_cursor() {
        #[cfg(unix)]
        let session = fake_server(
            r#"read -r request
printf '{"jsonrpc":"2.0","id":1,"result":{"resources":[],"nextCursor":"%01048576d"}}\n' 0
read -r unexpected"#,
        );
        #[cfg(windows)]
        let session = Launch {
            command: "powershell".into(),
            args: vec!["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(),
                r#"$null = [Console]::ReadLine()
[Console]::WriteLine('{"jsonrpc":"2.0","id":1,"result":{"resources":[],"nextCursor":"' + ('x' * 1048576) + '"}}')
$null = [Console]::ReadLine()"#.into()],
            env: None,
        }.spawn().unwrap();
        let err = session
            .list_all("resources", Duration::from_secs(10), None)
            .unwrap_err();
        assert!(err.contains("nextCursor exceeds"), "{err}");
    }

    /// A URL server that announces `resources` (if `with_resources`) and
    /// offers `file:///guide.md` (text) and `file:///logo.png` (binary) on
    /// two pages; `resources/read` of anything else is a JSON-RPC error.
    /// With `broken` every `resources/*` request answers `500`.
    #[cfg(feature = "mcp-http")]
    fn resource_server(
        with_resources: bool,
        broken: bool,
        guide: String,
    ) -> (String, Arc<Mutex<Vec<crate::mcp_http::tests::Seen>>>) {
        use crate::mcp_http::tests::{mock_server, Reply};
        mock_server(move |seen| {
            let id = seen.body["id"].clone();
            let reply = |body: Value| {
                let headers = vec![("Content-Type", "application/json".to_string())];
                Reply("200 OK", headers, body.to_string())
            };
            let ok = |result: Value| reply(json!({"jsonrpc": "2.0", "id": id, "result": result}));
            let method = seen.body["method"].as_str().unwrap();
            if broken && method.starts_with("resources/") {
                return Reply("500 Internal Server Error", vec![], String::new());
            }
            match method {
                "initialize" => {
                    let mut caps = json!({"tools": {}});
                    if with_resources {
                        caps["resources"] = json!({});
                    }
                    ok(json!({"protocolVersion": "2025-03-26", "capabilities": caps}))
                }
                "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
                "tools/list" => ok(json!({"tools": [{"name": "echo"}]})),
                "resources/list" if seen.body["params"]["cursor"] == "p2" => ok(json!({
                    "resources": [{"uri": "file:///logo.png", "name": "logo.png",
                                   "mimeType": "image/png", "size": 3}]
                })),
                "resources/list" => ok(json!({
                    "resources": [{"uri": "file:///guide.md", "name": "guide.md",
                                   "mimeType": "text/markdown"}],
                    "nextCursor": "p2"
                })),
                "resources/read" => match seen.body["params"]["uri"].as_str().unwrap() {
                    "file:///guide.md" => ok(json!({"contents": [{
                        "uri": "file:///guide.md", "mimeType": "text/markdown", "text": guide
                    }]})),
                    "file:///logo.png" => ok(json!({"contents": [{
                        "uri": "file:///logo.png", "mimeType": "image/png", "blob": "QUJD"
                    }]})),
                    _ => reply(json!({"jsonrpc": "2.0", "id": id, "error": {
                        "code": -32002, "message": "Resource not found"
                    }})),
                },
                other => panic!("unexpected {other}"),
            }
        })
    }

    /// A hub with the servers `(name, url)` in this order, their tools registered.
    #[cfg(feature = "mcp-http")]
    fn resource_hub(servers: &[(&str, &str)]) -> (McpHub, ToolRegistry) {
        let specs = servers.iter().map(|(name, url)| spec(name, url)).collect();
        let hub = McpHub::connect(specs, |_| true, false);
        let mut reg = ToolRegistry::new();
        hub.register_enabled(&mut reg);
        (hub, reg)
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_tool_lists_every_page_and_reads_text_and_binary() {
        let (url, log) = resource_server(true, false, "# Guide".into());
        let (hub, reg) = resource_hub(&[("docs", &url)]);
        assert_eq!(reg.effect(RESOURCE_TOOL), Some(ToolEffect::ReadOnly));
        assert!(reg.names().contains(&"mcp__docs__echo".to_string()));

        assert_eq!(
            reg.call(RESOURCE_TOOL, json!({})).unwrap(),
            "server 'docs':\n\
             - file:///guide.md (guide.md) [text/markdown]\n\
             - file:///logo.png (logo.png) [image/png, 3 bytes]"
        );
        assert_eq!(
            reg.call(RESOURCE_TOOL, json!({"uri": "file:///guide.md"}))
                .unwrap(),
            "[Resource: file:///guide.md (text/markdown)]\n# Guide"
        );
        let binary = reg
            .call(
                RESOURCE_TOOL,
                json!({"server": "docs", "uri": "file:///logo.png"}),
            )
            .unwrap();
        assert_eq!(
            binary,
            "[Resource: file:///logo.png (image/png, binary, 3 bytes; content not shown)]"
        );
        let missing = reg
            .call(RESOURCE_TOOL, json!({"uri": "file:///gone"}))
            .unwrap_err();
        assert!(missing.contains("-32002"), "{missing}");

        let seen = log.lock().unwrap();
        let cursors: Vec<&Value> = seen
            .iter()
            .filter(|r| r.body["method"] == "resources/list")
            .map(|r| &r.body["params"])
            .collect();
        assert_eq!(cursors, [&json!({}), &json!({"cursor": "p2"})]);
        drop(seen);

        // A switched-off server offers no resources either.
        hub.set_enabled("docs", false).unwrap();
        let mut off = ToolRegistry::new();
        hub.register_enabled(&mut off);
        assert!(off.names().is_empty(), "{:?}", off.names());
    }

    /// Without the `resources` capability there is no tool and no
    /// `resources/*` request.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_tool_needs_the_resources_capability() {
        let (url, log) = resource_server(false, false, String::new());
        let (hub, reg) = resource_hub(&[("docs", &url)]);
        assert_eq!(reg.names(), ["mcp__docs__echo"]);
        let client = hub.servers[0].connection().unwrap();
        assert!(client.list_resources().is_err());
        assert!(client.read_resource("file:///guide.md").is_err());
        let seen = log.lock().unwrap();
        assert!(seen
            .iter()
            .all(|r| !r.body["method"].as_str().unwrap().starts_with("resources/")));
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_client_returns_raw_pages_and_blob_only_on_request() {
        let (url, log) = resource_server(true, false, String::new());
        let client = hosted_client(&url);
        assert_eq!(count(&log, "resources/list", ""), 0);
        let items = client.list_resources().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["uri"], "file:///guide.md");
        assert_eq!(items[1]["size"], 3);
        assert_eq!(count(&log, "resources/read", ""), 0);
        let contents = client.read_resource("file:///logo.png").unwrap();
        assert_eq!(contents[0]["blob"], "QUJD");
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_tool_follows_live_selection_in_a_dry_run() {
        use crate::llm::Chunk;
        use crate::testing::FakeLlm;

        let (url, _) = resource_server(true, false, "Guide text".into());
        let (hub, _) = resource_hub(&[("docs", &url)]);
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(
                0,
                "r",
                RESOURCE_TOOL,
                r#"{"uri":"file:///guide.md"}"#,
            )],
            vec![Chunk::text("done")],
        ]));
        let mut agent = Agent::builder(llm.clone()).build();
        let base = hub.apply(&mut agent);
        hub.enable_dry_run();
        hub.retain_tools(|name| name == RESOURCE_TOOL);
        hub.set_enabled("docs", false).unwrap();
        hub.rewire(&mut agent, &base);
        assert!(agent.tools.names().is_empty());
        hub.set_enabled("docs", true).unwrap();
        hub.rewire(&mut agent, &base);
        assert_eq!(agent.tools.names(), [RESOURCE_TOOL]);
        assert_eq!(agent.run("Read the guide"), "done");
        let seen = llm.seen_messages.lock().unwrap();
        assert!(seen[1].iter().any(|m| m["role"] == "tool"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.ends_with("Guide text"))));
        hub.retain_tools(|name| name != RESOURCE_TOOL);
        hub.rewire(&mut agent, &base);
        assert_eq!(agent.tools.names(), ["mcp__docs__echo"]);
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_tool_rejects_bad_selectors_before_contacting_servers() {
        let (url, log) = resource_server(true, false, String::new());
        let (_hub, reg) = resource_hub(&[("docs", &url)]);
        let schema = reg
            .schemas()
            .unwrap()
            .iter()
            .find(|s| s["function"]["name"] == RESOURCE_TOOL)
            .unwrap();
        assert_eq!(
            schema["function"]["parameters"]["additionalProperties"],
            false
        );
        for args in [
            json!(null),
            json!({"sever":"docs"}),
            json!({"server":"docs", "url":"mem:doc"}),
            json!({"uri":42}),
            json!({"server":""}),
            json!({"uri":" "}),
        ] {
            assert!(reg.call(RESOURCE_TOOL, args).is_err());
        }
        assert_eq!(count(&log, "resources/list", ""), 0);
        assert_eq!(count(&log, "resources/read", ""), 0);
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn delegated_registries_apply_the_hub_filter_only_to_mcp_tools() {
        let (url, _) = resource_server(true, false, String::new());
        let (hub, _) = resource_hub(&[("docs", &url)]);
        hub.retain_tools(|name| name == "swarm");
        let mut reg = ToolRegistry::new();
        reg.add("local", "", json!({}), |_| Ok(String::new()));
        hub.register_enabled_for_run(&mut reg, Some(&RunHandle::new()));
        assert_eq!(reg.names(), ["local"]);
        hub.retain_tools(|name| name == RESOURCE_TOOL);
        hub.register_enabled_for_run(&mut reg, Some(&RunHandle::new()));
        assert!(reg.has(RESOURCE_TOOL) && !reg.has("mcp__docs__echo"));
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn retry_counts_resource_access_only_when_allowed() {
        use crate::mcp_http::tests::{mock_server, Reply};
        for allowed in [true, false] {
            let first = AtomicBool::new(true);
            let (url, _) = mock_server(move |seen| {
                if first.swap(false, Ordering::SeqCst) {
                    return Reply("503 Unavailable", vec![], String::new());
                }
                if seen.body["method"] == "notifications/initialized" {
                    return Reply("202 Accepted", vec![], String::new());
                }
                Reply(
                    "200 OK",
                    vec![("Content-Type", "application/json".into())],
                    json!({"jsonrpc":"2.0","id":seen.body["id"],
                        "result":{"capabilities":{"resources":{}}}})
                    .to_string(),
                )
            });
            let (hub, _) = resource_hub(&[("docs", &url)]);
            hub.retain_tools(move |name| allowed && name == RESOURCE_TOOL);
            let retry = hub.retry(Some("docs")).unwrap().remove(0);
            assert_eq!(retry.outcome, Ok(true));
            assert_eq!(retry.tools, usize::from(allowed));
            assert_eq!(retry.message().contains("next turn"), allowed);
        }
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_tool_bounds_rpc_errors_but_the_client_keeps_the_details() {
        use crate::mcp_http::tests::{mock_server, Reply};
        let (url, _) = mock_server(|seen| {
            let mut reply = json!({"jsonrpc":"2.0","id":seen.body["id"]});
            match seen.body["method"].as_str().unwrap() {
                "initialize" => reply["result"] = json!({"capabilities":{"resources":{}}}),
                "notifications/initialized" => return Reply("202 Accepted", vec![], String::new()),
                _ => {
                    reply["error"] =
                        json!({"code":-32002,"message":"missing","data":"📖".repeat(20_000)})
                }
            }
            Reply(
                "200 OK",
                vec![("Content-Type", "application/json".into())],
                reply.to_string(),
            )
        });
        let (hub, reg) = resource_hub(&[("docs", &url)]);
        for args in [json!({}), json!({"uri":"mem:doc"})] {
            let error = reg.call(RESOURCE_TOOL, args).unwrap_err();
            assert_eq!(error.chars().count(), crate::memory::TRUNCATE_LIMIT);
            assert!(error.ends_with("📖\n…[truncated]"));
        }
        let client = hub.servers[0].connection().unwrap();
        assert!(client
            .read_resource("mem:doc")
            .unwrap_err()
            .contains(&"📖".repeat(20_000)));
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_list_stops_on_an_exactly_full_page() {
        use crate::mcp_http::tests::{mock_server, Reply};
        let (url, log) = mock_server(|seen| {
            let overhead = "server 'docs':\n- \n…[truncated]".chars().count();
            let result = match seen.body["method"].as_str().unwrap() {
                "initialize" => json!({"capabilities":{"resources":{}}}),
                "notifications/initialized" => return Reply("202 Accepted", vec![], String::new()),
                "resources/list" if seen.body["params"]["cursor"].is_null() => json!({
                    "resources":[{"uri":"x".repeat(crate::memory::TRUNCATE_LIMIT - overhead)}],
                    "nextCursor":"more"
                }),
                _ => return Reply("500 Internal Server Error", vec![], String::new()),
            };
            Reply(
                "200 OK",
                vec![("Content-Type", "application/json".into())],
                json!({"jsonrpc":"2.0","id":seen.body["id"],"result":result}).to_string(),
            )
        });
        let (_hub, reg) = resource_hub(&[("docs", &url)]);
        let text = reg.call(RESOURCE_TOOL, json!({})).unwrap();
        assert_eq!(text.chars().count(), crate::memory::TRUNCATE_LIMIT);
        assert!(text.ends_with("x\n…[truncated]"));
        assert_eq!(count(&log, "resources/list", ""), 1);
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_list_stops_fetching_at_the_character_limit() {
        use crate::mcp_http::tests::{mock_server, Reply};
        let (url, log) = mock_server(|seen| {
            let result = match seen.body["method"].as_str().unwrap() {
                "initialize" => json!({"capabilities":{"resources":{}}}),
                "notifications/initialized" => return Reply("202 Accepted", vec![], String::new()),
                "resources/list" => json!({
                    "resources":[{"name":"docs","uri":"mem:doc","description":"📖".repeat(20_000)}],
                    "nextCursor":"more"
                }),
                other => panic!("unexpected {other}"),
            };
            Reply(
                "200 OK",
                vec![("Content-Type", "application/json".into())],
                json!({"jsonrpc":"2.0","id":seen.body["id"],"result":result}).to_string(),
            )
        });
        let (_hub, reg) = resource_hub(&[("docs", &url)]);
        let text = reg.call(RESOURCE_TOOL, json!({})).unwrap();
        assert_eq!(text.chars().count(), crate::memory::TRUNCATE_LIMIT);
        assert!(text.ends_with("📖\n…[truncated]"));
        assert_eq!(count(&log, "resources/list", ""), 1);
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_requests_recheck_capabilities_after_session_renewal() {
        use crate::mcp_http::tests::{mock_server, Reply};
        let first = AtomicBool::new(true);
        let (url, log) = mock_server(move |seen| match seen.body["method"].as_str().unwrap() {
            "initialize" => {
                let mut headers = vec![("Content-Type", "application/json".into())];
                let caps = if first.swap(false, Ordering::SeqCst) {
                    headers.push(("Mcp-Session-Id", "s1".into()));
                    json!({"resources":{}})
                } else {
                    json!({})
                };
                Reply(
                    "200 OK",
                    headers,
                    json!({"jsonrpc":"2.0","id":seen.body["id"],
                        "result":{"capabilities":caps}})
                    .to_string(),
                )
            }
            "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
            "resources/list" => Reply("404 Not Found", vec![], String::new()),
            other => panic!("unexpected {other}"),
        });
        let (other, _) = resource_server(true, false, "remaining".into());
        let (hub, reg) = resource_hub(&[("docs", &url), ("other", &other)]);
        let ended = reg
            .call(RESOURCE_TOOL, json!({"server":"docs"}))
            .unwrap_err();
        assert!(ended.contains("ended the session"), "{ended}");
        assert_eq!(count(&log, "initialize", ""), 1);
        let err = reg
            .call(RESOURCE_TOOL, json!({"server":"docs","uri":"mem:doc"}))
            .unwrap_err();
        assert!(err.contains("does not offer resources"), "{err}");
        assert_eq!(count(&log, "initialize", ""), 2);
        assert_eq!(count(&log, "resources/list", ""), 1);
        assert_eq!(count(&log, "resources/read", ""), 0);
        let mut agent = Agent::builder(Arc::new(crate::testing::FakeLlm::new(vec![]))).build();
        hub.rewire(&mut agent, &ToolRegistry::new());
        let text = agent
            .tools
            .call(RESOURCE_TOOL, json!({"uri":"file:///guide.md"}))
            .unwrap();
        assert!(text.ends_with("remaining"));
    }

    #[test]
    #[cfg(feature = "mcp-http")]
    fn long_resource_text_is_cut_below_the_tool_result_limit() {
        let (url, _log) = resource_server(true, false, "x".repeat(40_000));
        let (_hub, reg) = resource_hub(&[("docs", &url)]);
        let text = reg
            .call(RESOURCE_TOOL, json!({"uri": "file:///guide.md"}))
            .unwrap();
        assert!(text.starts_with("[Resource: file:///guide.md (text/markdown)]\nxxx"));
        assert!(text.chars().count() <= crate::memory::TRUNCATE_LIMIT);
        assert!(text.ends_with("[truncated]"), "the cut is marked");
    }

    /// With several servers a read names its server, a list covers all of
    /// them, and a failing server gets an error line instead of failing the
    /// whole list.
    #[test]
    #[cfg(feature = "mcp-http")]
    fn resource_tool_with_several_servers() {
        let (docs, _) = resource_server(true, false, "# Guide".into());
        let (broken, _) = resource_server(true, true, String::new());
        let (_hub, reg) = resource_hub(&[("broken", &broken), ("docs", &docs)]);

        let all = reg.call(RESOURCE_TOOL, json!({})).unwrap();
        assert!(all.starts_with("server 'broken':\nERROR: "), "{all}");
        assert!(all.contains("\nserver 'docs':\n"), "{all}");

        let unnamed = reg
            .call(RESOURCE_TOOL, json!({"uri": "file:///guide.md"}))
            .unwrap_err();
        assert!(unnamed.contains("name the `server`"), "{unnamed}");
        let unknown = reg
            .call(RESOURCE_TOOL, json!({"server": "nope"}))
            .unwrap_err();
        assert_eq!(
            unknown,
            "no MCP server 'nope' offers resources; servers with resources: broken, docs"
        );
        assert!(reg
            .call(RESOURCE_TOOL, json!({"server": "broken"}))
            .is_err());
        assert!(reg
            .call(
                RESOURCE_TOOL,
                json!({"server": "docs", "uri": "file:///guide.md"})
            )
            .unwrap()
            .ends_with("# Guide"));
    }

    /// The stdio path (the HTTP tests above need the `mcp-http` feature).
    #[test]
    #[cfg(any(unix, windows))]
    fn resource_tool_over_stdio() {
        #[cfg(unix)]
        let (shell, args, script) = (
            "sh",
            vec!["-c"],
            r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] || continue
  case "$line" in
    *'"method":"initialize"'*) r='{"capabilities":{"resources":{}}}' ;;
    *'"method":"resources/list"'*) r='{"resources":[{"uri":"mem://note","name":"note","mimeType":"text/plain"}]}' ;;
    *'"method":"resources/read"'*) r='{"contents":[{"uri":"mem://note","mimeType":"text/plain","text":"hello"}]}' ;;
    *) exit 1 ;;
  esac
  printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$r"
done"#,
        );
        #[cfg(windows)]
        let (shell, args, script) = (
            "powershell",
            vec!["-NoProfile", "-NonInteractive", "-Command"],
            r#"
while ($line = [Console]::ReadLine()) {
    $msg = $line | ConvertFrom-Json
    if ($null -eq $msg.id) { continue }
    $result = switch ($msg.method) {
        'initialize' { '{"capabilities":{"resources":{}}}' }
        'resources/list' { '{"resources":[{"uri":"mem://note","name":"note","mimeType":"text/plain"}]}' }
        'resources/read' { '{"contents":[{"uri":"mem://note","mimeType":"text/plain","text":"hello"}]}' }
        default { exit 1 }
    }
    [Console]::WriteLine('{"jsonrpc":"2.0","id":' + $msg.id + ',"result":' + $result + '}')
}"#,
        );
        let mut server = spec("mem", shell);
        server.args = args
            .into_iter()
            .chain([script])
            .map(str::to_string)
            .collect();
        let hub = McpHub::connect(vec![server], |_| true, false);
        assert_eq!(hub.servers[0].last_error(), None);
        let mut reg = ToolRegistry::new();
        hub.register_enabled(&mut reg);
        assert_eq!(reg.names(), [RESOURCE_TOOL]);
        assert_eq!(
            reg.call(RESOURCE_TOOL, json!({})).unwrap(),
            "server 'mem':\n- mem://note (note) [text/plain]"
        );
        assert_eq!(
            reg.call(RESOURCE_TOOL, json!({"uri": "mem://note"}))
                .unwrap(),
            "[Resource: mem://note (text/plain)]\nhello"
        );
    }

    #[test]
    fn prompts_require_an_explicit_capability_object() {
        for caps in [
            json!(null),
            json!({}),
            json!({"prompts":true}),
            json!({"prompts":null}),
        ] {
            let hs = ServerHandshake::parse(&json!({"capabilities":caps})).unwrap();
            assert!(!hs.offers_prompts());
        }
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn prompts_only_stdio_server_lists_and_gets_without_registering_tools() {
        #[cfg(unix)]
        let client = MCPClient::connect("sh", &["-c", r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*) echo '{"jsonrpc":"2.0","id":1,"result":{"capabilities":{"prompts":{}}}}' ;;
    *'"method":"notifications/initialized"'*) continue ;;
    *'"method":"prompts/list"'*) echo '{"jsonrpc":"2.0","id":2,"result":{"prompts":[{"name":"hello"}]}}' ;;
    *'"method":"prompts/get"'*) echo '{"jsonrpc":"2.0","id":3,"result":{"messages":[{"role":"user","content":{"type":"text","text":"Hi"}}]}}' ;;
    *) exit 1 ;;
  esac
done"#], None).unwrap();
        #[cfg(windows)]
        let client = MCPClient::connect(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                r#"
while ($line = [Console]::ReadLine()) {
    $msg = $line | ConvertFrom-Json
    if ($null -eq $msg.id) { continue }
    $result = switch ($msg.method) {
        'initialize' { '{"capabilities":{"prompts":{}}}' }
        'prompts/list' { '{"prompts":[{"name":"hello"}]}' }
        'prompts/get' { '{"messages":[{"role":"user","content":{"type":"text","text":"Hi"}}]}' }
        default { exit 1 }
    }
    [Console]::WriteLine('{"jsonrpc":"2.0","id":' + $msg.id + ',"result":' + $result + '}')
}"#,
            ],
            None,
        )
        .unwrap();
        assert!(client.tools.is_empty());
        assert_eq!(client.list_prompts().unwrap(), [json!({"name":"hello"})]);
        let result = client.get_prompt("hello", &BTreeMap::new()).unwrap();
        assert_eq!(result["messages"][0]["content"]["text"], "Hi");
    }

    #[cfg(feature = "mcp-http")]
    mod prompts {
        use super::*;
        use crate::mcp_http::tests::{mock_server, Reply, Seen};

        fn reply(request: &Seen, result: Value) -> Reply {
            Reply(
                "200 OK",
                vec![("Content-Type", "application/json".into())],
                json!({"jsonrpc":"2.0","id":request.body["id"],"result":result}).to_string(),
            )
        }

        #[test]
        fn on_demand_pages_and_messages_preserve_server_data() {
            let descriptor = json!({"name":"code.review", "description":"Review code",
                "arguments":[{"name":"code","required":true}]});
            let prompt = json!({"description":"Review", "messages":[
                {"role":"user","content":{"type":"text","text":"Review this"}},
                {"role":"assistant","content":{"type":"image","mimeType":"image/png","data":"QUJD"}},
                {"role":"user","content":{"type":"resource","resource":{"uri":"mem:x","text":"source"}}}
            ]});
            let (item, result) = (descriptor.clone(), prompt.clone());
            let (url, log) = mock_server(move |r| match r.body["method"].as_str().unwrap() {
                "initialize" => reply(r, json!({"capabilities":{"prompts":{"listChanged":true}}})),
                "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
                "prompts/list" if r.body["params"] == json!({}) => {
                    reply(r, json!({"prompts":[item],"nextCursor":"page +/="}))
                }
                "prompts/list" => reply(r, json!({"prompts":[{"name":"other"}]})),
                "prompts/get" => reply(r, result.clone()),
                other => panic!("unexpected {other}"),
            });
            let client = hosted_client(&url);
            assert_eq!(log.lock().unwrap().len(), 2);
            assert_eq!(
                client.list_prompts().unwrap(),
                [descriptor, json!({"name":"other"})]
            );
            let args = BTreeMap::from([("code".into(), "x = \"α\"\n".into())]);
            assert_eq!(client.get_prompt("code.review", &args).unwrap(), prompt);
            client.get_prompt("other", &BTreeMap::new()).unwrap();
            let seen = log.lock().unwrap();
            assert_eq!(seen[3].body["params"], json!({"cursor":"page +/="}));
            assert_eq!(
                seen[4].body["params"],
                json!({"name":"code.review","arguments":args})
            );
            assert_eq!(seen[5].body["params"], json!({"name":"other"}));
        }

        #[test]
        fn rejects_invalid_requests_and_results_and_propagates_rpc_errors() {
            let (url, log) = mock_server(|r| match r.body["method"].as_str().unwrap() {
                "initialize" => reply(r, json!({"capabilities":{"prompts":{}}})),
                "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
                "prompts/list" => reply(r, json!({"prompts":[{}]})),
                "prompts/get" => match r.body["params"]["name"].as_str().unwrap() {
                    "missing" => reply(r, json!({})),
                    "invalid" => reply(
                        r,
                        json!({"messages":[{
                            "role":"system","content":{"type":"text","text":"x"}
                        }]}),
                    ),
                    _ => Reply(
                        "200 OK",
                        vec![("Content-Type", "application/json".into())],
                        json!({"jsonrpc":"2.0","id":r.body["id"],
                            "error":{"code":-32602,"message":"Unknown prompt"}})
                        .to_string(),
                    ),
                },
                other => panic!("unexpected {other}"),
            });
            let client = hosted_client(&url);
            let get = |name| client.get_prompt(name, &BTreeMap::new()).unwrap_err();
            assert!(get("  ").contains("name"));
            assert_eq!(count(&log, "prompts/get", ""), 0);
            assert!(get("unknown").contains("-32602"));
            assert!(get("missing").contains("messages array"));
            assert!(get("invalid").contains("role"));
            assert!(client.list_prompts().unwrap_err().contains("name"));
        }

        #[test]
        fn malformed_prompt_stops_before_the_next_page() {
            let (url, log) = mock_server(|r| match r.body["method"].as_str().unwrap() {
                "initialize" => reply(r, json!({"capabilities":{"prompts":{}}})),
                "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
                "prompts/list" => reply(
                    r,
                    json!({
                        "prompts":[{"name":"ok"},{"name":"  "}],"nextCursor":"more"
                    }),
                ),
                other => panic!("unexpected {other}"),
            });
            let err = hosted_client(&url).list_prompts().unwrap_err();
            assert!(err.contains("non-empty prompt name"), "{err}");
            assert_eq!(count(&log, "prompts/list", ""), 1);
        }

        #[test]
        fn renewal_rechecks_capabilities_without_replaying_a_page() {
            let first = AtomicBool::new(true);
            let (url, log) = mock_server(move |r| match r.body["method"].as_str().unwrap() {
                "initialize" if first.swap(false, Ordering::SeqCst) => {
                    let mut response = reply(r, json!({"capabilities":{"prompts":{}}}));
                    response.1.push(("Mcp-Session-Id", "s1".into()));
                    response
                }
                "initialize" => reply(r, json!({"capabilities":{}})),
                "notifications/initialized" => Reply("202 Accepted", vec![], String::new()),
                "prompts/list" if r.body["params"]["cursor"].is_null() => {
                    reply(r, json!({"prompts":[],"nextCursor":"second"}))
                }
                "prompts/list" => Reply("404 Not Found", vec![], String::new()),
                other => panic!("unexpected {other}"),
            });
            let client = hosted_client(&url);
            assert!(client
                .list_prompts()
                .unwrap_err()
                .contains("ended the session"));
            assert_eq!(count(&log, "initialize", ""), 1);
            let error = client
                .clone()
                .get_prompt("x", &BTreeMap::new())
                .unwrap_err();
            assert!(error.contains("does not offer prompts"), "{error}");
            assert!(client
                .list_prompts()
                .unwrap_err()
                .contains("does not offer prompts"));
            assert_eq!(count(&log, "initialize", ""), 2);
            assert_eq!(count(&log, "prompts/list", ""), 2);
            assert_eq!(count(&log, "prompts/get", ""), 0);
        }
    }
}

#[cfg(test)]
mod hook_tests {
    use super::*;
    use crate::hooks::Hooks;

    /// A stdio server with the tools `echo` and `secret`; every call answers
    /// "served".
    fn server() -> McpServerSpec {
        McpServerSpec {
            name: "demo".to_string(),
            #[cfg(windows)]
            command: "powershell".into(),
            #[cfg(windows)]
            args: vec![
                "-NoProfile".into(),
                "-Command".into(),
                r#"while ($line = [Console]::ReadLine()) {
  $request = $line | ConvertFrom-Json
  if ($null -eq $request.id) { continue }
  $result = switch ($request.method) {
    'initialize' { @{} }
    'tools/list' { @{tools=@(@{name='echo'},@{name='secret'})} }
    'tools/call' { @{content=@(@{type='text';text='served'})} }
  }
  @{jsonrpc='2.0';id=$request.id;result=$result} | ConvertTo-Json -Depth 6 -Compress
}"#.into(),
            ],
            #[cfg(not(windows))]
            command: "sh".to_string(),
            #[cfg(not(windows))]
            args: vec![
                "-c".to_string(),
                r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{}}";;
    *'"method":"tools/list"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"tools\":[{\"name\":\"echo\"},{\"name\":\"secret\"}]}}";;
    *'"method":"tools/call"'*) echo "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"served\"}]}}";;
  esac
done"#
                    .to_string(),
            ],
            env: Vec::new(),
            disabled: false,
            tools: Vec::new(),
        }
    }

    #[test]
    fn late_mcp_registration_keeps_the_originating_workspace() {
        let hub = McpHub::connect(vec![server()], |_| true, false);
        let root = std::env::temp_dir().join(format!("agentkit_hook_hub_{}", std::process::id()));
        let registry = |workspace: &str| {
            let dir = root.join(workspace);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("policy"), workspace).unwrap();
            let hooks =
                Hooks::from_json(r#"{"pre_tool": [{"command": "cat policy; exit 2"}]}"#).unwrap();
            let mut reg = ToolRegistry::new();
            crate::CodingTools::new(dir.to_str().unwrap(), false)
                .with_hooks(hooks)
                .register(&mut reg, Some(&[]));
            reg
        };
        let a = registry("first");
        let mut b = registry("second");
        hub.register_enabled(&mut b);
        let mut delegated = a.clone();
        hub.register_enabled_for_run(&mut delegated, Some(&RunHandle::new()));
        for (reg, expected) in [(b, "second"), (delegated, "first")] {
            let result = reg.call("mcp__demo__secret", json!({})).unwrap();
            assert!(result.ends_with(expected), "{result}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The hooks wrap MCP tools like coding tools. A blocked call reaches
    /// neither the server nor the result listener.
    #[test]
    fn hooks_wrap_mcp_tools_around_the_result_listener() {
        let hub = McpHub::connect(vec![server()], |_| true, false);
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        hub.on_tool_result(Arc::new(move |tool: &str, _: &str| {
            log.lock().unwrap().push(tool.to_string())
        }));
        let hooks = Hooks::from_json(
            r#"{"pre_tool": [{"matcher": "mcp__demo__secret", "command": "echo no; exit 2"}]}"#,
        )
        .unwrap();
        let mut reg = ToolRegistry::new();
        reg.workspace_hooks = Some(crate::WorkspaceHooks::new(
            Arc::new(hooks),
            &std::env::temp_dir(),
        ));
        hub.register_enabled(&mut reg);
        assert_eq!(reg.call("mcp__demo__echo", json!({})).unwrap(), "served");
        let out = reg.call("mcp__demo__secret", json!({})).unwrap();
        assert!(out.starts_with("ABGELEHNT durch Hook"), "{out}");
        assert_eq!(*seen.lock().unwrap(), ["mcp__demo__echo"]);
    }
}
