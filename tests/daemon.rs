//! The daemon as a real process: signals, exclusivity and crash recovery. Each
//! test uses throwaway XDG directories and never touches systemd.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use detachd::ipc::{self, Reply};

const WAIT: Duration = Duration::from_secs(10);

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_detachd"));
    command
        .arg("run")
        .env_clear()
        .env("HOME", root)
        .env("XDG_RUNTIME_DIR", root)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn socket(root: &Path) -> PathBuf {
    root.join("detachd/daemon.sock")
}

/// A running daemon, killed on drop so a failed test leaves nothing behind.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    /// Starts a daemon and waits until it answers.
    fn start(root: &Path) -> Self {
        let daemon = Self(command(root).spawn().unwrap());
        wait_until(|| ipc::call(&socket(root), ipc::Command::Status, WAIT).is_ok());
        daemon
    }

    fn signal(&mut self, signal: &str) -> ExitStatus {
        let pid = self.0.id().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success());
        let mut exit = None;
        wait_until(|| {
            exit = self.0.try_wait().unwrap();
            exit.is_some()
        });
        exit.unwrap()
    }
}

fn wait_until(mut done: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < WAIT, "timed out");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs a client command against the daemon under `root`. Only commands that
/// cannot reach the real systemd are safe here: nothing is installed under this
/// `HOME`.
fn client(root: &Path, args: &[&str]) -> (Option<i32>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_detachd"))
        .args(args)
        .env_clear()
        .env("HOME", root)
        .env("XDG_RUNTIME_DIR", root)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    (output.status.code(), stdout)
}

#[test]
fn status_and_stop_work_end_to_end_despite_a_broken_config() {
    let root = tempfile::tempdir().unwrap();
    let mut daemon = Daemon::start(root.path());
    let config_dir = root.path().join(".config/detachd");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), "nonsense =").unwrap();

    let (code, report) = client(root.path(), &["status"]);
    assert_eq!(code, Some(0), "{report}");
    assert!(report.contains(&format!("running (pid {}", daemon.0.id())));
    assert!(report.contains("invalid config file"));

    let (code, report) = client(root.path(), &["stop"]);
    assert_eq!(code, Some(0), "{report}");
    wait_until(|| daemon.0.try_wait().unwrap().is_some());

    let (code, report) = client(root.path(), &["status"]);
    assert_eq!(code, Some(3), "{report}");
}

#[test]
fn termination_signals_shut_down_cleanly() {
    for signal in ["-TERM", "-INT"] {
        let root = tempfile::tempdir().unwrap();
        let mut daemon = Daemon::start(root.path());

        assert!(daemon.signal(signal).success(), "{signal}");
        assert!(!socket(root.path()).exists(), "{signal}");
    }
}

#[test]
fn a_second_daemon_exits_with_a_distinct_code() {
    let root = tempfile::tempdir().unwrap();
    let _first = Daemon::start(root.path());

    let second = command(root.path()).status().unwrap();

    assert_eq!(second.code(), Some(75));
    let reply = ipc::call(&socket(root.path()), ipc::Command::Status, WAIT);
    assert!(matches!(reply, Ok(Reply::Status(_))));
}

#[test]
fn a_killed_daemon_can_be_started_again() {
    let root = tempfile::tempdir().unwrap();
    Daemon::start(root.path()).signal("-KILL");
    assert!(socket(root.path()).exists(), "the crash leaves a socket");

    let mut restarted = Daemon::start(root.path());

    assert!(restarted.signal("-TERM").success());
}

#[test]
fn a_relative_path_is_resolved_where_the_command_runs() {
    let root = tempfile::tempdir().unwrap();
    let _daemon = Daemon::start(root.path());
    let app = root.path().canonicalize().unwrap().join("app");
    std::fs::create_dir_all(app.join("src")).unwrap();
    let project = |dir: &Path, args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_detachd"))
            .arg("project")
            .args(args)
            .current_dir(dir)
            .env_clear()
            .env("HOME", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let added = project(&app, &["add"]);
    assert_eq!(added, format!("Added project app: {}\n", app.display()));

    let owner = project(&app.join("src"), &["which"]);
    assert!(
        owner.contains("belongs to project app (enabled)"),
        "{owner}"
    );

    project(&app, &["disable", "APP"]);
    let listed = project(&app, &["list"]);
    assert_eq!(
        listed,
        format!("app  disabled, notifications on  {}\n", app.display())
    );

    project(&app, &["remove", "app"]);
    assert!(project(&app, &["list"]).starts_with("No projects."));
    assert!(app.is_dir());
}

#[test]
fn a_refused_project_command_fails_with_the_reason() {
    let root = tempfile::tempdir().unwrap();
    let _daemon = Daemon::start(root.path());

    let output = Command::new(env!("CARGO_BIN_EXE_detachd"))
        .args(["project", "info", "nothing"])
        .env_clear()
        .env("HOME", root.path())
        .env("XDG_RUNTIME_DIR", root.path())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no project is named `nothing`"), "{stderr}");
}
