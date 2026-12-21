//! Exercise the real CLI and provider adapters against loopback only.
#![cfg(feature = "openai")]

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};

fn run(provider: &str, responses: &[(u16, &str)], expected: &str) -> Vec<(String, Value)> {
    let dir = std::env::temp_dir().join(
        format!(
            "agentkit_fallback_{provider}_{}_{}",
            responses.len(),
            std::process::id()
        )
        .replace('/', "-"),
    );
    std::fs::create_dir_all(&dir).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let replies: Vec<_> = responses.iter().map(|(status, body)| {
        format!("HTTP/1.1 {status} X\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }).collect();
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for reply in replies {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut path = String::new();
            reader.read_line(&mut path).unwrap();
            let mut length = 0;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            requests.push((path, serde_json::from_slice(&body).unwrap()));
            socket.write_all(reply.as_bytes()).unwrap();
        }
        requests
    });

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentkit"));
    cmd.current_dir(&dir)
        .stdin(Stdio::null())
        .env("AGENTKIT_HOME", dir.join("home"))
        .env("AGENTKIT_CONNECT_RETRY", "0")
        .env("OPENAI_BASE_URL", &url)
        .env("OPENAI_API_KEY", "dummy")
        .env("OPENAI_FALLBACK_MODELS", " primary, backup, ,backup, last ")
        .env("OPENAI_MAX_OUTPUT_TOKENS", "256")
        .env_remove("OPENAI_WIRE_API")
        .env("AZURE_OPENAI_ENDPOINT", &url)
        .env("AZURE_OPENAI_API_KEY", "dummy")
        .env("AZURE_OPENAI_FALLBACK_DEPLOYMENTS", "backup")
        .env("ANTHROPIC_API_KEY", "dummy")
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_FALLBACK_MODELS", "backup")
        .args([
            "--provider",
            provider,
            "--model",
            "primary",
            "--tools",
            "none",
            "--cache",
            "cache",
            "-p",
            "task",
        ]);
    let output = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    if responses.len() > 1 {
        assert!(stderr.contains("trying "), "{stderr}");
        assert!(
            !dir.join("cache").exists(),
            "cached a fallback under the primary"
        );
    } else {
        assert!(dir.join("cache").read_dir().unwrap().next().is_some());
        // The server is gone. Only a hit can reproduce the answer.
        let hit = cmd.output().unwrap();
        assert!(hit.status.success());
        assert_eq!(hit.stdout, output.stdout);
    }
    std::fs::remove_dir_all(dir).unwrap();
    server.join().unwrap()
}

const CHAT: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";

#[test]
fn ordered_models_keep_request_options_and_skip_cache_writes() {
    let requests = run("openai", &[(429, "{}"), (529, "{}"), (200, CHAT)], "ok");
    let mut original = requests[0].1.clone();
    assert_eq!(original["max_completion_tokens"], 256);
    for ((_, body), model) in requests.iter().zip(["primary", "backup", "last"]) {
        original["model"] = model.into();
        assert_eq!(body, &original);
    }
}

#[test]
fn responses_keeps_its_wire_when_an_error_code_reports_overload() {
    let busy = "data: {\"type\":\"error\",\"error\":{\"type\":\"server_error\",\"code\":\"overloaded\"}}\n\n";
    let ok = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{}}\n\n",
    );
    let requests = run("openai/responses", &[(200, busy), (200, ok)], "ok");
    for (path, body) in &requests {
        assert!(path.starts_with("POST /responses "));
        assert_eq!(body["max_output_tokens"], 256);
    }
    assert_eq!(requests[1].1["model"], "backup");
}

#[test]
fn primary_success_still_uses_the_cache() {
    run("openai", &[(200, CHAT)], "ok");
}

#[test]
fn azure_changes_the_deployment_in_the_url_and_body() {
    let requests = run("azure", &[(529, "{}"), (200, CHAT)], "ok");
    for ((path, body), model) in requests.iter().zip(["primary", "backup"]) {
        assert!(path.contains(&format!("/deployments/{model}/chat/completions?")));
        assert_eq!(body["model"], model);
    }
}

#[test]
fn anthropic_overload_event_before_any_delta_uses_the_next_model() {
    let busy = "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n";
    let ok = concat!(
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let requests = run("anthropic", &[(200, busy), (200, ok)], "ok");
    assert_eq!(requests[0].1["model"], "primary");
    assert_eq!(requests[1].1["model"], "backup");
}
