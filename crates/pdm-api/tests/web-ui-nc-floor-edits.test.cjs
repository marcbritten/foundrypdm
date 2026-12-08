// Floor-edit checks for the web portal's Manufacturing page: the Floor edits button shows for an
// editor only, the list escapes the note and the line text, and the changed lines show with
// their marks.
// Run with: node --test crates/pdm-api/tests/web-ui-nc-floor-edits.test.cjs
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
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    vm.runInContext(app.slice(start, end < 0 ? app.length : start + end), context);
  }
  return context;
}
const esc = s => String(s ?? "").replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);
const fmtTime = () => "just now";

const ctx = loadFunctions(["ncFileButtons", "ncFloorEditsHTML", "ncFloorEditOriginHTML"], { esc, fmtTime });
const program = { id: "p1", released: true, gcode_sha256: "a".repeat(64) };

test("Floor edits shows for an editor only", () => {
  assert.match(ctx.ncFileButtons(program, true), /data-nfe='p1'>Floor edits</);
  assert.doesNotMatch(ctx.ncFileButtons(program, false), /data-nfe/);
  assert.doesNotMatch(ctx.ncFileButtons({ ...program, released: false }, false), /data-nfe/);
});

test("the list escapes the note and the line text", () => {
  const html = ctx.ncFloorEditsHTML([{
    noticed_at: "2026-12-07T10:00:00Z",
    recorded_by_name: "Ana Shop",
    sha256_after: "0123456789abcdef0123",
    lines_added: 1,
    lines_removed: 1,
    note: "<img src=x onerror=alert(1)>",
    lines: [{ at: 3, op: "+", text: "<script>alert(2)</script>" }],
  }]);
  assert.doesNotMatch(html, /<img/);
  assert.doesNotMatch(html, /<script/);
  assert.match(html, /&lt;img src=x onerror=alert\(1\)&gt;/);
  assert.match(html, /&lt;script&gt;alert\(2\)&lt;\/script&gt;/);
});

test("the changed lines show with their - and + marks", () => {
  const html = ctx.ncFloorEditsHTML([{
    noticed_at: "2026-12-07T10:00:00Z",
    recorded_by_name: "Ana Shop",
    sha256_after: "0123456789abcdef0123",
    lines_added: 1,
    lines_removed: 1,
    note: "",
    lines: [{ at: 3, op: "-", text: "G0 X0 Y0" }, { at: 3, op: "+", text: "G0 X5 Y0" }],
  }]);
  assert.match(html, /<pre class='mono'[^>]*>- 3 G0 X0 Y0\n\+ 3 G0 X5 Y0<\/pre>/);
  assert.match(html, /<span class='mono'>0123456789ab<\/span>/);
  assert.doesNotMatch(html, /0123456789abc/, "only 12 characters of the digest");
  assert.match(html, /1 added, 1 removed/);
});

test("a log row with no listed lines says so, and an empty log says so", () => {
  const html = ctx.ncFloorEditsHTML([{
    noticed_at: "2026-12-07T10:00:00Z",
    recorded_by_name: null,
    sha256_after: "abc",
    lines_added: null,
    lines_removed: null,
    note: "",
    lines: null,
  }]);
  assert.match(html, /Removed user/);
  assert.match(html, /The changed lines were not listed\./);
  assert.match(html, /\? added, \? removed/);
  assert.equal(ctx.ncFloorEditsHTML([]), "<p class='muted'>No floor edits yet.</p>");
});
