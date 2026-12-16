// Search page filters: the /search query string built from the route state, the "a filter
// is active" flag, and the filter state's round trip through the address.
// Run with: node --test crates/pdm-api/tests/web-ui-search-filters.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

function loadFunctions(names, globals){
  const context = vm.createContext(Object.assign({ URLSearchParams }, globals));
  for (const name of names) runInContext(name, context);
  return context;
}
// Loads one function into an existing (already contextified) context.
function runInContext(name, context){
  const start = app.indexOf("function " + name + "(");
  assert(start >= 0, "missing function " + name);
  const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
  const rest = app.slice(start);
  const end = rest.search(/\n(?:async )?function /);
  vm.runInContext(app.slice(asyncStart, end < 0 ? app.length : start + end), context);
}
function constArray(name){
  const m = app.match(new RegExp("const " + name + " = (\\[[\\s\\S]*?\\]);"));
  assert(m, "missing const " + name);
  return vm.runInNewContext(m[1]);
}

test("the /search query keeps only the filters that are set", () => {
  const { searchRequestParams } = loadFunctions(["searchRequestParams"], {});
  const base = { _spage:1, _ssort:"modified_at", _sdir:"desc" };
  const p = new URLSearchParams(searchRequestParams(base));
  assert.equal(p.get("limit"), "100");
  assert.equal(p.get("page"), "1");
  assert.equal(p.get("sort"), "modified_at");
  assert.equal(p.get("dir"), "desc");
  for (const k of ["q","property_key","property_value","created_from","created_to",
    "modified_from","modified_to","modified_by","used_in","uses"]) assert.equal(p.get(k), null, k);

  const full = Object.assign({}, base, {
    q:"bracket", _sprop:"material", _spropv:"6061", _scfrom:"2026-01-01", _scto:"2026-12-31",
    _smfrom:"2026-02-02", _smto:"2026-03-03", _smb:"u1", _susedin:"asm", _suses:"part", _spage:2,
    _ssort:"part_number", _sdir:"asc",
  });
  const f = new URLSearchParams(searchRequestParams(full));
  assert.equal(f.get("q"), "bracket");
  assert.equal(f.get("property_key"), "material");
  assert.equal(f.get("property_value"), "6061");
  assert.equal(f.get("created_from"), "2026-01-01");
  assert.equal(f.get("created_to"), "2026-12-31");
  assert.equal(f.get("modified_from"), "2026-02-02");
  assert.equal(f.get("modified_to"), "2026-03-03");
  assert.equal(f.get("modified_by"), "u1");
  assert.equal(f.get("used_in"), "asm");
  assert.equal(f.get("uses"), "part");
  assert.equal(f.get("page"), "2");
  assert.equal(f.get("sort"), "part_number");
  assert.equal(f.get("dir"), "asc");
});

test("a property key without a value is has-property", () => {
  const { searchRequestParams } = loadFunctions(["searchRequestParams"], {});
  const p = new URLSearchParams(searchRequestParams({ _sprop:"material", _spage:1, _ssort:"modified_at", _sdir:"desc" }));
  assert.equal(p.get("property_key"), "material");
  assert.equal(p.get("property_value"), null, "no value = has property");
});

test("searchActive flags a query or any filter", () => {
  const { searchActive } = loadFunctions(["searchActive"], {});
  assert.equal(searchActive({ q:"", _sprop:"", _scfrom:"", _scto:"", _smfrom:"", _smto:"", _smb:"", _susedin:"", _suses:"" }), false);
  assert.equal(searchActive({ q:"bracket" }), true);
  assert.equal(searchActive({ q:"", _sprop:"material" }), true, "property key alone");
  assert.equal(searchActive({ q:"", _spropv:"6061" }), false, "a value without a key sets nothing");
  assert.equal(searchActive({ q:"", _scfrom:"2026-01-01" }), true);
  assert.equal(searchActive({ q:"", _smto:"2026-12-31" }), true);
  assert.equal(searchActive({ q:"", _smb:"u1" }), true);
  assert.equal(searchActive({ q:"", _susedin:"a" }), true);
  assert.equal(searchActive({ q:"", _suses:"b" }), true);
});

test("the search filters survive a round trip through the address", () => {
  const m = app.match(/const NAV_NAMES = (\[[\s\S]*?\]);/);
  const r = { name:"search", origin:"search", q:"bracket", _sprop:"material", _spropv:"6061",
    _scfrom:"2026-01-01", _smto:"2026-06-30", _smb:"u1", _susedin:"asm", _ssort:"part_number",
    _sdir:"asc", _spage:2 };
  const ctx = vm.createContext({
    ROUTE: r,
    DETAIL: { tab:"overview", revs:[], comments:[], data:null }, TOOL: { tab:"general" },
    location: { hash:"" },
    NAV_NAMES: vm.runInNewContext(m[1]),
    ITEMS_SORTS: constArray("ITEMS_SORTS"),
    EXPLORER_SORTS: constArray("EXPLORER_SORTS"),
  });
  for (const name of ["routeToHash", "routeFromHash", "hashQuery", "sameRoute", "detailTabs"])
    runInContext(name, ctx);
  const h = ctx.routeToHash(r);
  assert.equal(h, "#/search?q=bracket&prop=material&propv=6061&cfrom=2026-01-01&mto=2026-06-30" +
    "&mby=u1&uin=asm&sort=part_number&dir=asc&page=2");
  const back = ctx.routeFromHash(h);
  for (const k of ["q","_sprop","_spropv","_scfrom","_smto","_smb","_susedin","_ssort","_sdir","_spage"])
    assert.equal(back[k], r[k], k);
  assert.equal(ctx.sameRoute(back), true);
  // Defaults stay out of the address; unknown sort and dir fall back.
  const plain = ctx.routeToHash({ name:"search", origin:"search", q:"", _ssort:"modified_at",
    _sdir:"desc", _spage:1 });
  assert.equal(plain, "#/search");
  const f = ctx.routeFromHash("#/search?sort=drop_table&dir=sideways&page=-2&prop=material");
  assert.equal(f._ssort, "modified_at");
  assert.equal(f._sdir, "desc");
  assert.equal(f._spage, 1);
  assert.equal(f._sprop, "material");
});
