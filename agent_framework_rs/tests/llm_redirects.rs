//! The model clients do not follow redirects: the API key stays at the
//! configured address, and the answer is an error the user can act on.
#![cfg(feature = "openai")]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

use agentkit::{AnthropicLlm, Llm, OpenAiLlm};
use serde_json::json;

/// Answers `requests` with a redirect to `location`, then ends.
fn redirect(location: String, requests: usize) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for _ in 0..requests {
            let (mut sock, _) = listener.accept().unwrap();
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
        }
    });
    (url, server)
}

#[test]
fn a_redirect_is_an_error_and_not_followed() {
    type Client = fn(&str) -> Arc<dyn Llm>;
    let clients: [Client; 3] = [
        |url| Arc::new(OpenAiLlm::compatible(url, "key", "m")),
        |url| Arc::new(OpenAiLlm::azure(url, "key", "m", "v")),
        |url| Arc::new(AnthropicLlm::new("key", "m").with_base_url(url)),
    ];
    let ask = [json!({"role": "user", "content": "hi"})];
    for client in clients {
        // Another host name, and nobody listens there: a client that follows
        // the redirect ends with a connection error instead of the 302.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let location = format!("http://localhost:{port}/other?signature=x");
        // One request each: a redirect is not worth a retry.
        let (url, server) = redirect(location, 2);
        let llm = client(&url);
        let errors = [
            llm.stream(&ask, None).err().expect("stream"),
            llm.complete(&ask, None).expect_err("complete"),
        ];
        for error in errors {
            assert!(error.starts_with("HTTP 302"), "{error}");
            assert!(error.contains("/other"), "names the target: {error}");
            assert!(!error.contains("signature"), "{error}");
        }
        server.join().unwrap();
    }
}
