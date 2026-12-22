//! The store: a `RwLock<Arc<WorkState>>` plus one serializing writer, the same
//! pattern as `agentkit_graph::store`, here over a [`WorkState`] instead of a
//! `GraphIndex`.
//!
//! ```text
//! Reader A ─┐                     ┌─ Arc<WorkState> (seq 41)
//! Reader B ─┼─ state.read().clone()┤   immutable, held as long as needed
//! Reader C ─┘                     └─ …
//!
//! Writer ── writer.lock() ── spare state catches up ── apply() ── journal ── state.write() = Arc(42)
//! ```
//!
//! The commit is synchronous: first `apply()` on a state no reader can see (if
//! it fails, nothing happened), then the journal (written and flushed), then
//! the swap (visible). If any step fails, the old snapshot stays: no state is
//! ever valid in memory but missing from the journal.
//!
//! That private state is not a fresh clone per event (#401). The writer keeps
//! the snapshot it replaced last, which is exactly one event behind, and
//! applies that event to it. Only when a reader still holds that snapshot, or
//! after a failed commit, does it clone the current one. The price is a second
//! copy of the state in memory.

mod journal;

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::model::now_ms;
use crate::state::WorkState;
use journal::Journal;

pub use journal::{MigrationReport, JOURNAL_FILE, MIGRATION_BACKUP_PATTERN};

/// `open` compacts the journal only when the file is at least this large AND
/// at least [`REWRITE_FACTOR`] times the size of the one snapshot line a
/// rewrite would write. Bytes, not lines (#82): a heartbeat (`LeaseRenewed`)
/// line adds no record, so the old line rule (more than 256 lines and more
/// than 2 lines per record) rewrote far too early: one long attempt crossed it
/// after a few hundred heartbeats and threw the history away.
///
/// Measured (release build, Windows, one project, items with 20 heartbeats
/// and one checkpoint each, as the runner wrote them until #402): replay costs about
/// 3.5 ms per MiB with snapshot lines and 6.5 ms per MiB with heartbeat lines
/// only (8.7 MB: 28 ms, 33.8 MB: 103 ms, 133 MB: 419 ms). A rewrite costs
/// 0.1-0.45 s, dominated by its `sync_all`. Below 1 MiB compaction saves at
/// most a few milliseconds per open but costs that fsync and the audit
/// history, so it waits. 1 MiB is about 6,000 heartbeats (about 170 bytes
/// each, 50 agent hours at the default 30 s heartbeat) or a run of a bit more
/// than 100 such items including its checkpoints.
///
/// `pub` only so the journal tests can cross it without a magic number.
#[doc(hidden)]
pub const REWRITE_MIN_BYTES: u64 = 1024 * 1024;
/// Factor 2: at least half of the file is superseded history, so a rewrite
/// at least halves it. A large state with little history (thousands of
/// items, few events) is never rewritten for a gain below that. Computing
/// the exact compacted size costs one serialization of the state, about 1%
/// of the replay in the measurement above (0.06-3.9 ms), and runs only once
/// the file passed [`REWRITE_MIN_BYTES`].
const REWRITE_FACTOR: u64 = 2;

/// Lower bound for [`WorkStore::checkpoint_if_due`]: below 64 KiB of new
/// events a snapshot saves less than half a millisecond of replay (6.5 ms per
/// MiB, see [`REWRITE_MIN_BYTES`]), so a small project gets only the
/// checkpoints at the end of a run.
const CHECKPOINT_MIN_BYTES: u64 = 64 * 1024;

/// Compaction decision of `open`. `lines`/`journal_bytes`: what the replay
/// read; `snapshot_bytes`: the snapshot line a rewrite would write, without
/// its newline. No replayed line means no replayed state, so nothing to
/// compact into.
fn should_compact(lines: u64, journal_bytes: u64, snapshot_bytes: u64) -> bool {
    // +1: the newline that ends every journal line.
    lines > 0
        && journal_bytes >= REWRITE_MIN_BYTES
        && journal_bytes >= REWRITE_FACTOR * (snapshot_bytes + 1)
}

/// Dateiname der Sperrdatei innerhalb des Projektverzeichnisses (Befund 1 des
/// Code-Reviews). `WorkStore` sperrt sonst nur PROZESSINTERN (`RwLock`/
/// `Mutex`) — nichts hinderte ein zweites `agentkit work run` auf demselben
/// Verzeichnis daran, unabhängig IDs aus seinem eigenen Snapshot zu berechnen
/// und dieselbe ID doppelt ans Journal anzuhängen. Der nächste `WorkStore::open`
/// lief dann beim Replay in die (korrekte) Duplikat-Ablehnung in `state::apply`
/// und lieferte `Err` — DAUERHAFT, denn jeder weitere `open`-Versuch replayt
/// dasselbe kaputte Journal erneut. Aus einer Schutzmaßnahme wurde so ein
/// Totalverlust. Die Sperrdatei verhindert das strukturell: nur ein
/// `WorkStore` pro Verzeichnis kann je gleichzeitig offen sein, im selben
/// Prozess oder über Prozessgrenzen hinweg.
pub const LOCK_FILE: &str = "work.lock";

struct WriteState {
    journal: Option<Journal>,
    /// The snapshot replaced by the last commit and the event it is missing.
    /// `None` until the first commit and after a failed one.
    spare: Option<(Arc<WorkState>, WorkEvent)>,
}

impl WriteState {
    /// A state equal to `current` that no reader holds. Takes the spare out:
    /// if the commit fails after this, a half-applied or unjournaled state is
    /// dropped and never used again.
    fn private_copy(&mut self, current: &WorkState) -> WorkState {
        self.spare
            .take()
            .and_then(|(state, missed)| {
                let mut state = Arc::try_unwrap(state).ok()?;
                state.apply(&missed).ok()?;
                state.seq = current.seq;
                Some(state)
            })
            .unwrap_or_else(|| current.clone())
    }
}

pub struct WorkStore {
    state: RwLock<Arc<WorkState>>,
    writer: Mutex<WriteState>,
    /// `Some` nur bei einem über [`WorkStore::open`] geöffneten Store —
    /// [`WorkStore::in_memory`] hat kein Verzeichnis. Trägt implizit auch,
    /// OB dieser Store eine Sperrdatei hält: sie liegt bei `dir.join(LOCK_FILE)`,
    /// ein eigenes `lock_path`-Feld wäre nur eine abgeleitete Kopie desselben
    /// Pfades (siehe [`Drop for WorkStore`](#impl-Drop-for-WorkStore) und
    /// [`WorkStore::open`], die ihn beide daraus neu bilden).
    dir: Option<PathBuf>,
    /// Wie viele Ereignis-Zeilen `Journal::open` beim Öffnen tatsächlich über
    /// `apply` eingespielt hat (siehe [`WorkStore::events_replayed_on_open`]).
    events_replayed_on_open: u64,
}

/// Legt (falls nötig) das Projektverzeichnis an und erwirbt exklusiv die
/// Sperrdatei darin — `create_new` ist dabei die Atomizität selbst: das
/// Betriebssystem lässt genau EINEN Aufrufer gewinnen, ein Exists-Check davor
/// wäre ein klassisches TOCTOU. Kein `fs2`/`fd-lock` nötig (Guidelines §4,
/// keine neue Dependency ohne Not) — eine `create_new`-Datei ist auf allen
/// drei Zielplattformen (Windows/Linux/musl) exklusiv genug für dieses MVP
/// mit genau einem Worker.
fn acquire_lock(dir: &Path) -> Result<(), WorkError> {
    std::fs::create_dir_all(dir).map_err(|e| WorkError::Io(format!("{}: {e}", dir.display())))?;
    let lock_path = dir.join(LOCK_FILE);
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let holder_pid =
                std::fs::read_to_string(&lock_path).unwrap_or_else(|_| "unbekannt".to_string());
            return Err(WorkError::Locked(format!(
                "Sperrdatei '{}' existiert bereits (angelegt von PID {holder_pid}) — vermutlich \
                 arbeitet schon ein anderer 'agentkit work'-Prozess an diesem Projekt. Beende \
                 ihn, oder entferne die Datei manuell, falls kein Prozess mehr läuft (z. B. nach \
                 einem Absturz) — 'run'/'resume' akzeptieren dafür auch '--force'.",
                lock_path.display()
            )));
        }
        Err(e) => return Err(WorkError::Io(format!("{}: {e}", lock_path.display()))),
    };
    // Best-effort: die PID ist eine Diagnose-Hilfe für die Fehlermeldung oben,
    // kein Teil der Sperr-Logik selbst — ein fehlgeschlagenes Schreiben macht
    // die Sperre nicht ungültig.
    let _ = write!(file, "{}", std::process::id());
    let _ = file.flush();
    Ok(())
}

impl WorkStore {
    /// Flüchtiger Store ohne Journal — für Tests und Läufe, die nichts
    /// hinterlassen sollen.
    pub fn in_memory() -> Self {
        WorkStore {
            state: RwLock::new(Arc::new(WorkState::default())),
            writer: Mutex::new(WriteState {
                journal: None,
                spare: None,
            }),
            dir: None,
            events_replayed_on_open: 0,
        }
    }

    /// Öffnet das Projektverzeichnis (legt es an) und spielt `work.jsonl` ab.
    /// Ein fehlendes Journal ist ein frisches Projekt, kein Fehler.
    ///
    /// Erwirbt zuerst exklusiv [`LOCK_FILE`] (Befund 1 des Code-Reviews) —
    /// ein zweiter `open`-Aufruf auf demselben Verzeichnis scheitert mit
    /// [`WorkError::Locked`], solange dieser Store (oder ein anderer Prozess)
    /// lebt. Die Sperre wird beim `Drop` des zurückgegebenen Stores wieder
    /// entfernt; scheitert das Öffnen NACH dem Erwerb (z. B. kaputtes
    /// Journal), wird sie hier sofort wieder entfernt — sonst bliebe eine
    /// Sperre für ein Projekt zurück, das nie erfolgreich offen war, und
    /// jeder folgende Versuch schlüge mit "gesperrt" fehl statt mit dem
    /// eigentlichen Fehler.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, WorkError> {
        let dir_path = dir.as_ref().to_path_buf();
        acquire_lock(&dir_path)?;
        // Holding the lock means no runner is alive: a request file is left
        // from one that was killed. Without this, `work pause`/`work cancel`
        // would take a later lock holder for a runner and leave a request
        // nobody reads (#297).
        crate::control::remove_stale(&dir_path);
        Self::open_locked(dir_path.clone()).map_err(|e| {
            let _ = std::fs::remove_file(dir_path.join(LOCK_FILE));
            e
        })
    }

    fn open_locked(dir_path: PathBuf) -> Result<Self, WorkError> {
        let journal_path = dir_path.join(JOURNAL_FILE);
        let (mut journal, state, events_replayed_on_open) = Journal::open(&journal_path)?;

        // Without compaction the journal of a long-lived project grows without
        // bound while its state stays small. This is the ONLY place in the
        // crate that gives up journal history on purpose (see
        // `Journal::rewrite`); a `checkpoint()` only appends. Thresholds and
        // their measurement: `REWRITE_MIN_BYTES`/`REWRITE_FACTOR`. Size and
        // line count come from the replay itself, not from a second
        // `metadata` call: a journal that was never replayed (0 lines) must
        // never be replaced by the empty default state.
        let journal_bytes = journal.replayed_bytes();
        // Serialize the state only once the file is large enough to matter.
        if journal_bytes >= REWRITE_MIN_BYTES {
            let line = journal::snapshot_line(state.seq, now_ms(), &state)?;
            if should_compact(journal.lines(), journal_bytes, line.len() as u64) {
                journal.rewrite(&line)?;
            }
        }

        Ok(WorkStore {
            state: RwLock::new(Arc::new(state)),
            writer: Mutex::new(WriteState {
                journal: Some(journal),
                spare: None,
            }),
            dir: Some(dir_path),
            events_replayed_on_open,
        })
    }

    /// Sperrfreier Lesepfad (Befund 0 der Handprobe): liest und spielt das
    /// Journal GENAUSO ab wie [`WorkStore::open`], nimmt dabei aber NIE
    /// [`LOCK_FILE`] und legt auch sonst nichts an — reine Lesebefehle
    /// (`status`/`items`/`events`/`list`/`watch`) sollen funktionieren,
    /// während ein `agentkit work run` im selben Verzeichnis die Sperre hält.
    /// `events` liest die Datei ohnehin schon direkt selbst und war nie
    /// betroffen; die anderen vier riefen bisher `WorkStore::open` und
    /// scheiterten deshalb mit [`WorkError::Locked`], solange ein Lauf aktiv war
    /// — für eine Laufzeit, deren erklärter Zweck stundenlange Läufe sind,
    /// genau der Moment, in dem man nachsehen will.
    ///
    /// Gibt einen [`WorkState`]-WERT zurück, keinen `WorkStore` — das ist die
    /// strukturelle Absicherung, nicht nur eine Konvention: `WorkState` hat
    /// keine `submit`/`submit_with`/`checkpoint`-Methode, also gibt es
    /// schlicht KEINEN Aufruf, über den ein Leser (versehentlich oder nicht)
    /// schreiben könnte — der Compiler weist das ab, nicht erst ein
    /// `WorkError` zur Laufzeit. Ein Wrapper-Typ mit einer internen
    /// „schreibgeschützt"-Markierung wäre schwächer: er bräuchte weiterhin
    /// eine `submit`-Methode, die dann bei jedem Aufruf erst zur Laufzeit
    /// prüfen müsste, ob sie das darf.
    ///
    /// Eine unvollständige letzte Journal-Zeile (ein Absturz — oder schlicht
    /// ein GERADE laufendes `append` eines anderen Prozesses) wird wie beim
    /// schreibenden Pfad toleriert und aus der Projektion verworfen, aber
    /// NICHT auf der Platte „repariert" (siehe `Journal::open_read_only`) —
    /// ein Leser darf die Datei nie verändern, während ein Schreiber sie
    /// vielleicht gerade hält.
    pub fn open_read_only(dir: impl AsRef<Path>) -> Result<WorkState, WorkError> {
        let journal_path = dir.as_ref().join(JOURNAL_FILE);
        Journal::open_read_only(&journal_path)
    }

    /// Upgrades the journal in `dir` from an older `schema_version` to the
    /// current `SCHEMA_VERSION` (`agentkit work migrate`). Takes the project lock
    /// like every writer, so it never rewrites the journal of a live run, and
    /// releases it again. A current journal is left alone; an unknown version
    /// is an error and changes nothing. See `journal::migrate` for the backup
    /// and the checks before the file is replaced.
    pub fn migrate(dir: impl AsRef<Path>) -> Result<MigrationReport, WorkError> {
        let dir = dir.as_ref();
        let journal_path = dir.join(JOURNAL_FILE);
        if !journal_path.is_file() {
            return Err(WorkError::NotFound(format!(
                "no journal at '{}'",
                journal_path.display()
            )));
        }
        acquire_lock(dir)?;
        // Same as `open`: holding the lock means no runner is alive, so a
        // request file is left from a killed one. Left in place, `work
        // cancel` would report success to nobody during the migration.
        crate::control::remove_stale(dir);
        let result = journal::migrate(&journal_path);
        let _ = std::fs::remove_file(dir.join(LOCK_FILE));
        result
    }

    /// Entfernt eine vorhandene Sperrdatei ohne sie zu prüfen — der Ausweg für
    /// `--force` an `agentkit work run`/`resume`, wenn ein abgestürzter
    /// Prozess (`SIGKILL`, harter Absturz) sie hinterlassen hat und nie mehr
    /// selbst aufräumen kann. Kein Fehler, wenn keine Sperre existiert.
    ///
    /// Bewusst KEIN automatischer "PID lebt nicht mehr, also aufräumen"-Check:
    /// das Betriebssystem vergibt PIDs irgendwann neu, "lebt Prozess X noch"
    /// ist plattformübergreifend (Windows/Linux) nicht zuverlässig zu
    /// beantworten, und ein FALSCHES "tot" würde eine Sperre entfernen, die
    /// tatsächlich noch einen lebenden Schreiber schützt — genau der Schaden,
    /// den die Sperre verhindern soll. Das Entfernen bleibt deshalb ein
    /// bewusster, expliziter Schritt des Bedieners (`--force`), nie ein
    /// automatischer.
    pub fn force_unlock(dir: impl AsRef<Path>) -> std::io::Result<()> {
        match std::fs::remove_file(dir.as_ref().join(LOCK_FILE)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Wie viele Ereignis-Zeilen dieser Store beim Öffnen tatsächlich über
    /// `apply` eingespielt hat — NICHT die Gesamtzeilenzahl des Journals.
    /// Reine Beobachtungs-Naht für Tests (siehe `Journal::open`-Doku): belegt
    /// messbar, dass die Wiederaufnahme nur die Ereignisse NACH der letzten
    /// Snapshot-Zeile verarbeitet, nicht die gesamte Historie davor.
    pub fn events_replayed_on_open(&self) -> u64 {
        self.events_replayed_on_open
    }

    /// Verzeichnis des Projekts (`None` bei [`WorkStore::in_memory`]).
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// Ein konsistenter, unveränderlicher Stand. Genau ein kurzer Read-Lock —
    /// alles Weitere läuft sperrfrei auf dem zurückgegebenen `Arc`.
    pub fn snapshot(&self) -> Arc<WorkState> {
        self.state
            .read()
            .expect("Work-State-Lock nicht poisoned")
            .clone()
    }

    /// Applies one event. The order is an invariant (see the module docs):
    /// 1. Run `apply()` on a state no reader can see. If that fails (invalid
    ///    event, forbidden transition), nothing is written and the old state
    ///    stays exactly as it was.
    /// 2. Append to the journal (write and flush, no `fsync`): from here on the
    ///    event survives a crash of the process, but not a power loss.
    /// 3. Publish the new snapshot: from here on EVERY reader sees it.
    ///
    /// Thin wrapper around [`WorkStore::submit_with`] for the more common case
    /// that the event is already built and needs no ID from the current state.
    pub fn submit(&self, event: WorkEvent) -> Result<u64, WorkError> {
        self.submit_with(move |_state| Ok(event))
            .map(|(seq, _)| seq)
    }

    /// Wie [`WorkStore::submit`], baut das Ereignis aber ERST INNERHALB des
    /// Schreiber-Locks aus dem dann gültigen Zustand. Nur so darf eine ID
    /// vergeben werden: `WorkState::next_*_id()` außerhalb des Locks zu lesen
    /// und das Ereignis danach zu submitten ist ein Rennen — zwei parallele
    /// Tool-Aufrufe (der Agent-Kern führt mehrere Tool-Aufrufe EINER
    /// Modellantwort parallel in `std::thread::scope` aus) berechnen dieselbe
    /// ID, und der zweite `submit` überschreibt den ersten Datensatz still.
    /// Gibt zusätzlich das tatsächlich angewandte Ereignis zurück, weil der
    /// Aufrufer die im Lock vergebene ID sonst nicht erfährt.
    ///
    /// Dieselbe Reihenfolge-Invariante wie `submit`: schlägt `build` fehl
    /// (z. B. eine zyklische Abhängigkeit), wird nichts geschrieben — weder
    /// Journal noch Snapshot ändern sich.
    pub fn submit_with<F>(&self, build: F) -> Result<(u64, WorkEvent), WorkError>
    where
        F: FnOnce(&WorkState) -> Result<WorkEvent, WorkError>,
    {
        let mut writer = self.writer.lock().expect("Work-Writer-Lock nicht poisoned");
        let current = self.snapshot();

        let event = build(&current)?;

        let mut next = writer.private_copy(&current);
        next.apply(&event)?;
        let seq = current.seq + 1;
        next.seq = seq;

        if let Some(journal) = writer.journal.as_mut() {
            journal.append(seq, now_ms(), &event)?;
        }

        self.publish(&mut writer, current, next, event.clone());
        Ok((seq, event))
    }

    /// Makes `next` (= `current` plus `event`) visible to readers and keeps
    /// `current` as the spare of the next commit. Never fails: the journal
    /// already holds the event.
    fn publish(
        &self,
        writer: &mut WriteState,
        current: Arc<WorkState>,
        next: WorkState,
        event: WorkEvent,
    ) {
        *self.state.write().expect("work state lock not poisoned") = Arc::new(next);
        writer.spare = Some((current, event));
    }

    /// Schreibt einen Checkpoint: journalt `CheckpointCreated` auf einer Kopie
    /// des Zustands (bumpt `seq`, mutiert sonst nichts — reine
    /// Journal-Markierung, siehe `state::apply`) und HÄNGT genau diesen Stand
    /// über [`Journal::append_snapshot`] als neue Zeile an. Das Journal wird
    /// dabei NICHT gekürzt — die Historie bleibt vollständig erhalten, nur
    /// der Replay-Startpunkt für den nächsten `WorkStore::open` wandert auf
    /// diese Zeile (siehe `Journal::open`). Ein früherer Entwurf rief hier
    /// `Journal::rewrite` und ersetzte damit das GESAMTE Journal durch diese
    /// eine Zeile — nach dem ersten abgeschlossenen Work Item zeigte
    /// `agentkit work events` dann nur noch "snapshot" statt der Zeitleiste,
    /// die §14 des Konzepts als Zweck des Event-Logs nennt (Audit, Debugging,
    /// Replay von Fehlerfällen). Echte Kompaktierung passiert seitdem nur
    /// noch in `WorkStore::open`, oberhalb einer Schwelle (siehe dort).
    ///
    /// Ohne Journal (`in_memory`) ein No-Op, das den Snapshot trotzdem
    /// fortschreibt, damit der zurückgegebene `seq`-Wert stimmt.
    pub fn checkpoint(&self) -> Result<u64, WorkError> {
        let mut writer = self.writer.lock().expect("work writer lock not poisoned");
        self.checkpoint_locked(&mut writer)
    }

    fn checkpoint_locked(&self, writer: &mut WriteState) -> Result<u64, WorkError> {
        let current = self.snapshot();
        let at = now_ms();
        let seq = current.seq + 1;

        let event = WorkEvent::CheckpointCreated { seq, at_ms: at };
        let mut next = writer.private_copy(&current);
        next.apply(&event)?;
        next.seq = seq;

        if let Some(journal) = writer.journal.as_mut() {
            journal.append_snapshot(seq, at, &next)?;
        }

        self.publish(writer, current, next, event);
        Ok(seq)
    }

    /// The intermediate checkpoint of a run: [`checkpoint`](Self::checkpoint),
    /// but only once the events since the last snapshot take at least as many
    /// bytes as that snapshot and at least [`CHECKPOINT_MIN_BYTES`]. `None` if
    /// none was due or there is no journal.
    ///
    /// Every snapshot is then paid for by at least its own size in events, so
    /// all snapshots together stay about as large as the events and the
    /// journal grows linearly (#402). A snapshot after every attempt made it
    /// grow with the square of the item count. Skipping one loses nothing:
    /// every event is in the journal already, a restart only replays more.
    pub(crate) fn checkpoint_if_due(&self) -> Result<Option<u64>, WorkError> {
        // One lock for the check and the write: a checkpoint in between would
        // otherwise be followed by a second one without any new event.
        let mut writer = self.writer.lock().expect("work writer lock not poisoned");
        let due = writer
            .journal
            .as_ref()
            .is_some_and(|journal| journal.grown_by_a_snapshot(CHECKPOINT_MIN_BYTES));
        if !due {
            return Ok(None);
        }
        self.checkpoint_locked(&mut writer).map(Some)
    }

    /// Zeilen im Journal (Tests/Diagnose); `None` ohne Journal.
    pub fn journal_lines(&self) -> Option<u64> {
        let writer = self.writer.lock().expect("Work-Writer-Lock nicht poisoned");
        writer.journal.as_ref().map(Journal::lines)
    }
}

impl std::fmt::Debug for WorkStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snapshot = self.snapshot();
        f.debug_struct("WorkStore")
            .field("seq", &snapshot.seq)
            .field("items", &snapshot.items.len())
            .field("dir", &self.dir)
            .finish()
    }
}

impl Drop for WorkStore {
    /// Gibt die Sperrdatei wieder frei, damit ein normaler (nicht
    /// abgestürzter) Programmablauf keine Altlast hinterlässt — jeder Test,
    /// der `WorkStore::open` auf demselben Verzeichnis mehrfach NACHEINANDER
    /// aufruft (Neustart-Simulation), verlässt sich darauf, dass der vorherige
    /// Store seine Sperre hier tatsächlich löst. Best-effort: ein
    /// fehlgeschlagenes `remove_file` (Datei schon weg, Berechtigung) wird
    /// stillschweigend ignoriert — ein `Drop` darf nicht paniken.
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(LOCK_FILE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{RunStatus, WorkRun};

    fn start_run(store: &WorkStore, n: u64) -> Result<u64, WorkError> {
        store.submit(WorkEvent::RunStarted {
            run: WorkRun {
                id: format!("R-{n}"),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: n,
                completed_at_ms: None,
                base_revision: None,
                base_branch: None,
                completion_reason: None,
            },
        })
    }

    /// Address of a record inside a state: a clone allocates new map nodes, a
    /// reused state keeps them.
    fn first_run(state: &WorkState) -> *const WorkRun {
        &state.runs["R-1"]
    }

    fn spare_run(store: &WorkStore) -> *const WorkRun {
        first_run(&store.writer.lock().unwrap().spare.as_ref().unwrap().0)
    }

    #[test]
    fn a_commit_reuses_the_replaced_state_unless_a_reader_holds_it() {
        let store = WorkStore::in_memory();
        for n in 1..=3 {
            start_run(&store, n).unwrap();
        }
        let spare = spare_run(&store);
        start_run(&store, 4).unwrap();
        assert_eq!(first_run(&store.snapshot()), spare, "reused, not cloned");

        // Replaced by the next commit, so the one after that needs a clone.
        let held = store.snapshot();
        start_run(&store, 5).unwrap();
        start_run(&store, 6).unwrap();
        assert_ne!(first_run(&store.snapshot()), first_run(&held));
        assert_eq!(held.runs.len(), 4, "a held snapshot never changes");
        assert_eq!(store.snapshot().runs.len(), 6);
    }

    #[test]
    fn a_failed_journal_write_changes_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "agentkit_work_failed_append_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = WorkStore::open(&dir).unwrap();
        for n in 1..=3 {
            start_run(&store, n).unwrap();
        }
        let before = store.snapshot();
        let expected = (*before).clone();

        // A directory in place of the journal file makes every append fail.
        let blocked_path = dir.join("blocked");
        let (blocked, ..) = Journal::open(&blocked_path).unwrap();
        std::fs::create_dir(&blocked_path).unwrap();
        let journal = store.writer.lock().unwrap().journal.replace(blocked);
        for _ in 0..2 {
            assert!(matches!(start_run(&store, 4), Err(WorkError::Io(_))));
            assert!(matches!(store.checkpoint(), Err(WorkError::Io(_))));
            assert_eq!(*store.snapshot(), expected);
        }
        store.writer.lock().unwrap().journal = journal;

        // The rejected event left no trace: its ID is still free.
        assert_eq!(start_run(&store, 4).unwrap(), 4);
        start_run(&store, 5).unwrap();
        assert_eq!(*before, expected);
        let live = store.snapshot();
        drop(store);
        assert_eq!(WorkStore::open_read_only(&dir).unwrap(), *live);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn compaction_needs_replayed_lines_bytes_and_factor() {
        let big = REWRITE_MIN_BYTES;
        // Review finding: nothing replayed (e.g. `exists()` failed on a
        // transient error) must never overwrite a large file with an empty state.
        assert!(!should_compact(0, big, 10));
        assert!(should_compact(1, big, 10));
        assert!(!should_compact(1, big - 1, 10));
        // File below `REWRITE_FACTOR` x the snapshot line: rewrite gains too little.
        let snapshot = big / REWRITE_FACTOR;
        assert!(!should_compact(5, big, snapshot));
        assert!(should_compact(5, big, snapshot - 1));
    }
}
