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
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML"], { openModal: d.openModal, esc });
  assert.equal(await ctx.releaseNcProgramFlow(send), true);
  assert.deepEqual(plain(sent), [{ note: "first line\nsecond" }]);
  assert.equal(d.dialogs[0].title, "Release NC program");
  assert.equal(d.dialogs[0].label, "Release");
  assert.deepEqual(d.dialogs[0].fields[0], { id: "note", label: "Note", type: "textarea", placeholder: "Optional", value: "" });

  const sent2 = [];
  const d2 = fakeDialogs([""]);
  const ctx2 = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML"], { openModal: d2.openModal, esc });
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
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML"], { openModal: d.openModal, esc });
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
  const ctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML"], { openModal: cancelFirst.openModal, esc });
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
  const ctx2 = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML"], { openModal, esc });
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
