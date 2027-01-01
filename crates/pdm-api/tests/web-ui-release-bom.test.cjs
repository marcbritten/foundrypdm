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
// Top-level `const NAME = [...]` arrays from app.js, so tests use the real lists.
function constArray(name){
  const m = app.match(new RegExp("const " + name + " = (\\[[\\s\\S]*?\\]);"));
  assert(m, "missing const " + name);
  return vm.runInNewContext(m[1]);
}

const bomNames = ["esc", "fmtDate", "releaseKindOf", "revisionKindCell", "bomWarningText", "bomBoxHTML",
  "bomToolbarHTML", "bomPartRow", "bomNameRow", "bomBranchRows", "bomFlatTable", "bomFileName",
  "bomTypeText", "bomNotCountedHTML"];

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
  assert.match(html, /<th>Part number<\/th><th>Description<\/th><th>Version<\/th><th>Quantity<\/th><th>BOM type<\/th><th>Release<\/th><th>Note<\/th>/);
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
  const ctx = loadFunctions(["esc", "releaseKindOf", "releaseItem", "releaseItemNow", "releaseRebuiltHTML", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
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
  assert.match(body, /<th>Documents<\/th><th>BOM<\/th><th>Drawings<\/th><th>ERP sync<\/th><th>File<\/th>/);
  assert.match(body, /r\.bom_recorded_at \? "<button class='small' data-revision-bom='" \+ esc\(r\.id\) \+ "'>View BOM<\/button>" : "—"/);
  assert.match(body, /data-revision-bom/);
  assert.match(body, /showRevisionBom\(box, button\.dataset\.revisionBom\)/);

  const show = app.slice(app.indexOf("async function renderReleaseBom("), app.indexOf("// ── comments / activity", start));
  assert.match(show, /\/releases\/" \+ encodeURIComponent\(revisionId\) \+ "\/bom\?limit=500"/);
  assert.match(show, /id = "revbom"/);

  const dialog = app.slice(app.indexOf("async function releaseItemNow("), app.indexOf("async function releaseItemNow(") + 8000);
  assert.match(dialog, /"\/versions\/" \+ head\.id \+ "\/bom\?limit=500"/);
  assert.match(dialog, /unresolved \+ bomWarn \+ reqWarn \+ rebuiltWarn \+ docsNote/);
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
  assert.match(c.bomBranchRows([], 2), /<tr data-bom-depth='2'><td colspan='8' class='dim'>No parts\.<\/td><\/tr>/);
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
  assert.match(html, /<th>Part number<\/th><th>Description<\/th><th>Version<\/th><th>Quantity<\/th><th>BOM type<\/th><th>Release<\/th><th>Level<\/th>/);
  assert.match(html, /<td>7<\/td><td>.*<\/td><td>1<\/td><\/tr>/, "the flat quantity and the level of a part show");
  assert.match(html, /<td><\/td><td><\/td><td>2<\/td><td>Normal<\/td><td><\/td><td>2<\/td><\/tr>/, "the quantity and the level of a name show");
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
    "bomNameRow", "bomBranchRows", "bomFlatTable", "bomFileName", "bomWarningText", "bomTypeText", "bomNotCountedHTML", "revisionKindCell", "releaseKindOf", "fmtDate"], {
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

test("the project settings link to the BOM page of the project when it has a main assembly", async () => {
  const pid = "6f1c2a9e-3b7d-4c8e-9a10-5d2e7b4f8c61";
  const linkRe = /<a id='ma-bom' href='#\/bom\?project=([^']+)'>Open the bill of materials<\/a>/;
  const settingsHTML = async (project, items) => {
    const box = { innerHTML: "" };
    const ctx = loadFunctions(["esc", "projectSettingsTab"], {
      $: () => ({ isConnected: false, value: "", checked: true }),
      api: async () => ({ enabled: false }),
      toolOn: () => false,
      isRole: () => false,
      attachThumbs: () => {},
      fmtDate: () => "",
      toast: () => {},
      ROUTE: { pid, _items: items, _folders: [], _ptab: "settings" },
      PMAP: { [pid]: project },
    });
    await ctx.projectSettingsTab(box);
    return box.innerHTML;
  };
  const frame = { id: "asm-1", part_number: "PN-1", description: "Frame" };

  // The item is in the loaded list.
  const listed = await settingsHTML({ id: pid, name: "Shop", main_assembly_id: "asm-1" }, [frame]);
  let m = listed.match(linkRe);
  assert.ok(m, "the link is shown");
  assert.equal(m[1], encodeURIComponent(pid));

  // The item is not in the loaded list. The link still shows.
  const unlisted = await settingsHTML({ id: pid, name: "Shop", main_assembly_id: "asm-1" }, []);
  m = unlisted.match(linkRe);
  assert.ok(m, "the link is shown when the item is not loaded");
  assert.equal(m[1], encodeURIComponent(pid));

  // No main assembly: no link.
  const none = await settingsHTML({ id: pid, name: "Shop", main_assembly_id: null }, []);
  assert.ok(!none.includes("#/bom"), "no BOM link without a main assembly");
  assert.ok(!none.includes("ma-bom"));

  // The href opens the BOM page of this project in the real router.
  const href = listed.match(/id='ma-bom' href='([^']+)'/)[1];
  const routerCtx = loadFunctions(["routeFromHash"], {
    NAV_NAMES: constArray("NAV_NAMES"), ITEMS_SORTS: constArray("ITEMS_SORTS"),
    EXPLORER_SORTS: constArray("EXPLORER_SORTS"), location: { hash: "" },
  });
  const route = routerCtx.routeFromHash(href);
  assert.equal(route.name, "bom");
  assert.equal(route.pid, pid);
});

test("the Open button shows the lines below and the flat view shows its own message on a 400", async () => {
  const calls = [];
  const ctx = loadFunctions(["esc", "renderReleaseBom", "bomBoxHTML", "bomToolbarHTML", "bomPartRow", "bomNameRow",
    "bomBranchRows", "bomFlatTable", "bomFileName", "bomWarningText", "bomTypeText", "bomNotCountedHTML", "revisionKindCell", "releaseKindOf", "fmtDate"], {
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

// The BOM compare of two releases (issue #220, release BOM compare).
const compareNames = ["esc", "releaseKindOf", "revisionKindCell", "bomTypesHTML", "bomCompareHTML"];

const side = (over) => ({ kind: "model", quantity: 1, versions: [1], release_label: null, release_kind: null, ...over });

const comparePage = {
  a: { part_number: "PN-1", label: "A" },
  b: { part_number: "PN-1", label: "B" },
  counts: { added: 1, removed: 1, changed: 2, same: 1 },
  entries: [
    { child_item_id: "item-bolt", name: null, part_number: "BOLT-1", description: "Bolt", status: "changed",
      changes: ["quantity", "version", "release"],
      a: side({ quantity: 2, versions: [1] }),
      b: side({ quantity: 3, versions: [2], release_label: "B", release_kind: "production" }) },
    { child_item_id: "item-plate", name: null, part_number: "PLATE-1", description: "Plate", status: "changed",
      changes: ["release"],
      a: side({ versions: [1] }),
      b: side({ versions: [1], release_label: "A", release_kind: "production" }) },
    { child_item_id: "item-washer", name: null, part_number: "WASH-1", description: "Washer", status: "added",
      changes: [], a: null, b: side({ quantity: 1, versions: [1] }) },
    { child_item_id: null, name: "far<b>.sc", part_number: "", description: "", status: "removed",
      changes: [], a: side({ quantity: 1, versions: [] }), b: null },
    { child_item_id: "item-same", name: null, part_number: "SAME-1", description: "Same", status: "same",
      changes: [], a: side({ quantity: 4, versions: [3] }), b: side({ quantity: 4, versions: [3] }) },
  ],
};

test("bomCompareHTML shows the heading, the counts and one row for each status", () => {
  const c = loadFunctions(compareNames, {});
  const html = c.bomCompareHTML(comparePage);
  assert.match(html, /BOM compare of PN-1 revisions A and B/);
  assert.match(html, /2 changed, 1 added, 1 removed, 1 same\./);
  assert.match(html, /<td>Changed<\/td>/);
  assert.match(html, /<td>Added<\/td>/);
  assert.match(html, /<td>Removed<\/td>/);
  assert.match(html, /<td>quantity, version, release<\/td>/);
  assert.match(html, /<th>Part number<\/th><th>Status<\/th><th>Change<\/th><th>Before<\/th><th>After<\/th>/);
});

test("bomCompareHTML bolds only the values that changed", () => {
  const c = loadFunctions(compareNames, {});
  const html = c.bomCompareHTML(comparePage);
  assert.match(html, /<b>Quantity 2<\/b>/);
  assert.match(html, /<b>Quantity 3<\/b>/);
  assert.match(html, /<b>Version v1<\/b>/);
  assert.match(html, /<b>Version v2<\/b>/);
  assert.match(html, /<b>Release B Production<\/b>/);
  assert.match(html, /<b>Release A Production<\/b>/);
  assert.doesNotMatch(html, /<b>Quantity 1<\/b>/, "the PLATE quantity did not change");
});

test("bomCompareHTML folds the same lines under a details element", () => {
  const c = loadFunctions(compareNames, {});
  const html = c.bomCompareHTML(comparePage);
  assert.match(html, /<details style='margin-top:8px'><summary>Show the 1 lines that did not change<\/summary>/);
  const folded = html.slice(html.indexOf("<details"));
  assert.match(folded, /SAME-1/);
  assert.match(folded, /<td>Same<\/td>/);
  assert.doesNotMatch(html.slice(0, html.indexOf("<details")), /SAME-1/, "a same line is not in the open table");
});

test("bomCompareHTML says so when no line changed, and shows no details when none is the same", () => {
  const c = loadFunctions(compareNames, {});
  const onlySame = c.bomCompareHTML({ ...comparePage, entries: [comparePage.entries[4]], counts: { changed: 0, added: 0, removed: 0, same: 1 } });
  assert.match(onlySame, /No line changed\./);
  assert.match(onlySame, /Show the 1 lines that did not change/);
  const none = c.bomCompareHTML({ a: {}, b: {}, entries: [], counts: {} });
  assert.match(none, /No line changed\./);
  assert.doesNotMatch(none, /<details/);
});

test("bomCompareHTML escapes a name, a part number and a release label", () => {
  const c = loadFunctions(compareNames, {});
  const html = c.bomCompareHTML({
    ...comparePage,
    a: { part_number: "<img src=x>", label: "<A>" },
    entries: [
      comparePage.entries[3],
      { ...comparePage.entries[0], part_number: "<script>", a: side({ release_label: "<i>" }) },
    ],
  });
  assert.doesNotMatch(html, /far<b>|<script>|<img src=x>|<i>/);
  assert.match(html, /far&lt;b&gt;\.sc/);
  assert.match(html, /&lt;script&gt;/);
  assert.match(html, /&lt;img src=x&gt;/);
  assert.match(html, /&lt;i&gt;/);
});

test("bomCompareFormHTML shows two selects and a Compare button for two releases with a BOM", () => {
  const c = loadFunctions(["esc", "releaseKindOf", "bomCompareFormHTML"], {});
  const revs = [
    { id: "r1", label: "A", kind: "production", bom_recorded_at: "2026-12-01T00:00:00Z" },
    { id: "r2", label: "P1", kind: "preliminary", bom_recorded_at: "2026-12-02T00:00:00Z" },
    { id: "r3", label: "B", kind: "production", bom_recorded_at: null },
    { id: "r4", label: "C", kind: "production", bom_recorded_at: "2026-12-03T00:00:00Z" },
  ];
  const html = c.bomCompareFormHTML(revs);
  assert.match(html, /<select id='bom-cmp-a'>/);
  assert.match(html, /<select id='bom-cmp-b'>/);
  assert.match(html, /data-bom-compare='1'>Compare</);
  assert.match(html, /<option value='r1'>A production<\/option>/);
  assert.match(html, /<option value='r2'>P1 preliminary<\/option>/);
  assert.match(html, /<option value='r4' selected>C production<\/option>/);
  assert.doesNotMatch(html, /value='r3'/, "a release with no BOM is not offered");
  assert.doesNotMatch(html.slice(html.indexOf("bom-cmp-b")), /value='r1' selected/, "the newer select does not start on the first release");
});

test("bomCompareFormHTML shows nothing with fewer than two releases that have a BOM", () => {
  const c = loadFunctions(["esc", "releaseKindOf", "bomCompareFormHTML"], {});
  assert.equal(c.bomCompareFormHTML([]), "");
  assert.equal(c.bomCompareFormHTML([{ id: "r1", label: "A", bom_recorded_at: "x" }, { id: "r2", label: "B", bom_recorded_at: null }]), "");
});

test("the portal puts the compare controls under the revisions table and wires the button", () => {
  const start = app.indexOf("function tabRevisions(");
  const end = app.indexOf("// ── comments / activity", start);
  const body = app.slice(start, end);
  assert.match(body, /bomCompareFormHTML\(revs\)/);
  assert.match(body, /box\.querySelectorAll\("\[data-bom-compare\]"\)/);
  assert.match(body, /compareReleaseBoms\(box\)/);
  const compare = app.slice(app.indexOf("async function compareReleaseBoms("), app.indexOf("function bomCompareHTML("));
  assert.match(compare, /\/revisions\/compare\?a=/);
  assert.match(compare, /id = "revbom"/);
});

// The BOM types of SolidCraft in the release BOM (BOM types, portal part).
test("the BOM type column shows the type of each line, and Normal when a line has no type", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML({ ...bomPage, lines: [
    { ...bomPage.lines[0], bom_type: "phantom" },
    { ...bomPage.lines[1], bom_type: "purchased" },
    { ...bomPage.lines[2], bom_type: "inseparable" },
  ], total: 3, warnings: [] });
  assert.match(html, /<th>Quantity<\/th><th>BOM type<\/th><th>Release<\/th>/);
  assert.match(html, /<td>2<\/td><td>Phantom<\/td>/);
  assert.match(html, /<td>1<\/td><td>Purchased<\/td>/);
  assert.match(html, /<td>1<\/td><td>Inseparable<\/td>/);
  const old = c.bomBoxHTML({ ...bomPage, warnings: [] });
  assert.match(old, /<td>2<\/td><td>Normal<\/td>/, "a line with no type is Normal");
  assert.match(old, /<td>1<\/td><td>Normal<\/td>/);
});

test("the BOM type column is escaped, and an unknown word shows as it is", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML({ ...bomPage, lines: [{ ...bomPage.lines[0], bom_type: "<b>odd</b>" }], total: 1, warnings: [] });
  assert.doesNotMatch(html, /<b>odd<\/b>/);
  assert.match(html, /<td>2<\/td><td>&lt;b&gt;odd&lt;\/b&gt;<\/td>/);
  assert.equal(c.bomTypeText({ bom_type: "reference" }), "Reference");
  assert.equal(c.bomTypeText({}), "Normal");
  assert.equal(c.bomTypeText({ bom_type: "constructor" }), "constructor", "an unknown word is not read from the object prototype");
});

test("the lower levels and the flat list show the BOM type too", () => {
  const c = loadFunctions(bomNames, {});
  const rows = c.bomBranchRows([{ ...bomPage.lines[0], bom_type: "phantom" }], 1);
  assert.match(rows, /<td>2<\/td><td>Phantom<\/td>/);
  const flat = c.bomFlatTable([{ ...bomPage.lines[0], occurrences: 3, quantity: 7, level: 1, bom_type: "purchased" },
    { ...bomPage.lines[2], occurrences: 1, quantity: 2, level: 2 }]);
  assert.match(flat, /<th>Quantity<\/th><th>BOM type<\/th><th>Release<\/th><th>Level<\/th>/);
  assert.match(flat, /<td>7<\/td><td>Purchased<\/td>/);
  assert.match(flat, /<td>2<\/td><td>Normal<\/td>/, "a name line with no type is Normal");
  assert.match(c.bomFlatTable([]), /<td colspan='7' class='dim'>No parts\.<\/td>/, "the flat empty row spans seven columns");
});

test("the BOM box lists the lines that are not counted, with a note for each type", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML({
    ...bomPage,
    counts: { ...bomPage.counts, not_counted: 2 },
    not_counted: [
      { child_item_id: "item-ph", child_version_id: "ver-ph", version: 1, name: null, kind: "model", occurrences: 2,
        part_number: "PH-<1>", description: "", bom_type: "phantom", release_label: null, release_kind: null },
      { child_item_id: null, child_version_id: null, version: null, name: "ref<b>.sc", kind: "model", occurrences: 1,
        part_number: "", description: "", bom_type: "reference", release_label: null, release_kind: null },
    ],
    warnings: [],
  });
  assert.match(html, /<div style='font-weight:600;margin:12px 0 4px'>Not counted<\/div>/);
  assert.match(html, /<th>Part number<\/th><th>BOM type<\/th><th>Uses<\/th><th>Note<\/th>/);
  assert.match(html, /<a href='#\/items\/item-ph'><span class='mono'>PH-&lt;1&gt;<\/span><\/a><\/td><td>Phantom<\/td><td>2<\/td><td class='muted'>Its parts count in this BOM<\/td>/);
  assert.match(html, /<span class='mono'>ref&lt;b&gt;\.sc<\/span><\/td><td>Reference<\/td><td>1<\/td><td class='muted'>For reference only<\/td>/);
  assert.doesNotMatch(html, /ref<b>/, "a name is escaped");
  assert.match(html, /2 parts, 1 drawing, 1 not in the PDM, 3 warnings, 2 not counted\./);
  assert.ok(html.indexOf("Not counted") > html.indexOf("Not in the PDM"), "the section is below the parts");
});

test("the BOM box has no Not counted section and no count when nothing is left out", () => {
  const c = loadFunctions(bomNames, {});
  const none = c.bomBoxHTML({ ...bomPage, counts: { ...bomPage.counts, not_counted: 0 }, not_counted: [], warnings: [] });
  assert.doesNotMatch(none, /Not counted/);
  assert.doesNotMatch(none, /not counted/);
  assert.match(none, /3 warnings\./, "the count line ends as before");
  const old = c.bomBoxHTML({ ...bomPage, warnings: [] });
  assert.doesNotMatch(old, /Not counted|not counted/, "an answer from an older server shows no section");
  assert.match(old, /2 parts, 1 drawing, 1 not in the PDM, 3 warnings\./);
});

test("the Not in the PDM table has a BOM type column after Uses", () => {
  const c = loadFunctions(bomNames, {});
  const html = c.bomBoxHTML({ ...bomPage, lines: [{ ...bomPage.lines[2], bom_type: "normal" },
    { ...bomPage.lines[2], name: "bolt.sc", bom_type: "purchased" }], total: 2, warnings: [] });
  assert.match(html, /<th>Name<\/th><th>Kind<\/th><th>Uses<\/th><th>BOM type<\/th>/);
  assert.match(html, /<td class='mono'>far\.sc<\/td><td>model<\/td><td>1<\/td><td>Normal<\/td>/);
  assert.match(html, /<td class='mono'>bolt\.sc<\/td><td>model<\/td><td>1<\/td><td>Purchased<\/td>/, "the column reads the type of the line");
});

test("a warning of a phantom with unknown bodies has its own text, in the BOM box and in the release dialog", async () => {
  const c = loadFunctions(bomNames, {});
  const w = { code: "phantom_bodies_unknown", child_item_id: "item-p", part_number: "PH-1", version: 1, name: null };
  assert.equal(c.bomWarningText(w), "PH-1 is a phantom, and the PDM cannot tell if it has bodies of its own");
  const html = c.bomBoxHTML({ ...bomPage, warnings: [w], total: 0, lines: [] });
  assert.match(html, /<li>PH-1 is a phantom, and the PDM cannot tell if it has bodies of its own<\/li>/);

  const h = dialogHarness({ ...bomPage, warnings: [w] });
  await h.ctx.releaseItem();
  const note = h.modals[0].extra;
  assert.match(note, /PH-1 is a phantom, and the PDM cannot tell if it has bodies of its own/);
  assert.doesNotMatch(note, /refuses a production release/, "this warning does not turn on the strict note");
});

test("bomCompareHTML shows the BOM types of a side with a type other than normal, bold when the type changed", () => {
  const c = loadFunctions(compareNames, {});
  const base = comparePage.entries[0];
  const changed = c.bomCompareHTML({ ...comparePage, entries: [{ ...base, changes: ["bom_type"],
    a: side({ bom_types: { normal: 3 } }), b: side({ bom_types: { normal: 3, purchased: 1 } }) }] });
  assert.match(changed, /<b>BOM type: 3 normal, 1 purchased<\/b>/);
  assert.equal((changed.match(/BOM type:/g) || []).length, 1, "a side with only normal uses shows no line");
  assert.match(changed, /<td>BOM type<\/td>/, "the Change column uses plain words");
  assert.doesNotMatch(changed, /bom_type/);

  const same = c.bomCompareHTML({ ...comparePage, entries: [{ ...base, changes: ["quantity"],
    a: side({ bom_types: { normal: 3, purchased: 1 } }), b: side({ bom_types: { normal: 3, purchased: 1 } }) }] });
  assert.match(same, /BOM type: 3 normal, 1 purchased/);
  assert.doesNotMatch(same, /<b>BOM type/, "the line is not bold when the type did not change");

  const old = c.bomCompareHTML(comparePage);
  assert.doesNotMatch(old, /BOM type:/, "an answer from an older server shows no BOM type line");
});

test("bomTypesHTML gives no line for normal only, and lists the types in a fixed order", () => {
  const c = loadFunctions(compareNames, {});
  assert.equal(c.bomTypesHTML({ normal: 2, purchased: 0 }), "");
  assert.equal(c.bomTypesHTML(undefined), "");
  assert.equal(c.bomTypesHTML({ normal: 1, reference: 2, phantom: 0 }), "BOM type: 1 normal, 2 reference");
  assert.equal(c.bomTypesHTML({ normal: 3, kit: 1 }), "BOM type: 3 normal, 1 kit", "an unknown word follows the known ones");
  assert.equal(c.bomTypesHTML({ normal: 3, "<b>x": 2, purchased: 1 }), "BOM type: 3 normal, 1 purchased, 2 &lt;b&gt;x");
  const odd = c.bomCompareHTML({ ...comparePage, entries: [{ ...comparePage.entries[0], changes: ["bom_type"],
    a: side({ bom_types: { normal: 3 } }), b: side({ bom_types: { normal: 3, "<i>k": 1 } }) }] });
  assert.match(odd, /<b>BOM type: 3 normal, 1 &lt;i&gt;k<\/b>/, "an unknown word in a compare is escaped and shown");
  assert.doesNotMatch(odd, /<i>k/);
});
