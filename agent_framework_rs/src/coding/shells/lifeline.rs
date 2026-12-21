//! Ties the process tree of a background shell to a [`Lifeline`] value and to
//! the agentkit process itself.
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
//! - **Unix:** a tiny guard (`/bin/sh`) joins the shell's process group and
//!   blocks reading one end of a socket pair; agentkit holds the other end.
//!   When that end closes, explicitly or by the kernel on any process exit, the
//!   read returns and the guard kills its own process group. Unlike
//!   `PR_SET_PDEATHSIG` this does not depend on the spawning thread staying
//!   alive, and it reaches grandchildren too. While the guard lives, the group
//!   id cannot be reused. A descendant that leaves the group (`setsid`) is not
//!   covered.

use super::{kill_tree, spawn_piped};
use std::process::{Child, Command};

/// Keeps the process tree of one background shell alive. Dropping it, or
/// calling [`Lifeline::cut`], ends every process of the tree that still runs,
/// including grandchildren whose parent already exited.
pub(super) struct Lifeline {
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

/// Spawns `cmd` like [`spawn_piped`] and ties its whole process tree to the
/// returned [`Lifeline`]. If the tie cannot be made, the child is killed and
/// the error is returned: no background shell runs without a lifeline.
pub(super) fn spawn_tied(cmd: &mut Command) -> Result<(Child, Lifeline), String> {
    imp::spawn_tied(cmd)
}

#[cfg(windows)]
mod imp {
    use super::{kill_tree, spawn_piped, Child, Command, Lifeline};
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::os::windows::process::CommandExt;

    type Handle = *mut c_void;

    const CREATE_SUSPENDED: u32 = 0x0000_0004;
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
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry32) -> i32;
        fn OpenThread(access: u32, inherit: i32, thread_id: u32) -> Handle;
        fn ResumeThread(thread: Handle) -> u32;
    }

    pub(super) fn spawn_tied(cmd: &mut Command) -> Result<(Child, Lifeline), String> {
        let job = kill_on_close_job().map_err(|e| format!("background shell job object: {e}"))?;
        // Suspended, so the shell cannot start a process before it is in the job.
        cmd.creation_flags(CREATE_SUSPENDED);
        let mut child = spawn_piped(cmd)?;
        let lifeline = Lifeline { job: Some(job) };
        if let Err(e) = join_and_resume(&lifeline, &child) {
            // Closing the job kills the child if it joined; kill it in any case.
            drop(lifeline);
            kill_tree(&mut child);
            return Err(format!("background shell job object: {e}"));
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
        let mut info = ExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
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
        Ok(job)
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
        pub(in crate::coding::shells) fn cut(&mut self) {
            self.job.take();
        }
    }
}

#[cfg(unix)]
mod imp {
    use super::{kill_tree, spawn_piped, Child, Command, Lifeline};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    /// Reads until EOF (agentkit closed its end or died), then kills the
    /// guard's own process group: the shell and everything it started.
    const GUARD_SCRIPT: &str = "read -r _; kill -KILL 0";

    pub(super) fn spawn_tied(cmd: &mut Command) -> Result<(Child, Lifeline), String> {
        let mut child = spawn_piped(cmd)?;
        match spawn_guard(&child) {
            Ok((link, guard)) => Ok((
                child,
                Lifeline {
                    link: Some(link),
                    guard,
                },
            )),
            Err(e) => {
                kill_tree(&mut child);
                Err(format!("background shell guard: {e}"))
            }
        }
    }

    fn spawn_guard(child: &Child) -> std::io::Result<(UnixStream, Child)> {
        // Both ends are close-on-exec: no other child inherits them. The
        // guard's end becomes its stdin; the copy here closes with `cmd`.
        let (ours, theirs) = UnixStream::pair()?;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", GUARD_SCRIPT])
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // `spawn_piped` made the shell a group leader; the unreaped shell
            // keeps the group alive until the guard has joined it.
            .process_group(child.id() as i32);
        let guard = cmd.spawn()?;
        Ok((ours, guard))
    }

    impl Lifeline {
        /// Closes agentkit's end: the guard wakes up and kills the group. Waits
        /// a bounded time for the guard, so it does not stay a zombie.
        pub(in crate::coding::shells) fn cut(&mut self) {
            if self.link.take().is_none() {
                return;
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                match self.guard.try_wait() {
                    Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                    _ => return,
                }
            }
        }
    }
}
