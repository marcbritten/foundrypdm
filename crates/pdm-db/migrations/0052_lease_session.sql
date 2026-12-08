-- Migration 0052: the session id in a lease.
--
-- A lease is held by a user, a workstation and an optional session id. Leases from before this
-- migration keep their user and workstation, with an empty session.
ALTER TABLE file_locks ADD COLUMN IF NOT EXISTS session TEXT NOT NULL DEFAULT '';
