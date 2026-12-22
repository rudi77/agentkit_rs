//! The inverted index must select exactly the seeds a scan of all entities
//! would (issue #397). `scan` is that scan, kept here as the reference.

use std::collections::HashSet;

use agentkit_graph::maintain;
use agentkit_graph::model::{id_order, normalize, tokens, Actor};
use agentkit_graph::retrieval::{find_seeds, GraphQuery};
use agentkit_graph::store::GraphOp;
use agentkit_graph::{
    ClaimStatus, GraphClaim, GraphEntity, GraphIndex, GraphLayer, GraphScope, GraphTarget,
    GraphView,
};

/// Umlauts, inflected forms with a shared stem, words around the five-character
/// stem length, one-letter words, and `İ`, whose lowercase form splits when it
/// is normalized again.
#[rustfmt::skip]
const WORDS: [&str; 32] = [
    "Größe", "Größen", "GRÖSSE", "Änderung", "Änderungen", "Übertragung", "über", "Straße",
    "c", "C#", "C++", "a", "io", "MCP-Client", "client", "clients",
    "parallele", "parallelen", "Aufruf", "Aufrufe", "Session", "Sessions", "Sequenz", "abcd",
    "abcde", "abcdef", "abcdeg", "the", "İstanbul", "stanbul", "日本語", "v2.1",
];
const TYPES: [&str; 4] = ["component", "concept", "Session", "größe"];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn phrase(&mut self, min: usize, max: usize) -> String {
        let len = min + self.below(max - min + 1);
        let words: Vec<_> = (0..len).map(|_| WORDS[self.below(WORDS.len())]).collect();
        words.join(" ")
    }
}

fn targets() -> [GraphTarget; 3] {
    [
        GraphTarget::working(GraphScope::session("run-1")),
        GraphTarget::canonical(GraphScope::workspace("ws")),
        GraphTarget::working(GraphScope::session("hidden")),
    ]
}

fn views() -> [GraphView; 4] {
    let [session, workspace, hidden] = targets();
    [
        GraphView::new(vec![session.clone(), workspace.clone()]),
        GraphView::new(vec![workspace.clone(), session]),
        GraphView::new(vec![hidden, workspace]),
        GraphView::new(vec![]),
    ]
}

fn random_entity(rng: &mut Rng, id: String) -> GraphEntity {
    let canonical_name = rng.phrase(1, 3);
    let mut aliases = vec![normalize(&canonical_name)];
    match rng.below(6) {
        0 | 1 => aliases.push(normalize(&rng.phrase(1, 2))),
        // Spellings a hand-edited bundle can hold.
        2 => aliases.push(rng.phrase(1, 2)),
        3 => aliases.push(["", " c", "c ", "a  io", " "][rng.below(5)].to_string()),
        4 => aliases.clear(),
        _ => {}
    }
    let target = targets()[rng.below(3)].clone();
    GraphEntity {
        id,
        canonical_name,
        entity_type: TYPES[rng.below(TYPES.len())].to_string(),
        description: (rng.below(2) == 0).then(|| rng.phrase(1, 8)),
        aliases,
        layer: target.layer,
        scope: target.scope,
        promoted_from: None,
        created_revision: 1,
        updated_revision: 1,
        created_at: 0,
        extra: Default::default(),
    }
}

fn claim(id: String, subject: &GraphEntity, object: &GraphEntity) -> GraphClaim {
    GraphClaim {
        id,
        subject: subject.id.clone(),
        predicate: "uses".into(),
        object: object.id.clone(),
        layer: subject.layer,
        scope: subject.scope.clone(),
        status: match subject.layer {
            GraphLayer::Canonical => ClaimStatus::Confirmed,
            GraphLayer::Working => ClaimStatus::Observation,
        },
        confidence: 0.5,
        source_ids: Vec::new(),
        created_by: Actor::agent("test"),
        superseded_by: None,
        promoted_from: None,
        promoted_from_status: None,
        verified: Vec::new(),
        retracted: None,
        created_revision: 1,
        updated_revision: 1,
        created_at: 0,
    }
}

/// Exact tokens and their five-character stems.
fn token_sets(text: &str) -> (HashSet<String>, HashSet<String>) {
    let exact: HashSet<String> = tokens(text).into_iter().collect();
    let stems = exact.iter().map(|t| t.chars().take(5).collect()).collect();
    (exact, stems)
}

/// Reference: scores every visible entity against the question.
fn scan(index: &GraphIndex, view: &GraphView, query: &GraphQuery) -> Vec<String> {
    let needle = format!(" {} ", normalize(&query.text));
    let (query_exact, query_stems) = token_sets(&query.text);
    let mut scored = Vec::new();
    for entity in index.entities() {
        let Some(priority) = view.position(entity.layer, &entity.scope) else {
            continue;
        };
        let mut haystack = format!("{} {}", entity.canonical_name, entity.entity_type);
        for part in entity.aliases.iter().chain(&entity.description) {
            haystack.push(' ');
            haystack.push_str(part);
        }
        let (exact, stems) = token_sets(&haystack);
        let exact = exact.intersection(&query_exact).count();
        let stems = stems.intersection(&query_stems).count();
        let mut score = exact as f32 + 0.5 * stems.saturating_sub(exact) as f32;
        if entity
            .aliases
            .iter()
            .any(|a| !a.is_empty() && needle.contains(&format!(" {a} ")))
        {
            score += 3.0;
        }
        if score > 0.0 {
            scored.push((score, priority, entity.id.clone()));
        }
    }
    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| id_order(&a.2).cmp(&id_order(&b.2)))
    });
    let limit = query.max_entities.clamp(1, 6);
    scored.into_iter().take(limit).map(|s| s.2).collect()
}

/// Compares both paths over random questions; returns how many found a seed.
fn assert_same_seeds(index: &GraphIndex, rng: &mut Rng, context: &str) -> usize {
    let names: Vec<_> = index.entities().map(|e| e.canonical_name.clone()).collect();
    let mut found = 0;
    for _ in 0..8 {
        let mut text = rng.phrase(0, 6);
        if !names.is_empty() && rng.below(3) == 0 {
            text = format!("{text}, {}?", names[rng.below(names.len())]);
        }
        let mut query = GraphQuery::text(&text);
        query.max_entities = [0, 1, 3, 6, 20][rng.below(5)];
        for view in views() {
            let seeds = find_seeds(index, &view, &query);
            assert_eq!(seeds, scan(index, &view, &query), "{context}: {text:?}");
            found += usize::from(!seeds.is_empty());
        }
    }
    found
}

/// One random edit: a new entity, a changed one, a claim, or one of the
/// maintenance commands, which rebuild the graph.
fn edit(index: &GraphIndex, rng: &mut Rng, step: usize) -> GraphIndex {
    let revision = step as u64 + 1;
    let entities: Vec<_> = index.entities().cloned().collect();
    let rebuilt = |ops: Vec<GraphOp>| GraphIndex::default().with_ops(&ops, revision);
    if entities.len() < 2 || rng.below(3) == 0 {
        // Some IDs share their number, some have none: only the insertion
        // order separates those when they tie.
        let id = match rng.below(4) {
            0 => format!("X-{}", rng.below(4)),
            1 => format!("name{step}"),
            _ => format!("E-{step}"),
        };
        return index.with_ops(&[GraphOp::Entity(random_entity(rng, id))], revision);
    }
    let one = &entities[rng.below(entities.len())];
    let two = &entities[rng.below(entities.len())];
    match rng.below(7) {
        0 | 1 => {
            let changed = random_entity(rng, one.id.clone());
            index.with_ops(&[GraphOp::Entity(changed)], revision)
        }
        2 => {
            let mut changed = (**one).clone();
            changed.scope = two.scope.clone();
            changed.layer = two.layer;
            changed.updated_revision = revision;
            index.with_ops(&[GraphOp::Entity(changed)], revision)
        }
        3 => {
            let claim = claim(format!("C-{step}"), one, two);
            index.with_ops(&[GraphOp::Claim(claim)], revision)
        }
        4 => maintain::rename_entity(index, &one.id, &rng.phrase(1, 3), revision)
            .map_or_else(|_| index.clone(), rebuilt),
        5 => maintain::merge_entities(index, &one.id, &two.id, revision)
            .map_or_else(|_| index.clone(), rebuilt),
        _ => rebuilt(maintain::forget_entity(index, &one.id, revision).unwrap()),
    }
}

#[test]
fn index_selects_the_same_seeds_as_a_full_scan() {
    let mut found = 0;
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut index = GraphIndex::default();
        let mut snapshots = Vec::new();
        for step in 0..60 {
            index = edit(&index, &mut rng, step);
            found += assert_same_seeds(&index, &mut rng, &format!("graph {seed}, step {step}"));
            if step % 20 == 0 {
                snapshots.push(index.clone());
            }
        }
        // Later edits must not reach into a snapshot a reader still holds.
        for old in &snapshots {
            assert_same_seeds(old, &mut rng, &format!("graph {seed}, old snapshot"));
        }
    }
    assert!(found > 10_000, "only {found} questions found a seed");
}

/// Entities whose many aliases share their first words, one of them hidden and
/// one with an alias the question contains as a whole.
#[test]
fn many_aliases_with_shared_words_select_the_same_seeds() {
    let ops: Vec<_> = (0..4)
        .map(|n| {
            let mut entity = random_entity(&mut Rng(n + 1), format!("E-{n}"));
            entity.canonical_name = format!("Hub {n}");
            entity.aliases = (0..200)
                .map(|i| format!("first{} second{n}x{i}", i % 50))
                .collect();
            let target = targets()[n as usize % 3].clone();
            entity.layer = target.layer;
            entity.scope = target.scope;
            GraphOp::Entity(entity)
        })
        .collect();
    let index = GraphIndex::default().with_ops(&ops, 1);
    let first_words: Vec<_> = (0..50).map(|i| format!("first{i}")).collect();
    let first_words = first_words.join(" ");
    for text in [
        first_words.clone(),
        format!("{first_words} second1x49"),
        format!("{first_words} second2x49"),
    ] {
        let query = GraphQuery::text(&text);
        for view in views() {
            assert_eq!(
                find_seeds(&index, &view, &query),
                scan(&index, &view, &query),
                "{text:?}"
            );
        }
    }
    // The whole alias puts E-1 ahead of E-0, which wins the tie without it.
    let query = GraphQuery::text(&format!("{first_words} second1x49"));
    assert_eq!(find_seeds(&index, &views()[0], &query)[0], "E-1");
}

/// An alias can match as a whole although it shares no token with the question:
/// `İ` lowercases to `i` plus a combining dot, which splits the stored alias
/// when it is tokenized again.
#[test]
fn whole_alias_matches_without_a_shared_token() {
    let mut entity = random_entity(&mut Rng(7), "E-1".into());
    entity.canonical_name = "Port".into();
    entity.description = None;
    entity.aliases = vec![normalize("İzmir")];
    entity.layer = GraphLayer::Canonical;
    entity.scope = GraphScope::workspace("ws");
    let index = GraphIndex::default().with_ops(&[GraphOp::Entity(entity)], 1);
    let query = GraphQuery::text("Where is İzmir?");
    assert_eq!(find_seeds(&index, &views()[0], &query), ["E-1"]);
}
