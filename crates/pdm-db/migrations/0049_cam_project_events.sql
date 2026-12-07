-- Migration 0049: the CAM project record. `generator` and `generator_version` name the CAM client
-- that made the project's programs. `cam_project_events` holds each build and refresh of a CAM
-- project, with the item version it made and the input versions it pinned. A refresh moves the
-- setup to the new version. The rows go with their project.

ALTER TABLE cam_projects ADD COLUMN IF NOT EXISTS generator TEXT;
ALTER TABLE cam_projects ADD COLUMN IF NOT EXISTS generator_version TEXT;

CREATE TABLE IF NOT EXISTS cam_project_events (
    id              UUID PRIMARY KEY,
    org_id          UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    cam_project_id  UUID NOT NULL REFERENCES cam_projects(id) ON DELETE CASCADE,
    event           TEXT NOT NULL CHECK (event IN ('built', 'refreshed')),
    item_id         UUID NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    file_version_id UUID NOT NULL REFERENCES file_versions(id) ON DELETE CASCADE,
    sha256          TEXT NOT NULL,
    inputs          JSONB NOT NULL DEFAULT '[]',
    warnings        TEXT[] NOT NULL DEFAULT '{}',
    by_user         UUID REFERENCES users(id) ON DELETE SET NULL,
    happened_at     TIMESTAMPTZ NOT NULL,
    received_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS cam_project_events_project_idx ON cam_project_events (org_id, cam_project_id, happened_at);
