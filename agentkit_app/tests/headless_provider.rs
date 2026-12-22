//! A headless run without a provider ends with exit 3 instead of a scripted
//! demo answer. Offline: no case gets as far as a model.

mod loopback;

use loopback::{command, setup, stderr};
use std::io::Write;
use std::process::{Output, Stdio};

const MISSING: &str = "No model provider is set up";

/// Runs with an environment that names no provider; `stdin` is piped.
fn run(name: &str, args: &[&str], stdin: &str) -> Output {
    let dir = setup(name, "{}");
    let mut child = command(&dir, None, args)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // The run may end before it reads its input.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    let o = child.wait_with_output().unwrap();
    std::fs::remove_dir_all(&dir).ok();
    o
}

#[test]
fn headless_runs_without_a_provider_exit_3() {
    let cases: [(&[&str], &str); 5] = [
        (&["-p", "hi"], ""),
        (&["summarize"], "piped text"),
        (&["--each", "-p", "hi"], "line\n"),
        (&["--check", "is it so?"], ""),
        (&["--format", "json", "hi"], ""),
    ];
    for (args, stdin) in cases {
        let o = run("headless_missing", args, stdin);
        assert_eq!(o.status.code(), Some(3), "{args:?}: {}", stderr(&o));
        assert!(o.stdout.is_empty(), "{args:?}");
        let err = stderr(&o);
        let details: &[&str] = if cfg!(feature = "openai") {
            &["azure", "anthropic", "config init"]
        } else {
            &["without the feature `openai`"]
        };
        for text in [&[MISSING, "--demo"], details].concat() {
            assert!(err.contains(text), "{args:?}: {err}");
        }
    }
}

/// The provider of a configured model counts like `--provider`.
#[test]
fn an_unknown_provider_of_a_configured_model_exits_3() {
    let config = r#"{"models": {"fast": {"provider": "opnai", "model": "m"}}}"#;
    let dir = setup("headless_alias", config);
    let o = command(&dir, None, &["--model", "fast", "-p", "hi"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert!(o.stdout.is_empty());
    assert!(stderr(&o).contains("»opnai«"), "{}", stderr(&o));
    std::fs::remove_dir_all(&dir).ok();
}

/// A refused run leaves no figures of an earlier one behind.
#[test]
fn a_refused_run_removes_the_usage_file_of_an_earlier_run() {
    let dir = setup("headless_usage", "{}");
    let usage = dir.join("ws/usage.json");
    std::fs::write(&usage, "{}").unwrap();
    let o = command(&dir, None, &["-p", "hi", "--usage-file", "usage.json"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
    assert!(!usage.exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// The same for the checks of `config.json`, which come before all others.
#[test]
fn a_run_refused_for_its_config_removes_the_usage_file_too() {
    let models = r#"{"models": {"fast": {"provider": "opnai", "model": "m"}}}"#;
    let limits = r#"{"swarm_max_tokens": "many"}"#;
    let key = [("OPENAI_API_KEY", "test"), ("OPENAI_MODEL", "m")];
    let cases: [(&str, &[&str], &str); 2] = [
        (models, &["--model", "fast"], "opnai"),
        (
            limits,
            &["--provider", "openai", "--swarm"],
            "swarm_max_tokens",
        ),
    ];
    for (config, extra, reason) in cases {
        // Without the feature no provider is usable, so nothing reads the limits.
        if config == limits && !cfg!(feature = "openai") {
            continue;
        }
        let dir = setup("headless_usage_config", config);
        let usage = dir.join("ws/usage.json");
        std::fs::write(&usage, "{}").unwrap();
        let args = [extra, &["-p", "hi", "--usage-file", "usage.json"]].concat();
        let o = command(&dir, None, &args).envs(key).output().unwrap();
        assert_eq!(o.status.code(), Some(3), "{}", stderr(&o));
        assert!(stderr(&o).contains(reason), "{}", stderr(&o));
        assert!(!usage.exists(), "{reason}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// A server and the REPL write no usage file, so they leave that of a run alone.
#[test]
fn servers_and_the_repl_keep_the_usage_file() {
    let config = r#"{"models": {"fast": {"provider": "opnai", "model": "m"}}}"#;
    let dir = setup("headless_usage_kept", config);
    let usage = dir.join("ws/usage.json");
    std::fs::write(&usage, "{}").unwrap();
    let starts: [(&[&str], i32); 3] = [
        (&["mcp-serve", "--model", "fast"], 3),
        (&["acp", "--model", "fast"], 3),
        (&["--repl", "--demo", "--no-graph"], 0),
    ];
    for (args, exit) in starts {
        let args = [args, &["--usage-file", "usage.json"]].concat();
        let o = command(&dir, None, &args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(exit), "{args:?}: {}", stderr(&o));
        assert!(usage.exists(), "{args:?}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn demo_chosen_explicitly_and_the_repl_still_run() {
    let cases: [(&[&str], &str); 3] = [
        (&["--demo", "-p", "hi"], ""),
        (&["--provider", "demo", "-p", "hi"], ""),
        (&["--repl"], "/exit\n"),
    ];
    for (args, stdin) in cases {
        let o = run("headless_demo", args, stdin);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", stderr(&o));
        assert!(!stderr(&o).contains(MISSING), "{args:?}");
    }
}
