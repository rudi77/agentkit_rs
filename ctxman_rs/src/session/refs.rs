//! Page Fault / Lazy Expansion (Spec §3.4; Port von `RefEndpoints.ExpandRefAsync` plus der
//! Client-SDK-Rolle aus Spec §3.4): Blob laden, `last_referenced_turn` setzen, `ref_expanded`
//! emittieren und den Inhalt als `ref_expansion`-Segment (kurze TTL) anhängen.

use serde_json::json;
use ulid::Ulid;

use super::append::MAX_INLINE_CONTENT_BYTES;
use super::{AppendContent, AppendRequest, ContextSession};
use crate::domain::{Role, SegmentState};
use crate::error::CtxmanError;
use crate::events::types;

/// The returned content exactly matches the new `ref_expansion` segment.
/// For blobs over 1 MiB, use [`ContextSession::expand_ref_page`] to read
/// the complete text across multiple calls without a truncation notice.
#[derive(Debug, Clone, PartialEq)]
pub struct ExpandOutcome {
    pub content: String,
    pub content_type: String,
    /// ID des neu angelegten `ref_expansion`-Segments (sehr kurze TTL — kann erneut
    /// eingesammelt werden, Spec §2.3).
    pub expansion_segment_id: Ulid,
}

/// Spec §3.2.2: Externalisierung schreibt Blobs als text/plain; charset=utf-8 — Default,
/// falls der BlobRef keinen Content-Type trägt.
const DEFAULT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";

impl ContextSession {
    /// Expand an externalized segment once. Evicted or compacted segments and
    /// missing blobs return [`CtxmanError::RefGone`] with the remaining details.
    pub fn expand_ref(&mut self, segment_id: Ulid) -> Result<ExpandOutcome, CtxmanError> {
        self.ensure_active()?;
        let (mut content, content_type) = self.read_ref(segment_id)?;
        // Fit the legacy single-shot response before recording any mutations.
        // Keep the existing truncation notice for callers of this API.
        let total = content.len();
        if total > MAX_INLINE_CONTENT_BYTES {
            let mut cut = MAX_INLINE_CONTENT_BYTES - 256; // Leave room for the notice.
            while !content.is_char_boundary(cut) {
                cut -= 1;
            }
            content.truncate(cut);
            content.push_str(&format!(
                "\n[gekürzt: {cut} von {total} Bytes expandiert, {} Bytes fehlen — Inline-Limit 1 MiB]",
                total - cut
            ));
        }
        self.append_expansion(segment_id, content, content_type)
    }

    /// Expand one page of decoded UTF-8 text. The offset and page size count
    /// bytes, not characters. Use the returned offset to continue at the next
    /// character. An invalid range never changes the session or its event log.
    pub fn expand_ref_page(
        &mut self,
        segment_id: Ulid,
        offset: usize,
        max_bytes: usize,
    ) -> Result<(ExpandOutcome, Option<usize>), CtxmanError> {
        self.ensure_active()?;
        let (text, content_type) = self.read_ref(segment_id)?;
        let invalid = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid expansion offset or page too small for the next UTF-8 character",
            )
        };
        let rest = text.get(offset..).ok_or_else(invalid)?;
        let mut size = rest.len().min(max_bytes).min(MAX_INLINE_CONTENT_BYTES);
        while !rest.is_char_boundary(size) {
            size -= 1;
        }
        if max_bytes == 0 || (size == 0 && !text.is_empty()) {
            return Err(invalid().into());
        }
        let next = (size < rest.len()).then_some(offset + size);
        let page = self.append_expansion(segment_id, rest[..size].to_owned(), content_type)?;
        Ok((page, next))
    }

    /// The full original content of a segment in any state, read from the blob
    /// store if it was externalized. Unlike [`ContextSession::expand_ref`] this
    /// is no page fault: nothing is appended, referenced or recorded.
    pub fn original_content(&self, segment_id: Ulid) -> Result<String, CtxmanError> {
        let segment = self.segment(segment_id)?;
        if let Some(content) = segment.content() {
            return Ok(content.to_string());
        }
        let blob_ref = segment.blob_ref().expect("I2: content or blob_ref is set");
        let bytes = self.services.blob_store.get(&blob_ref.key)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn read_ref(&self, segment_id: Ulid) -> Result<(String, String), CtxmanError> {
        let segment = self.segment(segment_id)?;

        let expandable = segment.state() == SegmentState::Externalized
            && segment
                .blob_ref()
                .map(|b| self.services.blob_store.exists(&b.key).unwrap_or(false))
                .unwrap_or(false);

        if !expandable {
            // Spec §4.3 / §7.1: nicht mehr live (evicted/compacted/gesweept) ⇒ Restinformation.
            return Err(CtxmanError::RefGone {
                summary: segment.summary().map(str::to_string),
                origin: segment.origin().map(str::to_string),
            });
        }

        let blob_ref = segment
            .blob_ref()
            .expect("expandable ⇒ blob_ref vorhanden")
            .clone();
        let bytes = self.services.blob_store.get(&blob_ref.key)?;
        let content_type = if blob_ref.content_type.trim().is_empty() {
            DEFAULT_CONTENT_TYPE.to_string()
        } else {
            blob_ref.content_type.clone()
        };
        Ok((String::from_utf8_lossy(&bytes).into_owned(), content_type))
    }

    fn append_expansion(
        &mut self,
        segment_id: Ulid,
        content: String,
        content_type: String,
    ) -> Result<ExpandOutcome, CtxmanError> {
        let now = (self.services.clock)();
        let current_turn = self.session.current_turn();

        // Spec §3.4: Page Fault setzt last_referenced_turn des Ursprungssegments := current_turn
        // (approximierte Liveness statt reiner Heuristik).
        self.segment_mut(segment_id)?
            .mark_referenced(current_turn)?;

        self.record_event(
            types::REF_EXPANDED,
            json!({ "segment_id": segment_id.to_string() }),
            now,
        );

        // Spec §3.4 (SDK-Rolle): Ergebnis als kind=ref_expansion-Segment anhängen — sehr kurze
        // TTL (Spec §2.3), es kann erneut eingesammelt werden.
        let expansion_segment_id = self.append_segment(AppendRequest {
            kind: "ref_expansion".to_string(),
            role: Some(Role::User),
            content: AppendContent::Inline(content.clone()),
            source: None,
            tool_call_id: None,
            pinned: false,
            refetchable: false,
            origin: None,
        })?;

        Ok(ExpandOutcome {
            content,
            content_type,
            expansion_segment_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::PolicyConfig;
    use crate::CtxmanServices;

    #[test]
    fn expansion_pages_preserve_utf8_and_reject_bad_offsets_before_mutation() {
        let mut session =
            ContextSession::new(PolicyConfig::default_policy(), CtxmanServices::default());
        let text = format!("{}💡end", "x".repeat(MAX_INLINE_CONTENT_BYTES - 1));
        let id = session
            .append_segment(AppendRequest {
                content: AppendContent::Blob {
                    content: text.as_bytes().to_vec(),
                    content_type: "text/plain".into(),
                    summary: Some("summary".into()),
                },
                ..AppendRequest::inline("tool_result", Some(Role::User), "")
            })
            .unwrap();

        let events = session.events().len();
        let version = session.session().context_version();
        for (offset, size) in [
            (MAX_INLINE_CONTENT_BYTES, 10),
            (MAX_INLINE_CONTENT_BYTES - 1, 3),
            (usize::MAX, 10),
            (0, 0),
        ] {
            assert!(session.expand_ref_page(id, offset, size).is_err());
        }
        assert_eq!(session.segments().len(), 1);
        assert_eq!(session.events().len(), events);
        assert_eq!(session.session().context_version(), version);

        let (first, next) = session.expand_ref_page(id, 0, usize::MAX).unwrap();
        assert_eq!(next, Some(MAX_INLINE_CONTENT_BYTES - 1));
        let (last, end) = session.expand_ref_page(id, next.unwrap(), 10).unwrap();
        assert_eq!(end, None);
        assert_eq!(last.content, "💡end");
        assert_eq!(first.content + &last.content, text);
    }
}
