-- Migration 0036: nest in cut-outs.
--
-- `nest_in_cutouts` is the per-run option (default off): when on, the engine
-- seats remaining part copies inside the open cut-outs of already-placed
-- parts, so a job can finish on fewer sheets. Placements record which
-- part/copy/hole they sit in, when they do.
ALTER TABLE laser_nests ADD COLUMN IF NOT EXISTS nest_in_cutouts BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE laser_nest_placements ADD COLUMN IF NOT EXISTS host_part_index INTEGER;
ALTER TABLE laser_nest_placements ADD COLUMN IF NOT EXISTS host_copy_index INTEGER;
ALTER TABLE laser_nest_placements ADD COLUMN IF NOT EXISTS host_hole_index INTEGER;
