// Shop-floor pull checks for the web portal's Manufacturing page: Download shows only for a
// released program with a file, Pulls shows only for an editor, the pull rows escape server
// text, and a download saves the file under the name the server sends.
// Run with: node --test crates/pdm-api/tests/web-ui-nc-pulls.test.cjs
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

const ctx = loadFunctions(["ncFileButtons", "ncPullsHTML"], { esc, fmtTime });
const withFile = { id: "p1", released: true, gcode_sha256: "a".repeat(64) };

test("Download shows for a released program with a file, to every role", () => {
  assert.match(ctx.ncFileButtons(withFile, false), /data-ncd='p1'>Download</);
  assert.match(ctx.ncFileButtons(withFile, true), /data-ncd='p1'>Download</);
});

test("Download hides for an unreleased program or a program with no file", () => {
  assert.doesNotMatch(ctx.ncFileButtons({ ...withFile, released: false }, true), /data-ncd/);
  assert.doesNotMatch(ctx.ncFileButtons({ id: "p2", released: true, gcode_sha256: null }, true), /data-ncd/);
});

test("Pulls shows for an editor only", () => {
  assert.match(ctx.ncFileButtons(withFile, true), /data-ncl='p1'>Pulls</);
  assert.doesNotMatch(ctx.ncFileButtons(withFile, false), /data-ncl/);
  assert.doesNotMatch(ctx.ncFileButtons({ ...withFile, released: false }, false), /data-ncl/);
});

test("the pull list names the user, the time and the first 12 digest characters", () => {
  const html = ctx.ncPullsHTML([
    { id: 2, sha256: "0123456789abcdef0123", by_name: "Ana Shop", by_user: "u1", at: "2026-12-07T10:00:00Z" },
    { id: 1, sha256: "ffffffffffffffff", by_name: null, by_user: null, at: "2026-12-06T10:00:00Z" },
  ]);
  assert.match(html, /<strong>Ana Shop<\/strong>/);
  assert.match(html, /<span class='mono'>0123456789ab<\/span>/);
  assert.doesNotMatch(html, /0123456789abc/, "only 12 characters of the digest");
  assert.match(html, /<strong>Removed user<\/strong>/);
  assert.equal(ctx.ncPullsHTML([]), "<p class='muted'>No downloads yet.</p>");
});

test("pull rows escape the user name", () => {
  const html = ctx.ncPullsHTML([
    { id: 1, sha256: "abc", by_name: "<img src=x onerror=alert(1)>", by_user: "u2", at: "2026-12-07T10:00:00Z" },
  ]);
  assert.doesNotMatch(html, /<img/);
  assert.match(html, /&lt;img src=x onerror=alert\(1\)&gt;/);
});

test("a download saves the file under the name in content-disposition, with the session token", async () => {
  const calls = [];
  const saved = [];
  const fakeFetch = async (url, opts) => {
    calls.push({ url, auth: opts.headers.Authorization });
    return {
      ok: true,
      headers: { get: name => (name === "content-disposition" ? 'attachment; filename="bracket 01.nc"' : null) },
      blob: async () => ({ size: 3 }),
    };
  };
  const doc = { createElement: () => ({ click(){ saved.push(this.download); }, remove(){} }), body: { appendChild(){} } };
  const globals = {
    esc, fetch: fakeFetch, document: doc, TOKEN: "tok-1", toast(){},
    URL: { createObjectURL: () => "blob:x", revokeObjectURL(){} }, setTimeout(){},
  };
  const c = loadFunctions(["downloadNcProgramFile"], globals);
  await c.downloadNcProgramFile("p1");
  assert.deepEqual(calls, [{ url: "/nc-programs/p1/file", auth: "Bearer tok-1" }]);
  assert.deepEqual(saved, ["bracket 01.nc"]);
});
