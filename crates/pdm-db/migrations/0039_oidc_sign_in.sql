-- Company sign-in through an OpenID Connect provider.
--
--   * users.sign_in: how a user signs in. 'password' (every existing user) or 'sso' (the company
--     sign-in). An outside account always uses a password, so the second check refuses an
--     outside account with sso.
--   * user_identities: the link between a PDM user and one provider account (issuer + subject).
--     A link made by an admin's rule waits (confirmed_at NULL) until another admin confirms it.
--   * oidc_flows: one sign-in attempt, from the start call to the hand-off. The state, the
--     browser secret and the hand-off are stored as SHA-256 hex hashes. The nonce and the PKCE
--     verifier are stored as they are: they live 10 minutes, are used once and never returned.

ALTER TABLE users ADD COLUMN IF NOT EXISTS sign_in TEXT NOT NULL DEFAULT 'password'
    CHECK (sign_in IN ('password', 'sso'));

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'users_outside_sign_in_password') THEN
        ALTER TABLE users ADD CONSTRAINT users_outside_sign_in_password
            CHECK (kind <> 'outside' OR sign_in = 'password');
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS user_identities (
    id            UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id       UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    issuer        TEXT NOT NULL,
    subject       TEXT NOT NULL,
    email_at_link TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    confirmed_at  TIMESTAMPTZ NULL,
    confirmed_by  UUID NULL REFERENCES users(id) ON DELETE SET NULL,
    UNIQUE (issuer, subject),
    UNIQUE (user_id, issuer),
    CONSTRAINT user_identities_not_self_confirmed CHECK (confirmed_by IS NULL OR confirmed_by <> user_id)
);

CREATE TABLE IF NOT EXISTS oidc_flows (
    id                 UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    state_hash         TEXT NOT NULL UNIQUE,
    nonce              TEXT NOT NULL,
    pkce_verifier      TEXT NOT NULL,
    browser_hash       TEXT NOT NULL,
    return_path        TEXT NOT NULL,
    client_addr        TEXT NOT NULL,
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at         TIMESTAMPTZ NOT NULL,
    used_at            TIMESTAMPTZ NULL,
    handoff_hash       TEXT NULL UNIQUE,
    handoff_expires_at TIMESTAMPTZ NULL,
    user_id            UUID NULL REFERENCES users(id) ON DELETE CASCADE,
    collected_at       TIMESTAMPTZ NULL
);
CREATE INDEX IF NOT EXISTS oidc_flows_client_addr_idx ON oidc_flows (client_addr, expires_at);
CREATE INDEX IF NOT EXISTS oidc_flows_created_at_idx ON oidc_flows (created_at);
