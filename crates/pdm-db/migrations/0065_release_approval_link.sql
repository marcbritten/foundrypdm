-- A release made by approving a request records the request it came from
-- (file_revisions.approval_request_id), so the release feed can say who approved it.
-- NULL: a direct release that needed no approval. The request rows stay; they are never
-- deleted, so the link only ever points at a request that exists.
ALTER TABLE file_revisions ADD COLUMN IF NOT EXISTS approval_request_id UUID REFERENCES approval_requests(id) ON DELETE SET NULL;

-- The release feed pages the organization's releases by (released_at, id), and each entry's
-- state compares it with the item's latest release of the same kind.
CREATE INDEX IF NOT EXISTS file_revisions_release_order_idx ON file_revisions (released_at, id);
CREATE INDEX IF NOT EXISTS file_revisions_item_kind_order_idx ON file_revisions (item_id, kind, released_at DESC, id DESC);