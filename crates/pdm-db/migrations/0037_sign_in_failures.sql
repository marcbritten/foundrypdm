-- Sign-in throttle: failed password checks, counted per account and per client address.
--
-- `key` is one of these forms:
--   `account:<email>`                  (no organization given in the request)
--   `account:<organization id>:<email>` (the account's own organization)
--   `account:name:<organization name>:<email>` (an organization name that does not exist)
--   `ip:<address>`                     (failures from one address in a window)
-- Account keys count consecutive failures. `locked_until` makes the next attempts wait. `held`
-- stops sign-in until an administrator clears it or sets a new password. A successful sign-in
-- clears the row for the key it used.
CREATE TABLE IF NOT EXISTS sign_in_failures (
    key          TEXT PRIMARY KEY,
    failures     INT NOT NULL DEFAULT 0,
    first_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    locked_until TIMESTAMPTZ,
    held         BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE INDEX IF NOT EXISTS sign_in_failures_last_at ON sign_in_failures (last_at);
