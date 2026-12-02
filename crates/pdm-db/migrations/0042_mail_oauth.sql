-- Migration 0042: mail through a connected mailbox.
-- A mailbox connected by a browser sign-in: Google (Gmail API) or any OpenID Connect provider
-- (JMAP). The server keeps the refresh token sealed with the settings key and renews access tokens.

CREATE TABLE IF NOT EXISTS mail_oauth_connections (
    org_id               UUID PRIMARY KEY REFERENCES organizations(id) ON DELETE CASCADE,
    kind                 TEXT NOT NULL CHECK (kind IN ('google', 'oidc')),
    issuer               TEXT NOT NULL,
    client_id            TEXT NOT NULL,
    jmap_session_url     TEXT NOT NULL DEFAULT '',
    account_email        TEXT NOT NULL,
    refresh_token_sealed TEXT NOT NULL,
    access_token_sealed  TEXT NULL,
    access_expires_at    TIMESTAMPTZ NULL,
    status               TEXT NOT NULL CHECK (status IN ('ok', 'reconnect')),
    last_error           TEXT NULL,
    connected_by         UUID NULL REFERENCES users(id) ON DELETE SET NULL,
    connected_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS mail_oauth_flows (
    id                 UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id             UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    admin_user_id      UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    state_hash         TEXT NOT NULL UNIQUE,
    nonce              TEXT NOT NULL,
    pkce_verifier      TEXT NOT NULL,
    browser_hash       TEXT NOT NULL,
    kind               TEXT NOT NULL CHECK (kind IN ('google', 'oidc')),
    issuer             TEXT NOT NULL,
    client_id          TEXT NOT NULL,
    jmap_session_url   TEXT NOT NULL DEFAULT '',
    created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at         TIMESTAMPTZ NOT NULL,
    used_at            TIMESTAMPTZ NULL,
    handoff_hash       TEXT NULL UNIQUE,
    handoff_expires_at TIMESTAMPTZ NULL,
    result_sealed      TEXT NULL,
    collected_at       TIMESTAMPTZ NULL
);
CREATE INDEX IF NOT EXISTS mail_oauth_flows_created_at_idx ON mail_oauth_flows (created_at);
CREATE INDEX IF NOT EXISTS mail_oauth_flows_admin_idx ON mail_oauth_flows (admin_user_id, expires_at);
