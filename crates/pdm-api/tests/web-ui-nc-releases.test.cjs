// Release log checks for the web portal's Manufacturing page: the release dialog sends an optional
// note, a needs_acknowledge answer offers "Release anyway", cancelling sends nothing, the withdraw
// button needs an editor, and the history shows escaped text.
// Run with: node --test crates/pdm-api/tests/web-ui-nc-releases.test.cjs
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
const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);
const plain = v => JSON.parse(JSON.stringify(v));

// A fake openModal: calls onSubmit with the values typed into the fields and records each dialog.
function fakeDialogs(typed){
  const dialogs = [];
  const openModal = async (title, fields, opt, extra) => {
    dialogs.push({ title, fields: plain(fields), label: opt.label, extra: extra || "" });
    const values = {};
    for (const f of fields) values[f.id] = typed.shift() ?? f.value ?? "";
    if (!opt.onSubmit) return values;
    return opt.onSubmit(values);
  };
  return { openModal, dialogs };
}
function errorWith(reason, message){ const e = new Error(message); e.reason = reason; return e; }

test("the release dialog sends the note, and an empty note sends an empty string", async () => {
  const sent = [];
  const send = async body => { sent.push(body); return { nc_program: {} }; };
  const d = fakeDialogs(["first line\nsecond"]);
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal: d.openModal, esc, REBUILT_WHAT_TO_DO });
  assert.equal(await ctx.releaseNcProgramFlow(send), true);
  assert.deepEqual(plain(sent), [{ note: "first line\nsecond" }]);
  assert.equal(d.dialogs[0].title, "Release NC program");
  assert.equal(d.dialogs[0].label, "Release");
  assert.deepEqual(d.dialogs[0].fields[0], { id: "note", label: "Note", type: "textarea", placeholder: "Optional", value: "" });

  const sent2 = [];
  const d2 = fakeDialogs([""]);
  const ctx2 = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal: d2.openModal, esc, REBUILT_WHAT_TO_DO });
  assert.equal(await ctx2.releaseNcProgramFlow(async b => { sent2.push(b); return {}; }), true);
  assert.deepEqual(plain(sent2), [{ note: "" }]);
});

test("needs_acknowledge shows the server message and Release anyway resends with acknowledge", async () => {
  const sent = [];
  const send = async body => {
    sent.push(body);
    if (!body.acknowledge) throw errorWith("needs_acknowledge", "the source has a newer version. Send acknowledge to release it anyway");
    return { nc_program: {} };
  };
  const d = fakeDialogs(["checked on the shop floor", "checked on the shop floor"]);
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal: d.openModal, esc, REBUILT_WHAT_TO_DO });
  assert.equal(await ctx.releaseNcProgramFlow(send), true);
  assert.deepEqual(plain(sent), [{ note: "checked on the shop floor" }, { note: "checked on the shop floor", acknowledge: true }]);
  assert.equal(d.dialogs.length, 2);
  assert.equal(d.dialogs[1].label, "Release anyway");
  assert.match(d.dialogs[1].extra, /^<p>the source has a newer version\. Send acknowledge to release it anyway<\/p>$/);
  assert.equal(d.dialogs[1].fields[0].value, "checked on the shop floor", "the note carries over");
});

test("cancelling the release dialog or the Release anyway dialog sends nothing more", async () => {
  const sent = [];
  const cancelFirst = { openModal: async () => null };
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal: cancelFirst.openModal, esc, REBUILT_WHAT_TO_DO });
  assert.equal(await ctx.releaseNcProgramFlow(async b => sent.push(b)), false);
  assert.deepEqual(plain(sent), [], "cancel sends nothing");

  // The first dialog gets needs_acknowledge, then the user cancels the Release anyway dialog.
  const sent2 = [];
  let call = 0;
  const openModal = async (title, fields, opt) => {
    call++;
    if (call === 1) return opt.onSubmit({ note: "n" });
    return null;
  };
  const send = async b => { sent2.push(b); throw errorWith("needs_acknowledge", "newer version"); };
  const ctx2 = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal, esc, REBUILT_WHAT_TO_DO });
  assert.equal(await ctx2.releaseNcProgramFlow(send), false);
  assert.deepEqual(plain(sent2), [{ note: "n" }], "cancelling Release anyway sends no acknowledge");
});

test("the history lists each event in order with escaped text and a placeholder for a removed user", () => {
  const ctx = loadFunctions(["ncReleaseHistoryHTML"], { esc, fmtTime: () => "2d ago" });
  const html = ctx.ncReleaseHistoryHTML([
    { action: "released", by_name: "Sam <Ops>", at: "x", note: "<img src=x onerror=alert(1)>" },
    { action: "withdrawn", by_name: null, at: "y", note: "" },
  ]);
  assert.equal(html, "<ol><li><strong>Released</strong> · Sam &lt;Ops&gt; · 2d ago<div class='dim' style='white-space:pre-line'>&lt;img src=x onerror=alert(1)&gt;</div></li>" +
    "<li><strong>Withdrawn</strong> · Removed user · 2d ago</li></ol>");
  assert.equal(ctx.ncReleaseHistoryHTML([]), "<p class='muted'>No release events yet.</p>");
});

test("the Manufacturing page wires Release, Withdraw and History, and Withdraw needs an editor", () => {
  const start = app.indexOf("async function viewMfg(");
  const body = app.slice(start, app.indexOf("\nasync function itemsById(", start));
  assert.match(body, /const canEditMfg = isRole\("editor"\);/);
  assert.match(body, /p\.released && canEditMfg \? "<button class='small' data-ncw='"/);
  assert.match(body, /<button class='small' data-nch='" \+ p\.id \+ "'>History<\/button>/);
  assert.match(body, /"\/nc-programs\/" \+ b\.dataset\.nch \+ "\/releases"/);
  assert.match(body, /"\/nc-programs\/" \+ b\.dataset\.ncw \+ "\/withdraw", \{ note: v\.note \|\| "" \}/);
  assert.match(body, /"\/nc-programs\/" \+ b\.dataset\.ncr \+ "\/release", body/);
});

// The constant that app.js defines, read from the file, so the banner text is the same as the page.
const REBUILT_WHAT_TO_DO = JSON.parse(app.match(/const REBUILT_WHAT_TO_DO = (".*?");/)[1]);
const rebuiltPart = (item, version, number, bodies) => ({ item_id: item, file_version_id: version, part_number: number, rebuilt_differently: true, rebuilt_bodies: bodies });
const sheetProgram = (sources, extra) => Object.assign({ router_sheet: { nest_id: "n1", sheet_index: 0, stage: "cut", source_versions: sources } }, extra || {});

test("ncRebuiltOnSheet keeps only the rebuilt parts whose item and version are on the sheet", () => {
  const ctx = loadFunctions(["ncRebuiltOnSheet"], {});
  const program = sheetProgram([{ item_id: "A", file_version_id: "v1" }, { item_id: "B", file_version_id: "v2" }]);
  const detail = { rebuilt_parts: [
    rebuiltPart("A", "v1", "P-1", ["Body 1"]),
    rebuiltPart("A", "v9", "P-2", ["Body 2"]),
    rebuiltPart("C", "v3", "P-3", ["Body 3"]),
  ] };
  assert.deepEqual(plain(ctx.ncRebuiltOnSheet(program, detail)), [rebuiltPart("A", "v1", "P-1", ["Body 1"])]);
  assert.deepEqual(plain(ctx.ncRebuiltOnSheet({ router_sheet: null }, detail)), []);
  assert.deepEqual(plain(ctx.ncRebuiltOnSheet(program, {})), []);
});

test("ncRebuiltReleaseHTML is empty for none, names one part or two, and escapes text", () => {
  const ctx = loadFunctions(["ncRebuiltReleaseHTML"], { esc, REBUILT_WHAT_TO_DO });
  assert.equal(ctx.ncRebuiltReleaseHTML({ parts: [] }), "");
  assert.equal(ctx.ncRebuiltReleaseHTML(undefined), "");

  const one = ctx.ncRebuiltReleaseHTML({ parts: [rebuiltPart("A", "v1", "P-1", ["Body 1", "Body 2"])] });
  assert.match(one, /^<div class='banner' role='alert'><div><b>Rebuilt by SolidCraft\.<\/b> SolidCraft rebuilt the design of this part on the sheet of this program/);
  assert.match(one, /<ul><li><b>P-1<\/b>: Body 1 \| Body 2<\/li><\/ul>/);
  assert.ok(one.includes(REBUILT_WHAT_TO_DO));
  assert.match(one, /Release this program only if the rebuilt shape is correct\.<\/div><\/div>$/);

  const two = ctx.ncRebuiltReleaseHTML({ parts: [rebuiltPart("A", "v1", "P-1", ["x"]), rebuiltPart("B", "v2", "P-2", ["y"])] });
  assert.match(two, /rebuilt the design of these parts on the sheet/);
  assert.equal((two.match(/<li>/g) || []).length, 2);

  const escaped = ctx.ncRebuiltReleaseHTML({ parts: [rebuiltPart("A", "v1", "<i>P</i>", ["<b>Body</b>"])] });
  assert.ok(escaped.includes("<b>&lt;i&gt;P&lt;/i&gt;</b>"));
  assert.ok(escaped.includes("&lt;b&gt;Body&lt;/b&gt;"));
  assert.ok(!escaped.includes("<b>Body</b>"));

  assert.equal(ctx.ncRebuiltReleaseHTML({ parts: [], error: "<nest> failed" }),
    "<p class='dim'>The portal could not read the nest of this program, so it cannot show the parts that SolidCraft rebuilt: &lt;nest&gt; failed.</p>");
});

test("ncProgramRebuiltParts reads the nest of the sheet and skips the request without one", async () => {
  const calls = [];
  const api = async (method, path) => { calls.push([method, path]); return { detail: { rebuilt_parts: [rebuiltPart("A", "v1", "P-1", ["B"]), rebuiltPart("Z", "v0", "P-9", ["C"])] } }; };
  const ctx = loadFunctions(["ncRebuiltOnSheet", "ncProgramRebuiltParts"], { api });
  const program = sheetProgram([{ item_id: "A", file_version_id: "v1" }], { id: "p1" });
  const got = await ctx.ncProgramRebuiltParts({ ...program, router_sheet: { ...program.router_sheet, nest_id: "n/1 2" } });
  assert.deepEqual(plain(calls), [["GET", "/laser-nests/n%2F1%202"]]);
  assert.deepEqual(plain(got), { parts: [rebuiltPart("A", "v1", "P-1", ["B"])] });

  calls.length = 0;
  assert.deepEqual(plain(await ctx.ncProgramRebuiltParts({ router_sheet: null })), { parts: [] });
  assert.deepEqual(plain(calls), [], "no request without a router sheet");

  const failing = loadFunctions(["ncRebuiltOnSheet", "ncProgramRebuiltParts"], { api: async () => { throw new Error("nest gone"); } });
  assert.deepEqual(plain(await failing.ncProgramRebuiltParts(program)), { parts: [], error: "nest gone" });
});

test("the release dialog shows the rebuilt banner, and none keeps today's intro", async () => {
  const sent = [];
  const send = async b => { sent.push(b); return {}; };
  const d = fakeDialogs([""]);
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal: d.openModal, esc, REBUILT_WHAT_TO_DO });
  const rebuilt = { parts: [rebuiltPart("A", "v1", "P-1", ["Body 1"])] };
  assert.equal(await ctx.releaseNcProgramFlow(send, {}, rebuilt), true);
  assert.equal(d.dialogs[0].extra, ctx.ncRebuiltReleaseHTML(rebuilt));
  assert.notEqual(d.dialogs[0].extra, "");
  assert.deepEqual(plain(sent), [{ note: "" }], "the request does not change");

  const d2 = fakeDialogs([""]);
  const ctx2 = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal: d2.openModal, esc, REBUILT_WHAT_TO_DO });
  assert.equal(await ctx2.releaseNcProgramFlow(async () => ({})), true);
  assert.equal(await ctx2.releaseNcProgramFlow(async () => ({}), undefined, { parts: [] }), true);
  assert.equal(d2.dialogs[0].extra, "", "no rebuilt part gives an empty intro, as before");
  assert.equal(d2.dialogs[1].extra, "", "no rebuilt part gives an empty intro, as before");
});

test("the Release anyway dialog also shows the rebuilt banner after the message and the failed checks", async () => {
  const sent = [];
  const send = async b => { sent.push(b); if (!b.acknowledge) throw errorWith("needs_acknowledge", "newer version"); return {}; };
  const d = fakeDialogs(["n", "n"]);
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"], { openModal: d.openModal, esc, REBUILT_WHAT_TO_DO });
  const rebuilt = { parts: [rebuiltPart("A", "v1", "P-1", ["Body 1"]), rebuiltPart("B", "v2", "P-2", ["Body 2"])] };
  const program = { checks: [{ name: "wall", passed: false, detail: "thin" }] };
  assert.equal(await ctx.releaseNcProgramFlow(send, program, rebuilt), true);
  assert.deepEqual(plain(sent), [{ note: "n" }, { note: "n", acknowledge: true }]);
  const extra = d.dialogs[1].extra;
  assert.match(extra, /^<p>newer version<\/p><ul class='dim'>/);
  assert.ok(extra.endsWith(ctx.ncRebuiltReleaseHTML(rebuilt)));
  assert.match(extra, /rebuilt the design of these parts/);
});
