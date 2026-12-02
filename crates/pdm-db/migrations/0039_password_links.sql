-- One-time password links.
--
-- An invitation, or a new password an administrator sends, is a link to choose a password instead
-- of a password in the mail. Only the token's SHA-256 is stored. A link works once and until it
-- expires. A new link for the same user voids the unused ones. Using one ends the user's web
-- sign-ins.
CREATE TABLE IF NOT EXISTS password_links (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id     UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    org_id      UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    purpose     TEXT NOT NULL CHECK (purpose IN ('invite', 'reset')),
    token_hash  TEXT NOT NULL UNIQUE,
    created_by  UUID REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ NOT NULL,
    used_at     TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS password_links_user ON password_links (user_id);
