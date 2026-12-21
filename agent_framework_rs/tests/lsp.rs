//! LSP diagnostics after `write_file`/`edit_file` (`src/lsp.rs`), against the
//! fake server in `tests/support/fake_lsp.rs`. No network or real server.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentkit::lsp::{Lsp, LspServerConfig};
use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, CodingTools, ToolRegistry};

fn workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agentkit_lsp_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn server(mode: &str, log: &Path, wait_ms: u64) -> LspServerConfig {
    LspServerConfig {
        language: "fake".to_string(),
        command: vec![
            env!("CARGO_BIN_EXE_fake_lsp").to_string(),
            mode.to_string(),
            log.to_string_lossy().into_owned(),
        ],
        extensions: vec!["fk".to_string()],
        wait: Duration::from_millis(wait_ms),
        settle: Duration::from_millis(200),
    }
}

fn tools(ws: &Path, cfg: LspServerConfig) -> CodingTools {
    CodingTools::new(ws.to_str().unwrap(), false).with_lsp(Lsp::new(vec![cfg]))
}

fn log_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// The first edit starts the server and opens the document, the next one
/// changes it; each result carries the last publish for exactly that file.
/// Dropping the tools shuts the server down in protocol order.
#[test]
fn edits_get_the_diagnostics_of_the_edited_file() {
    let ws = workspace("normal");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("normal", &log, 5_000));

    let out = ct
        .write_file("src/a.fk", "fine\nx = ERR\nWARN here\nHINT\n")
        .unwrap();
    assert!(
        out.ends_with(
            "\n\nLSP (fake): 1 error(s), 1 warning(s)\n\
             src/a.fk:2:5: error: found ERR [F1]\n\
             src/a.fk:3:1: warning: found WARN [F1]"
        ),
        "{out}"
    );
    assert!(!out.contains("foreign"), "{out}");

    let out = ct.edit_file("src/a.fk", "x = ERR", "x = 1").unwrap();
    assert!(
        out.ends_with(
            "\n\nLSP (fake): 0 error(s), 1 warning(s)\nsrc/a.fk:3:1: warning: found WARN [F1]"
        ),
        "{out}"
    );
    let out = ct.edit_file("src/a.fk", "WARN here", "ok").unwrap();
    assert!(
        out.ends_with("\n\nLSP (fake): no errors or warnings."),
        "{out}"
    );

    // Other extensions do not reach the server.
    let out = ct.write_file("notes.txt", "ERR").unwrap();
    assert!(!out.contains("LSP"), "{out}");

    drop(ct);
    let lines = log_lines(&log);
    let methods: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .filter(|l| !l.starts_with("pid ") && !l.starts_with("reply "))
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "textDocument/didOpen",
            "textDocument/didSave",
            "textDocument/didChange",
            "textDocument/didSave",
            "textDocument/didChange",
            "textDocument/didSave",
            "shutdown",
            "exit"
        ]
    );
    // The server's own requests were answered: configuration with one null
    // per item, an unknown method with "method not found".
    assert!(
        lines.contains(&"reply \"cfg\" [null]".to_string()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"reply \"other\" error -32601".to_string()),
        "{lines:?}"
    );
}

/// Nothing published within the wait: the result says so instead of
/// pretending the file is clean.
#[test]
fn a_silent_server_is_reported_as_silent() {
    let ws = workspace("silent");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("silent", &log, 300));
    let started = Instant::now();
    let out = ct.write_file("a.fk", "ERR").unwrap();
    assert!(
        out.ends_with("\n\nLSP (fake): no diagnostics within 300 ms."),
        "{out}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A server that dies is reported once and stays off; the edits themselves
/// keep working.
#[test]
fn a_crashed_server_is_reported_once_and_stays_off() {
    let ws = workspace("crash");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("crash", &log, 2_000));
    let out = ct.write_file("a.fk", "ERR").unwrap();
    assert!(
        out.contains("\n\nLSP (fake): server unavailable, off for this session: server exited"),
        "{out}"
    );
    let out = ct.write_file("a.fk", "ERR again").unwrap();
    assert!(!out.contains("LSP"), "{out}");
    assert_eq!(
        std::fs::read_to_string(ws.join("a.fk")).unwrap(),
        "ERR again"
    );
    // Not restarted: one process start in the log.
    let starts = log_lines(&log)
        .iter()
        .filter(|l| l.starts_with("pid "))
        .count();
    assert_eq!(starts, 1);
}

#[test]
fn a_server_that_cannot_start_is_reported() {
    let ws = workspace("missing");
    let mut cfg = server("normal", &ws.join("unused.log"), 1_000);
    cfg.command = vec![ws.join("no-such-server").to_string_lossy().into_owned()];
    let ct = tools(&ws, cfg);
    let out = ct.write_file("a.fk", "x").unwrap();
    assert!(
        out.contains("server unavailable, off for this session: cannot start"),
        "{out}"
    );
}

/// A server that ignores `shutdown`, `exit` and the closed stdin is killed
/// after the grace period instead of being left behind.
#[test]
fn a_server_that_ignores_shutdown_is_killed() {
    let ws = workspace("stubborn");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("stubborn", &log, 200));
    let out = ct.write_file("a.fk", "x").unwrap();
    assert!(out.ends_with("no diagnostics within 200 ms."), "{out}");
    let beat = PathBuf::from(format!("{}.beat", log.display()));
    let size = || std::fs::metadata(&beat).map(|m| m.len()).unwrap_or(0);
    assert!(size() > 0, "heartbeat not running");

    let started = Instant::now();
    drop(ct);
    // shutdown wait + exit wait, each one grace period, plus the kill.
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );
    std::thread::sleep(Duration::from_millis(300));
    let before = size();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(size(), before, "server still alive after drop");
}

/// Sub-agents and other clones share one server process per language.
#[test]
fn clones_share_one_server() {
    let ws = workspace("clones");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("normal", &log, 5_000));
    let clone = ct.clone();
    assert!(ct.write_file("a.fk", "ERR").unwrap().contains("1 error(s)"));
    assert!(clone
        .write_file("b.fk", "WARN")
        .unwrap()
        .contains("1 warning(s)"));
    drop(ct);
    drop(clone);
    let lines = log_lines(&log);
    assert_eq!(lines.iter().filter(|l| l.starts_with("pid ")).count(), 1);
    assert_eq!(
        lines
            .iter()
            .filter(|l| *l == "textDocument/didOpen")
            .count(),
        2
    );
}

#[test]
fn the_model_sees_diagnostics_on_its_next_turn_and_can_fix_the_error() {
    let ws = workspace("agent");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("no-save", &log, 5_000));
    let mut registry = ToolRegistry::new();
    ct.register(&mut registry, None);
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "w",
            "write_file",
            r#"{"path":"a.fk","content":"ERR ERR"}"#,
        )],
        vec![Chunk::tool(
            0,
            "e",
            "edit_file",
            r#"{"path":"a.fk","old":"ERR","new":"ok","replace_all":true}"#,
        )],
        vec![Chunk::text("Fixed.")],
    ]));
    let mut agent = Agent::builder(llm.clone()).tools(registry).build();
    assert_eq!(agent.run("Fix the file"), "Fixed.");
    let turns = llm.seen_messages.lock().unwrap();
    let result = |i: usize| {
        turns[i]
            .iter()
            .rev()
            .find(|msg| msg["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    assert!(
        result(1).contains("a.fk:1:1: error: found ERR"),
        "{}",
        result(1)
    );
    assert!(
        result(2).ends_with("no errors or warnings."),
        "{}",
        result(2)
    );
    assert_eq!(std::fs::read_to_string(ws.join("a.fk")).unwrap(), "ok ok");
    assert!(!log_lines(&log)
        .iter()
        .any(|line| line == "textDocument/didSave"));
}

#[test]
fn incremental_sync_replaces_the_prior_utf16_range_and_includes_text_on_save() {
    let ws = workspace("incremental");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("incremental", &log, 5_000));
    ct.write_file("a #.fk", "first\r\n😀x").unwrap();
    let out = ct.edit_file("a #.fk", "😀x", "ERR").unwrap();
    assert!(out.contains("a #.fk:2:1: error:"), "{out}");
    drop(ct);
    let lines = log_lines(&log);
    assert!(
        lines.contains(
            &r#"range {"end":{"character":3,"line":1},"start":{"character":0,"line":0}}"#
                .to_string()
        ),
        "{lines:?}"
    );
    assert!(
        lines.contains(&r#"saved "first\r\nERR""#.to_string()),
        "{lines:?}"
    );
}

#[test]
fn a_full_stdin_pipe_cannot_block_a_write_or_shutdown() {
    let ws = workspace("blocked");
    let ct = tools(&ws, server("blocked", &ws.join("server.log"), 200));
    let started = Instant::now();
    let out = ct.write_file("large.fk", &"x".repeat(1_000_000)).unwrap();
    assert!(out.ends_with("no diagnostics within 200 ms."), "{out}");
    drop(ct);
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn unrelated_and_rejected_edits_do_not_start_a_server() {
    let ws = workspace("lazy");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("normal", &log, 5_000));
    assert!(!ct.write_file("notes.txt", "ERR").unwrap().contains("LSP"));
    std::fs::write(ws.join("a.fk"), "ok").unwrap();
    assert!(ct
        .edit_file("a.fk", "missing", "ERR")
        .unwrap()
        .starts_with("ERROR:"));
    assert!(ct.write_file("../outside.fk", "ERR").is_err());
    assert!(!log.exists());
}

#[test]
fn an_unversioned_result_from_a_timed_out_edit_cannot_describe_the_fix() {
    let ws = workspace("late");
    let ct = tools(&ws, server("late", &ws.join("server.log"), 250));
    for text in ["ERR", "fixed"] {
        let out = ct.write_file("a.fk", text).unwrap();
        assert!(out.ends_with("no diagnostics within 250 ms."), "{out}");
    }
}

#[test]
fn clones_skip_a_write_superseded_during_initialization() {
    let ws = workspace("race");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("race", &log, 5000));
    let first = ct.clone();
    let earlier = std::thread::spawn(move || first.write_file("a.fk", "ERR").unwrap());
    let start = Instant::now();
    while !log_lines(&log).iter().any(|line| line == "initialize") {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    let latest = ct.write_file("a.fk", "latest").unwrap();
    let previous = earlier.join().unwrap();
    assert!(previous.contains("diagnostics skipped"), "{previous}");
    assert!(latest.ends_with("no errors or warnings."), "{latest}");
    drop(ct);
    assert!(!log_lines(&log)
        .iter()
        .any(|line| line == "textDocument/didChange"));
}

#[test]
fn changing_files_releases_the_previous_overlay_after_undo() {
    let ws = workspace("undo");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("normal", &log, 3000));
    std::fs::write(ws.join("export.fk"), "original").unwrap();
    ct.write_file("export.fk", "changed").unwrap();
    ct.undo_last().unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join("export.fk")).unwrap(),
        "original"
    );
    ct.write_file("import.fk", "uses export").unwrap();
    drop(ct);
    let lines = log_lines(&log);
    assert!(
        lines
            .windows(2)
            .any(|w| w == ["textDocument/didClose", "textDocument/didOpen"]),
        "{lines:?}"
    );
}

fn heartbeat(log: &Path) -> u64 {
    std::fs::metadata(log.with_extension("log.beat")).map_or(0, |m| m.len())
}

fn wait_for_heartbeat(log: &Path) {
    let start = Instant::now();
    while heartbeat(log) < 2 {
        assert!(start.elapsed() < Duration::from_secs(5), "no heartbeat");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_heartbeat_stopped(log: &Path) {
    std::thread::sleep(Duration::from_millis(300));
    let before = heartbeat(log);
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(heartbeat(log), before, "worker survived cleanup");
}

#[test]
fn a_worker_cannot_outlive_a_server_that_exits_normally() {
    let ws = workspace("orphan");
    let log = ws.join("server.log");
    let ct = tools(&ws, server("orphan", &log, 3000));
    ct.write_file("a.fk", "ok").unwrap();
    wait_for_heartbeat(&log);
    drop(ct);
    assert!(log_lines(&log).iter().any(|l| l == "exit"));
    assert_heartbeat_stopped(&log);
}

#[test]
fn forced_agent_exit_ends_a_stubborn_language_server() {
    const CHILD: &str = "AGENTKIT_TEST_LSP_FORCED_EXIT";
    if let Some(dir) = std::env::var_os(CHILD) {
        let ws = PathBuf::from(dir);
        let log = ws.join("server.log");
        let ct = tools(&ws, server("stubborn", &log, 200));
        ct.write_file("a.fk", "ok").unwrap();
        wait_for_heartbeat(&log);
        std::process::exit(0);
    }
    let ws = workspace("forced");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "forced_agent_exit_ends_a_stubborn_language_server",
        ])
        .env(CHILD, &ws)
        .status()
        .unwrap();
    assert!(status.success());
    let log = ws.join("server.log");
    assert!(heartbeat(&log) >= 2);
    assert_heartbeat_stopped(&log);
}

#[test]
fn the_agent_builder_loads_only_an_absolute_user_configuration() {
    // Isolate both cwd and the environment from parallel test cases.
    const CHILD: &str = "AGENTKIT_TEST_LSP_CONFIG";
    if let Ok(case) = std::env::var(CHILD) {
        let cfg = agentkit::CodingAgentConfig {
            workspace: ".",
            strategy: agentkit::Strategy::Plain,
            max_steps: 3,
            skills: None,
            agents: None,
            agents_only: false,
            protect_paths: &[],
            allow_read: &[],
            memory: None,
            subagents: false,
            system: None,
            tool_system: None,
            verify: false,
            shell_timeout: 5,
            dry_run: case == "dry",
            extra_tools: None,
            helper_ctx_budget: None,
            project_instructions: false,
        };
        let llm = Arc::new(FakeLlm::new(vec![]));
        let (agent, ..) = agentkit::build_coding_agent(
            llm,
            &cfg,
            Arc::new(|_| false),
            Arc::new(agentkit::McpHub::empty()),
        );
        let out = agent
            .tools
            .call(
                "write_file",
                serde_json::json!({"path":"test.fk","content":"ERR"}),
            )
            .unwrap();
        assert_eq!(
            out.contains("found ERR"),
            case == "absolute",
            "{case}: {out}"
        );
        assert_eq!(Path::new("test.fk").exists(), case != "dry");
        return;
    }
    for case in ["empty", "relative", "dry", "absolute"] {
        let ws = workspace(case);
        let home = ws.join("home");
        std::fs::create_dir(&home).unwrap();
        for dir in [&ws, &home] {
            let cmd = server("normal", &dir.join("server.log"), 3000).command;
            let config = serde_json::json!({"lsp":{"fake":{"command":cmd,"extensions":["fk"]}}});
            std::fs::write(dir.join("config.json"), config.to_string()).unwrap();
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "the_agent_builder_loads_only_an_absolute_user_configuration",
            ])
            .current_dir(&ws)
            .env(CHILD, case)
            .env(
                "AGENTKIT_HOME",
                match case {
                    "empty" => Path::new(""),
                    "relative" => Path::new("home"),
                    _ => &home,
                },
            )
            .env_remove("AGENTKIT_HOOKS")
            .status()
            .unwrap();
        assert!(status.success(), "{case}");
        assert!(!ws.join("server.log").exists());
        assert_eq!(home.join("server.log").exists(), case == "absolute");
    }
}
