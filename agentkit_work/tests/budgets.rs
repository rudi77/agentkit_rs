//! Token, model-call and tool-call budgets (`max_tokens`, `max_model_calls`,
//! `max_tool_calls`): counted from what the agents of a project report, checked
//! before each attempt, a reached limit pauses the run as `budget_exceeded`.
//! The tests drive the real CLI and executor with a scripted `FakeLlm` whose
//! streams carry usage chunks, as a metering provider's streams do.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, Chunk, ExitCode, Llm};
use agentkit_work::{dispatch_with_io, LlmBuilder, WorkAttempt, WorkBudget, WorkCliDeps};
use serde_json::{json, Value};

fn tmp_dir(name: &str) -> std::path::PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_budgets_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

fn deps_with(llm: Arc<dyn Llm>) -> WorkCliDeps<'static> {
    let f: &'static LlmBuilder<'static> =
        Box::leak(Box::new(move |_p: &str, _demo: bool| Ok(llm.clone())));
    WorkCliDeps {
        llm: f,
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel: new_cancel(),
        graph: None,
        build_executor: None,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        trace: None,
    }
}

fn deps_stub() -> WorkCliDeps<'static> {
    deps_with(Arc::new(FakeLlm::new(vec![])))
}

fn run_cli(argv: &[String], deps: WorkCliDeps<'static>) -> (ExitCode, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = dispatch_with_io(argv, deps, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

/// Creates a project with the given extra `create` flags; returns workspace
/// and project id.
fn create(name: &str, flags: &[&str]) -> (std::path::PathBuf, String) {
    let ws = tmp_dir(name);
    let ws_str = ws.to_string_lossy().to_string();
    let mut argv = vec![
        "create",
        "--title",
        "Budgets",
        "--objective",
        "Build something.",
        "-w",
        &ws_str,
    ];
    argv.extend_from_slice(flags);
    let (code, out, err) = run_cli(&args(&argv), deps_stub());
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    (ws, out.trim().to_string())
}

/// A planning attempt of two model calls: the first creates one item through
/// `work_add_item` (one tool call) and reports 80 + 20 tokens, the second
/// answers and reports 100 + 10 tokens. Together: 210 tokens, 2 model calls,
/// 1 tool call.
fn metered_planning() -> Arc<dyn Llm> {
    let add = json!({"title": "Do A", "description": "Do A.", "kind": "implementation"});
    Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "p0", "work_add_item", &add.to_string()),
            Chunk::usage(80, 20, 0),
        ],
        vec![Chunk::text("Planned."), Chunk::usage(100, 10, 40)],
    ]))
}

fn run_json(ws: &std::path::Path, project_id: &str, llm: Arc<dyn Llm>) -> (ExitCode, Value) {
    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = run_cli(
        &args(&["run", project_id, "-w", &ws_str, "--format", "json"]),
        deps_with(llm),
    );
    let doc: Value = serde_json::from_str(out.trim())
        .unwrap_or_else(|e| panic!("valid JSON ({e}): {out} / stderr: {err}"));
    (code, doc)
}

fn journal(ws: &std::path::Path, project_id: &str) -> String {
    std::fs::read_to_string(
        ws.join(".agentkit")
            .join("work")
            .join(project_id)
            .join("work.jsonl"),
    )
    .unwrap()
}

fn status_json(ws: &std::path::Path, project_id: &str) -> Value {
    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = run_cli(
        &args(&["status", project_id, "-w", &ws_str, "--format", "json"]),
        deps_stub(),
    );
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    serde_json::from_str(out.trim()).unwrap()
}

#[test]
fn a_reached_token_budget_pauses_the_run_before_the_next_attempt() {
    let (ws, pid) = create("max_tokens", &["--max-tokens", "200"]);

    let (code, doc) = run_json(&ws, &pid, metered_planning());
    assert_eq!(code, ExitCode::GeneralError, "{doc}");
    assert_eq!(doc["reason"], json!("budget_exceeded"), "{doc}");
    assert_eq!(
        doc["attempts"],
        json!(1),
        "only the planning attempt runs, the item it created waits: {doc}"
    );
    assert!(
        journal(&ws, &pid).contains("max_tokens (200) reached: the project used 210 tokens"),
        "the pause reason names the limit"
    );

    let status = status_json(&ws, &pid);
    assert_eq!(status["tokens"], json!(210), "{status}");
    assert_eq!(status["model_calls"], json!(2), "{status}");
    assert_eq!(status["tool_calls"], json!(1), "{status}");

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn raising_a_reached_token_budget_lets_the_run_continue() {
    let (ws, pid) = create("max_tokens_raise", &["--max-tokens", "200"]);
    let (_, doc) = run_json(&ws, &pid, metered_planning());
    assert_eq!(doc["reason"], json!("budget_exceeded"), "{doc}");

    let ws_str = ws.to_string_lossy().to_string();
    let (code, out, err) = run_cli(
        &args(&[
            "budget",
            &pid,
            "-w",
            &ws_str,
            "--max-tokens",
            "100000",
            "--format",
            "json",
        ]),
        deps_stub(),
    );
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let budget: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(budget["max_tokens"], json!(100000), "{budget}");

    let item_turn = Arc::new(FakeLlm::new(vec![vec![
        Chunk::text("A is done."),
        Chunk::usage(10, 5, 0),
    ]])) as Arc<dyn Llm>;
    let (_, doc) = run_json(&ws, &pid, item_turn);
    assert_eq!(
        doc["attempts"],
        json!(1),
        "the waiting item runs once the budget is raised: {doc}"
    );
    let status = status_json(&ws, &pid);
    assert_eq!(
        status["tokens"],
        json!(225),
        "the usage of both runs adds up: {status}"
    );
    assert_eq!(status["model_calls"], json!(3), "{status}");

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn a_reached_model_call_budget_pauses_the_run() {
    let (ws, pid) = create("max_model_calls", &["--max-model-calls", "2"]);

    let (_, doc) = run_json(&ws, &pid, metered_planning());
    assert_eq!(doc["reason"], json!("budget_exceeded"), "{doc}");
    assert_eq!(doc["attempts"], json!(1), "{doc}");
    assert!(journal(&ws, &pid).contains("max_model_calls (2) reached"));

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn a_reached_tool_call_budget_pauses_the_run() {
    let (ws, pid) = create("max_tool_calls", &["--max-tool-calls", "1"]);

    let (_, doc) = run_json(&ws, &pid, metered_planning());
    assert_eq!(doc["reason"], json!("budget_exceeded"), "{doc}");
    assert_eq!(doc["attempts"], json!(1), "{doc}");
    assert!(journal(&ws, &pid).contains("max_tool_calls (1) reached"));

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn a_limit_of_zero_lets_no_attempt_start() {
    let (ws, pid) = create("max_tokens_zero", &["--max-tokens", "0"]);

    let (code, doc) = run_json(&ws, &pid, metered_planning());
    assert_eq!(code, ExitCode::GeneralError, "{doc}");
    assert_eq!(doc["reason"], json!("budget_exceeded"), "{doc}");
    assert_eq!(doc["attempts"], json!(0), "{doc}");

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn limits_below_the_usage_do_not_stop_the_run() {
    let (ws, pid) = create(
        "limits_not_reached",
        &[
            "--max-tokens",
            "1000",
            "--max-model-calls",
            "10",
            "--max-tool-calls",
            "10",
        ],
    );
    // Planning, then the item it created.
    let add = json!({"title": "Do A", "description": "Do A.", "kind": "implementation"});
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "p0", "work_add_item", &add.to_string()),
            Chunk::usage(80, 20, 0),
        ],
        vec![Chunk::text("Planned."), Chunk::usage(100, 10, 0)],
        vec![Chunk::text("A is done."), Chunk::usage(10, 5, 0)],
    ])) as Arc<dyn Llm>;

    let (code, doc) = run_json(&ws, &pid, llm);
    assert_eq!(code, ExitCode::Success, "{doc}");
    assert_eq!(doc["reason"], json!("all_items_done"), "{doc}");

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn a_provider_without_usage_still_counts_model_calls() {
    let (ws, pid) = create("no_usage", &["--max-model-calls", "2"]);
    // Planning in two steps without any usage chunk: one call creates an
    // item, one answers.
    let add = json!({"title": "Do A", "description": "Do A.", "kind": "implementation"});
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "p0", "work_add_item", &add.to_string())],
        vec![Chunk::text("Planned.")],
    ])) as Arc<dyn Llm>;

    let (_, doc) = run_json(&ws, &pid, llm);
    assert_eq!(doc["reason"], json!("budget_exceeded"), "{doc}");
    assert_eq!(
        doc["attempts"],
        json!(1),
        "each step counts as a model call, so the item waits: {doc}"
    );
    let status = status_json(&ws, &pid);
    assert_eq!(status["tokens"], json!(0), "{status}");
    assert_eq!(status["model_calls"], json!(2), "{status}");
    assert_eq!(status["tool_calls"], json!(1), "{status}");

    std::fs::remove_dir_all(&ws).ok();
}

/// Runs a planning attempt whose agent has compacted its history once and
/// then answers in one step; returns the counted model calls.
fn model_calls_with_one_compaction(name: &str, llm: Arc<FakeLlm>) -> Value {
    let (ws, pid) = create(name, &[]);
    let mut deps = deps_with(llm.clone());
    deps.agent_setup = Some(Arc::new(
        |agent: &mut agentkit::Agent, _: &mut agentkit::ToolRegistry, _: &str, _: Arc<dyn Llm>| {
            for i in 0..10 {
                agent.memory.add_user(&format!("question {i}"));
            }
            assert!(agent.compact_now(None));
        },
    ));
    let ws_str = ws.to_string_lossy().to_string();
    run_cli(&args(&["run", &pid, "-w", &ws_str]), deps);
    assert_eq!((llm.complete_calls(), llm.calls()), (1, 1));
    let status = status_json(&ws, &pid);
    std::fs::remove_dir_all(&ws).ok();
    status["model_calls"].clone()
}

/// #381: a `complete()` call belongs to no step, so without usage reports
/// only its `model_call` record makes it count.
#[test]
fn a_compaction_without_usage_counts_as_a_model_call() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("Planned.")]]));
    assert_eq!(model_calls_with_one_compaction("compact_no_usage", llm), 2);
}

/// With usage the call has a `model_call` record and a `token_usage` event,
/// and still counts once.
#[test]
fn a_compaction_with_usage_counts_once() {
    let compaction = agentkit::Usage {
        input_tokens: 7,
        output_tokens: 3,
        cached_input_tokens: 0,
    };
    let llm = FakeLlm::new(vec![vec![Chunk::text("Planned."), Chunk::usage(10, 5, 0)]])
        .with_complete_usage(compaction);
    assert_eq!(
        model_calls_with_one_compaction("compact_usage", Arc::new(llm)),
        2
    );
}

#[test]
fn attempts_each_below_the_limit_add_up_to_it() {
    let (ws, pid) = create("max_tokens_sum", &["--max-tokens", "100"]);
    // Planning: 60 tokens, creates two items. Item A: 60 tokens. Neither
    // attempt alone reaches 100; together they do, so the second item waits.
    let a = json!({"title": "Do A", "description": "Do A.", "kind": "implementation"});
    let b = json!({"title": "Do B", "description": "Do B.", "kind": "implementation"});
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "p0", "work_add_item", &a.to_string()),
            Chunk::tool(1, "p1", "work_add_item", &b.to_string()),
            Chunk::usage(30, 10, 0),
        ],
        vec![Chunk::text("Planned."), Chunk::usage(15, 5, 0)],
        vec![Chunk::text("Done."), Chunk::usage(50, 10, 0)],
    ])) as Arc<dyn Llm>;

    let (code, doc) = run_json(&ws, &pid, llm);
    assert_eq!(code, ExitCode::GeneralError, "{doc}");
    assert_eq!(doc["reason"], json!("budget_exceeded"), "{doc}");
    assert_eq!(doc["attempts"], json!(2), "planning and one item: {doc}");
    assert!(
        journal(&ws, &pid).contains("max_tokens (100) reached: the project used 120 tokens"),
        "the sum of both attempts reaches the limit"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn the_usage_of_a_helper_agent_counts() {
    let (ws, pid) = create("helper_usage", &[]);
    // The planning agent delegates to a helper through the `task` tool; the
    // helper's call reports 1000 tokens. Then the planning agent answers.
    let task = json!({"prompt": "Look around."});
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "t0", "task", &task.to_string()),
            Chunk::usage(10, 0, 0),
        ],
        vec![Chunk::text("Nothing here."), Chunk::usage(1000, 0, 0)],
        vec![Chunk::text("Planned."), Chunk::usage(5, 0, 0)],
    ])) as Arc<dyn Llm>;

    let (_, doc) = run_json(&ws, &pid, llm);
    assert_eq!(doc["attempts"], json!(1), "{doc}");
    let status = status_json(&ws, &pid);
    assert_eq!(
        status["tokens"],
        json!(1015),
        "the helper's tokens count: {status}"
    );
    assert_eq!(status["model_calls"], json!(3), "{status}");
    assert_eq!(status["tool_calls"], json!(1), "{status}");

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn budget_shows_and_sets_the_new_limits() {
    let (ws, pid) = create("budget_flags", &["--max-model-calls", "7"]);
    let ws_str = ws.to_string_lossy().to_string();

    let (code, out, err) = run_cli(
        &args(&[
            "budget",
            &pid,
            "-w",
            &ws_str,
            "--max-tool-calls",
            "9",
            "--format",
            "json",
        ]),
        deps_stub(),
    );
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let doc: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(doc["max_model_calls"], json!(7), "set by create: {doc}");
    assert_eq!(doc["max_tool_calls"], json!(9), "{doc}");
    assert_eq!(doc["max_tokens"], Value::Null, "untouched: {doc}");

    let (code, out, err) = run_cli(&args(&["budget", &pid, "-w", &ws_str]), deps_stub());
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert!(
        out.contains("max_tokens=- max_model_calls=7 max_tool_calls=9"),
        "{out}"
    );

    let (code, _out, err) = run_cli(
        &args(&["budget", &pid, "-w", &ws_str, "--max-tokens", "many"]),
        deps_stub(),
    );
    assert_ne!(code, ExitCode::Success, "a non-number is refused: {err}");

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn status_text_shows_usage_against_the_limits() {
    let (ws, pid) = create("status_text", &["--max-tokens", "200"]);
    let _ = run_json(&ws, &pid, metered_planning());
    let ws_str = ws.to_string_lossy().to_string();

    let (code, out, err) = run_cli(&args(&["status", &pid, "-w", &ws_str]), deps_stub());
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert!(out.contains("Tokens        : 210 / 200"), "{out}");
    assert!(out.contains("Model calls   : 2 / -"), "{out}");
    assert!(out.contains("Tool calls    : 1 / -"), "{out}");

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn watch_json_carries_usage_and_limits() {
    let (ws, pid) = create("watch_json", &["--max-tool-calls", "1"]);
    let _ = run_json(&ws, &pid, metered_planning());
    let ws_str = ws.to_string_lossy().to_string();

    let (code, out, err) = run_cli(
        &args(&["watch", &pid, "-w", &ws_str, "--format", "json"]),
        deps_stub(),
    );
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let doc: Value = serde_json::from_str(out.trim()).unwrap();
    let usage = &doc["budget_usage"];
    assert_eq!(usage["tokens"], json!(210), "{doc}");
    assert_eq!(usage["model_calls"], json!(2), "{doc}");
    assert_eq!(usage["tool_calls"], json!(1), "{doc}");
    assert_eq!(usage["max_tool_calls"], json!(1), "{doc}");
    assert_eq!(usage["max_tokens"], Value::Null, "{doc}");

    std::fs::remove_dir_all(&ws).ok();
}

/// A journal written before these limits existed has neither the budget
/// fields nor an attempt usage; both read as "no limit" and "no usage".
#[test]
fn older_budgets_and_attempts_still_deserialize() {
    let budget: WorkBudget = serde_json::from_value(json!({
        "max_wall_time_secs": null,
        "max_work_items": null,
        "max_attempts_per_item": 3,
        "max_steps_per_attempt": 40,
        "max_parallel_agents": 1,
    }))
    .unwrap();
    assert_eq!(budget, WorkBudget::default());

    let attempt: WorkAttempt = serde_json::from_value(json!({
        "id": "A-1",
        "work_item_id": "W-1",
        "agent_id": "worker-1",
        "started_at_ms": 0,
        "finished_at_ms": 10,
        "status": "succeeded",
        "summary": null,
        "failure": null,
        "steps": 1,
        "tool_calls": 0,
    }))
    .unwrap();
    assert!(attempt.usage.is_empty());
}
