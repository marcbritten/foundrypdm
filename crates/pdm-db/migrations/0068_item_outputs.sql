-- Migration 0068: generated output provenance (issue #86).
--
-- The item's "outputs/" folder (the vault layout's reserved place for generated
-- files, docs/vault-folder-tree.md §1): one row per generated file — flat
-- pattern DXF, converted STEP, PDF drawing — recording the exact source version
-- and the inputs the generator saw (`inputs`), the tool that made it
-- (`generator`) and whether a person attached it by hand instead of the server
-- generating it (`origin`).
--
-- Rows are never updated or deleted: regenerating appends a row for the current
-- head version, so an output whose source version was released keeps its own
-- row and stays pinned to that release. Staleness (source version no longer
-- head, inputs changed) and tamper state (the stored blob no longer hashes to
-- the recorded SHA-256) are computed when the outputs are read, not stored
-- here, so they can never drift from the current head or settings.
--
-- `flat_pattern_artifacts` (migration 0021) stays as the nesting resolution's
-- table; this registry is the provenance view the item's Outputs tab reads.

CREATE TABLE IF NOT EXISTS item_outputs (
    id                UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id            UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    item_id           UUID NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    kind              TEXT NOT NULL
                      CHECK (kind IN ('flat_pattern_dxf','step','pdf')),
    sha256            TEXT NOT NULL,
    size_bytes        BIGINT NOT NULL,
    source_version_id UUID NOT NULL REFERENCES file_versions(id) ON DELETE CASCADE,
    origin            TEXT NOT NULL DEFAULT 'generated'
                      CHECK (origin IN ('generated','uploaded')),
    generator         TEXT NOT NULL DEFAULT '',
    inputs            JSONB NOT NULL DEFAULT '{}',
    created_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_item_outputs_org ON item_outputs (org_id);
CREATE INDEX IF NOT EXISTS idx_item_outputs_item ON item_outputs (item_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_item_outputs_version ON item_outputs (source_version_id);