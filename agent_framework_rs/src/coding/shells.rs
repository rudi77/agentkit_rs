//! Background shells: start a long-running command (dev server, watcher, slow
//! build), keep working, poll its output, stop it.
//!
//! `run_shell` blocks until the command ends or times out, so a dev server
//! cannot be started with it. Here the child stays in a table owned by the
//! [`CodingTools`](super::CodingTools) instance (shared by all its clones). It
//! is tied to a [`Lifeline`] (Job Object on Windows, guard process and its
//! process group on Unix), which ends the whole tree on `shell_stop`, when the
//! tools are dropped, and when agentkit exits by force. Opt-in: the three tools are only registered
//! after [`CodingTools::with_background_shells`](super::CodingTools::with_background_shells).

use super::piped;
use super::{drain, shell_command, teile_ausgabe, Ausgabe};
use super::{CodingTools, LESER_FRIST, SHELL_OUTPUT_BUDGET};
use crate::child_process::{kill_tree, spawn_tied, Lifeline};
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
    /// Dropped with the job: ends what is left of its process tree.
    lifeline: Lifeline,
}

impl BackgroundShell {
    /// Ends the running shell and its whole tree. The lifeline goes first: on
    /// Unix the shell sits in its guard's process group, not in its own.
    fn end_tree(&mut self) {
        self.lifeline.cut();
        let _ = kill_tree(&mut self.child);
    }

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
/// the agent that started it. A hard `process::exit` skips this `Drop`; then
/// the operating system closes each job's [`Lifeline`], which ends its tree.
#[derive(Default)]
pub(super) struct BackgroundShells {
    last_id: usize,
    jobs: Vec<BackgroundShell>,
}

impl Drop for BackgroundShells {
    fn drop(&mut self) {
        for job in &mut self.jobs {
            if job.exit_code().is_none() {
                job.end_tree();
            }
        }
    }
}

impl CodingTools {
    /// `shell_start`: same guardrails and approval as `run_shell`, then spawn
    /// and return the id at once.
    pub(super) fn shell_start(&self, command: &str) -> Result<String, String> {
        if let Some(refused) = self.shell_vorpruefung("shell_start", command) {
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
        piped(&mut cmd);
        let (mut child, lifeline) = spawn_tied(&mut cmd)?;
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
            lifeline,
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
    /// output. An already ended shell is not signalled; cutting its lifeline
    /// still ends what it left running (`server &`).
    pub(super) fn shell_stop(&self, id: &str) -> Result<String, String> {
        let mut shells = self.shells.lock().unwrap();
        let Some(job) = find(&mut shells, id) else {
            return Ok(unknown(id));
        };
        let state = match job.exit_code() {
            Some(code) => format!("had already exited, exit={code}"),
            None => {
                job.end_tree();
                "stopped".to_string()
            }
        };
        job.lifeline.cut();
        job.finish_reading();
        Ok(format!(
            "{id} `{}`: {state}\n{}",
            job.label(),
            job.take_output()
        ))
    }
}

/// How long [`CodingTools::stop_background_shells`] waits for the processes of
/// one shell.
const SHELL_END_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

impl CodingTools {
    /// Ends all background shells of this tool set, for example before the
    /// directory they run in is removed. Returns the commands that still ran.
    pub fn stop_background_shells(&self) -> Vec<String> {
        // Also after a panic in `shell_start`: cleaning up must not panic again.
        let shells = self.shells.lock();
        let mut shells = shells.unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut jobs = std::mem::take(&mut shells.jobs);
        drop(shells);
        let mut stopped = Vec::new();
        for job in &mut jobs {
            let runs = job.exit_code().is_none();
            if runs {
                stopped.push(job.label());
            }
            // Also what an ended shell left running (`server &`), and until it
            // is gone: it can hold files of the directory open.
            let child = &mut job.child;
            job.lifeline.cut_and_wait(SHELL_END_LIMIT, || {
                if runs {
                    let _ = kill_tree(child);
                }
            });
        }
        for job in &mut jobs {
            job.finish_reading();
        }
        stopped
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

    /// A shell command that starts a long-running grandchild, prints its pid
    /// and exits. The grandchild's parent is then gone: `taskkill /T` no longer
    /// finds it, and `Drop` skips the shell because it no longer runs.
    #[cfg(any(windows, target_os = "linux"))]
    fn orphan_grandchild() -> &'static str {
        if cfg!(windows) {
            "(Start-Process -PassThru -WindowStyle Hidden -FilePath powershell \
             -ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep 120').Id"
        } else {
            "sleep 120 >/dev/null 2>&1 & echo $!"
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn first_pid(text: &str) -> Option<u32> {
        text.lines().find_map(|line| line.trim().parse().ok())
    }

    /// Starts [`orphan_grandchild`] as `shell-1`, waits until the shell has
    /// exited and returns the pid of the grandchild, which still runs.
    #[cfg(any(windows, target_os = "linux"))]
    fn start_orphan(t: &CodingTools) -> u32 {
        t.shell_start(orphan_grandchild()).unwrap();
        let seen = poll_until(t, "shell-1", |s| {
            s.contains("exited, exit=0") && first_pid(s).is_some()
        });
        let pid = first_pid(&seen).unwrap();
        assert!(grandchild_alive(pid), "grandchild {pid} did not start");
        pid
    }

    /// Asks Windows about this one process; `tasklist` needs the right to
    /// enumerate all of them, which a restricted session may not have. Only
    /// "no such pid" and a real exit code mean gone. A probe that cannot tell
    /// panics, so it neither makes a test pass nor looks like a survivor.
    ///
    /// Exit code 259 is also what a running process reports; it counts as
    /// alive (the grandchildren here never exit with it). A pid reused by
    /// another process also counts as alive: a false alarm, never a false pass.
    #[cfg(windows)]
    fn grandchild_alive(pid: u32) -> bool {
        use std::ffi::c_void;
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const ERROR_INVALID_PARAMETER: i32 = 87;
        const STILL_ACTIVE: u32 = 259;

        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> *mut c_void;
            fn GetExitCodeProcess(process: *mut c_void, exit_code: *mut u32) -> i32;
        }

        // SAFETY: plain call; the result is checked for null and then owned by
        // exactly one OwnedHandle, which closes it.
        let process = unsafe {
            let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if raw.is_null() {
                let error = std::io::Error::last_os_error();
                // The documented answer for a pid that does not exist.
                if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER) {
                    return false;
                }
                panic!("probe failed, state of process {pid} unknown: OpenProcess: {error}");
            }
            OwnedHandle::from_raw_handle(raw)
        };
        let mut code = 0;
        // SAFETY: `process` is a valid handle with query access and `code`
        // outlives the call.
        if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
            let error = std::io::Error::last_os_error();
            panic!("probe failed, state of process {pid} unknown: GetExitCodeProcess: {error}");
        }
        code == STILL_ACTIVE
    }

    /// The probe tells a running process from an ended one, also while a
    /// handle (`child`) still keeps the ended one's pid in use. It cannot take
    /// the right to enumerate processes away, so it does not show why
    /// `tasklist` was replaced.
    #[cfg(windows)]
    #[test]
    fn the_grandchild_probe_tells_running_from_ended() {
        /// A failing assertion must not leave the process behind.
        struct EndOnDrop(std::process::Child);
        impl Drop for EndOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let mut child = EndOnDrop(
            std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Start-Sleep 60",
                ])
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        assert!(grandchild_alive(pid), "running");
        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(!grandchild_alive(pid), "ended, handle still open");
        drop(child);
        assert!(ends_soon(pid), "ended, pid released");
    }

    /// A killed orphan may stay a zombie until init reaps it; that counts as
    /// dead. Only a missing `/proc` entry means gone; any other read error or
    /// an unreadable state counts as alive, so it can never make a test pass.
    #[cfg(target_os = "linux")]
    fn grandchild_alive(pid: u32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => match stat.rsplit_once(") ") {
                Some((_, rest)) => !rest.starts_with(['Z', 'X']),
                None => true,
            },
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn ends_soon(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if !grandchild_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn dropping_the_tools_kills_an_orphaned_grandchild() {
        let t = tools("orphan_drop");
        let pid = start_orphan(&t);
        drop(t);
        assert!(ends_soon(pid), "grandchild {pid} outlived its tools");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn stopping_an_exited_shell_kills_what_it_left_running() {
        let t = tools("orphan_stop");
        let pid = start_orphan(&t);
        let stopped = t.shell_stop("shell-1").unwrap();
        assert!(stopped.contains("had already exited"), "{stopped}");
        assert!(ends_soon(pid), "grandchild {pid} outlived shell_stop");
    }

    /// Set by [`forced_exit_kills_shell_descendants`] for its child process.
    #[cfg(any(windows, target_os = "linux"))]
    const HELPER_WORKSPACE: &str = "AGENTKIT_TEST_LIFELINE_WORKSPACE";

    /// Not a test of its own: the child process of
    /// [`forced_exit_kills_shell_descendants`]. Without its variable it does nothing.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    #[ignore = "helper process of forced_exit_kills_shell_descendants"]
    fn forced_exit_helper() {
        let Some(ws) = std::env::var_os(HELPER_WORKSPACE) else {
            return;
        };
        let t = CodingTools::new(ws.to_str().unwrap(), false).with_background_shells(true);
        let pid = start_orphan(&t);
        println!("GRANDCHILD {pid}");
        // Killed from outside long before this ends, so `t` is never dropped.
        std::thread::sleep(Duration::from_secs(60));
    }

    /// A hard kill of agentkit (TerminateProcess, SIGKILL) runs no `Drop`.
    /// The operating system closes the lifeline, which must end the tree.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn forced_exit_kills_shell_descendants() {
        use std::io::BufRead;

        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let mut helper = KillOnDrop(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "coding::shells::tests::forced_exit_helper",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(HELPER_WORKSPACE, workspace("forced"))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let stdout = helper.0.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                // libtest prints the test name on the same line first.
                if let Some((_, pid)) = line.split_once("GRANDCHILD ") {
                    let _ = tx.send(pid.trim().parse::<u32>().ok());
                    return;
                }
            }
        });
        let pid = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("helper reported no grandchild")
            .expect("helper printed no pid");
        assert!(grandchild_alive(pid), "grandchild {pid} did not start");
        drop(helper);
        assert!(
            ends_soon(pid),
            "grandchild {pid} outlived the forced exit of its agent"
        );
    }
}
