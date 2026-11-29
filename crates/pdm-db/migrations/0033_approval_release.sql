-- A release that needs approval keeps what was asked for: the version, the revision label and the
-- release note. Approving the request releases exactly that. NULL (requests made before this, or
-- by POST /approvals) means the newest version, the next label and the approver's note, as before.
ALTER TABLE approval_requests
    ADD COLUMN IF NOT EXISTS release_version_id UUID REFERENCES file_versions(id) ON DELETE CASCADE,
    ADD COLUMN IF NOT EXISTS release_label TEXT,
    ADD COLUMN IF NOT EXISTS release_note TEXT;
