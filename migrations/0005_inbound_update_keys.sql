-- Inbound updates are keyed by a row id, not by the provider's update id. Update ids
-- are not assumed to be unique or increasing, so a reused id must never discard a new
-- prompt. Prompts are deduplicated by their scoped message identity instead.
--
-- Nothing has written to this table yet, but the guard refuses the rebuild rather
-- than discard rows if that ever changes.
CREATE TABLE migration_guard (ok INTEGER NOT NULL CHECK (ok = 1));
INSERT INTO migration_guard (ok) SELECT 0 WHERE EXISTS (SELECT 1 FROM inbound_updates);
DROP TABLE migration_guard;

DROP TABLE inbound_updates;

CREATE TABLE inbound_updates (
    sequence          INTEGER PRIMARY KEY AUTOINCREMENT,
    provider_instance TEXT NOT NULL,
    update_id         INTEGER NOT NULL CHECK (update_id >= 0),
    disposition       TEXT NOT NULL
        CHECK (disposition IN ('accepted', 'duplicate', 'ignored', 'unauthorized')),
    reason            TEXT,
    execution_id      TEXT REFERENCES executions (id) ON DELETE RESTRICT,
    received_ms       INTEGER NOT NULL,
    CHECK ((disposition IN ('accepted', 'duplicate')) = (execution_id IS NOT NULL))
) STRICT;

CREATE INDEX inbound_updates_by_update ON inbound_updates (provider_instance, update_id);
