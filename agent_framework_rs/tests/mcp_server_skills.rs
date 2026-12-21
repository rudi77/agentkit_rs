use agentkit::{mcp_server, Skills, ToolRegistry};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

fn root(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("agentkit_mcp_{tag}_{}", std::process::id()));
    fs::create_dir_all(path.join("one")).unwrap();
    path
}

fn dialog(skills: &Skills, requests: &[Value]) -> Vec<Value> {
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let mut output = Vec::new();
    mcp_server::serve_with_skills(
        &ToolRegistry::new(),
        Some(skills),
        input.as_bytes(),
        &mut output,
        "test",
    )
    .unwrap();
    String::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn published_names_are_unique_and_uris_use_a_single_encoded_segment() {
    let path = root("names");
    let text = "---\nname: a/b %é\n---\nUse ${CLAUDE_SKILL_DIR}.";
    fs::write(path.join("one/SKILL.md"), text).unwrap();
    fs::create_dir_all(path.join("two")).unwrap();
    fs::write(path.join("two/SKILL.md"), "---\nname: a/b %é\n---\nShadow").unwrap();
    let uri = "agentkit://skills/a%2Fb%20%25%C3%A9";
    let replies = dialog(
        &Skills::new(path.to_str().unwrap()),
        &[
            json!({"id": 1, "method": "resources/list"}),
            json!({"id": 2, "method": "resources/read", "params": {"uri": uri}}),
            json!({"id": 3, "method": "prompts/list"}),
            json!({"id": 4, "method": "prompts/get", "params": {"name": "a/b %é"}}),
            json!({"id": 5, "method": "prompts/get", "params": {"name": "a/b %é", "arguments": {"arguments": "ignored?"}}}),
        ],
    );
    assert_eq!(
        replies[0]["result"]["resources"].as_array().unwrap().len(),
        1
    );
    assert_eq!(replies[0]["result"]["resources"][0]["uri"], uri);
    assert_eq!(replies[1]["result"]["contents"][0]["text"], text);
    assert_eq!(
        replies[2]["result"]["prompts"],
        json!([{"name":"a/b %é", "description":""}])
    );
    assert_eq!(
        replies[3]["result"]["messages"][0]["content"]["text"],
        "Use ${CLAUDE_SKILL_DIR}."
    );
    assert_eq!(replies[4]["error"]["code"], -32602);
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn invalid_requests_are_rpc_errors_and_notifications_stay_silent() {
    let path = root("errors");
    fs::write(path.join("one/SKILL.md"), "Check $ARGUMENTS.").unwrap();
    let replies = dialog(
        &Skills::new(path.to_str().unwrap()),
        &[
            json!({"method": "prompts/get"}),
            json!({"id": "missing", "method": "resources/read", "params": {"uri":"agentkit://skills/../other"}}),
            json!({"id": 2, "method": "resources/read", "params": {"uri": 1}}),
            json!({"id": 3, "method": "resources/list", "params": {"cursor": "bogus"}}),
            json!({"id": 4, "method": "prompts/get", "params": {"name":"unknown"}}),
            json!({"id": 5, "method": "prompts/get", "params": {"name":"one","arguments":{"arguments":1}}}),
            json!({"id": 6, "method": "prompts/get", "params": {"name":"one","arguments":{"other":"x"}}}),
            json!({"id": 7, "method": "prompts/get", "params": {"name":"one","arguments":null}}),
            json!({"id": 8, "method": "prompts/get", "params": {"name":"one"}}),
            json!({"id": 9, "method": "resources/subscribe"}),
        ],
    );
    assert_eq!(replies.len(), 9);
    assert_eq!(replies[0]["id"], "missing");
    assert_eq!(replies[0]["error"]["code"], -32002);
    for reply in &replies[1..7] {
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    assert_eq!(
        replies[7]["result"]["messages"][0]["content"]["text"],
        "Check ."
    );
    assert_eq!(replies[8]["error"]["code"], -32601);
    fs::remove_dir_all(path).unwrap();
}

#[test]
fn empty_catalog_skips_invalid_documents_and_links_outside_the_root() {
    let path = root("empty");
    fs::write(path.join("one/SKILL.md"), [0xff]).unwrap();
    fs::create_dir_all(path.join("two")).unwrap();
    fs::write(path.join("two/SKILL.md"), "---\nname: ''\n---\nNo name").unwrap();
    #[cfg(unix)]
    let outside = root("outside");
    #[cfg(unix)]
    {
        fs::write(outside.join("one/SKILL.md"), "Private").unwrap();
        std::os::unix::fs::symlink(outside.join("one"), path.join("link")).unwrap();
    }
    let replies = dialog(
        &Skills::new(path.to_str().unwrap()),
        &[
            json!({"id": 1, "method": "resources/list"}),
            json!({"id": 2, "method": "resources/templates/list"}),
            json!({"id": 3, "method": "prompts/list"}),
        ],
    );
    assert_eq!(replies[0]["result"], json!({"resources": []}));
    assert_eq!(replies[1]["result"], json!({"resourceTemplates": []}));
    assert_eq!(replies[2]["result"], json!({"prompts": []}));
    fs::remove_dir_all(path).unwrap();
    #[cfg(unix)]
    fs::remove_dir_all(outside).unwrap();
}

#[test]
fn oversized_prompt_expansions_fail_without_interrupting_the_session() {
    let path = root("expansion");
    fs::write(path.join("one/SKILL.md"), "$ARGUMENTS".repeat(100)).unwrap();
    let request = |id, arg: &str| json!({"id":id, "method":"prompts/get", "params":{"name":"one","arguments":{"arguments":arg}}});
    let replies = dialog(
        &Skills::new(path.to_str().unwrap()),
        &[
            request(1, &"x".repeat(1024 * 1024)),
            // Each NUL needs six bytes on the wire, even though it fits in one byte in memory.
            request(2, &"\0".repeat(64 * 1024)),
            request(3, "ok"),
        ],
    );
    assert_eq!(replies.len(), 3);
    for reply in &replies[..2] {
        assert_eq!(reply["error"]["code"], -32602);
        assert!(reply.get("result").is_none());
    }
    assert_eq!(
        replies[2]["result"]["messages"][0]["content"]["text"],
        "ok".repeat(100)
    );
    fs::remove_dir_all(path).unwrap();
}
