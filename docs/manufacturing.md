# Manufacturing & CAM Management

Target subsystem (from `ToDoMFGCAM.txt`). **Status: core implemented, deployed and e2e-tested
(V.01-07 → V.01-11; migrations 0005–0007).** Done: machine registry (CNC/laser/plasma/waterjet/printer/
manual), tool library (9 kinds), post-processors, the setup→CAM→NC→job→inspection chain (NC programs pin
the source revision + machine + post-processor version), per-item status (`GET /items/{id}/manufacturing`),
the org-wide robotics dashboard (`GET /manufacturing/dashboard`), and the data-integrity invariant that a
new design revision flags dependent NC programs as `outdated` (verified in `e2e_mfg.rs`), plus 3D-printing
jobs and sheet-metal specs (migration 0008, V.01-12), and the read-only G-code parser
(`POST /gcode/parse` → toolpath + bbox + tool/spindle/rapid-feed-arc counts, V.01-13).
**Remaining:** G-code read-only visualization (web-side, consumes the parser output),
released-package immutability hardening.

## Laser nesting (Sparrow)

Flat patterns for sheet-metal parts are nested onto rectangular stock with the
pinned [Sparrow](https://github.com/JeroenGar/sparrow) engine and exported as
per-sheet DXF for the laser's CAM import. The nest pins exact CAD versions and
flat-pattern blobs (immutability), runs as a `laser.nest` worker job, validates
each sheet independently, and stores DXF + SVG preview + manifest. A source
revision supersedure flags a nest stale without rewriting it. Full design, API,
stock mapping, configuration, and the pinned engine are in
[`laser-nesting.md`](laser-nesting.md); the verified engine I/O contract is in
[`sparrow-compatibility.md`](sparrow-compatibility.md).

## The data chain
```
Part → Revision → CAD Model → Manufacturing Setup → CAM Project → NC Program
      → Machine → Production Job → Inspection
```
Every manufactured part supports the relationships above (a part links to revisions, which link to the
CAD model, which links to one or more mfg setups, CAM projects, NC programs, target machines, production
jobs, and inspection plans/results).

## Machine Registry
Records for: CNC mills, lathes, routers, laser cutters, plasma cutters, waterjets, 3D printers, manual
machines. Track: identity, manufacturer, model, controller, capabilities, work envelope, axis count,
supported materials, supported post-processors, maintenance status/calendar.

## Tool Library
Reusable tooling: end mills, drills, taps, reamers, face mills, chamfer tools, turning tools, tool
holders, inserts. Track: dimensions, cutting parameters (SFM / feeds), coatings, stock/lead time, and
linkage to machines (which machines hold which tools).

## CAM / NC
- **CAM project** → toolpaths; **NC program** (G-code) per machine/post-processor, versioned like other
  PDM files (immutable blobs + revisions).
- **Post-processors:** machine- or controller-specific; a setup declares which post-processors apply.
- **Manufacturing setup:** the bridge between a CAD model and CAM (stock, work coordinate, fixture).

### Release log

Each release and each withdrawal of an NC program adds one row to its release log. The row names the user, the time and an optional note. The log keeps its rows when the user is removed. A program with a newer source or input version, with warnings, or with a failed check, needs acknowledge before it is released. The Manufacturing page shows the log behind the History button.

### Shop-floor pull

A released NC program with a G-code file has a Download button. Each download adds one row to the pull log, with the user, the time and the file digest. Editors see the Pulls button, which opens that log. Viewers and operators see released programs only. Editors and admins see every program. Creating a program does not check its G-code digest. If no upload has that digest, the file route answers 409 `no_program_file`.

### Floor-edit log

A shop-floor client reports a change to its pulled copy of an NC program. The report names the digest the program had when it was pulled, the digest after the change, the size, the changed lines and an optional note. Any signed-in user may send a report. Editors read the log with the Floor edits button on the program row. The log is append-only. A client sends an id with each report, so a resent report is the same row. A report can also name the computer (`workstation`), the user on it (`os_user`), the file name (`file_name`) and the time the file was last changed (`file_modified_at`). The floor-edit log shows these details when the client sent them. The server answers the resent report with `duplicate: true` and records nothing new. A digest that the program never had in a pull answers 422. Changed lines are listed with `-` for a line of the pulled copy and `+` for a line of the edited copy. A report can list at most 2000 changed lines.

### Program provenance

A CAM client can send the checks it ran on a program (`checks`, at most 50). Each check has a name, a pass or fail result and an optional detail. A check name uses lower-case letters, digits and underscores. The server keeps the checks with the program. The program row shows each failed check with its name and detail. A program with every check passed shows "All N checks passed". The checks are fixed at create. A resent request returns the stored program and keeps the checks it has.

A CAM client records what made each NC program. The record names the generator (`generator`) and its version (`generator_version`). It lists the warnings that the client raised (`warnings`, at most 64). It also lists the input versions that the program was made from (`inputs`, at most 32). Each input has a role: `post`, `machine`, `tool_library`, `template` or `setup`. The server checks that each input version belongs to its item, and that its digest is the `sha256` that the client sent. An item appears at most once in each role.

The client makes the program id. A resent request with an id that is stored already for the same item returns the stored program with `duplicate: true`. The server records nothing new in that case.

An input is outdated when its item has a newer version than the pinned one. A check-in of a new major version marks each program as outdated that pins an older version of the item. The mark applies to a program that pins the item as its source, and to a program that pins it as an input. The Inputs button on the program row lists the inputs and marks the outdated ones with "Newer version".

A release needs acknowledge when the program is outdated, has warnings or has a failed check. The refusal names each cause, such as "the program has 1 failed check". The release dialog lists the failed checks by name.

The inputs record could also serve generated outputs, such as nests or job files. See issue #86.

### CAM project events

A CAM client records each build and each refresh of a CAM project. The client sends the event with the item version it made, its digest and the input versions it pinned. A build adds a `built` event. A refresh adds a `refreshed` event and moves the setup to the new version. The event list is newest first. An event is outdated when its item has a newer version, or when one of its inputs has a newer version. The portal has no CAM project view yet, so the events are read through the API.

## Production & Inspection
- **Production job:** a run of a part revision on a machine with a tool list + program + operator.
- **Inspection:** plan + results (against the part's `properties`/measurements), traceable to a job.

## Proposed schema (new tables, additive migrations)
`machines`, `machine_capabilities`, `tools`, `tool_uses` (machine↔tool), `post_processors`,
`mfg_setups`, `cam_projects`, `nc_programs` (as PDM items/files), `production_jobs`, `inspection_plans`,
`inspection_results`. Reuse the existing item/version/blob model for CAD models, CAM/NC files, and
inspection artifacts (they are all versioned documents); the new tables add the relational domain.

## Phasing
1. Machines + Tool Library (registry data, CRUD + web UI).
2. Mfg setup + CAM project + NC program (versioned files).
3. Production jobs + inspection (link part → job → results).
See `docs/development-roadmap.md` for the ordered backlog.
