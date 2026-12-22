//! The trace of a run: every agent event labelled with its item and attempt.

use std::sync::Arc;

use agentkit::{AgentEvent, TraceWriter};

use crate::executor::{AgentExecutor, AgentWorkPackage, AttemptEvents, PeerReviewRequest};
use crate::store::WorkStore;
use crate::tools::WorkToolCtx;

/// Attach the trace to each attempt without changing the executor fields
/// or requiring ordinary progress consumers to handle trace records.
pub(super) struct TracingExecutor {
    pub(super) executor: Box<dyn AgentExecutor>,
    pub(super) trace: Arc<TraceWriter>,
}

impl AgentExecutor for TracingExecutor {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        progress: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        let tag = format!("{}#{}", pkg.item.id, pkg.item.attempt_count + 1);
        let write = |ev: &AgentEvent| self.trace.write_event(&mit_item(ev, &tag));
        self.executor.execute_with_events(
            pkg,
            ctx,
            store,
            AttemptEvents {
                progress,
                trace: Some(&write),
            },
        )
    }

    fn peer_review(
        &self,
        req: &PeerReviewRequest,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.executor.peer_review(req, on_event)
    }

    fn approve_verify_command(&self, command: &str) -> Result<(), String> {
        self.executor.approve_verify_command(command)
    }
}

/// Beschriftet ein Agent-Ereignis mit dem Work Item, in dem es entstand.
///
/// Ohne das trüge JEDES Ereignis eines Work-Laufs ein leeres `source` und der
/// Betrachter zeigte fünf Items als EINEN Agenten. Das Tag ist `W-1#2` (Item
/// und Versuch); Schwarm-Mitglieder behalten ihre eigene Kennung dahinter
/// (`W-1#2/explorer-a`), sonst wären zwei Mitglieder in zwei Items nicht
/// auseinanderzuhalten. Nur für den TRACE — der Fortschritts-Strom, den ein
/// anderer Aufrufer sieht, bleibt unverändert.
pub(super) fn mit_item(ev: &AgentEvent, item: &str) -> AgentEvent {
    if item.is_empty() {
        return ev.clone();
    }
    let source = if ev.source.is_empty() {
        item.to_string()
    } else {
        format!("{item}/{}", ev.source)
    };
    AgentEvent {
        source,
        ..ev.clone()
    }
}
