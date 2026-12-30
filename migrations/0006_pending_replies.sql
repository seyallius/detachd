-- A reply the outbox refused for a reason that may clear later (queue or byte limit)
-- is kept here with its outcome, so it can be queued once there is room. The outcome
-- itself is never held back for delivery. Replies that can never fit are not stored.
ALTER TABLE executions ADD COLUMN pending_reply TEXT
    CHECK (pending_reply IS NULL OR length(pending_reply) > 0);
