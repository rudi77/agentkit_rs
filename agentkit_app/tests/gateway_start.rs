//! What `agentkit gateway` checks before it serves a chat.
#![cfg(all(feature = "gateway", feature = "openai"))]

mod loopback;

use loopback::{command, setup, stderr};
use serde_json::json;

/// #721: settings that would end each agent process at its start.
#[test]
fn settings_that_no_agent_starts_with_are_refused() {
    let dir = setup("gateway_start", "{}");
    let config = dir.join("gateway.json");
    let telegram = json!({"token": "1:x", "api": "http://127.0.0.1:1", "users": [7],
        "chats": {"7": dir.to_str().unwrap()}});
    std::fs::write(&config, json!({"telegram": telegram}).to_string()).unwrap();
    std::fs::write(dir.join("broken.json"), "{").unwrap();
    for (options, reason) in [
        (
            &["--provider", "azure", "--wire-api", "responses"][..],
            "azure",
        ),
        (&["--swarm", "--swarm-spec", "missing.json"], "missing.json"),
        (&["--swarm", "--swarm-spec", "broken.json"], "broken.json"),
    ] {
        let mut args = vec!["gateway", "--config", config.to_str().unwrap()];
        args.extend(options);
        let out = command(&dir, Some("http://127.0.0.1:1"), &args)
            .output()
            .unwrap();
        let error = stderr(&out);
        assert_eq!(out.status.code(), Some(3), "{options:?}: {error}");
        assert!(
            error.to_lowercase().contains(reason),
            "{options:?}: {error}"
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}
