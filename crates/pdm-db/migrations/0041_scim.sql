-- Leaver sync (SCIM). An identity provider pushes its users and groups over SCIM. The PDM keeps a
-- mirror row per pushed user and turns a linked user off when the provider disables or deletes it.
--
--   * users.disabled_by: who turned the user off. 'scim' lets SCIM turn the user on again. 'admin'
--     (or NULL on an older row) means an admin's disable, which SCIM never undoes.
--   * scim_users: one row per user that the provider sent. `linked_user_id` names the PDM user it
--     links to (set by the link rules). The link is cleared when that user is deleted.
--   * scim_groups: one row per group that the provider sent. Groups never change a PDM role.

ALTER TABLE users ADD COLUMN IF NOT EXISTS disabled_by TEXT NULL
    CHECK (disabled_by IN ('scim', 'admin'));

CREATE TABLE IF NOT EXISTS scim_users (
    id             UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id         UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    external_id    TEXT NULL,
    user_name      TEXT NOT NULL,
    email          TEXT NULL,
    active         BOOLEAN NOT NULL,
    linked_user_id UUID NULL REFERENCES users(id) ON DELETE SET NULL,
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS scim_users_org_user_name_key ON scim_users (org_id, lower(user_name));
CREATE UNIQUE INDEX IF NOT EXISTS scim_users_org_external_id_key ON scim_users (org_id, external_id)
    WHERE external_id IS NOT NULL;
-- One PDM user links to at most one mirror row.
CREATE UNIQUE INDEX IF NOT EXISTS scim_users_linked_user_key ON scim_users (linked_user_id)
    WHERE linked_user_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS scim_groups (
    id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id       UUID NOT NULL REFERENCES organizations(id) ON DELETE CASCADE,
    display_name TEXT NOT NULL,
    members      JSONB NOT NULL DEFAULT '[]',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS scim_groups_org_display_name_key ON scim_groups (org_id, lower(display_name));
