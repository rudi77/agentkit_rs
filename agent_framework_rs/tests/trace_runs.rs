//! Offline checks of the live event envelope and the NDJSON seen by trace readers.

use agentkit::testing::FakeLlm;
use agentkit::{
    build_coding_agent, new_cancel, run_with_strategy, Agent, Chunk, CodingAgentConfig, EventBus,
    McpHub, RunStrategy, Strategy, SwitchLlm, ToolRegistry, TraceWriter, DONE, FINAL, RUN_MANIFEST,
    RUN_OUTCOME, TOOL_RESULT,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

// Move agents into the closure so their run handles release the trace
// before Windows checks that the directory can be removed.
fn trace(run: impl FnOnce(&EventBus)) -> Vec<Value> {
    trace_with_writer(|writer| run(&EventBus::with_trace(writer)))
}

fn trace_with_writer(run: impl FnOnce(Arc<TraceWriter>)) -> Vec<Value> {
    use std::hash::BuildHasher;
    let nonce = std::collections::hash_map::RandomState::new().hash_one(std::process::id());
    let dir = std::env::temp_dir().join(format!("agentkit-trace-runs-{nonce:x}"));
    let writer = Arc::new(TraceWriter::create(&dir).unwrap());
    run(writer.clone());
    let text = std::fs::read_to_string(writer.path()).unwrap();
    drop(writer);
    std::fs::remove_dir_all(dir).unwrap();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn record(line: &Value) -> &Value {
    &line["data"]["structured"]
}

#[test]
fn each_tool_has_its_own_duration_in_call_order() {
    for parallel in [false, true] {
        let mut tools = ToolRegistry::new();
        tools.add("slow", "", json!({}), |_| {
            std::thread::sleep(Duration::from_millis(40));
            Err("failed".into())
        });
        tools.add("fast", "", json!({}), |_| Ok("ok".into()));
        let model = FakeLlm::new(vec![
            vec![
                Chunk::tool(0, "a", "slow", "{}"),
                Chunk::tool(1, "b", "fast", "{}"),
                Chunk::tool(2, "c", "slow", "{"),
            ],
            vec![Chunk::text("recovered")],
        ]);
        let mut agent = Agent::builder(Arc::new(model))
            .tools(tools)
            .parallel_tools(parallel)
            .build();
        let mut events = Vec::new();
        agent.run_with_events("go", None, |ev| events.push(ev));
        let results: Vec<_> = events.iter().filter(|e| e.etype == TOOL_RESULT).collect();
        assert_eq!(
            results
                .iter()
                .map(|e| e.call_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c"]
        );
        let slow = results[0].duration_ms.unwrap();
        assert!(slow >= 30);
        assert!(results[1].duration_ms.is_some());
        assert_eq!(results[2].duration_ms, Some(0));
        assert!(
            events
                .iter()
                .find(|ev| ev.etype == FINAL)
                .unwrap()
                .duration_ms
                .unwrap()
                >= slow
        );
        for ev in events {
            let line: Value =
                serde_json::from_str(&agentkit::trace::stream_json_line(1, &ev).unwrap()).unwrap();
            assert_eq!(
                line.get("duration_ms"),
                ev.duration_ms.map(Value::from).as_ref()
            );
        }
    }
}

#[test]
fn manifest_uses_live_configuration_and_outcome_precedes_done() {
    let model = Arc::new(SwitchLlm::new(Arc::new(FakeLlm::new(vec![])), "old"));
    let cfg = CodingAgentConfig {
        workspace: ".",
        strategy: Strategy::Plain,
        max_steps: 3,
        skills: Some("first ; ; second"),
        agents: Some("roles; more-roles"),
        agents_only: false,
        protect_paths: &[],
        allow_read: &[],
        memory: None,
        subagents: true,
        system: Some("private instructions"),
        tool_system: None,
        verify: false,
        shell_timeout: 120,
        dry_run: true,
        extra_tools: None,
        helper_ctx_budget: None,
        project_instructions: false,
    };
    let (mut agent, ..) = build_coding_agent(
        model.clone(),
        &cfg,
        Arc::new(|_| false),
        Arc::new(McpHub::empty()),
    );
    agent
        .tools
        .retain(|name| matches!(name, "read_skill" | "write_file"));
    model.set(
        Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "id", "write_file", "{}")],
            vec![Chunk::text("ok")],
        ])),
        "azure:deployment",
    );
    let lines = trace(move |bus| {
        let rx = bus.subscribe();
        agent.run_on_bus("private task", bus, 7, None, "helper");
        let events: Vec<_> = rx.try_iter().collect();
        assert_eq!(events.last().unwrap().etype, DONE);
        assert!(events
            .iter()
            .filter(|e| matches!(e.etype, TOOL_RESULT | FINAL | DONE))
            .all(|e| e.duration_ms.is_some()));
    });
    assert!(lines
        .iter()
        .all(|l| l["task_id"] == 7 && l["source"] == "helper"));
    assert_eq!(
        record(&lines[0]),
        &json!({
            "kind": RUN_MANIFEST,
            "payload": {
                "model": "azure:deployment", "strategy": "plain", "ctxman": false, "dry_run": true,
                "tools": ["read_skill", "write_file"], "role_dirs": ["roles", "more-roles"],
                "skill_dirs": ["first", "second"]
            }
        })
    );
    let result = lines.iter().find(|l| l["etype"] == TOOL_RESULT).unwrap();
    assert_eq!(result["call_id"], "id");
    assert!(result["duration_ms"].is_u64());
    assert!(lines[0].get("duration_ms").is_none());
    let done = lines.last().unwrap();
    assert_eq!(done["etype"], DONE);
    assert!(done["duration_ms"].is_u64());
    assert_eq!(
        record(&lines[lines.len() - 2]),
        &json!({
            "kind": RUN_OUTCOME,
            "payload": {"outcome": "success", "exit_code": 0, "duration_ms": done["duration_ms"]}
        })
    );
}

#[test]
fn repeated_runs_classify_cancellation_and_step_exhaustion_separately() {
    let mut agent = Agent::new(Arc::new(FakeLlm::new(vec![])), ToolRegistry::new());
    let cancel = new_cancel();
    cancel.store(true, Ordering::Relaxed);
    let lines = trace(move |bus| {
        agent.run_on_bus("stop", bus, 1, Some(&cancel), "");
        agent.max_steps = 0;
        agent.run_on_bus("stop", bus, 2, None, "");
    });
    for (id, outcome) in [(1, "cancelled"), (2, "max_steps")] {
        let run: Vec<_> = lines.iter().filter(|line| line["task_id"] == id).collect();
        assert_eq!(record(run[0])["kind"], RUN_MANIFEST);
        let end = record(run[run.len() - 2]);
        assert_eq!(end["kind"], RUN_OUTCOME);
        assert_eq!(end["payload"]["outcome"], outcome);
        assert_eq!(end["payload"]["exit_code"], 1);
        assert_eq!(run.last().unwrap()["etype"], DONE);
    }
}

#[test]
fn direct_fallback_keeps_one_root_manifest_around_the_plan_phase() {
    let fake = FakeLlm::new(vec![
        vec![Chunk::text("invalid plan")],
        vec![Chunk::text("ok")],
    ]);
    let mut agent = Agent::new(Arc::new(fake), ToolRegistry::new());
    let lines = trace(move |bus| {
        run_with_strategy(
            &mut agent,
            "go",
            bus,
            2,
            None,
            &RunStrategy::PlanExecute(Default::default()),
        );
    });
    assert_eq!(record(&lines[0])["payload"]["strategy"], "plan_execute");
    let boundaries: Vec<_> = lines
        .iter()
        .filter_map(|line| {
            let kind = record(line)["kind"].as_str()?;
            matches!(kind, RUN_MANIFEST | RUN_OUTCOME)
                .then(|| (line["source"].as_str().unwrap(), kind))
        })
        .collect();
    assert_eq!(
        boundaries,
        [
            ("", RUN_MANIFEST),
            ("plan", RUN_MANIFEST),
            ("plan", RUN_OUTCOME),
            ("", RUN_OUTCOME)
        ]
    );
    assert_eq!(lines.last().unwrap()["etype"], DONE);
}

#[test]
fn forwarded_callback_classifies_model_failure_without_copying_error_text() {
    struct Offline;
    impl agentkit::Llm for Offline {
        fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<agentkit::Message, String> {
            unreachable!()
        }
        fn stream(
            &self,
            _: &[Value],
            _: Option<&[Value]>,
        ) -> Result<agentkit::llm::ChunkStream, String> {
            Err("HTTP 400: private error".into())
        }
    }

    let mut agent = Agent::builder(Arc::new(Offline))
        .retry_backoff_ms(0)
        .build();
    let mut events = Vec::new();
    agent.run_with_trace_events("go", None, |ev| {
        events.push(serde_json::to_value(ev).unwrap())
    });
    assert_eq!(record(&events[0])["kind"], RUN_MANIFEST);
    assert!(record(&events[0])["payload"]["model"].is_null());
    let end = record(events.last().unwrap());
    assert_eq!(end["kind"], RUN_OUTCOME);
    assert_eq!(end["payload"]["outcome"], "api_error");
    assert_eq!(end["payload"]["exit_code"], 2);
    assert!(!end.to_string().contains("private error"));
}

#[cfg(feature = "ctxman")]
#[test]
fn forwarded_bus_reports_active_managed_context() {
    let model = Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]]));
    let ctx = agentkit::ManagedContext::ephemeral(16_000, model.clone()).unwrap();
    let mut agent = Agent::builder(model).managed_context(ctx).build();
    let bus = EventBus::with_run_manifests();
    let rx = bus.subscribe();
    agent.run_on_bus("go", &bus, 3, None, "");
    let first = serde_json::to_value(rx.try_recv().unwrap()).unwrap();
    assert_eq!(record(&first)["payload"]["ctxman"], true);
    assert_eq!(record(&first)["payload"]["model"], "fake");
}

#[cfg(feature = "openai")]
#[test]
fn provider_labels_exclude_credentials_and_query_parameters() {
    use agentkit::{AnthropicLlm, Llm, OpenAiLlm};

    let compatible = OpenAiLlm::compatible(
        "https://user:private@example.test/v1?token=private",
        "private",
        "local",
    );
    let label = compatible.trace_label().unwrap();
    assert!(label.contains("local"));
    assert!(!label.contains("private"));
    assert!(!label.contains("user:"));
    let azure = OpenAiLlm::azure("https://example.test", "private", "deployment", "v1");
    assert_eq!(azure.trace_label().as_deref(), Some("azure:deployment"));
    let anthropic = AnthropicLlm::new("private", "model");
    assert_eq!(anthropic.trace_label().as_deref(), Some("anthropic:model"));
}

#[test]
fn concurrent_jobs_on_separate_buses_can_be_paired_in_one_trace() {
    let lines = trace_with_writer(|writer| {
        let barrier = Arc::new(std::sync::Barrier::new(2));
        std::thread::scope(|scope| {
            for name in ["first", "second"] {
                let bus = EventBus::with_trace(writer.clone());
                let barrier = barrier.clone();
                scope.spawn(move || {
                    let mut tools = ToolRegistry::new();
                    tools.add(name, "", json!({}), move |_| {
                        barrier.wait();
                        Ok("ok".into())
                    });
                    let model = FakeLlm::new(vec![
                        vec![Chunk::tool(0, "same", name, "{}")],
                        vec![Chunk::text(name)],
                    ]);
                    Agent::new(Arc::new(model), tools).run_on_bus("go", &bus, -1, None, "");
                });
            }
        });
    });
    let mut runs = std::collections::BTreeMap::new();
    for line in lines {
        let id = line["run_id"].as_u64().unwrap();
        runs.entry(id).or_insert_with(Vec::new).push(line);
    }
    assert_eq!(runs.len(), 2);
    for lines in runs.values() {
        let first = record(&lines[0]);
        assert_eq!(first["kind"], RUN_MANIFEST);
        let result = lines
            .iter()
            .find(|line| line["etype"] == TOOL_RESULT)
            .unwrap();
        assert_eq!(
            result["data"]["tool_result"]["name"],
            first["payload"]["tools"][0]
        );
        assert_eq!(record(&lines[lines.len() - 2])["kind"], RUN_OUTCOME);
        assert_eq!(lines.last().unwrap()["etype"], DONE);
    }
}

#[test]
fn quoting_cancellation_is_success_in_direct_and_multi_phase_runs() {
    let quoted = "(abgebrochen)";
    for strategy in [
        RunStrategy::default(),
        RunStrategy::PlanExecute(Default::default()),
    ] {
        let mut turns = vec![];
        if matches!(strategy, RunStrategy::PlanExecute(_)) {
            turns.extend([
                vec![Chunk::text(r#"["one"]"#)],
                vec![Chunk::text(quoted)],
                vec![Chunk::text("ERLEDIGT")],
            ]);
        }
        turns.push(vec![Chunk::text(quoted)]);
        let mut agent = Agent::new(Arc::new(FakeLlm::new(turns)), ToolRegistry::new());
        let lines = trace(move |bus| {
            assert_eq!(
                run_with_strategy(&mut agent, "go", bus, -1, None, &strategy),
                quoted
            );
        });
        let outcomes: Vec<_> = lines
            .iter()
            .filter(|l| record(l)["kind"] == RUN_OUTCOME)
            .collect();
        assert!(!outcomes.is_empty());
        for line in outcomes {
            assert_eq!(record(line)["payload"]["outcome"], "success");
            assert_eq!(record(line)["payload"]["exit_code"], 0);
        }
    }
}

#[test]
fn planning_rejects_malformed_output_only_at_the_root() {
    let model = FakeLlm::new(vec![vec![Chunk::text("invalid plan")]]);
    let mut agent = Agent::new(Arc::new(model), ToolRegistry::new());
    let lines = trace(move |bus| {
        run_with_strategy(
            &mut agent,
            "go",
            bus,
            -1,
            None,
            &RunStrategy::Planning(Default::default()),
        );
    });
    let outcomes: Vec<_> = lines
        .iter()
        .filter(|l| record(l)["kind"] == RUN_OUTCOME)
        .collect();
    assert_eq!(outcomes.len(), 2);
    assert_ne!(outcomes[0]["run_id"], outcomes[1]["run_id"]);
    assert_eq!(record(outcomes[0])["payload"]["outcome"], "success");
    assert_eq!(outcomes[1]["source"], "");
    assert_eq!(record(outcomes[1])["payload"]["outcome"], "invalid_plan");
    assert_eq!(record(outcomes[1])["payload"]["exit_code"], 1);
}
