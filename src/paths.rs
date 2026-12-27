//! Linux XDG base-directory resolution for Detachd's files.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const APP_DIR: &str = "detachd";

/// Longest Unix socket path Linux accepts (`sun_path` minus the NUL).
const MAX_SOCKET_PATH: usize = 107;

/// Failure to resolve Detachd's directories.
#[derive(Debug, thiserror::Error)]
pub enum PathsError {
    /// Neither an absolute `XDG_*` directory nor an absolute `HOME` is available.
    #[error("cannot locate the home directory; set HOME to an absolute path")]
    NoHome,
    #[error("XDG_RUNTIME_DIR is not set to an absolute path (normally /run/user/<uid>)")]
    NoRuntimeDir,
    #[error("socket path {} is too long; use a shorter XDG_RUNTIME_DIR", .0.display())]
    SocketPathTooLong(PathBuf),
}

/// Where Detachd reads its configuration and keeps its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    config_dir: PathBuf,
    data_dir: PathBuf,
    /// Optional: only the daemon and its clients need it.
    runtime_dir: Option<PathBuf>,
}

impl Paths {
    /// Resolves directories from the process environment.
    pub fn from_env() -> Result<Self, PathsError> {
        Self::resolve(env_var)
    }

    /// Resolves directories using `get` to look up environment variables.
    ///
    /// Per the XDG specification, empty or relative values are ignored and the
    /// `$HOME`-based default is used instead. `HOME` is only required when a
    /// default is actually needed.
    pub fn resolve(get: impl Fn(&str) -> Option<OsString>) -> Result<Self, PathsError> {
        let home = absolute(get("HOME"));
        let base = |var: &str, default: &str| {
            absolute(get(var))
                .or_else(|| home.as_ref().map(|home| home.join(default)))
                .map(|dir| dir.join(APP_DIR))
                .ok_or(PathsError::NoHome)
        };
        Ok(Self {
            config_dir: base("XDG_CONFIG_HOME", ".config")?,
            data_dir: base("XDG_DATA_HOME", ".local/share")?,
            runtime_dir: absolute(get("XDG_RUNTIME_DIR")).map(|dir| dir.join(APP_DIR)),
        })
    }

    /// The optional TOML configuration file.
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// The XDG configuration base directory (the parent of Detachd's own).
    pub fn config_home(&self) -> &Path {
        self.config_dir.parent().unwrap_or(&self.config_dir)
    }

    /// The XDG data base directory (the parent of Detachd's own).
    pub fn data_home(&self) -> &Path {
        self.data_dir.parent().unwrap_or(&self.data_dir)
    }

    /// Directory holding the daemon's socket and lock.
    pub fn runtime_dir(&self) -> Result<&Path, PathsError> {
        self.runtime_dir.as_deref().ok_or(PathsError::NoRuntimeDir)
    }

    /// The daemon's Unix socket, checked to fit the kernel's length limit.
    pub fn socket_file(&self) -> Result<PathBuf, PathsError> {
        let path = self.runtime_dir()?.join("daemon.sock");
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            return Err(PathsError::SocketPathTooLong(path));
        }
        Ok(path)
    }

    /// Directory holding mutable state. Created on demand with private permissions.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Creates the data directory, and any missing parents, readable only by
    /// the owner. A pre-existing data directory is tightened to match.
    pub fn create_data_dir(&self) -> io::Result<()> {
        create_private_dir(&self.data_dir)
    }

    /// The SQLite database file.
    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join("detachd.db")
    }
}

/// Creates `dir` with mode `0700`, tightening it if it already exists. Fails if
/// it belongs to another user, unless running as root.
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, Permissions::from_mode(0o700))
}

/// The effective user id of this process: the owner of `/proc/self`.
pub(crate) fn own_uid() -> io::Result<u32> {
    fs::metadata("/proc/self").map(|meta| meta.uid())
}

fn env_var(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(vars: &[(&str, &str)]) -> Result<Paths, PathsError> {
        Paths::resolve(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(*value))
        })
    }

    #[test]
    fn xdg_variables_take_precedence_over_home() {
        let vars = [
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "/cfg"),
            ("XDG_DATA_HOME", "/data"),
        ];
        let paths = resolve(&vars).unwrap();
        assert_eq!(
            paths.config_file(),
            PathBuf::from("/cfg/detachd/config.toml")
        );
        assert_eq!(paths.data_dir(), Path::new("/data/detachd"));
        assert_eq!(
            paths.database_file(),
            PathBuf::from("/data/detachd/detachd.db")
        );
    }

    #[test]
    fn falls_back_to_home_defaults() {
        let paths = resolve(&[("HOME", "/home/u")]).unwrap();
        let config = PathBuf::from("/home/u/.config/detachd/config.toml");
        assert_eq!(paths.config_file(), config);
        assert_eq!(paths.data_dir(), Path::new("/home/u/.local/share/detachd"));
    }

    #[test]
    fn ignores_relative_and_empty_xdg_values() {
        let vars = [
            ("HOME", "/home/u"),
            ("XDG_CONFIG_HOME", "relative/cfg"),
            ("XDG_DATA_HOME", ""),
        ];
        let paths = resolve(&vars).unwrap();
        let config = PathBuf::from("/home/u/.config/detachd/config.toml");
        assert_eq!(paths.config_file(), config);
        assert_eq!(paths.data_dir(), Path::new("/home/u/.local/share/detachd"));
    }

    #[test]
    fn home_is_not_needed_when_xdg_variables_are_set() {
        let vars = [("XDG_CONFIG_HOME", "/cfg"), ("XDG_DATA_HOME", "/data")];
        assert!(resolve(&vars).is_ok());
    }

    #[test]
    fn creates_a_private_data_dir_and_tightens_an_existing_one() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_str().unwrap();
        let paths = resolve(&[("XDG_CONFIG_HOME", base), ("XDG_DATA_HOME", base)]).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        paths.create_data_dir().unwrap();
        assert_eq!(mode(paths.data_dir()), 0o700);

        fs::set_permissions(paths.data_dir(), Permissions::from_mode(0o755)).unwrap();
        paths.create_data_dir().unwrap();
        assert_eq!(mode(paths.data_dir()), 0o700);
    }

    #[test]
    fn runtime_dir_is_only_required_when_used() {
        let paths = resolve(&[("HOME", "/home/u")]).unwrap();
        assert!(matches!(paths.socket_file(), Err(PathsError::NoRuntimeDir)));

        let vars = [("HOME", "/home/u"), ("XDG_RUNTIME_DIR", "/run/user/1")];
        let socket = resolve(&vars).unwrap().socket_file().unwrap();
        assert_eq!(socket, PathBuf::from("/run/user/1/detachd/daemon.sock"));
    }

    #[test]
    fn rejects_a_socket_path_the_kernel_cannot_bind() {
        let long = format!("/{}", "x".repeat(MAX_SOCKET_PATH));
        let vars = [("HOME", "/home/u"), ("XDG_RUNTIME_DIR", long.as_str())];
        let result = resolve(&vars).unwrap().socket_file();
        assert!(matches!(result, Err(PathsError::SocketPathTooLong(_))));
    }

    #[test]
    fn own_uid_is_the_owner_of_the_files_we_create() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let owner = file.as_file().metadata().unwrap().uid();
        assert_eq!(own_uid().unwrap(), owner);
    }

    #[test]
    fn fails_without_any_usable_base_directory() {
        assert!(matches!(resolve(&[]), Err(PathsError::NoHome)));
        let relative_home = [("HOME", "relative")];
        assert!(matches!(resolve(&relative_home), Err(PathsError::NoHome)));
    }
}
