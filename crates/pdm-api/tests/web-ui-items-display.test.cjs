// Items page display options: view, preview size, grouping and table columns.
// Run with: node --test crates/pdm-api/tests/web-ui-items-display.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const STATIC = path.join(__dirname, "../static");
const app = fs.readFileSync(path.join(STATIC, "app.js"), "utf8");
const css = fs.readFileSync(path.join(STATIC, "style.css"), "utf8");

function constBlock(name){
  const start = app.indexOf("const " + name + " =");
  assert(start >= 0, "missing const " + name);
  return app.slice(start, app.indexOf(";\n", start) + 2);
}
function loadFunctions(names, globals, consts){
  const context = vm.createContext(globals);
  for (const c of consts || []) vm.runInContext(constBlock(c).replace(/^const /, "var "), context);
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing function " + name);
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    vm.runInContext(app.slice(start, end < 0 ? app.length : start + end), context);
  }
  return context;
}
const plain = v => JSON.parse(JSON.stringify(v));
const CONSTS = ["ITEM_VIEWS", "ITEM_SIZES", "ITEM_GROUPS", "ITEM_COLUMNS"];

test("stored display options are checked; unknown values fall back to the defaults", () => {
  const c = loadFunctions(["itemsViewPrefs"], {}, CONSTS);
  assert.deepEqual(plain(c.itemsViewPrefs(null)), { view:"details", size:"m", group:"none", hide:[] });
  assert.deepEqual(plain(c.itemsViewPrefs("not json")), { view:"details", size:"m", group:"none", hide:[] });
  assert.deepEqual(plain(c.itemsViewPrefs(JSON.stringify({ view:"tiles", size:"xl", group:"folder", hide:["lock","nope","lock"] }))),
    { view:"tiles", size:"xl", group:"folder", hide:["lock"] });
  assert.equal(c.itemsViewPrefs({ view:"<script>" }).view, "details");
});

test("items group under project, folder path, category or state, in name order", () => {
  const c = loadFunctions(["itemGroupLabel", "groupItems", "lifecycleLabel", "ownEntry", "humanize"],
    { PMAP:{}, kindInfo: () => ({ label:"STEP" }) }, ["LIFECYCLE"]);
  const list = [
    { id:"1", _project:"Beta", folder_id:null, classification:"BE", lifecycle_state:"released" },
    { id:"2", _project:"Alpha", folder_id:"f2", classification:"ASM", lifecycle_state:"wip" },
    { id:"3", _project:"Alpha", folder_id:null, classification:"BE", lifecycle_state:"wip" },
    { id:"4", _project:"Alpha", folder_id:"f1" },
  ];
  const fp = { f1:"Housings", f2:"Housings / Rev B" };
  const by = g => plain(c.groupItems(list, g, fp)).map(x => [x.label, x.items.map(i => i.id)]);
  assert.deepEqual(by("project"), [["Alpha", ["2","3","4"]], ["Beta", ["1"]]]);
  assert.deepEqual(by("folder"), [
    ["Alpha › (project root)", ["3"]], ["Alpha › Housings", ["4"]], ["Alpha › Housings / Rev B", ["2"]],
    ["Beta › (project root)", ["1"]]]);
  assert.deepEqual(by("classification"), [["ASM", ["2"]], ["BE", ["1","3"]], ["No category", ["4"]]]);
  assert.deepEqual(by("state").map(g => g[0]), ["Released", "WIP"]);
  assert.deepEqual(by("none"), [["", ["1","2","3","4"]]]);
});

test("the item table leaves out hidden columns", () => {
  const c = loadFunctions(["itemsTable", "itemVersionText", "lockText"], {
    ITEM_ROWS: new Map(), PMAP:{}, esc: s => String(s ?? ""), itemName: it => it.description,
    kindInfo: () => ({ label:"STEP", icon:"" }), kindBadge: () => "<b>STEP</b>", itemType: () => "Solid",
    smBadge: () => "", archBadge: () => "", stateBadge: s => "[" + s + "]", revBadge: r => r,
    fmtTime: () => "today", kindSvg: () => "",
  });
  const it = { id:"a", description:"Bracket", part_number:"BE-1", lifecycle_state:"wip", owner_name:"Ann" };
  const all = c.itemsTable([it], true, null, null);
  assert.match(all, /<th>Project<\/th>/);
  assert.match(all, /Ann/);
  const some = c.itemsTable([it], true, null, null, new Set(["project", "owner", "pn"]));
  assert.doesNotMatch(some, /<th>Project<\/th>|Ann|BE-1|Part number/);
  assert.match(some, /\[wip\]/);
});

test("list and tiles views wire like table rows and size their previews", () => {
  assert.match(app, /querySelectorAll\("tr\.clickable, \.itile\.clickable"\)/);
  for (const s of ["s", "m", "l", "xl"]) assert.match(css, new RegExp("#itwrap\\.isz-" + s + " \\{ --ithumb:"));
  assert.match(app, /localStorage\.setItem\("pdm_items_view"/);
});
