//! Line-delimited JSON-RPC 2.0 shared by ACP and the MCP client and server.
//!
//! Callers wait synchronously for the reader to route their replies. MCP
//! uses a dedicated writer so a full pipe cannot suspend request deadlines.
//!
//! The wire format uses `serde_json`'s default alphabetical key order.

use crate::agent::{stopped, Cancel};
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, sync_channel, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

fn request_msg(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub(crate) fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub(crate) fn result_msg(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub(crate) fn error_msg(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Eine Nachricht als eine Zeile, sofort geleert — die Gegenseite liest
/// zeilenweise und soll nicht auf einen Puffer warten.
pub(crate) fn write_line(out: &mut impl Write, msg: &Value) -> io::Result<()> {
    writeln!(out, "{msg}")?;
    out.flush()
}

/// Warum eine eigene Anfrage keine Antwort bekam. Den Text dazu bildet der
/// Aufrufer — jedes Protokoll meldet das in seinen eigenen Worten.
#[derive(Debug, PartialEq)]
pub(crate) enum RpcError {
    /// Die Leitung ist zu (Schreibfehler oder Ende der Eingabe).
    Closed,
    /// Die Frist ist abgelaufen; eine spätere Antwort wird verworfen.
    Timeout,
    /// The caller stopped this request while the connection was still usable.
    Cancelled,
    /// Die Gegenseite hat mit einem `error`-Objekt geantwortet.
    Remote(Value),
}

/// Wer auf welche Antwort wartet. `closed` steht unter demselben Lock wie die
/// Warteliste: sonst könnte sich eine Anfrage eintragen, nachdem der
/// Lese-Thread schon aufgeräumt hat, und bis zu ihrer Frist (oder ewig)
/// warten.
#[derive(Default)]
struct Pending {
    waiters: HashMap<u64, Sender<Value>>,
    closed: bool,
    /// Invalid protocol lines skipped by the reader: how many, and the
    /// first one (cut short) as a clue for the error text of a failed request.
    invalid: Option<(usize, String)>,
    /// The latest error response without a request id, as
    /// [`error_without_id`] returns it, and when it arrived.
    unassigned_error: Option<(Instant, Value)>,
}

/// Longest clue kept from a line that reached no request, in characters.
const CLUE_CHARS: usize = 80;

/// The error of an error response whose `id` is null: the other side could
/// not read the id of the request it rejects (JSON-RPC 2.0). It answers one of
/// our messages, but nothing says which one. Only `code` and `message` are
/// kept, the message cut to [`CLUE_CHARS`]: `data` may hold anything.
pub(crate) fn error_without_id(msg: &Value) -> Option<Value> {
    let rejects = msg.get("method").is_none()
        && msg.get("result").is_none()
        && msg.get("id").is_some_and(Value::is_null);
    let error = msg.get("error").filter(|e| rejects && e.is_object())?;
    let message = error["message"].as_str().unwrap_or_default();
    let message: String = message.chars().take(CLUE_CHARS).collect();
    Some(json!({"code": error["code"].as_i64(), "message": message}))
}

type QueuedWrite = (Value, Option<Sender<io::Result<()>>>);

enum Writer {
    Direct(Box<dyn Write + Send>),
    Queued(Arc<SyncSender<QueuedWrite>>),
    Closed,
}

/// One side of a JSON-RPC connection shared by concurrent callers.
pub(crate) struct Peer {
    out: Mutex<Writer>,
    next_id: AtomicU64,
    /// Geteilt mit dem Lese-Thread — nur das, nicht der ganze `Peer`: hielte
    /// der Lese-Thread den Schreiber am Leben, sähe ein Kindprozess nach dem
    /// Verwerfen des Clients nie das Ende seiner Eingabe.
    pending: Arc<Mutex<Pending>>,
}

impl Peer {
    pub(crate) fn new(out: impl Write + Send + 'static) -> Self {
        Peer {
            out: Mutex::new(Writer::Direct(Box::new(out))),
            next_id: AtomicU64::new(1),
            pending: Arc::default(),
        }
    }

    pub(crate) fn send(&self, msg: &Value) -> io::Result<()> {
        self.send_with_confirmation(msg, None)
    }

    /// With a timeout, wait for the local write and flush. A notification
    /// has no remote reply that could otherwise reveal a failed write.
    pub(crate) fn send_with_confirmation(
        &self,
        msg: &Value,
        timeout: Option<Duration>,
    ) -> io::Result<()> {
        let mut out = self.out.lock().unwrap();
        let queue = match &mut *out {
            Writer::Direct(out) => return write_line(out, msg),
            Writer::Queued(queue) => queue,
            Writer::Closed => return Err(io::ErrorKind::BrokenPipe.into()),
        };
        let enqueue = |written| {
            queue.try_send((msg.clone(), written)).map_err(|e| match e {
                TrySendError::Full(_) => io::Error::from(io::ErrorKind::WouldBlock),
                TrySendError::Disconnected(_) => io::ErrorKind::BrokenPipe.into(),
            })
        };
        let Some(timeout) = timeout else {
            return enqueue(None);
        };
        let (written, result) = channel();
        enqueue(Some(written))?;
        drop(out);
        result.recv_timeout(timeout).map_err(|e| match e {
            RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
            RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
        })?
    }

    /// The queued writer closes stdin after draining, without holding up
    /// the shutdown grace period if the child has stopped reading.
    pub(crate) fn close(&self) {
        *self.out.lock().unwrap() = Writer::Closed;
    }

    /// Whether the reader saw the end of the input (the other side exited or
    /// closed its output). Every later request ends with [`RpcError::Closed`].
    pub(crate) fn is_closed(&self) -> bool {
        self.pending.lock().unwrap().closed
    }

    /// Die `id`, die die nächste eigene Anfrage bekommt.
    pub(crate) fn next_id(&self) -> u64 {
        self.next_id.load(Ordering::SeqCst)
    }

    /// How many invalid protocol lines the other side wrote (the reader
    /// skips them), with the first one cut to 80 characters. `None` if there
    /// was none.
    pub(crate) fn invalid_lines(&self) -> Option<(usize, String)> {
        self.pending.lock().unwrap().invalid.clone()
    }

    /// The latest error response without a request id that arrived after
    /// `since` ([`error_without_id`]). It fails no request, since it may answer
    /// a notification; the caller adds it to the error text of a request that
    /// started at `since` and got no reply. An older one belongs to somebody
    /// else, maybe to another session on the same peer.
    pub(crate) fn unassigned_error(&self, since: Instant) -> Option<Value> {
        let pending = self.pending.lock().unwrap();
        let (arrived, error) = pending.unassigned_error.as_ref()?;
        (*arrived >= since).then(|| error.clone())
    }

    /// Wait for a matching reply until the deadline or EOF. For queued
    /// writes the deadline includes the wait for space and the write itself.
    pub(crate) fn request(
        &self,
        method: &str,
        params: Value,
        frist: Option<Duration>,
    ) -> Result<Value, RpcError> {
        self.request_with_timeout_handler(method, params, frist, |_| {})
    }

    /// The handler gets the id allocated for this request, after its waiter
    /// has been removed. Peeking at the counter would race with other senders.
    pub(crate) fn request_with_timeout_handler(
        &self,
        method: &str,
        params: Value,
        frist: Option<Duration>,
        on_timeout: impl FnOnce(u64),
    ) -> Result<Value, RpcError> {
        self.request_interruptible(method, params, frist, None, |id, _| on_timeout(id))
    }

    /// The cancellation flag belongs to a single call, never to the shared peer.
    pub(crate) fn request_interruptible(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
        cancel: Option<&Cancel>,
        on_interrupt: impl FnOnce(u64, &str),
    ) -> Result<Value, RpcError> {
        if stopped(cancel) {
            return Err(RpcError::Cancelled);
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.closed {
                return Err(RpcError::Closed);
            }
            pending.waiters.insert(id, tx);
        }
        let msg = request_msg(id, method, params);
        let start = match self.send_request(msg, timeout, cancel) {
            Ok(start) => start,
            Err(error) => {
                self.pending.lock().unwrap().waiters.remove(&id);
                return Err(error);
            }
        };
        let reply = loop {
            let remaining = timeout.map(|limit| limit.saturating_sub(start.elapsed()));
            let wait = match (remaining, cancel) {
                (Some(left), Some(_)) => left.min(Duration::from_millis(50)),
                (None, Some(_)) => Duration::from_millis(50),
                (Some(left), None) => left,
                (None, None) => break rx.recv().map_err(|_| RpcError::Closed)?,
            };
            match rx.recv_timeout(wait) {
                Ok(reply) => break reply,
                Err(RecvTimeoutError::Disconnected) => return Err(RpcError::Closed),
                Err(RecvTimeoutError::Timeout) => {
                    let (error, reason) = if stopped(cancel) {
                        (RpcError::Cancelled, "cancelled")
                    } else if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                        (RpcError::Timeout, "timeout")
                    } else {
                        continue;
                    };
                    // Release the waiters lock before sending any notification.
                    let pending = self.pending.lock().unwrap().waiters.remove(&id);
                    if pending.is_some() {
                        on_interrupt(id, reason);
                    }
                    return Err(error);
                }
            }
        };
        match reply.get("error") {
            Some(e) => Err(RpcError::Remote(e.clone())),
            None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
        }
    }

    fn send_request(
        &self,
        mut msg: Value,
        timeout: Option<Duration>,
        cancel: Option<&Cancel>,
    ) -> Result<Instant, RpcError> {
        let start = Instant::now();
        loop {
            match &mut *self.out.lock().unwrap() {
                Writer::Direct(out) => {
                    write_line(out, &msg).map_err(|_| RpcError::Closed)?;
                    return Ok(Instant::now());
                }
                Writer::Closed => return Err(RpcError::Closed),
                Writer::Queued(queue) => match queue.try_send((msg, None)) {
                    Ok(()) => return Ok(start),
                    Err(TrySendError::Disconnected(_)) => return Err(RpcError::Closed),
                    Err(TrySendError::Full((unsent, _))) => msg = unsent,
                },
            }
            // A full queue must not turn into an uninterruptible send.
            std::thread::sleep(Duration::from_millis(5));
            if stopped(cancel) {
                return Err(RpcError::Cancelled);
            }
            if timeout.is_some_and(|limit| start.elapsed() >= limit) {
                return Err(RpcError::Timeout);
            }
        }
    }
}

/// Longest accepted line, including its line break. Real messages are far
/// smaller (a large tool result is the biggest); the cap only stops a peer that
/// never sends a newline from growing the line buffer until the process dies.
pub(crate) const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Reads the next line into `buf` (cleared first, line break kept). `Ok(false)`
/// at the end of the input, `InvalidData` when the line is longer than `max`
/// bytes — at most `max + 1` bytes are ever buffered.
pub(crate) fn read_bounded_line(
    input: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max: usize,
) -> io::Result<bool> {
    buf.clear();
    let read = input.by_ref().take(max as u64 + 1).read_until(b'\n', buf)?;
    if read == 0 {
        return Ok(false);
    }
    if buf.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
    }
    Ok(true)
}

/// Reads lines of the other side on a thread of its own. A response (no
/// `method`) goes to the request waiting with its `id`, or nowhere when nobody
/// waits (an error without an id is kept as a clue, [`Peer::unassigned_error`]);
/// requests and notifications of the other side go to `inbound`, without
/// `inbound` they are dropped. Invalid lines are skipped and counted. A bounded `inbound`
/// holds the reader back while it is full, so a flooding peer is slowed down
/// instead of filling memory.
///
/// Ends with the input, on a line longer than [`MAX_LINE_BYTES`] (treated like
/// a broken connection), when nobody reads `inbound` any more, or when the last
/// [`Peer`] is dropped, and then wakes every waiter with [`RpcError::Closed`] —
/// otherwise a request would hang forever on a peer that is gone.
pub(crate) fn spawn_reader(
    input: impl BufRead + Send + 'static,
    peer: &Peer,
    inbound: Option<SyncSender<Value>>,
) {
    spawn_reader_limited(input, peer, inbound, MAX_LINE_BYTES);
}

fn spawn_reader_limited(
    input: impl BufRead + Send + 'static,
    peer: &Peer,
    inbound: Option<SyncSender<Value>>,
    max_line: usize,
) {
    spawn_reader_with(input, peer, inbound.map(Inbound::Queue), max_line);
}

/// Backpressure for requests, best effort for replies and cancellations.
const WRITE_QUEUE: usize = 64;

/// Start both halves of an MCP connection before its first request. Only
/// the writer thread touches the pipe. Neither the reader nor a caller
/// sending a cancellation can get stuck behind a blocked write.
pub(crate) fn spawn_answering_reader(
    input: impl BufRead + Send + 'static,
    peer: &Peer,
    answer: fn(&Value) -> Option<Value>,
) {
    let (sender, queue) = sync_channel::<QueuedWrite>(WRITE_QUEUE);
    let sender = Arc::new(sender);
    let replies = Arc::downgrade(&sender);
    let Writer::Direct(mut out) =
        std::mem::replace(&mut *peer.out.lock().unwrap(), Writer::Queued(sender))
    else {
        panic!("expected a new JSON-RPC peer");
    };
    let pending = Arc::downgrade(&peer.pending);
    std::thread::spawn(move || {
        for (msg, written) in queue {
            // A queued request may have timed out or been cancelled while
            // an earlier write was blocked. Never start that work later.
            if let (Some(_), Some(id)) = (msg.get("method"), msg["id"].as_u64()) {
                let Some(state) = pending.upgrade() else {
                    break;
                };
                if !state.lock().unwrap().waiters.contains_key(&id) {
                    continue;
                }
            }
            let result = write_line(&mut out, &msg);
            let failed = result.is_err();
            if let Some(written) = written {
                let _ = written.send(result);
            }
            if failed {
                if let Some(state) = pending.upgrade() {
                    let mut state = state.lock().unwrap();
                    state.closed = true;
                    state.waiters.clear();
                }
                break;
            }
        }
    });
    spawn_reader_with(
        input,
        peer,
        Some(Inbound::Answer(replies, answer)),
        MAX_LINE_BYTES,
    );
}

/// Where requests and notifications of the other side go.
enum Inbound {
    /// To a thread of the caller.
    Queue(SyncSender<Value>),
    /// A reader waiting for EOF must not keep the child's stdin open.
    Answer(Weak<SyncSender<QueuedWrite>>, fn(&Value) -> Option<Value>),
}

fn spawn_reader_with(
    mut input: impl BufRead + Send + 'static,
    peer: &Peer,
    inbound: Option<Inbound>,
    max_line: usize,
) {
    let pending = peer.pending.clone();
    std::thread::spawn(move || {
        let mut line = Vec::new();
        while let Ok(true) = read_bounded_line(&mut input, &mut line, max_line) {
            // Kein `Peer` mehr da: niemand kann noch fragen oder antworten.
            // Aufhören zu lesen schließt die Eingabe — ein Server, der weiter
            // schreibt, endet daran, statt bis zum Prozessende mitzulaufen.
            if Arc::strong_count(&pending) == 1 {
                break;
            }
            // Some servers log JSON on stdout. A log entry can share a request
            // id, but it must never consume the waiter for the real reply.
            let parsed = serde_json::from_slice::<Value>(&line).ok();
            let Some(msg) = parsed.filter(|msg| {
                msg.get("method").is_some()
                    || (msg.get("id").is_some()
                        && (msg.get("result").is_some() != msg.get("error").is_some()))
            }) else {
                let text = String::from_utf8_lossy(&line);
                let line = text.trim_end_matches(['\r', '\n']);
                if !line.trim().is_empty() {
                    pending
                        .lock()
                        .unwrap()
                        .invalid
                        .get_or_insert_with(|| (0, line.chars().take(CLUE_CHARS).collect()))
                        .0 += 1;
                }
                continue;
            };
            if msg.get("method").is_none() {
                if let Some(id) = msg["id"].as_u64() {
                    let waiter = pending.lock().unwrap().waiters.remove(&id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(msg);
                    }
                } else if let Some(error) = error_without_id(&msg) {
                    pending.lock().unwrap().unassigned_error = Some((Instant::now(), error));
                }
                continue;
            }
            match &inbound {
                Some(Inbound::Queue(queue)) => {
                    if queue.send(msg).is_err() {
                        break;
                    }
                }
                Some(Inbound::Answer(replies, answer)) => {
                    if let (Some(replies), Some(reply)) = (replies.upgrade(), answer(&msg)) {
                        let _ = replies.try_send((reply, None));
                    }
                }
                None => {}
            }
        }
        let mut pending = pending.lock().unwrap();
        pending.closed = true;
        pending.waiters.clear();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Read};
    use std::sync::mpsc::Receiver;
    use std::time::Instant;

    /// Eingabe, die der Test stückweise nachschiebt; EOF, sobald der Sender
    /// verworfen wird.
    struct Kanal(Receiver<Vec<u8>>, Vec<u8>);
    impl Read for Kanal {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(bytes) => self.1 = bytes,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    /// Ausgabe, die der Test zeilenweise mitliest.
    struct Zeilen(Sender<Value>, Vec<u8>);
    impl Write for Zeilen {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.1.extend_from_slice(buf);
            while let Some(pos) = self.1.iter().position(|b| *b == b'\n') {
                let zeile: Vec<u8> = self.1.drain(..=pos).collect();
                let _ = self.0.send(serde_json::from_slice(&zeile).unwrap());
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Ein Peer mit Lese-Thread: (Peer, Eingabe nachschieben, gesendete Zeilen).
    fn leitung() -> (Arc<Peer>, Sender<Vec<u8>>, Receiver<Value>) {
        let (ein_tx, ein_rx) = channel();
        let (aus_tx, aus_rx) = channel();
        let peer = Arc::new(Peer::new(Zeilen(aus_tx, Vec::new())));
        spawn_reader(BufReader::new(Kanal(ein_rx, Vec::new())), &peer, None);
        (peer, ein_tx, aus_rx)
    }

    fn zeile(v: Value) -> Vec<u8> {
        format!("{v}\n").into_bytes()
    }

    /// Zwei Anfragen gleichzeitig im Flug, die Antworten kommen in umgekehrter
    /// Reihenfolge: jede landet bei ihrer Anfrage.
    #[test]
    fn verschraenkte_antworten_finden_ihre_anfrage() {
        let (peer, ein, aus) = leitung();
        let starte = |method: &'static str| {
            let peer = peer.clone();
            std::thread::spawn(move || peer.request(method, json!({}), None))
        };
        let a = starte("a");
        let erste = aus.recv_timeout(Duration::from_secs(10)).unwrap();
        let b = starte("b");
        let zweite = aus.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(erste["method"], "a");
        assert_eq!(zweite["method"], "b");
        ein.send(zeile(
            json!({"jsonrpc": "2.0", "id": zweite["id"], "result": "fuer b"}),
        ))
        .unwrap();
        ein.send(zeile(
            json!({"jsonrpc": "2.0", "id": erste["id"], "error": {"code": 1, "message": "nein"}}),
        ))
        .unwrap();
        assert_eq!(b.join().unwrap(), Ok(json!("fuer b")));
        assert_eq!(
            a.join().unwrap(),
            Err(RpcError::Remote(json!({"code": 1, "message": "nein"})))
        );
    }

    /// Nach Ablauf der Frist ist die Anfrage ausgetragen: ihre späte Antwort
    /// geht ins Leere, und eine Nachricht der Gegenseite mit `method` und
    /// derselben `id` gilt nie als Antwort.
    #[test]
    fn fristablauf_raeumt_den_wartenden_ab() {
        let (peer, ein, aus) = leitung();
        assert_eq!(
            peer.request("a", json!({}), Some(Duration::from_millis(100))),
            Err(RpcError::Timeout)
        );
        let gesendet = aus.recv().unwrap();
        assert!(peer.pending.lock().unwrap().waiters.is_empty());
        ein.send(zeile(
            json!({"jsonrpc": "2.0", "id": gesendet["id"], "result": "spaet"}),
        ))
        .unwrap();

        let peer2 = peer.clone();
        let b = std::thread::spawn(move || peer2.request("b", json!({}), None));
        let id = aus.recv_timeout(Duration::from_secs(10)).unwrap()["id"].clone();
        ein.send(zeile(json!({"jsonrpc": "2.0", "id": id, "method": "x"})))
            .unwrap();
        ein.send(zeile(json!({"jsonrpc": "2.0", "id": id, "result": "echt"})))
            .unwrap();
        assert_eq!(b.join().unwrap(), Ok(json!("echt")));
    }

    /// Endet die Eingabe, wacht eine wartende Anfrage mit `Closed` auf, und
    /// jede spätere scheitert sofort, statt bis zur Frist zu warten.
    #[test]
    fn eof_weckt_wartende_mit_closed() {
        let (peer, ein, aus) = leitung();
        let peer2 = peer.clone();
        let wartend = std::thread::spawn(move || peer2.request("a", json!({}), None));
        aus.recv_timeout(Duration::from_secs(10)).unwrap();
        drop(ein);
        assert_eq!(wartend.join().unwrap(), Err(RpcError::Closed));
        let start = Instant::now();
        assert_eq!(
            peer.request("b", json!({}), Some(Duration::from_secs(30))),
            Err(RpcError::Closed)
        );
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    /// Ist der letzte `Peer` verworfen, hört der Lese-Thread mit der nächsten
    /// Zeile auf und gibt die Eingabe frei — bei einem Kindprozess schließt
    /// das dessen stdout, statt es bis zum Prozessende leerzulesen.
    #[test]
    fn leser_endet_wenn_kein_peer_mehr_lebt() {
        let (peer, ein, _aus) = leitung();
        drop(peer);
        let start = Instant::now();
        // Solange der Leser lebt, nimmt der Kanal Zeilen an; nach seinem Ende
        // ist der Empfänger weg und `send` schlägt fehl.
        while ein
            .send(zeile(json!({"jsonrpc": "2.0", "method": "x"})))
            .is_ok()
        {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "Lese-Thread läuft ohne Peer weiter"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Writer that raises a flag when it is dropped, i.e. when the pipe it
    /// stands for would be closed.
    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
    impl Write for DropFlag {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// `close` releases the writer, and later requests fail at once instead of
    /// waiting for their deadline.
    #[test]
    fn close_drops_the_writer_and_fails_later_requests() {
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let peer = Peer::new(DropFlag(dropped.clone()));
        peer.close();
        assert!(dropped.load(Ordering::SeqCst));
        let start = Instant::now();
        assert_eq!(
            peer.request("a", json!({}), Some(Duration::from_secs(30))),
            Err(RpcError::Closed)
        );
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(peer.send(&notification("x", json!({}))).is_err());
    }

    #[test]
    fn timeout_handler_gets_the_id_on_the_wire() {
        let (peer, _input, output) = leitung();
        let mut cancelled = None;
        let result =
            peer.request_with_timeout_handler("a", json!({}), Some(Duration::ZERO), |id| {
                cancelled = Some(id);
            });
        assert_eq!(result, Err(RpcError::Timeout));
        let sent = output.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(cancelled, sent["id"].as_u64());
    }

    /// Lines that are not JSON are counted with the first one cut short; blank
    /// lines do not count, and valid answers still arrive.
    #[test]
    fn invalid_lines_are_counted() {
        let (peer, ein, aus) = leitung();
        assert_eq!(peer.invalid_lines(), None);
        let peer2 = peer.clone();
        let own = std::thread::spawn(move || peer2.request("a", json!({}), None));
        let id = aus.recv_timeout(Duration::from_secs(10)).unwrap()["id"].clone();
        let long = "x".repeat(200);
        ein.send(format!("\n{long}\nnot json either\n").into_bytes())
            .unwrap();
        ein.send(zeile(json!({"jsonrpc": "2.0", "id": id, "result": 1})))
            .unwrap();
        assert_eq!(own.join().unwrap(), Ok(json!(1)));
        assert_eq!(peer.invalid_lines(), Some((2, "x".repeat(80))));
    }

    /// An error without a request id may answer a notification: it must not
    /// fail the waiting request. The latest one is kept, without its `data`
    /// and cut short, but not for a request that starts later.
    #[test]
    fn an_error_without_an_id_is_kept_and_fails_no_request() {
        let (peer, input, output) = leitung();
        let start = Instant::now();
        assert_eq!(peer.unassigned_error(start), None);
        let other = peer.clone();
        let call = std::thread::spawn(move || other.request("a", json!({}), None));
        let id = output.recv_timeout(Duration::from_secs(10)).unwrap()["id"].clone();
        for message in ["first", &"x".repeat(200)] {
            let mut msg = error_msg(&Value::Null, -32600, message);
            msg["error"]["data"] = json!("d".repeat(100));
            input.send(zeile(msg)).unwrap();
        }
        input.send(zeile(result_msg(&id, json!("ok")))).unwrap();
        assert_eq!(call.join().unwrap(), Ok(json!("ok")));
        assert_eq!(
            peer.unassigned_error(start),
            Some(json!({"code": -32600, "message": "x".repeat(80)}))
        );
        assert_eq!(peer.unassigned_error(Instant::now()), None);
        assert_eq!(peer.invalid_lines(), None);
    }

    #[test]
    fn json_log_with_a_matching_id_does_not_consume_the_reply() {
        let (peer, input, output) = leitung();
        let other = peer.clone();
        let call = std::thread::spawn(move || other.request("a", json!({}), None));
        let id = output.recv_timeout(Duration::from_secs(10)).unwrap()["id"].clone();
        input.send(zeile(json!({"id": id, "log": "busy"}))).unwrap();
        input.send(zeile(result_msg(&id, json!("ok")))).unwrap();
        drop(input);
        assert_eq!(call.join().unwrap(), Ok(json!("ok")));
        assert_eq!(peer.invalid_lines().unwrap().0, 1);
    }

    /// A line over the cap ends the reader like a closed connection: the
    /// waiting request wakes with `Closed`, and the reader stops after at most
    /// `max + 1` bytes of that line instead of buffering it whole.
    #[test]
    fn overlong_line_closes_the_connection() {
        let (ein_tx, ein_rx) = channel();
        let (aus_tx, aus_rx) = channel();
        let peer = Arc::new(Peer::new(Zeilen(aus_tx, Vec::new())));
        spawn_reader_limited(BufReader::new(Kanal(ein_rx, Vec::new())), &peer, None, 64);
        let peer2 = peer.clone();
        let wartend = std::thread::spawn(move || peer2.request("a", json!({}), None));
        aus_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        // No newline, ever: only the cap ends this line.
        ein_tx.send(vec![b'x'; 65]).unwrap();
        assert_eq!(wartend.join().unwrap(), Err(RpcError::Closed));
        assert_eq!(
            peer.request("b", json!({}), Some(Duration::from_secs(30))),
            Err(RpcError::Closed)
        );
    }

    /// The cap counts the line break, and a line at the cap is still delivered.
    #[test]
    fn line_at_the_cap_is_read() {
        let mut input = BufReader::new(&b"12345\n123456\nabc"[..]);
        let mut buf = Vec::new();
        assert!(read_bounded_line(&mut input, &mut buf, 6).unwrap());
        assert_eq!(buf, b"12345\n");
        let err = read_bounded_line(&mut input, &mut buf, 6).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        // The unterminated rest at the end of the input is a line too.
        let mut input = BufReader::new(&b"abc"[..]);
        assert!(read_bounded_line(&mut input, &mut buf, 6).unwrap());
        assert_eq!(buf, b"abc");
        assert!(!read_bounded_line(&mut input, &mut buf, 6).unwrap());
    }

    /// With a bounded inbound queue a flooding peer blocks the reader instead
    /// of growing the queue: a response behind the flood is not delivered until
    /// the queue is drained, and then every message arrives in order.
    #[test]
    fn full_inbound_queue_holds_the_reader_back() {
        let (ein_tx, ein_rx) = channel();
        let (aus_tx, aus_rx) = channel();
        let (inbound, inbox) = std::sync::mpsc::sync_channel(2);
        let peer = Arc::new(Peer::new(Zeilen(aus_tx, Vec::new())));
        spawn_reader(
            BufReader::new(Kanal(ein_rx, Vec::new())),
            &peer,
            Some(inbound),
        );
        let peer2 = peer.clone();
        let wartend = std::thread::spawn(move || peer2.request("a", json!({}), None));
        let id = aus_rx.recv_timeout(Duration::from_secs(10)).unwrap()["id"].clone();

        let mut input: Vec<u8> = (0..6)
            .flat_map(|n| zeile(json!({"jsonrpc": "2.0", "method": "x", "params": n})))
            .collect();
        input.extend(zeile(json!({"jsonrpc": "2.0", "id": id, "result": "ok"})));
        ein_tx.send(input).unwrap();

        // Two messages fit, the third blocks the reader in `send`.
        std::thread::sleep(Duration::from_millis(300));
        assert!(!wartend.is_finished(), "reader ran past a full queue");

        let seen: Vec<i64> = (0..6)
            .map(|_| {
                let msg = inbox.recv_timeout(Duration::from_secs(10)).unwrap();
                msg["params"].as_i64().unwrap()
            })
            .collect();
        assert_eq!(seen, [0, 1, 2, 3, 4, 5]);
        assert_eq!(wartend.join().unwrap(), Ok(json!("ok")));
    }

    /// Output whose reply lines (they carry `result`) block until the test
    /// releases them, like a full pipe the other side does not read.
    struct GatedReplies {
        gate: Receiver<()>,
        lines: Sender<Value>,
        buf: Vec<u8>,
    }
    impl Write for GatedReplies {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(buf);
            while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Value = serde_json::from_slice(&self.buf[..=pos]).unwrap();
                self.buf.drain(..=pos);
                if line.get("result").is_some() {
                    let _ = self.gate.recv();
                }
                let _ = self.lines.send(line);
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A reply write that blocks never stops the reader: the response to the
    /// own request behind the answered request is still delivered, and the
    /// reply follows once the output drains.
    #[test]
    fn blocked_reply_write_does_not_stop_the_reader() {
        let (input_tx, input_rx) = channel();
        let (lines_tx, lines) = channel();
        let (release, gate) = channel();
        let peer = Arc::new(Peer::new(GatedReplies {
            gate,
            lines: lines_tx,
            buf: Vec::new(),
        }));
        spawn_answering_reader(BufReader::new(Kanal(input_rx, Vec::new())), &peer, |msg| {
            Some(result_msg(&msg["id"], json!({})))
        });
        let caller = peer.clone();
        let call = std::thread::spawn(move || {
            caller.request("a", json!({}), Some(Duration::from_secs(10)))
        });
        let request = lines.recv_timeout(Duration::from_secs(10)).unwrap();

        let mut input = zeile(json!({"jsonrpc": "2.0", "id": 7, "method": "ping"}));
        input.extend(zeile(result_msg(&request["id"], json!("ok"))));
        input_tx.send(input).unwrap();
        assert_eq!(call.join().unwrap(), Ok(json!("ok")));

        release.send(()).unwrap();
        assert_eq!(
            lines.recv_timeout(Duration::from_secs(10)).unwrap(),
            result_msg(&json!(7), json!({}))
        );
    }

    #[test]
    fn initialized_notification_reports_the_writers_io_error() {
        struct FailingWriter;
        impl Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(32))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let peer = Peer::new(FailingWriter);
        spawn_answering_reader(io::empty(), &peer, |_| None);
        let msg = notification("notifications/initialized", json!({}));
        let err = peer
            .send_with_confirmation(&msg, Some(Duration::from_secs(5)))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(32));
    }

    #[test]
    fn notification_confirmation_times_out_behind_a_blocked_reply() {
        let (release, gate) = channel();
        let (lines, _output) = channel();
        let peer = Peer::new(GatedReplies {
            gate,
            lines,
            buf: Vec::new(),
        });
        spawn_answering_reader(io::empty(), &peer, |_| None);
        peer.send(&result_msg(&json!(1), json!({}))).unwrap();
        let msg = notification("notifications/initialized", json!({}));
        let err = peer
            .send_with_confirmation(&msg, Some(Duration::from_millis(50)))
            .unwrap_err();
        release.send(()).unwrap();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn stalled_prompt_write_respects_deadlines_and_skips_expired_requests() {
        struct StalledPipe {
            started: Option<Sender<()>>,
            release: Receiver<()>,
            output: Zeilen,
        }
        impl Write for StalledPipe {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if let Some(started) = self.started.take() {
                    started.send(()).unwrap();
                    self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.output.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let (_input, incoming) = channel();
        let (started, writing) = channel();
        let (release, gate) = channel();
        let (output, lines) = channel();
        let peer = Arc::new(Peer::new(StalledPipe {
            started: Some(started),
            release: gate,
            output: Zeilen(output, Vec::new()),
        }));
        spawn_answering_reader(BufReader::new(Kanal(incoming, Vec::new())), &peer, |_| None);
        let caller = peer.clone();
        let prompt = std::thread::spawn(move || {
            caller.request_interruptible(
                "prompts/get",
                json!({"name":"x".repeat(1024 * 1024)}),
                Some(Duration::from_millis(500)),
                None,
                |id, _| {
                    caller
                        .send(&notification(
                            "notifications/cancelled",
                            json!({"requestId":id}),
                        ))
                        .unwrap();
                },
            )
        });
        writing.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            peer.request("tools/list", json!({}), Some(Duration::from_millis(100))),
            Err(RpcError::Timeout)
        );
        assert_eq!(prompt.join().unwrap(), Err(RpcError::Timeout));
        peer.close();
        release.send(()).unwrap();
        assert_eq!(
            lines.recv_timeout(Duration::from_secs(3)).unwrap()["method"],
            "prompts/get"
        );
        assert_eq!(
            lines.recv_timeout(Duration::from_secs(3)).unwrap()["method"],
            "notifications/cancelled"
        );
        assert_eq!(
            lines.recv_timeout(Duration::from_secs(3)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn cancellation_removes_only_its_waiter_and_ignores_the_late_reply() {
        let (peer, input, output) = leitung();
        let cancel = crate::new_cancel();
        let call = {
            let peer = peer.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                let mut interrupted = None;
                let result = peer.request_interruptible(
                    "first",
                    json!({}),
                    Some(Duration::from_secs(10)),
                    Some(&cancel),
                    |id, reason| interrupted = Some((id, reason.to_string())),
                );
                (result, interrupted)
            })
        };
        let first = output.recv_timeout(Duration::from_secs(5)).unwrap();
        let other = peer.clone();
        let second = std::thread::spawn(move || {
            other.request("second", json!({}), Some(Duration::from_secs(10)))
        });
        let next = output.recv_timeout(Duration::from_secs(5)).unwrap();
        cancel.store(true, Ordering::SeqCst);
        let (result, interrupted) = call.join().unwrap();
        assert_eq!(result, Err(RpcError::Cancelled));
        let (id, reason) = interrupted.unwrap();
        assert_eq!(first["id"], id);
        assert_eq!(reason, "cancelled");
        assert_eq!(peer.pending.lock().unwrap().waiters.len(), 1);
        for (request, answer) in [(first, "late"), (next, "ok")] {
            let response = result_msg(&request["id"], json!(answer));
            input.send(zeile(response)).unwrap();
        }
        assert_eq!(second.join().unwrap(), Ok(json!("ok")));
    }
}
