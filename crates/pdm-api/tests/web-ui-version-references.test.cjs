// Version references checks for the web portal: a version shows how many items it uses, and the
// item's Where used tab lists the assemblies whose newest version uses the item.
// Run with: node --test crates/pdm-api/tests/web-ui-version-references.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const routes = fs.readFileSync(path.join(__dirname, "../src/routes.rs"), "utf8");
const migrate = fs.readFileSync(path.join(__dirname, "../../pdm-db/src/migrate.rs"), "utf8");
const db = fs.readFileSync(path.join(__dirname, "../../pdm-db/src/lib.rs"), "utf8");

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
const plain = v => JSON.parse(JSON.stringify(v));
const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);
const ENUM = { job_status: { pending: "Pending", in_progress: "In progress", done: "Done" } };
const ASSEMBLIES = [
  { item_id: "asm-1", item_number: "BE-0007", version_id: "v-asm-1", version: 4 },
  { item_id: "asm-2", item_number: "<BE-0009>", version_id: "v-asm-2", version: 1 },
];
const NONE = { nc_programs: [], nests: [], production_jobs: [] };

test("a version shows how many items it uses, in words, and nothing for none", () => {
  const h = loadFunctions(["usesItemsText"], {});
  assert.equal(h.usesItemsText(0), "");
  assert.equal(h.usesItemsText(1), "Uses 1 item");
  assert.equal(h.usesItemsText(3), "Uses 3 items");
});

test("the version list shows the count next to the version, from the item version rows", () => {
  assert.match(app, /\(vv\.reference_items \? " <span class='dim' style='white-space:nowrap'>" \+ usesItemsText\(vv\.reference_items\) \+ "<\/span>" : ""\)/);
});

test("the where used count includes the assemblies", () => {
  const h = loadFunctions(["whereUsedCount"], {});
  assert.equal(h.whereUsedCount({ where_used: { ...NONE, assemblies: ASSEMBLIES }, limit: 200 }), 2);
  assert.equal(h.whereUsedCount({ where_used: { ...NONE, assemblies: ASSEMBLIES }, limit: 1 }), "2+");
  assert.equal(h.whereUsedCount({ where_used: { ...NONE, assemblies: [] }, limit: 200 }), null);
});

test("the tab lists the assemblies, links each item and escapes its number", () => {
  const box = { innerHTML: "" };
  const ctx = loadFunctions(["whereUsedRows", "versionChangeTag", "enumLabel", "tabWhereUsed"], {
    ENUM_LABELS: ENUM, esc, fmtDate: () => "", fmtTime: () => "1d ago", $: () => ({}), CUR_RELOAD: () => {},
    DETAIL: { id: "part", data: { head_version: { seq: 2 } }, whereUsed: { where_used: { ...NONE, assemblies: ASSEMBLIES }, limit: 200 } },
  });
  ctx.tabWhereUsed(box);
  assert.match(box.innerHTML, /<h3 class='sec'>Assemblies<\/h3>/);
  assert.match(box.innerHTML, /<th>Item<\/th><th>Version<\/th>/);
  assert.match(box.innerHTML, /<td><a href='#\/items\/asm-1'>BE-0007<\/a><\/td><td>v4<\/td>/);
  assert.match(box.innerHTML, /<a href='#\/items\/asm-2'>&lt;BE-0009&gt;<\/a><\/td><td>v1<\/td>/);
  assert.doesNotMatch(box.innerHTML, /No NC program, nest or production job/, "the empty text is for no rows at all");
  assert.doesNotMatch(box.innerHTML, /Manufacturing<\/h3>/, "no manufacturing heading when there are no manufacturing rows");
});

test("with both kinds of row the tab has a heading for each, and a full assemblies list says so", () => {
  const box = { innerHTML: "" };
  const ctx = loadFunctions(["whereUsedRows", "versionChangeTag", "enumLabel", "tabWhereUsed"], {
    ENUM_LABELS: ENUM, esc, fmtDate: () => "", fmtTime: () => "1d ago", $: () => ({}), CUR_RELOAD: () => {},
    DETAIL: { id: "part", data: { head_version: { seq: 2 } }, whereUsed: {
      where_used: { nc_programs: [{ id: "nc1", machine: "Router 1", released: true, outdated: false, created_at: "2026-11-20T10:00:00Z", version_seq: 2, version: 1, revision: 1 }], nests: [], production_jobs: [], assemblies: ASSEMBLIES },
      limit: 2 } },
  });
  ctx.tabWhereUsed(box);
  assert.match(box.innerHTML, /<h3 class='sec'>Manufacturing<\/h3>/);
  assert.match(box.innerHTML, /<h3 class='sec'>Assemblies<\/h3>/);
  assert.match(box.innerHTML, /The list shows its first 2 assemblies\./);
  assert.ok(box.innerHTML.indexOf("Manufacturing") < box.innerHTML.indexOf("Assemblies"), "manufacturing comes first");
});

test("the portal reads the references routes and the migration is listed", () => {
  assert.match(routes, /\.route\("\/versions\/\{version_id\}\/references", get\(get_version_references\)\)/);
  assert.match(routes, /\.route\("\/versions\/\{version_id\}\/used-by", get\(get_version_used_by\)\)/);
  assert.match(routes, /"version_references",\s*\]/, "the capability is listed");
  assert.match(migrate, /\(55, MIGRATION_0055\)/);
  assert.match(db, /pub async fn where_used_assemblies\(/);
  assert.match(db, /"version_references_to_version_id_fkey"/);
});
