-- Migration 0076: the ERP write-back (issue #156 part 3).
--
-- The ERP writes only the fields it owns. Two records back that:
--
-- 1. An external ID for each item and each system, the way `project_external_ids` does for
--    projects. A mapping record never uses a name: the ERP finds its item by its own ID. An item
--    holds at most one ID per system, and an ID names at most one item in the organization, so a
--    lookup by system and ID finds one item. The IDs go with the item when it is deleted.
--
-- 2. A sync status for each release and each system: `pending`, `synced` with the ERP reference,
--    or `failed` with the reason. The portal shows it on the release. One row per release and
--    system; the ERP updates the row it owns.
CREATE TABLE IF NOT EXISTS item_external_ids (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id      UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    item_id     UUID NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    system      TEXT NOT NULL,
    external_id TEXT NOT NULL,
    created_by  UUID REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT item_external_ids_org_system_id_key UNIQUE (org_id, system, external_id),
    CONSTRAINT item_external_ids_item_system_key UNIQUE (item_id, system)
);

CREATE INDEX IF NOT EXISTS item_external_ids_item_id_idx ON item_external_ids (item_id);

CREATE TABLE IF NOT EXISTS release_sync_status (
    org_id        UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    revision_id   UUID NOT NULL REFERENCES file_revisions(id) ON DELETE CASCADE,
    system        TEXT NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('pending', 'synced', 'failed')),
    erp_reference TEXT,
    reason        TEXT,
    updated_by    UUID REFERENCES users(id) ON DELETE SET NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT release_sync_status_revision_system_key PRIMARY KEY (revision_id, system)
);

CREATE INDEX IF NOT EXISTS release_sync_status_org_id_idx ON release_sync_status (org_id);
