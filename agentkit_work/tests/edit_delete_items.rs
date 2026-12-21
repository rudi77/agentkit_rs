//! Editing and deleting existing items: the journal events `WorkItemEdited`
//! and `WorkItemDeleted` (a tombstone) and the CLI verbs `agentkit work
//! edit-item` / `delete-item`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, ExitCode, Llm};
use agentkit_work::{
    dispatch_with_io, ensure_plan_item, run_to_completion, AgentExecutor, AgentWorkPackage,
    ArtifactKind, CompletionReason, ExecutorKind, LlmBuilder, ProjectStatus, RunStatus,
    RunnerConfig, VerificationPolicy, WorkArtifact, WorkBudget, WorkCliDeps, WorkError, WorkEvent,
    WorkItem, WorkItemKind, WorkItemStatus, WorkProject, WorkRun, WorkState, WorkStore,
    WorkSubmission, WorkToolCtx,
};
use serde_json::{json, Value};

// ------------------------------------------------------------------ helpers

fn tmp_dir(name: &str) -> std::path::PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_edit_delete_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

fn deps() -> WorkCliDeps<'static> {
    let llm: Arc<dyn Llm> = Arc::new(FakeLlm::new(vec![]));
    let f: &'static LlmBuilder<'static> =
        Box::leak(Box::new(move |_p: &str, _demo: bool| Ok(llm.clone())));
    WorkCliDeps {
        llm: f,
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel: new_cancel(),
        graph: None,
        build_executor: None,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        trace: None,
    }
}

fn run_cli(argv: &[String]) -> (ExitCode, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = dispatch_with_io(argv, deps(), &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn item(id: &str, seq: u64, deps: &[&str]) -> WorkItem {
    WorkItem {
        id: id.into(),
        run_id: "R-1".into(),
        title: format!("Item {id}"),
        description: "description".into(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority: 5,
        seq,
        required_role: None,
        dependencies: deps.iter().map(|d| d.to_string()).collect(),
        acceptance_criteria: vec!["old criterion".into()],
        verification_policy: VerificationPolicy::None,
        verifies: None,
        claims_promoted: false,
        executor: ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: 3,
        updated_at_ms: 0,
    }
}

fn base_events() -> Vec<WorkEvent> {
    vec![
        WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Test".into(),
                workspace: ".".into(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget: WorkBudget::default(),
                git_isolation: false,
            },
        },
        WorkEvent::RunStarted {
            run: WorkRun {
                id: "R-1".into(),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: 0,
                completed_at_ms: None,
                base_revision: None,
                base_branch: None,
                completion_reason: None,
            },
        },
    ]
}

/// Project with `W-1` and `W-2` (depends on `W-1`), both pending.
fn state_with_two_items() -> WorkState {
    let mut state = WorkState::default();
    for ev in base_events() {
        state.apply(&ev).unwrap();
    }
    for it in [item("W-1", 1, &[]), item("W-2", 2, &["W-1"])] {
        state
            .apply(&WorkEvent::WorkItemCreated { item: it })
            .unwrap();
    }
    state
}

fn claim(state: &mut WorkState, item: &str, attempt: &str) {
    state
        .apply(&WorkEvent::WorkItemClaimed {
            item: item.into(),
            agent: "worker-1".into(),
            attempt: attempt.into(),
            lease_expires_ms: 999_999_999,
            at_ms: 1,
        })
        .unwrap();
}

/// `W-1` failed once: one finished attempt `A-1` with one artifact.
fn fail_w1(state: &mut WorkState) {
    claim(state, "W-1", "A-1");
    state
        .apply(&WorkEvent::ArtifactCreated {
            artifact: WorkArtifact {
                id: "AR-1".into(),
                work_item_id: "W-1".into(),
                attempt_id: "A-1".into(),
                kind: ArtifactKind::Analysis,
                rel_path: "artifacts/W-1/A-1/notes.md".into(),
                summary: "notes".into(),
                created_at_ms: 2,
                commit_id: None,
            },
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemFailed {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 3,
        })
        .unwrap();
}

fn edit_title(item: &str, title: &str) -> WorkEvent {
    WorkEvent::WorkItemEdited {
        item: item.into(),
        title: Some(title.into()),
        description: None,
        acceptance_criteria: None,
        at_ms: 10,
    }
}

fn delete(item: &str) -> WorkEvent {
    WorkEvent::WorkItemDeleted {
        item: item.into(),
        at_ms: 20,
    }
}

fn invalid_message(r: Result<(), WorkError>) -> String {
    match r {
        Err(WorkError::Invalid(m)) => m,
        other => panic!("expected WorkError::Invalid, got {other:?}"),
    }
}

// --------------------------------------------------------------- edit state

#[test]
fn edit_replaces_only_the_given_fields() {
    let mut state = state_with_two_items();
    state
        .apply(&WorkEvent::WorkItemEdited {
            item: "W-1".into(),
            title: None,
            description: Some("new description".into()),
            acceptance_criteria: Some(vec!["a".into(), "b".into()]),
            at_ms: 10,
        })
        .unwrap();

    let it = &state.items["W-1"];
    assert_eq!(it.title, "Item W-1", "a field given as None stays");
    assert_eq!(it.description, "new description");
    assert_eq!(it.acceptance_criteria, vec!["a", "b"]);
    assert_eq!(it.updated_at_ms, 10);
    assert_eq!(it.status, WorkItemStatus::Pending, "no status change");
}

#[test]
fn edit_of_a_failed_item_is_allowed() {
    let mut state = state_with_two_items();
    fail_w1(&mut state);
    state.apply(&edit_title("W-1", "Better title")).unwrap();
    assert_eq!(state.items["W-1"].title, "Better title");
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
}

#[test]
fn edit_of_a_running_item_is_refused() {
    let mut state = state_with_two_items();
    claim(&mut state, "W-1", "A-1");
    let msg = invalid_message(state.apply(&edit_title("W-1", "x")));
    assert!(msg.contains("'running'"), "{msg}");
    assert_eq!(state.items["W-1"].title, "Item W-1");
}

#[test]
fn edit_of_a_completed_item_is_refused() {
    let mut state = state_with_two_items();
    claim(&mut state, "W-1", "A-1");
    state
        .apply(&WorkEvent::WorkItemCompleted {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 2,
        })
        .unwrap();
    let msg = invalid_message(state.apply(&edit_title("W-1", "x")));
    assert!(msg.contains("'completed'"), "{msg}");
}

#[test]
fn edit_that_changes_nothing_or_empties_the_title_is_refused() {
    let mut state = state_with_two_items();
    let nothing = WorkEvent::WorkItemEdited {
        item: "W-1".into(),
        title: None,
        description: None,
        acceptance_criteria: None,
        at_ms: 10,
    };
    assert!(invalid_message(state.apply(&nothing)).contains("changes nothing"));
    assert!(invalid_message(state.apply(&edit_title("W-1", "  "))).contains("title"));
}

#[test]
fn edit_with_a_blank_acceptance_criterion_is_refused() {
    let mut state = state_with_two_items();
    let blank = WorkEvent::WorkItemEdited {
        item: "W-1".into(),
        title: None,
        description: None,
        acceptance_criteria: Some(vec!["fine".into(), "  ".into()]),
        at_ms: 10,
    };
    assert!(invalid_message(state.apply(&blank)).contains("acceptance criterion"));
    assert_eq!(
        state.items["W-1"].acceptance_criteria,
        vec!["old criterion"]
    );
}

#[test]
fn edit_of_an_unknown_item_is_not_found() {
    let mut state = state_with_two_items();
    let r = state.apply(&edit_title("W-9", "x"));
    assert!(matches!(r, Err(WorkError::NotFound(_))), "{r:?}");
}

// ------------------------------------------------------------- delete state

#[test]
fn delete_hides_the_item_and_keeps_attempts_and_artifacts() {
    let mut state = state_with_two_items();
    fail_w1(&mut state);
    state.apply(&delete("W-2")).unwrap();
    state.apply(&delete("W-1")).unwrap();

    assert!(state.items.is_empty(), "gone from every list");
    assert!(state.ready_items("R-1").is_empty(), "gone from scheduling");
    assert!(state.is_run_complete("R-1"));
    let tomb = &state.deleted_items["W-1"];
    assert_eq!(tomb.status, WorkItemStatus::Failed, "kept as it was");
    assert_eq!(tomb.updated_at_ms, 20);
    assert_eq!(state.attempts["A-1"].work_item_id, "W-1");
    assert_eq!(state.artifacts["AR-1"].work_item_id, "W-1");
}

#[test]
fn delete_never_frees_the_id_for_a_new_item() {
    let mut state = state_with_two_items();
    state.apply(&delete("W-2")).unwrap();
    assert_eq!(state.next_item_id(), "W-3");
    let r = state.apply(&WorkEvent::WorkItemCreated {
        item: item("W-2", 2, &[]),
    });
    assert!(matches!(r, Err(WorkError::Invalid(_))), "{r:?}");
}

#[test]
fn delete_of_an_item_another_depends_on_is_refused() {
    let mut state = state_with_two_items();
    let msg = invalid_message(state.apply(&delete("W-1")));
    assert!(msg.contains("W-2"), "names the dependent: {msg}");
    assert!(state.items.contains_key("W-1"));
}

#[test]
fn delete_of_a_running_item_is_refused() {
    let mut state = state_with_two_items();
    state.apply(&delete("W-2")).unwrap();
    claim(&mut state, "W-1", "A-1");
    let msg = invalid_message(state.apply(&delete("W-1")));
    assert!(msg.contains("'running'"), "{msg}");
}

#[test]
fn delete_of_runtime_items_is_refused() {
    let mut state = state_with_two_items();
    let mut planning = item("W-3", 3, &[]);
    planning.kind = WorkItemKind::Planning;
    let mut review = item("W-4", 4, &[]);
    review.kind = WorkItemKind::Review;
    review.verifies = Some("W-2".into());
    for it in [planning, review] {
        state
            .apply(&WorkEvent::WorkItemCreated { item: it })
            .unwrap();
    }
    for id in ["W-3", "W-4"] {
        let msg = invalid_message(state.apply(&delete(id)));
        assert!(msg.contains("runtime"), "{id}: {msg}");
    }
}

#[test]
fn delete_and_edit_of_a_deleted_item_say_so() {
    let mut state = state_with_two_items();
    state.apply(&delete("W-2")).unwrap();
    assert!(invalid_message(state.apply(&delete("W-2"))).contains("has been deleted"));
    assert!(invalid_message(state.apply(&edit_title("W-2", "x"))).contains("has been deleted"));
}

#[test]
fn a_new_item_may_not_depend_on_a_deleted_one() {
    let mut state = state_with_two_items();
    state.apply(&delete("W-2")).unwrap();
    assert!(state
        .validate_dependencies("W-3", &["W-2".to_string()])
        .is_err());
}

#[test]
fn the_journal_refuses_a_new_item_that_depends_on_a_deleted_one() {
    // `validate_dependencies` guards the loaders; `apply` guards the journal.
    let mut state = state_with_two_items();
    state.apply(&delete("W-2")).unwrap();
    let msg = invalid_message(state.apply(&WorkEvent::WorkItemCreated {
        item: item("W-3", 3, &["W-2"]),
    }));
    assert!(msg.contains("deleted work item 'W-2'"), "{msg}");
    assert!(!state.items.contains_key("W-3"));
}

#[test]
fn delete_waits_for_an_open_review_item_of_the_item() {
    let mut state = state_with_two_items();
    state.apply(&delete("W-2")).unwrap();
    let mut review = item("W-3", 3, &[]);
    review.kind = WorkItemKind::Review;
    review.verifies = Some("W-1".into());
    state
        .apply(&WorkEvent::WorkItemCreated { item: review })
        .unwrap();

    let msg = invalid_message(state.apply(&delete("W-1")));
    assert!(msg.contains("W-3"), "names the open review item: {msg}");

    claim(&mut state, "W-3", "A-1");
    state
        .apply(&WorkEvent::WorkItemCompleted {
            item: "W-3".into(),
            attempt: "A-1".into(),
            at_ms: 2,
        })
        .unwrap();
    state.apply(&delete("W-1")).unwrap();
    assert!(state.deleted_items.contains_key("W-1"));
}

#[test]
fn delete_of_a_planning_item_from_an_items_file_is_refused_without_blaming_the_runtime() {
    let mut state = state_with_two_items();
    let mut planning = item("W-3", 3, &[]);
    planning.kind = WorkItemKind::Planning;
    state
        .apply(&WorkEvent::WorkItemCreated { item: planning })
        .unwrap();
    let msg = invalid_message(state.apply(&delete("W-3")));
    assert!(
        msg.contains("planning, review or integration item"),
        "{msg}"
    );
    assert!(!msg.contains("created by"), "{msg}");
}

#[test]
fn a_snapshot_without_deleted_items_still_loads() {
    let state = state_with_two_items();
    let mut value = serde_json::to_value(&state).unwrap();
    value.as_object_mut().unwrap().remove("deleted_items");
    let back: WorkState = serde_json::from_value(value).unwrap();
    assert!(back.deleted_items.is_empty());
    assert_eq!(back, state);
}

// ------------------------------------------------------------------ journal

#[test]
fn edit_and_delete_survive_replay_and_a_checkpoint() {
    let dir = tmp_dir("replay");
    {
        let store = WorkStore::open(&dir).unwrap();
        for ev in base_events() {
            store.submit(ev).unwrap();
        }
        for it in [item("W-1", 1, &[]), item("W-2", 2, &["W-1"])] {
            store
                .submit(WorkEvent::WorkItemCreated { item: it })
                .unwrap();
        }
        store.submit(edit_title("W-1", "Edited")).unwrap();
        store.submit(delete("W-2")).unwrap();
    }
    let replayed = WorkStore::open(&dir).unwrap();
    let state = replayed.snapshot();
    assert_eq!(state.items["W-1"].title, "Edited");
    assert!(!state.items.contains_key("W-2"));
    assert!(state.deleted_items.contains_key("W-2"));

    let journal = std::fs::read_to_string(dir.join(agentkit_work::JOURNAL_FILE)).unwrap();
    assert!(
        journal.contains("\"kind\":\"work_item_edited\""),
        "{journal}"
    );
    assert!(
        journal.contains("\"kind\":\"work_item_deleted\""),
        "{journal}"
    );
    assert!(
        journal.contains("\"kind\":\"work_item_created\""),
        "the creation of W-2 stays in the journal"
    );

    replayed.checkpoint().unwrap();
    drop(replayed);
    let after = WorkStore::open(&dir).unwrap().snapshot();
    assert_eq!(after.items, state.items);
    assert_eq!(after.deleted_items, state.deleted_items);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn edit_and_delete_survive_a_compaction_on_open() {
    // Above `REWRITE_MIN_BYTES` (and mostly superseded history) `open()`
    // rewrites the journal into one snapshot line: the earlier events go,
    // the edited text and the tombstone stay.
    let dir = tmp_dir("compaction_on_open");
    {
        let store = WorkStore::open(&dir).unwrap();
        for ev in base_events() {
            store.submit(ev).unwrap();
        }
        for it in [item("W-1", 1, &[]), item("W-2", 2, &[])] {
            store
                .submit(WorkEvent::WorkItemCreated { item: it })
                .unwrap();
        }
        store.submit(delete("W-2")).unwrap();
        let journal = dir.join(agentkit_work::JOURNAL_FILE);
        let long = "x".repeat(16 * 1024);
        let mut round = 0u32;
        while std::fs::metadata(&journal).unwrap().len() < agentkit_work::store::REWRITE_MIN_BYTES {
            round += 1;
            store
                .submit(WorkEvent::WorkItemEdited {
                    item: "W-1".into(),
                    title: Some(format!("Edited {round}")),
                    description: Some(format!("{long}{round}")),
                    acceptance_criteria: None,
                    at_ms: 10,
                })
                .unwrap();
        }
        store.submit(edit_title("W-1", "Final title")).unwrap();
    }

    let compacted = WorkStore::open(&dir).unwrap();
    assert_eq!(compacted.journal_lines().unwrap(), 1, "open() must compact");
    let state = compacted.snapshot();
    assert_eq!(state.items["W-1"].title, "Final title");
    assert!(!state.items.contains_key("W-2"));
    assert!(state.deleted_items.contains_key("W-2"));
    drop(compacted);

    let reopened = WorkStore::open(&dir).unwrap().snapshot();
    assert_eq!(reopened.items, state.items);
    assert_eq!(reopened.deleted_items, state.deleted_items);
    assert_eq!(reopened.next_item_id(), "W-3", "the ID stays taken");

    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------------------------- runner

/// Submits a result for every item and counts which items it saw.
struct RecordingExecutor {
    seen: std::sync::Mutex<Vec<(String, String)>>,
}

impl AgentExecutor for RecordingExecutor {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.seen
            .lock()
            .unwrap()
            .push((pkg.item.id.clone(), pkg.item.title.clone()));
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "done".to_string(),
            criteria: vec![],
        });
        Ok("done".to_string())
    }
}

fn cfg(workspace: &std::path::Path) -> RunnerConfig {
    RunnerConfig {
        agent_id: "worker-1".to_string(),
        lease_secs: 600,
        heartbeat_secs: 30,
        workspace: workspace.to_string_lossy().to_string(),
        graph: None,
    }
}

#[test]
fn a_run_works_the_edited_text_and_skips_deleted_items() {
    let ws = tmp_dir("run");
    let store = Arc::new(WorkStore::open(ws.join("project")).unwrap());
    for ev in base_events() {
        store.submit(ev).unwrap();
    }
    for it in [item("W-1", 1, &[]), item("W-2", 2, &["W-1"])] {
        store
            .submit(WorkEvent::WorkItemCreated { item: it })
            .unwrap();
    }
    store.submit(delete("W-2")).unwrap();
    store.submit(edit_title("W-1", "Edited W-1")).unwrap();

    let executor = RecordingExecutor {
        seen: std::sync::Mutex::new(Vec::new()),
    };
    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert_eq!(
        *executor.seen.lock().unwrap(),
        vec![("W-1".to_string(), "Edited W-1".to_string())]
    );
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn a_run_whose_items_were_all_deleted_is_not_planned_anew() {
    let store = Arc::new(WorkStore::in_memory());
    for ev in base_events() {
        store.submit(ev).unwrap();
    }
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, &[]),
        })
        .unwrap();
    store.submit(delete("W-1")).unwrap();

    assert_eq!(ensure_plan_item(&store, "R-1").unwrap(), None);
    assert!(store.snapshot().items.is_empty());
}

#[test]
fn a_run_whose_items_were_all_deleted_ends_blocked_not_done() {
    let ws = tmp_dir("run_all_deleted");
    let store = Arc::new(WorkStore::open(ws.join("project")).unwrap());
    for ev in base_events() {
        store.submit(ev).unwrap();
    }
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, &[]),
        })
        .unwrap();
    store.submit(delete("W-1")).unwrap();

    let executor = RecordingExecutor {
        seen: std::sync::Mutex::new(Vec::new()),
    };
    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(
        outcome.reason,
        CompletionReason::Blocked,
        "no work was done"
    );
    assert!(executor.seen.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&ws).ok();
}

// ---------------------------------------------------------------------- CLI

/// Creates a project with `W-1` and `W-2` (depends on `W-1`) through the CLI
/// and returns `(workspace string, project id, project dir)`.
fn create_project(ws: &std::path::Path) -> (String, String, std::path::PathBuf) {
    let ws_str = ws.to_string_lossy().to_string();
    let items_path = ws.join("items.json");
    std::fs::write(
        &items_path,
        json!([
            {"title": "First", "description": "First step.", "kind": "implementation",
             "acceptance_criteria": ["old"]},
            {"title": "Second", "description": "Second step.", "kind": "implementation",
             "depends_on": ["W-1"]}
        ])
        .to_string(),
    )
    .unwrap();
    let (code, out, err) = run_cli(&args(&[
        "create",
        "--title",
        "EditDemo",
        "--objective",
        "Goal",
        "-w",
        &ws_str,
        "--items",
        &items_path.to_string_lossy(),
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();
    let dir = ws.join(".agentkit").join("work").join(&project_id);
    (ws_str, project_id, dir)
}

#[test]
fn cli_edit_item_replaces_title_and_criteria() {
    let ws = tmp_dir("cli_edit");
    let (ws_str, project_id, dir) = create_project(&ws);

    let (code, out, err) = run_cli(&args(&[
        "edit-item",
        "W-1",
        "-p",
        &project_id,
        "-w",
        &ws_str,
        "--title",
        "  New first  ",
        "--criterion",
        "one",
        "--criterion",
        "two",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert!(
        out.contains("'W-1' updated (title, acceptance criteria)"),
        "{out}"
    );

    let state = WorkStore::open(&dir).unwrap().snapshot();
    let it = &state.items["W-1"];
    assert_eq!(it.title, "New first", "trimmed");
    assert_eq!(it.description, "First step.", "not given, unchanged");
    assert_eq!(it.acceptance_criteria, vec!["one", "two"]);

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cli_edit_item_clear_criteria_empties_the_list() {
    let ws = tmp_dir("cli_clear");
    let (ws_str, project_id, dir) = create_project(&ws);
    let (code, _out, err) = run_cli(&args(&[
        "edit-item",
        "W-1",
        "-p",
        &project_id,
        "-w",
        &ws_str,
        "--clear-criteria",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let state = WorkStore::open(&dir).unwrap().snapshot();
    assert!(state.items["W-1"].acceptance_criteria.is_empty());
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cli_edit_item_without_a_field_is_refused_and_journals_nothing() {
    let ws = tmp_dir("cli_edit_nothing");
    let (ws_str, project_id, dir) = create_project(&ws);
    let before = std::fs::read_to_string(dir.join(agentkit_work::JOURNAL_FILE)).unwrap();

    for extra in [
        vec![],
        vec!["--criterion", "x", "--clear-criteria"],
        vec!["--criterion", " "],
    ] {
        let mut argv = vec!["edit-item", "W-1", "-p", &project_id, "-w", &ws_str];
        argv.extend(extra.iter().copied());
        let (code, _out, err) = run_cli(&args(&argv));
        assert_eq!(code, ExitCode::GeneralError, "{extra:?}");
        assert!(err.contains("[ERROR]"), "{err}");
    }
    let after = std::fs::read_to_string(dir.join(agentkit_work::JOURNAL_FILE)).unwrap();
    assert_eq!(before, after);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cli_delete_item_hides_it_from_items_and_reports_history() {
    let ws = tmp_dir("cli_delete");
    let (ws_str, project_id, dir) = create_project(&ws);

    let (code, out, err) = run_cli(&args(&[
        "delete-item",
        "W-2",
        "-p",
        &project_id,
        "-w",
        &ws_str,
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    assert!(out.contains("'W-2' deleted"), "{out}");
    assert!(out.contains("0 attempt(s) and 0 artifact(s)"), "{out}");

    let (code, out, err) = run_cli(&args(&[
        "items",
        &project_id,
        "-w",
        &ws_str,
        "--format",
        "json",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let ids: Vec<&str> = doc
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["W-1"]);

    let state = WorkStore::open(&dir).unwrap().snapshot();
    assert!(state.deleted_items.contains_key("W-2"));
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cli_status_still_counts_the_attempts_of_a_deleted_item() {
    let ws = tmp_dir("cli_status_deleted");
    let (ws_str, project_id, dir) = create_project(&ws);
    {
        let store = WorkStore::open(&dir).unwrap();
        let run_id = store.snapshot().items["W-1"].run_id.clone();
        assert!(!run_id.is_empty());
        store
            .submit(WorkEvent::WorkItemClaimed {
                item: "W-1".into(),
                agent: "worker-1".into(),
                attempt: "A-1".into(),
                lease_expires_ms: 999_999_999,
                at_ms: 1,
            })
            .unwrap();
        store
            .submit(WorkEvent::WorkItemFailed {
                item: "W-1".into(),
                attempt: "A-1".into(),
                at_ms: 2,
            })
            .unwrap();
        store.submit(delete("W-2")).unwrap();
        store.submit(delete("W-1")).unwrap();
    }

    let (code, out, err) = run_cli(&args(&[
        "status",
        &project_id,
        "-w",
        &ws_str,
        "--format",
        "json",
    ]));
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["attempts_total"], 1, "{doc}");
    assert_eq!(doc["item_count"], 0, "{doc}");
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cli_delete_item_with_a_dependent_is_refused_with_exit_1() {
    let ws = tmp_dir("cli_delete_dep");
    let (ws_str, project_id, dir) = create_project(&ws);
    let (code, _out, err) = run_cli(&args(&[
        "delete-item",
        "W-1",
        "-p",
        &project_id,
        "-w",
        &ws_str,
    ]));
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("W-2 depend(s) on it"), "{err}");
    assert!(
        !err.contains("ungültig"),
        "no error-kind prefix in the message: {err}"
    );
    let state = WorkStore::open(&dir).unwrap().snapshot();
    assert!(state.items.contains_key("W-1"));
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cli_edit_and_delete_fail_while_another_store_holds_the_lock() {
    let ws = tmp_dir("cli_locked");
    let (ws_str, project_id, dir) = create_project(&ws);
    let journal = dir.join(agentkit_work::JOURNAL_FILE);
    let before = std::fs::read_to_string(&journal).unwrap();
    let holder = WorkStore::open(&dir).unwrap();

    let (code, _out, err) = run_cli(&args(&[
        "edit-item",
        "W-1",
        "-p",
        &project_id,
        "-w",
        &ws_str,
        "--title",
        "x",
    ]));
    assert_eq!(code, ExitCode::GeneralError);
    let locked = WorkError::Locked(String::new()).to_string();
    assert!(err.contains(locked.trim_end_matches(": ").trim()), "{err}");
    let (code, _out, err) = run_cli(&args(&[
        "delete-item",
        "W-2",
        "-p",
        &project_id,
        "-w",
        &ws_str,
    ]));
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains(locked.trim_end_matches(": ").trim()), "{err}");

    drop(holder);
    assert_eq!(
        std::fs::read_to_string(&journal).unwrap(),
        before,
        "nothing reached the journal on disk"
    );
    let state = WorkStore::open(&dir).unwrap().snapshot();
    assert_eq!(state.items["W-1"].title, "First");
    assert!(state.items.contains_key("W-2"));
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn cli_edit_item_needs_the_project_flag() {
    let (code, _out, err) = run_cli(&args(&["edit-item", "W-1", "--title", "x"]));
    assert_eq!(code, ExitCode::GeneralError);
    assert!(err.contains("Usage: agentkit work edit-item"), "{err}");
}
