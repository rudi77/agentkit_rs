//! A model call that the stop button ends while the provider is silent.

use super::{stopped, Cancel};
use crate::llm::{watch_caller, Chunk, ChunkStream, Llm};
use serde_json::Value;
use std::panic::resume_unwind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

const CANCEL_POLL: Duration = Duration::from_millis(50);

/// [`Llm::stream`], but a stop ends the wait for the answer and for each chunk:
/// the stream is over then, as with a stop between two chunks.
///
/// With a stop button the call runs on a thread of its own. After a stop this
/// thread stays until the provider sends something, a keep-alive is enough, or
/// the read timeout of the HTTP client ends it. There is no limit on such threads
/// as for MCP: a run leaves at most one behind, and refusing the next task would be
/// worse.
pub(super) fn open_stream(
    model: &Arc<dyn Llm>,
    messages: &[Value],
    tools: Option<&[Value]>,
    cancel: Option<&Cancel>,
) -> Result<ChunkStream, String> {
    let Some(cancel) = cancel else {
        return model.stream(messages, tools);
    };
    let (opened_tx, opened) = channel();
    // Without a buffer: the thread stays at most one chunk ahead.
    let (tx, chunks) = sync_channel(0);
    let (model, messages) = (model.clone(), messages.to_vec());
    let tools = tools.map(<[Value]>::to_vec);
    let gone = Arc::new(AtomicBool::new(false));
    let caller_gone = gone.clone();
    let worker = std::thread::Builder::new()
        .name("model-call".into())
        .spawn(move || {
            watch_caller(caller_gone);
            let mut stream = match model.stream(&messages, tools.as_deref()) {
                Ok(stream) => stream,
                Err(e) => {
                    let _ = opened_tx.send(Err(e));
                    return;
                }
            };
            drop((messages, tools));
            let _ = opened_tx.send(Ok(()));
            for chunk in &mut stream {
                let broken = chunk.is_err();
                if tx.send(Some(chunk)).is_err() || broken {
                    break;
                }
            }
            // Waits until the caller has the end or is gone. Only then the
            // stream is dropped, the same order as without the thread.
            let _ = tx.send(None);
        })
        .map_err(|e| format!("cannot start a thread for the model call: {e}"))?;
    let mut call = ModelCall {
        chunks,
        worker: Some(worker),
        cancel: cancel.clone(),
        gone,
    };
    if let Some(Err(e)) = wait(&opened, &mut call.worker, cancel) {
        return Err(e);
    }
    Ok(Box::new(call))
}

struct ModelCall {
    /// `None` is the end of the answer.
    chunks: Receiver<Option<Result<Chunk, String>>>,
    worker: Option<JoinHandle<()>>,
    cancel: Cancel,
    gone: Arc<AtomicBool>,
}

impl Drop for ModelCall {
    fn drop(&mut self) {
        self.gone.store(true, Ordering::SeqCst);
    }
}

impl Iterator for ModelCall {
    type Item = Result<Chunk, String>;

    fn next(&mut self) -> Option<Self::Item> {
        wait(&self.chunks, &mut self.worker, &self.cancel).flatten()
    }
}

/// `None`: a stop, or the thread has ended. A panic of the model goes on here.
fn wait<T>(
    values: &Receiver<T>,
    worker: &mut Option<JoinHandle<()>>,
    cancel: &Cancel,
) -> Option<T> {
    loop {
        match values.recv_timeout(CANCEL_POLL) {
            Ok(value) => return Some(value),
            Err(RecvTimeoutError::Timeout) if stopped(Some(cancel)) => return None,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(Err(panic)) = worker.take().map(JoinHandle::join) {
                    resume_unwind(panic);
                }
                return None;
            }
        }
    }
}
