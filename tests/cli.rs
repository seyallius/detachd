//! End-to-end tests of the `detachd` executable. Each run gets a cleared
//! environment and a throwaway `HOME`, so the real user's files are never read
//! or written.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn detachd(home: Option<&Path>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_detachd"));
    command.args(args).env_clear();
    if let Some(home) = home {
        command.env("HOME", home);
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn write_config(home: &Path, text: &str) {
    let dir = home.join(".config/detachd");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.toml"), text).unwrap();
}

#[test]
fn init_creates_a_private_database_and_can_be_repeated() {
    let home = tempfile::tempdir().unwrap();

    let first = detachd(Some(home.path()), &["init"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert!(stdout(&first).contains("schema version"));

    let data = home.path().join(".local/share/detachd");
    assert_eq!(mode(&data), 0o700);
    assert_eq!(mode(&data.join("detachd.db")), 0o600);

    let second = detachd(Some(home.path()), &["init"]);
    assert!(second.status.success(), "{}", stderr(&second));
    assert_eq!(stdout(&first), stdout(&second));
}

#[test]
fn logs_go_to_stderr_at_the_configured_level() {
    let home = tempfile::tempdir().unwrap();

    let default = detachd(Some(home.path()), &["init"]);
    assert!(stderr(&default).contains("database ready"));
    assert!(!stdout(&default).contains("database ready"));

    let quiet = detachd(Some(home.path()), &["--log-level", "error", "init"]);
    assert!(quiet.status.success());
    assert!(!stderr(&quiet).contains("database ready"));
}

#[test]
fn config_sets_the_level_and_the_flag_overrides_it() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "[logging]\nlevel = \"error\"\n");

    let from_config = detachd(Some(home.path()), &["init"]);
    assert!(from_config.status.success(), "{}", stderr(&from_config));
    assert!(!stderr(&from_config).contains("database ready"));

    let overridden = detachd(Some(home.path()), &["init", "--log-level", "info"]);
    assert!(stderr(&overridden).contains("database ready"));
}

#[test]
fn an_invalid_config_fails_before_touching_any_state() {
    let home = tempfile::tempdir().unwrap();
    write_config(home.path(), "[logging]\nlevl = \"debug\"\n");

    let output = detachd(Some(home.path()), &["init"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("config.toml"));
    assert!(!home.path().join(".local/share/detachd").exists());
}

#[test]
fn an_unknown_log_level_is_a_usage_error() {
    let home = tempfile::tempdir().unwrap();

    let output = detachd(Some(home.path()), &["--log-level", "loud", "init"]);

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr(&output).contains("loud"));
}

#[test]
fn without_a_home_directory_it_explains_what_to_set() {
    let output = detachd(None, &["init"]);

    assert!(!output.status.success());
    assert!(stderr(&output).contains("HOME"));
}

#[test]
fn notify_test_says_what_to_add_when_messaging_is_not_configured() {
    let home = tempfile::tempdir().unwrap();

    let output = detachd(Some(home.path()), &["notify", "test"]);

    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("[telegram]"), "{message}");
    assert!(message.contains("telegram.token"), "{message}");
}

#[test]
fn notify_test_reports_an_invalid_config_as_invalid() {
    let home = tempfile::tempdir().unwrap();
    write_config(
        home.path(),
        "[telegram]\napi_url = \"https://rasagram.example\"\nchat_id = 0\n",
    );

    let output = detachd(Some(home.path()), &["notify", "test"]);

    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("invalid config file"), "{message}");
    assert!(!message.contains("not configured"), "{message}");
}
