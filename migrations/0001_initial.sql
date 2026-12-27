-- Initial schema: the four entities of the approved ER diagram.
--
-- Paths are BLOBs so that non-UTF-8 paths survive exactly. Foreign keys are
-- RESTRICT: removing a project or session that still has dependants is refused
-- until a later milestone defines what removal means. Timestamps are Unix
-- seconds (UTC).

CREATE TABLE projects (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE COLLATE NOCASE,
    path       BLOB NOT NULL UNIQUE,
    enabled    INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

-- A native session id is only unique within its agent integration.
CREATE TABLE sessions (
    id                TEXT PRIMARY KEY,
    project_id        TEXT NOT NULL REFERENCES projects (id) ON DELETE RESTRICT,
    agent             TEXT NOT NULL,
    native_session_id TEXT NOT NULL,
    working_dir       BLOB NOT NULL,
    created_at        INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE (agent, native_session_id)
) STRICT;

-- `sequence` orders prompts first-in, first-out. The state check mirrors
-- `ExecutionState`.
CREATE TABLE executions (
    sequence   INTEGER PRIMARY KEY AUTOINCREMENT,
    id         TEXT NOT NULL UNIQUE,
    session_id TEXT NOT NULL REFERENCES sessions (id) ON DELETE RESTRICT,
    prompt     TEXT NOT NULL,
    state      TEXT NOT NULL DEFAULT 'queued'
        CHECK (state IN ('queued', 'running', 'completed', 'failed', 'cancelled', 'uncertain')),
    created_at INTEGER NOT NULL DEFAULT (unixepoch())
) STRICT;

-- A session never has two active managed executions.
CREATE UNIQUE INDEX executions_one_running_per_session
    ON executions (session_id) WHERE state = 'running';

-- Exactly one session per external message; the key is scoped by provider
-- instance and conversation, so equal message ids elsewhere do not collide.
CREATE TABLE message_mappings (
    provider_instance TEXT NOT NULL,
    conversation_id   TEXT NOT NULL,
    message_id        TEXT NOT NULL,
    session_id        TEXT NOT NULL REFERENCES sessions (id) ON DELETE RESTRICT,
    created_at        INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (provider_instance, conversation_id, message_id)
) STRICT;
