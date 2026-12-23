//! Routing: checks the sender and hands each event to the thread of its chat.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;

use crate::agent::AgentCommand;
use crate::channel::{Channel, Inbound};
use crate::chat::{Chat, Event, Spawn};

/// Who may use the gateway: both the person and the chat must be listed.
#[derive(Debug)]
pub struct Access {
    pub users: HashSet<String>,
    /// Chat ID → working directory.
    pub chats: HashMap<String, PathBuf>,
}

/// Enough to find the own ID in the log; a flood of strangers must not grow it.
const MAX_REPORTED: usize = 50;

/// Serves the channel until it fails for good. The directory `sessions` keeps
/// which session belongs to which chat, so that a restart continues them.
pub fn run(
    channel: Arc<dyn Channel>,
    access: Access,
    agent: AgentCommand,
    sessions: PathBuf,
) -> Result<(), String> {
    let spawn: Spawn = Arc::new(move |workspace, run, events| agent.start(workspace, run, events));
    let mut router = Router::new(channel.clone(), access, spawn, sessions);
    channel.receive(&mut |inbound| router.route(inbound))
}

struct Router {
    channel: Arc<dyn Channel>,
    access: Access,
    spawn: Spawn,
    sessions: PathBuf,
    chats: HashMap<String, Sender<Event>>,
    reported: HashSet<(String, String)>,
}

impl Router {
    fn new(channel: Arc<dyn Channel>, access: Access, spawn: Spawn, sessions: PathBuf) -> Self {
        Router {
            channel,
            access,
            spawn,
            sessions,
            chats: HashMap::new(),
            reported: HashSet::new(),
        }
    }

    fn route(&mut self, inbound: Inbound) {
        let Inbound {
            chat,
            sender,
            event,
        } = inbound;
        let workspace = self.access.chats.get(&chat);
        let Some(workspace) = workspace.filter(|_| self.access.users.contains(&sender)) else {
            self.report(sender, chat);
            return;
        };
        let start = || {
            let (tx, rx) = channel();
            let chat = Chat::new(
                self.channel.clone(),
                chat.clone(),
                workspace.clone(),
                self.spawn.clone(),
                tx.clone(),
                // Only listed chats get here, so the ID is one of the owner.
                self.sessions.join(self.channel.name()).join(&chat),
            );
            std::thread::spawn(move || chat.run(rx));
            tx
        };
        let thread = self.chats.entry(chat.clone()).or_insert_with(start);
        // A chat thread only ends by a panic. Then the chat starts over.
        if let Err(lost) = thread.send(Event::User(event)) {
            *thread = start();
            let _ = thread.send(lost.0);
        }
    }

    /// Strangers get no answer: it would confirm that the bot is in use. The
    /// log line tells the owner which IDs to configure.
    fn report(&mut self, sender: String, chat: String) {
        if self.reported.len() < MAX_REPORTED
            && self.reported.insert((sender.clone(), chat.clone()))
        {
            eprintln!(
                "[gateway] {}: ignored user {sender} in chat {chat} (not configured)",
                self.channel.name()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::InboundEvent;
    use crate::chat::tests::{FakeChannel, TempDir};

    #[test]
    fn only_a_listed_person_in_a_listed_chat_reaches_an_agent() {
        let ws = TempDir::new("route");
        let (started, starts) = channel();
        let spawn: Spawn = Arc::new(move |_, _, _| {
            started.send(()).unwrap();
            Err("no agent in this test".into())
        });
        let access = Access {
            users: ["me".to_string()].into(),
            chats: [("home".to_string(), ws.0.clone())].into(),
        };
        let fake = Arc::new(FakeChannel::default());
        let mut router = Router::new(fake.clone(), access, spawn, ws.0.join("sessions"));
        let events = [
            InboundEvent::Message {
                text: "hi".into(),
                files: vec![],
            },
            InboundEvent::Click {
                message: "1".into(),
                option: 0,
            },
        ];
        for (sender, chat) in [("stranger", "home"), ("me", "elsewhere")] {
            for event in events.clone() {
                router.route(Inbound {
                    chat: chat.into(),
                    sender: sender.into(),
                    event,
                });
            }
        }
        assert!(router.chats.is_empty(), "no thread for strangers");
        assert_eq!(router.reported.len(), 2, "each pair is logged once");

        router.route(Inbound {
            chat: "home".into(),
            sender: "me".into(),
            event: events[0].clone(),
        });
        starts
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the listed person starts an agent");
    }
}
