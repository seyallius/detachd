-- Whether Claude Code has created the native session behind a Detachd session.
-- A managed run starts a new native session with `--session-id` and continues an
-- existing one with `--resume`, so the two cases must not be confused.
--
-- Sessions recorded before this migration came from Claude Code hooks, which only
-- fire for sessions that already exist, so they are marked started. New sessions
-- from `/new` start at 0 and are marked once a run proves the session exists.
ALTER TABLE sessions
    ADD COLUMN native_started INTEGER NOT NULL DEFAULT 0 CHECK (native_started IN (0, 1));

UPDATE sessions SET native_started = 1;
