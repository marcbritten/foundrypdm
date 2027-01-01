-- Filler parts: a nest part line that is not demand. Its copies only take the space the other
-- parts leave on the sheets (cut-outs and gaps), and `quantity` is the most copies to place.
ALTER TABLE laser_nest_parts
    ADD COLUMN IF NOT EXISTS filler BOOLEAN NOT NULL DEFAULT FALSE;
