//! Exercise the stdio server with agentkit's own client, without a model.

use agentkit::MCPClient;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

fn connect(root: &Path, options: &[&str]) -> MCPClient {
    let mut args = vec![
        "mcp-serve",
        "--demo",
        "--no-mcp",
        "-w",
        root.to_str().unwrap(),
    ];
    args.extend_from_slice(options);
    MCPClient::connect(
        env!("CARGO_BIN_EXE_agentkit"),
        &args,
        Some(&[(
            "AGENTKIT_HOME".into(),
            root.join("home").display().to_string(),
        )]),
    )
    .unwrap()
}

fn write_skill(root: &Path, folder: &str, text: &str) {
    let dir = root.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("SKILL.md"), text).unwrap();
}

#[test]
fn shared_skills_are_resources_and_renderable_prompts_without_exposing_tools() {
    let root = std::env::temp_dir().join(format!("agentkit_share_skills_{}", std::process::id()));
    let shared = root.join("shared");
    let text = "---\nname: review\ndescription: Check a change\n---\nReview $ARGUMENTS.\n";
    write_skill(&shared, "one", text);
    write_skill(&root.join("home/skills"), "private", "Private");
    let client = connect(
        &root,
        &["--skills", shared.to_str().unwrap(), "--expose-skills"],
    );
    assert_eq!(client.tools.len(), 1);
    assert_eq!(client.tools[0]["name"], "agentkit");
    assert_eq!(
        client.server_capabilities(),
        &json!({"tools": {}, "resources": {}, "prompts": {}})
    );
    std::fs::remove_file(shared.join("one/SKILL.md")).unwrap();
    let uri = "agentkit://skills/review";
    assert_eq!(
        client.list_resources().unwrap(),
        [json!({
            "uri": uri, "name": "review", "description": "Check a change", "mimeType": "text/markdown"
        })]
    );
    assert_eq!(
        client.read_resource(uri).unwrap(),
        [json!({
            "uri": uri, "mimeType": "text/markdown", "text": text
        })]
    );
    let prompts = client.list_prompts().unwrap();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["name"], "review");
    assert_eq!(prompts[0]["arguments"][0]["name"], "arguments");
    let args = BTreeMap::from([("arguments".into(), "the patch".into())]);
    let prompt = client.get_prompt("review", &args).unwrap();
    assert_eq!(
        prompt,
        json!({
            "description": "Check a change",
            "messages": [{"role": "user", "content": {"type": "text", "text": "Review the patch.\n"}}]
        })
    );
    drop(client);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn selecting_agent_skills_alone_does_not_publish_them() {
    let root = std::env::temp_dir().join(format!("agentkit_private_skills_{}", std::process::id()));
    write_skill(&root, "private", "Private");
    for extra in [
        vec![],
        vec!["--expose-tools"],
        vec!["--system", "--expose-skills"],
        vec!["--", "--expose-skills"],
    ] {
        let mut options = vec!["--skills", root.to_str().unwrap()];
        options.extend(extra);
        let client = connect(&root, &options);
        assert_eq!(client.server_capabilities(), &json!({"tools": {}}));
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn publication_requires_an_explicit_source_even_with_installed_skills() {
    let root = std::env::temp_dir().join(format!("agentkit_no_source_{}", std::process::id()));
    write_skill(&root.join("skills"), "private", "Private");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .env("AGENTKIT_HOME", &root)
        .args(["mcp-serve", "--demo", "--no-mcp", "--expose-skills"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--skills DIR"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn only_a_profile_option_can_select_a_profile_for_publication() {
    let root = std::env::temp_dir().join(format!("agentkit_share_profile_{}", std::process::id()));
    write_skill(&root, "private", "Private");
    let profile = root.join("private.json");
    std::fs::write(&profile, json!({"skills": root}).to_string()).unwrap();
    for args in [
        vec!["--system=--profile"],
        vec!["--system", "--profile"],
        vec!["--system", "--text=--profile"],
        vec!["--demo=--profile"],
        vec!["--resume=--profile"],
        vec!["--", "--profile"],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agentkit"))
            .env("AGENTKIT_HOME", root.join("home"))
            .args(["mcp-serve", "--demo", "--no-mcp", "--expose-skills"])
            .args(&args)
            .arg(&profile)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{args:?}");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private.json"));
    }
    let option = format!("--profile={}", profile.display());
    let client = connect(&root, &["--expose-skills", "--system=--profile", &option]);
    assert_eq!(client.list_prompts().unwrap()[0]["name"], "private");
    drop(client);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn full_server_help_keeps_all_common_options() {
    let help = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_agentkit"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(
        help(&["mcp-serve", "--help", "all"]),
        help(&["--help", "all"])
    );
    assert!(help(&["mcp-serve", "--help"]).contains("--expose-skills"));
}

#[test]
fn unpublished_skills_reject_direct_requests_even_for_known_names() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let root = std::env::temp_dir().join(format!("agentkit_private_rpc_{}", std::process::id()));
    write_skill(&root, "private", "Private");
    // The bundled client checks capabilities locally. Send requests on the wire.
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentkit"))
        .env("AGENTKIT_HOME", root.join("home"))
        .args(["mcp-serve", "--demo", "--no-mcp", "--skills"])
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let requests = [
        ("resources/list", json!({})),
        ("resources/templates/list", json!({})),
        ("resources/read", json!({"uri":"agentkit://skills/private"})),
        ("prompts/list", json!({})),
        ("prompts/get", json!({"name":"private"})),
    ];
    let mut input = child.stdin.take().unwrap();
    for (id, (method, params)) in requests.iter().enumerate() {
        let msg = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params});
        writeln!(input, "{msg}").unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let replies = String::from_utf8(output.stdout).unwrap();
    assert_eq!(replies.lines().count(), requests.len());
    for (id, line) in replies.lines().enumerate() {
        let reply: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"]["code"], -32601);
        assert!(reply.get("result").is_none());
    }
    std::fs::remove_dir_all(root).unwrap();
}
