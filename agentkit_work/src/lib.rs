//! agentkit-work — Arbeits-Runtime für agentkit: Work Items, die einen
//! einzelnen Agent-Lauf überleben.
//!
//! Die Arbeitsteilung im Repo:
//!
//! | Crate | Verantwortung |
//! |---|---|
//! | agentkit | führt den LLM-/Tool-Loop EINES Agenten aus |
//! | ctxman | verwaltet den aktuellen Kontext eines Agenten |
//! | agentkit-graph | speichert Wissen — dauerhaft und über Agenten hinweg |
//! | agentkit-swarm | verwaltet Agent-Actors und Peer-Kommunikation |
//! | **agentkit-work** | zerlegt ein Vorhaben in Work Items und arbeitet sie ab — **überlebt den Prozess** |
//!
//! > Der Graph speichert Wissen, agentkit-work speichert Fortschritt: welche
//! > Teilaufgabe ist offen, wer bearbeitet sie, was ist schon geprüft, wo wird
//! > nach einem Absturz weitergemacht.
//!
//! Die Abhängigkeit läuft in eine Richtung: dieses Crate kennt agentkit,
//! agentkit kennt dieses Crate nicht. Eingeklinkt wird über dieselbe Naht wie
//! agentkit-graph — Tools in eine `ToolRegistry` (`tools.rs`).
//!
//! Dieses Modul enthält den Domänenkern, den persistenten Store, Scheduler,
//! Recovery, die Work-Tools sowie den Executor/Runner (Schritte 1–5 des
//! Plans): reine Datenstrukturen, eine Ereignis-Projektion, ein Journal, das
//! einen Prozessabsturz überlebt, und die Worker-Schleife, die einen Lauf
//! bis zum Abschluss (oder Abbruch/Budget/Blockade) abarbeitet. Die CLI
//! folgt in einem späteren Schritt.

pub mod cli;
pub mod control;
mod delivery;
pub mod error;
pub mod event;
pub mod executor;
pub mod git;
pub mod graph;
pub mod model;
pub mod recovery;
pub mod runner;
pub mod scheduler;
pub mod state;
pub mod store;
pub mod tools;

pub use cli::{
    dispatch, dispatch_with_io, dispatch_with_notices, LlmBuilder, WorkCliDeps, WorkNotices,
};
pub use error::WorkError;
pub use event::{WorkEvent, AUTOMATED_TESTS_BY, COMPOSITE_BY, HUMAN_BY, PEER_REVIEW_BY};
pub use executor::{
    parse_peer_verdict, AgentExecutor, AgentWorkPackage, CodingAgentExecutor, PeerReviewRequest,
    PeerVerdict, APPROVAL_STOPPED, PEER_VERDICT_APPROVED, PEER_VERDICT_REJECTED,
};
pub use graph::{ClaimText, GraphGateway, WorkProvenance};
pub use model::{
    id_order, item_branch_name, now_ms, slug, ArtifactId, ArtifactKind, AttemptId, AttemptStatus,
    AttemptUsage, AttemptVerification, CompletionReason, ExecutorKind, FailureInfo, FailureKind,
    ProjectId, ProjectStatus, RunId, RunStatus, VerificationPolicy, WorkArtifact, WorkAttempt,
    WorkBudget, WorkItem, WorkItemId, WorkItemKind, WorkItemStatus, WorkLease, WorkProject,
    WorkRun, RETRY_BACKOFF_CAP_SECS,
};
pub use recovery::{recover_all, recover_pending_promotions, RecoveryReport};
pub use runner::{
    ensure_plan_item, ensure_reviewed_plan_item, run_to_completion, NoticeReason, RunOutcome,
    RunnerConfig, WorkProgress,
};
pub use scheduler::{decide, Decision};
pub use state::{PlanShape, RemainingUsage, UsageTotals, WorkState};
pub use store::{MigrationReport, WorkStore, JOURNAL_FILE};
pub use tools::{register_work_tools, CriterionCheck, WorkSubmission, WorkToolCtx, WORK_SYSTEM};
