-- Migration 0053: checks on NC programs, and floor-edit details.
-- `checks` holds the checks the CAM client ran on a program, one object per check. A check has
-- `name`, `passed` and `detail`. `failed_checks` counts the checks that did not pass. It is set
-- once at create, with the checks. A release needs an acknowledge when a check failed.
-- The floor-edit columns say which computer and user made the edit, and the file name and file
-- time. They are empty or NULL when the client did not send them.

ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS checks JSONB NOT NULL DEFAULT '[]';
ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS failed_checks INT NOT NULL DEFAULT 0;

ALTER TABLE nc_program_floor_edits ADD COLUMN IF NOT EXISTS workstation TEXT NOT NULL DEFAULT '';
ALTER TABLE nc_program_floor_edits ADD COLUMN IF NOT EXISTS os_user TEXT NOT NULL DEFAULT '';
ALTER TABLE nc_program_floor_edits ADD COLUMN IF NOT EXISTS file_name TEXT NOT NULL DEFAULT '';
ALTER TABLE nc_program_floor_edits ADD COLUMN IF NOT EXISTS file_modified_at TIMESTAMPTZ;
