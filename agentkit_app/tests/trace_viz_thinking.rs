//! `thinking_delta` from the core's trace writer to the viewer: written to the
//! file (unlike `text_delta`), read back as its own variant, labelled in the
//! timeline. Lives here for the same reason as `trace_viz_vertrag.rs`: only
//! agentkit-app knows both crates.
#![cfg(feature = "viz")]

use agentkit::trace::TraceWriter;
use agentkit::{AgentEvent, EventData};
use agentkit_viz::{TraceData, TraceReader};

#[test]
fn thinking_delta_reaches_the_viewer() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "agentkit-trace-viz-thinking-{}-{nanos}",
        std::process::id()
    ));
    let writer = TraceWriter::create(&dir).expect("create trace directory");
    writer.write_event(&AgentEvent::with_meta(
        agentkit::THINKING_DELTA,
        EventData::thinking_delta("Weighing options.".into()),
        7,
        "explorer:a".into(),
    ));
    let mut reader = TraceReader::open(writer.path());
    let events = reader.read_new().expect("trace readable").events;
    drop(writer);
    std::fs::remove_dir_all(&dir).unwrap();

    assert_eq!(events.len(), 1);
    let ev = &events[0];
    assert_eq!(ev.etype, agentkit::THINKING_DELTA);
    assert_eq!(ev.source, "explorer:a");
    match &ev.data {
        TraceData::ThinkingDelta(t) => assert_eq!(t, "Weighing options."),
        other => panic!("wrong variant: {other:?}"),
    }
    assert_eq!(
        agentkit_viz::project::label_of(&ev.data),
        "thinking: Weighing options."
    );
}
