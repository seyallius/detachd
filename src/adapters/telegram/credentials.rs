//! The bot token. It is read from a Detachd-owned file, never from an argument,
//! an environment variable or the configuration file.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::paths::own_uid;

// Without O_NOFOLLOW a symbolic link would be followed; without O_NONBLOCK,
// opening a named pipe would wait for a writer. The checks below run on the
// handle opened with both, so they describe the file that is read.

/// Longest token file accepted. A real token is under 100 bytes.
const MAX_TOKEN_FILE: u64 = 4096;

/// The text is not a bot token. The text itself is never included, so that a
/// mistyped token cannot end up in a log.
#[derive(Debug, thiserror::Error)]
#[error(
    "the bot token must look like <bot id>:<secret>, with a numeric bot id and a secret of letters, digits, '-' and '_'"
)]
pub struct TokenError;

/// A bot token, `<bot id>:<secret>`. The secret is never printed: `Debug` is
/// redacted and there is no `Display`.
#[derive(PartialEq, Eq)]
pub struct BotToken {
    bot_id: u64,
    text: String,
}

impl BotToken {
    /// Parses the token, ignoring surrounding whitespace such as a final newline.
    pub fn parse(text: &str) -> Result<Self, TokenError> {
        let text = text.trim();
        let (id, secret) = text.split_once(':').ok_or(TokenError)?;
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(TokenError);
        }
        let bot_id = id.parse::<u64>().map_err(|_| TokenError)?;
        let secret_ok = !secret.is_empty()
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !secret_ok {
            return Err(TokenError);
        }
        Ok(Self {
            bot_id,
            text: text.to_owned(),
        })
    }

    /// The numeric bot id. It identifies the bot, so it is not secret.
    pub fn bot_id(&self) -> u64 {
        self.bot_id
    }

    /// The whole token, for building a request URL. Never log or format it.
    pub fn expose(&self) -> &str {
        &self.text
    }
}

impl fmt::Debug for BotToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BotToken(<redacted>)")
    }
}

/// Why the token file cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error(
        "cannot open the bot token file {}: create it containing the bot token, run `chmod 600` on it, and do not make it a symbolic link",
        .path.display()
    )]
    Open { path: PathBuf, source: io::Error },
    #[error("the bot token file {} must be a regular file", .0.display())]
    NotRegular(PathBuf),
    #[error("the bot token file {} must belong to the user running Detachd", .0.display())]
    NotOwned(PathBuf),
    #[error(
        "the bot token file {} must not be readable by group or others; run `chmod 600` on it",
        .0.display()
    )]
    Permissions(PathBuf),
    #[error("the bot token file {} is larger than {MAX_TOKEN_FILE} bytes", .0.display())]
    TooLarge(PathBuf),
    #[error("cannot read the bot token file {}", .path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("the bot token file {} is not usable", .path.display())]
    Token {
        path: PathBuf,
        #[source]
        source: TokenError,
    },
}

/// Reads the bot token from `path`.
///
/// Every check runs on the handle the file was opened with, so the file that
/// is checked is the file that is read: there is no window in which a path could
/// be replaced by a link or another file.
pub fn load_bot_token(path: &Path) -> Result<BotToken, CredentialError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|source| CredentialError::Open {
            path: path.to_owned(),
            source,
        })?;
    let read = |source: io::Error| CredentialError::Read {
        path: path.to_owned(),
        source,
    };
    let meta = file.metadata().map_err(read)?;
    if !meta.is_file() {
        return Err(CredentialError::NotRegular(path.to_owned()));
    }
    if meta.uid() != own_uid().map_err(read)? {
        return Err(CredentialError::NotOwned(path.to_owned()));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(CredentialError::Permissions(path.to_owned()));
    }
    if meta.len() > MAX_TOKEN_FILE {
        return Err(CredentialError::TooLarge(path.to_owned()));
    }
    // Bounded again while reading, in case the file grows after the check.
    let mut text = String::new();
    file.take(MAX_TOKEN_FILE + 1)
        .read_to_string(&mut text)
        .map_err(read)?;
    if text.len() as u64 > MAX_TOKEN_FILE {
        return Err(CredentialError::TooLarge(path.to_owned()));
    }
    BotToken::parse(&text).map_err(|source| CredentialError::Token {
        path: path.to_owned(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    use super::*;

    const TOKEN: &str = "123456:FAKE-test_secret";

    fn write(dir: &Path, name: &str, contents: &[u8], mode: u32) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn loads_a_private_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "telegram.token",
            format!("{TOKEN}\n").as_bytes(),
            0o600,
        );

        let token = load_bot_token(&path).unwrap();

        assert_eq!(token.bot_id(), 123_456);
        assert_eq!(token.expose(), TOKEN);
    }

    #[test]
    fn accepts_owner_only_modes_and_rejects_any_access_by_others() {
        let dir = tempfile::tempdir().unwrap();
        for (mode, accepted) in [
            (0o600, true),
            (0o400, true),
            (0o640, false),
            (0o604, false),
            (0o660, false),
            (0o666, false),
        ] {
            let path = write(
                dir.path(),
                &format!("token-{mode:o}"),
                TOKEN.as_bytes(),
                mode,
            );
            assert_eq!(load_bot_token(&path).is_ok(), accepted, "{mode:o}");
        }
    }

    #[test]
    fn refuses_symbolic_links_even_to_a_good_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = write(dir.path(), "real", TOKEN.as_bytes(), 0o600);
        let link = dir.path().join("link");
        symlink(&target, &link).unwrap();

        assert!(matches!(
            load_bot_token(&link),
            Err(CredentialError::Open { .. })
        ));
    }

    #[test]
    fn refuses_directories_and_named_pipes_without_waiting_on_them() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("dir");
        fs::create_dir(&directory).unwrap();
        assert!(matches!(
            load_bot_token(&directory),
            Err(CredentialError::NotRegular(_))
        ));

        let pipe = dir.path().join("pipe");
        assert!(
            Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .unwrap()
                .success()
        );
        assert!(matches!(
            load_bot_token(&pipe),
            Err(CredentialError::NotRegular(_))
        ));
    }

    #[test]
    fn refuses_unusable_contents_without_echoing_them() {
        let dir = tempfile::tempdir().unwrap();
        let cases: [&[u8]; 5] = [
            b"",
            b"SECRETMARK",
            b"abc:SECRETMARK",
            b"123:SECRETMARK bad",
            &[0xff, 0xfe, b'S', b'E'],
        ];
        for (index, contents) in cases.into_iter().enumerate() {
            let path = write(dir.path(), &format!("bad-{index}"), contents, 0o600);

            let error = load_bot_token(&path).unwrap_err();

            assert!(!error.to_string().contains("SECRETMARK"), "{error}");
        }
    }

    #[test]
    fn refuses_an_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let padded = format!("{TOKEN}{}", " ".repeat(MAX_TOKEN_FILE as usize));
        let path = write(dir.path(), "big", padded.as_bytes(), 0o600);

        assert!(matches!(
            load_bot_token(&path),
            Err(CredentialError::TooLarge(_))
        ));
    }

    #[test]
    fn the_secret_is_not_in_debug_output() {
        let token = BotToken::parse(TOKEN).unwrap();

        let shown = format!("{token:?}");

        assert_eq!(shown, "BotToken(<redacted>)");
    }
}
