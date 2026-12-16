-- Release messages (issue #156 part 2). An org admin registers endpoints. The server sends each
-- release row of integration_outbox to each endpoint whose kinds match, signed with the endpoint's
-- secret, and records one delivery for each pair. The outbox row stays the queue entry, and its id
-- is the message id and the idempotency key. The number can change if another migration takes it first.
CREATE TABLE IF NOT EXISTS release_message_endpoints (
    id         UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id     UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    url        TEXT NOT NULL,
    -- The message kinds the endpoint gets: release.published, release.superseded, item.obsoleted.
    kinds      TEXT[] NOT NULL,
    enabled    BOOLEAN NOT NULL DEFAULT TRUE,
    -- The signing secret: sealed (sealed:v1:...) with the settings key when it is ready, plain otherwise.
    secret     TEXT NOT NULL,
    created_by UUID REFERENCES users(id) ON DELETE SET NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS release_message_endpoints_org_idx
    ON release_message_endpoints (org_id, created_at);

CREATE TABLE IF NOT EXISTS release_message_deliveries (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id       UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    outbox_id    UUID NOT NULL REFERENCES integration_outbox(id) ON DELETE CASCADE,
    endpoint_id  UUID NOT NULL REFERENCES release_message_endpoints(id) ON DELETE CASCADE,
    -- The message kind.
    kind         TEXT NOT NULL,
    -- The exact JSON body, made once when the outbox row is dispatched. Every try sends these bytes.
    body         TEXT NOT NULL,
    status       TEXT NOT NULL DEFAULT 'pending'
                 CHECK (status IN ('pending', 'delivered', 'failed')),
    -- Tries so far. A try counts when the worker claims the delivery.
    attempts     INTEGER NOT NULL DEFAULT 0,
    -- When the next try is due. While a try runs, the claim moves it forward (the lease).
    next_try_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- The HTTP status of the last try. NULL when the last try got no answer.
    last_status  INTEGER,
    -- Why the last try did not deliver: "HTTP 503", or the error class. Never the answer body.
    last_error   TEXT NOT NULL DEFAULT '',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at TIMESTAMPTZ,
    UNIQUE (outbox_id, endpoint_id)
);
CREATE INDEX IF NOT EXISTS release_message_deliveries_due_idx
    ON release_message_deliveries (endpoint_id, next_try_at) WHERE status = 'pending';
CREATE INDEX IF NOT EXISTS release_message_deliveries_org_idx
    ON release_message_deliveries (org_id, created_at DESC);

-- The worker reads the release rows that wait, oldest first.
CREATE INDEX IF NOT EXISTS integration_outbox_release_pending_idx
    ON integration_outbox (created_at, id)
    WHERE status = 'pending'
      AND (kind IN ('item.released', 'release.superseded')
           OR (kind = 'item.lifecycle_transitioned' AND payload->>'to' = 'obsolete'));
