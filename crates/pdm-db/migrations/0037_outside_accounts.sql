-- Outside accounts and per-project access.
--
-- An outside account is a designer or customer from outside the company. It sees and downloads
-- only in the projects it is a member of, and it only views. The API gate refuses every other
-- route. Staff accounts see every project.
--
-- Outside accounts always have the viewer role. The constraint below makes the database refuse
-- any other role for them, so the rule holds even if the API check is bypassed.

ALTER TABLE users ADD COLUMN IF NOT EXISTS kind TEXT NOT NULL DEFAULT 'staff'
    CHECK (kind IN ('staff', 'outside'));

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'users_outside_are_viewers') THEN
        ALTER TABLE users ADD CONSTRAINT users_outside_are_viewers
            CHECK (kind = 'staff' OR role = 'viewer');
    END IF;
END $$;

-- The projects each outside account may see. The API refuses rows for staff accounts, and it
-- removes the rows of an account that changes to staff.
CREATE TABLE IF NOT EXISTS project_members (
    project_id UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    user_id    UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    granted_by UUID REFERENCES users(id) ON DELETE SET NULL,
    granted_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (project_id, user_id)
);
CREATE INDEX IF NOT EXISTS project_members_user_idx ON project_members (user_id);
