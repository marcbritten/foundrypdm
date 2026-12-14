-- Per-tool install settings (Settings › System): one record per bundled tool,
-- { "enabled": true, "repo": "owner/name", "version": "latest" }, under the
-- keys tool.cad_cli, tool.solidcraft_web, tool.dutchman, tool.pdfcraft and
-- tool.cadcraft. With no record the server keeps its old behaviour (upstream
-- repo, latest, enabled), so the records here only carry the values that
-- differ from the defaults: the Dutchman release channel moves into its
-- record. The auto-update switches stay as they are; a tool whose switch was
-- off never downloaded or updated anything, so its record starts with the
-- Install switch off — the host admin turns it back on from Settings › System
-- when the tool should download again.
INSERT INTO host_settings (key, value)
SELECT t.key,
       jsonb_build_object(
           'enabled', true,
           'repo', t.repo,
           'version',
           CASE t.key
               WHEN 'tool.dutchman' THEN COALESCE(
                   (SELECT value #>> '{}' FROM host_settings WHERE key = 'dutchman_channel'),
                   'latest')
               ELSE 'latest'
           END
       )
FROM (VALUES
    ('tool.cad_cli', 'tangency-labs/solidcraft'),
    ('tool.solidcraft_web', 'tangency-labs/solidcraft'),
    ('tool.dutchman', 'dutchman-cad/dutchman'),
    ('tool.pdfcraft', 'storytold/pdfcraft'),
    ('tool.cadcraft', 'storytold/cadcraft')
) AS t(key, repo)
WHERE NOT EXISTS (SELECT 1 FROM host_settings hs WHERE hs.key = t.key);

-- A tool whose legacy auto-update switch (auto_update_* = false) was off: the
-- record's Install switch starts off, so the server never downloads or updates
-- it (the installed files stay). The switch rows stay where they are; the
-- legacy endpoint keeps them in step with the records.
UPDATE host_settings hs
SET value = jsonb_set(hs.value, '{enabled}', 'false'::jsonb),
    updated_at = now()
FROM (VALUES
    ('auto_update_cad_cli', 'tool.cad_cli'),
    ('auto_update_solidcraft_web', 'tool.solidcraft_web'),
    ('auto_update_dutchman', 'tool.dutchman'),
    ('auto_update_craft', 'tool.pdfcraft'),
    ('auto_update_craft', 'tool.cadcraft')
) AS s(switch_key, tool_key)
WHERE hs.key = s.tool_key
  AND (SELECT value FROM host_settings WHERE key = s.switch_key) = 'false'::jsonb;