// The 3D model viewer: the OBJ parsing / geometry / picking pieces of
// model-viewer.js, and the portal's side of the preview (the viewer mount, the
// dimensions panel, the 3D/image toggle and the model export button).
// Run with: node --test crates/pdm-api/tests/web-ui-model-viewer.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8").replace(/\r\n/g, "\n");
const viewerSrc = fs.readFileSync(path.join(__dirname, "../static/model-viewer.js"), "utf8").replace(/\r\n/g, "\n");

function constBlock(name){
  const start = app.indexOf("const " + name + " = ");
  assert(start >= 0, "missing const " + name);
  return app.slice(start, app.indexOf(";\n", start) + 2);
}
function loadFunctions(names, globals, consts){
  const context = vm.createContext(globals);
  for (const c of consts || []) vm.runInContext(constBlock(c).replace(/^const /, "var "), context);
  vm.runInContext("var PZV = null; var DXF_PREVIEW_DISPOSE = null;", context);
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing function " + name);
    const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    const text = app.slice(asyncStart, end < 0 ? app.length : start + end).replace(/^const /gm, "var ");
    vm.runInContext(text, context);
  }
  return context;
}
const plain = x => JSON.parse(JSON.stringify(x));
const tick = () => new Promise(r => setImmediate(r));

// ── a small DOM stand-in: enough for the preview surfaces and side panels ──
class El {
  constructor(tag, doc){ this.tagName = tag.toUpperCase(); this.doc = doc; this.children = []; this.parentNode = null;
    this.attrs = {}; this.dataset = {}; this.listeners = {}; this.textContent = ""; this._classes = new Set();
    this.hidden = false; this.disabled = false; this.value = ""; this.style = {}; this.open = false; }
  appendChild(c){ if (c.parentNode) c.remove(); c.parentNode = this; this.children.push(c); return c; }
  remove(){ if (this.parentNode){ const p = this.parentNode; p.children = p.children.filter(x => x !== this); this.parentNode = null; } }
  get isConnected(){ let n = this; while (n.parentNode) n = n.parentNode; return n === this.doc.body; }
  get classList(){
    const set = this._classes;
    return {
      add: c => set.add(c),
      remove: c => set.delete(c),
      contains: c => set.has(c),
      toggle: (c, force) => { const on = force === undefined ? !set.has(c) : !!force; if (on) set.add(c); else set.delete(c); return on; },
    };
  }
  get className(){ return [...this._classes].join(" "); }
  set className(v){ this._classes = new Set(String(v).split(/\s+/).filter(Boolean)); }
  setAttribute(k, v){ this.attrs[k] = String(v); if (k === "id") this.id = String(v); }
  getAttribute(k){ return k in this.attrs ? this.attrs[k] : null; }
  removeAttribute(k){ delete this.attrs[k]; }
  addEventListener(t, f){ (this.listeners[t] = this.listeners[t] || []).push(f); }
  removeEventListener(t, f){ this.listeners[t] = (this.listeners[t] || []).filter(x => x !== f); }
  dispatch(t, e){ for (const f of this.listeners[t] || []) f(e || { preventDefault(){} }); }
  focus(){ this.doc.activeElement = this; }
  getBoundingClientRect(){ return { width: 800, height: 500, left: 0, top: 0 }; }
  contains(n){ for (; n; n = n.parentNode) if (n === this) return true; return false; }
  closest(){ return null; }
  set innerHTML(s){ this.html = s; if (s === "") this.children = []; }
  get innerHTML(){ return this.html || ""; }
  all(){ return this.children.flatMap(c => [c, ...c.all()]); }
}
function fakeDocument(){
  const doc = { listeners: {}, activeElement: null };
  doc.body = new El("body", doc);
  doc.createElement = tag => new El(tag, doc);
  doc.addEventListener = (t, f) => { (doc.listeners[t] = doc.listeners[t] || []).push(f); };
  doc.removeEventListener = (t, f) => { doc.listeners[t] = (doc.listeners[t] || []).filter(x => x !== f); };
  doc.querySelectorAll = () => [];
  doc.querySelector = () => null;
  return doc;
}
function find(root, pred){ return root.all().find(pred) || null; }
const byTag = (root, tag) => find(root, e => e.tagName === tag);
const byText = (root, re) => find(root, e => re.test(e.textContent || ""));

// ── model-viewer.js: the pure pieces, in their own context ─────────────────
function viewerApi(){
  const window = {};
  const ctx = vm.createContext({ window });
  vm.runInContext(viewerSrc, ctx);
  assert(window.PdmModelViewer, "the viewer publishes itself on window");
  return window.PdmModelViewer;
}
// A unit cube as an OBJ triangle soup (12 triangles), with and without normals.
const CUBE_V = "v 0 0 0\nv 10 0 0\nv 10 20 0\nv 0 20 0\nv 0 0 30\nv 10 0 30\nv 10 20 30\nv 0 20 30\n";
const CUBE_F = "f 1 2 3 4\nf 5 6 7 8\nf 1 2 6 5\nf 2 3 7 6\nf 3 4 8 7\nf 4 1 5 8\n";

test("parseOBJ reads vertices, fans polygons and computes the bounding box", () => {
  const api = viewerApi();
  const m = api.parseOBJ("# a comment\n" + CUBE_V + CUBE_F);
  assert(m, "the cube parses");
  assert.equal(m.vertices, 8);
  assert.equal(m.triangles, 12, "six quad faces fan into twelve triangles");
  assert.deepEqual(plain(Array.from(m.bbox.min)), [0, 0, 0]);
  assert.deepEqual(plain(Array.from(m.bbox.max)), [10, 20, 30]);
  assert.equal(m.positions.length, 12 * 9);
  assert.equal(m.normals, null, "a soup without vn normals gets flat normals at draw time");
});

test("parseOBJ keeps vn normals and handles v/vt/vn and negative indices", () => {
  const api = viewerApi();
  const withN = api.parseOBJ("vn 0 0 1\nvn 0 1 0\n" + CUBE_V + "f 1//1 2//1 3//1\nf 4//2 1//2 8//2\n");
  assert(withN.normals, "faces referencing vn normals keep them");
  assert.deepEqual(plain(Array.from(withN.normals.slice(0, 3))), [0, 0, 1]);
  const vt = api.parseOBJ("v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nvn 0 0 1\nf 1/1/1 2/2/1 3/3/1\n");
  assert(vt.normals, "the v/vt/vn form reads the normal slot");
  const neg = api.parseOBJ(CUBE_V + "f -3 -2 -1\n");
  assert.equal(neg.triangles, 1, "negative indices count from the end of the pool");
});

test("parseOBJ skips faces it cannot read and reports an empty model as null", () => {
  const api = viewerApi();
  const mixed = api.parseOBJ(CUBE_V + "f 1 2 99\n" + CUBE_F);
  assert.equal(mixed.triangles, 12, "the unusable face is dropped, the rest stands");
  assert.equal(api.parseOBJ("o thing\nusemtl steel\n# nothing else\n"), null, "no triangles: null");
  assert.equal(api.parseOBJ(""), null);
});

test("meshBBox and bboxEdges describe the box", () => {
  const api = viewerApi();
  const box = api.meshBBox(new Float32Array([0, 0, 0, 10, 20, 30]));
  assert.deepEqual(plain(box.extents), [10, 20, 30]);
  const edges = api.bboxEdges(box);
  assert.equal(edges.length, 24, "twelve segments, two vertices each");
  for (const v of edges.flat()) assert(Number.isFinite(v));
});

test("pickTriangle finds the nearest hit and misses cleanly", () => {
  const api = viewerApi();
  const m = api.parseOBJ(CUBE_V + CUBE_F);
  const hit = api.pickTriangle(m.positions, [5, 10, -5], [0, 0, 1]);
  assert(hit, "the ray through the cube hits");
  assert.deepEqual(plain(hit.point.map(v => Math.round(v * 1000) / 1000)), [5, 10, 0]);
  assert.equal(api.pickTriangle(m.positions, [50, 50, -5], [0, 0, 1]), null, "a ray past the cube misses");
  const behind = api.pickTriangle(m.positions, [5, 10, 5], [0, 0, -1]);
  assert(behind && behind.t > 0, "a ray from inside the far side hits the near face");
});

test("fmtDim trims a dimension the way the labels show it", () => {
  const api = viewerApi();
  assert.equal(api.fmtDim(120), "120");
  assert.equal(api.fmtDim(1234.5), "1235" );
  assert.equal(api.fmtDim(12.5), "12.5");
  assert.equal(api.fmtDim(12.0), "12");
  assert.equal(api.fmtDim(0.75), "0.75");
  assert.equal(api.fmtDim(0.1), "0.1");
  assert.equal(api.fmtDim(NaN), "?");
});

test("standardViews cover both up axes", () => {
  const api = viewerApi();
  const z = api.standardViews("z");
  assert.deepEqual(plain(z.front.dir), [0, -1, 0], "the Z-up front looks from -Y");
  assert.deepEqual(plain(z.top.dir), [0, 0, 1]);
  const y = api.standardViews("y");
  assert.deepEqual(plain(y.front.dir), [0, 0, 1], "the Y-up front looks from +Z");
  assert.deepEqual(plain(y.top.dir), [0, 1, 0]);
  for (const v of Object.values(z)) assert.equal(v.dir.length, 3);
});

// ── the portal's side of the 3D preview ────────────────────────────────────
const RENDER_FNS = ["renderVersionPreview", "setupPanzoom", "kindInfo", "kindSvg", "sourceFilename", "extOf",
  "esc", "fillPreviewSide", "renderDimsPanel", "measurementFacts", "fmtNum", "modelExportable",
  "modelExportPanel", "mountModelViewer", "regenerateVersionModel", "waitForVersionJob",
  // The shared length formatting (Settings › Units): the dims panel and the
  // viewer's overlay labels go through them.
  "unitsState", "displayUnit", "unitsPrecision", "lenNum", "fmtVol", "fmtMass", "fmtLen"];
const RENDER_CONSTS = ["CAD_EXTS", "GCODE_EXTS", "CONVERTIBLE_EXTS", "MODEL_EXPORT_EXTS"];

function renderHarness(vv, d, extra){
  const document = fakeDocument();
  const canvas = document.createElement("div"), port = document.createElement("div");
  const ctlGroup = document.createElement("div"); port.appendChild(ctlGroup);
  const hint = document.createElement("div");
  // The side slots hang off the body: the export button's job wait checks that
  // its button is still connected, as it is on a real page.
  const sideBox = document.createElement("div"), dimsBox = document.createElement("div");
  document.body.appendChild(sideBox); document.body.appendChild(dimsBox);
  const calls = [], toasts = [], reloads = [];
  const fetches = [];
  const globals = Object.assign({
    document, TOKEN:"t",
    Blob: class { constructor(p, o){ this.type = (o || {}).type; } },
    URL: { createObjectURL: () => "blob:r", revokeObjectURL: () => {} },
    api: async (m, u) => { calls.push(m + " " + u); return new Uint8Array([1]); },
    fetch: async (u, o) => {
      fetches.push(u);
      if (u.endsWith("/model")) return { ok:true, text: async () => CUBE_V + CUBE_F };
      if (u.endsWith("/thumbnail")) return { ok:true, blob: async () => ({}) };
      return { ok:true, blob: async () => ({}) };
    },
    PdmEditors: { preview: () => () => {} },
    isRole: () => false,
    toast: (m, k) => toasts.push([m, k]),
    window: {},
    setTimeout: () => 0,
  }, extra || {});
  const ctx = loadFunctions(RENDER_FNS, globals, RENDER_CONSTS);
  const host = { canvas, port, hint, ctlGroup, urls: [], sideBox, dimsBox, itemId: "i1",
    reload: async () => { reloads.push(1); } };
  const run = (mode) => ctx.renderVersionPreview(mode === undefined ? host : Object.assign({}, host, { mode }), vv, d || { item:{ part_number:"BE-1" } });
  return { ctx, canvas, port, ctlGroup, hint, sideBox, dimsBox, calls, toasts, reloads, fetches, host, run };
}
const scVv = o => Object.assign({ id:"v1", seq:1, mime_type:"", filename:"part.sc", size_bytes:100,
  author_name:"ann", committed_at:"2026-12-01T10:00:00Z", thumbnail_sha256:null, thumbnail_error:null,
  model_sha256:null, model_error:null, native_format:null }, o || {});

test("modelExportable mirrors the server's preview plan", () => {
  const ctx = loadFunctions(["modelExportable", "extOf", "sourceFilename"], {}, RENDER_CONSTS);
  const d = { file:{ filename:"part.sc" } };
  for (const name of ["part.sc", "gear.step", "mesh.obj", "part.3mf", "asm.iam", "body.sldprt", "x.f3d"]) {
    assert(ctx.modelExportable({ filename:name }, d), name + " is exportable");
  }
  for (const name of ["doc.pdf", "plate.dxf", "notes.txt", "op.nc", "photo.png"]) {
    assert(!ctx.modelExportable({ filename:name }, d), name + " is not");
  }
  assert(ctx.modelExportable({ filename:null }, { file:{ filename:"a.step" } }), "the item's file name stands in");
});

test("measurementFacts read the design.analyze JSON leniently", () => {
  const ctx = loadFunctions(["measurementFacts"], {});
  const facts = ctx.measurementFacts;
  assert.equal(facts(null), null);
  assert.equal(facts({ skipped:true, reason:"no CLI" }), null, "a skipped analysis has no facts");
  assert.equal(facts("text"), null);
  const deep = facts({ total:{ volume_mm3:1234, mass_g:56 }, body_count:2 });
  assert.equal(deep.vol, 1234);
  assert.deepEqual(plain(deep.mass), { v:56, u:"g" });
  assert.equal(deep.bodies, 2);
  const flat = facts({ volume:5, mass_kg:0.2, bodies:[{}, {}] });
  assert.equal(flat.vol, 5);
  assert.deepEqual(plain(flat.mass), { v:0.2, u:"kg" });
  assert.equal(flat.bodies, 2, "the body list length counts when no body_count is stored");
  assert.equal(facts({ timeline:[{ type:"Sketch" }] }), null, "an analysis without measurements shows nothing");
});

test("the dimensions panel shows the box, the mesh and the analysis facts", () => {
  const document = fakeDocument();
  const box = document.createElement("div");
  const ctx = loadFunctions(["renderDimsPanel", "measurementFacts", "fmtNum", "esc",
    "unitsState", "displayUnit", "unitsPrecision", "lenNum", "fmtVol", "fmtMass"], { document }, RENDER_CONSTS);
  const vv = scVv({ measurements:{ total:{ volume_mm3:98765 }, mass_g:432, body_count:1 } });
  ctx.renderDimsPanel(box, vv, {}, { extents:[120, 45.5, 62], triangles:1234 });
  assert.match(box.innerHTML, /Dimensions/);
  assert.match(box.innerHTML, /120 × 45\.5 × 62 mm/, "the bounding box comes first");
  assert.match(box.innerHTML, /1,234 triangles/);
  assert.match(box.innerHTML, /98,765 mm³/);
  assert.match(box.innerHTML, /432 g/);
  // The panel empties when there is nothing to show.
  const empty = document.createElement("div");
  ctx.renderDimsPanel(empty, scVv(), {}, null);
  assert.equal(empty.innerHTML, "");
  // Without a mesh the analysis facts still show.
  const onlyFacts = document.createElement("div");
  ctx.renderDimsPanel(onlyFacts, vv, {}, null);
  assert.match(onlyFacts.innerHTML, /98,765 mm³/);
  assert.doesNotMatch(onlyFacts.innerHTML, /Bounding box/);
});

test("the dimensions panel reads inches when the display unit is inches", () => {
  const document = fakeDocument();
  const box = document.createElement("div");
  // The units a member gets: inches to display (Settings › Units or their own
  // override); the helpers read them through UNITS.
  const ctx = loadFunctions(["renderDimsPanel", "measurementFacts", "fmtNum", "esc",
    "unitsState", "displayUnit", "unitsPrecision", "lenNum", "fmtVol", "fmtMass"],
    { document, UNITS: { display: "in", precision: { mm: 2, in: 3 } } }, RENDER_CONSTS);
  const vv = scVv({ measurements:{ total:{ volume_mm3:16387.064 }, mass_g:453.59237 } });
  ctx.renderDimsPanel(box, vv, {}, { extents:[25.4, 50.8, 2.54], triangles:8 });
  assert.match(box.innerHTML, /1 × 2 × 0\.1 in/, "lengths read in inches");
  assert.match(box.innerHTML, /1 in³/, "volume reads in cubic inches");
  assert.match(box.innerHTML, /1 lb/, "mass reads in pounds");
  assert.doesNotMatch(box.innerHTML, /mm/, "no millimetre strings remain");
  // One decimal place for inches, as the precision setting says.
  const box2 = document.createElement("div");
  const ctx2 = loadFunctions(["renderDimsPanel", "measurementFacts", "fmtNum", "esc",
    "unitsState", "displayUnit", "unitsPrecision", "lenNum", "fmtVol", "fmtMass"],
    { document, UNITS: { display: "in", precision: { mm: 2, in: 1 } } }, RENDER_CONSTS);
  ctx2.renderDimsPanel(box2, scVv(), {}, { extents:[25.4, 25.4, 25.4] });
  assert.match(box2.innerHTML, /1 × 1 × 1 in/);
});

test("a version with a model mounts the 3D viewer and fills the dimensions panel", async () => {
  const mounted = [];
  const h = renderHarness(scVv({ model_sha256:"aa", thumbnail_sha256:"bb" }), null, {
    window: { PdmModelViewer: { mount: (container, opts) => {
      const viewer = { dispose(){}, dims: () => null };
      mounted.push({ container, opts, viewer });
      // The real viewer reports its bounding box as soon as the mesh is parsed.
      opts.onDims({ extents:[120, 45, 62], bbox:{ min:[0,0,0], max:[120,45,62] }, triangles:12, vertices:8, unit:"mm" });
      return viewer;
    } } },
  });
  await h.run();
  assert(h.fetches.includes("/versions/v1/model"), "the model comes from its route");
  assert.equal(mounted.length, 1, "the viewer mounts once");
  assert.match(mounted[0].opts.text, /^v 0 0 0/, "the OBJ text is handed to the viewer");
  // The overlay labels (bounding box, measure) read the portal's display unit
  // through its one length formatter.
  assert.equal(typeof mounted[0].opts.fmtLen, "function", "the viewer gets a length formatter");
  assert.equal(mounted[0].opts.fmtLen(25.4), "25.4 mm", "the formatter reads the display unit");
  assert(h.ctlGroup._classes.has("hidden"), "the 3D viewer brings its own controls");
  assert.match(h.dimsBox.innerHTML, /120 × 45 × 62 mm/, "the dimensions panel follows the mesh");
  const toggle = byText(h.sideBox, /Show rendered image/);
  assert(toggle, "the side offers the rendered image instead");
  // A measurement keeps the panel in step.
  mounted[0].opts.onMeasures([{ a:[0,0,0], b:[1,0,0], dist:1 }]);
  assert(byText(h.sideBox, /Show rendered image/), "the toggle survives a measurement");
  // The next render disposes the viewer it replaces.
  let disposed = 0;
  const h2 = renderHarness(scVv({ model_sha256:"aa" }));
  h2.ctx.window.PdmModelViewer = { mount: () => ({ dispose(){ disposed++; }, dims: () => null }) };
  await h2.run();
  await h2.run();
  assert.equal(disposed, 1, "the first render's viewer is disposed before the second mounts");
});

test("the 3D/image toggle switches surfaces and the image path stays whole", async () => {
  const h = renderHarness(scVv({ model_sha256:"aa", thumbnail_sha256:"bb" }));
  h.ctx.window.PdmModelViewer = { mount: () => ({ dispose(){}, dims: () => null }) };
  await h.run();
  assert(h.ctlGroup._classes.has("hidden"), "the 3D surface hides the zoom column");
  const toggle = byText(h.sideBox, /Show rendered image/);
  assert(toggle, "the toggle is offered");
  toggle.onclick();
  await tick(); await tick();
  assert.equal(h.host.mode, "2d", "the toggle remembers the choice on the host");
  assert(h.fetches.includes("/versions/v1/thumbnail"), "the rendered image is read");
  assert(!h.ctlGroup._classes.has("hidden"), "the image brings the zoom column back");
  assert(!byText(h.sideBox, /Show rendered image/), "and offers the 3D model back");
  const back = byText(h.sideBox, /Show 3D model/);
  assert(back, "the 3D model is offered again");
  // Forced 2D never mounts the viewer, even with a model.
  const h2 = renderHarness(scVv({ model_sha256:"aa", thumbnail_sha256:"bb" }));
  let mounts = 0;
  h2.ctx.window.PdmModelViewer = { mount: () => { mounts++; return { dispose(){}, dims: () => null }; } };
  await h2.run("2d");
  assert.equal(mounts, 0, "mode 2d skips the viewer");
});

test("a version without a model offers the export to editors and says when one runs", async () => {
  // No button for a viewer.
  const anon = renderHarness(scVv());
  await anon.run();
  assert(!byText(anon.sideBox, /Export 3D model/), "a viewer sees nothing to queue");
  // A button for an editor, once the job list says none runs.
  const editor = renderHarness(scVv(), null, {
    isRole: () => true,
    api: async (m, u) => {
      if (u === "/jobs?active=1") return { jobs: [] };
      return new Uint8Array([1]);
    },
  });
  await editor.run();
  const btn = byText(editor.sideBox, /Export 3D model/);
  assert(btn, "an editor can queue the export");
  // While one runs, a chip stands in for the button.
  const running = renderHarness(scVv(), null, {
    isRole: () => true,
    api: async (m, u) => {
      if (u === "/jobs?active=1") return { jobs: [{ kind:"preview.model", payload:{ version_id:"v1" }, status:"running" }] };
      return new Uint8Array([1]);
    },
  });
  await running.run();
  assert(byText(running.sideBox, /3D model export is running/), "the running export is announced");
  assert(!byText(running.sideBox, /Export 3D model/), "and no second button is offered");
  // A job for another version does not count.
  const other = renderHarness(scVv(), null, {
    isRole: () => true,
    api: async (m, u) => {
      if (u === "/jobs?active=1") return { jobs: [{ kind:"preview.model", payload:{ version_id:"other" }, status:"running" }] };
      return new Uint8Array([1]);
    },
  });
  await other.run();
  assert(byText(other.sideBox, /Export 3D model/), "another version's job leaves this button alone");
  // A file type the server cannot export never offers it (a DWG reaches the CAD
  // branch of the preview but is not in the server's export plan).
  const dwg = renderHarness(Object.assign(scVv(), { filename:"part.dwg" }), null, { isRole: () => true });
  await dwg.run();
  assert(!byText(dwg.sideBox, /Export 3D model/), "a DWG has no model to export");
});

test("the export button queues the job and reloads the preview when it lands", async () => {
  const posted = [];
  const h = renderHarness(scVv(), null, {
    isRole: () => true,
    api: async (m, u) => {
      if (u === "/jobs?active=1") return { jobs: [] };
      if (m === "POST" && u === "/versions/v1/model"){ posted.push(u); return { job:{ id:"j1" } }; }
      if (u === "/jobs/j1") return { job:{ id:"j1", status:"done" } };
      return new Uint8Array([1]);
    },
  });
  await h.run();
  const btn = byText(h.sideBox, /Export 3D model/);
  assert(btn, "the button is there");
  btn.onclick();
  await tick(); await tick(); await tick();
  assert.deepEqual(posted, ["/versions/v1/model"], "the export is queued on the version");
  assert.equal(h.reloads.length, 1, "the preview reloads once the job is done");
  // A failed job surfaces its error as a toast.
  const h2 = renderHarness(scVv(), null, {
    isRole: () => true,
    api: async (m, u) => {
      if (u === "/jobs?active=1") return { jobs: [] };
      if (m === "POST") return { job:{ id:"j2" } };
      if (u === "/jobs/j2") return { job:{ id:"j2", status:"dead", last_error:"the CLI could not open the file" } };
      return new Uint8Array([1]);
    },
  });
  await h2.run();
  const btn2 = byText(h2.sideBox, /Export 3D model/);
  btn2.onclick();
  await tick(); await tick(); await tick();
  assert(h2.toasts.some(t => /the CLI could not open the file/.test(t[0])), "the failure is reported");
  assert.equal(h2.reloads.length, 0, "and nothing reloads");
});

test("a model that fails to load says so and keeps the download", async () => {
  const h = renderHarness(scVv({ model_sha256:"aa" }));
  h.ctx.window.PdmModelViewer = { mount: () => ({ dispose(){}, dims: () => null }) };
  vm.runInContext("fetch = async u => { if (u.endsWith('/model')) return { ok:false, status:404 }; return { ok:true, blob: async () => ({}) }; };", h.ctx);
  await h.run();
  assert.match(h.canvas.innerHTML, /3D model is not available/, "the 404 reason is shown in place");
  assert.match(h.canvas.innerHTML, /download the file/);
});

test("without WebGL the preview falls back to the rendered image", async () => {
  const h = renderHarness(scVv({ model_sha256:"aa", thumbnail_sha256:"bb" }));
  h.ctx.window.PdmModelViewer = { mount: () => null };
  await h.run();
  assert(h.fetches.includes("/versions/v1/thumbnail"), "the image is read instead");
  assert(byTag(h.canvas, "IMG"), "the rendered preview shows");
  assert(!h.ctlGroup._classes.has("hidden"), "the image's zoom column is back");
});