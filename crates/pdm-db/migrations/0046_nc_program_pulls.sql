-- Migration 0046: shop-floor pull of NC programs.
-- An NC program gets an optional file name for its G-code download. Each download of a
-- released program adds one pull row. The rows go with their program. When a user is removed,
-- the rows stay with no user.

ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS file_name TEXT;

CREATE TABLE IF NOT EXISTS nc_program_pulls (
    id            BIGSERIAL PRIMARY KEY,
    org_id        UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    nc_program_id UUID NOT NULL REFERENCES nc_programs(id) ON DELETE CASCADE,
    sha256        TEXT NOT NULL,
    by_user       UUID REFERENCES users(id) ON DELETE SET NULL,
    at            TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS nc_program_pulls_program_idx ON nc_program_pulls (nc_program_id, id);
