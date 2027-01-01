// Unresolved references checks for the web portal: a version shows how many files it uses that
// the PDM does not hold, and the release dialog warns about them, with the first names.
// Run with: node --test crates/pdm-api/tests/web-ui-unresolved-references.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const routes = fs.readFileSync(path.join(__dirname, "../src/routes.rs"), "utf8");
const migrate = fs.readFileSync(path.join(__dirname, "../../pdm-db/src/migrate.rs"), "utf8");

function loadFunctions(names, globals){
  const context = vm.createContext(globals);
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing function " + name);
    const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    vm.runInContext(app.slice(asyncStart, end < 0 ? app.length : start + end), context);
  }
  return context;
}
const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);

test("a version shows its unresolved count in words, and nothing for none", () => {
  const h = loadFunctions(["unresolvedReferencesText"], {});
  assert.equal(h.unresolvedReferencesText(0), "");
  assert.equal(h.unresolvedReferencesText(1), "1 unresolved reference");
  assert.equal(h.unresolvedReferencesText(3), "3 unresolved references");
});

test("the version list shows the unresolved count next to the item count", () => {
  assert.match(app, /\(vv\.unresolved_references \? " <span class='dim' style='white-space:nowrap'>" \+ unresolvedReferencesText\(vv\.unresolved_references\) \+ "<\/span>" : ""\)/);
});

test("the release warning is empty for a version with no unresolved references, and makes no request", async () => {
  const calls = [];
  const h = loadFunctions(["unresolvedWarningHTML"], { esc, api: async (...a) => { calls.push(a); return {}; } });
  assert.equal(await h.unresolvedWarningHTML({ id: "v1", unresolved_references: 0 }), "");
  assert.equal(await h.unresolvedWarningHTML({ id: "v1" }), "");
  assert.equal(calls.length, 0);
});

test("the release warning gives the count and the first names, escaped, with one GET of five", async () => {
  const calls = [];
  const api = async (...a) => { calls.push(a); return { total: 7, unresolved_references: [
    { name: "plate.step", kind: "model", occurrences: 1 },
    { name: "<bracket>.step", kind: "model", occurrences: 2 },
  ] }; };
  const h = loadFunctions(["unresolvedWarningHTML"], { esc, api });
  const html = await h.unresolvedWarningHTML({ id: "v9", unresolved_references: 7 });
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0], ["GET", "/versions/v9/unresolved-references?offset=0&limit=5"]);
  assert.match(html, /This version uses 7 files that are not in the PDM\./);
  assert.match(html, /First names: plate\.step, &lt;bracket&gt;\.step, and more\./);
});

test("the release warning still shows the count when the names cannot be read", async () => {
  const h = loadFunctions(["unresolvedWarningHTML"], { esc, api: async () => { throw new Error("down"); } });
  const html = await h.unresolvedWarningHTML({ id: "v9", unresolved_references: 2 });
  assert.match(html, /This version uses 2 files that are not in the PDM\./);
  assert.doesNotMatch(html, /First names/);
});

test("the release warning says file for one unresolved reference", async () => {
  const h = loadFunctions(["unresolvedWarningHTML"], { esc, api: async () => ({ unresolved_references: [{ name: "bolt.step" }] }) });
  const html = await h.unresolvedWarningHTML({ id: "v1", unresolved_references: 1 });
  assert.match(html, /This version uses 1 file that is not in the PDM\./);
  assert.match(html, /First names: bolt\.step\./);
});

test("the release dialog adds the warning above its note, and the release call is unchanged", () => {
  assert.match(app, /const unresolved = await unresolvedWarningHTML\(head\);/);
  assert.match(app, /const note = unresolved \+ bomWarn \+ reqWarn \+ rebuiltWarn \+ docsNote \+ "<div class='modal-note'/,
    "the BOM warnings (issue #220) and the documents note (issue #83) sit between the warning and the release note");
  assert.match(app, /api\("POST", "\/items\/" \+ id \+ "\/release",\s*\{ version_id: head\.id, kind: f\.kind \|\| "production", label: f\.label \|\| null, note: f\.note \|\| null \}\)/);
});

test("the portal reads the new route and the migration is listed", () => {
  assert.match(routes, /\.route\("\/versions\/\{version_id\}\/unresolved-references", get\(get_version_unresolved_references\)\)/);
  assert.match(routes, /"unresolved_references",/, "the capability is listed");
  assert.match(migrate, /\(56, MIGRATION_0056\)/);
});
