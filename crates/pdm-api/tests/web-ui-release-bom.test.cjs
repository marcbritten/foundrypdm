// The BOM of a release in the portal (issue #220): the revisions column, the BOM box and the warnings in the release dialog.
// Run with: node --test crates/pdm-api/tests/web-ui-release-bom.test.cjs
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

const bomNames = ["esc", "fmtDate", "releaseKindOf", "revisionKindCell", "bomWarningText", "bomBoxHTML",
  "bomToolbarHTML", "bomPartRow", "bomNameRow", "bomBranchRows", "bomFlatTable", "bomFileName"];

const release = {
  revision_id: "rev-1",
  item_id: "item-asm",
  part_number: "PN-1<x>",
  label: "A",
  kind: "production",
  version_id: "ver-1",
  version: 1,
  bom_recorded_at: "2026-12-20T10:00:00Z",
  bom_source: "release",
};

const bomPage = {
  release,
  bom: { recorded_at: "2026-12-20T10:00:00Z", source: "release" },
  counts: { parts: 2, drawings: 1, unresolved: 1, warnings: 3 },
  warnings: [
    { code: "child_unreleased", child_item_id: "item-b", part_number: "CH-2", version: 1, name: null },
    { code: "child_obsolete", child_item_id: "item-c", part_number: "CH-3", version: 1, name: null },
    { code: "unresolved_reference", child_item_id: null, part_number: "", version: null, name: "far.sc" },
  ],
  lines: [
    { child_item_id: "item-a", child_version_id: "ver-a", version: 2, name: null, kind: "model", occurrences: 2,
      part_number: "CH-1", description: "Panel", release_id: "rel-a", release_label: "A", release_kind: "production",
      newer_release_label: "B", newer_release_version: 3, has_children: true, references_reported: true, obsolete: false },
    { child_item_id: "item-b", child_version_id: "ver-b", version: 1, name: null, kind: "model", occurrences: 1,
      part_number: "CH-2", description: "", release_id: null, release_label: null, release_kind: null,
      newer_release_label: null, newer_release_version: null, has_children: false, references_reported: false, obsolete: false },
    { child_item_id: null, child_version_id: null, version: null, name: "far.sc", kind: "model", occurrences: 1,
      part_number: "", description: "", release_id: null, release_label: null, release_kind: null,
      newer_release_label: null, newer_release_version: null, has_children: false, references_reported: null, obsolete: false },
  ],
  total: 4,
  offset: 0,
  limit: 3,
};

test("bomWarningText gives each code its plain text, and escapes the name", () => {
  const c = loadFunctions(["esc", "bomWarningText"], {});
  assert.equal(c.bomWarningText({ code: "child_unreleased", part_number: "CH-2" }), "CH-2 has no release");
  assert.equal(c.bomWarningText({ code: "child_preliminary", part_number: "CH-2" }), "CH-2 has only a preliminary release");
  assert.equal(c.bomWarningText({ code: "child_obsolete", part_number: "CH-3" }), "CH-3 is obsolete");
  assert.equal(c.bomWarningText({ code: "unresolved_reference", name: "far.sc", part_number: "" }), "far.sc is not in the PDM");
  assert.equal(c.bomWarningText({ code: "unresolved_reference", name: "<b>x</b>" }), "&lt;b&gt;x&lt;/b&gt; is not in the PDM");
});

test("bomBoxHTML shows the heading, the counts, the warnings and the recorded time", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML(bomPage);
  assert.match(html, /BOM of PN-1&lt;x&gt; revision A/);
  assert.doesNotMatch(html, /PN-1<x>/);
  assert.match(html, /2 parts, 1 drawing, 1 not in the PDM, 3 warnings\./);
  assert.match(html, /Recorded at 2026-12-20 10:00:00 UTC/);
  assert.match(html, /CH-2 has no release/);
  assert.match(html, /CH-3 is obsolete/);
  assert.match(html, /far\.sc is not in the PDM/);
});

test("bomBoxHTML shows the parts table with its links, release and notes", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML(bomPage);
  assert.match(html, /<th>Part number<\/th><th>Description<\/th><th>Version<\/th><th>Quantity<\/th><th>Release<\/th><th>Note<\/th>/);
  assert.match(html, /<a href='#\/items\/item-a'><span class='mono'>CH-1<\/span><\/a>/);
  assert.match(html, /<td>Panel<\/td><td>v2<\/td><td>2<\/td>/);
  assert.match(html, /<td>A Production<\/td>|A Production<\/td>/, "the release shows its label and kind");
  assert.match(html, /Newer release B/);
  assert.match(html, /Has parts/);
  assert.match(html, /<td>None<\/td>/, "a part with no release shows None");
  assert.match(html, /<td class='muted'>Newer release B<br>Has parts<\/td>/);
});

test("bomBoxHTML shows drawings and names in their own tables, and the showing line", () => {
  const c = loadFunctions(bomNames, {});
  const drawingPage = {
    ...bomPage,
    lines: [
      ...bomPage.lines,
      { child_item_id: "item-d", child_version_id: "ver-d", version: 1, name: null, kind: "drawing", occurrences: 1,
        part_number: "DW-<1>", description: "", release_id: null, release_label: null, release_kind: null,
        newer_release_label: null, newer_release_version: null, has_children: false, references_reported: true, obsolete: false },
    ],
    total: 5,
  };
  const html = c.bomBoxHTML(drawingPage);
  assert.match(html, /Drawn sources/);
  assert.match(html, /<th>Part number<\/th><th>Version<\/th><th>Drawings<\/th>/);
  assert.match(html, /DW-&lt;1&gt;/);
  assert.match(html, /Not in the PDM<\/div>/);
  assert.match(html, /<th>Name<\/th><th>Kind<\/th><th>Uses<\/th>/);
  assert.match(html, /<td class='mono'>far\.sc<\/td><td>model<\/td><td>1<\/td>/);
  assert.match(html, /Showing 4 of 5 lines\./);
});

test("bomBoxHTML escapes a part number with a tag", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML({
    ...bomPage,
    release: { ...release, part_number: "<img src=x>" },
    lines: [{ ...bomPage.lines[0], part_number: "<script>" }],
    total: 1,
    warnings: [],
  });
  assert.doesNotMatch(html, /<script>|<img src=x>/);
  assert.match(html, /&lt;script&gt;/);
  assert.match(html, /&lt;img src=x&gt;/);
});

function dialogHarness(bomReply){
  const modals = [];
  const ctx = loadFunctions(["esc", "releaseKindOf", "releaseItem", "releaseItemNow", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
    DETAIL: { id: "item", revs: [], data: { head_version: { id: "v27", seq: 27, author_name: "Ana", committed_at: "2026-11-20T14:05:00Z" }, lock: null } },
    openModal: async (title, fields, opt, extra) => { modals.push({ title, fields, extra }); return null; },
    api: async (method, url) => {
      if (url.includes("/bom?limit=500")) {
        if (bomReply === "fail") throw new Error("down");
        return bomReply;
      }
      if (url.endsWith("?kind=preliminary")) return { label: "P1" };
      if (url.endsWith("/revisions/next")) return { label: "B" };
      return { head_version: { id: "v27", seq: 27 } };
    },
    toast: () => {}, refreshApprovalsBadge() {}, CUR_RELOAD: null,
  });
  return { ctx, modals };
}

test("the release dialog lists the BOM warnings of the version and still opens", async () => {
  const h = dialogHarness(bomPage);
  await h.ctx.releaseItem();
  const note = h.modals[0].extra;
  assert.match(note, /Warnings about the parts of this version:/);
  assert.match(note, /CH-2 has no release/);
  assert.match(note, /far\.sc is not in the PDM/);
  assert.match(note, /Releases v27/, "the dialog keeps its own text");
});

test("the release dialog shows no BOM line when the version has no warnings or the read fails", async () => {
  const none = dialogHarness({ ...bomPage, warnings: [] });
  await none.ctx.releaseItem();
  assert.doesNotMatch(none.modals[0].extra, /Warnings about the parts/);

  const failed = dialogHarness("fail");
  await failed.ctx.releaseItem();
  assert.doesNotMatch(failed.modals[0].extra, /Warnings about the parts/);
  assert.match(failed.modals[0].extra, /Releases v27/);
});

test("the portal wires the BOM column, the BOM box and the release dialog", () => {
  const start = app.indexOf("function tabRevisions(");
  const end = app.indexOf("// ── comments / activity", start);
  const body = app.slice(start, end);
  assert.match(body, /<th>Documents<\/th><th>BOM<\/th><th>File<\/th>/);
  assert.match(body, /r\.bom_recorded_at \? "<button class='small' data-revision-bom='" \+ esc\(r\.id\) \+ "'>View BOM<\/button>" : "—"/);
  assert.match(body, /data-revision-bom/);
  assert.match(body, /showRevisionBom\(box, button\.dataset\.revisionBom\)/);

  const show = app.slice(app.indexOf("async function renderReleaseBom("), app.indexOf("// ── comments / activity", start));
  assert.match(show, /\/releases\/" \+ encodeURIComponent\(revisionId\) \+ "\/bom\?limit=500"/);
  assert.match(show, /id = "revbom"/);

  const dialog = app.slice(app.indexOf("async function releaseItemNow("), app.indexOf("async function releaseItemNow(") + 8000);
  assert.match(dialog, /"\/versions\/" \+ head\.id \+ "\/bom\?limit=500"/);
  assert.match(dialog, /unresolved \+ bomWarn \+ docsNote/);
});

test("bomBoxHTML gives an Open button only to a line with children, a model line too", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML(bomPage);
  assert.match(html, /<button class='small' data-bom-open='ver-a'>Open<\/button>/, "the model line with children has Open");
  assert.doesNotMatch(html, /data-bom-open='ver-b'/, "a line with no children has no Open");
  assert.equal((html.match(/data-bom-open=/g) || []).length, 1);
  const asm = { ...bomPage.lines[1], kind: "assembly", has_children: true, child_version_id: "ver-s", part_number: "SA-1" };
  const html2 = c.bomBoxHTML({ ...bomPage, lines: [asm], total: 1, warnings: [] });
  assert.match(html2, /data-bom-open='ver-s'/, "an assembly with children has Open too");
});

test("bomBranchRows indents the lower rows and gives a name row no Open button", () => {
  const c = loadFunctions(bomNames, {});
  const rows = c.bomBranchRows([bomPage.lines[0], bomPage.lines[2]], 1);
  assert.match(rows, /<tr data-bom-depth='1'><td style='padding-left:28px'><a href='#\/items\/item-a'>/);
  assert.match(rows, /<tr data-bom-depth='1'><td style='padding-left:28px'><span class='mono'>far\.sc<\/span>/);
  assert.doesNotMatch(rows.split("far.sc")[1], /data-bom-open/);
  assert.match(c.bomBranchRows([], 2), /<tr data-bom-depth='2'><td colspan='7' class='dim'>No parts\.<\/td><\/tr>/);
});

test("bomBoxHTML flat view shows one table with quantity and level, and the other button", () => {
  const c = loadFunctions(bomNames, {});
  const flat = {
    ...bomPage,
    lines: [
      { ...bomPage.lines[0], occurrences: 3, quantity: 7, level: 1 },
      { ...bomPage.lines[2], occurrences: 1, quantity: 2, level: 2 },
    ],
    total: 2,
    warnings: [],
  };
  const html = c.bomBoxHTML(flat, "flat");
  assert.match(html, /<th>Part number<\/th><th>Description<\/th><th>Version<\/th><th>Quantity<\/th><th>Release<\/th><th>Level<\/th>/);
  assert.match(html, /<td>7<\/td><td>.*<\/td><td>1<\/td><\/tr>/, "the flat quantity and the level of a part show");
  assert.match(html, /<td><\/td><td><\/td><td>2<\/td><td><\/td><td>2<\/td><\/tr>/, "the quantity and the level of a name show");
  assert.match(html, /<span class='mono'>far\.sc<\/span>/, "a name row shows its name");
  assert.match(html, /data-bom-view='level'>Show levels</);
  assert.match(html, /data-bom-csv='1'>Download CSV</);
  assert.doesNotMatch(html, /data-bom-open=/, "the flat list has no Open buttons");
  assert.doesNotMatch(html, /Drawn sources/);
});

test("the level view has the Show flat list button and the CSV button", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML(bomPage, "level");
  assert.match(html, /data-bom-view='flat'>Show flat list</);
  assert.match(html, /data-bom-csv='1'>Download CSV</);
  assert.equal(c.bomToolbarHTML("flat", false).includes("Download CSV"), false, "a failed read has no CSV button");
});

test("bomFileName follows the server rule and turns other characters into underscores", () => {
  const c = loadFunctions(bomNames, {});
  assert.equal(c.bomFileName({ part_number: "BE-0001", label: "A" }, false), "BE-0001-A-bom.csv");
  assert.equal(c.bomFileName({ part_number: "BE-0001", label: "B" }, true), "BE-0001-B-flat-bom.csv");
  assert.equal(c.bomFileName({ part_number: "PN 1/x", label: "A+1" }, false), "PN_1_x-A_1-bom.csv");
  assert.equal(c.bomFileName({ part_number: "PN", label: null }, false), "PN--bom.csv");
});

test("the flat list escapes a name and a part number", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomFlatTable([
    { child_item_id: null, name: "<b>x</b>", kind: "model", occurrences: 1, quantity: 4, level: 1, part_number: "", description: "" },
    { child_item_id: "item-q", child_version_id: "ver-q", part_number: "Q<1>", description: "", version: 1,
      occurrences: 1, quantity: 3, level: 1, release_label: null, release_kind: null },
  ]);
  assert.doesNotMatch(html, /<b>x<\/b>/);
  assert.match(html, /&lt;b&gt;x&lt;\/b&gt;/);
  assert.match(html, /Q&lt;1&gt;/);
  assert.match(html, /<td>None<\/td>/);
});

test("the BOM page reads the newest production release of the main assembly, or says why it shows none", async () => {
  const out = { html: "", nodes: {} };
  const selectNode = { value: "", onchange: null };
  const body = { innerHTML: "", querySelector: () => null, appendChild(el){ this.child = el; } };
  const v = {
    innerHTML: "",
    querySelector(sel){
      if (sel === "#bom-project") return selectNode;
      if (sel === "#bom-body") return body;
      return null;
    },
  };
  const calls = [];
  const state = { reply: null };
  const ctx = loadFunctions(["esc", "viewBom", "showRevisionBom", "renderReleaseBom", "bomBoxHTML", "bomToolbarHTML", "bomPartRow",
    "bomNameRow", "bomBranchRows", "bomFlatTable", "bomFileName", "bomWarningText", "revisionKindCell", "releaseKindOf", "fmtDate"], {
    PROJECTS: [{ id: "p1", name: "Shop" }, { id: "p2", name: "Empty" }],
    PMAP: { p1: { id: "p1", name: "Shop", main_assembly_id: "asm-1" }, p2: { id: "p2", name: "Empty", main_assembly_id: null } },
    ROUTE: { name: "bom", pid: "p1" },
    document: { createElement: () => ({ id: "", dataset: {}, innerHTML: "", onclick: null, contains: () => true }) },
    loadCommon: async () => {},
    api: async (method, path) => {
      calls.push(path);
      if (path.endsWith("/revisions")) return { revisions: state.revs };
      return state.reply;
    },
    toast: () => {},
  });
  void out;
  // The newest production release, by release time, not by list order.
  state.revs = [
    { id: "rev-old", kind: "production", released_at: "2026-12-01T10:00:00Z" },
    { id: "rev-new", kind: "production", released_at: "2026-12-10T10:00:00Z" },
    { id: "rev-pre", kind: "preliminary", released_at: "2026-12-20T10:00:00Z" },
  ];
  state.reply = { release: { part_number: "PN-1", label: "B" }, counts: {}, warnings: [], lines: [], total: 0, offset: 0, limit: 500 };
  await ctx.viewBom(v);
  assert.ok(calls.some(p => p === "/items/asm-1/revisions"), calls.join(" "));
  assert.ok(calls.some(p => p.startsWith("/releases/rev-new/bom?limit=500")), calls.join(" "));
  assert.ok(!calls.some(p => p.includes("rev-old")));
  assert.match(v.innerHTML, /<option value='p1' selected>Shop<\/option>/);

  // No main assembly.
  ctx.ROUTE.pid = "p2";
  calls.length = 0;
  await ctx.viewBom(v);
  assert.equal(calls.length, 0, "no read without a main assembly");
  assert.match(body.innerHTML, /This project has no main assembly\. Set one in the project settings to see its BOM here\./);

  // A main assembly with no production release.
  ctx.PMAP.p2.main_assembly_id = "asm-2";
  state.revs = [{ id: "rev-pre", kind: "preliminary", released_at: "2026-12-20T10:00:00Z" }];
  await ctx.viewBom(v);
  assert.match(body.innerHTML, /The main assembly has no production release yet\./);

  // No project chosen.
  ctx.ROUTE.pid = "";
  await ctx.viewBom(v);
  assert.match(body.innerHTML, /Choose a project to see its bill of materials\./);
});

test("the Open button shows the lines below and the flat view shows its own message on a 400", async () => {
  const calls = [];
  const ctx = loadFunctions(["esc", "renderReleaseBom", "bomBoxHTML", "bomToolbarHTML", "bomPartRow", "bomNameRow",
    "bomBranchRows", "bomFlatTable", "bomFileName", "bomWarningText", "revisionKindCell", "releaseKindOf", "fmtDate"], {
    api: async (method, path) => {
      calls.push(path);
      if (path.includes("view=flat")) {
        const e = new Error("the flat list has too many lines");
        throw e;
      }
      return { release: { part_number: "PN-1", label: "A" }, counts: {}, warnings: [], total: 1, lines: [
        { child_item_id: "item-a", child_version_id: "ver-a", version: 2, kind: "model", occurrences: 2, part_number: "CH-1",
          description: "Panel", release_label: null, release_kind: null, newer_release_label: null, has_children: true },
      ] };
    },
    toast: () => {},
  });
  const out = { dataset: {}, innerHTML: "", onclick: null };
  await ctx.renderReleaseBom(out, "rev-1", "flat");
  assert.match(calls[0], /\/releases\/rev-1\/bom\?limit=500&view=flat$/);
  assert.match(out.innerHTML, /Could not load the BOM: the flat list has too many lines/);
  assert.match(out.innerHTML, /data-bom-view='level'>Show levels</, "the view buttons stay when the read fails");
  assert.doesNotMatch(out.innerHTML, /Download CSV/);
  assert.equal(out.dataset.view, "flat");
  assert.equal(typeof out.onclick, "function");
});
