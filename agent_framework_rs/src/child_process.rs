//! Starts and ends child processes with their whole tree, for shells, language
//! servers and MCP servers.
//!
//! [`spawn_tied`] ties a process tree to a [`Lifeline`] value and to the agentkit
//! process itself; background shells, language servers and MCP servers use it, on
//! Windows also foreground commands. [`kill_tree`] ends a tree without a lifeline, [`shut_down`]
//! a server after a grace period.
//!
//! `kill_tree` covers a normal stop, but a forced exit of agentkit (crash,
//! `process::exit`, a hard kill from outside) runs no cleanup at all, and on
//! Windows `taskkill /T` misses a grandchild whose parent already exited. The
//! lifeline closes both gaps without a new dependency:
//!
//! - **Windows:** the shell starts suspended, joins a Job Object with
//!   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and only then runs, so every process
//!   it starts is in the job too. agentkit holds the only job handle; when it
//!   is closed, explicitly or by the kernel on any process exit, every process
//!   in the job ends.
//! - **Unix:** a tiny guard (`/bin/sh`) starts first as leader of a new
//!   process group, the shell joins that group. The guard ignores catchable
//!   signals and blocks reading one end of a socket pair; agentkit holds the
//!   other end. When that end closes, explicitly or by the kernel on any
//!   process exit, the read returns and the guard kills its process group.
//!   Unlike `PR_SET_PDEATHSIG` this does not depend on the spawning thread
//!   staying alive, and it reaches grandchildren too. While the guard lives,
//!   the group id cannot be reused.
//!
//! Limits: on Unix a descendant that leaves the group (`setsid`) is not
//! covered, and a SIGKILL to the group (`kill -KILL 0` from the shell) takes
//! the guard with it. On Windows the shell exists, suspended and outside the
//! job, for the moment between `CreateProcess` and `AssignProcessToJobObject`;
//! a forced exit of agentkit exactly then leaves a suspended shell behind that
//! has run no code. Closing that window needs `PROC_THREAD_ATTRIBUTE_JOB_LIST`
//! and a hand-written `CreateProcess`, which std does not offer on stable.

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// Keeps one child process tree alive. Dropping it, or
/// calling [`Lifeline::cut`], ends every process of the tree that still runs,
/// including grandchildren whose parent already exited.
pub struct Lifeline {
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    #[cfg(unix)]
    link: Option<std::os::unix::net::UnixStream>,
    #[cfg(unix)]
    guard: Child,
}

impl Drop for Lifeline {
    fn drop(&mut self) {
        self.cut();
    }
}

/// Preserves the caller's stdio setup and ties the process tree to the
/// returned [`Lifeline`]. If the tie cannot be made, the child is killed and
/// the error is returned. No child runs without a lifeline.
pub fn spawn_tied(cmd: &mut Command) -> Result<(Child, Lifeline), String> {
    imp::spawn_tied(cmd, 0)
}

/// [`spawn_tied`], or without a lifeline (`None`) if the tie cannot be made: for
/// a command that must not fail for that reason.
#[cfg(windows)]
pub(crate) fn spawn_tied_if_possible(
    cmd: &mut Command,
) -> Result<(Child, Option<Lifeline>), String> {
    tied_or_plain(cmd, 0)
}

/// Starts a server that a Ctrl-C in the terminal must not reach: on Unix it is
/// in another process group anyway, on Windows it gets a console process group
/// of its own, which ignores Ctrl-C. Without a lifeline (`None`) if the tie
/// cannot be made: such a server can outlive a forced exit of agentkit. On Unix
/// it then leads its own group, so [`kill_tree`] reaches its tree.
pub(crate) fn spawn_server(cmd: &mut Command) -> Result<(Child, Option<Lifeline>), String> {
    tied_or_plain(cmd, CREATE_NEW_PROCESS_GROUP)
}

/// Windows process creation flag; Unix ignores it.
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

fn tied_or_plain(cmd: &mut Command, flags: u32) -> Result<(Child, Option<Lifeline>), String> {
    if let Ok((child, lifeline)) = imp::spawn_tied(cmd, flags) {
        return Ok((child, Some(lifeline)));
    }
    // Without the "start suspended" flag `spawn_tied` left on the command.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, flags);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    Ok((child, None))
}

/// Ends the child process TOGETHER WITH its own children.
///
/// `Child::kill` alone only hits bash/powershell: a build or test run below it
/// kept running after a timeout or the stop button (#23). On Unix the child
/// therefore sits in its own process group (the caller sets it) and the
/// whole group gets SIGKILL, through the `kill` program, because `std` has no
/// group kill and no dependency should be added for it. Without `kill`
/// (minimal container) the old behaviour stays; the `Child::kill` that follows
/// runs in any case.
///
/// On Windows `taskkill /T` does this: it follows the parent-child chain down
/// from the child. A grandchild whose parent already exited is no longer on
/// that chain and keeps running; only a [`Lifeline`] reaches it.
///
/// `Err` says why `taskkill` did not end the whole tree (a restricted session
/// may deny it), or that the child is still there after a limited wait; the
/// child itself is killed in any case.
pub(crate) fn kill_tree(child: &mut Child) -> Result<(), String> {
    #[cfg(windows)]
    let tree = {
        // Before `Child::kill`: once the child is gone, `taskkill` finds no
        // children from its PID any more.
        let pid = child.id().to_string();
        run_kill_tool(
            Command::new("taskkill").args(["/T", "/F", "/PID", &pid]),
            KILL_TOOL_LIMIT,
        )
        .map_err(|e| format!("taskkill: {e}"))
    };
    #[cfg(unix)]
    {
        // Until the child is reaped by `wait`, its PID (= group id) cannot
        // be reused.
        let group = format!("-{}", child.id());
        let _ = run_kill_tool(
            Command::new("kill").args(["-KILL", "--", &group]),
            KILL_TOOL_LIMIT,
        );
    }
    #[cfg(unix)]
    let tree = Ok(());
    let _ = child.kill();
    tree.and(wait_killed(child))
}

/// Longest wait for `kill` or `taskkill`. A tool that hangs must not block the
/// caller, who may hold a lock; `Child::kill` follows in any case.
const KILL_TOOL_LIMIT: Duration = Duration::from_secs(10);

/// Longest wait for a killed process to be gone.
const REAP_LIMIT: Duration = Duration::from_secs(2);

/// Waits a limited time until a killed `child` is gone and reaps it. Killing is
/// only a request: a process blocked in a system call can stay for longer.
/// `Err` if it is still there; the caller then passes it to [`reap_later`].
fn wait_killed(child: &mut Child) -> Result<(), String> {
    match wait_for_exit(child, REAP_LIMIT) {
        Some(_) => Ok(()),
        None => Err(format!("no exit within {REAP_LIMIT:?} after the kill")),
    }
}

/// Reaps `child` whenever it ends, on a thread nobody waits for: otherwise it
/// stays a zombie on Unix until agentkit exits.
pub(crate) fn reap_later(mut child: Child) {
    let _ = std::thread::Builder::new()
        .name("reaper".to_string())
        .spawn(move || child.wait());
}

/// Ends a child on a [`Lifeline`] with its whole tree, in bounded time. `Err`
/// if the child is still there.
pub(crate) fn end_with_lifeline(child: &mut Child, mut lifeline: Lifeline) -> Result<(), String> {
    lifeline.cut();
    let _ = child.kill();
    wait_killed(child)
}

/// Ends what [`spawn_tied`] started, in bounded time, also what a child that
/// already exited left running. `Err` if the child is still there: it is then
/// reaped in the background once it ends.
pub fn end_tied(mut child: Child, lifeline: Lifeline) -> Result<(), String> {
    let ended = end_with_lifeline(&mut child, lifeline);
    if ended.is_err() {
        reap_later(child);
    }
    ended
}

/// Runs a tool that ends processes, for at most `limit`.
fn run_kill_tool(cmd: &mut Command, limit: Duration) -> Result<(), String> {
    let mut tool = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    match wait_for_exit(&mut tool, limit) {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(status.to_string()),
        None => {
            let _ = tool.kill();
            wait_for_exit(&mut tool, REAP_LIMIT);
            Err(format!("no exit within {limit:?}"))
        }
    }
}

/// Polls `done` for at most `limit`.
fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !done() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Waits at most `limit` for `child` and reaps it. `None` if it still runs.
fn wait_for_exit(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    let mut pause = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(None) if Instant::now() < deadline => std::thread::sleep(pause),
            status => return status.ok().flatten(),
        }
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// Ends a server whose input the caller already closed: waits at most `grace`
/// for its exit, then ends it and, with a `lifeline`, all that is left of its
/// tree. The direct child may be gone by then and its workers not. Without a
/// lifeline only a child that still runs is killed ([`kill_tree`]): the PID of
/// a reaped one may belong to another process. Every wait is bounded. Safe to
/// repeat.
///
/// With a lifeline it also waits at most `gone` until no process of the tree is
/// left, so what they held (a port, a lock file) is free for a successor.
pub(crate) fn shut_down(
    child: &mut Child,
    lifeline: Option<&mut Lifeline>,
    grace: Duration,
    gone: Duration,
) {
    let exited = wait_for_exit(child, grace).is_some();
    if let Some(lifeline) = lifeline {
        lifeline.cut_and_wait(gone, || {
            let _ = child.kill();
            wait_for_exit(child, REAP_LIMIT);
        });
    } else if !exited {
        let _ = kill_tree(child);
    }
}

#[cfg(windows)]
mod imp {
    use super::{kill_tree, wait_until, Child, Command, Lifeline};
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::os::windows::process::CommandExt;
    use std::time::Duration;

    type Handle = *mut c_void;

    const CREATE_SUSPENDED: u32 = 0x0000_0004;
    const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION_CLASS: i32 = 1;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
    const THREAD_SUSPEND_RESUME: u32 = 0x0000_0002;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    /// `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    struct BasicAccountingInformation {
        total_user_time: i64,
        total_kernel_time: i64,
        this_period_total_user_time: i64,
        this_period_total_kernel_time: i64,
        total_page_fault_count: u32,
        total_processes: u32,
        active_processes: u32,
        total_terminated_processes: u32,
    }

    /// `THREADENTRY32`.
    #[repr(C)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn QueryInformationJobObject(
            job: Handle,
            class: i32,
            info: *mut c_void,
            len: u32,
            returned: *mut u32,
        ) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        fn OpenThread(access: u32, inherit: i32, thread_id: u32) -> Handle;
        fn ResumeThread(thread: Handle) -> u32;
    }

    pub(super) fn spawn_tied(cmd: &mut Command, flags: u32) -> Result<(Child, Lifeline), String> {
        let job = kill_on_close_job().map_err(|e| format!("process job object: {e}"))?;
        // Suspended, so the shell cannot start a process before it is in the job.
        cmd.creation_flags(CREATE_SUSPENDED | flags);
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let lifeline = Lifeline { job: Some(job) };
        if let Err(e) = join_and_resume(&lifeline, &child) {
            // Closing the job kills the child if it joined; kill it in any case.
            drop(lifeline);
            let _ = kill_tree(&mut child);
            return Err(format!("process job object: {e}"));
        }
        Ok((child, lifeline))
    }

    fn kill_on_close_job() -> std::io::Result<OwnedHandle> {
        // SAFETY: both pointers may be null (default security, unnamed job).
        // The returned handle is checked and then owned by exactly one OwnedHandle.
        let job = unsafe {
            let raw = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if raw.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(raw as RawHandle)
        };
        set_limit_flags(&job, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)?;
        Ok(job)
    }

    fn set_limit_flags(job: &OwnedHandle, flags: u32) -> std::io::Result<()> {
        let mut info = ExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = flags;
        // SAFETY: `job` is a valid job handle; `info` is a properly laid out
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION that lives for the whole call.
        let ok = unsafe {
            SetInformationJobObject(
                job.as_raw_handle() as Handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&info as *const ExtendedLimitInformation).cast(),
                std::mem::size_of::<ExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    /// How many processes the job holds; 0 if Windows does not tell.
    fn active_processes(job: &OwnedHandle) -> u32 {
        let mut info = BasicAccountingInformation::default();
        // SAFETY: `job` is a valid job handle; `info` is a properly laid out
        // JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, and the last pointer may be null.
        let ok = unsafe {
            QueryInformationJobObject(
                job.as_raw_handle() as Handle,
                JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION_CLASS,
                (&mut info as *mut BasicAccountingInformation).cast(),
                std::mem::size_of::<BasicAccountingInformation>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return 0;
        }
        info.active_processes
    }

    fn join_and_resume(lifeline: &Lifeline, child: &Child) -> std::io::Result<()> {
        let job = lifeline.job.as_ref().expect("fresh lifeline holds its job");
        // SAFETY: both handles are valid and stay open for the call; the
        // process handle comes from `Child`, which is still unreaped.
        let ok = unsafe {
            AssignProcessToJobObject(
                job.as_raw_handle() as Handle,
                child.as_raw_handle() as Handle,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        resume_threads(child.id())
    }

    /// `std` closes the primary thread handle of a spawned child, so the
    /// suspended thread is found through a thread snapshot (documented
    /// Toolhelp API). A process created suspended has exactly one thread.
    fn resume_threads(process_id: u32) -> std::io::Result<()> {
        // SAFETY: plain call; the result is checked against INVALID_HANDLE_VALUE
        // and then owned by exactly one OwnedHandle.
        let snapshot = unsafe {
            let raw = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if raw == INVALID_HANDLE_VALUE {
                return Err(std::io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(raw as RawHandle)
        };
        let mut entry = ThreadEntry32 {
            dw_size: std::mem::size_of::<ThreadEntry32>() as u32,
            cnt_usage: 0,
            th32_thread_id: 0,
            th32_owner_process_id: 0,
            tp_base_pri: 0,
            tp_delta_pri: 0,
            dw_flags: 0,
        };
        let mut resumed = 0;
        // SAFETY: `snapshot` is a valid snapshot handle and `entry` a THREADENTRY32
        // with `dw_size` set, as Thread32First/Next require. A thread handle from
        // OpenThread is checked and owned by one OwnedHandle, which closes it.
        unsafe {
            let mut more = Thread32First(snapshot.as_raw_handle() as Handle, &mut entry);
            while more != 0 {
                if entry.th32_owner_process_id == process_id {
                    let raw = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32_thread_id);
                    if !raw.is_null() {
                        let thread = OwnedHandle::from_raw_handle(raw as RawHandle);
                        if ResumeThread(thread.as_raw_handle() as Handle) != u32::MAX {
                            resumed += 1;
                        }
                    }
                }
                more = Thread32Next(snapshot.as_raw_handle() as Handle, &mut entry);
            }
        }
        if resumed == 0 {
            return Err(std::io::Error::other("no suspended thread resumed"));
        }
        Ok(())
    }

    impl Lifeline {
        /// Closes the only job handle: the kernel ends every process in the job.
        pub(crate) fn cut(&mut self) {
            self.job.take();
        }

        /// [`Lifeline::cut`], then `reap` for the direct child, then a wait of
        /// at most `limit` until the job is empty. Closing the handle would end
        /// the processes too, but then nobody could ask whether they are gone.
        pub(crate) fn cut_and_wait(&mut self, limit: Duration, reap: impl FnOnce()) {
            if let Some(job) = &self.job {
                // SAFETY: `job` is a valid job handle.
                unsafe { TerminateJobObject(job.as_raw_handle() as Handle, 1) };
            }
            reap();
            if let Some(job) = &self.job {
                wait_until(limit, || active_processes(job) == 0);
            }
            self.cut();
        }

        /// Lets the processes still in the job live on without agentkit: a
        /// foreground command that ended regularly may leave a server behind.
        /// `false` if Windows refused: they then live only as long as agentkit.
        pub(crate) fn release(mut self) -> bool {
            let Some(job) = self.job.take() else {
                return true;
            };
            let released = set_limit_flags(&job, 0).is_ok();
            if !released {
                // Closing the handle would kill them now.
                std::mem::forget(job);
            }
            released
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::{
        run_kill_tool, wait_for_exit, wait_until, Child, Command, Lifeline, KILL_TOOL_LIMIT,
    };
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::Duration;

    /// Ignores the catchable signals a shell may send to its own process group
    /// (`kill 0`, job control), reads until EOF (agentkit closed its end or
    /// died), then kills its process group: the shell and everything it started.
    const GUARD_SCRIPT: &str =
        "trap '' HUP INT QUIT TERM USR1 USR2 ALRM PIPE; read -r _; kill -KILL 0";

    /// The guard starts first, as leader of a new process group, and the shell
    /// joins that group. So there is no moment in which the shell runs
    /// unguarded: if agentkit dies right after the guard started, the guard
    /// only kills itself.
    pub(super) fn spawn_tied(
        cmd: &mut Command,
        _windows_flags: u32,
    ) -> Result<(Child, Lifeline), String> {
        let mut lifeline = spawn_guard().map_err(|e| format!("process guard: {e}"))?;
        cmd.process_group(lifeline.guard.id() as i32);
        match cmd.spawn() {
            Ok(child) => Ok((child, lifeline)),
            Err(e) => {
                lifeline.cut();
                Err(e.to_string())
            }
        }
    }

    fn spawn_guard() -> std::io::Result<Lifeline> {
        // Both ends are close-on-exec: no other child inherits them. The
        // guard's end becomes its stdin; the copy here closes with `cmd`.
        let (ours, theirs) = UnixStream::pair()?;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", GUARD_SCRIPT])
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let guard = cmd.spawn()?;
        Ok(Lifeline {
            link: Some(ours),
            guard,
        })
    }

    /// Whether the process group still has a member. A dead one nobody reaped
    /// yet counts too.
    fn group_exists(id: u32) -> bool {
        extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        const ESRCH: i32 = 3;
        // SAFETY: plain call; signal 0 only asks and sends nothing.
        let found = unsafe { kill(-(id as i32), 0) } == 0;
        found || std::io::Error::last_os_error().raw_os_error() != Some(ESRCH)
    }

    impl Lifeline {
        /// [`Lifeline::cut`], then `reap` for the direct child, then a wait of
        /// at most `limit` until the group is empty. SIGKILL only asks for the
        /// end; until then a process keeps its ports.
        pub(crate) fn cut_and_wait(&mut self, limit: Duration, reap: impl FnOnce()) {
            // Once cut, the group id may belong to somebody else.
            let running = self.link.is_some();
            self.cut();
            reap();
            if running {
                wait_until(limit, || !group_exists(self.guard.id()));
            }
        }

        /// Closes agentkit's end, so the guard kills the group. The group also
        /// gets SIGKILL from here, in case the guard is already gone: until the
        /// guard is reaped below, its pid (= the group id) cannot be reused.
        /// Waits a bounded time for the guard, so it does not stay a zombie.
        pub(crate) fn cut(&mut self) {
            if self.link.take().is_none() {
                return;
            }
            let group = format!("-{}", self.guard.id());
            let _ = run_kill_tool(
                Command::new("kill").args(["-KILL", "--", &group]),
                KILL_TOOL_LIMIT,
            );
            wait_for_exit(&mut self.guard, Duration::from_secs(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A process that runs for a minute.
    fn long_running() -> Command {
        #[cfg(windows)]
        let (program, args) = ("ping", ["-n", "60", "127.0.0.1"].as_slice());
        #[cfg(unix)]
        let (program, args) = ("sleep", ["60"].as_slice());
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd
    }

    #[test]
    fn a_hanging_kill_tool_does_not_block() {
        let start = Instant::now();
        let err = run_kill_tool(&mut long_running(), Duration::from_millis(200)).unwrap_err();
        assert!(err.starts_with("no exit within"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    /// A child that is still there after the limit is an error, not a wait
    /// without end; one that is gone is reaped, also when asked again.
    #[test]
    fn reaping_a_killed_child_is_bounded() {
        let mut child = long_running().stdout(Stdio::null()).spawn().unwrap();
        let start = Instant::now();
        let err = wait_killed(&mut child).unwrap_err();
        assert!(err.starts_with("no exit within"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(20));
        child.kill().unwrap();
        assert_eq!(wait_killed(&mut child), Ok(()));
        assert_eq!(wait_killed(&mut child), Ok(()));
    }

    /// The parent of the worker is gone, so only the lifeline reaches it. The
    /// worker holds the output pipe: its end shows that the worker ended.
    #[test]
    fn shut_down_ends_a_worker_whose_parent_already_exited() {
        use std::io::Read;
        #[cfg(windows)]
        let (shell, args) = (
            "cmd",
            ["/d", "/c", "start /b ping -n 60 127.0.0.1"].as_slice(),
        );
        #[cfg(unix)]
        let (shell, args) = ("sh", ["-c", "sleep 60 &"].as_slice());
        let mut cmd = Command::new(shell);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped());
        let (mut child, mut lifeline) = spawn_tied(&mut cmd).unwrap();
        let mut output = child.stdout.take().unwrap();
        assert!(wait_for_exit(&mut child, Duration::from_secs(20)).is_some());
        let start = Instant::now();
        let gone = Duration::from_secs(20);
        shut_down(&mut child, Some(&mut lifeline), Duration::ZERO, gone);
        output.read_to_end(&mut Vec::new()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(20), "worker survived");
    }
}
