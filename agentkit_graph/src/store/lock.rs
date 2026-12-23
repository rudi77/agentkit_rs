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

/// Follows the PID in a [`LOCK_FILE`] whose holder also has the system lock.
/// Whoever gets that lock knows that such a file is a leftover. Without the
/// mark it is from an older version (or a file system without locks), and its
/// holder may be alive although the system lock is free.
const OS_LOCK_MARK: &str = "os-lock";

/// From this age on a lock file without [`OS_LOCK_MARK`] counts as left behind,
/// even if its holder cannot be shown to be dead (no `/proc`, or the PID is in
/// use again). Far beyond any commit, and short enough that nobody has to
/// clean up by hand.
const STALE_AFTER: Duration = Duration::from_secs(30);

/// How long to wait for another commit. Longer than [`STALE_AFTER`], so a
/// waiter can still take over a leftover.
const WAIT: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_millis(3);

/// How long Windows may deny access to the lock file without a break before the
/// denial counts as a real error, such as a directory without write permission.
const DENIED_LIMIT: Duration = Duration::from_secs(2);

/// Whether Windows only blocks the lock file for the moment. A deleted file that
/// another process still has open keeps its name until it is closed: access
/// denied (5). A scanner may hold it: sharing violation (32).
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
        let os_locked = loop {
            match os_lock.try_lock() {
                Ok(true) => break true,
                Ok(false) => wait_for_holder(&path, deadline)?,
                // No system locks here: LOCK_FILE alone keeps others out.
                Err(_) => break false,
            }
        };

        let mut taken_over = false;
        loop {
            match open_lock_file(&path, OpenOptions::new().write(true).create_new(true)) {
                Ok(mut file) => {
                    // Best effort: without the content the age limit counts.
                    let mark = if os_locked { OS_LOCK_MARK } else { "" };
                    let _ = write!(file, "{} {mark}", std::process::id());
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
                    if is_stale(&path, os_locked) && take_over(&path, os_locked) {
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

/// Is the lock file left over from a holder that is gone? `os_locked`: the
/// caller has the system lock. `false` for a file that has just disappeared:
/// the caller tries to create it again.
fn is_stale(path: &Path, os_locked: bool) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    let text = std::fs::read_to_string(path).unwrap_or_default();
    if os_locked && text.ends_with(OS_LOCK_MARK) {
        return true;
    }
    if let Ok(pid) = text.trim().parse::<u32>() {
        // Without libc only Linux has a way to ask. The own PID is never dead
        // (a second store in the same process).
        if pid != std::process::id()
            && Path::new("/proc/self").exists()
            && !Path::new(&format!("/proc/{pid}")).exists()
        {
            return true;
        }
    }
    meta.modified()
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age > STALE_AFTER)
}

/// Clears a leftover lock file away; `true` if it really was one.
///
/// Not just `remove_file`: between the check and the removal another waiter (an
/// older version, or any on a file system without locks) may have replaced the
/// leftover, and the removal would hit its fresh lock. Renaming is atomic, so
/// one caller gets a given file, and only then is it checked WHAT it got. A
/// living lock goes back to its place (`hard_link` fails instead of overwriting
/// if there is one again). A window of microseconds remains, open only when a
/// crash in the middle of a commit and two waiters come together.
fn take_over(path: &Path, os_locked: bool) -> bool {
    let grave = path.with_file_name(format!(
        "{LOCK_FILE}.stale-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::rename(path, &grave).is_err() {
        return false;
    }
    let stale = is_stale(&grave, os_locked);
    if !stale {
        let _ = std::fs::hard_link(&grave, path);
    }
    let _ = std::fs::remove_file(&grave);
    stale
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
            let old = SystemTime::now() - STALE_AFTER - Duration::from_secs(5);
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

    fn write_lock(root: &Path, content: &str, age_secs: u64) -> PathBuf {
        let path = root.join(LOCK_FILE);
        let mut file = File::create(&path).unwrap();
        write!(file, "{content}").unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(age_secs))
            .unwrap();
        path
    }

    /// An older version never takes the system lock, so getting it says nothing
    /// about its holder: a commit of several seconds must not lose its lock.
    #[test]
    fn a_living_older_version_keeps_its_lock() {
        let root = temp_root("legacy_alive");
        let pid = std::process::id().to_string();
        let path = write_lock(&root, &pid, 10);
        let waiter = {
            let root = root.clone();
            std::thread::spawn(move || CommitLock::acquire(&root).map(|_| ()))
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiter.is_finished());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), pid);
        std::fs::remove_file(&path).unwrap();
        waiter.join().unwrap().unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    /// A crashed holder of this version is known at once under the system lock;
    /// without system locks its mark proves nothing.
    #[test]
    fn a_marked_leftover_is_taken_over_only_under_the_system_lock() {
        let root = temp_root("marked");
        let content = format!("{} {OS_LOCK_MARK}", std::process::id());
        let path = write_lock(&root, &content, 0);
        assert!(!is_stale(&path, false));
        let begin = Instant::now();
        drop(CommitLock::acquire(&root).unwrap());
        assert!(begin.elapsed() < STALE_AFTER / 2);
        assert_ne!(read_stamp(&root), "", "a takeover writes a stamp");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Two waiters saw the same leftover and the other one was faster: the
    /// takeover finds the fresh lock and leaves it in place.
    #[test]
    fn a_late_takeover_does_not_remove_a_fresh_lock() {
        let root = temp_root("late");
        let pid = std::process::id().to_string();
        let path = write_lock(&root, &pid, 0);
        for os_locked in [false, true] {
            assert!(!take_over(&path, os_locked));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), pid);
        }
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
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
