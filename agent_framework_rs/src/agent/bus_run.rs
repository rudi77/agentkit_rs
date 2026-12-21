//! A strategy can span several agent loops. Each phase has its own source
//! and clock, while the root spans all phases, including a direct fallback.

use super::{Agent, Cancel, Strategy, ABGEBROCHEN, KEINE_ANTWORT, MAX_STEPS_ERREICHT};
use crate::cli::{classify_outcome, ExitCode};
use crate::events::{AgentEvent, EventBus, EventData, DONE, FINAL, RUN_MANIFEST, RUN_OUTCOME};
use crate::RunStrategy;
use serde_json::json;
use std::time::{Duration, Instant};

pub(crate) struct BusRun<'a> {
    bus: &'a EventBus,
    task_id: i64,
    source: &'a str,
    started: Instant,
}

impl<'a> BusRun<'a> {
    pub fn start(
        agent: &Agent,
        bus: &'a EventBus,
        task_id: i64,
        source: &'a str,
        strategy: RunStrategy,
    ) -> Self {
        let run = Self {
            bus,
            task_id,
            source,
            started: Instant::now(),
        };
        if bus.run_manifests() {
            bus.publish(agent.run_manifest(strategy, task_id, source));
        }
        run
    }

    pub fn drive(self, agent: &mut Agent, task: &str, cancel: Option<&Cancel>) -> String {
        let answer = agent.drive(
            task,
            cancel,
            Some(self.bus.clone()),
            self.started,
            |mut ev| {
                ev.task_id = self.task_id;
                ev.source = self.source.to_owned();
                self.bus.publish(ev);
            },
        );
        self.bus
            .publish(agent.context_snapshot_event(self.task_id, self.source, None));
        self.finish(&answer);
        answer
    }

    /// Multi-phase drivers publish their own root answer only on success.
    pub fn publish_final(&self, answer: &str) {
        self.bus.publish(
            AgentEvent::with_meta(
                FINAL,
                EventData::Final(answer.to_owned()),
                self.task_id,
                self.source.to_owned(),
            )
            .with_duration(self.started.elapsed()),
        );
    }

    pub fn finish(self, answer: &str) {
        let elapsed = self.started.elapsed();
        if self.bus.run_manifests() {
            self.bus
                .publish(run_outcome(answer, elapsed, self.task_id, self.source));
        }
        self.bus.publish(
            AgentEvent::with_meta(DONE, EventData::Done, self.task_id, self.source.to_owned())
                .with_duration(elapsed),
        );
    }
}

impl Agent {
    /// Like [`Agent::run_with_events`], including the opening manifest and
    /// closing outcome for callers that forward the callback to a trace.
    /// The callback stays synchronous and receives no bus-only `done` event.
    pub fn run_with_trace_events(
        &mut self,
        task: &str,
        cancel: Option<&Cancel>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> String {
        let started = Instant::now();
        on_event(self.run_manifest(RunStrategy::Direct(self.strategy), -1, ""));
        let answer = self.drive(task, cancel, None, started, &mut on_event);
        on_event(run_outcome(&answer, started.elapsed(), -1, ""));
        answer
    }

    fn run_manifest(&self, strategy: RunStrategy, task_id: i64, source: &str) -> AgentEvent {
        let strategy = match strategy {
            RunStrategy::Direct(Strategy::React) => "react",
            RunStrategy::Direct(Strategy::Plan) => "plan",
            RunStrategy::Direct(Strategy::Plain) => "plain",
            RunStrategy::PlanExecute(_) => "plan_execute",
            RunStrategy::Planning(_) => "planning",
        };
        let mut tools = self.tools.names();
        tools.sort_unstable();
        AgentEvent::structured(
            RUN_MANIFEST,
            json!({
                "model": self.llm.trace_label(),
                "strategy": strategy,
                "ctxman": self.context_managed(),
                "dry_run": self.tools.dry_run,
                "tools": tools,
                "role_dirs": self.tools.role_dirs,
                "skill_dirs": self.tools.skill_dirs,
            }),
            task_id,
            source,
        )
    }
}

fn run_outcome(answer: &str, elapsed: Duration, task_id: i64, source: &str) -> AgentEvent {
    let outcome = match answer {
        ABGEBROCHEN => "cancelled",
        KEINE_ANTWORT => "api_error",
        MAX_STEPS_ERREICHT => "max_steps",
        _ => "success",
    };
    let exit = classify_outcome(answer, false).unwrap_or(ExitCode::Success);
    AgentEvent::structured(
        RUN_OUTCOME,
        json!({
            "outcome": outcome,
            "exit_code": exit.code(),
            "duration_ms": elapsed.as_millis(),
        }),
        task_id,
        source,
    )
}
