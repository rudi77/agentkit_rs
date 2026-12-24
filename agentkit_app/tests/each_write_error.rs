//! `--each` when nobody can take its output.
#![cfg(all(feature = "openai", any(windows, target_os = "linux")))]

mod loopback;

use loopback::{command, serve, setup, sse, stderr};
use serde_json::json;
use std::io::Write;
use std::process::Stdio;

#[test]
fn a_failed_write_stops_the_jobs_and_is_an_error() {
    let dir = setup("each_write_error", "{}");
    let reply = sse(json!({"content": "ok"}), None);
    let (url, _server) = serve(vec![(200, reply); 3]);
    let args = [
        "--each",
        "-w",
        ".",
        "--no-graph",
        "--provider",
        "openai",
        "--tools",
        "none",
        "-p",
        "x",
    ];
    let mut command = command(&dir, Some(&url), &args);
    // A full disk. A closed pipe already ends the process on Unix.
    #[cfg(target_os = "linux")]
    command.stdout(std::fs::File::create("/dev/full").unwrap());
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    // The program that reads the lines is gone, as in `… | head -0`.
    drop(child.stdout.take());
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"a\nb\nc\n").unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let log = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    assert_eq!(log.matches("Schreiben fehlgeschlagen").count(), 1, "{log}");
    assert!(log.contains("[1/3]") && !log.contains("[2/3]"), "{log}");
    std::fs::remove_dir_all(&dir).ok();
}
