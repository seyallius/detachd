//! Storage of agent sessions.

use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

use rusqlite::{Connection, TransactionBehavior, params};

use super::{Database, StoreError};
use crate::domain::{
    AbsolutePath, NativeSession, NativeSessionId, ProjectName, Session, SessionId,
};

/// A recorded session, with the name of the project it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredSession {
    pub id: SessionId,
    pub project: ProjectName,
    pub native: NativeSession,
    pub working_dir: AbsolutePath,
}

impl Database {
    /// Records `session`. A session already known by its agent and native id
    /// keeps its internal id and moves to the given project and directory.
    /// Returns true if it was new.
    #[cfg(test)]
    pub(crate) fn record_session(&mut self, session: &Session) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (_, new) = upsert_session(&tx, session)?;
        tx.commit()?;
        Ok(new)
    }

    /// The `limit` most recently discovered sessions, newest first, and how
    /// many there are altogether.
    pub(crate) fn newest_sessions(
        &self,
        limit: u32,
    ) -> Result<(Vec<StoredSession>, u64), StoreError> {
        let total: i64 = self
            .conn
            .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))?;
        let mut statement = self.conn.prepare(
            "SELECT s.id, p.name, s.agent, s.native_session_id, s.working_dir \
             FROM sessions AS s JOIN projects AS p ON p.id = s.project_id \
             ORDER BY s.created_at DESC, s.rowid DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        let sessions = rows
            .map(|row| {
                let (id, project, agent, native_id, working_dir) = row?;
                let corrupt = StoreError::Corrupt;
                Ok(StoredSession {
                    id: id.parse().map_err(corrupt)?,
                    project: ProjectName::new(project).map_err(corrupt)?,
                    native: NativeSession {
                        agent: agent.parse().map_err(corrupt)?,
                        id: NativeSessionId::new(native_id).map_err(corrupt)?,
                    },
                    working_dir: AbsolutePath::new(OsString::from_vec(working_dir))
                        .map_err(corrupt)?,
                })
            })
            .collect::<Result<_, StoreError>>()?;
        // `count(*)` is never negative.
        Ok((sessions, total.unsigned_abs()))
    }
}

/// Records `session` inside the caller's transaction. A session already known by
/// its agent and native id keeps its stored id and moves to the given project and
/// directory. Returns the id the session is stored under, and whether it is new.
///
/// The stored id is what later rows must refer to: a fresh id for a known session
/// has no row behind it.
pub(crate) fn upsert_session(
    conn: &Connection,
    session: &Session,
) -> Result<(SessionId, bool), StoreError> {
    let stored: String = conn.query_row(
        "INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (agent, native_session_id) DO UPDATE \
         SET project_id = excluded.project_id, working_dir = excluded.working_dir \
         RETURNING id",
        params![
            session.id.to_string(),
            session.project_id.to_string(),
            session.native.agent.as_str(),
            session.native.id.as_str(),
            session.working_dir.as_path().as_os_str().as_bytes()
        ],
        |row| row.get(0),
    )?;
    let stored: SessionId = stored.parse().map_err(StoreError::Corrupt)?;
    let new = stored == session.id;
    Ok((stored, new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AgentKind, Project, ProjectId};

    fn database() -> (tempfile::TempDir, Database, Project) {
        let dir = tempfile::tempdir().unwrap();
        let mut database = Database::open(&dir.path().join("detachd.db")).unwrap();
        let project = Project {
            id: ProjectId::random(),
            name: ProjectName::new("app").unwrap(),
            path: AbsolutePath::new("/w/app").unwrap(),
            enabled: true,
        };
        database.add_project(&project).unwrap();
        (dir, database, project)
    }

    fn session(project: &Project, native_id: &str, working_dir: &str) -> Session {
        Session {
            id: SessionId::random(),
            project_id: project.id,
            native: NativeSession {
                agent: AgentKind::Claude,
                id: NativeSessionId::new(native_id).unwrap(),
            },
            working_dir: AbsolutePath::new(working_dir).unwrap(),
        }
    }

    #[test]
    fn repeating_a_session_keeps_its_identity_and_follows_its_directory() {
        let (_dir, mut database, project) = database();
        let first = session(&project, "n1", "/w/app");
        let again = session(&project, "n1", "/w/app/sub");

        assert!(database.record_session(&first).unwrap());
        assert!(!database.record_session(&again).unwrap());

        let (stored, total) = database.newest_sessions(10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(stored[0].id, first.id);
        assert_eq!(stored[0].working_dir, again.working_dir);
        assert_eq!(stored[0].project, project.name);
    }

    #[test]
    fn a_known_session_reports_the_id_it_is_stored_under() {
        let (_dir, mut database, project) = database();
        let first = session(&project, "n1", "/w/app");
        let again = session(&project, "n1", "/w/app/sub");

        let (stored, new) = database
            .immediate(|tx| upsert_session(tx, &first))
            .unwrap();
        assert_eq!((stored, new), (first.id, true));

        // A fresh random id must not be what a later notification refers to.
        let (stored, new) = database
            .immediate(|tx| upsert_session(tx, &again))
            .unwrap();
        assert_eq!((stored, new), (first.id, false));
    }

    #[test]
    fn lists_the_newest_up_to_the_limit_and_counts_them_all() {
        let (_dir, mut database, project) = database();
        for native_id in ["n1", "n2", "n3"] {
            let session = session(&project, native_id, "/w/app");
            database.record_session(&session).unwrap();
        }

        let (stored, total) = database.newest_sessions(2).unwrap();

        let ids: Vec<_> = stored.iter().map(|s| s.native.id.as_str()).collect();
        assert_eq!(ids, ["n3", "n2"]);
        assert_eq!(total, 3);
    }
}
