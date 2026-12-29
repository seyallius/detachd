//! Notification preferences, global and per project. Both default to enabled, and
//! they never change whether a project is authorized for remote work.
//!
//! Turning one off discards the notifications it covers, in the same transaction,
//! so none of them can be sent after the change is saved. Turning one back on
//! discards nothing and resurrects nothing: a discarded notification stays
//! discarded.

#![allow(
    dead_code,
    reason = "notification controls call these; wired by the notification controls commit"
)]

use rusqlite::{Connection, params};

use super::{Database, StoreError, outbox, projects::by_name};
use crate::domain::{Project, ProjectId, ProjectName};

impl Database {
    /// Whether notifications are enabled globally.
    pub(crate) fn notifications_enabled(&self) -> Result<bool, StoreError> {
        Ok(self.conn.query_row(
            "SELECT enabled FROM notification_settings WHERE id = 1",
            [],
            |row| row.get(0),
        )?)
    }

    /// Sets the global preference. Off discards every waiting notification, for
    /// all destinations.
    pub(crate) fn set_notifications_enabled(&mut self, enabled: bool) -> Result<(), StoreError> {
        self.immediate(|tx| -> Result<(), StoreError> {
            tx.execute(
                "UPDATE notification_settings SET enabled = ?1 WHERE id = 1",
                [enabled],
            )?;
            if !enabled {
                outbox::discard_all(tx)?;
            }
            Ok(())
        })
    }

    /// Sets one project's preference and returns the project. Off discards the
    /// waiting notifications that the project authorized, for all destinations.
    pub(crate) fn set_project_notifications(
        &mut self,
        name: &ProjectName,
        enabled: bool,
    ) -> Result<Project, StoreError> {
        self.immediate(|tx| -> Result<Project, StoreError> {
            let project = by_name(tx, name)?;
            tx.execute(
                "UPDATE projects SET notifications = ?1 WHERE id = ?2",
                params![enabled, project.id.to_string()],
            )?;
            if !enabled {
                outbox::discard_for_project(tx, &project.id)?;
            }
            Ok(project)
        })
    }

    /// Whether one project's own preference is enabled. Ignores the global one.
    pub(crate) fn project_notifications(&self, project: &ProjectId) -> Result<bool, StoreError> {
        Ok(self.conn.query_row(
            "SELECT notifications FROM projects WHERE id = ?1",
            [project.to_string()],
            |row| row.get(0),
        )?)
    }
}

/// Whether notifications for `project` are muted, globally or by the project. Reads
/// on `conn`, so that admission can decide it in its own transaction.
pub(super) fn muted_in(conn: &Connection, project: &ProjectId) -> Result<bool, StoreError> {
    let (global, own): (bool, bool) = conn.query_row(
        "SELECT n.enabled, p.notifications FROM notification_settings AS n \
         JOIN projects AS p ON p.id = ?1 WHERE n.id = 1",
        [project.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(!(global && own))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::AbsolutePath;

    fn project(db: &mut Database, name: &str) -> Project {
        let project = Project {
            id: ProjectId::random(),
            name: ProjectName::new(name).unwrap(),
            path: AbsolutePath::new(format!("/w/{name}")).unwrap(),
            enabled: true,
        };
        db.add_project(&project).unwrap();
        project
    }

    #[test]
    fn both_preferences_are_enabled_until_changed() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("detachd.db")).unwrap();
        let app = project(&mut db, "app");

        assert!(db.notifications_enabled().unwrap());
        assert!(db.project_notifications(&app.id).unwrap());
    }

    #[test]
    fn a_project_preference_is_independent_of_its_authorization() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("detachd.db")).unwrap();
        let app = project(&mut db, "app");

        db.set_project_notifications(&app.name, false).unwrap();

        let stored = db.project(&app.name).unwrap();
        assert!(stored.enabled, "muting must not revoke authorization");
        assert!(!db.project_notifications(&app.id).unwrap());
        assert!(db.notifications_enabled().unwrap());
    }

    #[test]
    fn the_global_preference_is_independent_of_each_project() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = Database::open(&dir.path().join("detachd.db")).unwrap();
        let app = project(&mut db, "app");

        db.set_notifications_enabled(false).unwrap();
        db.set_notifications_enabled(true).unwrap();

        assert!(db.notifications_enabled().unwrap());
        assert!(db.project_notifications(&app.id).unwrap());
    }
}
