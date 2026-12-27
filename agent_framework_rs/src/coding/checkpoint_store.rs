//! On-disk copy of the `/undo` stack, so a resumed session can still undo the
//! file edits of an earlier process (issue #88). Opt-in: the frontends turn it
//! on only with `"persist_undo": true` in `config.json` and a session.
//!
//! One JSON file per checkpoint, named by a rising sequence number, in a
//! private directory below the config dir (`<config_dir>/checkpoints/<project>/<session>/`,
//! see [`crate::checkpoint_dir_for`]), never in the workspace. The files are
//! copies of edited files, `.env` included; that is why the directory is
//! owner-only on unix and why `agentkit checkpoints purge` exists.
//!
//! Next to the entries: `binding.json` (the workspace and session the entries
//! belong to; a directory bound to another workspace is not loaded) and
//! `lock`, held for the life of the process, so two processes never share a
//! stack.
//!
//! The store mirrors the in-memory stack in `coding.rs`; that stack decides
//! about limits, the store only follows (`push`, `drop_oldest`, `drop_newest`).
//! A broken or half-written file never stops a session: it is skipped with a
//! warning on load, and a failed write leaves the in-memory undo working.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use crate::config::{self, private_options};
use crate::file_lock::FileLock;

use super::stable_path;
use super::undo::{
    Checkpoint, Vorzustand, CHECKPOINT_MAX_BYTES, CHECKPOINT_MAX_ENTRIES,
    CHECKPOINT_MAX_TOTAL_BYTES,
};

/// Largest entry file read back. JSON escaping can grow a 1 MiB text up to six
/// times (`\u0000`); anything bigger was not written by this module.
const MAX_FILE_BYTES: u64 = 6 * CHECKPOINT_MAX_BYTES as u64 + 64 * 1024;

const BINDING_FILE: &str = "binding.json";
const LOCK_FILE: &str = "lock";

/// A directory used this recently is never swept as an orphan: a new session
/// writes its first checkpoint before its session file exists.
const SWEEP_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Length and FNV-1a (64 bit) hash of a file's content. No dependency and
/// stable across Rust versions, unlike `DefaultHasher`. Not a security
/// boundary: it only tells "still as the edit left it" from "changed since".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Fingerprint {
    len: u64,
    hash: u64,
}

impl Fingerprint {
    pub(crate) fn of(bytes: &[u8]) -> Self {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in bytes {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        Fingerprint {
            len: bytes.len() as u64,
            hash,
        }
    }

    /// `None` for anything but a readable regular file (a pipe would block)
    /// and for more than `max` bytes.
    pub(crate) fn of_file(path: &Path, max: u64) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > max {
            return None;
        }
        let mut bytes = Vec::new();
        let file = File::open(path).ok()?;
        file.take(max + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= max).then(|| Self::of(&bytes))
    }

    /// Reads at most as much as the recorded content had.
    pub(crate) fn matches_file(self, path: &Path) -> bool {
        Self::of_file(path, self.len) == Some(self)
    }
}

pub(crate) struct CheckpointStore {
    dir: PathBuf,
    /// File number per stack entry, oldest first. Same length and order as the
    /// in-memory stack. `None` = this entry is not on disk (recorded before
    /// the store existed, or the sequence ran out). An id is kept even when its
    /// write fails, so removing "the oldest n" always hits the right files.
    ids: Vec<Option<u64>>,
    next: u64,
    /// Disk failures are reported once per kind and process, not per edit.
    write_warned: bool,
    delete_warned: bool,
    /// Held, not read: the OS lock on it ends with the process.
    _lock: FileLock,
}

/// What [`CheckpointStore::open`] found: the store, the checkpoints already on
/// disk (oldest first) and one warning per file it had to skip.
pub(crate) type Opened = (CheckpointStore, Vec<Checkpoint>, Vec<String>);

impl CheckpointStore {
    /// Opens (and creates) `dir`, locks it, checks that it belongs to
    /// `workspace` and reads the newest checkpoints within the stack limits;
    /// older ones are deleted unread. `Err` when the directory cannot be used:
    /// not creatable or listable, locked by another process, or bound to
    /// another workspace.
    pub(crate) fn open(dir: &Path, workspace: &Path, session: &Path) -> Result<Opened, String> {
        let at = |e: &dyn std::fmt::Display| format!("{}: {e}", dir.display());
        create_private_dir(dir).map_err(|e| at(&e))?;
        let lock = acquire_lock(dir)?;
        let workspace = stable_path(workspace);
        match read_binding(dir) {
            Ok(Some((bound, _))) if bound != workspace => {
                return Err(format!(
                    "{} belongs to workspace {}, not {}",
                    dir.display(),
                    bound.display(),
                    workspace.display()
                ))
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                write_binding(dir, &workspace, &stable_path(session)).map_err(|e| at(&e))?
            }
            Err(e) => {
                return Err(at(&format!(
                    "unreadable {BINDING_FILE} ({e}); `agentkit checkpoints purge` clears it"
                )))
            }
        }

        let mut ids = Vec::new();
        for path in std::fs::read_dir(dir)
            .map_err(|e| at(&e))?
            .flatten()
            .map(|e| e.path())
        {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            // A temp file is a write that never reached its rename.
            if name.ends_with(".tmp") {
                let _ = std::fs::remove_file(&path);
            } else if let Some(id) = entry_id(&name) {
                ids.push(id);
            }
        }
        // Newest first: the limits keep the newest, so older files need not
        // even be read once the stack is full.
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let next = match ids.first() {
            Some(id) => id.checked_add(1).ok_or_else(|| at(&"sequence exhausted"))?,
            None => 0,
        };
        let mut kept: Vec<(u64, Checkpoint)> = Vec::new();
        let mut total = 0usize;
        let mut full = false;
        let mut warnings = Vec::new();
        for id in ids {
            let path = entry_path(dir, id);
            if full {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            match read_entry(&path) {
                Ok(cp) => {
                    let bytes = content_len(&cp);
                    if kept.len() >= CHECKPOINT_MAX_ENTRIES
                        || (!kept.is_empty() && total + bytes > CHECKPOINT_MAX_TOTAL_BYTES)
                    {
                        full = true;
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    total += bytes;
                    kept.push((id, cp));
                }
                // Maybe only unreadable right now: keep the file.
                Err(EntryError::Io(e)) => {
                    warnings.push(format!("undo checkpoint {} skipped: {e}", path.display()))
                }
                // Removed, not kept: it can never be undone and would
                // otherwise warn on every start.
                Err(EntryError::Format(e)) => {
                    let _ = std::fs::remove_file(&path);
                    warnings.push(format!(
                        "undo checkpoint {} skipped and removed: {e}",
                        path.display()
                    ));
                }
            }
        }
        kept.reverse();
        let (ids, checkpoints): (Vec<u64>, Vec<Checkpoint>) = kept.into_iter().unzip();
        let store = CheckpointStore {
            dir: dir.to_path_buf(),
            ids: ids.into_iter().map(Some).collect(),
            next,
            write_warned: false,
            delete_warned: false,
            _lock: lock,
        };
        Ok((store, checkpoints, warnings))
    }

    /// Writes `cp` as the newest entry. An entry without its post-edit
    /// fingerprint stays in memory only: on disk it could not be checked
    /// before an undo.
    pub(crate) fn push(&mut self, cp: &Checkpoint) {
        let checkable = cp.nachher.is_some() || matches!(cp.vorher, Vorzustand::NichtGesichert);
        let id = if checkable { self.take_id() } else { None };
        self.ids.push(id);
        if let Some(id) = id {
            self.write(id, cp);
        }
    }

    /// Rewrites the file of the entry at `index` (its fingerprint changed).
    pub(crate) fn update(&mut self, index: usize, cp: &Checkpoint) {
        if let Some(Some(id)) = self.ids.get(index).copied() {
            self.write(id, cp);
        }
    }

    fn write(&mut self, id: u64, cp: &Checkpoint) {
        let written = write_private(&self.dir, &entry_path(&self.dir, id), &encode(cp));
        if let Err(e) = written {
            warn_once(
                &mut self.write_warned,
                &format!(
                    "undo checkpoint not saved to disk ({e}); /undo still works in this session."
                ),
            );
        }
    }

    fn take_id(&mut self) -> Option<u64> {
        let id = self.next;
        match id.checked_add(1) {
            Some(next) => {
                self.next = next;
                Some(id)
            }
            None => {
                warn_once(
                    &mut self.write_warned,
                    "undo checkpoint sequence exhausted; new entries stay in memory.",
                );
                None
            }
        }
    }

    /// Deletes the files of the `n` oldest entries (the stack trimmed them).
    pub(crate) fn drop_oldest(&mut self, n: usize) {
        let n = n.min(self.ids.len());
        let gone: Vec<u64> = self.ids.drain(..n).flatten().collect();
        for id in gone {
            self.delete(id);
        }
    }

    /// Deletes the file of the newest entry (`/undo` took it).
    pub(crate) fn drop_newest(&mut self) {
        if let Some(Some(id)) = self.ids.pop() {
            self.delete(id);
        }
    }

    /// A file that cannot be deleted comes back with the next session. It
    /// cannot undo twice: its post-edit fingerprint no longer matches the
    /// file, so `/undo` refuses it (see `CodingTools::unchanged_since`).
    fn delete(&mut self, id: u64) {
        let path = entry_path(&self.dir, id);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn_once(
                &mut self.delete_warned,
                &format!("undo checkpoint {} not deleted: {e}", path.display()),
            ),
        }
    }
}

/// Warnings that came up while the full-screen TUI owned the terminal; the
/// TUI prints them after it has restored the screen.
#[cfg(feature = "tui")]
static DEFERRED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(feature = "tui")]
pub(crate) fn take_deferred_warnings() -> Vec<String> {
    std::mem::take(&mut *DEFERRED.lock().unwrap())
}

fn warn_once(warned: &mut bool, message: &str) {
    if std::mem::replace(warned, true) {
        return;
    }
    warn_user(message);
}

/// Warns on stderr, or after the full-screen TUI when it owns the terminal.
pub(crate) fn warn_user(message: &str) {
    // In the full-screen TUI a stderr line would break the display.
    #[cfg(feature = "tui")]
    if crate::tui::TERMINAL_ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
        DEFERRED.lock().unwrap().push(message.to_string());
        return;
    }
    eprintln!("[WARN] {message}");
}

/// Deletes a checkpoint directory with everything in it (`agentkit checkpoints
/// purge --all`). `Ok(false)` when there was nothing to delete.
pub fn purge_checkpoints(dir: &Path) -> std::io::Result<bool> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Deletes every session directory below `root` (`<config_dir>/checkpoints`)
/// that is bound to `workspace`, wherever its session file lives
/// (`agentkit checkpoints purge`). Returns how many went, plus one message
/// per directory that could not be deleted.
pub fn purge_workspace_checkpoints(root: &Path, workspace: &Path) -> (usize, Vec<String>) {
    let workspace = stable_path(workspace);
    let mut removed = 0;
    let mut errors = Vec::new();
    for dir in session_dirs(root) {
        if bound_session(&dir, &workspace).is_none() {
            continue;
        }
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => removed += 1,
            Err(e) => errors.push(format!("{}: {e}", dir.display())),
        }
    }
    remove_empty_projects(root);
    (removed, errors)
}

/// Deletes the stored stacks bound to `workspace` whose session file no
/// longer exists: copies of edited files must not outlive their session.
/// Skips directories another process holds or that were used within
/// [`SWEEP_GRACE`]. Returns how many were deleted.
pub fn sweep_orphans(root: &Path, workspace: &Path) -> usize {
    let workspace = stable_path(workspace);
    let mut removed = 0;
    for dir in session_dirs(root) {
        let Some(session) = bound_session(&dir, &workspace) else {
            continue;
        };
        if session.exists() || is_locked(&dir) || recently_used(&dir) {
            continue;
        }
        if std::fs::remove_dir_all(&dir).is_ok() {
            removed += 1;
        }
    }
    remove_empty_projects(root);
    removed
}

/// `<root>/<project>/<session>` directories.
fn session_dirs(root: &Path) -> Vec<PathBuf> {
    let subdirs = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|it| {
                it.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default()
    };
    subdirs(root).iter().flat_map(|p| subdirs(p)).collect()
}

/// The session file `dir` is bound to, if it is bound to `workspace`.
fn bound_session(dir: &Path, workspace: &Path) -> Option<PathBuf> {
    match read_binding(dir) {
        Ok(Some((bound, session))) if bound == workspace => Some(session),
        _ => None,
    }
}

fn remove_empty_projects(root: &Path) {
    for project in std::fs::read_dir(root).into_iter().flatten().flatten() {
        // Fails, as intended, while the directory still has content.
        let _ = std::fs::remove_dir(project.path());
    }
}

fn read_binding(dir: &Path) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let text = match std::fs::read_to_string(dir.join(BINDING_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let path = |key: &str| {
        v[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .ok_or(format!("no {key}"))
    };
    Ok(Some((path("workspace")?, path("session")?)))
}

fn write_binding(dir: &Path, workspace: &Path, session: &Path) -> std::io::Result<()> {
    let v = json!({
        "workspace": workspace.to_string_lossy(),
        "session": session.to_string_lossy(),
    });
    write_private(dir, &dir.join(BINDING_FILE), &v)
}

/// Takes the process-lifetime lock on `dir` (OS file lock, released by the
/// OS when the process ends, also after a crash). Touches the lock file so
/// the sweep sees the directory as in use.
fn acquire_lock(dir: &Path) -> Result<FileLock, String> {
    let at = |e: &dyn std::fmt::Display| format!("{}: {e}", dir.display());
    let file = private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))
        .map_err(|e| at(&e))?;
    let lock = FileLock::new(file);
    // Retry a held lock for a short, bounded time. Why: on Unix the lock
    // belongs to the open file description, not to the handle. A child
    // process forked at the same moment (by this process, e.g. a shell tool)
    // inherits the descriptor and keeps the lock until its `exec` closes it
    // (CLOEXEC acts only at exec). So right after the holder drops its
    // handle, the lock can still look held for a moment. A real second
    // agentkit process holds it far longer than the window.
    let mut tries = 0;
    while !lock.try_lock().map_err(|e| at(&e))? {
        if tries == LOCK_RETRIES {
            return Err(at(&"in use by another agentkit process"));
        }
        tries += 1;
        std::thread::sleep(LOCK_RETRY_DELAY);
    }
    let _ = lock.file().set_modified(SystemTime::now());
    Ok(lock)
}

/// How often [`acquire_lock`] retries a held lock, and the pause between
/// tries: about 1 s in total.
const LOCK_RETRIES: u32 = 20;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Does another handle (another process) hold the lock of `dir`? An error
/// other than "no lock file" counts as held: the sweep must not guess.
fn is_locked(dir: &Path) -> bool {
    match File::open(dir.join(LOCK_FILE)) {
        Ok(file) => !matches!(FileLock::new(file).try_lock(), Ok(true)),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Was any file in `dir` modified within [`SWEEP_GRACE`]?
fn recently_used(dir: &Path) -> bool {
    let newest = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max();
    match newest {
        // A time in the future also counts as recent.
        Some(t) => SystemTime::now()
            .duration_since(t)
            .map_or(true, |age| age < SWEEP_GRACE),
        None => false,
    }
}

/// The id of an entry file: exactly 20 digits plus `.json`, below `u64::MAX`
/// so the next id always exists. Anything else is not an entry.
fn entry_id(name: &str) -> Option<u64> {
    let digits = name.strip_suffix(".json")?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok().filter(|id| *id < u64::MAX)
}

fn entry_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.json"))
}

fn content_len(cp: &Checkpoint) -> usize {
    match &cp.vorher {
        Vorzustand::Inhalt(text) => text.len(),
        _ => 0,
    }
}

fn encode(cp: &Checkpoint) -> Value {
    let mut v = match &cp.vorher {
        Vorzustand::Fehlte => json!({ "path": cp.pfad, "state": "missing" }),
        // The stack never holds more; the check keeps the file limit a property
        // of this module rather than of its callers.
        Vorzustand::Inhalt(text) if text.len() <= CHECKPOINT_MAX_BYTES => {
            json!({ "path": cp.pfad, "state": "content", "content": text })
        }
        _ => json!({ "path": cp.pfad, "state": "not_saved" }),
    };
    if let Some(after) = cp.nachher {
        v["after"] = json!({ "len": after.len, "fnv1a64": after.hash });
    }
    v
}

fn decode(v: &Value) -> Result<Checkpoint, String> {
    let pfad = v["path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or("no path")?
        .to_string();
    let vorher = match v["state"].as_str() {
        Some("missing") => Vorzustand::Fehlte,
        Some("not_saved") => Vorzustand::NichtGesichert,
        Some("content") => Vorzustand::Inhalt(
            v["content"]
                .as_str()
                .filter(|t| t.len() <= CHECKPOINT_MAX_BYTES)
                .ok_or("content missing or too large")?
                .to_string(),
        ),
        _ => return Err("unknown state".to_string()),
    };
    let nachher = match (v["after"]["len"].as_u64(), v["after"]["fnv1a64"].as_u64()) {
        (Some(len), Some(hash)) => Some(Fingerprint { len, hash }),
        _ => None,
    };
    // Without it an undo could not tell whether the file changed since.
    if nachher.is_none() && !matches!(vorher, Vorzustand::NichtGesichert) {
        return Err("no post-edit fingerprint".to_string());
    }
    Ok(Checkpoint {
        pfad,
        vorher,
        nachher,
    })
}

enum EntryError {
    Io(String),
    Format(String),
}

fn read_entry(path: &Path) -> Result<Checkpoint, EntryError> {
    let len = std::fs::metadata(path)
        .map_err(|e| EntryError::Io(e.to_string()))?
        .len();
    if len > MAX_FILE_BYTES {
        return Err(EntryError::Format(format!(
            "{len} bytes, larger than any checkpoint"
        )));
    }
    let bytes = std::fs::read(path).map_err(|e| EntryError::Io(e.to_string()))?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| EntryError::Format(e.to_string()))?;
    decode(&v).map_err(EntryError::Format)
}

/// Temp file plus rename: a killed process leaves a `.tmp` (removed on the
/// next open), never a truncated file under its final name.
///
/// Deliberately without `sync_all`: measured at about 0.8 s per entry on a
/// Windows test machine, paid on every edit of the agent. A power loss can
/// then leave an empty entry; the next open skips and removes it with a
/// warning, which costs one undo step, not the session.
fn write_private(dir: &Path, target: &Path, value: &Value) -> std::io::Result<()> {
    // Recreated on every write: `checkpoints purge` from another terminal may
    // have removed the directory under a running session.
    create_private_dir(dir)?;
    let mut tmp = target.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut file = private_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(value.to_string().as_bytes())?;
    drop(file);
    let renamed = std::fs::rename(&tmp, target);
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed
}

/// [`config::create_private_dir`], and an existing directory becomes
/// owner-only on unix too.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    config::create_private_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CodingTools;

    struct Dirs {
        ws: PathBuf,
        /// `<root>/checkpoints`
        root: PathBuf,
        store: PathBuf,
        session: PathBuf,
    }

    /// A fresh layout per test: workspace, checkpoint root, one session dir.
    fn dirs(name: &str) -> Dirs {
        let base =
            std::env::temp_dir().join(format!("agentkit_cpstore_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let root = base.join("checkpoints");
        Dirs {
            store: root.join("projekt-0000abcd").join("s.json"),
            session: base.join("sessions").join("s.json"),
            ws,
            root,
        }
    }

    fn tools(ws: &Path) -> CodingTools {
        CodingTools::new(ws.to_str().unwrap(), false)
    }

    fn persisted(d: &Dirs) -> CodingTools {
        let ct = tools(&d.ws);
        assert!(ct
            .persist_checkpoints(&d.store, &d.session)
            .unwrap()
            .is_empty());
        ct
    }

    /// The entry files of a store, without `lock` and `binding.json`.
    fn entry_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|it| {
                it.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|n| entry_id(n).is_some())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn age(dir: &Path, secs: u64) {
        let when = SystemTime::now() - Duration::from_secs(secs);
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let f = std::fs::OpenOptions::new()
                .write(true)
                .open(e.path())
                .unwrap();
            f.set_modified(when).unwrap();
        }
    }

    #[test]
    fn persisted_checkpoints_survive_a_new_process() {
        let d = dirs("reload");
        std::fs::write(d.ws.join("a.txt"), "alt").unwrap();
        let first = persisted(&d);
        first.write_file("a.txt", "neu").unwrap();
        first.write_file("b.txt", "frisch").unwrap();
        assert_eq!(entry_files(&d.store).len(), 2);
        drop(first);

        // A new store instance = a resumed session in a new process.
        let second = persisted(&d);
        assert_eq!(second.checkpoint_paths(), vec!["b.txt", "a.txt"]);
        second.undo_last().unwrap();
        assert!(
            !d.ws.join("b.txt").exists(),
            "created file is removed again"
        );
        second.undo_last().unwrap();
        assert_eq!(std::fs::read_to_string(d.ws.join("a.txt")).unwrap(), "alt");
        assert!(entry_files(&d.store).is_empty(), "undo deletes its files");
    }

    #[test]
    fn the_51st_entry_drops_the_oldest_with_its_file() {
        let d = dirs("limit");
        let ct = persisted(&d);
        for i in 0..51 {
            ct.write_file(&format!("f{i}.txt"), "x").unwrap();
        }
        assert_eq!(ct.checkpoint_count(), 50);
        let files = entry_files(&d.store);
        assert_eq!(files.len(), 50);
        assert!(
            !files.contains(&format!("{:020}.json", 0)),
            "oldest file gone"
        );
        drop(ct);

        let reloaded = persisted(&d);
        let paths = reloaded.checkpoint_paths();
        assert_eq!(paths.len(), 50);
        assert_eq!(paths.last().map(String::as_str), Some("f1.txt"));
    }

    /// Files beyond the limits (written by hand here) are deleted on load,
    /// the newest ones kept.
    #[test]
    fn loading_keeps_only_the_newest_within_the_limits() {
        let d = dirs("loadlimit");
        drop(persisted(&d));
        for id in 0..60u64 {
            let cp = Checkpoint {
                pfad: format!("f{id}.txt"),
                vorher: Vorzustand::Fehlte,
                nachher: Some(Fingerprint::of(b"x")),
            };
            write_private(&d.store, &entry_path(&d.store, id), &encode(&cp)).unwrap();
        }
        let ct = persisted(&d);
        assert_eq!(ct.checkpoint_count(), 50);
        assert_eq!(ct.checkpoint_paths().first().unwrap(), "f59.txt");
        assert_eq!(ct.checkpoint_paths().last().unwrap(), "f10.txt");
        assert_eq!(entry_files(&d.store).len(), 50);
    }

    #[test]
    fn content_over_one_mib_is_not_persisted() {
        let d = dirs("big");
        std::fs::write(d.ws.join("big.txt"), "y".repeat(CHECKPOINT_MAX_BYTES + 1)).unwrap();
        let ct = persisted(&d);
        ct.write_file("big.txt", "klein").unwrap();
        let files = entry_files(&d.store);
        assert_eq!(files.len(), 1);
        let size = std::fs::metadata(d.store.join(&files[0])).unwrap().len();
        assert!(size < 1024, "only the marker is stored, {size} bytes");
        drop(ct);

        let reloaded = persisted(&d);
        let msg = reloaded.undo_last().unwrap();
        assert!(msg.contains("nicht gesichert"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(d.ws.join("big.txt")).unwrap(),
            "klein"
        );
    }

    #[test]
    fn purge_deletes_the_stored_contents() {
        let d = dirs("purge");
        let ct = persisted(&d);
        ct.write_file("geheim.env", "TOKEN=1").unwrap();
        ct.write_file("geheim.env", "TOKEN=2").unwrap();
        assert_eq!(entry_files(&d.store).len(), 2);
        drop(ct);

        assert!(purge_checkpoints(&d.root).unwrap());
        assert!(!d.root.exists());
        assert!(
            !purge_checkpoints(&d.root).unwrap(),
            "nothing left to purge"
        );
        assert_eq!(persisted(&d).checkpoint_count(), 0);
    }

    /// `checkpoints purge` for a workspace reaches its sessions wherever the
    /// session file lives, and leaves other workspaces alone.
    #[test]
    fn workspace_purge_finds_external_sessions_by_binding() {
        let d = dirs("wspurge");
        let extern_store = d.root.join("extern-12345678").join("notes.json");
        let other_ws = d.ws.parent().unwrap().join("other");
        std::fs::create_dir_all(&other_ws).unwrap();
        let other_store = d.root.join("other-0000abcd").join("s.json");
        for (ws, store) in [
            (&d.ws, &d.store),
            (&d.ws, &extern_store),
            (&other_ws, &other_store),
        ] {
            let ct = tools(ws);
            ct.persist_checkpoints(store, &d.session).unwrap();
            ct.write_file("a.txt", "x").unwrap();
        }

        let (removed, errors) = purge_workspace_checkpoints(&d.root, &d.ws);
        assert_eq!((removed, errors), (2, Vec::<String>::new()));
        assert!(!d.store.exists() && !extern_store.exists());
        assert!(
            !extern_store.parent().unwrap().exists(),
            "empty project dir removed"
        );
        assert_eq!(entry_files(&other_store).len(), 1, "other workspace kept");
    }

    /// The sweep removes only stacks of deleted session files, and never one
    /// that is in use or was used within the last 24 hours.
    #[test]
    fn sweep_skips_live_recent_and_existing_sessions() {
        let d = dirs("sweep");
        let sessions = d.session.parent().unwrap();
        std::fs::create_dir_all(sessions).unwrap();
        let store = |name: &str| d.root.join("projekt-0000abcd").join(name);
        let mut live = None;
        for name in ["gone-old", "gone-recent", "gone-locked", "exists"] {
            let session = sessions.join(name);
            let ct = tools(&d.ws);
            ct.persist_checkpoints(&store(name), &session).unwrap();
            ct.write_file(&format!("{name}.txt"), "x").unwrap();
            if name == "gone-locked" {
                live = Some(ct);
            }
        }
        std::fs::write(sessions.join("exists"), "[]").unwrap();
        for name in ["gone-old", "gone-locked", "exists"] {
            age(&store(name), 2 * 24 * 60 * 60);
        }

        assert_eq!(sweep_orphans(&d.root, &d.ws), 1);
        assert!(!store("gone-old").exists());
        for kept in ["gone-recent", "gone-locked", "exists"] {
            assert!(store(kept).exists(), "{kept} must stay");
        }
        drop(live);
        assert_eq!(sweep_orphans(&d.root, &d.ws), 1, "unlocked now");
        assert!(!store("gone-locked").exists());
    }

    /// Its entry could never be undone and would block all the older ones.
    #[test]
    fn a_failed_write_leaves_no_entry() {
        let d = dirs("failed_write");
        let ct = persisted(&d);
        ct.write_file("a.txt", "one").unwrap();
        assert!(ct.write_file("a.txt/b.txt", "x").is_err());
        assert_eq!(ct.checkpoint_count(), 1);
        assert_eq!(entry_files(&d.store).len(), 1);
        assert_eq!(ct.undo_all().len(), 1);
        assert!(!d.ws.join("a.txt").exists());
    }

    #[test]
    fn a_second_process_gets_no_store() {
        let d = dirs("lock");
        let first = persisted(&d);
        let second = tools(&d.ws);
        let err = second
            .persist_checkpoints(&d.store, &d.session)
            .unwrap_err();
        assert!(err.contains("another agentkit process"), "{err}");
        second.write_file("a.txt", "x").unwrap();
        assert_eq!(second.checkpoint_count(), 1, "undo stays in memory");
        assert!(entry_files(&d.store).is_empty());
        drop(first);
    }

    #[test]
    fn a_lock_released_within_the_retry_window_is_taken() {
        let d = dirs("lock_retry");
        std::fs::create_dir_all(&d.store).unwrap();
        let holder = acquire_lock(&d.store).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(LOCK_RETRY_DELAY * 3);
            drop(holder);
        });
        assert!(acquire_lock(&d.store).is_ok());
        release.join().unwrap();
    }

    #[test]
    fn a_store_of_another_workspace_is_not_loaded() {
        let d = dirs("binding");
        let ct = persisted(&d);
        ct.write_file("a.txt", "x").unwrap();
        drop(ct);
        let other = d.ws.parent().unwrap().join("other");
        std::fs::create_dir_all(&other).unwrap();

        let stranger = tools(&other);
        let err = stranger
            .persist_checkpoints(&d.store, &d.session)
            .unwrap_err();
        assert!(err.contains("belongs to workspace"), "{err}");
        assert_eq!(stranger.checkpoint_count(), 0);
        assert_eq!(entry_files(&d.store).len(), 1, "nothing touched");
    }

    #[test]
    fn storage_inside_the_workspace_is_refused() {
        let d = dirs("inside");
        let ct = tools(&d.ws);
        let inside = d.ws.join(".agentkit").join("checkpoints");
        let err = ct.persist_checkpoints(&inside, &d.session).unwrap_err();
        assert!(err.contains("outside the workspace"), "{err}");
        assert!(!d.ws.join(".agentkit").exists(), "nothing created");

        let added = d.ws.parent().unwrap().join("added");
        std::fs::create_dir_all(&added).unwrap();
        ct.add_dir(added.to_str().unwrap()).unwrap();
        let err = ct
            .persist_checkpoints(&added.join("cp"), &d.session)
            .unwrap_err();
        assert!(err.contains("outside the workspace"), "{err}");
    }

    /// A file changed between sessions is not overwritten by `/undo`.
    #[test]
    fn undo_refuses_a_file_changed_since_the_edit() {
        let d = dirs("changed");
        std::fs::write(d.ws.join("a.txt"), "alt").unwrap();
        let ct = persisted(&d);
        ct.write_file("a.txt", "neu").unwrap();
        drop(ct);
        std::fs::write(d.ws.join("a.txt"), "von Hand").unwrap();

        let ct = persisted(&d);
        let msg = ct.undo_last().unwrap();
        assert!(msg.contains("changed since this edit"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(d.ws.join("a.txt")).unwrap(),
            "von Hand"
        );
        assert_eq!(ct.checkpoint_count(), 1, "entry kept");
        assert_eq!(entry_files(&d.store).len(), 1);
        assert_eq!(ct.undo_all().len(), 1, "undo all stops at the refusal");
    }

    /// Tools with one `post_tool` hook, as the agent gets them.
    fn hooked(ct: &CodingTools, matcher: &str, command: &str, timeout: u64) -> crate::ToolRegistry {
        let file = json!({"post_tool": [
            {"matcher": matcher, "command": command, "timeout": timeout}
        ]});
        let hooks = crate::Hooks::from_json(&file.to_string()).unwrap();
        let mut reg = crate::ToolRegistry::new();
        ct.clone().with_hooks(hooks).register(&mut reg, None);
        reg
    }

    /// A formatter hook is part of the edit: both files come back, in order,
    /// also in a later process.
    #[test]
    fn a_formatter_hook_does_not_block_undo() {
        let d = dirs("formatter");
        let read = |name: &str| std::fs::read(d.ws.join(name)).unwrap();
        for name in ["a.txt", "b.txt"] {
            std::fs::write(d.ws.join(name), "old").unwrap();
        }
        let ct = persisted(&d);
        let reg = hooked(&ct, "edit_file", "echo formatted > b.txt", 60);
        reg.call("write_file", json!({"path": "a.txt", "content": "new"}))
            .unwrap();
        reg.call(
            "edit_file",
            json!({"path": "b.txt", "old": "old", "new": "new"}),
        )
        .unwrap();
        assert_ne!(read("b.txt"), b"new");
        drop((reg, ct));

        let ct = persisted(&d);
        assert_eq!(ct.undo_all().len(), 2);
        assert_eq!(ct.checkpoint_count(), 0);
        assert_eq!(
            (read("a.txt"), read("b.txt")),
            (b"old".into(), b"old".into())
        );
    }

    /// The hook changed the file and then failed or ran out of time.
    #[test]
    fn a_failed_formatter_hook_does_not_block_undo_either() {
        let sleep = if cfg!(windows) {
            "Start-Sleep 60"
        } else {
            "sleep 60"
        };
        for (name, end, timeout) in [("exit", "exit 7", 60), ("timeout", sleep, 5)] {
            let d = dirs(&format!("hook_{name}"));
            std::fs::write(d.ws.join("a.txt"), "old").unwrap();
            let ct = persisted(&d);
            let command = format!("echo formatted > a.txt; {end}");
            let reg = hooked(&ct, "write_file", &command, timeout);
            let out = reg
                .call("write_file", json!({"path": "a.txt", "content": "new"}))
                .unwrap();
            assert!(out.contains("fehlgeschlagen"), "{name}: {out}");
            let changed = std::fs::read(d.ws.join("a.txt")).unwrap();
            assert_ne!(changed, b"new", "{name}: the hook ran");
            let msg = ct.undo_last().unwrap();
            assert!(!msg.contains("changed since"), "{name}: {msg}");
            assert_eq!(ct.checkpoint_count(), 0, "{name}");
        }
    }

    /// A formatter over the whole project reworks files of earlier edits: they
    /// stay undoable. A file changed by hand before the hook does not.
    #[test]
    fn a_project_wide_formatter_keeps_earlier_edits_undoable() {
        let d = dirs("project_formatter");
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(d.ws.join(name), "old").unwrap();
        }
        let ct = persisted(&d);
        let format = "echo formatted > a.txt; echo formatted > b.txt; echo formatted > c.txt";
        let reg = hooked(&ct, "edit_file", format, 60);
        let write = |name: &str| {
            reg.call("write_file", json!({"path": name, "content": "new"}))
                .unwrap();
        };
        write("a.txt");
        write("b.txt");
        std::fs::write(d.ws.join("a.txt"), "by hand").unwrap();
        reg.call(
            "edit_file",
            json!({"path": "c.txt", "old": "old", "new": "new"}),
        )
        .unwrap();

        let messages = ct.undo_all();
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert!(messages[2].contains("changed since this edit"));
        assert_eq!(ct.checkpoint_paths(), ["a.txt"]);
        for name in ["b.txt", "c.txt"] {
            assert_eq!(std::fs::read(d.ws.join(name)).unwrap(), b"old", "{name}");
        }
    }

    /// The hooks of a tool that joins through `apply_hooks` belong to the
    /// edits they rework too. What the tool itself changes does not.
    #[test]
    fn hooks_of_other_tools_keep_earlier_edits_undoable() {
        for by_tool in [false, true] {
            let d = dirs(&format!("other_tool_{by_tool}"));
            let file = d.ws.join("a.txt");
            std::fs::write(&file, "old").unwrap();
            let hooks = json!({"post_tool": [
                {"matcher": "graph_add", "command": "echo formatted > a.txt; echo ran > ran.txt"}
            ]});
            let ct = persisted(&d).with_hooks(crate::Hooks::from_json(&hooks.to_string()).unwrap());
            let mut reg = crate::ToolRegistry::new();
            ct.register(&mut reg, None);
            let before = reg.names();
            let target = file.clone();
            reg.add("graph_add", "", json!({}), move |_| {
                if by_tool {
                    std::fs::write(&target, "by the tool").unwrap();
                }
                Ok("added".to_string())
            });
            ct.apply_hooks(&mut reg, &before);

            reg.call("write_file", json!({"path": "a.txt", "content": "new"}))
                .unwrap();
            reg.call("graph_add", json!({})).unwrap();
            assert!(d.ws.join("ran.txt").exists(), "the hook ran");
            let message = ct.undo_last().unwrap();
            assert_eq!(message.contains("changed since"), by_tool, "{message}");
            assert_eq!(ct.checkpoint_count(), usize::from(by_tool));
            assert_eq!(std::fs::read(&file).unwrap() == b"old", !by_tool);
        }
    }

    /// A tool that changes files on its own at the same time as a hook: its
    /// work must not count as the hook's, so `/undo` refuses. Only the
    /// recorded edits of the writing tools may overlap.
    #[test]
    fn hooks_do_not_adopt_the_change_of_a_tool_that_ran_meanwhile() {
        let d = dirs("meanwhile");
        let file = d.ws.join("a.txt");
        std::fs::write(&file, "old").unwrap();
        let hooks = json!({"post_tool": [{"matcher": "nothing", "command": "exit 0"}]});
        let ct = persisted(&d).with_hooks(crate::Hooks::from_json(&hooks.to_string()).unwrap());
        let mut reg = crate::ToolRegistry::new();
        ct.register(&mut reg, None);
        let before = reg.names();
        let (started_tx, started) = std::sync::mpsc::channel();
        let (go, go_rx) = std::sync::mpsc::channel::<()>();
        let (target, go_rx) = (file.clone(), std::sync::Mutex::new(go_rx));
        reg.add("mcp_write", "", json!({}), move |_| {
            started_tx.send(()).unwrap();
            go_rx.lock().unwrap().recv().unwrap();
            std::fs::write(&target, "by the tool").unwrap();
            Ok("written".to_string())
        });
        ct.apply_hooks(&mut reg, &before);
        let write = |name: &str| {
            reg.call("write_file", json!({"path": name, "content": "new"}))
                .unwrap();
        };

        // The tool starts and ends while the hooks run.
        write("a.txt");
        let hooks_done = ct.observe_post_hooks();
        go.send(()).unwrap();
        reg.call("mcp_write", json!({})).unwrap();
        started.recv().unwrap();
        hooks_done();
        assert!(ct.undo_last().unwrap().contains("changed since this edit"));

        // The tool already runs when the hooks start.
        write("a.txt");
        std::thread::scope(|scope| {
            let call = scope.spawn(|| reg.call("mcp_write", json!({})).unwrap());
            started.recv().unwrap();
            let hooks_done = ct.observe_post_hooks();
            go.send(()).unwrap();
            call.join().unwrap();
            hooks_done();
        });
        assert!(ct.undo_last().unwrap().contains("changed since this edit"));

        // A recorded edit of another file, and a tool that ended before.
        write("a.txt");
        let hooks_done = ct.observe_post_hooks();
        write("b.txt");
        std::fs::write(&file, "formatted").unwrap();
        hooks_done();
        ct.undo_last().unwrap();
        assert!(!ct.undo_last().unwrap().contains("changed since"));
    }

    /// A shell command counts as such a tool as well.
    #[test]
    fn hooks_do_not_adopt_the_change_of_a_parallel_shell_command() {
        let d = dirs("parallel_shell");
        let ct = persisted(&d);
        let reg = hooked(&ct, "nothing", "exit 0", 60);
        reg.call("write_file", json!({"path": "a.txt", "content": "new"}))
            .unwrap();
        let hooks_done = ct.observe_post_hooks();
        reg.call("run_shell", json!({"command": "echo shell > a.txt"}))
            .unwrap();
        hooks_done();
        assert!(ct.undo_last().unwrap().contains("changed since this edit"));
    }

    /// Without `post_tool` hooks nothing keeps the coding tools and the lock
    /// of their store alive.
    #[test]
    fn workspace_hooks_without_post_hooks_do_not_hold_the_store() {
        let d = dirs("no_post_hooks");
        let ct = persisted(&d);
        let _hooks = ct.workspace_hooks();
        drop(ct);
        persisted(&d);
    }

    /// Another call edits the file while the hooks of this one run: what is
    /// there afterwards belongs to the other call's entry.
    #[test]
    fn hooks_do_not_adopt_the_edit_of_a_parallel_call() {
        let d = dirs("parallel_edit");
        let ct = persisted(&d);
        ct.write_file("a.txt", "first").unwrap();
        let hooks_done = ct.observe_post_hooks();
        ct.write_file("a.txt", "second").unwrap();
        std::fs::write(d.ws.join("a.txt"), "by hand").unwrap();
        hooks_done();
        assert!(ct.undo_last().unwrap().contains("changed since this edit"));
        assert_eq!(std::fs::read(d.ws.join("a.txt")).unwrap(), b"by hand");

        // The entry of the first call still holds what the first call left.
        std::fs::write(d.ws.join("a.txt"), "second").unwrap();
        assert_eq!(ct.undo_all().len(), 2);
        assert!(!d.ws.join("a.txt").exists());
    }

    /// An undo while the hooks run: the entry they belonged to is gone, and
    /// the one in its place is another edit.
    #[test]
    fn an_undo_during_the_hooks_leaves_other_entries_alone() {
        let d = dirs("undo_during_hooks");
        std::fs::write(d.ws.join("a.txt"), "old").unwrap();
        let ct = persisted(&d);
        ct.write_file("a.txt", "new").unwrap();
        let hooks_done = ct.observe_post_hooks();
        ct.undo_last().unwrap();
        ct.write_file("b.txt", "new").unwrap();
        hooks_done();
        ct.undo_last().unwrap();
        assert!(!d.ws.join("b.txt").exists());
    }

    /// A hook may leave something that blocks when read.
    #[cfg(unix)]
    #[test]
    fn a_pipe_left_by_a_hook_does_not_hang_the_tool() {
        let d = dirs("pipe");
        let ct = persisted(&d);
        let reg = hooked(&ct, "write_file", "rm a.txt && mkfifo a.txt", 60);
        reg.call("write_file", json!({"path": "a.txt", "content": "new"}))
            .unwrap();
        assert!(ct.undo_last().unwrap().contains("changed since this edit"));
    }

    /// Changes after the call are someone else's, and a later call that was
    /// refused does not adopt them.
    #[test]
    fn a_change_after_the_hooks_still_blocks_undo() {
        let d = dirs("after_hooks");
        std::fs::write(d.ws.join("a.txt"), "old").unwrap();
        let ct = persisted(&d);
        let reg = hooked(&ct, "*", "exit 0", 60);
        reg.call("write_file", json!({"path": "a.txt", "content": "new"}))
            .unwrap();
        std::fs::write(d.ws.join("a.txt"), "by hand").unwrap();
        let refused = reg.call(
            "edit_file",
            json!({"path": "a.txt", "old": "missing", "new": "x"}),
        );
        assert!(refused.unwrap().starts_with("ERROR"));

        assert!(ct.undo_last().unwrap().contains("changed since this edit"));
        assert_eq!(
            std::fs::read_to_string(d.ws.join("a.txt")).unwrap(),
            "by hand"
        );
        assert_eq!(ct.checkpoint_count(), 1);
    }

    /// The stored entry goes only after the restore worked.
    #[test]
    fn a_failed_restore_keeps_the_stored_entry() {
        let d = dirs("restorefail");
        std::fs::write(d.ws.join("a.txt"), "alt").unwrap();
        let ct = persisted(&d);
        ct.write_file("a.txt", "neu").unwrap();
        let file = d.ws.join("a.txt");
        let mut perms = std::fs::metadata(&file).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&file, perms.clone()).unwrap();
        // A file in a writable directory can be replaced all the same.
        #[cfg(unix)]
        let dir_mode = |mode| {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(mode);
            std::fs::set_permissions(&d.ws, mode).unwrap();
        };
        #[cfg(unix)]
        dir_mode(0o555);
        // Root ignores the read-only bit; then there is no failure to test.
        if std::fs::OpenOptions::new().write(true).open(&file).is_ok() {
            return;
        }
        let msg = ct.undo_last().unwrap();
        #[cfg(unix)]
        dir_mode(0o755);
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&file, perms).unwrap();
        assert!(msg.contains("fehlgeschlagen"), "{msg}");
        assert_eq!(ct.checkpoint_count(), 1);
        assert_eq!(entry_files(&d.store).len(), 1, "file still there");
        assert!(ct.undo_last().unwrap().contains("wiederhergestellt"));
        assert!(entry_files(&d.store).is_empty());
    }

    /// An edit replaces a read-only file (not on Windows, which refuses it), so
    /// the undo has to manage it too.
    #[cfg(unix)]
    #[test]
    fn undo_restores_a_read_only_file() {
        use std::os::unix::fs::PermissionsExt;
        for persist in [false, true] {
            let d = dirs(&format!("undoreadonly{persist}"));
            let file = d.ws.join("a.txt");
            std::fs::write(&file, "old").unwrap();
            std::fs::set_permissions(&file, PermissionsExt::from_mode(0o444)).unwrap();
            let ct = if persist { persisted(&d) } else { tools(&d.ws) };
            ct.write_file("a.txt", "new").unwrap();
            let msg = ct.undo_last().unwrap();
            assert!(msg.contains("wiederhergestellt"), "{msg}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o444);
        }
    }

    #[cfg(unix)]
    #[test]
    fn undo_leaves_a_socket_in_the_place_of_the_file() {
        let d = dirs("undosocket");
        let file = d.ws.join("a.txt");
        std::fs::write(&file, "old").unwrap();
        let ct = tools(&d.ws);
        ct.write_file("a.txt", "new").unwrap();
        std::fs::remove_file(&file).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(&file).unwrap();
        let msg = ct.undo_last().unwrap();
        assert!(msg.contains("fehlgeschlagen"), "{msg}");
        assert!(!file.is_file(), "the socket is gone");
    }

    #[test]
    fn without_opt_in_nothing_is_written_to_disk() {
        let d = dirs("off");
        let ct = tools(&d.ws);
        ct.write_file("a.txt", "eins").unwrap();
        ct.write_file("a.txt", "zwei").unwrap();
        assert_eq!(ct.checkpoint_count(), 2, "undo works in memory");
        assert!(!d.root.exists());
        let names: Vec<_> = std::fs::read_dir(&d.ws).unwrap().flatten().collect();
        assert_eq!(names.len(), 1, "nothing next to the file");
    }

    #[test]
    fn broken_files_are_skipped_with_a_warning() {
        let d = dirs("broken");
        let ct = persisted(&d);
        ct.write_file("a.txt", "eins").unwrap();
        ct.write_file("b.txt", "zwei").unwrap();
        drop(ct);
        let files = entry_files(&d.store);
        std::fs::write(d.store.join(&files[0]), "{ kaputt").unwrap();
        std::fs::write(d.store.join("00000000000000000099.json.tmp"), "halb").unwrap();
        std::fs::write(d.store.join("notizen.txt"), "fremd").unwrap();
        std::fs::write(d.store.join("99999999999999999999.json"), "zu groß").unwrap();

        let reloaded = tools(&d.ws);
        let warnings = reloaded.persist_checkpoints(&d.store, &d.session).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(reloaded.checkpoint_paths(), vec!["b.txt"]);
        assert_eq!(entry_files(&d.store), vec![files[1].clone()]);
        assert!(d.store.join("notizen.txt").exists(), "foreign file kept");
        assert!(!d.store.join("00000000000000000099.json.tmp").exists());
    }

    #[test]
    fn entry_names_outside_the_range_are_ignored() {
        assert_eq!(entry_id("00000000000000000007.json"), Some(7));
        assert_eq!(entry_id("7.json"), None);
        assert_eq!(entry_id("18446744073709551615.json"), None, "u64::MAX");
        assert_eq!(entry_id("99999999999999999999.json"), None, "overflow");
        assert_eq!(entry_id("0000000000000000000a.json"), None);
    }

    #[test]
    fn a_vanished_file_only_loses_its_own_entry() {
        let d = dirs("vanished");
        let ct = persisted(&d);
        ct.write_file("a.txt", "eins").unwrap();
        ct.write_file("b.txt", "zwei").unwrap();
        drop(ct);
        std::fs::remove_file(d.store.join(&entry_files(&d.store)[1])).unwrap();
        assert_eq!(persisted(&d).checkpoint_paths(), vec!["a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = dirs("perms");
        let ct = persisted(&d);
        ct.write_file("a.txt", "eins").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&d.store), 0o700);
        assert_eq!(mode(d.store.parent().unwrap()), 0o700);
        assert_eq!(mode(&d.store.join(&entry_files(&d.store)[0])), 0o600);
        assert_eq!(mode(&d.store.join(BINDING_FILE)), 0o600);
        assert_eq!(mode(&d.store.join(LOCK_FILE)), 0o600);
    }
}
