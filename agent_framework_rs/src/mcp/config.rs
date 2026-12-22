//! Declaration of the MCP servers: `.mcp.json` files, the two levels (project
//! and user-wide) they are merged from, and the warnings about them.

use super::is_function_name_part;
use serde_json::Value;

/// Deklaration EINES MCP-Servers (ein Eintrag in `.mcp.json`).
#[derive(Clone, Debug)]
pub struct McpServerSpec {
    pub name: String,
    /// The program to start, or, for a server reached over Streamable HTTP, its
    /// `http(s)://` URL (see [`McpServerSpec::url`]). For a URL server `args`
    /// stays empty and `env` holds the HTTP request headers instead of
    /// environment variables.
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// `"disabled": true` in der Config -> standardmäßig aus (ohne expliziten Wunsch).
    pub disabled: bool,
    /// Allowlist der Tool-Namen aus `"tools": [...]` in der Config. Leer/fehlend
    /// heißt "alle Tools des Servers" — ein Server mit Dutzenden Tools (Azure-MCP:
    /// 70) muss nicht alle in die Registry bringen, siehe [`aktive_tools`](super::hub::aktive_tools).
    pub tools: Vec<String>,
}

impl McpServerSpec {
    /// The URL of a server reached over Streamable HTTP (`"url"` in `.mcp.json`),
    /// `None` for a child-process server. A program name never starts with a
    /// URL scheme, so `command` can carry both without a new field.
    pub fn url(&self) -> Option<&str> {
        let c = self.command.as_str();
        (c.starts_with("http://") || c.starts_with("https://")).then_some(c)
    }
}

/// Warnzeilen für benutzerweite Server, die die projekt-/explizite Ebene unter
/// DEMSELBEN Namen ersetzt hat — eine je Kollision, in der beide Kommandos stehen.
///
/// Sicherheitsrelevant, deshalb nicht still: die Präzedenz „Projekt gewinnt" ist
/// gewollt, aber ein MCP-Server wird beim Start ohne Rückfrage als Prozess
/// ausgeführt (anders als `run_shell` gibt es hier keinen `ApproveFn`). Eine
/// `.mcp.json` aus einem fremden Repository kann damit den Namen eines Servers
/// übernehmen, dem der Anwender global vertraut — und über den Namen greift auch
/// die `--mcp`-Allowlist. Wer die Übernahme sieht, kann sie prüfen; still wäre
/// sie ununterscheidbar vom eigenen Server. Kollisionen mit identischem Kommando
/// bleiben unerwähnt: dort ändert sich nichts, was zu prüfen wäre.
pub(super) fn shadow_warnings(user: &[McpServerSpec], project: &[McpServerSpec]) -> Vec<String> {
    let zeile = |s: &McpServerSpec| {
        // A URL may carry a token in its query string: never print it.
        if let Some(url) = s.url() {
            crate::config::url_for_display(url)
        } else if s.args.is_empty() {
            s.command.clone()
        } else {
            format!("{} {}", s.command, s.args.join(" "))
        }
    };
    project
        .iter()
        .filter_map(|p| {
            let u = user.iter().find(|u| u.name == p.name)?;
            (zeile(u) != zeile(p)).then(|| {
                format!(
                    "MCP '{}': die Projekt-Config ersetzt den benutzerweiten Server \
                     ('{}' statt '{}') — Kommando prüfen, MCP-Server starten ohne Rückfrage",
                    p.name,
                    zeile(p),
                    zeile(u)
                )
            })
        })
        .collect()
}

/// One warning per configured header that a URL server never gets, because
/// the transport sets it itself. The value is not shown.
#[cfg(feature = "mcp-http")]
pub(super) fn session_header_warnings(specs: &[McpServerSpec]) -> Vec<String> {
    specs
        .iter()
        .filter(|s| s.url().is_some())
        .flat_map(|s| s.env.iter().map(move |(header, _)| (&s.name, header)))
        .filter(|(_, header)| crate::mcp_http::is_session_header(header))
        .map(|(server, header)| {
            format!(
                "MCP '{server}': the configured header '{header}' is not sent, \
                 the transport sets it for each session"
            )
        })
        .collect()
}

/// Liest eine `.mcp.json`: `{"mcpServers": {name: {command, args?, env?, disabled?}}}`.
/// Liefert die Server alphabetisch sortiert (stabile Reihenfolge in Listen/Panel).
pub fn load_mcp_config(path: &str) -> Result<Vec<McpServerSpec>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let root: Value =
        serde_json::from_str(&text).map_err(|e| format!("{path}: ungültiges JSON: {e}"))?;
    let map = root
        .get("mcpServers")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{path}: erwarte ein Objekt 'mcpServers'"))?;

    let mut out = Vec::new();
    for (name, v) in map {
        // Warum: die Tools eines Servers werden als `mcp__<server>__<tool>`
        // registriert (`mcp_prefix`) und landen so 1:1 als Function-Name in der
        // OpenAI-API. Ein Name mit Leerzeichen/Sonderzeichen erzeugt einen
        // Function-Namen, den die API ablehnt — ohne diese Prüfung scheitert das
        // erst spät (beim ersten Tool-Call) und unverständlich.
        if name.is_empty() || !is_function_name_part(name) {
            return Err(format!(
                "{path}: ungültiger MCP-Servername '{name}' — erlaubt sind nur \
                 Buchstaben, Ziffern, '_' und '-'"
            ));
        }
        let url = v.get("url").and_then(Value::as_str);
        let transport = v.get("type").and_then(Value::as_str);
        if transport == Some("sse") {
            return Err(format!(
                "{path}: server '{name}': the legacy HTTP+SSE transport (\"type\": \"sse\") \
                 is not supported; use Streamable HTTP (\"url\")"
            ));
        }
        let command = match (url, v.get("command").and_then(Value::as_str)) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "{path}: server '{name}' has both 'command' and 'url'"
                ))
            }
            (Some(url), None) => {
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(format!(
                        "{path}: server '{name}': 'url' must start with http:// or https://"
                    ));
                }
                url.to_string()
            }
            (None, Some(command)) => {
                // In memory a URL occupies the command field. Reject it here
                // before a local environment could be sent as HTTP headers.
                if command.starts_with("http://") || command.starts_with("https://") {
                    return Err(format!(
                        "{path}: server '{name}': use 'url' and 'headers' for an HTTP server"
                    ));
                }
                command.to_string()
            }
            (None, None) => return Err(format!("{path}: Server '{name}' ohne 'command'")),
        };
        // URL servers: `headers` take the place of `args` and `env`.
        let args = v
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let env = v
            .get(if url.is_some() { "headers" } else { "env" })
            .and_then(Value::as_object)
            .map(|o| {
                o.iter()
                    .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let disabled = v.get("disabled").and_then(Value::as_bool).unwrap_or(false);
        let tools = v
            .get("tools")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        out.push(McpServerSpec {
            name: name.clone(),
            command,
            args,
            env,
            disabled,
            tools,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Sucht die PROJEKT-Ebene der MCP-Config: zuerst `<workspace>/.mcp.json`, dann
/// `./.mcp.json`, dann die `mcp.json`-Varianten. Gibt den ersten existierenden Pfad
/// zurück. Ergänzt wird das um die benutzerweite Ebene ([`user_mcp_config`]), die
/// [`McpHub::from_config`](super::McpHub::from_config) unabhängig davon immer mit einbezieht.
pub fn discover_mcp_config(workspace: &str) -> Option<String> {
    let candidates = [
        format!("{workspace}/.mcp.json"),
        ".mcp.json".to_string(),
        format!("{workspace}/mcp.json"),
        "mcp.json".to_string(),
    ];
    candidates
        .into_iter()
        .find(|p| std::path::Path::new(p).is_file())
}

/// Pfad der benutzerweiten `.mcp.json` (`<config_dir>/.mcp.json`, siehe
/// [`crate::config::config_dir`] — `$AGENTKIT_HOME`, sonst `~/.agentkit` bzw.
/// `%USERPROFILE%\.agentkit`). `None`, wenn kein Konfigurationsverzeichnis
/// ermittelbar ist ODER die Datei dort nicht existiert.
pub fn user_mcp_config() -> Option<String> {
    let dir = crate::config::config_dir()?;
    let path = dir.join(".mcp.json");
    path.is_file().then(|| path.to_string_lossy().into_owned())
}

/// Merged die benutzerweite und die projekt-/explizite Server-Liste zu einer
/// Ebene. Bei gleichem Servernamen gewinnt `project` (näher am Arbeitsverzeichnis
/// = spezifischer) — `user` liefert nur den Fallback für Server, die das Projekt
/// nicht kennt. Ergebnis alphabetisch sortiert (stabile Reihenfolge in
/// Listen/Panel, wie [`load_mcp_config`]). Reine Funktion OHNE `config_dir()`-
/// Aufruf — so bleibt sie ohne `std::env::set_var` testbar (Env-Variablen sind
/// prozessglobal und `set_var` ist in neueren Rust-Versionen `unsafe`).
pub(super) fn merge_specs(
    user: Vec<McpServerSpec>,
    project: Vec<McpServerSpec>,
) -> Vec<McpServerSpec> {
    let mut by_name: std::collections::BTreeMap<String, McpServerSpec> =
        user.into_iter().map(|s| (s.name.clone(), s)).collect();
    for s in project {
        by_name.insert(s.name.clone(), s);
    }
    // BTreeMap iteriert bereits in Schlüsselreihenfolge (= alphabetisch nach Name).
    by_name.into_values().collect()
}

/// Vergleicht zwei Pfade auf "dieselbe Datei" — kanonisiert, mit Fallback auf
/// String-Vergleich, falls `canonicalize` scheitert (z. B. Datei existiert
/// nicht). Nötig, weil `AGENTKIT_HOME` auf dasselbe Verzeichnis wie der
/// Workspace zeigen kann — dann wäre die benutzerweite `.mcp.json` dieselbe
/// Datei wie die projekt-/explizite und dürfte nicht doppelt geladen werden.
pub(super) fn same_file(a: &str, b: &str) -> bool {
    match (
        std::path::Path::new(a).canonicalize(),
        std::path::Path::new(b).canonicalize(),
    ) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}
