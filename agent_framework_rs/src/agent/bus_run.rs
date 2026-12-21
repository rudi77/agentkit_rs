//! A strategy can span several agent loops. Each phase has its own source
//! and clock, while the root spans all phases, including a direct fallback.

use super::{Agent, Cancel, Strategy, ABGEBROCHEN, KEINE_ANTWORT, MAX_STEPS_ERREICHT};
use crate::cli::ExitCode;
use crate::events::{AgentEvent, EventBus, EventData, DONE, FINAL, RUN_MANIFEST, RUN_OUTCOME};
use crate::strategy::NO_PLAN;
use crate::RunStrategy;
use serde_json::json;
use std::time::{Duration, Instant};

pub(crate) struct BusRun<'a> {
    bus: EventBus,
    task_id: i64,
    source: &'a str,
    started: Instant,
}

impl<'a> BusRun<'a> {
    pub fn start(
        agent: &Agent,
        bus: &EventBus,
        task_id: i64,
        source: &'a str,
        strategy: RunStrategy,
    ) -> Self {
        let run = Self {
            bus: bus.for_run(),
            task_id,
            source,
            started: Instant::now(),
        };
        if run.bus.run_id().is_some() {
            run.bus
                .publish(agent.run_manifest(strategy, task_id, source));
        }
        run
    }

    pub fn bus(&self) -> &EventBus {
        &self.bus
    }

    pub fn drive(self, agent: &mut Agent, task: &str, cancel: Option<&Cancel>) -> String {
        let mut cancelled = false;
        let answer = agent.drive(
            task,
            cancel,
            Some(self.bus.clone()),
            self.started,
            |mut ev| {
                cancelled |= ev.etype == crate::CANCELLED;
                ev.task_id = self.task_id;
                ev.source = self.source.to_owned();
                self.bus.publish(ev);
            },
        );
        self.bus
            .publish(agent.context_snapshot_event(self.task_id, self.source, None));
        self.finish(loop_failure(&answer, cancelled));
        answer
    }

    /// Strategy drivers publish their own root answer after the last phase.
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

    pub fn finish(self, failure: Option<&str>) {
        let elapsed = self.started.elapsed();
        if self.bus.run_id().is_some() {
            self.bus
                .publish(run_outcome(failure, elapsed, self.task_id, self.source));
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
    /// Nested agents publish on a private bus. The caller receives their
    /// events before the next parent event, including their own `done`.
    /// The parent ends with its outcome and emits no `done`.
    pub fn run_with_trace_events(
        &mut self,
        task: &str,
        cancel: Option<&Cancel>,
        mut on_event: impl FnMut(AgentEvent),
    ) -> String {
        let bus = EventBus::with_run_manifests().for_run();
        let helpers = bus.subscribe();
        let started = Instant::now();
        let mut forward = |mut event: AgentEvent| {
            // Helpers publish on their own threads. Drain before the next
            // parent event so the callback can stay local and synchronous.
            for nested in helpers.try_iter() {
                on_event(nested);
            }
            event.run_id = bus.run_id();
            on_event(event);
        };
        forward(self.run_manifest(RunStrategy::Direct(self.strategy), -1, ""));
        let mut cancelled = false;
        let answer = self.drive(task, cancel, Some(bus.clone()), started, |ev| {
            cancelled |= ev.etype == crate::CANCELLED;
            forward(ev);
        });
        forward(run_outcome(
            loop_failure(&answer, cancelled),
            started.elapsed(),
            -1,
            "",
        ));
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

// A model may quote the cancellation sentinel as an ordinary final answer.
fn loop_failure(answer: &str, cancelled: bool) -> Option<&str> {
    (cancelled || matches!(answer, KEINE_ANTWORT | MAX_STEPS_ERREICHT)).then_some(answer)
}

fn run_outcome(failure: Option<&str>, elapsed: Duration, task_id: i64, source: &str) -> AgentEvent {
    let (outcome, exit) = match failure {
        Some(ABGEBROCHEN) => ("cancelled", ExitCode::GeneralError),
        Some(KEINE_ANTWORT) => ("api_error", ExitCode::ApiError),
        Some(MAX_STEPS_ERREICHT) => ("max_steps", ExitCode::GeneralError),
        Some(NO_PLAN) => ("invalid_plan", ExitCode::GeneralError),
        _ => ("success", ExitCode::Success),
    };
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
