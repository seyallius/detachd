//! Application settings loaded from an optional TOML file.

use std::{
    io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use crate::{
    adapters::{claude::run::Profile, telegram::settings::TelegramSettings},
    logging::LogLevel,
};

/// Application settings. Every field has a default, so an absent file is valid.
#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub logging: LoggingConfig,
    /// Messaging is off unless this table is present.
    pub telegram: Option<TelegramSettings>,
    /// Remote execution. Defaults are safe: edit profile, four runs at once.
    pub execution: ExecutionConfig,
}

/// The `[execution]` table.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionConfig {
    /// Tool ceiling of remote runs: `read-only`, `edit` (default) or `full`.
    pub profile: Profile,
    /// Most remote runs at once, across sessions.
    pub concurrency: NonZeroUsize,
    /// Absolute path of the Claude Code executable. Absent means `claude` on the
    /// daemon's `PATH`. Under systemd that `PATH` is the unit's, so set this there.
    pub claude: Option<PathBuf>,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            profile: Profile::default(),
            concurrency: NonZeroUsize::new(4).unwrap_or(NonZeroUsize::MIN),
            claude: None,
        }
    }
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
    /// The file is not valid configuration. Nothing from the file is included:
    /// neither the TOML error's message nor the text around the problem, which
    /// may hold a secret. `problem` gives only where it is.
    #[error("invalid config file {}: {problem}", .path.display())]
    Parse { path: PathBuf, problem: String },
}

/// Describes a parse failure by its location only. The error's message is not
/// used: TOML and serde quote values and key names in it.
fn parse_error(path: &Path, text: &str, error: &toml::de::Error) -> ConfigError {
    let problem = match error.span() {
        Some(span) => {
            let (line, column) = position(text, span.start);
            format!("line {line}, column {column}: the configuration is not valid")
        }
        None => "the configuration is not valid".to_owned(),
    };
    ConfigError::Parse {
        path: path.to_owned(),
        problem,
    }
}

/// The 1-based line and column of byte `offset` in `text`.
fn position(text: &str, offset: usize) -> (usize, usize) {
    let before = text.get(..offset).unwrap_or(text);
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .chars()
        .count()
        + 1;
    (line, column)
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
            Ok(text) => toml::from_str(&text).map_err(|error| parse_error(path, &text, &error)),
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
    use crate::adapters::telegram::settings::Format;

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
        assert!(config.telegram.is_none());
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
    fn telegram_defaults_only_the_format() {
        let text = r#"[telegram]
api_url = "https://api.telegram.org"
chat_id = 42
"#;
        let telegram = load_text(text).1.unwrap().telegram.unwrap();
        assert_eq!(telegram.api_url.as_str(), "https://api.telegram.org");
        assert_eq!(telegram.chat_id.get(), 42);
        assert_eq!(telegram.format, Format::Auto);
    }

    #[test]
    fn reads_the_telegram_settings() {
        let text = r#"[telegram]
api_url = "http://127.0.0.1:8081/"
chat_id = 42
format = "html"
"#;
        let telegram = load_text(text).1.unwrap().telegram.unwrap();
        assert_eq!(telegram.api_url.as_str(), "http://127.0.0.1:8081");
        assert_eq!(telegram.format, Format::Html);
    }

    #[test]
    fn telegram_formats_are_closed() {
        for format in ["auto", "rich", "html", "plain"] {
            let text = format!(
                "[telegram]\napi_url = \"https://api.telegram.org\"\nchat_id = 42\nformat = \"{format}\"\n"
            );
            assert!(load_text(&text).1.is_ok(), "{format}");
        }
        let bad = "[telegram]\napi_url = \"https://api.telegram.org\"\nchat_id = 42\nformat = \"markdown\"\n";
        assert!(load_text(bad).1.is_err());
    }

    #[test]
    fn telegram_rejects_missing_group_and_unsafe_values() {
        for text in [
            "[telegram]\n",
            "[telegram]\nchat_id = 42\n",
            "[telegram]\napi_url = \"https://api.telegram.org\"\n",
            "[telegram]\napi_url = \"https://api.telegram.org\"\nchat_id = 0\n",
            "[telegram]\napi_url = \"https://api.telegram.org\"\nchat_id = -1001234\n",
            "[telegram]\napi_url = \"https://user:pw@host\"\nchat_id = 42\n",
            "[telegram]\napi_url = \"http://host\"\nchat_id = 42\n",
            "[telegram]\napi_url = \"https://api.telegram.org\"\nchat_id = 42\ntoken = \"123:abc\"\n",
        ] {
            assert!(load_text(text).1.is_err(), "{text}");
        }
    }

    /// Dummy secrets, placed where a mistake could put a real one. The tail is
    /// separated from the head by an escaped quote, to test the unsafe case.
    const SECRET: &str = "SECRETHEAD";
    const TAIL: &str = "TAILPART";

    fn parse_failure(text: &str) -> ConfigError {
        load_text(text).1.unwrap_err()
    }

    #[test]
    fn parse_errors_never_repeat_the_file_values() {
        let cases = [
            format!("[telegram]\ntoken = \"{SECRET}\"\n"),
            format!("[telegram]\nchat_id = \"{SECRET}\"\n"),
            format!("[telegram]\nchat_id = 1\nformat = \"{SECRET}\"\n"),
            format!("[telegram]\nchat_id = 1\napi_url = \"https://user:{SECRET}@host\"\n"),
            format!("[telegram]\nchat_id = 1\napi_url = https://user:{SECRET}@host\n"),
            format!("[telegram]\ntoken = \"{SECRET}\n"),
            format!("{SECRET} = 1\n"),
            format!("[telegram]\nchat_id = \"{SECRET}\\\"{TAIL}\"\n"),
        ];
        for text in cases {
            let error = parse_failure(&text);
            let message = error.to_string();
            assert!(!message.contains(SECRET), "{text}\n=> {message}");
            assert!(!message.contains(TAIL), "{text}\n=> {message}");
            assert!(
                std::error::Error::source(&error).is_none(),
                "the source chain must not carry the TOML text"
            );
        }
    }

    #[test]
    fn parse_errors_say_where_the_problem_is() {
        let message = parse_failure("[logging]\nlevel = \"debug\"\nbroken line\n").to_string();
        assert!(message.contains("line 3"), "{message}");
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
