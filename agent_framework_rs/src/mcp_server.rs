//! Synchronous stdio MCP server, the counterpart to [`crate::mcp`].
//!
//! The caller selects the tools and, optionally, the skill documents to
//! publish. Requests run one at a time. Only JSON-RPC messages belong on
//! stdout, so diagnostics and delegated agent traces must go to stderr.

use std::io::{BufRead, Write};

use serde_json::{json, Value};

use crate::jsonrpc::{self, error_msg, result_msg};
use crate::skills::{body_after_frontmatter, SkillInfo, Skills};
use crate::tools::{ToolEffect, ToolRegistry};

/// Protokollversion, wenn der Client keine nennt.
const DEFAULT_PROTOCOL: &str = "2025-06-18";

/// Serve tools only until EOF or an I/O error. A request line longer than
/// 32 MiB is answered with a JSON-RPC error and skipped.
pub fn serve(
    registry: &ToolRegistry,
    input: impl BufRead,
    output: impl Write,
    version: &str,
) -> std::io::Result<()> {
    serve_with_skills(registry, None, input, output, version)
}

/// With `Some(skills)`, publish a fixed snapshot as Markdown resources and
/// user prompts until EOF or an I/O error. Unreadable and out-of-root files
/// are skipped. With `None`, retain the tools-only contract of [`serve`].
pub fn serve_with_skills(
    registry: &ToolRegistry,
    skills: Option<&Skills>,
    mut input: impl BufRead,
    mut output: impl Write,
    version: &str,
) -> std::io::Result<()> {
    let catalog = skills.map(|skills| {
        skills
            .shared_documents()
            .filter(|(info, _)| {
                !info.name.trim().is_empty() && !matches!(info.name.as_str(), "." | "..")
            })
            .map(|(info, text)| Document {
                uri: skill_uri(&info.name),
                info,
                text,
            })
            .collect::<Vec<_>>()
    });
    let mut buf = Vec::new();
    loop {
        match jsonrpc::read_bounded_line(&mut input, &mut buf, jsonrpc::MAX_LINE_BYTES) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            // Only an oversized line leaves more than the limit in `buf`.
            Err(_) if buf.len() > jsonrpc::MAX_LINE_BYTES => {
                // Answer before skipping, because the line may never end. Its
                // `id` is unknown: the line was not parsed.
                let reply = error_msg(
                    &Value::Null,
                    -32600,
                    "Request exceeds the 32 MiB line limit",
                );
                jsonrpc::write_line(&mut output, &reply)?;
                if buf.last() != Some(&b'\n') {
                    skip_line(&mut input)?;
                }
                continue;
            }
            Err(e) => return Err(e),
        }
        let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
        if std::str::from_utf8(line).is_ok_and(|text| text.trim().is_empty()) {
            continue;
        }
        if let Some(reply) = handle_line(registry, catalog.as_deref(), line, version) {
            jsonrpc::write_line(&mut output, &reply)?;
        }
    }
}

/// Discards input up to and including the next line break, or up to the end of
/// the input, without collecting it.
fn skip_line(input: &mut impl BufRead) -> std::io::Result<()> {
    loop {
        let chunk = match input.fill_buf() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            chunk => chunk?,
        };
        let line_break = chunk.iter().position(|&b| b == b'\n');
        let used = line_break.map_or(chunk.len(), |i| i + 1);
        input.consume(used);
        if line_break.is_some() || used == 0 {
            return Ok(());
        }
    }
}

/// Notifications have no ID and never receive a response.
fn handle_line(
    registry: &ToolRegistry,
    catalog: Option<&[Document]>,
    line: &[u8],
    version: &str,
) -> Option<Value> {
    let msg: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(e) => {
            return Some(error_msg(
                &Value::Null,
                -32700,
                &format!("Parse-Fehler: {e}"),
            ))
        }
    };
    let id = msg.get("id")?;
    let params = &msg["params"];
    let method = msg["method"].as_str().unwrap_or("");
    let invalid = |message| Some(error_msg(id, -32602, message));
    let result = match (method, catalog) {
        ("initialize", _) => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or(DEFAULT_PROTOCOL),
            "capabilities": if catalog.is_some() {
                json!({"tools": {}, "resources": {}, "prompts": {}})
            } else {
                json!({"tools": {}})
            },
            "serverInfo": {"name": "agentkit", "version": version},
        }),
        ("ping", _) => json!({}),
        ("tools/list", _) => json!({"tools": list_tools(registry)}),
        ("tools/call", _) => call_tool(registry, params),
        ("resources/list" | "resources/templates/list" | "prompts/list", Some(docs)) => {
            if msg
                .get("params")
                .is_some_and(|p| !p.is_object() || p.get("cursor").is_some())
            {
                return invalid("Expected an object without a cursor");
            }
            match method {
                "resources/list" => {
                    json!({"resources": docs.iter().map(Document::resource).collect::<Vec<_>>()})
                }
                "prompts/list" => {
                    json!({"prompts": docs.iter().map(Document::prompt).collect::<Vec<_>>()})
                }
                _ => json!({"resourceTemplates": []}),
            }
        }
        ("resources/read", Some(docs)) => {
            let Some(uri) = params["uri"].as_str().filter(|s| !s.trim().is_empty()) else {
                return invalid("Expected a resource URI");
            };
            let Some(doc) = docs.iter().find(|d| d.uri == uri) else {
                return Some(error_msg(id, -32002, "Resource not found"));
            };
            json!({"contents": [{"uri": uri, "mimeType": "text/markdown", "text": doc.text}]})
        }
        ("prompts/get", Some(docs)) => {
            let Some(doc) = docs.iter().find(|d| params["name"] == d.info.name) else {
                return invalid("Unknown prompt name");
            };
            return Some(
                doc.prompt_reply(id, params.get("arguments"))
                    .unwrap_or_else(|message| error_msg(id, -32602, message)),
            );
        }
        (other, _) => {
            return Some(error_msg(
                id,
                -32601,
                &format!("unbekannte Methode '{other}'"),
            ))
        }
    };
    Some(result_msg(id, result))
}

struct Document {
    uri: String,
    info: SkillInfo,
    text: String,
}

// Measure escaping with the same serializer as the wire protocol, without
// allocating a second copy of a potentially large argument.
fn json_bytes(value: &impl serde::Serialize) -> usize {
    struct Counter(usize);
    impl Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).unwrap();
    counter.0
}

// Encode the name as one URI segment. Lookups compare the published URI
// verbatim, so client input never becomes a filesystem path.
fn skill_uri(name: &str) -> String {
    use std::fmt::Write;
    let mut uri = String::from("agentkit://skills/");
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(b));
        } else {
            write!(uri, "%{b:02X}").unwrap();
        }
    }
    uri
}

impl Document {
    fn resource(&self) -> Value {
        json!({"uri": self.uri, "mimeType": "text/markdown",
            "name": self.info.name, "description": self.info.description})
    }

    fn prompt(&self) -> Value {
        let mut prompt = json!({"name": self.info.name, "description": self.info.description});
        if body_after_frontmatter(&self.text).contains("$ARGUMENTS") {
            prompt["arguments"] = json!([{"name": "arguments", "required": false}]);
        }
        prompt
    }

    fn prompt_reply(&self, id: &Value, arguments: Option<&Value>) -> Result<Value, &'static str> {
        const MARKER: &str = "$ARGUMENTS";
        let body = body_after_frontmatter(&self.text);
        let count = body.matches(MARKER).count();
        let argument = match arguments {
            None => "",
            Some(Value::Object(args)) if args.is_empty() => "",
            Some(Value::Object(args)) if args.len() == 1 && count > 0 => args
                .get("arguments")
                .and_then(Value::as_str)
                .ok_or("Expected a string named 'arguments'")?,
            _ => return Err("Invalid prompt arguments"),
        };
        let mut reply = result_msg(
            id,
            json!({"description": self.info.description, "messages": [{
                "role": "user", "content": {"type": "text", "text": ""}
            }]}),
        );
        // The envelope includes the text quotes. Each marker is plain ASCII.
        // Check the entire line before allocating the expanded string.
        let literal = json_bytes(&body) - 2 - count * MARKER.len();
        let expansion = count.saturating_mul(json_bytes(&argument) - 2);
        let bytes = json_bytes(&reply)
            .saturating_add(literal)
            .saturating_add(expansion)
            .saturating_add(1);
        if bytes > jsonrpc::MAX_LINE_BYTES {
            return Err("Prompt reply exceeds the 32 MiB stdio limit");
        }
        reply["result"]["messages"][0]["content"]["text"] =
            Value::String(body.replace(MARKER, argument));
        Ok(reply)
    }
}

/// Die Registry als MCP-Tool-Liste. Die deklarierte Wirkung wird zur
/// Annotation — derselbe Weg, auf dem `mcp.rs` sie beim Einlesen übernimmt.
fn list_tools(registry: &ToolRegistry) -> Vec<Value> {
    registry
        .schemas()
        .unwrap_or_default()
        .iter()
        .map(|s| {
            let f = &s["function"];
            let name = f["name"].as_str().unwrap_or("");
            let mut tool = json!({
                "name": name,
                "description": f["description"],
                "inputSchema": f["parameters"],
            });
            match registry.effect(name) {
                Some(ToolEffect::ReadOnly) => {
                    tool["annotations"] = json!({"readOnlyHint": true});
                }
                Some(ToolEffect::Destructive) => {
                    tool["annotations"] = json!({"readOnlyHint": false, "destructiveHint": true});
                }
                None => {}
            }
            tool
        })
        .collect()
}

/// Ein Tool ausführen. Tool-Fehler sind KEINE Protokollfehler: nach MCP gehen
/// sie als `isError: true` im Ergebnis zurück, damit das aufrufende Modell sie
/// sieht und reagieren kann.
fn call_tool(registry: &ToolRegistry, params: &Value) -> Value {
    let name = params["name"].as_str().unwrap_or("");
    let args = match &params["arguments"] {
        Value::Null => json!({}),
        a => a.clone(),
    };
    let (text, is_error) = if !registry.has(name) {
        (format!("unbekanntes Tool '{name}'"), true)
    } else {
        match registry.call(name, args) {
            Ok(s) => (s, false),
            Err(e) => (e, true),
        }
    };
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        reg.add(
            "add",
            "Addiert.",
            json!({"type": "object", "properties": {"a": {"type": "integer"}, "b": {"type": "integer"}}}),
            |a: Value| Ok((a["a"].as_i64().unwrap_or(0) + a["b"].as_i64().unwrap_or(0)).to_string()),
        );
        reg.declare("add", ToolEffect::ReadOnly);
        reg.add("kaputt", "Scheitert.", json!({"type": "object"}), |_| {
            Err("geht nicht".into())
        });
        reg
    }

    fn dialog(lines: &[Value]) -> Vec<Value> {
        let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
        let mut out = Vec::new();
        serve(&registry(), input.as_bytes(), &mut out, "9.9.9").unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// Handshake, Liste und Aufruf — so, wie ihn ein Client wie Claude Code
    /// fährt. Die Benachrichtigung bekommt keine Antwort.
    #[test]
    fn handshake_liste_und_aufruf() {
        let out = dialog(&[
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "add", "arguments": {"a": 2, "b": 3}}}),
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(out[0]["result"]["serverInfo"]["version"], "9.9.9");
        let tools = out[1]["result"]["tools"].as_array().unwrap();
        let add = tools.iter().find(|t| t["name"] == "add").unwrap();
        assert_eq!(add["annotations"]["readOnlyHint"], true);
        assert_eq!(add["inputSchema"]["type"], "object");
        assert_eq!(out[2]["id"], 3);
        assert_eq!(out[2]["result"]["content"][0]["text"], "5");
        assert_eq!(out[2]["result"]["isError"], false);
    }

    /// Tool-Fehler und unbekannte Tools sind Ergebnisse mit `isError`, eine
    /// unbekannte Methode und kaputtes JSON sind Protokollfehler.
    #[test]
    fn fehler_landen_an_der_richtigen_stelle() {
        let out = dialog(&[
            json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "kaputt"}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "gibtsnicht"}}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "resources/list"}),
        ]);
        assert_eq!(out[0]["result"]["isError"], true);
        assert_eq!(out[0]["result"]["content"][0]["text"], "geht nicht");
        assert_eq!(out[1]["result"]["isError"], true);
        assert_eq!(out[2]["error"]["code"], -32601);
        let mut raw = Vec::new();
        serve(&registry(), "{kaputt\n".as_bytes(), &mut raw, "1").unwrap();
        let v: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["error"]["code"], -32700);
    }

    /// Rohe Ausgabe von [`serve`] für rohe Eingabezeilen — die Bytes, die über
    /// den Draht gehen, ohne Umweg über `Value`.
    fn roh(input: &str) -> String {
        let mut out = Vec::new();
        serve(&registry(), input.as_bytes(), &mut out, "9.9.9").unwrap();
        String::from_utf8(out).unwrap()
    }

    /// Charakterisierung des Drahtformats: Schlüssel alphabetisch (serde_json
    /// ohne `preserve_order`), kompakt, je Antwort genau ein `\n`. Ein Umbau
    /// der Nachrichten-Erzeugung darf an diesen Bytes nichts ändern.
    #[test]
    fn result_antworten_exakt_auf_dem_draht() {
        let out = roh(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":"b","method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}}"#,
            "\n",
        ));
        assert_eq!(
            out,
            concat!(
                r#"{"id":1,"jsonrpc":"2.0","result":{"capabilities":{"tools":{}},"protocolVersion":"2025-03-26","serverInfo":{"name":"agentkit","version":"9.9.9"}}}"#,
                "\n",
                r#"{"id":"b","jsonrpc":"2.0","result":{"content":[{"text":"5","type":"text"}],"isError":false}}"#,
                "\n",
            )
        );
    }

    #[test]
    fn unbekannte_methode_exakt_auf_dem_draht() {
        assert_eq!(
            roh("{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"resources/list\"}\n"),
            "{\"error\":{\"code\":-32601,\"message\":\"unbekannte Methode 'resources/list'\"},\"id\":3,\"jsonrpc\":\"2.0\"}\n"
        );
    }

    /// Kaputtes JSON bekommt -32700 mit `"id":null`; die Meldung trägt den
    /// Text des JSON-Parsers.
    #[test]
    fn kaputtes_json_exakt_auf_dem_draht() {
        assert_eq!(
            roh("{kaputt\n"),
            "{\"error\":{\"code\":-32700,\"message\":\"Parse-Fehler: key must be a string at line 1 column 2\"},\"id\":null,\"jsonrpc\":\"2.0\"}\n"
        );
    }

    /// Leere und nur aus Leerraum bestehende Zeilen sowie Benachrichtigungen
    /// (ohne `id`) erzeugen keine einzige Ausgabezeile.
    #[test]
    fn leerzeilen_und_benachrichtigungen_bleiben_stumm() {
        let out = roh(concat!(
            "\n",
            "   \n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"gibtsnicht"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#,
            "\n",
        ));
        assert_eq!(out, "{\"id\":7,\"jsonrpc\":\"2.0\",\"result\":{}}\n");
    }

    /// A `ping` line of exactly `len` bytes, including its line break.
    fn ping_of(id: u64, len: usize) -> Vec<u8> {
        let mut line = json!({"jsonrpc": "2.0", "id": id, "method": "ping"})
            .to_string()
            .into_bytes();
        line.resize(len - 1, b' ');
        line.push(b'\n');
        line
    }

    /// The limit includes the line break: a line at the limit is served, one
    /// byte more is an error without an id, and so is a line that goes on for
    /// longer. The requests behind them are still answered.
    #[test]
    fn oversized_line_is_answered_and_skipped() {
        use std::io::Read;
        let max = jsonrpc::MAX_LINE_BYTES;
        let (at, over) = (ping_of(1, max), ping_of(2, max + 1));
        let (next, last) = (ping_of(3, 100), ping_of(4, 100));
        let input = (&at[..])
            .chain(&over[..])
            .chain(&next[..])
            .chain(std::io::repeat(b'x').take(max as u64 + 100_000))
            .chain(&b"\n"[..])
            .chain(&last[..]);
        let mut out = Vec::new();
        serve(&registry(), std::io::BufReader::new(input), &mut out, "1").unwrap();
        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let ids: Vec<&Value> = replies.iter().map(|r| &r["id"]).collect();
        assert_eq!(
            ids,
            [&json!(1), &Value::Null, &json!(3), &Value::Null, &json!(4)]
        );
        for i in [1, 3] {
            assert_eq!(replies[i]["error"]["code"], -32600);
        }
    }

    /// The answer goes out while the line is still coming in: a server that
    /// first collected the whole line would never answer an endless one.
    #[test]
    fn oversized_line_is_answered_before_it_ends() {
        use std::cell::RefCell;
        use std::io::{Read, Result};
        use std::rc::Rc;

        /// Endless `x`; ends as soon as the shared output holds an answer.
        struct Endless(Rc<RefCell<Vec<u8>>>, usize);
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
                if !self.0.borrow().is_empty() {
                    return Ok(0);
                }
                self.1 += buf.len();
                // One buffer of read-ahead on top of the limit is fine.
                assert!(
                    self.1 <= jsonrpc::MAX_LINE_BYTES + 64 * 1024,
                    "read past the limit without an answer"
                );
                buf.fill(b'x');
                Ok(buf.len())
            }
        }
        struct Shared(Rc<RefCell<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, buf: &[u8]) -> Result<usize> {
                self.0.borrow_mut().write(buf)
            }
            fn flush(&mut self) -> Result<()> {
                Ok(())
            }
        }
        let out = Rc::new(RefCell::new(Vec::new()));
        let input = std::io::BufReader::new(Endless(out.clone(), 0));
        serve(&registry(), input, Shared(out.clone()), "1").unwrap();
        let reply: Value = serde_json::from_slice(&out.borrow()).unwrap();
        assert_eq!(reply["error"]["code"], -32600);
    }

    /// Lines of Unicode whitespace are blank too (here a no-break space).
    #[test]
    fn unicode_blank_line_stays_silent() {
        assert_eq!(roh("\u{a0}\n"), "");
    }

    /// A line with invalid UTF-8 gets a parse error, on its own or inside a
    /// JSON string. The request behind it is still answered.
    #[test]
    fn invalid_utf8_line_gets_a_parse_error_and_serving_continues() {
        let mut input = b"\xff\xfe\n".to_vec();
        input.extend(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\",\"x\":\"\xff\"}\n");
        input.extend(ping_of(2, 100));
        let mut out = Vec::new();
        serve(&registry(), &input[..], &mut out, "1").unwrap();
        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 3);
        for reply in &replies[..2] {
            assert_eq!(reply["error"]["code"], -32700);
            assert_eq!(reply["id"], Value::Null);
        }
        assert_eq!(replies[2], json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
    }

    /// An oversized line cut off by the end of the input still gets its answer.
    #[test]
    fn oversized_line_at_the_end_of_input_is_answered() {
        use std::io::Read;
        let input = std::io::repeat(b'x').take(jsonrpc::MAX_LINE_BYTES as u64 + 10);
        let mut out = Vec::new();
        serve(&registry(), std::io::BufReader::new(input), &mut out, "1").unwrap();
        let reply: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(reply["error"]["code"], -32600);
    }
}
