-- Migration 0044: ending background jobs.
--
-- `cancelled` is a terminal job status set when the org ends a task: a queued
-- job is settled to it at once, and a running job settles to it when the
-- worker (or the Onshape folder-sync task) kills its work.
--
-- `cancel_requested` is the pending end on a running job: the worker's
-- watchdog polls it and kills the job's process. It stays set until the
-- worker settles the job to `cancelled`.
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS cancel_requested BOOLEAN NOT NULL DEFAULT false;

-- The Onshape folder sync is not a worker job but a task of the API process,
-- tracked in onshape_folder_sync. It honours the same pending end, checked
-- between documents.
ALTER TABLE onshape_folder_sync
    ADD COLUMN IF NOT EXISTS cancel_requested BOOLEAN NOT NULL DEFAULT false;
