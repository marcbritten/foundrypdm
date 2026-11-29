-- Migration 0034: progress on background jobs.
--
-- The task menu and the Jobs page read `progress` (0–100, null while unknown) and
-- `progress_note` (a short stage, such as "Solving layout"). Queued work keeps both
-- empty until a worker claims it. How many tasks may run, and how many CPU cores each
-- one may use, live in host_settings (`worker_max_tasks`, `worker_cpu_cores`) and are
-- written by the settings API, so this migration only adds the columns.
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS progress SMALLINT;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS progress_note TEXT NOT NULL DEFAULT '';
