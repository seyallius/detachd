//! The provider-neutral outbound messaging contract.
//!
//! Every provider implements [`MessagingProvider`]. Formatting, size limits and
//! wire details stay inside the provider's adapter; the application only deals
//! in [`Markdown`] content and the outcome classes below.

use std::future::Future;
use std::time::Duration;

use crate::domain::{ConversationId, DomainError, MessageId, ProviderInstanceId};

/// Notification content in the canonical Markdown form. Never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Markdown(String);

impl Markdown {
    pub fn new(text: impl Into<String>) -> Result<Self, DomainError> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(DomainError::Empty {
                what: "message text",
            });
        }
        Ok(Self(text))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A message the provider accepted, identified within its conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivered {
    pub message_id: MessageId,
}

/// Why a send did not succeed. Each variant says what the delivery queue does
/// next.
///
/// Outbound notifications are at-least-once: a message may arrive twice, but a
/// notification is never dropped without being recorded as failed. This is
/// separate from agent execution, which is never replayed after an uncertain
/// outcome.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    /// The provider rejected the markup. Nothing was delivered. Only this class
    /// may lead to the same content being sent in a simpler format.
    #[error("the provider rejected the formatting: {reason}")]
    Formatting { reason: String },
    /// The provider asked for a pause. Nothing was delivered. Retry after
    /// `retry_after` when it is given, otherwise with the usual backoff.
    #[error("the provider is rate limiting the bot")]
    RateLimited { retry_after: Option<Duration> },
    /// Nothing was delivered, and the failure is temporary, such as a dropped
    /// connection before the request was sent or a server error. Retry with backoff.
    #[error("temporary delivery failure: {reason}")]
    Transient { reason: String },
    /// The request may have been accepted, for example after a timeout or a
    /// connection that dropped after sending. Retry with backoff. The message may
    /// then arrive twice; that is the accepted cost of not losing notifications.
    #[error("the delivery outcome is unknown: {reason}")]
    Ambiguous { reason: String },
    /// The provider permanently refused this message, for example because it is
    /// too long or malformed. Retrying the same content cannot succeed; the
    /// notification is recorded as failed.
    #[error("the provider permanently rejected the message: {reason}")]
    Rejected { reason: String },
    /// The provider or the configuration needs attention, such as an invalid
    /// token, a blocked bot or an unknown chat. Delivery pauses for every
    /// notification, and they stay queued until the owner fixes it.
    #[error("delivery is paused: {reason}")]
    Paused { reason: String },
}

/// Sends messages to conversations of one provider instance.
///
/// One notification can become several provider messages, for example when a
/// long reply is split. Each `send` covers exactly one provider message, and the
/// caller tracks delivery and the message mapping of each one separately:
/// success for one part says nothing about the others.
///
/// The method returns `impl Future`, so the trait is not dyn-compatible and a
/// `dyn MessagingProvider` cannot be built. Adapters are chosen at compile time,
/// through a type parameter. A provider chosen at run time would need a boxed
/// future wrapper, which should be added then, not now.
pub trait MessagingProvider: Send + Sync {
    /// Identifies the instance: a different endpoint or bot is a different one.
    fn instance(&self) -> &ProviderInstanceId;

    /// Sends one message. Success means the provider accepted exactly one
    /// message, and its id is returned for the routing record.
    fn send(
        &self,
        conversation: &ConversationId,
        content: &Markdown,
    ) -> impl Future<Output = Result<Delivered, DeliveryError>> + Send;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accepts messages of up to ten bytes, like a provider with a small limit.
    struct Fake {
        instance: ProviderInstanceId,
    }

    impl MessagingProvider for Fake {
        fn instance(&self) -> &ProviderInstanceId {
            &self.instance
        }

        async fn send(
            &self,
            _conversation: &ConversationId,
            content: &Markdown,
        ) -> Result<Delivered, DeliveryError> {
            if content.as_str().len() <= 10 {
                Ok(Delivered {
                    message_id: MessageId::new("1").unwrap(),
                })
            } else {
                Err(DeliveryError::Formatting {
                    reason: "too long".to_owned(),
                })
            }
        }
    }

    #[tokio::test]
    async fn a_generic_caller_sends_through_a_provider_on_another_task() {
        async fn deliver<P: MessagingProvider>(
            provider: &P,
            text: &str,
        ) -> Result<Delivered, DeliveryError> {
            let conversation = ConversationId::new("42").unwrap();
            provider
                .send(&conversation, &Markdown::new(text).unwrap())
                .await
        }
        let fake = Fake {
            instance: ProviderInstanceId::new("fake:1").unwrap(),
        };
        assert_eq!(fake.instance().as_str(), "fake:1");

        // Spawning requires the returned future to be Send.
        let (short, long) = tokio::spawn(async move {
            (
                deliver(&fake, "short").await,
                deliver(&fake, "a much longer text").await,
            )
        })
        .await
        .unwrap();

        assert!(short.is_ok());
        assert!(matches!(long, Err(DeliveryError::Formatting { .. })));
    }

    #[test]
    fn markdown_must_say_something() {
        assert!(Markdown::new("").is_err());
        assert!(Markdown::new(" \n\t").is_err());
        assert_eq!(Markdown::new("**hi**").unwrap().as_str(), "**hi**");
    }

    #[test]
    fn markdown_is_kept_exactly_as_given() {
        let text = "  leading and trailing space\n";
        assert_eq!(Markdown::new(text).unwrap().as_str(), text);
    }
}
