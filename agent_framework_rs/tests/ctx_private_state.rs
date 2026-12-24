//! The state of ctxman holds the conversation: other local users must not read
//! it (issue #575).
#![cfg(all(unix, feature = "ctxman"))]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, ManagedContext, ManagedContextConfig, ToolRegistry};
use serde_json::json;

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// All files below `dir`; checks the directories on the way.
fn files(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    assert_eq!(mode(dir), 0o700, "{}", dir.display());
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, found);
        } else {
            found.push(path);
        }
    }
}

fn check_state(by_older_version: bool) {
    let base = std::env::temp_dir().join(format!(
        "agentkit_ctx_private_{by_older_version}_{}",
        std::process::id()
    ));
    std::fs::remove_dir_all(&base).ok();
    std::fs::create_dir(&base).unwrap();
    std::fs::set_permissions(&base, PermissionsExt::from_mode(0o755)).unwrap();
    let state = base.join("project/session");
    if by_older_version {
        // It left its files readable for others.
        std::fs::create_dir_all(state.join("blobs")).unwrap();
        std::fs::write(state.join("events.jsonl"), "").unwrap();
        for dir in ["project", "project/session"] {
            std::fs::set_permissions(base.join(dir), PermissionsExt::from_mode(0o700)).unwrap();
        }
        std::fs::set_permissions(state.join("blobs"), PermissionsExt::from_mode(0o755)).unwrap();
        let log = state.join("events.jsonl");
        std::fs::set_permissions(log, PermissionsExt::from_mode(0o644)).unwrap();
    }

    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "c1", "big", "{}")],
        vec![Chunk::text("done")],
    ]));
    let mut tools = ToolRegistry::new();
    tools.add("big", "Big.", json!({"type": "object"}), |_| {
        Ok("line\n".repeat(3000))
    });
    let cfg = ManagedContextConfig::new(state.clone());
    let context = ManagedContext::new(cfg, llm.clone()).unwrap();
    let mut agent = Agent::builder(llm)
        .tools(tools)
        .managed_context(context)
        .build();
    assert_eq!(agent.run("go"), "done");

    let mut found = Vec::new();
    files(&base.join("project"), &mut found);
    let is_there = |name: &str| found.iter().any(|f| f.ends_with(name));
    assert!(
        is_there("snapshot.json") && is_there("events.jsonl"),
        "{found:?}"
    );
    for file in &found {
        assert_eq!(mode(file), 0o600, "{}", file.display());
    }
    // A directory of the user keeps its mode.
    assert_eq!(mode(&base), 0o755);
    std::fs::remove_dir_all(&base).ok();
}

#[test]
fn only_the_user_can_read_the_state() {
    check_state(false);
}

#[test]
fn files_of_an_older_version_become_private() {
    check_state(true);
}

/// ctxman writes promoted facts through the long-term memory.
#[test]
fn only_the_user_can_read_the_long_term_memory() {
    let file = std::env::temp_dir().join(format!("agentkit_facts_{}.jsonl", std::process::id()));
    std::fs::remove_file(&file).ok();
    agentkit::LongTermMemory::new(file.to_str().unwrap()).remember("a fact", vec![]);
    assert_eq!(mode(&file), 0o600);
    std::fs::remove_file(&file).ok();
}
