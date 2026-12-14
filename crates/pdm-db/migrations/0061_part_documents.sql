-- Part documents (issue #83): documents a part owns and documents parts share.
--
-- An owned document is an item stored under a part: items.document_of names the part it belongs
-- to. Owned documents are hidden from the item lists (they are browsed from the part's file
-- list) and go with the part when it is deleted. A shared document is a regular item kept in
-- one managed place; parts link to it by its id (document_links), so moving it keeps every
-- link working and its where-used lists every part that links to it.
--
-- A release pins the exact version of every document the part owns or links: release_documents
-- records each pinned version at release time, the way nc_program_inputs pins its inputs. The
-- version id is a deferred foreign key, so an item whose version a release pins cannot be
-- hard-deleted alone (the same rule as version_references); replacing a document with a new
-- version leaves earlier releases and their pins untouched.

-- 1. Ownership. A document of a part points at the part; the part owns it.
ALTER TABLE items ADD COLUMN IF NOT EXISTS document_of UUID REFERENCES items(id) ON DELETE CASCADE;
CREATE INDEX IF NOT EXISTS items_document_of_idx ON items (document_of) WHERE document_of IS NOT NULL;

-- An owned document is not a place in the folder tree: it has no path key, so it never joins
-- the (project, folder, path_key) namespace and can never clash with a file or folder name.
CREATE OR REPLACE FUNCTION pdm_files_path_key() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
  v_project UUID;
  v_folder UUID;
  v_doc UUID;
  v_key TEXT := NULLIF(lower(NEW.filename), '');
BEGIN
  IF TG_OP = 'UPDATE' AND NEW.filename IS NOT DISTINCT FROM OLD.filename THEN
    RETURN NULL;
  END IF;
  SELECT project_id, folder_id, document_of INTO v_project, v_folder, v_doc
    FROM items WHERE id = NEW.item_id;
  IF v_doc IS NOT NULL THEN
    -- A document under a part lives in the part's file list, not in the folder tree.
    RETURN NULL;
  END IF;
  PERFORM pg_advisory_xact_lock(hashtext('pdm-names:' || v_project::text));
  IF v_key IS NOT NULL AND EXISTS (SELECT 1 FROM folders
                                    WHERE project_id = v_project
                                      AND parent_id IS NOT DISTINCT FROM v_folder
                                      AND lower(name) = v_key) THEN
    RAISE EXCEPTION 'a folder named % is already in this folder', NEW.filename
      USING ERRCODE = 'unique_violation', CONSTRAINT = 'folder_file_name_clash';
  END IF;
  UPDATE items SET path_key = v_key WHERE id = NEW.item_id;
  RETURN NULL;
END $$;

-- 2. Shared documents: a link from a part to a document item kept elsewhere. The link names
-- the document by its id, never by its path, so a move keeps it working.
CREATE TABLE IF NOT EXISTS document_links (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id      UUID NOT NULL,
    item_id     UUID NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    document_id UUID NOT NULL REFERENCES items(id) ON DELETE CASCADE,
    role        TEXT NOT NULL DEFAULT 'document',
    created_by  UUID REFERENCES users(id),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (item_id, document_id),
    CHECK (item_id <> document_id)
);
CREATE INDEX IF NOT EXISTS document_links_document_idx ON document_links (document_id);

-- 3. What a release pinned: one row per owned or shared document of the released part, at the
-- exact version its head was at release time. item_id and document_id are kept as plain ids:
-- the row lives exactly as long as its revision, and the pinned version outlives nothing that
-- would delete it (the deferred foreign key refuses it).
CREATE TABLE IF NOT EXISTS release_documents (
    id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id      UUID NOT NULL,
    revision_id UUID NOT NULL REFERENCES file_revisions(id) ON DELETE CASCADE,
    item_id     UUID NOT NULL,
    document_id UUID NOT NULL,
    version_id  UUID NOT NULL REFERENCES file_versions(id) DEFERRABLE INITIALLY DEFERRED,
    role        TEXT NOT NULL DEFAULT 'document',
    shared      BOOLEAN NOT NULL DEFAULT false,
    filename    TEXT NOT NULL DEFAULT '',
    seq         INTEGER NOT NULL,
    sha256      TEXT NOT NULL DEFAULT '',
    pinned_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS release_documents_revision_idx ON release_documents (revision_id);
CREATE INDEX IF NOT EXISTS release_documents_version_idx ON release_documents (version_id);

-- 4. What a release request would pin: the part's documents at the head versions the request
-- saw, captured when the request is made. Approving a request pins exactly what the approver
-- saw; approving after a document was added, removed or checked in is refused with
-- release_documents_changed, the way a values change refuses the approve (release_snapshot).
-- NULL for a request made before this column, or with no release: those pin at approval.
ALTER TABLE approval_requests ADD COLUMN IF NOT EXISTS release_documents JSONB;