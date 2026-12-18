//! Abschluss des Schwarms — Policy, Ergebnis und der CompletionActor.
//!
//! Der CompletionActor interpretiert keine Inhalte, er verwaltet nur formale
//! Zustände (Proposals und Votes) und wertet eine deterministische Termination
//! Policy aus. Das ist keine Orchestrierung. Er ist bewusst ein einfacher
//! Thread mit `Receiver<SwarmMessage>` und kein `Agent` — es gibt kein LLM zu
//! befragen, und ein eigener `AgentCommand`-Wrapper wäre reine Symmetrie ohne
//! zweiten Nutzer.

use crate::events::{SwarmEvent, SwarmEventBus};
use crate::message::{AgentId, DeliveryResult, MessageKind, SwarmMessage};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Wann gilt der Schwarm als fertig?
#[derive(Clone, Debug, PartialEq)]
pub enum CompletionPolicy {
    /// Ein Proposal ist angenommen, sobald `required_approvals` zustimmende
    /// Votes eingegangen sind (der Vorschlagende zählt nicht automatisch mit).
    Consensus { required_approvals: usize },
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
    MessageLimitReached,
    MaxRuntimeReached,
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

/// Laufende Nummer einer Nachricht-ID (`msg-17` -> 17) — die schwarmweite
/// Reihenfolge, in der Nachrichten entstanden sind.
fn message_seq(id: &str) -> u64 {
    id.rsplit('-')
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(u64::MAX)
}

pub(crate) fn completion_loop(rx: Receiver<SwarmMessage>, setup: CompletionSetup) {
    let CompletionSetup {
        policy,
        stop,
        swarm_bus,
        dead_letters,
        protokoll,
        vote_window,
        member_count,
    } = setup;
    let CompletionPolicy::Consensus { required_approvals } = policy;
    // Proposal-ID -> (Proposal, Anzahl Zustimmungen). Doppelte Votes desselben
    // Agenten pro Proposal zählen nicht doppelt.
    let mut proposals: HashMap<String, (SwarmMessage, Vec<AgentId>)> = HashMap::new();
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
        let eingang = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(msg) => Some(msg),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if let Some(msg) = eingang {
            match msg.kind {
                MessageKind::Proposal => {
                    // Quorum 0 ist ohne Votes erfüllt — das Proposal schließt den
                    // Schwarm sofort ab (sonst würde `join()` endlos warten).
                    if required_approvals == 0 {
                        protokoll.lock().unwrap().push(ProposalOutcome {
                            id: msg.id.clone(),
                            from: msg.from.clone(),
                            approvals: Vec::new(),
                            accepted: true,
                        });
                        swarm_bus.publish(SwarmEvent::SwarmCompleted {
                            reason: CompletionReason::Consensus {
                                proposal: msg,
                                approvals: 0,
                            },
                        });
                        return;
                    }
                    protokoll.lock().unwrap().push(ProposalOutcome {
                        id: msg.id.clone(),
                        from: msg.from.clone(),
                        approvals: Vec::new(),
                        accepted: false,
                    });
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
                    if approve && !entry.1.contains(&msg.from) {
                        entry.1.push(msg.from.clone());
                        if let Some(p) = protokoll
                            .lock()
                            .unwrap()
                            .iter_mut()
                            .find(|p| Some(&p.id) == msg.correlation_id.as_ref())
                        {
                            p.approvals.push(msg.from.clone());
                        }
                    }
                    waehler.insert(msg.from.clone());
                    // Quorum erreicht: NICHT sofort abschließen, sondern die
                    // Abstimmungsfrist starten (siehe `vote_window`).
                    if entry.1.len() >= required_approvals && frist.is_none() {
                        frist = Some(Instant::now() + vote_window);
                    }
                }
                // Andere Arten landen hier nicht (Tools senden nur Proposal/Vote
                // an den CompletionActor) — defensiv ignorieren.
                _ => {}
            }
        }

        // Entscheiden, sobald die Frist abgelaufen ist ODER alle außer dem
        // Vorschlagenden geantwortet haben — dann gibt es nichts mehr zu warten.
        let alle_da = waehler.len() + 1 >= member_count;
        if frist.is_some_and(|f| alle_da || Instant::now() >= f) {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Recipient;
    use std::sync::mpsc::sync_channel;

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
}
