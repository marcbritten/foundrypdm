# Changelog

Foundry PDM server. Dates are UTC.

## Unreleased

### Added
- **Router parts from Onshape, end to end.** Existing Onshape items can be made (or unmade) router
  parts from the Sheet metal tab, which queues the head version's conversion or flat pattern and
  shows generating, failed (with the reason), or ready. Folder sync can treat synced parts (not
  assemblies) as router parts. A Part Studio with several parts imports each part as its own item
  through the per-part STEP route instead of one bundle item. Router flat-pattern generation now
  accepts parts modelled on edge or upside down: it takes the face the pockets open from, and
  records the recognized thickness (and an Onshape material, when named) on the sheet-metal spec
  only when empty. Router nests without any thickness are refused at creation.
- **Build router programs from lists.** CAM runners report their pool and sheet-template tools;
  the dialog offers pools and tools from those reports, remembers the last choices, warns when no
  runner is online for the pool, refuses an outside tool wider than the one the nest placed its
  mounting holes for, asks for the CamCraft material when the nest's material has no match, and
  offers an inside-cut hold (shop default, vacuum, tabs, onion skin). Inside cut-outs no longer go
  by vacuum when nothing is said: without a `sheet.hold` default in the agent's settings, pick one
  in the dialog. Update the agents of the CAM PCs together with the server: an older agent refuses
  a job that names a material or a hold. Mounting-hole values can be set, cleared and unit-
  converted in the Nesting defaults form; a router nest with no mounting holes now says why.
- **Router runbook.** `docs/router-onshape-runbook.md` writes down the end-to-end
  Onshape → nest → CamCraft run: prerequisites, setup (CLI enablement, Onshape
  keys, mounting-hole values, thickness hand-entry, runner reporting), the
  eight run steps with their checks, and what to record. The fake-Onshape /
  real-SolidCraft / real-sparrow e2e run is recorded as verified.
- **A `CONTRIBUTING.md` states that issues and pull requests are welcome**, with how to report a problem and what a pull request must include (issue #276).

### Fixed
- **The nest keeps the shape of each arc.** The sheet DXF had a wrong centre and radius for each arc
  that is not a full circle, such as a round corner or the round end of a slot. Programs made from
  such a sheet cut a wrong shape. Lines and full circles were right. An arc that runs clockwise in
  an outline (an inner fillet, or a polyline arc with a negative bulge) and a polyline arc of more
  than 180 degrees were also read wrong. The nest then placed the part, and checked its spacing,
  with a wrong outline, so parts could be too close. The fault is in each version since the first
  nest. Run each nest again that has a part with such arcs, and build its programs again.
- **The nest reads blocks, mirrored geometry and older polylines of a part DXF right.** Before, these
  forms gave a wrong shape with no message:
  - The turn and the base point of a block (`INSERT`) were ignored, and an arc in a block was turned
    by 90 degrees. A mirrored block was wrong too.
  - An entity on layer 0 of a block did not take the layer of the `INSERT`, so a pocket could lose
    its depth.
  - Mirrored geometry with the extrusion 0,0,-1 was read without the mirror, so a hole could be on
    the wrong side.
  - The older `POLYLINE` (DXF R12) lost its arcs and was always closed.

  A form that the nest cannot read right is now refused with a message: an arc or a circle in a
  block with two different scales, a block with rows or columns, a tilted extrusion, and a mesh. An open `POLYLINE`
  is no longer closed. Run each nest again that has a part file with such forms.
- **The agent's hold-down check measures with the right outline.** When an arc of a sheet outline ran
  against the direction of the others, two wrong lines crossed the part. A part could then lose its
  screw positions and get tabs or vacuum.
- **Portal dialogs fit a phone screen.** A dialog window was at least 400 px wide, so on a screen
  under about 425 px both of its sides were cut, and a long title could push the close button out of
  view. Now the window keeps 12 px on each side of a narrow screen. A wide table scrolls in the
  dialog, a long title or file name breaks, and the buttons wrap. From 424 px up, the windows keep
  their width. The version picker of the quick preview is no wider than the dialog.
- **Clearing mounting-hole values now works.** `PUT /settings/nest-defaults`
  with `mountHoles: null` was read as an omission (JSON `null` deserializes to
  `None` for the double-`Option`), so the Nesting defaults form's clear and
  any API clear silently kept the saved table. The handler now keys the clear
  off the raw request body; a regression e2e test covers set, clear, omission
  and incomplete tables.
- **SPLINE and ELLIPSE flat patterns nest.** The nest's DXF reader samples splines (by their
  control points, closed and rational ones too) and ellipses (whole and partial) into polylines on their
  layers, within 0.01 mm of the true curve. A spline with fit points only is still refused: the file does
  not say which curve goes through them.
- **The hold-down screw check no longer counts a ring cut as screwed down.** Inside cuts inside
  another inside cut of the same part, and positions at one centre, no longer count as screw
  positions; holes drawn as two arcs are still recognized.
- **The server warns about a flat pattern that SolidCraft made from a design that it rebuilt with
  another shape.** From SolidCraft 0.77.0, `solidcraft-cli` can rebuild a saved design with another
  shape than the bodies saved in it. It then writes the flat pattern of the rebuilt shape and exits 0.
  The job `sheet.flat-pattern` stored that DXF with no message, and a nest took it. Now the export run
  also writes SolidCraft's JSON report. The flat pattern's output row keeps SolidCraft's texts in
  `inputs.rebuilt_differently`, and the texts about a changed body in `inputs.rebuilt_bodies`. The DXF
  is still made, and nothing is refused.
  - The Outputs tab shows the texts of the current flat pattern above the table, and the row of each
    such flat pattern has the mark "rebuilt by SolidCraft".
  - Before a nest with such a part is queued, the nest panel names the part and asks.
  - The nest list, the nest detail and the release dialog of a router NC program from that nest name
    each such part with SolidCraft's texts.
  - The release dialog of the item names SolidCraft's texts of the newest generated flat pattern of the
    version that it releases. It also says that a release PDF of a drawing shows the shape that was
    saved. The release is not refused.
  - In a production package (`POST /packages`), the `dxf` entry of such a generated flat pattern in
    `manifest.json` has the texts in `rebuilt_differently` and `rebuilt_bodies`. A hand-attached DXF
    has neither key.
  - The API gives the texts: `rebuilt_differently` and `rebuilt_bodies` on each output and nest part,
    and `rebuilt_parts` on the nest answers (validate, create, rerun, detail and list).
  - A nest finds the texts by the part's item, version and DXF hash together. So after the user saves
    the design in the new SolidCraft, checks it in and makes the flat pattern again, the part has no
    warning, also when the new DXF has the same bytes.
  - A text about a sketch only gives no warning on a nest.
  - The agent and the server read SolidCraft's texts with the same rules, now in the crate
    `pdm-solidcraft-rebuilt`.
- **The agent never saves a design that SolidCraft rebuilt with another shape.** From SolidCraft
  0.77.0, `solidcraft-cli` can rebuild a saved design with another shape than the bodies saved in it.
  It then exits 0, and only its report names the change. The agent writes its design id and the
  design properties with a save, and that save kept the rebuilt bodies. So a check-out or an add could
  change the part, with no message. Now a check run without a save comes first. If SolidCraft names
  a change, the agent leaves the design as it was, does not write the value, and says what to do. A
  check-out and a check-in go on with that note. An add with `design_stamp_key` set and
  `checkin --other-design` stop, because they must write the design id. The split, the flat STEP
  copy and the size check of `cam-push` and `cam-refresh` name each changed body. With a changed body,
  the size check sends CamCraft no box, because CamCraft imports the bodies as they were saved.
  Before, CamCraft refused such a job with a message about a component. The SolidCraft connector's
  new setting `rebuilt_bodies` (`warn` by default, or `refuse`) says whether these steps go on or
  stop.
- **A nest refuses a layout with one part inside another.** The check of a solved sheet measured the
  distance between the outlines of two parts. A small part in the middle of a large one is far from
  its outline, so the check accepted such a layout from the solver. The check now refuses it, as it
  refuses parts that are too close. Nest in cut-outs still puts parts in cut-outs.
- **A nest no longer takes an extra sheet because of one bad layout from the solver.** The solver
  sometimes returns a layout in which parts are too close or overlap, and the server refuses it. The
  server then solved the same parts once more and moved a part to the next sheet. It now solves them
  up to two more times, with another seed and with the solver's early stop. `PDM_NEST_EXTRA_TRIES`
  sets the number of extra tries (0 to 10). The log names each refused layout and its reason, and the
  nest's `manifest.json` gives `solver_tries` for each sheet.
- **The first-run setup page closes when the setup is done.** After **Finish setup**, the portal opened below the setup form, so the form stayed on the screen with its button off until a reload. The page now hides the form when it opens the portal.
- **A hard delete keeps the release PDFs of other items.** `DELETE /items/{id}` and `DELETE /projects/{id}`
  answer 409 with reason `release_pdf_in_use` when another item's release has a PDF made from a drawing
  that the delete would remove. Before, the delete removed that PDF with the drawing. The message names
  the item or project and the releases, and says to archive it instead.
- **A project delete says which items of other projects use its items.** `DELETE /projects/{id}` answers
  409 with reason `project_version_in_use` when an item outside the project uses a version of an item in
  it, or has a release that pins one. Before, it answered 500 with the database error. The message names
  the outside items and the parts they use, and says to archive the project or delete those items first.
- **Agent: a file stays read-only when the agent cannot replace it.** The agent keeps a local copy
  read-only while it is not checked out, and it clears that mark to replace the file. When the write
  failed, the mark stayed cleared, so the old file could be edited without a check-out. This applied to
  designs, and to the programs and setup sheets on the shop floor. The agent now sets the mark again.
- **Agent: the message of a failed file step names the file.** When the agent could not read or write a
  local file, the message was only the text of the system, for example `Permission denied (os error 13)`.
  It now names the file and says what the agent tried to do. For a file that is open in another program,
  a full disk, a read-only disk and a name that is too long, it also says what to do.
  When a new check-out could not make the file writable, the lock stayed on the server. The agent now
  gives it back. A file that is already checked out keeps its lock when a second check-out fails. After an
  add or a check-in that cannot set the read-only mark, the agent now saves its record first, and the
  message says that the version is in the PDM.
- **The Dutchman repository can be changed again in images built from `docker/Dockerfile.dev`.**
  The dev image baked `PDM_DUTCHMAN_REPO=ocpistol-bec/dutchman` (an old fork stuck at v0.4.0)
  into its environment, and a set `PDM_DUTCHMAN_REPO` locks Settings › System › Dutchman
  repository, so the field was greyed out. `PDM_DUTCHMAN_REPO` is now a build argument only
  (empty = upstream `dutchman-cad/dutchman`, which publishes ARM64 Linux builds), and the
  System setting decides at runtime. To lock a deployment to a fork, set the variable in the
  compose environment.
- **`PUT /blobs` no longer holds the whole upload in memory.** The route read the upload into
  memory and the store copied it once more, so a 2.1 GB upload took the server to about 4 GiB.
  The server now writes the upload to the store as it arrives, in parts of 8 MiB, and the same
  upload takes about 40 MiB. The answers do not change. An upload that stops part way stores
  nothing, and so does one whose vault folder is blocked while it arrives. The vault check reports a temporary file that a stopped server left in the store.
- **A blob download no longer holds the whole file in memory.** The download routes read the
  whole file into memory before they sent it, so a 2.1 GB download took the server to about
  2 GiB, also for a `HEAD` request and for a client that stopped after the first bytes. The
  server now sends the file as the store reads it, and the same download takes about 21 MiB.
  The headers and the bytes do not change, and a file that is missing in the store still gets
  `502`. If the store fails after the first bytes, the server ends the connection before the
  last byte.
- **The server log no longer shows the database password.** At each start the server logged the
  address of the database with its password. It hid only the default password `pdm`. The log now
  gives the host, the port and the name of the database. The server refuses an address that is not a
  URL, or that has special characters in the password that are not encoded, because the password then
  gets into other parts of the address. A log of an earlier version can hold the password, so set a
  new one if someone else has such a log.

### Added
- **Filler parts in a nest.** Tick **Filler part** on a part line, and its copies only go in the
  cut-outs and gaps that the other parts leave, up to the number you set. They never add a sheet,
  and copies that do not fit are left out. **Extra filler copies** (`filler_qty`) now works too: it
  was saved with the run but did nothing, so a re-run of an old nest that has it can place more
  copies. See `docs/laser-nesting.md`. Migration `0079_nest_filler_parts.sql` adds the column.
- **Packages for Linux, macOS and Windows** (issue #80). `packaging/` builds a `.deb`, an `.rpm`, a
  macOS app and a Windows installer. `docs/installation.md` says where each one keeps its settings
  and data, and which of them are tested: the macOS app and the Windows installer are not yet tested
  on their own systems. The server reads its listen address from `PDM_LISTEN` when `--listen` is not
  given, and finds the portal files of a package without `PDM_PORTAL_DIR`.
- **ERP write-back: an ERP can store its own fields on items and releases** (issue #156 part 3). A
  service token can now write three things: item properties whose key starts with `erp.`, an external
  ID per item and outside system, and the sync status of a release (`pending`, `synced` with the ERP
  reference, or `failed` with the reason). It still cannot write any other property, check out, check
  in or release. An editor can write the same fields. New routes:
  `/items/{id}/external-ids[/{system}]` and `/releases/{id}/sync[/{system}]`. The release feed has a
  new `external_ids` field, and the Revisions tab gets an **ERP sync** column. The new scope is
  `erp.write`. A service token made before this version does not have it, so issue a new token for
  write-back. Migration 0076.
- **Releases check required properties.** An organization names the property keys that a production
  release of each design kind (part, assembly, drawing) needs. `warn` releases and lists the missing
  keys in the answer. `strict` refuses the release with `409` and reason `properties_missing`, and a
  request for approval gets the same check. The rule is set with `GET` and `PUT /settings/release-properties`,
  and `GET /versions/{id}/release-properties` checks one version. The capability is
  `release_required_properties`. The default is off. The refusal and the release dialog say where to
  set each value. They name the design properties only for a file type and a key that the agent copies
  by default.
- **Releases: a BOM at each release** (issue #220). Each release records the lines of its version:
  the parts, their counts, and the release, part number and description that each part has at that
  moment. The Revisions tab gets a **BOM** column. The release dialog lists the parts that are
  obsolete, have no production release or are not in the PDM. New routes: `GET /releases/{id}/bom`
  and `GET /versions/{id}/bom`. The answer of `POST /items/{id}/release` has a `bom` summary. A
  version records whether its client reported its references. Migration 0072 adds
  `file_versions.references_reported`, and migration 0073 adds `release_bom_lines`.
  The release feed and the release messages carry a `bom` summary and the link to its lines.
  A new **Release checks** setting (Settings) refuses a production release with a part that has no
  production release or is not in the PDM. This includes an obsolete part with no production
  release. The default is to warn. New routes:
  `GET/PUT /settings/release-bom` (admin to change).
  The BOM box opens the lower levels, shows a flat list with the total counts, and downloads a
  CSV. The page `#/bom` shows the BOM of the main assembly of a project.
  The project settings link to it.
  **Compare BOMs** on the Revisions tab shows what changed between two releases of an item. New
  route: `GET /items/{id}/revisions/compare`.
  The Where used tab lists the released parents of an item, with the newer release of the item.
  `pdm-cli make-release-boms` makes the BOMs of the releases from before this change.
- **BOM types of SolidCraft in the release BOM (capability `bom_types`).** A use in a design's bill of materials
  has one of five types: `normal`, `phantom`, `reference`, `purchased` or `inseparable`. A check-in gives the
  types with `bom_types`, and `own_bodies` says whether the design has bodies of its own. The release BOM
  lists the counted rows, and `not_counted` lists the references and the phantoms with no row. The flat list,
  the CSV (a `bom_type` column) and the compare follow the types. Old check-ins and clients that send no types
  give the same answers as before. A new setting `release_bom_skip_purchased` (default off) lets a purchased
  part go without a production release. Migration `0077_bom_types.sql` adds the columns.
- **Release PDFs: a `release.drawings` message when the PDFs of a release are made.** The job that
  makes the PDFs queues the message at its end, with `ready`, `none` or `failed`. Migration 0075 adds
  the index of the waiting rows.
- **Release PDFs can be read.** `GET /releases/{id}/drawings` gives the state and the PDFs of a release. `GET /releases/{id}/drawings/{output_id}` downloads one. Service tokens with `releases.read` and `files.read` can read both. The release feed shows the `drawings` state.
- **Release PDFs at release, behind the setting `release_drawing_pdf`** (default off). With it on,
  each release queues the `drawing.pdf` job in the release transaction.
- **Release PDFs: one PDF for each drawing of a release** (issue #86). The `drawing.pdf` job
  makes a PDF of each drawing of a release with the SolidCraft CLI `drawing.export`. The release
  label, the release date, the approver and the drawing's author go in the title block of a copy
  in memory, and no stored file changes. The job starts from the new admin route
  `POST /releases/{revision_id}/drawings`, which also makes the PDFs of older releases. The
  capability `release_drawing_pdf` lists the feature. Migration 0074 adds `item_outputs.revision_id`
  and `item_outputs.drawing`. `PDM_DRAWING_PDF_TIMEOUT_SECS` sets the time limit of each CLI run
  (300 s by default).
- **Check-outs: ask the holder for a handoff, and send the events to chat or webhooks** (issue
  #189). A **Request handoff** button on an item another user holds asks that user to hand it
  over: the request shows on the item page for the holder (with an Answer box), the holder is
  mailed when mail is configured, and a live toast tells them wherever they are in the app. The
  holder can check in, release the lock, or answer; the requester can cancel their own request.
  An admin who releases another user's lease now names a reason, and the audit log keeps it.
  New routes: `POST /items/{id}/handoff`, `GET /items/{id}/handoffs`,
  `POST /items/{id}/handoffs/{request_id}/reply`, `DELETE /items/{id}/handoffs/{request_id}`.
  The outgoing webhook endpoints gain three message kinds — `item.checked_in`,
  `checkout.handoff_requested` and `approval.requested` — and a chat preset: a Slack, Discord
  or Teams endpoint gets the chat service's own incoming-webhook message instead of the signed
  JSON, with the signature over those bytes. The endpoint routes take the new `preset` field.
  Migration 0071 adds `handoff_requests`, the endpoint `preset` column and the event outbox
  index.
- **Releases: each organization chooses its revision scheme** (issue #190). A new **Revision scheme**
  setting in Admin → Settings lets an organization pick how production release labels are written:
  letters (A, B, … Z, AA, the default), numbers (1, 2, 3…), zero-padded numbers (01, 02…) or
  ASME-style letters skipping I/O/Q/S/X/Z, plus a preliminary prefix (default "P"). The next-label
  suggestion (`GET /items/{id}/revisions/next`) and the release dialog follow the setting; existing
  labels are kept. Preliminary label numbers count all preliminary releases of the item, so a prefix
  change continues the count (P1, P2 then prefix R gives R3). New routes:
  `GET/PUT /settings/revision-scheme` (admin to change). Audited as `org.revision_scheme_updated`.
- **Settings: default units for display, export and DXF (mm / inches)** (issue #203). A new
  **Units** section in Settings: the organization's default display unit (what the 3D preview's
  overlay labels, the Dimensions panel, Measure, sheet-metal thicknesses and item tooltips read
  in), the export / DXF unit, the nesting default unit, and the decimal places shown per unit.
  A member can override the display and export units for themselves; clearing an override follows
  the organization again. Lengths stay stored in millimetres — only display and export convert.
  Flat-pattern DXF downloads, the multi-item DXF export and production packages rescale the
  geometry into the export unit and write the matching `$INSUNITS` header (`1` for inches); a
  file that cannot be rescaled is served as stored, and the manifests name the rescaled file and
  the stored one it came from. A fresh nest panel starts in the nesting default unit. New routes:
  `GET/PUT /settings/units` (PUT is admin; audited `org.units_updated`), `GET/PUT /me/units` (a
  member's own overrides). Migration 0069 adds `user_unit_prefs`.
- **System › PDM server: host admins can change the release repository.** The server's own
  update check can point at another repository on the configured Gitea server: a host admin
  enters an `owner/repo` or a repository URL under **System › PDM server → Change repository**
  (blank restores the deployment default). The choice is saved server-wide, survives restarts,
  and a change re-checks releases right away; the 24 h check marker records which repository it
  came from, so a new repository never reuses the old one's answer. New route:
  `PUT /settings/pdm-release-repo` (host admin). `GET /system-info` reports `releases_url`,
  `repo_override` and `default_repo` to host admins only.
- **Package for production: STEP, PDF and DXF for a list of items or an assembly** (issue #187).
  `POST /packages` builds one ZIP — the chosen formats (`native`, `step`, `pdf`, `dxf`) of the
  selected items or of an assembly and its children (the versions' recorded references, followed
  level by level), at the latest or the released versions — with a `manifest.json` naming every
  file's part number, revision, version and SHA-256. A released-only package refuses items
  without a production release (`409`, `unreleased_items`). Missing outputs are generated by
  the worker when the server may run them (the manifest lists the queued jobs, and a generation
  already running for a version is reported, not queued twice); the rest are reported missing
  with the reason — a PDF drawing has no generator yet, and a file that changed outside the PDM
  is never packaged as verified. The portal offers Package from the Items selection bulk bar and
  from an item's detail header; the build is audited as `package.created`. Builds on the
  generated outputs of issue #86.
- **History tools: restore a project as of a date, compare two versions, and retention** (issue #185).
  - `POST /projects/{id}/restore-as-of` (editor) puts a project — or one folder of it, with its
    sub-folders — back to the versions it held at a chosen time, as new check-ins: every item whose
    head does not hold the content of the version current at the date gets that version checked in
    again, with its references, preview and derived files. Items already at the date, items made
    after it and items with a live checkout are skipped and reported; `dry_run` works out the plan
    first. Each restored item records `item.restored`, the run `project.restored`. The portal's
    project settings gain a **Restore from history** section that previews the plan and confirms it
    before anything is written.
  - `GET /items/{id}/versions/compare?a=&b=` answers two versions of one item side by side: their
    type, size, hash, author and note, the versions and files each uses, and the item's properties
    at each version's check-in time (rebuilt from the audit log). The item's Versions tab compares
    the two ticked versions with all of it, previews side by side.
  - Version retention (admin): `GET`/`PUT /settings/retention` saves the policy — keep every
    version, the last N of every item, or the released versions plus the last N — and shows the
    storage the vault holds (`usage`, including what nothing references anymore). `POST
    /settings/retention/prune` (admin, `dry_run` first) removes the versions the policy does not
    keep and deletes the blobs nothing references anymore, naming every version and blob it removes.
    Pruning never removes a released version, the head of an item, a version a surviving version
    uses, one a manufacturing record pins, one an open checkout names or one a pending approval
    names. The Settings page gains a **History & retention** card with the usage, the policy and
    the preview-and-run pruning.
- **Search filters by property, date and where-used.** `GET /search` (and the portal's Search
  page) now filter by a property's value — `property_key` with `property_value`, read as a JSON
  literal when it parses (`6061`, `true`), otherwise as text, so `material=6061` matches a
  number property as well as one stored as text; a key alone means "has property" —, by created
  or modified date ranges (`created_from`/`created_to`, `modified_from`/`modified_to`, ISO 8601
  date or date-time, inclusive; an item with no version is outside every modified range), by
  the head version's author (`modified_by`), and by where-used: `used_in` keeps the parts an
  item references, `uses` keeps the assemblies that reference it. `q` may now be empty, so the
  filters alone narrow the list. A non-date bound is `422`; a `used_in`/`uses` name that is not
  the caller's item is `404`. The Search page gains matching controls (property, date ranges,
  modified-by, part-number pickers for used-in/uses, sort and paging) with the filter state kept
  in the address.
- **ERP link: signed release messages** (issue #156, part 2). Migration 0067 adds `release_message_endpoints` and `release_message_deliveries`. An org admin registers an endpoint under `/release-messages/`. The server sends a signed POST to each endpoint for each release row of the integration outbox that matches the endpoint kinds: `release.published`, `release.superseded` and `item.obsoleted`. The outbox row id is the message id and the idempotency key, and each row makes one message. The signature follows the Standard Webhooks scheme. A delivery that gets no answer, or a 408, 429 or 5xx answer, retries with a doubling wait, 10 tries by default. The admin routes are listed in `docs/api-specification.md`. The Administration page of the portal has a Release messages section. Four settings control the worker: `PDM_RELEASE_MESSAGES_POLL_SECS`, `PDM_RELEASE_MESSAGES_RETRY_SECS`, `PDM_RELEASE_MESSAGES_MAX_ATTEMPTS` and `PDM_RELEASE_MESSAGES_ALLOW_HTTP`. The capability `release_messages` is listed by `GET /capabilities`.
- **Where-used: the impact view and the re-link** (issue #184). Before a rename, a move or a new
  version, `GET /items/{id}/impact?op=rename|move|revise` shows what the item affects: the assemblies
  and drawings that use it (each with the version it pins, its kind, its occurrences, and whether the
  using item is released or checked out), the NC programs, nests, production jobs and document parts
  that pin or link it, and the links held by name that the PDM cannot match to a version. With `?op=`,
  the answer also carries `breaks`: the links the operation breaks — a new version leaves the
  assemblies, NC programs and nests that pin the head pointing at an older version; a move can leave
  the links held by name unresolvable; a part-number rename breaks nothing, because references point
  at versions, not at names. After a new version, `POST /items/{id}/relink` points the users at the
  new version — all at once, one by one, or picked with checkboxes: each picked user gets a new
  revision of its own (the same bytes) whose references point at the new version; versions never
  change, so the re-link never edits an old version. Checked-out, released, archived and up-to-date
  users are skipped, each with its reason, and a target older than a pinned version is refused a
  re-link. `PUT /items/{id}` with `part_number` renames the item: the references stay intact, the
  audit row carries the old and the new number, and a duplicate or a blank number is refused. The
  portal shows the impact list before the check-in, rename and move dialogs, and offers the re-link
  after a check-in that moved the head. The capabilities `item_impact` and `item_relink` are listed.
- **Part documents: owned files and shared documents, pinned at release** (issue #83; migration 0061
  adds `items.document_of`, `document_links`, `release_documents` and
  `approval_requests.release_documents`). A part's documents come in two
  kinds. An **owned** document is stored under the part: `POST /items/{id}/documents` (after
  `PUT /blobs`) makes it an item of its own — its part number in the DOC category, its versions
  through the usual check-in, its preview, its own page — that the part's new **Files** tab lists,
  that stays out of the item lists, search and counts, and that goes with the part when it is
  deleted. A **shared** document is a regular item kept in one managed place; `POST
  /items/{id}/document-links` links it from parts by its id, so moving the document keeps every link
  working, and `GET /items/{id}/where-used` gains `document_parts`: every part that owns or links the
  item as a document. A release now pins the exact version of every document of the part, owned and
  shared, in the same transaction as the revision: `GET /items/{id}/revisions` lists what each
  release pinned (`version_id`, `seq`, `sha256` per document), the release dialog says what it will
  pin, and the Revisions tab shows it per release. A release request stores the documents it would
  pin (`release_documents` in `GET /approvals`), and approving pins exactly what the approver saw: a
  document added, removed or checked in since the request refuses the approve (409
  `release_documents_changed`), the way a values change refuses it. Replacing a document with a new
  version never changes an earlier release or its pinned bytes; an item whose version a release
  pinned cannot be hard-deleted alone (409 `version_in_use`), and deleting a part takes its
  releases, pins and owned documents with it — but not while one of them is checked out. A move
  takes the part's owned documents with it. An archived document is out of the file list and out of
  the pins, but the part can still delete it. A document cannot own or link a document. The
  folder-tree export writes each part's shared-document links as `[[links]]`
  in `item.toml` and reports the documents it owns (their `files/` layout is not decided yet). The
  capability `part_documents` is listed.
- **Generated output provenance and staleness** (issue #86). The item's `outputs/` folder — the
  vault layout's reserved place for generated files — is now tracked: migration 0068 adds
  `item_outputs`, one append-only row per generated file (flat pattern DXF, converted STEP, PDF
  drawing) recording the exact source version, the inputs the generator saw, the tool that made
  it and whether a person attached it by hand. The worker records the rows (`sheet.flat-pattern`,
  `cad.convert`, and the flat-pattern attach route as `uploaded`); `GET /items/{id}/outputs`
  lists them with a state computed on read — `current`, `stale` (the source version is no longer
  the head or an input changed — the router-layers setting, or a redone conversion's design
  file — with the reason), `tampered` (the stored blob no longer hashes to the recorded SHA-256:
  it changed outside the PDM) or `unavailable` — the release that pins each output's version,
  and which flat pattern the item actually carries (`in_use`). `GET /items/{id}/outputs/{id}`
  downloads one output in the one read that verifies it, refusing a tampered blob with 409
  instead of serving it as verified and answering 404 when the stored file is gone;
  `POST /items/{id}/outputs/regenerate` (editor) queues a fresh generation for the head version,
  appending a new recorded output so an output pinned to an earlier release keeps its own row,
  repairing a tampered output first (the corrupted blob is dropped so the fresh bytes are
  written, not deduplicated away), and failing with the reason — never ending "done" without
  producing anything — when the CAD CLI is missing or turned off. The item page gains an
  **Outputs** tab with the provenance, the state and the regenerate action.
  `flat_pattern_artifacts` (0021) stays the nesting resolution's table.
- **Remote workers: run the tools on another server or container** (issue #135). Background jobs
  run on worker processes that claim the Postgres queue, so a worker on any machine that can reach
  the server's Postgres and S3/MinIO store can take the heavy tools off the server box. A worker
  names itself (`PDM_WORKER_NAME`) and claims the job kinds it lists (`PDM_WORKER_KINDS`; unset
  claims every kind, as before): disjoint lists route each kind to one side, overlapping lists
  share the load, and a kind no online worker lists stays queued instead of falling back silently.
  Migration 0070 adds the `workers` registry — every worker beats into it — and the
  System panel's new Workers card (host admins) shows each worker's name, kinds, build, host,
  online state and running job count. The panel's task limit is per worker, so a remote worker
  adds capacity instead of eating the server box's slots, and the jobs of a worker that stops
  beating go back to the queue after a minute instead of holding slots forever. The tool routing
  is documented in `docs/remote-workers.md`
  (Dutchman → `cad.solidcraft`, `onshape.import`; the SolidCraft CAD CLI → analysis, previews,
  model export, conversion and flat patterns; nesting → `laser.nest`; CamCraft jobs already run on
  the desktop agents' pools; the ArtCraft and SolidCraft web editors run in the browser). Leases,
  cancel, progress, retries and the audit trail work unchanged.
- **Vault folder tree: design and pilot** (issue #84). The folder-backed vault makes the mounted
  directory tree authoritative: projects, folders and items are directories; an item is a folder
  holding a schema-versioned `item.toml` (stable id, part number, properties, tooling, links);
  every version lives in `.history/` next to the item and every release in `revisions/<label>/`.
  The new `pdm-vault` crate reads the tree into an index (flagging duplicate ids, external edits,
  interrupted check-ins and unmirrorable names), records check-ins in a recoverable order behind a
  single-writer lock, and migrates: `pdm-cli vault export --to <dir> --org <name> [--dry-run]`
  writes the tree from the database and blob store (items keep their ids),
  `pdm-cli vault verify` rebuilds an index from the tree and checks ids, version SHA-256
  recomputed from the bytes on disk, releases and properties against the database, and
  `pdm-cli vault reindex` reports what a database rebuild would change. `pdm-cli vault scan
  <dir>` prints the tree's index. The design is `docs/vault-folder-tree.md`; the server does not
  write a folder vault yet.
- **Interactive 3D viewer for models** (issue #88). The worker's new `preview.model` job exports
  each checked-in CAD version as an OBJ mesh (`solvecraft-cli run --out model.obj`, the engine's
  `file.export`; B-rep formats the CLI only converts are restated to STEP first) and stores it
  content-addressed. Migration 0060 adds `file_versions.model_sha256 / model_size_bytes /
  model_format / model_error`; a refusal records its reason there instead of dead-lettering.
  `GET /versions/{id}/model` serves the mesh and `POST /versions/{id}/model` (editor) re-queues
  the export; the version rows carry the new columns. The Preview tab — on the item page and in
  the vault browser's quick preview — now mounts a vendored WebGL viewer (`static/model-viewer.js`,
  no build step): orbit/pan/zoom/fit, Front/Top/Right/Iso views, an axis gizmo, a bounding-box
  overlay with dimension labels and point-to-point measurement, beside a dimensions panel (the
  mesh's bounding box and triangle count, plus the volume/mass/body count `design.analyze`
  measured). A "Show rendered image" toggle keeps the PNG preview one click away, and a version
  without a model offers an **Export 3D model** button (or says an export is running).
- **System settings: install, repository and version per bundled tool.** Each bundled tool (the
  SolidCraft CAD CLI, the SolidCraft web editor, Dutchman, PdfCraft and CadCraft) now has a
  server-wide record in Settings › System: an **Install** switch (off means the server never
  downloads or updates the tool, and its features stop), the GitHub `owner/repo` its releases come
  from (any repo, checked to exist with releases before saving; "Reset to upstream" brings the
  default back), and the version to track (`latest`, `nightly` where the repo publishes one, or a
  pinned tag). A change installs the tool right away instead of waiting for the hourly loop; the
  installed build is only replaced once the new one has downloaded and checked out, and a build
  recorded from another repo is never adopted as the new repo's (a fork publishing the same tag
  downloads its own release). The Dutchman "Release channel" menu is this version menu, and
  migration 0062 moves the saved channel into the records and turns off the tools whose
  auto-update switch was off — an upgrade cannot switch downloads back on for a host that had
  them off. The env vars stay the deployment override: a set `PDM_DUTCHMAN_REPO` /
  `PDM_DUTCHMAN_CHANNEL` locks its field in the panel, and `PDM_CLI_UPDATE` / `PDM_WEB_UPDATE` /
  `PDM_DUTCHMAN_UPDATE` / `PDM_CRAFT_UPDATE` keep their tools from downloading at all. A tool the
  settings turn off refuses its features with a clear message (Dutchman: the Onshape bundle import
  and Convert to SolidCraft; the CAD CLI: flat patterns, previews and CAD analysis; the web
  editors: their "Edit in …" buttons) and refuses every download — the update loops, the old
  `POST /settings/{tool}/update` endpoints and "Install now" alike; `GET /capabilities` lists each
  tool state. Each card offers **Remove installed files**: the removal turns the tool's Install
  switch off, so the hourly loop does not reinstall it, and the panel warns that the server runs
  binaries from the configured repository. The Docker image gains `WITH_DUTCHMAN=0`,
  `WITH_WEB_EDITORS=0` and per-editor `WITH_PDFCRAFT` / `WITH_CADCRAFT` / `WITH_SOLIDCRAFT_WEB`
  build args: a tool left out of the image starts off and can be turned on later. New routes:
  `GET /settings/tools/{tool}/versions` (the menu always carries the current version),
  `PUT /settings/tools/{tool}` (host admin, audited),
  `POST /settings/tools/{tool}/install` and `DELETE /settings/tools/{tool}/files`; the
  `/settings/{tool}` answers gain `enabled`, `repo`, `version`, `locked_by_env`, `versions`,
  `provenance` and `needs_install`. The legacy `PUT /settings/auto-update` switch only flips the
  Install switches of the tools its target covers: the repo and the version are never touched (a
  Dutchman `nightly` stays `nightly`), and a pinned tag resolves with or without the repo's
  leading `v`.
- **ERP link: the release feed (issue #156, part 1).** `GET /releases?since=<cursor>` lists
  the organization's releases in release order, oldest first, production and preliminary
  alike: each entry carries the item, the part number at the release, the label and kind, the
  version and its SHA-256, the release time, who released and who approved it, the note, the
  snapshot the release froze, the state (`current`, `superseded` by a newer release of the
  same kind, or `obsolete`) and the link to the released file. `GET /releases/{id}` gives one
  entry. The cursor pages without losing or repeating a release, so a consumer that missed a
  message reads the feed again from its last cursor; the feed holds back releases newer than
  a short safety window, so a release that commits late can never sort before the cursor of
  an earlier one. A release made by approving a request records the request it came from
  (migration 0065 adds `file_revisions.approval_request_id`), so the feed can name the
  approver.
- **Service accounts (issue #156, part 4).** An org admin creates the account an outside
  system signs in with (`/service-accounts`) and issues it a token whose value is shown once;
  the server stores only its hash. The token carries only the integration scopes
  (`releases.read`, `files.read`): it reads the feed and downloads the released files, and it
  cannot check out, check in, release or write. Token scopes are checked from now on: a token
  without the `full` scope reaches only the feed and the released-file download
  (`crates/pdm-api/src/scopes.rs`), and a scoped download answers `404` unless the version is
  one a release of the organization released. User tokens carry `full` and are unchanged.
- **Onshape parts can be sent as router parts.** The Onshape send panel gains a *Router part*
  flag: a send with it marks the item a sheet part and chains the work the router nest needs —
  the SolidCraft conversion (`cad.solidcraft`) runs on the checked-in STEP, and when its design
  is stored the worker generates the flat-pattern DXF (`sheet.flat-pattern`) from that exact
  design. A restated design has no sheet-metal body, so the flat-pattern job now recognizes one
  first (`sheet.recognize`: the sheet's thickness from the geometry, the pockets and cut-outs
  from the model) before `sheet.export_dxf`; the DXF carries the router layers (`OUTLINE`,
  `THROUGH`, `DEPTH_<mm>`) on router parts, including later flat-pattern regenerations. A router
  send requires the SolidCraft CLI and always exports STEP. The artifact records its generator and source
  Onshape document, workspace or version, and element. A newer send marks nests that pinned the
  superseded version stale. `POST /integrations/onshape/send` takes `router: true` and answers
  `flat_pattern_queued`.
- **Vault folder validation** (roadmap #81). When the server stores blobs in a folder
  (`PDM_STORAGE_LOCAL`), it validates the admin-provided folder at start, before any blob is
  written: permissions, a write/fsync/read-back probe, atomic replacement (rename over an
  existing file), exclusive interprocess locking (`flock`), the backing filesystem (network
  shares warn) and cloud-sync compatibility (provider markers, conflict copies,
  interrupted-write leftovers — object_store's `<key>#<part>` staging files included — warn).
  Locking problems warn instead of failing: the store replaces blobs by atomic rename and never
  takes advisory locks, so a missing lock capability must not block uploads; an NFS mount that
  keeps the locks on the node (`local_lock=flock`) is reported as such. A failed check blocks
  blob writes — uploads, check-ins and
  jobs answer with the reason, reads keep working — until a host admin re-checks from the
  System panel (Infrastructure now shows the folder, its report and a **Check vault folder**
  button; `GET /system-info` carries `storage.local_path` and `storage.vault_check`, and
  `POST /host/vault-check` re-runs the check). Re-checks run one at a time, off the async
  runtime, and give up after 30 s on a folder that does not answer, leaving the stored report
  and any write block in place. The same checks run before a deployment with
  `pdm-cli vault-check [FOLDER] [--json]`. The probes clean up after themselves.
- **First-run setup in the browser.** A fresh server (no accounts yet) opens a setup page at `/`
  instead of sign-in: organization name, the first admin's name, email and password, and an
  optional first project — no command line. `Finish setup` makes the organization, the admin (who
  is also the server's first host admin) and the project in one transaction, signs the new admin
  straight in, and closes the page for good: once any account exists, `GET /setup/status` says the
  setup is not needed and `POST /setup` answers `409`. A one-time setup code, printed in the server
  log at every start while the server has no accounts, guards the page (`PDM_SETUP_CODE=off` opens
  it without a code); the code is spent with the setup. The same job on the command line stays
  available (`pdm-cli create-org` / `create-user`). README and the Docker server guide describe
  the browser path first.
- **Quick preview in the vault browser.** An item's right-click and ⋮ menus (Items, Search and
  the project explorer) gain a **Preview** entry: it opens the stored file in a dialog without
  leaving the list. Images pan and zoom, PDFs open in the browser's viewer, DXFs draw in CADCraft
  and designs show the server's rendered preview; a picker browses the item's stored versions and
  downloads the selected one, so formats without a viewer still download. The dialog reads through
  the same signed, organization-scoped routes as the item page (`GET /items/{id}`,
  `/versions/{id}/blob`, `/versions/{id}/thumbnail`), so preview and download carry the same
  access rules. The item page's Preview tab is unchanged; both share one preview renderer, and a
  replaced preview now releases the object URLs and viewers of the one it replaces.
- **Ending background tasks** (migration 0044 adds `jobs.cancel_requested`; `onshape_folder_sync`
  gains the same flag). A queued task ends at once and settles to the new `cancelled` status (shown
  as *Ended* in the portal); a running task gets `cancel_requested`, and the worker's watchdog kills
  its process within a second — every task's process runs race against the end request. A task the
  organization ended settles to `cancelled`, not `failed` (an ended laser nest settles its nest row
  to `cancelled` too).
  - `POST /jobs/{id}/cancel` (editor): `200` with the job; `409` when the task already finished;
    `404` for an unknown job of the organization. Audited as `job.cancel_requested`; the worker
    records `job.cancelled` when a running task settles.
  - `POST /projects/{id}/onshape-folder/sync/end` (editor): ends a running Onshape folder sync; it
    stops between documents, and what is imported so far stands. The link's status settles to
    `cancelled`; `409` when no sync is running.
  - `POST /laser-nests/{id}/cancel` now ends the nest's job as well: a queued run settles at once,
    a running run is killed by the worker instead of running to the end.
  - The task menu, the dashboard's Active jobs and the Jobs page offer an **End** button on queued
    and running tasks; a running task shows *Ending…* until the worker settles it.
- **System: where the bundled tools come from.** The System panel's cards for the PDM server,
  the SolidCraft CAD CLI, Dutchman, the SolidCraft web editor and the ArtCraft editors (PdfCraft /
  CadCraft) now show the repository each one is downloaded from, as a link (the PDM's own release
  host, being private, is shown to host admins only). `GET /settings/cad-cli`,
  `GET /settings/solidcraft-web` and `GET /settings/dutchman` report the `owner/repo` in `repo`
  and the releases page in `source`; `GET /settings/artcraft` reports them per editor.
- **Mail modes** (Settings, Mail server). Invites and password links can go through the Gmail API
  or a JMAP server, as well as SMTP. The Gmail API mode uses a Google Workspace service account with
  domain-wide delegation of `gmail.send`. Its key file is named by `PDM_GMAIL_SERVICE_ACCOUNT_FILE`.
  The JMAP mode uses a session address and an API token. SMTP stays the default.
- **Mail through a signed-in account.** An admin connects a mailbox once with a browser sign-in. The
  Google account (signed in) mode sends with the Gmail API. JMAP with OpenID Connect sends with the
  access token of the provider. The server seals the refresh token with the settings key, and a
  connect needs a ready key. See `docs/mail-accounts.md`.
- `POST /settings/mail/oauth/start`, `POST /settings/mail/oauth/collect` and `DELETE /settings/mail/oauth`
  (admin), and `GET /auth/oauth/mail/callback` (public).
- `GET` and `PUT /settings/mail` accept `mode`, `jmap_session_url` and `jmap_token`. The answer reports
  `jmap_token_set` and, for the Gmail API, the client email and client ID. It never returns a token or
  the key.
- **Laser nesting: *what each layer is*** (create panel › Parts › per-line
  *Layers*; `layer_roles` on nest create/re-run; migration 0043 adds
  `laser_nest_parts.layer_roles`). A part line can pin the role of each layer
  of its flat pattern — `cut` (through), `blind` (to a `depth_mm`, a router
  cut that leaves material under it), `mark` (bend/etch that follows the part)
  or `ignore` (left out of the nest). Left on *Auto* (the default, or a line
  with no plan) the layer's name decides, exactly as before; the legacy
  `layer_cut` / `layers_mark` fields keep working. A named layer is
  authoritative (its role and a blind depth come from the plan, not the name).
  `GET /items/{id}/flat-pattern/layers` lists a part's flat-pattern layers with
  the role the nest would guess, and the panel's picks are prefilled from it.
  The plan is recorded on the part line and written to the manifest
  (`layer_roles` + `resolved_blind_layers`).

## V.01-83 — nest in cut-outs

### Added
- **Laser nesting: *Nest in cut-outs*** (create panel › common parameters,
  and org defaults in Settings › Laser nesting; `nest_in_cutouts` on nest
  create/re-run, default off). When on, the engine seats remaining part
  copies inside the open cut-outs of already-placed parts after each sheet
  solves, so a run finishes on fewer sheets — material saved, not a cosmetic
  rearrangement. Only through cut-outs seat (blind `DEPTH_*` router pockets
  leave material underneath); the line's allowed rotations, mirror, and
  bounding-box options are honoured; a seated copy keeps the full part
  spacing from the hole wall and from every other part on the sheet. Seats
  are smallest-hole-first, newest sheet first; what does not fit stays in
  the queue for the next sheet. Seated placements are recorded with their
  host (`laser_nest_placements.host_part_index/host_copy_index/
  host_hole_index`, migration 0036; the run flag is
  `laser_nests.nest_in_cutouts`) and appear as `nested_in` on each placement
  plus `nest_in_cutouts` on the run in the manifest.

## V.01-82 — auto-update control and ArtCraft editor tracking

### Added
- **System panel auto-update switches** (System › host admin): one on/off
  switch per product — SolidCraft CAD CLI, SolidCraft web editor, Dutchman,
  ArtCraft editors — stored server-wide (`host_settings`) and read by the
  update loops on every iteration, so a toggle applies without a restart. The
  deployment-level env overrides (`PDM_CLI_UPDATE`, `PDM_WEB_UPDATE`,
  `PDM_DUTCHMAN_UPDATE`, new `PDM_CRAFT_UPDATE`, each `=0` to force off) still
  win; the panel shows when a switch is forced off by the environment. Manual
  "Update now" buttons are unaffected. New API: `PUT /settings/auto-update`
  (`{target: "cad-cli" | "solidcraft-web" | "dutchman" | "artcraft", enabled}`),
  and `auto_update` / `auto_update_env_off` / `auto_update_setting` fields on
  `GET /settings/cad-cli`, `GET /settings/solidcraft-web` and
  `GET /settings/dutchman`.
- **ArtCraft editors kept current** (System › *ArtCraft editors*): PdfCraft and
  CadCraft — served from `PDM_PORTAL_DIR/editors/<app>` in the image — are now
  tracked against the newest `storytold/pdfcraft` / `storytold/cadcraft`
  GitHub releases (default every 6 h, `PDM_CRAFT_UPDATE_HOURS`;
  `PDM_CRAFT_UPDATE=0` opts out). Each download is matched against the release's
  `SHA256SUMS.txt` and swapped in atomically with the previous build kept for
  rollback; the installed version is recorded in `.pdm-craft-info` (a dir with
  no marker — the image's pinned build — pulls the newest release on its first
  check). `GET /settings/artcraft` reports each editor's installed/latest
  version; `POST /settings/artcraft/update` pulls the newest releases now.
- **Dutchman on-demand pulls honor the switch**: conversion and Onshape-import
  jobs skip pulling the referenced release when auto-update is off (env or
  System panel) and fall back to the installed binary.

## V.01-77 — sheet metal, laser nesting and tool library

### Added
- **Tool library editor** (sidebar › **Tool library**): tools are now full
  records with four tabs, mirroring the CAM tool editor — **General**
  (description, vendor, part number, link, and attached documents uploaded as
  content-addressed blobs with download/remove), **Cutter** (type of tool,
  mm/in units, CW/CCW rotation, flutes/cutting edges, cutter material, and
  per-type geometry stored in the tool's units), **Cutting data** (any number
  of speed/feedrate sets, each scoped to a material and finish: spindle/surface/
  ramp speeds, cutting/lead/transition/ramp/plunge feedrates, feed per tooth,
  ramp angle, plunge feed per revolution) and **Post processor** (tool number
  in machine). New API: `GET/PUT/DELETE /tools/{id}`,
  `GET/POST /tools/{id}/cutting-data`, `PUT/DELETE /tools/{id}/cutting-data/{cid}`,
  `GET/POST /tools/{id}/documents`, `DELETE /tools/{id}/documents/{doc_id}` and
  `GET /tools/{id}/documents/{doc_id}/download` (schema migration 0020).
- **Sheet-metal parts, flat patterns and bulk DXF export**: an item with a
  sheet-metal spec (item details › **Sheet metal** tab — material, thickness,
  bend radius, K-factor) is now distinguishable from ordinary 3D models: item
  rows carry an **SM** badge (with a ▸ when a flat pattern is attached), and
  the Items view has **SHEET METAL / Not sheet metal** filter chips
  (`GET /items?sheet_metal=true|false`, likewise on
  `GET /projects/{id}/items` and `GET /search`). The item detail tab also
  attaches, replaces and downloads a part's generated flat-pattern DXF
  (`POST/GET /items/{id}/flat-pattern`, raw bytes, content-addressed like
  every other upload; `GET/POST /items/{id}/sheet-metal` for the spec).
  Select several items in the Items or project-Explorer views and use the
  bulk action **Export flat patterns** — `GET
  /sheet-metal/flat-patterns?items=id1,id2` returns a ZIP with one DXF per
  part (`<part-number>-flat.dxf`) plus a `manifest.json` listing included
  parts and the ones missing a pattern (up to 200 items per export).
  Item tables also carry a **Type** column (Sheet metal / Solid / —) so
  3D models and sheet-metal parts are distinguishable at a glance.
- **Automatic sheet-metal detection and flat-pattern generation**: check-in
  analysis (`design.analyze`) now inspects the design's feature timeline; a
  design built with sheet-metal features (flanges, hems, folds,
  convert-to-sheet-metal, …) is flagged as a sheet-metal part on its own
  (its spec is never overwritten) and queues a `sheet.flat-pattern` job that
  runs the engine's `sheet.export_dxf` (`solidcraft-cli run <script>
  --in <design>`) and attaches the resulting DXF. The head version's native
  `.sc` design is used directly; imported CAD uses its converted `.sc`
  artifact. The same job is triggered on demand from the item's Sheet metal
  tab (**Generate from 3D model**, `POST
  /items/{id}/flat-pattern/generate`).
- **Portal static assets are revalidated on every load**
  (`Cache-Control: no-cache` on `/` and `/static/*`), so a redeployed portal
  no longer stays hidden behind a stale browser cache.
- **New part in SolidCraft web** (project explorer, editor role): **✎ New part in
  SolidCraft web** opens a blank SolidCraft web session; model the part and
  **Save to PDM** stores it as a new item — description, classification, folder
  and part number (blank = auto-assign from the org's part-number prefix, e.g.
  `BE-000116`) — and checks the design in as the first immutable version.
  Further saves check in new versions of that item; a cancelled save keeps the
  design available to download or retry.
- **Onshape import via Dutchman**: project Settings → "Import from Onshape
  (Dutchman)" fetches a Part Studio with the org's Onshape API keys through
  `dutchman onshape fetch` (worker job `onshape.import`), checks the
  `.onshape-bundle` in as a version and runs the SolidCraft conversion. The
  referenced Dutchman build must carry the Onshape reader.
- **Dutchman release channels + conversion settings** (System › Dutchman):
  a per-org channel dropdown (latest stable, nightly, the onshape-preview
  builds, pinned tags; `GET/PUT /settings/dutchman`,
  `POST /settings/dutchman/update`) and fields for preset, part positions,
  history verification, conversion timeout and the Onshape call budget. The
  update loop (boot + hourly + on demand) now chases the referenced release,
  tracked in a `.info` file beside the binary (`PDM_DUTCHMAN_CHANNEL`
  overrides the host loop).
- **Format badges show the real extension** (F3D, STEP, STL, FCSTD, ONSHAPE, …)
  instead of a generic "CAD".
- **Dutchman for feature-tree conversion**: `Convert to SolidCraft`
  (`cad.solidcraft`) now routes native CAD — Fusion (`.f3d`/`.f3z`), Inventor
  (`.ipt`/`.iam`), SolidWorks (`.sldprt`/`.sldasm`), FreeCAD (`.FCStd`), CATIA
  (`.CATPart`), Rhino (`.3dm`), Creo View (`.pvz`), ACIS (`.sat`/`.sab`/`.smt`/`.smb`)
  and STEP — through [Dutchman
  Convert](https://github.com/dutchman-cad/dutchman), which decodes the native
  file into a SolidCraft design **with editable feature history where it maps**
  (verified against the PDM's own `solidcraft-cli`). Meshes and IGES keep the
  SolidCraft-CLI path; if Dutchman is missing, formats the CLI also reads fall
  back to it. The PDM keeps the host on the referenced Dutchman release: the
  image bakes the newest stable in at build (`docker/install-dutchman.sh`), the
  server re-checks GitHub on boot and hourly (`PDM_DUTCHMAN_UPDATE_HOURS`), and
  a conversion job pulls the referenced release on demand when the binary is
  missing or from another channel
   (`PDM_DUTCHMAN_UPDATE=0` opts out; `PDM_DUTCHMAN_CLI` names the binary,
   default `/usr/local/bin/dutchman`; `PDM_DUTCHMAN_TIMEOUT_SECS` default 1800).
   System › **Dutchman** reports installed vs latest with a check/update button
   (`GET/POST /settings/dutchman[/update]`).
 - **Laser nesting (Sparrow)**: sheet-metal flat patterns are now nested onto
   rectangular stock with the pinned
   [Sparrow](https://github.com/JeroenGar/sparrow) engine and exported as
   per-sheet DXF for the laser's CAM import. **Laser Nests** (sidebar) has a
   **New nest** create panel that lists the org's sheet-metal parts to add, with
   sheet information (length × width, **grain direction** along length/width,
   edge margin, separate **horizontal / vertical part spacing**) and per-part
   lines (quantity, **mirror original**, **flipping allowed**, **part grain**).
   The same part can be added on multiple lines with different options. You can
   also select items in **Items** and use the **Create laser nest** bulk action,
   or `POST /laser-nests` / `POST /laser-nests/validate`. A `laser.nest` worker
   job pins the exact CAD version + flat-pattern blob per part (immutability),
   runs Sparrow as a bounded subprocess, splits demand across identical sheets,
   independently validates each sheet (bounds, spacing, quantity), and stores
   per-sheet DXF + SVG preview (with a grain indicator) + a manifest. Sheet
   grain + part grain drive rotation restrictions so part grain aligns with the
   sheet grain; spacing is enforced directionally by dilating each part's
   collision outline by the spacing box. **Laser Nests** lists runs with live
   status, sheet previews, stale-source badges, per-sheet DXF/preview download,
   re-run, cancel, and a whole-package ZIP
   (`GET /laser-nests/{id}/sheets/{i}/dxf|preview`,
   `GET /laser-nests/{id}/package`, `POST …/{id}/cancel|rerun`). A superseded
   source CAD version flags a nest **stale** without rewriting it. The pinned
    `sparrow` binary is bundled into the Docker images (`PDM_SPARROW_CLI`); see
    `docs/laser-nesting.md`, `docs/sparrow-compatibility.md`, and
    `docs/sparrow-laser-implementation-plan.md`. New schema: migrations 0021–0023
    (`flat_pattern_artifacts`, `laser_nests`, `laser_nest_parts`,
    `laser_nest_sheets`, `laser_nest_placements`, plus directional spacing,
    grain, and per-line mirror/ordinal columns).
  - **Laser-nest create panel, professional-style**: the create flow is now a
    **Sheets | Parts** tab pair like a nesting workstation. *Sheets*: a
    sheet list that **adds/removes sizes of differing dimensions**, each with
    its own quantity ("as many as needed" or a fixed count) — the worker works
    through the definitions in order and carries parts that don't fit one size
    onto the later, larger ones; plus **units of measure** (inches/millimetres,
    labelled on every dimensional field), grain direction, **nesting corner**
    (the fill starts at the chosen corner), origin X/Y, sheet–sheet distance,
    **guillotine cut**, and automatic sheet origins. *Parts*: a **searchable
    part picker** with flat-pattern SVG thumbnails (falling back to the
    rendered 3D thumbnail, via `GET /items/{id}/flat-pattern/preview`) and
    checkbox multi-select + **Add selected**; each part line can be **removed
    individually** and carries quantity, minimum/filler quantity, **step angle**
    (90/45/30/180° rotation increments), priority, label, grain, a three-way
    **Mirror** (Original Only / Both / Mirror Only), and use-bounding-box /
    common-edge flags; shared part–part spacing (horizontal/vertical),
    **add part labels** (drawn on the sheet DXF + preview), optimized pairs and
    fill-all-sheets. Sheet/part choices pre-fill from new **org laser-nesting
    defaults** in **Settings** ("Laser nesting defaults" — units, sheet size,
    margin, spacing, grain, corner, guillotine, labels, part source unit;
     `GET/PUT /settings/nest-defaults`). Migrations 0024–0025 add the
     sheet/part option columns and `laser_nests.sheet_defs`.
  - **The sheet DXF records the checked part gap**: each sheet DXF leads with a
    DXF comment (group 999, which readers skip) — `FoundryPDM nest:
    part_gap_mm=…` — the least distance between parts the nest's spacing check
    proved (the requested spacing less rounding and twice the curve allowance,
    rounded down to 0.001 mm), so CAM downstream can check a tool against it:
    on a router, a cut-out bit wider than the gap cuts into the next part. A
    layout stored before this change carries no record.
  - **Nest layouts sit in the chosen corner on both axes**: Sparrow shortens
    the strip lengthwise only, so a layout could start at the chosen corner's
    side but float between the sheet's top and bottom edges (leaving the
    off-cut in two pieces). After each solve the whole layout is pressed down
    the strip until its lowest part has the solver's own edge clearance, so the
    parts sit in the corner on both axes; the move is uniform, so part spacing
    is unchanged, and if the moved layout failed validation the solver's own is
    kept.
  - **Optional router layers** (`PDM_ROUTER_LAYERS=1`, off by default): a
    generated flat pattern is put on router layers with every depth taken from
    the SolidCraft model — `OUTLINE`, `THROUGH` (cut-outs) and `DEPTH_<mm>`
    (pockets open on the top face) — and the nest keeps each contour's layer
    through to the sheet DXF, so CAM can tell a pocket from a hole and won't
    cut the pocket through. A blind feature leaves material under it, so it
    doesn't come off the part's area; a part with pockets is never nested
    mirrored (a *Mirror Only* line for it is refused), and a pocket that opens
    on the bottom face or inside the material is refused by name. Uploaded flat
    patterns are not renamed.

### Fixed
- SolidCraft web editor updates now work on Docker overlay filesystems and
  restore the previous build if installing the replacement fails.
- Account status can be changed directly with **Disable / Enable** in both member
  management screens. Disabling blocks sign-in and existing user tokens; enabling
  restores access. The last active administrator cannot be disabled or demoted,
  including by concurrent requests.
- Portal dialogs now validate and submit correctly, support Enter to submit,
  and close only the topmost dialog on Escape. Apostrophes in names and filenames
  are escaped correctly in HTML attributes.
- SolidCraft's **Download edited file** now downloads the design and releases the
  busy state. Saves collect the current design, support successive check-ins, and
  retain a downloadable copy after a failed check-in.
- Historical PDF/DXF versions open using their own filenames. Native conversions
  deduplicate by content rather than filename and report check-in conflicts without
  silently retrying against a newer vault head.
- Workspace formatting and strict all-target Clippy checks pass; test setup errors
  propagate without the unwrap/expect calls prohibited by the crate lint policy.

### Added
- **SolidCraft web editor auto-update**: the bundled "Edit in SolidCraft web"
  build (image pin 0.40.1) now tracks the newest
  [tangency-labs/solidcraft](https://github.com/tangency-labs/solidcraft)
  release on boot and every 6 h (`PDM_WEB_UPDATE_HOURS`), verified against the
  release's `SHA256SUMS.txt` and swapped in place (`PDM_WEB_UPDATE=0` to opt
  out). System reports installed/latest tags with a check/update button
  (`GET/POST /settings/solidcraft-web[/update]`).
- **SolidCraft CLI auto-update** from [tangency-labs/solidcraft](https://github.com/tangency-labs/solidcraft) GitHub releases. The API and worker check every 6 hours (`PDM_CLI_UPDATE_HOURS`) and install `solidcraft-cli` when a newer tag exists. Opt out with `PDM_CLI_UPDATE=0`.
- **System → SolidCraft CAD CLI → Check / reinstall CLI** to pull the latest tarball without a reboot.
- **Onshape “Send to manufacturing”** right-panel extension (`/static/onshape.html`): export the **selected part** (STEP/STL) and check it into PDM as a version. Uses Onshape’s part picker and `partIds` on the translation API.
- **Mail server** in Settings (SMTP) and **Add user** vs **Invite user** in Administration. Invites email a temporary password.
- **Preview renderer** org setting: Auto / GPU / GPU software / CPU (`SOLIDCRAFT_GPU` on the worker).
- **Project edit** (name, description, cover image) on the project ⋮ menu.
- **Portal themes** (Dark, Light, Slate, High contrast) in Settings → Appearance.
- Docker GPU passthrough (`/dev/dri`) and `mesa-vulkan-drivers` in the runtime image.
- Docker/DB setup in the [README](README.md) and [docs/docker-server.md](docs/docker-server.md).

### Changed
- **Versions and revisions**: a check-in is now a new **revision** of the current
  version by default (V1 - R1, V1 - R2, …); the major version only advances when
  the user asks for it. `POST /items/{id}/checkin` accepts `new_version: true`
  to start the next major version (V2 - R1). The portal offers this as a
  "new version" checkbox next to Check in; version history, item listings and
  the checkout banner show `V{version} - R{revision}`. `seq` remains the global
  per-save counter (stale-base check-ins, head selection and derived filenames
  are unchanged). Existing saves keep their old `seq` as their version number
  (migration 0019 backfills `version = seq`, `revision = 1`). NC programs are
  now flagged `outdated` only when a new major version is checked in —
  revisions within a version stay compatible with the same manufacturing
  chain. `ItemSummary` gains `head_version` / `head_revision`.
- Bundled CAD CLI tracks GitHub latest (0.29.0 as of this entry) instead of a frozen image-only 0.27.1.

## Unreleased

## V.01-39 — edit in SolidCraft web

- The Preview tab’s **✎ Edit in SolidCraft web** button (under the 3D model) opens
  the selected version in the SolidCraft CAD app: the upstream web release is
  pinned into the image (same installer as the other web editors) and runs in a
  same-origin iframe. Convertible CAD versions are restated to a native `.sc`
  design first, on demand.
- New unauthenticated `GET /public/design/{version}/{filename}`: the URL names the
  exact immutable file (the derived `.sc` artifact when one exists, otherwise the
  version’s source file), so the editor’s design-link fetch needs no token.
- **Save to PDM** in the editor collects the edited design from the app's browser
  storage and checks it in as a new immutable version (editor role; same base-version
  and lock rules as the other web editors). **Download original / Download edited
  file** are offered alongside.

## V.01-38 — native conversions and transparent previews

- **Convert to SolidCraft** on item headers, Preview and version rows creates a
  downloadable native `.sc` artifact alongside the selected immutable source.
- Default previews use `render --transparent`, without grid, axes or a baked-in
  background. Settings retains the previous viewport snapshot style.
- **Regenerate preview** replaces older rendered images and refreshes only the
  affected preview/thumbnails. Version thumbnails now scale the entire model.
- Worker STEP restatement uses the current CLI `run --out` interface. Native
  `.sc` uploads are recognized, and job results persist before completion.

## V.01-37 — 2026-10-31

- CLI-only image update; Inventor-importing CAD CLI in the worker image.
- `pdm-cli update check/apply` against private Gitea releases.
- System panel: PDM build, SolidCraft CLI path/version, Postgres, object storage.

## V.01-36 and earlier

- Web portal regroup (Workspace / Data / Manufacturing / Action / Admin).
- Part-number prefixes, project/item archive and delete, 2 GiB upload cap.
- CAD convert job (checked-in files restated as STEP).
- MIT licence.
