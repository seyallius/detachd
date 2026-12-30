//! The initial schema must enforce the identity and safety invariants of the
//! specification, independently of application code.

use detachd::{
    adapters::persistence::Database,
    domain::{ExecutionId, ExecutionState, ProjectId, SessionId},
};
use rusqlite::{Connection, ErrorCode};

fn open() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("detachd.db")).unwrap();
    (dir, db)
}

fn violates_constraint(result: rusqlite::Result<usize>) -> bool {
    matches!(
        result,
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == ErrorCode::ConstraintViolation
    )
}

fn insert_project(
    conn: &Connection,
    name: &str,
    path: &[u8],
) -> (ProjectId, rusqlite::Result<usize>) {
    let id = ProjectId::random();
    let result = conn.execute(
        "INSERT INTO projects (id, name, path) VALUES (?1, ?2, ?3)",
        rusqlite::params![id.to_string(), name, path],
    );
    (id, result)
}

fn insert_session(
    conn: &Connection,
    project: ProjectId,
    agent: &str,
    native_id: &str,
) -> (SessionId, rusqlite::Result<usize>) {
    let id = SessionId::random();
    let result = conn.execute(
        "INSERT INTO sessions (id, project_id, agent, native_session_id, working_dir) \
         VALUES (?1, ?2, ?3, ?4, x'2f')",
        rusqlite::params![id.to_string(), project.to_string(), agent, native_id],
    );
    (id, result)
}

/// Inserts an execution that satisfies migration 0004: its project comes from the
/// session, its prompt message is unique, and a running row carries process identity
/// while a finished row carries its finish time.
fn insert_execution(
    conn: &Connection,
    session: SessionId,
    prompt: &str,
    state: &str,
) -> rusqlite::Result<usize> {
    let running = state == "running";
    let finished = matches!(state, "completed" | "failed" | "cancelled" | "uncertain");
    let pid = running.then_some(4242_i64);
    let start_ticks = running.then_some(1_i64);
    let boot_id = running.then_some("boot");
    let finished_ms = finished.then_some(1_i64);
    conn.execute(
        "INSERT INTO executions (id, session_id, project_id, provider_instance, \
         conversation_id, prompt_message_id, prompt, nonce, state, child_pid, \
         child_start_ticks, boot_id, created_ms, finished_ms) \
         VALUES (?1, ?2, (SELECT project_id FROM sessions WHERE id = ?2), 'tg', '100', \
                 ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10)",
        rusqlite::params![
            ExecutionId::random().to_string(),
            session.to_string(),
            ExecutionId::random().to_string(),
            prompt,
            ExecutionId::random().to_string(),
            state,
            pid,
            start_ticks,
            boot_id,
            finished_ms,
        ],
    )
}

fn insert_mapping(
    conn: &Connection,
    key: (&str, &str, &str),
    session: SessionId,
) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO message_mappings (provider_instance, conversation_id, message_id, session_id) \
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![key.0, key.1, key.2, session.to_string()],
    )
}

/// A project with one `claude` session, ready for dependants.
fn session_fixture(conn: &Connection, name: &str, native_id: &str) -> SessionId {
    let (project, result) = insert_project(conn, name, name.as_bytes());
    result.unwrap();
    let (session, result) = insert_session(conn, project, "claude", native_id);
    result.unwrap();
    session
}

#[test]
fn project_names_are_unique_ignoring_case_and_paths_are_unique() {
    let (_dir, db) = open();
    let conn = db.connection();

    insert_project(conn, "Alpha", b"/a").1.unwrap();

    let same_name = insert_project(conn, "alpha", b"/b").1;
    let same_path = insert_project(conn, "beta", b"/a").1;
    assert!(violates_constraint(same_name));
    assert!(violates_constraint(same_path));
    insert_project(conn, "beta", b"/b").1.unwrap();
}

#[test]
fn paths_that_are_not_utf8_round_trip_exactly() {
    let (_dir, db) = open();
    let conn = db.connection();
    let path: &[u8] = b"/tmp/\xff\xfe";

    let (id, result) = insert_project(conn, "odd", path);
    result.unwrap();

    let stored: Vec<u8> = conn
        .query_row(
            "SELECT path FROM projects WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, path);
}

#[test]
fn native_session_ids_are_scoped_by_agent() {
    let (_dir, db) = open();
    let conn = db.connection();
    let (project, result) = insert_project(conn, "p", b"/p");
    result.unwrap();

    insert_session(conn, project, "claude", "n1").1.unwrap();

    let duplicate = insert_session(conn, project, "claude", "n1").1;
    assert!(violates_constraint(duplicate));
    insert_session(conn, project, "other-agent", "n1")
        .1
        .unwrap();
}

#[test]
fn sessions_must_belong_to_an_existing_project() {
    let (_dir, db) = open();
    let orphan = ProjectId::random();
    let result = insert_session(db.connection(), orphan, "claude", "n1").1;
    assert!(violates_constraint(result));
}

#[test]
fn a_message_maps_to_exactly_one_session_within_its_scope() {
    let (_dir, db) = open();
    let conn = db.connection();
    let first = session_fixture(conn, "one", "n1");
    let second = session_fixture(conn, "two", "n2");

    insert_mapping(conn, ("tg", "100", "7"), first).unwrap();

    // The same external message cannot be re-routed to another session...
    let rerouted = insert_mapping(conn, ("tg", "100", "7"), second);
    assert!(violates_constraint(rerouted));
    // ...but the same message id elsewhere is a different message.
    insert_mapping(conn, ("tg", "200", "7"), second).unwrap();
    insert_mapping(conn, ("tg-other", "100", "7"), second).unwrap();
}

#[test]
fn mappings_must_point_at_an_existing_session() {
    let (_dir, db) = open();
    let orphan = SessionId::random();
    let result = insert_mapping(db.connection(), ("tg", "1", "1"), orphan);
    assert!(violates_constraint(result));
}

#[test]
fn every_domain_execution_state_is_storable_and_others_are_not() {
    let (_dir, db) = open();
    let conn = db.connection();

    for state in ExecutionState::ALL {
        let session = session_fixture(conn, state.as_str(), state.as_str());
        insert_execution(conn, session, "prompt", state.as_str()).unwrap();
    }

    let session = session_fixture(conn, "extra", "extra");
    let result = insert_execution(conn, session, "prompt", "paused");
    assert!(violates_constraint(result));
}

#[test]
fn a_session_never_has_two_active_executions() {
    // Claimed, running and uncertain all count as active. Any one of them excludes
    // every other active state in its session, but not the queue or other sessions.
    for active in ["claimed", "running", "uncertain"] {
        let (_dir, db) = open();
        let conn = db.connection();
        let busy = session_fixture(conn, "busy", "n1");
        let other = session_fixture(conn, "other", "n2");

        insert_execution(conn, busy, "a", active).unwrap();

        for next in ["claimed", "running", "uncertain"] {
            let second = insert_execution(conn, busy, "b", next);
            assert!(violates_constraint(second), "{active} then {next}");
        }
        insert_execution(conn, busy, "c", "queued").unwrap();
        insert_execution(conn, busy, "d", "completed").unwrap();
        insert_execution(conn, other, "e", active).unwrap();
    }
}

#[test]
fn executions_are_ordered_first_in_first_out() {
    let (_dir, db) = open();
    let conn = db.connection();
    let session = session_fixture(conn, "fifo", "n1");
    for prompt in ["first", "second", "third"] {
        insert_execution(conn, session, prompt, "queued").unwrap();
    }

    let mut stmt = conn
        .prepare("SELECT prompt FROM executions WHERE session_id = ?1 ORDER BY sequence")
        .unwrap();
    let prompts: Vec<String> = stmt
        .query_map([session.to_string()], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();

    assert_eq!(prompts, ["first", "second", "third"]);
}

#[test]
fn projects_and_sessions_with_dependants_cannot_be_deleted() {
    let (_dir, db) = open();
    let conn = db.connection();
    let session = session_fixture(conn, "kept", "n1");
    insert_execution(conn, session, "prompt", "queued").unwrap();

    let delete_projects = conn.execute("DELETE FROM projects", []);
    let delete_sessions = conn.execute("DELETE FROM sessions", []);

    assert!(violates_constraint(delete_projects));
    assert!(violates_constraint(delete_sessions));
}
