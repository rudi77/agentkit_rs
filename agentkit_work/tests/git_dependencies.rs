//! Git-Isolation mit Abhängigkeiten als Spezifikation (Issue #79): der Branch
//! eines abhängigen Items startet auf dem Stand seiner Vorgänger, ein Konflikt
//! zwischen den Vorgängern scheitert früh und sauber, der Rollback behält die
//! Vorgänger, und die Integration am Ende mergt nichts doppelt. Dazu die zwei
//! Ablehnungen, die Datenverlust verhindern: uncommittete Änderungen neben dem
//! Workspace und ein losgelöster HEAD. Alle Tests arbeiten auf echten,
//! temporären Git-Repositories.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, AgentEvent, ExitCode, Llm};
use agentkit_work::{
    dispatch_with_io, run_to_completion, AgentExecutor, AgentWorkPackage, CompletionReason,
    ExecutorKind, FailureKind, LlmBuilder, ProjectStatus, RunStatus, RunnerConfig,
    VerificationPolicy, WorkBudget, WorkCliDeps, WorkEvent, WorkItem, WorkItemKind, WorkItemStatus,
    WorkProgress, WorkProject, WorkRun, WorkStore, WorkSubmission, WorkToolCtx,
};

// ------------------------------------------------------------------ Helfer

fn tmp_dir(name: &str) -> PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_gitdeps_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Frisches Repo mit einem Commit auf `main`; gibt Verzeichnis und Commit zurück.
fn git_repo(name: &str) -> (PathBuf, String) {
    let dir = tmp_dir(name);
    let base = agentkit_work::git::init_repo_with_commit(&dir.to_string_lossy());
    (dir, base)
}

fn setup(store: &WorkStore, base_revision: &str) {
    store
        .submit(WorkEvent::ProjectCreated {
            project: WorkProject {
                id: "demo".into(),
                title: "Demo".into(),
                objective: "Teste die Git-Isolation.".into(),
                workspace: ".".into(),
                status: ProjectStatus::Active,
                created_at_ms: 0,
                budget: WorkBudget::default(),
                git_isolation: true,
            },
        })
        .unwrap();
    store
        .submit(WorkEvent::RunStarted {
            run: WorkRun {
                id: "R-1".into(),
                project_id: "demo".into(),
                status: RunStatus::Running,
                started_at_ms: 0,
                completed_at_ms: None,
                base_revision: Some(base_revision.to_string()),
                base_branch: Some("main".into()),
                completion_reason: None,
            },
        })
        .unwrap();
}

fn add_item(store: &WorkStore, id: &str, kind: WorkItemKind, deps: &[&str]) {
    let seq = agentkit_work::id_order(id);
    store
        .submit(WorkEvent::WorkItemCreated {
            item: WorkItem {
                id: id.into(),
                run_id: "R-1".into(),
                title: format!("Item {id}"),
                description: "Beschreibung".into(),
                kind,
                status: WorkItemStatus::Pending,
                priority: 5,
                seq,
                required_role: None,
                dependencies: deps.iter().map(|d| d.to_string()).collect(),
                acceptance_criteria: vec![],
                verification_policy: VerificationPolicy::None,
                verifies: None,
                claims_promoted: false,
                executor: ExecutorKind::SingleAgent,
                attempt_count: 0,
                max_attempts: 2,
                updated_at_ms: 0,
            },
        })
        .unwrap();
}

fn add(store: &WorkStore, id: &str, deps: &[&str]) {
    add_item(store, id, WorkItemKind::Implementation, deps);
}

fn cfg(workspace: &Path) -> RunnerConfig {
    RunnerConfig {
        agent_id: "worker-1".to_string(),
        lease_secs: 600,
        heartbeat_secs: 30,
        workspace: workspace.to_string_lossy().to_string(),
        graph: None,
    }
}

/// Ein Schritt bekommt den Workspace; `Ok` schließt den Versuch mit
/// `work_submit` ab, `Err` ist ein Modellfehler (gescheiterter Versuch).
type Step = Box<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

/// Test-Doppelgänger: je Item eine Folge von Schritten, einer je Versuch —
/// nach Item-ID adressiert, damit ein Test nicht von der Reihenfolge des
/// Schedulers abhängt.
struct PerItem {
    steps: Mutex<HashMap<String, VecDeque<Step>>>,
    calls: Mutex<Vec<String>>,
}

impl PerItem {
    fn new(steps: Vec<(&str, Vec<Step>)>) -> Self {
        PerItem {
            steps: Mutex::new(
                steps
                    .into_iter()
                    .map(|(id, s)| (id.to_string(), s.into()))
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl AgentExecutor for PerItem {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        _store: Arc<WorkStore>,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.calls.lock().unwrap().push(pkg.item.id.clone());
        let step = self
            .steps
            .lock()
            .unwrap()
            .get_mut(&pkg.item.id)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| panic!("kein Schritt für {}", pkg.item.id));
        step(Path::new(&pkg.workspace))?;
        *ctx.submission.lock().unwrap() = Some(WorkSubmission {
            summary: format!("{} fertig.", pkg.item.id),
            criteria: vec![],
        });
        Ok("fertig".to_string())
    }
}

fn write(file: &'static str, content: &'static str) -> Step {
    Box::new(move |ws| {
        std::fs::write(ws.join(file), content).unwrap();
        Ok(())
    })
}

/// Prüft, dass alle `present` existieren, und schreibt dann `file`.
fn expect_then_write(present: &'static [&'static str], file: &'static str) -> Step {
    Box::new(move |ws| {
        for p in present {
            assert!(ws.join(p).exists(), "'{p}' fehlt im Arbeitsbaum");
        }
        std::fs::write(ws.join(file), file).unwrap();
        Ok(())
    })
}

fn run(store: &Arc<WorkStore>, executor: &PerItem, ws: &Path) -> CompletionReason {
    run_to_completion(store, "R-1", executor, &cfg(ws), &new_cancel(), &mut |_| {})
        .unwrap()
        .reason
}

fn integration_status(store: &WorkStore) -> WorkItemStatus {
    store
        .snapshot()
        .items
        .values()
        .find(|it| it.kind == WorkItemKind::Integration)
        .expect("Integrations-Item wurde angelegt")
        .status
}

// ------------------------------------------------------------------- Kette

/// B hängt an A, C an B: B startet EXAKT auf dem Stand von A (kein eigener
/// Merge-Commit), und C sieht über B auch A.
#[test]
fn kette_nachfolger_startet_auf_dem_stand_des_vorgaengers_und_sieht_ihn_transitiv() {
    let (dir, base) = git_repo("kette");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add(&store, "W-2", &["W-1"]);
    add(&store, "W-3", &["W-2"]);

    let executor = PerItem::new(vec![
        ("W-1", vec![write("a.txt", "a")]),
        (
            "W-2",
            vec![Box::new(|ws| {
                assert!(ws.join("a.txt").exists(), "B muss den Code von A sehen");
                assert_eq!(
                    git(ws, &["rev-parse", "HEAD"]),
                    git(ws, &["rev-parse", "work/demo/W-1"]),
                    "mit genau einem Vorgänger startet der Branch auf dessen Stand"
                );
                std::fs::write(ws.join("b.txt"), "b").unwrap();
                Ok(())
            })],
        ),
        ("W-3", vec![expect_then_write(&["a.txt", "b.txt"], "c.txt")]),
    ]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);
    assert_eq!(integration_status(&store), WorkItemStatus::Completed);
    for f in ["a.txt", "b.txt", "c.txt"] {
        assert!(dir.join(f).exists(), "'{f}' fehlt nach der Integration");
    }
    assert_eq!(git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
    std::fs::remove_dir_all(&dir).ok();
}

/// Ohne Abhängigkeit bleibt alles wie bisher: der Branch startet auf
/// `base_revision` und sieht ein unabhängiges, früher fertiges Item NICHT.
#[test]
fn item_ohne_abhaengigkeit_startet_weiter_auf_base_revision() {
    let (dir, base) = git_repo("ohne_dep");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add(&store, "W-2", &[]);

    let expected = base.clone();
    let executor = PerItem::new(vec![
        ("W-1", vec![write("a.txt", "a")]),
        (
            "W-2",
            vec![Box::new(move |ws| {
                assert_eq!(git(ws, &["rev-parse", "HEAD"]), expected);
                assert!(!ws.join("a.txt").exists());
                std::fs::write(ws.join("b.txt"), "b").unwrap();
                Ok(())
            })],
        ),
    ]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);
    std::fs::remove_dir_all(&dir).ok();
}

/// Durch eine nicht isolierte Abhängigkeit (Review hat keinen Branch) wird
/// hindurchgegriffen: C hängt nur am Review, sieht aber den geprüften Code.
#[test]
fn durch_ein_review_item_hindurch_sieht_der_nachfolger_den_code() {
    let (dir, base) = git_repo("durchgriff");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add_item(&store, "W-2", WorkItemKind::Review, &["W-1"]);
    add(&store, "W-3", &["W-2"]);

    let executor = PerItem::new(vec![
        ("W-1", vec![write("a.txt", "a")]),
        ("W-2", vec![Box::new(|_| Ok(()))]),
        ("W-3", vec![expect_then_write(&["a.txt"], "c.txt")]),
    ]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);
    std::fs::remove_dir_all(&dir).ok();
}

// ----------------------------------------------------------------- Diamant

/// A → {B, C} → D: D sieht alle drei Vorgänger. Die Integration mergt danach
/// A, B, C und D der Reihe nach — B und C stecken schon in D, A in allen —
/// und das bleibt konfliktfrei, auch wenn D eine Datei von A weiter ändert.
#[test]
fn diamant_sieht_alle_vorgaenger_und_die_integration_mergt_nichts_widerspruechlich() {
    let (dir, base) = git_repo("diamant");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add(&store, "W-2", &["W-1"]);
    add(&store, "W-3", &["W-1"]);
    add(&store, "W-4", &["W-2", "W-3"]);

    let executor = PerItem::new(vec![
        (
            "W-1",
            vec![Box::new(|ws| {
                // Keep the final checkout independent of the user's core.autocrlf setting.
                std::fs::write(ws.join(".gitattributes"), "a.txt text eol=lf\n").unwrap();
                std::fs::write(ws.join("a.txt"), "von A\n").unwrap();
                Ok(())
            })],
        ),
        ("W-2", vec![expect_then_write(&["a.txt"], "b.txt")]),
        ("W-3", vec![expect_then_write(&["a.txt"], "c.txt")]),
        (
            "W-4",
            vec![Box::new(|ws| {
                for f in ["a.txt", "b.txt", "c.txt"] {
                    assert!(ws.join(f).exists(), "'{f}' fehlt für D");
                }
                std::fs::write(ws.join("a.txt"), "von A, erweitert von D\n").unwrap();
                std::fs::write(ws.join("d.txt"), "d").unwrap();
                Ok(())
            })],
        ),
    ]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);
    assert_eq!(integration_status(&store), WorkItemStatus::Completed);
    for f in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        assert!(dir.join(f).exists(), "'{f}' fehlt nach der Integration");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "von A, erweitert von D\n"
    );
    assert!(agentkit_work::git::is_clean(&dir.to_string_lossy()).unwrap());
    assert_eq!(git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------- Konflikt

/// Zwei Vorgänger ändern dieselbe Zeile: das abhängige Item scheitert VOR
/// jedem Agentenlauf mit `MergeConflict` und der betroffenen Datei, der
/// Arbeitsbaum steht sauber auf dem Ausgangsbranch, der Lauf endet blockiert.
#[test]
fn konflikt_zwischen_vorgaengern_scheitert_frueh_und_hinterlaesst_einen_sauberen_arbeitsbaum() {
    let (dir, base) = git_repo("vorab_konflikt");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add(&store, "W-2", &[]);
    add(&store, "W-3", &["W-1", "W-2"]);

    let executor = PerItem::new(vec![
        ("W-1", vec![write("readme.txt", "geändert von W-1\n")]),
        ("W-2", vec![write("readme.txt", "geändert von W-2\n")]),
    ]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::Blocked);
    assert_eq!(
        executor.calls(),
        vec!["W-1", "W-2"],
        "für W-3 darf kein Agent laufen"
    );

    let state = store.snapshot();
    assert_eq!(state.items["W-3"].status, WorkItemStatus::Failed);
    let failure = state
        .attempts
        .values()
        .find(|a| a.work_item_id == "W-3")
        .and_then(|a| a.failure.clone())
        .expect("der Versuch trägt eine Fehlerursache");
    assert_eq!(failure.kind, FailureKind::MergeConflict);
    assert!(
        failure.message.contains("readme.txt"),
        "{}",
        failure.message
    );

    assert!(agentkit_work::git::is_clean(&dir.to_string_lossy()).unwrap());
    assert_eq!(git(&dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
    assert!(
        !std::fs::read_to_string(dir.join("readme.txt"))
            .unwrap()
            .contains("<<<<<<<"),
        "kein Konfliktmarker im Arbeitsbaum"
    );
    assert_eq!(
        git(&dir, &["rev-parse", "work/demo/W-3"]),
        git(&dir, &["rev-parse", "work/demo/W-1"]),
        "der Item-Branch trägt nur den konfliktfreien Vorgänger, keinen halben Merge"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------- Rollback

/// Ein gescheiterter Versuch verwirft SEINE Änderungen, nicht die der
/// Vorgänger: der zweite Versuch sieht A weiterhin.
#[test]
fn rollback_eines_fehlversuchs_behaelt_die_vorgaenger() {
    let (dir, base) = git_repo("rollback_dep");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add(&store, "W-2", &["W-1"]);

    let executor = PerItem::new(vec![
        ("W-1", vec![write("a.txt", "a")]),
        (
            "W-2",
            vec![
                Box::new(|ws| {
                    std::fs::write(ws.join("halb.txt"), "halb fertig").unwrap();
                    Err("boom".to_string())
                }),
                Box::new(|ws| {
                    assert!(ws.join("a.txt").exists(), "A ist nach dem Rollback noch da");
                    assert!(
                        !ws.join("halb.txt").exists(),
                        "der Fehlversuch ist verworfen"
                    );
                    std::fs::write(ws.join("b.txt"), "b").unwrap();
                    Ok(())
                }),
            ],
        ),
    ]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);
    assert_eq!(store.snapshot().items["W-2"].attempt_count, 1);
    assert!(dir.join("a.txt").exists() && dir.join("b.txt").exists());
    assert!(!dir.join("halb.txt").exists());
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------- Workspace als Repo-Unterordner

/// Repo mit Unterordner `ws/` (der Workspace) und einer Datei daneben.
fn repo_with_subdir_workspace(name: &str) -> (PathBuf, PathBuf, String) {
    let dir = tmp_dir(name);
    agentkit_work::git::init_repo_with_commit(&dir.to_string_lossy());
    std::fs::create_dir_all(dir.join("ws")).unwrap();
    std::fs::write(dir.join("ws/in.txt"), "im Workspace\n").unwrap();
    std::fs::write(dir.join("nachbar.txt"), "daneben\n").unwrap();
    git(&dir, &["add", "-A"]);
    git(
        &dir,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "commit",
            "-q",
            "-m",
            "Unterordner",
        ],
    );
    let base = git(&dir, &["rev-parse", "HEAD"]);
    let ws = dir.join("ws");
    (dir, ws, base)
}

/// Eine uncommittete Änderung NEBEN dem Workspace übersteht einen Fehlversuch
/// samt Rollback: jedes Item arbeitet in seinem eigenen Worktree, das
/// `git reset --hard` trifft nur den. Vor den Worktrees musste der Lauf hier
/// hart ablehnen, weil der Rollback das ganze Repository zurücksetzte.
#[test]
fn uncommittete_aenderung_neben_dem_workspace_uebersteht_den_rollback() {
    let (dir, ws, base) = repo_with_subdir_workspace("nachbar_schmutzig");
    std::fs::write(dir.join("nachbar.txt"), "fremde, uncommittete Arbeit\n").unwrap();
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);

    let executor = PerItem::new(vec![(
        "W-1",
        vec![
            Box::new(|ws| {
                std::fs::write(ws.join("halb.txt"), "halb").unwrap();
                Err("boom".to_string())
            }),
            write("neu.txt", "neu"),
        ],
    )]);

    assert_eq!(run(&store, &executor, &ws), CompletionReason::AllItemsDone);
    assert!(ws.join("neu.txt").exists());
    assert!(!ws.join("halb.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("nachbar.txt")).unwrap(),
        "fremde, uncommittete Arbeit\n"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Die Usability-Seite: ein Workspace als Unterordner bleibt erlaubt, solange
/// daneben nichts Uncommittetes liegt — auch ein Fehlversuch samt Rollback.
#[test]
fn workspace_als_unterordner_laeuft_wenn_das_repo_daneben_sauber_ist() {
    let (dir, ws, base) = repo_with_subdir_workspace("nachbar_sauber");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);

    let executor = PerItem::new(vec![(
        "W-1",
        vec![
            Box::new(|ws| {
                std::fs::write(ws.join("halb.txt"), "halb").unwrap();
                Err("boom".to_string())
            }),
            write("neu.txt", "neu"),
        ],
    )]);

    assert_eq!(run(&store, &executor, &ws), CompletionReason::AllItemsDone);
    assert!(ws.join("neu.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("nachbar.txt")).unwrap(),
        "daneben\n"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ----------------------------------------------------------- Losgelöster HEAD

#[test]
fn losgeloester_head_wird_vor_dem_versuch_abgelehnt() {
    let (dir, base) = git_repo("detached_run");
    git(&dir, &["checkout", "-q", "--detach"]);
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);

    let executor = PerItem::new(vec![]);
    let err = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&dir),
        &new_cancel(),
        &mut |_| {},
    )
    .err()
    .expect("der Lauf muss abgelehnt werden")
    .to_string();

    assert!(err.contains("losgelösten HEAD"), "{err}");
    assert!(executor.calls().is_empty());
    assert_eq!(
        git(&dir, &["branch", "--list", "work/*"]),
        "",
        "es darf kein Item-Branch entstanden sein"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn create_mit_git_isolation_lehnt_einen_losgeloesten_head_ab() {
    let (dir, _base) = git_repo("detached_create");
    git(&dir, &["checkout", "-q", "--detach"]);
    let ws = dir.to_string_lossy().to_string();

    let llm: Arc<dyn Llm> = Arc::new(FakeLlm::new(vec![]));
    let f: &'static LlmBuilder<'static> =
        Box::leak(Box::new(move |_p: &str, _demo: bool| Ok(llm.clone())));
    let deps = WorkCliDeps {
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
    };
    let argv: Vec<String> = [
        "create",
        "--title",
        "Detached",
        "--objective",
        "Teste die Ablehnung.",
        "-w",
        &ws,
        "--git-isolation",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = dispatch_with_io(&argv, deps, &mut out, &mut err);

    assert_eq!(code, ExitCode::GeneralError);
    let err = String::from_utf8(err).unwrap();
    assert!(err.contains("losgelösten HEAD"), "{err}");
    assert!(
        !dir.join(".agentkit").exists(),
        "es darf kein Projektverzeichnis entstehen"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The last attempt delivers after the wall-time budget: its work is
/// integrated and the run is done, not reported as stopped.
#[test]
fn work_delivered_after_the_wall_time_is_still_integrated() {
    let (ws, base) = git_repo("wall_time");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    // `setup` starts the run at 0, so the limit counts from there.
    let budget = WorkBudget {
        max_wall_time_secs: Some(agentkit_work::now_ms() / 1000 + 2),
        ..WorkBudget::default()
    };
    store
        .submit(WorkEvent::BudgetUpdated { budget, at_ms: 0 })
        .unwrap();
    add(&store, "W-1", &[]);
    let late: Step = Box::new(|ws| {
        std::thread::sleep(std::time::Duration::from_secs(4));
        std::fs::write(ws.join("late.txt"), "late").unwrap();
        Ok(())
    });

    let reason = run(&store, &PerItem::new(vec![("W-1", vec![late])]), &ws);

    assert_eq!(reason, CompletionReason::AllItemsDone);
    assert_eq!(integration_status(&store), WorkItemStatus::Completed);
    assert!(ws.join("late.txt").exists());
    std::fs::remove_dir_all(&ws).ok();
}

// ------------------------------------------------- Interrupted integration

/// Runs `R-1` and panics at the first progress message `at` accepts: the
/// journal then holds what a process that died there leaves behind.
fn crash_at(
    store: &Arc<WorkStore>,
    executor: &PerItem,
    ws: &Path,
    at: impl Fn(&WorkProgress) -> bool,
) {
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_to_completion(store, "R-1", executor, &cfg(ws), &new_cancel(), &mut |p| {
            if at(&p) {
                panic!("crash");
            }
        })
    }));
    assert!(crashed.is_err(), "the run must have been cut off");
    agentkit_work::recover_all(store, 1).unwrap();
}

fn integration_starts(p: &WorkProgress) -> bool {
    matches!(p, WorkProgress::ItemStarted { title, .. } if title == "Integration")
}

fn two_items(name: &str) -> (PathBuf, Arc<WorkStore>, PerItem) {
    let (dir, base) = git_repo(name);
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add(&store, "W-2", &[]);
    let executor = PerItem::new(vec![
        ("W-1", vec![write("a.txt", "a")]),
        ("W-2", vec![write("b.txt", "b")]),
    ]);
    (dir, store, executor)
}

/// The process ends when the integration has just started, or between two
/// merges: the next run merges itself, no agent gets the item (issue #674).
#[test]
fn an_interrupted_integration_is_repeated_by_the_runtime() {
    let between_merges =
        |p: &WorkProgress| matches!(p, WorkProgress::Note(n) if n.contains("'W-1' gemergt"));
    type At<'a> = &'a dyn Fn(&WorkProgress) -> bool;
    let cases: [(&str, At); 2] = [
        ("integration_start", &integration_starts),
        ("integration_between", &between_merges),
    ];
    for (name, at) in cases {
        let (dir, store, executor) = two_items(name);
        crash_at(&store, &executor, &dir, at);
        assert_eq!(integration_status(&store), WorkItemStatus::Pending);
        assert!(!dir.join("b.txt").exists(), "{name}: not merged yet");

        assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);

        assert_eq!(executor.calls().len(), 2, "{name}: no agent for the merge");
        assert_eq!(integration_status(&store), WorkItemStatus::Completed);
        let state = store.snapshot();
        let integrations = state
            .items
            .values()
            .filter(|it| it.kind == WorkItemKind::Integration)
            .count();
        assert_eq!(integrations, 1, "{name}: the same item is used again");
        for f in ["a.txt", "b.txt"] {
            assert!(dir.join(f).exists(), "{name}: '{f}' is not merged");
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Work added after the interruption runs first and is merged as well.
#[test]
fn work_added_after_the_interruption_is_part_of_the_integration() {
    let (dir, store, _) = two_items("integration_added");
    let executor = PerItem::new(vec![
        ("W-1", vec![write("a.txt", "a")]),
        ("W-2", vec![write("b.txt", "b")]),
        ("W-4", vec![write("d.txt", "d")]),
    ]);
    crash_at(&store, &executor, &dir, integration_starts);
    add(&store, "W-4", &[]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);

    assert_eq!(executor.calls().last().map(String::as_str), Some("W-4"));
    for f in ["a.txt", "b.txt", "d.txt"] {
        assert!(dir.join(f).exists(), "'{f}' is not merged");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// The process ended inside a merge: the run says so and changes nothing.
/// After `git merge --abort` it continues.
#[test]
fn a_merge_cut_off_in_the_middle_is_named_and_can_be_continued() {
    let (dir, store, executor) = two_items("integration_inside");
    crash_at(&store, &executor, &dir, integration_starts);
    // Git wants an identity even for a merge it does not commit.
    let mut merge = vec!["-c", "user.name=t", "-c", "user.email=t@example.com"];
    merge.extend(["merge", "--no-ff", "--no-commit", "work/demo/W-1"]);
    git(&dir, &merge);

    let err = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&dir),
        &new_cancel(),
        &mut |_| {},
    )
    .err()
    .expect("the run must refuse")
    .to_string();
    assert!(err.contains("git merge --abort"), "{err}");
    assert_eq!(integration_status(&store), WorkItemStatus::Pending);

    git(&dir, &["merge", "--abort"]);
    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);
    assert!(dir.join("a.txt").exists() && dir.join("b.txt").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// The user's own merge options and a branch named like Git's state file do
/// not get in the way of the integration.
#[test]
fn merge_options_of_the_user_do_not_leave_the_merge_open() {
    for option in ["--no-commit", "--squash"] {
        let (dir, store, executor) = two_items("merge_options");
        git(&dir, &["config", "branch.main.mergeOptions", option]);
        git(&dir, &["branch", "MERGE_HEAD"]);

        assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);

        assert!(!agentkit_work::git::merge_in_progress(
            &dir.to_string_lossy()
        ));
        assert_eq!(git(&dir, &["rev-list", "--merges", "--count", "main"]), "2");
        std::fs::remove_dir_all(&dir).ok();
    }
}

// ------------------------------------------- Changes beside the workspace

/// A command of the agent also changes files above a workspace that is a
/// subdirectory. They belong to the item, like the ones inside.
#[test]
fn changes_beside_a_subdirectory_workspace_are_part_of_the_item() {
    let (dir, ws, base) = repo_with_subdir_workspace("beside");
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);

    let executor = PerItem::new(vec![(
        "W-1",
        vec![Box::new(|ws| {
            std::fs::write(ws.join("in.txt"), "changed\n").unwrap();
            std::fs::write(ws.join("../nachbar.txt"), "changed too\n").unwrap();
            std::fs::write(ws.join("../new.txt"), "new\n").unwrap();
            Ok(())
        })],
    )]);

    assert_eq!(run(&store, &executor, &ws), CompletionReason::AllItemsDone);
    let show = |file: &str| git(&dir, &["show", &format!("HEAD:{file}")]);
    assert_eq!(show("ws/in.txt"), "changed");
    assert_eq!(show("nachbar.txt"), "changed too");
    assert_eq!(show("new.txt"), "new");
    std::fs::remove_dir_all(&dir).ok();
}

/// `diff.relative` limits `git diff` to the current directory. The commit and
/// the reviewer still see all of it.
#[test]
fn diff_relative_does_not_hide_changes_beside_the_workspace() {
    let (dir, ws, base) = repo_with_subdir_workspace("beside_relative");
    git(&dir, &["config", "diff.relative", "true"]);
    std::fs::write(dir.join("nachbar.txt"), "changed\n").unwrap();
    let ws = ws.to_string_lossy();
    let commit = agentkit_work::git::commit_all(&ws, "x").unwrap();
    let commit = commit.expect("there is a change");
    let (diff, _) = agentkit_work::git::diff(&ws, &base, &commit, 10_000).unwrap();
    assert!(diff.contains("nachbar.txt"), "{diff}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_rollback_also_covers_files_beside_a_subdirectory_workspace() {
    let (dir, ws, base) = repo_with_subdir_workspace("beside_rollback");
    std::fs::write(dir.join("nachbar.txt"), "half").unwrap();
    std::fs::write(dir.join("half.txt"), "half").unwrap();
    std::fs::write(ws.join("half.txt"), "half").unwrap();

    agentkit_work::git::discard_changes(&ws.to_string_lossy(), &base).unwrap();

    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------- Tag named like a branch

/// Both merges, into a dependent item and into the base branch, take the item
/// branch and not a tag of the same name.
#[test]
fn a_tag_named_like_an_item_branch_does_not_stand_in_for_it() {
    let (dir, base) = git_repo("tag");
    for item in ["W-1", "W-2"] {
        git(&dir, &["tag", &format!("work/demo/{item}"), &base]);
    }
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    add(&store, "W-2", &["W-1"]);

    let executor = PerItem::new(vec![
        ("W-1", vec![write("a.txt", "a")]),
        ("W-2", vec![expect_then_write(&["a.txt"], "b.txt")]),
    ]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::AllItemsDone);
    for file in ["a.txt", "b.txt"] {
        assert!(dir.join(file).exists(), "'{file}' was not merged");
    }
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------------------ Merge rejected by a hook

/// A `pre-merge-commit` hook that rejects every merge commit.
fn reject_merges(repo: &Path) {
    let hook = repo.join(".git/hooks/pre-merge-commit");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, "#!/bin/sh\necho 'no merges here' >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn merge_head(repo: &Path) -> PathBuf {
    repo.join(".git/MERGE_HEAD")
}

#[test]
fn an_integration_merge_rejected_by_a_hook_is_undone() {
    let (dir, base) = git_repo("hook_integration");
    reject_merges(&dir);
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);

    let executor = PerItem::new(vec![("W-1", vec![write("a.txt", "a")])]);

    assert_eq!(run(&store, &executor, &dir), CompletionReason::Blocked);
    assert_eq!(integration_status(&store), WorkItemStatus::Failed);
    assert!(!merge_head(&dir).exists(), "the merge is still open");
    assert!(!dir.join("a.txt").exists());
    assert!(agentkit_work::git::is_clean(&dir.to_string_lossy()).unwrap());
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]), base);
    std::fs::remove_dir_all(&dir).ok();
}

/// A merge that was open before is someone else's work: it stays open.
#[test]
fn a_failed_merge_leaves_a_merge_that_was_open_before() {
    let (dir, _) = git_repo("open_merge");
    let commit = |file: &str| {
        std::fs::write(dir.join(file), file).unwrap();
        agentkit_work::git::commit_all(&dir.to_string_lossy(), file)
            .unwrap()
            .unwrap();
    };
    for branch in ["one", "two"] {
        git(&dir, &["checkout", "-q", "-b", branch, "main"]);
        commit(branch);
    }
    git(&dir, &["checkout", "-q", "main"]);
    // Git wants an identity even for a merge it does not commit.
    let mut merge = vec!["-c", "user.name=t", "-c", "user.email=t@example.com"];
    merge.extend(["merge", "--no-ff", "--no-commit", "one"]);
    git(&dir, &merge);
    assert!(merge_head(&dir).exists());

    let result = agentkit_work::git::merge(&dir.to_string_lossy(), "two", "two");

    assert!(result.is_err(), "{result:?}");
    assert!(merge_head(&dir).exists(), "the open merge was aborted");
    assert!(dir.join("one").exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// The conflicts of an open merge are not conflicts of the next one: a caller
/// would abort the open merge because of them.
#[test]
fn an_open_merge_with_conflicts_is_not_reported_as_a_new_conflict() {
    let (dir, _) = git_repo("open_conflict");
    let workspace = dir.to_string_lossy().to_string();
    for branch in ["one", "two"] {
        git(&dir, &["checkout", "-q", "-b", branch, "main"]);
        std::fs::write(dir.join("same.txt"), branch).unwrap();
        agentkit_work::git::commit_all(&workspace, branch)
            .unwrap()
            .unwrap();
    }
    git(&dir, &["branch", "three", "main"]);
    let merge = |branch: &str| agentkit_work::git::merge(&workspace, branch, branch);
    assert_eq!(
        merge("one").unwrap(),
        agentkit_work::git::MergeOutcome::Conflict
    );

    let result = merge("three");

    assert!(result.is_err(), "{result:?}");
    assert!(merge_head(&dir).exists(), "the open merge was aborted");
    std::fs::remove_dir_all(&dir).ok();
}

// ------------------------------------ Staged changes beside the workspace

/// The item writes `item_file` in the repository, and the operator meanwhile
/// prepares it with `operator`. The run must stop before the integration item
/// exists, name `blocker`, and go on once the operator has committed.
fn blocked_integration(
    name: &str,
    item_file: &'static str,
    operator: impl Fn(&Path) + Send + Sync + 'static,
    blocker: &str,
) {
    let (dir, ws, base) = repo_with_subdir_workspace(name);
    let store = Arc::new(WorkStore::in_memory());
    setup(&store, &base);
    add(&store, "W-1", &[]);
    let repo = dir.clone();
    let executor = PerItem::new(vec![(
        "W-1",
        vec![Box::new(move |ws| {
            std::fs::write(ws.join(item_file), "item").unwrap();
            operator(&repo);
            Ok(())
        })],
    )]);

    let err = run_to_completion(
        &store,
        "R-1",
        &executor,
        &cfg(&ws),
        &new_cancel(),
        &mut |_| {},
    )
    .err()
    .expect("the integration cannot start")
    .to_string();
    assert!(err.contains(blocker), "{err}");
    assert!(
        !store
            .snapshot()
            .items
            .values()
            .any(|it| it.kind == WorkItemKind::Integration),
        "the only integration attempt must not be used up"
    );

    // The helper of the runtime needs no Git identity of the machine.
    agentkit_work::git::commit_all(&dir.to_string_lossy(), "operator").unwrap();
    assert_eq!(run(&store, &executor, &ws), CompletionReason::AllItemsDone);
    assert!(ws.join(item_file).exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_staged_change_beside_the_workspace_stops_the_run_before_the_integration() {
    let stage = |repo: &Path| {
        std::fs::write(repo.join("nachbar.txt"), "staged\n").unwrap();
        git(repo, &["add", "nachbar.txt"]);
    };
    blocked_integration("staged_beside", "a.txt", stage, "nachbar.txt");
}

#[test]
fn a_file_announced_with_intent_to_add_stops_the_run_as_well() {
    let announce = |repo: &Path| {
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();
        git(repo, &["add", "-N", "new.txt"]);
    };
    blocked_integration("announced_beside", "a.txt", announce, "new.txt");
}

/// Not staged, but the item branch brings a file of the same name.
#[test]
fn an_untracked_file_the_item_also_writes_stops_the_run() {
    let write = |repo: &Path| std::fs::write(repo.join("root.txt"), "item").unwrap();
    blocked_integration("untracked_beside", "../root.txt", write, "root.txt");
}
