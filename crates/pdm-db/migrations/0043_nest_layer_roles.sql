-- Nest layer roles: a nest part line may pin what each layer of its flat
-- pattern does on the nest: "cut" (through), "blind" (with a depth in mm,
-- router), "mark" (bend/etch, follows the part) or "ignore". The plan is an
-- array of {layer, role, depth_mm} in the file's own layer names; NULL means
-- the line relies on the name-based detection (layer_cut = "auto").
ALTER TABLE laser_nest_parts
    ADD COLUMN IF NOT EXISTS layer_roles JSONB;
