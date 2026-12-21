//! The [`RESOURCE_TOOL`]: lists and reads the resources (`resources/list`,
//! `resources/read` of the MCP spec) of the enabled servers that announce
//! the `resources` capability.
//!
//! One tool for all servers instead of one per server: `mcp__<server>__*`
//! belongs to the server's own tool names, so any name there could collide.
//! The model gets text only. A binary resource is reported by URI, type and
//! size; its bytes never reach the history.

use super::{call_timeout, Link, MCPClient, Operation, CANCELLED, RESOURCE_TOOL};
use crate::agent::{Cancel, RunHandle};
use crate::memory::TRUNCATE_LIMIT;
use crate::tools::{ToolEffect, ToolRegistry};
use serde_json::{json, Value};
use std::sync::Arc;

impl MCPClient {
    /// Returns the raw resource descriptors from every page in server order.
    /// Fails if the server does not advertise resources, a page is malformed,
    /// or the shared call deadline expires. No list is cached at startup.
    pub fn list_resources(&self) -> Result<Vec<Value>, String> {
        self.link
            .with_session(Operation::Resources, None, |session| {
                session.list_all("resources", call_timeout(), None)
            })
    }

    /// Reads an opaque URI on this server. Returns the raw `contents` items,
    /// including any base64 blobs. Only the agent tool limits and renders them.
    /// Fails on unsupported resources, a missing contents array or an RPC error.
    pub fn read_resource(&self, uri: &str) -> Result<Vec<Value>, String> {
        read(&self.link, uri, None)
    }
}

fn read(link: &Link, uri: &str, cancel: Option<&Cancel>) -> Result<Vec<Value>, String> {
    if uri.trim().is_empty() {
        return Err("MCP resources/read: expected a non-empty URI".into());
    }
    link.with_session(Operation::Resources, cancel, |session| {
        let mut result = session.rpc_with_cancel(
            "resources/read",
            json!({ "uri": uri }),
            call_timeout(),
            cancel,
        )?;
        result
            .get_mut("contents")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .ok_or_else(|| "MCP resources/read: expected a contents array".into())
    })
}

const DESCRIPTION: &str = "List resources on enabled MCP servers, or pass a URI to read one. \
Use the server name to narrow a list or disambiguate a read. Long results are truncated. \
Binary content is described by type and size only.";

/// Registers [`RESOURCE_TOOL`] for `servers` (config name and link), if
/// there are any. Read-only: dry run and read-only roles keep it.
pub(super) fn register(
    reg: &mut ToolRegistry,
    servers: Vec<(String, Arc<Link>)>,
    run: Option<&RunHandle>,
) {
    if servers.is_empty() {
        return;
    }
    let names: Vec<&str> = servers.iter().map(|(name, _)| name.as_str()).collect();
    let schema = json!({
        "type": "object",
        "properties": {
            "server": {
                "type": "string",
                "enum": names,
                "description": "MCP server. Optional for a list (default: all servers) \
                                and when only one server offers resources."
            },
            "uri": {
                "type": "string",
                "description": "URI of a listed resource to read. Omit it to list."
            }
        }
    });
    let run = run.cloned();
    reg.add(RESOURCE_TOOL, DESCRIPTION, schema, move |args: Value| {
        // Runs can change between calls on this registry.
        let cancel = run.as_ref().and_then(RunHandle::cancel);
        answer(&servers, &args, cancel.as_ref())
    });
    reg.declare(RESOURCE_TOOL, ToolEffect::ReadOnly);
}

/// A missing selector means "all servers" or "list". A malformed one must
/// never silently broaden the request.
fn selector<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(Some(value)),
        _ => Err(format!("Expected a non-empty string for `{key}`")),
    }
}

fn answer(
    servers: &[(String, Arc<Link>)],
    args: &Value,
    cancel: Option<&Cancel>,
) -> Result<String, String> {
    if !args.is_object() {
        return Err("Expected an object with optional `server` and `uri`".into());
    }
    let servers = match selector(args, "server")? {
        None => servers,
        Some(name) => {
            let server = servers.iter().find(|(n, _)| n == name).ok_or_else(|| {
                let known: Vec<&str> = servers.iter().map(|(n, _)| n.as_str()).collect();
                format!(
                    "no MCP server '{name}' offers resources; servers with resources: {}",
                    known.join(", ")
                )
            })?;
            std::slice::from_ref(server)
        }
    };
    let mut output = Output::default();
    if let Some(uri) = selector(args, "uri")? {
        let [(_, link)] = servers else {
            return Err(
                "several MCP servers offer resources; name the `server` of the `uri`".into(),
            );
        };
        let contents = read(link, uri, cancel)?;
        if contents.is_empty() {
            output.push(&format!("[Resource: {uri}] (no content)"));
        }
        for item in contents {
            if !output.push(&content_text(&item)) {
                break;
            }
        }
    } else {
        list(servers, cancel, &mut output)?;
    }
    Ok(output.text)
}

/// Keep one prefix across all servers or content items. Stop fetching
/// pages as soon as the model cannot see another entry.
#[derive(Default)]
struct Output {
    text: String,
    chars: usize,
    truncated: bool,
}

impl Output {
    fn push(&mut self, line: &str) -> bool {
        const MARKER: &str = "\n…[truncated]";
        let limit = TRUNCATE_LIMIT - MARKER.chars().count();
        let separator = if self.text.is_empty() { "" } else { "\n" };
        for ch in separator.chars().chain(line.chars()) {
            if self.chars == limit {
                self.text.push_str(MARKER);
                self.truncated = true;
                return false;
            }
            self.text.push(ch);
            self.chars += 1;
        }
        true
    }
}

fn list(
    servers: &[(String, Arc<Link>)],
    cancel: Option<&Cancel>,
    output: &mut Output,
) -> Result<(), String> {
    for (name, link) in servers {
        if !output.push(&format!("server '{name}':")) {
            break;
        }
        let start = output.text.len();
        let result = link.with_session(Operation::Resources, cancel, |session| {
            session.list("resources", call_timeout(), cancel, |item| {
                output.push(&list_line(&item))
            })
        });
        match result {
            Err(err) if servers.len() == 1 || err == CANCELLED => return Err(err),
            Err(err) => {
                output.push(&format!("ERROR: {err}"));
            }
            Ok(()) if output.text.len() == start => {
                output.push("(no resources)");
            }
            Ok(()) => {}
        }
        if output.truncated {
            break;
        }
    }
    Ok(())
}

fn list_line(r: &Value) -> String {
    let field = |key: &str| r[key].as_str().filter(|v| !v.is_empty());
    let mut line = format!("- {}", field("uri").unwrap_or("(no uri)"));
    if let Some(label) = field("title").or(field("name")) {
        line.push_str(&format!(" ({label})"));
    }
    let facts: Vec<String> = field("mimeType")
        .map(str::to_string)
        .into_iter()
        .chain(r["size"].as_u64().map(|n| format!("{n} bytes")))
        .collect();
    if !facts.is_empty() {
        line.push_str(&format!(" [{}]", facts.join(", ")));
    }
    if let Some(description) = field("description") {
        line.push_str(": ");
        line.push_str(description);
    }
    line.replace(['\n', '\r'], " ")
}

/// A text item with a header line; a binary item (`blob`) as its type and
/// decoded size, never its bytes.
fn content_text(item: &Value) -> String {
    let uri = item["uri"].as_str().unwrap_or("unknown");
    let mime = item["mimeType"].as_str().unwrap_or("unknown type");
    if let Some(text) = item["text"].as_str() {
        return format!("[Resource: {uri} ({mime})]\n{text}");
    }
    match item["blob"].as_str() {
        Some(blob) => format!(
            "[Resource: {uri} ({mime}, binary, {} bytes; content not shown)]",
            decoded_len(blob)
        ),
        None => format!("[Resource: {uri} ({mime}): neither text nor blob]"),
    }
}

/// How many bytes a base64 string encodes, without decoding it.
fn decoded_len(base64: &str) -> usize {
    let chars = base64.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    let padding = base64
        .trim_end()
        .bytes()
        .rev()
        .take_while(|&b| b == b'=')
        .count()
        .min(2);
    (chars * 3 / 4).saturating_sub(padding)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_len_counts_bytes_with_and_without_padding() {
        assert_eq!(decoded_len("AAAA"), 3);
        assert_eq!(decoded_len("AAA="), 2);
        assert_eq!(decoded_len("AA=="), 1);
        assert_eq!(decoded_len("AA"), 1);
        assert_eq!(decoded_len("AAAA\nAAAA\n"), 6);
        assert_eq!(decoded_len(""), 0);
    }

    #[test]
    fn list_text_shows_one_line_per_resource() {
        let resources = [
            json!({"uri": "file:///a.md", "name": "a.md", "title": "Guide",
                   "mimeType": "text/markdown", "size": 120,
                   "description": "How to\nstart"}),
            json!({"uri": "db://t/1", "name": "row"}),
            json!({"name": "nameless"}),
        ];
        assert_eq!(
            resources
                .iter()
                .map(list_line)
                .collect::<Vec<_>>()
                .join("\n"),
            "- file:///a.md (Guide) [text/markdown, 120 bytes]: How to start\n\
             - db://t/1 (row)\n\
             - (no uri) (nameless)"
        );
    }

    #[test]
    fn content_text_never_shows_binary_bytes() {
        let text = json!({"uri": "file:///a", "mimeType": "text/plain", "text": "hello"});
        assert_eq!(
            content_text(&text),
            "[Resource: file:///a (text/plain)]\nhello"
        );
        let blob = json!({"uri": "file:///b.pdf", "mimeType": "application/pdf", "blob": "QUJD"});
        let shown = content_text(&blob);
        assert_eq!(
            shown,
            "[Resource: file:///b.pdf (application/pdf, binary, 3 bytes; content not shown)]"
        );
        assert!(!shown.contains("QUJD"));
        assert_eq!(
            content_text(&json!({"uri": "x:y"})),
            "[Resource: x:y (unknown type): neither text nor blob]"
        );
    }
}
