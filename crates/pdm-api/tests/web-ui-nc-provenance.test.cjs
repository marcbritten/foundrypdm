// Provenance checks for the web portal's Manufacturing page: each NC program row shows its
// generator, its version and the warning count, the Inputs button shows for every signed-in
// user, and the inputs list escapes the text and marks the outdated inputs.
// Run with: node --test crates/pdm-api/tests/web-ui-nc-provenance.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

function loadFunctions(names, globals){
  const context = vm.createContext(globals);
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing function " + name);
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    vm.runInContext(app.slice(start, end < 0 ? app.length : start + end), context);
  }
  return context;
}
const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);
const fmtTime = () => "just now";

const ctx = loadFunctions(["ncFileButtons", "ncProvenanceHTML", "ncFailedChecksHTML", "ncInputsHTML"], { esc, fmtTime });

test("the row shows the generator, its version and the warning count", () => {
  const html = ctx.ncProvenanceHTML({
    generator: "CamCraft",
    generator_version: "0.30.0",
    warnings: ["tool 3 is not in the library", "a pocket is too deep"],
  });
  assert.match(html, /CamCraft 0\.30\.0/);
  assert.match(html, /2 warnings/);
});

test("one warning is written in the singular", () => {
  assert.match(ctx.ncProvenanceHTML({ generator: "X", warnings: ["one"] }), /1 warning</);
});

test("the row adds nothing when the program has no generator and no warnings", () => {
  assert.equal(ctx.ncProvenanceHTML({ generator: null, warnings: [] }), "");
  assert.equal(ctx.ncProvenanceHTML({}), "");
});

test("the generator text is escaped", () => {
  const html = ctx.ncProvenanceHTML({ generator: "<b>gen</b>", generator_version: "<i>1</i>", warnings: [] });
  assert.doesNotMatch(html, /<b>gen/);
  assert.match(html, /&lt;b&gt;gen&lt;\/b&gt;/);
  assert.match(html, /&lt;i&gt;1&lt;\/i&gt;/);
});

test("the Inputs button shows for a viewer and for an editor", () => {
  const program = { id: "p1", released: false, gcode_sha256: null };
  assert.match(ctx.ncFileButtons(program, false), /data-nci='p1'>Inputs</);
  assert.match(ctx.ncFileButtons(program, true), /data-nci='p1'>Inputs</);
});

test("the inputs list escapes the role and the item name", () => {
  const html = ctx.ncInputsHTML([{
    role: "<script>x</script>",
    item_id: "i1",
    version_seq: 2,
    sha256: "0123456789abcdef".repeat(4),
    outdated: false,
  }], () => "<img src=x onerror=alert(1)>");
  assert.doesNotMatch(html, /<script>/);
  assert.doesNotMatch(html, /<img/);
  assert.match(html, /&lt;script&gt;x&lt;\/script&gt;/);
  assert.match(html, /&lt;img src=x onerror=alert\(1\)&gt;/);
});

test("the inputs list marks an outdated input and shows a short digest", () => {
  const html = ctx.ncInputsHTML([
    { role: "post", item_id: "i1", version_seq: 1, sha256: "a".repeat(64), outdated: true },
    { role: "machine", item_id: "i2", version_seq: 3, sha256: "b".repeat(64), outdated: false },
  ], id => "Name " + id);
  assert.match(html, /Newer version/);
  assert.equal((html.match(/Newer version/g) || []).length, 1);
  assert.match(html, /v1<\/td>/);
  assert.match(html, /aaaaaaaaaaaa<\/td>/);
  assert.doesNotMatch(html, /a{13}/);
});

test("the inputs list says when none is recorded", () => {
  assert.match(ctx.ncInputsHTML([], () => ""), /No inputs recorded/);
});
