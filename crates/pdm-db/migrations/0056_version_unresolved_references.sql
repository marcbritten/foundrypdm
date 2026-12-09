-- The files that a version uses but that the PDM does not hold, as the client reported them at
-- check-in. A client that cannot match a reference to a version sends it here, not in
-- version_references.
--
-- A version never changes, so its unresolved references do not change either.

CREATE TABLE IF NOT EXISTS version_unresolved_references (
    from_version_id UUID NOT NULL REFERENCES file_versions(id) ON DELETE CASCADE,
    name            TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 1024),
    kind            TEXT NOT NULL DEFAULT 'model' CHECK (kind IN ('model', 'assembly', 'drawing')),
    occurrences     INTEGER NOT NULL DEFAULT 1 CHECK (occurrences > 0),
    PRIMARY KEY (from_version_id, name)
);
