//! Application settings loaded from an optional TOML file.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::logging::LogLevel;

/// Application settings. Every field has a default, so an absent file is valid.
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub logging: LoggingConfig,
}

/// The `[logging]` table.
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub level: LogLevel,
}

/// Failure to load a configuration file.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {}", .path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("invalid config file {}", .path.display())]
    Parse {
        path: PathBuf,
        // Boxed: `toml::de::Error` is large and would bloat every `Result`.
        source: Box<toml::de::Error>,
    },
}

impl Config {
    /// Loads the file at `path`, or returns defaults if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error naming `path` if the file exists but cannot be read, is
    /// not valid TOML, or contains unknown keys or invalid values. Unknown keys
    /// are rejected so that typos are not silently ignored.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|source| ConfigError::Parse {
                path: path.to_owned(),
                source: Box::new(source),
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Read {
                path: path.to_owned(),
                source,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_text(text: &str) -> (tempfile::TempDir, Result<Config, ConfigError>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let result = Config::load(&path);
        (dir, result)
    }

    #[test]
    fn missing_file_yields_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load(&dir.path().join("absent.toml")).unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.logging.level, LogLevel::Info);
    }

    #[test]
    fn empty_file_yields_defaults() {
        assert_eq!(load_text("").1.unwrap(), Config::default());
    }

    #[test]
    fn reads_the_logging_level() {
        let config = load_text("[logging]\nlevel = \"debug\"\n").1.unwrap();
        assert_eq!(config.logging.level, LogLevel::Debug);
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(load_text("[logging]\nlevl = \"debug\"\n").1.is_err());
        assert!(load_text("[telemetry]\nenabled = true\n").1.is_err());
    }

    #[test]
    fn rejects_an_invalid_level() {
        assert!(load_text("[logging]\nlevel = \"loud\"\n").1.is_err());
    }

    #[test]
    fn parse_errors_name_the_file() {
        let (dir, result) = load_text("not toml ===");
        let message = result.unwrap_err().to_string();
        assert!(message.contains(&*dir.path().join("config.toml").to_string_lossy()));
    }

    #[test]
    fn unreadable_path_is_a_read_error_not_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            Config::load(dir.path()),
            Err(ConfigError::Read { .. })
        ));
    }
}
