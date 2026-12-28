//! Finding Claude Code and checking that it is what it looks like.

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const EXECUTABLE: &str = "claude";
/// What follows the version in `claude --version`.
const SIGNATURE: &str = " (Claude Code)";
const POLL: Duration = Duration::from_millis(20);
const MAX_OUTPUT: u64 = 1024;

/// A Claude Code executable that answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installation {
    pub path: PathBuf,
    pub version: String,
}

/// Why no usable Claude Code was found.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("`claude` is not on PATH")]
    NotFound,
    #[error("cannot run {}", .path.display())]
    Run { path: PathBuf, source: io::Error },
    #[error("{} did not answer `--version` in time", .0.display())]
    TimedOut(PathBuf),
    #[error("`{} --version` failed: {status}", .path.display())]
    Failed { path: PathBuf, status: ExitStatus },
    #[error("{} does not look like Claude Code", .0.display())]
    Unrecognised(PathBuf),
}

/// Looks for `claude` in the absolute directories of `search_path` and asks the
/// first one for its version.
pub fn discover(
    search_path: Option<&OsStr>,
    patience: Duration,
) -> Result<Installation, DiscoveryError> {
    let path = search_path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(EXECUTABLE))
        .find(|file| {
            fs::metadata(file)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .ok_or(DiscoveryError::NotFound)?;
    let output = version_output(&path, patience)?;
    match parse_version(&output) {
        Some(version) => Ok(Installation {
            version: version.to_owned(),
            path,
        }),
        None => Err(DiscoveryError::Unrecognised(path)),
    }
}

fn version_output(path: &Path, patience: Duration) -> Result<String, DiscoveryError> {
    let run = |source| DiscoveryError::Run {
        path: path.to_owned(),
        source,
    };
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(run)?;
    let deadline = Instant::now() + patience;
    let status = loop {
        if let Some(status) = child.try_wait().map_err(run)? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().map_err(run)?;
            child.wait().map_err(run)?;
            return Err(DiscoveryError::TimedOut(path.to_owned()));
        }
        thread::sleep(POLL);
    };
    if !status.success() {
        return Err(DiscoveryError::Failed {
            path: path.to_owned(),
            status,
        });
    }
    // shortcut: reads after exit, so a child of `claude` that kept the pipe open
    // would stall this; `--version` starts none.
    let mut output = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout
            .take(MAX_OUTPUT)
            .read_to_end(&mut output)
            .map_err(run)?;
    }
    Ok(String::from_utf8_lossy(&output).into_owned())
}

fn parse_version(output: &str) -> Option<&str> {
    let version = output.lines().next()?.strip_suffix(SIGNATURE)?;
    let plausible = version.len() <= 32
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version.chars().all(|c| c.is_ascii_graphic());
    plausible.then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATIENCE: Duration = Duration::from_secs(10);

    #[test]
    fn finds_the_first_claude_on_the_search_path() {
        let bin = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/bin");
        let search = std::env::join_paths([Path::new("/nonexistent"), &bin]).unwrap();

        let found = discover(Some(&search), PATIENCE).unwrap();

        assert_eq!(found.version, "2.1.358");
        assert_eq!(found.path, bin.join("claude"));
    }

    #[test]
    fn reports_a_missing_executable() {
        let empty = tempfile::tempdir().unwrap();
        let not_executable = tempfile::tempdir().unwrap();
        fs::write(not_executable.path().join("claude"), "").unwrap();

        for search in [None, Some(empty.path()), Some(not_executable.path())] {
            let result = discover(search.map(Path::as_os_str), PATIENCE);
            assert!(
                matches!(result, Err(DiscoveryError::NotFound)),
                "{result:?}"
            );
        }
    }

    #[test]
    fn recognises_only_claude_codes_version_line() {
        assert_eq!(parse_version("2.1.358 (Claude Code)\n"), Some("2.1.358"));
        for output in [
            "",
            "2.1.358\n",
            "claude 2.1 (Claude Code)",
            " (Claude Code)",
        ] {
            assert_eq!(parse_version(output), None, "{output:?}");
        }
    }
}
