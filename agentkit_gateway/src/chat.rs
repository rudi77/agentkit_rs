//! One chat: its session with the agent, on a thread of its own.
//!
//! Everything that happens to a chat (messages, clicks, output of the agent)
//! arrives in one queue and is handled in order, so there is no shared state.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{json, Value};

use crate::agent::Connection;
use crate::channel::{Channel, FileRef, InboundEvent, Outbound, Style};
use crate::files;

pub(crate) enum Event {
    User(InboundEvent),
    /// A message of the agent process with this run number.
    Agent(u64, Value),
    AgentGone(u64),
}

/// Starts an agent: (working directory, run number, queue for its messages).
pub(crate) type Spawn =
    Arc<dyn Fn(&Path, u64, Sender<Event>) -> Result<Connection, String> + Send + Sync>;

/// A question without an answer counts as denied after this time: somebody with
/// a phone may only see it hours later. The agent has to be started with the
/// same limit (`--permission-timeout`), or a late click would look as if it had
/// worked.
pub const PERMISSION_TIMEOUT: Duration = Duration::from_secs(24 * 3600);

/// Telegram shows "typing" for five seconds.
const TYPING_INTERVAL: Duration = Duration::from_secs(4);

/// A quick answer needs no progress message, and chat clients limit how often
/// a message may change.
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);

/// The limits of agentkit for inline images.
const MAX_INLINE_IMAGES: usize = 4;
const MAX_INLINE_BYTES: usize = 5 << 20;

/// A single answer cannot flood the chat with files.
const MAX_FILES_PER_ANSWER: usize = 10;

/// An approval shown together with its buttons, up to this length.
const QUESTION_CHARS: usize = 2_000;

const INITIALIZE_ID: u64 = 1;

/// Appended to each task: the agent does not know the chat otherwise, and in a
/// long session an earlier hint may be gone from its context.
const CHAT_NOTE: &str = "[Chat gateway: the user reads your final answer in a chat client. To \
    send a file from the working directory, put [[file:relative/path]] on a line of its own in \
    the final answer.]";

const HELP: &str = "Send a task, a document or an image. A message during a run corrects it.\n\n\
    /stop – stop the current run\n\
    /new – start a new session\n\
    /plan – plan first, then ask before changing anything\n\
    /ask – leave plan mode; ask before each shell command\n\
    /get PATH – send a file of the project";

struct Agent {
    connection: Connection,
    /// Known after the handshake.
    session: Option<String>,
    /// The pending request for a session, and the ID if it loads a stored one.
    opening: Option<(u64, Option<String>)>,
    /// The agent can load a session again.
    can_load: bool,
    images: bool,
    next_id: u64,
    /// The last choice of a mode, until the agent has answered it.
    mode_request: Option<u64>,
}

/// A message on its way to the agent.
struct Message {
    text: String,
    images: Vec<Vec<u8>>,
    /// Cannot join the current run and waits for the next one.
    hold: bool,
}

/// A prompt without a response yet.
struct Prompt {
    id: u64,
    /// Set for a message that was sent during a run. The agent can refuse it.
    joined: Option<Message>,
}

struct Question {
    /// ID of the request of the agent.
    request: Value,
    /// Message with the buttons.
    message: String,
    text: String,
    /// (option ID, label)
    options: Vec<(String, String)>,
    asked: Instant,
}

/// What the current run has shown so far.
struct Run {
    started: Instant,
    /// Text since the last tool call: the final answer, if nothing follows.
    answer: String,
    /// Text before the last tool call, shown as progress.
    narration: String,
    files: Vec<String>,
    steps: usize,
    last_step: String,
    progress: Option<String>,
    progress_at: Instant,
    progress_steps: usize,
    typing_at: Option<Instant>,
    /// Error and stop reason of the last response.
    outcome: Option<(Value, Value)>,
    /// `/stop` was sent and no response has followed yet.
    stopping: bool,
}

impl Run {
    fn new() -> Self {
        Run {
            started: Instant::now(),
            answer: String::new(),
            narration: String::new(),
            files: Vec::new(),
            steps: 0,
            last_step: String::new(),
            progress: None,
            progress_at: Instant::now(),
            progress_steps: 0,
            typing_at: None,
            outcome: None,
            stopping: false,
        }
    }

    /// The text so far was not the end of the answer.
    fn close_text(&mut self) {
        self.files.extend(files::take_markers(&mut self.answer));
        let text = std::mem::take(&mut self.answer);
        if !text.trim().is_empty() {
            self.narration = text;
        }
    }
}

struct Unsent {
    text: String,
    style: Style,
    attempts: usize,
}

/// The chat client may refuse just this text, so there is an end.
const MAX_ATTEMPTS: usize = 5;

pub(crate) struct Chat {
    channel: Arc<dyn Channel>,
    id: String,
    workspace: PathBuf,
    spawn: Spawn,
    events: Sender<Event>,
    /// Holds the ID of the session of this chat.
    session_file: PathBuf,
    /// Counts the agent processes; messages of an earlier one are ignored.
    run_number: u64,
    agent: Option<Agent>,
    /// Mode the user has chosen, selected in every new session of the agent.
    mode: Option<&'static str>,
    waiting: Vec<Message>,
    prompts: Vec<Prompt>,
    questions: Vec<Question>,
    run: Run,
    /// Texts the chat client did not take. They follow with the next message of
    /// the user, which shows that the connection works again.
    unsent: Vec<Unsent>,
}

impl Chat {
    pub(crate) fn new(
        channel: Arc<dyn Channel>,
        id: String,
        workspace: PathBuf,
        spawn: Spawn,
        events: Sender<Event>,
        session_file: PathBuf,
    ) -> Self {
        Chat {
            channel,
            id,
            workspace,
            spawn,
            events,
            session_file,
            run_number: 0,
            agent: None,
            mode: None,
            waiting: Vec::new(),
            prompts: Vec::new(),
            questions: Vec::new(),
            run: Run::new(),
            unsent: Vec::new(),
        }
    }

    pub(crate) fn run(mut self, events: Receiver<Event>) {
        loop {
            let idle = self.prompts.is_empty() && self.waiting.is_empty();
            let wait = Duration::from_secs(if idle { 3600 } else { 1 });
            match events.recv_timeout(wait) {
                Ok(event) => self.handle(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick(Instant::now());
        }
    }

    fn handle(&mut self, event: Event) {
        if matches!(event, Event::User(_)) {
            for mut unsent in std::mem::take(&mut self.unsent) {
                let message = Outbound {
                    text: &unsent.text,
                    style: unsent.style,
                    buttons: &[],
                };
                if let Err(e) = self.channel.send_once(&self.id, message) {
                    self.log(&e);
                    unsent.attempts += 1;
                    if unsent.attempts < MAX_ATTEMPTS {
                        self.unsent.push(unsent);
                    }
                }
            }
        }
        match event {
            Event::User(InboundEvent::Message { text, files }) => self.on_message(text, files),
            Event::User(InboundEvent::Click { message, option }) => self.on_click(&message, option),
            Event::Agent(run, message) if run == self.run_number => self.on_agent(&message),
            Event::AgentGone(run) if run == self.run_number && self.agent.is_some() => {
                self.drop_agent();
                let next = match self.stored_session() {
                    Some(_) => "continues the session; /new starts a new one",
                    None => "starts a new session",
                };
                self.say(&format!(
                    "⚠ The agent process ended. Your next message {next}."
                ));
            }
            // An agent that was replaced by /new.
            Event::Agent(..) | Event::AgentGone(_) => {}
        }
    }

    // ------------------------------------------------------------- the user

    fn on_message(&mut self, text: String, files: Vec<FileRef>) {
        let text = text.trim();
        if files.is_empty() {
            if let Some((name, rest)) = command(text) {
                return self.on_command(&name, rest);
            }
        }
        let mut message = Message {
            text: text.to_string(),
            images: Vec::new(),
            hold: false,
        };
        let mut stored = Vec::new();
        for file in &files {
            let data = self.channel.download(file);
            let result = data.and_then(|data| {
                let path = files::store(&self.workspace, &file.name, &data)?;
                Ok((path, data))
            });
            match result {
                Ok((path, data)) => {
                    stored.push(path);
                    if files::image_type(&data).is_some() && data.len() <= MAX_INLINE_BYTES {
                        message.images.push(data);
                    }
                }
                Err(e) => self.say(&format!("⚠ {}: {e}", file.name)),
            }
        }
        if !stored.is_empty() {
            let list = format!("[Files from the user, stored in: {}]", stored.join(", "));
            message.text = format!("{}\n\n{list}", message.text).trim().to_string();
        }
        if message.text.is_empty() {
            return;
        }
        self.waiting.push(message);
        self.flush();
    }

    fn on_command(&mut self, name: &str, argument: &str) {
        match name {
            "start" | "help" => self.say(HELP),
            "stop" => self.stop(),
            "new" => {
                self.drop_agent();
                self.mode = None;
                self.store_session(None);
                self.say("Your next message starts a new session.");
            }
            "plan" => self.set_mode("plan"),
            "ask" => self.set_mode("ask"),
            "get" if argument.is_empty() => self.say("Usage: /get PATH"),
            "get" => self.send_file(argument),
            _ => self.say(&format!("Unknown command /{name}.\n\n{HELP}")),
        }
    }

    fn stop(&mut self) {
        let had_waiting = !self.waiting.is_empty();
        self.waiting.clear();
        if self.prompts.is_empty() {
            return self.say(if had_waiting {
                "Stopped."
            } else {
                "Nothing is running."
            });
        }
        self.run.stopping = true;
        // First the stop, or the run goes on after the first answer.
        if let Some(session) = self.session() {
            self.send_agent(json!({"jsonrpc": "2.0", "method": "session/cancel",
                "params": {"sessionId": session}}));
        }
        // The run waits for the answers, so without them it would not stop.
        let questions = std::mem::take(&mut self.questions);
        for question in &questions {
            self.answer_request(&question.request, None);
        }
        // An edit can take minutes, so nothing for the agent comes after one.
        for question in &questions {
            self.close_question(question, "stopped");
        }
    }

    fn set_mode(&mut self, mode: &'static str) {
        self.mode = Some(mode);
        self.say(if mode == "plan" {
            "Plan mode: tasks are planned first. /ask leaves it."
        } else {
            "Tasks run directly; shell commands need your approval."
        });
        self.apply_mode();
    }

    fn apply_mode(&mut self) {
        let Some(session) = self.session() else {
            return;
        };
        if let Some(mode) = self.mode {
            let params = json!({"sessionId": session, "modeId": mode});
            let request = self.request("session/set_mode", params);
            if let Some(agent) = self.agent.as_mut() {
                agent.mode_request = Some(request);
            }
        }
    }

    fn on_click(&mut self, message: &str, option: usize) {
        let found = self.questions.iter().position(|q| q.message == message);
        let Some(index) = found else {
            return self.say("This question is no longer open.");
        };
        if option >= self.questions[index].options.len() {
            return;
        }
        let question = self.questions.remove(index);
        let (id, label) = &question.options[option];
        self.answer_request(&question.request, Some(id));
        self.close_question(&question, label);
    }

    // ------------------------------------------------------------ the agent

    fn session(&self) -> Option<String> {
        self.agent.as_ref()?.session.clone()
    }

    /// Sends the waiting messages as far as the agent can take them now.
    fn flush(&mut self) {
        if self.waiting.is_empty() {
            return;
        }
        if self.agent.is_none() {
            self.start_agent();
        }
        let Some(session) = self.session() else {
            return;
        };
        if self.prompts.is_empty() {
            let messages = std::mem::take(&mut self.waiting);
            let blocks = self.prompt_blocks(&messages);
            self.run = Run::new();
            self.prompt(&session, blocks, None);
            return;
        }
        // During a run the agent takes corrections, but no images.
        while let Some(message) = self.waiting.first_mut() {
            if message.hold {
                return;
            }
            if !message.images.is_empty() {
                message.hold = true;
                return self.say("I will look at this after the current run.");
            }
            let message = self.waiting.remove(0);
            let blocks = json!([{"type": "text", "text": message.text}]);
            self.prompt(&session, blocks, Some(message));
        }
    }

    fn prompt_blocks(&self, messages: &[Message]) -> Value {
        let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
        let text = format!("{}\n\n{CHAT_NOTE}", texts.join("\n\n"));
        let mut blocks = vec![json!({"type": "text", "text": text})];
        if self.agent.as_ref().is_some_and(|a| a.images) {
            let images = messages.iter().flat_map(|m| &m.images);
            // The others are still in the working directory.
            for data in images.take(MAX_INLINE_IMAGES) {
                blocks.push(json!({
                    "type": "image",
                    "mimeType": files::image_type(data),
                    "data": base64::engine::general_purpose::STANDARD.encode(data),
                }));
            }
        }
        Value::Array(blocks)
    }

    fn prompt(&mut self, session: &str, blocks: Value, joined: Option<Message>) {
        // The text names the file of each image.
        let params = json!({"sessionId": session, "prompt": blocks,
            "_meta": {"agentkit/imagesOptional": true}});
        let id = self.request("session/prompt", params);
        self.prompts.push(Prompt { id, joined });
    }

    fn start_agent(&mut self) {
        self.run_number += 1;
        let started = (self.spawn)(&self.workspace, self.run_number, self.events.clone());
        match started {
            Ok(connection) => {
                self.agent = Some(Agent {
                    connection,
                    session: None,
                    opening: None,
                    can_load: false,
                    images: false,
                    next_id: INITIALIZE_ID,
                    mode_request: None,
                });
                self.request(
                    "initialize",
                    json!({"protocolVersion": 1, "clientCapabilities": {}}),
                );
            }
            Err(e) => {
                self.waiting.clear();
                self.say(&format!("⚠ The agent does not start: {e}"));
            }
        }
    }

    /// Loads the stored session of this chat or creates a new one.
    fn open_session(&mut self, stored: Option<String>) {
        let mut params = json!({"cwd": self.workspace.to_string_lossy(), "mcpServers": []});
        let method = match &stored {
            Some(id) => {
                params["sessionId"] = json!(id);
                "session/load"
            }
            None => "session/new",
        };
        let id = self.request(method, params);
        if let Some(agent) = self.agent.as_mut() {
            agent.opening = Some((id, stored));
        }
    }

    fn on_session_opened(&mut self, message: &Value) {
        let Some(agent) = self.agent.as_mut() else {
            return;
        };
        let loaded = agent.opening.take().and_then(|(_, stored)| stored);
        let (can_load, resumed) = (agent.can_load, loaded.is_some());
        if let Some(error) = message["error"]["message"].as_str() {
            if resumed {
                // The stored ID stays until there is a new session: with a
                // wrong setup of the agent, neither of them starts.
                self.say(&format!("⚠ The session cannot be continued: {error}"));
                return self.open_session(None);
            }
            self.drop_agent();
            return self.say(&format!("⚠ The session does not start: {error}"));
        }
        let session = loaded.or_else(|| message["result"]["sessionId"].as_str().map(String::from));
        if can_load && !resumed {
            self.store_session(session.as_deref());
        }
        if let Some(agent) = self.agent.as_mut() {
            agent.session = session;
        }
        let project = self.workspace.file_name().unwrap_or_default();
        let project = project.to_string_lossy();
        self.say(&if resumed {
            format!("Session continued in {project}. /new starts a new one.")
        } else {
            format!("New session in {project}.")
        });
        self.apply_mode();
        self.flush();
    }

    fn stored_session(&self) -> Option<String> {
        let id = std::fs::read_to_string(&self.session_file).ok()?;
        Some(id.trim().to_string()).filter(|id| !id.is_empty())
    }

    fn store_session(&self, id: Option<&str>) {
        let file = &self.session_file;
        let result = match id {
            Some(id) => file
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(file, id)),
            None if file.exists() => std::fs::remove_file(file),
            None => Ok(()),
        };
        if let Err(e) = result {
            self.log(&format!("{}: {e}", file.display()));
        }
    }

    fn drop_agent(&mut self) {
        // Before the edits: they can take minutes, and the run would go on.
        self.agent = None;
        for question in std::mem::take(&mut self.questions) {
            self.close_question(&question, "session ended");
        }
        self.finish_progress();
        self.waiting.clear();
        self.prompts.clear();
        self.run = Run::new();
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        let Some(agent) = self.agent.as_mut() else {
            return 0;
        };
        let id = agent.next_id;
        agent.next_id += 1;
        self.send_agent(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    fn send_agent(&mut self, message: Value) {
        if let Some(agent) = self.agent.as_mut() {
            // A failed write means the process is gone; `AgentGone` follows.
            let _ = agent.connection.send(&message);
        }
    }

    fn answer_request(&mut self, request: &Value, option: Option<&str>) {
        let outcome = match option {
            Some(id) => json!({"outcome": "selected", "optionId": id}),
            None => json!({"outcome": "cancelled"}),
        };
        self.send_agent(json!({"jsonrpc": "2.0", "id": request, "result": {"outcome": outcome}}));
    }

    fn on_agent(&mut self, message: &Value) {
        match (message["method"].as_str(), message.get("id")) {
            (Some("session/request_permission"), Some(id)) => {
                self.on_question(id.clone(), &message["params"])
            }
            (Some(_), Some(id)) => self.send_agent(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": "not supported by the chat gateway"}})),
            (Some("session/update"), None) => self.on_update(&message["params"]["update"]),
            (Some(_), None) => {}
            (None, _) => self.on_response(message),
        }
    }

    fn on_response(&mut self, message: &Value) {
        if let Some(agent) = self.agent.as_mut() {
            agent.mode_request = agent
                .mode_request
                .filter(|id| message["id"].as_u64() != Some(*id));
        }
        let error = message["error"]["message"].as_str();
        let opening = self.agent.as_ref().and_then(|a| a.opening.as_ref());
        let opening = opening.map(|(id, _)| *id);
        match message["id"].as_u64() {
            Some(INITIALIZE_ID) => {
                if let Some(error) = error {
                    self.drop_agent();
                    return self.say(&format!("⚠ The agent does not start: {error}"));
                }
                let capabilities = &message["result"]["agentCapabilities"];
                let can_load = capabilities["loadSession"] == true;
                if let Some(agent) = self.agent.as_mut() {
                    agent.images = capabilities["promptCapabilities"]["image"] == true;
                    agent.can_load = can_load;
                }
                let stored = self.stored_session().filter(|_| can_load);
                self.open_session(stored);
            }
            id if id.is_some() && id == opening => self.on_session_opened(message),
            Some(id) => match self.prompts.iter().position(|p| p.id == id) {
                Some(index) => self.on_prompt_done(index, message),
                None => {
                    if let Some(error) = error {
                        self.say(&format!("⚠ {error}"));
                    }
                }
            },
            None => {}
        }
    }

    /// A joined message usually gets the result of the run it joined. But if
    /// that run was just over, it became a run of its own. So output is shown
    /// with the first response that follows it, whichever prompt that is for.
    fn on_prompt_done(&mut self, index: usize, message: &Value) {
        let Prompt { joined, .. } = self.prompts.remove(index);
        let error = &message["error"];
        let outcome = (error.clone(), message["result"]["stopReason"].clone());
        // All prompts of one run get the same outcome. A different one belongs
        // to another run and must be shown, even without output.
        let news = self.run.outcome.as_ref() != Some(&outcome);
        match joined {
            // Refused as a correction, so it is still to be done.
            Some(mut refused) if error["code"] == -32602 => {
                refused.hold = true;
                self.waiting.push(refused);
            }
            _ => {
                let stopped = std::mem::take(&mut self.run.stopping);
                self.run.outcome = Some(outcome);
                self.finish_progress();
                let sent = self.deliver_answer();
                let note = match (error["message"].as_str(), &message["result"]["stopReason"]) {
                    (Some(error), _) => Some(format!("⚠ {error}")),
                    (_, reason) if stopped || reason == "cancelled" => Some("Stopped.".to_string()),
                    (_, reason) if reason == "max_turn_requests" => {
                        Some("⚠ Step limit reached. Write \"continue\" to go on.".to_string())
                    }
                    _ => (!sent).then(|| "Done.".to_string()),
                };
                if let Some(note) = note.filter(|_| news || sent) {
                    self.say(&note);
                }
            }
        }
        if self.prompts.is_empty() {
            for message in &mut self.waiting {
                message.hold = false;
            }
            self.flush();
        }
    }

    fn deliver_answer(&mut self) -> bool {
        let mut files = std::mem::take(&mut self.run.files);
        files.extend(files::take_markers(&mut self.run.answer));
        let narration = std::mem::take(&mut self.run.narration);
        let mut text = std::mem::take(&mut self.run.answer);
        if text.trim().is_empty() {
            text = narration;
        }
        let has_text = !text.trim().is_empty();
        if has_text {
            self.send(text.trim(), Style::Markdown);
        }
        files.dedup();
        if files.len() > MAX_FILES_PER_ANSWER {
            self.say(&format!(
                "⚠ Only the first {MAX_FILES_PER_ANSWER} files are sent."
            ));
            files.truncate(MAX_FILES_PER_ANSWER);
        }
        for file in &files {
            self.send_file(file);
        }
        has_text || !files.is_empty()
    }

    fn on_update(&mut self, update: &Value) {
        // The history of a loaded session, which the chat already shows.
        if self.session().is_none() {
            return;
        }
        let text = || update["content"]["text"].as_str().unwrap_or_default();
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" if update["_meta"]["agentkit/note"] == true => {
                self.say(text().trim());
            }
            "agent_message_chunk" => self.run.answer.push_str(text()),
            // The run took a correction; what follows is a new answer.
            "user_message_chunk" => self.run.close_text(),
            "tool_call" => {
                self.run.close_text();
                self.run.steps += 1;
                self.run.last_step = update["title"].as_str().unwrap_or_default().to_string();
            }
            "current_mode_update" => {
                let mode = update["currentModeId"].as_str().unwrap_or_default();
                // An approved plan ends plan mode, also for a gateway started with
                // `--mode plan`. `auto` is not kept: a new process must ask again.
                // Until the agent has answered the last choice, this message is
                // older than that choice.
                let answered = self
                    .agent
                    .as_ref()
                    .is_some_and(|a| a.mode_request.is_none());
                if mode != "plan" && answered {
                    self.mode = Some("ask");
                }
                if mode == "auto" {
                    self.say("Shell commands now run without a question. /ask changes that.");
                }
            }
            _ => {}
        }
    }

    fn on_question(&mut self, request: Value, params: &Value) {
        if self.run.stopping {
            // Asked before the stop arrived; the run waits for the answer.
            return self.answer_request(&request, None);
        }
        let call = &params["toolCall"];
        // A plan: the text to decide about. It was streamed as well, so the
        // streamed copy is dropped.
        let blocks = call["content"].as_array().into_iter().flatten();
        let content: Vec<&str> = blocks
            .filter_map(|b| b["content"]["text"].as_str())
            .collect();
        // The buttons must never stand below only a part of what they allow.
        let mut shown = Ok(String::new());
        if !content.is_empty() {
            self.run.answer.clear();
            self.run.narration.clear();
            shown = self
                .channel
                .send(&self.id, plain(&visible(&content.join("\n\n"))));
        }
        let options: Vec<(String, String)> = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| Some((o["optionId"].as_str()?.into(), o["name"].as_str()?.into())))
            .collect();
        let labels: Vec<String> = options.iter().map(|(_, label)| label.clone()).collect();
        let title = call["title"].as_str().unwrap_or("Permission request");
        let mut text = visible(title);
        if text.chars().count() > QUESTION_CHARS {
            shown = shown.and_then(|_| self.channel.send(&self.id, plain(&text)));
            text = "Allow the request above?".to_string();
        }
        let sent = shown.and_then(|_| {
            self.channel.send(
                &self.id,
                Outbound {
                    text: &text,
                    style: Style::Plain,
                    buttons: &labels,
                },
            )
        });
        match sent {
            Ok(message) => self.questions.push(Question {
                request,
                message,
                text,
                options,
                asked: Instant::now(),
            }),
            Err(e) => {
                // Nobody saw the question, so nobody can approve it.
                self.log(&e);
                self.answer_request(&request, None);
                let title = shorten(title, QUESTION_CHARS);
                let note = format!("⚠ Denied, because this question could not be shown: {title}");
                self.keep(&note, Style::Plain);
            }
        }
    }

    // ------------------------------------------------------------ the display

    fn tick(&mut self, now: Instant) {
        let (expired, open) = std::mem::take(&mut self.questions)
            .into_iter()
            .partition(|q| now.duration_since(q.asked) >= PERMISSION_TIMEOUT);
        self.questions = open;
        let expired: Vec<Question> = expired;
        for question in &expired {
            self.close_question(question, "no answer in time, denied");
        }
        if self.prompts.is_empty() || !self.questions.is_empty() {
            return;
        }
        let due =
            |last: Option<Instant>| last.is_none_or(|t| now.duration_since(t) >= TYPING_INTERVAL);
        if due(self.run.typing_at) {
            self.run.typing_at = Some(now);
            self.channel.typing(&self.id);
        }
        let changed = self.run.steps > self.run.progress_steps;
        if changed && now.duration_since(self.run.progress_at) >= PROGRESS_INTERVAL {
            self.run.progress_at = now;
            self.run.progress_steps = self.run.steps;
            self.show_progress();
        }
    }

    fn show_progress(&mut self) {
        let narration = shorten(self.run.narration.trim(), 500);
        let step = shorten(&self.run.last_step, 150);
        let text = format!("{narration}\n\n⚙ Step {}: {step}", self.run.steps);
        let text = text.trim();
        let result = match &self.run.progress {
            Some(message) => self.channel.edit(&self.id, message, text),
            None => self
                .channel
                .send_once(&self.id, plain(text))
                .map(|message| {
                    self.run.progress = Some(message);
                }),
        };
        if let Err(e) = result {
            self.log(&e);
        }
    }

    fn finish_progress(&mut self) {
        if let Some(message) = self.run.progress.take() {
            let seconds = self.run.started.elapsed().as_secs();
            let text = format!("⚙ {} steps, {seconds} s", self.run.steps);
            if let Err(e) = self.channel.edit(&self.id, &message, &text) {
                self.log(&e);
            }
        }
    }

    fn close_question(&self, question: &Question, result: &str) {
        let text = format!("{}\n\n→ {result}", question.text);
        if let Err(e) = self.channel.edit(&self.id, &question.message, &text) {
            self.log(&e);
        }
    }

    fn send_file(&mut self, path: &str) {
        let result = files::load(&self.workspace, path, self.channel.upload_limit())
            .and_then(|(name, data)| self.channel.upload(&self.id, &name, &data));
        if let Err(e) = result {
            self.say(&format!("⚠ {e}"));
        }
    }

    fn say(&mut self, text: &str) {
        self.send(text, Style::Plain);
    }

    fn send(&mut self, text: &str, style: Style) {
        let message = Outbound {
            text,
            style,
            buttons: &[],
        };
        if let Err(e) = self.channel.send(&self.id, message) {
            self.log(&e);
            self.keep(text, style);
        }
    }

    fn keep(&mut self, text: &str, style: Style) {
        self.unsent.push(Unsent {
            text: text.to_string(),
            style,
            attempts: 1,
        });
    }

    fn log(&self, error: &str) {
        eprintln!(
            "[gateway] {} chat {}: {error}",
            self.channel.name(),
            self.id
        );
    }
}

fn plain(text: &str) -> Outbound<'_> {
    Outbound {
        text,
        style: Style::Plain,
        buttons: &[],
    }
}

/// Text the user decides about. Characters that show nothing or turn the
/// reading direction appear as `\u{202e}`: `report.txt.exe` could look like
/// `report.exe.txt`.
fn visible(text: &str) -> String {
    let hidden = |c: char| {
        (c.is_control() && c != '\n' && c != '\t')
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match hidden(c) {
            true => out.extend(c.escape_unicode()),
            false => out.push(c),
        }
    }
    out
}

/// `/get a.txt` → `("get", "a.txt")`. In groups clients append the name of the
/// bot (`/stop@my_bot`). A path such as `/srv/x` is no command.
fn command(text: &str) -> Option<(String, &str)> {
    let rest = text.strip_prefix('/')?;
    let (word, argument) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let name = word.split('@').next().unwrap_or_default();
    let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| (name.to_lowercase(), argument.trim()))
}

fn shorten(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
#[path = "chat_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
mod delivery_tests;
