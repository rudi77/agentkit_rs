//! Anbieterwahl von `work run`: `--provider`, sonst `AGENTKIT_PROVIDER`, sonst
//! `auto`. Eigene Test-Binary, weil der Test die Prozess-Umgebung ändert —
//! genau ein Test hier, also kein paralleler Zugriff auf die Variable.

use std::sync::{Arc, Mutex};

use agentkit::testing::FakeLlm;
use agentkit::{new_cancel, ExitCode, Llm};
use agentkit_work::{dispatch_with_io, WorkCliDeps};

fn args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| s.to_string()).collect()
}

/// Deps, deren `llm`-Closure den übergebenen Anbieter aufzeichnet.
fn deps_recording(seen: Arc<Mutex<Vec<String>>>) -> WorkCliDeps<'static> {
    let f: &'static dyn Fn(&str, bool) -> Arc<dyn Llm> =
        Box::leak(Box::new(move |p: &str, _demo: bool| {
            seen.lock().unwrap().push(p.to_string());
            Arc::new(FakeLlm::new(vec![])) as Arc<dyn Llm>
        }));
    WorkCliDeps {
        llm: f,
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

fn run_cli(argv: &[String], deps: WorkCliDeps<'static>) -> (ExitCode, String, String) {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = dispatch_with_io(argv, deps, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

/// Legt ein frisches Vorhaben an und ruft `work run` mit `extra` auf; liefert
/// den Anbieter, mit dem die `llm`-Closure gebaut wurde (`None` = nicht gebaut).
fn provider_of_run(name: &str, extra: &[&str]) -> (Option<String>, String) {
    let ws = std::env::temp_dir().join(format!(
        "agentkit_work_provider_{name}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&ws);
    std::fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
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
        deps_recording(seen.clone()),
    );
    assert_eq!(code, ExitCode::Success, "stderr: {err}");
    let project_id = out.trim().to_string();
    let mut argv = vec!["run", project_id.as_str(), "-w", ws_str.as_str(), "-y"];
    argv.extend_from_slice(extra);
    let (_code, _out, err) = run_cli(&args(&argv), deps_recording(seen.clone()));
    let _ = std::fs::remove_dir_all(&ws);
    let first = seen.lock().unwrap().first().cloned();
    (first, err)
}

#[test]
fn run_nimmt_flag_vor_umgebung_vor_auto() {
    let vorher = std::env::var("AGENTKIT_PROVIDER").ok();

    std::env::remove_var("AGENTKIT_PROVIDER");
    assert_eq!(provider_of_run("ohne", &[]).0.as_deref(), Some("auto"));

    std::env::set_var("AGENTKIT_PROVIDER", " OpenAI ");
    assert_eq!(provider_of_run("env", &[]).0.as_deref(), Some("openai"));
    assert_eq!(
        provider_of_run("flag", &["--provider", "anthropic"])
            .0
            .as_deref(),
        Some("anthropic")
    );

    std::env::set_var("AGENTKIT_PROVIDER", "openai/responses");
    assert_eq!(
        provider_of_run("responses", &[]).0.as_deref(),
        Some("openai/responses")
    );

    std::env::set_var("AGENTKIT_PROVIDER", "");
    assert_eq!(provider_of_run("leer", &[]).0.as_deref(), Some("auto"));

    std::env::set_var("AGENTKIT_PROVIDER", "opnai");
    let (gebaut, err) = provider_of_run("unbekannt", &[]);
    assert_eq!(gebaut, None, "unbekannter Anbieter darf kein LLM bauen");
    assert!(
        err.contains(
            "Unbekannter Anbieter »opnai« — gültig: auto, azure, openai, openai/responses, \
             anthropic, demo."
        ),
        "stderr: {err}"
    );

    match vorher {
        Some(v) => std::env::set_var("AGENTKIT_PROVIDER", v),
        None => std::env::remove_var("AGENTKIT_PROVIDER"),
    }
}
