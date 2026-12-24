//! Regressionstests zu Befunden aus dem Code-Review: jeder Test nagelt ein Verhalten fest,
//! das vorher falsch war und in keiner Einzelsuite auffiel.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use ctxman::compaction::{
    CompactionModel, CompactionRequest, CompactionResult, FACT_EXTRACTION_TEMPLATE_ID,
};
use ctxman::domain::{PolicyConfig, RenderScope, Role, SegmentState, WatermarkLevel};
use ctxman::promotion::{PromotedFact, PromotionSink, VecPromotionSink};
use ctxman::{AppendRequest, ContextSession, CtxmanError, CtxmanServices, RenderOptions};

fn small_policy(budget_tokens: u32) -> PolicyConfig {
    let mut policy = PolicyConfig::default_policy();
    policy.budget_tokens = budget_tokens;
    policy
}

fn openai() -> RenderOptions {
    RenderOptions {
        provider: "openai".to_string(),
        scope: RenderScope::Path,
        turn_advance: true,
    }
}

/// Liefert für die Fact-Extraction immer "fakt"; die Zusammenfassung scheitert bei den
/// ersten `failures` Aufrufen und liefert danach `summary`.
struct ScriptedModel {
    summary: &'static str,
    failures: usize,
    compaction_calls: AtomicUsize,
}

impl CompactionModel for ScriptedModel {
    fn summarize(&self, request: &CompactionRequest) -> Result<CompactionResult, CtxmanError> {
        if request.prompt_template_id == FACT_EXTRACTION_TEMPLATE_ID {
            return Ok(CompactionResult {
                summary: "fakt".to_string(),
            });
        }
        if self.compaction_calls.fetch_add(1, Ordering::SeqCst) < self.failures {
            return Err(CtxmanError::Compaction("modell nicht erreichbar".into()));
        }
        Ok(CompactionResult {
            summary: self.summary.to_string(),
        })
    }
}

struct SharedSink(Arc<VecPromotionSink>);

impl PromotionSink for SharedSink {
    fn write(&self, fact: &PromotedFact, sink_url: &str) -> Result<(), CtxmanError> {
        self.0.write(fact, sink_url)
    }
}

fn session_with(model: ScriptedModel) -> (ContextSession, Arc<VecPromotionSink>) {
    let sink = Arc::new(VecPromotionSink::new());
    let services = CtxmanServices {
        compaction_model: Some(Box::new(model)),
        promotion_sink: Some(Box::new(SharedSink(sink.clone()))),
        clock: Box::new(|| 0),
        ..Default::default()
    };
    let mut session = ContextSession::new(small_policy(1000), services);
    for (kind, role, text) in [
        ("user_msg", Role::User, "eins"),
        ("assistant_msg", Role::Assistant, "zwei"),
    ] {
        session
            .append_segment(AppendRequest::inline(kind, Some(role), text))
            .unwrap();
    }
    session
        .append_segment(AppendRequest::inline(
            "user_msg",
            Some(Role::User),
            &"Frage".repeat(500),
        ))
        .unwrap();
    (session, sink)
}

/// Counts the calls and always finds a fact.
struct CountingModel(Arc<AtomicUsize>);

impl CompactionModel for CountingModel {
    fn summarize(&self, _: &CompactionRequest) -> Result<CompactionResult, CtxmanError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(CompactionResult {
            summary: "text".into(),
        })
    }
}

/// Without a sink the summary counts, and no call is spent on facts.
#[test]
fn a_major_gc_without_a_promotion_sink_compacts() {
    let calls = Arc::new(AtomicUsize::new(0));
    let services = CtxmanServices {
        compaction_model: Some(Box::new(CountingModel(calls.clone()))),
        ..Default::default()
    };
    let mut session = ContextSession::new(small_policy(1000), services);
    for text in ["one", "two"] {
        session
            .append_segment(AppendRequest::inline("user_msg", Some(Role::User), text))
            .unwrap();
    }
    let report = session.run_major_gc().unwrap();
    assert!(report.summary_segment_id.is_some() && !report.fact_promoted);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn emergency_render_liefert_das_fragment_nach_der_eviction() {
    let mut session = ContextSession::new(small_policy(1000), CtxmanServices::default());
    // mcp_resource: TTL 3 Züge — 525 Tokens, die im Notfall fällig sind.
    session
        .append_segment(AppendRequest::inline(
            "mcp_resource",
            Some(Role::User),
            &"ALT".repeat(700),
        ))
        .unwrap();
    for _ in 0..5 {
        session.render(openai()).unwrap();
    }
    session
        .append_segment(AppendRequest::inline(
            "user_msg",
            Some(Role::User),
            &"n".repeat(1800),
        ))
        .unwrap();

    let out = session.render(openai()).unwrap();

    assert_eq!(out.watermark, WatermarkLevel::Emergency); // Stufe VOR der Eviction.
    assert_eq!(out.tokens_total, 450);
    assert!(
        !out.canonical_json.contains("ALTALT"),
        "das Fragment enthält noch das evictete Segment"
    );
    assert!(out.canonical_json.contains("nnnn"));
}

#[test]
fn major_gc_lehnt_leere_zusammenfassung_ab_und_laesst_den_zustand_stehen() {
    let (mut session, sink) = session_with(ScriptedModel {
        summary: "  \n",
        failures: 0,
        compaction_calls: AtomicUsize::new(0),
    });
    session.drain_events();

    let result = session.run_major_gc();

    assert!(matches!(result, Err(CtxmanError::Compaction(_))));
    assert_eq!(session.segments().len(), 3);
    assert!(session
        .segments()
        .iter()
        .all(|s| s.state() == SegmentState::Live));
    assert!(session.drain_events().is_empty());
    assert!(sink.facts().is_empty());
}

#[test]
fn major_gc_retry_promotet_den_fakt_nur_einmal() {
    let (mut session, sink) = session_with(ScriptedModel {
        summary: "Zusammenfassung",
        failures: 1,
        compaction_calls: AtomicUsize::new(0),
    });

    assert!(session.run_major_gc().is_err());
    assert!(sink.facts().is_empty(), "Sink-Write vor dem Modell-Call");

    let report = session.run_major_gc().unwrap();
    assert!(report.fact_promoted);
    assert_eq!(sink.facts().len(), 1);
}

#[test]
fn snapshot_ersetzt_die_datei_ohne_temp_reste() {
    let dir = std::env::temp_dir().join(format!("ctxman_snapshot_atomar_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("snapshot.json");

    let mut session = ContextSession::new(small_policy(1000), CtxmanServices::default());
    session.save_to_file(&path).unwrap();
    session
        .append_segment(AppendRequest::inline("user_msg", Some(Role::User), "neu"))
        .unwrap();
    session.save_to_file(&path).unwrap();

    let names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["snapshot.json".to_string()]);
    let loaded = ContextSession::load_from_file(&path, CtxmanServices::default()).unwrap();
    assert_eq!(loaded.segments().len(), 1);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn openai_trennt_coalescte_textbloecke_mit_leerzeile() {
    let mut session = ContextSession::new(small_policy(1000), CtxmanServices::default());
    for text in ["Zusammenfassung.", "Naechste Frage"] {
        session
            .append_segment(AppendRequest::inline("user_msg", Some(Role::User), text))
            .unwrap();
    }

    let out = session.render(openai()).unwrap();

    assert_eq!(
        out.request_fragment["messages"][0]["content"],
        "Zusammenfassung.\n\nNaechste Frage"
    );
}

#[test]
fn expand_ref_ueber_1_mib_expandiert_gekuerzt_mit_hinweis() {
    let mut session = ContextSession::new(small_policy(1000), CtxmanServices::default());
    let total = 1_400_000; // 700 000 × "ä": Mehrbyte-Zeichen an der Schnittkante.
    let id = session
        .append_segment(AppendRequest {
            content: ctxman::AppendContent::Blob {
                content: "ä".repeat(700_000).into_bytes(),
                content_type: "text/plain".to_string(),
                summary: Some("gross".to_string()),
            },
            ..AppendRequest::inline("tool_result", Some(Role::User), "")
        })
        .unwrap();

    let out = session.expand_ref(id).unwrap();

    assert!(out.content.len() <= 1_048_576);
    assert!(out.content.starts_with("ää"));
    assert!(
        out.content
            .contains(&format!("von {total} Bytes expandiert")),
        "Hinweis fehlt: {}",
        &out.content[out.content.len() - 120..]
    );
    let expansion = session
        .segments()
        .iter()
        .find(|s| s.id() == out.expansion_segment_id)
        .unwrap();
    assert_eq!(expansion.content(), Some(out.content.as_str()));
}

#[test]
fn floats_in_tool_defs_rendern_ohne_panic_und_stabil() {
    let render = || {
        let mut session = ContextSession::new(small_policy(1000), CtxmanServices::default());
        session
            .bump_static_epoch(vec![ctxman::StaticSegmentSpec {
                kind: "tool_def".to_string(),
                role: None,
                content: r#"{"name":"t","parameters":{"properties":{"x":{"default":0.5}}}}"#
                    .to_string(),
                source: Some("core".to_string()),
            }])
            .unwrap();
        session.render(openai()).unwrap()
    };

    let (first, second) = (render(), render());

    assert!(first.canonical_json.contains(r#""default":0.5"#));
    assert_eq!(first.canonical_json, second.canonical_json);
    assert_eq!(first.cache_prefix_hash, second.cache_prefix_hash);
}

#[test]
fn minor_gc_advances_the_version_once_for_multiple_segments() {
    let mut policy = small_policy(1000);
    policy.externalize_threshold_tokens = 1;
    let ticks = AtomicUsize::new(0);
    let services = CtxmanServices {
        clock: Box::new(move || ticks.fetch_add(1, Ordering::SeqCst) as i64),
        ..Default::default()
    };
    let mut session = ContextSession::new(policy, services);
    for text in ["first result", "second result"] {
        session
            .append_segment(AppendRequest::inline("tool_result", Some(Role::User), text))
            .unwrap();
    }

    let before = session.session().context_version();
    let updated = session.session().updated_at();
    assert_eq!(session.run_minor_gc().unwrap().externalized.len(), 2);
    assert_eq!(session.session().context_version(), before + 1);
    assert!(session.session().updated_at() > updated);

    let updated = session.session().updated_at();
    assert!(session.run_minor_gc().unwrap().is_empty());
    assert_eq!(session.session().context_version(), before + 1);
    assert_eq!(session.session().updated_at(), updated);
}

#[test]
fn major_gc_advances_the_version_only_when_compaction_succeeds() {
    let (mut session, _) = session_with(ScriptedModel {
        summary: "summary",
        failures: 1,
        compaction_calls: AtomicUsize::new(0),
    });
    let before = session.session().context_version();
    assert!(session.run_major_gc().is_err());
    assert_eq!(session.session().context_version(), before);

    let report = session.run_major_gc().unwrap();
    assert_eq!(report.compacted_source_ids.len(), 2);
    assert_eq!(session.session().context_version(), before + 1);

    let next = session.run_major_gc().unwrap();
    assert!(next.summary_segment_id.is_none());
    assert_eq!(session.session().context_version(), before + 1);
}

fn framed_session() -> ContextSession {
    let services = CtxmanServices {
        compaction_model: Some(Box::new(ScriptedModel {
            summary: "frame summary",
            failures: 0,
            compaction_calls: AtomicUsize::new(0),
        })),
        promotion_sink: Some(Box::new(VecPromotionSink::new())),
        ..Default::default()
    };
    ContextSession::new(small_policy(1000), services)
}

#[test]
fn major_gc_keeps_a_summary_in_its_source_frame_until_pop() {
    let mut session = framed_session();
    let parent = session.push_frame("parent").unwrap();
    for text in ["first", "second"] {
        session
            .append_segment(AppendRequest::inline("user_msg", Some(Role::User), text))
            .unwrap();
    }
    let child = session.push_frame("child").unwrap();
    let id = session.run_major_gc().unwrap().summary_segment_id.unwrap();
    let summary = session.segments().iter().find(|s| s.id() == id).unwrap();
    assert_eq!(summary.frame_id(), Some(parent));

    session.pop_frame(child, "child result", None).unwrap();
    let out = session
        .render(RenderOptions {
            scope: RenderScope::Frame,
            ..openai()
        })
        .unwrap();
    assert!(out.canonical_json.contains("frame summary"));

    session.pop_frame(parent, "parent result", None).unwrap();
    let out = session.render(openai()).unwrap();
    assert!(out.canonical_json.contains("parent result"));
    assert!(!out.canonical_json.contains("frame summary"));
}

#[test]
fn major_gc_preserves_root_scope_for_mixed_windows() {
    let mut session = framed_session();
    for label in ["parent", "child"] {
        session.push_frame(label).unwrap();
        session
            .append_segment(AppendRequest::inline("user_msg", Some(Role::User), label))
            .unwrap();
    }
    let id = session.run_major_gc().unwrap().summary_segment_id.unwrap();
    let summary = session.segments().iter().find(|s| s.id() == id).unwrap();
    assert_eq!(summary.frame_id(), None);
}
