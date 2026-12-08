-- Name rules for projects, folders and files.
--
-- A name is 1 to 255 bytes, has no control character and none of <>:"/\|?*, does not end in a
-- dot or a space, is not . or .., and is not a reserved Windows device name (CON, COM1, ...),
-- also with an extension. The API checks these rules before each write. This migration makes
-- the case rule (names that differ only by case are one name) true in the database too.
--
-- Each name gets a key, the lower-case name. A unique index on the key, where the key is not
-- null, refuses a second name with the same key in one place. A key stays null on purpose when
-- old data breaks a rule or clashes with an older name. Such a row gets no key, and the upgrade
-- does not stop. The admin list GET /paths/problems shows these rows.

-- 1. Key columns. Null means no key.
ALTER TABLE projects ADD COLUMN IF NOT EXISTS name_key TEXT;
ALTER TABLE folders ADD COLUMN IF NOT EXISTS name_key TEXT;
ALTER TABLE items ADD COLUMN IF NOT EXISTS path_key TEXT;

-- 2. The rules 1 to 4, as SQL. Rule 5 (case) is the unique indexes below.
CREATE OR REPLACE FUNCTION pdm_name_ok(n TEXT) RETURNS boolean
LANGUAGE sql IMMUTABLE AS $$
  SELECT n IS NOT NULL
    AND octet_length(n) BETWEEN 1 AND 255
    AND n !~ E'[\\x01-\\x1f\\x7f-\\x9f]'
    AND translate(n, '<>:"/\|?*', '') = n
    AND n !~ '[. ]$'
    AND n NOT IN ('.', '..')
    AND upper(rtrim(split_part(n, '.', 1), ' ')) NOT IN ('CON', 'PRN', 'AUX', 'NUL')
    AND upper(rtrim(split_part(n, '.', 1), ' ')) !~ '^(COM|LPT)[1-9]$'
$$;

-- 3. Backfill. The oldest name of each case-equal group in one place gets the key, and only when
--    the name passes the rules. Every other name in the group stays null.
UPDATE projects p SET name_key = k.key
  FROM (SELECT DISTINCT ON (org_id, lower(name)) id, lower(name) AS key, name
          FROM projects
         ORDER BY org_id, lower(name), created_at, id) k
 WHERE p.id = k.id
   AND pdm_name_ok(k.name);

UPDATE folders f SET name_key = k.key
  FROM (SELECT DISTINCT ON (project_id, COALESCE(parent_id, '00000000-0000-0000-0000-000000000000'::uuid), lower(name))
               id, lower(name) AS key, name
          FROM folders
         ORDER BY project_id, COALESCE(parent_id, '00000000-0000-0000-0000-000000000000'::uuid), lower(name),
                  created_at, id) k
 WHERE f.id = k.id
   AND pdm_name_ok(k.name);

-- An item's key is the lower-case file name. The item must have a file, and no folder beside it
-- may have the same key.
UPDATE items i SET path_key = k.key
  FROM (SELECT DISTINCT ON (it.project_id, COALESCE(it.folder_id, '00000000-0000-0000-0000-000000000000'::uuid),
                            lower(f.filename))
               it.id, it.project_id, it.folder_id, lower(f.filename) AS key, f.filename AS file_name
          FROM items it
          JOIN files f ON f.item_id = it.id
         WHERE f.filename <> ''
         ORDER BY it.project_id, COALESCE(it.folder_id, '00000000-0000-0000-0000-000000000000'::uuid),
                  lower(f.filename), it.created_at, it.id) k
 WHERE i.id = k.id
   AND pdm_name_ok(k.file_name)
   AND NOT EXISTS (SELECT 1 FROM folders fo
                    WHERE fo.project_id = k.project_id
                      AND fo.parent_id IS NOT DISTINCT FROM k.folder_id
                      AND lower(fo.name) = k.key);

-- 4. Unique indexes on the keys. The backfill gives at most one key per group, so these build.
CREATE UNIQUE INDEX IF NOT EXISTS projects_name_key_unique ON projects (org_id, name_key)
  WHERE name_key IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS folders_name_key_unique ON folders
  (project_id, COALESCE(parent_id, '00000000-0000-0000-0000-000000000000'::uuid), name_key)
  WHERE name_key IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS items_path_key_unique ON items
  (project_id, COALESCE(folder_id, '00000000-0000-0000-0000-000000000000'::uuid), path_key)
  WHERE path_key IS NOT NULL;

-- 5. Triggers for new writes. Each one that touches a folder, a file or an item takes the
--    project's lock first, so a folder and a file with one name cannot be made at the same time.

-- Projects: the key follows the name.
CREATE OR REPLACE FUNCTION pdm_projects_name_key() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  -- Only a new name sets the key. A save that keeps an old name keeps its key, also a null one.
  IF TG_OP = 'INSERT' OR NEW.name IS DISTINCT FROM OLD.name THEN
    NEW.name_key := lower(NEW.name);
  END IF;
  RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS projects_name_key ON projects;
CREATE TRIGGER projects_name_key BEFORE INSERT OR UPDATE OF name ON projects
  FOR EACH ROW EXECUTE FUNCTION pdm_projects_name_key();

-- Folders: the key follows the name. A folder cannot take the name of an item file in its place.
CREATE OR REPLACE FUNCTION pdm_folders_name_key() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  -- Only a new name or a new place sets the key. A save that changes neither keeps the key.
  IF TG_OP = 'UPDATE' AND NEW.name IS NOT DISTINCT FROM OLD.name
     AND NEW.parent_id IS NOT DISTINCT FROM OLD.parent_id
     AND NEW.project_id IS NOT DISTINCT FROM OLD.project_id THEN
    RETURN NEW;
  END IF;
  PERFORM pg_advisory_xact_lock(hashtext('pdm-names:' || NEW.project_id::text));
  NEW.name_key := lower(NEW.name);
  IF EXISTS (SELECT 1 FROM items
              WHERE project_id = NEW.project_id
                AND folder_id IS NOT DISTINCT FROM NEW.parent_id
                AND path_key = NEW.name_key) THEN
    RAISE EXCEPTION 'a file named % is already in this folder', NEW.name
      USING ERRCODE = 'unique_violation', CONSTRAINT = 'folder_file_name_clash';
  END IF;
  RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS folders_name_key ON folders;
CREATE TRIGGER folders_name_key BEFORE INSERT OR UPDATE OF name, parent_id, project_id ON folders
  FOR EACH ROW EXECUTE FUNCTION pdm_folders_name_key();

-- Files: the item's key follows the file name. A file cannot take the name of a folder in its place.
CREATE OR REPLACE FUNCTION pdm_files_path_key() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
  v_project UUID;
  v_folder UUID;
  v_key TEXT := NULLIF(lower(NEW.filename), '');
BEGIN
  IF TG_OP = 'UPDATE' AND NEW.filename IS NOT DISTINCT FROM OLD.filename THEN
    RETURN NULL;
  END IF;
  SELECT project_id, folder_id INTO v_project, v_folder FROM items WHERE id = NEW.item_id;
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

DROP TRIGGER IF EXISTS files_path_key ON files;
CREATE TRIGGER files_path_key AFTER INSERT OR UPDATE OF filename ON files
  FOR EACH ROW EXECUTE FUNCTION pdm_files_path_key();

-- Items: a move cannot put a file beside a folder of its name.
CREATE OR REPLACE FUNCTION pdm_items_check_place() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.folder_id IS NOT DISTINCT FROM OLD.folder_id AND NEW.project_id IS NOT DISTINCT FROM OLD.project_id THEN
    RETURN NEW;
  END IF;
  PERFORM pg_advisory_xact_lock(hashtext('pdm-names:' || NEW.project_id::text));
  IF NEW.path_key IS NOT NULL AND EXISTS (SELECT 1 FROM folders
                                           WHERE project_id = NEW.project_id
                                             AND parent_id IS NOT DISTINCT FROM NEW.folder_id
                                             AND lower(name) = NEW.path_key) THEN
    RAISE EXCEPTION 'a folder named % is already in this folder', NEW.path_key
      USING ERRCODE = 'unique_violation', CONSTRAINT = 'folder_file_name_clash';
  END IF;
  RETURN NEW;
END $$;

DROP TRIGGER IF EXISTS items_check_place ON items;
CREATE TRIGGER items_check_place BEFORE UPDATE OF folder_id, project_id ON items
  FOR EACH ROW EXECUTE FUNCTION pdm_items_check_place();
