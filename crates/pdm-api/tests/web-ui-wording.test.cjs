// Plain words for codes the server sends: job kinds and states, lifecycle states in dialogs,
// and messages that read correctly when another message wraps them.
// Run with: node --test crates/pdm-api/tests/web-ui-wording.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

// A function or a top-level `const` table ends at the next top-level statement.
function slice(start){
  const rest = app.slice(start + 1);
  const end = rest.search(/\n(?:async function |function |const |let |\/\/)/);
  return app.slice(start, end < 0 ? app.length : start + 1 + end);
}
function load(names, globals){
  const context = vm.createContext(Object.assign({ console }, globals));
  for (const name of names){
    let start = app.indexOf("\nconst " + name + " = ");
    if (start < 0) start = app.indexOf("\nfunction " + name + "(");
    if (start < 0) start = app.indexOf("\nasync function " + name + "(");
    assert(start >= 0, "missing " + name);
    vm.runInContext(slice(start + 1).replace(/^const /, "var "), context);
  }
  return context;
}
const JOBS = ["esc", "ownEntry", "humanize", "JOB_KINDS", "jobKindLabel", "JOB_STATES", "jobStateLabel", "progressBarHtml", "jobProgressHtml", "jobsTable"];
const esc = s => String(s ?? "").replace(/[&<>"']/g, c => "&#" + c.charCodeAt(0) + ";");

test("the Jobs page names each job kind in words and keeps the code in the tooltip", () => {
  const c = load(JOBS, { fmtTime: () => "just now" });
  assert.equal(c.jobKindLabel("preview.render"), "Preview");
  assert.equal(c.jobKindLabel("cad.convert"), "CAD conversion");
  assert.equal(c.jobKindLabel("laser.nest"), "Nest");
  assert.equal(c.jobKindLabel("some.new_kind"), "Some new kind", "an unknown kind still reads as words");
  assert.equal(c.jobKindLabel(undefined), "", "a missing kind shows nothing, not undefined");
  const html = c.jobsTable([
    { kind: "preview.render", status: "done", attempts: 1, max_attempts: 3, created_at: "", last_error: "" },
    { kind: "cad.convert", status: "dead", attempts: 3, max_attempts: 3, created_at: "", last_error: "no CLI" }]);
  assert.match(html, /<td title='preview\.render'>Preview<\/td>/);
  assert.match(html, /<span class='jobstat done'>Done<\/span>/);
  assert.match(html, />Failed, no retries left<\/span>/);
  assert.doesNotMatch(html, /undefined|>done<|>dead</);
});

test("the Mark obsolete dialog shows lifecycle states as their badge words", async () => {
  let extra = "";
  const c = load(["ownEntry", "humanize", "LIFECYCLE", "lifecycleLabel", "doLifecycle"], {
    openModal: async (title, fields, opt, x) => { extra = x; return null; },
    esc, ALLITEMS: [], CUR_RELOAD: () => {},
  });
  await c.doLifecycle("i1", "obsolete", { part_number: "BE-1", lifecycle_state: "in_review" });
  assert.match(extra, /from In review to Obsolete/);
  assert.doesNotMatch(extra, /In_review/);
});

test("server messages read as one clause, so they fit after a colon and inside parentheses", () => {
  const start = app.indexOf("\nfunction apiErrorText(");
  const body = slice(start + 1);
  const plain = [...body.matchAll(/plain = (?:[^"]*\? )?"([^"]+)"/g)].map(m => m[1]);
  assert.ok(plain.length >= 6, "found the plain messages");
  for (const p of plain){
    assert.doesNotMatch(p, /\.\s/, "no full stop inside: " + p);
    assert.doesNotMatch(p, /[;—–]/, "no semicolon or dash: " + p);
    assert.equal(p[0], p[0].toLowerCase(), "starts lowercase after a colon: " + p);
  }
});
