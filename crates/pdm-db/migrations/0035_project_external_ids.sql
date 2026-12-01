-- Migration 0035: external IDs on projects.
--
-- An outside system (a CRM, an ERP, a project tracker) names a project by its own ID, so it can
-- find the project, read its released files and job status, and create projects that carry its ID.
-- A project holds at most one ID per system, and an ID names at most one project in the
-- organization, so a lookup by system and ID finds one project. The unique indexes serve the
-- lookups. The IDs go with the project when it is deleted.
CREATE TABLE IF NOT EXISTS project_external_ids (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id      UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    project_id  UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    system      TEXT NOT NULL,
    external_id TEXT NOT NULL,
    created_by  UUID REFERENCES users(id) ON DELETE SET NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    CONSTRAINT project_external_ids_org_system_id_key UNIQUE (org_id, system, external_id),
    CONSTRAINT project_external_ids_project_system_key UNIQUE (project_id, system)
);
