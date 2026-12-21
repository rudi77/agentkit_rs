use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, Agent, Chunk, EventData, ToolRegistry, USER_MESSAGE};
use serde_json::json;
use std::sync::{atomic::Ordering, Arc};

#[test]
fn rejected_corrections_never_reach_recall_or_history() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("draft")]]));
    let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
    let hooks =
        agentkit::Hooks::from_json(r#"{"user_prompt":[{"command":"echo refused; exit 2"}]}"#)
            .unwrap();
    agent.hooks = Some(agentkit::WorkspaceHooks::new(
        Arc::new(hooks),
        &std::env::temp_dir(),
    ));
    agent.turn_context = Some(Arc::new(|_| panic!("rejected input reached recall")));
    let run = agent.run_handle();
    let cancel = new_cancel();
    let mut reason = None;
    let answer = agent.run_with_events("start", Some(&cancel), |ev| match ev.data {
        EventData::Step { step: 1 } => run.inject_user_message("blocked").unwrap(),
        EventData::Cancelled { where_ } => reason = Some(where_),
        _ => {}
    });
    assert_eq!(answer, "(abgebrochen)");
    assert!(reason.unwrap().contains("refused"));
    assert_eq!(llm.calls(), 1);
    assert_eq!(agent.memory.messages.last().unwrap()["content"], "draft");
}

#[test]
fn compaction_keeps_the_entire_new_batch_verbatim() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text(&"draft".repeat(200))],
        vec![Chunk::text("done")],
    ]));
    let mut agent = Agent::builder(llm.clone()).token_budget(200).build();
    let run = agent.run_handle();
    let corrections = ["first", "second", "third", "fourth", "fifth"];
    agent.run_with_events("start", None, |ev| {
        if matches!(ev.data, EventData::Step { step: 1 }) {
            for text in corrections {
                run.inject_user_message(text).unwrap();
            }
        }
    });
    assert_eq!(llm.complete_calls(), 1);
    let seen = llm.seen_messages.lock().unwrap();
    let tail = &seen[1][seen[1].len() - corrections.len()..];
    for (message, text) in tail.iter().zip(corrections) {
        assert_eq!(message, &json!({"role":"user","content":text}));
    }
}

#[test]
fn cancellation_from_a_delivery_callback_stops_the_batch() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("draft")]]));
    let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
    let run = agent.run_handle();
    let cancel = new_cancel();
    let mut delivered = Vec::new();
    let result = agent.run_with_events("start", Some(&cancel), |ev| match ev.data {
        EventData::Step { step: 1 } => {
            run.inject_user_message("first").unwrap();
            run.inject_user_message("discard").unwrap();
        }
        EventData::Structured { kind, payload } if kind == USER_MESSAGE => {
            delivered.push(payload["text"].clone());
            cancel.store(true, Ordering::SeqCst);
        }
        _ => {}
    });
    assert_eq!(result, "(abgebrochen)");
    assert_eq!(delivered, ["first"]);
    assert_eq!(agent.memory.messages.last().unwrap()["content"], "first");
    assert_eq!(llm.calls(), 1);
}

#[test]
fn turn_context_sees_the_correction_and_the_delivery_event_stays_literal() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("draft")],
        vec![Chunk::text("done")],
    ]));
    let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
    agent.turn_context = Some(Arc::new(|text| {
        assert_eq!(text, "unique fact");
        Some("recall".into())
    }));
    let run = agent.run_handle();
    let mut delivered = Vec::new();
    agent.run_with_events("start", None, |ev| match ev.data {
        EventData::Step { step: 1 } => run.inject_user_message("unique fact").unwrap(),
        EventData::Structured { kind, payload } if kind == USER_MESSAGE => {
            delivered.push(payload["text"].clone());
        }
        _ => {}
    });
    assert_eq!(delivered, ["unique fact"]);
    assert_eq!(
        llm.seen_messages.lock().unwrap()[1].last().unwrap()["content"],
        "recall\n\nunique fact"
    );
}

#[test]
fn a_zero_step_run_never_accepts_input() {
    let llm = Arc::new(FakeLlm::new(vec![]));
    let mut agent = Agent::builder(llm).max_steps(0).build();
    let run = agent.run_handle();
    let mut rejected = false;
    agent.run_with_events("start", None, |ev| {
        if matches!(ev.data, EventData::Final(_)) {
            rejected = run.inject_user_message("too late").is_err();
        }
    });
    assert!(rejected);
}

#[test]
fn injected_messages_follow_the_whole_tool_batch_in_order() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![
            Chunk::tool(0, "a", "echo", "{}"),
            Chunk::tool(1, "b", "echo", "{}"),
        ],
        vec![Chunk::text("done")],
    ]));
    let mut tools = ToolRegistry::new();
    tools.add("echo", "", json!({}), |_| Ok("ok".into()));
    let mut agent = Agent::builder(llm.clone())
        .tools(tools)
        .parallel_tools(true)
        .build();
    let run = agent.run_handle();
    let mut delivered = Vec::new();
    agent.run_with_events("start", None, |ev| match ev.data {
        EventData::ToolResult { .. } if ev.call_id == "a" => {
            run.inject_user_message("first").unwrap();
            run.inject_user_message("second").unwrap();
        }
        EventData::Structured { kind, payload } if kind == USER_MESSAGE => {
            delivered.push(payload["text"].clone());
        }
        _ => {}
    });
    assert_eq!(delivered, ["first", "second"]);
    let seen = llm.seen_messages.lock().unwrap();
    let tail = &seen[1][seen[1].len() - 4..];
    assert_eq!(tail[0]["tool_call_id"], "a");
    assert_eq!(tail[1]["tool_call_id"], "b");
    assert_eq!(tail[2], json!({"role":"user","content":"first"}));
    assert_eq!(tail[3], json!({"role":"user","content":"second"}));
}

#[test]
fn injected_text_preempts_a_final_answer_but_keeps_one_final_event() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("draft")],
        vec![Chunk::text("revised")],
    ]));
    let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
    let run = agent.run_handle();
    assert!(run.inject_user_message("too early").is_err());
    let mut finals = Vec::new();
    let answer = agent.run_with_events("start", None, |ev| match ev.data {
        EventData::TextDelta(text) if text == "draft" => {
            assert!(run.inject_user_message("  ").is_err());
            run.inject_user_message("change course").unwrap();
        }
        EventData::Final(text) => {
            assert!(run.inject_user_message("too late").is_err());
            finals.push(text);
        }
        _ => {}
    });
    assert_eq!(answer, "revised");
    assert_eq!(finals, ["revised"]);
    assert_eq!(
        llm.seen_messages.lock().unwrap()[1].last().unwrap()["content"],
        "change course"
    );
    assert!(run.inject_user_message("idle").is_err());
}

#[test]
fn cancellation_discards_pending_input_before_the_next_run() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("partial")],
        vec![Chunk::text("done")],
    ]));
    let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
    let run = agent.run_handle();
    let cancel = new_cancel();
    let answer = agent.run_with_events("start", Some(&cancel), |ev| {
        if matches!(ev.data, EventData::TextDelta(_)) {
            run.inject_user_message("discard me").unwrap();
            cancel.store(true, Ordering::SeqCst);
            assert!(run.inject_user_message("cancelled").is_err());
        }
    });
    assert_eq!(answer, "(abgebrochen)");
    assert_eq!(agent.run("fresh"), "done");
    assert!(!llm.seen_messages.lock().unwrap()[1]
        .iter()
        .any(|m| m["content"] == "discard me"));
}

#[test]
fn a_delegated_task_cannot_consume_the_parents_input() {
    let parent = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(0, "a", "task", r#"{"prompt":"inspect"}"#)],
        vec![Chunk::text("done")],
    ]));
    let helper = Arc::new(FakeLlm::new(vec![vec![Chunk::text("checked")]]));
    let mut agent = Agent::new(parent.clone(), ToolRegistry::new());
    let run = agent.run_handle();
    agentkit::add_task_tool(
        &mut agent.tools,
        agentkit::TaskToolConfig {
            run: run.clone(),
            llm: helper.clone(),
            coding: agentkit::CodingTools::new(".", false),
            roles: agentkit::builtin_roles(),
            mcp: Arc::new(agentkit::McpHub::empty()),
            dry_run: false,
            helper_ctx_budget: None,
        },
    );
    agent.run_with_events("start", None, |ev| {
        if matches!(ev.data, EventData::ToolCall { .. }) {
            run.inject_user_message("parent only").unwrap();
        }
    });
    assert!(!helper.seen_messages.lock().unwrap()[0]
        .iter()
        .any(|m| m["content"] == "parent only"));
    assert_eq!(
        parent.seen_messages.lock().unwrap()[1].last().unwrap()["content"],
        "parent only"
    );
}

#[test]
fn a_full_queue_rejects_new_input_without_displacing_accepted_messages() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("draft")],
        vec![Chunk::text("done")],
    ]));
    let mut agent = Agent::new(llm.clone(), ToolRegistry::new());
    let run = agent.run_handle();
    agent.run_with_events("start", None, |ev| {
        if matches!(ev.data, EventData::Step { step: 1 }) {
            for i in 0..64 {
                run.inject_user_message(&i.to_string()).unwrap();
            }
            assert!(run.inject_user_message("overflow").is_err());
        }
    });
    let seen = llm.seen_messages.lock().unwrap();
    for (i, message) in seen[1][seen[1].len() - 64..].iter().enumerate() {
        assert_eq!(message["content"], i.to_string());
    }
}

#[test]
fn the_last_step_cannot_accept_another_message() {
    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("done")]]));
    let mut agent = Agent::builder(llm).max_steps(1).build();
    let run = agent.run_handle();
    let mut rejected = false;
    agent.run_with_events("start", None, |ev| {
        if matches!(ev.data, EventData::TextDelta(_)) {
            rejected = run.inject_user_message("too late").is_err();
        }
    });
    assert!(rejected);
}

#[cfg(feature = "ctxman")]
#[test]
fn managed_context_and_memory_both_receive_injected_text() {
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::text("draft")],
        vec![Chunk::text("done")],
    ]));
    let ctx = agentkit::context::ManagedContext::ephemeral(50_000, llm.clone()).unwrap();
    let mut agent = Agent::builder(llm.clone()).managed_context(ctx).build();
    let run = agent.run_handle();
    agent.run_with_events("start", None, |ev| {
        if matches!(ev.data, EventData::TextDelta(ref text) if text == "draft") {
            run.inject_user_message("keep this detail").unwrap();
        }
    });
    let seen = llm.seen_messages.lock().unwrap();
    for history in [&agent.memory.messages, &seen[1]] {
        assert_eq!(
            history
                .iter()
                .filter(|m| m["role"] == "user" && m["content"] == "keep this detail")
                .count(),
            1
        );
    }
}
