// The Delete entries of the item menu follow the role that the server names for hard deletes.
// Run with: node --test crates/pdm-api/tests/web-ui-hard-delete-role.test.cjs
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
    const end = rest.search(/\n(?:async )?function |\n\/\/ ──/);
    vm.runInContext(app.slice(start, end < 0 ? app.length : start + end), context);
  }
  return context;
}

const ITEM = { id: "item-1", part_number: "PN-1", head_version_seq: 0, archived_at: null, lifecycle_state: "draft", project_id: "proj-1" };

// A menu context for one signed-in user. `server` is the role the server reports, or undefined.
function menuFor(role, server){
  const me = { user: { role, name: "tester" } };
  if (server !== undefined) me.hard_delete_role = server;
  const ctx = loadFunctions(["isRole", "canHardDelete", "itemMenuEntries"], {
    ME: me, ROUTE: { name: "list", pid: "proj-1" }, DETAIL: {}, PMAP: {},
    PdmEditors: { forFile: () => null }, convertibleByName: () => false, myName: () => "someone",
    // The tool gating (Settings › System Install switches) is off: every tool offered.
    toolOn: () => true, webEditorFor: () => null,
  });
  return ctx;
}
const labels = entries => entries.filter(e => e && typeof e === "object").map(e => e.label);

test("an editor sees Delete in the item menu when the server names editor", () => {
  const ctx = menuFor("editor", "editor");
  assert.equal(ctx.canHardDelete(), true);
  assert.ok(labels(ctx.itemMenuEntries(ITEM)).includes("Delete…"));
});

test("an editor sees no Delete in the item menu when the server names admin", () => {
  const ctx = menuFor("editor", "admin");
  assert.equal(ctx.canHardDelete(), false);
  assert.ok(!labels(ctx.itemMenuEntries(ITEM)).includes("Delete…"));
  assert.ok(labels(ctx.itemMenuEntries(ITEM)).includes("Archive"), "archive stays for an editor");
});

test("an admin sees Delete in the item menu when the server names admin", () => {
  const ctx = menuFor("admin", "admin");
  assert.equal(ctx.canHardDelete(), true);
  assert.ok(labels(ctx.itemMenuEntries(ITEM)).includes("Delete…"));
});

test("a server that does not report the role keeps the editor default", () => {
  const ctx = menuFor("editor", undefined);
  assert.equal(ctx.canHardDelete(), true);
  assert.ok(labels(ctx.itemMenuEntries(ITEM)).includes("Delete…"));
});

test("a viewer never sees Delete in the item menu", () => {
  const ctx = menuFor("viewer", "editor");
  assert.equal(ctx.canHardDelete(), false);
  assert.ok(!labels(ctx.itemMenuEntries(ITEM)).includes("Delete…"));
});
