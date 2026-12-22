//! An externalized segment is charged for the text the render emits in its place:
//! summary plus reference hint. Otherwise the request outgrows the budget unnoticed.

use ctxman::domain::{PolicyConfig, RenderScope, Role, SegmentState};
use ctxman::tokenization::{HeuristicTokenCounter, TokenCounter};
use ctxman::{
    AppendContent, AppendRequest, ContextSession, CtxmanError, CtxmanServices, RenderOptions,
    RenderOutput, StaticSegmentSpec,
};

fn session(policy: PolicyConfig) -> ContextSession {
    ContextSession::new(policy, CtxmanServices::default())
}

fn blob(summary: Option<&str>) -> AppendRequest {
    AppendRequest {
        content: AppendContent::Blob {
            content: b"large content".to_vec(),
            content_type: "text/plain".into(),
            summary: summary.map(str::to_string),
        },
        ..AppendRequest::inline("user_msg", Some(Role::User), "")
    }
}

/// The tokens of all text blocks in the rendered messages.
fn rendered_tokens(output: &RenderOutput) -> i64 {
    output.request_fragment["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().unwrap())
        .map(|block| {
            let text = block["text"].as_str().or(block["content"].as_str());
            i64::from(HeuristicTokenCounter.count(text.unwrap()))
        })
        .sum()
}

#[test]
fn an_appended_blob_is_charged_as_rendered() {
    for summary in [None, Some(""), Some("A log of the build.")] {
        let mut session = session(PolicyConfig::default_policy());
        session.append_segment(blob(summary)).unwrap();
        let output = session.render(RenderOptions::default()).unwrap();
        assert!(output.canonical_json.contains("expand_context_ref"));
        assert_eq!(output.tokens_total, rendered_tokens(&output), "{summary:?}");
    }
}

#[test]
fn a_segment_externalized_by_minor_gc_is_charged_as_rendered() {
    let mut policy = PolicyConfig::default_policy();
    policy.externalize_threshold_tokens = 100;
    let mut session = session(policy);
    session
        .append_segment(AppendRequest::inline(
            "tool_result",
            Some(Role::User),
            &"x".repeat(4000),
        ))
        .unwrap();
    assert_eq!(session.run_minor_gc().unwrap().externalized.len(), 1);

    let output = session.render(RenderOptions::default()).unwrap();
    assert!(output.tokens_total < 100, "{}", output.tokens_total);
    assert_eq!(output.tokens_total, rendered_tokens(&output));
}

#[test]
fn a_result_externalized_with_its_removed_tool_is_charged_as_rendered() {
    let mut session = session(PolicyConfig::default_policy());
    session
        .bump_static_epoch(vec![StaticSegmentSpec {
            kind: "tool_def".into(),
            role: None,
            content: r#"{"name":"git"}"#.into(),
            source: Some("git".into()),
        }])
        .unwrap();
    for (kind, role, text) in [
        ("tool_call", Role::Assistant, "{}"),
        ("tool_result", Role::Tool, "git output"),
    ] {
        session
            .append_segment(AppendRequest {
                tool_call_id: Some("tc-1".into()),
                source: Some("git".into()),
                ..AppendRequest::inline(kind, Some(role), text)
            })
            .unwrap();
    }
    session.bump_static_epoch(Vec::new()).unwrap();

    let result = session
        .segments()
        .iter()
        .find(|s| s.state() == SegmentState::Externalized)
        .unwrap();
    let hint = format!(
        "git output\n[content externalized — expand_context_ref(segment_id=\"{}\")]",
        result.id()
    );
    assert_eq!(result.tokens(), HeuristicTokenCounter.count(&hint));
}

#[test]
fn many_blobs_without_summary_stay_within_the_budget() {
    let mut policy = PolicyConfig::default_policy();
    policy.budget_tokens = 1000;
    let mut session = session(policy);
    let mut gc_recommended = false;
    for _ in 0..200 {
        session.append_segment(blob(None)).unwrap();
        match session.render(RenderOptions::default()) {
            Ok(output) => {
                assert!(rendered_tokens(&output) <= 1000);
                gc_recommended |= output.recommended_gc.is_some();
            }
            Err(CtxmanError::BudgetExceeded { .. }) => {
                assert!(gc_recommended, "no watermark before the budget was full");
                return;
            }
            Err(e) => panic!("{e}"),
        }
    }
    panic!("200 reference hints did not fill a budget of 1000 tokens");
}

/// Sessions saved before the hint was charged stored a blob without a summary with
/// zero tokens.
#[test]
fn a_restored_session_charges_the_hint_of_older_segments() {
    let mut session = session(PolicyConfig::default_policy());
    session.append_segment(blob(None)).unwrap();
    let expected = session.segments()[0].tokens();
    let mut old = serde_json::to_value(session.snapshot()).unwrap();
    old["segments"][0]["tokens"] = 0.into();

    let restored = ContextSession::from_snapshot(
        serde_json::from_value(old).unwrap(),
        CtxmanServices::default(),
    )
    .unwrap();
    assert!(expected > 0);
    assert_eq!(restored.segments()[0].tokens(), expected);
}

/// Root segments that a frame does not render must not use up its budget.
#[test]
fn a_frame_is_charged_only_for_what_it_renders() {
    let mut policy = PolicyConfig::default_policy();
    policy.budget_tokens = 100;
    let mut session = session(policy);
    for _ in 0..4 {
        session.append_segment(blob(None)).unwrap();
    }
    session.push_frame("sub").unwrap();
    session.append_segment(blob(Some("Task."))).unwrap();
    let options = |scope| RenderOptions {
        scope,
        ..RenderOptions::default()
    };

    let output = session.render(options(RenderScope::Frame)).unwrap();
    assert_eq!(output.tokens_total, rendered_tokens(&output));
    assert!(matches!(
        session.render(options(RenderScope::Path)),
        Err(CtxmanError::BudgetExceeded { .. })
    ));
}
