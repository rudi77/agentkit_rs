//! agentkit-graph — graphbasiertes Wissen für agentkit: Working Graph, Canonical
//! Graph, Provenance.
//!
//! Die Arbeitsteilung im Repo:
//!
//! | Crate | Verantwortung |
//! |---|---|
//! | agentkit | führt den LLM-/Tool-Loop aus |
//! | ctxman | verwaltet den aktuellen Kontext EINES Agenten |
//! | **agentkit-graph** | speichert Wissen — dauerhaft und über Agenten hinweg |
//! | agentkit-swarm | verwaltet Agent-Actors und Peer-Kommunikation |
//!
//! > Der Graph speichert Wissen. Was davon gerade im Modellkontext landet,
//! > entscheidet der Recall — nie der Graph selbst.
//!
//! Die Abhängigkeit läuft in eine Richtung: dieses Crate kennt agentkit, agentkit
//! kennt dieses Crate nicht. Eingeklinkt wird über die vorhandene Naht — Tools in
//! eine [`ToolRegistry`](agentkit::ToolRegistry).
//!
//! ```
//! use std::sync::Arc;
//! use agentkit_graph::{
//!     ClaimDraft, ClaimStatus, GraphAccess, GraphQuery, GraphStore, GraphWriteCommand, SourceDraft,
//! };
//!
//! let store = Arc::new(GraphStore::in_memory());
//! // Autor, Lauf und Ziel-Scope kommen aus dem Zugriff, nicht aus dem Aufruf.
//! let access = GraphAccess::session("tester", "agentkit-rs", "run-4711");
//!
//! let draft = ClaimDraft::new(
//!     "Parallele Tool-Aufrufe",
//!     "verursachen",
//!     "Session-Konkurrenz",
//!     SourceDraft::new("test_run").excerpt("cargo test mcp:: — 2 Fehlschläge"),
//! )
//! .status(ClaimStatus::Observation)
//! .confidence(0.82);
//!
//! let receipt = store.submit(GraphWriteCommand::RecordClaim(draft), &access).unwrap();
//! // Der Commit ist synchron: ab hier sieht JEDER Leser die Aussage.
//! let claim_id = receipt.claim_id.clone().unwrap();
//!
//! let index = store.snapshot();
//! let found = agentkit_graph::retrieval::search(
//!     &index,
//!     &access.view,
//!     &GraphQuery::text("Was ist über parallele Tool-Aufrufe bekannt?"),
//! );
//! assert_eq!(found.claims.len(), 1);
//! assert_eq!(found.claims[0].claim.id, claim_id);
//! ```

pub mod access;
pub mod cli;
pub mod compare;
pub mod consolidate;
pub mod error;
mod evidence;
pub mod export;
pub mod federation;
pub mod maintain;
pub mod model;
pub mod okf;
pub mod retrieval;
#[allow(clippy::unnecessary_map_or)]
pub mod secrets;
mod seed_index;
pub mod store;
pub mod tools;
pub mod trust;
pub mod write;

pub use access::GraphAccess;
pub use consolidate::{consolidate, ConsolidationPolicy, ConsolidationReport, CONTEXT_FACT_SOURCE};
pub use error::GraphError;
pub use evidence::{GraphEvidence, USER_STATEMENT};
pub use export::{export, GraphExport};
pub use federation::{FederatedHits, GraphFederation, GraphMember, USER_PREFIX};
pub use model::{
    normalize, ClaimId, ClaimStatus, EntityId, EpisodeId, GraphClaim, GraphEntity, GraphEpisode,
    GraphLayer, GraphRevision, GraphScope, GraphSource, GraphTarget, GraphView, Retraction,
    SourceId, PROJECT_SCOPE_ID, SELF_SOURCE, USER_SCOPE_ID,
};
pub use retrieval::{GraphQuery, RecallPolicy, ScoredClaim, Subgraph};
pub use store::{GraphIndex, GraphStats, GraphStore, BUNDLE_INDEX, JOURNAL_FILE, MIGRATED_JOURNAL};
pub use tools::{register_federated_graph_tools, register_graph_tools, GRAPH_SYSTEM};
pub use write::{
    ClaimDraft, ClaimExport, EpisodeDraft, GraphReceipt, GraphWriteCommand, SourceDraft,
};
