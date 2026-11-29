// Where used checks for the web portal: the item page's Where used tab lists the NC programs, nests
// and production jobs that use a version of the item, with the version each uses.
// Run with: node --test crates/pdm-api/tests/web-ui-where-used.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const glossary = fs.readFileSync(path.join(__dirname, "../../../docs/glossary.md"), "utf8");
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
const plain = v => JSON.parse(JSON.stringify(v));
const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);
const W = {
  nc_programs: [{ id: "nc1", machine: "Router 1", released: true, outdated: true, created_at: "2026-11-20T10:00:00Z", version_seq: 3, version: 1, revision: 3 }],
  nests: [
    { id: "n1", name: "Sheet run <12>", status: "completed", stale: false, quantity: 4, created_at: "2026-11-21T10:00:00Z", version_seq: 5, version: 2, revision: 1 },
    { id: "n1", name: "Sheet run <12>", status: "completed", stale: false, quantity: 1, created_at: "2026-11-21T10:00:00Z", version_seq: 3, version: 1, revision: 3 },
  ],
  production_jobs: [{ id: "j1", nc_program_id: "nc1", machine: "Router 1", status: "in_progress", operator: "Sam", created_at: "2026-11-22T10:00:00Z", version_seq: null, version: null, revision: null }],
};
const ENUM = { job_status: { pending: "Pending", in_progress: "In progress", done: "Done" } };
const helpers = () => loadFunctions(["whereUsedCount", "whereUsedRows", "versionChangeTag", "enumLabel"], { ENUM_LABELS: ENUM });

test("each record is one row with its kind, link to the record, name, version tag and state", () => {
  const rows = plain(helpers().whereUsedRows(W, 5));
  assert.deepEqual(rows.map(r => [r.kind, r.href, r.name, r.seq, r.tag, r.older, r.state]), [
    ["NC program", "#/mfg?focus=nc-nc1", "Router 1", 3, "Minor update", true, "Released · Outdated"],
    ["Nest", "#/laser-nests/n1", "Sheet run <12> (4 pieces)", 5, "Design change", false, "Completed"],
    ["Nest", "#/laser-nests/n1", "Sheet run <12>", 3, "Minor update", true, "Completed"],
    ["Production job", "#/mfg?focus=pj-j1", "Router 1 · Sam", null, "", false, "In progress"],
  ], "a nest that holds two versions of the item has a row for each");
});

test("the tab count is the number of rows, with + when a list is full", () => {
  const h = helpers();
  assert.equal(h.whereUsedCount({ where_used: W, limit: 200 }), 4);
  assert.equal(h.whereUsedCount({ where_used: W, limit: 2 }), "4+");
  assert.equal(h.whereUsedCount({ where_used: { nc_programs: [], nests: [], production_jobs: [] }, limit: 200 }), null);
  assert.equal(h.whereUsedCount({ error: "offline" }), null);
});

test("the tab renders a plain table, escapes names, says older version in words, and has empty and error states", () => {
  const els = {};
  let reloads = 0;
  const box = { innerHTML: "" };
  const ctx = loadFunctions(["whereUsedRows", "versionChangeTag", "enumLabel", "whereUsedCount", "tabWhereUsed"], {
    ENUM_LABELS: ENUM, esc, fmtDate: () => "", fmtTime: () => "1d ago",
    $: id => (els[id] = els[id] || {}), CUR_RELOAD: () => { reloads++; },
    DETAIL: { id: "item", data: { head_version: { seq: 5 } }, whereUsed: { where_used: W, limit: 200 } },
  });
  ctx.tabWhereUsed(box);
  assert.match(box.innerHTML, /<th>Kind<\/th><th>Name<\/th><th>Version<\/th><th>State<\/th><th>Created<\/th>/);
  assert.match(box.innerHTML, /<td>Nest<\/td><td><a href='#\/laser-nests\/n1'>Sheet run &lt;12&gt; \(4 pieces\)<\/a><\/td>/, "the name links to the record");
  assert.match(box.innerHTML, /<a href='#\/mfg\?focus=nc-nc1'>Router 1<\/a>/);
  assert.match(box.innerHTML, /v3 · Minor update <span class='dim'>older version<\/span>/);
  assert.doesNotMatch(box.innerHTML, /v5 · Design change <span class='dim'>older version/, "the newest version is not marked");
  assert.match(box.innerHTML, /<span class='dim'>No version recorded<\/span>/);
  ctx.DETAIL.whereUsed = { where_used: { nc_programs: [{ id: "nc2", machine: null, released: false, outdated: false, created_at: "x", version_seq: 5, version: 2, revision: 1 }], nests: [], production_jobs: [] }, limit: 200 };
  ctx.tabWhereUsed(box);
  assert.match(box.innerHTML, /<a href='#\/mfg\?focus=nc-nc2'>Open the NC program<\/a>/, "a row with no name still has a link");
  ctx.DETAIL.whereUsed = { where_used: { nc_programs: [], nests: [], production_jobs: [] }, limit: 200 };
  ctx.tabWhereUsed(box);
  assert.match(box.innerHTML, /No NC program, nest or production job uses this item yet\. Make NC programs and production jobs on the Manufacturing page, and nests on the Laser nests page\./);
  ctx.DETAIL.whereUsed = { error: "the server answered 500" };
  ctx.tabWhereUsed(box);
  assert.match(box.innerHTML, /role='alert'><p>The Where used list did not load: the server answered 500\. Try again\.<\/p><button type='button' id='wu-retry'>Retry<\/button>/);
  const button = { disabled: false, textContent: "Retry" };
  els["wu-retry"].onclick({ target: button });
  assert.deepEqual([button.disabled, button.textContent, reloads], [true, "Loading…", 1], "Retry is busy, then reloads the item page");
});

test("the hub focuses the row an item's link names, and an older nest still opens", () => {
  assert.match(app, /if \(n === "mfg" && \/\^\(nc\|pj\)-\[0-9a-f-\]\+\$\/\.test\(q\.focus \|\| ""\)\) r\.focus = q\.focus;/);
  assert.match(app, /if \(n === "mfg"\) q = \[\["focus", r\.focus \|\| null\]\];/);
  assert.match(app, /ncs\.map\(p => "<tr id='nc-" \+ esc\(p\.id\) \+ "'>"/);
  assert.match(app, /jobs\.map\(j => "<tr id='pj-" \+ esc\(j\.id\) \+ "'>"/);
  assert.match(app, /const focusRow = ROUTE\.focus && document\.getElementById\(ROUTE\.focus\);/);
  assert.match(app, /if \(ROUTE\.nest && !nests\.some\(n => n\.id === ROUTE\.nest\)\)\{\s*const one = await api\("GET", "\/laser-nests\/" \+ encodeURIComponent\(ROUTE\.nest\)\)/);
});

test("the tab comes after Sheet metal, the page loads the list, the glossary has the term, and joins keep to the item", () => {
  const tabs = app.slice(app.indexOf("function detailTabs("), app.indexOf("function sourceFilename("));
  assert.match(tabs, /\["mfg", "Sheet metal"\],\s*\["whereused", "Where used", DETAIL\.whereUsedCount \|\| null\],/);
  assert.match(app, /api\("GET", "\/items\/" \+ id \+ "\/where-used"\)\.catch\(e => \(\{ error: e\.message \}\)\)/);
  assert.match(app, /else if \(t === "whereused"\) tabWhereUsed\(box\);/);
  assert.match(glossary, /### Where used\r?\n\r?\nThe NC programs, nests and production jobs that use a version of an item\. .* The Where used tab of the item page lists them\./);
  assert.match(routes, /\.route\("\/items\/\{item_id\}\/where-used", get\(item_where_used\)\)/);
  const q = db.slice(db.indexOf("pub async fn where_used("), db.indexOf("pub async fn create_nc_program("));
  assert.equal((q.match(/AND fv\.file_id = f\.id/g) || []).length, 3, "every version join keeps to the item's own versions");
  assert.equal((q.match(/AND m\.org_id = [pj]\.org_id/g) || []).length, 2, "machine names come from the same organization");
  for (const w of ["WHERE p.org_id = $1 AND p.item_id = $2", "WHERE np.org_id = $1 AND np.item_id = $2", "WHERE j.org_id = $1 AND p.item_id = $2"])
    assert.ok(q.includes(w), w);
});
