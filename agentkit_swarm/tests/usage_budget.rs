//! Token and model-call limits across all swarm members
//! (`SwarmBuilder::max_tokens`, `SwarmBuilder::max_model_calls`,
//! `SwarmLimits::max_tokens`, `SwarmLimits::max_model_calls`). Offline: the
//! scripted `FakeLlm` streams carry usage chunks, as a metering provider's
//! streams do.
//!
//! Scripting convention as in `integration.rs`: one `FakeLlm` turn per loop
//! step, one instance per member (its turn cursor is global).

use agentkit::coding::CodingTools;
use agentkit::llm::Chunk;
use agentkit::testing::FakeLlm;
use agentkit::{Agent, McpHub, RunHandle, Strategy, ToolRegistry};
use agentkit_swarm::{
    add_swarm_tool, CompletionPolicy, CompletionReason, SwarmBuilder, SwarmLimits, SwarmResult,
    SwarmToolConfig,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn member(turns: Vec<Vec<Chunk>>, tools: ToolRegistry, run: RunHandle) -> (Arc<FakeLlm>, Agent) {
    let llm = Arc::new(FakeLlm::new(turns));
    let agent = Agent::builder(llm.clone())
        .tools(tools)
        .strategy(Strategy::Plain)
        .retry_backoff_ms(0)
        .run_handle(run)
        .build();
    (llm, agent)
}

/// A tool that sleeps without looking at the cancel flag: the step after it
/// starts only once the monitor had several ticks to see the usage so far.
fn slow_tool() -> ToolRegistry {
    let mut tools = ToolRegistry::new();
    tools.add("slow", "", json!({}), |_| {
        std::thread::sleep(Duration::from_millis(500));
        Ok("done".into())
    });
    tools
}

/// Runs a solo swarm (no consensus, a short idle limit as the fallback end)
/// with `configure` applied to its builder.
fn run_solo(agent: Agent, configure: impl FnOnce(SwarmBuilder) -> SwarmBuilder) -> SwarmResult {
    let builder = SwarmBuilder::new("usage")
        .agent("worker", agent)
        .max_idle(Duration::from_secs(5));
    let handle = configure(builder).build().unwrap().start().unwrap();
    handle.send_initial("worker", "Work.").unwrap();
    handle.join()
}

#[test]
fn token_limit_ends_the_swarm_across_members() {
    // a: 60 + 60 tokens, b: 40 more. Only both members together reach 150.
    let (_, a) = member(
        vec![
            vec![
                Chunk::tool(0, "s1", "swarm_send", r#"{"to":"b","content":"ping"}"#),
                Chunk::usage(50, 10, 0),
            ],
            vec![Chunk::text("sent"), Chunk::usage(50, 10, 0)],
        ],
        ToolRegistry::new(),
        RunHandle::new(),
    );
    let (_, b) = member(
        vec![
            vec![
                Chunk::tool(0, "r1", "swarm_reply", r#"{"content":"pong"}"#),
                Chunk::usage(30, 10, 0),
            ],
            vec![Chunk::text("replied")],
        ],
        ToolRegistry::new(),
        RunHandle::new(),
    );
    let handle = SwarmBuilder::new("tokens")
        .agent("a", a)
        .agent("b", b)
        .connect_bidirectional("a", "b")
        .max_idle(Duration::from_secs(5))
        .max_tokens(150)
        .build()
        .unwrap()
        .start()
        .unwrap();
    handle.send_initial("a", "Ping b.").unwrap();
    let result = handle.join();

    assert_eq!(
        result.reason,
        CompletionReason::TokenLimitReached {
            used: 160,
            limit: 150
        }
    );
}

#[test]
fn token_limit_cancels_a_running_turn() {
    // The tool runs until its turn is cancelled (at most 5 s). A token limit
    // is a hard stop: it must not wait for the turn like a consensus does.
    let run = RunHandle::new();
    let handle = run.clone();
    let mut tools = ToolRegistry::new();
    tools.add("wait", "", json!({}), move |_| {
        let cancel = handle.cancel().unwrap();
        let limit = Instant::now() + Duration::from_secs(5);
        while !cancel.load(Ordering::SeqCst) && Instant::now() < limit {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok("done".into())
    });
    let (llm, worker) = member(
        vec![
            vec![Chunk::tool(0, "w", "wait", "{}"), Chunk::usage(90, 10, 0)],
            vec![Chunk::text("never asked")],
        ],
        tools,
        run,
    );

    let started = Instant::now();
    let result = run_solo(worker, |b| b.max_tokens(100));

    assert_eq!(
        result.reason,
        CompletionReason::TokenLimitReached {
            used: 100,
            limit: 100
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the running turn was not cancelled: {:?}",
        started.elapsed()
    );
    assert_eq!(llm.calls(), 1, "no step after the cancelled tool call");
    assert_eq!(result.turns.get("worker"), Some(&1));
}

#[test]
fn model_call_limit_allows_exactly_the_limit_with_usage_reports() {
    let (llm, worker) = member(
        vec![
            vec![Chunk::tool(0, "t1", "slow", "{}"), Chunk::usage(1, 1, 0)],
            vec![Chunk::tool(0, "t2", "slow", "{}"), Chunk::usage(1, 1, 0)],
            vec![Chunk::tool(0, "t3", "slow", "{}"), Chunk::usage(1, 1, 0)],
            vec![Chunk::text("done")],
        ],
        slow_tool(),
        RunHandle::new(),
    );

    let result = run_solo(worker, |b| b.max_model_calls(2));

    assert_eq!(
        result.reason,
        CompletionReason::ModelCallLimitReached { used: 2, limit: 2 }
    );
    assert_eq!(llm.calls(), 2);
}

#[test]
fn model_call_limit_counts_steps_of_a_provider_without_usage() {
    // No usage chunk at all: the steps still count, one call each.
    let (llm, worker) = member(
        vec![
            vec![Chunk::tool(0, "t1", "slow", "{}")],
            vec![Chunk::tool(0, "t2", "slow", "{}")],
            vec![Chunk::tool(0, "t3", "slow", "{}")],
            vec![Chunk::text("done")],
        ],
        slow_tool(),
        RunHandle::new(),
    );

    let result = run_solo(worker, |b| b.max_model_calls(2));

    // The second call has finished once its tool call is announced; the
    // slow tool gives the monitor time to stop the swarm before a third.
    assert_eq!(
        result.reason,
        CompletionReason::ModelCallLimitReached { used: 2, limit: 2 }
    );
    assert_eq!(llm.calls(), 2, "no call beyond the limit");
}

#[test]
fn limits_above_the_usage_leave_the_consensus_alone() {
    let (_, worker) = member(
        vec![
            vec![
                Chunk::tool(0, "p", "swarm_propose", r#"{"proposal":"ok"}"#),
                Chunk::usage(10, 10, 0),
            ],
            vec![Chunk::text("proposed"), Chunk::usage(10, 10, 0)],
        ],
        ToolRegistry::new(),
        RunHandle::new(),
    );

    let result = run_solo(worker, |b| {
        b.completion(CompletionPolicy::Consensus {
            required_approvals: 0,
        })
        .max_tokens(1_000)
        .max_model_calls(10)
    });

    assert!(
        matches!(result.reason, CompletionReason::Consensus { .. }),
        "{:?}",
        result.reason
    );
}

#[test]
fn a_zero_token_limit_ends_the_swarm_at_once() {
    let (llm, worker) = member(
        vec![vec![Chunk::text("done")]],
        ToolRegistry::new(),
        RunHandle::new(),
    );

    let result = run_solo(worker, |b| b.max_tokens(0));

    assert_eq!(
        result.reason,
        CompletionReason::TokenLimitReached { used: 0, limit: 0 }
    );
    assert_eq!(llm.calls(), 0, "a limit of 0 allows no call");
    assert!(result.turns.is_empty(), "{:?}", result.turns);
    assert_eq!(result.dead_letters.len(), 1, "the initial task");
}

#[test]
fn a_zero_model_call_limit_allows_no_call_before_join() {
    let (llm, worker) = member(
        vec![vec![Chunk::text("done")]],
        ToolRegistry::new(),
        RunHandle::new(),
    );
    let handle = SwarmBuilder::new("zero")
        .agent("worker", worker)
        .max_model_calls(0)
        .build()
        .unwrap()
        .start()
        .unwrap();
    handle.send_initial("worker", "Work.").unwrap();
    // The caller is late to `join`; the member must not use that time.
    std::thread::sleep(Duration::from_millis(300));
    let result = handle.join();

    assert_eq!(
        result.reason,
        CompletionReason::ModelCallLimitReached { used: 0, limit: 0 }
    );
    assert_eq!(llm.calls(), 0);
}

#[test]
fn a_queued_consensus_beats_a_usage_limit_reached_in_the_same_step() {
    // The proposing step also spends the whole token budget. The caller
    // joins late, so the consensus and the spent tokens are both pending
    // at the monitor's first check: the consensus came first and wins.
    let (_, worker) = member(
        vec![
            vec![
                Chunk::tool(0, "p", "swarm_propose", r#"{"proposal":"ok"}"#),
                Chunk::usage(60, 40, 0),
            ],
            vec![Chunk::text("proposed"), Chunk::usage(10, 10, 0)],
        ],
        ToolRegistry::new(),
        RunHandle::new(),
    );
    let handle = SwarmBuilder::new("race")
        .agent("worker", worker)
        .completion(CompletionPolicy::Consensus {
            required_approvals: 0,
        })
        .max_tokens(100)
        .max_idle(Duration::from_secs(5))
        .build()
        .unwrap()
        .start()
        .unwrap();
    handle.send_initial("worker", "Work.").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let result = handle.join();

    match &result.reason {
        CompletionReason::Consensus { proposal, .. } => assert_eq!(proposal.content, "ok"),
        other => panic!("expected consensus, got {other:?}"),
    }
}

#[test]
fn usage_limit_reason_serializes_with_its_numbers() {
    let reason = CompletionReason::ModelCallLimitReached { used: 7, limit: 5 };
    assert_eq!(
        serde_json::to_value(&reason).unwrap(),
        json!({"model_call_limit_reached": {"used": 7, "limit": 5}})
    );
}

// ------------------------------------------------------------- swarm tool

fn workspace(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("agentkit_swarm_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_str().unwrap().to_string()
}

#[test]
fn swarm_tool_applies_the_frontend_token_limit() {
    let ws = workspace("usage_limit");
    let llm = Arc::new(FakeLlm::new(vec![vec![
        Chunk::text("Result without a proposal."),
        Chunk::usage(80, 20, 0),
    ]]));
    let cfg = SwarmToolConfig {
        run: RunHandle::new(),
        llm,
        coding: CodingTools::with_approve(&ws, true, Arc::new(|_: &str| true), 30),
        skills: None,
        roles: Vec::new(),
        mcp: Arc::new(McpHub::empty()),
        dry_run: false,
        limits: SwarmLimits {
            max_tokens: Some(50),
            max_idle_s: 30,
            vote_window_s: 0,
            ..SwarmLimits::default()
        },
        extra_member_tools: None,
        helper_ctx_budget: None,
    };
    let mut tools = ToolRegistry::new();
    add_swarm_tool(&mut tools, cfg);

    let started = Instant::now();
    let out = tools
        .call(
            "swarm",
            json!({"auftrag": "Answer.", "agenten": [{"id": "solo"}]}),
        )
        .unwrap();
    let report: Value = serde_json::from_str(&out).unwrap();

    assert_eq!(report["status"], "token_limit", "{report}");
    let hint = report["hinweis"].as_str().unwrap();
    assert!(
        hint.contains("token limit of the swarm (50, used 100)"),
        "{hint}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the limit, not the idle timeout, ended the swarm"
    );
}

#[test]
fn swarm_tool_does_not_count_other_calls_on_the_run_bus() {
    // Another agent on the orchestrator's bus (here: a thread standing in
    // for a second swarm or a parallel tool call) spends far more than the
    // limit while the swarm runs. Only the swarm's own calls count.
    let ws = workspace("usage_isolated");
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "w", "slow", "{}"), Chunk::usage(10, 10, 0)],
        vec![
            Chunk::tool(0, "p", "swarm_propose", r#"{"proposal":"ok"}"#),
            Chunk::usage(10, 10, 0),
        ],
        vec![Chunk::text("proposed"), Chunk::usage(10, 10, 0)],
    ]));
    let run = RunHandle::new();
    let extra: agentkit_swarm::ExtraMemberTools = Arc::new(|reg: &mut ToolRegistry, _: &str| {
        reg.add("slow", "", json!({}), |_| {
            std::thread::sleep(Duration::from_millis(300));
            Ok("done".into())
        });
    });
    let cfg = SwarmToolConfig {
        run: run.clone(),
        llm,
        coding: CodingTools::with_approve(&ws, true, Arc::new(|_: &str| true), 30),
        skills: None,
        roles: Vec::new(),
        mcp: Arc::new(McpHub::empty()),
        dry_run: false,
        limits: SwarmLimits {
            max_tokens: Some(500),
            max_idle_s: 30,
            vote_window_s: 0,
            ..SwarmLimits::default()
        },
        extra_member_tools: Some(extra),
        helper_ctx_budget: None,
    };
    let mut tools = ToolRegistry::new();
    add_swarm_tool(&mut tools, cfg);
    let spec = json!({"auftrag": "Answer.", "agenten": [{"id": "solo", "tools": "slow"}]});
    let orchestrator = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "s1", "swarm", &spec.to_string())],
        vec![Chunk::text("finished")],
    ]));
    let mut agent = Agent::builder(orchestrator)
        .tools(tools)
        .strategy(Strategy::Plain)
        .retry_backoff_ms(0)
        .run_handle(run)
        .build();

    let bus = agentkit::EventBus::new();
    let rx = bus.subscribe();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let other = {
        let bus = bus.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                bus.publish(agentkit::AgentEvent::with_meta(
                    agentkit::TOKEN_USAGE,
                    agentkit::EventData::TokenUsage(agentkit::Usage {
                        input_tokens: 1_000,
                        output_tokens: 0,
                        cached_input_tokens: 0,
                    }),
                    7,
                    "other".to_string(),
                ));
                std::thread::sleep(Duration::from_millis(10));
            }
        })
    };
    agent.run_on_bus("Go.", &bus, 0, None, "");
    stop.store(true, Ordering::SeqCst);
    other.join().unwrap();

    let events: Vec<_> = rx.try_iter().collect();
    let report = events
        .iter()
        .find_map(|e| match &e.data {
            agentkit::EventData::ToolResult { name, result }
                if name == "swarm" && e.source.is_empty() =>
            {
                Some(result.clone())
            }
            _ => None,
        })
        .expect("no tool_result for 'swarm'");
    let report: Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["status"], "konsens", "{report}");
    assert!(
        events
            .iter()
            .any(|e| e.etype == agentkit::TOKEN_USAGE && e.source == "solo"),
        "the member's events are relayed to the run's bus"
    );
}

/// #429: the limit is reached inside the vote window, after two of four
/// members approved and before the last one has voted. The proposal has its
/// quorum, so it is the result.
#[test]
fn a_proposal_with_quorum_survives_a_usage_limit_in_the_vote_window() {
    let approve = |id: &'static str| {
        vec![
            vec![Chunk::tool(
                0,
                id,
                "swarm_vote",
                r#"{"proposal_id":"msg-2","approve":true}"#,
            )],
            vec![Chunk::text("voted"), Chunk::usage(50, 0, 0)],
        ]
    };
    let plain = |turns| member(turns, ToolRegistry::new(), RunHandle::new()).1;
    let author = plain(vec![
        vec![Chunk::tool(
            0,
            "p",
            "swarm_propose",
            r#"{"proposal":"the result"}"#,
        )],
        vec![Chunk::text("proposed")],
    ]);
    let handle = SwarmBuilder::new("quorum")
        .agent("a", author)
        .agent("b", plain(approve("v1")))
        .agent("c", plain(approve("v2")))
        .agent("d", plain(vec![vec![Chunk::text("no opinion")]]))
        .connect_bidirectional("a", "b")
        .connect_bidirectional("a", "c")
        .connect_bidirectional("a", "d")
        .completion(CompletionPolicy::Consensus {
            required_approvals: 2,
        })
        .vote_window(Duration::from_secs(60))
        // Both votes are cast before the second voter reports its usage.
        .max_tokens(100)
        .max_idle(Duration::from_secs(30))
        .build()
        .unwrap()
        .start()
        .unwrap();
    handle.send_initial("a", "Propose.").unwrap();
    let started = Instant::now();
    let result = handle.join();

    match &result.reason {
        CompletionReason::Consensus {
            proposal,
            approvals,
        } => assert_eq!((proposal.content.as_str(), *approvals), ("the result", 2)),
        other => panic!("expected consensus, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(20));
}

/// #488: a swarm of four where two approve, the third stays silent and the
/// vote window is far longer than the test. `first` is the author's first
/// step; its proposal has the given ID.
fn run_quorum_in_an_open_vote_window(
    first: Option<Vec<Chunk>>,
    proposal_id: &str,
    configure: impl FnOnce(SwarmBuilder) -> SwarmBuilder,
) -> SwarmResult {
    let plain = |turns| member(turns, ToolRegistry::new(), RunHandle::new()).1;
    let vote = json!({"proposal_id": proposal_id, "approve": true}).to_string();
    let approve = || {
        plain(vec![
            vec![Chunk::tool(0, "v", "swarm_vote", &vote)],
            vec![Chunk::text("voted")],
        ])
    };
    let mut author: Vec<_> = first.into_iter().collect();
    author.push(vec![Chunk::tool(
        0,
        "p",
        "swarm_propose",
        r#"{"proposal":"the result"}"#,
    )]);
    author.push(vec![Chunk::text("proposed")]);
    let builder = SwarmBuilder::new("open-window")
        .agent("a", plain(author))
        .agent("b", approve())
        .agent("c", approve())
        .agent("d", plain(vec![vec![Chunk::text("no opinion")]]))
        .connect_bidirectional("a", "b")
        .connect_bidirectional("a", "c")
        .connect_bidirectional("a", "d")
        .completion(CompletionPolicy::Consensus {
            required_approvals: 2,
        })
        .vote_window(Duration::from_secs(60));
    let handle = configure(builder).build().unwrap().start().unwrap();
    handle.send_initial("a", "Propose.").unwrap();
    let started = Instant::now();
    let result = handle.join();
    assert!(started.elapsed() < Duration::from_secs(20));
    result
}

fn assert_consensus_of_two(result: &SwarmResult) {
    match &result.reason {
        CompletionReason::Consensus {
            proposal,
            approvals,
        } => assert_eq!((proposal.content.as_str(), *approvals), ("the result", 2)),
        other => panic!("expected consensus, got {other:?}"),
    }
    assert!(result.proposals[0].accepted);
}

#[test]
fn a_proposal_with_quorum_survives_the_message_limit_in_the_vote_window() {
    // The initial task uses the whole budget, so this send is refused.
    let refused = vec![Chunk::tool(
        0,
        "s",
        "swarm_send",
        r#"{"to":"b","content":"over budget"}"#,
    )];
    let result = run_quorum_in_an_open_vote_window(Some(refused), "msg-3", |b| b.max_messages(1));
    assert_consensus_of_two(&result);
    assert_eq!(result.messages_sent, 1);
}

#[test]
fn a_proposal_with_quorum_survives_the_idle_limit_in_the_vote_window() {
    let result = run_quorum_in_an_open_vote_window(None, "msg-2", |b| {
        b.max_idle(Duration::from_millis(500))
    });
    assert_consensus_of_two(&result);
}

#[test]
fn a_proposal_without_quorum_still_ends_at_the_idle_limit() {
    let result = run_quorum_in_an_open_vote_window(None, "msg-2", |b| {
        b.completion(CompletionPolicy::Consensus {
            required_approvals: 3,
        })
        .max_idle(Duration::from_millis(500))
    });
    assert_eq!(result.reason, CompletionReason::Idle);
    assert!(!result.proposals[0].accepted);
    assert_eq!(result.proposals[0].approvals.len(), 2);
}
