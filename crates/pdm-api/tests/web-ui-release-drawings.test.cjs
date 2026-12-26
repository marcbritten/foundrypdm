// Release PDFs in the portal: the Drawings column, the Settings card and the outputs badge.
// Run with: node --test crates/pdm-api/tests/web-ui-release-drawings.test.cjs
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

const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;","\"":"&quot;","'":"&#39;"}[c]));

function cellFns(){
  return loadFunctions(["bytes", "revisionDrawingsCell"], { esc });
}

test("a ready release lists one PDF button for each drawing", () => {
  const c = cellFns();
  const html = c.revisionDrawingsCell({ state:"ready", drawings:[
    { output_id:"o1", name:"Bracket A", url:"/releases/r1/drawings/o1", size_bytes:2048 },
    { output_id:"o2", name:"Bracket B", url:"/releases/r1/drawings/o2", size_bytes:4096 },
  ] }, true, "r1");
  assert.equal((html.match(/data-release-pdf=/g) || []).length, 2);
  assert.match(html, />PDF: Bracket A</);
  assert.match(html, />PDF: Bracket B</);
  assert.match(html, /data-release-pdf='\/releases\/r1\/drawings\/o1'/);
  assert.match(html, /title='2\.0 KB'/);
  assert.doesNotMatch(html, /Make PDFs/, "a ready release needs no Make PDFs button");
});

test("pending, failed and none show their words", () => {
  const c = cellFns();
  assert.match(c.revisionDrawingsCell({ state:"pending" }, false, "r1"), /Making PDFs…/);
  const failed = c.revisionDrawingsCell({ state:"failed", error:"renderer exited" }, false, "r1");
  assert.match(failed, />PDFs failed</);
  assert.match(failed, /title='renderer exited'/);
  const none = c.revisionDrawingsCell({ state:"none" }, false, "r1");
  assert.match(none, /—/);
  assert.doesNotMatch(none, /PDFs failed|Making PDFs/);
});

test("an admin sees Make PDFs for none and failed, with the revision id", () => {
  const c = cellFns();
  const none = c.revisionDrawingsCell({ state:"none" }, true, "r1");
  assert.match(none, /data-release-make-pdfs='r1'[^>]*>Make PDFs</);
  const failed = c.revisionDrawingsCell({ state:"failed", error:"x" }, true, "r7");
  assert.match(failed, /data-release-make-pdfs='r7'/);
});

test("Make PDFs never shows for a non-admin", () => {
  const c = cellFns();
  for (const d of [{ state:"none" }, { state:"failed", error:"x" }]){
    assert.doesNotMatch(c.revisionDrawingsCell(d, false, "r1"), /Make PDFs|data-release-make-pdfs/);
  }
});

function settingsHarness(api, canEdit){
  const els = new Map();
  const $ = id => { if (!els.has(id)) els.set(id, { id, checked:false, disabled:false, textContent:"" }); return els.get(id); };
  const box = { innerHTML:"" };
  const notes = [], calls = [];
  const c = loadFunctions(["releaseDrawingPdfCard"], {
    $, esc, toast: (m, k) => notes.push([m, k]),
    api: async (method, url, body) => { calls.push({ method, url, body }); return api(method, url, body); } });
  return { c, $, box, notes, calls, run: () => c.releaseDrawingPdfCard(box, canEdit) };
}

test("the Release PDFs card loads the setting and says its default", async () => {
  const h = settingsHarness(async () => ({ release_drawing_pdf:false }), true);
  await h.run();
  assert.match(h.box.innerHTML, /Make a PDF of each drawing at release/);
  assert.match(h.box.innerHTML, /id='rp-on' type='checkbox'/);
  assert.doesNotMatch(h.box.innerHTML, /id='rp-on' type='checkbox' checked/);
  assert.match(h.box.innerHTML, /Default: off\./);
  assert.equal(h.calls[0].url, "/settings/release-drawing-pdf");
});

test("saving the Release PDFs card sends the checkbox and shows Saved", async () => {
  const h = settingsHarness(async (m, u, body) => m === "PUT" ? { release_drawing_pdf: body.release_drawing_pdf }
    : { release_drawing_pdf:false }, true);
  await h.run();
  h.$("rp-on").checked = true;
  await h.$("rp-save").onclick();
  const put = h.calls.find(x => x.method === "PUT");
  assert.equal(put.url, "/settings/release-drawing-pdf");
  assert.equal(JSON.stringify(put.body), JSON.stringify({ release_drawing_pdf:true }));
  assert.equal(h.$("rp-state").textContent, "Saved");
});

test("the Settings page shows the Release PDFs card", () => {
  assert.match(app, /<div id='release-drawing-pdf'><\/div>/, "viewSettings has no slot for the card");
  assert.match(app, /releaseApprovalCard\(\$\("release-approval"\), canEdit\);\s*releaseDrawingPdfCard\(\$\("release-drawing-pdf"\), canEdit\);/,
    "viewSettings does not call the card");
});

test("the Revisions tab has a Drawings column after Documents", () => {
  assert.match(app, /<th>Documents<\/th><th>Drawings<\/th><th>File<\/th>/);
  assert.match(app, /data-revision-drawings='" \+ esc\(r\.id\) \+ "' class='muted'>/);
});
