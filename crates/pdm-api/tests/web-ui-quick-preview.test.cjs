// Quick preview in the vault browser: the Preview menu entry, the shared preview
// renderer and the quick preview dialog.
// Run with: node --test crates/pdm-api/tests/web-ui-quick-preview.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8").replace(/\r\n/g, "\n");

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
    // A top-level const can sit between two functions and come along with the slice;
    // var keeps a redeclaration (with the consts block above) legal.
    const text = app.slice(asyncStart, end < 0 ? app.length : start + end).replace(/^const /gm, "var ");
    vm.runInContext(text, context);
  }
  return context;
}
const plain = x => JSON.parse(JSON.stringify(x));
const tick = () => new Promise(r => setImmediate(r));

// ── a small DOM stand-in: enough for the preview dialog and the renderers ──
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
  showModal(){ this.open = true; }
  close(){ this.open = false; this.dispatch("close"); }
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
// Find the first element under root matching a predicate.
function find(root, pred){ return root.all().find(pred) || null; }
const byClass = (root, cls) => find(root, e => e._classes.has(cls));
const byTag = (root, tag) => find(root, e => e.tagName === tag);

// ── the item a quick preview shows ───────────────────────────────────────
function version(o){ return Object.assign({ id:"v1", seq:1, mime_type:"", filename:null, size_bytes:100,
  author_name:"ann", committed_at:"2026-11-01T10:00:00Z", thumbnail_sha256:null, thumbnail_error:null,
  derived_solidcraft_sha256:null, native_format:null, commit_message:null }, o); }
function itemAnswer(o){
  const versions = o.versions || [];
  return { item: Object.assign({ id:"i1", part_number:"BE-1", description:"Bracket",
    filename: versions[0] ? versions[0].filename : null,
    mime_type: versions[0] ? versions[0].mime_type : null }, o.item || {}),
    path:null, file: o.file || null, lock:null, lease:null,
    versions, head_version: o.head === null ? null : (o.head || versions[0] || null) };
}

// A harness around quickPreview + the real renderer, with the server stubbed.
function previewHarness(answer, extra){
  const document = fakeDocument();
  const opener = document.createElement("button"); document.body.appendChild(opener); opener.focus();
  const calls = [], revoked = [], toasts = [], downloads = [], opened = [], scWebs = [], disposed = [];
  let urlN = 0;
  const globals = Object.assign({
    document, TOKEN:"t",
    api: async (method, url) => {
      calls.push(method + " " + url);
      if (typeof answer === "function") return answer(method, url, calls);
      if (url.startsWith("/items/")) return answer;
      if (url.includes("/blob")) return new Uint8Array([1, 2, 3]);
      throw new Error("unexpected route " + url);
    },
    fetch: async url => { calls.push("FETCH " + url); return { ok:true, blob: async () => ({}), arrayBuffer: async () => new Uint8Array() }; },
    URL: { createObjectURL: () => "blob:" + (++urlN), revokeObjectURL: u => revoked.push(u) },
    Blob: class { constructor(parts, o){ this.parts = parts; this.type = (o || {}).type; } },
    toast: (m, k) => toasts.push([m, k]),
    downloadDesign: async (p, n) => { downloads.push([p, n]); },
    openDetail: id => { opened.push(id); },
    openSolidcraftWeb: (id, vid) => { scWebs.push([id, vid]); },
    PdmEditors: { forFile: () => null, preview: o => { disposed.push(o); return () => disposed.push("dispose"); } },
    isRole: () => false,
    window: {},
    // The tool gating (Settings › System Install switches) is off: every tool offered.
    toolOn: () => true, webEditorFor: () => null,
    setTimeout: () => 0, clearTimeout: () => {},
  }, extra);
  const ctx = loadFunctions(["quickPreview", "renderVersionPreview", "setupPanzoom", "kindInfo", "kindSvg",
    "kindBadge", "sourceFilename", "versionDownloadName", "extOf", "convertibleByName", "nativeConversionAllowed",
    "isNativeDesign", "solidcraftWebOpenable", "itemName", "bytes", "fmtTime", "esc",
    "fillPreviewSide", "renderDimsPanel", "measurementFacts", "fmtNum", "modelExportable",
    "modelExportPanel", "mountModelViewer", "regenerateVersionModel",
    "unitsState", "displayUnit", "unitsPrecision", "lenNum", "fmtVol", "fmtMass", "fmtLen"], globals,
    ["CONVERTIBLE_EXTS", "CAD_EXTS", "GCODE_EXTS", "MODEL_EXPORT_EXTS"]);
  const dialog = () => document.body.children.find(c => c.tagName === "DIALOG") || null;
  return { ctx, document, opener, calls, revoked, toasts, downloads, opened, scWebs, disposed, dialog };
}

// ── the menu entry ───────────────────────────────────────────────────────
test("the Preview menu entry opens the quick preview of the item", () => {
  const seen = [];
  const ctx = loadFunctions(["itemMenuEntries", "canHardDelete"], {
    isRole: () => true, ME:{}, ROUTE:{ name:"items" }, DETAIL:{}, PMAP:{}, myName: () => "Me",
    PdmEditors:{ forFile: () => null }, convertibleByName: () => false,
    toolOn: () => true, webEditorFor: () => null,
    quickPreview: id => seen.push(id),
  });
  const entries = ctx.itemMenuEntries({ id:"i1", part_number:"BE-1", project_id:"p1",
    head_version_seq:2, lifecycle_state:"wip", archived_at:null, locked_by:null });
  const pv = entries.find(e => e !== "sep" && e.label === "Preview");
  assert(pv, "the menu offers Preview");
  pv.act();
  assert.deepEqual(seen, ["i1"]);
  // The item's own page keeps its Preview tab: no duplicate entry there.
  const onPage = loadFunctions(["itemMenuEntries", "canHardDelete"], {
    isRole: () => true, ME:{}, ROUTE:{ name:"detail" }, DETAIL:{ id:"i1" }, PMAP:{}, myName: () => "Me",
    PdmEditors:{ forFile: () => null }, convertibleByName: () => false,
    toolOn: () => true, webEditorFor: () => null,
    quickPreview: () => assert.fail("no Preview entry on the item page"),
  }).itemMenuEntries({ id:"i1", part_number:"BE-1", project_id:"p1", head_version_seq:2,
    lifecycle_state:"wip", archived_at:null, locked_by:null });
  assert(!onPage.some(e => e !== "sep" && e.label === "Preview"));
});

// ── the shared renderer: one viewer per file kind ────────────────────────
function renderHarness(vv, d){
  const document = fakeDocument();
  const canvas = document.createElement("div"), port = document.createElement("div");
  const ctlGroup = document.createElement("div"); port.appendChild(ctlGroup);
  const hint = document.createElement("div");
  const calls = [], revoked = [], urls = [];
  const ctx = loadFunctions(["renderVersionPreview", "setupPanzoom", "kindInfo", "kindSvg",
    "sourceFilename", "esc", "fillPreviewSide", "renderDimsPanel", "measurementFacts", "fmtNum",
    "modelExportable", "modelExportPanel", "mountModelViewer", "regenerateVersionModel",
    "unitsState", "displayUnit", "unitsPrecision", "lenNum", "fmtVol", "fmtMass", "fmtLen"], {
      document, TOKEN:"t", Blob: class { constructor(p, o){ this.type = (o || {}).type; } },
      URL: { createObjectURL: () => "blob:r" + (urls.length + 1), revokeObjectURL: u => revoked.push(u) },
      api: async (m, u) => { calls.push(m + " " + u); return new Uint8Array([1]); },
      fetch: async u => { calls.push("FETCH " + u); return { ok:true, blob: async () => ({}) }; },
      PdmEditors: { preview: () => () => calls.push("disposes") },
      isRole: () => false,
      window: {},
      toolOn: () => true,
      setTimeout: () => 0,
    }, ["CAD_EXTS", "GCODE_EXTS", "MODEL_EXPORT_EXTS"]);
  const run = () => ctx.renderVersionPreview({ canvas, port, hint, ctlGroup, urls }, vv, d || { item:{ part_number:"BE-1" } });
  return { ctx, canvas, port, ctlGroup, hint, calls, revoked, urls, run };
}
const imageVv = () => version({ mime_type:"image/png", filename:"bracket.png", thumbnail_sha256:"aa" });
const pdfVv = () => version({ mime_type:"application/pdf", filename:"drawing.pdf" });
const dxfVv = () => version({ mime_type:"application/dxf", filename:"plate.dxf" });
const scVv = () => version({ filename:"part.sc" });

test("an image version renders as a pannable image and says how to move it", async () => {
  const h = renderHarness(imageVv());
  await h.run();
  assert.deepEqual(h.calls, ["GET /versions/v1/blob"], "the image comes from the version's blob route");
  const img = byTag(h.canvas, "IMG");
  assert(img, "the canvas holds an image");
  assert.match(img.src, /^blob:/);
  assert.equal(img.alt, "preview");
  assert.equal(h.hint.textContent, "Image. Drag to pan, scroll to zoom.");
  assert(!h.ctlGroup._classes.has("hidden"), "the zoom buttons stay for an image");
});

test("a PDF version opens in the browser's viewer and hides the zoom buttons", async () => {
  const h = renderHarness(pdfVv());
  await h.run();
  assert.deepEqual(h.calls, ["GET /versions/v1/blob"]);
  const frame = byTag(h.canvas, "IFRAME");
  assert(frame, "the canvas holds the PDF viewer");
  assert.match(frame.src, /^blob:/);
  assert.equal(frame.title, "PDF preview");
  assert(h.ctlGroup._classes.has("hidden"), "the PDF viewer brings its own controls");
});

test("a DXF version draws in CADCraft and keeps a dispose handle", async () => {
  const h = renderHarness(dxfVv());
  await h.run();
  assert(h.ctx.DXF_PREVIEW_DISPOSE, "the preview keeps its dispose function");
  assert(h.ctlGroup._classes.has("hidden"), "CADCraft brings its own tools");
  // A second render disposes the first DXF preview.
  await h.run();
  assert(h.calls.includes("disposes"), "the first DXF preview is disposed before the next one");
  assert(h.ctx.DXF_PREVIEW_DISPOSE, "a new DXF render replaces the old one");
});

test("a design shows its rendered preview, or says why there is none", async () => {
  const withThumb = renderHarness(version({ filename:"part.sc", thumbnail_sha256:"aa" }));
  await withThumb.run();
  assert(withThumb.calls.some(c => c === "FETCH /versions/v1/thumbnail"), "the thumbnail comes from its route");
  const img = byTag(withThumb.canvas, "IMG");
  assert(img && img._classes.has("model-preview"), "the rendered preview is an image");

  const failed = renderHarness(version({ filename:"part.sc", thumbnail_error:"the CLI could not open the file" }));
  await failed.run();
  assert.match(failed.canvas.innerHTML, /No rendered preview for v1\./);
  assert.match(failed.canvas.innerHTML, /the CLI could not open the file/);
  assert.match(failed.canvas.innerHTML, /download the file/);

  const pending = renderHarness(scVv());
  await pending.run();
  assert.match(pending.canvas.innerHTML, /No preview yet for v1\./);
  assert.match(pending.canvas.innerHTML, /The server renders a preview image and exports a 3D model for CAD files/);
});

test("a failed read shows the error in place, not an empty surface", async () => {
  const h = renderHarness(imageVv(), { item:{ part_number:"BE-1" } });
  h.ctx.api = async () => { throw new Error("the file is gone"); };
  // renderVersionPreview closes over the context's api; replace it there.
  vm.runInContext("api = async () => { throw new Error('the file is gone'); };", h.ctx);
  await h.run();
  assert.match(h.canvas.innerHTML, /Preview failed: the file is gone/);
  assert.match(h.canvas.innerHTML, /download the file/);
});

test("a new render revokes the object URLs of the one it replaces", async () => {
  const h = renderHarness(imageVv());
  await h.run();
  assert.equal(h.urls.length, 1);
  await h.run();
  assert.deepEqual(h.revoked, ["blob:r1"], "the first render's URL is revoked once its markup is gone");
  assert.equal(h.urls.length, 1, "only the new URL is kept");
});

// ── the quick preview dialog ─────────────────────────────────────────────
const imageAnswer = itemAnswer({ versions:[
  version({ id:"v2", seq:2, mime_type:"image/png", filename:"bracket.png", size_bytes:2200,
    committed_at:"2026-12-01T10:00:00Z" }),
  version({ id:"v1", seq:1, mime_type:"image/png", filename:"bracket.png", size_bytes:2100 }),
], head: version({ id:"v2", seq:2, mime_type:"image/png", filename:"bracket.png", size_bytes:2200,
  committed_at:"2026-12-01T10:00:00Z" }), file:{ filename:"bracket.png", mime_type:"image/png" } });

test("the quick preview opens the item and previews its head version", async () => {
  const h = previewHarness(imageAnswer);
  await h.ctx.quickPreview("i1");
  assert.deepEqual(h.calls.slice(0, 2), ["GET /items/i1", "GET /versions/v2/blob"],
    "the dialog reads the item and the head version's bytes");
  const dlg = h.dialog();
  assert(dlg, "a dialog opens");
  assert.equal(dlg.open, true, "it is a modal dialog");
  assert.match(dlg.attrs["aria-labelledby"], /-t$/, "the title is announced");
  const title = find(dlg, e => e.tagName === "H3");
  assert.equal(title.textContent, "Bracket · BE-1");
  const sel = byTag(dlg, "SELECT");
  assert(sel, "a version picker lists the stored versions");
  assert.equal(sel.value, "v2", "the head version is chosen");
  assert.equal(sel.children.length, 2);
  const lab = find(dlg, e => e.tagName === "LABEL");
  assert.equal(lab.htmlFor, sel.id, "the picker has a visible label");
  const img = byTag(dlg, "IMG");
  assert(img, "the head version's image renders in place");
  assert.equal(h.document.activeElement, sel, "focus moves into the dialog");
});

test("the version picker previews another stored version and downloads the chosen one", async () => {
  const h = previewHarness(imageAnswer);
  await h.ctx.quickPreview("i1");
  const dlg = h.dialog();
  const sel = byTag(dlg, "SELECT");
  sel.value = "v1";
  sel.onchange();
  await tick(); await tick();
  assert(h.calls.includes("GET /versions/v1/blob"), "the older version's bytes are read");
  assert(byTag(dlg, "IMG"), "the older version renders too");
  const dl = find(dlg, e => e.tagName === "BUTTON" && /Download/.test(e.innerHTML));
  assert(dl, "the preview offers a download");
  dl.onclick();
  await tick();
  assert.deepEqual(h.downloads, [["/versions/v1/blob", "bracket-v1.png"]],
    "the download names the version and reads the same route the preview uses");
});

test("a PDF file previews in the dialog with the browser's viewer", async () => {
  const answer = itemAnswer({ versions:[pdfVv()], head:pdfVv(), file:{ filename:"drawing.pdf", mime_type:"application/pdf" } });
  const h = previewHarness(answer);
  await h.ctx.quickPreview("i1");
  const dlg = h.dialog();
  assert(byTag(dlg, "IFRAME"), "the PDF opens in the dialog");
  assert(!h.calls.some(c => c.includes("thumbnail")), "a PDF needs no rendered preview");
});

test("a design without a rendered preview still offers the SolidCraft web app and the download", async () => {
  const sc = version({ id:"v3", seq:3, filename:"part.sc" });
  const answer = itemAnswer({ versions:[sc], head:sc, file:{ filename:"part.sc" } });
  const h = previewHarness(answer);
  await h.ctx.quickPreview("i1");
  const dlg = h.dialog();
  assert.match(find(dlg, e => e._classes.has("pv-canvas")).innerHTML, /No preview yet for v3\./);
  const scb = find(dlg, e => e.tagName === "BUTTON" && e.textContent === "Edit in SolidCraft web");
  assert(scb, "a design offers the SolidCraft web app to see the real thing");
  scb.onclick();
  assert.deepEqual(h.scWebs, [["i1", "v3"]]);
  const dl = find(dlg, e => e.tagName === "BUTTON" && /Download/.test(e.innerHTML));
  dl.onclick();
  await tick();
  assert.deepEqual(h.downloads, [["/versions/v3/blob", "part-v3.sc"]]);
});

test("an image version offers no SolidCraft web button", async () => {
  const h = previewHarness(imageAnswer);
  await h.ctx.quickPreview("i1");
  const dlg = h.dialog();
  assert(!find(dlg, e => e.tagName === "BUTTON" && /SolidCraft/.test(e.textContent)),
    "only designs open in the CAD app");
});

test("an item without versions says what is missing and disables the download with a reason", async () => {
  const h = previewHarness(itemAnswer({ versions:[], head:null }));
  await h.ctx.quickPreview("i1");
  const dlg = h.dialog();
  assert.match(find(dlg, e => e._classes.has("pv-canvas")).innerHTML, /no file yet/i);
  assert.match(find(dlg, e => e._classes.has("pv-canvas")).innerHTML, /Upload a file or check in a design/);
  assert(!byTag(dlg, "SELECT"), "there is no version to pick");
  const dl = find(dlg, e => e.tagName === "BUTTON" && /Download/.test(e.innerHTML));
  assert.equal(dl.disabled, true);
  assert.match(dl.title, /no file to download/i, "a disabled control says why (S7)");
});

test("Open details closes the preview and goes to the item's page", async () => {
  const h = previewHarness(imageAnswer);
  await h.ctx.quickPreview("i1");
  const dlg = h.dialog();
  const details = find(dlg, e => e.tagName === "BUTTON" && e.textContent === "Open details");
  assert(details);
  details.onclick();
  assert.deepEqual(h.opened, ["i1"]);
  assert(!h.dialog(), "the dialog is gone");
  assert.equal(h.document.activeElement, h.opener, "focus returns to what opened the menu");
});

test("Escape and a backdrop click close the preview, releasing its URLs and viewers", async () => {
  const h = previewHarness(imageAnswer);
  await h.ctx.quickPreview("i1");
  let dlg = h.dialog();
  const canvas = find(dlg, e => e._classes.has("pv-canvas"));
  assert(canvas, "the dialog holds a preview surface");
  // Escape: the dialog's cancel handler closes it without the browser's default.
  let prevented = false;
  dlg.dispatch("cancel", { preventDefault(){ prevented = true; } });
  assert(prevented, "Escape is handled here, not by the browser");
  assert(!h.dialog(), "the dialog is gone");
  assert.equal(h.document.activeElement, h.opener, "focus returns to the opener");
  // The image's object URL is revoked when the dialog closes.
  assert(h.revoked.length >= 1, "the preview's object URL is released");

  // A click on the dimmed backdrop closes it too.
  await h.ctx.quickPreview("i1");
  dlg = h.dialog();
  dlg.onmousedown({ target: dlg });
  assert(!h.dialog(), "a backdrop click closes the preview");
  // A click inside the window does not.
  await h.ctx.quickPreview("i1");
  dlg = h.dialog();
  const inner = find(dlg, e => e._classes.has("modal"));
  dlg.onmousedown({ target: inner });
  assert(h.dialog(), "a click inside keeps the preview open");
});

test("a DXF preview is disposed when the dialog closes", async () => {
  const dxf = version({ id:"v4", seq:4, filename:"plate.dxf" });
  const answer = itemAnswer({ versions:[dxf], head:dxf, file:{ filename:"plate.dxf" } });
  let disposed = 0;
  const h = previewHarness(answer, {
    PdmEditors: { forFile: () => null, preview: () => () => { disposed++; } },
  });
  await h.ctx.quickPreview("i1");
  assert(h.ctx.DXF_PREVIEW_DISPOSE, "CADCraft holds the DXF preview");
  const dlg = h.dialog();
  find(dlg, e => e.tagName === "BUTTON" && e.className === "modal-x").onclick();
  assert.equal(disposed, 1, "closing the dialog disposes the DXF preview");
  assert.equal(h.ctx.DXF_PREVIEW_DISPOSE, null);
});

test("a failed item read reports the error instead of opening an empty dialog", async () => {
  const h = previewHarness(() => { throw new Error("item not found"); });
  await h.ctx.quickPreview("i1");
  assert.deepEqual(h.toasts, [["Could not open the preview: item not found", "err"]]);
  assert(!h.dialog());
});

test("the quick preview reads only the item page's own signed routes", async () => {
  // The access rules live server-side on these routes; the dialog must not reach around them.
  const h = previewHarness(imageAnswer);
  await h.ctx.quickPreview("i1");
  const routes = h.calls.map(c => c.replace(/\/versions\/[^/]+/, "/versions/{id}"));
  for (const r of routes){
    assert(/^GET \/items\/i1$|^GET \/versions\/\{id\}\/(blob|thumbnail)$|^FETCH \/versions\/\{id\}\/(blob|thumbnail)$/.test(r),
      "unexpected route " + r);
  }
});