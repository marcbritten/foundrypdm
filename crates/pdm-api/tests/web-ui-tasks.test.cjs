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
    isRole: () => true,
  }, extra));
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing " + name);
    const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function |\nconst /);
    vm.runInContext(app.slice(asyncStart, end < 0 ? app.length : start + end), ctx);
  }
  // From the job words (JOB_KINDS, jobKindLabel, jobStateLabel) to the dashboard: jobsTable uses them.
  const blockStart = app.indexOf("const JOB_KINDS");
  const blockEnd = app.indexOf("async function viewDashboard");
  assert(blockStart > 0 && blockEnd > blockStart, "task block");
  vm.runInContext(app.slice(blockStart, blockEnd), ctx);
  return ctx;
}

const ctx = load(["esc", "ownEntry", "humanize"]);

test("a nest is a task, not a laser-only job", () => {
  assert.equal(ctx.jobName({ kind: "laser.nest" }), "Nest");
  assert.equal(ctx.jobName({ kind: "preview.render" }), "Preview");
  assert.equal(ctx.jobName({ kind: "cad.mystery" }), "cad.mystery");
  assert.equal(ctx.jobDetail({ kind: "laser.nest", payload: { name: "Bracket" }, progress_note: "Solving layout" }),
    "Bracket · Solving layout");
});

test("the Jobs table names each job and its state in words", () => {
  const jctx = load(["esc", "ownEntry", "humanize"], { fmtTime: () => "just now" });
  const html = jctx.jobsTable([
    { id: "d1", status: "dead", kind: "cad.convert", progress: 10, progress_note: "Converting", attempts: 3, max_attempts: 3, created_at: "", last_error: "bad file", payload: {} },
    { id: "r1", status: "running", kind: "laser.nest", progress: 40, progress_note: "Solving layout", attempts: 1, max_attempts: 3, created_at: "", last_error: "", payload: {} },
  ]);
  assert.match(html, /CAD conversion/);
  assert.match(html, /Failed, no retries left/);
  assert.match(html, /bad file/);
  assert.match(html, /3\/3/);
  assert.match(html, />Nest</);
  assert.match(html, /Solving layout/);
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

test("one running task shows its stage on the header", () => {
  assert.equal(ctx.taskSummary([{ status: "running", progress: 40, progress_note: "Solving layout", kind: "laser.nest" }]).label,
    "Solving layout 40%");
  assert.equal(ctx.taskSummary([{ status: "running", kind: "laser.nest" }]).label, "1 running");
  assert.equal(ctx.nestProgressInner(
    { id: "n1", status: "running" },
    [{ status: "running", progress: 40, progress_note: "Solving layout", payload: { nest_id: "n1" } }]
  ).includes("40%"), true);
  assert.equal(ctx.nestProgressInner({ id: "n1", status: "completed" },
    [{ status: "running", progress: 40, payload: { nest_id: "n1" } }]), "");
});

// A small stand-in for the nodes the task poll writes into.
function taskPage(ids){
  const els = new Map();
  const mk = id => ({
    id, hidden: false, textContent: "", innerHTML: "", dataset: {}, style: {}, title: "",
    classList: { toggle(){} }, setAttribute(){}, children: [],
    querySelector(){ return null; }
  });
  for (const id of ids) els.set(id, mk(id));
  const document = {
    hidden: false,
    getElementById: id => els.get(id) || null,
    querySelector: () => null,
    querySelectorAll: () => [],
    createElement: () => mk(""),
    createDocumentFragment: () => ({ children: [], appendChild(n){ this.children.push(n); } }),
  };
  return { els, document, $: id => document.getElementById(id) };
}

const job = (over) => Object.assign({
  id: "j1", status: "running", progress: 10, progress_note: "Converting", kind: "cad.convert",
  payload: {}, attempts: 1, max_attempts: 3, created_at: "", last_error: ""
}, over);

test("a finished job updates on the Jobs page and leaves the header", async () => {
  const page = taskPage(["tasklabel", "taskbar", "taskbar-fill", "taskbtn", "taskdrop", "jobslist", "jobscount", "activejobs"]);
  const calls = [];
  const live = load(["esc", "ownEntry", "humanize"], {
    document: page.document, $: page.$,
    ME: { user: { id: "u" } }, TOKEN: "t", ROUTE: { name: "jobs" }, NC: { active: false },
    fmtTime: () => "just now",
    fetch: async (url) => {
      calls.push(String(url));
      if (String(url).includes("active=1")) return { ok: true, json: async () => ({ jobs: [] }) };
      return { ok: true, json: async () => ({ jobs: [
        job({ id: "dead", status: "dead", progress: 10, progress_note: "Converting", attempts: 3, last_error: "bad file" }),
        job({ id: "ok", status: "done", progress: 100, progress_note: "Done", kind: "preview.render" }),
      ] }) };
    },
  });
  await live.refreshTasks();
  assert.deepEqual(calls, ["/jobs?active=1&limit=40", "/jobs?limit=100"]);
  assert.equal(page.els.get("tasklabel").textContent, "Tasks");
  const table = page.els.get("jobslist").innerHTML;
  assert.match(table, /Failed, no retries left/);
  assert.match(table, /bad file/);
  assert.match(table, /3\/3/);
  assert.match(table, />Done</);
  assert.equal(page.els.get("jobscount").textContent, "2 recent background jobs");
  assert.doesNotMatch(table, />Running</);
});

test("the dashboard Active jobs table follows the queue, including jobs that finish", async () => {
  const page = taskPage(["tasklabel", "taskbar", "taskbar-fill", "taskbtn", "taskdrop", "activejobs"]);
  let active = [job({ progress: 40, progress_note: "Solving layout", kind: "laser.nest" })];
  const live = load(["esc", "ownEntry", "humanize"], {
    document: page.document, $: page.$,
    ME: { user: { id: "u" } }, TOKEN: "t", ROUTE: { name: "dashboard" }, NC: { active: false },
    fmtTime: () => "just now",
    fetch: async () => ({ ok: true, json: async () => ({ jobs: active }) }),
  });
  await live.refreshTasks();
  assert.match(page.els.get("activejobs").innerHTML, /Solving layout/);
  assert.equal(page.els.get("tasklabel").textContent, "Solving layout 40%");
  active = [];
  await live.refreshTasks();
  assert.match(page.els.get("activejobs").innerHTML, /No background jobs/);
  assert.equal(page.els.get("tasklabel").textContent, "Tasks");
});

test("an open nest keeps its detail and reloads when the run finishes", () => {
  function El(cls){
    this.className = cls || "";
    this.children = [];
    this.dataset = {};
    this.style = { display: "" };
    this.parent = null;
    this.id = "";
  }
  El.prototype.querySelectorAll = function(sel){
    const cls = sel.slice(1);
    const out = [];
    const walk = el => {
      if (String(el.className).split(/\s+/).includes(cls)) out.push(el);
      el.children.forEach(walk);
    };
    this.children.forEach(walk);
    return out;
  };
  El.prototype.querySelector = function(sel){ return this.querySelectorAll(sel)[0] || null; };
  El.prototype.appendChild = function(ch){
    if (ch.parent) ch.parent.children = ch.parent.children.filter(c => c !== ch);
    ch.parent = this;
    this.children.push(ch);
    return ch;
  };
  El.prototype.replaceWith = function(ch){
    const parent = this.parent;
    if (!parent) return;
    const i = parent.children.indexOf(this);
    parent.children.splice(i, 1);
    this.parent = null;
    if (ch.parent) ch.parent.children.splice(ch.parent.children.indexOf(ch), 1);
    ch.parent = parent;
    parent.children.splice(i, 0, ch);
  };
  El.prototype.replaceChildren = function(frag){
    const incoming = frag.children.slice();
    this.children = [];
    for (const n of incoming) this.appendChild(n);
  };
  Object.defineProperty(El.prototype, "innerHTML", {
    set(html){
      this.children = [];
      const id = (/data-id='([^']*)'/.exec(html) || [])[1];
      if (!id) return;
      const row = new El("ln-row");
      row.dataset.id = id;
      row.dataset.status = (/data-status='([^']*)'/.exec(html) || [])[1] || "";
      const detail = new El("ln-detail");
      detail.id = "ln-" + id;
      row.appendChild(detail);
      this.appendChild(row);
    }
  });
  Object.defineProperty(El.prototype, "firstElementChild", { get(){ return this.children[0] || null; } });
  function Frag(){ this.children = []; }
  Frag.prototype.appendChild = function(ch){
    if (ch.parent){ ch.parent.children = ch.parent.children.filter(c => c !== ch); ch.parent = null; }
    this.children.push(ch);
  };
  const view = new El("");
  view.id = "view";
  const list = new El("ln-list");
  view.appendChild(list);
  const row = new El("ln-row");
  row.dataset.id = "n1";
  row.dataset.status = "running";
  const detail = new El("ln-detail");
  detail.id = "ln-n1";
  detail.dataset.loaded = "1";
  detail.style.display = "";
  detail.marker = "open-sheets";
  row.appendChild(detail);
  list.appendChild(row);
  const reloads = [];
  const live = load(["esc", "ownEntry"], {
    document: {
      hidden: false,
      getElementById: id => id === "view" ? view : null,
      createElement: () => new El(""),
      createDocumentFragment: () => new Frag(),
      querySelector: () => null,
      querySelectorAll: () => [],
    },
    nestRow: n => "<div class='ln-row' data-id='" + n.id + "' data-status='" + n.status + "'></div>",
    toggleNestDetail: (r, force) => { reloads.push([r.dataset.id, !!force, r.querySelector(".ln-detail").marker]); },
    NC: { active: false },
  });
  const jobs = [{ status: "running", progress: 75, progress_note: "Writing sheets", payload: { nest_id: "n1" } }];
  live.paintNestList([{ id: "n1", status: "running", error: "", stale: false }], jobs);
  const kept = list.querySelectorAll(".ln-row")[0].querySelector(".ln-detail");
  assert.equal(kept.marker, "open-sheets");
  assert.deepEqual(reloads, []);
  live.paintNestList([{ id: "n1", status: "completed", error: "", stale: false }], []);
  assert.equal(list.querySelectorAll(".ln-row")[0].querySelector(".ln-detail").marker, "open-sheets");
  assert.deepEqual(reloads, [["n1", true, "open-sheets"]]);
});
