//! `maintain::forget_entity` — an entity leaves the graph with every claim
//! about it, and nothing it leaves behind points into the void.

use std::collections::HashSet;

use agentkit_graph::maintain::forget_entity;
use agentkit_graph::store::GraphStore;
use agentkit_graph::{ClaimDraft, GraphAccess, GraphError, GraphWriteCommand, SourceDraft};

/// Records and promotes a claim with its own source; returns the claim ID.
fn learn(store: &GraphStore, access: &GraphAccess, s: &str, p: &str, o: &str) -> String {
    let id = store
        .submit(
            GraphWriteCommand::RecordClaim(ClaimDraft::new(
                s,
                p,
                o,
                SourceDraft::new("test_run").excerpt(&format!("{s} {p} {o}")),
            )),
            access,
        )
        .unwrap()
        .claim_id
        .unwrap();
    store
        .submit(
            GraphWriteCommand::PromoteClaim {
                claim_id: id.clone(),
            },
            access,
        )
        .unwrap();
    id
}

fn entity_id(store: &GraphStore, name: &str) -> String {
    store
        .snapshot()
        .entities()
        .find(|e| e.canonical_name == name)
        .unwrap_or_else(|| panic!("no entity '{name}'"))
        .id
        .clone()
}

#[test]
fn forget_entity_takes_its_claims_sources_and_orphaned_neighbours() {
    let store = GraphStore::in_memory();
    let access = GraphAccess::project("agentkit", "s-1", &[]);
    let as_object = learn(&store, &access, "Deploy", "needs", "VPN");
    let as_subject = learn(&store, &access, "VPN", "uses", "WireGuard");
    let unrelated = learn(&store, &access, "Deploy", "uses", "Ansible");
    let vpn = entity_id(&store, "VPN");

    store
        .rewrite(|index, revision| forget_entity(index, &vpn, revision))
        .unwrap();

    let index = store.snapshot();
    assert!(index.entity(&vpn).is_none());
    assert!(index.claim(&as_object).is_none());
    assert!(index.claim(&as_subject).is_none());
    assert!(index.claim(&unrelated).is_some());
    // WireGuard hung only on the VPN; Deploy still has a claim.
    let names: HashSet<String> = index.entities().map(|e| e.canonical_name.clone()).collect();
    assert_eq!(
        names,
        HashSet::from(["Deploy".to_string(), "Ansible".to_string()])
    );
    // Only the source of the remaining claim stays.
    let kept: HashSet<&str> = index
        .claims()
        .flat_map(|c| c.source_ids.iter().map(String::as_str))
        .collect();
    let present: HashSet<&str> = index.sources().map(|s| s.id.as_str()).collect();
    assert_eq!(present, kept);
    assert_eq!(index.source_count(), 1);
}

#[test]
fn forget_entity_unlinks_successor_references_to_its_claims() {
    let store = GraphStore::in_memory();
    let access = GraphAccess::session("tester", "ws", "run-1");
    let old = learn(&store, &access, "Client", "connects through", "Proxy");
    let new = learn(&store, &access, "Client", "connects through", "VPN");
    assert_eq!(
        store
            .snapshot()
            .claim(&old)
            .unwrap()
            .superseded_by
            .as_deref(),
        Some(new.as_str())
    );
    let vpn = entity_id(&store, "VPN");

    store
        .rewrite(|index, revision| forget_entity(index, &vpn, revision))
        .unwrap();

    let index = store.snapshot();
    assert!(index.claim(&new).is_none());
    // The older claim stays as evidence but no longer names a missing successor.
    assert_eq!(index.claim(&old).unwrap().superseded_by, None);
}

#[test]
fn forget_entity_of_an_unknown_id_changes_nothing() {
    let store = GraphStore::in_memory();
    let access = GraphAccess::project("agentkit", "s-1", &[]);
    learn(&store, &access, "ripgrep", "replaces", "grep");
    let before = store.snapshot().revision();

    let err = store
        .rewrite(|index, revision| forget_entity(index, "E-99", revision))
        .unwrap_err();
    assert!(matches!(err, GraphError::NotFound(_)), "{err}");
    assert_eq!(store.snapshot().revision(), before);
    assert_eq!(store.snapshot().claim_count(), 1);
}
