//! The chat against a scripted agent and a recording channel. No threads: the
//! test plays both sides, so every order of events is under its control.

use super::*;
use std::sync::mpsc::channel;
use std::sync::Mutex;

pub(crate) struct TempDir(pub PathBuf);

impl TempDir {
    pub(crate) fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("gateway_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Records everything as lines; message IDs count from 1.
#[derive(Default)]
pub(crate) struct FakeChannel {
    log: Mutex<Vec<String>>,
    count: Mutex<usize>,
    broken: Mutex<bool>,
    /// Runs at the start of every edit, which can take minutes in reality.
    on_edit: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl FakeChannel {
    fn add(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
}

impl Channel for FakeChannel {
    fn name(&self) -> &str {
        "fake"
    }

    fn receive(&self, _: &mut dyn FnMut(crate::Inbound)) -> Result<(), String> {
        Ok(())
    }

    fn send(&self, _: &str, message: Outbound) -> Result<String, String> {
        if *self.broken.lock().unwrap() {
            return Err("offline".into());
        }
        let buttons = match message.buttons {
            [] => String::new(),
            buttons => format!(" [{}]", buttons.join("|")),
        };
        self.add(format!("{}{buttons}", message.text));
        let mut count = self.count.lock().unwrap();
        *count += 1;
        Ok(count.to_string())
    }

    fn edit(&self, _: &str, message: &str, text: &str) -> Result<(), String> {
        if let Some(hook) = &*self.on_edit.lock().unwrap() {
            hook();
        }
        self.add(format!("edit {message}: {text}"));
        Ok(())
    }

    fn typing(&self, _: &str) {}

    /// The ID is the content.
    fn download(&self, file: &FileRef) -> Result<Vec<u8>, String> {
        match file.id.as_str() {
            "gone" => Err("not available".into()),
            "png" => Ok(b"\x89PNG....".to_vec()),
            id => Ok(id.as_bytes().to_vec()),
        }
    }

    fn upload(&self, _: &str, name: &str, data: &[u8]) -> Result<(), String> {
        self.add(format!("upload {name}: {}", String::from_utf8_lossy(data)));
        Ok(())
    }

    fn upload_limit(&self) -> u64 {
        1000
    }
}

/// The writing end of the agent, readable by the test.
#[derive(Clone, Default)]
struct Wire(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Wire {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Stage {
    chat: Chat,
    channel: Arc<FakeChannel>,
    wire: Wire,
    ws: TempDir,
    _events: Receiver<Event>,
}

impl Stage {
    fn new(name: &str) -> Self {
        let (ws, channel_, wire) = (
            TempDir::new(name),
            Arc::new(FakeChannel::default()),
            Wire::default(),
        );
        let (tx, events) = channel();
        let out = wire.clone();
        let spawn: Spawn = Arc::new(move |_, _, _| Ok(Connection::new(out.clone())));
        let file = ws.0.join("sessions/c");
        let chat = Chat::new(channel_.clone(), "c".into(), ws.0.clone(), spawn, tx, file);
        Stage {
            chat,
            channel: channel_,
            wire,
            ws,
            _events: events,
        }
    }

    /// With a session and its first prompt "go" running (ID 3).
    fn running(name: &str) -> Self {
        let mut stage = Stage::new(name);
        stage.user("go");
        stage.ready();
        stage.sent();
        stage.channel.take();
        stage
    }

    fn user(&mut self, text: &str) {
        self.user_files(text, &[]);
    }

    fn user_files(&mut self, text: &str, files: &[(&str, &str)]) {
        let files = files
            .iter()
            .map(|(id, name)| FileRef {
                id: id.to_string(),
                name: name.to_string(),
            })
            .collect();
        self.chat.handle(Event::User(InboundEvent::Message {
            text: text.into(),
            files,
        }));
    }

    fn click(&mut self, message: &str, option: usize) {
        self.chat.handle(Event::User(InboundEvent::Click {
            message: message.into(),
            option,
        }));
    }

    fn agent(&mut self, message: Value) {
        self.chat
            .handle(Event::Agent(self.chat.run_number, message));
    }

    fn ready(&mut self) {
        self.agent(json!({"id": 1, "result":
            {"agentCapabilities": {"promptCapabilities": {"image": true}}}}));
        self.agent(json!({"id": 2, "result": {"sessionId": "s"}}));
    }

    fn update(&mut self, update: Value) {
        self.agent(json!({"method": "session/update", "params": {"update": update}}));
    }

    fn text(&mut self, text: &str) {
        self.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"text": text}}));
    }

    fn tool(&mut self, title: &str) {
        self.update(json!({"sessionUpdate": "tool_call", "title": title}));
    }

    fn done(&mut self, id: u64, reason: &str) {
        self.agent(json!({"id": id, "result": {"stopReason": reason}}));
    }

    fn ask(&mut self, id: u64, title: &str) {
        self.agent(
            json!({"id": id, "method": "session/request_permission", "params": {
            "toolCall": {"title": title},
            "options": [{"optionId": "allow_once", "name": "Yes"},
                        {"optionId": "reject_once", "name": "No"}]}}),
        );
    }

    /// What the agent received since the last call.
    fn sent(&self) -> Vec<Value> {
        let bytes = std::mem::take(&mut *self.wire.0.lock().unwrap());
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

fn prompt_text(message: &Value) -> &str {
    assert_eq!(message["method"], "session/prompt", "{message}");
    message["params"]["prompt"][0]["text"].as_str().unwrap()
}

#[test]
fn messages_before_the_session_is_ready_become_one_prompt() {
    let mut s = Stage::new("start");
    s.user("first");
    s.user("second");
    assert_eq!(s.sent()[0]["method"], "initialize");
    s.ready();
    let sent = s.sent();
    assert_eq!(sent[0]["method"], "session/new");
    assert_eq!(sent[0]["params"]["cwd"], s.ws.0.to_str().unwrap());
    assert_eq!(sent.len(), 2);
    assert!(prompt_text(&sent[1]).starts_with("first\n\nsecond\n\n[Chat gateway:"));
}

#[test]
fn the_text_after_the_last_tool_is_the_answer() {
    let mut s = Stage::running("answer");
    s.text("Let me look.");
    s.tool("grep x");
    s.text("It is ");
    s.text("**42**.");
    s.done(3, "end_turn");
    assert_eq!(s.channel.take(), ["It is **42**."]);

    // Without text after the tool, the text before it is all there is.
    s.user("again");
    s.text("Saved it.");
    s.tool("write notes");
    s.done(4, "end_turn");
    assert_eq!(s.channel.take(), ["Saved it."]);
}

#[test]
fn a_run_that_shows_nothing_still_reports_its_end() {
    for (reason, shown) in [
        ("end_turn", "Done."),
        ("cancelled", "Stopped."),
        ("max_turn_requests", "Step limit"),
    ] {
        let mut s = Stage::running("silent");
        s.done(3, reason);
        let log = s.channel.take();
        assert!(
            log.len() == 1 && log[0].contains(shown),
            "{reason}: {log:?}"
        );
    }
    let mut s = Stage::running("silent");
    s.agent(json!({"id": 3, "error": {"code": -32603, "message": "no model"}}));
    assert_eq!(s.channel.take(), ["⚠ no model"]);
}

#[test]
fn a_message_during_a_run_joins_it_and_is_answered_once() {
    let mut s = Stage::running("join");
    s.user("use tabs");
    let sent = s.sent();
    assert_eq!(prompt_text(&sent[0]), "use tabs", "a correction, no note");
    s.text("Done with tabs.");
    s.done(3, "end_turn");
    s.done(4, "end_turn");
    assert_eq!(s.channel.take(), ["Done with tabs."]);
}

/// The run ended while the correction was on its way: it is a run of its own.
#[test]
fn a_late_correction_gets_its_own_answer() {
    let mut s = Stage::running("late");
    s.user("and then?");
    s.text("One.");
    s.done(3, "end_turn");
    s.text("Two.");
    s.done(4, "end_turn");
    assert_eq!(s.channel.take(), ["One.", "Two."]);
}

#[test]
fn a_refused_correction_is_the_next_task() {
    let mut s = Stage::running("refused");
    s.user("more");
    s.sent();
    s.agent(json!({"id": 4, "error": {"code": -32602, "message": "Plan mode changed."}}));
    assert!(s.sent().is_empty(), "waits for the end of the run");
    s.text("One.");
    s.done(3, "end_turn");
    assert!(prompt_text(&s.sent()[0]).starts_with("more\n\n[Chat gateway:"));
    assert_eq!(s.channel.take(), ["One."], "the refusal is not shown");
}

#[test]
fn a_click_answers_the_question_once() {
    let mut s = Stage::running("click");
    s.ask(70, "Shell: rm -rf build");
    assert_eq!(s.channel.take(), ["Shell: rm -rf build [Yes|No]"]);
    let message = s.channel.count.lock().unwrap().to_string();

    s.click(&message, 9);
    assert!(s.sent().is_empty(), "no such button");
    s.click(&message, 0);
    let sent = s.sent();
    assert_eq!(sent[0]["id"], 70);
    assert_eq!(
        sent[0]["result"]["outcome"],
        json!({"outcome": "selected", "optionId": "allow_once"})
    );
    let log = s.channel.take();
    assert_eq!(
        log,
        [format!("edit {message}: Shell: rm -rf build\n\n→ Yes")]
    );

    s.click(&message, 0);
    assert!(s.sent().is_empty(), "a second click approves nothing");
    assert_eq!(s.channel.take(), ["This question is no longer open."]);
}

/// Two questions at once, answered in the other order.
#[test]
fn each_click_belongs_to_its_own_question() {
    let mut s = Stage::running("two");
    s.ask(70, "Shell: a");
    s.ask(71, "Shell: b");
    let last = *s.channel.count.lock().unwrap();
    s.click(&last.to_string(), 1);
    s.click(&(last - 1).to_string(), 0);
    let answers: Vec<(Value, Value)> = s
        .sent()
        .into_iter()
        .map(|m| (m["id"].clone(), m["result"]["outcome"]["optionId"].clone()))
        .collect();
    assert_eq!(
        answers,
        [
            (json!(71), json!("reject_once")),
            (json!(70), json!("allow_once"))
        ]
    );
}

#[test]
fn a_long_command_is_shown_in_full_before_the_buttons() {
    let mut s = Stage::running("long");
    let command = format!("Shell: echo {} ; rm x", "a".repeat(QUESTION_CHARS));
    s.ask(70, &command);
    assert_eq!(
        s.channel.take(),
        [command, "Allow the request above? [Yes|No]".into()]
    );
}

#[test]
fn an_unanswered_or_unseen_question_is_not_approved() {
    let mut s = Stage::running("expired");
    s.ask(70, "Shell: x");
    let message = s.channel.count.lock().unwrap().to_string();
    s.chat.tick(Instant::now() + PERMISSION_TIMEOUT);
    assert!(s.channel.take()[1].contains("denied"));
    s.click(&message, 0);
    assert!(s.sent().is_empty());

    *s.channel.broken.lock().unwrap() = true;
    s.ask(71, "Shell: y");
    let sent = s.sent();
    assert_eq!(
        sent[0]["result"]["outcome"],
        json!({"outcome": "cancelled"})
    );
}

#[test]
fn stop_releases_open_questions_and_drops_waiting_messages() {
    let mut s = Stage::running("stop");
    s.ask(70, "Shell: x");
    s.user_files("look", &[("png", "a.png")]);
    s.user("/stop@my_bot");
    let sent = s.sent();
    assert_eq!(sent[0]["method"], "session/cancel");
    assert_eq!(
        sent[1]["result"]["outcome"],
        json!({"outcome": "cancelled"})
    );
    s.done(3, "cancelled");
    assert!(s.sent().is_empty(), "the image is not a new task");
    assert_eq!(s.channel.take().last().unwrap(), "Stopped.");
    s.user("/stop");
    assert_eq!(s.channel.take(), ["Nothing is running."]);
}

/// An edit can wait for minutes on a rate limit; the run must not go on then.
#[test]
fn stop_reaches_the_agent_before_any_question_is_edited() {
    let mut s = Stage::running("stop_order");
    s.ask(70, "Shell: x");
    s.ask(71, "Shell: y");
    let (wire, at_edit) = (s.wire.clone(), Arc::new(Mutex::new(Vec::new())));
    let seen = at_edit.clone();
    *s.channel.on_edit.lock().unwrap() = Some(Box::new(move || {
        let bytes = wire.0.lock().unwrap().clone();
        seen.lock().unwrap().push(String::from_utf8(bytes).unwrap());
    }));
    s.user("/stop");
    let at_edit = at_edit.lock().unwrap();
    assert_eq!(at_edit.len(), 2);
    let lines: Vec<&str> = at_edit[0].lines().collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(lines[0].contains("session/cancel"), "{lines:?}");
    assert!(lines[1..].iter().all(|l| l.contains("cancelled")));
}

/// Asked before the stop reached the agent: nobody has to answer it any more.
#[test]
fn a_question_behind_a_stop_is_cancelled_and_not_shown() {
    let mut s = Stage::running("stop_late");
    s.user("/stop");
    s.user("next");
    s.sent();
    s.ask(70, "Shell: x");
    assert_eq!(
        s.sent()[0]["result"]["outcome"],
        json!({"outcome": "cancelled"})
    );
    assert!(s.channel.take().is_empty());
    // "next" came too late for the stopped run and is a run of its own.
    s.done(3, "cancelled");
    s.channel.take();
    s.ask(71, "Shell: y");
    assert_eq!(s.channel.take(), ["Shell: y [Yes|No]"]);
    assert!(s.sent().is_empty());
}

/// The agent does not call every stopped run cancelled, for example not at the
/// question about a plan or in the last step.
#[test]
fn a_stopped_run_is_reported_as_stopped() {
    for reason in ["end_turn", "max_turn_requests", "cancelled"] {
        let mut s = Stage::running(&format!("stop_{reason}"));
        s.user("/stop");
        s.done(3, reason);
        assert_eq!(s.channel.take(), ["Stopped."], "{reason}");
    }
}

#[test]
fn a_new_session_ends_the_old_agent_before_any_edit() {
    let mut s = Stage::running("new_order");
    s.ask(70, "Shell: x");
    let wire = Arc::downgrade(&s.wire.0);
    let connected = wire.strong_count();
    let at_edit = Arc::new(Mutex::new(Vec::new()));
    let seen = at_edit.clone();
    *s.channel.on_edit.lock().unwrap() = Some(Box::new(move || {
        seen.lock().unwrap().push(wire.strong_count());
    }));
    s.user("/new");
    assert_eq!(*at_edit.lock().unwrap(), [connected - 1]);
}

#[test]
fn a_new_session_ignores_the_old_agent() {
    let mut s = Stage::running("new");
    let old = s.chat.run_number;
    s.user("/new");
    s.user("fresh");
    s.sent();
    s.channel.take();
    s.chat
        .handle(Event::Agent(old, json!({"id": 1, "result": {}})));
    s.chat.handle(Event::AgentGone(old));
    assert!(s.sent().is_empty() && s.channel.take().is_empty());
    s.ready();
    assert!(prompt_text(&s.sent()[1]).starts_with("fresh"));
}

#[test]
fn a_lost_agent_is_reported_and_replaced() {
    let mut s = Stage::running("lost");
    s.chat.handle(Event::AgentGone(s.chat.run_number));
    assert!(s.channel.take()[0].contains("process ended"));
    assert!(s.sent().is_empty(), "no restart without a message");
    s.user("go on");
    assert_eq!(s.sent()[0]["method"], "initialize");
}

/// The agent process that died knew the mode, the next one does not.
#[test]
fn plan_mode_survives_a_lost_agent_until_a_plan_is_approved() {
    fn modes(sent: &[Value]) -> Vec<&Value> {
        let requests = sent.iter().filter(|m| m["method"] == "session/set_mode");
        requests.map(|m| &m["params"]["modeId"]).collect()
    }
    let mut s = Stage::running("lost_plan");
    s.user("/plan");
    assert_eq!(modes(&s.sent()), ["plan"]);
    s.chat.handle(Event::AgentGone(s.chat.run_number));
    s.user("go on");
    s.ready();
    let sent = s.sent();
    assert_eq!(modes(&sent), ["plan"]);

    // On its way before the agent has read the choice of plan mode.
    let auto = json!({"sessionUpdate": "current_mode_update", "currentModeId": "auto"});
    s.update(auto.clone());
    assert_eq!(s.chat.mode, Some("plan"));

    // `auto` is not restored, and a gateway with `--mode plan` starts to ask.
    let request = sent.iter().find(|m| m["method"] == "session/set_mode");
    s.agent(json!({"id": request.unwrap()["id"], "result": {}}));
    s.update(auto);
    s.chat.handle(Event::AgentGone(s.chat.run_number));
    s.user("go on");
    s.ready();
    assert_eq!(modes(&s.sent()), ["ask"]);
}

#[test]
fn a_session_that_does_not_start_shows_the_reason() {
    let mut s = Stage::new("nosession");
    s.user("go");
    s.agent(json!({"id": 1, "result": {}}));
    s.agent(json!({"id": 2, "error": {"code": -32603, "message": "graph broken"}}));
    assert!(s.channel.take()[0].contains("graph broken"));
    assert!(s.chat.agent.is_none() && s.chat.waiting.is_empty());
}

#[test]
fn plan_mode_is_selected_before_the_first_prompt_and_the_plan_shown_once() {
    let mut s = Stage::new("plan");
    s.user("/plan");
    assert!(s.sent().is_empty(), "no agent for a mode alone");
    s.user("build it");
    s.ready();
    let sent = s.sent();
    assert_eq!(sent[2]["params"]["modeId"], "plan");
    assert_eq!(sent[3]["method"], "session/prompt");
    s.channel.take();

    s.text("1. do it");
    s.agent(
        json!({"id": 70, "method": "session/request_permission", "params": {
        "toolCall": {"title": "Go?", "content": [{"content": {"text": "1. do it"}}]},
        "options": [{"optionId": "plan_reject", "name": "No"}]}}),
    );
    assert_eq!(s.channel.take(), ["1. do it", "Go? [No]"]);
}

#[test]
fn uploads_are_stored_and_images_also_sent_inline() {
    let mut s = Stage::new("upload");
    s.user_files(
        "compare",
        &[("text", "../a.txt"), ("png", "b.png"), ("gone", "c.txt")],
    );
    s.ready();
    let sent = s.sent();
    let prompt = &sent[2];
    assert!(
        prompt_text(prompt).starts_with(
            "compare\n\n[Files from the user, stored in: .agentkit/chat/a.txt, \
             .agentkit/chat/b.png]"
        ),
        "{prompt}"
    );
    assert_eq!(prompt["params"]["prompt"][1]["mimeType"], "image/png");
    assert!(prompt["params"]["prompt"][2].is_null());
    assert_eq!(s.channel.take()[0], "⚠ c.txt: not available");
}

/// The agent takes no image during a run, and a failed upload is no task.
#[test]
fn an_image_during_a_run_waits_for_its_end() {
    let mut s = Stage::running("image");
    s.user_files("", &[("gone", "x")]);
    s.user_files("this one", &[("png", "b.png")]);
    s.user("and this text");
    assert!(s.sent().is_empty(), "the order of the messages is kept");
    s.done(3, "end_turn");
    let sent = s.sent();
    assert_eq!(sent.len(), 1);
    assert!(prompt_text(&sent[0]).contains("and this text"));
    assert_eq!(sent[0]["params"]["prompt"][1]["type"], "image");
}

#[test]
fn files_come_from_the_answer_and_from_get() {
    let mut s = Stage::running("download");
    std::fs::write(s.ws.0.join("r.pdf"), "PDF").unwrap();
    s.text("Here:\n[[file:r.pdf]]\n[[file:../secret]]");
    s.done(3, "end_turn");
    let log = s.channel.take();
    assert_eq!(log[..2], ["Here:", "upload r.pdf: PDF"]);
    assert!(log[2].starts_with("⚠ ../secret"), "{log:?}");
    s.user("/get r.pdf");
    assert_eq!(s.channel.take(), ["upload r.pdf: PDF"]);
}

#[test]
fn progress_is_one_message_that_changes() {
    let mut s = Stage::running("progress");
    s.text("Looking.");
    s.tool("grep x");
    let now = Instant::now();
    s.chat.tick(now);
    assert!(s.channel.take().is_empty(), "not for a quick answer");
    s.chat.tick(now + PROGRESS_INTERVAL);
    assert_eq!(s.channel.take(), ["Looking.\n\n⚙ Step 1: grep x"]);
    s.chat.tick(now + 2 * PROGRESS_INTERVAL);
    assert!(s.channel.take().is_empty(), "nothing changed");
    s.tool("read y");
    s.chat.tick(now + 3 * PROGRESS_INTERVAL);
    let log = s.channel.take();
    assert!(log[0].starts_with("edit ") && log[0].contains("Step 2: read y"));
    s.text("Found.");
    s.done(3, "end_turn");
    let log = s.channel.take();
    assert!(log[0].contains("2 steps") && log[1] == "Found.", "{log:?}");
}

#[test]
fn a_path_is_no_command() {
    assert_eq!(command("/get a b"), Some(("get".into(), "a b")));
    assert_eq!(command("/STOP@bot"), Some(("stop".into(), "")));
    for text in ["/srv/app is broken", "/", "hello /stop"] {
        assert_eq!(command(text), None, "{text}");
    }
}

/// The agent can load sessions; `stored` was the session before the restart.
fn restarted(name: &str, stored: Option<&str>) -> Stage {
    let mut s = Stage::new(name);
    s.chat.store_session(stored);
    s.user("go on");
    s.sent();
    s.agent(json!({"id": 1, "result": {"agentCapabilities": {"loadSession": true}}}));
    s
}

#[test]
fn a_new_session_is_loaded_after_a_restart_until_new() {
    let mut s = restarted("resume", None);
    assert_eq!(s.sent()[0]["method"], "session/new");
    s.agent(json!({"id": 2, "result": {"sessionId": "s1"}}));
    assert_eq!(s.chat.stored_session().as_deref(), Some("s1"));

    let mut s = restarted("resume", Some("s1"));
    let sent = s.sent();
    assert_eq!(sent[0]["method"], "session/load");
    assert_eq!(sent[0]["params"]["sessionId"], "s1");
    assert_eq!(sent[0]["params"]["cwd"], s.ws.0.to_str().unwrap());
    s.text("an old answer");
    s.tool("an old step");
    s.agent(json!({"id": 2, "result": {}}));
    let sent = s.sent();
    assert_eq!(sent[0]["params"]["sessionId"], "s1");
    assert!(prompt_text(&sent[0]).starts_with("go on"));
    s.text("The new answer.");
    s.done(3, "end_turn");
    let log = s.channel.take();
    assert!(log[0].starts_with("Session continued in "), "{log:?}");
    assert_eq!(log[1..], ["The new answer."], "the history is not repeated");

    s.user("/new");
    assert_eq!(s.chat.stored_session(), None);
}

#[test]
fn a_session_that_cannot_be_loaded_is_replaced() {
    let mut s = restarted("replace", Some("lost"));
    s.sent();
    s.agent(json!({"id": 2, "error": {"code": -32603, "message": "no such session"}}));
    assert_eq!(s.sent()[0]["method"], "session/new");
    assert_eq!(s.chat.stored_session().as_deref(), Some("lost"));
    s.agent(json!({"id": 3, "result": {"sessionId": "s2"}}));
    assert_eq!(s.chat.stored_session().as_deref(), Some("s2"));
    assert!(prompt_text(&s.sent()[0]).starts_with("go on"));
    let log = s.channel.take();
    assert!(log[0].contains("no such session"), "{log:?}");
    assert!(log[1].starts_with("New session in "), "{log:?}");
}

/// Nothing starts, for example without a key for the model. The session must
/// survive that.
#[test]
fn a_failed_start_keeps_the_stored_session() {
    let mut s = restarted("keep", Some("s1"));
    for id in [2, 3] {
        s.agent(json!({"id": id, "error": {"code": -32603, "message": "no key"}}));
    }
    assert!(s.chat.agent.is_none());
    assert_eq!(s.chat.stored_session().as_deref(), Some("s1"));
}

/// The correction became a run of its own, as in
/// `a_late_correction_gets_its_own_answer`, but that run shows nothing.
#[test]
fn a_late_correction_that_fails_is_reported() {
    let mut s = Stage::running("late_error");
    s.user("and then?");
    s.text("One.");
    s.done(3, "end_turn");
    s.agent(json!({"id": 4, "error": {"code": -32603, "message": "no model"}}));
    assert_eq!(s.channel.take(), ["One.", "⚠ no model"]);

    // Responses of one run are the same; its error is shown once.
    let mut s = Stage::running("late_error");
    s.user("and then?");
    for id in [3, 4] {
        s.agent(json!({"id": id, "error": {"code": -32603, "message": "no model"}}));
    }
    assert_eq!(s.channel.take(), ["⚠ no model"]);
}

/// #718: a model without eyes still gets the task and the path of the file. The
/// agent does that, and the chat says so at once, not as a part of the answer.
#[test]
fn a_refused_image_is_optional_and_the_chat_says_so() {
    let mut s = Stage::new("blind");
    s.user_files("put this logo into assets", &[("png", "logo.png")]);
    s.ready();
    let sent = s.sent();
    let prompt = sent
        .iter()
        .find(|m| m["method"] == "session/prompt")
        .unwrap();
    assert_eq!(prompt["params"]["_meta"]["agentkit/imagesOptional"], true);
    assert!(prompt_text(prompt).contains(".agentkit/chat/logo.png"));
    s.channel.take();
    s.update(json!({"sessionUpdate": "agent_message_chunk",
        "_meta": {"agentkit/note": true},
        "content": {"type": "text", "text": "The model did not take the image.\n\n"}}));
    assert_eq!(s.channel.take(), ["The model did not take the image."]);
    s.text("Moved.");
    s.done(3, "end_turn");
    assert_eq!(s.channel.take(), ["Moved."]);
}
