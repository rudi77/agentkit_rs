//! Microbenchmarks for the framework overhead (FakeLlm, no network).
//!
//! Without arguments it measures the same scenarios as the Python counterpart
//! (`benchmarks/bench_python.py`), so Rust and Python compare directly. It ends
//! with one JSON line `{"lang":"rust","results":{...}}` on stdout (parsed by the
//! comparison runner); human-readable lines go to stderr.
//!
//! `bench snapshot` measures the per-step context record instead (see the
//! `snapshot` module below) and ends with `{"lang":"rust","snapshot":[...]}`.

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use agentkit::llm::Chunk;
use agentkit::skills::parse_frontmatter;
use agentkit::testing::FakeLlm;
use agentkit::{Agent, ShortTermMemory, Strategy, ToolRegistry};
use serde_json::{json, Value};

fn add_schema() -> Value {
    json!({"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}},"required":["a","b"]})
}

fn build_add_registry() -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    reg.add(
        "add",
        "Addiert zwei Zahlen.",
        add_schema(),
        |args: Value| {
            let a = args["a"].as_i64().unwrap_or(0);
            let b = args["b"].as_i64().unwrap_or(0);
            Ok((a + b).to_string())
        },
    );
    reg
}

/// Misst eine Operation über `iters` Wiederholungen.
fn time<F: FnMut()>(iters: u64, mut f: F) -> f64 {
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    start.elapsed().as_nanos() as f64
}

fn main() {
    let scale: f64 = std::env::var("AGENTKIT_BENCH_SCALE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1.0);
    if std::env::args().nth(1).as_deref() == Some("snapshot") {
        snapshot::run(scale);
        return;
    }
    let it = |base: u64| ((base as f64 * scale) as u64).max(1);

    let mut results: Vec<(String, u64, f64)> = Vec::new();
    let mut run = |name: &str, iters: u64, f: &mut dyn FnMut()| {
        let ns = time(iters, f);
        eprintln!(
            "{name:<24} iters={iters:>9}  {:>10.1} ns/op  ({:.3} s total)",
            ns / iters as f64,
            ns / 1e9
        );
        results.push((name.to_string(), iters, ns));
    };

    // 1) Voller Agent-Loop: Tool-Call -> Ergebnis -> finale Antwort (frischer Agent).
    {
        let iters = it(50_000);
        run("agent_loop_single_tool", iters, &mut || {
            let reg = build_add_registry();
            let llm = Arc::new(FakeLlm::new(vec![
                vec![Chunk::tool(0, "c1", "add", "{\"a\":2,\"b\":3}")],
                vec![Chunk::text("Das Ergebnis ist 5.")],
            ]));
            let mut agent = Agent::builder(llm)
                .tools(reg)
                .strategy(Strategy::Plain)
                .build();
            black_box(agent.run("Was ist 2+3?"));
        });
    }

    // 2) Parallele Tool-Calls: 8 Tools in EINER Antwort (Thread-Overhead).
    {
        let iters = it(5_000);
        run("parallel_tools_8", iters, &mut || {
            let mut reg = ToolRegistry::new();
            reg.add(
                "noop",
                "Gibt ok zurück.",
                json!({"type":"object","properties":{"x":{"type":"integer"}},"required":["x"]}),
                |args: Value| Ok(format!("ok{}", args["x"].as_i64().unwrap_or(0))),
            );
            let turn1: Vec<Chunk> = (0..8)
                .map(|i| Chunk::tool(i, &format!("t{i}"), "noop", &format!("{{\"x\":{i}}}")))
                .collect();
            let llm = Arc::new(FakeLlm::new(vec![turn1, vec![Chunk::text("fertig")]]));
            let mut agent = Agent::builder(llm)
                .tools(reg)
                .strategy(Strategy::Plain)
                .parallel_tools(true)
                .build();
            black_box(agent.run("rechne"));
        });
    }

    // 3) Reiner Tool-Dispatch über die Registry.
    {
        let iters = it(500_000);
        let reg = build_add_registry();
        run("tool_dispatch", iters, &mut || {
            black_box(reg.call("add", json!({"a":2,"b":3})).unwrap());
        });
    }

    // 4) Token-Zählung über eine Historie (20 Nachrichten ~200 Zeichen).
    {
        let iters = it(200_000);
        let mut mem = ShortTermMemory::new(Some("Du bist ein hilfreicher Agent."));
        let filler = "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam quis nostrud.";
        for i in 0..20 {
            mem.add(json!({"role":"user","content":format!("Nachricht {i}: {filler}")}));
        }
        run("token_count_history", iters, &mut || {
            black_box(mem.tokens());
        });
    }

    // 5) Frontmatter-Parsing einer SKILL.md.
    {
        let iters = it(500_000);
        let text = "---\nname: rechnungsrueckfrage\ndescription: Beantwortet Rückfragen zu Rechnungen sauber und vollständig.\n---\n\n# Rechnungsrückfrage\n\nSchritt 1. Lies die Rechnung.\nSchritt 2. Prüfe die Positionen.\n";
        run("frontmatter_parse", iters, &mut || {
            black_box(parse_frontmatter(text));
        });
    }

    // 6) JSON-Roundtrip eines Tool-Argument-Objekts.
    {
        let iters = it(300_000);
        run("json_roundtrip", iters, &mut || {
            let v = json!({"a":2,"b":3,"name":"test","items":[1,2,3],"nested":{"k":"v"}});
            let s = serde_json::to_string(&v).unwrap();
            let back: Value = serde_json::from_str(&s).unwrap();
            black_box(back);
        });
    }

    // JSON-Ergebniszeile für den Vergleichs-Runner.
    let entries: Vec<String> = results
        .iter()
        .map(|(name, iters, ns)| {
            format!(
                "\"{name}\":{{\"iters\":{iters},\"total_ns\":{ns},\"ns_per_op\":{:.4}}}",
                ns / *iters as f64
            )
        })
        .collect();
    println!(
        "{{\"lang\":\"rust\",\"results\":{{{}}}}}",
        entries.join(",")
    );
}

/// `bench snapshot`: what the per-step context snapshot costs (issue #313).
///
/// Every model step builds a `context_snapshot` record, whether or not anyone
/// listens: the context report over the whole history, a fingerprint of the
/// serialized tool schemas, the new messages and, with ctxman, the details of
/// every segment. This mode measures that cost at 50, 500 and 2,000 history
/// messages, with and without ctxman (the ctxman rows need `--features
/// ctxman`), and puts it next to the non-LLM time of a whole step.
///
/// Two views per configuration:
/// - In the loop: a real coding agent (the tool registry of
///   `build_coding_agent`) runs steady-state steps against a scripted model.
///   The run starts `STEPS` messages below the size and ends about as far
///   above it, so the counted steps sit around the size (`range` shows the
///   history lengths of the counted records). `step` is the time between two
///   STEP events. `gap` is the time from the event before the record to the
///   record event, plus dropping it. That event is STEP without ctxman and the
///   `ctx_events` record of the render with ctxman, so the gap holds the
///   record alone in both modes; it is the `snapshot` column.
/// - Parts, timed one by one through the public API on a fresh agent with
///   exactly the size in history: `report` (the full count of
///   `context_report`), `schemas` (the fingerprint), `messages` (the messages
///   one step adds: a tool call and its result), `segments` and `render`
///   (ctxman), and `trace` (what `TraceWriter::write_event` takes for the
///   record of the last step; `trace B` is its line in the trace file).
///
/// The scripted model serializes the request body the way an HTTP client
/// does, so `step` holds the non-LLM work of a real step; `request` shows
/// that share. The decision rule of #313 is checked at 500 messages.
mod snapshot {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use agentkit::llm::{chunk_stream, Chunk, ChunkStream, Llm, Message};
    use agentkit::{
        build_coding_agent, context_report, Agent, AgentEvent, CodingAgentConfig, EventData,
        McpHub, ShortTermMemory, Strategy, TraceWriter, CONTEXT_SNAPSHOT, CTX_EVENTS, STEP,
    };
    use serde_json::{json, Value};

    /// History sizes from the issue.
    const SIZES: [usize; 3] = [50, 500, 2_000];
    /// Tool steps per run; the first two are warm-up (full message send,
    /// first schema fingerprint) and are not counted.
    const STEPS: usize = 12;
    const WARMUP_STEPS: usize = 2;
    /// Messages a steady-state step adds: the tool call and its result.
    const DELTA: usize = 2;
    /// Decision rule of #313 at 500 messages.
    const RULE_SIZE: usize = 500;
    const RULE_SHARE: f64 = 0.05;
    const RULE_P95_NS: u64 = 10_000_000;

    /// A model that answers `steps` times with one `noop` tool call and then
    /// with text. It serializes the request body like the HTTP clients do and
    /// keeps that time apart, but does not copy the history.
    struct ScriptLlm {
        steps: usize,
        i: AtomicUsize,
        request_ns: Mutex<Vec<u64>>,
    }

    impl Llm for ScriptLlm {
        fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
            Ok(Message {
                content: Some("summary".to_string()),
                tool_calls: Vec::new(),
            })
        }

        fn stream(
            &self,
            messages: &[Value],
            tools: Option<&[Value]>,
        ) -> Result<ChunkStream, String> {
            let t = Instant::now();
            let body = serde_json::to_vec(&json!({
                "model": "bench",
                "stream": true,
                "messages": messages,
                "tools": tools,
            }))
            .map_err(|e| e.to_string())?;
            std::hint::black_box(body);
            self.request_ns
                .lock()
                .unwrap()
                .push(t.elapsed().as_nanos() as u64);
            let idx = self.i.fetch_add(1, Ordering::SeqCst);
            let turn = if idx < self.steps {
                vec![Chunk::tool(0, &format!("c{idx}"), "noop", "{}")]
            } else {
                vec![Chunk::text("done")]
            };
            Ok(chunk_stream(turn))
        }
    }

    /// Synthetic history of a coding session: per unit one user message, one
    /// assistant tool call and its result (about 1,200 characters, like a
    /// short file excerpt). About 2,000 characters per three messages. A
    /// history that would end on a tool call ends on an assistant answer
    /// instead, so every call has its result.
    fn history(n: usize) -> Vec<Value> {
        let output = "fn example(value: usize) -> usize { value * 2 } // ".repeat(24);
        (0..n)
            .map(|i| {
                let unit = i / 3;
                match i % 3 {
                    0 => json!({"role": "user", "content": format!(
                        "Step {unit}: look at src/module_{unit}.rs and fix the failing check."
                    )}),
                    1 if i + 1 == n => json!({"role": "assistant", "content": format!(
                        "Step {unit} is done."
                    )}),
                    1 => json!({"role": "assistant", "content": "", "tool_calls": [{
                        "id": format!("h{unit}"),
                        "type": "function",
                        "function": {
                            "name": "read_file",
                            "arguments": format!("{{\"path\":\"src/module_{unit}.rs\"}}"),
                        },
                    }]}),
                    _ => json!({"role": "tool", "tool_call_id": format!("h{unit}"),
                        "content": format!("{unit}: {output}")}),
                }
            })
            .collect()
    }

    /// A coding agent over `workspace` with `n` history messages.
    fn agent(workspace: &str, n: usize, ctxman: bool, llm: Arc<ScriptLlm>) -> Agent {
        let cfg = CodingAgentConfig {
            workspace,
            strategy: Strategy::Plain,
            max_steps: STEPS + 2,
            skills: None,
            agents: None,
            agents_only: false,
            protect_paths: &[],
            allow_read: &[],
            memory: None,
            subagents: true,
            system: None,
            tool_system: None,
            verify: false,
            shell_timeout: 5,
            dry_run: false,
            extra_tools: None,
            helper_ctx_budget: None,
            project_instructions: false,
        };
        let (mut agent, ..) = build_coding_agent(
            llm.clone(),
            &cfg,
            Arc::new(|_: &str| true),
            Arc::new(McpHub::empty()),
        );
        agent
            .tools
            .add("noop", "Does nothing.", json!({"type": "object"}), |_| {
                Ok("ok".to_string())
            });
        // The history must stay at `n` messages: no compaction in the run.
        agent.token_budget = usize::MAX;
        if ctxman {
            attach_ctxman(&mut agent, llm);
        }
        let mut memory = std::mem::replace(&mut agent.memory, ShortTermMemory::new(None));
        for m in history(n) {
            memory.add(m);
        }
        agent.adopt_history(memory);
        agent
    }

    #[cfg(feature = "ctxman")]
    fn attach_ctxman(agent: &mut Agent, llm: Arc<ScriptLlm>) {
        // A budget no history here reaches: the GC must not shrink it.
        agentkit::attach_ephemeral_context(
            agent,
            &mut agentkit::ToolRegistry::new(),
            100_000_000,
            llm,
        )
        .expect("ctxman context");
    }

    #[cfg(not(feature = "ctxman"))]
    fn attach_ctxman(_: &mut Agent, _: Arc<ScriptLlm>) {
        unreachable!("ctxman rows need --features ctxman")
    }

    /// `messages_total` of a context record, `None` for any other event.
    fn snapshot_total(ev: &AgentEvent) -> Option<usize> {
        match &ev.data {
            EventData::Structured { kind, payload } if kind == CONTEXT_SNAPSHOT => {
                Some(payload["messages_total"].as_u64().unwrap_or(0) as usize)
            }
            _ => None,
        }
    }

    fn is_ctx_events(ev: &AgentEvent) -> bool {
        matches!(&ev.data, EventData::Structured { kind, .. } if kind == CTX_EVENTS)
    }

    /// The messages one steady-state step adds: the last tool call of the
    /// history and its result.
    fn step_messages(agent: &Agent) -> &[Value] {
        let m = &agent.memory.messages;
        let call = m
            .iter()
            .rposition(|v| v.get("tool_calls").is_some())
            .expect("a tool call in the history");
        &m[call..(call + DELTA).min(m.len())]
    }

    /// The schema fingerprint the record computes in every step.
    fn fingerprint(agent: &Agent) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        serde_json::to_string(agent.tools.schemas().unwrap_or(&[]))
            .unwrap_or_default()
            .hash(&mut h);
        h.finish()
    }

    #[cfg(feature = "ctxman")]
    fn segment_details(agent: &Agent) -> Option<Value> {
        agent.context.as_ref().map(|c| c.segment_details())
    }

    #[cfg(not(feature = "ctxman"))]
    fn segment_details(_: &Agent) -> Option<Value> {
        None
    }

    #[cfg(feature = "ctxman")]
    fn render(agent: &Agent) -> Option<usize> {
        agent
            .context
            .as_ref()
            .map(|c| c.render().map(|m| m.len()).unwrap_or(0))
    }

    #[cfg(not(feature = "ctxman"))]
    fn render(_: &Agent) -> Option<usize> {
        None
    }

    /// Nanoseconds per call, `iters` times.
    fn samples<T>(iters: usize, mut f: impl FnMut() -> T) -> Vec<u64> {
        (0..iters)
            .map(|_| {
                let t = Instant::now();
                std::hint::black_box(f());
                t.elapsed().as_nanos() as u64
            })
            .collect()
    }

    /// p50 and p95 of a sample.
    fn pct(mut v: Vec<u64>) -> (u64, u64) {
        if v.is_empty() {
            return (0, 0);
        }
        v.sort_unstable();
        let at = |p: usize| v[(v.len() * p / 100).min(v.len() - 1)];
        (at(50), at(95))
    }

    struct Row {
        label: &'static str,
        n: usize,
        step: (u64, u64),
        gap: (u64, u64),
        request: (u64, u64),
        parts: Vec<(&'static str, (u64, u64))>,
        trace_bytes: usize,
        /// Shortest and longest history among the counted records.
        range: (usize, usize),
    }

    impl Row {
        fn part(&self, name: &str) -> (u64, u64) {
            self.parts
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| *v)
                .unwrap_or((0, 0))
        }
    }

    fn script_llm() -> Arc<ScriptLlm> {
        Arc::new(ScriptLlm {
            steps: STEPS,
            i: AtomicUsize::new(0),
            request_ns: Mutex::new(Vec::new()),
        })
    }

    fn measure(
        workspace: &std::path::Path,
        n: usize,
        ctxman: bool,
        reps: usize,
        iters: usize,
    ) -> Row {
        let ws = workspace.to_string_lossy().to_string();
        let mut steps = Vec::new();
        let mut gaps = Vec::new();
        let mut requests = Vec::new();
        let mut kept = None;
        let mut range = (usize::MAX, 0);
        // The run adds DELTA messages per step: start below `n` so the
        // counted steps sit around it.
        let start = n.saturating_sub(DELTA * STEPS / 2);
        for rep in 0..reps {
            let llm = script_llm();
            let mut agent = agent(&ws, start, ctxman, llm.clone());
            let mut starts = Vec::new();
            let mut exit = Instant::now();
            let mut after_render = false;
            agent.run_cb("continue", None, |ev| {
                let entry = Instant::now();
                if ev.etype == STEP {
                    starts.push(entry);
                    after_render = false;
                } else if is_ctx_events(&ev) {
                    after_render = true;
                } else if let Some(total) = snapshot_total(&ev) {
                    if starts.len() > WARMUP_STEPS {
                        // With ctxman the render must lie before the gap.
                        assert!(
                            !ctxman || after_render,
                            "ctxman record without ctx_events before it"
                        );
                        range = (range.0.min(total), range.1.max(total));
                        let mut gap = (entry - exit).as_nanos() as u64;
                        if rep == 0 && starts.len() == STEPS + 1 {
                            // The record of the last step, for the trace
                            // columns; that step has no successor, so keeping
                            // it costs no sample.
                            kept = Some(ev);
                        } else {
                            // Dropping the record is part of its cost.
                            let t = Instant::now();
                            drop(ev);
                            gap += t.elapsed().as_nanos() as u64;
                        }
                        gaps.push(gap);
                    }
                }
                exit = Instant::now();
            });
            // Step k lasts from its STEP to the next one; the text step at
            // the end has no successor and is left out.
            steps.extend(
                starts
                    .windows(2)
                    .skip(WARMUP_STEPS)
                    .map(|w| (w[1] - w[0]).as_nanos() as u64),
            );
            requests.extend(llm.request_ns.lock().unwrap().iter().skip(WARMUP_STEPS));
            assert_eq!(starts.len(), STEPS + 1, "run ended early");
        }
        // The parts on a fresh agent with exactly `n` messages in history.
        // `report` is the full count of the public `context_report` (what the
        // record paid in every step before #313, and what `/context` pays).
        // With ctxman the record uses the same report.
        let agent = agent(&ws, n, ctxman, script_llm());
        // ctxman takes the history in on its first render, as in a step.
        render(&agent);
        let mut parts = vec![
            ("report", pct(samples(iters, || context_report(&agent)))),
            ("schemas", pct(samples(iters, || fingerprint(&agent)))),
            (
                "messages",
                pct(samples(iters, || json!(step_messages(&agent)))),
            ),
        ];
        if ctxman {
            parts.push(("segments", pct(samples(iters, || segment_details(&agent)))));
            parts.push(("render", pct(samples(iters, || render(&agent)))));
        }
        // The trace line as a trace listener writes it: conversion, shortening
        // of long texts, record envelope, file write.
        let event = kept.expect("record of the last step");
        let dir = workspace.join(format!(
            "trace_{}_{n}",
            if ctxman { "ctx" } else { "plain" }
        ));
        let writer = TraceWriter::create(&dir).expect("trace writer");
        parts.push(("trace", pct(samples(iters, || writer.write_event(&event)))));
        let trace_bytes = std::fs::metadata(writer.path())
            .map(|m| m.len() as usize / iters)
            .unwrap_or(0);
        Row {
            label: if ctxman { "ctxman" } else { "plain" },
            n,
            step: pct(steps),
            gap: pct(gaps),
            request: pct(requests),
            parts,
            trace_bytes,
            range,
        }
    }

    /// A new, empty directory under the temp dir that only this run uses: it
    /// is created, never reused, so removing it at the end removes nothing
    /// else.
    fn own_workspace() -> std::path::PathBuf {
        let base = std::env::temp_dir();
        for k in 0..1_000u32 {
            let dir = base.join(format!("agentkit_bench_{}_{k}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("workspace {}: {e}", dir.display()),
            }
        }
        panic!("no free workspace name under {}", base.display())
    }

    fn us(ns: u64) -> String {
        format!("{:.1}", ns as f64 / 1_000.0)
    }

    pub fn run(scale: f64) {
        let reps = ((20.0 * scale) as usize).max(1);
        let iters = ((200.0 * scale) as usize).max(5);
        let workspace = own_workspace();

        let mut modes = vec![false];
        if cfg!(feature = "ctxman") {
            modes.push(true);
        } else {
            eprintln!("ctxman rows skipped: build with --features ctxman");
        }
        let mut rows = Vec::new();
        for &ctxman in &modes {
            for n in SIZES {
                rows.push(measure(&workspace, n, ctxman, reps, iters));
            }
        }
        std::fs::remove_dir_all(&workspace).ok();

        eprintln!(
            "context snapshot cost, p50/p95 in µs ({reps} runs x {} steps, {iters} iters)",
            STEPS - WARMUP_STEPS
        );
        eprintln!(
            "{:<7} {:>5} {:>11} {:>17} {:>17} {:>17} {:>17} {:>17} {:>17} {:>17} {:>17} {:>9} {:>6}",
            "mode", "msgs", "range", "step", "snapshot", "report (full)", "schemas", "segments",
            "render", "trace", "request", "trace B", "share"
        );
        let mut verdict = Vec::new();
        for r in &rows {
            let pair = |(a, b): (u64, u64)| format!("{}/{}", us(a), us(b));
            let snap = r.gap;
            let share = snap.0 as f64 / r.step.0.max(1) as f64;
            eprintln!(
                "{:<7} {:>5} {:>11} {:>17} {:>17} {:>17} {:>17} {:>17} {:>17} {:>17} {:>17} {:>9} {:>5.1}%",
                r.label,
                r.n,
                format!("{}-{}", r.range.0, r.range.1),
                pair(r.step),
                pair(snap),
                pair(r.part("report")),
                pair(r.part("schemas")),
                pair(r.part("segments")),
                pair(r.part("render")),
                pair(r.part("trace")),
                pair(r.request),
                r.trace_bytes,
                share * 100.0
            );
            if r.n == RULE_SIZE {
                let over = share > RULE_SHARE || snap.1 > RULE_P95_NS;
                verdict.push(format!(
                    "{}: snapshot p50 {:.1}% of step p50, p95 {} µs -> {}",
                    r.label,
                    share * 100.0,
                    us(snap.1),
                    if over {
                        "ABOVE threshold"
                    } else {
                        "below threshold"
                    }
                ));
            }
        }
        eprintln!("rule (#313, {RULE_SIZE} messages: > 5 % of the non-LLM step or > 10 ms p95):");
        for v in &verdict {
            eprintln!("  {v}");
        }

        let entries: Vec<String> = rows
            .iter()
            .map(|r| {
                let mut fields = vec![
                    format!("\"mode\":\"{}\"", r.label),
                    format!("\"messages\":{}", r.n),
                    format!(
                        "\"messages_min\":{},\"messages_max\":{}",
                        r.range.0, r.range.1
                    ),
                    format!("\"trace_bytes\":{}", r.trace_bytes),
                ];
                let mut put = |k: &str, (a, b): (u64, u64)| {
                    fields.push(format!("\"{k}_p50_ns\":{a},\"{k}_p95_ns\":{b}"));
                };
                put("step", r.step);
                put("snapshot", r.gap);
                put("request", r.request);
                for (k, v) in &r.parts {
                    put(k, *v);
                }
                format!("{{{}}}", fields.join(","))
            })
            .collect();
        println!("{{\"lang\":\"rust\",\"snapshot\":[{}]}}", entries.join(","));
    }
}
