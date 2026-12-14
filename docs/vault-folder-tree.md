# The vault folder tree (design and pilot)

Status: **design + pilot** (card #26 / issue #84). The pilot is the `pdm-vault` crate and the
`pdm-cli vault` commands. The server does not write a folder vault yet; that is the follow-up
this pilot unblocks.

FoundryPDM today keeps every byte in a content-addressed blob store (Postgres rows in
`file_blobs`/`file_versions`, objects keyed by SHA-256 in local disk or S3) and every structure
in Postgres (`projects`, `folders`, `items`). The folder tree is not visible to anyone who is not
signed in, and moving an item means rewriting database rows.

This document designs a **folder-backed vault**: the mounted directory tree *is* the structure.
Projects, folders and items are directories; an item is a folder holding an `item.toml`; versions
live next to the item; the database becomes an index that can be rebuilt from the tree at any
time. The design follows the proposal on issue #84 by @marcbritten, refined against this code
base; where the pilot made a concrete choice, it is recorded here.

## 1. Layout

```
<vault>/
  .foundrypdm/
    vault.toml            vault id, layout version, org id
    writer.lock           held by the one server that writes (OS lock + holder note)
  Fixtures/               project (one directory per project)
    Brackets/             folder (any depth; mirrors the folders table)
      Bracket/            item: a directory holding an item.toml
        item.toml         identity + head + properties + tooling + links
        Bracket.sc        the working file: the newest checked-in version
        .history/
          history.toml    one entry per check-in (seq, version, sha256, author, message)
          0007-3f2a9c1e.sc  the bytes of each check-in, named <seq>-<sha8><ext>
        revisions/
          A/
            Bracket.sc    the bytes frozen by release A
            release.toml  label, kind, seq, version, sha256, released_by, date, note
        files/            documents that belong to this part (issue #83, not in the pilot)
        outputs/          generated files with a provenance record (issue #86, not in the pilot)
      Datasheets/
        M6 insert/        an item of kind "document", linked from parts
```

Rules:

- A directory that holds an `item.toml` **is** an item. Every other directory under a project is
  a project folder. A directory directly at the vault root is a project.
- An item is a leaf: the scanner does not treat `files/`, `outputs/`, `revisions/` or `.history/`
  inside an item as folders.
- The item directory name is free (it is where a file manager put the item); the identity is the
  `id` in `item.toml`. The export names item directories after the part number, which is unique
  per org, but nothing depends on that.
- A shared document and an output made from many items are items too (kinds `document` and
  `output-set`), so each gets an id, a history and a where-used list. The pilot writes kind
  `part` for everything exported from the database, which has no item-kind concept yet.

## 2. `vault.toml` (schema 1)

```toml
schema = 1
vault_id = "6b0f5b6e-9d3a-4c2f-8a1e-7d5c4b3a2f10"   # stable id of this vault, generated once
layout = 1                                          # layout version of the tree rules below
org_id = "..."                                      # optional: the org this vault serves
```

`vault_id` is generated on first write and kept on every later write, so a vault that is copied
and re-pointed is still recognisable. A second vault id in the same directory is refused.

## 3. `item.toml` (schema 1)

```toml
schema = 1
id = "4c1d2e9a-7b3f-4e21-9a55-0c6f2d8b1e47"   # the identity. Survives every move and rename.
kind = "part"                                  # part | assembly | drawing | document | output-set
part_number = "100-0042"
description = "Bracket, left"                  # optional
file = "Bracket.sc"                            # the working file, in this folder
head = { seq = 7, version = 3, sha256 = "3f2a9c1e…" }  # newest checked-in version; absent while the item has none

[properties]
material = "6061-T6"

[[tooling]]
name = "1/4 in flat end mill"
kind = "cutter"
quantity = 2

[[links]]
item = "9e0b7c11-2d4a-4f6b-8c3e-5a1d7f9b2e60"
```

- `schema` is checked on load; a future schema bumps the number and a reader refuses what it does
  not know (the scan reports `UnknownSchema` rather than guessing).
- `head` carries `seq` (the per-item check-in counter, matching `file_versions.seq`), `version`
  (the major version, matching `file_versions.version`) and the full SHA-256 of the working
  file. `seq` is what lets recovery finish an interrupted check-in (section 5).
- `properties` is a free table of key → string/number/bool/table/array. The database's typed
  properties (`value_type` + JSONB `value`) map onto it: `text` → string, `number` → integer or
  float, `bool` → bool, other JSON → table/array. Computed properties are not exported (they are
  derived, and the index recomputes them). A JSON `null` property has no TOML representation and
  is reported as unmapped.
- `tooling` lists the tooling an item needs (`name`, optional `kind`, optional `quantity`);
  richer tooling data belongs in `properties` until a schema version says otherwise.
- `links` are id → id references. Links point at ids, never paths, so they survive moves.
- Everything in this file is plain TOML: `item.toml`, the working file, the history blobs and the
  release files can be read with ordinary tools, without FoundryPDM (verified by the pilot's
  tests, which parse the files with a standalone TOML parser).

## 4. History and releases

`.history/history.toml` holds one entry per check-in:

```toml
schema = 1

[[entries]]
seq = 7
version = 3
sha256 = "3f2a9c1e…"
file = "Bracket.sc"          # the file name at check-in time
author = "a@acme.com"        # optional
committed_at = "2026-12-12T10:00:00Z"
message = "second notch"
base_seq = 6                 # optional: the seq this check-in was based on
```

Each entry's bytes are in `.history/<seq:04>-<sha8><ext>` (for example `0007-3f2a9c1e.sc`), so
history travels with the item and a move carries the whole past. This answers open question 3 of
issue #84: **per-item `.history/`**, not one vault-wide store. The cost is duplicated bytes when
two items share a version; the vault-wide store can come back as an optimisation keyed by SHA
without changing the format.

A release pins a version: `revisions/<label>/release.toml` records label, kind
(`production`/`preliminary`), seq, version, sha256, file name, released_by, released_at and
note, and `revisions/<label>/<file>` holds the frozen bytes. Later check-ins never touch a
release directory. This matches the server's release semantics (issue #85, card #27) without
going through the blob store.

## 5. Writes: one writer, atomic steps, recoverable

1. **One writer.** The writing server holds an OS lock (`flock`) on `.foundrypdm/writer.lock`
   and writes a holder note (pid, nonce, time) beside it. A second server refuses to open the
   vault for writing. Readers need no lock. (Issue #81 checks that the storage supports this —
   `flock` does not work the same on every SMB mount; that check gates production use, the pilot
   implements and tests the mechanism on local disks.)
2. **Atomic writes.** Every file write goes to a temporary file in the same directory, is
   fsynced, then renamed over the target. A reader sees either the old or the new file, never a
   half file. The pilot's `write_atomic` does this and fsyncs the parent directory too.
3. **Check-in order.** A check-in writes, in this order:
   1. the `.history` entry and its blob,
   2. the working file,
   3. the `item.toml` head.

   If the server stops between steps, the next scan/recover pass finishes the check-in from
   `.history`: the newest history entry is the truth, and recovery rewrites the working file and
   the head from it. A check-in is either complete or absent; no half version is visible. The
   pilot implements `record_checkin` (this order) and `recover_item` (finish from history), with
   tests that interrupt at every step.
4. **External edits.** A working file whose SHA-256 differs from `head.sha256` (or a file with no
   head at all) is flagged `ExternalEdit` by the scan, the way issue #86 flags changed outputs.
   An editor can take it in as a new check-in (with an audit record) or restore the head. The
   pilot flags; the take-in/restore decision is server work.
5. **Identical check-ins are refused**, matching the server's `checkin_same_bytes` behaviour.

## 6. Identity, moves, duplicates, names

- The `id` in `item.toml` is the identity. The path only says where the item is now.
- **Move or rename in a file manager**: a scan finds the id at a new path. Diffing two scans
  yields `item.moved` events with both paths (the pilot's `diff_indexes`), and clients move their
  working copies. The database index is updated from that (section 7).
- **Duplicate id** (a copied folder): the item at the indexed path keeps the id; the copy is
  flagged `DuplicateId` by the scan, listing every path that claims the id. An editor can
  register the copy as a new item with a new id, or delete it. Copying with lineage is a
  separate, supported operation (module copy, roadmap #77 §3).
- **Name rules** (the scan reports violations, the server will refuse them at write time):
  - two names in one folder that differ only by case are refused (Windows, macOS and SMB
    case-insensitivity),
  - names Windows cannot store are refused: `< > : " / \ | ? *`, a trailing dot or space, and
    reserved names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`).
  Then any user on Windows, macOS or Linux can mirror any vault.

## 7. The database index

The tree holds the projects, folders, items, properties, versions, releases, links and output
records. The database holds what is not a file: users, roles, sessions, leases, approvals in
progress, audit and events — plus the **index**: the same hierarchy, kept queryable.

- `pdm-cli vault scan <dir>` prints the tree's index (projects → folders → items, with history
  and release counts) as text or `--json`.
- `pdm-cli vault reindex --vault <dir> --org <name>` compares the tree with the database and
  reports what a rebuild would change: items to add, to archive, and items whose path moved. It
  changes nothing. Applying a rebuild (moving `items.folder_id`, creating rows for new tree
  folders, archiving rows whose folder vanished) is the server's job under the writer lock; the
  pilot delivers the exact diff, not the apply.
- With `--dry-run`, `pdm-cli vault export` reports what it would write and what it cannot map,
  and changes nothing.
- A file watcher makes changes visible fast where the storage supports it; a full scan at start
  and on a timer catches what the watcher misses (SMB). Not in the pilot.

Because every byte and every structure is in the tree, the index is **rebuildable**: deleting the
database and rebuilding from the tree returns the same items, versions and releases. The pilot
proves the rebuild direction by exporting the database into a tree, then rebuilding an index from
that tree and comparing ids, version counts, SHA-256 values and release records with the old
database (`pdm-cli vault verify`, and the export test in `crates/pdm-vault`).

## 8. Migration from the database and blob store

`pdm-cli vault export --to <folder> --org <name> [--dry-run]`:

1. `--dry-run` reports what it will write (projects, folders, items, versions, releases, bytes)
   and what it cannot map (unsafe names, missing blobs, null properties), and changes nothing.
2. The export writes the tree. Each item keeps its current id. Every version goes into
   `.history` (bytes copied from the blob store, named `<seq>-<sha8><ext>`), the newest version
   becomes the working file and the `head`. Every release goes into `revisions/<label>/` with its
   `release.toml` and frozen bytes. Properties are mapped as in section 3; computed properties and
   JSON nulls are reported, not written.
3. `pdm-cli vault verify --vault <dir> --org <name>` rebuilds an index from the tree and checks
   it against the database: item ids, per-version SHA-256 (recomputed from the bytes on disk, not
   from the records), version counts, head and release records, properties. It exits non-zero on
   any difference.
4. The old database and blob store stay unchanged. An admin switches storage only after the check
   passes, and can switch back: nothing in the migration writes to the old store, so rollback is
   "keep using the old store" or "delete the new directory".

## 9. Verification (the card's "done means", pilot status)

| Criterion | Status in the pilot |
| --- | --- |
| Move an item folder in a file manager; the item keeps its id, history and links; clients see the new path | **Tested**: scan finds the id at the new path; `diff_indexes` reports the move with both paths. Client notification is server work. |
| Copy an item folder; the server flags the copy and the original keeps its id | **Tested**: the scan flags `DuplicateId` listing every claiming path. |
| Stop the server during a check-in; at the next start the check-in is complete or absent, no half version | **Tested**: recovery from `.history` after interruption at each step (blob written / history written / working file written / head not written). |
| Edit the working file in the vault by hand; the server flags it and no client takes it as a check-in | **Tested**: the scan flags `ExternalEdit`. Take-in/restore is server work. |
| Delete the database and run `vault reindex`; the same items, versions and releases come back | **Proven in the migration direction**: export → `verify` rebuilds ids, versions, SHA-256 (recomputed from disk) and releases and compares them with the database. The tree → database apply is specified (section 7) but not implemented. |
| Stop the server and read every `item.toml`, working file and release with ordinary tools | **Tested**: all files are plain text (TOML + bytes); tests parse them with a standalone TOML parser and check the bytes against the recorded SHA-256. |

## 10. Open questions from issue #84, and the pilot's answers

1. *Is the server the only writer, or must users also edit files directly?* The pilot implements
   the single-writer rule (lock) **and** external-edit detection, because issue #81 will need to
   know what happens on shared mounts either way. The policy (allow direct edits with flags, or
   refuse them) is an admin decision for the server.
2. *Outputs of many items: an `output-set` item, or a project folder?* The layout keeps the
   `output-set` kind available; the pilot does not create them. Issue #86 decides.
3. *Check-in history per item or vault-wide?* Per-item `.history/` (section 4). It moves with the
   item, which is the point of the folder tree; a SHA-keyed vault-wide store can be layered on
   later without a format change.

## 11. What the pilot deliberately does not do

- The server does not read or write a folder vault yet (no routes, no watcher, no reindex apply).
  The crate and CLI are the pieces the server integration will call.
- `files/` (issue #83) and `outputs/` (issue #86) are layout placeholders only.
- Working copies and the desktop agent (issue #85, roadmap #77) are out of scope.
- Item kinds other than `part` are not produced by the export; the format supports them.