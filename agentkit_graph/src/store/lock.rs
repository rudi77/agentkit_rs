//! Sperre je Commit und der Stempel, an dem ein Store fremde Commits erkennt.
//!
//! Zwei Prozesse auf demselben Bundle vergaben früher dieselben IDs: jeder
//! zählte von seinem eigenen Stand beim Öffnen weiter. Das lösen:
//!
//! - [`OS_LOCK_FILE`] carries the operating system lock of a commit, **only for
//!   the duration of the commit**, not of the process: two open stores on one
//!   bundle (two terminals in one workspace) are the normal case. The system
//!   releases it after a crash. The file stays, see [`agentkit::file_lock`].
//!   Beside it the holder creates [`LOCK_FILE`]: agentkit versions before the
//!   system lock know only the existence of that file.
//! - [`STAMP_FILE`] wird am ENDE jedes Commits neu geschrieben. Wer die Sperre
//!   hält und einen anderen Stempel vorfindet als den zuletzt gesehenen, lädt
//!   das Bundle neu, bevor er IDs vergibt.
//!
//! Lesen sperrt nie: weder `open_read_only` noch ein Snapshot fasst eine der
//! Dateien an.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use agentkit::file_lock::FileLock;

use crate::error::GraphError;
use crate::model::GraphRevision;

pub(crate) const LOCK_FILE: &str = "graph.lock";
pub(crate) const OS_LOCK_FILE: &str = "graph.lock.os";
pub(crate) const STAMP_FILE: &str = "graph.stamp";

/// From this age on a [`LOCK_FILE`] is a leftover. Whoever asks holds the
/// system lock, so the file is from a crashed commit or from an older agentkit
/// version, whose commit takes milliseconds.
const LEFTOVER_AFTER: Duration = Duration::from_secs(2);

/// The same without the system lock (a file system that has none): a living
/// holder of this version is possible too, so the limit is far beyond a commit.
const LEFTOVER_AFTER_UNLOCKED: Duration = Duration::from_secs(30);

/// How long to wait for another commit. Longer than
/// [`LEFTOVER_AFTER_UNLOCKED`], so a waiter can still take over a leftover.
const WAIT: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_millis(3);

/// How long Windows may deny access to the lock file without a break before the
/// denial counts as a real error, such as a directory without write permission.
const DENIED_LIMIT: Duration = Duration::from_secs(2);

/// Whether Windows only blocks the lock file for the moment. A deleted file that
/// another process still has open keeps its name until it is closed: access denied (5). A scanner may hold it: sharing violation (32).
/// Other systems never report a lock in use this way.
fn is_busy(e: &std::io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32))
}

/// Opens a lock file, waiting out a short denial on Windows.
fn open_lock_file(path: &Path, options: &OpenOptions) -> std::io::Result<File> {
    let begin = Instant::now();
    loop {
        match options.open(path) {
            Err(e) if is_busy(&e) && begin.elapsed() < DENIED_LIMIT => std::thread::sleep(POLL),
            result => return result,
        }
    }
}

/// Macht Namen und Stempel innerhalb eines Prozesses eindeutig — zwei Stores
/// im selben Prozess teilen sich die PID.
static COUNTER: AtomicU64 = AtomicU64::new(0);

fn io_err(path: &Path, e: std::io::Error) -> GraphError {
    GraphError::Io(format!("{}: {e}", path.display()))
}

/// The held commit lock, released on `Drop`: first [`LOCK_FILE`] goes, then
/// the system lock.
pub(crate) struct CommitLock {
    path: PathBuf,
    _os_lock: FileLock,
}

impl CommitLock {
    /// Takes the lock in `root` (creates the directory if needed) and waits for
    /// a living holder.
    ///
    /// A leftover [`LOCK_FILE`] means that its holder died in the MIDDLE of a
    /// commit: documents may lie on disk that no stamp announced. So a new
    /// stamp is written at once, and every store, this one included, reloads.
    pub(crate) fn acquire(root: &Path) -> Result<CommitLock, GraphError> {
        std::fs::create_dir_all(root).map_err(|e| io_err(root, e))?;
        let path = root.join(LOCK_FILE);
        let deadline = Instant::now() + WAIT;

        let os_path = root.join(OS_LOCK_FILE);
        let os_file = open_lock_file(
            &os_path,
            OpenOptions::new().write(true).create(true).truncate(false),
        )
        .map_err(|e| io_err(&os_path, e))?;
        let os_lock = FileLock::new(os_file);
        let leftover_after = loop {
            match os_lock.try_lock() {
                Ok(true) => break LEFTOVER_AFTER,
                Ok(false) => wait_for_holder(&path, deadline)?,
                // No system locks here: LOCK_FILE alone keeps others out.
                Err(_) => break LEFTOVER_AFTER_UNLOCKED,
            }
        };

        let mut taken_over = false;
        loop {
            match open_lock_file(&path, OpenOptions::new().write(true).create_new(true)) {
                Ok(mut file) => {
                    // Best effort: the PID only serves the error message.
                    let _ = write!(file, "{}", std::process::id());
                    let lock = CommitLock {
                        path,
                        _os_lock: os_lock,
                    };
                    if taken_over {
                        write_stamp(root, 0)?;
                    }
                    return Ok(lock);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_older_than(&path, leftover_after) && std::fs::remove_file(&path).is_ok() {
                        taken_over = true;
                    } else {
                        wait_for_holder(&path, deadline)?;
                    }
                }
                Err(e) => return Err(io_err(&path, e)),
            }
        }
    }
}

impl Drop for CommitLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// One pause while another commit holds the lock; an error after `deadline`.
fn wait_for_holder(path: &Path, deadline: Instant) -> Result<(), GraphError> {
    if Instant::now() < deadline {
        std::thread::sleep(POLL);
        return Ok(());
    }
    let holder = std::fs::read_to_string(path).unwrap_or_default();
    Err(GraphError::Io(format!(
        "{}: the bundle has been locked for more than {} s (PID {}). Is another process still \
         writing there?",
        path.display(),
        WAIT.as_secs(),
        if holder.is_empty() {
            "unknown"
        } else {
            &holder
        }
    )))
}

/// `false` for a file that has just gone: the caller tries to create it again.
fn is_older_than(path: &Path, limit: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age > limit)
}

/// Der zuletzt geschriebene Stempel; leer, wenn es (noch) keinen gibt — ein
/// Bundle aus der Zeit vor der Sperre hat keinen, und „kein Stempel" ist
/// selbst ein vergleichbarer Zustand.
pub(crate) fn read_stamp(root: &Path) -> String {
    std::fs::read_to_string(root.join(STAMP_FILE)).unwrap_or_default()
}

/// Schreibt einen neuen, nie zuvor vergebenen Stempel und liefert ihn zurück.
/// Nur unter gehaltener [`CommitLock`] aufrufen.
///
/// Die Revision steht nur der Lesbarkeit wegen darin; verglichen wird der
/// ganze Text auf Gleichheit.
pub(crate) fn write_stamp(root: &Path, revision: GraphRevision) -> Result<String, GraphError> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let stamp = format!(
        "{revision} {} {} {nanos}\n",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    crate::okf::bundle::write_file_atomic(&root.join(STAMP_FILE), &stamp)?;
    Ok(stamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("graph_lock_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn die_sperre_wird_beim_drop_freigegeben() {
        let root = temp_root("drop");
        {
            let _lock = CommitLock::acquire(&root).unwrap();
            assert!(root.join(LOCK_FILE).exists());
        }
        assert!(!root.join(LOCK_FILE).exists());
        std::fs::remove_dir_all(&root).ok();
    }

    /// Eine Sperre mit der PID eines toten Prozesses blockiert nicht — und
    /// hinterlässt einen neuen Stempel, damit jeder Store neu lädt.
    #[test]
    fn eine_verwaiste_sperre_wird_uebernommen() {
        let root = temp_root("verwaist");
        // Ein Kindprozess, der schon beendet ist: seine PID ist sicher tot.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        child.wait().unwrap();
        std::fs::write(root.join(LOCK_FILE), dead_pid.to_string()).unwrap();
        // Ohne /proc greift nur die Altersgrenze — dann die Datei altern lassen.
        if !Path::new("/proc/self").exists() {
            let old = SystemTime::now() - LEFTOVER_AFTER - Duration::from_secs(5);
            let file = OpenOptions::new()
                .write(true)
                .open(root.join(LOCK_FILE))
                .unwrap();
            file.set_modified(old).unwrap();
        }
        let vorher = read_stamp(&root);

        let begin = Instant::now();
        let lock = CommitLock::acquire(&root).unwrap();
        assert!(
            begin.elapsed() < Duration::from_secs(5),
            "übernommen, nicht ausgesessen"
        );
        assert_ne!(
            read_stamp(&root),
            vorher,
            "Übernahme schreibt einen Stempel"
        );
        drop(lock);
        assert!(!root.join(LOCK_FILE).exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn eine_lebende_sperre_wird_abgewartet() {
        let root = temp_root("lebend");
        let lock = CommitLock::acquire(&root).unwrap();
        let root2 = root.clone();
        let waiter = std::thread::spawn(move || {
            let begin = Instant::now();
            let _lock = CommitLock::acquire(&root2).unwrap();
            begin.elapsed()
        });
        std::thread::sleep(Duration::from_millis(80));
        drop(lock);
        let waited = waiter.join().unwrap();
        assert!(waited >= Duration::from_millis(50), "{waited:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn jeder_stempel_ist_neu() {
        let root = temp_root("stempel");
        assert_eq!(read_stamp(&root), "");
        let a = write_stamp(&root, 7).unwrap();
        let b = write_stamp(&root, 7).unwrap();
        assert_ne!(a, b);
        assert_eq!(read_stamp(&root), b);
        std::fs::remove_dir_all(&root).ok();
    }

    /// The system lock alone keeps a second writer out, whatever the age of
    /// the holder's file.
    #[test]
    fn a_living_holder_is_never_taken_for_a_leftover() {
        let root = temp_root("old_but_alive");
        let lock = CommitLock::acquire(&root).unwrap();
        let old = SystemTime::now() - Duration::from_secs(3600);
        let file = OpenOptions::new()
            .write(true)
            .open(root.join(LOCK_FILE))
            .unwrap();
        file.set_modified(old).unwrap();
        let waiter = {
            let root = root.clone();
            std::thread::spawn(move || CommitLock::acquire(&root).map(|_| ()))
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiter.is_finished());
        assert!(root.join(LOCK_FILE).exists());
        drop(lock);
        waiter.join().unwrap().unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    /// Denies (or allows again) creating files in `dir`, for everyone.
    #[cfg(windows)]
    fn deny_new_files(dir: &Path, deny: bool) {
        let rule: &[&str] = if deny {
            &["/deny", "*S-1-1-0:(WD)"]
        } else {
            &["/remove:d", "*S-1-1-0"]
        };
        let done = std::process::Command::new("icacls")
            .arg(dir)
            .args(rule)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(done.success());
    }

    /// Without write permission the real error comes soon, not after [`WAIT`].
    #[cfg(windows)]
    #[test]
    fn a_read_only_directory_reports_access_denied_quickly() {
        let root = temp_root("read_only");
        deny_new_files(&root, true);
        let begin = Instant::now();
        let result = CommitLock::acquire(&root);
        let waited = begin.elapsed();
        deny_new_files(&root, false);

        let error = result.err().expect("no lock").to_string();
        assert!(error.contains("os error 5"), "{error}");
        assert!(waited >= DENIED_LIMIT, "{waited:?}");
        assert!(waited < WAIT / 3, "{waited:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Windows denies access for a moment while a deleted lock file is still
    /// open elsewhere. That is a lock about to be free, not an error.
    #[cfg(windows)]
    #[test]
    fn a_short_denial_is_waited_out() {
        let root = temp_root("short_denial");
        deny_new_files(&root, true);
        let (started, start) = std::sync::mpsc::channel();
        let waiter = {
            let root = root.clone();
            std::thread::spawn(move || {
                started.send(()).unwrap();
                let begin = Instant::now();
                CommitLock::acquire(&root).map(|_lock| begin.elapsed())
            })
        };
        start.recv().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        deny_new_files(&root, false);
        // It met the denial and did not just start after it.
        let waited = waiter.join().unwrap().unwrap();
        assert!(waited >= Duration::from_millis(100), "{waited:?}");
        std::fs::remove_dir_all(&root).ok();
    }
}
