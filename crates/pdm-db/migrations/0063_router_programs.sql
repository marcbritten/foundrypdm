-- Migration 0063: the immutable nest sheet and the exact part versions placed on it.
-- Numbered 0063, not the 0061 this was first written as: 0061 and 0062 were taken by
-- other open pull requests while this one was in review. The column is added
-- IF NOT EXISTS because the test server database already applied this migration
-- under version 61 (branch test-card-52-53), so renumbering must not break a
-- redeploy: the old 61 row stays, and this one is a no-op there.
ALTER TABLE nc_programs ADD COLUMN IF NOT EXISTS router_sheet JSONB;
