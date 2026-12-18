//! Provider choice of `work run`: `--provider`, else `AGENTKIT_PROVIDER`, else
//! `auto`. Own test binary because the test changes the process environment —
//! exactly one test here, so no parallel access to the variable.

use std::sync::{Arc, Mutex};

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

/// Result of one `work run`: the provider the `llm` closure was built with
/// (`None` = not built), the exit code and stderr.
struct RunOutcome {
    provider: Option<String>,
    code: ExitCode,
    err: String,
}

/// Creates a fresh project and calls `work run` with `extra`.
fn provider_of_run(name: &str, extra: &[&str]) -> RunOutcome {
    let ws = std::env::temp_dir().join(format!(
        "agentkit_work_provider_{name}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let seen = Mutex::new(Vec::new());
    let record = |p: &str, _demo: bool| {
        seen.lock().unwrap().push(p.to_string());
        Ok(Arc::new(FakeLlm::new(vec![])) as Arc<dyn Llm>)
    };
    let (code, out, err) = run_cli(
        &args(&[
            "create",
            "--title",
            "Anbieter",
            "--objective",
            "Synthetisches Vorhaben.",
            "-w",
            &ws_str,
        ]),
        deps(&record),
    );
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();
    let mut argv = vec!["run", project_id.as_str(), "-w", ws_str.as_str(), "-y"];
    argv.extend_from_slice(extra);
    let (code, _out, err) = run_cli(&args(&argv), deps(&record));
    let _ = std::fs::remove_dir_all(&ws);
    let provider = seen.lock().unwrap().first().cloned();
    RunOutcome {
        provider,
        code,
        err,
    }
}

fn assert_rejected(outcome: RunOutcome, value: &str) {
    assert_eq!(
        outcome.provider, None,
        "unknown provider must not build an LLM"
    );
    assert_eq!(
        outcome.code,
        ExitCode::GeneralError,
        "stderr: {}",
        outcome.err
    );
    let expected = format!(
        "[FEHLER] Unbekannter Anbieter »{value}« — gültig: auto, azure, openai, \
         openai/responses, anthropic, demo."
    );
    assert!(outcome.err.contains(&expected), "stderr: {}", outcome.err);
}

#[test]
fn run_prefers_flag_then_environment_then_auto() {
    let previous = std::env::var("AGENTKIT_PROVIDER").ok();

    std::env::remove_var("AGENTKIT_PROVIDER");
    assert_eq!(
        provider_of_run("unset", &[]).provider.as_deref(),
        Some("auto")
    );

    std::env::set_var("AGENTKIT_PROVIDER", " OpenAI ");
    assert_eq!(
        provider_of_run("env", &[]).provider.as_deref(),
        Some("openai")
    );
    assert_eq!(
        provider_of_run("flag", &["--provider", "anthropic"])
            .provider
            .as_deref(),
        Some("anthropic")
    );

    std::env::set_var("AGENTKIT_PROVIDER", "openai/responses");
    assert_eq!(
        provider_of_run("responses", &[]).provider.as_deref(),
        Some("openai/responses")
    );

    // Blank like in the main CLI: unknown provider, no fallback to `auto`.
    std::env::set_var("AGENTKIT_PROVIDER", "  ");
    assert_rejected(provider_of_run("blank", &[]), "");

    std::env::set_var("AGENTKIT_PROVIDER", "opnai");
    assert_rejected(provider_of_run("unknown_env", &[]), "opnai");

    // `--demo`: the provider is irrelevant, a bad env value must not stop it.
    assert_eq!(
        provider_of_run("demo_env", &["--demo"]).provider.as_deref(),
        Some("demo")
    );

    std::env::remove_var("AGENTKIT_PROVIDER");
    assert_rejected(
        provider_of_run("unknown_flag", &["--provider", "antropic"]),
        "antropic",
    );
    assert_eq!(
        provider_of_run("demo_flag", &["--provider", "antropic", "--demo"])
            .provider
            .as_deref(),
        Some("demo")
    );

    match previous {
        Some(v) => std::env::set_var("AGENTKIT_PROVIDER", v),
        None => std::env::remove_var("AGENTKIT_PROVIDER"),
    }
}
