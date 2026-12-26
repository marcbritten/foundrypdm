-- Migration 0074: a fixed PDF of each drawing at release.
--
-- A release PDF is an item_outputs row of kind 'pdf' that links to the release
-- (`revision_id`) and to the drawing inside its file (`drawing`). Release
-- PDFs are made by a background job of kind 'drawing.pdf' (payload
-- `revision_id`, `made_later`). The job's own state is in `jobs`, so one index
-- finds a release's drawing jobs.
--
-- One release makes one PDF per drawing and per source version: the unique
-- index stops a second row for the same pair when the job runs twice.
-- Rows are never updated or deleted, like the rest of the output registry.

ALTER TABLE item_outputs ADD COLUMN IF NOT EXISTS revision_id UUID REFERENCES file_revisions(id) ON DELETE CASCADE;
ALTER TABLE item_outputs ADD COLUMN IF NOT EXISTS drawing TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS item_outputs_release_drawing_uq
    ON item_outputs (revision_id, source_version_id, drawing) WHERE revision_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS jobs_release_drawings_idx
    ON jobs ((payload->>'revision_id')) WHERE kind = 'drawing.pdf';
