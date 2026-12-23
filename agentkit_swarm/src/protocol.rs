//! What a member is told about working in the swarm, for every completion rule
//! without a vote. (The voting protocol is `MEMBER_PROTOCOL` in
//! [`crate::dynamic`].) Written for any kind of problem, not only for code.

use crate::completion::CompletionPolicy;
use crate::spec::{next_hop, Geprueft, Shape};
use serde_json::Value;

/// Characters of all parts together. The agent that started the swarm keeps
/// little more of a tool result and cuts out the middle of a longer one.
pub(crate) const RESULT_CHARS: usize = 12_000;

const INTRO: &str = "You are a member of a swarm of agents that solves one task together. \
Messages reach you in the format [SWARM MESSAGE].";

const TALK: &str = "Talking to the others:\n\
- swarm_peers: who you can talk to directly\n\
- swarm_send: a message to one neighbour; the answer arrives later as a new message\n\
- swarm_reply: answers the sender of the message you are working on\n\
- swarm_broadcast: a message to all neighbours\n\
To wait for an answer, end your turn. Messages from 'runtime' have no sender to reply to. Send \
short results with their evidence, not raw material: what you send fills the context of others.";

/// Also used by a voting swarm that asked for a board.
pub(crate) const BOARD: &str = "The swarm shares a board:\n\
- board_read: all tasks, findings and questions with status and owner\n\
- board_add: post a task, a finding others need, or an open question\n\
- board_claim: take an open task, so that nobody does it twice\n\
- board_update: finish your task with its result, give it back, or answer a question\n\
Post what others need as short entries. What is on the board survives even if the swarm ends \
without a result.";

/// For a member with a working copy ([`crate::copies`]).
pub(crate) const WORKING_COPY: &str =
    "WORKING COPY: you work in a copy of the workspace that only \
you see. Read and write files as usual. It is not a Git repository: Git commands do not work, and \
files that Git ignores (build output, .env) are missing at the start and are not taken over at \
the end, so never put a result there. The others do not see your file \
changes, so tell them what they need to know. At the end all changes are merged; stay within the \
files of your own part, otherwise they conflict.";

pub(crate) const GENERIC_MEMBER: &str = "Do your part of the task thoroughly and briefly. Deliver \
a compact summary of your results with their evidence, not a collection of raw material.";

/// Protocol of a member under a rule without a vote.
pub(crate) fn protocol(plan: &Geprueft, id: &str, can_split: bool) -> String {
    let mut parts = vec![INTRO.to_string()];
    if plan.policy != CompletionPolicy::Collect {
        parts.push(TALK.to_string());
    }
    if plan.board {
        parts.push(BOARD.to_string());
    }
    parts.push(match &plan.policy {
        CompletionPolicy::Decider { agent } if agent == id => decider(plan.shape).to_string(),
        CompletionPolicy::Decider { agent } => {
            let next = next_hop(&plan.edges, id, agent).unwrap_or_else(|| agent.clone());
            let mut text = format!(
                "HOW IT ENDS: '{agent}' submits the result of the swarm. When your part is done, \
                 pass it on with swarm_send to '{next}', complete enough to work with, and end \
                 your turn. What you do not pass on is lost."
            );
            if plan.shape == Shape::Pool {
                text.push_str(
                    " Tasks are the exception: finish them with board_update and their result; \
                     no extra message is needed.",
                );
            }
            text
        }
        _ => format!(
            "HOW IT ENDS: you work on your part alone. The final answer of this turn IS your \
             part of the result, so write it complete and self-contained, in at most {} \
             characters: anything beyond is cut. If you could not finish something, say so in it.",
            RESULT_CHARS / plan.ids.len()
        ),
    });
    if can_split {
        parts.push(
            "SPLITTING: if your part is still too large for one agent, you may split it with the \
             tool 'swarm'. You then get the parts back and combine them into your answer. Do a \
             part of normal size yourself: every further agent costs time and tokens."
                .to_string(),
        );
    }
    parts.join("\n\n")
}

fn decider(shape: Shape) -> &'static str {
    match shape {
        Shape::Pool => {
            "HOW IT ENDS: you lead this swarm. Split the task into independent tasks and post \
             each with board_add, kind 'task', clear enough that another member can do it without \
             asking. Then end your turn; the other members work through them. You get a message \
             once all are finished. Read the results with board_read, post further tasks if \
             something is missing, and otherwise call swarm_submit with the COMPLETE result of \
             the whole task. Say openly which tasks failed. Only the submitted text is returned."
        }
        _ => {
            "HOW IT ENDS: you submit the result of the swarm with swarm_submit. There is no vote, \
             so you are responsible for the check: is the whole task covered, is every claim \
             supported? If something is missing or wrong, ask for it with swarm_send and end your \
             turn; the answer arrives as a new message. Only the submitted text is returned, so \
             it must be complete. It ends the swarm at once."
        }
    }
}

/// The expected shape of the overall result, or nothing.
pub(crate) fn result_shape(schema: Option<&Value>, collects: bool) -> String {
    let text = match schema {
        None => return String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()),
    };
    if text.trim().is_empty() {
        return String::new();
    }
    let duty = if collects {
        "Your part must supply what belongs to it"
    } else {
        "Whoever submits it must fill it in completely"
    };
    format!("\n\nThe overall result has this shape. {duty}:\n{text}")
}
