//! The shapes of the `swarm` tool that end without a vote: who submits, what
//! the board carries, how a tree nests and what the user can prescribe.
//! Offline: the "model" is a function of the member, its call number and the
//! conversation, because the members run concurrently.

use agentkit::coding::CodingTools;
use agentkit::llm::{chunk_stream, Chunk, ChunkStream, Llm, Message};
use agentkit::{Agent, EventBus, EventData, McpHub, RunHandle, ToolRegistry};
use agentkit_swarm::{
    add_swarm_tool_with_preset, SwarmLimits, SwarmPreset, SwarmToolConfig, SWARM_EVENT_KIND,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Call<'a> {
    id: &'a str,
    /// Number of this member's call, from 1.
    n: usize,
    /// Text of the last message (the prompt or a tool result).
    last: &'a str,
}

type Rule = Box<dyn Fn(&Call) -> Vec<Chunk> + Send + Sync>;

struct RuleLlm {
    rule: Rule,
    seen: Mutex<HashMap<String, Seen>>,
}

#[derive(Default, Clone)]
struct Seen {
    calls: usize,
    system: String,
    tools: Vec<String>,
    prompts: Vec<String>,
}

impl RuleLlm {
    fn new(rule: impl Fn(&Call) -> Vec<Chunk> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(RuleLlm {
            rule: Box::new(rule),
            seen: Mutex::default(),
        })
    }
    fn seen(&self, id: &str) -> Seen {
        self.seen
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_default()
    }
    fn members(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.seen.lock().unwrap().keys().cloned().collect();
        ids.sort();
        ids
    }
}

impl Llm for RuleLlm {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        Err("not used".into())
    }
    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        let text = |m: &Value| m["content"].as_str().unwrap_or_default().to_string();
        let system = text(&messages[0]);
        let id = system
            .split_once("Your agent ID is '")
            .and_then(|(_, rest)| rest.split_once('\''))
            .map(|(id, _)| id.to_string())
            .expect("a member under a rule without a vote");
        let last = messages.last().unwrap();
        let n = {
            let mut seen = self.seen.lock().unwrap();
            let seen = seen.entry(id.clone()).or_default();
            seen.calls += 1;
            seen.system = system;
            seen.tools = tools
                .unwrap_or_default()
                .iter()
                .map(|t| t["function"]["name"].as_str().unwrap().to_string())
                .collect();
            if last["role"] == "user" {
                seen.prompts.push(text(last));
            }
            seen.calls
        };
        let mut chunks = (self.rule)(&Call {
            id: &id,
            n,
            last: &text(last),
        });
        if chunks.is_empty() {
            return Err("model error".into()); // a failed turn
        }
        chunks.push(Chunk::usage(10, 5, 0));
        Ok(chunk_stream(chunks))
    }
}

fn say(text: &str) -> Vec<Chunk> {
    vec![Chunk::text(text)]
}

fn call(name: &str, args: Value) -> Vec<Chunk> {
    vec![Chunk::tool(0, "c", name, &args.to_string())]
}

struct Ws(PathBuf);

impl Ws {
    fn new(name: &str) -> Ws {
        let dir = std::env::temp_dir().join(format!("agentkit_topo_{name}_{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        Ws(dir)
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn config(llm: Arc<RuleLlm>, ws: &Ws) -> SwarmToolConfig {
    SwarmToolConfig {
        run: RunHandle::new(),
        llm,
        coding: CodingTools::new(ws.0.to_str().unwrap(), false),
        skills: None,
        roles: vec![],
        mcp: Arc::new(McpHub::empty()),
        dry_run: false,
        limits: SwarmLimits {
            max_idle_s: 20,
            ..SwarmLimits::default()
        },
        extra_member_tools: None,
        helper_ctx_budget: None,
    }
}

fn run_with(cfg: SwarmToolConfig, preset: Option<SwarmPreset>, spec: Value) -> String {
    let mut reg = ToolRegistry::new();
    add_swarm_tool_with_preset(&mut reg, cfg, preset);
    reg.call("swarm", spec).unwrap()
}

fn run(llm: &Arc<RuleLlm>, name: &str, spec: Value) -> Value {
    let ws = Ws::new(name);
    let out = run_with(config(llm.clone(), &ws), None, spec);
    serde_json::from_str(&out).unwrap_or_else(|_| panic!("{out}"))
}

fn has(seen: &Seen, tool: &str) -> bool {
    seen.tools.iter().any(|t| t == tool)
}

// ------------------------------------------------------------ one decides

#[test]
fn the_last_member_of_a_chain_submits_without_a_vote() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("a", 1) => call("swarm_send", json!({"to": "b", "content": "draft"})),
        ("b", 1) => call("swarm_send", json!({"to": "c", "content": "edited"})),
        ("c", 1) => call("swarm_submit", json!({"result": "final text"})),
        _ => say("done"),
    });
    let out = run(
        &llm,
        "chain",
        json!({"auftrag": "Write.", "topologie": "kette",
               "agenten": [{"id": "a"}, {"id": "b"}, {"id": "c"}]}),
    );
    assert_eq!(out["status"], "entschieden", "{out}");
    assert_eq!(out["ergebnis"], "final text");
    assert_eq!(out["entschieden_von"], "c");
    assert!(out.get("abstimmung").is_none());
    for id in ["a", "b", "c"] {
        let seen = llm.seen(id);
        assert_eq!(has(&seen, "swarm_submit"), id == "c", "{id}");
        assert!(!has(&seen, "swarm_propose") && !has(&seen, "swarm_vote"));
        assert!(!has(&seen, "swarm"), "no recursion outside a tree");
    }
    assert!(llm.seen("a").system.contains("swarm_send to 'b'"));
}

#[test]
fn a_decider_that_forgot_to_submit_is_asked_once_nobody_works() {
    let llm = RuleLlm::new(|c| match c.id {
        "hub" if c.last.contains("No member is working") => {
            call("swarm_submit", json!({"result": "late"}))
        }
        _ => say("done"),
    });
    let out = run(
        &llm,
        "nudge",
        json!({"auftrag": "x", "topologie": "stern", "agenten": [{"id": "hub"}, {"id": "leaf"}]}),
    );
    assert_eq!(out["ergebnis"], "late", "{out}");
}

#[test]
fn a_member_that_delivered_is_not_reported_as_missing() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("hub", 1) => call("swarm_send", json!({"to": "leaf", "content": "work"})),
        ("leaf", 1) => call("swarm_send", json!({"to": "hub", "content": "THE RESULT"})),
        // Its turn still runs when the hub submits.
        ("leaf", _) => slow(300, say("end")),
        ("hub", _) if c.last.contains("THE RESULT") => {
            call("swarm_submit", json!({"result": "uses it"}))
        }
        _ => say("end"),
    });
    let out = run(
        &llm,
        "delivered",
        json!({"auftrag": "x", "topologie": "stern",
               "agenten": [{"id": "hub"}, {"id": "leaf"}, {"id": "idle"}]}),
    );
    assert_eq!(out["ergebnis"], "uses it", "{out}");
    assert_eq!(out["ohne_beitrag"], json!(["idle"]), "{out}");
}

#[test]
fn a_pool_of_one_is_asked_for_the_result_even_if_it_left_its_tasks() {
    let llm = RuleLlm::new(|c| match c.n {
        1 => call("board_add", json!({"kind": "task", "text": "t"})),
        _ if c.last.contains("submit it now") => call("swarm_submit", json!({"result": "r"})),
        _ => say("end"),
    });
    let out = run(
        &llm,
        "poolone",
        json!({"auftrag": "x", "topologie": "pool", "agenten": [{"id": "lead"}]}),
    );
    assert_eq!(out["ergebnis"], "r", "{out}");
}

#[test]
fn a_long_part_uses_the_space_short_ones_leave() {
    let llm = RuleLlm::new(|c| match c.id {
        "long" => say(&"x".repeat(11_000)),
        _ => say(&"y".repeat(600)),
    });
    let out = run(
        &llm,
        "longpart",
        json!({"auftrag": "x", "topologie": "baum",
               "agenten": [{"id": "long"}, {"id": "a"}, {"id": "b"}]}),
    );
    let text = |id: &str| {
        let parts = out["beitraege"].as_array().unwrap();
        let part = parts.iter().find(|p| p["von"] == id).unwrap();
        part["text"].as_str().unwrap().chars().count()
    };
    assert_eq!((text("a"), text("b")), (600, 600));
    // Quotes count twice in the JSON the agent keeps 16,000 characters of.
    let llm = RuleLlm::new(|_| say(&"\"q\"\n".repeat(1_000)));
    let quoted = run(
        &llm,
        "quoted",
        json!({"auftrag": "x", "topologie": "baum",
               "agenten": [{"id": "a"}, {"id": "b"}, {"id": "c"}]}),
    );
    let size = quoted.to_string().chars().count();
    assert!((12_000..16_000).contains(&size), "{size}");
    assert!((10_000..11_000).contains(&text("long")), "{}", text("long"));
}

#[test]
fn a_decider_that_never_submits_ends_the_swarm_with_what_is_there() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("hub", 1) => call("board_add", json!({"kind": "finding", "text": "found it"})),
        _ => say("done"),
    });
    let started = std::time::Instant::now();
    let out = run(
        &llm,
        "never",
        json!({"auftrag": "x", "topologie": "stern", "agenten": [{"id": "hub"}, {"id": "leaf"}]}),
    );
    assert_eq!(out["status"], "leerlauf", "{out}");
    assert_eq!(out["brett"]["entries"][0]["text"], "found it");
    assert!(llm.seen("hub").calls < 10, "asked only a few times");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_change_on_the_board_is_noted_in_the_next_message() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("hub", 1) => call(
            "board_add",
            json!({"kind": "question", "text": "how much?"}),
        ),
        ("hub", 2) => call("swarm_send", json!({"to": "leaf", "content": "help"})),
        ("leaf", 1) => call(
            "board_update",
            json!({"id": "b-1", "status": "done", "result": "42"}),
        ),
        ("leaf", 2) => call("swarm_send", json!({"to": "hub", "content": "answered"})),
        ("hub", 4) => call("swarm_submit", json!({"result": "ok"})),
        _ => say("done"),
    });
    let out = run(
        &llm,
        "note",
        json!({"auftrag": "x", "topologie": "stern", "agenten": [{"id": "hub"}, {"id": "leaf"}]}),
    );
    assert_eq!(out["status"], "entschieden", "{out}");
    let leaf = &llm.seen("leaf").prompts[0];
    assert!(
        leaf.contains("b-1 question (open), from hub: how much?"),
        "{leaf}"
    );
    let hub = llm.seen("hub").prompts;
    assert!(!hub[0].contains("[BOARD]"), "own changes are not news");
    assert!(hub[1].contains("b-1 question (done)"), "{}", hub[1]);
}

// ------------------------------------------------------------------- tree

#[test]
fn a_tree_returns_the_parts_of_all_members() {
    let llm = RuleLlm::new(|c| match c.id {
        "empty" => vec![],
        id => say(&format!("part of {id}")),
    });
    let out = run(
        &llm,
        "tree",
        json!({"auftrag": "Compare.", "topologie": "baum", "agenten": [
            {"id": "x", "aufgabe": "Read the first book."}, {"id": "y"}, {"id": "empty"}]}),
    );
    assert_eq!(out["status"], "gesammelt", "{out}");
    let parts = out["beitraege"].as_array().unwrap();
    assert_eq!(parts.len(), 3, "{out}");
    let part = |id: &str| parts.iter().find(|p| p["von"] == id).unwrap();
    assert_eq!(part("x")["text"], "part of x");
    assert_eq!(part("x")["fehlgeschlagen"], false);
    assert_eq!(part("empty")["fehlgeschlagen"], true);
    assert_eq!(out["ohne_beitrag"], json!(["empty"]));
    let x = llm.seen("x");
    assert!(x.system.contains("Read the first book."));
    assert!(has(&x, "swarm") && has(&x, "board_add"));
    assert!(!has(&x, "swarm_send") && !has(&x, "swarm_submit"));
}

fn split(ids: &[&str]) -> Vec<Chunk> {
    let members: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id": id, "tools": "alle"}))
        .collect();
    call(
        "swarm",
        json!({"auftrag": "deeper", "topologie": "baum", "agenten": members}),
    )
}

#[test]
fn a_tree_nests_to_the_depth_limit_and_not_beyond_the_rights_of_the_parent() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("lead", 1) => split(&["p", "q"]),
        ("lead", _) => say(&format!("combined: {}", c.last.contains("part of lead/p"))),
        (id, _) => say(&format!("part of {id}")),
    });
    let out = run(
        &llm,
        "nested",
        json!({"auftrag": "x", "topologie": "baum", "agenten": [{"id": "lead"}, {"id": "solo"}]}),
    );
    assert_eq!(out["beitraege"][0]["text"], "combined: true", "{out}");
    assert_eq!(llm.members(), ["lead", "lead/p", "lead/q", "solo"]);
    let nested = llm.seen("lead/p");
    assert!(!has(&nested, "swarm"), "depth 2 is the default");
    // `lead` is read-only, so "alle" for its member stays read-only.
    assert!(has(&nested, "read_file") && !has(&nested, "write_file"));
}

#[test]
fn a_tree_cannot_grow_beyond_its_number_of_agents() {
    let llm = RuleLlm::new(|c| {
        if c.last.starts_with("ERROR") {
            say(&format!("refused: {}", c.last))
        } else if c.id.matches('/').count() < 2 && c.n == 1 {
            split(&["a", "b"])
        } else {
            say("ok")
        }
    });
    let ws = Ws::new("budget");
    let mut cfg = config(llm.clone(), &ws);
    cfg.limits.max_depth = 9;
    cfg.limits.max_tree_agents = 5;
    let out = run_with(
        cfg,
        None,
        json!({"auftrag": "x", "topologie": "baum", "agenten": [{"id": "a"}, {"id": "b"}]}),
    );
    assert!(out.contains("in total"), "{out}");
    assert_eq!(llm.members().len(), 4, "2 + 2, then only 1 left");
}

#[test]
fn the_call_limit_counts_every_level_of_a_tree() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("lead", 1) => split(&["p", "q"]),
        ("lead", _) => {
            std::thread::sleep(Duration::from_millis(500));
            say("done")
        }
        _ => say("part"),
    });
    let ws = Ws::new("calls");
    let mut cfg = config(llm.clone(), &ws);
    // lead 1 + p 1 + q 1: only the nested calls reach the limit.
    cfg.limits.max_model_calls = Some(3);
    let out = run_with(
        cfg,
        None,
        json!({"auftrag": "x", "topologie": "baum", "agenten": [{"id": "lead"}]}),
    );
    assert!(out.contains("model_call_limit"), "{out}");
}

#[test]
fn cancelling_the_orchestrator_reaches_the_lowest_level() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("lead", 1) => split(&["p"]),
        ("lead/p", _) => {
            std::thread::sleep(Duration::from_millis(100));
            call("board_read", json!({}))
        }
        _ => say("done"),
    });
    let ws = Ws::new("cancel");
    let cfg = config(llm.clone(), &ws);
    let run = cfg.run.clone();
    let mut reg = ToolRegistry::new();
    add_swarm_tool_with_preset(&mut reg, cfg, None);
    let spec = json!({"auftrag": "x", "topologie": "baum", "agenten": [{"id": "lead"}]});
    let boss = agentkit::testing::FakeLlm::new(vec![call("swarm", spec), say("end")]);
    let mut agent = Agent::builder(Arc::new(boss))
        .tools(reg)
        .run_handle(run)
        .build();
    let cancel = agentkit::new_cancel();
    let flip = cancel.clone();
    let watched = llm.clone();
    std::thread::spawn(move || {
        while watched.seen("lead/p").calls == 0 {
            std::thread::sleep(Duration::from_millis(10));
        }
        flip.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let started = std::time::Instant::now();
    agent.run_on_bus("go", &EventBus::new(), 0, Some(&cancel), "");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(llm.seen("lead/p").calls < 10, "stopped, not run to its end");
}

// ------------------------------------------------------------------- pool

/// A leader that posts `tasks` tasks and submits the board once all are done.
fn leader(c: &Call, tasks: usize) -> Vec<Chunk> {
    if c.n <= tasks {
        call(
            "board_add",
            json!({"kind": "task", "text": format!("task {}", c.n)}),
        )
    } else if c.last.contains("No member is working") {
        call("board_read", json!({}))
    } else if c.last.starts_with("{\"entries\"") {
        call("swarm_submit", json!({"result": c.last}))
    } else {
        say("waiting")
    }
}

#[test]
fn a_pool_works_through_every_task_once() {
    let llm = RuleLlm::new(|c| {
        if c.id == "lead" {
            return leader(c, 7);
        }
        // claim -> done -> claim ... until nothing is open
        let last: Value = serde_json::from_str(c.last).unwrap_or(Value::Null);
        match (last["status"].as_str(), last["entry"]["status"].as_str()) {
            (Some("ok"), Some("taken")) => call(
                "board_update",
                json!({"id": last["entry"]["id"], "status": "done", "result": "r"}),
            ),
            (Some("refused"), _) => say("nothing open"),
            _ => call("board_claim", json!({})),
        }
    });
    let out = run(
        &llm,
        "pool",
        json!({"auftrag": "x", "topologie": "pool",
               "agenten": [{"id": "lead"}, {"id": "w1"}, {"id": "w2"}]}),
    );
    assert_eq!(out["status"], "entschieden", "{out}");
    let board: Value = serde_json::from_str(out["ergebnis"].as_str().unwrap()).unwrap();
    let entries = board["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 7);
    assert!(entries.iter().all(|e| e["status"] == "done"), "{board}");
}

#[test]
fn a_task_nobody_finishes_ends_as_failed_and_the_pool_still_ends() {
    let llm = RuleLlm::new(|c| match c.id {
        "lead" => leader(c, 1),
        // Takes the task and ends its turn without a result.
        _ if c.last.contains("open tasks") => call("board_claim", json!({})),
        _ => say("forgot it"),
    });
    let out = run(
        &llm,
        "poolfail",
        json!({"auftrag": "x", "topologie": "pool", "agenten": [{"id": "lead"}, {"id": "w"}]}),
    );
    assert_eq!(out["status"], "entschieden", "{out}");
    assert!(
        out["ergebnis"].as_str().unwrap().contains("failed"),
        "{out}"
    );
}

#[test]
fn a_pool_cannot_be_closed_while_tasks_are_open() {
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("lead", 1) => call("board_add", json!({"kind": "task", "text": "t"})),
        ("lead", 2) => call("swarm_submit", json!({"result": "early"})),
        ("lead", 3) => {
            assert!(c.last.contains("tasks_open"), "{}", c.last);
            say("waiting")
        }
        ("lead", _) => call("swarm_submit", json!({"result": "complete"})),
        ("w", 1) => call("board_claim", json!({})),
        ("w", 2) => call(
            "board_update",
            json!({"id": "b-1", "status": "done", "result": "r"}),
        ),
        _ => say("done"),
    });
    let out = run(
        &llm,
        "poolearly",
        json!({"auftrag": "x", "topologie": "pool", "agenten": [{"id": "lead"}, {"id": "w"}]}),
    );
    assert_eq!(out["ergebnis"], "complete", "{out}");
}

/// A worker that needs `ms` per call and refuses tasks its rule does not want.
fn slow(ms: u64, chunks: Vec<Chunk>) -> Vec<Chunk> {
    std::thread::sleep(Duration::from_millis(ms));
    chunks
}

fn entry_of(c: &Call) -> Value {
    let last: Value = serde_json::from_str(c.last).unwrap_or(Value::Null);
    last["entry"].clone()
}

#[test]
fn one_open_task_wakes_one_member() {
    let llm = RuleLlm::new(|c| match c.id {
        "lead" => leader(c, 1),
        _ if c.last.contains("open tasks") => slow(500, call("board_claim", json!({}))),
        _ if entry_of(c)["status"] == "taken" => call(
            "board_update",
            json!({"id": "b-1", "status": "done", "result": "r"}),
        ),
        _ => say("done"),
    });
    let agents: Vec<Value> = ["lead", "w1", "w2", "w3"]
        .map(|id| json!({"id": id}))
        .to_vec();
    let out = run(
        &llm,
        "poolone",
        json!({"auftrag": "x", "topologie": "pool", "agenten": agents}),
    );
    assert_eq!(out["status"], "entschieden", "{out}");
    assert_eq!(llm.members(), ["lead", "w1"]);
}

#[test]
fn a_task_that_one_member_declines_reaches_another() {
    let llm = RuleLlm::new(|c| {
        let entry = entry_of(c);
        let update = |status: &str| {
            let id = entry["id"].clone();
            call(
                "board_update",
                json!({"id": id, "status": status, "result": "r"}),
            )
        };
        match (c.id, entry["status"].as_str()) {
            ("lead", _) => leader(c, 1),
            ("w1", Some("taken")) => update("open"),
            ("w2", Some("taken")) => update("done"),
            // w1 also ignores the first request altogether.
            ("w1", None) if c.n == 1 => say("not for me"),
            (_, None) if c.last.contains("open tasks") => call("board_claim", json!({})),
            _ => say("end"),
        }
    });
    let out = run(
        &llm,
        "pooldecline",
        json!({"auftrag": "x", "topologie": "pool",
               "agenten": [{"id": "lead"}, {"id": "w1"}, {"id": "w2"}]}),
    );
    let board = out["ergebnis"].as_str().unwrap();
    assert!(board.contains("\"done\""), "{out}");
}

/// Nothing changes on the board or in the messages, so without the order by
/// wakes the first member would use up its three and the task would fail.
#[test]
fn a_member_that_does_not_react_does_not_block_the_task() {
    let llm = RuleLlm::new(|c| match c.id {
        "lead" => leader(c, 1),
        "w1" => say("not for me"),
        _ if c.last.contains("open tasks") => call("board_claim", json!({})),
        _ if entry_of(c)["status"] == "taken" => call(
            "board_update",
            json!({"id": "b-1", "status": "done", "result": "r"}),
        ),
        _ => say("done"),
    });
    let out = run(
        &llm,
        "poolignore",
        json!({"auftrag": "x", "topologie": "pool",
               "agenten": [{"id": "lead"}, {"id": "w1"}, {"id": "w2"}]}),
    );
    let board = out["ergebnis"].as_str().unwrap();
    assert!(board.contains("\"done\""), "{out}");
    assert_eq!(llm.seen("w1").calls, 1);
}

#[test]
fn a_task_of_a_failed_turn_goes_to_another_member_while_the_rest_works() {
    let llm = RuleLlm::new(|c| match (c.id, entry_of(c)["status"].as_str()) {
        ("lead", _) => leader(c, 2),
        ("w1", Some("taken")) => vec![], // every call fails, so the turn does
        (id, Some("taken")) => slow(
            if id == "w2" { 4000 } else { 0 },
            call(
                "board_update",
                json!({"id": entry_of(c)["id"], "status": "done", "result": id}),
            ),
        ),
        _ if c.last.contains("open tasks") => call("board_claim", json!({})),
        _ => say("end"),
    });
    let out = run(
        &llm,
        "poolrelease",
        json!({"auftrag": "x", "topologie": "pool",
               "agenten": [{"id": "lead"}, {"id": "w1"}, {"id": "w2"}, {"id": "w3"}]}),
    );
    let board: Value = serde_json::from_str(out["ergebnis"].as_str().unwrap()).unwrap();
    let revision = |id: &str| {
        let entries = board["entries"].as_array().unwrap();
        let entry = entries.iter().find(|e| e["result"] == id);
        let entry = entry.unwrap_or_else(|| panic!("nothing by {id}: {board}"));
        entry["revision"].as_u64().unwrap()
    };
    assert!(
        revision("w3") < revision("w2"),
        "not only after w2: {board}"
    );
}

#[test]
fn a_long_board_can_be_read_completely() {
    let llm = RuleLlm::new(|c| {
        if c.id == "lead" {
            return match c.n {
                1..=8 => call(
                    "board_add",
                    json!({"kind": "finding", "text": format!("{}end-{}", "x".repeat(3000), c.n)}),
                ),
                9 => call("board_read", json!({})),
                10 => {
                    assert!(c.last.contains("\"shortened\":true"), "{}", c.last);
                    for i in 1..=8 {
                        assert!(c.last.contains(&format!("\"b-{i}\"")), "b-{i}");
                    }
                    call("board_read", json!({"id": "b-5"}))
                }
                11 => {
                    assert!(c.last.contains("end-5"));
                    call("swarm_submit", json!({"result": "all read"}))
                }
                _ => say("end"),
            };
        }
        say("-")
    });
    let out = run(
        &llm,
        "longboard",
        json!({"auftrag": "x", "topologie": "stern", "agenten": [{"id": "lead"}, {"id": "w"}]}),
    );
    assert_eq!(out["ergebnis"], "all read", "{out}");
}

#[test]
fn a_decider_the_work_never_reached_learns_the_task_and_what_is_missing() {
    let llm = RuleLlm::new(|c| match c.id {
        "a" => vec![],
        _ => call("swarm_submit", json!({"result": "nothing to go on"})),
    });
    let out = run(
        &llm,
        "chainfail",
        json!({"auftrag": "count the birds", "topologie": "kette",
               "agenten": [{"id": "a"}, {"id": "b"}, {"id": "c"}]}),
    );
    let prompt = &llm.seen("c").prompts[0];
    assert!(prompt.contains("count the birds"), "{prompt}");
    assert!(prompt.contains("a, b"), "{prompt}");
    assert_eq!(out["ohne_beitrag"], json!(["a", "b"]), "{out}");
}

#[test]
fn long_parts_of_a_tree_are_all_shortened_instead_of_some_lost() {
    let llm = RuleLlm::new(|c| say(&format!("{} {}", c.id, "x".repeat(9_000))));
    let ids = ["a", "b", "c", "d"];
    let agents: Vec<Value> = ids.map(|id| json!({"id": id})).to_vec();
    let out = run(
        &llm,
        "longparts",
        json!({"auftrag": "x", "topologie": "baum", "agenten": agents}),
    );
    assert!(out.to_string().len() < 16_000);
    for (part, id) in out["beitraege"].as_array().unwrap().iter().zip(ids) {
        assert!(part["text"].as_str().unwrap().starts_with(id));
    }
}

#[test]
fn a_swarm_that_could_not_start_costs_the_tree_nothing() {
    let agents = |ids: &[&str]| -> Vec<Value> {
        ids.iter()
            .map(|id| json!({"id": id, "tools": "alle"}))
            .collect()
    };
    let many = agents(&["1", "2", "3", "4", "5"]);
    let llm = RuleLlm::new(move |c| match (c.id, c.n) {
        // Not a repository: no working copies.
        ("a", 1..=6) => call(
            "swarm",
            json!({"auftrag": "x", "topologie": "baum", "arbeitskopien": true, "agenten": many}),
        ),
        ("a", 7) => {
            assert!(c.last.contains("no 'arbeitskopien' possible"), "{}", c.last);
            call(
                "swarm",
                json!({"auftrag": "x", "topologie": "baum", "agenten": many}),
            )
        }
        _ => say("part"),
    });
    let out = run(
        &llm,
        "giveback",
        json!({"auftrag": "x", "topologie": "baum", "agenten": agents(&["a", "b"])}),
    );
    assert_eq!(out["status"], "gesammelt", "{out}");
    assert_eq!(llm.members().len(), 7, "{:?}", llm.members());
}

#[test]
fn empty_optional_fields_and_unused_names_do_not_matter() {
    let llm = RuleLlm::new(|_| say("part"));
    let out = run(
        &llm,
        "blank",
        json!({"auftrag": "x", "topologie": "baum", "abschluss": "", "entscheider": " ",
               "arbeitskopien": null, "agenten": [{"id": "a"}]}),
    );
    assert_eq!(out["status"], "gesammelt", "{out}");
}

/// #655: neither an empty `start_agent` nor a 0 changes the swarm.
#[test]
fn optional_fields_filled_with_nothing_change_nothing() {
    let nothing = json!({"start_agent": "", "erforderliche_zustimmungen": 0,
                         "max_laufzeit_s": 0, "max_nachrichten": 0});
    let spec = |topology: &str| {
        let mut spec = json!({"auftrag": "x", "topologie": topology,
                              "agenten": [{"id": "a"}, {"id": "b"}]});
        for (key, value) in nothing.as_object().unwrap() {
            spec[key] = value.clone();
        }
        spec
    };
    // Longer than the one second a 0 used to mean.
    let llm = RuleLlm::new(|c| match (c.id, c.n) {
        ("a", 1) => slow(
            1_500,
            call("swarm_send", json!({"to": "b", "content": "go on"})),
        ),
        ("b", 1) => call("swarm_submit", json!({"result": "from b"})),
        _ => say("done"),
    });
    let out = run(&llm, "nothing_chain", spec("kette"));
    assert_eq!(out["status"], "entschieden", "{out}");
    assert_eq!(out["entschieden_von"], "b", "{out}");

    let llm = RuleLlm::new(|_| say("part"));
    let out = run(&llm, "nothing_tree", spec("baum"));
    assert_eq!(out["status"], "gesammelt", "{out}");

    // The same in a file for `--swarm-spec`, which leaves the members open.
    let preset = |spec: Value| {
        let limits = agentkit_swarm::SwarmLimits::default();
        agentkit_swarm::SwarmPreset::parse(&spec.to_string(), &limits).unwrap()
    };
    let filled = json!({"topologie": "kette", "start_agent": "", "entscheider": " ",
                        "max_nachrichten": 0});
    // The model may still set them.
    assert_eq!(preset(filled), preset(json!({"topologie": "kette"})));
}

// ----------------------------------------------------- rules and presets

#[test]
fn combinations_that_cannot_work_are_soft_errors() {
    let two = json!([{"id": "a"}, {"id": "b"}]);
    for (extra, expected) in [
        (
            json!({"topologie": "baum", "abschluss": "abstimmung"}),
            "does not fit",
        ),
        (
            json!({"topologie": "mesh", "abschluss": "sammeln"}),
            "without connections",
        ),
        (
            json!({"topologie": "kette", "abschluss": "wuerfeln"}),
            "unknown 'abschluss'",
        ),
        (
            json!({"topologie": "kette", "entscheider": "z"}),
            "unknown 'entscheider'",
        ),
        (
            json!({"topologie": "kette", "abschluss": "entscheider", "erforderliche_zustimmungen": 1}),
            "only fits the rule 'abstimmung'",
        ),
        (
            json!({"topologie": "mesh", "arbeitskopien": true}),
            "only fits 'baum' and 'pool'",
        ),
        (
            json!({"topologie": "pool", "brett": false}),
            "leave out 'brett'",
        ),
        (
            json!({"topologie": "baum", "arbeitskopien": true,
                "agenten": [{"id": "a", "tools": "alle"}]}),
            "no 'arbeitskopien' possible",
        ),
    ] {
        let mut spec = json!({"auftrag": "x", "agenten": two});
        spec.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let ws = Ws::new("soft");
        let out = run_with(config(RuleLlm::new(|_| say("")), &ws), None, spec);
        assert!(
            out.starts_with("ERROR: ") && out.contains(expected),
            "{out}"
        );
    }
}

#[test]
fn a_preset_wins_over_the_model_and_leaves_the_schema() {
    let limits = SwarmLimits::default();
    let preset =
        SwarmPreset::parse(r#"{"topologie": "baum", "max_nachrichten": 50}"#, &limits).unwrap();
    let llm = RuleLlm::new(|_| say("part"));
    let ws = Ws::new("preset");
    let mut reg = ToolRegistry::new();
    add_swarm_tool_with_preset(&mut reg, config(llm.clone(), &ws), Some(preset));
    let tools = serde_json::to_value(reg.schemas()).unwrap();
    let tool = &tools[0]["function"];
    assert!(tool["description"].as_str().unwrap().contains("baum"));
    let offered = &tool["parameters"]["properties"];
    assert!(offered.get("topologie").is_none() && offered.get("verbindungen").is_none());
    assert!(offered.get("agenten").is_some());
    let out = reg
        .call(
            "swarm",
            json!({"auftrag": "x", "topologie": "mesh", "verbindungen": [["a", "b"]],
                   "agenten": [{"id": "a"}, {"id": "b"}]}),
        )
        .unwrap();
    assert!(out.contains("gesammelt"), "{out}");
}

#[test]
fn a_preset_is_checked_when_it_is_read() {
    let limits = SwarmLimits::default();
    for (text, expected) in [
        ("[]", "not a JSON object"),
        ("{", "not valid JSON"),
        (r#"{"topology": "mesh"}"#, "unknown key 'topology'"),
        (r#"{"topologie": "ring"}"#, "'ring'"),
        (
            r#"{"agenten": [{"id": "a", "tool": "alle"}]}"#,
            "unknown key 'tool'",
        ),
        (r#"{"agenten": [{"id": "a"}, {"id": "a"}]}"#, "doppelte"),
        (
            r#"{"topologie": "baum", "abschluss": "abstimmung"}"#,
            "does not fit",
        ),
        (r#"{"max_nachrichten": "viele"}"#, "invalid type"),
        (
            r#"{"verbindungen": [["a", "b"]], "topologie": "baum"}"#,
            "fixed connections",
        ),
        (
            r#"{"verbindungen": [["a", "b"]], "abschluss": "x"}"#,
            "unknown 'abschluss'",
        ),
        (r#"{"verbindungen": [["a"]]}"#, "Paare"),
    ] {
        let err = SwarmPreset::parse(text, &limits).unwrap_err();
        assert!(err.contains(expected), "{text}: {err}");
    }
    for text in [
        r#"{"verbindungen": [], "topologie": "stern"}"#,
        r#"{"arbeitskopien": true}"#,
        r#"{"abschluss": "sammeln"}"#,
        r#"{"entscheider": "editor", "topologie": "stern"}"#,
        r#"{"verbindungen": [["a", "b"]], "start_agent": "b"}"#,
        r#"{"agenten": [{"id": "a"}, {"id": "b"}], "topologie": "pool"}"#,
    ] {
        SwarmPreset::parse(text, &limits).unwrap_or_else(|e| panic!("{text}: {e}"));
    }
}

// --------------------------------------------------- working copies, trace

#[test]
fn writing_members_of_a_tree_work_in_copies_that_are_merged() {
    let ws = Ws::new("copies");
    let git = |args: &[&str]| {
        let ok = agentkit::git_command()
            .arg("-C")
            .arg(&ws.0)
            .args(["-c", "user.name=t", "-c", "user.email=t@localhost"])
            .args(args)
            .status()
            .unwrap();
        assert!(ok.success());
    };
    std::fs::write(ws.0.join("shared.txt"), "start\n").unwrap();
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "start"]);
    let write = |file: &str, text: &str| call("write_file", json!({"path": file, "content": text}));
    let llm = RuleLlm::new(move |c| match (c.id, c.n) {
        (id, 1) => write("shared.txt", &format!("{id}\n")),
        (id, 2) => write(&format!("{id}.txt"), "mine\n"),
        _ => say("done"),
    });
    let out = run_with(
        config(llm.clone(), &ws),
        None,
        json!({"auftrag": "x", "topologie": "baum", "arbeitskopien": true, "agenten": [
            {"id": "a", "tools": "alle"}, {"id": "b", "tools": "alle"}]}),
    );
    let out: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(out["arbeitskopien"][0]["status"], "merged", "{out}");
    assert_eq!(out["arbeitskopien"][1]["status"], "not_merged", "{out}");
    let kept = std::path::Path::new(out["arbeitskopien"][1]["kept_in"].as_str().unwrap());
    assert!(kept.join("b.txt").exists());
    std::fs::remove_dir_all(kept.parent().unwrap()).unwrap();
    let shared = std::fs::read_to_string(ws.0.join("shared.txt")).unwrap();
    assert_eq!(shared, "a\n");
    assert!(ws.0.join("a.txt").exists() && !ws.0.join("b.txt").exists());
    assert!(llm.seen("a").system.contains("WORKING COPY"));
}

#[test]
fn board_and_results_reach_the_event_stream() {
    let llm = RuleLlm::new(|c| match c.n {
        1 => call("board_add", json!({"kind": "finding", "text": "f"})),
        _ => say("part"),
    });
    let ws = Ws::new("events");
    let cfg = config(llm, &ws);
    let run = cfg.run.clone();
    let mut reg = ToolRegistry::new();
    add_swarm_tool_with_preset(&mut reg, cfg, None);
    let spec = json!({"auftrag": "x", "topologie": "baum", "agenten": [{"id": "a"}, {"id": "b"}]});
    let boss = agentkit::testing::FakeLlm::new(vec![call("swarm", spec), say("end")]);
    let bus = EventBus::new();
    let events = bus.subscribe();
    Agent::builder(Arc::new(boss))
        .tools(reg)
        .run_handle(run)
        .build()
        .run_on_bus("go", &bus, 0, None, "");
    let mut kinds: HashMap<String, usize> = HashMap::new();
    for event in events.try_iter() {
        if let EventData::Structured { kind, payload } = &event.data {
            if *kind == SWARM_EVENT_KIND {
                let name = payload["type"]
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| payload.as_object().unwrap().keys().next().unwrap().clone());
                *kinds.entry(name).or_default() += 1;
            }
        }
    }
    assert_eq!(kinds.get("board_changed"), Some(&2), "{kinds:?}");
    assert_eq!(kinds.get("result_submitted"), Some(&2), "{kinds:?}");
}
