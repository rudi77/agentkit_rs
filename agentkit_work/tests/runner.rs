//! Der Runner als Spezifikation: was ein voller Lauf tut, was ein Fehlversuch
//! ändert, was ein Abbruch sauber hinterlässt und was ein Neustart NICHT
//! wiederholt. Teststil wie die vorhandenen Tests (deutsche Satznamen, ein
//! Verhalten pro Test).
//!
//! `ScriptedExecutor` ist der Test-Doppelgänger aus dem Plan: eine
//! vorgegebene Folge von Schritten, jeder Schritt eine Closure, die optional
//! über die mitgegebene `WorkToolCtx`/`store` echte Tool-Wirkung erzeugt
//! (Items anlegen, `work_submit` füllen) und `on_event` mit echten
//! `AgentEvent`s füttert.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, Chunk, EventData, ToolRegistry};
use agentkit_work::{
    ensure_plan_item, id_order, now_ms, recovery, register_work_tools, run_to_completion,
    AgentExecutor, AgentWorkPackage, ClaimText, CodingAgentExecutor, CompletionReason,
    CriterionCheck, GraphGateway, ProjectStatus, RunStatus, RunnerConfig, WorkBudget, WorkEvent,
    WorkItem, WorkItemKind, WorkItemStatus, WorkProgress, WorkProject, WorkProvenance, WorkRun,
    WorkStore, WorkSubmission, WorkToolCtx,
};
use serde_json::json;

// ------------------------------------------------------------------ Helfer

fn tmp_dir(name: &str) -> std::path::PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_runner_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn project(budget: WorkBudget) -> WorkProject {
    WorkProject {
        id: "demo".into(),
        title: "Demo".into(),
        objective: "Teste den Runner.".into(),
        workspace: ".".into(),
        status: ProjectStatus::Active,
        created_at_ms: 0,
        budget,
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

// -------------------------------------------------- Phase 7: Git-Isolation

/// Wie `project`, aber mit `git_isolation: true` — eigene Funktion statt
/// `project()`s Signatur zu ändern (dieselbe Begründung wie bei
/// `item_with_policy`).
fn project_git_isolated(budget: WorkBudget) -> WorkProject {
    let mut p = project(budget);
    p.git_isolation = true;
    p
}

/// Wie `run`, aber mit gesetzter `base_revision` — Git-Isolation braucht
/// einen bestehenden Commit als Startpunkt für den ersten Item-Branch.
fn run_with_base(id: &str, base_revision: &str) -> WorkRun {
    let mut r = run(id);
    r.base_revision = Some(base_revision.to_string());
    r
}

/// Legt ein frisches Git-Repository in einem Temp-Verzeichnis an und gibt das
/// Verzeichnis und die ID des ersten Commits zurück — die Sequenz selbst
/// (`git init`, `readme.txt`, ein Commit) lebt gemeinsam mit den Unit-Tests
/// von `src/git.rs` und `tests/cli.rs` in EINER Stelle,
/// `agentkit_work::git::init_repo_with_commit` (Befund 3 des Reviews, Feature
/// `test-support`), statt hier ein drittes Mal ausgeschrieben zu sein.
fn git_repo(name: &str) -> (std::path::PathBuf, String) {
    let dir = tmp_dir(name);
    let ws = dir.to_string_lossy().to_string();
    let base = agentkit_work::git::init_repo_with_commit(&ws);
    (dir, base)
}

fn item(id: &str, seq: u64, deps: Vec<&str>, max_attempts: u32) -> WorkItem {
    WorkItem {
        id: id.into(),
        run_id: "R-1".into(),
        title: format!("Item {id}"),
        description: "Beschreibung".into(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority: 5,
        seq,
        required_role: None,
        dependencies: deps.into_iter().map(String::from).collect(),
        acceptance_criteria: vec![],
        verification_policy: agentkit_work::VerificationPolicy::None,
        verifies: None,
        claims_promoted: false,
        executor: agentkit_work::ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts,
        updated_at_ms: 0,
    }
}

/// Wie `item`, aber mit einer expliziten `VerificationPolicy` (Phase 5a) —
/// eigene Hilfsfunktion statt `item()`s Signatur zu ändern.
fn item_with_policy(
    id: &str,
    seq: u64,
    deps: Vec<&str>,
    max_attempts: u32,
    policy: agentkit_work::VerificationPolicy,
) -> WorkItem {
    let mut it = item(id, seq, deps, max_attempts);
    it.verification_policy = policy;
    it
}

fn setup(store: &WorkStore, budget: WorkBudget) {
    store
        .submit(WorkEvent::ProjectCreated {
            project: project(budget),
        })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted { run: run("R-1") })
        .unwrap();
}

/// Wie `setup`, aber mit `git_isolation: true` und `base_revision` gesetzt —
/// gemeinsamer Kern der Git-Isolations-Tests.
fn setup_git(store: &WorkStore, budget: WorkBudget, base_revision: &str) {
    store
        .submit(WorkEvent::ProjectCreated {
            project: project_git_isolated(budget),
        })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted {
            run: run_with_base("R-1", base_revision),
        })
        .unwrap();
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

// ------------------------------------------------------- ScriptedExecutor

type Step = Box<
    dyn Fn(
            &AgentWorkPackage,
            WorkToolCtx,
            Arc<WorkStore>,
            &mut dyn FnMut(&AgentEvent),
        ) -> Result<String, String>
        + Send
        + Sync,
>;

/// Test-Doppelgänger für [`AgentExecutor`]: spielt eine vorgegebene Folge von
/// Schritten ab, einen je `execute`-Aufruf. Läuft das Skript leer, kommt eine
/// leere Antwort zurück (kein Panic) — das macht Fehlkonfigurationen in
/// Tests sichtbar (die Klassifikation behandelt das als `InvalidOutput`),
/// statt sie zu verschlucken.
struct ScriptedExecutor {
    steps: Mutex<VecDeque<Step>>,
    calls: AtomicUsize,
}

impl ScriptedExecutor {
    fn new(steps: Vec<Step>) -> Self {
        ScriptedExecutor {
            steps: Mutex::new(steps.into()),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl AgentExecutor for ScriptedExecutor {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let next = self.steps.lock().unwrap().pop_front();
        match next {
            Some(f) => f(pkg, ctx, store, on_event),
            None => Ok(String::new()),
        }
    }
}

fn step_event(n: usize) -> AgentEvent {
    AgentEvent::new(agentkit::STEP, EventData::Step { step: n })
}

/// Legt `items` (Titel, Beschreibung) im laufenden Vorhaben an — simuliert
/// den Planungszug, der mehrfach `work_add_item` aufruft — und schließt mit
/// `work_submit`.
fn planning_step(items: &'static [(&'static str, &'static str)]) -> Step {
    Box::new(move |pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        for (title, description) in items {
            let snapshot = store.snapshot();
            let id = snapshot.next_item_id();
            let new_item = WorkItem {
                id: id.clone(),
                run_id: pkg.item.run_id.clone(),
                title: title.to_string(),
                description: description.to_string(),
                kind: WorkItemKind::Implementation,
                status: WorkItemStatus::Pending,
                priority: 5,
                seq: id_order(&id),
                required_role: None,
                dependencies: vec![],
                acceptance_criteria: vec![],
                verification_policy: agentkit_work::VerificationPolicy::None,
                verifies: None,
                claims_promoted: false,
                executor: agentkit_work::ExecutorKind::SingleAgent,
                attempt_count: 0,
                max_attempts: ctx.max_attempts,
                updated_at_ms: now_ms(),
            };
            store
                .submit(WorkEvent::WorkItemCreated { item: new_item })
                .unwrap();
        }
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Vorhaben zerlegt.".to_string(),
            criteria: vec![],
        });
        on_event(&step_event(2));
        Ok("Vorhaben zerlegt.".to_string())
    })
}

/// Adds `titles` the way `work_add_item` does, then ends with `end`.
fn plan_with_items(titles: &'static [&'static str], end: Step) -> Step {
    Box::new(move |pkg, ctx, store, on_event| {
        for title in titles {
            let attempt = ctx.attempt_id.clone();
            store
                .submit_with(|state| {
                    let id = state.next_item_id();
                    Ok(WorkEvent::WorkItemAddedByAgent {
                        item: WorkItem {
                            title: title.to_string(),
                            ..item(&id, id_order(&id), vec![], 3)
                        },
                        attempt,
                    })
                })
                .unwrap();
        }
        end(pkg, ctx, store, on_event)
    })
}

/// Ruft `work_submit` mit `summary` auf und beendet den Versuch erfolgreich.
fn succeed(summary: &'static str) -> Step {
    Box::new(move |_pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: summary.to_string(),
            criteria: vec![],
        });
        Ok(summary.to_string())
    })
}

/// Schließt erfolgreich ab, OHNE `work_submit` aufzurufen — die Antwort
/// selbst wird zur Summary.
fn succeed_without_submit(answer: &'static str) -> Step {
    Box::new(move |_pkg, _ctx, _store, on_event| {
        on_event(&step_event(1));
        Ok(answer.to_string())
    })
}

/// Der Executor kam gar nicht zustande (API-/Aufbaufehler).
fn fail_model(msg: &'static str) -> Step {
    Box::new(move |_pkg, _ctx, _store, on_event| {
        on_event(&step_event(1));
        Err(msg.to_string())
    })
}

/// Der Agent ist fertig geworden, die Antwort ist aber einer der bindenden
/// Sentinel-Strings des Kerns (`agent.rs`).
fn sentinel(text: &'static str) -> Step {
    Box::new(move |_pkg, _ctx, _store, on_event| {
        on_event(&step_event(1));
        Ok(text.to_string())
    })
}

/// Legt ein Artefakt über die ECHTE Tool-Registry ab (`work_artifact`) und
/// schließt danach mit `work_submit` ab — für Tests der Phase 5b, die eine
/// Artefaktangabe im Prüf-Item-Auftragstext erwarten.
fn succeed_with_artifact(summary: &'static str, filename: &'static str) -> Step {
    Box::new(move |_pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let raw = tools
            .call(
                "work_artifact",
                json!({
                    "kind": "analysis",
                    "filename": filename,
                    "content": "Ergebnis der Analyse.",
                    "summary": "Analyse-Ergebnis"
                }),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: summary.to_string(),
            criteria: vec![],
        });
        Ok(summary.to_string())
    })
}

/// Ruft `work_verdict` über die ECHTE Tool-Registry auf (simuliert den
/// Prüf-Agenten eines automatisch angelegten Prüf-Items, Phase 5b) und
/// schließt danach mit `work_submit` ab.
fn verdict(approved: bool, reason: &'static str) -> Step {
    Box::new(move |_pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let raw = tools
            .call(
                "work_verdict",
                json!({"approved": approved, "reason": reason}),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Urteil erfasst.".to_string(),
            criteria: vec![],
        });
        Ok("Urteil erfasst.".to_string())
    })
}

/// Ruft `work_submit` auf, OHNE je `work_verdict` gerufen zu haben — simuliert
/// ein Prüf-Item, das seinen Versuch abschließt, ohne ein Urteil abzugeben.
fn succeed_without_verdict(summary: &'static str) -> Step {
    Box::new(move |_pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: summary.to_string(),
            criteria: vec![],
        });
        Ok(summary.to_string())
    })
}

/// Test-Doppelgänger für [`GraphGateway`] (Duplikat-Begründung siehe
/// `tests/graph.rs`/`tests/tools.rs`): zeichnet `promote`-Aufrufe auf, kann
/// optional fehlschlagen.
#[derive(Default)]
struct FakeGraph {
    promoted: Mutex<Vec<String>>,
    fail: bool,
}

impl GraphGateway for FakeGraph {
    fn recall(&self, _query: &str) -> Option<String> {
        None
    }

    fn record_claims(
        &self,
        _prov: &WorkProvenance,
        claims: &[ClaimText],
    ) -> Result<Vec<String>, String> {
        Ok((1..=claims.len()).map(|n| format!("C-{n}")).collect())
    }

    fn promote(&self, claim_ids: &[String]) -> Result<usize, String> {
        if self.fail {
            return Err("Graph nicht erreichbar (simuliert)".to_string());
        }
        self.promoted
            .lock()
            .unwrap()
            .extend(claim_ids.iter().cloned());
        Ok(claim_ids.len())
    }
}

// ------------------------------------------------------------ ensure_plan_item

#[test]
fn ensure_plan_item_legt_genau_ein_planungs_item_an_und_beim_zweiten_mal_keines_mehr() {
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());

    let id = ensure_plan_item(&store, "R-1").unwrap();
    assert!(id.is_some());
    let snapshot = store.snapshot();
    assert_eq!(snapshot.items.len(), 1);
    let plan_item = snapshot.items.values().next().unwrap();
    assert_eq!(plan_item.kind, WorkItemKind::Planning);
    assert_eq!(plan_item.title, "Vorhaben zerlegen");

    let second = ensure_plan_item(&store, "R-1").unwrap();
    assert_eq!(second, None);
    assert_eq!(
        store.snapshot().items.len(),
        1,
        "kein zweites Item entstanden"
    );
}

// -------------------------------------------------------------- run_to_completion

#[test]
fn vollstaendiger_lauf_erledigt_planung_und_beide_folge_items() {
    let ws = tmp_dir("voll");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());

    let executor = ScriptedExecutor::new(vec![
        planning_step(&[
            ("A umsetzen", "Erstes Teilstück."),
            ("B umsetzen", "Zweites Teilstück."),
        ]),
        succeed("A erledigt."),
        succeed("B erledigt."),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert_eq!(outcome.attempts, 3);
    assert_eq!(outcome.completed.len(), 3);
    assert!(outcome.failed.is_empty());

    let state = store.snapshot();
    assert_eq!(state.items.len(), 3);
    assert!(state
        .items
        .values()
        .all(|it| it.status == WorkItemStatus::Completed));

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn planungs_item_ohne_neue_items_meldet_einen_hinweis_und_gilt_als_blockiert() {
    // Regressionstest zu Befund 2 (Handprobe): vor der Korrektur endete dieser
    // Lauf mit `CompletionReason::AllItemsDone` — eine falsche Erfolgsmeldung
    // (Exit 0 in der CLI), obwohl die Zerlegung nichts erzeugt hat und das
    // Vorhaben nachweislich unbearbeitet blieb. Der `Note`-Hinweis allein
    // reicht nicht, weil ein Skript nur den Exit-Code sieht.
    let ws = tmp_dir("leere_planung");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());

    // Der Planungszug schließt erfolgreich ab, legt aber KEIN einziges neues
    // Item an — der Lauf darf das nicht stillschweigend als "erledigt"
    // durchgehen lassen, ohne den Nutzer zu warnen.
    let executor = ScriptedExecutor::new(vec![succeed("Nichts zu tun gefunden.")]);
    let cancel = new_cancel();
    let mut notes = Vec::new();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |ev| {
        if let WorkProgress::Note(msg) = ev {
            notes.push(msg);
        }
    })
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::Blocked);
    assert_eq!(
        store.snapshot().items.len(),
        1,
        "nur das Planungs-Item selbst existiert"
    );
    assert!(
        notes.iter().any(|n| n.contains("kein einziges Work Item")),
        "{notes:?}"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn fehlversuch_wird_wiederholt_und_das_zweite_mal_erfolgreich() {
    let ws = tmp_dir("retry");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![fail_model("boom"), succeed("passt jetzt")]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert_eq!(outcome.attempts, 2);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(
        state.items["W-1"].attempt_count, 1,
        "genau ein Fehlversuch zählte"
    );

    let mut attempts: Vec<_> = state
        .attempts
        .values()
        .filter(|a| a.work_item_id == "W-1")
        .collect();
    attempts.sort_by_key(|a| id_order(&a.id));
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, agentkit_work::AttemptStatus::Failed);
    assert_eq!(attempts[1].status, agentkit_work::AttemptStatus::Succeeded);

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn erschoepfte_max_attempts_blockiert_den_abhaengigen_nachfolger() {
    let ws = tmp_dir("erschoepft");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 2),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec!["W-1"], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![fail_model("f1"), fail_model("f2")]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::Blocked);
    assert_eq!(outcome.attempts, 2);
    assert_eq!(outcome.failed, vec!["W-1".to_string()]);
    assert!(outcome.completed.is_empty());

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
    assert_eq!(state.items["W-2"].status, WorkItemStatus::Pending);
    assert_eq!(state.runs["R-1"].status, RunStatus::Completed);

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn abbruch_vor_dem_naechsten_item_pausiert_sauber_ohne_haengendes_item() {
    let ws = tmp_dir("abbruch");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed("W-1 fertig.")]);
    let cancel = new_cancel();
    let cancel_setter = cancel.clone();
    let mut saw_first_done = false;
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |ev| {
        if let WorkProgress::ItemDone { .. } = ev {
            if !saw_first_done {
                saw_first_done = true;
                cancel_setter.store(true, Ordering::SeqCst);
            }
        }
    })
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::Canceled);
    assert_eq!(outcome.attempts, 1);

    let state = store.snapshot();
    assert_eq!(state.runs["R-1"].status, RunStatus::Paused);
    assert!(
        state
            .items
            .values()
            .all(|it| it.status != WorkItemStatus::Running),
        "kein Item darf nach einem sauberen Abbruch Running bleiben"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn abgebrochene_antwort_setzt_interrupted_und_pausiert_ohne_attempt_zu_verbrauchen() {
    let ws = tmp_dir("interrupted");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![sentinel("(abgebrochen)")]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::Canceled);
    let state = store.snapshot();
    assert_eq!(state.runs["R-1"].status, RunStatus::Paused);
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Pending);
    assert_eq!(
        state.items["W-1"].attempt_count, 0,
        "ein unterbrochener Versuch zählt nicht gegen max_attempts"
    );
    let attempt = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-1")
        .unwrap();
    assert_eq!(attempt.status, agentkit_work::AttemptStatus::Interrupted);

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn fehlendes_work_submit_gilt_trotzdem_als_erfolg_mit_hinweis() {
    let ws = tmp_dir("kein_submit");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed_without_submit(
        "Alles erledigt, aber ohne work_submit.",
    )]);
    let cancel = new_cancel();
    let mut notes = Vec::new();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |ev| {
        if let WorkProgress::Note(msg) = ev {
            notes.push(msg);
        }
    })
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    let attempt = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-1")
        .unwrap();
    assert_eq!(
        attempt.summary.as_deref(),
        Some("Alles erledigt, aber ohne work_submit.")
    );
    assert_eq!(
        notes.len(),
        1,
        "genau ein Hinweis auf fehlenden work_submit"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn heartbeat_secs_0_verlaengert_bei_jedem_ereignis_das_lease() {
    let ws = tmp_dir("heartbeat");
    let store_dir = ws.join(".agentkit").join("work").join("demo");
    let store = Arc::new(WorkStore::open(&store_dir).unwrap());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    // Reads the journal in the MIDDLE of the attempt: each lease renewal must
    // be there as soon as it happens, not only when the attempt ends.
    let captured_journal: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured = captured_journal.clone();
    let journal_path = store_dir.join("work.jsonl");
    let step: Step = Box::new(move |_pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        on_event(&step_event(2));
        *captured.lock().unwrap() = std::fs::read_to_string(&journal_path).ok();
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "fertig".to_string(),
            criteria: vec![],
        });
        Ok("fertig".to_string())
    });
    let executor = ScriptedExecutor::new(vec![step]);

    let mut runner_cfg = cfg(&ws);
    runner_cfg.heartbeat_secs = 0;
    let cancel = new_cancel();
    run_to_completion(&store, "R-1", &executor, &runner_cfg, &cancel, &mut |_| {}).unwrap();

    let journal = captured_journal
        .lock()
        .unwrap()
        .clone()
        .expect("Journal wurde während des Versuchs gelesen");
    assert!(
        journal.contains("\"kind\":\"lease_renewed\""),
        "Journal enthält keine Lease-Verlängerung:\n{journal}"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn neustart_mitten_im_lauf_wiederholt_das_erste_item_nicht() {
    let ws = tmp_dir("neustart");
    let store_dir = ws.join(".agentkit").join("work").join("demo");

    // Ein einziger Doppelgänger über beide "Prozesse" hinweg — seine
    // Aufrufzahl beweist, dass das erste Item im zweiten Lauf NICHT erneut
    // ausgeführt wird.
    let executor = ScriptedExecutor::new(vec![succeed("W-1 fertig."), succeed("W-2 fertig.")]);

    {
        let store = Arc::new(WorkStore::open(&store_dir).unwrap());
        setup(&store, WorkBudget::default());
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item("W-1", 1, vec![], 3),
            })
            .unwrap();
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item("W-2", 2, vec![], 3),
            })
            .unwrap();

        let cancel = new_cancel();
        let cancel_setter = cancel.clone();
        let mut saw_first_done = false;
        let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |ev| {
            if let WorkProgress::ItemDone { .. } = ev {
                if !saw_first_done {
                    saw_first_done = true;
                    cancel_setter.store(true, Ordering::SeqCst);
                }
            }
        })
        .unwrap();
        assert_eq!(outcome.reason, CompletionReason::Canceled);
        // Store fällt hier aus dem Scope — simuliert den Neustart.
    }

    let reopened = Arc::new(WorkStore::open(&store_dir).unwrap());
    // Pflicht laut Doku: der Aufrufer erholt sich, BEVOR er weiterläuft.
    recovery::recover_all(&reopened, now_ms()).unwrap();

    let cancel2 = new_cancel();
    let outcome2 = run_to_completion(
        &reopened,
        "R-1",
        &executor,
        &cfg(&ws),
        &cancel2,
        &mut |_| {},
    )
    .unwrap();

    assert_eq!(outcome2.reason, CompletionReason::AllItemsDone);
    assert_eq!(outcome2.completed, vec!["W-2".to_string()]);
    assert_eq!(
        executor.calls(),
        2,
        "insgesamt genau zwei Versuche über beide Läufe"
    );

    let state = reopened.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(state.items["W-2"].status, WorkItemStatus::Completed);

    std::fs::remove_dir_all(&ws).ok();
}

/// `runner::record_interrupted` (Stop-Knopf) und `recovery::recover_matching`
/// (abgelaufenes Lease) journalen seit dem Refactoring beide über die
/// gemeinsame `recovery::interrupt_attempt` — dieser Test belegt, dass beide
/// Wege in den relevanten Feldern denselben Zustand hinterlassen, statt zwei
/// eigenständig gepflegte Kopien derselben Regel zu vergleichen.
#[test]
fn abgebrochener_versuch_und_lease_recovery_hinterlassen_denselben_zustand() {
    let ws = tmp_dir("interrupt_gleichheit");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec![], 3),
        })
        .unwrap();

    // W-1: Stop-Knopf mitten im Versuch (`runner::record_interrupted`).
    let executor = ScriptedExecutor::new(vec![sentinel("(abgebrochen)")]);
    let cancel = new_cancel();
    run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    // W-2: claimt, dann läuft das Lease ab, ohne dass je ein Versuch endet —
    // `recovery::recover_all` räumt das über den Lease-Ablauf-Pfad auf.
    store
        .submit(WorkEvent::WorkItemClaimed {
            item: "W-2".into(),
            agent: "worker-1".into(),
            attempt: "A-2".into(),
            lease_expires_ms: 1_000,
            at_ms: 0,
        })
        .unwrap();
    recovery::recover_all(&store, 5_000).unwrap();

    let state = store.snapshot();
    let item1 = &state.items["W-1"];
    let item2 = &state.items["W-2"];
    assert_eq!(item1.status, WorkItemStatus::Pending);
    assert_eq!(item1.status, item2.status);
    assert_eq!(
        item1.attempt_count, 0,
        "ein unterbrochener Versuch zählt nicht gegen max_attempts"
    );
    assert_eq!(item1.attempt_count, item2.attempt_count);

    let attempt1 = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-1")
        .unwrap();
    let attempt2 = &state.attempts["A-2"];
    assert_eq!(attempt1.status, agentkit_work::AttemptStatus::Interrupted);
    assert_eq!(attempt1.status, attempt2.status);
    assert_eq!(
        attempt1.failure.as_ref().unwrap().kind,
        agentkit_work::FailureKind::Interrupted
    );
    assert_eq!(
        attempt1.failure.as_ref().unwrap().kind,
        attempt2.failure.as_ref().unwrap().kind
    );
    assert!(attempt1.finished_at_ms.is_some());
    assert!(attempt2.finished_at_ms.is_some());

    std::fs::remove_dir_all(&ws).ok();
}

/// Belegt, dass das Arbeitspaket des Nachfolgers weiterhin einen ECHTEN,
/// auf der Platte lesbaren Pfad zum Vorgänger-Artefakt nennt — auch nach der
/// Pfadkorrektur (Versuch statt nur Item im Pfad). Der Vorgänger legt sein
/// Artefakt über die echte `work_artifact`-Registry ab (kein handgestrickter
/// `rel_path`), das Arbeitspaket des Nachfolgers wird über den echten
/// `AgentWorkPackage::build`-Pfad gebaut (via `run_to_completion`), und am
/// Ende wird die Datei unter `workspace.join(rel_path)` TATSÄCHLICH gelesen.
///
/// Workspace UND Store-Verzeichnis sind hier bewusst dasselbe Verzeichnis
/// (wie in `tests/tools.rs`s `registry()`-Helfer): `rel_path` ist relativ zu
/// `ctx.artifacts_dir`s Elternverzeichnis (`artifacts/…`, siehe `tools.rs`),
/// und `ctx.artifacts_dir` ist `store.dir().join("artifacts")` — das
/// Auseinanderhalten von "wo der Store liegt" und "wo der Agent-Workspace
/// liegt" ist eine separate CLI-Verdrahtungsfrage (`project.workspace` vs.
/// `--dir`), nicht Gegenstand dieser Pfadkorrektur.
#[test]
fn nachfolger_bekommt_vorgaenger_artefakt_als_tatsaechlich_lesbaren_pfad() {
    let ws = tmp_dir("vorgaenger_pfad");
    let store = Arc::new(WorkStore::open(&ws).unwrap());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec!["W-1"], 3),
        })
        .unwrap();

    let captured_rel_path: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured = captured_rel_path.clone();

    // W-1: legt das Artefakt über die echte Tool-Registry ab.
    let artifact_step: Step = Box::new(move |_pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let raw = tools
            .call(
                "work_artifact",
                json!({
                    "kind": "analysis",
                    "filename": "befund.md",
                    "content": "Ursache gefunden.",
                    "summary": "Analyse der Ursache"
                }),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "W-1 fertig.".to_string(),
            criteria: vec![],
        });
        Ok("W-1 fertig.".to_string())
    });

    // W-2: liest sein Arbeitspaket und merkt sich den genannten Pfad des
    // Vorgänger-Artefakts, statt ihn zu erraten.
    let read_step: Step = Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        assert_eq!(
            pkg.predecessor_artifacts.len(),
            1,
            "{:?}",
            pkg.predecessor_artifacts
        );
        let (item_id, path, _summary) = &pkg.predecessor_artifacts[0];
        assert_eq!(item_id, "W-1");
        *captured.lock().unwrap() = Some(path.clone());
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "W-2 fertig.".to_string(),
            criteria: vec![],
        });
        Ok("W-2 fertig.".to_string())
    });

    let executor = ScriptedExecutor::new(vec![artifact_step, read_step]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let rel_path = captured_rel_path
        .lock()
        .unwrap()
        .clone()
        .expect("W-2 hat den Pfad des Vorgänger-Artefakts gesehen");
    // Versuch steckt mit im Pfad (Regressionskorrektur) — nicht nur
    // "artifacts/W-1/befund.md".
    assert!(
        rel_path.starts_with("artifacts/W-1/A-") && rel_path.ends_with("/befund.md"),
        "erwarte artifacts/W-1/<attempt>/befund.md: {rel_path}"
    );
    assert!(!rel_path.contains('\\'));

    // Der Pfad ist workspace-relativ (siehe `WorkToolCtx::artifacts_dir`-Doku)
    // — `read_file` fände die Datei genau hier. Wir lesen sie hier direkt,
    // um den Pfad wirklich auf der Platte zu prüfen statt nur den String.
    let full_path = ws.join(&rel_path);
    assert_eq!(
        std::fs::read_to_string(&full_path)
            .expect("Artefakt-Datei unter dem genannten Pfad lesbar"),
        "Ursache gefunden."
    );

    std::fs::remove_dir_all(&ws).ok();
}

// -------------------------------------------------------------------- E2E

/// Ende-zu-Ende mit einem echten agentkit-Agenten (`CodingAgentExecutor`) und
/// `FakeLlm`: das Modell ruft `work_add_item`, `work_artifact` und
/// `work_submit` wirklich über die Registry auf. `approve` lehnt alles ab,
/// damit kein `run_shell` startet — braucht kein Netz.
#[test]
fn e2e_mit_codingagentexecutor_und_fakellm_legt_das_artefakt_wirklich_an() {
    let ws = tmp_dir("e2e");
    let store_dir = ws.join(".agentkit").join("work").join("demo");
    let store = Arc::new(WorkStore::open(&store_dir).unwrap());
    setup(&store, WorkBudget::default());

    // Turn 1 (Planungs-Item, Schritt 1): work_add_item.
    // Turn 2 (Planungs-Item, Schritt 2, nach dem Tool-Ergebnis): fertig, ohne
    //         work_submit — zählt als Erfolg mit Hinweis (siehe Runner-Klassifikation).
    // Turn 3 (Umsetzungs-Item, Schritt 1): work_artifact.
    // Turn 4 (Umsetzungs-Item, Schritt 2): work_submit.
    // Turn 5 (Umsetzungs-Item, Schritt 3): fertig.
    let llm = Arc::new(FakeLlm::new(vec![
        vec![Chunk::tool(
            0,
            "c1",
            "work_add_item",
            &json!({
                "title": "Ergebnis ablegen",
                "description": "Lege das Ergebnis als Artefakt ab.",
                "kind": "implementation"
            })
            .to_string(),
        )],
        vec![Chunk::text("Vorhaben in ein Teilitem zerlegt.")],
        vec![Chunk::tool(
            0,
            "c2",
            "work_artifact",
            &json!({
                "kind": "code",
                "filename": "ergebnis.txt",
                "content": "fertig!",
                "summary": "Ergebnis abgelegt"
            })
            .to_string(),
        )],
        vec![Chunk::tool(
            0,
            "c3",
            "work_submit",
            &json!({"summary": "Datei geschrieben.", "criteria": []}).to_string(),
        )],
        vec![Chunk::text("Fertig.")],
    ]));

    let executor = CodingAgentExecutor {
        llm: llm.clone(),
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        // Tests laufen in Wegwerf-Workspaces ohne AGENTS.md; `false` haelt sie
        // ausserdem von einer globalen Datei der Entwicklerin unabhaengig.
        project_instructions: false,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::RunStrategy::default(),
    };

    let cancel = new_cancel();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {})
        .unwrap_or_else(|e| panic!("Lauf gescheitert: {e}"));

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let state = store.snapshot();
    let impl_item = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Implementation)
        .expect("Umsetzungs-Item wurde von work_add_item angelegt");
    assert_eq!(impl_item.status, WorkItemStatus::Completed);

    // `rel_path` trägt seit der Pfadkorrektur den Versuch mit
    // (`artifacts/<item>/<attempt>/<datei>`), dessen ID hier nicht vorab
    // bekannt ist — deshalb über den journalten Artefakt-Datensatz auflösen
    // statt den Pfad zu erraten.
    let artifact = state
        .artifacts
        .values()
        .find(|a| a.work_item_id == impl_item.id)
        .expect("work_artifact hat ein Artefakt journalt");
    let artifact_path = store_dir.join(&artifact.rel_path);
    assert_eq!(
        std::fs::read_to_string(&artifact_path).expect("Artefakt-Datei existiert"),
        "fertig!"
    );

    std::fs::remove_dir_all(&ws).ok();
}

/// Wie [`e2e_mit_codingagentexecutor_und_fakellm_legt_das_artefakt_wirklich_an`],
/// aber mit `--strategy plan_execute`: das Planungs-Item läuft weiterhin
/// direkt (Zerlegen wird nicht beplant), der Umsetzungs-Versuch dagegen über
/// den Phasen-Treiber — dessen Events (Sources „plan", „schritt 1/2", …)
/// kommen über die EventBus-Brücke beim Fortschritts-Callback des Runners an.
#[test]
fn e2e_plan_execute_strategie_laeuft_ueber_den_phasen_treiber() {
    let ws = tmp_dir("e2e_plan_execute");
    let store_dir = ws.join(".agentkit").join("work").join("demo");
    let store = Arc::new(WorkStore::open(&store_dir).unwrap());
    setup(&store, WorkBudget::default());

    let llm = Arc::new(FakeLlm::new(vec![
        // Planungs-Item, DIREKT: work_add_item, dann fertig.
        vec![Chunk::tool(
            0,
            "c1",
            "work_add_item",
            &json!({
                "title": "Ergebnis ablegen",
                "description": "Lege das Ergebnis als Artefakt ab.",
                "kind": "implementation"
            })
            .to_string(),
        )],
        vec![Chunk::text("Vorhaben in ein Teilitem zerlegt.")],
        // Umsetzungs-Item, PLAN-EXECUTE: Plan-Phase …
        vec![Chunk::text(
            r#"["Artefakt ablegen", "Versuch abschließen"]"#,
        )],
        // … Schritt 1/2 (Tool + Antwort), Reflexion …
        vec![Chunk::tool(
            0,
            "c2",
            "work_artifact",
            &json!({
                "kind": "code",
                "filename": "ergebnis.txt",
                "content": "fertig!",
                "summary": "Ergebnis abgelegt"
            })
            .to_string(),
        )],
        vec![Chunk::text("Artefakt liegt vor.")],
        vec![Chunk::text("ERLEDIGT")],
        // … Schritt 2/2 (work_submit + Antwort), Reflexion, Abschluss.
        vec![Chunk::tool(
            0,
            "c3",
            "work_submit",
            &json!({"summary": "Datei geschrieben.", "criteria": []}).to_string(),
        )],
        vec![Chunk::text("Abgeschlossen.")],
        vec![Chunk::text("ERLEDIGT")],
        vec![Chunk::text("Alles erledigt.")],
    ]));

    let executor = CodingAgentExecutor {
        llm: llm.clone(),
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        // Tests laufen in Wegwerf-Workspaces ohne AGENTS.md; `false` haelt sie
        // ausserdem von einer globalen Datei der Entwicklerin unabhaengig.
        project_instructions: false,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::run_strategy_from_str("plan_execute"),
    };

    let cancel = new_cancel();
    let mut sources = Vec::new();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |p| {
        if let WorkProgress::Agent { event: ev, .. } = &p {
            if !ev.source.is_empty() && !sources.contains(&ev.source) {
                sources.push(ev.source.clone());
            }
        }
    })
    .unwrap_or_else(|e| panic!("Lauf gescheitert: {e}"));

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert_eq!(llm.calls(), 10);
    for source in ["plan", "schritt 1/2", "schritt 2/2", "abschluss"] {
        assert!(
            sources.iter().any(|s| s == source),
            "Source {source:?} fehlt — gesehen: {sources:?}"
        );
    }

    let state = store.snapshot();
    let impl_item = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Implementation)
        .expect("Umsetzungs-Item wurde von work_add_item angelegt");
    assert_eq!(impl_item.status, WorkItemStatus::Completed);
    // Die `work_submit`-Zusammenfassung gewinnt gegen den Abschluss-Text des
    // Treibers — der Klassifikations-Pfad des Runners bleibt unverändert.
    let attempt = state
        .attempts
        .values()
        .find(|a| a.work_item_id == impl_item.id)
        .expect("Versuch des Umsetzungs-Items journalt");
    assert_eq!(attempt.summary.as_deref(), Some("Datei geschrieben."));
    // Die Schritt-Zählung lief über die Brücke mit.
    assert!(attempt.steps > 0, "STEP-Events kamen nicht beim Runner an");

    std::fs::remove_dir_all(&ws).ok();
}

// ------------------------------------------------- Phase 5a: Verifikation
//
// Testkommando `cargo --version`/`cargo <bogus>`: `cargo` ist auf JEDER
// Maschine vorhanden, auf der `cargo test` überhaupt läuft — plattform-
// unabhängig (Windows/Linux/musl) und ohne Netzzugriff. `cargo --version`
// liefert deterministisch Exit 0; ein erfundenes Unterkommando liefert
// deterministisch einen Fehler (Cargo löst Unterkommandos rein lokal auf,
// kein Netz nötig) — beides ohne eine einzige neue Dependency oder ein
// eigens für den Test angelegtes Skript.

#[test]
fn policy_none_verhaelt_sich_exakt_wie_vor_phase_5a() {
    // Regressionsschutz: Standard-Policy `None` ändert nichts am bisherigen
    // Ablauf — direkt `Completed`, kein `verification`-Ausgang am Versuch.
    let ws = tmp_dir("policy_none");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed("fertig")]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(
        state.attempts["A-1"].verification, None,
        "ohne Verifikationspolicy bleibt das Feld leer, wie vor Phase 5a"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn automated_tests_mit_erfolgreichem_kommando_schliesst_item_ab_und_journalt_verification_approved()
{
    let ws = tmp_dir("verify_ok");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_with_policy(
                "W-1",
                1,
                vec![],
                3,
                agentkit_work::VerificationPolicy::AutomatedTests {
                    command: "cargo --version".to_string(),
                },
            ),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed("Alles fertig.")]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(
        state.attempts["A-1"].verification,
        Some(agentkit_work::AttemptVerification::Approved {
            by: "automated_tests".to_string(),
            reason: None,
        })
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn automated_tests_abgelehntes_kommando_erhoeht_attempt_count_setzt_pending_und_der_grund_erscheint_im_naechsten_arbeitspaket(
) {
    let ws = tmp_dir("verify_reject");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_with_policy(
                "W-1",
                1,
                vec![],
                3,
                agentkit_work::VerificationPolicy::AutomatedTests {
                    command: "cargo this-subcommand-does-not-exist-xyz".to_string(),
                },
            ),
        })
        .unwrap();

    // Der ZWEITE Anlauf (nach der ersten Ablehnung) beobachtet sein eigenes
    // Arbeitspaket, statt nur den Endzustand des Laufs zu prüfen — genau dort
    // muss der Ablehnungsgrund laut §12 auftauchen.
    let previous_failures_count: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));
    let mentions_verification: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let count_handle = previous_failures_count.clone();
    let mentions_handle = mentions_verification.clone();
    let second_step: Step = Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        *count_handle.lock().unwrap() = Some(pkg.previous_failures.len());
        *mentions_handle.lock().unwrap() = pkg.render().contains("Verifikation abgelehnt");
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "zweiter Versuch".to_string(),
            criteria: vec![],
        });
        Ok("zweiter Versuch".to_string())
    });
    let executor = ScriptedExecutor::new(vec![succeed("erster Versuch"), second_step]);
    let cancel = new_cancel();
    // Ergebnis des Gesamtlaufs ist hier nicht der Punkt (das Skript ist nach
    // zwei Einträgen erschöpft, der dritte Anlauf scheitert dann als
    // `InvalidOutput`) — beobachtet wird nur der zweite Anlauf.
    let _ = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {});

    assert_eq!(
        *previous_failures_count.lock().unwrap(),
        Some(1),
        "genau eine vorherige Fehlerursache beim zweiten Anlauf"
    );
    assert!(
        *mentions_verification.lock().unwrap(),
        "das Arbeitspaket des zweiten Anlaufs muss die abgelehnte Verifikation nennen"
    );

    let state = store.snapshot();
    match &state.attempts["A-1"].verification {
        Some(agentkit_work::AttemptVerification::Rejected { by, reason }) => {
            assert_eq!(by, "automated_tests");
            assert!(!reason.trim().is_empty(), "der Grund darf nicht leer sein");
        }
        other => panic!("erwarte Rejected, war {other:?}"),
    }
    assert!(
        state.attempts.contains_key("A-2"),
        "ein zweiter Versuch fand nur statt, weil W-1 nach der Ablehnung wieder 'pending' wurde"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn automated_tests_scheitert_wiederholt_bis_max_attempts_item_wird_failed_lauf_blocked() {
    let ws = tmp_dir("verify_exhausted");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_with_policy(
                "W-1",
                1,
                vec![],
                2,
                agentkit_work::VerificationPolicy::AutomatedTests {
                    command: "cargo this-subcommand-does-not-exist-xyz".to_string(),
                },
            ),
        })
        .unwrap();

    // Zwei erfolgreiche Agentenzüge, die BEIDE an derselben (immer
    // fehlschlagenden) Prüfung scheitern — max_attempts=2 ist danach erschöpft.
    let executor =
        ScriptedExecutor::new(vec![succeed("erster Versuch"), succeed("zweiter Versuch")]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::Blocked);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
    assert_eq!(state.items["W-1"].attempt_count, 2);

    std::fs::remove_dir_all(&ws).ok();
}

/// Befund des Code-Reviews: ein nicht startbares Prüfkommando (Tippfehler,
/// falscher Programmname) ist ein Konfigurationsfehler des Operators, kein
/// fachlicher Fehlschlag — er darf nicht wie eine abgelehnte Prüfung
/// `attempt_count` erhöhen (der Agent selbst hat korrekt gearbeitet), sondern
/// muss den Lauf sichtbar mit einem harten Fehler abbrechen.
#[test]
fn automated_tests_mit_nicht_startbarem_kommando_bricht_den_lauf_mit_hartem_fehler_ab() {
    let ws = tmp_dir("verify_unstartable");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_with_policy(
                "W-1",
                1,
                vec![],
                3,
                agentkit_work::VerificationPolicy::AutomatedTests {
                    command: "agentkit-work-totally-nonexistent-program-xyz".to_string(),
                },
            ),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed("fertig")]);
    let cancel = new_cancel();
    let result = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {});

    assert!(
        result.is_err(),
        "erwarte einen harten Fehler statt eines RunOutcome"
    );
    let state = store.snapshot();
    assert_eq!(
        state.attempts["A-1"].status,
        agentkit_work::AttemptStatus::Succeeded,
        "der Versuch des Agenten selbst war korrekt und bleibt das auch"
    );
    assert_eq!(
        state.items["W-1"].attempt_count, 0,
        "ein Konfigurationsfehler des Prüfkommandos zaehlt nicht als Fehlversuch"
    );
    assert_eq!(
        state.items["W-1"].status,
        WorkItemStatus::AwaitingVerification
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn human_approval_laesst_lauf_mit_awaiting_verification_enden() {
    let ws = tmp_dir("human_approval");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_with_policy(
                "W-1",
                1,
                vec![],
                3,
                agentkit_work::VerificationPolicy::HumanApproval,
            ),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed("Fertig, wartet auf Freigabe.")]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AwaitingVerification);
    let state = store.snapshot();
    assert_eq!(
        state.items["W-1"].status,
        WorkItemStatus::AwaitingVerification
    );
    assert_eq!(state.runs["R-1"].status, RunStatus::Paused);
    // `WorkRun::completion_reason` wird nur von `RunCompleted`/`RunCanceled`
    // gesetzt, nicht von `RunPaused` (bestehende Einschränkung, gilt
    // gleichermaßen für den Budget- und den Stop-Knopf-Pausenfall — kein
    // neues Verhalten dieser Phase). Der tatsächliche Grund steckt im
    // zurückgegebenen `RunOutcome::reason` (oben geprüft) und in der
    // `RunPaused.reason`-Zeichenkette im Journal.

    std::fs::remove_dir_all(&ws).ok();
}

// --------------------------------------------------- IndependentAgent (Phase 5b)

/// Item mit den beiden gebräuchlichen Feldern für die Phase-5b-Tests: eigene
/// Akzeptanzkriterien statt der leeren Liste aus `item()`.
fn item_for_review(id: &str, seq: u64, max_attempts: u32) -> WorkItem {
    let mut it = item_with_policy(
        id,
        seq,
        vec![],
        max_attempts,
        agentkit_work::VerificationPolicy::IndependentAgent,
    );
    it.acceptance_criteria = vec![
        "Kriterium A erfüllt".to_string(),
        "Kriterium B belegt".to_string(),
    ];
    it
}

#[test]
fn independent_agent_erzeugt_nach_erfolg_genau_ein_pruef_item_mit_verifies_rolle_reviewer_ohne_abhaengigkeiten(
) {
    let ws = tmp_dir("independent_agent_spawn");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 3),
        })
        .unwrap();

    let executor =
        ScriptedExecutor::new(vec![succeed_with_artifact("Analyse fertig.", "analyse.md")]);
    let cancel = new_cancel();
    let _ = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {});

    let state = store.snapshot();
    let review_items: Vec<&WorkItem> = state
        .items
        .values()
        .filter(|it| it.kind == WorkItemKind::Review)
        .collect();
    assert_eq!(
        review_items.len(),
        1,
        "genau ein Prüf-Item, kein Regress: {review_items:?}"
    );
    let review = review_items[0];
    assert_eq!(review.verifies, Some("W-1".to_string()));
    assert_eq!(review.required_role, Some("reviewer".to_string()));
    assert!(
        review.dependencies.is_empty(),
        "ein Prüf-Item hat bewusst keine Abhängigkeit auf das geprüfte Item"
    );
    assert_eq!(
        review.verification_policy,
        agentkit_work::VerificationPolicy::None,
        "ein Prüf-Item wird nicht selbst geprüft (kein Regress)"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn pruef_item_beschreibung_enthaelt_akzeptanzkriterien_und_artefaktpfade_des_geprueften_versuchs() {
    let ws = tmp_dir("independent_agent_beschreibung");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 3),
        })
        .unwrap();

    let executor =
        ScriptedExecutor::new(vec![succeed_with_artifact("Analyse fertig.", "analyse.md")]);
    let cancel = new_cancel();
    let _ = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {});

    let state = store.snapshot();
    let review = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Review)
        .expect("Prüf-Item fehlt");
    assert!(
        review.description.contains("Kriterium A erfüllt")
            && review.description.contains("Kriterium B belegt"),
        "Akzeptanzkriterien fehlen wörtlich in der Beschreibung:\n{}",
        review.description
    );
    assert!(
        review.description.contains("artifacts/W-1/A-1/analyse.md"),
        "Artefaktpfad des geprüften Versuchs fehlt in der Beschreibung:\n{}",
        review.description
    );
    assert!(
        review.description.contains("read_file"),
        "Hinweis, die Artefakte über read_file zu lesen, fehlt"
    );
    assert!(
        review.description.contains("NICHT")
            && review
                .description
                .to_lowercase()
                .contains("gesprächsverlauf"),
        "die ausdrückliche Ansage, dass der Gesprächsverlauf des Autors nicht vorliegt, fehlt:\n{}",
        review.description
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn zustimmung_schliesst_geprueftes_item_und_pruef_item_ab_und_lauf_endet_all_items_done() {
    let ws = tmp_dir("independent_agent_approve");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![
        succeed_with_artifact("Analyse fertig.", "analyse.md"),
        verdict(true, "Beide Kriterien erfüllt und belegt."),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    let review = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Review)
        .expect("Prüf-Item fehlt");
    assert_eq!(review.status, WorkItemStatus::Completed);

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn ablehnung_setzt_geprueftes_item_zurueck_auf_pending_und_grund_erscheint_im_naechsten_arbeitspaket(
) {
    let ws = tmp_dir("independent_agent_reject");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 3),
        })
        .unwrap();

    let previous_failures_count: Arc<Mutex<Option<usize>>> = Arc::new(Mutex::new(None));
    let mentions_verification: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    let attempt_count_at_second_claim: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
    let count_handle = previous_failures_count.clone();
    let mentions_handle = mentions_verification.clone();
    let attempt_count_handle = attempt_count_at_second_claim.clone();
    let second_step: Step = Box::new(move |pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        *count_handle.lock().unwrap() = Some(pkg.previous_failures.len());
        *mentions_handle.lock().unwrap() = pkg.render().contains("Verifikation abgelehnt");
        *attempt_count_handle.lock().unwrap() = Some(store.snapshot().items["W-1"].attempt_count);
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "zweiter Versuch".to_string(),
            criteria: vec![],
        });
        Ok("zweiter Versuch".to_string())
    });
    let executor = ScriptedExecutor::new(vec![
        succeed_with_artifact("Analyse fertig.", "analyse.md"),
        verdict(false, "Kriterium A nicht belegt."),
        second_step,
    ]);
    let cancel = new_cancel();
    // Der Gesamtausgang des Laufs ist hier nicht der Punkt (das zweite W-1
    // legt wieder ein Prüf-Item an, das Skript ist danach erschöpft) —
    // beobachtet wird nur, was der zweite Anlauf von W-1 sieht.
    let _ = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {});

    assert_eq!(
        *previous_failures_count.lock().unwrap(),
        Some(1),
        "genau eine vorherige Fehlerursache beim zweiten Anlauf von W-1"
    );
    assert!(
        *mentions_verification.lock().unwrap(),
        "das Arbeitspaket des zweiten Anlaufs muss die abgelehnte Verifikation nennen"
    );
    assert_eq!(
        *attempt_count_at_second_claim.lock().unwrap(),
        Some(1),
        "die Ablehnung hat attempt_count genau einmal erhöht — der zweite Anlauf \
         fand nur statt, weil W-1 danach wieder 'pending' wurde"
    );

    let state = store.snapshot();
    match &state.attempts["A-1"].verification {
        Some(agentkit_work::AttemptVerification::Rejected { by, reason }) => {
            assert_eq!(
                by, "worker-1",
                "'by' ist die agent_id des Prüf-Agenten, nie ein Argument"
            );
            assert_eq!(reason, "Kriterium A nicht belegt.");
        }
        other => panic!("erwarte Rejected, war {other:?}"),
    }
    assert!(
        state.attempts.contains_key("A-3"),
        "ein zweiter Versuch von W-1 fand statt: {:?}",
        state.attempts.keys().collect::<Vec<_>>()
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn ablehnung_bis_max_attempts_erschoepft_geprueftes_item_wird_failed_lauf_endet_blockiert() {
    let ws = tmp_dir("independent_agent_exhausted");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 1),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![
        succeed_with_artifact("Analyse fertig.", "analyse.md"),
        verdict(false, "reicht nicht."),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::Blocked);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
    assert_eq!(state.items["W-1"].attempt_count, 1);
    let review = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Review)
        .expect("Prüf-Item fehlt");
    assert_eq!(
        review.status,
        WorkItemStatus::Completed,
        "das Prüf-Item selbst schließt normal ab, auch wenn es ablehnt"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn pruef_item_ohne_work_verdict_gilt_als_ablehnung_statt_das_geprueftre_item_haengen_zu_lassen() {
    let ws = tmp_dir("independent_agent_no_verdict");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    // max_attempts = 1: die automatische Ablehnung erschöpft W-1 SOFORT
    // (Failed), statt es zurück auf 'pending' zu setzen — sonst würde das
    // Skript (nur zwei Einträge) beim nächsten Anlauf von W-1 leerlaufen und
    // ein WEITERER, hier nicht interessierender Fehlschlag (InvalidOutput)
    // den `attempt_count` erneut erhöhen.
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 1),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![
        succeed_with_artifact("Analyse fertig.", "analyse.md"),
        succeed_without_verdict("Sieht gut aus."),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    let state = store.snapshot();
    // Das Prüf-Item selbst schließt normal ab (es hat 'work_submit' gerufen) —
    // aber OHNE 'work_verdict' bleibt das geprüfte Item nicht für immer in
    // 'awaiting_verification' hängen: der Runner wertet das als Ablehnung.
    assert_ne!(
        state.items["W-1"].status,
        WorkItemStatus::AwaitingVerification,
        "ein Prüf-Item ohne Urteil darf das geprüfte Item nicht für immer hängen lassen"
    );
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Failed);
    assert_eq!(state.items["W-1"].attempt_count, 1);
    assert_eq!(outcome.reason, CompletionReason::Blocked);
    match &state.attempts["A-1"].verification {
        Some(agentkit_work::AttemptVerification::Rejected { by, reason }) => {
            assert_eq!(by, "worker-1");
            assert_eq!(reason, "Prüfer hat kein Urteil abgegeben");
        }
        other => panic!("erwarte eine automatische Ablehnung, war {other:?}"),
    }

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn independent_agent_promotet_aufgezeichnete_claims_nach_der_zustimmung() {
    let ws = tmp_dir("independent_agent_promote");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 3),
        })
        .unwrap();

    // Der Autor hält eine Erkenntnis fest ('work_claim'), die nach der
    // Zustimmung promotet werden soll.
    let claiming_and_artifact: Step = Box::new(move |_pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let raw = tools
            .call(
                "work_artifact",
                json!({"kind": "analysis", "filename": "analyse.md", "content": "…", "summary": "Analyse"}),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        let raw = tools
            .call(
                "work_claim",
                json!({"claims": [{"subject": "X", "predicate": "verursacht", "object": "Y"}]}),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Analyse fertig.".to_string(),
            criteria: vec![],
        });
        Ok("Analyse fertig.".to_string())
    });

    let executor = ScriptedExecutor::new(vec![claiming_and_artifact, verdict(true, "Passt.")]);
    let mut cfg = cfg(&ws);
    let gateway = Arc::new(FakeGraph::default());
    cfg.graph = Some(gateway.clone());
    let cancel = new_cancel();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg, &cancel, &mut |_| {}).unwrap();

    // Ein Fehlschlag der Promotion darf den Lauf nicht abbrechen: erst
    // erfolgreich (diese Ausführung), dann würde ein zweiter Lauf mit
    // fehlschlagendem Gateway trotzdem 'AllItemsDone' bleiben — geprüft über
    // den Adapter-Vertrag in `graph::promote_after_completion` (siehe
    // `agentkit_work/tests/recovery.rs`, dieselbe Zusicherung dort explizit
    // für `recover_pending_promotions`).
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert!(
        state.items["W-1"].claims_promoted,
        "ein Item mit Verifikation und aufgezeichneten Claims promotet sie nach dem Abschluss"
    );
    assert_eq!(gateway.promoted.lock().unwrap().len(), 1);

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn scheiternde_promotion_bricht_den_lauf_nicht_ab() {
    let ws = tmp_dir("independent_agent_promote_fails");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 3),
        })
        .unwrap();

    let claiming: Step = Box::new(move |_pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let raw = tools
            .call(
                "work_claim",
                json!({"claims": [{"subject": "X", "predicate": "verursacht", "object": "Y"}]}),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "fertig".to_string(),
            criteria: vec![],
        });
        Ok("fertig".to_string())
    });

    // `verdict()` prüft nur, dass `work_verdict` keinen "ERROR"-Präfix
    // liefert — die Promotionswarnung steckt aber in GENAU diesem
    // Rückgabetext des Tools (siehe `tools::register_work_tools`s
    // `work_verdict`), nicht in einem `WorkProgress::Note` (das sieht nur der
    // Runner selbst, nicht ein Tool-Aufruf, den der Test manuell über die
    // Registry auslöst). Deshalb hier ein eigener Schritt, der den Rohtext
    // festhält.
    let verdict_raw: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let raw_handle = verdict_raw.clone();
    let verdict_step: Step = Box::new(move |_pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let raw = tools
            .call(
                "work_verdict",
                json!({"approved": true, "reason": "Passt."}),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        *raw_handle.lock().unwrap() = raw;
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Urteil erfasst.".to_string(),
            criteria: vec![],
        });
        Ok("Urteil erfasst.".to_string())
    });

    let executor = ScriptedExecutor::new(vec![claiming, verdict_step]);
    let mut cfg = cfg(&ws);
    let gateway = Arc::new(FakeGraph {
        fail: true,
        ..Default::default()
    });
    cfg.graph = Some(gateway);
    let cancel = new_cancel();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg, &cancel, &mut |_| {}).unwrap();

    assert_eq!(
        outcome.reason,
        CompletionReason::AllItemsDone,
        "eine scheiternde Promotion bricht den Lauf nicht ab"
    );
    let state = store.snapshot();
    assert_eq!(
        state.items["W-1"].status,
        WorkItemStatus::Completed,
        "das Item bleibt trotz gescheiterter Promotion abgeschlossen"
    );
    assert!(
        !state.items["W-1"].claims_promoted,
        "eine gescheiterte Promotion setzt das Flag nicht"
    );
    assert!(
        verdict_raw.lock().unwrap().contains("nicht promotet"),
        "eine Warnung muss im Tool-Ergebnis auftauchen: {}",
        verdict_raw.lock().unwrap()
    );

    std::fs::remove_dir_all(&ws).ok();
}

fn record_claim_and_succeed() -> Step {
    Box::new(|pkg, ctx, store, on_event| {
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let args = json!({"claims": [{"subject": "X", "predicate": "causes", "object": "Y"}]});
        let result = tools.call("work_claim", args).unwrap();
        assert!(!result.starts_with("ERROR"), "{result}");
        succeed("Recorded a claim.")(pkg, ctx, store, on_event)
    })
}

#[test]
fn only_unverified_items_with_recorded_claims_get_a_progress_note() {
    let ws = tmp_dir("unverified_claims");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    for item in [item("W-1", 1, vec![], 3), item("W-2", 2, vec!["W-1"], 3)] {
        store.submit(WorkEvent::WorkItemCreated { item }).unwrap();
    }

    let executor = ScriptedExecutor::new(vec![record_claim_and_succeed(), succeed("No claims.")]);
    let gateway = Arc::new(FakeGraph::default());
    let mut cfg = cfg(&ws);
    cfg.graph = Some(gateway.clone());
    let cancel = new_cancel();
    let mut notes = Vec::new();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg, &cancel, &mut |ev| {
        if let WorkProgress::Note(msg) = ev {
            notes.push(msg);
        }
    })
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("W-1"));
    assert!(notes[0].contains("without verification"));
    assert!(notes[0].contains("working graph"));
    assert!(gateway.promoted.lock().unwrap().is_empty());
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn resume_does_not_promote_claims_after_a_denied_model_command() {
    let ws = tmp_dir("denied_claims");
    let gateway = Arc::new(FakeGraph::default());
    let mut cfg = cfg(&ws);
    cfg.graph = Some(gateway.clone());
    {
        let store = Arc::new(WorkStore::open(&ws).unwrap());
        setup(&store, WorkBudget::default());
        let policy = agentkit_work::VerificationPolicy::AutomatedTests {
            command: "cargo --version".into(),
        };
        store
            .submit(WorkEvent::WorkItemAddedByAgent {
                item: item_with_policy("W-1", 1, vec![], 3, policy),
                attempt: "A-0".into(),
            })
            .unwrap();
        // ScriptedExecutor uses the default denial for model commands.
        let executor = ScriptedExecutor::new(vec![record_claim_and_succeed()]);
        let cancel = new_cancel();
        let outcome =
            run_to_completion(&store, "R-1", &executor, &cfg, &cancel, &mut |_| {}).unwrap();
        assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
        let state = store.snapshot();
        assert_eq!(state.attempts["A-1"].verification, None);
        assert!(!state.attempts["A-1"].claim_ids.is_empty());
    }

    let store = WorkStore::open(&ws).unwrap();
    recovery::recover_all(&store, now_ms()).unwrap();
    let warnings = recovery::recover_pending_promotions(&store, cfg.graph.as_ref(), now_ms());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(gateway.promoted.lock().unwrap().is_empty());
    assert!(!store.snapshot().items["W-1"].claims_promoted);
    drop(store);
    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn item_mit_verification_policy_none_promotet_nichts() {
    let ws = tmp_dir("none_policy_no_promotion");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let claiming: Step = Box::new(move |_pkg, ctx, store, on_event| {
        on_event(&step_event(1));
        let mut tools = ToolRegistry::new();
        register_work_tools(&mut tools, store.clone(), ctx.clone());
        let raw = tools
            .call(
                "work_claim",
                json!({"claims": [{"subject": "X", "predicate": "verursacht", "object": "Y"}]}),
            )
            .unwrap();
        assert!(!raw.starts_with("ERROR"), "{raw}");
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "fertig".to_string(),
            criteria: vec![],
        });
        Ok("fertig".to_string())
    });

    let executor = ScriptedExecutor::new(vec![claiming]);
    let mut cfg = cfg(&ws);
    let gateway = Arc::new(FakeGraph::default());
    cfg.graph = Some(gateway.clone());
    let cancel = new_cancel();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg, &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let state = store.snapshot();
    assert!(!state.items["W-1"].claims_promoted);
    assert!(
        gateway.promoted.lock().unwrap().is_empty(),
        "VerificationPolicy::None darf niemals promoten"
    );

    std::fs::remove_dir_all(&ws).ok();
}

#[test]
fn pruef_item_erzeugt_kein_weiteres_pruef_item_kein_regress() {
    let ws = tmp_dir("independent_agent_no_regress");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item_for_review("W-1", 1, 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![
        succeed_with_artifact("Analyse fertig.", "analyse.md"),
        verdict(true, "Passt."),
    ]);
    let cancel = new_cancel();
    let _ = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {});

    let state = store.snapshot();
    let review_items = state
        .items
        .values()
        .filter(|it| it.kind == WorkItemKind::Review)
        .count();
    assert_eq!(
        review_items, 1,
        "das Prüf-Item selbst hat 'verification_policy: None' — es erzeugt kein zweites"
    );

    std::fs::remove_dir_all(&ws).ok();
}

// -------------------------------------------------- Phase 7: Git-Isolation
//
// Echte Git-Repos in Temp-Verzeichnissen (`git_repo`-Helfer oben): offline
// und deterministisch, kein Netz nötig. Jeder Test räumt sein eigenes
// Verzeichnis auf und committet/wechselt NIE im echten Repo dieses Projekts.

/// Schreibt `filename` in den Workspace des Versuchs und schließt danach
/// erfolgreich mit `work_submit` ab.
fn succeed_writing_file(
    filename: &'static str,
    content: &'static str,
    summary: &'static str,
) -> Step {
    Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        std::fs::write(std::path::Path::new(&pkg.workspace).join(filename), content).unwrap();
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: summary.to_string(),
            criteria: vec![],
        });
        Ok(summary.to_string())
    })
}

/// Schreibt eine Datei, meldet dem Runner dann aber einen Modellfehler (kein
/// `work_submit`) — für den Rollback-Nachweis nach einem Fehlschlag.
fn fail_after_writing_file(
    filename: &'static str,
    content: &'static str,
    msg: &'static str,
) -> Step {
    Box::new(move |pkg, _ctx, _store, on_event| {
        on_event(&step_event(1));
        std::fs::write(std::path::Path::new(&pkg.workspace).join(filename), content).unwrap();
        Err(msg.to_string())
    })
}

/// Prüft, dass `filename` NICHT (mehr) existiert, bevor erfolgreich
/// abgeschlossen wird — der Nachweis, dass ein vorheriger Fehlschlag seine
/// Änderungen wirklich verworfen hat.
fn succeed_if_file_absent(filename: &'static str, summary: &'static str) -> Step {
    Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        assert!(
            !std::path::Path::new(&pkg.workspace).join(filename).exists(),
            "Datei '{filename}' hätte nach dem Fehlschlag verworfen sein müssen"
        );
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: summary.to_string(),
            criteria: vec![],
        });
        Ok(summary.to_string())
    })
}

#[test]
fn ohne_git_isolation_bleibt_das_repo_unangetastet() {
    let (dir, base) = git_repo("aus_unangetastet");
    let ws = dir.to_string_lossy().to_string();
    let store = Arc::new(WorkStore::in_memory());
    // Bewusst das NORMALE `setup` (git_isolation: false, Default) —
    // Regressionsschutz: ein Lauf ohne die Option verhält sich exakt wie vor
    // Phase 7.
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed_writing_file(
        "unversioniert.txt",
        "x",
        "fertig",
    )]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    assert_eq!(agentkit_work::git::current_branch(&ws).unwrap(), "main");
    // Die Datei wurde geschrieben, aber NIE gestagt/committet — der
    // Arbeitsbaum bleibt deshalb "unsauber" (uncommittete Änderung), genau
    // wie ohne jede Git-Anbindung.
    assert!(!agentkit_work::git::is_clean(&ws).unwrap());
    assert!(dir.join("unversioniert.txt").exists());
    let state = store.snapshot();
    assert!(
        state
            .artifacts
            .values()
            .all(|a| a.kind != agentkit_work::ArtifactKind::GitCommit),
        "ohne --git-isolation entsteht nie ein GitCommit-Artefakt"
    );
    let _ = base;
    std::fs::remove_dir_all(&dir).ok();
}

/// Der Kern der Worktree-Isolation: während der Versuch läuft, steht der
/// Arbeitsbaum des Bedieners unverändert auf seinem Branch, und der Agent
/// schreibt in ein eigenes Verzeichnis. Nach dem Abschluss ist der Worktree
/// wieder weg — der Branch bleibt für die Integration.
#[test]
fn versuch_arbeitet_im_eigenen_worktree_und_laesst_den_arbeitsbaum_des_bedieners_in_ruhe() {
    let (dir, base) = git_repo("worktree_isolation");
    let ws = dir.to_string_lossy().to_string();
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let seen_workspace: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let seen = seen_workspace.clone();
    let main_dir = dir.clone();
    let step: Step = Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        std::fs::write(
            std::path::Path::new(&pkg.workspace).join("feature.txt"),
            "neu",
        )
        .unwrap();
        // Mitten im Versuch: der Hauptbaum weiß von nichts.
        assert!(!main_dir.join("feature.txt").exists());
        assert_eq!(
            agentkit_work::git::current_branch(&main_dir.to_string_lossy()).unwrap(),
            "main"
        );
        assert_eq!(
            agentkit_work::git::current_branch(&pkg.workspace).unwrap(),
            "work/demo/W-1"
        );
        *seen.lock().unwrap() = Some(pkg.workspace.clone());
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "W-1 fertig.".to_string(),
            criteria: vec![],
        });
        Ok("W-1 fertig.".to_string())
    });

    let executor = ScriptedExecutor::new(vec![step]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let worktree = seen_workspace
        .lock()
        .unwrap()
        .clone()
        .expect("Versuch lief");
    assert_ne!(
        std::path::Path::new(&worktree).canonicalize().ok(),
        dir.canonicalize().ok(),
        "der Agent darf nicht im Arbeitsbaum des Bedieners arbeiten"
    );
    assert!(
        !std::path::Path::new(&worktree).exists(),
        "der Worktree eines abgeschlossenen Items wird entfernt"
    );
    // Die Integration hat den Item-Branch in den Ausgangsbranch gemergt.
    assert_eq!(
        std::fs::read_to_string(dir.join("feature.txt")).unwrap(),
        "neu"
    );
    assert_eq!(agentkit_work::git::current_branch(&ws).unwrap(), "main");
    std::fs::remove_dir_all(&dir).ok();
}

/// Der Grund, aus dem Worktrees lange zurückgestellt waren: die Artefakte der
/// Vorgänger liegen AUSSERHALB des Worktrees, und `read_file` ist auf den
/// Workspace eingehegt. Der Nachfolger bekommt deshalb das Artefaktverzeichnis
/// als Lese-Wurzel und den Pfad absolut — geprüft mit dem echten `read_file`
/// der Coding-Tools, nicht nur am String.
#[test]
fn nachfolger_im_worktree_liest_das_artefakt_des_vorgaengers_mit_read_file() {
    let (dir, base) = git_repo("worktree_artefakt");
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec!["W-1"], 3),
        })
        .unwrap();

    let read_back: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let captured = read_back.clone();
    let read_step: Step = Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        let (_, path, _) = &pkg.predecessor_artifacts[0];
        let coding = agentkit::CodingTools::with_approve(
            &pkg.workspace,
            true,
            Arc::new(|_: &str| false),
            10,
        )
        .with_read_roots(pkg.read_roots.clone());
        let mut tools = ToolRegistry::new();
        coding.register(&mut tools, Some(&["read_file"]));
        let raw = tools.call("read_file", json!({ "path": path })).unwrap();
        *captured.lock().unwrap() = Some(raw);
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "W-2 fertig.".to_string(),
            criteria: vec![],
        });
        Ok("W-2 fertig.".to_string())
    });

    let executor = ScriptedExecutor::new(vec![
        succeed_with_artifact("W-1 fertig.", "befund.md"),
        read_step,
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let raw = read_back.lock().unwrap().clone().expect("W-2 lief");
    assert!(
        raw.contains("Ergebnis der Analyse."),
        "read_file muss das Artefakt aus dem Worktree heraus erreichen: {raw}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn erfolgreiches_item_committet_auf_eigenem_branch_und_erzeugt_git_commit_artefakt() {
    let (dir, base) = git_repo("erfolg_commit");
    let ws = dir.to_string_lossy().to_string();
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed_writing_file(
        "feature.txt",
        "neu",
        "W-1 fertig.",
    )]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    let commit_artifact = state
        .artifacts
        .values()
        .find(|a| a.work_item_id == "W-1" && a.kind == agentkit_work::ArtifactKind::GitCommit)
        .expect("W-1 hat ein GitCommit-Artefakt");
    assert!(commit_artifact.commit_id.is_some());
    assert_eq!(commit_artifact.rel_path, "work/demo/W-1");

    // Das automatische Integrations-Item ist entstanden und hat den Branch
    // in den Ausgangsbranch gemergt.
    let integration = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Integration)
        .expect("Integrations-Item wurde angelegt");
    assert_eq!(integration.status, WorkItemStatus::Completed);

    // Nach dem Lauf steht das Repo wieder auf dem Ausgangsbranch, und die
    // gemergte Datei ist tatsächlich da.
    assert_eq!(agentkit_work::git::current_branch(&ws).unwrap(), "main");
    assert!(dir.join("feature.txt").exists());
    assert!(agentkit_work::git::is_clean(&ws).unwrap());

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn item_ohne_aenderung_erzeugt_keinen_commit_und_keinen_fehler() {
    let (dir, base) = git_repo("ohne_aenderung");
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed("W-1 fertig, nichts geändert.")]);
    let cancel = new_cancel();
    let mut notes = Vec::new();
    let outcome = run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |ev| {
        if let WorkProgress::Note(msg) = ev {
            notes.push(msg);
        }
    })
    .unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert!(
        state
            .artifacts
            .values()
            .all(|a| a.kind != agentkit_work::ArtifactKind::GitCommit),
        "ein Versuch ohne Änderung darf kein GitCommit-Artefakt erzeugen"
    );
    assert!(
        notes.iter().any(|n| n.contains("keine Änderungen")),
        "{notes:?}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn gescheiterter_versuch_verwirft_seine_aenderungen_und_der_naechste_versuch_startet_sauber() {
    let (dir, base) = git_repo("rollback");
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 2),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![
        fail_after_writing_file("verworfen.txt", "wird verworfen", "boom"),
        succeed_if_file_absent("verworfen.txt", "zweiter Versuch, sauber"),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let state = store.snapshot();
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(
        state.items["W-1"].attempt_count, 1,
        "genau ein Fehlversuch zählte"
    );
    assert!(
        !dir.join("verworfen.txt").exists(),
        "die verworfene Datei darf am Ende nicht mehr existieren"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn unsauberer_arbeitsbaum_vor_dem_start_wird_mit_deutlicher_meldung_abgelehnt() {
    let (dir, base) = git_repo("unsauber");
    // Fremde uncommittete Änderung, BEVOR der Lauf überhaupt beginnt.
    std::fs::write(dir.join("fremd.txt"), "nicht von agentkit-work").unwrap();
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![succeed("dürfte nie laufen")]);
    let cancel = new_cancel();
    let result = run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {});

    let err = match result {
        Err(e) => e,
        Ok(_) => panic!("ein unsauberer Arbeitsbaum muss den Lauf hart ablehnen"),
    };
    assert!(
        err.to_string().contains("nicht sauber"),
        "erwarte eine deutliche Meldung, war: {err}"
    );
    assert_eq!(
        executor.calls(),
        0,
        "der Executor darf nie aufgerufen werden"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn zwei_items_mit_verschiedenen_dateien_werden_von_der_integration_beide_gemerged() {
    let (dir, base) = git_repo("merge_zwei_dateien");
    let ws = dir.to_string_lossy().to_string();
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec![], 3),
        })
        .unwrap();

    let executor = ScriptedExecutor::new(vec![
        succeed_writing_file("a.txt", "a", "W-1 fertig."),
        succeed_writing_file("b.txt", "b", "W-2 fertig."),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert!(dir.join("a.txt").exists());
    assert!(dir.join("b.txt").exists());
    assert_eq!(agentkit_work::git::current_branch(&ws).unwrap(), "main");
    assert!(agentkit_work::git::is_clean(&ws).unwrap());

    let state = store.snapshot();
    let integration = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Integration)
        .expect("Integrations-Item wurde angelegt");
    assert_eq!(integration.status, WorkItemStatus::Completed);

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn zwei_items_mit_konflikt_lassen_die_integration_scheitern_und_den_lauf_blockiert() {
    let (dir, base) = git_repo("merge_konflikt");
    let ws = dir.to_string_lossy().to_string();
    let store = Arc::new(WorkStore::in_memory());
    setup_git(&store, WorkBudget::default(), &base);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec![], 3),
        })
        .unwrap();

    // Beide Items ändern DIESELBE Datei/Zeile — divergent von derselben
    // Ausgangsrevision, das erzeugt beim zweiten Merge zwangsläufig einen
    // Konflikt.
    let executor = ScriptedExecutor::new(vec![
        succeed_writing_file("readme.txt", "geändert von W-1\n", "W-1 fertig."),
        succeed_writing_file("readme.txt", "geändert von W-2\n", "W-2 fertig."),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&dir), &cancel, &mut |_| {}).unwrap();

    assert_eq!(outcome.reason, CompletionReason::Blocked);

    let state = store.snapshot();
    // Beide Work Items selbst sind erfolgreich (ihr jeweiliger Commit auf
    // ihrem eigenen Branch ist geglückt) — nur die INTEGRATION scheitert.
    assert_eq!(state.items["W-1"].status, WorkItemStatus::Completed);
    assert_eq!(state.items["W-2"].status, WorkItemStatus::Completed);
    let integration = state
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Integration)
        .expect("Integrations-Item wurde angelegt");
    assert_eq!(integration.status, WorkItemStatus::Failed);

    let integration_attempt = state
        .attempts
        .values()
        .find(|a| a.work_item_id == integration.id)
        .expect("Integrations-Item hat einen Versuch");
    let failure = integration_attempt
        .failure
        .as_ref()
        .expect("gescheiterter Merge trägt eine Fehlerursache");
    assert_eq!(failure.kind, agentkit_work::FailureKind::MergeConflict);
    assert!(
        failure.message.contains("readme.txt"),
        "erwarte die betroffene Datei in der Meldung: {}",
        failure.message
    );

    // Der Arbeitsbaum wurde nach dem abgebrochenen Merge NICHT im
    // Konfliktzustand hinterlassen.
    assert!(agentkit_work::git::is_clean(&ws).unwrap());
    assert_eq!(agentkit_work::git::current_branch(&ws).unwrap(), "main");

    std::fs::remove_dir_all(&dir).ok();
}

// -------------------------------------- Befund 2 der Handprobe: Schwarm-Budget

/// Regressionstest (Lücke des Code-Reviews): `AgentWorkPackage::
/// remaining_wall_secs` muss die verbleibende Wandzeit DES LAUFS tragen, wenn
/// `WorkBudget::max_wall_time_secs` gesetzt ist — der einzige Ort, an dem
/// `agentkit_app::work_swarm::SwarmWorkExecutor` die Laufzeitgrenze für einen
/// Schwarm-Versuch herbekommt. `run.started_at_ms` wird bewusst auf die
/// ECHTE aktuelle Zeit gesetzt (nicht `0` wie beim übrigen `run()`-Helfer):
/// `runner::run_attempt` berechnet die Restzeit über das reale `now_ms()`,
/// ein `started_at_ms` von `0` läge Jahrzehnte in der Vergangenheit und
/// würde die Restzeit fälschlich auf 0 klemmen.
#[test]
fn remaining_wall_secs_traegt_die_restlaufzeit_des_laufs_wenn_ein_budget_gesetzt_ist() {
    let ws = tmp_dir("remaining_wall_secs_mit_budget");
    let store = Arc::new(WorkStore::in_memory());
    let budget = WorkBudget {
        max_wall_time_secs: Some(3600),
        ..WorkBudget::default()
    };
    store
        .submit(WorkEvent::ProjectCreated {
            project: project(budget),
        })
        .unwrap();
    let mut started_run = run("R-1");
    started_run.started_at_ms = now_ms();
    store
        .submit(WorkEvent::RunStarted { run: started_run })
        .unwrap();
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let captured: Arc<Mutex<Option<Option<u64>>>> = Arc::new(Mutex::new(None));
    let captured_for_step = captured.clone();
    let step: Step = Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        *captured_for_step.lock().unwrap() = Some(pkg.remaining_wall_secs);
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "ok".to_string(),
            criteria: vec![],
        });
        Ok("ok".to_string())
    });
    let executor = ScriptedExecutor::new(vec![step]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    let remaining = captured
        .lock()
        .unwrap()
        .expect("der Schritt muss aufgerufen worden sein")
        .expect("remaining_wall_secs muss bei gesetztem Budget Some(..) sein");
    // Der Testlauf selbst braucht Millisekunden, keine Sekunden — die
    // Restzeit muss also nahe am vollen Budget liegen, aber es nie
    // überschreiten (`saturating_sub`, niemals negativ/zu groß).
    assert!(remaining <= 3600, "{remaining}");
    assert!(remaining >= 3595, "{remaining}");

    std::fs::remove_dir_all(&ws).ok();
}

/// Gegenstück: ohne `max_wall_time_secs` bleibt `remaining_wall_secs`
/// `None` — ein Schwarm-Versuch fällt dann auf die dokumentierte
/// Fallback-Obergrenze in `agentkit_app::work_swarm` zurück, statt eine
/// erfundene Zahl zu bekommen.
#[test]
fn remaining_wall_secs_bleibt_ohne_wall_time_budget_none() {
    let ws = tmp_dir("remaining_wall_secs_ohne_budget");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-1", 1, vec![], 3),
        })
        .unwrap();

    let captured: Arc<Mutex<Option<Option<u64>>>> = Arc::new(Mutex::new(None));
    let captured_for_step = captured.clone();
    let step: Step = Box::new(move |pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        *captured_for_step.lock().unwrap() = Some(pkg.remaining_wall_secs);
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "ok".to_string(),
            criteria: vec![],
        });
        Ok("ok".to_string())
    });
    let executor = ScriptedExecutor::new(vec![step]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);

    assert_eq!(
        captured.lock().unwrap().expect("Schritt wurde aufgerufen"),
        None
    );

    std::fs::remove_dir_all(&ws).ok();
}

/// Der zusätzliche System-Prompt des Aufrufers (`work run --system-file`)
/// erreicht JEDEN Item-Agenten.
///
/// Das ist die Voraussetzung dafür, die Work-Runtime überhaupt in einem
/// Benchmark einsetzen zu können: dessen Vorgaben („keine Testdateien ändern")
/// gelten für alle Items, und ausgerechnet sie sind scoring-relevant. Geprüft
/// wird an dem, was das Modell wirklich gesehen hat (`FakeLlm::seen_messages`),
/// nicht am Trace — der kürzt lange Prompts, und der Zusatz steht am Ende.
#[test]
fn der_system_zusatz_erreicht_die_item_agenten() {
    let ws = tmp_dir("system_extra");
    let store_dir = ws.join(".agentkit").join("work").join("demo");
    let store = Arc::new(WorkStore::open(&store_dir).unwrap());
    setup(&store, WorkBudget::default());

    let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("Nichts zu tun.")]]));
    let executor = CodingAgentExecutor {
        llm: llm.clone(),
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel: new_cancel(),
        dry_run: false,
        shell_timeout: 30,
        // Tests laufen in Wegwerf-Workspaces ohne AGENTS.md; `false` haelt sie
        // ausserdem von einer globalen Datei der Entwicklerin unabhaengig.
        project_instructions: false,
        system_extra: Some("MERKMAL-XYZ: keine Testdateien ändern.".to_string()),
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        strategy: agentkit::RunStrategy::default(),
    };

    let cancel = new_cancel();
    let _ = run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {});

    let gesehen = llm.seen_messages.lock().unwrap();
    let erster = gesehen.first().expect("das Modell wurde aufgerufen");
    let system = erster
        .iter()
        .find(|m| m["role"] == "system")
        .and_then(|m| m["content"].as_str())
        .expect("ein System-Prompt");
    assert!(
        system.contains("MERKMAL-XYZ"),
        "der Zusatz des Aufrufers fehlt im System-Prompt: {}",
        &system[system.len().saturating_sub(200)..]
    );
    // Und er ERSETZT nichts: die Work-Hinweise stehen weiterhin davor.
    assert!(
        system.contains("work_submit"),
        "die Work-Hinweise wurden verdrängt"
    );

    std::fs::remove_dir_all(&ws).ok();
}

/// Ein Versuch, der seine eigenen Akzeptanzkriterien als NICHT erfüllt meldet,
/// ist gescheitert — und bekommt dadurch einen zweiten Versuch mit frischem
/// Agenten.
///
/// Beobachtet an einem Polyglot-Task: das Prüf-Item meldete ordentlich „ein
/// Test schlägt weiterhin fehl" (2 von 3 Kriterien `met: false`), und der
/// Runner buchte trotzdem Erfolg und schloss das Item. Der Agent hatte recht,
/// die Laufzeit hat ihn überstimmt — und damit ausgerechnet den Mechanismus
/// übersprungen, der einen anderen Ansatz probieren lässt.
#[test]
fn offene_akzeptanzkriterien_lassen_den_versuch_scheitern() {
    let ws = tmp_dir("unmet");
    let store = Arc::new(WorkStore::open(ws.join(".agentkit/work/demo")).unwrap());
    // Mehr als ein Versuch je Item — sonst kann der zweite gar nicht stattfinden.
    setup(
        &store,
        WorkBudget {
            max_attempts_per_item: 3,
            ..WorkBudget::default()
        },
    );

    let teilweise: Step = Box::new(|_pkg, ctx, _store, on_event| {
        on_event(&step_event(1));
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: "Tests laufen, einer schlägt weiterhin fehl.".to_string(),
            criteria: vec![
                CriterionCheck {
                    criterion: "Testkommando ausgeführt".to_string(),
                    met: true,
                    evidence: "pytest -q".to_string(),
                },
                CriterionCheck {
                    criterion: "Alle Fehler behoben".to_string(),
                    met: false,
                    evidence: "1 failed".to_string(),
                },
            ],
        });
        Ok("fertig".to_string())
    });

    let executor = ScriptedExecutor::new(vec![
        planning_step(&[("W-2", "Umsetzen")]),
        teilweise,
        succeed("Zweiter Versuch: alle Tests grün."),
    ]);
    let cancel = new_cancel();
    let outcome =
        run_to_completion(&store, "R-1", &executor, &cfg(&ws), &cancel, &mut |_| {}).unwrap();

    let state = store.snapshot();
    // Der erste Versuch ist gescheitert — mit den offenen Kriterien als
    // Ursache, damit der nächste sie im Arbeitspaket vorfindet.
    let gescheitert: Vec<&str> = state
        .attempts
        .values()
        .filter_map(|a| a.failure.as_ref())
        .map(|f| f.message.as_str())
        .collect();
    assert_eq!(
        gescheitert.len(),
        1,
        "genau ein Fehlversuch: {gescheitert:?}"
    );
    assert!(
        gescheitert[0].contains("Alle Fehler behoben") && gescheitert[0].contains("1 failed"),
        "die offene Bedingung samt Beleg fehlt: {}",
        gescheitert[0]
    );
    // Und der ZWEITE Versuch hat es geschafft — genau der Mechanismus, den ein
    // fälschlich als Erfolg gebuchter Versuch übersprungen hätte.
    let item = state.items.values().find(|i| i.id != "W-1").unwrap();
    assert_eq!(item.status, WorkItemStatus::Completed);
    assert_eq!(
        state.attempts.len(),
        3,
        "Planung + Fehlversuch + gelungener Versuch"
    );
    let _ = outcome;

    std::fs::remove_dir_all(&ws).ok();
}

/// Runs `size` items with one worker and 20 lease renewals per attempt. Each
/// attempt calls `check` with its number and the live store before it ends.
fn run_with_heartbeats(
    dir: &std::path::Path,
    size: usize,
    check: impl Fn(usize, &WorkStore) + Send + Sync + 'static,
) -> Arc<WorkStore> {
    let store = Arc::new(WorkStore::open(dir).unwrap());
    setup(&store, WorkBudget::default());
    for i in 1..=size {
        store
            .submit(WorkEvent::WorkItemCreated {
                item: item(&format!("W-{i}"), i as u64, vec![], 3),
            })
            .unwrap();
    }
    let check = Arc::new(check);
    let steps = (1..=size)
        .map(|n| -> Step {
            let (check, live) = (check.clone(), store.clone());
            Box::new(move |_, ctx, _, on_event| {
                for step in 1..=20 {
                    on_event(&step_event(step));
                }
                check(n, &live);
                *ctx.submission.lock().unwrap() = Some(WorkSubmission {
                    summary: "Done".into(),
                    criteria: vec![],
                });
                Ok("Done".into())
            })
        })
        .collect();
    let mut config = cfg(dir);
    config.heartbeat_secs = 0;
    let outcome = run_to_completion(
        &store,
        "R-1",
        &ScriptedExecutor::new(steps),
        &config,
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(outcome.completed.len(), size);
    store
}

/// Byte length and kind (snapshot or event) of every journal line.
fn journal_line_sizes(dir: &std::path::Path) -> Vec<(u64, bool)> {
    std::fs::read_to_string(dir.join(agentkit_work::JOURNAL_FILE))
        .unwrap()
        .split_inclusive('\n')
        .map(|line| (line.len() as u64, line.contains(r#""snapshot":"#)))
        .collect()
}

#[test]
fn the_journal_grows_linearly_with_the_number_of_attempts() {
    for size in [50, 200] {
        let dir = tmp_dir(&format!("linear_journal_{size}"));
        let store = run_with_heartbeats(&dir, size, |_, _| {});
        let live = store.snapshot();
        drop(store);
        let lines = journal_line_sizes(&dir);
        let sum = |snapshot| -> u64 {
            let same_kind = lines.iter().filter(|(_, is)| *is == snapshot);
            same_kind.map(|(bytes, _)| bytes).sum()
        };
        let (events, snapshots) = (sum(false), sum(true));
        let largest = lines.iter().filter(|(_, is)| *is).map(|(b, _)| *b).max();
        // Each snapshot is paid for by its own size in later events, except
        // the last one between attempts and the one that ends the run.
        assert!(
            snapshots <= events + 2 * largest.unwrap(),
            "{size} items: {snapshots} snapshot bytes for {events} event bytes"
        );
        assert!(
            lines.last().unwrap().1,
            "the run still ends with a checkpoint"
        );
        assert!(
            lines.iter().filter(|(_, is)| *is).count() > 1,
            "a run of this size still writes checkpoints in between"
        );
        assert_eq!(WorkStore::open_read_only(&dir).unwrap(), *live);
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[test]
fn a_crash_between_two_checkpoints_loses_nothing() {
    const SIZE: usize = 60;
    const CRASH_IN: usize = 47;
    let dir = tmp_dir("crash_between_checkpoints");
    let crashed = tmp_dir("crash_between_checkpoints_copy");
    std::fs::create_dir_all(&crashed).unwrap();
    let (source, copy) = (dir.clone(), crashed.clone());
    let store = run_with_heartbeats(&dir, SIZE, move |n, live| {
        // What a process killed right now would leave on disk.
        assert_eq!(
            WorkStore::open_read_only(&source).unwrap(),
            *live.snapshot(),
            "attempt {n}"
        );
        if n == CRASH_IN {
            let name = agentkit_work::JOURNAL_FILE;
            std::fs::copy(source.join(name), copy.join(name)).unwrap();
        }
    });
    drop(store);

    let lines = journal_line_sizes(&crashed);
    let since_checkpoint = lines.iter().rev().take_while(|(_, is)| !is).count();
    assert!(
        since_checkpoint > 30 && since_checkpoint < lines.len(),
        "the crash must lie more than one attempt after a checkpoint: {since_checkpoint}"
    );

    // The restart gives back the open item and runs only what is left.
    let store = Arc::new(WorkStore::open(&crashed).unwrap());
    assert_eq!(store.events_replayed_on_open(), since_checkpoint as u64);
    agentkit_work::recovery::recover_all(&store, 1).unwrap();
    let left = SIZE - CRASH_IN + 1;
    let executor = ScriptedExecutor::new((0..left).map(|_| succeed("Done")).collect());
    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&crashed),
        &new_cancel(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    assert_eq!(outcome.completed.len(), left);
    drop(store);
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&crashed).ok();
}

/// The price of fewer checkpoints: how much a restart replays when the
/// process dies at the worst moment, right before a checkpoint.
#[test]
#[ignore = "manual release benchmark, see README"]
fn replay_after_the_worst_interruption() {
    println!("items | checkpoints | journal bytes | events to replay | read-only ms");
    for size in [100, 500] {
        for _ in 0..3 {
            let dir = tmp_dir("worst_interruption");
            drop(run_with_heartbeats(&dir, size, |_, _| {}));
            let lines = journal_line_sizes(&dir);
            // (events since the last checkpoint, bytes before this line)
            let (mut worst, mut events, mut offset) = ((0, 0), 0, 0);
            for (bytes, is_snapshot) in &lines {
                events = if *is_snapshot { 0 } else { events + 1 };
                offset += bytes;
                worst = worst.max((events, offset));
            }
            let path = dir.join(agentkit_work::JOURNAL_FILE);
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_len(worst.1).unwrap();
            drop(file);
            let start = std::time::Instant::now();
            WorkStore::open_read_only(&dir).unwrap();
            let read_ms = start.elapsed().as_secs_f64() * 1e3;
            println!(
                "{size} | {} | {offset} | {} | {read_ms:.2}",
                lines.iter().filter(|(_, is)| *is).count(),
                worst.0
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }
}

#[test]
#[ignore = "manual release benchmark, see README"]
fn runner_checkpoint_growth() {
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::time::Instant;

    // Match the 20 heartbeats per attempt used to size the rewrite threshold.
    fn attempt() -> Step {
        Box::new(|_, ctx, _, on_event| {
            for step in 1..=20 {
                on_event(&step_event(step));
            }
            *ctx.submission.lock().unwrap() = Some(WorkSubmission {
                summary: "Done".into(),
                criteria: vec![],
            });
            Ok("Done".into())
        })
    }

    fn snapshot_totals(path: &std::path::Path) -> (usize, usize) {
        let mut reader = BufReader::new(fs::File::open(path).unwrap());
        let mut line = String::new();
        let mut count = 0;
        let mut bytes = 0;
        while reader.read_line(&mut line).unwrap() > 0 {
            if line.contains(r#""snapshot":"#) {
                count += 1;
                bytes += line.len();
            }
            line.clear();
        }
        (count, bytes)
    }

    println!("items | snapshots | snapshot bytes | journal bytes | read-only ms | open ms | bytes after open");
    for size in [100, 500] {
        // A writable open can compact the file, so each sample needs a fresh run.
        for _ in 0..3 {
            let dir = tmp_dir("checkpoint_growth");
            let store = Arc::new(WorkStore::open(&dir).unwrap());
            setup(&store, WorkBudget::default());
            for i in 1..=size {
                store
                    .submit(WorkEvent::WorkItemCreated {
                        item: item(&format!("W-{i}"), i as u64, vec![], 3),
                    })
                    .unwrap();
            }
            let executor = ScriptedExecutor::new((0..size).map(|_| attempt()).collect());
            let mut config = cfg(&dir);
            config.heartbeat_secs = 0;
            let outcome = run_to_completion(
                &store,
                "R-1",
                &executor,
                &config,
                &new_cancel(),
                &mut |_| {},
            )
            .unwrap();
            assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
            assert_eq!(outcome.completed.len(), size);
            let expected = store.snapshot();
            assert_eq!(expected.attempts.len(), size);
            drop(store);

            let path = dir.join(agentkit_work::JOURNAL_FILE);
            let bytes = fs::metadata(&path).unwrap().len();
            let (snapshots, snapshot_bytes) = snapshot_totals(&path);

            let start = Instant::now();
            let read_only = WorkStore::open_read_only(&dir).unwrap();
            let read_ms = start.elapsed().as_secs_f64() * 1e3;
            assert_eq!(&read_only, expected.as_ref());

            let start = Instant::now();
            let reopened = WorkStore::open(&dir).unwrap();
            let open_ms = start.elapsed().as_secs_f64() * 1e3;
            assert_eq!(reopened.snapshot(), expected);
            let after = fs::metadata(&path).unwrap().len();
            println!(
                "{size} | {snapshots} | {snapshot_bytes} | {bytes} | {read_ms:.2} | {open_ms:.2} | {after}"
            );
            drop(reopened);
            fs::remove_dir_all(dir).unwrap();
        }
    }
}

/// Status and title of every item but the planning item, in order of creation.
fn planned(store: &WorkStore) -> Vec<(String, WorkItemStatus)> {
    let state = store.snapshot();
    let mut items: Vec<_> = state
        .items
        .values()
        .filter(|it| it.kind != WorkItemKind::Planning)
        .collect();
    items.sort_by_key(|it| it.seq);
    items
        .into_iter()
        .map(|it| (it.title.clone(), it.status))
        .collect()
}

#[test]
fn a_planning_retry_replaces_the_items_of_the_failed_attempt() {
    let ws = tmp_dir("plan_retry");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, WorkBudget::default());
    ensure_plan_item(&store, "R-1").unwrap();
    // An item the operator added is not part of the plan.
    store
        .submit(WorkEvent::WorkItemCreated {
            item: item("W-2", 2, vec![], 3),
        })
        .unwrap();
    let executor = ScriptedExecutor::new(vec![
        plan_with_items(&["a", "b"], fail_model("boom")),
        plan_with_items(&["a", "b"], succeed("planned")),
        succeed("done"),
        succeed("done"),
        succeed("done"),
    ]);

    let mut notes = Vec::new();
    let outcome = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |p| {
            if let WorkProgress::Note(text) = p {
                notes.push(text);
            }
        },
    )
    .unwrap();

    assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
    let done = WorkItemStatus::Completed;
    let gone = WorkItemStatus::Canceled;
    assert_eq!(
        planned(&store),
        [
            ("Item W-2".to_string(), done),
            ("a".to_string(), gone),
            ("b".to_string(), gone),
            ("a".to_string(), done),
            ("b".to_string(), done),
        ]
    );
    assert_eq!(executor.calls(), 5);
    assert!(
        notes.iter().any(|n| n.contains("canceled W-3, W-4")),
        "{notes:?}"
    );
    std::fs::remove_dir_all(&ws).ok();
}

/// Items of a plan that nobody finished never run: neither before the next
/// attempt, whatever their priority, nor after the last one.
#[test]
fn items_of_an_unfinished_plan_do_not_run() {
    for attempts in [1, 2] {
        let ws = tmp_dir("plan_unfinished");
        let store = Arc::new(WorkStore::in_memory());
        setup(&store, WorkBudget::default());
        let plan = WorkItem {
            kind: WorkItemKind::Planning,
            priority: 0,
            ..item("W-1", 1, vec![], attempts)
        };
        store
            .submit(WorkEvent::WorkItemCreated { item: plan })
            .unwrap();
        let executor = ScriptedExecutor::new(vec![
            plan_with_items(&["a"], fail_model("boom")),
            plan_with_items(&["b"], succeed("planned")),
            succeed("done"),
        ]);
        let outcome = run_to_completion(
            &store,
            "R-1",
            &executor,
            &cfg(&ws),
            &new_cancel(),
            &mut |_| {},
        )
        .unwrap();
        if attempts == 1 {
            assert_eq!(outcome.reason, CompletionReason::Blocked);
            assert_eq!(executor.calls(), 1);
        } else {
            assert_eq!(outcome.reason, CompletionReason::AllItemsDone);
            let expected = [
                ("a".to_string(), WorkItemStatus::Canceled),
                ("b".to_string(), WorkItemStatus::Completed),
            ];
            assert_eq!(planned(&store), expected);
        }
        std::fs::remove_dir_all(&ws).ok();
    }
}

#[test]
fn an_interrupted_plan_is_replaced_after_a_restart() {
    let ws = tmp_dir("plan_interrupted");
    let journal = tmp_dir("plan_interrupted_journal");
    {
        let store = Arc::new(WorkStore::open(&journal).unwrap());
        setup(&store, WorkBudget::default());
        ensure_plan_item(&store, "R-1").unwrap();
        let stopped =
            ScriptedExecutor::new(vec![plan_with_items(&["a"], sentinel("(abgebrochen)"))]);
        let outcome = run_to_completion(
            &store,
            "R-1",
            &stopped,
            &cfg(&ws),
            &new_cancel(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(outcome.reason, CompletionReason::Canceled);
        assert_eq!(
            planned(&store),
            [("a".to_string(), WorkItemStatus::Pending)]
        );
        // The origin of the items must survive a checkpoint, too.
        store.checkpoint().unwrap();
    }

    let store = Arc::new(WorkStore::open(&journal).unwrap());
    let executor = ScriptedExecutor::new(vec![
        plan_with_items(&["a"], succeed("planned")),
        succeed("done"),
    ]);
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
    let expected = [
        ("a".to_string(), WorkItemStatus::Canceled),
        ("a".to_string(), WorkItemStatus::Completed),
    ];
    assert_eq!(planned(&store), expected);
    drop(store);
    let reopened = WorkStore::open(&journal).unwrap();
    assert_eq!(planned(&reopened), expected, "the journal replays");
    std::fs::remove_dir_all(&ws).ok();
    drop(reopened);
    std::fs::remove_dir_all(&journal).ok();
}
