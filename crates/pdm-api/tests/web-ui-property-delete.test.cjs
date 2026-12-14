// Properties card: the Delete button on each row and the confirm dialog.
// Run with: node --test crates/pdm-api/tests/web-ui-property-delete.test.cjs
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

const rows = [
  { prop_key: "material", value: "oak", value_type: "text", computed: false },
  { prop_key: "mass", value: 2, value_type: "number", computed: true },
];

test("an editor gets one Delete button, not on the computed row", () => {
  const c = loadFunctions(["esc", "propertyRows"], {});
  const html = c.propertyRows(rows, true);
  assert.equal((html.match(/data-prop-del=/g) || []).length, 1);
  assert.match(html, /data-prop-del='0'/);
  assert.match(html, /aria-label='Delete property material'/);
  assert.match(html, /title='Delete property material'/);
});

test("a viewer gets no Delete button", () => {
  const c = loadFunctions(["esc", "propertyRows"], {});
  const html = c.propertyRows(rows, false);
  assert.doesNotMatch(html, /data-prop-del/);
});

test("propertyRows escapes a key", () => {
  const c = loadFunctions(["esc", "propertyRows"], {});
  const html = c.propertyRows([{ prop_key: "<b>x</b>", value: "<i>v</i>", value_type: "text" }], true);
  assert.doesNotMatch(html, /<b>x<\/b>/);
  assert.doesNotMatch(html, /<i>v<\/i>/);
  assert.match(html, /&lt;b&gt;x&lt;\/b&gt;/);
});

test("propertyRows with no rows shows the empty row", () => {
  const c = loadFunctions(["esc", "propertyRows"], {});
  assert.equal(c.propertyRows([], true),
    "<tr><td class='dim' colspan='5'>No custom properties stored.</td></tr>");
});

test("deleteProperty confirms, calls the server and resolves true", async () => {
  const calls = [];
  let submit = null;
  const c = loadFunctions(["esc", "deleteProperty"], {
    esc: s => String(s),
    openModal: async (title, fields, sub) => { submit = sub; return sub.onSubmit(); },
    api: async (method, url) => { calls.push([method, url]); return {}; },
  });
  const ok = await c.deleteProperty("I1", "a/b");
  assert.equal(ok, true);
  assert.deepEqual(calls, [["DELETE", "/items/I1/properties/a%2Fb"]]);
  assert.equal(submit.danger, true);
  assert.equal(submit.label, "Delete property");
});

test("deleteProperty resolves false and calls nothing when the user cancels", async () => {
  const calls = [];
  const c = loadFunctions(["esc", "deleteProperty"], {
    esc: s => String(s),
    openModal: async () => null,
    api: async (method, url) => { calls.push([method, url]); return {}; },
  });
  assert.equal(await c.deleteProperty("I1", "material"), false);
  assert.equal(calls.length, 0);
});

test("the Overview tab wires the rows and the activity labels cover both events", () => {
  assert.match(app, /propertyRows\(list, isRole\("editor"\)\)/);
  assert.match(app, /data-prop-del/);
  assert.match(app, /"item\.property_set":"changed a property of \{t\}"/);
  assert.match(app, /"item\.property_deleted":"deleted a property of \{t\}"/);
});
