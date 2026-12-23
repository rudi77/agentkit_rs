//! `"swarm_max_tokens"` and `"swarm_max_model_calls"` in config.json, from the
//! file to the running binary. Real provider adapter against loopback, with
//! nothing of the caller's environment or home.
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, serve, setup, sse, stderr};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Output, Stdio};

/// Nothing listens there: a run that gets as far as the model fails with a
/// code other than 3.
const DEAD: Option<&str> = Some("http://127.0.0.1:9/v1");

fn run(dir: &Path, base_url: Option<&str>, args: &[&str]) -> Output {
    command(dir, base_url, args).output().unwrap()
}

const BAD: &str = r#"{"swarm_max_tokens": "200k"}"#;

#[test]
fn a_limit_that_cannot_be_used_exits_3() {
    for (name, config, text) in [
        ("text", BAD, "\"swarm_max_tokens\" in config.json must be"),
        (
            "null",
            r#"{"swarm_max_model_calls": null}"#,
            "\"swarm_max_model_calls\" in config.json must be",
        ),
        ("broken", r#"{"swarm_max_tokens": 5"#, "not valid JSON"),
    ] {
        let dir = setup(&format!("swarm_{name}"), config);
        let o = run(&dir, DEAD, &["--no-graph", "--swarm", "-p", "hi"]);
        assert_eq!(o.status.code(), Some(3), "{name}: {}", stderr(&o));
        assert!(o.stdout.is_empty());
        assert!(stderr(&o).contains(text), "{name}: {}", stderr(&o));
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// The check comes before the session hooks and the copy of `--patch`.
#[test]
fn a_wrong_limit_ends_the_run_before_hooks_and_the_patch_copy() {
    let dir = setup("swarm_early", BAD);
    let temp = dir.join("temp");
    std::fs::create_dir_all(&temp).unwrap();
    let hook = json!({"session_start": [{"command": "echo x > started.txt"}]});
    std::fs::write(dir.join("home/hooks.json"), hook.to_string()).unwrap();
    for mode in [&["--patch"][..], &[]] {
        let mut args = vec!["--no-graph", "--swarm", "-p", "hi"];
        args.extend(mode);
        let o = command(&dir, DEAD, &args)
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .env("TMPDIR", &temp)
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
        assert_eq!(std::fs::read_dir(&temp).unwrap().count(), 0, "{mode:?}");
        assert!(!dir.join("ws/started.txt").exists(), "{mode:?}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// Without a registered `swarm` tool the limits do not matter.
#[test]
fn a_wrong_limit_does_not_matter_without_the_swarm_tool() {
    let dir = setup("swarm_unused", BAD);
    // Refuses every request, so a run that reaches the model ends quickly.
    let (server_url, _) = serve(vec![(400, "{}".to_string()); 32]);
    let url = Some(server_url.as_str());
    let mut cases: Vec<(Option<&str>, Vec<&str>)> = vec![
        (None, vec!["--no-graph", "--swarm", "--demo", "-p", "hi"]),
        (url, vec!["--no-graph", "-p", "hi"]),
        (
            url,
            vec!["--no-graph", "--swarm", "--tools", "none", "-p", "hi"],
        ),
        (
            url,
            vec!["--no-graph", "--swarm", "--tools", "read_file", "-p", "hi"],
        ),
        (
            url,
            vec!["--no-graph", "--swarm", "--no-subagents", "-p", "hi"],
        ),
    ];
    if cfg!(feature = "work") {
        cases.push((url, vec!["work", "--swarm", "--no-graph", "list"]));
        cases.push((url, vec!["work", "--swarm", "--no-graph", "--help"]));
    }
    for (url, args) in cases {
        let o = run(&dir, url, &args);
        assert_ne!(o.status.code(), Some(3), "{args:?}: {}", stderr(&o));
        assert!(
            !stderr(&o).contains("swarm_max"),
            "{args:?}: {}",
            stderr(&o)
        );
    }
    // No provider at all: the run ends for that reason, not for the limit.
    let args = ["--no-graph", "--swarm", "--mode", "auto", "-p", "hi"];
    let o = run(&dir, None, &args);
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert!(
        stderr(&o).contains("No model provider is set up"),
        "{}",
        stderr(&o)
    );
    assert!(!stderr(&o).contains("swarm_max"), "{}", stderr(&o));
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(feature = "work")]
#[test]
fn work_run_checks_the_limits() {
    let dir = setup("swarm_work", BAD);
    let created = run(
        &dir,
        DEAD,
        &["work", "create", "--title", "demo", "--objective", "x"],
    );
    assert!(created.status.success(), "{}", stderr(&created));
    let o = run(
        &dir,
        DEAD,
        &["work", "--swarm", "--no-graph", "run", "demo"],
    );
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert!(stderr(&o).contains("swarm_max_tokens"), "{}", stderr(&o));
    std::fs::remove_dir_all(&dir).ok();
}

/// A config broken later must not end a running ACP server.
#[test]
fn a_later_config_edit_does_not_end_the_acp_server() {
    let dir = setup("swarm_acp", r#"{"swarm_max_tokens": 50}"#);
    let mut child = command(&dir, DEAD, &["acp", "--no-graph", "--swarm"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut call = |id: u32, method: &str, params: Value| -> Value {
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{request}").unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "server ended");
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == id {
                return reply;
            }
        }
    };
    call(1, "initialize", json!({"protocolVersion": 1}));
    std::fs::write(dir.join("home/config.json"), BAD).unwrap();
    for id in [2, 3] {
        let cwd = dir.join("ws");
        let reply = call(id, "session/new", json!({"cwd": cwd, "mcpServers": []}));
        assert!(reply["result"]["sessionId"].is_string(), "{reply}");
    }
    drop(call);
    drop(stdin);
    child.wait().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

/// The value from the file limits the swarm the model starts.
#[test]
fn the_limit_from_the_config_file_stops_a_swarm() {
    let dir = setup(
        "swarm_positive",
        r#"{"swarm": true, "swarm_max_tokens": 50}"#,
    );
    let swarm = json!({"auftrag": "Answer.", "agenten": [{"id": "solo"}]}).to_string();
    let call = json!({"tool_calls": [{"index": 0, "id": "c1",
        "function": {"name": "swarm", "arguments": swarm}}]});
    let (url, server) = serve(vec![
        (200, sse(call, None)),
        (200, sse(json!({"content": "No proposal."}), Some((80, 20)))),
        (200, sse(json!({"content": "done"}), None)),
    ]);
    let o = run(
        &dir,
        Some(&url),
        &["--no-graph", "--no-ctx", "--timeout", "60", "-p", "hi"],
    );
    assert!(o.status.success(), "{}", stderr(&o));
    let last = server.join().unwrap().pop().unwrap();
    assert!(last.contains("token_limit"), "{last}");
    std::fs::remove_dir_all(&dir).ok();
}

/// `--swarm-spec`: a file that cannot be used ends the run like a wrong limit,
/// a good one reaches the model as part of the tool.
#[test]
fn a_swarm_spec_is_checked_at_the_start_and_reaches_the_tool() {
    let dir = setup("swarm_spec", "{}");
    let spec = dir.join("spec.json");
    let path = spec.to_str().unwrap();
    for (text, expected) in [
        (None, "--swarm-spec"),
        (Some(r#"{"shape": "tree"}"#), "unknown key 'shape'"),
    ] {
        if let Some(text) = text {
            std::fs::write(&spec, text).unwrap();
        }
        let o = run(
            &dir,
            DEAD,
            &["--no-graph", "--swarm-spec", path, "-p", "hi"],
        );
        assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
        assert!(stderr(&o).contains(expected), "{}", stderr(&o));
    }
    std::fs::write(&spec, r#"{"topologie": "baum"}"#).unwrap();
    let (server_url, requests) = serve(vec![(200, sse(json!({"content": "ok"}), None))]);
    let args = ["--no-graph", "--swarm-spec", path, "-p", "hi"];
    let o = run(&dir, Some(&server_url), &args);
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let request = &requests.join().unwrap()[0];
    assert!(request.contains(r#"{\"topologie\":\"baum\"}"#), "{request}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_tree_deeper_than_supported_is_refused() {
    let dir = setup("swarm_depth", r#"{"swarm_max_depth": 4}"#);
    let o = run(&dir, DEAD, &["--no-graph", "--swarm", "-p", "hi"]);
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert!(stderr(&o).contains("at most 3"), "{}", stderr(&o));
    std::fs::remove_dir_all(&dir).ok();
}
