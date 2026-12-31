//! Managed prompt executions: claiming, process identity, settlement, cancellation
//! and recovery. Each operation is one transaction on the database thread, and
//! every state change is checked against the domain transition table.
//!
//! A session has at most one active execution, meaning claimed, running or
//! uncertain. An uncertain execution blocks its session until the owner resolves
//! it. It is never replayed.

use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use rusqlite::{OptionalExtension, Transaction, params};

use super::{
    Database,
    outbox::{self, EnqueueError, NewNotification},
};
use crate::{
    domain::{
        AbsolutePath, ConversationId, DomainError, ExecutionId, ExecutionState, NativeSessionId,
        NotificationId, ProjectId, ProviderInstanceId, SessionId,
    },
    messaging::{Destination, Markdown},
};

/// Failure reason for a run that was interrupted by a restart. Its outcome is not
/// observed, so it is uncertain and never replayed.
pub const REASON_INTERRUPTED: &str = "interrupted";

/// Replies held for a full queue or for an earlier reply to the same destination
/// are kept in total up to this many bytes. Beyond it, a reply is replaced by a
/// notice, so that storage stays bounded without dropping the outcome.
const MAX_PENDING_BYTES: i64 = 4 * 1024 * 1024;

/// The outbox's per-notification limit, as a length.
const MAX_NOTIFICATION_BYTES_USIZE: usize = outbox::MAX_NOTIFICATION_BYTES as usize;

/// The notice that replaces a reply Detachd cannot send or keep. It names the run's
/// outcome, so the owner still learns what happened. Short by construction.
fn omission(state: ExecutionState, reason: Option<&str>, cause: &str) -> Markdown {
    let reason = reason
        .map(|reason| format!(" ({reason})"))
        .unwrap_or_default();
    Markdown::new(format!(
        "The reply was left out: {cause}. The run ended as {}{reason}.",
        state.as_str()
    ))
    .expect("the omission notice is never blank")
}

/// Text of the notice sent when a run is found interrupted at startup.
pub const INTERRUPTED_NOTICE: &str = "Detachd stopped while this prompt was starting or running, so its outcome is unknown. \
     It will not run again automatically, and its session is held until the outcome is resolved.";

/// A failed execution operation. Nothing was changed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ExecutionError {
    #[error("no execution has that id")]
    NotFound,
    #[error(transparent)]
    Store(super::projects::StoreError),
    #[error("this execution has no reply waiting for the outbox")]
    NoPendingReply,
    #[error(transparent)]
    Outbox(EnqueueError),
    #[error(transparent)]
    Transition(#[from] DomainError),
    #[error("the execution changed state before this operation ran")]
    Stale,
    #[error("a stored execution record is invalid")]
    Corrupt(#[source] DomainError),
    #[error("database error")]
    Sqlite(#[from] rusqlite::Error),
}

/// Failure reason for a run that Claude Code answered with an API error. The
/// native session exists by then, so later runs resume it.
pub const REASON_API_ERROR: &str = "api_error";

/// Failure reason for a run whose result reported denied tool permissions. The
/// native session exists by then, so later runs resume it.
pub const REASON_PERMISSION_DENIED: &str = "permission_denied";

/// Failure reason for a run refused because Claude Code already has the session
/// under the id it was asked to create. The session exists, so it is resumed.
pub const REASON_SESSION_EXISTS: &str = "session_exists";

/// Failure reason for a run refused because Claude Code has no session under the
/// id it was asked to resume. The session does not exist, so it is created next.
pub const REASON_SESSION_MISSING: &str = "session_missing";

/// A run handed to the runner: everything it needs, nothing from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaimedRun {
    pub id: ExecutionId,
    pub session: SessionId,
    /// The random marker the process is started with.
    pub nonce: String,
    pub prompt: String,
    pub instance: ProviderInstanceId,
    pub conversation: ConversationId,
    /// The agent's own session id, validated on the way out of the database.
    pub native: NativeSessionId,
    /// Where the session was started and must be continued from.
    pub working_dir: AbsolutePath,
    /// Whether the native session already exists, so the run resumes it rather
    /// than creating it under the stored id.
    pub resume: bool,
}

/// Why a session has no run to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hold {
    /// An earlier run is claimed or running.
    Active,
    /// An earlier run is uncertain and waits for the owner.
    Uncertain,
}

/// What claiming for a session produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaimOutcome {
    Claimed(ClaimedRun),
    /// Nothing is queued, or the session's project is disabled.
    Nothing,
    Held(Hold),
}

/// The process identity of a running execution, read from the operating system.
/// `start_ticks` is field 22 of `/proc/<pid>/stat`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    pub pid: u32,
    pub start_ticks: i64,
    pub boot_id: String,
}

/// How a run ended. A reply is queued as a solicited response to the prompt's
/// destination.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Outcome<'a> {
    Completed {
        reply: &'a Markdown,
    },
    Failed {
        reason: &'a str,
        reply: Option<&'a Markdown>,
    },
    /// Stopped by Detachd without a valid result. `reply` tells the owner.
    Cancelled {
        reason: &'a str,
        reply: Option<&'a Markdown>,
    },
    /// The outcome cannot be observed. The session stays held until the owner
    /// resolves the run, and `reply` tells the owner why.
    Uncertain {
        reason: &'a str,
        reply: &'a Markdown,
    },
}

/// The result of settling a run. The outcome is recorded whatever the response.
#[derive(Debug)]
pub(crate) struct Settled {
    pub state: ExecutionState,
    /// `Ok(None)` when no reply was asked for. `Err` when the queue refused the
    /// reply, which the caller must report, since the owner will not otherwise
    /// receive it.
    pub response: Result<Option<NotificationId>, EnqueueError>,
}

/// How the owner resolves an uncertain run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resolution {
    Completed,
    Failed,
}

/// A run that was starting or running when the daemon stopped. The identity is
/// present only if it was recorded before the stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Interrupted {
    pub id: ExecutionId,
    pub nonce: String,
    pub identity: Option<ProcessIdentity>,
}

/// A reply waiting for the outbox, with the destination it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingReply {
    pub id: ExecutionId,
    pub destination: Destination,
}

/// The stored fields that transitions and claims need.
struct Row {
    state: ExecutionState,
    session: SessionId,
    instance: ProviderInstanceId,
    conversation: ConversationId,
}

impl Database {
    /// Claims the next queued run of `session`, if the session is free.
    pub(crate) fn claim_next_execution(
        &mut self,
        session: &SessionId,
        now_ms: i64,
    ) -> Result<ClaimOutcome, ExecutionError> {
        self.immediate(|tx| claim_next_in(tx, session, now_ms))
    }

    /// Records the process of a claimed run. Only a claimed run can start running.
    pub(crate) fn mark_running(
        &mut self,
        id: &ExecutionId,
        identity: &ProcessIdentity,
    ) -> Result<(), ExecutionError> {
        self.immediate(|tx| mark_running_in(tx, id, identity))
    }

    /// Settles a run that has a process identity, or one that failed before it
    /// started. A run cannot complete without first running.
    pub(crate) fn settle_execution(
        &mut self,
        id: &ExecutionId,
        outcome: Outcome<'_>,
        now_ms: i64,
    ) -> Result<Settled, ExecutionError> {
        self.immediate(|tx| settle_in(tx, id, outcome, now_ms))
    }

    /// Cancels a queued run. Returns `false`, and changes nothing, if the run is
    /// not queued.
    pub(crate) fn cancel_queued(
        &mut self,
        id: &ExecutionId,
        now_ms: i64,
    ) -> Result<bool, ExecutionError> {
        self.immediate(|tx| -> Result<bool, ExecutionError> {
            if load(tx, id)?.state != ExecutionState::Queued {
                return Ok(false);
            }
            let changed = tx.execute(
                "UPDATE executions SET state = 'cancelled', reason = 'cancelled', \
                 finished_ms = ?1 WHERE id = ?2 AND state = 'queued'",
                params![now_ms, id.to_string()],
            )?;
            Ok(changed == 1)
        })
    }

    /// Asks a claimed or running run to stop. The process is stopped by the runner,
    /// and the run settles as cancelled when that is known. Returns `false` if the
    /// run is neither claimed nor running.
    pub(crate) fn request_cancel(&mut self, id: &ExecutionId) -> Result<bool, ExecutionError> {
        self.immediate(|tx| -> Result<bool, ExecutionError> {
            let changed = tx.execute(
                "UPDATE executions SET cancel_requested = 1 WHERE id = ?1 \
                 AND state IN ('claimed', 'running')",
                [id.to_string()],
            )?;
            Ok(changed == 1)
        })
    }

    /// Marks every claimed or running run uncertain, and queues the owner a notice
    /// for each, in the same transaction. Run this only at daemon start, under the
    /// instance locks, after any surviving process has been stopped. Returns how
    /// many runs were marked.
    pub(crate) fn recover_interrupted(&mut self, now_ms: i64) -> Result<usize, ExecutionError> {
        self.immediate(|tx| -> Result<usize, ExecutionError> {
            let ids = {
                let mut statement = tx.prepare(
                    "SELECT id FROM executions WHERE state IN ('claimed', 'running') \
                     ORDER BY sequence",
                )?;
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let notice = Markdown::new(INTERRUPTED_NOTICE).map_err(ExecutionError::Corrupt)?;
            for text in &ids {
                let id: ExecutionId = text.parse().map_err(ExecutionError::Corrupt)?;
                settle_in(
                    tx,
                    &id,
                    Outcome::Uncertain {
                        reason: REASON_INTERRUPTED,
                        reply: &notice,
                    },
                    now_ms,
                )?;
            }
            Ok(ids.len())
        })
    }

    /// Queues a reply that the outbox refused earlier, now that it may have room. The
    /// reply goes to the run's original destination, and its stored copy is cleared
    /// only once it is queued. A refusal leaves the reply pending.
    pub(crate) fn retry_pending_reply(
        &mut self,
        id: &ExecutionId,
        now_ms: i64,
    ) -> Result<NotificationId, ExecutionError> {
        self.immediate(|tx| retry_pending_in(tx, id, now_ms))
    }

    /// Lists the replies waiting for the outbox, oldest first, with their
    /// destinations.
    pub(crate) fn pending_replies(&self) -> Result<Vec<PendingReply>, ExecutionError> {
        let mut statement = self.connection().prepare(
            "SELECT id, provider_instance, conversation_id FROM executions \
             WHERE pending_reply IS NOT NULL ORDER BY sequence",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, instance, conversation)| {
                Ok(PendingReply {
                    id: id.parse().map_err(ExecutionError::Corrupt)?,
                    destination: Destination {
                        instance: ProviderInstanceId::new(instance)
                            .map_err(ExecutionError::Corrupt)?,
                        conversation: ConversationId::new(conversation)
                            .map_err(ExecutionError::Corrupt)?,
                    },
                })
            })
            .collect()
    }

    /// Sessions with a queued prompt in an enabled project and no active run,
    /// oldest queued prompt first. A session that is busy is not listed, so the
    /// scheduler never claims a prompt it cannot start.
    pub(crate) fn sessions_with_queued(&self) -> Result<Vec<SessionId>, ExecutionError> {
        let mut statement = self.connection().prepare(
            "SELECT e.session_id FROM executions AS e \
             JOIN projects AS p ON p.id = e.project_id \
             WHERE e.state = 'queued' AND p.enabled = 1 \
             AND NOT EXISTS (SELECT 1 FROM executions AS a WHERE a.session_id = e.session_id \
                 AND a.state IN ('claimed', 'running', 'uncertain')) \
             GROUP BY e.session_id ORDER BY MIN(e.sequence)",
        )?;
        let texts = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        texts
            .iter()
            .map(|text| text.parse::<SessionId>().map_err(ExecutionError::Corrupt))
            .collect()
    }

    /// The native session id and working directory a session runs in.
    pub(crate) fn session_target(
        &self,
        session: &SessionId,
    ) -> Result<(NativeSessionId, AbsolutePath), ExecutionError> {
        let (native, dir): (String, Vec<u8>) = self.connection().query_row(
            "SELECT native_session_id, working_dir FROM sessions WHERE id = ?1",
            [session.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok((
            NativeSessionId::new(native).map_err(ExecutionError::Corrupt)?,
            AbsolutePath::new(OsString::from_vec(dir)).map_err(ExecutionError::Corrupt)?,
        ))
    }

    /// Runs that were asked to stop and are still claimed or running.
    pub(crate) fn cancel_requests(&self) -> Result<Vec<ExecutionId>, ExecutionError> {
        let mut statement = self.connection().prepare(
            "SELECT id FROM executions WHERE cancel_requested = 1 \
             AND state IN ('claimed', 'running') ORDER BY sequence",
        )?;
        let texts = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        texts
            .iter()
            .map(|text| text.parse::<ExecutionId>().map_err(ExecutionError::Corrupt))
            .collect()
    }

    /// The runs that were claimed or running, with what was recorded about their
    /// processes. Read at startup, before anything is marked.
    pub(crate) fn interrupted_runs(&self) -> Result<Vec<Interrupted>, ExecutionError> {
        let mut statement = self.connection().prepare(
            "SELECT id, nonce, child_pid, child_start_ticks, boot_id FROM executions \
             WHERE state IN ('claimed', 'running') ORDER BY sequence",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, nonce, pid, ticks, boot)| {
                let identity = match (pid, ticks, boot) {
                    (Some(pid), Some(start_ticks), Some(boot_id)) => Some(ProcessIdentity {
                        pid: u32::try_from(pid).map_err(|_| {
                            ExecutionError::Corrupt(DomainError::UnknownValue {
                                what: "process id",
                                value: pid.to_string(),
                            })
                        })?,
                        start_ticks,
                        boot_id,
                    }),
                    _ => None,
                };
                Ok(Interrupted {
                    id: id.parse().map_err(ExecutionError::Corrupt)?,
                    nonce,
                    identity,
                })
            })
            .collect()
    }

    /// Records the owner's decision for an uncertain run. The run's session is
    /// free again afterwards. No response is queued, because the outcome is the
    /// owner's assertion, not an observation.
    pub(crate) fn resolve_uncertain(
        &mut self,
        id: &ExecutionId,
        resolution: Resolution,
        now_ms: i64,
    ) -> Result<(), ExecutionError> {
        self.immediate(|tx| -> Result<(), ExecutionError> {
            let next = match resolution {
                Resolution::Completed => ExecutionState::Completed,
                Resolution::Failed => ExecutionState::Failed,
            };
            advance(tx, id, next)?;
            let changed = tx.execute(
                "UPDATE executions SET state = ?1, reason = 'resolved_by_owner', \
                 finished_ms = ?2 WHERE id = ?3 AND state = 'uncertain'",
                params![next.as_str(), now_ms, id.to_string()],
            )?;
            stale_unless(changed == 1)
        })
    }
}

/// Cancels the queued runs of a project, inside the caller's transaction. Running
/// work is left to finish. Used when the project is disabled.
pub(crate) fn cancel_queued_for_project(
    tx: &Transaction<'_>,
    project: &ProjectId,
) -> rusqlite::Result<usize> {
    tx.execute(
        "UPDATE executions SET state = 'cancelled', reason = 'project_disabled', \
         finished_ms = unixepoch() * 1000 \
         WHERE project_id = ?1 AND state = 'queued'",
        [project.to_string()],
    )
}

fn claim_next_in(
    tx: &Transaction<'_>,
    session: &SessionId,
    now_ms: i64,
) -> Result<ClaimOutcome, ExecutionError> {
    let session_text = session.to_string();
    let active: Option<String> = tx
        .query_row(
            "SELECT state FROM executions WHERE session_id = ?1 \
             AND state IN ('claimed', 'running', 'uncertain') LIMIT 1",
            [&session_text],
            |row| row.get(0),
        )
        .optional()?;
    match active.as_deref() {
        Some("uncertain") => return Ok(ClaimOutcome::Held(Hold::Uncertain)),
        Some(_) => return Ok(ClaimOutcome::Held(Hold::Active)),
        None => {}
    }

    // A disabled project's queued runs were cancelled when it was disabled, so the
    // join is a second check, not the main one.
    let next = tx
        .query_row(
            "SELECT e.id, e.nonce, e.prompt, e.provider_instance, e.conversation_id, \
             s.native_session_id, s.working_dir, s.native_started \
             FROM executions AS e \
             JOIN projects AS p ON p.id = e.project_id \
             JOIN sessions AS s ON s.id = e.session_id \
             WHERE e.session_id = ?1 AND e.state = 'queued' AND p.enabled = 1 \
             ORDER BY e.sequence LIMIT 1",
            [&session_text],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Vec<u8>>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            },
        )
        .optional()?;
    let Some((id, nonce, prompt, instance, conversation, native, working_dir, started)) = next
    else {
        return Ok(ClaimOutcome::Nothing);
    };
    let id: ExecutionId = id.parse().map_err(ExecutionError::Corrupt)?;
    advance(tx, &id, ExecutionState::Claimed)?;
    let changed = tx.execute(
        "UPDATE executions SET state = 'claimed', claimed_ms = ?1 \
         WHERE id = ?2 AND state = 'queued'",
        params![now_ms, id.to_string()],
    )?;
    stale_unless(changed == 1)?;
    Ok(ClaimOutcome::Claimed(ClaimedRun {
        id,
        session: *session,
        nonce,
        prompt,
        instance: ProviderInstanceId::new(instance).map_err(ExecutionError::Corrupt)?,
        conversation: ConversationId::new(conversation).map_err(ExecutionError::Corrupt)?,
        native: NativeSessionId::new(native).map_err(ExecutionError::Corrupt)?,
        working_dir: AbsolutePath::new(OsString::from_vec(working_dir))
            .map_err(ExecutionError::Corrupt)?,
        resume: started != 0,
    }))
}

fn mark_running_in(
    tx: &Transaction<'_>,
    id: &ExecutionId,
    identity: &ProcessIdentity,
) -> Result<(), ExecutionError> {
    advance(tx, id, ExecutionState::Running)?;
    let changed = tx.execute(
        "UPDATE executions SET state = 'running', child_pid = ?1, child_start_ticks = ?2, \
         boot_id = ?3 WHERE id = ?4 AND state = 'claimed'",
        params![
            i64::from(identity.pid),
            identity.start_ticks,
            identity.boot_id,
            id.to_string()
        ],
    )?;
    stale_unless(changed == 1)
}

fn settle_in(
    tx: &Transaction<'_>,
    id: &ExecutionId,
    outcome: Outcome<'_>,
    now_ms: i64,
) -> Result<Settled, ExecutionError> {
    let (next, reason, reply) = match outcome {
        Outcome::Completed { reply } => (ExecutionState::Completed, None, Some(reply)),
        Outcome::Failed { reason, reply } => (ExecutionState::Failed, Some(reason), reply),
        Outcome::Cancelled { reason, reply } => (ExecutionState::Cancelled, Some(reason), reply),
        Outcome::Uncertain { reason, reply } => {
            (ExecutionState::Uncertain, Some(reason), Some(reply))
        }
    };
    let row = load(tx, id)?;
    // A reply that can never be sent is replaced by a notice before anything else, so
    // the owner is told it existed and nothing oversized is stored.
    let replacement;
    let reply = match reply {
        Some(content) if content.as_str().len() > MAX_NOTIFICATION_BYTES_USIZE => {
            replacement = omission(
                next,
                reason,
                &format!(
                    "it is {} bytes, larger than Detachd can send",
                    content.as_str().len()
                ),
            );
            Some(&replacement)
        }
        other => other,
    };
    // A settlement repeated after an ambiguous commit finds the outcome already
    // recorded. It changes nothing and queues nothing, so no reply is sent twice.
    let recorded_reason: Option<String> = tx.query_row(
        "SELECT reason FROM executions WHERE id = ?1",
        [id.to_string()],
        |found| found.get(0),
    )?;
    if row.state == next && recorded_reason.as_deref() == reason {
        return Ok(Settled {
            state: next,
            response: Ok(None),
        });
    }
    let from = row.state;
    advance(tx, id, next)?;
    let changed = tx.execute(
        "UPDATE executions SET state = ?1, reason = ?2, finished_ms = ?3 \
         WHERE id = ?4 AND state = ?5",
        params![next.as_str(), reason, now_ms, id.to_string(), from.as_str()],
    )?;
    stale_unless(changed == 1)?;
    // Only what Claude Code reported can say whether the native session exists. A
    // run that found it missing corrects the marker, so the next run creates it.
    let started = match reason {
        _ if next == ExecutionState::Completed => Some(1),
        Some(REASON_API_ERROR | REASON_PERMISSION_DENIED | REASON_SESSION_EXISTS) => Some(1),
        Some(REASON_SESSION_MISSING) => Some(0),
        _ => None,
    };
    if let Some(value) = started {
        tx.execute(
            "UPDATE sessions SET native_started = ?1 WHERE id = ?2",
            params![value, row.session.to_string()],
        )?;
    }

    let response = match reply {
        None => Ok(None),
        // An earlier reply to the same destination is still waiting, so this one
        // waits behind it. Otherwise the owner would receive them out of order.
        Some(content) if held_behind(tx, &row, id)? => {
            store_pending(tx, id, content, &budget_notice(next, reason))?;
            Ok(None)
        }
        Some(content) => match outbox::enqueue_solicited_in(
            tx,
            &NewNotification {
                session: &row.session,
                instance: &row.instance,
                conversation: &row.conversation,
                content,
            },
            now_ms,
        ) {
            Ok(queued) => Ok(Some(queued)),
            Err(EnqueueError::Sqlite(error)) => return Err(error.into()),
            // A full queue may clear, so the reply is kept for a retry. The notice that
            // stands in for it, if the budget is full too, is kept the same way.
            Err(
                refused @ (EnqueueError::QueueFull { .. } | EnqueueError::PendingBytesFull { .. }),
            ) => {
                store_pending(tx, id, content, &budget_notice(next, reason))?;
                Err(refused)
            }
            Err(refused) => Err(refused),
        },
    };
    Ok(Settled {
        state: next,
        response,
    })
}

/// Whether an earlier reply to the same destination is still waiting for the outbox.
fn held_behind(tx: &Transaction<'_>, row: &Row, id: &ExecutionId) -> Result<bool, ExecutionError> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM executions WHERE pending_reply IS NOT NULL \
             AND provider_instance = ?1 AND conversation_id = ?2 AND id <> ?3 LIMIT 1",
            params![
                row.instance.as_str(),
                row.conversation.as_str(),
                id.to_string()
            ],
            |found| found.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// The notice kept in place of a reply when the pending budget has no room for it.
fn budget_notice(state: ExecutionState, reason: Option<&str>) -> Markdown {
    omission(
        state,
        reason,
        "too many replies are waiting to be delivered",
    )
}

/// Keeps a reply for a later retry. The budget counts bytes. Past it, `notice` is kept
/// in the reply's place, so the outcome is still reported.
fn store_pending(
    tx: &Transaction<'_>,
    id: &ExecutionId,
    content: &Markdown,
    notice: &Markdown,
) -> Result<(), ExecutionError> {
    let stored: i64 = tx.query_row(
        "SELECT COALESCE(SUM(length(CAST(pending_reply AS BLOB))), 0) FROM executions",
        [],
        |row| row.get(0),
    )?;
    let len = i64::try_from(content.as_str().len()).unwrap_or(i64::MAX);
    let text = if stored.saturating_add(len) <= MAX_PENDING_BYTES {
        content.as_str()
    } else {
        notice.as_str()
    };
    tx.execute(
        "UPDATE executions SET pending_reply = ?1 WHERE id = ?2",
        params![text, id.to_string()],
    )?;
    Ok(())
}

fn retry_pending_in(
    tx: &Transaction<'_>,
    id: &ExecutionId,
    now_ms: i64,
) -> Result<NotificationId, ExecutionError> {
    let row = load(tx, id)?;
    let pending: Option<String> = tx.query_row(
        "SELECT pending_reply FROM executions WHERE id = ?1",
        [id.to_string()],
        |row| row.get(0),
    )?;
    let content = pending.ok_or(ExecutionError::NoPendingReply)?;
    // A reply stored before the size check existed can be larger than the outbox takes.
    // It is replaced by its notice, so that its destination is not held forever.
    let content = if content.len() > MAX_NOTIFICATION_BYTES_USIZE {
        omission(
            row.state,
            None,
            &format!(
                "it is {} bytes, larger than Detachd can send",
                content.len()
            ),
        )
    } else {
        Markdown::new(content).map_err(ExecutionError::Corrupt)?
    };
    let queued = outbox::enqueue_solicited_in(
        tx,
        &NewNotification {
            session: &row.session,
            instance: &row.instance,
            conversation: &row.conversation,
            content: &content,
        },
        now_ms,
    )
    .map_err(|error| match error {
        EnqueueError::Sqlite(error) => ExecutionError::Sqlite(error),
        other => ExecutionError::Outbox(other),
    })?;
    tx.execute(
        "UPDATE executions SET pending_reply = NULL WHERE id = ?1",
        [id.to_string()],
    )?;
    Ok(queued)
}

/// Reads a run and checks that `next` is a valid move from its current state.
fn advance(
    tx: &Transaction<'_>,
    id: &ExecutionId,
    next: ExecutionState,
) -> Result<(), ExecutionError> {
    load(tx, id)?.state.transition(next)?;
    Ok(())
}

fn load(tx: &Transaction<'_>, id: &ExecutionId) -> Result<Row, ExecutionError> {
    let found = tx
        .query_row(
            "SELECT state, session_id, provider_instance, conversation_id \
             FROM executions WHERE id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((state, session, instance, conversation)) = found else {
        return Err(ExecutionError::NotFound);
    };
    Ok(Row {
        state: state.parse().map_err(ExecutionError::Corrupt)?,
        session: session.parse().map_err(ExecutionError::Corrupt)?,
        instance: ProviderInstanceId::new(instance).map_err(ExecutionError::Corrupt)?,
        conversation: ConversationId::new(conversation).map_err(ExecutionError::Corrupt)?,
    })
}

fn stale_unless(changed: bool) -> Result<(), ExecutionError> {
    if changed {
        Ok(())
    } else {
        Err(ExecutionError::Stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        adapters::persistence::{
            outbox::EnqueueError,
            turns::{Queueing, TurnRecord},
        },
        domain::{
            AbsolutePath, AgentKind, MessageId, NativeSession, NativeSessionId, Project,
            ProjectName, Session,
        },
        messaging::{Content, Inbound, Received, Update},
    };

    const NOW: i64 = 1_000;

    fn database() -> (tempfile::TempDir, Database, ProjectId, SessionId) {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("detachd.db")).unwrap();
        let project = Project {
            id: ProjectId::random(),
            name: ProjectName::new("app").unwrap(),
            path: AbsolutePath::new("/w/app").unwrap(),
            enabled: true,
        };
        db.add_project(&project).unwrap();
        let session = session(&mut db, &project.id, "n1");
        (dir, db, project.id, session)
    }

    fn session(db: &mut Database, project: &ProjectId, native: &str) -> SessionId {
        let session = Session {
            id: SessionId::random(),
            project_id: *project,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new(native).unwrap(),
            },
            working_dir: AbsolutePath::new("/w/app").unwrap(),
        };
        db.record_session(&session).unwrap();
        session.id
    }

    /// Queues a prompt for `session` through the routing path: the message replies to
    /// an anchor message that the session owns, as a session's outbound message would.
    fn accept(db: &mut Database, session: &SessionId, message: &str, update: i64) -> ExecutionId {
        let instance = ProviderInstanceId::new("telegram:test#1").unwrap();
        let anchor = format!("anchor-{session}");
        db.connection()
            .execute(
                "INSERT OR IGNORE INTO message_mappings \
                 (provider_instance, conversation_id, message_id, session_id) \
                 VALUES (?1, '42', ?2, ?3)",
                rusqlite::params![instance.as_str(), anchor, session.to_string()],
            )
            .unwrap();
        let prompt = Update {
            id: update,
            received: Received::Message(Inbound {
                conversation: ConversationId::new("42").unwrap(),
                message: MessageId::new(message).unwrap(),
                reply_to: Some(MessageId::new(anchor).unwrap()),
                content: Content::Text("do it".to_owned()),
            }),
        };
        db.process_inbound(&instance, &[prompt], NOW).unwrap();
        let id: String = db
            .connection()
            .query_row(
                "SELECT id FROM executions WHERE prompt_message_id = ?1",
                [message],
                |row| row.get(0),
            )
            .expect("the prompt was queued");
        id.parse().unwrap()
    }

    fn claim(db: &mut Database, session: &SessionId) -> ClaimOutcome {
        db.claim_next_execution(session, NOW).unwrap()
    }

    fn claimed_id(db: &mut Database, session: &SessionId) -> ExecutionId {
        match claim(db, session) {
            ClaimOutcome::Claimed(run) => run.id,
            other => panic!("expected a claimed run, got {other:?}"),
        }
    }

    fn identity(pid: u32) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            start_ticks: 77,
            boot_id: "boot".to_owned(),
        }
    }

    fn state_of(db: &Database, id: &ExecutionId) -> String {
        db.connection()
            .query_row(
                "SELECT state FROM executions WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn count(db: &Database, sql: &str) -> i64 {
        db.connection()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_sessions_prompts_run_in_arrival_order_one_at_a_time() {
        let (_dir, mut db, _, session) = database();
        let first = accept(&mut db, &session, "m1", 1);
        let second = accept(&mut db, &session, "m2", 2);

        assert_eq!(claimed_id(&mut db, &session), first);
        assert_eq!(claim(&mut db, &session), ClaimOutcome::Held(Hold::Active));

        db.mark_running(&first, &identity(10)).unwrap();
        let reply = Markdown::new("done").unwrap();
        let settled = db
            .settle_execution(&first, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();
        assert_eq!(settled.state, ExecutionState::Completed);
        assert_eq!(claimed_id(&mut db, &session), second);
    }

    #[test]
    fn independent_sessions_run_concurrently_and_an_active_one_holds_only_itself() {
        let (_dir, mut db, project, first_session) = database();
        let second_session = session(&mut db, &project, "n2");
        let a = accept(&mut db, &first_session, "m1", 1);
        let b = accept(&mut db, &second_session, "m2", 2);

        assert_eq!(claimed_id(&mut db, &first_session), a);
        assert_eq!(claimed_id(&mut db, &second_session), b);
        assert_eq!(
            claim(&mut db, &first_session),
            ClaimOutcome::Held(Hold::Active)
        );
    }

    #[test]
    fn a_run_starts_only_from_a_claim_and_records_its_process_identity() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);

        assert!(matches!(
            db.mark_running(&id, &identity(10)),
            Err(ExecutionError::Transition(_))
        ));

        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();

        assert_eq!(state_of(&db, &id), "running");
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM executions \
                 WHERE child_pid = 10 AND child_start_ticks = 77 AND boot_id = 'boot'"
            ),
            1
        );
    }

    #[test]
    fn a_completed_run_queues_a_solicited_reply_to_the_prompt_destination() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();

        let reply = Markdown::new("answer").unwrap();
        let settled = db
            .settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();

        let queued = settled.response.unwrap().expect("a reply was queued");
        let (kind, instance, conversation, content): (String, String, String, String) = db
            .connection()
            .query_row(
                "SELECT kind, provider_instance, conversation_id, content FROM outbox \
                 WHERE id = ?1 AND state = 'queued'",
                [queued.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(kind, "solicited");
        assert_eq!(instance, "telegram:test#1");
        assert_eq!(conversation, "42");
        assert_eq!(content, "answer");
        assert_eq!(state_of(&db, &id), "completed");
    }

    #[test]
    fn a_muted_destination_still_receives_the_reply_to_a_prompt() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        db.set_notifications_enabled(false).unwrap();

        let reply = Markdown::new("still here").unwrap();
        let settled = db
            .settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();

        assert!(matches!(settled.response, Ok(Some(_))));
        // The prompt's own "Queued" acknowledgment is also solicited, so count the
        // reply by its content.
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM outbox WHERE kind = 'solicited' AND state = 'queued' \
                 AND content = 'still here'"
            ),
            1
        );
    }

    #[test]
    fn a_refused_reply_is_reported_and_the_outcome_is_still_recorded() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();

        let oversized = Markdown::new("a".repeat(2 * 1024 * 1024 + 1)).unwrap();
        let settled = db
            .settle_execution(&id, Outcome::Completed { reply: &oversized }, NOW)
            .unwrap();

        // The outcome is recorded, and the owner gets a short notice in its place.
        assert_eq!(state_of(&db, &id), "completed");
        let notice = settled
            .response
            .expect("the omission is queued")
            .expect("a notice is queued");
        let (content, conversation): (String, String) = db
            .connection()
            .query_row(
                "SELECT content, conversation_id FROM outbox WHERE id = ?1",
                [notice.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(content.contains("was left out"));
        assert!(content.len() < 1000);
        // The notice goes to the run's own destination, not wherever the owner is now.
        let original: String = db
            .connection()
            .query_row(
                "SELECT conversation_id FROM executions WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(conversation, original);
        // The oversized payload itself is not stored in any form.
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM outbox WHERE length(content) > 1000"
            ),
            0
        );
        assert!(db.pending_replies().unwrap().is_empty());
    }

    #[test]
    fn a_repeated_settlement_after_an_ambiguous_commit_queues_nothing_twice() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        let reply = Markdown::new("the answer").unwrap();
        db.settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();
        let queued = count(&db, "SELECT count(*) FROM outbox");

        // The same outcome again, as a retry does when the first commit's acknowledgment
        // was lost. Nothing changes and nothing is queued.
        let again = db
            .settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();
        assert_eq!(again.state, ExecutionState::Completed);
        assert!(matches!(again.response, Ok(None)));
        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), queued);

        // A different outcome for a settled run is still refused.
        assert!(
            db.settle_execution(
                &id,
                Outcome::Failed {
                    reason: "api_error",
                    reply: None,
                },
                NOW,
            )
            .is_err()
        );
    }

    #[test]
    fn an_exhausted_pending_budget_keeps_a_notice_in_place_of_the_reply() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        // An earlier reply to the same destination already fills the pending budget, so
        // this reply has to wait, and there is no room to keep it.
        let earlier = accept(&mut db, &session, "m2", 2);
        let filler = "x".repeat(usize::try_from(MAX_PENDING_BYTES).unwrap());
        db.connection()
            .execute(
                "UPDATE executions SET pending_reply = ?1 WHERE id = ?2",
                params![filler, earlier.to_string()],
            )
            .unwrap();

        let reply = Markdown::new("a reply that cannot be kept").unwrap();
        let settled = db
            .settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();

        // The outcome is recorded, and the owner is told the reply was left out.
        assert_eq!(state_of(&db, &id), "completed");
        assert!(matches!(settled.response, Ok(None)));
        let kept: Option<String> = db
            .connection()
            .query_row(
                "SELECT pending_reply FROM executions WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let kept = kept.expect("a notice is kept in the reply's place");
        assert!(kept.contains("too many replies"));
        assert!(kept.contains("ended as completed"));
        assert!(!kept.contains("a reply that cannot be kept"));
    }

    #[test]
    fn a_reply_refused_for_a_full_queue_is_kept_and_queued_once_there_is_room() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        let instance = ProviderInstanceId::new("telegram:test#1").unwrap();
        let conversation = ConversationId::new("42").unwrap();
        let filler = Markdown::new("filler").unwrap();
        // The prompt's own acknowledgment already holds one pending slot.
        let pending = count(
            &db,
            "SELECT count(*) FROM outbox WHERE state IN ('queued', 'sending')",
        );
        for _ in pending..500 {
            db.enqueue(
                &NewNotification {
                    session: &session,
                    instance: &instance,
                    conversation: &conversation,
                    content: &filler,
                },
                NOW,
            )
            .unwrap();
        }

        let reply = Markdown::new("the answer").unwrap();
        let settled = db
            .settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();

        assert!(matches!(
            settled.response,
            Err(EnqueueError::QueueFull { .. })
        ));
        assert_eq!(state_of(&db, &id), "completed");
        let pending: Vec<ExecutionId> = db
            .pending_replies()
            .unwrap()
            .into_iter()
            .map(|pending| pending.id)
            .collect();
        assert_eq!(pending, vec![id]);

        db.connection()
            .execute("UPDATE outbox SET state = 'delivered'", [])
            .unwrap();
        db.retry_pending_reply(&id, NOW).unwrap();

        let sql = format!(
            "SELECT count(*) FROM outbox WHERE kind = 'solicited' AND state = 'queued' \
             AND content = 'the answer' AND conversation_id = '42' AND session_id = \
             (SELECT session_id FROM executions WHERE id = '{id}')"
        );
        assert_eq!(count(&db, &sql), 1);
        assert!(db.pending_replies().unwrap().is_empty());
        assert!(matches!(
            db.retry_pending_reply(&id, NOW),
            Err(ExecutionError::NoPendingReply)
        ));
    }

    #[test]
    fn a_repeated_settlement_is_idempotent_and_a_claimed_run_cannot_complete() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        let reply = Markdown::new("done").unwrap();
        claimed_id(&mut db, &session);

        assert!(matches!(
            db.settle_execution(&id, Outcome::Completed { reply: &reply }, NOW),
            Err(ExecutionError::Transition(_))
        ));

        db.mark_running(&id, &identity(10)).unwrap();
        db.settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();
        let before = count(&db, "SELECT count(*) FROM outbox");
        db.settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();
        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), before);
    }

    #[test]
    fn cancelling_a_queued_run_is_immediate_and_a_claimed_run_is_only_asked_to_stop() {
        let (_dir, mut db, _, session) = database();
        let a = accept(&mut db, &session, "m1", 1);
        let b = accept(&mut db, &session, "m2", 2);

        assert!(db.cancel_queued(&a, NOW).unwrap());
        assert!(!db.cancel_queued(&a, NOW).unwrap());
        assert_eq!(claimed_id(&mut db, &session), b);

        assert!(!db.cancel_queued(&b, NOW).unwrap());
        assert!(db.request_cancel(&b).unwrap());
        assert_eq!(state_of(&db, &b), "claimed");
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM executions WHERE cancel_requested = 1"
            ),
            1
        );
    }

    #[test]
    fn disabling_a_project_cancels_queued_runs_and_lets_the_running_one_finish() {
        let (_dir, mut db, _, session) = database();
        let running = accept(&mut db, &session, "m1", 1);
        let queued = accept(&mut db, &session, "m2", 2);
        claimed_id(&mut db, &session);
        db.mark_running(&running, &identity(10)).unwrap();

        db.set_project_enabled(&ProjectName::new("app").unwrap(), false)
            .unwrap();

        assert_eq!(state_of(&db, &running), "running");
        assert_eq!(state_of(&db, &queued), "cancelled");
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM executions WHERE reason = 'project_disabled'"
            ),
            1
        );
        let reply = Markdown::new("finished").unwrap();
        let settled = db
            .settle_execution(&running, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();
        assert!(matches!(settled.response, Ok(Some(_))));
    }

    #[test]
    fn an_uncertain_run_blocks_its_session_until_the_owner_resolves_it() {
        let (_dir, mut db, _, session) = database();
        let a = accept(&mut db, &session, "m1", 1);
        let b = accept(&mut db, &session, "m2", 2);
        claimed_id(&mut db, &session);

        assert_eq!(db.recover_interrupted(NOW).unwrap(), 1);
        assert_eq!(state_of(&db, &a), "uncertain");
        assert_eq!(
            claim(&mut db, &session),
            ClaimOutcome::Held(Hold::Uncertain)
        );

        db.resolve_uncertain(&a, Resolution::Completed, NOW)
            .unwrap();
        assert_eq!(state_of(&db, &a), "completed");
        assert_eq!(claimed_id(&mut db, &session), b);
    }

    #[test]
    fn only_an_uncertain_run_can_be_resolved() {
        let (_dir, mut db, _, session) = database();
        let a = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);

        assert!(matches!(
            db.resolve_uncertain(&a, Resolution::Failed, NOW),
            Err(ExecutionError::Stale)
        ));
        assert_eq!(state_of(&db, &a), "claimed");
    }

    #[test]
    fn recovery_marks_only_claimed_and_running_runs_uncertain() {
        let (_dir, mut db, _, session) = database();
        let a = accept(&mut db, &session, "m1", 1);
        let b = accept(&mut db, &session, "m2", 2);
        claimed_id(&mut db, &session);

        assert_eq!(db.recover_interrupted(NOW).unwrap(), 1);
        assert_eq!(state_of(&db, &a), "uncertain");
        assert_eq!(state_of(&db, &b), "queued");
    }

    fn nonce_of(db: &Database, id: &ExecutionId) -> String {
        db.connection()
            .query_row(
                "SELECT nonce FROM executions WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn native_started(db: &Database, session: &SessionId) -> i64 {
        db.connection()
            .query_row(
                "SELECT native_started FROM sessions WHERE id = ?1",
                [session.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn managed_turn(native: &str, nonce: Option<String>) -> TurnRecord {
        use super::super::turns::{Notice, Route};
        use crate::{completion::OwnedBody, domain::NativeSessionId, messaging::Destination};
        TurnRecord {
            agent: AgentKind::Claude,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new(native).unwrap(),
            },
            start_dir: AbsolutePath::new("/w/app").unwrap(),
            current_dir: AbsolutePath::new("/w/app").unwrap(),
            notice: Some(Notice {
                route: Route::Bound(Destination {
                    instance: ProviderInstanceId::new("telegram:test#1").unwrap(),
                    conversation: ConversationId::new("42").unwrap(),
                }),
                body: OwnedBody::Text("done".to_owned()),
                background_tasks: 0,
            }),
            execution_nonce: nonce,
            now_ms: NOW,
        }
    }

    #[test]
    fn a_claim_names_the_native_session_and_resumes_only_one_that_exists() {
        let (_dir, mut db, _, session) = database();
        let first = accept(&mut db, &session, "m1", 1);
        let run = match claim(&mut db, &session) {
            ClaimOutcome::Claimed(run) => run,
            other => panic!("expected a claim, got {other:?}"),
        };
        assert_eq!(run.native.as_str(), "n1");
        assert_eq!(run.working_dir.as_path(), std::path::Path::new("/w/app"));
        assert!(!run.resume);

        // A run that never started proves nothing about the native session.
        db.mark_running(&first, &identity(10)).unwrap();
        db.settle_execution(
            &first,
            Outcome::Failed {
                reason: "not_started",
                reply: None,
            },
            NOW,
        )
        .unwrap();
        assert_eq!(native_started(&db, &session), 0);

        let second = accept(&mut db, &session, "m2", 2);
        claimed_id(&mut db, &session);
        db.mark_running(&second, &identity(11)).unwrap();
        let reply = Markdown::new("done").unwrap();
        db.settle_execution(&second, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();
        assert_eq!(native_started(&db, &session), 1);

        accept(&mut db, &session, "m3", 3);
        match claim(&mut db, &session) {
            ClaimOutcome::Claimed(run) => assert!(run.resume),
            other => panic!("expected a claim, got {other:?}"),
        }
    }

    #[test]
    fn a_result_reported_as_an_api_error_or_a_denial_proves_the_session_exists() {
        for reason in [REASON_API_ERROR, REASON_PERMISSION_DENIED] {
            let (_dir, mut db, _, session) = database();
            let id = accept(&mut db, &session, "m1", 1);
            claimed_id(&mut db, &session);
            db.mark_running(&id, &identity(10)).unwrap();
            db.settle_execution(
                &id,
                Outcome::Failed {
                    reason,
                    reply: None,
                },
                NOW,
            )
            .unwrap();
            assert_eq!(native_started(&db, &session), 1, "{reason}");
        }
    }

    #[test]
    fn a_turn_of_a_live_managed_run_is_recorded_but_queues_no_notification() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        let nonce = nonce_of(&db, &id);
        claimed_id(&mut db, &session);

        let managed = db
            .record_turn(managed_turn("n1", Some(nonce.clone())))
            .unwrap();
        assert!(managed.recorded);
        assert_eq!(managed.queueing, Some(Queueing::Managed));
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM outbox WHERE kind = 'unsolicited'"
            ),
            0
        );

        // The same nonce for another native session is an ordinary turn.
        let other = db
            .record_turn(managed_turn("n2", Some(nonce.clone())))
            .unwrap();
        assert_ne!(other.queueing, Some(Queueing::Managed));
        // A wrong nonce is an ordinary turn too.
        let wrong = db
            .record_turn(managed_turn("n1", Some("not-the-nonce".to_owned())))
            .unwrap();
        assert_ne!(wrong.queueing, Some(Queueing::Managed));
    }

    #[test]
    fn a_settled_run_no_longer_suppresses_its_turn() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        let nonce = nonce_of(&db, &id);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        let reply = Markdown::new("done").unwrap();
        db.settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();

        let turn = db.record_turn(managed_turn("n1", Some(nonce))).unwrap();
        assert_ne!(turn.queueing, Some(Queueing::Managed));
    }

    #[test]
    fn a_refusal_from_claude_code_corrects_the_native_session_marker_either_way() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        db.connection()
            .execute("UPDATE sessions SET native_started = 0", [])
            .unwrap();
        db.settle_execution(
            &id,
            Outcome::Failed {
                reason: REASON_SESSION_EXISTS,
                reply: None,
            },
            NOW,
        )
        .unwrap();
        assert_eq!(native_started(&db, &session), 1);

        let next = accept(&mut db, &session, "m2", 2);
        claimed_id(&mut db, &session);
        db.mark_running(&next, &identity(11)).unwrap();
        db.settle_execution(
            &next,
            Outcome::Failed {
                reason: REASON_SESSION_MISSING,
                reply: None,
            },
            NOW,
        )
        .unwrap();
        assert_eq!(native_started(&db, &session), 0);
    }

    #[test]
    fn a_reply_waits_behind_an_earlier_pending_reply_to_the_same_destination() {
        let (_dir, mut db, _, session) = database();
        let first = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&first, &identity(10)).unwrap();
        let instance = ProviderInstanceId::new("telegram:test#1").unwrap();
        let conversation = ConversationId::new("42").unwrap();
        let filler = Markdown::new("filler").unwrap();
        let pending = count(
            &db,
            "SELECT count(*) FROM outbox WHERE state IN ('queued', 'sending')",
        );
        for _ in pending..500 {
            db.enqueue(
                &NewNotification {
                    session: &session,
                    instance: &instance,
                    conversation: &conversation,
                    content: &filler,
                },
                NOW,
            )
            .unwrap();
        }
        let answer = Markdown::new("first answer").unwrap();
        db.settle_execution(&first, Outcome::Completed { reply: &answer }, NOW)
            .unwrap();

        // A later prompt gets room in the outbox, but its reply still waits behind
        // the earlier one, which has not been queued yet.
        db.connection()
            .execute("UPDATE outbox SET state = 'delivered'", [])
            .unwrap();
        let second = accept(&mut db, &session, "m2", 2);
        claimed_id(&mut db, &session);
        db.mark_running(&second, &identity(11)).unwrap();
        let later = Markdown::new("second answer").unwrap();
        let settled = db
            .settle_execution(&second, Outcome::Completed { reply: &later }, NOW)
            .unwrap();
        assert!(matches!(settled.response, Ok(None)));
        let order: Vec<ExecutionId> = db
            .pending_replies()
            .unwrap()
            .into_iter()
            .map(|pending| pending.id)
            .collect();
        assert_eq!(order, vec![first, second]);

        db.retry_pending_reply(&first, NOW).unwrap();
        db.retry_pending_reply(&second, NOW).unwrap();
        assert!(db.pending_replies().unwrap().is_empty());
    }

    #[test]
    fn queued_sessions_are_listed_oldest_first_and_only_when_free() {
        let (_dir, mut db, project, first) = database();
        let second = session(&mut db, &project, "n2");
        accept(&mut db, &first, "m1", 1);
        accept(&mut db, &second, "m2", 2);
        assert_eq!(db.sessions_with_queued().unwrap(), vec![first, second]);

        let run = claimed_id(&mut db, &first);
        assert_eq!(db.sessions_with_queued().unwrap(), vec![second]);
        assert!(db.request_cancel(&run).unwrap());
        assert_eq!(db.cancel_requests().unwrap(), vec![run]);

        let target = db.session_target(&second).unwrap();
        assert_eq!(target.0.as_str(), "n2");
        assert_eq!(target.1.as_path(), std::path::Path::new("/w/app"));
    }

    #[test]
    fn an_interrupted_run_keeps_its_recorded_identity_and_tells_the_owner() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        let nonce = nonce_of(&db, &id);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();

        let interrupted = db.interrupted_runs().unwrap();
        assert_eq!(
            interrupted,
            vec![Interrupted {
                id,
                nonce,
                identity: Some(identity(10)),
            }]
        );

        assert_eq!(db.recover_interrupted(NOW).unwrap(), 1);
        assert_eq!(state_of(&db, &id), "uncertain");
        assert!(db.interrupted_runs().unwrap().is_empty());
        // The session stays held: an uncertain run is never replayed.
        assert!(db.sessions_with_queued().unwrap().is_empty());
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM outbox WHERE kind = 'solicited' AND content LIKE 'Detachd stopped%'"
            ),
            1
        );
    }

    #[test]
    fn an_oversized_reply_with_a_full_queue_is_kept_as_its_notice_for_a_retry() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        let instance = ProviderInstanceId::new("telegram:test#1").unwrap();
        let conversation = ConversationId::new("42").unwrap();
        let filler = Markdown::new("filler").unwrap();
        let pending = count(
            &db,
            "SELECT count(*) FROM outbox WHERE state IN ('queued', 'sending')",
        );
        for _ in pending..500 {
            db.enqueue(
                &NewNotification {
                    session: &session,
                    instance: &instance,
                    conversation: &conversation,
                    content: &filler,
                },
                NOW,
            )
            .unwrap();
        }

        let oversized = Markdown::new("a".repeat(2 * 1024 * 1024 + 1)).unwrap();
        let settled = db
            .settle_execution(&id, Outcome::Completed { reply: &oversized }, NOW)
            .unwrap();

        // The notice cannot be queued yet, so it waits in place of the reply.
        assert!(matches!(
            settled.response,
            Err(EnqueueError::QueueFull { .. })
        ));
        let kept: Option<String> = db
            .connection()
            .query_row(
                "SELECT pending_reply FROM executions WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        let kept = kept.expect("the notice is kept");
        assert!(kept.contains("was left out"));
        assert!(kept.len() < 1000);
        assert!(db.pending_replies().unwrap().iter().any(|p| p.id == id));
    }

    #[test]
    fn an_oversized_reply_held_behind_another_is_replaced_before_it_is_kept() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        let earlier = accept(&mut db, &session, "m2", 2);
        db.connection()
            .execute(
                "UPDATE executions SET pending_reply = 'earlier' WHERE id = ?1",
                [earlier.to_string()],
            )
            .unwrap();

        let oversized = Markdown::new("b".repeat(2 * 1024 * 1024 + 1)).unwrap();
        db.settle_execution(&id, Outcome::Completed { reply: &oversized }, NOW)
            .unwrap();

        let kept: String = db
            .connection()
            .query_row(
                "SELECT pending_reply FROM executions WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        // The notice is kept, not the payload, so a retry can always send it.
        assert!(kept.contains("was left out"));
        assert!(kept.len() < 1000);
    }

    #[test]
    fn the_pending_budget_counts_bytes_not_characters() {
        let (_dir, mut db, _, session) = database();
        let id = accept(&mut db, &session, "m1", 1);
        claimed_id(&mut db, &session);
        db.mark_running(&id, &identity(10)).unwrap();
        let earlier = accept(&mut db, &session, "m2", 2);
        // Two bytes per character: half as many characters as the budget has bytes.
        let filler = "é".repeat(usize::try_from(MAX_PENDING_BYTES).unwrap() / 2);
        db.connection()
            .execute(
                "UPDATE executions SET pending_reply = ?1 WHERE id = ?2",
                params![filler, earlier.to_string()],
            )
            .unwrap();

        let reply = Markdown::new("a short reply").unwrap();
        db.settle_execution(&id, Outcome::Completed { reply: &reply }, NOW)
            .unwrap();

        // The budget is full in bytes, so the reply is replaced, not kept.
        let kept: String = db
            .connection()
            .query_row(
                "SELECT pending_reply FROM executions WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(kept.contains("too many replies"));
    }
}
