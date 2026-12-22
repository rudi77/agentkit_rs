//! What the inverted index for seed selection costs (issue #397): time to build
//! a snapshot, time of one commit on top of it, and heap size of the snapshot.
//!
//! Uses only the public API, so the same file also measures a revision without
//! the index. See the crate README for the opt-in release run.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agentkit_graph::store::GraphOp;
use agentkit_graph::{normalize, GraphEntity, GraphIndex, GraphLayer, GraphScope};

/// Counts live heap bytes. This binary holds a single test, so nothing else
/// allocates while it measures.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Entity `i`: a name with a word of its own, so the vocabulary grows with the
/// graph, and 14 description words from a vocabulary of 4,096.
fn entity(i: usize) -> GraphOp {
    let word = |n: usize| format!("w{:03x}ord", (n as u64).wrapping_mul(2_654_435_761) % 4096);
    let name = format!("Module{i} {}", word(i));
    let description: Vec<_> = (0..14).map(|k| word(i * 31 + k * 977)).collect();
    GraphOp::Entity(GraphEntity {
        id: format!("E-{}", i + 1),
        aliases: vec![normalize(&name)],
        canonical_name: name,
        entity_type: "component".into(),
        description: Some(description.join(" ")),
        layer: GraphLayer::Canonical,
        scope: GraphScope::workspace("ws"),
        promoted_from: None,
        created_revision: 1,
        updated_revision: 1,
        created_at: 0,
        extra: Default::default(),
    })
}

/// The same entity with a newer revision only.
fn touched(i: usize) -> GraphOp {
    let mut op = entity(i);
    if let GraphOp::Entity(e) = &mut op {
        e.updated_revision = 2;
    }
    op
}

fn median(runs: usize, mut run: impl FnMut() -> Duration) -> f64 {
    let mut times: Vec<_> = (0..runs).map(|_| run()).collect();
    times.sort_unstable();
    times[runs / 2].as_secs_f64() * 1000.0
}

#[test]
#[ignore = "manual release benchmark, see README"]
fn snapshot_cost_at_1k_10k_50k_entities() {
    println!("entities | build ms | commit new entity ms | commit same text ms | snapshot MiB");
    for size in [1_000, 10_000, 50_000] {
        let ops: Vec<_> = (0..size).map(entity).collect();
        let time = |base: &GraphIndex, ops: &[GraphOp]| {
            let start = Instant::now();
            let next = base.with_ops(ops, 2);
            let elapsed = start.elapsed();
            assert!(next.entity_count() >= size);
            elapsed
        };
        let empty = GraphIndex::default();
        let build = median(5, || time(&empty, &ops));
        let before = LIVE.load(Ordering::Relaxed);
        let index = empty.with_ops(&ops, 1);
        let bytes = LIVE.load(Ordering::Relaxed) - before;
        let new = [entity(size)];
        let commit_new = median(41, || time(&index, &new));
        let same = [touched(size / 2)];
        let commit_same = median(41, || time(&index, &same));
        println!(
            "{size:>8} | {build:>8.2} | {commit_new:>20.3} | {commit_same:>19.3} | {:>12.2}",
            bytes as f64 / (1024.0 * 1024.0)
        );
    }
}
