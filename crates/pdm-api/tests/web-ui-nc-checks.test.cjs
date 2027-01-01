// Check and floor-edit detail checks for the web portal's Manufacturing page: a failed check shows
// its name and detail, a program with every check passed says so, the release dialog names the
// failed checks, and a floor edit shows the computer, the user, the file name and the file time
// when the client sent them.
// Run with: node --test crates/pdm-api/tests/web-ui-nc-checks.test.cjs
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
const fmtTime = () => "just now";

const ctx = loadFunctions(["ncFailedChecksHTML", "ncProvenanceHTML", "ncFloorEditOriginHTML", "ncFloorEditsHTML"],
  { esc, fmtTime });

test("a failed check shows its count, its name and its detail", () => {
  const html = ctx.ncProvenanceHTML({
    checks: [
      { name: "bore_depth", passed: false, detail: "0.3 mm deep, 0.5 mm wanted" },
      { name: "tab_count", passed: true, detail: "" },
    ],
  });
  assert.match(html, /1 failed check</);
  assert.match(html, /bore_depth/);
  assert.match(html, /0\.3 mm deep, 0\.5 mm wanted/);
  assert.doesNotMatch(html, /tab_count/);
});

test("two failed checks are written in the plural", () => {
  const html = ctx.ncProvenanceHTML({ checks: [{ name: "a", passed: false }, { name: "b", passed: false }] });
  assert.match(html, /2 failed checks</);
});

test("a program with every check passed says so", () => {
  const html = ctx.ncProvenanceHTML({ checks: [{ name: "a", passed: true }, { name: "b", passed: true }] });
  assert.match(html, /All 2 checks passed/);
  assert.doesNotMatch(html, /failed/);
});

test("a program with no checks shows no check line", () => {
  assert.equal(ctx.ncProvenanceHTML({ checks: [] }), "");
  assert.equal(ctx.ncProvenanceHTML({}), "");
});

test("the check name and detail are escaped", () => {
  const html = ctx.ncFailedChecksHTML([{ name: "<b>x</b>", passed: false, detail: "<i>y</i>\nline 2" }]);
  assert.doesNotMatch(html, /<b>x/);
  assert.match(html, /&lt;b&gt;x&lt;\/b&gt;/);
  assert.match(html, /&lt;i&gt;y&lt;\/i&gt;<br>line 2/);
});

test("the release dialog names the failed checks as a cause", async () => {
  const dialogs = [];
  const openModal = async (title, fields, opt, extra) => {
    dialogs.push({ title, extra: extra || "" });
    if (!opt.onSubmit) return null;
    if (title === "Release NC program") return opt.onSubmit({ note: "" });
    return opt.onSubmit({ note: "" });
  };
  const send = async body => {
    if (!body.acknowledge) {
      const e = new Error("the program has 1 failed check. Send acknowledge to release it anyway");
      e.reason = "needs_acknowledge";
      throw e;
    }
    return { nc_program: {} };
  };
  const dctx = loadFunctions(["ncNoteField", "releaseNcProgramFlow", "ncFailedChecksHTML", "ncRebuiltReleaseHTML"],
    { esc, openModal, REBUILT_WHAT_TO_DO: "" });
  const program = { id: "p1", checks: [{ name: "bore_depth", passed: false, detail: "too deep" }] };
  assert.equal(await dctx.releaseNcProgramFlow(send, program), true);
  assert.equal(dialogs[1].title, "Release anyway?");
  assert.match(dialogs[1].extra, /the program has 1 failed check/);
  assert.match(dialogs[1].extra, /bore_depth/);
  assert.match(dialogs[1].extra, /too deep/);
});

test("a floor edit shows the computer, the user, the file name and the file time", () => {
  const html = ctx.ncFloorEditsHTML([{
    noticed_at: "2026-12-01T10:00:00Z",
    sha256_after: "a".repeat(64),
    lines_added: 1,
    lines_removed: 0,
    lines: null,
    workstation: "PC-3",
    os_user: "shop",
    file_name: "bracket.nc",
    file_modified_at: "2026-12-01T09:50:00Z",
  }]);
  assert.match(html, /Computer PC-3/);
  assert.match(html, /User shop/);
  assert.match(html, /File bracket\.nc/);
  assert.match(html, /File time just now/);
});

test("a floor edit with empty details shows no detail line", () => {
  const html = ctx.ncFloorEditsHTML([{
    noticed_at: "2026-12-01T10:00:00Z",
    sha256_after: "a".repeat(64),
    lines_added: 0,
    lines_removed: 0,
    lines: null,
    workstation: "",
    os_user: "",
    file_name: "",
    file_modified_at: null,
  }]);
  assert.doesNotMatch(html, /Computer|File time|File /);
});

test("the floor-edit details are escaped", () => {
  const html = ctx.ncFloorEditOriginHTML({ workstation: "<i>pc</i>", os_user: "<b>u</b>" });
  assert.doesNotMatch(html, /<i>pc/);
  assert.match(html, /&lt;i&gt;pc&lt;\/i&gt;/);
  assert.match(html, /&lt;b&gt;u&lt;\/b&gt;/);
});
