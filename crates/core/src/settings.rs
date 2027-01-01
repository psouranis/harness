//! Machine-local settings kept beside profiles in `config.json`.
//!
//! `config.json` also holds folder links and unknown keys, so settings are read
//! as a JSON object and only known keys are interpreted here.

use crate::error::{Error, Result};
use crate::util::atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::env;
use std::fs;
use std::path::Path;

pub const DEFAULT_LOG_MAX_MESSAGES: usize = 500;
pub const DEFAULT_LOG_MAX_SESSIONS: usize = 200;
pub const MAX_LOG_MESSAGES: usize = 10_000;
pub const MAX_LOG_SESSIONS: usize = 1_000;

/// How many recent session logs and messages harn keeps in the activity store.
///
/// `max_messages` is the number of latest messages retained per session log.
/// `max_sessions` is the number of latest session logs retained per profile
/// owner (across all synced sources).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct LogLimits {
    pub max_messages: usize,
    pub max_sessions: usize,
}

impl Default for LogLimits {
    fn default() -> Self {
        Self {
            max_messages: DEFAULT_LOG_MAX_MESSAGES,
            max_sessions: DEFAULT_LOG_MAX_SESSIONS,
        }
    }
}

impl LogLimits {
    /// Load limits from `config.json` (`logs.max_messages`,
    /// `logs.max_sessions`) and then apply `HARNESSER_LOG_MAX_MESSAGES` /
    /// `HARNESSER_LOG_MAX_SESSIONS` overrides.
    pub fn load(config_dir: &Path) -> Result<Self> {
        let path = config_dir.join("config.json");
        let mut limits = match fs::read(&path) {
            Ok(bytes) => {
                let value: Value = serde_json::from_slice(&bytes)
                    .map_err(|err| Error::json(format!("parse {}", path.display()), err))?;
                Self::from_config(&value)?
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(err) => return Err(Error::io(format!("read {}", path.display()), err)),
        };
        if let Some(value) = env_value("HARNESSER_LOG_MAX_MESSAGES")? {
            limits.max_messages =
                valid_limit("HARNESSER_LOG_MAX_MESSAGES", value, MAX_LOG_MESSAGES)?;
        }
        if let Some(value) = env_value("HARNESSER_LOG_MAX_SESSIONS")? {
            limits.max_sessions =
                valid_limit("HARNESSER_LOG_MAX_SESSIONS", value, MAX_LOG_SESSIONS)?;
        }
        Ok(limits)
    }

    fn from_config(value: &Value) -> Result<Self> {
        let mut limits = Self::default();
        let Some(logs) = value.get("logs") else {
            return Ok(limits);
        };
        let logs = logs
            .as_object()
            .ok_or_else(|| Error::InvalidInput("config.json: logs must be an object".into()))?;
        if let Some(raw) = logs.get("max_messages") {
            limits.max_messages = config_limit("logs.max_messages", raw, MAX_LOG_MESSAGES)?;
        }
        if let Some(raw) = logs.get("max_sessions") {
            limits.max_sessions = config_limit("logs.max_sessions", raw, MAX_LOG_SESSIONS)?;
        }
        Ok(limits)
    }

    /// Check both limits against the supported ranges.
    pub fn validate(self) -> Result<Self> {
        valid_limit(
            "max_messages",
            self.max_messages.to_string(),
            MAX_LOG_MESSAGES,
        )?;
        valid_limit(
            "max_sessions",
            self.max_sessions.to_string(),
            MAX_LOG_SESSIONS,
        )?;
        Ok(self)
    }

    /// Save these limits into `config.json`, preserving folder links and any
    /// other keys already in the file.
    pub fn save(self, config_dir: &Path) -> Result<()> {
        let limits = self.validate()?;
        let path = config_dir.join("config.json");
        let mut config = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
                .map_err(|err| Error::json(format!("parse {}", path.display()), err))?
                .as_object()
                .cloned()
                .ok_or_else(|| {
                    Error::InvalidInput(format!("{} must contain a JSON object", path.display()))
                })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(err) => return Err(Error::io(format!("read {}", path.display()), err)),
        };
        let mut logs = match config.remove("logs") {
            Some(Value::Object(logs)) => logs,
            Some(_) => {
                return Err(Error::InvalidInput(
                    "config.json: logs must be an object".into(),
                ))
            }
            None => Map::new(),
        };
        logs.insert("max_messages".into(), Value::from(limits.max_messages));
        logs.insert("max_sessions".into(), Value::from(limits.max_sessions));
        config.insert("logs".into(), Value::Object(logs));
        let mut bytes = serde_json::to_vec_pretty(&Value::Object(config))?;
        bytes.push(b'\n');
        atomic_write(&path, &bytes, 0o644)
    }
}

fn env_value(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value.trim().to_string())),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => {
            Err(Error::InvalidInput(format!("{name} is not valid UTF-8")))
        }
    }
}

fn config_limit(name: &str, value: &Value, max: usize) -> Result<usize> {
    let raw = value
        .as_u64()
        .ok_or_else(|| Error::InvalidInput(format!("{name} must be a positive integer")))?;
    valid_limit(name, raw.to_string(), max)
}

fn valid_limit(name: &str, raw: String, max: usize) -> Result<usize> {
    let value: usize = raw
        .parse()
        .map_err(|_| Error::InvalidInput(format!("{name} must be a positive integer")))?;
    if !(1..=max).contains(&value) {
        return Err(Error::InvalidInput(format!(
            "{name} must be between 1 and {max}"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::temp_dir;

    #[test]
    fn reads_log_limits_from_config_and_defaults_missing_keys() {
        let dir = temp_dir("harn-settings");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(LogLimits::load(&dir).unwrap(), LogLimits::default());
        fs::write(
            dir.join("config.json"),
            r#"{"folders":{"/work":"lean"},"logs":{"max_messages":42,"max_sessions":7}}"#,
        )
        .unwrap();
        assert_eq!(
            LogLimits::load(&dir).unwrap(),
            LogLimits {
                max_messages: 42,
                max_sessions: 7,
            }
        );
        fs::write(dir.join("config.json"), r#"{"logs":{"max_messages":0}}"#).unwrap();
        assert!(LogLimits::load(&dir).is_err());
        fs::write(
            dir.join("config.json"),
            r#"{"logs":{"max_sessions":"many"}}"#,
        )
        .unwrap();
        assert!(LogLimits::load(&dir).is_err());
        fs::write(dir.join("config.json"), r#"{"logs":[]}"#).unwrap();
        assert!(LogLimits::load(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_limits_preserves_other_config_keys_and_validates() {
        let dir = temp_dir("harn-settings-save");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("config.json"),
            r#"{"folders":{"/work":"lean"},"theme":"nord","logs":{"keep":"me"}}"#,
        )
        .unwrap();
        LogLimits {
            max_messages: 25,
            max_sessions: 6,
        }
        .save(&dir)
        .unwrap();
        let value: Value =
            serde_json::from_slice(&fs::read(dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(value["folders"]["/work"], "lean");
        assert_eq!(value["theme"], "nord");
        assert_eq!(value["logs"]["keep"], "me");
        assert_eq!(value["logs"]["max_messages"], 25);
        assert_eq!(value["logs"]["max_sessions"], 6);
        assert_eq!(
            LogLimits::load(&dir).unwrap(),
            LogLimits {
                max_messages: 25,
                max_sessions: 6,
            }
        );
        assert!(LogLimits {
            max_messages: 0,
            max_sessions: 6,
        }
        .save(&dir)
        .is_err());
        assert!(LogLimits {
            max_messages: 25,
            max_sessions: MAX_LOG_SESSIONS + 1,
        }
        .save(&dir)
        .is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
