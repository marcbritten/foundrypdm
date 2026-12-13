-- Per-tool install settings (Settings › System): one record per bundled tool,
-- { "enabled": true, "repo": "owner/name", "version": "latest" }, under the
-- keys tool.cad_cli, tool.solidcraft_web, tool.dutchman, tool.pdfcraft and
-- tool.cadcraft. With no record the server keeps its old behaviour (upstream
-- repo, latest, enabled), so the records here only carry the values that
-- differ from the defaults: the Dutchman release channel moves into its
-- record. The auto-update switches stay as they are; right after this
-- migration the server pins the version of a tool whose switch was off to the
-- tag its installed build came from (best effort, see run_migrations).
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