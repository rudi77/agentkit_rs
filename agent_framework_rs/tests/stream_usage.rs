//! The usage of a streamed call is reported once, also when the server repeats
//! the running total in every chunk (issue #591).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use agentkit::llm::{ChunkStream, Message};
use agentkit::{new_cancel, Agent, Chunk, EventData, Llm, Usage};
use serde_json::Value;

/// Chunk N has the total after N chunks: 100 input and N output tokens.
struct Repeating {
    error_at_the_end: bool,
}

impl Llm for Repeating {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        Err("not used".into())
    }

    fn stream(&self, _: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
        let chunks = (1..=5).map(|n| {
            let mut chunk = Chunk::text("x");
            chunk.usage = Chunk::usage(100, n, 0).usage;
            Ok(chunk)
        });
        let error = self
            .error_at_the_end
            .then(|| Err("content_filter".to_string()));
        Ok(Box::new(chunks.chain(error)))
    }
}

fn reported(error_at_the_end: bool, stop_after: usize) -> Vec<Usage> {
    let stop = new_cancel();
    let mut agent = Agent::builder(Arc::new(Repeating { error_at_the_end })).build();
    let mut usages = Vec::new();
    let mut texts = 0;
    agent.run_cb("go", Some(&stop), |event| match event.data {
        EventData::TokenUsage(usage) => usages.push(usage),
        EventData::TextDelta(_) => {
            texts += 1;
            stop.store(texts == stop_after, Ordering::SeqCst);
        }
        _ => {}
    });
    usages
}

fn total(output: u64) -> Option<Usage> {
    Chunk::usage(100, output, 0).usage
}

#[test]
fn a_repeated_usage_counts_once() {
    assert_eq!(reported(false, 0), Vec::from_iter(total(5)));
}

#[test]
fn a_broken_or_stopped_call_counts_too() {
    assert_eq!(reported(true, 0), Vec::from_iter(total(5)));
    assert_eq!(reported(false, 3), Vec::from_iter(total(3)));
}
