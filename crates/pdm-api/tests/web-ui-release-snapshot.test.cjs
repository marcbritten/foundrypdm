// Release snapshots: the values a release keeps, and the values an approver sees.
// Run with: node --test crates/pdm-api/tests/web-ui-release-snapshot.test.cjs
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

const snapshot = {
  part_number: "PN-7",
  description: "Panel",
  properties: [
    { key: "material", value_type: "text", value: "oak" },
    { key: "holes", value_type: "json", value: { a: 1 } },
  ],
};

test("snapshotTable lists the part number, the description and each property, escaped", () => {
  const c = loadFunctions(["esc", "snapshotTable"], {});
  const html = c.snapshotTable(snapshot);
  assert.match(html, /^<table class='snapshot'><tbody>/);
  assert.match(html, /PN-7/);
  assert.match(html, /Panel/);
  assert.match(html, /material/);
  assert.match(html, /oak/);
  assert.match(html, /holes/);
  assert.match(html, /\{&quot;a&quot;:1\}/, "an object value prints as its JSON text");
  const odd = c.snapshotTable({ part_number: "P", description: "", properties: [{ key: "<b>x</b>", value_type: "text", value: "<i>v</i>" }] });
  assert.doesNotMatch(odd, /<b>x<\/b>/);
  assert.doesNotMatch(odd, /<i>v<\/i>/);
  assert.match(odd, /&lt;b&gt;x&lt;\/b&gt;/);
});

test("revisionValuesCell says not recorded without a snapshot and shows the values with one", () => {
  const c = loadFunctions(["esc", "snapshotTable", "revisionValuesCell"], {});
  assert.match(c.revisionValuesCell({ snapshot: null }), /not recorded/);
  assert.match(c.revisionValuesCell({}), /not recorded/);
  const cell = c.revisionValuesCell({ snapshot });
  assert.match(cell, /<details>/);
  assert.match(cell, /Show values/);
  assert.match(cell, /material/);
});

function decisionHarness(){
  const modals = [];
  const c = loadFunctions(["esc", "snapshotTable", "approvalPinsNote", "decideApproval"], {
    openModal: async (title, fields, opts, extra) => { modals.push({ title, extra }); return null; },
    api: async () => ({}), toast: () => {}, refreshApprovalsBadge: () => {},
    CUR_RELOAD: null, ALLITEMS: [], APPR_SEEN: {},
  });
  return { c, modals };
}

test("approving shows the values the request releases", async () => {
  const h = decisionHarness();
  h.c.APPR_SEEN["r1"] = { id: "r1", release_snapshot: snapshot };
  await h.c.decideApproval("r1", "approve");
  const extra = h.modals[0].extra;
  assert.match(extra, /Approving releases these values/);
  assert.match(extra, /oak/);
});

test("approving a request with no stored values says so", async () => {
  const h = decisionHarness();
  h.c.APPR_SEEN["r2"] = { id: "r2", release_snapshot: null };
  await h.c.decideApproval("r2", "approve");
  assert.match(h.modals[0].extra, /no stored values/);
});

test("rejecting gives no extra text", async () => {
  const h = decisionHarness();
  h.c.APPR_SEEN["r1"] = { id: "r1", release_snapshot: snapshot };
  await h.c.decideApproval("r1", "reject");
  assert.equal(h.modals[0].extra, undefined);
});

test("the lists store each request they show, and the dialog reads them", () => {
  const stores = app.match(/APPR_SEEN\[a\.id\] = a/g) || [];
  assert.equal(stores.length, 2, "apprMiniTable and apprFullTable both store their requests");
  assert.match(app, /const APPR_SEEN = \{\};/);
});

test("tabRevisions shows the Values cell for each revision", () => {
  const start = app.indexOf("function tabRevisions(");
  const end = app.indexOf("// ── comments / activity", start);
  const body = app.slice(start, end);
  assert.match(body, /revisionValuesCell\(r\)/);
  assert.match(body, /<th>Values<\/th>/);
});
