//! `--sandbox-no-tcp` at the start of the executable (#312): enforced, or exit
//! 3 before anything runs. What it blocks is tested in `agentkit::sandbox`.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A directory of its own per use, removed at the end.
struct Home(PathBuf);

impl Home {
    fn new() -> Home {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "agentkit_no_tcp_{}_{nanos}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // Not `create_dir_all`: an existing directory is an error, never reused.
        std::fs::create_dir(&dir).unwrap();
        Home(dir)
    }

    fn agentkit(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_agentkit"))
            .args(args)
            .current_dir(&self.0)
            .env("AGENTKIT_HOME", &self.0)
            .env_remove("AGENTKIT_SANDBOX")
            .env_remove("AGENTKIT_SANDBOX_NO_TCP")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// The refusal of the ACP bridge depends on no kernel and names the switch
    /// that arrived, so it shows on every system what was requested.
    fn assert_no_tcp_arrives(&self, extra: &[&str]) {
        let args = [&["acp", "--connect", "127.0.0.1:9"], extra].concat();
        let out = self.agentkit(&args);
        let error = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{error}");
        let refusal = "[ERROR] --sandbox-no-tcp has no effect on `acp --connect`";
        assert!(error.contains(refusal), "{error}");
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn no_tcp_is_enforced_or_stops_the_start_with_exit_3() {
    let home = Home::new();
    home.assert_no_tcp_arrives(&["--sandbox-no-tcp"]);

    let no_tcp = home.agentkit(&["--sandbox-no-tcp", "--demo", "What is 2 + 2?"]);
    let error = String::from_utf8_lossy(&no_tcp.stderr);
    let can_enforce = cfg!(all(target_os = "linux", feature = "sandbox"));
    if can_enforce && no_tcp.status.success() {
        return;
    }
    assert_eq!(no_tcp.status.code(), Some(3), "{error}");
    assert!(no_tcp.stdout.is_empty());
    // The refusal of the sandbox, not of an unknown option.
    let reason = if can_enforce {
        "TCP cannot be blocked for shell commands"
    } else {
        "The shell sandbox (--sandbox, --sandbox-no-tcp"
    };
    assert!(error.contains(reason), "{error}");
}

/// The user's `config.json` requests the TCP block; the `.env` of the project
/// is read first and tries to switch it off.
#[test]
fn a_project_env_file_cannot_switch_off_the_users_no_tcp() {
    let home = Home::new();
    let config = r#"{"env": {"AGENTKIT_SANDBOX_NO_TCP": "1"}}"#;
    std::fs::write(home.0.join("config.json"), config).unwrap();
    std::fs::write(home.0.join(".env"), "AGENTKIT_SANDBOX_NO_TCP=0\n").unwrap();
    home.assert_no_tcp_arrives(&[]);
}
