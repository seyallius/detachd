//! Sends one part of a notification as one Telegram message, in the richest
//! format the settings allow.
//!
//! A position is a small JSON record stored as the cursor. It names the next
//! part and the format rung to try, and it is checked against the plan and the
//! settings before anything is sent. Format fallback is sticky: once a part is
//! refused in one format, the parts after it start in the plainer one.

use serde::{Deserialize, Serialize};

use super::{
    TelegramProvider,
    render::{Forms, Plan},
    settings::Format,
};
use crate::{
    domain::{ConversationId, MessageId},
    messaging::{Cursor, DeliveryError, Sent, Step},
};

/// The record version. A different version is not resumed.
const VERSION: u8 = 1;

/// Shown when a stored position cannot be used. It never includes the stored text.
const REFUSED: &str = "the saved delivery position does not match this message and its settings; \
                       it was not used";

/// One rendering of a part, from richest to plainest.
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
    parts: usize,
    next: usize,
    mode: Format,
    rung: Rung,
}

/// Reads a position, returning it only when it matches this plan and setting.
/// Anything else is `None`, and nothing is sent on its behalf.
fn read(cursor: &Cursor, plan: &Plan, format: Format) -> Option<Stored> {
    let stored: Stored = serde_json::from_str(cursor.as_stored()).ok()?;
    let rung_allowed = match format {
        // Auto may be anywhere in the ladder, because a fallback is recorded there.
        Format::Auto => true,
        explicit => stored.rung == Rung::first(explicit),
    };
    let matches = stored.version == VERSION
        && stored.fingerprint == plan.fingerprint()
        && stored.parts == plan.part_count()
        && stored.next <= stored.parts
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
        parts: plan.part_count(),
        next: 0,
        mode: format,
        rung: Rung::first(format),
    })
}

pub(super) fn is_complete(format: Format, plan: &Plan, cursor: &Cursor) -> bool {
    read(cursor, plan, format).is_some_and(|stored| stored.next == stored.parts)
}

impl TelegramProvider {
    /// Sends the part at the stored position. Only a formatting refusal changes
    /// the format, and only in `auto` mode, and only to a plainer one. Every
    /// other failure leaves the position where it was, plus any fallback already
    /// taken, so a retry does not start the format over.
    pub(super) async fn send_part(
        &self,
        conversation: &ConversationId,
        plan: &Plan,
        cursor: &Cursor,
    ) -> Step {
        let refuse = |reason: &str| Step {
            cursor: cursor.clone(),
            outcome: Err(DeliveryError::Paused {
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
        let Some(part_forms) = plan.forms_at(stored.next) else {
            return refuse("there is no part left to send; the delivery is already complete");
        };
        let index = stored.next;

        loop {
            match self.post(stored.rung, &part_forms).await {
                Ok(message_id) => {
                    stored.next += 1;
                    return Step {
                        cursor: write(&stored),
                        outcome: Ok(Sent {
                            units: index..index + 1,
                            message_id,
                        }),
                    };
                }
                Err(DeliveryError::Formatting { .. }) => match (self.format, stored.rung.lower()) {
                    (Format::Auto, Some(lower)) => stored.rung = lower,
                    (format, _) => {
                        // The part is refused, not retried. The position keeps any
                        // fallback already taken, so a later resume starts there.
                        let reason = match format {
                            Format::Auto => {
                                "Telegram refused this part in every format it can be sent in"
                                    .to_owned()
                            }
                            _ => format!(
                                "Telegram refused this part in the {} format; the format \
                                 setting does not fall back to another",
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

    async fn post(&self, rung: Rung, part: &Forms) -> Result<MessageId, DeliveryError> {
        let chat = self.chat.get();
        let sent = match rung {
            Rung::Rich => self.api.send_rich(chat, &part.rich).await?,
            Rung::Html => self.api.send_html(chat, &part.html).await?,
            Rung::Plain => self.api.send_text(chat, &part.plain).await?,
        };
        MessageId::new(sent.message_id.to_string()).map_err(|_| DeliveryError::Ambiguous {
            reason: "the reply had no usable message id".to_owned(),
        })
    }
}
