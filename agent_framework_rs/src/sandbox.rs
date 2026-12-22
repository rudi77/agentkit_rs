//! Opt-in write sandbox for the shell commands the model starts (`run_shell`
//! and the background shells): `--sandbox` or `AGENTKIT_SANDBOX=1`, Linux
//! only, enforced with Landlock (#87). The verification commands of
//! `agentkit work` get the same limit through [`restrict_command`], and so do
//! the git children of the read-only tools.
//!
//! The child may write only beneath the workspace, the directories added with
//! `--add-dir`/`/add-dir`, a private temporary directory (its `TMPDIR`) and to
//! `/dev/null`. Every other path stays readable but not writable. Reading is
//! not restricted, and Landlock ABI 3 does not cover changing the mode, owner,
//! timestamps or extended attributes of a file the user owns.
//!
//! The network is open unless `--sandbox-no-tcp` or `AGENTKIT_SANDBOX_NO_TCP=1`
//! asks for more (#312): then the child can neither bind nor connect a TCP
//! socket, on any address. That is all Landlock ABI 4 covers: UDP
//! stays open, so ordinary DNS lookups work (DNS over TCP does not), and so do
//! Unix sockets, other protocols and `listen` without a `bind` (the kernel
//! picks a free port). It is no full network block.
//! This switch implies the write sandbox. agentkit's own connections (model,
//! MCP over HTTP, `web_fetch`) are not made by the child and keep working.
//!
//! Each writable root is opened ONCE, without following a symbolic link in any
//! component of its path (`openat2` with `RESOLVE_NO_SYMLINKS`; a path with a
//! link in it is refused, not resolved), when it becomes known (the workspace when the tool set is
//! built, an added directory when it is added, the private temp directory when
//! it is created), and every later rule set reuses that handle. Reopening the
//! path for each command would let a shell that may write next to a root swap
//! the root for a link to somewhere else before the next command.
//!
//! The restriction is applied in the forked child before `exec`, so the agentkit
//! process itself stays unrestricted, and Landlock hands it on to everything the
//! shell starts. Approval (`ApproveFn`) is unchanged: the sandbox limits what an
//! approved command can do, it does not replace the question.
//!
//! Requested but not enforceable (another OS, a build without the feature
//! `sandbox`, a kernel without Landlock ABI 3, or ABI 4 for the TCP block) is an
//! error, never a silent run without the sandbox: [`check`] fails the start, and
//! [`Roots::restrict`] fails the single command for every path that skipped the
//! start check.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// The environment switch. The `--sandbox` flag sets it, like `--hooks` sets
/// `AGENTKIT_HOOKS`: every build path of the coding tools (CLI, TUI, swarm
/// members, work items) reads the same switch without a new config field.
pub const SANDBOX_ENV: &str = "AGENTKIT_SANDBOX";

/// The environment switch of `--sandbox-no-tcp`: sandboxed commands can
/// neither bind nor connect TCP sockets. Alone it also requests the sandbox.
pub const NO_TCP_ENV: &str = "AGENTKIT_SANDBOX_NO_TCP";

/// Is the sandbox requested (`AGENTKIT_SANDBOX=1` or `true`)? The TCP block is
/// a part of the sandbox, so its switch requests the sandbox too, whatever
/// `AGENTKIT_SANDBOX` says.
pub fn requested() -> bool {
    requested_if(std::env::var(SANDBOX_ENV).ok().as_deref()) || no_tcp_requested()
}

/// Is the TCP block requested (`AGENTKIT_SANDBOX_NO_TCP=1` or `true`)?
pub fn no_tcp_requested() -> bool {
    requested_if(std::env::var(NO_TCP_ENV).ok().as_deref())
}

/// The decision for one switch with the value passed in, so it is testable
/// without `set_var` (the environment is process-global).
fn requested_if(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
}

/// Would `name=value` set one of the sandbox switches to off? A project's
/// `.env` must not do that: it is read before the user's `config.json` and
/// would win over a sandbox requested there. Asking for one is fine.
pub(crate) fn switches_off(name: &str, value: &str) -> bool {
    [SANDBOX_ENV, NO_TCP_ENV]
        .iter()
        .any(|switch| name.eq_ignore_ascii_case(switch))
        && !requested_if(Some(value))
}

/// Can this build enforce the sandbox on this system? `Err` carries the
/// message for the human. On Linux it really restricts a short-lived thread
/// (Landlock binds only the calling thread), so the agentkit process stays
/// unrestricted, and it creates the private temp directory.
pub fn check() -> Result<(), String> {
    imp::check()
}

/// Sandboxes a command agentkit starts outside the coding tools (the
/// verification commands of `agentkit work`) the same way as a shell: its child
/// may write only beneath `writable`, the private temp directory (set as its
/// `TMPDIR`) and `/dev/null`. `writable` is opened now, for this one command,
/// and refused if any component of it is a symbolic link: another process may
/// have swapped an ancestor for a link since the path was last checked.
/// The caller decides with [`requested`]; this function always restricts.
/// `Err` means the command must not run.
pub fn restrict_command(cmd: &mut Command, writable: &Path) -> Result<(), String> {
    let root = imp::open_root(writable)?;
    imp::restrict(cmd, &[&root])
}

/// The writable roots of one tool set and their handles. Shared by all clones
/// of a `CodingTools`, like its added directories.
#[derive(Default)]
pub(crate) struct Roots {
    opened: Mutex<Vec<(PathBuf, imp::Root)>>,
}

impl Roots {
    /// Opens `dir` now if the sandbox is requested. A directory that cannot be
    /// opened is left out: there is nothing in it to allow.
    pub(crate) fn open(&self, dir: &Path) {
        if requested() {
            self.handle_for(&mut self.opened.lock().unwrap(), dir);
        }
    }

    /// Lets the child of `cmd` write only beneath `writable` (each through the
    /// handle opened for it), the private temp directory and `/dev/null`.
    /// `Err` means the command must not run.
    pub(crate) fn restrict(&self, cmd: &mut Command, writable: &[PathBuf]) -> Result<(), String> {
        let mut opened = self.opened.lock().unwrap();
        // A root not opened yet (the switch was set after the tool set was
        // built) is opened at its first use and kept from then on.
        for dir in writable {
            self.handle_for(&mut opened, dir);
        }
        let roots: Vec<&imp::Root> = opened
            .iter()
            .filter(|(path, _)| writable.contains(path))
            .map(|(_, root)| root)
            .collect();
        imp::restrict(cmd, &roots)
    }

    fn handle_for(&self, opened: &mut Vec<(PathBuf, imp::Root)>, dir: &Path) {
        if opened.iter().any(|(path, _)| path == dir) {
            return;
        }
        if let Ok(root) = imp::open_root(dir) {
            opened.push((dir.to_path_buf(), root));
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "sandbox")))]
mod imp {
    use std::path::Path;
    use std::process::Command;

    /// Never exists: without Landlock no root can be opened.
    pub(super) enum Root {}

    pub(super) fn check() -> Result<(), String> {
        Err(unavailable())
    }

    pub(super) fn open_root(_dir: &Path) -> Result<Root, String> {
        Err(unavailable())
    }

    pub(super) fn restrict(_cmd: &mut Command, _roots: &[&Root]) -> Result<(), String> {
        Err(unavailable())
    }

    /// Every way to request the sandbox, and how to take the request back.
    const SWITCHES: &str = "--sandbox, --sandbox-no-tcp, AGENTKIT_SANDBOX=1, \
                            AGENTKIT_SANDBOX_NO_TCP=1";
    const SWITCH_OFF: &str = "leave out the option and unset the variable (in the \
                              environment, a .env or config.json)";

    fn unavailable() -> String {
        if cfg!(target_os = "linux") {
            format!(
                "The shell sandbox ({SWITCHES}) needs an agentkit built with the `sandbox` \
                 feature; this build lacks it. Use a release build, or {SWITCH_OFF}."
            )
        } else {
            format!(
                "The shell sandbox ({SWITCHES}) is only available on Linux (Landlock); this \
                 system is {}. To run without it, {SWITCH_OFF}.",
                std::env::consts::OS
            )
        }
    }
}

#[cfg(all(target_os = "linux", feature = "sandbox"))]
mod imp {
    use landlock::{
        AccessFs, AccessNet, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr,
        RulesetCreated, RulesetCreatedAttr, RulesetStatus, ABI,
    };
    use std::ffi::{CString, OsString};
    use std::io;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    /// ABI 3 (Linux 6.2) is the first one that also handles truncation. Below
    /// it a child could still cut any file outside the workspace to zero bytes,
    /// so an older kernel counts as "not enforceable", not as "partly".
    const MIN_ABI: ABI = ABI::V3;

    /// Handle of a writable directory (`O_PATH`, opened once).
    pub(super) struct Root(OwnedFd);

    pub(super) fn open_root(dir: &Path) -> Result<Root, String> {
        open_no_symlinks(dir, libc::O_DIRECTORY).map(Root)
    }

    /// `O_PATH` through `openat2` with `RESOLVE_NO_SYMLINKS` (Linux 5.6, below
    /// the 6.2 Landlock ABI 3 needs): a symbolic link in ANY component of
    /// `path` fails the open (`ELOOP`) instead of being followed, so an
    /// ancestor swapped for a link cannot move the root elsewhere.
    fn open_no_symlinks(path: &Path, extra: libc::c_int) -> Result<OwnedFd, String> {
        let error = |e: io::Error| format!("shell sandbox: cannot open {}: {e}", path.display());
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|e| error(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        // SAFETY: `open_how` is plain integers; all zero is a valid value.
        let mut how: libc::open_how = unsafe { std::mem::zeroed() };
        how.flags = (libc::O_PATH | libc::O_CLOEXEC | extra) as u64;
        how.resolve = libc::RESOLVE_NO_SYMLINKS;
        // SAFETY: `c_path` is NUL-terminated, `how` is a valid `open_how` of the
        // size passed, and these flags take no mode.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                c_path.as_ptr(),
                &how as *const libc::open_how,
                std::mem::size_of::<libc::open_how>(),
            )
        };
        if fd < 0 {
            return Err(error(io::Error::last_os_error()));
        }
        let fd = libc::c_int::try_from(fd)
            .map_err(|e| error(io::Error::new(io::ErrorKind::InvalidData, e)))?;
        // SAFETY: `fd` is valid, newly opened and owned by nobody else.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// The roots every sandboxed shell of this process shares.
    struct Fixed {
        tmp: PathBuf,
        tmp_root: OwnedFd,
        dev_null: OwnedFd,
    }

    static FIXED: OnceLock<Result<Fixed, String>> = OnceLock::new();

    fn fixed() -> Result<&'static Fixed, String> {
        FIXED
            .get_or_init(|| {
                let tmp = private_tmp()?;
                Ok(Fixed {
                    tmp_root: open_no_symlinks(&tmp, libc::O_DIRECTORY)?,
                    tmp,
                    // Writing to /dev/null is how shells discard output; it
                    // stores nothing.
                    dev_null: open_no_symlinks(Path::new("/dev/null"), 0)?,
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// `mkdtemp`: a fresh, unpredictable name with mode 0700; an existing
    /// path, perhaps a link planted in the shared temp directory, is never
    /// taken over. The base is resolved first (once, before any sandboxed
    /// command ran), because the root is opened without following links.
    fn private_tmp() -> Result<PathBuf, String> {
        let base = std::env::temp_dir();
        let base = std::fs::canonicalize(&base).unwrap_or(base);
        let mut template = base
            .join("agentkit-sandbox-XXXXXX")
            .into_os_string()
            .into_vec();
        template.push(0);
        // SAFETY: `template` is a writable, NUL-terminated buffer ending in
        // "XXXXXX"; mkdtemp replaces those six bytes in place.
        let made = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        if made.is_null() {
            return Err(format!(
                "shell sandbox: no private temp directory in {}: {}",
                base.display(),
                io::Error::last_os_error()
            ));
        }
        template.pop();
        let tmp = PathBuf::from(OsString::from_vec(template));
        if CREATED_TMP.set(tmp.clone()).is_ok() {
            // SAFETY: `remove_private_tmp` is an `extern "C" fn()` that only
            // reads `CREATED_TMP`, which is set from here on.
            unsafe { libc::atexit(remove_private_tmp) };
        }
        Ok(tmp)
    }

    /// The private temp directory once `mkdtemp` made it, for the removal at
    /// exit — also when opening it failed afterwards.
    static CREATED_TMP: OnceLock<PathBuf> = OnceLock::new();

    /// Runs at process exit (`atexit`, so also after `process::exit`). A
    /// crash or `kill -9` leaves the directory behind.
    extern "C" fn remove_private_tmp() {
        if let Some(tmp) = CREATED_TMP.get() {
            let _ = std::fs::remove_dir_all(tmp);
        }
    }

    fn unenforceable(reason: impl std::fmt::Display) -> String {
        format!(
            "The shell sandbox (--sandbox, AGENTKIT_SANDBOX=1) cannot be enforced on this \
             system: {reason}. It needs Linux 6.2 or newer with Landlock enabled (Landlock \
             ABI 3)."
        )
    }

    pub(super) fn no_tcp_unenforceable(reason: impl std::fmt::Display) -> String {
        format!(
            "TCP cannot be blocked for shell commands (--sandbox-no-tcp, \
             AGENTKIT_SANDBOX_NO_TCP=1) on this system: {reason}. It needs Linux 6.7 or \
             newer with Landlock enabled (Landlock ABI 4). --sandbox alone needs Linux 6.2 \
             and leaves the network open."
        )
    }

    /// A ruleset that denies every write access of [`MIN_ABI`] and, if
    /// requested, TCP bind and connect: handled here, and no rule ever allows
    /// a port. Hard requirement: a kernel that cannot handle all of them is an
    /// error here instead of a weaker sandbox.
    fn ruleset() -> Result<RulesetCreated, String> {
        let mut rules = Ruleset::default().set_compatibility(CompatLevel::HardRequirement);
        if crate::sandbox::no_tcp_requested() {
            // First, so that a kernel without any Landlock names this need too.
            rules = rules
                .handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp)
                .map_err(no_tcp_unenforceable)?;
        }
        rules
            .handle_access(AccessFs::from_write(MIN_ABI))
            .and_then(Ruleset::create)
            .map_err(unenforceable)
    }

    pub(super) fn check() -> Result<(), String> {
        fixed()?;
        std::thread::spawn(|| {
            let status = ruleset()?.restrict_self().map_err(unenforceable)?;
            if status.ruleset == RulesetStatus::FullyEnforced {
                Ok(())
            } else {
                Err(unenforceable("the ruleset is only partly enforced"))
            }
        })
        .join()
        .map_err(|_| "shell sandbox: the start check panicked".to_string())?
    }

    /// The rules for `roots` plus the private temp directory and /dev/null.
    pub(super) fn rules(roots: &[&Root]) -> Result<RulesetCreated, String> {
        let fixed = fixed()?;
        let dirs = AccessFs::from_write(MIN_ABI);
        let rule_error = |e: landlock::RulesetError| format!("shell sandbox: no write rule: {e}");
        let mut rules = ruleset()?;
        for fd in roots.iter().map(|r| &r.0).chain([&fixed.tmp_root]) {
            rules = rules
                .add_rule(PathBeneath::new(fd.as_fd(), dirs))
                .map_err(rule_error)?;
        }
        rules
            .add_rule(PathBeneath::new(
                fixed.dev_null.as_fd(),
                dirs & AccessFs::from_file(MIN_ABI),
            ))
            .map_err(rule_error)
    }

    pub(super) fn restrict(cmd: &mut Command, roots: &[&Root]) -> Result<(), String> {
        let mut rules = Some(rules(roots)?);
        cmd.env("TMPDIR", &fixed()?.tmp);
        // SAFETY: the closure runs in the forked child before exec. It does not
        // allocate or take locks: `restrict_self` only calls `prctl` and
        // `landlock_restrict_self` on the ruleset fd opened above in the parent,
        // and the errors are built from an `ErrorKind` without a message.
        unsafe {
            cmd.pre_exec(move || {
                let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
                let status = rules
                    .take()
                    .ok_or_else(denied)?
                    .restrict_self()
                    .map_err(|_| denied())?;
                if status.ruleset == RulesetStatus::FullyEnforced {
                    Ok(())
                } else {
                    Err(denied())
                }
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn private_tmp_path() -> PathBuf {
        fixed().unwrap().tmp.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Marks the child process of a test that needs the switches set. Not a
    /// switch itself: the caller of the tests may have those set already.
    const CHILD_ENV: &str = "AGENTKIT_TEST_SANDBOX_CHILD";

    #[test]
    fn only_one_or_true_requests_the_sandbox() {
        for on in ["1", "true", " TRUE ", "True"] {
            assert!(requested_if(Some(on)), "{on:?}");
        }
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("yes"),
            Some("2"),
        ] {
            assert!(!requested_if(off), "{off:?}");
        }
    }

    /// `AGENTKIT_SANDBOX_NO_TCP=1` alone requests the whole sandbox. Where it
    /// cannot be enforced no command runs, and on Linux a kernel without
    /// Landlock ABI 4 never counts as enforcing it. (The other direction is
    /// not certain: a container may refuse Landlock on a newer kernel.)
    #[test]
    fn the_no_tcp_switch_alone_is_enforced_or_refused() {
        // The switch is process-global: run this test alone in a child.
        if std::env::var_os(CHILD_ENV).is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sandbox::tests::the_no_tcp_switch_alone_is_enforced_or_refused",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .env(NO_TCP_ENV, "1")
                .env_remove(SANDBOX_ENV)
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert!(requested());
        let checked = check();
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        if linux::landlock_abi() < 4 {
            assert!(checked.is_err());
        }
        let ws =
            std::env::temp_dir().join(format!("agentkit_sandbox_no_tcp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let tools = crate::CodingTools::new(ws.to_str().unwrap(), false);
        let ran = tools.run_shell("echo ok > inside.txt");
        match checked {
            Err(e) => {
                assert!(e.contains("--sandbox"), "{e}");
                assert_eq!(ran.unwrap_err(), e);
                assert!(!ws.join("inside.txt").exists());
            }
            Ok(()) => {
                assert!(ran.unwrap().starts_with("exit=0"));
                assert!(ws.join("inside.txt").exists());
            }
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// The refusal names every switch, so its advice also helps someone who
    /// only has a variable set.
    #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
    #[test]
    fn the_unavailable_error_names_every_switch() {
        let e = check().unwrap_err();
        for part in [
            "--sandbox,",
            "--sandbox-no-tcp",
            "AGENTKIT_SANDBOX=1",
            "AGENTKIT_SANDBOX_NO_TCP=1",
            "unset the variable",
        ] {
            assert!(e.contains(part), "{e}");
        }
    }

    /// Without Landlock the sandbox is never silently skipped: the start check
    /// and every single command fail with a message that names the reason.
    #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
    #[test]
    fn unavailable_sandbox_is_an_error() {
        let e = check().unwrap_err();
        assert!(e.contains("--sandbox"), "{e}");
        if cfg!(target_os = "linux") {
            assert!(e.contains("`sandbox` feature"), "{e}");
        } else {
            assert!(e.contains("only available on Linux"), "{e}");
        }
        let mut cmd = Command::new("true");
        let roots = Roots::default();
        assert_eq!(roots.restrict(&mut cmd, &[]).unwrap_err(), e);
    }

    /// `restrict_command` (used for `agentkit work` verification commands)
    /// fails the same way where the sandbox cannot be enforced.
    #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
    #[test]
    fn restrict_command_without_landlock_is_the_same_error() {
        let e = check().unwrap_err();
        let mut cmd = Command::new("true");
        let ws = std::env::temp_dir();
        assert_eq!(restrict_command(&mut cmd, &ws).unwrap_err(), e);
    }

    /// End to end through `CodingTools` with the switch set. Where the sandbox
    /// cannot be enforced the command fails and does not run; where it can, it
    /// writes in the workspace and the added directories only, for `run_shell`
    /// and for background shells, and swapping the private temp directory for
    /// a link does not move the writable area.
    #[test]
    fn coding_tools_with_the_switch_are_sandboxed_or_refused() {
        // The switch is process-global: run this test alone in a child.
        if !requested() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sandbox::tests::coding_tools_with_the_switch_are_sandboxed_or_refused",
                    "--nocapture",
                ])
                .env(SANDBOX_ENV, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let base =
            std::env::temp_dir().join(format!("agentkit_sandbox_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (ws, outside) = (base.join("ws"), base.join("outside"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let tools = crate::CodingTools::new(ws.to_str().unwrap(), false);
        let inside = "echo ok > inside.txt";
        match check() {
            Err(e) => {
                assert_eq!(tools.run_shell(inside).unwrap_err(), e);
                assert!(!ws.join("inside.txt").exists());
            }
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            Ok(()) => linux::coding_tools_end_to_end(tools, &ws, &outside),
            #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
            Ok(()) => unreachable!("the sandbox is never available here"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The `git_*` tools run without approval; with the switch set they are
    /// limited like a shell, or refused like one.
    #[test]
    fn git_tools_with_the_switch_are_sandboxed_or_refused() {
        if !requested() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sandbox::tests::git_tools_with_the_switch_are_sandboxed_or_refused",
                ])
                .env(SANDBOX_ENV, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let ws = std::env::temp_dir().join(format!("agentkit_sandbox_git_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let init = crate::git_command()
            .arg("-C")
            .arg(&ws)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap();
        assert!(init.success());
        let tools = crate::CodingTools::new(ws.to_str().unwrap(), false);
        match check() {
            Err(e) => assert_eq!(tools.git_status("").unwrap_err(), e),
            Ok(()) => {
                assert!(tools.git_status("").unwrap().contains("main"));
                // The very child the tools use cannot write outside.
                let outside = ws.with_extension("outside");
                let _ = std::fs::remove_dir_all(&outside);
                let mut git = tools.git_child(&ws).unwrap();
                let done = git.args(["init", "-q"]).arg(&outside).output().unwrap();
                assert!(!done.status.success(), "{done:?}");
                assert!(!outside.exists());
            }
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    mod linux {
        use super::super::*;
        use super::CHILD_ENV;
        use crate::tools::ToolRegistry;
        use serde_json::json;
        use std::path::{Path, PathBuf};
        use std::time::{Duration, Instant};

        fn dir(name: &str) -> PathBuf {
            let d = std::env::temp_dir()
                .join(format!("agentkit_sandbox_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            d.canonicalize().unwrap()
        }

        /// `false` (with a note on stderr) when the kernel cannot enforce the
        /// sandbox: the test then has nothing to check on this machine.
        fn landlock_available() -> bool {
            match check() {
                Ok(()) => true,
                Err(e) => {
                    eprintln!("skipping: Landlock is not available here: {e}");
                    false
                }
            }
        }

        /// Runs `script` in a bash sandboxed through `roots` with `writable`
        /// as the only writable directory; returns whether it exited with 0.
        fn sandboxed_with(roots: &Roots, writable: &Path, script: &str) -> bool {
            let mut cmd = crate::coding::shell_command(script);
            cmd.current_dir(writable);
            roots.restrict(&mut cmd, &[writable.to_path_buf()]).unwrap();
            cmd.status().unwrap().success()
        }

        fn sandboxed(writable: &Path, script: &str) -> bool {
            sandboxed_with(&Roots::default(), writable, script)
        }

        fn exit_ok(result: &str) -> bool {
            result.starts_with("exit=0")
        }

        /// The Landlock ABI of the running kernel, asked without the
        /// `landlock` crate; negative without Landlock.
        pub(super) fn landlock_abi() -> libc::c_long {
            const CREATE_RULESET_VERSION: libc::c_uint = 1;
            // SAFETY: with this flag the call takes a null pointer and size 0,
            // creates nothing and returns the ABI version.
            unsafe {
                libc::syscall(
                    libc::SYS_landlock_create_ruleset,
                    std::ptr::null::<libc::c_void>(),
                    0usize,
                    CREATE_RULESET_VERSION,
                )
            }
        }

        #[test]
        fn the_no_tcp_error_names_the_flag_and_the_kernel() {
            let e = super::super::imp::no_tcp_unenforceable("reason");
            for part in ["--sandbox-no-tcp", "reason", "Linux 6.7", "ABI 4"] {
                assert!(e.contains(part), "{e}");
            }
        }

        const PROBE_ENV: &str = "AGENTKIT_TEST_TCP_PROBE";

        /// Not a test of its own: the program that
        /// `tcp_is_blocked_only_with_the_no_tcp_switch` runs as a sandboxed
        /// command. It connects to the given address and binds a free port.
        #[test]
        fn tcp_probe() {
            let Ok(address) = std::env::var(PROBE_ENV) else {
                return;
            };
            let connect = std::net::TcpStream::connect(address);
            let bind = std::net::TcpListener::bind("127.0.0.1:0");
            println!(
                "connect={:?} bind={:?};",
                connect.map(drop).map_err(|e| e.kind()),
                bind.map(drop).map_err(|e| e.kind())
            );
        }

        /// Every way to start a sandboxed command (`run_shell`, a background
        /// shell, `restrict_command`): TCP works with `--sandbox` alone and is
        /// denied with the TCP block, while agentkit itself stays unrestricted.
        #[test]
        fn tcp_is_blocked_only_with_the_no_tcp_switch() {
            if std::env::var_os(CHILD_ENV).is_none() {
                for no_tcp in ["0", "1"] {
                    let status = Command::new(std::env::current_exe().unwrap())
                        .args([
                            "--exact",
                            "sandbox::tests::linux::tcp_is_blocked_only_with_the_no_tcp_switch",
                            "--nocapture",
                        ])
                        .env(CHILD_ENV, "1")
                        .env(SANDBOX_ENV, "1")
                        .env(NO_TCP_ENV, no_tcp)
                        .status()
                        .unwrap();
                    assert!(status.success(), "{NO_TCP_ENV}={no_tcp}");
                }
                return;
            }
            if !landlock_available() {
                return;
            }
            let expected = if no_tcp_requested() {
                "connect=Err(PermissionDenied) bind=Err(PermissionDenied);"
            } else {
                "connect=Ok(()) bind=Ok(());"
            };
            let ws = dir("ws_tcp");
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let exe = std::env::current_exe().unwrap();
            let args = ["--exact", "sandbox::tests::linux::tcp_probe", "--nocapture"];

            let mut cmd = Command::new(&exe);
            cmd.args(args).env(PROBE_ENV, &address).current_dir(&ws);
            restrict_command(&mut cmd, &ws).unwrap();
            let out = cmd.output().unwrap();
            let out = String::from_utf8_lossy(&out.stdout);
            assert!(out.contains(expected), "restrict_command: {out}");

            let tools = crate::CodingTools::new(ws.to_str().unwrap(), false);
            let script = format!(
                "{PROBE_ENV}={address} '{}' {}",
                exe.display(),
                args.join(" ")
            );
            let out = tools.run_shell(&script).unwrap();
            assert!(out.contains(expected), "run_shell: {out}");

            let mut registry = ToolRegistry::new();
            tools
                .with_background_shells(true)
                .register(&mut registry, None);
            registry
                .call("shell_start", json!({ "command": script }))
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            // Each call returns only the output since the last one.
            let mut out = String::new();
            while !out.contains("exited") {
                assert!(Instant::now() < deadline, "background shell: {out}");
                std::thread::sleep(Duration::from_millis(50));
                out += &registry
                    .call("shell_output", json!({"id": "shell-1"}))
                    .unwrap();
            }
            assert!(out.contains(expected), "background shell: {out}");

            // Neither the start check nor the children restricted this process.
            std::net::TcpStream::connect(&address).unwrap();
        }

        /// The Linux half of `coding_tools_with_the_switch_are_sandboxed_or_refused`.
        pub(super) fn coding_tools_end_to_end(
            tools: crate::CodingTools,
            ws: &Path,
            outside: &Path,
        ) {
            assert!(exit_ok(&tools.run_shell("echo ok > inside.txt").unwrap()));
            assert!(ws.join("inside.txt").exists());
            let target = outside.join("escape.txt");
            let escape = format!("echo no > '{}'", target.display());
            assert!(!exit_ok(&tools.run_shell(&escape).unwrap()));
            assert!(!target.exists());

            // A background shell is sandboxed the same way.
            let mut registry = ToolRegistry::new();
            tools
                .clone()
                .with_background_shells(true)
                .register(&mut registry, None);
            let bg = outside.join("background.txt");
            registry
                .call(
                    "shell_start",
                    json!({"command": format!("echo no > '{}'", bg.display())}),
                )
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let out = registry
                    .call("shell_output", json!({"id": "shell-1"}))
                    .unwrap();
                if out.contains("exited") {
                    assert!(!out.contains("exit=0"), "{out}");
                    break;
                }
                assert!(Instant::now() < deadline, "background shell did not end");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!bg.exists());

            // Swapping the private temp directory for a link to an outside
            // directory does not move the writable area: the rule holds the
            // handle opened at creation, not the path. Safe here only because
            // this process runs this one test.
            let tmp = super::super::imp::private_tmp_path();
            let moved = tmp.with_extension("moved");
            std::fs::rename(&tmp, &moved).unwrap();
            std::os::unix::fs::symlink(outside, &tmp).unwrap();
            let swapped = tools.run_shell("echo no > \"$TMPDIR/swapped.txt\"");
            std::fs::remove_file(&tmp).unwrap();
            std::fs::rename(&moved, &tmp).unwrap();
            assert!(!exit_ok(&swapped.unwrap()));
            assert!(!outside.join("swapped.txt").exists());

            // A directory added with `--add-dir` is writable.
            tools.add_dir(outside.to_str().unwrap()).unwrap();
            assert!(exit_ok(&tools.run_shell(&escape).unwrap()));
            assert!(target.exists());
        }

        #[test]
        fn writes_inside_the_workspace_and_nowhere_else() {
            if !landlock_available() {
                return;
            }
            let ws = dir("ws");
            let outside = dir("outside");
            assert!(sandboxed(&ws, "echo ok > inside.txt"));
            assert_eq!(
                std::fs::read_to_string(ws.join("inside.txt")).unwrap(),
                "ok\n"
            );

            let target = outside.join("escape.txt");
            let script = format!("echo no > '{}'", target.display());
            assert!(!sandboxed(&ws, &script));
            assert!(!target.exists());
            // A grandchild inherits the restriction.
            let script = format!("sh -c \"echo no > '{}'\"", target.display());
            assert!(!sandboxed(&ws, &script));
            assert!(!target.exists());
            // Reading outside stays allowed.
            std::fs::write(outside.join("read.txt"), "x").unwrap();
            let script = format!("cat '{}'", outside.join("read.txt").display());
            assert!(sandboxed(&ws, &script));
        }

        /// A root swapped for a link after it was opened: the next command
        /// still writes only into the directory that was opened.
        #[test]
        fn a_root_swapped_for_a_link_keeps_its_handle() {
            if !landlock_available() {
                return;
            }
            let parent = dir("swap_parent");
            let outside = dir("swap_outside");
            let ws = parent.join("ws");
            std::fs::create_dir(&ws).unwrap();
            let roots = Roots::default();
            assert!(sandboxed_with(&roots, &ws, "true"));
            std::fs::rename(&ws, parent.join("ws.old")).unwrap();
            std::os::unix::fs::symlink(&outside, &ws).unwrap();
            let target = outside.join("escape.txt");
            let script = format!("echo no > '{}'", target.display());
            assert!(!sandboxed_with(&roots, &ws, &script));
            assert!(!target.exists());
        }

        #[test]
        fn existing_files_outside_cannot_be_changed_or_removed() {
            if !landlock_available() {
                return;
            }
            let ws = dir("ws_existing");
            let outside = dir("outside_existing");
            let file = outside.join("keep.txt");
            std::fs::write(&file, "keep").unwrap();
            let f = file.display();
            assert!(!sandboxed(&ws, &format!("echo x >> '{f}'")));
            assert!(!sandboxed(&ws, &format!("rm -f '{f}'")));
            assert!(!sandboxed(
                &ws,
                &format!("mv '{f}' '{}'", ws.join("moved").display())
            ));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
        }

        /// truncate(2) by path needs only the Truncate right of ABI 3, not
        /// WriteFile: this fails only if the ruleset really handles it.
        #[test]
        fn path_based_truncate_outside_is_denied() {
            if !landlock_available() {
                return;
            }
            let ws = dir("ws_truncate");
            let outside = dir("outside_truncate");
            let file = outside.join("keep.txt");
            std::fs::write(&file, "keep").unwrap();
            let c_path = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
            let errno = std::thread::spawn(move || {
                let root = super::super::imp::open_root(&ws).unwrap();
                super::super::imp::rules(&[&root])
                    .unwrap()
                    .restrict_self()
                    .unwrap();
                // SAFETY: `c_path` is a NUL-terminated path.
                let rc = unsafe { libc::truncate(c_path.as_ptr(), 0) };
                (rc, std::io::Error::last_os_error().raw_os_error())
            })
            .join()
            .unwrap();
            assert_eq!(errno, (-1, Some(libc::EACCES)));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
        }

        #[test]
        fn private_tmpdir_and_dev_null_are_writable() {
            if !landlock_available() {
                return;
            }
            let ws = dir("ws_tmp");
            assert!(sandboxed(
                &ws,
                "echo t > \"$TMPDIR/t.txt\" && cat \"$TMPDIR/t.txt\""
            ));
            assert!(sandboxed(&ws, "echo gone > /dev/null"));
            // The shared temp directory itself is not the private one.
            let shared = std::env::temp_dir()
                .join(format!("agentkit_sandbox_shared_{}", std::process::id()));
            let _ = std::fs::remove_file(&shared);
            assert!(!sandboxed(&ws, &format!("echo x > '{}'", shared.display())));
            assert!(!shared.exists());
        }

        /// A command started directly, without a shell (like a `work`
        /// verification command), writes beneath `writable` and the private
        /// temp directory only.
        #[test]
        fn restrict_command_limits_a_direct_command() {
            if !landlock_available() {
                return;
            }
            let ws = dir("ws_direct");
            let outside = dir("outside_direct");
            let run = |args: &[&str]| {
                let mut cmd = Command::new(args[0]);
                cmd.args(&args[1..]).current_dir(&ws);
                restrict_command(&mut cmd, &ws).unwrap();
                cmd.status().unwrap().success()
            };
            assert!(run(&["touch", "inside.txt"]));
            assert!(ws.join("inside.txt").exists());
            let target = outside.join("escape.txt");
            assert!(!run(&["touch", target.to_str().unwrap()]));
            assert!(!target.exists());
            assert!(run(&["sh", "-c", "touch \"$TMPDIR/t.txt\""]));
        }

        /// `restrict_command` opens its root by path for each command: a
        /// symbolic link in an ancestor of that path is refused, not followed.
        #[test]
        fn restrict_command_refuses_a_link_in_an_ancestor() {
            if !landlock_available() {
                return;
            }
            let parent = dir("link_ancestor");
            std::fs::create_dir(parent.join("real")).unwrap();
            std::fs::create_dir(parent.join("real").join("ws")).unwrap();
            std::os::unix::fs::symlink(parent.join("real"), parent.join("link")).unwrap();
            let mut cmd = Command::new("true");
            let err = restrict_command(&mut cmd, &parent.join("link").join("ws")).unwrap_err();
            assert!(err.contains("cannot open"), "{err}");
            let mut cmd = Command::new("true");
            restrict_command(&mut cmd, &parent.join("real").join("ws")).unwrap();
            assert!(cmd.status().unwrap().success());
        }

        /// The start check and sandboxing children leave the agentkit process
        /// itself unrestricted.
        #[test]
        fn the_parent_process_stays_unrestricted() {
            if !landlock_available() {
                return;
            }
            let ws = dir("ws_parent");
            let outside = dir("outside_parent");
            check().unwrap();
            assert!(sandboxed(&ws, "true"));
            std::fs::write(outside.join("parent.txt"), "ok").unwrap();
        }
    }
}
