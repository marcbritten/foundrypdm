-- Migration 0060: interactive 3D model per version.
-- The worker's `preview.model` job exports the version's committed blob as an
-- OBJ mesh (`solvecraft-cli run --in <file> --out <model.obj>`, i.e. the
-- engine's `file.export` with an .obj output) and stores it content-addressed,
-- like thumbnails. Here we keep only its SHA-256 and byte size, the format
-- (`obj` today; glTF when the CLI gains a writer) and, when the export failed
-- for good, the reason (`model_error`, mirroring `thumbnail_error`) so the
-- portal shows why instead of an empty viewer. The mesh itself lives in the
-- content-addressed blob store and is served by `GET /versions/{id}/model`.

ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS model_sha256 TEXT;
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS model_size_bytes BIGINT;
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS model_format TEXT;
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS model_error TEXT;