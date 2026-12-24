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
//!
//! A change of the line format bumps [`SCHEMA_VERSION`] and registers the step
//! from the previous version in [`MIGRATIONS`]. Opening never upgrades a
//! journal: an older known version is refused with a pointer to
//! `agentkit work migrate`, which keeps a backup copy and rewrites the file
//! ([`migrate`]). An unknown version stays a hard error.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::model::now_ms;
use crate::state::WorkState;

/// Version of the line format. Written on EVERY line and checked on reading:
/// an older version needs `agentkit work migrate`, an unknown one is a hard
/// error, never silently ignored.
pub const SCHEMA_VERSION: &str = "1";

/// One step of the line format: turns a line of version `from` into a line of
/// version `to`. `line` gets the whole line as a JSON object (header plus
/// `event` or `snapshot`) and returns the rewritten object; [`migrate`] sets
/// `schema_version` to `to` afterwards.
pub(crate) struct Migration {
    pub from: &'static str,
    pub to: &'static str,
    pub line: fn(LineObject) -> Result<LineObject, String>,
}

/// One journal line as a JSON object, the unit a [`Migration`] works on.
type LineObject = Map<String, Value>;

/// The registered steps. Empty: "1" is the only format that ever shipped. A
/// format change bumps [`SCHEMA_VERSION`] and adds the step from the previous
/// version here, e.g. `Migration { from: "1", to: "2", line: v1_to_v2 }`.
const MIGRATIONS: &[Migration] = &[];

/// Steps only the unit tests know, searched after [`MIGRATIONS`]: a synthetic
/// older version "0", so the migration path is tested before a real second
/// format exists. Added to the real steps, never in place of them, so a real
/// step also runs at the end of the synthetic chain.
#[cfg(test)]
const TEST_MIGRATIONS: &[Migration] = &[Migration {
    from: "0",
    to: "1",
    line: tests::v0_to_v1,
}];
#[cfg(not(test))]
const TEST_MIGRATIONS: &[Migration] = &[];

fn registered() -> impl Iterator<Item = &'static Migration> + Clone {
    MIGRATIONS.iter().chain(TEST_MIGRATIONS)
}

/// The steps from `from` to [`SCHEMA_VERSION`], or `None` without a path
/// (unknown or newer version). Empty when `from` is current.
fn migration_path(from: &str) -> Option<Vec<&'static Migration>> {
    let registered = registered();
    let count = registered.clone().count();
    let mut steps = Vec::new();
    let mut version = from;
    while version != SCHEMA_VERSION {
        // A path never needs more steps than there are: a cycle has no end.
        if steps.len() == count {
            return None;
        }
        let step = registered.clone().find(|m| m.from == version)?;
        steps.push(step);
        version = step.to;
    }
    Some(steps)
}

/// Dateiname des Journals innerhalb des Projektverzeichnisses.
pub const JOURNAL_FILE: &str = "work.jsonl";

/// File name pattern of the backups `agentkit work migrate` keeps next to the journal.
/// The work CLI protects it from the item agent like the journal itself.
pub const MIGRATION_BACKUP_PATTERN: &str = "work.jsonl.pre-migrate-*.bak";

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

/// Bytes of the last snapshot line and of the event lines after it, both 0
/// in a journal without any. Decides when an intermediate checkpoint is due.
#[derive(Clone, Copy, Default)]
struct SnapshotGrowth {
    last_snapshot: u64,
    since: u64,
}

impl SnapshotGrowth {
    fn snapshot(&mut self, bytes: u64) {
        self.last_snapshot = bytes;
        self.since = 0;
    }

    fn event(&mut self, bytes: u64) {
        self.since += bytes;
    }
}

#[derive(Default)]
struct Replay {
    lines: u64,
    size: SnapshotGrowth,
    pending: Vec<Line>,
    truncate_at: Option<u64>,
    needs_newline: bool,
}

// Check even superseded records for corruption. A checkpoint replaces the
// replay prefix, so those decoded records can be dropped immediately.
fn read_replay(path: &Path, mut input: impl BufRead) -> Result<Replay, WorkError> {
    let io_error = |e| WorkError::Io(format!("{}: {e}", path.display()));
    let mut replay = Replay::default();
    // Bytes, not text: a crash can end the last line inside a multibyte
    // character, and that is an incomplete line like any other.
    let mut raw = Vec::new();
    let mut offset = 0u64;
    let mut number = 0u64;
    loop {
        raw.clear();
        let bytes = input.read_until(b'\n', &mut raw).map_err(io_error)?;
        if bytes == 0 {
            break;
        }
        let start = offset;
        offset += bytes as u64;
        number += 1;
        replay.needs_newline = !raw.ends_with(b"\n");
        let parsed = match std::str::from_utf8(&raw) {
            Ok(text) if text.trim().is_empty() => continue,
            Ok(text) => parse_line(text),
            Err(e) if replay.needs_newline => Err(LineError::Truncated(e.to_string())),
            Err(e) => Err(LineError::Broken(e.to_string())),
        };
        match parsed {
            Ok(line) => {
                replay.lines += 1;
                if matches!(line, Line::Snapshot(..)) {
                    replay.pending.clear();
                    replay.size.snapshot(bytes as u64);
                } else {
                    replay.size.event(bytes as u64);
                }
                replay.pending.push(line);
            }
            Err(LineError::Truncated(msg)) if input.fill_buf().map_err(io_error)?.is_empty() => {
                eprintln!(
                    "agentkit-work: discarding incomplete final line in {}: {}",
                    path.display(),
                    agentkit::printable_line(&msg)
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
            Err(LineError::Outdated(found)) => return Err(outdated(path, &found)),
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
    size: SnapshotGrowth,
    /// Length of the file up to the last complete line, read when the append
    /// handle is opened. A failed write is cut back to it.
    good_len: u64,
    /// A failed write could not be cut back. Nothing may follow it: behind a
    /// broken line `open` would refuse the whole journal, while a broken last
    /// line is dropped.
    broken: bool,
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
        let mut size = SnapshotGrowth::default();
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
            size = replay.size;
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
                size,
                good_len: 0,
                broken: false,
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

    /// Whether the event lines since the last snapshot take at least as many
    /// bytes as that snapshot, and at least `min_bytes`.
    pub fn grown_by_a_snapshot(&self, min_bytes: u64) -> bool {
        self.size.since >= self.size.last_snapshot.max(min_bytes)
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
        let bytes = self.append_raw(json)?;
        self.size.event(bytes);
        Ok(())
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
        let bytes = self.append_raw(snapshot_line(seq, at, state)?)?;
        self.size.snapshot(bytes);
        Ok(())
    }

    /// Shared core of [`Journal::append`] and [`Journal::append_snapshot`]: they
    /// differ in the serialized line, not in how it is written. Returns the
    /// bytes written, including the newline. A failed write leaves the file as
    /// it was, so the caller may try again; if even that fails, every later
    /// append is refused.
    fn append_raw(&mut self, json: String) -> Result<u64, WorkError> {
        let path = self.path.clone();
        if self.broken {
            return Err(WorkError::Io(format!(
                "{}: an earlier write failed and could not be undone; reopen the project to \
                 repair the journal",
                path.display()
            )));
        }
        let file = self.writer()?;
        // Zeile UND Umbruch in EINEM Schreibvorgang: `writeln!` machte daraus
        // zwei, und ein Absturz dazwischen hinterließ eine vollständige Zeile
        // ohne Umbruch, an die das nächste `append` nahtlos anklebte.
        let mut line = json;
        line.push('\n');
        if let Err(e) = file.write_all(line.as_bytes()).and_then(|()| file.flush()) {
            self.cut_back_failed_write();
            return Err(WorkError::Io(format!("{}: {e}", path.display())));
        }
        self.lines += 1;
        self.good_len += line.len() as u64;
        Ok(line.len() as u64)
    }

    /// Removes what a failed write left behind, possibly part of a line. Needs
    /// its own handle: Windows refuses `set_len` on an append-only one.
    fn cut_back_failed_write(&mut self) {
        self.file = None;
        self.broken = OpenOptions::new()
            .write(true)
            .open(&self.path)
            .and_then(|file| file.set_len(self.good_len))
            .is_err();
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
        let name = journal_name(&self.path);
        // PID im Namen: zwei Prozesse auf derselben Datei sollen sich nicht die
        // Temp-Datei wegschreiben.
        let tmp = self
            .path
            .with_file_name(format!("{name}.tmp-{}", std::process::id()));
        // Forced to disk before the rename replaces the ONLY journal: without
        // `sync_all` a power loss could leave the new name on an empty file,
        // and unlike an append that loses everything, not one line.
        write_synced(&tmp, format!("{json}\n").as_bytes(), None)?;
        // Altes Handle schließen, sonst schlägt das Umbenennen unter Windows fehl.
        self.file = None;
        std::fs::rename(&tmp, &self.path)
            .map_err(|e| WorkError::Io(format!("{}: {e}", self.path.display())))?;
        self.lines = 1;
        self.size.snapshot(json.len() as u64 + 1);
        // A new file: a broken line of the old one is gone with it.
        self.broken = false;
        Ok(())
    }

    fn writer(&mut self) -> Result<&mut File, WorkError> {
        if self.file.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .and_then(|file| {
                    self.good_len = file.metadata()?.len();
                    Ok(file)
                })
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

/// Error classes, so that opening can treat them differently: only a broken
/// JSON document counts as "truncated" (tolerated on the last line), a
/// recognized but incompatible line never.
enum LineError {
    /// Syntaktisch kein vollständiges JSON — das Muster eines Absturzes
    /// mitten im `write`.
    Truncated(String),
    /// Gültiges JSON, aber inhaltlich falsch (unbekannte `schema_version`,
    /// fehlendes Feld, kaputtes Ereignis).
    Broken(String),
    /// Valid JSON of an older version that [`MIGRATIONS`] can upgrade.
    Outdated(String),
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
        return Err(version_error(&parsed.schema_version));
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
        Some(version) if version != SCHEMA_VERSION => version_error(version),
        Some(_) => LineError::Broken(parse_error.to_string()),
        None => LineError::Broken("field 'schema_version' missing".to_string()),
    }
}

fn version_error(found: &str) -> LineError {
    match migration_path(found) {
        Some(_) => LineError::Outdated(found.to_string()),
        None => LineError::Broken(unknown_version(found)),
    }
}

fn unknown_version(found: &str) -> String {
    format!("schema_version '{found}' unknown (expected '{SCHEMA_VERSION}')")
}

/// The error of opening a journal of an older known version. Names the
/// project directory, which is the project ID the CLI expects.
fn outdated(path: &Path, found: &str) -> WorkError {
    let project = path.parent().and_then(Path::file_name).map_or_else(
        || "<project-id>".to_string(),
        |n| n.to_string_lossy().to_string(),
    );
    WorkError::Outdated(format!(
        "{} was written with schema_version '{found}', this build reads '{SCHEMA_VERSION}'. \
         Run 'agentkit work migrate {project}' (with the same -w/--dir) to upgrade it; it \
         keeps a backup copy.",
        path.display()
    ))
}

/// What `agentkit work migrate` did ([`crate::WorkStore::migrate`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// The older versions found, sorted. Empty: the journal was current and
    /// nothing was written.
    pub from: Vec<String>,
    /// The version every line has now (`SCHEMA_VERSION`).
    pub to: &'static str,
    /// Lines rewritten. A current line keeps its content byte for byte.
    pub migrated_lines: u64,
    /// Copy of the journal as it was before; `None` when nothing was written.
    pub backup: Option<PathBuf>,
    /// An incomplete final line (a crash in the middle of a write) was left
    /// out of the migrated journal. The backup still has it.
    pub dropped_torn_tail: bool,
}

/// Upgrades every line of an older version to [`SCHEMA_VERSION`]. The
/// caller holds the project lock.
///
/// Nothing changes on disk unless every line converts and the result replays
/// like [`Journal::open_read_only`]. Then the old file is copied to a new
/// backup next to it (never overwriting one) before the migrated journal
/// replaces it through a synced temp file plus rename, the same way as
/// [`Journal::rewrite`]. A current line keeps its content byte for byte; a
/// migrated line is written in the current writer's shape. The rewritten file
/// has one `\n` per line and no blank lines. On Unix the backup and the new
/// journal get the permissions of the old journal.
///
/// Only a final line WITHOUT a newline counts as torn: the writer puts line
/// and newline into one write, so a crash leaves a prefix that lacks the
/// newline. Such a line is dropped even when it stops inside a multibyte
/// character. Any other unreadable line is an error.
pub(crate) fn migrate(path: &Path) -> Result<MigrationReport, WorkError> {
    let io_error = |e| WorkError::Io(format!("{}: {e}", path.display()));
    let original = std::fs::read(path).map_err(io_error)?;
    let permissions = std::fs::metadata(path).map_err(io_error)?.permissions();
    // The last segment is empty when the file ends with a newline.
    let segments: Vec<&[u8]> = original.split(|&b| b == b'\n').collect();

    let mut report = MigrationReport {
        from: Vec::new(),
        to: SCHEMA_VERSION,
        migrated_lines: 0,
        backup: None,
        dropped_torn_tail: false,
    };
    let mut from = BTreeSet::new();
    let mut torn = false;
    let mut content = Vec::with_capacity(original.len());
    for (index, segment) in segments.iter().enumerate() {
        let tail = index + 1 == segments.len();
        let broken = |msg: String| {
            WorkError::Journal(format!("{}, line {}: {msg}", path.display(), index + 1))
        };
        let segment = segment.strip_suffix(b"\r").unwrap_or(segment);
        let raw = match std::str::from_utf8(segment) {
            Ok(raw) => raw,
            Err(_) if tail => {
                torn = true;
                continue;
            }
            Err(e) => return Err(broken(format!("not valid UTF-8: {e}"))),
        };
        if raw.trim().is_empty() {
            continue;
        }
        let object = match serde_json::from_str::<Value>(raw) {
            Ok(Value::Object(object)) => object,
            Ok(_) => return Err(broken("expected a journal object".to_string())),
            Err(_) if tail => {
                torn = true;
                continue;
            }
            Err(e) => return Err(broken(format!("not valid JSON: {e}"))),
        };
        let Some(version) = object.get("schema_version").and_then(Value::as_str) else {
            return Err(broken("field 'schema_version' missing".to_string()));
        };
        if version == SCHEMA_VERSION {
            content.extend_from_slice(segment);
        } else {
            let steps = migration_path(version).ok_or_else(|| broken(unknown_version(version)))?;
            from.insert(version.to_string());
            content.extend_from_slice(migrate_line(object, &steps).map_err(broken)?.as_bytes());
            report.migrated_lines += 1;
        }
        content.push(b'\n');
    }
    // A current journal stays as it is; opening repairs a torn tail itself.
    if from.is_empty() {
        return Ok(report);
    }
    report.from = from.into_iter().collect();
    report.dropped_torn_tail = torn;

    let name = journal_name(path);
    let tmp = path.with_file_name(format!("{name}.migrate-{}", std::process::id()));
    write_synced(&tmp, &content, Some(&permissions))?;
    if let Err(e) = Journal::open_read_only(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(WorkError::Journal(format!(
            "the migrated journal does not replay, nothing changed: {e}"
        )));
    }
    let backup = path.with_file_name(format!("{name}.pre-migrate-{}.bak", now_ms()));
    // `create_new` never follows a link and never overwrites an older backup.
    let saved = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&backup)
        .and_then(|mut file| {
            restrict(&file, &permissions)?;
            file.write_all(&original)?;
            file.sync_all()
        });
    if let Err(e) = saved {
        // A partial backup must not look like a usable recovery copy.
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::remove_file(&tmp);
        return Err(WorkError::Io(format!(
            "{}: {e}; nothing changed",
            backup.display()
        )));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        // The old journal is untouched (e.g. a reader holds it open on
        // Windows), so its copy is not needed: a retry makes a new one.
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&backup);
        return Err(WorkError::Io(format!(
            "{}: {e}; nothing changed, retry once no other process has it open",
            path.display()
        )));
    }
    report.backup = Some(backup);
    Ok(report)
}

/// Runs `steps` on one line object and writes it back in the current
/// writer's shape (header first), checked by the current parser.
fn migrate_line(mut object: LineObject, steps: &[&Migration]) -> Result<String, String> {
    for step in steps {
        object = (step.line)(object)?;
        object.insert("schema_version".into(), Value::from(step.to));
    }
    let at = object.get("at").and_then(Value::as_u64).unwrap_or(0);
    let migrated = Value::Object(object).to_string();
    let written = match parse_line(&migrated) {
        Ok(Line::Event(seq, event)) => serde_json::to_string(&EventLine {
            schema_version: SCHEMA_VERSION,
            seq,
            at,
            event: &event,
        }),
        Ok(Line::Snapshot(seq, state)) => serde_json::to_string(&SnapshotLine {
            schema_version: SCHEMA_VERSION,
            seq,
            at,
            snapshot: &state,
        }),
        Err(LineError::Truncated(msg) | LineError::Broken(msg) | LineError::Outdated(msg)) => {
            return Err(format!("migrated line does not parse: {msg}"))
        }
    };
    written.map_err(|e| format!("not serializable: {e}"))
}

fn journal_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| JOURNAL_FILE.to_string())
}

/// Writes `bytes` to a new file at `path` and forces them to disk before a
/// rename puts the file in place of the only journal. An old entry at `path`
/// (a leftover temp file, or a planted link) is removed first and the file is
/// created new, so the write never goes through a link to another file.
/// `like`: permissions to give the file before anything is written (Unix).
fn write_synced(
    path: &Path,
    bytes: &[u8],
    like: Option<&std::fs::Permissions>,
) -> Result<(), WorkError> {
    let _ = std::fs::remove_file(path);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut file| {
            if let Some(permissions) = like {
                restrict(&file, permissions)?;
            }
            file.write_all(bytes)?;
            file.sync_all()
        })
        .map_err(|e| WorkError::Io(format!("{}: {e}", path.display())))
}

/// Gives a freshly created file the permissions of the journal it copies, so
/// a private journal does not get a readable copy. Unix only: on Windows the
/// only bit is read-only, and a read-only journal could not be appended to.
#[cfg(unix)]
fn restrict(file: &File, permissions: &std::fs::Permissions) -> std::io::Result<()> {
    file.set_permissions(permissions.clone())
}

#[cfg(not(unix))]
fn restrict(_file: &File, _permissions: &std::fs::Permissions) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::WorkStore;
    use super::*;
    use crate::model::{RunStatus, WorkRun};
    use serde_json::json;

    fn pause(store: &WorkStore, at_ms: u64) -> Result<u64, WorkError> {
        store.submit(WorkEvent::RunPaused {
            run: "R-1".into(),
            reason: "test".into(),
            at_ms,
        })
    }

    /// A store with one run whose next append fails after writing part of a
    /// line: the append handle is replaced by a read-only one, and the part is
    /// written on the side.
    fn store_before_a_torn_write(name: &str) -> (PathBuf, WorkStore) {
        let dir = std::env::temp_dir().join(format!("agentkit_work_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WorkStore::open(&dir).unwrap();
        let run = json!({
            "id": "R-1", "project_id": "demo", "status": "running",
            "started_at_ms": 0, "completed_at_ms": null, "completion_reason": null
        });
        let run = serde_json::from_value(run).unwrap();
        store.submit(WorkEvent::RunStarted { run }).unwrap();
        pause(&store, 1).unwrap();

        let path = dir.join(JOURNAL_FILE);
        let mut writer = store.writer.lock().unwrap();
        writer.journal.as_mut().unwrap().file = Some(File::open(&path).unwrap());
        drop(writer);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"schema_version":"1","seq":3,"#)
            .unwrap();
        (dir, store)
    }

    #[test]
    fn a_partly_written_line_is_cut_off_before_the_next_append() {
        let (dir, store) = store_before_a_torn_write("torn_write");
        let before = store.snapshot();
        assert!(matches!(pause(&store, 2), Err(WorkError::Io(_))));
        assert_eq!(store.snapshot(), before);
        // What the runner does after an error: up to two checkpoints.
        store.checkpoint().unwrap();
        store.checkpoint().unwrap();
        pause(&store, 3).unwrap();
        let live = store.snapshot();
        drop(store);
        assert_eq!(WorkStore::open(&dir).unwrap().snapshot(), live);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn nothing_is_appended_behind_a_partly_written_line_that_stays() {
        let (dir, store) = store_before_a_torn_write("torn_write_stays");
        let path = dir.join(JOURNAL_FILE);
        let set_path = |path: &Path| {
            store.writer.lock().unwrap().journal.as_mut().unwrap().path = path.to_path_buf();
        };
        let before = store.snapshot();
        // A directory cannot be cut, so the part of a line stays.
        set_path(&dir);
        assert!(matches!(pause(&store, 2), Err(WorkError::Io(_))));
        set_path(&path);
        let bytes = std::fs::read(&path).unwrap();
        assert!(matches!(store.checkpoint(), Err(WorkError::Io(_))));
        assert!(matches!(pause(&store, 3), Err(WorkError::Io(_))));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(store.snapshot(), before);

        // The next start drops the broken last line.
        let restarted = dir.join("restarted");
        std::fs::create_dir(&restarted).unwrap();
        std::fs::write(restarted.join(JOURNAL_FILE), &bytes).unwrap();
        let reopened = WorkStore::open(&restarted).unwrap();
        assert_eq!(reopened.snapshot(), before);
        pause(&reopened, 4).unwrap();
        drop(reopened);

        // Compaction replaces the file, so appending works again.
        let line = snapshot_line(before.seq, 0, &before).unwrap();
        let mut writer = store.writer.lock().unwrap();
        writer.journal.as_mut().unwrap().rewrite(&line).unwrap();
        drop(writer);
        pause(&store, 4).unwrap();
        let live = store.snapshot();
        drop(store);
        assert_eq!(WorkStore::open(&dir).unwrap().snapshot(), live);
        std::fs::remove_dir_all(&dir).ok();
    }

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

    // ------------------------------------------------ schema migration

    /// The synthetic older format "0" of the unit-test registry: the payload
    /// sat under `record` with a `type` tag, the timestamp was in seconds.
    pub(super) fn v0_to_v1(mut line: LineObject) -> Result<LineObject, String> {
        let at_s = line
            .remove("at_s")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "v0 line without 'at_s'".to_string())?;
        let key = match line.remove("type").as_ref().and_then(Value::as_str) {
            Some("event") => "event",
            Some("snapshot") => "snapshot",
            _ => return Err("v0 line with an unknown 'type'".to_string()),
        };
        let record = line
            .remove("record")
            .ok_or_else(|| "v0 line without 'record'".to_string())?;
        line.insert("at".into(), Value::from(at_s * 1000));
        line.insert(key.into(), record);
        Ok(line)
    }

    fn run_started(id: &str) -> WorkEvent {
        WorkEvent::RunStarted {
            run: WorkRun {
                id: id.into(),
                project_id: "sample".into(),
                status: RunStatus::Running,
                started_at_ms: 0,
                completed_at_ms: None,
                base_revision: None,
                base_branch: None,
                completion_reason: None,
            },
        }
    }

    /// A journal in format "0": event, checkpoint, event. Returns the text and
    /// the state a replay must produce.
    fn v0_journal() -> (String, WorkState) {
        let mut state = WorkState::default();
        state.apply(&run_started("R-1")).unwrap();
        state.seq = 2;
        let lines = [
            json!({"schema_version":"0", "seq":1, "at_s":10, "type":"event", "record":run_started("R-1")}),
            json!({"schema_version":"0", "seq":2, "at_s":11, "type":"snapshot", "record":state}),
            json!({"schema_version":"0", "seq":3, "at_s":12, "type":"event", "record":run_started("R-2")}),
        ];
        state.apply(&run_started("R-2")).unwrap();
        state.seq = 3;
        let text = lines.iter().map(|l| format!("{l}\n")).collect();
        (text, state)
    }

    /// A fresh project directory with `journal` as its `work.jsonl`.
    fn project_dir(name: &str, journal: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("agentkit_work_unit_{name}_{}", std::process::id()))
            .join("sample-project");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(JOURNAL_FILE);
        std::fs::write(&path, journal).unwrap();
        (dir, path)
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().ends_with(".bak"))
            .collect()
    }

    #[test]
    fn the_migration_path_follows_the_registered_steps() {
        assert_eq!(migration_path("0").map(|s| s.len()), Some(1));
        assert_eq!(migration_path(SCHEMA_VERSION).map(|s| s.len()), Some(0));
        assert!(migration_path("2").is_none());
        assert!(matches!(version_error("0"), LineError::Outdated(v) if v == "0"));
        assert!(matches!(version_error("2"), LineError::Broken(_)));
    }

    #[test]
    fn opening_an_older_journal_points_to_migrate_and_changes_nothing() {
        let (text, _) = v0_journal();
        let (dir, path) = project_dir("older_open", &text);
        for result in [
            Journal::open(&path).map(|_| ()),
            Journal::open_read_only(&path).map(|_| ()),
        ] {
            let Err(WorkError::Outdated(msg)) = result else {
                panic!("expected an outdated journal");
            };
            assert!(msg.contains("schema_version '0'"), "{msg}");
            assert!(
                msg.contains("agentkit work migrate sample-project"),
                "{msg}"
            );
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(backups(&dir).is_empty());
    }

    #[test]
    fn migrate_upgrades_an_older_journal_and_keeps_a_backup() {
        let (text, expected) = v0_journal();
        let (dir, path) = project_dir("older_migrate", &text);

        let report = crate::store::WorkStore::migrate(&dir).unwrap();

        assert_eq!(report.from, vec!["0".to_string()]);
        assert_eq!(report.to, SCHEMA_VERSION);
        assert_eq!(report.migrated_lines, 3);
        assert!(!report.dropped_torn_tail);
        let backup = report.backup.expect("a backup");
        assert_eq!(backups(&dir), vec![backup.clone()]);
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), text);
        assert!(!dir.join(crate::store::LOCK_FILE).exists());

        // The current writer's shape, timestamps converted by the step.
        let migrated = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = migrated.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with(r#"{"schema_version":"1","seq":1,"at":10000,"event":"#));
        assert!(lines[1].starts_with(r#"{"schema_version":"1","seq":2,"at":11000,"snapshot":"#));
        let store = crate::store::WorkStore::open(&dir).unwrap();
        assert_eq!(*store.snapshot(), expected);
        assert_eq!(store.events_replayed_on_open(), 1);
        drop(store);

        // A second call finds nothing to do and writes no second backup.
        let again = crate::store::WorkStore::migrate(&dir).unwrap();
        assert!(again.from.is_empty() && again.backup.is_none());
        assert_eq!(backups(&dir).len(), 1);
    }

    #[test]
    fn migrate_drops_a_torn_tail_that_the_backup_keeps() {
        let (mut text, expected) = v0_journal();
        text.push_str(r#"{"schema_version":"0","seq":4,"at_s":13,"type":"ev"#);
        let (_dir, path) = project_dir("older_torn", &text);

        let report = migrate(&path).unwrap();

        assert!(report.dropped_torn_tail);
        assert_eq!(report.migrated_lines, 3);
        assert_eq!(
            std::fs::read_to_string(report.backup.unwrap()).unwrap(),
            text
        );
        let (_, state, _) = Journal::open(&path).unwrap();
        assert_eq!(state, expected);
    }

    #[test]
    fn migrate_leaves_a_current_journal_byte_for_byte() {
        let event = WorkEvent::CheckpointCreated { seq: 1, at_ms: 0 };
        let text = format!(
            "{}\n",
            json!({"schema_version":"1", "seq":1, "at":0, "event":event})
        );
        let (dir, path) = project_dir("current", &text);

        let report = migrate(&path).unwrap();

        assert!(report.from.is_empty());
        assert_eq!(report.migrated_lines, 0);
        assert_eq!(report.backup, None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(backups(&dir).is_empty());
    }

    #[test]
    fn migrate_refuses_an_unknown_version_and_a_failed_step_without_writing() {
        let (older, _) = v0_journal();
        let unknown = r#"{"schema_version":"2","seq":4,"at":0,"event":{"kind":"from_the_future"}}"#;
        let bad_step = r#"{"schema_version":"0","seq":4,"at_s":0,"type":"other","record":{}}"#;
        for (name, extra, expected) in [
            ("unknown", unknown, "schema_version '2' unknown"),
            ("bad_step", bad_step, "unknown 'type'"),
        ] {
            let text = format!("{older}{extra}\n{older}");
            let (dir, path) = project_dir(name, &text);
            let Err(WorkError::Journal(msg)) = migrate(&path) else {
                panic!("{name}: expected a journal error");
            };
            assert!(msg.contains(expected) && msg.contains("line 4"), "{msg}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert!(backups(&dir).is_empty(), "{name}");
        }
    }

    #[test]
    fn migrate_writes_nothing_when_the_result_does_not_replay() {
        // Each line converts, but seq 1 follows seq 3: the replay refuses it.
        let (older, _) = v0_journal();
        let text = format!(
            "{older}{}\n",
            json!({"schema_version":"0", "seq":1, "at_s":0, "type":"event", "record":run_started("R-3")})
        );
        let (dir, path) = project_dir("no_replay", &text);
        let Err(WorkError::Journal(msg)) = migrate(&path) else {
            panic!("expected a journal error");
        };
        assert!(msg.contains("does not replay"), "{msg}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(backups(&dir).is_empty());
        let leftovers = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 1, "only the journal stays");
    }

    #[test]
    fn migrate_refuses_a_locked_project_without_waiting() {
        let (text, _) = v0_journal();
        let (dir, path) = project_dir("locked", &text);
        std::fs::write(dir.join(crate::store::LOCK_FILE), "1").unwrap();
        assert!(matches!(
            crate::store::WorkStore::migrate(&dir),
            Err(WorkError::Locked(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn migrate_names_backups_as_the_protected_pattern_says() {
        let (text, _) = v0_journal();
        let (_dir, path) = project_dir("backup_name", &text);
        let backup = migrate(&path).unwrap().backup.unwrap();
        let name = backup.file_name().unwrap().to_string_lossy().to_string();
        let (prefix, suffix) = MIGRATION_BACKUP_PATTERN.split_once('*').unwrap();
        assert!(name.starts_with(prefix) && name.ends_with(suffix), "{name}");
    }

    #[test]
    fn migrate_refuses_a_complete_unreadable_final_line() {
        // A crash never leaves the newline: this line was written whole.
        let (older, _) = v0_journal();
        let text = format!(
            "{older}{}\n",
            r#"{"schema_version":"2","seq":4,"at":1e400,"event":{}}"#
        );
        let (dir, path) = project_dir("complete_unreadable", &text);
        let Err(WorkError::Journal(msg)) = migrate(&path) else {
            panic!("expected a journal error");
        };
        assert!(msg.contains("line 4"), "{msg}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert!(backups(&dir).is_empty());
    }

    #[test]
    fn migrate_drops_a_tail_torn_inside_a_multibyte_character() {
        let (older, expected) = v0_journal();
        let mut bytes = older.into_bytes();
        let tail = r#"{"schema_version":"0","seq":4,"note":"é"#.as_bytes();
        bytes.extend_from_slice(&tail[..tail.len() - 1]);
        let dir = project_dir("torn_utf8", "").0;
        let path = dir.join(JOURNAL_FILE);
        std::fs::write(&path, &bytes).unwrap();

        let report = migrate(&path).unwrap();

        assert!(report.dropped_torn_tail);
        assert_eq!(std::fs::read(report.backup.unwrap()).unwrap(), bytes);
        assert_eq!(Journal::open(&path).unwrap().1, expected);
    }

    #[test]
    fn migrate_keeps_the_content_of_current_lines_in_a_mixed_journal() {
        let (older, _) = v0_journal();
        let current = json!({"schema_version":"1", "seq":4, "at":5, "event":run_started("R-3"), "note":"kept"});
        let text = format!("{older}\r\n{current}\r\n");
        let (_dir, path) = project_dir("mixed", &text);

        migrate(&path).unwrap();

        let migrated = std::fs::read_to_string(&path).unwrap();
        assert_eq!(migrated.lines().count(), 4);
        assert!(migrated.ends_with(&format!("\n{current}\n")), "{migrated}");
    }

    #[test]
    fn migrate_removes_a_request_file_left_by_a_killed_run() {
        let (text, _) = v0_journal();
        let (dir, _path) = project_dir("stale_control", &text);
        let control = dir.join(crate::control::CONTROL_FILE);
        std::fs::write(&control, "").unwrap();

        crate::store::WorkStore::migrate(&dir).unwrap();

        assert!(!control.exists());
    }

    #[cfg(unix)]
    #[test]
    fn migrate_keeps_the_permissions_and_never_writes_through_a_planted_link() {
        use std::os::unix::fs::PermissionsExt;
        let (text, _) = v0_journal();
        let (dir, path) = project_dir("unix_files", &text);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        // The temp file name is predictable: a link there must not truncate
        // the journal it points to.
        let tmp = dir.join(format!("{JOURNAL_FILE}.migrate-{}", std::process::id()));
        std::os::unix::fs::symlink(&path, &tmp).unwrap();

        let report = migrate(&path).unwrap();

        let backup = report.backup.unwrap();
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), text);
        for file in [&path, &backup] {
            let mode = std::fs::metadata(file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", file.display());
        }
        assert!(!tmp.exists());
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
