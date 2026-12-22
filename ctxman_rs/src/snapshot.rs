//! Snapshot-Persistenz (Ersatz der DB-Persistenz aus Spec §7 für die In-Process-Bibliothek):
//! vollständiger Session-Zustand als JSON-Datei. Blob-Inhalte liegen NICHT im Snapshot —
//! sie sind content-addressed im Blob Store (Spec §2.6) und werden über denselben Store
//! wieder aufgelöst.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::domain::{Frame, Segment, Session};
use crate::error::CtxmanError;
use crate::events::Event;
use crate::session::{ContextSession, CtxmanServices};

/// Layout version written by this build. Bump it whenever the snapshot layout changes in a
/// way an older build cannot read; [`ContextSession::from_snapshot`] rejects anything newer.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Serialisierbarer Gesamtzustand einer [`ContextSession`] (ohne Dienste und ohne das
/// Event-Log — Events sind ein Abhol-Puffer, kein Zustand; `next_event_seq` bleibt erhalten,
/// damit die Event-Monotonie (Spec §6) über Snapshots hinweg gilt).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// Layout version. A file written before this field existed reads as 0; its layout is
    /// the same as version 1.
    #[serde(default)]
    pub schema_version: u32,
    pub session: Session,
    pub segments: Vec<Segment>,
    pub frames: Vec<Frame>,
    pub next_seq: i64,
    pub next_event_seq: i64,
}

impl ContextSession {
    /// Erstellt einen Snapshot des vollständigen Zustands.
    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            session: self.session.clone(),
            segments: self.segments.clone(),
            frames: self.frames.clone(),
            next_seq: self.next_seq,
            next_event_seq: self.next_event_seq,
        }
    }

    /// Restores a session from a snapshot. Validates the segment invariant I2 (Spec §2.2)
    /// again, because serde bypasses the guarded construction, and counts the externalized
    /// segments again, because older versions stored their count without the reference hint.
    pub fn from_snapshot(
        mut snapshot: SessionSnapshot,
        services: CtxmanServices,
    ) -> Result<Self, CtxmanError> {
        if snapshot.schema_version > SNAPSHOT_SCHEMA_VERSION {
            return Err(CtxmanError::Snapshot(format!(
                "snapshot schema version {} is newer than the supported version {}",
                snapshot.schema_version, SNAPSHOT_SCHEMA_VERSION
            )));
        }
        for segment in &mut snapshot.segments {
            segment.validate_invariants()?; // Spec §2.2 I2
            segment.recount_reference_hint(services.token_counter.as_ref());
        }
        let mut session = ContextSession {
            session: snapshot.session,
            segments: snapshot.segments,
            segment_index: HashMap::new(),
            frames: snapshot.frames,
            next_seq: snapshot.next_seq,
            next_event_seq: snapshot.next_event_seq,
            event_log: Vec::<Event>::new(),
            services,
        };
        session.reindex_segments();
        // A duplicate would leave a renderable segment unreachable by id.
        if session.segment_index.len() != session.segments.len() {
            return Err(CtxmanError::Snapshot("duplicate segment id".into()));
        }
        Ok(session)
    }

    /// Atomically save a readable JSON snapshot. The byte stability
    /// guarantee applies to rendered output, not snapshots.
    pub fn save_to_file(&self, path: &Path) -> Result<(), CtxmanError> {
        let json = serde_json::to_string_pretty(&self.snapshot())
            .map_err(|e| CtxmanError::Snapshot(e.to_string()))?;
        crate::storage::fs::write_atomic(path, json.as_bytes())?;
        Ok(())
    }

    /// Lädt eine Session aus einer Snapshot-JSON-Datei.
    pub fn load_from_file(path: &Path, services: CtxmanServices) -> Result<Self, CtxmanError> {
        let json = std::fs::read_to_string(path)?;
        let snapshot: SessionSnapshot =
            serde_json::from_str(&json).map_err(|e| CtxmanError::Snapshot(e.to_string()))?;
        ContextSession::from_snapshot(snapshot, services)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PolicyConfig;

    #[test]
    fn snapshot_does_not_reuse_another_writers_temp_file() {
        let policy = PolicyConfig::default_policy();
        let session = ContextSession::new(policy, CtxmanServices::default());
        let dir = std::env::temp_dir().join(format!("ctxman-{}", session.session().id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("session.json");
        let other = dir.join(format!("session.json.tmp-{}", std::process::id()));
        std::fs::write(&other, "in progress").unwrap();

        session.save_to_file(&path).unwrap();
        let services = CtxmanServices::default();
        let loaded = ContextSession::load_from_file(&path, services).unwrap();
        assert_eq!(loaded.session().id(), session.session().id());
        assert_eq!(std::fs::read_to_string(other).unwrap(), "in progress");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
