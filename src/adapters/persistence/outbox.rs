//! The durable outbound queue: notifications waiting to be delivered, and the
//! record of what was delivered.
//!
//! Every function here is one short transaction on the database thread and never
//! touches the network. The sender claims a notification, sends outside the
//! database, then settles the outcome of that attempt. A settlement is applied
//! once: a retried settlement for the same attempt is recognised and ignored.

use std::{ops::Range, time::Duration};

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::Database;
use crate::{
    domain::{ConversationId, MessageId, NotificationId, ProjectId, ProviderInstanceId, SessionId},
    messaging::Markdown,
};

/// Queue admission limits. These are queue policy, not provider limits, and each
/// is checked inside the enqueue transaction. Content is never truncated to fit.
/// Largest notification the outbox accepts, in bytes.
pub(crate) const MAX_NOTIFICATION_BYTES: i64 = 2 * 1024 * 1024;
const MAX_PENDING_NOTIFICATIONS: i64 = 500;
const MAX_PENDING_BYTES: i64 = 16 * 1024 * 1024;
/// Bounds the content kept for failed notifications, for diagnosis.
const MAX_FAILED_BYTES: i64 = 16 * 1024 * 1024;

/// Recorded when a notification was in flight at a restart.
const INTERRUPTED: &str =
    "interrupted while sending; it may already have been delivered, so it is sent again";
/// Recorded when an accepted message's id already belongs to another session.
const MAPPING_CLASH: &str = "the provider reported a message id already recorded for another \
                             session; delivery stopped so that record is not overwritten";

/// Failure to read or change the outbox.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OutboxError {
    #[error("the notification queue holds an invalid record: {what}")]
    Corrupt { what: &'static str },
    #[error("a delivery outcome was for an attempt that is no longer current")]
    Superseded,
    #[error("database error")]
    Sqlite(#[from] rusqlite::Error),
}

/// Why a notification was not queued. Nothing else was changed, so the session
/// and execution it belongs to are unaffected.
#[derive(Debug, thiserror::Error)]
pub(crate) enum EnqueueError {
    #[error("this notification is {bytes} bytes; the limit is {limit} bytes")]
    TooLarge { bytes: i64, limit: i64 },
    #[error(
        "{limit} notifications are already waiting to be delivered; this one was refused and \
         nothing was changed"
    )]
    QueueFull { limit: i64 },
    #[error(
        "the notifications waiting to be delivered already hold {limit} bytes; this one was \
         refused and nothing was changed"
    )]
    PendingBytesFull { limit: i64 },
    #[error("the session's project is disabled, so its notification was not queued")]
    ProjectDisabled,
    /// Muted globally or for the project. Expected, not a failure.
    #[error("notifications are muted, globally or for this project; nothing was queued")]
    Muted,
    #[error("database error")]
    Sqlite(#[from] rusqlite::Error),
}

/// A notification to queue for one destination.
pub(crate) struct NewNotification<'a> {
    pub session: &'a SessionId,
    pub instance: &'a ProviderInstanceId,
    pub conversation: &'a ConversationId,
    pub content: &'a Markdown,
}

/// A notification the sender may attempt now.
#[derive(Debug)]
pub(crate) struct Work {
    pub id: NotificationId,
    /// The claim number. Pass it back when settling this attempt.
    pub attempt: i64,
    pub markdown: Markdown,
    /// The provider's position, or `None` before the first attempt.
    pub cursor: Option<String>,
}

/// What the queue has for the sender.
#[derive(Debug)]
pub(crate) enum Claim {
    /// Nothing is queued for this destination.
    Idle,
    /// The head is not due for this long.
    Wait(Duration),
    /// The head is claimed and must be attempted, then settled.
    Due(Work),
}

/// One message the provider accepted, and the units it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Part {
    pub units: Range<usize>,
    pub message_id: MessageId,
}

/// What the sender decided for one attempt. Times are Unix milliseconds.
/// `cursor: None` leaves the stored position unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Settlement {
    /// The attempt was accepted. `part` is `None` when the position was already
    /// complete and nothing was sent.
    Accepted {
        part: Option<Part>,
        cursor: Option<String>,
        complete: bool,
        next_ms: i64,
    },
    /// Not finished. Try again at `until_ms`. `ambiguous` means the request may
    /// have been accepted, so the message may arrive twice.
    Retry {
        cursor: Option<String>,
        until_ms: i64,
        ambiguous: bool,
        reason: String,
    },
    /// The stored position does not match the message. If nothing was delivered
    /// yet, restart from `reset` at `until_ms`; otherwise fail, because restarting
    /// would repeat accepted content.
    Stale {
        cursor: Option<String>,
        reset: String,
        until_ms: i64,
        reason: String,
    },
    /// The provider reported success without moving the position. The accepted
    /// part is recorded when its units are new, and the notification is failed,
    /// because the same units would otherwise be sent again.
    Halted {
        part: Option<Part>,
        cursor: Option<String>,
        reason: String,
    },
    /// Permanently refused. The remaining parts are not sent.
    Failed {
        cursor: Option<String>,
        reason: String,
    },
}

/// The effect of a settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settled {
    Recorded,
    /// This attempt was already settled, so nothing was applied again.
    Duplicate,
    /// An accepted message's id belongs to another session. Nothing was recorded
    /// for it, and the notification is failed.
    Conflict,
}

/// How many notifications wait for each destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stats {
    /// Waiting or in flight for the given destination.
    pub active: i64,
    /// Waiting or in flight for any other destination. Held, not sent.
    pub held: i64,
    pub failed: i64,
}

/// The oldest queued row: sequence, id, attempt, cursor, content and next time.
type Head = (i64, String, i64, Option<String>, Option<String>, i64);

/// The fields of a row that a settlement needs.
struct Current {
    sequence: i64,
    session: String,
    instance: String,
    conversation: String,
    state: String,
    attempt: i64,
    committed: i64,
}

fn index(value: usize) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl Database {
    /// Queues `new` in its own transaction. Use [`enqueue_in`] to queue it in the
    /// caller's transaction, so that it commits together with the outcome it
    /// belongs to.
    #[cfg(test)]
    pub(crate) fn enqueue(
        &mut self,
        new: &NewNotification<'_>,
        now_ms: i64,
    ) -> Result<NotificationId, EnqueueError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = enqueue_in(&tx, new, now_ms)?;
        tx.commit()?;
        Ok(id)
    }

    /// Claims the oldest queued notification for one destination, if it is due.
    ///
    /// Strict first-in, first-out: a head that is not due blocks the rest of its
    /// destination. Rows for other destinations are never considered.
    pub(crate) fn claim_next(
        &mut self,
        instance: &ProviderInstanceId,
        conversation: &ConversationId,
        now_ms: i64,
    ) -> Result<Claim, OutboxError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let head: Option<Head> = tx
            .query_row(
                "SELECT sequence, id, attempt, cursor, content, next_attempt_ms FROM outbox \
                 WHERE provider_instance = ?1 AND conversation_id = ?2 AND state = 'queued' \
                 ORDER BY sequence LIMIT 1",
                params![instance.as_str(), conversation.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((sequence, id, attempt, cursor, content, next_ms)) = head else {
            return Ok(Claim::Idle);
        };
        if next_ms > now_ms {
            return Ok(Claim::Wait(Duration::from_millis(next_ms.abs_diff(now_ms))));
        }
        let content = content.ok_or(OutboxError::Corrupt {
            what: "a queued notification has no content",
        })?;
        let markdown = Markdown::new(content).map_err(|_| OutboxError::Corrupt {
            what: "a queued notification is empty",
        })?;
        let id: NotificationId = id.parse().map_err(|_| OutboxError::Corrupt {
            what: "a notification id is malformed",
        })?;
        let attempt = attempt + 1;
        tx.execute(
            "UPDATE outbox SET state = 'sending', attempt = ?1 WHERE sequence = ?2",
            params![attempt, sequence],
        )?;
        tx.commit()?;
        Ok(Claim::Due(Work {
            id,
            attempt,
            markdown,
            cursor,
        }))
    }

    /// Applies the outcome of one attempt, with its position and any delivered
    /// part, in one transaction. The attempt number makes this idempotent: once
    /// applied, a second call for the same attempt does nothing and returns
    /// [`Settled::Duplicate`], so a retried commit cannot count twice.
    pub(crate) fn settle(
        &mut self,
        id: &NotificationId,
        attempt: i64,
        settlement: Settlement,
    ) -> Result<Settled, OutboxError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = tx.query_row(
            "SELECT sequence, session_id, provider_instance, conversation_id, state, attempt, \
             committed FROM outbox WHERE id = ?1",
            [id.to_string()],
            |row| {
                Ok(Current {
                    sequence: row.get(0)?,
                    session: row.get(1)?,
                    instance: row.get(2)?,
                    conversation: row.get(3)?,
                    state: row.get(4)?,
                    attempt: row.get(5)?,
                    committed: row.get(6)?,
                })
            },
        )?;
        if current.committed == attempt {
            return Ok(Settled::Duplicate);
        }
        if current.attempt != attempt {
            return Err(OutboxError::Superseded);
        }
        if current.state != "sending" && current.state != "discarded" {
            return Err(OutboxError::Corrupt {
                what: "a notification was settled without being claimed",
            });
        }

        let settled = match settlement {
            Settlement::Accepted {
                part,
                cursor,
                complete,
                next_ms,
            } => {
                let clash = match &part {
                    Some(part) => !record_part(&tx, &current, part)?,
                    None => false,
                };
                if clash {
                    fail(&tx, &current, attempt, None, MAPPING_CLASH)?;
                    Settled::Conflict
                } else {
                    let state = match (current.state.as_str(), complete) {
                        ("discarded", _) => "discarded",
                        (_, true) => "delivered",
                        _ => "queued",
                    };
                    // Content is kept only while the notification is still queued.
                    tx.execute(
                        "UPDATE outbox SET state = ?1, cursor = COALESCE(?2, cursor), \
                         committed = ?3, next_attempt_ms = ?4, last_error = NULL, \
                         content = CASE WHEN ?1 = 'queued' THEN content ELSE NULL END \
                         WHERE sequence = ?5",
                        params![state, cursor, attempt, next_ms, current.sequence],
                    )?;
                    Settled::Recorded
                }
            }
            Settlement::Retry {
                cursor,
                until_ms,
                ambiguous,
                reason,
            } => {
                retry(
                    &tx,
                    &current,
                    attempt,
                    cursor.as_deref(),
                    until_ms,
                    ambiguous,
                    &reason,
                )?;
                Settled::Recorded
            }
            Settlement::Stale {
                cursor,
                reset,
                until_ms,
                reason,
            } => {
                let delivered: i64 = tx.query_row(
                    "SELECT count(*) FROM delivered_parts WHERE outbox_sequence = ?1",
                    [current.sequence],
                    |row| row.get(0),
                )?;
                if delivered == 0 {
                    retry(
                        &tx,
                        &current,
                        attempt,
                        Some(reset.as_str()),
                        until_ms,
                        false,
                        &reason,
                    )?;
                } else {
                    let reason = format!(
                        "{reason}; {delivered} part(s) were already delivered, so the rest \
                         was not sent"
                    );
                    fail(&tx, &current, attempt, cursor.as_deref(), &reason)?;
                }
                Settled::Recorded
            }
            Settlement::Failed { cursor, reason } => {
                fail(&tx, &current, attempt, cursor.as_deref(), &reason)?;
                Settled::Recorded
            }
            Settlement::Halted {
                part,
                cursor,
                reason,
            } => {
                // Only a part whose units are all new is recorded. Units that were
                // already delivered are never recorded a second time.
                // The provider acknowledged this message, so its mapping is recorded
                // even when its units are not: a reply to it must find its session.
                if let Some(part) = &part
                    && record_mapping(&tx, &current, part)?
                {
                    let overlapping: i64 = tx.query_row(
                        "SELECT count(*) FROM delivered_parts \
                         WHERE outbox_sequence = ?1 AND unit_end > ?2",
                        params![current.sequence, index(part.units.start)],
                        |row| row.get(0),
                    )?;
                    if overlapping == 0 {
                        record_units(&tx, &current, part)?;
                    }
                }
                fail(&tx, &current, attempt, cursor.as_deref(), &reason)?;
                Settled::Recorded
            }
        };
        tx.commit()?;
        Ok(settled)
    }

    /// Returns notifications that were in flight at a restart to the queue, and
    /// records that they may have been delivered. Call only while holding the
    /// instance locks, so that no other daemon is sending.
    pub(crate) fn reclaim_in_flight(&self) -> Result<usize, OutboxError> {
        Ok(self.conn.execute(
            "UPDATE outbox SET state = 'queued', ambiguous_count = ambiguous_count + 1, \
             last_error = ?1 WHERE state = 'sending'",
            [INTERRUPTED],
        )?)
    }

    /// Counts the notifications still waiting: those for `destination`, and those
    /// for any other destination, which are held. With no destination, every
    /// waiting notification is held. The NULL parameters make the match false, and
    /// COALESCE keeps that false rather than unknown.
    pub(crate) fn outbox_stats(
        &self,
        destination: Option<(&ProviderInstanceId, &ConversationId)>,
    ) -> Result<Stats, OutboxError> {
        let (instance, conversation) = match destination {
            Some((instance, conversation)) => {
                (Some(instance.as_str()), Some(conversation.as_str()))
            }
            None => (None, None),
        };
        Ok(self.conn.query_row(
            "SELECT \
             COALESCE(SUM(CASE WHEN state IN ('queued', 'sending') \
                 AND COALESCE(provider_instance = ?1 AND conversation_id = ?2, 0) \
                 THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN state IN ('queued', 'sending') \
                 AND NOT COALESCE(provider_instance = ?1 AND conversation_id = ?2, 0) \
                 THEN 1 ELSE 0 END), 0), \
             COALESCE(SUM(CASE WHEN state = 'failed' THEN 1 ELSE 0 END), 0) \
             FROM outbox",
            params![instance, conversation],
            |row| {
                Ok(Stats {
                    active: row.get(0)?,
                    held: row.get(1)?,
                    failed: row.get(2)?,
                })
            },
        )?)
    }
}

/// Queues `new` inside the caller's transaction. Admission is checked before the
/// insert. A refusal inserts nothing, and the caller decides what to commit.
pub(crate) fn enqueue_in(
    tx: &Transaction<'_>,
    new: &NewNotification<'_>,
    now_ms: i64,
) -> Result<NotificationId, EnqueueError> {
    let bytes = i64::try_from(new.content.as_str().len()).unwrap_or(i64::MAX);
    if bytes > MAX_NOTIFICATION_BYTES {
        return Err(EnqueueError::TooLarge {
            bytes,
            limit: MAX_NOTIFICATION_BYTES,
        });
    }
    // The project is the session's project as read here. The caller records the
    // session in this same transaction, so this is the project that authorized it,
    // and it is stored on the row so that later muting can find it.
    let scope: Option<(String, bool, bool, bool)> = tx
        .query_row(
            "SELECT s.project_id, p.enabled, p.notifications, n.enabled \
             FROM sessions AS s \
             JOIN projects AS p ON p.id = s.project_id \
             JOIN notification_settings AS n ON n.id = 1 \
             WHERE s.id = ?1",
            [new.session.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((project, enabled, project_on, global_on)) = scope else {
        return Err(EnqueueError::ProjectDisabled);
    };
    if !enabled {
        return Err(EnqueueError::ProjectDisabled);
    }
    if !(project_on && global_on) {
        return Err(EnqueueError::Muted);
    }
    admit_queue(tx, bytes)?;
    insert_row(tx, new, &project, bytes, now_ms, "unsolicited")
}

/// Queues a solicited response: the reply to a prompt the owner sent. It is exempt
/// from the global and project mute flags and from the project's enabled state,
/// because the execution that produced it was authorized when the prompt was
/// accepted. The size and queue limits still apply. The project is the session's
/// project as it is now, which only matters for discards, and solicited rows are
/// never discarded by muting or disabling.
pub(crate) fn enqueue_solicited_in(
    tx: &Transaction<'_>,
    new: &NewNotification<'_>,
    now_ms: i64,
) -> Result<NotificationId, EnqueueError> {
    let bytes = i64::try_from(new.content.as_str().len()).unwrap_or(i64::MAX);
    if bytes > MAX_NOTIFICATION_BYTES {
        return Err(EnqueueError::TooLarge {
            bytes,
            limit: MAX_NOTIFICATION_BYTES,
        });
    }
    let project: String = tx.query_row(
        "SELECT project_id FROM sessions WHERE id = ?1",
        [new.session.to_string()],
        |row| row.get(0),
    )?;
    admit_queue(tx, bytes)?;
    insert_row(tx, new, &project, bytes, now_ms, "solicited")
}

/// Refuses a row when the queue is full. Every destination counts, so that held
/// rows cannot crowd out a new one.
fn admit_queue(tx: &Transaction<'_>, bytes: i64) -> Result<(), EnqueueError> {
    let (pending, pending_bytes): (i64, i64) = tx.query_row(
        "SELECT count(*), COALESCE(SUM(bytes), 0) FROM outbox \
         WHERE state IN ('queued', 'sending')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if pending >= MAX_PENDING_NOTIFICATIONS {
        return Err(EnqueueError::QueueFull {
            limit: MAX_PENDING_NOTIFICATIONS,
        });
    }
    if pending_bytes.saturating_add(bytes) > MAX_PENDING_BYTES {
        return Err(EnqueueError::PendingBytesFull {
            limit: MAX_PENDING_BYTES,
        });
    }
    Ok(())
}

fn insert_row(
    tx: &Transaction<'_>,
    new: &NewNotification<'_>,
    project: &str,
    bytes: i64,
    now_ms: i64,
    kind: &str,
) -> Result<NotificationId, EnqueueError> {
    let id = NotificationId::random();
    tx.execute(
        "INSERT INTO outbox \
         (id, session_id, project_id, provider_instance, conversation_id, bytes, content, \
          created_ms, kind) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id.to_string(),
            new.session.to_string(),
            project,
            new.instance.as_str(),
            new.conversation.as_str(),
            bytes,
            new.content.as_str(),
            now_ms,
            kind
        ],
    )?;
    Ok(id)
}

/// The shared part of every discard: unsolicited notifications that are waiting or
/// in flight become discarded, and their content is cleared. A notification in
/// flight still has its outcome recorded when it arrives. Delivered parts and
/// mappings are kept. Solicited responses are never matched: they answer a prompt
/// the owner sent, so muting and disabling do not discard them.
const DISCARD: &str = "UPDATE outbox SET state = 'discarded', content = NULL \
                       WHERE state IN ('queued', 'sending') AND kind = 'unsolicited'";

/// Discards the remaining notifications of a project, inside the caller's
/// transaction.
pub(crate) fn discard_for_project(
    tx: &Transaction<'_>,
    project: &ProjectId,
) -> rusqlite::Result<usize> {
    // By the project stored on each row, not the session's current project: a
    // session can move, and its earlier notifications still belong to this one.
    tx.execute(
        &format!("{DISCARD} AND project_id = ?1"),
        [project.to_string()],
    )
}

/// Discards every remaining unsolicited notification, for every destination. Used
/// when notifications are muted globally. Solicited responses are kept.
pub(crate) fn discard_all(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    tx.execute(DISCARD, [])
}

/// Records an accepted message: its mapping, then the part. Returns `false`, and
/// records no part, if the message id already maps to another session.
fn record_part(tx: &Transaction<'_>, current: &Current, part: &Part) -> rusqlite::Result<bool> {
    if !record_mapping(tx, current, part)? {
        return Ok(false);
    }
    record_units(tx, current, part)?;
    Ok(true)
}

/// Maps the message id to this session. Returns `false` if it already maps to
/// another session. An existing mapping is never overwritten.
fn record_mapping(tx: &Transaction<'_>, current: &Current, part: &Part) -> rusqlite::Result<bool> {
    let message = part.message_id.as_str();
    tx.execute(
        "INSERT INTO message_mappings \
         (provider_instance, conversation_id, message_id, session_id) \
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING",
        params![
            current.instance,
            current.conversation,
            message,
            current.session
        ],
    )?;
    let owner: String = tx.query_row(
        "SELECT session_id FROM message_mappings \
         WHERE provider_instance = ?1 AND conversation_id = ?2 AND message_id = ?3",
        params![current.instance, current.conversation, message],
        |row| row.get(0),
    )?;
    Ok(owner == current.session)
}

/// Records which units of the notification one message carried.
fn record_units(tx: &Transaction<'_>, current: &Current, part: &Part) -> rusqlite::Result<()> {
    let message = part.message_id.as_str();
    tx.execute(
        "INSERT INTO delivered_parts \
         (outbox_sequence, unit_start, unit_end, provider_instance, conversation_id, message_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            current.sequence,
            index(part.units.start),
            index(part.units.end),
            current.instance,
            current.conversation,
            message
        ],
    )?;
    Ok(())
}

/// Keeps a notification queued for a later attempt. A discarded one stays
/// discarded.
fn retry(
    tx: &Transaction<'_>,
    current: &Current,
    attempt: i64,
    cursor: Option<&str>,
    until_ms: i64,
    ambiguous: bool,
    reason: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE outbox SET state = CASE WHEN state = 'discarded' THEN 'discarded' ELSE 'queued' END, \
         cursor = COALESCE(?1, cursor), committed = ?2, next_attempt_ms = ?3, last_error = ?4, \
         ambiguous_count = ambiguous_count + ?5 WHERE sequence = ?6",
        params![
            cursor,
            attempt,
            until_ms,
            reason,
            i64::from(ambiguous),
            current.sequence
        ],
    )?;
    Ok(())
}

/// Marks a notification failed, keeping its content within the failed-content
/// budget. A discarded one stays discarded.
fn fail(
    tx: &Transaction<'_>,
    current: &Current,
    attempt: i64,
    cursor: Option<&str>,
    reason: &str,
) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE outbox SET state = CASE WHEN state = 'discarded' THEN 'discarded' ELSE 'failed' END, \
         cursor = COALESCE(?1, cursor), committed = ?2, last_error = ?3 WHERE sequence = ?4",
        params![cursor, attempt, reason, current.sequence],
    )?;
    evict_failed_content(tx)
}

/// Clears the content of the oldest failed notifications until the rest fit the
/// budget. Their metadata, delivered parts and mappings are kept.
fn evict_failed_content(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    loop {
        let total: i64 = tx.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM outbox \
             WHERE state = 'failed' AND content IS NOT NULL",
            [],
            |row| row.get(0),
        )?;
        if total <= MAX_FAILED_BYTES {
            return Ok(());
        }
        let evicted = tx.execute(
            "UPDATE outbox SET content = NULL WHERE sequence = \
             (SELECT MIN(sequence) FROM outbox WHERE state = 'failed' AND content IS NOT NULL)",
            [],
        )?;
        if evicted == 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        AbsolutePath, AgentKind, NativeSession, NativeSessionId, Project, ProjectName, Session,
    };

    const NOW: i64 = 1_000;

    fn database() -> (tempfile::TempDir, Database, ProjectId, SessionId) {
        let dir = tempfile::tempdir().unwrap();
        let mut database = Database::open(&dir.path().join("detachd.db")).unwrap();
        let project = Project {
            id: ProjectId::random(),
            name: ProjectName::new("app").unwrap(),
            path: AbsolutePath::new("/w/app").unwrap(),
            enabled: true,
        };
        database.add_project(&project).unwrap();
        let session = Session {
            id: SessionId::random(),
            project_id: project.id,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new("n1").unwrap(),
            },
            working_dir: AbsolutePath::new("/w/app").unwrap(),
        };
        database.record_session(&session).unwrap();
        (dir, database, project.id, session.id)
    }

    fn instance(name: &str) -> ProviderInstanceId {
        ProviderInstanceId::new(name).unwrap()
    }

    fn conversation() -> ConversationId {
        ConversationId::new("42").unwrap()
    }

    fn queue(
        db: &mut Database,
        session: &SessionId,
        to: &ProviderInstanceId,
        text: &str,
    ) -> NotificationId {
        let content = Markdown::new(text).unwrap();
        db.enqueue(
            &NewNotification {
                session,
                instance: to,
                conversation: &conversation(),
                content: &content,
            },
            NOW,
        )
        .unwrap()
    }

    fn due(db: &mut Database, to: &ProviderInstanceId, now: i64) -> Work {
        match db.claim_next(to, &conversation(), now).unwrap() {
            Claim::Due(work) => work,
            other => panic!("expected a due notification, got {other:?}"),
        }
    }

    fn part(units: Range<usize>, message: &str) -> Part {
        Part {
            units,
            message_id: MessageId::new(message).unwrap(),
        }
    }

    fn accepted(units: Range<usize>, message: &str, cursor: &str, complete: bool) -> Settlement {
        Settlement::Accepted {
            part: Some(part(units, message)),
            cursor: Some(cursor.to_owned()),
            complete,
            next_ms: NOW,
        }
    }

    fn state(
        db: &Database,
        id: &NotificationId,
    ) -> (String, Option<String>, bool, i64, Option<String>) {
        db.connection()
            .query_row(
                "SELECT state, cursor, content IS NULL, ambiguous_count, last_error \
                 FROM outbox WHERE id = ?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap()
    }

    fn count(db: &Database, sql: &str) -> i64 {
        db.connection()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn claims_the_oldest_queued_notification_first() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let first = queue(&mut db, &session, &to, "first");
        queue(&mut db, &session, &to, "second");

        let work = due(&mut db, &to, NOW);

        assert_eq!(work.id, first);
        assert_eq!(work.attempt, 1);
        assert_eq!(state(&db, &first).0, "sending");
    }

    #[test]
    fn never_claims_rows_for_another_destination() {
        let (_dir, mut db, _, session) = database();
        let inactive = instance("telegram:old#1");
        let active = instance("telegram:new#2");
        queue(&mut db, &session, &inactive, "held");

        assert!(matches!(
            db.claim_next(&active, &conversation(), NOW).unwrap(),
            Claim::Idle
        ));
        assert_eq!(
            db.outbox_stats(Some((&active, &conversation())))
                .unwrap()
                .held,
            1
        );
    }

    #[test]
    fn a_head_that_is_not_due_blocks_its_destination() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let first = queue(&mut db, &session, &to, "first");
        queue(&mut db, &session, &to, "second");
        let work = due(&mut db, &to, NOW);
        db.settle(
            &work.id,
            work.attempt,
            Settlement::Retry {
                cursor: None,
                until_ms: NOW + 500,
                ambiguous: false,
                reason: "later".to_owned(),
            },
        )
        .unwrap();

        match db.claim_next(&to, &conversation(), NOW).unwrap() {
            Claim::Wait(wait) => assert_eq!(wait, Duration::from_millis(500)),
            other => panic!("expected a wait, got {other:?}"),
        }
        assert_eq!(state(&db, &first).0, "queued");
    }

    #[test]
    fn an_accepted_part_is_recorded_with_its_mapping_and_cursor() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "hello");
        let work = due(&mut db, &to, NOW);

        let settled = db
            .settle(&id, work.attempt, accepted(0..1, "m1", "1", true))
            .unwrap();

        assert_eq!(settled, Settled::Recorded);
        let (state_now, cursor, content_gone, _, _) = state(&db, &id);
        assert_eq!(state_now, "delivered");
        assert_eq!(cursor.as_deref(), Some("1"));
        assert!(content_gone, "content is cleared once delivered");
        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 1);
    }

    #[test]
    fn a_retried_settlement_for_the_same_attempt_is_not_counted_twice() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "hello");
        let work = due(&mut db, &to, NOW);
        let retry = Settlement::Retry {
            cursor: None,
            until_ms: NOW,
            ambiguous: true,
            reason: "timed out".to_owned(),
        };

        assert_eq!(
            db.settle(&id, work.attempt, retry.clone()).unwrap(),
            Settled::Recorded
        );
        assert_eq!(
            db.settle(&id, work.attempt, retry).unwrap(),
            Settled::Duplicate
        );

        assert_eq!(state(&db, &id).3, 1, "one ambiguous attempt, counted once");
    }

    #[test]
    fn a_failed_attempt_still_saves_a_changed_fallback_cursor() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "hello");
        let work = due(&mut db, &to, NOW);

        db.settle(
            &id,
            work.attempt,
            Settlement::Retry {
                cursor: Some("html-rung".to_owned()),
                until_ms: NOW,
                ambiguous: false,
                reason: "formatting".to_owned(),
            },
        )
        .unwrap();

        assert_eq!(state(&db, &id).1.as_deref(), Some("html-rung"));
    }

    #[test]
    fn a_mapping_owned_by_another_session_is_never_overwritten() {
        let (_dir, mut db, project, session) = database();
        let other = Session {
            id: SessionId::random(),
            project_id: project,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new("n2").unwrap(),
            },
            working_dir: AbsolutePath::new("/w/app").unwrap(),
        };
        db.record_session(&other).unwrap();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "hello");
        db.connection()
            .execute(
                "INSERT INTO message_mappings \
                 (provider_instance, conversation_id, message_id, session_id) \
                 VALUES ('telegram:a#1', '42', 'm1', ?1)",
                [other.id.to_string()],
            )
            .unwrap();
        let work = due(&mut db, &to, NOW);

        let settled = db
            .settle(&id, work.attempt, accepted(0..1, "m1", "1", true))
            .unwrap();

        assert_eq!(settled, Settled::Conflict);
        assert_eq!(state(&db, &id).0, "failed");
        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 0);
        let owner: String = db
            .connection()
            .query_row("SELECT session_id FROM message_mappings", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(owner, other.id.to_string());
    }

    #[test]
    fn a_stale_position_restarts_only_when_nothing_was_delivered() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "hello");
        let work = due(&mut db, &to, NOW);
        db.settle(
            &id,
            work.attempt,
            Settlement::Stale {
                cursor: None,
                reset: "0".to_owned(),
                until_ms: NOW,
                reason: "position changed".to_owned(),
            },
        )
        .unwrap();

        assert_eq!(state(&db, &id).0, "queued");
        assert_eq!(state(&db, &id).1.as_deref(), Some("0"));

        let work = due(&mut db, &to, NOW);
        db.settle(&id, work.attempt, accepted(0..1, "m1", "1", false))
            .unwrap();
        let work = due(&mut db, &to, NOW);
        db.settle(
            &id,
            work.attempt,
            Settlement::Stale {
                cursor: None,
                reset: "0".to_owned(),
                until_ms: NOW,
                reason: "position changed".to_owned(),
            },
        )
        .unwrap();

        let (state_now, _, _, _, error) = state(&db, &id);
        assert_eq!(state_now, "failed");
        assert!(error.is_some_and(|text| text.contains("already delivered")));
    }

    #[test]
    fn failed_content_is_evicted_oldest_first_and_its_records_are_kept() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let text = "x".repeat(2 * 1024 * 1024);
        let mut ids = Vec::new();
        for _ in 0..9 {
            let id = queue(&mut db, &session, &to, &text);
            let work = due(&mut db, &to, NOW);
            db.settle(
                &id,
                work.attempt,
                Settlement::Failed {
                    cursor: None,
                    reason: "rejected".to_owned(),
                },
            )
            .unwrap();
            ids.push(id);
        }

        assert!(state(&db, &ids[0]).2, "the oldest content is evicted");
        assert!(!state(&db, &ids[8]).2, "the newest content is kept");
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'failed'"),
            9
        );
    }

    #[test]
    fn evicting_failed_content_keeps_delivered_parts_and_mappings() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let text = "x".repeat(2 * 1024 * 1024);
        let first = queue(&mut db, &session, &to, &text);
        let work = due(&mut db, &to, NOW);
        db.settle(&first, work.attempt, accepted(0..1, "m1", "1", false))
            .unwrap();
        let work = due(&mut db, &to, NOW);
        db.settle(
            &first,
            work.attempt,
            Settlement::Failed {
                cursor: None,
                reason: "rejected".to_owned(),
            },
        )
        .unwrap();
        for _ in 0..8 {
            let id = queue(&mut db, &session, &to, &text);
            let work = due(&mut db, &to, NOW);
            db.settle(
                &id,
                work.attempt,
                Settlement::Failed {
                    cursor: None,
                    reason: "rejected".to_owned(),
                },
            )
            .unwrap();
        }

        assert!(state(&db, &first).2, "its content was evicted");
        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 1);
    }

    #[test]
    fn admission_counts_utf8_bytes_not_characters() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let at_limit = "é".repeat(1024 * 1024);
        let over = "é".repeat(1024 * 1024 + 1);

        let content = Markdown::new(&at_limit).unwrap();
        assert!(
            db.enqueue(
                &NewNotification {
                    session: &session,
                    instance: &to,
                    conversation: &conversation(),
                    content: &content,
                },
                NOW,
            )
            .is_ok()
        );
        let content = Markdown::new(&over).unwrap();
        let refused = db.enqueue(
            &NewNotification {
                session: &session,
                instance: &to,
                conversation: &conversation(),
                content: &content,
            },
            NOW,
        );

        assert!(matches!(refused, Err(EnqueueError::TooLarge { .. })));
    }

    #[test]
    fn the_pending_byte_budget_spans_all_destinations() {
        let (_dir, mut db, _, session) = database();
        let text = "x".repeat(2 * 1024 * 1024);
        for index in 0..8 {
            queue(&mut db, &session, &instance(&format!("old:{index}")), &text);
        }
        let content = Markdown::new(&text).unwrap();
        let to = instance("new:0");

        let refused = db.enqueue(
            &NewNotification {
                session: &session,
                instance: &to,
                conversation: &conversation(),
                content: &content,
            },
            NOW,
        );

        assert!(matches!(
            refused,
            Err(EnqueueError::PendingBytesFull { .. })
        ));
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox"),
            8,
            "nothing changed"
        );
    }

    #[test]
    fn the_pending_count_spans_inactive_destinations() {
        let (_dir, mut db, _, session) = database();
        for index in 0..MAX_PENDING_NOTIFICATIONS {
            let inactive = instance(&format!("old:{}", index % 3));
            queue(&mut db, &session, &inactive, "x");
        }
        let content = Markdown::new("x").unwrap();
        let to = instance("new:0");

        let refused = db.enqueue(
            &NewNotification {
                session: &session,
                instance: &to,
                conversation: &conversation(),
                content: &content,
            },
            NOW,
        );

        assert!(matches!(refused, Err(EnqueueError::QueueFull { .. })));
    }

    #[test]
    fn disabling_a_project_discards_pending_content_and_keeps_delivered_parts() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "two parts");
        let work = due(&mut db, &to, NOW);
        db.settle(&id, work.attempt, accepted(0..1, "m1", "1", false))
            .unwrap();
        queue(&mut db, &session, &to, "never sent");

        let name = db.projects().unwrap()[0].name.clone();
        db.set_project_enabled(&name, false).unwrap();

        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'discarded'"),
            2
        );
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE content IS NOT NULL"),
            0
        );
        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 1);
    }

    /// Adds a second project and moves the session of `database()` into it. The
    /// session keeps its stored id, so existing notifications still refer to it.
    fn move_session_to_other_project(db: &mut Database) {
        let other = Project {
            id: ProjectId::random(),
            name: ProjectName::new("other").unwrap(),
            path: AbsolutePath::new("/w/other").unwrap(),
            enabled: true,
        };
        db.add_project(&other).unwrap();
        let moved = Session {
            id: SessionId::random(),
            project_id: other.id,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new("n1").unwrap(),
            },
            working_dir: AbsolutePath::new("/w/other").unwrap(),
        };
        assert!(!db.record_session(&moved).unwrap());
    }

    #[test]
    fn muting_cancels_by_the_project_that_authorized_a_notification() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        queue(&mut db, &session, &to, "queued while in app");
        move_session_to_other_project(&mut db);

        // The session now belongs to `other`, but its notification is still `app`'s.
        let other_name = ProjectName::new("other").unwrap();
        db.set_project_enabled(&other_name, false).unwrap();
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'queued'"),
            1,
            "disabling the session's current project must not touch the row"
        );

        let app_name = ProjectName::new("app").unwrap();
        db.set_project_notifications(&app_name, false).unwrap();
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'discarded'"),
            1
        );
    }

    #[test]
    fn muting_globally_discards_every_destination_and_enabling_restores_nothing() {
        let (_dir, mut db, _, session) = database();
        queue(&mut db, &session, &instance("telegram:a#1"), "one");
        queue(&mut db, &session, &instance("telegram:b#2"), "two");

        db.set_notifications_enabled(false).unwrap();
        db.set_notifications_enabled(true).unwrap();

        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'discarded'"),
            2
        );
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'queued'"),
            0
        );
    }

    #[test]
    fn admission_is_refused_while_the_project_or_everything_is_muted() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let content = Markdown::new("muted").unwrap();
        let new = NewNotification {
            session: &session,
            instance: &to,
            conversation: &conversation(),
            content: &content,
        };
        let name = ProjectName::new("app").unwrap();

        db.set_project_notifications(&name, false).unwrap();
        assert!(matches!(db.enqueue(&new, NOW), Err(EnqueueError::Muted)));

        db.set_project_notifications(&name, true).unwrap();
        db.set_notifications_enabled(false).unwrap();
        assert!(matches!(db.enqueue(&new, NOW), Err(EnqueueError::Muted)));

        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
    }

    #[test]
    fn muting_keeps_delivered_parts_and_their_mappings() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "two parts");
        let work = due(&mut db, &to, NOW);
        db.settle(&id, work.attempt, accepted(0..1, "m1", "1", false))
            .unwrap();

        db.set_notifications_enabled(false).unwrap();

        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 1);
    }

    #[test]
    fn a_discarded_notification_in_flight_still_records_what_arrived() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "in flight");
        let work = due(&mut db, &to, NOW);
        let name = db.projects().unwrap()[0].name.clone();
        db.set_project_enabled(&name, false).unwrap();

        db.settle(&id, work.attempt, accepted(0..1, "m1", "1", true))
            .unwrap();

        let (state_now, _, _, _, _) = state(&db, &id);
        assert_eq!(state_now, "discarded");
        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 1);
    }

    #[test]
    fn reclaiming_in_flight_work_counts_the_possible_duplicate() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "hello");
        let _work = due(&mut db, &to, NOW);

        assert_eq!(db.reclaim_in_flight().unwrap(), 1);

        let (state_now, _, _, ambiguous, error) = state(&db, &id);
        assert_eq!(state_now, "queued");
        assert_eq!(ambiguous, 1);
        assert_eq!(error.as_deref(), Some(INTERRUPTED));
    }

    #[test]
    fn a_notification_queued_in_a_rolled_back_transaction_is_not_kept() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let content = Markdown::new("never committed").unwrap();
        let tx = db.conn.transaction().unwrap();
        enqueue_in(
            &tx,
            &NewNotification {
                session: &session,
                instance: &to,
                conversation: &conversation(),
                content: &content,
            },
            NOW,
        )
        .unwrap();
        drop(tx);

        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
    }

    #[test]
    fn a_refused_enqueue_changes_nothing_in_the_callers_transaction() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let huge = Markdown::new("x".repeat(3 * 1024 * 1024)).unwrap();
        let tx = db.conn.transaction().unwrap();

        let refused = enqueue_in(
            &tx,
            &NewNotification {
                session: &session,
                instance: &to,
                conversation: &conversation(),
                content: &huge,
            },
            NOW,
        );
        tx.commit().unwrap();

        assert!(matches!(refused, Err(EnqueueError::TooLarge { .. })));
        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
    }

    #[test]
    fn a_disabled_projects_session_cannot_queue_new_notifications() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let name = db.projects().unwrap()[0].name.clone();
        db.set_project_enabled(&name, false).unwrap();
        let content = Markdown::new("late").unwrap();

        let refused = db.enqueue(
            &NewNotification {
                session: &session,
                instance: &to,
                conversation: &conversation(),
                content: &content,
            },
            NOW,
        );

        assert!(matches!(refused, Err(EnqueueError::ProjectDisabled)));
        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
    }

    #[test]
    fn a_late_retry_never_requeues_a_discarded_notification() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "in flight");
        let work = due(&mut db, &to, NOW);
        let tx = db.conn.transaction().unwrap();
        discard_all(&tx).unwrap();
        tx.commit().unwrap();

        db.settle(
            &id,
            work.attempt,
            Settlement::Retry {
                cursor: None,
                until_ms: NOW,
                ambiguous: false,
                reason: "late".to_owned(),
            },
        )
        .unwrap();

        assert_eq!(state(&db, &id).0, "discarded");
    }

    #[test]
    fn discarding_everything_keeps_delivered_parts_and_mappings() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let sent = queue(&mut db, &session, &to, "one part");
        let work = due(&mut db, &to, NOW);
        db.settle(&sent, work.attempt, accepted(0..1, "m1", "1", false))
            .unwrap();
        queue(&mut db, &session, &to, "pending");

        let tx = db.conn.transaction().unwrap();
        let discarded = discard_all(&tx).unwrap();
        tx.commit().unwrap();

        assert_eq!(discarded, 2);
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'discarded'"),
            2
        );
        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 1);
    }

    #[test]
    fn muting_and_disabling_discard_unsolicited_rows_and_keep_solicited_ones() {
        let (_dir, mut db, project, session) = database();
        let to = instance("telegram:a#1");
        queue(&mut db, &session, &to, "unsolicited");
        db.connection()
            .execute(
                "INSERT INTO outbox (id, session_id, project_id, provider_instance, \
                 conversation_id, bytes, content, created_ms, kind) \
                 VALUES ('reply', ?1, ?2, 'telegram:a#1', '42', 5, 'reply', ?3, 'solicited')",
                params![session.to_string(), project.to_string(), NOW],
            )
            .unwrap();

        let tx = db.conn.transaction().unwrap();
        let disabled = discard_for_project(&tx, &project).unwrap();
        tx.commit().unwrap();
        assert_eq!(disabled, 1);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM outbox WHERE id = 'reply' AND state = 'queued'"
            ),
            1
        );

        let tx = db.conn.transaction().unwrap();
        let muted = discard_all(&tx).unwrap();
        tx.commit().unwrap();
        assert_eq!(muted, 0);
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox WHERE state = 'queued'"),
            1
        );
    }

    #[test]
    fn a_halted_part_keeps_its_mapping_but_not_overlapping_units() {
        let (_dir, mut db, _, session) = database();
        let to = instance("telegram:a#1");
        let id = queue(&mut db, &session, &to, "twenty five bytes long!");
        let work = due(&mut db, &to, NOW);
        db.settle(&id, work.attempt, accepted(0..1, "m1", "1", false))
            .unwrap();
        let work = due(&mut db, &to, NOW);
        db.settle(
            &id,
            work.attempt,
            Settlement::Halted {
                part: Some(part(0..1, "m2")),
                cursor: Some("1".to_owned()),
                reason: "did not move".to_owned(),
            },
        )
        .unwrap();

        assert_eq!(state(&db, &id).0, "failed");
        assert_eq!(count(&db, "SELECT count(*) FROM delivered_parts"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 2);
    }

    #[test]
    fn stats_separate_the_active_destination_from_held_rows() {
        let (_dir, mut db, _, session) = database();
        let active = instance("telegram:a#1");
        queue(&mut db, &session, &active, "active");
        queue(&mut db, &session, &instance("telegram:b#2"), "held");

        let stats = db.outbox_stats(Some((&active, &conversation()))).unwrap();

        assert_eq!(
            stats,
            Stats {
                active: 1,
                held: 1,
                failed: 0
            }
        );
    }
}
