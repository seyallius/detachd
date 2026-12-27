//! Command-line interface: argument definitions and command implementations.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Parser, Subcommand};

use crate::adapters::persistence::{Database, DatabaseError};
use crate::domain::ProjectName;
use crate::ipc::{self, CallError, ProjectInfo, ProjectRequest, Reply};
use crate::logging::LogLevel;
use crate::paths::{Paths, PathsError};

const CALL_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Manage the directories authorized for remote work (needs the daemon).
    #[command(subcommand)]
    Project(ProjectCommand),
}

#[derive(Debug, Subcommand)]
pub enum ProjectCommand {
    /// Register a directory.
    Add {
        /// Defaults to the current directory.
        path: Option<PathBuf>,
        /// Defaults to the directory's name.
        #[arg(long)]
        name: Option<ProjectName>,
    },
    /// List registered projects.
    List,
    /// Show one project.
    Info { name: ProjectName },
    /// Show which project, if any, owns a directory.
    Which {
        /// Defaults to the current directory.
        path: Option<PathBuf>,
    },
    /// Change a project's name.
    Rename {
        name: ProjectName,
        new_name: ProjectName,
    },
    /// Allow remote work in a project again.
    Enable { name: ProjectName },
    /// Forbid remote work in a project without unregistering it.
    Disable { name: ProjectName },
    /// Unregister a project; its files are not touched.
    Remove { name: ProjectName },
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

/// Failure of a `detachd project` command.
#[derive(Debug, thiserror::Error)]
pub enum ProjectCliError {
    #[error(transparent)]
    Paths(#[from] PathsError),
    #[error("cannot resolve the path {}", .path.display())]
    Path { path: PathBuf, source: io::Error },
    #[error("the daemon is not running; run `detachd start` (or `detachd run`) first")]
    NotRunning,
    #[error(transparent)]
    Daemon(CallError),
    #[error("{0}")]
    Refused(String),
    #[error("cannot write output")]
    Output(#[from] io::Error),
}

/// Asks the running daemon to carry out `command` and reports the outcome.
///
/// A timeout does not mean nothing happened: check with `project list`.
pub fn project(
    paths: &Paths,
    command: ProjectCommand,
    out: &mut impl Write,
) -> Result<(), ProjectCliError> {
    let dir = |path: Option<PathBuf>| {
        // Only this process knows what a relative path is relative to.
        let path = path.unwrap_or_else(|| ".".into());
        match std::path::absolute(&path) {
            Ok(absolute) => Ok(absolute.into_os_string()),
            Err(source) => Err(ProjectCliError::Path { path, source }),
        }
    };
    let text = |name: &ProjectName| name.as_str().to_owned();
    let (request, action) = match command {
        ProjectCommand::Add { path, name } => (
            ProjectRequest::Add {
                path: dir(path)?,
                name: name.as_ref().map(text),
            },
            Action::Added,
        ),
        ProjectCommand::List => (ProjectRequest::List, Action::List),
        ProjectCommand::Info { name } => (ProjectRequest::Info { name: text(&name) }, Action::Info),
        ProjectCommand::Which { path } => {
            let path = dir(path)?;
            (
                ProjectRequest::Which { path: path.clone() },
                Action::Which(path.into()),
            )
        }
        ProjectCommand::Rename { name, new_name } => (
            ProjectRequest::Rename {
                name: text(&name),
                new_name: text(&new_name),
            },
            Action::Renamed,
        ),
        ProjectCommand::Enable { name } => set_enabled(text(&name), true),
        ProjectCommand::Disable { name } => set_enabled(text(&name), false),
        ProjectCommand::Remove { name } => (
            ProjectRequest::Remove { name: text(&name) },
            Action::Removed,
        ),
    };

    let socket = paths.socket_file()?;
    let request = ipc::Command::Project(request);
    let reply = ipc::call(&socket, request, CALL_TIMEOUT).map_err(|error| match error {
        CallError::NotRunning { .. } => ProjectCliError::NotRunning,
        other => ProjectCliError::Daemon(other),
    })?;
    match reply {
        Reply::Projects(projects) => Ok(report(&action, &projects, out)?),
        // What a daemon from before this request replies.
        Reply::Error(message) if message == "malformed message" => Err(ProjectCliError::Refused(
            "the running daemon is older than this command and does not support it; restart it \
             with `detachd restart`, or `detachd stop` it and start it again"
                .to_owned(),
        )),
        Reply::Error(message) => Err(ProjectCliError::Refused(message)),
        Reply::Status(_) | Reply::Stopping => {
            Err(ProjectCliError::Refused("unexpected reply".to_owned()))
        }
    }
}

/// How to describe the projects in a reply.
enum Action {
    Added,
    List,
    Info,
    Which(PathBuf),
    Renamed,
    Enabled,
    Removed,
}

fn set_enabled(name: String, enabled: bool) -> (ProjectRequest, Action) {
    let request = ProjectRequest::SetEnabled { name, enabled };
    (request, Action::Enabled)
}

fn report(action: &Action, projects: &[ProjectInfo], out: &mut impl Write) -> io::Result<()> {
    if projects.is_empty() {
        return match action {
            Action::Which(dir) => {
                writeln!(out, "{} is not in a registered project.", dir.display())
            }
            _ => writeln!(out, "No projects. Add one with `detachd project add`."),
        };
    }
    for project in projects {
        let name = &project.name;
        let path = Path::new(&project.path).display();
        let state = if project.enabled {
            "enabled"
        } else {
            "disabled"
        };
        let missing = if project.available {
            ""
        } else {
            ", unavailable"
        };
        match action {
            Action::Added => writeln!(out, "Added project {name}: {path}")?,
            Action::List => writeln!(out, "{name}  {state}{missing}  {path}")?,
            Action::Info => writeln!(out, "Name:  {name}\nPath:  {path}\nState: {state}{missing}")?,
            Action::Which(dir) => writeln!(
                out,
                "{} belongs to project {name} ({state}{missing}): {path}",
                dir.display()
            )?,
            Action::Renamed => writeln!(out, "Renamed to {name}.")?,
            Action::Enabled => writeln!(out, "Project {name} is {state}{missing}.")?,
            Action::Removed => writeln!(out, "Removed project {name}. Its files were kept.")?,
        }
    }
    Ok(())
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
    use std::io::Read;
    use std::os::unix::net::UnixListener;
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
    fn project_names_are_checked_while_parsing() {
        assert!(parse(&["detachd", "project", "disable", "my-app"]).is_ok());
        assert!(parse(&["detachd", "project", "add", "/x", "--name", "a b"]).is_err());
        assert!(parse(&["detachd", "project", "remove", "../x"]).is_err());
    }

    #[test]
    fn which_reports_an_unregistered_directory() {
        let mut out = Vec::new();

        report(&Action::Which("/x".into()), &[], &mut out).unwrap();

        assert_eq!(out, b"/x is not in a registered project.\n");
    }

    #[test]
    fn an_older_daemon_is_answered_with_how_to_replace_it() {
        let dir = tempfile::tempdir().unwrap();
        let base = OsString::from(dir.path());
        let paths = Paths::resolve(|_| Some(base.clone())).unwrap();
        std::fs::create_dir(paths.runtime_dir().unwrap()).unwrap();
        let listener = UnixListener::bind(paths.socket_file().unwrap()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).unwrap();
            let mut request = vec![0; u32::from_be_bytes(header) as usize];
            stream.read_exact(&mut request).unwrap();
            // Byte for byte what a Milestone 2 daemon answers to `project`.
            let reply = br#"{"version":1,"reply":{"error":"malformed message"}}"#;
            stream
                .write_all(&(reply.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(reply).unwrap();
        });

        let result = project(&paths, ProjectCommand::List, &mut Vec::new());

        server.join().unwrap();
        let message = result.unwrap_err().to_string();
        assert!(message.contains("`detachd restart`"), "{message}");
        assert!(message.contains("`detachd stop`"), "{message}");
    }

    #[test]
    fn project_commands_need_a_running_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let base = OsString::from(dir.path());
        let paths = Paths::resolve(|_| Some(base.clone())).unwrap();

        let result = project(&paths, ProjectCommand::List, &mut Vec::new());

        assert!(matches!(result, Err(ProjectCliError::NotRunning)));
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
