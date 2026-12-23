//! Abschluss des Schwarms — Policy, Ergebnis und der CompletionActor.
//!
//! Der CompletionActor interpretiert keine Inhalte, er verwaltet nur formale
//! Zustände (Proposals und Votes) und wertet eine deterministische Termination
//! Policy aus. Das ist keine Orchestrierung. Er ist bewusst ein einfacher
//! Thread mit `Receiver<SwarmMessage>` und kein `Agent` — es gibt kein LLM zu
//! befragen, und ein eigener `AgentCommand`-Wrapper wäre reine Symmetrie ohne
//! zweiten Nutzer.

use crate::board::BoardEntry;
use crate::events::{SwarmEvent, SwarmEventBus};
use crate::message::{AgentId, DeliveryResult, MessageKind, SwarmMessage};
use agentkit::{AgentEvent, EventBus, EventData};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Wann gilt der Schwarm als fertig?
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionPolicy {
    /// Ein Proposal ist angenommen, sobald `required_approvals` zustimmende
    /// Votes eingegangen sind (der Vorschlagende zählt nicht automatisch mit).
    Consensus { required_approvals: usize },
    /// One member decides: the result it submits ends the swarm, without a vote.
    Decider { agent: AgentId },
    /// Every member works on a part of its own: the final answer of its turn
    /// is that part, and the swarm ends once all parts are in. The caller
    /// combines them. Members must not be connected, because a message after
    /// its turn would find a member whose part is already taken.
    Collect,
}

/// Warum der Schwarm beendet wurde.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionReason {
    /// Konsens erreicht: das angenommene Proposal samt Zustimmungszahl.
    Consensus {
        proposal: SwarmMessage,
        approvals: usize,
    },
    /// The deciding member submitted the result ([`CompletionPolicy::Decider`]).
    Decided {
        result: SwarmMessage,
    },
    /// The parts of all members, sorted by member ID
    /// ([`CompletionPolicy::Collect`]). The part of a failed turn is one of
    /// agentkit's failure sentinels.
    Collected {
        parts: Vec<SwarmMessage>,
    },
    MessageLimitReached,
    MaxRuntimeReached,
    /// The input plus output tokens of all members, their helpers included,
    /// reached [`SwarmBuilder::max_tokens`](crate::SwarmBuilder::max_tokens).
    /// `used` may exceed `limit`: calls already in flight still report.
    TokenLimitReached {
        used: u64,
        limit: u64,
    },
    /// The model calls of all members, their helpers included, reached
    /// [`SwarmBuilder::max_model_calls`](crate::SwarmBuilder::max_model_calls).
    ModelCallLimitReached {
        used: u64,
        limit: u64,
    },
    /// Der Schwarm hat eine Weile nichts mehr getan: nichts in Arbeit, keine
    /// Events. Das ist der HÄNGE-SCHUTZ an Stelle einer Gesamtlaufzeit.
    ///
    /// Verstummen die Mitglieder, ohne vorzuschlagen, greift sonst kein
    /// Abschluss — kein Konsens, kein erschöpftes Budget — und `join()` wartet
    /// ewig. Bewusst LEERLAUF und nicht Gesamtzeit: ein Schwarm, der stundenlang
    /// produktiv arbeitet, soll weiterlaufen dürfen; abgebrochen wird nur, wer
    /// nichts mehr tut.
    Idle,
    /// Ein Actor-Thread ist gestorben (Panic) — MVP-Policy: der ganze Schwarm
    /// wird kontrolliert gestoppt.
    ActorFailure {
        agent: AgentId,
        error: String,
    },
    /// Extern über [`crate::SwarmHandle::stop`] beendet.
    Stopped,
}

/// Unzustellbare oder verworfene Nachricht (abgelehnte Sends, Mailbox-Drain
/// beim Shutdown, Votes auf unbekannte Proposals).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DeadLetter {
    pub message: SwarmMessage,
    pub reason: DeliveryResult,
}

/// Ein eingereichter Abschluss-Vorschlag und wie über ihn abgestimmt wurde.
///
/// Ohne diese Aufstellung ist ein Lauf nicht nachvollziehbar: in einem echten
/// Lauf reichten ZWEI Mitglieder konkurrierende Vorschläge ein, ein drittes
/// arbeitete am meisten und stimmte nie ab — im Ergebnis stand davon nichts,
/// nur der Text des Gewinners.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ProposalOutcome {
    pub id: String,
    pub from: AgentId,
    /// The proposed or submitted text. Without an agreement this is all that
    /// is left of the members' work.
    pub content: String,
    /// Wer zugestimmt hat (ohne den Vorschlagenden — der zählt nie mit).
    pub approvals: Vec<AgentId>,
    /// Hat dieser Vorschlag den Schwarm beendet?
    pub accepted: bool,
}

/// Endergebnis eines Schwarm-Laufs.
///
/// `Serialize`, damit der Lauf am Ende als `swarm_result`-Datensatz in den
/// Trace geht. `dynamic::render_result` bleibt daneben bestehen: das ist der
/// deutsche Text FÜRS MODELL, dies die vollständige Struktur für den Betrachter.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SwarmResult {
    pub reason: CompletionReason,
    /// Verbrauchte Nachrichten-Zustellungen (gegen `max_messages` gezählt).
    pub messages_sent: usize,
    pub dead_letters: Vec<DeadLetter>,
    /// Verarbeitete Turns je Agent.
    pub turns: HashMap<AgentId, usize>,
    /// ALLE eingereichten Vorschläge samt Zustimmungen — auch die abgelehnten
    /// und die, über die nie abgestimmt wurde.
    pub proposals: Vec<ProposalOutcome>,
    /// Members whose last turn failed or that never had one, the deciding
    /// member aside. Under a rule without a vote their work is missing.
    pub without_result: Vec<AgentId>,
    /// The rule the swarm ran under.
    pub policy: CompletionPolicy,
    /// The board at the end; empty without one.
    pub board: Vec<BoardEntry>,
    /// Wie viele Zustimmungen ein Vorschlag brauchte (die Completion Policy).
    pub required_approvals: usize,
}

/// Shared delivery budget. A refund and a late rejection must agree on
/// whether a slot is available, so the count and flag share one lock.
pub(crate) struct MessageBudget {
    max: usize,
    state: Mutex<BudgetState>,
}

#[derive(Default)]
struct BudgetState {
    used: usize,
    exhausted: bool,
}

impl MessageBudget {
    pub fn new(max: usize) -> Self {
        MessageBudget {
            max,
            state: Mutex::new(BudgetState::default()),
        }
    }

    /// Reserve a slot before delivery. A rejected attempt costs nothing.
    pub fn try_consume(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.used >= self.max {
            return false;
        }
        state.used += 1;
        true
    }

    /// Return a reservation when delivery fails, e.g. on a full mailbox.
    pub fn refund(&self) {
        let mut state = self.state.lock().unwrap();
        state.used -= 1;
        state.exhausted = false;
    }

    pub fn mark_exhausted(&self) {
        // Another sender may have refunded a slot since try_consume failed.
        let mut state = self.state.lock().unwrap();
        state.exhausted = state.used >= self.max;
    }

    /// A rejected send stops the swarm only after pending work drains.
    /// Proposals and votes are free and can still complete the swarm.
    pub fn exhausted(&self) -> bool {
        self.state.lock().unwrap().exhausted
    }

    pub fn used(&self) -> usize {
        self.state.lock().unwrap().used
    }
}

impl CompletionReason {
    /// The swarm ended with a result, as its completion policy intends.
    pub(crate) fn is_success(&self) -> bool {
        matches!(
            self,
            CompletionReason::Consensus { .. }
                | CompletionReason::Decided { .. }
                | CompletionReason::Collected { .. }
        )
    }

    /// A token or model-call limit, as opposed to every other reason.
    pub(crate) fn is_usage_limit(&self) -> bool {
        matches!(
            self,
            CompletionReason::TokenLimitReached { .. }
                | CompletionReason::ModelCallLimitReached { .. }
        )
    }
}

/// Optional limits on the model usage of the whole swarm, counted from the
/// `token_usage`, `step` and `model_call` events on the swarm's agent bus.
///
/// Counted on the bus and not per member, because a member's helpers (the
/// `task` tool) publish their events there too and cost the same. The other
/// side: a bus shared with agents outside the swarm counts their calls as
/// well, which stops the swarm early rather than late.
///
/// Unlike [`MessageBudget`] this is a hard stop: once a limit is reached the
/// monitor ends the swarm and cancels running turns, because letting them
/// finish would spend exactly what the limit is there to cap.
pub(crate) struct UsageBudget {
    events: Receiver<AgentEvent>,
    max_tokens: Option<u64>,
    max_model_calls: Option<u64>,
    tokens: u64,
    /// Model calls per event `source`: every agent on the bus (member or
    /// helper) runs under a source of its own.
    calls: HashMap<String, SourceCalls>,
}

/// The model calls of one event source.
#[derive(Default)]
struct SourceCalls {
    count: agentkit::ModelCallCount,
    /// The last step's model call may still be running: no event that
    /// follows its response has arrived yet.
    open: bool,
}

impl SourceCalls {
    /// Calls that have started.
    fn started(&self) -> u64 {
        self.count.calls(0)
    }

    /// Calls known to be finished. Without usage reports a step's call is
    /// finished once the response produced a tool call, a final answer, an
    /// error or the end of the run.
    fn finished(&self) -> u64 {
        self.count.calls(u64::from(self.open))
    }
}

impl UsageBudget {
    /// Subscribes to `bus`; called before any member starts, so no call is
    /// missed. `None` without a limit: an unread subscription would only
    /// collect every event of the run. On a bus that outlives the swarm, the
    /// first event after it removes the subscription.
    pub fn new(
        bus: &EventBus,
        max_tokens: Option<u64>,
        max_model_calls: Option<u64>,
    ) -> Option<Self> {
        if max_tokens.is_none() && max_model_calls.is_none() {
            return None;
        }
        Some(UsageBudget {
            events: bus.subscribe(),
            max_tokens,
            max_model_calls,
            tokens: 0,
            calls: HashMap::new(),
        })
    }

    /// `true` if a limit is 0: reached before any call.
    pub fn zero(&self) -> bool {
        self.max_tokens == Some(0) || self.max_model_calls == Some(0)
    }

    /// Counts the events published so far and returns the first limit
    /// reached. Reached means `used >= limit`, the rule of agentkit-work's
    /// budgets, so a limit of 0 is reached without any call.
    pub fn check(&mut self) -> Option<CompletionReason> {
        for event in self.events.try_iter() {
            let source = self.calls.entry(event.source.clone()).or_default();
            source.count.observe(&event);
            match (event.etype, &event.data) {
                (agentkit::TOKEN_USAGE, EventData::TokenUsage(usage)) => {
                    self.tokens = self
                        .tokens
                        .saturating_add(usage.input_tokens)
                        .saturating_add(usage.output_tokens);
                }
                (agentkit::STEP, _) => source.open = true,
                (
                    agentkit::TOOL_CALL
                    | agentkit::FINAL
                    | agentkit::ERROR
                    | agentkit::CANCELLED
                    | agentkit::DONE,
                    _,
                ) => source.open = false,
                _ => {}
            }
        }
        if let Some(limit) = self.max_tokens.filter(|&limit| self.tokens >= limit) {
            return Some(CompletionReason::TokenLimitReached {
                used: self.tokens,
                limit,
            });
        }
        // Reached once the finished calls make the limit, or once more calls
        // have started than it allows (several members at once). Counted per
        // source, so members with and without usage reports add up.
        let limit = self.max_model_calls?;
        let started: u64 = self.calls.values().map(SourceCalls::started).sum();
        let finished: u64 = self.calls.values().map(SourceCalls::finished).sum();
        (finished >= limit || started > limit).then_some(CompletionReason::ModelCallLimitReached {
            used: started,
            limit,
        })
    }
}

/// Der CompletionActor-Loop: sammelt Proposals und Votes, publiziert bei
/// erreichtem Quorum `SwarmCompleted` und beendet sich. `recv_timeout` statt
/// `recv`, damit das Stop-Flag auch ohne weitere Nachrichten greift.
/// Was der CompletionActor von der Laufzeit braucht — als Struct, weil clippy
/// bei sieben Parametern die Grenze zieht (dasselbe Muster wie
/// `SwarmToolConfig`/`TaskToolConfig`).
pub(crate) struct CompletionSetup {
    pub policy: CompletionPolicy,
    pub stop: Arc<AtomicBool>,
    pub swarm_bus: SwarmEventBus,
    pub dead_letters: Arc<Mutex<Vec<DeadLetter>>>,
    pub protokoll: Arc<Mutex<Vec<ProposalOutcome>>>,
    /// Abstimmungsfrist nach Erreichen des Quorums.
    pub vote_window: Duration,
    /// Mitgliederzahl — Grundlage für „alle außer dem Vorschlagenden haben
    /// geantwortet", das die Frist vorzeitig beendet.
    pub member_count: usize,
}

impl CompletionPolicy {
    pub(crate) fn is_vote(&self) -> bool {
        matches!(self, CompletionPolicy::Consensus { .. })
    }

    /// The quorum; 0 where nobody votes.
    pub(crate) fn required_approvals(&self) -> usize {
        match self {
            CompletionPolicy::Consensus { required_approvals } => *required_approvals,
            CompletionPolicy::Decider { .. } | CompletionPolicy::Collect => 0,
        }
    }
}

fn log_proposal(log: &Mutex<Vec<ProposalOutcome>>, msg: &SwarmMessage, accepted: bool) {
    log.lock().unwrap().push(ProposalOutcome {
        id: msg.id.clone(),
        from: msg.from.clone(),
        content: msg.content.clone(),
        approvals: Vec::new(),
        accepted,
    });
}

/// Laufende Nummer einer Nachricht-ID (`msg-17` -> 17) — die schwarmweite
/// Reihenfolge, in der Nachrichten entstanden sind.
fn message_seq(id: &str) -> u64 {
    id.rsplit('-')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX)
}

/// The loop of the completion actor.
///
/// `cutoff` is set when the swarm ends before the vote window does (a usage,
/// message or idle limit). It holds the sequence number of the last message
/// that existed at that moment: the loop still takes those messages from its
/// mailbox, ignores every later one (a withdrawal as well as an approval),
/// completes the swarm if a proposal has its quorum, and ends either way.
pub(crate) fn completion_loop_until(
    rx: Receiver<SwarmMessage>,
    setup: CompletionSetup,
    cutoff: &OnceLock<u64>,
) {
    let CompletionSetup {
        policy,
        stop,
        swarm_bus,
        dead_letters,
        protokoll,
        vote_window,
        member_count,
    } = setup;
    let required_approvals = policy.required_approvals();
    // Proposal-ID -> (Proposal, Anzahl Zustimmungen). Doppelte Votes desselben
    // Agenten pro Proposal zählen nicht doppelt.
    let mut proposals: HashMap<String, (SwarmMessage, Vec<AgentId>)> = HashMap::new();
    // The parts of a collecting swarm.
    let mut parts: Vec<SwarmMessage> = Vec::new();
    // Läuft, sobald ein Vorschlag das Quorum erreicht hat.
    let mut frist: Option<Instant> = None;
    // Wer überhaupt schon abgestimmt hat (über alle Vorschläge hinweg).
    let mut waehler: HashSet<AgentId> = HashSet::new();

    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        // Empfangen und Entscheiden sind getrennt: die Frist muss auch dann
        // reifen, wenn KEINE Nachricht mehr kommt.
        let hurry = cutoff.get().is_some();
        let wait = Duration::from_millis(if hurry { 0 } else { 100 });
        let eingang = match rx.recv_timeout(wait) {
            Ok(msg) => Some(msg),
            // The members are stopped right after the cutoff. If they are all
            // gone already, the votes taken so far still have to be decided.
            Err(RecvTimeoutError::Disconnected) if cutoff.get().is_none() => return,
            Err(_) => None,
        };
        // Read again: the cutoff may have been set while waiting. The first
        // later message ends the round, so steady voting cannot prolong it.
        let late = |msg: &SwarmMessage| cutoff.get().is_some_and(|&c| message_seq(&msg.id) > c);
        let last_round = eingang.as_ref().map_or(hurry, late);
        // An expired vote window decides before anything that arrived after
        // its deadline: a late withdrawal must not undo a decision that was
        // already due. The late message is dropped like one after the decision.
        let window_expired = frist.is_some_and(|f| Instant::now() >= f);
        if let Some(msg) = eingang.filter(|_| !window_expired && !last_round) {
            match msg.kind {
                MessageKind::Proposal if !policy.is_vote() => {
                    let CompletionPolicy::Decider { agent } = &policy else {
                        // The member's part. Its first one counts: a second
                        // must not stand in for that of another member.
                        if parts.iter().any(|part| part.from == msg.from) {
                            continue;
                        }
                        log_proposal(&protokoll, &msg, false);
                        parts.push(msg);
                        if parts.len() < member_count {
                            continue;
                        }
                        for outcome in protokoll.lock().unwrap().iter_mut() {
                            outcome.accepted = true;
                        }
                        parts.sort_by(|a, b| a.from.cmp(&b.from));
                        swarm_bus.publish(SwarmEvent::SwarmCompleted {
                            reason: CompletionReason::Collected { parts },
                        });
                        return;
                    };
                    // Only the decider has the tool; this is the invariant.
                    if msg.from != *agent {
                        continue;
                    }
                    log_proposal(&protokoll, &msg, true);
                    swarm_bus.publish(SwarmEvent::SwarmCompleted {
                        reason: CompletionReason::Decided { result: msg },
                    });
                    return;
                }
                MessageKind::Proposal => {
                    // Quorum 0 ist ohne Votes erfüllt — das Proposal schließt den
                    // Schwarm sofort ab (sonst würde `join()` endlos warten).
                    if required_approvals == 0 {
                        log_proposal(&protokoll, &msg, true);
                        swarm_bus.publish(SwarmEvent::SwarmCompleted {
                            reason: CompletionReason::Consensus {
                                proposal: msg,
                                approvals: 0,
                            },
                        });
                        return;
                    }
                    log_proposal(&protokoll, &msg, false);
                    proposals.insert(msg.id.clone(), (msg, Vec::new()));
                }
                MessageKind::Vote => {
                    let Some(entry) = msg
                        .correlation_id
                        .as_ref()
                        .and_then(|pid| proposals.get_mut(pid))
                    else {
                        // Vote auf unbekanntes Proposal -> Dead Letter + Event.
                        swarm_bus.publish(SwarmEvent::MessageRejected {
                            message: msg.clone(),
                            result: DeliveryResult::NotAllowed,
                        });
                        dead_letters.lock().unwrap().push(DeadLetter {
                            message: msg,
                            reason: DeliveryResult::NotAllowed,
                        });
                        continue;
                    };
                    // Eine Stimme auf den EIGENEN Vorschlag zählt nicht — weder als
                    // Zustimmung noch als "hat geantwortet". Sonst öffnete der
                    // Vorschlagende das Quorum selbst (bei Quorum 1 ganz ohne
                    // fremde Prüfung). `swarm_vote` weist das schon mit einer
                    // erklärenden Meldung ab; hier steht die Invariante.
                    if entry.0.from == msg.from {
                        continue;
                    }
                    let approve = serde_json::from_str::<serde_json::Value>(&msg.content)
                        .ok()
                        .and_then(|v| v["zustimmung"].as_bool())
                        .unwrap_or(false);
                    // A member's latest vote on a proposal counts: a rejection
                    // after an approval withdraws it. Possible only until the
                    // decision; after `SwarmCompleted` this loop is gone.
                    let had_approved = entry.1.contains(&msg.from);
                    if approve != had_approved {
                        let mut protokoll = protokoll.lock().unwrap();
                        let outcome = protokoll
                            .iter_mut()
                            .find(|p| Some(&p.id) == msg.correlation_id.as_ref());
                        if approve {
                            entry.1.push(msg.from.clone());
                            if let Some(p) = outcome {
                                p.approvals.push(msg.from.clone());
                            }
                        } else {
                            entry.1.retain(|a| a != &msg.from);
                            if let Some(p) = outcome {
                                p.approvals.retain(|a| a != &msg.from);
                            }
                        }
                    }
                    waehler.insert(msg.from.clone());
                    // Quorum reached: do NOT complete at once, start the vote
                    // window instead (see `vote_window`). A withdrawal that
                    // leaves no proposal at quorum stops the window; the next
                    // approval to reach quorum starts a new one.
                    if proposals
                        .values()
                        .any(|(_, a)| a.len() >= required_approvals)
                    {
                        frist.get_or_insert_with(|| Instant::now() + vote_window);
                    } else {
                        frist = None;
                    }
                }
                // Andere Arten landen hier nicht (Tools senden nur Proposal/Vote
                // an den CompletionActor) — defensiv ignorieren.
                _ => {}
            }
        }

        // Decide once the window has expired, everyone but the proposer has
        // answered, or the caller cannot wait: nothing is left to wait for.
        // With rival proposals the voters include their authors, so counting
        // votes alone would close the window before a silent member's vote.
        let silent = member_count.saturating_sub(
            proposals
                .values()
                .map(|(p, _)| &p.from)
                .chain(&waehler)
                .collect::<HashSet<_>>()
                .len(),
        );
        let alle_da = waehler.len() + 1 >= member_count && silent == 0;
        if frist.is_some_and(|f| alle_da || last_round || Instant::now() >= f) {
            let Some((_, sieger)) = proposals
                .iter()
                // Der bestunterstützte Vorschlag gewinnt, nicht der schnellste.
                // Bei mehreren Rivalen ist das der Unterschied zwischen "wer
                // zuerst eine Stimme bekam" und "worauf sich der Schwarm einigt".
                // Bei Gleichstand der FRÜHER eingereichte (kleinere Nachrichten-
                // Sequenz) — die Iterationsreihenfolge einer `HashMap` ließe
                // denselben Lauf sonst mal so, mal so ausgehen.
                .max_by_key(|(_, (vorschlag, zustimmungen))| {
                    (
                        zustimmungen.len(),
                        std::cmp::Reverse(message_seq(&vorschlag.id)),
                    )
                })
            else {
                continue;
            };
            if let Some(p) = protokoll
                .lock()
                .unwrap()
                .iter_mut()
                .find(|p| p.id == sieger.0.id)
            {
                p.accepted = true;
            }
            swarm_bus.publish(SwarmEvent::SwarmCompleted {
                reason: CompletionReason::Consensus {
                    proposal: sieger.0.clone(),
                    approvals: sieger.1.len(),
                },
            });
            return;
        }
        if last_round {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Recipient;
    use std::sync::mpsc::sync_channel;

    /// The loop without a cutoff.
    fn completion_loop(rx: Receiver<SwarmMessage>, setup: CompletionSetup) {
        completion_loop_until(rx, setup, &OnceLock::new());
    }

    /// Runs the loop on proposal `msg-1` of `a` and `votes`, with quorum 2 of
    /// 4 members and the cutoff at `cutoff`. Returns the approvals it
    /// completed the swarm with.
    fn decide_at(votes: Vec<SwarmMessage>, cutoff: u64) -> Option<usize> {
        let (tx, rx) = sync_channel(16);
        tx.send(nachricht("msg-1", "a", MessageKind::Proposal, None))
            .unwrap();
        for vote in votes {
            tx.send(vote).unwrap();
        }
        let bus = SwarmEventBus::new();
        let events = bus.subscribe();
        let setup = CompletionSetup {
            policy: CompletionPolicy::Consensus {
                required_approvals: 2,
            },
            stop: Arc::new(AtomicBool::new(false)),
            swarm_bus: bus,
            dead_letters: Arc::default(),
            protokoll: Arc::default(),
            vote_window: Duration::from_secs(60),
            member_count: 4,
        };
        completion_loop_until(rx, setup, &OnceLock::from(cutoff));
        events.try_iter().find_map(|event| match event {
            SwarmEvent::SwarmCompleted {
                reason: CompletionReason::Consensus { approvals, .. },
            } => Some(approvals),
            SwarmEvent::SwarmCompleted { reason } => panic!("unexpected reason {reason:?}"),
            _ => None,
        })
    }

    /// At the cutoff the loop does not wait for the window or for more votes,
    /// but a proposal below its quorum still does not win.
    #[test]
    fn the_cutoff_completes_only_a_proposal_with_quorum() {
        let approve = |id, from| vote(id, from, "msg-1", true);
        assert_eq!(decide_at(vec![approve("msg-2", "b")], 9), None);
        let both = vec![approve("msg-2", "b"), approve("msg-3", "c")];
        assert_eq!(decide_at(both, 9), Some(2));
    }

    /// The members may be gone before the loop looks at the cutoff. Their votes
    /// are in, so the proposal still wins.
    #[test]
    fn the_cutoff_decides_after_the_members_are_gone() {
        let (tx, rx) = sync_channel(16);
        for message in [
            nachricht("msg-1", "a", MessageKind::Proposal, None),
            vote("msg-2", "b", "msg-1", true),
            vote("msg-3", "c", "msg-1", true),
        ] {
            tx.send(message).unwrap();
        }
        drop(tx);
        let bus = SwarmEventBus::new();
        let events = bus.subscribe();
        let setup = CompletionSetup {
            policy: CompletionPolicy::Consensus {
                required_approvals: 2,
            },
            stop: Arc::new(AtomicBool::new(false)),
            swarm_bus: bus,
            dead_letters: Arc::default(),
            protokoll: Arc::default(),
            vote_window: Duration::from_secs(60),
            member_count: 4,
        };
        completion_loop_until(rx, setup, &OnceLock::from(3));
        assert!(events.try_iter().any(|event| matches!(
            event,
            SwarmEvent::SwarmCompleted {
                reason: CompletionReason::Consensus { approvals: 2, .. }
            }
        )));
    }

    /// Votes after the cutoff change nothing, in either direction; one before
    /// it still counts.
    #[test]
    fn votes_after_the_cutoff_change_nothing() {
        let votes = |last| {
            vec![
                vote("msg-2", "b", "msg-1", true),
                vote("msg-3", "c", "msg-1", true),
                vote("msg-4", last, "msg-1", last == "d"),
            ]
        };
        assert_eq!(decide_at(votes("c"), 3), Some(2), "late withdrawal");
        assert_eq!(decide_at(votes("c"), 4), None, "withdrawal in time");
        assert_eq!(decide_at(votes("d"), 2), None, "late second approval");
    }

    fn nachricht(id: &str, from: &str, kind: MessageKind, bezug: Option<&str>) -> SwarmMessage {
        SwarmMessage {
            id: id.to_string(),
            swarm_id: "test".to_string(),
            from: from.to_string(),
            to: Recipient::Broadcast,
            kind,
            content: r#"{"zustimmung":true}"#.to_string(),
            reply_to: None,
            correlation_id: bezug.map(str::to_string),
            created_at: 0,
            hop_count: 0,
        }
    }

    /// Lässt den CompletionActor über `eingang` laufen und liefert den Grund,
    /// mit dem er abschließt — `None`, wenn er es binnen `warte` nicht tut.
    fn entscheide(
        eingang: Vec<SwarmMessage>,
        member_count: usize,
        warte: Duration,
    ) -> Option<CompletionReason> {
        let (tx, rx) = sync_channel(16);
        for msg in eingang {
            tx.send(msg).unwrap();
        }
        let bus = SwarmEventBus::new();
        let events = bus.subscribe();
        let stop = Arc::new(AtomicBool::new(false));
        let setup = CompletionSetup {
            policy: CompletionPolicy::Consensus {
                required_approvals: 1,
            },
            stop: stop.clone(),
            swarm_bus: bus,
            dead_letters: Arc::new(Mutex::new(Vec::new())),
            protokoll: Arc::new(Mutex::new(Vec::new())),
            vote_window: Duration::from_secs(60),
            member_count,
        };
        let thread = std::thread::spawn(move || completion_loop(rx, setup));
        let grund = match events.recv_timeout(warte) {
            Ok(SwarmEvent::SwarmCompleted { reason }) => Some(reason),
            _ => None,
        };
        stop.store(true, Ordering::SeqCst);
        thread.join().unwrap();
        grund
    }

    /// Bei Gleichstand gewinnt der früher eingereichte Vorschlag — vorher
    /// entschied die Iterationsreihenfolge einer `HashMap`. Mehrfach, weil der
    /// Hash-Seed je Map neu gewürfelt wird.
    #[test]
    fn gleichstand_gewinnt_der_fruehere_vorschlag() {
        for _ in 0..20 {
            let grund = entscheide(
                vec![
                    nachricht("msg-7", "a", MessageKind::Proposal, None),
                    nachricht("msg-3", "b", MessageKind::Proposal, None),
                    nachricht("msg-8", "c", MessageKind::Vote, Some("msg-7")),
                    nachricht("msg-9", "d", MessageKind::Vote, Some("msg-3")),
                ],
                // Zwei Stimmen + 1 = alle da: entschieden wird erst nach BEIDEN.
                3,
                Duration::from_secs(5),
            );
            match grund {
                Some(CompletionReason::Consensus { proposal, .. }) => {
                    assert_eq!(proposal.id, "msg-3")
                }
                other => panic!("Konsens erwartet, war {other:?}"),
            }
        }
    }

    /// Die Invariante hinter `swarm_vote`s Absage, unabhängig vom Tool: eine
    /// Stimme des Urhebers auf den eigenen Vorschlag zählt nicht.
    #[test]
    fn stimme_des_urhebers_zaehlt_nicht() {
        let grund = entscheide(
            vec![
                nachricht("msg-2", "a", MessageKind::Proposal, None),
                nachricht("msg-3", "a", MessageKind::Vote, Some("msg-2")),
            ],
            2,
            Duration::from_millis(400),
        );
        assert_eq!(grund, None);
    }

    /// Die Erschöpft-Flagge blieb nach einer Erstattung stehen: der Monitor
    /// meldete `MessageLimitReached`, obwohl wieder ein Platz frei war.
    #[test]
    fn erstattung_loescht_die_erschoepft_flagge() {
        let budget = MessageBudget::new(1);
        assert!(budget.try_consume());
        // Ein zweiter Sender prallt am Limit ab ...
        assert!(!budget.try_consume());
        budget.mark_exhausted();
        assert!(budget.exhausted());
        // ... dann scheitert die erste Zustellung (postfach_voll) und erstattet.
        budget.refund();
        assert!(!budget.exhausted(), "es ist wieder Budget frei");
        assert!(budget.try_consume());
    }

    fn vote(id: &str, from: &str, proposal: &str, approve: bool) -> SwarmMessage {
        let mut msg = nachricht(id, from, MessageKind::Vote, Some(proposal));
        msg.content = format!(r#"{{"zustimmung":{approve}}}"#);
        msg
    }

    /// Runs the completion loop with quorum 1 and the given vote window.
    /// Returns the completion reason (`None` if none within `wait`) and the
    /// proposal record.
    fn decide(
        input: Vec<SwarmMessage>,
        member_count: usize,
        vote_window: Duration,
        wait: Duration,
    ) -> (Option<CompletionReason>, Vec<ProposalOutcome>) {
        let input = input.into_iter().map(|m| (Duration::ZERO, m)).collect();
        let (reason, record, _) = decide_timed(input, member_count, vote_window, wait);
        (reason, record)
    }

    /// Like `decide`, but each message is sent after its delay (counted from
    /// the previous send). Also returns the time from the first send to the
    /// completion.
    fn decide_timed(
        input: Vec<(Duration, SwarmMessage)>,
        member_count: usize,
        vote_window: Duration,
        wait: Duration,
    ) -> (
        Option<CompletionReason>,
        Vec<ProposalOutcome>,
        Option<Duration>,
    ) {
        let (tx, rx) = sync_channel(16);
        let bus = SwarmEventBus::new();
        let events = bus.subscribe();
        let stop = Arc::new(AtomicBool::new(false));
        let record = Arc::new(Mutex::new(Vec::new()));
        let setup = CompletionSetup {
            policy: CompletionPolicy::Consensus {
                required_approvals: 1,
            },
            stop: stop.clone(),
            swarm_bus: bus,
            dead_letters: Arc::new(Mutex::new(Vec::new())),
            protokoll: record.clone(),
            vote_window,
            member_count,
        };
        let thread = std::thread::spawn(move || completion_loop(rx, setup));
        let started = Instant::now();
        for (delay, msg) in input {
            std::thread::sleep(delay);
            tx.send(msg).unwrap();
        }
        let (reason, elapsed) = match events.recv_timeout(wait) {
            Ok(SwarmEvent::SwarmCompleted { reason }) => (Some(reason), Some(started.elapsed())),
            _ => (None, None),
        };
        stop.store(true, Ordering::SeqCst);
        thread.join().unwrap();
        let record = record.lock().unwrap().clone();
        (reason, record, elapsed)
    }

    /// A rejection after an approval withdraws it: the proposal falls below
    /// quorum and the vote window must not decide for it.
    #[test]
    fn withdrawn_approval_does_not_complete_the_swarm() {
        let (reason, record) = decide(
            vec![
                nachricht("msg-2", "a", MessageKind::Proposal, None),
                vote("msg-3", "b", "msg-2", true),
                vote("msg-4", "b", "msg-2", false),
            ],
            3,
            Duration::from_millis(100),
            Duration::from_millis(600),
        );
        assert_eq!(reason, None);
        assert!(record[0].approvals.is_empty(), "{record:?}");
    }

    /// Approving again after a withdrawal restores the approval, and the
    /// vote window starts anew with the reapproval: the decision comes a
    /// full window after it, not at the first window's deadline.
    #[test]
    fn approval_after_withdrawal_counts_again() {
        let window = Duration::from_millis(400);
        let later = Duration::from_millis(250);
        let (reason, record, elapsed) = decide_timed(
            vec![
                (
                    Duration::ZERO,
                    nachricht("msg-2", "a", MessageKind::Proposal, None),
                ),
                (Duration::ZERO, vote("msg-3", "b", "msg-2", true)),
                (later, vote("msg-4", "b", "msg-2", false)),
                (Duration::ZERO, vote("msg-5", "b", "msg-2", true)),
            ],
            3,
            window,
            Duration::from_secs(5),
        );
        // First window would end at 400 ms; the restarted one at 650 ms.
        let elapsed = elapsed.expect("no decision");
        assert!(
            elapsed >= later + window - Duration::from_millis(50),
            "decided after {elapsed:?}: the window did not restart"
        );
        match reason {
            Some(CompletionReason::Consensus {
                proposal,
                approvals,
            }) => {
                assert_eq!(proposal.id, "msg-2");
                assert_eq!(approvals, 1);
            }
            other => panic!("expected consensus, got {other:?}"),
        }
        assert_eq!(record[0].approvals, vec!["b".to_string()]);
        assert!(record[0].accepted);
    }

    /// A withdrawal that arrives after the vote window expired cannot undo
    /// the decision that was already due.
    #[test]
    fn withdrawal_after_the_deadline_does_not_undo_the_decision() {
        let (reason, record, _) = decide_timed(
            vec![
                (
                    Duration::ZERO,
                    nachricht("msg-2", "a", MessageKind::Proposal, None),
                ),
                (Duration::ZERO, vote("msg-3", "b", "msg-2", true)),
                // Window 30 ms, withdrawal at 70 ms: inside the loop's 100 ms
                // receive wait, after the deadline.
                (
                    Duration::from_millis(70),
                    vote("msg-4", "b", "msg-2", false),
                ),
            ],
            3,
            Duration::from_millis(30),
            Duration::from_secs(5),
        );
        match reason {
            Some(CompletionReason::Consensus { proposal, .. }) => {
                assert_eq!(proposal.id, "msg-2");
            }
            other => panic!("expected consensus, got {other:?}"),
        }
        assert_eq!(record[0].approvals, vec!["b".to_string()]);
    }

    /// A member moves its approval to a rival proposal: the withdrawn
    /// approval no longer counts towards the winner.
    #[test]
    fn moved_approval_changes_the_winner() {
        let (reason, record) = decide(
            vec![
                nachricht("msg-2", "a", MessageKind::Proposal, None),
                nachricht("msg-3", "b", MessageKind::Proposal, None),
                vote("msg-4", "c", "msg-2", true),
                vote("msg-5", "d", "msg-2", true),
                vote("msg-6", "c", "msg-2", false),
                vote("msg-7", "c", "msg-3", true),
                vote("msg-8", "e", "msg-3", true),
            ],
            // Six members: not everyone answers, the window decides.
            6,
            Duration::from_millis(200),
            Duration::from_secs(5),
        );
        match reason {
            Some(CompletionReason::Consensus {
                proposal,
                approvals,
            }) => {
                assert_eq!(proposal.id, "msg-3");
                assert_eq!(approvals, 2);
            }
            other => panic!("expected consensus, got {other:?}"),
        }
        let first = record.iter().find(|p| p.id == "msg-2").unwrap();
        assert_eq!(first.approvals, vec!["d".to_string()]);
        assert!(!first.accepted);
    }

    /// Rivals who vote on each other's proposals are not enough: `d` has not
    /// said anything yet, so the window must stay open for it.
    #[test]
    fn votes_on_a_rival_do_not_close_the_window() {
        let (reason, _) = decide(
            vec![
                nachricht("msg-2", "a", MessageKind::Proposal, None),
                nachricht("msg-3", "b", MessageKind::Proposal, None),
                vote("msg-4", "b", "msg-2", true),
                vote("msg-5", "a", "msg-3", false),
                vote("msg-6", "c", "msg-3", true),
                vote("msg-7", "d", "msg-3", true),
            ],
            4,
            Duration::from_millis(200),
            Duration::from_secs(5),
        );
        match reason {
            Some(CompletionReason::Consensus { proposal, .. }) => {
                assert_eq!(proposal.id, "msg-3");
            }
            other => panic!("expected consensus, got {other:?}"),
        }
    }

    #[test]
    fn late_limit_report_cannot_undo_a_refund() {
        let budget = MessageBudget::new(1);
        assert!(budget.try_consume());
        assert!(!budget.try_consume());

        // The first delivery fails before the second sender reports the limit.
        budget.refund();
        budget.mark_exhausted();
        assert!(!budget.exhausted());
        assert_eq!(budget.used(), 0);
        assert!(budget.try_consume());
        assert!(!budget.exhausted());
    }

    fn publish_usage(bus: &EventBus, input: u64, output: u64) {
        bus.publish(AgentEvent::new(
            agentkit::TOKEN_USAGE,
            EventData::TokenUsage(agentkit::Usage {
                input_tokens: input,
                output_tokens: output,
                cached_input_tokens: input / 2,
            }),
        ));
    }

    fn publish_step(bus: &EventBus, step: usize) {
        bus.publish(AgentEvent::new(agentkit::STEP, EventData::Step { step }));
    }

    #[test]
    fn usage_budget_without_limits_does_not_subscribe() {
        assert!(UsageBudget::new(&EventBus::new(), None, None).is_none());
    }

    #[test]
    fn token_limit_counts_input_plus_output_tokens() {
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, Some(100), None).unwrap();
        publish_usage(&bus, 60, 30);
        assert_eq!(budget.check(), None, "90 tokens are below the limit");
        publish_usage(&bus, 5, 5);
        assert_eq!(
            budget.check(),
            Some(CompletionReason::TokenLimitReached {
                used: 100,
                limit: 100
            })
        );
    }

    #[test]
    fn model_call_limit_counts_reported_calls() {
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, None, Some(2)).unwrap();
        for step in 1..=2 {
            publish_step(&bus, step);
            assert_eq!(budget.check(), None, "step {step} may still make its call");
            publish_usage(&bus, 1, 1);
        }
        assert_eq!(
            budget.check(),
            Some(CompletionReason::ModelCallLimitReached { used: 2, limit: 2 })
        );
    }

    #[test]
    fn model_call_limit_counts_steps_of_a_provider_without_usage() {
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, None, Some(2)).unwrap();
        publish_step(&bus, 1);
        publish_step(&bus, 2);
        assert_eq!(budget.check(), None, "two calls are within the limit");
        publish_step(&bus, 3);
        assert_eq!(
            budget.check(),
            Some(CompletionReason::ModelCallLimitReached { used: 3, limit: 2 })
        );
    }

    fn publish_from(bus: &EventBus, source: &str, etype: &'static str, data: EventData) {
        bus.publish(AgentEvent::with_meta(etype, data, 1, source.to_string()));
    }

    #[test]
    fn model_call_limit_is_reached_by_finished_calls_without_usage() {
        // Two steps of a provider without usage reports, the second ends in
        // a final answer: two calls are finished, the limit of 2 is reached
        // without waiting for a third step.
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, None, Some(2)).unwrap();
        publish_from(&bus, "a", agentkit::STEP, EventData::Step { step: 1 });
        publish_from(
            &bus,
            "a",
            agentkit::TOOL_CALL,
            EventData::ToolCall {
                name: "t".into(),
                args: serde_json::json!({}),
            },
        );
        publish_from(&bus, "a", agentkit::STEP, EventData::Step { step: 2 });
        assert_eq!(budget.check(), None, "the second call is still running");
        publish_from(&bus, "a", agentkit::FINAL, EventData::Final("x".into()));
        assert_eq!(
            budget.check(),
            Some(CompletionReason::ModelCallLimitReached { used: 2, limit: 2 })
        );
    }

    /// A `complete()` call (compaction) belongs to no step. Without reported
    /// usage only its `model_call` record makes it count.
    #[test]
    fn a_complete_call_without_usage_counts_beside_the_steps() {
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, None, Some(3)).unwrap();
        for step in 1..=2 {
            publish_from(&bus, "a", agentkit::STEP, EventData::Step { step });
        }
        bus.publish(AgentEvent::structured(
            agentkit::MODEL_CALL,
            serde_json::json!({"usage_reported": false}),
            -1,
            "a",
        ));
        assert_eq!(budget.check(), None, "the second step is still running");
        publish_from(&bus, "a", agentkit::DONE, EventData::Done);
        assert_eq!(
            budget.check(),
            Some(CompletionReason::ModelCallLimitReached { used: 3, limit: 3 })
        );
    }

    #[test]
    fn model_calls_of_sources_with_and_without_usage_add_up() {
        // Source a reports usage: two streams and a compaction. Source b
        // reports none: two finished steps. Five calls in all.
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, None, Some(5)).unwrap();
        for step in 1..=2 {
            publish_from(&bus, "a", agentkit::STEP, EventData::Step { step });
            publish_from(
                &bus,
                "a",
                agentkit::TOKEN_USAGE,
                EventData::TokenUsage(agentkit::Usage::default()),
            );
        }
        publish_from(
            &bus,
            "a",
            agentkit::TOKEN_USAGE,
            EventData::TokenUsage(agentkit::Usage::default()),
        );
        publish_from(&bus, "b", agentkit::STEP, EventData::Step { step: 1 });
        publish_from(&bus, "b", agentkit::STEP, EventData::Step { step: 2 });
        assert_eq!(budget.check(), None, "b's second call is still running");
        publish_from(&bus, "b", agentkit::DONE, EventData::Done);
        assert_eq!(
            budget.check(),
            Some(CompletionReason::ModelCallLimitReached { used: 5, limit: 5 })
        );
    }

    #[test]
    fn a_zero_limit_is_reached_without_any_call() {
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, Some(0), Some(5)).unwrap();
        assert_eq!(
            budget.check(),
            Some(CompletionReason::TokenLimitReached { used: 0, limit: 0 })
        );
    }

    #[test]
    fn the_token_limit_is_reported_before_the_model_call_limit() {
        let bus = EventBus::new();
        let mut budget = UsageBudget::new(&bus, Some(10), Some(1)).unwrap();
        publish_usage(&bus, 10, 0);
        assert_eq!(
            budget.check(),
            Some(CompletionReason::TokenLimitReached {
                used: 10,
                limit: 10
            })
        );
    }
}
