# Proposed plans

Work we intend to do, open for anyone to pick up. Each plan links its GitHub issue; comment on
the issue before starting so two people don't build the same thing, and update this file
(status column and notes) in the pull request that lands the work.

Status: **proposed** · **in progress** · **done** · **dropped**.

## Where these come from

[RFC 0022](https://github.com/tangency-labs/solidcraft/issues/24799) on the SolidCraft
repository asks what people need from PDM. A community write-up on that issue lists the
workflows and priorities for solo makers, shops, teams, schools and larger companies. We
compared it with FoundryPDM on 2026-12-14 (main @ 4f1959d). The tables below are the result.

Legend: ✅ have · 🟡 partial · ❌ missing.

## Must-haves

| Need | Status | Plan |
|---|---|---|
| Safe check-out / check-in | ✅ | Exclusive checkout with leases and workstation, base-version check on check-in, holder shown in the UI. |
| Library part locking (protect shared hardware libraries) | ❌ | `docs/shared-libraries-implementation-plan.md` (no issue yet). |
| Where-used and rename safety | ✅ | [#184](https://github.com/ocpistol-bec/foundrypdm/issues/184) done: `GET /items/{id}/impact` shows the users and the breaks before a rename, a move or a new version; `POST /items/{id}/relink` points the users at a new version (all at once, one by one, or picked); `PUT /items/{id}` with `part_number` renames, and the references stay intact. |
| Visual history and restore | 🟡 | [#185](https://github.com/ocpistol-bec/foundrypdm/issues/185) restore a project as of a date, compare versions, retention. |
| Beginner-friendly setup | 🟡 | [#188](https://github.com/ocpistol-bec/foundrypdm/issues/188) first-run setup in the browser; [#80](https://github.com/ocpistol-bec/foundrypdm/issues/80) packaging in `packaging/` + `docs/installation.md` (Linux `.deb` verified; `.rpm`, macOS `.app`, Windows installer pending native runner verification); [#79](https://github.com/ocpistol-bec/foundrypdm/issues/79) SolidCraft opt-in connection. |

## Should-haves

| Need | Status | Plan |
|---|---|---|
| Bulk export for production (STEP, DXF, PDF, flat patterns) | 🟡 | [#187](https://github.com/ocpistol-bec/foundrypdm/issues/187) Package action with manifest; builds on [#86](https://github.com/ocpistol-bec/foundrypdm/issues/86) generated outputs. |
| Search by number, properties, category, author, date, where-used | 🟡 | [#186](https://github.com/ocpistol-bec/foundrypdm/issues/186) property, date and where-used filters. |
| Check-out holder visibility and chat pings | 🟡 | [#189](https://github.com/ocpistol-bec/foundrypdm/issues/189) handoff requests and outgoing webhooks (Slack, Discord, Teams). |

## Later

| Need | Status | Plan |
|---|---|---|
| Configurable revision scheme | 🟡 | [#190](https://github.com/ocpistol-bec/foundrypdm/issues/190) letters, numbers or ASME-style per organization. |
| Change requests / ECO sign-off | 🟡 | [#191](https://github.com/ocpistol-bec/foundrypdm/issues/191). Roles, audit, release approvals, OIDC and SCIM already exist; LDAP does not. |
| ERP / MRP hooks | 🟡 | [#156](https://github.com/ocpistol-bec/foundrypdm/issues/156); webhooks from #189 are the base. |
| Fully air-gapped operation | 🟡 | [#192](https://github.com/ocpistol-bec/foundrypdm/issues/192) offline mode and update bundles; [#166](https://github.com/ocpistol-bec/foundrypdm/issues/166) Install switch per tool. |
| BOM from assemblies / controlled repository for a BOM tool | 🟡 | [#220](https://github.com/ocpistol-bec/foundrypdm/issues/220). Each release records its BOM, and the BOM page shows the newest release of a project's main assembly, with the lower levels, a flat list and a CSV. The `bom_snapshots` table is unused. |
| PR / commit / merge for concurrent or agentic edits | ❌ | Not planned yet. Working saves vs check-ins is done ([#85](https://github.com/ocpistol-bec/foundrypdm/issues/85)). |
| Compliance and traceability (ITAR, AS9102) | ❌ | Not planned yet. Audit log and release snapshots are the starting point. |
| Decentralised P2P | ❌ | Out of scope for now. |

## Notes from the write-up

- **Data split:** geometry and properties in the `.sc` file, PDM state (locks, revisions,
  release, where-used) in vault records. This is already how FoundryPDM works.
- **Database:** PostgreSQL for metadata, content-addressed blobs on local disk or S3/MinIO.
- **Inside SolidCraft** (status colours, "someone else has this checked out" panel, offline
  fork-then-merge): lives in the SolidCraft repository; our side starts with #79.
- **Non-goals:** bloat, and an architecture too rigid to customise.

## Adding a plan

Open an issue describing the goal, what exists and what "done" means, then add a row here
under the right priority with the issue link.
