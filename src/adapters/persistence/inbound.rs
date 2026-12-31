//! Inbound messages: routing and durable acceptance, one transaction per batch.
//!
//! A batch is routed and recorded together. If the transaction fails, none of it
//! is kept and the poller does not confirm it, so the provider delivers it again.
//! Acceptance is idempotent by the scoped message identity (provider instance,
//! conversation and message id). Update ids are only audit keys: a provider may
//! reuse one for a new message, so an id never decides that a message is old.
//!
//! Replies bound to a session are queued in the outbox in the same transaction.
//! Replies that belong to no session, such as help or an unknown reference, cannot
//! be queued there, and they are returned as [`Direct`] for the poller to send.

use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use rusqlite::{OptionalExtension, Transaction, params};
use uuid::Uuid;

use super::{
    Database,
    executions::ExecutionError,
    outbox::{self, EnqueueError, NewNotification},
    sessions::upsert_session,
};
use crate::{
    domain::{
        AbsolutePath, AgentKind, Command, ConversationId, ExecutionId, MAX_LISTED_PROJECTS,
        MAX_PROMPT_BYTES, MessageId, NativeSession, NativeSessionId, ProjectId, ProjectName,
        ProviderInstanceId, Reply, Session, SessionId, parse_command,
    },
    messaging::{Content, Inbound, Markdown, Received, Update},
};

/// Most prompts one session may have waiting. shortcut: a fixed bound per session,
/// upgrade to a configured limit when the scheduler exists.
const MAX_QUEUED_PER_SESSION: i64 = 20;
/// Most prompts waiting in all sessions together. shortcut: a fixed bound, upgrade
/// to a configured global limit with the scheduler.
const MAX_QUEUED_PROMPTS: i64 = 200;
/// Most prompt bytes waiting in all sessions together.
const MAX_QUEUED_PROMPT_BYTES: i64 = 4 * 1024 * 1024;
/// Audit records kept. Older ones are removed after each batch. Routing never reads
/// them, since acceptance is keyed by message identity. shortcut: a fixed count,
/// upgrade to an age-based retention policy with the rest of the retention work.
const KEEP_UPDATE_RECORDS: i64 = 10_000;

/// A reply that belongs to no session, or could not be queued for one. The poller
/// sends it straight to the conversation, after the batch is committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Direct {
    pub conversation: ConversationId,
    pub reply: Reply,
}

/// What one update did: how it is recorded, and any reply that must be sent
/// directly.
struct Handled {
    disposition: &'static str,
    reason: Option<&'static str>,
    execution: Option<ExecutionId>,
    direct: Option<Reply>,
}

impl Handled {
    fn ignored(reason: &'static str, direct: Option<Reply>) -> Self {
        Self {
            disposition: "ignored",
            reason: Some(reason),
            execution: None,
            direct,
        }
    }

    fn unauthorized() -> Self {
        Self {
            disposition: "unauthorized",
            reason: Some("unauthorized"),
            execution: None,
            direct: None,
        }
    }

    fn duplicate(execution: ExecutionId) -> Self {
        Self {
            disposition: "duplicate",
            reason: None,
            execution: Some(execution),
            direct: None,
        }
    }

    fn accepted(execution: ExecutionId, direct: Option<Reply>) -> Self {
        Self {
            disposition: "accepted",
            reason: None,
            execution: Some(execution),
            direct,
        }
    }
}

/// Why a prompt was not queued for lack of room.
enum Admission {
    Session,
    Queue,
}

impl Database {
    /// Routes and records `updates` in one transaction, and returns the replies
    /// that must be sent directly. Either every update is recorded with its effect,
    /// or none is.
    pub(crate) fn process_inbound(
        &mut self,
        instance: &ProviderInstanceId,
        updates: &[Update],
        now_ms: i64,
    ) -> Result<Vec<Direct>, ExecutionError> {
        self.immediate(|tx| process_in(tx, instance, updates, now_ms))
    }
}

fn process_in(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    updates: &[Update],
    now_ms: i64,
) -> Result<Vec<Direct>, ExecutionError> {
    let mut direct = Vec::new();
    for update in updates {
        let handled = match &update.received {
            Received::Unauthorized => Handled::unauthorized(),
            Received::Ignored(reason) => Handled::ignored(reason, None),
            Received::Message(inbound) => route(tx, instance, inbound, now_ms)?,
        };
        insert_update(
            tx,
            instance,
            update.id,
            handled.disposition,
            handled.reason,
            handled.execution.map(|id| id.to_string()),
            now_ms,
        )?;
        if let (Received::Message(inbound), Some(reply)) = (&update.received, handled.direct) {
            direct.push(Direct {
                conversation: inbound.conversation.clone(),
                reply,
            });
        }
    }
    tx.execute(
        "DELETE FROM inbound_updates \
         WHERE sequence <= (SELECT max(sequence) FROM inbound_updates) - ?1",
        [KEEP_UPDATE_RECORDS],
    )?;
    Ok(direct)
}

/// Decides what one message means. Duplicates come first, so a redelivered command
/// does not run twice. Commands and unsupported content are answered without
/// touching any session.
fn route(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    inbound: &Inbound,
    now_ms: i64,
) -> Result<Handled, ExecutionError> {
    if let Some(execution) = execution_for_message(tx, instance, inbound)? {
        return Ok(Handled::duplicate(execution));
    }
    if message_mapped(tx, instance, inbound)? {
        return Ok(Handled::ignored("message_already_mapped", None));
    }
    let Content::Text(text) = &inbound.content else {
        return Ok(Handled::ignored("unsupported", Some(Reply::Unsupported)));
    };
    if text.len() > MAX_PROMPT_BYTES {
        return Ok(Handled::ignored("too_long", Some(Reply::TooLong)));
    }
    match parse_command(text) {
        Some(Command::Help) => Ok(Handled::ignored("help", Some(Reply::Help))),
        Some(Command::Projects) => {
            let (listed, omitted) = list_projects(tx)?;
            Ok(Handled::ignored(
                "projects",
                Some(Reply::Projects { listed, omitted }),
            ))
        }
        Some(Command::NewUsage) => Ok(Handled::ignored("new_usage", Some(Reply::NewUsage))),
        Some(Command::Unknown) => Ok(Handled::ignored(
            "unknown_command",
            Some(Reply::UnknownCommand),
        )),
        Some(Command::New { project, prompt }) => {
            start_session(tx, instance, inbound, project, prompt, now_ms)
        }
        None => route_reply(tx, instance, inbound, text, now_ms),
    }
}

/// A plain message routes only by the message it replies to, by its exact scoped
/// identity. Without such a message, nothing is guessed.
fn route_reply(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    inbound: &Inbound,
    prompt: &str,
    now_ms: i64,
) -> Result<Handled, ExecutionError> {
    let Some(target) = &inbound.reply_to else {
        return Ok(Handled::ignored("no_reference", Some(Reply::NoReference)));
    };
    let Some(session) = session_of_message(tx, instance, &inbound.conversation, target)? else {
        return Ok(Handled::ignored(
            "unknown_reference",
            Some(Reply::UnknownReference),
        ));
    };
    accept_into_session(tx, instance, inbound, &session, prompt, false, now_ms)
}

/// `/new PROJECT PROMPT`: starts a session in an enabled project, with a native id
/// generated and stored now, and queues the prompt as its first.
fn start_session(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    inbound: &Inbound,
    project_name: &str,
    prompt: &str,
    now_ms: i64,
) -> Result<Handled, ExecutionError> {
    let Ok(name) = ProjectName::new(project_name) else {
        return Ok(Handled::ignored(
            "unknown_project",
            Some(Reply::UnknownProject),
        ));
    };
    let Some(project) = project_by_name(tx, &name)? else {
        return Ok(Handled::ignored(
            "unknown_project",
            Some(Reply::UnknownProject),
        ));
    };
    if !project.enabled {
        return Ok(Handled::ignored(
            "project_disabled",
            Some(Reply::ProjectDisabled {
                project: project.name,
            }),
        ));
    }
    // Checked before the session exists, so a refusal leaves no empty session.
    if admission(tx, None, prompt.len())?.is_some() {
        return Ok(Handled::ignored("queue_full", Some(Reply::QueueFull)));
    }
    let session = Session {
        id: SessionId::random(),
        project_id: project.id,
        native: NativeSession {
            agent: AgentKind::Claude,
            id: NativeSessionId::new(Uuid::new_v4().to_string())
                .map_err(ExecutionError::Corrupt)?,
        },
        working_dir: project.path,
    };
    let (stored, _) = upsert_session(tx, &session).map_err(ExecutionError::Store)?;
    accept_into_session(tx, instance, inbound, &stored, prompt, true, now_ms)
}

/// Queues `prompt` for `session`, unless the session's project is disabled or
/// there is no room. Every outcome is answered in the session, except that a
/// refused acknowledgement falls back to a direct reply.
fn accept_into_session(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    inbound: &Inbound,
    session: &SessionId,
    prompt: &str,
    opening: bool,
    now_ms: i64,
) -> Result<Handled, ExecutionError> {
    let (project, enabled) = session_project(tx, session)?;
    if !enabled {
        let direct = answer(
            tx,
            instance,
            &inbound.conversation,
            session,
            Reply::ProjectDisabled { project },
            now_ms,
        )?;
        return Ok(Handled::ignored("project_disabled", direct));
    }
    let refusal = match admission(tx, Some(session), prompt.len())? {
        Some(Admission::Session) => (
            "session_queue_full",
            Reply::SessionFull {
                project: project.clone(),
            },
        ),
        Some(Admission::Queue) => ("queue_full", Reply::QueueFull),
        None => {
            let ahead = active_in_session(tx, session)?;
            let execution = insert_prompt(tx, instance, inbound, session, prompt, now_ms)?;
            let reply = if opening {
                Reply::Started { project }
            } else {
                Reply::Queued { project, ahead }
            };
            let direct = answer(tx, instance, &inbound.conversation, session, reply, now_ms)?;
            return Ok(Handled::accepted(execution, direct));
        }
    };
    let direct = answer(
        tx,
        instance,
        &inbound.conversation,
        session,
        refusal.1,
        now_ms,
    )?;
    Ok(Handled::ignored(refusal.0, direct))
}

/// Queues a reply in the session's outbox, bound to the conversation it answers.
/// If the outbox has no room, the reply is returned for a direct send, so that it
/// is not lost. The outcome that caused it is already recorded either way.
fn answer(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    conversation: &ConversationId,
    session: &SessionId,
    reply: Reply,
    now_ms: i64,
) -> Result<Option<Reply>, ExecutionError> {
    let content = Markdown::new(reply.text()).map_err(ExecutionError::Corrupt)?;
    let queued = outbox::enqueue_solicited_in(
        tx,
        &NewNotification {
            session,
            instance,
            conversation,
            content: &content,
        },
        now_ms,
    );
    match queued {
        Ok(_) => Ok(None),
        Err(EnqueueError::Sqlite(error)) => Err(error.into()),
        Err(refused) => {
            tracing::warn!(
                error = %refused,
                "a reply could not be queued for its session; it is sent directly"
            );
            Ok(Some(reply))
        }
    }
}

/// Which limit a new prompt would exceed, if any. `session` is `None` for a session
/// that does not exist yet, which can only be limited by the whole queue.
fn admission(
    tx: &Transaction<'_>,
    session: Option<&SessionId>,
    bytes: usize,
) -> Result<Option<Admission>, ExecutionError> {
    if let Some(session) = session {
        let queued: i64 = tx.query_row(
            "SELECT count(*) FROM executions WHERE session_id = ?1 AND state = 'queued'",
            [session.to_string()],
            |row| row.get(0),
        )?;
        if queued >= MAX_QUEUED_PER_SESSION {
            return Ok(Some(Admission::Session));
        }
    }
    let (queued, queued_bytes): (i64, i64) = tx.query_row(
        "SELECT count(*), COALESCE(SUM(length(CAST(prompt AS BLOB))), 0) \
         FROM executions WHERE state = 'queued'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
    if queued >= MAX_QUEUED_PROMPTS || queued_bytes.saturating_add(bytes) > MAX_QUEUED_PROMPT_BYTES
    {
        return Ok(Some(Admission::Queue));
    }
    Ok(None)
}

fn insert_prompt(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    inbound: &Inbound,
    session: &SessionId,
    prompt: &str,
    now_ms: i64,
) -> Result<ExecutionId, ExecutionError> {
    let id = ExecutionId::random();
    // The nonce is a second random identifier, so it reveals nothing about the id.
    let nonce = ExecutionId::random().to_string();
    let session_text = session.to_string();
    tx.execute(
        "INSERT INTO executions (id, session_id, project_id, provider_instance, \
         conversation_id, prompt_message_id, prompt, nonce, created_ms) \
         VALUES (?1, ?2, (SELECT project_id FROM sessions WHERE id = ?2), ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id.to_string(),
            session_text,
            instance.as_str(),
            inbound.conversation.as_str(),
            inbound.message.as_str(),
            prompt,
            nonce,
            now_ms
        ],
    )?;
    tx.execute(
        "INSERT INTO message_mappings (provider_instance, conversation_id, message_id, session_id) \
         VALUES (?1, ?2, ?3, ?4)",
        params![
            instance.as_str(),
            inbound.conversation.as_str(),
            inbound.message.as_str(),
            session_text
        ],
    )?;
    Ok(id)
}

/// The execution a message was accepted as, if it was.
fn execution_for_message(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    inbound: &Inbound,
) -> Result<Option<ExecutionId>, ExecutionError> {
    let stored: Option<String> = tx
        .query_row(
            "SELECT id FROM executions \
             WHERE provider_instance = ?1 AND conversation_id = ?2 AND prompt_message_id = ?3",
            params![
                instance.as_str(),
                inbound.conversation.as_str(),
                inbound.message.as_str()
            ],
            |row| row.get(0),
        )
        .optional()?;
    stored
        .map(|id| id.parse::<ExecutionId>().map_err(ExecutionError::Corrupt))
        .transpose()
}

fn message_mapped(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    inbound: &Inbound,
) -> Result<bool, ExecutionError> {
    Ok(tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM message_mappings \
         WHERE provider_instance = ?1 AND conversation_id = ?2 AND message_id = ?3)",
        params![
            instance.as_str(),
            inbound.conversation.as_str(),
            inbound.message.as_str()
        ],
        |row| row.get(0),
    )?)
}

fn session_of_message(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    conversation: &ConversationId,
    message: &MessageId,
) -> Result<Option<SessionId>, ExecutionError> {
    let stored: Option<String> = tx
        .query_row(
            "SELECT session_id FROM message_mappings \
             WHERE provider_instance = ?1 AND conversation_id = ?2 AND message_id = ?3",
            params![instance.as_str(), conversation.as_str(), message.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    stored
        .map(|id| id.parse::<SessionId>().map_err(ExecutionError::Corrupt))
        .transpose()
}

/// A session's project name and whether the project is enabled.
fn session_project(
    tx: &Transaction<'_>,
    session: &SessionId,
) -> Result<(String, bool), ExecutionError> {
    let row: Option<(String, i64)> = tx
        .query_row(
            "SELECT p.name, p.enabled FROM sessions AS s \
             JOIN projects AS p ON p.id = s.project_id WHERE s.id = ?1",
            [session.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (name, enabled) = row.ok_or(ExecutionError::NotFound)?;
    Ok((name, enabled == 1))
}

fn active_in_session(tx: &Transaction<'_>, session: &SessionId) -> Result<i64, ExecutionError> {
    Ok(tx.query_row(
        "SELECT count(*) FROM executions WHERE session_id = ?1 \
         AND state IN ('queued', 'claimed', 'running', 'uncertain')",
        [session.to_string()],
        |row| row.get(0),
    )?)
}

/// A project as routing needs it.
struct ProjectRow {
    id: ProjectId,
    name: String,
    path: AbsolutePath,
    enabled: bool,
}

fn project_by_name(
    tx: &Transaction<'_>,
    name: &ProjectName,
) -> Result<Option<ProjectRow>, ExecutionError> {
    let row: Option<(String, String, Vec<u8>, i64)> = tx
        .query_row(
            "SELECT id, name, path, enabled FROM projects WHERE name = ?1",
            [name.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((id, name, path, enabled)) = row else {
        return Ok(None);
    };
    Ok(Some(ProjectRow {
        id: id.parse::<ProjectId>().map_err(ExecutionError::Corrupt)?,
        name,
        path: AbsolutePath::new(OsString::from_vec(path)).map_err(ExecutionError::Corrupt)?,
        enabled: enabled == 1,
    }))
}

/// The registered projects by name, at most `MAX_LISTED_PROJECTS`, and how many
/// were left out.
fn list_projects(tx: &Transaction<'_>) -> Result<(Vec<(String, bool)>, usize), ExecutionError> {
    let total: i64 = tx.query_row("SELECT count(*) FROM projects", [], |row| row.get(0))?;
    let limit = i64::try_from(MAX_LISTED_PROJECTS).unwrap_or(i64::MAX);
    let mut statement =
        tx.prepare("SELECT name, enabled FROM projects ORDER BY name COLLATE NOCASE LIMIT ?1")?;
    let listed = statement
        .query_map([limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? == 1))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let omitted = usize::try_from(total)
        .unwrap_or(0)
        .saturating_sub(listed.len());
    Ok((listed, omitted))
}

fn insert_update(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    update_id: i64,
    disposition: &str,
    reason: Option<&str>,
    execution: Option<String>,
    now_ms: i64,
) -> Result<(), ExecutionError> {
    tx.execute(
        "INSERT INTO inbound_updates \
         (provider_instance, update_id, disposition, reason, execution_id, received_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            instance.as_str(),
            update_id,
            disposition,
            reason,
            execution,
            now_ms
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adapters::persistence::NewNotification as Queued, domain::Project};

    const NOW: i64 = 1_000;
    const CONVERSATION: &str = "42";

    fn instance() -> ProviderInstanceId {
        ProviderInstanceId::new("telegram:test#1").unwrap()
    }

    fn database() -> (tempfile::TempDir, Database, SessionId) {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("detachd.db")).unwrap();
        let session = register(&mut db, "app", "/w/app", "n1");
        (dir, db, session)
    }

    /// Registers an enabled project and one session in it.
    fn register(db: &mut Database, name: &str, path: &str, native: &str) -> SessionId {
        let project = Project {
            id: ProjectId::random(),
            name: ProjectName::new(name).unwrap(),
            path: AbsolutePath::new(path).unwrap(),
            enabled: true,
        };
        db.add_project(&project).unwrap();
        let session = Session {
            id: SessionId::random(),
            project_id: project.id,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new(native).unwrap(),
            },
            working_dir: AbsolutePath::new(path).unwrap(),
        };
        db.record_session(&session).unwrap();
        session.id
    }

    /// An owner's text message `message`, optionally replying to `reply_to`.
    fn text(update: i64, message: &str, reply_to: Option<&str>, body: &str) -> Update {
        Update {
            id: update,
            received: Received::Message(Inbound {
                conversation: ConversationId::new(CONVERSATION).unwrap(),
                message: MessageId::new(message).unwrap(),
                reply_to: reply_to.map(|id| MessageId::new(id).unwrap()),
                content: Content::Text(body.to_owned()),
            }),
        }
    }

    fn process(db: &mut Database, updates: &[Update]) -> Vec<Direct> {
        db.process_inbound(&instance(), updates, NOW).unwrap()
    }

    /// Makes `message` in the owner's chat a message of `session`, as an outbound
    /// notification's mapping would.
    fn map(db: &Database, provider: &str, message: &str, session: &SessionId) {
        db.connection()
            .execute(
                "INSERT INTO message_mappings (provider_instance, conversation_id, message_id, session_id) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![provider, CONVERSATION, message, session.to_string()],
            )
            .unwrap();
    }

    fn count(db: &Database, sql: &str) -> i64 {
        db.connection()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    fn outbox_texts(db: &Database) -> Vec<String> {
        let mut statement = db
            .connection()
            .prepare("SELECT content FROM outbox ORDER BY sequence")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap()
    }

    /// The most recent audit record for `update`. Update ids may repeat, so the
    /// newest record is the one a test is about.
    fn update_row(db: &Database, update: i64) -> (String, Option<String>, Option<String>) {
        db.connection()
            .query_row(
                "SELECT disposition, reason, execution_id FROM inbound_updates \
                 WHERE update_id = ?1 ORDER BY sequence DESC LIMIT 1",
                [update],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    fn queued_ack(project: &str, ahead: i64) -> String {
        Reply::Queued {
            project: project.to_owned(),
            ahead,
        }
        .text()
    }

    #[test]
    fn a_reply_to_a_session_message_queues_the_prompt_and_acknowledges_it_in_that_session() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);

        let direct = process(&mut db, &[text(1, "101", Some("100"), "do it")]);

        assert!(direct.is_empty());
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM executions WHERE state = 'queued'"
            ),
            1
        );
        assert_eq!(update_row(&db, 1).0, "accepted");
        assert_eq!(outbox_texts(&db), vec![queued_ack("app", 0)]);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM outbox WHERE kind = 'solicited' \
                 AND session_id = (SELECT session_id FROM executions)"
            ),
            1
        );
    }

    #[test]
    fn a_redelivered_prompt_is_a_duplicate_and_creates_nothing() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        process(&mut db, &[text(1, "101", Some("100"), "do it")]);

        let direct = process(&mut db, &[text(1, "101", Some("100"), "do it")]);

        assert!(direct.is_empty());
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 1);
        assert_eq!(update_row(&db, 1).0, "duplicate");
    }

    #[test]
    fn a_reused_update_id_does_not_discard_a_new_prompt() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        process(&mut db, &[text(7, "101", Some("100"), "first")]);

        process(&mut db, &[text(7, "102", Some("100"), "second")]);

        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 2);
    }

    #[test]
    fn an_unauthorized_update_is_recorded_without_content_and_not_answered() {
        let (_dir, mut db, _) = database();
        let update = Update {
            id: 3,
            received: Received::Unauthorized,
        };

        let direct = process(&mut db, &[update]);

        assert!(direct.is_empty());
        assert_eq!(
            update_row(&db, 3),
            (
                "unauthorized".to_owned(),
                Some("unauthorized".to_owned()),
                None
            )
        );
        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn an_edited_or_malformed_update_keeps_only_its_reason() {
        let (_dir, mut db, _) = database();
        let edit = Update {
            id: 4,
            received: Received::Ignored("not a new message"),
        };

        let direct = process(&mut db, &[edit]);

        assert!(direct.is_empty());
        assert_eq!(
            update_row(&db, 4),
            (
                "ignored".to_owned(),
                Some("not a new message".to_owned()),
                None
            )
        );
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn an_unsupported_message_is_answered_directly_and_never_queued() {
        let (_dir, mut db, _) = database();
        let photo = Update {
            id: 5,
            received: Received::Message(Inbound {
                conversation: ConversationId::new(CONVERSATION).unwrap(),
                message: MessageId::new("200").unwrap(),
                reply_to: None,
                content: Content::Other,
            }),
        };

        let direct = process(&mut db, &[photo]);

        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].reply, Reply::Unsupported);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn a_plain_message_without_a_reply_is_not_guessed_into_a_session() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);

        let direct = process(&mut db, &[text(6, "201", None, "do it")]);

        assert_eq!(direct[0].reply, Reply::NoReference);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn a_reply_to_an_unmapped_message_is_refused_even_with_one_session_present() {
        let (_dir, mut db, _) = database();

        let direct = process(&mut db, &[text(8, "202", Some("999"), "do it")]);

        assert_eq!(direct[0].reply, Reply::UnknownReference);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn a_mapping_from_another_provider_instance_never_routes_a_reply() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:other#1", "100", &session);

        let direct = process(&mut db, &[text(9, "203", Some("100"), "do it")]);

        assert_eq!(direct[0].reply, Reply::UnknownReference);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn a_disabled_project_refuses_the_prompt_and_says_so_in_its_session() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        db.set_project_enabled(&ProjectName::new("app").unwrap(), false)
            .unwrap();

        let direct = process(&mut db, &[text(10, "204", Some("100"), "do it")]);

        assert!(direct.is_empty());
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
        assert_eq!(update_row(&db, 10).1, Some("project_disabled".to_owned()));
        assert_eq!(
            outbox_texts(&db),
            vec![
                Reply::ProjectDisabled {
                    project: "app".to_owned()
                }
                .text()
            ]
        );
    }

    #[test]
    fn new_starts_a_session_with_a_stored_native_id_and_queues_its_first_prompt() {
        let (_dir, mut db, _) = database();

        let direct = process(&mut db, &[text(11, "300", None, "/new app Fix the tests")]);

        assert!(direct.is_empty());
        assert_eq!(count(&db, "SELECT count(*) FROM sessions"), 2);
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM executions WHERE state = 'queued'"
            ),
            1
        );
        let native: String = db
            .connection()
            .query_row(
                "SELECT native_session_id FROM sessions WHERE native_session_id != 'n1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(Uuid::parse_str(&native).is_ok(), "{native}");
        let prompt: String = db
            .connection()
            .query_row("SELECT prompt FROM executions", [], |row| row.get(0))
            .unwrap();
        assert_eq!(prompt, "Fix the tests");
        assert_eq!(
            outbox_texts(&db),
            vec![
                Reply::Started {
                    project: "app".to_owned()
                }
                .text()
            ]
        );
    }

    #[test]
    fn new_for_an_unknown_or_disabled_project_creates_no_session() {
        let (_dir, mut db, _) = database();

        let unknown = process(&mut db, &[text(12, "301", None, "/new nope hi")]);
        db.set_project_enabled(&ProjectName::new("app").unwrap(), false)
            .unwrap();
        let disabled = process(&mut db, &[text(13, "302", None, "/new app hi")]);

        assert_eq!(unknown[0].reply, Reply::UnknownProject);
        assert_eq!(
            disabled[0].reply,
            Reply::ProjectDisabled {
                project: "app".to_owned()
            }
        );
        assert_eq!(count(&db, "SELECT count(*) FROM sessions"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn a_redelivered_new_command_starts_one_session_only() {
        let (_dir, mut db, _) = database();
        let command = text(14, "303", None, "/new app once");
        process(&mut db, std::slice::from_ref(&command));

        let direct = process(&mut db, &[command]);

        assert!(direct.is_empty());
        assert_eq!(count(&db, "SELECT count(*) FROM sessions"), 2);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 1);
        assert_eq!(
            count(&db, "SELECT count(*) FROM outbox"),
            1,
            "the redelivery adds no second acknowledgment"
        );
        assert_eq!(update_row(&db, 14).0, "duplicate");
    }

    #[test]
    fn help_projects_and_unknown_commands_are_answered_without_touching_sessions() {
        let (_dir, mut db, _) = database();

        let direct = process(
            &mut db,
            &[
                text(15, "400", None, "/help"),
                text(16, "401", None, "/projects"),
                text(17, "402", None, "/frobnicate"),
                text(18, "403", None, "/new app"),
            ],
        );

        assert_eq!(
            direct.iter().map(|d| d.reply.clone()).collect::<Vec<_>>(),
            vec![
                Reply::Help,
                Reply::Projects {
                    listed: vec![("app".to_owned(), true)],
                    omitted: 0,
                },
                Reply::UnknownCommand,
                Reply::NewUsage,
            ]
        );
        assert!(
            direct
                .iter()
                .all(|d| d.conversation.as_str() == CONVERSATION)
        );
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn a_prompt_over_the_limit_is_refused_before_anything_is_stored() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        let long = "x".repeat(MAX_PROMPT_BYTES + 1);

        let direct = process(&mut db, &[text(19, "500", Some("100"), &long)]);

        assert_eq!(direct[0].reply, Reply::TooLong);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn a_session_with_its_queue_full_refuses_the_next_prompt_and_says_so() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        let batch: Vec<Update> = (0..MAX_QUEUED_PER_SESSION)
            .map(|i| text(100 + i, &format!("{}", 1000 + i), Some("100"), "queued"))
            .collect();
        process(&mut db, &batch);

        process(&mut db, &[text(999, "2000", Some("100"), "one too many")]);

        assert_eq!(
            count(&db, "SELECT count(*) FROM executions"),
            MAX_QUEUED_PER_SESSION
        );
        assert_eq!(
            update_row(&db, 999).1,
            Some("session_queue_full".to_owned())
        );
        assert_eq!(
            outbox_texts(&db).last().unwrap(),
            &Reply::SessionFull {
                project: "app".to_owned()
            }
            .text()
        );
    }

    #[test]
    fn the_whole_queue_refuses_a_prompt_when_its_bytes_are_full() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        process(&mut db, &[text(20, "600", Some("100"), "seed")]);
        let full = "p".repeat(usize::try_from(MAX_QUEUED_PROMPT_BYTES).unwrap());
        db.connection()
            .execute("UPDATE executions SET prompt = ?1", [full])
            .unwrap();

        process(&mut db, &[text(21, "601", Some("100"), "more")]);

        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 1);
        assert_eq!(update_row(&db, 21).1, Some("queue_full".to_owned()));
    }

    #[test]
    fn a_prompt_is_queued_even_when_its_acknowledgement_has_no_room_and_is_sent_directly() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        let conversation = ConversationId::new(CONVERSATION).unwrap();
        for i in 0..500 {
            db.enqueue(
                &Queued {
                    session: &session,
                    instance: &instance(),
                    conversation: &conversation,
                    content: &Markdown::new(format!("filler {i}")).unwrap(),
                },
                NOW,
            )
            .unwrap();
        }

        let direct = process(&mut db, &[text(22, "700", Some("100"), "do it")]);

        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM executions WHERE state = 'queued'"
            ),
            1
        );
        assert_eq!(direct.len(), 1);
        assert_eq!(
            direct[0].reply,
            Reply::Queued {
                project: "app".to_owned(),
                ahead: 0
            }
        );
    }

    #[test]
    fn a_failed_batch_keeps_none_of_its_updates() {
        let (_dir, mut db, session) = database();
        map(&db, "telegram:test#1", "100", &session);
        // A negative update id is refused by the audit table, so the whole batch fails.
        let poisoned = Update {
            id: -1,
            received: Received::Ignored("not a new message"),
        };

        let result = db.process_inbound(
            &instance(),
            &[text(23, "800", Some("100"), "kept?"), poisoned],
            NOW,
        );

        assert!(result.is_err());
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM inbound_updates"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM outbox"), 0);
    }

    #[test]
    fn audit_records_are_bounded_after_each_batch() {
        let (_dir, mut db, _) = database();
        let batch: Vec<Update> = (0..KEEP_UPDATE_RECORDS + 5)
            .map(|i| Update {
                id: i,
                received: Received::Unauthorized,
            })
            .collect();

        process(&mut db, &batch);

        assert_eq!(
            count(&db, "SELECT count(*) FROM inbound_updates"),
            KEEP_UPDATE_RECORDS
        );
    }

    #[test]
    fn the_same_update_id_from_two_provider_instances_is_recorded_twice() {
        let (_dir, mut db, _) = database();
        let other = ProviderInstanceId::new("telegram:other#1").unwrap();
        let update = Update {
            id: 30,
            received: Received::Unauthorized,
        };

        db.process_inbound(&instance(), std::slice::from_ref(&update), NOW)
            .unwrap();
        db.process_inbound(&other, std::slice::from_ref(&update), NOW)
            .unwrap();

        assert_eq!(count(&db, "SELECT count(*) FROM inbound_updates"), 2);
    }
}
