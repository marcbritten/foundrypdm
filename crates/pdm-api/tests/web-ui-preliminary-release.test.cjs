// Preliminary releases in the web portal: the release dialog offers both kinds, the Revisions tab
// shows and promotes them, and approval dialogs say which requests are for a preliminary release.
// Run with: node --test crates/pdm-api/tests/web-ui-preliminary-release.test.cjs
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

const PRE = { id: "p1", label: "P1", version_id: "v2", kind: "preliminary" };
const PROD_V2 = { id: "a2", label: "A", version_id: "v2", kind: "production" };
const PROD_V3 = { id: "a3", label: "B", version_id: "v3", kind: "production" };
const VERSIONS = [{ id: "v1", seq: 1 }, { id: "v2", seq: 2 }, { id: "v3", seq: 3 }];

test("releaseKindOf: a missing kind and production are production, preliminary is preliminary", () => {
  const c = loadFunctions(["releaseKindOf"], {});
  assert.equal(c.releaseKindOf({ label: "A" }), "production");
  assert.equal(c.releaseKindOf({ label: "A", kind: "production" }), "production");
  assert.equal(c.releaseKindOf({ label: "P1", kind: "preliminary" }), "preliminary");
  assert.equal(c.releaseKindOf(null), "production");
});

// The release dialog runs with a fake server: `answer` is what the dialog returns, `revs` the item's releases.
function releaseHarness(opts){
  const o = opts || {}, posts = [], notices = [], modals = [];
  const ctx = loadFunctions(["releaseKindOf", "releaseItem", "releaseItemNow", "releaseRebuiltHTML", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
    DETAIL: { id: "item", revs: o.revs || [], data: { head_version: { id: "v27", seq: 27, author_name: "Ana", committed_at: "2026-11-20T14:05:00Z" }, lock: null } },
    openModal: async (title, fields, opt, extra) => {
      modals.push({ title, fields, extra });
      if (opt && opt.onSubmit) return opt.onSubmit(o.answer || {});
      return o.answer || null;
    },
    api: async (method, url, body) => {
      if (method === "POST"){ posts.push([url, body]); return o.post || { revision: { label: "AB" } }; }
      if (url.endsWith("?kind=preliminary")) return { label: "P1" };
      if (url.endsWith("/revisions/next")) return { label: "B" };
      return { head_version: { id: "v27", seq: 27 } };
    },
    esc: String, fmtTime: () => "", myId: () => "me", lockName: () => "", Date, String,
    location: { hostname: "pdm.example" },
    toast: (m, k) => notices.push([m, k]), refreshApprovalsBadge(){}, CUR_RELOAD: null,
  });
  return { ctx, posts, notices, modals };
}

test("the release dialog offers both kinds, production first and selected, and fills the production label", async () => {
  const h = releaseHarness({ answer: { kind: "production", label: "B", note: "" } });
  await h.ctx.releaseItem();
  const fields = h.modals[0].fields;
  const kind = fields.find(f => f.id === "kind");
  assert.equal(kind.label, "Release kind");
  assert.deepEqual(Array.from(kind.options, o => o.value), ["production", "preliminary"]);
  assert.deepEqual(Array.from(kind.options, o => o.label), ["Production release", "Preliminary release"]);
  assert.equal(kind.value, "production");
  assert.equal(fields.find(f => f.id === "label").value, "B");
});

test("switching the kind fills the P label, and a typed label stays when the kind changes again", async () => {
  const h = releaseHarness({ answer: null });
  await h.ctx.releaseItem();
  const kind = h.modals[0].fields.find(f => f.id === "kind");
  const inputs = { label: { value: "B" } };
  kind.onChange("preliminary", inputs);
  assert.equal(inputs.label.value, "P1");
  inputs.label.value = "Fit check";
  kind.onChange("production", inputs);
  assert.equal(inputs.label.value, "Fit check", "the typed label is kept");
  kind.onChange("preliminary", inputs);
  assert.equal(inputs.label.value, "Fit check", "the typed label is kept again");
});

test("a preliminary release posts its kind and the toast names the P label", async () => {
  const h = releaseHarness({
    answer: { kind: "preliminary", label: "P1", note: "" },
    post: { revision: { label: "P1", kind: "preliminary" } },
  });
  await h.ctx.releaseItem();
  assert.equal(h.posts.length, 1);
  const [url, body] = h.posts[0];
  assert.equal(url, "/items/item/release");
  assert.equal(body.kind, "preliminary");
  assert.equal(body.version_id, "v27");
  assert.equal(h.notices.at(-1)[0], "Preliminary release P1 made");
});

test("a head with only a preliminary release still opens the dialog, and the note says so", async () => {
  const h = releaseHarness({ revs: [{ id: "r1", label: "P1", version_id: "v27", kind: "preliminary" }], answer: null });
  await h.ctx.releaseItem();
  assert.equal(h.modals.length, 1, "the dialog opens");
  assert.match(h.modals[0].extra, /v27 has preliminary release P1\. A production release of v27 is possible\./);
  assert.match(h.modals[0].extra, /A preliminary release sends v27 out for approval\. It gets the next P label and does not mark the item released\./);
});

test("a head with a production release does not open the dialog, with or without a kind", async () => {
  for (const rev of [{ id: "r2", label: "C", version_id: "v27" }, { id: "r2", label: "C", version_id: "v27", kind: "production" }]){
    const h = releaseHarness({ revs: [rev], answer: null });
    await h.ctx.releaseItem();
    assert.equal(h.modals.length, 0, "no dialog");
    assert.equal(h.notices.at(-1)[1], "err");
    assert.match(h.notices.at(-1)[0], /v27 is already released as revision C\./);
  }
});

function promoteHarness(opts){
  const o = opts || {};
  return loadFunctions(["releaseKindOf", "revisionKindCell", "canPromote"], {
    DETAIL: { data: { versions: VERSIONS, item: o.archived ? { archived_at: "2026-12-01T00:00:00Z" } : {} } },
    isRole: () => o.editor !== false,
  });
}

test("revisionKindCell shows Preliminary as a draft state and Production for the rest", () => {
  const c = promoteHarness();
  assert.match(c.revisionKindCell(PRE), /<span class='state draft'>Preliminary<\/span>/);
  assert.equal(c.revisionKindCell({ label: "A" }), "Production");
  assert.equal(c.revisionKindCell(PROD_V2), "Production");
});

test("canPromote allows a preliminary release with no production release on its version, for an editor", () => {
  const c = promoteHarness();
  assert.equal(c.canPromote(PRE, [PRE]), true);
  assert.equal(c.canPromote(PRE, [PRE, PROD_V2]), false, "its version already has a production release");
  assert.equal(c.canPromote(PRE, [PRE, PROD_V3]), false, "a production release sits on a newer version");
  assert.equal(c.canPromote(PROD_V2, [PRE, PROD_V2]), false, "a production release is never promoted");
  assert.equal(promoteHarness({ editor: false }).canPromote(PRE, [PRE]), false, "only editors release");
  assert.equal(promoteHarness({ archived: true }).canPromote(PRE, [PRE]), false, "an archived item is not released");
});

function tabHarness(revs, opts){
  const o = opts || {};
  const ctx = loadFunctions(["releaseKindOf", "revisionKindCell", "canPromote", "tabRevisions", "sourceFilename", "revisionValuesCell", "revisionDocumentsCell", "snapshotTable", "bomCompareFormHTML"], {
    DETAIL: { id: "item", revs, data: { item: { part_number: "P1" }, versions: VERSIONS, head_version: { id: "v3", seq: 3 } } },
    isRole: () => o.editor !== false,
    esc: String, kindBadge: () => "", fmtDate: () => "", fmtTime: () => "", UMAP: {},
    downloadDesign: async () => {},
  });
  const box = { querySelectorAll: () => [] };
  ctx.tabRevisions(box);
  return box.innerHTML;
}

test("the Revisions tab shows a Release kind column, a Preliminary cell and a promote button on the right row only", () => {
  // P1 sits on v2, which has no production release, so it can be promoted. P2 sits on v1, which has A.
  const html = tabHarness([
    { id: "p1", label: "P1", version_id: "v2", kind: "preliminary" },
    { id: "p2", label: "P2", version_id: "v1", kind: "preliminary" },
    { id: "a1", label: "A", version_id: "v1", kind: "production" },
  ]);
  assert.match(html, /<th>Revision<\/th><th>Release kind<\/th>/);
  assert.match(html, /<span class='state draft'>Preliminary<\/span>/);
  assert.equal((html.match(/data-revision-promote=/g) || []).length, 1, "one promote button");
  assert.match(html, /data-revision-promote='p1'>Release as production</);
  assert.doesNotMatch(html, /data-revision-promote='p2'/);
  assert.doesNotMatch(html, /data-revision-promote='a1'/);
});

test("a version without the production release is promoted from the Revisions tab only for editors", () => {
  const revs = [{ id: "p1", label: "P1", version_id: "v2", kind: "preliminary" }];
  assert.match(tabHarness(revs), /data-revision-promote='p1'/);
  assert.doesNotMatch(tabHarness(revs, { editor: false }), /data-revision-promote/);
});

function promoteRunHarness(headSeq, answer){
  const modals = [], posts = [], notices = [];
  const ctx = loadFunctions(["promoteRevision"], {
    DETAIL: { id: "item", tab: "overview", data: { head_version: { id: "v" + headSeq, seq: headSeq }, versions: VERSIONS } },
    openModal: async (title, fields, opt, extra) => {
      modals.push({ title, fields, extra });
      return opt.onSubmit(answer);
    },
    api: async (method, url, body) => {
      if (method === "POST"){ posts.push([url, body]); return { revision: { label: "B" } }; }
      return { label: "B" };
    },
    esc: String, toast: (m, k) => notices.push([m, k]), refreshApprovalsBadge(){}, CUR_RELOAD: null,
  });
  return { ctx, modals, posts, notices };
}

test("promoting sends the preliminary version as a production release and says when the head is newer", async () => {
  const h = promoteRunHarness(3, { label: "", note: "" });
  await h.ctx.promoteRevision({ id: "p1", label: "P1", version_id: "v2", kind: "preliminary" });
  const [url, body] = h.posts[0];
  assert.equal(url, "/items/item/release");
  assert.equal(body.version_id, "v2");
  assert.equal(body.kind, "production");
  assert.match(h.modals[0].extra, /Releases v2, the version of preliminary release P1, as a production release\./);
  assert.match(h.modals[0].extra, /v3 is newer\. This release does not include it\./);
  assert.equal(h.notices.at(-1)[0], "Released as revision B");
  assert.equal(h.ctx.DETAIL.tab, "revisions");
});

test("promoting says nothing about a newer version when the preliminary version is the head", async () => {
  const h = promoteRunHarness(2, { label: "", note: "" });
  await h.ctx.promoteRevision({ id: "p1", label: "P1", version_id: "v2", kind: "preliminary" });
  assert.doesNotMatch(h.modals[0].extra, /is newer/);
});

function decisionHarness(){
  const modals = [], toasts = [];
  const c = loadFunctions(["esc", "snapshotTable", "approvalPinsNote", "decideApproval"], {
    openModal: async (title, fields, opts, extra) => { modals.push({ title, extra }); return { note: "" }; },
    api: async () => ({}), toast: (m, k) => toasts.push([m, k]), refreshApprovalsBadge: () => {},
    CUR_RELOAD: null, ALLITEMS: [], APPR_SEEN: {},
  });
  return { c, modals, toasts };
}

test("approving a preliminary request says it asks for a preliminary release", async () => {
  const h = decisionHarness();
  h.c.APPR_SEEN["r1"] = { id: "r1", release_kind: "preliminary", release_snapshot: null };
  await h.c.decideApproval("r1", "approve");
  assert.equal(h.modals[0].title, "Approve preliminary release");
  assert.match(h.modals[0].extra, /asks for a preliminary release/);
  assert.match(h.modals[0].extra, /The item keeps the state that it had before the request\./);
  assert.match(h.modals[0].extra, /no stored values/, "the values text of today follows");
  assert.deepEqual(Array.from(h.toasts[0]), ["Approved. The preliminary release is made.", "ok"]);
});

test("rejecting a preliminary request gives its title and the same sentence", async () => {
  const h = decisionHarness();
  h.c.APPR_SEEN["r1"] = { id: "r1", release_kind: "preliminary", release_snapshot: null };
  await h.c.decideApproval("r1", "reject");
  assert.equal(h.modals[0].title, "Reject preliminary release");
  assert.match(h.modals[0].extra, /asks for a preliminary release/);
});

test("a request with no release kind keeps the titles of today", async () => {
  const h = decisionHarness();
  h.c.APPR_SEEN["r1"] = { id: "r1", release_snapshot: null };
  h.c.APPR_SEEN["r2"] = { id: "r2", release_kind: "production", release_snapshot: null };
  await h.c.decideApproval("r1", "approve");
  await h.c.decideApproval("r2", "reject");
  assert.equal(h.modals[0].title, "Approve release");
  assert.equal(h.modals[1].title, "Reject release");
  assert.doesNotMatch(h.modals[0].extra || "", /preliminary/);
  assert.equal(h.modals[1].extra, undefined);
});

test("the release dialog runs its field change hook on a change event", () => {
  assert.match(app, /if \(f\.onChange\) el\.addEventListener\("change", \(\) => f\.onChange\(el\.value, inputs\)\);/);
});
