-- Whether the client that made a version reported the versions and names that it uses.
-- true: the check-in body had `references` or `unresolved_references`, also as an empty list.
-- false: it had neither (a portal upload, or a design whose links did not read).
-- NULL: the version was made before this column.
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS references_reported BOOLEAN;
