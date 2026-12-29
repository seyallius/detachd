//! The daemon lifecycle commands: `status`, `start`, `stop`, `restart` and
//! `service install`/`service remove`.

use std::{
    error::Error,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crate::{
    adapters::systemd::{Registration, ServiceError, Systemd, UnitSpec},
    config::Config,
    ipc::{self, CallError, Command, Reply, Status},
    paths::{Paths, PathsError},
};

const CALL_TIMEOUT: Duration = Duration::from_secs(5);
// Must exceed the daemon's worst-case shutdown: the 10 s notification grace plus
// the abort that follows it. Otherwise a clean stop is reported as a failure.
const WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);
const LOGS_HINT: &str = "see `journalctl --user -u detachd`";

/// Exit code of `status` when no daemon is running (as `systemctl` uses).
pub const NOT_RUNNING_EXIT: u8 = 3;

/// Failure of a lifecycle command.
#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    #[error(transparent)]
    Paths(#[from] PathsError),
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error(transparent)]
    Daemon(#[from] CallError),
    #[error(
        "a daemon is already running outside systemd (pid {0}); stop it with `detachd stop` first"
    )]
    RunningOutsideService(u32),
    #[error("the daemon did not come up; {LOGS_HINT}")]
    DidNotStart,
    #[error("the daemon did not stop in time")]
    DidNotStop,
    #[error("the daemon refused the request: {0}")]
    Refused(String),
    #[error("cannot determine the path of the detachd executable")]
    Executable(#[source] io::Error),
    #[error("cannot write output")]
    Output(#[from] io::Error),
}

/// What `status` found, for the process exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Running,
    NotRunning,
    /// Something is there but cannot be talked to.
    Broken,
}

/// Reports the notification preference and the sender. A line a daemon does not
/// send is left out rather than shown as a guess.
fn report_delivery(status: &Status, out: &mut impl Write) -> io::Result<()> {
    if let Some(enabled) = status.notifications {
        writeln!(out, "Notify:   {}", if enabled { "on" } else { "off" })?;
    }
    if let Some(delivery) = &status.delivery {
        let queue = match &delivery.queue {
            Some(queue) => format!(
                "{} pending, {} held, {} failed",
                queue.pending, queue.held, queue.failed
            ),
            None => "queue unavailable: the database did not answer".to_owned(),
        };
        writeln!(out, "Delivery: {}; {queue}", describe(&delivery.state))?;
    }
    Ok(())
}

fn describe(state: &ipc::DeliveryState) -> String {
    match state {
        ipc::DeliveryState::Unconfigured => "not configured; nothing is sent".to_owned(),
        ipc::DeliveryState::CredentialsUnavailable => {
            "token unavailable; retrying, check the token file".to_owned()
        }
        ipc::DeliveryState::Connecting {
            attempts: 0,
            reason: None,
        } => "connecting to the bot".to_owned(),
        ipc::DeliveryState::Connecting {
            attempts,
            reason: None,
        } => format!("connecting; {attempts} attempt(s) failed"),
        ipc::DeliveryState::Connecting {
            attempts,
            reason: Some(reason),
        } => format!("connecting; {attempts} attempt(s) failed (last: {reason})"),
        ipc::DeliveryState::Ready => "connected".to_owned(),
        ipc::DeliveryState::Paused => "the bot refused a send; reconnecting".to_owned(),
        ipc::DeliveryState::Backoff { failures } => {
            format!("connected, but {failures} send(s) failed in a row; retrying")
        }
        ipc::DeliveryState::Failed { reason } => {
            format!("stopped: {reason}; restart the daemon to resume")
        }
    }
}

/// Reports on the daemon, its service and its files, with a hint for each
/// problem found. Never changes anything.
pub fn status(
    paths: &Paths,
    systemd: &Systemd,
    executable: &Path,
    out: &mut impl Write,
) -> Result<Health, LifecycleError> {
    let socket = paths.socket_file()?;
    let health = match query(&socket) {
        Ok(status) => {
            writeln!(
                out,
                "Daemon:   running (pid {}, version {}, up {}s, schema version {})",
                status.pid, status.version, status.uptime_secs, status.schema_version
            )?;
            if status.version != env!("CARGO_PKG_VERSION") {
                writeln!(
                    out,
                    "          this command is version {}; run `detachd restart`",
                    env!("CARGO_PKG_VERSION")
                )?;
            }
            let data_dir = paths.data_dir().display().to_string();
            if status.data_dir != data_dir {
                writeln!(
                    out,
                    "          it uses {} but this shell resolves {data_dir}; check XDG_DATA_HOME",
                    status.data_dir
                )?;
            }
            report_delivery(&status, out)?;
            Health::Running
        }
        Err(LifecycleError::Daemon(CallError::NotRunning { stale_socket })) => {
            writeln!(out, "Daemon:   not running")?;
            if stale_socket {
                writeln!(
                    out,
                    "          a previous daemon left its socket; the next start replaces it"
                )?;
            }
            writeln!(out, "          run `detachd start` or `detachd run`")?;
            Health::NotRunning
        }
        Err(LifecycleError::Daemon(error)) => {
            writeln!(out, "Daemon:   {}", with_causes(&error))?;
            writeln!(out, "          {LOGS_HINT}; `detachd restart` may help")?;
            Health::Broken
        }
        Err(LifecycleError::Refused(message)) => {
            writeln!(out, "Daemon:   refused the request: {message}")?;
            Health::Broken
        }
        Err(error) => return Err(error),
    };
    write!(out, "Service:  ")?;
    report_service(paths, systemd, executable, out)?;
    writeln!(out, "Socket:   {}", socket.display())?;
    let config_file = paths.config_file();
    match Config::load(&config_file) {
        Ok(_) => writeln!(out, "Config:   {}", config_file.display())?,
        Err(error) => writeln!(out, "Config:   {}", with_causes(&error))?,
    }
    writeln!(out, "Database: {}", paths.database_file().display())?;
    Ok(health)
}

fn report_service(
    paths: &Paths,
    systemd: &Systemd,
    executable: &Path,
    out: &mut impl Write,
) -> Result<(), LifecycleError> {
    let spec = unit_spec(paths, executable);
    let registration = match systemd.registration(&spec) {
        Ok(registration) => registration,
        Err(error) => return Ok(writeln!(out, "{}", with_causes(&error))?),
    };
    match registration {
        Registration::Absent => writeln!(out, "not installed (`detachd service install`)")?,
        Registration::Foreign => writeln!(
            out,
            "{} was not created by detachd",
            systemd.unit_file().display()
        )?,
        Registration::Current | Registration::Outdated => {
            match systemd.active_state() {
                Ok(state) => writeln!(out, "installed, {state}")?,
                Err(error) => writeln!(out, "installed; {}", with_causes(&error))?,
            }
            if registration == Registration::Outdated {
                writeln!(
                    out,
                    "          the unit is out of date; run `detachd service install`"
                )?;
            }
        }
    }
    Ok(())
}

/// An error with the chain of causes that its `Display` leaves out.
pub(crate) fn with_causes(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text = format!("{text}: {next}");
        cause = next.source();
    }
    text
}

/// Installs and enables the service without starting it.
pub fn install(
    paths: &Paths,
    systemd: &Systemd,
    executable: &Path,
    out: &mut impl Write,
) -> Result<(), LifecycleError> {
    let changed = systemd.install(&unit_spec(paths, executable))?;
    let unit = systemd.unit_file().display();
    if changed {
        writeln!(out, "Installed and enabled {unit}")?;
        writeln!(
            out,
            "Run `detachd start` (or `restart`, if already running)."
        )?;
    } else {
        writeln!(out, "Already installed and enabled: {unit}")?;
    }
    writeln!(
        out,
        "It starts at login. To also run at boot and after logout: `loginctl enable-linger`."
    )?;
    Ok(())
}

pub fn remove(systemd: &Systemd, out: &mut impl Write) -> Result<(), LifecycleError> {
    if systemd.remove()? {
        writeln!(out, "Service removed. Configuration and data were kept.")?;
    } else {
        writeln!(out, "The service is not installed.")?;
    }
    Ok(())
}

pub fn start(paths: &Paths, systemd: &Systemd, out: &mut impl Write) -> Result<(), LifecycleError> {
    let socket = paths.socket_file()?;
    refuse_foreground(&socket, systemd)?;
    systemd.start()?;
    report_running(&socket, out)
}

pub fn restart(
    paths: &Paths,
    systemd: &Systemd,
    out: &mut impl Write,
) -> Result<(), LifecycleError> {
    let socket = paths.socket_file()?;
    refuse_foreground(&socket, systemd)?;
    systemd.restart()?;
    report_running(&socket, out)
}

/// Stops the daemon however it was started.
pub fn stop(paths: &Paths, systemd: &Systemd, out: &mut impl Write) -> Result<(), LifecycleError> {
    let socket = paths.socket_file()?;
    // Only consult systemd about our own unit, and do not let an unavailable
    // systemd prevent stopping a foreground daemon.
    let service = systemd.is_installed() && systemd.is_running().unwrap_or(false);
    if service {
        systemd.stop()?;
    }
    match ipc::call(&socket, Command::Stop, CALL_TIMEOUT) {
        Ok(Reply::Stopping) => {}
        Ok(Reply::Error(message)) => return Err(LifecycleError::Refused(message)),
        Ok(_) => {
            return Err(LifecycleError::Refused("unexpected reply".into()));
        }
        Err(CallError::NotRunning { .. }) => {
            let outcome = if service { "stopped" } else { "is not running" };
            writeln!(out, "The daemon {outcome}.")?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    }
    let stopped = wait_for(|| {
        matches!(
            ipc::call(&socket, Command::Status, CALL_TIMEOUT),
            Err(CallError::NotRunning { .. })
        )
        .then_some(())
    });
    stopped.ok_or(LifecycleError::DidNotStop)?;
    writeln!(out, "The daemon stopped.")?;
    Ok(())
}

fn unit_spec<'a>(paths: &'a Paths, executable: &'a Path) -> UnitSpec<'a> {
    UnitSpec {
        executable,
        config_home: paths.config_home(),
        data_home: paths.data_home(),
    }
}

/// The path to write into the service unit.
pub fn current_executable() -> Result<PathBuf, LifecycleError> {
    std::env::current_exe().map_err(LifecycleError::Executable)
}

fn query(socket: &Path) -> Result<Status, LifecycleError> {
    match ipc::call(socket, Command::Status, CALL_TIMEOUT)? {
        Reply::Status(status) => Ok(status),
        Reply::Error(message) => Err(LifecycleError::Refused(message)),
        _ => Err(LifecycleError::Refused("unexpected reply".into())),
    }
}

/// A daemon that systemd does not know about would make the service fail.
fn refuse_foreground(socket: &Path, systemd: &Systemd) -> Result<(), LifecycleError> {
    let Ok(status) = query(socket) else {
        return Ok(());
    };
    if systemd.is_running()? {
        Ok(())
    } else {
        Err(LifecycleError::RunningOutsideService(status.pid))
    }
}

/// systemd reporting success does not mean the daemon is ready, so ask it.
fn report_running(socket: &Path, out: &mut impl Write) -> Result<(), LifecycleError> {
    let status = wait_for(|| query(socket).ok()).ok_or(LifecycleError::DidNotStart)?;
    writeln!(out, "The daemon is running (pid {}).", status.pid)?;
    Ok(())
}

fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let begun = Instant::now();
    loop {
        if let Some(found) = probe() {
            return Some(found);
        }
        if begun.elapsed() >= WAIT_TIMEOUT {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsString, io::Read, os::unix::net::UnixListener};

    use super::*;
    use crate::adapters::systemd::tests::fake;

    const EXE: &str = "/usr/bin/detachd";

    fn paths_in(dir: &Path) -> Paths {
        let base = OsString::from(dir);
        Paths::resolve(|name| name.starts_with("XDG_").then(|| base.clone())).unwrap()
    }

    fn status_of(paths: &Paths, systemd: &Systemd) -> (Health, String) {
        let mut out = Vec::new();
        let health = status(paths, systemd, Path::new(EXE), &mut out).unwrap();
        (health, String::from_utf8(out).unwrap())
    }

    #[test]
    fn connecting_says_why_the_last_attempt_failed() {
        let failed = ipc::DeliveryState::Connecting {
            attempts: 2,
            reason: Some("the bot is unreachable".to_owned()),
        };
        assert_eq!(
            describe(&failed),
            "connecting; 2 attempt(s) failed (last: the bot is unreachable)"
        );
        let counted = ipc::DeliveryState::Connecting {
            attempts: 2,
            reason: None,
        };
        assert_eq!(describe(&counted), "connecting; 2 attempt(s) failed");
    }

    #[test]
    fn status_without_a_daemon_or_service_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let (systemd, calls) = fake(dir.path(), "inactive");

        let (health, report) = status_of(&paths_in(dir.path()), &systemd);

        assert_eq!(health, Health::NotRunning);
        assert!(report.contains("detachd start"));
        assert!(report.contains("detachd service install"));
        assert!(calls.borrow().is_empty());
        assert!(
            !dir.path().join("detachd").exists(),
            "status changes nothing"
        );
    }

    #[test]
    fn delivery_lines_say_what_is_sent_and_what_waits() {
        let status = Status {
            pid: 1,
            version: "0".to_owned(),
            uptime_secs: 0,
            schema_version: 4,
            data_dir: String::new(),
            notifications: Some(false),
            delivery: Some(ipc::DeliveryStatus {
                state: ipc::DeliveryState::Ready,
                queue: Some(ipc::QueueStatus {
                    pending: 2,
                    held: 1,
                    failed: 0,
                }),
            }),
        };
        let mut out = Vec::new();

        report_delivery(&status, &mut out).unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Notify:   off\nDelivery: connected; 2 pending, 1 held, 0 failed\n"
        );
    }

    #[test]
    fn status_reports_a_stale_socket_and_an_outdated_unit() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        std::fs::create_dir_all(paths.runtime_dir().unwrap()).unwrap();
        drop(UnixListener::bind(paths.socket_file().unwrap()).unwrap());
        let (systemd, _) = fake(dir.path(), "failed");
        systemd
            .install(&unit_spec(&paths, Path::new("/old/detachd")))
            .unwrap();

        let (health, report) = status_of(&paths, &systemd);

        assert_eq!(health, Health::NotRunning);
        assert!(report.contains("left its socket"));
        assert!(report.contains("installed, failed"));
        assert!(report.contains("out of date"));
    }

    #[test]
    fn status_shows_why_the_daemon_cannot_be_understood() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        std::fs::create_dir_all(paths.runtime_dir().unwrap()).unwrap();
        let listener = UnixListener::bind(paths.socket_file().unwrap()).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).unwrap();
            let mut request = vec![0; u32::from_be_bytes(header) as usize];
            stream.read_exact(&mut request).unwrap();
            stream.write_all(b"\0\0\0\x04junk").unwrap();
        });
        let (systemd, _) = fake(dir.path(), "inactive");

        let (health, report) = status_of(&paths, &systemd);

        server.join().unwrap();
        assert_eq!(health, Health::Broken);
        assert!(report.contains("malformed message: expected"), "{report}");
    }

    #[test]
    fn stop_without_a_daemon_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (systemd, _) = fake(dir.path(), "inactive");
        let mut out = Vec::new();

        stop(&paths_in(dir.path()), &systemd, &mut out).unwrap();

        assert!(String::from_utf8(out).unwrap().contains("not running"));
    }

    #[test]
    fn stop_goes_through_systemd_when_the_service_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(dir.path());
        let (systemd, calls) = fake(dir.path(), "active");
        systemd.install(&unit_spec(&paths, Path::new(EXE))).unwrap();
        calls.borrow_mut().clear();
        let mut out = Vec::new();

        stop(&paths, &systemd, &mut out).unwrap();

        let expected = ["is-active detachd.service", "stop detachd.service"];
        assert_eq!(*calls.borrow(), expected);
        assert!(String::from_utf8(out).unwrap().contains("stopped"));
    }

    #[test]
    fn start_requires_an_installed_service() {
        let dir = tempfile::tempdir().unwrap();
        let (systemd, calls) = fake(dir.path(), "inactive");

        let result = start(&paths_in(dir.path()), &systemd, &mut Vec::new());

        assert!(matches!(
            result,
            Err(LifecycleError::Service(ServiceError::NotInstalled))
        ));
        assert!(calls.borrow().is_empty());
    }
}
