//! An empty `AGENTKIT_ACP_TOKEN` does not hide the file (issue #593).

use std::process::{Command, Stdio};

/// Runs `agentkit acp` with an empty variable and `file` as content of the
/// token file; returns stderr.
fn acp(name: &str, file: &str, args: &[&str]) -> String {
    let dir = std::env::temp_dir().join(format!("agentkit_acp_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("acp-token"), file).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .arg("acp")
        .args(args)
        .env("AGENTKIT_HOME", &dir)
        .env("AGENTKIT_ACP_TOKEN", "")
        .current_dir(&dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).ok();
    assert!(!out.status.success());
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn an_empty_variable_counts_as_not_set() {
    // Nobody listens there, so the bridge gets as far as the connection.
    let stderr = acp("file", "0123456789abcdef\n", &["--connect", "127.0.0.1:1"]);
    assert!(stderr.contains("127.0.0.1:1"), "{stderr}");
    assert!(!stderr.contains("kein Token"), "{stderr}");
}

#[test]
fn an_empty_file_is_named_as_the_reason() {
    let stderr = acp("empty", "\n", &["--listen", "127.0.0.1:0", "--demo"]);
    assert!(stderr.contains("without a usable token"), "{stderr}");
    let stderr = acp("bridge", " \n", &["--connect", "127.0.0.1:1"]);
    assert!(stderr.contains("without a usable token"), "{stderr}");
}
