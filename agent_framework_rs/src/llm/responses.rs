//! OpenAI Responses API (`POST …/v1/responses`) als zweites Leitungsformat
//! des OpenAI-Pfads (`OPENAI_WIRE_API=responses` / `--wire-api responses`).
//!
//! Warum: manche Reasoning-Modelle nehmen Function-Tools zusammen mit einer
//! Denktiefe nur über `/v1/responses` an; `/v1/chat/completions` antwortet mit
//! HTTP 400 („Function tools with reasoning_effort are not supported … use
//! /v1/responses"). Der Agent-Loop spricht weiter das Chat-Format; dieser
//! Adapter übersetzt nur an der Leitung, wie der Anthropic-Adapter.
//!
//! Festlegungen:
//! - **`store: false` immer.** Die Responses API soll Anfrage und Antwort
//!   nicht als Zustand ablegen (was Anbieter und Konto darüber hinaus
//!   aufbewahren oder protokollieren, liegt außerhalb von agentkit). Folge:
//!   kein `previous_response_id`, jeder Request trägt den ganzen Verlauf —
//!   genau wie beim Chat-Format.
//! - **Führende `system`-Nachrichten → `instructions`.** Eine spätere
//!   (Zusammenfassung mitten im Verlauf) bleibt an ihrer Stelle, als
//!   `developer`-Nachricht — so ändert sich die Reihenfolge nicht. Eine
//!   ausdrückliche `developer`-Nachricht bleibt immer an ihrer Stelle.
//! - **Reasoning-Items werden verworfen.** Mit `store: false` könnten sie nur
//!   verschlüsselt (`include: ["reasoning.encrypted_content"]`) zurückgehen;
//!   der Verlauf im Chat-Format hat dafür keinen Platz, und ein Merkspeicher wie
//!   beim Anthropic-Adapter wäre neuer Zustand ohne gemessenen Nutzen. Das
//!   Modell denkt deshalb je Schritt neu; die Tool-Ergebnisse sieht es weiter.
//! - **Tools ohne `strict`.** Strikte Schemas verlangten `required` für jedes
//!   Feld und `additionalProperties: false` — die Werkzeug-Schemas erfüllen das
//!   nicht, also ausdrücklich `strict: false`.
//! - **Ablehnungen (`refusal`) sind Text**, im Stream wie ohne: der Nutzer
//!   sieht die Begründung des Modells als Antwort.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::openai::{error_in_stream, CONTENT_FILTER_ERROR};
use super::{text_of, Chunk, ChunkStream, Message, Usage};

/// Request-Body der Responses API aus Verlauf und Tools im Chat-Format.
/// `effort` = `reasoning.effort` (auch `"none"`), `response_format` = das
/// Chat-`response_format`, wird zu `text.format`.
pub(super) fn body(
    model: &str,
    messages: &[Value],
    tools: Option<&[Value]>,
    effort: Option<&str>,
    response_format: Option<&Value>,
    stream: bool,
) -> Value {
    let (instructions, input) = convert_messages(messages);
    let mut body = json!({
        "model": model,
        "store": false,
    });
    // Verschoben statt über `json!` kopiert — der Verlauf ist der große Teil.
    body["input"] = Value::Array(input);
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions);
    }
    if let Some(t) = tools {
        body["tools"] = Value::Array(t.iter().map(convert_tool).collect());
        body["tool_choice"] = json!("auto");
    }
    if let Some(effort) = effort {
        body["reasoning"] = json!({"effort": effort});
    }
    if let Some(fmt) = response_format {
        body["text"] = json!({"format": convert_format(fmt)});
    }
    if stream {
        body["stream"] = json!(true);
    }
    body
}

/// Chat-Tool `{"type":"function","function":{…}}` → flaches Responses-Tool.
/// Ohne Beschreibung fehlt das Feld ganz (statt `null`).
fn convert_tool(t: &Value) -> Value {
    let f = &t["function"];
    let mut out = Map::new();
    out.insert("type".into(), json!("function"));
    out.insert("name".into(), f["name"].clone());
    if !f["description"].is_null() {
        out.insert("description".into(), f["description"].clone());
    }
    let parameters = if f["parameters"].is_object() {
        f["parameters"].clone()
    } else {
        json!({"type": "object", "properties": {}})
    };
    out.insert("parameters".into(), parameters);
    out.insert("strict".into(), json!(false));
    Value::Object(out)
}

/// Chat-`response_format` → `text.format`: `json_schema` trägt Name, Schema
/// und `strict` dort flach statt unter `json_schema`; `json_object` bleibt.
fn convert_format(fmt: &Value) -> Value {
    if fmt["type"] == "json_schema" {
        let mut out = fmt["json_schema"].clone();
        out["type"] = json!("json_schema");
        out
    } else {
        fmt.clone()
    }
}

/// Inhalt einer User-Nachricht: ein String bleibt ein String; Teile werden
/// übersetzt (`text` → `input_text`, `image_url` → `input_image`). Unbekannte
/// Teile gehen unverändert mit — dann nennt die API sie, statt dass sie still
/// verschwinden.
fn user_content(m: &Value) -> Value {
    let Value::Array(parts) = &m["content"] else {
        return json!(text_of(m));
    };
    let parts = parts
        .iter()
        .map(|p| match p["type"].as_str() {
            Some("text") => json!({"type": "input_text", "text": p["text"]}),
            Some("image_url") => {
                let bild = &p["image_url"];
                let mut out = json!({
                    "type": "input_image",
                    "image_url": bild["url"].as_str().or(bild.as_str()),
                });
                if let Some(detail) = bild["detail"].as_str() {
                    out["detail"] = json!(detail);
                }
                out
            }
            _ => p.clone(),
        })
        .collect();
    Value::Array(parts)
}

/// Verlauf (Chat-Format) → `(instructions, input)`.
fn convert_messages(messages: &[Value]) -> (String, Vec<Value>) {
    let mut system: Vec<String> = Vec::new();
    let mut input: Vec<Value> = Vec::new();
    // Nicht `input.is_empty()`: eine leere User-Nachricht am Anfang erzeugt
    // trotzdem ein Item, und erst danach kommende System-Nachrichten gehören
    // an ihre Stelle im Verlauf.
    let mut seen_non_system = false;
    for m in messages {
        let role = m["role"].as_str().unwrap_or("");
        if role != "system" {
            seen_non_system = true;
        }
        match role {
            "system" => {
                let t = text_of(m);
                if t.is_empty() {
                    continue;
                }
                if seen_non_system {
                    input.push(json!({"role": "developer", "content": t}));
                } else {
                    system.push(t);
                }
            }
            "developer" => {
                let t = text_of(m);
                if !t.is_empty() {
                    input.push(json!({"role": "developer", "content": t}));
                }
            }
            "user" => input.push(json!({"role": "user", "content": user_content(m)})),
            "assistant" => {
                let t = text_of(m);
                if !t.is_empty() {
                    input.push(json!({"role": "assistant", "content": t}));
                }
                for tc in m["tool_calls"].as_array().into_iter().flatten() {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": tc["id"],
                        "name": tc["function"]["name"],
                        "arguments": tc["function"]["arguments"].as_str().unwrap_or("{}"),
                    }));
                }
            }
            "tool" => input.push(json!({
                "type": "function_call_output",
                "call_id": m["tool_call_id"],
                "output": text_of(m),
            })),
            _ => {}
        }
    }
    (system.join("\n\n"), input)
}

/// Antwort ohne Streaming → [`Message`] (Text + Tool-Aufrufe im Chat-Format).
/// Reasoning-Items fallen weg (siehe Moduldoku). Wie im Stream: Ablehnungen
/// sind Text, der Inhaltsfilter ist ein Fehler. Eine an der Ausgabegrenze
/// abgeschnittene Antwort (`max_output_tokens`) kommt als Text zurück —
/// [`Message`] hat kein Feld dafür, und Chat Completions verfährt ebenso.
pub(super) fn message(v: &Value) -> Result<Message, String> {
    if !v["error"].is_null() {
        return Err(error_in_stream(&v["error"]));
    }
    if v["incomplete_details"]["reason"] == "content_filter" {
        return Err(CONTENT_FILTER_ERROR.to_string());
    }
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for item in v["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    match part["type"].as_str() {
                        Some("output_text") => text.push_str(part["text"].as_str().unwrap_or("")),
                        Some("refusal") => text.push_str(part["refusal"].as_str().unwrap_or("")),
                        _ => {}
                    }
                }
            }
            Some("function_call") => tool_calls.push(json!({
                "id": item["call_id"],
                "type": "function",
                "function": {"name": item["name"], "arguments": item["arguments"]},
            })),
            _ => {}
        }
    }
    Ok(Message {
        content: Some(text),
        tool_calls,
    })
}

/// Verbrauch aus `response.usage`. `None`, wenn er fehlt.
fn parse_usage(u: &Value) -> Option<Usage> {
    Some(Usage {
        input_tokens: u["input_tokens"].as_u64()?,
        output_tokens: u["output_tokens"].as_u64().unwrap_or(0),
        cached_input_tokens: u["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
    })
}

/// Die Felder eines SSE-Ereignisses, die der Adapter liest. Bewusst kein
/// `Value`: `response.created`/`.completed` und `output_item.done` tragen die
/// ganze Antwort mit, die hier nur übersprungen statt aufgebaut wird.
#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    output_index: usize,
    /// `Value`, nicht `String`: ein Ereignis mit anderem `delta`-Typ soll nicht
    /// das ganze Ereignis unlesbar machen.
    #[serde(default)]
    delta: Value,
    arguments: Option<String>,
    item: Option<Item>,
    response: Option<ResponseInfo>,
    /// Beim `error`-Ereignis: flach (`code`, `message`) oder als `error`-Objekt.
    code: Option<String>,
    message: Option<String>,
    #[serde(default)]
    error: Value,
}

#[derive(Deserialize)]
struct Item {
    #[serde(rename = "type", default)]
    kind: String,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct ResponseInfo {
    #[serde(default)]
    usage: Value,
    #[serde(default)]
    error: Value,
    #[serde(default)]
    incomplete_details: Value,
}

/// Zustand eines laufenden Responses-Streams. Je Tool-Aufruf (`output_index`)
/// kommen Kopf (ID, Name) und Argumente auf verschiedenen Wegen: im Item
/// (`output_item.added`/`.done`), als Deltas oder nur in `…arguments.done`.
/// Gemeldet wird jedes Stück genau einmal.
#[derive(Default)]
struct StreamState {
    /// Kopf schon gemeldet.
    head_sent: HashSet<usize>,
    /// Argumente laufen als Deltas ein (mindestens ein nicht-leeres).
    args_streaming: HashSet<usize>,
    /// Argumente vollständig gemeldet — spätere Deltas oder Wiederholungen fallen weg.
    args_complete: HashSet<usize>,
    /// Fehler, der nach dem Verbrauchs-Chunk kommt: so zählt `--usage-file`
    /// auch einen am Ende abgelehnten Aufruf.
    pending_error: Option<String>,
    finished: bool,
}

impl StreamState {
    /// Ein SSE-Ereignis verarbeiten. `Ok(Some)` = ein Chunk für den Loop. Der
    /// `index` der Tool-Fragmente ist der `output_index` des Items
    /// (Reasoning-Items belegen Indizes dazwischen, das stört die Sortierung nicht).
    fn handle(&mut self, ev: Event) -> Result<Option<Chunk>, String> {
        let index = ev.output_index;
        match ev.kind.as_str() {
            "response.output_text.delta" | "response.refusal.delta" => {
                Ok(ev.delta.as_str().map(Chunk::text))
            }
            "response.output_item.added" | "response.output_item.done" => {
                let Some(item) = ev.item.filter(|i| i.kind == "function_call") else {
                    return Ok(None);
                };
                Ok(self.item_chunk(index, &item))
            }
            "response.function_call_arguments.delta" => {
                let delta = ev.delta.as_str().filter(|d| !d.is_empty());
                let Some(delta) = delta.filter(|_| !self.args_complete.contains(&index)) else {
                    return Ok(None);
                };
                self.args_streaming.insert(index);
                Ok(Some(Chunk::tool_delta(index, None, None, Some(delta))))
            }
            "response.function_call_arguments.done" => {
                // Kamen Deltas, sind die Argumente damit vollständig.
                let neu = !self.args_streaming.contains(&index);
                if !self.args_complete.insert(index) || !neu {
                    return Ok(None);
                }
                Ok(Some(Chunk::tool_delta(
                    index,
                    None,
                    None,
                    ev.arguments.as_deref(),
                )))
            }
            "response.completed" => {
                self.finished = true;
                let usage = ev.response.and_then(|r| parse_usage(&r.usage));
                Ok(Some(Chunk {
                    usage,
                    ..Chunk::default()
                }))
            }
            "response.incomplete" => {
                self.finished = true;
                let r = ev.response.ok_or("response.incomplete ohne response")?;
                let usage = parse_usage(&r.usage);
                if r.incomplete_details["reason"] == "content_filter" {
                    return self.error_after(usage, CONTENT_FILTER_ERROR.to_string());
                }
                Ok(Some(Chunk {
                    usage,
                    truncated: true,
                    ..Chunk::default()
                }))
            }
            "response.failed" => {
                self.finished = true;
                let r = ev.response.ok_or("response.failed ohne response")?;
                self.error_after(parse_usage(&r.usage), error_in_stream(&r.error))
            }
            "error" => {
                self.finished = true;
                let error = if ev.error.is_object() {
                    ev.error
                } else {
                    json!({"code": ev.code, "message": ev.message})
                };
                Err(error_in_stream(&error))
            }
            _ => Ok(None),
        }
    }

    /// Kopf und, falls noch nicht da, vollständige Argumente aus einem
    /// `function_call`-Item. `None`, wenn das Item nichts Neues trägt.
    fn item_chunk(&mut self, index: usize, item: &Item) -> Option<Chunk> {
        let head = self.head_sent.insert(index);
        let args = item
            .arguments
            .as_deref()
            .filter(|a| !a.is_empty())
            .filter(|_| !self.args_streaming.contains(&index))
            .filter(|_| self.args_complete.insert(index));
        if !head && args.is_none() {
            return None;
        }
        let (id, name) = if head {
            (item.call_id.as_deref(), item.name.as_deref())
        } else {
            (None, None)
        };
        Some(Chunk::tool_delta(index, id, name, args))
    }

    /// Ein Endfehler; trägt das Ereignis Verbrauch, kommt der zuerst.
    fn error_after(
        &mut self,
        usage: Option<Usage>,
        error: String,
    ) -> Result<Option<Chunk>, String> {
        let Some(usage) = usage else {
            return Err(error);
        };
        self.pending_error = Some(error);
        Ok(Some(Chunk {
            usage: Some(usage),
            ..Chunk::default()
        }))
    }
}

/// Die SSE-Zeilen eines Responses-Streams → Chunks. Der Typ steht im JSON,
/// die `event:`-Zeilen sind entbehrlich. Endet der Strom ohne
/// `response.completed`/`.incomplete`, war er abgeschnitten — ein Fehler.
pub(super) fn sse_chunks(
    mut lines: impl Iterator<Item = std::io::Result<String>> + Send + 'static,
) -> ChunkStream {
    let mut state = StreamState::default();
    Box::new(std::iter::from_fn(move || loop {
        if let Some(e) = state.pending_error.take() {
            return Some(Err(e));
        }
        if state.finished {
            return None;
        }
        match lines.next() {
            Some(Ok(line)) => {
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let Ok(ev) = serde_json::from_str::<Event>(payload.trim()) else {
                    continue;
                };
                match state.handle(ev) {
                    Ok(Some(chunk)) => return Some(Ok(chunk)),
                    Ok(None) => continue,
                    Err(e) => return Some(Err(e)),
                }
            }
            Some(Err(e)) => {
                state.finished = true;
                return Some(Err(format!("Stream-Lesefehler: {e}")));
            }
            None => {
                state.finished = true;
                return Some(Err(
                    "Stream endete ohne 'response.completed' — abgeschnitten".to_string(),
                ));
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::ToolCallDelta;

    fn tool(name: &str) -> Value {
        json!({"type": "function", "function": {
            "name": name, "description": "d",
            "parameters": {"type": "object", "properties": {"pfad": {"type": "string"}}},
        }})
    }

    /// Ein synthetischer Verlauf mit einer Tool-Runde.
    fn verlauf() -> Vec<Value> {
        vec![
            json!({"role": "system", "content": "Sei knapp."}),
            json!({"role": "user", "content": "Lies a.txt"}),
            json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": "call_1", "type": "function",
                "function": {"name": "read_file", "arguments": "{\"pfad\":\"a.txt\"}"},
            }]}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "hallo"}),
            json!({"role": "system", "content": "Zusammenfassung"}),
            json!({"role": "assistant", "content": "Fertig."}),
        ]
    }

    #[test]
    fn request_hat_store_false_flache_tools_und_reasoning() {
        let tools = [tool("read_file")];
        let b = body("m", &verlauf(), Some(&tools), Some("high"), None, true);
        assert_eq!(b["store"], false);
        assert_eq!(b["model"], "m");
        assert_eq!(b["stream"], true);
        assert_eq!(b["reasoning"], json!({"effort": "high"}));
        assert!(b.get("reasoning_effort").is_none() && b.get("messages").is_none());
        assert_eq!(
            b["tools"][0],
            json!({"type": "function", "name": "read_file", "description": "d",
                   "parameters": {"type": "object", "properties": {"pfad": {"type": "string"}}},
                   "strict": false})
        );
        assert_eq!(b["tool_choice"], "auto");
        // Auch ohne Tools, ohne Stream, ohne Denktiefe: nie gespeichert.
        let b = body("m", &[], None, None, None, false);
        assert_eq!(b["store"], false);
        assert!(b.get("tools").is_none() && b.get("reasoning").is_none());
        assert!(b.get("stream").is_none() && b.get("instructions").is_none());
    }

    #[test]
    fn verlauf_wird_zu_instructions_und_input_items() {
        let b = body("m", &verlauf(), None, None, None, false);
        assert_eq!(b["instructions"], "Sei knapp.");
        assert_eq!(
            b["input"],
            json!([
                {"role": "user", "content": "Lies a.txt"},
                {"type": "function_call", "call_id": "call_1", "name": "read_file",
                 "arguments": "{\"pfad\":\"a.txt\"}"},
                {"type": "function_call_output", "call_id": "call_1", "output": "hallo"},
                {"role": "developer", "content": "Zusammenfassung"},
                {"role": "assistant", "content": "Fertig."},
            ])
        );
    }

    #[test]
    fn response_format_wird_zu_text_format() {
        let fmt = crate::schema::openai_response_format(&json!({"type": "object"}));
        let b = body("m", &[], None, None, Some(&fmt), false);
        assert_eq!(
            b["text"]["format"],
            json!({"type": "json_schema", "name": "antwort", "strict": true,
                   "schema": {"type": "object"}})
        );
        let b = body(
            "m",
            &[],
            None,
            None,
            Some(&json!({"type": "json_object"})),
            false,
        );
        assert_eq!(b["text"]["format"], json!({"type": "json_object"}));
    }

    /// Antwort ohne Streaming: Text + Tool-Aufruf im Chat-Format; das
    /// Reasoning-Item fällt weg. Hin und zurück ergibt denselben Input.
    #[test]
    fn complete_antwort_und_function_call_rundreise() {
        let v = json!({"output": [
            {"type": "reasoning", "id": "rs_1", "summary": []},
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "Ich lese."}]},
            {"type": "function_call", "call_id": "call_9", "name": "read_file",
             "arguments": "{\"pfad\":\"b.txt\"}"},
        ]});
        let m = message(&v).unwrap();
        assert_eq!(m.content.as_deref(), Some("Ich lese."));
        assert_eq!(
            m.tool_calls,
            vec![json!({"id": "call_9", "type": "function",
                        "function": {"name": "read_file", "arguments": "{\"pfad\":\"b.txt\"}"}})]
        );
        let verlauf = vec![
            json!({"role": "assistant", "content": m.content, "tool_calls": m.tool_calls}),
            json!({"role": "tool", "tool_call_id": "call_9", "content": "inhalt"}),
        ];
        let b = body("m", &verlauf, None, None, None, false);
        assert_eq!(
            b["input"],
            json!([
                {"role": "assistant", "content": "Ich lese."},
                {"type": "function_call", "call_id": "call_9", "name": "read_file",
                 "arguments": "{\"pfad\":\"b.txt\"}"},
                {"type": "function_call_output", "call_id": "call_9", "output": "inhalt"},
            ])
        );
        assert!(!b.to_string().contains("reasoning"));
        assert!(message(&json!({"error": {"code": "server_error", "message": "x"}})).is_err());
    }

    fn chunks_aus(events: &[Value]) -> Vec<Result<Chunk, String>> {
        let mut lines: Vec<std::io::Result<String>> = Vec::new();
        for ev in events {
            lines.push(Ok(format!("event: {}", ev["type"].as_str().unwrap())));
            lines.push(Ok(format!("data: {ev}")));
            lines.push(Ok(String::new()));
        }
        sse_chunks(lines.into_iter()).collect()
    }

    /// Text, ein Tool-Aufruf mit geteilten Argumenten und der Verbrauch samt
    /// Cache-Anteil — dieselben providerneutralen Chunks wie beim Chat-Format.
    #[test]
    fn stream_text_tool_aufruf_und_verbrauch() {
        let out = chunks_aus(&[
            json!({"type": "response.created", "response": {}}),
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "reasoning", "id": "rs_1"}}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "Ich "}),
            json!({"type": "response.output_text.delta", "output_index": 1, "delta": "lese."}),
            json!({"type": "response.output_item.added", "output_index": 2,
                   "item": {"type": "function_call", "call_id": "call_1", "name": "read_file",
                            "arguments": ""}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 2,
                   "delta": "{\"pfad\":"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 2,
                   "delta": "\"a.txt\"}"}),
            json!({"type": "response.function_call_arguments.done", "output_index": 2,
                   "arguments": "{\"pfad\":\"a.txt\"}"}),
            json!({"type": "response.completed", "response": {"usage": {
                "input_tokens": 120, "output_tokens": 30,
                "input_tokens_details": {"cached_tokens": 100}}}}),
            json!({"type": "response.output_text.delta", "delta": "nie"}),
        ]);
        let chunks: Vec<Chunk> = out.into_iter().map(Result::unwrap).collect();
        let text: String = chunks
            .iter()
            .filter_map(|c| c.delta.content.clone())
            .collect();
        assert_eq!(text, "Ich lese.");
        let tcs: Vec<&ToolCallDelta> = chunks.iter().flat_map(|c| &c.delta.tool_calls).collect();
        assert!(tcs.iter().all(|t| t.index == 2));
        assert_eq!(tcs[0].id.as_deref(), Some("call_1"));
        assert_eq!(tcs[0].name.as_deref(), Some("read_file"));
        let args: String = tcs.iter().filter_map(|t| t.arguments.clone()).collect();
        assert_eq!(args, "{\"pfad\":\"a.txt\"}");
        assert_eq!(
            chunks.last().unwrap().usage,
            Some(Usage {
                input_tokens: 120,
                output_tokens: 30,
                cached_input_tokens: 100
            })
        );
        assert!(chunks.iter().all(|c| !c.truncated));
    }

    /// Kamen die Argumente nicht als Deltas, trägt `.done` sie.
    #[test]
    fn argumente_nur_in_done() {
        let out = chunks_aus(&[
            json!({"type": "response.output_item.added", "output_index": 0,
                   "item": {"type": "function_call", "call_id": "c", "name": "n"}}),
            json!({"type": "response.function_call_arguments.done", "output_index": 0,
                   "arguments": "{}"}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        assert_eq!(out.len(), 3);
        let c = out[1].as_ref().unwrap();
        assert_eq!(c.delta.tool_calls[0].arguments.as_deref(), Some("{}"));
        assert!(out[2].as_ref().unwrap().usage.is_none());
    }

    #[test]
    fn fehler_ereignisse_und_abriss_sind_fehler() {
        let out = chunks_aus(&[
            json!({"type": "response.output_text.delta", "delta": "Teil"}),
            json!({"type": "response.failed", "response": {"error": {
                "code": "server_error", "message": "kaputt"}}}),
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[1].as_ref().unwrap_err(),
            "Fehler im Stream (server_error): kaputt"
        );

        let out = chunks_aus(&[json!({"type": "error", "code": "rate_limit_exceeded",
                                      "message": "zu viel"})]);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].as_ref().unwrap_err(),
            "Fehler im Stream (rate_limit_exceeded): zu viel"
        );

        // Ohne Schluss-Ereignis war der Stream abgeschnitten.
        let out = chunks_aus(&[json!({"type": "response.output_text.delta", "delta": "x"})]);
        assert!(out[1].as_ref().unwrap_err().contains("abgeschnitten"));
    }

    #[test]
    fn incomplete_meldet_abgeschnitten_oder_inhaltsfilter() {
        let out = chunks_aus(&[json!({"type": "response.incomplete", "response": {
            "incomplete_details": {"reason": "max_output_tokens"},
            "usage": {"input_tokens": 5, "output_tokens": 9}}})]);
        let c = out[0].as_ref().unwrap();
        assert!(c.truncated);
        assert_eq!(c.usage.unwrap().output_tokens, 9);

        let out = chunks_aus(&[json!({"type": "response.incomplete", "response": {
            "incomplete_details": {"reason": "content_filter"}}})]);
        assert!(out[0].as_ref().unwrap_err().contains("content_filter"));
    }

    /// Ohne Beschreibung kein `description: null` im Tool.
    #[test]
    fn tool_ohne_beschreibung_hat_kein_feld() {
        let t = json!({"type": "function", "function": {"name": "n"}});
        let b = body("m", &[], Some(&[t]), None, None, false);
        assert!(b["tools"][0].get("description").is_none());
        assert_eq!(b["tools"][0]["parameters"]["type"], "object");
    }

    /// Bild-Teile werden zu `input_image`, Text-Teile zu `input_text`;
    /// Unbekanntes geht unverändert mit statt still zu verschwinden.
    #[test]
    fn user_teile_werden_uebersetzt_nicht_verworfen() {
        let m = json!({"role": "user", "content": [
            {"type": "text", "text": "Was zeigt das?"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA", "detail": "low"}},
            {"type": "input_audio", "input_audio": {"data": "x"}},
        ]});
        let b = body("m", &[m], None, None, None, false);
        assert_eq!(
            b["input"][0]["content"],
            json!([
                {"type": "input_text", "text": "Was zeigt das?"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "low"},
                {"type": "input_audio", "input_audio": {"data": "x"}},
            ])
        );
    }

    /// Führend heißt: vor der ersten Nicht-System-Nachricht — auch wenn
    /// diese leer ist. Leere System-Nachrichten fallen weg.
    #[test]
    fn fuehrende_system_nachrichten_und_leere_developer() {
        let b = body(
            "m",
            &[
                json!({"role": "system", "content": "A"}),
                json!({"role": "system", "content": ""}),
                json!({"role": "user", "content": ""}),
                json!({"role": "system", "content": "B"}),
                json!({"role": "system", "content": ""}),
            ],
            None,
            None,
            None,
            false,
        );
        assert_eq!(b["instructions"], "A");
        assert_eq!(
            b["input"],
            json!([
                {"role": "user", "content": ""},
                {"role": "developer", "content": "B"},
            ])
        );
    }

    /// Ohne Stream wie im Stream: Ablehnung = Text, Inhaltsfilter = Fehler
    /// mit dem Marker, an dem der Loop die Wiederholung unterlässt.
    #[test]
    fn complete_ablehnung_und_inhaltsfilter() {
        let v = json!({"status": "completed", "output": [{"type": "message", "content": [
            {"type": "refusal", "refusal": "Dabei helfe ich nicht."}]}]});
        assert_eq!(
            message(&v).unwrap().content.as_deref(),
            Some("Dabei helfe ich nicht.")
        );
        let v = json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"},
                       "output": []});
        assert_eq!(message(&v).unwrap_err(), CONTENT_FILTER_ERROR);
        // An der Ausgabegrenze: der Text kommt an (wie bei Chat Completions).
        let v = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"},
                       "output": [{"type": "message", "content": [
                           {"type": "output_text", "text": "Anf"}]}]});
        assert_eq!(message(&v).unwrap().content.as_deref(), Some("Anf"));
    }

    #[test]
    fn stream_ablehnung_ist_text() {
        let out = chunks_aus(&[
            json!({"type": "response.refusal.delta", "output_index": 0, "delta": "Nein."}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        assert_eq!(
            out[0].as_ref().unwrap().delta.content.as_deref(),
            Some("Nein.")
        );
    }

    /// Ein Tool-Aufruf, dessen Argumente nur im Item stehen (keine
    /// Argument-Ereignisse), kommt vollständig an — und genau einmal.
    #[test]
    fn argumente_nur_im_item() {
        let item = json!({"type": "function_call", "call_id": "c", "name": "n",
                          "arguments": "{\"a\":1}"});
        // Nur `.done` trägt den Aufruf.
        let out = chunks_aus(&[
            json!({"type": "response.output_item.done", "output_index": 3, "item": item}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let tc = &out[0].as_ref().unwrap().delta.tool_calls[0];
        assert_eq!(
            (
                tc.index,
                tc.id.as_deref(),
                tc.name.as_deref(),
                tc.arguments.as_deref()
            ),
            (3, Some("c"), Some("n"), Some("{\"a\":1}"))
        );
        assert_eq!(out.len(), 2);

        // Schon `added` trägt die Argumente: `.done` und das Argument-Ende
        // melden sie nicht noch einmal.
        let out = chunks_aus(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": item}),
            json!({"type": "response.function_call_arguments.done", "output_index": 0,
                   "arguments": "{\"a\":1}"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let args: String = out
            .iter()
            .flat_map(|c| c.as_ref().unwrap().delta.tool_calls.clone())
            .filter_map(|t| t.arguments)
            .collect();
        assert_eq!(args, "{\"a\":1}");
    }

    /// Das `error`-Ereignis kommt flach oder mit `error`-Objekt.
    #[test]
    fn error_ereignis_mit_objekt() {
        let out = chunks_aus(&[json!({"type": "error", "error": {
            "type": "server_error", "code": "x", "message": "weg"}})]);
        assert_eq!(
            out[0].as_ref().unwrap_err(),
            "Fehler im Stream (server_error): weg"
        );
    }

    /// Die Argumente je Aufruf, zusammengesetzt wie im Loop (`index` → Text).
    fn args_je_aufruf(out: &[Result<Chunk, String>]) -> std::collections::BTreeMap<usize, String> {
        let mut m = std::collections::BTreeMap::new();
        for c in out.iter().filter_map(|c| c.as_ref().ok()) {
            for tc in &c.delta.tool_calls {
                let e: &mut String = m.entry(tc.index).or_default();
                e.push_str(tc.arguments.as_deref().unwrap_or(""));
            }
        }
        m
    }

    /// Zwei verschränkte Aufrufe, gemischt geliefert: der eine mit vollen
    /// Argumenten schon in `added` und danach trotzdem Deltas, der andere mit
    /// einem leeren Delta vor den vollen Argumenten in `.done`. Jeder kommt
    /// genau einmal und vollständig an.
    #[test]
    fn gemischte_argumente_zweier_aufrufe() {
        let a = json!({"type": "function_call", "call_id": "a", "name": "n",
                       "arguments": "{\"x\":1}"});
        let b = json!({"type": "function_call", "call_id": "b", "name": "n"});
        let out = chunks_aus(&[
            json!({"type": "response.output_item.added", "output_index": 0, "item": a}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": b}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0,
                   "delta": "{\"x\":"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 1,
                   "delta": ""}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0,
                   "delta": "1}"}),
            json!({"type": "response.function_call_arguments.done", "output_index": 1,
                   "arguments": "{\"y\":2}"}),
            json!({"type": "response.function_call_arguments.done", "output_index": 0,
                   "arguments": "{\"x\":1}"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": a}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let args = args_je_aufruf(&out);
        assert_eq!(args[&0], "{\"x\":1}");
        assert_eq!(args[&1], "{\"y\":2}");
    }

    /// Argumente als Deltas, Kopf nur in `output_item.done` (kein `added`):
    /// ID und Name kommen trotzdem an, die Argumente nicht doppelt.
    #[test]
    fn kopf_nur_in_item_done() {
        let out = chunks_aus(&[
            json!({"type": "response.function_call_arguments.delta", "output_index": 2,
                   "delta": "{}"}),
            json!({"type": "response.function_call_arguments.done", "output_index": 2,
                   "arguments": "{}"}),
            json!({"type": "response.output_item.done", "output_index": 2, "item": {
                "type": "function_call", "call_id": "c", "name": "n", "arguments": "{}"}}),
            json!({"type": "response.completed", "response": {}}),
        ]);
        let tcs: Vec<ToolCallDelta> = out
            .iter()
            .flat_map(|c| c.as_ref().unwrap().delta.tool_calls.clone())
            .collect();
        assert!(tcs
            .iter()
            .any(|t| t.id.as_deref() == Some("c") && t.name.as_deref() == Some("n")));
        assert_eq!(args_je_aufruf(&out)[&2], "{}");
    }

    /// Endfehler mit Verbrauch: erst der Verbrauch, dann der Fehler.
    #[test]
    fn verbrauch_vor_endfehler() {
        let usage = json!({"input_tokens": 10, "output_tokens": 2});
        for ev in [
            json!({"type": "response.incomplete", "response": {
                "incomplete_details": {"reason": "content_filter"}, "usage": usage}}),
            json!({"type": "response.failed", "response": {
                "error": {"code": "server_error", "message": "weg"}, "usage": usage}}),
        ] {
            let out = chunks_aus(&[ev]);
            assert_eq!(out.len(), 2);
            assert_eq!(out[0].as_ref().unwrap().usage.unwrap().input_tokens, 10);
            assert!(out[1].is_err());
        }
    }

    /// Eine ausdrückliche `developer`-Nachricht bleibt an ihrer Stelle; leere fallen weg.
    #[test]
    fn developer_nachricht_bleibt_an_ihrer_stelle() {
        let b = body(
            "m",
            &[
                json!({"role": "system", "content": "S"}),
                json!({"role": "developer", "content": "D"}),
                json!({"role": "developer", "content": ""}),
                json!({"role": "user", "content": "U"}),
            ],
            None,
            None,
            None,
            false,
        );
        assert_eq!(b["instructions"], "S");
        assert_eq!(
            b["input"],
            json!([
                {"role": "developer", "content": "D"},
                {"role": "user", "content": "U"},
            ])
        );
    }
}
