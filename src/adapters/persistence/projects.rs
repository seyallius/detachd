//! Storage of registered projects.

use std::{
    ffi::OsString,
    os::unix::ffi::{OsStrExt, OsStringExt},
};

use rusqlite::{Connection, OptionalExtension, Params, Row, TransactionBehavior, params};

use super::Database;
use crate::domain::{AbsolutePath, DomainError, Project, ProjectName};

/// Failure to read or change stored records.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StoreError {
    #[error("a project named `{0}` already exists; pick a different name")]
    NameTaken(ProjectName),
    #[error("that directory is already registered as `{0}`")]
    PathTaken(ProjectName),
    #[error("no project is named `{0}`")]
    NotFound(ProjectName),
    #[error("project `{0}` has recorded sessions and cannot be removed; disable it instead")]
    HasSessions(ProjectName),
    #[error("a stored record is invalid")]
    Corrupt(#[source] DomainError),
    #[error("database error")]
    Sqlite(#[from] rusqlite::Error),
}

const SELECT: &str = "SELECT id, name, path, enabled FROM projects";

/// All projects, ordered by name, read on `conn`. Within a transaction this is the
/// snapshot that authorization decides on.
pub(crate) fn projects_in(conn: &Connection) -> Result<Vec<Project>, StoreError> {
    let mut statement = conn.prepare(&format!("{SELECT} ORDER BY name"))?;
    let rows = statement.query_map([], columns)?;
    rows.map(|row| parse(row?)).collect()
}

impl Database {
    /// All projects, ordered by name.
    pub(crate) fn projects(&self) -> Result<Vec<Project>, StoreError> {
        projects_in(&self.conn)
    }

    /// The project called `name`, ignoring ASCII case.
    pub(crate) fn project(&self, name: &ProjectName) -> Result<Project, StoreError> {
        by_name(&self.conn, name)
    }

    /// Registers `project`. Both its name (ignoring case) and its path must be
    /// unused.
    pub(crate) fn add_project(&mut self, project: &Project) -> Result<(), StoreError> {
        // Immediate, so the checks still hold when the row is written. The
        // schema's UNIQUE constraints remain the backstop.
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let path = project.path.as_path().as_os_str().as_bytes();
        if let Some(existing) = find(&tx, "path = ?1", [path])? {
            return Err(StoreError::PathTaken(existing.name));
        }
        if find(&tx, "name = ?1", [project.name.as_str()])?.is_some() {
            return Err(StoreError::NameTaken(project.name.clone()));
        }
        tx.execute(
            "INSERT INTO projects (id, name, path, enabled) VALUES (?1, ?2, ?3, ?4)",
            params![
                project.id.to_string(),
                project.name.as_str(),
                path,
                project.enabled
            ],
        )?;
        Ok(tx.commit()?)
    }

    /// Renames a project, keeping its identity. Changing only the case of the
    /// name is allowed.
    pub(crate) fn rename_project(
        &mut self,
        name: &ProjectName,
        new_name: ProjectName,
    ) -> Result<Project, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut project = by_name(&tx, name)?;
        if find(&tx, "name = ?1", [new_name.as_str()])?.is_some_and(|other| other.id != project.id)
        {
            return Err(StoreError::NameTaken(new_name));
        }
        tx.execute(
            "UPDATE projects SET name = ?1 WHERE id = ?2",
            params![new_name.as_str(), project.id.to_string()],
        )?;
        tx.commit()?;
        project.name = new_name;
        Ok(project)
    }

    pub(crate) fn set_project_enabled(
        &mut self,
        name: &ProjectName,
        enabled: bool,
    ) -> Result<Project, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut project = by_name(&tx, name)?;
        tx.execute(
            "UPDATE projects SET enabled = ?1 WHERE id = ?2",
            params![enabled, project.id.to_string()],
        )?;
        if !enabled {
            // Disabling stops the remaining notifications in the same transaction, so
            // no message for the project can be sent after the change is saved.
            super::outbox::discard_for_project(&tx, &project.id)?;
            // Queued runs are cancelled in the same transaction. A running one finishes.
            super::executions::cancel_queued_for_project(&tx, &project.id)?;
        }
        tx.commit()?;
        project.enabled = enabled;
        Ok(project)
    }

    /// Unregisters a project and returns what it was. Refused while sessions
    /// refer to it, so that no history or message routing is destroyed.
    pub(crate) fn remove_project(&mut self, name: &ProjectName) -> Result<Project, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let project = by_name(&tx, name)?;
        let id = project.id.to_string();
        let used: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sessions WHERE project_id = ?1)",
            [&id],
            |row| row.get(0),
        )?;
        if used {
            return Err(StoreError::HasSessions(project.name));
        }
        tx.execute("DELETE FROM projects WHERE id = ?1", [&id])?;
        tx.commit()?;
        Ok(project)
    }
}

type Columns = (String, String, Vec<u8>, bool);

fn columns(row: &Row<'_>) -> rusqlite::Result<Columns> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

/// Validates a stored row: the database is not trusted to hold valid values.
fn parse((id, name, path, enabled): Columns) -> Result<Project, StoreError> {
    let corrupt = StoreError::Corrupt;
    Ok(Project {
        id: id.parse().map_err(corrupt)?,
        name: ProjectName::new(name).map_err(corrupt)?,
        path: AbsolutePath::new(OsString::from_vec(path)).map_err(corrupt)?,
        enabled,
    })
}

fn find(
    conn: &Connection,
    condition: &'static str,
    params: impl Params,
) -> Result<Option<Project>, StoreError> {
    conn.query_row(&format!("{SELECT} WHERE {condition}"), params, columns)
        .optional()?
        .map(parse)
        .transpose()
}

pub(super) fn by_name(conn: &Connection, name: &ProjectName) -> Result<Project, StoreError> {
    // The column's collation makes this comparison ignore case.
    find(conn, "name = ?1", [name.as_str()])?.ok_or_else(|| StoreError::NotFound(name.clone()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::domain::ProjectId;

    fn open(dir: &Path) -> Database {
        Database::open(&dir.join("detachd.db")).unwrap()
    }

    fn name(text: &str) -> ProjectName {
        ProjectName::new(text).unwrap()
    }

    fn project(called: &str, path: impl Into<OsString>) -> Project {
        Project {
            id: ProjectId::random(),
            name: name(called),
            path: AbsolutePath::new(path.into()).unwrap(),
            enabled: true,
        }
    }

    #[test]
    fn projects_survive_reopening_and_are_listed_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let zed = project("zed", "/z");
        // Not UTF-8: must come back byte for byte.
        let odd = project("Alpha", OsString::from_vec(b"/caf\xff".to_vec()));
        {
            let mut db = open(dir.path());
            db.add_project(&zed).unwrap();
            db.add_project(&odd).unwrap();
        }

        assert_eq!(open(dir.path()).projects().unwrap(), [odd, zed]);
    }

    #[test]
    fn names_and_paths_are_unique() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        db.add_project(&project("demo", "/a")).unwrap();

        let same_name = db.add_project(&project("DEMO", "/b"));
        let same_path = db.add_project(&project("other", "/a"));

        assert!(matches!(same_name, Err(StoreError::NameTaken(_))));
        assert!(matches!(same_path, Err(StoreError::PathTaken(taken)) if taken == name("demo")));
        assert_eq!(db.projects().unwrap().len(), 1);
    }

    #[test]
    fn lookup_ignores_case_and_unknown_names_are_reported() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        let demo = project("Demo", "/a");
        db.add_project(&demo).unwrap();

        assert_eq!(db.project(&name("demo")).unwrap(), demo);
        for result in [
            db.project(&name("nope")),
            db.set_project_enabled(&name("nope"), false),
            db.rename_project(&name("nope"), name("x")),
            db.remove_project(&name("nope")),
        ] {
            assert!(matches!(result, Err(StoreError::NotFound(_))));
        }
    }

    #[test]
    fn renaming_keeps_identity_and_refuses_another_projects_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        let demo = project("demo", "/a");
        db.add_project(&demo).unwrap();
        db.add_project(&project("taken", "/b")).unwrap();

        let clash = db.rename_project(&name("demo"), name("Taken"));
        assert!(matches!(clash, Err(StoreError::NameTaken(_))));

        db.rename_project(&name("demo"), name("Demo")).unwrap();
        let renamed = db.rename_project(&name("demo"), name("fresh")).unwrap();

        assert_eq!(renamed.id, demo.id);
        assert_eq!(db.project(&name("fresh")).unwrap(), renamed);
    }

    #[test]
    fn enabling_and_disabling_is_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        db.add_project(&project("demo", "/a")).unwrap();

        db.set_project_enabled(&name("demo"), false).unwrap();
        assert!(!db.project(&name("demo")).unwrap().enabled);
        db.set_project_enabled(&name("demo"), true).unwrap();
        assert!(db.project(&name("demo")).unwrap().enabled);
    }

    #[test]
    fn a_project_with_sessions_cannot_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = open(dir.path());
        let used = project("used", "/a");
        db.add_project(&used).unwrap();
        db.add_project(&project("unused", "/b")).unwrap();
        db.connection()
            .execute(
                "INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir) \
                 VALUES ('s', ?1, 'claude', 'n', x'2f61')",
                [used.id.to_string()],
            )
            .unwrap();

        let refused = db.remove_project(&name("used"));
        db.remove_project(&name("unused")).unwrap();

        assert!(matches!(refused, Err(StoreError::HasSessions(_))));
        assert_eq!(db.projects().unwrap(), [used]);
    }

    #[test]
    fn an_invalid_stored_row_is_an_error_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        db.connection()
            .execute(
                "INSERT INTO projects (id, name, path) VALUES ('not-a-uuid', 'demo', x'2f61')",
                [],
            )
            .unwrap();

        assert!(matches!(db.projects(), Err(StoreError::Corrupt(_))));
    }
}
