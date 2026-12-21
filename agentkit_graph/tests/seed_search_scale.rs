//! Cost of `retrieval::search` on large synthetic graphs (issue #317).
//!
//! `find_seeds` scans every entity and builds a fresh haystack and token
//! set for each visible one. Measure it separately to see how much of
//! end-to-end search latency an inverted index could address.
//!
//! One `with_ops` call avoids rebuilding the snapshot on each write.
//!
//! See the crate README for the opt-in release run. Timing never gates CI.

use std::time::{Duration, Instant};

use agentkit_graph::model::Actor;
use agentkit_graph::retrieval::{self, GraphQuery};
use agentkit_graph::store::GraphOp;
use agentkit_graph::{
    normalize, ClaimStatus, GraphClaim, GraphEntity, GraphIndex, GraphLayer, GraphScope,
    GraphSource, GraphTarget, GraphView,
};

const SIZES: [usize; 3] = [1_000, 10_000, 50_000];
const QUERIES: usize = 100;
const THRESHOLD: Duration = Duration::from_millis(50);

/// Deterministic xorshift64, so every run builds the same graph.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// 4,096 made-up words of three syllables each. Many share their first five
/// characters, so the stem match of the overlap score gets real work.
fn vocabulary() -> Vec<String> {
    const SYLLABLES: [&str; 16] = [
        "ka", "to", "ri", "men", "sel", "dor", "pa", "lu", "ven", "tri", "mo", "sa", "ber", "gal",
        "nix", "quo",
    ];
    let mut words = Vec::with_capacity(4096);
    for a in SYLLABLES {
        for b in SYLLABLES {
            for c in SYLLABLES {
                words.push(format!("{a}{b}{c}"));
            }
        }
    }
    words
}

fn phrase(rng: &mut Rng, vocab: &[String], len: usize) -> String {
    (0..len)
        .map(|_| vocab[rng.below(vocab.len())].as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// About 60% workspace, 30% current session and 10% hidden session.
/// A fixed seed keeps the smaller graphs' entities in each larger one.
fn graph(entities: usize, vocab: &[String]) -> (GraphIndex, GraphView) {
    const TYPES: [&str; 7] = [
        "component",
        "concept",
        "file",
        "tool",
        "error",
        "test",
        "decision",
    ];
    const PREDICATES: [&str; 6] = [
        "uses",
        "causes",
        "depends on",
        "is part of",
        "fixes",
        "shown in",
    ];
    let workspace = GraphScope::workspace("ws");
    let session = GraphScope::session("run-1");
    let other = GraphScope::session("run-0");
    let view = GraphView::new(vec![
        GraphTarget::working(session.clone()),
        GraphTarget::canonical(workspace.clone()),
    ]);
    let actor = Actor::agent("bench");
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut ops = Vec::with_capacity(entities * 3 + 1);
    ops.push(GraphOp::Source(GraphSource {
        id: "S-1".into(),
        source_type: "test_run".into(),
        agent_id: Some(actor.clone()),
        run_id: None,
        tool_call_id: None,
        artifact_uri: None,
        excerpt: None,
        content_hash: "synthetic".into(),
        created_revision: 1,
        created_at: 0,
    }));
    let mut canonical = Vec::new();
    let mut homes = Vec::with_capacity(entities);

    for i in 0..entities {
        let words = 2 + rng.below(2);
        let name = capitalized(&phrase(&mut rng, vocab, words));
        let mut aliases = vec![normalize(&name)];
        if rng.below(3) == 0 {
            aliases.push(normalize(&phrase(&mut rng, vocab, 1)));
        }
        let description = if rng.below(10) < 7 {
            let len = 8 + rng.below(13);
            Some(capitalized(&phrase(&mut rng, vocab, len)))
        } else {
            None
        };
        let (layer, scope) = match rng.below(10) {
            0..=5 => (GraphLayer::Canonical, workspace.clone()),
            6..=8 => (GraphLayer::Working, session.clone()),
            _ => (GraphLayer::Working, other.clone()),
        };
        if layer == GraphLayer::Canonical {
            canonical.push(i);
        }
        let revision = i as u64 + 1;
        ops.push(GraphOp::Entity(GraphEntity {
            id: format!("E-{}", i + 1),
            canonical_name: name,
            entity_type: TYPES[rng.below(TYPES.len())].to_string(),
            description,
            aliases,
            layer,
            scope: scope.clone(),
            promoted_from: None,
            created_revision: revision,
            updated_revision: revision,
            created_at: 0,
            extra: Default::default(),
        }));
        homes.push((layer, scope));
    }

    for (i, (layer, scope)) in homes.into_iter().enumerate() {
        let status = match layer {
            GraphLayer::Canonical => ClaimStatus::Confirmed,
            GraphLayer::Working => ClaimStatus::Observation,
        };
        for k in 0..2 {
            // Both sessions can refer to workspace entities without crossing scopes.
            let object = canonical[rng.below(canonical.len())];
            let revision = (entities + 2 * i + k) as u64 + 1;
            ops.push(GraphOp::Claim(GraphClaim {
                id: format!("C-{}", 2 * i + k + 1),
                subject: format!("E-{}", i + 1),
                predicate: PREDICATES[rng.below(PREDICATES.len())].to_string(),
                object: format!("E-{}", object + 1),
                layer,
                scope: scope.clone(),
                status,
                confidence: 0.5 + (rng.below(50) as f32) / 100.0,
                source_ids: vec!["S-1".to_string()],
                created_by: actor.clone(),
                superseded_by: None,
                promoted_from: None,
                promoted_from_status: None,
                verified: Vec::new(),
                retracted: None,
                created_revision: revision,
                updated_revision: revision,
                created_at: 0,
            }));
        }
    }

    let revision = (3 * entities) as u64;
    let index = GraphIndex::default().with_ops(&ops, revision);
    assert_eq!(index.entity_count(), entities);
    assert_eq!(index.claim_count(), 2 * entities);
    (index, view)
}

/// Use the same questions at every size. Every fourth adds a visible name
/// to the 6–14 filler and vocabulary words to exercise whole-alias matches.
fn questions(index: &GraphIndex, view: &GraphView, vocab: &[String]) -> Vec<GraphQuery> {
    const FILLER: [&str; 12] = [
        "what", "does", "the", "how", "is", "why", "with", "and", "in", "of", "we", "about",
    ];
    let names: Vec<_> = index
        .entities()
        .take(SIZES[0])
        .filter(|e| view.sees(e.layer, &e.scope))
        .map(|e| e.canonical_name.as_str())
        .collect();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    (0..QUERIES)
        .map(|q| {
            let len = 6 + rng.below(9);
            let mut words: Vec<_> = (0..len)
                .map(|_| {
                    if rng.below(2) == 0 {
                        FILLER[rng.below(FILLER.len())]
                    } else {
                        &vocab[rng.below(vocab.len())]
                    }
                })
                .collect();
            if q % 4 == 0 {
                let at = rng.below(words.len());
                words.insert(at, names[rng.below(names.len())]);
            }
            let mut text = capitalized(&words.join(" "));
            text.push('?');
            GraphQuery::text(&text)
        })
        .collect()
}

/// Nearest-rank percentiles. Keep the comparison at full timer precision.
fn percentiles(samples: &mut [Duration]) -> (Duration, Duration) {
    samples.sort_unstable();
    let at = |p: usize| samples[(p * samples.len()).div_ceil(100) - 1];
    (at(50), at(95))
}

#[test]
fn nearest_rank_uses_the_95th_sample_of_100() {
    let mut times: Vec<_> = (1..=100).rev().map(Duration::from_millis).collect();
    assert_eq!(
        percentiles(&mut times),
        (Duration::from_millis(50), Duration::from_millis(95))
    );
}

#[test]
fn named_query_finds_seeds_and_claims() {
    let vocab = vocabulary();
    let (index, view) = graph(SIZES[0], &vocab);
    let query = &questions(&index, &view, &vocab)[0];
    let seeds = retrieval::find_seeds(&index, &view, query);
    let result = retrieval::search(&index, &view, query);
    assert!(!result.is_empty());
    assert_eq!(result.seeds, seeds);
}

#[test]
#[ignore = "manual release benchmark, see README"]
fn search_cost_at_1k_10k_50k_entities() {
    if cfg!(debug_assertions) {
        eprintln!("Skipping timing in debug builds. Run the benchmark with --release.");
        return;
    }
    let vocab = vocabulary();
    println!("entities | find_seeds p50 / p95 | search p50 / p95 ({QUERIES} queries, ms)");
    for size in SIZES {
        let (index, view) = graph(size, &vocab);
        let queries = questions(&index, &view, &vocab);
        for query in &queries[..5] {
            std::hint::black_box(retrieval::search(&index, &view, query));
        }

        let mut search_times = Vec::with_capacity(QUERIES);
        let mut seed_times = Vec::with_capacity(QUERIES);
        let mut hits = 0;
        for query in &queries {
            let start = Instant::now();
            let result = retrieval::search(&index, &view, query);
            search_times.push(start.elapsed());

            let start = Instant::now();
            let seeds = retrieval::find_seeds(&index, &view, query);
            seed_times.push(start.elapsed());

            assert_eq!(result.seeds, seeds);
            assert!(seeds.len() <= 6);
            if !result.is_empty() {
                hits += 1;
            }
        }
        assert!(hits > QUERIES / 2, "only {hits} queries returned claims");
        let (seed_p50, seed_p95) = percentiles(&mut seed_times);
        let (search_p50, search_p95) = percentiles(&mut search_times);
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        println!(
            "{size:>8} | {:>8.2} / {:>8.2} | {:>7.2} / {:>7.2}",
            ms(seed_p50),
            ms(seed_p95),
            ms(search_p50),
            ms(search_p95),
        );
        if size == 10_000 {
            println!(
                "10k search p95 exceeds {THRESHOLD:?}: {}",
                search_p95 > THRESHOLD
            );
        }
    }
}
