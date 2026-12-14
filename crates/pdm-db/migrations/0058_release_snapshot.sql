-- A release keeps the item's part number, description and properties as they were when it was
-- released (file_revisions.snapshot). No route changes a snapshot. Releases made before this
-- migration keep NULL: the values of today can differ from the values at those releases.
ALTER TABLE file_revisions ADD COLUMN IF NOT EXISTS snapshot JSONB;
-- An approval request keeps the values that the approver sees. Approving it releases with those
-- values. NULL: a request made before this migration.
ALTER TABLE approval_requests ADD COLUMN IF NOT EXISTS release_snapshot JSONB;
