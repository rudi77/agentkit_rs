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
//! - **`store: false` immer.** Der Anbieter soll keine Anfrage und keine
//!   Antwort serverseitig aufbewahren. Folge: kein `previous_response_id`,
//!   jeder Request trägt den ganzen Verlauf — genau wie beim Chat-Format.
//! - **Führende `system`-Nachrichten → `instructions`.** Eine spätere
//!   (Zusammenfassung mitten im Verlauf) bleibt an ihrer Stelle, als
//!   `developer`-Nachricht — so ändert sich die Reihenfolge nicht.
//! - **Reasoning-Items werden verworfen.** Mit `store: false` könnten sie nur
//!   verschlüsselt (`include: ["reasoning.encrypted_content"]`) zurückgehen;
//!   der Verlauf im Chat-Format hat dafür keinen Platz, und ein Merkspeicher wie
//!   beim Anthropic-Adapter wäre neuer Zustand ohne gemessenen Nutzen. Das
//!   Modell denkt deshalb je Schritt neu; die Tool-Ergebnisse sieht es weiter.
//! - **Tools ohne `strict`.** Strikte Schemas verlangten `required` für jedes
//!   Feld und `additionalProperties: false` — die Werkzeug-Schemas erfüllen das
//!   nicht, also ausdrücklich `strict: false`.

use std::collections::HashSet;

use serde_json::{json, Value};

use super::{Chunk, ChunkStream, Delta, Message, ToolCallDelta, Usage};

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
        "input": input,
        "store": false,
    });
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
fn convert_tool(t: &Value) -> Value {
    let f = &t["function"];
    json!({
        "type": "function",
        "name": f["name"],
        "description": f["description"],
        "parameters": if f["parameters"].is_object() {
            f["parameters"].clone()
        } else {
            json!({"type": "object", "properties": {}})
        },
        "strict": false,
    })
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

/// Der Text einer Chat-Nachricht — `content` als String oder Liste von Teilen.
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

/// Verlauf (Chat-Format) → `(instructions, input)`.
fn convert_messages(messages: &[Value]) -> (String, Vec<Value>) {
    let mut system: Vec<String> = Vec::new();
    let mut input: Vec<Value> = Vec::new();
    for m in messages {
        match m["role"].as_str().unwrap_or("") {
            "system" if input.is_empty() => {
                let t = text_of(m);
                if !t.is_empty() {
                    system.push(t);
                }
            }
            "system" => input.push(json!({"role": "developer", "content": text_of(m)})),
            "user" => input.push(json!({"role": "user", "content": text_of(m)})),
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
/// Reasoning-Items fallen weg (siehe Moduldoku).
pub(super) fn message(v: &Value) -> Result<Message, String> {
    if !v["error"].is_null() {
        return Err(error_text(&v["error"]));
    }
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    for item in v["output"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if part["type"] == "output_text" {
                        text.push_str(part["text"].as_str().unwrap_or(""));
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

/// Ein Fehlerobjekt (`response.error` oder das `error`-Ereignis) → Meldung.
/// Bewusst OHNE `HTTP <code>`-Präfix: wie beim Chat-Stream gilt ein Fehler
/// mitten im Stream als Abriss, den der Loop wiederholt.
fn error_text(e: &Value) -> String {
    format!(
        "Fehler im Stream ({}): {}",
        e["code"].as_str().or(e["type"].as_str()).unwrap_or("?"),
        e["message"].as_str().unwrap_or("")
    )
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

/// Zustand eines laufenden Responses-Streams.
#[derive(Default)]
struct StreamState {
    /// `output_index` der Tool-Aufrufe, deren Argumente schon als Deltas kamen —
    /// für die anderen trägt erst `…arguments.done` den Text.
    args_streamed: HashSet<usize>,
    finished: bool,
}

/// Ein Tool-Aufruf-Fragment; `index` ist der `output_index` des Items, damit
/// der Loop die Fragmente je Aufruf zusammensetzt (Reasoning-Items belegen
/// Indizes dazwischen, das stört die Sortierung nicht).
fn tool_chunk(index: usize, id: Option<&str>, name: Option<&str>, args: Option<&str>) -> Chunk {
    Chunk {
        delta: Delta {
            content: None,
            tool_calls: vec![ToolCallDelta {
                index,
                id: id.map(String::from),
                name: name.map(String::from),
                arguments: args.map(String::from),
            }],
        },
        usage: None,
        truncated: false,
    }
}

impl StreamState {
    /// Ein SSE-Ereignis verarbeiten. `Ok(Some)` = ein Chunk für den Loop.
    fn handle(&mut self, ev: &Value) -> Result<Option<Chunk>, String> {
        let index = ev["output_index"].as_u64().unwrap_or(0) as usize;
        match ev["type"].as_str().unwrap_or("") {
            "response.output_text.delta" => Ok(ev["delta"].as_str().map(Chunk::text)),
            "response.output_item.added" => {
                let item = &ev["item"];
                Ok((item["type"] == "function_call").then(|| {
                    tool_chunk(index, item["call_id"].as_str(), item["name"].as_str(), None)
                }))
            }
            "response.function_call_arguments.delta" => {
                self.args_streamed.insert(index);
                Ok(Some(tool_chunk(index, None, None, ev["delta"].as_str())))
            }
            "response.function_call_arguments.done" if !self.args_streamed.contains(&index) => Ok(
                Some(tool_chunk(index, None, None, ev["arguments"].as_str())),
            ),
            "response.completed" => {
                self.finished = true;
                Ok(Some(Chunk {
                    usage: parse_usage(&ev["response"]["usage"]),
                    ..Chunk::default()
                }))
            }
            "response.incomplete" => {
                self.finished = true;
                let r = &ev["response"];
                if r["incomplete_details"]["reason"] == "content_filter" {
                    // Marker `content_filter`: Vertrag mit `agent.rs`, wie beim Chat-Format.
                    return Err(
                        "Der Inhaltsfilter des Anbieters hat die Antwort abgeschnitten \
                         (content_filter) — sie ist unvollständig. Auftrag umformulieren oder \
                         anderes Modell wählen."
                            .to_string(),
                    );
                }
                Ok(Some(Chunk {
                    usage: parse_usage(&r["usage"]),
                    truncated: true,
                    ..Chunk::default()
                }))
            }
            "response.failed" => {
                self.finished = true;
                Err(error_text(&ev["response"]["error"]))
            }
            "error" => {
                self.finished = true;
                Err(error_text(ev))
            }
            _ => Ok(None),
        }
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
        if state.finished {
            return None;
        }
        match lines.next() {
            Some(Ok(line)) => {
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let Ok(ev) = serde_json::from_str::<Value>(payload.trim()) else {
                    continue;
                };
                match state.handle(&ev) {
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
}
