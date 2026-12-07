-- Migration 0045: release log for NC programs.
-- Each release and each withdrawal of an NC program adds one row. The rows go
-- with their program. When a user is removed, the rows stay with no user.

CREATE TABLE IF NOT EXISTS nc_program_releases (
    id            BIGSERIAL PRIMARY KEY,
    org_id        UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    nc_program_id UUID NOT NULL REFERENCES nc_programs(id) ON DELETE CASCADE,
    action        TEXT NOT NULL CHECK (action IN ('released', 'withdrawn')),
    note          TEXT NOT NULL DEFAULT '',
    by_user       UUID REFERENCES users(id) ON DELETE SET NULL,
    at            TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS nc_program_releases_program_idx ON nc_program_releases (nc_program_id, id);
