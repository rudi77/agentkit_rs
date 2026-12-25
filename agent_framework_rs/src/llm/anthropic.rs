//! Anthropic Messages API (`POST /v1/messages`) — nativ, ohne OpenAI-Shim.
//!
//! Der Agent-Loop spricht intern das OpenAI-Nachrichtenformat (`role`/`content`/
//! `tool_calls`/`tool`-Nachrichten) — das ist die Form, in der `memory`, ctxman
//! und die Sitzungsdateien den Verlauf halten. Dieser Adapter übersetzt an der
//! Leitung in beide Richtungen: Verlauf → Content-Blöcke (`text`, `tool_use`,
//! `tool_result`), SSE-Ereignisse → [`Chunk`]s. Der Loop bleibt unberührt.
//!
//! Drei Dinge, die ein OpenAI-kompatibler Umweg nicht leistet und die der Grund
//! für diesen Adapter sind:
//!
//! - **Prompt-Caching.** Drei `cache_control`-Marken — letztes Tool, System-Prompt,
//!   letzter Block der letzten Nachricht. Ein Agent-Loop schickt bei jedem Schritt
//!   den ganzen bisherigen Verlauf; mit den Marken wird der schon gesehene Teil
//!   zum Cache-Preis gelesen statt neu bezahlt. Sichtbar in `token_usage`
//!   (`cached_input_tokens`).
//! - **Denk-Blöcke bleiben erhalten.** Aktuelle Modelle denken adaptiv, und die
//!   `thinking`-Blöcke einer Antwort müssen im nächsten Request UNVERÄNDERT
//!   zurück — sonst verliert das Modell seine Überlegung mitten in einer
//!   Tool-Runde. Der Verlauf im OpenAI-Format hat dafür keinen Platz; deshalb
//!   merkt sich der Adapter die Original-Blöcke jeder Antwort (siehe
//!   [`AnthropicLlm::replay`]) und setzt sie beim nächsten Request wieder ein.
//! - **Gemessener Verbrauch** inklusive Cache-Anteil (`message_start` +
//!   `message_delta`).
//!
//! Wird der Verlauf verändert (Kompaktierung, `/rewind`, ctxman-GC), passen
//! gemerkte Denk-Blöcke nicht mehr zu ihrem Präfix. Statt dann einen 400 zu
//! riskieren, fordert jeder Request `prefix_mismatch_behavior: "drop_block"` an:
//! die API verwirft solche Blöcke und der Lauf geht weiter.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::openai::{describe_error, http_agent, send_json};
use super::{
    sse_event_stream, text_of, Chunk, ChunkStream, Delta, Llm, Message, MeteredReply, SseStep,
    ToolCallDelta, Usage,
};

/// Modell, wenn `ANTHROPIC_MODEL` nicht gesetzt ist.
pub const ANTHROPIC_DEFAULT_MODEL: &str = "claude-opus-5";

const API_VERSION: &str = "2023-06-01";

const DEFAULT_URL: &str = "https://api.anthropic.com/v1/messages";
/// Beta, die `thinking.block_binding` erlaubt (siehe Moduldoku).
const BETA_THINKING_BINDING: &str = "thinking-binding-controls-2026-08-01";
/// Obergrenze der Ausgabe je Call. Großzügig: beim Streaming gibt es kein
/// HTTP-Timeout-Problem, und ein zu knappes Limit schneidet eine Antwort mitten
/// in einem Tool-Aufruf ab.
const MAX_TOKENS_STREAM: u64 = 64_000;
/// Ohne Streaming (Kompaktierung) kleiner, damit der Call in der Lesegrenze des
/// HTTP-Agenten bleibt.
const MAX_TOKENS_COMPLETE: u64 = 16_000;

/// Anthropic-LLM über die Messages API.
pub struct AnthropicLlm {
    fallbacks: Vec<(String, Arc<dyn Llm>)>,
    url: String,
    api_key: String,
    model: String,
    /// `output_config.effort` (`low` … `max`); `None` = Default des Modells.
    effort: Option<String>,
    max_tokens: Option<u64>,
    /// `output_config.format` (Structured Outputs, `--schema`); `None` = freie Antwort.
    output_format: Option<Value>,
    /// Adaptives Denken anfordern? Aus für Modelle, die es nicht kennen (Haiku).
    thinking: bool,
    /// The original content blocks of the answers that contained thinking
    /// blocks, keyed by the [`fingerprint`] of the assistant message as it
    /// stands in the history (with its conversation prefix, see there). `Arc`,
    /// because sub-agents share the same LLM and their streams run on their own
    /// threads.
    ///
    /// Grows with the session (one entry per answer); that is the same order
    /// of magnitude as the history itself and ends with the process.
    replay: Arc<Mutex<HashMap<String, Value>>>,
    agent: ureq::Agent,
}

impl AnthropicLlm {
    /// Standard-Endpunkt `https://api.anthropic.com`.
    pub fn new(api_key: &str, model: &str) -> Self {
        AnthropicLlm {
            fallbacks: Vec::new(),
            url: DEFAULT_URL.to_string(),
            api_key: api_key.to_string(),
            model: model.to_string(),
            effort: None,
            max_tokens: None,
            output_format: None,
            // Haiku kennt kein adaptives Denken — die Anfrage würde abgelehnt.
            thinking: !model.contains("haiku"),
            replay: Arc::new(Mutex::new(HashMap::new())),
            agent: http_agent(),
        }
    }

    /// Anderer Endpunkt (Proxy, Gateway): API-Wurzel ohne `/v1/messages`.
    pub fn with_base_url(mut self, base_url: &str) -> Self {
        self.url = format!("{}/v1/messages", base_url.trim_end_matches('/'));
        self
    }

    /// Setzt `output_config.effort` (`low`, `medium`, `high`, `xhigh`, `max`).
    pub fn with_effort(mut self, effort: &str) -> Self {
        self.effort = Some(effort.to_string());
        self
    }

    /// Erzwingt die Antwortstruktur über `output_config.format`
    /// (`{"type": "json_schema", "schema": …}`). Das Schema muss die
    /// Einschränkungen der API erfüllen (siehe [`crate::schema::native_compatible`]).
    pub fn with_output_schema(mut self, schema: Value) -> Self {
        self.output_format = Some(json!({"type": "json_schema", "schema": schema}));
        self
    }

    pub(crate) fn with_env_fallbacks(mut self) -> Self {
        let list = std::env::var("ANTHROPIC_FALLBACK_MODELS").unwrap_or_default();
        for name in super::fallback_names(&self.model, &list) {
            // Each model needs its own thinking-block replay cache.
            let mut other = Self::new(&self.api_key, &name);
            other.url.clone_from(&self.url);
            other.effort.clone_from(&self.effort);
            other.max_tokens = self.max_tokens;
            other.output_format.clone_from(&self.output_format);
            self.fallbacks
                .push((format!("anthropic:{name}"), Arc::new(other)));
        }
        self
    }

    fn body(&self, messages: &[Value], tools: Option<&[Value]>, stream: bool) -> Value {
        let replay = self.replay.lock().unwrap();
        let (system, msgs) = convert_messages(messages, &replay);
        drop(replay);
        let default_limit = if stream {
            MAX_TOKENS_STREAM
        } else {
            MAX_TOKENS_COMPLETE
        };
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens.unwrap_or(default_limit),
            "messages": msgs,
        });
        if !system.is_empty() {
            body["system"] = json!([{
                "type": "text",
                "text": system,
                "cache_control": {"type": "ephemeral"},
            }]);
        }
        if let Some(t) = tools.filter(|t| !t.is_empty()) {
            body["tools"] = Value::Array(convert_tools(t));
        }
        if self.thinking {
            body["thinking"] = json!({
                "type": "adaptive",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            });
            // Some models omit the text by default. Only streaming calls
            // have a frontend to consume the summary.
            if stream {
                body["thinking"]["display"] = json!("summarized");
            }
        }
        if let Some(effort) = &self.effort {
            body["output_config"]["effort"] = json!(effort);
        }
        if let Some(format) = &self.output_format {
            body["output_config"]["format"] = format.clone();
        }
        if stream {
            body["stream"] = json!(true);
        }
        body
    }

    fn request(&self) -> ureq::Request {
        let req = self
            .agent
            .post(&self.url)
            .set("Content-Type", "application/json")
            .set("x-api-key", &self.api_key)
            .set("anthropic-version", API_VERSION);
        if self.thinking {
            req.set("anthropic-beta", BETA_THINKING_BINDING)
        } else {
            req
        }
    }
}

impl Llm for AnthropicLlm {
    fn trace_label(&self) -> Option<String> {
        Some(format!("anthropic:{}", self.model))
    }

    fn stream_fallbacks(&self) -> Vec<(String, Arc<dyn Llm>)> {
        self.fallbacks.clone()
    }

    fn cache_identity(&self) -> Option<String> {
        match (&self.effort, self.max_tokens) {
            // The label does not name the endpoint. Entries of the usual one
            // stay valid.
            (None, None) => (self.url != DEFAULT_URL).then(|| self.url.clone()),
            // As before the effort was part of it: old cache entries stay valid.
            (None, Some(n)) => Some(json!([self.url, n]).to_string()),
            (Some(effort), n) => Some(json!([self.url, n, effort]).to_string()),
        }
    }

    fn rate_limit_key(&self) -> Option<String> {
        Some(crate::config::rate_limit_key(&self.url, &self.model))
    }

    fn complete(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<Message, String> {
        self.complete_with_usage(messages, tools).0
    }

    fn complete_with_usage(&self, messages: &[Value], tools: Option<&[Value]>) -> MeteredReply {
        let body = self.body(messages, tools, false);
        let sent = crate::agent::retry_request_to(
            self.rate_limit_key(),
            crate::agent::DEFAULT_RETRY_BACKOFF_MS,
            || send_json(self.request(), body.clone()).map_err(|e| describe_error(*e)),
        );
        let v: Value = match sent.and_then(|resp| resp.into_json().map_err(|e| e.to_string())) {
            Ok(v) => v,
            Err(e) => return (Err(e), None),
        };
        let usage = v["usage"].is_object().then(|| usage_of(&v["usage"]));
        if v["stop_reason"] == "refusal" {
            return (Err(refusal_error(&v["stop_details"])), usage);
        }
        if cut_off(v["stop_reason"].as_str()) {
            return (Err(crate::llm::CUT_OFF_ERROR.to_string()), usage);
        }
        let blocks = v["content"].as_array().cloned().unwrap_or_default();
        let (text, tool_calls) = openai_view(&blocks);
        remember_blocks(&self.replay, prefix_hash(messages), &blocks);
        let reply = Message {
            content: Some(text),
            tool_calls,
        };
        (Ok(reply), usage)
    }

    fn stream(&self, messages: &[Value], tools: Option<&[Value]>) -> Result<ChunkStream, String> {
        let body = self.body(messages, tools, true);
        let resp = send_json(self.request(), body).map_err(|e| describe_error(*e))?;
        let lines = BufReader::new(resp.into_reader()).lines();
        let mut state = StreamState {
            show_thinking: self.thinking,
            replay: self.replay.clone(),
            prefix: prefix_hash(messages),
            ..StreamState::default()
        };
        Ok(sse_event_stream(
            lines,
            None,
            "message_stop",
            move |ev: Value| {
                let stop = ev["type"] == "message_stop";
                match state.handle(&ev) {
                    Err(e) => SseStep::End {
                        // A provider error can replace message_stop. Report
                        // any usage first so it counts and pins the model.
                        chunk: state.usage.map(|usage| Chunk {
                            usage: Some(usage),
                            ..Chunk::default()
                        }),
                        error: Some(e),
                    },
                    Ok(chunk) if stop => SseStep::End { chunk, error: None },
                    Ok(Some(chunk)) => SseStep::Chunk(chunk),
                    Ok(None) => SseStep::Skip,
                }
            },
        ))
    }
}

/// Remembers the original blocks of the answer that follows the conversation
/// prefix hashed to `prefix` — but only if they contain thinking blocks.
/// Without them the translation back from the history is lossless, and the
/// entry would only cost memory.
fn remember_blocks(replay: &Mutex<HashMap<String, Value>>, prefix: u64, blocks: &[Value]) {
    let denkt = blocks
        .iter()
        .any(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")));
    if !denkt {
        return;
    }
    let (text, tool_calls) = openai_view(blocks);
    let key = fingerprint(
        prefix,
        &text,
        tool_calls.iter().filter_map(|tc| tc["id"].as_str()),
    );
    replay
        .lock()
        .unwrap()
        .insert(key, Value::Array(blocks.to_vec()));
}

/// Key under which an answer is found again in the history: the IDs of its tool
/// calls (unique per call), otherwise a hash of the conversation before it plus
/// its text. The text alone cannot tell two answers with the same text apart
/// ("Done."): the later one overwrote the earlier entry, and the earlier answer
/// went out with the later one's thinking blocks. The prefix hash separates
/// them, also across sub-agents that share one LLM (different histories) and
/// after a compaction that drops earlier messages (changed prefix = miss, the
/// answer then goes out rebuilt from the history; the API would drop a stale
/// block as a prefix mismatch anyway, `drop_block`). A turn counter could not:
/// it repeats across histories and shifts with compaction.
fn fingerprint<'a>(prefix: u64, text: &str, tool_ids: impl Iterator<Item = &'a str>) -> String {
    let ids: Vec<&str> = tool_ids.collect();
    if ids.is_empty() {
        format!("text:{prefix:016x}:{text}")
    } else {
        format!("tools:{}", ids.join(","))
    }
}

/// FNV-1a, 64 bit: stable across runs and platforms (unlike `DefaultHasher`),
/// no dependency. Not cryptographic; the key also carries the answer text.
#[derive(Clone, Copy)]
struct PrefixHash(u64);

impl PrefixHash {
    fn new() -> Self {
        PrefixHash(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    /// One length-prefixed field, so that ("ab", "c") and ("a", "bc") differ.
    fn field(&mut self, s: &str) {
        self.bytes(&(s.len() as u64).to_le_bytes());
        self.bytes(s.as_bytes());
    }

    /// Folds one history message in: role, text, tool-call ids, tool-call id
    /// of a tool result. The same fields as [`fingerprint`] and
    /// [`convert_messages`] see, so a request and the next one agree.
    fn message(&mut self, m: &Value) {
        self.field(m["role"].as_str().unwrap_or(""));
        self.field(&text_of(m));
        if let Some(parts) = m["content"].as_array() {
            for (index, part) in parts.iter().enumerate() {
                let image = &part["image_url"];
                if let Some(url) = image["url"].as_str().or_else(|| image.as_str()) {
                    self.bytes(&(index as u64).to_le_bytes());
                    self.field(url);
                }
            }
        }
        let calls = m["tool_calls"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        self.bytes(&(calls.len() as u64).to_le_bytes());
        for tc in calls {
            self.field(tc["id"].as_str().unwrap_or(""));
        }
        self.field(m["tool_call_id"].as_str().unwrap_or(""));
    }
}

/// The prefix hash of the answer to a request with these `messages`: the whole
/// request is the conversation before the answer. [`convert_messages`] folds
/// the history the same way, so the answer is found again behind the same
/// prefix.
fn prefix_hash(messages: &[Value]) -> u64 {
    let mut h = PrefixHash::new();
    for m in messages {
        h.message(m);
    }
    h.0
}

/// Die Antwort-Blöcke so, wie der Loop sie sieht: der zusammengesetzte Text und
/// die Tool-Aufrufe im OpenAI-Format (`arguments` als JSON-String).
fn openai_view(blocks: &[Value]) -> (String, Vec<Value>) {
    let mut text = String::new();
    let mut calls = Vec::new();
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => text.push_str(b["text"].as_str().unwrap_or("")),
            Some("tool_use") => calls.push(json!({
                "id": b["id"],
                "type": "function",
                "function": {"name": b["name"], "arguments": b["input"].to_string()},
            })),
            _ => {}
        }
    }
    (text, calls)
}

fn refusal_error(details: &Value) -> String {
    let kategorie = details["category"].as_str().unwrap_or("unbekannt");
    format!(
        "Das Modell hat die Anfrage abgelehnt (refusal, Kategorie: {kategorie}) — \
         anderes Modell wählen (ANTHROPIC_MODEL/--model) oder den Auftrag umformulieren"
    )
}

/// Tool-Schemas: OpenAI-`function`-Hülle → Anthropic `{name, description,
/// input_schema}`. Das letzte Tool trägt die Cache-Marke: Tools stehen im
/// Prompt ganz vorn und ändern sich innerhalb einer Sitzung kaum.
fn convert_tools(tools: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = tools
        .iter()
        .map(|t| {
            let f = &t["function"];
            json!({
                "name": f["name"],
                "description": f["description"],
                "input_schema": if f["parameters"].is_object() {
                    f["parameters"].clone()
                } else {
                    json!({"type": "object"})
                },
            })
        })
        .collect();
    if let Some(last) = out.last_mut() {
        last["cache_control"] = json!({"type": "ephemeral"});
    }
    out
}

/// Verlauf (OpenAI-Format) → `(system, messages)` der Messages API.
///
/// - Führende `system`-Nachrichten werden zum System-Prompt. Eine spätere (etwa
///   eine Zusammenfassung mitten im Verlauf) wird als markierter User-Text
///   eingereiht — mitten im Verlauf kennen nicht alle Modelle die Rolle.
/// - `tool`-Nachrichten werden zu `tool_result`-Blöcken einer User-Nachricht;
///   aufeinanderfolgende Nachrichten derselben Rolle werden zusammengelegt,
///   denn die API verlangt den Wechsel user/assistant.
/// - Eine Assistant-Nachricht, deren Original-Blöcke in `replay` stehen, geht
///   unverändert (mit Denk-Blöcken) zurück.
/// - Die letzte Nachricht bekommt die Cache-Marke auf ihren letzten Block.
fn convert_messages(messages: &[Value], replay: &HashMap<String, Value>) -> (String, Vec<Value>) {
    let mut system: Vec<String> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    let mut prefix = PrefixHash::new();
    for m in messages {
        match m["role"].as_str().unwrap_or("") {
            "system" if out.is_empty() => {
                let t = text_of(m);
                if !t.is_empty() {
                    system.push(t);
                }
            }
            "system" => push_block(
                &mut out,
                "user",
                json!({"type": "text", "text": format!("[System-Hinweis]\n{}", text_of(m))}),
            ),
            "user" => match &m["content"] {
                Value::Array(parts) => {
                    for part in parts {
                        if part["type"] == "text"
                            && part["text"].as_str().unwrap_or_default().is_empty()
                        {
                            continue;
                        }
                        push_block(&mut out, "user", user_block(part));
                    }
                }
                Value::String(text) if !text.is_empty() => {
                    push_block(&mut out, "user", json!({"type": "text", "text": text}));
                }
                _ => {}
            },
            "tool" => push_block(
                &mut out,
                "user",
                json!({
                    "type": "tool_result",
                    "tool_use_id": m["tool_call_id"],
                    "content": text_of(m),
                }),
            ),
            "assistant" => {
                for block in assistant_blocks(m, prefix.0, replay) {
                    push_block(&mut out, "assistant", block);
                }
            }
            _ => {}
        }
        prefix.message(m);
    }
    // Die API verlangt eine User-Nachricht am Anfang — nach einer Kompaktierung
    // mit behaltenem Ende kann der Verlauf mit einer Antwort beginnen.
    if out.first().is_some_and(|m| m["role"] == "assistant") {
        out.insert(
            0,
            json!({"role": "user", "content": [{"type": "text", "text": "(Fortsetzung)"}]}),
        );
    }
    if let Some(last) = out
        .last_mut()
        .and_then(|m| m["content"].as_array_mut())
        .and_then(|c| c.last_mut())
    {
        // Denk-Blöcke tragen keine Cache-Marke; sie stehen nie am Ende einer
        // Nachricht, die der Agent als letzte schickt (das ist User/Tool).
        if !matches!(
            last["type"].as_str(),
            Some("thinking" | "redacted_thinking")
        ) {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    (system.join("\n\n"), out)
}

fn user_block(part: &Value) -> Value {
    if part["type"] != "image_url" {
        return part.clone();
    }
    let image = &part["image_url"];
    let url = image["url"]
        .as_str()
        .or_else(|| image.as_str())
        .unwrap_or_default();
    match url
        .strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,"))
    {
        Some((mime, data)) => json!({"type": "image", "source": {
            "type": "base64", "media_type": mime, "data": data
        }}),
        None => json!({"type": "image", "source": {"type": "url", "url": url}}),
    }
}

/// The content blocks of an assistant message behind the conversation prefix
/// hashed to `prefix`: the remembered originals, otherwise rebuilt from text and
/// tool calls.
fn assistant_blocks(m: &Value, prefix: u64, replay: &HashMap<String, Value>) -> Vec<Value> {
    let text = text_of(m);
    let calls = m["tool_calls"].as_array().cloned().unwrap_or_default();
    let key = fingerprint(
        prefix,
        &text,
        calls.iter().filter_map(|tc| tc["id"].as_str()),
    );
    if let Some(Value::Array(original)) = replay.get(&key) {
        return original.clone();
    }
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for tc in &calls {
        let args = tc["function"]["arguments"].as_str().unwrap_or("{}");
        // Das Modell hat ein Objekt geschickt; was nicht parst, wird zum
        // leeren Objekt — genau so hat es der Loop auch ausgeführt.
        let input: Value = serde_json::from_str(args)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": tc["id"],
            "name": tc["function"]["name"],
            "input": input,
        }));
    }
    blocks
}

/// Hängt einen Block an die letzte Nachricht, wenn sie dieselbe Rolle hat, sonst
/// als neue Nachricht.
fn push_block(out: &mut Vec<Value>, role: &str, block: Value) {
    if let Some(last) = out.last_mut().filter(|m| m["role"] == role) {
        if let Some(content) = last["content"].as_array_mut() {
            content.push(block);
            return;
        }
    }
    out.push(json!({"role": role, "content": [block]}));
}

/// Zustand eines laufenden SSE-Streams.
#[derive(Default)]
struct StreamState {
    /// Only expose summaries we requested. A proxy may return thinking
    /// even for models where adaptive thinking is disabled.
    show_thinking: bool,
    /// Die Blöcke der Antwort, wie sie ankommen (Index = `index` des Ereignisses).
    blocks: Vec<Value>,
    /// Die Teil-JSONs der `tool_use`-Blöcke, bis `content_block_stop` sie parst.
    partial_json: HashMap<usize, String>,
    usage: Option<Usage>,
    stop_reason: Option<String>,
    stop_details: Value,
    replay: Arc<Mutex<HashMap<String, Value>>>,
    /// Hash of the request's messages, the conversation before this answer
    /// (see [`prefix_hash`]).
    prefix: u64,
}

/// An Anthropic `usage` object as [`Usage`]; missing fields count as 0.
fn usage_of(u: &Value) -> Usage {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    // `input_tokens` is only the uncached rest; the sum of all three is the
    // whole prompt.
    Usage {
        input_tokens: n("input_tokens")
            + n("cache_creation_input_tokens")
            + n("cache_read_input_tokens"),
        output_tokens: n("output_tokens"),
        cached_input_tokens: n("cache_read_input_tokens"),
    }
}

impl StreamState {
    /// Ein SSE-Ereignis verarbeiten. `Ok(Some)` = ein Chunk für den Loop.
    fn handle(&mut self, ev: &Value) -> Result<Option<Chunk>, String> {
        match ev["type"].as_str().unwrap_or("") {
            "message_start" => {
                let usage = &ev["message"]["usage"];
                self.usage = usage.is_object().then(|| usage_of(usage));
                Ok(None)
            }
            "content_block_start" => {
                let index = ev["index"].as_u64().unwrap_or(0) as usize;
                let block = ev["content_block"].clone();
                if self.blocks.len() <= index {
                    self.blocks.resize(index + 1, Value::Null);
                }
                let chunk = (block["type"] == "tool_use").then(|| Chunk {
                    delta: Delta {
                        content: None,
                        tool_calls: vec![ToolCallDelta {
                            index,
                            id: block["id"].as_str().map(String::from),
                            name: block["name"].as_str().map(String::from),
                            arguments: None,
                        }],
                        thinking: None,
                    },
                    usage: None,
                    truncated: false,
                });
                self.blocks[index] = block;
                Ok(chunk)
            }
            "content_block_delta" => {
                let index = ev["index"].as_u64().unwrap_or(0) as usize;
                let d = &ev["delta"];
                let Some(block) = self.blocks.get_mut(index) else {
                    return Ok(None);
                };
                match d["type"].as_str().unwrap_or("") {
                    "text_delta" => {
                        let t = d["text"].as_str().unwrap_or("");
                        append(block, "text", t);
                        Ok(Some(Chunk::text(t)))
                    }
                    "thinking_delta" => {
                        let t = d["thinking"].as_str().unwrap_or("");
                        append(block, "thinking", t);
                        let visible = self.show_thinking && block["type"] == "thinking";
                        Ok((visible && !t.is_empty()).then(|| Chunk::thinking(t)))
                    }
                    "signature_delta" => {
                        append(block, "signature", d["signature"].as_str().unwrap_or(""));
                        Ok(None)
                    }
                    "input_json_delta" => {
                        let part = d["partial_json"].as_str().unwrap_or("");
                        self.partial_json.entry(index).or_default().push_str(part);
                        Ok(Some(Chunk {
                            delta: Delta {
                                content: None,
                                tool_calls: vec![ToolCallDelta {
                                    index,
                                    id: None,
                                    name: None,
                                    arguments: Some(part.to_string()),
                                }],
                                thinking: None,
                            },
                            usage: None,
                            truncated: false,
                        }))
                    }
                    _ => Ok(None),
                }
            }
            "content_block_stop" => {
                let index = ev["index"].as_u64().unwrap_or(0) as usize;
                if let (Some(block), Some(json)) =
                    (self.blocks.get_mut(index), self.partial_json.remove(&index))
                {
                    block["input"] = serde_json::from_str(&json).unwrap_or_else(|_| json!({}));
                }
                Ok(None)
            }
            "message_delta" => {
                if let Some(out) = ev["usage"]["output_tokens"].as_u64() {
                    self.usage.get_or_insert_with(Usage::default).output_tokens = out;
                }
                if let Some(r) = ev["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(r.to_string());
                    self.stop_details = ev["delta"]["stop_details"].clone();
                }
                Ok(None)
            }
            "message_stop" => {
                if self.stop_reason.as_deref() == Some("refusal") {
                    return Err(refusal_error(&self.stop_details));
                }
                let blocks: Vec<Value> = std::mem::take(&mut self.blocks)
                    .into_iter()
                    .filter(|b| !b.is_null())
                    .collect();
                remember_blocks(&self.replay, self.prefix, &blocks);
                Ok(Some(Chunk {
                    delta: Delta::default(),
                    usage: Some(self.usage.unwrap_or_default()),
                    truncated: cut_off(self.stop_reason.as_deref()),
                }))
            }
            "error" => {
                let e = &ev["error"];
                Err(format!(
                    "Anthropic-Fehler ({}): {}",
                    e["type"].as_str().unwrap_or("?"),
                    e["message"].as_str().unwrap_or("")
                ))
            }
            // `ping` und künftige Ereignistypen: nichts zu tun.
            _ => Ok(None),
        }
    }
}

/// Did the answer stop in the middle: at its own limit, or at the end of the
/// context window?
fn cut_off(stop_reason: Option<&str>) -> bool {
    matches!(
        stop_reason,
        Some("max_tokens" | "model_context_window_exceeded")
    )
}

/// Hängt `text` an das String-Feld `key` eines Blocks an.
fn append(block: &mut Value, key: &str, text: &str) {
    let alt = block[key].as_str().unwrap_or("").to_string();
    block[key] = Value::String(alt + text);
}

pub(super) fn max_tokens_from_env() -> Result<Option<u64>, String> {
    const KEY: &str = "ANTHROPIC_MAX_TOKENS";
    super::token_limit(KEY, &std::env::var(KEY).unwrap_or_default())
}

/// Requires `ANTHROPIC_API_KEY`. Optional settings are `ANTHROPIC_MODEL`
/// (default [`ANTHROPIC_DEFAULT_MODEL`]), `ANTHROPIC_BASE_URL`,
/// `ANTHROPIC_EFFORT` and `ANTHROPIC_MAX_TOKENS`.
pub fn anthropic_from_env() -> Result<AnthropicLlm, String> {
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let key = get("ANTHROPIC_API_KEY").ok_or_else(|| "ANTHROPIC_API_KEY is not set".to_string())?;
    let model = get("ANTHROPIC_MODEL").unwrap_or_else(|| ANTHROPIC_DEFAULT_MODEL.to_string());
    let mut llm = AnthropicLlm::new(&key, &model);
    llm.max_tokens = max_tokens_from_env()?;
    if let Some(base) = get("ANTHROPIC_BASE_URL") {
        llm = llm.with_base_url(&base);
    }
    if let Some(effort) = get("ANTHROPIC_EFFORT") {
        llm = llm.with_effort(&effort);
    }
    Ok(llm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overload_after_message_start_reports_usage_and_pins_the_primary() {
        let busy = [
            json!({"type":"message_start", "message":{"usage":{
                "input_tokens":7, "cache_read_input_tokens":3, "output_tokens":1
            }}}),
            json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}),
        ];
        let sse = |events: &[Value]| {
            events
                .iter()
                .map(|ev| format!("data: {ev}\n\n"))
                .collect::<String>()
        };
        let (root, server) = crate::llm::test_server::serve(vec![
            (200, "text/event-stream", sse(&busy)),
            (
                200,
                "text/event-stream",
                sse(&thinking_answer("sig", "done")),
            ),
        ]);
        let mut llm = AnthropicLlm::new("k", "primary").with_base_url(root.trim_end_matches("/v1"));
        let backup = Arc::new(crate::testing::FakeLlm::new(vec![]));
        llm.fallbacks.push(("backup".into(), backup.clone()));
        let mut agent = crate::Agent::builder(Arc::new(llm))
            .retry_backoff_ms(0)
            .build();
        let mut total = Usage::default();
        let answer = agent.run_with_events("task", None, |ev| {
            if let crate::EventData::TokenUsage(usage) = ev.data {
                total.add(&usage);
            }
        });
        assert_eq!(
            total,
            Usage {
                input_tokens: 10,
                output_tokens: 1,
                cached_input_tokens: 3
            }
        );
        assert_eq!(backup.calls(), 0);
        assert_eq!(answer, "done");
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn token_override_applies_to_stream_and_completion() {
        let mut llm = AnthropicLlm::new("k", "m");
        assert_eq!(llm.body(&[], None, true)["max_tokens"], MAX_TOKENS_STREAM);
        assert_eq!(
            llm.body(&[], None, false)["max_tokens"],
            MAX_TOKENS_COMPLETE
        );
        assert!(llm.cache_identity().is_none());

        llm.max_tokens = Some(512);
        assert_eq!(llm.body(&[], None, true)["max_tokens"], 512);
        assert_eq!(llm.body(&[], None, false)["max_tokens"], 512);
        assert!(llm.cache_identity().is_some());
    }

    /// Two gateways can offer the same model name (issue #586).
    #[test]
    fn the_cache_identity_covers_another_endpoint() {
        let id = |url: &str| {
            let llm = AnthropicLlm::new("k", "m").with_base_url(url);
            llm.cache_identity()
        };
        assert_eq!(id("https://api.anthropic.com"), None);
        assert!(id("http://a.example").is_some());
        assert_ne!(id("http://a.example"), id("http://b.example"));
    }

    /// Another effort gives another answer (issue #585).
    #[test]
    fn the_cache_identity_covers_the_effort() {
        let id = |effort: Option<&str>, max_tokens| {
            let mut llm = AnthropicLlm::new("k", "m");
            if let Some(effort) = effort {
                llm = llm.with_effort(effort);
            }
            llm.max_tokens = max_tokens;
            llm.cache_identity()
        };
        let all = [
            id(None, None),
            id(None, Some(512)),
            id(Some("low"), None),
            id(Some("high"), None),
            id(Some("high"), Some(512)),
        ];
        let distinct: std::collections::HashSet<_> = all.iter().collect();
        assert_eq!(distinct.len(), all.len(), "{all:?}");
    }

    fn feed(state: &mut StreamState, events: &[Value]) -> Vec<Result<Option<Chunk>, String>> {
        events.iter().map(|e| state.handle(e)).collect()
    }

    /// Ein Tool-Zug im OpenAI-Format wird zu Anthropic-Blöcken: System nach
    /// oben, `tool_use` mit geparstem `input`, Tool-Ergebnisse als
    /// `tool_result` in EINER User-Nachricht, Cache-Marke am Ende.
    #[test]
    fn verlauf_wird_uebersetzt() {
        let msgs = vec![
            json!({"role": "system", "content": "Du bist hilfreich."}),
            json!({"role": "user", "content": "2+3 und 4+5?"}),
            json!({"role": "assistant", "content": "", "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "add", "arguments": "{\"a\":2,\"b\":3}"}},
                {"id": "b", "type": "function", "function": {"name": "add", "arguments": "kaputt"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "5"}),
            json!({"role": "tool", "tool_call_id": "b", "content": "9"}),
        ];
        let (system, out) = convert_messages(&msgs, &HashMap::new());
        assert_eq!(system, "Du bist hilfreich.");
        assert_eq!(out.len(), 3);
        assert_eq!(out[1]["role"], "assistant");
        assert_eq!(out[1]["content"][0]["input"], json!({"a": 2, "b": 3}));
        assert_eq!(out[1]["content"][1]["input"], json!({}));
        assert_eq!(out[2]["role"], "user");
        assert_eq!(out[2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(out[2]["content"][1]["tool_use_id"], "b");
        assert_eq!(out[2]["content"][1]["cache_control"]["type"], "ephemeral");
        assert!(out[2]["content"][0].get("cache_control").is_none());
    }

    /// Nach einer Kompaktierung kann der Verlauf mit einer Antwort beginnen;
    /// eine spätere System-Nachricht wird zu markiertem User-Text.
    #[test]
    fn verlauf_beginnt_immer_mit_user() {
        let msgs = vec![
            json!({"role": "system", "content": "S"}),
            json!({"role": "assistant", "content": "Zwischenstand"}),
            json!({"role": "system", "content": "Zusammenfassung"}),
        ];
        let (_, out) = convert_messages(&msgs, &HashMap::new());
        assert_eq!(out[0]["role"], "user");
        assert_eq!(out[1]["role"], "assistant");
        assert!(out[2]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Zusammenfassung"));
    }

    /// Der Stream liefert Text- und Tool-Deltas, am Ende den Verbrauch (Cache
    /// eingerechnet) — und die Antwort mit Denk-Block wird gemerkt, sodass der
    /// nächste Request sie unverändert zurückschickt.
    #[test]
    fn stream_mit_denkblock_wird_gemerkt_und_zurueckgespielt() {
        let mut state = StreamState::default();
        let out = feed(
            &mut state,
            &[
                json!({"type": "message_start", "message": {"usage": {"input_tokens": 20, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 5, "output_tokens": 1}}}),
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hm"}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG"}}),
                json!({"type": "content_block_stop", "index": 0}),
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": "Ich rechne."}}),
                json!({"type": "content_block_stop", "index": 1}),
                json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "t1", "name": "add", "input": {}}}),
                json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"a\":"}}),
                json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "2}"}}),
                json!({"type": "content_block_stop", "index": 2}),
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 42}}),
                json!({"type": "message_stop"}),
            ],
        );
        let chunks: Vec<Chunk> = out.into_iter().filter_map(|r| r.unwrap()).collect();
        assert_eq!(chunks[0].delta.content.as_deref(), Some("Ich rechne."));
        assert_eq!(chunks[1].delta.tool_calls[0].name.as_deref(), Some("add"));
        assert_eq!(
            chunks[2].delta.tool_calls[0].arguments.as_deref(),
            Some("{\"a\":")
        );
        assert_eq!(
            chunks.last().unwrap().usage,
            Some(Usage {
                input_tokens: 125,
                output_tokens: 42,
                cached_input_tokens: 100
            })
        );

        // So steht die Antwort danach im Verlauf …
        let verlauf = vec![
            json!({"role": "user", "content": "rechne"}),
            json!({"role": "assistant", "content": "Ich rechne.", "tool_calls": [
                {"id": "t1", "type": "function", "function": {"name": "add", "arguments": "{\"a\":2}"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "t1", "content": "2"}),
        ];
        // … und so geht sie wieder hinaus: mit dem unveränderten Denk-Block.
        let replay = state.replay.lock().unwrap();
        let (_, out) = convert_messages(&verlauf, &replay);
        assert_eq!(out[1]["content"][0]["type"], "thinking");
        assert_eq!(out[1]["content"][0]["signature"], "SIG");
        assert_eq!(out[1]["content"][2]["input"], json!({"a": 2}));
    }

    /// Ablehnung und Fehlerereignis sind Fehler, kein reguläres Ende; ein
    /// Stream ohne `message_stop` auch (siehe `stream`).
    #[test]
    fn refusal_und_fehler_brechen_ab() {
        let mut state = StreamState::default();
        let out = feed(
            &mut state,
            &[
                json!({"type": "message_delta", "delta": {"stop_reason": "refusal", "stop_details": {"category": "cyber"}}, "usage": {"output_tokens": 0}}),
                json!({"type": "message_stop"}),
            ],
        );
        assert!(out[1].as_ref().unwrap_err().contains("cyber"));
        let mut state = StreamState::default();
        let e = state
            .handle(&json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}))
            .unwrap_err();
        assert!(e.contains("overloaded_error"));
    }

    /// Claude stopped at the end of its context window: the answer is cut off
    /// as with `max_tokens` (issue #584).
    #[test]
    fn the_end_of_the_context_window_counts_as_cut_off() {
        let mut state = StreamState::default();
        let chunks = feed(
            &mut state,
            &[
                json!({"type": "message_delta", "delta":
                    {"stop_reason": "model_context_window_exceeded"}, "usage": {"output_tokens": 3}}),
                json!({"type": "message_stop"}),
            ],
        );
        let last = chunks.into_iter().next_back().unwrap();
        assert!(last.unwrap().unwrap().truncated);
    }

    /// `stop_reason: "max_tokens"` meldet der Schluss-Chunk als abgeschnitten;
    /// ein reguläres Ende nicht.
    #[test]
    fn max_tokens_meldet_abgeschnitten() {
        for (grund, erwartet) in [("max_tokens", true), ("end_turn", false)] {
            let mut state = StreamState::default();
            let out = feed(
                &mut state,
                &[
                    json!({"type": "message_delta", "delta": {"stop_reason": grund}, "usage": {"output_tokens": 5}}),
                    json!({"type": "message_stop"}),
                ],
            );
            let schluss = out[1].as_ref().unwrap().as_ref().unwrap();
            assert_eq!(schluss.truncated, erwartet, "{grund}");
        }
    }

    /// Ende-zu-Ende gegen einen lokalen Pseudo-Server: Header und Body gehen
    /// richtig hinaus, die SSE-Zeilen kommen als Chunks zurück.
    #[test]
    fn stream_gegen_lokalen_server() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            // Kopf lesen, dann den Body laut Content-Length.
            let (kopf, rest) = loop {
                let n = sock.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_string();
                if let Some(pos) = text.find("\r\n\r\n") {
                    break (text[..pos].to_string(), req[pos + 4..].to_vec());
                }
            };
            let len: usize = kopf
                .lines()
                .find_map(|l| {
                    l.to_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap();
            let mut body = rest;
            while body.len() < len {
                let n = sock.read(&mut buf).unwrap();
                body.extend_from_slice(&buf[..n]);
            }
            let sse = [
                r#"{"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}"#,
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hallo"}}"#,
                r#"{"type":"content_block_stop","index":0}"#,
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#,
                r#"{"type":"message_stop"}"#,
            ]
            .iter()
            .map(|d| format!("event: x\ndata: {d}\n\n"))
            .collect::<String>();
            write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}",
                sse.len()
            )
            .unwrap();
            (kopf, String::from_utf8(body).unwrap())
        });
        let llm = AnthropicLlm::new("geheim", "claude-opus-5")
            .with_base_url(&format!("http://127.0.0.1:{port}"));
        let chunks: Vec<Chunk> = llm
            .stream(&[json!({"role": "user", "content": "hi"})], None)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let (kopf, body) = server.join().unwrap();
        let kopf = kopf.to_lowercase();
        assert!(kopf.starts_with("post /v1/messages"));
        assert!(kopf.contains("x-api-key: geheim"));
        assert!(kopf.contains("anthropic-version: 2023-06-01"));
        assert!(kopf.contains(BETA_THINKING_BINDING));
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["content"][0]["text"], "hi");
        assert_eq!(chunks[0].delta.content.as_deref(), Some("Hallo"));
        assert_eq!(chunks[1].usage.unwrap().output_tokens, 3);
    }

    /// Denken nur, wo das Modell es kann; Beta-Kopf und `block_binding` gehen
    /// nur zusammen hinaus (ohne Kopf lehnt die API das Feld ab).
    #[test]
    fn request_body_passt_zum_modell() {
        let tools = vec![
            json!({"type": "function", "function": {"name": "x", "description": "d", "parameters": {"type": "object"}}}),
        ];
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let opus = AnthropicLlm::new("k", "claude-opus-5").with_effort("high");
        let b = opus.body(&msgs, Some(&tools), true);
        assert_eq!(b["thinking"]["type"], "adaptive");
        assert_eq!(b["output_config"]["effort"], "high");
        assert_eq!(b["tools"][0]["input_schema"], json!({"type": "object"}));
        assert_eq!(b["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(b["max_tokens"], MAX_TOKENS_STREAM);
        let haiku = AnthropicLlm::new("k", "claude-haiku-4-5");
        assert!(haiku.body(&msgs, None, false).get("thinking").is_none());
        assert_eq!(
            AnthropicLlm::new("k", "m")
                .with_base_url("http://proxy:8080/")
                .url,
            "http://proxy:8080/v1/messages"
        );
    }

    /// `--schema`: das Format landet NEBEN einem gesetzten `effort` im selben
    /// `output_config` — keins darf das andere überschreiben.
    #[test]
    fn output_schema_und_effort_teilen_sich_output_config() {
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let schema = json!({"type": "object", "properties": {}, "additionalProperties": false});
        let llm = AnthropicLlm::new("k", "claude-opus-5")
            .with_effort("low")
            .with_output_schema(schema.clone());
        let b = llm.body(&msgs, None, true);
        assert_eq!(b["output_config"]["effort"], "low");
        assert_eq!(b["output_config"]["format"]["type"], "json_schema");
        assert_eq!(b["output_config"]["format"]["schema"], schema);
        // Ohne beides kein leeres `output_config`.
        let b = AnthropicLlm::new("k", "claude-opus-5").body(&msgs, None, true);
        assert!(b.get("output_config").is_none());
    }

    /// Ein unlesbarer `data:`-Payload bricht den Stream ab, statt still
    /// übersprungen zu werden — auch vor einem sauberen `message_stop`.
    #[test]
    fn unreadable_stream_event_is_error() {
        let sse = [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}"#,
            "{kaputt",
            r#"{"type":"message_stop"}"#,
        ]
        .iter()
        .map(|d| format!("event: content_block_delta\ndata: {d}\n\n"))
        .collect::<String>();
        let (root, server) = crate::llm::test_server::serve_once("text/event-stream", sse);
        let llm =
            AnthropicLlm::new("k", "claude-opus-5").with_base_url(root.trim_end_matches("/v1"));
        let out: Vec<_> = llm
            .stream(&[json!({"role": "user", "content": "hi"})], None)
            .unwrap()
            .collect();
        server.join().unwrap();
        assert_eq!(out.len(), 1);
        let err = out[0].as_ref().unwrap_err();
        assert!(err.contains("kein gültiges JSON"), "{err}");
    }

    /// One streamed answer: a thinking block with `signature`, then `text`.
    fn thinking_answer(signature: &str, text: &str) -> Vec<Value> {
        vec![
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": signature}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "text_delta", "text": text}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_stop"}),
        ]
    }

    /// A local server that answers each request with one streamed answer.
    fn stream_server(
        answers: &[(&str, &str)],
    ) -> (AnthropicLlm, std::thread::JoinHandle<Vec<(String, Value)>>) {
        let replies = answers
            .iter()
            .map(|(signature, text)| {
                let sse = thinking_answer(signature, text)
                    .iter()
                    .map(|ev| format!("event: x\ndata: {ev}\n\n"))
                    .collect::<String>();
                (200, "text/event-stream", sse)
            })
            .collect();
        let (root, server) = crate::llm::test_server::serve(replies);
        let llm =
            AnthropicLlm::new("k", "claude-opus-5").with_base_url(root.trim_end_matches("/v1"));
        (llm, server)
    }

    /// Asks `llm` through `stream()` and drains the answer.
    fn stream_answer(llm: &AnthropicLlm, messages: &[Value]) {
        for chunk in llm.stream(messages, None).unwrap() {
            chunk.unwrap();
        }
    }

    /// Two turns with the same text-only answer each go out with their own
    /// thinking blocks; a text-only key let the later turn overwrite the
    /// earlier. Through `stream()`, so the key it remembers under is the one
    /// production code computes.
    #[test]
    fn identical_answers_replay_their_own_thinking() {
        let (llm, server) = stream_server(&[("SIG0", "Done."), ("SIG1", "Done.")]);
        let mut history = vec![json!({"role": "user", "content": "a"})];
        stream_answer(&llm, &history);
        history.push(json!({"role": "assistant", "content": "Done."}));
        history.push(json!({"role": "user", "content": "b"}));
        stream_answer(&llm, &history);
        history.push(json!({"role": "assistant", "content": "Done."}));
        history.push(json!({"role": "user", "content": "c"}));
        assert_eq!(server.join().unwrap().len(), 2);

        let (_, out) = convert_messages(&history, &llm.replay.lock().unwrap());
        assert_eq!(out[1]["content"][0]["signature"], "SIG0");
        assert_eq!(out[3]["content"][0]["signature"], "SIG1");
        assert_eq!(out[3]["content"][1]["text"], "Done.");
    }

    /// Two sub-agents share one LLM and both answer "Done." in their first
    /// turn: each history gets its own thinking blocks back.
    #[test]
    fn sub_agents_sharing_one_llm_keep_their_own_thinking() {
        let (llm, server) = stream_server(&[("SIG_A", "Done."), ("SIG_B", "Done.")]);
        let task_a = vec![json!({"role": "user", "content": "task a"})];
        let task_b = vec![json!({"role": "user", "content": "task b"})];
        stream_answer(&llm, &task_a);
        stream_answer(&llm, &task_b);
        server.join().unwrap();

        for (mut history, signature) in [(task_a, "SIG_A"), (task_b, "SIG_B")] {
            history.push(json!({"role": "assistant", "content": "Done."}));
            history.push(json!({"role": "user", "content": "next"}));
            let (_, out) = convert_messages(&history, &llm.replay.lock().unwrap());
            assert_eq!(out[1]["content"][0]["signature"], signature);
        }
    }

    /// Compaction drops the first of two identical answers. The retained one
    /// now stands behind another prefix: it goes out rebuilt from the history,
    /// never with the removed answer's thinking blocks.
    #[test]
    fn compaction_misses_instead_of_borrowing_thinking() {
        let (llm, server) = stream_server(&[("SIG0", "Done."), ("SIG1", "Done.")]);
        let mut history = vec![json!({"role": "user", "content": "a"})];
        stream_answer(&llm, &history);
        history.push(json!({"role": "assistant", "content": "Done."}));
        history.push(json!({"role": "user", "content": "b"}));
        stream_answer(&llm, &history);
        server.join().unwrap();

        let compacted = vec![
            json!({"role": "system", "content": "summary"}),
            json!({"role": "user", "content": "b"}),
            json!({"role": "assistant", "content": "Done."}),
            json!({"role": "user", "content": "c"}),
        ];
        let (_, out) = convert_messages(&compacted, &llm.replay.lock().unwrap());
        assert_eq!(out[1]["role"], "assistant");
        assert_eq!(out[1]["content"][0]["type"], "text", "{}", out[1]);
        assert_eq!(out[1]["content"].as_array().unwrap().len(), 1);
    }

    /// `complete` retries a transient status like the stream path and keys the
    /// remembered answer by the conversation before it: the earlier identical
    /// answer is not given its thinking blocks.
    #[test]
    fn complete_retries_transient_status_and_remembers_its_answer() {
        let reply = json!({"stop_reason": "end_turn", "content": [
            {"type": "thinking", "thinking": "", "signature": "SIG"},
            {"type": "text", "text": "Done."},
        ]});
        let (root, server) = crate::llm::test_server::serve(vec![
            (503, "application/json", "{}".to_string()),
            (200, "application/json", reply.to_string()),
        ]);
        let llm =
            AnthropicLlm::new("k", "claude-opus-5").with_base_url(root.trim_end_matches("/v1"));
        let mut history = vec![
            json!({"role": "user", "content": "a"}),
            json!({"role": "assistant", "content": "Done."}),
            json!({"role": "user", "content": "b"}),
        ];
        let answer = llm.complete(&history, None).unwrap();
        assert_eq!(answer.content.as_deref(), Some("Done."));
        // Success needs the second reply: the first attempt got the 503.
        assert_eq!(server.join().unwrap().len(), 2);

        history.push(json!({"role": "assistant", "content": "Done."}));
        let (_, out) = convert_messages(&history, &llm.replay.lock().unwrap());
        assert_eq!(
            out[1]["content"][0]["type"], "text",
            "earlier answer rebuilt"
        );
        assert_eq!(out[3]["content"][0]["signature"], "SIG");
    }

    /// `complete_with_usage` counts the prompt like the stream: uncached rest
    /// plus cache writes plus cache reads.
    #[test]
    fn complete_with_usage_reads_usage_like_the_stream() {
        let reply = json!({"stop_reason": "end_turn",
            "content": [{"type": "text", "text": "Done."}],
            "usage": {"input_tokens": 20, "cache_creation_input_tokens": 5,
                      "cache_read_input_tokens": 100, "output_tokens": 42}});
        let (root, server) =
            crate::llm::test_server::serve(vec![(200, "application/json", reply.to_string())]);
        let llm =
            AnthropicLlm::new("k", "claude-opus-5").with_base_url(root.trim_end_matches("/v1"));
        let (answer, usage) =
            llm.complete_with_usage(&[json!({"role": "user", "content": "a"})], None);
        let answer = answer.unwrap();
        server.join().unwrap();
        assert_eq!(answer.content.as_deref(), Some("Done."));
        assert_eq!(
            usage,
            Some(Usage {
                input_tokens: 125,
                output_tokens: 42,
                cached_input_tokens: 100,
            })
        );
    }

    #[test]
    fn complete_fails_for_a_reply_cut_off_at_the_limit() {
        for reason in ["max_tokens", "model_context_window_exceeded"] {
            let reply = json!({"stop_reason": reason,
                "content": [{"type": "text", "text": "The user decided to"}],
                "usage": {"input_tokens": 9, "output_tokens": 4}});
            let (root, server) =
                crate::llm::test_server::serve(vec![(200, "application/json", reply.to_string())]);
            let llm =
                AnthropicLlm::new("k", "claude-opus-5").with_base_url(root.trim_end_matches("/v1"));
            let (answer, usage) =
                llm.complete_with_usage(&[json!({"role": "user", "content": "a"})], None);
            server.join().unwrap();
            assert!(answer.unwrap_err().contains("cut off"));
            assert_eq!(usage.map(|u| u.input_tokens), Some(9));
        }
    }

    /// A refusal is an error, but its usage still comes back.
    #[test]
    fn complete_with_usage_keeps_usage_of_a_refusal() {
        let reply = json!({"stop_reason": "refusal", "stop_details": {"category": "cyber"},
            "content": [], "usage": {"input_tokens": 9, "output_tokens": 0}});
        let (root, server) =
            crate::llm::test_server::serve(vec![(200, "application/json", reply.to_string())]);
        let llm =
            AnthropicLlm::new("k", "claude-opus-5").with_base_url(root.trim_end_matches("/v1"));
        let (answer, usage) =
            llm.complete_with_usage(&[json!({"role": "user", "content": "a"})], None);
        server.join().unwrap();
        assert!(answer.is_err());
        assert_eq!(usage.map(|u| u.input_tokens), Some(9));
    }

    /// A final status (400) is not retried in `complete` either.
    #[test]
    fn complete_does_not_retry_bad_request() {
        let (root, server) = crate::llm::test_server::serve(vec![(
            400,
            "application/json",
            r#"{"error":{"type":"invalid_request_error"}}"#.to_string(),
        )]);
        let llm =
            AnthropicLlm::new("k", "claude-opus-5").with_base_url(root.trim_end_matches("/v1"));
        let err = llm
            .complete(&[json!({"role": "user", "content": "a"})], None)
            .unwrap_err();
        // A retry would have ended with a connect error: the server is gone.
        assert!(err.starts_with("HTTP 400"), "{err}");
        server.join().unwrap();
    }

    /// `thinking_delta` is shown as a thinking chunk (an empty one is not) and
    /// still kept in the block that goes back on the next request.
    #[test]
    fn thinking_delta_is_shown_and_kept_for_replay() {
        let mut state = StreamState {
            show_thinking: true,
            ..StreamState::default()
        };
        let out = feed(
            &mut state,
            &[
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "Let me "}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": ""}}),
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "check."}}),
            ],
        );
        let shown: Vec<String> = out
            .into_iter()
            .filter_map(|r| r.unwrap())
            .map(|c| {
                assert!(c.delta.content.is_none() && c.delta.tool_calls.is_empty());
                c.delta.thinking.unwrap()
            })
            .collect();
        assert_eq!(shown, ["Let me ", "check."]);
        assert_eq!(state.blocks[0]["thinking"], "Let me check.");
    }

    /// The same stream can come from a proxy regardless of the model. Only
    /// requested summaries are visible and signatures stay in the adapter.
    #[test]
    fn stream_only_exposes_requested_thinking() {
        let mut events = thinking_answer("signature", "Answer");
        events.insert(
            1,
            json!({"type": "content_block_delta", "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "Summary"}}),
        );
        events.insert(
            7,
            json!({"type": "content_block_start", "index": 2,
            "content_block": {"type": "redacted_thinking", "data": "opaque"}}),
        );
        events.insert(8, json!({"type": "content_block_stop", "index": 2}));
        for (model, expected) in [
            ("claude-opus-5", Some("Summary")),
            ("claude-haiku-4-5", None),
        ] {
            let sse = events.iter().map(|ev| format!("data: {ev}\n\n")).collect();
            let (root, server) = crate::llm::test_server::serve_once("text/event-stream", sse);
            let llm = AnthropicLlm::new("k", model).with_base_url(root.trim_end_matches("/v1"));
            let chunks = llm
                .stream(&[json!({"role": "user", "content": "hi"})], None)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            let (_, request) = server.join().unwrap();
            assert_eq!(chunks[0].delta.thinking.as_deref(), expected);
            assert_eq!(chunks.len(), 2 + usize::from(expected.is_some()));
            assert_eq!(
                chunks[chunks.len() - 2].delta.content.as_deref(),
                Some("Answer")
            );
            assert_eq!(
                request["thinking"]["display"].as_str(),
                expected.map(|_| "summarized")
            );
        }
    }

    #[test]
    fn image_blocks_keep_order_and_distinguish_replay_prefixes() {
        let mut messages = [json!({"role":"user","content":[
            {"type":"text","text":"inspect"},
            {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,/9j/"}}
        ]})];
        let (_, wire) = convert_messages(&messages, &HashMap::new());
        let parts = &wire[0]["content"];
        assert_eq!(parts[0]["text"], "inspect");
        assert_eq!(parts[1]["type"], "image");
        assert_eq!(
            parts[1]["source"],
            json!({"type":"base64","media_type":"image/jpeg","data":"/9j/"})
        );
        assert_eq!(parts[1]["cache_control"]["type"], "ephemeral");
        let prefix = prefix_hash(&messages);
        messages[0]["content"][1]["image_url"]["url"] = json!("data:image/jpeg;base64,/9j/AA==");
        assert_ne!(prefix, prefix_hash(&messages));
    }
}
