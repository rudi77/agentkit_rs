//! The `work_notice` hooks of a run: tell a person that it needs them.

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;

use agentkit::{printable_line, Cancel, WorkspaceHooks};
use serde_json::json;

use crate::model::{WorkItemId, WorkProject};
use crate::runner::NoticeReason;

/// The hooks of [`super::dispatch_with_notices`].
pub struct WorkNotices<'a> {
    /// Loads the hooks for the workspace of the project, in the executable
    /// [`WorkspaceHooks::from_env`]. Called only when a run starts.
    pub hooks: &'a dyn Fn(&str) -> WorkspaceHooks,
    /// Ends the hooks at once. The frontend sets it on Ctrl-C, together with
    /// `WorkCliDeps::cancel`. That one cannot serve for both: the wall-time
    /// budget sets it too, and its notice has to get out.
    pub stop: Cancel,
}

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
    pub(super) fn start(
        notices: Option<&WorkNotices<'_>>,
        project: &WorkProject,
        run_id: &str,
    ) -> Self {
        let thread = notices.and_then(|config| {
            let hooks = (config.hooks)(&project.workspace);
            hooks
                .has_work_notice()
                .then(|| NoticeThread::start(hooks, config.stop.clone()))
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

    /// Waits for the notices already sent, each hook bounded by its timeout.
    /// After a canceled run (Ctrl-C, `work pause`, `work cancel`) they end
    /// at once instead.
    pub(super) fn finish(self, canceled: bool) {
        let Some(thread) = self.thread else {
            return;
        };
        drop(thread.notices);
        if canceled {
            thread.stop.store(true, Ordering::SeqCst);
        }
        let _ = thread.handle.join();
    }
}

impl NoticeThread {
    fn start(hooks: WorkspaceHooks, stop: Cancel) -> Self {
        let (notices, received) = mpsc::channel();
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
    }
}
