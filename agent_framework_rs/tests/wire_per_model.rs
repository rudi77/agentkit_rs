//! Leitungsformat je Modell-Eintrag: `openai/responses` spricht die Responses
//! API, `openai` bleibt bei Chat Completions (Auto), `/model` wechselt den
//! Endpunkt mit. Eigene Test-Binary, weil die Prozess-Umgebung gesetzt wird
//! (`switch_model` liest sie). Tests einer Binary laufen parallel: wer die
//! Umgebung ändert, hält [`EnvGuard`] und stellt sie am Ende wieder her.

#![cfg(feature = "openai")]

use std::io::{Read, Write};
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use serde_json::{json, Value};

/// Lokaler Server: beantwortet `n` Verbindungen und liefert Pfad und Modell
/// jedes Requests. `/responses` antwortet; Chat Completions lehnt mit dem 400
/// ab, der auf `/v1/responses` verweist — Auto wechselt darauf, Chat nicht.
fn serve(n: usize) -> (String, std::thread::JoinHandle<Vec<(String, String)>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        (0..n)
            .map(|_| {
                let (mut sock, _) = listener.accept().unwrap();
                let (path, body) = read_request(&mut sock);
                let (status, reply) = if path.ends_with("/responses") {
                    let ok = json!({"output": [{"type": "message",
                        "content": [{"type": "output_text", "text": "ok"}]}]});
                    ("200 OK", ok.to_string())
                } else {
                    let wants = r#"{"error":{"message":"Not supported in /v1/chat/completions. Use /v1/responses."}}"#;
                    ("400 Bad Request", wants.to_string())
                };
                write!(
                    sock,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
                (path, body["model"].as_str().unwrap_or("").to_string())
            })
            .collect()
    });
    (format!("http://127.0.0.1:{port}/v1"), handle)
}

fn read_request(sock: &mut std::net::TcpStream) -> (String, Value) {
    let mut request = Vec::new();
    let mut buf = [0u8; 4096];
    let (head, mut payload) = loop {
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
    while payload.len() < len {
        let n = sock.read(&mut buf).unwrap();
        payload.extend_from_slice(&buf[..n]);
    }
    let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
    (path, serde_json::from_slice(&payload).unwrap())
}

/// Serialisiert Tests, die die Prozess-Umgebung ändern, und stellt die
/// genannten Variablen beim Drop auf ihren alten Stand zurück.
struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl EnvGuard {
    fn new(vars: &[&'static str]) -> Self {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = vars.iter().map(|&k| (k, std::env::var(k).ok())).collect();
        EnvGuard { saved, _lock: lock }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn entry(name: &str, provider: &str, model: &str) -> agentkit::ModelEntry {
    agentkit::ModelEntry {
        name: name.into(),
        provider: provider.into(),
        model: model.into(),
    }
}

#[test]
fn model_entry_carries_wire_format() {
    let _env = EnvGuard::new(&[
        "OPENAI_BASE_URL",
        "OPENAI_API_KEY",
        "OPENAI_WIRE_API",
        "OPENAI_REASONING_EFFORT",
        "OPENAI_MODEL",
    ]);
    let (root, server) = serve(4);
    std::env::set_var("OPENAI_BASE_URL", &root);
    std::env::remove_var("OPENAI_API_KEY");
    std::env::remove_var("OPENAI_WIRE_API");
    std::env::remove_var("OPENAI_REASONING_EFFORT");
    let models = vec![
        entry("sol", "openai/responses", "m-sol"),
        entry("terra", "openai", "m-terra"),
    ];
    let switch = agentkit::SwitchLlm::new(Arc::new(FakeLlm::new(vec![])), "fake:alt");
    let ask = [json!({"role": "user", "content": "x"})];

    // Eintrag `openai/responses`: Responses API ohne --wire-api.
    let label = agentkit::demo::switch_model(&switch, &models, "sol", None).unwrap();
    assert!(label.starts_with("openai/responses:m-sol"), "{label}");
    agentkit::Llm::complete(&switch, &ask, None).unwrap();

    // Eintrag `openai`: bleibt Auto — zuerst Chat Completions, nach dem 400
    // derselbe Request auf der Responses API.
    let label = agentkit::demo::switch_model(&switch, &models, "terra", None).unwrap();
    assert!(label.starts_with("openai:m-terra"), "{label}");
    agentkit::Llm::complete(&switch, &ask, None).unwrap();

    // Und zurück: der Wechsel nimmt wieder die Responses API.
    agentkit::demo::switch_model(&switch, &models, "sol", None).unwrap();
    agentkit::Llm::complete(&switch, &ask, None).unwrap();

    assert_eq!(
        server.join().unwrap(),
        [
            ("/v1/responses".to_string(), "m-sol".to_string()),
            ("/v1/chat/completions".to_string(), "m-terra".to_string()),
            ("/v1/responses".to_string(), "m-terra".to_string()),
            ("/v1/responses".to_string(), "m-sol".to_string()),
        ]
    );

    // `openai` mit ausdrücklichem `chat` bleibt erlaubt.
    std::env::set_var("OPENAI_WIRE_API", "chat");
    assert!(agentkit::demo::switch_model(&switch, &models, "terra", None).is_ok());
    // Ausdrückliches `chat` widerspricht `openai/responses`: kein Wechsel —
    // Label und `OPENAI_MODEL` bleiben beim bisherigen Modell.
    let e = agentkit::demo::switch_model(&switch, &models, "sol", None).unwrap_err();
    assert!(e.contains("openai/responses"), "{e}");
    assert!(
        switch.label().starts_with("openai:m-terra"),
        "{}",
        switch.label()
    );
    assert_eq!(std::env::var("OPENAI_MODEL").unwrap(), "m-terra");
}

/// Die Config-Vorlage bleibt gültiges JSON und nennt den neuen Anbieter.
#[test]
fn config_template_parses_and_names_openai_responses() {
    let vorlage: Value = serde_json::from_str(agentkit::CONFIG_TEMPLATE).unwrap();
    assert!(vorlage["//models"]
        .as_str()
        .unwrap()
        .contains("openai/responses"));
}
