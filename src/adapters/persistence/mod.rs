//! SQLite persistence adapter (Linux).

mod migrations;
// Not called by the daemon until scheduling is wired (the next milestone 5 batch).
#[allow(dead_code)]
mod executions;
mod inbound;
mod outbox;
mod preferences;
mod projects;
mod sessions;
mod turns;
mod worker;

pub(crate) use executions::{
    ClaimOutcome, ClaimedRun, ExecutionError, Interrupted, Outcome, PendingReply, ProcessIdentity,
    REASON_API_ERROR, REASON_PERMISSION_DENIED, REASON_SESSION_EXISTS, REASON_SESSION_MISSING,
};
pub(crate) use inbound::Direct;
pub(crate) use outbox::{Claim, Part, Settled, Settlement, Stats, Work};
pub(crate) use projects::StoreError;
pub(crate) use sessions::StoredSession;
pub(crate) use turns::{Notice, Queueing, Route, TurnRecord};
pub(crate) use worker::{Worker, WorkerError};

#[cfg(test)]
pub(crate) use outbox::NewNotification;

use std::{
    fs::OpenOptions,
    io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, Transaction, TransactionBehavior};

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Failure to open, configure or migrate the database.
#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    #[error("cannot create database file {}", .path.display())]
    Create { path: PathBuf, source: io::Error },
    #[error("cannot open database {}", .path.display())]
    Open {
        path: PathBuf,
        source: rusqlite::Error,
    },
    #[error("SQLite did not enable write-ahead logging (journal mode is `{0}`)")]
    WalUnavailable(String),
    #[error("database schema {found} is newer than supported {supported}; upgrade detachd")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("migration {version} failed")]
    Migration {
        version: i64,
        source: rusqlite::Error,
    },
    #[error("database error")]
    Sqlite(#[from] rusqlite::Error),
}

/// An open, configured and fully migrated database.
#[derive(Debug)]
pub struct Database {
    conn: Connection,
}

impl Database {
    /// Opens the database at `path`, creating the file (readable only by its
    /// owner) if needed, then applies pending migrations.
    ///
    /// The parent directory must already exist. Connections use write-ahead
    /// logging, enforce foreign keys and wait briefly on a locked database.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be created or opened, the database was written
    /// by a newer build, or a migration fails (leaving the schema unchanged).
    pub fn open(path: &Path) -> Result<Self, DatabaseError> {
        // Create the file ourselves so it is private from the start; SQLite
        // would apply the umask instead, and its `-wal`/`-shm` files inherit
        // the main file's mode.
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
            .map_err(|source| DatabaseError::Create {
                path: path.to_owned(),
                source,
            })?;
        let mut conn = Connection::open(path).map_err(|source| DatabaseError::Open {
            path: path.to_owned(),
            source,
        })?;
        configure(&conn)?;
        migrations::migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// The applied schema version.
    pub fn schema_version(&self) -> Result<i64, DatabaseError> {
        Ok(migrations::schema_version(&self.conn)?)
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Runs `job` in one immediate transaction, committed only if it returns `Ok`.
    /// Anything the job returns as an error rolls back everything it wrote.
    ///
    /// The job must not touch the filesystem or the network: it holds the write
    /// lock while it runs.
    pub(crate) fn immediate<T, E: From<rusqlite::Error>>(
        &mut self,
        job: impl FnOnce(&Transaction<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = job(&tx)?;
        tx.commit()?;
        Ok(value)
    }
}

fn configure(conn: &Connection) -> Result<(), DatabaseError> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "foreign_keys", 1)?;
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if mode.eq_ignore_ascii_case("wal") {
        Ok(())
    } else {
        Err(DatabaseError::WalUnavailable(mode))
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn creates_a_private_migrated_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("detachd.db");

        let db = Database::open(&path).unwrap();

        assert_eq!(mode(&path), 0o600);
        assert!(db.schema_version().unwrap() >= 1);
    }

    #[test]
    fn write_ahead_log_files_are_private_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("detachd.db");
        let _db = Database::open(&path).unwrap();

        for suffix in ["-wal", "-shm"] {
            let mut sidecar = path.clone().into_os_string();
            sidecar.push(suffix);
            // SQLite creates these lazily, so only check the ones that exist.
            if let Ok(meta) = fs::metadata(sidecar) {
                assert_eq!(meta.permissions().mode() & 0o777, 0o600, "{suffix}");
            }
        }
    }

    #[test]
    fn enables_wal_and_foreign_keys() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("detachd.db")).unwrap();

        let journal: String = db
            .connection()
            .pragma_query_one(None, "journal_mode")
            .unwrap();
        let foreign_keys: i64 = db
            .connection()
            .pragma_query_one(None, "foreign_keys")
            .unwrap();

        assert_eq!(journal, "wal");
        assert_eq!(foreign_keys, 1);
    }

    #[test]
    fn reopening_keeps_the_schema_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("detachd.db");
        let version = {
            let db = Database::open(&path).unwrap();
            db.connection()
                .execute(
                    "INSERT INTO projects (id, name, path) VALUES ('p', 'demo', x'2f61')",
                    [],
                )
                .unwrap();
            db.schema_version().unwrap()
        };

        let db = Database::open(&path).unwrap();

        assert_eq!(db.schema_version().unwrap(), version);
        let count: i64 = db
            .connection()
            .query_row("SELECT count(*) FROM projects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn refuses_a_database_written_by_a_newer_build() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("detachd.db");
        let future = Connection::open(&path).unwrap();
        future.pragma_update(None, "user_version", 99).unwrap();
        drop(future);

        let result = Database::open(&path);

        assert!(matches!(
            result,
            Err(DatabaseError::SchemaTooNew { found: 99, .. })
        ));
    }

    #[test]
    fn a_missing_parent_directory_is_a_create_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent").join("detachd.db");
        assert!(matches!(
            Database::open(&path),
            Err(DatabaseError::Create { .. })
        ));
    }
}
