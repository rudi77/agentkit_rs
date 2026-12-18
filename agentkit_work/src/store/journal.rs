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

#[derive(Debug, Serialize, Deserialize)]
struct EventLine {
    schema_version: String,
    seq: u64,
    at: u64,
    event: WorkEvent,
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotLine {
    schema_version: String,
    seq: u64,
    at: u64,
    snapshot: WorkState,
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
            },
            state,
            events_replayed,
        ))
    }

    pub fn lines(&self) -> u64 {
        self.lines
    }

    /// Hängt eine Ereignis-Zeile an und flusht. Erst wenn das geklappt hat,
    /// tauscht der Store den neuen Snapshot ein — ein fehlgeschlagener Commit
    /// hinterlässt keinen Zustand im Speicher (siehe `store/mod.rs::submit`).
    pub fn append(&mut self, seq: u64, at: u64, event: &WorkEvent) -> Result<(), WorkError> {
        let line = EventLine {
            schema_version: SCHEMA_VERSION.to_string(),
            seq,
            at,
            event: event.clone(),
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
        let line = SnapshotLine {
            schema_version: SCHEMA_VERSION.to_string(),
            seq,
            at,
            snapshot: state.clone(),
        };
        let json = serde_json::to_string(&line)
            .map_err(|e| WorkError::Journal(format!("nicht serialisierbar: {e}")))?;
        self.append_raw(json)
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

    /// Schreibt eine einzelne Snapshot-Zeile als NEUES Journal — ECHTE
    /// Kompaktierung, die die Historie davor bewusst aufgibt. Läuft über eine
    /// Temp-Datei plus Rename, damit ein Absturz mittendrin nicht das alte
    /// Journal zerstört.
    ///
    /// Seit der Korrektur des Checkpoint-Designs ist dies die EINZIGE Stelle
    /// im Crate, an der Journal-Historie verloren geht — und das nur noch an
    /// einer einzigen, bewussten Stelle: `WorkStore::open`, wenn die
    /// Journallänge weit genug vor die Anzahl der Datensätze gelaufen ist
    /// (`REWRITE_MIN_LINES`/`REWRITE_FACTOR`). Der Tausch ist Absicht:
    /// Auditierbarkeit (jede Zeile bleibt lesbar) gegen unbegrenztes
    /// Wachstum (ein jahrelang laufendes Projekt würde sein Journal sonst nie
    /// wieder verkleinern) — und dieser Tausch passiert NUR beim Öffnen und
    /// NUR oberhalb der Schwelle, nie bei einem normalen Checkpoint
    /// (`Journal::append_snapshot`), der die Historie unangetastet lässt.
    pub fn rewrite(&mut self, seq: u64, at: u64, state: &WorkState) -> Result<(), WorkError> {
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
            let line = SnapshotLine {
                schema_version: SCHEMA_VERSION.to_string(),
                seq,
                at,
                snapshot: state.clone(),
            };
            let json = serde_json::to_string(&line)
                .map_err(|e| WorkError::Journal(format!("nicht serialisierbar: {e}")))?;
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

/// Ein Zeilen-Objekt hat entweder ein `event`- oder ein `snapshot`-Feld — beide
/// tragen `schema_version`/`seq`/`at` gemeinsam, deshalb wird erst generisch in
/// `serde_json::Value` geparst und dann anhand des vorhandenen Feldes entschieden.
fn parse_line(raw: &str) -> Result<Line, LineError> {
    let value: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| LineError::Truncated(format!("kein gültiges JSON: {e}")))?;
    let schema_version = value
        .get("schema_version")
        .and_then(|v| v.as_str())
        .ok_or_else(|| LineError::Broken("Feld 'schema_version' fehlt".to_string()))?;
    if schema_version != SCHEMA_VERSION {
        return Err(LineError::Broken(format!(
            "schema_version '{schema_version}' unbekannt (erwartet '{SCHEMA_VERSION}')"
        )));
    }
    if value.get("snapshot").is_some() {
        let line: SnapshotLine =
            serde_json::from_value(value).map_err(|e| LineError::Broken(e.to_string()))?;
        Ok(Line::Snapshot(line.seq, line.snapshot))
    } else if value.get("event").is_some() {
        let line: EventLine =
            serde_json::from_value(value).map_err(|e| LineError::Broken(e.to_string()))?;
        Ok(Line::Event(line.seq, line.event))
    } else {
        Err(LineError::Broken(
            "weder 'event' noch 'snapshot' vorhanden".to_string(),
        ))
    }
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
}
