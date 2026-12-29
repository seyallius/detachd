-- Notification preferences, and the project that authorized each notification.
--
-- Preferences are stored, not read from the configuration file, so that
-- admission can evaluate them in the same transaction as authorization. Both
-- default to enabled. Global mute overrides every project.
--
-- `outbox.project_id` is the project that authorized the notification when it
-- was queued. Muting and disabling match on it, not on the session's current
-- project, because a session can move to another project.

ALTER TABLE projects
    ADD COLUMN notifications INTEGER NOT NULL DEFAULT 1 CHECK (notifications IN (0, 1));

CREATE TABLE notification_settings (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1))
) STRICT;

INSERT INTO notification_settings (id, enabled) VALUES (1, 1);

-- Existing rows take the project of their session as it is now. Rows queued
-- before this migration have no other record of it.
ALTER TABLE outbox
    ADD COLUMN project_id TEXT REFERENCES projects (id) ON DELETE RESTRICT;

UPDATE outbox
    SET project_id = (SELECT s.project_id FROM sessions AS s WHERE s.id = outbox.session_id);

-- SQLite cannot add a NOT NULL column without a default, so new rows are
-- required to name their project here instead.
CREATE TRIGGER outbox_project_required
    BEFORE INSERT ON outbox
    WHEN NEW.project_id IS NULL
BEGIN
    SELECT RAISE(ABORT, 'a notification must name the project that authorized it');
END;

CREATE INDEX outbox_pending_project
    ON outbox (project_id)
    WHERE state IN ('queued', 'sending');
