// The ERP write-back in the portal (issue #156 part 3): the ERP sync column of the Revisions tab
// and the sync cells it fills.
// Run with: node --test crates/pdm-api/tests/web-ui-erp-writeback.test.cjs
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
    const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    vm.runInContext(app.slice(asyncStart, end < 0 ? app.length : start + end), context);
  }
  return context;
}

const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;","\"":"&quot;","'":"&#39;"}[c]));
const cellFns = () => loadFunctions(["revisionSyncCell"], { esc });

test("the ERP sync cell shows a dash when no sync was recorded", () => {
  const c = cellFns();
  assert.match(c.revisionSyncCell(null), /—/);
  assert.match(c.revisionSyncCell({}), /—/);
  assert.match(c.revisionSyncCell({ sync: [] }), /—/);
});

test("a synced row shows the system, the status and the ERP reference as its title", () => {
  const c = cellFns();
  const html = c.revisionSyncCell({ sync: [
    { system: "erp", status: "synced", erp_reference: "ERP-4711", reason: null },
  ] });
  assert.match(html, /<span class='state released' title='ERP-4711'>erp: synced<\/span>/);
});

test("a failed row shows the reason as its title, a pending row shows neither", () => {
  const c = cellFns();
  const failed = c.revisionSyncCell({ sync: [
    { system: "erp", status: "failed", erp_reference: null, reason: "the ERP said no" },
  ] });
  assert.match(failed, /<span class='state failed' title='the ERP said no'>erp: failed<\/span>/);
  const pending = c.revisionSyncCell({ sync: [
    { system: "erp", status: "pending", erp_reference: null, reason: null },
  ] });
  assert.match(pending, /<span class='state draft'>erp: pending<\/span>/);
  assert.doesNotMatch(pending, /title=/);
});

test("several systems each get their own badge", () => {
  const c = cellFns();
  const html = c.revisionSyncCell({ sync: [
    { system: "erp", status: "synced", erp_reference: "E1", reason: null },
    { system: "mes", status: "failed", erp_reference: null, reason: "down" },
  ] });
  assert.equal((html.match(/class='state /g) || []).length, 2);
  assert.match(html, /erp: synced/);
  assert.match(html, /mes: failed/);
});

test("the Revisions tab has an ERP sync column with a cell per release", () => {
  assert.match(app, /<th>Drawings<\/th><th>ERP sync<\/th><th>File<\/th>/);
  assert.match(app, /data-revision-sync='" \+ esc\(r\.id\) \+ "' class='muted'>/);
});

test("the Revisions tab reads the sync status of each release and fills its cell", async () => {
  // A harness like the one in web-ui-release-drawings.test.cjs, for the sync cells only.
  const cell = { dataset: { revisionSync: "r1" }, innerHTML: "" };
  const box = { innerHTML: "", querySelectorAll: sel => sel === "[data-revision-sync]" ? [cell] : [] };
  const calls = [];
  const c = loadFunctions(["tabRevisions", "revisionDrawingsCell", "revisionSyncCell", "bytes"], {
    esc, setTimeout: fn => fn(),
    isRole: () => true,
    DETAIL: { id: "i1", revs: [{ id: "r1", label: "A", version_id: "v1", released_by: "u1", released_at: "" }],
      data: { versions: [], item: { part_number: "P-100" } } },
    UMAP: {}, kindBadge: () => "", sourceFilename: () => "", fmtDate: () => "", fmtTime: () => "",
    revisionKindCell: () => "", revisionValuesCell: () => "", revisionDocumentsCell: () => "", canPromote: () => false, bomCompareFormHTML: () => "",
    api: async (method, url) => { calls.push(method + " " + url); return { sync: [{ system: "erp", status: "synced", erp_reference: "E1", reason: null }] }; },
    downloadDesign: () => {}, toast: () => {},
  });
  c.tabRevisions(box);
  for (let i = 0; i < 50; i++) await new Promise(r => setImmediate(r));
  assert.deepEqual(calls, ["GET /releases/r1/sync"]);
  assert.match(cell.innerHTML, /erp: synced/);
});

test("a failed read of the sync status leaves a dash, not an error", async () => {
  const cell = { dataset: { revisionSync: "r1" }, innerHTML: "" };
  const box = { innerHTML: "", querySelectorAll: sel => sel === "[data-revision-sync]" ? [cell] : [] };
  const c = loadFunctions(["tabRevisions", "revisionDrawingsCell", "revisionSyncCell", "bytes"], {
    esc, setTimeout: fn => fn(),
    isRole: () => true,
    DETAIL: { id: "i1", revs: [{ id: "r1", label: "A", version_id: "v1", released_by: "u1", released_at: "" }],
      data: { versions: [], item: { part_number: "P-100" } } },
    UMAP: {}, kindBadge: () => "", sourceFilename: () => "", fmtDate: () => "", fmtTime: () => "",
    revisionKindCell: () => "", revisionValuesCell: () => "", revisionDocumentsCell: () => "", canPromote: () => false, bomCompareFormHTML: () => "",
    api: async () => { throw new Error("404"); },
    downloadDesign: () => {}, toast: () => {},
  });
  c.tabRevisions(box);
  for (let i = 0; i < 50; i++) await new Promise(r => setImmediate(r));
  assert.match(cell.innerHTML, /—/);
});

test("the new audit actions have plain-language labels and icons", () => {
  const c = loadFunctions(["feedIcon", "ownEntry"], {});
  const labels = vm.runInContext("EVENT_LABELS", c);
  assert.equal(c.feedIcon("item.external_id_set"), "ic-items");
  assert.equal(c.feedIcon("item.external_id_deleted"), "ic-items");
  assert.equal(c.feedIcon("release.sync_status_set"), "ic-revision");
  assert.equal(labels["item.external_id_set"], "set an external ID on item {t}");
  assert.equal(labels["item.external_id_deleted"], "removed an external ID from item {t}");
  assert.equal(labels["release.sync_status_set"], "set the ERP sync status of {t}");
});