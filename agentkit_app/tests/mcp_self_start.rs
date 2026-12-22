//! `agentkit mcp-serve` whose MCP configuration lists agentkit again, started
//! directly as another program (an editor, another agent) starts it. The number
//! of processes must stay bounded, and other servers must keep connecting.
//! Offline: nothing calls a model.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const AGENTKIT: &str = env!("CARGO_BIN_EXE_agentkit");

/// Names the directory of the test to the helper processes.
const DIR_VAR: &str = "AGENTKIT_TEST_SELF_START_DIR";

/// Once a helper was started more often than this it takes all servers out of
/// the configurations, so a broken guard ends in a failed test and not in
/// processes without limit.
const MAX_STARTS: usize = 20;

/// A new directory for one test, removed on drop: `home/` holds the user-wide
/// configuration, `project/` is the workspace.
struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let name = format!("agentkit_self_start_{tag}_{}_{now}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        // Fails when it exists: nobody else may have prepared it.
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("home")).unwrap();
        std::fs::create_dir(dir.join("project")).unwrap();
        Dir(dir)
    }

    fn configure(&self, level: &str, servers: Value) {
        let config = json!({ "mcpServers": servers }).to_string();
        std::fs::write(self.0.join(level).join(".mcp.json"), config).unwrap();
    }

    /// A server entry that runs `helper` of this test binary.
    fn helper(&self, helper: &str) -> Value {
        json!({
            "command": std::env::current_exe().unwrap(),
            "args": [helper, "--exact", "--ignored", "--nocapture", "--quiet"],
            "env": {DIR_VAR: self.0},
        })
    }

    /// Runs `agentkit mcp-serve` until it has answered one request and returns
    /// what it reported about its servers.
    fn serve(&self) -> String {
        let mut server = Command::new(AGENTKIT)
            .args(["mcp-serve", "-w"])
            .arg(self.0.join("project"))
            .current_dir(self.0.join("project"))
            .env("AGENTKIT_HOME", self.0.join("home"))
            .env_remove("AGENTKIT_MCP_CHAIN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = server.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{}}}}"#
        )
        .unwrap();
        drop(stdin);
        let output = server.wait_with_output().unwrap();
        let answer = String::from_utf8_lossy(&output.stdout);
        assert!(answer.contains(r#""name":"agentkit""#), "{answer}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// How often the helper with this `log` was started.
fn starts(dir: &Path, log: &str) -> usize {
    std::fs::metadata(dir.join(log)).map_or(0, |m| m.len() as usize)
}

/// Whether `report` names `server` as connected.
fn connected(report: &str, server: &str) -> bool {
    report.contains(&format!("⏺ {server} "))
}

/// The start of a helper process: notes it in `log`, takes the servers out of
/// the configurations when there are too many starts, and ends the line libtest
/// may have begun on stdout. `None` in a normal run of the ignored tests.
fn helper_started(log: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os(DIR_VAR)?);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(log))
        .unwrap();
    file.write_all(b"x").unwrap();
    if starts(&dir, log) > MAX_STARTS {
        for level in ["home", "project"] {
            std::fs::write(dir.join(level).join(".mcp.json"), "{}").unwrap();
        }
    }
    println!();
    Some(dir)
}

/// Not a test: a server that hands its stdin and stdout to a further `agentkit
/// mcp-serve` and keeps what that one reports.
#[test]
#[ignore = "helper process"]
fn copy_server() {
    let Some(dir) = helper_started("copies") else {
        return;
    };
    let report = std::fs::File::create(dir.join("copy.log")).unwrap();
    Command::new(AGENTKIT)
        .args(["mcp-serve", "-w"])
        .arg(dir.join("project"))
        .stderr(report)
        .status()
        .unwrap();
}

/// Not a test: a server that is no agentkit and offers nothing.
#[test]
#[ignore = "helper process"]
fn plain_server() {
    if helper_started("plain").is_none() {
        return;
    }
    for line in std::io::stdin().lines() {
        let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
        if msg.get("id").is_some() {
            let reply = json!({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}});
            println!("{reply}");
        }
    }
}

/// Started directly, the server cannot know the entry that lists it: it starts
/// one copy. The copy refuses to start itself again.
#[test]
fn a_server_that_lists_itself_starts_one_copy() {
    for (own_level, other_level) in [("project", "home"), ("home", "project")] {
        let dir = Dir::new("one");
        dir.configure(own_level, json!({"itself": dir.helper("copy_server")}));
        dir.configure(other_level, json!({"plain": dir.helper("plain_server")}));

        let report = dir.serve();
        assert_eq!(starts(&dir.0, "copies"), 1, "{own_level}: {report}");
        assert!(connected(&report, "itself"), "{own_level}: {report}");
        assert!(connected(&report, "plain"), "{own_level}: {report}");

        let copy = std::fs::read_to_string(dir.0.join("copy.log")).unwrap();
        assert!(!connected(&copy, "itself"), "{own_level}: {copy}");
        assert!(copy.contains("already runs inside"), "{own_level}: {copy}");
        assert!(connected(&copy, "plain"), "{own_level}: {copy}");
        assert_eq!(starts(&dir.0, "plain"), 2);
    }
}

/// Three different entries for agentkit. Every agentkit process starts the
/// plain server once, so its starts count them: the first one, the three it
/// lists, and below each of them the two others. Those start no further one.
#[test]
fn several_agentkit_entries_do_not_multiply_without_limit() {
    let dir = Dir::new("several");
    let entry = |steps: &str| {
        json!({
            "command": AGENTKIT,
            "args": ["mcp-serve", "-w", dir.0.join("project"), "--max-steps", steps],
        })
    };
    dir.configure(
        "home",
        json!({"a": entry("1"), "b": entry("2"), "c": entry("3")}),
    );
    dir.configure("project", json!({"plain": dir.helper("plain_server")}));

    let report = dir.serve();
    for server in ["a", "b", "c", "plain"] {
        assert!(connected(&report, server), "{report}");
    }
    assert_eq!(starts(&dir.0, "plain"), 1 + 3 + 3 * 2);
}
