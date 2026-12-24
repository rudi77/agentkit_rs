//! `WorkEvent` — der einzige Mutator des Zustands.
//!
//! Every journal line is one of these 27 events (see the plan, "Journal
//! format"). There is deliberately **no** `WorkItemReady` (readiness is a
//! derived view, `state::ready_items`) and **no** separate
//! `WorkItemStarted`/`WorkItemCanceled`:
//!
//! - `WorkItemClaimed` schaltet das Item direkt auf `Running` — es gibt kein
//!   `Claimed` mehr dazwischen (siehe `WorkItemStatus`-Moduldoku in `model.rs`
//!   für den Bug, den das behebt). `LeaseRenewed` ist danach reine
//!   Lease-Verlängerung ohne Statuswirkung.
//! - Der Wechsel eines Items nach `Canceled` hängt an `RunCanceled`: Abbruch ist
//!   im MVP immer laufweit (§28 Umfang), daher kaskadiert ein Ereignis auf alle
//!   nicht-terminalen Items des Laufs statt eines Ereignisses je Item.
//! - `ProjectCreated` gehört einem Vorhaben genau einmal — ein zweites lehnt
//!   `state::apply` ab (siehe dort). Ein Budget-Wechsel läuft deshalb über das
//!   eigene `BudgetUpdated`, nicht über ein zweites `ProjectCreated`.

use serde::{Deserialize, Serialize};

use crate::model::{
    AttemptId, AttemptStatus, AttemptUsage, CompletionReason, FailureInfo, RunId, WorkArtifact,
    WorkBudget, WorkItem, WorkItemId, WorkProject, WorkRun,
};

/// `by`-Wert der Laufzeit für eine automatisierte Prüfung (`VerificationPolicy::
/// AutomatedTests`) — nie ein Modellargument, siehe `event.rs`-Moduldoku und
/// `WorkAttempt::verification`.
pub const AUTOMATED_TESTS_BY: &str = "automated_tests";
/// `by`-Wert der Laufzeit für eine menschliche Freigabe/Ablehnung (`agentkit
/// work approve|reject`) — dieselbe Begründung wie [`AUTOMATED_TESTS_BY`].
pub const HUMAN_BY: &str = "human";
/// `by` value of the runtime for a peer review (`VerificationPolicy::PeerReview`);
/// same reasoning as [`AUTOMATED_TESTS_BY`].
pub const PEER_REVIEW_BY: &str = "peer_review";
/// `by` value of the approval of a `VerificationPolicy::Composite` once all of
/// its checks passed. A rejection names the check that rejected
/// ([`AUTOMATED_TESTS_BY`] or [`PEER_REVIEW_BY`]).
pub const COMPOSITE_BY: &str = "composite";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkEvent {
    /// Ein neues Vorhaben wurde angelegt.
    ProjectCreated { project: WorkProject },
    /// Das Budget des Vorhabens wurde geändert — der Weg, einen wegen
    /// `BudgetExceeded` pausierten Lauf fortsetzbar zu machen. Bewusst ein eigenes
    /// Ereignis und kein zweites `ProjectCreated`: das Journal ist die Historie des
    /// Vorhabens und darf nicht behaupten, es sei zweimal angelegt worden.
    BudgetUpdated { budget: WorkBudget, at_ms: u64 },
    /// Ein neuer Lauf des Projekts hat begonnen.
    RunStarted { run: WorkRun },
    /// Ein neues Work Item wurde eingeplant (Planungspfad oder `--items`-Datei).
    WorkItemCreated { item: WorkItem },
    /// Ein Work-Item-AGENT hat über `work_add_item` ein Item angelegt. Wirkt
    /// wie `WorkItemCreated`, hält aber die Herkunft fest (`state::
    /// WorkState::is_agent_added`): ein Prüfkommando, das das MODELL gesetzt
    /// hat, läuft nur nach Freigabe (`runner::record_success`), eines vom
    /// Bediener wie bisher ohne Rückfrage. Ein eigenes Ereignis statt eines
    /// Feldes am Item, weil Anlegen und Herkunft EIN Journal-Eintrag sein
    /// müssen — zwei Einträge ließen zwischen sich eine Absturzlücke, in der
    /// ein Modell-Kommando als Bediener-Kommando gälte.
    WorkItemAddedByAgent { item: WorkItem, attempt: AttemptId },
    /// A new attempt of the planning item `item` started over: the items
    /// that its earlier attempts added and that never ran (`discarded`) are
    /// canceled. An event of its own, not a cascade of `WorkItemFailed` or
    /// `WorkItemReleased`: an existing journal must replay to the state it
    /// had, and such a journal may show those items running.
    PlanDiscarded {
        item: WorkItemId,
        discarded: Vec<WorkItemId>,
        at_ms: u64,
    },
    /// Ein Agent hat ein Item beansprucht: legt Attempt und Lease an, Item
    /// wechselt `Pending` → `Running` (Claim und Start fallen bei einem
    /// synchronen Ein-Prozess-Worker zusammen, siehe Moduldoku).
    WorkItemClaimed {
        item: WorkItemId,
        agent: String,
        attempt: AttemptId,
        lease_expires_ms: u64,
        at_ms: u64,
    },
    /// Das Lease wurde verlängert (Heartbeat aus dem `AgentEvent`-Callback).
    /// Reine Fristverlängerung — keine Statuswirkung auf das Item.
    LeaseRenewed {
        item: WorkItemId,
        attempt: AttemptId,
        lease_expires_ms: u64,
        at_ms: u64,
    },
    /// Ein Versuch hat ein Artefakt abgelegt.
    ArtifactCreated { artifact: WorkArtifact },
    /// Ein Versuch ist zu Ende — Ergebnis am Attempt selbst, unabhängig davon,
    /// ob das Item danach als `Completed` oder `Failed` gilt.
    AttemptFinished {
        attempt: AttemptId,
        status: AttemptStatus,
        summary: Option<String>,
        failure: Option<FailureInfo>,
        steps: u32,
        tool_calls: u32,
        at_ms: u64,
    },
    /// Usage of an attempt (`WorkAttempt::usage`: model usage and tool
    /// calls), journaled as soon as an agent of it ends: once for the author,
    /// before the outcome, and once per peer review, each only when it is not
    /// zero. Adds to the attempt's usage; a journal from before the reviews
    /// were counted holds one per attempt and reads the same. A distinct
    /// event instead of new fields on `AttemptFinished`: that event is
    /// written in several places (recovery, verification, integration) that
    /// have no usage, and only after a verification that can take long.
    AttemptUsageRecorded {
        attempt: AttemptId,
        usage: AttemptUsage,
        at_ms: u64,
    },
    /// Das Item ist fertig: `Running` → `Completed`.
    WorkItemCompleted {
        item: WorkItemId,
        attempt: AttemptId,
        at_ms: u64,
    },
    /// Der Versuch ist fachlich gescheitert: Item → `Failed`,
    /// `attempt_count` steigt (zählt gegen `max_attempts`).
    WorkItemFailed {
        item: WorkItemId,
        attempt: AttemptId,
        at_ms: u64,
    },
    /// Das Item kehrt nach `Pending` zurück — entweder als Retry nach `Failed`
    /// oder als Recovery eines abgelaufenen Leases (aus `Running`). In
    /// letzterem Fall zählt der unterbrochene Versuch NICHT gegen
    /// `max_attempts` (siehe Plan, §18-Abweichung).
    WorkItemReleased {
        item: WorkItemId,
        reason: String,
        at_ms: u64,
    },
    /// The attempt limit of one item was raised by `extra_attempts` (`agentkit
    /// work retry --extra-attempts N`). Only `max_attempts` changes — no status
    /// change, `attempt_count` stays; the item returns to `Pending` through a
    /// separate `WorkItemReleased`. A distinct event instead of a new field on
    /// `WorkItemReleased`: a release also happens on recovery, where the limit
    /// must not move.
    WorkItemAttemptsExtended {
        item: WorkItemId,
        extra_attempts: u32,
        at_ms: u64,
    },
    /// The operator changed the text of an item (`agentkit work edit-item`):
    /// each `Some` field replaces the old value, `None` keeps it. Only
    /// `Pending` and `Failed` items accept it (`WorkState::check_editable`):
    /// a running or waiting attempt already works from the old text, a done
    /// item is history. The next work package reads the new text.
    WorkItemEdited {
        item: WorkItemId,
        title: Option<String>,
        description: Option<String>,
        acceptance_criteria: Option<Vec<String>>,
        at_ms: u64,
    },
    /// The operator deleted an item (`agentkit work delete-item`). A
    /// tombstone, not an erasure: the item moves to
    /// `WorkState::deleted_items`, its attempts and artifacts stay where they
    /// are, and the earlier events of the item stay in the journal. Scheduling
    /// and every item list see only `WorkState::items`, so the item is gone
    /// from both. The rules are in `WorkState::check_deletable`.
    WorkItemDeleted { item: WorkItemId, at_ms: u64 },
    /// Reine Journal-Markierung für eine Kompaktierung — mutiert keinen
    /// Domänenzustand, nur der Store reagiert darauf.
    CheckpointCreated { seq: u64, at_ms: u64 },
    /// Ein laufender Lauf wurde pausiert.
    RunPaused {
        run: RunId,
        reason: String,
        at_ms: u64,
    },
    /// Ein pausierter Lauf wurde fortgesetzt.
    RunResumed { run: RunId, at_ms: u64 },
    /// Der Lauf ist beendet — erfolgreich oder wegen Budget/Blockade.
    RunCompleted {
        run: RunId,
        reason: CompletionReason,
        at_ms: u64,
    },
    /// Der Lauf wurde abgebrochen; kaskadiert auf alle nicht-terminalen Items.
    RunCanceled { run: RunId, at_ms: u64 },
    /// `work_claim` hat Aussagen im Wissensgraphen festgehalten (Phase 4,
    /// §11/§14 — dort `ClaimRecorded` genannt; hier bewusst im Plural, weil
    /// ein einzelner Tool-Aufruf mehrere Aussagen auf einmal ablegt, siehe
    /// `tools::register_work_tools`). Reine Buchführung am Versuch — HÄNGT
    /// `claim_ids` an, ersetzt sie nicht: ein Versuch darf `work_claim`
    /// mehrfach aufrufen.
    ClaimsRecorded {
        attempt: AttemptId,
        claim_ids: Vec<String>,
        at_ms: u64,
    },
    /// Der Versuch war erfolgreich, muss aber noch geprüft werden
    /// (`VerificationPolicy` ≠ `None`): `Running` → `AwaitingVerification`
    /// (Phase 5a, §10). Entfernt bewusst NICHT das Lease (anders als
    /// `WorkItemCompleted`/`WorkItemFailed`/`WorkItemReleased`) — solange das
    /// Item wartet, bleibt es die einzige Quelle, welcher Versuch geprüft
    /// wird (`WorkToolCtx`/CLI `approve`/`reject` lesen `attempt` darüber).
    /// `recovery::recover_matching` schließt dieses Lease trotzdem
    /// strukturell von jedem Zeitablauf aus — ein
    /// wartendes Human-Gate darf nicht durch eine Lease-Frist zerstört werden.
    WorkItemSubmittedForVerification {
        item: WorkItemId,
        attempt: AttemptId,
        at_ms: u64,
    },
    /// Die Prüfung hat den Versuch akzeptiert. Reine Buchführung am Versuch
    /// (`WorkAttempt::verification`) — der Statusübergang selbst läuft über
    /// das nachfolgende `WorkItemCompleted` (jetzt auch aus
    /// `AwaitingVerification` erlaubt, siehe `WorkItemStatus::can_transition_to`).
    /// `by` ist `"automated_tests"`, `"human"` (siehe [`AUTOMATED_TESTS_BY`]/
    /// [`HUMAN_BY`]) oder — bei `VerificationPolicy::IndependentAgent` — die
    /// `agent_id` des Prüf-Agenten aus dessen `WorkToolCtx` (Tool
    /// `work_verdict`, Phase 5b): in JEDEM Fall setzt die Laufzeit es aus dem
    /// Ausführungskontext, nie ein Modellargument. `reason` ist die optionale
    /// Notiz aus `agentkit work approve --reason`.
    ///
    /// Synchronous checks add two `by` values: [`PEER_REVIEW_BY`] for a
    /// `VerificationPolicy::PeerReview` (reason: the reviewer's text above
    /// its verdict line, if any) and [`COMPOSITE_BY`] for a
    /// `VerificationPolicy::Composite` whose checks all passed (reason: one
    /// line `<by>: <note>` per check, in list order).
    VerificationApproved {
        item: WorkItemId,
        attempt: AttemptId,
        by: String,
        reason: Option<String>,
        at_ms: u64,
    },
    /// Die Prüfung hat den Versuch abgelehnt. Reine Buchführung am Versuch,
    /// wie [`WorkEvent::VerificationApproved`] — der Statusübergang läuft über
    /// das nachfolgende `WorkItemFailed` (erhöht `attempt_count`, jetzt auch
    /// aus `AwaitingVerification` erlaubt) und ggf. `WorkItemReleased`, exakt
    /// derselbe Mechanismus wie ein regulärer fachlicher Fehlschlag (siehe
    /// `recovery::finish_failed_attempt`). `reason` ist hier PFLICHT: er landet
    /// im nächsten Arbeitspaket unter den vorherigen Fehlversuchen (§12).
    /// A rejected synchronous check sets `by` to the check that rejected
    /// ([`AUTOMATED_TESTS_BY`] or [`PEER_REVIEW_BY`]), also inside a composite.
    VerificationRejected {
        item: WorkItemId,
        attempt: AttemptId,
        by: String,
        reason: String,
        at_ms: u64,
    },
    /// Der Promotionsschritt für die Claim-IDs aller Versuche eines Items ist
    /// nach bestandener Verifikation abgeschlossen (§11, Phase 5b). Das heißt
    /// NICHT, dass jede ID kanonisch wurde: was der Graph vorläufig lässt
    /// (z. B. ohne geprüften Beleg), steht trotzdem in `claim_ids`. Reine
    /// Buchführung am Item (`WorkItem::claims_promoted`), setzt nur das Flag,
    /// mutiert sonst nichts. Wird NUR journalt, wenn die Promotion wirklich
    /// gelungen ist (`graph::promote_after_completion`) — ein Fehlschlag
    /// journalt nichts, damit ein späterer Resume
    /// (`recovery::recover_pending_promotions`) automatisch einen neuen
    /// Versuch bekommt.
    ClaimsPromoted {
        item: WorkItemId,
        claim_ids: Vec<String>,
        at_ms: u64,
    },
}
