//! `detachd notify test`: checks the messaging setup and sends one test message.
//!
//! It runs without the daemon. It never retries: a retry could duplicate the
//! message, so an unknown outcome is reported for the owner to check.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::adapters::telegram::credentials::{CredentialError, load_bot_token};
use crate::adapters::telegram::settings::{Format, TelegramSettings};
use crate::adapters::telegram::{ConnectError, TelegramProvider};
use crate::domain::DomainError;
use crate::messaging::{DeliveryError, Markdown, MessagingProvider};

const TEST_TEXT: &str = "Detachd test message: if you can read this, Detachd can deliver to this chat. No action is needed.";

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
    if settings.format != Format::Plain {
        // Said before any request, so an explicit rich or HTML setting is never
        // silently ignored.
        let name = format!("{:?}", settings.format).to_lowercase();
        writeln!(
            out,
            "Note: format is {name} in the configuration, but this test sends plain text only. \
             It does not verify rich or HTML formatting."
        )?;
    }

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

    let text = Markdown::new(TEST_TEXT)?;
    match provider.send(provider.conversation(), &text).await {
        Ok(delivered) => {
            writeln!(
                out,
                "Sent the test message (message id {}).",
                delivered.message_id.as_str()
            )?;
            Ok(())
        }
        Err(error) => Err(NotifyError::Send(send_failure(&error))),
    }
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
    use crate::adapters::telegram::settings::{ApiEndpoint, ChatId};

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
    fn an_explicit_rich_format_is_said_before_anything_is_sent() {
        let dir = tempfile::tempdir().unwrap();
        let missing_token = dir.path().join("telegram.token");
        let mut out = Vec::new();

        // The token file does not exist, so the test fails before any request.
        let result = test(
            Some(&settings(Format::Rich)),
            &dir.path().join("config.toml"),
            &missing_token,
            &mut out,
        );

        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains("format is rich"), "{shown}");
        assert!(shown.contains("plain text only"), "{shown}");
        assert!(matches!(result, Err(NotifyError::Token(_))));
    }

    #[test]
    fn plain_format_needs_no_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();

        let _ = test(
            Some(&settings(Format::Plain)),
            &dir.path().join("config.toml"),
            &dir.path().join("telegram.token"),
            &mut out,
        );

        assert!(out.is_empty());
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
