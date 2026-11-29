// Task menu: nesting is one background task among others, with a queue and a bar.
// Run with: node --test crates/pdm-api/tests/web-ui-tasks.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("fs");
const path = require("path");
const vm = require("vm");

const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const html = fs.readFileSync(path.join(__dirname, "../static/index.html"), "utf8");

function load(names, extra){
  const ctx = vm.createContext(Object.assign({
    document: { hidden: false, querySelector: () => null },
    ROUTE: { name: "dashboard" },
    ME: null, TOKEN: "",
  }, extra));
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing " + name);
    const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function |\nconst /);
    vm.runInContext(app.slice(asyncStart, end < 0 ? app.length : start + end), ctx);
  }
  const blockStart = app.indexOf("const JOB_NAMES");
  const blockEnd = app.indexOf("async function viewDashboard");
  assert(blockStart > 0 && blockEnd > blockStart, "task block");
  vm.runInContext(app.slice(blockStart, blockEnd), ctx);
  return ctx;
}

const ctx = load(["esc", "ownEntry"]);

test("a nest is a task, not a laser-only job", () => {
  assert.equal(ctx.jobName({ kind: "laser.nest" }), "Nest");
  assert.equal(ctx.jobName({ kind: "preview.render" }), "Preview");
  assert.equal(ctx.jobName({ kind: "cad.mystery" }), "cad.mystery");
  assert.equal(ctx.jobDetail({ kind: "laser.nest", payload: { name: "Bracket" }, progress_note: "Solving layout" }),
    "Bracket · Solving layout");
});

const plain = v => JSON.parse(JSON.stringify(v));

test("the header summarises running work and the queue", () => {
  assert.deepEqual(plain(ctx.taskSummary([])), { label: "Tasks", pct: 0, indeterminate: false, idle: true });
  const jobs = [
    { status: "running", progress: 40, kind: "laser.nest" },
    { status: "running", progress: 80, kind: "preview.render" },
    { status: "queued", kind: "cad.solidcraft" },
    { status: "done", kind: "preview.render" },
  ];
  assert.deepEqual(plain(ctx.taskSummary(jobs)), { label: "2 running · 1 queued", pct: 60, indeterminate: false, idle: false });
  assert.equal(ctx.taskSummary([{ status: "running", kind: "laser.nest" }]).indeterminate, true);
  const groups = ctx.taskGroups(jobs);
  assert.equal(groups.running.length, 2);
  assert.equal(groups.queued.length, 1);
});

test("the dropdown lists what is running and what is still queued", () => {
  const html = ctx.taskDropHtml([
    { status: "running", progress: 40, kind: "laser.nest", progress_note: "Solving layout", payload: {} },
    { status: "queued", kind: "sheet.flat-pattern", payload: { filename: "panel.sc" } },
  ]);
  assert.match(html, /Running/);
  assert.match(html, /Queue/);
  assert.match(html, />Nest</);
  assert.match(html, /Solving layout/);
  assert.match(html, /40%/);
  assert.match(html, /Queued/);
  assert.match(html, /Flat pattern/);
  assert.match(html, /panel\.sc/);
  assert.match(html, /id='taskall'/);
  assert.match(ctx.taskDropHtml([]), /Nothing is running or waiting/);
});

test("the sidebar and the header use Nesting and a task menu", () => {
  assert.match(html, /data-nav="laser-nests"[^>]*>[\s\S]*Nesting/);
  assert.doesNotMatch(html, />Laser Nests</);
  assert.match(html, /id="taskbtn"/);
  assert.match(html, /id="taskdrop"/);
  assert.match(app, /Tasks at once/);
  assert.match(app, /CPU cores per task/);
  assert.match(app, /\/settings\/worker-limits/);
});
