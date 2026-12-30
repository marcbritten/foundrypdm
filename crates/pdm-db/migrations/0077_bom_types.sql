-- The BOM types of SolidCraft (the bill of materials of a design). A use has one type. Each count
-- below is how many of the uses of a reference have that type. The uses of the type `normal` are
-- what is left: occurrences minus the four counts. A client that sends no types leaves all four at
-- 0, so every use counts as normal, as before this migration.
--
-- A version never changes, so these counts do not change either.

-- phantom_count: uses whose contents count as if placed in the parent.
-- reference_count: uses that the BOM does not count, and whose contents it does not read.
-- purchased_count: uses that are a row of the BOM, with nothing inside listed.
-- inseparable_count: uses that are a row, and only the purchased parts inside are rows.
ALTER TABLE version_references ADD COLUMN IF NOT EXISTS phantom_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_references ADD COLUMN IF NOT EXISTS reference_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_references ADD COLUMN IF NOT EXISTS purchased_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_references ADD COLUMN IF NOT EXISTS inseparable_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_references DROP CONSTRAINT IF EXISTS version_references_bom_types_check;
ALTER TABLE version_references ADD CONSTRAINT version_references_bom_types_check CHECK (
    phantom_count >= 0 AND reference_count >= 0 AND purchased_count >= 0 AND inseparable_count >= 0
    AND (phantom_count::bigint + reference_count + purchased_count + inseparable_count) <= occurrences
);

-- The same four counts for the names that the PDM does not hold.
ALTER TABLE version_unresolved_references ADD COLUMN IF NOT EXISTS phantom_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_unresolved_references ADD COLUMN IF NOT EXISTS reference_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_unresolved_references ADD COLUMN IF NOT EXISTS purchased_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_unresolved_references ADD COLUMN IF NOT EXISTS inseparable_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE version_unresolved_references DROP CONSTRAINT IF EXISTS version_unresolved_references_bom_types_check;
ALTER TABLE version_unresolved_references ADD CONSTRAINT version_unresolved_references_bom_types_check CHECK (
    phantom_count >= 0 AND reference_count >= 0 AND purchased_count >= 0 AND inseparable_count >= 0
    AND (phantom_count::bigint + reference_count + purchased_count + inseparable_count) <= occurrences
);

-- Whether the design of this version has bodies of its own, besides the versions it links. The
-- client says so at check-in. NULL: the client did not say.
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS own_bodies BOOLEAN;

-- The BOM type of each line of a release, and whether the line is counted. A line that is not
-- counted is a reference, or a phantom with no row. The lines of a release made before this
-- migration are `normal` and counted, as they were.
--   bom_type: normal, phantom, reference, purchased or inseparable.
--   counted: TRUE for a row of the BOM, FALSE for a line that the BOM lists only as not counted.
ALTER TABLE release_bom_lines ADD COLUMN IF NOT EXISTS bom_type TEXT NOT NULL DEFAULT 'normal'
    CHECK (bom_type IN ('normal', 'phantom', 'reference', 'purchased', 'inseparable'));
ALTER TABLE release_bom_lines ADD COLUMN IF NOT EXISTS counted BOOLEAN NOT NULL DEFAULT TRUE;
