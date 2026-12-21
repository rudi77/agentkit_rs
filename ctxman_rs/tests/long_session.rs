//! Render cost and snapshot growth over a long session (issue #316).
//!
//! Evicted and compacted segments keep their content (Spec I3: a state change,
//! no data loss), so every snapshot carries the whole history. Every render
//! plans over all segments and canonically serializes the request. This test
//! drives a synthetic 500-turn coding session through [`ContextSession`] the
//! way a host does (render per model call, Minor GC on Soft, Major GC on Hard)
//! and records, per 100-turn window:
//!
//! - render time of the turn-advancing render (median, p95, max),
//! - GC time, Minor-only runs and Major-plus-Minor runs apart,
//! - size of the turn-advancing request (canonical JSON, before that turn's GC),
//! - snapshot size as `save_to_file` writes it (pretty JSON), and the time to
//!   serialize it,
//! - how much of the snapshot is content that no ctxman path reads any more
//!   (`content` of evicted and compacted segments), and the snapshot size if
//!   that content were dropped.
//!
//! Retention semantics stay as they are; the numbers and the recommendation
//! are in the README section "Long sessions: render cost and snapshot growth".
//! The assertions pin only deterministic facts (bounded request, growing
//! snapshot, lossless round trip), never wall-clock times.
//!
//! Run with `--release -- --nocapture` to see the numbers.

use std::time::{Duration, Instant};

use ctxman::compaction::{CompactionModel, CompactionRequest, CompactionResult};
use ctxman::domain::{PolicyConfig, RenderScope, Role, SegmentState};
use ctxman::gc::GcLevel;
use ctxman::promotion::VecPromotionSink;
use ctxman::{
    AppendRequest, ContextSession, CtxmanError, CtxmanServices, RenderOptions, SessionSnapshot,
    StaticSegmentSpec,
};
use serde_json::Value;

/// Model calls of the scenario (issue #316: 500 turns).
const TURNS: usize = 500;

/// Width of one reporting window.
const WINDOW: usize = 100;

/// Budget of the scenario. Small enough that the session crosses Soft and
/// Hard regularly, so TTL eviction, externalization and compaction all run.
const BUDGET: u32 = 16_000;

/// agentkit's `tool_result` TTL (`TOOL_RESULT_TTL` in agentkit's
/// `src/context.rs`), so the live set matches a real coding session.
const TOOL_RESULT_TTL: u32 = 12;

/// Offline compaction model: a short fixed-shape summary, no facts.
struct FakeSummarizer;

impl CompactionModel for FakeSummarizer {
    fn summarize(&self, request: &CompactionRequest) -> Result<CompactionResult, CtxmanError> {
        if request.prompt_template_id == "fact-extraction-v1" {
            return Ok(CompactionResult {
                summary: String::new(),
            });
        }
        Ok(CompactionResult {
            summary: format!(
                "Summary of {} segments: files read, tests run, changes made.",
                request.window.len()
            ),
        })
    }
}

fn policy() -> PolicyConfig {
    let mut policy = PolicyConfig::default_policy();
    policy.budget_tokens = BUDGET;
    policy.tokenizer = "heuristic".to_string();
    if let Some(kind) = policy.kinds.get_mut("tool_result") {
        kind.ttl_turns = Some(TOOL_RESULT_TTL);
    }
    policy
}

fn services() -> CtxmanServices {
    CtxmanServices {
        compaction_model: Some(Box::new(FakeSummarizer)),
        promotion_sink: Some(Box::new(VecPromotionSink::new())),
        clock: Box::new(|| 0),
        ..Default::default()
    }
}

/// Tool output of one turn: about 800 tokens, every sixth turn about 3,000
/// (above the externalization threshold of 2,000, so it goes to the blob store).
/// Turns 60 to 79 of every hundred read larger files (about 1,600 tokens):
/// the live set then outgrows Hard and the Major GC compacts.
fn tool_output(turn: usize) -> String {
    let line = format!("fn item_{turn:03}() -> u32 {{ {turn} }} // body of file_{turn:03}.rs\n");
    let lines = if turn % 6 == 0 {
        210
    } else if (60..80).contains(&(turn % 100)) {
        HEAVY_LINES
    } else {
        56
    };
    line.repeat(lines)
}

/// Lines of a tool output in the heavy phase.
const HEAVY_LINES: usize = 115;

/// Segments one model call adds: every tenth turn a user message, every
/// third an assistant note, and always one `read_file` round trip.
fn turn_segments(turn: usize) -> Vec<AppendRequest> {
    let mut requests = Vec::new();
    if turn % 10 == 0 {
        requests.push(AppendRequest::inline(
            "user_msg",
            Some(Role::User),
            &format!("Step {turn}: fix the next failing test and keep the API stable. ").repeat(6),
        ));
    }
    if turn % 3 == 0 {
        requests.push(AppendRequest::inline(
            "assistant_msg",
            Some(Role::Assistant),
            &format!("Turn {turn}: reading the next file before changing it. ").repeat(3),
        ));
    }
    let call_id = format!("call_{turn:03}");
    requests.push(AppendRequest {
        tool_call_id: Some(call_id.clone()),
        source: Some("read_file".to_string()),
        ..AppendRequest::inline(
            "tool_call",
            Some(Role::Assistant),
            &format!("{{\"path\":\"src/file_{turn:03}.rs\"}}"),
        )
    });
    requests.push(AppendRequest {
        tool_call_id: Some(call_id),
        source: Some("read_file".to_string()),
        ..AppendRequest::inline("tool_result", Some(Role::Tool), &tool_output(turn))
    });
    requests
}

fn opts(turn_advance: bool) -> RenderOptions {
    RenderOptions {
        provider: "anthropic".to_string(),
        scope: RenderScope::Path,
        turn_advance,
    }
}

/// Snapshot as `save_to_file` writes it.
fn snapshot_json(session: &ContextSession) -> String {
    serde_json::to_string_pretty(&session.snapshot()).unwrap()
}

/// Bytes of `content` that no ctxman path reads any more: evicted and
/// compacted segments (render, ref expansion, compaction windows and the
/// terminal promotion only read live and externalized segments).
fn dead_content_bytes(session: &ContextSession) -> usize {
    session
        .segments()
        .iter()
        .filter(|s| matches!(s.state(), SegmentState::Evicted | SegmentState::Compacted))
        .filter_map(|s| s.content())
        .map(str::len)
        .sum()
}

/// Snapshot size if the content of evicted and compacted segments were
/// dropped. Computed on a JSON copy; the session itself is untouched.
fn snapshot_without_dead_content(session: &ContextSession) -> (usize, SessionSnapshot) {
    let mut value = serde_json::to_value(session.snapshot()).unwrap();
    for segment in value["segments"].as_array_mut().unwrap() {
        let state = segment["state"].as_str().unwrap().to_string();
        if state == "evicted" || state == "compacted" {
            segment["content"] = Value::Null;
        }
    }
    let json = serde_json::to_string_pretty(&value).unwrap();
    let snapshot: SessionSnapshot = serde_json::from_str(&json).unwrap();
    (json.len(), snapshot)
}

#[derive(Default)]
struct Window {
    render: Vec<Duration>,
    minor_gc_time: Vec<Duration>,
    major_gc_time: Vec<Duration>,
    request_bytes: Vec<usize>,
    minor_gc: usize,
    major_gc: usize,
}

struct Checkpoint {
    turn: usize,
    render_median: Duration,
    render_p95: Duration,
    render_max: Duration,
    minor_gc_median: Duration,
    major_gc_median: Duration,
    request_max: usize,
    segments: usize,
    live: usize,
    externalized: usize,
    evicted: usize,
    compacted: usize,
    snapshot_bytes: usize,
    snapshot_serialize: Duration,
    dead_bytes: usize,
    snapshot_without_dead: usize,
    minor_gc: usize,
    major_gc: usize,
}

fn percentile(sorted: &[Duration], pct: usize) -> Duration {
    let index = (sorted.len() * pct).div_ceil(100).saturating_sub(1);
    sorted[index.min(sorted.len() - 1)]
}

fn median(mut times: Vec<Duration>) -> Duration {
    if times.is_empty() {
        return Duration::ZERO;
    }
    times.sort();
    percentile(&times, 50)
}

fn count(session: &ContextSession, state: SegmentState) -> usize {
    session
        .segments()
        .iter()
        .filter(|s| s.state() == state)
        .count()
}

/// Runs the scenario and returns one checkpoint per window plus the session.
fn run_session() -> (Vec<Checkpoint>, ContextSession) {
    let mut session = ContextSession::new(policy(), services());
    session
        .bump_static_epoch(vec![StaticSegmentSpec {
            kind: "system_prompt".to_string(),
            role: Some(Role::System),
            content: "You are a coding agent. Read files, change them, run the tests.\n".repeat(60),
            source: Some("core".to_string()),
        }])
        .unwrap();

    let mut checkpoints = Vec::new();
    let mut window = Window::default();
    for turn in 1..=TURNS {
        session.append_segments(turn_segments(turn)).unwrap();

        let started = Instant::now();
        let out = session.render(opts(true)).unwrap();
        window.render.push(started.elapsed());
        window.request_bytes.push(out.canonical_json.len());

        // A plain host: run the recommended GC at once, Major then Minor, and
        // send the request rendered before it. agentkit differs (issue #315):
        // it batches TTL-only evictions at Soft and renders again after a GC
        // that moved something, so it sends at most the size recorded here.
        let started = Instant::now();
        match out.recommended_gc {
            Some(GcLevel::Minor) => {
                session.run_minor_gc().unwrap();
                window.minor_gc_time.push(started.elapsed());
                window.minor_gc += 1;
            }
            Some(GcLevel::Major) => {
                session.run_major_gc().unwrap();
                session.run_minor_gc().unwrap();
                window.major_gc_time.push(started.elapsed());
                window.major_gc += 1;
            }
            None => {}
        }
        session.drain_events();

        if turn % WINDOW == 0 {
            let started = Instant::now();
            let snapshot = snapshot_json(&session);
            let snapshot_serialize = started.elapsed();
            let (without_dead, _) = snapshot_without_dead_content(&session);
            let mut render = std::mem::take(&mut window.render);
            render.sort();
            checkpoints.push(Checkpoint {
                turn,
                render_median: percentile(&render, 50),
                render_p95: percentile(&render, 95),
                render_max: *render.last().unwrap(),
                minor_gc_median: median(std::mem::take(&mut window.minor_gc_time)),
                major_gc_median: median(std::mem::take(&mut window.major_gc_time)),
                request_max: window.request_bytes.iter().copied().max().unwrap(),
                segments: session.segments().len(),
                live: count(&session, SegmentState::Live),
                externalized: count(&session, SegmentState::Externalized),
                evicted: count(&session, SegmentState::Evicted),
                compacted: count(&session, SegmentState::Compacted),
                snapshot_bytes: snapshot.len(),
                snapshot_serialize,
                dead_bytes: dead_content_bytes(&session),
                snapshot_without_dead: without_dead,
                minor_gc: window.minor_gc,
                major_gc: window.major_gc,
            });
            window = Window::default();
        }
    }
    (checkpoints, session)
}

fn print_table(checkpoints: &[Checkpoint]) {
    println!(
        "turn | render median/p95/max (us) | Minor GC median (us) | Major+Minor GC median (us) | request max (B) | segments live/ext/evicted/compacted \
         | snapshot (B) | serialize (ms) | dead content (B) | snapshot without dead (B) | minor/major GC"
    );
    for c in checkpoints {
        println!(
            "{} | {}/{}/{} | {} | {} | {} | {} {}/{}/{}/{} | {} | {:.2} | {} | {} | {}/{}",
            c.turn,
            c.render_median.as_micros(),
            c.render_p95.as_micros(),
            c.render_max.as_micros(),
            c.minor_gc_median.as_micros(),
            c.major_gc_median.as_micros(),
            c.request_max,
            c.segments,
            c.live,
            c.externalized,
            c.evicted,
            c.compacted,
            c.snapshot_bytes,
            c.snapshot_serialize.as_secs_f64() * 1000.0,
            c.dead_bytes,
            c.snapshot_without_dead,
            c.minor_gc,
            c.major_gc,
        );
    }
}

#[test]
fn render_and_snapshot_over_500_turns() {
    let (checkpoints, session) = run_session();
    print_table(&checkpoints);

    let first = &checkpoints[0];
    let last = checkpoints.last().unwrap();
    assert_eq!(last.turn, TURNS);

    // All GC paths ran, so the history holds every kind of retained segment.
    assert!(checkpoints.iter().map(|c| c.minor_gc).sum::<usize>() > 0);
    assert!(checkpoints.iter().map(|c| c.major_gc).sum::<usize>() > 0);
    assert!(last.evicted > 0 && last.compacted > 0 && last.externalized > 0);

    // The request is bounded by the budget, not by the history: the largest
    // request of the last window is no larger than 1.5 times that of the first.
    assert!(
        last.request_max * 2 <= first.request_max * 3,
        "request grew with the history: {} -> {} bytes",
        first.request_max,
        last.request_max
    );

    // The snapshot grows with the history (retention unchanged, issue #316):
    // five times the turns, at least four times the bytes.
    assert!(
        last.snapshot_bytes >= first.snapshot_bytes * 4,
        "snapshot did not grow with the history: {} -> {} bytes",
        first.snapshot_bytes,
        last.snapshot_bytes
    );
    // Dropping dead content makes the snapshot smaller.
    assert!(last.snapshot_without_dead < last.snapshot_bytes);
    assert!(last.dead_bytes > 0);

    // A 500-turn snapshot round-trips: the restored session renders the same bytes.
    let json = snapshot_json(&session);
    let started = Instant::now();
    let snapshot: SessionSnapshot = serde_json::from_str(&json).unwrap();
    let restored = ContextSession::from_snapshot(snapshot, services()).unwrap();
    println!(
        "load of the turn-{TURNS} snapshot (parse + restore): {:.2} ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    let mut original = session;
    let mut restored = restored;
    let a = original.render(opts(false)).unwrap();
    let b = restored.render(opts(false)).unwrap();
    assert_eq!(a.canonical_json, b.canonical_json);
}

/// Dropping the content of evicted and compacted segments changes nothing a
/// render sees: the loaded copy renders the same bytes. This is what a future
/// retention rule may rely on; it does not change retention now.
#[test]
fn dead_content_is_not_rendered() {
    let (_, mut session) = run_session();
    let (_, pruned) = snapshot_without_dead_content(&session);
    let mut pruned = ContextSession::from_snapshot(pruned, services()).unwrap();
    assert_eq!(dead_content_bytes(&pruned), 0);
    let a = session.render(opts(true)).unwrap();
    let b = pruned.render(opts(true)).unwrap();
    assert_eq!(a.canonical_json, b.canonical_json);
}
