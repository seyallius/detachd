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

/// Why a send did not succeed. The variants are the outcome classes the
/// delivery queue acts on; a provider maps its own errors onto them.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    /// The provider rejected the markup, and nothing was delivered. Only this
    /// class may lead to sending the content in a simpler format.
    #[error("the provider rejected the formatting: {reason}")]
    Formatting { reason: String },
    /// The provider refused the message for another reason, and nothing was
    /// delivered. Retrying the same request will not help.
    #[error("the provider refused the message: {reason}")]
    Refused { reason: String },
    /// The provider asked for a pause before the request can be repeated.
    #[error("the provider is rate limiting the bot")]
    RateLimited { retry_after: Option<Duration> },
    /// The request may or may not have been delivered, for example after a
    /// timeout. It must never be sent again without someone deciding to.
    #[error("the delivery outcome is unknown: {reason}")]
    Uncertain { reason: String },
}

/// Sends messages to conversations of one provider instance.
///
/// Compile-time adapters only: each provider is a concrete type, so the trait is
/// not used as a trait object.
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
