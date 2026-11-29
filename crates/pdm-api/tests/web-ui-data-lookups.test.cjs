// Run with: node --test crates/pdm-api/tests/web-ui-data-lookups.test.cjs
// Item lookups by id, project item counts in one request, and the feed naming parts.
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
// The body of one function, for checks on what it asks the server.
function body(name){
  const start = app.indexOf("function " + name + "(");
  assert(start >= 0, "missing function " + name);
  const rest = app.slice(start);
  const end = rest.search(/\n(?:async )?function /);
  return end < 0 ? rest : rest.slice(0, end);
}
const ids = n => Array.from({ length: n }, (_, i) => "id" + i);

test("the hub asks for at most 100 ids a request and names every item it gets back", async () => {
  const urls = [];
  const ctx = loadFunctions(["itemsById"], {
    Set, Promise,
    api: async (m, u) => {
      urls.push(u);
      const asked = u.split("=")[1].split(",");
      if (asked.includes("id150")) throw new Error("server unavailable");
      return { items: asked.map(id => ({ id, part_number: "PN-" + id })) };
    },
  });
  const map = await ctx.itemsById(ids(250));
  assert.equal(urls.length, 3);
  for (const u of urls){
    assert.match(u, /^\/items\/lookup\?ids=/);
    assert.ok(u.split("=")[1].split(",").length <= 100, "a request names 100 ids at most");
  }
  assert.equal(map.id0.part_number, "PN-id0");
  assert.equal(map.id249.part_number, "PN-id249");
  assert.equal(map.id150, undefined, "items of a failed request stay unnamed");
  assert.equal(Object.keys(map).length, 150);
});

test("the hub makes no request when it shows no items", async () => {
  const ctx = loadFunctions(["itemsById"], { Set, Promise, api: async () => assert.fail("no request expected") });
  assert.deepEqual(Object.keys(await ctx.itemsById([null, undefined, ""])), []);
});

test("the hub no longer pages the item list", () => {
  const hub = body("viewMfg");
  assert.doesNotMatch(hub, /\/items\?[^"']*page=/, "no paged /items request");
  assert.match(hub, /itemsById\(shownIds\)/);
});

test("a failed count request shows no counts, not zeros", async () => {
  const ctx = loadFunctions(["projectItemCounts"], { api: async () => { throw new Error("server unavailable"); } });
  assert.deepEqual(Object.keys(await ctx.projectItemCounts([{ id:"p1" }])), []);
});

test("the Projects page asks for counts once, not once per project", () => {
  const counts = body("projectItemCounts");
  assert.doesNotMatch(counts, /projects\.map|\/projects\/" \+/, "no request per project");
  assert.match(counts, /"\/projects\/item-counts"/);
});

test("the unused allItems helper is gone", () => {
  assert.equal(app.indexOf("function allItems("), -1);
  assert.doesNotMatch(app, /\ballItems\(/);
});

test("the feed names the part from the event's part number", () => {
  const ctx = loadFunctions(["feedTarget", "esc", "humanize"], { PMAP:{}, UMAP:{}, String });
  const link = ctx.feedTarget({ object_type:"item", object_id:"i1",
    detail:{ part_number:"BR-100", filename:"bracket.step" } });
  assert.match(link, /href='#\/items\/i1'>BR-100</);
  const approval = ctx.feedTarget({ object_type:"approval_request", object_id:"r1",
    detail:{ item_id:"i2", part_number:"BR-200" } });
  assert.match(approval, /href='#\/items\/i2'>BR-200</);
});
