//! MCP over Streamable HTTP (client side), synchronous via `ureq`.
//!
//! Every JSON-RPC message is one `POST` to the server's single endpoint. The
//! server answers either with one JSON body or with a `text/event-stream` that
//! carries the response (and possibly server messages, which are dropped
//! unanswered here; stdio answers server requests). A notification gets
//! `202 Accepted`. The
//! `Mcp-Session-Id` the server hands out on `initialize` and the negotiated
//! protocol version go back on every later request.
//!
//! A `404 Not Found` to a request that carried the `Mcp-Session-Id` means the
//! server ended the session (MCP spec: the client must start a new one). It
//! marks this session expired ([`HttpSession::is_expired`]); `mcp.rs` then
//! starts a fresh one ([`HttpSession::renewed`]) with a new `initialize`
//! before the next call. A `404` without a session id stays a plain error.
//!
//! Not implemented: the optional `GET` stream for server-initiated messages,
//! stream resumption, `DELETE` of the session on close, OAuth. Static headers
//! (for example `Authorization`) come from the `.mcp.json` entry.

use crate::jsonrpc::RpcError;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

/// Protocol revision announced to HTTP servers: the first one that defines
/// Streamable HTTP. The stdio transport keeps announcing `2024-11-05`.
pub(crate) const PROTOCOL_VERSION: &str = "2025-03-26";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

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

pub(crate) struct HttpSession {
    agent: ureq::Agent,
    url: String,
    /// Static request headers from the config (for example `Authorization`).
    headers: Vec<(String, String)>,
    next_id: AtomicU64,
    state: Mutex<State>,
    /// Set once the server answered `404` to a request with our session id.
    /// Never cleared: a new session is a new `HttpSession`.
    expired: AtomicBool,
}

impl HttpSession {
    pub(crate) fn new(url: &str, headers: &[(String, String)]) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(CONNECT_TIMEOUT)
            // No redirects: they would replay the configured headers (API keys)
            // to wherever the server points, even to plain http.
            .redirects(0)
            .build();
        HttpSession {
            agent,
            url: url.to_string(),
            headers: headers.to_vec(),
            next_id: AtomicU64::new(1),
            state: Mutex::new(State::default()),
            expired: AtomicBool::new(false),
        }
    }

    /// A new session to the same URL with the same headers, without session
    /// id or negotiated version: ready for a fresh `initialize`.
    pub(crate) fn renewed(&self) -> Self {
        HttpSession::new(&self.url, &self.headers)
    }

    /// Whether the server ended this session (`404` to a request that carried
    /// its `Mcp-Session-Id`).
    pub(crate) fn is_expired(&self) -> bool {
        self.expired.load(Ordering::SeqCst)
    }

    /// One request with a response, bounded by `timeout` for the whole exchange
    /// (connect, send, reading the stream).
    pub(crate) fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let resp = self.post(&msg, timeout)?;
        // The session id normally arrives on `initialize`; the latest one seen is used.
        if let Some(sid) = resp.header("mcp-session-id") {
            self.state.lock().unwrap().session_id = Some(sid.to_string());
        }
        let is_stream = resp
            .content_type()
            .eq_ignore_ascii_case("text/event-stream");
        let reply = if is_stream {
            read_stream(resp.into_reader(), id)?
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

    fn post(&self, msg: &Value, timeout: Duration) -> Result<ureq::Response, RpcError> {
        let mut req = self
            .agent
            .post(&self.url)
            .timeout(timeout)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        let sent_session_id = {
            let state = self.state.lock().unwrap();
            if let Some(sid) = &state.session_id {
                req = req.set("Mcp-Session-Id", sid);
            }
            if let Some(v) = &state.protocol_version {
                req = req.set("MCP-Protocol-Version", v);
            }
            state.session_id.is_some()
        };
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

fn read_json(reader: impl Read, id: u64) -> Result<Value, RpcError> {
    let mut text = String::new();
    reader
        .take(MAX_RESPONSE_BYTES)
        .read_to_string(&mut text)
        .map_err(|e| read_error(&e))?;
    let msg: Value = serde_json::from_str(&text).map_err(|e| {
        RpcError::Remote(json!({"code": -32700, "message": format!("invalid JSON response: {e}")}))
    })?;
    pick_response(msg, id).ok_or(RpcError::Closed)
}

/// Reads server-sent events until the response with `id` shows up. The stream
/// ending without it counts as the server closing the connection.
fn read_stream(reader: impl Read, id: u64) -> Result<Value, RpcError> {
    let mut reader = BufReader::new(reader.take(MAX_RESPONSE_BYTES));
    let mut data = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| read_error(&e))?;
        let event_end = n == 0 || line.trim_end_matches(['\r', '\n']).is_empty();
        if event_end {
            if !data.is_empty() {
                // A malformed event is skipped, like an invalid line on stdio.
                if let Some(found) = serde_json::from_str(&data)
                    .ok()
                    .and_then(|v| pick_response(v, id))
                {
                    return Ok(found);
                }
                data.clear();
            }
            if n == 0 {
                return Err(RpcError::Closed);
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
                        body: serde_json::from_slice(&body).unwrap(),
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
