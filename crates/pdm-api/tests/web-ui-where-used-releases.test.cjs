// Released parents checks for the web portal: the Where used tab of an item lists the releases that
// pin a version of the item, with the version each uses and any newer release of the item.
// Run with: node --test crates/pdm-api/tests/web-ui-where-used-releases.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const routes = fs.readFileSync(path.join(__dirname, "../src/routes.rs"), "utf8");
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
const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);
const ENUM = { job_status: { pending: "Pending", in_progress: "In progress", done: "Done" } };
const NAMES = ["whereUsedRows", "versionChangeTag", "enumLabel", "whereUsedCount", "tabWhereUsed"];

const PARENT = {
  revision_id: "rev1", item_id: "p1", part_number: "PARENT-1 <A>", label: "A", kind: "production",
  released_at: "2026-12-01T10:00:00Z", state: "current", version_id: "pv1", version: 2,
  uses_version_id: "uv1", uses_version: 1, kind_of_use: "model", occurrences: 2,
  child_release_label: "B", child_release_kind: "production",
  newer_release: { label: "C", version: 3 },
};
const OLD = {
  revision_id: "rev2", item_id: "p2", part_number: "PARENT-2", label: "A", kind: "preliminary",
  released_at: "2026-11-01T10:00:00Z", state: "superseded", version_id: "pv2", version: 1,
  uses_version_id: "uv2", uses_version: 1, kind_of_use: "drawing", occurrences: 1,
  child_release_label: null, child_release_kind: null, newer_release: null,
};

function render(whereUsed){
  const els = {};
  const box = { innerHTML: "" };
  const ctx = loadFunctions(NAMES, {
    ENUM_LABELS: ENUM, esc, fmtDate: () => "", fmtTime: () => "1d ago",
    $: id => (els[id] = els[id] || {}), CUR_RELOAD: () => {},
    DETAIL: { id: "item", data: { head_version: { seq: 5 } }, whereUsed: { where_used: whereUsed, limit: 200 } },
  });
  ctx.tabWhereUsed(box);
  return box.innerHTML;
}

test("the released parents table comes after the assemblies and shows each field", () => {
  const html = render({
    nc_programs: [], nests: [], production_jobs: [], assemblies: [], document_parts: [],
    released_parents: [PARENT, OLD],
  });
  assert.match(html, /<h3 class='sec'>Released parents<\/h3><table><thead><tr><th>Parent<\/th><th>Revision<\/th><th>State<\/th><th>Uses<\/th><th>Release of this part then<\/th><th>Newer release<\/th><\/tr><\/thead><tbody>/);
  assert.match(html, /<td><a href='#\/items\/p1'>PARENT-1 &lt;A&gt;<\/a><\/td><td>A <span class='dim'>production<\/span><\/td><td>current<\/td>/);
  assert.match(html, /<td>v1, model, 2 occurrences<\/td><td>B<\/td><td><strong>C v3<\/strong><\/td><\/tr>/, "the newer release is in bold");
  assert.match(html, /<td>superseded<\/td><td>v1, drawing, 1 occurrence<\/td><td>None<\/td><td><\/td><\/tr>/, "no child release and no newer release");
});

test("the released parents table is left out when there are none", () => {
  const html = render({ nc_programs: [], nests: [], production_jobs: [], assemblies: [], document_parts: [], released_parents: [] });
  assert.match(html, /No NC program, nest or production job uses this item yet/);
  assert.doesNotMatch(html, /Released parents/);
});

test("released parents alone fill the tab and skip the empty message", () => {
  const html = render({ nc_programs: [], nests: [], production_jobs: [], assemblies: [], document_parts: [], released_parents: [OLD] });
  assert.doesNotMatch(html, /No NC program, nest or production job uses this item yet/);
  assert.match(html, /<h3 class='sec'>Released parents<\/h3>/);
});

test("the server sends the released parents, the capability is listed, and the API doc names the fields", () => {
  assert.match(db, /pub released_parents: Vec<WhereUsedRelease>,/);
  assert.match(db, /pub async fn where_used_releases\(/);
  assert.match(db, /#\[serde\(skip\)\]\s*pub newer_release_label: Option<String>,/);
  assert.match(routes, /"where_used_releases",/);
});
