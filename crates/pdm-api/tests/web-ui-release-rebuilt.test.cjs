// The release dialog's warning for a flat pattern that SolidCraft rebuilt with another shape.
// Run with: node --test crates/pdm-api/tests/web-ui-release-rebuilt.test.cjs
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

const c = loadFunctions(["esc", "releaseRebuiltHTML"], {}, ["REBUILT_WHAT_TO_DO"]);
const v3 = { id: "v3id", seq: 3 };
const generated = (extra) => Object.assign({ kind: "flat_pattern_dxf", origin: "generated", source_version_id: "v3id" }, extra);

test("a generated flat pattern with texts gives the warning", () => {
  const html = c.releaseRebuiltHTML([generated({
    rebuilt_differently: ["Panel moved", "Sketch1 moved"], rebuilt_bodies: ["Panel moved"] })], v3);
  assert(html.startsWith("<div class='modal-note' style='margin-bottom:10px;color:var(--warn)'><b>Rebuilt by SolidCraft.</b>"));
  assert(html.includes("so the flat pattern of v3 has the rebuilt shape."));
  assert(html.includes("If this release makes a PDF of a drawing, the PDF shows the shape that was saved."));
  assert(html.includes("SolidCraft said: Panel moved | Sketch1 moved. "));
  assert(html.endsWith(c.REBUILT_WHAT_TO_DO + "</div>"));
});

test("the texts are escaped", () => {
  const html = c.releaseRebuiltHTML([generated({
    rebuilt_differently: ["<b>x</b> & y"], rebuilt_bodies: ["<b>x</b> & y"] })], v3);
  assert(html.includes("&lt;b&gt;x&lt;/b&gt; &amp; y"));
  assert(!html.includes("<b>x</b>"));
});

test("a newer hand-attached DXF does not hide the generated flat pattern", () => {
  const html = c.releaseRebuiltHTML([
    { kind: "flat_pattern_dxf", origin: "uploaded", source_version_id: "v3id" },
    generated({ rebuilt_differently: ["Panel moved"], rebuilt_bodies: ["Panel moved"] }),
  ], v3);
  assert(html.includes("so the flat pattern of v3 has the rebuilt shape."));
});

test("the newest generated flat pattern decides", () => {
  const html = c.releaseRebuiltHTML([
    generated({ rebuilt_differently: [], rebuilt_bodies: [] }),
    generated({ rebuilt_differently: ["Panel moved"], rebuilt_bodies: ["Panel moved"] }),
  ], v3);
  assert.equal(html, "");
});

test("a generated flat pattern of another version gives no warning", () => {
  const html = c.releaseRebuiltHTML([generated({
    source_version_id: "v2id", rebuilt_differently: ["Panel moved"], rebuilt_bodies: ["Panel moved"] })], v3);
  assert.equal(html, "");
});

test("texts about sketches only give no warning", () => {
  const html = c.releaseRebuiltHTML([generated({
    rebuilt_differently: ["Sketch1 moved"], rebuilt_bodies: [] })], v3);
  assert.equal(html, "");
});

test("an older server, an empty list, missing outputs and a null version give no warning", () => {
  assert.equal(c.releaseRebuiltHTML([generated({})], v3), "");
  assert.equal(c.releaseRebuiltHTML([], v3), "");
  assert.equal(c.releaseRebuiltHTML(undefined, v3), "");
  assert.equal(c.releaseRebuiltHTML([{ kind: "flat_pattern_dxf", origin: "generated", source_version_id: null,
    rebuilt_differently: ["Panel moved"], rebuilt_bodies: ["Panel moved"] }], null), "");
});

test("the release dialog reads the outputs and puts the warning after the required properties", () => {
  const start = app.indexOf("async function releaseItemNow(){");
  assert(start >= 0, "missing releaseItemNow");
  const rest = app.slice(start + 1);
  const end = rest.search(/\n(?:async )?function /);
  const source = app.slice(start, end < 0 ? app.length : start + 1 + end);
  assert(source.includes('api("GET", "/items/" + id + "/outputs").catch(() => null)'));
  assert(source.includes("reqWarn + rebuiltWarn + docsNote"));
});
