-- Remote execution and inbound messaging (milestone 5, checkpoint 1).
--
-- Notification kinds. Every row queued so far is a completed-turn notification,
-- so existing rows become `unsolicited`. A `solicited` row is a response to a
-- prompt the owner sent, queued by settling an execution.
ALTER TABLE outbox
    ADD COLUMN kind TEXT NOT NULL DEFAULT 'unsolicited'
        CHECK (kind IN ('unsolicited', 'solicited'));

-- `executions` was created by migration 0001 but never written. A row needs origin
-- data that this migration cannot invent, so a table that holds rows stops the
-- migration here. The guard fails the CHECK, which rolls the whole migration back.
CREATE TABLE migration_guard (ok INTEGER NOT NULL CHECK (ok = 1));
INSERT INTO migration_guard (ok) SELECT 0 WHERE EXISTS (SELECT 1 FROM executions);
DROP TABLE migration_guard;
DROP TABLE executions;

-- One row per prompt. The origin is the scoped identity of the prompt message, so
-- one message can start one execution however many times its update is delivered.
-- `nonce` is the random marker given to the agent process, which lets a managed run
-- be recognised without trusting its PID.
--
-- Process identity (`child_pid`, `child_start_ticks`, `boot_id`) is recorded once
-- the process is running, and is all-or-nothing. `claimed` without identity means
-- the process may or may not have started, so it is treated as uncertain.
CREATE TABLE executions (
    sequence          INTEGER PRIMARY KEY AUTOINCREMENT,
    id                TEXT NOT NULL UNIQUE,
    session_id        TEXT NOT NULL REFERENCES sessions (id) ON DELETE RESTRICT,
    project_id        TEXT NOT NULL REFERENCES projects (id) ON DELETE RESTRICT,
    provider_instance TEXT NOT NULL,
    conversation_id   TEXT NOT NULL,
    prompt_message_id TEXT NOT NULL,
    prompt            TEXT NOT NULL CHECK (length(prompt) > 0),
    nonce             TEXT NOT NULL UNIQUE,
    state             TEXT NOT NULL DEFAULT 'queued'
        CHECK (state IN ('queued', 'claimed', 'running', 'completed', 'failed',
                         'cancelled', 'uncertain')),
    cancel_requested  INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    child_pid         INTEGER CHECK (child_pid IS NULL OR child_pid > 0),
    child_start_ticks INTEGER CHECK (child_start_ticks IS NULL OR child_start_ticks >= 0),
    boot_id           TEXT,
    reason            TEXT,
    created_ms        INTEGER NOT NULL,
    claimed_ms        INTEGER,
    finished_ms       INTEGER,
    UNIQUE (provider_instance, conversation_id, prompt_message_id),
    CHECK ((child_pid IS NULL) = (child_start_ticks IS NULL)),
    CHECK ((child_pid IS NULL) = (boot_id IS NULL)),
    CHECK (state <> 'running' OR child_pid IS NOT NULL),
    CHECK (state IN ('queued', 'claimed', 'running') OR finished_ms IS NOT NULL)
) STRICT;

-- At most one active execution per session. An uncertain one counts as active, so
-- it blocks the session until the owner resolves it.
CREATE UNIQUE INDEX executions_one_active_per_session
    ON executions (session_id)
    WHERE state IN ('claimed', 'running', 'uncertain');

-- The next queued prompt of a session, first in first out.
CREATE INDEX executions_queued
    ON executions (session_id, sequence)
    WHERE state = 'queued';

-- Every inbound update that was examined, keyed by its provider instance and update
-- id. Only the id, a disposition and a short reason are kept for updates that are
-- not accepted, so that unauthorized message contents are never stored.
--
-- Update ids are not assumed to be ordered or unique across instances. Telegram
-- chooses a random next id after a week without updates.
CREATE TABLE inbound_updates (
    provider_instance TEXT NOT NULL,
    update_id         INTEGER NOT NULL CHECK (update_id >= 0),
    disposition       TEXT NOT NULL
        CHECK (disposition IN ('accepted', 'duplicate', 'ignored', 'unauthorized')),
    reason            TEXT,
    execution_id      TEXT REFERENCES executions (id) ON DELETE RESTRICT,
    received_ms       INTEGER NOT NULL,
    PRIMARY KEY (provider_instance, update_id),
    CHECK ((disposition IN ('accepted', 'duplicate')) = (execution_id IS NOT NULL))
) STRICT;
