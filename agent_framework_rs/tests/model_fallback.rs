use agentkit::llm::ChunkStream;
use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, Agent, Chunk, EventData, Llm, Message, SwitchLlm, MODEL_FALLBACK};
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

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
