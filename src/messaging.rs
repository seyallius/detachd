//! The provider-neutral outbound messaging contract.
//!
//! Every provider implements [`MessagingProvider`]. Formatting, size limits and
//! wire details stay inside the provider's adapter; the application only deals
//! in [`Markdown`] content and the outcome classes below.

use std::{future::Future, ops::Range, time::Duration};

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

/// Where notifications go: one provider instance and one of its conversations.
/// Bound when a notification is queued, and never rebound afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    pub instance: ProviderInstanceId,
    pub conversation: ConversationId,
}

/// A position in one notification's delivery. Each provider decides what it
/// holds and checks it again when it is read back; the queue only stores the
/// text and never interprets it. A position that does not match its content or
/// settings is refused, not guessed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor(String);

impl Cursor {
    /// Restores a position saved by [`Cursor::as_stored`]. Its validity is for
    /// the provider to decide when it is used.
    pub fn from_stored(text: String) -> Self {
        Self(text)
    }

    pub fn as_stored(&self) -> &str {
        &self.0
    }
}

/// One provider message the provider accepted, and the units of the plan it
/// covers. Its id belongs in the routing record, next to the units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub units: Range<usize>,
    pub message_id: MessageId,
}

/// The result of one attempt to send the next unit. `cursor` is the position
/// after the attempt. It moves only when a unit was accepted, except that a
/// provider may also record a format it has given up on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub cursor: Cursor,
    pub outcome: Result<Sent, DeliveryError>,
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
    /// The saved delivery position does not match this message or its settings,
    /// so it cannot be resumed. Nothing was sent for it. The queue restarts the
    /// message only when no part was acknowledged; otherwise it fails it, so that
    /// accepted content is never repeated. An earlier ambiguous attempt may already
    /// have delivered content, and a restart can repeat it.
    #[error("the saved delivery position cannot be used: {reason}")]
    Stale { reason: String },
    /// The provider or the configuration needs attention, such as an invalid
    /// token, a blocked bot or an unknown chat. Delivery pauses for every
    /// notification, and they stay queued until the owner fixes it.
    #[error("delivery is paused: {reason}")]
    Paused { reason: String },
}

/// The text of a received message. Anything that is not text, such as a photo or
/// a sticker, is `Other`, and its content is never kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Other,
}

/// A message from the configured owner, in the verified private conversation. A
/// provider builds one only after checking the sender and the conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inbound {
    pub conversation: ConversationId,
    pub message: MessageId,
    /// The message this one replies to. Only this exact scoped id routes a reply.
    pub reply_to: Option<MessageId>,
    pub content: Content,
}

/// What an update means, after the provider's authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Received {
    /// From the configured owner, in their verified conversation.
    Message(Inbound),
    /// Not a new message from anyone, or a malformed one. `reason` is a fixed text,
    /// and nothing else of the update is kept.
    Ignored(&'static str),
    /// Not from the configured owner or conversation. Nothing is kept or answered.
    Unauthorized,
}

/// One update as the provider delivered it. Its id is only an audit key: it is
/// not assumed to be unique, unused or increasing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub id: i64,
    pub received: Received,
}

/// The most updates requested in one call. Telegram accepts up to 100.
pub const MAX_UPDATE_BATCH: u8 = 100;

/// Long polling for incoming updates. Each call returns updates with an id of at
/// least `offset`. A returned update stays unconfirmed until a later call uses an
/// offset above its id, so the caller confirms only what it has durably recorded.
///
/// The methods return `impl Future`, like [`MessagingProvider`].
pub trait Updates: Send + Sync {
    /// Waits up to `wait` for the first update, and returns at most `limit` of
    /// them. A zero `wait` returns at once, which is how confirmations are sent.
    fn fetch(
        &self,
        offset: i64,
        wait: Duration,
        limit: u8,
    ) -> impl Future<Output = Result<Vec<Update>, DeliveryError>> + Send;
}

/// Sends notifications to conversations of one provider instance.
///
/// A notification becomes a [`MessagingProvider::Plan`] of one or more units.
/// Each provider message covers a run of those units. The caller records each
/// accepted message with the units it covers, and says nothing about the rest. A
/// unit that was accepted is never sent again, even if a later message fails.
///
/// The provider owns the format decisions. A plan and its units are fixed by the
/// content, so a position from an earlier attempt points at the same units.
///
/// The methods return `impl Future`, so the trait is not dyn-compatible.
/// Adapters are chosen at compile time, through a type parameter.
pub trait MessagingProvider: Send + Sync {
    /// The units of one notification, decided before the first send.
    type Plan: Send + Sync;

    /// Identifies the instance: a different endpoint or bot is a different one.
    fn instance(&self) -> &ProviderInstanceId;

    /// Splits `content` into units. A provider refuses content only when it cannot
    /// represent it at all, with the reason; nothing is sent. Size alone is never
    /// a reason: a long message is simply more units.
    fn plan(&self, content: &Markdown) -> Result<Self::Plan, DeliveryError>;

    /// The position before the first unit.
    fn start(&self, plan: &Self::Plan) -> Cursor;

    /// Whether every unit of `plan` has been accepted. A position that does not
    /// match `plan` is not complete.
    fn is_complete(&self, plan: &Self::Plan, cursor: &Cursor) -> bool;

    /// Attempts the first unit after `cursor`. Must not send anything when the
    /// position does not match the plan.
    fn send_next(
        &self,
        conversation: &ConversationId,
        plan: &Self::Plan,
        cursor: &Cursor,
    ) -> impl Future<Output = Step> + Send;
}

/// Sends the units of `plan` after `cursor` until the plan is complete or a
/// step fails. `record` sees every step, failed ones included, before the next
/// attempt, so a caller can persist each accepted unit at once.
///
/// Returns the last position and whether the plan completed. A step that
/// reports success without moving the position stops the loop with `Paused`:
/// repeating it would send the same unit again.
pub async fn deliver<P: MessagingProvider>(
    provider: &P,
    conversation: &ConversationId,
    plan: &P::Plan,
    mut cursor: Cursor,
    mut record: impl FnMut(&Step),
) -> (Cursor, Result<(), DeliveryError>) {
    loop {
        if provider.is_complete(plan, &cursor) {
            return (cursor, Ok(()));
        }
        let step = provider.send_next(conversation, plan, &cursor).await;
        record(&step);
        let advanced = step.cursor != cursor;
        cursor = step.cursor;
        match step.outcome {
            Err(error) => return (cursor, Err(error)),
            Ok(_) if !advanced => {
                return (
                    cursor,
                    Err(DeliveryError::Paused {
                        reason: "a delivery step succeeded without moving; it was stopped"
                            .to_owned(),
                    }),
                );
            }
            Ok(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Splits text into units of up to `UNIT` bytes, like a provider with a
    /// small limit. A unit whose index is `fail_at` is refused, to test stops.
    const UNIT: usize = 10;

    struct Fake {
        instance: ProviderInstanceId,
        fail_at: Option<usize>,
        stall: bool,
    }

    impl Fake {
        fn new(fail_at: Option<usize>, stall: bool) -> Self {
            Self {
                instance: ProviderInstanceId::new("fake:1").unwrap(),
                fail_at,
                stall,
            }
        }
    }

    impl MessagingProvider for Fake {
        /// The number of units.
        type Plan = usize;

        fn instance(&self) -> &ProviderInstanceId {
            &self.instance
        }

        fn plan(&self, content: &Markdown) -> Result<usize, DeliveryError> {
            Ok(content.as_str().len().div_ceil(UNIT))
        }

        fn start(&self, _plan: &usize) -> Cursor {
            Cursor::from_stored("0".to_owned())
        }

        fn is_complete(&self, plan: &usize, cursor: &Cursor) -> bool {
            cursor.as_stored().parse::<usize>().ok() == Some(*plan)
        }

        async fn send_next(
            &self,
            _conversation: &ConversationId,
            _plan: &usize,
            cursor: &Cursor,
        ) -> Step {
            let next: usize = cursor.as_stored().parse().unwrap_or(usize::MAX);
            if self.stall {
                return Step {
                    cursor: cursor.clone(),
                    outcome: Ok(Sent {
                        units: next..next,
                        message_id: MessageId::new("1").unwrap(),
                    }),
                };
            }
            if self.fail_at == Some(next) {
                return Step {
                    cursor: cursor.clone(),
                    outcome: Err(DeliveryError::Formatting {
                        reason: "too long".to_owned(),
                    }),
                };
            }
            Step {
                cursor: Cursor::from_stored((next + 1).to_string()),
                outcome: Ok(Sent {
                    units: next..next + 1,
                    message_id: MessageId::new((next + 1).to_string()).unwrap(),
                }),
            }
        }
    }

    fn conversation() -> ConversationId {
        ConversationId::new("42").unwrap()
    }

    #[tokio::test]
    async fn a_generic_caller_delivers_every_unit_on_another_task() {
        let fake = Fake::new(None, false);
        let plan = fake
            .plan(&Markdown::new("twenty five bytes of text").unwrap())
            .unwrap();
        let start = fake.start(&plan);

        // Spawning requires the delivery future to be Send.
        let (last, done, recorded) = tokio::spawn(async move {
            let mut recorded = Vec::new();
            let (last, done) = deliver(&fake, &conversation(), &plan, start, |step| {
                recorded.push(step.clone());
            })
            .await;
            (last, done, recorded)
        })
        .await
        .unwrap();

        assert!(done.is_ok());
        assert_eq!(recorded.len(), 3);
        assert_eq!(last.as_stored(), "3");
    }

    #[tokio::test]
    async fn a_failed_unit_stops_the_delivery_and_keeps_the_accepted_ones() {
        let fake = Fake::new(Some(1), false);
        let plan = fake
            .plan(&Markdown::new("twenty five bytes of text").unwrap())
            .unwrap();
        let mut recorded = Vec::new();
        let (last, done) = deliver(&fake, &conversation(), &plan, fake.start(&plan), |step| {
            recorded.push(step.clone());
        })
        .await;

        assert!(matches!(done, Err(DeliveryError::Formatting { .. })));
        assert_eq!(last.as_stored(), "1");
        assert_eq!(recorded.len(), 2);
        assert!(recorded[0].outcome.is_ok());
        assert!(recorded[1].outcome.is_err());
    }

    #[tokio::test]
    async fn a_step_that_claims_success_without_moving_is_stopped_not_repeated() {
        let fake = Fake::new(None, true);
        let plan = fake.plan(&Markdown::new("text").unwrap()).unwrap();
        let mut recorded = 0;
        let (_, done) = deliver(&fake, &conversation(), &plan, fake.start(&plan), |_| {
            recorded += 1;
        })
        .await;

        assert!(matches!(done, Err(DeliveryError::Paused { .. })));
        assert_eq!(recorded, 1);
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
