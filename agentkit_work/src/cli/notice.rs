//! The `work_notice` hooks of a run: tell a person that it needs them.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use agentkit::{new_cancel, printable_line, Cancel, WorkspaceHooks};
use serde_json::json;

use crate::model::{CompletionReason, WorkItemId, WorkProject};
use crate::runner::NoticeReason;

/// Runs the hooks on a thread of its own, one notice after the other: a slow
/// command must not hold up the coordinator, which starts items and watches
/// for a stop and the wall-time budget.
pub(super) struct NoticeHooks {
    /// `None` without a `work_notice` hook.
    thread: Option<NoticeThread>,
    project: String,
    title: String,
    run_id: String,
}

struct NoticeThread {
    notices: Sender<serde_json::Value>,
    handle: JoinHandle<()>,
    stop: Cancel,
}

impl NoticeHooks {
    /// Loads the hooks from where the item agents get theirs
    /// ([`agentkit::Hooks::from_env`]).
    pub(super) fn start(project: &WorkProject, run_id: &str) -> Self {
        let hooks = WorkspaceHooks::from_env(&project.workspace);
        let thread = hooks.has_work_notice().then(|| {
            let (notices, received) = mpsc::channel();
            let stop = new_cancel();
            let hook_stop = stop.clone();
            let handle = std::thread::spawn(move || {
                for notice in received {
                    hooks.work_notice(&notice, &hook_stop);
                }
            });
            NoticeThread {
                notices,
                handle,
                stop,
            }
        });
        NoticeHooks {
            thread,
            project: project.id.clone(),
            title: printable_line(&project.title),
            run_id: run_id.to_string(),
        }
    }

    pub(super) fn send(&self, reason: NoticeReason, items: &[WorkItemId], text: &str) {
        let Some(thread) = &self.thread else {
            return;
        };
        let _ = thread.notices.send(json!({
            "event": "work_notice",
            "reason": reason.as_str(),
            "project": self.project,
            "title": self.title,
            "run": self.run_id,
            "items": items,
            "text": printable_line(text),
        }));
    }

    /// Waits for the hooks still running, each bounded by its timeout. A stop
    /// request ends them. `ended` is how the run ended, `None` for an error.
    pub(super) fn finish(self, cancel: &Cancel, ended: Option<CompletionReason>) {
        let Some(thread) = self.thread else {
            return;
        };
        drop(thread.notices);
        // The wall-time budget sets the same switch to stop the attempts. A
        // run that was not canceled must still get its notice out; from here
        // on the switch means a stop request again.
        if ended.is_some_and(|reason| reason != CompletionReason::Canceled) {
            cancel.store(false, Ordering::SeqCst);
        }
        while !thread.handle.is_finished() {
            if cancel.load(Ordering::SeqCst) {
                thread.stop.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = thread.handle.join();
    }
}
