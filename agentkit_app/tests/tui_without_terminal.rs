//! `--tui` in a job without a terminal ends with a message, not with a panic
//! (issue #635).
#![cfg(all(feature = "tui", any(windows, target_os = "linux")))]

use std::process::{Command, Stdio};

#[test]
fn the_tui_reports_a_missing_terminal() {
    let dir = std::env::temp_dir().join(format!("agentkit_no_tty_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let program = env!("CARGO_BIN_EXE_agentkit");
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x8;
        let mut command = Command::new(program);
        command.creation_flags(DETACHED_PROCESS);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        // Without the controlling terminal of whoever runs the tests.
        let mut command = Command::new("setsid");
        command.args(["-w", program]);
        command
    };
    let out = command
        .args(["--tui", "--demo", "--no-graph"])
        .env("AGENTKIT_HOME", &dir)
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("[ERROR] --tui needs a terminal"),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("\x1b["), "{stdout:?}");
    std::fs::remove_dir_all(&dir).ok();
}
