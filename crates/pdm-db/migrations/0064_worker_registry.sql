-- Migration 0064: the worker registry (issue #135, remote Servers / Containers).
-- Background jobs live in the Postgres queue and every worker process claims
-- them. A worker on another server or container is just another worker of the
-- same queue; this table lets it register itself (name, the job kinds it
-- claims, its build and host, a heartbeat) so the System panel can show which
-- workers are alive and what they take. Kinds empty = the worker claims every
-- server job kind, which is what a worker without PDM_WORKER_KINDS does.

CREATE TABLE IF NOT EXISTS workers (
    name          TEXT PRIMARY KEY,
    kinds         TEXT[] NOT NULL DEFAULT '{}',
    build         TEXT NOT NULL DEFAULT '',
    host          TEXT NOT NULL DEFAULT '',
    last_seen     TIMESTAMPTZ NOT NULL DEFAULT now(),
    registered_at TIMESTAMPTZ NOT NULL DEFAULT now()
);