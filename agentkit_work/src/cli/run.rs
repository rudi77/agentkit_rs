//! `work run` / `work resume`: works a run off.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentkit::{printable_line, ApproveFn, ExitCode, Llm, OutputFormat};

use crate::control::CONTROL_FILE;
use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::executor::{AgentExecutor, CodingAgentExecutor};
use crate::model::{now_ms, CompletionReason, RunId, RunStatus, WorkBudget, WorkProject};
use crate::recovery;
use crate::runner::{run_to_completion, RunOutcome, RunnerConfig, WorkProgress};
use crate::store::{WorkStore, JOURNAL_FILE, LOCK_FILE, MIGRATION_BACKUP_PATTERN};

use super::display::indented;
use super::notice::{NoticeHooks, WorkNotices};
use super::project::{
    latest_run_id, project_dir, report_work_error, start_first_run, warn_workspace_mismatch,
    work_root,
};
use super::run_options::{parse_run_options, RunOptions};
use super::run_output::{print_plan_review, print_run_outcome, render_progress};
use super::run_trace::{mit_item, TracingExecutor};
use super::WorkCliDeps;

/// The run being worked on, once its project is open and recovered.
struct OpenRun<'a> {
    options: &'a RunOptions,
    deps: &'a WorkCliDeps<'a>,
    store: Arc<WorkStore>,
    project: WorkProject,
    run_id: RunId,
}

/// Arbeitet einen Lauf ab: Store öffnen, erst `recovery::recover_all` (und
/// dessen Report melden), dann `runner::run_to_completion` mit einem
/// `CodingAgentExecutor`. Gilt für `run` UND `resume` — beide rufen diese
/// Funktion, `resume` ist nur ein anderer Name dafür (siehe `dispatch_with_io`).
pub(super) fn cmd_run(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    notices: Option<&WorkNotices<'_>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    run_project(args, deps, notices, out, err).unwrap_or_else(|refused| refused)
}

/// The steps of `work run` in their binding order: nothing is locked before
/// the options, the project and the LLM are known, and nothing is worked on
/// before recovery. `Err` is the exit code of a step that has reported why it
/// stops.
fn run_project(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    notices: Option<&WorkNotices<'_>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<ExitCode, ExitCode> {
    let options = parse_run_options(args, err)?;
    let dir = existing_project_dir(&options, err)?;
    let llm = build_llm(&options, deps, err)?;
    if options.force {
        force_unlock(&dir, err)?;
    }
    let store = open_store(&dir, err)?;
    recover_items(&store, &options, deps, err)?;
    let run = open_run(&options, deps, store, err)?;
    if options.plan_mode {
        hold_for_plan_review(&run, err)?;
    }
    require_git_repository(&run.project, &options.project_id, err)?;
    restore_base_branch(&run, err)?;
    let budget = apply_budget_overrides(&run, err)?;
    let approve = approval(&run, budget.max_parallel_agents);
    let executor = build_executor(&run, llm, approve);
    let notices = NoticeHooks::start(notices, &run.project, &run.run_id);
    let outcome = work_off(&run, executor.as_ref(), &notices, err);
    let canceled = matches!(&outcome, Ok(o) if o.reason == CompletionReason::Canceled);
    let code = match outcome {
        Ok(outcome) => Ok(report_outcome(&run, &outcome, out)),
        Err(e) => Err(refuse_with(err, &e)),
    };
    // Releases the project lock: whoever reacts to the notice must not find
    // the project locked by a slow hook.
    drop(run);
    notices.finish(canceled);
    code
}

fn refuse_with(err: &mut dyn Write, e: &WorkError) -> ExitCode {
    report_work_error(err, e);
    ExitCode::GeneralError
}

fn existing_project_dir(options: &RunOptions, err: &mut dyn Write) -> Result<PathBuf, ExitCode> {
    let project_id = &options.project_id;
    let root = work_root(&options.locate_workspace, options.dir_override.as_deref());
    let Some(dir) = project_dir(&root, project_id, err) else {
        return Err(ExitCode::GeneralError);
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return Err(ExitCode::GeneralError);
    }
    Ok(dir)
}

/// LLM before `WorkStore::open`: a configuration error returns here, before
/// the store (and its `work.lock`) is touched.
fn build_llm(
    options: &RunOptions,
    deps: &WorkCliDeps<'_>,
    err: &mut dyn Write,
) -> Result<Arc<dyn Llm>, ExitCode> {
    (deps.llm)(&options.provider, options.demo).map_err(|e| {
        let _ = writeln!(err, "[ERROR] {e}");
        ExitCode::ContextError
    })
}

/// Befund 1 des Code-Reviews: `--force` übernimmt eine zurückgebliebene
/// `work.lock` gewaltsam — der Ausweg, wenn ein früherer Prozess durch
/// `SIGKILL`/Absturz gestorben ist, ohne sie selbst zu entfernen. Kein
/// automatischer Lebendigkeits-Check (siehe `WorkStore::force_unlock`):
/// das bleibt eine bewusste, vom Bediener bestätigte Entscheidung.
fn force_unlock(dir: &Path, err: &mut dyn Write) -> Result<(), ExitCode> {
    if let Err(e) = WorkStore::force_unlock(dir) {
        let _ = writeln!(err, "[FEHLER] Sperrdatei nicht entfernbar: {e}");
        return Err(ExitCode::GeneralError);
    }
    let _ = writeln!(
        err,
        "[WARNUNG] --force: eine vorhandene Sperrdatei wurde entfernt — nur sicher, wenn \
         kein anderer 'agentkit work'-Prozess mehr auf diesem Projekt läuft."
    );
    Ok(())
}

fn open_store(dir: &Path, err: &mut dyn Write) -> Result<Arc<WorkStore>, ExitCode> {
    WorkStore::open(dir)
        .map(Arc::new)
        .map_err(|e| refuse_with(err, &e))
}

/// Cleans up after a crashed run and reports what it found.
fn recover_items(
    store: &WorkStore,
    options: &RunOptions,
    deps: &WorkCliDeps<'_>,
    err: &mut dyn Write,
) -> Result<(), ExitCode> {
    let show_steps = options.show_steps;
    // Pflicht laut Runner-Doku: der Aufrufer erholt sich, BEVOR er
    // weiterläuft, damit er den Report anzeigen kann. `Recovered` ist
    // dasselbe `WorkProgress`-Vokabular wie der Rest des Fortschritts.
    let report = recovery::recover_all(store, now_ms()).map_err(|e| refuse_with(err, &e))?;
    render_progress(
        err,
        WorkProgress::Recovered {
            released: report.released_items.len(),
        },
        show_steps,
    );
    for note in report.notes {
        render_progress(err, WorkProgress::Note(note), show_steps);
    }
    // Zweite, vom Lease unabhängige Recovery-Lücke (Phase 5b, §11): Items mit
    // bestandener Verifikation, deren Claims noch nicht promotet sind (Absturz
    // zwischen `WorkItemCompleted` und `ClaimsPromoted`, oder ein vorheriger
    // Promotionsversuch, der am Gateway gescheitert ist). Ohne Gateway ein No-Op.
    for msg in recovery::recover_pending_promotions(store, deps.graph.as_ref(), now_ms()) {
        render_progress(err, WorkProgress::Note(msg), show_steps);
    }
    Ok(())
}

/// Finds project and run in the journal and refuses a canceled run.
fn open_run<'a>(
    options: &'a RunOptions,
    deps: &'a WorkCliDeps<'a>,
    store: Arc<WorkStore>,
    err: &mut dyn Write,
) -> Result<OpenRun<'a>, ExitCode> {
    let project_id = &options.project_id;
    let snapshot = store.snapshot();
    let Some(project) = snapshot.project.clone() else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return Err(ExitCode::GeneralError);
    };
    let run_id = match latest_run_id(&snapshot) {
        Some(id) => id,
        None => add_missing_run(&store, project_id, &project, err)?,
    };

    warn_workspace_mismatch(err, &options.locate_workspace, &project.workspace);

    // A canceled run is final (`work cancel`); running it again would only
    // end in a misleading `blocked`.
    if snapshot.runs.get(&run_id).map(|r| r.status) == Some(RunStatus::Canceled) {
        let run_id = printable_line(&run_id);
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' of project '{project_id}' was canceled and cannot be resumed."
        );
        return Err(ExitCode::GeneralError);
    }
    Ok(OpenRun {
        options,
        deps,
        store,
        project,
        run_id,
    })
}

/// Befund 3 des Code-Reviews: `cmd_create` journalt
/// `ProjectCreated` und `RunStarted` GETRENNT — stirbt der
/// Prozess dazwischen, bleibt ein Projekt ohne Lauf zurück, und
/// `create` legt beim nächsten Aufruf wegen der Kollisionsprüfung
/// in `unique_project_id` immer ein NEUES Verzeichnis an, statt
/// dieses zu reparieren. `run`/`resume` erkennen das hier und
/// tragen 'R-1' nach demselben Muster wie `ensure_plan_item` nach
/// — mit einem Hinweis auf stderr, dass ihn nachgetragen wurde,
/// statt den Lauf für immer unbenutzbar zu lassen.
fn add_missing_run(
    store: &WorkStore,
    project_id: &str,
    project: &WorkProject,
    err: &mut dyn Write,
) -> Result<RunId, ExitCode> {
    let _ = writeln!(
        err,
        "[work] Hinweis: Projekt '{project_id}' hatte keinen Lauf (vermutlich ein \
         Absturz zwischen 'ProjectCreated' und 'RunStarted') — Lauf 'R-1' wird nachgetragen."
    );
    if let Err(e) = start_first_run(store, project_id, &project.workspace, project.git_isolation) {
        report_work_error(err, &e);
        return Err(ExitCode::GeneralError);
    }
    Ok("R-1".to_string())
}

/// `--mode plan`: the plan of a new run waits for approval.
fn hold_for_plan_review(run: &OpenRun<'_>, err: &mut dyn Write) -> Result<(), ExitCode> {
    let project_id = &run.options.project_id;
    match crate::runner::ensure_reviewed_plan_item(&run.store, &run.run_id) {
        Ok(Some(_)) => {}
        // Schon zerlegt: die Policy des bestehenden Planungs-Items steht
        // im Journal und lässt sich nicht nachträglich ändern.
        Ok(None) => {
            let _ = writeln!(
                err,
                "[work] Hinweis: --mode plan wirkt nur beim ersten Lauf — '{project_id}' \
                 ist schon zerlegt."
            );
        }
        Err(e) => {
            report_work_error(err, &e);
            return Err(ExitCode::GeneralError);
        }
    }
    Ok(())
}

/// Zweite, spätere Absicherung derselben Prüfung wie in `cmd_create`
/// (Phase 7, §19): das Projekt kann angelegt worden sein, während sein
/// Workspace noch ein Git-Repo war, das inzwischen entfernt/verschoben
/// wurde — auch dann eine klare deutsche Meldung statt eines
/// Git-Fehlers mitten im ersten Versuch.
fn require_git_repository(
    project: &WorkProject,
    project_id: &str,
    err: &mut dyn Write,
) -> Result<(), ExitCode> {
    if project.git_isolation && !crate::git::is_repo(&project.workspace) {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' verlangt Git-Isolation, aber Workspace \
             '{}' liegt in keinem Git-Repository.",
            printable_line(&project.workspace)
        );
        return Err(ExitCode::GeneralError);
    }
    Ok(())
}

/// Befund 1 der Handprobe (Ausgangsbranch nach hartem Prozessabbruch):
/// die eigentliche Reparatur läuft über `recovery::recover_git_branch`,
/// GENAU wie bei `recover_all`/`recover_pending_promotions` oben — hier
/// wird nur noch das Ergebnis auf stderr gerendert.
fn restore_base_branch(run: &OpenRun<'_>, err: &mut dyn Write) -> Result<(), ExitCode> {
    match recovery::recover_git_branch(&run.store, &run.run_id) {
        recovery::GitBranchRecovery::Inactive | recovery::GitBranchRecovery::AlreadyOnBase => {}
        recovery::GitBranchRecovery::Restored { from, to } => {
            let _ = writeln!(
                err,
                "[work] Repository stand auf Item-Branch '{from}' (vermutlich ein abgestürzter \
                 Lauf) — zurück auf Ausgangsbranch '{to}' gewechselt."
            );
        }
        // Befund des Code-Reviews: ein SIGKILL committet nie (das übernimmt
        // erst `record_success`), uncommittete Änderungen auf dem Item-Branch
        // sind also der REGELFALL nach einem Absturz, nicht die Ausnahme.
        // Ein Checkout hätte sie — sofern sie mit dem Ausgangsbranch nicht
        // kollidieren — klaglos MIT auf den Ausgangsbranch genommen: kein
        // Datenverlust, aber eine stille Verschiebung außerhalb des
        // Item-Branches, dem die Provenance sie zuordnet. Deshalb hier ein
        // harter Abbruch statt eines automatischen Wechsels.
        recovery::GitBranchRecovery::DirtyWorkingTree { current, base } => {
            let base = printable_line(&base);
            let _ = writeln!(
                err,
                "[FEHLER] Repository steht auf Item-Branch '{current}' mit uncommitteten \
                 Änderungen (vermutlich ein Absturz mitten in einem Versuch) — kein \
                 automatischer Wechsel auf '{base}', das würde die Änderungen sonst \
                 stillschweigend mitnehmen. Prüfe den Stand ('git status' auf '{current}'), \
                 committe oder verwirf ihn manuell, und wechsle danach selbst zurück ('git \
                 checkout {base}')."
            );
            return Err(ExitCode::GeneralError);
        }
        recovery::GitBranchRecovery::ForeignBranch { current, base } => {
            let base = printable_line(&base);
            let _ = writeln!(
                err,
                "[WARNUNG] Repository steht auf Branch '{current}', nicht auf dem \
                 Ausgangsbranch '{base}' dieses Laufs — der Lauf wird auf '{current}' \
                 fortgesetzt, statt automatisch zurückzuwechseln."
            );
        }
        recovery::GitBranchRecovery::BranchLookupFailed { base: _, error } => {
            let _ = writeln!(
                err,
                "[WARNUNG] aktueller Branch nicht ermittelbar ({error}) — der Lauf wird \
                 unverändert fortgesetzt."
            );
        }
        recovery::GitBranchRecovery::RestoreFailed { from, to, error } => {
            let (to, error) = (printable_line(&to), indented(&error));
            let _ = writeln!(
                err,
                "[FEHLER] Repository stand auf Item-Branch '{from}', der Zustand des \
                 Arbeitsbaums war nicht sicher feststellbar oder der Wechsel zurück auf \
                 Ausgangsbranch '{to}' ist unerwartet fehlgeschlagen: {error}. Prüfe den Stand \
                 manuell ('git status'), bevor der Lauf fortgesetzt wird."
            );
            return Err(ExitCode::GeneralError);
        }
    }
    Ok(())
}

/// `--max-steps` und `--parallel` überschreiben das PERSISTIERTE Budget für
/// diesen und die folgenden Läufe: `run_to_completion` liest das Budget aus
/// dem Store, nicht aus einem Parameter dieser Funktion. Journalt trotzdem
/// als `BudgetUpdated` statt nur im Speicher zu gelten — damit ein späterer
/// 'status' erklärt, mit welchem Budget der Lauf tatsächlich gearbeitet
/// hat. Ein zweites `ProjectCreated` (wie früher) scheidet aus:
/// `state::apply` lehnt es jetzt ab, das Vorhaben ist schon angelegt.
fn apply_budget_overrides(run: &OpenRun<'_>, err: &mut dyn Write) -> Result<WorkBudget, ExitCode> {
    let mut budget = run.project.budget.clone();
    if let Some(v) = run.options.max_steps_override {
        budget.max_steps_per_attempt = v;
    }
    if let Some(v) = run.options.parallel_override {
        budget.max_parallel_agents = v;
    }
    if budget != run.project.budget {
        if let Err(e) = run.store.submit(WorkEvent::BudgetUpdated {
            budget: budget.clone(),
            at_ms: now_ms(),
        }) {
            report_work_error(err, &e);
            return Err(ExitCode::GeneralError);
        }
    }
    Ok(budget)
}

/// Who answers when an item agent wants to run a shell command.
fn approval(run: &OpenRun<'_>, max_parallel_agents: u32) -> ApproveFn {
    if run.options.yes {
        Arc::new(|_: &str| true)
    } else if max_parallel_agents > 1 {
        // Mehrere Agenten fragen gleichzeitig nach einer Freigabe — eine
        // Rückfrage zur Zeit, sonst überlagern sie sich auf dem Terminal und
        // eine Antwort landete bei der falschen Frage.
        let ask = run.deps.approve.clone();
        let one_at_a_time = std::sync::Mutex::new(());
        Arc::new(move |command: &str| {
            let _turn = one_at_a_time
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ask(command)
        })
    } else {
        run.deps.approve.clone()
    }
}

/// The executor that `run_to_completion` hands each attempt to.
fn build_executor(
    run: &OpenRun<'_>,
    llm: Arc<dyn Llm>,
    approve: ApproveFn,
) -> Box<dyn AgentExecutor> {
    let OpenRun { options, deps, .. } = run;
    let single_agent_executor = CodingAgentExecutor {
        llm,
        approve,
        extra_tools: deps.extra_tools.clone(),
        cancel: deps.cancel.clone(),
        dry_run: options.dry_run,
        shell_timeout: 120,
        project_instructions: options.project_instructions,
        system_extra: deps.system_extra.clone(),
        agent_setup: deps.agent_setup.clone(),
        // Journal und Sperre liegen im Workspace des Agenten — ohne diese
        // Sperre könnte ein Item-Agent sie mit `write_file`/`edit_file`
        // überschreiben und so fremde Items, Läufe oder das Budget ändern.
        // Als bloße Dateinamen, damit die Sperre unabhängig davon greift, wie
        // das Modell den Pfad schreibt (`a/../.agentkit/…`).
        protect_paths: deps
            .protect_paths
            .iter()
            .cloned()
            .chain(
                [
                    JOURNAL_FILE,
                    LOCK_FILE,
                    CONTROL_FILE,
                    MIGRATION_BACKUP_PATTERN,
                ]
                .iter()
                .map(|name| name.to_string()),
            )
            .collect(),
        allow_read: deps.allow_read.clone(),
        strategy: options.strategy,
    };
    // Ohne `build_executor` (kein Frontend mit Schwarm-Fähigkeit, z. B. die
    // Tests dieses Crates) läuft der Lauf exakt wie vor Phase 6 — der
    // Einzelagenten-Executor unverändert. Mit `build_executor` entscheidet
    // der von dort gebaute Dispatcher je Versuch anhand von
    // `pkg.item.executor`, ob ein Schwarm oder der Einzelagent läuft.
    let executor: Box<dyn AgentExecutor> = match &deps.build_executor {
        Some(build) => build(single_agent_executor),
        None => Box::new(single_agent_executor),
    };
    match &deps.trace {
        Some(trace) => Box::new(TracingExecutor {
            executor,
            trace: trace.clone(),
        }),
        None => executor,
    }
}

/// Runs the coordinator loop until the run is done or stops.
fn work_off(
    run: &OpenRun<'_>,
    executor: &dyn AgentExecutor,
    notices: &NoticeHooks,
    err: &mut dyn Write,
) -> Result<RunOutcome, WorkError> {
    let OpenRun { options, deps, .. } = run;
    let runner_cfg = RunnerConfig {
        agent_id: "worker-1".to_string(),
        lease_secs: 600,
        heartbeat_secs: 30,
        workspace: run.project.workspace.clone(),
        graph: deps.graph.clone(),
    };
    run_to_completion(
        &run.store,
        &run.run_id,
        executor,
        &runner_cfg,
        &deps.cancel,
        &mut |p| {
            // Reviews run after the attempt. Only the runner knows which
            // item and attempt to attach to the reviewer's events.
            if let (
                Some(trace),
                WorkProgress::Agent {
                    item,
                    attempt,
                    event,
                },
            ) = (&deps.trace, &p)
            {
                if event.source.split('/').next() == Some(crate::runner::PEER_REVIEW_SOURCE) {
                    trace.write_event(&mit_item(event, &format!("{item}#{attempt}")));
                }
            }
            if let WorkProgress::NeedsPerson {
                reason,
                items,
                text,
            } = &p
            {
                notices.send(*reason, items, text);
            }
            render_progress(err, p, options.show_steps)
        },
    )
}

/// Prints the outcome; only a run with all items done is a success.
fn report_outcome(run: &OpenRun<'_>, res: &RunOutcome, out: &mut dyn Write) -> ExitCode {
    let options = run.options;
    print_run_outcome(out, options.format, res);
    if options.format == OutputFormat::Text {
        print_plan_review(out, &run.store.snapshot(), &run.run_id, &options.project_id);
    }
    if res.reason == CompletionReason::AllItemsDone {
        ExitCode::Success
    } else {
        ExitCode::GeneralError
    }
}
