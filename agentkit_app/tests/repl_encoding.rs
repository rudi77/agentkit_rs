//! A line that is not UTF-8 does not end a piped session (issue #636).

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn a_line_in_another_encoding_is_not_the_end() {
    let dir = std::env::temp_dir().join(format!("agentkit_encoding_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .args(["--repl", "--demo", "--no-graph", "--no-color"])
        .env("AGENTKIT_HOME", &dir)
        .env_remove("AGENTKIT_ALLOW")
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"/hel\xff\xfe\n/permissions\n").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The answer to the second line.
    assert!(stdout.contains("Shell-Befehl"), "{stdout}");
    assert!(stdout.contains("Bye."), "{stdout}");
    std::fs::remove_dir_all(&dir).ok();
}
