//! Recording a completed turn: authorization, the session and its notification,
//! in one transaction.
//!
//! Authorization, the preferences and the session write all read and write the
//! same snapshot, so no change can slip between the check and the write. An
//! expected refusal to queue leaves the session recorded. Only a database error
//! rolls the whole turn back. Nothing here touches the filesystem or the network:
//! the caller resolves directories and the destination beforehand.

use rusqlite::{OptionalExtension, Transaction, params};

use super::{
    Database, StoreError,
    outbox::{EnqueueError, NewNotification, enqueue_in},
    preferences::muted_in,
    projects::projects_in,
    sessions::upsert_session,
};
use crate::{
    completion::{self, Omission, OwnedBody},
    domain::{
        AbsolutePath, Access, AgentKind, DomainError, NativeSession, NativeSessionId,
        NotificationId, Project, Session, SessionId, access,
    },
    messaging::{Destination, Markdown},
};

/// Where a turn's notification goes, decided before the transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Route {
    /// Messaging is not configured. Nothing is queued, and that is ordinary.
    NotConfigured,
    /// Messaging is configured, but its credentials cannot name a destination.
    CredentialsUnavailable,
    /// Queued for this destination, which was bound from the configuration.
    Bound(Destination),
}

/// The notification a turn asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Notice {
    pub route: Route,
    pub body: OwnedBody,
    pub background_tasks: u32,
}

/// A completed turn to record. Owned, so that it can cross to the database thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnRecord {
    pub agent: AgentKind,
    pub native: NativeSession,
    /// Where the session started. The project is decided by this directory.
    pub start_dir: AbsolutePath,
    /// Where the agent is now. A disabled project here hides the turn.
    pub current_dir: AbsolutePath,
    /// `None` records the session only.
    pub notice: Option<Notice>,
    /// The marker of the managed execution that ran this turn, if any. Suppresses
    /// the notification only when it matches a live execution of this session.
    pub execution_nonce: Option<String>,
    pub now_ms: i64,
}

/// What became of a turn's notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Queueing {
    Queued,
    /// Queued as a notice in place of `bytes` of reply text that was left out.
    QueuedOmitted {
        bytes: u64,
    },
    /// Muted globally or for the project. Expected.
    Muted,
    NotConfigured,
    CredentialsUnavailable,
    /// The turn is outside an enabled project, or its project has been disabled.
    NotAuthorized,
    /// Refused by the queue's limits. The session is still recorded.
    Refused(String),
    /// The turn belongs to a live managed execution of this session, which reports
    /// its own outcome. Nothing is queued for the turn.
    Managed,
}

/// The result of recording a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnRecorded {
    /// Whether the turn was for an enabled project, and so its session is recorded.
    pub recorded: bool,
    /// `None` when the turn asked for no notification.
    pub queueing: Option<Queueing>,
}

impl Database {
    /// Records a completed turn: its session, and the notification it asks for.
    /// Everything commits together, except that an expected refusal to queue
    /// does not undo the session.
    pub(crate) fn record_turn(&mut self, turn: TurnRecord) -> Result<TurnRecorded, StoreError> {
        self.immediate(|tx| record_in(tx, turn))
    }
}

fn record_in(tx: &Transaction<'_>, turn: TurnRecord) -> Result<TurnRecorded, StoreError> {
    let TurnRecord {
        agent,
        native,
        start_dir,
        current_dir,
        notice,
        execution_nonce,
        now_ms,
    } = turn;
    let wants_notice = notice.is_some();
    let refused = || TurnRecorded {
        recorded: false,
        queueing: wants_notice.then_some(Queueing::NotAuthorized),
    };

    let projects = projects_in(tx)?;
    // The current directory is checked too, so that a session cannot report from
    // inside a disabled project. Nothing is written for such a turn.
    if let Access::Disabled(_) = access(projects.clone(), &current_dir) {
        return Ok(refused());
    }
    let Access::Allowed(project) = access(projects, &start_dir) else {
        return Ok(refused());
    };

    let session = Session {
        id: SessionId::random(),
        project_id: project.id,
        native,
        working_dir: start_dir,
    };
    let (stored, new) = upsert_session(tx, &session)?;
    if new {
        tracing::info!(project = %project.name, "discovered a session");
    }
    // A turn reported by Claude Code proves that the native session exists.
    tx.execute(
        "UPDATE sessions SET native_started = 1 WHERE id = ?1",
        [stored.to_string()],
    )?;

    let managed = match execution_nonce {
        Some(nonce) => managed_run(tx, &nonce, &stored, &session.native.id)?,
        None => false,
    };
    let queueing = match notice {
        None => None,
        Some(_) if managed => Some(Queueing::Managed),
        Some(notice) => Some(queue(tx, &project, &stored, agent, notice, now_ms)?),
    };
    Ok(TurnRecorded {
        recorded: true,
        queueing,
    })
}

/// Whether `nonce` is the marker of a claimed or running execution of exactly this
/// session, under the same native session id. A nested Claude Code run inside a
/// managed one has its own session id, so it does not match.
fn managed_run(
    tx: &Transaction<'_>,
    nonce: &str,
    session: &SessionId,
    native: &NativeSessionId,
) -> rusqlite::Result<bool> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM executions AS e JOIN sessions AS s ON s.id = e.session_id \
             WHERE e.nonce = ?1 AND e.state IN ('claimed', 'running') \
             AND s.id = ?2 AND s.native_session_id = ?3 AND e.project_id = s.project_id",
            params![nonce, session.to_string(), native.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Decides and queues one turn's notification, inside the caller's transaction.
fn queue(
    tx: &Transaction<'_>,
    project: &Project,
    session: &SessionId,
    agent: AgentKind,
    notice: Notice,
    now_ms: i64,
) -> Result<Queueing, StoreError> {
    let Notice {
        route,
        body,
        background_tasks,
    } = notice;
    if matches!(route, Route::NotConfigured) {
        return Ok(Queueing::NotConfigured);
    }
    // Checked before the credentials, so that a muted project stays quiet whatever
    // the token file holds.
    if muted_in(tx, &project.id)? {
        return Ok(Queueing::Muted);
    }
    let Route::Bound(destination) = route else {
        return Ok(Queueing::CredentialsUnavailable);
    };

    let original = body.bytes();
    let omitted = matches!(body, OwnedBody::Omitted { .. });
    let content = match compose(agent, project, session, background_tasks, &body) {
        Ok(content) => content,
        Err(error) => return Ok(Queueing::Refused(error.to_string())),
    };

    match enqueue(tx, session, &destination, &content, now_ms) {
        Ok(_) if omitted => Ok(Queueing::QueuedOmitted { bytes: original }),
        Ok(_) => Ok(Queueing::Queued),
        // Too large for one notification: queue a notice in its place, so the
        // owner learns that the reply exists and how large it was.
        Err(EnqueueError::TooLarge { .. }) => {
            let omission = OwnedBody::Omitted {
                bytes: original,
                reason: Omission::TooLargeToQueue,
            };
            let notice = match compose(agent, project, session, background_tasks, &omission) {
                Ok(notice) => notice,
                Err(error) => return Ok(Queueing::Refused(error.to_string())),
            };
            match enqueue(tx, session, &destination, &notice, now_ms) {
                Ok(_) => Ok(Queueing::QueuedOmitted { bytes: original }),
                Err(error) => refusal(error),
            }
        }
        Err(EnqueueError::Muted) => Ok(Queueing::Muted),
        Err(EnqueueError::ProjectDisabled) => Ok(Queueing::NotAuthorized),
        Err(error) => refusal(error),
    }
}

fn compose(
    agent: AgentKind,
    project: &Project,
    session: &SessionId,
    background_tasks: u32,
    body: &OwnedBody,
) -> Result<Markdown, DomainError> {
    completion::compose(
        agent,
        &project.name,
        session,
        background_tasks,
        body.as_body(),
    )
}

fn enqueue(
    tx: &Transaction<'_>,
    session: &SessionId,
    destination: &Destination,
    content: &Markdown,
    now_ms: i64,
) -> Result<NotificationId, EnqueueError> {
    enqueue_in(
        tx,
        &NewNotification {
            session,
            instance: &destination.instance,
            conversation: &destination.conversation,
            content,
        },
        now_ms,
    )
}

/// Maps a refusal to its outcome. Only a database error is not a refusal: it
/// propagates, and the whole turn rolls back.
fn refusal(error: EnqueueError) -> Result<Queueing, StoreError> {
    match error {
        EnqueueError::Sqlite(error) => Err(StoreError::Sqlite(error)),
        other => Ok(Queueing::Refused(other.to_string())),
    }
}
