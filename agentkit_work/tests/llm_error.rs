//! `work run` with an `llm` closure that returns `Err`: the library reports the
//! message, exits with `ContextError` and leaves the store untouched.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, ExitCode, Llm};
use agentkit_work::{dispatch_with_io, LlmBuilder, WorkCliDeps};

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

fn deps<'a>(llm: &'a LlmBuilder<'a>) -> WorkCliDeps<'a> {
    WorkCliDeps {
        llm,
        approve: Arc::new(|_: &str| false),
        extra_tools: None,
        cancel: new_cancel(),
        graph: None,
        build_executor: None,
        system_extra: None,
        agent_setup: None,
        protect_paths: Vec::new(),
        allow_read: Vec::new(),
        trace: None,
    }
}

fn run_cli(argv: &[String], deps: WorkCliDeps<'_>) -> (ExitCode, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = dispatch_with_io(argv, deps, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

/// Every file below `dir` with its content.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let content = std::fs::read(&path).unwrap();
                files.insert(path.to_string_lossy().to_string(), content);
            }
        }
    }
    files
}

#[test]
fn run_with_failing_llm_builder_exits_context_error_without_lock() {
    let ws = std::env::temp_dir().join(format!("agentkit_work_llm_error_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().to_string();

    let ok = |_: &str, _: bool| Ok(Arc::new(FakeLlm::new(vec![])) as Arc<dyn Llm>);
    let (code, out, err) = run_cli(
        &args(&[
            "create",
            "--title",
            "Failing LLM",
            "--objective",
            "Synthetic project.",
            "-w",
            &ws_str,
        ]),
        deps(&ok),
    );
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();
    let before = snapshot(&ws);

    let failing = |_: &str, _: bool| Err("synthetic setup error".to_string());
    for verb in ["run", "resume"] {
        let (code, _out, err) = run_cli(
            &args(&[verb, &project_id, "-w", &ws_str, "-y"]),
            deps(&failing),
        );
        assert_eq!(code, ExitCode::ContextError, "{verb} stderr: {err}");
        assert!(
            err.contains("[ERROR] synthetic setup error"),
            "{verb} stderr: {err}"
        );
        let after = snapshot(&ws);
        assert!(
            !after.keys().any(|p| p.ends_with("work.lock")),
            "{verb}: work.lock left behind"
        );
        assert_eq!(before, after, "{verb}: store changed");
    }
    let _ = std::fs::remove_dir_all(&ws);
}
