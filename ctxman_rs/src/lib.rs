//! # ctxman — Context-Management für LLM-Agents (Rust-Port)
//!
//! Rust-Port des deterministischen Cores von ctxman (C#/.NET 9, `docs/ctxman-spec.md` v0.2).
//! Mentales Modell: Speicherverwaltung — Static-Region (Stack), Working Set (Heap),
//! Garbage Collector (Externalisierung, Eviction, Compaction, Promotion).
//!
//! Eigenständige, synchrone Bibliothek ohne Web-Interface: der Host (z. B. ein Agent-Loop)
//! ruft `ContextSession` direkt auf. ctxman ruft **nie** selbst das LLM des Agents auf
//! (Spec Non-Goal N1) — Compaction/Promotion laufen über vom Host implementierte Traits.

pub mod compaction;
pub mod domain;
pub mod error;
pub mod events;
pub mod gc;
#[cfg(feature = "http")]
pub mod http;
pub mod promotion;
pub mod rendering;
pub mod session;
pub mod snapshot;
pub mod storage;
pub mod tokenization;

pub use error::CtxmanError;
pub use events::{Event, EventSink, JsonlEventSink};
pub use rendering::{StaticRegionDiffResult, StaticSegmentSpec};
pub use session::{
    AppendContent, AppendOutcome, AppendRequest, ArchiveOutcome, ContextSession, CtxmanServices,
    CtxmanStore, EpochDiffOutcome, ExpandOutcome, MajorGcReport, MinorGcReport, PopOutcome,
    RefPage, RenderOptions, RenderOutput,
};
pub use snapshot::SessionSnapshot;
