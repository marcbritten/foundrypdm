// The item's Outputs tab (issue #86): the state pills, the provenance columns
// and the regenerate/download buttons of the recorded generated outputs.
// Run with: node --test crates/pdm-api/tests/web-ui-item-outputs.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8").replace(/\r\n/g, "\n");

function constBlock(name){
  const start = app.indexOf("const " + name + " = ");
  assert(start >= 0, "missing const " + name);
  return app.slice(start, app.indexOf(";\n", start) + 2);
}
function loadFunctions(names, globals, consts){
  const context = vm.createContext(globals || {});
  for (const c of consts || []) vm.runInContext(constBlock(c).replace(/^const /, "var "), context);
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing function " + name);
    const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    const text = app.slice(asyncStart, end < 0 ? app.length : start + end).replace(/^const /gm, "var ");
    vm.runInContext(text, context);
  }
  return context;
}

// A recorded output as GET /items/{id}/outputs returns it.
function output(o){
  return Object.assign({
    id: "o1", kind: "flat_pattern_dxf", kind_label: "Flat pattern (DXF)",
    sha256: "ab12", size_bytes: 2048, source_version_id: "v1", source_version_seq: 3,
    origin: "generated", generator: "solidcraft-cli sheet.export_dxf",
    inputs: { router_layers: false, design_source: "native" },
    state: "current", state_reason: null, pinned_release: null,
    created_at: "2026-12-01T10:00:00Z",
  }, o);
}
function ctx(){
  const c = loadFunctions(
    ["esc", "fmtDate", "bytes", "outputStatePill", "outputInputsText", "outputDownloadName",
      "outputRebuiltHtml", "outputRowHtml", "outputsTableHtml"],
    {},
    ["OUTPUT_KINDS", "OUTPUT_STATES", "REBUILT_WHAT_TO_DO"],
  );
  // fmtTime is relative to now; pin it so the rows are deterministic.
  vm.runInContext("fmtTime = () => '1h ago';", c);
  return c;
}

test("the Outputs tab is in the item detail tabs and the dispatcher", () => {
  assert(app.includes('["outputs", "Outputs"]'), "detailTabs lists Outputs");
  assert(app.includes('t === "outputs"') && app.includes("tabOutputs(box)"),
    "renderDetailTab dispatches to tabOutputs");
  const c = loadFunctions(["detailTabs"], { DETAIL: { data: { versions: [{ id: "v1" }] }, revs: [] } });
  const keys = c.detailTabs().map(t => t[0]);
  assert(keys.includes("outputs"), "outputs tab present");
  assert(keys.indexOf("outputs") > keys.indexOf("revisions") &&
    keys.indexOf("outputs") < keys.indexOf("mfg"), "outputs sits between revisions and sheet metal");
});

test("state pills: current, stale with its reason, tampered, unavailable", () => {
  const c = ctx();
  assert.equal(c.outputStatePill(output({})), "<span class='state current'>Current</span>");
  const stale = c.outputStatePill(output({
    state: "stale",
    state_reason: "generated from v2; v3 is the head version",
  }));
  assert(stale.includes("class='state stale'"), stale);
  assert(stale.includes("Stale"), stale);
  assert(stale.includes("title='generated from v2; v3 is the head version'"), stale);
  const tampered = c.outputStatePill(output({ state: "tampered", state_reason: "changed outside" }));
  assert(tampered.includes("class='state tampered'") && tampered.includes("Modified outside the PDM"), tampered);
  const unavailable = c.outputStatePill(output({ state: "unavailable" }));
  assert(unavailable.includes("class='state unavailable'") && unavailable.includes("Unavailable"), unavailable);
  // An unknown state falls back to its raw name instead of an empty pill.
  assert(c.outputStatePill(output({ state: "weird" })).includes("weird"));
});

test("the inputs cell describes what the generator saw", () => {
  const c = ctx();
  assert.equal(c.outputInputsText(output({})), "router layers off · native design");
  assert.equal(
    c.outputInputsText(output({ inputs: { router_layers: true, design_source: "converted" } })),
    "router layers on · converted design",
  );
  assert.equal(c.outputInputsText(output({ kind: "step", inputs: {} })), "—");
  assert.equal(c.outputInputsText(output({ origin: "uploaded", inputs: {} })), "—");
  assert.equal(c.outputInputsText(output({ inputs: {} })), "—");
});

test("download names follow the part number and the kind", () => {
  const c = ctx();
  assert.equal(c.outputDownloadName("BE-1", "flat_pattern_dxf"), "BE-1-flat.dxf");
  assert.equal(c.outputDownloadName("BE-1", "step"), "BE-1.step");
  assert.equal(c.outputDownloadName("BE-1", "pdf"), "BE-1.pdf");
  assert.equal(c.outputDownloadName("BE-1", "other"), "BE-1.bin");
  // Characters a file name cannot hold are replaced, as on the server.
  assert.equal(c.outputDownloadName("A/B:C", "step"), "A_B_C.step");
});

test("a row shows kind, state, source, generator, inputs, size and actions", () => {
  const c = ctx();
  const row = c.outputRowHtml(output({}), false);
  assert(row.includes("badge dxf"), row);
  assert(row.includes("Flat pattern (DXF)"), row);
  assert(row.includes("v3"), row);
  assert(row.includes("solidcraft-cli sheet.export_dxf"), row);
  assert(row.includes("router layers off · native design"), row);
  assert(row.includes("2.0 KB"), row);
  assert(!row.includes("Regenerate"), "a viewer gets no regenerate button");
  assert(row.includes("data-output-download='o1'"), row);

  const editable = c.outputRowHtml(output({}), true);
  assert(editable.includes("data-output-regen='flat_pattern_dxf'"), editable);

  // A stale row spells out the reason; a pinned release shows its label.
  const stale = c.outputRowHtml(output({
    state: "stale", state_reason: "the router-layers setting changed since this was generated",
    pinned_release: "A",
  }), true);
  assert(stale.includes("the router-layers setting changed since this was generated"), stale);
  assert(stale.includes("class='rev'") && stale.includes(">A</span>"), stale);

  // A hand-attached DXF is labelled, never presented as generated; the
  // regenerate button stays because it queues generation from the 3D model,
  // the supported way back from a hand-attached file.
  const uploaded = c.outputRowHtml(output({ origin: "uploaded", generator: "user upload" }), true);
  assert(uploaded.includes("hand-attached"), uploaded);
  assert(uploaded.includes("data-output-regen='flat_pattern_dxf'"), uploaded);
  assert(uploaded.includes("user upload"), "the recorded generator text shows");

  // The flat pattern the item actually carries is marked in use, so several
  // current rows never leave the reader guessing which one it resolves to.
  const inUse = c.outputRowHtml(output({ in_use: true }), false);
  assert(inUse.includes(">in use</span>"), inUse);
  assert(inUse.includes("title='the current flat pattern of this item'"), inUse);
  assert(!c.outputRowHtml(output({}), false).includes("in use"), "a row without the flag stays plain");
});

test("the table renders every row, or the empty state that says where outputs come from", () => {
  const c = ctx();
  const empty = c.outputsTableHtml([], true);
  assert(empty.includes("No generated outputs yet"), empty);
  assert(empty.includes("Sheet metal tab"), empty);
  const table = c.outputsTableHtml([output({}), output({ id: "o2", kind: "step", source_version_seq: 2 })], false);
  assert(table.includes("<table>"), table);
  assert((table.match(/<tr>/g) || []).length === 3, "head + two rows");
  assert(table.includes("badge cad"), table);
  assert(table.includes("STEP model"), table);
  // The footer explains the rules: never edited in place, releases keep theirs.
  assert(table.includes("never edited in place"), table);
  assert(table.includes("pinned to that release"), table);
  assert(table.includes("in use"), table);
});

// ── flat patterns SolidCraft rebuilt with another shape ──────────────────
const WHAT_TO_DO = "Open the design in the current version of SolidCraft, compare it with the bodies saved in it, and save it. Then check it in and make the flat pattern again.";

test("a body change shows the banner with SolidCraft's texts and the next step", () => {
  const c = ctx();
  const html = c.outputRebuiltHtml(output({
    rebuilt_differently: ["Body 'Plate' has 3 faces less"],
    rebuilt_bodies: ["Body 'Plate' has 3 faces less"],
  }));
  assert.match(html, /^<div class='banner' role='status'>/);
  assert.match(html, /<b>Rebuilt by SolidCraft\.<\/b> SolidCraft rebuilt this design with another shape than the one saved in it, so this flat pattern has the rebuilt shape\. /);
  assert.ok(html.includes("SolidCraft said: Body &#39;Plate&#39; has 3 faces less. "), html);
  assert.ok(html.includes(WHAT_TO_DO), html);
  assert.ok(!html.includes("did not change"), "no sketch line with a body change");
});

test("texts are joined with a bar and stay escaped", () => {
  const c = ctx();
  const html = c.outputRebuiltHtml(output({
    rebuilt_differently: ["<b>x</b>", "Sketch 2 & 3"],
    rebuilt_bodies: ["<b>x</b>"],
  }));
  assert.ok(html.includes("SolidCraft said: &lt;b&gt;x&lt;/b&gt; | Sketch 2 &amp; 3. "), html);
  assert.ok(!html.includes("<b>x</b>"), "no raw server markup");
});

test("a sketch-only text gives the quiet line and no banner", () => {
  const c = ctx();
  const html = c.outputRebuiltHtml(output({
    rebuilt_differently: ["Sketch 'Hole pattern' moved"],
    rebuilt_bodies: [],
  }));
  assert.equal(html, "<div class='dim muted' style='font-size:var(--fs-sm)'>SolidCraft rebuilt sketches of " +
    "this design differently. The bodies did not change. SolidCraft said: Sketch &#39;Hole pattern&#39; moved.</div>");
  assert.ok(!html.includes("banner"));
});

test("no SolidCraft text, or missing keys, give no note and no change to the row", () => {
  const c = ctx();
  assert.equal(c.outputRebuiltHtml(output({ rebuilt_differently: [], rebuilt_bodies: [] })), "");
  assert.equal(c.outputRebuiltHtml(output({})), "", "a server without the keys");
  const plain = c.outputRowHtml(output({}), false);
  assert.ok(!plain.includes("Rebuilt by SolidCraft"), plain);
  assert.equal(c.outputRowHtml(output({ rebuilt_differently: [], rebuilt_bodies: [] }), false), plain);
});

test("a row with a body change shows the banner in its Output cell", () => {
  const c = ctx();
  const row = c.outputRowHtml(output({
    rebuilt_differently: ["Body 'Plate' has 3 faces less"],
    rebuilt_bodies: ["Body 'Plate' has 3 faces less"],
  }), false);
  const cell = row.slice(0, row.indexOf("</td>"));
  assert.ok(cell.includes("role='status'"), "banner sits in the Output cell");
  assert.equal((row.match(/<td/g) || []).length, 8, "row keeps its eight cells");
});

test("the Outputs footer says what the Rebuilt by SolidCraft mark means", () => {
  const c = ctx();
  const table = c.outputsTableHtml([output({ rebuilt_differently: ["x"], rebuilt_bodies: ["x"] })], false);
  assert.ok(table.includes("A flat pattern marked “Rebuilt by SolidCraft” has the shape that this version of SolidCraft rebuilt, not the shape saved in the design."), table);
});
