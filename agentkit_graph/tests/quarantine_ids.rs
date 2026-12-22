//! IDs of quarantined documents stay taken: a new record never takes over what
//! other documents still refer to, and renaming the file back restores it.

use std::path::{Path, PathBuf};

use agentkit_graph::store::GraphStore;
use agentkit_graph::{ClaimDraft, GraphAccess, GraphWriteCommand, SourceDraft};

struct Bundle(PathBuf);

impl Bundle {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "graph_quarantine_ids_{name}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Bundle(dir)
    }

    /// Records `subject uses object` with a freshly opened store.
    fn learn(&self, subject: &str, object: &str) {
        self.learn_with(&GraphStore::open(&self.0).unwrap(), subject, object);
    }

    fn learn_with(&self, store: &GraphStore, subject: &str, object: &str) {
        let draft = ClaimDraft::new(subject, "uses", object, SourceDraft::new("test_run"));
        store
            .submit(
                GraphWriteCommand::RecordClaim(draft),
                &GraphAccess::session("tester", "ws", "s1"),
            )
            .unwrap();
    }

    /// The document of the entity named `slug`.
    fn document(&self, slug: &str) -> PathBuf {
        fn find(dir: &Path, file: &str) -> Option<PathBuf> {
            std::fs::read_dir(dir).unwrap().flatten().find_map(|e| {
                let path = e.path();
                if path.is_dir() {
                    find(&path, file)
                } else {
                    path.ends_with(file).then_some(path)
                }
            })
        }
        find(&self.0, &format!("{slug}.md")).unwrap()
    }

    /// Every claim as "subject -> object" by name, sorted; `?` = missing.
    fn claims(&self) -> Vec<String> {
        let index = GraphStore::open_read_only(&self.0).unwrap();
        let name = |id: &str| {
            index
                .entity(id)
                .map_or("?".to_string(), |e| e.canonical_name.clone())
        };
        let mut claims: Vec<String> = index
            .claims()
            .map(|c| format!("{} -> {}", name(&c.subject), name(&c.object)))
            .collect();
        claims.sort();
        claims
    }

    fn id(&self, name: &str) -> String {
        let index = GraphStore::open_read_only(&self.0).unwrap();
        let entity = index.entities().find(|e| e.canonical_name == name);
        entity.unwrap().id.clone()
    }
}

impl Drop for Bundle {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What `graph doctor --repair` does to one document.
fn quarantine(document: &Path) -> PathBuf {
    let target = document.with_extension("md.broken");
    std::fs::rename(document, &target).unwrap();
    target
}

#[test]
fn a_restored_document_gets_its_records_back() {
    let bundle = Bundle::new("restore");
    bundle.learn("Deploy", "Ansible");
    bundle.learn("Ansible", "Python");
    let document = bundle.document("ansible");
    let text = std::fs::read_to_string(&document).unwrap();
    // Damaged so that YAML no longer parses; the IDs are still readable.
    std::fs::write(&document, text.replacen("---\n", "---\n\"broken\n", 1)).unwrap();
    assert!(GraphStore::open_read_only(&bundle.0).is_err());
    let broken = quarantine(&document);

    bundle.learn("Prod", "Linux");
    assert_eq!(bundle.claims(), ["Deploy -> ?", "Prod -> Linux"]);

    std::fs::write(&broken, &text).unwrap();
    std::fs::rename(&broken, &document).unwrap();
    assert_eq!(
        bundle.claims(),
        ["Ansible -> Python", "Deploy -> Ansible", "Prod -> Linux"]
    );
}

/// The file says nothing, but a claim still refers to the entity.
#[test]
fn a_dangling_reference_keeps_its_id() {
    let bundle = Bundle::new("dangling");
    bundle.learn("Deploy", "Ansible");
    std::fs::remove_file(bundle.document("ansible")).unwrap();
    bundle.learn("Prod", "Linux");
    assert_eq!(bundle.claims(), ["Deploy -> ?", "Prod -> Linux"]);
}

/// An emptied document: nothing refers to it, only its file name has the ID.
/// Unreadable content never stops the store.
#[test]
fn the_file_name_counts_when_the_content_is_gone() {
    let bundle = Bundle::new("name");
    bundle.learn("Deploy", "Ansible");
    let dir = bundle.document("deploy").parent().unwrap().to_path_buf();
    std::fs::write(dir.join("client-e7.md.broken.2"), [0xff, 0xfe, 0]).unwrap();
    std::fs::write(dir.join("other.md.broken"), "").unwrap();
    std::fs::write(dir.join("huge.md.broken"), "id: E-18446744073709551615\n").unwrap();
    std::fs::create_dir(dir.join("folder.md.broken")).unwrap();
    bundle.learn("Prod", "Linux");
    assert_eq!(bundle.id("Prod"), "E-8");
}

/// A store that is already open notices a quarantine by another process.
#[test]
fn an_open_store_does_not_reuse_the_ids_either() {
    let bundle = Bundle::new("open");
    bundle.learn("Deploy", "Ansible");
    let store = GraphStore::open(&bundle.0).unwrap();
    quarantine(&bundle.document("ansible"));
    bundle.learn("Prod", "Linux");
    bundle.learn_with(&store, "Backup", "Tape");
    assert_eq!(
        bundle.claims(),
        ["Backup -> Tape", "Deploy -> ?", "Prod -> Linux"]
    );
}
