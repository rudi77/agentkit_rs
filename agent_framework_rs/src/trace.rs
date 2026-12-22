//! Trace — der Ereignisstrom eines Laufs als NDJSON-Datei.
//!
//! Der [`crate::EventBus`] ist schon der Kanal, auf dem alles zusammenläuft:
//! Haupt-Agent, Sub-Agenten (`task`) und Schwarm-Mitglieder publizieren in
//! denselben Bus, getaggt über `AgentEvent::source`. Es fehlte nur der *Sink*:
//! ein Schreiber, der diesen Strom haltbar macht, damit ein Lauf nachträglich
//! (und von einem zweiten Prozess aus live) betrachtet werden kann.
//!
//! Eine Zeile je Ereignis, dieselbe Form für ALLE Zeilen — auch für
//! Zusatz-Datensätze wie den Kontext-Schnappschuss, die als
//! [`crate::EventData::Structured`] geschrieben werden:
//!
//! ```json
//! {"schema_version":"1","seq":1,"at_ms":1690000000000,"task_id":-1,"source":"","etype":"tool_call","data":{"tool_call":{"name":"read_file","args":{}}}}
//! {"schema_version":"1","seq":2,"at_ms":1690000000123,"task_id":-1,"source":"","etype":"structured","data":{"structured":{"kind":"context_snapshot","payload":{}}}}
//! ```
//!
//! Zeilenform und Robustheit folgen `agentkit_work/src/store/journal.rs`:
//! `schema_version` in jeder Zeile, `write_all` + `flush` je Zeile, eine
//! abgeschnittene letzte Zeile ist das erwartbare Muster eines mitten im
//! Schreiben gestorbenen Prozesses und Sache des Lesers.
//!
//! **Sicherheit.** Ein Trace enthält alles, was der Agent gelesen und
//! geschrieben hat: Dateiinhalte, Shell-Ausgaben, Modellantworten. In einem
//! Repo mit `.env` also potenziell Secrets im Klartext. Deshalb entsteht er
//! NUR auf ausdrückliche Anforderung (`--trace DIR`), [`TraceWriter::create`]
//! legt neben der Datei eine `.gitignore` mit `*` an, und beim Anlegen warnt
//! [`TraceWriter::create`] auf stderr. Bewusst KEINE Redaktion: ein Filter, dem
//! man vertraut, ist gefährlicher als eine ehrliche Warnung.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

use crate::events::{AgentEvent, TEXT_DELTA};
use crate::memory::truncate;

/// Version des Zeilenformats — steht in jeder Zeile, damit ein Leser eine
/// unbekannte Version erkennen kann, statt sie stillschweigend falsch zu deuten.
pub const SCHEMA_VERSION: &str = "1";

/// Ab dieser Länge (Zeichen) wird ein einzelner Text im Trace gekürzt.
///
/// Ein Trace darf nicht größer werden als das Repo, das er beobachtet: ein
/// einziges `read_file` auf eine große Datei landet sonst vollständig als
/// Tool-Ergebnis in der Zeile — und gleich noch einmal im nächsten
/// Kontext-Schnappschuss. Gekürzt wird mit Vermerk der Originalgröße
/// ([`truncate`]), nie stillschweigend.
pub const MAX_TEXT_CHARS: usize = 8_000;

/// Eine Trace-Zeile. Alle Zeilen haben dieselbe Form — ein Zusatz-Datensatz ist
/// nichts anderes als ein Ereignis mit [`crate::EventData::Structured`].
#[derive(Serialize)]
struct TraceLine<'a> {
    /// Nur in der stream-json-Zeile ([`stream_json_line`]) gesetzt und dort
    /// gleich `etype` — der Name, unter dem Skripte den Ereignistyp schon immer
    /// lesen. Die Trace-Datei trägt das Feld nicht.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    typ: Option<&'a str>,
    schema_version: &'static str,
    seq: u64,
    at_ms: u64,
    task_id: i64,
    source: &'a str,
    /// Weggelassen, wenn leer — nur Tool-Ereignisse tragen sie, und eine Zeile
    /// je Schritt soll nicht um ein leeres Feld wachsen.
    #[serde(skip_serializing_if = "str::is_empty")]
    call_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<u64>,
    /// Only on `token_usage`: the model that used the tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    etype: &'a str,
    data: Value,
}

/// Datei und Zähler unter EINEM Lock: so ist `seq` garantiert die Reihenfolge
/// der Zeilen in der Datei und nicht bloß die Reihenfolge der Aufrufe.
struct Inner {
    file: File,
    seq: u64,
}

/// Schreibt den Ereignisstrom eines Laufs als NDJSON.
///
/// `Send + Sync`, weil er am [`crate::EventBus`] hängt: `publish` kommt aus dem
/// Agent-Thread, aus Sub-Agenten-Threads und aus Schwarm-Actor-Threads.
pub struct TraceWriter {
    path: PathBuf,
    inner: Mutex<Inner>,
}

fn create_trace(dir: &Path, start: u64) -> io::Result<(PathBuf, File)> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Without delete sharing, cleanup cannot unlink a live trace between viewer polls.
        const FILE_SHARE_READ_WRITE: u32 = 0x3;
        options.share_mode(FILE_SHARE_READ_WRITE);
    }
    // Keep the existing filename format even when several runs start in one millisecond.
    for stamp in start..start.saturating_add(128) {
        let path = dir.join(format!("trace-{}-{stamp}.jsonl", std::process::id()));
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "No free trace filename",
    ))
}

impl TraceWriter {
    /// Create a separate trace for each run, with owner-only access on Unix.
    /// On Windows the trace cannot be deleted or renamed until the writer closes.
    /// Warn on stderr about sensitive content and add a wildcard `.gitignore`
    /// only if there is no existing ignore file.
    pub fn create(dir: &Path) -> std::io::Result<TraceWriter> {
        std::fs::create_dir_all(dir)?;
        // Never truncate an existing ignore file or follow a dangling symlink.
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(".gitignore"))
        {
            Ok(mut file) => file.write_all(b"*\n")?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let (path, file) = create_trace(dir, now_ms())?;
        eprintln!(
            "[WARN] Trace aktiv: {} — die Datei enthält ALLES, was der Agent liest und \
             schreibt (Dateiinhalte, Shell-Ausgaben, Modellantworten), also möglicherweise \
             auch Geheimnisse. Sie wird nicht redigiert.",
            path.display()
        );
        Ok(TraceWriter {
            path,
            inner: Mutex::new(Inner { file, seq: 0 }),
        })
    }

    /// Pfad der geschriebenen Datei (für Meldungen und Tests).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append and flush one line. Report failures on stderr so a full disk
    /// cannot interrupt the run.
    ///
    /// Skip per-token `text_delta` lines because the final answer and context
    /// snapshot already contain that text. Keep `thinking_delta` because no
    /// other event records it. The usual [`MAX_TEXT_CHARS`] limit applies.
    pub fn write_event(&self, ev: &AgentEvent) {
        if ev.etype == TEXT_DELTA {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.seq += 1;
        let Some(json) = line_json(inner.seq, ev, false) else {
            return;
        };
        if let Err(e) = writeln!(inner.file, "{json}").and_then(|()| inner.file.flush()) {
            eprintln!(
                "[WARN] Trace nicht schreibbar ({}): {e}",
                self.path.display()
            );
        }
    }
}

/// Die eine Stelle, an der aus einem Ereignis eine Zeile wird — für die
/// Trace-Datei (`stream == false`: Texte gekürzt, kein `type`) und für
/// `--format stream-json` (`stream == true`: ungekürzt, mit `type`).
fn line_json(seq: u64, ev: &AgentEvent, stream: bool) -> Option<String> {
    // Keep the dedicated wire format for both trace readers and stream-json.
    let data = match ev.thinking_text() {
        Some(text) => Ok(serde_json::json!({ (crate::THINKING_DELTA): text })),
        None => serde_json::to_value(&ev.data),
    };
    let mut data = match data {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[WARN] Ereignis nicht serialisierbar: {e}");
            return None;
        }
    };
    if !stream {
        shorten(&mut data);
    }
    let line = TraceLine {
        typ: stream.then_some(ev.etype),
        schema_version: SCHEMA_VERSION,
        seq,
        at_ms: now_ms(),
        task_id: ev.task_id,
        source: &ev.source,
        call_id: &ev.call_id,
        duration_ms: ev.duration_ms,
        run_id: ev.run_id,
        model: ev.model.as_deref(),
        etype: ev.etype,
        data,
    };
    match serde_json::to_string(&line) {
        Ok(json) => Some(json),
        Err(e) => {
            eprintln!("[WARN] Ereignis-Zeile nicht serialisierbar: {e}");
            None
        }
    }
}

/// Ein Ereignis als Zeile für `--format stream-json`: die Trace-Zeile mit
/// allen ihren Feldern, zusätzlich `type` (gleich `etype`), ungekürzt und auch
/// für `text_delta` — wer live mitliest, will die Tokens. `seq` zählt der
/// Aufrufer, weil er auch die Reihenfolge der Ausgabe bestimmt.
pub fn stream_json_line(seq: u64, ev: &AgentEvent) -> Option<String> {
    line_json(seq, ev, true)
}

/// Kürzt jeden zu langen String im Ereignis rekursiv — mit Vermerk der
/// gekürzten Zeichenzahl ([`truncate`]).
///
/// Rekursiv über den serialisierten [`Value`] statt je `EventData`-Variante:
/// zu lange Texte stecken nicht nur im Tool-Ergebnis, sondern auch in
/// Tool-Argumenten, in der finalen Antwort und in den Nachrichten eines
/// Kontext-Schnappschusses. Eine Stelle statt fünf, und eine neue
/// `EventData`-Variante ist automatisch mit abgedeckt.
///
/// An Ort und Stelle statt neu gebaut: der Normalfall ist „nichts zu kürzen",
/// und der soll keine Kopie jedes Objekts und jeder Liste kosten. Die
/// Byte-Länge ist die Vorprüfung — sie ist nie kleiner als die Zeichenzahl, ein
/// kurzer String erspart sich damit den O(n)-Lauf über `chars()`.
fn shorten(value: &mut Value) {
    match value {
        Value::String(s) if s.len() > MAX_TEXT_CHARS && s.chars().count() > MAX_TEXT_CHARS => {
            *s = truncate(s, MAX_TEXT_CHARS);
        }
        Value::Array(items) => items.iter_mut().for_each(shorten),
        Value::Object(map) => map.iter_mut().for_each(|(_, v)| shorten(v)),
        _ => {}
    }
}

/// Aktuelle Unix-Zeit in Millisekunden.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{EventData, TOOL_RESULT};

    #[cfg(windows)]
    #[test]
    fn active_trace_stays_readable_during_cleanup() {
        let (path, mut file) = create_trace(&std::env::temp_dir(), now_ms()).unwrap();
        file.write_all(b"{}\n").unwrap();
        assert!(std::fs::remove_file(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{}\n");
        drop(file);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn simultaneous_traces_are_private_and_preserve_existing_files() {
        use std::hash::BuildHasher;
        let nonce = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
        let dir = std::env::temp_dir().join(format!("agentkit-trace-test-{nonce:x}"));
        std::fs::create_dir(&dir).unwrap();
        let ignore = dir.join(".gitignore");
        std::fs::write(&ignore, "keep").unwrap();
        let existing = dir.join(format!("trace-{}-42.jsonl", std::process::id()));
        std::fs::write(&existing, "original").unwrap();
        let open = || create_trace(&dir, 42).unwrap().0;
        let (first, second) = std::thread::scope(|s| {
            let other = s.spawn(open);
            (open(), other.join().unwrap())
        });
        assert_ne!(first, second);
        assert_ne!(first, existing);
        assert_ne!(second, existing);
        assert_eq!(std::fs::read_to_string(existing).unwrap(), "original");
        let trace = TraceWriter::create(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(ignore).unwrap(), "keep");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(trace.path().metadata().unwrap().mode() & 0o177, 0);
        }
        drop(trace);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn ergebnis(text: &str) -> AgentEvent {
        AgentEvent::with_meta(
            TOOL_RESULT,
            EventData::ToolResult {
                name: "read_file".to_string(),
                result: text.to_string(),
            },
            7,
            "delegate:Wien".to_string(),
        )
    }

    /// Die stream-json-Zeile ist die Trace-Zeile plus `type`: ein Skript, das
    /// bisher `type`/`source`/`data` las, findet sie weiter, und ein Leser des
    /// Trace-Formats findet alle seine Felder.
    #[test]
    fn stream_zeile_ist_die_trace_zeile_plus_type() {
        let ev = ergebnis("Inhalt");
        let strom: Value = serde_json::from_str(&stream_json_line(3, &ev).unwrap()).unwrap();
        let mut trace: Value = serde_json::from_str(&line_json(3, &ev, false).unwrap()).unwrap();

        assert_eq!(strom["type"], TOOL_RESULT);
        assert!(
            trace.get("type").is_none(),
            "die Trace-Datei bleibt, wie sie ist"
        );
        assert_eq!(strom["schema_version"], SCHEMA_VERSION);
        assert_eq!(strom["seq"], 3);
        assert_eq!(strom["task_id"], 7);
        assert_eq!(strom["source"], "delegate:Wien");
        assert_eq!(strom["etype"], TOOL_RESULT);
        assert_eq!(strom["data"]["tool_result"]["result"], "Inhalt");

        // Bis auf `type` und die Uhrzeit sind beide Zeilen gleich.
        let mut ohne_type = strom.clone();
        ohne_type.as_object_mut().unwrap().remove("type");
        trace["at_ms"] = ohne_type["at_ms"].clone();
        assert_eq!(ohne_type, trace);
    }

    /// Wer live mitliest, bekommt die Tokens und den ganzen Text — gekürzt und
    /// ohne `text_delta` ist nur die Datei.
    #[test]
    fn stream_zeile_ist_ungekuerzt_und_kennt_text_delta() {
        let riesig = "x".repeat(MAX_TEXT_CHARS * 2);
        let strom: Value =
            serde_json::from_str(&stream_json_line(1, &ergebnis(&riesig)).unwrap()).unwrap();
        assert_eq!(strom["data"]["tool_result"]["result"], riesig.as_str());

        let delta = AgentEvent::new(TEXT_DELTA, EventData::TextDelta("To".to_string()));
        let strom: Value = serde_json::from_str(&stream_json_line(2, &delta).unwrap()).unwrap();
        assert_eq!(strom["type"], TEXT_DELTA);
    }

    /// Thinking is kept in the file, unlike `text_delta`: no other line holds it.
    #[test]
    fn thinking_delta_is_written() {
        use std::hash::BuildHasher;
        let nonce = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
        let dir = std::env::temp_dir().join(format!("agentkit-trace-thinking-{nonce:x}"));
        let trace = TraceWriter::create(&dir).unwrap();
        let event = AgentEvent::new(
            crate::THINKING_DELTA,
            EventData::thinking_delta("hm".to_string()),
        );
        let live: Value = serde_json::from_str(&stream_json_line(1, &event).unwrap()).unwrap();
        assert_eq!(live["type"], "thinking_delta");
        assert_eq!(live["data"]["thinking_delta"], "hm");
        trace.write_event(&event);
        let text = std::fs::read_to_string(trace.path()).unwrap();
        let line: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(line["etype"], crate::events::THINKING_DELTA);
        assert_eq!(line["data"]["thinking_delta"], "hm");
        drop(trace);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
