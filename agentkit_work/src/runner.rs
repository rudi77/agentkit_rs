//! The runner: works a run until it is done, blocked, out of budget or
//! canceled.
//!
//! One coordinator and up to `WorkBudget::max_parallel_agents` workers. The
//! coordinator is the caller's thread: only it asks the scheduler, claims
//! items and calls `on_progress`. Each attempt runs in its own worker thread
//! (`std::thread::scope`: no pool, no runtime, no worker outlives the call)
//! and reports progress and result back over a channel. With one worker the
//! flow is the same as before parallelism, except that the attempt runs in a
//! thread of its own.
//!
//! No daemon and no built-in scheduler: a run ends when it is done, blocked,
//! out of budget or waiting for approval, and an external scheduler (cron, a
//! systemd timer, the Windows Task Scheduler) starts `agentkit work run` again
//! on its next tick; recipes are in the README section "Running on a
//! schedule". No thread of its own for the heartbeat either; it runs in the
//! event callback of the running agent (deliberate plan decision: an agent
//! that stops producing events is exactly the case the lease has to cover).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use agentkit::{AgentEvent, Cancel, EventData};

use crate::control::{ControlListener, ControlRequest, POLL_INTERVAL};
use crate::delivery::Delivery;
use crate::error::WorkError;
use crate::event::{WorkEvent, AUTOMATED_TESTS_BY, COMPOSITE_BY, PEER_REVIEW_BY};
use crate::executor::{
    artifact_path_below, parse_peer_verdict, AgentExecutor, AgentWorkPackage, PeerReviewRequest,
    PeerVerdict, APPROVAL_STOPPED,
};
use crate::graph::GraphGateway;
use crate::model::{
    id_order, item_branch_name, now_ms, ArtifactKind, AttemptId, AttemptStatus, AttemptUsage,
    CompletionReason, ExecutorKind, FailureInfo, FailureKind, RunStatus, VerificationPolicy,
    WorkArtifact, WorkBudget, WorkItem, WorkItemId, WorkItemKind, WorkItemStatus,
};
use crate::scheduler::{self, Decision};
use crate::state::WorkState;
use crate::store::WorkStore;
use crate::tools::{WorkSubmission, WorkToolCtx};

/// `by`-Wert der Laufzeit für einen deterministischen Schritt, den sie SELBST
/// ausführt (Phase 7, §31: „Deterministische Runtime, agentische
/// Problemlösung") — bisher nur das Integrations-Item. Dieselbe Idee wie
/// `event::AUTOMATED_TESTS_BY`/`event::HUMAN_BY`: nie ein Modellargument.
const RUNTIME_AGENT_ID: &str = "runtime";

/// Zeitlimit für das Prüfkommando einer `VerificationPolicy::AutomatedTests`.
/// Kein eigenes CLI-Flag dafür (Guidelines §4, YAGNI): `--shell-timeout` ist
/// konzeptionell etwas anderes — ein Limit je `run_shell`-Aufruf DES MODELLS
/// im Kern-Agenten. Ein zweites, unabhängiges Limit für dieses deterministische
/// Prüfkommando bekäme erst mit einem zweiten konkreten Bedarf (Rule of Three)
/// ein eigenes Flag; bis dahin reicht eine feste, großzügige Grenze.
const VERIFY_COMMAND_TIMEOUT_SECS: u64 = 300;

/// Fortschrittsmeldungen für CLI/TUI. Kein Logging im Crate selbst — der
/// Aufrufer entscheidet, was er anzeigt und wohin (stdout/stderr-Kontrakt).
pub enum WorkProgress {
    ItemStarted {
        item: WorkItemId,
        title: String,
        attempt: u32,
        max_attempts: u32,
    },
    /// Ein Ereignis des Agenten, der `item` in dessen `attempt`-tem Versuch
    /// bearbeitet. Das Item steht dabei, weil mehrere Versuche gleichzeitig
    /// laufen können — aus der Reihenfolge der Meldungen lässt sich nicht
    /// mehr schließen, zu welchem ein Ereignis gehört.
    Agent {
        item: WorkItemId,
        attempt: u32,
        event: AgentEvent,
    },
    ItemDone {
        item: WorkItemId,
        ok: bool,
        summary: String,
    },
    /// Wird vom AUFRUFER nach `recovery::recover_all` gemeldet (siehe
    /// `run_to_completion`-Doku) — `run_to_completion` selbst erzeugt diese
    /// Meldung nicht, sie gehört zum gemeinsamen Vokabular für die CLI.
    Recovered { released: usize },
    /// A checkpoint was written between attempts. Not after every attempt,
    /// see `WorkStore::checkpoint_if_due`.
    Checkpoint { seq: u64 },
    /// Hinweis, den der Nutzer sehen soll (z. B. fehlendes `work_submit`).
    Note(String),
    /// The run cannot finish without a person. Reported once per call of
    /// `run_to_completion` for the same state, after it is in the journal.
    NeedsPerson {
        reason: NoticeReason,
        /// The items concerned; empty when the state is not about single items.
        items: Vec<WorkItemId>,
        /// One line for a person.
        text: String,
    },
}

/// Why a run needs a person ([`WorkProgress::NeedsPerson`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeReason {
    AwaitingApproval,
    Blocked,
    Budget,
}

impl NoticeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeReason::AwaitingApproval => "awaiting_approval",
            NoticeReason::Blocked => "blocked",
            NoticeReason::Budget => "budget",
        }
    }
}

/// Konfiguration eines Laufs.
pub struct RunnerConfig {
    /// Kennung des ersten Workers, wie sie im Journal am Versuch steht. Die
    /// weiteren Worker eines parallelen Laufs heißen `worker-2`, `worker-3`, …
    pub agent_id: String,
    pub lease_secs: u64,
    pub heartbeat_secs: u64,
    pub workspace: String,
    /// Zugang zum Wissensgraphen (Phase 4) — `None` ohne `--graph DIR` oder
    /// ohne das Feature `graph`. Der Runner reicht ihn in `WorkToolCtx`
    /// weiter (`work_claim`) und ruft `recall` vor jedem Versuch.
    pub graph: Option<Arc<dyn GraphGateway>>,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        RunnerConfig {
            agent_id: "worker-1".to_string(),
            lease_secs: 600,
            heartbeat_secs: 30,
            workspace: ".".to_string(),
            graph: None,
        }
    }
}

/// Ergebnis eines `run_to_completion`-Aufrufs.
pub struct RunOutcome {
    pub reason: CompletionReason,
    pub completed: Vec<WorkItemId>,
    pub failed: Vec<WorkItemId>,
    pub attempts: u32,
}

/// Was ein einzelner Versuch für die Schleife bedeutet.
enum AttemptOutcome {
    Succeeded,
    FailedRetryable,
    FailedExhausted,
    /// Der Agent hat selbst auf einen Abbruch reagiert (`"(abgebrochen)"`) —
    /// der Versuch zählt nicht gegen `max_attempts`, und die Schleife muss
    /// genauso enden wie bei einem von außen gesetzten `cancel`.
    Interrupted,
    /// Der Versuch war erfolgreich, aber `VerificationPolicy::HumanApproval`
    /// hält das Item auf `AwaitingVerification` (Phase 5a) — weder
    /// abgeschlossen noch gescheitert. Die Schleife rührt es nicht weiter an;
    /// ob der Lauf deswegen anhält, entscheidet `scheduler::decide` bei der
    /// nächsten Runde (`Decision::AwaitingVerification`), NICHT dieser
    /// Rückgabewert selbst — andere, unabhängige Items dürfen währenddessen
    /// weiterlaufen.
    AwaitingVerification,
    /// The attempt could not begin because the project's usage budget was used
    /// up in the meantime. Released without counting; unlike `Interrupted`
    /// nobody stopped the run.
    Released,
    /// The agent succeeded, but its work is not on the item branch. The
    /// attempt is journaled as failed; the coordinator stops the run first
    /// and then finishes the item ([`finish_commit_failure`]). Released by
    /// the worker, the item could start again before the run stops.
    CommitFailed {
        attempt_id: AttemptId,
        message: String,
    },
}

/// Legt das Planungs-Item an, wenn der Lauf noch kein einziges Item hat. Gibt
/// dessen ID zurück, oder `None`, wenn schon Items existieren (auch nach einem
/// Neustart — dann bleibt es bei den bestehenden, nichts wird verdoppelt).
pub fn ensure_plan_item(
    store: &Arc<WorkStore>,
    run_id: &str,
) -> Result<Option<WorkItemId>, WorkError> {
    create_plan_item(store, run_id, VerificationPolicy::None)
}

/// Wie [`ensure_plan_item`], aber die Zerlegung wartet nach ihrem Versuch auf
/// eine menschliche Freigabe (`VerificationPolicy::HumanApproval`) — der
/// Modus PLAN von `agentkit work run --mode plan`. Solange sie wartet, startet
/// [`crate::scheduler::decide`] kein Folge-Item: die angelegten Items SIND der
/// Plan. `work approve` gibt ihn frei, `work reject --reason` verwirft die
/// angelegten Items und lässt mit der Begründung neu zerlegen (siehe
/// `state::apply`, `VerificationRejected`).
pub fn ensure_reviewed_plan_item(
    store: &Arc<WorkStore>,
    run_id: &str,
) -> Result<Option<WorkItemId>, WorkError> {
    create_plan_item(store, run_id, VerificationPolicy::HumanApproval)
}

fn create_plan_item(
    store: &Arc<WorkStore>,
    run_id: &str,
    verification_policy: VerificationPolicy,
) -> Result<Option<WorkItemId>, WorkError> {
    let snapshot = store.snapshot();
    // Deleted items count as well: a run whose items the operator deleted
    // has a plan, an empty one. Planning it anew would start model work
    // nobody asked for.
    if snapshot
        .items
        .values()
        .chain(snapshot.deleted_items.values())
        .any(|it| it.run_id == run_id)
    {
        return Ok(None);
    }
    // Not checked against `max_work_items`: the limit counts the items the
    // plan creates, not the planning item (`WorkState::item_limit_exceeded`).
    // With `--max-items 0` the planner still runs and may create nothing.
    let project = snapshot
        .project
        .as_ref()
        .ok_or_else(|| WorkError::NotFound("Projekt".to_string()))?;

    let id = snapshot.next_item_id();
    let description = format!(
        "{}\n\nZerlege dieses Vorhaben mit 'work_add_item' in abgegrenzte, einzeln \
         überprüfbare Teilaufgaben mit Abhängigkeiten, wo eine Teilaufgabe auf einer \
         anderen aufbaut. Nimm selbst KEINE Implementierung vor — das ist Aufgabe der \
         Folge-Items, die du hier anlegst. Zerlege nur, was das Vorhaben verlangt: \
         erfinde keine Teilaufgaben dazu, die niemand gefordert hat (etwa eigene \
         zusätzliche Tests), nur damit es mehrere Items gibt. Passt das Vorhaben in \
         ein Item, lege genau eines an.\n\nMehrere Agenten arbeiten die Items \
         gleichzeitig ab, jeder für sich und ohne die Arbeit der anderen zu sehen. \
         Schneide deshalb Arbeit, die nicht aufeinander aufbaut, in eigene Items OHNE \
         Abhängigkeit — nur sie können nebeneinander laufen. Items, die dieselben Dateien \
         ändern, bekommen dagegen eine Abhängigkeit untereinander, auch wenn sie fachlich \
         getrennt sind: sonst überschreiben sie einander oder lassen sich am Ende nicht \
         zusammenführen.",
        project.objective.trim()
    );
    let item = crate::model::WorkItem {
        id: id.clone(),
        run_id: run_id.to_string(),
        title: "Vorhaben zerlegen".to_string(),
        description,
        kind: WorkItemKind::Planning,
        status: WorkItemStatus::Pending,
        priority: 9,
        seq: crate::model::id_order(&id),
        required_role: None,
        dependencies: Vec::new(),
        acceptance_criteria: vec![
            "Mindestens ein Work Item wurde mit 'work_add_item' angelegt.".to_string(),
            "Abhängigkeiten zwischen den neuen Items sind gesetzt, wo eines auf einem \
             anderen aufbaut oder dieselben Dateien ändert — und nur dort."
                .to_string(),
            "Jedes neue Item hat prüfbare Akzeptanzkriterien.".to_string(),
        ],
        verification_policy,
        verifies: None,
        claims_promoted: false,
        // Das automatisch angelegte Planungs-Item ist immer ein Einzelagent —
        // Zerlegung ist kein Fall für einen Schwarm (§13), und der Operator
        // hatte hier ohnehin keine Gelegenheit, etwas anderes zu wählen.
        executor: ExecutorKind::SingleAgent,
        attempt_count: 0,
        max_attempts: project.budget.max_attempts_per_item,
        updated_at_ms: now_ms(),
    };
    store.submit(WorkEvent::WorkItemCreated { item })?;
    Ok(Some(id))
}

/// Arbeitet den Lauf ab, bis er fertig, blockiert, budgetiert oder
/// abgebrochen ist. Erholt sich NICHT selbst — der Aufrufer ruft vorher
/// `recovery::recover_all`, damit er den Report anzeigen kann, BEVOR der
/// Runner lostritt.
///
/// Bis zu `WorkBudget::max_parallel_agents` Versuche laufen gleichzeitig.
/// `on_progress` wird ausschließlich auf dem Thread des Aufrufers gerufen;
/// `executor` teilen sich alle Worker.
///
/// Was nichts Neues mehr starten lässt, bricht laufende Versuche nicht ab:
/// - **Abbruch** (`cancel`): die Agenten beobachten denselben Schalter und
///   beenden ihren Versuch selbst; jeder wird als unterbrochen journalt und
///   zählt nicht gegen `max_attempts`.
/// - **Request of `work pause`/`work cancel`** from another process (#297,
///   see `control`): the runner sets the same switch, so it stops like
///   Ctrl-C. A pause ends in `RunPaused`, a cancel in `RunCanceled`. Only
///   for a store with a directory; `in_memory` has nowhere to read from.
/// - **Hard error** of an attempt: the others run to their end and are
///   journaled, then the FIRST error is returned. A stop or the wall-time
///   budget still ends them early.
/// - **Wall-time budget** (`WorkBudget::max_wall_time_secs`): once it is used
///   up, the runner sets the same switch as well ([`stop_at_wall_time`]).
///   Running attempts end as interrupted, and the run pauses with
///   `BudgetExceeded`. `cancel` stays set afterwards, as after a pause.
/// - **Any other budget, a pending approval, a blocked run:** the run pauses
///   or ends only once no attempt is running any more.
pub fn run_to_completion(
    store: &Arc<WorkStore>,
    run_id: &str,
    executor: &dyn AgentExecutor,
    cfg: &RunnerConfig,
    cancel: &Cancel,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<RunOutcome, WorkError> {
    ensure_plan_item(store, run_id)?;

    let snapshot = store.snapshot();
    let run = snapshot
        .runs
        .get(run_id)
        .cloned()
        .ok_or_else(|| WorkError::NotFound(format!("Run '{run_id}'")))?;
    let project = snapshot
        .project
        .as_ref()
        .ok_or_else(|| WorkError::NotFound("Projekt".to_string()))?;
    let budget = project.budget.clone();
    // Früh statt erst nach Stunden bei der Integration: die Items arbeiten
    // in eigenen Worktrees, aber gemergt wird am Ende HIER.
    if project.git_isolation {
        ensure_integration_target_ready(&cfg.workspace, &[])?;
    }
    // From the start of the RUN, not from now: otherwise every resume would
    // reset the clock, and `max_wall_time_secs` would not bound a run that is
    // paused and resumed again and again.
    let clock = &RunClock::new(run.started_at_ms, &budget);

    // A retry can make a previously blocked run runnable again. Publish
    // the transition before assigning work so watch sees a live run.
    if run.status == RunStatus::Paused
        || (run.status == RunStatus::Completed
            && run.completion_reason == Some(CompletionReason::Blocked)
            && !snapshot.ready_items(run_id).is_empty())
    {
        store.submit(WorkEvent::RunResumed {
            run: run_id.to_string(),
            at_ms: now_ms(),
        })?;
    }

    let mut completed = Vec::new();
    let mut failed = Vec::new();
    let mut attempts_started: u32 = 0;

    // Worker-Plätze, der kleinste zuerst vergeben. Mehr Plätze als
    // `max_parallel_agents` braucht es nie: `scheduler::decide` liefert kein
    // `Run`, solange schon so viele Items laufen.
    let slots = budget.max_parallel_agents.max(1);
    let mut free_slots: Vec<u32> = (1..=slots).rev().collect();
    let mut in_flight: u32 = 0;
    // Why nothing new starts any more. Running attempts still end regularly
    // and are journaled: paid work is not thrown away.
    let switch = &StopSwitch {
        cancel,
        wall_time: AtomicBool::new(false),
    };
    let mut stop = StopState::new(switch);
    let (tx, rx) = mpsc::channel::<WorkerMessage>();
    let mut control = ControlListener::start(store.dir());
    // The due time of the retry backoff last announced, so a waiting run
    // prints one note per wait, not one per poll.
    let mut announced_backoff: Option<u64> = None;
    // Items whose wait for a person was reported (`WorkProgress::NeedsPerson`).
    // They stay in that state for the whole call: `work approve` and
    // `work reject` need the lock this run holds.
    let mut announced_waiting: Vec<WorkItemId> = Vec::new();

    std::thread::scope(|scope| loop {
        apply_control_request(&mut control, &mut stop, on_progress);
        if cancel.load(Ordering::SeqCst) {
            stop.record(StopReason::Canceled("run stopped by the stop request"));
        }

        let snapshot = store.snapshot();
        let decided_seq = snapshot.seq;
        // One clock reading for `decide` and the backoff wake-up below: a
        // retry that becomes due between two readings would otherwise be
        // neither started nor waited for.
        let decided_at_ms = now_ms();
        // After a wall-time stop `decide` still tells a run whose last attempt
        // finished in time (`Done`) from one to pause (`BudgetExhausted`).
        let ask = stop.error.is_none() && matches!(stop.reason, None | Some(StopReason::WallTime));
        let decision = match ask {
            false => None,
            true => Some(scheduler::decide(
                &snapshot,
                run_id,
                &budget,
                clock.started_at_ms(decided_at_ms),
                decided_at_ms,
            )),
        };

        let mut waiting = awaiting_human(&snapshot, run_id);
        waiting.retain(|id| !announced_waiting.contains(id));
        if !waiting.is_empty() {
            waiting.sort_by_key(|id| id_order(id));
            announced_waiting.extend(waiting.iter().cloned());
            on_progress(WorkProgress::NeedsPerson {
                reason: NoticeReason::AwaitingApproval,
                text: format!("Run {run_id} waits for approval of {}.", waiting.join(", ")),
                items: waiting,
            });
        }

        if let (Some(Decision::Run(item_id)), Some(slot)) = (&decision, free_slots.last().copied())
        {
            // Der Claim wird HIER journalt, nicht im Worker: die nächste
            // Runde von `decide` muss das Item schon als laufend sehen, sonst
            // vergäbe sie es ein zweites Mal.
            let agent_id = worker_agent_id(cfg, slot);
            let claim = match claim_attempt(
                store,
                item_id,
                &agent_id,
                &budget,
                cfg.lease_secs,
                on_progress,
            ) {
                Ok(Some(claim)) => claim,
                // A parallel attempt journaled usage that reached a limit
                // after `decide`: the next round of `decide` pauses the run.
                Ok(None) => continue,
                Err(e) => {
                    stop.fail(e);
                    continue;
                }
            };
            free_slots.pop();
            attempts_started += 1;
            in_flight += 1;
            let tx = tx.clone();
            let budget = &budget;
            // Stack wie der Haupt-Thread: bis hierher lief jeder Versuch
            // dort, ein Agent darf im Worker nicht früher an die Grenze stoßen.
            let spawned = std::thread::Builder::new()
                .name(agent_id)
                .stack_size(WORKER_STACK_BYTES)
                .spawn_scoped(scope, move || {
                    run_worker(store, claim, slot, budget, clock, cfg, executor, switch, tx)
                });
            if let Err(e) = spawned {
                // Der Claim steht im Journal, läuft aber nirgends — die
                // Lease-Recovery beim nächsten Start gibt das Item frei.
                in_flight -= 1;
                free_slots.push(slot);
                stop.fail(WorkError::Io(format!("worker thread not started: {e}")));
            }
            continue;
        }

        if in_flight > 0 {
            // Warten, bis ein Versuch endet — oder bis sich am Journal etwas
            // ändert, während ein Platz frei ist (ein Agent hat mit
            // `work_add_item` ein Item angelegt, das sofort laufen kann).
            //
            // An item in its retry backoff that becomes due while others run
            // takes a free slot then, not only after the next attempt ends.
            let wake_at = if !stop.is_stopping() && !free_slots.is_empty() {
                scheduler::next_retry_due_ms(&snapshot, run_id, &budget, decided_at_ms)
            } else {
                None
            };
            loop {
                stop_at_wall_time(clock, &mut stop, on_progress);
                // Poll for live requests even when workers are silent. Check
                // both deadlines on every message, so progress can delay
                // neither a retry nor the wall-time stop.
                let retry_in = wake_at.map(|at| Duration::from_millis(at.saturating_sub(now_ms())));
                let wall_time_in = clock.left().filter(|_| stop.reason.is_none());
                let wait = [retry_in, wall_time_in]
                    .into_iter()
                    .flatten()
                    .fold(POLL_INTERVAL, Duration::min);
                if wait.is_zero() {
                    break;
                }
                let message = match rx.recv_timeout(wait) {
                    Ok(message) => message,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        apply_control_request(&mut control, &mut stop, on_progress);
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        unreachable!("the coordinator holds a sender itself")
                    }
                };
                match message {
                    WorkerMessage::Progress(progress) => {
                        on_progress(progress);
                        if control.due() {
                            apply_control_request(&mut control, &mut stop, on_progress);
                        }
                        let may_start_more = !stop.is_stopping() && !free_slots.is_empty();
                        if may_start_more && store.snapshot().seq != decided_seq {
                            break;
                        }
                    }
                    WorkerMessage::Done {
                        slot,
                        item_id,
                        result,
                    } => {
                        in_flight -= 1;
                        free_slots.push(slot);
                        free_slots.sort_unstable_by(|a, b| b.cmp(a));
                        match result {
                            Ok(AttemptOutcome::Succeeded) => completed.push(item_id),
                            Ok(AttemptOutcome::FailedExhausted) => failed.push(item_id),
                            // Weder abgeschlossen noch gescheitert — der
                            // Scheduler entscheidet bei der nächsten Runde,
                            // ob andere Items noch vorankommen oder der Lauf
                            // auf die Freigabe wartet.
                            Ok(AttemptOutcome::FailedRetryable)
                            | Ok(AttemptOutcome::Released)
                            | Ok(AttemptOutcome::AwaitingVerification) => {}
                            Ok(AttemptOutcome::Interrupted) => {
                                stop.record(StopReason::Canceled(
                                    "attempt stopped by the stop request",
                                ));
                            }
                            Ok(AttemptOutcome::CommitFailed {
                                attempt_id,
                                message,
                            }) => {
                                stop.fail(WorkError::Invalid(format!(
                                    "Item '{item_id}': {message}"
                                )));
                                if let Err(e) = finish_commit_failure(
                                    store,
                                    item_id,
                                    &attempt_id,
                                    message,
                                    on_progress,
                                ) {
                                    stop.fail(e);
                                }
                            }
                            // Wins over any stop reason, see `StopState`.
                            Err(e) => stop.fail(e),
                        }
                        match store.checkpoint_if_due() {
                            Ok(Some(seq)) => on_progress(WorkProgress::Checkpoint { seq }),
                            Ok(None) => {}
                            Err(e) => stop.fail(e),
                        }
                        break;
                    }
                }
            }
            continue;
        }

        // Ab hier läuft kein Versuch mehr — der Lauf endet oder steht.
        if let Some(e) = stop.error.take() {
            // Best effort: the run ends here too, but `e` is what to report.
            let _ = store.checkpoint();
            return Err(e);
        }
        match stop.reason {
            Some(StopReason::Canceled(reason)) => {
                return finish_run(
                    store,
                    WorkEvent::RunPaused {
                        run: run_id.to_string(),
                        reason: reason.to_string(),
                        at_ms: now_ms(),
                    },
                    CompletionReason::Canceled,
                    completed,
                    failed,
                    attempts_started,
                );
            }
            Some(StopReason::CanceledForGood) => {
                return finish_run(
                    store,
                    WorkEvent::RunCanceled {
                        run: run_id.to_string(),
                        at_ms: now_ms(),
                    },
                    CompletionReason::Canceled,
                    completed,
                    failed,
                    attempts_started,
                );
            }
            Some(StopReason::WallTime) | None => {}
        }
        match decision.expect("ohne Stopp wurde der Scheduler befragt") {
            Decision::Done | Decision::Integrate(_) => {
                // Git-Isolation (Phase 7, §19/§26 Phase 7): BEVOR der Lauf
                // tatsächlich als erledigt gilt, bekommt er — falls noch
                // nicht geschehen — sein deterministisches Integrations-Item
                // (siehe `run_integration_item`-Doku für die Begründung,
                // warum das NICHT über die Executor-Naht läuft). Das Item
                // wird darin sofort bis zum Ende ausgeführt (gemergt oder
                // an einem Konflikt gescheitert); die nächste Runde von
                // `scheduler::decide` bewertet den Lauf danach neu.
                if run_integration_item(store, run_id, &cfg.workspace, on_progress)? {
                    let seq = store.checkpoint()?;
                    on_progress(WorkProgress::Checkpoint { seq });
                    continue;
                }
                return finish_run(
                    store,
                    WorkEvent::RunCompleted {
                        run: run_id.to_string(),
                        reason: CompletionReason::AllItemsDone,
                        at_ms: now_ms(),
                    },
                    CompletionReason::AllItemsDone,
                    completed,
                    failed,
                    attempts_started,
                );
            }
            Decision::BudgetExhausted(msg) => {
                // Pausiert, nicht abgeschlossen: der Nutzer kann das Budget
                // erhöhen und den Lauf fortsetzen.
                let text = format!("Run {run_id} stopped at a budget: {msg}.");
                let outcome = finish_run(
                    store,
                    WorkEvent::RunPaused {
                        run: run_id.to_string(),
                        reason: msg,
                        at_ms: now_ms(),
                    },
                    CompletionReason::BudgetExceeded,
                    completed,
                    failed,
                    attempts_started,
                )?;
                on_progress(WorkProgress::NeedsPerson {
                    reason: NoticeReason::Budget,
                    items: Vec::new(),
                    text,
                });
                return Ok(outcome);
            }
            Decision::Blocked(_ids) => {
                let outcome = finish_run(
                    store,
                    WorkEvent::RunCompleted {
                        run: run_id.to_string(),
                        reason: CompletionReason::Blocked,
                        at_ms: now_ms(),
                    },
                    CompletionReason::Blocked,
                    completed,
                    failed,
                    attempts_started,
                )?;
                on_progress(blocked_notice(&snapshot, run_id));
                return Ok(outcome);
            }
            Decision::AwaitingVerification(ids) => {
                // Nicht blockiert, nicht fertig — der Lauf hält an, bis eine
                // Freigabe entschieden wird (§20 des Konzepts, Phase 5a). Der
                // zurückgegebene `RunOutcome::reason` (unten geprüft von der
                // CLI) trägt `CompletionReason::AwaitingVerification` — exakt
                // wie beim Budget-Pausenfall setzt `RunPaused` selbst aber
                // KEIN `WorkRun::completion_reason` (das tun nur
                // `RunCompleted`/`RunCanceled`, siehe `state::apply`); ein
                // späteres `agentkit work status` zeigt den Grund also nicht
                // an, nur der unmittelbare `run`-Aufruf. Bestehende
                // Einschränkung, keine neue dieser Phase.
                let mut ids_sorted = ids;
                ids_sorted.sort_by_key(|id| id_order(id));
                let project_id = snapshot
                    .project
                    .as_ref()
                    .map(|p| p.id.clone())
                    .unwrap_or_default();
                let list = ids_sorted.join(", ");
                on_progress(WorkProgress::Note(format!(
                    "wartet auf Freigabe für: {list}. Freigeben mit 'agentkit work approve \
                     <item-id> -p {project_id}', ablehnen mit 'agentkit work reject <item-id> \
                     -p {project_id} --reason <text>'."
                )));
                let outcome = finish_run(
                    store,
                    WorkEvent::RunPaused {
                        run: run_id.to_string(),
                        reason: format!("wartet auf Freigabe: {list}"),
                        at_ms: now_ms(),
                    },
                    CompletionReason::AwaitingVerification,
                    completed,
                    failed,
                    attempts_started,
                )?;
                // An approval was reported when the item started to wait.
                if awaiting_human(&snapshot, run_id).is_empty() {
                    on_progress(review_missing_notice(&snapshot, run_id, ids_sorted));
                }
                return Ok(outcome);
            }
            Decision::RetryBackoff { items, until_ms } => {
                // Nothing runs, but the run goes on by itself once the wait
                // is over. Sleep in short steps, so a cancel or the wall-time
                // budget (checked by `decide`) still takes effect promptly.
                if announced_backoff != Some(until_ms) {
                    announced_backoff = Some(until_ms);
                    let mut ids = items;
                    ids.sort_by_key(|id| id_order(id));
                    let secs = until_ms.saturating_sub(now_ms()).div_ceil(1000);
                    on_progress(WorkProgress::Note(format!(
                        "retry backoff: {} waiting, next retry in {secs}s.",
                        ids.join(", ")
                    )));
                }
                let wait = until_ms.saturating_sub(now_ms()).min(BACKOFF_POLL_MS);
                std::thread::sleep(Duration::from_millis(wait));
                continue;
            }
            // `Run` ohne freien Platz kann nur heißen, dass im Journal ein
            // Item als laufend steht, das dieser Prozess nicht fährt — auch
            // das löst sich nicht von selbst.
            Decision::AtCapacity | Decision::Run(_) => {
                // Nichts ist ausführbar, obwohl der Lauf laut Scheduler weder
                // fertig noch endgültig blockiert ist: jedes offene Item
                // wartet auf eines, das ein Worker DIESES Prozesses hätte
                // weiterbringen müssen. Hier läuft aber keiner mehr, also
                // kann sich das nie von selbst auflösen. Ohne diese Bremse
                // träfe die Schleife endlos dieselbe Entscheidung und das CLI
                // hinge.
                let outcome = finish_run(
                    store,
                    WorkEvent::RunPaused {
                        run: run_id.to_string(),
                        reason: "kein ausführbares Item, Lauf steht".to_string(),
                        at_ms: now_ms(),
                    },
                    CompletionReason::Blocked,
                    completed,
                    failed,
                    attempts_started,
                )?;
                on_progress(blocked_notice(&snapshot, run_id));
                return Ok(outcome);
            }
        }
    })
}

/// The items of the run that only `work approve` or `work reject` moves on.
fn awaiting_human(state: &WorkState, run_id: &str) -> Vec<WorkItemId> {
    state
        .items
        .values()
        .filter(|it| {
            it.run_id == run_id
                && it.status == WorkItemStatus::AwaitingVerification
                && it.verification_policy == VerificationPolicy::HumanApproval
        })
        .map(|it| it.id.clone())
        .collect()
}

/// The run ended blocked: names what failed and what cannot go on.
fn blocked_notice(state: &WorkState, run_id: &str) -> WorkProgress {
    let mut items: Vec<WorkItemId> = state
        .items
        .values()
        .filter(|it| {
            it.run_id == run_id
                && !matches!(
                    it.status,
                    WorkItemStatus::Completed | WorkItemStatus::Canceled
                )
        })
        .map(|it| it.id.clone())
        .collect();
    items.sort_by_key(|id| id_order(id));
    let text = if items.is_empty() {
        // For example a plan that created no items.
        format!("Run {run_id} is blocked: no item is left to run, but no work was done.")
    } else {
        format!(
            "Run {run_id} is blocked: failed or unable to go on: {}.",
            items.join(", ")
        )
    };
    WorkProgress::NeedsPerson {
        reason: NoticeReason::Blocked,
        items,
        text,
    }
}

/// The run paused for `waiting`, none of which a person can approve: each
/// waits for the verdict of an independent review that is not there yet.
fn review_missing_notice(
    state: &WorkState,
    run_id: &str,
    mut waiting: Vec<WorkItemId>,
) -> WorkProgress {
    waiting.sort_by_key(|id| id_order(id));
    let mut reviews: Vec<WorkItemId> = state
        .items
        .values()
        .filter(|it| {
            it.status != WorkItemStatus::Completed
                && it.verifies.as_ref().is_some_and(|id| waiting.contains(id))
        })
        .map(|it| it.id.clone())
        .collect();
    reviews.sort_by_key(|id| id_order(id));
    let mut text = format!(
        "Run {run_id} stopped: {} waits for an independent review without a verdict",
        waiting.join(", ")
    );
    if !reviews.is_empty() {
        let _ = write!(text, " ({})", reviews.join(", "));
    }
    text.push('.');
    waiting.extend(reviews);
    WorkProgress::NeedsPerson {
        reason: NoticeReason::Blocked,
        items: waiting,
        text,
    }
}

/// Longest single sleep while a run waits out a retry backoff with nothing
/// running: the bound on how late a cancel is noticed.
const BACKOFF_POLL_MS: u64 = 200;

/// Stack eines Worker-Threads — die Größe, die der Haupt-Thread üblicherweise
/// hat. Der Standard für neue Threads ist ein Viertel davon.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Why somebody stopped the run, as opposed to an error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StopReason {
    /// Stopped by the user; the text is the reason in `RunPaused`.
    Canceled(&'static str),
    /// `work cancel` from another process: the run ends with `RunCanceled`
    /// and cannot be resumed.
    CanceledForGood,
    /// The wall-time budget ran out while attempts were running. How the run
    /// ends is up to `scheduler::decide` once they have ended.
    WallTime,
}

/// The coordinator's one stop state, kept until the run has ended. Error and
/// reason stand side by side: a hard error only keeps new attempts from
/// starting, so a stop that comes later must still reach the running ones,
/// while the error stays the result of the run.
struct StopState<'a> {
    switch: &'a StopSwitch<'a>,
    reason: Option<StopReason>,
    /// The FIRST hard error (configuration, journal, Git). Returned once the
    /// other attempts have ended.
    error: Option<WorkError>,
}

impl<'a> StopState<'a> {
    fn new(switch: &'a StopSwitch<'a>) -> Self {
        StopState {
            switch,
            reason: None,
            error: None,
        }
    }

    /// Nothing new may start.
    fn is_stopping(&self) -> bool {
        self.reason.is_some() || self.error.is_some()
    }

    fn fail(&mut self, error: WorkError) {
        self.error.get_or_insert(error);
    }

    /// Keeps the first reason; only a cancel for good replaces another one.
    /// Returns whether `reason` is new.
    fn record(&mut self, reason: StopReason) -> bool {
        let upgrade = reason == StopReason::CanceledForGood && self.reason != Some(reason);
        if self.reason.is_some() && !upgrade {
            return false;
        }
        self.reason = Some(reason);
        true
    }

    /// Records `reason` and stops the running attempts.
    fn stop(&mut self, reason: StopReason) -> bool {
        let new = self.record(reason);
        if new {
            // Before `cancel`, so no worker reads the wrong reason.
            let wall_time = reason == StopReason::WallTime;
            self.switch.wall_time.store(wall_time, Ordering::SeqCst);
            self.switch.cancel.store(true, Ordering::SeqCst);
        }
        new
    }
}

/// Was ein Worker dem Koordinator meldet. Nur der Koordinator ruft
/// `on_progress` — der Callback des Aufrufers ist an dessen Thread gebunden.
enum WorkerMessage {
    Progress(WorkProgress),
    /// Der Versuch ist beendet und journalt; der Platz `slot` ist wieder frei.
    Done {
        slot: u32,
        item_id: WorkItemId,
        result: Result<AttemptOutcome, WorkError>,
    },
}

/// Reason in `RunPaused` after a request of `work pause`.
const PAUSE_REQUEST_REASON: &str = "paused by 'work pause'";

/// Applies a request of `work pause`/`work cancel` (#297, see `control`):
/// sets the shared stop switch, so running agents end their attempts at their
/// next step, exactly like Ctrl-C. A cancel upgrades any other stop, a pause
/// only starts one; both also reach the workers that still run after a hard
/// error. The request stays in its file, so seeing it again changes nothing.
fn apply_control_request(
    control: &mut ControlListener,
    stop: &mut StopState<'_>,
    on_progress: &mut dyn FnMut(WorkProgress),
) {
    let (reason, note) = match control.poll() {
        Some(ControlRequest::Cancel) => (
            StopReason::CanceledForGood,
            "cancel requested by 'work cancel': stopping running attempts, then canceling the run",
        ),
        Some(ControlRequest::Pause) => (
            StopReason::Canceled(PAUSE_REQUEST_REASON),
            "pause requested by 'work pause': stopping running attempts, then pausing the run",
        ),
        None => return,
    };
    if stop.stop(reason) {
        on_progress(WorkProgress::Note(note.to_string()));
    }
}

/// The run's stop switch as the workers see it, with the reason why it is set.
struct StopSwitch<'a> {
    /// Shared with the executors: agents and verification commands watch it.
    cancel: &'a Cancel,
    /// Set before `cancel` when the wall-time budget stops the attempts, so
    /// the journal does not blame the operator.
    wall_time: AtomicBool,
}

impl StopSwitch<'_> {
    fn is_set(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// What stopped an attempt, for the journal and the next work package.
    fn reason(&self) -> &'static str {
        if self.wall_time.load(Ordering::SeqCst) {
            "attempt stopped: the wall-time budget (max_wall_time_secs) of the run is used up"
        } else {
            "attempt stopped by the stop request"
        }
    }
}

/// The wall time of a run. Goes on from the journaled start and is monotonic
/// while this process works on the run, so a change of the system clock can
/// neither use up the budget nor hand back a budget that is used up.
struct RunClock {
    /// Wall time used before this process took over the run.
    before: Duration,
    since: Instant,
    limit: Option<Duration>,
}

impl RunClock {
    fn new(started_at_ms: u64, budget: &WorkBudget) -> Self {
        RunClock {
            before: Duration::from_millis(now_ms().saturating_sub(started_at_ms)),
            since: Instant::now(),
            limit: budget.max_wall_time_secs.map(Duration::from_secs),
        }
    }

    fn elapsed(&self) -> Duration {
        self.before.saturating_add(self.since.elapsed())
    }

    /// What is left of the wall-time budget; `None` without one.
    fn left(&self) -> Option<Duration> {
        Some(self.limit?.saturating_sub(self.elapsed()))
    }

    /// The start of the run as `scheduler::decide` has to see it at `now_ms`.
    fn started_at_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.elapsed().as_millis() as u64)
    }
}

/// Stops the running attempts once the wall-time budget is used up: sets the
/// shared stop switch, so each ends at its next step, like Ctrl-C. Another
/// stop, also a Ctrl-C the coordinator has not seen yet, keeps its reason; a
/// hard error is none, the attempts it left running still end here.
fn stop_at_wall_time(
    clock: &RunClock,
    stop: &mut StopState<'_>,
    on_progress: &mut dyn FnMut(WorkProgress),
) {
    let used_up = clock.left().is_some_and(|left| left.is_zero());
    if used_up && !stop.switch.is_set() && stop.stop(StopReason::WallTime) {
        on_progress(WorkProgress::Note(
            "wall-time budget used up: stopping running attempts, then pausing the run".to_string(),
        ));
    }
}

/// Kennung des Workers auf Platz `slot`, wie sie im Journal am Versuch steht.
/// Der erste trägt die konfigurierte Kennung, die weiteren sind durchgezählt.
fn worker_agent_id(cfg: &RunnerConfig, slot: u32) -> String {
    if slot == 1 {
        cfg.agent_id.clone()
    } else {
        format!("worker-{slot}")
    }
}

/// Der Rumpf eines Worker-Threads: einen schon geclaimten Versuch ausführen,
/// bewerten und journalen, und dem Koordinator das Ergebnis melden.
#[allow(clippy::too_many_arguments)]
fn run_worker(
    store: &Arc<WorkStore>,
    claim: ClaimedAttempt,
    slot: u32,
    budget: &WorkBudget,
    clock: &RunClock,
    cfg: &RunnerConfig,
    executor: &dyn AgentExecutor,
    stop: &StopSwitch<'_>,
    tx: mpsc::Sender<WorkerMessage>,
) {
    // Meldet `Done` auch dann, wenn der Versuch panict: der Koordinator
    // wartet auf genau diese Nachricht und hinge sonst für immer. Die Panik
    // selbst reicht `std::thread::scope` danach an den Aufrufer weiter.
    struct DoneOnDrop {
        tx: mpsc::Sender<WorkerMessage>,
        slot: u32,
        item_id: WorkItemId,
        result: Option<Result<AttemptOutcome, WorkError>>,
    }
    impl Drop for DoneOnDrop {
        fn drop(&mut self) {
            let result = self.result.take().unwrap_or_else(|| {
                Err(WorkError::Invalid(format!(
                    "Worker für Item '{}' ist abgestürzt",
                    self.item_id
                )))
            });
            let _ = self.tx.send(WorkerMessage::Done {
                slot: self.slot,
                item_id: self.item_id.clone(),
                result,
            });
        }
    }
    let mut done = DoneOnDrop {
        tx: tx.clone(),
        slot,
        item_id: claim.item_id.clone(),
        result: None,
    };

    let mut on_progress = |progress: WorkProgress| {
        let _ = tx.send(WorkerMessage::Progress(progress));
    };
    let result = execute_attempt(
        store,
        &claim,
        budget,
        clock,
        cfg,
        executor,
        &mut on_progress,
    )
    .and_then(|executed| {
        record_attempt(
            store,
            &claim,
            executed,
            cfg,
            executor,
            stop,
            &mut on_progress,
        )
    });
    done.result = Some(result);
}

/// Beendet den Lauf: journalt das Abschluss-/Pause-Ereignis (der `run_id` steckt
/// schon in `event`), kompaktiert IMMER per `checkpoint()` und baut das
/// `RunOutcome`. Zusammengezogen aus fünf ehemals identischen Dreierfolgen —
/// nicht der Kürze wegen, sondern damit ein künftiger Rückgabe-Zweig den
/// Checkpoint nicht vergessen kann.
fn finish_run(
    store: &Arc<WorkStore>,
    event: WorkEvent,
    reason: CompletionReason,
    completed: Vec<WorkItemId>,
    failed: Vec<WorkItemId>,
    attempts: u32,
) -> Result<RunOutcome, WorkError> {
    store.submit(event)?;
    store.checkpoint()?;
    Ok(RunOutcome {
        reason,
        completed,
        failed,
        attempts,
    })
}

/// Legt (falls noch nicht vorhanden) das deterministische Integrations-Item
/// an und führt es SOFORT selbst aus (Phase 7, §19/§26 Phase 7) — kein Agent,
/// kein `AgentExecutor::execute`: ein Merge ist Mechanik, keine fachliche
/// Entscheidung (§31 „Deterministische Runtime, agentische Problemlösung").
///
/// Eingehängt NICHT über die Executor-Naht — die ist für Agenten-/
/// Schwarmversuche gedacht, die ein `AgentWorkPackage` bekommen und Tools
/// aufrufen; ein deterministischer Merge braucht beides nicht und hätte über
/// diese Naht nur einen Fake-Agenten vorgetäuscht. Stattdessen ruft
/// `run_to_completion` diese Funktion direkt, GENAU wenn `scheduler::decide`
/// als Nächstes `Decision::Done` melden würde (siehe dort) — also alle
/// anderen Items terminal sind, aber git_isolation an ist und noch kein
/// Integrations-Item existiert. Claim, Merge-Ausführung und Abschluss laufen
/// über dieselben `WorkEvent`s wie ein normaler Versuch (`WorkItemClaimed`,
/// `AttemptFinished`, `WorkItemCompleted`/`WorkItemFailed`) — nur mit der
/// Laufzeit selbst als Agent (`RUNTIME_AGENT_ID`), damit `agentkit work
/// items`/`events` es genauso anzeigen wie jedes andere Item.
///
/// An integration that was cut off (crash, kill, a failed journal write) left
/// its item behind; recovery sets it back to `Pending`, and the scheduler
/// answers with `Decision::Integrate`. The same item is then claimed again and
/// every branch merged again: a branch that is already in is a no-op.
///
/// Gibt `true` zurück, wenn ein Integrations-Item bis zum Ende gelaufen ist
/// (erfolgreich ODER gescheitert) — der Aufrufer muss dann die Schleife erneut
/// durchlaufen, statt den Lauf sofort abzuschließen. `false`, wenn
/// git_isolation aus ist oder das Integrations-Item schon am Ende ist (nichts
/// zu tun, der Lauf endet wie bisher).
fn run_integration_item(
    store: &Arc<WorkStore>,
    run_id: &str,
    workspace: &str,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<bool, WorkError> {
    let snapshot = store.snapshot();
    let Some(project) = snapshot.project.clone() else {
        return Ok(false);
    };
    if !project.git_isolation {
        return Ok(false);
    }
    // Ein Integrations-Item entsteht je Lauf höchstens EINMAL — auch nach
    // einem Fehlschlag (Merge-Konflikt) gibt es keinen automatischen zweiten
    // Versuch (§28: automatische Konfliktauflösung ausdrücklich nicht im
    // Umfang; `scheduler::decide` liest ein gescheitertes Integrations-Item
    // als `Blocked`, siehe dort).
    let existing = snapshot
        .items
        .values()
        .find(|it| it.run_id == run_id && it.kind == WorkItemKind::Integration);
    if existing.is_some_and(|it| it.status != WorkItemStatus::Pending) {
        return Ok(false);
    }

    // Erfolgreich abgeschlossene, git-isolierte Items dieses Laufs, in
    // Erzeugungsreihenfolge — nur sie haben einen eigenen Item-Branch (siehe
    // `run_attempt`/`GitAttemptCtx`); Review-/Planungs-Items liefen auf dem
    // Ausgangsbranch selbst und brauchen keinen Merge.
    let mut completed: Vec<&WorkItem> = snapshot
        .items
        .values()
        .filter(|it| {
            it.run_id == run_id
                && it.status == WorkItemStatus::Completed
                && it.kind.writes_workspace()
        })
        .collect();
    completed.sort_by_key(|it| it.seq);
    let merged_ids: Vec<WorkItemId> = completed.iter().map(|it| it.id.clone()).collect();

    let project_id = project.id.clone();
    let branches: Vec<String> = merged_ids
        .iter()
        .map(|id| item_branch_name(&project_id, id))
        .collect();
    // VOR dem Anlegen des Items: scheitert die Prüfung, bricht der Lauf mit
    // einer klaren Meldung ab, und ein `resume` versucht die Integration
    // erneut — ein schon angelegtes Integrations-Item bekäme keinen zweiten
    // Versuch.
    ensure_integration_target_ready(workspace, &branches)?;

    let integration_id = match existing {
        Some(it) => it.id.clone(),
        None => create_integration_item(store, run_id, &merged_ids)?,
    };

    let claimed_at = now_ms();
    let integration_id_for_claim = integration_id.clone();
    let (_, claimed_event) = store.submit_with(move |snap| {
        Ok(WorkEvent::WorkItemClaimed {
            item: integration_id_for_claim,
            agent: RUNTIME_AGENT_ID.to_string(),
            attempt: snap.next_attempt_id(),
            lease_expires_ms: claimed_at + 60_000,
            at_ms: claimed_at,
        })
    })?;
    let attempt_id = match claimed_event {
        WorkEvent::WorkItemClaimed { attempt, .. } => attempt,
        _ => unreachable!("submit_with liefert das gebaute Ereignis unverändert zurück"),
    };
    on_progress(WorkProgress::ItemStarted {
        item: integration_id.clone(),
        title: "Integration".to_string(),
        attempt: 1,
        max_attempts: 1,
    });

    let target_branch = match crate::git::current_branch(workspace) {
        Ok(b) => b,
        Err(e) => {
            return fail_integration(
                store,
                &integration_id,
                &attempt_id,
                format!("Ausgangsbranch nicht ermittelbar: {e}"),
                on_progress,
            )
            .map(|()| true);
        }
    };

    for (id, branch) in merged_ids.iter().zip(&branches) {
        let message = format!("Integration: {id} in {target_branch} mergen");
        match crate::git::merge(workspace, branch, &message) {
            Ok(crate::git::MergeOutcome::Merged) => {
                on_progress(WorkProgress::Note(format!(
                    "Integration '{integration_id}': '{id}' gemergt."
                )));
            }
            Ok(crate::git::MergeOutcome::Conflict) => {
                let files = crate::git::conflicted_files(workspace).unwrap_or_default();
                // Kein automatischer Auflösungsversuch (§28) — abbrechen und
                // dem Bediener die betroffenen Dateien nennen.
                let _ = crate::git::abort_merge(workspace);
                let reason = format!(
                    "Merge-Konflikt beim Zusammenführen von '{id}' ({branch}) in \
                     '{target_branch}': {}",
                    files.join(", ")
                );
                return fail_integration(store, &integration_id, &attempt_id, reason, on_progress)
                    .map(|()| true);
            }
            Err(e) => {
                return fail_integration(
                    store,
                    &integration_id,
                    &attempt_id,
                    format!("Merge von '{id}' ({branch}) fehlgeschlagen: {e}"),
                    on_progress,
                )
                .map(|()| true);
            }
        }
    }

    let at_ms = now_ms();
    // Code-Review-Befund 2: ein eigenes `WorkEvent::IntegrationMerged` war ein
    // No-op in `state::apply` und duplizierte nur, was hier schon feststeht —
    // Zielbranch und gemergte Items landen deshalb direkt in der `summary`
    // dieses `AttemptFinished`, die für das Integrations-Item ohnehin schon
    // eine Zusammenfassung trägt. `agentkit work status`/`items`/`events`
    // zeigen so weiterhin, was gemergt wurde: `items`/`status` über
    // `WorkItem`/`WorkAttempt` (Item bleibt `Completed`, siehe
    // `WorkEvent::WorkItemCompleted` unten), `events` über genau diese Zeile.
    store.submit(WorkEvent::AttemptFinished {
        attempt: attempt_id.clone(),
        status: AttemptStatus::Succeeded,
        summary: Some(format!(
            "{} Item(s) in '{target_branch}' gemergt: {}.",
            merged_ids.len(),
            merged_ids.join(", ")
        )),
        failure: None,
        steps: 0,
        tool_calls: 0,
        at_ms,
    })?;
    store.submit(WorkEvent::WorkItemCompleted {
        item: integration_id.clone(),
        attempt: attempt_id,
        at_ms,
    })?;
    on_progress(WorkProgress::ItemDone {
        item: integration_id,
        ok: true,
        summary: format!("{} Item(s) in '{target_branch}' gemergt.", merged_ids.len()),
    });
    Ok(true)
}

/// Journals the integration item of `run_id`, not claimed yet.
fn create_integration_item(
    store: &Arc<WorkStore>,
    run_id: &str,
    merged_ids: &[WorkItemId],
) -> Result<WorkItemId, WorkError> {
    let description = if merged_ids.is_empty() {
        "Keine git-isolierten Items abgeschlossen — nichts zu mergen.".to_string()
    } else {
        format!(
            "Merge der Item-Branches in den Ausgangsbranch, in Reihenfolge: {}.",
            merged_ids.join(", ")
        )
    };
    let run_id = run_id.to_string();
    let (_, created_event) = store.submit_with(move |snap| {
        let id = snap.next_item_id();
        Ok(WorkEvent::WorkItemCreated {
            item: WorkItem {
                id: id.clone(),
                run_id,
                title: "Integration".to_string(),
                description,
                kind: WorkItemKind::Integration,
                status: WorkItemStatus::Pending,
                priority: 9,
                seq: id_order(&id),
                required_role: None,
                dependencies: Vec::new(),
                acceptance_criteria: Vec::new(),
                verification_policy: VerificationPolicy::None,
                verifies: None,
                claims_promoted: false,
                executor: ExecutorKind::SingleAgent,
                attempt_count: 0,
                // Kein automatischer zweiter Versuch (§28) — ein Konflikt
                // beendet den Lauf blockiert, siehe `scheduler::decide`.
                max_attempts: 1,
                updated_at_ms: now_ms(),
            },
        })
    })?;
    match created_event {
        WorkEvent::WorkItemCreated { item } => Ok(item.id),
        _ => unreachable!("submit_with liefert das gebaute Ereignis unverändert zurück"),
    }
}

/// Prüft, dass der Arbeitsbaum des Bedieners die Integration aufnehmen kann:
/// sauber und auf einem Branch. Die Items selbst arbeiten in eigenen
/// Worktrees und berühren diesen Arbeitsbaum nicht — der Merge am Ende schon.
///
/// - **Nicht sauber:** uncommittete Änderungen sähe kein Agent (ein Worktree
///   startet auf einem Commit), und der Merge könnte an ihnen scheitern.
///   `.agentkit` (die Buchführung der Laufzeit) zählt nicht, siehe
///   `git::is_clean`.
/// - **Changes beside the workspace that block the merge:** the check above
///   sees only the workspace, but `git merge` refuses over any staged change in
///   the repository, and over an unstaged one in a file the branches change.
/// - **Losgelöster HEAD:** ohne ausgecheckten Branch gibt es nichts, wohinein
///   die Item-Branches gemergt werden könnten.
/// - **A merge in progress:** the process ended inside a merge. Only the person
///   knows whether it is theirs, so the message names the way out.
///
/// Alles drei ist ein Bedienungsfehler, kein fachlicher Fehlschlag — ein harter
/// `WorkError`, kein Versuch wird verbraucht.
fn ensure_integration_target_ready(workspace: &str, branches: &[String]) -> Result<(), WorkError> {
    if crate::git::merge_in_progress(workspace) {
        return Err(WorkError::Invalid(format!(
            "A merge is still in progress in '{workspace}', maybe from an integration that was \
             interrupted. End it with 'git merge --abort' and continue the run: the integration \
             then merges the item branches again."
        )));
    }
    match crate::git::is_clean(workspace) {
        Ok(true) => {}
        Ok(false) => {
            return Err(WorkError::Invalid(format!(
                "Arbeitsbaum von '{workspace}' ist nicht sauber — unter Git-Isolation arbeiten \
                 die Items in eigenen Worktrees auf dem committeten Stand, und ihre Branches \
                 werden am Ende hierher gemergt. Committe oder sichere die Änderungen ('git \
                 stash'), bevor der Lauf fortgesetzt wird."
            )));
        }
        Err(e) => {
            return Err(WorkError::Invalid(format!(
                "Arbeitsbaum-Status von '{workspace}' nicht prüfbar — {e}"
            )));
        }
    }
    let blockers = crate::git::merge_blockers(workspace, branches).map_err(WorkError::Invalid)?;
    if !blockers.is_empty() {
        const SHOWN: usize = 5;
        let mut names = blockers[..blockers.len().min(SHOWN)].join(", ");
        if blockers.len() > SHOWN {
            names.push_str(&format!(" and {} more", blockers.len() - SHOWN));
        }
        return Err(WorkError::Invalid(format!(
            "The repository of '{workspace}' has uncommitted changes outside the workspace that \
             keep Git from merging the item branches: {}. Commit them or take them back, then \
             continue the run.",
            agentkit::printable_line(&names)
        )));
    }
    match crate::git::current_branch(workspace) {
        Ok(branch) if branch == "HEAD" => Err(WorkError::Invalid(format!(
            "Das Repository von '{workspace}' steht auf einem losgelösten HEAD (kein Branch \
             ausgecheckt) — Git-Isolation braucht einen Ausgangsbranch, in den die \
             Item-Branches am Ende gemergt werden. Wechsle auf einen Branch ('git switch \
             <branch>' oder 'git switch -c <neuer-branch>') und setze den Lauf fort."
        ))),
        Ok(_) => Ok(()),
        Err(e) => Err(WorkError::Invalid(format!(
            "Aktueller Branch von '{workspace}' nicht ermittelbar — {e}"
        ))),
    }
}

/// Schließt einen gescheiterten Merge-Versuch des Integrations-Items ab —
/// derselbe Mechanismus wie jeder andere fachliche Fehlschlag
/// (`recovery::finish_failed_attempt`, siehe dort). `max_attempts` ist beim
/// Integrations-Item immer 1 (siehe [`run_integration_item`]): die
/// Freigabe-Closure wird von `finish_failed_attempt` nur aufgerufen, wenn
/// nach dem gerade journalten Fehlschlag noch Versuche übrig sind — das ist
/// hier nie der Fall, ein Merge-Konflikt bekommt keinen automatischen
/// zweiten Versuch (§28).
fn fail_integration(
    store: &Arc<WorkStore>,
    item_id: &WorkItemId,
    attempt_id: &AttemptId,
    reason: String,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<(), WorkError> {
    let at_ms = now_ms();
    store.submit(WorkEvent::AttemptFinished {
        attempt: attempt_id.clone(),
        status: AttemptStatus::Failed,
        summary: None,
        failure: Some(FailureInfo {
            kind: FailureKind::MergeConflict,
            message: reason.clone(),
        }),
        steps: 0,
        tool_calls: 0,
        at_ms,
    })?;
    crate::recovery::finish_failed_attempt(
        store,
        item_id,
        attempt_id,
        |_item| {
            unreachable!("Integrations-Item hat max_attempts == 1 — nach dem ersten Fehlschlag immer erschöpft")
        },
        at_ms,
    )?;
    on_progress(WorkProgress::ItemDone {
        item: item_id.clone(),
        ok: false,
        summary: reason,
    });
    Ok(())
}

/// Git-Isolation EINES Versuchs (§19 — siehe `agentkit_work/README.md`
/// Abschnitt „Git-Isolation"). `Inactive`, wenn `WorkProject::git_isolation`
/// aus ist oder dieses Item nicht schreibt (`WorkItemKind::writes_workspace`);
/// sonst `Active`: das Item hat einen eigenen Git-Worktree auf seinem Branch,
/// und der Agent arbeitet DORT, nicht im Arbeitsbaum des Bedieners.
///
/// Ein eigener Arbeitsbaum je Item ist die Voraussetzung dafür, dass mehrere
/// Versuche gleichzeitig laufen können — ein Branchwechsel im EINEN
/// Arbeitsbaum (der Zuschnitt vor den parallelen Workern) ließ nur einen
/// Schreiber zu. Er gilt bewusst auch bei einem einzigen Worker: zwei
/// Isolationsmechanismen nebeneinander wären doppelter Code für dasselbe
/// Ergebnis.
enum GitAttemptCtx {
    Inactive,
    Active(ActiveGitAttempt),
}

struct ActiveGitAttempt {
    /// Workspace des Projekts im Arbeitsbaum des Bedieners — von hier aus
    /// verwaltet Git die Worktrees.
    repo_workspace: String,
    /// Wurzel des Worktrees dieses Items.
    worktree: std::path::PathBuf,
    /// Workspace des Agenten: der Worktree, plus derselbe Unterordner, in dem
    /// der Projekt-Workspace im Repository liegt.
    workspace: String,
    branch: String,
    /// Tip of the item branch when the attempt starts, after the predecessor
    /// merges: the commits of earlier attempts are below it, so the rollback
    /// of this attempt never drops them.
    rollback_point: String,
    /// What the verifier's diff compares the branch with: the base revision
    /// with the finished predecessors merged in. Unlike `rollback_point` it
    /// stays there on a retry, so a rejected attempt's commit, still on the
    /// branch and merged with it later, stays in the diff
    /// ([`item_diff_base`]).
    diff_base: String,
    /// The [`crate::git::fingerprint`] of the worktree before the agent starts,
    /// if it holds uncommitted work of an earlier attempt. `None` when there is
    /// none, also when the worktree had to be created anew.
    kept_work: Option<String>,
}

impl ActiveGitAttempt {
    /// Records the state that the attempt finds: the rollback point and the
    /// fingerprint of the uncommitted work it continues on.
    fn start(&mut self) -> Result<(), WorkError> {
        self.rollback_point =
            crate::git::current_commit(&self.workspace).map_err(WorkError::Invalid)?;
        self.kept_work = Some(fingerprint(&self.worktree)?);
        Ok(())
    }
}

/// The state of an item's worktree, see [`crate::git::fingerprint`].
fn fingerprint(worktree: &std::path::Path) -> Result<String, WorkError> {
    crate::git::fingerprint(worktree, &beside_worktree(worktree, "index"))
        .map_err(WorkError::Invalid)
}

/// `<item>.<suffix>` next to the worktree of an item, for files of the runtime.
fn beside_worktree(worktree: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut name = worktree.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    name.into()
}

/// Writes down, before the agent starts, what an attempt after an uncommitted
/// result found in the worktree. If the process dies, the recovery sees from it
/// whether the agent changed anything ([`crashed_attempt_kept_work`]).
fn note_kept_work(
    worktree: &std::path::Path,
    attempt_id: &AttemptId,
    git: &GitAttemptCtx,
) -> Result<(), WorkError> {
    let kept = match git {
        GitAttemptCtx::Active(a) => a.kept_work.as_deref(),
        GitAttemptCtx::Inactive => None,
    };
    let path = beside_worktree(worktree, "kept");
    let text = format!("{attempt_id}\n{}\n", kept.unwrap_or("-"));
    std::fs::write(&path, text)
        .map_err(|e| WorkError::Invalid(format!("cannot write '{}': {e}", path.display())))
}

/// Whether an attempt that died with its process left the uncommitted work of
/// the attempt before it untouched. Without a note of this attempt
/// ([`note_kept_work`]) its agent never started.
pub(crate) fn crashed_attempt_kept_work(
    store: &WorkStore,
    item_id: &WorkItemId,
    attempt_id: &AttemptId,
) -> Result<bool, WorkError> {
    let state = store.snapshot();
    let Some(project) = state.project.as_ref().filter(|p| p.git_isolation) else {
        return Ok(false);
    };
    let worktree = item_worktree(store, &project.workspace, item_id);
    if !last_attempt_left_uncommitted_work(&state, item_id) || !worktree.join(".git").exists() {
        return Ok(false);
    }
    let note = std::fs::read_to_string(beside_worktree(&worktree, "kept")).unwrap_or_default();
    match note.trim_end().split_once('\n') {
        Some((id, found)) if id == attempt_id => {
            Ok(found != "-" && fingerprint(&worktree)? == found)
        }
        _ => crate::git::has_uncommitted_work(&worktree.to_string_lossy())
            .map_err(WorkError::Invalid),
    }
}

/// Added to the reason of an attempt that left the uncommitted work of an
/// earlier one untouched.
pub(crate) const WORK_KEPT: &str = "The uncommitted result of an earlier attempt stays in the \
                                    worktree, and the next attempt continues on it.";

impl GitAttemptCtx {
    /// Whether the worktree still holds exactly the uncommitted work of an
    /// earlier attempt that this one found. Then there is nothing to roll back,
    /// and Git has no copy of what a rollback would delete.
    fn work_is_untouched(&self) -> Result<bool, WorkError> {
        match self {
            GitAttemptCtx::Active(ActiveGitAttempt {
                worktree,
                kept_work: Some(found),
                ..
            }) => Ok(&fingerprint(worktree)? == found),
            _ => Ok(false),
        }
    }

    /// Prepare a clean worktree for an attempt. Persistent projects mark
    /// new branches with their store directory so cleanup can identify them.
    ///
    /// Merge [`dependency_branches`] in item ID order, allowing fast-forward.
    /// With no dependencies the first attempt starts at `base_revision`, with
    /// one at that predecessor's tip. A retry starts at the tip the previous
    /// attempts left; repeating the merges is harmless. The tip after the
    /// merges is the rollback point of every attempt.
    ///
    /// The inner error indicates a conflict between predecessors, with its
    /// message. It fails the attempt with `FailureKind::MergeConflict` and
    /// removes the worktree, unless that holds uncommitted work of an earlier
    /// attempt: then the context stays active, and the work is kept.
    fn prepare(
        state: &WorkState,
        item: &WorkItem,
        project_id: &str,
        base_revision: Option<&str>,
        workspace: &str,
        store: &WorkStore,
    ) -> Result<Result<Self, (String, Self)>, WorkError> {
        let project_git_isolation = state.project.as_ref().is_some_and(|p| p.git_isolation);
        if !project_git_isolation || !item.kind.writes_workspace() {
            return Ok(Ok(GitAttemptCtx::Inactive));
        }
        let Some(start_point) = base_revision else {
            return Err(WorkError::Invalid(format!(
                "Item '{}': kein Ausgangs-Commit bekannt ('base_revision' des Laufs fehlt) — \
                 Git-Isolation braucht einen bestehenden Commit als Startpunkt.",
                item.id
            )));
        };
        let invalid =
            |what: &str, e: String| WorkError::Invalid(format!("Item '{}': {what} — {e}", item.id));
        let branch = item_branch_name(project_id, &item.id);
        let worktree = item_worktree(store, workspace, &item.id);
        let prefix = crate::git::workspace_prefix(workspace)
            .map_err(|e| invalid("Lage des Workspace im Repository nicht ermittelbar", e))?;
        // Finished work that could not be committed is not a leftover to
        // discard: this attempt continues on it.
        let continues_uncommitted = last_attempt_left_uncommitted_work(state, &item.id)
            && crate::git::has_project_worktree(workspace, &worktree, &branch, store.dir())
                .map_err(|e| invalid(&format!("cannot reuse the worktree of '{branch}'"), e))?;
        if !continues_uncommitted {
            crate::git::ensure_project_worktree(
                workspace,
                &worktree,
                &branch,
                start_point,
                store.dir(),
            )
            .map_err(|e| invalid(&format!("cannot prepare worktree for '{branch}'"), e))?;
        }
        let agent_workspace = worktree.join(&prefix);
        // Ein Workspace-Unterordner ohne verfolgte Datei existiert im frisch
        // ausgecheckten Worktree noch nicht.
        std::fs::create_dir_all(&agent_workspace)
            .map_err(|e| invalid("Workspace im Worktree nicht anlegbar", e.to_string()))?;
        let mut active = ActiveGitAttempt {
            repo_workspace: workspace.to_string(),
            worktree,
            workspace: agent_workspace.to_string_lossy().to_string(),
            branch,
            rollback_point: String::new(),
            diff_base: start_point.to_string(),
            kept_work: None,
        };
        let holds_work = continues_uncommitted
            && crate::git::has_uncommitted_work(&active.workspace).map_err(WorkError::Invalid)?;
        let dependencies = dependency_branches(state, item, project_id);
        for (dep_id, dep_branch) in &dependencies {
            // Ein Vorgänger ohne Branch (z. B. aus einem Lauf, der ihn nie
            // angelegt hat) hat nichts beizutragen.
            if !crate::git::branch_exists(workspace, dep_branch).unwrap_or(false) {
                continue;
            }
            let message = format!("Vorgänger {dep_id} in {} übernehmen", active.branch);
            match crate::git::merge_fast_forward(&active.workspace, dep_branch, &message) {
                Ok(crate::git::MergeOutcome::Merged) => {}
                Ok(crate::git::MergeOutcome::Conflict) => {
                    let files = crate::git::conflicted_files(&active.workspace).unwrap_or_default();
                    let branch = active.branch.clone();
                    crate::git::abort_merge(&active.workspace).map_err(WorkError::Invalid)?;
                    let git = if holds_work {
                        active.start()?;
                        GitAttemptCtx::Active(active)
                    } else {
                        GitAttemptCtx::Active(active)
                            .release()
                            .map_err(WorkError::Invalid)?;
                        GitAttemptCtx::Inactive
                    };
                    let message = format!(
                        "Merge-Konflikt beim Übernehmen des Vorgängers '{dep_id}' ({dep_branch}) \
                         in '{branch}': {}. Die Vorgänger dieses Items widersprechen sich in \
                         diesen Dateien — das kann nur von Hand aufgelöst werden.",
                        files.join(", ")
                    );
                    return Ok(Err((message, git)));
                }
                Err(e) => {
                    return Err(invalid(
                        &format!("Vorgänger '{dep_id}' ({dep_branch}) nicht übernehmbar"),
                        e,
                    ));
                }
            }
        }
        if holds_work {
            active.start()?;
        } else {
            active.rollback_point =
                crate::git::current_commit(&active.workspace).map_err(WorkError::Invalid)?;
        }
        if !dependencies.is_empty() {
            let mut bases = vec![start_point.to_string()];
            for (_, dep_branch) in &dependencies {
                if crate::git::branch_exists(workspace, dep_branch).unwrap_or(false) {
                    bases.push(format!("refs/heads/{dep_branch}"));
                }
            }
            active.diff_base = item_diff_base(&active.workspace, &bases)
                .unwrap_or_else(|| active.rollback_point.clone());
        }
        Ok(Ok(GitAttemptCtx::Active(active)))
    }

    fn is_active(&self) -> bool {
        matches!(self, GitAttemptCtx::Active(_))
    }

    fn branch_name(&self) -> Option<&str> {
        match self {
            GitAttemptCtx::Active(a) => Some(&a.branch),
            GitAttemptCtx::Inactive => None,
        }
    }

    /// The commit the attempt's worktree is on. `None` when `Inactive`.
    fn tip(&self) -> Result<Option<String>, WorkError> {
        match self {
            GitAttemptCtx::Active(a) => crate::git::current_commit(&a.workspace)
                .map(Some)
                .map_err(WorkError::Invalid),
            GitAttemptCtx::Inactive => Ok(None),
        }
    }

    /// The problem when the item branch no longer contains `tip`, the result
    /// of an earlier [`Self::tip`]; else `None`.
    fn lost_commit(&self, tip: Option<&str>) -> Result<Option<String>, WorkError> {
        let (GitAttemptCtx::Active(a), Some(tip)) = (self, tip) else {
            return Ok(None);
        };
        let kept = crate::git::branch_contains(&a.repo_workspace, &a.branch, tip)
            .map_err(WorkError::Invalid)?;
        Ok((!kept).then(|| format!("commit '{tip}' is no longer in branch '{}'", a.branch)))
    }

    /// Workspace des Agenten im Worktree — `None` ohne Git-Isolation, dann
    /// arbeitet der Versuch im Workspace des Projekts.
    fn workspace(&self) -> Option<&str> {
        match self {
            GitAttemptCtx::Active(a) => Some(&a.workspace),
            GitAttemptCtx::Inactive => None,
        }
    }

    /// The command that shows what this item's branch changes against its
    /// starting point (the base revision with the finished predecessors
    /// merged in), so the predecessors' own changes stay out. The branch is
    /// named in full (`refs/heads/…`), so a tag of the same name cannot
    /// stand in for it; diff drivers and textconv filters stay off as in
    /// [`crate::git::diff`]. `None` without Git isolation.
    fn diff_command(&self) -> Option<String> {
        match self {
            GitAttemptCtx::Active(a) => Some(format!(
                "git diff --no-ext-diff --no-textconv {} refs/heads/{}",
                a.diff_base, a.branch
            )),
            GitAttemptCtx::Inactive => None,
        }
    }

    /// What a verifier gets about the code of this item: the diff of
    /// [`Self::diff_command`] as a Markdown block, capped at
    /// [`REVIEW_DIFF_MAX_BYTES`]. Called after the commit of a successful
    /// attempt. `None` without Git isolation: then the verifier reads the
    /// shared workspace, which holds the changes. A failing `git diff` gives
    /// a note instead of an error: the verifier still has the artifacts, and
    /// an attempt that already succeeded must not fail over its review aid.
    fn review_diff(&self) -> Option<String> {
        let GitAttemptCtx::Active(a) = self else {
            return None;
        };
        let command = self.diff_command()?;
        Some(
            match crate::git::diff(
                &a.workspace,
                &a.diff_base,
                &format!("refs/heads/{}", a.branch),
                REVIEW_DIFF_MAX_BYTES,
            ) {
                Ok((text, cut)) => format_review_diff(&command, &text, cut),
                Err(e) => format!(
                    "The diff of branch `{}` is not available: {e}. Judge the result from the \
                     artifacts.\n",
                    a.branch
                ),
            },
        )
    }

    /// Stages and commits. The caller is [`record_success`], before it
    /// journals the success and before any verification policy: the commit
    /// belongs to the attempt itself, whatever a check decides later. The
    /// error is a message for the attempt's failure; the changes then stay
    /// uncommitted in the worktree. `Ok(None)` when `Inactive` or when
    /// nothing changed, neither is an error.
    fn commit(&self, item_title: &str, attempt_number: u32) -> Result<Option<String>, String> {
        let GitAttemptCtx::Active(a) = self else {
            return Ok(None);
        };
        // The agent may have switched branches; a commit there would never
        // reach the integration.
        let current = crate::git::current_branch(&a.workspace)?;
        if current != a.branch {
            return Err(format!(
                "the result was not committed: {}.",
                crate::delivery::wrong_branch(&current, &a.branch, &a.worktree)
            ));
        }
        let message = format!("{item_title} (Versuch {attempt_number})");
        crate::git::commit_all(&a.workspace, &message).map_err(|e| {
            format!(
                "the result could not be committed on branch '{}': {e}. The changes stay \
                 uncommitted in the worktree '{}', and the next attempt continues on them.",
                a.branch,
                a.worktree.display()
            )
        })
    }

    /// Verwirft die Änderungen des Versuchs (Rollback aus §19) — Aufrufer ist
    /// [`record_failure`]/[`record_interrupted`]: ein gescheiterter oder
    /// unterbrochener Versuch darf den NÄCHSTEN nicht vergiften. Verworfen,
    /// nicht aufgehoben: die Diagnose steht ohnehin im Journal (`Failure` am
    /// Attempt) und in den bereits journalten Artefakten, nicht im
    /// Arbeitsbaum. Trifft nur den Worktree des Items. Ein No-Op bei
    /// `Inactive`.
    fn discard(&self) -> Result<(), WorkError> {
        let GitAttemptCtx::Active(a) = self else {
            return Ok(());
        };
        crate::git::discard_changes(&a.workspace, &a.rollback_point).map_err(WorkError::Invalid)
    }

    /// Entfernt den Worktree des Items; der Branch bleibt (die Integration
    /// mergt ihn, die Provenance verweist auf ihn). Aufrufer ist
    /// [`run_attempt`], sobald für dieses Item kein weiterer Versuch
    /// unmittelbar ansteht — ein Worktree ist eine volle Arbeitskopie samt
    /// Build-Verzeichnis und soll nicht liegen bleiben. Ein No-Op bei
    /// `Inactive`.
    fn release(&self) -> Result<(), String> {
        let GitAttemptCtx::Active(a) = self else {
            return Ok(());
        };
        crate::git::remove_worktree(&a.repo_workspace, &a.worktree)
    }
}

/// Upper bound for the diff text a verifier gets ([`format_review_diff`]).
/// The brief of an independent review is journaled as the review item's
/// description, and both briefs go to a model: a diff of a mass rename or a
/// generated file must not blow up either. 32 KiB keeps an ordinary change
/// whole; the cut names the command for the full diff.
const REVIEW_DIFF_MAX_BYTES: usize = 32 * 1024;

/// Formats the diff of an item branch for a verifier: the command that made
/// it, then the text in a fenced block, cut at a line end below
/// [`REVIEW_DIFF_MAX_BYTES`]. `cut`: Git's output was already cut when read
/// ([`crate::git::diff`]).
fn format_review_diff(command: &str, diff: &str, cut: bool) -> String {
    if diff.trim().is_empty() {
        return format!(
            "`{command}` is empty: the item branch changes no tracked file against its \
             starting point.\n"
        );
    }
    let shown = truncate_at_line(diff, REVIEW_DIFF_MAX_BYTES);
    // A fence longer than any backtick run in the diff, so a Markdown file
    // in the change cannot close the block early.
    let longest_run = shown.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    let mut out = format!(
        "`{command}` (the item branch against its starting point: the base revision with the \
         branches of finished predecessors merged in):\n\n{fence}diff\n{}\n{fence}\n",
        shown.trim_end_matches('\n')
    );
    if cut || shown.len() < diff.len() {
        writeln!(
            out,
            "\nThe diff is cut after {} bytes. The full diff is `{command}`.",
            shown.len()
        )
        .unwrap();
    }
    out
}

/// The commit the item's diff starts from when it has predecessors: the
/// parent of the oldest commit the item branch adds to `bases` (the base
/// revision and the predecessors' branches). That commit was made on the
/// state right after the predecessor merges, and a retry's merges are
/// no-ops, so its parent is the starting point of every attempt. Read from
/// Git, not from the journal: a process that dies between the commit and its
/// journal entry leaves a commit only Git knows. `None` when the branch has
/// no commit of its own yet; then the current commit after the merges is
/// that point.
fn item_diff_base(workspace: &str, bases: &[String]) -> Option<String> {
    let first = crate::git::first_own_commit(workspace, bases).ok()??;
    crate::git::parent_commit(workspace, &first).ok()
}

/// Whether the latest finished attempt of the item left its result
/// uncommitted in the worktree ([`FailureKind::CommitFailure`]).
fn last_attempt_left_uncommitted_work(state: &WorkState, item_id: &WorkItemId) -> bool {
    state
        .attempts
        .values()
        .filter(|a| &a.work_item_id == item_id && a.finished_at_ms.is_some())
        .max_by_key(|a| id_order(&a.id))
        .and_then(|a| a.failure.as_ref())
        .is_some_and(|f| f.kind == FailureKind::CommitFailure)
}

/// The longest prefix of `text` up to `max` bytes that ends at a line end;
/// a first line longer than `max` is cut at a character boundary instead.
fn truncate_at_line(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    match text[..end].rfind('\n') {
        Some(newline) => &text[..=newline],
        None => &text[..end],
    }
}

/// Die Item-Branches, auf denen `item` aufbaut: seine abgeschlossenen,
/// git-isolierten Abhängigkeiten, nach Item-ID sortiert (deterministisch).
/// Durch eine NICHT isolierte Abhängigkeit (Review, Planung) wird
/// hindurchgegriffen — sie hat keinen eigenen Branch, ihre Vorgänger aber
/// schon. Transitiv Entferntes braucht keine eigene Suche: der Branch eines
/// Vorgängers enthält dessen Vorgänger bereits.
fn dependency_branches(
    state: &WorkState,
    item: &WorkItem,
    project_id: &str,
) -> Vec<(WorkItemId, String)> {
    let mut found: Vec<WorkItemId> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<&WorkItemId> = item.dependencies.iter().collect();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(dep) = state.items.get(id) else {
            continue;
        };
        if !dep.kind.writes_workspace() {
            stack.extend(dep.dependencies.iter());
        } else if dep.status == WorkItemStatus::Completed {
            found.push(id.clone());
        }
    }
    found.sort_by_key(|id| id_order(id));
    found
        .into_iter()
        .map(|id| {
            let branch = item_branch_name(project_id, &id);
            (id, branch)
        })
        .collect()
}

/// Was jede `record_*`-Journalfunktion über den Versuch braucht — nur
/// zusammengefasst, damit die drei Funktionen nicht dieselben Parameter
/// einzeln durchreichen (sonst überschritte `record_success` allein mit Git-
/// Isolation clippys `too_many_arguments`-Schwelle). Kein eigenes Verhalten,
/// reine Bündelung. `title`/`attempt_number` werden nur für die Commit-
/// Nachricht gebraucht (`record_success`), `git` (Phase 7) außerdem für den
/// Rollback in `record_failure`/`record_interrupted` — beide Konsumenten
/// bekommen trotzdem alle Felder, um nicht drei fast identische Varianten
/// dieser Struktur zu pflegen. `workspace` ist das Verzeichnis, in dem der
/// Versuch TATSÄCHLICH gearbeitet hat — unter Git-Isolation der Worktree des
/// Items, sonst der Workspace des Projekts; dort läuft auch das Prüfkommando.
struct AttemptOutcomeMeta<'a> {
    item_id: WorkItemId,
    attempt_id: AttemptId,
    steps: u32,
    tool_calls: u32,
    at_ms: u64,
    title: String,
    attempt_number: u32,
    workspace: String,
    git: &'a GitAttemptCtx,
    /// The run's stop switch: the synchronous checks look at it before each
    /// check, during a verification command and after a peer review.
    stop: &'a StopSwitch<'a>,
    /// `WorkToolCtx::artifacts_dir` of the attempt ([`attempt_artifacts_dir`]),
    /// for the brief of a peer review.
    artifacts_dir: std::path::PathBuf,
}

/// Was der Claim über einen Versuch festhält — alles, was die folgenden
/// Schritte brauchen, ohne den Zustand noch einmal zu befragen.
struct ClaimedAttempt {
    item_id: WorkItemId,
    attempt_id: AttemptId,
    attempt_number: u32,
    /// Kennung des Workers, der den Versuch fährt (`WorkAttempt::agent_id`).
    agent_id: String,
    claimed_at_ms: u64,
    /// Zahl der Items VOR diesem Versuch — Grundlage für die Prüfung, ob ein
    /// Planungsversuch wirklich etwas angelegt hat. Der Vergleich ist
    /// verlässlich, weil eine Zerlegung exklusiv läuft (siehe
    /// `scheduler::decide`): währenddessen legt kein anderer Agent Items an.
    items_before: usize,
}

/// Was die Ausführung eines Versuchs hinterlässt: das Rohergebnis, noch
/// unbewertet. Die Bewertung (Erfolg, Fehlschlag, Abbruch) und das Journalen
/// sind Sache von [`record_attempt`].
struct ExecutedAttempt {
    pkg: AgentWorkPackage,
    git: GitAttemptCtx,
    result: AttemptResult,
    steps: u32,
    tool_calls: u32,
    /// Whether the attempt made any model call.
    called_model: bool,
}

enum AttemptResult {
    /// Der Executor ist zurückgekehrt: seine Antwort (bzw. der Grund, aus dem
    /// der Lauf gar nicht zustande kam) und ein eventuelles `work_submit`.
    Finished {
        response: Result<String, String>,
        submission: Option<WorkSubmission>,
        literal_cancel: bool,
    },
    /// Die Vorgänger dieses Items lassen sich nicht konfliktfrei
    /// zusammenführen — der Versuch scheitert, BEVOR ein Agent auf einem
    /// halben Stand losarbeitet.
    MergeConflict(String),
}

impl AttemptResult {
    /// Whether [`record_attempt`] would take this result as a success.
    fn is_usable(&self) -> bool {
        let AttemptResult::Finished {
            response: Ok(answer),
            submission,
            literal_cancel,
        } = self
        else {
            return false;
        };
        match submission {
            Some(submission) => submission.criteria.iter().all(|c| c.met),
            None => match answer.trim() {
                "" | "(keine Antwort)" | "(max_steps erreicht)" => false,
                "(abgebrochen)" => *literal_cancel,
                _ => true,
            },
        }
    }
}

/// Beansprucht `item_id` für `agent_id`: legt Versuch und Lease an und meldet
/// den Start. Atomar — `state::apply` lehnt einen Claim auf ein Item ab, das
/// schon läuft.
fn claim_attempt(
    store: &Arc<WorkStore>,
    item_id: &WorkItemId,
    agent_id: &str,
    budget: &WorkBudget,
    lease_secs: u64,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<Option<ClaimedAttempt>, WorkError> {
    let before = store.snapshot();
    // Nur die Referenz halten: das ganze Item (Beschreibung, Abhängigkeiten,
    // Kriterien) klonen wäre hier verschwendet, gebraucht werden nur diese
    // drei Felder für die `ItemStarted`-Meldung.
    let item_before = before
        .items
        .get(item_id)
        .ok_or_else(|| WorkError::NotFound(format!("WorkItem '{item_id}'")))?;
    let attempt_number = item_before.attempt_count + 1;
    let max_attempts_before = item_before.max_attempts;
    let title_before = item_before.title.clone();
    let is_planning = item_before.kind == WorkItemKind::Planning;
    let items_before = before.items.len();

    let claimed_at = now_ms();
    let lease_expires_ms = claimed_at + lease_secs * 1000;
    let item_id_for_claim = item_id.clone();
    let agent_for_claim = agent_id.to_string();
    // ID-Vergabe im Schreiber-Lock (`submit_with`), nicht aus `before`
    // (Snapshot außerhalb des Locks): Agenten anderer Versuche schreiben
    // gleichzeitig ins Journal (`work_add_item`, `work_artifact`).
    // The usage limits once more, under the writer lock: a parallel attempt
    // may have journaled usage that reached one since `decide` read its
    // snapshot. Without this check an attempt could start after the limit.
    let mut limit_reached = false;
    let claimed = store.submit_with(|snapshot| {
        if scheduler::usage_limit_reached(snapshot, budget).is_some() {
            limit_reached = true;
            return Err(WorkError::Invalid("usage limit reached".to_string()));
        }
        Ok(WorkEvent::WorkItemClaimed {
            item: item_id_for_claim,
            agent: agent_for_claim,
            attempt: snapshot.next_attempt_id(),
            lease_expires_ms,
            at_ms: claimed_at,
        })
    });
    if limit_reached {
        return Ok(None);
    }
    let (_, claimed_event) = claimed?;
    let attempt_id: AttemptId = match claimed_event {
        WorkEvent::WorkItemClaimed { attempt, .. } => attempt,
        _ => unreachable!("submit_with liefert das gebaute Ereignis unverändert zurück"),
    };
    on_progress(WorkProgress::ItemStarted {
        item: item_id.clone(),
        title: title_before,
        attempt: attempt_number,
        max_attempts: max_attempts_before,
    });
    if is_planning {
        discard_earlier_plans(store, item_id, &attempt_id, on_progress)?;
    }
    Ok(Some(ClaimedAttempt {
        item_id: item_id.clone(),
        attempt_id,
        attempt_number,
        agent_id: agent_id.to_string(),
        claimed_at_ms: claimed_at,
        items_before,
    }))
}

/// Cancels what earlier attempts of the planning item `plan` left behind. The
/// new attempt decomposes the project from scratch and is not told about those
/// items, so the run would otherwise carry out both plans. This happens at the
/// start of the next attempt, whatever ended the last one (failure,
/// interruption, crash); a planning attempt runs exclusively, so no item can
/// start in between.
fn discard_earlier_plans(
    store: &Arc<WorkStore>,
    plan: &WorkItemId,
    attempt: &AttemptId,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<(), WorkError> {
    if store
        .snapshot()
        .leftover_plan_items(plan, attempt)
        .is_empty()
    {
        return Ok(());
    }
    let (_, event) = store.submit_with(|state| {
        Ok(WorkEvent::PlanDiscarded {
            item: plan.clone(),
            discarded: state.leftover_plan_items(plan, attempt),
            at_ms: now_ms(),
        })
    })?;
    if let WorkEvent::PlanDiscarded { discarded, .. } = event {
        on_progress(WorkProgress::Note(format!(
            "Planning item '{plan}' plans again: canceled {} of an earlier attempt.",
            discarded.join(", ")
        )));
    }
    Ok(())
}

/// Baut das Arbeitspaket, bereitet die Git-Isolation vor und ruft den
/// Executor. Zählt dabei Schritte und Tool-Aufrufe und verlängert das Lease
/// im Event-Callback des laufenden Agenten.
fn execute_attempt(
    store: &Arc<WorkStore>,
    claim: &ClaimedAttempt,
    budget: &WorkBudget,
    clock: &RunClock,
    cfg: &RunnerConfig,
    executor: &dyn AgentExecutor,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<ExecutedAttempt, WorkError> {
    let item_id = &claim.item_id;
    let attempt_id = &claim.attempt_id;

    let snapshot = store.snapshot();
    let mut pkg = AgentWorkPackage::build(
        &snapshot,
        item_id,
        &cfg.workspace,
        budget.max_steps_per_attempt,
    )?;
    // Recall NACH `build` setzen (siehe `AgentWorkPackage::graph_recall`-Doku)
    // — die Anfrage ist Titel plus Beschreibung des Items, nichts Cleveres:
    // beides steht schon im Auftragstext, der Recall soll dieselbe Frage
    // beantworten, die der Agent gleich liest.
    if let Some(gateway) = &cfg.graph {
        let query = format!("{}\n\n{}", pkg.item.title, pkg.item.description);
        pkg.graph_recall = gateway.recall(&query);
    }
    // What is left of the RUN's wall time, not the full budget: otherwise a
    // single item could overrun the budget on its own.
    pkg.remaining_wall_secs = clock
        .left()
        .map(|left| left.as_millis().div_ceil(1000) as u64);
    let project_id = snapshot
        .project
        .as_ref()
        .map(|p| p.id.clone())
        .unwrap_or_default();
    let repository_revision = snapshot
        .runs
        .get(&pkg.item.run_id)
        .and_then(|r| r.base_revision.clone());

    // Git-Isolation (§19) — VOR dem eigentlichen Agentenlauf vorbereitet,
    // damit ein Fehler hier (fehlender Startpunkt, Worktree nicht anlegbar)
    // den Versuch gar nicht erst beginnen lässt. Ein früher Rücksprung unten
    // lässt den Worktree stehen; der nächste Versuch übernimmt ihn bereinigt.
    let git = match GitAttemptCtx::prepare(
        &snapshot,
        &pkg.item,
        &project_id,
        repository_revision.as_deref(),
        &cfg.workspace,
        store,
    )? {
        Ok(git) => git,
        Err((reason, git)) => {
            return Ok(ExecutedAttempt {
                pkg,
                git,
                result: AttemptResult::MergeConflict(reason),
                steps: 0,
                tool_calls: 0,
                called_model: false,
            });
        }
    };

    if git.is_active() && last_attempt_left_uncommitted_work(&snapshot, item_id) {
        let worktree = item_worktree(store, &cfg.workspace, item_id);
        note_kept_work(&worktree, attempt_id, &git)?;
    }

    let artifacts_dir = attempt_artifacts_dir(store, cfg, git.workspace().is_some());
    // Unter Git-Isolation arbeitet der Agent im Worktree seines Items. Die
    // Artefakte bleiben, wo sie sind (im Projektverzeichnis des Journals,
    // außerhalb jedes Worktrees) — der Agent bekommt sie als Lese-Wurzel und
    // unter absoluten Pfaden, weil ein Pfad relativ zum Worktree sie nicht
    // mehr erreicht.
    if let Some(worktree_workspace) = git.workspace() {
        pkg.workspace = worktree_workspace.to_string();
        for (_, path, _) in &mut pkg.predecessor_artifacts {
            *path = artifact_path_below(&artifacts_dir, path);
        }
        pkg.read_roots
            .push(artifacts_dir.to_string_lossy().to_string());
    }

    let submission_handle: Arc<Mutex<Option<WorkSubmission>>> = Arc::new(Mutex::new(None));
    let ctx = WorkToolCtx {
        run_id: pkg.item.run_id.clone(),
        work_item_id: item_id.clone(),
        attempt_id: attempt_id.clone(),
        agent_id: claim.agent_id.clone(),
        max_attempts: pkg.item.max_attempts,
        project_id,
        repository_revision,
        artifacts_dir,
        submission: submission_handle.clone(),
        gateway: cfg.graph.clone(),
        verifies: pkg.item.verifies.clone(),
    };

    let mut steps: u32 = 0;
    let mut tool_calls: u32 = 0;
    let mut usage = UsageCounter::default();
    let mut literal_cancel = false;
    let mut last_renew_ms = claim.claimed_at_ms;
    let mut lease_error: Option<WorkError> = None;
    let heartbeat_ms = cfg.heartbeat_secs.saturating_mul(1000);
    let heartbeat_store = store.clone();
    let heartbeat_item = item_id.clone();
    let heartbeat_attempt: AttemptId = attempt_id.clone();

    let response = {
        let mut on_event = |ev: &AgentEvent| {
            usage.observe(ev);
            match ev.etype {
                agentkit::STEP => steps += 1,
                agentkit::TOOL_CALL => tool_calls += 1,
                // A real stop emits CANCELLED without a root FINAL. Ignore
                // phase and helper answers, which belong to other sources.
                agentkit::FINAL if ev.source.is_empty() => {
                    literal_cancel = ev.text() == Some("(abgebrochen)");
                }
                _ => {}
            }
            let now = now_ms();
            if now.saturating_sub(last_renew_ms) >= heartbeat_ms {
                let renewed_expires_ms = now + cfg.lease_secs * 1000;
                match heartbeat_store.submit(WorkEvent::LeaseRenewed {
                    item: heartbeat_item.clone(),
                    attempt: heartbeat_attempt.clone(),
                    lease_expires_ms: renewed_expires_ms,
                    at_ms: now,
                }) {
                    Ok(_) => last_renew_ms = now,
                    Err(e) => lease_error = Some(e),
                }
            }
            on_progress(WorkProgress::Agent {
                item: heartbeat_item.clone(),
                attempt: claim.attempt_number,
                event: ev.clone(),
            });
        };
        executor.execute(&pkg, ctx, store.clone(), &mut on_event)
    };

    // Journaled as soon as the agent ends, before anything else can fail
    // (lease error, verification, the outcome itself): spent tokens count
    // against the budget whatever the outcome, also those of a failed or
    // interrupted attempt.
    let usage = usage.finish();
    journal_usage(store, item_id, attempt_id, usage, on_progress);

    // Ein Fehler beim Lease-Verlängern darf nicht stillschweigend verschwinden
    // — er hätte den Versuch aber auch nicht abbrechen dürfen (das Modell
    // durfte weiterlaufen). Deshalb erst NACH `execute` prüfen und melden.
    if let Some(e) = lease_error {
        return Err(e);
    }

    let submission = submission_handle
        .lock()
        .expect("Work-Submission-Lock nicht poisoned")
        .take();
    Ok(ExecutedAttempt {
        pkg,
        git,
        result: AttemptResult::Finished {
            response,
            submission,
            literal_cancel,
        },
        steps,
        tool_calls,
        called_model: usage.model_calls > 0,
    })
}

/// Sums the usage of one agent run (the author's or a peer reviewer's) from
/// its events, helpers included.
#[derive(Default)]
struct UsageCounter {
    usage: AttemptUsage,
    model_calls: agentkit::ModelCallCount,
}

impl UsageCounter {
    fn observe(&mut self, event: &AgentEvent) {
        self.model_calls.observe(event);
        match &event.data {
            EventData::TokenUsage(usage) => self.usage.add_tokens(usage),
            EventData::ToolCall { .. } => self.usage.tool_calls += 1,
            _ => {}
        }
    }

    fn finish(self) -> AttemptUsage {
        AttemptUsage {
            model_calls: self.model_calls.calls(0),
            ..self.usage
        }
    }
}

/// Whether the project has used up one of its usage limits.
fn usage_limit_reached(store: &WorkStore) -> bool {
    let state = store.snapshot();
    let budget = state.project.as_ref().map(|p| &p.budget);
    budget.is_some_and(|budget| scheduler::usage_limit_reached(&state, budget).is_some())
}

/// Adds `usage` to what the journal holds for the attempt. Accounting must
/// not cost the outcome: a failed write is reported, and the attempt goes on.
fn journal_usage(
    store: &WorkStore,
    item_id: &str,
    attempt_id: &str,
    usage: AttemptUsage,
    on_progress: &mut dyn FnMut(WorkProgress),
) {
    if usage.is_empty() {
        return;
    }
    let recorded = store.submit(WorkEvent::AttemptUsageRecorded {
        attempt: attempt_id.to_string(),
        usage,
        at_ms: now_ms(),
    });
    if let Err(e) = recorded {
        on_progress(WorkProgress::Note(format!(
            "Item '{item_id}': usage of attempt '{attempt_id}' not journaled ({e}); \
             it does not count against the budget."
        )));
    }
}

/// The artifact directory of an attempt, as its `work_artifact` tool gets it
/// (`WorkToolCtx::artifacts_dir`). Artifacts live in the project directory
/// of the journal. Without a journal (`in_memory`, e.g. short tests) there is
/// no such directory, so a subdirectory of the workspace stands in, and
/// `work_artifact` still has something real to write to. Under Git isolation
/// the path is absolute: the attempt works in its worktree, which does not
/// contain the project directory.
fn attempt_artifacts_dir(
    store: &WorkStore,
    cfg: &RunnerConfig,
    git_isolated: bool,
) -> std::path::PathBuf {
    let dir = match store.dir() {
        Some(dir) => dir.join("artifacts"),
        None => std::path::Path::new(&cfg.workspace)
            .join(".agentkit")
            .join("work-artifacts"),
    };
    if git_isolated {
        absolute(&dir)
    } else {
        dir
    }
}

/// Bewertet das Ergebnis eines ausgeführten Versuchs und journalt es:
/// Erfolg (samt Commit und Verifikation), Fehlschlag (samt Rollback und
/// Freigabe für einen weiteren Versuch) oder Abbruch.
fn record_attempt(
    store: &Arc<WorkStore>,
    claim: &ClaimedAttempt,
    executed: ExecutedAttempt,
    cfg: &RunnerConfig,
    executor: &dyn AgentExecutor,
    stop: &StopSwitch<'_>,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<AttemptOutcome, WorkError> {
    let ExecutedAttempt {
        pkg,
        git,
        result,
        steps,
        tool_calls,
        called_model,
    } = executed;
    let item_id = &claim.item_id;
    let attempt_id = &claim.attempt_id;
    let is_planning = pkg.item.kind == WorkItemKind::Planning;

    let meta = AttemptOutcomeMeta {
        item_id: item_id.clone(),
        attempt_id: attempt_id.clone(),
        steps,
        tool_calls,
        at_ms: now_ms(),
        title: pkg.item.title.clone(),
        attempt_number: claim.attempt_number,
        workspace: pkg.workspace.clone(),
        git: &git,
        stop,
        artifacts_dir: attempt_artifacts_dir(store, cfg, git.workspace().is_some()),
    };
    // A stop leaves no failure behind: during a retry backoff the agent ends
    // with "(keine Antwort)", on its last step with "(max_steps erreicht)",
    // and neither says anything about the work. A usable result that was
    // still delivered is kept.
    let outcome = match result {
        result if stop.is_set() && !result.is_usable() => {
            record_interrupted(store, meta, stop.reason(), on_progress)?;
            AttemptOutcome::Interrupted
        }
        // A parallel attempt used up the budget after this one was claimed,
        // and an executor that enforces the rest itself (a swarm) let nobody
        // begin. Nothing was tried, so nothing failed: `decide` pauses the
        // run, and the item waits for a higher budget.
        AttemptResult::Finished { .. }
            if !called_model && !result.is_usable() && usage_limit_reached(store) =>
        {
            let reason = "attempt not begun: the usage budget of the project is used up";
            record_interrupted(store, meta, reason, on_progress)?;
            AttemptOutcome::Released
        }
        // Derselbe Ausgang wie beim Integrations-Item
        // (`FailureKind::MergeConflict`), nur früher.
        AttemptResult::MergeConflict(reason) => {
            record_failure(store, meta, FailureKind::MergeConflict, reason, on_progress)?
        }
        AttemptResult::Finished {
            response: Err(msg), ..
        } => record_failure(store, meta, FailureKind::ModelFailure, msg, on_progress)?,
        AttemptResult::Finished {
            response: Ok(answer),
            submission,
            literal_cancel,
        } => {
            match submission {
                // Ein Versuch, der seine eigenen Akzeptanzkriterien als NICHT
                // erfüllt meldet, ist nicht gelungen.
                //
                // Das klingt selbstverständlich und war es nicht: `work_submit`
                // sammelte `criteria[].met`, sagte dem Agenten sogar, wie viele
                // offen sind — und der Runner nahm trotzdem die
                // Zusammenfassung und buchte Erfolg. Beobachtet an einem
                // Polyglot-Task, dessen Prüf-Item ordentlich meldete „ein Test
                // schlägt weiterhin fehl" (2 von 3 Kriterien `met: false`) und
                // als `completed` geschlossen wurde. Der Agent hatte recht, die
                // Laufzeit hat ihn überstimmt.
                //
                // Als Fehlschlag greift stattdessen genau die Maschinerie, die
                // dafür da ist: der nächste Versuch bekommt einen FRISCHEN
                // Agenten, der die offenen Kriterien in `previous_failures`
                // vorfindet und einen anderen Weg suchen kann.
                Some(sub) if sub.criteria.iter().any(|c| !c.met) => {
                    let offen: Vec<String> = sub
                        .criteria
                        .iter()
                        .filter(|c| !c.met)
                        .map(|c| {
                            if c.evidence.trim().is_empty() {
                                format!("'{}'", c.criterion)
                            } else {
                                format!("'{}' ({})", c.criterion, c.evidence)
                            }
                        })
                        .collect();
                    let grund = format!(
                        "Der Versuch hat {} Akzeptanzkriterium/-kriterien selbst als nicht \
                         erfüllt gemeldet: {}. Zusammenfassung: {}",
                        offen.len(),
                        offen.join("; "),
                        sub.summary
                    );
                    record_failure(
                        store,
                        meta,
                        FailureKind::VerificationFailure,
                        grund,
                        on_progress,
                    )?
                }
                Some(sub) => {
                    record_success(store, meta, sub.summary, &pkg, cfg, executor, on_progress)?
                }
                // A submission wins over any sentinel, even on the last step.
                // Keep bare cancellation sentinels for executors without events.
                None if answer == "(abgebrochen)" && !literal_cancel => {
                    record_interrupted(store, meta, stop.reason(), on_progress)?;
                    AttemptOutcome::Interrupted
                }
                None if answer == "(max_steps erreicht)" => {
                    record_failure(store, meta, FailureKind::MaxSteps, answer, on_progress)?
                }
                None if answer == "(keine Antwort)" => {
                    record_failure(store, meta, FailureKind::InvalidOutput, answer, on_progress)?
                }
                None if !answer.trim().is_empty() => {
                    let outcome = record_success(
                        store,
                        meta,
                        answer.clone(),
                        &pkg,
                        cfg,
                        executor,
                        on_progress,
                    )?;
                    on_progress(WorkProgress::Note(format!(
                        "Item '{item_id}': 'work_submit' wurde nicht aufgerufen — die Antwort \
                         des Agenten wurde als Zusammenfassung übernommen."
                    )));
                    outcome
                }
                None => record_failure(
                    store,
                    meta,
                    FailureKind::InvalidOutput,
                    "Agent lieferte weder eine Antwort noch einen 'work_submit'-Aufruf".to_string(),
                    on_progress,
                )?,
            }
        }
    };

    // Ein Planungsversuch, der erfolgreich war, aber kein einziges neues Item
    // angelegt hat, darf den Lauf nicht stillschweigend als "erledigt"
    // durchgehen lassen — ohne Folge-Items ist das Vorhaben unbearbeitet
    // geblieben, auch wenn der Scheduler danach `Decision::Done` meldet (der
    // Lauf hat dann schlicht keine offenen Items mehr).
    if is_planning && matches!(outcome, AttemptOutcome::Succeeded) {
        let items_after = store.snapshot().items.len();
        if items_after <= claim.items_before {
            on_progress(WorkProgress::Note(format!(
                "Item '{item_id}': Planungsversuch abgeschlossen, hat aber kein einziges Work \
                 Item angelegt — das Vorhaben bleibt unbearbeitet."
            )));
        }
    }

    // Phase 5b: ein Prüf-Item, das erfolgreich abschließt (`work_submit`
    // gerufen), OHNE je `work_verdict` gerufen zu haben, ließe das geprüfte
    // Item sonst für IMMER in `AwaitingVerification` hängen — ein echter
    // Stillstand (der Scheduler wartet auf eine Freigabe, die nie kommt, siehe
    // `Decision::AwaitingVerification`). Der Runner erkennt das HIER, direkt
    // nach dem Versuch, und wertet es als Ablehnung mit einem deutschen Grund
    // — derselbe Mechanismus wie eine echte `work_verdict`-Ablehnung
    // (`recovery::finish_failed_attempt`), nur mit fester Begründung. Trifft
    // NICHT zu, wenn `work_verdict` bereits entschieden hat: dann steht das
    // geprüfte Item längst nicht mehr auf `AwaitingVerification`.
    if matches!(outcome, AttemptOutcome::Succeeded) {
        if let Some(reviewed_id) = &pkg.item.verifies {
            let snap = store.snapshot();
            let still_awaiting = snap
                .items
                .get(reviewed_id)
                .is_some_and(|it| it.status == WorkItemStatus::AwaitingVerification);
            if still_awaiting {
                // A review made for an earlier attempt says nothing about
                // the one that waits now; that one has its own review.
                if let Some(lease) = snap
                    .leases
                    .get(reviewed_id)
                    .filter(|lease| !reviews_other_attempt(&pkg.item, &lease.attempt_id))
                {
                    let reviewed_attempt_id = lease.attempt_id.clone();
                    // The verdict may be missing because Git failed while
                    // `work_verdict` checked the work: then nothing is
                    // rejected, the run stops with that error.
                    crate::delivery::check(
                        store,
                        &cfg.workspace,
                        reviewed_id,
                        &reviewed_attempt_id,
                    )?;
                    let reject_at = now_ms();
                    store.submit(WorkEvent::VerificationRejected {
                        item: reviewed_id.clone(),
                        attempt: reviewed_attempt_id.clone(),
                        by: claim.agent_id.clone(),
                        reason: "Prüfer hat kein Urteil abgegeben".to_string(),
                        at_ms: reject_at,
                    })?;
                    crate::recovery::finish_failed_attempt(
                        store,
                        reviewed_id,
                        &reviewed_attempt_id,
                        |item| {
                            format!(
                                "Wiederholung {}/{} (Prüfer hat kein Urteil abgegeben)",
                                item.attempt_count + 1,
                                item.max_attempts
                            )
                        },
                        reject_at,
                    )?;
                    on_progress(WorkProgress::Note(format!(
                        "Item '{reviewed_id}': Prüf-Item '{item_id}' hat 'work_submit' ohne \
                         'work_verdict' aufgerufen — als Ablehnung gewertet."
                    )));
                }
            }
        }
    }

    // Der Worktree bleibt nur stehen, wenn gleich ein weiterer Versuch
    // DESSELBEN Items folgt (Retry, Fortsetzung nach Abbruch) — der spart
    // sich damit den Checkout und behält seine Build-Zwischenstände.
    let retry_expected = matches!(
        outcome,
        AttemptOutcome::FailedRetryable
            | AttemptOutcome::Interrupted
            | AttemptOutcome::Released
            | AttemptOutcome::CommitFailed { .. }
    );
    // Without attempts left, kept work still waits for the operator, who can
    // grant more of them.
    let holds_work =
        matches!(outcome, AttemptOutcome::FailedExhausted) && git.work_is_untouched()?;
    if !retry_expected && !holds_work {
        if let Err(e) = git.release() {
            on_progress(WorkProgress::Note(format!(
                "Item '{item_id}': Worktree nicht entfernbar ({e}) — er bleibt liegen und kann \
                 von Hand gelöscht werden."
            )));
        }
    }

    Ok(outcome)
}

/// Verzeichnis für die Buchführung der Laufzeit neben dem Journal: das
/// Projektverzeichnis des Stores, oder — ohne Journal (`in_memory`, z. B.
/// Kurztests) — `.agentkit` im Workspace.
fn runtime_dir(store: &WorkStore, workspace: &str) -> std::path::PathBuf {
    match store.dir() {
        Some(dir) => dir.to_path_buf(),
        None => std::path::Path::new(workspace).join(".agentkit"),
    }
}

/// Root of the worktree of an item under Git isolation.
pub(crate) fn item_worktree(
    store: &WorkStore,
    workspace: &str,
    item_id: &str,
) -> std::path::PathBuf {
    absolute(&runtime_dir(store, workspace).join("worktrees")).join(item_id)
}

/// `path` als absoluter Pfad, ohne ihn aufzulösen (er muss noch nicht
/// existieren). Git und der Agent im Worktree haben ein anderes
/// Arbeitsverzeichnis als dieser Prozess; ein relativer Pfad meinte dort
/// einen anderen Ort.
fn absolute(path: &std::path::Path) -> std::path::PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path.to_path_buf(),
    }
}

/// Commits the work of a successful attempt (Git isolation), journals the
/// attempt as `Succeeded` (the AGENT's result, whatever a later check says)
/// and then finishes it according to `policy` (§10). A failed commit is
/// journaled as [`FailureKind::CommitFailure`] instead and stops the run.
///
/// - `None` — wie vor Phase 5a: direkt `WorkItemCompleted`.
/// - `AutomatedTests`, `PeerReview`, `Composite`: `WorkItemSubmittedForVerification`,
///   then the synchronous checks right away, inside this attempt
///   ([`run_sync_checks`]).
/// - `HumanApproval` — `WorkItemSubmittedForVerification`, sonst nichts: der
///   Runner rührt das Item nicht mehr an, bis `agentkit work approve`/`reject`
///   entscheidet.
/// - `IndependentAgent` (Phase 5b) — `WorkItemSubmittedForVerification`, dann
///   legt [`spawn_review_item`] automatisch ein Prüf-Item an; der Runner
///   rührt das geprüfte Item selbst nicht mehr an, bis `work_verdict`
///   (aufgerufen VOM Prüf-Item) entscheidet.
fn record_success(
    store: &Arc<WorkStore>,
    meta: AttemptOutcomeMeta<'_>,
    mut summary: String,
    pkg: &AgentWorkPackage,
    cfg: &RunnerConfig,
    executor: &dyn AgentExecutor,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<AttemptOutcome, WorkError> {
    let gateway = cfg.graph.as_ref();
    let policy = &pkg.item.verification_policy;
    // Ein Prüfkommando, das das MODELL gesetzt hat (`work_add_item`), läuft
    // nur nach Freigabe und nie unter `--dry-run` — sonst wäre es ein Weg, an
    // der Freigabe von `run_shell` vorbei beliebige Programme zu starten.
    // Eines vom Bediener läuft wie bisher ohne Rückfrage. Ohne Freigabe
    // schließt das Item OHNE Prüfung ab (keine Policy, also auch keine
    // Promotion); der Grund steht in der Zusammenfassung des Versuchs und
    // damit im Journal, nicht nur auf stderr. The same holds for every
    // command inside a `Composite`: one refused command skips the whole
    // verification, as for a single `AutomatedTests`.
    let refused = if store.snapshot().is_agent_added(&meta.item_id) {
        policy.sync_checks().iter().find_map(|check| match check {
            VerificationPolicy::AutomatedTests { command } => {
                let refusal = executor.approve_verify_command(command).err();
                refusal.map(|reason| (command, reason))
            }
            _ => None,
        })
    } else {
        None
    };
    // A stop ends a waiting approval as a refusal. That is not the operator's
    // answer, so the item must not close without its verification: the attempt
    // counts as interrupted and costs none.
    if matches!(&refused, Some((_, reason)) if reason == APPROVAL_STOPPED) {
        let reason = meta.stop.reason();
        record_interrupted(store, meta, reason, on_progress)?;
        return Ok(AttemptOutcome::Interrupted);
    }
    let skipped = refused.map(|(command, reason)| {
        format!(
            "Prüfkommando '{command}' NICHT ausgeführt ({reason}) — Item ohne \
             maschinelle Prüfung abgeschlossen."
        )
    });
    let policy = match &skipped {
        Some(note) => {
            summary.push_str("\n\n");
            summary.push_str(note);
            on_progress(WorkProgress::Note(format!(
                "Item '{}': {note}",
                meta.item_id
            )));
            &VerificationPolicy::None
        }
        None => policy,
    };
    // The commit comes BEFORE the journaled success: a success in the journal
    // promises that the work is on the item branch, and recovery finishes the
    // item on that promise after a crash.
    let committed = match meta.git.commit(&meta.title, meta.attempt_number) {
        Ok(committed) => committed,
        // A failed commit (a rejecting hook, a signing problem) usually needs
        // the operator, so the run stops visibly instead of spending the
        // remaining attempts on it.
        Err(message) => return record_commit_failure(store, &meta, message),
    };
    if let Some(commit_id) = committed {
        record_git_commit(store, &meta.item_id, &meta.attempt_id, &commit_id, meta.git)?;
        on_progress(WorkProgress::Note(format!(
            "Item '{}': Änderungen committet ({commit_id}).",
            meta.item_id
        )));
    } else if meta.git.is_active() {
        on_progress(WorkProgress::Note(format!(
            "Item '{}': Versuch erfolgreich, aber keine Änderungen im Workspace — kein Commit \
             erzeugt.",
            meta.item_id
        )));
    }
    if let Delivery::Missing(problem) =
        crate::delivery::check(store, &cfg.workspace, &meta.item_id, &meta.attempt_id)?
    {
        return record_commit_failure(
            store,
            &meta,
            format!("the attempt succeeded, but {problem}."),
        );
    }
    store.submit(WorkEvent::AttemptFinished {
        attempt: meta.attempt_id.clone(),
        status: AttemptStatus::Succeeded,
        summary: Some(summary.clone()),
        failure: None,
        steps: meta.steps,
        tool_calls: meta.tool_calls,
        at_ms: meta.at_ms,
    })?;

    if matches!(policy, VerificationPolicy::None) {
        return finish_completed(store, meta, summary, policy, gateway, on_progress);
    }
    // Ab hier verlangt JEDE verbleibende Policy dasselbe erste Ereignis —
    // einmal statt in jedem Zweig einzeln journalt (die beiden Zweige
    // unterschieden sich vorher nur in Text/Folgeaktion, nicht in diesem Schritt).
    store.submit(WorkEvent::WorkItemSubmittedForVerification {
        item: meta.item_id.clone(),
        attempt: meta.attempt_id.clone(),
        at_ms: meta.at_ms,
    })?;

    match policy {
        VerificationPolicy::None => unreachable!("oben schon behandelt"),
        VerificationPolicy::HumanApproval => {
            // Under Git isolation the change is only on the item branch; the
            // operator's working tree does not show it.
            let changes = meta
                .git
                .diff_command()
                .map(|command| format!(" Changes: '{command}'."))
                .unwrap_or_default();
            on_progress(WorkProgress::Note(format!(
                "Item '{}': attempt succeeded, now waiting for manual approval \
                 ('agentkit work approve|reject {} -p <project-id>').{changes}",
                meta.item_id, meta.item_id
            )));
            Ok(AttemptOutcome::AwaitingVerification)
        }
        VerificationPolicy::IndependentAgent => {
            let diff = meta.git.review_diff();
            let review_id = spawn_review_item(
                store,
                &meta.item_id,
                &meta.attempt_id,
                meta.at_ms,
                diff.as_deref(),
            )?;
            on_progress(WorkProgress::Note(format!(
                "Item '{}': Versuch erfolgreich, unabhängige Prüfung '{review_id}' wurde \
                 angelegt.",
                meta.item_id
            )));
            Ok(AttemptOutcome::AwaitingVerification)
        }
        VerificationPolicy::AutomatedTests { .. }
        | VerificationPolicy::PeerReview
        | VerificationPolicy::Composite(_) => {
            run_sync_checks(store, meta, summary, pkg, executor, cfg, on_progress)
        }
    }
}

/// `AgentEvent::source` of the peer reviewer's events in `WorkProgress::Agent`.
pub(crate) const PEER_REVIEW_SOURCE: &str = "peer-review";

/// Outcome of one synchronous check ([`run_sync_check`]).
enum CheckOutcome {
    /// `note` goes into the reason of the final `VerificationApproved`.
    Passed {
        by: &'static str,
        note: Option<String>,
    },
    Rejected {
        by: &'static str,
        reason: String,
    },
    /// The run was stopped while the check ran: no verdict.
    Interrupted,
}

/// Runs the synchronous checks of the item's policy in order
/// ([`VerificationPolicy::sync_checks`]) on an attempt that already waits in
/// `AwaitingVerification`. The first rejection rejects the attempt and skips
/// the remaining checks. When all pass, ONE `VerificationApproved` follows,
/// then `WorkItemCompleted`: an approval per check would let recovery complete
/// a composite whose later checks never ran (it finishes every approved
/// attempt, `recovery::recover_matching`).
///
/// An interruption leaves the item waiting without a verdict; the next
/// `work run` releases it for a new attempt without counting it
/// (`recovery`, third pass).
fn run_sync_checks(
    store: &Arc<WorkStore>,
    mut meta: AttemptOutcomeMeta<'_>,
    summary: String,
    pkg: &AgentWorkPackage,
    executor: &dyn AgentExecutor,
    cfg: &RunnerConfig,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<AttemptOutcome, WorkError> {
    let (gateway, repo_workspace) = (cfg.graph.as_ref(), cfg.workspace.as_str());
    let policy = &pkg.item.verification_policy;
    let mut passed: Vec<(&'static str, Option<String>)> = Vec::new();
    // Read before the first check: it covers the commits of earlier attempts,
    // which `delivery::check` does not know about.
    let tip = meta.git.tip()?;
    for check in policy.sync_checks() {
        // No check starts once the run was stopped, the first one included:
        // it would have side effects and no verdict.
        let outcome = if meta.stop.is_set() {
            Ok(CheckOutcome::Interrupted)
        } else {
            run_sync_check(store, &meta, &summary, check, pkg, executor, on_progress)
        };
        // A lost commit counts more than the answer of the check: a rejection,
        // a stop or an error would lead to a retry on the shortened branch,
        // where nothing shows the loss any more.
        if !matches!(outcome, Ok(CheckOutcome::Passed { .. })) {
            if let Some(problem) = meta.git.lost_commit(tip.as_deref())? {
                let answer = match outcome {
                    Ok(CheckOutcome::Rejected { by, reason }) => format!("{by}: {reason}"),
                    Err(e) => format!("the check could not run: {e}"),
                    Ok(_) => "the check was interrupted".to_string(),
                };
                return record_commit_failure(
                    store,
                    &meta,
                    format!("the attempt did not pass its verification ({answer}), and {problem}."),
                );
            }
        }
        match outcome? {
            CheckOutcome::Passed { by, note } => passed.push((by, note)),
            CheckOutcome::Rejected { by, reason } => {
                return record_verification_rejected(
                    store,
                    &meta.item_id,
                    &meta.attempt_id,
                    by,
                    reason,
                    on_progress,
                );
            }
            CheckOutcome::Interrupted => {
                on_progress(WorkProgress::Note(format!(
                    "Item '{}': verification interrupted; the next 'agentkit work run' releases \
                     the item for a new attempt.",
                    meta.item_id
                )));
                return Ok(AttemptOutcome::Interrupted);
            }
        }
    }
    let (by, reason) = match (policy, passed.as_slice()) {
        (VerificationPolicy::Composite(_), _) => {
            let lines: Vec<String> = passed
                .iter()
                .map(|(by, note)| match note {
                    Some(note) => format!("{by}: {note}"),
                    None => format!("{by}: passed"),
                })
                .collect();
            (COMPOSITE_BY, Some(lines.join("\n")))
        }
        (_, [(by, note)]) => (*by, note.clone()),
        _ => unreachable!("a single check yields exactly one result"),
    };
    // A check runs programs in the worktree, and they can move the branch.
    if let Delivery::Missing(problem) =
        crate::delivery::check(store, repo_workspace, &meta.item_id, &meta.attempt_id)?
    {
        return record_commit_failure(
            store,
            &meta,
            format!("the attempt passed its verification, but {problem}."),
        );
    }
    if let Some(problem) = meta.git.lost_commit(tip.as_deref())? {
        return record_commit_failure(
            store,
            &meta,
            format!("the attempt passed its verification, but {problem}."),
        );
    }
    // A fresh timestamp AFTER the checks, which can take minutes: `meta.at_ms`
    // is from before them, and reusing it would date `WorkItemCompleted`
    // before `VerificationApproved` (code review finding).
    let approved_at = now_ms();
    store.submit(WorkEvent::VerificationApproved {
        item: meta.item_id.clone(),
        attempt: meta.attempt_id.clone(),
        by: by.to_string(),
        reason,
        at_ms: approved_at,
    })?;
    meta.at_ms = approved_at;
    finish_completed(store, meta, summary, policy, gateway, on_progress)
}

/// Runs ONE synchronous check: a verification command or a peer review.
fn run_sync_check(
    store: &Arc<WorkStore>,
    meta: &AttemptOutcomeMeta<'_>,
    summary: &str,
    check: &VerificationPolicy,
    pkg: &AgentWorkPackage,
    executor: &dyn AgentExecutor,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<CheckOutcome, WorkError> {
    match check {
        VerificationPolicy::AutomatedTests { command } => {
            // Ein `WorkError` hier (Kommando nicht startbar, `try_wait`
            // scheitert) ist ein KONFIGURATIONSFEHLER des Operators — kein
            // fachlicher Fehlschlag des Versuchs. Würde er wie ein
            // abgelehntes Ergebnis behandelt, verbrauchte jeder weitere
            // Versuch sinnlos ein `max_attempts`-Kontingent an einem Kommando,
            // das nie startet (Befund des Code-Reviews), und der agentische
            // Anteil landete fälschlich als „vorheriger Fehlversuch" im
            // nächsten Arbeitspaket. `?` propagiert stattdessen bis zum
            // Aufrufer von `run_to_completion` — der Lauf bricht sichtbar ab,
            // statt den Fehler stillschweigend in einen Retry umzudeuten.
            Ok(
                match run_cancellable_verification_command(
                    command,
                    &meta.workspace,
                    VERIFY_COMMAND_TIMEOUT_SECS,
                    meta.stop.cancel,
                )? {
                    VerificationRun::Passed => CheckOutcome::Passed {
                        by: AUTOMATED_TESTS_BY,
                        note: None,
                    },
                    VerificationRun::Failed(reason) => CheckOutcome::Rejected {
                        by: AUTOMATED_TESTS_BY,
                        reason,
                    },
                    VerificationRun::Interrupted => CheckOutcome::Interrupted,
                },
            )
        }
        VerificationPolicy::PeerReview => {
            run_peer_review(store, meta, summary, pkg, executor, on_progress)
        }
        // `VerificationPolicy::validate` (checked by `state::apply` for every
        // item) admits nothing else into a composite.
        other => Err(WorkError::Invalid(format!(
            "'{other:?}' is no synchronous check"
        ))),
    }
}

/// Lets a second agent review the attempt (`VerificationPolicy::PeerReview`)
/// and reads its verdict strictly ([`parse_peer_verdict`]). The reviewer
/// itself failing to run (`Err` from the executor) is a configuration error
/// like a verification command that does not start: `WorkError`, the run
/// stops visibly.
///
/// The reviewer's events reach `on_progress` as `WorkProgress::Agent` of the
/// attempt, with the source `peer-review`, so trace and `--steps` show them
/// apart from the author's. The review's usage is added to the attempt's.
fn run_peer_review(
    store: &Arc<WorkStore>,
    meta: &AttemptOutcomeMeta<'_>,
    summary: &str,
    pkg: &AgentWorkPackage,
    executor: &dyn AgentExecutor,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<CheckOutcome, WorkError> {
    let diff = meta.git.review_diff();
    let req = PeerReviewRequest::build(
        &store.snapshot(),
        pkg,
        &meta.attempt_id,
        summary,
        &meta.artifacts_dir,
        diff.as_deref(),
    );
    // Same reading as for the author's attempt (`execute_attempt`): a root
    // FINAL "(abgebrochen)" is a literal model answer, not a stop.
    let mut literal_cancel = false;
    let mut usage = UsageCounter::default();
    let mut on_event = |ev: &AgentEvent| {
        usage.observe(ev);
        if ev.etype == agentkit::FINAL && ev.source.is_empty() {
            literal_cancel = ev.text() == Some("(abgebrochen)");
        }
        let source = if ev.source.is_empty() {
            PEER_REVIEW_SOURCE.to_string()
        } else {
            format!("{PEER_REVIEW_SOURCE}/{}", ev.source)
        };
        on_progress(WorkProgress::Agent {
            item: meta.item_id.clone(),
            attempt: meta.attempt_number,
            event: AgentEvent {
                source,
                ..ev.clone()
            },
        });
    };
    let answer = executor.peer_review(&req, &mut on_event);
    // Counts against the budget whatever the verdict, also without one.
    journal_usage(
        store,
        &meta.item_id,
        &meta.attempt_id,
        usage.finish(),
        on_progress,
    );
    let answer = answer.map_err(|e| {
        WorkError::Invalid(format!(
            "peer review of item '{}' could not run: {e}",
            meta.item_id
        ))
    })?;
    // A stop must not cost the author an attempt. The run's stop switch
    // decides, not the answer alone: a stop during the provider's retry
    // backoff ends the reviewer with "(keine Antwort)", not with the cancel
    // sentinel. The sentinel still counts for executors that do not share
    // the run's switch.
    if meta.stop.is_set() || (answer == "(abgebrochen)" && !literal_cancel) {
        return Ok(CheckOutcome::Interrupted);
    }
    Ok(match parse_peer_verdict(&answer) {
        PeerVerdict::Approved { reason } => CheckOutcome::Passed {
            by: PEER_REVIEW_BY,
            note: reason,
        },
        PeerVerdict::Rejected { reason } => CheckOutcome::Rejected {
            by: PEER_REVIEW_BY,
            reason,
        },
    })
}

/// Schließt einen VERIFIZIERTEN (oder gar nicht verifikationspflichtigen)
/// Versuch ab: `WorkItemCompleted` + Promotion (nur bei `policy != None`,
/// siehe [`crate::graph::promote_after_completion`]) + Fortschrittsmeldung.
/// Gemeinsamer Kern der beiden Policy-Zweige in [`record_success`], die beide
/// auf demselben Weg enden.
fn finish_completed(
    store: &Arc<WorkStore>,
    meta: AttemptOutcomeMeta<'_>,
    summary: String,
    policy: &VerificationPolicy,
    gateway: Option<&Arc<dyn GraphGateway>>,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<AttemptOutcome, WorkError> {
    store.submit(WorkEvent::WorkItemCompleted {
        item: meta.item_id.clone(),
        attempt: meta.attempt_id.clone(),
        at_ms: meta.at_ms,
    })?;
    if let Some(msg) =
        crate::graph::promote_after_completion(store, gateway, &meta.item_id, policy, meta.at_ms)
    {
        on_progress(WorkProgress::Note(msg));
    }
    on_progress(WorkProgress::ItemDone {
        item: meta.item_id,
        ok: true,
        summary,
    });
    Ok(AttemptOutcome::Succeeded)
}

/// Journalt den Commit eines git-isolierten Versuchs (Phase 7, §9/§19) als
/// EIN Artefakt (`ArtifactKind::GitCommit`, `rel_path` = Item-Branch,
/// `commit_id` = die tatsächliche Commit-ID — siehe `WorkArtifact`-Doku für
/// die Begründung der abweichenden Feldbedeutung). Entsteht NUR hier, in der
/// Laufzeit selbst — nie über `work_artifact` (siehe `tools::ARTIFACT_KINDS`,
/// das `git_commit` bewusst nicht anbietet). Ein eigenes `WorkEvent` dafür
/// gibt es bewusst NICHT (mehr) — Code-Review-Befund 1: ein zweites Ereignis
/// war ein No-op in `state::apply` und duplizierte nur, was hier schon steht.
/// Eine sprechende Zeile in `agentkit work events` liefert stattdessen die
/// Anzeige (`cli::format_event_line`), die dieses Artefakt an `kind ==
/// "git_commit"` erkennt.
fn record_git_commit(
    store: &Arc<WorkStore>,
    item_id: &WorkItemId,
    attempt_id: &AttemptId,
    commit_id: &str,
    git: &GitAttemptCtx,
) -> Result<(), WorkError> {
    let branch = git.branch_name().unwrap_or_default().to_string();
    let commit_id_owned = commit_id.to_string();
    let (item_id, attempt_id) = (item_id.clone(), attempt_id.clone());
    store.submit_with(move |snap| {
        Ok(WorkEvent::ArtifactCreated {
            artifact: WorkArtifact {
                id: snap.next_artifact_id(),
                work_item_id: item_id,
                attempt_id,
                kind: ArtifactKind::GitCommit,
                rel_path: branch,
                summary: format!("Commit {commit_id_owned}"),
                created_at_ms: now_ms(),
                commit_id: Some(commit_id_owned),
            },
        })
    })?;
    Ok(())
}

/// Start of the brief of a review item; the ID of the reviewed attempt and a
/// quote follow.
const REVIEW_BRIEF_START: &str = "Prüfe den Versuch '";

/// Whether the review item was made for another attempt than `attempt_id`. A
/// released author item can be tried again while its first review is still
/// open, and that review only knows the old result. The brief names the
/// attempt; no field does. A brief that names none (edited by the operator)
/// does not make the review obsolete.
pub(crate) fn reviews_other_attempt(review: &WorkItem, attempt_id: &str) -> bool {
    review
        .description
        .strip_prefix(REVIEW_BRIEF_START)
        .and_then(|rest| rest.split_once('\''))
        .is_some_and(|(reviewed, _)| reviewed != attempt_id)
}

/// Legt automatisch das Prüf-Item für `VerificationPolicy::IndependentAgent`
/// an (Phase 5b, §10/§26 Phase 6): Kind `Review`, hohe Priorität (kommt beim
/// nächsten Scheduler-Durchlauf sofort dran, da keine andere Abhängigkeit
/// mehr offen ist), Rolle `reviewer` (read-only, siehe `agent_framework_rs::
/// roles::builtin_roles`), `verification_policy: None` (siehe Doku an
/// `VerificationPolicy::IndependentAgent` — sonst unendlicher Regress) und
/// OHNE Abhängigkeit auf das geprüfte Item (ebenfalls dort begründet).
///
/// Die Beschreibung enthält die Akzeptanzkriterien des geprüften Items
/// WÖRTLICH sowie die Artefaktpfade DIESES Versuchs — ausdrücklich OHNE den
/// Gesprächsverlauf des Autors (§26 Phase 6): der Prüfer soll die Kriterien
/// anhand der Artefakte beurteilen, nicht die Arbeit noch einmal machen.
///
/// `diff` is the change of the item branch under Git isolation
/// ([`GitAttemptCtx::review_diff`]). The review item is not isolated itself
/// and runs in the operator's workspace, where the unmerged branch is not
/// checked out; without the diff the reviewer would judge code it cannot see.
fn spawn_review_item(
    store: &Arc<WorkStore>,
    item_id: &WorkItemId,
    attempt_id: &AttemptId,
    at_ms: u64,
    diff: Option<&str>,
) -> Result<WorkItemId, WorkError> {
    let snapshot = store.snapshot();
    let reviewed = snapshot
        .items
        .get(item_id)
        .ok_or_else(|| WorkError::NotFound(format!("WorkItem '{item_id}'")))?;
    let reviewed_run_id = reviewed.run_id.clone();
    let reviewed_title = reviewed.title.clone();
    let acceptance_criteria = reviewed.acceptance_criteria.clone();
    let max_attempts = snapshot
        .project
        .as_ref()
        .map(|p| p.budget.max_attempts_per_item)
        .unwrap_or_else(|| WorkBudget::default().max_attempts_per_item);

    // A `GitCommit` artifact names a branch, not a file `read_file` could
    // open; the diff section below covers it.
    let mut artifacts: Vec<_> = snapshot
        .artifacts
        .values()
        .filter(|a| &a.attempt_id == attempt_id)
        .filter(|a| a.kind != ArtifactKind::GitCommit)
        .collect();
    artifacts.sort_by_key(|a| id_order(&a.id));

    let mut description = format!(
        "{REVIEW_BRIEF_START}{attempt_id}' von Work Item '{item_id}' ({reviewed_title}).\n\n\
         Du bekommst NICHT den Gesprächsverlauf des Autors — nur diese Angaben und die unten \
         genannten Artefakte. Prüfe die folgenden Akzeptanzkriterien anhand der Artefakte; mach \
         die Arbeit nicht neu.\n\n### Akzeptanzkriterien von {item_id}\n\n"
    );
    if acceptance_criteria.is_empty() {
        description.push_str(
            "Keine Akzeptanzkriterien definiert — bewerte das Ergebnis nach eigenem fachlichen \
             Urteil.\n\n",
        );
    } else {
        for crit in &acceptance_criteria {
            description.push_str("- ");
            description.push_str(crit);
            description.push('\n');
        }
        description.push('\n');
    }
    description.push_str(
        "### Artefakte des geprüften Versuchs\n\nLies diese Dateien mit 'read_file' — rate \
         ihren Inhalt nicht.\n\n",
    );
    if artifacts.is_empty() {
        description.push_str("Keine Artefakte abgelegt.\n\n");
    } else {
        for artifact in &artifacts {
            writeln!(
                description,
                "- `{}` — {}",
                artifact.rel_path, artifact.summary
            )
            .unwrap();
        }
        description.push('\n');
    }
    if let Some(diff) = diff {
        description.push_str(
            "### Code changes of the reviewed attempt\n\nThe item works under Git isolation: \
             its code is committed on its own branch, not in your workspace, which shows the \
             state without these changes. Judge the code from this diff.\n\n",
        );
        description.push_str(diff);
        description.push('\n');
    }
    description.push_str(
        "Melde dein Urteil ausschließlich über 'work_verdict' (approved: ob alle Kriterien \
         erfüllt sind, reason: Begründung — Pflicht, auch bei Zustimmung). Schließe danach den \
         Versuch normal mit 'work_submit' ab.\n",
    );

    let reviewed_id = item_id.clone();
    let (_, event) = store.submit_with(move |snap| {
        let id = snap.next_item_id();
        Ok(WorkEvent::WorkItemCreated {
            item: WorkItem {
                id: id.clone(),
                run_id: reviewed_run_id,
                title: format!("Prüfung: {reviewed_title}"),
                description,
                kind: WorkItemKind::Review,
                status: WorkItemStatus::Pending,
                priority: 9,
                seq: id_order(&id),
                required_role: Some("reviewer".to_string()),
                // Bewusst OHNE Abhängigkeit auf das geprüfte Item (siehe
                // Doku an `VerificationPolicy::IndependentAgent`).
                dependencies: Vec::new(),
                acceptance_criteria: vec![
                    "Jedes Akzeptanzkriterium des geprüften Items wurde einzeln bewertet \
                     (erfüllt oder nicht, mit Beleg)."
                        .to_string(),
                    "'work_verdict' wurde mit einer Begründung aufgerufen.".to_string(),
                ],
                verification_policy: VerificationPolicy::None,
                verifies: Some(reviewed_id),
                attempt_count: 0,
                max_attempts,
                updated_at_ms: at_ms,
                claims_promoted: false,
                // Ein automatisch angelegtes Prüf-Item ist immer ein
                // Einzelagent — dieselbe Begründung wie beim Planungs-Item
                // oben: der Operator wählt den Executor beim Anlegen, nicht
                // die Laufzeit für ihre eigenen Folge-Items.
                executor: ExecutorKind::SingleAgent,
            },
        })
    })?;
    match event {
        WorkEvent::WorkItemCreated { item } => Ok(item.id),
        _ => unreachable!("submit_with liefert das gebaute Ereignis unverändert zurück"),
    }
}

/// Journals a REJECTED synchronous check (`by` names the check):
/// `VerificationRejected` on the (itself successful) attempt, then the same
/// mechanism as any failed attempt ([`record_failure`]):
/// `recovery::finish_failed_attempt` increments `attempt_count` and releases
/// the item while attempts remain. So "is `max_attempts` used up?" stays ONE
/// decision in the code, whether the agent failed or only its check.
fn record_verification_rejected(
    store: &Arc<WorkStore>,
    item_id: &WorkItemId,
    attempt_id: &AttemptId,
    by: &str,
    reason: String,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<AttemptOutcome, WorkError> {
    let at_ms = now_ms();
    store.submit(WorkEvent::VerificationRejected {
        item: item_id.clone(),
        attempt: attempt_id.clone(),
        by: by.to_string(),
        reason: reason.clone(),
        at_ms,
    })?;
    let released = crate::recovery::finish_failed_attempt(
        store,
        item_id,
        attempt_id,
        |item| {
            format!(
                "Retry {}/{} ({by} rejected the result)",
                item.attempt_count + 1,
                item.max_attempts
            )
        },
        at_ms,
    )?;
    on_progress(WorkProgress::ItemDone {
        item: item_id.clone(),
        ok: false,
        summary: format!("Verification rejected ({by}): {reason}"),
    });
    Ok(if released {
        AttemptOutcome::FailedRetryable
    } else {
        AttemptOutcome::FailedExhausted
    })
}

/// Outcome of a verification command that ran. Separate from `WorkError`: a
/// failed check is a result about the work (leads to
/// `record_verification_rejected`, counts against `max_attempts`), while a
/// `WorkError` from [`run_cancellable_verification_command`] reports a
/// configuration error (command not startable, process handling fails).
enum VerificationRun {
    Passed,
    Failed(String),
    /// The run was stopped before the command ended by itself: no verdict.
    Interrupted,
}

/// Runs the command of a `VerificationPolicy::AutomatedTests` in the workspace
/// of the run, deliberately WITHOUT a shell: `std::process::Command` starts
/// the program directly, never through `sh -c` or `cmd /C`. The command comes
/// from the operator (`--verify-command`, `--items` file), but even a trusted
/// string is not interpolated, which rules out injection through
/// metacharacters by construction. It is split naively at whitespace into
/// program and arguments (no quoting or escaping): enough for the expected
/// cases ('cargo test', 'npm test', a single script), and real shell word
/// splitting would be a dependency without a second concrete need
/// (guidelines §4).
///
/// The output goes to temporary FILES, not `Stdio::piped()`: a pipe has to be
/// drained by a thread while the child runs, and a grandchild that inherited
/// it can keep it open after the child has ended, so joining that thread
/// would block past every timeout. With files nothing reads while the
/// process tree is alive.
///
/// The wait loop is its own, not `run_with_timeout` of `agentkit::coding`:
/// that one reads pipes. The command runs on a [`agentkit::coding::Lifeline`],
/// and every way out of here cuts it: neither a timeout, a stop nor a regular
/// end leaves a process behind that holds locks in the workspace. A command
/// that is still there a limited time after it was ended is a `WorkError`,
/// also after a stop: it may still write to the workspace, so the run ends and
/// no other attempt starts next to it. Once
/// `cancel` (Ctrl-C, `work pause`, `work cancel`) is set there is no verdict,
/// whatever the exit code: in a Windows console Ctrl-C reaches the command
/// itself, which may end with any code, 0 included, before it is done.
fn run_cancellable_verification_command(
    command: &str,
    workspace: &str,
    timeout_secs: u64,
    cancel: &Cancel,
) -> Result<VerificationRun, WorkError> {
    let end = agentkit::coding::end_tied;
    verify_with(command, workspace, timeout_secs, cancel, end)
}

/// [`run_cancellable_verification_command`]; `end` ends the command and its
/// tree. Tests pass one that fails, which no real process does on demand.
fn verify_with(
    command: &str,
    workspace: &str,
    timeout_secs: u64,
    cancel: &Cancel,
    end: fn(std::process::Child, agentkit::coding::Lifeline) -> Result<(), String>,
) -> Result<VerificationRun, WorkError> {
    use std::process::{Command, Stdio};

    let mut parts = command.split_whitespace();
    let Some(program) = parts.next() else {
        return Ok(VerificationRun::Failed(
            "verification command is empty".to_string(),
        ));
    };
    let args: Vec<&str> = parts.collect();

    let out_dir = private_output_dir()?;
    let stdout_path = out_dir.join("stdout.txt");
    let stderr_path = out_dir.join("stderr.txt");
    let cleanup = || {
        let _ = std::fs::remove_file(&stdout_path);
        let _ = std::fs::remove_file(&stderr_path);
        let _ = std::fs::remove_dir(&out_dir);
    };
    let open_output = |path: &std::path::Path| {
        new_output_file(path).map_err(|e| {
            cleanup();
            e
        })
    };
    let stdout_file = open_output(&stdout_path)?;
    let stderr_file = open_output(&stderr_path)?;

    let mut cmd = Command::new(program);
    cmd.args(&args);
    cmd.current_dir(workspace);
    cmd.stdout(Stdio::from(stdout_file));
    cmd.stderr(Stdio::from(stderr_file));
    // stdin stays inherited: the operator may pipe test data into `work run`.
    // Except a terminal on Unix: the command sits in a process group of its
    // own, and the kernel suspends a background group that reads from it.
    #[cfg(unix)]
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        cmd.stdin(Stdio::null());
    }

    // Under `--sandbox` the verification command may write only where the
    // item's agent may (its workspace or worktree), like `run_shell`. A
    // sandbox that cannot be enforced is a configuration error like a command
    // that does not start: the command never runs unsandboxed.
    if agentkit::sandbox::requested() {
        if let Err(e) =
            agentkit::sandbox::restrict_command(&mut cmd, std::path::Path::new(workspace))
        {
            cleanup();
            return Err(WorkError::Invalid(format!(
                "verification command '{command}' not run: {e}"
            )));
        }
    }

    // A command that does not start is a CONFIGURATION error of the operator
    // (typo, wrong program name), not a failure of the attempt, hence
    // `WorkError` and not `VerificationRun::Failed`: every further attempt
    // would use up `max_attempts` on a command that never starts.
    let (mut child, lifeline) = match agentkit::coding::spawn_tied(&mut cmd) {
        Ok(started) => started,
        Err(e) => {
            cleanup();
            return Err(WorkError::Invalid(format!(
                "Prüfkommando '{command}' nicht startbar: {e}"
            )));
        }
    };

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut pause = Duration::from_millis(1);
    // `None`: stopped or timed out before the command ended by itself.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(Some(status)),
            Ok(None) if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline => {
                break Ok(None)
            }
            Ok(None) => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(20));
            }
            Err(e) => break Err(e),
        }
    };
    // Ends everything the command started. Before the cleanup, because on
    // Windows a process that holds the output files keeps them undeletable.
    let ended = end(child, lifeline);
    let stdout = output_tail(&stdout_path);
    let stderr = output_tail(&stderr_path);
    cleanup();
    if let Err(e) = ended {
        return Err(WorkError::Io(format!(
            "verification command '{command}' could not be ended ({e}) and may still change \
             the workspace; check its processes before the next 'work run'"
        )));
    }

    let status = status.map_err(|e| {
        WorkError::Io(format!(
            "verification command '{command}': process status not available: {e}"
        ))
    })?;
    if cancel.load(Ordering::SeqCst) {
        return Ok(VerificationRun::Interrupted);
    }
    Ok(match status {
        Some(status) if status.success() => VerificationRun::Passed,
        Some(_) => VerificationRun::Failed(last_meaningful_line(&stdout, &stderr)),
        None => VerificationRun::Failed(format!(
            "verification command '{command}' stopped after {timeout_secs}s (timeout)"
        )),
    })
}

/// A fresh directory for the output files of one verification command:
/// unique per call (process id, counter, a random part), because several
/// workers verify at the same time and a remainder of an aborted check must
/// not collide; created new (never an existing path, a link included) with
/// mode 0700 on unix.
///
/// The command inherits the descriptors of its output files, and a sandbox
/// applied later cannot take them back: a link planted by an earlier command
/// (the temp directory may lie in the workspace) must never make them point
/// at another file. Any failure here is an error; the command does not run.
fn private_output_dir() -> Result<std::path::PathBuf, WorkError> {
    use std::sync::atomic::AtomicU64;
    static VERIFY_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = VERIFY_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "agentkit_work_verify_{}_{seq}_{:016x}",
        std::process::id(),
        unpredictable()
    ));
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir).map_err(|e| {
        WorkError::Io(format!(
            "verification output directory '{}': {e}",
            dir.display()
        ))
    })?;
    Ok(dir)
}

/// Creates an output file that did not exist: `create_new` is
/// `O_CREAT | O_EXCL`, which fails on any existing path and never follows a
/// symbolic link (POSIX), so it can neither truncate nor write another file.
fn new_output_file(path: &std::path::Path) -> Result<std::fs::File, WorkError> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            WorkError::Io(format!(
                "Verifikations-Ausgabedatei '{}': {e}",
                path.display()
            ))
        })
}

/// Most bytes read from the end of an output file.
const OUTPUT_TAIL: u64 = 1024 * 1024;

/// The end of an output file, as long as it is right now: a process that left
/// the command's tree may still be writing to it.
fn output_tail(path: &std::path::Path) -> Vec<u8> {
    use std::io::{Read, Seek, SeekFrom};
    let mut tail = Vec::new();
    if let Ok(mut file) = std::fs::File::open(path) {
        let len = file.metadata().map_or(0, |m| m.len());
        let from = len.saturating_sub(OUTPUT_TAIL);
        if file.seek(SeekFrom::Start(from)).is_ok() {
            let _ = file.take(OUTPUT_TAIL).read_to_end(&mut tail);
        }
    }
    tail
}

/// A value another process cannot guess: `RandomState` is seeded from the
/// operating system's random source.
fn unpredictable() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default(),
    );
    hasher.finish()
}

/// Die letzte nicht-leere Ausgabezeile — bevorzugt stderr, sonst stdout —,
/// gekürzt auf eine knappe Länge (`agentkit::one_line`, dasselbe Muster wie
/// die Fortschrittsanzeige der Haupt-CLI): der Grund landet im nächsten
/// Arbeitspaket (§12), er soll knapp und lesbar sein, kein ganzer Log-Dump.
fn last_meaningful_line(stdout: &[u8], stderr: &[u8]) -> String {
    let last_non_empty = |bytes: &[u8]| -> Option<String> {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .map(str::to_string)
    };
    let line = last_non_empty(stderr)
        .or_else(|| last_non_empty(stdout))
        .unwrap_or_else(|| "Prüfkommando fehlgeschlagen (keine Ausgabe)".to_string());
    agentkit::one_line(&line, 200)
}

/// Journals a failed attempt (`AttemptFinished` + `WorkItemFailed`) and releases
/// the item for another attempt while `max_attempts` allows it. Otherwise it
/// stays `Failed`, and the scheduler counts it, and all that depends on it, as
/// blocked for good (`state::blocked_by`).
fn record_failure(
    store: &Arc<WorkStore>,
    meta: AttemptOutcomeMeta<'_>,
    kind: FailureKind,
    message: String,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<AttemptOutcome, WorkError> {
    let (kind, message, keep) = outcome_for_kept_work(meta.git, kind, message)?;
    store.submit(WorkEvent::AttemptFinished {
        attempt: meta.attempt_id.clone(),
        status: AttemptStatus::Failed,
        summary: None,
        failure: Some(FailureInfo {
            kind,
            message: message.clone(),
        }),
        steps: meta.steps,
        tool_calls: meta.tool_calls,
        at_ms: meta.at_ms,
    })?;
    // Rollback (§19): a failed attempt must not poison the next one. Discarded
    // rather than kept, because the diagnosis is in the `Failure` just journaled
    // and in the stored artifacts, not in the working tree.
    if !keep {
        meta.git.discard()?;
    }
    // `finish_failed_attempt` (siehe dort) ist der gemeinsame Kern mit
    // `recovery::recover_matching`s nachgeholtem Fehlschlag (Befund 2 des
    // Code-Reviews) — dieselbe "ist `max_attempts` erschöpft?"-Entscheidung
    // soll nur an einer Stelle stehen.
    let released = crate::recovery::finish_failed_attempt(
        store,
        &meta.item_id,
        &meta.attempt_id,
        |item| {
            format!(
                "Wiederholung {}/{}",
                item.attempt_count + 1,
                item.max_attempts
            )
        },
        meta.at_ms,
    )?;
    on_progress(WorkProgress::ItemDone {
        item: meta.item_id,
        ok: false,
        summary: message,
    });
    Ok(if released {
        AttemptOutcome::FailedRetryable
    } else {
        AttemptOutcome::FailedExhausted
    })
}

/// Journals an attempt whose work is not on the item branch. Nothing is rolled
/// back: the finished work may exist only in the worktree. The item stays
/// claimed until the coordinator has stopped the run
/// ([`AttemptOutcome::CommitFailed`]).
fn record_commit_failure(
    store: &Arc<WorkStore>,
    meta: &AttemptOutcomeMeta<'_>,
    message: String,
) -> Result<AttemptOutcome, WorkError> {
    store.submit(WorkEvent::AttemptFinished {
        attempt: meta.attempt_id.clone(),
        status: AttemptStatus::Failed,
        summary: None,
        failure: Some(FailureInfo {
            kind: FailureKind::CommitFailure,
            message: message.clone(),
        }),
        steps: meta.steps,
        tool_calls: meta.tool_calls,
        at_ms: meta.at_ms,
    })?;
    Ok(AttemptOutcome::CommitFailed {
        attempt_id: meta.attempt_id.clone(),
        message,
    })
}

/// The coordinator's part of a commit failure: the attempt counts against
/// `max_attempts` and the item is released while attempts remain.
fn finish_commit_failure(
    store: &Arc<WorkStore>,
    item_id: WorkItemId,
    attempt_id: &AttemptId,
    message: String,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<(), WorkError> {
    crate::recovery::finish_failed_attempt(
        store,
        &item_id,
        attempt_id,
        |item| {
            format!(
                "Retry {}/{} (result not committed)",
                item.attempt_count + 1,
                item.max_attempts
            )
        },
        now_ms(),
    )?;
    on_progress(WorkProgress::ItemDone {
        item: item_id,
        ok: false,
        summary: message,
    });
    Ok(())
}

/// Kind and message for an attempt that delivered nothing, and whether its
/// worktree has to stay. If it left the uncommitted work of an earlier attempt
/// untouched, that work stays and the kind is `CommitFailure`, by which the next
/// attempt knows to continue on it.
fn outcome_for_kept_work(
    git: &GitAttemptCtx,
    kind: FailureKind,
    message: String,
) -> Result<(FailureKind, String, bool), WorkError> {
    Ok(if git.work_is_untouched()? {
        let message = format!("{}. {WORK_KEPT}", message.trim_end_matches('.'));
        (FailureKind::CommitFailure, message, true)
    } else {
        (kind, message, false)
    })
}

/// Journals an interrupted attempt through the shared
/// [`crate::recovery::interrupt_attempt`], the same journal sequence as for an
/// expired lease in `recovery::recover_matching`. It is no failed attempt and
/// does NOT count against `max_attempts`.
///
/// Its changes are rolled back like those of a failed attempt, except for
/// untouched work of an earlier one ([`outcome_for_kept_work`]).
fn record_interrupted(
    store: &Arc<WorkStore>,
    meta: AttemptOutcomeMeta<'_>,
    reason: &str,
    on_progress: &mut dyn FnMut(WorkProgress),
) -> Result<(), WorkError> {
    let (kind, failure_message, keep) =
        outcome_for_kept_work(meta.git, FailureKind::Interrupted, reason.to_string())?;
    crate::recovery::interrupt_attempt(
        store,
        crate::recovery::InterruptedAttempt {
            item_id: &meta.item_id,
            attempt_id: &meta.attempt_id,
            steps: meta.steps,
            tool_calls: meta.tool_calls,
            kind,
            failure_message,
            release_reason: "attempt interrupted; the item is released for a new attempt"
                .to_string(),
            at_ms: meta.at_ms,
        },
    )?;
    if !keep {
        meta.git.discard()?;
    }
    on_progress(WorkProgress::ItemDone {
        item: meta.item_id,
        ok: false,
        summary: "interrupted".to_string(),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Once used up, the wall time stays used up, also when the system clock
    /// is set back an hour.
    #[test]
    fn a_clock_change_does_not_reopen_the_wall_time_budget() {
        let budget = WorkBudget {
            max_wall_time_secs: Some(60),
            ..WorkBudget::default()
        };
        let clock = RunClock::new(now_ms() - 61_000, &budget);
        assert_eq!(clock.left(), Some(Duration::ZERO));
        let set_back = now_ms() - 3_600_000;
        assert!(set_back - clock.started_at_ms(set_back) >= 60_000);
    }

    fn run_verification_command(
        command: &str,
        workspace: &str,
        timeout_secs: u64,
    ) -> Result<VerificationRun, WorkError> {
        run_cancellable_verification_command(
            command,
            workspace,
            timeout_secs,
            &agentkit::new_cancel(),
        )
    }

    /// Writes a verification command into `ws` whose launcher starts a worker
    /// and exits, so the worker's parent is gone while the command still
    /// runs. The worker writes `started.txt`, waits a few seconds and then
    /// writes `survived.txt`.
    fn write_slow_command(ws: &std::path::Path) -> &'static str {
        #[cfg(windows)]
        let (command, scripts) = (
            "cmd /C .\\outer.cmd",
            [
            (
                "outer.cmd",
                "@cmd /C .\\launcher.cmd\r\n@ping -n 10 127.0.0.1 >nul\r\n",
            ),
            ("launcher.cmd", "@start /b cmd /C .\\inner.cmd\r\n"),
            (
                "inner.cmd",
                "@echo x> started.txt\r\n@ping -n 5 127.0.0.1 >nul\r\n@echo x> survived.txt\r\n",
            ),
            ],
        );
        #[cfg(not(windows))]
        let (command, scripts) = (
            "sh outer.sh",
            [
                ("outer.sh", "sh launcher.sh\nsleep 9\ntrue\n"),
                ("launcher.sh", "sh inner.sh &\n"),
                (
                    "inner.sh",
                    "echo x > started.txt\nsleep 4\necho x > survived.txt\n",
                ),
            ],
        );
        for (name, text) in scripts {
            std::fs::write(ws.join(name), text).unwrap();
        }
        command
    }

    /// #388: the run's stop switch ends a running verification command with
    /// everything it started, and the result is no failure.
    #[test]
    fn stop_ends_a_running_verification_command_and_its_children() {
        let ws = std::env::temp_dir().join(format!(
            "agentkit_work_verify_cancel_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let command = write_slow_command(&ws);
        let cancel = agentkit::new_cancel();
        let started = ws.join("started.txt");

        let outcome = std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(60);
                while !started.exists() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                cancel.store(true, Ordering::SeqCst);
            });
            run_cancellable_verification_command(command, ws.to_str().unwrap(), 60, &cancel)
        })
        .unwrap();

        assert!(matches!(outcome, VerificationRun::Interrupted));
        assert!(started.exists(), "the command never started");
        // Longer than the grandchild's own wait.
        std::thread::sleep(Duration::from_secs(6));
        assert!(
            !ws.join("survived.txt").exists(),
            "a process below the command outlived the stop"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// A check that passes takes what it left running with it.
    #[test]
    fn a_passed_verification_command_leaves_no_process_behind() {
        let ws =
            std::env::temp_dir().join(format!("agentkit_work_verify_rest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        write_slow_command(&ws);
        #[cfg(windows)]
        let (command, text) = (
            "cmd /C .\\check.cmd",
            "@call .\\launcher.cmd\r\n:wait\r\n@if not exist started.txt goto wait\r\n@exit /b 0\r\n",
        );
        #[cfg(not(windows))]
        let (command, text) = (
            "sh check.sh",
            "sh launcher.sh\nwhile [ ! -e started.txt ]; do sleep 0.05; done\n",
        );
        let script = command.rsplit(['\\', ' ']).next().unwrap();
        std::fs::write(ws.join(script), text).unwrap();
        let dir = ws.to_string_lossy();
        let cancel = agentkit::new_cancel();
        let outcome = run_cancellable_verification_command(command, &dir, 60, &cancel).unwrap();
        assert!(matches!(outcome, VerificationRun::Passed));
        std::thread::sleep(Duration::from_secs(6));
        assert!(!ws.join("survived.txt").exists());
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// A command that cannot be ended is no verdict and no plain stop: the run
    /// must not start another attempt next to it.
    #[test]
    fn a_verification_command_that_survives_its_end_is_a_hard_error() {
        let stopped = agentkit::new_cancel();
        stopped.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        let slow = "ping -n 60 127.0.0.1";
        #[cfg(not(windows))]
        let slow = "sleep 60";
        for (timeout, cancel) in [(0, agentkit::new_cancel()), (60, stopped)] {
            let start = Instant::now();
            let result = verify_with(slow, ".", timeout, &cancel, |child, lifeline| {
                agentkit::coding::end_tied(child, lifeline)?;
                Err("still there".to_string())
            });
            let Err(WorkError::Io(text)) = result else {
                panic!("the surviving command was dropped");
            };
            assert!(text.contains("could not be ended (still there)"), "{text}");
            assert!(start.elapsed() < Duration::from_secs(30));
        }
    }

    #[test]
    fn only_the_end_of_a_long_output_is_read() {
        let path = std::env::temp_dir().join(format!("agentkit_work_tail_{}", std::process::id()));
        let mut text = vec![b'x'; OUTPUT_TAIL as usize];
        text.extend_from_slice(b"\nlast line\n");
        std::fs::write(&path, &text).unwrap();
        let tail = output_tail(&path);
        assert_eq!(tail.len() as u64, OUTPUT_TAIL);
        assert_eq!(last_meaningful_line(&tail, b""), "last line");
        std::fs::remove_file(&path).unwrap();
        assert!(output_tail(&path).is_empty());
    }

    /// A stop leaves no verdict, whatever the exit code says: in a Windows
    /// console Ctrl-C reaches the command itself, which may end with 0.
    #[test]
    fn stop_beats_a_successful_exit_of_the_verification_command() {
        let cancel = agentkit::new_cancel();
        cancel.store(true, Ordering::SeqCst);
        for _ in 0..5 {
            let outcome =
                run_cancellable_verification_command("cargo --version", ".", 60, &cancel).unwrap();
            assert!(matches!(outcome, VerificationRun::Interrupted));
        }
    }

    /// `--sandbox` (#87): a verification command runs only sandboxed. Where
    /// the sandbox cannot be enforced it is a hard error before the start and
    /// the command never runs; where it can, the command writes only in the
    /// item's workspace.
    #[test]
    fn verification_command_under_the_sandbox_switch_is_sandboxed_or_refused() {
        // The switch is process-global: run this test alone in a child.
        if !agentkit::sandbox::requested() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runner::tests::verification_command_under_the_sandbox_switch_is_sandboxed_or_refused",
                    "--nocapture",
                ])
                .env(agentkit::sandbox::SANDBOX_ENV, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let base = std::env::temp_dir().join(format!(
            "agentkit_work_verify_sandbox_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let (ws, outside) = (base.join("ws"), base.join("outside"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        // The sandbox refuses a workspace path with a symbolic link in it.
        let ws = ws.canonicalize().unwrap();
        let outside = outside.canonicalize().unwrap();
        let ws_str = ws.to_str().unwrap();
        match agentkit::sandbox::check() {
            Err(e) => {
                let err = match run_verification_command("touch marker.txt", ws_str, 60) {
                    Err(err) => err.to_string(),
                    Ok(_) => panic!("the verification command ran without the sandbox"),
                };
                assert!(err.contains("verification command"), "{err}");
                assert!(err.contains(&e), "{err}");
                assert!(!ws.join("marker.txt").exists());
            }
            Ok(()) => {
                let inside = run_verification_command("touch inside.txt", ws_str, 60).unwrap();
                assert!(matches!(inside, VerificationRun::Passed));
                assert!(ws.join("inside.txt").exists());
                // Relative: the command is split at whitespace, and the temp
                // directory's absolute path may contain a space.
                let target = outside.join("escape.txt");
                let denied =
                    run_verification_command("touch ../outside/escape.txt", ws_str, 60).unwrap();
                assert!(matches!(denied, VerificationRun::Failed(_)));
                assert!(!target.exists());
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// An output file is created new: a symbolic link at its path is not
    /// followed, the file it points at stays unchanged.
    #[cfg(unix)]
    #[test]
    fn output_file_never_follows_a_link() {
        let base =
            std::env::temp_dir().join(format!("agentkit_work_verify_link_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("keep.txt");
        std::fs::write(&target, "keep").unwrap();
        let link = base.join("stdout.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(new_output_file(&link).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Each call gets its own new directory, private to the user on unix.
    #[test]
    fn output_dir_is_new_and_private_per_call() {
        let (a, b) = (private_output_dir().unwrap(), private_output_dir().unwrap());
        assert_ne!(a, b);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        std::fs::remove_dir(&a).unwrap();
        std::fs::remove_dir(&b).unwrap();
    }

    /// #305: a diff over the cap is cut at a line end and names the
    /// command for the full diff; one under the cap stays whole.
    #[test]
    fn review_diff_is_cut_at_a_line_end_over_the_cap() {
        let line = "+0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
        let big = line.repeat(REVIEW_DIFF_MAX_BYTES / line.len() + 10);
        let out = format_review_diff("git diff a b", &big, false);
        let shown = truncate_at_line(&big, REVIEW_DIFF_MAX_BYTES);
        assert!(shown.len() <= REVIEW_DIFF_MAX_BYTES);
        assert!(shown.ends_with('\n'), "cut inside a line");
        assert!(
            out.contains(&format!("cut after {} bytes", shown.len())),
            "{out}"
        );
        assert!(out.contains("The full diff is `git diff a b`."));

        let small = format_review_diff("git diff a b", "+one line\n", false);
        assert!(!small.contains("cut"), "{small}");
        let cut_by_git = format_review_diff("git diff a b", "+one line\n", true);
        assert!(cut_by_git.contains("cut after 10 bytes"), "{cut_by_git}");
        assert!(small.contains("+one line"));
        assert!(!small.contains("cut"), "{small}");
    }

    /// #305: a first line longer than the cap is cut at a character
    /// boundary, never inside a multi-byte character.
    #[test]
    fn review_diff_cut_respects_character_boundaries() {
        let text = "\u{e4}".repeat(REVIEW_DIFF_MAX_BYTES);
        let shown = truncate_at_line(&text, REVIEW_DIFF_MAX_BYTES + 1);
        assert_eq!(shown.len(), REVIEW_DIFF_MAX_BYTES);
    }

    /// #305: a diff of a Markdown file with a code fence cannot close the
    /// block early; an empty diff says so instead of an empty block.
    #[test]
    fn review_diff_fence_outlasts_backticks_and_empty_diff_is_named() {
        let out = format_review_diff("git diff a b", "+```rust\n+fn x() {}\n+```\n", false);
        assert!(out.contains("````diff\n"), "{out}");
        assert!(out.trim_end().ends_with("````"), "{out}");

        let empty = format_review_diff("git diff a b", "", false);
        assert!(empty.contains("is empty"), "{empty}");
        assert!(!empty.contains("```"));
    }
}
