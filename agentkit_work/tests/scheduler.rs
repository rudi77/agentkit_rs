//! Der Scheduler als Spezifikation: was als Nächstes läuft, was wartet und
//! was nie mehr voran kommt.

use agentkit_work::{
    decide, AttemptStatus, Decision, FailureInfo, FailureKind, ProjectStatus, RunStatus,
    WorkBudget, WorkEvent, WorkItem, WorkItemKind, WorkItemStatus, WorkProject, WorkRun, WorkState,
};

fn project() -> WorkProject {
    WorkProject {
        id: "demo".into(),
        title: "Demo".into(),
        objective: "Testen".into(),
        workspace: ".".into(),
        status: ProjectStatus::Active,
        created_at_ms: 0,
        budget: WorkBudget::default(),
        git_isolation: false,
    }
}

fn run(id: &str) -> WorkRun {
    WorkRun {
        id: id.into(),
        project_id: "demo".into(),
        status: RunStatus::Running,
        started_at_ms: 0,
        completed_at_ms: None,
        base_revision: None,
        base_branch: None,
        completion_reason: None,
    }
}

fn item(id: &str, seq: u64, priority: u8, deps: Vec<&str>) -> WorkItem {
    WorkItem {
        id: id.into(),
        run_id: "R-1".into(),
        title: format!("Item {id}"),
        description: String::new(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority,
        seq,
        required_role: None,
        dependencies: deps.into_iter().map(String::from).collect(),
        acceptance_criteria: vec![],
        verification_policy: agentkit_work::VerificationPolicy::None,
        verifies: None,
        claims_promoted: false,
        executor: agentkit_work::ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: 3,
        updated_at_ms: 0,
    }
}

fn project_and_run(state: &mut WorkState) {
    state
        .apply(&WorkEvent::ProjectCreated { project: project() })
        .unwrap();
    state
        .apply(&WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
}

fn claim(state: &mut WorkState, item: &str, attempt: &str) {
    state
        .apply(&WorkEvent::WorkItemClaimed {
            item: item.into(),
            agent: "agent-1".into(),
            attempt: attempt.into(),
            lease_expires_ms: 1_000,
            at_ms: 0,
        })
        .unwrap();
}

fn fail_item(state: &mut WorkState, item: &str, attempt: &str) {
    claim(state, item, attempt);
    state
        .apply(&WorkEvent::AttemptFinished {
            attempt: attempt.into(),
            status: AttemptStatus::Failed,
            summary: None,
            failure: Some(FailureInfo {
                kind: FailureKind::ModelFailure,
                message: "boom".into(),
            }),
            steps: 1,
            tool_calls: 0,
            at_ms: 200,
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemFailed {
            item: item.into(),
            attempt: attempt.into(),
            at_ms: 200,
        })
        .unwrap();
}

#[test]
fn leerer_lauf_ist_sofort_fertig() {
    let mut state = WorkState::default();
    project_and_run(&mut state);

    let decision = decide(&state, "R-1", &WorkBudget::default(), 0, 0);
    assert_eq!(decision, Decision::Done);
}

#[test]
fn hoehere_prioritaet_gewinnt() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 1, 1, vec![]),
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-2", 2, 9, vec![]),
        })
        .unwrap();

    let decision = decide(&state, "R-1", &WorkBudget::default(), 0, 0);
    assert_eq!(decision, Decision::Run("W-2".into()));
}

#[test]
fn bei_gleicher_prioritaet_gewinnt_kleinere_seq() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 5, 5, vec![]),
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-2", 2, 5, vec![]),
        })
        .unwrap();

    let decision = decide(&state, "R-1", &WorkBudget::default(), 0, 0);
    assert_eq!(decision, Decision::Run("W-2".into()));
}

#[test]
fn laufendes_item_fuehrt_bei_max_parallel_agents_1_zu_at_capacity() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 1, 5, vec![]),
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-2", 2, 5, vec![]),
        })
        .unwrap();
    claim(&mut state, "W-1", "A-1");

    // W-2 wäre ready, aber max_parallel_agents = 1 ist schon durch W-1 belegt.
    let decision = decide(&state, "R-1", &WorkBudget::default(), 0, 0);
    assert_eq!(decision, Decision::AtCapacity);
}

#[test]
fn ueberschrittene_wall_time_liefert_budget_exhausted_trotz_bereitem_item() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 1, 5, vec![]),
        })
        .unwrap();

    let budget = WorkBudget {
        max_wall_time_secs: Some(10),
        ..WorkBudget::default()
    };
    // 20s seit Start, Limit 10s — überzogen, obwohl W-1 ready wäre.
    let decision = decide(&state, "R-1", &budget, 0, 20_000);
    assert!(
        matches!(decision, Decision::BudgetExhausted(_)),
        "{decision:?}"
    );
}

/// `max_work_items` limits creation only (#81): a run whose item count has
/// reached the limit still starts its ready items.
#[test]
fn max_work_items_reached_does_not_pause_the_run() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 1, 5, vec![]),
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-2", 2, 5, vec![]),
        })
        .unwrap();

    let budget = WorkBudget {
        max_work_items: Some(2),
        ..WorkBudget::default()
    };
    let decision = decide(&state, "R-1", &budget, 0, 0);
    assert_eq!(decision, Decision::Run("W-1".into()));
}

#[test]
fn item_mit_endgueltig_gescheiterter_abhaengigkeit_ist_blocked_mit_genau_diesem_item() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    let mut only_one_try = item("W-1", 1, 5, vec![]);
    only_one_try.max_attempts = 1;
    state
        .apply(&WorkEvent::WorkItemCreated { item: only_one_try })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-2", 2, 5, vec!["W-1"]),
        })
        .unwrap();
    fail_item(&mut state, "W-1", "A-1");

    // W-1 ist terminal Failed (Versuche ausgeschöpft) und zählt nicht mehr als
    // offen; W-2 ist das einzige offene Item und kann nie mehr laufen.
    let decision = decide(&state, "R-1", &WorkBudget::default(), 0, 0);
    assert_eq!(decision, Decision::Blocked(vec!["W-2".into()]));
}

#[test]
fn item_das_auf_laufendes_item_wartet_ist_at_capacity_nicht_blocked() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 1, 5, vec![]),
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-2", 2, 5, vec!["W-1"]),
        })
        .unwrap();
    claim(&mut state, "W-1", "A-1");

    // max_parallel_agents = 2: die Kapazitätsprüfung (Schritt 3) greift noch
    // nicht, trotzdem kann W-2 nicht laufen (W-1 nicht Completed) — das ist
    // Warten, keine endgültige Blockade.
    let budget = WorkBudget {
        max_parallel_agents: 2,
        ..WorkBudget::default()
    };
    let decision = decide(&state, "R-1", &budget, 0, 0);
    assert_eq!(decision, Decision::AtCapacity);
}

/// Bringt ein Item nach `AwaitingVerification` (claimen, erfolgreich
/// abschließen, `WorkItemSubmittedForVerification` journalen) — dieselbe
/// Ereignisfolge wie `runner::record_success` bei einer Policy ≠ `None`.
fn submit_for_verification(state: &mut WorkState, item: &str, attempt: &str) {
    claim(state, item, attempt);
    state
        .apply(&WorkEvent::AttemptFinished {
            attempt: attempt.into(),
            status: AttemptStatus::Succeeded,
            summary: Some("erledigt".into()),
            failure: None,
            steps: 1,
            tool_calls: 0,
            at_ms: 150,
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemSubmittedForVerification {
            item: item.into(),
            attempt: attempt.into(),
            at_ms: 150,
        })
        .unwrap();
}

/// Phase 5a: nichts ist ausführbar, aber ein Item wartet in
/// `AwaitingVerification` — der Lauf soll das als eigenen Grund erkennen,
/// nicht als `Blocked` (kommt nie mehr voran) oder generisches `AtCapacity`.
#[test]
fn nur_noch_wartende_items_liefert_awaiting_verification_nicht_blocked() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-1", 1, 5, vec![]),
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemCreated {
            item: item("W-2", 2, 5, vec!["W-1"]),
        })
        .unwrap();
    submit_for_verification(&mut state, "W-1", "A-1");

    // W-2 wartet auf W-1 (AwaitingVerification, nicht Completed) — nichts ist
    // ready, aber der Lauf ist nicht endgültig blockiert.
    let decision = decide(&state, "R-1", &WorkBudget::default(), 0, 0);
    assert_eq!(decision, Decision::AwaitingVerification(vec!["W-1".into()]));
}

// ------------------------------------------------- Regeln der Gleichzeitigkeit

fn item_of_kind(id: &str, seq: u64, kind: WorkItemKind) -> WorkItem {
    WorkItem {
        kind,
        ..item(id, seq, 5, vec![])
    }
}

fn two_workers() -> WorkBudget {
    WorkBudget {
        max_parallel_agents: 2,
        ..WorkBudget::default()
    }
}

fn add(state: &mut WorkState, item: WorkItem) {
    state.apply(&WorkEvent::WorkItemCreated { item }).unwrap();
}

/// Ohne Git-Isolation teilen sich alle Items einen Arbeitsbaum: ein zweiter
/// Schreiber wartet, auch wenn ein Worker frei ist.
#[test]
fn ohne_git_isolation_wartet_ein_zweites_schreibendes_item_auf_das_laufende() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    add(&mut state, item("W-1", 1, 5, vec![]));
    add(&mut state, item("W-2", 2, 5, vec![]));
    claim(&mut state, "W-1", "A-1");

    assert_eq!(
        decide(&state, "R-1", &two_workers(), 0, 0),
        Decision::AtCapacity
    );
}

/// Ein lesendes Item (Review) darf neben dem einen Schreiber laufen — der
/// Scheduler überspringt dafür das höher gereihte schreibende Item.
#[test]
fn ohne_git_isolation_laeuft_ein_review_neben_dem_schreiber() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    add(&mut state, item("W-1", 1, 5, vec![]));
    add(&mut state, item("W-2", 2, 5, vec![]));
    add(&mut state, item_of_kind("W-3", 3, WorkItemKind::Review));
    claim(&mut state, "W-1", "A-1");

    assert_eq!(
        decide(&state, "R-1", &two_workers(), 0, 0),
        Decision::Run("W-3".into())
    );
}

/// Unter Git-Isolation hat jedes schreibende Item seinen eigenen Worktree —
/// zwei Schreiber laufen nebeneinander.
#[test]
fn mit_git_isolation_laufen_zwei_schreibende_items_gleichzeitig() {
    let mut state = WorkState::default();
    state
        .apply(&WorkEvent::ProjectCreated {
            project: WorkProject {
                git_isolation: true,
                ..project()
            },
        })
        .unwrap();
    state
        .apply(&WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
    add(&mut state, item("W-1", 1, 5, vec![]));
    add(&mut state, item("W-2", 2, 5, vec![]));
    claim(&mut state, "W-1", "A-1");

    assert_eq!(
        decide(&state, "R-1", &two_workers(), 0, 0),
        Decision::Run("W-2".into())
    );
}

/// Die Items, die eine Zerlegung anlegt, hängen nicht von ihr ab und wären
/// sofort bereit. Solange der Planer noch läuft, startet trotzdem keins —
/// sonst arbeitete ein zweiter Worker an einem halben Plan.
#[test]
fn eine_laufende_zerlegung_laeuft_exklusiv() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    add(&mut state, item_of_kind("W-1", 1, WorkItemKind::Planning));
    claim(&mut state, "W-1", "A-1");
    // Der Planer hat schon ein Item angelegt, ist aber noch nicht fertig.
    add(&mut state, item_of_kind("W-2", 2, WorkItemKind::Review));

    assert_eq!(
        decide(&state, "R-1", &two_workers(), 0, 0),
        Decision::AtCapacity
    );
}

/// `--mode plan` (#81 review): a planning attempt created W-2 and then failed
/// for good, so the plan was never approved. W-2 must not start; the run is
/// blocked, not runnable.
#[test]
fn items_of_a_failed_unapproved_plan_never_start() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    let mut plan = item_of_kind("W-1", 1, WorkItemKind::Planning);
    plan.verification_policy = agentkit_work::VerificationPolicy::HumanApproval;
    plan.max_attempts = 1;
    add(&mut state, plan);
    claim(&mut state, "W-1", "A-1");
    state
        .apply(&WorkEvent::WorkItemAddedByAgent {
            item: item("W-2", 2, 5, vec![]),
            attempt: "A-1".into(),
        })
        .unwrap();
    state
        .apply(&WorkEvent::AttemptFinished {
            attempt: "A-1".into(),
            status: AttemptStatus::Failed,
            summary: None,
            failure: Some(FailureInfo {
                kind: FailureKind::ModelFailure,
                message: "boom".into(),
            }),
            steps: 1,
            tool_calls: 0,
            at_ms: 200,
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemFailed {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 200,
        })
        .unwrap();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);

    assert_eq!(
        decide(&state, "R-1", &WorkBudget::default(), 0, 0),
        Decision::Blocked(vec!["W-2".into()])
    );
}

/// The same gate while the plan can still be retried: the planning item runs
/// again, the item it created waits — even with a higher priority.
#[test]
fn items_of_an_unapproved_plan_wait_for_its_retry() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    let mut plan = item_of_kind("W-1", 1, WorkItemKind::Planning);
    plan.verification_policy = agentkit_work::VerificationPolicy::HumanApproval;
    plan.priority = 1;
    add(&mut state, plan);
    claim(&mut state, "W-1", "A-1");
    state
        .apply(&WorkEvent::WorkItemAddedByAgent {
            item: item("W-2", 2, 9, vec![]),
            attempt: "A-1".into(),
        })
        .unwrap();
    state
        .apply(&WorkEvent::AttemptFinished {
            attempt: "A-1".into(),
            status: AttemptStatus::Failed,
            summary: None,
            failure: Some(FailureInfo {
                kind: FailureKind::ModelFailure,
                message: "boom".into(),
            }),
            steps: 1,
            tool_calls: 0,
            at_ms: 200,
        })
        .unwrap();
    state
        .apply(&WorkEvent::WorkItemFailed {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 200,
        })
        .unwrap();
    // A failed attempt with attempts left is released for the retry.
    state
        .apply(&WorkEvent::WorkItemReleased {
            item: "W-1".into(),
            reason: "retry".into(),
            at_ms: 200,
        })
        .unwrap();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Pending);

    assert_eq!(
        decide(&state, "R-1", &WorkBudget::default(), 0, 0),
        Decision::Run("W-1".into())
    );
}

fn complete_item(state: &mut WorkState, item: &str, attempt: &str) {
    claim(state, item, attempt);
    state
        .apply(&WorkEvent::WorkItemCompleted {
            item: item.into(),
            attempt: attempt.into(),
            at_ms: 200,
        })
        .unwrap();
}

/// An integration item that recovery set back to `Pending` belongs to the
/// runtime: it is never handed out, and it does not hide a blocked run.
#[test]
fn a_pending_integration_item_never_goes_to_an_agent() {
    let mut state = WorkState::default();
    project_and_run(&mut state);
    let mut work = item("W-1", 1, 5, vec![]);
    work.max_attempts = 1;
    let mut merge = item("W-2", 2, 9, vec![]);
    merge.kind = WorkItemKind::Integration;
    for item in [work, merge, item("W-3", 3, 5, vec!["W-1"])] {
        state.apply(&WorkEvent::WorkItemCreated { item }).unwrap();
    }
    let ask = |state: &WorkState| decide(state, "R-1", &WorkBudget::default(), 0, 0);

    // W-2 has the higher priority and no dependency, but W-1 is next.
    assert_eq!(ask(&state), Decision::Run("W-1".into()));

    let mut done = state.clone();
    for (id, attempt) in [("W-1", "A-1"), ("W-3", "A-2")] {
        complete_item(&mut done, id, attempt);
    }
    assert_eq!(ask(&done), Decision::Integrate("W-2".into()));

    fail_item(&mut state, "W-1", "A-1");
    assert_eq!(ask(&state), Decision::Blocked(vec!["W-3".into()]));
}
