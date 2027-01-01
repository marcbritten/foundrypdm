// Run with: node --test crates/pdm-api/tests/web-ui-sec-approvals.test.cjs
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

function releaseHarness(answers){
  const posts = [], notices = [];
  let note;
  const ctx = loadFunctions(["releaseItem", "releaseItemNow", "releaseRebuiltHTML", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
    DETAIL: { id: "item", revs: [{ label: "A" }],
      data: { head_version: { id: "v7", seq: 7, author_name: "Ana", committed_at: "2026-11-20T14:05:00Z" }, lock: null } },
    openModal: async (t, f, opt, extra) => { note = extra; return opt && opt.onSubmit ? ((await opt.onSubmit(answers)) ?? answers) : answers; },
    api: async (method, url, body) => {
      if (method === "GET") return { head_version: { id: "v7", seq: 7 } };
      posts.push([url, body]);
      return { status: "pending_approval" };
    },
    esc: String, fmtTime: () => "", myId: () => "me", lockName: () => "", Date, String,
    location: { hostname: "pdm.example" },
    toast: (m, k) => notices.push([m, k]), refreshApprovalsBadge(){}, CUR_RELOAD: null,
  });
  return { ctx, posts, notices, note: () => note };
}

test("a release sends the version on screen with its label and note, and approval keeps them", async () => {
  const h = releaseHarness({ label: "B", note: "for the fit check" });
  await h.ctx.releaseItem();
  assert.equal(h.posts.length, 1);
  const [url, body] = h.posts[0];
  assert.equal(url, "/items/item/release");
  assert.deepEqual({ ...body }, { version_id: "v7", kind: "production", label: "B", note: "for the fit check" });
  assert.match(h.note(), /Where releases need approval, the approval releases v7 with the label and note entered here\. An empty label gets the next label, and an empty note gets the approver's note\./);
  assert.doesNotMatch(h.note(), /not kept/);
  assert.equal(h.notices.at(-1)[0], "Sent for approval. Approval releases v7 as revision B.");
});

test("an empty label is sent as no label, and the message says the next label is used", async () => {
  const h = releaseHarness({ label: "", note: "" });
  await h.ctx.releaseItem();
  const [, body] = h.posts[0];
  assert.deepEqual({ ...body }, { version_id: "v7", kind: "production", label: null, note: null });
  assert.equal(h.notices.at(-1)[0], "Sent for approval. Approval releases v7 with the next revision label.");
});
