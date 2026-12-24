//! A coding tool does not run without its required arguments (issue #596).

use agentkit::{CodingTools, ToolRegistry};
use serde_json::{json, Value};

/// An empty string for a missing `content` or `new` would delete text and
/// report success.
#[test]
fn a_missing_argument_is_an_error_and_changes_nothing() {
    let dir = std::env::temp_dir().join(format!("agentkit_required_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("a.txt");
    std::fs::write(&file, "keep this").unwrap();
    let mut tools = ToolRegistry::new();
    CodingTools::new(dir.to_str().unwrap(), true).register(&mut tools, None);
    let call = |name: &str, args: Value| tools.call(name, args).unwrap();

    for (tool, args, problem) in [
        (
            "write_file",
            json!({"path": "a.txt"}),
            "'content' is missing",
        ),
        (
            "write_file",
            json!({"path": "a.txt", "text": "x"}),
            "'content' is missing",
        ),
        (
            "write_file",
            json!({"path": "a.txt", "content": {"x": 1}}),
            "'content' must be a string",
        ),
        ("write_file", json!({"content": "x"}), "'path' is missing"),
        (
            "edit_file",
            json!({"path": "a.txt", "old": "keep "}),
            "'new' is missing",
        ),
        (
            "edit_file",
            json!({"path": "a.txt", "old": null, "new": "x"}),
            "'old' is missing",
        ),
        ("read_file", json!({}), "'path' is missing"),
        ("grep", json!({"path": "."}), "'pattern' is missing"),
        (
            "run_shell",
            json!({"cmd": "echo x"}),
            "'command' is missing",
        ),
    ] {
        let result = call(tool, args.clone());
        assert!(
            result.starts_with("ERROR: ") && result.contains(problem),
            "{tool} {args}: {result}"
        );
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep this");

    // An empty string of the model is no mistake.
    let args = json!({"path": "a.txt", "old": "keep ", "new": ""});
    assert!(!call("edit_file", args).starts_with("ERROR"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "this");
    call("write_file", json!({"path": "a.txt", "content": ""}));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "");
    std::fs::remove_dir_all(&dir).ok();
}
