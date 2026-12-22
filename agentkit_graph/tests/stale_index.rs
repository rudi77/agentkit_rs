//! A scope without documents leaves no `index.md` or `log.md` that still lists
//! removed records.

use std::path::PathBuf;

use agentkit_graph::model::GraphScope;
use agentkit_graph::store::GraphStore;
use agentkit_graph::{ClaimDraft, EpisodeDraft, GraphAccess, GraphWriteCommand, SourceDraft};

struct Bundle(PathBuf);

impl Bundle {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("graph_stale_index_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Bundle(dir)
    }
    fn exists(&self, file: &str) -> bool {
        self.0.join(file).exists()
    }
    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.0.join(file)).unwrap()
    }
}

impl Drop for Bundle {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn learn(store: &GraphStore, access: &GraphAccess) -> String {
    learn_about(store, access, "Deploy")
}

fn learn_about(store: &GraphStore, access: &GraphAccess, subject: &str) -> String {
    store
        .submit(
            GraphWriteCommand::RecordClaim(ClaimDraft::new(
                subject,
                "needs",
                "VPN",
                SourceDraft::new("test_run"),
            )),
            access,
        )
        .unwrap()
        .claim_id
        .unwrap()
}

fn forget(store: &GraphStore, claim: &str) {
    store
        .rewrite(|index, revision| agentkit_graph::maintain::forget_claim(index, claim, revision))
        .unwrap();
}

#[test]
fn forgetting_the_last_claim_of_a_scope_removes_its_index() {
    let bundle = Bundle::new("forget");
    let store = GraphStore::open(&bundle.0).unwrap();
    let claim = learn(&store, &GraphAccess::session("tester", "ws", "run-1"));
    assert!(bundle.exists("working/session-run-1/index.md"));

    forget(&store, &claim);

    assert!(!bundle.exists("working/session-run-1/index.md"));
    assert!(!bundle.read("working/index.md").contains("session-run-1"));
    assert!(bundle.exists("index.md") && bundle.exists("canonical/index.md"));
}

#[test]
fn promoting_the_last_claim_of_a_scope_removes_its_index() {
    let bundle = Bundle::new("promote");
    let store = GraphStore::open(&bundle.0).unwrap();
    let access = GraphAccess::session("tester", "ws", "run-1");
    let claim_id = learn(&store, &access);

    store
        .submit(GraphWriteCommand::PromoteClaim { claim_id }, &access)
        .unwrap();

    assert!(!bundle.exists("working/session-run-1/index.md"));
    assert!(!bundle.read("working/index.md").contains("session-run-1"));
    assert!(bundle.exists("canonical/workspace-ws/index.md"));
}

#[test]
fn pruning_a_scope_removes_its_log_and_episode_index() {
    let bundle = Bundle::new("prune");
    let store = GraphStore::open(&bundle.0).unwrap();
    for run in ["run-1", "run-2"] {
        store
            .submit(
                GraphWriteCommand::RecordEpisode(EpisodeDraft::new(
                    "Deployed",
                    SourceDraft::new("agent_turn"),
                )),
                &GraphAccess::session("tester", "ws", run),
            )
            .unwrap();
    }
    let files = ["index.md", "log.md", "episodes/index.md"];
    let current = GraphScope::session("run-2");
    assert!(store.prune_working_scopes(0, Some(&current)).unwrap());

    for file in files {
        let pruned = format!("working/session-run-1/{file}");
        assert!(!bundle.exists(&pruned), "{pruned}");
        let kept = format!("working/session-run-2/{file}");
        assert!(bundle.exists(&kept), "{kept}");
    }
}

/// Subjects come from the model: a line break or a link in one must not keep the
/// stale index alive.
#[test]
fn an_index_goes_whatever_the_entity_names_contain() {
    let bundle = Bundle::new("names");
    let access = GraphAccess::session("tester", "ws", "run-1");
    let mut claims = Vec::new();
    for subject in ["Deploy\nservice", "See [docs](index.md)"] {
        let store = GraphStore::open(&bundle.0).unwrap();
        claims.push(learn_about(&store, &access, subject));
    }
    // Reopened: the comparison works with records read back from the documents,
    // and with a file whose line ends an editor or Git converted.
    let index = bundle.0.join("working/session-run-1/index.md");
    let text = std::fs::read_to_string(&index).unwrap();
    std::fs::write(&index, text.replace('\n', "\r\n")).unwrap();
    let store = GraphStore::open(&bundle.0).unwrap();
    for claim in &claims {
        forget(&store, claim);
    }
    assert!(!index.exists());
}

#[test]
fn an_index_that_the_user_wrote_or_changed_stays() {
    let bundle = Bundle::new("own");
    let store = GraphStore::open(&bundle.0).unwrap();
    let access = GraphAccess::session("tester", "ws", "run-1");
    let claim = learn(&store, &access);
    let changed = "working/session-run-1/index.md";
    let changed_text = bundle.read(changed) + "\nCheck the VPN first.\n";
    let own = [
        (
            "working/notes/index.md",
            "# notes\n\n## Personal reminders\n",
        ),
        ("working/links/index.md", "# links\n\n* [a](a.md) - gone\n"),
        ("working/session-run-1/log.md", "# Änderungsprotokoll\n"),
        (changed, &changed_text),
    ];
    for (file, text) in own {
        let path = bundle.0.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    forget(&store, &claim);

    for (file, text) in own {
        assert_eq!(bundle.read(file), text, "{file}");
    }
}
