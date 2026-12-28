//! Sends the next message of a notification as one Telegram message, in the
//! richest format the settings allow.
//!
//! A position is a small JSON record stored as the cursor. It names the next
//! undelivered canonical unit and the format rung to try, and it is checked
//! against the plan and the settings before anything is sent. Format fallback is
//! sticky: once a message is refused in one format, the messages after it start
//! in the plainer one, including after a restart.

use serde::{Deserialize, Serialize};

use super::{
    TelegramProvider,
    render::{Form, Payload, Plan},
    settings::Format,
};
use crate::{
    domain::{ConversationId, MessageId},
    messaging::{Cursor, DeliveryError, Sent, Step},
};

/// The record version. A different version is not resumed.
const VERSION: u8 = 2;

/// Shown when a stored position cannot be used. It never includes the stored text.
const REFUSED: &str = "the saved delivery position does not match this message and its settings; \
                       it was not used";

/// One rendering of a message, from richest to plainest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Rung {
    Rich,
    Html,
    Plain,
}

impl Rung {
    /// The format a setting starts in. `auto` starts at the richest.
    fn first(format: Format) -> Self {
        match format {
            Format::Auto | Format::Rich => Self::Rich,
            Format::Html => Self::Html,
            Format::Plain => Self::Plain,
        }
    }

    fn lower(self) -> Option<Self> {
        match self {
            Self::Rich => Some(Self::Html),
            Self::Html => Some(Self::Plain),
            Self::Plain => None,
        }
    }

    fn form(self) -> Form {
        match self {
            Self::Rich => Form::Rich,
            Self::Html => Form::Html,
            Self::Plain => Form::Plain,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Rich => "rich",
            Self::Html => "html",
            Self::Plain => "plain",
        }
    }
}

/// The stored position. Unknown fields are refused, so an older or newer
/// record is never read as if it were this one.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    fingerprint: u64,
    units: usize,
    next: usize,
    mode: Format,
    rung: Rung,
}

/// Reads a position, returning it only when it matches this plan and setting.
/// Anything else is `None`, and nothing is sent on its behalf.
fn read(cursor: &Cursor, plan: &Plan, format: Format) -> Option<Stored> {
    let stored: Stored = serde_json::from_str(cursor.as_stored()).ok()?;
    let rung_allowed = match format {
        // Auto may be on any rung, because a fallback is recorded there.
        Format::Auto => true,
        explicit => stored.rung == Rung::first(explicit),
    };
    let matches = stored.version == VERSION
        && stored.fingerprint == plan.fingerprint()
        && stored.units == plan.unit_count()
        && stored.next <= stored.units
        && stored.mode == format
        && rung_allowed;
    matches.then_some(stored)
}

fn write(stored: &Stored) -> Cursor {
    // A record of numbers and fixed names always serialises.
    Cursor::from_stored(serde_json::to_string(stored).expect("the record always serialises"))
}

pub(super) fn start(format: Format, plan: &Plan) -> Cursor {
    write(&Stored {
        version: VERSION,
        fingerprint: plan.fingerprint(),
        units: plan.unit_count(),
        next: 0,
        mode: format,
        rung: Rung::first(format),
    })
}

pub(super) fn is_complete(format: Format, plan: &Plan, cursor: &Cursor) -> bool {
    read(cursor, plan, format).is_some_and(|stored| stored.next == stored.units)
}

impl TelegramProvider {
    /// Sends the next message at the stored position. Only a formatting refusal
    /// changes the format, and only in `auto` mode, and only to a plainer one. The
    /// message is then packed again from the same unit, so nothing accepted is
    /// sent again. Every other failure leaves the position where it was, plus any
    /// fallback already taken.
    pub(super) async fn send_part(
        &self,
        conversation: &ConversationId,
        plan: &Plan,
        cursor: &Cursor,
    ) -> Step {
        // A position that does not match this message or its settings. Not
        // a pause: the same stored position would be refused again.
        let refuse = |reason: &str| Step {
            cursor: cursor.clone(),
            outcome: Err(DeliveryError::Stale {
                reason: reason.to_owned(),
            }),
        };
        if conversation != &self.conversation {
            return Step {
                cursor: cursor.clone(),
                outcome: Err(DeliveryError::Rejected {
                    reason: "the conversation is not the verified private chat".to_owned(),
                }),
            };
        }
        let Some(mut stored) = read(cursor, plan, self.format) else {
            return refuse(REFUSED);
        };
        if stored.next == stored.units {
            return refuse("there is no unit left to send; the delivery is already complete");
        }

        loop {
            let attempt = match plan.chunk(stored.next, stored.rung.form()) {
                Some(chunk) => self
                    .post(&chunk.payload)
                    .await
                    .map(|message_id| (chunk.units, message_id)),
                // Not even one unit fits this rung, so the rung is refused as a formatting failure.
                None => Err(DeliveryError::Formatting {
                    reason: "a unit of this message does not fit the format".to_owned(),
                }),
            };
            match attempt {
                Ok((units, message_id)) => {
                    stored.next = units.end;
                    return Step {
                        cursor: write(&stored),
                        outcome: Ok(Sent { units, message_id }),
                    };
                }
                Err(DeliveryError::Formatting { .. }) => match (self.format, stored.rung.lower()) {
                    (Format::Auto, Some(lower)) => stored.rung = lower,
                    (format, _) => {
                        // Refused, not retried. The position keeps any fallback already
                        // taken, so a later resume starts in that format.
                        let reason = match format {
                            Format::Auto => {
                                "Telegram refused the next part of this message in every \
                                 format it can be sent in"
                                    .to_owned()
                            }
                            _ => format!(
                                "Telegram refused the next part of this message in the {} \
                                 format; the format setting does not fall back to another",
                                stored.rung.name()
                            ),
                        };
                        return Step {
                            cursor: write(&stored),
                            outcome: Err(DeliveryError::Rejected { reason }),
                        };
                    }
                },
                Err(other) => {
                    return Step {
                        cursor: write(&stored),
                        outcome: Err(other),
                    };
                }
            }
        }
    }

    async fn post(&self, payload: &Payload) -> Result<MessageId, DeliveryError> {
        let chat = self.chat.get();
        let sent = match payload {
            Payload::Rich(value) => self.api.send_rich(chat, value).await?,
            Payload::Html(body) => self.api.send_html(chat, body).await?,
            Payload::Plain(body) => self.api.send_text(chat, body).await?,
        };
        MessageId::new(sent.message_id.to_string()).map_err(|_| DeliveryError::Ambiguous {
            reason: "the reply had no usable message id".to_owned(),
        })
    }
}
