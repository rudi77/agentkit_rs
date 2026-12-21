//! LSP diagnostics after `write_file`/`edit_file` (`src/lsp.rs`), against the
//! fake server in `tests/support/fake_lsp.rs` (built as the `fake_lsp`
//! example). No network, no real language server.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentkit::lsp::{Lsp, LspServerConfig};
use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, CodingTools, ToolRegistry};

/// Cargo places examples beside the package binaries even when intermediate
/// build artifacts (including this test) are on a different drive.
fn fake_lsp() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_bench"))
        .parent()
        .unwrap()
        .join("examples")
        .join(format!("fake_lsp{}", std::env::consts::EXE_SUFFIX))
}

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
            fake_lsp().to_string_lossy().into_owned(),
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
