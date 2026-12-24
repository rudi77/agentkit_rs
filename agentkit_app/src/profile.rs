//! The settings of a profile: `--profile FILE`, `agentkit run NAME` and the
//! commands of a plugin share one list of keys and one type per key.
//!
//! An unknown key or a value of the wrong type is an error. A profile that
//! asks for `dry_run: yes` must not run without that protection.

use serde_json::Value;

/// What a setting takes.
#[derive(Clone, Copy)]
enum Kind {
    Text,
    Bool,
    /// Whole number up to this limit.
    Number(u64),
    /// Seconds, or text with a unit (`5m`).
    Duration,
    /// Text (`"none"`, `"read_file, grep"`) or a list of texts.
    TextOrList,
    List,
    /// A path, or `false` to switch it off.
    PathOrOff,
    /// The object `strategy_params`.
    StrategyParams,
}

const COUNT: Kind = Kind::Number(usize::MAX as u64);

const KEYS: &[(&str, Kind)] = &[
    ("name", Kind::Text),
    ("description", Kind::Text),
    ("system", Kind::Text),
    ("system_file", Kind::Text),
    ("workspace", Kind::Text),
    ("skills", Kind::Text),
    ("agents", Kind::Text),
    ("plugin_dir", Kind::Text),
    ("provider", Kind::Text),
    ("model", Kind::Text),
    ("strategy", Kind::Text),
    ("strategy_params", Kind::StrategyParams),
    ("max_steps", COUNT),
    ("token_limit", Kind::Number(u64::MAX)),
    ("shell_timeout", Kind::Number(u64::MAX)),
    ("timeout", Kind::Duration),
    ("format", Kind::Text),
    ("schema", Kind::Text),
    ("cache", Kind::Text),
    ("session", Kind::Text),
    ("tools", Kind::TextOrList),
    ("hooks", Kind::Text),
    ("mcp_config", Kind::Text),
    ("mcp", Kind::List),
    ("allow_read", Kind::List),
    ("no_mcp", Kind::Bool),
    ("no_subagents", Kind::Bool),
    ("swarm", Kind::Bool),
    ("no_swarm", Kind::Bool),
    ("no_project_instructions", Kind::Bool),
    ("verify", Kind::Bool),
    ("check", Kind::Bool),
    ("demo", Kind::Bool),
    ("dry_run", Kind::Bool),
    ("ctx", Kind::PathOrOff),
    ("ctx_budget", Kind::Number(u32::MAX as u64)),
    ("graph", Kind::PathOrOff),
    ("graph_readonly", Kind::Bool),
];

const STRATEGY_PARAMS: &[(&str, Kind)] = &[
    ("max_plan_steps", COUNT),
    ("plan_max_steps", COUNT),
    ("step_max_steps", COUNT),
    ("max_rework_per_step", COUNT),
    ("max_replans", COUNT),
    ("reflect", Kind::Bool),
];

fn kind(keys: &[(&str, Kind)], key: &str) -> Option<Kind> {
    keys.iter().find(|(k, _)| *k == key).map(|(_, kind)| *kind)
}

/// The value of a frontmatter line in the type its key takes. Text that does
/// not fit stays text, so [`check`] can report it.
pub fn from_frontmatter(key: &str, value: String) -> Value {
    let parsed = match kind(KEYS, key) {
        Some(Kind::Text | Kind::TextOrList) => None,
        Some(Kind::List) => {
            let items = value.split(',').map(str::trim).filter(|x| !x.is_empty());
            Some(items.collect())
        }
        _ => match value.as_str() {
            "true" => Some(Value::Bool(true)),
            "false" => Some(Value::Bool(false)),
            n => n.parse::<u64>().ok().map(Value::from),
        },
    };
    parsed.unwrap_or(Value::String(value))
}

/// Checks the settings of a profile. `null` counts as not set, but not for a
/// switch: whoever writes `"dry_run": null` may expect the protection.
pub fn check(profile: &Value) -> Result<(), String> {
    let settings = profile
        .as_object()
        .ok_or("a profile must be a JSON object")?;
    settings
        .iter()
        .try_for_each(|(key, value)| check_setting(key, value))
}

/// Checks one setting of a profile.
pub fn check_setting(key: &str, value: &Value) -> Result<(), String> {
    check_in(KEYS, key, value)
}

fn check_in(keys: &[(&str, Kind)], key: &str, value: &Value) -> Result<(), String> {
    let shown = || agentkit::one_line(&agentkit::printable_line(key), 60);
    let Some(kind) = kind(keys, key) else {
        let known: Vec<&str> = keys.iter().map(|(k, _)| *k).collect();
        return Err(format!(
            "unknown setting \"{}\" (known: {})",
            shown(),
            known.join(", ")
        ));
    };
    let texts = |v: &Value| {
        v.as_array()
            .is_some_and(|xs| xs.iter().all(Value::is_string))
    };
    let (ok, expected) = match kind {
        Kind::Text => (value.is_string(), "a text"),
        Kind::Bool => (value.is_boolean(), "true or false"),
        Kind::Number(max) => (
            value.as_u64().is_some_and(|n| n <= max),
            "a whole number that is not negative and not too large",
        ),
        Kind::Duration => (
            value.is_number() || value.is_string(),
            "seconds or a text like \"5m\"",
        ),
        Kind::TextOrList => (
            value.is_string() || texts(value),
            "a text or a list of texts",
        ),
        Kind::List => (texts(value), "a list of texts"),
        Kind::PathOrOff => (
            value.is_string() || value == &Value::Bool(false),
            "a path or false",
        ),
        Kind::StrategyParams => {
            if let Some(params) = value.as_object() {
                return params.iter().try_for_each(|(k, v)| {
                    check_in(STRATEGY_PARAMS, k, v).map_err(|e| format!("strategy_params: {e}"))
                });
            }
            (false, "an object")
        }
    };
    if ok || (value.is_null() && !matches!(kind, Kind::Bool)) {
        Ok(())
    } else {
        Err(format!("setting \"{}\" must be {expected}", shown()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_wrong_type_is_an_error() {
        for (key, value) in [
            ("dry_run", json!("true")),
            ("dry_run", json!(1)),
            ("dry_run", json!(null)),
            ("max_steps", json!("3")),
            ("max_steps", json!(-3)),
            ("max_steps", json!(2.5)),
            ("ctx_budget", json!(1u64 << 32)),
            ("mcp", json!("git")),
            ("allow_read", json!(["a", 1])),
            ("tools", json!(false)),
            ("graph", json!(true)),
            ("timeout", json!(true)),
            ("model", json!(5)),
            ("strategy_params", json!([])),
            ("strategy_params", json!({"reflect": "yes"})),
            ("strategy_params", json!({"max_step": 3})),
        ] {
            let error = check(&json!({ key: value })).unwrap_err();
            assert!(error.contains(key), "{error}");
        }
    }

    #[test]
    fn an_unknown_key_is_an_error_that_names_the_known_ones() {
        for key in ["protect_paths", "dry-run", "Dry_Run"] {
            let error = check(&json!({ key: true })).unwrap_err();
            assert!(error.contains(key) && error.contains("dry_run"), "{error}");
        }
        assert!(check(&json!(["dry_run"])).is_err());
    }

    #[test]
    fn a_valid_profile_passes() {
        let profile = json!({
            "description": "x", "system": "x", "max_steps": 3, "timeout": 1.5,
            "tools": ["grep"], "mcp": [], "graph": false, "ctx": "dir", "model": null,
            "strategy_params": {"max_replans": 0, "reflect": true},
        });
        check(&profile).unwrap();
    }

    #[test]
    fn frontmatter_takes_the_type_of_its_key() {
        let of = |key: &str, value: &str| from_frontmatter(key, value.to_string());
        // A directory named 2024 is a text, not a number.
        assert_eq!(of("workspace", "2024"), "2024");
        assert_eq!(of("session", "true"), "true");
        assert_eq!(of("max_steps", "5"), 5);
        assert_eq!(of("dry_run", "true"), true);
        assert_eq!(of("graph", "false"), false);
        assert_eq!(of("mcp", "a, b,"), json!(["a", "b"]));
        assert!(check_setting("dry_run", &of("dry_run", "yes")).is_err());
    }
}
