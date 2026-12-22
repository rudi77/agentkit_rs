use agentkit::llm::ChunkStream;
use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, Agent, Chunk, EventData, Llm, Message, SwitchLlm, MODEL_FALLBACK};
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Attempt = Result<Vec<Result<Chunk, String>>, String>;

struct Script {
    attempts: Mutex<std::vec::IntoIter<Attempt>>,
    fallbacks: Vec<(String, Arc<dyn Llm>)>,
}

impl Script {
    fn new(attempts: Vec<Attempt>, models: Vec<Arc<dyn Llm>>) -> Arc<Self> {
        Arc::new(Self {
            attempts: Mutex::new(attempts.into_iter()),
            fallbacks: models
                .into_iter()
                .enumerate()
                .map(|(i, m)| (format!("backup-{i}"), m))
                .collect(),
        })
    }
}

impl Llm for Script {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        panic!("unexpected completion")
    }

    fn stream(&self, _: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
        let chunks = self
            .attempts
            .lock()
            .unwrap()
            .next()
            .expect("unexpected retry")?;
        Ok(Box::new(chunks.into_iter()))
    }

    fn stream_fallbacks(&self) -> Vec<(String, Arc<dyn Llm>)> {
        self.fallbacks.clone()
    }
}

fn agent(model: Arc<dyn Llm>) -> Agent {
    Agent::builder(model).retry_backoff_ms(0).build()
}

#[test]
fn setup_and_first_item_overloads_advance_in_order_then_reset_next_step() {
    let second = Script::new(
        vec![Ok(vec![Err(
            "Anthropic-Fehler (overloaded_error): busy".into()
        )])],
        vec![],
    );
    let third = Arc::new(FakeLlm::new(vec![vec![Chunk::tool(
        0, "id", "unknown", "{}",
    )]]));
    let primary = Script::new(
        vec![
            Err("HTTP 429 (Rate-Limit): busy".into()),
            Ok(vec![Ok(Chunk::text("done"))]),
        ],
        vec![second, third.clone()],
    );
    let mut agent = agent(Arc::new(SwitchLlm::new(primary, "primary")));
    let mut labels = Vec::new();
    let answer = agent.run_with_events("task", None, |ev| match ev.data {
        EventData::Structured { kind, payload } if kind == MODEL_FALLBACK => {
            labels.push(payload["model"].clone())
        }
        EventData::Error { error, .. } => panic!("{error}"),
        _ => {}
    });
    assert_eq!(answer, "done");
    assert_eq!(labels, ["backup-0", "backup-1"]);
    assert_eq!(third.calls(), 1);
    assert_eq!(
        third.seen_messages.lock().unwrap()[0].last().unwrap()["content"],
        "task"
    );
}

#[test]
fn any_chunk_pins_the_model_even_across_later_setup_failures() {
    for chunk in [
        Chunk::text("part"),
        Chunk::tool(0, "a", "t", "{"),
        Chunk::thinking("idea"),
        Chunk::usage(1, 2, 0),
        Chunk::default(),
    ] {
        let other = Arc::new(FakeLlm::new(vec![]));
        let primary = Script::new(
            vec![
                Ok(vec![Ok(chunk), Err("overloaded".into())]),
                Err("HTTP 529: busy".into()),
                Ok(vec![Ok(Chunk::text("recovered"))]),
            ],
            vec![other.clone()],
        );
        assert_eq!(agent(primary).run("task"), "recovered");
        assert_eq!(other.calls(), 0);
    }
}

#[test]
fn a_broken_fallback_stream_retries_on_that_model_only() {
    let second = Script::new(
        vec![
            Ok(vec![
                Ok(Chunk::text("part")),
                Err("overloaded_error".into()),
            ]),
            Ok(vec![Ok(Chunk::text("second"))]),
        ],
        vec![],
    );
    let third = Arc::new(FakeLlm::new(vec![]));
    let primary = Script::new(
        vec![Err("HTTP 529: busy".into())],
        vec![second, third.clone()],
    );
    assert_eq!(agent(primary).run("task"), "second");
    assert_eq!(third.calls(), 0);
}

#[test]
fn unrelated_errors_do_not_select_another_model() {
    for err in [
        "HTTP 400: overloaded",
        "HTTP 401: invalid key",
        "HTTP 500: busy",
        "HTTP 4290: bad status",
        "Netzwerkfehler: timeout",
        "Fehler im Stream (invalid_request): overloaded",
    ] {
        let other = Arc::new(FakeLlm::new(vec![]));
        let primary = Script::new(vec![Err(err.into()); 3], vec![other.clone()]);
        assert_eq!(agent(primary).run("task"), "(keine Antwort)");
        assert_eq!(other.calls(), 0);
    }
}

#[test]
fn exhausted_list_preserves_last_error_and_normal_retry_limit() {
    let last = Script::new(vec![Err("HTTP 529: last".into()); 3], vec![]);
    let primary = Script::new(
        vec![Ok(vec![Err(
            "Fehler im Stream (rate_limit_exceeded): busy".into(),
        )])],
        vec![last.clone()],
    );
    let mut errors = Vec::new();
    let answer = agent(primary).run_with_events("task", None, |ev| {
        if let EventData::Error { error, .. } = ev.data {
            errors.push(error);
        }
    });
    assert_eq!(answer, "(keine Antwort)");
    assert_eq!(errors, ["HTTP 529: last"]);
    assert_eq!(last.attempts.lock().unwrap().len(), 0);
}

#[test]
fn stop_on_the_switch_event_prevents_the_next_request() {
    let other = Arc::new(FakeLlm::new(vec![]));
    let primary = Script::new(vec![Err("HTTP 429".into())], vec![other.clone()]);
    let stop = new_cancel();
    agent(primary).run_with_events("task", Some(&stop), |ev| {
        if matches!(ev.data, EventData::Structured {kind, ..} if kind == MODEL_FALLBACK) {
            stop.store(true, Ordering::SeqCst);
        }
    });
    assert!(stop.load(Ordering::SeqCst));
    assert_eq!(other.calls(), 0);
}

#[test]
fn emergency_compaction_keeps_the_started_fallback_and_its_guard() {
    let backup = Script::new(
        vec![
            Ok(vec![Ok(Chunk::text("part")), Err("disconnect".into())]),
            Err("HTTP 400: context_length_exceeded".into()),
            Err("HTTP 529: busy".into()),
            Ok(vec![Ok(Chunk::text("recovered"))]),
        ],
        vec![],
    );
    let unused = Arc::new(FakeLlm::new(vec![]));
    let primary = Script::new(vec![Err("HTTP 429".into())], vec![backup, unused.clone()]);
    let router = Arc::new(SwitchLlm::new(primary, "primary"));
    let summary = Arc::new(FakeLlm::new(vec![]));
    let mut agent = agent(router.clone());
    for i in 0..10 {
        agent.memory.add_user(&format!("old task {i}"));
    }
    let answer = agent.run_with_events("task", None, |ev| {
        if matches!(ev.data, EventData::TextDelta(_)) {
            // The summary is a separate, non-streaming call.
            router.set(summary.clone(), "summary");
        }
    });
    assert_eq!(summary.complete_calls(), 1);
    assert_eq!(summary.calls(), 0);
    assert_eq!(unused.calls(), 0);
    assert_eq!(answer, "recovered");
}

#[test]
fn switching_the_primary_takes_effect_after_the_current_answer() {
    let original = Script::new(
        vec![
            Ok(vec![Ok(Chunk::text("part")), Err("disconnect".into())]),
            Ok(vec![Ok(Chunk::text("original"))]),
        ],
        vec![],
    );
    let replacement = Arc::new(FakeLlm::new(vec![vec![Chunk::text("replacement")]]));
    let router = Arc::new(SwitchLlm::new(original, "original"));
    let mut agent = agent(router.clone());
    let answer = agent.run_with_events("task", None, |ev| {
        if matches!(ev.data, EventData::TextDelta(ref text) if text == "part") {
            router.set(replacement.clone(), "replacement");
        }
    });
    assert_eq!(answer, "original");
    assert_eq!(replacement.calls(), 0);
    assert_eq!(agent.run("next task"), "replacement");
}

#[test]
fn fallback_gets_its_own_stream_retry_budget() {
    let broken = Ok(vec![Err("disconnect".into())]);
    let backup = Script::new(
        vec![
            broken.clone(),
            broken.clone(),
            Ok(vec![Ok(Chunk::text("recovered"))]),
        ],
        vec![],
    );
    let primary = Script::new(
        vec![broken.clone(), broken, Err("HTTP 429".into())],
        vec![backup],
    );
    assert_eq!(agent(primary).run("task"), "recovered");
}

#[test]
fn switching_during_backoff_keeps_the_primary_paired_with_its_fallbacks() {
    let backup = Arc::new(FakeLlm::new(vec![vec![Chunk::text("backup")]]));
    let original = Script::new(
        vec![
            Err("Netzwerkfehler: timeout".into()),
            Err("HTTP 429".into()),
        ],
        vec![backup.clone()],
    );
    let replacement = Arc::new(FakeLlm::new(vec![vec![Chunk::text("replacement")]]));
    let router = Arc::new(SwitchLlm::new(original, "original"));
    let mut agent = Agent::builder(router.clone())
        .retry_backoff_ms(1)
        .connect_retry_budget(std::time::Duration::from_secs(10))
        .build();
    let answer = agent.run_with_events("task", None, |ev| {
        if matches!(ev.data, EventData::Structured {kind, ..} if kind == agentkit::CONNECT_RETRY) {
            router.set(replacement.clone(), "replacement");
        }
    });
    assert_eq!(answer, "backup");
    assert_eq!(backup.calls(), 1);
    assert_eq!(replacement.calls(), 0);
    assert_eq!(agent.run("next task"), "replacement");
}

/// A model with its own quota.
struct Limited {
    key: &'static str,
    script: Arc<Script>,
}

impl Llm for Limited {
    fn complete(&self, m: &[Value], t: Option<&[Value]>) -> Result<Message, String> {
        self.script.complete(m, t)
    }

    fn stream(&self, m: &[Value], t: Option<&[Value]>) -> Result<ChunkStream, String> {
        self.script.stream(m, t)
    }

    fn stream_fallbacks(&self) -> Vec<(String, Arc<dyn Llm>)> {
        self.script.stream_fallbacks()
    }

    fn rate_limit_key(&self) -> Option<String> {
        Some(self.key.to_string())
    }
}

fn limited(key: &'static str, attempts: Vec<Attempt>, models: Vec<Arc<dyn Llm>>) -> Arc<Limited> {
    Arc::new(Limited {
        key,
        script: Script::new(attempts, models),
    })
}

fn text(answer: &str) -> Attempt {
    Ok(vec![Ok(Chunk::text(answer))])
}

/// A `Retry-After` counts for the model that sent it: the fallback answers at
/// once, the next request to the primary waits, also from another agent.
#[test]
fn a_fallback_does_not_wait_for_the_window_of_the_primary() {
    let window = Duration::from_millis(1500);
    let backup = limited("gate-backup", vec![text("from backup")], vec![]);
    let busy = "HTTP 429 (Rate-Limit), Retry-After: 1.5s: busy".to_string();
    let primary = limited("gate-primary", vec![Err(busy)], vec![backup]);
    let build = |model: Arc<dyn Llm>| Agent::builder(model).retry_backoff_ms(1).build();

    let start = Instant::now();
    let mut first = build(Arc::new(SwitchLlm::new(primary, "primary")));
    assert_eq!(first.run("task"), "from backup");
    assert!(start.elapsed() < window / 2, "{:?}", start.elapsed());

    // Another instance of the same model, as a sub-agent may have.
    let same_model = limited("gate-primary", vec![text("from primary")], vec![]);
    assert_eq!(build(same_model).run("task"), "from primary");
    assert!(start.elapsed() >= window, "{:?}", start.elapsed());
}
