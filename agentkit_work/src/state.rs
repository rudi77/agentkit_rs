//! `WorkState` — die Projektion aller Ereignisse auf einen Zustand, plus die
//! Abfragen darauf (Readiness, Blockaden).
//!
//! `apply` ist die **einzige** Mutationsfunktion. Sie prüft jeden
//! Item-Statusübergang über [`WorkItemStatus::can_transition_to`] — ein
//! unerlaubter Übergang ist ein `Err`, weil er nur durch einen Programmierfehler
//! im Aufrufer entstehen kann (der Aufrufer entscheidet, welches Ereignis er
//! baut; das Modell entscheidet nur, ob es gültig ist).
//!
//! Ebenso lehnt `apply` ein `*Created`/`WorkItemClaimed`-Ereignis ab, dessen
//! ID schon vergeben ist. Das ist die zweite Verteidigungslinie hinter
//! `WorkStore::submit_with` (ID-Vergabe innerhalb des Schreiber-Locks): sollte
//! trotzdem irgendwo eine ID außerhalb des Locks berechnet werden, geht kein
//! Datensatz still verloren (`BTreeMap::insert` überschreibt sonst
//! kommentarlos) — der Schreibvorgang scheitert sichtbar. Eine Snapshot-Zeile
//! im Journal enthält ihre Datensätze bereits direkt (sie wird beim Replay
//! eingesetzt, nicht über `apply` appliziert, siehe `store/journal.rs`), lässt
//! diese Prüfung also nicht erneut aufsetzen.
//!
//! Dieselbe Absicherung gilt für `ProjectCreated`: ein Vorhaben wird genau
//! einmal angelegt, ein zweites `ProjectCreated` ist ein `Err`. Das Journal
//! ist die auditierbare Historie des Vorhabens — es darf nicht behaupten, ein
//! Projekt sei zweimal angelegt worden, nur weil ein Aufrufer (früher: die
//! CLI für `run --max-steps`) das Budget ändern wollte. Dafür gibt es
//! `BudgetUpdated`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::error::WorkError;
use crate::event::WorkEvent;
use crate::model::{
    id_order, ArtifactId, AttemptId, CompletionReason, RunId, RunStatus, WorkArtifact, WorkAttempt,
    WorkItem, WorkItemId, WorkItemStatus, WorkLease, WorkProject, WorkRun,
};

/// Breite und Tiefe eines Plans, siehe [`WorkState::plan_shape`]. Beide 0 für
/// einen Lauf ohne geplante Items.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanShape {
    /// Größte Zahl von Items auf einer Stufe.
    pub parallel: usize,
    /// Zahl der Stufen — die längste Abhängigkeitskette.
    pub stages: usize,
}

/// Usage of a whole project, see [`WorkState::usage_totals`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageTotals {
    /// Input plus output tokens.
    pub tokens: u64,
    pub model_calls: u64,
    pub tool_calls: u64,
}

/// What is left of a project's usage limits, see
/// [`WorkState::remaining_usage`]. `None` = no limit; `Some(0)` = used up,
/// nothing may start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemainingUsage {
    pub tokens: Option<u64>,
    pub model_calls: Option<u64>,
}

/// Der materialisierte Zustand eines Projekt-Journals. `BTreeMap` statt
/// `HashMap`, damit Iteration (Anzeige, `to_ops`-artige Kompaktierung) über
/// Neustarts hinweg dieselbe Reihenfolge liefert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkState {
    pub project: Option<WorkProject>,
    pub runs: BTreeMap<RunId, WorkRun>,
    pub items: BTreeMap<WorkItemId, WorkItem>,
    pub attempts: BTreeMap<AttemptId, WorkAttempt>,
    pub leases: BTreeMap<WorkItemId, WorkLease>,
    pub artifacts: BTreeMap<ArtifactId, WorkArtifact>,
    /// Items, die ein Agent über `work_add_item` angelegt hat (siehe
    /// `WorkEvent::WorkItemAddedByAgent`). `#[serde(default)]`, damit eine
    /// Snapshot-Zeile aus der Zeit davor weiter lädt — ihre Items gelten dann
    /// als vom Bediener angelegt, exakt das Verhalten von vorher.
    #[serde(default)]
    agent_added: BTreeSet<WorkItemId>,
    /// The attempt that added each item of `agent_added`. `#[serde(default)]`:
    /// items from a snapshot line from before are unknown here.
    #[serde(default)]
    added_in_attempt: BTreeMap<WorkItemId, AttemptId>,
    /// Items the operator deleted (`WorkEvent::WorkItemDeleted`), kept as
    /// tombstones: out of `items`, so neither scheduling nor any list sees
    /// them, but still here, so their attempts and artifacts keep the item
    /// they belong to. `#[serde(default)]`, so a snapshot line from before
    /// still loads.
    #[serde(default)]
    pub deleted_items: BTreeMap<WorkItemId, WorkItem>,
    /// Letzte angewandte Journal-Sequenznummer. Teil des Snapshots, damit ein
    /// neu geöffneter Store nahtlos weiterzählt statt Sequenznummern zu wiederholen.
    pub seq: u64,
    run_seq: u64,
    item_seq: u64,
    attempt_seq: u64,
    artifact_seq: u64,
}

impl WorkState {
    /// Nächste freie Lauf-ID. Reine Abfrage (kein Zähler-Verbrauch) — der
    /// Zähler steigt erst, wenn das zugehörige `RunStarted`-Ereignis
    /// tatsächlich angewandt wird (Muster `IdCounters::observe` aus
    /// agentkit_graph, hier direkt im Zustand statt im Store geführt).
    pub fn next_run_id(&self) -> RunId {
        format!("R-{}", self.run_seq + 1)
    }
    pub fn next_item_id(&self) -> WorkItemId {
        format!("W-{}", self.item_seq + 1)
    }
    pub fn next_attempt_id(&self) -> AttemptId {
        format!("A-{}", self.attempt_seq + 1)
    }
    pub fn next_artifact_id(&self) -> ArtifactId {
        format!("AR-{}", self.artifact_seq + 1)
    }

    /// Total number of records. Not the journal's compaction measure; that is
    /// the file size (`store::REWRITE_MIN_BYTES`).
    pub fn record_count(&self) -> usize {
        self.project.is_some() as usize
            + self.runs.len()
            + self.items.len()
            + self.deleted_items.len()
            + self.attempts.len()
            + self.leases.len()
            + self.artifacts.len()
    }

    /// Wendet ein Ereignis an. Der einzige Mutator — siehe Moduldoku.
    pub fn apply(&mut self, event: &WorkEvent) -> Result<(), WorkError> {
        match event {
            WorkEvent::ProjectCreated { project } => {
                // Dieselbe Absicherung wie bei RunStarted/WorkItemCreated/
                // ArtifactCreated (siehe Moduldoku): ein Vorhaben existiert
                // genau einmal. Ein zweites `ProjectCreated` war der Weg, über
                // den die CLI früher `--max-steps` umgesetzt hat — dafür gibt
                // es jetzt `BudgetUpdated`.
                if self.project.is_some() {
                    return Err(WorkError::Invalid(
                        "Projekt existiert bereits — ein Vorhaben wird nur einmal angelegt"
                            .to_string(),
                    ));
                }
                self.project = Some(project.clone());
            }
            WorkEvent::BudgetUpdated { budget, .. } => {
                let project = self
                    .project
                    .as_mut()
                    .ok_or_else(|| WorkError::NotFound("Projekt".to_string()))?;
                project.budget = budget.clone();
            }
            WorkEvent::RunStarted { run } => {
                // Doppelte ID ablehnen statt sie still zu überschreiben: die
                // eigentliche Absicherung ist `WorkStore::submit_with` (ID-
                // Vergabe INNERHALB des Schreiber-Locks), das hier ist das
                // zweite Netz — falls ein künftiger Aufrufer trotzdem eine ID
                // außerhalb des Locks berechnet, scheitert der Schreibvorgang
                // sichtbar statt einen Datensatz verschwinden zu lassen.
                if self.runs.contains_key(&run.id) {
                    return Err(WorkError::Invalid(format!(
                        "Lauf '{}' existiert bereits",
                        run.id
                    )));
                }
                self.run_seq = self.run_seq.max(id_order(&run.id));
                self.runs.insert(run.id.clone(), run.clone());
            }
            WorkEvent::WorkItemCreated { item } | WorkEvent::WorkItemAddedByAgent { item, .. } => {
                // Siehe Kommentar bei `RunStarted` — dieselbe Absicherung für
                // Work Items.
                if self.items.contains_key(&item.id) || self.deleted_items.contains_key(&item.id) {
                    return Err(WorkError::Invalid(format!(
                        "Work Item '{}' existiert bereits",
                        item.id
                    )));
                }
                item.verification_policy
                    .validate()
                    .map_err(|e| WorkError::Invalid(format!("Work Item '{}': {e}", item.id)))?;
                // A tombstone is never a dependency: the new item would wait
                // forever on an ID that never completes. The loaders refuse it
                // already (`validate_dependencies`); this keeps the journal
                // itself from holding such an item.
                if let Some(dep) = item
                    .dependencies
                    .iter()
                    .find(|dep| self.deleted_items.contains_key(*dep))
                {
                    return Err(WorkError::Invalid(format!(
                        "work item '{}' cannot depend on deleted work item '{dep}'",
                        item.id
                    )));
                }
                self.item_seq = self.item_seq.max(id_order(&item.id));
                self.items.insert(item.id.clone(), item.clone());
                if let WorkEvent::WorkItemAddedByAgent { attempt, .. } = event {
                    self.agent_added.insert(item.id.clone());
                    self.added_in_attempt
                        .insert(item.id.clone(), attempt.clone());
                }
            }
            WorkEvent::PlanDiscarded {
                item,
                discarded,
                at_ms,
            } => {
                self.item_mut(item)?;
                // All or nothing: check every item before the first change.
                for id in discarded {
                    let it = self.item_mut(id)?;
                    if it.status != WorkItemStatus::Pending {
                        return Err(WorkError::Invalid(format!(
                            "work item '{id}' is '{}'; only a pending item of a plan can be \
                             discarded",
                            it.status
                        )));
                    }
                }
                for id in discarded {
                    let it = self.item_mut(id)?;
                    it.status = WorkItemStatus::Canceled;
                    it.updated_at_ms = *at_ms;
                }
            }
            WorkEvent::WorkItemClaimed {
                item,
                agent,
                attempt,
                lease_expires_ms,
                at_ms,
            } => {
                // Siehe Kommentar bei `RunStarted` — dieselbe Absicherung für
                // Versuche (der Attempt entsteht hier, nicht in einem eigenen
                // `AttemptCreated`-Ereignis).
                if self.attempts.contains_key(attempt) {
                    return Err(WorkError::Invalid(format!(
                        "Attempt '{attempt}' existiert bereits"
                    )));
                }
                self.attempt_seq = self.attempt_seq.max(id_order(attempt));
                let it = self.item_mut(item)?;
                // Claim und Start fallen bei einem synchronen Ein-Prozess-Worker
                // zusammen — kein `Claimed`-Zwischenzustand (siehe
                // `WorkItemStatus`-Moduldoku für den Bug, den das behebt).
                transition(it, WorkItemStatus::Running)?;
                it.updated_at_ms = *at_ms;
                self.attempts.insert(
                    attempt.clone(),
                    WorkAttempt {
                        id: attempt.clone(),
                        work_item_id: item.clone(),
                        agent_id: agent.clone(),
                        started_at_ms: *at_ms,
                        finished_at_ms: None,
                        status: crate::model::AttemptStatus::Running,
                        summary: None,
                        failure: None,
                        steps: 0,
                        tool_calls: 0,
                        claim_ids: Vec::new(),
                        verification: None,
                        usage: Default::default(),
                    },
                );
                self.leases.insert(
                    item.clone(),
                    WorkLease {
                        work_item_id: item.clone(),
                        agent_id: agent.clone(),
                        attempt_id: attempt.clone(),
                        claimed_at_ms: *at_ms,
                        expires_at_ms: *lease_expires_ms,
                        last_heartbeat_ms: *at_ms,
                    },
                );
            }
            WorkEvent::LeaseRenewed {
                item,
                attempt,
                lease_expires_ms,
                at_ms,
            } => {
                // Reine Fristverlängerung, keine Statuswirkung — das Item ist
                // bereits seit dem Claim `Running` (siehe event.rs-Moduldoku).
                let it = self.item_mut(item)?;
                it.updated_at_ms = *at_ms;
                let lease = self
                    .leases
                    .get_mut(item)
                    .ok_or_else(|| WorkError::NotFound(format!("Lease für '{item}'")))?;
                if &lease.attempt_id != attempt {
                    return Err(WorkError::Invalid(format!(
                        "Lease für '{item}' gehört zu Attempt '{}', nicht '{attempt}'",
                        lease.attempt_id
                    )));
                }
                lease.expires_at_ms = *lease_expires_ms;
                lease.last_heartbeat_ms = *at_ms;
            }
            WorkEvent::ArtifactCreated { artifact } => {
                // Siehe Kommentar bei `RunStarted` — dieselbe Absicherung für
                // Artefakte.
                if self.artifacts.contains_key(&artifact.id) {
                    return Err(WorkError::Invalid(format!(
                        "Artefakt '{}' existiert bereits",
                        artifact.id
                    )));
                }
                self.artifact_seq = self.artifact_seq.max(id_order(&artifact.id));
                self.artifacts.insert(artifact.id.clone(), artifact.clone());
            }
            WorkEvent::AttemptFinished {
                attempt,
                status,
                summary,
                failure,
                steps,
                tool_calls,
                at_ms,
            } => {
                let a = self
                    .attempts
                    .get_mut(attempt)
                    .ok_or_else(|| WorkError::NotFound(format!("Attempt '{attempt}'")))?;
                a.status = *status;
                a.summary = summary.clone();
                a.failure = failure.clone();
                a.steps = *steps;
                a.tool_calls = *tool_calls;
                a.finished_at_ms = Some(*at_ms);
            }
            WorkEvent::AttemptUsageRecorded { attempt, usage, .. } => {
                self.attempts
                    .get_mut(attempt)
                    .ok_or_else(|| WorkError::NotFound(format!("Attempt '{attempt}'")))?
                    .usage
                    .add(usage);
            }
            WorkEvent::WorkItemCompleted {
                item,
                attempt,
                at_ms,
            } => {
                self.assert_attempt_belongs(item, attempt)?;
                let it = self.item_mut(item)?;
                transition(it, WorkItemStatus::Completed)?;
                it.updated_at_ms = *at_ms;
                self.leases.remove(item);
            }
            WorkEvent::WorkItemFailed {
                item,
                attempt,
                at_ms,
            } => {
                self.assert_attempt_belongs(item, attempt)?;
                let it = self.item_mut(item)?;
                transition(it, WorkItemStatus::Failed)?;
                // Ein fachlich gescheiterter Versuch zählt gegen max_attempts;
                // ein unterbrochener (siehe WorkItemReleased) zählt NICHT.
                it.attempt_count += 1;
                it.updated_at_ms = *at_ms;
                self.leases.remove(item);
            }
            WorkEvent::WorkItemReleased {
                item,
                reason: _,
                at_ms,
            } => {
                let it = self.item_mut(item)?;
                transition(it, WorkItemStatus::Pending)?;
                it.updated_at_ms = *at_ms;
                self.leases.remove(item);
            }
            WorkEvent::WorkItemAttemptsExtended {
                item,
                extra_attempts,
                at_ms,
            } => {
                let it = self.item_mut(item)?;
                it.max_attempts = it
                    .max_attempts
                    .checked_add(*extra_attempts)
                    .filter(|&limit| limit > it.max_attempts)
                    .ok_or_else(|| WorkError::Invalid("Invalid attempt limit increase".into()))?;
                it.updated_at_ms = *at_ms;
            }
            WorkEvent::WorkItemEdited {
                item,
                title,
                description,
                acceptance_criteria,
                at_ms,
            } => {
                self.check_editable(item)?;
                if title.is_none() && description.is_none() && acceptance_criteria.is_none() {
                    return Err(WorkError::Invalid(format!(
                        "edit of work item '{item}' changes nothing"
                    )));
                }
                for (name, value) in [("title", title), ("description", description)] {
                    if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                        return Err(WorkError::Invalid(format!(
                            "{name} of work item '{item}' must not be empty"
                        )));
                    }
                }
                if acceptance_criteria
                    .iter()
                    .flatten()
                    .any(|c| c.trim().is_empty())
                {
                    return Err(WorkError::Invalid(format!(
                        "an acceptance criterion of work item '{item}' must not be empty"
                    )));
                }
                let it = self.item_mut(item)?;
                if let Some(title) = title {
                    it.title = title.clone();
                }
                if let Some(description) = description {
                    it.description = description.clone();
                }
                if let Some(criteria) = acceptance_criteria {
                    it.acceptance_criteria = criteria.clone();
                }
                it.updated_at_ms = *at_ms;
            }
            WorkEvent::WorkItemDeleted { item, at_ms } => {
                self.check_deletable(item)?;
                let mut it = self.items.remove(item).expect("check_deletable found it");
                it.updated_at_ms = *at_ms;
                self.deleted_items.insert(item.clone(), it);
            }
            WorkEvent::CheckpointCreated { .. } => {
                // Reine Journal-Markierung — der Store kompaktiert, die Domäne
                // hat hier nichts zu tun.
            }
            WorkEvent::RunPaused { run, .. } => {
                self.run_mut(run)?.status = RunStatus::Paused;
            }
            WorkEvent::RunResumed { run, .. } => {
                let r = self.run_mut(run)?;
                r.status = RunStatus::Running;
                r.completed_at_ms = None;
                r.completion_reason = None;
            }
            WorkEvent::RunCompleted { run, reason, at_ms } => {
                let r = self.run_mut(run)?;
                r.status = RunStatus::Completed;
                r.completed_at_ms = Some(*at_ms);
                r.completion_reason = Some(*reason);
            }
            WorkEvent::RunCanceled { run, at_ms } => {
                let r = self.run_mut(run)?;
                r.status = RunStatus::Canceled;
                r.completed_at_ms = Some(*at_ms);
                r.completion_reason = Some(CompletionReason::Canceled);
                // Kaskade: Abbruch ist im MVP immer laufweit, es gibt kein
                // eigenes `work_item_canceled`-Ereignis (siehe event.rs).
                // `Failed` schließt hier mit ein: die Matrix erlaubt
                // Failed -> Canceled genau dafür — ein Item, das schon
                // gescheitert war, aber noch retrybar wäre, wird beim
                // Laufabbruch endgültig geschlossen statt in der Schwebe zu
                // bleiben. `AwaitingVerification` ebenso (Phase 5a): ein Item,
                // das auf eine Freigabe wartet, darf beim Laufabbruch nicht
                // unangetastet in der Schwebe bleiben — es wird wie jedes
                // andere offene Item endgültig geschlossen.
                let run_id = run.clone();
                for it in self.items.values_mut().filter(|i| i.run_id == run_id) {
                    if matches!(
                        it.status,
                        WorkItemStatus::Pending
                            | WorkItemStatus::Running
                            | WorkItemStatus::Failed
                            | WorkItemStatus::AwaitingVerification
                    ) {
                        it.status = WorkItemStatus::Canceled;
                        it.updated_at_ms = *at_ms;
                    }
                }
                let canceled: Vec<WorkItemId> = self
                    .items
                    .values()
                    .filter(|i| i.run_id == run_id && i.status == WorkItemStatus::Canceled)
                    .map(|i| i.id.clone())
                    .collect();
                for id in canceled {
                    // After a crash the lease may still point to a running
                    // attempt. Once canceled, recovery will never see it.
                    let Some(lease) = self.leases.remove(&id) else {
                        continue;
                    };
                    let Some(attempt) = self.attempts.get_mut(&lease.attempt_id) else {
                        continue;
                    };
                    if attempt.status == crate::model::AttemptStatus::Running {
                        attempt.status = crate::model::AttemptStatus::Interrupted;
                        attempt.finished_at_ms = Some(*at_ms);
                    }
                }
            }
            WorkEvent::ClaimsRecorded {
                attempt,
                claim_ids,
                at_ms: _,
            } => {
                // HÄNGT an, ersetzt nicht (siehe event.rs-Moduldoku) — ein
                // Versuch darf `work_claim` mehrfach aufrufen, jeder Aufruf
                // journalt nur SEINE neuen IDs.
                let a = self
                    .attempts
                    .get_mut(attempt)
                    .ok_or_else(|| WorkError::NotFound(format!("Attempt '{attempt}'")))?;
                a.claim_ids.extend(claim_ids.iter().cloned());
            }
            WorkEvent::WorkItemSubmittedForVerification {
                item,
                attempt: _,
                at_ms,
            } => {
                // Entfernt bewusst NICHT das Lease (siehe event.rs-Moduldoku)
                // — solange das Item wartet, bleibt es der Weg, den
                // zugehörigen Versuch wiederzufinden (CLI `approve`/`reject`,
                // Recovery-Lückenschluss). `recovery::recover_matching`
                // schließt es trotzdem strukturell von jedem Zeitablauf aus.
                let it = self.item_mut(item)?;
                transition(it, WorkItemStatus::AwaitingVerification)?;
                it.updated_at_ms = *at_ms;
            }
            WorkEvent::VerificationApproved {
                attempt,
                by,
                reason,
                at_ms: _,
                item: _,
            } => {
                // Reine Buchführung am Versuch — der Statusübergang läuft
                // über das nachfolgende `WorkItemCompleted` (siehe
                // event.rs-Moduldoku).
                let a = self
                    .attempts
                    .get_mut(attempt)
                    .ok_or_else(|| WorkError::NotFound(format!("Attempt '{attempt}'")))?;
                a.verification = Some(crate::model::AttemptVerification::Approved {
                    by: by.clone(),
                    reason: reason.clone(),
                });
            }
            WorkEvent::VerificationRejected {
                attempt,
                by,
                reason,
                at_ms,
                item,
            } => {
                // Reine Buchführung am Versuch — der Statusübergang läuft
                // über das nachfolgende `WorkItemFailed` (siehe
                // event.rs-Moduldoku).
                let a = self
                    .attempts
                    .get_mut(attempt)
                    .ok_or_else(|| WorkError::NotFound(format!("Attempt '{attempt}'")))?;
                a.verification = Some(crate::model::AttemptVerification::Rejected {
                    by: by.clone(),
                    reason: reason.clone(),
                });
                // Kaskade wie bei `RunCanceled`: ein abgelehnter PLAN
                // (Planungs-Item unter `HumanApproval`, `work run --mode plan`)
                // verwirft die Items, die die Zerlegung angelegt hat — der
                // nächste Planungsversuch zerlegt mit der Begründung neu und
                // fände sonst die verworfenen Items als offene Arbeit vor.
                // Nur `Pending`: der Freigabe-Halt (`scheduler::decide`) hat
                // keines davon starten lassen.
                let rejected = self.item_mut(item)?;
                if rejected.kind == crate::model::WorkItemKind::Planning {
                    let run_id = rejected.run_id.clone();
                    let plan_id = rejected.id.clone();
                    for it in self.items.values_mut().filter(|i| {
                        i.run_id == run_id
                            && i.id != plan_id
                            && i.status == WorkItemStatus::Pending
                            && self.agent_added.contains(&i.id)
                    }) {
                        it.status = WorkItemStatus::Canceled;
                        it.updated_at_ms = *at_ms;
                    }
                }
            }
            WorkEvent::ClaimsPromoted {
                item,
                claim_ids: _,
                at_ms: _,
            } => {
                // Reine Buchführung — setzt nur das Flag (siehe event.rs-Moduldoku).
                self.item_mut(item)?.claims_promoted = true;
            }
        }
        Ok(())
    }

    /// Bereite Items EINES Laufs: `Pending`, alle Abhängigkeiten `Completed`,
    /// noch Versuche übrig. Sortiert nach Priorität absteigend, dann
    /// Erzeugungsreihenfolge aufsteigend (fair innerhalb derselben Priorität).
    ///
    /// Der `run_id`-Filter ist keine Zukunftsvorsorge, sondern eine Absicherung:
    /// die Items ALLER Läufe liegen in einer Map, und ein zweiter Lauf desselben
    /// Projekts würde ohne Filter die Reste des ersten mit einplanen. Die
    /// Abhängigkeiten werden bewusst ungefiltert aufgelöst — eine Abhängigkeit
    /// auf ein Item eines früheren Laufs bleibt gültig, wenn es fertig ist.
    pub fn ready_items(&self, run_id: &str) -> Vec<&WorkItem> {
        let mut ready: Vec<&WorkItem> = self
            .items
            .values()
            .filter(|it| it.run_id == run_id)
            .filter(|it| it.status == WorkItemStatus::Pending)
            .filter(|it| it.attempt_count < it.max_attempts)
            .filter(|it| {
                it.dependencies.iter().all(|dep| {
                    self.items
                        .get(dep)
                        .is_some_and(|d| d.status == WorkItemStatus::Completed)
                })
            })
            .collect();
        ready.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.seq.cmp(&b.seq)));
        ready
    }

    /// Wie viele Items der Plan eines Laufs gleichzeitig beschäftigen kann
    /// und wie viele Stufen er nacheinander braucht — die Grundlage, nach der
    /// ein Bediener `--parallel N` wählt.
    ///
    /// Die STUFE eines Items ist die Länge der längsten Abhängigkeitskette,
    /// die zu ihm führt (ohne Vorgänger: 1). `stages` ist die höchste Stufe,
    /// `parallel` die Zahl der Items auf der vollsten. Das ist bewusst die
    /// einfache Rechnung über Stufen und nicht die exakte größte Menge
    /// voneinander unabhängiger Items: sie stimmt, wenn die Items einer Stufe
    /// etwa gleich lang laufen, und ist für die Wahl von N genau genug.
    ///
    /// Gezählt wird die Arbeit des Plans: kein Planungs-Item, kein
    /// automatisch angelegtes Prüf-Item (`verifies`), keine Integration,
    /// nichts Verworfenes. Eine Abhängigkeit auf ein Item außerhalb dieser
    /// Menge (z. B. aus einem früheren Lauf) zählt nicht als Stufe.
    pub fn plan_shape(&self, run_id: &str) -> PlanShape {
        let planned: BTreeMap<&str, &WorkItem> = self
            .items
            .values()
            .filter(|it| it.run_id == run_id && is_planned_work(it))
            .map(|it| (it.id.as_str(), it))
            .collect();

        // Stufe je Item, mit Merkzettel. `None` im Merkzettel heißt „wird
        // gerade berechnet": trifft die Rekursion darauf, liegt ein Zyklus
        // vor — der zählt dann nicht mit, statt endlos zu laufen.
        fn stage<'a>(
            id: &'a str,
            planned: &BTreeMap<&'a str, &'a WorkItem>,
            memo: &mut BTreeMap<&'a str, Option<usize>>,
        ) -> usize {
            match memo.get(id) {
                Some(Some(known)) => return *known,
                Some(None) => return 0,
                None => {}
            }
            memo.insert(id, None);
            let below = planned[id]
                .dependencies
                .iter()
                .filter(|dep| planned.contains_key(dep.as_str()))
                .map(|dep| stage(dep.as_str(), planned, memo))
                .max()
                .unwrap_or(0);
            memo.insert(id, Some(below + 1));
            below + 1
        }

        let mut memo = BTreeMap::new();
        let mut per_stage: BTreeMap<usize, usize> = BTreeMap::new();
        for id in planned.keys() {
            *per_stage.entry(stage(id, &planned, &mut memo)).or_insert(0) += 1;
        }
        PlanShape {
            parallel: per_stage.values().copied().max().unwrap_or(0),
            stages: per_stage.keys().copied().max().unwrap_or(0),
        }
    }

    /// Abhängigkeiten eines Items, die es JETZT noch nicht laufen lassen: alles,
    /// was nicht `Completed` ist — das schließt `Failed`/`Canceled` und noch
    /// nicht abgeschlossene Vorgänger gleichermaßen ein, unabhängig davon, ob
    /// sie sich je noch erledigen. Fehlt eine Abhängigkeit ganz, wartet das
    /// Item ebenfalls auf sie (sicherer Default). Für die Frage „kommt das
    /// noch oder nie mehr" siehe [`WorkState::blocked_by`].
    pub fn waiting_on(&self, id: &str) -> Vec<WorkItemId> {
        let Some(item) = self.items.get(id) else {
            return Vec::new();
        };
        item.dependencies
            .iter()
            .filter(|dep| {
                !self
                    .items
                    .get(dep.as_str())
                    .is_some_and(|d| d.status == WorkItemStatus::Completed)
            })
            .cloned()
            .collect()
    }

    /// Abhängigkeiten, die ENDGÜLTIG verhindern, dass das Item je läuft:
    /// `Failed` mit ausgeschöpften Versuchen, `Canceled`, eine fehlende ID,
    /// oder eine Abhängigkeit, die selbst schon so blockiert ist (transitiv).
    /// Ein `Pending`/`Running` Vorgänger blockiert dagegen nicht — er ist nur
    /// (noch) nicht fertig, siehe [`WorkState::waiting_on`].
    ///
    /// Der Runner nutzt das, um bei Stillstand zu entscheiden, ob er wartet
    /// oder den Lauf mit `CompletionReason::Blocked` beendet; die CLI nutzt es,
    /// um dem Nutzer zu sagen, warum nichts mehr vorankommt.
    pub fn blocked_by(&self, id: &str) -> Vec<WorkItemId> {
        let Some(item) = self.items.get(id) else {
            return Vec::new();
        };
        item.dependencies
            .iter()
            .filter(|dep| {
                // Frischer Besucht-Satz je Abhängigkeit: ein Zyklus in einem
                // Zweig darf die Prüfung eines anderen Zweigs nicht verfälschen.
                let mut visited = std::collections::HashSet::new();
                visited.insert(id.to_string());
                self.is_permanently_blocked(dep, &mut visited)
            })
            .cloned()
            .collect()
    }

    /// Iterative Hilfsfunktion für `blocked_by`: `id` ist endgültig blockiert,
    /// wenn es fehlt, selbst `Canceled`/ausgeschöpft-`Failed` ist, oder jede
    /// seiner Abhängigkeiten das (rekursiv) ist. Der Besucht-Satz macht die
    /// Prüfung zyklensicher, egal ob der Graph selbst einen Zyklus enthält.
    fn is_permanently_blocked(
        &self,
        id: &str,
        visited: &mut std::collections::HashSet<WorkItemId>,
    ) -> bool {
        if !visited.insert(id.to_string()) {
            // Schon auf diesem Pfad gesehen: ein Zyklus entscheidet nichts neu.
            return false;
        }
        match self.items.get(id) {
            None => true,
            Some(item) => match item.status {
                WorkItemStatus::Canceled => true,
                WorkItemStatus::Failed => item.attempt_count >= item.max_attempts,
                WorkItemStatus::Completed => false,
                // Ein Item in AwaitingVerification hat schon erfolgreich
                // durchlaufen — seine eigenen Abhängigkeiten müssen also
                // längst erfüllt sein (der Scheduler ließ es erst laufen,
                // nachdem sie `Completed` waren). Es rekursiv wie
                // Pending/Running zu behandeln ist trotzdem korrekt UND
                // notwendig: ein Nachfolger, der von diesem Item abhängt, ist
                // erst dann "endgültig blockiert", wenn die Prüfung selbst
                // scheitert (→ Failed/Pending) oder das Item abgebrochen wird
                // (→ Canceled) — solange es wartet, ist "irgendwann noch
                // möglich" die richtige Antwort, nicht "nie".
                WorkItemStatus::Pending
                | WorkItemStatus::Running
                | WorkItemStatus::AwaitingVerification => item
                    .dependencies
                    .iter()
                    .any(|dep| self.is_permanently_blocked(dep, visited)),
            },
        }
    }

    /// Prüft eine geplante Abhängigkeitsliste, BEVOR das Item entsteht — Items
    /// kommen im Regelfall aus `work_add_item`, also von einem LLM, und ein
    /// unbemerkter Zyklus macht `ready_items` dauerhaft leer, ohne dass
    /// irgendetwas fehlschlägt: der schlimmste Ausgang. Lehnt ab: unbekannte
    /// IDs, canceled items (nothing brings them back, so the new one would wait
    /// forever), Selbstreferenz, Duplikate, und jede Abhängigkeit, die über den
    /// bestehenden Graphen zyklisch auf `new_item_id` zurückführt.
    pub fn validate_dependencies(
        &self,
        new_item_id: &str,
        deps: &[WorkItemId],
    ) -> Result<(), WorkError> {
        let mut seen = std::collections::HashSet::new();
        for dep in deps {
            if dep == new_item_id {
                return Err(WorkError::Invalid(format!(
                    "Item '{new_item_id}' kann nicht von sich selbst abhängen"
                )));
            }
            if !self.items.contains_key(dep) {
                return Err(WorkError::Invalid(format!(
                    "Abhängigkeit '{dep}' existiert nicht"
                )));
            }
            let canceled = |id: &str| {
                let item = self.items.get(id);
                item.is_some_and(|item| item.status == WorkItemStatus::Canceled)
            };
            if let Some(id) = self.find_upstream(dep, canceled) {
                let way = if id == *dep {
                    String::new()
                } else {
                    format!("waits for '{id}', which ")
                };
                return Err(WorkError::Invalid(format!(
                    "dependency '{dep}' {way}is canceled and can never be completed"
                )));
            }
            if !seen.insert(dep.clone()) {
                return Err(WorkError::Invalid(format!(
                    "Abhängigkeit '{dep}' ist doppelt angegeben"
                )));
            }
        }
        for dep in deps {
            if self.find_upstream(dep, |id| id == new_item_id).is_some() {
                return Err(WorkError::Invalid(format!(
                    "Abhängigkeit '{dep}' führt über den bestehenden Graphen zyklisch zurück auf '{new_item_id}'"
                )));
            }
        }
        Ok(())
    }

    /// Iterative Tiefensuche mit Besucht-Menge: the first `wanted` item among
    /// `start` and everything it depends on. Die Besucht-Menge sorgt
    /// dafür, dass ein bereits im Graphen vorhandener Zyklus die Suche nicht
    /// in eine Endlosschleife schickt.
    fn find_upstream(&self, start: &str, wanted: impl Fn(&str) -> bool) -> Option<WorkItemId> {
        let mut stack = vec![start.to_string()];
        let mut visited = std::collections::HashSet::new();
        while let Some(current) = stack.pop() {
            if wanted(&current) {
                return Some(current);
            }
            if !visited.insert(current.clone()) {
                continue;
            }
            if let Some(item) = self.items.get(&current) {
                stack.extend(item.dependencies.iter().cloned());
            }
        }
        None
    }

    /// Model usage and tool calls summed over every attempt of the project —
    /// what `max_tokens`, `max_model_calls` and `max_tool_calls` count. Only
    /// what is journaled counts: an attempt in flight adds its usage when its
    /// agent ends, an attempt whose process died while the agent was still
    /// working adds none.
    pub fn usage_totals(&self) -> UsageTotals {
        self.attempts
            .values()
            .fold(UsageTotals::default(), |mut total, a| {
                total.tokens = total.tokens.saturating_add(a.usage.tokens());
                total.model_calls = total.model_calls.saturating_add(a.usage.model_calls);
                // The journaled usage carries the tool calls since it exists;
                // `max` also covers attempts journaled before it.
                let tool_calls = a.usage.tool_calls.max(u64::from(a.tool_calls));
                total.tool_calls = total.tool_calls.saturating_add(tool_calls);
                total
            })
    }

    /// The rest of `max_tokens` and `max_model_calls` after
    /// [`usage_totals`](Self::usage_totals), for an executor that can enforce
    /// a limit inside an attempt (the swarm executor of agentkit_app).
    /// Attempts in flight are not subtracted, their usage is not journaled
    /// yet. No limits without a project.
    pub fn remaining_usage(&self) -> RemainingUsage {
        let Some(project) = &self.project else {
            return RemainingUsage::default();
        };
        let used = self.usage_totals();
        let rest = |limit: Option<u64>, used: u64| limit.map(|l| l.saturating_sub(used));
        RemainingUsage {
            tokens: rest(project.budget.max_tokens, used.tokens),
            model_calls: rest(project.budget.max_model_calls, used.model_calls),
        }
    }

    /// `Some((max, count))` when creating `adding` more items in `run_id`
    /// would push the run past the project's `max_work_items`; `count` is the
    /// number of planned items the run has now. The one place that counts
    /// against the limit: it limits creation only — `scheduler::decide`
    /// executes every item that exists.
    ///
    /// Counted is the work of the plan ([`is_planned_work`]), so `--max-items
    /// N` allows N planned items: the automatic planning item, review and
    /// integration items and items of a rejected plan (`Canceled`) do not
    /// count. Otherwise the planning item would take a slot of the plan it is
    /// meant to create (`--max-items 1` left no room for any item), and a
    /// rejected plan would shrink the room of the next one. Adding nothing
    /// never exceeds the limit, even if a lowered limit is already passed.
    pub fn item_limit_exceeded(&self, run_id: &str, adding: u32) -> Option<(u32, u32)> {
        if adding == 0 {
            return None;
        }
        let max = self.project.as_ref()?.budget.max_work_items?;
        let count = self.planned_items(run_id);
        (count.saturating_add(adding) > max).then_some((max, count))
    }

    /// How many items of the run count against `max_work_items`.
    pub fn planned_items(&self, run_id: &str) -> u32 {
        let items = self.items.values();
        let planned = items.filter(|it| it.run_id == run_id && is_planned_work(it));
        planned.count() as u32
    }

    /// Whether the operator may edit item `id` now (`WorkEvent::WorkItemEdited`):
    /// only `Pending` and `Failed`. A running attempt or one awaiting
    /// verification already works from the old text, and `Completed` or
    /// `Canceled` items are history.
    fn check_editable(&self, id: &str) -> Result<(), WorkError> {
        let item = self.live_item(id)?;
        if !matches!(
            item.status,
            WorkItemStatus::Pending | WorkItemStatus::Failed
        ) {
            return Err(WorkError::Invalid(format!(
                "work item '{id}' is '{}'; only pending or failed items can be edited",
                item.status
            )));
        }
        Ok(())
    }

    /// Whether the operator may delete item `id` now (`WorkEvent::
    /// WorkItemDeleted`). Refused:
    ///
    /// - `Running`, `AwaitingVerification`, `Completed`: an attempt is open,
    ///   or finished work would vanish from the plan its dependents built on.
    /// - Items the runtime's gates read, whoever created them: planning items
    ///   (`scheduler::decide` finds the plan-approval gate by kind, so a
    ///   deleted one would lift it), review items (`verifies`; the reviewed
    ///   item would wait forever) and integration items.
    /// - Items another item depends on: the dependent would wait forever on a
    ///   missing ID. Delete the dependent first.
    /// - Items an open review item (`verifies`, not `Completed`/`Canceled`)
    ///   still checks: a reviewer interrupted after its verdict runs again
    ///   and would look for the reviewed item.
    fn check_deletable(&self, id: &str) -> Result<(), WorkError> {
        let item = self.live_item(id)?;
        if !matches!(
            item.status,
            WorkItemStatus::Pending | WorkItemStatus::Failed | WorkItemStatus::Canceled
        ) {
            return Err(WorkError::Invalid(format!(
                "work item '{id}' is '{}'; only pending, failed or canceled items can be deleted",
                item.status
            )));
        }
        if matches!(
            item.kind,
            crate::model::WorkItemKind::Planning | crate::model::WorkItemKind::Integration
        ) || item.verifies.is_some()
        {
            return Err(WorkError::Invalid(format!(
                "work item '{id}' is a planning, review or integration item; the runtime's \
                 gates rely on it, so it cannot be deleted"
            )));
        }
        let dependents: Vec<&str> = self
            .items
            .values()
            .filter(|it| {
                it.dependencies.iter().any(|dep| dep == id)
                    || (it.verifies.as_deref() == Some(id)
                        && !matches!(
                            it.status,
                            WorkItemStatus::Completed | WorkItemStatus::Canceled
                        ))
            })
            .map(|it| it.id.as_str())
            .collect();
        if !dependents.is_empty() {
            return Err(WorkError::Invalid(format!(
                "work item '{id}' cannot be deleted: {} depend(s) on it or still review(s) it; delete or finish those first",
                dependents.join(", ")
            )));
        }
        Ok(())
    }

    /// The item `id` from `items`; a deleted one is named as such instead of
    /// as unknown.
    fn live_item(&self, id: &str) -> Result<&WorkItem, WorkError> {
        if let Some(item) = self.items.get(id) {
            return Ok(item);
        }
        if self.deleted_items.contains_key(id) {
            return Err(WorkError::Invalid(format!(
                "work item '{id}' has been deleted"
            )));
        }
        Err(WorkError::NotFound(format!("work item '{id}'")))
    }

    /// Ob ein Agent `id` über `work_add_item` angelegt hat — dann stammt auch
    /// sein Prüfkommando vom Modell und braucht eine Freigabe.
    pub fn is_agent_added(&self, id: &str) -> bool {
        self.agent_added.contains(id)
    }

    /// The planning item whose attempt added `id`, as long as it is not
    /// completed.
    pub(crate) fn unfinished_plan_of(&self, id: &str) -> Option<&WorkItem> {
        let attempt = self.attempts.get(self.added_in_attempt.get(id)?)?;
        let plan = self.items.get(&attempt.work_item_id)?;
        let unfinished = plan.kind == crate::model::WorkItemKind::Planning
            && plan.status != WorkItemStatus::Completed;
        unfinished.then_some(plan)
    }

    /// The pending items that attempts of the planning item `plan` added,
    /// other than its attempt `current`: what is left of plans that failed or
    /// were interrupted. In order of creation.
    pub(crate) fn leftover_plan_items(&self, plan: &str, current: &str) -> Vec<WorkItemId> {
        let mut left: Vec<&WorkItem> = self
            .items
            .values()
            .filter(|it| it.status == WorkItemStatus::Pending)
            .filter(|it| {
                self.added_in_attempt.get(&it.id).is_some_and(|attempt| {
                    attempt != current
                        && self
                            .attempts
                            .get(attempt)
                            .is_some_and(|a| a.work_item_id == plan)
                })
            })
            .collect();
        left.sort_by_key(|it| it.seq);
        left.into_iter().map(|it| it.id.clone()).collect()
    }

    /// Ob `id` aktuell `AwaitingVerification` ist — reine Abfrage für
    /// `recovery::recover_matching`.
    pub fn is_awaiting_verification(&self, id: &str) -> bool {
        self.items
            .get(id)
            .is_some_and(|it| it.status == WorkItemStatus::AwaitingVerification)
    }

    /// Ein Lauf ist fertig abgearbeitet, wenn kein seiner Items mehr in einem
    /// nicht-terminalen Zustand steckt (unabhängig vom Ausgang je Item). Ein
    /// Lauf ohne Items gilt als trivial fertig.
    pub fn is_run_complete(&self, run_id: &str) -> bool {
        self.items
            .values()
            .filter(|it| it.run_id == run_id)
            .all(|it| {
                matches!(
                    it.status,
                    WorkItemStatus::Completed | WorkItemStatus::Failed | WorkItemStatus::Canceled
                )
            })
    }

    fn item_mut(&mut self, id: &str) -> Result<&mut WorkItem, WorkError> {
        self.items
            .get_mut(id)
            .ok_or_else(|| WorkError::NotFound(format!("WorkItem '{id}'")))
    }

    fn run_mut(&mut self, id: &str) -> Result<&mut WorkRun, WorkError> {
        self.runs
            .get_mut(id)
            .ok_or_else(|| WorkError::NotFound(format!("Run '{id}'")))
    }

    fn assert_attempt_belongs(&self, item: &str, attempt: &str) -> Result<(), WorkError> {
        match self.attempts.get(attempt) {
            Some(a) if a.work_item_id == item => Ok(()),
            Some(_) => Err(WorkError::Invalid(format!(
                "Attempt '{attempt}' gehört nicht zu Item '{item}'"
            ))),
            None => Err(WorkError::NotFound(format!("Attempt '{attempt}'"))),
        }
    }
}

/// Prüft und vollzieht einen Item-Statusübergang — die einzige Stelle, die
/// `WorkItem::status` direkt setzt (neben der `RunCanceled`-Kaskade, die
/// dieselbe Matrix implizit respektiert, da sie nur aus nicht-terminalen
/// Zuständen heraus abbricht).
fn transition(item: &mut WorkItem, next: WorkItemStatus) -> Result<(), WorkError> {
    if !item.status.can_transition_to(next) {
        return Err(WorkError::Transition(format!(
            "Item '{}': {} -> {next} nicht erlaubt",
            item.id, item.status
        )));
    }
    item.status = next;
    Ok(())
}

/// Whether `it` is work of the plan: not the planning item, not an
/// automatically created review item (`verifies`), not an integration item,
/// not discarded (`Canceled`). The set `plan_shape` describes and
/// `max_work_items` limits.
fn is_planned_work(it: &WorkItem) -> bool {
    !matches!(
        it.kind,
        crate::model::WorkItemKind::Planning | crate::model::WorkItemKind::Integration
    ) && it.verifies.is_none()
        && it.status != WorkItemStatus::Canceled
}
