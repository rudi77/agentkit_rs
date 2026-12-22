//! `agentkit config show` judges the provider like a run does. Offline: the
//! command sends no request.
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, setup, stderr};

const LOOPBACK: &str = "http://127.0.0.1:9";
/// Neither an endpoint nor a deployment.
const AZURE_KEY: (&str, &str) = ("AZURE_OPENAI_API_KEY", "dummy");
const ANTHROPIC_KEY: (&str, &str) = ("ANTHROPIC_API_KEY", "dummy");
const RESPONSES: (&str, &str) = ("OPENAI_WIRE_API", "responses");

struct Case {
    env: &'static [(&'static str, &'static str)],
    config: &'static str,
    code: i32,
    shown: &'static str,
}

const fn case(
    env: &'static [(&'static str, &'static str)],
    code: i32,
    shown: &'static str,
) -> Case {
    let config = "{}";
    Case {
        env,
        config,
        code,
        shown,
    }
}

const CASES: &[Case] = &[
    case(&[], 3, "No model provider is set up"),
    case(&[("OPENAI_API_KEY", "")], 3, "No model provider is set up"),
    case(
        &[
            ("AZURE_OPENAI_API_KEY", " "),
            ("AZURE_OPENAI_ENDPOINT", LOOPBACK),
            ("AZURE_OPENAI_DEPLOYMENT", "d"),
        ],
        3,
        "No model provider is set up",
    ),
    case(&[ANTHROPIC_KEY], 0, "Anthropic is set up"),
    case(
        &[("OPENAI_BASE_URL", LOOPBACK)],
        0,
        "compatible OpenAI server",
    ),
    // The key selects Azure for the check of the wire format, whatever else
    // is usable.
    case(&[AZURE_KEY, ANTHROPIC_KEY], 0, "Anthropic is set up"),
    case(&[AZURE_KEY, ANTHROPIC_KEY, RESPONSES], 3, "Responses API"),
    // A named provider counts alone.
    case(
        &[("AGENTKIT_PROVIDER", "azure"), ANTHROPIC_KEY],
        3,
        "»azure«",
    ),
    case(
        &[("AGENTKIT_PROVIDER", "Anthropic"), ANTHROPIC_KEY],
        0,
        "`anthropic`",
    ),
    case(&[("AGENTKIT_PROVIDER", "demo")], 0, "scripted answers"),
    Case {
        env: &[ANTHROPIC_KEY],
        config: r#"{"provider": "openai"}"#,
        code: 3,
        shown: "»openai«",
    },
];

#[test]
fn config_show_and_a_headless_run_give_the_same_verdict() {
    for (nr, case) in CASES.iter().enumerate() {
        let dir = setup(&format!("config_show_{nr}"), case.config);
        let agentkit = |args: &[&str]| {
            command(&dir, None, args)
                .envs(case.env.iter().copied())
                .output()
                .unwrap()
        };
        let what = format!("{:?} {}", case.env, case.config);
        let o = agentkit(&["config", "show"]);
        assert_eq!(o.status.code(), Some(case.code), "{what}: {}", stderr(&o));
        let text = String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr);
        assert!(text.contains(case.shown), "{what}: {text}");

        // The same environment for a headless one-shot. The missing file ends an
        // accepted one before any request.
        let o = agentkit(&["-p", "hi", "-f", "missing.txt"]);
        let shown = if case.code == 3 {
            case.shown
        } else {
            "missing.txt"
        };
        assert_eq!(o.status.code(), Some(3), "{what}: {}", stderr(&o));
        assert!(stderr(&o).contains(shown), "{what}: {}", stderr(&o));

        // And for a work run. The used up budget ends an accepted
        // one before any request.
        #[cfg(feature = "work")]
        {
            let create = ["work", "create", "--title", "p", "--objective", "o"];
            let created = agentkit(&[&create[..], &["--max-wall-time", "0"]].concat());
            assert!(created.status.success(), "{}", stderr(&created));
            let run = agentkit(&["work", "run", "p"]);
            let out = String::from_utf8_lossy(&run.stdout);
            if case.code == 3 {
                assert_eq!(run.status.code(), Some(3), "{what}: {}", stderr(&run));
                assert!(
                    stderr(&run).contains(case.shown),
                    "{what}: {}",
                    stderr(&run)
                );
            } else {
                assert_eq!(run.status.code(), Some(1), "{what}: {}", stderr(&run));
                assert!(out.contains("budget_exceeded"), "{what}: {out}");
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// A run refuses an unknown name as a bad option, before the check itself.
#[test]
fn config_show_refuses_an_unknown_provider() {
    let dir = setup("config_show_unknown", "{}");
    let o = command(&dir, None, &["config", "show"])
        .env("AGENTKIT_PROVIDER", "opnai")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3));
    assert!(stderr(&o).contains("»opnai«"), "{}", stderr(&o));
    std::fs::remove_dir_all(&dir).ok();
}
