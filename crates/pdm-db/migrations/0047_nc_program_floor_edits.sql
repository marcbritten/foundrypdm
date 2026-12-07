-- Migration 0047: shop-floor edit log for NC programs.
-- A floor client reports that its pulled copy of an NC program changed. Each report adds one
-- row. The client makes the id, so a resent report is the same row. The rows go with their
-- program. When a user is removed, the rows stay with no user.
-- `sha256_before` is a digest that the program had when it was pulled. `lines` is null when the
-- client did not list the changed lines.

CREATE TABLE IF NOT EXISTS nc_program_floor_edits (
    id            UUID PRIMARY KEY,
    org_id        UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    nc_program_id UUID NOT NULL REFERENCES nc_programs(id) ON DELETE CASCADE,
    sha256_before TEXT NOT NULL,
    sha256_after  TEXT NOT NULL,
    size_after    BIGINT NOT NULL,
    lines         JSONB,
    lines_added   INT,
    lines_removed INT,
    note          TEXT NOT NULL DEFAULT '',
    noticed_at    TIMESTAMPTZ NOT NULL,
    recorded_by   UUID REFERENCES users(id) ON DELETE SET NULL,
    received_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS nc_program_floor_edits_program_idx ON nc_program_floor_edits (org_id, nc_program_id, noticed_at);
