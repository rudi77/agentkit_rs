//! `gateway.json`: who may talk to the agent, and where it works.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::Access;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub telegram: TelegramConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    /// The environment variable `AGENTKIT_TELEGRAM_TOKEN` takes precedence.
    pub token: Option<String>,
    /// Address of a self-hosted Bot API server.
    pub api: Option<String>,
    users: HashSet<Id>,
    chats: HashMap<String, PathBuf>,
}

/// Telegram IDs are numbers, but JSON object keys are strings. Both spellings
/// are accepted everywhere.
#[derive(Deserialize, PartialEq, Eq, Hash)]
#[serde(untagged)]
enum Id {
    Number(i64),
    Text(String),
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

impl TelegramConfig {
    /// The checked access rules. A wrong directory is reported at the start
    /// and not in the chat.
    pub fn access(&self) -> Result<Access, String> {
        for (chat, dir) in &self.chats {
            if !dir.is_absolute() || !dir.is_dir() {
                return Err(format!(
                    "chat {chat}: {} is not an absolute path of a directory",
                    dir.display()
                ));
            }
        }
        let users = self.users.iter().map(|id| match id {
            Id::Number(n) => n.to_string(),
            Id::Text(t) => t.clone(),
        });
        Ok(Access {
            users: users.collect(),
            chats: self.chats.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(v: serde_json::Value) -> Result<Config, String> {
        serde_json::from_value(v).map_err(|e| e.to_string())
    }

    #[test]
    fn ids_may_be_numbers_or_strings_and_directories_are_checked() {
        let dir = std::env::temp_dir();
        let config = parse(json!({"telegram": {"users": [1, "2"], "chats": {"-5": dir}}})).unwrap();
        let access = config.telegram.access().unwrap();
        assert!(access.users.contains("1") && access.users.contains("2"));
        assert_eq!(access.chats["-5"], dir);

        for bad in ["relative", "/does/not/exist"] {
            let config = parse(json!({"telegram": {"users": [1], "chats": {"1": bad}}})).unwrap();
            assert!(config.telegram.access().unwrap_err().contains("chat 1"));
        }
    }

    /// A typo in `users` must not silently change who has access.
    #[test]
    fn unknown_and_missing_keys_are_errors() {
        assert!(parse(json!({"telegram": {"users": [1], "chats": {}, "user": [2]}})).is_err());
        assert!(parse(json!({"telegram": {"chats": {}}})).is_err());
    }
}
