# API Specification

HTTP/JSON, bearer-token auth (except `/version`, `/capabilities`, `/healthz`, `/readyz`, `/auth/login`,
`/auth/device/start`, `/auth/device/token` and the sign-in page's `/public/branding`,
`/public/branding.css` and `/public/branding/logo`). All
tenant-scoped routes operate in the caller's `org_id`. Errors: `4xx/5xx` with body
`{ "error": { "code", "reason", "message" } }` (some include structured detail, e.g. check-in conflict).
`reason` is `null` unless the error has a fixed reason code, such as the settings key codes under
`PUT /settings/mail`.
Base URL in the dev image: `http://<host>:8080`.

## Endpoints (as implemented, `crates/pdm-api/src/routes.rs`)

### Liveness / identity
- `GET /healthz`, `GET /readyz` — probes.
- `GET /version` — public. `{ name, version, build, commit, built_at }`. `build` = test-build tag
  (`PDM_BUILD_TAG`, e.g. `V.01-03`), `commit` baked at build (`PDM_GIT_COMMIT`).
- `GET /capabilities`: public. `{ api, version, features, tools }`. `api` is the API version, an integer (now `1`).
  It rises only for a change that breaks existing clients. `features` is a sorted list of the optional features
  that the server has now: `bom_types`, `company_sign_in` (only when company sign-in is set up), `device_sign_in`,
  `events_stream`, `item_impact`, `item_paths`, `item_relink`, `laser_nests`, `lease_holders`,
  `nc_programs`, `part_documents`, `preliminary_release`, `preview_model`, `references_reported`, `release_bom`, `release_bom_check`, `release_bom_compare`, `release_bom_flat`, `release_messages`, `release_required_properties`, `unresolved_references` and `version_references`. A client keeps its old behavior for a feature that is not in the list. `tools` maps each bundled tool's API name (`cad-cli`, `solidcraft-web`, `dutchman`, `pdfcraft`, `cadcraft`) to `{ enabled, installed }`: the Install switch from Settings › System and whether its files are on this host.
- `POST /auth/login` — `{ username, password, org? }` → `{ token, user, org, password_min_length }`. The token is a web
  sign-in: it ends after an idle spell or at its lifetime (`PDM_SESSION_IDLE_MINUTES`,
  `PDM_SESSION_LIFETIME_MINUTES`). The first request after that gets 401 with code
  `session_expired` and the token is deleted, so later ones get 401 `auth_failed`. Tokens from
  `POST /users/{id}/tokens` never expire on their own.
- Company sign-in (see `docs/company-sign-in.md`). All four routes are public and answer 404 when `PDM_OIDC_ISSUER` is unset.
  - `GET /auth/oidc/config` → `{ enabled, button?, public_url? }`.
  - `POST /auth/oidc/start` takes `{ browser_hash, return_path }`. `browser_hash` is 64 lower-case hex characters, and `return_path` starts with one `/`. It returns `{ url }`, the provider's sign-in address. Over the flow limits: 429.
  - `GET /auth/oidc/callback?code&state` is the provider's redirect. It always answers 303 to `<PDM_PUBLIC_URL>/#sso=<hand-off>` or `#sso_error=<reason>`. The reasons are listed in `docs/company-sign-in.md`.
  - `POST /auth/oidc/collect` takes `{ handoff, browser_secret }` and returns `{ token, user, org, return_path, password_min_length }`, the same shape as `POST /auth/login`. Any failure gives 400 with `error.reason` `sso_handoff_invalid`. The audit action is `user.sign_in_sso`.
- `POST /auth/password-link/check`: public. Body `{ token }`. For a usable link it returns
  `{ email, purpose, password_min_length }`, where `purpose` is `invite` or `reset`, and nothing else. Any other case
  gets 400 with code `link_unusable`: an unknown, used, expired or replaced link, or an account
  that is off. Failed tries count against the client address on a link counter of their own,
  apart from the sign-in counter. It uses the same limits (`PDM_LOGIN_IP_FAILURES`).
- `POST /auth/password-link`: public. Body `{ token, password }`. Sets the password and uses the
  link, which works once. The password needs at least `PDM_PASSWORD_MIN_LENGTH` characters (default 4) and at most 1024. A refused
  password leaves the link usable. Using the link clears the account's sign-in wait and hold, and
  ends its web sign-ins. Returns `{ ok, email }`. It does not sign in. An unusable link gets 400
  `link_unusable`.
- `POST /users/{id}/password-link`: admin. Body `{ send? }`, where `send` defaults to `true`.
  Makes a one-time link for the user to choose a password: an invitation (`purpose` `invite`) for
  a user with no password, else a new-password link (`reset`). The link is mailed. With
  `send: false` it is returned as `link`, for the administrator to pass on. A new link replaces
  the user's unused links. Needs the portal address in the mail settings (`login_url`). Returns
  `{ purpose, emailed, expires_at, link }`. The link is never logged or audited.
- `POST /auth/logout` — invalidate the current token.
- `POST /auth/device/start`: public. Body `{ client? }`, the name of the desktop app, one line of
  at most 80 characters. Returns `{ device_code, user_code, expires_in, interval }`. The app keeps
  `device_code` secret and shows `user_code`, which has the form `XXXX-XXXX`. The request expires
  after 10 minutes. Every start counts on the address's own counter (`device-ip:<address>`), with
  the limits of failed sign-ins (`PDM_LOGIN_IP_FAILURES`). At most 500 requests may wait at once.
- `POST /auth/device/token`: public. Body `{ device_code }`. Answers 409 `authorization_pending`
  while the user has not decided, and 403 when the user refused. Answers 404 `expired` when the
  request is unknown, expired or already collected. Answers 200 with `{ token, expires_at, user }`
  once, after approval. The token lasts `PDM_DEVICE_TOKEN_DAYS` days (90 by default). The audit
  action is `auth.device_sign_in`.
- `GET /auth/device/{user_code}`: signed in, role viewer or higher. Returns the waiting request
  `{ user_code, client, created_at, expires_at }`. Answers 404 `expired` when no request waits with
  the code. The portal uses it for the approval prompt.
- `POST /auth/device/{user_code}/approve`: signed in, role viewer or higher. Signs the desktop app
  in as the caller. Returns `{ ok }`. The audit action is `auth.device_approved`.
- `POST /auth/device/{user_code}/deny`: signed in, role viewer or higher. Refuses the request.
  Returns `{ ok }`. The audit action is `auth.device_denied`.
- `GET /me/tokens`: signed in. Returns `{ tokens, current }`. Each token has `id`, `name`, `kind`,
  `created_at`, `last_used_at` and `expires_at`. `kind` is `api` for an access token and `web` for a
  portal sign-in session. `current` is the id of the token this request used. It never includes token
  values.
- `DELETE /me/tokens/{token_id}`: signed in. Revokes one of the caller's own tokens. Answers 404
  when the token is not theirs or does not exist. The audit action is `auth.token_revoked`.
- `GET /me` — the signed-in identity; `host_admin: true` for a host admin. It also gives `password_min_length`, the least number of characters in a new password.
- `GET /system-info` — the System page. Everyone signed in: `pdm` (build, release check),
  `solidcraft_cli` `{ present, version }`, `gpu` `{ policy }` and their own organization's
  `counts` (projects, items, files, revisions). Host admins also get `postgres`, `storage`,
  `uptime_seconds`, server-wide `counts.organizations` / `counts.users`, `pdm.releases_url`, the
  CLI `path` and `error`, and the GPU `survey` and `error` (only their request runs it).
  `storage` holds `kind` (`local` or `minio/s3`), `endpoint`, `bucket`, and for local storage
  `local_path` (the vault folder) and `vault_check` — the latest validation report of that
  folder (see `POST /host/vault-check`), `null` before the first check. `workers` is the worker
  registry (issue #135): one `{ name, kinds, build, host, last_seen, online, running }` per worker
  that beat into the `workers` table, most recent beat first. `kinds` empty means the worker
  claims every server job kind; `online` is a beat within the last minute; `running` counts the
  jobs it holds. See [Remote workers](remote-workers.md).
  `host_details` says which. For everyone but host admins, `GET /settings/cad-cli`,
  `/settings/dutchman` and `/settings/solidcraft-web` return `path` / `dir` and `latest` as
  `null`, list only the current Dutchman channel, and make no release lookup on GitHub.
- Bundled tool install settings (server-wide, host admins only): every `/settings/{tool}` answer
  (`/settings/cad-cli`, `/settings/dutchman`, `/settings/solidcraft-web`, and per editor in
  `/settings/artcraft`) carries `tool`, `enabled` (the Install switch), `repo` (the GitHub
  `owner/repo` its releases come from), `version` (`latest`, `nightly` or a pinned tag),
  `default_repo`, `update_env` (the deployment-level opt-out variable) and `locked_by_env`
  (`{ repo, version }`: the env var names that lock those fields, `null` when none).
  - `PUT /settings/tools/{tool}` `{ enabled?, repo?, version? }` — a host admin changes the
    record (`tool` ∈ `cad-cli`, `solidcraft-web`, `dutchman`, `pdfcraft`, `cadcraft`). The repo
    must be an `owner/repo` (no URL); it is checked to exist on GitHub with at least one release
    before saving. A field an env var locks cannot change (`400` naming the variable). Audited as
    `host.tool_setting_updated`. A change starts the tool's install right away (unless the
    deployment's `PDM_*_UPDATE=0` opts it out).
  - `GET /settings/tools/{tool}/versions` — the version menu for the tool's repo: `latest`,
    `nightly` where the repo publishes one, and recent release tags, each checked to carry the
    asset the tool needs for this platform/architecture; a repo whose releases carry nothing
    usable answers `400` with a clear message. The menu always carries the current version, so a
    pin the recent-tags list does not show stays selectable.
  - `POST /settings/tools/{tool}/install` — install or update the tool now (a tool turned off,
    or opted out by its env var, answers `400`). The older `POST /settings/{tool}/update`
    endpoints refuse a turned-off tool the same way.
  - `DELETE /settings/tools/{tool}/files` — remove the tool's installed files from this host
    (host admin; audited as `host.tool_files_removed`). The removal turns the tool's Install
    switch off, so the hourly loop does not reinstall it; turning Install back on installs it.
  - With Dutchman turned off, `POST /projects/{id}/onshape-import` answers `400` (the worker's
    conversion refuses too); with the CAD CLI turned off, the worker skips `design.analyze`,
    `sheet.flat-pattern`, `preview.render` and `cad.convert` jobs with a message.
- `GET /me/settings`, `PUT /me/settings` — per-user jsonb payload (`{ payload }`). SolidCraft
  syncs its Prefs here.

### Name rules (`name_problem` in `crates/pdm-core/src/lib.rs`)
Projects, folders and files use one rule set.
1. A name is 1 to 255 bytes.
2. A name has no control character. It has none of these: `< > : " / \ | ? *`.
3. A name does not end in a dot or a space. It is not `.` or `..`.
4. A name is not a Windows device name: `CON`, `PRN`, `AUX`, `NUL`, `COM1` to `COM9` or `LPT1` to `LPT9`. The check ignores case and an extension, so `con.txt` is refused.
5. Two names in one place that differ only by case are one name. The places are:
   - projects in one organization.
   - folders in one parent folder, or at the project root.
   - file names in one folder, or at the project root.
   - a folder and a file beside each other.

A create or a rename that breaks rules 1 to 4 gets `400` with `error.reason` `bad_name`. The message names the kind of name and the problem, for example "Folder name ends in a dot or a space." A name that clashes under rule 5 gets `409` with `error.reason` `name_taken`.

These routes check the rules: `POST /projects`, `PATCH /projects/{id}`, `POST /projects/{id}/folders`, `POST /items/{id}/checkin` (when the request sends a non-empty `filename`) and the Onshape send to PDM. A check-in with an empty `filename` stores no file name, so the item has no path. The database enforces rule 5 for every write, through unique indexes and triggers (migration `0051_name_rules.sql`). Reads are not checked.

Data from before the rules can break a rule. Such a row keeps no name key, and the upgrade does not stop. `GET /paths/problems` lists these rows. An admin renames them.

### Projects / folders / items
- `GET /projects` → `{ projects: [ {id, name, description, external_ids, has_image, cover_item_ids, ...} ] }`.
  `external_ids` maps each system name to its ID value (`{}` when there is none).
  `has_image` is true when a cover is stored. The cover bytes are not in this response.
  `cover_item_ids` lists up to four live items whose head version has a thumbnail (newest first)
  when the project has no main assembly and no cover, and is `[]` otherwise. The portal loads
  each thumbnail on its own; the ids are not image bytes.
- `GET /projects/{id}` → `{ project }`, with the same `external_ids` field. `404` for an unknown project or one of another organization.
- `GET /projects/item-counts` → `{ item_counts: { "<project id>": n } }`: the item count of every project of the
  caller's organization in one request. Archived items count. A project with no items has 0.
- `GET /projects/{id}/cover` — the cover image (auth-gated; 404 when none). JPEG after a save.
  `Cache-Control: private, no-cache` with an `ETag` (`If-None-Match` → 304), `nosniff`, and a
  sandbox CSP. A stored image that is still large, or not a JPEG, is fitted on this read and
  saved back.
- `PATCH /projects/{id}` `{ name, description?, image_data? }` — rename and, when `image_data` is
  sent, set the cover. `image_data` is a `data:image/(png|jpeg|webp|gif);base64,...` URL (at most
  about 6 million characters) or `""` to clear it; omit it to leave the cover. The server fits
  the image inside 800×200 pixels (the project card at 2×) without upscaling, flattens
  transparency onto white, and stores a JPEG. SVG and anything it cannot read return **400**.
  The response `project` includes `has_image` and does not include `image_data`.
- `POST /projects` `{ name, description?, external_ids? }` → `{ project, created }`. Needs the editor role. `external_ids` maps system names to ID values. When an ID value already names a project, the reply returns that project with `created: false` and changes nothing. A name already in use gets `409` with reason `name_taken`. A bad name gets `400` with reason `bad_name`. See Name rules.
- `GET /projects/{id}/items` → `{ items: [ItemSummary] }`. **ItemSummary** includes
  `part_number`, `description`, `classification`, `lifecycle_state`, `doc_id`, `head_version_seq`,
  `head_version`, `head_revision`, `latest_revision`, `modified_by`, `locked_by`, and (new) `filename`, `mime_type`.
  `latest_revision` is the label of the latest production release. Preliminary releases are left out.
- `GET /items/lookup?ids=<id>,<id>,…` → `{ items: [ItemSummary] }`: up to 100 items of the caller's organization
  by id, archived items included, in part number order. Ids that name no item of the organization are left out.
  More than 100 ids, or an id that is not a UUID, gives `400`.
- `POST /projects/{id}/items` `{ part_number?, description?, classification?, folder_id? }` → `{ item }`.
- `GET /projects/{id}/folders` → `{ folders: [...] }`. `POST /projects/{id}/folders` `{ name, parent_id? }` → `{ folder }`.
- `PUT /projects/{id}/main-assembly` `{ item_id? }` → `{ project }` — set a project's **main assembly** (the
  item the BOM is built off); `item_id: null` clears it. The item must belong to the project. When a
  main assembly is set, the portal shows that item's thumbnail as the project cover; otherwise it
  shows the uploaded cover. With neither, it shows a collage of the thumbnails named by
  `cover_item_ids`. `Project` responses include `main_assembly_id`, `has_image`, and
  `cover_item_ids`.
- `GET /items/{id}` — item detail (incl. head version). `path` is the item's project path, the stored names
  joined with `/`, or null when the item has no path (no file record, or a name with no key).
- `GET /items/by-path?path=Project/folder/file` (any signed-in staff user) → the answer of `GET /items/{id}`, with its
  `path`, plus `head_blob`. `head_blob` is `{ sha256, size_bytes }` of
  the head version, or null when the item has no version. The separator is `/` only. The path needs at least
  two parts. Each part must pass the name rules. Names compare without case. A bad part gets `400` with reason
  `bad_name`, and a path with one part gets `400`. `404` with reason `no_project` when no project has the first
  name. `404` with reason `no_item` when a folder or the item is missing. A row with no name key has no path and
  is not found.
- `POST /items/by-path` `{ path, part_number?, description?, classification?, mime_type? }` (editor) → the answer
  of `GET /items/by-path` for the new item, with `head_blob: null`. The item has no version yet. The server makes
  the missing folders and the item in one transaction. It takes the project's lock first, then checks that no
  item has the path. A path with an item gets `409` with reason `path_taken` and the message "<path> is already in
  the PDM". `404` with reason `no_project` when the project is missing (projects are made in the portal). Without
  a part number, the server numbers the item as `POST /projects/{id}/items` does. A name clash gets `409` with
  reason `name_taken`. The audit event is `item.created`, with the path in its detail.
- `GET /items/paths?offset=0&limit=500` (any signed-in staff user) → `{ items, total, offset, limit }`. `items` are
  the items of the caller's organization that have a path, sorted by path. `limit` is 1 to 2000, default 500, and
  `offset` defaults to 0. Each row is `{ item_id, path, head, lock }`:
  - `head` is null when the item has no version. Otherwise it is the head version, the same object as
    `head_version` in `GET /items/{id}`, without `measurements`.
  - `lock` is null, or the live lease: `{ user_id, display_name, email, workstation, acquired_at, lease_expires_at }`.
- The three path routes are closed to outside accounts (`403`).
- `GET /items/{id}/where-used` → `{ where_used: { nc_programs, nests, production_jobs, assemblies, released_parents }, limit }`: the
  manufacturing records that pin a version of the item, newest first, at most `limit` rows in each list.
  Each row carries the pinned version (`version_seq`, `version`, `revision`). Nests come one row per nest
  and version, with the summed `quantity`. A production job uses the version of its NC program.
  `assemblies` lists the items whose newest version uses a version of this item, by part number, at most
  `limit` rows. Each row has `item_id`, `item_number`, `version_id` and `version` (the `seq` of the
  using version). An item is listed once, even when it uses two versions of this item.
  `released_parents` lists the releases whose version pins a version of this item, at most `limit`
  rows. Each row has `revision_id`, `item_id`, `part_number` (the release snapshot's, else the item's),
  `label`, `kind` (`production` or `preliminary`), `released_at`, `state` (`current`, `superseded` or
  `obsolete`, as in the release feed), `version_id` and `version` (the parent version), `uses_version_id`
  and `uses_version` (the version of this item it pins), `kind_of_use` (`model`, `assembly` or `drawing`),
  `occurrences`, `child_release_label` and `child_release_kind` (the release of this item in the parent's
  BOM, else null, also for a release made before the BOM was recorded) and `newer_release`
  (`{ label, version }`, the newest production release of this item when its version is newer than the
  pinned one, else null). A preliminary release of this item never sets `newer_release`. Current releases
  come first, then by part number, newest first. A release that pins two versions of this item shows the
  newer one. The capability `where_used_releases` is listed.
- `GET /items/{id}/impact?op=rename|move|revise` (any signed-in member) → `{ impact, limit }`: what the
  item affects, the view the portal shows before a rename, a move or a new version (issue #184).
  `impact.assemblies` lists the items whose head version uses a version of this item, one row per
  version it uses, by part number: `item_id`, `part_number`, `description`, `version_id` and `version`
  (the using head), `kind` and `occurrences` (how the head uses this item), `uses_version_id` and
  `uses_version` (the version of this item it pins), `released` (the using head has a production
  release) and `locked` (the using item has a live lease). `impact.nc_programs`, `impact.nests`,
  `impact.production_jobs` and `impact.document_parts` are the rows of the where-used list; below
  editor, unreleased NC programs are left out. `impact.unresolved_references` lists the head versions
  of the using items that hold a link to this item by name — the reference name is the item's path, or
  its last segment is the item's file name (both without case, and `\` read as `/`) — each with `name`,
  `kind`, `occurrences` and the using item and version. It is a report, not a match: two items in
  different folders with the same file name both show up. Each list holds at most `limit` rows.
  With `?op=`, the answer also carries `breaks`, the links the operation breaks: `revise` lists the
  assemblies, NC programs and nests that pin the head version (`kind` `assembly`, `nc_program` or
  `nest`, each with `detail`; the NC programs and nests only break when a design change is checked
  in), `rename` breaks nothing (a part number is not a name a link is held by), and `move` lists the
  links held by name (`kind` `unresolved_reference`). An unknown `op` answers `400`. The capabilities
  `item_impact` and `item_relink` are listed.
- `POST /items/{id}/relink` (editor) `{ to_version_id?, item_ids? }` → `{ target, relinked, skipped }`:
  point the users of the item at one of its versions (issue #184). `to_version_id` defaults to the
  head version and must be a version of this item, else `422`. Every item whose head version uses an
  older version of the item gets a new version of its own: the next revision of its head (the same
  bytes, the same major version), whose references are the head's references with every reference to
  this item replaced by `to_version_id` — merged per version, one row per referenced version. A
  merged row is `assembly` if one of the uses is, else `model` if one is, else `drawing`. Its count
  is the sum of the uses that are not `drawing`, or of the drawings if the item is only drawn, as at
  check-in. The unresolved
  references, the measurements, the thumbnail and the derived exports carry over: the bytes do not
  change. Versions never change, so a re-link never edits an old version; it makes the next one.
  `item_ids`, when given, restricts the request to those items — each must be a user of the item,
  else `422` and nothing is written; omitted, every user that qualifies is re-linked (the portal
  offers all at once, one by one, and picked with checkboxes). Each item is one transaction. Items
  that do not qualify are skipped with a reason: `checked_out` (a live lease — the holder's base
  would go stale), `released` (the head has a production release; a released parent moves only
  through a change action), `newer_pinned` (the head already pins a newer version than the target),
  `up_to_date` (the head already pins the target), `archived`, or `changed` (the head moved or
  stopped using the item while the request ran). Each row of `relinked` has `item_id`,
  `part_number`, `from_version_id`, `from_seq`, `version_id` and `seq` (the new version); each row
  of `skipped` has `item_id`, `part_number` and `reason`. `target` names the version pointed at.
  Each re-linked item adds an `item.relinked` audit row with the old and new version ids and seqs.
- `PUT /items/{id}` with `part_number` renames the item (issue #184). The number is trimmed; a blank
  one answers `422`, and a number another item of the organization holds answers `409`. References
  point at versions, not at the part number, so a rename keeps them intact; the `item.updated` audit
  row carries the new number and `previous_part_number`.
- `GET /nc-programs/{id}` (any signed-in user) → `{ nc_program }`. The same object as a row of `GET /nc-programs`. Below editor, an unreleased program answers `404`. `404` for an unknown program or one of another organization. Outside accounts are refused.
- `POST /nc-programs/{id}/release` `{ note?, acknowledge? }` (editor, body optional) → `{ nc_program }`. Releases the program and adds a `released` row to its release log. A second release of a released program answers `409` with reason `already_released`. Before this change a second release reset `released_at`. An outdated program answers `409` with reason `needs_acknowledge` unless `acknowledge` is `true`. So does a program with warnings, and a program with a failed check. The message names each cause. The release audit event holds `failed_checks` next to `warnings`.
- `POST /nc-programs/{id}/withdraw` `{ note? }` (editor, body optional) → `{ nc_program }`. Sets `released` to `false` and adds a `withdrawn` row. A program that is not released answers `409` with reason `not_released`. `released_at` keeps the time of the last release.
- `GET /nc-programs/{id}/releases` → `{ releases }` (any signed-in user). The release log, oldest first. Each row has `id`, `nc_program_id`, `action` (`released` or `withdrawn`), `note`, `by_user`, `by_name` (null when the user no longer exists) and `at`. `404` for an unknown program or one of another organization.
  A note has at most 2000 characters. Line breaks are the only control characters it may hold. Any other note answers `422`.
- `POST /nc-programs` takes optional provenance fields. `id` is a UUID the client makes. A request with an `id` that is stored already for the same item answers with the stored program and `duplicate: true`, and changes nothing. An `id` that another item or organization holds answers `409` with reason `id_taken`. A new program answers `duplicate: false`. `generator` and `generator_version` hold at most 100 characters each, with no control character. `warnings` holds at most 64 texts, each at most 2000 characters, with no control character except line breaks. `checks` holds at most 50 items `{ name, passed, detail? }`. `name` holds 1 to 64 characters of a-z, 0-9 and underscore, and each name is used once in the program. `passed` is true or false. `detail` holds at most 2000 characters, with no control character except line breaks. Any other value answers `422` with a message that names the check. The program stores `checks` and `failed_checks`, the count of checks with `passed` false. `inputs` holds at most 32 items `{ role, item_id, file_version_id, sha256 }`. `role` is `post`, `machine`, `tool_library`, `template` or `setup`. The item must be in the organization, the version must belong to the item, and `sha256` must be the digest of the version (lower case is accepted). An item appears at most once in each role. Any other value answers `422` with a message that names the input. The program and its inputs are written in one transaction. `created_by` is the caller.
- `GET /nc-programs/{id}/inputs` (any signed-in user) → `{ inputs }`. Each input has `role`, `item_id`, `file_version_id`, `sha256`, `version_seq`, `current_version_id` and `outdated`. `outdated` is true when the item has a newer version than the pinned one. Inputs are ordered by role, then item. Below editor, an unreleased program answers `404`. `404` for an unknown program or one of another organization.
- `POST /nc-programs` takes an optional `file_name`: 1 to 255 characters, with no `/`, `\` or control character. Any other name answers `422`. The create route does not check `gcode_sha256`. A digest with no upload in the organization is kept, and the file route answers `409` for it.
- Released only below editor. Viewers, operators and a service token see released NC programs only. This applies to `GET /nc-programs` takes two optional filters, `item_id` and `cam_project_id`. Each is a UUID. A program is kept when its item or its CAM project matches. A value that is not a UUID answers `400`. `GET /nc-programs` (`?released=true` gives the same list to everyone), to the `nc_programs` list of `GET /items/{id}/manufacturing`, to the `nc_programs` list of `GET /items/{id}/where-used` and to the `nc_programs` count of `GET /manufacturing/dashboard`. Editors and admins see every program.
- `GET /nc-programs/{id}/file` (any signed-in user, also `HEAD`) → the G-code file. The body has type `application/octet-stream`. The headers carry `content-digest: sha-256=<digest>` and `content-disposition: attachment; filename="<file_name>"`. Without a file name the name is `<id>.nc`. Below editor, an unreleased program answers `404`. A program with no file, or a digest with no upload in the organization, answers `409` with reason `no_program_file`. A `GET` adds one pull row. A `HEAD` adds none and sends no body.
- `GET /nc-programs/{id}/pulls` (editor) → `{ pulls }`. The downloads of the G-code file, newest first. Each row has `id`, `sha256`, `by_user`, `by_name` (null when the user no longer exists) and `at`.
- `POST /nc-programs/{id}/floor-edits` (any signed-in user) takes `{ id, sha256_before, sha256_after, size_after, lines?, lines_added?, lines_removed?, note?, noticed_at }` → `{ floor_edit, duplicate }`. `id` is a UUID the client makes. `sha256_before` and `sha256_after` are 64 hexadecimal characters each. `sha256_before` must be a digest that a pull of this program recorded, or the route answers `422`. `lines` holds at most 2000 changed lines, each `{ at, op, text }`, where `at` is at least 1, `op` is `-` or `+`, and `text` holds at most 2000 characters with no control character except tab. `lines_added` and `lines_removed` are 0 or more. `note` holds at most 2000 characters, and line breaks are the only control characters it may hold. `noticed_at` is Unix seconds, from 2020-01-01 and at most one day ahead of the server time. The optional `workstation` and `os_user` are the computer and the user on it. Each is trimmed and holds at most 200 characters, with no control character. `file_name` is the file name, at most 255 characters, with no `/`, `\` or control character. `file_modified_at` is an RFC 3339 time. Any other value answers `422`. A new row adds an `nc_program.floor_edit` audit event and answers `duplicate: false`. A resent `id` answers the stored row with `duplicate: true` and adds no event. `404` for an unknown program or one of another organization.
- An `id` that a floor edit of another program holds, or one that another organization holds, answers `409` with reason `id_taken`. A resent `id` for the same program is not an error.
- `GET /nc-programs/{id}/floor-edits` (editor) → `{ floor_edits }`. The floor-edit log, newest `noticed_at` first. Each row has `id`, `nc_program_id`, `sha256_before`, `sha256_after`, `size_after`, `lines`, `lines_added`, `lines_removed`, `note`, `noticed_at`, `recorded_by`, `recorded_by_name` (null when the user no longer exists), `received_at`, `workstation`, `os_user`, `file_name` and `file_modified_at`. The four detail fields are empty or null when the client did not send them. `404` for an unknown program.
- `POST /cam-projects` (editor) takes `{ mfg_setup_id, name, source?, tool_ids?, generator?, generator_version? }`. The generator fields name the CAM client and its version. Each holds at most 100 characters.
- `POST /cam-projects/{id}/events` (editor) takes `{ id, event, item_id, file_version_id, sha256, inputs?, warnings?, happened_at }` → `{ event, duplicate }`. `event` is `built` or `refreshed`. `id` is a UUID the client makes. `item_id` must be the item of the project's setup, and `file_version_id` must be a version of that item whose digest is `sha256`. `inputs` and `warnings` take the same shape and limits as an NC program's. `happened_at` is Unix seconds, from 2020-01-01 and at most one day ahead of the server time. A `refreshed` event moves the setup's `file_version_id` to the event's version, in the same transaction. A new row adds a `cam_project.built` or `cam_project.refreshed` audit event and answers `duplicate: false`. A resent `id` for the same project answers the stored row with `duplicate: true`. An `id` held by another project or organization answers `409 id_taken`. A version of another item or a wrong digest answers `422`. `404` for an unknown project or one of another organization.
- `GET /cam-projects/{id}/events` (any signed-in user) → `{ events }`. The events, newest `happened_at` first. Each event has `id`, `cam_project_id`, `event`, `item_id`, `file_version_id`, `sha256`, `inputs`, `warnings`, `by_user`, `happened_at`, `received_at` and `outdated`. `outdated` is true when the item has a newer version than the event's version, or an input has a newer version than its pinned one. `404` for an unknown project.
- `GET /items/{id}/properties`, `PUT /items/{id}/properties/{key}` (editor) `{ value, value_type? }` → `{ property }`.
  A service token with the `erp.write` scope can also set and delete properties, but only keys that start with `erp.`. Any other key answers `403`.
  A set that changes the value or its type adds an `item.property_set` audit event with `key`,
  `old_value` (null for a new key), `new_value` and `value_type`. A set with the same value and type adds none. The change and its audit event commit together.
- `DELETE /items/{id}/properties/{key}` (editor) → `{ property }`, the removed row. It adds an
  `item.property_deleted` audit event with `key`, `old_value` and `value_type`. The change and its audit event
  commit together. An unknown key, or an item of another organization, answers `404`. `GET /capabilities` lists `property_delete`.
  Both audit events reach `GET /events/stream`.
- `POST /items/{id}/release` `{ version_id?, label?, note?, assignee_ids?, kind? }` → `{ revision, bom, required_properties }`. `required_properties` has the fields of `GET /versions/{id}/release-properties`. For a release made at once it checks the stored snapshot. With release approval on, the answer is `{ status: "pending_approval", approval_request, required_properties }`, and the check reads the values now. It is null when the version is gone. No label (or a blank one)
  takes the next label. `bom` is `{ lines, counts, warnings }` for the BOM that the release wrote (see `GET /releases/{id}/bom`). It is null when the item was deleted right after the release. `kind` is `production` (the default) or `preliminary`. Any other text gets `400`.
  In an organization whose `release_bom_check` is `strict`, a production release is refused with `409` and `reason` `bom_unreleased` when a `model` or `assembly` line of the version refuses (see the rule under `GET /settings/release-bom`). The message lists the parts. The release is not made, and no approval request is made either.
  In an organization that requires properties in the mode `strict`, a production release is refused with `409` and `reason` `properties_missing` when the item has no value for one of them (see `GET /settings/release-properties`). The message lists the keys. The release is not made, and no approval request is made either.
  A preliminary release gets the next label P1, P2 and so on. The number counts over the life of the item, so the labels can run P1, P2, A, P3, B. The next production label follows production labels only.
  A typed production label of the form P and a number (P1, P01) gets `400` with reason `label_kind`. A typed preliminary label must have the form P and a number with no leading zero, and otherwise gets `400` with reason `label_kind`.
  A version gets at most one preliminary release and one production release. A production release ends it: a second release of either kind is `409`. A second pending approval request for the same version is `409`, as before.
  A preliminary release does not change the item's `lifecycle_state`. A production release sets `released`, as before.
  A production release may name, in `version_id`, an older version that has a preliminary release. It releases that version, the version that was sent out for approval, also when a newer version exists. Any other version that is not the newest gets `409`.
  A production release of a version gets `409` when a newer version already has a production release. This also applies to the approve of an older pending request: before this change that approve released the older version. Reject that request.
- `GET /items/{id}/revisions` → `{ revisions }` in release order. The list holds both kinds. Each revision has `kind` (`production` or `preliminary`) and `snapshot`: the item's
  `part_number`, `description` and `properties` (each `{ key, value_type, value }`, sorted by key) at the release.
  A release made before snapshots has `snapshot: null`. No route changes a snapshot.
  `GET /items/{id}/revisions/next?kind=` → `{ label, kind }`. Without `kind` it gives the next production label.
  `?kind=preliminary` gives the next P label. It is the label that a release with no label gets now (after the latest
  production release, A to Z then AA, skipping labels in use and labels that pending approval requests ask for). `version_id`
  is the version the caller means to release. If it is no longer the newest version, the answer is `409` and
  nothing is released, except for a production release of a version with a preliminary release (see above). A `version_id` that is not one of the item's versions gets `404`. When releases need
  approval, the answer is `{ status: "pending_approval", approval_request }` and the request keeps the version,
  label and note. A label that the item already has, or that a pending request already asks for, gets `409`.
  Approving the request (`POST /approvals/{id}/decide`) releases that version with that label and note. Rejecting
  it moves the item from review back to WIP. A request without them (made by an older server or by
  `POST /approvals`) releases the newest version with the next label and the approver's note. The decision and the
  release are one step: if the release fails, the request stays pending and the item does not change. Every request
  with an item stores the item's values when it is made (`release_snapshot` in `GET /approvals`), also a request
  made by `POST /approvals`, and the release keeps those values. If the values change before the decision, an
  approve answers `409` with reason `release_values_changed` and changes nothing. Reject the request, then ask
  again. A request made before snapshots releases the values at approval. A request with a release also stores
  the documents the release would pin (`release_documents` in `GET /approvals`, issue #83), at the head versions
  the request saw, and approving pins exactly those. If a document was added, removed or checked in since the
  request, an approve answers `409` with reason `release_documents_changed` and changes nothing, the same way. A
  request made before part documents pins the part's documents at approval.
- `GET /items/{id}/revisions/compare?a={revision id}&b={revision id}` → `{ a, b, entries, counts }`. Compares the level 1 BOMs (the frozen lines) of two releases of the item. The answer's `a` and `b` are the release headers, as `GET /releases/{id}/bom` gives them. Lines match by the child item, or by the name of a name line, so a version change is one changed entry. A `drawing` line and a part line of one item are two entries, because a drawing never counts as a quantity. When one release has two lines of one item, the entry sums the `occurrences`, lists the versions in order, and takes the kind and the release from the line of the higher version. Each entry has `child_item_id`, `name`, `part_number`, `description`, `status`, `changes`, `a` and `b`. `status` is `added`, `removed`, `changed` or `same`. `added` means the child is only in `b`, and `removed` means it is only in `a`. `part_number` and `description` are the values of `b` when the entry is in `b`, else the values of `a`. `changes` lists the fields that differ, in this order: `kind`, `quantity`, `version`, `release`, `bom_type`. Each entry's `a` and `b` are `{ kind, quantity, versions, release_label, release_kind, bom_types }`, or `null` when the child is not in that release. `counts` is `{ added, removed, changed, same }`. Each side has `bom_types`, the quantity of each BOM type of the child (capability `bom_types`), and `bom_type` is a change word when the set of types differs, or when the quantity is the same and the split is not. Only counted rows take part. The entries come in the order changed, added, removed, then same. Each group sorts by part number, or by name for a name line. `400` with `reason` `not_this_item` for a release of another item. `404` for an unknown release and one of another organization. `409` with `reason` `no_bom` for a release with no recorded BOM, and the message names its label. The capability `release_bom_compare` is in `GET /capabilities`.
- `require_approval_on_release` applies to both kinds. `GET /approvals` gives `release_kind` for each request. A preliminary request puts the item in review, as a production request does. For a preliminary request, approve and reject give the item the state that it had before the request. If another release request for the item is still pending, the item stays in review.
- The `item.released` outbox row and the `item.release` audit event carry `kind`. So do the `approval.requested`
  outbox row and the `item.release_requested` audit event of a release that needs approval.
- `GET /items/{id}/revisions/{label}/blob` streams the original bytes of the version pinned to
  the released label, with the same digest header as the version download. Encode the label as
  one path segment. The route requires access to the item and returns `404` for unreleased labels,
  including pending approvals. It serves a preliminary label too.

### External IDs (outside systems)

An external ID is a pair of a system name and an ID value. An outside system, such as a CRM or an ERP, uses external IDs to find projects, read their released files and job status, and create projects. The system name is the key, such as `crm`. The ID value is the ID that the outside system uses for the project.

These rules apply to every system name and ID value. The server checks them. The portal applies the same checks before it sends a value.

- A system name is trimmed and stored in lowercase. It has 1 to 40 characters. It uses only `a-z`, `0-9`, `.`, `_` and `-`, and its first character is a letter or a digit.
- An ID value is trimmed and keeps its case. It has 1 to 200 characters and no control characters. Values are compared exactly.
- A project holds at most one ID value for each system name. A project holds at most 20 external IDs.
- A request cannot name the same system twice. `CRM` and `crm` count as the same system name.
- An ID value for one system name names at most one project in the organization. Another project with the same pair gets `409`.
- A value that breaks a rule gets `422`. The message names the rule.

Every reply that carries a `project` includes its `external_ids`. This covers `POST /projects`, `PATCH /projects/{id}`, `PUT /projects/{id}/main-assembly` and the external ID routes.

A `POST /projects` with `external_ids` is safe to retry. When the IDs already name one project, the reply returns that project with `created: false` and changes nothing. IDs in the request that the project does not hold are not added. When the IDs name two different projects, the request gets `409`, and the server creates no project.

- `GET /projects/lookup?system=<system>&external_id=<id>` → `{ project }`. Any member. Archived projects are found too. `400` when `system` or `external_id` is missing or blank. `404` when no project has that pair.
- `PUT /projects/{id}/external-ids/{system}` `{ external_id }` → `{ project }`. Needs the editor role. Sets the ID value for a system name, and replaces the value when the project already has one. `404` for an unknown project or one of another organization. `422` when the project already has 20 external IDs and the system name is new. `409` when another project of the organization has the same pair.
- `DELETE /projects/{id}`: hard-deletes the project and its items. Needs the role that `PDM_HARD_DELETE_ROLE` names: editor by default, or admin. A lower role gets 403. It answers 409 with reason `release_pdf_in_use` when a release of an item outside the project has a PDF made from a drawing in the project, or from a document of an item in the project. The message names the project and the releases, and the project can be archived instead. The releases of its own items and their PDFs go with it. It answers 409 with reason `project_version_in_use` when an item outside the project uses a version of an item in the project, through a version reference, a BOM line or a release document. The message names the project, the first two outside items with one part that each of them uses, and the number of the others. The project can be archived instead, or the outside items go first. When both reasons apply, the answer is `release_pdf_in_use`.
- `DELETE /items/{id}`: hard-deletes the item and its versions. Needs the role that `PDM_HARD_DELETE_ROLE` names: editor by default, or admin. A lower role gets 403. It answers 409 with reason `release_pdf_in_use` when a release of another item has a PDF made from a drawing version of this item, or of a document it owns. The message names this item and the releases, and the item can be archived instead. The item's own releases and their PDFs go with it.
- `DELETE /projects/{id}/external-ids/{system}` → `{ project }`. Needs the editor role. Removes the ID value for the system name. `404` when the project is not in the organization or has no ID value for that system name.
- `GET /projects/{id}/releases?include_archived=` → `{ releases }`. Any member. The reply has one row for each item that has a release, with the item's latest production release. Items without a release are left out. Preliminary releases are left out. Archived items are left out unless `include_archived=true`. `404` for another organization's project. Each row has these objects:
  - `item`: `id`, `part_number`, `description`, `lifecycle_state`, `archived_at`.
  - `revision`: `id`, `label`, `released_at`, `release_note`, `released_by`, `released_by_name`.
  - `version`: `id`, `seq`, `version`, `revision`.
  - `file`: `filename`, `mime_type`, `size_bytes`, `sha256`.
  - `download_url`: `/versions/{version_id}/blob`, which returns the bytes of the file.
- `GET /projects/{id}/jobs?limit=` → `{ jobs, counts, limit }`. Any member. `limit` defaults to 200 and is kept between 1 and 200. It caps the rows of each kind. `404` for another organization's project.
  - `jobs` lists the production jobs, print jobs and laser nests of the project, newest first across the kinds.
  - `counts` counts every job of the project by kind and status, not only the rows in `jobs`. It always names all three kinds, and a kind with no jobs has `{}`.
  - `kind` is `production_job`, `print_job` or `laser_nest`. Each job row has `kind`, `id`, `status`, `item_id`, `part_number`, `name`, `machine_id`, `machine_name`, `created_at` and `completed_at`.
  - A production job belongs to the project through the item of its NC program. A print job belongs through its item. A laser nest belongs through its own project, and it has no `item_id` or `part_number`.
  - `name` is the nest name for a laser nest and `null` for the other kinds. `completed_at` is always `null` for a print job.

Changes to projects and jobs are recorded in the audit trail. Production jobs and print jobs write audit rows from this version on. These actions carry the following `detail` fields:

- `project.created`: a project created by `POST /projects`. Detail: `name` and `external_ids`. A retry that returns an existing project records nothing.
- `project.external_id_set`: an ID value is set or replaced. Detail: `system`, `external_id` and `previous`. `previous` is `null` when the system name was new. Only a changed value is recorded.
- `project.external_id_removed`: an ID value is removed. Detail: `system` and `external_id`.
- `production_job.created` and `production_job.status_changed`: detail `status`.
- `print_job.created` and `print_job.status_changed`: detail `status`. `print_job.created` also has `item_id`.

An audit row about a project, an item, a production job, a print job or a laser nest carries `project_id` in its `detail` when the server finds the project. Production job and print job rows also carry `item_id`. Background-job rows carry neither. Rows recorded before this version have no `project_id`.

To follow one project's changes, poll `GET /audit?since=<id>&project=<uuid>` and continue from `next`. Live hints from `GET /events/stream` carry `project_id`, so a client checks that field to find the project's changes.

### ERP release feed and service accounts (`crates/pdm-api/src/releases.rs`)

An ERP sees releases only: work in progress never leaves the PDM. The PDM owns the part identity, the revisions, the released files and the EBOM; the ERP owns stock, purchasing, prices and manufacturing. The feed is the record of the releases: a consumer that misses a message reads the feed again from its last cursor, so it loses no release.

- `GET /releases?since=<cursor>&limit=` → `{ releases, next_cursor, has_more }`. Any member. The organization's releases in release order, oldest first, production and preliminary alike. `limit` defaults to 200 and is kept between 1 and 500. `since` is the opaque cursor of the last entry the consumer saw (the `next_cursor` of its previous page); a cursor that is not one of the server's answers `400`. `next_cursor` is the cursor to store and send as `since` next time: the cursor of the page's last entry, or the `since` sent when the page is empty, so a consumer that has read everything keeps a cursor to poll from (`null` only when the feed has no entry yet and no `since` was sent). `has_more` is `true` when another page follows at once. A release becomes visible in the list only once it is older than a short safety window (30 seconds by default, `PDM_FEED_HOLD_BACK_SECS`): a release row is stamped when it is inserted but only becomes visible when its transaction commits, and holding back recent releases keeps a release that commits late from sorting before a cursor the consumer already holds. `GET /releases/{id}` is never held back. Each entry has:
  - `id` — the release id (the revision id). `item_id`, `part_number` (the part number at the release), `label` and `kind` (`production` or `preliminary`).
  - `state` — `current` (the item's latest release of the same kind), `superseded` (a newer release of the same kind exists) or `obsolete` (the item is obsolete). A preliminary release never supersedes a production release, nor the other way round.
  - `released_at`, `note`, `released_by` (`{ id, name }`, null when the release records no user) and `approved_by` (`{ id, name }`, null when no approval made the release; when an approval made it, the approver is the one who released it).
  - `snapshot` — the part number, description and properties frozen at the release. Null for a release made before snapshots.
  - `bom` is null when the release has no recorded BOM. Else `{ parts, drawings, unresolved, unreleased, source, recorded_at, url }`. The counts cover the counted rows only (see the BOM types). `parts` counts the resolved `model` and `assembly` lines, and `drawings` the resolved `drawing` lines. `unresolved` counts the name lines. `unreleased` counts the resolved `model` and `assembly` lines whose child has no production release at the release. A phantom that is no row is not in `unreleased`, but `release_bom_check` still checks its release. `source` is `release` or `made_later`, and `recorded_at` is the time the BOM was recorded. `url` is `/releases/{id}/bom`. The lines are read from that url with the same `releases.read` token. The lines do not go in the feed, because one version can have many references.
  - `version` — `id`, `seq`, `sha256`, `size_bytes`, `filename`, `mime_type` — and `download_url`, `/versions/{version_id}/blob`, which returns the released bytes.
  - `drawings` has three fields: `state`, `count` and `url`. `state` is `pending`, `ready`, `failed` or `none`. `count` is the number of release PDFs. `url` is `/releases/{id}/drawings`. See "Release PDFs" below.
  - `external_ids` — the external IDs that the item has now, as `{ "<system>": "<external_id>" }`. It is `{}` when the item has none.
  - A release message embeds the entry when the server sends it. The `drawings` state in a message is often `pending`. Read `GET /releases/{id}` for the current state.
- `GET /releases/{id}` → one entry, in the same shape. `404` for an unknown release or one of another organization.
- `GET /releases/{id}/bom?offset=&limit=` → `{ release, bom, counts, warnings, lines, total, not_counted, offset, limit }`. The BOM that the release wrote at its release: a line for each part that the released version uses, and a line for each name that the PDM does not hold. `release` is the header: `revision_id`, `item_id`, `part_number` (from the release snapshot), `label`, `kind`, `version_id`, `version`, `released_at`, `bom_recorded_at`, `bom_source` and `references_reported`. `bom` is `{ recorded_at, source }`, with `source` `release`, or `null` when no BOM was recorded. A `made_later` source means that `pdm-cli make-release-boms` wrote the BOM after the release, for a release made before the BOM table, so each child shows the release it had at the release time, and the part numbers and descriptions are today's values. The lines are frozen. A later release of a child does not change them. `counts` is `{ parts, drawings, unresolved, warnings, not_counted }`: `parts` counts the resolved `model` and `assembly` lines, `drawings` the resolved `drawing` lines, `unresolved` the name lines and `warnings` the warnings. `warnings` and `counts` cover all lines, not only the page. `offset` defaults to 0. `limit` defaults to 200 and is kept between 1 and 500, else `400`. `total` counts all lines. `404` for an unknown release and one of another organization.
  - Each line has `bom_type`, the BOM type of these uses (capability `bom_types`). A child that is used with two types has two lines. `lines` and `total` hold the counted rows only. `not_counted` lists the uses of the released version that are no row (not paged, always `[]` in the flat view), and `counts.not_counted` is its length. The other counts leave them out. The types count as follows:
    - `normal`: a row.
    - `phantom`: no row. Its parts count as if they were placed in the parent, at the parent's level. The release freezes them with its other lines. A phantom is a row itself when it has no parts, or when its design has bodies of its own (`own_bodies`).
    - `reference`: not counted, and nothing inside it is counted.
    - `purchased`: a row. Nothing inside it is listed, so `has_children` is `false`.
    - `inseparable`: a row. Its parts are in its own BOM. The flat list also lists its purchased parts, at any depth.
  - A resolved line has `child_item_id`, `child_version_id`, `version` (the child's `seq`), `kind` (`model`, `assembly` or `drawing`), `occurrences`, `part_number` and `description` (of the child at the release), `release_id`, `release_label` and `release_kind` (the child version's release at the release: production first, then preliminary, else `null`), `newer_release_label` and `newer_release_version` (the child item's newest production release with a later `seq` than the pinned one, else `null`), `has_children` (false for a `purchased` or `reference` line), `references_reported` (of the child version) and `obsolete` (the child item is obsolete).
  - A name line has `name`, `kind` and `occurrences`. Its `part_number` and `description` are empty, and it has no item or version.
  - The order is the resolved `model` and `assembly` lines, then the resolved `drawing` lines, then the name lines. Each group is sorted by part number (or name), then by `version`.
  - A line with `has_children` `true` opens a lower level. For a release, its lines are `GET /releases/{id}/bom?view=level&parent={child_version_id}`. For a version now, they are `GET /versions/{child_version_id}/bom`. The lower levels are not stored. They come from the pinned references of each child version, which never change.

  - Warnings are given for `model` and `assembly` lines only. A `drawing` line gives none. The codes come in this order for each line, and a line can give `child_obsolete` with one of the next two codes:
    1. `unresolved_reference`: a name line. The name is not in the PDM.
    2. `child_obsolete`: the child item is obsolete.
    3. `child_unreleased`: the child has no release.
    4. `child_preliminary`: the child's release is preliminary.
    5. `phantom_bodies_unknown`: a phantom that is not a row, and whose version does not say if it has bodies of its own. It never refuses a release.
  - Each warning has `code`, `child_item_id`, `part_number`, `version` and `name`, with `null` for the fields that the line does not have.

Service accounts are the accounts outside systems sign in with, not people. An org admin creates one, issues it a token, and gives the token to the system. The token carries only the integration scopes (`releases.read`, `files.read`, `erp.write`): it reads the feed, the BOM of each release and the released files, and it writes the ERP fields (see "ERP write-back" below). It cannot check out, check in, release or write anything else. A token keeps the scopes it was issued with, so a token issued before `erp.write` existed only reads. Issue a new one for write-back. The token value is shown once, at creation; the server stores only its hash.

A token carries a space-separated list of scopes. `full` grants everything, and every user token carries it. A token without `full` reaches only the feed, the BOM of a release, the released-file download, the release PDFs (`GET /releases/{id}/drawings` and `GET /releases/{id}/drawings/{output_id}`), the sync status of a release and the ERP write-back routes, each with the scope that the route needs. Every other route answers `403`. A route added later is closed to scoped tokens until it is listed in `crates/pdm-api/src/scopes.rs`.

  - `view` is `level` (the default) or `flat`. Any other value gives `400`. `format` is `json` (the default) or `csv`. Any other value gives `400`.
  - `view=level` with `parent={version_id}` gives the lines of that version, paged as above. The answer adds `parent`. Each child release is the release as it stood at this release. It is the newest release of the child version made at or before the release time, with a production release first. The `part_number` and `description` are today's values. A `parent` that is not a version of the organization gives `404`. A `parent` that is not an id gives `400`. `parent` with `view=flat` gives `400`.
  - `view=flat` gives the flat list. It has one line for each pair of child item and child version under the released version, at any level, and one line for each name that the PDM does not hold. Each line adds `quantity` and `level`. `level` is the smallest level where the line is found. Level 1 holds the children of the released version. The lines use the child releases as they stood at this release, as the level view does.
  - Only `model` and `assembly` references are walked. A `drawing` reference is not walked and is not in the flat quantities.
  - The flat `quantity` is the sum, over all paths from the released version, of the product of the `occurrences` along the path. A line whose `quantity` does not fit an `i32` has `occurrences` `0`.
  - A flat list that is too deep, too large or too big for an `i64` gives `400`. The `reason` is `bom_too_deep` for more than 32 levels, `bom_too_large` for more than 20000 lines, and `bom_overflow` for a sum that does not fit an `i64`. The message of `bom_too_large` says to read the BOM one level at a time.
  - `format=csv` gives the counted lines of the chosen view as `text/csv; charset=utf-8`. Paging does not apply. The header row is `level,parent_part_number,part_number,description,release_label,release_kind,version,kind,quantity,item_id,version_id,name,bom_type`. For `view=level`, `level` is `1`, or `2` with `parent`. For `view=level`, `parent_part_number` is the part number of the release, or of the `parent` version, and `quantity` is `occurrences`. For `view=flat`, `level` is the smallest level, `parent_part_number` is empty and `quantity` is the flat quantity.
  - In CSV, a cell that starts with `=`, `+`, `-`, `@`, a tab or a CR gets a leading `'`. A cell with a comma, a quote, a CR or a LF is quoted, and each quote in it is doubled.
  - The file name is `<part number>-<label>-bom.csv`, or `<part number>-<label>-flat-bom.csv` for `view=flat`. Each character that is not an ASCII letter, a digit, `.`, `_` or `-` becomes `_`.
  - The capability `release_bom_flat` is in `GET /capabilities`. A client that sees it can use `view=flat`.
  - Differences from SolidCraft's bill of materials. The BOM follows SolidCraft's five BOM types. These points differ on purpose:
    - The flat list also lists each `normal` subassembly. SolidCraft's list of parts lists only the parts.
    - SolidCraft sees inside a linked design only when the link keeps its components. The PDM always sees inside, because the linked design is its own item.
    - A component inside a design that is not a file of its own has no line. The files linked inside it count as uses of the design. Inside a component that is a reference or purchased, they count as references.
    - SolidCraft's quantity of a component (`bom_quantity`) and the copies made by a body pattern are not read.
    - When a client does not say whether a phantom has bodies of its own, the BOM gives the warning `phantom_bodies_unknown`.
- `GET /service-accounts` → `{ service_accounts }`. Org admin. Each has `id`, `name`, `created_at` and `token_count`.
- `POST /service-accounts` `{ name }` → `{ service_account }`. Org admin. The name is trimmed, 1 to 100 characters, and one per organization: a name in use answers `409`. Audited as `service_account.created`.
- `DELETE /service-accounts/{id}` → `{ ok: true }`. Org admin. Deletes the account and, with it, its tokens. `404` for an unknown account. Audited as `service_account.deleted`.
- `POST /service-accounts/{id}/tokens` `{ name?, expires_in_days? }` → `{ token, account_token }`. Org admin. The token value is shown once, here. `name` defaults to `integration-token`. `expires_in_days` is 1 to 3650; without it the token does not expire on its own. Audited as `service_account.token_created`.
- `GET /service-accounts/{id}/tokens` → `{ tokens }`. Org admin. Each has `id`, `name`, `scopes`, `created_at`, `last_used_at` and `expires_at` — never the hash or the value.
- `DELETE /service-accounts/{id}/tokens/{token_id}` → `{ ok: true }`. Org admin. Revokes one token; it stops working at once. `404` for an unknown or already revoked token. Audited as `service_account.token_deleted`.

A scoped token downloads released files only: `GET /versions/{version_id}/blob` answers `404` unless the version is one a release of the organization released, so ids cannot be probed.

#### ERP write-back (`crates/pdm-api/src/erp_writeback.rs`)

The ERP writes only the fields that it owns. Each write needs an editor, or a service token with the `erp.write` scope. The audit event of a token's write has no actor. A system name is stored in lower case and has at most 40 characters. An external ID has at most 200 characters. An item or a release of another organization answers `404`.

- `PUT /items/{id}/properties/{key}` and `DELETE /items/{id}/properties/{key}`: a service token can use them for keys that start with `erp.`. Any other key answers `403`. An editor can write any key, also the `erp.` keys.
- `GET /items/{id}/external-ids` → `{ external_ids }`, ordered by system. Each has `item_id`, `system` and `external_id`. Any member. A service token gets `403`: it reads the IDs in the feed, or in the answer of the two routes below.
- `PUT /items/{id}/external-ids/{system}` `{ external_id }` → `{ external_ids }`. Sets the ID of the item in a system, and replaces the ID that it had there. `409` when another item of the organization has the same system and ID. `422` when the item already has 20 external IDs and the system is new. A change is audited as `item.external_id_set`.
- `DELETE /items/{id}/external-ids/{system}` → `{ external_ids }`, the IDs that are left. `404` when the item has no ID for the system. Audited as `item.external_id_deleted`.
- `GET /releases/{revision_id}/sync` → `{ sync }`, ordered by system, and empty when no status was recorded. Any member, or a service token with `releases.read`. Each row has `revision_id`, `system`, `status`, `erp_reference`, `reason`, `updated_by` (null for a service token) and `updated_at`.
- `PUT /releases/{revision_id}/sync/{system}` `{ status, erp_reference?, reason? }` → `{ sync }`. `status` is `pending`, `synced` or `failed`; any other value answers `400`. `synced` needs `erp_reference` and `failed` needs `reason`; without it the answer is `400`. The row keeps only the field that belongs to its status. Each call is audited as `release.sync_status_set`. The portal shows the statuses in the **ERP sync** column of the Revisions tab.

#### Release PDFs for a service token

The server gives a scoped token two more routes for release PDFs:

- `GET /releases/{revision_id}/drawings` (`releases.read`) → `{ release_id, state, error, job_id, drawings }`. `state` is one of four values:
  - `pending`: the newest `drawing.pdf` job is queued or running.
  - `failed`: the newest job failed or died. `error` holds its last error, or null when it is empty.
  - `ready`: the release has PDFs.
  - `none`: the release has no PDFs and no job is open.

  A cancelled job counts as ended. The state then follows the PDFs, as for a done job. `job_id` is the newest job, or null. Each drawing has `output_id`, `drawing`, `name` (the drawing's name in its file), `source_version_id`, `sha256`, `size_bytes`, `created_at`, `made_later` (`false` when the job did not record it) and `url`.
- `GET /releases/{revision_id}/drawings/{output_id}` (`files.read`) → the PDF bytes, `Content-Type: application/pdf`, with `Content-Digest` and a `Content-Disposition` file name made of the part number, the release label and the drawing name. The server checks the bytes against the recorded SHA-256. It answers `409` when they changed outside the PDM, and `404` when the file is gone.

The server answers `404` for another organization's release. It also answers `404` for an output that is not a PDF of this release.

### ERP release messages (`crates/pdm-api/src/release_messages.rs`, `crates/pdm-erp`)

An org admin registers endpoints. The server sends a signed `POST` to each endpoint when a release is published, when a newer release supersedes a release, when the PDFs of a release are made, when an item becomes obsolete, when a version is checked in, when a handoff is requested, and when an approval is needed. The feed stays the record. A receiver that misses a message reads `GET /releases` again. The message id is the outbox row id. It is also the idempotency key, so a receiver drops a message id that it has already seen.

Message kinds:

| Kind | Made when | `data` |
|---|---|---|
| `release.published` | A release is published. | `{ release_id, release }`: the revision id and the feed entry of the release. |
| `release.superseded` | A newer release of the same kind supersedes an older release. | `{ release_id, superseded_by, release }`: the older revision id, the newer revision id and the feed entry of the older release. |
| `release.drawings` | The job that makes the PDFs of a release ends (see "Release PDFs" below). | `{ release_id, job_id, state, error, drawings, part_number, release }`: the revision id, the id of the job that ended (a receiver can drop a second message of the same job), `state` (`ready`, `none` or `failed`), the error text when `failed` (otherwise null), the PDFs of the release (the list of `GET /releases/{id}/drawings`), the part number and the feed entry. |
| `item.obsoleted` | An item becomes obsolete. | `{ item_id, releases }`: the item id and all its releases, both kinds, oldest first. |
| `item.checked_in` | A version is checked in (issue #189). | `{ item_id, part_number, version_id, seq, version, revision, filename, commit_message, user_id, user_name }`. |
| `checkout.handoff_requested` | A handoff request is made (issue #189). | `{ request_id, item_id, part_number, requested_by, requested_by_name, holder_id, holder_name, message, created_at }`. |
| `approval.requested` | An approval is requested, on the item's own approval route and on the release route (issue #189). | `{ request_id, item_id, part_number, requested_by, assignees }`. |

- The `release` field is the feed entry of `GET /releases/{id}`. Its `state` is the state when the server dispatched the message. The embedded entry has the same `bom` key as the feed.
- A preliminary release supersedes only a preliminary release. A production release supersedes only a production release.
- A `release.drawings` message is sent when the job ends: `ready` or `none` after a run that worked, and `failed` after the last try. A try before the last one sends nothing. A connector reads `GET /releases/{revision_id}/drawings` for the PDFs and their download links.
- An item with no release gets no `item.obsoleted` message. An ERP sees releases only.
- An endpoint gets only messages for changes made at or after the time the endpoint was added. For older releases, the endpoint reads the feed.
- An endpoint that is off gets no new messages. Its waiting deliveries wait until the endpoint is on again.
- The server sends the messages of one endpoint one at a time, in the order in which it dispatched them. The server dispatches a `release.superseded` message one pass after the `release.published` message of the newer release, so a later message can arrive before it. A retry can also bring a message after a newer one. The order of arrival is not guaranteed.
- A change of the URL or a new secret applies to the deliveries that wait too. A change of the kinds applies to new messages only.

Chat presets (issue #189). An endpoint can send the chat service's own incoming-webhook message instead of the signed JSON envelope:

- The `preset` field is `""` (absent, `null` or `"none"`), `"slack"`, `"discord"` or `"teams"`. An unknown preset answers 400.
- Slack and Teams get `{"text": "<one line>"}`; Discord gets `{"content": "<one line>"}`. The line names the event and the item (its part number), and the people it concerns.
- The signature covers those bytes, like every other body: a receiver verifies `webhook-signature` over the received body as usual.
- The delivery stores the body the endpoint gets. An endpoint without a preset and one with a preset can both select the same kind; each gets its own format.
- The test message follows the preset too: a preset endpoint answers the test with its own format.

Body. The server makes the body once for each outbox row, and it sends the same bytes on every try:

```json
{
  "id": "6f1a9c2e-0b7d-4e35-8a61-2d9c4b7e1f08",
  "type": "release.published",
  "timestamp": "2026-12-15T09:30:00Z",
  "data": {
    "release_id": "b3d4e5f6-1a2b-4c3d-9e8f-7a6b5c4d3e2f",
    "release": {
      "id": "b3d4e5f6-1a2b-4c3d-9e8f-7a6b5c4d3e2f",
      "item_id": "c4e5f6a7-2b3c-4d4e-8f9a-8b7c6d5e4f3a",
      "part_number": "BE-000123",
      "label": "A",
      "kind": "production",
      "state": "current",
      "...": "..."
    }
  }
}
```

The `...` marks the other feed fields, which the feed entry of `GET /releases/{id}` lists.

The server sends no message for a release row that has no release in the organization. The message `id` is not the release `id`.

Headers of each message:

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `User-Agent` | `FoundryPDM/<crate version>` |
| `webhook-id` | The message id (the outbox row id). |
| `webhook-timestamp` | The send time, in Unix seconds. |
| `webhook-signature` | `v1,<base64 of HMAC-SHA256>`. |
| `Idempotency-Key` | The message id (the outbox row id). |
| `X-FoundryPDM-Kind` | The message kind, or `endpoint.test` for a test message. |
| `X-FoundryPDM-Delivery` | The delivery id. |

The signature follows the Standard Webhooks scheme (https://www.standardwebhooks.com). The secret has the form `whsec_` followed by the base64 of 32 random bytes. The HMAC key is the decoded base64 after the `whsec_` prefix. The signed content is `<webhook-id>.<webhook-timestamp>.<body>`. The server's unit test checks the signing test vector of the Standard Webhooks reference library (`test_sign_function` in its Python tests).

Checking a message:

1. Read `webhook-id`, `webhook-timestamp` and `webhook-signature`.
2. Refuse the message when its time stamp is more than 5 minutes from your clock.
3. Decode the secret after `whsec_` from standard base64. That is the HMAC key.
4. Compute HMAC-SHA256 over `<webhook-id>.<webhook-timestamp>.<body>`, with the body as the raw bytes received. Encode the result in standard base64.
5. Compare the result, in constant time, with each `v1,` value in `webhook-signature`. The header can hold several values, separated by spaces.
6. If you have already processed the `webhook-id`, skip the message. Answer 2xx either way.

This Python example (standard library only) does steps 2 to 5:

```python
import base64
import hashlib
import hmac
import time


def verify(secret, webhook_id, webhook_timestamp, webhook_signature, body):
    """Return True when the message is current and signed. body is bytes."""
    # Step 2: refuse a time stamp more than 5 minutes from the clock.
    if abs(time.time() - int(webhook_timestamp)) > 300:
        return False
    # Step 3: the key is the decoded secret after the prefix.
    key = base64.b64decode(secret.removeprefix("whsec_"))
    # Step 4: sign the id, the time stamp and the raw body.
    signed = webhook_id.encode() + b"." + webhook_timestamp.encode() + b"." + body
    expected = base64.b64encode(hmac.new(key, signed, hashlib.sha256).digest()).decode()
    # Step 5: compare in constant time with each v1 value.
    return any(
        hmac.compare_digest(part[3:], expected)
        for part in webhook_signature.split()
        if part.startswith("v1,")
    )
```

Retry rule:

- A 2xx answer makes the delivery `delivered`.
- No answer (a network error or a timeout), 408, 429 and 5xx answers are retried. When the tries reach the maximum, the delivery is `failed`.
- Any other status is `failed` at once. That includes 1xx, 3xx and other 4xx answers.
- The server does not follow a redirect. A 3xx answer is `failed` at once.
- The server does not read the answer body. It keeps the HTTP status and the reason of the last try.
- If the URL no longer passes the URL check, or the secret is not a valid `whsec_` value, the delivery is `failed` at once.
- If the stored secret cannot be opened because no ready settings key opens it, the server retries the delivery, as it does for no answer.
- The wait before each next try is 1 minute, then 2, 4, 8, 16 and 32 minutes, then 1 hour for each next wait. `PDM_RELEASE_MESSAGES_RETRY_SECS` sets the first wait (60 seconds by default). Each next wait is double the one before, up to 1 hour. `PDM_RELEASE_MESSAGES_MAX_ATTEMPTS` sets the number of tries (10 by default). With the defaults, the last try comes about 4 hours after the first.

Routes. Every route is for org admins only, and every route is scoped to the admin's organization. A route that changes data is audited. The audit action follows each route.

- `GET /release-messages/endpoints` → `{ endpoints }`. Org admin. Each endpoint has `id`, `url`, `kinds`, `enabled`, `secret_state`, `preset`, `created_at` and `updated_at`. The secret is not in the answer. `secret_state` is `sealed` (the settings key opens the secret), `plain` (the secret is stored without a settings key) or `unreadable` (the secret is sealed, and no ready key opens it). `preset` is `""`, `"slack"`, `"discord"` or `"teams"`.
- `POST /release-messages/endpoints` `{ url, kinds, enabled?, preset? }` → `{ endpoint, secret }`. Org admin. The URL must be an absolute `https://` URL with a host, at most 2048 characters. It may use `http://` only when `PDM_RELEASE_MESSAGES_ALLOW_HTTP` is on. It must not hold a user name or a password. `kinds` lists at least one of `release.published`, `release.superseded`, `release.drawings`, `item.obsoleted`, `item.checked_in`, `checkout.handoff_requested` and `approval.requested`. `enabled` defaults to `true`. `preset` follows the rules above; it defaults to `""` (the signed JSON envelope). A URL that fails a rule answers 400, and the error text gives the reason. A missing or unknown kind, or an unknown preset, answers 400. The secret is in the answer once. With `PDM_SETTINGS_KEY_REQUIRED` on and no settings key set, the request answers 409 `settings_key_not_set`. If the settings key file is broken, it answers 409 `settings_key_broken`. Audited as `release_endpoint.created`.
- `PATCH /release-messages/endpoints/{endpoint_id}` `{ url?, kinds?, enabled?, preset? }` → `{ endpoint }`. Org admin. Each field is optional, and each value follows the rules of the POST; `preset: null` clears the preset back to the signed JSON envelope. A body with no field answers 400 "nothing to change". `404` for an unknown endpoint. Audited as `release_endpoint.updated`.
- `DELETE /release-messages/endpoints/{endpoint_id}` → `{ ok: true }`. Org admin. Deletes the endpoint and, with it, its deliveries. `404` for an unknown endpoint. Audited as `release_endpoint.deleted`.
- `POST /release-messages/endpoints/{endpoint_id}/secret` → `{ endpoint, secret }`. Org admin. Makes a new secret, shown once. The old secret stops working at once. `404` for an unknown endpoint. It follows the same settings key rules as the POST. Audited as `release_endpoint.secret_changed`.
- `POST /release-messages/endpoints/{endpoint_id}/test` → `{ delivered, status, error }`. Org admin. Sends one `endpoint.test` message at once. `404` for an unknown endpoint. `status` is the HTTP status, or `null` when there was no answer. `error` gives the reason the message did not deliver. The server stores no delivery for the test. Each test has a new `webhook-id`. The test works for an endpoint that is off. With a stored secret that cannot be read, it answers 409 `settings_secret_unreadable`. Audited as `release_endpoint.tested`.
- `GET /release-messages/deliveries?endpoint_id=&status=&limit=` → `{ deliveries }`. Org admin. `status` is `pending`, `delivered` or `failed`. `limit` defaults to 50 and is kept between 1 and 200. An unknown `endpoint_id` answers 404. Another `status` answers 400. The list is newest first. Each delivery has `id`, `outbox_id`, `endpoint_id`, `kind`, `status`, `attempts`, `next_try_at`, `last_status`, `last_error`, `created_at`, `updated_at` and `delivered_at`. The body is not in the answer. This route is not audited.
- `POST /release-messages/deliveries/{delivery_id}/retry` → `{ delivery }`. Org admin. `404` for an unknown delivery. Only a `failed` delivery can be retried. Any other delivery answers 409 `delivery_not_failed`. The retry sets `attempts` to 0 and sends the message again with the same `webhook-id`. Audited as `release_delivery.retried`.

A service-account token gets `403` on every route here. A user below the admin role gets `403` on every route here.

The audit rows keep the endpoint URL without its query and fragment, because every member can read the audit log. The answers to the admin give the whole URL.

`GET /capabilities` lists `release_messages`.

### Files / versions
- `PUT /blobs` — raw body → `{ blob: { sha256, size_bytes, ... } }` (content-addressed, org-scoped).
  The server writes the body to the store as it arrives, so its memory does not grow with the
  upload. A body over `PDM_MAX_UPLOAD_BYTES` (default 2 GiB) gets **413**, at once when
  `Content-Length` is over the limit. An empty body gets `422`. An upload that stops part way
  stores nothing, and so does one that is still arriving when the vault folder fails its check.
- A lease is held by one holder: the user, the `workstation` and an optional `session` (trimmed text, at most
  200 characters, no control characters). A missing `workstation` or `session` is the empty string. The
  same user on another workstation or session is another holder.
- `GET /items/{id}` has `lease`: null, or the live lease with its holder, `{ user_id, display_name, email, workstation,
  session, acquired_at, lease_expires_at }`. This is the shape of the `lock` in a `held_elsewhere` refusal. Staff of
  any role see it. A lease that ended shows as null.
- `POST /items/{id}/checkout` `{ workstation?, session? }` → `{ lock, base_version }`. The holder renews a live
  lease: the end moves forward, and `lock.acquired_at` and `base_version_id` stay. A live lease held by
  someone else gives 409 `error.reason` = `held_elsewhere`, with the holder in a top-level `lock`:
  `{ user_id, display_name, email, workstation, session, acquired_at, lease_expires_at }`. The message starts with
  "item is locked by another user or workstation". An ended lease goes to the next caller, with the current
  head as its base.
- Deleting an item whose version another version uses gives `409` with reason `version_in_use`. The item that uses it
  goes first. A drawing with a release PDF of the item cannot go first (409 `release_pdf_in_use`), so archive both
  instead. A project delete removes its assemblies and parts together, and it works. When an item outside the
  project uses a version of an item in it, the project delete gives `409` with reason `project_version_in_use`.
- `DELETE /items/{id}/checkout?workstation=&session=&force=&reason=` undoes a checkout. The holder releases its lease, and a
  request with no `workstation` releases a lease of the same user. `force=true` lets the same user release a
  lease from another workstation or session, and lets an admin release any lease. Another holder without
  `force` gets 409 `held_elsewhere` with `lock`. An admin who releases another user's lease must name a
  `reason` (at most 200 characters, no control characters), else `400`; the audit row records it. With no live
  lease the answer is `200 { ok: true, released: false }`. A release answers `{ ok: true, released: true }`.
  The audit row `item.undo_checkout` has `holder`, `workstation`, `session`, `forced` and `reason`.
- Handoff requests (issue #189). A user asks the holder of a check-out to hand the item over. The holder
  sees the request on the item page and by mail (when mail is configured), and can check in, release the
  lock (both as usual), or answer. The request also goes out as a `checkout.handoff_requested` message to
  the organization's webhook endpoints.
  - `POST /items/{id}/handoff` `{ message? }` → `{ request, emailed }`. Any signed-in caller of the
    organization. `message` is at most 2000 characters, no control characters. The item must have a live
    lease held by someone else: `409 not_checked_out` when nobody holds it, `409 own_checkout` when the
    caller holds it, `409 handoff_open` when an open request already exists. `emailed` says whether the
    holder was mailed; a mail failure never refuses the request. Audited as `item.handoff_requested`.
  - `GET /items/{id}/handoffs` → `{ requests: [HandoffRequest] }`. The item's requests, open ones first
    and then the newest settled ones, at most 20. Any signed-in caller of the organization.
  - `POST /items/{id}/handoffs/{request_id}/reply` `{ answer }` → `{ request }`. The holder the request
    names answers it: `403` for anyone else, `400` for an empty answer, `409 handoff_not_open` once it is
    settled. `answer` follows the rules of `message`. Audited as `item.handoff_answered`.
  - `DELETE /items/{id}/handoffs/{request_id}` → `{ request }`. The requester cancels their own open
    request: `403` for anyone else, `409 handoff_not_open` once it is settled. Audited as
    `item.handoff_cancelled`.
  - A `HandoffRequest` has `id`, `item_id`, `part_number`, `requested_by`, `requested_by_name`,
    `holder_id`, `holder_name`, `message`, `status` (`open`, `answered` or `cancelled`), `answer`,
    `answered_by`, `created_at` and `answered_at`. The names are display names, or emails when a display
    name is empty.
- `POST /items/{id}/checkin` `{ sha256, commit_message?, base_version?, filename?, mime_type?, new_version?,
  workstation?, session?, keep_lease?, references?, unresolved_references?, own_bodies? }` → `{ version, lock }`.
  `references` lists the versions that the new version uses: `[{ version_id, occurrences?, kind? }]`. `occurrences`
  is from 1 to 1000000 and defaults to 1. `kind` is `model`, `assembly` or `drawing` and defaults to `model`.
  For a `model` or `assembly` reference, `occurrences` is the number of placements. For a `drawing` reference,
  it is the number of drawings that draw the version.
  Each `version_id` must be an existing version of the organization, else `422`. A version given twice, a count
  out of range, an unknown kind or more than 5000 references also give `422`. The references are stored with
  the new version. A check-in that names none stores none.
  `unresolved_references` lists the files that the new version uses and that the PDM does not hold:
  `[{ name, occurrences?, kind? }]`. `name` is the reference as the file holds it, from 1 to 1024 characters, with no
  control character. `occurrences` and `kind` follow the rules of `references`. A name given twice, an empty or
  too long name, or a control character gives `422`. The names are not matched to versions. The
  `references` and `unresolved_references` lists have at most 5000 entries together, else `422`. The
  unresolved references are stored with the new version. The answer gives `unresolved_references` in the
  version, the number that the check-in stored. A request with a `workstation` must come from
  the holder, else 409 `held_elsewhere` with `lock`. A request with no `workstation` checks the user only. With
  no live lease the answer is 409 `not_checked_out` (message "no active checkout"). A stale `base_version` gives
  409 `stale_base`. `keep_lease: true` keeps the lease, renewed, with the new version as its base, and `lock`
  is that lease. Otherwise `lock` is null and the lease ends. The audit row `item.checkin` has `kept_lease`.
  The version records `references_reported`: `true` if the body has `references` or `unresolved_references`,
  also as an empty list, else `false`. A client that read a design and found no links sends `references: []`.
  **BOM types (capability `bom_types`).** A use in a BOM has one type: `normal`, `phantom`, `reference`,
  `purchased` or `inseparable`. A `references` or `unresolved_references` entry may give `bom_types`, a map of
  type word to count, for example `{ "reference": 1, "purchased": 1 }`. A use that the map does not name is
  `normal`. Each count is 0 or more, and the counts add up to at most `occurrences`. When the map gives a
  `normal` count too, the counts must add up to exactly `occurrences`. A `drawing` has no type other
  than `normal`. A bad map gives `422`, and the message names the version or the name. The check-in may also give
  `own_bodies` (true or false): the design of this version has bodies of its own, besides the versions it links.
  Without it the BOM cannot tell whether a phantom has bodies of its own, and it warns `phantom_bodies_unknown`.
  The version stores the types. A client that sends no types gets `normal` for every use.
  The new version stores `workstation`. An outside account gets the version without `workstation`.
  Verifies the blob SHA. `new_version` (default `false`)
  controls versioning: a plain save is a new **revision** of the current version (V1 - R2), while
  `new_version: true` starts a new **major version** (V2 - R1). A new major version also flags the
  item's NC programs as outdated; a plain revision does not. **Version** includes `id`, `seq`,
  `version`, `revision`, `file_id`, `author_id`/`author_name`, `commit_message`, `base_version_id`,
  `blob_id`, `sha256`, `size_bytes`, `native_format`, `mime_type`, `measurements`,
  `thumbnail_sha256`/`size`.
- `GET /items/{id}/versions` → `{ versions: [Version] }` (newest last). Each version has `workstation`, the
  computer that checked it in. It is null for an older version and for a check-in with no `workstation`.
  Each version also has `reference_items`, the number of distinct items that it uses, and
  `unresolved_references`, the number of files that it uses and the PDM does not hold.
  `references_reported` is `true` when the client reported the version's references, `false` when it did not,
  and null for a version made before the server recorded it.
  A version has `measurements`, the `design.analyze` result, when the worker stored one. It is absent before
  that and for a file that the worker does not measure. `GET /items/{id}` (`head_version` and `versions`) and
  `GET /versions/{id}` give the same field.
- `GET /versions/{id}/references?offset=&limit=` → `{ references: [Reference], total }`: the versions this version
  uses. `offset` defaults to 0. `limit` defaults to 100 and is at most 1000, else `422`. A reference has `bom_types` (the uses of each BOM type with a count above 0, `normal` too), `item_id`,
  `item_number` (the part number of the item), `version_id`, `version` (the `seq` of that version), `kind` and
  `occurrences`. `total` counts every reference, not only the page. An unknown version, and a version of
  another organization, give 404.
- `GET /versions/{id}/unresolved-references?offset=&limit=` → `{ unresolved_references: [{ name, kind, occurrences, bom_types }], total }`:
  the files that this version uses and that the PDM does not hold, sorted by name. Paging, `total` and the `404` rules
  are the same as for `GET /versions/{id}/references`. Outside accounts cannot call this route.
- `GET /versions/{id}/used-by?offset=&limit=` → `{ used_by: [Reference], total }`: the versions that use this
  version. It has the same fields and paging as `references`, and the same 404 rules.
- `GET /versions/{id}` → `{ version: Version }`. The version has the same fields as a row of
  `GET /items/{id}/versions`, including `workstation`. An unknown version, and a version of another
  organization, give 404.
- `GET /versions/{id}/bom?offset=&limit=` → `{ version, counts, warnings, lines, total, not_counted, offset, limit }`. The BOM of a version now. It has the same lines, `not_counted`, warnings, counts, order and paging as `GET /releases/{id}/bom`, and `version` is the header of the version with no release fields. The lines are computed when the route is read, from the version's references and the current release of each child, so a later release of a child changes them. They are not stored. `404` for an unknown version and one of another organization. Outside accounts cannot call this route.
- `GET /versions/{id}/blob` — raw bytes + `Content-Digest: sha-256=…`.
  The server sends the file as the store reads it, with `Content-Length`, so its memory does not
  grow with the file. `HEAD` gives the same headers and no body. A file that is missing in the
  store gets `502` (`storage_error`). If the store fails after the first bytes, the server ends
  the connection before the last byte. The other routes that send a stored file with no change
  (for example `/versions/{id}/model` and `/nc-programs/{id}/file`) do the same.
- `GET /versions/{id}/thumbnail`, `GET /items/{id}/thumbnail` — PNG preview (**auth-gated**; 401 without
  a token, 404 when none). `PUT /versions/{id}/thumbnail` — store a client-rendered preview (raw PNG body).
- `GET /versions/{id}/model` — the version's interactive 3D model (an OBJ mesh the worker's `preview.model`
  job exported), raw bytes + `Content-Digest: sha-256=…` (**auth-gated**; 404 when the version has no model,
  with the job's recorded reason when there is one). The portal's Preview tab loads it into a WebGL viewer
  (orbit/pan/zoom/fit, bounding box and point-to-point measurement). `POST /versions/{id}/model` (editor)
  → `{ job: Job }` queues the export again; the version carries `model_sha256`, `model_size_bytes`,
  `model_format` and `model_error` in its version rows.

- `POST /projects/{id}/restore-as-of` (editor) `{ as_of, folder_id?, dry_run?, commit_message? }` — puts the
  project (or one folder of it, with its sub-folders) back to the versions it held at `as_of`, as new
  check-ins: every item whose head does not hold the content of the version current at the date gets that
  version checked in again, with its references, preview and derived files. `as_of` is RFC 3339, a date
  alone (its start in UTC) or `YYYY-MM-DDTHH:MM` (UTC); anything else gives `400`. Items already at the
  date, items made after it (no version at the date) and items with a live checkout are skipped and
  reported. The answer is `{ as_of, dry_run, restored, skipped, items: [{ item_id, part_number, action,
  reason?, from_version_id?, from_seq?, new_version_id?, new_seq? }] }`. `dry_run: true` works out the
  plan without writing. Each restored item records `item.restored`; the run records `project.restored`.
- `GET /items/{id}/versions/compare?a={version}&b={version}` → `{ item_id, a, b, properties_note }`: two
  versions of one item side by side. Each side is the version (the fields of `GET /versions/{id}`) with
  `references` and `references_total`, `unresolved_references` and `unresolved_references_total`, and
  `properties`: the item's properties at that version's check-in time, as `[[key, value], …]` sorted by
  key. The properties are rebuilt from the audit log (`item.property_set`, `item.property_deleted`); a
  property an import set without an audit row is not rewound, and `properties_note` says so. A version
  that is not one of the item's gives `404`; the same version twice gives `400`.

### Part documents (issue #83)

A part's documents come in two kinds. An **owned** document is stored under the part: it is an item
of its own (its versions, its preview, its own page) that the part's file list shows, it stays out of
the item lists, search and counts, and it goes with the part when the part is deleted. A **shared**
document is a regular item kept in one managed place; parts link to it by its id, so moving the
document keeps every link working. A release of the part pins the exact version of every document of
the part (owned and shared) in the same transaction as the revision.

- `GET /items/{id}/documents` → `{ documents: [PartDocument] }`: the documents the part owns and the
  shared documents linked to it, owned first, then by part number. A `PartDocument` has `document_id`,
  `part_number`, `description`, `classification`, `owned` (true when the part owns it), `role` (the
  link's role for a shared document, `owned` for an owned one), `filename`, `mime_type`,
  `head_version_id`, `head_seq`, `head_committed_at`, `head_sha256` and `versions` (how many versions
  the document has). `head_version_id` is null while the document has no version. Any member who can
  open the item can read it.
- `POST /items/{id}/documents` (editor) `{ filename, sha256, mime_type?, description? }` →
  `{ document: PartDocument }`: a document the part owns. Upload the bytes first (`PUT /blobs`); the
  blob must exist and verify, as a check-in requires. The document becomes an item stored under the
  part, in the part's project and folder, with its own part number in the DOC category and its first
  version. The audit row `item.document_added` names the part. A document cannot own documents
  (`422`): documents are stored under parts, not under other documents.
- `POST /items/{id}/document-links` (editor) `{ document_id, role? }` → `{ linked: true, role }`:
  link a shared document to the part. The document must be an item of the organization that no part
  owns; an owned document, a foreign item (404) and a second link of the same pair (409) are refused,
  and so is an item linking to itself (422). A document cannot link documents either (422). `role` is
  trimmed, `document` when empty, at most 64 characters. The audit row `item.document_linked` names
  the part.
- `DELETE /items/{id}/document-links/{document_id}` (editor) → `{ unlinked: true }`: unlink a shared
  document. The document stays where it is; the other parts' links are untouched. 404 when the link
  does not exist. The audit row `item.document_unlinked` names the part.
- `DELETE /items/{id}/documents/{document_id}` (editor) → `{ deleted: true }`: delete a document the
  part owns. Only the part that owns the document can delete it, archived documents included (they are
  hidden from the file list but still stored under the part). A live checkout of the document refuses
  the delete, as it does for any item, and a document whose version a release pinned gives 409
  `version_in_use` ("pinned by a release"). When a release PDF of another item, the part included, is
  made from the document, the answer is 409 `release_pdf_in_use` (see `DELETE /items/{id}`). The audit
  row `item.document_deleted` names the part.
- Moving a part (`PUT /items/{id}` with `folder_id`) takes the documents it owns with it, so they stay
  stored under the part in its new folder. Deleting a part refuses (409) while one of its documents
  holds a live checkout, as deleting the document alone does.
- A document is an item like any other: its versions come from `POST /items/{document_id}/checkin`
  (with its checkout), its bytes from `GET /versions/{version_id}/blob`, and its preview from the
  same routes and renderer as any item's. `GET /items/{id}/where-used` gains `document_parts`: the
  parts that own or link the item as a document, each with `item_id`, `part_number`, `description`,
  `owned` and `role`.
- `GET /items/{id}/revisions` gives each revision a `documents` list: what the release pinned —
  `document_id`, `part_number`, `role`, `shared`, `filename`, `version_id`, `seq` and `sha256` for
  every document of the part at its head version at release time. Releases made before part documents
  keep an empty list. A document whose version a release pinned cannot be hard-deleted alone (409
  `version_in_use`, or `release_pdf_in_use` when the release has a PDF made from it); deleting the
  released part takes its releases, pins and owned documents with it.
- The capability `part_documents` is listed by `GET /capabilities`.

### Generated outputs (issue #86)

The item's `outputs/` folder: the generated files (flat pattern DXF, converted STEP, PDF drawing)
with the provenance and staleness rules of `docs/vault-folder-tree.md` §1. Every row records the
exact source version and the inputs the generator saw. Outputs are never edited in place:
regenerating appends a new recorded output, so an output pinned to an earlier release keeps its
own row. `flat_pattern_artifacts` (migration 0021) remains the nesting resolution's table.

- `GET /items/{id}/outputs` → `{ item_id, part_number, head_version_seq, outputs: [Output] }`
  (any signed-in user). **Output**: `id`, `kind` (`flat_pattern_dxf`|`step`|`pdf`), `kind_label`,
  `sha256`, `size_bytes`, `source_version_id`, `source_version_seq` (null when the version is
  gone), `origin` (`generated` when the server made it, `uploaded` when a person attached it —
  an uploaded file is never presented as a verified generated file), `generator`, `inputs`,
  `state`, `state_reason`, `in_use`, `pinned_release` and `created_at`, newest first.
  `state` is computed on read, never stored:
  - `current` — the stored bytes hash to the recorded SHA-256, the source version is still the
    head and the inputs have not changed;
  - `stale` — the source version is no longer the head (`state_reason` names both versions), or
    an input the generator saw changed since: for a flat pattern the router-layers setting, or
    the design file itself (a redone conversion replaces the version's `.sc` artifact without
    creating a version, which the head check alone would miss);
  - `tampered` — the stored blob no longer hashes to the recorded SHA-256: it changed outside
    the PDM and is not served as a verified file;
  - `unavailable` — the blob could not be read at all.
  `in_use` (flat patterns only) is true when the row's bytes are the item's current flat pattern
  (the sheet-metal spec's), so several current rows never leave the reader guessing which one
  the item resolves to. `pinned_release` is the label of the release whose version is this
  output's source version (null when it was never released). Every output is verified against
  the blob store on read, so a changed file is caught here, not only at download.

  `rebuilt_differently` and `rebuilt_bodies` are arrays of strings. Every row has them, and they
  are empty when none apply. They hold the texts that SolidCraft wrote when it rebuilt the design
  with another body shape. `rebuilt_differently` holds all of the texts, in order. `rebuilt_bodies`
  holds only the texts about a changed body. A text about a sketch only is in `rebuilt_differently`
  and not in `rebuilt_bodies`. A flat pattern from before this change, an uploaded one, and one
  made by a SolidCraft CLI older than 0.77.0 have empty arrays. A design with no saved bodies gives
  no texts, because SolidCraft has nothing to compare with. The PDM warns and does not refuse. To
  clear the warning, the user opens the design in the current version of SolidCraft, compares it
  with the bodies saved in it, saves it, checks it in, and makes the flat pattern again. The nest answers
  carry `rebuilt_parts`. See `docs/laser-nesting.md`.
- `GET /items/{id}/outputs/{output_id}` — the recorded output's bytes, with
  `Content-Digest: sha-256=…` and a `Content-Disposition` name of the part number plus the
  kind's suffix (`<part>-flat.dxf`, `<part>.step`, `<part>.pdf`). The stored bytes are checked
  against the recorded SHA-256 first, in the one read that serves them: an output modified
  outside the PDM answers **409** with "modified outside the PDM … regenerate it" instead of
  being served as verified, and one whose stored file is gone answers **404**.
- `POST /items/{id}/outputs/regenerate` `{ kind }` (editor) → `{ job, item_id, kind, repaired }`.
  Queues a fresh generation of `kind` for the item's head version (`flat_pattern_dxf` → the
  `sheet.flat-pattern` job, `step` → `cad.convert`). `pdf` answers **422**: release PDFs come
  from the release (see "Release PDFs" below). Any other kind also answers **422**. The item must have a checked-in version. The existing
  outputs stay: a successful run appends a new recorded output. A generated output of the kind
  whose blob was tampered with is repaired first — the corrupted blob is dropped so the
  regeneration's write is not deduplicated away by the corrupted file that is already there —
  and the repaired rows are listed in `repaired`. The job carries `require_cli`: with the CAD
  CLI missing or turned off in Settings › System it fails with the reason instead of ending
  "done" without producing anything. The audit event is `item.output_regenerate` with the
  `kind` and the `repaired` rows.
- The worker records the rows: `sheet.flat-pattern` writes a `flat_pattern_dxf` output (inputs:
  the router-layers setting, which design source it used and the design file's SHA-256),
  `cad.convert` a `step` output, and `POST /items/{id}/flat-pattern` (attach) a
  `flat_pattern_dxf` output with `origin: uploaded`.

### Release PDFs

The `drawing.pdf` job makes one PDF for each drawing of a release. It runs the SolidCraft CLI
`drawing.export` on a copy of each drawing in memory. It never changes a stored file. The
release data goes in the title block of the copy.

- A release PDF is an `item_outputs` row of kind `pdf`. Its `revision_id` names the release, and
  its `drawing` names the drawing inside its file. The row also has `release` (`id`, `label`,
  `kind`) and `drawing_name`. A release PDF is never `stale`, because it belongs to its release.
- One release has one PDF for each drawing. A repeated job makes no second row.
- A hard delete never takes a release PDF from an item that stays. A delete that would do so answers 409 (see `DELETE /items/{id}`).
- With the setting `release_drawing_pdf` on (see `GET /settings/release-drawing-pdf`), each release
  queues the `drawing.pdf` job in the release transaction. A release that the approval gate makes
  queues it when the decision makes the release. A refused release queues none. With the setting
  off, no release queues the job. The admin route below stays for releases made before the setting
  was on, or while it was off.
- `POST /releases/{revision_id}/drawings` (admin) queues the missing PDFs of one release. It
  answers `202` with `{job_id}`. It answers **409** while a drawing PDF job of the release is
  queued or running, and **404** for another organization's release or an unknown release. It
  also makes the PDFs of releases made before this change (`inputs.made_later` is true). It never
  replaces a PDF that exists.
- A `release.drawings` message is queued when the job ends. It is sent as `ready` or `none` after a run that worked, and as `failed` after the last try. See "ERP release messages".
- `GET /releases/{revision_id}/drawings` lists the PDFs of a release with their `state` (scope `releases.read`). `GET /releases/{revision_id}/drawings/{output_id}` downloads one (scope `files.read`). The routes are listed with the service token routes in "ERP release feed and service accounts" above.
- A release gets a PDF for each of these drawings:
  1. The released version, when it is a `.scdwg`.
  2. Each drawing in the released version, when it is a `.sc`, `.scprt` or `.scasm`.
  3. Each drawing in a part document that the release pins.
  4. Each drawing item whose newest version has a `drawing` reference to any version of the
     released item, when case 3 does not already give that drawing. The PDF then draws the
     released version of the part, and `inputs.sources[].pinned_version_id` names the version
     that the drawing pinned.

  A drawing file that the release pins, or that already has a PDF of the release, gets no second
  PDF when it gets a newer version.
- The title block cells of each sheet hold these values:

  | Cell | Value |
  |---|---|
  | `identification_number` | The part number of the drawing's item |
  | `revision` | The release label |
  | `approved_by` | The user who approved the release, or who released it |
  | `date_of_issue` | The release date, `YYYY-MM-DD` in UTC |
  | `created_by` | The author of the drawing's version |
  | `document_status` | `Released` for a production release, `Preliminary` for a preliminary release |

  The revision row also holds the description: `Production release` or `Preliminary release`.
  Only sheets with a `document_status` text cell get the status. A drawing with no title block
  still gets its PDF. Its stamp shows the release label. `inputs.cells_set` lists the cells that
  hold the release data.
- A drawing that fails does not stop the others. The job then fails and names each failed drawing.
  The PDFs made so far stay. A retry makes only the missing PDFs.
- Each CLI run has a time limit. `PDM_DRAWING_PDF_TIMEOUT_SECS` sets it, with a default of 300 s.
- The job needs the SolidCraft CLI (`PDM_SOLVECRAFT_CLI`). If the CLI is not set or is turned off
  in Settings › System, the job fails with that reason. The release itself is not affected.

### Production package (issue #187)

One ZIP for production hand-off: the chosen formats of a list of items (or an assembly and its
children), with a `manifest.json` naming every file's part number, revision, version and SHA-256.

- `POST /packages` `{ items: [uuid], formats?, version?, include_children? }` (any signed-in
  user; the generation below is an editor action) → the ZIP (`application/zip`,
  `Content-Disposition: attachment; filename="package-<stamp>.zip"`), with an
  `X-Package-Summary: items=N;files=M;queued=Q;missing=K;bytes=B` header for the caller.
  - `items` — 1 to 200 item ids; duplicates drop, the order is kept. An id that is not in the
    organization is listed in the manifest as missing, not a refusal.
  - `formats` — any of `native`, `step`, `pdf`, `dxf`; default `["native"]`; an unknown name
    **400**. The manifest and the ZIP follow the order asked.
  - `version` — `latest` (default): each item's head version. `released`: the version the
    item's latest **production** release pins (preliminary releases do not count); a
    released-only package **refuses** the whole request with **409**
    (`error.reason: "unreleased_items"`) when any item — selected or expanded — has no
    released version, naming them in the message.
  - `include_children` — follow the packaged versions' `version_references` and package the
    parts they use too, level by level (an item appears once; at most 200 items and 32 levels,
    past that **400**). The structure is what the versions recorded at check-in: a version
    whose references were never recorded expands to nothing.
- The ZIP holds one folder per item (`<part>/v<seq>/…`, the part number sanitised, an item-id
  suffix on a clash) and `manifest.json` last. **Manifest**: `generated_at`, `version_policy`,
  `formats`, `include_children`, `totals` (`items`, `files`, `bytes`, `queued`, `missing`) and
  `items`: per item `item_id`, `part_number`, `description`, `revision` (the production
  release label of the packaged version, null when it has none), `version_seq`, `version_id`,
  `via` (the parent version that pulled the item in, when it came in as a child), `files`,
  `queued` and `missing`. A **file** entry is `format`, `file` (its ZIP path), `sha256`,
  `size_bytes`, and — when it came from the outputs registry (issue #86) — `output_id` and
  `origin`. A `dxf` entry of a generated flat pattern whose texts name a changed body (see Generated
  outputs) also has `rebuilt_differently` and `rebuilt_bodies`, the texts of that output. A
  hand-attached DXF, a flat pattern with no texts or with texts about sketches only, and the
  other formats have neither key. Two formats that resolve to the same blob share one file (a
  checked-in STEP packaged as STEP is its own STEP, noted as such); the manifest still lists both
  formats.
- What each format resolves to, per packaged version:
  - `native` — the version's checked-in bytes.
  - `step` — the checked-in bytes when the file is already STEP; else the newest recorded
    `step` output of that version, else the version's converted-STEP pointer; else a
    `cad.convert` job is queued when the file converts and the caller is an editor with the CAD
    CLI on (`queued` entry with the job id — a job already running for the version is reported,
    not queued twice); else `missing` with the reason.
  - `dxf` — the newest recorded `flat_pattern_dxf` output of that version (generated or
    hand-attached), else the item's current flat pattern when the packaged version is the head;
    else a `sheet.flat-pattern` job is queued when the version has a design to flatten (native
    `.sc` or a converted artifact) under the same editor/CLI rules; else `missing`.
  - `pdf` — a recorded `pdf` output of that version; else `missing`: no PDF generator exists
    yet.
  A blob that changed outside the PDM is never packaged as a verified file: it answers
  `missing` with "changed outside the PDM … regenerate it" (the Outputs tab's Regenerate is
  the repair — a queued generation would hash to the same corrupted key).
- The build is audited as `package.created` (object type `package`) with the item count, the
  formats, the policy, and the file/queued/missing/byte totals.
- The portal offers it from the Items view's selection bulk bar ("Package") and from an item's
  detail header ("Package"); the dialog picks the formats, the version policy and whether to
  follow an assembly's children (pre-ticked for an assembly item).

### Search / audit
- `GET /search` → `{ results: [ItemSummary], page, limit, total, has_more }`. `q` is full text over
  the part number, the description and the item's full-text index; it may be empty or omitted, in
  which case the filters alone narrow the list. Filters combine with each other and with `q`:
  `project`, `include_archived`, `classification`, `state`, `kind` (`cad`, `img`, `pdf`, `dxf`,
  `txt`), `owner`, `folder`, `sheet_metal`, `sort` (`part_number`, `created_at`, `modified_at`,
  `classification`) and `dir` (`asc` or `desc`), plus `page` (default 1) and `limit` (default 50,
  at most 200).
  - `property_key` — only items with a property of that key ("has property"). With
    `property_value`, the property's value must match it: the value is read as a JSON literal when
    it parses (`6061` is the number 6061, `true` the boolean), otherwise as text, and a stored
    value answers the filter as JSON or as text — `material=6061` finds a number property as well
    as one stored as the string "6061".
  - `created_from` / `created_to` — inclusive ISO 8601 date or date-time bounds on the item's
    creation (`2026-01-31` and `2026-01-31T12:00:00Z` both work; a plain date means midnight
    UTC). A bound that is not a date is `422` (code `validation`).
  - `modified_from` / `modified_to` — the same bounds on the head version's commit time (the
    summary's `modified_at`). An item with no version has no commit time and is outside every
    modified range.
  - `modified_by` — the author of the head version (the summary's `modified_by`).
  - `used_in` — only items that a version of the named item references (the parts it uses).
    `uses` — only items that reference a version of the named item (the assemblies that use it).
    A named item that is not the caller's gives `404`.
- `GET /audit?item?` → `{ events: [ {id, action, object_type, actor_id, at, ...} ] }` (newest first; background-job
  rows are left out).
- `GET /audit?since=<id>&project=<uuid>&limit?` → `{ events, last_id, has_more, next }`: the rows recorded after audit id `since`, oldest
  first, background-job rows (`job.started`, `job.finished`, `job.failed`, object type `job`) included. `limit`
  defaults to 100, at most 200. `project` keeps only the rows whose `detail.project_id` is that project. Only the `since`
  form takes `project`. `last_id` is the organization's highest audit id, read before the rows. While `has_more` is true,
  `last_id` can be ahead of rows that this reply did not return, so continue from `next`. `next` is the last returned
  row's id while `has_more` is true. Otherwise it is the larger of `last_id` and the last returned row's id.
- An event about an item (object type `item`, or a `detail.item_id`) has the item's `part_number` in its `detail`.
  Events from an older server, and events about a deleted item, can have no part number. Background-job rows
  are not looked up.
- `GET /events/stream?since?` — live change hints for the caller's organization as Server-Sent Events, with the usual
  `Authorization: Bearer` header (read it with `fetch()`; an `EventSource` cannot send the header). Events:
  `change` (`id:` is the audit id; data `{audit_id, actor_id, action, object_type, object_id, item_id?, nest_id?, project_id}`,
  no detail, and `project_id` is `null` when the change has none), `ready` (`{last_id}`), `resync` (hints may have been missed: reconnect with `?since=`), `reset` (too
  many missed to replay: refresh everything) and `expired` (the sign-in ended; the stream closes). A comment line
  comes every 25 s. `503` (`live_unavailable`) while the server's database listener is not connected. With `?since=<id>`, the rows recorded after that id come first as `change` events. Opening the
  stream does not count as use of a web sign-in. Behind a proxy, see the Live updates section of
  `docker-server.md`. The stream has no `project` filter.

### Admin (Phase-1)
- `GET /paths/problems` (admin) → `{ projects: [...], folders: [...], items: [...] }` for the caller's organization. Each row has `id`, its `name` (an item row has `file_name`), its place (`project_id`, and `parent_id` for a folder or `folder_id` for an item) and `reason`. The reason is the name rule that the name breaks, or "Another name in this place differs only by case." An item with a folder of its file name beside it has the reason "A folder with this name is beside it." Only rows with no name key are listed (see Name rules). An item with no file is not listed: it gets its key at its first check-in. A save that keeps an old name does not check it, so a row in this list can still be saved until an admin renames it. The list has no paging.
- `POST /users` — create a user. `POST /users/{id}/tokens` — issue a token.
- `PUT /users/{id}` — admin updates a member's `display_name`, `role`, or `active`
  status within the current organization. Set `active: false` to disable access
  and `active: true` to enable it. Disabled users cannot sign in or authenticate
  with existing tokens. Disabling or demoting the last active administrator
  returns `409 Conflict`; this constraint also applies to concurrent updates.
- Host admins (see `docs/security.md`): `PUT /users/{id}/host-admin` `{ host_admin }` grants or
  revokes it for an active admin of any organization (`409` for a non-admin or the last host
  admin); `GET /host-admins` lists them. Both need a host admin, as do
  `POST /settings/cad-cli/update`, `POST /settings/solidcraft-web/update`,
  `POST /settings/dutchman/update`, `PUT /settings/gpu-policy`, `PUT /settings/tools/{tool}`,
  `POST /settings/tools/{tool}/install`, `DELETE /settings/tools/{tool}/files`,
  `GET /settings/tools/{tool}/versions` and changing `channel` in
  `PUT /settings/dutchman`. A host admin's password, tokens and account are changed only by a
  host admin.
- `POST /host/vault-check` (host admin) — re-run the validation of the vault folder
  (`PDM_STORAGE_LOCAL`) and answer with the report: `{ path, ok, checks }`, one check per
  `permissions`, `writes`, `atomic_replace`, `locking`, `filesystem` and `sync_compat`, each
  with `status` (`pass`, `warn` or `fail`) and `detail`. Only permissions, writes and atomic
  replacement can fail; locking, filesystem and sync problems warn (the store replaces blobs by
  atomic rename and never takes advisory locks). The server runs the same check at
  start; while a report has failures, blob writes are blocked (uploads and jobs answer with
  the reason) and reads keep working. A report without failures lifts the block. `400` when
  storage is S3/MinIO (no local vault folder), `403` for anyone else. The check writes and
  removes probe files of its own, so it is safe to run at any time. Re-checks run one at a
  time, off the async runtime, and the request gives up after 30 s: a folder that does not
  answer (a hung mount) answers `502` and leaves the stored report and any write block
  untouched. `pdm-cli vault-check
  [FOLDER] [--json]` runs the same checks from the command line before a deployment.
- `GET /settings/release-bom` → `{ release_bom_check, release_bom_skip_purchased }` (any member). `release_bom_check` is `warn` or `strict`. Default `warn`. `release_bom_skip_purchased` (capability `bom_types`) is true or false. Default false.
  `PUT /settings/release-bom` `{ release_bom_check?, release_bom_skip_purchased? }` (admin) changes the fields it names and answers with both stored values. An absent field keeps its value. A body with neither field gives `422`. Any other check value gives `422`.
  With `release_bom_skip_purchased` on, a `purchased` line needs no production release. It gives no `child_unreleased` and no `child_preliminary` warning, does not refuse in `strict`, and is not counted in the feed's `unreleased`. A purchased name that the PDM does not hold still warns and refuses. The setting is `Purchased parts need no production release` in the release checks of Settings.
  With `warn`, every release works as before, and its answer lists the warnings.
  With `strict`, a production release is refused with `409` and `reason` `bom_unreleased`. The refusal applies to a `model` or `assembly` line of the released version that is a name the PDM does not hold, has no release, or has only a preliminary release.
  A `drawing` line never refuses. An obsolete child follows the same rule. With a production release it does not refuse, and it gives the warning `child_obsolete`. A preliminary release of the item itself is never refused.
  The message names the parts in line order, for example `2 part(s) of this version are not released: CH-2 v1 (no release), far.sc (not in the PDM)`.
  With `require_approval_on_release` on, the check runs when the request is made and again when it is approved. It runs in the release transaction, after the BOM lines are written.
- `GET /settings/release-properties` → `{ part, assembly, drawing, used_keys }` (any member). Each kind is `{ mode, keys }`, where `mode` is `off`, `warn` or `strict`. Default `off`, with no keys. `used_keys` lists the property keys of the organization's items, sorted, at most 500.
  `PUT /settings/release-properties` `{ part?, assembly?, drawing? }` (admin) changes each kind that it names, each as `{ mode, keys }`, and answers as GET does. An absent kind keeps its rule. A body with no kind, a kind other than `part`, `assembly` or `drawing`, or a mode other than `off`, `warn` or `strict` gives `422`. A key that is empty after trimming, a key given twice, more than 50 keys or a key longer than 200 characters also gives `422`. A refused request stores nothing.
  A key is missing when the snapshot gives no value for it, or the value is null, or the value is text that is empty or only white space. The values 0, false, an empty list and an empty object count as values. The key `description` means the item's description, not a property. Keys compare exactly. A property that a service token wrote (an `erp.` key) counts in the same way.
  `GET /versions/{id}/release-properties` → `{ version_id, kind, kind_assumed, mode, required, missing, from_design }` (any member) checks the version against the rules, with the item's values now. `kind` is `part`, `assembly`, `drawing`, or null for a file that is never checked. `missing` lists the keys of `required` that have no value, in order. `from_design` lists the keys of `missing` that the design can also give. An agent with the default settings copies them from the design properties at a check-in. It is empty for a file type whose design properties such an agent does not copy, for example a drawing file or a STEP file. `404` for an unknown version and for one of another organization.
  The kind comes from the file type first. Drawing files are `scdwg`, `slddrw`, `idw` and `catdrawing`. Assembly files are `scasm`, `sldasm`, `iam` and `catproduct`. Part files are `scprt`, `sldprt`, `ipt` and `catpart`. For another design file, the uses that the client reported decide. A version that uses another design is an assembly. A `reference` use does not count. A version with a `drawing` use is a drawing, unless the client said that it has bodies of its own (`own_bodies` true). Any other design is a part. Other files, such as PDF, DXF and images, are never checked.
  `kind_assumed` is true when the kind is a part, the client did not report its uses, and an assembly would be checked in another way. A check-in never asks for a value.
  With `warn`, a production release works. Its answer lists the check in `required_properties`.
  With `strict`, a production release is refused with `409` and `reason` `properties_missing`. The message names the part, the kind and the missing keys. It also says where to set each value. The release is not made. The check runs after the BOM check, on the snapshot that the release stores, in the same transaction. A preliminary release is never refused.
  With release approval on, a production request is checked when it is made, on the values that it stores. Approving it checks those values again. A request of `POST /approvals` names no release, so only its approval is checked. A refused approval gives `409` with reason `properties_missing`, and the request stays pending. Its message ends with `Reject this request first, because it keeps the values that the approver saw.`
- `GET /settings/release-approval` → `{ require_approval_on_release }` (any member; default `false`).
  `PUT /settings/release-approval` `{ require_approval_on_release: bool }` (admin) — when `true`,
  `POST /items/{id}/release` opens an approval request and puts the item in review instead of
  releasing at once; the revision is made when the request is approved.
- `GET /settings/release-drawing-pdf` → `{ release_drawing_pdf }` (any member, default `false`).
  `PUT /settings/release-drawing-pdf` `{ release_drawing_pdf: bool }` (admin). When `true`, each
  release queues one `drawing.pdf` job (see "Release PDFs"). When `false`, releases queue no job.
- `GET /settings/mail` (admin) returns the mail settings: `mode`, `host`, `port`, `username`, `from`,
  `tls`, `login_url`, `password_set`, `jmap_session_url`, `jmap_token_set`, `configured`, and `gmail`.
  `password_state` and `jmap_token_state` are each `none`, `plain` (stored in plain text, from before the
  settings key), `sealed`, or `unreadable` (sealed, but not open with the current key). `secrets_key` is
  `not_set`, `ready` or `broken`. `secrets_plain` is `true` when a secret is still stored in plain text.
  `gmail` holds `key_file_set`, `client_email`, `client_id` and `problem` (why the key file cannot be
  used, or `null`). It never holds the key. The answer never holds the SMTP password or the JMAP token.
  `mode` is `smtp` (the default when nothing is stored), `gmail_api`, `gmail_signed_in` or `jmap`.
  The answer also holds `jmap_auth` (`token` or `oidc`), `oauth_issuer`, `oauth_client_id`,
  `oauth_scopes`, `oauth_client_secret_set`, `oauth_client_secret_state` and `oauth`. `oauth` holds
  `connected`, `kind`, `account_email`, `status` (`ok` or `reconnect`), `connected_at` and `callback_url`.
  It never holds the client secret.
- `PUT /settings/mail` (admin) saves the same fields. `mode` must be one of those four values. `jmap_auth` is `token` or `oidc`. `oauth_client_secret` is write-only and needs a ready settings key.
  `jmap_token` is write-only. A blank `jmap_token` or `password` keeps the stored value. A
  `jmap_session_url` that is set must start with `https://`, and `jmap` mode needs one. The answer is
  the `GET` shape.
  With no settings key set, a new `password` or `jmap_token` is stored in plain text. With a broken
  key, a new one is refused with `409` and `error.reason` `settings_key_broken`: the key file is
  missing, unreadable, too large or not 64 hex characters. With a ready key, a new one is sealed.
  A send that needs a sealed secret answers `409` in these cases:
  - `settings_key_not_set`: the secret is sealed, but no key file is set (`PDM_SETTINGS_KEY_FILE`).
  - `settings_key_broken`: the key file is broken.
  - `settings_secret_unreadable`: the sealed secret does not open with the current key. A new save
    replaces it.
  A sealed secret that cannot be opened makes the mail not configured. The answer never holds a
  secret, a sealed value or the key.
- `POST /settings/mail/test` (admin) sends a test message to the signed-in admin, with the saved mode.
- `POST /settings/mail/oauth/start` (admin) takes `{ browser_hash }` and returns `{ url }`, the provider's sign-in address. It needs `PDM_PUBLIC_URL`, a ready settings key and a mode that signs in. Over the flow limits: 429.
- `GET /auth/oauth/mail/callback?code&state` is the provider's redirect. It answers 303 to `<PDM_PUBLIC_URL>/#mailconnect=<hand-off>` or `#mailconnect_error=<reason>`. Its failures count only against their own address throttle.
- `POST /settings/mail/oauth/collect` (admin) takes `{ handoff, browser_secret }` and returns the mail settings. A bad hand-off or browser secret answers 400 with `error.reason` `mail_handoff_invalid`. A Google account that is not the From address answers 409 `mail_account_mismatch`.
- `DELETE /settings/mail/oauth` (admin) revokes the refresh token at the provider when it can, removes the connection and returns the mail settings. `revoked` is `true` or `false` (`null` when no connection was stored). A failed revoke does not stop the removal.
- `GET /settings/mail` and the answers of `PUT /settings/mail`, collect and disconnect hold `oauth`, with `connected`, `kind`, `account_email`, `status`, `connected_at` and `callback_url`. They never hold a token or a secret.
  The reasons above apply: `409` with `settings_key_not_set`, `settings_key_broken` or
  `settings_secret_unreadable`.
- Approvals: `GET /approvals?status=&mine=`, `POST /approvals` `{ item_id, assignee_ids?, note? }`
  (editor) and `POST /approvals/{id}/decide` `{ decision: "approve" | "reject", note? }`. Every
  assignee in `assignee_ids` (here and on `POST /items/{id}/release`) must be an active user of
  the caller's organization. Any other id gets `400`, with the same message for another
  organization's user, a deactivated user and an unknown id. Lists and decisions name only users
  of the caller's organization.
- Version retention (admin): `GET /settings/retention` → `{ mode, keep, usage }`, where `mode` is
  `all` (the default), `last_n` or `released_plus_last_n`, `keep` is the count a counting mode keeps
  per item (1 to 1000, default 10), and `usage` is `{ blobs, bytes, versions, unreferenced_blobs,
  unreferenced_bytes }` — what the vault holds and how much of it nothing references anymore.
  `PUT /settings/retention` `{ mode, keep? }` saves the policy (a bad mode or a `keep` out of range
  gives `400`) and answers the `GET` shape; it records `settings.retention`. `POST
  /settings/retention/prune` `{ dry_run? }` removes the versions the policy does not keep, then
  deletes the blobs nothing references anymore, and answers `{ dry_run, mode, keep, versions, blobs,
  bytes_freed, storage_errors }` — every version and blob removed (`versions` with `item_id`,
  `part_number`, `seq`, `committed_at`; `blobs` with `blob_id`, `sha256`, `storage_key`, `size_bytes`).
  A dry run answers the plan without deleting. Never removed, whatever the mode: a released version,
  the head of an item, a version a surviving version uses, one a manufacturing record pins (an NC
  program, a nest, a flat pattern, a CAM event, a sheet-metal spec, an NC input) or one an open
  checkout or a pending approval names. The run records `settings.retention_pruned`.

### Outside accounts (`crates/pdm-api/src/outside.rs`)
An outside account is a designer or customer from outside the company. Its `users.kind` is
`outside`, and its role is always `viewer`. It sees and downloads only in the projects it is a
member of. Staff accounts see every project.

- `PUT /users/{id}/sign-in` `{ sign_in: "sso" }` (admin). Moves a staff account to the company sign-in in one transaction: it clears the password, marks unused password links used, ends its web sessions (agent and API tokens stay) and clears its failed sign-ins. The answer gives `sessions_ended`. `password` is refused: only `pdm-cli set-sign-in` moves an account back. 409 when company sign-in is off, the account is an outside account, the move would leave no admin with a password, or the admin moves their own account.
- New passwords follow the password rules in `PDM_PASSWORD_MIN_LENGTH`, `PDM_PASSWORD_REFUSE_COMMON` and `PDM_PASSWORD_ENDS_SESSIONS` (see `docs/docker-server.md`). They apply to `POST /me/password`, `POST /users`, `POST /users/{id}/password`, `POST /auth/password-link` and `pdm-cli`. A refused password gets 422 `validation` with the reason. With `PDM_PASSWORD_ENDS_SESSIONS` on, the answers of `POST /me/password` and `POST /users/{id}/password`, and the audit detail, carry `web_sessions_ended`, the count of web sign-ins that ended. `POST /me/password` keeps the caller's session, and `POST /users/{id}/password` keeps the admin's session. A password link ends the account's web sign-ins, with or without the setting. Its answer carries `web_sessions_ended` only with the setting on.
- Password routes refuse a company sign-in account with 409 `sso_account`: `/me/password`, `POST /users/{id}/password`, `POST /users/{id}/password-link`, and the use of a password link. `POST /users` refuses a password for a staff account while company sign-in is on (409 `sso_account_no_password`). `POST /auth/login` answers a company sign-in account with the same 401 as a wrong password.
- `POST /users/{id}/sso-link/confirm` (admin). Confirms a pending company link. An admin cannot confirm their own link.
- `DELETE /users/{id}/sso-link` (admin). Removes the company link of the account. 404 when there is none.
- `PUT /users/{id}/kind` `{ kind: "staff" | "outside" }` (admin). An account that becomes outside
  gets the viewer role. An account that becomes staff loses its project memberships. The change is
  refused while the account holds check-outs, for the last active administrator, and for a host
  admin. An administrator cannot change the kind of their own account.
- `POST /users/invite` makes the user with no password and mails a one-time link to choose one
  (see the password link routes above). The answer has `emailed: true` and `link_expires_at`. If
  the mail fails, the user is still made, and the answer is 500 with a message that says so.
- `POST /users` and `POST /users/invite` accept `kind` (default `staff`). An outside account has
  the viewer role. `GET /users` and `GET /me` return `kind`.
- `GET /projects/{id}/members` lists the members of a project (admin). `PUT
  /projects/{id}/members/{user_id}` adds an outside account as a member (admin). `DELETE` on the
  same path removes it (admin). Staff accounts cannot be members.
- An outside account may call only the routes in `ALLOWED` in `outside.rs`: its own account
  (`GET /me`, `GET` and `PUT /me/settings`, `POST /me/password`, `POST /auth/logout`), `GET /projects`,
  `GET /projects/{id}/folders`, `GET /projects/{id}/items`, `GET /items/{id}`,
  `GET /items/{id}/versions`, `GET /versions/{id}`, `GET /versions/{id}/blob`, `GET /versions/{id}/derived-step`,
  `GET /versions/{id}/thumbnail` and `GET /items/{id}/thumbnail`. Every other route answers `403`.
- A project, item or version that the account may not see answers `404`, the same as an id that
  does not exist. Archived projects and items are not visible.
- The answers hold named fields only. They have no staff names or emails, check-out holders,
  commit messages, properties, comments or revisions. The item answer has no `path`.
- Each file download (the version file or its converted STEP) writes an `outside.download` audit
  event. If the event cannot be written, the file is not sent. Thumbnails are not audited.

### Leaver sync (SCIM) (`crates/pdm-api/src/scim.rs`)
- `GET /scim/status`: admin. When leaver sync is off, returns `{ enabled: false }`. When it is on,
  returns `{ enabled: true, unlinked, uncovered }`. `unlinked` lists the provider users with no PDM
  user (`user_name`, `email`, `active`). `uncovered` lists the active company sign-in users with no
  provider user (`id`, `email`, `display_name`).
- `/scim/v2`: the SCIM 2.0 endpoint for the identity provider. It needs no user sign-in. It checks
  its own bearer token from `PDM_SCIM_TOKEN_FILE`. It answers 404 when leaver sync is off, and
  401 for a missing or wrong token. Routes:
  - `GET /scim/v2/ServiceProviderConfig`.
  - `GET` and `POST /scim/v2/Users`. `GET` accepts `filter` as `userName eq "<value>"` only.
  - `GET`, `PUT`, `PATCH` (answers 501) and `DELETE /scim/v2/Users/{id}`. `PUT` with `active: false`
    turns the linked user off. `DELETE` does the same and removes the provider user.
  - `GET` and `POST /scim/v2/Groups`. `GET` accepts `filter` as `displayName eq "<value>"` only.
  - `GET`, `PUT`, `PATCH` and `DELETE /scim/v2/Groups/{id}`. Groups never change a role.
  - List requests take `startIndex` and `count` (at most 200). Bodies are read up to 2 MiB.
  - Errors use the SCIM error schema. The response for a user has no PDM user id and no role.
  - The write routes are listed in the role policy as public, because they check the SCIM token
    themselves. See `docs/company-sign-in.md`, "Leaver sync (SCIM)".

### Branding (`crates/pdm-api/src/branding.rs`)
An organization's display name, logo and color overrides, which replace the "Foundry PDM" mark
and the theme colors. Reads are open to any signed-in caller; writes are admin-only (403
otherwise) and are audited (`org.branding_updated`, `org.branding_logo_set`,
`org.branding_logo_cleared`, `org.branding_reset`, object type `organization`).
- `GET /settings/branding` → **BrandingView**: `{ display_name, show_name_with_logo,
  favicon_from_logo, logo, colors, themes, tokens, signin_org }`. `logo` is `null` or
  `{ url, public_url, mime, width, height, bytes, updated_at }`; the URLs carry `?v=` = the first
  12 hex digits of the logo's SHA-256, and `public_url` is set only when `signin_org` is true.
  `colors` is `{ theme: { token: "#rrggbb" } }`. `themes` (`dark`, `light`, `slate`, `contrast`)
  and `tokens` are the allow-lists the server enforces, so an editor can be built from them.
  `signin_org` says whether the sign-in page shows this organization (see below).
- `PUT /settings/branding` (admin) — partial update `{ display_name?, show_name_with_logo?,
  favicon_from_logo?, colors? }` → BrandingView. An absent field keeps its value;
  `display_name: null` (or blank) clears the name (at most 60 characters, no control or
  invisible formatting characters such as direction marks or zero-width spaces). `colors` merges
  per theme: a token set to `null` drops that override, a theme set
  to `null` drops the theme, `colors: null` drops all overrides. Colors must be `#rrggbb` (stored
  in lower case). An unknown field, theme or token, or a bad value, returns **400** naming the key;
  nothing is saved. Bodies over 64 KiB get **413**.
- `DELETE /settings/branding` (admin) — back to the defaults, logo included → BrandingView.
- `PUT /settings/branding/logo` (admin) — the raw image as the body, `Content-Type: image/png` or
  `image/webp`, at most 256 KiB (**413** above that), 16–2048 px on each side → BrandingView. The
  type is checked from the file's header and must match `Content-Type`; SVG, GIF, JPEG and
  anything else return **400** (convert SVG to PNG before uploading). Replaces any earlier logo.
- `DELETE /settings/branding/logo` (admin) → BrandingView.
- `GET /settings/branding/logo` — the image, with `X-Content-Type-Options: nosniff`,
  `Content-Security-Policy: default-src 'none'; sandbox`, `Cross-Origin-Resource-Policy:
  same-origin`, an `ETag` (`If-None-Match` → 304), and `Cache-Control: private, max-age=31536000,
  immutable` when `?v=` matches the current logo (`private, no-cache` otherwise). 404 when none.

**Public, no token** — what the sign-in page shows. The *sign-in organization* is the one named
by `PDM_SIGNIN_ORG` (see `docs/docker-server.md`), or else the only organization when the server
hosts exactly one; otherwise there is none and these routes answer with the defaults, so one
organization's name and logo are never shown to another's users.
- `GET /public/branding` → `{ display_name, show_name_with_logo, logo_url, favicon_url }` (every
  field `null` without a sign-in organization). Never contains the organization's id or
  registered name. `Cache-Control: no-cache` with an `ETag`.
- `GET /public/branding.css` — `text/css`: the sign-in organization's color overrides, one rule
  per theme, e.g. `html[data-theme="dark"]{--acc:#3b82f6;--on-acc:#0b1220}`; empty without
  overrides. Built by the server from the allow-lists only. `no-cache` with an `ETag`.
- `GET /public/branding/logo` — the sign-in organization's logo, with the same safety headers;
  `Cache-Control: public, max-age=31536000, immutable` when `?v=` matches the current logo,
  `no-cache` otherwise. 404 when there is none.

The 413 answers and malformed-JSON errors on these routes come from the HTTP layer as plain
text, not the `{ "error": … }` shape.

### Reading font (`crates/pdm-api/src/reading_font.rs`)
The organization's default font for the web portal, used for members who have not picked a font
of their own in Settings (a member's own choice wins). Reads are open to any signed-in caller;
writes are admin-only (403 otherwise) and are audited (`org.reading_font_updated`, object type
`organization`).
- `GET /settings/reading-font` → `{ ui, mono }`: `ui` is the face for reading text, `mono` the
  face for identifiers and codes. Each is `system` (the device's own font; the default) or
  `atkinson` (Atkinson Hyperlegible Next / Mono, bundled with the portal under `static/fonts/`).
- `PUT /settings/reading-font` (admin) `{ ui, mono }` → the stored value. Both fields are
  required; any other face or field returns **400** and nothing is saved. The role is checked before
  the body is read (a non-admin always gets 403); bodies over 4 KiB get **413**.

### Units (`crates/pdm-api/src/units.rs`)
The organization's default units for the web portal, and each member's own overrides. Lengths are
always stored in millimetres; these settings choose the unit the portal displays and the unit
exported flat-pattern DXF is written in. Reads are open to any signed-in caller; organization
writes are admin-only (403 otherwise) and are audited (`org.units_updated`, object type
`organization`). Every answer is `{ org, user, effective }`: the organization defaults, the
caller's overrides, and the units the caller gets (their overrides where set, the organization
default otherwise). A caller without a user identity has no overrides of its own.
- `GET /settings/units` → the three views above. `org` is `{ display, export, nest, precision }`:
  `display` and `export` are `mm` (the default) or `in`; `nest` is the unit a fresh nest panel
  starts in (`in` by default — the panel's own selector and the org's nest defaults still override
  it per job); `precision` is `{ mm, in }`, the decimal places shown per unit (defaults 2 and 3).
- `PUT /settings/units` (admin) — a partial update: only the fields the body carries change (`display`,
  `export`, `nest`, `precision`); an unknown field or a bad value returns **400** and nothing is saved.
  The role is checked before the body is read; bodies over 4 KiB get **413**.
- `GET /me/units` → the same three views for the caller.
- `PUT /me/units` `{ display, export }` — the caller's own overrides, each `mm`, `in` or `null`
  (a missing or null field clears that override, so the caller follows the organization again).
  An unknown field or a bad value returns **400**.

The export unit applies where flat patterns leave the server: `GET /items/{id}/flat-pattern`,
the multi-item `GET /sheet-metal/flat-patterns` ZIP and the `dxf` format of `POST /packages`
rescale the stored geometry into the unit and write the matching `$INSUNITS` header (`1` for
inches); a file that cannot be rescaled is served as stored. The export ZIP's manifest and the
package manifest name the rescaled file and the stored file it came from.

### Background jobs
Background work (CAD conversion, SolidCraft import, previews, 3D model exports, design analysis, flat
patterns, laser nests, Onshape import) runs as a row in the `jobs` table, driven by the worker. The worker
kills a job's process when the job is ended.
- `GET /jobs?limit=&active=` → `{ jobs: [Job] }`. `limit` defaults to 20, at most 100. `active=1`
  (or `true`/`yes`/`on`) returns only the queued and running jobs, in queue order.
  **Job** includes `id`, `kind`, `status`, `payload`, `attempts`, `max_attempts`, `last_error`,
  `created_at`, `progress` (0–100 or `null`), `progress_note` and `cancel_requested`.
- `GET /jobs/{id}` → `{ job: Job }`. `404` for an unknown job or one of another organization.
- `POST /jobs/{id}/cancel` (editor) → `{ job: Job }`. Ends a queued or running task. A queued task
  settles to `cancelled` at once; a running task keeps its `running` status and gets
  `cancel_requested: true` — the worker's watchdog kills the task's process within a second and
  settles it to `cancelled`. An ended laser nest settles its nest row to `cancelled` too (a nest
  that had not started is settled by this call instead). `404` for an unknown job of another
  organization; **409** when the task is already finished (`done`, `failed`, `dead` or `cancelled`).
  Audited as `job.cancel_requested` (object type `job`); the worker records `job.cancelled` when the
  running task settles. Job statuses: `queued`, `running`, `done`, `failed`, `dead` and `cancelled`
  (a task the organization ended; the portal shows it as **Ended**).
- `POST /projects/{id}/onshape-folder/sync/end` (editor) → `{ status: "ending" }`. Ends a running
  Onshape folder sync (`POST /projects/{id}/onshape-folder/sync`); the sync stops between documents
  and what is imported so far stands. The link's status settles to `cancelled`. **404** when no
  folder is linked; **409** when no sync is running.

#### Agent jobs
An agent job is a job that a signed-in desktop agent runs. The server worker never takes it. Its row
has `runner: "agent"`. A call that queues, claims or reports on a job needs the editor role. Agent jobs
are listed as `agent_jobs` in `GET /capabilities`.
- `POST /jobs` (editor) with `{ kind, pool, payload?, max_attempts? }` → `201 { job }`. Queues a job for
  the agents of `pool`. `kind` is 1 to 64 characters. It starts with a lowercase letter or digit, uses only
  `a-z`, `0-9`, `.`, `-` and `_`, and has at least one `.` (for example `cam.build`). `payload` is a JSON
  object of at most 65536 bytes, `{}` by default. `max_attempts` is 1 to 10, 3 by default.
- `POST /jobs/claim` (editor) with `{ pool, kinds, lease_seconds? }` → `200 { job }` or `{ job: null }`.
  Claims the oldest queued job of `pool` whose kind is in `kinds`. `kinds` lists 1 to 20 kinds.
  `lease_seconds` is 10 to 3600, 300 by default. The claimed job is `running`, its `claimed_by` is the
  caller and its progress is 0. Before it claims, the call settles the expired leases of the organization.
- `POST /jobs/{id}/progress` (editor) with `{ progress?, note?, lease_seconds? }` → `200 { job,
  cancel_requested }`. Sets the progress (0 to 100) and the note (at most 200 characters), and renews the
  lease. `cancel_requested` is `true` once the job was asked to end. The agent stops its work then and
  calls the finish route.
- `POST /jobs/{id}/finish` (editor) with `{ ok, result?, error? }` → `200 { job }`. `ok: true` settles the
  job to `done` at 100 percent, and `result` is stored on the job. `ok: false` settles it to `failed`,
  and `error` is stored as `last_error` (at most 2000 characters). A job that was asked to end settles to
  `cancelled` whatever `ok` says.
- The progress and finish routes answer **404** for a job of another organization or an unknown job. They
  answer **409** when the job is not running under the caller, for example when its lease ran out or
  another agent holds it. The message gives the job's status.
- **Lease rule.** A claim or a progress report sets `lease_until`. When it passes, the job goes back to
  `queued` and its attempts count goes up by one. Once the attempts reach `max_attempts`, the job fails
  instead, with `last_error` set to a message that says the lease ran out. The worker and the claim route
  settle expired leases.
- **Cancel.** `POST /jobs/{id}/cancel` works for agent jobs as for server jobs. A queued job settles to
  `cancelled` at once. A running job gets `cancel_requested`, and its agent learns of it from the next
  progress answer.
- The job fields `runner`, `pool`, `lease_until`, `requested_by`, `claimed_by` and `result` are added to
  **Job**. `runner` is `server` or `agent`, `pool` is the agent pool (empty for server jobs), and `result`
  is a JSON object or `null`.
- The audit trail records `job.queued`, `job.started`, `job.finished`, `job.failed` and `job.cancelled`
  for agent jobs (object type `job`, so the activity feeds leave them out). A lease that ran out records
  `job.queued` with `reason: "lease_expired"`, or `job.failed` or `job.cancelled`.

## Gaps (roadmap)
- **Pagination** on list endpoints (currently unbounded).
- **Comments** (`GET/POST /items/{id}/comments`) — schema exists (0004), API not exposed.
- **BOM**, **change orders**, **lifecycle**, **approvals**, **org/team management**, **presence**,
  **WebSocket** events — not yet exposed.
- **API compatibility negotiation** (a `capabilities`/version handshake) — see `docs/development-roadmap.md`.

## Frontend
The web portal (`crates/pdm-api/src/portal.rs`) is a single self-contained HTML/JS page served at `/`
(no build step), authenticated with the same bearer token, calling the endpoints above. A `static/`
dir (or `PDM_PORTAL_DIR`) overrides it when present. The web workspace build-out is a separate effort
(`ToDoWebUI.txt`).
