//! Die Schwarm-Laufzeit — Builder, Zwei-Phasen-Start, Monitor und Shutdown.
//!
//! Die Laufzeit startet/stoppt Actors, verteilt Peer-Referenzen, überwacht
//! Limits und wertet die Completion Policy aus. Sie orchestriert NICHT: kein
//! zentraler Router im Nachrichtenpfad, keine Interpretation von Antworten,
//! keine Auswahl des "nächsten" Agenten — mit wem kommuniziert wird,
//! entscheiden die Agenten selbst über ihre Tools.

use crate::actor_ref::AgentActorRef;
use crate::agent_actor::{actor_loop, SwarmToolContext};
use crate::board::{Board, BoardEntry};
use crate::completion::{
    completion_loop_until, CompletionPolicy, CompletionReason, CompletionSetup, DeadLetter,
    MessageBudget, ProposalOutcome, SwarmResult, UsageBudget,
};
use crate::directory::PeerDirectory;
use crate::error::SwarmError;
use crate::events::{SwarmEvent, SwarmEventBus};
use crate::mailbox::{mailbox, DEFAULT_MAILBOX_CAPACITY};
use crate::message::{
    now_ms, AgentCommand, AgentId, MessageKind, Recipient, SwarmMessage, RUNTIME_SENDER,
};
use crate::supervisor::{find_failed_actor, panic_message};
use crate::tools::register_swarm_tools;
use agentkit::{new_cancel, Agent, Cancel, EventBus};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_MESSAGES: usize = 100;
/// Länge einer Konversationskette. Großzügig: eine Kette ist Zusammenarbeit,
/// keine Entgleisung — und die harte Bremse gegen Endlosschleifen ist das
/// Nachrichtenbudget, nicht die Kettenlänge.
pub const DEFAULT_MAX_HOPS: u32 = 64;

/// Nach so langer Untätigkeit endet ein Schwarm (siehe [`CompletionReason::Idle`]).
pub const DEFAULT_MAX_IDLE: Duration = Duration::from_secs(300);

/// Abstimmungsfrist: wie lange nach Erreichen des Quorums noch Stimmen
/// gesammelt werden, bevor entschieden wird.
///
/// Ohne sie beendete die ERSTE Stimme den Schwarm. Gemessen an einem echten
/// Lauf mit drei Mitgliedern: Quorum war 1, das erste Votum entschied — und
/// fünf weitere Ereignisse (zwei Vorschläge, drei Stimmen) trafen danach ein,
/// darunter sämtliche Stimmen des Mitglieds, das am meisten gearbeitet hatte.
/// Die Frist ist kein Warten auf Verdacht: sie endet vorzeitig, sobald alle
/// außer dem Vorschlagenden geantwortet haben.
pub const DEFAULT_VOTE_WINDOW: Duration = Duration::from_secs(20);

/// Wie lange ein planmäßig beendeter Schwarm ausklingt, bevor laufende Turns
/// hart abgebrochen werden.
///
/// Ohne diese Phase riss der Konsens jeden gerade laufenden LLM-Stream mitten
/// im Satz ab; im Trace stand dann ein „⛔ abgebrochen" direkt neben dem
/// erfolgreichen Abschluss und sah aus wie ein Fehler. Neue fachliche
/// Nachrichten nimmt der Schwarm ab dem Abschluss ohnehin nicht mehr an
/// (`DeliveryResult::SwarmCompleted`) — hier geht es nur darum, Angefangenes zu
/// Ende bringen zu lassen. Ein Abbruch durch den Nutzer klingt NICHT aus.
const QUIESCE_GRACE: Duration = Duration::from_secs(20);

/// `line` with at most `limit` characters, the last one an ellipsis if it was cut.
pub(crate) fn shortened(line: &str, limit: usize) -> String {
    if line.chars().count() <= limit {
        return line.to_string();
    }
    agentkit::one_line(line, limit - 1)
}

/// Limit of a member's description, see [`SwarmBuilder::describe`].
pub const MAX_DESCRIPTION_CHARS: usize = 160;

/// Baut einen Schwarm aus fertigen [`agentkit::Agent`]s und einer Topologie.
/// Mit `.agent(id, agent)` geht der Agent in den Besitz der Laufzeit über
/// (Move-Semantik) — ab dem Start besitzt ihn exklusiv sein Actor-Thread.
pub struct SwarmBuilder {
    name: String,
    agents: Vec<(AgentId, Agent)>,
    descriptions: BTreeMap<AgentId, String>,
    topology: crate::Topology,
    policy: CompletionPolicy,
    mailbox_capacity: usize,
    max_messages: usize,
    max_hops: u32,
    max_runtime: Option<Duration>,
    max_tokens: Option<u64>,
    max_model_calls: Option<u64>,
    max_idle: Duration,
    vote_window: Duration,
    turn_timeout: Option<Duration>,
    agent_bus: Option<EventBus>,
    board: bool,
    task_pool: bool,
}

impl SwarmBuilder {
    pub fn new(name: &str) -> Self {
        SwarmBuilder {
            name: name.to_string(),
            agents: Vec::new(),
            descriptions: BTreeMap::new(),
            topology: crate::Topology::new(),
            policy: CompletionPolicy::Consensus {
                required_approvals: 1,
            },
            mailbox_capacity: DEFAULT_MAILBOX_CAPACITY,
            max_messages: DEFAULT_MAX_MESSAGES,
            max_hops: DEFAULT_MAX_HOPS,
            max_runtime: None,
            max_tokens: None,
            max_model_calls: None,
            max_idle: DEFAULT_MAX_IDLE,
            vote_window: DEFAULT_VOTE_WINDOW,
            turn_timeout: None,
            agent_bus: None,
            board: false,
            task_pool: false,
        }
    }

    pub fn agent(mut self, id: &str, agent: Agent) -> Self {
        self.agents.push((id.to_string(), agent));
        self
    }

    /// What the member does, for its neighbours: `swarm_peers` shows it next to
    /// the ID. One line of at most [`MAX_DESCRIPTION_CHARS`] characters, because
    /// it lands in the context of every neighbour that asks.
    pub fn describe(mut self, id: &str, description: &str) -> Self {
        let line = description.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            self.descriptions.remove(id);
        } else {
            self.descriptions
                .insert(id.to_string(), shortened(&line, MAX_DESCRIPTION_CHARS));
        }
        self
    }

    pub fn connect_bidirectional(mut self, a: &str, b: &str) -> Self {
        self.topology.connect_bidirectional(a, b);
        self
    }

    pub fn completion(mut self, policy: CompletionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn mailbox_capacity(mut self, capacity: usize) -> Self {
        self.mailbox_capacity = capacity.max(1);
        self
    }

    /// Globales Limit über alle Nachrichten-Zustellungen des Schwarms.
    pub fn max_messages(mut self, max: usize) -> Self {
        self.max_messages = max;
        self
    }

    /// Maximale Länge einer Konversationskette (Reply-/Send-Hops).
    pub fn max_hops(mut self, max: u32) -> Self {
        self.max_hops = max;
        self
    }

    /// Harte Laufzeitgrenze; danach endet `join()` mit `MaxRuntimeReached`.
    /// Ohne Angabe gibt es KEINE — ein Schwarm darf beliebig lange arbeiten.
    pub fn max_runtime(mut self, limit: Duration) -> Self {
        self.max_runtime = Some(limit);
        self
    }

    /// Limit on the input plus output tokens of all members together, their
    /// helpers included, counted from the `token_usage` events on the agent
    /// bus (see [`agent_bus`](Self::agent_bus)). Without it (the default)
    /// there is none.
    ///
    /// Reaching it ends `join()` with [`CompletionReason::TokenLimitReached`]
    /// like the runtime limit: running turns are cancelled, without the grace
    /// period of a consensus. Two cases end with
    /// [`CompletionReason::Consensus`] instead: a proposal that has its quorum
    /// when the limit is seen wins at once, without the rest of the
    /// [`vote_window`](Self::vote_window), and a consensus reached before the
    /// limit keeps its reason (the limit then only cuts the grace period
    /// short). The check runs on the
    /// monitor's 100 ms tick and a call in flight still reports, so the swarm
    /// may end somewhat above the limit. Like every other end, the limit is
    /// enforced while [`join`](SwarmHandle::join) runs. A limit of 0 lets no member begin a
    /// turn.
    pub fn max_tokens(mut self, limit: u64) -> Self {
        self.max_tokens = Some(limit);
        self
    }

    /// Limit on the model calls of all members together, their helpers
    /// included: per agent one per `token_usage` event, but at least one
    /// per agent step, so a provider that reports no usage is limited too.
    /// Reached when the finished calls make the limit, or when more calls
    /// have started than it allows. Ends `join()` with
    /// [`CompletionReason::ModelCallLimitReached`], or with
    /// [`CompletionReason::Consensus`] if a proposal has its quorum by then;
    /// otherwise like [`max_tokens`](Self::max_tokens).
    pub fn max_model_calls(mut self, limit: u64) -> Self {
        self.max_model_calls = Some(limit);
        self
    }

    /// How long the swarm may be inactive before `join()` ends with
    /// [`CompletionReason::Idle`], or with [`CompletionReason::Consensus`] if
    /// a proposal has its quorum by then (the rest of the
    /// [`vote_window`](Self::vote_window) is skipped). This is the protection
    /// against a hanging swarm; a very large value means relying on consensus,
    /// the budgets or a stop by the user.
    pub fn max_idle(mut self, limit: Duration) -> Self {
        self.max_idle = limit;
        self
    }

    /// Abstimmungsfrist nach Erreichen des Quorums (siehe [`DEFAULT_VOTE_WINDOW`]).
    /// `Duration::ZERO` = wie früher sofort entscheiden.
    pub fn vote_window(mut self, limit: Duration) -> Self {
        self.vote_window = limit;
        self
    }

    /// Upper bound for a single member turn. Without it (the default) a turn
    /// may run as long as it needs.
    ///
    /// A turn that exceeds the limit is cancelled cooperatively, exactly like
    /// a shutdown: the agent stops at its next cancel check, so a blocking
    /// tool call finishes first unless it reads the cancel flag itself. The
    /// turn is reported as `TurnCompleted { success: false, timed_out: true }`;
    /// the member stays in the swarm and processes its next message normally.
    pub fn turn_timeout(mut self, limit: Duration) -> Self {
        self.turn_timeout = Some(limit);
        self
    }

    /// Shared bus for the [`agentkit::AgentEvent`]s of all agents (events
    /// are tagged with `source` = agent ID). Without it a fresh bus is
    /// created.
    ///
    /// The token and model-call limits count every call reported on this bus
    /// while the swarm runs, including those of agents outside the swarm
    /// that share it. To count only the swarm, give each limited swarm a bus
    /// of its own and relay its events if needed, as the `swarm` tool does.
    pub fn agent_bus(mut self, bus: EventBus) -> Self {
        self.agent_bus = Some(bus);
        self
    }

    /// Gives the members a shared [`Board`] and the `board_*` tools.
    pub fn board(mut self, on: bool) -> Self {
        self.board = on;
        self
    }

    /// The members work through the tasks on the board (which this turns on):
    /// while tasks are open, the runtime wakes members that have nothing to
    /// do. Needs [`CompletionPolicy::Decider`]; the decider posts the tasks
    /// and can submit only once none is open or taken.
    pub fn task_pool(mut self, on: bool) -> Self {
        self.task_pool = on;
        self.board |= on;
        self
    }

    pub fn build(self) -> Result<Swarm, SwarmError> {
        if self.agents.is_empty() {
            return Err(SwarmError::EmptySwarm);
        }
        let ids: Vec<AgentId> = self.agents.iter().map(|(id, _)| id.clone()).collect();
        for (i, id) in ids.iter().enumerate() {
            if ids[i + 1..].contains(id) {
                return Err(SwarmError::DuplicateAgent(id.clone()));
            }
        }
        self.topology.validate(&ids)?;
        if let Some(id) = self.descriptions.keys().find(|id| !ids.contains(id)) {
            return Err(SwarmError::UnknownAgent(id.clone()));
        }
        let invalid = |why: String| Err(SwarmError::InvalidCompletion(why));
        match &self.policy {
            CompletionPolicy::Decider { agent } if !ids.contains(agent) => {
                return invalid(format!("the deciding member '{agent}' does not exist"));
            }
            CompletionPolicy::Collect if !self.topology.is_empty() => {
                return invalid("collecting needs members without connections".to_string());
            }
            CompletionPolicy::Decider { .. } => {}
            _ if self.task_pool => {
                return invalid("a task pool needs a deciding member".to_string());
            }
            _ => {}
        }
        Ok(Swarm { builder: self })
    }
}

/// Ein validierter, noch nicht gestarteter Schwarm.
pub struct Swarm {
    builder: SwarmBuilder,
}

impl Swarm {
    /// Startet den Schwarm in zwei Phasen:
    ///
    /// 1. Alle Mailboxes und [`AgentActorRef`]s anlegen, dann je Agent die
    ///    erlaubten Peer-Refs verteilen und die Schwarm-Tools in seine
    ///    Registry injizieren (die Agenten liegen noch im Builder-Vec).
    /// 2. Jeden Agenten per Move in seinen Actor-Thread geben; zuletzt den
    ///    CompletionActor starten.
    ///
    /// Weil jede Mailbox vor jedem Thread-Start existiert, kann keine
    /// Nachricht durch Start-Reihenfolge verloren gehen.
    pub fn start(self) -> Result<SwarmHandle, SwarmError> {
        let SwarmBuilder {
            name,
            mut agents,
            descriptions,
            topology,
            policy,
            mailbox_capacity,
            max_messages,
            max_hops,
            max_runtime,
            max_tokens,
            max_model_calls,
            max_idle,
            vote_window,
            turn_timeout,
            agent_bus,
            board,
            task_pool,
        } = self.builder;
        let board = board.then(|| Arc::new(Board::default()));

        let swarm_bus = SwarmEventBus::new();
        // Vor jedem Spawn abonnieren — der Monitor in `join()` verpasst nichts.
        let events_rx = swarm_bus.subscribe();
        let agent_bus = agent_bus.unwrap_or_default();
        // Like `events_rx`: subscribed before any member can make a call.
        let usage = UsageBudget::new(&agent_bus, max_tokens, max_model_calls);
        let stop = Arc::new(AtomicBool::new(false));
        // A limit of 0 is reached before any call: the swarm counts as
        // completed from the start, so no member begins a turn and the
        // initial task goes to the dead letters.
        let completed = Arc::new(AtomicBool::new(
            usage.as_ref().is_some_and(UsageBudget::zero),
        ));
        let budget = Arc::new(MessageBudget::new(max_messages));
        let dead_letters: Arc<Mutex<Vec<DeadLetter>>> = Arc::new(Mutex::new(Vec::new()));
        let proposals: Arc<Mutex<Vec<ProposalOutcome>>> = Arc::new(Mutex::new(Vec::new()));
        let decider = match &policy {
            CompletionPolicy::Decider { agent } => Some(agent.clone()),
            _ => None,
        };
        let mitglieder = agents.len();
        let msg_seq = Arc::new(AtomicU64::new(0));
        // task_ids für run_on_bus ab 1 — die -1 ist in agentkit der Marker
        // des Haupt-Agenten.
        let turn_seq = Arc::new(AtomicI64::new(1));
        let (completion_tx, completion_rx) = sync_channel::<SwarmMessage>(max_messages.max(16));

        // Phase 1: Mailboxes + Refs, dann Tools injizieren.
        let mut refs: HashMap<AgentId, AgentActorRef> = HashMap::new();
        let mut receivers: Vec<Receiver<AgentCommand>> = Vec::new();
        for (id, _) in &agents {
            let (tx, rx) = mailbox(mailbox_capacity);
            refs.insert(id.clone(), AgentActorRef::new(id.clone(), tx));
            receivers.push(rx);
        }
        let mut ctxs: Vec<Arc<SwarmToolContext>> = Vec::new();
        for (id, agent) in agents.iter_mut() {
            let peers: PeerDirectory = topology
                .peers_of(id)
                .into_iter()
                .filter_map(|peer| refs.get(&peer).map(|r| (peer, r.clone())))
                .collect();
            let mut described = descriptions.clone();
            described.retain(|id, _| peers.contains_key(id));
            let ctx = Arc::new(SwarmToolContext {
                self_id: id.clone(),
                swarm_id: name.clone(),
                peers,
                descriptions: described,
                completion_tx: completion_tx.clone(),
                swarm_bus: swarm_bus.clone(),
                cancel: new_cancel(),
                current: Mutex::new(None),
                msg_seq: msg_seq.clone(),
                msg_budget: budget.clone(),
                dead_letters: dead_letters.clone(),
                max_hops,
                gesehene_vorschlaege: Mutex::new(HashMap::new()),
                proposals_made: AtomicUsize::new(0),
                rejected_proposals: Mutex::new(HashSet::new()),
                completed: completed.clone(),
                policy: policy.clone(),
                board: board.clone(),
                board_seen: AtomicU64::new(0),
                task_pool,
            });
            register_swarm_tools(&mut agent.tools, ctx.clone());
            ctxs.push(ctx);
        }

        // Phase 2: Actors starten (Move des Agenten in seinen Thread).
        let mut handles: Vec<(AgentId, JoinHandle<()>)> = Vec::new();
        for (((id, agent), rx), ctx) in agents.drain(..).zip(receivers).zip(ctxs.iter().cloned()) {
            let actor_stop = stop.clone();
            let agent_bus = agent_bus.clone();
            let turn_seq = turn_seq.clone();
            match std::thread::Builder::new()
                .name(format!("swarm-{id}"))
                .spawn(move || {
                    actor_loop(
                        agent,
                        rx,
                        ctx,
                        actor_stop,
                        agent_bus,
                        turn_seq,
                        turn_timeout,
                    )
                }) {
                Ok(handle) => handles.push((id, handle)),
                Err(e) => {
                    // Bereits gestartete Actors kontrolliert beenden lassen UND auf
                    // sie warten: mit einem `?` wären sie nur abgehängt worden und
                    // hätten den Workspace noch bis zu einem Takt weiter benutzt,
                    // während der Aufrufer den Start längst für gescheitert hält.
                    stop.store(true, Ordering::SeqCst);
                    for (_, handle) in handles {
                        let _ = handle.join();
                    }
                    return Err(SwarmError::ActorUnavailable(format!(
                        "Thread-Start für '{id}': {e}"
                    )));
                }
            }
        }
        let cutoff = Arc::new(OnceLock::new());
        let completion_stop = Arc::new(AtomicBool::new(false));
        let completion_handle = {
            let cutoff = cutoff.clone();
            let stop = completion_stop.clone();
            let swarm_bus = swarm_bus.clone();
            let dead_letters = dead_letters.clone();
            let proposals = proposals.clone();
            let policy = policy.clone();
            std::thread::Builder::new()
                .name("swarm-completion".to_string())
                .spawn(move || {
                    completion_loop_until(
                        completion_rx,
                        CompletionSetup {
                            policy,
                            stop,
                            swarm_bus,
                            dead_letters,
                            protokoll: proposals,
                            vote_window,
                            member_count: mitglieder,
                        },
                        &cutoff,
                    )
                })
        };
        let completion_handle = match completion_handle {
            Ok(handle) => handle,
            Err(e) => {
                // Wie beim Actor-Spawn oben: die schon laufenden Actors beenden
                // und abwarten. Mit einem `?` liefen sie für immer weiter — sie
                // halten die Sender ihrer Nachbarn selbst, ein `Disconnected`
                // kommt also nie.
                stop.store(true, Ordering::SeqCst);
                for (_, handle) in handles {
                    let _ = handle.join();
                }
                return Err(SwarmError::ActorUnavailable(format!(
                    "CompletionActor: {e}"
                )));
            }
        };

        Ok(SwarmHandle {
            swarm_id: name,
            refs,
            handles,
            completion_handle: Some(completion_handle),
            cutoff,
            completion_stop,
            stop,
            completed,
            cancels: ctxs.iter().map(|c| c.cancel.clone()).collect(),
            swarm_bus,
            events_rx,
            budget,
            dead_letters,
            proposals,
            policy,
            msg_seq,
            deadline: max_runtime.map(|d| Instant::now() + d),
            usage,
            max_idle,
            decider,
            board,
            task_pool,
            task: Mutex::default(),
        })
    }
}

/// Handle auf einen laufenden Schwarm: Initialaufgaben einspeisen, Events
/// beobachten, auf das Ende warten oder extern stoppen.
pub struct SwarmHandle {
    swarm_id: String,
    refs: HashMap<AgentId, AgentActorRef>,
    handles: Vec<(AgentId, JoinHandle<()>)>,
    /// `Option`, weil `shutdown` den Thread joint und der Typ ein `Drop` hat —
    /// aus einem Feld lässt sich dann nicht mehr herausbewegen.
    completion_handle: Option<JoinHandle<()>>,
    /// Makes the completion actor decide at once, see [`completion_loop_until`].
    cutoff: Arc<OnceLock<u64>>,
    /// Ends the completion actor. Apart from `stop`, so it can still decide
    /// after the members were stopped.
    completion_stop: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// Siehe [`SwarmToolContext::completed`] — ab dem Abschluss werden keine
    /// fachlichen Nachrichten mehr zugestellt.
    completed: Arc<AtomicBool>,
    cancels: Vec<Cancel>,
    swarm_bus: SwarmEventBus,
    events_rx: Receiver<SwarmEvent>,
    budget: Arc<MessageBudget>,
    dead_letters: Arc<Mutex<Vec<DeadLetter>>>,
    /// Vom CompletionActor mitgeschriebene Vorschläge samt Zustimmungen.
    proposals: Arc<Mutex<Vec<ProposalOutcome>>>,
    policy: CompletionPolicy,
    msg_seq: Arc<AtomicU64>,
    deadline: Option<Instant>,
    /// `None` without a token or model-call limit.
    usage: Option<UsageBudget>,
    max_idle: Duration,
    /// The member under [`CompletionPolicy::Decider`].
    decider: Option<AgentId>,
    board: Option<Arc<Board>>,
    task_pool: bool,
    /// The task of [`send_initial`](Self::send_initial), for a decider the
    /// others never reached.
    task: Mutex<String>,
}

impl Drop for SwarmHandle {
    /// Ein Handle, das ohne `join`/`stop` verworfen wird, darf seine Threads
    /// nicht zurücklassen: die Actors halten die Sender ihrer Nachbarn selbst
    /// (in den Tool-Closures), ein `Disconnected` beendet sie also nie — sie
    /// liefen bis zum Prozessende weiter und verbrauchten Modell-Kontingent.
    /// Stop-Flag und Abbruch genügen, den Rest erledigt der `recv_timeout`-Takt.
    /// Nach `join`/`stop` ist beides längst gesetzt, der Aufruf dann wirkungslos.
    fn drop(&mut self) {
        self.stop_members();
        self.completion_stop.store(true, Ordering::SeqCst);
    }
}

/// What the monitor counts from the swarm events.
struct Tally {
    turns: HashMap<AgentId, usize>,
    /// Delivered messages not yet processed. Every successful delivery
    /// publishes exactly one `MessageQueued` and leads to exactly one
    /// `TurnCompleted`; rejected deliveries do neither, so the balance holds.
    /// Only used to let the message limit wind down.
    offen: i64,
    /// Turns that are RUNNING (started minus completed); unlike `offen`
    /// without what still waits unread in a mailbox. Basis of the grace
    /// period (see `quiesce`).
    laufend: i64,
    /// When the last swarm event of any kind arrived; basis of idle
    /// detection.
    letzte_regung: Instant,
    /// Members with a running turn, or woken and not yet running.
    busy: HashSet<AgentId>,
    /// How often the runtime woke each member since the swarm last made
    /// progress: a message between members or a change to a task. Both are
    /// bounded, so waking ends too.
    wakes: HashMap<AgentId, u32>,
    progress: (usize, u64),
    /// Members woken for a task whose turn has not ended.
    woken: HashSet<AgentId>,
    /// Members others got something from: their last turn succeeded, or they
    /// sent a message in the current one.
    delivered: HashSet<AgentId>,
    /// The swarm is over. A turn cancelled now takes nothing back.
    ending: bool,
}

/// A member woken this often without any progress of the swarm is left alone;
/// otherwise a member that does not react would cost calls forever.
const MAX_WAKES: u32 = 3;

impl Tally {
    fn new() -> Self {
        Tally {
            turns: HashMap::new(),
            offen: 0,
            laufend: 0,
            letzte_regung: Instant::now(),
            busy: HashSet::new(),
            wakes: HashMap::new(),
            progress: (0, 0),
            woken: HashSet::new(),
            delivered: HashSet::new(),
            ending: false,
        }
    }

    /// Counts one event; `Some` for the event that completes the swarm.
    fn count(&mut self, event: SwarmEvent) -> Option<CompletionReason> {
        match event {
            SwarmEvent::SwarmCompleted { reason } => return Some(reason),
            SwarmEvent::MessageQueued { message } => {
                self.offen += 1;
                self.delivered.insert(message.from);
            }
            SwarmEvent::TurnCompleted { agent, success, .. } => {
                *self.turns.entry(agent.clone()).or_insert(0) += 1;
                if success {
                    self.delivered.insert(agent.clone());
                } else if !self.ending {
                    self.delivered.remove(&agent);
                }
                self.woken.remove(&agent);
                self.offen -= 1;
                self.laufend -= 1;
                self.busy.remove(&agent);
            }
            SwarmEvent::TurnStarted { agent, .. } => {
                self.laufend += 1;
                self.busy.insert(agent);
            }
            _ => {}
        }
        self.letzte_regung = Instant::now();
        None
    }
}

impl SwarmHandle {
    /// Neuer Subscriber auf die [`SwarmEvent`]s — vor `send_initial` abonnieren,
    /// frühere Events sind für neue Subscriber nicht sichtbar.
    pub fn events(&self) -> Receiver<SwarmEvent> {
        self.swarm_bus.subscribe()
    }

    /// Speist die Initialaufgabe bei einem Agenten ein (Absender "runtime").
    /// Einziger blockierender Sendepfad des Schwarms: beim Kickoff ist die
    /// Mailbox leer, und die Zustellgarantie der Initialaufgabe ist wichtiger
    /// als ein einheitliches `try_send`. Gibt die Nachricht-ID zurück.
    pub fn send_initial(&self, agent: &str, task: &str) -> Result<String, SwarmError> {
        let target = self
            .refs
            .get(agent)
            .ok_or_else(|| SwarmError::UnknownAgent(agent.to_string()))?;
        // Zählt wie jede Zustellung gegen das Budget; die Zustellung selbst
        // ist trotzdem garantiert (Kickoff schlägt nicht am Limit fehl).
        let _ = self.budget.try_consume();
        *self.task.lock().unwrap() = task.to_string();
        let message = self.runtime_message(agent, MessageKind::Task, task);
        let id = message.id.clone();
        target
            .send_blocking(message.clone())
            .map_err(|_| SwarmError::ActorUnavailable(agent.to_string()))?;
        self.swarm_bus
            .publish(SwarmEvent::MessageQueued { message });
        Ok(id)
    }

    /// Beendet den Schwarm sofort kontrolliert und liefert garantiert
    /// `reason: Stopped` — bewusst NICHT über die Event-Queue: dort könnte
    /// bereits ein früheres Abschluss-Event (z. B. Konsens) warten und das
    /// versprochene `Stopped` überholen.
    pub fn stop(self) -> SwarmResult {
        // Ein Stop des Nutzers klingt nicht aus — Sofortigkeit ist dort der Zweck.
        let reason = Some(CompletionReason::Stopped);
        self.shutdown(reason, None, Tally::new(), None)
    }

    /// Wartet auf das Ende des Schwarms (Konsens, Limit, Laufzeit, Fehler)
    /// und fährt ihn dann kontrolliert herunter. Der Monitor läuft im
    /// Aufrufer-Thread — kein zusätzlicher Supervisor-Thread nötig.
    pub fn join(self) -> SwarmResult {
        self.monitor(None)
    }

    /// Wie [`join`](Self::join), endet zusätzlich mit [`CompletionReason::Stopped`],
    /// sobald `cancel` gesetzt wird.
    ///
    /// Gedacht für Aufrufer, die den Schwarm SELBST in einem laufenden Auftrag
    /// starten (das `swarm`-Tool, siehe [`crate::dynamic`]): dort blockiert
    /// `join()` im Tool-Thread des Agenten, und der Stop-Knopf des Nutzers muss
    /// trotzdem durchschlagen. Der Monitor prüft die Flagge im vorhandenen
    /// 100-ms-Takt — kein zusätzlicher Thread, kein zweiter Abbruchpfad.
    pub fn join_with_cancel(self, cancel: &Cancel) -> SwarmResult {
        self.monitor(Some(cancel))
    }

    /// Keep the same stop conditions while waiting for the last turns to finish.
    /// User cancellation takes precedence over the runtime limit, and that
    /// over the usage limits.
    fn interruption(&mut self, cancel: Option<&Cancel>) -> Option<CompletionReason> {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            Some(CompletionReason::Stopped)
        } else if self.deadline.is_some_and(|d| Instant::now() >= d) {
            Some(CompletionReason::MaxRuntimeReached)
        } else {
            self.usage.as_mut().and_then(UsageBudget::check)
        }
    }

    /// Stops the members: no new turn begins, running ones are cancelled
    /// cooperatively. `stop` before the cancel flags, `actor_loop` relies on it.
    fn stop_members(&self) {
        self.stop.store(true, Ordering::SeqCst);
        for cancel in &self.cancels {
            cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Before a usage limit, the message limit or the idle limit ends the
    /// swarm: a proposal that has its quorum wins, without the rest of the vote
    /// window. Otherwise the result would be lost. The step that reaches a
    /// usage limit is often the one that proposes or votes; at the other two
    /// nothing is in progress, so no further vote can come.
    ///
    /// Freezing the votes takes no time, so the members are stopped at once
    /// and nothing is spent while the completion actor decides. It has
    /// published a consensus once it ends.
    fn decide_now(&mut self, tally: &mut Tally) -> Option<CompletionReason> {
        let _ = self.cutoff.set(self.msg_seq.load(Ordering::SeqCst));
        self.completed.store(true, Ordering::SeqCst);
        self.stop_members();
        tally.ending = true;
        if let Some(handle) = self.completion_handle.take() {
            let _ = handle.join();
        }
        self.events_rx.try_iter().find_map(|e| tally.count(e))
    }

    /// Gives members without work something to do; `true` if it did anything.
    ///
    /// Called when the event queue is empty. In a task pool, members without
    /// a turn take open tasks. Once nobody works any more, the decider is
    /// asked for the result: it may be waiting for an answer that never
    /// comes, or have ended its turn without submitting.
    fn wake_members(&self, tally: &mut Tally) -> bool {
        let Some(decider) = &self.decider else {
            return false;
        };
        let progress = (
            self.budget.used(),
            self.board.as_ref().map_or(0, |b| b.progress()),
        );
        if progress != tally.progress {
            tally.progress = progress;
            tally.wakes.clear();
        }
        let quiet = tally.offen <= 0;
        if let Some(board) = self.board.as_ref().filter(|_| self.task_pool) {
            // Taken, but nobody works: the owners ended their turns early.
            if quiet && self.publish_board(board.release_all()) {
                return true;
            }
            // One worker per open task, those on their way to one included.
            let coming = tally.woken.iter().filter(|id| !board.holds(id)).count();
            let mut wanted = board.open_tasks().saturating_sub(coming);
            let mut workers: Vec<&AgentId> = self
                .refs
                .keys()
                .filter(|id| *id != decider || self.refs.len() == 1)
                .filter(|id| !tally.busy.contains(*id) && board.offers(id))
                .collect();
            // First those whose last turn did not fail, then those asked least
            // often: the others had their chance.
            workers.sort_by_key(|id| {
                let failed = tally.turns.contains_key(*id) && !tally.delivered.contains(*id);
                (failed, tally.wakes.get(*id).copied().unwrap_or(0), *id)
            });
            let mut woke = false;
            for id in workers {
                if wanted == 0 {
                    break;
                }
                if self.wake(
                    tally,
                    id,
                    "There are open tasks on the board. Take one with `board_claim`, work on it \
                     and finish it with `board_update`. Then take the next one, until none is \
                     open. Give a task that is not for you back with status 'open'; it goes to \
                     another member.",
                ) {
                    tally.woken.insert(id.clone());
                    wanted -= 1;
                    woke = true;
                }
            }
            // Nobody takes them any more.
            if woke {
                return true;
            }
            if quiet && self.publish_board(board.fail_open()) {
                // The decider may be the one that did not take them; it is
                // still to be asked for the result.
                tally.wakes.clear();
                return true;
            }
        }
        if !quiet {
            return false;
        }
        let mut content = String::from(
            "No member is working any more. If the result is complete, submit it now with \
             `swarm_submit`. If something is missing, hand out the missing work first.",
        );
        if !tally.turns.contains_key(decider) {
            let task = self.task.lock().unwrap();
            content.push_str(&format!("\n\nThe task of the swarm:\n{task}"));
        }
        let missing = self.without_result(tally);
        if !missing.is_empty() {
            content.push_str(&format!(
                "\n\nNothing usable came from: {} (the last turn failed, or it never got work). \
                 Do that part yourself or say openly that it is missing; do not make it up.",
                missing.join(", ")
            ));
        }
        self.wake(tally, decider, &content)
    }

    fn without_result(&self, tally: &Tally) -> Vec<AgentId> {
        // In a pool a member without a task is nothing to report; the board
        // shows what was not done.
        if self.task_pool {
            return Vec::new();
        }
        let mut missing: Vec<AgentId> = self
            .refs
            .keys()
            .filter(|id| Some(*id) != self.decider.as_ref() && !tally.delivered.contains(*id))
            .cloned()
            .collect();
        missing.sort();
        missing
    }

    fn publish_board(&self, changed: Vec<BoardEntry>) -> bool {
        let any = !changed.is_empty();
        for entry in changed {
            self.swarm_bus.publish(SwarmEvent::BoardChanged { entry });
        }
        any
    }

    /// Sends `content` to a member that has no turn; `false` if it has one or
    /// was woken [`MAX_WAKES`] times in vain.
    fn wake(&self, tally: &mut Tally, id: &AgentId, content: &str) -> bool {
        let wakes = tally.wakes.entry(id.clone()).or_insert(0);
        if *wakes >= MAX_WAKES || tally.busy.contains(id) {
            return false;
        }
        let message = self.runtime_message(id, MessageKind::Request, content);
        if self.refs[id].try_deliver(message.clone()) != crate::DeliveryResult::Delivered {
            return false;
        }
        *wakes += 1;
        tally.busy.insert(id.clone());
        self.swarm_bus
            .publish(SwarmEvent::MessageQueued { message });
        true
    }

    fn runtime_message(&self, to: &str, kind: MessageKind, content: &str) -> SwarmMessage {
        SwarmMessage {
            id: format!("msg-{}", self.msg_seq.fetch_add(1, Ordering::SeqCst) + 1),
            swarm_id: self.swarm_id.clone(),
            from: RUNTIME_SENDER.to_string(),
            to: Recipient::Agent(to.to_string()),
            kind,
            content: content.to_string(),
            reply_to: None,
            correlation_id: None,
            created_at: now_ms(),
            hop_count: 0,
        }
    }

    /// The shared monitor loop of [`join`](Self::join) and
    /// [`join_with_cancel`](Self::join_with_cancel).
    fn monitor(mut self, cancel: Option<&Cancel>) -> SwarmResult {
        let mut tally = Tally::new();
        let mut failed: Option<AgentId> = None;
        let reason = loop {
            if let Some(reason) = self.interruption(cancel) {
                if reason.is_usage_limit() {
                    let consensus = self.decide_now(&mut tally);
                    if consensus.is_some() {
                        break consensus;
                    }
                }
                break Some(reason);
            }
            // Other actors can keep the queue busy indefinitely. Check
            // before receiving so shutdown can still count queued turns.
            if let Some(agent) = find_failed_actor(&self.handles) {
                failed = Some(agent);
                break None;
            }
            match self.events_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(event) => {
                    if let Some(reason) = tally.count(event) {
                        break Some(reason);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    // First give work to members that have none: waking is
                    // free of budget, so it also lets a decider finish at
                    // the message limit.
                    if self.wake_members(&mut tally) {
                        continue;
                    }
                    // An exhausted message budget ends the swarm only once
                    // nothing delivered is pending: until then the members may
                    // finish their turns and propose and vote (free of
                    // budget). Checked ONLY in the timeout branch: here the
                    // event queue is known to be empty, so `offen` is current.
                    //
                    // Idle: nothing in progress AND no event for `max_idle`.
                    // `offen <= 0` is the decisive part: a member in an LLM
                    // stream publishes no swarm events and would look idle.
                    let ended = if tally.offen > 0 {
                        None
                    } else if self.budget.exhausted() {
                        Some(CompletionReason::MessageLimitReached)
                    } else if self.decider.is_some()
                        || tally.letzte_regung.elapsed() >= self.max_idle
                    {
                        // A decider was asked in vain: nothing is left
                        // to wait for.
                        Some(CompletionReason::Idle)
                    } else {
                        None
                    };
                    if ended.is_some() {
                        // The last wait may have crossed a harder end: a stop
                        // and the runtime limit beat a consensus.
                        if let Some(hard) = self.interruption(cancel) {
                            if !hard.is_usage_limit() {
                                break Some(hard);
                            }
                        }
                        break self.decide_now(&mut tally).or(ended);
                    }
                }
                // Unerreichbar (wir halten den Bus) — defensiv beenden.
                Err(RecvTimeoutError::Disconnected) => break Some(CompletionReason::Stopped),
            }
        };
        self.shutdown(reason, failed, tally, cancel)
    }

    /// Wait only for turns that have started. New messages are rejected after
    /// completion. The grace period cannot override a stop or the runtime
    /// limit. A usage limit cuts it short without replacing the reason: the
    /// consensus stands, only the turns still running are cancelled.
    fn quiesce(&mut self, tally: &mut Tally, cancel: Option<&Cancel>) -> Option<CompletionReason> {
        let grace = Instant::now() + QUIESCE_GRACE;
        let deadline = self.deadline.map_or(grace, |end| end.min(grace));
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = remaining.min(Duration::from_millis(100));
            let event = self.events_rx.recv_timeout(wait);
            // A stop can race the last completion. Count that turn, but check
            // the stop before removing it from the running set. An empty
            // queue with no running turns must not change the outcome.
            let interrupted = self.interruption(cancel).filter(|_| tally.laufend > 0);
            match event {
                // A turn that started just before consensus may report it late.
                Ok(event) => {
                    tally.count(event);
                }
                Err(RecvTimeoutError::Timeout) if tally.laufend <= 0 => break,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if interrupted.is_some() || Instant::now() >= grace {
                return interrupted.filter(|reason| !reason.is_usage_limit());
            }
        }
        None
    }

    /// Gemeinsames Herunterfahren für `join` und `stop`. `reason = None` heißt:
    /// der Monitor brach wegen eines toten Actors ab (`failed`), die
    /// Fehlerdetails liefert erst das Joinen der Threads.
    fn shutdown(
        mut self,
        mut reason: Option<CompletionReason>,
        failed: Option<AgentId>,
        mut tally: Tally,
        cancel: Option<&Cancel>,
    ) -> SwarmResult {
        tally.ending = true;
        // Shutdown-Sequenz, Reihenfolge bewusst:
        // 0. Abschluss vermerken: ab hier nimmt der Schwarm keine fachlichen
        //    Nachrichten mehr an (weiche Absage statt Dead Letter).
        self.completed.store(true, Ordering::SeqCst);
        // 0b. PLANMÄSSIG beendet? Dann laufende Turns ausklingen lassen, statt sie
        //     mitten im LLM-Stream abzuschneiden. Ein Abbruch durch den Nutzer und
        //     ein Actor-Absturz klingen NICHT aus — dort ist Sofortigkeit der Zweck.
        if reason
            .as_ref()
            .is_some_and(|r| r.is_success() || *r == CompletionReason::MessageLimitReached)
        {
            reason = self.quiesce(&mut tally, cancel).or(reason);
        }
        // 1. and 2. No new turn begins, running ones are cancelled.
        self.stop_members();
        self.completion_stop.store(true, Ordering::SeqCst);
        // 3. Best-Effort-Weckruf; volle Mailboxes deckt der recv_timeout-Takt ab.
        for actor_ref in self.refs.values() {
            actor_ref.try_command(AgentCommand::Shutdown);
        }
        // 4. Alle Threads joinen; Panics werden hier geerntet.
        let mut panics: HashMap<AgentId, String> = HashMap::new();
        for (id, handle) in self.handles.drain(..) {
            if let Err(payload) = handle.join() {
                let error = panic_message(payload);
                self.swarm_bus.publish(SwarmEvent::ActorFailed {
                    agent: id.clone(),
                    error: error.clone(),
                });
                panics.insert(id, error);
            }
        }
        if let Some(handle) = self.completion_handle.take() {
            let _ = handle.join();
        }

        // Nachzügler zwischen Abbruch und Join noch in die Turn-Statistik nehmen.
        while let Ok(event) = self.events_rx.try_recv() {
            tally.count(event);
        }

        let reason = match reason {
            Some(reason) => reason,
            None => {
                let agent = failed.expect("Monitor-Abbruch ohne Grund");
                let error = panics
                    .get(&agent)
                    .cloned()
                    .unwrap_or_else(|| "Actor-Thread unerwartet beendet".to_string());
                CompletionReason::ActorFailure { agent, error }
            }
        };
        let without_result = match &reason {
            // Every member has a part, but it may be empty.
            CompletionReason::Collected { parts } => parts
                .iter()
                .filter(|p| crate::agent_actor::is_failure_sentinel(&p.content))
                .map(|p| p.from.clone())
                .collect(),
            _ => self.without_result(&tally),
        };
        SwarmResult {
            reason,
            messages_sent: self.budget.used(),
            dead_letters: std::mem::take(&mut *self.dead_letters.lock().unwrap()),
            turns: tally.turns,
            proposals: std::mem::take(&mut *self.proposals.lock().unwrap()),
            board: self.board.as_ref().map(|b| b.entries()).unwrap_or_default(),
            required_approvals: self.policy.required_approvals(),
            policy: self.policy.clone(),
            without_result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentkit::llm::Chunk;
    use agentkit::testing::FakeLlm;
    use agentkit::ToolRegistry;
    use serde_json::{json, Value};

    /// At a usage limit nothing more may be spent while the completion actor
    /// decides: the members are stopped before the monitor waits for it.
    #[test]
    fn a_usage_limit_stops_the_members_before_the_decision_is_awaited() {
        let agent = Agent::builder(Arc::new(FakeLlm::new(vec![]))).build();
        let mut handle = SwarmBuilder::new("limit")
            .agent("worker", agent)
            .max_tokens(0)
            .build()
            .unwrap()
            .start()
            .unwrap();
        // In place of the completion actor: watches whether the stop arrives.
        let (stop, cancel) = (handle.stop.clone(), handle.cancels[0].clone());
        let (tx, seen) = std::sync::mpsc::channel();
        handle.completion_stop.store(true, Ordering::SeqCst);
        let watcher = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let stopped = || stop.load(Ordering::SeqCst) && cancel.load(Ordering::SeqCst);
            while !stopped() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            tx.send(stopped()).unwrap();
        });
        let real = handle.completion_handle.replace(watcher).unwrap();
        real.join().unwrap();

        let result = handle.join();

        assert!(seen.recv().unwrap(), "the monitor waited before the stop");
        assert_eq!(
            result.reason,
            CompletionReason::TokenLimitReached { used: 0, limit: 0 }
        );
    }

    /// The runtime limit passes during the wait that also ends the idle time:
    /// it is a hard limit and beats a proposal that has its quorum.
    #[test]
    fn the_runtime_limit_beats_a_quorum_at_the_idle_limit() {
        let agent = |turns| Agent::builder(Arc::new(FakeLlm::new(turns))).build();
        let step = |tool: &str, args: Value| vec![Chunk::tool(0, "t", tool, &args.to_string())];
        let done = || vec![Chunk::text("done")];
        let vote = json!({"proposal_id": "msg-2", "approve": true});
        let mut handle = SwarmBuilder::new("deadline")
            .agent(
                "a",
                agent(vec![
                    step("swarm_propose", json!({"proposal": "x"})),
                    done(),
                ]),
            )
            .agent("b", agent(vec![step("swarm_vote", vote), done()]))
            .agent("c", agent(vec![done()]))
            .connect_bidirectional("a", "b")
            .connect_bidirectional("a", "c")
            .completion(CompletionPolicy::Consensus {
                required_approvals: 1,
            })
            .vote_window(Duration::from_secs(60))
            .max_idle(Duration::from_millis(50))
            .build()
            .unwrap()
            .start()
            .unwrap();
        let events = handle.events();
        handle.send_initial("a", "Propose.").unwrap();
        let mut turns = 0;
        while turns < 3 {
            let event = events.recv_timeout(Duration::from_secs(10)).unwrap();
            turns += usize::from(matches!(event, SwarmEvent::TurnCompleted { .. }));
        }
        // The first wait of the monitor takes 100 ms: both limits are due then.
        handle.deadline = Some(Instant::now() + Duration::from_millis(50));
        let result = handle.join();
        assert_eq!(result.proposals[0].approvals, ["b"]);
        assert_eq!(result.reason, CompletionReason::MaxRuntimeReached);
    }

    #[test]
    fn actor_panic_is_detected_before_a_queued_completion() {
        let mut tools = ToolRegistry::new();
        tools.add("fail", "", json!({}), |_| panic!("actor crashed"));
        let llm = FakeLlm::new(vec![vec![Chunk::tool(0, "a", "fail", "{}")]]);
        let agent = Agent::builder(Arc::new(llm)).tools(tools).build();
        let handle = SwarmBuilder::new("busy")
            .agent("worker", agent)
            .build()
            .unwrap()
            .start()
            .unwrap();
        handle.send_initial("worker", "run").unwrap();

        // Wait for the actual crash, then queue a terminal event. The monitor
        // cannot reach a receive timeout before consuming that event.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.handles[0].1.is_finished() {
            assert!(Instant::now() < deadline, "worker did not exit");
            std::thread::yield_now();
        }
        handle.swarm_bus.publish(SwarmEvent::SwarmCompleted {
            reason: CompletionReason::Idle,
        });
        assert_eq!(
            handle.join().reason,
            CompletionReason::ActorFailure {
                agent: "worker".into(),
                error: "actor crashed".into(),
            }
        );
    }

    fn consensus_with_running_tool() -> SwarmHandle {
        let run = agentkit::RunHandle::new();
        let member = run.clone();
        let (started, ready) = std::sync::mpsc::channel();
        let mut tools = ToolRegistry::new();
        tools.add("wait", "", json!({}), move |_| {
            let cancel = member.cancel().unwrap();
            started.send(()).unwrap();
            let limit = Instant::now() + Duration::from_secs(5);
            while !cancel.load(Ordering::SeqCst) && Instant::now() < limit {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok("done".into())
        });
        let llm = FakeLlm::new(vec![
            vec![Chunk::tool(0, "p", "swarm_propose", r#"{"proposal":"ok"}"#)],
            vec![Chunk::tool(0, "w", "wait", "{}")],
            vec![Chunk::text("done")],
        ]);
        let agent = Agent::builder(Arc::new(llm))
            .tools(tools)
            .run_handle(run)
            .build();
        let handle = SwarmBuilder::new("grace")
            .agent("worker", agent)
            .completion(CompletionPolicy::Consensus {
                required_approvals: 0,
            })
            .build()
            .unwrap()
            .start()
            .unwrap();
        handle.send_initial("worker", "run").unwrap();
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        handle
    }

    #[test]
    fn cancellation_interrupts_a_turn_after_consensus() {
        let handle = consensus_with_running_tool();
        let events = handle.events();
        let completed = handle.completed.clone();
        let cancel = new_cancel();
        let signal = cancel.clone();
        let join = std::thread::spawn(move || handle.join_with_cancel(&cancel));

        // Wait until the monitor has accepted consensus. A cancellation
        // before that point only tests the regular monitor loop.
        let limit = Instant::now() + Duration::from_secs(5);
        while !completed.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit, "consensus was never reached");
            std::thread::sleep(Duration::from_millis(5));
        }
        signal.store(true, Ordering::SeqCst);
        let result = join.join().unwrap();
        assert_eq!(result.reason, CompletionReason::Stopped);
        assert_eq!(result.turns.get("worker"), Some(&1));
        let stopped = |e| matches!(e, SwarmEvent::TurnCompleted { success: false, .. });
        assert!(events.try_iter().any(stopped));
    }

    #[test]
    fn grace_period_cannot_extend_the_runtime_limit() {
        let mut handle = consensus_with_running_tool();
        handle.deadline = Some(Instant::now() + Duration::from_millis(250));
        let result = handle.join();
        assert_eq!(result.reason, CompletionReason::MaxRuntimeReached);
        assert_eq!(result.turns.get("worker"), Some(&1));
    }
}
