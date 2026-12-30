//! The Claude Code integration through the real executable: the hook as Claude
//! Code runs it, and installing it. Everything lives in throwaway directories;
//! the real `claude` and its settings are never touched.

use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixListener,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(10);
const STOP: &str = include_str!("fixtures/claude/stop.json");

fn detachd(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_detachd"));
    command
        .args(args)
        .env_clear()
        .env("HOME", root)
        .env("XDG_RUNTIME_DIR", root);
    command
}

fn run(command: &mut Command) -> (Option<i32>, String, String) {
    text(command.output().unwrap())
}

fn text(output: Output) -> (Option<i32>, String, String) {
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs `command` as a hook would be, with `payload` on standard input.
fn feed(command: &mut Command, payload: &[u8]) -> (Option<i32>, String, String) {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The hook may give up before reading everything.
    let _ = child.stdin.take().unwrap().write_all(payload);
    text(child.wait_with_output().unwrap())
}

fn hook(root: &Path, project_dir: &Path, payload: &[u8]) -> (Option<i32>, String, String) {
    let mut command = detachd(root, &["hook", "claude"]);
    command.env("CLAUDE_PROJECT_DIR", project_dir);
    feed(&mut command, payload)
}

/// The captured `Stop` payload, as if the session were working in `cwd`.
fn stop_in(cwd: &Path) -> Vec<u8> {
    let cwd = cwd.to_str().unwrap();
    STOP.replace("/home/owner/project\",", &format!("{cwd}\","))
        .into_bytes()
}

/// A running daemon, killed on drop.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Daemon {
    fn start(root: &Path) -> Self {
        let child = detachd(root, &["run"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self(child);
        let begun = Instant::now();
        while run(&mut detachd(root, &["session", "list"])).0 != Some(0) {
            assert!(begun.elapsed() < WAIT, "the daemon did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        daemon
    }
}

fn root() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

#[test]
fn a_stop_hook_records_the_session_once() {
    let (_dir, root) = root();
    let _daemon = Daemon::start(&root);
    let app = root.join("app");
    fs::create_dir(&app).unwrap();
    let added = run(detachd(&root, &["project", "add"]).arg(&app));
    assert_eq!(added.0, Some(0), "{}", added.2);

    for _ in 0..2 {
        let (code, stdout, stderr) = hook(&root, &app, &stop_in(&app));
        assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
    }

    let (_, listed, _) = run(&mut detachd(&root, &["session", "list"]));
    assert_eq!(listed.lines().count(), 1, "{listed}");
    let session = "claude:dfb32d70-8f4b-4c6d-85e6-48a9253a16c6";
    assert!(
        listed.contains(&format!("app  {session}  {}", app.display())),
        "{listed}"
    );
}

#[test]
fn a_hook_outside_any_project_is_silent_and_records_nothing() {
    let (_dir, root) = root();
    let _daemon = Daemon::start(&root);

    let (code, stdout, stderr) = hook(&root, &root, &stop_in(&root));

    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");
    let (_, listed, _) = run(&mut detachd(&root, &["session", "list"]));
    assert!(listed.starts_with("No sessions yet."), "{listed}");
}

#[test]
fn a_hook_is_silent_when_the_daemon_is_not_running() {
    let (_dir, root) = root();

    let (code, stdout, stderr) = hook(&root, &root, &stop_in(&root));

    assert_eq!((code, stdout.as_str()), (Some(0), ""));
    assert_eq!(stderr, "");
}

#[test]
fn a_configured_hook_with_no_daemon_says_the_completion_was_not_sent() {
    let (_dir, root) = root();
    write_telegram_config(&root);

    let (code, stdout, stderr) = hook(&root, &root, &stop_in(&root));

    // Messaging is wanted, so the lost completion is reported: one line, exit 1.
    assert_eq!((code, stdout.as_str()), (Some(1), ""));
    assert_eq!(stderr.lines().count(), 1, "{stderr}");
    assert!(stderr.starts_with("detachd hook: "), "{stderr}");
    assert!(stderr.contains("was not sent"), "{stderr}");
    assert!(stderr.contains("`detachd start`"), "{stderr}");
}

#[test]
fn a_hook_that_cannot_use_its_input_fails_without_blocking_claude() {
    let (_dir, root) = root();
    let oversized = vec![b' '; 9 * 1024 * 1024];

    for payload in [&b""[..], b"not json", &oversized] {
        let (code, stdout, stderr) = hook(&root, &root, payload);

        // 1, never 2: exit status 2 would make Claude continue.
        assert_eq!((code, stdout.as_str()), (Some(1), ""));
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.starts_with("detachd hook: "), "{stderr}");
    }
}

/// An older daemon in the test's runtime directory. It refuses the capability probe
/// as malformed, then records the turn it is sent, as an older daemon did. The
/// thread ends after both requests are answered.
fn older_daemon(root: &Path) -> std::thread::JoinHandle<()> {
    fs::create_dir_all(root.join("detachd")).unwrap();
    let listener = UnixListener::bind(root.join("detachd/daemon.sock")).unwrap();
    let replies: [&[u8]; 2] = [
        br#"{"version":1,"reply":{"error":"malformed message"}}"#,
        br#"{"version":1,"reply":{"noted":{"recorded":true}}}"#,
    ];
    std::thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).unwrap();
            let mut request = vec![0; u32::from_be_bytes(header) as usize];
            stream.read_exact(&mut request).unwrap();
            stream
                .write_all(&(reply.len() as u32).to_be_bytes())
                .unwrap();
            stream.write_all(reply).unwrap();
        }
    })
}

/// Configures Telegram in the test's home, so notifications are wanted. Only the
/// parsed fields matter: no token is read and nothing is contacted.
fn write_telegram_config(home: &Path) {
    let dir = home.join(".config/detachd");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.toml"),
        "[telegram]\napi_url = \"https://api.telegram.org\"\nchat_id = 42\n",
    )
    .unwrap();
}

#[test]
fn a_hook_meeting_an_older_daemon_says_how_to_replace_it() {
    let (_dir, root) = root();
    write_telegram_config(&root);
    let server = older_daemon(&root);

    let (code, stdout, stderr) = hook(&root, &root, &stop_in(&root));

    server.join().unwrap();
    assert_eq!((code, stdout.as_str()), (Some(1), ""));
    assert!(stderr.contains("`detachd restart`"), "{stderr}");
}

#[test]
fn an_unconfigured_hook_meeting_an_older_daemon_stays_quiet() {
    let (_dir, root) = root();
    let server = older_daemon(&root);

    let (code, stdout, stderr) = hook(&root, &root, &stop_in(&root));

    server.join().unwrap();
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "", ""));
}

#[test]
fn the_installed_command_runs_and_can_be_removed_again() {
    let (_dir, root) = root();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/bin");
    let settings = root.join(".claude/settings.json");
    let hooks = |action: &str| {
        let mut command = detachd(&root, &["hooks", action]);
        command.env("PATH", &fake);
        run(&mut command)
    };

    let (code, report, stderr) = hooks("install");
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        report.contains("Installed the Claude Code hook"),
        "{report}"
    );
    assert!(report.contains("2.1.358"), "{report}");

    // Run the installed line the way Claude Code does.
    let installed: serde_json::Value =
        serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    let line = installed["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    let mut shell = Command::new("/bin/sh");
    shell
        .args(["-c", line])
        .env_clear()
        .env("HOME", &root)
        .env("XDG_RUNTIME_DIR", &root)
        .env("CLAUDE_PROJECT_DIR", &root);
    let (code, stdout, stderr) = feed(&mut shell, &stop_in(&root));
    assert_eq!((code, stdout.as_str()), (Some(0), ""), "{stderr}");

    let (_, status, _) = run(&mut detachd(&root, &["status"]));
    assert!(status.contains("Hooks:    installed"), "{status}");
    assert!(status.contains("`claude` is not on PATH"), "{status}");

    let (code, report, stderr) = hooks("remove");
    assert_eq!(code, Some(0), "{stderr}");
    assert!(report.contains("Removed"), "{report}");
    assert_eq!(fs::read_to_string(&settings).unwrap(), "{}\n");
}
