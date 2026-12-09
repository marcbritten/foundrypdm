-- The workstation that checked a version in. NULL for versions made before this, and for a
-- check-in that named no workstation.

ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS workstation TEXT;
