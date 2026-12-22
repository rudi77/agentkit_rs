//! `agentkit graph …` — was der Mensch am Graphen tun kann, und nur er.

use std::path::{Path, PathBuf};

use agentkit_graph::cli::{dispatch, GraphCli};
use agentkit_graph::model::Actor;
use agentkit_graph::store::GraphStore;
use agentkit_graph::{
    trust, ClaimDraft, ClaimStatus, GraphAccess, GraphWriteCommand, SourceDraft, BUNDLE_INDEX,
};

struct Umgebung {
    wurzel: PathBuf,
    schluessel: String,
}

impl Umgebung {
    fn neu(name: &str) -> Self {
        let wurzel = std::env::temp_dir().join(format!("graph_cli_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wurzel);
        std::fs::create_dir_all(&wurzel).unwrap();
        Umgebung {
            wurzel,
            schluessel: trust::new_key(),
        }
    }
    fn projekt(&self) -> PathBuf {
        self.wurzel.join("projekt")
    }
    fn benutzer(&self) -> PathBuf {
        self.wurzel.join("benutzer")
    }

    /// Ruft das Verb auf; `antwort` ist, was der Mensch auf eine Rückfrage sagt.
    fn graph(&self, args: &[&str], antwort: bool) -> (Result<(), String>, String) {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let mut confirm = |_: &str| antwort;
        let mut out = Vec::new();
        let ergebnis = dispatch(
            &args,
            &mut GraphCli {
                project_dir: self.projekt(),
                user_dir: Some(self.benutzer()),
                human: Actor::human("dana"),
                owner_key: Some(self.schluessel.clone()),
                confirm: &mut confirm,
            },
            &mut out,
        );
        (ergebnis, String::from_utf8(out).unwrap())
    }

    fn ok(&self, args: &[&str]) -> String {
        let (ergebnis, ausgabe) = self.graph(args, true);
        ergebnis.unwrap_or_else(|e| panic!("{args:?}: {e}"));
        ausgabe
    }
}

impl Drop for Umgebung {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.wurzel);
    }
}

/// Belegte Aussage ins Projektwissen von `dir`; liefert die Claim-ID.
fn lerne(dir: &Path, s: &str, p: &str, o: &str) -> String {
    let store = GraphStore::open(dir).unwrap();
    let access = GraphAccess::project("agentkit", "s-1", &[]);
    let id = store
        .submit(
            GraphWriteCommand::RecordClaim(ClaimDraft::new(
                s,
                p,
                o,
                SourceDraft::new("test_run").excerpt("cargo test"),
            )),
            &access,
        )
        .unwrap()
        .claim_id
        .unwrap();
    store
        .submit(
            GraphWriteCommand::PromoteClaim {
                claim_id: id.clone(),
            },
            &access,
        )
        .unwrap();
    id
}

#[test]
fn status_list_und_show_zeigen_den_stand_ohne_etwas_anzulegen() {
    let u = Umgebung::neu("lesen");
    let leer = u.ok(&["status"]);
    assert!(leer.contains("noch nicht angelegt"), "{leer}");
    assert!(u.ok(&["list"]).contains("keine Aussagen"));
    assert!(!u.projekt().exists() && !u.benutzer().exists());

    let id = lerne(&u.projekt(), "ripgrep", "ersetzt", "grep");
    let status = u.ok(&["status"]);
    assert!(status.contains("1 Aussagen dauerhaft"), "{status}");
    assert!(status.contains("NICHT bestätigt"), "{status}");
    assert!(u.ok(&["list"]).contains("(ripgrep) --[ersetzt]--> (grep)"));
    let show = u.ok(&["show", &id]);
    assert!(
        show.contains("cargo test") && show.contains("test_run"),
        "{show}"
    );

    u.ok(&["promote", "--user", &id]);
    assert!(u.ok(&["list", "--user"]).contains("[u:C-1]"));
    assert!(u
        .ok(&["show", "u:C-1"])
        .contains("bestätigt von human:dana"));
}

#[test]
fn forget_loescht_endgueltig_und_nur_nach_rueckfrage() {
    let u = Umgebung::neu("forget");
    let bleibt = lerne(&u.projekt(), "ripgrep", "ersetzt", "grep");
    let weg = lerne(&u.projekt(), "Deploy", "braucht", "VPN");

    let (nein, _) = u.graph(&["forget", &weg], false);
    assert!(nein.is_err());
    assert_eq!(
        GraphStore::open_read_only(u.projekt())
            .unwrap()
            .claim_count(),
        2
    );

    u.ok(&["forget", &weg]);
    let index = GraphStore::open_read_only(u.projekt()).unwrap();
    assert!(index.claim(&weg).is_none());
    assert!(index.claim(&bleibt).is_some());
    // Mit der Aussage gehen ihre Quelle und ihre verwaisten Endpunkte.
    assert_eq!(index.source_count(), 1);
    assert_eq!(index.entity_count(), 2);
    assert!(u.ok(&["doctor"]).contains("Keine Auffälligkeiten"));
    assert!(u.graph(&["forget", "C-99"], true).0.is_err());
}

#[test]
fn merge_und_rename_pflegen_entities() {
    let u = Umgebung::neu("merge");
    lerne(&u.projekt(), "rg", "ersetzt", "grep");
    lerne(&u.projekt(), "ripgrep", "ersetzt", "grep");
    lerne(&u.projekt(), "ripgrep", "ist geschrieben in", "Rust");

    // E-1 = rg, E-3 = ripgrep.
    u.ok(&["merge", "E-1", "E-3"]);
    let index = GraphStore::open_read_only(u.projekt()).unwrap();
    assert!(index.entity("E-1").is_none());
    assert!(index
        .entity("E-3")
        .unwrap()
        .aliases
        .contains(&"rg".to_string()));
    // „rg ersetzt grep" und „ripgrep ersetzt grep" sind jetzt EINE Aussage
    // mit beiden Quellen.
    assert_eq!(index.claim_count(), 2);
    let ersetzt = index.claims().find(|c| c.predicate == "ersetzt").unwrap();
    assert_eq!(ersetzt.source_ids.len(), 2);
    assert_eq!(ersetzt.status, ClaimStatus::Confirmed);

    u.ok(&["rename", "E-3", "ripgrep", "(rg)"]);
    let index = GraphStore::open_read_only(u.projekt()).unwrap();
    let entity = index.entity("E-3").unwrap();
    assert_eq!(entity.canonical_name, "ripgrep (rg)");
    assert!(
        entity.aliases.contains(&"ripgrep".to_string()),
        "alter Name bleibt Alias"
    );
    assert!(u.ok(&["doctor"]).contains("Keine Auffälligkeiten"));

    // Nach dem Umbau schreibt ein neuer Store weiter, ohne eine ID doppelt zu vergeben.
    let neu = lerne(&u.projekt(), "fd", "ersetzt", "find");
    assert_eq!(
        GraphStore::open_read_only(u.projekt())
            .unwrap()
            .claim_count(),
        3
    );
    assert!(GraphStore::open_read_only(u.projekt())
        .unwrap()
        .claim(&neu)
        .is_some());
}

#[test]
fn doctor_meldet_reste_eines_abgebrochenen_commits() {
    let u = Umgebung::neu("doctor");
    lerne(&u.projekt(), "A", "nutzt", "B");
    std::fs::write(u.projekt().join("graph.lock"), "1").unwrap();
    let (ergebnis, ausgabe) = u.graph(&["doctor"], true);
    assert!(ergebnis.is_err());
    assert!(ausgabe.contains("graph.lock"), "{ausgabe}");
}

/// Ein Bundle, das der Benutzer selbst anlegt, trägt sein Zeichen; ein
/// fremdes erst nach `trust`.
#[test]
fn eigene_bundles_sind_gezeichnet_fremde_erst_nach_trust() {
    let u = Umgebung::neu("trust");
    // Fremd: liegt schon da, ohne Zeichen.
    lerne(&u.projekt(), "A", "nutzt", "B");
    assert!(!trust::is_signed(&u.projekt(), &u.schluessel));
    let ausgabe = u.ok(&["trust"]);
    assert!(ausgabe.contains("Bestätigt"), "{ausgabe}");
    assert!(trust::is_signed(&u.projekt(), &u.schluessel));
    assert!(u.ok(&["status"]).contains("(bestätigt)"));

    // Eigen: entsteht beim ersten Schreiben eines Stores mit Schlüssel.
    let eigen = u.wurzel.join("eigen");
    let store = GraphStore::open_lazy(&eigen)
        .unwrap()
        .with_owner_key(&u.schluessel);
    assert!(!eigen.exists());
    store
        .submit(
            GraphWriteCommand::RecordClaim(ClaimDraft::new(
                "A",
                "nutzt",
                "B",
                SourceDraft::new("test_run"),
            )),
            &GraphAccess::project("agentkit", "s", &[]),
        )
        .unwrap();
    assert!(eigen.join(BUNDLE_INDEX).exists());
    assert!(trust::is_signed(&eigen, &u.schluessel));
    assert!(!trust::is_signed(&eigen, &trust::new_key()));
}

#[test]
fn falsche_aufrufe_nennen_die_hilfe() {
    let u = Umgebung::neu("hilfe");
    for args in [&[][..], &["quatsch"], &["show"], &["promote", "C-1"]] {
        let (ergebnis, _) = u.graph(args, true);
        let fehler = ergebnis.unwrap_err();
        assert!(
            fehler.contains("agentkit graph status"),
            "{args:?}: {fehler}"
        );
    }
}

#[test]
fn doctor_reports_missing_root_index_without_repairing_it() {
    let env = Umgebung::neu("missing_index");
    let project = env.projekt();
    let claim = lerne(&project, "A", "uses", "B");
    let index = project.join(BUNDLE_INDEX);
    let backup = env.wurzel.join("backup");
    std::fs::rename(&index, &backup).unwrap();

    let (result, output) = env.graph(&["doctor"], true);
    assert!(result.is_err());
    assert!(output.contains(BUNDLE_INDEX), "{output}");
    assert!(output.contains("graph records"), "{output}");
    assert!(!index.exists());

    std::fs::rename(backup, index).unwrap();
    let snapshot = GraphStore::open_read_only(project).unwrap();
    assert!(snapshot.claim(&claim).is_some());
}

#[test]
fn doctor_allows_empty_layers_and_legacy_journals() {
    let env = Umgebung::neu("empty_layers");
    env.ok(&["doctor"]);
    assert!(!env.projekt().exists());
    let scope = env.projekt().join("working").join("session");
    std::fs::create_dir_all(&scope).unwrap();
    std::fs::write(scope.join(BUNDLE_INDEX), "Session").unwrap();
    std::fs::write(scope.join("log.md"), "Log").unwrap();
    std::fs::write(scope.join("notes.md"), "Notes").unwrap();
    let foreign = "---\ntype: thing\ntitle: Notes\n---\n\nNotes\n";
    std::fs::write(scope.join("foreign.md"), foreign).unwrap();
    std::fs::create_dir_all(env.benutzer()).unwrap();
    std::fs::write(env.benutzer().join(agentkit_graph::JOURNAL_FILE), "").unwrap();
    env.ok(&["doctor"]);
    assert!(!env.projekt().join(BUNDLE_INDEX).exists());
    assert!(!env.benutzer().join(BUNDLE_INDEX).exists());

    std::fs::write(scope.join("entity.md"), "").unwrap();
    let (result, output) = env.graph(&["doctor"], true);
    assert!(result.is_err());
    assert!(output.contains("entity.md"), "{output}");
}

#[test]
fn doctor_reports_a_file_in_place_of_the_bundle_directory() {
    let env = Umgebung::neu("invalid_directory");
    std::fs::write(env.projekt(), "File").unwrap();
    let (result, output) = env.graph(&["doctor"], true);
    assert!(result.is_err());
    assert!(output.contains("cannot inspect"), "{output}");
}

/// Two empty graph documents next to a healthy claim; returns their paths.
fn plant_empty_documents(project: &Path) -> (PathBuf, PathBuf) {
    let working = project.join("working").join("zz-scope");
    let canonical = project.join("canonical").join("zz-scope");
    std::fs::create_dir_all(&working).unwrap();
    std::fs::create_dir_all(&canonical).unwrap();
    let (one, two) = (working.join("one.md"), canonical.join("two.md"));
    std::fs::write(&one, "").unwrap();
    std::fs::write(&two, "").unwrap();
    (one, two)
}

#[test]
fn doctor_lists_every_unreadable_document_and_open_stays_strict() {
    let env = Umgebung::neu("list_broken");
    lerne(&env.projekt(), "A", "uses", "B");
    let (one, two) = plant_empty_documents(&env.projekt());

    let (result, output) = env.graph(&["doctor"], true);
    assert!(result.is_err());
    assert!(output.contains("one.md"), "{output}");
    assert!(output.contains("two.md"), "{output}");

    // Opening must still refuse the bundle; only `doctor --repair` may act.
    assert!(GraphStore::open_read_only(env.projekt()).is_err());
    assert!(one.exists() && two.exists());
}

/// A document cut off inside its frontmatter must not count as foreign
/// Markdown: its claims would vanish without a word and their IDs come back.
#[test]
fn a_document_cut_off_in_its_frontmatter_is_unreadable() {
    let env = Umgebung::neu("cut_off");
    lerne(&env.projekt(), "Dienst", "nutzt", "Redis");
    let mut documents = Vec::new();
    let mut dirs = vec![env.projekt()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if std::fs::read_to_string(&path).is_ok_and(|t| t.starts_with("---\ntype:")) {
                documents.push(path);
            }
        }
    }
    let document = documents.first().expect("a graph document");
    let whole = std::fs::read_to_string(document).unwrap();
    let end = whole.find("\n---\n").expect("end of the frontmatter");
    for cut in [1, 3, 4, 6, 9, end / 2, end] {
        let part = &whole[..cut];
        for text in [part.to_string(), part.replace('\n', "\r\n")] {
            std::fs::write(document, text).unwrap();
            let (result, output) = env.graph(&["doctor"], true);
            assert!(result.is_err(), "cut at {cut}: {output}");
            assert!(output.contains("cut off"), "cut at {cut}: {output}");
            assert!(GraphStore::open_read_only(env.projekt()).is_err(), "{cut}");
        }
    }
    std::fs::write(document, &whole).unwrap();

    // Foreign Markdown stays none of the graph's business.
    let foreign = document.with_file_name("notes.md");
    for text in ["---\n\nA rule first.\n", "---\ntitle: mine\n", "# Notes\n"] {
        std::fs::write(&foreign, text).unwrap();
        env.ok(&["doctor"]);
        assert!(GraphStore::open_read_only(env.projekt()).is_ok(), "{text}");
    }
}

#[test]
fn doctor_repair_quarantines_unreadable_documents_after_confirmation() {
    let env = Umgebung::neu("repair_broken");
    let claim = lerne(&env.projekt(), "A", "uses", "B");
    let (one, two) = plant_empty_documents(&env.projekt());
    // An earlier quarantine file must not be overwritten.
    let earlier = one.with_extension("md.broken");
    std::fs::write(&earlier, "earlier").unwrap();

    // Declined: nothing moves.
    let (result, _) = env.graph(&["doctor", "--repair"], false);
    assert!(result.is_err());
    assert!(one.exists() && two.exists());

    let output = env.ok(&["doctor", "--repair"]);
    assert!(output.contains("Quarantined"), "{output}");
    assert!(!one.exists() && !two.exists());
    assert_eq!(std::fs::read_to_string(&earlier).unwrap(), "earlier");
    assert!(one.with_extension("md.broken.2").exists());
    assert!(two.with_extension("md.broken").exists());

    let index = GraphStore::open_read_only(env.projekt()).unwrap();
    assert!(index.claim(&claim).is_some());
    assert!(env.ok(&["doctor"]).contains("Keine Auffälligkeiten"));
}

#[test]
fn doctor_repair_on_a_healthy_bundle_changes_nothing_and_asks_nothing() {
    let env = Umgebung::neu("repair_healthy");
    lerne(&env.projekt(), "A", "uses", "B");
    let (result, output) = env.graph(&["doctor", "--repair"], false);
    result.unwrap();
    assert!(output.contains("No unreadable documents"), "{output}");
    assert!(output.contains("Keine Auffälligkeiten"), "{output}");
}

#[test]
fn doctor_repair_ignores_a_directory_without_bundle_index() {
    let env = Umgebung::neu("repair_no_index");
    let (one, two) = plant_empty_documents(&env.projekt());
    // Doctor itself may still report the missing index; only the repair is checked.
    let (_, output) = env.graph(&["doctor", "--repair"], false);
    assert!(output.contains("No unreadable documents"), "{output}");
    assert!(one.exists() && two.exists());
}

#[test]
fn repair_only_moves_confirmed_documents_that_are_still_broken() {
    let env = Umgebung::neu("repair_race");
    lerne(&env.projekt(), "A", "uses", "B");
    let (one, two) = plant_empty_documents(&env.projekt());
    let late = one.with_file_name("late.md");
    let mut confirm = |question: &str| {
        assert!(question.contains("one.md") && question.contains("two.md"));
        std::fs::write(&one, "Repaired while waiting for confirmation").unwrap();
        std::fs::write(&late, "").unwrap();
        true
    };
    let mut out = Vec::new();
    let result = dispatch(
        &["doctor".into(), "--repair".into()],
        &mut GraphCli {
            project_dir: env.projekt(),
            user_dir: None,
            human: Actor::human("dana"),
            owner_key: Some(env.schluessel.clone()),
            confirm: &mut confirm,
        },
        &mut out,
    );
    assert!(one.exists() && late.exists());
    assert!(two.with_extension("md.broken").exists());
    assert!(result.is_err());
    assert!(String::from_utf8(out).unwrap().contains("late.md"));
}

fn entity_named(dir: &Path, name: &str) -> String {
    GraphStore::open_read_only(dir)
        .unwrap()
        .entities()
        .find(|e| e.canonical_name == name)
        .unwrap_or_else(|| panic!("no entity '{name}'"))
        .id
        .clone()
}

#[test]
fn forget_entity_dry_run_lists_what_goes_and_changes_nothing() {
    let u = Umgebung::neu("forget_entity_dry");
    let needs = lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let uses = lerne(&u.projekt(), "VPN", "uses", "WireGuard");
    let stays = lerne(&u.projekt(), "Deploy", "uses", "Ansible");
    let vpn = entity_named(&u.projekt(), "VPN");

    // A dry run asks nothing: with "no" as the answer it still succeeds.
    for args in [["forget", &vpn, "--dry-run"], ["forget", "--dry-run", &vpn]] {
        let (result, listing) = u.graph(&args, false);
        result.unwrap();
        assert!(listing.contains("nothing changed"), "{listing}");
        assert!(listing.contains("Claims (2):"), "{listing}");
        assert!(listing.contains(&format!("[{needs}]")), "{listing}");
        assert!(listing.contains(&format!("[{uses}]")), "{listing}");
        assert!(!listing.contains(&format!("[{stays}]")), "{listing}");
        // VPN itself and WireGuard, which hangs only on it; Deploy stays.
        assert!(listing.contains("Entities (2):"), "{listing}");
        assert!(listing.contains(&format!("[{vpn}] VPN")), "{listing}");
        assert!(listing.contains("WireGuard"), "{listing}");
    }
    let index = GraphStore::open_read_only(u.projekt()).unwrap();
    assert_eq!(index.claim_count(), 3);
    assert_eq!(index.entity_count(), 4);
}

#[test]
fn forget_entity_deletes_it_with_its_claims_only_after_confirmation() {
    let u = Umgebung::neu("forget_entity");
    let needs = lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let stays = lerne(&u.projekt(), "Deploy", "uses", "Ansible");
    let vpn = entity_named(&u.projekt(), "VPN");

    let (no, _) = u.graph(&["forget", &vpn], false);
    assert!(no.is_err());
    assert_eq!(
        GraphStore::open_read_only(u.projekt())
            .unwrap()
            .claim_count(),
        2
    );

    // The question names what goes before anything is deleted.
    let mut question = String::new();
    let mut confirm = |q: &str| {
        question = q.to_string();
        true
    };
    let mut out = Vec::new();
    dispatch(
        &["forget".to_string(), vpn.clone()],
        &mut GraphCli {
            project_dir: u.projekt(),
            user_dir: Some(u.benutzer()),
            human: Actor::human("dana"),
            owner_key: Some(u.schluessel.clone()),
            confirm: &mut confirm,
        },
        &mut out,
    )
    .unwrap();
    assert!(question.contains(&format!("[{needs}]")), "{question}");
    assert!(question.contains("PERMANENTLY"), "{question}");

    let index = GraphStore::open_read_only(u.projekt()).unwrap();
    assert!(index.entity(&vpn).is_none());
    assert!(index.claim(&needs).is_none());
    assert!(index.claim(&stays).is_some());
    assert_eq!(index.source_count(), 1);
    assert!(u.ok(&["doctor"]).contains("Keine Auffälligkeiten"));
}

#[test]
fn forget_entity_reaches_the_user_bundle_with_the_prefix() {
    let u = Umgebung::neu("forget_entity_user");
    let id = lerne(&u.projekt(), "ripgrep", "replaces", "grep");
    u.ok(&["promote", "--user", &id]);
    let grep = format!("u:{}", entity_named(&u.benutzer(), "grep"));

    let listing = u.ok(&["forget", &grep, "--dry-run"]);
    assert!(listing.contains("[u:C-1]"), "{listing}");
    assert!(listing.contains(&format!("[{grep}] grep")), "{listing}");

    u.ok(&["forget", &grep]);
    let user = GraphStore::open_read_only(u.benutzer()).unwrap();
    assert_eq!(user.claim_count(), 0);
    assert_eq!(user.entity_count(), 0);
    // The project bundle is untouched.
    assert_eq!(
        GraphStore::open_read_only(u.projekt())
            .unwrap()
            .claim_count(),
        1
    );
}

#[test]
fn forget_of_an_unknown_id_names_both_kinds() {
    let u = Umgebung::neu("forget_unknown");
    lerne(&u.projekt(), "ripgrep", "replaces", "grep");
    let (result, _) = u.graph(&["forget", "E-99", "--dry-run"], true);
    let err = result.unwrap_err();
    assert!(err.contains("no claim or entity 'E-99'"), "{err}");
}

#[test]
fn forget_entity_lists_the_sources_that_go() {
    let u = Umgebung::neu("forget_entity_sources");
    lerne(&u.projekt(), "Deploy", "needs", "VPN");
    lerne(&u.projekt(), "VPN", "uses", "WireGuard");
    lerne(&u.projekt(), "Deploy", "uses", "Ansible");
    let vpn = entity_named(&u.projekt(), "VPN");

    let listing = u.ok(&["forget", &vpn, "--dry-run"]);
    // Each claim has its own source; the two on VPN go, the third stays.
    assert!(listing.contains("Sources (2):"), "{listing}");
    assert!(listing.contains("test_run"), "{listing}");
}

#[test]
fn forget_shows_control_characters_from_the_graph_escaped() {
    let u = Umgebung::neu("forget_escape");
    lerne(&u.projekt(), "Deploy", "needs\u{1b}[2K", "VPN\u{202e}");
    let vpn = entity_named(&u.projekt(), "VPN\u{202e}");

    let listing = u.ok(&["forget", &vpn, "--dry-run"]);
    assert!(!listing.contains('\u{1b}'), "{listing:?}");
    assert!(!listing.contains('\u{202e}'), "{listing:?}");
    assert!(listing.contains("\\u{1b}[2K"), "{listing}");
    assert!(listing.contains("VPN\\u{202e}"), "{listing}");
}

#[test]
fn forget_shows_unicode_separators_and_the_arabic_letter_mark_escaped() {
    let u = Umgebung::neu("forget_separators");
    lerne(
        &u.projekt(),
        "Deploy",
        "needs\u{2028}x",
        "VPN\u{61c}\u{2029}x",
    );
    let vpn = entity_named(&u.projekt(), "VPN\u{61c}\u{2029}x");

    let listing = u.ok(&["forget", &vpn, "--dry-run"]);
    assert!(
        !listing.contains(['\u{61c}', '\u{2028}', '\u{2029}']),
        "{listing:?}"
    );
    assert!(listing.contains("needs\\u{2028}x"), "{listing}");
    assert!(listing.contains("VPN\\u{61c}\\u{2029}x"), "{listing}");
}

#[test]
fn forget_deletes_nothing_when_the_graph_changed_during_the_question() {
    let u = Umgebung::neu("forget_race");
    lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let vpn = entity_named(&u.projekt(), "VPN");
    let projekt = u.projekt();

    // While the human reads the question, another writer adds a claim on VPN.
    let mut confirm = |_: &str| {
        lerne(&projekt, "VPN", "uses", "WireGuard");
        true
    };
    let mut out = Vec::new();
    let result = dispatch(
        &["forget".to_string(), vpn.clone()],
        &mut GraphCli {
            project_dir: u.projekt(),
            user_dir: Some(u.benutzer()),
            human: Actor::human("dana"),
            owner_key: Some(u.schluessel.clone()),
            confirm: &mut confirm,
        },
        &mut out,
    );
    let err = result.unwrap_err();
    assert!(err.contains("the graph changed"), "{err}");
    let index = GraphStore::open_read_only(u.projekt()).unwrap();
    assert!(index.entity(&vpn).is_some());
    assert_eq!(index.claim_count(), 2);
}

#[test]
fn forget_still_deletes_when_only_unrelated_records_changed() {
    let u = Umgebung::neu("forget_unrelated");
    lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let vpn = entity_named(&u.projekt(), "VPN");
    let projekt = u.projekt();

    let mut confirm = |_: &str| {
        lerne(&projekt, "ripgrep", "replaces", "grep");
        true
    };
    let mut out = Vec::new();
    dispatch(
        &["forget".to_string(), vpn.clone()],
        &mut GraphCli {
            project_dir: u.projekt(),
            user_dir: Some(u.benutzer()),
            human: Actor::human("dana"),
            owner_key: Some(u.schluessel.clone()),
            confirm: &mut confirm,
        },
        &mut out,
    )
    .unwrap();
    let index = GraphStore::open_read_only(u.projekt()).unwrap();
    assert!(index.entity(&vpn).is_none());
    assert_eq!(index.claim_count(), 1);
}

/// Runs the verb and returns every text it asked the human to confirm.
fn questions(u: &Umgebung, args: &[&str]) -> String {
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    let mut asked = String::new();
    let _ = dispatch(
        &args,
        &mut GraphCli {
            project_dir: u.projekt(),
            user_dir: Some(u.benutzer()),
            human: Actor::human("dana"),
            owner_key: None,
            confirm: &mut |question| {
                asked.push_str(question);
                false
            },
        },
        &mut Vec::new(),
    );
    asked
}

#[test]
fn every_verb_shows_control_characters_from_the_graph_escaped() {
    let u = Umgebung::neu("verbs_escape");
    let claim = lerne(
        &u.projekt(),
        "Deploy\u{1b}[2K",
        "needs\u{1b}[1A",
        "VPN\u{202e}",
    );
    let deploy = entity_named(&u.projekt(), "Deploy\u{1b}[2K");
    let vpn = entity_named(&u.projekt(), "VPN\u{202e}");

    for text in [
        u.ok(&["list"]),
        u.ok(&["show", &claim]),
        questions(&u, &["promote", "--user", &claim]),
        questions(&u, &["merge", &deploy, &vpn]),
        questions(&u, &["rename", &deploy, "Deploy"]),
        u.ok(&["rename", &deploy, "Deploy"]),
    ] {
        assert!(!text.contains(['\u{1b}', '\u{202e}']), "{text:?}");
        assert!(text.contains("Deploy\\u{1b}[2K"), "{text}");
    }
}

/// The excerpt of a source is free text from a tool or a document.
#[test]
fn show_escapes_the_excerpt_of_a_source() {
    let u = Umgebung::neu("show_excerpt");
    let claim = GraphStore::open(u.projekt())
        .unwrap()
        .submit(
            GraphWriteCommand::RecordClaim(ClaimDraft::new(
                "Deploy",
                "needs",
                "VPN",
                SourceDraft::new("test_run").excerpt("ok\u{1b}[8mhidden"),
            )),
            &GraphAccess::project("agentkit", "s-1", &[]),
        )
        .unwrap()
        .claim_id
        .unwrap();

    let shown = u.ok(&["show", &claim]);
    assert!(shown.contains("ok\\u{1b}[8mhidden"), "{shown:?}");
    assert!(!shown.contains('\u{1b}'), "{shown:?}");
}

/// A bundle rewrite deletes only documents of the graph, never the user's own
/// Markdown, wherever it lies in the bundle.
#[test]
fn forget_keeps_foreign_markdown_in_the_bundle() {
    let u = Umgebung::neu("foreign_markdown");
    let claim = lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let scope = u.projekt().join("canonical/workspace-project");
    let document = scope.join("deploy.md");
    assert!(document.exists());
    let notes = [
        (u.projekt().join("notes.md"), "# My note\n"),
        (
            scope.join("todo.md"),
            "---\ntitle: Todo\n---\n\nCheck the VPN.\n",
        ),
    ];
    for (path, text) in &notes {
        std::fs::write(path, text).unwrap();
    }

    u.ok(&["forget", &claim]);

    assert!(!document.exists());
    for (path, text) in &notes {
        assert_eq!(std::fs::read_to_string(path).unwrap(), *text);
    }
}

#[test]
fn errors_show_control_characters_of_an_id_escaped() {
    let u = Umgebung::neu("id_escape");
    lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let id = "C-9\u{1b}[2K\u{202e}";
    for args in [
        &["show", id][..],
        &["forget", id],
        &["merge", id, "E-1"],
        &["rename", id, "Name"],
        &["promote", "--user", id],
    ] {
        let error = u.graph(args, true).0.unwrap_err();
        assert!(!error.contains(['\u{1b}', '\u{202e}']), "{error:?}");
        assert!(error.contains("C-9\\u{1b}[2K\\u{202e}"), "{error}");
    }
}

/// An imported claim keeps the ID that its document names, and the receipt of a
/// promotion that finds it already there repeats that ID.
#[test]
fn a_promotion_receipt_shows_an_imported_id_escaped() {
    let u = Umgebung::neu("receipt_escape");
    let claim = lerne(&u.projekt(), "Deploy", "needs", "VPN");
    u.ok(&["promote", "--user", &claim]);
    let scope = agentkit_graph::model::GraphScope::user();
    let document = u
        .benutzer()
        .join(format!("canonical/{}-{}/deploy.md", scope.kind, scope.id));
    let text = std::fs::read_to_string(&document).unwrap();
    assert!(text.contains("id: C-1\n"), "{text}");
    std::fs::write(
        &document,
        text.replace("id: C-1\n", "id: \"C-1\\u001b[2K\"\n"),
    )
    .unwrap();

    let receipt = u.ok(&["promote", "--user", &claim]);
    assert!(receipt.contains("already there"), "{receipt:?}");
    assert!(receipt.contains("\\u{1b}[2K"), "{receipt:?}");
    assert!(!receipt.contains('\u{1b}'), "{receipt:?}");
}

/// A document that became unreadable while the bundle was open may contain the
/// record to delete. `forget` must not report success and keep it.
#[test]
fn a_rewrite_changes_nothing_when_a_document_cannot_be_read() {
    let u = Umgebung::neu("unreadable_document");
    let claim = lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let store = GraphStore::open(u.projekt()).unwrap();
    let scope = u.projekt().join("canonical/workspace-project");
    let (deploy, vpn) = (scope.join("deploy.md"), scope.join("vpn.md"));
    let before = std::fs::read_to_string(&vpn).unwrap();
    std::fs::write(&deploy, "---\nagentkit: [\n---\n").unwrap();

    let error = store
        .rewrite(|index, revision| agentkit_graph::maintain::forget_claim(index, &claim, revision))
        .unwrap_err()
        .to_string();

    assert!(error.contains("nothing changed"), "{error}");
    assert!(error.contains("deploy.md"), "{error}");
    assert!(deploy.exists());
    assert_eq!(std::fs::read_to_string(&vpn).unwrap(), before);
    assert!(store.snapshot().claim(&claim).is_some());
}

/// A document of the graph never overwrites the user's own file of that name,
/// neither when it is new nor after a rename.
#[test]
fn a_document_does_not_overwrite_a_note_of_the_same_name() {
    let u = Umgebung::neu("note_name");
    lerne(&u.projekt(), "Deploy", "needs", "VPN");
    let deploy = entity_named(&u.projekt(), "Deploy");
    let working = u.projekt().join("working/session-s-1/todo.md");
    let canonical = u.projekt().join("canonical/workspace-project/todo.md");
    for note in [&working, &canonical] {
        std::fs::create_dir_all(note.parent().unwrap()).unwrap();
        std::fs::write(note, "# My todo\n").unwrap();
    }

    let renamed = u.graph(&["rename", &deploy, "Todo"], true).0.unwrap_err();
    assert!(renamed.contains("todo.md"), "{renamed}");
    let recorded = GraphStore::open(u.projekt())
        .unwrap()
        .submit(
            GraphWriteCommand::RecordClaim(ClaimDraft::new(
                "Todo",
                "needs",
                "Time",
                SourceDraft::new("test_run"),
            )),
            &GraphAccess::project("agentkit", "s-1", &[]),
        )
        .unwrap_err()
        .to_string();
    assert!(recorded.contains("todo.md"), "{recorded}");

    for note in [&working, &canonical] {
        assert_eq!(std::fs::read_to_string(note).unwrap(), "# My todo\n");
    }
    entity_named(&u.projekt(), "Deploy");
    assert_eq!(
        GraphStore::open_read_only(u.projekt())
            .unwrap()
            .claim_count(),
        1
    );
}

/// The migration keeps the old journal when the new bundle could not be opened.
#[test]
fn a_migration_next_to_broken_markdown_keeps_the_journal() {
    let u = Umgebung::neu("migration_broken");
    std::fs::create_dir_all(u.projekt()).unwrap();
    let journal = u.projekt().join("graph.jsonl");
    let line = r#"{"schema_version":"1","revision":1,"at":1690000000000,"op":{"record":"entity","id":"E-1","canonical_name":"Deploy","entity_type":"thing","aliases":["deploy"],"layer":"working","scope":{"kind":"session","id":"old"},"created_revision":1,"updated_revision":1,"created_at":1690000000000}}"#;
    std::fs::write(&journal, format!("{line}\n")).unwrap();
    let note = u.projekt().join("note.md");
    std::fs::write(&note, "---\ntitle: [\n---\n").unwrap();

    assert!(GraphStore::open(u.projekt()).is_err());
    assert!(journal.exists() && !u.projekt().join(BUNDLE_INDEX).exists());

    std::fs::remove_file(&note).unwrap();
    let store = GraphStore::open(u.projekt()).unwrap();
    assert_eq!(store.snapshot().entity_count(), 1);
    assert!(!journal.exists());
}
