//! Inbound updates: durable acceptance of prompts, and a record of every other
//! update that was examined.
//!
//! An update is recorded in the same transaction as the work it caused. The poller
//! confirms an update only after this commit, so an update is never confirmed
//! before its effect is stored. Duplicates are recognised by the scoped update id,
//! and a prompt by its scoped message identity. Update ids are not assumed to
//! increase, or to be unique across provider instances.

use rusqlite::{OptionalExtension, Transaction, params};

use super::{Database, executions::ExecutionError};
use crate::domain::{ConversationId, ExecutionId, MessageId, ProviderInstanceId, SessionId};

/// A prompt the routing layer has resolved to exactly one session.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NewPrompt<'a> {
    pub update_id: i64,
    pub instance: &'a ProviderInstanceId,
    pub conversation: &'a ConversationId,
    /// The prompt message. Its scoped identity is what makes acceptance idempotent.
    pub message: &'a MessageId,
    pub session: &'a SessionId,
    /// Non-empty text of the prompt.
    pub prompt: &'a str,
}

/// What became of a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Accepted {
    /// Stored as a queued execution. Its update may now be confirmed.
    Queued(ExecutionId),
    /// Already accepted, under this update or an earlier one. Nothing was created.
    Duplicate,
    /// Not accepted. The reason is recorded in place of the prompt.
    Refused(Refusal),
}

/// Why a prompt was not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The session's project is disabled.
    ProjectDisabled,
    /// The session does not exist.
    UnknownSession,
    /// The message already belongs to another session, and is never reassigned.
    MessageAlreadyMapped,
}

/// How an examined update that does not start work is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skip {
    /// Recognised, but nothing to do (for example an edit or a non-text message).
    Ignored,
    /// From someone or somewhere that is not authorized.
    Unauthorized,
}

impl Refusal {
    fn skip(self) -> Skip {
        match self {
            Self::ProjectDisabled | Self::UnknownSession => Skip::Unauthorized,
            Self::MessageAlreadyMapped => Skip::Ignored,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::ProjectDisabled => "project_disabled",
            Self::UnknownSession => "unknown_session",
            Self::MessageAlreadyMapped => "message_already_mapped",
        }
    }
}

impl Skip {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ignored => "ignored",
            Self::Unauthorized => "unauthorized",
        }
    }
}

impl Database {
    /// Accepts a prompt: its execution, the mapping of its message to the session,
    /// and the update record, committed together. Returns the outcome.
    pub(crate) fn accept_prompt(
        &mut self,
        prompt: &NewPrompt<'_>,
        now_ms: i64,
    ) -> Result<Accepted, ExecutionError> {
        self.immediate(|tx| accept_in(tx, prompt, now_ms))
    }

    /// Records an examined update that starts no work. Only the id and the reason are
    /// stored, never the update's contents. A redelivered update is recorded again:
    /// the record is an audit trail, and it creates no work either way.
    pub(crate) fn record_update(
        &mut self,
        instance: &ProviderInstanceId,
        update_id: i64,
        skip: Skip,
        reason: &str,
        now_ms: i64,
    ) -> Result<(), ExecutionError> {
        self.immediate(|tx| -> Result<(), ExecutionError> {
            insert_update(
                tx,
                instance,
                update_id,
                skip.as_str(),
                Some(reason),
                None,
                now_ms,
            )?;
            Ok(())
        })
    }
}

fn accept_in(
    tx: &Transaction<'_>,
    prompt: &NewPrompt<'_>,
    now_ms: i64,
) -> Result<Accepted, ExecutionError> {
    let instance = prompt.instance.as_str();
    let conversation = prompt.conversation.as_str();
    let message = prompt.message.as_str();
    let session = prompt.session.to_string();

    // Identity is the message, not the update id: a provider may reuse an update id
    // for a new message, and that message must still be accepted.
    let existing: Option<String> = tx
        .query_row(
            "SELECT id FROM executions \
             WHERE provider_instance = ?1 AND conversation_id = ?2 AND prompt_message_id = ?3",
            params![instance, conversation, message],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(execution) = existing {
        insert_update(
            tx,
            prompt.instance,
            prompt.update_id,
            "duplicate",
            None,
            Some(execution.as_str()),
            now_ms,
        )?;
        return Ok(Accepted::Duplicate);
    }

    let project: Option<(String, i64)> = tx
        .query_row(
            "SELECT s.project_id, p.enabled FROM sessions AS s \
             JOIN projects AS p ON p.id = s.project_id WHERE s.id = ?1",
            [&session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let refusal = match project {
        None => Some(Refusal::UnknownSession),
        Some((_, 0)) => Some(Refusal::ProjectDisabled),
        Some(_) => None,
    };
    let mapped: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM message_mappings \
             WHERE provider_instance = ?1 AND conversation_id = ?2 AND message_id = ?3)",
        params![instance, conversation, message],
        |row| row.get(0),
    )?;
    let refusal = refusal.or(mapped.then_some(Refusal::MessageAlreadyMapped));
    if let Some(refusal) = refusal {
        insert_update(
            tx,
            prompt.instance,
            prompt.update_id,
            refusal.skip().as_str(),
            Some(refusal.reason()),
            None,
            now_ms,
        )?;
        return Ok(Accepted::Refused(refusal));
    }

    let project: String = match project {
        Some((project, _)) => project,
        None => return Err(ExecutionError::NotFound),
    };
    let id = ExecutionId::random();
    // The nonce is a second random identifier, so it reveals nothing about the id.
    let nonce = ExecutionId::random().to_string();
    tx.execute(
        "INSERT INTO executions (id, session_id, project_id, provider_instance, \
         conversation_id, prompt_message_id, prompt, nonce, created_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id.to_string(),
            session,
            project,
            instance,
            conversation,
            message,
            prompt.prompt,
            nonce,
            now_ms
        ],
    )?;
    tx.execute(
        "INSERT INTO message_mappings (provider_instance, conversation_id, message_id, session_id) \
         VALUES (?1, ?2, ?3, ?4)",
        params![instance, conversation, message, session],
    )?;
    insert_update(
        tx,
        prompt.instance,
        prompt.update_id,
        "accepted",
        None,
        Some(id.to_string().as_str()),
        now_ms,
    )?;
    Ok(Accepted::Queued(id))
}

fn insert_update(
    tx: &Transaction<'_>,
    instance: &ProviderInstanceId,
    update_id: i64,
    disposition: &str,
    reason: Option<&str>,
    execution: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<()> {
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
    use crate::domain::{
        AbsolutePath, AgentKind, NativeSession, NativeSessionId, Project, ProjectId, ProjectName,
        Session,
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

    fn accept(
        db: &mut Database,
        update: i64,
        instance: &str,
        message: &str,
        session: &SessionId,
    ) -> Result<Accepted, ExecutionError> {
        let instance = ProviderInstanceId::new(instance).unwrap();
        let conversation = ConversationId::new("42").unwrap();
        let message = MessageId::new(message).unwrap();
        let prompt = NewPrompt {
            update_id: update,
            instance: &instance,
            conversation: &conversation,
            message: &message,
            session,
            prompt: "hello",
        };
        db.accept_prompt(&prompt, NOW)
    }

    fn count(db: &Database, sql: &str) -> i64 {
        db.connection()
            .query_row(sql, [], |row| row.get(0))
            .unwrap()
    }

    fn update_row(db: &Database, update: i64) -> (String, Option<String>, Option<String>) {
        db.connection()
            .query_row(
                "SELECT disposition, reason, execution_id FROM inbound_updates \
                 WHERE update_id = ?1",
                [update],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    }

    #[test]
    fn accepting_a_prompt_queues_one_execution_and_maps_its_message() {
        let (_dir, mut db, _, session) = database();

        let outcome = accept(&mut db, 1, "telegram:a#1", "m1", &session).unwrap();

        assert!(matches!(outcome, Accepted::Queued(_)));
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM executions WHERE state = 'queued'"
            ),
            1
        );
        assert_eq!(
            count(
                &db,
                "SELECT count(*) FROM message_mappings WHERE message_id = 'm1'"
            ),
            1
        );
        let (disposition, reason, execution) = update_row(&db, 1);
        assert_eq!((disposition.as_str(), reason), ("accepted", None));
        assert!(execution.is_some());
    }

    #[test]
    fn a_redelivered_update_creates_nothing() {
        let (_dir, mut db, _, session) = database();
        accept(&mut db, 1, "telegram:a#1", "m1", &session).unwrap();

        let again = accept(&mut db, 1, "telegram:a#1", "m1", &session).unwrap();

        assert_eq!(again, Accepted::Duplicate);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM inbound_updates"), 2);
    }

    #[test]
    fn a_redelivered_message_under_a_new_update_creates_no_second_execution() {
        let (_dir, mut db, _, session) = database();
        accept(&mut db, 1, "telegram:a#1", "m1", &session).unwrap();

        let again = accept(&mut db, 2, "telegram:a#1", "m1", &session).unwrap();

        assert_eq!(again, Accepted::Duplicate);
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 1);
        let (disposition, _, execution) = update_row(&db, 2);
        assert_eq!(disposition, "duplicate");
        assert!(execution.is_some());
    }

    #[test]
    fn a_reused_update_id_does_not_discard_a_new_prompt() {
        let (_dir, mut db, _, session) = database();
        accept(&mut db, 1, "telegram:a#1", "m1", &session).unwrap();

        let next = accept(&mut db, 1, "telegram:a#1", "m2", &session).unwrap();

        assert!(matches!(next, Accepted::Queued(_)));
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 2);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 2);
    }

    #[test]
    fn a_reused_update_id_after_an_examined_update_does_not_discard_a_new_prompt() {
        let (_dir, mut db, _, session) = database();
        let instance = ProviderInstanceId::new("telegram:test#1").unwrap();
        db.record_update(&instance, 9, Skip::Ignored, "edited_message", NOW)
            .unwrap();

        let next = accept(&mut db, 9, "telegram:test#1", "m3", &session).unwrap();

        assert!(matches!(next, Accepted::Queued(_)));
    }

    #[test]
    fn an_unauthorized_update_keeps_only_its_id_and_reason() {
        let (_dir, mut db, _, session) = database();
        db.set_project_enabled(&ProjectName::new("app").unwrap(), false)
            .unwrap();

        let outcome = accept(&mut db, 1, "telegram:a#1", "m1", &session).unwrap();

        assert_eq!(outcome, Accepted::Refused(Refusal::ProjectDisabled));
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 0);
        let (disposition, reason, execution) = update_row(&db, 1);
        assert_eq!(disposition, "unauthorized");
        assert_eq!(reason.as_deref(), Some("project_disabled"));
        assert_eq!(execution, None);
    }

    #[test]
    fn a_message_mapped_to_another_session_is_never_reassigned() {
        let (_dir, mut db, project, session) = database();
        let other = self::session(&mut db, &project, "n2");
        db.connection()
            .execute(
                "INSERT INTO message_mappings (provider_instance, conversation_id, message_id, \
                 session_id) VALUES ('telegram:a#1', '42', 'm1', ?1)",
                [other.to_string()],
            )
            .unwrap();

        let outcome = accept(&mut db, 1, "telegram:a#1", "m1", &session).unwrap();

        assert_eq!(outcome, Accepted::Refused(Refusal::MessageAlreadyMapped));
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
        assert_eq!(
            count(
                &db,
                &format!("SELECT count(*) FROM message_mappings WHERE session_id = '{other}'")
            ),
            1
        );
        assert_eq!(update_row(&db, 1).0, "ignored");
    }

    #[test]
    fn a_failed_acceptance_commits_nothing() {
        let (_dir, mut db, _, session) = database();
        let instance = ProviderInstanceId::new("telegram:a#1").unwrap();
        let conversation = ConversationId::new("42").unwrap();
        let message = MessageId::new("m1").unwrap();
        let prompt = NewPrompt {
            update_id: 1,
            instance: &instance,
            conversation: &conversation,
            message: &message,
            session: &session,
            prompt: "hello",
        };

        let result: Result<(), ExecutionError> = db.immediate(|tx| {
            accept_in(tx, &prompt, NOW)?;
            Err(ExecutionError::NotFound)
        });

        assert!(result.is_err());
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM message_mappings"), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM inbound_updates"), 0);
    }

    #[test]
    fn an_examined_update_that_starts_no_work_is_recorded_without_content() {
        let (_dir, mut db, _, _) = database();
        let instance = ProviderInstanceId::new("telegram:a#1").unwrap();

        db.record_update(&instance, 7, Skip::Ignored, "edited_message", NOW)
            .unwrap();

        assert_eq!(
            update_row(&db, 7),
            (
                "ignored".to_owned(),
                Some("edited_message".to_owned()),
                None
            )
        );
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 0);
    }

    #[test]
    fn update_ids_are_scoped_by_provider_instance() {
        let (_dir, mut db, _, session) = database();

        let a = accept(&mut db, 5, "telegram:a#1", "m1", &session).unwrap();
        let b = accept(&mut db, 5, "telegram:b#2", "m1", &session).unwrap();

        assert!(matches!(a, Accepted::Queued(_)));
        assert!(matches!(b, Accepted::Queued(_)));
        assert_eq!(count(&db, "SELECT count(*) FROM executions"), 2);
    }
}
