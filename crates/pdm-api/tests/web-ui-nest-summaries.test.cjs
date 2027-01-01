// Laser nest drawings: a text line for each drawing, labels at the smallest
// text size or larger, and no "needs flat pattern" badge for parts whose
// checked-in file is a DXF (the server nests that file).
// Run with: node --test crates/pdm-api/tests/web-ui-nest-summaries.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const css = fs.readFileSync(path.join(__dirname, "../static/style.css"), "utf8");

function loadFunctions(names, context){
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

// The nest block of app.js in a sandbox, with a stand-in for the few DOM calls.
function loadNest(globals = {}){
  const els = new Map();
  const $ = id => {
    if (!els.has(id)) els.set(id, { id, textContent: "", innerHTML: "", value: "", style: {}, dataset: {},
      querySelectorAll: () => [] });
    return els.get(id);
  };
  const ctx = vm.createContext({
    $, document: { getElementById: $, querySelector: () => null, querySelectorAll: () => [] },
    ROUTE: {}, TOKEN: "t", toast(){}, go(){}, render(){},
    attachThumbs: () => Promise.resolve(), thumbUrl: () => Promise.resolve(""),
    fmtTime: () => "today", emptyState: (ic, t) => t, smDisp: () => "mm", setTimeout: fn => fn(),
    localStorage: { setItem(){}, getItem(){ return null; } }, api: async () => ({}),
    fetch: () => Promise.reject(new Error("no previews")),
    ...globals,
  });
  loadFunctions(["esc", "unitsState", "displayUnit", "unitsPrecision"], ctx);
  const start = app.indexOf("function ncDefaultState(){");
  const end = app.indexOf("async function downloadLatest(");
  assert(start >= 0 && end > start, "nest block found");
  vm.runInContext(app.slice(start, end), ctx);
  ctx.els = els;
  ctx.setNC = obj => { ctx.__nc = obj; vm.runInContext("NC = Object.assign(ncDefaultState(), __nc)", ctx); };
  return ctx;
}

// ── flat-pattern badge ──────────────────────────────────────────────────
test("a DXF file name is read the way the server reads it", () => {
  const ctx = loadNest();
  for (const [name, dxf] of [["plate.dxf", true], ["PLATE.DXF", true], ["plate.v2.Dxf", true],
    ["plate.step", false], ["plate.dxf.step", false], ["", false], [null, false], [undefined, false]])
    assert.equal(ctx.ncIsDxf(name), dxf, String(name));
});

test("a part checked in as a DXF has a flat pattern, so the picker shows no badge", async () => {
  const ctx = loadNest({
    api: async (m, url) => {
      if (url === "/sheet-metal") return { sheet_metal: [
        { item_id: "att", flat_pattern_sha: "x", material: "steel" },
        { item_id: "dxf", flat_pattern_sha: null, material: "steel" },
        { item_id: "none", flat_pattern_sha: null } ] };
      return { items: [
        { id: "att", part_number: "BR-100", filename: "bracket.step" },
        { id: "dxf", part_number: "BR-200", filename: "plate.DXF" },
        { id: "none", part_number: "BR-300", filename: "bracket.step" } ], has_more: false };
    },
  });
  const cands = await ctx.loadNestableParts();
  const by = Object.fromEntries(cands.map(c => [c.name, c]));
  assert.equal(by["BR-100"].hasFlat, true);
  assert.equal(by["BR-100"].fromDxfFile, false);
  assert.equal(by["BR-200"].hasFlat, true, "the checked-in DXF nests");
  assert.equal(by["BR-200"].fromDxfFile, true);
  assert.equal(by["BR-300"].hasFlat, false);
  ctx.setNC({ cands });
  const html = ctx.ncPickerHtml();
  const row = name => html.split("<label class='nc-pickrow'>").find(r => r.includes(name));
  assert.doesNotMatch(row("BR-100"), /needs flat pattern/);
  assert.doesNotMatch(row("BR-200"), /needs flat pattern/);
  assert.match(row("BR-300"), /needs flat pattern/);
});

// ── sheet drawing ───────────────────────────────────────────────────────
test("the sheet drawing has a text line with its number, size, quantity and grain", () => {
  const ctx = loadNest();
  ctx.setNC({ units: "in", grain: "along_length", sheets: [
    { width: 48, length: 96, asNeeded: false, quantity: 3 }, { width: 60, length: 120, asNeeded: true, quantity: 1 }] });
  const svg = ctx.ncSheetPreview(0);
  assert.match(svg, /role='img' aria-label='Sheet 48 × 96 in' aria-describedby='ncSheetSum'/);
  assert.equal(ctx.ncSheetSummary(0), "Sheet size 1 of 2: 48 × 96 in. Quantity: 3. Grain: vertical.");
  ctx.setNC({ units: "mm", grain: "any", sheets: [{ width: 1219.2, length: 2438.4, asNeeded: true, quantity: 1 }] });
  assert.equal(ctx.ncSheetSummary(0), "Sheet size 1 of 1: 1219.2 × 2438.4 mm. As many sheets as needed.");
  ctx.setNC({ units: "mm", grain: "along_width", sheets: [{ width: 1000, length: 2000, asNeeded: false, quantity: 1 }] });
  assert.match(ctx.ncSheetSummary(0), /Grain: horizontal\.$/);
  const html = ctx.ncSheetsHtml();
  assert.match(html, /<div class='dim' id='ncSheetSum'>Sheet size 1 of 1: 1000 × 2000 mm\. Quantity: 1\. Grain: horizontal\.<\/div>/,
    "the line is on screen, right under the drawing");
  assert.ok(html.indexOf("nc-sheetpreview") < html.indexOf("id='ncSheetSum'"));
});

test("typing a new size redraws the drawing, keeps its labels sized and updates its text line", () => {
  // The drawing on screen: setting outerHTML replaces it, and the query then finds the new one.
  const drawn = [];
  let current = null;
  const drawing = () => {
    const el = { name: "drawing " + (drawn.length + 1) };
    Object.defineProperty(el, "outerHTML", { set(html){ drawn.push(html); current = drawing(); } });
    return el;
  };
  current = drawing();
  const observed = [];
  class FakeRO { observe(el){ observed.push(el.name); } disconnect(){} }
  const ctx = loadNest({ ResizeObserver: FakeRO });
  vm.runInContext("document.querySelector = sel => sel === '.nc-sheetpreview' ? __current() : null", Object.assign(ctx, { __current: () => current }));
  ctx.setNC({ units: "mm", grain: "any", sheets: [{ width: 1000, length: 2000, asNeeded: false, quantity: 2 }] });
  ctx.ncSheetChrome();
  assert.equal(ctx.els.get("ncSheetSum").textContent, "Sheet size 1 of 1: 1000 × 2000 mm. Quantity: 2.");
  vm.runInContext("NC.sheets[0].width = 1250", ctx);
  ctx.ncSheetChrome();
  assert.equal(ctx.els.get("ncSheetSum").textContent, "Sheet size 1 of 1: 1250 × 2000 mm. Quantity: 2.");
  assert.equal(drawn.length, 2);
  assert.match(drawn[1], /aria-label='Sheet 1250 × 2000 mm' aria-describedby='ncSheetSum'/);
  assert.deepEqual(observed, ["drawing 2", "drawing 3"], "each new drawing is watched for its size");
});

test("drawing labels take their size from the stylesheet, in sentence case", () => {
  const ctx = loadNest();
  ctx.setNC({ units: "mm", grain: "along_length", sheets: [{ width: 1000, length: 2000, asNeeded: false, quantity: 1 }] });
  const svg = ctx.ncSheetPreview(0);
  assert.doesNotMatch(svg, /font-size=/, "no fixed size in drawing units");
  assert.match(svg, />Grain</);
  assert.doesNotMatch(svg, /GRAIN/);
  ctx.setNC({ units: "mm", grain: "along_width", sheets: [{ width: 1000, length: 2000, asNeeded: false, quantity: 1 }] });
  assert.doesNotMatch(ctx.ncSheetPreview(0), /font-size=|GRAIN/);
  assert.match(css, /\n\.nc-sheetpreview text \{ font-size:var\(--fs-sm\); scale:var\(--nc-text-scale, 1\); transform-box:fill-box; transform-origin:center;\r?\n  paint-order:stroke; stroke:var\(--canvas\); stroke-width:3px; stroke-linejoin:round; \}\r?\n/,
    "the label size, scaled back up around each label's own centre, with a halo in the drawing colour");
  assert.match(css, /@media \(forced-colors: active\) \{ \.nc-sheetpreview text \{ stroke:none; \} \}/,
    "no halo in forced colours");
});

test("the horizontal grain label stays inside the sheet, and clear of the size label on a short sheet", () => {
  const ctx = loadNest();
  const grainLabel = svg => svg.match(/<text [^>]*>Grain<\/text>/)[0];
  ctx.setNC({ units: "mm", grain: "along_width", sheets: [{ width: 1000, length: 2000, asNeeded: false, quantity: 1 }] });
  assert.match(grainLabel(ctx.ncSheetPreview(0)), /text-anchor='middle' dominant-baseline='hanging'/, "under the arrow");
  ctx.setNC({ units: "mm", grain: "along_width", sheets: [{ width: 2438, length: 300, asNeeded: false, quantity: 1 }] });
  const short = ctx.ncSheetPreview(0);
  const sheetTop = Number(short.match(/<rect x='[\d.]+' y='([\d.]+)' width='[\d.]+' height='[\d.]+' fill='none'/)[1]);
  const labelY = Number(grainLabel(short).match(/ y='([\d.]+)'/)[1]);
  assert.doesNotMatch(grainLabel(short), /dominant-baseline/, "baseline at its y");
  assert.ok(labelY < sheetTop, "above the sheet, clear of the size label inside it");
  assert.ok(labelY > 15, "still inside the drawing");
});

test("a drawing that shrinks scales its text back up, never down", () => {
  const ctx = loadNest();
  const svg = (w, h) => {
    const props = {};
    return { clientWidth: w, clientHeight: h, viewBox: { baseVal: { width: 320, height: 200 } }, props,
      style: { setProperty(k, v){ props[k] = v; } } };
  };
  const narrow = svg(240, 198);
  ctx.ncFitText(narrow);
  assert.equal(Number(narrow.props["--nc-text-scale"]), 320 / 240, "240 px wide: text 4/3 larger in drawing units");
  const wide = svg(600, 198);
  ctx.ncFitText(wide);
  assert.equal(Number(wide.props["--nc-text-scale"]), 200 / 198, "height-bound by its border");
  const big = svg(640, 400);
  ctx.ncFitText(big);
  assert.equal(big.props["--nc-text-scale"], "1", "a drawing drawn larger keeps the stylesheet size");
  const hidden = svg(0, 0);
  ctx.ncFitText(hidden);
  assert.equal(hidden.props["--nc-text-scale"], undefined, "a hidden drawing is left alone");
  const zeroClient = svg(0, 0);
  ctx.ncFitText(zeroClient, { width: 160, height: 198 });
  assert.equal(Number(zeroClient.props["--nc-text-scale"]), 2, "the observer's box counts when the client size reads 0");
});

test("the observer passes each drawing's content box", () => {
  let report;
  class FakeRO { constructor(cb){ report = cb; } observe(){} disconnect(){} }
  const ctx = loadNest({ ResizeObserver: FakeRO });
  const props = {};
  const svg = { clientWidth: 0, clientHeight: 0, viewBox: { baseVal: { width: 320, height: 200 } },
    style: { setProperty(k, v){ props[k] = v; } } };
  report([{ target: svg, contentRect: { width: 256, height: 198 } }]);
  assert.equal(Number(props["--nc-text-scale"]), 1.25);
});

test("only the newest sheet drawing is watched for size changes", () => {
  const calls = [];
  class FakeRO { constructor(){} observe(el){ calls.push(["observe", el.name]); } disconnect(){ calls.push(["disconnect"]); } }
  const ctx = loadNest({ ResizeObserver: FakeRO });
  const el = name => ({ name, clientWidth: 0, viewBox: null });
  ctx.ncKeepTextSize(el("first"));
  ctx.ncKeepTextSize(el("second"));
  assert.deepEqual(calls, [["disconnect"], ["observe", "first"], ["disconnect"], ["observe", "second"]]);
});

// ── flat-pattern drawing ────────────────────────────────────────────────
test("the flat-pattern drawing is named and has a text line that says where it comes from", () => {
  const ctx = loadNest();
  const cands = [
    { id: "a", name: "BR-100", hasFlat: true, fromDxfFile: false, material: "steel" },
    { id: "b", name: "BR-200", hasFlat: true, fromDxfFile: true, material: "" },
    { id: "c", name: "BR-300", hasFlat: false, fromDxfFile: false, material: "" }];
  const line = id => Object.assign(ctx.ncDefaultLine(id), {});
  ctx.setNC({ cands, lines: [line("a"), line("b"), line("c")], selPart: 0 });
  let html = ctx.ncPartPreview();
  assert.match(html, /class='nc-partimg' role='img' aria-label='Flat pattern of BR-100' aria-describedby='ncPartSum'/);
  assert.match(html, /<div class='dim' id='ncPartSum'>BR-100: drawn from its attached flat pattern\. Material: steel\.<\/div>/);
  vm.runInContext("NC.selPart = 1", ctx);
  html = ctx.ncPartPreview();
  assert.match(html, /id='ncPartSum'>BR-200: drawn from its checked-in DXF file\.<\/div>/);
  vm.runInContext("NC.selPart = 2", ctx);
  html = ctx.ncPartPreview();
  assert.match(html, /No flat pattern yet/);
  assert.doesNotMatch(html, /ncPartSum|role='img'/, "text, not a drawing: no line needed");
});

// ── finished sheets ─────────────────────────────────────────────────────
test("a finished sheet's drawing is described by its line, with the sheet size", () => {
  const ctx = loadNest();
  const s = { sheet_index: 0, placed_count: 8, strip_width_mm: 85.32, utilization: 0.02, dxf_sha: "x" };
  const html = ctx.sheetCard("n1", s, "1219.2 × 2438.4 mm");
  assert.match(html, /alt='Layout of sheet 0' aria-describedby='lnsum-n1-0'/);
  assert.match(html, /<div class='ln-sheetmeta' id='lnsum-n1-0'>Sheet 0 · 1219\.2 × 2438\.4 mm · 8 part\(s\) · strip 85\.32 mm · 2% fill/);
  assert.notEqual(ctx.sheetCard("n2", s, "").match(/id='([^']+)'/)[1], "lnsum-n1-0", "ids differ between nests");
  assert.match(ctx.sheetCard("n1", Object.assign({}, s, { sheet_index: 1 }), ""), /id='lnsum-n1-1'>Sheet 1 · 8 part/,
    "no size when the nest does not say it");
});

test("the sheet size is named only when the nest uses one size", () => {
  const ctx = loadNest();
  const legacy = { stock_width_mm: 1219.2, stock_height_mm: 2438.4, sheet_defs: [] };
  assert.equal(ctx.nestSheetSize(legacy, "mm"), "1219.2 × 2438.4 mm");
  assert.equal(ctx.nestSheetSize(legacy, "in"), "48 × 96 in");
  const one = { stock_width_mm: 600, stock_height_mm: 400, sheet_defs: [{ widthMm: 600, lengthMm: 400, quantity: 2 }] };
  assert.equal(ctx.nestSheetSize(one, "mm"), "600 × 400 mm");
  const same = { stock_width_mm: 600, stock_height_mm: 400,
    sheet_defs: [{ widthMm: 600, lengthMm: 400, quantity: 1 }, { widthMm: 600, lengthMm: 400 }] };
  assert.equal(ctx.nestSheetSize(same, "mm"), "600 × 400 mm");
  const two = { stock_width_mm: 600, stock_height_mm: 400,
    sheet_defs: [{ widthMm: 600, lengthMm: 400, quantity: 1 }, { widthMm: 300, lengthMm: 300 }] };
  assert.equal(ctx.nestSheetSize(two, "mm"), "", "which sheet has which size is not known");
  assert.equal(ctx.nestSheetSize({ stock_width_mm: 0, stock_height_mm: 0 }, "mm"), "");
});

test("opening a finished nest shows each sheet's size in the line its drawing points to", async () => {
  const nest = { id: "n1", name: "Brackets", status: "completed", stock_width_mm: 1219.2, stock_height_mm: 2438.4,
    sheet_defs: [], spacing_x_mm: 5, spacing_y_mm: 5, edge_margin_mm: 10, grain_direction: "any",
    nesting_corner: "lower_left" };
  const ctx = loadNest({
    smDisp: () => "in",
    api: async (m, url) => {
      assert.equal(url, "/laser-nests/n1");
      return { detail: { nest, parts: [{ part_number: "BR-100", quantity: 8 }],
        sheets: [{ sheet_index: 0, placed_count: 8, strip_width_mm: 85.32, utilization: 0.02 }] } };
    },
  });
  const box = ctx.els.get("ln-n1") || (ctx.document.getElementById("ln-n1"));
  Object.assign(box, { querySelector: () => null, querySelectorAll: () => [] });
  await ctx.toggleNestDetail({ dataset: { id: "n1" } });
  assert.match(box.innerHTML, /alt='Layout of sheet 0' aria-describedby='lnsum-n1-0'/);
  assert.match(box.innerHTML, /id='lnsum-n1-0'>Sheet 0 · 48 × 96 in · 8 part\(s\)/);
});

test("router builds queue the selected sheet and show ordered download links", async () => {
  const calls = [];
  const downloads = [];
  const ctx = loadNest({
    isRole: role => role === "editor",
    clearTimeout(){},
    openModal: async (_title, _fields, options) => options.onSubmit({
      pool: "cam", mount_tool: "M", inside_tool: "I", outside_tool: "O",
    }),
    api: async (method, url, body) => {
      calls.push({method, url, body: body && JSON.parse(JSON.stringify(body))});
      if (method === "POST") return { job: {id: "test"} };
      return { jobs: [{
        payload: {router: {sheet_index: 1}}, status: "done", result: {
          posted: [{stage: 3, name: "outside.nc", id: "c"}, {stage: 1, name: "mount.nc", id: "a"}, {stage: 2, name: "inside.nc", id: "b"}],
          setup_sheet: {version_id: "setup", name: "setup.md"},
        },
      }] };
    },
    downloadDesign: (url, name) => downloads.push([url, name]),
  });
  assert.match(ctx.sheetCard("nest", {sheet_index: 1, dxf_sha: "sha", mounts: {enough_room: true, holes: [{}]}}, ""), /Build router programs/);
  assert.doesNotMatch(ctx.sheetCard("nest", {sheet_index: 2, dxf_sha: "sha"}, ""), /Build router programs/);
  const nc = {dataset: {nc: "a"}, textContent: "mount.nc"};
  const setup = {};
  const result = {querySelectorAll: () => [nc], querySelector: () => setup};
  const button = {};
  const area = {dataset: {router: "1"}, querySelector: selector => selector === "button" ? button : result};
  const box = {isConnected: true, querySelectorAll: () => [area]};
  await ctx.queueRouterPrograms({id: "nest"}, {sheet_index: 1}, box);
  const queueCall = calls.find(c => c.method === "POST" && c.url === "/jobs");
  assert.deepEqual(queueCall, {method: "POST", url: "/jobs", body: {
    kind: "cam.sheet", pool: "cam", max_attempts: 1, payload: {
      router: {nest: "nest", sheet_index: 1, mount_tool: "M", inside_tool: "I", outside_tool: "O"},
    },
  }});
  await ctx.refreshRouterPrograms("nest", box);
  assert.equal(calls.at(-1).url, "/jobs?router_nest=nest");
  assert.match(result.innerHTML, /mount\.nc.*inside\.nc.*outside\.nc/);
  nc.onclick();
  setup.onclick();
  assert.deepEqual(downloads, [["/nc-programs/a/file", "mount.nc"], ["/versions/setup/blob", "setup.md"]]);
});

// Opens the Build router programs dialog on these runners and submits `values` over its defaults.
async function buildPrograms(runners, values, {nest = {}, sheet = {}} = {}){
  const out = {jobs: [], toasts: [], fields: {}};
  const ctx = loadNest({
    isRole: () => true, clearTimeout(){},
    toast: (text, kind) => out.toasts.push([kind, text]),
    localStorage: {getItem: () => null, setItem(){}},
    openModal: async (title, fields, opt) => {
      for (const f of fields) out.fields[f.id] = f;
      const defaults = Object.fromEntries(fields.map(f => [f.id, f.value ?? f.options?.[0]?.value ?? ""]));
      try { return await opt.onSubmit({...defaults, ...values}); } catch(e) { out.error = e.message; return null; }
    },
    api: async (method, url, body) => {
      if (url === "/runners") return {runners};
      if (method === "POST") { out.jobs.push(body); return {job: {id: "j"}}; }
      return {jobs: []};
    },
  });
  await ctx.queueRouterPrograms({id: "nest", ...nest}, {sheet_index: 1, mounts: {outside_tool_diameter_mm: 10}, ...sheet},
    {isConnected: false, querySelectorAll: () => []});
  return out;
}
const SHOP_TOOLS = [{name: "Drill 5", diameter: 5}, {name: "Comp 10", diameter: 10}, {name: "Comp 12", diameter: 12}];
const SHOP_PICKS = {mount_tool: "Drill 5", inside_tool: "Comp 10", outside_tool: "Comp 10"};

test("router programs: the outside tool is checked against the one the nest placed its holes for", async () => {
  const runners = [{pool: "cam", online: true, tools: SHOP_TOOLS}];
  // Wider than the mounting-hole end mill, as usual, and no wider than the nest's: queued.
  const fits = await buildPrograms(runners, SHOP_PICKS);
  assert.equal(fits.error, undefined);
  assert.equal(fits.jobs[0].payload.router.outside_tool, "Comp 10");
  const wide = await buildPrograms(runners, {...SHOP_PICKS, outside_tool: "Comp 12"});
  assert.match(wide.error, /12 mm wide.*up to 10 mm/);
  assert.equal(wide.jobs.length, 0);
  // Nothing is picked for the user: the first tool of the list is no default for all three.
  const none = await buildPrograms(runners, {});
  assert.match(none.error, /all three template tool names/);
});

test("router programs: a pool with no runner online is queued with a warning", async () => {
  const out = await buildPrograms([{pool: "cam", online: false, tools: SHOP_TOOLS}], SHOP_PICKS);
  assert.equal(out.jobs.length, 1);
  assert.match(out.fields.pool.options[0].label, /no runner online/);
  assert.match(out.toasts[0][1], /no CAM runner has reported from cam/);
});

test("router programs: a material CamCraft doesn't know is asked for", async () => {
  const runners = [{pool: "cam", online: true, tools: SHOP_TOOLS}];
  const asked = await buildPrograms(runners, SHOP_PICKS, {nest: {material: "Birch ply"}});
  assert.match(asked.error, /Pick the CamCraft material/);
  const known = await buildPrograms(runners, SHOP_PICKS, {nest: {material: "Plywood"}});
  assert.equal(known.jobs[0].payload.router.material, "plywood");
});

test("a router build with a skipped stage still shows its programs in run order", async () => {
  const downloads = [];
  const ctx = loadNest({
    isRole: role => role === "editor",
    clearTimeout(){},
    api: async () => ({ jobs: [{
      payload: {router: {sheet_index: 1}}, status: "done", result: {
        posted: [{stage: 2, name: "outside.nc", id: "b"}, {stage: 1, name: "mount.nc", id: "a"}],
        setup_sheet: {version_id: "setup", name: "setup.md"},
      },
    }] }),
    downloadDesign: (url, name) => downloads.push([url, name]),
  });
  const ncA = {dataset: {nc: "a"}, textContent: "mount.nc"};
  const ncB = {dataset: {nc: "b"}, textContent: "outside.nc"};
  const setup = {};
  const result = {querySelectorAll: () => [ncA, ncB], querySelector: () => setup};
  const button = {};
  const area = {dataset: {router: "1"}, querySelector: selector => selector === "button" ? button : result};
  const box = {isConnected: true, querySelectorAll: () => [area]};
  await ctx.refreshRouterPrograms("nest", box);
  // Two programs, not three: the empty inside stage was skipped, and the list still shows.
  assert.match(result.innerHTML, /mount\.nc.*outside\.nc/);
  ncA.onclick();
  ncB.onclick();
  assert.deepEqual(downloads, [["/nc-programs/a/file", "mount.nc"], ["/nc-programs/b/file", "outside.nc"]]);
});
