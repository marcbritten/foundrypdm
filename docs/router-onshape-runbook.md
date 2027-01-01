# Router runbook: Onshape parts to posted CamCraft programs

End-to-end run of a real Onshape part through a nest to posted CamCraft
programs. This is the setup card 132 ("Run real Onshape parts through a nest
to posted CamCraft programs") asks to write down so another shop can repeat
it. The chain it exercises: Onshape send (router) → SolidCraft conversion →
flat-pattern DXF with router layers → nest → `cam.sheet` job → three
CamCraft programs (mounting holes, inside cuts, outside cuts) → setup sheet.

## Status (2026-12-31)

Verified against a disposable local server with a fake Onshape server, the
real SolidCraft CLI (v0.79.0) and the real pinned sparrow (b8ef033):
`e2e_onshape_router` passes — router send, flat-pattern DXF with
`OUTLINE`/`THROUGH`/`DEPTH_6.35`, regeneration, two nests (single part and
mixed with a SolidCraft panel), and a re-send marking the nest stale. The
mounting-hole clear bug found during this verification is fixed (see
"Mounting-hole values" below).

Not yet run: a real Onshape document, a CAM PC with CamCraft, and a cut
sheet. Those need the inputs in "Needed first".

## Needed first

- **Onshape API keys that can read the test document**, and the document /
  workspace / element identifiers of a simple flat test panel. The keys go
  in Settings › Onshape (`PUT /settings/onshape`, admin). Do not reuse a
  production part for the first run.
- **A CAM PC** with CamCraft and the PDM agent running as a `[runner]`
  pool: `cam_jobs_dir`, `shop_dir`, `program_extension`, and a sheet
  template naming the machine, post and tools. The agent's own setup is in
  `apps/pdm-agent/README.md` ("CAM runner").
- **The shop's own values** for work zero, through allowance, hold and
  `hold.screw`. These come from the sheet template and the shop settings;
  they are not defaults the PDM invents.
- **Mounting-hole values for the organization** (see below).

Test parts for the full run: at least one part with through holes and a
blind pocket, one plain part with no inside cuts, one with a curved
outline, and one that is not modelled flat. The first run is steps 1–5
below with a simple flat panel only.

## Setup

1. **SolidCraft CLI on.** A router send is refused unless the CLI is
   configured and enabled: host admin enables it in Settings › System
   (`PUT /settings/tools/cad-cli`, `{ "enabled": true }`). The worker also
   needs `PDM_SOLVECRAFT_CLI` set to the CLI binary and
   `PDM_SPARROW_CLI` set to the pinned sparrow binary; without either, the
   flat-pattern and nest jobs fail with the refusal naming the missing
   tool. `PDM_DUTCHMAN_CLI` is not needed for router STEP sends: router
   STEP conversions restate through the SolidCraft CLI, not Dutchman.
2. **Onshape keys** in Settings › Onshape (admin).
3. **Mounting-hole values** in Settings › Nesting defaults
   (`PUT /settings/nest-defaults`, admin). The table is
   `mountHoles`: `holeDiameter`, `screwHeadDiameter`,
   `outsideToolDiameter`, `safetyMargin`, `edgeMargin`, `targetSpacing`,
   `minHoles`, `maxHoles` — all mm / counts, no hidden defaults. A nest
   with no complete table places no mounting holes and says so. An
   explicit `mountHoles: null` clears the saved values; omitting the field
   keeps them. (Before the 2026-12-31 fix, `null` was read as an omission
   and clearing silently did nothing; the handler now keys off the raw
   request body. Regression test:
   `apps/pdm-server/tests/e2e_nest_defaults_mount_holes.rs`.)
4. **Thickness / material.** A router flat pattern records the recognized
   thickness on the sheet-metal spec only when empty; an Onshape material
   is recorded the same way. A router nest with no thickness anywhere is
   refused at creation. For a first run, entering the thickness by hand
   (`POST /items/{id}/sheet-metal` with `material` and `thickness_mm`)
   is the sanctioned fallback.
5. **CAM runner online.** The runner reports its pool and sheet-template
   tools; the Build router programs dialog offers pools and tools from
   those reports and warns when no runner is online for the chosen pool.
   A runner that never reports cannot be used.

## Run

1. **Send the part from Onshape** with the Router part flag
   (`POST /integrations/onshape/send`, `router: true`, format forced to
   STEP). The response must say `flat_pattern_queued: true`.
2. **Check the DXF against the model.** Download the flat pattern
   (`GET /items/{id}/flat-pattern`). It must carry `OUTLINE`, `THROUGH`
   and `DEPTH_<mm>` layers, with pocket depths matching the model
   (a pocket's `DEPTH_<mm>` is how deep it goes from the top face, e.g. a
   pocket that leaves 12.65 mm of a 19 mm panel is `DEPTH_6.35`). No `POCKET_*`
   SolidCraft layer may survive. Refuse the run if size, layers or depths
   do not match.
3. **Nest it.** Create the nest (`POST /laser-nests`) with the part and
   stock dimensions. A completed sheet DXF keeps the router layers and
   adds `MOUNT` when mounting-hole values are set. A mixed-material nest
   needs the `mixed_ok` confirmation.
4. **Build router programs.** On the completed nest sheet, Build router
   programs queues a `cam.sheet` job. Pick the runner pool and the
   mounting, inside and outside tools from the lists (they come from the
   runner's report); the dialog refuses an outside tool wider than the
   `outsideToolDiameter` the nest placed its mounting holes for and asks for the CamCraft material when the nest's
   material has no match. The runner posts up to three programs in run
   order — mounting holes, inside cuts, outside cuts — and the nest page
   lists the NC downloads alongside the Markdown setup sheet. A stage
   with no contours is skipped and the programs renumber.
5. **Check each program in CamCraft** before running: stock, work zero,
   depths, tool order and hold-down. The setup sheet's hold-down check
   says whether each part can be screwed down through its inside cuts;
   a part reported as screwed down only through a ring cut or a loose
   middle piece is a bug, not a pass.
6. **Compare the setup sheet with the programs.** Every contour in the
   sheet must appear once, in the right stage, at the right depth.
7. **Staleness check.** Change the part in Onshape, send it again, and
   confirm the old nest is marked stale in the item's where-used list.
8. **Air cut, then cut one sheet and measure.** Measure the parts
   against the model within the shop's tolerance. Record the result.

## What to record

- Each problem found gets its own card, with the step that found it.
- The shop values used (mounting holes, work zero, through allowance,
  hold) stay in the shop's own settings; this runbook records only that
  they were set, never their numbers.
- A successful full run updates the "Status" section above with the
  date, the test document's identifier class (not its contents), and
  the measured deviation.
