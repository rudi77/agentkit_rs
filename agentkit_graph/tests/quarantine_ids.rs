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

/// Every ID in the front matter counts, wherever it stands in the YAML, and the
/// file name counts in addition. The text below the front matter does not,
/// unless the end of the front matter is damaged too.
#[test]
fn all_ids_of_a_quarantined_document_are_reserved() {
    let cases = [
        ("a", "---\nid: E-7\n---\n", "E-8"),
        ("b", "---\nid: E-7 # original\n---\n", "E-8"),
        ("c", "---\n- {id: E-7, kind: x}\n---\n", "E-8"),
        ("d", "---\nsources: [\"E-6\",'E-7']\n---\n", "E-8"),
        ("client-e7", "---\nid: C-3\nsubject: E-1\n---\n", "E-8"),
        ("f", "---\nid: EP-1\n---\n\nSee E-9000000.\n", "E-3"),
        ("g", "---\nid: EP-1\n--\n\nSee E-7.\n", "E-8"),
        ("h", "---\nid: XE-7\nname: E-7-x\n---\n", "E-3"),
    ];
    for (name, text, expected) in cases {
        let bundle = Bundle::new(&format!("scan_{name}"));
        bundle.learn("Deploy", "Ansible");
        let dir = bundle.document("deploy").parent().unwrap().to_path_buf();
        std::fs::write(dir.join(format!("{name}.md.broken")), text).unwrap();
        bundle.learn("Prod", "Linux");
        assert_eq!(bundle.id("Prod"), expected, "{name}: {text}");
    }
}

/// The same name recorded again gets another file, so renaming back works.
#[test]
fn the_path_of_a_quarantined_document_stays_free() {
    let bundle = Bundle::new("path");
    bundle.learn("Deploy", "Ansible");
    let document = bundle.document("ansible");
    let broken = quarantine(&document);
    bundle.learn("Ansible", "Python");
    bundle.learn("Prod", "Linux");
    assert!(!document.exists());

    std::fs::rename(&broken, &document).unwrap();
    let expected = ["Ansible -> Python", "Deploy -> Ansible", "Prod -> Linux"];
    assert_eq!(bundle.claims(), expected);
    bundle.learn("Backup", "Tape");
    assert_eq!(
        bundle.claims()[1..],
        ["Backup -> Tape", expected[1], expected[2]]
    );
}

/// The scan runs again when an open store reloads: the other writer below is
/// done before the quarantined document appears.
#[test]
fn an_open_store_scans_again_when_it_reloads() {
    let bundle = Bundle::new("reload");
    bundle.learn("Deploy", "Ansible");
    let store = GraphStore::open(&bundle.0).unwrap();
    bundle.learn("Prod", "Linux");
    let dir = bundle.document("deploy").parent().unwrap().to_path_buf();
    std::fs::write(dir.join("other.md.broken"), "---\nid: E-50\n---\n").unwrap();
    bundle.learn_with(&store, "Backup", "Tape");
    assert_eq!(bundle.id("Backup"), "E-51");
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

/// Every document and index file below `dir` with its content, sorted.
fn documents(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(documents(&path));
        } else if path.file_name().unwrap().to_string_lossy().contains(".md") {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            found.push((path, text));
        }
    }
    found.sort();
    found
}

/// Recording `subject uses object` is refused because of the user's own file,
/// and no document changes.
fn assert_refused(bundle: &Bundle, subject: &str, object: &str) {
    let before = documents(&bundle.0);
    let draft = ClaimDraft::new(subject, "uses", object, SourceDraft::new("test_run"));
    let err = GraphStore::open(&bundle.0)
        .unwrap()
        .submit(
            GraphWriteCommand::RecordClaim(draft),
            &GraphAccess::session("tester", "ws", "s1"),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a graph document"), "{err}");
    assert_eq!(documents(&bundle.0), before);
}

/// The entity lies at another path since the quarantine, and the user has put
/// an own note at its original one.
#[test]
fn an_own_note_at_the_path_of_a_quarantined_document_is_not_overwritten() {
    for keep_broken in [true, false] {
        let bundle = Bundle::new(&format!("note_{keep_broken}"));
        bundle.learn("Foo", "Bar");
        let document = bundle.document("foo");
        let broken = quarantine(&document);
        bundle.learn("Foo", "Baz");
        if !keep_broken {
            std::fs::remove_file(&broken).unwrap();
        }
        std::fs::write(&document, "# My own note\n").unwrap();

        assert_refused(&bundle, "Foo", "Qux");

        // Moved away as the message says, the same claim is recorded.
        std::fs::rename(&document, document.with_file_name("note.md")).unwrap();
        bundle.learn("Foo", "Qux");
        assert_eq!(bundle.claims(), ["Foo -> Baz", "Foo -> Qux"]);
    }
}

/// `Foo E3` needs the file in which `Foo` lies since the quarantine, so `Foo`
/// has to go back to its original path, where the note is.
#[test]
fn an_own_note_is_not_overwritten_by_a_displaced_record_either() {
    let bundle = Bundle::new("note_displaced");
    bundle.learn("Foo", "Bar");
    let document = bundle.document("foo");
    let broken = quarantine(&document);
    bundle.learn("Foo", "Baz");
    assert!(document.with_file_name("foo-e3.md").exists());
    std::fs::remove_file(&broken).unwrap();
    std::fs::write(&document, "# My own note\n").unwrap();

    assert_refused(&bundle, "Foo E3", "Qux");
}

/// `Foo` in `foo-e3.md` since a quarantine that has ended, and the store opened
/// before the user puts `text` at `foo.md`.
fn note_beside_an_open_store(name: &str, text: &str) -> (Bundle, GraphStore, PathBuf) {
    let bundle = Bundle::new(name);
    bundle.learn("Foo", "Bar");
    let document = bundle.document("foo");
    let broken = quarantine(&document);
    bundle.learn("Foo", "Baz");
    std::fs::remove_file(broken).unwrap();
    let store = GraphStore::open(&bundle.0).unwrap();
    std::fs::write(&document, text).unwrap();
    (bundle, store, document)
}

/// Opening the graph with this file fails, but the store is open already.
#[test]
fn an_unreadable_file_at_the_target_ends_the_commit() {
    let text = "---\ntitle: a\ntitle: b\n---\n\nMy note\n";
    let (bundle, store, document) = note_beside_an_open_store("unreadable", text);
    let before = documents(&bundle.0);

    let draft = ClaimDraft::new("Foo", "uses", "Qux", SourceDraft::new("test_run"));
    let access = GraphAccess::session("tester", "ws", "s1");
    let err = store
        .submit(GraphWriteCommand::RecordClaim(draft), &access)
        .unwrap_err()
        .to_string();

    assert!(err.contains("nothing changed"), "{err}");
    assert!(err.contains("foo.md"), "{err}");
    assert_eq!(documents(&bundle.0), before);
    assert_eq!(std::fs::read_to_string(document).unwrap(), text);
}

/// The layout names `foo.md` as the old path of `Foo`. A promotion must not
/// delete what the user has put there, readable or not.
#[test]
fn a_promotion_does_not_delete_an_own_note() {
    for (name, text) in [
        ("promote_note", "# My own note\n"),
        ("promote_unreadable", "---\ntitle: a\ntitle: b\n---\n"),
    ] {
        let (_bundle, store, document) = note_beside_an_open_store(name, text);
        let claim_id = store.snapshot().claims().next().unwrap().id.clone();
        let access = GraphAccess::session("tester", "ws", "s1");

        store
            .submit(GraphWriteCommand::PromoteClaim { claim_id }, &access)
            .unwrap();

        assert_eq!(std::fs::read_to_string(document).unwrap(), text, "{name}");
    }
}
