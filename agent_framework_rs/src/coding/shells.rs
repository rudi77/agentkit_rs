//! Background shells: start a long-running command (dev server, watcher, slow
//! build), keep working, poll its output, stop it.
//!
//! `run_shell` blocks until the command ends or times out, so a dev server
//! cannot be started with it. Here the child stays in a table owned by the
//! [`CodingTools`](super::CodingTools) instance (shared by all its clones). It
//! lives in its own process group like every `run_shell` child, so
//! [`kill_tree`] ends the whole tree. Opt-in: the three tools are only
//! registered after [`CodingTools::with_background_shells`](super::CodingTools::with_background_shells).

use super::{drain, kill_tree, shell_command, spawn_piped, teile_ausgabe, Ausgabe};
use super::{CodingTools, LESER_FRIST, SHELL_OUTPUT_BUDGET};
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Running shells per tool set. A hard limit instead of a queue: a model that
/// starts shells in a loop gets told to stop one first.
const MAX_RUNNING: usize = 8;

struct BackgroundShell {
    id: usize,
    command: String,
    child: Child,
    readers: Option<[JoinHandle<()>; 2]>,
    out: Arc<Mutex<Ausgabe>>,
    err: Arc<Mutex<Ausgabe>>,
}

impl BackgroundShell {
    /// `None` while the process runs. Once it returned `Some` the child is
    /// reaped, so its PID (= process group id) may be reused: never signal a
    /// shell after that.
    fn exit_code(&mut self) -> Option<i32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|status| status.code().unwrap_or(-1))
    }

    /// The command, cut to one short line, so the model can tell its shells apart.
    fn label(&self) -> String {
        let line = self.command.lines().next().unwrap_or("");
        line.chars().take(60).collect()
    }

    /// The child can exit before the readers have copied the last bytes.
    /// As in run_shell, bound the wait in case a descendant keeps a pipe open.
    fn finish_reading(&mut self) {
        use std::time::Instant;

        if let Some(readers) = self.readers.take() {
            let deadline = Instant::now() + LESER_FRIST;
            while !readers.iter().all(JoinHandle::is_finished) && Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }

    /// Output since the previous call, formatted like a `run_shell` result.
    /// Taking the buffers empties them, so every poll shows only what is new.
    fn take_output(&self) -> String {
        let take = |buf: &Mutex<Ausgabe>| {
            let bytes = std::mem::take(&mut *buf.lock().unwrap()).into_bytes();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let (stdout, stderr) =
            teile_ausgabe(&take(&self.out), &take(&self.err), SHELL_OUTPUT_BUDGET);
        format!("--- STDOUT ---\n{stdout}\n--- STDERR ---\n{stderr}")
    }
}

/// The table of background shells. Dropping the last owner (the last
/// `CodingTools` clone) kills what still runs: a dev server must not outlive
/// the agent that started it. A hard `process::exit` skips this.
#[derive(Default)]
pub(super) struct BackgroundShells {
    last_id: usize,
    jobs: Vec<BackgroundShell>,
}

impl Drop for BackgroundShells {
    fn drop(&mut self) {
        for job in &mut self.jobs {
            if job.exit_code().is_none() {
                kill_tree(&mut job.child);
            }
        }
    }
}

impl CodingTools {
    /// `shell_start`: same guardrails and approval as `run_shell`, then spawn
    /// and return the id at once.
    pub(super) fn shell_start(&self, command: &str) -> Result<String, String> {
        if let Some(refused) = self.shell_vorpruefung(command) {
            return Ok(refused);
        }
        let mut shells = self.shells.lock().unwrap();
        // Bound exited jobs too: each can retain two large output buffers.
        // Evict the oldest finished job only after the new spawn succeeds.
        let reclaim = if shells.jobs.len() >= MAX_RUNNING {
            let Some(i) = shells.jobs.iter_mut().position(|j| j.exit_code().is_some()) else {
                return Ok(format!(
                    "ERROR: {MAX_RUNNING} background shells are already running. \
                     Stop one with shell_stop first."
                ));
            };
            Some(i)
        } else {
            None
        };
        let mut cmd = shell_command(command);
        cmd.current_dir(&self.inner.workspace);
        self.sandbox_shell(&mut cmd)?;
        let mut child = spawn_piped(&mut cmd)?;
        let (stdout, out) = drain(child.stdout.take());
        let (stderr, err) = drain(child.stderr.take());
        if let Some(i) = reclaim {
            shells.jobs.remove(i);
        }
        shells.last_id += 1;
        let id = shells.last_id;
        shells.jobs.push(BackgroundShell {
            id,
            command: command.to_string(),
            child,
            readers: Some([stdout, stderr]),
            out,
            err,
        });
        Ok(format!(
            "started shell-{id}. Poll it with shell_output, end it with shell_stop."
        ))
    }

    /// `shell_output`: state plus the output produced since the last call.
    pub(super) fn shell_output(&self, id: &str) -> Result<String, String> {
        let mut shells = self.shells.lock().unwrap();
        let Some(job) = find(&mut shells, id) else {
            return Ok(unknown(id));
        };
        let state = match job.exit_code() {
            None => "running".to_string(),
            Some(code) => {
                job.finish_reading();
                format!("exited, exit={code}")
            }
        };
        Ok(format!(
            "{id} `{}`: {state}\n{}",
            job.label(),
            job.take_output()
        ))
    }

    /// `shell_stop`: end the whole process tree, return what is left of its
    /// output. An already ended shell is only reported, not signalled.
    pub(super) fn shell_stop(&self, id: &str) -> Result<String, String> {
        let mut shells = self.shells.lock().unwrap();
        let Some(job) = find(&mut shells, id) else {
            return Ok(unknown(id));
        };
        let state = match job.exit_code() {
            Some(code) => format!("had already exited, exit={code}"),
            None => {
                kill_tree(&mut job.child);
                "stopped".to_string()
            }
        };
        job.finish_reading();
        Ok(format!(
            "{id} `{}`: {state}\n{}",
            job.label(),
            job.take_output()
        ))
    }
}

/// `shell-N` -> the N-th started shell.
fn find<'a>(shells: &'a mut BackgroundShells, id: &str) -> Option<&'a mut BackgroundShell> {
    let n: usize = id.strip_prefix("shell-")?.parse().ok()?;
    shells.jobs.iter_mut().find(|job| job.id == n)
}

fn unknown(id: &str) -> String {
    format!("ERROR: no background shell '{id}'. Ids look like shell-1 and come from shell_start.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::ApproveFn;
    use crate::tools::{ToolEffect, ToolRegistry};
    use std::time::{Duration, Instant};

    fn workspace(name: &str) -> String {
        let dir =
            std::env::temp_dir().join(format!("agentkit_bgshell_{name}_{}", std::process::id()));
        dir.to_str().unwrap().to_string()
    }

    fn tools(name: &str) -> CodingTools {
        CodingTools::new(&workspace(name), false).with_background_shells(true)
    }

    fn long_running() -> &'static str {
        if cfg!(windows) {
            "Start-Sleep 60"
        } else {
            "sleep 60"
        }
    }

    /// Polls until `done(all output so far)` holds. Every poll returns only the
    /// new output, so the pieces are collected here.
    fn poll_until(t: &CodingTools, id: &str, done: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut seen = String::new();
        while Instant::now() < deadline {
            seen.push_str(&t.shell_output(id).unwrap());
            if done(&seen) {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("condition not reached, output so far: {seen}");
    }

    #[test]
    fn tools_exist_only_after_opt_in() {
        let mut off = ToolRegistry::new();
        CodingTools::new(&workspace("off"), false).register(&mut off, None);
        let mut on = ToolRegistry::new();
        tools("on").register(&mut on, None);
        for name in ["shell_start", "shell_output", "shell_stop"] {
            assert!(!off.has(name), "{name} must be off by default");
            assert!(on.has(name), "{name} missing after opt-in");
            assert_eq!(on.effect(name), Some(ToolEffect::Destructive), "{name}");
        }
    }

    #[test]
    fn finished_shell_reports_exit_code_and_output() {
        let t = tools("done");
        let started = t.shell_start("echo bg-hello").unwrap();
        assert!(started.starts_with("started shell-1"), "{started}");
        let seen = poll_until(&t, "shell-1", |s| {
            s.contains("exited, exit=0") && s.contains("--- STDOUT ---\nbg-hello")
        });
        assert!(seen.contains("`echo bg-hello`"), "{seen}");
    }

    #[test]
    fn each_poll_returns_only_new_output() {
        let t = tools("delta");
        t.shell_start("echo once").unwrap();
        poll_until(&t, "shell-1", |s| s.contains("--- STDOUT ---\nonce"));
        poll_until(&t, "shell-1", |s| s.contains("exited"));
        let again = t.shell_output("shell-1").unwrap();
        // The header repeats the command, so look at the STDOUT section.
        assert!(
            again.contains("--- STDOUT ---\n\n--- STDERR ---"),
            "output was delivered twice: {again}"
        );
    }

    #[test]
    fn running_shell_can_be_stopped() {
        let t = tools("stop");
        t.shell_start(long_running()).unwrap();
        let running = t.shell_output("shell-1").unwrap();
        assert!(running.contains(": running"), "{running}");
        let stopped = t.shell_stop("shell-1").unwrap();
        assert!(stopped.contains(": stopped"), "{stopped}");
        let after = t.shell_output("shell-1").unwrap();
        assert!(after.contains("exited"), "{after}");
        // A second stop must not signal the already reaped process again.
        let twice = t.shell_stop("shell-1").unwrap();
        assert!(twice.contains("had already exited"), "{twice}");
    }

    #[cfg(unix)]
    #[test]
    fn finished_jobs_are_evicted_without_reusing_ids() {
        let t = tools("evict");
        t.shell_start(long_running()).unwrap();
        for n in 2..=MAX_RUNNING + 1 {
            let id = format!("shell-{n}");
            let started = t.shell_start("echo final").unwrap();
            assert!(started.starts_with(&format!("started {id}.")), "{started}");
            let seen = poll_until(&t, &id, |s| s.contains("exited"));
            assert!(seen.contains("--- STDOUT ---\nfinal"), "{seen}");
        }
        assert_eq!(t.shells.lock().unwrap().jobs.len(), MAX_RUNNING);
        assert!(t.shell_output("shell-1").unwrap().contains(": running"));
        assert!(t.shell_output("shell-2").unwrap().starts_with("ERROR:"));
        assert!(t.shell_output("shell-3").unwrap().contains("exited"));
    }

    #[test]
    fn unknown_id_is_a_soft_error() {
        let t = tools("unknown");
        for id in ["shell-1", "shell-0", "nope", ""] {
            assert!(t
                .shell_output(id)
                .unwrap()
                .starts_with("ERROR: no background shell"));
            assert!(t
                .shell_stop(id)
                .unwrap()
                .starts_with("ERROR: no background shell"));
        }
    }

    #[test]
    fn refused_command_is_not_started() {
        let refuse: ApproveFn = Arc::new(|_| false);
        let t = CodingTools::with_approve(&workspace("refuse"), true, refuse, 10)
            .with_background_shells(true);
        assert_eq!(t.shell_start("echo hi").unwrap(), "ABGELEHNT vom Benutzer.");
        assert!(t
            .shell_output("shell-1")
            .unwrap()
            .starts_with("ERROR: no background shell"));
    }

    #[test]
    fn running_shells_are_capped() {
        let t = tools("cap");
        for _ in 0..MAX_RUNNING {
            assert!(t
                .shell_start(long_running())
                .unwrap()
                .starts_with("started"));
        }
        let refused = t.shell_start(long_running()).unwrap();
        assert!(refused.starts_with("ERROR:"), "{refused}");
        // Stopping one frees a slot.
        t.shell_stop("shell-1").unwrap();
        assert!(t
            .shell_start(long_running())
            .unwrap()
            .starts_with("started"));
    }

    /// The last owner going away must take the running shell with it.
    #[cfg(unix)]
    #[test]
    fn dropping_the_tools_kills_running_shells() {
        let t = tools("drop");
        t.shell_start("echo $$; exec sleep 60").unwrap();
        let seen = poll_until(&t, "shell-1", |s| {
            s.lines().any(|l| l.trim().parse::<u32>().is_ok())
        });
        let pid = seen
            .lines()
            .find_map(|l| l.trim().parse::<u32>().ok())
            .unwrap();
        let alive = |pid: u32| {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        assert!(alive(pid));
        drop(t);
        assert!(!alive(pid), "shell {pid} outlived its tools");
    }
}
