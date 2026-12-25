//! agentkit als **ACP-Agent** (Agent Client Protocol) — der Weg in Editoren wie
//! Zed, die einen Agenten als Kindprozess starten und über stdio mit ihm reden.
//!
//! JSON-RPC, eine Nachricht je Zeile. Der Editor ruft `initialize`,
//! `session/new` (mit dem Projektverzeichnis) und `session/prompt`; der Agent
//! antwortet mit `session/update`-Benachrichtigungen (Text, Tool-Aufrufe, Plan)
//! und am Ende mit dem `stopReason`. Braucht `run_shell` eine Freigabe, fragt
//! der Agent per `session/request_permission` zurück — der Editor zeigt den
//! Dialog.
//!
//! The executable uses [`serve_with_options`] over stdio and TCP. It enables
//! image prompts when a provider is configured. The text-only [`serve`] and
//! [`serve_netz`] entry points keep their original capabilities.
//!
//! With [`serve_sessions`] and [`ServerOptions::stored_sessions`] the history of
//! a session is kept in a file after each turn, and `session/load` continues it,
//! also over a new connection or in a new process. A turn that is still ending
//! when its connection is gone does not overwrite what was stored since.
//!
//! Each turn runs on a worker so the reader can still handle permission
//! replies, cancellation and further `session/prompt` requests. Overlapping
//! text prompts in one session join the active run and share its stop reason
//! while the selected mode and the worker agree on read-only planning.
//! Inline images require a new turn. No image URI is dereferenced.
//!
//! **Modi.** `session/new` meldet die drei Sitzungs-Modi ([`SessionMode`]:
//! nachfragen, auto, plan), der Editor wechselt per `session/set_mode`. In
//! `auto` fragt die Shell-Freigabe nicht mehr nach. In `plan` erzeugt ein
//! Prompt nur einen Plan; danach fragt der Agent per
//! `session/request_permission`, ob und mit welcher Freigabe er ihn umsetzt —
//! „weiter planen" lässt den Plan stehen, der nächste Prompt ist dann eine
//! Anmerkung dazu. Jeder Moduswechsel des Agenten geht als
//! `current_mode_update` an den Editor.
//!
//! Der Kern bleibt unberührt: das Modul ist ein Frontend wie CLI und TUI — es
//! abonniert den [`EventBus`] und übersetzt [`AgentEvent`]s in Protokoll-
//! Nachrichten. Den Agenten selbst baut der Aufrufer ([`AgentFactory`]), damit
//! er dieselben Werkzeuge bekommt wie auf der Kommandozeile.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, Read, Seek, Write};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};

use crate::agent::{new_cancel, Agent, Cancel};
use crate::app::SessionMode;
use crate::coding::{ApprovalRequest, ApproveFn};
use crate::events::{AgentEvent, EventBus, EventData, DONE};
use crate::file_lock::FileLock;
use crate::jsonrpc::{self, Peer, RpcError};
use crate::memory::{content, role, truncate};
use crate::strategy::{
    is_plan, planned_task, revision_prompt, run_user_turn, PlanningParams, RunStrategy, TurnSource,
};

/// Protokollversion (ACP zählt ganzzahlig).
const PROTOCOL_VERSION: u64 = 1;

/// So viel eines Tool-Ergebnisses geht in die Anzeige des Editors.
const MAX_TOOL_OUTPUT: usize = 4_000;

/// Abstand der Lebenszeichen für laufende Tool-Aufrufe.
///
/// ACP-Clients wie omnigent brechen einen Prompt nach einer Leerlauf-Frist ab
/// (dort 300 s ohne jede Nachricht des Agenten). Ein einzelnes langes Tool
/// (großes `grep`, `run_shell`) sendet zwischen `tool_call` und Ergebnis nichts —
/// ohne Heartbeat reißt die Frist, obwohl der Agent arbeitet. 30 s lässt zehn
/// Nachrichten Spielraum und ist für den Client nicht spürbar.
const TOOL_HEARTBEAT: Duration = Duration::from_secs(30);

/// Baut den Agenten einer neuen Sitzung: Arbeitsverzeichnis des Editors und der
/// Freigabe-Callback, der beim Editor nachfragt.
pub type AgentFactory = Arc<dyn Fn(&str, ApproveFn) -> Result<Agent, String> + Send + Sync>;

/// What a [`SessionFactory`] needs to open a session.
pub struct SessionRequest<'a> {
    /// Working directory of the client.
    pub cwd: &'a str,
    /// Sent by the client when `resume` is set, so it is untrusted.
    pub id: &'a str,
    /// Continue the stored session `id` instead of starting it.
    pub resume: bool,
    pub approve: ApproveFn,
}

/// Builds the agent of a session and names the file for its history (`None` =
/// not stored). To resume, the agent already has the stored history.
pub type SessionFactory =
    Arc<dyn Fn(SessionRequest) -> Result<(Agent, Option<PathBuf>), String> + Send + Sync>;

/// A factory whose sessions end with the connection.
pub fn unstored(factory: AgentFactory) -> SessionFactory {
    Arc::new(move |session| Ok((factory(session.cwd, session.approve)?, None)))
}

/// A permission dialog can require a human decision. Allow five minutes,
/// even if the editor keeps the connection open without answering.
/// [`ServerOptions::permission_timeout`] changes it.
const EDITOR_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// Messages of the editor that may wait for the main loop. When the queue is
/// full the reader thread blocks, so an editor that floods requests is slowed
/// down through the pipe instead of filling memory.
const INBOX_CAPACITY: usize = 256;

const WORKER_FAILED: &str = "The agent worker failed. Start a new session.";

/// Prompt threads and the main loop share the connection to the editor.
struct Wire {
    peer: Peer,
    request_timeout: Duration,
}

impl Wire {
    fn new(out: impl Write + Send + 'static) -> Self {
        Wire {
            peer: Peer::new(out),
            request_timeout: EDITOR_REQUEST_TIMEOUT,
        }
    }

    fn send(&self, msg: &Value) {
        // Ein geschlossener stdout heißt: der Editor ist weg. Dann gibt es
        // niemanden mehr, dem ein Fehler zu melden wäre.
        let _ = self.peer.send(msg);
    }

    fn respond(&self, id: &Value, result: Value) {
        self.send(&jsonrpc::result_msg(id, result));
    }

    fn error(&self, id: &Value, code: i64, message: &str) {
        self.send(&jsonrpc::error_msg(id, code, message));
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(&jsonrpc::notification(method, params));
    }

    /// A timeout denies shell permission or leaves the plan pending.
    /// The peer drops late replies without closing other sessions.
    fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.peer
            .request(method, params, Some(self.request_timeout))
            .map_err(|e| match e {
                RpcError::Remote(e) => e.to_string(),
                RpcError::Closed => "Editor connection closed".to_string(),
                RpcError::Cancelled => "Editor request cancelled".to_string(),
                RpcError::Timeout => format!("Editor request timed out: {method}"),
            })
    }
}

struct ActivePrompt {
    cancel: Cancel,
    run: crate::RunHandle,
    planning: bool,
    requests: Vec<Value>,
}

/// One worker owns the agent and cancellation applies to all joined prompts.
struct Session {
    agent: Mutex<Option<Agent>>,
    cancel: Mutex<Option<ActivePrompt>>,
    /// Geteilt mit dem Freigabe-Callback: in `auto` fragt er nicht nach.
    mode: Arc<Mutex<SessionMode>>,
    /// Ein Plan, den der Nutzer „weiter planen" ließ: (Auftrag, Plan-Text).
    pending_plan: Mutex<Option<(String, String)>>,
}

impl Session {
    fn cancel(&self) {
        if let Some(active) = self.cancel.lock().unwrap().as_ref() {
            active.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Not once the worker has failed: nothing can run in this session then.
    fn is_open(&self) -> bool {
        self.cancel.lock().unwrap().is_some() || self.agent.lock().unwrap().is_some()
    }
}

/// The file with the history of a session. A worker whose connection is gone
/// can still be busy when the client continues the session over a new one, in
/// this process or another. So `<file>.owner` next to it names the connection
/// that loaded the session last, and only that one stores it.
struct HistoryFile {
    path: PathBuf,
    /// The name of this connection in the owner file.
    name: String,
    /// [`HistoryFile::content`] as this connection knows it. Other programs do
    /// not look at the owner, e.g. a terminal that continues the session.
    known: Mutex<Option<u64>>,
}

impl HistoryFile {
    fn new(path: PathBuf) -> Self {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let name = format!(
            "{}-{}-{}",
            now.map_or(0, |d| d.as_nanos()),
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        HistoryFile {
            path,
            name,
            known: Mutex::default(),
        }
    }

    /// Takes over a stored session: from now on no earlier connection writes
    /// it, also if its turn is still ending.
    fn take_over(&self) -> Result<(), String> {
        let owner = self.lock_owner()?;
        write_owner(&owner, &self.name).map_err(|e| e.to_string())?;
        *self.known.lock().unwrap() = self.content();
        Ok(())
    }

    /// Stores the history of `agent`, unless the session was continued
    /// elsewhere. The lock is held until the file is in place.
    fn save(&self, agent: &Agent) -> Result<(), String> {
        let owner = self.lock_owner()?;
        let mut name = String::new();
        owner
            .file()
            .read_to_string(&mut name)
            .map_err(|e| e.to_string())?;
        let mut known = self.known.lock().unwrap();
        let content = self.content();
        // Without a file there is nothing to lose.
        let changed = content.is_some() && content != *known;
        if changed || !(name.is_empty() || name == self.name) {
            return Err("it was continued elsewhere".into());
        }
        // The first save of a new session, or somebody tidied up.
        if name.is_empty() {
            write_owner(&owner, &self.name).map_err(|e| e.to_string())?;
        }
        agent.memory.save(&self.path.to_string_lossy())?;
        *known = self.content();
        Ok(())
    }

    /// Tells two contents of the file apart. `None` = there is none.
    fn content(&self) -> Option<u64> {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::fs::read(&self.path).ok()?.hash(&mut hasher);
        Some(hasher.finish())
    }

    /// Opens the owner file and locks it. Others hold the lock only while they
    /// write one history. Without it (a file system without locks) the checks
    /// still hold, only not for two writes in the same moment.
    fn lock_owner(&self) -> Result<FileLock, String> {
        let mut path = self.path.clone().into_os_string();
        path.push(".owner");
        let at = |e: std::io::Error| format!("{}: {e}", Path::new(&path).display());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(at)?;
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let lock = FileLock::new(options.open(&path).map_err(at)?);
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(lock.try_lock(), Ok(false)) {
            if Instant::now() >= deadline {
                return Err("its file is in use".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(lock)
    }
}

fn write_owner(lock: &FileLock, name: &str) -> std::io::Result<()> {
    let mut file = lock.file();
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(name.as_bytes())
}

/// Shows the client a loaded history the way it was streamed at first.
fn replay_history(messages: &[Value], wire: &Wire, sid: &str) {
    let update = |u: Value| wire.notify("session/update", json!({"sessionId": sid, "update": u}));
    for message in messages {
        let text = content(message);
        let chunk = match role(message) {
            "user" => "user_message_chunk",
            "assistant" => "agent_message_chunk",
            "tool" => {
                update(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": message["tool_call_id"],
                    "status": "completed",
                    "content": [{"type": "content", "content": {"type": "text", "text": truncate(text, MAX_TOOL_OUTPUT)}}],
                }));
                continue;
            }
            _ => continue,
        };
        if !text.is_empty() {
            update(json!({"sessionUpdate": chunk, "content": {"type": "text", "text": text}}));
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let name = call["function"]["name"].as_str().unwrap_or_default();
            let args = call["function"]["arguments"].as_str().unwrap_or_default();
            let args: Value = serde_json::from_str(args).unwrap_or_default();
            update(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call["id"],
                "title": tool_title("", name, &args),
                "kind": tool_kind(name),
                "status": "in_progress",
                "rawInput": args,
            }));
        }
    }
}

/// Die Modi, wie `session/new` sie dem Editor anbietet.
fn modes_json(current: SessionMode) -> Value {
    let modus = |m: SessionMode, name: &str, beschreibung: &str| json!({"id": m.label(), "name": name, "description": beschreibung});
    json!({
        "currentModeId": current.label(),
        "availableModes": [
            modus(SessionMode::Ask, "Nachfragen", "Jeder Shell-Befehl wird bestätigt."),
            modus(SessionMode::Auto, "Auto", "Shell-Befehle laufen ohne Rückfrage."),
            modus(SessionMode::Plan, "Plan", "Nur planen (nur lesende Werkzeuge), danach über die Umsetzung entscheiden."),
        ],
    })
}

/// Meldet dem Editor einen Moduswechsel, den der Agent selbst vorgenommen hat.
fn notify_mode(wire: &Wire, sid: &str, mode: SessionMode) {
    wire.notify(
        "session/update",
        json!({"sessionId": sid, "update": {"sessionUpdate": "current_mode_update", "currentModeId": mode.label()}}),
    );
}

/// Bedient einen Editor über `input`/`output`, bis dieser die Verbindung
/// schließt. Laufende Aufträge werden danach noch zu Ende geführt.
pub fn serve(
    factory: AgentFactory,
    strategy: RunStrategy,
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
    version: &str,
) {
    serve_with_options(
        factory,
        strategy,
        input,
        output,
        version,
        ServerOptions::default(),
    );
}

/// Wie [`serve`], aber für eine Netzverbindung: endet sie, werden laufende
/// Aufträge abgebrochen statt zu Ende geführt.
///
/// Über stdio ist der Editor der Elternprozess — sein Ende ist auch das Ende
/// des Agenten. Ein Server läuft dagegen weiter; ohne den Abbruch arbeitete
/// ein Agent nach einem Verbindungsabbruch unbeaufsichtigt weiter, und niemand
/// könnte ihn mehr stoppen oder eine Freigabe beantworten.
pub fn serve_netz(
    factory: AgentFactory,
    strategy: RunStrategy,
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
    version: &str,
) {
    serve_with_options(
        factory,
        strategy,
        input,
        output,
        version,
        ServerOptions {
            cancel_on_disconnect: true,
            ..Default::default()
        },
    );
}

/// In the `_meta` of `session/prompt`: the text says enough without the images,
/// for example because it names their files. A model that refuses them then gets
/// only the text.
pub const IMAGES_OPTIONAL: &str = "agentkit/imagesOptional";

/// In the `_meta` of an `agent_message_chunk`: a note of agentkit and not part
/// of the answer.
pub const NOTE: &str = "agentkit/note";

/// Settings known at initialization, before the editor creates a session.
#[derive(Clone, Copy, Default)]
pub struct ServerOptions {
    /// Advertise and accept inline images only when the factory supports them.
    pub images: bool,
    /// Stop outstanding work if a network client disconnects.
    pub cancel_on_disconnect: bool,
    /// An unanswered permission request is denied after this time. `None` =
    /// five minutes.
    pub permission_timeout: Option<Duration>,
    /// Offer `session/load`. Needs a factory that stores its sessions, see
    /// [`serve_sessions`].
    pub stored_sessions: bool,
}

/// Serve a single ACP connection with explicit prompt and disconnect policies.
pub fn serve_with_options(
    factory: AgentFactory,
    strategy: RunStrategy,
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
    version: &str,
    options: ServerOptions,
) {
    let options = ServerOptions {
        stored_sessions: false,
        ..options
    };
    serve_sessions(unstored(factory), strategy, input, output, version, options);
}

/// Like [`serve_with_options`], with a factory that can store sessions.
pub fn serve_sessions(
    factory: SessionFactory,
    strategy: RunStrategy,
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
    version: &str,
    options: ServerOptions,
) {
    let mut wire = Wire::new(output);
    if let Some(timeout) = options.permission_timeout {
        wire.request_timeout = timeout;
    }
    let wire = Arc::new(wire);
    // Antworten auf eigene Rückfragen stellt der Lese-Thread direkt zu; alles
    // andere kommt hier an. Am Ende der Verbindung werden wartende Rückfragen
    // gelöst, sonst hinge ein Auftrag für immer an einer Freigabe.
    let (tx, inbox) = sync_channel(INBOX_CAPACITY);
    jsonrpc::spawn_reader(input, &wire.peer, Some(tx));
    // `--mode plan` (bzw. `-s planning`) heißt: jede Sitzung startet im Modus
    // PLAN; umgesetzt wird dann mit der Standard-Strategie.
    let (start_mode, strategy) = if matches!(strategy, RunStrategy::Planning(_)) {
        (SessionMode::Plan, RunStrategy::default())
    } else {
        (SessionMode::Ask, strategy)
    };
    let mut sessions: HashMap<String, Arc<Session>> = HashMap::new();
    let mut files: HashMap<String, Arc<HistoryFile>> = HashMap::new();
    let mut auftraege: Vec<std::thread::JoinHandle<()>> = Vec::new();

    for msg in inbox {
        let id = msg.get("id").cloned();
        let params = &msg["params"];
        match (msg["method"].as_str().unwrap_or(""), id) {
            ("initialize", Some(id)) => wire.respond(
                &id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "agentCapabilities": {
                        "loadSession": options.stored_sessions,
                        "promptCapabilities": {"image": options.images, "audio": false, "embeddedContext": true},
                    },
                    "authMethods": [],
                    "agentInfo": {"name": "agentkit", "version": version},
                }),
            ),
            ("authenticate", Some(id)) => wire.respond(&id, json!({})),
            (method @ ("session/new" | "session/load"), Some(id))
                if method == "session/new" || options.stored_sessions =>
            {
                let cwd = params["cwd"].as_str().unwrap_or(".").to_string();
                let resume = method == "session/load";
                let sid = if resume {
                    params["sessionId"].as_str().unwrap_or("").to_string()
                } else if options.stored_sessions {
                    crate::sessions::new_session_id()
                } else {
                    format!("sitzung-{}", sessions.len() + 1)
                };
                // Two agents must not write one history. A session whose
                // worker failed has no agent and may be loaded again.
                if sessions.get(&sid).is_some_and(|s| s.is_open()) {
                    wire.error(&id, -32602, &format!("Session '{sid}' is already open."));
                    continue;
                }
                let mode = Arc::new(Mutex::new(start_mode));
                let approve = permission_asker(wire.clone(), sid.clone(), mode.clone());
                let request = SessionRequest {
                    cwd: &cwd,
                    id: &sid,
                    resume,
                    approve,
                };
                match factory(request) {
                    Ok((agent, file)) => {
                        if resume {
                            replay_history(&agent.memory.messages, &wire, &sid);
                        }
                        if let Some(file) = file.map(HistoryFile::new) {
                            if resume {
                                if let Err(e) = file.take_over() {
                                    eprintln!("[WARN] acp: session {sid} is not taken over: {e}");
                                }
                            }
                            files.insert(sid.clone(), Arc::new(file));
                        }
                        sessions.insert(
                            sid.clone(),
                            Arc::new(Session {
                                agent: Mutex::new(Some(agent)),
                                cancel: Mutex::new(None),
                                mode,
                                pending_plan: Mutex::new(None),
                            }),
                        );
                        let mut result = json!({"modes": modes_json(start_mode)});
                        if !resume {
                            result["sessionId"] = json!(sid);
                        }
                        wire.respond(&id, result);
                    }
                    Err(e) => wire.error(&id, -32603, &e),
                }
            }
            ("session/prompt", Some(id)) => {
                let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                let Some(session) = sessions.get(&sid).cloned() else {
                    wire.error(&id, -32602, &format!("unbekannte Sitzung '{sid}'"));
                    continue;
                };
                let (task, mut images) = match parse_prompt(&params["prompt"], options.images) {
                    Ok(prompt) => prompt,
                    Err(error) => {
                        wire.error(&id, -32602, &error);
                        continue;
                    }
                };
                images.optional = params["_meta"][IMAGES_OPTIONAL] == true;
                let mut active = session.cancel.lock().unwrap();
                let planning = *session.mode.lock().unwrap() == SessionMode::Plan;
                if let Some(prompt) = active.as_mut() {
                    if !images.is_empty() {
                        wire.error(&id, -32602, "Wait for the current turn to finish before sending images.");
                        continue;
                    }
                    if planning != prompt.planning {
                        wire.error(&id, -32602, "Plan mode changed. Wait for the current turn to finish.");
                        continue;
                    }
                    match prompt.run.inject_user_message(&task) {
                        Ok(()) => prompt.requests.push(id),
                        Err(error) => wire.error(&id, -32602, error),
                    }
                    continue;
                }
                let Some(mut agent) = session.agent.lock().unwrap().take() else {
                    wire.error(&id, -32603, WORKER_FAILED);
                    continue;
                };
                let cancel = new_cancel();
                let first = if planning {
                    RunStrategy::Planning(PlanningParams::default())
                } else {
                    strategy
                };
                *active = Some(ActivePrompt {
                    cancel: cancel.clone(),
                    run: first.prepare_input(&agent, &cancel),
                    planning,
                    requests: vec![id],
                });
                drop(active);
                let wire = wire.clone();
                let file = files.get(&sid).cloned();
                auftraege.push(std::thread::spawn(move || {
                    // Before the first turn too: other state of a session
                    // counts as orphaned as long as its file does not exist
                    // (`sweep_context_dirs`).
                    let save = |agent: &Agent| {
                        if let Some(file) = &file {
                            if let Err(e) = file.save(agent) {
                                eprintln!("[WARN] acp: session {sid} is not stored: {e}");
                            }
                        }
                    };
                    if file.as_ref().is_some_and(|file| !file.path.exists()) {
                        save(&agent);
                    }
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        agent.with_prompt_images(images, |agent| {
                            run_turn(agent, &task, &sid, &cancel, &strategy, &wire, &session)
                        })
                    }));
                    let mut active = session.cancel.lock().unwrap();
                    let prompt = active.take().unwrap();
                    let result = match result {
                        Ok(result) => {
                            save(&agent);
                            *session.agent.lock().unwrap() = Some(agent);
                            result
                        }
                        Err(_) => {
                            // A panic can leave open tool calls or a temporary registry.
                            // Retire this session rather than reuse that state.
                            cancel.store(true, Ordering::SeqCst);
                            prompt.run.stop_background();
                            prompt.run.release();
                            Err(WORKER_FAILED.into())
                        }
                    };
                    drop(active);
                    for id in prompt.requests {
                        match &result {
                            Ok(stop) => wire.respond(&id, json!({"stopReason": stop})),
                            Err(e) => wire.error(&id, -32603, e),
                        }
                    }
                }));
            }
            ("session/set_mode", Some(id)) => {
                let sid = params["sessionId"].as_str().unwrap_or("");
                let wert = params["modeId"].as_str().unwrap_or("");
                match (sessions.get(sid), SessionMode::parse(wert)) {
                    (Some(session), Some(mode)) => {
                        *session.mode.lock().unwrap() = mode;
                        // Außerhalb von PLAN ergibt ein offener Plan keinen Sinn mehr.
                        if mode != SessionMode::Plan {
                            *session.pending_plan.lock().unwrap() = None;
                        }
                        wire.respond(&id, json!({}));
                    }
                    (None, _) => wire.error(&id, -32602, &format!("unbekannte Sitzung '{sid}'")),
                    (_, None) => wire.error(&id, -32602, &format!("unbekannter Modus '{wert}'")),
                }
            }
            ("session/cancel", _) => {
                let sid = params["sessionId"].as_str().unwrap_or("");
                if let Some(session) = sessions.get(sid) {
                    session.cancel();
                }
            }
            (other, Some(id)) => wire.error(&id, -32601, &format!("unbekannte Methode '{other}'")),
            // Unbekannte Benachrichtigungen: nichts zu tun.
            (_, None) => {}
        }
    }
    if options.cancel_on_disconnect {
        for session in sessions.values() {
            session.cancel();
        }
    }
    for t in auftraege {
        let _ = t.join();
    }
    // Die Verbindung ist zu: jede Sitzung ist damit zu Ende.
    for session in sessions.values() {
        if let Some(agent) = session.agent.lock().unwrap().as_ref() {
            if let Some(ende) = agent.on_session_end.clone() {
                ende(agent);
            }
        }
    }
}

/// The approval callback of a session: asks the editor. "Always allow" holds
/// for the program (first word) in this session, like `[i]mmer` in the CLI.
/// For a chain (`cd x && cargo build`) it remembers the programs of all parts,
/// and the chain runs without a question only if all of them are allowed. An
/// allowed `web_fetch` allows no shell command of that name, nor the reverse
/// ([`crate::config::shell_programme`]).
fn permission_asker(wire: Arc<Wire>, sid: String, mode: Arc<Mutex<SessionMode>>) -> ApproveFn {
    let erlaubt: Arc<Mutex<HashSet<String>>> = Arc::default();
    let zaehler = Arc::new(AtomicU64::new(1));
    Arc::new(move |command: &str| {
        // Leitplanken greifen VOR diesem Callback (siehe `coding.rs`) — `auto`
        // überspringt nur die Rückfrage, nicht ein `deny`.
        if *mode.lock().unwrap() == SessionMode::Auto {
            return true;
        }
        let programme = crate::config::shell_programme(command);
        let programm = crate::visible_text(&programme.join(", "));
        if crate::config::ohne_rueckfrage(command, |p| erlaubt.lock().unwrap().contains(p)) {
            return true;
        }
        // Only the asking tool decides how the request is shown. The command
        // text must not: a shell command can start with `web_fetch` too.
        let (title, kind, raw_input) = match ApprovalRequest::for_command(command) {
            Some(request) if request.tool == "web_fetch" => (
                format!("Fetch: {}", request.text),
                "fetch",
                json!({"url": request.text}),
            ),
            _ => (
                format!("Shell: {command}"),
                "execute",
                json!({"command": command}),
            ),
        };
        let n = zaehler.fetch_add(1, Ordering::SeqCst);
        let antwort = wire.request(
            "session/request_permission",
            json!({
                "sessionId": sid,
                "toolCall": {
                    "toolCallId": format!("freigabe-{n}"),
                    "title": crate::visible_text(&title),
                    "kind": kind,
                    "status": "pending",
                    "rawInput": raw_input,
                },
                "options": [
                    {"optionId": "allow_once", "name": "Erlauben", "kind": "allow_once"},
                    {"optionId": "allow_always", "name": format!("Immer erlauben ({programm})"), "kind": "allow_always"},
                    {"optionId": "reject_once", "name": "Ablehnen", "kind": "reject_once"},
                ],
            }),
        );
        match antwort
            .ok()
            .as_ref()
            .and_then(|r| r["outcome"]["optionId"].as_str())
        {
            Some("allow_once") => true,
            Some("allow_always") => {
                erlaubt.lock().unwrap().extend(programme);
                true
            }
            // Abgelehnt, abgebrochen oder Verbindung weg: nicht ausführen.
            _ => false,
        }
    })
}

/// Ein Prompt im Modus der Sitzung. Außerhalb von PLAN ein normaler Auftrag;
/// in PLAN erst die Planung (oder ihre Überarbeitung, wenn ein Plan offen ist),
/// dann die Freigabe-Frage — bei „ja" läuft die Umsetzung im selben Prompt.
fn run_turn(
    agent: &mut Agent,
    task: &str,
    sid: &str,
    cancel: &Cancel,
    strategy: &RunStrategy,
    wire: &Arc<Wire>,
    session: &Session,
) -> Result<&'static str, String> {
    // A mode change between dispatch and worker startup must not change
    // the tool permissions of a prompt that has already been accepted.
    let planning = session.cancel.lock().unwrap().as_ref().map_or_else(
        || *session.mode.lock().unwrap() == SessionMode::Plan,
        |prompt| prompt.planning,
    );
    if !planning {
        return run_prompt(agent, task, sid, cancel, strategy, wire).map(|(stop, _)| stop);
    }
    let offen = session.pending_plan.lock().unwrap().take();
    let (original, prompt) = match offen {
        Some((original, plan)) => {
            let (prompt, start) = revision_prompt(&original, &plan, task);
            agent.prompt_images.prepend(start);
            (original, prompt)
        }
        None => (task.to_string(), task.to_string()),
    };
    let planning = RunStrategy::Planning(PlanningParams::default());
    let (stop, plan) = run_prompt(agent, &prompt, sid, cancel, &planning, wire)?;
    if stop != "end_turn" || !is_plan(&plan) {
        return Ok(stop);
    }
    let shown = crate::visible_text(&plan);
    let antwort = wire.request(
        "session/request_permission",
        json!({
            "sessionId": sid,
            "toolCall": {
                "toolCallId": format!("plan-{}", wire.peer.next_id()),
                "title": "Plan umsetzen?",
                "kind": "switch_mode",
                "status": "pending",
                "content": [{"type": "content", "content": {"type": "text", "text": shown}}],
            },
            "options": [
                {"optionId": "plan_auto", "name": "Ja, Befehle automatisch", "kind": "allow_always"},
                {"optionId": "plan_ask", "name": "Ja, Befehle bestätigen", "kind": "allow_once"},
                {"optionId": "plan_reject", "name": "Nein, weiter planen", "kind": "reject_once"},
            ],
        }),
    );
    let mode = match antwort
        .ok()
        .as_ref()
        .and_then(|r| r["outcome"]["optionId"].as_str())
    {
        Some("plan_auto") => SessionMode::Auto,
        Some("plan_ask") => SessionMode::Ask,
        // „Weiter planen", Abbruch oder Verbindung weg: der Plan bleibt offen,
        // der nächste Prompt ist eine Anmerkung dazu.
        _ => {
            *session.pending_plan.lock().unwrap() = Some((original, plan));
            return Ok(stop);
        }
    };
    {
        let mut active = session.cancel.lock().unwrap();
        *session.mode.lock().unwrap() = mode;
        if let Some(prompt) = active.as_mut() {
            prompt.planning = false;
        }
    }
    notify_mode(wire, sid, mode);
    run_prompt(
        agent,
        &planned_task(&original, &plan),
        sid,
        cancel,
        strategy,
        wire,
    )
    .map(|(stop, _)| stop)
}

/// Führt einen Auftrag aus und streamt seine Ereignisse als `session/update`.
/// `Ok((stopReason, Antwort))` oder `Err` mit der Fehlermeldung, wenn das
/// Modell nicht erreichbar war.
fn run_prompt(
    agent: &mut Agent,
    task: &str,
    sid: &str,
    cancel: &Cancel,
    strategy: &RunStrategy,
    wire: &Arc<Wire>,
) -> Result<(&'static str, String), String> {
    let bus = EventBus::new();
    let events = bus.subscribe();
    let forward = {
        let (wire, sid) = (wire.clone(), sid.to_string());
        std::thread::spawn(move || forward_events(events, &wire, &sid))
    };
    let tokens = agent.turn_token_limit.map(|limit| {
        let (events, cancel) = (bus.subscribe(), cancel.clone());
        std::thread::spawn(move || stop_over_limit(events, limit, &cancel))
    });
    let result = catch_unwind(AssertUnwindSafe(|| {
        run_user_turn(
            agent,
            task,
            &bus,
            -1,
            Some(cancel),
            TurnSource::Model(*strategy),
        )
    }));
    // The run handle still owns a bus clone after a panic. End the stream
    // explicitly so failed tool updates precede the prompt error replies.
    if result.is_err() {
        cancel.store(true, Ordering::SeqCst);
        bus.publish(AgentEvent::new(DONE, EventData::Done));
    }
    drop(bus);
    let letzter_fehler = forward.join().unwrap_or_default();
    let used = tokens.and_then(|t| t.join().unwrap_or_default());
    let say = |text: String| {
        wire.notify(
            "session/update",
            json!({
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk",
                           "content": {"type": "text", "text": text}}
            }),
        );
    };
    let final_ = match result.unwrap_or_else(|panic| resume_unwind(panic)) {
        Ok(answer) => answer,
        Err(reason) => {
            say(reason);
            return Ok(("cancelled", crate::agent::ABGEBROCHEN.into()));
        }
    };
    // Also if the answer was complete before the stop took effect.
    if let Some(used) = used {
        let limit = agent.turn_token_limit.unwrap_or_default();
        say(format!(
            "\n\nToken limit: this turn used {used} tokens, the limit is {limit}."
        ));
        return Ok(("max_tokens", final_));
    }
    let stop = match final_.as_str() {
        "(abgebrochen)" => "cancelled",
        "(max_steps erreicht)" => "max_turn_requests",
        // A stop during the pause before a retry leaves the error of the last
        // call behind. ACP wants `cancelled` after every `session/cancel`.
        "(keine Antwort)" if cancel.load(Ordering::SeqCst) => "cancelled",
        "(keine Antwort)" => return Err(letzter_fehler.unwrap_or_else(|| final_.clone())),
        _ => "end_turn",
    };
    Ok((stop, final_))
}

/// Presses stop once the agents of a turn together report more than `limit`
/// tokens. Returns their number at the end of the turn, or `None` if the turn
/// stayed within the limit or somebody else had pressed stop before.
fn stop_over_limit(events: Receiver<AgentEvent>, limit: u64, cancel: &Cancel) -> Option<u64> {
    let mut used = 0;
    let mut stopped_here = false;
    for event in events {
        if let EventData::TokenUsage(usage) = &event.data {
            let before = used;
            used += usage.total();
            if before <= limit && used > limit {
                stopped_here = !cancel.swap(true, Ordering::SeqCst);
            }
        }
        if event.etype == DONE && event.source.is_empty() {
            break;
        }
    }
    stopped_here.then_some(used)
}

/// Übersetzt den Ereignisstrom bis zum Root-DONE. Gibt den letzten harten
/// Fehler (Modell/Netz) zurück — der wird zur Fehlermeldung des Auftrags.
fn forward_events(events: Receiver<AgentEvent>, wire: &Wire, sid: &str) -> Option<String> {
    forward_events_with_heartbeat(events, wire, sid, TOOL_HEARTBEAT)
}

/// [`forward_events`] mit einstellbarem Heartbeat-Abstand (Tests nehmen
/// Millisekunden statt [`TOOL_HEARTBEAT`]). Solange ein Tool-Aufruf offen ist,
/// bekommt er je Intervall ein `in_progress`-Update; ohne offenen Aufruf bleibt
/// die Leitung still.
///
/// Der Takt hängt an einer festen Frist, nicht am letzten Ereignis: Ereignisse,
/// die nicht auf die Leitung gehen (Text eines Sub-Agenten, `step`), kommen
/// während eines langen `task` laufend an — eine Frist, die sich an jedem davon
/// neu startete, liefe nie ab, und der Client sähe trotzdem nichts.
fn forward_events_with_heartbeat(
    events: Receiver<AgentEvent>,
    wire: &Wire,
    sid: &str,
    heartbeat: Duration,
) -> Option<String> {
    let update = |u: Value| wire.notify("session/update", json!({"sessionId": sid, "update": u}));
    let mut gestreamt = false;
    let mut letzter_fehler = None;
    // Aufrufe, die ein `tool_call` hatten, aber noch kein Ergebnis (Reihenfolge
    // des Eintreffens, damit die Heartbeats deterministisch sind). Ein Heartbeat
    // kann nie NACH dem Abschluss-Update seines Aufrufs liegen: beides schreibt
    // nur dieser Thread, und der Aufruf fliegt vor dem Abschluss hier raus.
    let mut offen: Vec<String> = Vec::new();
    let mut faellig = Instant::now() + heartbeat;
    loop {
        let empfangen = events.recv_timeout(faellig.saturating_duration_since(Instant::now()));
        // Auch nach einem Ereignis prüfen: bei dauerndem Nachschub kommt
        // `recv_timeout` nie mit `Timeout` zurück.
        if Instant::now() >= faellig {
            for id in &offen {
                update(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": "in_progress",
                }));
            }
            faellig = Instant::now() + heartbeat;
        }
        let ev = match empfangen {
            Ok(ev) => ev,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let src = ev.source.as_str();
        if let Some(t) = ev.thinking_text() {
            if crate::strategy::is_main_agent(src, ev.task_id) {
                update(
                    json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": t}}),
                );
            }
            continue;
        }
        match &ev.data {
            EventData::Structured { kind, payload }
                if *kind == crate::USER_MESSAGE
                    && crate::strategy::is_main_agent(src, ev.task_id) =>
            {
                gestreamt = false;
                update(json!({"sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": payload["text"]}}));
            }
            EventData::Structured { kind, .. } if kind == crate::events::IMAGES_DROPPED => {
                update(json!({"sessionUpdate": "agent_message_chunk",
                    "_meta": {NOTE: true},
                    "content": {"type": "text",
                        "text": "The model did not take the image and works with the text only.\n\n"}}));
            }
            // Nur der Haupt-Agent spricht in den Chat; Helfer erscheinen über
            // ihre Tool-Aufrufe.
            EventData::TextDelta(t) if src.is_empty() => {
                gestreamt = true;
                update(
                    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}}),
                );
            }
            EventData::Final(t) if src.is_empty() && !gestreamt && !t.is_empty() => {
                update(
                    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}}),
                );
            }
            EventData::ToolCall { name, args } => {
                let id = tool_call_id(&ev);
                offen.push(id.clone());
                update(json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": tool_title(src, name, args),
                    "kind": tool_kind(name),
                    "status": "in_progress",
                    "rawInput": args,
                }));
            }
            EventData::ToolResult { result, .. } => {
                let id = tool_call_id(&ev);
                offen.retain(|o| *o != id);
                update(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": "completed",
                    "content": [{"type": "content", "content": {"type": "text", "text": truncate(result, MAX_TOOL_OUTPUT)}}],
                }));
            }
            EventData::Error {
                name: Some(_),
                error,
            } if !ev.call_id.is_empty() => {
                let id = tool_call_id(&ev);
                offen.retain(|o| *o != id);
                update(json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": "failed",
                    "content": [{"type": "content", "content": {"type": "text", "text": error}}],
                }));
            }
            // Der `task`-Aufruf, der den Sub-Agenten gestartet hat, ist im Editor
            // längst abgeschlossen („läuft im Hintergrund"). Das Ergebnis kommt
            // deshalb als eigener, sofort fertiger Eintrag — unter der
            // Hintergrund-ID, die auch im Verlauf des Agenten steht.
            EventData::BackgroundResult { id, kind, result } => update(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "title": format!("Hintergrund-Ergebnis {id} ({kind})"),
                "kind": "other",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": truncate(result, MAX_TOOL_OUTPUT)}}],
            })),
            EventData::Error { name: None, error } if src.is_empty() => {
                letzter_fehler = Some(error.clone());
            }
            EventData::Plan(steps) => update(json!({
                "sessionUpdate": "plan",
                "entries": steps.iter().map(|s| json!({
                    "content": s.step,
                    "priority": "medium",
                    "status": match s.status.as_str() {
                        "done" => "completed",
                        "in_progress" => "in_progress",
                        _ => "pending",
                    },
                })).collect::<Vec<_>>(),
            })),
            EventData::Planning(plan) => update(json!({
                "sessionUpdate": "plan",
                "approach": plan.approach,
                "constraints": plan.constraints,
                "rules": plan.rules,
                "entries": plan.steps.iter().map(|step| json!({
                    "content": step.step,
                    "priority": "medium",
                    "status": "pending",
                    "id": step.id,
                    "depends_on": step.depends_on,
                })).collect::<Vec<_>>(),
            })),
            _ if ev.etype == DONE && src.is_empty() => break,
            _ => {}
        }
    }
    // A call still open here never got a result (the run was aborted): close it,
    // or the editor shows it as running forever.
    for id in offen {
        update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "failed",
            "content": [{"type": "content", "content": {"type": "text", "text": "Run ended before the tool call finished."}}],
        }));
    }
    letzter_fehler
}

/// Eindeutig über alle Agenten: Sub-Agenten vergeben ihre IDs unabhängig vom
/// Orchestrator, gleiche IDs aus zwei Quellen sind also möglich.
fn tool_call_id(ev: &AgentEvent) -> String {
    if ev.source.is_empty() {
        ev.call_id.clone()
    } else {
        format!("{}#{}", ev.source, ev.call_id)
    }
}

/// Eine Zeile für den Editor: Werkzeug und sein wichtigstes Argument.
fn tool_title(source: &str, name: &str, args: &Value) -> String {
    let haupt = ["command", "path", "pattern", "query", "name", "url"]
        .iter()
        .find_map(|k| args[k].as_str())
        .map(|v| format!(": {}", truncate(v, 80)))
        .unwrap_or_default();
    let wer = source.split(':').next().filter(|s| !s.is_empty());
    match wer {
        Some(w) => format!("[{w}] {name}{haupt}"),
        None => format!("{name}{haupt}"),
    }
}

/// ACP-Kategorie eines Werkzeugs — der Editor wählt danach Symbol und Darstellung.
fn tool_kind(name: &str) -> &'static str {
    match name {
        "read_file" | "read_pdf" | "list_files" | "git_status" | "git_diff" | "git_log"
        | "git_show" | "read_skill" | "list_skills" | "recall" => "read",
        "grep" | "glob_files" | "repo_map" => "search",
        "web_fetch" => "fetch",
        "write_file" | "edit_file" => "edit",
        "run_shell" | "shell_start" => "execute",
        "update_plan" => "think",
        _ => "other",
    }
}

fn parse_prompt(
    prompt: &Value,
    allow_images: bool,
) -> Result<(String, crate::PromptImages), String> {
    let mut images = crate::PromptImages::default();
    let blocks = prompt.as_array().map(Vec::as_slice).unwrap_or_default();
    if !blocks.iter().any(|b| b["type"] == "image") {
        return Ok((prompt_text(prompt), images));
    }
    if !allow_images {
        return Err("This server does not accept images. Select a vision-capable model.".into());
    }
    let mut text = String::new();
    for block in blocks {
        if block["type"] == "image" {
            images.add_inline(block, text.len())?;
        } else if let Some(part) = text_block(block) {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&part);
        }
    }
    Ok((text, images))
}

fn prompt_text(prompt: &Value) -> String {
    prompt
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(text_block)
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn text_block(b: &Value) -> Option<String> {
    match b["type"].as_str()? {
        "text" => b["text"].as_str().map(String::from),
        "resource_link" => Some(format!("[Datei: {}]", b["uri"].as_str()?)),
        "resource" => {
            let r = &b["resource"];
            Some(format!(
                "Datei {}:\n```\n{}\n```",
                r["uri"].as_str().unwrap_or("?"),
                r["text"].as_str()?
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::Chunk;
    use crate::testing::FakeLlm;
    use crate::ToolRegistry;
    use std::io::{BufReader, Read};
    use std::sync::mpsc::channel;
    use std::sync::mpsc::Sender;

    /// Eingabe, die der Test zeilenweise nachschiebt — so kann er auf eine
    /// Rückfrage des Agenten antworten.
    struct Kanal(Receiver<Vec<u8>>, Vec<u8>);
    impl Read for Kanal {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.1.is_empty() {
                match self.0.recv() {
                    Ok(bytes) => self.1 = bytes,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.1.len());
            buf[..n].copy_from_slice(&self.1[..n]);
            self.1.drain(..n);
            Ok(n)
        }
    }

    /// Ausgabe, die der Test zeilenweise mitliest.
    #[derive(Clone)]
    struct Mitschnitt(Sender<Value>, Arc<Mutex<Vec<u8>>>);
    impl Write for Mitschnitt {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut puffer = self.1.lock().unwrap();
            puffer.extend_from_slice(buf);
            while let Some(pos) = puffer.iter().position(|b| *b == b'\n') {
                let zeile: Vec<u8> = puffer.drain(..=pos).collect();
                let _ = self.0.send(serde_json::from_slice(&zeile).unwrap());
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn rejected_prompt_sends_the_reason_before_returning_cancelled() {
        let (output, messages) = channel();
        let wire = Arc::new(Wire::new(Mitschnitt(output, Arc::default())));
        let mut agent = Agent::builder(Arc::new(FakeLlm::new(vec![]))).build();
        let hooks =
            crate::Hooks::from_json(r#"{"user_prompt":[{"command":"echo refused; exit 2"}]}"#)
                .unwrap();
        agent.hooks = Some(crate::WorkspaceHooks::new(
            Arc::new(hooks),
            &std::env::temp_dir(),
        ));
        let (stop, _) = run_prompt(
            &mut agent,
            "hello\0world",
            "session-a",
            &new_cancel(),
            &RunStrategy::default(),
            &wire,
        )
        .unwrap();
        assert_eq!(stop, "cancelled");
        let message = messages.try_recv().unwrap();
        assert_eq!(message["method"], "session/update");
        assert_eq!(message["params"]["sessionId"], "session-a");
        let update = &message["params"]["update"];
        assert_eq!(update["sessionUpdate"], "agent_message_chunk");
        assert!(update["content"]["text"]
            .as_str()
            .unwrap()
            .contains("refused"));
    }

    /// Refuses the call; `stop` is the user who presses stop meanwhile.
    struct Refusing {
        stop: Option<Cancel>,
    }
    impl crate::Llm for Refusing {
        fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<crate::Message, String> {
            Err("not used".into())
        }
        fn stream(
            &self,
            _: &[Value],
            _: Option<&[Value]>,
        ) -> Result<crate::llm::ChunkStream, String> {
            match &self.stop {
                Some(stop) => stop.store(true, Ordering::SeqCst),
                None => return Err("HTTP 401: refused".into()),
            }
            Err("HTTP 503: busy".into())
        }
    }

    /// A stop in the pause before a retry (issue #587). Without a stop the
    /// error stays the reply.
    #[test]
    fn a_stop_before_a_retry_is_answered_with_cancelled() {
        let turn = |stop: Option<Cancel>| {
            let (output, _messages) = channel();
            let wire = Arc::new(Wire::new(Mitschnitt(output, Arc::default())));
            let cancel = stop.clone().unwrap_or_else(new_cancel);
            let mut agent = Agent::builder(Arc::new(Refusing { stop }))
                .retry_backoff_ms(20_000)
                .build();
            let strategy = RunStrategy::default();
            run_prompt(&mut agent, "go", "s", &cancel, &strategy, &wire).map(|(stop, _)| stop)
        };
        assert_eq!(turn(Some(new_cancel())), Ok("cancelled"));
        assert!(turn(None).unwrap_err().contains("HTTP 401"));
    }

    /// Refuses images, as a model does that reads only text.
    struct TextOnly(Mutex<Vec<Value>>);
    impl crate::Llm for TextOnly {
        fn complete(&self, _: &[Value], _: Option<&[Value]>) -> Result<crate::Message, String> {
            Err("not used".into())
        }
        fn stream(
            &self,
            messages: &[Value],
            _: Option<&[Value]>,
        ) -> Result<crate::llm::ChunkStream, String> {
            self.0.lock().unwrap().push(json!(messages));
            if json!(messages).to_string().contains("image_url") {
                return Err("HTTP 400: no images".into());
            }
            Ok(Box::new(std::iter::once(Ok(Chunk::text("[\"moved\"]")))))
        }
    }

    /// #718: the same step goes on with the text, in plan mode as well. Without
    /// the mark in the prompt the error stays.
    #[test]
    fn refused_images_are_left_out_only_if_the_prompt_allows_it() {
        let turn = |strategy: RunStrategy, optional: bool| {
            let (output, messages) = channel();
            let wire = Arc::new(Wire::new(Mitschnitt(output, Arc::default())));
            let llm = Arc::new(TextOnly(Mutex::default()));
            let mut agent = Agent::builder(llm.clone()).build();
            let prompt = json!([{"type": "text", "text": "move logo.jpg"},
                {"type": "image", "mimeType": "image/jpeg", "data": "/9j/"}]);
            let (task, mut images) = parse_prompt(&prompt, true).unwrap();
            images.optional = optional;
            let result = agent.with_prompt_images(images, |agent| {
                run_prompt(agent, &task, "s", &new_cancel(), &strategy, &wire)
            });
            let notes = messages
                .try_iter()
                .filter(|m| m["params"]["update"]["_meta"][NOTE] == true)
                .count();
            let requests = llm.0.lock().unwrap().clone();
            (result.is_ok(), notes, requests)
        };
        for strategy in [
            RunStrategy::default(),
            RunStrategy::Planning(Default::default()),
        ] {
            let (ok, notes, requests) = turn(strategy, true);
            assert!(ok, "{requests:?}");
            assert_eq!(notes, 1);
            assert_eq!(requests[1].to_string().matches("move logo.jpg").count(), 1);
            assert!(requests[1..]
                .iter()
                .all(|r| !r.to_string().contains("image_url")));
        }
        let (ok, notes, requests) = turn(RunStrategy::default(), false);
        assert_eq!((ok, notes, requests.len()), (false, 0, 1));
    }

    // Bound the test itself in case a request starts waiting indefinitely again.
    fn with_silent_editor(check: impl FnOnce(Arc<Wire>) + Send + 'static) {
        let (output, messages) = channel();
        let mut wire = Wire::new(Mitschnitt(output, Arc::default()));
        wire.request_timeout = Duration::from_millis(20);
        let (finished, done) = channel();
        let worker = std::thread::spawn(move || {
            check(Arc::new(wire));
            finished.send(()).unwrap();
        });
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        assert!(messages
            .try_iter()
            .any(|m| m["method"] == "session/request_permission"));
    }

    #[test]
    fn unanswered_shell_permission_is_denied() {
        with_silent_editor(|wire| {
            let mode = Arc::new(Mutex::new(SessionMode::Ask));
            let approve = permission_asker(wire, "s1".into(), mode);
            assert!(!approve("ls"));
        });
    }

    /// A `web_fetch` is shown as a fetch of its URL. A shell command that
    /// looks like one stays a shell command. The callback is wrapped as the
    /// executable does it. Nobody answers, so nothing is fetched or run.
    #[cfg(feature = "web")]
    #[test]
    fn web_fetch_permission_has_its_own_kind() {
        let (output, messages) = channel();
        let mut wire = Wire::new(Mitschnitt(output, Arc::default()));
        wire.request_timeout = Duration::from_millis(20);
        let mode = Arc::new(Mutex::new(SessionMode::Ask));
        let ask = permission_asker(Arc::new(wire), "s1".into(), mode);
        let approve: ApproveFn = Arc::new(move |command: &str| ask(command));
        let ws = std::env::temp_dir().join(format!("agentkit_acp_fetch_{}", std::process::id()));
        let mut tools = ToolRegistry::new();
        crate::CodingTools::with_approve(ws.to_str().unwrap(), true, approve, 10)
            .with_web_fetch(true)
            .register(&mut tools, None);
        let asked_for = |tool: &str, args: Value| {
            tools.call(tool, args).unwrap();
            let request = messages
                .try_iter()
                .find(|m| m["method"] == "session/request_permission")
                .unwrap();
            let call = &request["params"]["toolCall"];
            json!([call["kind"], call["title"], call["rawInput"]])
        };
        let url = "https://example.org/?a=1&b=2";
        assert_eq!(
            asked_for("web_fetch", json!({"url": url})),
            json!(["fetch", format!("Fetch: {url}"), {"url": url}])
        );
        let command = "web_fetch https://example.org/";
        assert_eq!(
            asked_for("run_shell", json!({"command": command})),
            json!(["execute", format!("Shell: {command}"), {"command": command}])
        );
        let _ = std::fs::remove_dir_all(ws);
    }

    /// "Always allow" holds for the tool it was given for: the first call of
    /// each tool asks, the second does not, in either order.
    #[cfg(feature = "web")]
    #[test]
    fn always_allow_holds_per_tool() {
        let ws = std::env::temp_dir().join(format!("agentkit_acp_always_{}", std::process::id()));
        // Refused after the approval: a local address, an unknown program.
        let fetch = ("web_fetch", json!({"url": "http://127.0.0.1:9/"}));
        let shell = (
            "run_shell",
            json!({"command": "web_fetch http://127.0.0.1:9/"}),
        );
        for (first, second) in [(&fetch, &shell), (&shell, &fetch)] {
            let (output, messages) = channel::<Value>();
            let wire = Wire::new(Mitschnitt(output, Arc::default()));
            let (replies, input) = channel::<Vec<u8>>();
            jsonrpc::spawn_reader(BufReader::new(Kanal(input, Vec::new())), &wire.peer, None);
            let editor = std::thread::spawn(move || {
                let mut asked = Vec::new();
                for m in messages {
                    asked.push(m["params"]["toolCall"]["kind"].clone());
                    let reply = json!({"jsonrpc": "2.0", "id": m["id"], "result": {
                        "outcome": {"outcome": "selected", "optionId": "allow_always"}}});
                    replies.send(format!("{reply}\n").into_bytes()).unwrap();
                }
                asked
            });
            let mode = Arc::new(Mutex::new(SessionMode::Ask));
            let approve = permission_asker(Arc::new(wire), "s1".into(), mode);
            let mut tools = ToolRegistry::new();
            crate::CodingTools::with_approve(ws.to_str().unwrap(), true, approve, 10)
                .with_web_fetch(true)
                .register(&mut tools, None);
            for (tool, args) in [first, first, second, second] {
                let out = tools.call(tool, args.clone()).unwrap();
                assert!(
                    !out.contains("DENIED") && !out.contains("ABGELEHNT"),
                    "{out}"
                );
            }
            drop(tools);
            let kind = |tool: &str| tool_kind(tool);
            assert_eq!(editor.join().unwrap(), [kind(first.0), kind(second.0)]);
        }
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn unanswered_plan_permission_keeps_the_plan_pending() {
        with_silent_editor(|wire| {
            let plan = r#"{"approach":"inspect","steps":[{"id":"a","step":"list files"}]}"#;
            let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text(plan)]]));
            let mut agent = Agent::new(llm, ToolRegistry::new());
            let session = Session {
                agent: Mutex::new(None),
                cancel: Mutex::new(None),
                mode: Arc::new(Mutex::new(SessionMode::Plan)),
                pending_plan: Mutex::new(None),
            };
            let stop = run_turn(
                &mut agent,
                "inspect files",
                "s1",
                &new_cancel(),
                &RunStrategy::default(),
                &wire,
                &session,
            )
            .unwrap();
            assert_eq!(stop, "end_turn");
            assert_eq!(*session.mode.lock().unwrap(), SessionMode::Plan);
            let (task, pending) = session.pending_plan.into_inner().unwrap().unwrap();
            assert_eq!(task, "inspect files");
            assert!(pending.contains("list files"));
        });
    }

    /// Ein ganzer Zug wie mit Zed: Sitzung anlegen, Auftrag, Tool-Aufruf mit
    /// Freigabe-Rückfrage, gestreamte Antwort, `stopReason`. Die Rückfrage
    /// beantwortet der Test — der Auftrag wartet so lange.
    #[test]
    fn zug_mit_freigabe_rueckfrage() {
        let factory: AgentFactory = Arc::new(|cwd: &str, approve: ApproveFn| {
            assert_eq!(cwd, "/projekt");
            let llm = Arc::new(FakeLlm::new(vec![
                vec![Chunk::tool(0, "c1", "shell", r#"{"command":"ls -la"}"#)],
                vec![Chunk::text("Fertig: "), Chunk::text("3 Dateien.")],
            ]));
            let mut reg = ToolRegistry::new();
            reg.add(
                "shell",
                "Shell.",
                json!({"type": "object"}),
                move |a: Value| {
                    let cmd = a["command"].as_str().unwrap_or("");
                    Ok(if approve(cmd) { "a b c" } else { "ABGELEHNT" }.to_string())
                },
            );
            Ok(Agent::new(llm, reg))
        });
        let (ein_tx, ein_rx) = channel::<Vec<u8>>();
        let (aus_tx, aus_rx) = channel::<Value>();
        let input = BufReader::new(Kanal(ein_rx, Vec::new()));
        let output = Mitschnitt(aus_tx, Arc::default());
        let server = std::thread::spawn(move || {
            serve(factory, RunStrategy::default(), input, output, "1.0")
        });
        let senden = |v: Value| ein_tx.send(format!("{v}\n").into_bytes()).unwrap();
        let naechste = || {
            aus_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
        };

        senden(
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
        );
        assert_eq!(naechste()["result"]["protocolVersion"], 1);
        senden(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/projekt", "mcpServers": []}}),
        );
        let sid = naechste()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        senden(
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
            "sessionId": sid, "prompt": [{"type": "text", "text": "Was liegt hier?"}]}}),
        );

        // Die Ankündigung des Tool-Aufrufs und die Rückfrage kommen aus zwei
        // Threads (Weiterleiter und Agent) — ihre Reihenfolge ist offen.
        let mut gesehen = Vec::new();
        let frage = loop {
            let m = naechste();
            if m["method"] == "session/request_permission" {
                break m;
            }
            gesehen.push(m);
        };
        assert_eq!(frage["params"]["toolCall"]["rawInput"]["command"], "ls -la");
        senden(
            json!({"jsonrpc": "2.0", "id": frage["id"], "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}}),
        );

        let mut text = String::new();
        let antwort = loop {
            let m = naechste();
            if m["id"] == 3 {
                break m;
            }
            gesehen.push(m.clone());
            let u = &m["params"]["update"];
            if u["sessionUpdate"] == "tool_call_update" {
                assert_eq!(u["content"][0]["content"]["text"], "a b c");
            }
            if u["sessionUpdate"] == "agent_message_chunk" {
                text.push_str(u["content"]["text"].as_str().unwrap());
            }
        };
        assert!(gesehen
            .iter()
            .any(|m| m["params"]["update"]["sessionUpdate"] == "tool_call"
                && m["params"]["update"]["title"] == "shell: ls -la"));
        assert_eq!(antwort["result"]["stopReason"], "end_turn");
        assert_eq!(text, "Fertig: 3 Dateien.");
        drop(ein_tx);
        server.join().unwrap();
    }

    /// Modus PLAN über ACP: `session/new` bietet die Modi an, `set_mode`
    /// schaltet auf PLAN, der Prompt liefert nur einen Plan und fragt nach.
    /// „Weiter planen" lässt ihn offen — der nächste Prompt ist eine Anmerkung.
    /// „Ja, automatisch" meldet den Wechsel auf `auto` und setzt im selben
    /// Prompt um; die Shell-Freigabe fragt dann nicht mehr nach.
    #[test]
    fn plan_modus_mit_freigabe_im_editor() {
        let plan = r#"{"approach":"klein","steps":[{"id":"a","step":"ls ausführen"}]}"#;
        let factory: AgentFactory = Arc::new(move |_cwd: &str, approve: ApproveFn| {
            let llm = Arc::new(FakeLlm::new(vec![
                vec![Chunk::text(plan)],
                vec![Chunk::text(plan)],
                vec![Chunk::tool(0, "c1", "shell", r#"{"command":"ls"}"#)],
                vec![Chunk::text("Umgesetzt.")],
            ]));
            let mut reg = ToolRegistry::new();
            reg.add(
                "shell",
                "Shell.",
                json!({"type": "object"}),
                move |a: Value| {
                    let cmd = a["command"].as_str().unwrap_or("");
                    Ok(if approve(cmd) { "ok" } else { "ABGELEHNT" }.to_string())
                },
            );
            Ok(Agent::new(llm, reg))
        });
        let (ein_tx, ein_rx) = channel::<Vec<u8>>();
        let (aus_tx, aus_rx) = channel::<Value>();
        let input = BufReader::new(Kanal(ein_rx, Vec::new()));
        let output = Mitschnitt(aus_tx, Arc::default());
        let server = std::thread::spawn(move || {
            serve(factory, RunStrategy::default(), input, output, "1.0")
        });
        let senden = |v: Value| ein_tx.send(format!("{v}\n").into_bytes()).unwrap();
        let naechste = || {
            aus_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
        };
        // Liest bis zur Antwort auf `id`; sammelt alles davor. Freigabe-Fragen
        // beantwortet `antworte` (None = keine erwartet).
        let bis_antwort = |id: u64, antworte: &dyn Fn(&Value) -> Option<&'static str>| {
            let mut gesehen = Vec::new();
            loop {
                let m = naechste();
                if m["id"] == id && m.get("method").is_none() {
                    return (m, gesehen);
                }
                if m["method"] == "session/request_permission" {
                    let option = antworte(&m).expect("unerwartete Rückfrage");
                    senden(json!({"jsonrpc": "2.0", "id": m["id"], "result":
                        {"outcome": {"outcome": "selected", "optionId": option}}}));
                }
                gesehen.push(m);
            }
        };

        senden(json!({"jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": {"cwd": "/p", "mcpServers": []}}));
        let neu = naechste();
        assert_eq!(neu["result"]["modes"]["currentModeId"], "nachfragen");
        let ids: Vec<&str> = neu["result"]["modes"]["availableModes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["nachfragen", "auto", "plan"]);
        let sid = neu["result"]["sessionId"].as_str().unwrap().to_string();

        senden(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/set_mode",
            "params": {"sessionId": sid, "modeId": "plan"}}),
        );
        assert_eq!(naechste()["result"], json!({}));

        // 1. Prompt: Plan, „weiter planen".
        senden(
            json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {
            "sessionId": sid, "prompt": [{"type": "text", "text": "Mach ls."}]}}),
        );
        let (antwort, gesehen) = bis_antwort(3, &|m| {
            assert_eq!(m["params"]["toolCall"]["kind"], "switch_mode");
            Some("plan_reject")
        });
        assert_eq!(antwort["result"]["stopReason"], "end_turn");
        assert!(gesehen
            .iter()
            .any(|m| m["method"] == "session/request_permission"));

        // 2. Prompt: Anmerkung → überarbeiteter Plan, „ja, automatisch".
        senden(
            json!({"jsonrpc": "2.0", "id": 4, "method": "session/prompt", "params": {
            "sessionId": sid, "prompt": [{"type": "text", "text": "Bitte kurz."}]}}),
        );
        let (antwort, gesehen) = bis_antwort(4, &|m| {
            // Nur die Plan-Frage: in `auto` fragt `shell` nicht mehr.
            assert_eq!(m["params"]["toolCall"]["kind"], "switch_mode");
            Some("plan_auto")
        });
        assert_eq!(antwort["result"]["stopReason"], "end_turn");
        assert!(gesehen.iter().any(|m| {
            m["params"]["update"]["sessionUpdate"] == "current_mode_update"
                && m["params"]["update"]["currentModeId"] == "auto"
        }));
        assert!(gesehen.iter().any(|m| {
            m["params"]["update"]["sessionUpdate"] == "tool_call_update"
                && m["params"]["update"]["content"][0]["content"]["text"] == "ok"
        }));

        senden(
            json!({"jsonrpc": "2.0", "id": 5, "method": "session/set_mode",
            "params": {"sessionId": sid, "modeId": "quatsch"}}),
        );
        assert!(naechste()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unbekannter Modus"));
        drop(ein_tx);
        server.join().unwrap();
    }

    /// Schließt der Editor die Verbindung, endet jede Sitzung — und deren
    /// Agent bekommt seinen Schlussruf, mit dem Verlauf, den er dann hat.
    #[test]
    fn am_ende_der_verbindung_laeuft_der_schlussruf_jeder_sitzung() {
        let gerufen: Arc<Mutex<Vec<usize>>> = Arc::default();
        let merker = gerufen.clone();
        let factory: AgentFactory = Arc::new(move |_cwd: &str, _approve: ApproveFn| {
            let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]]));
            let mut agent = Agent::new(llm, ToolRegistry::new());
            let merker = merker.clone();
            agent.on_session_end = Some(Arc::new(move |agent: &Agent| {
                merker.lock().unwrap().push(agent.memory.messages.len());
            }));
            Ok(agent)
        });
        let (ein_tx, ein_rx) = channel::<Vec<u8>>();
        let (aus_tx, aus_rx) = channel::<Value>();
        let input = BufReader::new(Kanal(ein_rx, Vec::new()));
        let output = Mitschnitt(aus_tx, Arc::default());
        let server = std::thread::spawn(move || {
            serve(factory, RunStrategy::default(), input, output, "1.0")
        });
        let senden = |v: Value| ein_tx.send(format!("{v}\n").into_bytes()).unwrap();
        senden(
            json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": "/p", "mcpServers": []}}),
        );
        let sid = aus_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        senden(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {
            "sessionId": sid, "prompt": [{"type": "text", "text": "hallo"}]}}),
        );
        loop {
            let m = aus_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            if m["id"] == 2 {
                break;
            }
        }
        assert!(gerufen.lock().unwrap().is_empty(), "noch läuft die Sitzung");

        drop(ein_tx);
        server.join().unwrap();
        let gerufen = gerufen.lock().unwrap();
        assert_eq!(gerufen.len(), 1);
        assert!(gerufen[0] >= 2, "mit dem Verlauf des Zuges: {gerufen:?}");
    }

    /// Über eine Netzverbindung endet ein laufender Auftrag mit der Verbindung:
    /// das Tool läuft noch, der nächste Schritt des Agenten findet nicht mehr
    /// statt. Über stdio ([`serve`]) liefe er zu Ende.
    #[test]
    fn netzverbindung_weg_bricht_den_laufenden_auftrag_ab() {
        let frei = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let warten = frei.clone();
        let factory: AgentFactory = Arc::new(move |_cwd: &str, _approve: ApproveFn| {
            let llm = Arc::new(FakeLlm::new(vec![
                vec![Chunk::tool(0, "c1", "lang", "{}")],
                vec![Chunk::text("zu Ende geführt")],
            ]));
            let mut reg = ToolRegistry::new();
            let warten = warten.clone();
            reg.add(
                "lang",
                "Läuft lange.",
                json!({"type": "object"}),
                move |_| {
                    while !warten.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok("fertig".to_string())
                },
            );
            Ok(Agent::new(llm, reg))
        });
        let (ein_tx, ein_rx) = channel::<Vec<u8>>();
        let (aus_tx, aus_rx) = channel::<Value>();
        let input = BufReader::new(Kanal(ein_rx, Vec::new()));
        let output = Mitschnitt(aus_tx, Arc::default());
        let server = std::thread::spawn(move || {
            serve_netz(factory, RunStrategy::default(), input, output, "1.0")
        });
        let senden = |v: Value| ein_tx.send(format!("{v}\n").into_bytes()).unwrap();
        let naechste = || aus_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        senden(
            json!({"jsonrpc": "2.0", "id": 1, "method": "session/new", "params": {"cwd": "/p", "mcpServers": []}}),
        );
        let sid = naechste()["result"]["sessionId"]
            .as_str()
            .unwrap()
            .to_string();
        senden(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/prompt", "params": {
            "sessionId": sid, "prompt": [{"type": "text", "text": "los"}]}}),
        );
        while naechste()["params"]["update"]["sessionUpdate"] != "tool_call" {}

        // Verbindung weg, solange das Tool läuft. Erst danach darf es enden —
        // der Abbruch muss dann schon gesetzt sein.
        drop(ein_tx);
        std::thread::sleep(Duration::from_millis(300));
        frei.store(true, Ordering::SeqCst);

        let antwort = loop {
            let m = naechste();
            if m["id"] == 2 {
                break m;
            }
        };
        assert_eq!(antwort["result"]["stopReason"], "cancelled");
        server.join().unwrap();
    }

    /// Ein langer Tool-Aufruf hält die Leitung warm: nach `tool_call` ohne
    /// Ergebnis kommt je Intervall ein `in_progress`-Update mit derselben ID
    /// (inkl. Sub-Agent-Präfix); ohne offenen Aufruf und nach dem Ergebnis bleibt
    /// es still.
    #[test]
    fn heartbeat_nur_fuer_offene_tool_aufrufe() {
        let (aus_tx, aus_rx) = channel::<Value>();
        let wire = Arc::new(Wire::new(Mitschnitt(aus_tx, Arc::default())));
        let bus = EventBus::new();
        let events = bus.subscribe();
        let forward = {
            let wire = wire.clone();
            std::thread::spawn(move || {
                forward_events_with_heartbeat(events, &wire, "s1", Duration::from_millis(40))
            })
        };
        let stille = |dauer| aus_rx.recv_timeout(Duration::from_millis(dauer)).is_err();
        let naechste = || aus_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        // Kein Tool offen: viele Intervalle lang nichts.
        assert!(stille(300), "Heartbeat ohne offenen Tool-Aufruf");

        bus.publish(
            AgentEvent::with_meta(
                crate::events::TOOL_CALL,
                EventData::ToolCall {
                    name: "grep".into(),
                    args: json!({"pattern": "x"}),
                },
                -1,
                "explorer:a".into(),
            )
            .with_call_id("c1"),
        );
        assert_eq!(naechste()["params"]["update"]["sessionUpdate"], "tool_call");
        for _ in 0..2 {
            let u = naechste()["params"]["update"].clone();
            assert_eq!(u["sessionUpdate"], "tool_call_update");
            assert_eq!(u["toolCallId"], "explorer:a#c1");
            assert_eq!(u["status"], "in_progress");
        }

        bus.publish(
            AgentEvent::with_meta(
                crate::events::TOOL_RESULT,
                EventData::ToolResult {
                    name: "grep".into(),
                    result: "ok".into(),
                },
                -1,
                "explorer:a".into(),
            )
            .with_call_id("c1"),
        );
        // Ein bereits unterwegs befindlicher Heartbeat darf noch vor dem
        // `completed` liegen, danach nicht mehr.
        loop {
            let u = naechste()["params"]["update"].clone();
            if u["status"] == "completed" {
                break;
            }
            assert_eq!(u["status"], "in_progress");
        }
        assert!(stille(300), "Heartbeat nach dem Tool-Ergebnis");

        bus.publish(AgentEvent::new(DONE, EventData::Done));
        drop(bus);
        assert_eq!(forward.join().unwrap(), None);
    }

    /// Ein Sub-Agent, der während eines offenen `task` nur Text streamt, erzeugt
    /// laufend Ereignisse, aber keine Zeile auf der Leitung. Der Heartbeat muss
    /// trotzdem kommen — sonst liefe der Client in seine Leerlauf-Frist.
    #[test]
    fn heartbeat_trotz_dauerndem_subagent_text() {
        let (aus_tx, aus_rx) = channel::<Value>();
        let wire = Arc::new(Wire::new(Mitschnitt(aus_tx, Arc::default())));
        let bus = EventBus::new();
        let events = bus.subscribe();
        let forward = {
            let wire = wire.clone();
            std::thread::spawn(move || {
                forward_events_with_heartbeat(events, &wire, "s1", Duration::from_millis(40))
            })
        };
        let naechste = || aus_rx.recv_timeout(Duration::from_secs(10)).unwrap();

        bus.publish(
            AgentEvent::new(
                crate::events::TOOL_CALL,
                EventData::ToolCall {
                    name: "task".into(),
                    args: json!({"prompt": "x"}),
                },
            )
            .with_call_id("t1"),
        );
        assert_eq!(naechste()["params"]["update"]["sessionUpdate"], "tool_call");

        // Text deutlich dichter als das Intervall, bis der Heartbeat da ist
        // (höchstens 10 s, damit ein Fehlschlag nicht ewig hängt).
        let fertig = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sprecher = {
            let (bus, fertig) = (bus.clone(), fertig.clone());
            std::thread::spawn(move || {
                let ende = Instant::now() + Duration::from_secs(10);
                while !fertig.load(Ordering::Relaxed) && Instant::now() < ende {
                    bus.publish(AgentEvent::with_meta(
                        crate::events::TEXT_DELTA,
                        EventData::TextDelta("…".into()),
                        -1,
                        "explorer:a".into(),
                    ));
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let u = naechste()["params"]["update"].clone();
        fertig.store(true, Ordering::Relaxed);
        sprecher.join().unwrap();
        assert_eq!(u["sessionUpdate"], "tool_call_update");
        assert_eq!(u["toolCallId"], "t1");
        assert_eq!(u["status"], "in_progress");

        bus.publish(AgentEvent::new(DONE, EventData::Done));
        drop(bus);
        assert_eq!(forward.join().unwrap(), None);
    }

    /// A run that ends with a tool call still open (aborted before the result)
    /// must not leave it `in_progress` in the editor: it gets a terminal
    /// `failed` update.
    #[test]
    fn open_tool_call_is_closed_when_the_run_ends() {
        let (aus_tx, aus_rx) = channel::<Value>();
        let wire = Arc::new(Wire::new(Mitschnitt(aus_tx, Arc::default())));
        let bus = EventBus::new();
        let events = bus.subscribe();
        let forward = {
            let wire = wire.clone();
            std::thread::spawn(move || {
                forward_events_with_heartbeat(events, &wire, "s1", Duration::from_secs(60))
            })
        };
        bus.publish(
            AgentEvent::new(
                crate::events::TOOL_CALL,
                EventData::ToolCall {
                    name: "task".into(),
                    args: json!({"prompt": "x"}),
                },
            )
            .with_call_id("t1"),
        );
        bus.publish(AgentEvent::new(DONE, EventData::Done));
        drop(bus);
        assert_eq!(forward.join().unwrap(), None);

        let updates: Vec<Value> = aus_rx
            .try_iter()
            .map(|m| m["params"]["update"].clone())
            .collect();
        assert_eq!(updates.len(), 2, "{updates:?}");
        assert_eq!(updates[0]["sessionUpdate"], "tool_call");
        assert_eq!(updates[1]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[1]["toolCallId"], "t1");
        assert_eq!(updates[1]["status"], "failed");
    }

    #[test]
    fn plan_execute_forwards_phase_thinking_and_only_the_final_answer() {
        let (tx, rx) = channel::<Value>();
        let wire = Arc::new(Wire::new(Mitschnitt(tx, Arc::default())));
        let llm = FakeLlm::new(vec![
            vec![Chunk::thinking("plan"), Chunk::text(r#"["inspect"]"#)],
            vec![Chunk::thinking("step"), Chunk::text("notes")],
            vec![Chunk::thinking("reflect"), Chunk::text("ERLEDIGT")],
            vec![Chunk::thinking("summarize"), Chunk::text("answer")],
        ]);
        let mut agent = Agent::new(Arc::new(llm), ToolRegistry::new());
        run_prompt(
            &mut agent,
            "inspect",
            "s1",
            &new_cancel(),
            &RunStrategy::PlanExecute(Default::default()),
            &wire,
        )
        .unwrap();
        let chunks: Vec<_> = rx
            .try_iter()
            .filter_map(|m| {
                let update = &m["params"]["update"];
                let text = update["content"]["text"].as_str()?;
                Some(json!([update["sessionUpdate"], text]))
            })
            .collect();
        assert_eq!(
            chunks,
            [
                json!(["agent_thought_chunk", "plan"]),
                json!(["agent_thought_chunk", "step"]),
                json!(["agent_thought_chunk", "reflect"]),
                json!(["agent_thought_chunk", "summarize"]),
                json!(["agent_message_chunk", "answer"]),
            ]
        );
    }

    /// The main agent's thinking goes to the editor as `agent_thought_chunk`;
    /// a helper's thinking stays out of the chat, like its text.
    #[test]
    fn thinking_becomes_agent_thought_chunk() {
        let (aus_tx, aus_rx) = channel::<Value>();
        let wire = Arc::new(Wire::new(Mitschnitt(aus_tx, Arc::default())));
        let bus = EventBus::new();
        let events = bus.subscribe();
        let forward = {
            let wire = wire.clone();
            std::thread::spawn(move || {
                forward_events_with_heartbeat(events, &wire, "s1", Duration::from_secs(60))
            })
        };
        let thinking = |t: &str| EventData::thinking_delta(t.into());
        bus.publish(AgentEvent::new(
            crate::events::THINKING_DELTA,
            thinking("hm"),
        ));
        bus.publish(AgentEvent::with_meta(
            crate::events::THINKING_DELTA,
            thinking("helper"),
            -1,
            "explorer:a".into(),
        ));
        bus.publish(AgentEvent::new(DONE, EventData::Done));
        drop(bus);
        assert_eq!(forward.join().unwrap(), None);

        let updates: Vec<Value> = aus_rx
            .try_iter()
            .map(|m| m["params"]["update"].clone())
            .collect();
        assert_eq!(
            updates,
            [
                json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}})
            ]
        );
    }

    /// Ausgabe, die der Test als rohe Zeilen mitliest (inkl. `\n`) — für den
    /// exakten Vergleich der Bytes, die über den Draht gehen.
    struct Rohschnitt(Sender<String>, Vec<u8>);
    impl Write for Rohschnitt {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.1.extend_from_slice(buf);
            while let Some(pos) = self.1.iter().position(|b| *b == b'\n') {
                let zeile: Vec<u8> = self.1.drain(..=pos).collect();
                let _ = self.0.send(String::from_utf8(zeile).unwrap());
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Ein Agent, der `ls` per `shell` ausführen will (mit Freigabe-Rückfrage)
    /// und danach „Fertig." sagt.
    fn ls_agent() -> AgentFactory {
        Arc::new(|_cwd: &str, approve: ApproveFn| {
            let llm = Arc::new(FakeLlm::new(vec![
                vec![Chunk::tool(0, "c1", "shell", r#"{"command":"ls"}"#)],
                vec![Chunk::text("Fertig.")],
            ]));
            let mut reg = ToolRegistry::new();
            reg.add(
                "shell",
                "Shell.",
                json!({"type": "object"}),
                move |a: Value| {
                    let cmd = a["command"].as_str().unwrap_or("");
                    Ok(if approve(cmd) { "a b c" } else { "ABGELEHNT" }.to_string())
                },
            );
            Ok(Agent::new(llm, reg))
        })
    }

    /// Startet [`serve`] über stdio-artige Kanäle: Eingabe zeilenweise
    /// nachschiebbar, Ausgabe als rohe Zeilen.
    fn roh_starten(
        factory: AgentFactory,
    ) -> (
        Sender<Vec<u8>>,
        Receiver<String>,
        std::thread::JoinHandle<()>,
    ) {
        let (ein_tx, ein_rx) = channel::<Vec<u8>>();
        let (aus_tx, aus_rx) = channel::<String>();
        let input = BufReader::new(Kanal(ein_rx, Vec::new()));
        let output = Rohschnitt(aus_tx, Vec::new());
        let server = std::thread::spawn(move || {
            serve(factory, RunStrategy::default(), input, output, "1.0")
        });
        (ein_tx, aus_rx, server)
    }

    /// Legt `sitzung-1` an und startet darin den Auftrag mit `id` 3.
    fn sitzung_mit_auftrag(ein: &Sender<Vec<u8>>, aus: &Receiver<String>) {
        ein.send(
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/new\",\"params\":{\"cwd\":\"/p\",\"mcpServers\":[]}}\n".to_vec(),
        )
        .unwrap();
        let neu: Value =
            serde_json::from_str(&aus.recv_timeout(Duration::from_secs(10)).unwrap()).unwrap();
        assert_eq!(neu["result"]["sessionId"], "sitzung-1");
        ein.send(
            b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"sitzung-1\",\"prompt\":[{\"type\":\"text\",\"text\":\"los\"}]}}\n".to_vec(),
        )
        .unwrap();
    }

    /// Liest rohe Zeilen, bis eine mit `praefix` beginnt; gibt sie und alle
    /// Zeilen davor zurück.
    fn roh_bis(aus: &Receiver<String>, praefix: &str) -> (String, Vec<String>) {
        let mut davor = Vec::new();
        loop {
            let zeile = aus.recv_timeout(Duration::from_secs(10)).unwrap();
            if zeile.starts_with(praefix) {
                return (zeile, davor);
            }
            davor.push(zeile);
        }
    }

    #[test]
    fn a_rejected_prompt_discards_corrections_queued_before_worker_startup() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("done")]]));
        let mut agent = Agent::builder(llm.clone()).build();
        let hooks = crate::Hooks::from_json(r#"{"user_prompt":[{"command":"exit 2"}]}"#).unwrap();
        agent.hooks = Some(crate::WorkspaceHooks::new(
            Arc::new(hooks),
            &std::env::temp_dir(),
        ));
        let strategy = RunStrategy::default();
        let cancel = new_cancel();
        let run = strategy.prepare_input(&agent, &cancel);
        run.inject_user_message("stale").unwrap();
        let (output, _messages) = channel();
        let wire = Arc::new(Wire::new(Mitschnitt(output, Arc::default())));
        let (stop, _) = run_prompt(&mut agent, "blocked", "s1", &cancel, &strategy, &wire).unwrap();
        assert_eq!(stop, "cancelled");
        assert!(run.inject_user_message("late").is_err());
        agent.hooks = None;
        run_prompt(&mut agent, "next", "s1", &new_cancel(), &strategy, &wire).unwrap();
        assert_eq!(llm.calls(), 1);
        assert_eq!(
            llm.seen_messages.lock().unwrap()[0].last().unwrap()["content"],
            "next"
        );
    }

    #[test]
    fn plan_mode_rejects_a_prompt_for_a_writable_worker() {
        let (input, output, server) = roh_starten(ls_agent());
        sitzung_mit_auftrag(&input, &output);
        roh_bis(
            &output,
            r#"{"id":1,"jsonrpc":"2.0","method":"session/request_permission""#,
        );
        let send = |v: Value| input.send(format!("{v}\n").into_bytes()).unwrap();
        send(json!({"jsonrpc":"2.0","id":4,"method":"session/set_mode",
            "params":{"sessionId":"sitzung-1","modeId":"plan"}}));
        roh_bis(&output, r#"{"id":4,"#);
        send(
            json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{
                "sessionId":"sitzung-1","prompt":[{"type":"text","text":"write a file"}]
            }}),
        );
        let (line, _) = roh_bis(&output, r#"{"error":"#);
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 5);
        assert_eq!(reply["error"]["code"], -32602);
        send(json!({"jsonrpc":"2.0","id":1,"result":{"outcome":{"optionId":"reject_once"}}}));
        roh_bis(&output, r#"{"id":3,"#);
        drop(input);
        server.join().unwrap();
    }

    #[test]
    fn worker_panic_fails_joined_and_subsequent_prompts() {
        let factory: AgentFactory = Arc::new(|_, approve| {
            let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::tool(0, "a", "fail", "{}")]]));
            let mut tools = ToolRegistry::new();
            tools.add("fail", "", json!({}), move |_| {
                approve("ls");
                panic!("worker failed");
            });
            Ok(Agent::new(llm, tools))
        });
        let (input, output, server) = roh_starten(factory);
        sitzung_mit_auftrag(&input, &output);
        roh_bis(
            &output,
            r#"{"id":1,"jsonrpc":"2.0","method":"session/request_permission""#,
        );
        let send = |v: Value| input.send(format!("{v}\n").into_bytes()).unwrap();
        let prompt = |id| {
            send(
                json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
                    "sessionId":"sitzung-1","prompt":[{"type":"text","text":"more"}]
                }}),
            )
        };
        prompt(4);
        send(json!({"jsonrpc":"2.0","id":5,"method":"authenticate"}));
        roh_bis(&output, r#"{"id":5,"#);
        send(json!({"jsonrpc":"2.0","id":1,"result":{"outcome":{"optionId":"allow_once"}}}));
        let (line, updates) = roh_bis(&output, r#"{"error":"#);
        assert!(updates
            .iter()
            .any(|line| line.contains(r#""status":"failed""#)));
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 3);
        assert_eq!(reply["error"]["code"], -32603);
        for id in [4, 6] {
            if id == 6 {
                prompt(id);
            }
            let reply: Value =
                serde_json::from_str(&output.recv_timeout(Duration::from_secs(5)).unwrap())
                    .unwrap();
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], -32603);
        }
        drop(input);
        server.join().unwrap();
    }

    #[test]
    fn a_delivered_correction_separates_the_draft_from_the_revision() {
        let (tx, rx) = channel::<Value>();
        let wire = Wire::new(Mitschnitt(tx, Arc::default()));
        let bus = EventBus::new();
        let events = bus.subscribe();
        let chunk = |text: &str| {
            AgentEvent::new(crate::events::TEXT_DELTA, EventData::TextDelta(text.into()))
        };
        bus.publish(chunk("draft"));
        bus.publish(AgentEvent::structured(
            crate::USER_MESSAGE,
            json!({"text":"revise"}),
            -1,
            "",
        ));
        bus.publish(chunk("answer"));
        bus.publish(AgentEvent::new(DONE, EventData::Done));
        forward_events(events, &wire, "s1");
        let chunks: Vec<_> = rx
            .try_iter()
            .map(|message| {
                let update = &message["params"]["update"];
                json!([update["sessionUpdate"], update["content"]["text"]])
            })
            .collect();
        assert_eq!(
            chunks,
            [
                json!(["agent_message_chunk", "draft"]),
                json!(["user_message_chunk", "revise"]),
                json!(["agent_message_chunk", "answer"]),
            ]
        );
    }

    #[test]
    fn overlapping_prompts_join_the_run_waiting_for_permission() {
        let (history_tx, history_rx) = channel();
        let factory: AgentFactory = Arc::new(move |cwd, approve| {
            let mut agent = ls_agent()(cwd, approve)?;
            let tx = history_tx.clone();
            agent.on_session_end = Some(Arc::new(move |agent| {
                tx.send(agent.memory.messages.clone()).unwrap();
            }));
            Ok(agent)
        });
        let (input, output, server) = roh_starten(factory);
        sitzung_mit_auftrag(&input, &output);
        roh_bis(
            &output,
            r#"{"id":1,"jsonrpc":"2.0","method":"session/request_permission""#,
        );
        let send = |v: Value| input.send(format!("{v}\n").into_bytes()).unwrap();
        for (id, text) in [(4, "first"), (5, "second")] {
            send(
                json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
                    "sessionId":"sitzung-1","prompt":[{"type":"text","text":text}]
                }}),
            );
        }
        // The reader routes permission responses directly. Fence the main
        // loop before releasing the tool so both prompts are already queued.
        send(json!({"jsonrpc":"2.0","id":6,"method":"authenticate"}));
        let (_, before) = roh_bis(&output, r#"{"id":6,"#);
        assert!(before.iter().all(|line| !line.contains("\"error\"")));
        send(json!({"jsonrpc":"2.0","id":1,"result":{"outcome":{"optionId":"allow_once"}}}));
        for id in 3..=5 {
            let (response, _) = roh_bis(&output, &format!("{{\"id\":{id},"));
            let response: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["result"]["stopReason"], "end_turn");
        }
        drop(input);
        server.join().unwrap();
        let history = history_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let tail = &history[history.len() - 4..];
        assert_eq!(tail[0]["role"], "tool");
        assert_eq!(tail[1]["content"], "first");
        assert_eq!(tail[2]["content"], "second");
        assert_eq!(tail[3]["role"], "assistant");
    }

    const FREIGABE_FRAGE: &str = concat!(
        r#"{"id":1,"jsonrpc":"2.0","method":"session/request_permission","params":{"options":["#,
        r#"{"kind":"allow_once","name":"Erlauben","optionId":"allow_once"},"#,
        r#"{"kind":"allow_always","name":"Immer erlauben (ls)","optionId":"allow_always"},"#,
        r#"{"kind":"reject_once","name":"Ablehnen","optionId":"reject_once"}],"#,
        r#""sessionId":"sitzung-1","toolCall":{"kind":"execute","rawInput":{"command":"ls"},"#,
        r#""status":"pending","title":"Shell: ls","toolCallId":"freigabe-1"}}}"#,
        "\n"
    );

    /// Charakterisierung des Drahtformats: Result-Antwort, Fehlerantwort,
    /// `session/update`-Benachrichtigung und die eigene Anfrage
    /// `session/request_permission` — Schlüssel alphabetisch, kompakt, genau
    /// ein `\n`. Die Antwort auf die Rückfrage wird über ihre `id` zugeordnet;
    /// eine Antwort mit fremder `id` geht ins Leere.
    #[test]
    fn drahtformat_von_antwort_fehler_update_und_rueckfrage() {
        let (ein, aus, server) = roh_starten(ls_agent());
        let naechste = || aus.recv_timeout(Duration::from_secs(10)).unwrap();

        ein.send(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n".to_vec())
            .unwrap();
        assert_eq!(
            naechste(),
            concat!(
                r#"{"id":1,"jsonrpc":"2.0","result":{"agentCapabilities":{"loadSession":false,"#,
                r#""promptCapabilities":{"audio":false,"embeddedContext":true,"image":false}},"#,
                r#""agentInfo":{"name":"agentkit","version":"1.0"},"authMethods":[],"protocolVersion":1}}"#,
                "\n"
            )
        );
        ein.send(b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"gibtsnicht\"}\n".to_vec())
            .unwrap();
        assert_eq!(
            naechste(),
            "{\"error\":{\"code\":-32601,\"message\":\"unbekannte Methode 'gibtsnicht'\"},\"id\":9,\"jsonrpc\":\"2.0\"}\n"
        );

        sitzung_mit_auftrag(&ein, &aus);
        // Tool-Ankündigung (Weiterleiter-Thread) und Rückfrage (Agent-Thread)
        // haben keine feste Reihenfolge.
        let (frage, mut gesehen) = roh_bis(&aus, r#"{"id":1,"jsonrpc":"2.0","method":"#);
        assert_eq!(frage, FREIGABE_FRAGE);
        ein.send(b"{\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"outcome\":{\"outcome\":\"selected\",\"optionId\":\"reject_once\"}}}\n".to_vec())
            .unwrap();
        ein.send(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"outcome\":{\"outcome\":\"selected\",\"optionId\":\"allow_once\"}}}\n".to_vec())
            .unwrap();
        let (antwort, danach) = roh_bis(&aus, r#"{"id":3,"#);
        gesehen.extend(danach);
        assert_eq!(
            antwort,
            "{\"id\":3,\"jsonrpc\":\"2.0\",\"result\":{\"stopReason\":\"end_turn\"}}\n"
        );
        let erwartet = [
            concat!(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sitzung-1","update":"#,
                r#"{"content":[{"content":{"text":"a b c","type":"text"},"type":"content"}],"#,
                r#""sessionUpdate":"tool_call_update","status":"completed","toolCallId":"c1"}}}"#,
                "\n"
            ),
            concat!(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sitzung-1","update":"#,
                r#"{"content":{"text":"Fertig.","type":"text"},"sessionUpdate":"agent_message_chunk"}}}"#,
                "\n"
            ),
        ];
        for zeile in erwartet {
            assert!(
                gesehen.iter().any(|g| g == zeile),
                "fehlt: {zeile}\nin: {gesehen:#?}"
            );
        }
        drop(ein);
        server.join().unwrap();
    }

    /// Leere, nur aus Leerraum bestehende, kaputte und Nicht-Objekt-Zeilen
    /// sowie Antworten ohne wartende Anfrage überspringt der Agent still — kein
    /// Parse-Fehler wie beim MCP-Server, keine Antwort.
    #[test]
    fn ungueltige_und_leere_eingabezeilen_werden_uebersprungen() {
        let (ein, aus, server) = roh_starten(ls_agent());
        ein.send(
            concat!(
                "\n",
                "   \n",
                "{kaputt\n",
                "[1,2]\n",
                r#"{"jsonrpc":"2.0","id":42,"result":{}}"#,
                "\n",
                r#"{"jsonrpc":"2.0","id":1,"method":"authenticate","params":{}}"#,
                "\n",
            )
            .as_bytes()
            .to_vec(),
        )
        .unwrap();
        drop(ein);
        server.join().unwrap();
        let zeilen: Vec<String> = aus.try_iter().collect();
        assert_eq!(zeilen, ["{\"id\":1,\"jsonrpc\":\"2.0\",\"result\":{}}\n"]);
    }

    /// Reißt die Verbindung ab, während eine Freigabe-Rückfrage offen ist,
    /// gilt die Freigabe als verweigert: das Tool läuft ohne Ausführung weiter,
    /// und über stdio wird der Auftrag noch zu Ende geführt.
    #[test]
    fn verbindungsabbruch_bei_offener_rueckfrage_gilt_als_abgelehnt() {
        let (ein, aus, server) = roh_starten(ls_agent());
        sitzung_mit_auftrag(&ein, &aus);
        let (frage, _) = roh_bis(&aus, r#"{"id":1,"jsonrpc":"2.0","method":"#);
        assert_eq!(frage, FREIGABE_FRAGE);
        drop(ein);
        let (antwort, gesehen) = roh_bis(&aus, r#"{"id":3,"#);
        assert_eq!(
            antwort,
            "{\"id\":3,\"jsonrpc\":\"2.0\",\"result\":{\"stopReason\":\"end_turn\"}}\n"
        );
        assert!(
            gesehen.iter().any(|g| g.contains(r#""text":"ABGELEHNT""#)
                && g.contains(r#""sessionUpdate":"tool_call_update""#)),
            "{gesehen:#?}"
        );
        server.join().unwrap();
    }

    #[test]
    fn prompt_bloecke_werden_zum_auftrag() {
        let t = prompt_text(&json!([
            {"type": "text", "text": "Erkläre das."},
            {"type": "resource_link", "uri": "file:///a.rs", "name": "a.rs"},
            {"type": "resource", "resource": {"uri": "file:///b.rs", "text": "fn b() {}"}},
            {"type": "image", "data": "…"}
        ]));
        assert_eq!(
            t,
            "Erkläre das.\n\n[Datei: file:///a.rs]\n\nDatei file:///b.rs:\n```\nfn b() {}\n```"
        );
        assert_eq!(tool_kind("edit_file"), "edit");
        assert_eq!(
            tool_title("explorer:x", "grep", &json!({"pattern": "fn"})),
            "[explorer] grep: fn"
        );
    }

    #[test]
    fn acp_image_prompt_preserves_order_and_rejects_bad_data_without_a_run() {
        let llm = Arc::new(FakeLlm::new(vec![vec![Chunk::text("ok")]]));
        let model = llm.clone();
        let (input, rx) = channel();
        let (tx, output) = channel();
        let worker = std::thread::spawn(move || {
            serve_with_options(
                Arc::new(move |_, _| Ok(Agent::new(model.clone(), ToolRegistry::new()))),
                RunStrategy::default(),
                BufReader::new(Kanal(rx, Vec::new())),
                Rohschnitt(tx, Vec::new()),
                "1.0",
                ServerOptions {
                    images: true,
                    ..Default::default()
                },
            )
        });
        let send = |id: u32, method: &str, params: Value| {
            let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
            input.send(format!("{request}\n").into_bytes()).unwrap();
            loop {
                let line = output.recv_timeout(Duration::from_secs(5)).unwrap();
                let response: Value = serde_json::from_str(&line).unwrap();
                if response["id"] == id {
                    break response;
                }
            }
        };
        let init = send(1, "initialize", json!({"protocolVersion":1}));
        assert_eq!(
            init["result"]["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        let sid = send(2, "session/new", json!({"cwd":"."}))["result"]["sessionId"].clone();
        let bad = send(
            3,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[
                {"type":"image","mimeType":"image/png","data":"invalid"}
            ]}),
        );
        assert_eq!(bad["error"]["code"], -32602);
        assert_eq!(llm.calls(), 0);
        let result = send(
            4,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[
                {"type":"text","text":"First"},
                {"type":"image","mimeType":"image/jpeg","data":"/9j/"},
                {"type":"text","text":"Second"},
                {"type":"image","mimeType":"image/gif","data":"R0lGODlh"}
            ]}),
        );
        assert_eq!(result["result"]["stopReason"], "end_turn");
        drop(input);
        worker.join().unwrap();
        let seen = llm.seen_messages.lock().unwrap();
        let parts = &seen[0].last().unwrap()["content"];
        assert_eq!(parts[0]["text"], "First");
        assert_eq!(parts[1]["image_url"]["url"], "data:image/jpeg;base64,/9j/");
        assert_eq!(parts[2]["text"].as_str().unwrap().trim(), "Second");
        assert_eq!(
            parts[3]["image_url"]["url"],
            "data:image/gif;base64,R0lGODlh"
        );
    }

    /// A connection to [`serve_sessions`]; `ask` returns the updates before
    /// the response, and the response.
    struct Client {
        input: Sender<Vec<u8>>,
        output: Receiver<String>,
        server: std::thread::JoinHandle<()>,
    }

    impl Client {
        fn connect(factory: SessionFactory, options: ServerOptions) -> Client {
            let (input, rx) = channel();
            let (tx, output) = channel();
            let input_end = BufReader::new(Kanal(rx, Vec::new()));
            let output_end = Rohschnitt(tx, Vec::new());
            let strategy = RunStrategy::default();
            let server = std::thread::spawn(move || {
                serve_sessions(factory, strategy, input_end, output_end, "1.0", options)
            });
            Client {
                input,
                output,
                server,
            }
        }

        fn ask(&self, method: &str, params: Value) -> (Vec<Value>, Value) {
            let request = json!({"jsonrpc":"2.0","id":"q","method":method,"params":params});
            self.input
                .send(format!("{request}\n").into_bytes())
                .unwrap();
            let mut before = Vec::new();
            loop {
                let line = self.output.recv_timeout(Duration::from_secs(10)).unwrap();
                let message: Value = serde_json::from_str(&line).unwrap();
                if message["id"] == "q" {
                    return (before, message);
                }
                before.push(message["params"]["update"].clone());
            }
        }

        fn close(self) {
            drop(self.input);
            self.server.join().unwrap();
        }
    }

    const STORED: ServerOptions = ServerOptions {
        images: false,
        cancel_on_disconnect: false,
        permission_timeout: None,
        stored_sessions: true,
    };

    #[test]
    fn a_stored_session_continues_over_a_new_connection() {
        let dir = std::env::temp_dir().join(format!("agentkit_acp_load_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let llm = Arc::new(FakeLlm::new(vec![
            vec![Chunk::tool(0, "c1", "grep", r#"{"pattern":"x"}"#)],
            vec![Chunk::text("first answer")],
            vec![Chunk::text("second answer")],
        ]));
        let (model, files) = (llm.clone(), dir.clone());
        let factory: SessionFactory = Arc::new(move |session: SessionRequest| {
            let file = files.join(format!("{}.json", session.id));
            if session.resume && !file.exists() {
                return Err("not stored".into());
            }
            let mut tools = ToolRegistry::new();
            tools.add("grep", "Search.", json!({"type": "object"}), |_| {
                Ok("hit".into())
            });
            let mut agent = Agent::new(model.clone(), tools);
            if session.resume {
                let history = crate::ShortTermMemory::load(file.to_str().unwrap())?;
                agent.adopt_history(history);
            }
            Ok((agent, Some(file)))
        });
        let prompt = |sid: &Value, text: &str| json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]});

        let client = Client::connect(factory.clone(), STORED);
        let (_, init) = client.ask("initialize", json!({}));
        assert_eq!(init["result"]["agentCapabilities"]["loadSession"], true);
        let (_, new) = client.ask("session/new", json!({"cwd": "/p"}));
        let sid = new["result"]["sessionId"].clone();
        let (_, other) = client.ask("session/new", json!({"cwd": "/p"}));
        assert_ne!(other["result"]["sessionId"], sid);
        client.ask("session/prompt", prompt(&sid, "first task"));
        let load = json!({"sessionId": sid, "cwd": "/p", "mcpServers": []});
        let (_, refused) = client.ask("session/load", load.clone());
        assert_eq!(refused["error"]["code"], -32602, "still open: {refused}");
        client.close();

        let client = Client::connect(factory, STORED);
        let (history, loaded) = client.ask("session/load", load);
        assert_eq!(
            loaded["result"]["modes"]["currentModeId"],
            SessionMode::Ask.label()
        );
        let shown: Vec<Value> = history
            .iter()
            .map(|u| {
                json!([
                    u["sessionUpdate"],
                    u["content"]["text"],
                    u["toolCallId"],
                    u["title"]
                ])
            })
            .collect();
        assert_eq!(
            shown,
            [
                json!(["user_message_chunk", "first task", null, null]),
                json!(["tool_call", null, "c1", "grep: x"]),
                json!(["tool_call_update", null, "c1", null]),
                json!(["agent_message_chunk", "first answer", null, null]),
            ]
        );
        assert_eq!(history[2]["content"][0]["content"]["text"], "hit");
        client.ask("session/prompt", prompt(&sid, "second task"));
        let seen = llm.seen_messages.lock().unwrap()[2].clone();
        let texts: Vec<&str> = seen.iter().map(content).collect();
        assert!(texts.ends_with(&["first task", "", "hit", "first answer", "second task"]));
        let (_, unknown) = client.ask("session/load", json!({"sessionId": "../x", "cwd": "/p"}));
        assert_eq!(unknown["error"]["message"], "not stored");
        client.close();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The connection breaks during a turn, and the client goes on over a new
    /// one before the old turn has ended (issue #711).
    #[test]
    fn a_turn_that_ends_late_does_not_overwrite_the_continued_session() {
        for continued in [true, false] {
            let dir = std::env::temp_dir().join(format!(
                "agentkit_acp_late_{continued}_{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let (started, has_started) = channel();
            let (release, released) = channel::<()>();
            // Only the agent of the first connection waits in its tool.
            let gate = Arc::new(Mutex::new(Some((started, released))));
            let files = dir.clone();
            let factory: SessionFactory = Arc::new(move |session: SessionRequest| {
                let file = files.join(format!("{}.json", session.id));
                let gate = gate.clone();
                let mut tools = ToolRegistry::new();
                tools.add("wait", "Waits.", json!({"type": "object"}), move |_| {
                    let (started, released) = gate.lock().unwrap().take().unwrap();
                    started.send(()).unwrap();
                    let _ = released.recv();
                    Ok("late".into())
                });
                let script = if session.resume {
                    vec![vec![Chunk::text("new answer")]]
                } else {
                    vec![
                        vec![Chunk::text("first answer")],
                        vec![Chunk::tool(0, "c1", "wait", "{}")],
                    ]
                };
                let mut agent = Agent::new(Arc::new(FakeLlm::new(script)), tools);
                if session.resume {
                    let history = crate::ShortTermMemory::load(file.to_str().unwrap())?;
                    agent.adopt_history(history);
                }
                Ok((agent, Some(file)))
            });
            let prompt = |sid: &Value, text: &str| json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]});
            let options = ServerOptions {
                cancel_on_disconnect: true,
                ..STORED
            };

            let old = Client::connect(factory.clone(), options);
            let (_, new) = old.ask("session/new", json!({"cwd": "/p"}));
            let sid = new["result"]["sessionId"].clone();
            old.ask("session/prompt", prompt(&sid, "task one"));
            let request = json!({"jsonrpc": "2.0", "id": "late", "method": "session/prompt", "params": prompt(&sid, "task two")});
            old.input.send(format!("{request}\n").into_bytes()).unwrap();
            has_started.recv_timeout(Duration::from_secs(10)).unwrap();
            let Client { input, server, .. } = old;
            drop(input);

            if continued {
                let client = Client::connect(factory, options);
                client.ask("session/load", json!({"sessionId": sid, "cwd": "/p"}));
                let (_, reply) = client.ask("session/prompt", prompt(&sid, "task three"));
                assert_eq!(reply["result"]["stopReason"], "end_turn");
                client.close();
            }
            release.send(()).unwrap();
            server.join().unwrap();

            let file = dir.join(format!("{}.json", sid.as_str().unwrap()));
            let stored = std::fs::read_to_string(file).unwrap();
            assert!(stored.contains("task one"), "{stored}");
            assert_eq!(stored.contains("task three"), continued, "{stored}");
            assert_eq!(stored.contains("new answer"), continued, "{stored}");
            // Without a successor the turn that was cut off is still kept.
            assert_eq!(stored.contains("task two"), !continued, "{stored}");
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    /// Whoever loaded the session last may write, whatever the order of the
    /// saves, and nobody writes over what another program stored.
    #[test]
    fn only_the_last_connection_that_loaded_a_session_stores_it() {
        let dir = std::env::temp_dir().join(format!("agentkit_acp_owner_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("s.json");
        let agent = |text: &str| {
            let mut agent = Agent::new(Arc::new(FakeLlm::new(vec![])), ToolRegistry::new());
            agent.memory.add_user(text);
            agent
        };
        let stored = || std::fs::read_to_string(&path).unwrap();
        let old = HistoryFile::new(path.clone());
        old.save(&agent("old one")).unwrap();
        let new = HistoryFile::new(path.clone());
        old.save(&agent("old two")).unwrap();
        new.take_over().unwrap();
        assert!(old.save(&agent("old three")).is_err());
        assert!(stored().contains("old two"));
        new.save(&agent("new one")).unwrap();
        assert!(old.save(&agent("old four")).is_err());

        // Without the owner file the content still tells them apart.
        let owner = dir.join("s.json.owner");
        std::fs::remove_file(&owner).unwrap();
        assert!(old.save(&agent("old five")).is_err());
        new.save(&agent("new two")).unwrap();
        assert!(stored().contains("new two"));

        // Continued in a terminal, which knows no owner.
        let terminal = agent("terminal").memory;
        terminal.save(path.to_str().unwrap()).unwrap();
        assert!(new.save(&agent("new three")).is_err());
        assert!(stored().contains("terminal"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_server_without_stored_sessions_does_not_load_any() {
        let options = ServerOptions::default();
        let client = Client::connect(unstored(ls_agent()), options);
        let (_, reply) = client.ask("session/load", json!({"sessionId": "a", "cwd": "/p"}));
        assert_eq!(reply["error"]["code"], -32601);
        client.close();
    }

    #[test]
    fn the_permission_timeout_is_an_option() {
        let options = ServerOptions {
            permission_timeout: Some(Duration::from_millis(20)),
            ..Default::default()
        };
        let client = Client::connect(unstored(ls_agent()), options);
        let (_, new) = client.ask("session/new", json!({"cwd": "/p"}));
        let sid = &new["result"]["sessionId"];
        let prompt = json!({"sessionId": sid, "prompt": [{"type": "text", "text": "go"}]});
        // Nobody answers. With the default the test would wait too long.
        let (updates, reply) = client.ask("session/prompt", prompt);
        assert_eq!(reply["result"]["stopReason"], "end_turn");
        let denied = |u: &Value| u["content"][0]["content"]["text"] == "ABGELEHNT";
        assert!(updates.iter().any(denied), "{updates:?}");
        client.close();
    }
}
