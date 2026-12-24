//! HTTP-Adapter hinter dem Feature `http` (ureq, synchron): Anthropic-Compaction-Backend und
//! Webhook-Promotion-Senke. Credentials kommen ausschließlich vom Host (Non-Goal N5);
//! ctxman ruft NIEMALS das LLM des Agents auf (Non-Goal N1) — dies ist das ctxman-eigene,
//! günstige Compaction-Backend.

use std::time::Duration;

use serde_json::json;

use crate::compaction::{
    CompactionModel, CompactionRequest, CompactionResult, WindowItem, FACT_EXTRACTION_TEMPLATE_ID,
};
use crate::error::CtxmanError;
use crate::promotion::{PromotedFact, PromotionSink};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounds the silence between two reads or writes, not the whole call. Without it
/// ureq waits forever, and the host with it. Generous: a model can take minutes
/// before it answers.
const IO_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(300)
};

/// A POST that follows no redirects: they would send the API key to wherever
/// the answer points, even to plain http, and turn the POST into a GET without
/// the body.
fn post(url: &str) -> ureq::Request {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(IO_TIMEOUT)
        .timeout_write(IO_TIMEOUT)
        .build()
        .post(url)
}

/// ureq hands a redirect that is not followed back as a success.
fn send_json(request: ureq::Request, body: serde_json::Value) -> Result<ureq::Response, String> {
    match request.send_json(body) {
        Ok(resp) if resp.status() >= 300 => Err(format!(
            "HTTP {}: redirects are not followed",
            resp.status()
        )),
        Ok(resp) => Ok(resp),
        Err(e) => Err(e.to_string()),
    }
}

/// Compaction-LLM-Adapter für die Anthropic Messages API (Spec §8; Port von
/// `AnthropicCompactionModel.cs`). Zustandslos.
pub struct AnthropicCompactionModel {
    pub base_url: String,
    pub api_key: String,
    pub api_version: String,
    pub max_tokens: u32,
}

impl AnthropicCompactionModel {
    pub fn new(api_key: &str) -> Self {
        AnthropicCompactionModel {
            base_url: "https://api.anthropic.com".to_string(),
            api_key: api_key.to_string(),
            api_version: "2023-06-01".to_string(),
            max_tokens: 1024,
        }
    }

    /// Keep these templates in sync with CompactionPrompts.cs.
    fn resolve_system_prompt(template_id: &str) -> &'static str {
        match template_id {
            FACT_EXTRACTION_TEMPLATE_ID => FACT_EXTRACTION_PROMPT,
            _ => SUMMARIZE_PROMPT,
        }
    }

    fn build_user_content(window: &[WindowItem]) -> String {
        window
            .iter()
            .map(|item| match item.label() {
                Some(label) => format!("{label}\n{}", item.content),
                None => item.content.clone(),
            })
            .collect::<Vec<_>>()
            .join("\n\n---\n\n")
    }
}

/// Each new summary replaces the previous one, so it must carry forward earlier findings.
const SUMMARIZE_PROMPT: &str = "Summarize the following segments of an agent's context so that \
the agent can continue its work WITHOUT the original segments. If they contain an earlier \
summary (kind compaction_summary), carry its content over completely — it is replaced by \
yours. Use these sections (terse bullet points, but complete facts; omit empty sections):\n\
GOAL: the task in one sentence.\n\
DONE: what has been done.\n\
CHANGED: artifacts that were changed (e.g. files) — what changed.\n\
FINDINGS: facts that are still needed (causes, locations, commands that work).\n\
FAILED ATTEMPTS: what did not work and why — so it is not repeated.\n\
OPEN: what to do next.";

/// An empty response tells the promotion step there are no durable facts to write.
const FACT_EXTRACTION_PROMPT: &str = "Extract the durable facts from the segments below — \
decisions, constraints and learned invariants that remain true beyond this conversation — as a \
concise bulleted list. If there are none, reply with an empty response: no text at all, not \
even \"none\".";

/// A partial summary must never replace the original segments.
fn summary_from_response(
    parsed: &serde_json::Value,
    max_tokens: u32,
    template_id: &str,
) -> Result<String, CtxmanError> {
    if parsed["stop_reason"] == "max_tokens" {
        return Err(CtxmanError::Compaction(format!(
            "Response truncated at max_tokens={max_tokens} for template {template_id}"
        )));
    }
    if parsed["stop_reason"] == "model_context_window_exceeded" {
        return Err(CtxmanError::Compaction(format!(
            "Response truncated at the end of the context window for template {template_id}"
        )));
    }
    Ok(parsed["content"]
        .as_array()
        .and_then(|blocks| {
            blocks
                .iter()
                .find(|b| b["type"] == "text")
                .and_then(|b| b["text"].as_str())
        })
        .unwrap_or_default()
        .to_string())
}

impl CompactionModel for AnthropicCompactionModel {
    fn summarize(&self, request: &CompactionRequest) -> Result<CompactionResult, CtxmanError> {
        let body = json!({
            "model": request.model,
            "max_tokens": self.max_tokens,
            "system": Self::resolve_system_prompt(&request.prompt_template_id),
            "messages": [{ "role": "user", "content": Self::build_user_content(&request.window) }],
        });

        // Spec §8: Auth via x-api-key + anthropic-version (Non-Goal N5 — aus Konfiguration).
        let http = post(&format!(
            "{}/v1/messages",
            self.base_url.trim_end_matches('/')
        ))
        .set("x-api-key", &self.api_key)
        .set("anthropic-version", &self.api_version);
        let response = send_json(http, body).map_err(CtxmanError::Compaction)?;

        let parsed: serde_json::Value = response
            .into_json()
            .map_err(|e| CtxmanError::Compaction(e.to_string()))?;

        let summary = summary_from_response(&parsed, self.max_tokens, &request.prompt_template_id)?;

        Ok(CompactionResult { summary })
    }
}

/// Webhook-Implementierung von [`PromotionSink`] (Spec §3.3 / §5; Port von
/// `WebhookPromotionSink.cs`): POST `{ fact, source_session, source_turn, kind }` (snake_case)
/// an die per-Session konfigurierte `promotion.sink.url`. Write-only (Non-Goal N2);
/// HTTP-Fehler propagieren als [`CtxmanError::Promotion`] — Retry obliegt dem Aufrufer.
pub struct WebhookPromotionSink;

impl PromotionSink for WebhookPromotionSink {
    fn write(&self, fact: &PromotedFact, sink_url: &str) -> Result<(), CtxmanError> {
        let body = serde_json::to_value(fact).expect("PromotedFact ist serialisierbar");
        send_json(post(sink_url), body).map_err(CtxmanError::Promotion)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Answers one request with a redirect to another host name, where nobody
    /// listens: following it ends with a connection error instead of the 302.
    fn redirecting() -> (String, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let location = format!("http://localhost:{}/", closed.local_addr().unwrap().port());
        drop(closed);
        let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", first.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut sock, _) = first.accept().unwrap();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim().to_lowercase();
                if let Some(n) = line.strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
                if line.is_empty() {
                    break;
                }
            }
            reader.read_exact(&mut vec![0; length]).unwrap();
            write!(
                sock,
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        (url, server)
    }

    /// The key and the facts stay at the configured address.
    #[test]
    fn a_redirect_is_an_error_and_not_followed() {
        let (url, server) = redirecting();
        let mut model = AnthropicCompactionModel::new("key");
        model.base_url = url;
        let request = CompactionRequest {
            window: Vec::new(),
            prompt_template_id: "default-v1".into(),
            model: "m".into(),
        };
        let err = model.summarize(&request).unwrap_err().to_string();
        assert!(err.contains("HTTP 302"), "{err}");
        server.join().unwrap();

        let (url, server) = redirecting();
        let fact = PromotedFact {
            fact: "f".into(),
            source_session: "s".into(),
            source_turn: 1,
            kind: "decision".into(),
        };
        let err = WebhookPromotionSink
            .write(&fact, &url)
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP 302"), "{err}");
        server.join().unwrap();
    }

    /// A server that accepts the connection but never answers must not block the
    /// host for good.
    #[test]
    fn a_silent_server_is_an_error() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let mut model = AnthropicCompactionModel::new("key");
        model.base_url = url.clone();
        let request = CompactionRequest {
            window: Vec::new(),
            prompt_template_id: "default-v1".into(),
            model: "m".into(),
        };
        let fact = PromotedFact {
            fact: "f".into(),
            source_session: "s".into(),
            source_turn: 1,
            kind: "decision".into(),
        };
        let (done, results) = std::sync::mpsc::channel();
        let summary_done = done.clone();
        std::thread::spawn(move || summary_done.send(model.summarize(&request).is_err()));
        std::thread::spawn(move || done.send(WebhookPromotionSink.write(&fact, &url).is_err()));
        for _ in 0..2 {
            assert!(results.recv_timeout(Duration::from_secs(30)).unwrap());
        }
    }

    #[test]
    fn rejects_truncated_summaries_and_facts() {
        let parsed = json!({
            "content": [{ "type": "text", "text": "GOAL: partial" }],
            "stop_reason": "max_tokens",
        });
        for template in ["default-v1", FACT_EXTRACTION_TEMPLATE_ID] {
            let err = summary_from_response(&parsed, 1024, template).unwrap_err();
            assert!(err.to_string().contains("max_tokens"), "{err}");
        }
    }

    #[test]
    fn rejects_a_summary_cut_off_by_the_context_window() {
        let parsed = json!({
            "content": [{ "type": "text", "text": "GOAL: partial" }],
            "stop_reason": "model_context_window_exceeded",
        });
        let err = summary_from_response(&parsed, 1024, "default-v1").unwrap_err();
        assert!(err.to_string().contains("context window"), "{err}");
    }

    #[test]
    fn returns_complete_summary() {
        let parsed = json!({
            "content": [{ "type": "text", "text": "GOAL: done" }],
            "stop_reason": "end_turn",
        });
        assert_eq!(
            summary_from_response(&parsed, 1024, "default-v1").unwrap(),
            "GOAL: done"
        );
    }

    #[test]
    fn includes_tool_name_in_compaction_input() {
        let content = AnthropicCompactionModel::build_user_content(&[WindowItem {
            content: r#"{"cmd":"cargo test"}"#.into(),
            kind: Some("tool_call".into()),
            source: Some("run_shell".into()),
        }]);
        assert!(content.starts_with("[tool_call: run_shell]\n"), "{content}");
    }

    #[test]
    fn allows_empty_fact_extraction() {
        let prompt = AnthropicCompactionModel::resolve_system_prompt(FACT_EXTRACTION_TEMPLATE_ID);
        assert!(prompt.contains("reply with an empty response"));
    }
}
