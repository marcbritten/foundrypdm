// Impact and re-link checks for the web portal (issue #184): the impact list before a rename,
// a move or a new revision, and the re-link dialog's pieces — candidates, table, report, and
// the rename flow itself.
// Run with: node --test crates/pdm-api/tests/web-ui-impact-relink.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const glossary = fs.readFileSync(path.join(__dirname, "../../../docs/glossary.md"), "utf8");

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
const plain = v => JSON.parse(JSON.stringify(v));
const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);

// An impact answer: two assemblies use the item (one pins the head, one an older version),
// one NC program and one nest pin the head, and one file holds a link by name.
const IMPACT = {
  impact: {
    assemblies: [
      { item_id: "asm-1", part_number: "ASM-1", description: "Hinge", version_id: "v-a3", version: 3,
        kind: "model", occurrences: 2, uses_version_id: "v-p2", uses_version: 2, released: false, locked: false },
      { item_id: "asm-2", part_number: "ASM-2", description: "", version_id: "v-b1", version: 1,
        kind: "drawing", occurrences: 1, uses_version_id: "v-p1", uses_version: 1, released: true, locked: false },
    ],
    nc_programs: [{ id: "nc1", machine: "Router 1", released: true, outdated: false, created_at: "2026-12-01T10:00:00Z", version_seq: 2, version: 1, revision: 2 }],
    nests: [{ id: "n1", name: "Sheet 1", status: "completed", stale: false, quantity: 2, created_at: "2026-12-02T10:00:00Z", version_seq: 2, version: 1, revision: 2 }],
    production_jobs: [],
    document_parts: [],
    unresolved_references: [{ name: "Parts/Pin.sc", kind: "model", occurrences: 1, item_id: "asm-3", part_number: "ASM-3", version_id: "v-c2", version: 2 }],
  },
  limit: 200,
};

const summary = (op, impact) => loadFunctions(["impactSummaryHtml"], { esc }).impactSummaryHtml(impact, op);

test("the impact list names the users and the records, with no markup for an empty view", () => {
  const html = summary(undefined, IMPACT);
  assert.match(html, /What this affects/);
  assert.match(html, /2 items use this item/, "both assemblies are counted");
  assert.match(html, /ASM-1<\/a> \(v3 uses v2, model ×2\)/, "the kind and the count show");
  assert.match(html, /ASM-2<\/a> \(v1 uses v1, drawing\)/);
  assert.match(html, /1 NC program, 1 nest use or run a version of it\./);
  assert.match(html, /1 file holds a link to it by name: “Parts\/Pin\.sc”\./);
  assert.equal(summary(undefined, { impact: { assemblies: [], nc_programs: [], nests: [], production_jobs: [], document_parts: [], unresolved_references: [] } }), "",
    "an item nobody uses shows nothing");
  assert.equal(summary(undefined, null), "", "a failed load shows nothing");
});

test("a rename keeps the references intact, and says so", () => {
  const html = summary("rename", { ...IMPACT, breaks: [] });
  assert.match(html, /The references stay intact: they point at versions, not at the part number\./);
  assert.doesNotMatch(html, /re-link/i, "a rename offers no re-link");
});

test("a move names the links held by name that it can leave unresolvable", () => {
  const html = summary("move", { ...IMPACT, breaks: [{ kind: "unresolved_reference", name: "Parts/Pin.sc" }] });
  assert.match(html, /Links held by name may not resolve after the move\./);
});

test("a revise says which items pin the replaced version and what a design change flags", () => {
  const breaks = [
    { kind: "assembly", item_id: "asm-1", part_number: "ASM-1", uses_version: 2, detail: "pins v2" },
    { kind: "nc_program", record_id: "nc1", detail: "pins v2" },
    { kind: "nest", record_id: "n1", detail: "pins v2" },
  ];
  const html = summary("revise", { ...IMPACT, breaks });
  assert.match(html, /1 item pins the version this check-in replaces\. After the check-in you can re-link it to the new version\./);
  assert.match(html, /A design change also flags 1 NC program and 1 nest made from this item for review\./);
  // Without breaks (an item with no versions yet) only the user list remains.
  const quiet = summary("revise", { ...IMPACT, breaks: [] });
  assert.doesNotMatch(quiet, /pins the version this check-in replaces/);
});

test("the candidates are the users that pin a version older than the new head", () => {
  const ctx = loadFunctions(["relinkCandidates"], {});
  const rows = plain(ctx.relinkCandidates(IMPACT, 3));
  assert.deepEqual(rows.map(r => [r.item_id, r.uses_version, r.skip]), [
    ["asm-1", 2, null],
    ["asm-2", 1, "released"],
  ], "by part number; the released head carries its reason");
  assert.deepEqual(plain(ctx.relinkCandidates(IMPACT, 1)), [], "nothing is older than the first version");
  assert.deepEqual(plain(ctx.relinkCandidates(null, 3)), []);
  assert.deepEqual(plain(ctx.relinkCandidates(IMPACT, null)), []);
});

test("the table ticks every eligible row and disables the ones the server skips", () => {
  const ctx = loadFunctions(["relinkCandidates", "relinkTableHtml"], { esc });
  const rows = plain(ctx.relinkCandidates(IMPACT, 3));
  const html = ctx.relinkTableHtml(rows);
  assert.match(html, /value='asm-2'[^>]*disabled/, "a released head cannot be picked");
  assert.match(html, /value='asm-1'[^>]*checked/, "an eligible row starts ticked");
  assert.match(html, /data-id='asm-1'>Re-link</, "the eligible row has its one-by-one button");
  assert.doesNotMatch(html, /data-id='asm-2'/, "the skipped row has none");
  assert.match(html, /Released</, "the skip says why");
  assert.match(ctx.relinkTableHtml([]), /Nothing to re-link\./);
});

test("the report counts what was re-linked and names the skips in words", () => {
  const ctx = loadFunctions(["relinkResultHtml", "relinkSkipText"], { esc });
  assert.equal(ctx.relinkSkipText("checked_out"), "checked out by someone");
  assert.equal(ctx.relinkSkipText("released"), "released");
  assert.equal(ctx.relinkSkipText("newer_pinned"), "already uses a newer version");
  assert.equal(ctx.relinkSkipText("up_to_date"), "already uses this version");
  assert.equal(ctx.relinkSkipText("archived"), "archived");
  assert.equal(ctx.relinkSkipText("changed"), "changed while the request ran");
  assert.equal(ctx.relinkSkipText("whatever"), "whatever");
  const html = ctx.relinkResultHtml({
    relinked: [{ item_id: "asm-1", part_number: "ASM-1" }],
    skipped: [{ item_id: "asm-2", part_number: "ASM-2", reason: "released" }],
  });
  assert.match(html, /Re-linked 1 item\./);
  assert.match(html, /Not re-linked: ASM-2 \(released\)\./);
  assert.match(ctx.relinkResultHtml({ relinked: [], skipped: [] }), /Nothing was re-linked\./);
});

test("the rename flow shows the impact first and renames with the trimmed number", async () => {
  const calls = [];
  let seen;
  const ctx = loadFunctions(["doRenameItem", "impactSummaryHtml"], {
    fetchImpact: async (id, op) => { calls.push("impact " + id + " " + op); return IMPACT; },
    openModal: async (title, fields, opt, extra) => {
      seen = { title, fields, opt, extra };
      const blank = await opt.onSubmit({ part_number: "  " }).catch(e => e);
      assert.equal(blank.field, "part_number", "a blank number is refused in the dialog");
      assert.deepEqual(calls, ["impact i1 rename"], "nothing is sent before the dialog says yes");
      await opt.onSubmit({ part_number: " PN-9 " });
      return { part_number: " PN-9 " };
    },
    api: async (m, u, b) => { calls.push(m + " " + u + " " + JSON.stringify(b)); return {}; },
    esc, toast(){}, ALLITEMS: [], CUR_RELOAD: null, Object, Error,
  });
  await ctx.doRenameItem("i1", { part_number: "PN-1" });
  assert.equal(seen.title, "Rename PN-1");
  assert.equal(seen.fields[0].value, "PN-1", "the dialog starts from the current number");
  assert.equal(seen.opt.label, "Rename");
  assert.match(seen.extra, /The references stay intact/, "the impact list comes first");
  assert.deepEqual(calls, [
    "impact i1 rename",
    'PUT /items/i1 {"part_number":"PN-9"}',
  ], "the request carries the trimmed number");
});

test("the rename flow goes on when the impact list does not load", async () => {
  const ctx = loadFunctions(["doRenameItem", "impactSummaryHtml"], {
    fetchImpact: async () => { throw new Error("offline"); },
    openModal: async (title, fields, opt) => { await opt.onSubmit({ part_number: "PN-2" }); return { part_number: "PN-2" }; },
    api: async () => ({}),
    esc, toast(){}, ALLITEMS: [], CUR_RELOAD: null, Object, Error,
  });
  await ctx.doRenameItem("i1", { part_number: "PN-1" });
});
test("the glossary has the two new terms, next to where used", () => {
  assert.match(glossary, /### Impact\r?\n\r?\nWhat an item affects before a rename, a move or a new version/);
  assert.match(glossary, /### Re-link\r?\n\r?\nPointing the users of an item at one of its versions after a new version exists/);
});
