-- Migration 0048: what made an NC program, and the versions it was made from.
-- `generator` and `generator_version` name the CAM client that wrote the program. `warnings`
-- holds the messages the client raised while it made the program. A release needs an
-- acknowledge when there are warnings. `created_by` is the user who recorded the program.
-- `nc_program_inputs` pins each input version that the program was made from: the post, the
-- machine, the tool library, a template or a setup. The rows go with their program.

ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS generator TEXT;
ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS generator_version TEXT;
ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS warnings TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS created_by UUID REFERENCES users(id) ON DELETE SET NULL;

CREATE TABLE IF NOT EXISTS nc_program_inputs (
    nc_program_id   UUID NOT NULL REFERENCES nc_programs(id) ON DELETE CASCADE,
    role            TEXT NOT NULL CHECK (role IN ('post', 'machine', 'tool_library', 'template', 'setup')),
    item_id         UUID NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    file_version_id UUID NOT NULL REFERENCES file_versions(id) ON DELETE CASCADE,
    sha256          TEXT NOT NULL,
    PRIMARY KEY (nc_program_id, role, item_id)
);
