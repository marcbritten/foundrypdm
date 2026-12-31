# Data Model

PostgreSQL. Migrations in `crates/pdm-db/migrations/` (applied on boot, tracked in `schema_migrations`).
UUID PKs; `org_id` on every tenant-scoped table. Postgres 13+.

## Migrations
- `0001_init.sql` — the full schema (catalog, files/versions/locks, plus BOM/change/lifecycle/
  approval/material tables for the target model).
- `0002_thumbnails.sql` — `file_versions.thumbnail_sha256`, `.thumbnail_size_bytes`.
- `0003_client_settings.sql` — `client_settings` (per-user jsonb Prefs payload).
- `0004_comments.sql` — `item_comments` + index.
- `0027_org_branding.sql` — `org_branding_assets` (an organization's branding images).
- `0038_outside_accounts.sql`: `users.kind` and the `project_members` table (outside accounts).
- `0039_password_links.sql`: `password_links`, the one-time password links. Only the token's hash is stored.
- `0061_part_documents.sql`: `items.document_of`, `document_links` and `release_documents` (part
  documents and what a release pins), and `approval_requests.release_documents` (the documents a
  release request would pin, captured when the request is made); the file-name trigger leaves
  documents of a part out of the folder-tree name namespace.
- `0068_item_outputs.sql` — `item_outputs`, the registry of generated outputs (issue #86): one
  append-only row per generated file (flat pattern DXF, STEP, PDF) with its exact source version,
  the inputs the generator saw and whether a person attached it by hand.
- `0074_release_drawings.sql`: `item_outputs.revision_id` and `item_outputs.drawing`, the release
  and the drawing of a release PDF, with a unique index on `(revision_id, source_version_id,
  drawing)`, and an index on the release of each `drawing.pdf` job.
- `0075_release_drawings_message.sql`: a partial index on the waiting `release.drawings` rows of `integration_outbox`.

## Tenancy & identity
- **organizations** — top-level tenant. `settings` (JSONB) holds org-wide settings, one top-level
  key each; `settings->'branding'` = `{ display_name, show_name_with_logo, favicon_from_logo,
  colors: { theme: { token: "#rrggbb" } } }` (validated against the allow-lists in
  `crates/pdm-core/src/branding.rs`). `settings->'release_required_properties'` holds the rules of the required properties of a production release: an object with `part`, `assembly` and `drawing`, each `{ mode, keys }`. Missing means every rule is off.
- **org_branding_assets** — branding images, one per `(org_id, kind)`; `kind` `logo` (`icon` is
  reserved), `mime` `image/png` or `image/webp`, `bytes` (≤ 256 KiB), `sha256`, `width`/`height`
  (16–2048), `updated_at`, `updated_by`. Kept in the database rather than the blob store because
  the unauthenticated sign-in page reads them and blob keys have no organization scope; deleted
  with the organization.
- **users** — `org_id`, `email` (unique per org), `display_name`, `password_hash` (Argon2id, optional),
  `role` (`viewer`|`editor`|`admin`), `active`, `is_host_admin` (may change what the whole server
  shares; `0029_host_admin.sql`), `kind` (`staff` or `outside`, default `staff`, from
  `0038_outside_accounts.sql`).
  An outside account has the role `viewer`. A check constraint (`users_outside_are_viewers`) enforces it.
- **project_members**: `(project_id, user_id)` primary key, `granted_by`, `granted_at`. It lists
  the outside accounts that may see a project. Staff accounts see every project and have no rows
  here. Rows are removed with the project or the account. The API removes them when an account
  becomes staff (`0038_outside_accounts.sql`).
- **host_settings** — server-wide `key` → `value` jsonb: `dutchman_channel`, `gpu_policy`
  (`0029_host_admin.sql`).
- **api_tokens** — bearer tokens, stored SHA-256; scoped to user/service-account. `kind`: `web` for
  a password sign-in (expires), `api` for every other token.
- **service_accounts** — non-interactive credentials.
- **groups / roles / permissions / memberships** — full RBAC model (schema present, Phase-1 uses `users.role`).

## Catalog
- **projects** — `org_id`, `name`, `description`, `image_data` (optional cover: a JPEG `data:` URL
  fitted inside 800×200 px, no upscaling; list and get queries do not read the bytes — `has_image`
  is computed from `image_data IS NOT NULL`, and `GET /projects/{id}/cover` serves the file),
  `main_assembly_id` (FK → `items`; the project's main assembly — the BOM root and, when set, the
  source of the project's cover image, `0017_main_assembly.sql`). List and get also return
  `cover_item_ids`, which is not a column: up to four live item ids in that project whose head
  version has a thumbnail, newest first, and only when `main_assembly_id` and `image_data` are
  both null. The portal draws those thumbnails as a collage. The query reads no thumbnail bytes.
- **folders** — `org_id`, `project_id`, `parent_id` (nested), `name`.
- **items** — a part/document: `org_id`, `project_id`, `folder_id`, `part_number`, `classification`,
  `description`, `owner_id`, `lifecycle_state`.
- **number_sequences** — atomic per-classification part-number counters (e.g. `SC-000001`).
- **properties** — typed key/value attributes on items.

## Files & versions (the core)
- **files** — one per item: `item_id`, `filename`, `mime_type`.
- **file_blobs** — content-addressed: `org_id`, `sha256`, `size_bytes`, storage key.
- **file_versions** — `file_id`, `seq` (monotonic per-save counter), `version` (major version,
  bumped only on an explicit "save as new version"), `revision` (per-save counter within the
  major version; e.g. V2 - R5 is the fifth save inside version 2), `blob_id`, `author_id`,
  `commit_message`, `base_version_id` (for conflict detection), `native_format`, `measurements`
  (jsonb, from the worker), `thumbnail_sha256`/`thumbnail_size_bytes` (a blob, PNG preview), `committed_at`.
- **file_revisions** — named labels onto versions (`label`, e.g. `A`, `B`, `REL-1`).
- **item_outputs** — the item's generated outputs (issue #86, the vault layout's `outputs/`
  folder): `org_id`, `item_id`, `kind` (`flat_pattern_dxf`|`step`|`pdf`), `sha256`, `size_bytes`,
  `source_version_id` (the exact version the file was generated from), `origin`
  (`generated`|`uploaded`), `generator`, `inputs` (jsonb snapshot of what the generator saw) and
  `created_at`. Rows are never updated or deleted: regenerating appends, so an output whose source
  version was released keeps its own row and stays pinned to that release. Staleness (source no
  longer head, inputs changed) and tamper state (the blob no longer hashes to the recorded
  SHA-256) are computed when outputs are read, not stored. `flat_pattern_artifacts` (0021) stays
  the nesting resolution's table; this registry is the provenance view. Two columns link a
  release PDF: `revision_id` (the release, null for other outputs) and `drawing` (the drawing's id
  inside its file). A release PDF goes with the drawing version it was made from, so a hard delete of that drawing is refused while another item's release holds the PDF.
- **file_references** — cross-document refs (`pdm://`), where-used.
- **file_locks** — exclusive checkout: `item_id`, `user_id`, `workstation`, `lease_expires_at`.

## Impact and re-link (issue #184)
The impact view and the re-link add no tables: they read and write the tables above.
`GET /items/{id}/impact` reads `version_references` (the using head's rows: which version of the
item it pins, its kind and count), `version_unresolved_references` (the links held by name that
match the item's file name or path), and the manufacturing and document tables behind
`where_used`. `POST /items/{id}/relink` never edits an old version: for each user that qualifies it
writes the next `file_versions` row (the same `blob_id`, the next `seq`), its `version_references`
(the head's, with every reference to the item merged onto the target version) and its
`version_unresolved_references` (carried over), plus an `item.relinked` audit row. A rename
(`PUT /items/{id}` with `part_number`) touches `items.part_number` only, so the references, which
name versions and never part numbers, stay intact.

## Part documents (issue #83)
A part's documents come in two kinds, and a release pins their exact versions.
- **items.document_of** (`0061_part_documents.sql`) — the part an item is a document of. An owned
  document is stored under its part: it is hidden from the item lists, search and counts (it stays
  reachable by id), and it goes with the part when the part is deleted. It has no `path_key`, so it
  never joins the folder-tree name namespace.
- **document_links** — a part's link to a shared document: `org_id`, `item_id` (the part),
  `document_id` (the document item), `role` (`datasheet`, …, `document` by default), `created_by`,
  `created_at`; unique per `(item_id, document_id)`, and an item never links to itself. The link
  names the document by its id, never by its path, so moving the document keeps every link working.
  Both sides cascade: deleting a part removes its links, deleting a document removes its links.
- **release_documents** — what a release pinned: one row per owned or shared document of the
  released part, at the head version it had at release time (`revision_id` → `file_revisions`,
  `version_id` → `file_versions`, plus `role`, `shared`, `filename`, `seq`, `sha256`). The version
  id is a deferred foreign key, so an item whose version a release pinned cannot be hard-deleted
  alone (409 `version_in_use`, like `version_references`, or `release_pdf_in_use` when the release
  has a PDF made from it). A project delete answers 409 `project_version_in_use` when the project
  holds the document and the released part is outside it. A later version of a document never touches
  an earlier release. Rows live exactly as long as their revision.
- **approval_requests.release_documents** (`0061_part_documents.sql`) — the documents a release
  request would pin, captured when the request is made (the same shape a pin row carries).
  Approving the request pins exactly what the approver saw; a document added, removed or checked in
  since the request refuses the approve (409 `release_documents_changed`), the way a values change
  refuses it with `release_values_changed`. NULL for a request with no release, or made before part
  documents: those pin the part's documents at approval.

The folder-backed vault (`docs/vault-folder-tree.md`, pilot in `crates/pdm-vault`) makes the mounted
directory tree authoritative — an item is a folder with an `item.toml`, versions in `.history/`,
releases in `revisions/<label>/` — and treats this database as an index that can be rebuilt from
the tree (`pdm-cli vault reindex`) and migrated to/from it (`pdm-cli vault export`,
`pdm-cli vault verify`).

## Release BOM (issue #220)
A release writes its BOM in the same transaction. **release_bom_lines** (`0073_release_bom.sql`) holds
one row for each reference of the released version (`child_item_id`, `child_version_id`, `child_seq`,
`kind`, `occurrences`, `part_number`, `description`) and one row for each name that the PDM does not
hold (`name`, `kind`, `occurrences`). A row also freezes the child's release at that moment
(`child_revision_id`, `child_revision_label`, `child_revision_kind`). The child version id is a
deferred foreign key, so a pinned version cannot be hard-deleted alone (409 `version_in_use`). A
project delete answers 409 `project_version_in_use` when the project holds the child and the released
item is outside it. Rows live exactly as long as their revision. A later release of a child does not
change them.
**file_revisions.bom_recorded_at** and **file_revisions.bom_source** say when the release wrote its
BOM and how (`release`). NULL means no BOM was recorded. Warnings, the newer release, `has_children`
and `obsolete` are computed when a route reads them, not stored. `GET /versions/{id}/bom` computes the
same lines from `version_references` and `version_unresolved_references` for a version now.

**BOM types (migration 0077).** `version_references` and `version_unresolved_references` hold four counts,
`phantom_count`, `reference_count`, `purchased_count` and `inseparable_count`. The uses of `normal` are the
occurrences that the four leave. A table check keeps each count at 0 or more, and their sum at most
`occurrences`. `file_versions.own_bodies` is true, false, or NULL when the client did not say.
`release_bom_lines` has `bom_type` (default `normal`) and `counted` (default true). A line with `counted`
false is a reference, or a phantom with no row. Old rows count as `normal`, so no old release changes.
A release writes the lines of its walk, so the contents of a phantom are frozen at the release.

## Target-model tables (present, not yet wired)
- **BOM:** `bom_snapshots` (+ `file_references`).
- **Change management:** `change_requests`, `change_orders`, `change_notices`, `change_affected_items`.
- **Lifecycle:** `lifecycle_definitions`, `lifecycle_states`, `lifecycle_transitions`.
- **Approvals:** `approval_requests`, `approval_decisions`.
- **Materials:** `materials`.
- **Audit:** `audit_events` (immutable; `action`, `object_type`, `object_id`, `actor_id`, `detail`).
- **Jobs:** `jobs` + `job_attempts` (the worker queue: `kind`, `payload`, state, attempts). A job
  the organization ends settles to `cancelled`; `jobs.cancel_requested` carries the pending end on a
  running job until the worker kills its process.
- **Integration:** `integration_outbox` (event outbox for fan-out / webhooks).

## Invariants
- A version row is **immutable** once created; the head per item = max `seq`.
- Every check-in creates a new `file_versions` row: a plain save is the next `revision` of the
  current `version`; "save as new version" bumps `version` and resets `revision` to 1.
- Check-in is rejected (409) if `base_version` (a `seq`) is stale or the blob's stored SHA doesn't verify.
- NC programs are flagged `outdated` only when a new major version is checked in; revisions
  within a version stay compatible with the same manufacturing chain.
- Part numbers are unique within their classification; allocation is atomic.
- Org isolation: every read/write is filtered by the caller's `org_id`.

> Manufacturing / CAM tables (machines, tool library, setups, NC programs, inspection) are **not in the
> schema yet** — the target model is in `docs/manufacturing.md`.
