//! Exercise the binary with an isolated home, demo model and local hook commands.
use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn setup(name: &str, hooks: Value) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_hook_cli_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::write(dir.join("home/hooks.json"), hooks.to_string()).unwrap();
    dir
}

fn cli(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.current_dir(dir)
        .env("AGENTKIT_HOME", dir.join("home"))
        .env_remove("AGENTKIT_HOOKS")
        .env_remove("AGENTKIT_PROVIDER")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn record(event: &str) -> String {
    if cfg!(windows) {
        format!("Add-Content -Path events.txt -Value '{event}' -Encoding ascii")
    } else {
        format!("echo {event} >> events.txt")
    }
}

#[test]
fn fresh_bare_workspace_runs_session_and_prompt_hooks() {
    let dir = setup(
        "bare",
        json!({
            "session_start": [{"command": record("start")}],
            "user_prompt": [{"command": "echo refused; exit 2"}],
            "session_end": [{"command": record("end")}]
        }),
    );
    let out = cli(&dir)
        .args(["--demo", "--tools", "none", "-w", "new", "-p", "question"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("refused"),
        "{out:?}"
    );
    let events = std::fs::read_to_string(dir.join("new/events.txt")).unwrap();
    assert_eq!(events.lines().collect::<Vec<_>>(), ["start", "end"]);
}

#[test]
fn patch_includes_both_session_hooks_and_preserves_original() {
    let dir = setup(
        "patch",
        json!({
            "session_start": [{"command": record("start")}],
            "session_end": [{"command": record("end")}]
        }),
    );
    std::fs::create_dir(dir.join("original")).unwrap();
    let out = cli(&dir)
        .args([
            "--demo", "--tools", "none", "-w", "original", "--patch", "-p", "question",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let patch = String::from_utf8_lossy(&out.stdout);
    assert!(
        patch.contains("+start") && patch.contains("+end"),
        "{patch}"
    );
    assert!(!dir.join("original/events.txt").exists());
}

#[test]
fn cache_hits_obey_current_policy_and_notify_only_on_success() {
    let dir = setup("cache", json!({}));
    let run = || {
        cli(&dir)
            .args([
                "--demo", "--tools", "none", "--cache", "cache", "-p", "question",
            ])
            .output()
            .unwrap()
    };
    let first = run();
    assert!(first.status.success(), "{first:?}");
    let set_policy = |command: &str| {
        std::fs::write(
            dir.join("home/hooks.json"),
            json!({
                "user_prompt": [{"command": command}],
                "stop": [{"command": record("stop")}]
            })
            .to_string(),
        )
        .unwrap();
    };
    set_policy("echo refused; exit 2");
    let blocked = run();
    assert_eq!(blocked.status.code(), Some(1), "{blocked:?}");
    assert!(blocked.stdout.is_empty());
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("refused"));
    assert!(!dir.join("events.txt").exists());
    set_policy(&record("checked"));
    let hit = run();
    assert!(hit.status.success(), "{hit:?}");
    assert!(String::from_utf8_lossy(&hit.stderr).contains("Cache-Treffer"));
    assert_eq!(hit.stdout, first.stdout);
    let events = std::fs::read_to_string(dir.join("events.txt")).unwrap();
    assert_eq!(events.lines().collect::<Vec<_>>(), ["checked", "stop"]);
}

#[test]
fn session_end_counts_towards_the_timeout() {
    let delay = if cfg!(windows) {
        "Start-Sleep -Milliseconds 1200"
    } else {
        "sleep 1.2"
    };
    let dir = setup(
        "timeout",
        json!({
            "session_end": [{"command": format!("{delay}; {}", record("finished"))}]
        }),
    );
    let out = cli(&dir)
        .args([
            "--demo",
            "--tools",
            "none",
            "--timeout",
            "1",
            "-p",
            "question",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(124), "{out:?}");
    assert!(
        dir.join("events.txt").exists(),
        "watchdog killed the process: {out:?}"
    );
}

fn call(dir: &Path, tool: &str, args: Value) -> Value {
    let mut child = cli(dir)
        .args(["mcp-serve", "--demo", "--expose-tools"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let request = json!({"jsonrpc":"2.0", "id":1, "method":"tools/call",
        "params":{"name":tool, "arguments":args}});
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn mcp_client_receives_prompt_rejection_reason() {
    let dir = setup(
        "mcp",
        json!({"user_prompt":[{"command":"echo refused; exit 2"}]}),
    );
    let reply = call(&dir, "agentkit", json!({"prompt":"hello\u{0}world"}));
    assert_eq!(reply["result"]["isError"], true);
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("refused"),
        "{reply}"
    );
}

#[cfg(feature = "graph")]
#[test]
fn exposed_demo_graph_tool_runs_the_pre_hook() {
    let dir = setup(
        "graph",
        json!({"pre_tool":[{"matcher":"graph_remember", "command":"echo refused; exit 2"}]}),
    );
    let reply = call(&dir, "graph_remember", json!({}));
    assert!(
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("refused"),
        "{reply}"
    );
}

/// `agentkit work run` tells the `work_notice` hooks that a budget stopped it.
/// The first hook ends without reading the notice; that must not end agentkit.
/// A hook file in the workspace is not loaded.
#[cfg(feature = "work")]
#[test]
fn work_run_sends_a_notice_when_a_budget_is_used_up() {
    let save = if cfg!(windows) {
        "[IO.File]::WriteAllText(\"$PWD\\notice.json\", [Console]::In.ReadToEnd())"
    } else {
        "cat > notice.json"
    };
    let dir = setup(
        "work_notice",
        json!({"work_notice": [{"command": "exit 0"}, {"command": save}]}),
    );
    let foreign = json!({"work_notice": [{"command": record("foreign")}]}).to_string();
    std::fs::create_dir_all(dir.join(".agentkit")).unwrap();
    std::fs::write(dir.join(".agentkit/hooks.json"), &foreign).unwrap();
    std::fs::write(dir.join("hooks.json"), &foreign).unwrap();
    let work = |args: &[&str]| cli(&dir).arg("work").args(args).output().unwrap();
    let created = work(&[
        "create",
        "--title",
        "Demo",
        "--objective",
        "Synthetic.",
        "--max-wall-time",
        "0",
    ]);
    assert!(created.status.success(), "{created:?}");
    let run = work(&["run", "demo", "--demo"]);
    assert_eq!(run.status.code(), Some(1), "{run:?}");
    let notice = std::fs::read_to_string(dir.join("notice.json")).unwrap();
    let notice: Value = serde_json::from_str(&notice).unwrap();
    assert_eq!(notice["reason"], "budget", "{notice}");
    assert_eq!(notice["project"], "demo", "{notice}");
    assert!(!dir.join("events.txt").exists());
}
