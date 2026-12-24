//! What the chat does if a message cannot be sent.

use super::*;
use std::sync::Mutex;

/// Records what arrives with its style. The next `failures` calls fail.
#[derive(Default)]
struct Flaky {
    failures: Mutex<usize>,
    log: Mutex<Vec<(String, Style)>>,
}

impl Flaky {
    fn fail(&self, count: usize) {
        *self.failures.lock().unwrap() = count;
    }

    fn take(&self) -> Vec<(String, Style)> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
}

impl Channel for Flaky {
    fn name(&self) -> &str {
        "flaky"
    }

    fn receive(&self, _: &mut dyn FnMut(crate::Inbound)) -> Result<(), String> {
        Ok(())
    }

    fn send(&self, _: &str, message: Outbound) -> Result<String, String> {
        let mut failures = self.failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return Err("offline".into());
        }
        let mut log = self.log.lock().unwrap();
        log.push((message.text.to_string(), message.style));
        Ok(log.len().to_string())
    }

    fn edit(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }

    fn typing(&self, _: &str) {}

    fn download(&self, _: &FileRef) -> Result<Vec<u8>, String> {
        Err("not available".into())
    }

    fn upload(&self, _: &str, _: &str, _: &[u8]) -> Result<(), String> {
        Ok(())
    }

    fn upload_limit(&self) -> u64 {
        0
    }
}

/// A chat with a session and a running prompt with the ID 3.
fn running() -> (Chat, Arc<Flaky>) {
    let channel = Arc::new(Flaky::default());
    let spawn: Spawn = Arc::new(|_, _, _| Ok(Connection::new(std::io::sink())));
    let (events, _) = std::sync::mpsc::channel();
    let file = std::env::temp_dir().join("agentkit_gateway_no_such_session");
    let workspace = std::env::temp_dir();
    let mut chat = Chat::new(channel.clone(), "c".into(), workspace, spawn, events, file);
    user(&mut chat, "go");
    agent(&mut chat, json!({"id": 1, "result": {}}));
    agent(&mut chat, json!({"id": 2, "result": {"sessionId": "s"}}));
    channel.take();
    (chat, channel)
}

fn user(chat: &mut Chat, text: &str) {
    chat.handle(Event::User(InboundEvent::Message {
        text: text.into(),
        files: Vec::new(),
    }));
}

fn agent(chat: &mut Chat, message: Value) {
    chat.handle(Event::Agent(chat.run_number, message));
}

fn ask_about_plan(chat: &mut Chat, plan: &str) {
    agent(
        chat,
        json!({"id": 70, "method": "session/request_permission", "params": {
            "toolCall": {"title": "Go?", "content": [{"content": {"text": plan}}]},
            "options": [{"optionId": "yes", "name": "Yes"}]}}),
    );
}

/// The buttons allow what the plan says, so nothing of it may be hidden.
#[test]
fn a_plan_to_approve_is_plain_text() {
    let (mut chat, channel) = running();
    let plan = "a: run it\n```rm -rf build```";
    ask_about_plan(&mut chat, plan);
    assert_eq!(channel.take()[0], (plan.to_string(), Style::Plain));
    assert_eq!(chat.questions.len(), 1);
}

#[test]
fn a_plan_that_was_not_shown_cannot_be_approved() {
    let (mut chat, channel) = running();
    channel.fail(1);
    ask_about_plan(&mut chat, "1. delete the production database");
    assert!(chat.questions.is_empty());
    let shown = channel.take();
    assert!(!shown.iter().any(|(text, _)| text == "Go?"), "{shown:?}");
}

#[test]
fn hidden_characters_are_visible_in_what_is_approved() {
    let (mut chat, channel) = running();
    ask_about_plan(
        &mut chat,
        "run report.\u{202e}txt.exe\u{202c}\n\tthen \u{1b}[2Jäö",
    );
    let shown = channel.take()[0].0.clone();
    assert_eq!(
        shown,
        "run report.\\u{202e}txt.exe\\u{202c}\n\tthen \\u{1b}[2Jäö"
    );
}

/// The text of an answer that could not be sent, and a question nobody saw.
#[test]
fn what_was_not_sent_follows_with_the_next_message() {
    let (mut chat, channel) = running();
    channel.fail(2);
    ask_about_plan(&mut chat, "1. do it");
    let answer = json!({"sessionUpdate": "agent_message_chunk", "content": {"text": "It is 42."}});
    agent(
        &mut chat,
        json!({"method": "session/update", "params": {"update": answer}}),
    );
    agent(
        &mut chat,
        json!({"id": 3, "result": {"stopReason": "end_turn"}}),
    );
    assert!(channel.take().is_empty());

    user(&mut chat, "/get");
    let shown: Vec<String> = channel.take().into_iter().map(|(text, _)| text).collect();
    assert!(shown[0].starts_with("⚠ Denied") && shown[0].ends_with("Go?"));
    assert_eq!(shown[1..], ["It is 42.", "Usage: /get PATH"]);

    // A text that failed again stays, but not forever.
    channel.fail(1);
    chat.send("refused", Style::Plain);
    for attempt in 2..=MAX_ATTEMPTS {
        assert_eq!(chat.unsent.len(), 1, "{attempt}");
        channel.fail(1);
        user(&mut chat, "/get");
        assert_eq!(channel.take().len(), 1, "{attempt}");
    }
    assert!(chat.unsent.is_empty());
}
