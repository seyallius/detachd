//! Command-line interface: argument definitions and command implementations.

use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::adapters::persistence::{Database, DatabaseError};
use crate::logging::LogLevel;
use crate::paths::Paths;

/// Local-first remote companion for terminal AI coding agents.
#[derive(Debug, Parser)]
#[command(version, about)]
pub struct Cli {
    /// Log verbosity; overrides the configuration file.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub log_level: Option<LogLevel>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create the local data directory and database (safe to repeat).
    Init,
    /// Run the daemon in the foreground.
    Run,
    /// Show the daemon and service state, with hints for any problem.
    Status,
    /// Start the installed service.
    Start,
    /// Stop the daemon, however it was started.
    Stop,
    /// Restart the installed service.
    Restart,
    /// Manage the systemd user service.
    #[command(subcommand)]
    Service(ServiceCommand),
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    /// Write and enable the service unit (safe to repeat).
    Install,
    /// Stop, disable and delete the service unit; keeps all data.
    Remove,
}

impl Command {
    /// Whether an invalid configuration file must stop the command. Commands
    /// that diagnose or shut down have to work regardless.
    pub fn requires_config(&self) -> bool {
        matches!(self, Self::Init | Self::Run)
    }

    /// Whether the command installs or starts the service. As root these are
    /// refused up front, since the daemon they launch would refuse to run.
    pub fn launches_service(&self) -> bool {
        matches!(
            self,
            Self::Start | Self::Restart | Self::Service(ServiceCommand::Install)
        )
    }
}

/// Failure of `detachd init`.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("cannot create data directory {}", .path.display())]
    DataDir { path: PathBuf, source: io::Error },
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error("cannot write output")]
    Output(#[from] io::Error),
}

/// Creates the data directory and the migrated database, then reports where
/// they are. Idempotent, and leaves existing data untouched.
pub fn init(paths: &Paths, out: &mut impl Write) -> Result<(), InitError> {
    paths
        .create_data_dir()
        .map_err(|source| InitError::DataDir {
            path: paths.data_dir().to_owned(),
            source,
        })?;
    let database_file = paths.database_file();
    let database = Database::open(&database_file)?;
    tracing::info!(path = %database_file.display(), "database ready");

    let config_file = paths.config_file();
    let config_state = if config_file.exists() {
        "found"
    } else {
        "not found, using defaults"
    };
    writeln!(out, "Config:   {} ({config_state})", config_file.display())?;
    let version = database.schema_version()?;
    writeln!(
        out,
        "Database: {} (schema version {version})",
        database_file.display()
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    fn paths_in(dir: &Path) -> Paths {
        let base = OsString::from(dir);
        Paths::resolve(|name| {
            matches!(name, "XDG_CONFIG_HOME" | "XDG_DATA_HOME").then(|| base.clone())
        })
        .unwrap()
    }

    fn run_init(paths: &Paths) -> String {
        let mut out = Vec::new();
        init(paths, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn parses_the_init_command() {
        let cli = parse(&["detachd", "init"]).unwrap();
        assert!(matches!(cli.command, Command::Init));
        assert_eq!(cli.log_level, None);
    }

    #[test]
    fn log_level_may_precede_or_follow_the_command() {
        for args in [
            ["detachd", "--log-level", "debug", "init"],
            ["detachd", "init", "--log-level", "debug"],
        ] {
            assert_eq!(parse(&args).unwrap().log_level, Some(LogLevel::Debug));
        }
    }

    #[test]
    fn rejects_an_invalid_level_and_a_missing_command() {
        assert!(parse(&["detachd", "--log-level", "loud", "init"]).is_err());
        assert!(parse(&["detachd"]).is_err());
    }

    #[test]
    fn only_init_and_run_depend_on_a_valid_config() {
        let requires = |args: &[&str]| parse(args).unwrap().command.requires_config();
        assert!(requires(&["detachd", "init"]));
        assert!(requires(&["detachd", "run"]));
        for args in [
            &["detachd", "status"][..],
            &["detachd", "stop"],
            &["detachd", "service", "remove"],
        ] {
            assert!(!requires(args), "{args:?}");
        }
    }

    #[test]
    fn only_install_start_and_restart_launch_the_service() {
        let launches = |args: &[&str]| parse(args).unwrap().command.launches_service();
        assert!(launches(&["detachd", "start"]));
        assert!(launches(&["detachd", "restart"]));
        assert!(launches(&["detachd", "service", "install"]));
        for args in [
            &["detachd", "status"][..],
            &["detachd", "stop"],
            &["detachd", "service", "remove"],
        ] {
            assert!(!launches(args), "{args:?}");
        }
    }

    #[test]
    fn init_creates_the_database_and_reports_where() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());

        let report = run_init(&paths);

        assert!(paths.database_file().is_file());
        assert!(report.contains(&paths.database_file().display().to_string()));
        assert!(report.contains("not found, using defaults"));
        assert!(report.contains("schema version"));
    }

    #[test]
    fn init_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());

        let first = run_init(&paths);
        let second = run_init(&paths);

        assert_eq!(first, second);
    }

    #[test]
    fn init_reports_an_existing_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let config_file = paths.config_file();
        std::fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        std::fs::write(config_file, "").unwrap();

        assert!(run_init(&paths).contains("(found)"));
    }

    #[test]
    fn init_fails_clearly_when_the_data_dir_cannot_be_created() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "a file, not a directory").unwrap();
        let paths = paths_in(&blocker);

        let mut out = Vec::new();
        let result = init(&paths, &mut out);

        assert!(matches!(result, Err(InitError::DataDir { .. })));
        assert!(out.is_empty());
    }
}
