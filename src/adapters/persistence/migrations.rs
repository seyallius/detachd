//! Versioned schema migrations, tracked in SQLite's `user_version` pragma.

use rusqlite::{Connection, TransactionBehavior};

use super::DatabaseError;

struct Migration {
    version: i64,
    sql: &'static str,
}

/// Append-only and numbered consecutively from 1. Once released, a migration
/// must never be edited; add a new one instead.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("../../../migrations/0001_initial.sql"),
    },
    Migration {
        version: 2,
        sql: include_str!("../../../migrations/0002_outbox.sql"),
    },
    Migration {
        version: 3,
        sql: include_str!("../../../migrations/0003_notification_preferences.sql"),
    },
    Migration {
        version: 4,
        sql: include_str!("../../../migrations/0004_remote_execution.sql"),
    },
    Migration {
        version: 5,
        sql: include_str!("../../../migrations/0005_inbound_update_keys.sql"),
    },
    Migration {
        version: 6,
        sql: include_str!("../../../migrations/0006_pending_replies.sql"),
    },
    Migration {
        version: 7,
        sql: include_str!("../../../migrations/0007_native_session_started.sql"),
    },
];

/// Brings the database up to the latest schema.
///
/// A database written by a newer build is refused rather than guessed at.
pub(super) fn migrate(conn: &mut Connection) -> Result<(), DatabaseError> {
    run(conn, MIGRATIONS)
}

pub(super) fn schema_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.pragma_query_one(None, "user_version")
}

fn run(conn: &mut Connection, migrations: &[Migration]) -> Result<(), DatabaseError> {
    let supported = migrations.last().map_or(0, |last| last.version);
    let found = schema_version(conn)?;
    if found > supported {
        return Err(DatabaseError::SchemaTooNew { found, supported });
    }
    for migration in migrations.iter().filter(|m| m.version > found) {
        apply(conn, migration).map_err(|source| DatabaseError::Migration {
            version: migration.version,
            source,
        })?;
    }
    Ok(())
}

/// Applies one migration atomically together with its version bump.
fn apply(conn: &mut Connection, migration: &Migration) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Another process may have applied it while we waited for the write lock.
    if schema_version(&tx)? >= migration.version {
        return Ok(());
    }
    tx.execute_batch(migration.sql)?;
    tx.pragma_update(None, "user_version", migration.version)?;
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn latest() -> i64 {
        MIGRATIONS.last().unwrap().version
    }

    fn table_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn versions_are_consecutive_from_one() {
        for (index, migration) in MIGRATIONS.iter().enumerate() {
            assert_eq!(migration.version, index as i64 + 1);
        }
    }

    #[test]
    fn migrates_a_fresh_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(schema_version(&conn).unwrap(), latest());
        let expected = [
            "delivered_parts",
            "executions",
            "inbound_updates",
            "message_mappings",
            "notification_settings",
            "outbox",
            "projects",
            "sessions",
        ];
        assert_eq!(table_names(&conn), expected);
    }

    #[test]
    fn migrating_again_is_a_no_op_that_keeps_data() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO projects (id, name, path) VALUES ('p', 'demo', x'2f61')",
            [],
        )
        .unwrap();

        migrate(&mut conn).unwrap();

        let count: i64 = conn
            .query_row("SELECT count(*) FROM projects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(schema_version(&conn).unwrap(), latest());
    }

    #[test]
    fn upgrading_records_the_project_of_queued_notifications() {
        let mut conn = Connection::open_in_memory().unwrap();
        run(&mut conn, &MIGRATIONS[..2]).unwrap();
        conn.execute_batch(
            "INSERT INTO projects (id, name, path) VALUES ('p', 'demo', x'2f61');
             INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir)
                 VALUES ('s', 'p', 'claude', 'n', x'2f61');
             INSERT INTO outbox (id, session_id, provider_instance, conversation_id, bytes,
                                 content, created_ms)
                 VALUES ('o', 's', 'i', 'c', 1, 'x', 0);",
        )
        .unwrap();

        migrate(&mut conn).unwrap();

        let project: String = conn
            .query_row("SELECT project_id FROM outbox WHERE id = 'o'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(project, "p");
        let muted_by_default: i64 = conn
            .query_row(
                "SELECT notifications FROM projects WHERE id = 'p'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(muted_by_default, 1);
    }

    #[test]
    fn upgrading_marks_existing_notifications_unsolicited() {
        let mut conn = Connection::open_in_memory().unwrap();
        run(&mut conn, &MIGRATIONS[..3]).unwrap();
        conn.execute_batch(
            "INSERT INTO projects (id, name, path) VALUES ('p', 'demo', x'2f61');
             INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir)
                 VALUES ('s', 'p', 'claude', 'n', x'2f61');
             INSERT INTO outbox (id, session_id, project_id, provider_instance,
                                 conversation_id, bytes, content, created_ms)
                 VALUES ('o', 's', 'p', 'i', 'c', 1, 'x', 0);",
        )
        .unwrap();

        migrate(&mut conn).unwrap();

        let kind: String = conn
            .query_row("SELECT kind FROM outbox WHERE id = 'o'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kind, "unsolicited");
        assert_eq!(schema_version(&conn).unwrap(), latest());
    }

    #[test]
    fn refuses_an_executions_table_that_holds_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        run(&mut conn, &MIGRATIONS[..3]).unwrap();
        conn.execute_batch(
            "INSERT INTO projects (id, name, path) VALUES ('p', 'demo', x'2f61');
             INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir)
                 VALUES ('s', 'p', 'claude', 'n', x'2f61');
             INSERT INTO executions (id, session_id, prompt, state)
                 VALUES ('e', 's', 'hello', 'queued');",
        )
        .unwrap();

        let result = migrate(&mut conn);

        assert!(matches!(
            result,
            Err(DatabaseError::Migration { version: 4, .. })
        ));
        assert_eq!(schema_version(&conn).unwrap(), 3);
        assert!(
            !table_names(&conn)
                .iter()
                .any(|name| name == "inbound_updates")
        );
    }

    #[test]
    fn upgrading_from_the_first_schema_keeps_existing_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        run(&mut conn, &MIGRATIONS[..1]).unwrap();
        conn.execute(
            "INSERT INTO projects (id, name, path) VALUES ('p', 'demo', x'2f61')",
            [],
        )
        .unwrap();

        migrate(&mut conn).unwrap();

        let count: i64 = conn
            .query_row("SELECT count(*) FROM projects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(schema_version(&conn).unwrap(), latest());
        assert!(table_names(&conn).iter().any(|name| name == "outbox"));
    }

    #[test]
    fn refuses_a_database_from_a_newer_build_without_touching_it() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();

        let result = migrate(&mut conn);

        assert!(matches!(
            result,
            Err(DatabaseError::SchemaTooNew { found: 99, .. })
        ));
        assert!(table_names(&conn).is_empty());
    }

    #[test]
    fn a_failing_migration_rolls_back_completely() {
        let good = Migration {
            version: 1,
            sql: "CREATE TABLE a (x INTEGER);",
        };
        let bad = Migration {
            version: 2,
            sql: "CREATE TABLE b (x INTEGER); NOT VALID SQL;",
        };
        let mut conn = Connection::open_in_memory().unwrap();

        let result = run(&mut conn, &[good, bad]);

        assert!(matches!(
            result,
            Err(DatabaseError::Migration { version: 2, .. })
        ));
        assert_eq!(schema_version(&conn).unwrap(), 1);
        assert_eq!(table_names(&conn), ["a"]);
    }

    #[test]
    fn skips_a_migration_another_connection_already_applied() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.db");
        let mut first = Connection::open(&path).unwrap();
        let mut second = Connection::open(path).unwrap();
        migrate(&mut first).unwrap();

        // `second` still believes the database is empty.
        apply(&mut second, &MIGRATIONS[0]).unwrap();

        assert_eq!(schema_version(&second).unwrap(), latest());
    }
}
