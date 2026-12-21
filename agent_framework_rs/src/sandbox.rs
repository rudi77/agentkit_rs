//! Opt-in write sandbox for the shell commands the model starts (`run_shell`
//! and the background shells): `--sandbox` or `AGENTKIT_SANDBOX=1`, Linux
//! only, enforced with Landlock (#87).
//!
//! The child may write only beneath the workspace, the directories added with
//! `--add-dir`/`/add-dir`, a private temporary directory (its `TMPDIR`) and to
//! `/dev/null`. Every other path stays readable but not writable. Reading and
//! the network are not restricted.
//!
//! The restriction is applied in the forked child before `exec`, so the agentkit
//! process itself stays unrestricted, and Landlock hands it on to everything the
//! shell starts. Approval (`ApproveFn`) is unchanged: the sandbox limits what an
//! approved command can do, it does not replace the question.
//!
//! Requested but not enforceable (another OS, a build without the feature
//! `sandbox`, a kernel without Landlock ABI 3) is an error, never a silent run
//! without the sandbox: [`check`] fails the start, and [`restrict`] fails the
//! single command for every path that skipped the start check.

use std::path::PathBuf;
use std::process::Command;

/// The environment switch. The `--sandbox` flag sets it, like `--hooks` sets
/// `AGENTKIT_HOOKS`: every build path of the coding tools (CLI, TUI, swarm
/// members, work items) reads the same switch without a new config field.
pub const SANDBOX_ENV: &str = "AGENTKIT_SANDBOX";

/// Is the sandbox requested (`AGENTKIT_SANDBOX=1` or `true`)?
pub fn requested() -> bool {
    requested_if(std::env::var(SANDBOX_ENV).ok().as_deref())
}

/// The decision of [`requested`] with the value passed in, so it is testable
/// without `set_var` (the environment is process-global).
fn requested_if(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("true"))
}

/// Can this build enforce the sandbox on this system? `Err` carries the
/// message for the human. Restricts nothing: on Linux it only creates and
/// closes a Landlock ruleset.
pub fn check() -> Result<(), String> {
    imp::check()
}

/// Lets the child of `cmd` write only beneath `writable`, the private temporary
/// directory and `/dev/null`. `Err` means the command must not run.
pub(crate) fn restrict(cmd: &mut Command, writable: &[PathBuf]) -> Result<(), String> {
    imp::restrict(cmd, writable)
}

#[cfg(not(all(target_os = "linux", feature = "sandbox")))]
mod imp {
    use std::path::PathBuf;
    use std::process::Command;

    pub(super) fn check() -> Result<(), String> {
        Err(unavailable())
    }

    pub(super) fn restrict(_cmd: &mut Command, _writable: &[PathBuf]) -> Result<(), String> {
        Err(unavailable())
    }

    fn unavailable() -> String {
        if cfg!(target_os = "linux") {
            "The shell sandbox (--sandbox, AGENTKIT_SANDBOX=1) needs an agentkit built with \
             the `sandbox` feature; this build lacks it. Use a release build or run without \
             --sandbox."
                .to_string()
        } else {
            format!(
                "The shell sandbox (--sandbox, AGENTKIT_SANDBOX=1) is only available on Linux \
                 (Landlock); this system is {}. Run without --sandbox.",
                std::env::consts::OS
            )
        }
    }
}

#[cfg(all(target_os = "linux", feature = "sandbox"))]
mod imp {
    use landlock::{
        AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreated, RulesetCreatedAttr, RulesetStatus, ABI,
    };
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    /// ABI 3 (Linux 6.2) is the first one that also handles truncation. Below
    /// it a child could still cut any file outside the workspace to zero bytes,
    /// so an older kernel counts as "not enforceable", not as "partly".
    const MIN_ABI: ABI = ABI::V3;

    /// A ruleset that denies every write access of [`MIN_ABI`]. Hard
    /// requirement: a kernel that cannot handle all of them is an error here
    /// instead of a weaker sandbox.
    fn ruleset() -> Result<RulesetCreated, String> {
        Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_write(MIN_ABI))
            .and_then(Ruleset::create)
            .map_err(|e| {
                format!(
                    "The shell sandbox (--sandbox, AGENTKIT_SANDBOX=1) cannot be enforced on \
                     this system: {e}. It needs Linux 6.2 or newer with Landlock enabled \
                     (Landlock ABI 3)."
                )
            })
    }

    pub(super) fn check() -> Result<(), String> {
        ruleset().map(drop)
    }

    pub(super) fn restrict(cmd: &mut Command, writable: &[PathBuf]) -> Result<(), String> {
        let tmp = private_tmp()?;
        let dirs = AccessFs::from_write(MIN_ABI);
        let rule_error = |path: &Path, e: landlock::RulesetError| {
            format!("shell sandbox: no write rule for {}: {e}", path.display())
        };
        let mut rules = ruleset()?;
        for dir in writable.iter().chain([&tmp]) {
            // A directory deleted since it was added has nothing left to allow.
            let Ok(fd) = PathFd::new(dir) else { continue };
            rules = rules
                .add_rule(PathBeneath::new(fd, dirs))
                .map_err(|e| rule_error(dir.as_path(), e))?;
        }
        // Writing to /dev/null is how shells discard output; it stores nothing.
        let null = Path::new("/dev/null");
        let fd = PathFd::new(null).map_err(|e| format!("shell sandbox: {e}"))?;
        rules = rules
            .add_rule(PathBeneath::new(fd, dirs & AccessFs::from_file(MIN_ABI)))
            .map_err(|e| rule_error(null, e))?;
        cmd.env("TMPDIR", &tmp);

        let mut rules = Some(rules);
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

    /// One private temporary directory per process (mode 0700), shared by
    /// every sandboxed shell. `create` instead of `create_all`: an existing
    /// path, perhaps a link someone else planted in the shared temp directory,
    /// is never taken over.
    fn private_tmp() -> Result<PathBuf, String> {
        static DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
        DIR.get_or_init(|| {
            use std::os::unix::fs::DirBuilderExt;
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for n in 0..100 {
                let dir = base.join(format!("agentkit-sandbox-{pid}-{n}"));
                match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => return Ok(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(format!(
                            "shell sandbox: no private temp directory in {}: {e}",
                            base.display()
                        ))
                    }
                }
            }
            Err(format!(
                "shell sandbox: no free private temp directory name in {}",
                base.display()
            ))
        })
        .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(restrict(&mut cmd, &[]).unwrap_err(), e);
    }

    /// End to end through `CodingTools::run_shell` with the switch set. Where
    /// the sandbox cannot be enforced the command fails and does not run;
    /// where it can, it writes in the workspace and the added directories only.
    #[test]
    fn run_shell_with_the_switch_is_sandboxed_or_refused() {
        // The switch is process-global: run this test alone in a child.
        if !requested() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sandbox::tests::run_shell_with_the_switch_is_sandboxed_or_refused",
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
            Ok(()) => {
                assert!(tools.run_shell(inside).unwrap().starts_with("exit=0"));
                assert!(ws.join("inside.txt").exists());
                let target = outside.join("escape.txt");
                let escape = format!("echo no > '{}'", target.display());
                assert!(!tools.run_shell(&escape).unwrap().starts_with("exit=0"));
                assert!(!target.exists());
                // A directory added with `--add-dir` is writable.
                tools.add_dir(outside.to_str().unwrap()).unwrap();
                assert!(tools.run_shell(&escape).unwrap().starts_with("exit=0"));
                assert!(target.exists());
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    mod linux {
        use super::super::*;
        use std::path::{Path, PathBuf};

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

        /// Runs `script` in a sandboxed bash with `writable` as the only
        /// writable directory; returns whether it exited with 0.
        fn sandboxed(writable: &Path, script: &str) -> bool {
            let mut cmd = crate::coding::shell_command(script);
            cmd.current_dir(writable);
            restrict(&mut cmd, &[writable.to_path_buf()]).unwrap();
            cmd.status().unwrap().success()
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
            assert!(!sandboxed(&ws, &format!("truncate -s 0 '{f}'")));
            assert!(!sandboxed(&ws, &format!("rm -f '{f}'")));
            assert!(!sandboxed(
                &ws,
                &format!("mv '{f}' '{}'", ws.join("moved").display())
            ));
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

        /// The agentkit process is not restricted by sandboxing its children.
        #[test]
        fn the_parent_process_stays_unrestricted() {
            if !landlock_available() {
                return;
            }
            let ws = dir("ws_parent");
            let outside = dir("outside_parent");
            assert!(sandboxed(&ws, "true"));
            std::fs::write(outside.join("parent.txt"), "ok").unwrap();
        }
    }
}
