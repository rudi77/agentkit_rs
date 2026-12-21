//! On-disk copy of the `/undo` stack, so a resumed session can still undo the
//! file edits of an earlier process (issue #88). Opt-in: the frontends turn it
//! on only with `"persist_undo": true` in `config.json` and a session.
//!
//! One JSON file per checkpoint, named by a rising sequence number, in a
//! private directory below the config dir (`<config_dir>/checkpoints/<project>/<session>/`,
//! see [`crate::checkpoint_dir_for`]) — never in the workspace. The files are
//! copies of edited files, `.env` included; that is why the directory is
//! owner-only on unix and why `agentkit checkpoints purge` exists.
//!
//! The store mirrors the in-memory stack in `coding.rs`; that stack decides
//! about limits, the store only follows (`push`, `drop_oldest`, `drop_newest`).
//! A broken or half-written file never stops a session: it is skipped with a
//! warning on load, and a failed write leaves the in-memory undo working.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::{Checkpoint, Vorzustand, CHECKPOINT_MAX_BYTES};

/// Largest entry file read back. JSON escaping can grow a 1 MiB text up to six
/// times (`\u0000`); anything bigger was not written by this module.
const MAX_FILE_BYTES: u64 = 6 * CHECKPOINT_MAX_BYTES as u64 + 64 * 1024;

pub(crate) struct CheckpointStore {
    dir: PathBuf,
    /// File number per stack entry, oldest first. Same length and order as the
    /// in-memory stack — an id is taken even when its write fails, so removing
    /// "the oldest n" always hits the right files.
    ids: Vec<u64>,
    next: u64,
    /// A failing disk is reported once per process, not on every edit.
    warned: bool,
}

/// What [`CheckpointStore::open`] found: the store, the checkpoints already on
/// disk (oldest first) and one warning per file it had to skip.
pub(crate) type Opened = (CheckpointStore, Vec<Checkpoint>, Vec<String>);

impl CheckpointStore {
    /// Opens (and creates) `dir` and reads the checkpoints already stored there.
    /// `Err` only when the directory itself cannot be created or listed.
    pub(crate) fn open(dir: &Path) -> Result<Opened, String> {
        create_private_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut found: Vec<(u64, Checkpoint)> = Vec::new();
        let mut warnings = Vec::new();
        for path in entries.flatten().map(|e| e.path()) {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            // A temp file is a write that never reached its rename.
            if name.ends_with(".tmp") {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let Some(id) = name
                .strip_suffix(".json")
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            match read_entry(&path) {
                Ok(cp) => found.push((id, cp)),
                Err(e) => {
                    // Removed, not kept: it can never be undone and would
                    // otherwise warn on every start.
                    let _ = std::fs::remove_file(&path);
                    warnings.push(format!(
                        "undo checkpoint {} skipped and removed: {e}",
                        path.display()
                    ));
                }
            }
        }
        found.sort_by_key(|(id, _)| *id);
        let next = found.last().map_or(0, |(id, _)| id + 1);
        let (ids, checkpoints) = found.into_iter().unzip();
        let store = CheckpointStore {
            dir: dir.to_path_buf(),
            ids,
            next,
            warned: false,
        };
        Ok((store, checkpoints, warnings))
    }

    /// Writes `cp` as the newest entry.
    pub(crate) fn push(&mut self, cp: &Checkpoint) {
        let id = self.next;
        self.next += 1;
        self.ids.push(id);
        if let Err(e) = write_entry(&self.dir, id, cp) {
            self.warn_once(&format!(
                "undo checkpoint not saved to disk ({e}) — /undo still works in this session."
            ));
        }
    }

    /// Deletes the files of the `n` oldest entries (the stack trimmed them).
    pub(crate) fn drop_oldest(&mut self, n: usize) {
        let n = n.min(self.ids.len());
        for id in self.ids.drain(..n) {
            let _ = std::fs::remove_file(entry_path(&self.dir, id));
        }
    }

    /// Deletes the file of the newest entry (`/undo` took it).
    pub(crate) fn drop_newest(&mut self) {
        if let Some(id) = self.ids.pop() {
            let _ = std::fs::remove_file(entry_path(&self.dir, id));
        }
    }

    fn warn_once(&mut self, message: &str) {
        if std::mem::replace(&mut self.warned, true) {
            return;
        }
        // In the full-screen TUI a stderr line would break the display.
        #[cfg(feature = "tui")]
        let quiet = crate::tui::TERMINAL_ACTIVE.load(std::sync::atomic::Ordering::Relaxed);
        #[cfg(not(feature = "tui"))]
        let quiet = false;
        if !quiet {
            eprintln!("[WARN] {message}");
        }
    }
}

/// Deletes a checkpoint directory with everything in it (`agentkit checkpoints
/// purge`). `Ok(false)` when there was nothing to delete.
pub fn purge_checkpoints(dir: &Path) -> std::io::Result<bool> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn entry_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.json"))
}

fn encode(cp: &Checkpoint) -> Value {
    match &cp.vorher {
        Vorzustand::Fehlte => json!({ "path": cp.pfad, "state": "missing" }),
        // The stack never holds more; the check keeps the file limit a property
        // of this module rather than of its callers.
        Vorzustand::Inhalt(text) if text.len() <= CHECKPOINT_MAX_BYTES => {
            json!({ "path": cp.pfad, "state": "content", "content": text })
        }
        _ => json!({ "path": cp.pfad, "state": "not_saved" }),
    }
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
    Ok(Checkpoint { pfad, vorher })
}

fn read_entry(path: &Path) -> Result<Checkpoint, String> {
    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_FILE_BYTES {
        return Err(format!("{len} bytes, larger than any checkpoint"));
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    decode(&v)
}

/// Temp file plus rename: a crash mid-write leaves a `.tmp` (removed on the
/// next open), never a truncated entry under its final name.
fn write_entry(dir: &Path, id: u64, cp: &Checkpoint) -> std::io::Result<()> {
    // Recreated on every write: `checkpoints purge` from another terminal may
    // have removed the directory under a running session.
    create_private_dir(dir)?;
    let target = entry_path(dir, id);
    let tmp = target.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(encode(cp).to_string().as_bytes())?;
    file.sync_all()?;
    drop(file);
    let renamed = std::fs::rename(&tmp, &target);
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed
}

/// Creates `dir` (and missing parents) owner-only on unix. On Windows the
/// directory inherits the ACL of the user profile it lives in, which already
/// keeps other users out.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        // An existing directory keeps its mode under `create`; tighten it.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CodingTools;

    /// A fresh directory pair per test: workspace and checkpoint store.
    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("agentkit_cpstore_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        (
            ws,
            root.join("store").join("projekt-0000abcd").join("sitzung"),
        )
    }

    fn tools(ws: &Path) -> CodingTools {
        CodingTools::new(ws.to_str().unwrap(), false)
    }

    fn entry_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|it| {
                it.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn persisted_checkpoints_survive_a_new_process() {
        let (ws, store) = dirs("reload");
        std::fs::write(ws.join("a.txt"), "alt").unwrap();
        let first = tools(&ws);
        assert!(first.persist_checkpoints(&store).unwrap().is_empty());
        first.write_file("a.txt", "neu").unwrap();
        first.write_file("b.txt", "frisch").unwrap();
        assert_eq!(entry_files(&store).len(), 2);

        // A new store instance = a resumed session in a new process.
        let second = tools(&ws);
        assert!(second.persist_checkpoints(&store).unwrap().is_empty());
        assert_eq!(second.checkpoint_paths(), vec!["b.txt", "a.txt"]);
        second.undo_last().unwrap();
        assert!(!ws.join("b.txt").exists(), "created file is removed again");
        second.undo_last().unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("a.txt")).unwrap(), "alt");
        assert!(entry_files(&store).is_empty(), "undo deletes its files");
    }

    #[test]
    fn the_51st_entry_drops_the_oldest_with_its_file() {
        let (ws, store) = dirs("limit");
        let ct = tools(&ws);
        ct.persist_checkpoints(&store).unwrap();
        for i in 0..51 {
            ct.write_file(&format!("f{i}.txt"), "x").unwrap();
        }
        assert_eq!(ct.checkpoint_count(), 50);
        let files = entry_files(&store);
        assert_eq!(files.len(), 50);
        assert!(
            !files.contains(&format!("{:020}.json", 0)),
            "oldest file gone"
        );

        let reloaded = tools(&ws);
        reloaded.persist_checkpoints(&store).unwrap();
        let paths = reloaded.checkpoint_paths();
        assert_eq!(paths.len(), 50);
        assert_eq!(paths.last().map(String::as_str), Some("f1.txt"));
    }

    #[test]
    fn content_over_one_mib_is_not_persisted() {
        let (ws, store) = dirs("big");
        std::fs::write(ws.join("big.txt"), "y".repeat(CHECKPOINT_MAX_BYTES + 1)).unwrap();
        let ct = tools(&ws);
        ct.persist_checkpoints(&store).unwrap();
        ct.write_file("big.txt", "klein").unwrap();
        let files = entry_files(&store);
        assert_eq!(files.len(), 1);
        let size = std::fs::metadata(store.join(&files[0])).unwrap().len();
        assert!(size < 1024, "only the marker is stored, {size} bytes");

        let reloaded = tools(&ws);
        reloaded.persist_checkpoints(&store).unwrap();
        let msg = reloaded.undo_last().unwrap();
        assert!(msg.contains("nicht gesichert"), "{msg}");
        assert_eq!(
            std::fs::read_to_string(ws.join("big.txt")).unwrap(),
            "klein"
        );
    }

    #[test]
    fn purge_deletes_the_stored_contents() {
        let (ws, store) = dirs("purge");
        let ct = tools(&ws);
        ct.persist_checkpoints(&store).unwrap();
        ct.write_file("geheim.env", "TOKEN=1").unwrap();
        ct.write_file("geheim.env", "TOKEN=2").unwrap();
        assert_eq!(entry_files(&store).len(), 2);

        let project = store.parent().unwrap();
        assert!(purge_checkpoints(project).unwrap());
        assert!(!project.exists());
        assert!(
            !purge_checkpoints(project).unwrap(),
            "nothing left to purge"
        );

        let reloaded = tools(&ws);
        reloaded.persist_checkpoints(&store).unwrap();
        assert_eq!(reloaded.checkpoint_count(), 0);
    }

    #[test]
    fn without_opt_in_nothing_is_written_to_disk() {
        let (ws, store) = dirs("off");
        let ct = tools(&ws);
        ct.write_file("a.txt", "eins").unwrap();
        ct.write_file("a.txt", "zwei").unwrap();
        assert_eq!(ct.checkpoint_count(), 2, "undo works in memory");
        assert!(!store.exists());
        assert_eq!(entry_files(&ws), vec!["a.txt"], "nothing next to the file");
    }

    #[test]
    fn broken_files_are_skipped_with_a_warning() {
        let (ws, store) = dirs("broken");
        let ct = tools(&ws);
        ct.persist_checkpoints(&store).unwrap();
        ct.write_file("a.txt", "eins").unwrap();
        ct.write_file("b.txt", "zwei").unwrap();
        let files = entry_files(&store);
        std::fs::write(store.join(&files[0]), "{ kaputt").unwrap();
        std::fs::write(store.join("00000000000000000099.json.tmp"), "halb").unwrap();
        std::fs::write(store.join("notizen.txt"), "fremd").unwrap();

        let reloaded = tools(&ws);
        let warnings = reloaded.persist_checkpoints(&store).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(reloaded.checkpoint_paths(), vec!["b.txt"]);
        assert_eq!(
            entry_files(&store),
            vec![files[1].clone(), "notizen.txt".into()]
        );
    }

    #[test]
    fn a_vanished_file_only_loses_its_own_entry() {
        let (ws, store) = dirs("vanished");
        let ct = tools(&ws);
        ct.persist_checkpoints(&store).unwrap();
        ct.write_file("a.txt", "eins").unwrap();
        ct.write_file("b.txt", "zwei").unwrap();
        std::fs::remove_file(store.join(&entry_files(&store)[1])).unwrap();

        let reloaded = tools(&ws);
        assert!(reloaded.persist_checkpoints(&store).unwrap().is_empty());
        assert_eq!(reloaded.checkpoint_paths(), vec!["a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn directory_and_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (ws, store) = dirs("perms");
        let ct = tools(&ws);
        ct.persist_checkpoints(&store).unwrap();
        ct.write_file("a.txt", "eins").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store), 0o700);
        assert_eq!(mode(store.parent().unwrap()), 0o700);
        assert_eq!(mode(&store.join(&entry_files(&store)[0])), 0o600);
    }
}
