//! MCP over Streamable HTTP (client side), synchronous via `ureq`.
//!
//! Every JSON-RPC message is one `POST` to the server's single endpoint. The
//! server answers either with one JSON body or with a `text/event-stream` that
//! carries the response. A notification gets `202 Accepted`. The
//! `Mcp-Session-Id` the server hands out on `initialize` and the negotiated
//! protocol version go back on every later request.
//!
//! The event stream may carry server messages before the response. A server
//! request gets the same answer as on stdio (`ping` an empty result, anything
//! else JSON-RPC `-32601`), sent as its own `POST` from a short-lived thread
//! while the stream is read on, so neither a server that waits for the answer
//! nor one that is slow to acknowledge it stalls the call. Notifications are
//! dropped, as on stdio.
//!
//! A `404 Not Found` to a request that carried the `Mcp-Session-Id` means the
//! server ended the session (MCP spec: the client must start a new one). It
//! marks this session expired ([`HttpSession::is_expired`]); `mcp.rs` then
//! starts a fresh one ([`HttpSession::renewed`]) with a new `initialize`
//! before the next call. A `404` without a session id stays a plain error.
//!
//! A stop (the run's cancel flag) does not wait for the server: the exchange
//! runs on a thread of its own ([`HttpSession::request_with_cancel`]), the
//! caller returns at once and the server gets `notifications/cancelled`. The
//! late answer is dropped. A request that hits its timeout sends the same
//! notification with the reason `timeout`, as on stdio.
//!
//! Dropping the last handle of a session that the server did not end sends
//! `DELETE` with its `Mcp-Session-Id` (MCP spec: a client that no longer needs
//! a session should end it). Bounded by [`CLOSE_TIMEOUT`], connect included;
//! any answer, also
//! `405 Method Not Allowed` (the server does not let clients end sessions),
//! and any error are ignored.
//!
//! Not implemented: the optional `GET` stream for server-initiated messages,
//! stream resumption (`Last-Event-ID`), OAuth. Static headers (for example
//! `Authorization`) come from the `.mcp.json` entry.

use crate::agent::{stopped, Cancel};
use crate::jsonrpc::{error_without_id, RpcError};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Protocol revision announced to HTTP servers: the first one that defines
/// Streamable HTTP. The stdio transport keeps announcing `2024-11-05`.
pub(crate) const PROTOCOL_VERSION: &str = "2025-03-26";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound for the `DELETE` that ends a session on drop, connect
/// included, so closing agentkit never waits long for a slow or unreachable
/// server. Same grace as a stdio server gets to exit.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound for the `notifications/cancelled` of a stopped or timed-out
/// request, connect included. Nobody waits for it.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(2);

/// How often a waiting request looks at the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(50);

/// Most stopped requests to one server whose threads may still wait for it. As
/// long as there are that many, a new call is refused: a server that never
/// answers must not collect threads without limit.
const MAX_ABANDONED_REQUESTS: usize = 4;

/// Most answers to server requests in flight at once per session; more are
/// dropped (like the stdio reply queue when full), so a server flooding a
/// stream with requests cannot start threads without limit.
const MAX_PENDING_ANSWERS: usize = 8;

/// Error message of the request that got the `404` ending the session. Lets
/// `mcp.rs` tell that request apart from other failures on the same session.
pub(crate) const SESSION_ENDED: &str = "HTTP 404: the server ended the MCP session";

/// Upper bound for one response (JSON body or whole event stream), so a
/// misbehaving server cannot make us buffer without limit.
const MAX_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;

/// Per-session values the server and the handshake decide.
#[derive(Default)]
struct State {
    session_id: Option<String>,
    protocol_version: Option<String>,
}

/// What every request of a session needs besides the session values. Shared
/// with the threads that send answers to server requests.
struct Endpoint {
    agent: ureq::Agent,
    url: String,
    /// Static request headers from the config (for example `Authorization`),
    /// without the ones the session decides ([`is_session_header`]).
    headers: Vec<(String, String)>,
    /// Set once the server answered `404` to a request with our session id.
    /// Never cleared: a new session is a new `HttpSession`.
    expired: AtomicBool,
    /// Answers to server requests still being sent (see [`MAX_PENDING_ANSWERS`]).
    pending_answers: AtomicUsize,
}

pub(crate) struct HttpSession {
    endpoint: Arc<Endpoint>,
    next_id: Arc<AtomicU64>,
    state: Arc<Mutex<State>>,
    /// `false` for the handle of a request thread ([`HttpSession::for_thread`]):
    /// only the session itself ends the session at the server when dropped.
    ends_session: bool,
    /// Threads of stopped requests that still run (see
    /// [`MAX_ABANDONED_REQUESTS`]). Counts on in a renewed session.
    abandoned: Arc<AtomicUsize>,
}

/// Session id and protocol version, as one request sends them.
type SessionValues = (Option<String>, Option<String>);

/// The error of a request that did not reach the server.
fn not_sent(message: String) -> RpcError {
    RpcError::Remote(json!({"code": -32000, "message": message}))
}

/// A request agent that follows no redirects: they would replay the
/// configured headers (API keys) to wherever the server points, even to
/// plain http.
fn agent(connect_timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(connect_timeout)
        .redirects(0)
        .build()
}

/// Headers whose value the session decides; a configured header of the same
/// name is never sent.
pub(crate) fn is_session_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("mcp-session-id") || name.eq_ignore_ascii_case("mcp-protocol-version")
}

impl HttpSession {
    pub(crate) fn new(url: &str, headers: &[(String, String)]) -> Self {
        HttpSession {
            endpoint: Arc::new(Endpoint {
                agent: agent(CONNECT_TIMEOUT),
                url: url.to_string(),
                headers: headers
                    .iter()
                    .filter(|(name, _)| !is_session_header(name))
                    .cloned()
                    .collect(),
                expired: AtomicBool::new(false),
                pending_answers: AtomicUsize::new(0),
            }),
            next_id: Arc::new(AtomicU64::new(1)),
            state: Arc::default(),
            ends_session: true,
            abandoned: Arc::default(),
        }
    }

    /// A second handle to the same session for a request thread. A stopped
    /// request can outlive the session; it must not delay its `DELETE`.
    fn for_thread(&self) -> Self {
        HttpSession {
            endpoint: self.endpoint.clone(),
            next_id: self.next_id.clone(),
            state: self.state.clone(),
            ends_session: false,
            abandoned: self.abandoned.clone(),
        }
    }

    /// A new session to the same URL with the same headers, without session
    /// id or negotiated version: ready for a fresh `initialize`.
    pub(crate) fn renewed(&self) -> Self {
        let mut session = HttpSession::new(&self.endpoint.url, &self.endpoint.headers);
        session.abandoned = self.abandoned.clone();
        session
    }

    /// Whether the server ended this session (`404` to a request that carried
    /// its `Mcp-Session-Id`).
    pub(crate) fn is_expired(&self) -> bool {
        self.endpoint.expired.load(Ordering::SeqCst)
    }

    /// The session id and the negotiated protocol version, as sent now.
    fn session_values(&self) -> SessionValues {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        (state.session_id.clone(), state.protocol_version.clone())
    }

    #[cfg(test)]
    pub(crate) fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        self.request_with_cancel(method, params, timeout, None)
    }

    /// One request with a response, bounded by `timeout` for the whole exchange
    /// (connect, send, reading the stream).
    ///
    /// `ureq` cannot be interrupted, so with a cancel flag the exchange runs on
    /// a thread of its own while this one watches the flag. After a stop that
    /// thread lives on for what is left of `timeout` at most, and its result
    /// goes nowhere.
    ///
    /// A stop and a timeout both tell the server that nobody waits any more
    /// ([`HttpSession::send_cancelled`]), except for `initialize`: the MCP
    /// lifecycle forbids cancelling it.
    pub(crate) fn request_with_cancel(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&Cancel>,
    ) -> Result<Value, RpcError> {
        if stopped(cancel) {
            return Err(RpcError::Cancelled);
        }
        // Taken now: the session may be closed before a thread gets to send.
        let values = self.session_values();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let notify = |reason: &'static str| {
            if method != "initialize" {
                self.send_cancelled(id, values.clone(), reason);
            }
        };
        let notify_timeout = |reply: Result<Value, RpcError>| {
            if reply == Err(RpcError::Timeout) {
                notify("timeout");
            }
            reply
        };
        let Some(cancel) = cancel else {
            return notify_timeout(self.exchange(id, method, params, timeout, &values, None));
        };
        if self.abandoned.load(Ordering::SeqCst) >= MAX_ABANDONED_REQUESTS {
            return Err(not_sent(format!(
                "not sent: {MAX_ABANDONED_REQUESTS} stopped requests still wait for this \
                 server; try again later"
            )));
        }
        let (tx, rx) = channel();
        // Set by whoever ends first, the thread or the stopped caller; the
        // second one takes the request off the count again.
        let ended = Arc::new(AtomicBool::new(false));
        let thread = {
            let (session, method, values) = (self.for_thread(), method.to_string(), values.clone());
            let (cancel, ended) = (cancel.clone(), ended.clone());
            move || {
                let reply = session.exchange(id, &method, params, timeout, &values, Some(&cancel));
                let _ = tx.send(reply);
                if ended.swap(true, Ordering::SeqCst) {
                    session.abandoned.fetch_sub(1, Ordering::SeqCst);
                }
            }
        };
        std::thread::Builder::new()
            .name("mcp-http-request".into())
            .spawn(thread)
            .map_err(|e| not_sent(format!("not sent: cannot start a thread: {e}")))?;
        loop {
            match rx.recv_timeout(CANCEL_POLL) {
                Ok(reply) => return notify_timeout(reply),
                Err(RecvTimeoutError::Disconnected) => return Err(RpcError::Closed),
                Err(RecvTimeoutError::Timeout) if stopped(Some(cancel)) => {
                    self.abandoned.fetch_add(1, Ordering::SeqCst);
                    if ended.swap(true, Ordering::SeqCst) {
                        self.abandoned.fetch_sub(1, Ordering::SeqCst);
                    }
                    notify("cancelled");
                    return Err(RpcError::Cancelled);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }

    /// Tells the server that nobody waits for request `id` any more, with the
    /// session values that request carried. Best effort, from a thread of its
    /// own: the caller never waits for the server.
    fn send_cancelled(
        &self,
        id: u64,
        (session_id, protocol_version): SessionValues,
        reason: &'static str,
    ) {
        let endpoint = self.endpoint.clone();
        let _ = std::thread::Builder::new()
            .name("mcp-http-cancel".into())
            .spawn(move || {
                let msg = crate::jsonrpc::notification(
                    "notifications/cancelled",
                    json!({"requestId": id, "reason": reason}),
                );
                let _ = endpoint.post(
                    &msg,
                    CANCEL_TIMEOUT,
                    session_id.as_deref(),
                    protocol_version.as_deref(),
                );
            });
    }

    /// Sends request `id` and reads until its response. A stop before the send
    /// keeps the request from the server; its caller is gone already.
    fn exchange(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
        (session_id, protocol_version): &SessionValues,
        cancel: Option<&Cancel>,
    ) -> Result<Value, RpcError> {
        let deadline = Instant::now() + timeout;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if stopped(cancel) {
            return Err(RpcError::Cancelled);
        }
        let resp = self.endpoint.post(
            &msg,
            timeout,
            session_id.as_deref(),
            protocol_version.as_deref(),
        )?;
        // The session id normally arrives on `initialize`; the latest one seen is used.
        if let Some(sid) = resp.header("mcp-session-id") {
            self.state.lock().unwrap().session_id = Some(sid.to_string());
        }
        let is_stream = resp
            .content_type()
            .eq_ignore_ascii_case("text/event-stream");
        let reply = if is_stream {
            read_stream_with(resp.into_reader(), id, &mut |msg| {
                self.answer_server_message(msg, deadline)
            })?
        } else {
            read_json(resp.into_reader(), id)?
        };
        if method == "initialize" {
            if let Some(v) = reply
                .get("result")
                .and_then(|r| r.get("protocolVersion"))
                .and_then(Value::as_str)
            {
                self.state.lock().unwrap().protocol_version = Some(v.to_string());
            }
        }
        match reply.get("error") {
            Some(e) => Err(RpcError::Remote(e.clone())),
            None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
        }
    }

    /// A notification: the server answers `202 Accepted` without a body.
    pub(crate) fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.post(&msg, CONNECT_TIMEOUT)
            .map(|_| ())
            .map_err(|e| match e {
                RpcError::Closed => "MCP server closed the connection".to_string(),
                RpcError::Cancelled => "MCP request cancelled".to_string(),
                RpcError::Timeout => "MCP timeout while sending a notification".to_string(),
                RpcError::Remote(e) => e.to_string(),
            })
    }

    /// Answers a server request that arrived in an event-stream reply with
    /// [`crate::mcp::server_request_reply`], as its own `POST` (the server
    /// acknowledges it with `202 Accepted`). Sent from a thread of its own, so
    /// the stream is read on while the answer waits for its acknowledgement.
    /// Bounded by what is left of the call's deadline; a failed answer leaves
    /// the call to its own outcome (a `404` still marks the session expired).
    /// Notifications and other messages get no answer, nor does a request
    /// past the deadline or beyond [`MAX_PENDING_ANSWERS`].
    fn answer_server_message(&self, msg: &Value, deadline: Instant) {
        let Some(reply) = crate::mcp::server_request_reply(msg) else {
            return;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let pending = &self.endpoint.pending_answers;
        if pending.fetch_add(1, Ordering::SeqCst) >= MAX_PENDING_ANSWERS {
            pending.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        let (session_id, protocol_version) = self.session_values();
        let endpoint = self.endpoint.clone();
        let spawned = std::thread::Builder::new()
            .name("mcp-http-answer".into())
            .spawn(move || {
                let _ = endpoint.post(
                    &reply,
                    left,
                    session_id.as_deref(),
                    protocol_version.as_deref(),
                );
                endpoint.pending_answers.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Ends the session at the server: `DELETE` with its `Mcp-Session-Id`.
    /// Nothing to do without a session id or once the server ended it. Runs
    /// once: the session id is taken.
    fn close(&self) {
        if self.is_expired() {
            return;
        }
        let (session_id, protocol_version) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (state.session_id.take(), state.protocol_version.clone())
        };
        let Some(session_id) = session_id else {
            return;
        };
        // An agent of its own: the shared one waits up to `CONNECT_TIMEOUT`
        // for a connection, longer than the whole `DELETE` may take.
        let mut req = agent(CLOSE_TIMEOUT)
            .delete(&self.endpoint.url)
            .timeout(CLOSE_TIMEOUT);
        for (name, value) in &self.endpoint.headers {
            req = req.set(name, value);
        }
        req = req.set("Mcp-Session-Id", &session_id);
        if let Some(v) = &protocol_version {
            req = req.set("MCP-Protocol-Version", v);
        }
        // `405` means the server keeps sessions until it ends them itself;
        // errors have no one to go to while closing.
        let _ = req.call();
    }

    fn post(&self, msg: &Value, timeout: Duration) -> Result<ureq::Response, RpcError> {
        let (session_id, protocol_version) = self.session_values();
        self.endpoint.post(
            msg,
            timeout,
            session_id.as_deref(),
            protocol_version.as_deref(),
        )
    }
}

impl Endpoint {
    /// One `POST` of `msg` with the given session values. A `404` to a
    /// request that carried a session id marks the session expired.
    fn post(
        &self,
        msg: &Value,
        timeout: Duration,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
    ) -> Result<ureq::Response, RpcError> {
        // `ureq` lets the connect timeout win over the timeout of the request.
        let short;
        let agent = if timeout < CONNECT_TIMEOUT {
            short = agent(timeout);
            &short
        } else {
            &self.agent
        };
        let mut req = agent
            .post(&self.url)
            .timeout(timeout)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        if let Some(sid) = session_id {
            req = req.set("Mcp-Session-Id", sid);
        }
        if let Some(v) = protocol_version {
            req = req.set("MCP-Protocol-Version", v);
        }
        let sent_session_id = session_id.is_some();
        for (name, value) in &self.headers {
            req = req.set(name, value);
        }
        match req.send_string(&msg.to_string()) {
            // `redirects(0)` hands a 3xx back as a response, not as an error.
            Ok(resp) if resp.status() >= 300 => Err(RpcError::Remote(json!({
                "code": -32000,
                "message": format!("HTTP {}: redirects are not followed", resp.status()),
            }))),
            Ok(resp) => Ok(resp),
            Err(ureq::Error::Status(404, _)) if sent_session_id => {
                self.expired.store(true, Ordering::SeqCst);
                Err(RpcError::Remote(json!({
                    "code": -32000,
                    "message": SESSION_ENDED,
                })))
            }
            // Server error pages may echo credentials or the full request URL.
            Err(ureq::Error::Status(code, _)) => Err(RpcError::Remote(json!({
                "code": -32000,
                "message": format!("HTTP {code}"),
            }))),
            Err(ureq::Error::Transport(t)) => {
                if is_timeout(&t) {
                    Err(RpcError::Timeout)
                } else {
                    // `Display` would append the full URL, which may carry a token.
                    Err(RpcError::Remote(json!({
                        "code": -32000,
                        "message": format!("network error ({})", t.kind()),
                    })))
                }
            }
        }
    }
}

impl Drop for HttpSession {
    fn drop(&mut self) {
        if self.ends_session {
            self.close();
        }
    }
}

/// Whether a transport error is a socket or overall-deadline timeout.
fn is_timeout(t: &ureq::Transport) -> bool {
    let mut source = std::error::Error::source(t);
    while let Some(err) = source {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            );
        }
        source = err.source();
    }
    false
}

/// Picks the JSON-RPC response with `id` out of one message or a batch.
/// Requests and notifications (they carry `method`) are dropped.
fn pick_response(msg: Value, id: u64) -> Option<Value> {
    let items = match msg {
        Value::Array(items) => items,
        other => vec![other],
    };
    items.into_iter().find(|m| {
        m.get("method").is_none()
            && m.get("id") == Some(&json!(id))
            && (m.get("result").is_some() != m.get("error").is_some())
    })
}

/// The error a server sent without a request id, in one message or a batch.
/// One `POST` carries one request, so without a response it is the answer.
fn unassigned_error(msg: &Value) -> Option<Value> {
    let items = match msg {
        Value::Array(items) => items.as_slice(),
        single => std::slice::from_ref(single),
    };
    items.iter().find_map(error_without_id)
}

/// The error of a request whose reply held no response to it.
fn no_response(error: Option<Value>) -> RpcError {
    error.map_or(RpcError::Closed, RpcError::Remote)
}

fn read_json(reader: impl Read, id: u64) -> Result<Value, RpcError> {
    let mut text = String::new();
    reader
        .take(MAX_RESPONSE_BYTES)
        .read_to_string(&mut text)
        .map_err(|e| read_error(&e))?;
    let msg: Value = serde_json::from_str(&text).map_err(|e| {
        RpcError::Remote(json!({"code": -32700, "message": format!("invalid JSON response: {e}")}))
    })?;
    let error = unassigned_error(&msg);
    pick_response(msg, id).ok_or_else(|| no_response(error))
}

/// [`read_stream_with`] that drops every server message.
#[cfg(test)]
fn read_stream(reader: impl Read, id: u64) -> Result<Value, RpcError> {
    read_stream_with(reader, id, &mut |_| {})
}

/// Reads server-sent events until the response with `id` shows up. Every
/// message in the stream that carries a `method` (server request or
/// notification, also inside a batch) goes to `on_message` first. The stream
/// ending without the response counts as the server closing the connection,
/// unless it carried an error without a request id: then that is the reply,
/// also when the stream breaks off or stays open until the deadline.
fn read_stream_with(
    reader: impl Read,
    id: u64,
    on_message: &mut dyn FnMut(&Value),
) -> Result<Value, RpcError> {
    let mut reader = BufReader::new(reader.take(MAX_RESPONSE_BYTES));
    let mut data = String::new();
    let mut line = String::new();
    let mut error: Option<Value> = None;
    loop {
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(e) => return Err(error.map_or_else(|| read_error(&e), RpcError::Remote)),
        };
        let event_end = n == 0 || line.trim_end_matches(['\r', '\n']).is_empty();
        if event_end {
            if !data.is_empty() {
                // A malformed event is skipped, like an invalid line on stdio.
                if let Ok(event) = serde_json::from_str::<Value>(&data) {
                    let items = match &event {
                        Value::Array(items) => items.as_slice(),
                        single => std::slice::from_ref(single),
                    };
                    for msg in items.iter().filter(|m| m.get("method").is_some()) {
                        on_message(msg);
                    }
                    error = unassigned_error(&event).or(error);
                    if let Some(found) = pick_response(event, id) {
                        return Ok(found);
                    }
                }
                data.clear();
            }
            if n == 0 {
                return Err(no_response(error));
            }
            continue;
        }
        if let Some(rest) = line.trim_end_matches(['\r', '\n']).strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
}

fn read_error(e: &std::io::Error) -> RpcError {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => RpcError::Timeout,
        _ => RpcError::Closed,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A request as the mock server saw it.
    #[derive(Clone, Debug)]
    pub(crate) struct Seen {
        pub headers: Vec<(String, String)>,
        pub body: Value,
    }

    impl Seen {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    /// What the mock answers: status line text, extra headers, body.
    pub(crate) struct Reply(
        pub &'static str,
        pub Vec<(&'static str, String)>,
        pub String,
    );

    /// Minimal HTTP/1.1 mock on a loopback port, one thread per connection,
    /// `Connection: close`. Returns the URL and the log of seen requests.
    pub(crate) fn mock_server(
        answer: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let log: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let (log2, answer) = (log.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let (log, answer) = (log2.clone(), answer.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    let mut first = String::new();
                    if reader.read_line(&mut first).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut headers = Vec::new();
                    let mut length = 0usize;
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        let h = h.trim_end().to_string();
                        if h.is_empty() {
                            break;
                        }
                        let (k, v) = h.split_once(':').unwrap();
                        if k.eq_ignore_ascii_case("content-length") {
                            length = v.trim().parse().unwrap();
                        }
                        headers.push((k.to_string(), v.trim().to_string()));
                    }
                    let mut body = vec![0u8; length];
                    reader.read_exact(&mut body).unwrap();
                    let seen = Seen {
                        headers,
                        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    };
                    log.lock().unwrap().push(seen.clone());
                    let Reply(status, extra, text) = answer(&seen);
                    let mut head = format!(
                        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n",
                        text.len()
                    );
                    for (k, v) in extra {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(text.as_bytes());
                });
            }
        });
        (url, log)
    }

    #[test]
    fn stream_skips_server_messages_and_joins_data_lines() {
        let events = "event: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\r\n\r\n\
                      : keep-alive\n\
                      data: {\"jsonrpc\":\"2.0\",\"id\":7,\n\
                      data: \"result\":{\"ok\":true}}\n\n";
        let reply = read_stream(events.as_bytes(), 7).unwrap();
        assert_eq!(reply["result"]["ok"], true);
    }

    #[test]
    fn stream_without_the_response_is_closed() {
        let events = "data: {\"jsonrpc\":\"2.0\",\"id\":8,\"result\":{}}\n\n";
        assert_eq!(read_stream(events.as_bytes(), 7), Err(RpcError::Closed));
    }

    /// One `POST` has one request, so an error with a null id belongs to it,
    /// but the response itself wins.
    #[test]
    fn an_error_without_an_id_is_the_reply_when_nothing_else_is() {
        let mut error = json!({"code": -32600, "message": "x".repeat(200), "data": "private"});
        let rejected = json!({"jsonrpc": "2.0", "id": null, "error": error}).to_string();
        error = json!({"code": -32600, "message": "x".repeat(80)});
        let remote = Err(RpcError::Remote(error));
        assert_eq!(read_json(rejected.as_bytes(), 3), remote);
        assert_eq!(read_json(format!("[{rejected}]").as_bytes(), 3), remote);
        let event = format!("data: {rejected}\n\n");
        assert_eq!(read_stream(event.as_bytes(), 3), remote);

        let ok = r#"{"jsonrpc":"2.0","id":3,"result":42}"#;
        let batch = format!("[{rejected},{ok}]");
        assert_eq!(read_json(batch.as_bytes(), 3).unwrap()["result"], 42);
        let events = format!("{event}data: {ok}\n\n");
        assert_eq!(read_stream(events.as_bytes(), 3).unwrap()["result"], 42);
    }

    /// The server rejects the request without its id and keeps the stream open:
    /// the caller gets that error, and nothing is left to cancel.
    #[test]
    fn an_error_without_an_id_outlives_the_deadline_of_its_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                seen.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
                      data: {\"jsonrpc\":\"2.0\",\"id\":null,\"error\":\
                      {\"code\":-32600,\"message\":\"too large\"}}\n\n",
                );
                open.push(stream);
            }
        });
        let session = HttpSession::new(&url, &[]);
        let reply = session.request("tools/call", json!({}), Duration::from_millis(700));
        let error = json!({"code": -32600, "message": "too large"});
        assert_eq!(reply, Err(RpcError::Remote(error)));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(connections.load(Ordering::SeqCst), 1, "no notification");
    }

    #[test]
    fn json_batch_yields_the_matching_response() {
        let body = r#"[{"jsonrpc":"2.0","method":"x"},{"jsonrpc":"2.0","id":3,"result":{"a":1}}]"#;
        assert_eq!(read_json(body.as_bytes(), 3).unwrap()["result"]["a"], 1);
    }

    #[test]
    fn request_sends_negotiation_headers_and_keeps_the_session() {
        let (url, log) = mock_server(|seen| {
            let id = seen.body["id"].clone();
            match seen.body["method"].as_str().unwrap() {
                "initialize" => Reply(
                    "200 OK",
                    vec![
                        ("Content-Type", "application/json".into()),
                        ("Mcp-Session-Id", "sess-1".into()),
                    ],
                    json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-03-26"}})
                        .to_string(),
                ),
                _ => Reply(
                    "200 OK",
                    vec![("Content-Type", "application/json".into())],
                    json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}}).to_string(),
                ),
            }
        });
        let session = HttpSession::new(&url, &[("Authorization".into(), "Bearer t".into())]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        let out = session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap();
        assert_eq!(out["ok"], true);
        let seen = log.lock().unwrap();
        let first = &seen[0];
        assert_eq!(first.header("authorization"), Some("Bearer t"));
        assert!(first
            .header("accept")
            .unwrap()
            .contains("text/event-stream"));
        assert_eq!(first.header("mcp-session-id"), None);
        assert_eq!(seen[1].header("mcp-session-id"), Some("sess-1"));
        assert_eq!(seen[1].header("mcp-protocol-version"), Some("2025-03-26"));
    }

    #[test]
    fn http_error_status_becomes_a_remote_error() {
        let (url, _) = mock_server(|_| Reply("500 Internal Server Error", vec![], "boom".into()));
        let session = HttpSession::new(&url, &[]);
        let err = session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        match err {
            RpcError::Remote(e) => assert!(e["message"].as_str().unwrap().contains("HTTP 500")),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn http_errors_do_not_echo_request_secrets() {
        let (url, _) = mock_server(|_| Reply("403 Forbidden", vec![], "secret".into()));
        let session = HttpSession::new(&format!("{url}?token=secret"), &[]);
        let err = session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        assert!(!format!("{err:?}").contains("secret"));
    }

    #[test]
    fn unrelated_json_with_matching_id_is_not_a_response() {
        let body = r#"[{"id":3,"log":"busy"},{"id":3,"result":42}]"#;
        assert_eq!(read_json(body.as_bytes(), 3).unwrap()["result"], 42);
    }

    /// The MCP lifecycle forbids cancelling `initialize`: a stop ends the wait,
    /// but the server gets no `notifications/cancelled`.
    #[test]
    fn a_stopped_initialize_is_not_cancelled_at_the_server() {
        let cancel = crate::new_cancel();
        let stop = cancel.clone();
        let (url, log) = mock_server(move |_| {
            stop.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(1));
            Reply("200 OK", vec![], "{}".into())
        });
        let session = HttpSession::new(&url, &[]);
        let err = session
            .request_with_cancel(
                "initialize",
                json!({}),
                Duration::from_secs(5),
                Some(&cancel),
            )
            .unwrap_err();
        assert_eq!(err, RpcError::Cancelled);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(log.lock().unwrap().len(), 1, "only the request itself");
    }

    /// A thread that starts late must not send what the user already stopped.
    #[test]
    fn a_request_stopped_before_the_send_never_reaches_the_server() {
        let (url, log) = mock_server(|_| Reply("200 OK", vec![], "{}".into()));
        let session = HttpSession::new(&url, &[]);
        let cancel = crate::new_cancel();
        cancel.store(true, Ordering::SeqCst);
        let second = Duration::from_secs(1);
        let values = session.session_values();
        let reply = session.exchange(1, "tools/call", json!({}), second, &values, Some(&cancel));
        assert_eq!(reply, Err(RpcError::Cancelled));
        assert!(log.lock().unwrap().is_empty());
    }

    /// A server that sets the cancel flag as soon as it has a `tools/call` and
    /// holds its answer back until the last value is set.
    fn stalling_server() -> (String, Arc<Mutex<Vec<Seen>>>, Cancel, Arc<AtomicBool>) {
        let (cancel, release) = (crate::new_cancel(), Arc::new(AtomicBool::new(false)));
        let (stop, released) = (cancel.clone(), release.clone());
        let (url, log) = mock_server(move |seen| {
            if seen.body["method"] != "tools/call" {
                return Reply("405 Method Not Allowed", vec![], String::new());
            }
            stop.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(20);
            while !released.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let reply = json!({"jsonrpc": "2.0", "id": seen.body["id"], "result": {}});
            Reply("200 OK", vec![], reply.to_string())
        });
        (url, log, cancel, release)
    }

    /// The client is gone right after the stop: the notification still names
    /// the session, else a server that refuses `DELETE` goes on working.
    #[test]
    fn the_cancel_notification_keeps_the_session_id_of_its_request() {
        let (url, log, cancel, release) = stalling_server();
        let session = HttpSession::new(&url, &[]);
        session.state.lock().unwrap().session_id = Some("sess-7".into());
        let limit = Duration::from_secs(20);
        let reply = session.request_with_cancel("tools/call", json!({}), limit, Some(&cancel));
        assert_eq!(reply, Err(RpcError::Cancelled));
        drop(session);
        let deadline = Instant::now() + Duration::from_secs(10);
        let note = loop {
            let log = log.lock().unwrap();
            let note = log
                .iter()
                .find(|r| r.body["method"] == "notifications/cancelled");
            if let Some(note) = note {
                break note.clone();
            }
            drop(log);
            assert!(Instant::now() < deadline, "no notification");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(note.header("mcp-session-id"), Some("sess-7"));
        release.store(true, Ordering::SeqCst);
    }

    #[test]
    fn stopped_requests_to_a_stalled_server_are_bounded() {
        let (url, _, cancel, release) = stalling_server();
        let session = HttpSession::new(&url, &[]);
        let call = |session: &HttpSession| {
            cancel.store(false, Ordering::SeqCst);
            let limit = Duration::from_secs(20);
            session.request_with_cancel("tools/call", json!({}), limit, Some(&cancel))
        };
        for _ in 0..MAX_ABANDONED_REQUESTS {
            assert_eq!(call(&session), Err(RpcError::Cancelled));
        }
        // A new session to the same server does not start over.
        for session in [&session, &session.renewed()] {
            match call(session) {
                Err(RpcError::Remote(e)) => {
                    let text = e["message"].as_str().unwrap();
                    assert!(text.starts_with("not sent: 4 stopped requests"), "{text}");
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        // Once the server answers, the threads end and calls go out again.
        release.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        while session.abandoned.load(Ordering::SeqCst) > 0 {
            assert!(Instant::now() < deadline, "threads never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Runs `method` as request 41 into its timeout against a server that
    /// answers nothing in time, also no notification, and returns the
    /// notifications it got. The caller must not wait for theirs.
    fn notifications_after_a_timeout(method: &str, cancel: Option<&Cancel>) -> Vec<Seen> {
        let (url, log) = mock_server(|_| {
            std::thread::sleep(Duration::from_secs(4));
            Reply("202 Accepted", vec![], String::new())
        });
        let session = HttpSession::new(&url, &[]);
        session.state.lock().unwrap().session_id = Some("sess-7".into());
        session.next_id.store(41, Ordering::SeqCst);
        let limit = Duration::from_millis(500);
        let start = Instant::now();
        let reply = session.request_with_cancel(method, json!({}), limit, cancel);
        assert_eq!(reply, Err(RpcError::Timeout));
        assert!(start.elapsed() < limit + CANCEL_TIMEOUT, "waited for it");
        // Fixed wait on purpose: a second notification would show up as well.
        std::thread::sleep(Duration::from_secs(1));
        let log = log.lock().unwrap();
        log.iter()
            .filter(|r| r.body.get("id").is_none() && !r.body.is_null())
            .cloned()
            .collect()
    }

    #[test]
    fn a_timed_out_request_is_cancelled_at_the_server_once() {
        let cancel = crate::new_cancel();
        for cancel in [None, Some(&cancel)] {
            let notes = notifications_after_a_timeout("tools/call", cancel);
            assert_eq!(notes.len(), 1, "{notes:?}");
            assert_eq!(notes[0].body["method"], "notifications/cancelled");
            assert_eq!(
                notes[0].body["params"],
                json!({"requestId": 41, "reason": "timeout"})
            );
            assert_eq!(notes[0].header("mcp-session-id"), Some("sess-7"));
        }
    }

    #[test]
    fn a_timed_out_initialize_is_not_cancelled_at_the_server() {
        let cancel = crate::new_cancel();
        for cancel in [None, Some(&cancel)] {
            let notes = notifications_after_a_timeout("initialize", cancel);
            assert!(notes.is_empty(), "{notes:?}");
        }
    }

    /// The connect timeout of the shared agent must not outlast the request.
    #[test]
    fn a_short_timeout_also_bounds_the_connect() {
        let session = HttpSession::new("http://192.0.2.1:9/mcp", &[]);
        let start = Instant::now();
        session
            .request("tools/list", json!({}), Duration::from_millis(300))
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn silent_server_hits_the_deadline() {
        let (url, _) = mock_server(|_| {
            std::thread::sleep(Duration::from_secs(3));
            Reply("200 OK", vec![], "{}".into())
        });
        let session = HttpSession::new(&url, &[]);
        let err = session
            .request("tools/list", json!({}), Duration::from_millis(300))
            .unwrap_err();
        assert_eq!(err, RpcError::Timeout);
    }

    /// A redirect is not followed: it would replay the configured headers
    /// (API keys) to whatever address the server names.
    #[test]
    fn redirect_is_not_followed() {
        let (target, target_log) = mock_server(|_| {
            Reply(
                "200 OK",
                vec![],
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.into(),
            )
        });
        let (url, _) = mock_server(move |_| {
            Reply(
                "307 Temporary Redirect",
                vec![("Location", target.clone())],
                String::new(),
            )
        });
        let session = HttpSession::new(&url, &[("X-Api-Key".into(), "k".into())]);
        let err = session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        match err {
            RpcError::Remote(e) => assert!(e["message"].as_str().unwrap().contains("HTTP 307")),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(target_log.lock().unwrap().is_empty());
    }

    /// Answers `initialize` with session `sess-1`, everything else with `404`.
    fn ending_server() -> (String, Arc<Mutex<Vec<Seen>>>) {
        mock_server(|seen| {
            match seen.body["method"].as_str().unwrap() {
            "initialize" => Reply(
                "200 OK",
                vec![
                    ("Content-Type", "application/json".into()),
                    ("Mcp-Session-Id", "sess-1".into()),
                ],
                json!({"jsonrpc":"2.0","id":seen.body["id"],"result":{"protocolVersion":"2025-03-26"}})
                    .to_string(),
            ),
            _ => Reply("404 Not Found", vec![], "no such session at /mcp?token=x".into()),
        }
        })
    }

    #[test]
    fn not_found_with_a_session_id_expires_the_session() {
        let (url, _) = ending_server();
        let session = HttpSession::new(&url, &[]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        assert!(!session.is_expired());
        let err = session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        assert!(session.is_expired());
        match err {
            RpcError::Remote(e) => assert_eq!(
                e["message"], "HTTP 404: the server ended the MCP session",
                "no server text or URL in the error"
            ),
            other => panic!("unexpected: {other:?}"),
        }
    }

    /// Without a session id a `404` says nothing about a session.
    #[test]
    fn not_found_without_a_session_id_is_a_plain_error() {
        let (url, _) = ending_server();
        let session = HttpSession::new(&url, &[]);
        let err = session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        assert!(!session.is_expired());
        match err {
            RpcError::Remote(e) => assert_eq!(e["message"], "HTTP 404"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn renewed_session_starts_without_session_id_but_keeps_the_headers() {
        let (url, log) = ending_server();
        let session = HttpSession::new(&url, &[("X-Api-Key".into(), "k".into())]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        let fresh = session.renewed();
        assert!(!fresh.is_expired());
        fresh
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        let seen = log.lock().unwrap();
        assert_eq!(seen[1].header("mcp-session-id"), Some("sess-1"));
        assert_eq!(seen[2].header("mcp-session-id"), None);
        assert_eq!(seen[2].header("mcp-protocol-version"), None);
        assert_eq!(seen[2].header("x-api-key"), Some("k"));
    }
}

/// Session end (`DELETE`) and answers to server requests in an event stream.
#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;

    /// A request as [`raw_server`] saw it, with its HTTP method. A request
    /// without body has `body` `Null`.
    #[derive(Clone, Debug)]
    struct Seen {
        verb: String,
        headers: Vec<(String, String)>,
        body: Value,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
    }

    type Log = Arc<Mutex<Vec<Seen>>>;

    /// Loopback HTTP/1.1 mock, one thread per connection. Logs each request,
    /// then hands it with the open connection and the log to `answer`, which
    /// writes the whole reply (see [`write_reply`]).
    fn raw_server(
        answer: impl Fn(&Seen, &mut TcpStream, &Log) + Send + Sync + 'static,
    ) -> (String, Log) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let log: Log = Arc::default();
        let (log2, answer) = (log.clone(), Arc::new(answer));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let (log, answer) = (log2.clone(), answer.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    let mut first = String::new();
                    if reader.read_line(&mut first).unwrap_or(0) == 0 {
                        return;
                    }
                    let verb = first.split(' ').next().unwrap_or("").to_string();
                    let mut headers = Vec::new();
                    let mut length = 0usize;
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        let h = h.trim_end().to_string();
                        if h.is_empty() {
                            break;
                        }
                        let (k, v) = h.split_once(':').unwrap();
                        if k.eq_ignore_ascii_case("content-length") {
                            length = v.trim().parse().unwrap();
                        }
                        headers.push((k.to_string(), v.trim().to_string()));
                    }
                    let mut body = vec![0u8; length];
                    reader.read_exact(&mut body).unwrap();
                    let seen = Seen {
                        verb,
                        headers,
                        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
                    };
                    log.lock().unwrap().push(seen.clone());
                    answer(&seen, &mut stream, &log);
                });
            }
        });
        (url, log)
    }

    /// Writes a complete reply with `Content-Length` and `Connection: close`.
    fn write_reply(stream: &mut TcpStream, status: &str, extra: &[(&str, &str)], body: &str) {
        let mut head = format!(
            "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body.as_bytes());
    }

    /// Answers `initialize` with session `sess-9`.
    fn initialize_reply(seen: &Seen, stream: &mut TcpStream) {
        let body = json!({"jsonrpc": "2.0", "id": seen.body["id"],
                          "result": {"protocolVersion": "2025-03-26"}});
        write_reply(
            stream,
            "200 OK",
            &[
                ("Content-Type", "application/json"),
                ("Mcp-Session-Id", "sess-9"),
            ],
            &body.to_string(),
        );
    }

    /// A server that hands out `sess-9`, answers `tools/list` with `404` and
    /// `DELETE` with `delete_status`.
    fn closing_server(delete_status: &'static str) -> (String, Log) {
        raw_server(move |seen, stream, _| match seen.verb.as_str() {
            "DELETE" => write_reply(stream, delete_status, &[], ""),
            _ if seen.body["method"] == "initialize" => initialize_reply(seen, stream),
            _ => write_reply(stream, "404 Not Found", &[], ""),
        })
    }

    fn verbs(log: &Log) -> Vec<String> {
        log.lock().unwrap().iter().map(|s| s.verb.clone()).collect()
    }

    #[test]
    fn dropping_a_session_sends_delete_with_its_id_and_headers() {
        let (url, log) = closing_server("200 OK");
        let session = HttpSession::new(&url, &[("X-Api-Key".into(), "k".into())]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        drop(session);
        assert_eq!(verbs(&log), ["POST", "DELETE"]);
        let seen = log.lock().unwrap();
        let delete = &seen[1];
        assert_eq!(delete.header("mcp-session-id"), Some("sess-9"));
        assert_eq!(delete.header("mcp-protocol-version"), Some("2025-03-26"));
        assert_eq!(delete.header("x-api-key"), Some("k"));
        assert_eq!(delete.body, Value::Null);
    }

    /// `405`: the server does not let clients end sessions. Nothing to do.
    #[test]
    fn delete_answered_with_405_is_ignored() {
        let (url, log) = closing_server("405 Method Not Allowed");
        let session = HttpSession::new(&url, &[]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        drop(session);
        assert_eq!(verbs(&log), ["POST", "DELETE"]);
    }

    #[test]
    fn no_delete_without_a_session_id() {
        let (url, log) = closing_server("200 OK");
        let session = HttpSession::new(&url, &[]);
        session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        drop(session);
        assert_eq!(verbs(&log), ["POST"]);
    }

    /// The server already ended the session (`404`); a `DELETE` would only
    /// get another `404`.
    #[test]
    fn no_delete_after_the_server_ended_the_session() {
        let (url, log) = closing_server("200 OK");
        let session = HttpSession::new(&url, &[]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        session
            .request("tools/list", json!({}), Duration::from_secs(5))
            .unwrap_err();
        assert!(session.is_expired());
        drop(session);
        assert_eq!(verbs(&log), ["POST", "POST"]);
    }

    /// Closing never waits long for a server that does not answer `DELETE`.
    #[test]
    fn delete_to_a_silent_server_is_bounded() {
        let (url, log) = raw_server(|seen, stream, _| {
            if seen.verb == "DELETE" {
                std::thread::sleep(Duration::from_secs(8));
            } else {
                initialize_reply(seen, stream);
            }
        });
        let session = HttpSession::new(&url, &[]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        let start = Instant::now();
        drop(session);
        assert!(
            start.elapsed() < CLOSE_TIMEOUT + Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(verbs(&log), ["POST", "DELETE"]);
    }

    /// Answers the client sent: bodies with `result` or `error`, no `method`.
    fn answers(log: &Log) -> Vec<Seen> {
        log.lock()
            .unwrap()
            .iter()
            .filter(|s| s.verb == "POST" && s.body.get("method").is_none())
            .cloned()
            .collect()
    }

    /// The server sends a notification, a request it has no capability for
    /// and a `ping` in the event stream of a call, and only sends the call's
    /// response once both requests are answered (as a server waiting for a
    /// sampling result would).
    #[test]
    fn server_requests_in_the_stream_are_answered_while_the_call_waits() {
        let (url, log) = raw_server(|seen, stream, log| {
            if seen.verb != "POST" {
                return write_reply(stream, "200 OK", &[], "");
            }
            match seen.body["method"].as_str() {
                Some("initialize") => initialize_reply(seen, stream),
                Some("tools/call") => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\n\
                          Content-Type: text/event-stream\r\n\r\n",
                    );
                    let note = json!({"jsonrpc": "2.0", "method": "notifications/progress"});
                    let ask = json!({"jsonrpc": "2.0", "id": "srv-1",
                                     "method": "sampling/createMessage", "params": {}});
                    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
                    let events = format!("data: {note}\n\ndata: {ask}\n\ndata: {ping}\n\n");
                    let _ = stream.write_all(events.as_bytes());
                    let _ = stream.flush();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while answers(log).len() < 2 && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    let done = json!({"jsonrpc": "2.0", "id": seen.body["id"],
                                      "result": {"answered": answers(log).len()}});
                    let _ = stream.write_all(format!("data: {done}\n\n").as_bytes());
                }
                // The client's answers: accepted without body.
                _ => write_reply(stream, "202 Accepted", &[], ""),
            }
        });
        let session = HttpSession::new(&url, &[("X-Api-Key".into(), "k".into())]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        let out = session
            .request("tools/call", json!({}), Duration::from_secs(10))
            .unwrap();
        assert_eq!(out["answered"], 2, "response came before the answers");

        let answers = answers(&log);
        assert_eq!(answers.len(), 2, "no answer to the notification");
        let to = |id: Value| answers.iter().find(|s| s.body["id"] == id).unwrap();
        let refused = to(json!("srv-1"));
        assert_eq!(refused.body["error"]["code"], -32601);
        assert_eq!(to(json!(5)).body["result"], json!({}));
        for answer in &answers {
            assert_eq!(answer.header("mcp-session-id"), Some("sess-9"));
            assert_eq!(answer.header("mcp-protocol-version"), Some("2025-03-26"));
            assert_eq!(answer.header("x-api-key"), Some("k"));
        }
    }

    /// Server messages inside a batch event reach the handler too; the
    /// response in the same batch is still returned.
    #[test]
    fn stream_hands_server_messages_of_a_batch_to_the_handler() {
        let events = "data: [{\"jsonrpc\":\"2.0\",\"id\":\"a\",\"method\":\"roots/list\"},\
                      {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\"},\
                      {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}]\n\n";
        let mut seen = Vec::new();
        let reply = read_stream_with(events.as_bytes(), 7, &mut |m| {
            seen.push(m["method"].as_str().unwrap().to_string())
        })
        .unwrap();
        assert_eq!(reply["result"]["ok"], true);
        assert_eq!(seen, ["roots/list", "notifications/message"]);
    }

    /// Waits up to 5 s until `log` holds `n` answers.
    fn wait_for_answers(log: &Log, n: usize) -> usize {
        let deadline = Instant::now() + Duration::from_secs(5);
        while answers(log).len() < n && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        answers(log).len()
    }

    /// No answer is sent once the call's deadline passed.
    #[test]
    fn no_answer_after_the_deadline() {
        let (url, log) = raw_server(|_, stream, _| write_reply(stream, "202 Accepted", &[], ""));
        let session = HttpSession::new(&url, &[]);
        let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "roots/list"});
        session.answer_server_message(&ask, Instant::now());
        session.answer_server_message(&ask, Instant::now() + Duration::from_secs(5));
        assert_eq!(wait_for_answers(&log, 1), 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(answers(&log).len(), 1, "answer past the deadline was sent");
    }

    /// At most `MAX_PENDING_ANSWERS` answers are in flight; more are dropped.
    #[test]
    fn no_answer_beyond_the_pending_limit() {
        let (url, log) = raw_server(|_, stream, _| write_reply(stream, "202 Accepted", &[], ""));
        let session = HttpSession::new(&url, &[]);
        let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"});
        let deadline = Instant::now() + Duration::from_secs(5);
        session
            .endpoint
            .pending_answers
            .store(MAX_PENDING_ANSWERS, Ordering::SeqCst);
        session.answer_server_message(&ask, deadline);
        assert_eq!(
            session.endpoint.pending_answers.load(Ordering::SeqCst),
            MAX_PENDING_ANSWERS
        );
        session.endpoint.pending_answers.store(0, Ordering::SeqCst);
        session.answer_server_message(&ask, deadline);
        assert_eq!(wait_for_answers(&log, 1), 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(answers(&log).len(), 1);
        assert_eq!(session.endpoint.pending_answers.load(Ordering::SeqCst), 0);
    }

    /// A server that acknowledges an answer only late (or never) does not
    /// hold up the call: its response in the stream is read meanwhile.
    #[test]
    fn a_slow_answer_acknowledgement_does_not_hold_up_the_call() {
        let (url, log) = raw_server(|seen, stream, log| {
            if seen.verb != "POST" {
                return write_reply(stream, "200 OK", &[], "");
            }
            match seen.body["method"].as_str() {
                Some("initialize") => initialize_reply(seen, stream),
                Some("tools/call") => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nConnection: close\r\n\
                          Content-Type: text/event-stream\r\n\r\n",
                    );
                    let ping = json!({"jsonrpc": "2.0", "id": 5, "method": "ping"});
                    let _ = stream.write_all(format!("data: {ping}\n\n").as_bytes());
                    let _ = stream.flush();
                    wait_for_answers(log, 1);
                    let done = json!({"jsonrpc": "2.0", "id": seen.body["id"],
                                      "result": {"ok": true}});
                    let _ = stream.write_all(format!("data: {done}\n\n").as_bytes());
                }
                // The answer: acknowledged only after the call's timeout.
                _ => {
                    std::thread::sleep(Duration::from_secs(6));
                    write_reply(stream, "202 Accepted", &[], "");
                }
            }
        });
        let session = HttpSession::new(&url, &[]);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        let start = Instant::now();
        let out = session
            .request("tools/call", json!({}), Duration::from_secs(3))
            .unwrap();
        assert_eq!(out["ok"], true);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(answers(&log).len(), 1);
    }

    /// A configured `Mcp-Session-Id` or `MCP-Protocol-Version` header never
    /// replaces the session's own values on `DELETE`.
    #[test]
    fn delete_carries_the_session_values_over_configured_headers() {
        let (url, log) = closing_server("200 OK");
        let headers = [
            ("mcp-session-id".to_string(), "stale".to_string()),
            ("Mcp-Protocol-Version".to_string(), "1999-01-01".to_string()),
        ];
        let session = HttpSession::new(&url, &headers);
        session
            .request("initialize", json!({}), Duration::from_secs(5))
            .unwrap();
        drop(session);
        let seen = log.lock().unwrap();
        let delete = seen.iter().find(|s| s.verb == "DELETE").unwrap();
        let values = |name: &str| -> Vec<&str> {
            delete
                .headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect()
        };
        assert_eq!(values("mcp-session-id"), ["sess-9"]);
        assert_eq!(values("mcp-protocol-version"), ["2025-03-26"]);
    }

    /// The same for every `POST`: `initialize` carries neither header, later
    /// requests only the negotiated values, also after a renewal.
    #[test]
    fn post_never_carries_configured_session_headers() {
        let (url, log) = closing_server("200 OK");
        let headers = [
            ("mcp-session-id".to_string(), "stale".to_string()),
            ("MCP-PROTOCOL-VERSION".to_string(), "1999-01-01".to_string()),
            ("X-Key".to_string(), "k".to_string()),
        ];
        let check = |session: &HttpSession| {
            log.lock().unwrap().clear();
            for method in ["initialize", "tools/list"] {
                // Only the request matters, not what the mock answers.
                let _ = session.request(method, json!({}), Duration::from_secs(5));
            }
            let sent: Vec<_> = log
                .lock()
                .unwrap()
                .iter()
                .map(|s| {
                    ["mcp-session-id", "mcp-protocol-version", "x-key"]
                        .map(|name| s.header(name).map(str::to_string))
                })
                .collect();
            let some = |v: &str| Some(v.to_string());
            assert_eq!(
                sent,
                [
                    [None, None, some("k")],
                    [some("sess-9"), some("2025-03-26"), some("k")]
                ]
            );
        };
        let first = HttpSession::new(&url, &headers);
        check(&first);
        // Renewed after the first session negotiated its values: the new one
        // must not start with them.
        assert!(first.is_expired());
        check(&first.renewed());
    }

    /// The `DELETE` bound covers connecting: an address that never answers
    /// the connect does not keep closing for the agent's connect timeout.
    #[test]
    fn delete_to_an_unreachable_server_is_bounded() {
        // TEST-NET-1 (RFC 5737): not routed, the connect either hangs or fails.
        let session = HttpSession::new("http://192.0.2.1:9/mcp", &[]);
        session.state.lock().unwrap().session_id = Some("sess-9".into());
        let start = Instant::now();
        drop(session);
        assert!(
            start.elapsed() < CLOSE_TIMEOUT + Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }
}
