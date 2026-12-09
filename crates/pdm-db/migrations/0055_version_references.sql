-- The versions that a version uses, pinned at check-in. An assembly version lists the exact part
-- versions it uses, with a count and a kind (model, assembly or drawing).
--
-- A version never changes, so its references do not change either. A reference can only point at
-- a version that already exists, so the references cannot form a cycle.

CREATE TABLE IF NOT EXISTS version_references (
    from_version_id UUID NOT NULL REFERENCES file_versions(id) ON DELETE CASCADE,
    -- Checked at commit: deleting a used item alone is refused, while deleting a project with its
    -- assembly and parts together works.
    to_version_id   UUID NOT NULL REFERENCES file_versions(id) DEFERRABLE INITIALLY DEFERRED,
    kind            TEXT NOT NULL DEFAULT 'model' CHECK (kind IN ('model', 'assembly', 'drawing')),
    occurrences     INTEGER NOT NULL DEFAULT 1 CHECK (occurrences > 0),
    PRIMARY KEY (from_version_id, to_version_id),
    CHECK (from_version_id <> to_version_id)
);
CREATE INDEX IF NOT EXISTS version_references_to_idx ON version_references (to_version_id);
