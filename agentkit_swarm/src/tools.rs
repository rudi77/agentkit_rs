//! Die Schwarm-Tools — die einzige Sicht des Modells auf den Schwarm.
//!
//! The [`crate::AgentActorRef`]s are inside the tool closures. A member gets
//! only the tools it can use: `swarm_peers`, `swarm_send`, `swarm_reply` and
//! `swarm_broadcast` to talk, `swarm_propose` and `swarm_vote` where members
//! vote, `swarm_submit` if it decides, `board_*` with a board. Alle Sendepfade sind fire-and-forget:
//! das Tool liefert sofort ein Status-JSON (weiche Fehler als Werte), die
//! Antwort des Empfängers kommt später als neue Nachricht in der eigenen
//! Mailbox an. `from` setzt immer die Closure — das Modell kann sich nicht
//! als anderer Agent ausgeben.

use crate::agent_actor::SwarmToolContext;
use crate::board::{Board, BoardEntry, EntryKind};
use crate::completion::CompletionPolicy;
use crate::directory::sorted_peer_ids;
use crate::message::{DeliveryResult, MessageKind, Recipient};
use crate::runtime::{shortened, MAX_DESCRIPTION_CHARS};
use agentkit::ToolRegistry;
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[derive(Deserialize)]
struct SendArgs {
    to: String,
    content: String,
    kind: Option<MessageKind>,
    correlation_id: Option<String>,
}

#[derive(Deserialize)]
struct ReplyArgs {
    content: String,
    kind: Option<MessageKind>,
}

#[derive(Deserialize)]
struct BroadcastArgs {
    content: String,
    kind: Option<MessageKind>,
}

#[derive(Deserialize)]
struct ProposeArgs {
    proposal: String,
}

#[derive(Deserialize)]
struct VoteArgs {
    proposal_id: String,
    approve: bool,
    comment: Option<String>,
}

/// Was ein Mitglied wissen muss, wenn seine Zustellung am Nachrichtenlimit
/// scheitert: der Schwarm ist damit NICHT tot — nur weitere Sends sind es.
/// Abschließen geht weiterhin, `swarm_propose`/`swarm_vote` sind budgetfrei.
const LIMIT_HINWEIS: &str = "Das Nachrichtenlimit ist erschöpft — weitere Sends kommen nicht \
mehr an. Schließe jetzt mit swarm_propose ab (Vorschläge und Stimmen zählen nicht gegen das \
Limit).";

/// Obergrenze der Abschluss-Vorschläge JE MITGLIED.
///
/// Vorschläge und Ablehnungen sind budgetfrei (der Abschluss darf nicht am
/// Nachrichtenlimit scheitern) und setzen den Hop-Zähler zurück. Ohne eigene
/// Grenze konnten zwei Mitglieder deshalb beliebig lange "Vorschlag —
/// Ablehnung — neuer Vorschlag" spielen: kein Budget, keine Kettenlänge und
/// (ohne `max_runtime`) keine Laufzeit hielt das auf, und der Leerlauf-Schutz
/// greift nicht, solange Events kommen. Bewusst weit über allem, was ein
/// arbeitender Schwarm braucht — beobachtet sind eine bis drei Runden.
pub const MAX_PROPOSALS_PER_AGENT: usize = 20;

/// Das Status-JSON eines Sendepfads. Am Limit kommt der Handlungshinweis dazu —
/// ein blankes `limit_erreicht` würde das Modell sonst zum Aufgeben verleiten.
fn zustell_status(
    ctx: &SwarmToolContext,
    result: DeliveryResult,
    nachricht_id: &str,
    empfaenger: &str,
) -> String {
    let mut out = json!({
        "status": result.status_str(),
        "nachricht_id": nachricht_id,
        "empfaenger": empfaenger,
        "retryable": result.retryable(),
    });
    if result == DeliveryResult::LimitReached {
        out["hinweis"] = json!(limit_hint(ctx));
    }
    out.to_string()
}

/// [`LIMIT_HINWEIS`] for the member's completion rule.
fn limit_hint(ctx: &SwarmToolContext) -> &'static str {
    if ctx.policy.is_vote() {
        LIMIT_HINWEIS
    } else if ctx.decides() {
        "The message budget is used up; further sends do not arrive. Submit the result now with \
         swarm_submit, which is free of the budget."
    } else {
        "The message budget is used up; further sends do not arrive. End your turn; the deciding \
         member finishes with what it has."
    }
}

/// Registers the swarm tools in the registry of a built agent, in phase 1 of
/// the start, before the agent moves into its actor thread.
///
/// A member only gets what it can use: the tools for talking only where the
/// members are connected (a collecting swarm never is), and only the tools of
/// its completion rule.
pub(crate) fn register_swarm_tools(tools: &mut ToolRegistry, ctx: Arc<SwarmToolContext>) {
    if let Some(board) = &ctx.board {
        register_board_tools(tools, ctx.clone(), board.clone());
    }
    match &ctx.policy {
        CompletionPolicy::Consensus { .. } => {
            register_talk_tools(tools, ctx.clone());
            register_vote_tools(tools, ctx);
        }
        CompletionPolicy::Decider { .. } => {
            register_talk_tools(tools, ctx.clone());
            if ctx.decides() {
                register_submit_tool(tools, ctx);
            }
        }
        CompletionPolicy::Collect => {}
    }
}

fn register_talk_tools(tools: &mut ToolRegistry, ctx: Arc<SwarmToolContext>) {
    let kind_schema = json!({
        "type": "string",
        "enum": ["task", "request", "information", "observation", "critique"],
        "description": "Art der Nachricht (Standard: information)."
    });

    // ------------------------------------------------------------ swarm_peers
    let c = ctx.clone();
    tools.add_typed(
        "swarm_peers",
        "Listet die Schwarm-Agenten auf, mit denen du direkt kommunizieren kannst.",
        json!({"type": "object", "properties": {}}),
        move |_: serde_json::Value| {
            let plain = json!({ "peers": sorted_peer_ids(&c.peers) });
            // The framework cuts longer results in the middle, which would leave
            // broken JSON: with many neighbours, each description gets shorter.
            let mut limits = [MAX_DESCRIPTION_CHARS, 80, 40, 20].into_iter();
            let described = limits.find_map(|limit| {
                let texts = c.descriptions.iter();
                let texts: BTreeMap<_, _> =
                    texts.map(|(id, t)| (id, shortened(t, limit))).collect();
                let mut out = plain.clone();
                out["descriptions"] = json!(texts);
                Some(out.to_string()).filter(|s| s.chars().count() <= 15_000)
            });
            match described {
                Some(out) if !c.descriptions.is_empty() => out,
                _ => plain.to_string(),
            }
        },
    );

    // ------------------------------------------------------------- swarm_send
    let c = ctx.clone();
    tools.add_typed(
        "swarm_send",
        "Sendet eine Nachricht an einen benachbarten Schwarm-Agenten (fire-and-forget). \
         Die Antwort des Empfängers trifft später als neue Nachricht bei dir ein.",
        json!({
            "type": "object",
            "properties": {
                "to": {"type": "string", "description": "ID des Empfänger-Agenten (siehe swarm_peers)."},
                "content": {"type": "string", "description": "Inhalt der Nachricht."},
                "kind": kind_schema,
                "correlation_id": {"type": "string", "description": "Optionaler fachlicher Faden."}
            },
            "required": ["to", "content"]
        }),
        move |args: SendArgs| {
            let hop = c.next_hop_count();
            if hop > c.max_hops {
                return json!({"status": "max_hops_erreicht", "empfaenger": args.to}).to_string();
            }
            let Some(target) = c.peers.get(&args.to) else {
                return json!({
                    "status": DeliveryResult::NotAllowed.status_str(),
                    "empfaenger": args.to,
                    "erreichbar": sorted_peer_ids(&c.peers),
                })
                .to_string();
            };
            let message = c.new_message(
                Recipient::Agent(args.to.clone()),
                message_kind(args.kind, MessageKind::Information),
                args.content,
                None,
                args.correlation_id,
                hop,
            );
            let id = message.id.clone();
            let result = c.deliver(target, message);
            zustell_status(&c, result, &id, &args.to)
        },
    );

    // ------------------------------------------------------------ swarm_reply
    let c = ctx.clone();
    tools.add_typed(
        "swarm_reply",
        "Antwortet dem Absender der Nachricht, die du gerade bearbeitest (fire-and-forget).",
        json!({
            "type": "object",
            "properties": {
                "content": {"type": "string", "description": "Inhalt der Antwort."},
                "kind": {"type": "string", "enum": ["reply", "information", "observation", "critique"],
                          "description": "Art der Antwort (Standard: reply)."}
            },
            "required": ["content"]
        }),
        move |args: ReplyArgs| {
            let Some(incoming) = c.current.lock().unwrap().clone() else {
                return json!({"status": "keine_aktuelle_nachricht"}).to_string();
            };
            let hop = incoming.hop_count + 1;
            if hop > c.max_hops {
                return json!({"status": "max_hops_erreicht", "empfaenger": incoming.from})
                    .to_string();
            }
            // Die Initialaufgabe kommt von der Laufzeit, nicht von einem Agenten —
            // es gibt buchstäblich niemanden, dem man antworten könnte. Ein blankes
            // `nicht_erlaubt` wäre hier irreführend: das Mitglied hat nichts falsch
            // gemacht, es braucht nur den anderen Weg (Nachbarn bzw. Abschluss).
            if incoming.from == crate::RUNTIME_SENDER {
                if !c.policy.is_vote() {
                    return json!({
                        "status": "initialaufgabe_ohne_absender",
                        "hinweis": "This message comes from the runtime, so there is nobody to \
                                    reply to. Do what it asks for and talk to your neighbours \
                                    with swarm_send.",
                        "erreichbar": sorted_peer_ids(&c.peers),
                    })
                    .to_string();
                }
                return json!({
                    "status": "initialaufgabe_ohne_absender",
                    "hinweis": "Diese Nachricht ist die Initialaufgabe des Schwarms und kommt \
                                von der Laufzeit — es gibt keinen Absender, dem du antworten \
                                könntest. Arbeite sie ab, verteile Teilaufgaben mit swarm_send \
                                bzw. swarm_broadcast an deine Nachbarn und schließe am Ende mit \
                                swarm_propose ab.",
                    "erreichbar": sorted_peer_ids(&c.peers),
                })
                .to_string();
            }
            let Some(target) = c.peers.get(&incoming.from) else {
                return json!({
                    "status": DeliveryResult::NotAllowed.status_str(),
                    "empfaenger": incoming.from,
                    "erreichbar": sorted_peer_ids(&c.peers),
                })
                .to_string();
            };
            let message = c.new_message(
                Recipient::Agent(incoming.from.clone()),
                message_kind(args.kind, MessageKind::Reply),
                args.content,
                Some(incoming.id.clone()),
                incoming.correlation_id.clone().or(Some(incoming.id.clone())),
                hop,
            );
            let id = message.id.clone();
            let result = c.deliver(target, message);
            zustell_status(&c, result, &id, &incoming.from)
        },
    );

    // -------------------------------------------------------- swarm_broadcast
    let c = ctx.clone();
    tools.add_typed(
        "swarm_broadcast",
        "Sendet eine Nachricht an ALLE direkt erreichbaren Schwarm-Agenten (fire-and-forget). \
         Jede Zustellung zählt gegen das Nachrichtenlimit.",
        json!({
            "type": "object",
            "properties": {
                "content": {"type": "string", "description": "Inhalt der Nachricht."},
                "kind": kind_schema,
            },
            "required": ["content"]
        }),
        move |args: BroadcastArgs| {
            let hop = c.next_hop_count();
            if hop > c.max_hops {
                return json!({"status": "max_hops_erreicht"}).to_string();
            }
            let kind = message_kind(args.kind, MessageKind::Information);
            let message = c.new_message(Recipient::Broadcast, kind, args.content, None, None, hop);
            let mut statuses = serde_json::Map::new();
            let mut am_limit = false;
            for peer_id in sorted_peer_ids(&c.peers) {
                let result = c.deliver(&c.peers[&peer_id], message.clone());
                am_limit |= result == DeliveryResult::LimitReached;
                statuses.insert(peer_id, json!(result.status_str()));
            }
            let mut out = json!({"nachricht_id": message.id, "zustellungen": statuses});
            if am_limit {
                out["hinweis"] = json!(limit_hint(&c));
            }
            out.to_string()
        },
    );
}

fn register_vote_tools(tools: &mut ToolRegistry, ctx: Arc<SwarmToolContext>) {
    // ---------------------------------------------------------- swarm_propose
    let c = ctx.clone();
    tools.add_typed(
        "swarm_propose",
        "Schlägt vor, den Schwarm-Auftrag als erledigt abzuschließen. Der Vorschlag geht an \
         alle erreichbaren Agenten; sie stimmen mit swarm_vote ab. Merke dir die vorschlag_id.",
        json!({
            "type": "object",
            "properties": {
                "proposal": {"type": "string", "description": "Der Abschluss-Vorschlag (z. B. das Ergebnis)."}
            },
            "required": ["proposal"]
        }),
        move |args: ProposeArgs| {
            if c.proposals_made.fetch_add(1, Ordering::SeqCst) >= MAX_PROPOSALS_PER_AGENT {
                return json!({
                    "status": "vorschlagslimit_erreicht",
                    "hinweis": format!(
                        "Du hast bereits {MAX_PROPOSALS_PER_AGENT} Abschluss-Vorschläge \
                         eingereicht — weitere werden nicht mehr angenommen. Prüfe die \
                         vorliegenden Vorschläge der anderen Mitglieder und stimme mit \
                         swarm_vote über einen davon ab."
                    ),
                })
                .to_string();
            }
            let message = c.new_message(
                Recipient::Broadcast,
                MessageKind::Proposal,
                args.proposal,
                None,
                None,
                0,
            );
            // Der CompletionActor bekommt das Original (budgetfrei — der
            // Abschluss darf nicht am erschöpften Limit scheitern) …
            if c.completion_tx.try_send(message.clone()).is_err() {
                return json!({"status": "completion_nicht_erreichbar"}).to_string();
            }
            c.swarm_bus.publish(crate::SwarmEvent::ProposalCreated {
                message: message.clone(),
            });
            // Den eigenen Vorschlag merken — daran erkennt `swarm_vote` eine
            // Stimme auf den eigenen Vorschlag.
            c.gesehene_vorschlaege
                .lock()
                .unwrap()
                .insert(message.id.clone(), c.self_id.clone());
            // … und die Peers ihre Kopien ebenfalls budgetfrei: nur wer einen
            // Vorschlag sieht, kann über ihn abstimmen. Würde das Nachrichten-
            // limit die Kopien schlucken, wäre der Abschluss genau am Limit
            // unmöglich — also dort, wo er am dringendsten gebraucht wird.
            let mut statuses = serde_json::Map::new();
            for peer_id in sorted_peer_ids(&c.peers) {
                let result = c.deliver_free(&c.peers[&peer_id], message.clone());
                statuses.insert(peer_id, json!(result.status_str()));
            }
            json!({
                "status": "eingereicht",
                "vorschlag_id": message.id,
                "zustellungen": statuses,
            })
            .to_string()
        },
    );

    // ------------------------------------------------------------- swarm_vote
    let c = ctx;
    tools.add_typed(
        "swarm_vote",
        "Votes on another member's completion proposal (proposal_id = the id of the proposal \
         message). You cannot vote on your own proposal. Until the swarm has decided, a new \
         vote on the same proposal replaces your earlier one: approve=false withdraws an \
         earlier approval.",
        json!({
            "type": "object",
            "properties": {
                "proposal_id": {"type": "string", "description": "ID des Vorschlags (msg-…)."},
                "approve": {"type": "boolean", "description": "true = Zustimmung, false = Ablehnung."},
                "comment": {"type": "string", "description": "Optionale Begründung."}
            },
            "required": ["proposal_id", "approve"]
        }),
        move |args: VoteArgs| {
            // Über den eigenen Vorschlag stimmt man nicht ab: der Vorschlagende
            // öffnete sonst das Quorum selbst, ohne dass irgendjemand geprüft
            // hat. Weicher Fehler MIT dem Weg, der stattdessen funktioniert —
            // ein blankes "nicht erlaubt" ließe das Modell ratlos zurück.
            let eigener = c
                .gesehene_vorschlaege
                .lock()
                .unwrap()
                .get(&args.proposal_id)
                .is_some_and(|urheber| urheber == &c.self_id);
            if eigener {
                return json!({
                    "status": "eigener_vorschlag",
                    "vorschlag_id": args.proposal_id,
                    "hinweis": "Das ist dein eigener Vorschlag — über ihn stimmen nur die \
                                anderen Mitglieder ab, deine Stimme zählt hier nicht. Liegt ein \
                                Vorschlag eines anderen Mitglieds vor, prüfe ihn und stimme mit \
                                swarm_vote über DESSEN vorschlag_id ab; sonst beende deinen Zug \
                                und warte auf die Stimmen der anderen.",
                })
                .to_string();
            }
            let content = json!({
                "zustimmung": args.approve,
                "kommentar": args.comment,
            })
            .to_string();
            let message = c.new_message(
                Recipient::Broadcast,
                MessageKind::Vote,
                content,
                None,
                Some(args.proposal_id.clone()),
                0,
            );
            // Votes gehen NUR an den CompletionActor und sind budgetfrei —
            // der Schwarm muss auch am Nachrichtenlimit noch abschließen können.
            if c.completion_tx.try_send(message.clone()).is_err() {
                return json!({"status": "completion_nicht_erreichbar"}).to_string();
            }
            c.swarm_bus
                .publish(crate::SwarmEvent::VoteSubmitted {
                    message: message.clone(),
                });

            // Eine ABLEHNUNG geht zusätzlich an den Urheber — sonst erfährt er
            // nie, dass und warum sein Vorschlag durchgefallen ist, und kann
            // nicht nachbessern. Der Vote selbst landet nur beim
            // CompletionActor; ohne diesen Rückkanal wäre die Protokollregel
            // "arbeite die Einwände ein" eine Anweisung zu etwas Unmöglichem.
            //
            // Nur Ablehnungen: eine Zustimmung erzeugt keine Arbeit, sie als
            // Nachricht zuzustellen wäre bloß Rauschen in fremden Kontexten.
            // Budgetfrei wie der Vote selbst — der Abschlusspfad muss auch am
            // erschöpften Limit funktionieren.
            // Die Status sind unterscheidbar, nicht bloß "hat nicht geklappt":
            // bei einer Zustimmung gibt es nichts zuzustellen, und ein Urheber
            // außer Reichweite ist etwas anderes als ein unbekannter. In einem
            // echten Lauf ging eine von zwei Ablehnungen so verloren — sichtbar
            // war das nur, weil der Status es benennt.
            let mut zurueck = json!("entfaellt");
            if !args.approve {
                let urheber = c
                    .gesehene_vorschlaege
                    .lock()
                    .unwrap()
                    .get(&args.proposal_id)
                    .cloned();
                zurueck = json!("urheber_unbekannt");
                // Nur die ERSTE Ablehnung eines Vorschlags weckt den Urheber:
                // der Einwand ist budgetfrei und setzt den Hop-Zähler zurück —
                // zwei Mitglieder, die einander wiederholt denselben Vorschlag
                // ablehnen, hielten sich sonst ohne jede Bremse wach. Die
                // Stimme selbst ist oben schon abgegeben.
                let erstmals = c
                    .rejected_proposals
                    .lock()
                    .unwrap()
                    .insert(args.proposal_id.clone());
                if !erstmals {
                    zurueck = json!("bereits_zugestellt");
                } else if let Some(urheber) = urheber {
                    zurueck = json!("kein_nachbar");
                    if let Some(target) = c.peers.get(&urheber) {
                        let einwand = c.new_message(
                            Recipient::Agent(urheber.clone()),
                            MessageKind::Critique,
                            format!(
                                "Dein Vorschlag {} wurde von mir ABGELEHNT.\n\
                                 Begründung: {}\n\n\
                                 Arbeite die Einwände ein und reiche mit swarm_propose einen \
                                 überarbeiteten Vorschlag ein.",
                                args.proposal_id,
                                args.comment.as_deref().unwrap_or("(ohne Begründung)")
                            ),
                            None,
                            Some(args.proposal_id.clone()),
                            0,
                        );
                        zurueck = json!(c.deliver_free(target, einwand).status_str());
                    }
                }
            }
            json!({
                "status": "abgegeben",
                "vorschlag_id": args.proposal_id,
                "einwand_an_urheber": zurueck,
            })
            .to_string()
        },
    );
    // A member's latest vote counts, so votes from one response (e.g. an
    // approval and its withdrawal) must reach the CompletionActor in call
    // order, not in the order parallel tool threads happen to finish.
    tools.declare_sequential("swarm_vote");
}

/// The kind a member asked for. Proposals and votes have tools of their own: as
/// a plain message they would ask for a vote nobody can cast.
fn message_kind(wanted: Option<MessageKind>, default: MessageKind) -> MessageKind {
    wanted
        .filter(|kind| !matches!(kind, MessageKind::Proposal | MessageKind::Vote))
        .unwrap_or(default)
}

#[derive(Deserialize)]
struct SubmitArgs {
    result: String,
}

fn register_submit_tool(tools: &mut ToolRegistry, c: Arc<SwarmToolContext>) {
    tools.add_typed(
        "swarm_submit",
        "Submits the result of the whole swarm and ends it. You are the only member with this \
         tool. Only this text is returned to the user, so it must be complete.",
        json!({
            "type": "object",
            "properties": {
                "result": {"type": "string", "description": "The complete result of the task."}
            },
            "required": ["result"]
        }),
        move |args: SubmitArgs| {
            if args.result.trim().is_empty() {
                return json!({"status": "empty", "hint": "Submit the complete result."})
                    .to_string();
            }
            let unfinished = c.board.as_ref().map_or(0, |b| b.unfinished_tasks());
            if c.task_pool && unfinished > 0 {
                return json!({
                    "status": "tasks_open",
                    "unfinished": unfinished,
                    "hint": "Tasks on the board are not finished yet. End your turn; you get a \
                             message once they are. Close a task you no longer need with \
                             board_update.",
                })
                .to_string();
            }
            let status = if c.submit(args.result) {
                "submitted"
            } else {
                "completion_nicht_erreichbar"
            };
            json!({ "status": status }).to_string()
        },
    );
    // After the board calls of the same response.
    tools.declare_sequential("swarm_submit");
}

#[derive(Deserialize)]
struct BoardReadArgs {
    id: Option<String>,
    from: Option<String>,
}

/// Characters of one `board_read`, below what the agent keeps of a result.
const BOARD_CHARS: usize = 12_000;

#[derive(Deserialize)]
struct BoardAddArgs {
    kind: EntryKind,
    text: String,
}

#[derive(Deserialize)]
struct BoardClaimArgs {
    id: Option<String>,
}

#[derive(Deserialize)]
struct BoardUpdateArgs {
    id: String,
    status: BoardUpdate,
    result: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum BoardUpdate {
    Done,
    Open,
}

/// One line about an entry without its text: `b-3 task (taken by a), by lead`.
pub(crate) fn entry_head(e: &BoardEntry) -> String {
    let name = |v: serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let owner = e.owner.as_ref().map(|o| format!(" by {o}"));
    format!(
        "{} {} ({}{}), from {}",
        e.id,
        name(json!(e.kind)),
        name(json!(e.status)),
        owner.unwrap_or_default(),
        e.author
    )
}

/// Tools of the shared board. The author comes from the context, as with
/// `swarm_send`: a member cannot post as somebody else.
fn register_board_tools(tools: &mut ToolRegistry, ctx: Arc<SwarmToolContext>, board: Arc<Board>) {
    let report = |ctx: &SwarmToolContext, changed: Result<BoardEntry, String>| match changed {
        Ok(entry) => {
            let out = json!({"status": "ok", "entry": entry}).to_string();
            ctx.publish_board(entry);
            out
        }
        Err(why) => json!({"status": "refused", "hint": why}).to_string(),
    };

    let (c, b) = (ctx.clone(), board.clone());
    tools.add_typed(
        "board_add",
        "Posts an entry on the board all members share: a task to be done, a finding others \
         need, or an open question. Keep it short; it is no place for whole documents.",
        json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "enum": ["task", "finding", "question"]},
                "text": {"type": "string"}
            },
            "required": ["kind", "text"]
        }),
        move |args: BoardAddArgs| report(&c, b.add(&c.self_id, args.kind, &args.text)),
    );

    let (c, b) = (ctx.clone(), board.clone());
    tools.add_typed(
        "board_read",
        "Shows the shared board: tasks with status and owner, findings, questions and results. A \
         long board comes with shortened texts and in pages: read on with 'from' set to the \
         'next' of the answer, and read one entry in full with 'id'.",
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "Only this entry (b-…), in full."},
                "from": {"type": "string", "description": "Start at this entry (b-…)."}
            }
        }),
        move |args: BoardReadArgs| {
            let given = |id: Option<String>| id.filter(|id| !id.trim().is_empty());
            // The revision first: a change in between is noted once more
            // rather than never.
            let (_, revision) = b.changes(&c.self_id, 0);
            let entries = b.entries();
            let unknown = |id: &str| {
                json!({"status": "refused", "hint": format!("there is no entry '{id}'")})
                    .to_string()
            };
            let at = |id: &str| entries.iter().position(|e| e.id == id.trim());
            if let Some(id) = given(args.id) {
                return match at(&id) {
                    Some(i) => json!({ "entries": [entries[i]] }).to_string(),
                    None => unknown(&id),
                };
            }
            let start = match given(args.from) {
                None => 0,
                Some(id) => match at(&id) {
                    Some(i) => i,
                    None => return unknown(&id),
                },
            };
            // Read is seen: no note about these changes in the next message.
            c.board_seen.fetch_max(revision, Ordering::SeqCst);
            crate::board::page(&entries[start..], BOARD_CHARS).to_string()
        },
    );

    let (c, b) = (ctx.clone(), board.clone());
    tools.add_typed(
        "board_claim",
        "Takes an open task from the board, so that nobody else works on it. Without 'id' you \
         get the oldest open task.",
        json!({
            "type": "object",
            "properties": {"id": {"type": "string", "description": "ID of the task (b-…)."}}
        }),
        move |args: BoardClaimArgs| report(&c, b.claim(&c.self_id, args.id.as_deref())),
    );

    let (c, b) = (ctx, board);
    tools.add_typed(
        "board_update",
        "Finishes a task you took (status 'done', with its result), gives it back ('open'; \
         you cannot take it again), or answers a question ('done', with the answer as result).",
        json!({
            "type": "object",
            "properties": {
                "id": {"type": "string", "description": "ID of the entry (b-…)."},
                "status": {"type": "string", "enum": ["done", "open"]},
                "result": {"type": "string", "description": "The result or the answer."}
            },
            "required": ["id", "status"]
        }),
        move |args: BoardUpdateArgs| {
            let done = matches!(args.status, BoardUpdate::Done);
            report(
                &c,
                b.update(&c.self_id, &args.id, done, args.result.as_deref()),
            )
        },
    );
    // Calls of one response take effect in their order.
    for tool in ["board_add", "board_read", "board_claim", "board_update"] {
        tools.declare_sequential(tool);
    }
}
