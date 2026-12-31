-- Whether Claude Code has created the native session behind a Detachd session.
-- A managed run starts a new native session with `--session-id` and continues an
-- existing one with `--resume`, so the two cases must not be confused.
--
-- Every session that exists when this migration runs is marked started. Most came
-- from Claude Code hooks, which fire only for sessions that already exist. A session
-- created by `/new` before this migration, which never ran, is marked started too.
-- Its first managed run then uses `--resume`, fails once with `session_missing`, and
-- settling that run sets the marker back to 0, so the next run creates the session.
ALTER TABLE sessions
    ADD COLUMN native_started INTEGER NOT NULL DEFAULT 0 CHECK (native_started IN (0, 1));

UPDATE sessions SET native_started = 1;
