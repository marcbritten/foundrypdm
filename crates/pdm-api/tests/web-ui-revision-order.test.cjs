// Revision order checks for the web portal: the release dialog takes its label from the server,
// and a released version is not released again.
// Run with: node --test crates/pdm-api/tests/web-ui-revision-order.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const routes = fs.readFileSync(path.join(__dirname, "../src/routes.rs"), "utf8");
const db = fs.readFileSync(path.join(__dirname, "../../pdm-db/src/lib.rs"), "utf8");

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
// `answer` is what the release dialog returns. `serverHead` is the head the server reports now.
function harness(revs, nextAnswer, opts){
  const o = opts || {}, calls = [], notices = [];
  let fields = null, dialogs = 0;
  const ctx = loadFunctions(["releaseKindOf", "releaseItem", "releaseItemNow", "releaseRebuiltHTML", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
    DETAIL: { id: "item", revs, data: { head_version: { id: "v27", seq: 27, author_name: "Ana", committed_at: "2026-11-20T14:05:00Z" }, lock: null } },
    openModal: async (t, f, opt) => {
      dialogs++; fields = f;
      if (o.hold) await o.hold;
      if (opt && opt.onSubmit) return opt.onSubmit(o.answer || {});
      return o.answer || null;
    },
    api: async (method, url, body) => {
      calls.push([method + " " + url, body]);
      if (url.endsWith("/revisions/next?kind=preliminary")) return { label: "P1" };
      if (url.endsWith("/revisions/next")){ if (nextAnswer instanceof Error) throw nextAnswer; return nextAnswer; }
      if (method === "POST") return { revision: { label: "AB" } };
      return { head_version: o.serverHead || { id: "v27", seq: 27 } };
    },
    esc: String, fmtTime: () => "", myId: () => "me", lockName: () => "", Date, String,
    location: { hostname: "pdm.example" },
    toast: (m, k) => notices.push([m, k]), refreshApprovalsBadge(){}, CUR_RELOAD: null,
  });
  return { ctx, calls, notices, fields: () => fields, dialogs: () => dialogs };
}

test("the release dialog shows the label the server picks, AA after Z", async () => {
  const revs = Array.from({ length: 26 }, (_, i) => ({ label: String.fromCharCode(65 + i), version_id: "v" + (i + 1) }));
  const h = harness(revs, { label: "AA" });
  await h.ctx.releaseItem();
  assert.ok(h.calls.some(c => c[0] === "GET /items/item/revisions/next"), "the portal asks the server");
  assert.equal(h.fields().find(f => f.id === "label").value, "AA");
  assert.ok(!/function autoLabel\(/.test(app), "the portal no longer computes labels");
});

test("if the server cannot say, the label is empty, and the release asks the server to pick", async () => {
  const h = harness([], new Error("offline"), { answer: { label: "", note: "" } });
  await h.ctx.releaseItem();
  assert.equal(h.fields().find(f => f.id === "label").value, "");
  const post = h.calls.find(c => c[0] === "POST /items/item/release");
  assert.equal(post[1].label, null, "no label: the server takes the next one");
});

test("a second click while the dialog is open does not open a second dialog", async () => {
  let open;
  const hold = new Promise(r => { open = r; });
  const h = harness([], { label: "A" }, { hold });
  const first = h.ctx.releaseItem();
  await new Promise(r => setTimeout(r, 0));
  await h.ctx.releaseItem();
  open();
  await first;
  assert.equal(h.dialogs(), 1);
});

test("a version that already has a revision is not released again", async () => {
  const h = harness([{ label: "C", version_id: "v27" }], { label: "D" });
  await h.ctx.releaseItem();
  assert.equal(h.fields(), null, "no dialog");
  assert.ok(!h.calls.some(c => c[0].startsWith("POST")), "nothing is sent");
  assert.deepEqual([...h.notices.at(-1)], ["v27 is already released as revision C. Check in a new version, then release that version.", "err"]);
});

test("on an old page, a newer version gets the checked-in-after banner instead", async () => {
  const h = harness([{ label: "C", version_id: "v27" }], { label: "D" },
    { serverHead: { id: "v28", seq: 28, author_name: "Bob", committed_at: "2026-11-21T09:00:00Z" } });
  await h.ctx.releaseItem();
  assert.equal(h.fields(), null);
  assert.equal(h.ctx.DETAIL.conflict.seq, 28);
  assert.match(h.ctx.DETAIL.conflict.text, /^Not released: v28 was checked in by Bob at .* after this page loaded\. Look at v28, then release again\.$/);
  assert.equal(h.notices.length, 0, "no wrong 'check in a new version' message");
});

test("the server orders revisions by release time and picks labels in one place", () => {
  assert.ok(!/MAX\(fr\.label\)/.test(db), "no latest revision by text maximum");
  assert.equal((db.match(/ORDER BY fr\.released_at DESC, length\(fr\.label\) DESC, fr\.label DESC LIMIT 1/g) || []).length, 2,
    "the item list and the flat-pattern export take the revision released last");
  assert.equal((db.match(/refuse_second_label\(\s*&mut /g) || []).length, 3, "at release, at the approval request and at the decision");
  assert.match(db, /VALUES \(\$1, \$2, \$3, \$4, \$5, \$6, \$7, clock_timestamp\(\),/, "the release time is the insert time");
  assert.match(db, /settings\.next_label\(\s*kind,\s*&released,\s*&reserved,?\s*\)/, "pending labels are reserved");
  assert.match(routes, /\.route\("\/items\/\{item_id\}\/revisions\/next", get\(next_revision\)\)/);
  assert.match(routes, /let label = pdm_db::next_revision_label\(&state\.pool, org, item_id, kind\)\.await\?;/);
  assert.match(routes, /asked_label\.as_deref\(\),\s*target_id,/, "a blank label lets the server pick, under the item lock");
});

test("the Revisions tab downloads the file by label even after the head changes", async () => {
  const downloads = [];
  const ctx = loadFunctions(["releaseKindOf", "revisionKindCell", "canPromote", "tabRevisions", "sourceFilename", "revisionValuesCell", "revisionDocumentsCell", "snapshotTable", "bomCompareFormHTML"], {
    DETAIL: {
      id: "item",
      revs: [{ id: "rev", label: "A / 1", version_id: "v1" }],
      data: {
        item: { part_number: "P1" },
        versions: [{ id: "v2", seq: 2, filename: "head.step" }, { id: "v1", seq: 1, filename: "released.sc" }],
      },
    },
    esc: String, kindBadge: () => "", fmtDate: () => "", fmtTime: () => "", UMAP: {}, isRole: () => false,
    downloadDesign: async (...args) => downloads.push(args),
  });
  let click;
  const box = {
    querySelectorAll: selector => selector !== "[data-revision-download]" ? [] : [{
      dataset: { revisionDownload: "rev" },
      addEventListener(_, listener){ click = listener; },
    }],
  };
  ctx.tabRevisions(box);
  assert.match(box.innerHTML, /data-revision-download='rev'/);
  await click();
  assert.deepEqual(downloads, [["/items/item/revisions/A%20%2F%201/blob", "released.sc"]]);
});
