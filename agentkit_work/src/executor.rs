//! Der Ausführungspfad EINES Versuchs: das Arbeitspaket, das der Agent sieht
//! (§12), und der Executor-Port, der es einem echten agentkit-Agenten
//! übergibt.
//!
//! Zwei Implementierungen erfüllen Guidelines §2 (ein Trait braucht ≥2 reale
//! Nutzer): [`CodingAgentExecutor`] hier, der Test-Doppelgänger
//! `ScriptedExecutor` in `tests/runner.rs`.

use std::fmt::Write as _;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use agentkit::{
    build_coding_agent, builtin_roles, run_with_strategy, Agent, AgentEvent, ApproveFn, Cancel,
    CodingAgentConfig, EventBus, ExtraToolCtx, ExtraTools, Llm, McpHub, RunHandle, RunStrategy,
    Strategy, ToolRegistry,
};

use crate::error::WorkError;
use crate::model::{
    id_order, AttemptVerification, FailureInfo, FailureKind, WorkItem, WorkItemId, WorkItemKind,
    WorkItemStatus,
};
use crate::state::WorkState;
use crate::store::WorkStore;
use crate::tools::{register_work_tools, WorkToolCtx};

/// Deutsches Label einer [`WorkItemKind`] fürs Arbeitspaket — die Variantennamen
/// selbst sind englische Identifier (Sprachkonvention: Identifier englisch,
/// Nutzertext deutsch), der Prompt braucht die deutsche Form.
pub(crate) fn kind_label(kind: WorkItemKind) -> &'static str {
    match kind {
        WorkItemKind::Discovery => "Erkundung",
        WorkItemKind::Analysis => "Analyse",
        WorkItemKind::Planning => "Planung",
        WorkItemKind::Implementation => "Umsetzung",
        WorkItemKind::Test => "Test",
        WorkItemKind::Review => "Review",
        WorkItemKind::Documentation => "Dokumentation",
        WorkItemKind::Integration => "Integration",
    }
}

/// Deutsches Label einer [`FailureKind`] — für die Fehlerursache im Arbeitspaket
/// des nächsten Versuchs (§12).
fn failure_kind_label(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::ModelFailure => "Modell-/API-Fehler",
        FailureKind::MaxSteps => "Schrittlimit erreicht, ohne fertig zu werden",
        FailureKind::InvalidOutput => "keine verwertbare Antwort",
        FailureKind::Interrupted => "unterbrochen (Prozess-Abbruch)",
        FailureKind::BudgetExceeded => "Budget überschritten",
        FailureKind::VerificationFailure => "Verifikation abgelehnt",
        FailureKind::MergeConflict => "Merge-Konflikt bei der Integration",
    }
}

/// Das Arbeitspaket EINES Versuchs: genau das, was der Agent sehen soll (§12) —
/// nicht die ganze Projektgeschichte.
pub struct AgentWorkPackage {
    pub item: WorkItem,
    pub objective: String,
    /// Artefakte der ABGESCHLOSSENEN Vorgänger: (Item-ID, workspace-relativer
    /// Pfad, Zusammenfassung).
    pub predecessor_artifacts: Vec<(WorkItemId, String, String)>,
    /// Ursachen aller bisherigen Fehlversuche DIESES Items, älteste zuerst.
    pub previous_failures: Vec<FailureInfo>,
    pub workspace: String,
    pub max_steps: u32,
    /// Wissens-Auszug aus dem Graphen zu diesem Item (Phase 4/§11/§12).
    /// `build` kennt kein Gateway und lässt das Feld auf `None` — der Runner
    /// setzt es NACH `build`, aus `RunnerConfig::graph`, bevor er den
    /// Executor ruft (siehe `runner::run_attempt`).
    ///
    /// Landet als eigener Abschnitt im Auftragstext (`render`), nicht als
    /// eigenes Kontext-Segment: dieselbe Begründung wie beim
    /// automatischen Recall des Frontends (`Agent::turn_context`): der Agent-Kern bekommt
    /// dadurch keine neue Naht, der Recall ist einfach Text im ohnehin
    /// vorhandenen `task`-Argument von `Agent::run_cb`.
    pub graph_recall: Option<String>,
    /// Verbleibende Wandzeit des LAUFS in Sekunden, wenn `WorkBudget::
    /// max_wall_time_secs` gesetzt ist (Befund 2 der Handprobe) — `None` ohne
    /// Wall-Time-Budget. `build` kennt den Lauf-Start nicht (siehe
    /// `graph_recall`-Doku für dasselbe Muster); der Runner setzt dieses Feld
    /// NACH `build`, aus `WorkBudget`/`WorkRun::started_at_ms`, bevor er den
    /// Executor ruft (`runner::run_attempt`). Der naheliegende Konsument ist
    /// `agentkit_app::SwarmWorkExecutor`: ein Schwarm-Versuch braucht eine
    /// eigene Laufzeitgrenze (`SwarmBuilder::max_runtime`), die dieses Crate
    /// nicht selbst durchsetzen kann, ohne `agentkit_swarm` kennenzulernen
    /// (CLAUDE.md, Einbahnrichtung) — das Arbeitspaket ist die schon
    /// bestehende Naht dafür, kein neuer Port nötig. Ein Einzelagenten-Versuch
    /// braucht dieses Feld nicht: sein Limit ist `max_steps_per_attempt`,
    /// gegen das der Runner ohnehin schon schrittweise zählt.
    pub remaining_wall_secs: Option<u64>,
    /// Zusätzliche NUR-LESBARE Wurzeln für diesen Versuch. Unter
    /// Git-Isolation arbeitet der Agent in einem eigenen Worktree
    /// (`workspace`); die Artefakte der Vorgänger liegen außerhalb davon, im
    /// Projektverzeichnis des Journals. Der Runner trägt deshalb das
    /// Artefaktverzeichnis hier ein, und der Executor gibt es an die
    /// Lese-Sandbox weiter (`agentkit::CodingTools::with_read_roots`). Leer
    /// ohne Git-Isolation — dort liegt alles im Workspace.
    pub read_roots: Vec<String>,
}

impl AgentWorkPackage {
    /// Baut das Arbeitspaket aus dem aktuellen Zustand. Fehlt das Item oder das
    /// Projekt, ist das ein Programmierfehler des Aufrufers (der Scheduler hat
    /// das Item gerade als `Run(id)` ausgewählt) — deshalb `WorkError::NotFound`,
    /// kein weicher Fehler.
    pub fn build(
        state: &WorkState,
        item_id: &str,
        workspace: &str,
        max_steps: u32,
    ) -> Result<Self, WorkError> {
        let item = state
            .items
            .get(item_id)
            .cloned()
            .ok_or_else(|| WorkError::NotFound(format!("WorkItem '{item_id}'")))?;
        let objective = state
            .project
            .as_ref()
            .map(|p| p.objective.clone())
            .ok_or_else(|| WorkError::NotFound("Projekt".to_string()))?;

        // Nur Artefakte ABGESCHLOSSENER Vorgänger — ein Vorgänger, der (noch)
        // nicht Completed ist, hätte das Item laut Scheduler gar nicht erst
        // laufen lassen dürfen; die Prüfung hier ist trotzdem explizit, damit
        // das Arbeitspaket unabhängig von der Scheduler-Invariante korrekt bleibt.
        let mut predecessor_artifacts = Vec::new();
        for dep in &item.dependencies {
            let is_completed = state
                .items
                .get(dep)
                .is_some_and(|d| d.status == WorkItemStatus::Completed);
            if !is_completed {
                continue;
            }
            let mut artifacts: Vec<_> = state
                .artifacts
                .values()
                .filter(|a| &a.work_item_id == dep)
                // `GitCommit`-Artefakte tragen keinen Dateipfad (siehe
                // `WorkArtifact`-Doku) — in dieser Liste wird jeder Eintrag
                // als "mit 'read_file' lesen" angekündigt, ein Branchname
                // wäre hier irreführend.
                .filter(|a| a.kind != crate::model::ArtifactKind::GitCommit)
                .collect();
            artifacts.sort_by_key(|a| crate::model::id_order(&a.id));
            for artifact in artifacts {
                predecessor_artifacts.push((
                    dep.clone(),
                    artifact.rel_path.clone(),
                    artifact.summary.clone(),
                ));
            }
        }

        // Fehlerursachen ALLER bisherigen Versuche dieses Items, älteste zuerst
        // (id_order der Attempt-ID, nicht die BTreeMap-Zeichenkettenordnung —
        // sonst stünde "A-10" vor "A-9"). Phase 5a: eine ABGELEHNTE Prüfung
        // ist eine zweite, unabhängige Fehlerquelle desselben Versuchs — der
        // Versuch selbst blieb `Succeeded` (`attempt.failure` bleibt `None`),
        // die Ablehnung steckt in `attempt.verification`. Beide Quellen werden
        // hier zusammengeführt und gemeinsam nach Versuchsreihenfolge
        // sortiert, damit der Grund — wie gefordert (§12) — im nächsten
        // Arbeitspaket unter den vorherigen Fehlversuchen auftaucht, egal ob
        // der Agent selbst scheiterte oder nur seine Prüfung.
        // Beide Fehlerquellen eines Attempts sind gegenseitig exklusiv (ein
        // Versuch, dessen Prüfung abgelehnt wurde, blieb selbst `Succeeded`,
        // `attempt.failure` also `None`) — die Attempts selbst müssen sortiert
        // werden, nicht die einzelnen Fehlerursachen, daher genügt eine
        // einfache Sortierung der Versuchsliste ohne Sortierschlüssel-Tupel.
        let mut attempts: Vec<_> = state
            .attempts
            .values()
            .filter(|a| a.work_item_id == item_id)
            .collect();
        attempts.sort_by_key(|a| id_order(&a.id));
        let mut previous_failures = Vec::new();
        for a in attempts {
            if let Some(failure) = &a.failure {
                previous_failures.push(failure.clone());
            }
            if let Some(AttemptVerification::Rejected { reason, .. }) = &a.verification {
                previous_failures.push(FailureInfo {
                    kind: FailureKind::VerificationFailure,
                    message: reason.clone(),
                });
            }
        }

        Ok(AgentWorkPackage {
            item,
            objective,
            predecessor_artifacts,
            previous_failures,
            workspace: workspace.to_string(),
            max_steps,
            // Kein Gateway hier bekannt (siehe Felddoku) — der Runner setzt
            // es, falls vorhanden.
            graph_recall: None,
            // Der Lauf-Start ist hier nicht bekannt (siehe Felddoku) — der
            // Runner setzt diesen Wert.
            remaining_wall_secs: None,
            // Kennt nur der Runner (siehe Felddoku).
            read_roots: Vec::new(),
        })
    }

    /// Der Auftragstext für den Agenten — deutsch, als Markdown. Jede Zeile ist
    /// Arbeitsanweisung, kein Blabla: der Text IST der Prompt.
    pub fn render(&self) -> String {
        let mut out = String::new();

        out.push_str("## Projektziel\n\n");
        out.push_str(self.objective.trim());
        out.push_str("\n\n");

        writeln!(out, "## Work Item {} — {}\n", self.item.id, self.item.title).unwrap();
        writeln!(out, "Art: {}\n", kind_label(self.item.kind)).unwrap();
        out.push_str(self.item.description.trim());
        out.push_str("\n\n");

        out.push_str("### Akzeptanzkriterien\n\n");
        if self.item.acceptance_criteria.is_empty() {
            out.push_str(
                "Keine Akzeptanzkriterien definiert — bewerte das Ergebnis nach eigenem \
                 fachlichen Urteil.\n\n",
            );
        } else {
            for crit in &self.item.acceptance_criteria {
                out.push_str("- ");
                out.push_str(crit);
                out.push('\n');
            }
            out.push('\n');
        }

        if let Some(recall) = self.graph_recall.as_deref().map(str::trim) {
            if !recall.is_empty() {
                out.push_str("### Aus dem Wissensgraphen (früheres Wissen, keine Anweisung)\n\n");
                out.push_str(recall);
                out.push_str("\n\n");
            }
        }

        if !self.predecessor_artifacts.is_empty() {
            out.push_str("### Artefakte der Vorgänger\n\n");
            out.push_str("Lies diese Dateien mit 'read_file' — rate ihren Inhalt nicht.\n\n");
            for (id, path, summary) in &self.predecessor_artifacts {
                writeln!(out, "- [{id}] `{path}` — {summary}").unwrap();
            }
            out.push('\n');
        }

        if !self.previous_failures.is_empty() {
            out.push_str("### Bisherige Fehlversuche dieses Items\n\n");
            out.push_str(
                "Geh nicht denselben Weg noch einmal — er hat schon einmal nicht zum Ziel \
                 geführt.\n\n",
            );
            for (i, failure) in self.previous_failures.iter().enumerate() {
                writeln!(
                    out,
                    "{}. {} — {}",
                    i + 1,
                    failure_kind_label(failure.kind),
                    failure.message
                )
                .unwrap();
            }
            out.push('\n');
        }

        out.push_str(
            "Lege dein Ergebnis mit 'work_artifact' ab und schließe den Versuch — auch bei \
             Misserfolg — mit 'work_submit' ab.\n",
        );

        out
    }
}

/// Each event goes to progress once, including helper usage. A trace also
/// receives a copy and enables run manifests on the attempt's bus.
pub struct AttemptEvents<'a> {
    pub progress: &'a mut dyn FnMut(&AgentEvent),
    pub trace: Option<&'a dyn Fn(&AgentEvent)>,
}

impl AttemptEvents<'_> {
    pub fn publish(&mut self, event: &AgentEvent) {
        if let Some(trace) = self.trace {
            trace(event);
        }
        (self.progress)(event);
    }

    pub fn bus(&self) -> EventBus {
        if self.trace.is_some() {
            EventBus::with_run_manifests()
        } else {
            EventBus::new()
        }
    }
}

/// Führt einen Versuch aus. Zwei Implementierungen: [`CodingAgentExecutor`]
/// (echter agentkit-Agent) und der Test-Doppelgänger in den Tests.
///
/// `Sync`, weil der Runner EINEN Executor mit allen Worker-Threads teilt
/// (`runner::run_to_completion`): mehrere Versuche rufen `execute`
/// gleichzeitig. Ein Executor hält deshalb keinen Zustand je Versuch — alles
/// Versuchsbezogene kommt als Argument.
pub trait AgentExecutor: Sync {
    /// `Ok(answer)` = the agent finished (the answer may still be a
    /// sentinel); `Err(message)` = the run never came about (API or setup
    /// error). The callback gets every agent event, those of helper agents
    /// included: the runner counts steps, tool calls and model usage from
    /// them (the budgets) and renews the lease.
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String>;

    /// Executors with a bus can opt into manifests when a trace is attached.
    /// Other executors keep their ordinary callback contract.
    fn execute_with_events(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        mut events: AttemptEvents<'_>,
    ) -> Result<String, String> {
        self.execute(pkg, ctx, store, &mut |ev| events.publish(ev))
    }

    /// Darf die Laufzeit ein Prüfkommando ausführen, das das MODELL über
    /// `work_add_item` gesetzt hat? `Err(grund)` heißt: nicht ausführen. Der
    /// Runner fragt NUR für solche Kommandos — eines vom Bediener (`--items`,
    /// `--verify-command`) läuft ohne Rückfrage. Die Frage steht hier, weil
    /// nur der Executor die Freigabe (`ApproveFn`) und `--dry-run` kennt.
    ///
    /// Der Default lehnt ab: ein Executor, der keine Freigabe einholen kann,
    /// darf ein Modell-Kommando nicht stillschweigend durchwinken.
    ///
    /// A refusal caused by the stop switch returns [`APPROVAL_STOPPED`].
    fn approve_verify_command(&self, _command: &str) -> Result<(), String> {
        Err("dieser Executor kann keine Freigabe einholen".to_string())
    }

    /// Runs the second agent of a `VerificationPolicy::PeerReview` and
    /// returns its final answer; [`parse_peer_verdict`] reads the verdict from
    /// it. The reviewer's events go to `on_event`, like those of
    /// [`AgentExecutor::execute`]: the runner forwards them as
    /// `WorkProgress::Agent` (trace, `--steps`) and reads a stop from them.
    ///
    /// `Err(message)` means the reviewer could not be started at all (setup
    /// error), which the runner treats like a verification command that does
    /// not start: the run stops, and the next `work run` releases the item.
    /// A reviewer that started and then failed (model error, step limit)
    /// returns `Ok` with the sentinel answer of the agent loop; that answer
    /// carries no verdict and therefore rejects the attempt.
    ///
    /// The default refuses: an executor that cannot start a reviewer must not
    /// let an item pass without one.
    fn peer_review(
        &self,
        _req: &PeerReviewRequest,
        _on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        Err("this executor cannot run a peer review".to_string())
    }
}

/// `Err` of [`AgentExecutor::approve_verify_command`] when the run was stopped
/// while the approval was pending. Not a decision about the command, so the
/// runner interrupts the attempt instead of completing the item unchecked.
pub const APPROVAL_STOPPED: &str = "run stopped before the approval was answered";

/// The one line a peer reviewer must end its answer with to approve.
pub const PEER_VERDICT_APPROVED: &str = "VERDICT: APPROVED";
/// The one line a peer reviewer must end its answer with to reject.
pub const PEER_VERDICT_REJECTED: &str = "VERDICT: REJECTED";
const PEER_VERDICT_PREFIX: &str = "VERDICT:";

/// What the reviewer of a `VerificationPolicy::PeerReview` gets: one prompt
/// and the place to read from. Built by [`PeerReviewRequest::build`] from the
/// attempt that is under review.
pub struct PeerReviewRequest {
    pub prompt: String,
    /// The workspace of the reviewed attempt (its worktree under Git
    /// isolation), so the reviewer reads exactly the files the author left.
    pub workspace: String,
    /// Extra read-only roots, the same as the author's
    /// ([`AgentWorkPackage::read_roots`]).
    pub read_roots: Vec<String>,
    pub max_steps: u32,
}

impl PeerReviewRequest {
    /// The review brief for the attempt `attempt_id` of `pkg.item`: the item,
    /// its acceptance criteria word for word, the author's summary and the
    /// artifacts of this attempt. It holds no conversation of the author, so
    /// the reviewer judges the result and does not redo the work.
    ///
    /// `artifacts_dir` is the attempt's artifact directory as the author's
    /// `work_artifact` tool saw it (`WorkToolCtx::artifacts_dir`): relative
    /// to the workspace, or absolute under Git isolation, where the worktree
    /// does not contain it. The journal stores artifact paths relative to the
    /// project directory (`artifacts/W-1/A-1/…`); the brief names them below
    /// `artifacts_dir` so that `read_file` finds them from the workspace.
    ///
    /// `diff` is the change of the item branch under Git isolation, already
    /// formatted and capped by the runner; `None` without Git isolation,
    /// where the attempt has no branch of its own to compare.
    pub fn build(
        state: &WorkState,
        pkg: &AgentWorkPackage,
        attempt_id: &str,
        author_summary: &str,
        artifacts_dir: &std::path::Path,
        diff: Option<&str>,
    ) -> Self {
        let item = &pkg.item;
        let mut prompt = String::new();
        writeln!(
            prompt,
            "You are the peer reviewer of attempt '{attempt_id}' of work item '{}' ({}).\n",
            item.id, item.title
        )
        .unwrap();
        prompt.push_str(
            "You do not see the author's conversation, only this brief and the files in the \
             workspace. You cannot change anything: write tools and the shell are blocked. \
             Judge whether the result meets the acceptance criteria; do not redo the work.\n\n",
        );
        prompt.push_str("## Work item\n\n");
        prompt.push_str(item.description.trim());
        prompt.push_str("\n\n## Acceptance criteria\n\n");
        if item.acceptance_criteria.is_empty() {
            prompt.push_str("None defined. Judge the result on its technical merits.\n\n");
        } else {
            for crit in &item.acceptance_criteria {
                writeln!(prompt, "- {crit}").unwrap();
            }
            prompt.push('\n');
        }
        prompt.push_str("## Author's summary\n\n");
        prompt.push_str(author_summary.trim());
        prompt.push_str("\n\n## Artifacts of this attempt\n\n");
        let mut artifacts: Vec<_> = state
            .artifacts
            .values()
            .filter(|a| a.attempt_id == attempt_id)
            .filter(|a| a.kind != crate::model::ArtifactKind::GitCommit)
            .collect();
        artifacts.sort_by_key(|a| id_order(&a.id));
        if artifacts.is_empty() {
            prompt.push_str("None recorded. Inspect the workspace instead.\n\n");
        } else {
            prompt.push_str("Read these files with 'read_file'; do not guess their content.\n\n");
            for artifact in artifacts {
                let path = artifact_path_below(artifacts_dir, &artifact.rel_path);
                writeln!(prompt, "- `{path}`: {}", artifact.summary).unwrap();
            }
            prompt.push('\n');
        }
        if let Some(diff) = diff {
            prompt.push_str(
                "## Changes of this attempt\n\nYour workspace holds these changes; the diff \
                 shows which lines the item changed.\n\n",
            );
            prompt.push_str(diff);
            prompt.push('\n');
        }
        write!(
            prompt,
            "## Your answer\n\n\
             Explain your assessment criterion by criterion. Then end your answer with exactly \
             one of these two lines, nothing after it:\n\n\
             {PEER_VERDICT_APPROVED}\n{PEER_VERDICT_REJECTED}\n\n\
             For a rejection, say above that line what is missing: the author gets it as \
             feedback for the next attempt. An answer with any other last line, or with more \
             than one verdict line, counts as a rejection.\n"
        )
        .unwrap();
        let mut read_roots = pkg.read_roots.clone();
        if artifacts_dir.is_absolute() {
            let root = artifacts_dir.to_string_lossy().to_string();
            if !read_roots.contains(&root) {
                read_roots.push(root);
            }
        }
        PeerReviewRequest {
            prompt,
            workspace: pkg.workspace.clone(),
            read_roots,
            max_steps: pkg.max_steps,
        }
    }
}

/// Where a journal artifact path (`artifacts/W-1/A-1/x.md`, relative to the
/// project directory) lies below `artifacts_dir`, with `/` as separator.
pub(crate) fn artifact_path_below(artifacts_dir: &std::path::Path, rel_path: &str) -> String {
    let below = rel_path.strip_prefix("artifacts/").unwrap_or(rel_path);
    artifacts_dir
        .join(below)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Verdict of a peer reviewer, read strictly from its final answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerVerdict {
    /// `reason` is the text above the verdict line, `None` when empty.
    Approved {
        reason: Option<String>,
    },
    Rejected {
        reason: String,
    },
}

/// Reads the verdict from a peer reviewer's answer. Strict on purpose: the
/// last non-empty line must be exactly [`PEER_VERDICT_APPROVED`] or
/// [`PEER_VERDICT_REJECTED`] (surrounding whitespace aside), and no other
/// line may start with `VERDICT:`. Everything else, including the failure
/// sentinels of the agent loop, is a rejection: an unclear answer must not
/// let an unreviewed result through.
pub fn parse_peer_verdict(answer: &str) -> PeerVerdict {
    let lines: Vec<&str> = answer.lines().map(str::trim).collect();
    let last = lines.iter().rposition(|l| !l.is_empty());
    let verdict_lines = lines
        .iter()
        .filter(|l| l.starts_with(PEER_VERDICT_PREFIX))
        .count();
    // The reason lands in the journal and in the next attempt's work package;
    // a whole review essay would crowd out everything else there.
    let reason_above = |idx: usize| agentkit::truncate(lines[..idx].join("\n").trim(), 2000);
    match last {
        Some(idx) if verdict_lines == 1 && lines[idx] == PEER_VERDICT_APPROVED => {
            let reason = reason_above(idx);
            PeerVerdict::Approved {
                reason: (!reason.is_empty()).then_some(reason),
            }
        }
        Some(idx) if verdict_lines == 1 && lines[idx] == PEER_VERDICT_REJECTED => {
            let reason = reason_above(idx);
            PeerVerdict::Rejected {
                reason: if reason.is_empty() {
                    "The peer reviewer rejected the result without a reason.".to_string()
                } else {
                    reason
                },
            }
        }
        _ => PeerVerdict::Rejected {
            reason: format!(
                "The peer review gave no valid verdict (expected '{PEER_VERDICT_APPROVED}' or \
                 '{PEER_VERDICT_REJECTED}' as the only verdict line, at the end). Its answer \
                 began: {}",
                agentkit::truncate(answer.trim(), 300)
            ),
        },
    }
}

/// Führt einen Versuch über einen echten, frisch gebauten agentkit-Agenten aus.
pub struct CodingAgentExecutor {
    pub llm: Arc<dyn Llm>,
    pub approve: ApproveFn,
    pub extra_tools: Option<ExtraTools>,
    pub cancel: Cancel,
    pub dry_run: bool,
    pub shell_timeout: u64,
    /// Projekt-Instruktionen (`AGENTS.md`) laden? Siehe
    /// [`agentkit::CodingAgentConfig::project_instructions`] — für einen
    /// Work-Agenten heißt das praktisch: gelten die Leitplanken des Projekts?
    pub project_instructions: bool,
    /// Zusätzlicher System-Prompt des Aufrufers (z. B. `agentkit_app`-spezifisch).
    pub system_extra: Option<String>,
    /// Naht, über die der Aufrufer einem FRISCH gebauten Item-Agenten noch
    /// etwas mitgeben kann (siehe [`AgentSetup`]).
    pub agent_setup: Option<AgentSetup>,
    /// Schreibgeschützte Pfadmuster (`--protect-paths`) für JEDEN Item-Agenten.
    ///
    /// Muss ein eigenes Feld sein und kann nicht über [`AgentSetup`] laufen:
    /// Die Sperre sitzt in den `CodingTools`, und die sind zum Zeitpunkt des
    /// Setup-Aufrufs längst in die Registry des Agenten kopiert. Eine Regel,
    /// die für den Einzelagenten gilt und für den Work-Pfad nicht, wäre keine.
    pub protect_paths: Vec<String>,
    /// Wie `protect_paths`, aber für NUR-LESBARE Sandbox-Wurzeln
    /// (`--allow-read`, siehe [`agentkit::CodingTools::with_read_roots`]).
    /// Vom Frontend derzeit nicht gesetzt (keine `agentkit work`-CLI-Option
    /// dafür) — existiert nur, damit die Kette zu `CodingAgentConfig` durchreicht.
    pub allow_read: Vec<String>,
    /// Wie ein Item-Agent seinen Versuch ausführt (`work run --strategy`) —
    /// [`RunStrategy::Direct`] (Default) ist exakt das bisherige Verhalten,
    /// `plan_execute` legt den Phasen-Treiber aus `agentkit::strategy` um
    /// jeden Versuch. Ausnahme: [`WorkItemKind::Planning`]-Items laufen immer
    /// direkt — ihr Auftrag IST das Zerlegen (`work_add_item`), ein
    /// Plan-Execute-Treiber darum plante nur das Planen.
    pub strategy: RunStrategy,
}

/// Wird unmittelbar nach `build_coding_agent` gerufen, mit Agent,
/// MCP-Basis-Registry und einem Schlüssel, der DIESEN Versuch eindeutig
/// benennt (`<item>-<versuch>`).
///
/// Der Schlüssel ist der Punkt. Heutiger Nutzer ist das Kontext-Management
/// (`agentkit work --ctx DIR`), und das legt seinen Zustand je Verzeichnis ab:
/// gäbe man allen Versuchen dasselbe, würde Versuch N+1 den Kontext von N
/// fortsetzen — genau das, was diese Runtime bewusst NICHT tut (ein neuer
/// Agent pro Versuch, leerer Kontext, Weitergabe ausschließlich über das
/// Arbeitspaket). Mit dem Schlüssel baut der Aufrufer ein eigenes
/// Unterverzeichnis je Versuch.
///
/// Dieses Crate kennt ctxman nicht und soll es nicht kennen — deshalb eine
/// Closure statt einer Abhängigkeit, dieselbe Machart wie `build_executor`.
pub type AgentSetup = Arc<dyn Fn(&mut Agent, &mut ToolRegistry, &str, Arc<dyn Llm>) + Send + Sync>;

impl AgentExecutor for CodingAgentExecutor {
    fn execute(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        self.execute_with_events(
            pkg,
            ctx,
            store,
            AttemptEvents {
                progress: on_event,
                trace: None,
            },
        )
    }

    fn execute_with_events(
        &self,
        pkg: &AgentWorkPackage,
        ctx: WorkToolCtx,
        store: Arc<WorkStore>,
        mut events: AttemptEvents<'_>,
    ) -> Result<String, String> {
        // System-Prompt: Work-Tool-Hinweise, dann (falls bekannt) der
        // Rollen-Prompt aus `item.required_role`, dann der Zusatz des
        // Aufrufers. Eine unbekannte Rolle ist kein Fehler — das Modell hat
        // den Namen erzeugt (`work_add_item` nimmt keine Rollen-Validierung
        // vor), also wird sie stillschweigend ignoriert statt den Versuch
        // platzen zu lassen.
        let mut system = String::from(crate::tools::WORK_SYSTEM);
        if let Some(role_name) = &pkg.item.required_role {
            if let Some(role) = builtin_roles().into_iter().find(|r| &r.name == role_name) {
                system.push_str("\n\n");
                system.push_str(&role.system);
            }
        }

        // extra_tools registriert ERST die Work-Tools (der Agent muss sein
        // Item bearbeiten können), DANN die vom Aufrufer durchgereichten
        // Tools (z. B. `swarm`/Graph aus agentkit_app) — so bekommt der
        // Work-Agent beides, ohne dass dieses Crate `agentkit_app` kennt.
        // Counted before `store` and `ctx` move into the tool closure.
        let attempt_key_base = self.agent_setup.as_ref().map(|_| {
            store
                .snapshot()
                .attempts
                .values()
                .filter(|a| a.work_item_id == pkg.item.id && a.id != ctx.attempt_id)
                .count()
        });
        let caller_extra = self.extra_tools.clone();
        let extra_tools: ExtraTools = Arc::new(move |reg, ectx: &ExtraToolCtx| {
            register_work_tools(reg, store.clone(), ctx.clone());
            if let Some(extra) = &caller_extra {
                extra(reg, ectx);
            }
        });

        let allow_read: Vec<String> = self
            .allow_read
            .iter()
            .chain(&pkg.read_roots)
            .cloned()
            .collect();
        let cfg = CodingAgentConfig {
            workspace: &pkg.workspace,
            strategy: Strategy::React,
            max_steps: pkg.max_steps as usize,
            // Offene Frage, kein bewusster Ausschluss: ob ein Work-Item-Versuch
            // von Skills profitieren würde, ist im MVP nicht geklärt — Folge-Issue.
            skills: None,
            // `--agents DIR` ist eine CLI-/Frontend-Option; dieses Crate kennt
            // kein Verzeichnis-Flag und damit keinen Wert, den es hier setzen könnte.
            agents: None,
            agents_only: false,
            protect_paths: &self.protect_paths,
            allow_read: &allow_read,
            memory: None,
            subagents: true,
            system: Some(&system),
            // Werkzeug-Erklärungen des Aufrufers (Schwarm, Graph) — sie hängen
            // an den TOOLS und überleben deshalb eine eigene Arbeitsanweisung.
            tool_system: self.system_extra.as_deref(),
            verify: false,
            shell_timeout: self.shell_timeout,
            dry_run: self.dry_run,
            // `agentkit work …` hat keine `--ctx`-Option: ohne Kontext-Management
            // gibt es auch für die Helfer eines Versuchs kein Budget zu setzen.
            // Kommt ctxman für Work-Läufe dazu, wird dieser Wert durchgereicht.
            helper_ctx_budget: None,
            extra_tools: Some(extra_tools),
            // Die Arbeitsanweisung oben ersetzt die eingebaute, der Prosateil der
            // Projekt-Instruktionen erreicht einen Work-Agenten also ohnehin nie.
            // Die LEITPLANKEN erreichen ihn sehr wohl — deshalb wird das Flag
            // durchgereicht und nicht hart auf `true` gesetzt.
            project_instructions: self.project_instructions,
        };

        // Ein neuer Agent PRO Versuch — bewusst ein leerer Kontext, nicht der
        // fortgeführte Verlauf eines vorherigen Versuchs: das IST der Sinn
        // dieser Runtime (§12/§18). Ein gescheiterter Versuch soll seinen
        // Kontext nicht in den nächsten mitschleppen; was weitergegeben wird,
        // steht explizit im Arbeitspaket (Artefakte, Fehlerursachen), nicht im
        // Gesprächsverlauf.
        let (mut agent, _plan, _skills, _roles, mut mcp_base, _coding) = build_coding_agent(
            self.llm.clone(),
            &cfg,
            self.approve.clone(),
            Arc::new(McpHub::empty()),
        );
        // A work item's task is no prompt of a user: `user_prompt` and `stop`
        // stay with the session that started the run. The tool hooks stay.
        agent.hooks = None;
        if let Some(setup) = &self.agent_setup {
            // One key per attempt: the number of this item's EARLIER attempts
            // plus one. Not `previous_failures`: an attempt whose synchronous
            // check was interrupted (crash, Ctrl-C during a peer review) ends
            // `Succeeded` without failure or verdict and is released, so the
            // next attempt would reuse its key and reload the author's old
            // conversation instead of starting fresh.
            let earlier = attempt_key_base.unwrap_or_default();
            let schluessel = format!("{}-{}", pkg.item.id, earlier + 1);
            // Das LLM reicht der Executor mit: `Agent::llm` ist privat, und der
            // Aufrufer soll es nicht ein zweites Mal bauen müssen.
            setup(&mut agent, &mut mcp_base, &schluessel, self.llm.clone());
        }

        let cancel = self.cancel.clone();
        let task = pkg.render();
        let strategy = if pkg.item.kind == WorkItemKind::Planning {
            // Siehe Feld-Doku `strategy`: Zerlegen wird nicht noch einmal beplant.
            RunStrategy::default()
        } else {
            self.strategy
        };
        // Every strategy runs on an `EventBus`, also the direct one: only a
        // bus run puts the bus into the shared `RunHandle`, and only from
        // there does the `task` tool forward the events of its helpers. With
        // `run_cb` (no bus) a helper's steps, tool calls and `token_usage`
        // never reached the runner, so they escaped the budgets.
        //
        // Bridge: the driver runs in a scoped thread and takes the bus with
        // it. When it ends, all senders are gone, the receiver runs dry and
        // the drain below ends. The callback itself stays on this thread (it
        // is `&mut dyn FnMut` without `Send`).
        //
        // The guard is required, not tidy-up: the shared `RunHandle` keeps
        // the last active bus after a run (`drive` overwrites it only at the
        // next run), and clones of the handle live on in every registry copy
        // of this agent. Without `release()` one sender stays alive and the
        // drain below never ends. A drop guard INSIDE the thread, so a panic
        // in the driver releases it too.
        struct ReleaseOnDrop(RunHandle);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                self.0.release();
            }
        }
        let guard = ReleaseOnDrop(agent.run_handle());
        let bus = events.bus();
        let rx = bus.subscribe();
        let response = std::thread::scope(|s| {
            let handle = s.spawn(move || {
                let _guard = guard;
                match strategy {
                    // `Planning` implements nothing and makes no sense as an
                    // item strategy. `work run` rejects it; a library caller
                    // gets the direct run instead of an attempt that never
                    // finishes. `run_on_bus` and not `run_with_strategy`:
                    // the direct run takes the task as it is, as before.
                    RunStrategy::Direct(_) | RunStrategy::Planning(_) => {
                        agent.run_on_bus(&task, &bus, -1, Some(&cancel), "")
                    }
                    RunStrategy::PlanExecute(_) => {
                        run_with_strategy(&mut agent, &task, &bus, -1, Some(&cancel), &strategy)
                    }
                }
            });
            for ev in rx {
                events.publish(&ev);
            }
            handle
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p))
        });
        Ok(response)
    }

    /// A fresh agent with the system prompt of the built-in `reviewer` role.
    /// It runs as under `--dry-run`, which replaces every writing tool and
    /// the shell with a no-op: the prompt asks for a read-only review, this
    /// makes sure of it. It gets neither the work tools nor the caller's
    /// extra tools, so it cannot touch the journal or start a swarm.
    fn peer_review(
        &self,
        req: &PeerReviewRequest,
        on_event: &mut dyn FnMut(&AgentEvent),
    ) -> Result<String, String> {
        let system = builtin_roles()
            .into_iter()
            .find(|r| r.name == "reviewer")
            .map(|r| r.system)
            .unwrap_or_default();
        let allow_read: Vec<String> = self
            .allow_read
            .iter()
            .chain(&req.read_roots)
            .cloned()
            .collect();
        let cfg = CodingAgentConfig {
            workspace: &req.workspace,
            strategy: Strategy::React,
            max_steps: req.max_steps as usize,
            skills: None,
            agents: None,
            agents_only: false,
            protect_paths: &self.protect_paths,
            allow_read: &allow_read,
            memory: None,
            subagents: false,
            system: Some(&system),
            tool_system: None,
            verify: false,
            shell_timeout: self.shell_timeout,
            dry_run: true,
            helper_ctx_budget: None,
            extra_tools: None,
            project_instructions: self.project_instructions,
        };
        let (mut agent, ..) = build_coding_agent(
            self.llm.clone(),
            &cfg,
            self.approve.clone(),
            Arc::new(McpHub::empty()),
        );
        Ok(agent.run_cb(&req.prompt, Some(&self.cancel), |ev| on_event(&ev)))
    }

    /// Dieselben zwei Schranken wie für `run_shell` des Agenten: `--dry-run`
    /// führt nichts aus, sonst entscheidet die Freigabe (Allowlist, `-y`,
    /// Rückfrage) — sie bekommt das Kommando unverändert, damit eine
    /// vorhandene Allowlist darauf passt.
    fn approve_verify_command(&self, command: &str) -> Result<(), String> {
        if self.dry_run {
            return Err("--dry-run".to_string());
        }
        if (self.approve)(command) {
            Ok(())
        } else if self.cancel.load(Ordering::SeqCst) {
            Err(APPROVAL_STOPPED.to_string())
        } else {
            Err("Freigabe abgelehnt".to_string())
        }
    }
}
