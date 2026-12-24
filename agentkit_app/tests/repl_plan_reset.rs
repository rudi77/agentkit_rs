//! A plan of the REPL goes with the conversation it was made in.
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, serve, setup, sse, stderr};
use serde_json::json;
use std::io::Write;
use std::process::Stdio;

#[test]
fn a_discarded_conversation_takes_its_plan_along() {
    for command_line in ["/reset", "/rewind 1", "/fork 1"] {
        let dir = setup("repl_plan_reset", "{}");
        let plan = r#"{"approach":"small","steps":[{"id":"a","step":"read"}]}"#;
        let reply = sse(json!({"content": plan}), None);
        let (url, server) = serve(vec![(200, reply); 2]);
        let args = [
            "-w",
            ".",
            "--no-graph",
            "--provider",
            "openai",
            "--repl",
            "--mode",
            "plan",
        ];
        let mut child = command(&dir, Some(&url), &args)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let input = format!("fix parser\n{command_line}\n1\n/exit\n");
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        let shown = format!("{}{}", String::from_utf8_lossy(&out.stdout), stderr(&out));
        assert!(out.status.success(), "{shown}");
        assert!(
            !shown.contains("Plan freigegeben"),
            "{command_line}: {shown}"
        );
        assert!(
            shown.contains("Offener Plan verworfen."),
            "{command_line}: {shown}"
        );
        // "1" is a task like any other now.
        let requests = server.join().unwrap();
        assert!(requests[0].contains("fix parser"));
        assert!(
            !requests[1].contains("fix parser"),
            "{command_line}: {}",
            requests[1]
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
