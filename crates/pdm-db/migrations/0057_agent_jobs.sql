-- Migration 0057: agent jobs.
--
-- A job with `runner = 'agent'` is run by a signed-in desktop agent, not by the
-- server worker. The agent claims the job from a named pool with a lease, reports
-- progress, and finishes it with an optional result. The worker never takes these
-- jobs.
--
-- `lease_until` is set on each claim or progress report. When it passes, the job
-- goes back to the queue, or fails once `max_attempts` is used up.
--
-- `result` holds what the agent reports on success, as a JSON object.

ALTER TABLE jobs ADD COLUMN IF NOT EXISTS runner TEXT NOT NULL DEFAULT 'server';
ALTER TABLE jobs DROP CONSTRAINT IF EXISTS jobs_runner_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_runner_check CHECK (runner IN ('server', 'agent'));
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS pool TEXT NOT NULL DEFAULT '';
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS lease_until TIMESTAMPTZ;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS requested_by UUID REFERENCES users(id) ON DELETE SET NULL;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS claimed_by UUID REFERENCES users(id) ON DELETE SET NULL;
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS result JSONB;

CREATE INDEX IF NOT EXISTS idx_jobs_agent_queue
    ON jobs (org_id, pool, created_at) WHERE runner = 'agent' AND status = 'queued';
CREATE INDEX IF NOT EXISTS idx_jobs_agent_leases
    ON jobs (lease_until) WHERE runner = 'agent' AND status = 'running';
