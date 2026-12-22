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

/// A claim about `Foo`, recorded while its first document was in quarantine: it
/// lies in `foo-e<n>.md`. The quarantined document is deleted afterwards, so
/// the name `foo.md` is free again.
fn learn_during_a_quarantine(bundle: &Bundle, access: &GraphAccess) -> String {
    learn_about(&GraphStore::open(&bundle.0).unwrap(), access, "Foo");
    let document = bundle.0.join("working/session-run-1/foo.md");
    let broken = document.with_extension("md.broken");
    std::fs::rename(&document, &broken).unwrap();
    let claim = learn_about(&GraphStore::open(&bundle.0).unwrap(), access, "Foo");
    assert!(!document.exists());
    assert!(bundle
        .read("working/session-run-1/index.md")
        .contains("foo-e"));
    std::fs::remove_file(broken).unwrap();
    claim
}

#[test]
fn forgetting_a_claim_recorded_during_a_quarantine_removes_the_index() {
    let bundle = Bundle::new("quarantine_forget");
    let access = GraphAccess::session("tester", "ws", "run-1");
    let claim = learn_during_a_quarantine(&bundle, &access);

    forget(&GraphStore::open(&bundle.0).unwrap(), &claim);

    assert!(!bundle.exists("working/session-run-1/index.md"));
    assert!(!bundle.read("working/index.md").contains("session-run-1"));
}

/// Promotion moves the document. The one with the suffix is the old copy and
/// goes with the index.
#[test]
fn promoting_a_claim_recorded_during_a_quarantine_removes_the_index() {
    let bundle = Bundle::new("quarantine_promote");
    let access = GraphAccess::session("tester", "ws", "run-1");
    let claim_id = learn_during_a_quarantine(&bundle, &access);

    GraphStore::open(&bundle.0)
        .unwrap()
        .submit(
            GraphWriteCommand::PromoteClaim {
                claim_id: claim_id.clone(),
            },
            &access,
        )
        .unwrap();

    let left: Vec<_> = std::fs::read_dir(bundle.0.join("working/session-run-1"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(bundle
        .read("canonical/workspace-ws/foo.md")
        .contains(&claim_id));
}

/// Another commit after the quarantine has written the index anew, with the
/// name without the suffix.
#[test]
fn an_index_written_after_the_quarantine_is_removed_too() {
    let bundle = Bundle::new("quarantine_index");
    let access = GraphAccess::session("tester", "ws", "run-1");
    learn_during_a_quarantine(&bundle, &access);
    learn_about(&GraphStore::open(&bundle.0).unwrap(), &access, "Bar");
    let index = "working/session-run-1/index.md";
    assert!(bundle.read(index).contains("(foo.md)"));

    // In one rewrite: the scope is emptied while `Foo` is still in `foo-e<n>.md`.
    let store = GraphStore::open(&bundle.0).unwrap();
    let snapshot = store.snapshot();
    let vpn = snapshot.entities().find(|e| e.canonical_name == "VPN");
    let vpn = vpn.unwrap().id.clone();
    store
        .rewrite(|state, revision| agentkit_graph::maintain::forget_entity(state, &vpn, revision))
        .unwrap();

    assert!(!bundle.exists(index));
}

/// The user has moved the graph's document and put an own file in the scope
/// under the name it has now. Neither a promotion nor a deletion touches it.
#[test]
fn a_moved_document_costs_no_personal_file_of_the_same_name() {
    for promote in [true, false] {
        let bundle = Bundle::new(&format!("moved_{promote}"));
        let access = GraphAccess::session("tester", "ws", "run-1");
        let store = GraphStore::open(&bundle.0).unwrap();
        let claim_id = learn_about(&store, &access, "Foo");
        drop(store);
        let scope = bundle.0.join("working/session-run-1");
        std::fs::create_dir(scope.join("archive")).unwrap();
        std::fs::rename(scope.join("foo.md"), scope.join("archive/notes.md")).unwrap();
        std::fs::write(scope.join("notes.md"), "# Personal\n").unwrap();

        let store = GraphStore::open(&bundle.0).unwrap();
        if promote {
            store
                .submit(GraphWriteCommand::PromoteClaim { claim_id }, &access)
                .unwrap();
        } else {
            forget(&store, &claim_id);
        }

        let text = bundle.read("working/session-run-1/notes.md");
        assert_eq!(text, "# Personal\n");
    }
}

/// A document the user has renamed, with its link in the index: the index is
/// edited by hand and stays.
#[test]
fn a_renamed_document_with_an_edited_index_keeps_the_index() {
    let bundle = Bundle::new("renamed");
    let access = GraphAccess::session("tester", "ws", "run-1");
    let claim = learn_about(&GraphStore::open(&bundle.0).unwrap(), &access, "Foo");
    let scope = bundle.0.join("working/session-run-1");
    std::fs::rename(scope.join("foo.md"), scope.join("personal.md")).unwrap();
    let index = "working/session-run-1/index.md";
    let text = bundle.read(index).replace("(foo.md)", "(personal.md)");
    std::fs::write(bundle.0.join(index), &text).unwrap();

    forget(&GraphStore::open(&bundle.0).unwrap(), &claim);

    assert_eq!(bundle.read(index), text);
}

/// A pipe at the free name is never opened: reading it would block for ever,
/// with the commit lock held.
#[cfg(unix)]
#[test]
fn a_pipe_at_the_free_name_blocks_nothing() {
    for promote in [true, false] {
        let bundle = Bundle::new(&format!("pipe_{promote}"));
        let access = GraphAccess::session("tester", "ws", "run-1");
        let claim_id = learn_during_a_quarantine(&bundle, &access);
        let pipe = bundle.0.join("working/session-run-1/foo.md");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());

        let store = GraphStore::open(&bundle.0).unwrap();
        if promote {
            store
                .submit(GraphWriteCommand::PromoteClaim { claim_id }, &access)
                .unwrap();
        } else {
            forget(&store, &claim_id);
        }

        assert!(!bundle.exists("working/session-run-1/index.md"));
        assert!(std::fs::symlink_metadata(&pipe).is_ok());
    }
}

/// The user's own lines keep the index also after a quarantine.
#[test]
fn an_index_changed_by_the_user_stays_after_a_quarantine() {
    let bundle = Bundle::new("quarantine_own");
    let access = GraphAccess::session("tester", "ws", "run-1");
    let claim = learn_during_a_quarantine(&bundle, &access);
    let index = "working/session-run-1/index.md";
    let text = bundle.read(index) + "\nCheck the VPN first.\n";
    std::fs::write(bundle.0.join(index), &text).unwrap();

    forget(&GraphStore::open(&bundle.0).unwrap(), &claim);

    assert_eq!(bundle.read(index), text);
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
