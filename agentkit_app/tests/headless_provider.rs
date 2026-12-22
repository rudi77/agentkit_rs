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
        for text in [MISSING, "azure", "anthropic", "config init", "--demo"] {
            assert!(err.contains(text), "{args:?}: {err}");
        }
    }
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
