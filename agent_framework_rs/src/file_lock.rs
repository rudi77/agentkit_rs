//! An operating system lock on a file, shared by the stores that allow one
//! writer at a time (undo checkpoints, `agentkit-graph`, `agentkit-work`).
//!
//! The system releases it when the process ends, also after a crash. Never
//! delete a file locked this way as part of the release: a waiter would then
//! lock the deleted file while the next process locks a new one at the path.

use std::fs::{File, TryLockError};
use std::io;

/// An open lock file. Dropping it releases the lock.
#[derive(Debug)]
pub struct FileLock(File);

// `File::try_lock` sets the lower limit of `rust-version`: stable since 1.89.
impl FileLock {
    /// Wraps the open file; nothing is locked yet.
    pub fn new(file: File) -> Self {
        FileLock(file)
    }

    /// Takes the lock without waiting. `Ok(false)` = another handle holds it,
    /// in this process or another one. `Err` = the file system has no locks.
    pub fn try_lock(&self) -> io::Result<bool> {
        match self.0.try_lock() {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    pub(crate) fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for FileLock {
    /// Unlocks explicitly instead of just closing the handle: a child process
    /// forked at this moment still holds a copy of it until its `exec`, and
    /// closing would leave the lock with that copy.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_handle_gets_the_lock_only_after_the_first_is_dropped() {
        let path = std::env::temp_dir().join(format!("agentkit_file_lock_{}", std::process::id()));
        let open = || FileLock::new(File::create(&path).unwrap());
        let first = open();
        let second = open();
        assert!(first.try_lock().unwrap());
        assert!(!second.try_lock().unwrap());
        // A copy of the handle, as a forked child has it, does not keep it.
        let copy = first.file().try_clone().unwrap();
        drop(first);
        assert!(second.try_lock().unwrap());
        drop(copy);
        std::fs::remove_file(&path).ok();
    }
}
