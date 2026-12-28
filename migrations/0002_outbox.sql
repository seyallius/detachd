-- Durable outbound notifications.
--
-- One row per session-bound notification. The provider instance and
-- conversation are bound at enqueue and never rewritten, so a row can only ever
-- be sent to the destination it was created for. `content` is the canonical
-- Markdown; it is cleared once the notification is delivered or discarded, and
-- may be cleared for failed rows when the failed-content budget is exceeded.
--
-- `attempt` counts claims. `committed` is the attempt whose outcome was last
-- written, so a retried commit can recognise that it already took effect.
-- Times are Unix milliseconds, supplied by the caller.

CREATE TABLE outbox (
    sequence          INTEGER PRIMARY KEY AUTOINCREMENT,
    id                TEXT NOT NULL UNIQUE,
    session_id        TEXT NOT NULL REFERENCES sessions (id) ON DELETE RESTRICT,
    provider_instance TEXT NOT NULL,
    conversation_id   TEXT NOT NULL,
    state             TEXT NOT NULL DEFAULT 'queued'
        CHECK (state IN ('queued', 'sending', 'delivered', 'failed', 'discarded')),
    bytes             INTEGER NOT NULL CHECK (bytes > 0),
    content           TEXT CHECK (content IS NULL OR length(content) > 0),
    cursor            TEXT,
    attempt           INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    committed         INTEGER NOT NULL DEFAULT 0 CHECK (committed >= 0),
    ambiguous_count   INTEGER NOT NULL DEFAULT 0 CHECK (ambiguous_count >= 0),
    next_attempt_ms   INTEGER NOT NULL DEFAULT 0,
    last_error        TEXT,
    created_ms        INTEGER NOT NULL,
    CHECK (state NOT IN ('queued', 'sending') OR content IS NOT NULL)
) STRICT;

-- The sender reads the oldest queued row for its destination.
CREATE INDEX outbox_queued
    ON outbox (provider_instance, conversation_id, sequence)
    WHERE state = 'queued';

-- Parts that were accepted by the provider, in order. Each one is backed by a
-- message mapping that was written in the same transaction, so a delivered part
-- always has its routing record. Kept after the content is cleared.
CREATE TABLE delivered_parts (
    outbox_sequence   INTEGER NOT NULL REFERENCES outbox (sequence) ON DELETE RESTRICT,
    unit_start        INTEGER NOT NULL CHECK (unit_start >= 0),
    unit_end          INTEGER NOT NULL CHECK (unit_end > unit_start),
    provider_instance TEXT NOT NULL,
    conversation_id   TEXT NOT NULL,
    message_id        TEXT NOT NULL,
    PRIMARY KEY (outbox_sequence, unit_start),
    FOREIGN KEY (provider_instance, conversation_id, message_id)
        REFERENCES message_mappings (provider_instance, conversation_id, message_id)
        ON DELETE RESTRICT
) STRICT;
