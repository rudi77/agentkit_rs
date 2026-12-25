//! A line the system cannot take as an environment variable is skipped, and the
//! program starts (issue #577).

use std::process::{Command, Stdio};

#[test]
fn an_invalid_variable_is_named_and_skipped() {
    let dir = std::env::temp_dir().join(format!("agentkit_bad_env_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config = r#"{"env": {"": "x", "A=B": "x", "NUL": "a\u0000b"}}"#;
    for (env_file, config, names) in [
        ("=foo\nA=x\0y\n", "{}", &["\"\"", "\"A\""][..]),
        ("", config, &["\"\"", "\"A=B\"", "\"NUL\""][..]),
    ] {
        std::fs::write(dir.join(".env"), env_file).unwrap();
        std::fs::write(dir.join("config.json"), config).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_agentkit"))
            .args(["-p", "--demo", "--no-graph", "hi"])
            .env("AGENTKIT_HOME", &dir)
            .env_remove("A")
            .current_dir(&dir)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        for name in names {
            let line = format!("{name} is not a valid environment variable");
            assert!(stderr.contains(&line), "{line}: {stderr}");
        }
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// The name of a model goes into a variable as well.
#[test]
fn a_named_model_the_system_cannot_take_is_ignored() {
    let config = r#"{"models": {"bad": {"provider": "openai", "model": "a\u0000b"},
        "good": {"provider": "openai", "model": "ab"}}}"#;
    let models = agentkit::config::models_from(&serde_json::from_str(config).unwrap());
    let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["good"]);
}
