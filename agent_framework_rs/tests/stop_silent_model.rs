//! A stop also ends a run while the provider sends nothing (issue #588).

use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentkit::llm::{ChunkStream, Message};
use agentkit::{new_cancel, Agent, Cancel, Chunk, Llm};
use serde_json::Value;

/// The provider stays silent until the test ends: before the answer starts, or
/// after its first text. The user presses stop then.
struct Silent {
    stop: Cancel,
    first: Option<&'static str>,
    never: Mutex<Option<Receiver<()>>>,
}

impl Llm for Silent {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        Err("not used".into())
    }

    fn stream(&self, _: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
        let never = self.never.lock().unwrap().take().expect("one call");
        let Some(first) = self.first else {
            self.stop.store(true, Ordering::SeqCst);
            let _ = never.recv();
            return Err("too late".into());
        };
        let rest = std::iter::once_with(move || never.recv()).map(|_| Ok(Chunk::text("too late")));
        Ok(Box::new(
            std::iter::once(Ok(Chunk::text(first))).chain(rest),
        ))
    }
}

/// The result of the run and the last message of its history.
fn stopped_run(first: Option<&'static str>) -> (String, Value) {
    let (_provider, never) = channel();
    let stop = new_cancel();
    let llm = Silent {
        stop: stop.clone(),
        first,
        never: Mutex::new(Some(never)),
    };
    let (tx, ended) = channel();
    std::thread::spawn(move || {
        let mut agent = Agent::builder(Arc::new(llm)).build();
        let answer = agent.run_cb("go", Some(&stop), |event| {
            if event.etype == agentkit::events::TEXT_DELTA {
                stop.store(true, Ordering::SeqCst);
            }
        });
        let last = agent.memory.messages.last().cloned().unwrap();
        tx.send((answer, last)).unwrap();
    });
    ended
        .recv_timeout(Duration::from_secs(20))
        .expect("the run goes on after the stop")
}

#[test]
fn a_stop_does_not_wait_for_the_start_of_the_answer() {
    assert_eq!(stopped_run(None).0, "(abgebrochen)");
}

#[test]
fn a_stop_does_not_wait_for_the_next_chunk() {
    let (answer, last) = stopped_run(Some("The "));
    assert_eq!(answer, "(abgebrochen)");
    assert_eq!(last["content"], "The ", "the shown text stays");
}

struct Broken;

impl Llm for Broken {
    fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<Message, String> {
        Err("not used".into())
    }

    fn stream(&self, _: &[Value], _: Option<&[Value]>) -> Result<ChunkStream, String> {
        panic!("model broken")
    }
}

/// A panic of the model is no silent end of the answer.
#[test]
fn a_panic_of_the_model_reaches_the_caller() {
    let run = std::thread::spawn(|| {
        let mut agent = Agent::builder(Arc::new(Broken)).build();
        agent.run_cb("go", Some(&new_cancel()), |_| {})
    });
    let panic = run.join().unwrap_err();
    assert_eq!(panic.downcast_ref::<&str>(), Some(&"model broken"));
}

/// A server that sends nothing but keep-alives: the connection ends with the run.
#[cfg(feature = "openai")]
#[test]
fn a_stop_closes_the_connection() {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let stop = new_cancel();
    let pressed = stop.clone();
    let (tx, closed) = channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 65536]);
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        stream.write_all(head.as_bytes()).unwrap();
        while stream.write_all(b": keep-alive\n\n").is_ok() {
            std::thread::sleep(Duration::from_millis(20));
            pressed.store(true, Ordering::SeqCst);
        }
        tx.send(()).unwrap();
    });
    let llm = agentkit::OpenAiLlm::compatible(&url, "k", "m");
    let mut agent = Agent::builder(Arc::new(llm)).build();
    assert_eq!(agent.run_cb("go", Some(&stop), |_| {}), "(abgebrochen)");
    closed
        .recv_timeout(Duration::from_secs(20))
        .expect("the connection stays open after the stop");
}
