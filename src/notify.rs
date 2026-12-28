//! `detachd notify test`: checks the messaging setup and sends one test message.
//!
//! It runs without the daemon. It never retries: a retry could duplicate the
//! message, so an unknown outcome is reported for the owner to check.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use crate::{
    adapters::telegram::{
        ConnectError, TelegramProvider,
        credentials::{CredentialError, load_bot_token},
        settings::TelegramSettings,
    },
    domain::DomainError,
    messaging::{DeliveryError, Markdown, MessagingProvider, deliver},
};

/// The test message is a short Markdown sample, so the chat shows how the
/// configured format renders each common construct, not just that it connects.
/// It stays within one message in every format.
pub(crate) const TEST_MARKDOWN: &str = r#"# Detachd formatting check

This line has **bold**, *italic* and `inline code`. Unicode: café, naïve, 日本語, 🚀.

```rust
fn main() {
    println!("hello");
}
```

- Outer item
  - Nested item
    - Deeper item

| Name | Status |
|------|--------|
| API  | ok     |

> Detachd test message: if you can read this, Detachd can deliver to this chat. No action is needed.
"#;

/// Why the test did not complete.
#[derive(Debug, thiserror::Error)]
pub enum NotifyError {
    #[error(
        "messaging is not configured. Add a [telegram] table with api_url and chat_id to {}. The bot token goes in {}, readable only by you.",
        .config.display(),
        .token.display()
    )]
    NotConfigured { config: PathBuf, token: PathBuf },
    #[error(transparent)]
    Token(#[from] CredentialError),
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error("{0}")]
    Send(String),
    #[error(transparent)]
    Domain(#[from] DomainError),
    #[error("cannot start the test runtime")]
    Runtime(#[source] std::io::Error),
    #[error("cannot write output")]
    Output(#[from] std::io::Error),
}

/// Sends one test message to the configured private chat. The call blocks until
/// the test ends.
pub fn test(
    settings: Option<&TelegramSettings>,
    config_file: &Path,
    token_file: &Path,
    out: &mut impl Write,
) -> Result<(), NotifyError> {
    let settings = settings.ok_or_else(|| NotifyError::NotConfigured {
        config: config_file.to_owned(),
        token: token_file.to_owned(),
    })?;
    // A small runtime of its own: the daemon's runtime is not running here.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(NotifyError::Runtime)?;
    let result = runtime.block_on(send_test(settings, token_file, out));
    // Do not wait for blocking lookups that may still be running.
    runtime.shutdown_background();
    result
}

async fn send_test(
    settings: &TelegramSettings,
    token_file: &Path,
    out: &mut impl Write,
) -> Result<(), NotifyError> {
    let token = load_bot_token(token_file)?;
    let provider = TelegramProvider::connect(settings, token).await?;
    writeln!(
        out,
        "Verified the bot, and that chat_id {} is your private chat, at {}.",
        settings.chat_id.get(),
        settings.api_url.as_str()
    )?;

    let text = Markdown::new(TEST_MARKDOWN)?;
    let plan = provider
        .plan(&text)
        .map_err(|error| NotifyError::Send(send_failure(&error)))?;
    let mut sent = Vec::new();
    let (_, outcome) = deliver(
        &provider,
        provider.conversation(),
        &plan,
        provider.start(&plan),
        |step| {
            if let Ok(accepted) = &step.outcome {
                sent.push(accepted.message_id.as_str().to_owned());
            }
        },
    )
    .await;
    outcome.map_err(|error| NotifyError::Send(send_failure(&error)))?;
    writeln!(
        out,
        "Sent the test message (message id {}).",
        sent.join(", ")
    )?;
    Ok(())
}

/// The owner's explanation of a failed test send. An unknown outcome is named as
/// one, since the message may have arrived.
fn send_failure(error: &DeliveryError) -> String {
    match error {
        DeliveryError::Ambiguous { reason } => format!(
            "the test message may or may not have arrived ({reason}). Check the chat before \
             trying again; this test is not retried."
        ),
        DeliveryError::RateLimited {
            retry_after: Some(wait),
        } => format!(
            "the test message was not sent: Telegram asks to wait {} seconds",
            wait.as_secs()
        ),
        other => format!("the test message was not sent: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::telegram::settings::{ApiEndpoint, ChatId, Format};

    fn settings(format: Format) -> TelegramSettings {
        TelegramSettings {
            api_url: ApiEndpoint::try_from("https://api.telegram.org".to_owned()).unwrap(),
            chat_id: ChatId::try_from(42).unwrap(),
            format,
        }
    }

    #[test]
    fn a_missing_section_names_the_config_and_token_files() {
        let mut out = Vec::new();

        let error = test(
            None,
            Path::new("/cfg/config.toml"),
            Path::new("/cfg/telegram.token"),
            &mut out,
        )
        .unwrap_err();

        let message = error.to_string();
        assert!(message.contains("/cfg/config.toml"), "{message}");
        assert!(message.contains("/cfg/telegram.token"), "{message}");
        assert!(out.is_empty());
    }

    #[test]
    fn a_missing_token_fails_before_any_request_for_every_format() {
        for format in [Format::Auto, Format::Rich, Format::Html, Format::Plain] {
            let dir = tempfile::tempdir().unwrap();
            let mut out = Vec::new();

            // The token file does not exist, so the test fails before any request.
            let result = test(
                Some(&settings(format)),
                &dir.path().join("config.toml"),
                &dir.path().join("telegram.token"),
                &mut out,
            );

            assert!(matches!(result, Err(NotifyError::Token(_))), "{format:?}");
            assert!(out.is_empty(), "{format:?}");
        }
    }

    #[test]
    fn an_unknown_outcome_is_named_as_one_and_not_retried() {
        let text = send_failure(&DeliveryError::Ambiguous {
            reason: "the request timed out before a reply arrived".to_owned(),
        });

        assert!(text.contains("may or may not have arrived"), "{text}");
        assert!(text.contains("not retried"), "{text}");
    }
}

#[cfg(test)]
mod api_tests {
    use std::{
        fs,
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
        thread,
    };

    use super::test;
    use crate::adapters::telegram::settings::{ApiEndpoint, ChatId, Format, TelegramSettings};

    /// A dummy token; the loopback API never checks it.
    const TOKEN: &str = "123:FAKE-test-secret";
    const ACCEPTED_RICH: &str = r#"{"ok":true,"result":{"message_id":7}}"#;
    const RICH_UNSUPPORTED: &str = r#"{"ok":false,"error_code":500,"description":"Bad Request: rich block type \"x\" is not supported"}"#;
    const ACCEPTED_TEXT: &str = r#"{"ok":true,"result":{"message_id":8}}"#;

    /// A loopback Bot API. It answers `sendRichMessage` with `rich`, and it
    /// records the path of every request it receives.
    fn api(rich: &'static str) -> (ApiEndpoint, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&paths);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = answer(stream, rich, &log);
            }
        });
        let endpoint = ApiEndpoint::try_from(format!("http://127.0.0.1:{port}")).unwrap();
        (endpoint, paths)
    }

    fn answer(stream: TcpStream, rich: &str, log: &Mutex<Vec<String>>) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();

        let mut length = 0_usize;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header)?;
            if header.trim_end().is_empty() {
                break;
            }
            if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
        // Read the body so the client is not reset while it is still sending.
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        log.lock().unwrap().push(path.clone());

        let (status, answer_body) = if path.ends_with("/getMe") {
            (200, r#"{"ok":true,"result":{"id":123,"is_bot":true}}"#)
        } else if path.ends_with("/getChat") {
            (200, r#"{"ok":true,"result":{"id":42,"type":"private"}}"#)
        } else if path.ends_with("/sendRichMessage") {
            (200, rich)
        } else if path.ends_with("/sendMessage") {
            (200, ACCEPTED_TEXT)
        } else {
            (404, "Not Found")
        };
        let mut stream = reader.into_inner();
        write!(
            stream,
            "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{answer_body}",
            answer_body.len()
        )
    }

    fn token_file(dir: &Path) -> PathBuf {
        let path = dir.join("telegram.token");
        fs::write(&path, format!("{TOKEN}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        path
    }

    fn settings(endpoint: ApiEndpoint, format: Format) -> TelegramSettings {
        TelegramSettings {
            api_url: endpoint,
            chat_id: ChatId::try_from(42).unwrap(),
            format,
        }
    }

    #[test]
    fn the_test_message_goes_out_as_rich_blocks_and_reports_its_id() {
        let (endpoint, paths) = api(ACCEPTED_RICH);
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();

        test(
            Some(&settings(endpoint, Format::Auto)),
            &dir.path().join("config.toml"),
            &token_file(dir.path()),
            &mut out,
        )
        .unwrap();

        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains("Sent the test message (message id 7)."),
            "{shown}"
        );
        assert!(!shown.contains("FAKE-test-secret"), "{shown}");
        let paths = paths.lock().unwrap();
        assert!(paths.iter().any(|path| path.ends_with("/sendRichMessage")));
        assert!(!paths.iter().any(|path| path.ends_with("/sendMessage")));
    }

    #[test]
    fn the_test_message_is_sent_once_in_every_format() {
        for format in [Format::Auto, Format::Rich, Format::Html, Format::Plain] {
            let (endpoint, paths) = api(ACCEPTED_RICH);
            let dir = tempfile::tempdir().unwrap();
            let mut out = Vec::new();

            test(
                Some(&settings(endpoint, format)),
                &dir.path().join("config.toml"),
                &token_file(dir.path()),
                &mut out,
            )
            .unwrap();

            let paths = paths.lock().unwrap();
            let sends = paths
                .iter()
                .filter(|path| {
                    path.ends_with("/sendRichMessage") || path.ends_with("/sendMessage")
                })
                .count();
            assert_eq!(sends, 1, "{format:?}: {paths:?}");
        }
    }

    #[test]
    fn an_unsupported_rich_format_falls_back_and_the_test_still_reports_its_message() {
        let (endpoint, paths) = api(RICH_UNSUPPORTED);
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();

        test(
            Some(&settings(endpoint, Format::Auto)),
            &dir.path().join("config.toml"),
            &token_file(dir.path()),
            &mut out,
        )
        .unwrap();

        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains("Sent the test message (message id 8)."),
            "{shown}"
        );
        let paths = paths.lock().unwrap();
        assert_eq!(
            paths
                .iter()
                .filter(|p| p.ends_with("/sendRichMessage"))
                .count(),
            1
        );
        assert_eq!(
            paths.iter().filter(|p| p.ends_with("/sendMessage")).count(),
            1
        );
    }

    #[test]
    fn an_explicit_plain_format_sends_plain_text_only() {
        let (endpoint, paths) = api(RICH_UNSUPPORTED);
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();

        test(
            Some(&settings(endpoint, Format::Plain)),
            &dir.path().join("config.toml"),
            &token_file(dir.path()),
            &mut out,
        )
        .unwrap();

        let paths = paths.lock().unwrap();
        assert!(!paths.iter().any(|p| p.ends_with("/sendRichMessage")));
        assert_eq!(
            paths.iter().filter(|p| p.ends_with("/sendMessage")).count(),
            1
        );
    }
}
