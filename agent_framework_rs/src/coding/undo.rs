//! `/undo`: the state of files before a tool changed them.

use super::*;

/// Größte Datei, die für `/undo` noch gesichert wird. Darüber merkt sich der
/// Checkpoint nur, DASS geändert wurde — lieber ehrlich „kann ich nicht
/// zurücknehmen" als eine Sitzung, die stillschweigend Speicher frisst.
pub(super) const CHECKPOINT_MAX_BYTES: usize = 1024 * 1024;

/// Obergrenzen für den Undo-Stapel. Ohne Deckel hielte ein langer Lauf jede
/// Vorversion bis zum Prozessende im Speicher — und genau der Benchmark-Lauf
/// (`agentkit -p … -y`, hunderte Schreibvorgänge im Container) zahlt dafür,
/// ohne `/undo` überhaupt erreichen zu können.
///
/// Zwei Grenzen, weil eine allein nicht reicht: die Byte-Grenze bremst wenige
/// große Dateien, die Anzahl-Grenze viele kleine (ein `Fehlte`-Eintrag wiegt
/// null Bytes und käme sonst unbegrenzt oft vor).
pub(super) const CHECKPOINT_MAX_ENTRIES: usize = 50;

pub(super) const CHECKPOINT_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;

/// Drops the OLDEST entries until the stack fits both limits again. The
/// newest always stays: the last change should be undoable even when it alone
/// breaks the byte limit.
///
/// Returns how many entries were dropped, so a persistent copy can delete the
/// same ones.
pub(super) fn trim_checkpoints(cps: &mut Vec<Checkpoint>) -> usize {
    fn bytes(c: &Checkpoint) -> usize {
        match &c.vorher {
            Vorzustand::Inhalt(s) => s.len(),
            _ => 0,
        }
    }
    let mut total: usize = cps.iter().map(bytes).sum();
    let mut dropped = 0;
    while cps.len() > 1
        && (cps.len() > CHECKPOINT_MAX_ENTRIES || total > CHECKPOINT_MAX_TOTAL_BYTES)
    {
        total -= bytes(&cps.remove(0));
        dropped += 1;
    }
    dropped
}

/// The `/undo` stack, plus its copy on disk when `persist_undo` is on.
/// One lock for both, so stack and files cannot drift apart between clones.
#[derive(Default)]
pub(super) struct UndoStack {
    /// Tools running right now that may change files without an entry here,
    /// and how many ever started (see [`CodingTools::untracked_changes`]).
    pub(super) untracked_running: usize,
    pub(super) untracked_started: u64,
    /// Oldest first.
    pub(super) entries: Vec<Checkpoint>,
    /// `None` = in memory only (the default).
    pub(super) store: Option<CheckpointStore>,
    /// How many entries were trimmed so far. Added to an index it gives a
    /// position that trimming does not shift.
    pub(super) trimmed: usize,
    /// Rises with every undo: positions noted before it are void.
    pub(super) epoch: usize,
}

/// What [`CodingTools::note_unchanged_files`] saw.
pub(super) struct NotedFiles {
    epoch: usize,
    /// The position after the newest entry at that time.
    end: usize,
    /// [`UndoStack::untracked_started`] at that time.
    untracked_started: u64,
    /// Position of the entry, its file, the content of the file.
    files: Vec<(usize, PathBuf, Fingerprint)>,
}

impl UndoStack {
    fn push(&mut self, cp: Checkpoint) {
        if let Some(store) = &mut self.store {
            store.push(&cp);
        }
        self.entries.push(cp);
        self.trim();
    }

    fn trim(&mut self) {
        let dropped = trim_checkpoints(&mut self.entries);
        self.trimmed += dropped;
        if let Some(store) = &mut self.store {
            store.drop_oldest(dropped);
        }
    }

    /// The position the next entry will get.
    fn end(&self) -> usize {
        self.trimmed + self.entries.len()
    }

    fn pop(&mut self) -> Option<Checkpoint> {
        let cp = self.entries.pop()?;
        self.epoch += 1;
        if let Some(store) = &mut self.store {
            store.drop_newest();
        }
        Some(cp)
    }
}

/// Zustand einer Datei VOR einer Änderung.
#[derive(Clone)]
pub enum Vorzustand {
    /// Die Datei gab es noch nicht — Zurücknehmen heißt löschen.
    Fehlte,
    /// Der vorherige Inhalt.
    Inhalt(String),
    /// Zu groß (siehe [`CHECKPOINT_MAX_BYTES`]) oder nicht lesbar.
    NichtGesichert,
}

/// Eine rücknehmbare Datei-Änderung.
#[derive(Clone)]
pub struct Checkpoint {
    /// Pfad wie vom Modell angegeben (für die Anzeige).
    pub pfad: String,
    pub vorher: Vorzustand,
    /// The file as the edit and its `post_tool` hooks left it, recorded only
    /// while the stack is kept on disk. `/undo` then refuses when the file changed since (in another
    /// session, by hand) instead of overwriting work it never saw.
    pub(crate) nachher: Option<Fingerprint>,
}
impl CodingTools {
    /// What `/undo` restores: the state of a file BEFORE it is overwritten.
    pub(super) fn state_before(p: &Path) -> Vorzustand {
        match std::fs::metadata(p) {
            Err(_) => Vorzustand::Fehlte,
            Ok(m) if m.len() as usize > CHECKPOINT_MAX_BYTES => Vorzustand::NichtGesichert,
            Ok(_) => match std::fs::read_to_string(p) {
                Ok(text) => Vorzustand::Inhalt(text),
                // Binär oder nicht lesbar: ehrlich als ungesichert vermerken.
                Err(_) => Vorzustand::NichtGesichert,
            },
        }
    }

    /// `after` is the content the edit has written. Call it only once the write
    /// succeeded: the entry of a failed one would block every `/undo` below it,
    /// because its file never gets the content of `after`.
    pub(super) fn store_checkpoint(&self, path: &str, previous: Vorzustand, after: &str) {
        let mut stack = self.checkpoints.lock().unwrap();
        // Hashing costs a pass over the content; in memory nothing reads it.
        let nachher = stack
            .store
            .is_some()
            .then(|| Fingerprint::of(after.as_bytes()));
        stack.push(Checkpoint {
            pfad: path.to_string(),
            vorher: previous,
            nachher,
        });
    }

    /// Keeps the `/undo` stack in `dir` as well, so a later process that
    /// resumes the same session can still undo these edits. Loads what `dir`
    /// already holds underneath anything this instance recorded so far; the
    /// usual limits apply to the whole stack, and trimming deletes the files.
    ///
    /// Shared by all clones like the stack itself. Returns one warning per
    /// stored file that had to be skipped. `Err` (the stack then stays in
    /// memory) when `dir` lies inside the workspace or an added directory,
    /// cannot be created or read, is locked by another process, belongs to
    /// another workspace, or on a second call.
    ///
    /// `session` is recorded next to the entries, so purge and cleanup can
    /// find them by workspace. The frontends pass [`crate::checkpoint_dir_for`].
    pub fn persist_checkpoints(&self, dir: &Path, session: &Path) -> Result<Vec<String>, String> {
        let mut stack = self.checkpoints.lock().unwrap();
        // A second store would load the first one's files again as duplicates.
        if stack.store.is_some() {
            return Err("the undo stack is already kept on disk".to_string());
        }
        // The entries are copies of edited files; inside a root the agent can
        // read and write they would leak into its context and into commits.
        let ziel = stable_path(dir);
        let mut wurzeln = vec![self.inner.workspace.clone()];
        wurzeln.extend(self.add_dirs());
        if let Some(wurzel) = wurzeln.iter().find(|w| ziel.starts_with(w)) {
            return Err(format!(
                "{} lies inside {}; undo checkpoints are only stored outside the workspace",
                ziel.display(),
                wurzel.display()
            ));
        }
        let (store, loaded, warnings) =
            CheckpointStore::open(&ziel, &self.inner.workspace, session)?;
        let recorded = std::mem::replace(&mut stack.entries, loaded);
        stack.store = Some(store);
        stack.trim();
        for cp in recorded {
            stack.push(cp);
        }
        Ok(warnings)
    }

    /// Wie viele Änderungen sich zurücknehmen lassen.
    pub fn checkpoint_count(&self) -> usize {
        self.checkpoints.lock().unwrap().entries.len()
    }

    /// Die Pfade der rücknehmbaren Änderungen, jüngste zuerst.
    pub fn checkpoint_paths(&self) -> Vec<String> {
        let cps = self.checkpoints.lock().unwrap();
        cps.entries.iter().rev().map(|c| c.pfad.clone()).collect()
    }

    /// Nimmt die jüngste Datei-Änderung zurück. Gibt eine Meldung für den
    /// Menschen zurück, `None` wenn es nichts zurückzunehmen gibt.
    ///
    /// Ein nicht gesicherter Zustand (zu groß, binär) wird NICHT geraten — der
    /// Eintrag verschwindet, aber die Datei bleibt, und das wird gesagt.
    ///
    /// In memory the entry goes even when restoring fails (unchanged
    /// behaviour). Kept on disk, it stays until the restore succeeded, and an
    /// entry whose file changed since the edit is refused, not undone.
    pub fn undo_last(&self) -> Option<String> {
        let _writing = self.lock_writing();
        let mut stack = self.checkpoints.lock().unwrap();
        if stack.store.is_none() {
            let cp = stack.pop()?;
            drop(stack);
            return Some(self.restore(&cp).unwrap_or_else(|e| e));
        }
        let cp = stack.entries.last()?.clone();
        match self.unchanged_since(&cp).and_then(|()| self.restore(&cp)) {
            Ok(meldung) => {
                stack.pop();
                Some(meldung)
            }
            Err(meldung) => Some(meldung),
        }
    }

    /// Takes back every change, newest first, and stops at the first one that
    /// stays (refused or failed); `/undo all` would loop on it otherwise.
    pub fn undo_all(&self) -> Vec<String> {
        let mut meldungen = Vec::new();
        loop {
            let vorher = self.checkpoint_count();
            let Some(meldung) = self.undo_last() else {
                break;
            };
            meldungen.push(meldung);
            if self.checkpoint_count() >= vorher {
                break;
            }
        }
        meldungen
    }

    /// Restores the state before `cp`. `Err` = nothing restored.
    pub(super) fn restore(&self, cp: &Checkpoint) -> Result<String, String> {
        let Ok(p) = self.safe(&cp.pfad) else {
            return Err(format!("{}: Pfad nicht mehr gültig.", cp.pfad));
        };
        match &cp.vorher {
            Vorzustand::Fehlte => match std::fs::remove_file(&p) {
                Ok(()) => Ok(format!("{} gelöscht (gab es vorher nicht).", cp.pfad)),
                Err(e) => Err(format!("{}: Löschen fehlgeschlagen: {e}", cp.pfad)),
            },
            Vorzustand::Inhalt(text) => {
                // Like the edit, which can replace a read-only file.
                let written = if p.is_file() {
                    crate::config::write_workspace_file(&p, text)
                } else if p.exists() {
                    Err(std::io::Error::other("Expected a regular file."))
                } else {
                    std::fs::write(&p, text)
                };
                match written {
                    Ok(()) => Ok(format!("{} wiederhergestellt.", cp.pfad)),
                    Err(e) => Err(format!("{}: Wiederherstellen fehlgeschlagen: {e}", cp.pfad)),
                }
            }
            Vorzustand::NichtGesichert => Ok(format!(
                "{}: war zu groß oder binär — nicht gesichert, Datei bleibt wie sie ist.",
                cp.pfad
            )),
        }
    }

    /// `None` without a store: in memory no fingerprint is ever compared; also
    /// while a tool of [`Self::untracked_changes`] runs.
    /// Reads files, so the stack is locked only for a copy of what to compare.
    pub(super) fn note_unchanged_files(&self) -> Option<NotedFiles> {
        let (epoch, end, untracked_started, recorded) = {
            let stack = self.checkpoints.lock().unwrap();
            stack.store.as_ref()?;
            if stack.untracked_running > 0 {
                return None;
            }
            let recorded: Vec<(usize, String, Option<Fingerprint>)> = stack
                .entries
                .iter()
                .enumerate()
                .map(|(i, cp)| (stack.trimmed + i, cp.pfad.clone(), cp.nachher))
                .collect();
            (stack.epoch, stack.end(), stack.untracked_started, recorded)
        };
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        // Only the newest entry of a file describes its present state.
        for (position, name, after) in recorded.into_iter().rev() {
            let Ok(path) = self.safe(&name) else {
                continue;
            };
            if !seen.insert(path.clone()) {
                continue;
            }
            if let Some(after) = after.filter(|after| after.matches_file(&path)) {
                files.push((position, path, after));
            }
        }
        Some(NotedFiles {
            epoch,
            end,
            untracked_started,
            files,
        })
    }

    pub(super) fn record_reworked_files(&self, noted: NotedFiles) {
        for (position, path, before) in noted.files {
            if before.matches_file(&path) {
                continue;
            }
            let Some(now) = Fingerprint::of_file(&path, READ_FILE_MAX_BYTES) else {
                continue;
            };
            let mut stack = self.checkpoints.lock().unwrap();
            // An undo meanwhile: the positions may name other entries.
            if stack.epoch != noted.epoch {
                return;
            }
            // `now` may be the work of a tool that started meanwhile.
            if stack.untracked_started != noted.untracked_started {
                return;
            }
            // Edited again meanwhile: the content belongs to that newer entry.
            let newer = noted.end.saturating_sub(stack.trimmed);
            if stack.entries[newer.min(stack.entries.len())..]
                .iter()
                .any(|cp| self.safe(&cp.pfad).is_ok_and(|p| p == path))
            {
                continue;
            }
            // `None`: trimmed meanwhile.
            if let Some(i) = position.checked_sub(stack.trimmed) {
                let UndoStack { entries, store, .. } = &mut *stack;
                entries[i].nachher = Some(now);
                if let Some(store) = store {
                    store.update(i, &entries[i]);
                }
            }
        }
    }

    /// `Ok` when the file is still as the edit of `cp` left it, or when there
    /// is nothing to compare with. A file that was undone already fails here
    /// too: that is what stops a stale entry (its file could not be deleted)
    /// from undoing a second time.
    pub(super) fn unchanged_since(&self, cp: &Checkpoint) -> Result<(), String> {
        let Some(erwartet) = cp.nachher else {
            return Ok(());
        };
        if matches!(cp.vorher, Vorzustand::NichtGesichert) {
            return Ok(());
        }
        if self.safe(&cp.pfad).is_ok_and(|p| erwartet.matches_file(&p)) {
            return Ok(());
        }
        Err(format!(
            "{}: changed since this edit, not undone. The entry stays; restore the file \
             by hand, or drop the stored entries with `agentkit checkpoints purge`.",
            cp.pfad
        ))
    }
}
