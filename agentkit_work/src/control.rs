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
//! The runner reads the request and leaves it in place: acting on it twice
//! changes nothing, and nothing written later can get lost. A later `cancel`
//! replaces a `pause`, never the other way round.
//!
//! Polling instead of a signal: reading a small file every [`POLL_INTERVAL`]
//! is portable (Windows has no `SIGUSR1`) and needs no new dependency. The
//! runner checks between its own steps; a running agent sees the request
//! through the shared stop switch at its next step, like Ctrl-C.

use std::io::Write as _;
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

    fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "pause" => Some(ControlRequest::Pause),
            "cancel" => Some(ControlRequest::Cancel),
            _ => None,
        }
    }
}

/// Whether a runner reads requests for the project in `dir`. A runner killed
/// without cleanup leaves the file behind together with its `work.lock`; the
/// next runner empties it when it starts.
pub fn runner_listening(dir: &Path) -> bool {
    dir.join(CONTROL_FILE).exists()
}

/// Leaves `request` for the runner of the project in `dir`. A pending
/// cancel is never weakened to a pause. Written to a temporary file and
/// renamed over the request file, so the runner never reads half a word and
/// the file never disappears in between.
pub fn write_request(dir: &Path, request: ControlRequest) -> std::io::Result<()> {
    let path = dir.join(CONTROL_FILE);
    if request == ControlRequest::Pause && read(&path) == Some(ControlRequest::Cancel) {
        return Ok(());
    }
    let tmp = dir.join(format!("{CONTROL_FILE}.{}.tmp", std::process::id()));
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(request.as_str().as_bytes())?;
    file.flush()?;
    drop(file);
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e
    })
}

fn read(path: &Path) -> Option<ControlRequest> {
    ControlRequest::parse(&std::fs::read_to_string(path).ok()?)
}

/// The runner side: creates the request file, reads it, and removes it when
/// the run ends (also on an error or a panic).
pub(crate) struct ControlListener {
    /// `None` for a store without a directory (`WorkStore::in_memory`).
    dir: Option<PathBuf>,
    last_poll: Option<Instant>,
}

impl ControlListener {
    /// Creates the request file empty. That also drops a request left for a
    /// runner that is gone: it was not meant for this one.
    pub(crate) fn start(dir: Option<&Path>) -> Self {
        if let Some(dir) = dir {
            // Best effort: without the file `pause`/`cancel` refuse as they
            // did before #297; the run itself is not affected.
            let _ = std::fs::write(dir.join(CONTROL_FILE), "");
        }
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
        read(&dir.join(CONTROL_FILE))
    }
}

impl Drop for ControlListener {
    fn drop(&mut self) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(CONTROL_FILE));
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

    #[test]
    fn listener_drops_an_old_request_and_cleans_up() {
        let dir = tmp_dir("lifecycle");
        std::fs::write(dir.join(CONTROL_FILE), "cancel").unwrap();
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
        write_request(&dir, ControlRequest::Pause).unwrap();
        assert_eq!(listener.poll(), Some(ControlRequest::Pause));
        assert_eq!(listener.poll(), Some(ControlRequest::Pause));
        write_request(&dir, ControlRequest::Cancel).unwrap();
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
        write_request(&dir, ControlRequest::Cancel).unwrap();
        write_request(&dir, ControlRequest::Pause).unwrap();
        assert_eq!(read(&dir.join(CONTROL_FILE)), Some(ControlRequest::Cancel));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unknown_content_is_no_request() {
        let dir = tmp_dir("garbage");
        let mut listener = ControlListener::start(Some(&dir));
        std::fs::write(dir.join(CONTROL_FILE), "stop now").unwrap();
        assert_eq!(listener.poll(), None);
        drop(listener);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn in_memory_store_has_no_request_file() {
        let mut listener = ControlListener::start(None);
        assert_eq!(listener.poll(), None);
    }
}
