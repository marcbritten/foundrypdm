-- A release is a production release (the release that existed before) or a preliminary release
-- (labels P1, P2 and so on, sent out for approval before production). Old rows are production releases.
ALTER TABLE file_revisions
    ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'production'
        CHECK (kind IN ('preliminary', 'production'));
-- The kind of release that an approval request asks for. Old requests ask for a production release.
-- item_state_before: the item's lifecycle state before the request put it in review. A decision on a
-- preliminary request gives the item this state again. NULL for a request made before this migration.
ALTER TABLE approval_requests
    ADD COLUMN IF NOT EXISTS release_kind TEXT NOT NULL DEFAULT 'production'
        CHECK (release_kind IN ('preliminary', 'production')),
    ADD COLUMN IF NOT EXISTS item_state_before TEXT;
