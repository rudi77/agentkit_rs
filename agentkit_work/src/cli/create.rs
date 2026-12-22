//! `work create` and `work add-items`: a new project, and items from a JSON file.

use std::fs;
use std::io::Write;

use agentkit::{printable_line, ExitCode, OutputFormat};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::model::{
    id_order, now_ms, slug, ExecutorKind, ProjectStatus, RunStatus, VerificationPolicy, WorkBudget,
    WorkItem, WorkItemKind, WorkItemStatus, WorkProject,
};
use crate::state::WorkState;
use crate::store::WorkStore;

use super::display::run_status_str;
use super::flags::{
    apply_budget_flags, dir_override_of, parse_flags_checked, parse_format, workspace_of,
};
use super::project::{
    canonical_or_raw, first_run_started, latest_run_id, open_project, report_work_error,
    reserve_project_dir, start_first_run, work_root,
};

const ITEM_KINDS_HELP: &str =
    "discovery, analysis, planning, implementation, test, review, documentation";

fn parse_item_kind(s: &str) -> Option<WorkItemKind> {
    serde_json::from_value(Value::String(s.to_string())).ok()
}

pub(super) fn cmd_create(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "create",
        args,
        &[
            "--title",
            "--objective",
            "-w",
            "--workspace",
            "--dir",
            "--max-wall-time",
            "--max-items",
            "--max-attempts",
            "--max-steps",
            "--max-parallel",
            "--retry-backoff",
            "--max-tokens",
            "--max-model-calls",
            "--max-tool-calls",
            "--items",
            "--verify-command",
            "--format",
        ],
        &["--git-isolation"],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };

    let Some(title) = flags.value(&["--title"]).filter(|t| !t.trim().is_empty()) else {
        let _ = writeln!(err, "[FEHLER] --title ist erforderlich.");
        return ExitCode::GeneralError;
    };
    let Some(objective) = flags
        .value(&["--objective"])
        .filter(|o| !o.trim().is_empty())
    else {
        let _ = writeln!(err, "[FEHLER] --objective ist erforderlich.");
        return ExitCode::GeneralError;
    };
    let invoked_workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let format = parse_format(flags.value(&["--format"]));

    let mut budget = WorkBudget::default();
    if let Err(e) = apply_budget_flags(&flags, &mut budget) {
        let _ = writeln!(err, "[FEHLER] {e}");
        return ExitCode::GeneralError;
    }

    // Befund 5 (Handprobe): `project.workspace` speichert immer den
    // KANONISIERTEN, absoluten Pfad — nie den rohen (oft relativen)
    // Aufrufwert. `-w .` speicherte früher wörtlich den String "." und löste
    // sich zur Laufzeit relativ zum JEWEILIGEN Arbeitsverzeichnis auf: wurde
    // das Projektverzeichnis verschoben oder von woanders gestartet, arbeitete
    // der Agent lautlos in einem ANDEREN Verzeichnis — und
    // `warn_workspace_mismatch` konnte nie feuern, weil beide Seiten denselben
    // relativen String identisch auflösten. `work_root` (für die Wahl des
    // Projektverzeichnisses selbst) bleibt bewusst am ROHEN `invoked_workspace`
    // hängen, nicht am kanonisierten: er beschreibt "wo suchen", nicht
    // "wo arbeiten".
    let workspace = canonical_or_raw(&invoked_workspace);

    let git_isolation = flags.has(&["--git-isolation"]);
    // Ablehnen, BEVOR überhaupt ein Projektverzeichnis entsteht (Phase 7,
    // §19): ein Vorhaben außerhalb eines Git-Repos soll eine klare deutsche
    // Meldung bekommen, nicht erst beim ersten 'run' auf einen kryptischen
    // Git-Fehler laufen ("fatal: not a git repository").
    if git_isolation && !crate::git::is_repo(&workspace) {
        let _ = writeln!(
            err,
            "[FEHLER] --git-isolation verlangt ein Git-Repository, aber '{workspace}' liegt in \
             keinem (kein 'git rev-parse --is-inside-work-tree'). Lege das Vorhaben ohne \
             --git-isolation an, oder initialisiere zuerst ein Repository ('git init')."
        );
        return ExitCode::GeneralError;
    }
    // Ebenfalls VOR dem Anlegen: ohne ausgecheckten Branch gibt es keinen
    // Ausgangsbranch, in den die Item-Branches am Ende gemergt würden (siehe
    // `runner::run_to_completion`, das dieselbe Lage beim Start jedes Laufs
    // ablehnt) — besser hier sagen als erst beim ersten 'run'.
    if git_isolation && crate::git::current_branch(&workspace).as_deref() == Ok("HEAD") {
        let _ = writeln!(
            err,
            "[FEHLER] --git-isolation braucht einen ausgecheckten Branch, '{workspace}' steht \
             aber auf einem losgelösten HEAD. Wechsle auf einen Branch ('git switch <branch>' \
             oder 'git switch -c <neuer-branch>') und lege das Vorhaben dann an."
        );
        return ExitCode::GeneralError;
    }

    let root = work_root(&invoked_workspace, dir_override.as_deref());
    let mut project = WorkProject {
        id: slug(&title),
        title: title.clone(),
        objective: objective.clone(),
        workspace: workspace.clone(),
        status: ProjectStatus::Active,
        created_at_ms: now_ms(),
        budget,
        git_isolation,
    };
    // Everything is validated on a state in memory first. The ID is preliminary
    // there: the items do not depend on it.
    let preliminary = [
        WorkEvent::ProjectCreated {
            project: project.clone(),
        },
        first_run_started(&project.id, &workspace, git_isolation),
    ];
    let mut planned = WorkState::default();
    let valid = preliminary
        .iter()
        .try_for_each(|event| planned.apply(event));
    if let Err(e) = valid {
        report_work_error(err, &e);
        return ExitCode::GeneralError;
    }

    // For items without their own 'verification'.
    let default_policy = match flags.value(&["--verify-command"]) {
        Some(cmd) if !cmd.trim().is_empty() => VerificationPolicy::AutomatedTests {
            command: cmd.trim().to_string(),
        },
        _ => VerificationPolicy::None,
    };
    let mut items = Vec::new();
    if let Some(items_path) = flags.value(&["--items"]) {
        match plan_items_file(
            planned,
            "R-1",
            &items_path,
            &default_policy,
            "--max-items N",
        ) {
            Ok(planned_items) => items = planned_items,
            Err(msg) => {
                let _ = writeln!(err, "[ERROR] {msg}");
                return ExitCode::GeneralError;
            }
        }
    }

    // Only now does the project directory come into being: a refused items file
    // must not leave an empty project that takes the ID from the corrected call.
    let written = reserve_project_dir(&root, &title).and_then(|(id, dir)| {
        project.id = id.clone();
        let store = WorkStore::open(&dir)?;
        store.submit(WorkEvent::ProjectCreated { project })?;
        // The directory can have created the workspace, so the revision is read
        // (again) here.
        start_first_run(&store, &id, &workspace, git_isolation)?;
        submit_all(&store, items)?;
        Ok((id, dir))
    });
    let (project_id, dir) = match written {
        Ok(created) => created,
        Err(e) => {
            report_work_error(err, &e);
            return ExitCode::GeneralError;
        }
    };

    match format {
        OutputFormat::Json => {
            let doc = json!({
                "project_id": project_id,
                "run_id": "R-1",
                "dir": dir.display().to_string(),
            });
            let _ = writeln!(out, "{doc}");
        }
        OutputFormat::Text => {
            let _ = writeln!(out, "{project_id}");
        }
    }
    ExitCode::Success
}

#[derive(Deserialize)]
struct ItemFileEntry {
    title: String,
    description: String,
    kind: String,
    #[serde(default)]
    priority: Option<u8>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    acceptance_criteria: Vec<String>,
    #[serde(default)]
    required_role: Option<String>,
    #[serde(default)]
    verification: Option<VerificationField>,
    #[serde(default)]
    executor: Option<ExecutorField>,
}

/// Wire form of the `verification` field of the `--items` file: a name
/// (`"none"`, `"human_approval"`, `"independent_agent"`, `"peer_review"`),
/// `{"automated_tests": "<command>"}` or `{"composite": [<check>, …]}`. A
/// hand-written form instead of deserializing against the derived
/// representation of [`VerificationPolicy`] (which nests `AutomatedTests` as
/// `{"automated_tests": {"command": "…"}}`): the items file is a user
/// interface (documented in the help text), the journal format an internal
/// representation; the two may diverge.
///
/// `deny_unknown_fields`: an object that names more than one form, e.g.
/// `{"automated_tests": "…", "composite": […]}`, is an error. Untagged, it
/// would otherwise match the first variant and silently drop the rest.
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum VerificationField {
    Simple(String),
    AutomatedTests { automated_tests: String },
    Composite { composite: Vec<VerificationField> },
}

/// Wandelt das optionale `verification`-Feld eines Items in eine
/// [`VerificationPolicy`] — `None` (kein Feld angegeben) übernimmt
/// `fallback` (aus `--verify-command`, sonst `VerificationPolicy::None`):
/// „ohne eigene Angabe" (siehe Hilfetext) heißt wörtlich, dass das Feld ganz
/// fehlt, nicht, dass es explizit `\"none\"` trägt.
fn resolve_verification_policy(
    field: Option<VerificationField>,
    fallback: &VerificationPolicy,
) -> Result<VerificationPolicy, String> {
    match field {
        None => Ok(fallback.clone()),
        Some(VerificationField::Simple(s)) if s == "none" => Ok(VerificationPolicy::None),
        Some(VerificationField::Simple(s)) if s == "human_approval" => {
            Ok(VerificationPolicy::HumanApproval)
        }
        Some(VerificationField::Simple(s)) if s == "independent_agent" => {
            Ok(VerificationPolicy::IndependentAgent)
        }
        Some(VerificationField::Simple(s)) if s == "peer_review" => {
            Ok(VerificationPolicy::PeerReview)
        }
        Some(VerificationField::Simple(s)) => Err(format!(
            "unknown value for 'verification': '{s}'; allowed: \"none\", \
             {{\"automated_tests\": \"<command>\"}}, \"human_approval\", \
             \"independent_agent\", \"peer_review\", {{\"composite\": [<check>, ...]}}"
        )),
        Some(VerificationField::Composite { composite }) => {
            let mut checks = Vec::with_capacity(composite.len());
            for member in composite {
                if matches!(member, VerificationField::Composite { .. }) {
                    return Err("'verification.composite' cannot be nested".to_string());
                }
                checks.push(resolve_verification_policy(Some(member), fallback)?);
            }
            let policy = VerificationPolicy::Composite(checks);
            policy
                .validate()
                .map_err(|e| format!("'verification': {e}"))?;
            Ok(policy)
        }
        Some(VerificationField::AutomatedTests { automated_tests }) => {
            let command = automated_tests.trim();
            if command.is_empty() {
                return Err("'verification.automated_tests' darf nicht leer sein".to_string());
            }
            Ok(VerificationPolicy::AutomatedTests {
                command: command.to_string(),
            })
        }
    }
}

/// Wire-Form des `executor`-Feldes der `--items`-Datei (Phase 6, §13):
/// `"single_agent"` oder `{"swarm": "<vorlage>"}` — bewusst FLACH
/// (`{"swarm": "review"}`, nicht `{"swarm": {"template": "review"}}`), anders
/// als die interne Journal-Repräsentation von [`crate::model::ExecutorKind`]:
/// dieselbe Trennung „Nutzerschnittstelle vs. interne Repräsentation" wie bei
/// [`VerificationField`].
#[derive(Deserialize)]
#[serde(untagged)]
enum ExecutorField {
    Simple(String),
    Swarm { swarm: String },
}

/// Wandelt das optionale `executor`-Feld eines Items in ein [`ExecutorKind`] —
/// `None` (kein Feld angegeben) heißt `ExecutorKind::SingleAgent`, wie schon
/// vor Phase 6. Der Vorlagenname selbst wird hier NICHT geprüft (welche
/// Vorlagen es gibt, weiß nur das Frontend, siehe `ExecutorKind`-Doku) — nur
/// die Wire-Form muss stimmen.
fn resolve_executor_kind(field: Option<ExecutorField>) -> Result<ExecutorKind, String> {
    match field {
        None => Ok(ExecutorKind::SingleAgent),
        Some(ExecutorField::Simple(s)) if s == "single_agent" => Ok(ExecutorKind::SingleAgent),
        Some(ExecutorField::Simple(s)) => Err(format!(
            "unbekannter Wert für 'executor': '{s}' — erlaubt sind: \"single_agent\", \
             {{\"swarm\": \"<vorlage>\"}}"
        )),
        Some(ExecutorField::Swarm { swarm }) => {
            let template = swarm.trim();
            if template.is_empty() {
                return Err("'executor.swarm' darf nicht leer sein".to_string());
            }
            Ok(ExecutorKind::Swarm {
                template: template.to_string(),
            })
        }
    }
}

/// Plans the items of an `--items` file in file order on top of `planned` and
/// returns their events; nothing is journaled. `depends_on` may name items that
/// already exist in the project and earlier entries of the same file. A forward
/// reference names an ID that does not exist yet, so
/// [`WorkState::validate_dependencies`] refuses it, and a cycle is impossible
/// by construction.
///
/// The caller journals the events ([`submit_all`]) only when the whole file is
/// valid. Otherwise the corrected file would add the entries before the error a
/// second time. `raise_limit` is the command or flag that raises
/// `max_work_items`, for the message about a file beyond it.
fn plan_items_file(
    mut planned: WorkState,
    run_id: &str,
    path: &str,
    default_policy: &VerificationPolicy,
    raise_limit: &str,
) -> Result<Vec<WorkEvent>, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("cannot read items file '{path}': {e}"))?;
    let entries: Vec<ItemFileEntry> = serde_json::from_str(&text)
        .map_err(|e| format!("items file '{path}' is not valid JSON: {e}"))?;

    // Checked for the whole file before the first item: a file that does not
    // fit adds nothing, instead of leaving half of its plan behind.
    let adding = u32::try_from(entries.len()).unwrap_or(u32::MAX);
    if let Some((max, count)) = planned.item_limit_exceeded(run_id, adding) {
        return Err(format!(
            "Items file '{path}' has {adding} item(s), but max_work_items ({max}) allows only \
             {} more in run '{run_id}' (it has {count} planned items); nothing was added. Raise the limit with \
             '{raise_limit}'.",
            max.saturating_sub(count)
        ));
    }

    let max_attempts_default = planned
        .project
        .as_ref()
        .map(|p| p.budget.max_attempts_per_item)
        .unwrap_or_else(|| WorkBudget::default().max_attempts_per_item);

    let mut events = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.into_iter().enumerate() {
        let position = idx + 1;
        let title = entry.title.trim();
        if title.is_empty() {
            return Err(format!("Item Position {position}: title must not be empty"));
        }
        let title = title.to_string();
        let description = entry.description.trim();
        if description.is_empty() {
            return Err(format!(
                "Item Position {position} ('{title}'): description must not be empty"
            ));
        }
        let description = description.to_string();
        let Some(kind) = parse_item_kind(&entry.kind) else {
            return Err(format!(
                "Item Position {position} ('{title}'): unknown kind '{}'; allowed: {ITEM_KINDS_HELP}",
                entry.kind
            ));
        };
        // `parse_item_kind` accepts every `WorkItemKind`, also the one of the
        // automatic merge item, which ITEM_KINDS_HELP leaves out on purpose.
        if kind == WorkItemKind::Integration {
            return Err(format!(
                "Item Position {position} ('{title}'): kind 'integration' is reserved for \
                 the runtime (README section 'Git-Isolation') and cannot be created by hand; \
                 allowed: {ITEM_KINDS_HELP}"
            ));
        }
        let priority = entry.priority.unwrap_or(5);
        if priority > 9 {
            return Err(format!(
                "Item Position {position} ('{title}'): priority must be between 0 and 9, was {priority}"
            ));
        }
        let verification_policy =
            resolve_verification_policy(entry.verification, default_policy)
                .map_err(|e| format!("Item Position {position} ('{title}'): {e}"))?;
        let executor = resolve_executor_kind(entry.executor)
            .map_err(|e| format!("Item Position {position} ('{title}'): {e}"))?;

        let id = planned.next_item_id();
        if let Err(e) = planned.validate_dependencies(&id, &entry.depends_on) {
            return Err(format!("Item Position {position} ('{title}', {id}): {e}"));
        }

        let item = WorkItem {
            id: id.clone(),
            run_id: run_id.to_string(),
            title,
            description,
            kind,
            status: WorkItemStatus::Pending,
            priority,
            seq: id_order(&id),
            required_role: entry.required_role,
            dependencies: entry.depends_on,
            acceptance_criteria: entry.acceptance_criteria,
            verification_policy,
            // Never a review item: only the runtime creates those
            // (`runner::spawn_review_item`).
            verifies: None,
            claims_promoted: false,
            executor,
            attempt_count: 0,
            max_attempts: max_attempts_default,
            updated_at_ms: now_ms(),
        };
        let event = WorkEvent::WorkItemCreated { item };
        planned
            .apply(&event)
            .map_err(|e| format!("Item Position {position} ({id}): {e}"))?;
        events.push(event);
    }
    Ok(events)
}

/// Journals `events` one by one, not as a transaction: a write error in between
/// leaves the ones written so far.
fn submit_all(store: &WorkStore, events: Vec<WorkEvent>) -> Result<(), WorkError> {
    for event in events {
        store.submit(event)?;
    }
    Ok(())
}

/// Appends the items of an `--items` file to the latest run of an existing
/// project. Changing existing items is `edit-item`/`delete-item`.
pub(super) fn cmd_add_items(args: &[String], out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let flags = match parse_flags_checked(
        "add-items",
        args,
        &["-w", "--workspace", "--dir", "--items", "--verify-command"],
        &[],
        err,
    ) {
        Ok(f) => f,
        Err(code) => return code,
    };
    let [project_id] = flags.positionals.as_slice() else {
        let _ = writeln!(
            err,
            "[ERROR] Usage: agentkit work add-items <project-id> --items FILE"
        );
        return ExitCode::GeneralError;
    };
    let Some(items_path) = flags.value(&["--items"]) else {
        let _ = writeln!(err, "[ERROR] --items FILE is required.");
        return ExitCode::GeneralError;
    };
    let default_policy = match flags.value(&["--verify-command"]) {
        Some(cmd) if !cmd.trim().is_empty() => VerificationPolicy::AutomatedTests {
            command: cmd.trim().to_string(),
        },
        _ => VerificationPolicy::None,
    };
    let workspace = workspace_of(&flags);
    let dir_override = dir_override_of(&flags);
    let root = work_root(&workspace, dir_override.as_deref());
    let Some(store) = open_project(&root, project_id, err) else {
        return ExitCode::GeneralError;
    };
    let before = store.snapshot();
    let Some(run_id) = latest_run_id(&before) else {
        let _ = writeln!(err, "[ERROR] Project '{project_id}' has no run.");
        return ExitCode::GeneralError;
    };
    let status = before.runs[&run_id].status;
    // A finished run keeps its final status; new pending items would
    // contradict it.
    if matches!(status, RunStatus::Completed | RunStatus::Canceled) {
        let run_id = printable_line(&run_id);
        let _ = writeln!(
            err,
            "[ERROR] Run '{run_id}' is already {}: items cannot be added to it.",
            run_status_str(status)
        );
        return ExitCode::GeneralError;
    }

    let added = plan_items_file(
        WorkState::clone(&before),
        &run_id,
        &items_path,
        &default_policy,
        "agentkit work budget <project-id> --max-items N",
    )
    .and_then(|events| submit_all(&store, events).map_err(|e| e.to_string()));
    if let Err(msg) = added {
        let _ = writeln!(err, "[ERROR] {msg}");
        return ExitCode::GeneralError;
    }
    let added = store.snapshot().items.len() - before.items.len();
    let run_id = printable_line(&run_id);
    let _ = writeln!(out, "Added {added} item(s) to run '{run_id}'.");
    ExitCode::Success
}
