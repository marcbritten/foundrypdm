# Laser nesting (Sparrow)

The PDM nests sheet-metal flat patterns onto rectangular stock with the
[Sparrow](https://github.com/JeroenGar/sparrow) engine and exports a
correctly-scaled DXF per sheet for import into the laser's CAM software.

## What this is (and is not)

- **Is:** a nesting *layout* — where each part copy goes on each sheet,
  exported as nominal (un-kerfed) DXF geometry the CAM software can import.
- **Is not:** a generated NC program. Kerf compensation, lead-ins, cut
  sequence, power/speed, and machine-specific output are supplied by the
  laser's CAM software. Do not treat a nest DXF as G-code.

The engine is a pinned upstream commit (see `docs/sparrow-compatibility.md`);
the PDM builds its solver JSON, runs the binary as a bounded subprocess inside
the worker, independently validates the layout, and renders the sheet DXF from
the *original nominal curves* (not the solver's collision polygons).

## Workflow

1. **Prepare flat patterns.** Each part needs a flat-pattern DXF: generated
   from a SolidCraft sheet-metal design (`sheet.flat-pattern` job) or uploaded
   directly (`POST /items/{id}/flat-pattern`). DXF items whose head version is
   itself a `.dxf` appear in the parts picker without a sheet-metal spec.
   Check in the DXF under **Items**, then select it in **New nest → Parts**.
2. **Create the nest.** In the portal, open **Nesting → New nest** (or select
   items under **Items** and choose **Create nest**). The same nest can feed a
   laser or a router. The create panel has:
   - **Sheet information** — length, width, grain direction (along length /
     along width / any), edge margin, and separate horizontal / vertical part
     spacing.
   - **Parts** — one line per part, chosen from checked-in DXFs and sheet-metal parts.
     Each line has a quantity and per-part options: *mirror original* (nest a
     mirror of the geometry, e.g. cutting the opposite face), *flipping
     allowed* (let the solver place mirrored copies), and *grain* (align this
     part's grain with the sheet's). The same part can be added on multiple
     lines with different options.
    - **Layers** — on each line, *what each layer of the part's flat pattern
      is on this nest*: cut through, blind to a depth (router), mark, or
      ignore. Left on *Auto* the layer's name decides, as before; pinning a
      layer overrides the name. See *Layer roles*.

   The parts are pinned to exact CAD versions and their flat-pattern blobs at
   queue time (immutability).
3. **Run.** A `laser.nest` background job nests the parts across one or more
   identical sheets, validates each sheet, and stores per-sheet DXF + SVG
   preview + a manifest.
4. **Review & export.** Open **Nesting** to see runs, previews, and sheet
   counts. Download a single sheet DXF, a sheet preview, or the whole package
   (ZIP of every sheet DXF + preview + a `MANIFEST.txt`, and the run's
   `manifest.json`: settings, parts with their item and version, and every
   placement).

Mixed materials or thicknesses within one run are rejected by default; the
create panel asks whether to nest them in the same run anyway, and a confirmed
run (or a `mixed_ok: true` create body) nests them together, recording the
first part's material and thickness on the run. Grouping into separate runs
is still the recommendation. A source CAD version being superseded flags the
nest **stale** without changing its stored outputs.

## API

| Method & path | Purpose |
| --- | --- |
| `POST /laser-nests/validate` | Preflight: resolve sources, report structured problems (mixed material, missing flat patterns, …) |
| `POST /laser-nests` | Snapshot inputs, create + queue; returns `202` with `nest` + `job` |
| `GET /laser-nests` | List org nests (`?project_id=&limit=`) |
| `GET /laser-nests/{id}` | Nest + parts + sheets + placements (detail) |
| `POST /laser-nests/{id}/cancel` | Cancel a queued/running nest |
| `POST /laser-nests/{id}/rerun` | New linked run from the same source parts |
| `GET /laser-nests/{id}/sheets/{i}/dxf` | Download one sheet's DXF |
| `GET /laser-nests/{id}/sheets/{i}/preview` | One sheet's SVG preview |
| `GET /laser-nests/{id}/package` | ZIP of all sheets (DXF + preview) + `MANIFEST.txt` + `manifest.json` (runs that recorded one) |
| `GET /items/{id}/flat-pattern/layers` | List the part's flat-pattern layers with the role the nest would guess for each — what the create panel's per-line layer picks are prefilled from |

Creation body:

```json
{
  "name": "Bracket batch",
  "project_id": "…", "machine_id": "…",
  "material": "Aluminum 5052-H32", "thickness_mm": 1.5,
  "units": "in", "default_part_unit": "in",
  "stock_width_mm": 48, "stock_height_mm": 96,
  "sheets": [
    { "width_mm": 48, "length_mm": 96, "quantity": 2 },
    { "width_mm": 24, "length_mm": 48, "quantity": null }
  ],
  "edge_margin_mm": 0.4,
  "spacing_x_mm": 0.2, "spacing_y_mm": 0.2,
  "grain_direction": "along_length",
  "seed": 42,
  "parts": [
    { "item_id": "…", "quantity": 8, "grain": "along_length" },
    { "item_id": "…", "quantity": 4, "mirror": true, "allow_mirror": false }
  ]
}
```

(The field names keep the historical `_mm` suffix; with `"units": "in"` the
values are inches and are converted. For a metric shop use `"units": "mm"` and
millimetre values.)

`parts[].quantity` is required. `stock_width_mm` and `stock_height_mm` are
optional. When the request leaves them out, the org's nest default size
applies, or the first sheet in `sheets`. With no size from any of these, the
create fails with HTTP 422. The other values default as described under
Defaults. `"mixed_ok": true` admits parts that do not all share the same
material or thickness into one run. Per-part overrides: `file_version_id`,
`layers_mark`, `layer_roles`, `unit`, `mirror`, `allow_mirror`, `grain`,
`step_angle`, `priority`, `label`, `use_bounding_box`, `common_edge`,
`min_qty`, `filler_qty`, `filler`. The same `item_id` may appear on multiple part lines
with different options. `layer_roles` pins what each layer of the part's
flat pattern does on the nest (see *Layer roles* below); omit it (or send an
empty array) and the name-based detection applies, as before.

**Multiple sheet sizes.** `sheets` (all dimensions in `units`) lists
sheet-size definitions the worker works through *in order*: it fills each size
up to its `quantity` (`null` = as many as needed) and moves on to the next
until every part line is placed. A part that does not fit one size is carried
to the later, larger sizes. `stock_width_mm`/`stock_height_mm` record the
primary (first) sheet. When the request leaves them out, the first sheet fills
them. Omitting `sheets` keeps the legacy single-size run.

**Defaults.** `GET /settings/nest-defaults` returns the org's saved
create-panel defaults (sheet size, units, margins, spacing, grain, corner,
guillotine, labels, nest-in-cut-outs, part source unit) and `PUT` (admin)
saves them; a blank
field keeps the panel's built-in default. `GET
/items/{id}/flat-pattern/preview` returns an SVG of a part's flat pattern for
the picker thumbnails.

`POST /laser-nests` uses the org's saved default for every choice that the
request leaves out. Each choice takes the first value that is set, in this
order:

1. Sheet size: the request's `stock_width_mm` or `stock_height_mm`, then the
   first entry of `sheets`, then the org's `width` and `length`.
2. Grain: the request's `grain_direction`, then the org's `grainDirection`,
   then `along_length`.
3. Nesting corner: the request's `nesting_corner`, then the org's
   `nestingCorner`, then `lower_left`.
4. Guillotine: the request's `guillotine`, then the org's `guillotine`, then
   false.
5. Part labels: the request's `add_part_labels`, then the org's
   `addPartLabels`, then false.
6. Part unit: the request's `default_part_unit`, then the org's `partUnit`,
   then mm.
7. Margin and spacing: the request's `edge_margin_mm`, `spacing_x_mm`,
   `spacing_y_mm` or `part_gap_mm`, then the org's `margin`, `spacingX` and
   `spacingY`, then 10 mm and 5 mm.

A blank text value counts as not set. An org sheet size, margin or spacing
below 0 makes the create fail when the create uses that value. An org sheet
size must be above 0. The error message names the setting.

The create answer has one `sources` object. It has ten keys: `margin`,
`spacing_x`, `spacing_y`, `sheet_width`, `sheet_height`, `grain`, `corner`,
`guillotine`, `labels` and `part_unit`. Each value is `request`,
`org nest defaults` or `server default`. With `sheets` sent, `sheet_width` and
`sheet_height` say `request`. Example, when the request sends the sheet width
and the guillotine choice:

```json
"sources": {
  "margin": "org nest defaults",
  "spacing_x": "org nest defaults",
  "spacing_y": "org nest defaults",
  "sheet_width": "request",
  "sheet_height": "org nest defaults",
  "grain": "org nest defaults",
  "corner": "server default",
  "guillotine": "request",
  "labels": "server default",
  "part_unit": "server default"
}
```

### Spacing, grain, and mirrors

- **Spacing** is directional: `spacing_x_mm` (horizontal) and `spacing_y_mm`
  (vertical). The solver enforces them exactly by dilating each part's outline
  by the spacing box before packing, so parts sit at least `spacing_x` apart in
  x when their y-ranges overlap, and at least `spacing_y` apart in y when their
  x-ranges overlap. An axis the request leaves out falls back to `part_gap_mm`
  (legacy uniform), then to the org's nest default for that axis (`spacingX` or
  `spacingY`), then to 5 mm. If both chosen spacings are 0 and the request has
  no `part_gap_mm`, the run stores `part_gap_mm` 0, so the worker uses 0 too.
- **Grain.** `grain_direction` sets the sheet's grain (along the stock *length*
  — the vertical axis — or the *width*). Each part's `grain` says whether that
  part's grain should run along or across its own long axis. When both are set,
  the allowed rotations are restricted so the part's long axis stays parallel to
  the sheet grain (e.g. sheet grain along length + part grain along length ⇒ the
  part may only rotate 90°/270° so its long axis runs down the sheet). `"any"`
  on either side lifts the restriction. An explicit `allowed_rotations` array
  always wins.
- **Mirrors.** The portal presents a three-way **Mirror** control per part:
  *Original Only* (the default), *Both*, *Mirror Only*. Under the hood *Mirror
  Only* sets `mirror: true` (nest a mirror image of the original geometry —
  useful when cutting the opposite face of a part) and *Both* sets
  `allow_mirror: true` (let the solver place flipped copies). `allow_mirror`
  defaults to false in the API too: a flipped copy is cut with the sheet's
  bottom face up, which is wrong for sheet with one good face (brushed,
  coated, film-protected). The same part can be cut in its
  original and mirrored orientations on the same sheet.

### Sheet & part options

The create panel mirrors a professional nesting tool (Sheets | Parts tabs).
Beyond stock, spacing, grain, and mirrors:

- **Sheet**: *nesting corner* (which corner the fill starts from — the layout is
  moved to that corner without mirroring any part: see below), *origin X/Y*
  (offset of the nesting origin),
  *sheet-sheet distance* (reference gap between sheets), *guillotine cut*
  (request a guillotine-cuttable layout), *automatic sheet origins*, *fill
  direction*, and *create as many sheets as needed*.
- **Per part**: *step angle* (rotation increment: 90°/45°/30°/180° — combined
  with grain), *priority* (nesting order, lower first), *label* (drawn when
  *add part labels* is on), *use bounding box* (nest by the part's bounding box
  instead of its outline), *filler part* and *extra filler copies* (see below), *common edge*,
  and *minimum qty*.
- **All parts**: *add part labels* (draw P# / the part label on the sheet DXF +
  preview), *optimized pairs*, *fill all sheets*, and *nest in cut-outs*.

Grain, spacing, mirrors, step angle, priority, bounding-box, origin, nesting
corner, nest-in-cut-outs and the filler options are enforced by the engine. Guillotine, common
edge, fill direction, fill-all-sheets, optimized pairs, minimum qty,
sheet-sheet distance, and automatic sheet origins are stored on the run and
surfaced in the manifest and preview (the layout preferences are recorded even
where the engine treats them as advisory).

**Nesting corner and mirroring.** The solver always fills from the lower-left.
Upper-right is reached by turning the whole layout 180°. Lower-right and
upper-left need a reflection of the layout, and a reflection on its own would
mirror every part, whatever its line's mirror setting. For those two corners
the solver is given each part's mirror image instead, so the layout reflection
turns every copy back to how it was drawn: a line set to *Original Only* stays
unmirrored at every corner. A copy the solver flipped (a line set to *Both*) is
still flipped. The solver is also given the rotations that the corner turns
back into the line's allowed ones, so a corner never turns a part to an angle
its line (or `allowed_rotations`) doesn't allow: an upper-right fill with
`allowed_rotations: [0]` still cuts every part at 0°, not 180°.

**The layout sits in the corner on both axes.** Sparrow shortens the strip
lengthwise only and leaves the layout's height in the strip open, so a layout
can start at the chosen corner's side but float between its top and bottom
edges, leaving the off-cut in two pieces. After each solve the whole layout is
moved down the strip until its lowest part has the solver's own edge
clearance, the same gap it leaves at the fill side, so the parts sit in the
chosen corner (`batch::snap_down`). The move is the same for every part, so
the spacing between them is unchanged. The sheet is validated afterwards; if
the moved layout failed, the solver's own would be kept.

**Nest in cut-outs (optional, off by default).** When *nest in cut-outs* is
on, after the solver places each sheet the engine seats remaining demand
copies inside open cut-outs so the run can finish on fewer sheets. It also
moves copies already on the new sheet into available cut-outs to free open
stock. Each seated copy counts once toward demand. Only through cut-outs are
seats. A blind router pocket
(`DEPTH_*` layer) leaves material beneath it, so a copy cannot sit in it.
Seating respects the line's own options: the copy is tried at the line's
allowed rotations (and mirrored, if the line allows), and a line that nests by
bounding box is seated by its outer box. A seated copy keeps the full part
spacing from the cut-out wall and from every other part on the sheet; the
host's outer outline does not have to keep that spacing, because the host's
flange can legitimately overhang into its own cut-out. Seats are chosen
smallest-hole-first (best fit), newest sheet first, and a copy that does not
fit any hole stays in the queue for the next sheet. Seated placements are
recorded with their host — the host part, copy, and hole index — in the
database and in the manifest (`nested_in` on the placement,
`nest_in_cutouts` on the run).

**Filler parts.** Tick *Filler part* on a part line (`"filler": true`) and its copies are no
longer demand: they only take the space that the other parts leave. `quantity` is then the most
copies to place. A normal line can also have *extra filler copies* (`filler_qty`) on top of its
quantity. After every normal copy has its place, `pdm_nesting::filler` adds the filler copies:

- The through cut-outs of all sheets fill first, smallest first. This does not need *nest in
  cut-outs*, which is for the normal copies. A blind router pocket takes no filler.
- Then the open stock fills, starting at the nesting corner. The gaps between the parts fill before
  the off-cut, but the off-cut is used too when there are copies left. To keep the off-cut, set a
  lower quantity.
- A filler copy keeps the part spacing, the sheet margin and the line's rotations, grain and mirror
  setting. It also keeps clear of the mounting holes, which are placed before the filler copies.
- Filler copies never add a sheet and never move a part. A copy that fits nowhere is left out, and
  the nest still completes. The fill stops after 60 seconds.
- A nest needs at least one part that is not a filler part (HTTP 422 without one).

The nest shows how many copies were placed. The copies of a line with `filler_qty` that have a
`copy_index` of `quantity` or more are its filler copies.

### Units (inches → millimetres)

Everything is stored and nested internally in millimetres; the exported sheet
DXF is always millimetres (`$INSUNITS = 4`), which is what the laser expects.
Two independent unit concerns are handled:

- **Stock / margin / gap input unit.** Set `"units": "in"` (or `"mm"`, the
  default) and the `stock_width_mm`, `stock_height_mm`, `edge_margin_mm`, and
  `part_gap_mm` values are interpreted in that unit and converted to mm.
  Example: `"units": "in", "stock_width_mm": 48, "stock_height_mm": 96` nests
  on a 48×96 in (1219×2438 mm) sheet. A sheet size, margin or spacing that the
  request leaves out comes from the org's nest defaults (see Defaults), in the
  org's `units`. The org's `units` never change how the request's own lengths
  are read. If the org has no margin or spacing, the margin is 10 mm and the
  spacing is 5 mm.
- **Part source unit.** Each part's DXF is converted to mm using this
  precedence: a per-part `unit` override → the file's `$INSUNITS` → the nest's
  `default_part_unit` → millimetres. So an inch drawing that declares
  `$INSUNITS = 10` is converted automatically with no configuration; an
  inch drawing that declares no units should set `"default_part_unit": "in"`
  (or a per-part `"unit": "in"`). Generated flat patterns are recorded as mm.

The portal's **New nest** panel exposes the stock unit, part source unit,
grain directions, and directional spacing directly.

## Parts that SolidCraft rebuilt differently

SolidCraft can rebuild a design with another body shape than the one saved in it. The flat
pattern of that design then has the rebuilt shape. The PDM warns about these parts. It never
refuses a nest for them.

These answers carry `rebuilt_parts`, one entry per part whose flat pattern has a changed body:

- `POST /laser-nests/validate` and `POST /laser-nests` (202): the parts of the request.
- `POST /laser-nests/{id}/rerun`: the parts of the new run.
- `GET /laser-nests/{id}`: `detail.rebuilt_parts`.
- `GET /laser-nests`: each nest has its own `rebuilt_parts`.

Validate and the nest detail also give each entry of `parts` two arrays. `rebuilt_differently`
holds all of SolidCraft's texts. `rebuilt_bodies` holds the texts about a changed body. Both are
empty when SolidCraft wrote none.

One `rebuilt_parts` entry has this shape:

```json
{
  "item_id": "…",
  "file_version_id": "…",
  "part_number": "…",
  "rebuilt_differently": ["…"],
  "rebuilt_bodies": ["…"]
}
```

The PDM matches the texts to a part with three values: the item, the source version and the DXF
sha. It reads the newest generated flat-pattern output that matches all three. A hand-attached
DXF has no texts, so it does not hide them. After the user saves the
design in the current version of SolidCraft, checks it in and makes the flat pattern again, the
new version has no warning, also when its DXF has the same bytes. A nest that pinned the old
version keeps its warning. A text about a sketch only is not in `rebuilt_bodies`, so it does not
make an entry. A design with no saved bodies gives no texts, because SolidCraft has nothing to
compare with. A flat pattern made before the server read SolidCraft's texts has none until
someone makes it again.

A router NC program records its nest sheet in `router_sheet` (`nest_id`, `sheet_index`,
`source_versions`). A client finds the rebuilt parts of a program from the nest detail.

## Stock mapping

Given stock `W × H`, edge margin `M`, and directional part spacing
`gx` (x) / `gy` (y) (all nominal mm):

```
S        = 2·chord_tol + ε     (isotropic epsilon covering arc chord error)
outline  = part tessellation ⊕ box(gx, gy)   (each part's collision outline)
offset   = (M - S - gx/2, M - S - gy/2)
strip_height = H - 2·offset.y
```

Each part's collision outline is its nominal tessellation dilated by the
spacing box, so the solver enforces `gx` of horizontal clearance and `gy` of
vertical clearance directly (a part may sit diagonally closer, which is normal
for x/y spacing). The solver (a strip-packing engine) is constrained to a
fixed-height strip and minimizes its width; the PDM independently validates that
the solved width and every nominal part lie within `[M, W-M] × [M, H-M]` and
that directional spacing is respected (with a hard ring-distance check for parts
nested inside each other's concavities). It refuses a layout from the solver with
one part inside the outer outline of another, also when that part lies in a cut-out.
*Nest in cut-outs* seats parts in cut-outs after this validation, with its own
check. The least distance that the spacing check proves
between any two parts leads each sheet DXF as a comment (group 999, which DXF
readers skip): `999` / `FoundryPDM nest: part_gap_mm=6.249 (...)`. It is the
spacing less 0.001 mm and twice the curve tolerance (a curve may bulge up to
`chord_tol` past the straight segments the check measures), rounded down to
0.001 mm, so CAM downstream can check a tool against it: on a router, a
cut-out bit wider than the gap cuts into the next part. A layout stored before
this change writes no record. Multiple identical sheets are produced
by splitting demand into per-sheet batches under one wall-clock budget; a run
that cannot place all demand reports the unplaced copies rather than silently
dropping them.

The solver sometimes returns a layout in which parts are too close or overlap.
The validation refuses it. The same parts are then solved again, with another
seed and with the solver's early stop (`-x`). After the last try the server goes
on with fewer parts on the sheet. The extra tries of a sheet size have time of
their own: no new one starts after a quarter of `time_budget_sec`. The log names
each refused layout, and the manifest gives `solver_tries` for each sheet.

## Configuration

| Env var | Default | Meaning |
| --- | --- | --- |
| `PDM_SPARROW_CLI` | `/usr/local/bin/sparrow` | Path to the pinned `sparrow` binary. If absent, `laser.nest` jobs fail explicitly (no fake layouts). |
| `PDM_ROUTER_LAYERS` | off | `1` (or `true`): router layers, see below. |
| `PDM_NEST_EXTRA_TRIES` | `2` | How many more times the same parts are solved when a layout is refused because parts are too close or overlap. At most 10. `0` turns the extra tries off. |

Per-run limits come from the nest record: `time_budget_sec` (whole batch),
`attempt_limit_sec` (one solver attempt), `max_sheets`, `chord_tol_mm`,
`join_tol_mm`, and `allowed_rotations`.

## Router layers (optional)

For a CNC router, which cuts some features only part-way into the sheet, the
worker can keep each contour's depth in the sheet DXF. With
`PDM_ROUTER_LAYERS=1`, a flat pattern generated by `sheet.flat-pattern` is put
on router layers (`pdm_nesting::cnc_layers`), with every depth taken from the
SolidCraft model:

| SolidCraft layer | Router layer | Meaning |
| --- | --- | --- |
| `OUTLINE` | `OUTLINE` | the part's outer contour, cut through |
| `CUT` | `THROUGH` | an inner contour cut all the way through |
| `POCKET_TOP_Z<z0>_TO_<z1>_MM` | `DEPTH_<z1−z0>` | a blind feature open on the top face, this deep (mm) |

A pocket open on the bottom face or inside the material (`POCKET_BOTTOM_…`,
`POCKET_INTERNAL_…`) cannot be cut from the top in one setup, so the job fails
and names the layer; so does a flat pattern that already uses a router layer
name for something else. Other layers (bend lines, `TEXT`, `ETCH`,
`PERFORATION`) are left as they are. Uploaded flat patterns are not renamed.

An admin can also turn router layers on for the organization. Open the
Nesting defaults card on the Settings page and tick Router layers. The
setting is stored as `routerLayers` in the nest defaults. `PDM_ROUTER_LAYERS=1`
turns router layers on for every organization. Off is the default.

The nest then keeps each contour's own layer through to the sheet DXF
(`part::assemble_keeping_layers`; `STOCK` is the sheet border), and chains loose
edges layer by layer. A blind feature leaves material under it, so it doesn't
come off the part's area. A part with a `DEPTH_*` contour is never placed
mirrored, and a *Mirror Only* line for it is refused, because its pockets would
end up in the bottom face.

Off (the default), nothing changes: generated flat patterns keep SolidCraft's
layers, and every cut contour on a sheet is named after the part's first cut
layer.

## Layer roles

What a layer *does* on a nest — cut through, blind at a depth, mark, or
ignore — used to be read from the layer's name: `BEND*`/`ETCH*`/`MARK*`/
`PERF*` and the like become marks, `DEPTH_<mm>` becomes a blind cut, and
everything else is a through cut. A part can pin its layers instead, per part
line:

```json
"parts": [
  {
    "item_id": "…", "quantity": 8,
    "layer_roles": [
      { "layer": "POCKET", "role": "blind", "depth_mm": 4.0 },
      { "layer": "BEND_UP", "role": "cut" },
      { "layer": "REF", "role": "ignore" }
    ]
  }
]
```

`role` is `cut` (through), `blind` (a router cut to `depth_mm`, millimetres,
that leaves material under it), `mark` (bend/etch lines that follow the part
but are not cut) or `ignore` (the layer's geometry is left out of the nest
entirely). A `blind` role without a positive `depth_mm` is a 422, as is a
role name outside that set, a blank layer, or the same layer twice
(case-insensitively). The roles are recorded on the part line in the database,
echoed by the detail, and written to the manifest (`layer_roles`, with
`resolved_blind_layers` next to it so a downloaded manifest names the layers
that ended up blind). The nest treats a blind contour exactly as a cut
contour — material is kept under it, so it is not a hole in the part's area,
and a part with a blind feature is never placed mirrored — and `depth_mm`
carries through to the manifest for downstream CAM.

A named layer in the plan is authoritative: its role wins over the name, and
a `blind` entry's depth is taken from the plan, not from the name. Layers the
plan does not name fall back to the name-based detection exactly as before,
so an all-`cut`/no-plan line behaves identically to legacy runs.

For the panel: `GET /items/{id}/flat-pattern/layers` returns each layer of
the item's flat pattern and the role the nest would guess
(`{ item_id, layers: [ { layer, auto, depth_mm } ] }`, `auto` ∈
`cut`/`blind`/`mark`), using the same heuristics the worker uses; the panel's
role pick is prefilled from `auto` and a blind pick from `depth_mm`.

## Pinned engine

Commit `b8ef03312b7a195895f6c5332c6674dd78420ede` (sparrow 0.3.0, jagua-rs
2.0.0). Built with:

```
cargo build --release -p sparrow-cli --bin sparrow --features only_final_svg
```

The Docker images build and bundle it in the `builder` stage; the runtime
invokes it offline. See `docs/sparrow-compatibility.md` for the verified I/O
contract and `docs/sparrow-laser-implementation-plan.md` for the full design.

## Tests

- `crates/pdm-nesting` — unit tests for DXF parse/write, contour assembly,
  transforms, solver I/O, sheet validation, and batching.
- `crates/pdm-nesting/tests/e2e_sparrow.rs` — runs the *real* pinned binary
  (set `SPARROW_BIN`) and asserts feasibility, quantity, and nominal dimension
  preservation.
- `crates/pdm-nesting/tests/e2e_router_layers.rs` — a SolidCraft flat panel
  (`tests/fixtures/solidcraft-flat-panel.dxf`) through router layers; with
  `SPARROW_BIN`, also the real Sparrow and the sheet DXF, asserting that
  `OUTLINE`, `THROUGH` and `DEPTH_<mm>` survive and the panel is never mirrored.
- `apps/pdm-server/tests/e2e_laser_nests.rs` (live, `PDM_E2E=1`) — mixed
  materials/thicknesses preflight + confirm, and layer roles: the flat
  pattern's layers listed with their guessed role, a plan pinned on a part
  line, an all-auto line storing no plan, and malformed plans refused.
- The live PDM API + worker exercise the full create → nest → export path.
- `apps/pdm-server/tests/e2e_item_outputs.rs` (live, `PDM_E2E=1`):
  `e2e_item_outputs_rebuilt_design_warns_on_outputs_and_nests`: with the fake CLI
  (`tests/fixtures/fake-outputs-cli.sh`), the rebuilt texts on the outputs, on validate, create,
  the detail and the list, and no warning after the repair with a DXF of the same bytes.
- `crates/pdm-worker`: `live_flat_pattern_of_a_design_that_solidcraft_rebuilt` runs the flat
  pattern job with a real `solidcraft-cli`. Set `PDM_LIVE_SOLIDCRAFT_CLI`, a design that an older
  SolidCraft saved as `PDM_TEST_SC_REBUILT_SHEET_DESIGN`, `PDM_LIVE_REBUILT_EXPECT` (`rebuilt` or
  `same`) and `PDM_TEST_DATABASE_URL`.
