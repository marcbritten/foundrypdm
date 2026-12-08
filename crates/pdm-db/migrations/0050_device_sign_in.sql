-- Device sign-in for desktop clients.
--
-- A desktop client starts a request and shows the user a short code. A user who is signed in to
-- the portal approves that code. The client then collects a sign-in token. Requests are kept in
-- this table, so they survive a restart. Only a hash of the client's secret device code is stored.
-- No token exists while the request waits. The token is made when the approved client collects it,
-- once.

CREATE TABLE IF NOT EXISTS device_logins (
    id               UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    device_code_hash TEXT NOT NULL UNIQUE,
    user_code        TEXT NOT NULL UNIQUE,
    -- The client's own description of itself, shown when approving. The client sends it, so it is
    -- untrusted text.
    client           TEXT NOT NULL DEFAULT '',
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at       TIMESTAMPTZ NOT NULL,
    approved_by      UUID REFERENCES users(id) ON DELETE CASCADE,
    approved_at      TIMESTAMPTZ,
    denied_at        TIMESTAMPTZ,
    collected_at     TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS device_logins_expires_idx ON device_logins (expires_at);
