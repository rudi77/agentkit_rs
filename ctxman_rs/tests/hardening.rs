//! Archived sessions are read-only, snapshots carry a schema version, and segment lookup
//! stays correct while the segment list is reshaped (epoch bump) or restored from a snapshot.

use ctxman::domain::{PolicyConfig, Role, SessionStatus};
use ctxman::snapshot::SNAPSHOT_SCHEMA_VERSION;
use ctxman::{
    AppendRequest, ContextSession, CtxmanError, CtxmanServices, SessionSnapshot, StaticSegmentSpec,
};
use ulid::Ulid;

fn new_session() -> ContextSession {
    ContextSession::new(PolicyConfig::default_policy(), CtxmanServices::default())
}

fn system_prompt(text: &str) -> StaticSegmentSpec {
    StaticSegmentSpec {
        kind: "system_prompt".into(),
        role: Some(Role::System),
        content: text.into(),
        source: None,
    }
}

fn user(session: &mut ContextSession, text: &str) -> Ulid {
    session
        .append_segment(AppendRequest::inline("user_msg", Some(Role::User), text))
        .unwrap()
}

fn is_pinned(session: &ContextSession, id: Ulid) -> bool {
    session
        .segments()
        .iter()
        .find(|s| s.id() == id)
        .unwrap()
        .pinned()
}

#[test]
fn archived_session_rejects_every_mutation_and_stays_unchanged() {
    let mut session = new_session();
    let id = user(&mut session, "hello");
    let frame = session.push_frame("sub").unwrap();
    session.archive().unwrap();
    let version = session.session().context_version();
    let segments = session.segments().len();
    let events = session.events().len();

    let append = session.append_segment(AppendRequest::inline("user_msg", Some(Role::User), "x"));
    let results = [
        append.map(|_| ()),
        session.pop_frame(frame, "done", None).map(|_| ()),
        session
            .bump_static_epoch(vec![system_prompt("s")])
            .map(|_| ()),
        session.run_minor_gc().map(|_| ()),
        session.run_major_gc().map(|_| ()),
        session.pin(id),
        session.unpin(id),
        session.expand_ref(id).map(|_| ()),
        session.expand_ref_page(id, 0, 10).map(|_| ()),
    ];

    for result in results {
        assert!(
            matches!(result, Err(CtxmanError::SessionArchived)),
            "{result:?}"
        );
    }
    assert_eq!(session.session().status(), SessionStatus::Archived);
    assert_eq!(session.session().context_version(), version);
    assert_eq!(session.segments().len(), segments);
    assert_eq!(session.events().len(), events);
}

#[test]
fn archive_stays_idempotent() {
    let mut session = new_session();
    let first = session.archive().unwrap();
    let second = session.archive().unwrap();
    assert_eq!(first.context_version, second.context_version);
}

#[test]
fn snapshot_carries_the_current_schema_version() {
    let snapshot = new_session().snapshot();
    assert_eq!(snapshot.schema_version, SNAPSHOT_SCHEMA_VERSION);
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["schema_version"], SNAPSHOT_SCHEMA_VERSION);
}

#[test]
fn snapshot_without_a_version_field_still_loads() {
    let mut json = serde_json::to_value(new_session().snapshot()).unwrap();
    json.as_object_mut().unwrap().remove("schema_version");

    let snapshot: SessionSnapshot = serde_json::from_value(json).unwrap();

    assert_eq!(snapshot.schema_version, 0);
    ContextSession::from_snapshot(snapshot, CtxmanServices::default()).unwrap();
}

#[test]
fn snapshot_from_a_newer_schema_is_rejected() {
    let mut snapshot = new_session().snapshot();
    snapshot.schema_version = SNAPSHOT_SCHEMA_VERSION + 1;

    let err = ContextSession::from_snapshot(snapshot, CtxmanServices::default())
        .err()
        .expect("newer schema must be rejected");

    assert!(matches!(err, CtxmanError::Snapshot(_)), "{err}");
}

#[test]
fn lookup_stays_correct_after_the_static_region_is_replaced() {
    let mut session = new_session();
    session
        .bump_static_epoch(vec![system_prompt("one"), system_prompt("two")])
        .unwrap();
    let a = user(&mut session, "a");
    let b = user(&mut session, "b");

    // Removing the old static segments shifts every working segment to the front.
    session
        .bump_static_epoch(vec![system_prompt("three")])
        .unwrap();
    let c = user(&mut session, "c");
    session.pin(b).unwrap();

    assert!(is_pinned(&session, b));
    assert!(!is_pinned(&session, a));
    assert!(!is_pinned(&session, c));
}

#[test]
fn lookup_works_after_restoring_a_snapshot() {
    let mut session = new_session();
    session.bump_static_epoch(vec![system_prompt("s")]).unwrap();
    let a = user(&mut session, "a");
    let b = user(&mut session, "b");

    let mut restored =
        ContextSession::from_snapshot(session.snapshot(), CtxmanServices::default()).unwrap();
    restored.pin(b).unwrap();

    assert!(is_pinned(&restored, b));
    assert!(!is_pinned(&restored, a));
    let missing = Ulid::new();
    assert!(matches!(
        restored.pin(missing),
        Err(CtxmanError::SegmentNotFound { id }) if id == missing
    ));
}

#[test]
fn archived_render_cannot_change_the_turn_or_record_events() {
    let mut session = new_session();
    user(&mut session, "hello");
    session.archive().unwrap();
    let turn = session.session().current_turn();
    let events = session.events().len();

    for turn_advance in [true, false] {
        let result = session.render(ctxman::RenderOptions {
            turn_advance,
            ..Default::default()
        });
        assert!(matches!(result, Err(CtxmanError::SessionArchived)));
    }
    assert_eq!(session.session().current_turn(), turn);
    assert_eq!(session.events().len(), events);
}

#[test]
fn snapshot_cannot_shadow_another_segment_with_the_same_id() {
    let mut session = new_session();
    user(&mut session, "hello");
    let mut snapshot = session.snapshot();
    snapshot.segments.push(snapshot.segments[0].clone());

    let result = ContextSession::from_snapshot(snapshot, CtxmanServices::default());
    assert!(matches!(result, Err(CtxmanError::Snapshot(_))));
}

#[test]
fn push_frame_on_archived_session_returns_session_archived_and_changes_nothing() {
    let mut session = new_session();
    let open = session.push_frame("sub").unwrap();
    session.archive().unwrap();
    let frames: Vec<Ulid> = session.frames().iter().map(|f| f.id()).collect();
    let version = session.session().context_version();
    let events = session.events().len();

    let result = session.push_frame("late");

    assert!(matches!(result, Err(CtxmanError::SessionArchived)));
    let after: Vec<Ulid> = session.frames().iter().map(|f| f.id()).collect();
    assert_eq!(after, frames);
    assert!(after.contains(&open));
    assert_eq!(session.session().context_version(), version);
    assert_eq!(session.events().len(), events);
}
