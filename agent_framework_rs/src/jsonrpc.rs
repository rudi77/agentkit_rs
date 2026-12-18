//! JSON-RPC 2.0 über eine Leitung mit einer Nachricht je Zeile — die
//! gemeinsame Mechanik von `acp.rs` (Agent für Editoren), `mcp.rs`
//! (MCP-Client) und `mcp_server.rs` (MCP-Server).
//!
//! Synchron: Schreiben unter einem Lock, eigene Anfragen warten über einen
//! Kanal auf ihre Antwort, die ein Lese-Thread ihnen zustellt. Keine
//! async-Runtime — dasselbe Muster wie überall im Crate.
//!
//! Die Nachrichten bauen immer dieselben Schlüssel; die Reihenfolge auf dem
//! Draht ergibt sich aus `serde_json` (ohne `preserve_order` alphabetisch).

use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
}

/// Die eine Seite einer JSON-RPC-Leitung: schreibt (unter einem Lock, weil
/// mehrere Threads senden dürfen) und stellt eigene Anfragen.
pub(crate) struct Peer {
    out: Mutex<Box<dyn Write + Send>>,
    next_id: AtomicU64,
    /// Geteilt mit dem Lese-Thread — nur das, nicht der ganze `Peer`: hielte
    /// der Lese-Thread den Schreiber am Leben, sähe ein Kindprozess nach dem
    /// Verwerfen des Clients nie das Ende seiner Eingabe.
    pending: Arc<Mutex<Pending>>,
}

impl Peer {
    pub(crate) fn new(out: impl Write + Send + 'static) -> Self {
        Peer {
            out: Mutex::new(Box::new(out)),
            next_id: AtomicU64::new(1),
            pending: Arc::default(),
        }
    }

    pub(crate) fn send(&self, msg: &Value) -> io::Result<()> {
        write_line(&mut *self.out.lock().unwrap(), msg)
    }

    /// Die `id`, die die nächste eigene Anfrage bekommt.
    pub(crate) fn next_id(&self) -> u64 {
        self.next_id.load(Ordering::SeqCst)
    }

    /// Eine eigene Anfrage — blockiert bis zur Antwort mit derselben `id`,
    /// höchstens aber `frist` (gemessen ab dem Senden; `None` wartet, bis die
    /// Leitung endet).
    pub(crate) fn request(
        &self,
        method: &str,
        params: Value,
        frist: Option<Duration>,
    ) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = channel();
        {
            let mut pending = self.pending.lock().unwrap();
            if pending.closed {
                return Err(RpcError::Closed);
            }
            pending.waiters.insert(id, tx);
        }
        if self.send(&request_msg(id, method, params)).is_err() {
            self.pending.lock().unwrap().waiters.remove(&id);
            return Err(RpcError::Closed);
        }
        let antwort = match frist {
            None => rx.recv().map_err(|_| RpcError::Closed)?,
            Some(frist) => match rx.recv_timeout(frist) {
                Ok(antwort) => antwort,
                Err(RecvTimeoutError::Timeout) => {
                    // Austragen, damit eine späte Antwort ins Leere geht statt
                    // an einen Kanal, den niemand mehr liest.
                    self.pending.lock().unwrap().waiters.remove(&id);
                    return Err(RpcError::Timeout);
                }
                Err(RecvTimeoutError::Disconnected) => return Err(RpcError::Closed),
            },
        };
        match antwort.get("error") {
            Some(e) => Err(RpcError::Remote(e.clone())),
            None => Ok(antwort.get("result").cloned().unwrap_or(Value::Null)),
        }
    }
}

/// Longest accepted line, including its line break. Real messages are far
/// smaller (a large tool result is the biggest); the cap only stops a peer that
/// never sends a newline from growing the line buffer until the process dies.
const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Reads the next line into `buf` (cleared first, line break kept). `Ok(false)`
/// at the end of the input, `InvalidData` when the line is longer than `max`
/// bytes — at most `max + 1` bytes are ever buffered.
fn read_bounded_line(input: &mut impl BufRead, buf: &mut Vec<u8>, max: usize) -> io::Result<bool> {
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
/// waits; requests and notifications of the other side go to `inbound`, without
/// `inbound` they are dropped. Invalid lines are skipped. A bounded `inbound`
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
    mut input: impl BufRead + Send + 'static,
    peer: &Peer,
    inbound: Option<SyncSender<Value>>,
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
            let Ok(msg) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if msg.get("method").is_none() {
                if let Some(id) = msg["id"].as_u64() {
                    let waiter = pending.lock().unwrap().waiters.remove(&id);
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(msg);
                    }
                }
                continue;
            }
            if let Some(inbound) = &inbound {
                if inbound.send(msg).is_err() {
                    break;
                }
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
}
