//! Installs and removes Detachd's hook in Claude Code's user settings. The file
//! belongs to the user: what Detachd did not write is preserved, and a file it
//! does not understand is left alone.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, fchown};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// Ends every command Detachd installs; how it knows its own.
const MARKER: &str = "# detachd-managed";
const EVENT: &str = "Stop";
/// How long Claude Code waits for the hook before giving up on it.
const TIMEOUT_SECS: u64 = 10;
const MAX_SETTINGS: u64 = 4 * 1024 * 1024;

/// Failure to read or change the settings file. Nothing was written.
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("cannot locate the home directory; set HOME to an absolute path")]
    NoHome,
    #[error("CLAUDE_CONFIG_DIR is not an absolute path: {}", .0.display())]
    RelativeConfigDir(PathBuf),
    #[error("cannot read {}", .path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot write {}", .path.display())]
    Write { path: PathBuf, source: io::Error },
    #[error("{} is not a JSON object; fix it by hand first", .path.display())]
    Invalid {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("{}: `{what}` is not what Claude Code expects; fix it by hand first", .path.display())]
    Shape { path: PathBuf, what: &'static str },
    #[error("{} is too large to be a settings file", .0.display())]
    TooLarge(PathBuf),
    #[error("{} is a link to a file that does not exist", .0.display())]
    DanglingLink(PathBuf),
    #[error("{} changed while being updated; try again", .0.display())]
    Changed(PathBuf),
    #[error("the path of this executable is not valid UTF-8: {}", .0.display())]
    Executable(PathBuf),
}

/// Whether the hook is in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookState {
    Installed,
    /// Detachd's hook is there but is not what this executable would install.
    Outdated,
    NotInstalled,
}

/// What [`inspect`] and [`install`] learned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// The state before any change.
    pub state: HookState,
    /// The file turns every hook off.
    pub hooks_disabled: bool,
}

/// The user settings file, from the environment `get` reads.
pub fn user_settings_file(
    get: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, SettingsError> {
    let set = |name| {
        get(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let dir = match set("CLAUDE_CONFIG_DIR") {
        Some(dir) if dir.is_absolute() => dir,
        Some(dir) => return Err(SettingsError::RelativeConfigDir(dir)),
        None => set("HOME")
            .filter(|home| home.is_absolute())
            .ok_or(SettingsError::NoHome)?
            .join(".claude"),
    };
    Ok(dir.join("settings.json"))
}

/// Reports whether the hook for `executable` is installed in `file`.
pub fn inspect(file: &Path, executable: &Path) -> Result<Report, SettingsError> {
    let handler = handler(executable)?;
    Ok(Loaded::read(file)?.report(&handler))
}

/// Installs the hook for `executable`, replacing any other Detachd hook. Does
/// not rewrite a file that already has it.
pub fn install(file: &Path, executable: &Path) -> Result<Report, SettingsError> {
    let handler = handler(executable)?;
    let mut settings = Loaded::read(file)?;
    let report = settings.report(&handler);
    if report.state == HookState::Installed {
        return Ok(report);
    }
    remove_ours(&mut settings.root);
    let shape = |what| SettingsError::Shape {
        path: file.to_owned(),
        what,
    };
    settings
        .root
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| shape("hooks"))?
        .entry(EVENT)
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| shape("hooks.Stop"))?
        .push(json!({ "hooks": [handler] }));
    settings.write()?;
    Ok(report)
}

/// Removes every Detachd hook. False if there was none.
pub fn remove(file: &Path) -> Result<bool, SettingsError> {
    let mut settings = Loaded::read(file)?;
    let removed = remove_ours(&mut settings.root);
    if removed {
        settings.write()?;
    }
    Ok(removed)
}

fn handler(executable: &Path) -> Result<Value, SettingsError> {
    let executable = executable
        .to_str()
        .ok_or_else(|| SettingsError::Executable(executable.to_owned()))?;
    let quoted = executable.replace('\'', r"'\''");
    // `|| exit 1`: exit status 2 from a `Stop` hook makes Claude carry on, and
    // an older or broken executable must never do that.
    let command = format!("'{quoted}' hook claude || exit 1 {MARKER}");
    Ok(json!({ "type": "command", "command": command, "timeout": TIMEOUT_SECS }))
}

fn is_ours(handler: &Value) -> bool {
    handler
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| command.ends_with(MARKER))
}

/// Takes out Detachd's handlers, along with any container that leaves empty.
fn remove_ours(root: &mut Map<String, Value>) -> bool {
    let Some(Value::Object(events)) = root.get_mut("hooks") else {
        return false;
    };
    let mut removed = false;
    let mut emptied = Vec::new();
    for (event, groups) in events.iter_mut() {
        let Value::Array(groups) = groups else {
            continue;
        };
        let mut touched = false;
        groups.retain_mut(|group| {
            let Some(Value::Array(handlers)) = group.get_mut("hooks") else {
                return true;
            };
            let before = handlers.len();
            handlers.retain(|handler| !is_ours(handler));
            let ours = handlers.len() != before;
            touched |= ours;
            !(ours && handlers.is_empty())
        });
        removed |= touched;
        if touched && groups.is_empty() {
            emptied.push(event.clone());
        }
    }
    // `shift_remove` keeps the order of the user's other keys.
    for event in &emptied {
        events.shift_remove(event);
    }
    if !emptied.is_empty() && events.is_empty() {
        root.shift_remove("hooks");
    }
    removed
}

/// The settings as read, remembered so that a concurrent edit is noticed.
struct Loaded {
    /// The file itself, behind any symlinks.
    target: PathBuf,
    original: Option<Vec<u8>>,
    root: Map<String, Value>,
}

impl Loaded {
    fn read(file: &Path) -> Result<Self, SettingsError> {
        let target = match fs::canonicalize(file) {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if fs::symlink_metadata(file).is_ok() {
                    return Err(SettingsError::DanglingLink(file.to_owned()));
                }
                file.to_owned()
            }
            Err(source) => {
                return Err(SettingsError::Read {
                    path: file.to_owned(),
                    source,
                });
            }
        };
        let original = contents(&target)?;
        let root = match &original {
            None => Map::new(),
            Some(bytes) => {
                serde_json::from_slice(bytes).map_err(|source| SettingsError::Invalid {
                    path: file.to_owned(),
                    source,
                })?
            }
        };
        Ok(Self {
            target,
            original,
            root,
        })
    }

    fn report(&self, handler: &Value) -> Report {
        let ours: Vec<(&str, &Value)> = self
            .root
            .get("hooks")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .flat_map(|(event, groups)| {
                groups
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|group| group.get("hooks")?.as_array())
                    .flatten()
                    .filter(|handler| is_ours(handler))
                    .map(move |handler| (event.as_str(), handler))
            })
            .collect();
        let state = match ours[..] {
            [] => HookState::NotInstalled,
            [(EVENT, found)] if found == handler => HookState::Installed,
            _ => HookState::Outdated,
        };
        Report {
            state,
            hooks_disabled: self.root.get("disableAllHooks") == Some(&Value::Bool(true)),
        }
    }

    /// Replaces the file in one step, keeping its mode and owner.
    fn write(&self) -> Result<(), SettingsError> {
        let failed = |source| SettingsError::Write {
            path: self.target.clone(),
            source,
        };
        let mut text = serde_json::to_vec_pretty(&self.root)
            .map_err(|error| failed(io::Error::from(error)))?;
        text.push(b'\n');

        if let Some(dir) = self.target.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(failed)?;
        }
        let temporary = self
            .target
            .with_extension(format!("detachd-{}", std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .map_err(failed)?;
        let replaced = self.replace(&mut file, &temporary, &text);
        if replaced.is_err() {
            // Best effort: the failure being returned matters more.
            let _ = fs::remove_file(&temporary);
        }
        replaced
    }

    fn replace(&self, file: &mut File, temporary: &Path, text: &[u8]) -> Result<(), SettingsError> {
        let failed = |source| SettingsError::Write {
            path: self.target.clone(),
            source,
        };
        if self.original.is_some() {
            let existing = fs::metadata(&self.target).map_err(failed)?;
            let created = file.metadata().map_err(failed)?;
            if (created.uid(), created.gid()) != (existing.uid(), existing.gid()) {
                fchown(&*file, Some(existing.uid()), Some(existing.gid())).map_err(failed)?;
            }
            file.set_permissions(existing.permissions())
                .map_err(failed)?;
        }
        file.write_all(text).map_err(failed)?;
        file.sync_all().map_err(failed)?;
        if contents(&self.target)? != self.original {
            return Err(SettingsError::Changed(self.target.clone()));
        }
        fs::rename(temporary, &self.target).map_err(failed)
    }
}

/// `None` if there is no file.
fn contents(path: &Path) -> Result<Option<Vec<u8>>, SettingsError> {
    let failed = |source| SettingsError::Read {
        path: path.to_owned(),
        source,
    };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(failed(source)),
    };
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.len() as u64 > MAX_SETTINGS {
        return Err(SettingsError::TooLarge(path.to_owned()));
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    const EXECUTABLE: &str = "/opt/detachd/bin/detachd";

    /// Someone's settings, with hooks of their own.
    const THEIRS: &str = r#"{
  "model": "opus",
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "rtk hook claude"
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "notify-send done",
            "async": true
          }
        ]
      }
    ]
  },
  "env": {
    "A": "1"
  }
}
"#;

    fn settings(text: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        fs::write(&file, text).unwrap();
        (dir, file)
    }

    fn state(file: &Path, executable: &str) -> HookState {
        inspect(file, Path::new(executable)).unwrap().state
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn install_then_remove_gives_back_the_same_file() {
        let (_dir, file) = settings(THEIRS);

        install(&file, Path::new(EXECUTABLE)).unwrap();
        let installed = fs::read_to_string(&file).unwrap();
        assert!(installed.contains("rtk hook claude"));
        assert!(installed.contains("notify-send done"));
        assert!(
            installed
                .contains("'/opt/detachd/bin/detachd' hook claude || exit 1 # detachd-managed")
        );
        assert_eq!(state(&file, EXECUTABLE), HookState::Installed);

        assert!(remove(&file).unwrap());
        assert_eq!(fs::read_to_string(&file).unwrap(), THEIRS);
        assert!(!remove(&file).unwrap());
    }

    #[test]
    fn installing_twice_adds_one_hook_and_leaves_the_file_alone() {
        let (_dir, file) = settings("{}");
        install(&file, Path::new(EXECUTABLE)).unwrap();
        // Formatting a rewrite would not preserve.
        let compact: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        fs::write(&file, compact.to_string()).unwrap();

        let report = install(&file, Path::new(EXECUTABLE)).unwrap();

        assert_eq!(report.state, HookState::Installed);
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text, compact.to_string());
        assert_eq!(text.matches(MARKER).count(), 1);
    }

    #[test]
    fn a_moved_executable_replaces_the_old_hook() {
        let (_dir, file) = settings("{}");
        install(&file, Path::new("/old/detachd")).unwrap();
        assert_eq!(state(&file, EXECUTABLE), HookState::Outdated);

        install(&file, Path::new(EXECUTABLE)).unwrap();

        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("/old/detachd"));
        assert_eq!(state(&file, EXECUTABLE), HookState::Installed);
    }

    #[test]
    fn removing_the_only_hook_leaves_no_empty_containers() {
        let (_dir, file) = settings("{}");
        install(&file, Path::new(EXECUTABLE)).unwrap();

        assert!(remove(&file).unwrap());

        assert_eq!(fs::read_to_string(&file).unwrap(), "{}\n");
    }

    #[test]
    fn a_missing_file_is_created_private_and_an_existing_mode_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude/settings.json");
        assert_eq!(state(&file, EXECUTABLE), HookState::NotInstalled);

        install(&file, Path::new(EXECUTABLE)).unwrap();
        assert_eq!(mode(&file), 0o600);

        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        remove(&file).unwrap();
        assert_eq!(mode(&file), 0o644);
    }

    #[test]
    fn a_symlinked_file_stays_a_link() {
        let (dir, real) = settings("{}");
        let link = dir.path().join("link.json");
        symlink(&real, &link).unwrap();

        install(&link, Path::new(EXECUTABLE)).unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(state(&real, EXECUTABLE), HookState::Installed);
    }

    #[test]
    fn a_file_it_does_not_understand_is_not_touched() {
        for text in [
            "",
            "{ // comment\n}",
            "[]",
            r#"{"hooks": []}"#,
            r#"{"hooks": {"Stop": {}}}"#,
        ] {
            let (dir, file) = settings(text);

            assert!(install(&file, Path::new(EXECUTABLE)).is_err(), "{text}");

            assert_eq!(fs::read_to_string(&file).unwrap(), text);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "{text}");
        }
    }

    #[test]
    fn reports_that_hooks_are_turned_off() {
        let (_dir, file) = settings(r#"{"disableAllHooks": true}"#);

        let report = install(&file, Path::new(EXECUTABLE)).unwrap();

        assert!(report.hooks_disabled);
    }

    #[test]
    fn quotes_an_awkward_executable_path_for_the_shell() {
        let value = handler(Path::new("/o'brien/my bin/detachd")).unwrap();

        assert_eq!(
            value["command"],
            r"'/o'\''brien/my bin/detachd' hook claude || exit 1 # detachd-managed"
        );
    }

    #[test]
    fn locates_the_user_settings() {
        let locate = |config_dir: &'static str, home: &'static str| {
            user_settings_file(move |name| match name {
                "CLAUDE_CONFIG_DIR" => Some(config_dir.into()),
                "HOME" => Some(home.into()),
                _ => None,
            })
        };

        let default = locate("", "/home/u").unwrap();
        assert_eq!(default, Path::new("/home/u/.claude/settings.json"));
        let moved = locate("/etc/c", "/home/u").unwrap();
        assert_eq!(moved, Path::new("/etc/c/settings.json"));
        assert!(matches!(
            locate("c", "/home/u"),
            Err(SettingsError::RelativeConfigDir(_))
        ));
        assert!(matches!(locate("", ""), Err(SettingsError::NoHome)));
    }
}
