//! `work run` / `work resume`: works a run off.

use std::io::Write;
use std::sync::Arc;

use agentkit::{ApproveFn, ExitCode, OutputFormat};

use crate::control::CONTROL_FILE;
use crate::event::WorkEvent;
use crate::executor::{AgentExecutor, CodingAgentExecutor};
use crate::model::{now_ms, CompletionReason, RunStatus};
use crate::recovery;
use crate::runner::{run_to_completion, RunnerConfig, WorkProgress};
use crate::store::{WorkStore, JOURNAL_FILE, LOCK_FILE, MIGRATION_BACKUP_PATTERN};

use super::flags::{
    dir_override_of, parse_flags_checked, parse_format, parse_opt, parse_parallel, workspace_of,
};
use super::project::{
    latest_run_id, project_dir, report_work_error, start_first_run, warn_workspace_mismatch,
    work_root,
};
use super::run_output::{print_plan_review, print_run_outcome, render_progress};
use super::run_trace::{mit_item, TracingExecutor};
use super::WorkCliDeps;

/// Provider for `work run/resume`: `--provider`, else `AGENTKIT_PROVIDER` (the
/// main CLI has loaded `.env` and `~/.agentkit/config.json` into the
/// environment before the `work` dispatch), else `auto`; checked like in the
/// main CLI ([`agentkit::demo::parse_provider`]), so project content never
/// silently goes to a provider nobody chose.
fn resolve_provider(flag: Option<String>, env: Option<String>) -> Result<String, String> {
    agentkit::demo::parse_provider(&flag.or(env).unwrap_or_else(|| "auto".to_string()))
}

/// Arbeitet einen Lauf ab: Store öffnen, erst `recovery::recover_all` (und
/// dessen Report melden), dann `runner::run_to_completion` mit einem
/// `CodingAgentExecutor`. Gilt für `run` UND `resume` — beide rufen diese
/// Funktion, `resume` ist nur ein anderer Name dafür (siehe `dispatch_with_io`).
pub(super) fn cmd_run(
    args: &[String],
    deps: &WorkCliDeps<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let flags = match parse_flags_checked(
        "run",
        args,
        &[
            "-w",
            "--workspace",
            "--dir",
            "--provider",
            "--max-steps",
            "--parallel",
            "--strategy",
            "--format",
            "--mode",
        ],
        &[
            "-y",
            "--yes",
            "--demo",
            "--steps",
            "--dry-run",
            "--force",
            "--no-project-instructions",
        ],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let Some(project_id) = flags.positionals.first().cloned() else {
        let _ = writeln!(
            err,
            "[FEHLER] Nutzung: agentkit work run <projekt-id> [optionen]"
        );
        return ExitCode::GeneralError;
    };
    // Nur zum Auffinden der Projekt-Wurzel — die tatsächliche
    // Ausführungs-Workspace ist die im Projekt PERSISTIERTE (siehe unten,
    // `project.workspace`), nicht dieser Flag-Wert: ein Vorhaben arbeitet
    // immer an dem Code-Workspace, für den es angelegt wurde, unabhängig
    // davon, von wo aus `work run` aufgerufen wird. Weichen beide voneinander
    // ab, warnt `warn_workspace_mismatch` weiter unten (Befund 3) — ehrlich,
    // ohne das Verhalten zu ändern.
    let locate_workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let demo = flags.has(&["--demo"]);
    // With `--demo` the provider is irrelevant: a bad flag or env value must
    // not stop the demo run.
    let provider = if demo {
        "demo".to_string()
    } else {
        match resolve_provider(
            flags.value(&["--provider"]),
            std::env::var("AGENTKIT_PROVIDER").ok(),
        ) {
            Ok(p) => p,
            Err(e) => {
                let _ = writeln!(err, "[FEHLER] {e}");
                return ExitCode::GeneralError;
            }
        }
    };
    let show_steps = flags.has(&["--steps"]);
    let mut yes = flags.has(&["-y", "--yes"]);
    // `--mode` wie beim Einzelagenten: `auto` = `-y`, `plan` = die Zerlegung
    // wartet vor der Umsetzung auf `work approve` (siehe
    // `ensure_reviewed_plan_item`). Ein Tippfehler bricht ab, statt still
    // ohne Halt loszuarbeiten.
    let mut plan_mode = false;
    if let Some(wert) = flags.value(&["--mode"]) {
        match agentkit::SessionMode::parse(&wert) {
            Some(agentkit::SessionMode::Plan) => plan_mode = true,
            Some(agentkit::SessionMode::Auto) => yes = true,
            Some(agentkit::SessionMode::Ask) => {}
            None => {
                let _ = writeln!(
                    err,
                    "[FEHLER] --mode '{wert}' unbekannt (nachfragen | auto | plan)."
                );
                return ExitCode::GeneralError;
            }
        }
    }
    // Befund 2 des Security-Reviews: `--dry-run` griff bei `work run` bisher
    // gar nicht — die Konstante `dry_run: false` unten wurde durch dieses
    // Feld ersetzt. `CodingAgentExecutor::execute` reicht den Wert an
    // `CodingAgentConfig::dry_run` durch, und `build_coding_agent` wendet die
    // Sperre (`ToolRegistry::dry_run_blocking(is_likely_destructive)`) auf
    // JEDE Registry an, auch die von `task`/`swarm` erzeugten
    // (`agent_framework_rs/CLAUDE.md` §„--dry-run"). Kein eigener Nachbau der
    // Heuristik hier nötig.
    let dry_run = flags.has(&["--dry-run"]);
    // Ein Work-Agent bekommt immer eine eigene Arbeitsanweisung, der Prosateil
    // der Projekt-Instruktionen erreicht ihn also ohnehin nicht. Die
    // LEITPLANKEN schon — und die Benchmark-Pipeline fährt SWE-bench über
    // genau diesen Pfad, in fremden Repos. Deshalb gibt es das Flag auch hier.
    let project_instructions = !flags.has(&["--no-project-instructions"]);
    let force = flags.has(&["--force"]);
    let format = parse_format(flags.value(&["--format"]));
    let max_steps_override = match parse_opt::<u32>(&flags, "--max-steps") {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    let parallel_override = match parse_parallel(&flags, "--parallel") {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "[FEHLER] {e}");
            return ExitCode::GeneralError;
        }
    };
    // Ausführungs-Strategie der Item-Agenten. Dieselbe Abbildung wie beim
    // Einzelagenten (`-s plan_execute`); ein unbekannter Wert fällt dort
    // bewusst auf ReAct zurück, statt den Lauf abzubrechen.
    let strategy = flags
        .value(&["--strategy"])
        .map(|s| agentkit::run_strategy_from_str(&s))
        .unwrap_or_default();
    // Nur-Planen setzt nichts um: ein Item-Agent damit käme nie zu
    // 'work_submit', jeder Versuch scheiterte. Das Zerlegen ist hier ohnehin
    // das Planungs-Item.
    if matches!(strategy, agentkit::RunStrategy::Planning(_)) {
        let _ = writeln!(
            err,
            "[FEHLER] --strategy planning setzt nichts um und taugt nicht für Work Items \
             (react | plan | plain | plan_execute)."
        );
        return ExitCode::GeneralError;
    }

    let root = work_root(&locate_workspace, dir_override.as_deref());
    let Some(dir) = project_dir(&root, &project_id, err) else {
        return ExitCode::GeneralError;
    };
    if !dir.exists() {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' nicht gefunden unter '{}'.",
            root.display()
        );
        return ExitCode::GeneralError;
    }
    // LLM before `WorkStore::open`: a configuration error returns here, before
    // the store (and its `work.lock`) is touched.
    let llm = match (deps.llm)(&provider, demo) {
        Ok(llm) => llm,
        Err(e) => {
            let _ = writeln!(err, "[ERROR] {e}");
            return ExitCode::ContextError;
        }
    };
    // Befund 1 des Code-Reviews: `--force` übernimmt eine zurückgebliebene
    // `work.lock` gewaltsam — der Ausweg, wenn ein früherer Prozess durch
    // `SIGKILL`/Absturz gestorben ist, ohne sie selbst zu entfernen. Kein
    // automatischer Lebendigkeits-Check (siehe `WorkStore::force_unlock`):
    // das bleibt eine bewusste, vom Bediener bestätigte Entscheidung.
    if force {
        if let Err(e) = WorkStore::force_unlock(&dir) {
            let _ = writeln!(err, "[FEHLER] Sperrdatei nicht entfernbar: {e}");
            return ExitCode::GeneralError;
        }
        let _ = writeln!(
            err,
            "[WARNUNG] --force: eine vorhandene Sperrdatei wurde entfernt — nur sicher, wenn \
             kein anderer 'agentkit work'-Prozess mehr auf diesem Projekt läuft."
        );
    }
    let store = match WorkStore::open(&dir) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };

    // Pflicht laut Runner-Doku: der Aufrufer erholt sich, BEVOR er
    // weiterläuft, damit er den Report anzeigen kann. `Recovered` ist
    // dasselbe `WorkProgress`-Vokabular wie der Rest des Fortschritts.
    let report = match recovery::recover_all(&store, now_ms()) {
        Ok(r) => r,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };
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
    for msg in recovery::recover_pending_promotions(&store, deps.graph.as_ref(), now_ms()) {
        render_progress(err, WorkProgress::Note(msg), show_steps);
    }

    let snapshot = store.snapshot();
    let Some(project) = snapshot.project.clone() else {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}': kein Projekt im Journal."
        );
        return ExitCode::GeneralError;
    };
    let run_id = match latest_run_id(&snapshot) {
        Some(id) => id,
        None => {
            // Befund 3 des Code-Reviews: `cmd_create` journalt
            // `ProjectCreated` und `RunStarted` GETRENNT — stirbt der
            // Prozess dazwischen, bleibt ein Projekt ohne Lauf zurück, und
            // `create` legt beim nächsten Aufruf wegen der Kollisionsprüfung
            // in `unique_project_id` immer ein NEUES Verzeichnis an, statt
            // dieses zu reparieren. `run`/`resume` erkennen das hier und
            // tragen 'R-1' nach demselben Muster wie `ensure_plan_item` nach
            // — mit einem Hinweis auf stderr, dass ihn nachgetragen wurde,
            // statt den Lauf für immer unbenutzbar zu lassen.
            let _ = writeln!(
                err,
                "[work] Hinweis: Projekt '{project_id}' hatte keinen Lauf (vermutlich ein \
                 Absturz zwischen 'ProjectCreated' und 'RunStarted') — Lauf 'R-1' wird nachgetragen."
            );
            if let Err(e) = start_first_run(
                &store,
                &project_id,
                &project.workspace,
                project.git_isolation,
            ) {
                report_work_error(err, &e);
                return ExitCode::GeneralError;
            }
            "R-1".to_string()
        }
    };

    warn_workspace_mismatch(err, &locate_workspace, &project.workspace);

    // A canceled run is final (`work cancel`); running it again would only
    // end in a misleading `blocked`.
    if snapshot.runs.get(&run_id).map(|r| r.status) == Some(RunStatus::Canceled) {
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' of project '{project_id}' was canceled and cannot be resumed."
        );
        return ExitCode::GeneralError;
    }

    if plan_mode {
        match crate::runner::ensure_reviewed_plan_item(&store, &run_id) {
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
                return ExitCode::GeneralError;
            }
        }
    }

    // Zweite, spätere Absicherung derselben Prüfung wie in `cmd_create`
    // (Phase 7, §19): das Projekt kann angelegt worden sein, während sein
    // Workspace noch ein Git-Repo war, das inzwischen entfernt/verschoben
    // wurde — auch dann eine klare deutsche Meldung statt eines
    // Git-Fehlers mitten im ersten Versuch.
    if project.git_isolation && !crate::git::is_repo(&project.workspace) {
        let _ = writeln!(
            err,
            "[FEHLER] Projekt '{project_id}' verlangt Git-Isolation, aber Workspace \
             '{}' liegt in keinem Git-Repository.",
            project.workspace
        );
        return ExitCode::GeneralError;
    }

    // Befund 1 der Handprobe (Ausgangsbranch nach hartem Prozessabbruch):
    // die eigentliche Reparatur läuft über `recovery::recover_git_branch`,
    // GENAU wie bei `recover_all`/`recover_pending_promotions` oben — hier
    // wird nur noch das Ergebnis auf stderr gerendert.
    match recovery::recover_git_branch(&store, &run_id) {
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
            let _ = writeln!(
                err,
                "[FEHLER] Repository steht auf Item-Branch '{current}' mit uncommitteten \
                 Änderungen (vermutlich ein Absturz mitten in einem Versuch) — kein \
                 automatischer Wechsel auf '{base}', das würde die Änderungen sonst \
                 stillschweigend mitnehmen. Prüfe den Stand ('git status' auf '{current}'), \
                 committe oder verwirf ihn manuell, und wechsle danach selbst zurück ('git \
                 checkout {base}')."
            );
            return ExitCode::GeneralError;
        }
        recovery::GitBranchRecovery::ForeignBranch { current, base } => {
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
            let _ = writeln!(
                err,
                "[FEHLER] Repository stand auf Item-Branch '{from}', der Zustand des \
                 Arbeitsbaums war nicht sicher feststellbar oder der Wechsel zurück auf \
                 Ausgangsbranch '{to}' ist unerwartet fehlgeschlagen: {error}. Prüfe den Stand \
                 manuell ('git status'), bevor der Lauf fortgesetzt wird."
            );
            return ExitCode::GeneralError;
        }
    }

    // `--max-steps` und `--parallel` überschreiben das PERSISTIERTE Budget für
    // diesen und die folgenden Läufe: `run_to_completion` liest das Budget aus
    // dem Store, nicht aus einem Parameter dieser Funktion. Journalt trotzdem
    // als `BudgetUpdated` statt nur im Speicher zu gelten — damit ein späterer
    // 'status' erklärt, mit welchem Budget der Lauf tatsächlich gearbeitet
    // hat. Ein zweites `ProjectCreated` (wie früher) scheidet aus:
    // `state::apply` lehnt es jetzt ab, das Vorhaben ist schon angelegt.
    let mut budget = project.budget.clone();
    if let Some(v) = max_steps_override {
        budget.max_steps_per_attempt = v;
    }
    if let Some(v) = parallel_override {
        budget.max_parallel_agents = v;
    }
    if budget != project.budget {
        if let Err(e) = store.submit(WorkEvent::BudgetUpdated {
            budget: budget.clone(),
            at_ms: now_ms(),
        }) {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    }

    let approve: ApproveFn = if yes {
        Arc::new(|_: &str| true)
    } else if budget.max_parallel_agents > 1 {
        // Mehrere Agenten fragen gleichzeitig nach einer Freigabe — eine
        // Rückfrage zur Zeit, sonst überlagern sie sich auf dem Terminal und
        // eine Antwort landete bei der falschen Frage.
        let ask = deps.approve.clone();
        let one_at_a_time = std::sync::Mutex::new(());
        Arc::new(move |command: &str| {
            let _turn = one_at_a_time
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ask(command)
        })
    } else {
        deps.approve.clone()
    };
    let single_agent_executor = CodingAgentExecutor {
        llm,
        approve,
        extra_tools: deps.extra_tools.clone(),
        cancel: deps.cancel.clone(),
        dry_run,
        shell_timeout: 120,
        project_instructions,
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
        strategy,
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
    let runner_cfg = RunnerConfig {
        agent_id: "worker-1".to_string(),
        lease_secs: 600,
        heartbeat_secs: 30,
        workspace: project.workspace.clone(),
        graph: deps.graph.clone(),
    };

    let executor: Box<dyn AgentExecutor> = match &deps.trace {
        Some(trace) => Box::new(TracingExecutor {
            executor,
            trace: trace.clone(),
        }),
        None => executor,
    };
    let outcome = run_to_completion(
        &store,
        &run_id,
        executor.as_ref(),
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
            render_progress(err, p, show_steps)
        },
    );

    match outcome {
        Ok(res) => {
            let success = res.reason == CompletionReason::AllItemsDone;
            print_run_outcome(out, format, &res);
            if format == OutputFormat::Text {
                print_plan_review(out, &store.snapshot(), &run_id, &project_id);
            }
            if success {
                ExitCode::Success
            } else {
                ExitCode::GeneralError
            }
        }
        Err(e) => {
            report_work_error(err, &e);
            ExitCode::GeneralError
        }
    }
}
