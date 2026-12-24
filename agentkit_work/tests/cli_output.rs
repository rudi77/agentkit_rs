//! Wording and order of the output of `agentkit work status` and of the checks
//! `agentkit work run` makes before the first attempt: complete texts, so a
//! rework of the CLI cannot drop, reorder or reword a line unnoticed.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, ExitCode, Llm};
use agentkit_work::{
    dispatch_with_io, now_ms, ArtifactKind, AttemptStatus, ExecutorKind, LlmBuilder, ProjectStatus,
    RunStatus, VerificationPolicy, WorkArtifact, WorkBudget, WorkCliDeps, WorkEvent, WorkItem,
    WorkItemKind, WorkItemStatus, WorkProject, WorkRun, WorkStore,
};
use serde_json::{json, Value};

// ------------------------------------------------------------------ helpers

fn tmp_dir(name: &str) -> PathBuf {
    static NR: AtomicUsize = AtomicUsize::new(0);
    let nr = NR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_cli_output_{name}_{}_{nr}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs `work <words> -w <ws>` with a model that has no answers. `run` gets
/// `--demo`, so `AGENTKIT_PROVIDER` of the caller cannot interfere.
fn work(ws: &Path, words: &[&str]) -> (ExitCode, String, String) {
    let build: &LlmBuilder<'_> =
        &|_: &str, _: bool| Ok(Arc::new(FakeLlm::new(vec![])) as Arc<dyn Llm>);
    let deps = WorkCliDeps {
        llm: build,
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
    let mut argv: Vec<String> = words.iter().map(|w| w.to_string()).collect();
    if words[0] == "run" {
        argv.push("--demo".to_string());
    }
    argv.extend(["-w".to_string(), ws.to_string_lossy().to_string()]);
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = dispatch_with_io(&argv, deps, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

fn project_dir(ws: &Path) -> PathBuf {
    ws.join(".agentkit").join("work").join("demo")
}

/// Writes the journal of project `demo` and releases its lock.
fn journal(ws: &Path, events: Vec<WorkEvent>) {
    let store = WorkStore::open(project_dir(ws)).unwrap();
    for event in events {
        store.submit(event).unwrap();
    }
}

fn project(ws: &Path, git_isolation: bool) -> WorkEvent {
    WorkEvent::ProjectCreated {
        project: WorkProject {
            id: "demo".into(),
            title: "Demo".into(),
            objective: "Test".into(),
            workspace: ws.to_string_lossy().to_string(),
            status: ProjectStatus::Active,
            created_at_ms: 0,
            budget: WorkBudget {
                max_wall_time_secs: Some(90),
                max_tokens: Some(1000),
                ..WorkBudget::default()
            },
            git_isolation,
        },
    }
}

fn run_started(base_branch: Option<&str>) -> WorkEvent {
    WorkEvent::RunStarted {
        run: WorkRun {
            id: "R-1".into(),
            project_id: "demo".into(),
            status: RunStatus::Running,
            started_at_ms: now_ms(),
            completed_at_ms: None,
            base_revision: None,
            base_branch: base_branch.map(str::to_string),
            completion_reason: None,
        },
    }
}

fn item(seq: u64, dependencies: &[&str], policy: VerificationPolicy) -> WorkItem {
    WorkItem {
        id: format!("W-{seq}"),
        run_id: "R-1".into(),
        title: format!("Item {seq}"),
        description: "description".into(),
        kind: WorkItemKind::Implementation,
        status: WorkItemStatus::Pending,
        priority: 5,
        seq,
        required_role: None,
        dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
        acceptance_criteria: Vec::new(),
        verification_policy: policy,
        verifies: None,
        claims_promoted: false,
        executor: ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: 1,
        updated_at_ms: 0,
    }
}

fn created(item: WorkItem) -> WorkEvent {
    WorkEvent::WorkItemCreated { item }
}

fn claimed(seq: u64, lease_expires_ms: u64) -> WorkEvent {
    WorkEvent::WorkItemClaimed {
        item: format!("W-{seq}"),
        agent: "worker-1".into(),
        attempt: format!("A-{seq}"),
        lease_expires_ms,
        at_ms: 0,
    }
}

fn finished(seq: u64, status: AttemptStatus) -> WorkEvent {
    WorkEvent::AttemptFinished {
        attempt: format!("A-{seq}"),
        status,
        summary: None,
        failure: None,
        steps: 1,
        tool_calls: 0,
        at_ms: 0,
    }
}

/// `W-1` is completed; nothing is left to do.
fn completed_item() -> Vec<WorkEvent> {
    vec![
        created(item(1, &[], VerificationPolicy::None)),
        claimed(1, 1),
        finished(1, AttemptStatus::Succeeded),
        WorkEvent::WorkItemCompleted {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 0,
        },
    ]
}

/// Items for every line `status` can show: failed (`W-1`), blocked by it (`W-2`),
/// running as a swarm (`W-3`), waiting for it (`W-4`) and one waiting item per
/// verification policy (`W-5` to `W-8`), and completed (`W-9`).
fn journal_with_mixed_items(ws: &Path) {
    let mut swarm = item(3, &[], VerificationPolicy::None);
    swarm.executor = ExecutorKind::Swarm {
        template: "team".into(),
    };
    let mut events = vec![
        project(ws, true),
        run_started(None),
        created(item(1, &[], VerificationPolicy::None)),
        created(item(2, &["W-1"], VerificationPolicy::None)),
        created(swarm),
        created(item(4, &["W-3"], VerificationPolicy::None)),
        claimed(1, 1),
        WorkEvent::ArtifactCreated {
            artifact: WorkArtifact {
                id: "AR-1".into(),
                work_item_id: "W-1".into(),
                attempt_id: "A-1".into(),
                kind: ArtifactKind::GitCommit,
                rel_path: String::new(),
                summary: "commit".into(),
                created_at_ms: 0,
                commit_id: Some("abc123".into()),
            },
        },
        finished(1, AttemptStatus::Failed),
        WorkEvent::WorkItemFailed {
            item: "W-1".into(),
            attempt: "A-1".into(),
            at_ms: 0,
        },
        claimed(3, now_ms() + 3_600_000),
    ];
    let policies = [
        VerificationPolicy::HumanApproval,
        VerificationPolicy::AutomatedTests {
            command: "make test".into(),
        },
        VerificationPolicy::IndependentAgent,
        VerificationPolicy::PeerReview,
    ];
    for (seq, policy) in (5..).zip(policies) {
        let mut reading = item(seq, &[], policy);
        reading.kind = WorkItemKind::Review;
        events.extend([
            created(reading),
            claimed(seq, 1),
            finished(seq, AttemptStatus::Succeeded),
            WorkEvent::WorkItemSubmittedForVerification {
                item: format!("W-{seq}"),
                attempt: format!("A-{seq}"),
                at_ms: 0,
            },
        ]);
    }
    let mut done = item(9, &[], VerificationPolicy::None);
    done.kind = WorkItemKind::Review;
    events.extend([
        created(done),
        claimed(9, 1),
        finished(9, AttemptStatus::Succeeded),
        WorkEvent::WorkItemCompleted {
            item: "W-9".into(),
            attempt: "A-9".into(),
            at_ms: 0,
        },
    ]);
    journal(ws, events);
}

/// Replaces the two numbers that depend on the clock, and nothing else.
fn without_clock(text: &str) -> String {
    let mut masked = text.to_string();
    for before in ["Laufzeit      : ", ", Lease "] {
        let start = masked.find(before).expect(before) + before.len();
        let digits = masked[start..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        assert!(digits > 0, "{text}");
        masked.replace_range(start..start + digits, "<clock>");
    }
    masked
}

// ------------------------------------------------------------------- status

const STATUS_TEXT: &str = "\
Projekt       : Demo (demo)
Status        : active
Lauf          : R-1 — running
Budget        : max_wall_time_secs=90 max_work_items=- max_attempts_per_item=3 max_steps_per_attempt=40 max_parallel_agents=1 retry_backoff_secs=0 max_tokens=1000 max_model_calls=- max_tool_calls=-
Items         : awaiting_verification=4 canceled=0 completed=1 failed=1 pending=2 running=1
Plan          : Bis zu 7 Items gleichzeitig, 2 Stufen nacheinander.
Blockiert     : W-2
Wartend       : W-4
Wartet auf Freigabe: W-5 (agentkit work approve|reject W-5 -p demo); W-6 (verification 'automated_tests(make test)' runs inside the attempt; if no 'agentkit work run' is active, it was interrupted and 'agentkit work run/resume demo' releases the item for a new attempt); W-7 (wartet auf ein automatisch angelegtes Prüf-Item (Kind 'review') — siehe 'agentkit work items demo'); W-8 (verification 'peer_review' runs inside the attempt; if no 'agentkit work run' is active, it was interrupted and 'agentkit work run/resume demo' releases the item for a new attempt)
Schwarm-Items : W-3 (team)
Git-Items     : W-1 (work/demo/W-1 @ abc123), W-2 (work/demo/W-2, noch kein Commit), W-3 (work/demo/W-3, noch kein Commit), W-4 (work/demo/W-4, noch kein Commit)
Laufzeit      : <clock>s / 90s
Items gesamt  : 9 / -
Versuche      : 7
Artefakte     : 1
Tokens        : 0 / 1000
Model calls   : 0 / -
Tool calls    : 0 / -
Aktuelles Item: W-3 'Item 3' — Agent worker-1, Versuch 1/1, Lease <clock>s verbleibend
";

#[test]
fn status_text_shows_every_line_in_a_fixed_order() {
    let ws = tmp_dir("status_text");
    journal_with_mixed_items(&ws);
    let (code, out, err) = work(&ws, &["status", "demo"]);
    assert_eq!((code, err.as_str()), (ExitCode::Success, ""));
    assert_eq!(without_clock(&out), STATUS_TEXT);
}

#[test]
fn status_json_carries_the_same_facts() {
    let ws = tmp_dir("status_json");
    journal_with_mixed_items(&ws);
    let (code, out, err) = work(&ws, &["status", "demo", "--format", "json"]);
    assert_eq!((code, err.as_str()), (ExitCode::Success, ""));
    let mut doc: Value = serde_json::from_str(&out).unwrap();
    assert!(doc["elapsed_wall_secs"].take().is_u64());
    for running in ["/running_item", "/running_items/0"] {
        let lease = doc.pointer_mut(&format!("{running}/lease_remaining_secs"));
        assert!(lease.unwrap().take().is_i64(), "{out}");
    }
    let running = json!({
        "id": "W-3",
        "title": "Item 3",
        "agent_id": "worker-1",
        "attempt": 1,
        "max_attempts": 1,
        "lease_remaining_secs": null,
    });
    assert_eq!(
        doc,
        json!({
            "project_id": "demo",
            "title": "Demo",
            "status": "active",
            "run_id": "R-1",
            "run_status": "running",
            "completion_reason": null,
            "budget": {
                "max_wall_time_secs": 90,
                "max_work_items": null,
                "max_attempts_per_item": 3,
                "max_steps_per_attempt": 40,
                "max_parallel_agents": 1,
                "retry_backoff_secs": 0,
                "max_tokens": 1000,
                "max_model_calls": null,
                "max_tool_calls": null,
            },
            "items_by_status": {
                "pending": 2,
                "running": 1,
                "awaiting_verification": 4,
                "completed": 1,
                "failed": 1,
                "canceled": 0,
            },
            "blocked_items": ["W-2"],
            "waiting_items": ["W-4"],
            "awaiting_verification_items": [
                {
                    "id": "W-5",
                    "policy": "human_approval",
                    "hint": "agentkit work approve|reject W-5 -p demo",
                },
                {
                    "id": "W-6",
                    "policy": "automated_tests(make test)",
                    "hint": "verification 'automated_tests(make test)' runs inside the \
                        attempt; if no 'agentkit work run' is active, it was \
                        interrupted and 'agentkit work run/resume demo' releases \
                        the item for a new attempt",
                },
                {
                    "id": "W-7",
                    "policy": "independent_agent",
                    "hint": "wartet auf ein automatisch angelegtes Prüf-Item (Kind \
                        'review') — siehe 'agentkit work items demo'",
                },
                {
                    "id": "W-8",
                    "policy": "peer_review",
                    "hint": "verification 'peer_review' runs inside the attempt; if no \
                        'agentkit work run' is active, it was interrupted and \
                        'agentkit work run/resume demo' releases the item for a new \
                        attempt",
                },
            ],
            "swarm_items": [{ "id": "W-3", "template": "team" }],
            "git_items": [
                { "id": "W-1", "branch": "work/demo/W-1", "commit": "abc123" },
                { "id": "W-2", "branch": "work/demo/W-2", "commit": null },
                { "id": "W-3", "branch": "work/demo/W-3", "commit": null },
                { "id": "W-4", "branch": "work/demo/W-4", "commit": null },
            ],
            "git_stray_branch_note": null,
            "attempts_total": 7,
            "artifacts_total": 1,
            "tokens": 0,
            "model_calls": 0,
            "tool_calls": 0,
            "elapsed_wall_secs": null,
            "item_count": 9,
            "running_item": running,
            "running_items": [running],
            "plan_shape": { "parallel": 7, "stages": 2 },
        })
    );
}

// ---------------------------------------------------------------------- run

/// `run` on a journal with these events: exit code, stdout, stderr.
fn run_on(name: &str, events: impl FnOnce(&Path) -> Vec<WorkEvent>, flags: &[&str]) -> Outcome {
    let ws = tmp_dir(name);
    journal(&ws, events(&ws));
    work(&ws, &[&["run", "demo"], flags].concat())
}

type Outcome = (ExitCode, String, String);

fn assert_refused(outcome: Outcome, expected_err: &str) {
    let (code, out, err) = outcome;
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (ExitCode::GeneralError, "", expected_err)
    );
}

const RECOVERED: &str = "[work] Wiederaufnahme: 0 Item(s) freigegeben.\n";

#[test]
fn run_and_status_name_their_usage_without_a_project() {
    let ws = tmp_dir("usage");
    assert_refused(
        work(&ws, &["run"]),
        "[FEHLER] Nutzung: agentkit work run <projekt-id> [optionen]\n",
    );
    assert_refused(
        work(&ws, &["status"]),
        "[FEHLER] Nutzung: agentkit work status <projekt-id> [--format json]\n",
    );
}

#[test]
fn run_refuses_bad_options_before_it_looks_for_the_project() {
    let ws = tmp_dir("options");
    for (flag, value, expected) in [
        (
            "--mode",
            "bogus",
            "[FEHLER] --mode 'bogus' unbekannt (nachfragen | auto | plan).\n",
        ),
        (
            "--parallel",
            "0",
            "[FEHLER] --parallel muss mindestens 1 sein.\n",
        ),
        (
            "--strategy",
            "planning",
            "[FEHLER] --strategy planning setzt nichts um und taugt nicht für Work Items \
             (react | plan | plain | plan_execute).\n",
        ),
    ] {
        assert_refused(work(&ws, &["run", "missing", flag, value]), expected);
    }
}

#[test]
fn run_and_status_refuse_a_journal_without_a_project() {
    let missing = "[FEHLER] Projekt 'demo': kein Projekt im Journal.\n";
    let ws = tmp_dir("no_project");
    journal(&ws, Vec::new());
    assert_refused(
        work(&ws, &["run", "demo"]),
        &format!("{RECOVERED}{missing}"),
    );
    assert_refused(work(&ws, &["status", "demo"]), missing);
}

#[test]
fn run_refuses_a_canceled_run() {
    let events = |ws: &Path| {
        vec![
            project(ws, false),
            run_started(None),
            WorkEvent::RunCanceled {
                run: "R-1".into(),
                at_ms: 0,
            },
        ]
    };
    assert_refused(
        run_on("canceled", events, &[]),
        &format!(
            "{RECOVERED}[ERROR] Run 'R-1' of project 'demo' was canceled and cannot be resumed.\n"
        ),
    );
}

#[test]
fn run_refuses_git_isolation_outside_a_repository() {
    let ws = tmp_dir("no_repo");
    journal(&ws, vec![project(&ws, true), run_started(None)]);
    assert_refused(
        work(&ws, &["run", "demo"]),
        &format!(
            "{RECOVERED}[FEHLER] Projekt 'demo' verlangt Git-Isolation, aber Workspace '{}' \
             liegt in keinem Git-Repository.\n",
            ws.display()
        ),
    );
}

#[test]
fn run_reports_forced_unlock_recovery_and_missing_run_in_order() {
    let ws = tmp_dir("hints");
    // A journal cut off between project and run.
    journal(&ws, vec![project(&ws, false)]);
    let (code, _, err) = work(&ws, &["run", "demo", "--force", "--max-steps", "7"]);
    assert_eq!(code, ExitCode::GeneralError, "{err}");
    let head = format!(
        "[WARNUNG] --force: eine vorhandene Sperrdatei wurde entfernt — nur sicher, wenn kein \
         anderer 'agentkit work'-Prozess mehr auf diesem Projekt läuft.\n\
         {RECOVERED}\
         [work] Hinweis: Projekt 'demo' hatte keinen Lauf (vermutlich ein Absturz zwischen \
         'ProjectCreated' und 'RunStarted') — Lauf 'R-1' wird nachgetragen.\n"
    );
    assert!(err.starts_with(&head), "{err}");

    // Each step journals once and in this order.
    let text = std::fs::read_to_string(project_dir(&ws).join("work.jsonl")).unwrap();
    let kinds: Vec<&str> = ["project_created", "run_started", "budget_updated"]
        .into_iter()
        .filter(|kind| text.matches(&format!("\"{kind}\"")).count() == 1)
        .collect();
    assert_eq!(kinds, ["project_created", "run_started", "budget_updated"]);
    let at = |kind: &str| text.find(&format!("\"{kind}\"")).unwrap();
    assert!(at("run_started") < at("budget_updated"), "{text}");
    assert!(at("budget_updated") < at("work_item_created"), "{text}");
}

#[test]
fn run_on_finished_items_ignores_plan_mode_and_succeeds() {
    let events = |ws: &Path| {
        let mut events = vec![project(ws, false), run_started(None)];
        events.extend(completed_item());
        events
    };
    let (code, out, err) = run_on("late_plan", events, &["--mode", "plan"]);
    assert_eq!(code, ExitCode::Success, "{err}");
    assert_eq!(
        out,
        "Lauf beendet: all_items_done\nVersuche: 0\nAbgeschlossen: \n"
    );
    let hint = "[work] Hinweis: --mode plan wirkt nur beim ersten Lauf — 'demo' ist schon \
                zerlegt.\n";
    assert!(err.starts_with(&format!("{RECOVERED}{hint}")), "{err}");
}

#[test]
fn run_continues_on_a_foreign_branch_with_a_warning() {
    let ws = tmp_dir("foreign_branch");
    agentkit_work::git::init_repo_with_commit(&ws.to_string_lossy());
    journal(&ws, vec![project(&ws, true), run_started(Some("release"))]);
    let (_, _, err) = work(&ws, &["run", "demo"]);
    let warning = "[WARNUNG] Repository steht auf Branch 'main', nicht auf dem Ausgangsbranch \
                   'release' dieses Laufs — der Lauf wird auf 'main' fortgesetzt, statt \
                   automatisch zurückzuwechseln.\n";
    let started = "[work] W-1 ";
    assert!(
        err.starts_with(&format!("{RECOVERED}{warning}{started}")),
        "{err}"
    );
}

#[test]
fn run_stops_when_the_base_branch_cannot_be_restored() {
    let ws = tmp_dir("restore_failed");
    let path = ws.to_string_lossy().to_string();
    agentkit_work::git::init_repo_with_commit(&path);
    agentkit_work::git::ensure_item_branch(&path, "work/demo/W-1", "main").unwrap();
    journal(&ws, vec![project(&ws, true), run_started(Some("gone"))]);
    let (code, out, err) = work(&ws, &["run", "demo"]);
    assert_eq!((code, out.as_str()), (ExitCode::GeneralError, ""), "{err}");
    let head = "[FEHLER] Repository stand auf Item-Branch 'work/demo/W-1', der Zustand des \
                Arbeitsbaums war nicht sicher feststellbar oder der Wechsel zurück auf \
                Ausgangsbranch 'gone' ist unerwartet fehlgeschlagen: ";
    assert!(err.starts_with(&format!("{RECOVERED}{head}")), "{err}");
    assert!(
        err.ends_with(
            ". Prüfe den Stand manuell ('git status'), bevor der Lauf fortgesetzt wird.\n"
        ),
        "{err}"
    );
}

// ------------------------------------------------------- untrusted text

/// A project whose stored texts carry control characters and a line that looks
/// like another row.
fn journal_with_control_characters(ws: &Path) {
    let hostile = |text: &str| format!("{text}\u{1b}[2J\u{9b}\r\nW-99\tcompleted");
    let mut project = project(ws, false);
    if let WorkEvent::ProjectCreated { project } = &mut project {
        project.title = hostile("Project");
    }
    let mut running = item(1, &[], VerificationPolicy::None);
    running.title = hostile("Running");
    running.executor = ExecutorKind::Swarm {
        template: hostile("team"),
    };
    let tests = VerificationPolicy::AutomatedTests {
        command: hostile("make"),
    };
    let mut waiting = item(2, &[], tests);
    waiting.kind = WorkItemKind::Review;
    let artifact = WorkArtifact {
        id: "AR-1".into(),
        work_item_id: "W-2".into(),
        attempt_id: "A-2".into(),
        kind: ArtifactKind::GitCommit,
        rel_path: hostile("branch"),
        summary: "commit".into(),
        created_at_ms: 0,
        commit_id: Some("abc123".into()),
    };
    let events = vec![
        project,
        run_started(None),
        created(running),
        created(waiting),
        claimed(1, now_ms() + 3_600_000),
        claimed(2, 1),
        WorkEvent::ArtifactCreated { artifact },
        finished(2, AttemptStatus::Succeeded),
        WorkEvent::WorkItemSubmittedForVerification {
            item: "W-2".into(),
            attempt: "A-2".into(),
            at_ms: 0,
        },
    ];
    journal(ws, events);
}

fn assert_printable(verb: &str, out: &str) {
    assert_eq!(out, agentkit::printable_text(out), "{verb}");
    assert!(
        !out.lines().any(|line| line.starts_with("W-99")),
        "{verb}: {out}"
    );
}

#[test]
fn listings_show_stored_text_without_control_characters_or_extra_rows() {
    let ws = tmp_dir("untrusted");
    journal_with_control_characters(&ws);
    for (words, shown) in [
        (&["status", "demo"][..], "Running [2J"),
        (&["list"], "Project [2J"),
        (&["items", "demo"], "Running [2J"),
        (&["events", "demo"], "branch [2J"),
    ] {
        let (code, out, err) = work(&ws, words);
        assert_eq!((code, err.as_str()), (ExitCode::Success, ""), "{words:?}");
        assert!(out.contains(shown), "{words:?}: {out}");
        assert_printable(words[0], &out);
    }
}

/// Ends `work watch` after its first picture. With a terminal as stdout of the
/// test run, `watch` redraws until it is canceled.
struct OnePicture {
    text: Vec<u8>,
    cancel: agentkit::Cancel,
}

impl std::io::Write for OnePicture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.text.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.cancel.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// The picture of `work watch` without its own screen control codes.
fn watch(ws: &Path) -> String {
    let cancel = new_cancel();
    let mut out = OnePicture {
        text: Vec::new(),
        cancel: cancel.clone(),
    };
    let build: &LlmBuilder<'_> = &|_: &str, _: bool| Err("`watch` asks no model".to_string());
    let deps = WorkCliDeps {
        llm: build,
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel,
        graph: None,
        build_executor: None,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        trace: None,
    };
    let argv = ["watch", "demo", "-w", &ws.to_string_lossy()].map(str::to_string);
    let mut err = Vec::new();
    let code = dispatch_with_io(&argv, deps, &mut out, &mut err);
    let err = String::from_utf8(err).unwrap();
    assert_eq!((code, err.as_str()), (ExitCode::Success, ""));
    let text = String::from_utf8(out.text).unwrap();
    let text = text
        .strip_prefix("\u{1b}[?25l\u{1b}[2J\u{1b}[H")
        .unwrap_or(&text);
    text.strip_suffix("\u{1b}[?25h").unwrap_or(text).to_string()
}

#[test]
fn watch_shows_stored_text_without_control_characters_or_extra_rows() {
    let ws = tmp_dir("untrusted_watch");
    journal_with_control_characters(&ws);
    let out = watch(&ws);
    assert!(out.contains("Project [2J"), "{out}");
    assert!(out.contains("\nTimeline (last 10):\n"), "{out}");
    assert_printable("watch", &out);
}

/// IDs are stored text too: a failed item, one that depends on it, and the run.
#[test]
fn stored_ids_do_not_start_extra_rows() {
    let ws = tmp_dir("untrusted_ids");
    let hostile = |text: &str| format!("{text}\u{1b}[2J\nW-99\tcompleted");
    let (run, failed) = (hostile("R-1"), hostile("W-1"));
    let mut started = run_started(None);
    if let WorkEvent::RunStarted { run: r } = &mut started {
        r.id = run.clone();
    }
    let mut first = item(1, &[], VerificationPolicy::None);
    first.id = failed.clone();
    first.run_id = run.clone();
    let mut second = item(2, &[&failed], VerificationPolicy::None);
    second.id = hostile("W-2");
    second.run_id = run;
    let mut claim = claimed(1, 1);
    if let WorkEvent::WorkItemClaimed { item, .. } = &mut claim {
        *item = failed.clone();
    }
    journal(
        &ws,
        vec![
            project(&ws, true),
            started,
            created(first),
            created(second),
            claim,
            finished(1, AttemptStatus::Failed),
            WorkEvent::WorkItemFailed {
                item: failed,
                attempt: "A-1".into(),
                at_ms: 0,
            },
        ],
    );
    assert_printable("watch", &watch(&ws));
    // `cancel` last: it closes the run.
    for (words, shown) in [
        (&["status", "demo"][..], "Blockiert     : W-2 [2J"),
        (&["items", "demo"], "W-1 [2J"),
        (&["pause", "demo"], ""),
        (&["cancel", "demo"], "Run 'R-1 [2J"),
        (&["cancel", "demo"], "Run 'R-1 [2J"),
    ] {
        let (_, out, err) = work(&ws, words);
        let all = out + &err;
        assert!(all.contains(shown), "{words:?}: {all}");
        assert!(all.contains("[2J"), "{words:?}: {all}");
        assert_printable(words[0], &all);
    }
}

/// The outcome of a run and the warning about another stored workspace.
#[test]
fn run_shows_stored_text_without_control_characters_or_extra_rows() {
    let ws = tmp_dir("untrusted_run");
    let mut stored = project(&ws, false);
    if let WorkEvent::ProjectCreated { project } = &mut stored {
        project.workspace = "elsewhere\u{1b}[2J\nW-99".into();
    }
    let mut pending = item(1, &[], VerificationPolicy::None);
    pending.id = "W-1\u{1b}[2J\nW-99".into();
    journal(&ws, vec![stored, run_started(None), created(pending)]);
    // The model has no answers, so the only attempt fails.
    let (_, out, err) = work(&ws, &["run", "demo"]);
    assert!(err.contains("'elsewhere [2J W-99'"), "{err}");
    assert!(out.contains("gescheitert: W-1 [2J W-99\n"), "{out}");
    assert_printable("run", &out);
    assert_printable("run", &err);
}

#[test]
fn json_listings_keep_the_stored_text() {
    let ws = tmp_dir("untrusted_json");
    journal_with_control_characters(&ws);
    let (_, out, _) = work(&ws, &["items", "demo", "--format", "json"]);
    let items: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        items[0]["title"],
        "Running\u{1b}[2J\u{9b}\r\nW-99\tcompleted"
    );
}

/// The plan `work run` shows for approval is written by a model.
#[test]
fn plan_review_shows_stored_text_without_control_characters_or_extra_rows() {
    let ws = tmp_dir("untrusted_plan");
    let mut plan = item(1, &[], VerificationPolicy::HumanApproval);
    plan.kind = WorkItemKind::Planning;
    let mut planned = item(2, &["W-1"], VerificationPolicy::None);
    planned.title = "Build\u{1b}[2J\nW-99".into();
    planned.acceptance_criteria = vec!["Done\u{7}\nW-99".into()];
    journal(
        &ws,
        vec![
            project(&ws, false),
            run_started(None),
            created(plan),
            created(planned),
            claimed(1, 1),
            finished(1, AttemptStatus::Succeeded),
            WorkEvent::WorkItemSubmittedForVerification {
                item: "W-1".into(),
                attempt: "A-1".into(),
                at_ms: 0,
            },
        ],
    );
    let (_, out, _) = work(&ws, &["run", "demo"]);
    assert!(out.contains("Build [2J W-99 ["), "{out}");
    assert!(out.contains("- Done  W-99\n"), "{out}");
    assert_printable("run", &out);
}
