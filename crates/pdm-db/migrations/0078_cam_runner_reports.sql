-- CAM runners report their pool and sheet-template tools when they ask for
-- work, so the Build router programs dialog can offer lists instead of
-- typed tool names. One row per runner; last_seen is the report time.
CREATE TABLE cam_runner_reports (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id uuid NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    pool text NOT NULL,
    runner_id text NOT NULL,
    tools jsonb,
    last_seen timestamptz NOT NULL DEFAULT now(),
    UNIQUE (org_id, pool, runner_id)
);
