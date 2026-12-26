-- The `release.drawings` message: a release PDF job ends and the connector hears of it.
-- The worker reads the message rows that wait, oldest first. The release rows keep their own
-- index from migration 0067, and the event rows keep theirs from migration 0071.
CREATE INDEX IF NOT EXISTS integration_outbox_drawings_pending_idx
    ON integration_outbox (created_at, id)
    WHERE status = 'pending' AND kind = 'release.drawings';
