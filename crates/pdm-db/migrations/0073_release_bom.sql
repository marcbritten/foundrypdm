-- The BOM of a release (issue #220): one row for each reference of the released version, frozen at
-- the release. A row is a version that the PDM holds (child_item_id, child_version_id, child_seq)
-- or a name that the PDM does not hold (name). The release of each child is the one that the child
-- version had at the release. The levels below come from the pinned references of each child
-- version, which never change.
-- child_item_id is a plain id: the row lives as long as its release, and the pinned version
-- cannot be deleted alone (the deferred foreign key refuses it), as in release_documents.
CREATE TABLE IF NOT EXISTS release_bom_lines (
    id                   UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id               UUID NOT NULL,
    revision_id          UUID NOT NULL REFERENCES file_revisions(id) ON DELETE CASCADE,
    child_item_id        UUID,
    child_version_id     UUID REFERENCES file_versions(id) DEFERRABLE INITIALLY DEFERRED,
    child_seq            INTEGER,
    name                 TEXT,
    kind                 TEXT NOT NULL CHECK (kind IN ('model', 'assembly', 'drawing')),
    occurrences          INTEGER NOT NULL CHECK (occurrences > 0),
    part_number          TEXT NOT NULL DEFAULT '',
    description          TEXT NOT NULL DEFAULT '',
    child_revision_id    UUID REFERENCES file_revisions(id) ON DELETE SET NULL,
    child_revision_label TEXT,
    child_revision_kind  TEXT CHECK (child_revision_kind IN ('production', 'preliminary')),
    CHECK ((child_version_id IS NOT NULL AND child_item_id IS NOT NULL AND child_seq IS NOT NULL AND name IS NULL)
        OR (child_version_id IS NULL AND child_item_id IS NULL AND child_seq IS NULL AND name IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS release_bom_lines_revision_idx ON release_bom_lines (revision_id);
CREATE INDEX IF NOT EXISTS release_bom_lines_version_idx ON release_bom_lines (child_version_id);
CREATE INDEX IF NOT EXISTS release_bom_lines_item_idx ON release_bom_lines (child_item_id);

-- When the release recorded its BOM, and how: 'release' at the release, 'made_later' by a later
-- command for a release made before this table. NULL: no BOM recorded.
ALTER TABLE file_revisions ADD COLUMN IF NOT EXISTS bom_recorded_at TIMESTAMPTZ;
ALTER TABLE file_revisions ADD COLUMN IF NOT EXISTS bom_source TEXT
    CHECK (bom_source IN ('release', 'made_later'));
