//! JSON Lines audit log, one [`WorkEvent`] or checkpoint per line.
//!
//! The events expose the history of the run for inspection and debugging.
//!
//! ```json
//! {"schema_version":"1","seq":42,"at":1690000000000,"event":{"kind":"work_item_claimed", …}}
//! {"schema_version":"1","seq":43,"at":1690000000123,"snapshot":{ "...WorkState..." }}
//! ```
//!
//! A checkpoint appends a full state without erasing the audit trail.
//! Opening a journal validates every line, but only the last snapshot and
//! subsequent events are needed for replay. Only compaction rewrites history.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::state::WorkState;

/// Version des Zeilenformats. Wird bei JEDER Zeile geschrieben und beim Lesen
/// geprüft: eine unbekannte Version ist ein harter Fehler, kein stilles Ignorieren.
pub const SCHEMA_VERSION: &str = "1";

/// Dateiname des Journals innerhalb des Projektverzeichnisses.
pub const JOURNAL_FILE: &str = "work.jsonl";

/// Write side of one line. Borrows its payload: a snapshot line used to clone
/// the whole `WorkState` just to serialize it. The field order is the journal's
/// line format.
#[derive(Serialize)]
struct EventLine<'a> {
    schema_version: &'static str,
    seq: u64,
    at: u64,
    event: &'a WorkEvent,
}

#[derive(Serialize)]
struct SnapshotLine<'a> {
    schema_version: &'static str,
    seq: u64,
    at: u64,
    snapshot: &'a WorkState,
}

/// Read side: a line carries an `event` or a `snapshot` next to the shared
/// header. Parsed in one pass, without building a `serde_json::Value` first.
#[derive(Deserialize)]
struct ParsedLine {
    schema_version: String,
    seq: u64,
    #[serde(rename = "at")]
    _at: u64,
    event: Option<WorkEvent>,
    #[serde(default, deserialize_with = "present_snapshot")]
    snapshot: Option<WorkState>,
}

// A missing snapshot allows an event. An explicit null is a corrupt
// checkpoint, even if the same line also includes a valid event.
fn present_snapshot<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<WorkState>, D::Error> {
    WorkState::deserialize(d).map(Some)
}

/// Eine geparste Zeile — entweder ein Ereignis oder ein Snapshot.
enum Line {
    Event(u64, WorkEvent),
    Snapshot(u64, WorkState),
}

#[derive(Default)]
struct Replay {
    lines: u64,
    pending: Vec<Line>,
    truncate_at: Option<u64>,
    needs_newline: bool,
}

// Check even superseded records for corruption. A checkpoint replaces the
// replay prefix, so those decoded records can be dropped immediately.
fn read_replay(path: &Path, mut input: impl BufRead) -> Result<Replay, WorkError> {
    let io_error = |e| WorkError::Io(format!("{}: {e}", path.display()));
    let mut replay = Replay::default();
    let mut raw = String::new();
    let mut offset = 0u64;
    let mut number = 0u64;
    loop {
        raw.clear();
        let bytes = input.read_line(&mut raw).map_err(io_error)?;
        if bytes == 0 {
            break;
        }
        let start = offset;
        offset += bytes as u64;
        number += 1;
        replay.needs_newline = !raw.ends_with('\n');
        if raw.trim().is_empty() {
            continue;
        }
        match parse_line(&raw) {
            Ok(line) => {
                replay.lines += 1;
                if matches!(line, Line::Snapshot(..)) {
                    replay.pending.clear();
                }
                replay.pending.push(line);
            }
            Err(LineError::Truncated(msg)) if input.fill_buf().map_err(io_error)?.is_empty() => {
                eprintln!(
                    "agentkit-work: discarding incomplete final line in {}: {msg}",
                    path.display()
                );
                replay.truncate_at = Some(start);
                break;
            }
            Err(LineError::Truncated(msg)) | Err(LineError::Broken(msg)) => {
                return Err(WorkError::Journal(format!(
                    "{}, line {number}: {msg}",
                    path.display()
                )));
            }
        }
    }
    Ok(replay)
}

pub(crate) struct Journal {
    path: PathBuf,
    /// Lazy: wird beim ersten Anhängen geöffnet und fürs Neuschreiben wieder
    /// geschlossen (unter Windows lässt sich sonst nicht darüber umbenennen).
    file: Option<File>,
    lines: u64,
    /// File size as replayed by `open`, after the tail repair. 0 when no file
    /// existed. The compaction threshold reads this, never a second
    /// `metadata` call, so it always measures the journal that was replayed.
    replayed_bytes: u64,
}

impl Journal {
    /// Öffnet (oder legt an) das Journal und spielt es zu einem [`WorkState`]
    /// ab: die letzte Snapshot-Zeile als Basis, danach alle folgenden
    /// Ereignis-Zeilen. Eine fehlende Datei ist kein Fehler — frisches Projekt.
    ///
    /// Der dritte Rückgabewert ist die Anzahl der Ereignis-Zeilen, die
    /// tatsächlich über `apply` eingespielt wurden (also NICHT die
    /// Gesamtzeilenzahl) — reine Beobachtungs-Naht für Tests, die belegen
    /// wollen, dass das Öffnen nach einem Checkpoint nicht mehr die gesamte
    /// Journal-Historie erneut anwendet (siehe Moduldoku).
    ///
    /// Legt bei Bedarf das Projektverzeichnis an und „repariert" eine
    /// abgeschnittene letzte Zeile auf der Platte (siehe [`Self::open_impl`])
    /// — beides Schreibwirkungen, die nur der SCHREIBENDE Pfad
    /// (`WorkStore::open`, hinter der Sperrdatei) auslösen darf. Der
    /// sperrfreie Lesepfad ist [`Journal::open_read_only`].
    pub fn open(path: &Path) -> Result<(Self, WorkState, u64), WorkError> {
        Self::open_impl(path, true)
    }

    /// Sperrfreier Lesepfad (Befund 0 der Handprobe): spielt das Journal
    /// GENAUSO ab wie [`Self::open`], löst dabei aber KEINE Schreibwirkung
    /// auf der Platte aus — weder legt es das Projektverzeichnis an, noch
    /// überschreibt es eine abgeschnittene letzte Zeile. Ein Leser darf die
    /// Journal-Datei nie verändern, während möglicherweise noch ein
    /// Schreiber mitten in einem `append` steckt: genau dieser Fall (eine
    /// syntaktisch unvollständige letzte Zeile) wird trotzdem GENAUSO
    /// toleriert wie beim schreibenden Pfad — nur ausschließlich in der
    /// zurückgegebenen Projektion, nie auf der Platte. Gibt bewusst nur den
    /// [`WorkState`] zurück, nicht die `Journal`-Handle: der Aufrufer soll
    /// strukturell keine Möglichkeit haben, über diesen Weg später doch noch
    /// anzuhängen — es gibt schlicht keine `append`-Methode auf `WorkState`.
    pub fn open_read_only(path: &Path) -> Result<WorkState, WorkError> {
        let (_journal, state, _replayed) = Self::open_impl(path, false)?;
        Ok(state)
    }

    /// Only the writer may create directories or repair a torn journal tail.
    fn open_impl(
        path: &Path,
        allow_fs_mutation: bool,
    ) -> Result<(Self, WorkState, u64), WorkError> {
        if allow_fs_mutation {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| WorkError::Io(format!("{}: {e}", parent.display())))?;
                }
            }
        }

        let mut state = WorkState::default();
        let mut lines = 0u64;
        let mut replayed_bytes = 0u64;
        let mut events_replayed = 0u64;
        if path.exists() {
            let io_error = |e| WorkError::Io(format!("{}: {e}", path.display()));
            let file = File::open(path).map_err(io_error)?;
            // A live writer can keep appending while a read-only client parses.
            let len = file.metadata().map_err(io_error)?.len();
            let replay = read_replay(path, BufReader::new(file.take(len)))?;
            if allow_fs_mutation {
                // Truncate only the damaged suffix. A complete final record
                // without a newline needs a separator before the next append.
                if let Some(keep) = replay.truncate_at {
                    OpenOptions::new()
                        .write(true)
                        .open(path)
                        .and_then(|file| file.set_len(keep))
                        .map_err(io_error)?;
                } else if replay.needs_newline {
                    OpenOptions::new()
                        .append(true)
                        .open(path)
                        .and_then(|mut file| file.write_all(b"\n"))
                        .map_err(io_error)?;
                }
            }

            lines = replay.lines;
            replayed_bytes = match replay.truncate_at {
                Some(keep) => keep,
                None => len + u64::from(replay.needs_newline),
            };
            for line in replay.pending {
                match line {
                    Line::Snapshot(seq, snapshot) => {
                        state = snapshot;
                        state.seq = seq;
                    }
                    Line::Event(seq, event) => {
                        // Duplicate or out-of-order events cannot come from a single writer.
                        if seq <= state.seq {
                            return Err(WorkError::Journal(format!(
                                "{}: event with seq {seq} follows seq {}. Expected increasing IDs.",
                                path.display(),
                                state.seq
                            )));
                        }
                        state.apply(&event)?;
                        state.seq = seq;
                        events_replayed += 1;
                    }
                }
            }
        }

        Ok((
            Journal {
                path: path.to_path_buf(),
                file: None,
                lines,
                replayed_bytes,
            },
            state,
            events_replayed,
        ))
    }

    pub fn lines(&self) -> u64 {
        self.lines
    }

    pub fn replayed_bytes(&self) -> u64 {
        self.replayed_bytes
    }

    /// Hängt eine Ereignis-Zeile an und flusht. Erst wenn das geklappt hat,
    /// tauscht der Store den neuen Snapshot ein — ein fehlgeschlagener Commit
    /// hinterlässt keinen Zustand im Speicher (siehe `store/mod.rs::submit`).
    pub fn append(&mut self, seq: u64, at: u64, event: &WorkEvent) -> Result<(), WorkError> {
        let line = EventLine {
            schema_version: SCHEMA_VERSION,
            seq,
            at,
            event,
        };
        let json = serde_json::to_string(&line)
            .map_err(|e| WorkError::Journal(format!("nicht serialisierbar: {e}")))?;
        self.append_raw(json)
    }

    /// Hängt eine Snapshot-Zeile an — der Checkpoint selbst
    /// (`WorkStore::checkpoint`). Gleiche Zeilenform wie [`Journal::rewrite`]
    /// (eine `SnapshotLine`), aber über den Append-Writer statt Temp-Datei
    /// plus Rename: die Historie bleibt vollständig erhalten, nur der
    /// Replay-Startpunkt für das nächste [`Journal::open`] wandert auf diese
    /// Zeile. Ein früherer Entwurf nutzte hier `rewrite` und zerstörte damit
    /// bei JEDEM Checkpoint die Zeitleiste, die `agentkit work events`
    /// anzeigen soll — genau das behebt dieser eigene, anhängende Pfad.
    pub fn append_snapshot(
        &mut self,
        seq: u64,
        at: u64,
        state: &WorkState,
    ) -> Result<(), WorkError> {
        self.append_raw(snapshot_line(seq, at, state)?)
    }

    /// Gemeinsamer Kern von [`Journal::append`] und [`Journal::append_snapshot`]
    /// — beide unterscheiden sich nur in der serialisierten Zeile, nicht im
    /// Schreibvorgang selbst.
    fn append_raw(&mut self, json: String) -> Result<(), WorkError> {
        let path = self.path.clone();
        let file = self.writer()?;
        // Zeile UND Umbruch in EINEM Schreibvorgang: `writeln!` machte daraus
        // zwei, und ein Absturz dazwischen hinterließ eine vollständige Zeile
        // ohne Umbruch, an die das nächste `append` nahtlos anklebte.
        let mut line = json;
        line.push('\n');
        file.write_all(line.as_bytes())
            .and_then(|()| file.flush())
            .map_err(|e| WorkError::Io(format!("{}: {e}", path.display())))?;
        self.lines += 1;
        Ok(())
    }

    /// Writes one snapshot line (from [`snapshot_line`]) as the NEW journal —
    /// real compaction that gives up the history before it on purpose. Goes
    /// through a temp file plus rename, so a crash in between cannot destroy
    /// the old journal.
    ///
    /// The only place in the crate where journal history is lost, called
    /// only from `WorkStore::open` once the file is large enough and mostly
    /// superseded history (`REWRITE_MIN_BYTES`/`REWRITE_FACTOR`). The trade
    /// is deliberate: auditability (every line stays readable) against
    /// unbounded growth (a project running for years would never shrink its
    /// journal again). A normal checkpoint (`Journal::append_snapshot`)
    /// leaves the history untouched. Takes the serialized line because the
    /// caller already needed its size for the threshold.
    pub fn rewrite(&mut self, json: &str) -> Result<(), WorkError> {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| JOURNAL_FILE.to_string());
        // PID im Namen: zwei Prozesse auf derselben Datei sollen sich nicht die
        // Temp-Datei wegschreiben.
        let tmp = self
            .path
            .with_file_name(format!("{name}.tmp-{}", std::process::id()));
        {
            let mut file =
                File::create(&tmp).map_err(|e| WorkError::Io(format!("{}: {e}", tmp.display())))?;
            // Vor dem Umbenennen auf die Platte zwingen: das Rename ersetzt das
            // EINZIGE Journal — ohne `sync_all` könnte nach einem Stromausfall
            // der neue Name auf eine leere Datei zeigen, und anders als beim
            // Anhängen wäre dann nicht eine Zeile weg, sondern alles.
            file.write_all(format!("{json}\n").as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|e| WorkError::Io(format!("{}: {e}", tmp.display())))?;
        }
        // Altes Handle schließen, sonst schlägt das Umbenennen unter Windows fehl.
        self.file = None;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| WorkError::Io(format!("{}: {e}", self.path.display())))?;
        self.lines = 1;
        Ok(())
    }

    fn writer(&mut self) -> Result<&mut File, WorkError> {
        if self.file.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(|e| WorkError::Io(format!("{}: {e}", self.path.display())))?;
            self.file = Some(file);
        }
        Ok(self.file.as_mut().expect("gerade gesetzt"))
    }
}

/// One snapshot line without its newline — the shape of both a checkpoint
/// ([`Journal::append_snapshot`]) and a compacted journal ([`Journal::rewrite`]).
pub(crate) fn snapshot_line(seq: u64, at: u64, state: &WorkState) -> Result<String, WorkError> {
    let line = SnapshotLine {
        schema_version: SCHEMA_VERSION,
        seq,
        at,
        snapshot: state,
    };
    serde_json::to_string(&line).map_err(|e| WorkError::Journal(format!("not serializable: {e}")))
}

/// Zwei Fehlerklassen, damit das Öffnen sie unterschiedlich behandeln kann:
/// nur ein kaputtes JSON-Dokument gilt als "abgeschnitten" (toleriert auf der
/// letzten Zeile), eine erkannte aber inkompatible Zeile nie.
enum LineError {
    /// Syntaktisch kein vollständiges JSON — das Muster eines Absturzes
    /// mitten im `write`.
    Truncated(String),
    /// Gültiges JSON, aber inhaltlich falsch (unbekannte `schema_version`,
    /// fehlendes Feld, kaputtes Ereignis).
    Broken(String),
}

/// Parses one line in a single typed pass. Only a failed parse looks at the
/// header again, so that an unknown `schema_version` is reported as such even
/// when the rest of the line does not fit this version's types.
fn parse_line(raw: &str) -> Result<Line, LineError> {
    let parsed = match serde_json::from_str::<ParsedLine>(raw) {
        // Serde also accepts positional arrays for structs. Journal records
        // have always required a JSON object with a named schema version.
        Ok(parsed) if raw.trim_start().starts_with('{') => parsed,
        Ok(_) => return Err(LineError::Broken("expected a journal object".to_string())),
        Err(e) => return Err(line_error(raw, &e)),
    };
    if parsed.schema_version != SCHEMA_VERSION {
        return Err(unknown_version(&parsed.schema_version));
    }
    match parsed {
        ParsedLine {
            seq,
            snapshot: Some(snapshot),
            ..
        } => Ok(Line::Snapshot(seq, snapshot)),
        ParsedLine {
            seq,
            event: Some(event),
            ..
        } => Ok(Line::Event(seq, event)),
        _ => Err(LineError::Broken(
            "neither 'event' nor 'snapshot' present".to_string(),
        )),
    }
}

/// A typed parser can fail on a field before reaching a torn tail. Check
/// syntax separately on the error path only, before deciding to truncate.
fn line_error(raw: &str, parse_error: &serde_json::Error) -> LineError {
    let value = match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) => value,
        Err(e) => return LineError::Truncated(format!("not valid JSON: {e}")),
    };
    match value.get("schema_version").and_then(|v| v.as_str()) {
        Some(version) if version != SCHEMA_VERSION => unknown_version(version),
        Some(_) => LineError::Broken(parse_error.to_string()),
        None => LineError::Broken("field 'schema_version' missing".to_string()),
    }
}

fn unknown_version(found: &str) -> LineError {
    LineError::Broken(format!(
        "schema_version '{found}' unknown (expected '{SCHEMA_VERSION}')"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RunStatus, WorkRun};
    use serde_json::json;

    #[test]
    fn replay_keeps_only_the_last_checkpoint_and_its_tail() {
        let mut state = WorkState::default();
        let mut lines = Vec::new();
        let mut snapshot_records = 0;
        for n in 1..=32 {
            let event = WorkEvent::RunStarted {
                run: WorkRun {
                    id: format!("R-{n}"),
                    project_id: "sample".into(),
                    status: RunStatus::Running,
                    started_at_ms: 0,
                    completed_at_ms: None,
                    base_revision: None,
                    base_branch: None,
                    completion_reason: None,
                },
            };
            state.apply(&event).unwrap();
            state.seq = 2 * n;
            snapshot_records += state.record_count();
            let start = json!({"schema_version":"1", "seq": 2 * n - 1, "at":0, "event":event});
            let snap = json!({"schema_version":"1", "seq":state.seq, "at":0, "snapshot":state});
            lines.push(start.to_string());
            lines.push(snap.to_string());
        }
        let event = WorkEvent::CheckpointCreated { seq: 65, at_ms: 0 };
        let tail = json!({"schema_version":"1", "seq":65, "at":0, "event":event});
        lines.push(tail.to_string());

        let data = lines.join("\n");
        let replay = read_replay(Path::new(JOURNAL_FILE), data.as_bytes()).unwrap();
        assert_eq!(snapshot_records, 528);
        assert_eq!(replay.lines, 65);
        let [Line::Snapshot(64, last), Line::Event(65, _)] = replay.pending.as_slice() else {
            panic!("expected only the final checkpoint and one event");
        };
        assert_eq!(last.record_count(), 32);
        assert_eq!(last, &state);
        assert!(replay.needs_newline);
    }

    #[test]
    fn truncated_tail_starts_after_all_valid_bytes_including_blank_lines() {
        let event = WorkEvent::CheckpointCreated { seq: 1, at_ms: 0 };
        let line = json!({"schema_version":"1", "seq":1, "at":0, "event":event, "note":"é"});
        let valid = format!("{line}\r\n \r\n");
        let data = format!("{valid}{{");
        let replay = read_replay(Path::new(JOURNAL_FILE), data.as_bytes()).unwrap();
        assert_eq!(replay.lines, 1);
        assert_eq!(replay.truncate_at, Some(valid.len() as u64));
    }

    #[test]
    fn a_later_checkpoint_cannot_hide_a_corrupt_snapshot() {
        let state = WorkState::default();
        let valid = json!({"schema_version":"1", "seq":2, "at":0, "snapshot":state});
        let broken = json!({"schema_version":"1", "seq":1, "at":0, "snapshot":{}});
        let data = format!("{broken}\n{valid}\n");
        let result = read_replay(Path::new(JOURNAL_FILE), data.as_bytes());
        assert!(matches!(result, Err(WorkError::Journal(_))));
    }

    fn error_of(raw: &str) -> LineError {
        match parse_line(raw) {
            Ok(_) => panic!("line must not parse: {raw}"),
            Err(e) => e,
        }
    }

    #[test]
    fn written_lines_parse_back_to_what_was_written() {
        let event = WorkEvent::CheckpointCreated { seq: 7, at_ms: 3 };
        let mut state = WorkState::default();
        state.seq = 7;
        let event_json = serde_json::to_string(&EventLine {
            schema_version: SCHEMA_VERSION,
            seq: 7,
            at: 3,
            event: &event,
        })
        .unwrap();
        let snapshot_json = serde_json::to_string(&SnapshotLine {
            schema_version: SCHEMA_VERSION,
            seq: 8,
            at: 4,
            snapshot: &state,
        })
        .unwrap();

        // The journal's documented line shape: header fields first.
        assert!(event_json.starts_with(r#"{"schema_version":"1","seq":7,"at":3,"event":"#));
        assert!(snapshot_json.starts_with(r#"{"schema_version":"1","seq":8,"at":4,"snapshot":"#));
        assert!(matches!(
            parse_line(&event_json),
            Ok(Line::Event(
                7,
                WorkEvent::CheckpointCreated { seq: 7, at_ms: 3 }
            ))
        ));
        let Ok(Line::Snapshot(8, parsed)) = parse_line(&snapshot_json) else {
            panic!("snapshot line must parse back");
        };
        assert_eq!(parsed, state);
    }

    #[test]
    fn an_unknown_schema_version_is_named_even_if_the_body_does_not_fit() {
        let raw = r#"{"schema_version":"2","seq":1,"at":0,"event":{"kind":"from_the_future"}}"#;
        let LineError::Broken(msg) = error_of(raw) else {
            panic!("expected a broken line, not a truncated one");
        };
        assert!(msg.contains("schema_version '2'"), "{msg}");
    }

    #[test]
    fn a_null_snapshot_must_not_fall_back_to_an_event() {
        let line = json!({
            "schema_version": SCHEMA_VERSION,
            "seq": 7,
            "at": 3,
            "event": WorkEvent::CheckpointCreated { seq: 7, at_ms: 3 },
            "snapshot": null
        });
        assert!(matches!(error_of(&line.to_string()), LineError::Broken(_)));
    }

    #[test]
    fn a_field_error_does_not_hide_a_torn_tail() {
        let raw = r#"{"schema_version":"1","seq":"wrong","event":"#;
        assert!(matches!(error_of(raw), LineError::Truncated(_)));
    }

    #[test]
    fn invalid_json_is_truncated_but_a_missing_header_is_broken() {
        assert!(matches!(
            error_of("{\"schema_version\":\"1\",\"se"),
            LineError::Truncated(_)
        ));
        assert!(matches!(error_of("not json"), LineError::Truncated(_)));
        assert!(matches!(
            error_of(r#"{"seq":1,"at":0,"event":{}}"#),
            LineError::Broken(_)
        ));
        assert!(matches!(
            error_of(r#"{"schema_version":"1","seq":1,"at":0}"#),
            LineError::Broken(_)
        ));
    }
}
