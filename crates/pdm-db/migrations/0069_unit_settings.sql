-- Migration 0069: per-user unit overrides.
--
-- The organization's default units live in organizations.settings->'units' (pdm_core::units):
-- the display, export/DXF and nesting units plus decimal places per unit. Lengths are stored in
-- millimetres; these settings only choose what the portal displays and what exports write.
-- A user may override the display and export units for themselves; a NULL column follows the
-- organization default.
CREATE TABLE IF NOT EXISTS user_unit_prefs (
    user_id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    display TEXT NULL CHECK (display IN ('mm', 'in')),
    export TEXT NULL CHECK (export IN ('mm', 'in')),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);