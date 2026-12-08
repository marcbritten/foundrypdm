// Lease holders in the item page: "Take over" for the user's own lease on another computer, and
// "Release lease" for an admin. Each asks first, and each calls the right routes.
// Run with: node --test crates/pdm-api/tests/web-ui-lease.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

// Copies the named top-level functions of app.js into one vm context. Any other global the
// code reads is a stub, so the item page can run without the whole portal.
function loadFunctions(names, globals){
  const target = Object.assign({}, globals);
  const stub = () => "";
  const context = vm.createContext(new Proxy(target, {
    has: () => true,
    get: (t, key) => {
      if (key in t) return t[key];
      if (typeof key === "symbol") return undefined;
      return stub;
    },
  }));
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

// The item page, rendered for one lock. Returns the context, the rendered html and the calls.
async function renderItem({ lock, role = "editor", me = "me" }){
  const calls = [], dialogs = [], buttons = new Map();
  const html = { value: "" };
  const v = { get innerHTML(){ return html.value; }, set innerHTML(x){ html.value = x; },
    querySelector: () => null, querySelectorAll: () => [], addEventListener(){}, appendChild(){} };
  const api = async (method, url) => {
    calls.push(method + " " + url);
    if (method === "GET" && url === "/items/item") return { item: { id: "item", part_number: "BE-000010", project_id: "p1" },
      head_version: null, lock, versions: [] };
    return {};
  };
  const $ = id => {
    if (!html.value.includes("id='" + id + "'")) return null;
    if (!buttons.has(id)) buttons.set(id, { id, onclick: null, addEventListener(){}, click(){} });
    return buttons.get(id);
  };
  const openModal = async (title, fields, opt, extra) => {
    dialogs.push({ title, label: opt && opt.label, extra: extra || "" });
    return dialogs.answer === false ? null : (opt && opt.onSubmit ? opt.onSubmit({}) : true);
  };
  const ctx = loadFunctions(["viewDetail", "takeOverLease", "releaseLease", "workstationQuery"], {
    ROUTE: { id: "item", name: "detail" }, DETAIL: {}, PMAP: {}, PROJECTS: [{ id: "p1" }], USERS: [{ id: "me" }],
    USERS_: [], UMAP: {}, loadCommon: async () => {}, api, $, v, openModal,
    myId: () => me, isRole: r => (r === "admin" ? role === "admin" : true),
    location: { hostname: "test" }, ME: { user: { id: me, role } },
    toast: () => {}, CUR_RELOAD: null, render: () => {}, renderDetailTab: async () => {},
    whereUsedCount: () => 0, JSON, Promise, Object, Array, String, Error, Date, Set, Map, Math, Number,
    encodeURIComponent,
    undefined: undefined, console,
    lockName: l => (l.user_id === "bob" ? "Bob" : "Ana"),
    lockSummary: () => "checked out",
    clockTime: () => "17:05",
  });
  await ctx.viewDetail(v);
  return { ctx, html: html.value, calls, dialogs, buttons, $ };
}

const mineElsewhere = { user_id: "me", workstation: "WS-A", session: "", lease_expires_at: "2099-01-01T00:00:00Z", acquired_at: "" };
const bobsLease = { user_id: "bob", workstation: "WS-B", session: "", lease_expires_at: "2099-01-01T00:00:00Z", acquired_at: "" };
const mineHere = { user_id: "me", workstation: "test", session: "", lease_expires_at: "2099-01-01T00:00:00Z", acquired_at: "" };

test("Take over is shown only for the user's own lease on another computer", async () => {
  const elsewhere = await renderItem({ lock: mineElsewhere });
  assert.match(elsewhere.html, /id='dtake'/);
  assert.doesNotMatch(elsewhere.html, /id='drelease'/);
  assert.match(elsewhere.html, /id='dco'[^>]* disabled/, "Undo is not offered for a lease on another computer");

  const here = await renderItem({ lock: mineHere });
  assert.doesNotMatch(here.html, /id='dtake'/);
  assert.match(here.html, />Undo checkout</);

  const bobs = await renderItem({ lock: bobsLease, role: "editor" });
  assert.doesNotMatch(bobs.html, /id='dtake'/);
  assert.doesNotMatch(bobs.html, /id='drelease'/, "an editor cannot release another user's lease");
});

test("Release lease is shown to an admin for another user's lease, and only then", async () => {
  const admin = await renderItem({ lock: bobsLease, role: "admin" });
  assert.match(admin.html, /id='drelease'/);
  assert.doesNotMatch(admin.html, /id='dtake'/);

  const free = await renderItem({ lock: null, role: "admin" });
  assert.doesNotMatch(free.html, /id='drelease'/);
  assert.doesNotMatch(free.html, /id='dtake'/);
});

test("Take over asks first, names the workstation, then force-releases and checks out again", async () => {
  const page = await renderItem({ lock: mineElsewhere });
  page.buttons.get("dtake").onclick();
  await new Promise(r => setImmediate(r));
  assert.equal(page.dialogs.length, 1);
  assert.equal(page.dialogs[0].title, "Take over the lease from WS-A?");
  assert.equal(page.dialogs[0].label, "Take over");
  assert.match(page.dialogs[0].extra, /Unsaved work on that computer is not checked in\./);
  assert.deepEqual(page.calls.filter(c => !c.startsWith("GET")), [
    "DELETE /items/item/checkout?workstation=test&force=true",
    "POST /items/item/checkout",
  ]);
});

test("Take over does nothing when the user cancels the dialog", async () => {
  const page = await renderItem({ lock: mineElsewhere });
  page.dialogs.answer = false;
  page.buttons.get("dtake").onclick();
  await new Promise(r => setImmediate(r));
  assert.equal(page.dialogs.length, 1);
  assert.deepEqual(page.calls.filter(c => !c.startsWith("GET")), []);
});

test("Release lease asks first, names the holder, then force-releases the lease", async () => {
  const page = await renderItem({ lock: bobsLease, role: "admin" });
  page.buttons.get("drelease").onclick();
  await new Promise(r => setImmediate(r));
  assert.equal(page.dialogs[0].title, "Release the lease held by Bob?");
  assert.equal(page.dialogs[0].label, "Release lease");
  assert.deepEqual(page.calls.filter(c => !c.startsWith("GET")), [
    "DELETE /items/item/checkout?workstation=test&force=true",
  ]);
});
