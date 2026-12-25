//! Der einzige Draht zum Modell.
//!
//! Ein LLM ist *Text rein -> Text raus*. Das [`Llm`]-Trait kapselt genau das:
//! - `complete()` : ein Call, eine fertige Antwort (für Compaction & Nicht-Streaming).
//! - `stream()`   : derselbe Call streamend -> Iterator über Chunks (Deltas).
//!
//! Anders als Pythons dünne Hülle um die OpenAI-SDK-Objekte definieren wir hier
//! ein kleines, providerneutrales Chunk-Modell ([`Chunk`]/[`Delta`]), das die
//! relevanten Felder des OpenAI-Streaming-Formats (`choices[0].delta…`) abbildet.
//! Das macht den Agent-Loop testbar (FakeLlm) und hält ihn vom HTTP-Code getrennt.

use serde_json::Value;
use std::cell::RefCell;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Ein fragmentierter Tool-Call aus einem Streaming-Delta (pro `index` zusammenzusetzen).
#[derive(Debug, Clone, Default)]
pub struct ToolCallDelta {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
}

/// Das `delta`-Feld eines Streaming-Chunks.
#[derive(Debug, Clone, Default)]
pub struct Delta {
    pub content: Option<String>,
    pub tool_calls: Vec<ToolCallDelta>,
    /// A piece of the model's visible thinking (see
    /// [`crate::AgentEvent::thinking_text`]). Display only: the loop never
    /// writes it into the history.
    pub thinking: Option<String>,
}

/// Token-Verbrauch EINES Modell-Calls, wie der Provider ihn meldet.
///
/// Providerneutral: OpenAI nennt es `prompt_tokens`/`completion_tokens`,
/// Anthropic `input_tokens`/`output_tokens` (plus Cache-Felder). Gemessen,
/// nicht geschätzt — die Zeichen/4-Heuristik der Kompaktierung bleibt davon
/// unberührt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Usage {
    /// Alle Eingabe-Tokens des Calls, aus dem Cache gelesene eingeschlossen.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Der Teil von `input_tokens`, der aus dem Prompt-Cache kam (billiger).
    pub cached_input_tokens: u64,
}

impl Usage {
    /// Summiert einen weiteren Call hinzu.
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
    }

    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

/// The usage of one call with the label of the model that ran it.
pub(crate) type ModelUsage = (Option<String>, Usage);

/// Ein Streaming-Chunk (vereinfacht: genau ein `choice`).
#[derive(Debug, Clone, Default)]
pub struct Chunk {
    pub delta: Delta,
    /// Verbrauch des ganzen Calls — trägt meist nur der LETZTE Chunk eines
    /// Streams (OpenAI: `stream_options.include_usage`, Anthropic:
    /// `message_delta`). `None` bei allen anderen und bei Providern, die
    /// nichts melden.
    /// If a server repeats it in several chunks, the last one counts.
    pub usage: Option<Usage>,
    /// Die Antwort endete an der Ausgabegrenze des Modells (OpenAI:
    /// `finish_reason: "length"`, Anthropic: `stop_reason: "max_tokens"` or
    /// `"model_context_window_exceeded"`).
    /// Der Stream ist dann vollständig übertragen, die ANTWORT aber nicht: der
    /// letzte Text oder die Argumente des letzten Tool-Aufrufs brechen mitten
    /// ab. Ohne das Signal hielt der Loop sie für fertig.
    pub truncated: bool,
}

impl Chunk {
    /// Bequemer Konstruktor für reine Text-Deltas (Tests/Benchmarks).
    pub fn text(s: &str) -> Self {
        Chunk {
            delta: Delta {
                content: Some(s.to_string()),
                ..Delta::default()
            },
            usage: None,
            truncated: false,
        }
    }

    /// A chunk with a piece of the model's thinking (provider adapters,
    /// tests, fake models).
    pub fn thinking(s: &str) -> Self {
        Chunk {
            delta: Delta {
                thinking: Some(s.to_string()),
                ..Delta::default()
            },
            ..Chunk::default()
        }
    }

    /// Bequemer Konstruktor für einen Tool-Call-Delta.
    pub fn tool(index: usize, id: &str, name: &str, arguments: &str) -> Self {
        Self::tool_delta(index, Some(id), Some(name), Some(arguments))
    }

    /// Ein Tool-Call-Fragment, in dem jedes Feld fehlen darf — so liefern es
    /// Streams, die Kopf (ID, Name) und Argumente getrennt schicken.
    pub fn tool_delta(
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
    ) -> Self {
        Chunk {
            delta: Delta {
                content: None,
                tool_calls: vec![ToolCallDelta {
                    index,
                    id: id.map(String::from),
                    name: name.map(String::from),
                    arguments: arguments.map(String::from),
                }],
                thinking: None,
            },
            usage: None,
            truncated: false,
        }
    }

    /// Ein reiner Verbrauchs-Chunk (Tests/Fake-Modelle), wie ihn ein Provider
    /// am Ende des Streams schickt.
    pub fn usage(input_tokens: u64, output_tokens: u64, cached_input_tokens: u64) -> Self {
        Chunk {
            delta: Delta::default(),
            usage: Some(Usage {
                input_tokens,
                output_tokens,
                cached_input_tokens,
            }),
            truncated: false,
        }
    }

    /// Ein leerer Schluss-Chunk, der meldet, dass die Antwort an der
    /// Ausgabegrenze abgeschnitten wurde (Tests/Fake-Modelle).
    pub fn truncated() -> Self {
        Chunk {
            truncated: true,
            ..Chunk::default()
        }
    }
}

/// Eine fertige (nicht gestreamte) Antwort.
#[derive(Debug, Clone, Default)]
pub struct Message {
    pub content: Option<String>,
    pub tool_calls: Vec<Value>,
}

/// Iterator über Streaming-Chunks.
///
/// Ein Element kann fehlschlagen: reißt die Verbindung mitten im Stream ab, ist
/// das KEIN reguläres Ende. Ohne diese Unterscheidung hätte der Loop eine halbe
/// Antwort für eine fertige gehalten und wäre mit Exit 0 gelaufen. Entspricht der
/// Ausnahme, die Pythons Generator an derselben Stelle wirft.
pub type ChunkStream = Box<dyn Iterator<Item = Result<Chunk, String>> + Send>;

/// Fertige Chunks als [`ChunkStream`] — für alle `Llm`-Implementierungen, die
/// ihre Antwort schon vollständig kennen (FakeLlm, Demo-Modus, Beispiele) und
/// deshalb nie mittendrin abbrechen können.
pub fn chunk_stream(chunks: Vec<Chunk>) -> ChunkStream {
    Box::new(chunks.into_iter().map(Ok))
}

/// The result of [`Llm::complete_with_usage`]: the reply (or its error) and
/// the usage the provider reported for the call, if any.
pub type MeteredReply = (Result<Message, String>, Option<Usage>);

/// `complete` fails with this when the reply ends at the output limit: its
/// callers use the text as a whole, for example in place of the history. The
/// stream reports the same as [`Chunk::truncated`].
#[cfg(feature = "openai")]
pub(crate) const CUT_OFF_ERROR: &str =
    "The reply was cut off at the output limit of the model (max output tokens).";

/// Der einzige Draht zum Modell. `Send + Sync`, damit Agenten über Threads laufen
/// können (Worker-Threads, parallele Sub-Agents).
pub trait Llm: Send + Sync {
    /// Display label for a run manifest. Omit credentials and request options.
    /// Custom models without a label appear as JSON null.
    fn trace_label(&self) -> Option<String> {
        self.label_override()
    }

    /// Ein Call -> EINE fertige `Message` (mit `content` und `tool_calls`).
    fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String>;

    /// Like [`Llm::complete`], plus the usage the provider reported for this
    /// call. Compaction and fact extraction call this, so their tokens reach
    /// the same `token_usage` events and totals as streamed calls.
    ///
    /// The usage stands next to the result, not inside it: a reply the
    /// provider answered and billed can still be an error (content filter,
    /// refusal), and its tokens count as well.
    ///
    /// Default: `complete()` without usage, for models that report none.
    /// Wrappers must forward it, or the usage of the wrapped model is lost.
    fn complete_with_usage(&self, messages: &[Value], tools: Option<&[Value]>) -> MeteredReply {
        (self.complete(messages, tools), None)
    }

    /// Derselbe Call streamend -> Iterator über Chunks (Deltas).
    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String>;

    /// Mutable routers return the current target for one agent step. The
    /// agent reads its fallback list and sends all retries through that same
    /// target; a compaction call also goes to one snapshot. The snapshot's
    /// [`Llm::trace_label`] names the usage of these calls, so a router that
    /// has a label of its own must return a target that carries it. Fixed
    /// models can use the default and be called directly.
    fn stream_snapshot(&self) -> Option<Arc<dyn Llm>> {
        None
    }

    /// Ordered alternatives for the agent to try on overload before the first
    /// chunk. Labels must be safe to display. The agent starts each step on
    /// the primary and never follows a fallback's own list. Report overload
    /// as an error starting with HTTP 429 or HTTP 529, or as the exact
    /// string `overloaded`, `overloaded_error`, `rate_limit_error` or
    /// `rate_limit_exceeded`. A successful chunk ends fallback eligibility.
    fn stream_fallbacks(&self) -> Vec<(String, Arc<dyn Llm>)> {
        Vec::new()
    }

    /// Ein Anzeigename, der sich seit dem Bau geändert hat (z. B. nach dem
    /// Wechsel zur Responses API); `None` = der beim Bau gemeldete gilt.
    fn label_override(&self) -> Option<String> {
        None
    }

    /// Was den Endpunkt über das Label hinaus unterscheidet, für den
    /// `--cache`-Schlüssel: das Label zeigt Zugangsdaten und Query-String der
    /// URL nicht. `None`, wenn das Label den Endpunkt schon eindeutig nennt.
    fn cache_identity(&self) -> Option<String> {
        None
    }

    /// Endpoint plus model or deployment, the unit a provider limits. A
    /// `Retry-After` makes every request with the same key wait, across all
    /// agents of the process, and no other. `None` = no own identity: all
    /// such models share one gate. Only a hash of it is kept, and it is never
    /// shown. Wrappers must forward it.
    fn rate_limit_key(&self) -> Option<String> {
        None
    }
}

/// Ein LLM, dessen Ziel sich zur Laufzeit austauschen lässt (`/model NAME`).
///
/// Der Agent reicht sein LLM beim Bau an Sub-Agenten, Schwarm und
/// Kontext-Verdichtung weiter. Tauschte man nur `agent.llm`, liefen die still
/// auf dem alten Modell weiter. Deshalb bekommen alle DIESELBE Hülle, und der
/// Wechsel geschieht in ihr — er greift ab dem nächsten Modell-Aufruf überall.
pub struct SwitchLlm {
    ziel: std::sync::RwLock<(std::sync::Arc<dyn Llm>, String)>,
}

impl SwitchLlm {
    /// `label` ist der Anzeigename (`openai:gpt-4o`), wie ihn die Frontends melden.
    pub fn new(llm: std::sync::Arc<dyn Llm>, label: impl Into<String>) -> Self {
        SwitchLlm {
            ziel: std::sync::RwLock::new((llm, label.into())),
        }
    }

    /// Change the target for future calls. A streaming agent step keeps its
    /// original target and fallback list through retries and compaction.
    pub fn set(&self, llm: std::sync::Arc<dyn Llm>, label: impl Into<String>) {
        *self.ziel.write().unwrap_or_else(|e| e.into_inner()) = (llm, label.into());
    }

    /// Anzeigename des aktiven Modells — der aktuelle, falls das Modell
    /// seinen seit dem Bau geändert hat.
    pub fn label(&self) -> String {
        let ziel = self.ziel.read().unwrap_or_else(|e| e.into_inner());
        ziel.0.label_override().unwrap_or_else(|| ziel.1.clone())
    }

    // Den `Arc` herausklonen statt die Sperre über den Aufruf zu halten: ein
    // Wechsel müsste sonst auf das Ende eines minutenlangen Streams warten.
    fn aktuell(&self) -> std::sync::Arc<dyn Llm> {
        self.ziel
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone()
    }
}

impl Llm for SwitchLlm {
    fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String> {
        self.aktuell().complete(messages, tools)
    }

    fn complete_with_usage(&self, messages: &[Value], tools: Option<&[Value]>) -> MeteredReply {
        self.aktuell().complete_with_usage(messages, tools)
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        self.aktuell().stream(messages, tools)
    }

    fn stream_snapshot(&self) -> Option<Arc<dyn Llm>> {
        let (target, label) = self.ziel.read().unwrap_or_else(|e| e.into_inner()).clone();
        Some(Arc::new(LabelledTarget {
            llm: target.stream_snapshot().unwrap_or(target),
            label,
        }))
    }

    fn stream_fallbacks(&self) -> Vec<(String, Arc<dyn Llm>)> {
        self.aktuell().stream_fallbacks()
    }

    fn label_override(&self) -> Option<String> {
        Some(self.label())
    }

    fn cache_identity(&self) -> Option<String> {
        self.aktuell().cache_identity()
    }

    fn rate_limit_key(&self) -> Option<String> {
        self.aktuell().rate_limit_key()
    }
}

/// The target a [`SwitchLlm`] had at one moment, together with its label: a
/// later [`SwitchLlm::set`] changes neither.
struct LabelledTarget {
    llm: Arc<dyn Llm>,
    label: String,
}

impl Llm for LabelledTarget {
    fn trace_label(&self) -> Option<String> {
        // As `SwitchLlm::label`.
        Some(
            self.llm
                .label_override()
                .unwrap_or_else(|| self.label.clone()),
        )
    }

    fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String> {
        self.llm.complete(messages, tools)
    }

    fn complete_with_usage(&self, messages: &[Value], tools: Option<&[Value]>) -> MeteredReply {
        self.llm.complete_with_usage(messages, tools)
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        self.llm.stream(messages, tools)
    }

    fn stream_fallbacks(&self) -> Vec<(String, Arc<dyn Llm>)> {
        self.llm.stream_fallbacks()
    }

    fn label_override(&self) -> Option<String> {
        self.trace_label()
    }

    fn cache_identity(&self) -> Option<String> {
        self.llm.cache_identity()
    }

    fn rate_limit_key(&self) -> Option<String> {
        self.llm.rate_limit_key()
    }
}

/// [`Llm::complete_with_usage`] with the label of the model that got the call.
/// Label and target are taken together before the call, so a `/model` while it
/// runs, or before the usage is reported, does not change the label.
pub(crate) fn complete_labelled(
    llm: &dyn Llm,
    messages: &[Value],
    tools: Option<&[Value]>,
) -> (Result<Message, String>, Option<ModelUsage>) {
    let snapshot = llm.stream_snapshot();
    let target = snapshot.as_deref().unwrap_or(llm);
    let label = target.trace_label();
    let (reply, usage) = target.complete_with_usage(messages, tools);
    (reply, usage.map(|usage| (label, usage)))
}

#[cfg(feature = "openai")]
pub use openai::{azure_from_env, openai_from_env, openai_responses_from_env, OpenAiLlm, WireApi};

pub(crate) fn overload_kind(kind: &str) -> bool {
    matches!(
        kind,
        "overloaded" | "overloaded_error" | "rate_limit_error" | "rate_limit_exceeded"
    )
}

#[cfg(feature = "openai")]
fn fallback_names(primary: &str, list: &str) -> Vec<String> {
    let mut names = Vec::new();
    for name in list.split(',').map(str::trim) {
        if !name.is_empty() && name != primary && !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    names
}

#[cfg(feature = "openai")]
fn token_limit(name: &str, raw: &str) -> Result<Option<u64>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    raw.parse::<u64>()
        .ok()
        .filter(|&n| n > 0)
        .map(Some)
        .ok_or_else(|| format!("{name} must be a positive integer"))
}

/// Check only the selected provider before automatic selection can fall
/// through to a different provider on invalid request settings.
#[cfg(feature = "openai")]
pub fn validate_request_env(provider: &str) -> Result<(), String> {
    match provider {
        "azure" | "openai" | "openai/responses" => openai::RequestOptions::from_env().map(|_| ()),
        "anthropic" => anthropic::max_tokens_from_env().map(|_| ()),
        _ => Ok(()),
    }
}

/// Lokaler Pseudo-Server für Tests der HTTP-Adapter: nimmt genau einen
/// Request an, antwortet mit `body` und liefert Request-Pfad und JSON-Body.
#[cfg(all(test, feature = "openai"))]
pub(crate) mod test_server {
    use serde_json::Value;
    use std::io::{Read, Write};

    /// `(api_root, handle)`: `api_root` = `http://127.0.0.1:<port>/v1`.
    pub(crate) fn serve_once(
        content_type: &'static str,
        body: String,
    ) -> (String, std::thread::JoinHandle<(String, Value)>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || answer(&listener, 200, content_type, &body));
        (format!("http://127.0.0.1:{port}/v1"), handle)
    }

    /// Wie [`serve_once`], aber nacheinander je eine Verbindung pro Antwort
    /// `(status, content_type, body)`; liefert Pfad und Body jedes Requests.
    pub(crate) fn serve(
        replies: Vec<(u16, &'static str, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<(String, Value)>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            replies
                .into_iter()
                .map(|(status, content_type, body)| answer(&listener, status, content_type, &body))
                .collect()
        });
        (format!("http://127.0.0.1:{port}/v1"), handle)
    }

    /// Nimmt eine Verbindung an, liest den Request und antwortet.
    fn answer(
        listener: &std::net::TcpListener,
        status: u16,
        content_type: &str,
        body: &str,
    ) -> (String, Value) {
        let (mut sock, _) = listener.accept().unwrap();
        let request = read_request(&mut sock);
        write!(
            sock,
            "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        request
    }

    pub(crate) fn read_request(sock: &mut std::net::TcpStream) -> (String, Value) {
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        let (head, rest) = loop {
            let n = sock.read(&mut buf).unwrap();
            request.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&request).to_string();
            if let Some(pos) = text.find("\r\n\r\n") {
                break (text[..pos].to_string(), request[pos + 4..].to_vec());
            }
        };
        let len: usize = head
            .lines()
            .find_map(|l| {
                l.to_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap())
            })
            .unwrap();
        let mut payload = rest;
        while payload.len() < len {
            let n = sock.read(&mut buf).unwrap();
            payload.extend_from_slice(&buf[..n]);
        }
        let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
        (path, serde_json::from_slice(&payload).unwrap())
    }
}

/// Der Text einer Nachricht im Chat-Format — `content` als String oder als
/// Liste von Teilen (nur deren Text). Geteilt von den Adaptern, die den
/// Verlauf an der Leitung übersetzen.
#[cfg(feature = "openai")]
fn text_of(m: &Value) -> String {
    match &m["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Was ein Anbieter-Handler aus einem SSE-Ereignis macht.
#[cfg(feature = "openai")]
enum SseStep {
    /// Nichts für den Loop (Keep-Alive-artige oder unbekannte Ereignisse).
    Skip,
    /// Ein Chunk, der Stream läuft weiter.
    Chunk(Chunk),
    /// Der Stream ist zu Ende: erst der Chunk, dann der Fehler, beide
    /// optional. Ein Endfehler nach dem Verbrauchs-Chunk, damit
    /// `--usage-file` auch einen am Ende abgelehnten Aufruf zählt.
    End {
        chunk: Option<Chunk>,
        error: Option<String>,
    },
}

thread_local! {
    /// Set on the thread of a model call, see [`watch_caller`].
    static CALLER_GONE: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// The model call of this thread ends as soon as it can once `gone` is set:
/// nobody waits for its answer any more.
pub(crate) fn watch_caller(gone: Arc<AtomicBool>) {
    CALLER_GONE.with(|flag| *flag.borrow_mut() = Some(gone));
}

#[cfg(feature = "openai")]
fn caller_gone() -> bool {
    CALLER_GONE.with(|flag| {
        let flag = flag.borrow();
        flag.as_ref()
            .is_some_and(|gone| gone.load(std::sync::atomic::Ordering::SeqCst))
    })
}

/// Die eine SSE-Schleife aller HTTP-Adapter: Zeilen lesen, `data:`-Payloads
/// als `E` parsen, an `handle` geben, das Ende erkennen.
///
/// - `event:`-, Kommentar- (`:`) und Leerzeilen werden übersprungen, ebenso
///   ein leerer `data:`-Payload (Keep-Alive); der Ereignistyp steht bei allen
///   Anbietern auch im JSON.
/// - `end_marker`: ein Payload, der den Stream ohne JSON beendet (Chat:
///   `[DONE]`). `end_name` nennt das erwartete Schluss-Ereignis in der
///   Meldung, wenn der Stream ohne es endet — dann war er abgeschnitten, und
///   das muss als Fehler heraus, nicht als Dateiende.
/// - Ein `data:`-Payload, der kein JSON oder nicht von der erwarteten Form
///   ist, ist ein Stream-Fehler. Überspringen hieße, einen Teil der Antwort
///   still zu verlieren. Die Meldung nennt nur den Ereignistyp, nie den Inhalt.
/// - Lesefehler beenden den Stream.
#[cfg(feature = "openai")]
fn sse_event_stream<E, H>(
    mut lines: impl Iterator<Item = std::io::Result<String>> + Send + 'static,
    end_marker: Option<&'static str>,
    end_name: &'static str,
    mut handle: H,
) -> ChunkStream
where
    E: serde::de::DeserializeOwned,
    H: FnMut(E) -> SseStep + Send + 'static,
{
    let mut finished = false;
    let mut pending_error: Option<String> = None;
    Box::new(std::iter::from_fn(move || loop {
        if let Some(e) = pending_error.take() {
            return Some(Err(e));
        }
        if finished {
            return None;
        }
        let step = match lines.next() {
            // Also ends a server that sends nothing but keep-alives.
            Some(Ok(_)) if caller_gone() => return None,
            Some(Ok(line)) => {
                let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
                    continue;
                };
                if payload.is_empty() {
                    continue;
                }
                if end_marker == Some(payload) {
                    SseStep::End {
                        chunk: None,
                        error: None,
                    }
                } else {
                    match serde_json::from_str::<E>(payload) {
                        Ok(ev) => handle(ev),
                        Err(_) => SseStep::End {
                            chunk: None,
                            error: Some(unreadable_event(payload)),
                        },
                    }
                }
            }
            Some(Err(e)) => SseStep::End {
                chunk: None,
                error: Some(format!("Stream-Lesefehler: {e}")),
            },
            None => SseStep::End {
                chunk: None,
                error: Some(format!("Stream endete ohne '{end_name}' — abgeschnitten")),
            },
        };
        match step {
            SseStep::Skip => continue,
            SseStep::Chunk(chunk) => return Some(Ok(chunk)),
            SseStep::End { chunk, error } => {
                finished = true;
                match chunk {
                    Some(chunk) => {
                        pending_error = error;
                        return Some(Ok(chunk));
                    }
                    None => return error.map(Err),
                }
            }
        }
    }))
}

/// Meldung für einen unlesbaren `data:`-Payload. Nennt höchstens den
/// Ereignistyp aus dem JSON, und den nur als kurzes Token — nie Inhalt, der
/// kann Nutzerdaten tragen.
#[cfg(feature = "openai")]
fn unreadable_event(payload: &str) -> String {
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return "Stream-Ereignis ist kein gültiges JSON — Stream abgebrochen".to_string();
    };
    let kind = v["type"]
        .as_str()
        .filter(|t| {
            !t.is_empty()
                && t.len() <= 64
                && t.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
        })
        .unwrap_or("?");
    format!("Stream-Ereignis ({kind}) hat eine unerwartete Form — Stream abgebrochen")
}

#[cfg(feature = "openai")]
mod anthropic;
#[cfg(feature = "openai")]
pub use anthropic::{anthropic_from_env, AnthropicLlm, ANTHROPIC_DEFAULT_MODEL};

#[cfg(feature = "openai")]
mod responses;

#[cfg(feature = "openai")]
mod openai {
    //! Echter OpenAI/Azure-Pfad über `ureq` (synchron, SSE zeilenweise geparst).

    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    /// Socket-Timeouts des HTTP-Agenten. Ohne sie hat ureq KEINE Lesegrenze: ein
    /// Provider, der die Verbindung offen hält aber nichts mehr schickt, hielte den
    /// Lauf für immer auf. A stop does not wait for them (`agent/open_stream.rs`).
    ///
    /// Die Grenze gilt je Lese-/Schreibvorgang, nicht für den ganzen Call: ein
    /// langer, aber aktiver Stream läuft weiter, nur die Stille wird begrenzt.
    /// Großzügig gewählt — bei Reasoning-Modellen liegen zwischen Request und
    /// erstem Token gut und gern Minuten.
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
    const IO_TIMEOUT: Duration = Duration::from_secs(300);

    /// Der HTTP-Agent mit den Timeouts oben — geteilt mit dem Anthropic-Pfad,
    /// der dieselbe Stille-Grenze braucht.
    ///
    /// It follows no redirects: they would send the API key (`api-key`,
    /// `x-api-key`) to wherever the answer points, even to plain http. Send with
    /// [`send_json`], which turns such an answer into an error.
    pub(super) fn http_agent() -> ureq::Agent {
        ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(CONNECT_TIMEOUT)
            .timeout_read(IO_TIMEOUT)
            .timeout_write(IO_TIMEOUT)
            .build()
    }

    /// Sends `body` through an [`http_agent`]. ureq hands a redirect that is not
    /// followed back as a success; here it is a status error like a 4xx.
    pub(super) fn send_json(
        request: ureq::Request,
        body: Value,
    ) -> Result<ureq::Response, Box<ureq::Error>> {
        match request.send_json(body)? {
            resp if resp.status() >= 300 => Err(Box::new(ureq::Error::Status(resp.status(), resp))),
            resp => Ok(resp),
        }
    }

    const OPENAI_API_ROOT: &str = "https://api.openai.com/v1";
    const CHAT_PATH: &str = "/chat/completions";
    const RESPONSES_PATH: &str = "/responses";

    /// Leitungsformat des OpenAI-Pfads (`OPENAI_WIRE_API`, `--wire-api`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum WireApi {
        /// `POST …/chat/completions` — der Default.
        Chat,
        /// `POST …/responses` (`llm/responses.rs`), z. B. für Modelle, die
        /// Tools mit Denktiefe nur dort annehmen.
        Responses,
        /// Nicht ausdrücklich gewählt: Chat Completions, bis der Endpunkt auf
        /// Tools mit Denktiefe mit dem 400 „… use /v1/responses …" antwortet —
        /// dann für den Rest des Laufs die Responses API (nicht auf Azure).
        Auto,
    }

    impl WireApi {
        /// `chat` oder `responses` (Groß-/Kleinschreibung und Rand egal); leer
        /// = `chat`. Alles andere ist ein Fehler: still beim Chat-Format zu
        /// landen, hieße den 400 erneut zu sehen.
        pub fn parse(value: &str) -> Result<Self, String> {
            match value.trim().to_lowercase().as_str() {
                "" | "chat" => Ok(WireApi::Chat),
                "responses" => Ok(WireApi::Responses),
                _ => Err(format!(
                    "OPENAI_WIRE_API: unbekannter Wert »{}« (chat | responses)",
                    value.trim()
                )),
            }
        }

        /// Wie [`WireApi::parse`], aber leer = [`WireApi::Auto`]: der Wert einer
        /// Einstellung, die auch fehlen darf.
        pub fn from_setting(value: &str) -> Result<Self, String> {
            if value.trim().is_empty() {
                return Ok(WireApi::Auto);
            }
            Self::parse(value)
        }

        /// Aus `OPENAI_WIRE_API`; fehlt die Variable oder ist sie leer, `Auto`.
        pub fn from_env() -> Result<Self, String> {
            Self::from_setting(&std::env::var("OPENAI_WIRE_API").unwrap_or_default())
        }

        /// Der Azure-Pfad (Deployment-URL) spricht nur Chat Completions. Mit
        /// `responses` gewählt ist das ein Fehler, kein stilles Chat.
        pub fn check_azure(self) -> Result<(), String> {
            match self {
                WireApi::Chat | WireApi::Auto => Ok(()),
                WireApi::Responses => Err(AZURE_ONLY_CHAT.to_string()),
            }
        }

        /// Anbieter `openai/responses` ist fest auf der Responses API: ein
        /// ausdrückliches `chat` ist ein Widerspruch, kein stilles Überstimmen.
        pub fn check_responses_provider(self) -> Result<(), String> {
            match self {
                WireApi::Chat => Err(RESPONSES_NOT_CHAT.to_string()),
                WireApi::Responses | WireApi::Auto => Ok(()),
            }
        }

        fn path(self) -> &'static str {
            match self {
                WireApi::Chat | WireApi::Auto => CHAT_PATH,
                WireApi::Responses => RESPONSES_PATH,
            }
        }
    }

    const AZURE_ONLY_CHAT: &str = "Die Responses API ist für den Azure-Pfad \
        (AZURE_OPENAI_*, --provider azure) nicht abgebildet. Entweder --wire-api chat \
        oder --provider openai mit OPENAI_BASE_URL auf die /openai/v1-Wurzel des Endpunkts";

    #[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
    pub(super) struct RequestOptions {
        max_output_tokens: Option<u64>,
        temperature: Option<f64>,
        parallel_tool_calls: Option<bool>,
    }

    impl RequestOptions {
        pub(super) fn from_env() -> Result<Self, String> {
            Self::parse(
                &std::env::var("OPENAI_MAX_OUTPUT_TOKENS").unwrap_or_default(),
                &std::env::var("OPENAI_TEMPERATURE").unwrap_or_default(),
                &std::env::var("OPENAI_PARALLEL_TOOL_CALLS").unwrap_or_default(),
            )
        }

        fn parse(limit: &str, temp: &str, parallel: &str) -> Result<Self, String> {
            let temperature = match temp.trim() {
                "" => None,
                value => Some(
                    value
                        .parse::<f64>()
                        .ok()
                        .filter(|t| (0.0..=2.0).contains(t))
                        .ok_or("OPENAI_TEMPERATURE must be between 0 and 2")?,
                ),
            };
            let parallel_tool_calls = match parallel.trim().to_ascii_lowercase().as_str() {
                "" => None,
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => return Err("OPENAI_PARALLEL_TOOL_CALLS must be true, false, 1 or 0".into()),
            };
            Ok(Self {
                max_output_tokens: token_limit("OPENAI_MAX_OUTPUT_TOKENS", limit)?,
                temperature,
                parallel_tool_calls,
            })
        }

        fn apply(&self, body: &mut Value, wire: WireApi) {
            if let Some(limit) = self.max_output_tokens {
                let key = match wire {
                    WireApi::Responses => "max_output_tokens",
                    _ => "max_completion_tokens",
                };
                body[key] = json!(limit);
            }
            if let Some(t) = self.temperature {
                body["temperature"] = json!(t);
            }
            // Compaction and other tool-free requests must omit tool options.
            let has_tools = body["tools"].as_array().is_some_and(|t| !t.is_empty());
            if let Some(parallel) = self.parallel_tool_calls.filter(|_| has_tools) {
                body["parallel_tool_calls"] = json!(parallel);
            }
        }
    }

    /// Wickelt einen OpenAI-kompatiblen Endpunkt + Modell/Deployment.
    pub struct OpenAiLlm {
        fallbacks: Vec<(String, Arc<dyn Llm>)>,
        /// OpenAI/kompatibel: die API-Wurzel (z. B. `https://api.openai.com/v1`),
        /// den Pfad des Leitungsformats hängt [`OpenAiLlm::endpoint`] an. Azure:
        /// die vollständige Deployment-URL (nur Chat Completions).
        base: String,
        /// Der Query-String der OpenAI-/kompatiblen API-Wurzel mit `?` (oder
        /// leer); er gehört HINTER den Pfad des Leitungsformats.
        query: String,
        api_key: String,
        /// Azure verlangt den Key im Header `api-key`, OpenAI in `Authorization`.
        azure: bool,
        model: String,
        /// Optionales `response_format` (z. B. `{"type":"json_object"}` für die
        /// OpenAI/Azure Structured-Outputs- bzw. JSON-Mode-Erzwingung). Wird, falls
        /// gesetzt, unverändert in den Request-Body übernommen.
        response_format: Option<Value>,
        request_options: RequestOptions,
        reasoning_effort: Option<(String, &'static str)>,
        /// `reasoning.summary` for the Responses API (`OPENAI_REASONING_SUMMARY`,
        /// e.g. `auto`). Opt-in: some accounts must be verified before they may
        /// request summaries and get a 400 otherwise. Not part of
        /// [`Llm::cache_identity`]: it changes what is shown, not the answer.
        reasoning_summary: Option<String>,
        /// Gesetzt, sobald der Endpunkt Function-Tools nur ohne Reasoning annimmt
        /// (siehe [`Failure::names_effort_400`]); ab dann geht `reasoning_effort: "none"` mit.
        no_reasoning: AtomicBool,
        /// Gewähltes Leitungsformat; siehe [`OpenAiLlm::with_wire_api`]. Das
        /// wirksame liefert [`OpenAiLlm::wire`].
        wire: WireApi,
        /// Nur bei [`WireApi::Auto`]: gesetzt, sobald auf die Responses API
        /// gewechselt wurde; gilt dann für den Rest des Laufs und für alle, die
        /// dieses LLM teilen (Sub-Agenten).
        switched_to_responses: AtomicBool,
        /// Einmal gebaut und wiederverwendet — der Agent hält den Verbindungs-Pool,
        /// ein neuer je Request würde für jeden Modell-Call neu TLS aushandeln.
        agent: ureq::Agent,
    }

    impl OpenAiLlm {
        /// Apply the CLI fallback list after schema, wire and effort selection.
        pub(crate) fn with_env_fallbacks(mut self) -> Self {
            let key = if self.azure {
                "AZURE_OPENAI_FALLBACK_DEPLOYMENTS"
            } else {
                "OPENAI_FALLBACK_MODELS"
            };
            for name in fallback_names(&self.model, &std::env::var(key).unwrap_or_default()) {
                let mut other = if self.azure {
                    match azure_for_deployment(Some(&name)) {
                        Ok(llm) => llm,
                        Err(e) => {
                            eprintln!("[WARN] Skipping fallback deployment: {e}");
                            continue;
                        }
                    }
                } else {
                    let mut llm = Self::new(self.base.clone(), false, &self.api_key, &name);
                    llm.query.clone_from(&self.query);
                    llm
                };
                other.wire = self.wire;
                other.request_options = self.request_options.clone();
                other.response_format.clone_from(&self.response_format);
                other.reasoning_effort.clone_from(&self.reasoning_effort);
                other.reasoning_summary.clone_from(&self.reasoning_summary);
                self.fallbacks.push((other.label(), Arc::new(other)));
            }
            self
        }

        fn new(base: String, azure: bool, api_key: &str, model: &str) -> Self {
            OpenAiLlm {
                fallbacks: Vec::new(),
                base,
                query: String::new(),
                azure,
                api_key: api_key.to_string(),
                model: model.to_string(),
                response_format: None,
                request_options: RequestOptions::default(),
                reasoning_effort: None,
                reasoning_summary: None,
                no_reasoning: AtomicBool::new(false),
                wire: WireApi::Chat,
                switched_to_responses: AtomicBool::new(false),
                agent: http_agent(),
            }
        }

        /// Standard-OpenAI: `https://api.openai.com/v1/chat/completions`.
        pub fn openai(api_key: &str, model: &str) -> Self {
            Self::compatible(OPENAI_API_ROOT, api_key, model)
        }

        /// Beliebiger **OpenAI-kompatibler** Endpunkt (lokale Server: Ollama,
        /// LM Studio, vLLM, llama.cpp, …). `base_url` ist die API-Wurzel inkl.
        /// Versionspfad, z. B. `http://localhost:11434/v1` — angehängt wird nur
        /// noch `/chat/completions`. Ein leerer `api_key` ist erlaubt (lokale
        /// Server verlangen meist keinen); dann wird kein `Authorization`-Header
        /// gesendet.
        ///
        /// Ein Query-String in `base_url` (`…/v1?x=1`) bleibt erhalten und
        /// steht in der Request-URL hinter dem Pfad.
        pub fn compatible(base_url: &str, api_key: &str, model: &str) -> Self {
            // Ein Fragment geht nie auf die Leitung; dahinter angehängt
            // verschluckte es den Pfad.
            let base_url = base_url.split('#').next().unwrap_or(base_url);
            let (root, query) = match base_url.split_once('?') {
                Some((root, query)) if !query.is_empty() => (root, format!("?{query}")),
                Some((root, _)) => (root, String::new()),
                None => (base_url, String::new()),
            };
            let mut llm = Self::new(
                root.trim_end_matches('/').to_string(),
                false,
                api_key,
                model,
            );
            llm.query = query;
            llm
        }

        /// Azure-OpenAI: vollständige Deployment-URL inkl. `api-version`.
        pub fn azure(endpoint: &str, api_key: &str, deployment: &str, api_version: &str) -> Self {
            let base = endpoint.trim_end_matches('/');
            let url = format!(
                "{base}/openai/deployments/{deployment}/chat/completions?api-version={api_version}"
            );
            Self::new(url, true, api_key, deployment)
        }

        /// Setzt das `response_format` (Structured Outputs / JSON-Mode). Builder-Stil.
        pub fn with_response_format(mut self, fmt: Value) -> Self {
            self.response_format = Some(fmt);
            self
        }

        /// Wählt das Leitungsformat (siehe `llm/responses.rs`). Azure kennt nur
        /// Chat — dort ist [`WireApi::Responses`] ein Fehler.
        pub fn with_wire_api(mut self, wire: WireApi) -> Result<Self, String> {
            if self.azure {
                wire.check_azure()?;
            }
            self.wire = wire;
            Ok(self)
        }

        /// Das wirksame Leitungsformat: `Chat` oder `Responses`, bei `Auto`
        /// je nachdem, ob schon gewechselt wurde.
        fn wire(&self) -> WireApi {
            match self.wire {
                WireApi::Auto if self.switched_to_responses.load(Ordering::Relaxed) => {
                    WireApi::Responses
                }
                WireApi::Auto => WireApi::Chat,
                wire => wire,
            }
        }

        /// Die Request-URL: API-Wurzel plus `/chat/completions` bzw.
        /// `/responses`; bei Azure die Deployment-URL.
        #[cfg(test)]
        fn endpoint(&self) -> String {
            if self.azure {
                return self.base.clone();
            }
            self.endpoint_for(self.wire())
        }

        /// Die Request-URL für ein bestimmtes (wirksames) Leitungsformat.
        fn endpoint_for(&self, wire: WireApi) -> String {
            if self.azure {
                return self.base.clone();
            }
            format!("{}{}{}", self.base, wire.path(), self.query)
        }

        /// Anzeigename für Titel- und Statuszeile: `azure:<deployment>`,
        /// `openai:<modell>`, ein eigener Endpunkt mit ` @ <api-wurzel>` —
        /// ohne Zugangsdaten und Query-String (siehe
        /// [`crate::config::url_for_display`]). Die Responses API steht im
        /// Anbieterteil (`openai/responses:<modell>`); so bleibt der Modellname
        /// hinter dem ersten `:` und vor ` @ `, wo die Verbrauchsdatei ihn liest.
        pub fn label(&self) -> String {
            if self.azure {
                return format!("azure:{}", self.model);
            }
            let provider = match self.wire() {
                WireApi::Responses => "openai/responses",
                _ => "openai",
            };
            if self.base == OPENAI_API_ROOT {
                format!("{provider}:{}", self.model)
            } else {
                format!(
                    "{provider}:{} @ {}",
                    self.model,
                    crate::config::url_for_display(&self.base)
                )
            }
        }

        /// Kurzform für strikten JSON-Mode (`{"type":"json_object"}`).
        pub fn json_mode(self) -> Self {
            self.with_response_format(json!({"type": "json_object"}))
        }

        fn with_env_settings(mut self) -> Result<Self, String> {
            let effort = std::env::var("OPENAI_REASONING_EFFORT").ok();
            self.set_reasoning_effort(effort.as_deref(), "OPENAI_REASONING_EFFORT");
            self.reasoning_summary = std::env::var("OPENAI_REASONING_SUMMARY")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            self.request_options = RequestOptions::from_env()?;
            Ok(self)
        }

        /// Setzt die Denktiefe aus dem CLI-Flag, falls es angegeben wurde.
        pub fn with_cli_reasoning_effort(mut self, effort: Option<&str>) -> Self {
            if effort.is_some() {
                self.set_reasoning_effort(effort, "--reasoning-effort");
            }
            self
        }

        fn set_reasoning_effort(&mut self, effort: Option<&str>, source: &'static str) {
            self.reasoning_effort = effort
                .map(str::trim)
                .filter(|effort| !effort.is_empty())
                .map(|effort| (effort.to_owned(), source));
        }

        #[cfg(test)]
        fn body(&self, messages: &[Value], tools: Option<&[Value]>, stream: bool) -> Value {
            let wire = self.wire();
            self.body_for(wire, self.effort_for(wire, tools), messages, tools, stream)
        }

        /// Die Denktiefe, die ein Versuch im Format `wire` mitschickt: die
        /// ausdrückliche, sonst `none`, sobald der Endpunkt Tools nur ohne
        /// Reasoning annahm — außer nach dem automatischen Wechsel zur
        /// Responses API: das `none` galt Chat Completions.
        fn effort_for(&self, wire: WireApi, tools: Option<&[Value]>) -> Option<&str> {
            if let Some((effort, _)) = &self.reasoning_effort {
                return Some(effort.as_str());
            }
            let auto_switched = self.wire == WireApi::Auto && wire == WireApi::Responses;
            (tools.is_some() && self.no_reasoning.load(Ordering::Relaxed) && !auto_switched)
                .then_some("none")
        }

        fn body_for(
            &self,
            wire: WireApi,
            effort: Option<&str>,
            messages: &[Value],
            tools: Option<&[Value]>,
            stream: bool,
        ) -> Value {
            if wire == WireApi::Responses {
                let mut body = responses::body(
                    &self.model,
                    messages,
                    tools,
                    effort,
                    self.response_format.as_ref(),
                    stream,
                );
                if let Some(summary) = self.reasoning_summary.as_ref().filter(|_| stream) {
                    body["reasoning"]["summary"] = json!(summary);
                }
                self.request_options.apply(&mut body, wire);
                return body;
            }
            let mut body = json!({
                "model": self.model,
                "messages": messages,
            });
            if let Some(t) = tools {
                body["tools"] = json!(t);
                body["tool_choice"] = json!("auto");
            }
            if let Some(effort) = effort {
                body["reasoning_effort"] = json!(effort);
            }
            if let Some(fmt) = &self.response_format {
                body["response_format"] = fmt.clone();
            }
            if stream {
                body["stream"] = json!(true);
                // Ohne diese Option schickt der Stream KEINEN Verbrauch — die
                // Summe je Lauf (`token_usage`-Events) bliebe leer. Azure
                // (ab 2024-09) und die gängigen lokalen Server verstehen sie.
                body["stream_options"] = json!({"include_usage": true});
            }
            self.request_options.apply(&mut body, wire);
            body
        }

        /// Schickt den Request und liefert ihn mit dem Leitungsformat, in dem
        /// er ging — die Antwort ist in genau diesem zu lesen, auch wenn ein
        /// paralleler Lauf (Sub-Agent) das LLM inzwischen umgeschaltet hat.
        ///
        /// Lehnt der Endpunkt Tools wegen Reasoning ab, einmal mit
        /// `reasoning_effort: "none"` wiederholen und es sich merken. Nicht
        /// vorab senden: Modelle ohne Reasoning lehnen den Parameter ab.
        ///
        /// Bei [`WireApi::Auto`] und dem 400 „… use /v1/responses …" auf einen
        /// Chat-Request: zur Responses API wechseln — sofort, wenn der Request
        /// schon eine ausdrückliche Denktiefe oder `none` trug, sonst erst nach
        /// der Wiederholung mit `none`, wenn auch sie an demselben 400 scheitert.
        fn send(
            &self,
            messages: &[Value],
            tools: Option<&[Value]>,
            stream: bool,
        ) -> Result<(ureq::Response, WireApi), String> {
            let explicit = self.reasoning_effort.as_ref().map(|(_, source)| *source);
            let wire = self.wire();
            let effort = self.effort_for(wire, tools);
            // Wer schon die Responses API spricht, braucht den Hinweis darauf
            // nicht; Azure kann sie hier nicht (siehe `WireApi::check_azure`).
            let hint_responses = !self.azure && wire == WireApi::Chat;
            let may_switch = hint_responses && self.wire == WireApi::Auto;
            let attempt = |effort: Option<&str>| {
                self.post(wire, effort, messages, tools, stream)
                    .map(|r| (r, wire))
            };
            let describe = |f: Failure| f.describe(explicit, hint_responses);
            let failure = match attempt(effort) {
                Ok(ok) => return Ok(ok),
                // No second request for a run that was stopped.
                Err(f) if caller_gone() => return Err(describe(f)),
                Err(f) => f,
            };
            let wants = failure.wants_responses();
            let none_helps = explicit.is_none()
                && tools.is_some()
                && effort != Some("none")
                && (failure.names_effort_400() || (may_switch && wants));
            if none_helps {
                self.no_reasoning.store(true, Ordering::Relaxed);
                return match attempt(Some("none")) {
                    Ok(ok) => Ok(ok),
                    Err(f) if may_switch && f.wants_responses() => {
                        self.switch_and_retry(messages, tools, stream)
                    }
                    Err(f) => Err(describe(f)),
                };
            }
            if may_switch && wants {
                return self.switch_and_retry(messages, tools, stream);
            }
            Err(describe(failure))
        }

        /// Ein HTTP-Versuch im Format `wire` mit der Denktiefe `effort`.
        fn post(
            &self,
            wire: WireApi,
            effort: Option<&str>,
            messages: &[Value],
            tools: Option<&[Value]>,
            stream: bool,
        ) -> Result<ureq::Response, Failure> {
            let body = self.body_for(wire, effort, messages, tools, stream);
            send_json(self.request(wire), body).map_err(|e| Failure::from(*e))
        }

        /// Wechselt zur Responses API und wiederholt den Request dort einmal,
        /// mit der ursprünglichen Denktiefe. Ein Fehler danach trägt weder den
        /// Hinweis auf `--wire-api` noch die Herkunft der Denktiefe — beides
        /// galt dem Chat-Request.
        fn switch_and_retry(
            &self,
            messages: &[Value],
            tools: Option<&[Value]>,
            stream: bool,
        ) -> Result<(ureq::Response, WireApi), String> {
            self.switch_to_responses();
            let wire = WireApi::Responses;
            let effort = self.effort_for(wire, tools);
            self.post(wire, effort, messages, tools, stream)
                .map(|r| (r, wire))
                .map_err(|f| f.describe(None, false))
        }

        /// Wechselt auf die Responses API und sagt es einmal auf stderr —
        /// parallele Läufe, die denselben 400 sahen, wechseln still mit.
        fn switch_to_responses(&self) {
            // Im Vollbild-TUI zerschösse eine stderr-Zeile die Anzeige; dort
            // bleibt der Wechsel still (die Statuszeile ist ein fester Text).
            #[cfg(feature = "tui")]
            let quiet = crate::tui::TERMINAL_ACTIVE.load(Ordering::Relaxed);
            #[cfg(not(feature = "tui"))]
            let quiet = false;
            if !self.switched_to_responses.swap(true, Ordering::Relaxed) && !quiet {
                eprintln!(
                    "[INFO] Der Endpunkt verlangt für Tools mit Denktiefe die Responses API — \
                     für diesen Lauf umgeschaltet. Dauerhaft: --wire-api responses \
                     (oder OPENAI_WIRE_API=responses)."
                );
            }
        }

        fn request(&self, wire: WireApi) -> ureq::Request {
            let req = self
                .agent
                .post(&self.endpoint_for(wire))
                .set("Content-Type", "application/json");
            if self.azure {
                req.set("api-key", &self.api_key)
            } else if self.api_key.is_empty() {
                req // lokaler Server ohne Key -> kein Authorization-Header
            } else {
                req.set("Authorization", &format!("Bearer {}", self.api_key))
            }
        }
    }

    /// Ein gescheiterter HTTP-Versuch, einmal ausgelesen: Status, `Retry-After`
    /// und Body für Entscheidung UND Meldung.
    enum Failure {
        Status {
            code: u16,
            retry_after: Option<String>,
            body: String,
        },
        /// Geboxt: `ureq::Error` ist groß, der Fehlerweg selten.
        Other(Box<ureq::Error>),
    }

    impl From<ureq::Error> for Failure {
        fn from(e: ureq::Error) -> Self {
            match e {
                ureq::Error::Status(code, resp) => {
                    let retry_after = resp.header("Retry-After").map(String::from);
                    // The body of a redirect says nothing; its target does.
                    let body = if (300..400).contains(&code) {
                        resp.header("Location")
                            .map(crate::config::url_for_display)
                            .unwrap_or_default()
                    } else {
                        resp.into_string().unwrap_or_default()
                    };
                    Failure::Status {
                        code,
                        retry_after,
                        body,
                    }
                }
                other => Failure::Other(Box::new(other)),
            }
        }
    }

    /// Ein Fehler ohne HTTP-Status (Verbindung, DNS, Timeout): Art, Meldung
    /// und die URL ohne Zugangsdaten und Query-String.
    fn describe_transport(e: ureq::Error) -> String {
        match e {
            ureq::Error::Transport(t) => format!(
                "Netzwerkfehler ({}){}{}",
                t.kind(),
                t.message().map(|m| format!(": {m}")).unwrap_or_default(),
                t.url()
                    .map(|u| format!(" — {}", crate::config::url_for_display(u.as_str())))
                    .unwrap_or_default()
            ),
            // Ein Status-Fehler wird in `Failure::from` schon ausgelesen.
            ureq::Error::Status(code, _) => format!("HTTP {code}"),
        }
    }

    impl Failure {
        /// Der 400 von Chat Completions, der auf `/v1/responses` verweist.
        fn wants_responses(&self) -> bool {
            matches!(self, Failure::Status { code: 400, body, .. } if body.contains("/v1/responses"))
        }

        /// Der 400 „Function tools with reasoning_effort are not supported …".
        fn names_effort_400(&self) -> bool {
            matches!(self, Failure::Status { code: 400, body, .. } if names_effort(body))
        }

        /// `effort_source`: woher eine ausdrückliche Denktiefe kam (für die
        /// Herkunftszeile). `hint_responses`: beim 400 „… use /v1/responses …"
        /// auf `--wire-api responses` hinweisen (nur, solange Chat läuft).
        fn describe(self, effort_source: Option<&str>, hint_responses: bool) -> String {
            // Vor dem Kürzen prüfen: der Ausweg steht am Ende der Meldung.
            let wants_responses_api = hint_responses && self.wants_responses();
            let (code, retry_after, body) = match self {
                Failure::Status {
                    code,
                    retry_after,
                    body,
                } => (code, retry_after, body),
                // Nicht `{other}`: ureq hängt die volle URL an, samt
                // Zugangsdaten und Query-String der Basis-URL.
                Failure::Other(other) => return describe_transport(*other),
            };
            let attribution =
                effort_source.filter(|_| matches!(code, 400 | 422) && names_effort(&body));
            let retry_after = retry_after
                .map(|s| format!(", Retry-After: {s}s"))
                .unwrap_or_default();
            let body: String = body.chars().take(300).collect();
            let hint = match code {
                300..=399 => {
                    " (redirect not followed, to keep the API key at the configured \
                     address; check the base URL)"
                }
                429 => " (Rate-Limit)",
                500..=599 => " (Server-Fehler, transient)",
                _ => "",
            };
            let mut message = format!("HTTP {code}{hint}{retry_after}: {body}");
            // Vor der Herkunftszeile: der stille Modus (`-p`) zeigt nur die letzte.
            if wants_responses_api {
                message.push_str(
                    "\nTipp: Der Endpunkt verlangt dafür die Responses API — \
                     --wire-api responses (oder OPENAI_WIRE_API=responses).",
                );
            }
            if let Some(source) = attribution {
                message.push_str(&format!("\nExplizite Denktiefe aus {source} abgelehnt."));
            }
            message
        }
    }

    /// Erkennt an einer Fehlermeldung den 400er „Function tools with
    /// reasoning_effort are not supported …" (nur noch für Tests; `send`
    /// entscheidet am vollen Body, siehe [`Failure::names_effort_400`]).
    #[cfg(test)]
    fn needs_no_reasoning(error: &str) -> bool {
        error.starts_with("HTTP 400") && names_effort(error)
    }

    /// Nennt eine Fehlermeldung die Denktiefe? Chat Completions schreibt
    /// `reasoning_effort`, die Responses API `reasoning.effort`.
    fn names_effort(text: &str) -> bool {
        text.contains("reasoning_effort") || text.contains("reasoning.effort")
    }

    /// Ein SSE-`data:`-Payload -> [`Chunk`]. `None` für alles, was kein
    /// verwertbares Delta ist (Keep-Alives, unbekannte Ereignisse).
    #[cfg(test)]
    fn parse_delta(payload: &str) -> Option<Chunk> {
        let v: Value = serde_json::from_str(payload).ok()?;
        Some(delta_chunk(&v, &mut ToolSlots::default()))
    }

    /// Meldet ein SSE-Payload einen Fehler statt eines Deltas? Dann ist der
    /// Stream gescheitert, auch wenn die Verbindung sauber endet.
    ///
    /// Zwei Fälle, die vorher als leeres Delta durchgingen — der Lauf endete
    /// mit einer leeren oder halben Antwort und Exit 0:
    /// - `{"error": …}` mitten im Stream (Überlast, Abbruch auf Serverseite).
    ///   Bewusst OHNE `HTTP <code>`-Präfix: der Loop behandelt es wie einen
    ///   Abriss und versucht es erneut, genau wie beim Anthropic-`error`-Ereignis.
    /// - `finish_reason: "content_filter"`. Der Marker `content_filter` im Text
    ///   ist der Vertrag mit `agent.rs`: wie eine Ablehnung (`refusal`) wird das
    ///   nicht wiederholt — der Filter schlüge wieder zu.
    fn stream_error(v: &Value) -> Option<String> {
        let e = &v["error"];
        if !e.is_null() {
            return Some(error_in_stream(e));
        }
        (v["choices"][0]["finish_reason"] == "content_filter")
            .then(|| CONTENT_FILTER_ERROR.to_string())
    }

    /// Keep a code the agent acts on even if the outer type is generic: an
    /// overload or a request that is too big. The error prefix is part of the
    /// stream retry contract.
    pub(super) fn error_in_stream(e: &Value) -> String {
        let code = e["code"].as_str();
        let kind = code
            .filter(|c| overload_kind(c) || *c == "context_length_exceeded")
            .or(e["type"].as_str())
            .or(code);
        format!(
            "Fehler im Stream ({}): {}",
            kind.unwrap_or("?"),
            e["message"].as_str().unwrap_or("")
        )
    }

    /// Der Inhaltsfilter hat die Antwort abgeschnitten. Der Marker
    /// `content_filter` ist Vertrag mit `agent.rs` (keine Wiederholung).
    pub(super) const CONTENT_FILTER_ERROR: &str =
        "Der Inhaltsfilter des Anbieters hat die Antwort abgeschnitten (content_filter) — \
         sie ist unvollständig. Auftrag umformulieren oder anderes Modell wählen.";

    /// Ein Endfehler; trägt das Ereignis Verbrauch, kommt der als Chunk zuerst —
    /// so zählt `--usage-file` auch einen am Ende abgelehnten Aufruf.
    pub(super) fn error_after(usage: Option<Usage>, error: String) -> SseStep {
        SseStep::End {
            chunk: usage.map(|usage| Chunk {
                usage: Some(usage),
                ..Chunk::default()
            }),
            error: Some(error),
        }
    }

    /// Die SSE-Zeilen eines Chat-Completions-Streams -> Chunks.
    ///
    /// Zeilen der Form `data: {json}` (das Leerzeichen ist laut SSE optional,
    /// manche kompatiblen Server lassen es weg); `data: [DONE]` beendet den
    /// Strom. Lesen, Ende und Fehler regelt [`sse_event_stream`].
    fn sse_chunks(
        lines: impl Iterator<Item = std::io::Result<String>> + Send + 'static,
    ) -> ChunkStream {
        let mut slots = ToolSlots::default();
        sse_event_stream(
            lines,
            Some("[DONE]"),
            "[DONE]",
            move |v: Value| match stream_error(&v) {
                Some(e) => error_after(parse_usage(&v["usage"]), e),
                None => SseStep::Chunk(delta_chunk(&v, &mut slots)),
            },
        )
    }

    /// Tells the tool calls of an answer apart if the server leaves out `index`.
    #[derive(Default)]
    struct ToolSlots {
        /// Index and ID of each call, in the order of their arrival.
        calls: Vec<(usize, String)>,
        /// The indices of the last delta that named a call.
        named: Vec<usize>,
    }

    impl ToolSlots {
        /// The index of each entry of `calls`, all from one delta.
        fn indices(&mut self, calls: &[Value]) -> Vec<usize> {
            let mut out: Vec<usize> = Vec::new();
            let mut named = false;
            for (position, call) in calls.iter().enumerate() {
                let id = call["id"].as_str().unwrap_or("");
                named |= !id.is_empty();
                let index = match call["index"].as_u64() {
                    Some(index) => Some(index as usize),
                    // A repeated ID in ONE delta means another call.
                    None if !id.is_empty() => self
                        .calls
                        .iter()
                        .find(|(index, known)| known == id && !out.contains(index))
                        .map(|(index, _)| *index),
                    // More of the arguments: of the last call if it is alone.
                    None if calls.len() == 1 => self.named.last().copied(),
                    None => self.named.get(position).copied(),
                };
                let index = index.unwrap_or_else(|| {
                    named = true;
                    let used = self.calls.iter().map(|(index, _)| index + 1);
                    used.max().unwrap_or(0)
                });
                if !self.calls.iter().any(|(known, _)| *known == index) {
                    self.calls.push((index, id.to_string()));
                }
                out.push(index);
            }
            if named {
                self.named.clone_from(&out);
            }
            out
        }
    }

    fn delta_chunk(v: &Value, slots: &mut ToolSlots) -> Chunk {
        let delta = &v["choices"][0]["delta"];
        let tool_calls = delta["tool_calls"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .zip(slots.indices(arr))
                    .map(|(tc, index)| ToolCallDelta {
                        index,
                        id: tc["id"].as_str().map(String::from),
                        name: tc["function"]["name"].as_str().map(String::from),
                        arguments: tc["function"]["arguments"].as_str().map(String::from),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Chunk {
            delta: Delta {
                content: delta["content"].as_str().map(String::from),
                tool_calls,
                thinking: chat_reasoning(delta),
            },
            usage: parse_usage(&v["usage"]),
            truncated: v["choices"][0]["finish_reason"] == "length",
        }
    }

    /// Compatible servers use either spelling and may send both fields.
    fn chat_reasoning(delta: &Value) -> Option<String> {
        ["reasoning_content", "reasoning"]
            .iter()
            .find_map(|key| delta[*key].as_str().filter(|s| !s.is_empty()))
            .map(String::from)
    }

    /// Das `usage`-Objekt eines OpenAI-Chunks (kommt mit `include_usage` im
    /// letzten Chunk, dessen `choices` leer ist). `None`, wenn es fehlt.
    fn parse_usage(u: &Value) -> Option<Usage> {
        let input = u["prompt_tokens"].as_u64()?;
        Some(Usage {
            input_tokens: input,
            output_tokens: u["completion_tokens"].as_u64().unwrap_or(0),
            cached_input_tokens: u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0),
        })
    }

    /// Macht aus einem `ureq`-Fehler eine aussagekräftige Meldung: HTTP-Status
    /// (inkl. `Retry-After` bei 429) und Anfang des Response-Bodys statt nur
    /// "status code 429". Der Agent-Loop retryt darauf mit Backoff.
    pub(super) fn describe_error(e: ureq::Error) -> String {
        describe_error_with_effort_source(e, None, false)
    }

    /// Wie [`Failure::describe`], direkt aus einem `ureq`-Fehler.
    fn describe_error_with_effort_source(
        e: ureq::Error,
        effort_source: Option<&str>,
        hint_responses: bool,
    ) -> String {
        Failure::from(e).describe(effort_source, hint_responses)
    }

    impl Llm for OpenAiLlm {
        fn trace_label(&self) -> Option<String> {
            Some(self.label())
        }

        fn stream_fallbacks(&self) -> Vec<(String, Arc<dyn Llm>)> {
            self.fallbacks.clone()
        }

        fn label_override(&self) -> Option<String> {
            (self.wire == WireApi::Auto && self.wire() == WireApi::Responses).then(|| self.label())
        }

        /// Keep legacy cache keys for default requests. Explicit options
        /// can change the answer even if the label and prompt stay identical.
        fn cache_identity(&self) -> Option<String> {
            if let Some((effort, _)) = &self.reasoning_effort {
                let key = json!([self.base, self.query, self.request_options, effort]);
                return Some(key.to_string());
            }
            if self.request_options != RequestOptions::default() {
                return Some(json!([self.base, self.query, self.request_options]).to_string());
            }
            let full = format!("{}{}", self.base, self.query);
            // The label of Azure names only the deployment, not the resource.
            (self.azure || crate::config::url_for_display(&full) != full).then_some(full)
        }

        fn rate_limit_key(&self) -> Option<String> {
            let url = format!("{}{}", self.base, self.query);
            Some(crate::config::rate_limit_key(&url, &self.model))
        }

        fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String> {
            self.complete_with_usage(messages, tools).0
        }

        fn complete_with_usage(&self, messages: &[Value], tools: Option<&[Value]>) -> MeteredReply {
            let sent = crate::agent::retry_request_to(
                self.rate_limit_key(),
                crate::agent::DEFAULT_RETRY_BACKOFF_MS,
                || self.send(messages, tools, false),
            );
            let (resp, wire) = match sent {
                Ok(sent) => sent,
                Err(e) => return (Err(e), None),
            };
            let v: Value = match resp.into_json() {
                Ok(v) => v,
                Err(e) => return (Err(e.to_string()), None),
            };
            if wire == WireApi::Responses {
                let usage = responses::parse_usage(&v["usage"]);
                // As in the stream: what is incomplete and not filtered is cut off.
                let reply = match responses::message(&v) {
                    Ok(_) if v["status"] == "incomplete" => Err(CUT_OFF_ERROR.to_string()),
                    reply => reply,
                };
                return (reply, usage);
            }
            let usage = parse_usage(&v["usage"]);
            // Same contract as the stream: an `error` object in a 200 body or
            // `finish_reason: "content_filter"` is a failure, not an empty answer
            // (a dropped compaction summary would otherwise look like success).
            if let Some(e) = stream_error(&v) {
                return (Err(e), usage);
            }
            if v["choices"][0]["finish_reason"] == "length" {
                return (Err(CUT_OFF_ERROR.to_string()), usage);
            }
            let msg = &v["choices"][0]["message"];
            let reply = Message {
                content: msg["content"].as_str().map(String::from),
                tool_calls: msg["tool_calls"].as_array().cloned().unwrap_or_default(),
            };
            (Ok(reply), usage)
        }

        fn stream(
            &self,
            messages: &[Value],
            tools: Option<&[Value]>,
        ) -> Result<ChunkStream, String> {
            let (resp, wire) = self.send(messages, tools, true)?;
            let lines = BufReader::new(resp.into_reader()).lines();
            if wire == WireApi::Responses {
                return Ok(responses::sse_chunks(lines));
            }
            Ok(sse_chunks(lines))
        }
    }

    /// Baut einen Azure-OpenAI-LLM aus Umgebungsvariablen (wie `azure_from_env`).
    /// `OPENAI_WIRE_API=responses` (auch über `--wire-api`) ist hier ein Fehler:
    /// der Azure-Pfad spricht nur Chat Completions.
    pub fn azure_from_env() -> Result<OpenAiLlm, String> {
        azure_for_deployment(None)
    }

    /// An empty variable counts as not set: an unfilled `.env` line is no key.
    fn non_empty_env(name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.trim().is_empty())
    }

    fn azure_for_deployment(deployment: Option<&str>) -> Result<OpenAiLlm, String> {
        let get = |k: &str| non_empty_env(k).ok_or_else(|| format!("{k} is not set"));
        let llm = OpenAiLlm::azure(
            &get("AZURE_OPENAI_ENDPOINT")?,
            &get("AZURE_OPENAI_API_KEY")?,
            &deployment.map_or_else(|| get("AZURE_OPENAI_DEPLOYMENT"), |d| Ok(d.to_owned()))?,
            &std::env::var("AZURE_OPENAI_API_VERSION").unwrap_or_else(|_| "2024-10-21".to_string()),
        );
        llm.with_wire_api(WireApi::from_env()?)?.with_env_settings()
    }

    /// Baut einen Standard-OpenAI-LLM (`OPENAI_API_KEY`, optional `OPENAI_MODEL`).
    ///
    /// Mit `OPENAI_BASE_URL` zeigt derselbe Pfad auf einen **lokalen
    /// OpenAI-kompatiblen Server** (Ollama, LM Studio, vLLM, llama.cpp, …),
    /// z. B. `http://localhost:11434/v1`. Der API-Key ist dann optional.
    ///
    /// `OPENAI_WIRE_API=responses` schaltet auf die Responses API um
    /// (`--wire-api` setzt dieselbe Variable); leer oder `chat` = Chat
    /// Completions wie bisher, alles andere ist ein Fehler.
    pub fn openai_from_env() -> Result<OpenAiLlm, String> {
        let wire = WireApi::from_env()?;
        let model = std::env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".to_string());
        let llm = match std::env::var("OPENAI_BASE_URL") {
            Ok(base) if !base.trim().is_empty() => {
                let key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
                OpenAiLlm::compatible(base.trim(), &key, &model)
            }
            _ => {
                let key = non_empty_env("OPENAI_API_KEY")
                    .ok_or_else(|| "OPENAI_API_KEY is not set".to_string())?;
                OpenAiLlm::openai(&key, &model)
            }
        };
        llm.with_wire_api(wire)?.with_env_settings()
    }

    /// Anbieter `openai/responses`: der OpenAI-Pfad wie [`openai_from_env`],
    /// aber fest auf der Responses API. Ein ausdrückliches `chat` aus
    /// `OPENAI_WIRE_API`/`--wire-api` widerspricht dem und ist ein Fehler.
    pub fn openai_responses_from_env() -> Result<OpenAiLlm, String> {
        WireApi::from_env()?.check_responses_provider()?;
        openai_from_env()?.with_wire_api(WireApi::Responses)
    }

    const RESPONSES_NOT_CHAT: &str = "Anbieter openai/responses spricht die Responses API — \
        --wire-api chat bzw. OPENAI_WIRE_API=chat passt nicht dazu. Entweder den Wert \
        weglassen oder Anbieter openai wählen (--provider openai bzw. \"provider\": \"openai\" \
        im models-Eintrag)";

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn optional_request_values_are_validated_without_mutating_the_environment() {
            let blank = RequestOptions::parse(" ", "", " ").unwrap();
            assert_eq!(blank, RequestOptions::default());
            for limit in ["0", "-1", "1.5", "18446744073709551616"] {
                assert!(RequestOptions::parse(limit, "", "").is_err());
            }
            for temp in ["-0.1", "2.01", "NaN", "inf", "warm"] {
                assert!(RequestOptions::parse("", temp, "").is_err());
            }
            assert!(RequestOptions::parse("", "", "maybe").is_err());
            for temp in ["0", "2"] {
                let opts = RequestOptions::parse(" 42 ", temp, " TRUE ").unwrap();
                assert_eq!(opts.max_output_tokens, Some(42));
                assert_eq!(opts.parallel_tool_calls, Some(true));
            }
        }

        #[test]
        fn request_options_follow_the_effective_wire_for_every_call() {
            let tools = [json!({"type": "function", "function": {"name": "t"}})];
            let mut llm = OpenAiLlm::openai("k", "m");
            let default = llm.body(&[], Some(&tools), true);
            assert!(default.get("max_completion_tokens").is_none());
            assert!(default.get("temperature").is_none());
            assert!(default.get("parallel_tool_calls").is_none());
            assert!(llm.cache_identity().is_none());

            llm.request_options = RequestOptions::parse("512", "0.25", "false").unwrap();
            assert!(llm.cache_identity().is_some());
            for wire in [WireApi::Chat, WireApi::Responses] {
                for stream in [false, true] {
                    let body = llm.body_for(wire, None, &[], Some(&tools), stream);
                    assert_eq!(body["temperature"], 0.25);
                    assert_eq!(body["parallel_tool_calls"], false);
                    assert!(body.get("max_tokens").is_none());
                    if wire == WireApi::Chat {
                        assert_eq!(body["max_completion_tokens"], 512);
                        assert!(body.get("max_output_tokens").is_none());
                    } else {
                        assert_eq!(body["max_output_tokens"], 512);
                        assert!(body.get("max_completion_tokens").is_none());
                    }
                    let bare = llm.body_for(wire, None, &[], None, stream);
                    assert!(bare.get("parallel_tool_calls").is_none());
                }
            }
        }

        /// `compatible()` hängt genau `/chat/completions` an die Base-URL an
        /// (Schrägstrich am Ende wird toleriert) und merkt sich Modell + Key.
        #[test]
        fn compatible_builds_local_url() {
            let llm = OpenAiLlm::compatible("http://localhost:11434/v1/", "", "llama3.1");
            assert_eq!(llm.endpoint(), "http://localhost:11434/v1/chat/completions");
            assert_eq!(llm.model, "llama3.1");
            assert!(llm.api_key.is_empty() && !llm.azure);
        }

        #[test]
        fn image_data_urls_reach_chat_and_responses() {
            use crate::{Agent, EventData, PromptImages, ToolRegistry};
            use std::sync::Arc;

            let url = "data:image/jpeg;base64,/9j/";
            for wire in [WireApi::Chat, WireApi::Responses] {
                let (root, server) = serve(vec![(
                    400,
                    "application/json",
                    json!({"error":url}).to_string(),
                )]);
                let llm = OpenAiLlm::compatible(&root, "", "m")
                    .with_wire_api(wire)
                    .unwrap();
                let mut agent = Agent::new(Arc::new(llm), ToolRegistry::new());
                let mut images = PromptImages::default();
                images
                    .add_inline(&json!({"mimeType":"image/jpeg","data":"/9j/"}), 4)
                    .unwrap();
                let mut failure = None;
                agent.with_prompt_images(images, |a| {
                    a.run_with_events("look", None, |ev| {
                        if let EventData::Error { error, .. } = ev.data {
                            failure = Some(error);
                        }
                    })
                });
                let error = failure.unwrap();
                assert!(error.starts_with("HTTP 400"), "{error}");
                assert!(!error.contains("/9j/") && !error.contains("data:image"));
                let (_, body) = server.join().unwrap().pop().unwrap();
                if wire == WireApi::Chat {
                    let user = body["messages"].as_array().unwrap().last().unwrap();
                    assert_eq!(
                        user["content"],
                        json!([
                            {"type":"text","text":"look"},
                            {"type":"image_url","image_url":{"url":url}}
                        ])
                    );
                } else {
                    let user = body["input"].as_array().unwrap().last().unwrap();
                    assert_eq!(
                        user["content"],
                        json!([
                            {"type":"input_text","text":"look"},
                            {"type":"input_image","image_url":url}
                        ])
                    );
                }
            }
        }

        /// Responses-Leitung für `compatible`/`openai` ohne Fehler.
        fn responses(llm: OpenAiLlm) -> OpenAiLlm {
            llm.with_wire_api(WireApi::Responses).unwrap()
        }

        /// Die Responses API hängt `/responses` an dieselbe API-Wurzel; Azure
        /// lehnt sie ab statt still Chat zu sprechen.
        #[test]
        fn responses_api_url_and_body() {
            let llm = responses(OpenAiLlm::compatible(
                "https://x.example/openai/v1/",
                "k",
                "m",
            ));
            assert_eq!(llm.endpoint(), "https://x.example/openai/v1/responses");
            assert_eq!(llm.wire, WireApi::Responses);
            let llm = responses(OpenAiLlm::openai("k", "m"));
            assert_eq!(llm.endpoint(), "https://api.openai.com/v1/responses");
            let azure = || OpenAiLlm::azure("https://a.example", "k", "d", "2024-10-21");
            let err = azure().with_wire_api(WireApi::Responses).err().unwrap();
            assert!(err.contains("Azure-Pfad"), "{err}");
            let llm = azure().with_wire_api(WireApi::Chat).unwrap();
            assert!(llm
                .endpoint()
                .contains("/openai/deployments/d/chat/completions"));

            // Denktiefe und `none` nach dem Tools-400 gehen als `reasoning.effort`.
            let mut llm = responses(OpenAiLlm::openai("k", "m"));
            let tools = [json!({"type": "function", "function": {"name": "t"}})];
            assert!(llm.body(&[], Some(&tools), true).get("reasoning").is_none());
            llm.no_reasoning.store(true, Ordering::Relaxed);
            assert_eq!(
                llm.body(&[], Some(&tools), true)["reasoning"]["effort"],
                "none"
            );
            llm.set_reasoning_effort(Some("high"), "--reasoning-effort");
            let b = llm.body(&[], Some(&tools), true);
            assert_eq!(b["reasoning"]["effort"], "high");
            assert_eq!(b["store"], false);
            assert!(b.get("reasoning_effort").is_none() && b.get("stream_options").is_none());
        }

        /// Der Tools-400 von Chat Completions nennt den Ausweg; die Herkunft
        /// der Denktiefe bleibt die letzte Zeile (der stille Modus liest nur sie).
        #[test]
        fn tools_400_suggests_responses_api() {
            let body = r#"{"error":{"message":"Function tools with reasoning_effort are not supported for m in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'."}}"#;
            let resp = ureq::Response::new(400, "Bad Request", body).unwrap();
            let msg = describe_error_with_effort_source(
                ureq::Error::Status(400, resp),
                Some("--reasoning-effort"),
                true,
            );
            let lines: Vec<&str> = msg.lines().collect();
            assert!(lines[1].contains("--wire-api responses"), "{msg}");
            assert_eq!(
                *lines.last().unwrap(),
                "Explizite Denktiefe aus --reasoning-effort abgelehnt."
            );
            let resp = ureq::Response::new(400, "Bad Request", "x").unwrap();
            assert!(!describe_error(ureq::Error::Status(400, resp)).contains("--wire-api"));
            // Spricht der Request schon die Responses API, kein Hinweis darauf.
            let resp = ureq::Response::new(400, "Bad Request", body).unwrap();
            let msg = describe_error_with_effort_source(
                ureq::Error::Status(400, resp),
                Some("--reasoning-effort"),
                false,
            );
            assert!(!msg.contains("--wire-api"), "{msg}");
        }

        #[test]
        fn wire_api_parses_and_rejects_typos() {
            assert_eq!(WireApi::parse(""), Ok(WireApi::Chat));
            assert_eq!(WireApi::parse(" Chat "), Ok(WireApi::Chat));
            assert_eq!(WireApi::parse("RESPONSES"), Ok(WireApi::Responses));
            assert_eq!(
                WireApi::parse("response"),
                Err("OPENAI_WIRE_API: unbekannter Wert »response« (chat | responses)".into())
            );
        }

        /// Die URL ist immer API-Wurzel + Pfad des gewählten Formats.
        #[test]
        fn wire_api_switches_both_ways() {
            let llm = responses(OpenAiLlm::compatible("https://x.example/v1", "k", "m"))
                .with_wire_api(WireApi::Chat)
                .unwrap();
            assert_eq!(llm.endpoint(), "https://x.example/v1/chat/completions");
            assert_eq!(llm.wire, WireApi::Chat);
            let llm = responses(responses(llm));
            assert_eq!(llm.endpoint(), "https://x.example/v1/responses");
        }

        /// Die Responses API nennt die Denktiefe `reasoning.effort`: auch dann
        /// greift der `none`-Rückfall und die Herkunftszeile.
        #[test]
        fn reasoning_dot_effort_is_recognized() {
            let body = r#"{"error":{"message":"Unsupported value for reasoning.effort with function tools.","param":"reasoning.effort"}}"#;
            assert!(needs_no_reasoning(&format!("HTTP 400: {body}")));
            let resp = ureq::Response::new(400, "Bad Request", body).unwrap();
            let msg = describe_error_with_effort_source(
                ureq::Error::Status(400, resp),
                Some("OPENAI_REASONING_EFFORT"),
                false,
            );
            assert!(
                msg.ends_with("Explizite Denktiefe aus OPENAI_REASONING_EFFORT abgelehnt."),
                "{msg}"
            );
            assert!(!needs_no_reasoning("HTTP 400: reasoning summary invalid"));
        }

        /// Das Label nennt Leitungsformat und eigene API-Wurzel; der
        /// Modellname bleibt zwischen erstem `:` und ` @ `.
        #[test]
        fn label_names_wire_api_and_endpoint() {
            assert_eq!(OpenAiLlm::openai("k", "m").label(), "openai:m");
            assert_eq!(
                responses(OpenAiLlm::openai("k", "m")).label(),
                "openai/responses:m"
            );
            assert_eq!(
                OpenAiLlm::compatible("http://localhost:11434/v1/", "", "llama3.1").label(),
                "openai:llama3.1 @ http://localhost:11434/v1"
            );
            assert_eq!(
                responses(OpenAiLlm::compatible("https://x.example/v1", "k", "m")).label(),
                "openai/responses:m @ https://x.example/v1"
            );
            assert_eq!(
                OpenAiLlm::azure("https://a.example", "k", "dep", "2024-10-21").label(),
                "azure:dep"
            );
        }

        /// Ein Query-String der API-Wurzel steht hinter dem Pfad, ein `/` davor
        /// fällt weg — bei beiden Leitungsformaten.
        #[test]
        fn base_url_with_query_keeps_it_behind_the_path() {
            for base in ["http://h/v1?x=1&y=2", "http://h/v1/?x=1&y=2"] {
                let llm = OpenAiLlm::compatible(base, "", "m");
                assert_eq!(llm.endpoint(), "http://h/v1/chat/completions?x=1&y=2");
                assert_eq!(responses(llm).endpoint(), "http://h/v1/responses?x=1&y=2");
            }
            let llm = OpenAiLlm::compatible("http://h/v1/", "", "m");
            assert_eq!(llm.endpoint(), "http://h/v1/chat/completions");
            assert_eq!(responses(llm).endpoint(), "http://h/v1/responses");
        }

        /// Ein Fragment fällt weg, allein wie hinter dem Query-String.
        #[test]
        fn base_url_fragment_is_dropped() {
            let llm = OpenAiLlm::compatible("http://h/v1#f", "", "m");
            assert_eq!(llm.endpoint(), "http://h/v1/chat/completions");
            assert_eq!(responses(llm).endpoint(), "http://h/v1/responses");
            let llm = OpenAiLlm::compatible("http://h/v1?x=1#f", "", "m");
            assert_eq!(llm.endpoint(), "http://h/v1/chat/completions?x=1");
            assert_eq!(responses(llm).endpoint(), "http://h/v1/responses?x=1");
        }

        /// Ein Netzwerkfehler nennt die URL ohne Zugangsdaten und Query-String.
        #[test]
        fn transport_error_hides_userinfo_and_query() {
            // Port 1 auf localhost: Verbindung abgelehnt, ohne Netz.
            let llm = OpenAiLlm::compatible("http://u:geheim@127.0.0.1:1/v1?token=t", "", "m");
            let err = llm.complete(&ask(), None).unwrap_err();
            assert!(err.starts_with("Netzwerkfehler"), "{err}");
            assert!(!err.contains("geheim") && !err.contains("token"), "{err}");
        }

        /// Another effort gives another answer (issue #585). Without one the
        /// identity stays as it was, and with it the old cache entries.
        #[test]
        fn cache_identity_covers_the_explicit_effort() {
            let id = |effort: Option<&str>| {
                OpenAiLlm::openai("k", "m")
                    .with_cli_reasoning_effort(effort)
                    .cache_identity()
            };
            assert_eq!(id(None), None);
            assert!(id(Some("low")).is_some());
            assert_ne!(id(Some("low")), id(Some("high")));
        }

        /// Compatible servers may leave out `index` (issue #592).
        #[test]
        fn tool_calls_without_an_index_stay_apart() {
            let indices = |chunks: &[Value]| -> Vec<usize> {
                let mut slots = ToolSlots::default();
                let calls = chunks.iter().flat_map(|calls| {
                    let v = json!({"choices": [{"delta": {"tool_calls": calls}}]});
                    delta_chunk(&v, &mut slots).delta.tool_calls
                });
                calls.map(|c| c.index).collect()
            };
            let call = |id: &str| json!({"id": id, "function": {"name": "f", "arguments": "{}"}});
            let more = || json!({"function": {"arguments": "x"}});

            assert_eq!(indices(&[json!([call("a"), call("b")])]), [0, 1]);
            assert_eq!(indices(&[json!([more(), more()])]), [0, 1]);
            // Spread over chunks, with the ID once, repeated or empty.
            let chunks = [
                json!([call("a")]),
                json!([more()]),
                json!([call("b")]),
                json!([call("")]),
                json!([call("a")]),
            ];
            assert_eq!(indices(&chunks), [0, 0, 1, 1, 0]);
            // An index of the server is never replaced.
            assert_eq!(indices(&[json!([{"index": 4, "id": "a"}])]), [4]);
            assert_eq!(
                indices(&[json!([{"index": 0, "id": "a"}, call("b")])]),
                [0, 1]
            );
            // Several at once continue the calls named last, not the first ones.
            let later = [
                json!([call("a")]),
                json!([call("b"), call("c")]),
                json!([more(), more()]),
                json!([more()]),
                json!([more(), more()]),
            ];
            assert_eq!(indices(&later), [0, 1, 2, 1, 2, 2, 1, 2]);
            // Two calls with the same ID; the agent gives the second another one.
            let twins = json!([call("a"), call("a")]);
            assert_eq!(indices(&[twins.clone(), twins]), [0, 1, 0, 1]);
        }

        /// Two resources can use the same deployment name (issue #586).
        #[test]
        fn cache_identity_names_the_azure_resource() {
            let id = |endpoint: &str| {
                let llm = OpenAiLlm::azure(endpoint, "k", "d", "2024-10-21");
                assert_eq!(llm.label(), "azure:d");
                llm.cache_identity().unwrap()
            };
            assert_ne!(id("https://test.example"), id("https://prod.example"));
        }

        /// Das Label zeigt weder Zugangsdaten noch Query-String.
        #[test]
        fn label_hides_userinfo_and_query() {
            let llm = OpenAiLlm::compatible("https://user:secret@h.example/v1?token=t", "", "m");
            assert_eq!(llm.label(), "openai:m @ https://h.example/v1");
            assert_eq!(
                llm.cache_identity().as_deref(),
                Some("https://user:secret@h.example/v1?token=t")
            );
            let llm = OpenAiLlm::compatible("http://h/v1?", "", "m");
            assert_eq!(llm.endpoint(), "http://h/v1/chat/completions");
            assert!(llm.cache_identity().is_none());
            assert!(OpenAiLlm::compatible("http://h/v1", "", "m")
                .cache_identity()
                .is_none());
        }

        use crate::llm::test_server::{serve, serve_once};

        fn ask() -> [Value; 1] {
            [json!({"role": "user", "content": "Hallo"})]
        }

        /// `complete` schickt je Leitungsformat an den richtigen Pfad und
        /// liest die passende Antwortform.
        #[test]
        fn complete_picks_path_and_reply_shape() {
            let reply = json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": "R"}]}]});
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = responses(OpenAiLlm::compatible(&root, "", "m"));
            assert_eq!(
                llm.complete(&ask(), None).unwrap().content.as_deref(),
                Some("R")
            );
            let (path, body) = server.join().unwrap();
            assert_eq!(path, "/v1/responses");
            assert_eq!(body["store"], false);
            assert_eq!(body["input"][0]["role"], "user");

            let reply = json!({"choices": [{"message": {"content": "C"}}]});
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = OpenAiLlm::compatible(&root, "", "m");
            assert_eq!(
                llm.complete(&ask(), None).unwrap().content.as_deref(),
                Some("C")
            );
            let (path, body) = server.join().unwrap();
            assert_eq!(path, "/v1/chat/completions");
            assert_eq!(body["messages"][0]["content"], "Hallo");
        }

        /// `complete_with_usage` reads the usage of both reply shapes, in the
        /// same fields the stream reads.
        #[test]
        fn complete_with_usage_reads_usage_of_both_wires() {
            let reply = json!({
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "R"}]}],
                "usage": {"input_tokens": 30, "output_tokens": 4, "input_tokens_details": {"cached_tokens": 20}},
            });
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = responses(OpenAiLlm::compatible(&root, "", "m"));
            let (msg, usage) = llm.complete_with_usage(&ask(), None);
            let msg = msg.unwrap();
            server.join().unwrap();
            assert_eq!(msg.content.as_deref(), Some("R"));
            assert_eq!(
                usage,
                Some(Usage {
                    input_tokens: 30,
                    output_tokens: 4,
                    cached_input_tokens: 20,
                })
            );

            let reply = json!({
                "choices": [{"message": {"content": "C"}}],
                "usage": {"prompt_tokens": 120, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 100}},
            });
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = OpenAiLlm::compatible(&root, "", "m");
            let (msg, usage) = llm.complete_with_usage(&ask(), None);
            let msg = msg.unwrap();
            server.join().unwrap();
            assert_eq!(msg.content.as_deref(), Some("C"));
            assert_eq!(
                usage,
                Some(Usage {
                    input_tokens: 120,
                    output_tokens: 7,
                    cached_input_tokens: 100,
                })
            );

            // A server without usage: no usage, no error.
            let reply = json!({"choices": [{"message": {"content": "C"}}]});
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = OpenAiLlm::compatible(&root, "", "m");
            let (msg, usage) = llm.complete_with_usage(&ask(), None);
            assert!(msg.is_ok());
            server.join().unwrap();
            assert_eq!(usage, None);
        }

        /// `complete` retries a transient status like the stream path does.
        #[test]
        fn complete_retries_transient_status() {
            let reply = json!({"choices": [{"message": {"content": "C"}}]});
            let (root, server) = serve(vec![
                (503, "application/json", "{}".to_string()),
                (200, "application/json", reply.to_string()),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m");
            assert_eq!(
                llm.complete(&ask(), None).unwrap().content.as_deref(),
                Some("C")
            );
            assert_eq!(server.join().unwrap().len(), 2);
        }

        /// Chat Completions `complete`: an `error` payload in a 200 body is an
        /// error, as in the stream (it was an empty message before).
        #[test]
        fn complete_chat_error_payload_is_an_error() {
            let reply = json!({"error": {"type": "server_error", "message": "overloaded"}});
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = OpenAiLlm::compatible(&root, "", "m");
            let err = llm.complete(&ask(), None).unwrap_err();
            server.join().unwrap();
            assert!(
                err.contains("server_error") && err.contains("overloaded"),
                "{err}"
            );
            // No `HTTP <code>` prefix: the caller treats it as retryable, like a
            // stream break.
            assert!(!err.starts_with("HTTP "), "{err}");
        }

        /// Chat Completions `complete`: `finish_reason: "content_filter"` is an
        /// error carrying the `content_filter` marker, even with partial content.
        #[test]
        fn complete_chat_content_filter_is_an_error() {
            let reply = json!({"choices": [{
                "message": {"content": "Der Anfang"},
                "finish_reason": "content_filter",
            }]});
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = OpenAiLlm::compatible(&root, "", "m");
            let err = llm.complete(&ask(), None).unwrap_err();
            server.join().unwrap();
            assert!(err.contains("content_filter"), "{err}");
        }

        /// Half a summary must not replace the history.
        #[test]
        fn complete_fails_for_a_reply_cut_off_at_the_limit() {
            let chat = json!({
                "choices": [{"message": {"content": "The user decided to"}, "finish_reason": "length"}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 3},
            });
            let other = json!({
                "status": "incomplete",
                "incomplete_details": {"reason": "max_output_tokens"},
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "The"}]}],
                "usage": {"input_tokens": 50, "output_tokens": 3},
            });
            let mut no_reason = other.clone();
            no_reason["incomplete_details"] = Value::Null;
            for (reply, is_chat) in [(chat, true), (other, false), (no_reason, false)] {
                let (root, server) = serve_once("application/json", reply.to_string());
                let mut llm = OpenAiLlm::compatible(&root, "", "m");
                if !is_chat {
                    llm = responses(llm);
                }
                let (reply, usage) = llm.complete_with_usage(&ask(), None);
                server.join().unwrap();
                assert!(reply.unwrap_err().contains("cut off"));
                assert_eq!(usage.map(|u| u.input_tokens), Some(50));
            }
        }

        /// A filtered reply is an error, but its usage still comes back.
        #[test]
        fn complete_with_usage_keeps_usage_of_a_filtered_reply() {
            let reply = json!({
                "choices": [{"message": {"content": "Der Anfang"}, "finish_reason": "content_filter"}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 3},
            });
            let (root, server) = serve_once("application/json", reply.to_string());
            let llm = OpenAiLlm::compatible(&root, "", "m");
            let (reply, usage) = llm.complete_with_usage(&ask(), None);
            server.join().unwrap();
            assert!(reply.unwrap_err().contains("content_filter"));
            assert_eq!(
                usage,
                Some(Usage {
                    input_tokens: 50,
                    output_tokens: 3,
                    cached_input_tokens: 0,
                })
            );
        }

        fn stream_text(llm: &OpenAiLlm) -> String {
            llm.stream(&ask(), None)
                .unwrap()
                .map(|c| c.unwrap().delta.content.unwrap_or_default())
                .collect()
        }

        /// `stream` liest je Leitungsformat die passenden SSE-Ereignisse.
        #[test]
        fn stream_picks_path_and_events() {
            let sse = [
                r#"{"type":"response.output_text.delta","delta":"R"}"#,
                r#"{"type":"response.completed","response":{"usage":{"input_tokens":3,"output_tokens":1}}}"#,
            ]
            .iter()
            .map(|d| format!("event: x\ndata: {d}\n\n"))
            .collect::<String>();
            let (root, server) = serve_once("text/event-stream", sse);
            let llm = responses(OpenAiLlm::compatible(&root, "", "m"));
            assert_eq!(stream_text(&llm), "R");
            let (path, body) = server.join().unwrap();
            assert_eq!(path, "/v1/responses");
            assert_eq!(body["stream"], true);

            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"C\"}}]}\n\ndata: [DONE]\n\n";
            let (root, server) = serve_once("text/event-stream", sse.to_string());
            let llm = OpenAiLlm::compatible(&root, "", "m");
            assert_eq!(stream_text(&llm), "C");
            let (path, body) = server.join().unwrap();
            assert_eq!(path, "/v1/chat/completions");
            assert_eq!(body["stream_options"]["include_usage"], true);
        }

        /// Der letzte Chunk mit `include_usage` hat leere `choices` und trägt
        /// den Verbrauch inkl. Cache-Anteil.
        #[test]
        fn usage_chunk_wird_gelesen() {
            let c = parse_delta(
                r#"{"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":7,"total_tokens":127,"prompt_tokens_details":{"cached_tokens":100}}}"#,
            )
            .unwrap();
            assert_eq!(
                c.usage,
                Some(Usage {
                    input_tokens: 120,
                    output_tokens: 7,
                    cached_input_tokens: 100
                })
            );
            assert!(c.delta.content.is_none() && c.delta.tool_calls.is_empty());
            assert!(!c.truncated);
            // Normale Deltas tragen keinen Verbrauch.
            let d = parse_delta(r#"{"choices":[{"delta":{"content":"x"}}]}"#).unwrap();
            assert!(d.usage.is_none());
        }

        #[test]
        fn explizites_reasoning_effort_mit_und_ohne_tools() {
            let mut llm = OpenAiLlm::openai("test", "model");
            llm.set_reasoning_effort(Some("low"), "OPENAI_REASONING_EFFORT");
            let tools = [json!({"type": "function"})];
            assert_eq!(llm.body(&[], None, false)["reasoning_effort"], "low");
            assert_eq!(llm.body(&[], Some(&tools), true)["reasoning_effort"], "low");
        }

        #[test]
        fn reasoning_effort_trims_and_ignores_blank_environment_values() {
            let mut llm = OpenAiLlm::openai("test", "test");
            llm.set_reasoning_effort(Some("  low\t"), "OPENAI_REASONING_EFFORT");
            assert_eq!(llm.body(&[], None, false)["reasoning_effort"], "low");
            let llm = llm.with_cli_reasoning_effort(Some("high"));
            assert_eq!(llm.body(&[], None, false)["reasoning_effort"], "high");
            assert_eq!(llm.reasoning_effort.unwrap().1, "--reasoning-effort");

            let mut llm = OpenAiLlm::openai("test", "test");
            llm.set_reasoning_effort(Some(" \t"), "OPENAI_REASONING_EFFORT");
            assert!(llm.reasoning_effort.is_none());
            assert!(llm.body(&[], None, false).get("reasoning_effort").is_none());
        }

        /// Der 400er zu Tools + Reasoning schaltet `reasoning_effort: "none"`
        /// ein — aber nur für Requests mit Tools, und nicht bei anderen Fehlern.
        #[test]
        fn reasoning_effort_none_nach_tools_400() {
            assert!(needs_no_reasoning(
                r#"HTTP 400: { "error": { "message": "Function tools with reasoning_effort are not supported for gpt-6.1-terra in /v1/chat/completions.""#
            ));
            assert!(!needs_no_reasoning("HTTP 400: bad messages"));
            assert!(!needs_no_reasoning(
                "HTTP 429 (Rate-Limit): reasoning_effort"
            ));

            let llm = OpenAiLlm::openai("k", "m");
            let tools = [json!({"type": "function"})];
            assert!(llm.body(&[], Some(&tools), false)["reasoning_effort"].is_null());
            llm.no_reasoning.store(true, Ordering::Relaxed);
            assert_eq!(
                llm.body(&[], Some(&tools), false)["reasoning_effort"],
                "none"
            );
            assert!(llm.body(&[], None, false)["reasoning_effort"].is_null());
        }

        fn chunks_aus(sse: &[&str]) -> Vec<Result<Chunk, String>> {
            let lines: Vec<std::io::Result<String>> =
                sse.iter().map(|l| Ok(l.to_string())).collect();
            sse_chunks(lines.into_iter()).collect()
        }

        /// `data:` ohne Leerzeichen ist gültiges SSE; vorher wurde jede solche
        /// Zeile übersprungen und der Stream endete als „abgeschnitten".
        #[test]
        fn data_ohne_leerzeichen_wird_gelesen() {
            let out = chunks_aus(&[
                r#"data:{"choices":[{"delta":{"content":"Hal"}}]}"#,
                "",
                r#"data: {"choices":[{"delta":{"content":"lo"}}]}"#,
                "data:[DONE]",
            ]);
            let text: String = out
                .into_iter()
                .map(|c| c.unwrap().delta.content.unwrap())
                .collect();
            assert_eq!(text, "Hallo");
        }

        /// Ein Fehler-Payload mitten im Stream ist ein Fehler mit der Meldung
        /// des Servers — kein leeres Delta. Danach kommt nichts mehr.
        #[test]
        fn fehler_payload_im_stream_ist_ein_fehler() {
            let out = chunks_aus(&[
                r#"data: {"choices":[{"delta":{"content":"Teil"}}]}"#,
                r#"data: {"error":{"message":"The server had an error","type":"server_error"}}"#,
                r#"data: {"choices":[{"delta":{"content":"nie"}}]}"#,
            ]);
            assert_eq!(out.len(), 2);
            assert_eq!(
                out[1].as_ref().unwrap_err(),
                "Fehler im Stream (server_error): The server had an error"
            );
        }

        /// `finish_reason: "content_filter"` ist kein reguläres Ende: der schon
        /// gelieferte Text kommt an, dann der Fehler mit dem Marker, an dem der
        /// Loop erkennt, dass eine Wiederholung nichts bringt.
        #[test]
        fn content_filter_ist_kein_regulaeres_ende() {
            let out = chunks_aus(&[
                r#"data: {"choices":[{"delta":{"content":"Anfang"}}]}"#,
                r#"data: {"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#,
                "data: [DONE]",
            ]);
            assert_eq!(out.len(), 2);
            assert_eq!(
                out[0].as_ref().unwrap().delta.content.as_deref(),
                Some("Anfang")
            );
            let e = out[1].as_ref().unwrap_err();
            assert!(e.contains("Inhaltsfilter") && e.contains("content_filter"));
        }

        /// The tokens of a filtered answer count too (issue #591).
        #[test]
        fn a_filtered_answer_keeps_its_usage() {
            let out = chunks_aus(&[
                r#"data: {"choices":[{"delta":{},"finish_reason":"content_filter"}],
                   "usage":{"prompt_tokens":100,"completion_tokens":5}}"#
                    .replace('\n', "")
                    .as_str(),
            ]);
            assert_eq!(out.len(), 2);
            let usage = out[0].as_ref().unwrap().usage.unwrap();
            assert_eq!((usage.input_tokens, usage.output_tokens), (100, 5));
            assert!(out[1].is_err());
        }

        /// `finish_reason: "length"` = an der Ausgabegrenze abgeschnitten.
        #[test]
        fn finish_reason_length_meldet_abgeschnitten() {
            let c = parse_delta(r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#).unwrap();
            assert!(c.truncated);
            let d =
                parse_delta(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#).unwrap();
            assert!(!d.truncated);
        }

        const TOOLS_400: &str = r#"{"error":{"message":"Function tools with reasoning_effort are not supported for m in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'."}}"#;

        fn tools() -> [Value; 1] {
            [serde_json::json!({"type": "function", "function": {"name": "t", "parameters": {}}})]
        }

        /// Ohne ausdrückliche Wahl schaltet der Tools-400 auf die Responses API
        /// um: derselbe Aufruf noch einmal an `/responses`, mit der
        /// ursprünglichen Denktiefe; der nächste geht gleich dorthin.
        #[test]
        fn tools_400_switches_to_responses_api() {
            let completed =
                r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"R"}]}]}"#;
            let sse = format!(
                "data: {}\n\n",
                r#"{"type":"response.completed","response":{}}"#
            );
            let sse = format!(
                "data: {}\n\n{sse}",
                r#"{"type":"response.output_text.delta","delta":"S"}"#
            );
            let (root, server) = serve(vec![
                (400, "application/json", TOOLS_400.to_string()),
                (200, "application/json", completed.to_string()),
                (200, "text/event-stream", sse),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_cli_reasoning_effort(Some("high"))
                .with_wire_api(WireApi::Auto)
                .unwrap();
            let reply = llm.complete(&ask(), Some(&tools())).unwrap();
            assert_eq!(reply.content.as_deref(), Some("R"));
            assert!(
                llm.label().starts_with("openai/responses:m"),
                "{}",
                llm.label()
            );
            assert_eq!(stream_text_with_tools(&llm), "S");
            let requests = server.join().unwrap();
            let paths: Vec<&str> = requests.iter().map(|(p, _)| p.as_str()).collect();
            assert_eq!(
                paths,
                ["/v1/chat/completions", "/v1/responses", "/v1/responses"]
            );
            assert_eq!(requests[1].1["reasoning"]["effort"], "high");
            assert_eq!(requests[2].1["stream"], true);
        }

        /// Ohne ausdrückliche Denktiefe zuerst die alte Wiederholung mit
        /// `none`; erst wenn auch sie am selben 400 scheitert, der Wechsel —
        /// dort ohne `none`. Gilt auch für einen gestreamten Aufruf.
        #[test]
        fn tools_400_without_effort_tries_none_first() {
            let sse = format!(
                "data: {}\n\ndata: {}\n\n",
                r#"{"type":"response.output_text.delta","delta":"S"}"#,
                r#"{"type":"response.completed","response":{}}"#
            );
            let (root, server) = serve(vec![
                (400, "application/json", TOOLS_400.to_string()),
                (400, "application/json", TOOLS_400.to_string()),
                (200, "text/event-stream", sse),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_wire_api(WireApi::Auto)
                .unwrap();
            assert_eq!(stream_text_with_tools(&llm), "S");
            let requests = server.join().unwrap();
            let paths: Vec<&str> = requests.iter().map(|(p, _)| p.as_str()).collect();
            assert_eq!(
                paths,
                [
                    "/v1/chat/completions",
                    "/v1/chat/completions",
                    "/v1/responses"
                ]
            );
            assert_eq!(requests[1].1["reasoning_effort"], "none");
            assert!(requests[2].1.get("reasoning").is_none());

            // Klappt die Wiederholung mit `none`, bleibt es bei Chat.
            let reply = r#"{"choices":[{"message":{"content":"C"}}]}"#;
            let (root, server) = serve(vec![
                (400, "application/json", TOOLS_400.to_string()),
                (200, "application/json", reply.to_string()),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_wire_api(WireApi::Auto)
                .unwrap();
            assert_eq!(
                llm.complete(&ask(), Some(&tools()))
                    .unwrap()
                    .content
                    .as_deref(),
                Some("C")
            );
            assert_eq!(server.join().unwrap()[1].0, "/v1/chat/completions");
            assert!(llm.label().starts_with("openai:m"));
        }

        /// Scheitert der Request nach dem Wechsel, nennt der Fehler weder
        /// `--wire-api` noch die Herkunft der Denktiefe.
        #[test]
        fn error_after_switch_has_no_stale_hints() {
            let (root, server) = serve(vec![
                (400, "application/json", TOOLS_400.to_string()),
                (
                    400,
                    "application/json",
                    r#"{"error":"reasoning.effort x"}"#.to_string(),
                ),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_cli_reasoning_effort(Some("high"))
                .with_wire_api(WireApi::Auto)
                .unwrap();
            let err = llm.complete(&ask(), Some(&tools())).unwrap_err();
            server.join().unwrap();
            assert!(
                !err.contains("--wire-api") && !err.contains("Explizite Denktiefe"),
                "{err}"
            );
        }

        /// Leer heißt `Auto`, ausdrücklich `chat` bleibt `Chat`.
        #[test]
        fn wire_api_setting_empty_is_auto() {
            assert_eq!(WireApi::from_setting(" "), Ok(WireApi::Auto));
            assert_eq!(WireApi::from_setting("chat"), Ok(WireApi::Chat));
            assert!(WireApi::from_setting("x").is_err());
        }

        /// Ausdrücklich `chat` gewählt oder Azure: kein Wechsel, der 400
        /// bleibt der Fehler mit dem Hinweis wie bisher.
        #[test]
        fn tools_400_without_switch_for_explicit_chat_and_azure() {
            let (root, server) = serve(vec![(400, "application/json", TOOLS_400.to_string())]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_cli_reasoning_effort(Some("high"))
                .with_wire_api(WireApi::Chat)
                .unwrap();
            let err = llm.complete(&ask(), Some(&tools())).unwrap_err();
            assert!(err.contains("--wire-api responses"), "{err}");
            assert_eq!(server.join().unwrap().len(), 1);
            assert!(llm.label().starts_with("openai:m"));

            let (root, server) = serve(vec![(400, "application/json", TOOLS_400.to_string())]);
            let llm = OpenAiLlm::azure(root.trim_end_matches("/v1"), "k", "d", "v")
                .with_cli_reasoning_effort(Some("high"))
                .with_wire_api(WireApi::Auto)
                .unwrap();
            assert!(llm.complete(&ask(), Some(&tools())).is_err());
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].0.contains("/chat/completions"));
        }

        fn stream_text_with_tools(llm: &OpenAiLlm) -> String {
            llm.stream(&ask(), Some(&tools()))
                .unwrap()
                .filter_map(|c| c.unwrap().delta.content)
                .collect()
        }

        /// Ein Chat-Request, der vor dem Wechsel losging, wird als Chat gelesen,
        /// auch wenn ein paralleler Lauf das LLM inzwischen umgeschaltet hat.
        #[test]
        fn in_flight_chat_request_survives_parallel_switch() {
            use crate::llm::test_server::read_request;
            use std::io::Write;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let root = format!(
                "http://127.0.0.1:{}/v1",
                listener.local_addr().unwrap().port()
            );
            let llm = std::sync::Arc::new(
                OpenAiLlm::compatible(&root, "", "m")
                    .with_cli_reasoning_effort(Some("high"))
                    .with_wire_api(WireApi::Auto)
                    .unwrap(),
            );
            let reply = |sock: &mut std::net::TcpStream, status: u16, body: &str| {
                write!(
                    sock,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            };
            // B: Chat-Request ohne Tools, Antwort erst nach dem Wechsel.
            let b = {
                let llm = llm.clone();
                std::thread::spawn(move || llm.complete(&ask(), None))
            };
            let (mut sock_b, _) = listener.accept().unwrap();
            assert_eq!(read_request(&mut sock_b).0, "/v1/chat/completions");
            // A: Tools mit Denktiefe -> 400 -> Wechsel -> Responses.
            let a = {
                let llm = llm.clone();
                std::thread::spawn(move || llm.complete(&ask(), Some(&tools())))
            };
            let (mut sock, _) = listener.accept().unwrap();
            read_request(&mut sock);
            reply(&mut sock, 400, TOOLS_400);
            let (mut sock, _) = listener.accept().unwrap();
            assert_eq!(read_request(&mut sock).0, "/v1/responses");
            reply(
                &mut sock,
                200,
                r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"R"}]}]}"#,
            );
            assert_eq!(a.join().unwrap().unwrap().content.as_deref(), Some("R"));
            reply(
                &mut sock_b,
                200,
                r#"{"choices":[{"message":{"content":"C"}}]}"#,
            );
            assert_eq!(b.join().unwrap().unwrap().content.as_deref(), Some("C"));
        }

        /// Nach dem Wechsel löst ein weiterer passender 400 keinen zweiten
        /// Wechsel samt Wiederholung aus: der Request ging schon als Responses.
        #[test]
        fn no_second_switch_after_responses_request() {
            let (root, server) = serve(vec![
                (400, "application/json", TOOLS_400.to_string()),
                (200, "application/json", r#"{"output":[]}"#.to_string()),
                (400, "application/json", TOOLS_400.to_string()),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_cli_reasoning_effort(Some("high"))
                .with_wire_api(WireApi::Auto)
                .unwrap();
            llm.complete(&ask(), Some(&tools())).unwrap();
            assert!(llm.complete(&ask(), Some(&tools())).is_err());
            assert_eq!(server.join().unwrap().len(), 3);
        }

        /// Trug der Request schon `none`, wechselt der passende 400 direkt —
        /// ohne erneute Wiederholung mit `none`.
        #[test]
        fn request_with_none_switches_directly() {
            let (root, server) = serve(vec![
                (400, "application/json", TOOLS_400.to_string()),
                (200, "application/json", r#"{"output":[]}"#.to_string()),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_wire_api(WireApi::Auto)
                .unwrap();
            llm.no_reasoning.store(true, Ordering::Relaxed);
            llm.complete(&ask(), Some(&tools())).unwrap();
            let requests = server.join().unwrap();
            assert_eq!(requests[0].1["reasoning_effort"], "none");
            assert_eq!(requests[1].0, "/v1/responses");
        }

        /// Die Hülle (`SwitchLlm`) meldet nach dem Wechsel das neue Label.
        #[test]
        fn switch_llm_label_follows_switch() {
            let (root, server) = serve(vec![
                (400, "application/json", TOOLS_400.to_string()),
                (200, "application/json", r#"{"output":[]}"#.to_string()),
            ]);
            let llm = OpenAiLlm::compatible(&root, "", "m")
                .with_cli_reasoning_effort(Some("high"))
                .with_wire_api(WireApi::Auto)
                .unwrap();
            let label = llm.label();
            let wrapper = crate::SwitchLlm::new(std::sync::Arc::new(llm), label);
            assert!(wrapper.label().starts_with("openai:m"));
            wrapper.complete(&ask(), Some(&tools())).unwrap();
            server.join().unwrap();
            assert!(
                wrapper.label().starts_with("openai/responses:m"),
                "{}",
                wrapper.label()
            );
        }

        /// Kommentar-, `event:`-, Leerzeilen und leere `data:`-Payloads bleiben
        /// Keep-Alives; ein `data:`-Payload ohne gültiges JSON bricht den Stream
        /// ab, auch wenn danach ein sauberes `[DONE]` kommt. Die Meldung nennt
        /// den Inhalt nicht.
        #[test]
        fn chat_stream_malformed_payload_is_error() {
            let out = chunks_aus(&[
                ": keep-alive",
                "event: chunk",
                "data: ",
                r#"data: {"choices":[{"delta":{"content":"A"}}]}"#,
                "",
                "data: {kaputt-geheim",
                "",
                "data: [DONE]",
            ]);
            assert_eq!(out.len(), 2);
            assert_eq!(out[0].as_ref().unwrap().delta.content.as_deref(), Some("A"));
            let err = out[1].as_ref().unwrap_err();
            assert!(err.contains("kein gültiges JSON"), "{err}");
            assert!(!err.contains("geheim"), "{err}");
            // JSON in falscher Form: der Typ erscheint nur als kurzes Token.
            let err = unreadable_event(r#"{"type": "geheimer Text mit Leerzeichen"}"#);
            assert!(err.contains("(?)") && !err.contains("geheim"), "{err}");
        }

        /// Ein Lesefehler beendet den Stream: genau ein Fehler, danach nichts.
        #[test]
        fn read_error_ends_stream() {
            let lines: Vec<std::io::Result<String>> = vec![
                Err(std::io::Error::other("weg")),
                Ok(r#"data: {"choices":[{"delta":{"content":"spaet"}}]}"#.to_string()),
                Ok("data: [DONE]".to_string()),
            ];
            let mut stream = sse_chunks(lines.into_iter());
            assert!(stream
                .next()
                .unwrap()
                .unwrap_err()
                .contains("Stream-Lesefehler"));
            assert!(stream.next().is_none());
        }

        /// Ohne `[DONE]` war der Stream abgeschnitten — ein Fehler, kein Ende.
        #[test]
        fn end_without_marker_is_truncation_error() {
            let out = chunks_aus(&[r#"data: {"choices":[{"delta":{"content":"A"}}]}"#]);
            assert_eq!(out.len(), 2);
            assert!(out[1].as_ref().unwrap_err().contains("ohne '[DONE]'"));
        }

        /// Compatible servers send reasoning as `reasoning_content` or
        /// `reasoning`; both become thinking, never answer text.
        #[test]
        fn chat_reasoning_fields_become_thinking() {
            let c = parse_delta(r#"{"choices":[{"delta":{"reasoning_content":"hm"}}]}"#).unwrap();
            assert_eq!(c.delta.thinking.as_deref(), Some("hm"));
            assert!(c.delta.content.is_none());
            let c = parse_delta(r#"{"choices":[{"delta":{"reasoning_content":"","reasoning":"so","content":"A"}}]}"#).unwrap();
            assert_eq!(c.delta.content.as_deref(), Some("A"));
            assert_eq!(c.delta.thinking.as_deref(), Some("so"));
            let c = parse_delta(r#"{"choices":[{"delta":{"content":"A"}}]}"#).unwrap();
            assert!(c.delta.thinking.is_none());
        }

        /// `OPENAI_REASONING_SUMMARY` asks the Responses API for summaries,
        /// next to an effort if there is one; Chat Completions never gets it.
        #[test]
        fn reasoning_summary_goes_only_to_the_responses_api() {
            let mut llm = responses(OpenAiLlm::openai("k", "m"));
            assert!(llm.body(&[], None, true).get("reasoning").is_none());
            llm.reasoning_summary = Some("auto".into());
            assert!(llm.body(&[], None, false).get("reasoning").is_none());
            assert_eq!(
                llm.body(&[], None, true)["reasoning"],
                json!({"summary": "auto"})
            );
            llm.set_reasoning_effort(Some("high"), "--reasoning-effort");
            assert_eq!(
                llm.body(&[], None, true)["reasoning"],
                json!({"effort": "high", "summary": "auto"})
            );
            let mut chat = OpenAiLlm::openai("k", "m");
            chat.reasoning_summary = Some("auto".into());
            assert!(chat.body(&[], None, true).get("reasoning").is_none());
        }

        /// The gate follows endpoint and model: options and the wire format do
        /// not split it, another model or endpoint does.
        #[test]
        fn the_rate_limit_key_names_endpoint_and_model() {
            let key = |llm: OpenAiLlm| llm.rate_limit_key().unwrap();
            let base = key(OpenAiLlm::openai("k", "m"));
            assert_eq!(base, key(responses(OpenAiLlm::openai("k", "m"))));
            assert_ne!(base, key(OpenAiLlm::openai("k", "other")));
            assert_ne!(
                base,
                key(OpenAiLlm::compatible("http://localhost:1/v1", "k", "m"))
            );
            let azure = |d, v| key(OpenAiLlm::azure("https://a.example", "k", d, v));
            assert_ne!(azure("one", "v"), azure("two", "v"));
            assert_eq!(azure("one", "2024-10-21"), azure("one", "2025-01-01"));

            let compatible = |url| key(OpenAiLlm::compatible(url, "k", "m"));
            let one = compatible("https://a.example/v1?deployment=one");
            for same in [
                "https://user:pass@a.example/v1?deployment=one",
                "https://A.example/v2/?api-version=x&deployment=one#top",
            ] {
                assert_eq!(one, compatible(same), "{same}");
            }
            for other in [
                "https://a.example/v1?deployment=two",
                "https://a.example/v1",
                "https://a.example:8443/v1?deployment=one",
                "http://a.example/v1?deployment=one",
                "https://a.example/team/v1?deployment=one",
            ] {
                assert_ne!(one, compatible(other), "{other}");
            }
            let switch = SwitchLlm::new(Arc::new(OpenAiLlm::openai("k", "m")), "x");
            assert_eq!(switch.rate_limit_key().unwrap(), base);
        }
    }
}
