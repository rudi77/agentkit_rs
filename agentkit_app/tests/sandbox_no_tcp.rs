//! `--sandbox-no-tcp` at the start of the executable (#312): enforced, or exit
//! 3 before anything runs. What it blocks is tested in `agentkit::sandbox`.

use std::process::{Command, Output, Stdio};

fn demo(flag: &str) -> Output {
    let home = std::env::temp_dir().join(format!("agentkit_no_tcp_{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .args([flag, "--demo", "What is 2 + 2?"])
        .current_dir(&home)
        .env("AGENTKIT_HOME", &home)
        .env_remove("AGENTKIT_SANDBOX")
        .env_remove("AGENTKIT_SANDBOX_NO_TCP")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn no_tcp_is_enforced_or_stops_the_start_with_exit_3() {
    let no_tcp = demo("--sandbox-no-tcp");
    let error = String::from_utf8_lossy(&no_tcp.stderr);
    if no_tcp.status.success() {
        assert_eq!(std::env::consts::OS, "linux", "started unsandboxed");
        return;
    }
    assert_eq!(no_tcp.status.code(), Some(3), "{error}");
    assert!(no_tcp.stdout.is_empty());
    let sandbox = demo("--sandbox");
    if sandbox.status.success() {
        // The kernel has the write sandbox but not the TCP block.
        assert!(error.contains("--sandbox-no-tcp"), "{error}");
    } else if !cfg!(target_os = "linux") {
        assert_eq!(error, String::from_utf8_lossy(&sandbox.stderr));
    }
}
