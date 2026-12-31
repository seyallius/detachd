//! systemd user-service management (Linux).
//!
//! Detachd only ever writes, replaces or removes a unit file that carries its
//! own marker line.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use crate::daemon::ALREADY_RUNNING_EXIT;

pub const UNIT_NAME: &str = "detachd.service";

const MARKER: &str = "# Managed by detachd; `detachd service remove` deletes this file.\n";

/// What the service should run.
#[derive(Debug)]
pub struct UnitSpec<'a> {
    pub executable: &'a Path,
    /// Pinned so the service uses the same directories as the installing shell.
    pub config_home: &'a Path,
    pub data_home: &'a Path,
}

/// The unit file as found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registration {
    Absent,
    Current,
    /// Ours, but not what would be written now (e.g. the binary moved).
    Outdated,
    /// Not written by Detachd; never touched.
    Foreign,
}

/// Failure to manage the service.
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("systemctl not found; this system does not use systemd, use `detachd run`")]
    NoSystemd,
    #[error("`systemctl --user {command}` failed: {stderr}")]
    Command { command: String, stderr: String },
    #[error("{} was not created by detachd; refusing to touch it", .0.display())]
    Foreign(PathBuf),
    #[error("the service is not installed; run `detachd service install`")]
    NotInstalled,
    #[error("{} cannot be written into a unit file; move it to a simpler path", .0.display())]
    UnsupportedPath(PathBuf),
    #[error("cannot {action} {}", .path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

fn io_error(action: &'static str, path: &Path) -> impl FnOnce(io::Error) -> ServiceError {
    let path = path.to_owned();
    move |source| ServiceError::Io {
        action,
        path,
        source,
    }
}

/// Runs `systemctl --user` with the given arguments. Replaced in tests.
pub type Runner = Box<dyn Fn(&[&str]) -> io::Result<Output>>;

/// The current user's systemd manager.
pub struct Systemd {
    unit: PathBuf,
    runner: Runner,
}

impl Systemd {
    /// Manages units under `config_home` using the real `systemctl`.
    pub fn new(config_home: &Path) -> Self {
        Self::with_runner(config_home, Box::new(systemctl))
    }

    pub fn with_runner(config_home: &Path, runner: Runner) -> Self {
        Self {
            unit: config_home.join("systemd/user").join(UNIT_NAME),
            runner,
        }
    }

    pub fn unit_file(&self) -> &Path {
        &self.unit
    }

    pub fn registration(&self, spec: &UnitSpec) -> Result<Registration, ServiceError> {
        let expected = render(spec)?;
        Ok(match self.owned_content()? {
            Owned::Absent => Registration::Absent,
            Owned::Foreign => Registration::Foreign,
            Owned::Ours(content) if content == expected => Registration::Current,
            Owned::Ours(_) => Registration::Outdated,
        })
    }

    /// Whether Detachd's own unit file is present.
    pub fn is_installed(&self) -> bool {
        matches!(self.owned_content(), Ok(Owned::Ours(_)))
    }

    /// Writes the unit and enables it. Safe to repeat. Returns whether the unit
    /// file changed.
    pub fn install(&self, spec: &UnitSpec) -> Result<bool, ServiceError> {
        let content = render(spec)?;
        let changed = match self.owned_content()? {
            Owned::Foreign => return Err(ServiceError::Foreign(self.unit.clone())),
            Owned::Ours(existing) => existing != content,
            Owned::Absent => true,
        };
        if changed {
            self.write(&content)?;
        }
        self.systemctl(&["daemon-reload"])?;
        self.systemctl(&["enable", UNIT_NAME])?;
        Ok(changed)
    }

    /// Stops, disables and deletes the unit. Returns false if there was none.
    pub fn remove(&self) -> Result<bool, ServiceError> {
        match self.owned_content()? {
            Owned::Absent => return Ok(false),
            Owned::Foreign => return Err(ServiceError::Foreign(self.unit.clone())),
            Owned::Ours(_) => {}
        }
        self.systemctl(&["disable", "--now", UNIT_NAME])?;
        fs::remove_file(&self.unit).map_err(io_error("remove", &self.unit))?;
        self.systemctl(&["daemon-reload"])?;
        Ok(true)
    }

    pub fn start(&self) -> Result<(), ServiceError> {
        self.control("start")
    }

    pub fn stop(&self) -> Result<(), ServiceError> {
        self.control("stop")
    }

    pub fn restart(&self) -> Result<(), ServiceError> {
        self.control("restart")
    }

    /// systemd's `ActiveState` word, e.g. `active`, `inactive` or `failed`.
    pub fn active_state(&self) -> Result<String, ServiceError> {
        let args = ["is-active", UNIT_NAME];
        let output = self.run(&args)?;
        // `is-active` exits non-zero for every state but active, so judge by
        // whether it printed a state at all.
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if state.is_empty() {
            return Err(failure(&args, &output));
        }
        Ok(state)
    }

    /// Whether systemd is running, starting or about to restart the service.
    pub fn is_running(&self) -> Result<bool, ServiceError> {
        let state = self.active_state()?;
        Ok(!matches!(state.as_str(), "inactive" | "failed" | "unknown"))
    }

    fn control(&self, verb: &str) -> Result<(), ServiceError> {
        if !self.is_installed() {
            return Err(ServiceError::NotInstalled);
        }
        if verb != "stop" {
            // Clears an exhausted start limit; fails harmlessly otherwise.
            let _ = self.run(&["reset-failed", UNIT_NAME]);
        }
        self.systemctl(&[verb, UNIT_NAME])
    }

    fn run(&self, args: &[&str]) -> Result<Output, ServiceError> {
        (self.runner)(args).map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => ServiceError::NoSystemd,
            _ => ServiceError::Command {
                command: args.join(" "),
                stderr: err.to_string(),
            },
        })
    }

    fn systemctl(&self, args: &[&str]) -> Result<(), ServiceError> {
        let output = self.run(args)?;
        if output.status.success() {
            Ok(())
        } else {
            Err(failure(args, &output))
        }
    }

    fn owned_content(&self) -> Result<Owned, ServiceError> {
        match fs::symlink_metadata(&self.unit) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Owned::Absent),
            Err(err) => return Err(io_error("inspect", &self.unit)(err)),
            // A symlink means someone else arranged this (e.g. a masked unit).
            Ok(meta) if !meta.is_file() => return Ok(Owned::Foreign),
            Ok(_) => {}
        }
        let content = fs::read(&self.unit).map_err(io_error("read", &self.unit))?;
        Ok(match String::from_utf8(content) {
            Ok(text) if text.starts_with(MARKER) => Owned::Ours(text),
            _ => Owned::Foreign,
        })
    }

    /// Replaces the unit atomically.
    fn write(&self, content: &str) -> Result<(), ServiceError> {
        if let Some(dir) = self.unit.parent() {
            fs::create_dir_all(dir).map_err(io_error("create", dir))?;
        }
        let temporary = self
            .unit
            .with_extension(format!("tmp-{}", std::process::id()));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&temporary)
            .and_then(|mut file| {
                file.write_all(content.as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| fs::rename(&temporary, &self.unit))
            .map_err(|source| {
                let _ = fs::remove_file(&temporary);
                io_error("write", &self.unit)(source)
            })
    }
}

enum Owned {
    Absent,
    Foreign,
    Ours(String),
}

fn systemctl(args: &[&str]) -> io::Result<Output> {
    Command::new("systemctl").arg("--user").args(args).output()
}

fn failure(args: &[&str], output: &Output) -> ServiceError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    ServiceError::Command {
        command: args.join(" "),
        stderr,
    }
}

fn render(spec: &UnitSpec) -> Result<String, ServiceError> {
    // systemd expands `$` in commands, but not in `Environment=`.
    let executable = escape(spec.executable, &['"', '\\', '$'])?;
    let config_home = escape(spec.config_home, &['"', '\\'])?;
    let data_home = escape(spec.data_home, &['"', '\\'])?;
    Ok(format!(
        "{MARKER}\
[Unit]
Description=Detachd remote companion daemon
StartLimitIntervalSec=60
StartLimitBurst=5

[Service]
Type=exec
ExecStart=\"{executable}\" run
Environment=\"XDG_CONFIG_HOME={config_home}\"
Environment=\"XDG_DATA_HOME={data_home}\"
Restart=on-failure
RestartSec=5
RestartPreventExitStatus={ALREADY_RUNNING_EXIT}
# SIGTERM goes to the daemon, which stops runs itself (SHUTDOWN_GRACE, 20 s), then
# delivery (10 s) and connections (5 s). The unit may take longer than that, and any
# process left in the service cgroup is killed only after the daemon has exited.
KillMode=mixed
TimeoutStopSec=60

[Install]
WantedBy=default.target
"
    ))
}

/// Makes `path` safe inside a double-quoted unit value, rejecting what cannot
/// be represented rather than guessing at escapes.
fn escape(path: &Path, forbidden: &[char]) -> Result<String, ServiceError> {
    path.to_str()
        .filter(|text| !text.contains(|c: char| c.is_control() || forbidden.contains(&c)))
        // `%` introduces a specifier.
        .map(|text| text.replace('%', "%%"))
        .ok_or_else(|| ServiceError::UnsupportedPath(path.to_owned()))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{cell::RefCell, os::unix::process::ExitStatusExt, process::ExitStatus, rc::Rc};

    use super::*;

    pub(crate) type Calls = Rc<RefCell<Vec<String>>>;

    /// A systemd that records its calls, succeeds, and reports `state`.
    pub(crate) fn fake(config_home: &Path, state: &'static str) -> (Systemd, Calls) {
        let calls = Calls::default();
        let log = Rc::clone(&calls);
        let runner: Runner = Box::new(move |args| {
            log.borrow_mut().push(args.join(" "));
            Ok(Output {
                status: ExitStatus::from_raw(0),
                stdout: format!("{state}\n").into_bytes(),
                stderr: Vec::new(),
            })
        });
        (Systemd::with_runner(config_home, runner), calls)
    }

    fn spec(executable: &str) -> UnitSpec<'_> {
        UnitSpec {
            executable: Path::new(executable),
            config_home: Path::new("/home/u/.config"),
            data_home: Path::new("/home/u/.local/share"),
        }
    }

    #[test]
    fn install_is_idempotent_and_remove_can_be_repeated() {
        let dir = tempfile::tempdir().unwrap();
        let (systemd, calls) = fake(dir.path(), "inactive");
        let spec = spec("/usr/bin/detachd");

        assert_eq!(systemd.registration(&spec).unwrap(), Registration::Absent);
        assert!(systemd.install(&spec).unwrap());
        assert!(!systemd.install(&spec).unwrap());
        assert_eq!(systemd.registration(&spec).unwrap(), Registration::Current);
        let enable = ["daemon-reload", "enable detachd.service"];
        assert_eq!(*calls.borrow(), [enable, enable].concat());

        calls.borrow_mut().clear();
        assert!(systemd.remove().unwrap());
        assert!(!systemd.remove().unwrap());
        assert!(!systemd.unit_file().exists());
        let disable = ["disable --now detachd.service", "daemon-reload"];
        assert_eq!(*calls.borrow(), disable);
    }

    #[test]
    fn a_moved_executable_is_reported_and_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let (systemd, _) = fake(dir.path(), "inactive");
        systemd.install(&spec("/old/detachd")).unwrap();

        let moved = spec("/new/detachd");

        assert_eq!(
            systemd.registration(&moved).unwrap(),
            Registration::Outdated
        );
        assert!(systemd.install(&moved).unwrap());
        let unit = fs::read_to_string(systemd.unit_file()).unwrap();
        assert!(unit.contains("ExecStart=\"/new/detachd\" run\n"));
    }

    #[test]
    fn a_unit_without_the_marker_is_never_touched() {
        let dir = tempfile::tempdir().unwrap();
        let (systemd, calls) = fake(dir.path(), "inactive");
        fs::create_dir_all(systemd.unit_file().parent().unwrap()).unwrap();
        fs::write(systemd.unit_file(), "[Service]\nExecStart=/mine\n").unwrap();
        let spec = spec("/usr/bin/detachd");

        assert!(matches!(
            systemd.install(&spec),
            Err(ServiceError::Foreign(_))
        ));
        assert!(matches!(systemd.remove(), Err(ServiceError::Foreign(_))));
        assert!(matches!(systemd.start(), Err(ServiceError::NotInstalled)));

        assert!(calls.borrow().is_empty());
        let unit = fs::read_to_string(systemd.unit_file()).unwrap();
        assert_eq!(unit, "[Service]\nExecStart=/mine\n");
    }

    #[test]
    fn a_masked_unit_is_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let (systemd, _) = fake(dir.path(), "inactive");
        fs::create_dir_all(systemd.unit_file().parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/dev/null", systemd.unit_file()).unwrap();

        let result = systemd.install(&spec("/usr/bin/detachd"));

        assert!(matches!(result, Err(ServiceError::Foreign(_))));
    }

    #[test]
    fn paths_are_quoted_and_unrepresentable_ones_rejected() {
        let unit = render(&spec("/opt/my apps/100%/detachd")).unwrap();
        assert!(unit.contains("ExecStart=\"/opt/my apps/100%%/detachd\" run\n"));
        assert!(unit.contains("RestartPreventExitStatus=75\n"));

        for bad in ["/a\"b", "/a\\b", "/a$b", "/a\nExecStartPre=/bin/evil"] {
            let result = render(&spec(bad));
            assert!(matches!(result, Err(ServiceError::UnsupportedPath(_))));
        }
    }

    #[test]
    fn failures_name_the_command_and_a_missing_systemctl_is_explained() {
        let dir = tempfile::tempdir().unwrap();
        let failing = Systemd::with_runner(
            dir.path(),
            Box::new(|_| {
                Ok(Output {
                    status: ExitStatus::from_raw(1 << 8),
                    stdout: Vec::new(),
                    stderr: b"Failed to connect to bus".to_vec(),
                })
            }),
        );
        let message = failing.active_state().unwrap_err().to_string();
        assert!(message.contains("is-active"));
        assert!(message.contains("Failed to connect to bus"));

        let missing = Systemd::with_runner(
            dir.path(),
            Box::new(|_| Err(io::Error::from(io::ErrorKind::NotFound))),
        );
        let result = missing.install(&spec("/usr/bin/detachd"));
        assert!(matches!(result, Err(ServiceError::NoSystemd)));
    }
}
