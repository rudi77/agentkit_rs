//! Pause or cancel a live `work run` from another process (#297).
//!
//! A running `work run` holds `work.lock` for its whole life, and a second
//! writer must never break that lock: two processes appending to one journal
//! is the damage the lock exists to prevent. So `work pause`/`work cancel` do
//! not write the journal of a live run. They leave a request in
//! [`CONTROL_FILE`] next to the journal, and the runner itself reads it and
//! journals the result.
//!
//! The runner creates the file empty when it starts and removes it when it
//! ends, so the file has two jobs:
//! - Its existence tells `pause`/`cancel` that the lock holder is a runner
//!   that reads requests, not a short writer such as `approve`. Without it
//!   they refuse as before instead of leaving a request nobody reads.
//! - It exists for the whole run, so the coding tools refuse an item agent
//!   that tries to write it (`write_file` protects only existing files). The
//!   CLI adds the name to the protected paths like the journal and the lock.
//!
//! Requests are appended as lines, never written over: a `pause` written
//! at the same moment as a `cancel` can therefore never erase it, and the
//! runner reads the strongest request in the file (`cancel` beats `pause`).
//! The runner leaves the lines in place: acting on them twice changes
//! nothing. `pause`/`cancel` open the file before they check the journal and
//! never create it, so a request is only ever appended to the file of the
//! runner they checked. If that runner ends in between, its file is gone
//! and the write lands in the removed file (or, where the OS keeps a
//! removed file's name until its last handle closes, the next runner cannot
//! create its file and runs without requests), never in the file of a later
//! runner.
//!
//! Polling instead of a signal: reading a small file every [`POLL_INTERVAL`]
//! is portable (Windows has no `SIGUSR1`) and needs no new dependency. The
//! runner checks between its own steps; a running agent sees the request
//! through the shared stop switch at its next step, like Ctrl-C.

use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Request file of `work pause`/`work cancel`, next to the journal. Exists
/// only while a runner works on the project (or after it was killed).
pub const CONTROL_FILE: &str = "work.control";

/// How often the runner looks for a request while it waits for its workers.
/// Half a second is fast enough for an operator and costs nothing next to a
/// model call.
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// What another process asks a live runner to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRequest {
    /// Stop like Ctrl-C: interrupted attempts do not count, the run is
    /// paused and `work resume` continues it.
    Pause,
    /// Stop and cancel the run for good (`RunCanceled`), like `work cancel`
    /// on a run that is not alive.
    Cancel,
}

impl ControlRequest {
    fn as_str(self) -> &'static str {
        match self {
            ControlRequest::Pause => "pause",
            ControlRequest::Cancel => "cancel",
        }
    }
}

/// The strongest request among the complete words in `content`: a `cancel`
/// anywhere wins over any `pause`. Unknown lines and a line still being
/// written are no request.
fn strongest(content: &str) -> Option<ControlRequest> {
    let mut found = None;
    for line in content.lines() {
        match line.trim() {
            "cancel" => return Some(ControlRequest::Cancel),
            "pause" => found = Some(ControlRequest::Pause),
            _ => {}
        }
    }
    found
}

/// Whether a runner reads requests for the project in `dir`. A runner killed
/// without cleanup leaves the file behind together with its `work.lock`; the
/// next process that takes the lock removes it.
pub fn runner_listening(dir: &Path) -> bool {
    dir.join(CONTROL_FILE).exists()
}

/// Removes a request file nobody reads. Only for a process that holds the
/// project lock: then no runner is alive, so the file is left from one that
/// was killed.
pub fn remove_stale(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(CONTROL_FILE));
}

/// The request file of the live runner, opened by `work pause`/`work cancel`.
pub struct RequestFile(File);

impl RequestFile {
    /// Opens the existing request file in `dir`; never creates it.
    /// `NotFound` means no runner reads requests (any more).
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .append(true)
            .open(dir.join(CONTROL_FILE))
            .map(RequestFile)
    }

    /// Appends `request` and returns the request the runner will act on:
    /// `Cancel` when a cancel is pending, even if `request` is a pause.
    pub fn leave(&mut self, request: ControlRequest) -> std::io::Result<ControlRequest> {
        let mut content = String::new();
        self.0.seek(SeekFrom::Start(0))?;
        self.0.read_to_string(&mut content)?;
        if strongest(&content) == Some(ControlRequest::Cancel) {
            return Ok(ControlRequest::Cancel);
        }
        // One write per line: appends of two processes never interleave
        // inside a line.
        self.0
            .write_all(format!("{}\n", request.as_str()).as_bytes())?;
        self.0.flush()?;
        Ok(request)
    }
}

/// The runner side: creates the request file, reads it, and removes it when
/// the run ends (also on an error or a panic).
pub(crate) struct ControlListener {
    /// `None` for a store without a directory (`WorkStore::in_memory`) and
    /// when the file could not be created.
    dir: Option<PathBuf>,
    last_poll: Option<Instant>,
}

impl ControlListener {
    /// Creates the request file empty. A file left by a runner that is gone
    /// is removed first: its request was not meant for this one. The old
    /// entry is removed, not truncated, so a link at that name is never
    /// followed; `create_new` then makes a fresh, empty file.
    pub(crate) fn start(dir: Option<&Path>) -> Self {
        let dir = dir.filter(|dir| {
            remove_stale(dir);
            // Best effort: without the file `pause`/`cancel` refuse as they
            // did before #297; the run itself is not affected. A file that
            // could not be replaced is not read: it is not this run's.
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(CONTROL_FILE))
                .is_ok()
        });
        ControlListener {
            dir: dir.map(Path::to_path_buf),
            last_poll: None,
        }
    }

    /// Whether the last poll is at least [`POLL_INTERVAL`] ago. For callers
    /// on a hot path (every agent event); the others poll directly.
    pub(crate) fn due(&self) -> bool {
        self.last_poll
            .map_or(true, |last| last.elapsed() >= POLL_INTERVAL)
    }

    /// The pending request, if any.
    pub(crate) fn poll(&mut self) -> Option<ControlRequest> {
        let dir = self.dir.as_deref()?;
        self.last_poll = Some(Instant::now());
        strongest(&std::fs::read_to_string(dir.join(CONTROL_FILE)).ok()?)
    }
}

impl Drop for ControlListener {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            remove_stale(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentkit_work_control_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn leave(dir: &Path, request: ControlRequest) -> ControlRequest {
        RequestFile::open(dir).unwrap().leave(request).unwrap()
    }

    #[test]
    fn listener_drops_an_old_request_and_cleans_up() {
        let dir = tmp_dir("lifecycle");
        std::fs::write(dir.join(CONTROL_FILE), "cancel\n").unwrap();
        let mut listener = ControlListener::start(Some(&dir));
        assert!(runner_listening(&dir));
        assert_eq!(listener.poll(), None, "a request from before the start");
        drop(listener);
        assert!(!runner_listening(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_request_stays_until_the_run_ends() {
        let dir = tmp_dir("stays");
        let mut listener = ControlListener::start(Some(&dir));
        assert_eq!(leave(&dir, ControlRequest::Pause), ControlRequest::Pause);
        assert_eq!(listener.poll(), Some(ControlRequest::Pause));
        assert_eq!(listener.poll(), Some(ControlRequest::Pause));
        assert_eq!(leave(&dir, ControlRequest::Cancel), ControlRequest::Cancel);
        assert_eq!(listener.poll(), Some(ControlRequest::Cancel));
        drop(listener);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_poll_is_due_again_after_the_interval() {
        let dir = tmp_dir("interval");
        let mut listener = ControlListener::start(Some(&dir));
        assert!(listener.due(), "never polled");
        assert_eq!(listener.poll(), None);
        assert!(!listener.due(), "polled just now");
        listener.last_poll = Some(Instant::now() - POLL_INTERVAL);
        assert!(listener.due());
        drop(listener);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pause_never_weakens_a_pending_cancel() {
        let dir = tmp_dir("cancel_wins");
        let mut listener = ControlListener::start(Some(&dir));
        leave(&dir, ControlRequest::Cancel);
        assert_eq!(leave(&dir, ControlRequest::Pause), ControlRequest::Cancel);
        assert_eq!(listener.poll(), Some(ControlRequest::Cancel));
        drop(listener);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Two handles opened before either writes stand for two concurrent
    /// commands: the pause checked the file while it was still empty.
    #[test]
    fn a_concurrent_pause_cannot_erase_a_cancel() {
        let dir = tmp_dir("concurrent");
        let mut listener = ControlListener::start(Some(&dir));
        let mut pause = RequestFile::open(&dir).unwrap();
        let mut cancel = RequestFile::open(&dir).unwrap();
        cancel.leave(ControlRequest::Cancel).unwrap();
        pause.0.write_all(b"pause\n").unwrap();
        assert_eq!(listener.poll(), Some(ControlRequest::Cancel));
        drop(listener);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn no_request_file_is_created_without_a_runner() {
        let dir = tmp_dir("no_runner");
        let error = RequestFile::open(&dir).err().expect("no request file");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(!runner_listening(&dir));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_content_and_half_words_are_no_request() {
        let dir = tmp_dir("garbage");
        let mut listener = ControlListener::start(Some(&dir));
        std::fs::write(dir.join(CONTROL_FILE), "stop now\ncanc").unwrap();
        assert_eq!(listener.poll(), None);
        drop(listener);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn in_memory_store_has_no_request_file() {
        let mut listener = ControlListener::start(None);
        assert_eq!(listener.poll(), None);
    }

    /// A link at the request file's name is replaced, never followed: the
    /// runner must not truncate the file it points to.
    #[cfg(unix)]
    #[test]
    fn start_does_not_follow_a_link() {
        let dir = tmp_dir("link");
        let target = dir.join("other.txt");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(CONTROL_FILE)).unwrap();
        let listener = ControlListener::start(Some(&dir));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(!std::fs::symlink_metadata(dir.join(CONTROL_FILE))
            .unwrap()
            .file_type()
            .is_symlink());
        drop(listener);
        std::fs::remove_dir_all(&dir).ok();
    }
}
