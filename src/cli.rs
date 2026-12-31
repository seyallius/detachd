//! Command-line interface: argument definitions and command implementations.

use std::{
    ffi::OsString,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use clap::{Parser, Subcommand};

use crate::{
    adapters::{
        claude::{
            discovery,
            hook::{EXECUTION_NONCE_ENV, PayloadError, stop_report},
            settings::{self, HookState, SettingsError},
        },
        persistence::{Database, DatabaseError},
    },
    config::Config,
    domain::{AgentKind, ProjectName},
    ipc::{
        self, CallError, Completion, NotificationOutcome, OmissionReason, ProjectInfo,
        ProjectNotifications, ProjectRequest, Reply, ReplyText, SessionInfo, SkipReason,
    },
    logging::LogLevel,
    paths::{Paths, PathsError, own_uid},
    service::with_causes,
};

const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest an agent is kept waiting for the daemon.
const HOOK_TIMEOUT: Duration = Duration::from_secs(3);
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// Show the agent sessions Detachd has discovered (needs the daemon).
    #[command(subcommand)]
    Session(SessionCommand),
    /// Check messaging, send a test message, or turn notifications on or off.
    #[command(subcommand)]
    Notify(NotifyCommand),
    /// Manage the Claude Code hook that reports sessions.
    #[command(subcommand)]
    Hooks(HooksCommand),
    /// Run by an agent's hook; reads the event from standard input.
    #[command(hide = true)]
    Hook { agent: AgentKind },
}

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// List the most recently discovered sessions.
    List,
}

#[derive(Debug, Subcommand)]
pub enum NotifyCommand {
    /// Verify the bot and your private chat, then send one test message. Not retried.
    Test,
    /// Turn notifications on for every project, or for one (needs the daemon).
    On {
        /// Defaults to every project: the global preference.
        project: Option<ProjectName>,
    },
    /// Turn notifications off; waiting ones are discarded (needs the daemon).
    Off {
        /// Defaults to every project: the global preference.
        project: Option<ProjectName>,
    },
}

#[derive(Debug, Subcommand)]
pub enum HooksCommand {
    /// Add the hook to the Claude Code user settings (safe to repeat).
    Install,
    /// Take it out again, leaving everything else.
    Remove,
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
        matches!(
            self,
            Self::Init | Self::Run | Self::Notify(NotifyCommand::Test)
        )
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

/// Failure of a command that asks the daemon for something.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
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

/// Sends `request` to the running daemon. An error reply becomes an error.
fn ask(paths: &Paths, request: ipc::Command, timeout: Duration) -> Result<Reply, RequestError> {
    let socket = paths.socket_file()?;
    let reply = ipc::call(&socket, request, timeout).map_err(|error| match error {
        CallError::NotRunning { .. } => RequestError::NotRunning,
        other => RequestError::Daemon(other),
    })?;
    match reply {
        // What a daemon from before this request replies.
        Reply::Error(message) if message == "malformed message" => Err(RequestError::Refused(
            "the running daemon is older than this command and does not support it; restart it \
             with `detachd restart`, or `detachd stop` it and start it again"
                .to_owned(),
        )),
        Reply::Error(message) => Err(RequestError::Refused(message)),
        reply => Ok(reply),
    }
}

fn unexpected_reply() -> RequestError {
    RequestError::Refused("unexpected reply".to_owned())
}

/// Asks the running daemon to carry out `command` and reports the outcome.
///
/// A timeout does not mean nothing happened: check with `project list`.
pub fn project(
    paths: &Paths,
    command: ProjectCommand,
    out: &mut impl Write,
) -> Result<(), RequestError> {
    let dir = |path: Option<PathBuf>| {
        // Only this process knows what a relative path is relative to.
        let path = path.unwrap_or_else(|| ".".into());
        match std::path::absolute(&path) {
            Ok(absolute) => Ok(absolute.into_os_string()),
            Err(source) => Err(RequestError::Path { path, source }),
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

    match ask(paths, ipc::Command::Project(request), CALL_TIMEOUT)? {
        Reply::Projects(projects) => Ok(report(&action, &projects, out)?),
        _ => Err(unexpected_reply()),
    }
}

/// Turns notifications on or off, globally or for one project. The daemon
/// discards waiting notifications in the same step as an off, so this needs it.
pub fn notify_preference(
    paths: &Paths,
    enabled: bool,
    project: Option<ProjectName>,
    out: &mut impl Write,
) -> Result<(), RequestError> {
    let request = match project {
        Some(name) => ipc::Command::SetProjectNotifications {
            name: name.as_str().to_owned(),
            enabled,
        },
        None => ipc::Command::SetNotifications { enabled },
    };
    match ask(paths, request, CALL_TIMEOUT)? {
        Reply::Notifications { enabled } => Ok(report_global(enabled, out)?),
        Reply::ProjectNotifications(project) => Ok(report_project(&project, out)?),
        _ => Err(unexpected_reply()),
    }
}

fn report_global(enabled: bool, out: &mut impl Write) -> io::Result<()> {
    if enabled {
        writeln!(out, "Notifications are on for every project.")
    } else {
        writeln!(
            out,
            "Notifications are off for every project. Waiting notifications were discarded."
        )
    }
}

fn report_project(project: &ProjectNotifications, out: &mut impl Write) -> io::Result<()> {
    let name = &project.name;
    if !project.enabled {
        writeln!(
            out,
            "Notifications are off for project {name}. Waiting notifications for it were discarded."
        )
    } else if project.global {
        writeln!(out, "Notifications are on for project {name}.")
    } else {
        writeln!(
            out,
            "Notifications are on for project {name}, but notifications are off for \
             every project, so none are sent until that is turned on."
        )
    }
}

/// Prints the most recently discovered sessions.
pub fn sessions(
    paths: &Paths,
    command: SessionCommand,
    out: &mut impl Write,
) -> Result<(), RequestError> {
    let SessionCommand::List = command;
    match ask(paths, ipc::Command::Sessions, CALL_TIMEOUT)? {
        Reply::Sessions { newest, total } => Ok(report_sessions(&newest, total, out)?),
        _ => Err(unexpected_reply()),
    }
}

fn report_sessions(newest: &[SessionInfo], total: u64, out: &mut impl Write) -> io::Result<()> {
    if newest.is_empty() {
        return writeln!(
            out,
            "No sessions yet. One appears after a turn in an enabled project, once \
             `detachd hooks install` has run."
        );
    }
    for session in newest {
        writeln!(
            out,
            "{}  {}  {}:{}  {}",
            session.id,
            session.project,
            session.agent,
            session.native_id,
            Path::new(&session.working_dir).display()
        )?;
    }
    if total > newest.len() as u64 {
        writeln!(out, "Showing the newest {} of {total}.", newest.len())?;
    }
    Ok(())
}

/// Failure of `detachd hook`. Its message is one line, which the agent shows to
/// the user. It never contains the reply text or the token.
#[derive(Debug, thiserror::Error)]
pub enum HookError {
    #[error(transparent)]
    Payload(#[from] PayloadError),
    #[error(transparent)]
    Request(#[from] RequestError),
    /// A notification that was not queued, or was queued in part, and why.
    #[error("{0}")]
    Notification(String),
}

/// Passes an agent's hook event, read from `input`, on to the daemon.
///
/// Writes nothing on standard output, which the agent would interpret. A turn
/// whose notification is not wanted is quiet: an unconfigured installation, a
/// muted project, or a turn outside an enabled project. A failure that the owner
/// would miss is reported on standard error and exits 1. Nothing blocks the
/// agent, and no event is spooled for a later daemon.
pub fn hook(
    paths: &Paths,
    agent: AgentKind,
    input: impl Read,
    project_dir: Option<OsString>,
) -> Result<(), HookError> {
    // The variable is set only on processes Detachd starts for an execution. A
    // value that is not a valid marker simply matches nothing.
    let execution_nonce = std::env::var(EXECUTION_NONCE_ENV).ok();
    let report = match agent {
        AgentKind::Claude => stop_report(input, project_dir, execution_nonce)?,
    };
    let Some(completion) = report else {
        return Ok(());
    };
    // An unreadable configuration counts as configured, so that the problem is not
    // hidden behind quiet success.
    let configured = match Config::load(&paths.config_file()) {
        Ok(config) => config.telegram.is_some(),
        Err(_) => true,
    };

    let completions = match ask(paths, ipc::Command::Capabilities, HOOK_TIMEOUT) {
        Ok(Reply::Capabilities(capabilities)) => capabilities.completions,
        // A daemon from before the probe refuses it. Such a daemon only records turns.
        Ok(_) | Err(RequestError::Refused(_)) => false,
        Err(RequestError::NotRunning) => return daemon_down(configured),
        Err(error) => return Err(error.into()),
    };
    if !completions {
        return match ask(
            paths,
            ipc::Command::TurnCompleted(completion.turn),
            HOOK_TIMEOUT,
        ) {
            Ok(_) if configured => Err(HookError::Notification(
                "the running daemon predates notifications; restart it with `detachd restart` \
                 so that completions are sent"
                    .to_owned(),
            )),
            Ok(_) => Ok(()),
            Err(RequestError::NotRunning) => daemon_down(configured),
            Err(error) => Err(error.into()),
        };
    }

    let report = match ask(paths, fitted(completion), HOOK_TIMEOUT) {
        Ok(Reply::Completed(report)) => report,
        Ok(_) => return Err(unexpected_reply().into()),
        Err(RequestError::NotRunning) => return daemon_down(configured),
        Err(error) => return Err(error.into()),
    };
    notification(report.notification)
}

/// The completion as one request. A reply the request cannot carry, even after
/// JSON escaping, is replaced by its size, so the daemon can still record the
/// session and say what was left out. Checked before anything is sent.
fn fitted(completion: Completion) -> ipc::Command {
    let bytes = match &completion.reply {
        ReplyText::Text { text } => text.len() as u64,
        ReplyText::Omitted { bytes, .. } => *bytes,
        ReplyText::Absent => 0,
    };
    let omitted = ipc::Command::Completion(Completion {
        execution_nonce: completion.execution_nonce.clone(),
        turn: completion.turn.clone(),
        background_tasks: completion.background_tasks,
        reply: ReplyText::Omitted {
            bytes,
            reason: OmissionReason::TooLargeToTransmit,
        },
    });
    let command = ipc::Command::Completion(completion);
    if ipc::request_size(&command).is_ok() {
        command
    } else {
        omitted
    }
}

/// A daemon that is not running. Expected when messaging is off; otherwise the
/// completion is lost, so the owner is told.
fn daemon_down(configured: bool) -> Result<(), HookError> {
    if configured {
        Err(HookError::Notification(
            "the daemon is not running, so this completion was not sent; start it with \
             `detachd start`"
                .to_owned(),
        ))
    } else {
        Ok(())
    }
}

/// Turns the fate of a notification into the hook's result.
fn notification(outcome: NotificationOutcome) -> Result<(), HookError> {
    let message = match outcome {
        NotificationOutcome::Queued => return Ok(()),
        NotificationOutcome::Skipped(
            SkipReason::NotAuthorized
            | SkipReason::Muted
            | SkipReason::NotConfigured
            | SkipReason::Managed,
        ) => return Ok(()),
        NotificationOutcome::QueuedOmitted { bytes } => format!(
            "the reply of {bytes} bytes was too large to send in full; a notice was queued in \
             its place"
        ),
        NotificationOutcome::Skipped(SkipReason::CredentialsUnavailable) => {
            "the bot token is missing or invalid, so the completion was not queued; check it \
             with `detachd notify test`"
                .to_owned()
        }
        NotificationOutcome::Refused(reason) => {
            format!("the completion was not queued: {reason}")
        }
    };
    Err(HookError::Notification(message))
}

/// Failure of a `detachd hooks` command.
#[derive(Debug, thiserror::Error)]
pub enum HooksError {
    #[error("refusing to install hooks as root; run this as your normal user, without sudo")]
    Root,
    #[error("cannot determine the current user")]
    Identity(#[source] io::Error),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("cannot write output")]
    Output(#[from] io::Error),
}

/// Installs or removes the hook in the settings of the environment `env` reads.
pub fn hooks(
    command: HooksCommand,
    env: impl Fn(&str) -> Option<OsString>,
    executable: &Path,
    out: &mut impl Write,
) -> Result<(), HooksError> {
    let file = settings::user_settings_file(&env)?;
    let shown = file.display();
    match command {
        HooksCommand::Install => {
            if own_uid().map_err(HooksError::Identity)? == 0 {
                return Err(HooksError::Root);
            }
            let report = settings::install(&file, executable)?;
            if report.state == HookState::Installed {
                writeln!(out, "The Claude Code hook is already installed in {shown}.")?;
            } else {
                writeln!(out, "Installed the Claude Code hook in {shown}.")?;
            }
            if report.hooks_disabled {
                writeln!(
                    out,
                    "Warning: that file sets `disableAllHooks`, so it will not run."
                )?;
            }
            report_claude(&env, out)?;
        }
        HooksCommand::Remove => {
            if settings::remove(&file)? {
                writeln!(out, "Removed the Claude Code hook from {shown}.")?;
            } else {
                writeln!(out, "There is no Detachd hook in {shown}.")?;
            }
        }
    }
    Ok(())
}

/// The part of `detachd status` about Claude Code. Problems are reported in the
/// output rather than failing the command.
pub fn claude_status(
    env: impl Fn(&str) -> Option<OsString>,
    executable: &Path,
    out: &mut impl Write,
) -> io::Result<()> {
    let found = settings::user_settings_file(&env).and_then(|file| {
        let report = settings::inspect(&file, executable)?;
        Ok((file, report))
    });
    match found {
        Ok((file, report)) => {
            let state = match report.state {
                HookState::Installed if report.hooks_disabled => {
                    "installed, but `disableAllHooks` is set"
                }
                HookState::Installed => "installed",
                HookState::Outdated => "out of date; run `detachd hooks install`",
                HookState::NotInstalled => "not installed; run `detachd hooks install`",
            };
            writeln!(out, "Hooks:    {state} ({})", file.display())?;
        }
        Err(error) => writeln!(out, "Hooks:    unknown: {}", with_causes(&error))?,
    }
    report_claude(env, out)
}

fn report_claude(env: impl Fn(&str) -> Option<OsString>, out: &mut impl Write) -> io::Result<()> {
    match discovery::discover(env("PATH").as_deref(), VERSION_TIMEOUT) {
        Ok(found) => writeln!(
            out,
            "Claude:   {} ({})",
            found.version,
            found.path.display()
        ),
        Err(error) => writeln!(out, "Claude:   {}", with_causes(&error)),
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
        let notify = match project.notifications {
            Some(true) => ", notifications on",
            Some(false) => ", notifications off",
            None => "",
        };
        match action {
            Action::Added => writeln!(out, "Added project {name}: {path}")?,
            Action::List => writeln!(out, "{name}  {state}{missing}{notify}  {path}")?,
            Action::Info => {
                writeln!(out, "Name:  {name}\nPath:  {path}\nState: {state}{missing}")?;
                if let Some(on) = project.notifications {
                    let on = if on { "on" } else { "off" };
                    writeln!(out, "Notify: {on}")?;
                }
            }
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
    use std::{ffi::OsString, io::Read, os::unix::net::UnixListener, path::Path};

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

        assert!(matches!(result, Err(RequestError::NotRunning)));
    }

    #[test]
    fn only_commands_that_read_the_config_depend_on_it_being_valid() {
        let requires = |args: &[&str]| parse(args).unwrap().command.requires_config();
        assert!(requires(&["detachd", "init"]));
        assert!(requires(&["detachd", "run"]));
        // Reported as invalid, rather than silently treated as absent.
        assert!(requires(&["detachd", "notify", "test"]));
        // Turning notifications on or off needs the daemon, not a valid config.
        assert!(!requires(&["detachd", "notify", "on"]));
        assert!(!requires(&["detachd", "notify", "off", "app"]));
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

#[cfg(test)]
mod hook_tests {
    use super::*;
    use crate::ipc::CompletedTurn;

    fn completion(reply: ReplyText) -> Completion {
        Completion {
            execution_nonce: None,
            turn: CompletedTurn {
                agent: "claude".to_owned(),
                session_id: "n1".to_owned(),
                start_dir: "/w/app".into(),
                current_dir: "/w/app".into(),
            },
            background_tasks: 0,
            reply,
        }
    }

    fn is_completion(command: &ipc::Command) -> &Completion {
        match command {
            ipc::Command::Completion(completion) => completion,
            other => panic!("expected a completion, got {other:?}"),
        }
    }

    #[test]
    fn a_reply_that_fits_is_sent_as_it_is() {
        let text = "x".repeat(100 * 1024);

        let command = fitted(completion(ReplyText::Text { text: text.clone() }));

        assert_eq!(is_completion(&command).reply, ReplyText::Text { text });
    }

    #[test]
    fn a_reply_that_escapes_past_the_request_limit_is_replaced_by_its_size() {
        // Every quote becomes two bytes in JSON, so this text is about 6 MiB on
        // the wire, although it is only 3 MiB as produced.
        let text = "\"".repeat(3 * 1024 * 1024);
        assert!(
            ipc::request_size(&ipc::Command::Completion(completion(ReplyText::Text {
                text: text.clone()
            })))
            .is_err()
        );

        let command = fitted(completion(ReplyText::Text { text }));

        assert_eq!(
            is_completion(&command).reply,
            ReplyText::Omitted {
                bytes: 3 * 1024 * 1024,
                reason: OmissionReason::TooLargeToTransmit,
            }
        );
        assert!(ipc::request_size(&command).is_ok());
        // The turn itself is kept, so the session is still recorded.
        assert_eq!(is_completion(&command).turn.session_id, "n1");
    }

    #[test]
    fn quiet_outcomes_are_silent_and_a_missing_token_is_named() {
        for quiet in [
            NotificationOutcome::Queued,
            NotificationOutcome::Skipped(SkipReason::Muted),
            NotificationOutcome::Skipped(SkipReason::NotAuthorized),
            NotificationOutcome::Skipped(SkipReason::NotConfigured),
        ] {
            assert!(notification(quiet.clone()).is_ok(), "{quiet:?}");
        }

        let error = notification(NotificationOutcome::Skipped(
            SkipReason::CredentialsUnavailable,
        ))
        .unwrap_err();
        assert!(error.to_string().contains("token"), "{error}");
    }

    #[test]
    fn a_reply_too_large_to_queue_is_reported_with_its_size() {
        let error =
            notification(NotificationOutcome::QueuedOmitted { bytes: 9_000_000 }).unwrap_err();

        assert!(error.to_string().contains("9000000 bytes"), "{error}");
    }
}
