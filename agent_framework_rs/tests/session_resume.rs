//! When a resumed managed context keeps its state, and when it is rebuilt from
//! the loaded history.
#![cfg(feature = "ctxman")]

use agentkit::testing::FakeLlm;
use agentkit::{Agent, Chunk, ManagedContext, ManagedContextConfig, ShortTermMemory, ToolRegistry};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const BIG: usize = 15_000;

struct Session {
    dir: PathBuf,
}

impl Session {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("agentkit_resume_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        Session { dir }
    }

    fn file(&self) -> String {
        self.dir.join("s.json").to_string_lossy().into_owned()
    }

    fn state(&self) -> PathBuf {
        self.dir.join("ctx")
    }

    /// A new process: context from the state directory, history from the file.
    fn open(&self, replies: Vec<Vec<Chunk>>) -> (Agent, Arc<FakeLlm>) {
        let llm = Arc::new(FakeLlm::new(replies));
        let mut cfg = ManagedContextConfig::new(self.state());
        cfg.budget_tokens = 6_000;
        // The same sizes with and without the feature `tiktoken`.
        cfg.policy_overlay = Some(json!({"tokenizer": "heuristic"}));
        let ctx = ManagedContext::new(cfg, llm.clone()).unwrap();
        let mut tools = ToolRegistry::new();
        tools.add(
            "read_file",
            "Reads.",
            json!({"type": "object", "properties": {}}),
            |_: Value| Ok("x".repeat(BIG)),
        );
        let mut agent = Agent::builder(llm.clone())
            .tools(tools)
            .system("System")
            .managed_context(ctx)
            .retry_backoff_ms(0)
            .build();
        let loaded = ShortTermMemory::load(&self.file()).unwrap();
        if !loaded.messages.is_empty() {
            agent.adopt_history(loaded);
        }
        (agent, llm)
    }

    /// One turn in a new process, saved like the frontends do; what the model
    /// was asked first.
    fn turn(&self, text: &str) -> String {
        let (mut agent, llm) = self.open(vec![vec![Chunk::text("ok")]]);
        agent.run(text);
        agent.memory.save(&self.file()).unwrap();
        let seen = llm.seen_messages.lock().unwrap();
        serde_json::to_string(&seen[0]).unwrap()
    }

    /// The first turn: a large tool result that ends up externalized.
    fn turn_with_large_result(&self) {
        let (mut agent, _) = self.open(vec![
            vec![Chunk::tool(0, "c1", "read_file", "{}")],
            vec![Chunk::text("read")],
        ]);
        agent.run("one");
        agent.memory.save(&self.file()).unwrap();
        assert!(has_externalized(&agent), "the result is externalized");
    }

    fn edit_file(&self, edit: impl FnOnce(&mut Vec<Value>)) {
        let mut memory = ShortTermMemory::load(&self.file()).unwrap();
        edit(&mut memory.messages);
        memory.save(&self.file()).unwrap();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn has_externalized(agent: &Agent) -> bool {
    let (stats, _) = agent.context.as_ref().unwrap().segment_stats();
    stats.iter().any(|s| s.externalized > 0)
}

fn copy_state(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        if entry.path().is_file() {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

/// The normal case. Rebuilding here would undo what the GC did on every start.
#[test]
fn an_unchanged_session_keeps_its_managed_state() {
    let s = Session::new("unchanged");
    s.turn_with_large_result();
    let before = std::fs::read(s.state().join("snapshot.json")).unwrap();

    let (agent, _) = s.open(vec![]);
    assert!(has_externalized(&agent), "externalized content survives");
    let after = std::fs::read(s.state().join("snapshot.json")).unwrap();
    assert!(before == after, "loading does not touch the snapshot");
    drop(agent);

    for text in ["two", "three"] {
        let seen = s.turn(text);
        assert!(
            !seen.contains(&"x".repeat(BIG)),
            "{text}: still a reference"
        );
        assert_eq!(seen.matches("\"one\"").count(), 1, "{text}: {seen}");
    }
}

#[test]
fn turns_the_context_did_not_see_are_added() {
    let s = Session::new("missed");
    s.turn("one");
    s.edit_file(|m| {
        m.push(json!({"role": "user", "content": "in between"}));
        m.push(json!({"role": "assistant", "content": "noted"}));
    });
    let seen = s.turn("three");
    assert!(
        seen.contains("in between") && seen.contains("noted"),
        "{seen}"
    );
    assert_eq!(seen.matches("\"one\"").count(), 1, "{seen}");
}

/// Same length, same last message: only the content in the middle differs.
#[test]
fn an_edit_in_the_middle_is_noticed() {
    let s = Session::new("middle");
    s.turn("one");
    s.turn("two");
    s.edit_file(|m| {
        let one = m.iter_mut().find(|m| m["content"] == "one").unwrap();
        one["content"] = json!("changed");
    });
    let seen = s.turn("three");
    assert!(
        seen.contains("changed") && !seen.contains("\"one\""),
        "{seen}"
    );
}

/// The process ended after the snapshot and before the session file: the turn
/// is in neither the file nor the display, so the model must not see it.
#[test]
fn a_snapshot_ahead_of_the_session_file_is_rebuilt() {
    let s = Session::new("ahead");
    s.turn("one");
    let (mut agent, _) = s.open(vec![vec![Chunk::text("ok")]]);
    agent.run("lost");
    drop(agent);
    let seen = s.turn("two");
    assert!(!seen.contains("lost"), "{seen}");
    assert_eq!(seen.matches("\"one\"").count(), 1, "{seen}");
}

/// The process ended between the snapshot and its mark: the mark of the older
/// snapshot matches the session file, but must not vouch for the new snapshot.
#[test]
fn a_mark_of_an_older_snapshot_does_not_count() {
    let s = Session::new("old_mark");
    s.turn("one");
    let old = s.dir.join("old");
    copy_state(&s.state(), &old);
    let (mut agent, _) = s.open(vec![vec![Chunk::text("ok")]]);
    agent.run("lost");
    drop(agent);
    for entry in std::fs::read_dir(&old).unwrap().flatten() {
        if entry.file_name() != "snapshot.json" && entry.file_name() != "events.jsonl" {
            std::fs::copy(entry.path(), s.state().join(entry.file_name())).unwrap();
        }
    }
    let seen = s.turn("two");
    assert!(!seen.contains("lost"), "{seen}");
}

/// State of a version that wrote no mark: the session file decides.
#[test]
fn state_without_a_mark_is_rebuilt_from_the_session_file() {
    let s = Session::new("no_mark");
    s.turn_with_large_result();
    std::fs::remove_file(s.state().join("snapshot.history.json")).unwrap();
    let (agent, _) = s.open(vec![]);
    assert!(!has_externalized(&agent), "rebuilt in full");
    drop(agent);
    // From then on it is a normal resume again.
    let before = std::fs::read(s.state().join("snapshot.json")).unwrap();
    drop(s.open(vec![]));
    let after = std::fs::read(s.state().join("snapshot.json")).unwrap();
    assert!(before == after);
}

/// A run without context management compacts the history itself. Its summary is
/// a `system` message in the file and all that is left of the older turns.
#[test]
fn the_summary_of_an_unmanaged_compaction_reaches_the_model() {
    let s = Session::new("summary");
    s.turn("one");
    let mut memory = ShortTermMemory::load(&s.file()).unwrap();
    memory.add_user("two");
    assert!(memory.compact(&FakeLlm::new(vec![]), 1));
    memory.save(&s.file()).unwrap();

    let seen = s.turn("three");
    assert!(seen.contains("komprimierte Zusammenfassung"), "{seen}");
    assert_eq!(seen.matches("\"role\":\"system\"").count(), 1, "{seen}");
}

/// Without a system prompt the summary is the first `system` message. A reset
/// must not keep it as the prompt.
#[test]
fn a_reset_forgets_the_summary_of_an_unmanaged_compaction() {
    let s = Session::new("reset_summary");
    let mut memory = ShortTermMemory::new(None);
    memory.add_user("one");
    memory.add_user("two");
    assert!(memory.compact(&FakeLlm::new(vec![]), 1));
    memory.save(&s.file()).unwrap();

    let (mut agent, _) = s.open(vec![]);
    agent.reset_conversation().unwrap();
    assert!(agent.memory.messages.is_empty());
    agent.memory.save(&s.file()).unwrap();
    drop(agent);
    let seen = s.turn("three");
    assert!(!seen.contains("Zusammenfassung"), "{seen}");
}

/// The mark of the context does not collide with a session file that the user
/// keeps in the same directory.
#[test]
fn a_session_file_inside_the_state_directory_survives() {
    let s = Session::new("inside");
    let file = s.state().join("history.json");
    let (mut agent, _) = s.open(vec![vec![Chunk::text("ok")]]);
    agent.run("one");
    let file = file.to_string_lossy();
    agent.memory.save(&file).unwrap();
    agent.context.as_ref().unwrap().save().unwrap();
    assert_eq!(
        ShortTermMemory::load(&file).unwrap().messages,
        agent.memory.messages
    );
}

/// A snapshot written later than the run (JSON retries) carries the mark too.
#[test]
fn a_deferred_snapshot_is_resumed() {
    let s = Session::new("deferred");
    let (mut agent, _) = s.open(vec![vec![Chunk::text("ok")]]);
    let save = agent.context.as_mut().unwrap().defer_snapshot();
    agent.run("one");
    save().unwrap();
    agent.memory.save(&s.file()).unwrap();
    let before = std::fs::read(s.state().join("snapshot.json")).unwrap();
    drop(s.open(vec![]));
    let after = std::fs::read(s.state().join("snapshot.json")).unwrap();
    assert!(before == after, "resumed, not rebuilt");
}
