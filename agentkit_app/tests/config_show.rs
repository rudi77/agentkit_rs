//! `agentkit config show` judges the provider like a run does. Offline: the
//! command sends no request.
#![cfg(feature = "openai")]

mod loopback;

use loopback::{command, setup, stderr};

const LOOPBACK: &str = "http://127.0.0.1:9";

#[test]
fn config_show_accepts_exactly_the_providers_a_run_would_use() {
    let blank_azure = [
        ("AZURE_OPENAI_API_KEY", " "),
        ("AZURE_OPENAI_ENDPOINT", LOOPBACK),
        ("AZURE_OPENAI_DEPLOYMENT", "d"),
    ];
    let anthropic = [
        ("ANTHROPIC_API_KEY", "dummy"),
        ("ANTHROPIC_BASE_URL", LOOPBACK),
    ];
    type Env<'a> = &'a [(&'a str, &'a str)];
    let cases: [(Env, i32, &str); 5] = [
        (&[], 3, "No provider"),
        (&[("OPENAI_API_KEY", "")], 3, "No provider"),
        (&blank_azure, 3, "No provider"),
        (&anthropic, 0, "Anthropic is set up"),
        (
            &[("OPENAI_BASE_URL", LOOPBACK)],
            0,
            "compatible OpenAI server",
        ),
    ];
    for (nr, (env, code, shown)) in cases.into_iter().enumerate() {
        let dir = setup(&format!("config_show_{nr}"), "{}");
        let o = command(&dir, None, &["config", "show"])
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(code), "{env:?}: {}", stderr(&o));
        let text = String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr);
        assert!(text.contains(shown), "{env:?}: {text}");

        // The same environment for a run: only a missing provider ends it with
        // exit 3. With a usable one the used up budget ends it, before any request.
        #[cfg(feature = "work")]
        {
            let work = |args: &[&str]| {
                command(&dir, None, args)
                    .envs(env.iter().copied())
                    .output()
                    .unwrap()
            };
            let create = ["work", "create", "--title", "p", "--objective", "o"];
            let created = work(&[&create[..], &["--max-wall-time", "0"]].concat());
            assert!(created.status.success(), "{}", stderr(&created));
            let run = work(&["work", "run", "p"]);
            let refused = run.status.code() == Some(3);
            assert_eq!(refused, code == 3, "{env:?}: {}", stderr(&run));
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
