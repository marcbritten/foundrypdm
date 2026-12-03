// Run with: node --test crates/pdm-api/tests/web-ui-external-ids.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

function loadFunctions(names, globals){
  const context = vm.createContext(globals || {});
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

// A top-level const, such as a label table, up to the end of its statement.
function loadConst(name, context){
  const start = app.indexOf("const " + name + " =");
  assert(start >= 0, "missing const " + name);
  const m = app.slice(start).match(/;\r?\n/);
  vm.runInContext(app.slice(start, start + m.index + 1), context);
}

// Values made inside the vm have another Array and Object prototype, so compare plain copies.
const plain = value => JSON.parse(JSON.stringify(value));

const PURE = ["externalIdRows", "knownExternalSystems", "checkExternalSystem", "checkExternalId", "externalIdsHtml", "esc", "capFirst"];

test("externalIdRows sorts the IDs by system and gives nothing for other input", () => {
  const ctx = loadFunctions(PURE);
  assert.deepEqual(plain(ctx.externalIdRows({ erp: "J-55", crm: "1234" })), [["crm", "1234"], ["erp", "J-55"]]);
  assert.deepEqual(plain(ctx.externalIdRows({})), []);
  assert.deepEqual(plain(ctx.externalIdRows(undefined)), []);
  assert.deepEqual(plain(ctx.externalIdRows(null)), []);
  assert.deepEqual(plain(ctx.externalIdRows(["crm"])), []);
  assert.deepEqual(plain(ctx.externalIdRows("crm")), []);
});

test("knownExternalSystems gives the unique sorted systems of all projects", () => {
  const ctx = loadFunctions(PURE);
  const projects = [
    { id: "a", external_ids: { erp: "J-55", crm: "1" } },
    { id: "b", external_ids: { crm: "2", tracker: "T-9" } },
    { id: "c" },
    { id: "d", external_ids: null },
    null,
  ];
  assert.deepEqual(plain(ctx.knownExternalSystems(projects)), ["crm", "erp", "tracker"]);
  assert.deepEqual(plain(ctx.knownExternalSystems([])), []);
  assert.deepEqual(plain(ctx.knownExternalSystems(undefined)), []);
});

test("checkExternalSystem trims and lowercases like the server", () => {
  const ctx = loadFunctions(PURE);
  assert.deepEqual(plain(ctx.checkExternalSystem("  CRM ")), { value: "crm", error: "" });
  assert.deepEqual(plain(ctx.checkExternalSystem("1erp")), { value: "1erp", error: "" });
  assert.deepEqual(plain(ctx.checkExternalSystem("a.b_c-d")), { value: "a.b_c-d", error: "" });
  assert.deepEqual(plain(ctx.checkExternalSystem("a".repeat(40))).error, "");
});

test("checkExternalSystem gives the server's messages", () => {
  const ctx = loadFunctions(PURE);
  assert.equal(ctx.checkExternalSystem("   ").error, "Enter a system name.");
  assert.equal(ctx.checkExternalSystem(undefined).error, "Enter a system name.");
  assert.equal(ctx.checkExternalSystem("a".repeat(41)).error, "Use at most 40 characters.");
  const chars = "Use lowercase letters, digits, dots, hyphens or underscores. Start with a letter or a digit.";
  for (const bad of ["bad system!", "-crm", ".crm", "_crm", "crm/erp", "crm é"]) {
    assert.equal(ctx.checkExternalSystem(bad).error, chars, bad);
  }
});

test("checkExternalId keeps the case and the inside spaces", () => {
  const ctx = loadFunctions(PURE);
  assert.deepEqual(plain(ctx.checkExternalId("  E-1042 Ab  ")), { value: "E-1042 Ab", error: "" });
  assert.deepEqual(plain(ctx.checkExternalId("x".repeat(200))).error, "");
});

test("checkExternalId gives the server's messages", () => {
  const ctx = loadFunctions(PURE);
  assert.equal(ctx.checkExternalId("   ").error, "Enter the ID.");
  assert.equal(ctx.checkExternalId("").error, "Enter the ID.");
  assert.equal(ctx.checkExternalId("x".repeat(201)).error, "Use at most 200 characters.");
  assert.equal(ctx.checkExternalId("a\tb").error, "Remove the control characters.");
  assert.equal(ctx.checkExternalId("a\u007fb").error, "Remove the control characters.");
});

test("externalIdsHtml escapes the system and the ID", () => {
  const ctx = loadFunctions(PURE);
  const html = ctx.externalIdsHtml({ external_ids: { "<crm>": "1'2<3" } }, true, ["<crm>"]);
  assert.ok(!html.includes("<crm>"), "raw system must not appear");
  assert.ok(!html.includes("1'2<3"), "raw ID must not appear");
  assert.ok(html.includes("&lt;crm&gt;"));
  assert.ok(html.includes("1&#39;2&lt;3"));
  assert.ok(html.includes("data-ext-rm='&lt;crm&gt;'"));
  assert.ok(html.includes("aria-label='Remove the &lt;crm&gt; ID'"));
  assert.ok(html.includes("<option value='&lt;crm&gt;'></option>"));
});

test("externalIdsHtml gives an editor the table, the Remove buttons and the add form", () => {
  const ctx = loadFunctions(PURE);
  const html = ctx.externalIdsHtml({ external_ids: { crm: "1234" } }, true, ["crm", "erp"]);
  assert.ok(html.includes("<h2 class='sec' style='margin-bottom:6px'>External IDs</h2>"));
  assert.ok(html.includes("data-ext-rm='crm'"));
  assert.ok(html.includes("aria-label='Remove the crm ID'"));
  assert.ok(html.includes("<form id='ext-add' novalidate>"));
  assert.ok(html.includes("<label for='ext-system'>System</label>"));
  assert.ok(html.includes("id='ext-system' list='ext-systems'"));
  assert.ok(html.includes("<datalist id='ext-systems'><option value='crm'></option><option value='erp'></option></datalist>"));
  assert.ok(html.includes("<label for='ext-value'>External ID</label>"));
  assert.ok(html.includes("id='ext-value' autocomplete='off' placeholder='e.g. 1042' aria-describedby='ext-value-msg'"));
  assert.ok(html.includes("id='ext-system-msg'"));
  assert.ok(html.includes("id='ext-replace-note' role='status'"));
  assert.ok(html.includes("<button type='submit' id='ext-add-go'>Add external ID</button>"));
});

test("externalIdsHtml gives a viewer no Remove button and no form", () => {
  const ctx = loadFunctions(PURE);
  const html = ctx.externalIdsHtml({ external_ids: { crm: "1234" } }, false, ["crm"]);
  assert.ok(html.includes(">crm<") && html.includes(">1234<"));
  assert.ok(!html.includes("data-ext-rm"));
  assert.ok(!html.includes("<form"));
  assert.ok(!html.includes("<button"));
  assert.ok(!html.includes("<datalist"));
  assert.ok(!html.includes("<th></th>"));
});

test("externalIdsHtml gives the empty-state sentence for each role", () => {
  const ctx = loadFunctions(PURE);
  const editor = ctx.externalIdsHtml({ external_ids: {} }, true, []);
  assert.ok(editor.includes("No external IDs yet. Add the ID that an outside system uses for this project."));
  assert.ok(!editor.includes("<table"));
  assert.ok(editor.includes("<form id='ext-add' novalidate>"));
  const viewer = ctx.externalIdsHtml(undefined, false, []);
  assert.ok(viewer.includes("No external IDs yet. An editor can add the ID that an outside system uses for this project."));
  assert.ok(!viewer.includes("<table"));
  assert.ok(!viewer.includes("<form"));
});

test("renderProjectTab draws the External IDs section only on the settings tab", async () => {
  const calls = [];
  const box = { isConnected: true };
  const globals = {
    ROUTE: { _ptab: "settings" },
    $: id => (id === "ptab" ? box : null),
    projectSettingsTab: b => calls.push(["settings", b]),
    renderExternalIds: () => calls.push(["external-ids"]),
    projectItemsTab: async () => calls.push(["items"]),
  };
  const ctx = loadFunctions(["renderProjectTab"], globals);
  await ctx.renderProjectTab();
  assert.equal(calls.length, 2);
  assert.equal(calls[0][0], "settings");
  assert.equal(calls[0][1], box);
  assert.deepEqual(calls[1], ["external-ids"]);

  calls.length = 0;
  globals.ROUTE._ptab = "items";
  await ctx.renderProjectTab();
  assert.deepEqual(calls, [["items"]]);
});

test("projectSettingsTab writes only the placeholder and calls no new function", () => {
  assert.match(app, /maSection \+\r?\n {4}"<div id='ext-ids-section' style='margin-top:var\(--sp-3-5\);border-top:1px solid var\(--line\);padding-top:var\(--sp-3-5\)'><\/div>" \+/);
  const start = app.indexOf("async function projectSettingsTab(");
  const end = app.indexOf("// A project's external IDs", start);
  assert.ok(start >= 0 && end > start, "projectSettingsTab and the new helpers are in place");
  const body = app.slice(start, end);
  for (const name of ["renderExternalIds", "externalIdsHtml", "checkExternalSystem", "checkExternalId", "knownExternalSystems", "external-ids"]) {
    assert.ok(!body.includes(name), "projectSettingsTab must not use " + name);
  }
  assert.equal((body.match(/renderProjectTab\(\)/g) || []).length, 5, "the five self re-renders go through renderProjectTab");
  assert.equal((body.match(/projectSettingsTab\(box\)/g) || []).length, 1, "only the declaration names projectSettingsTab(box)");
});

// A small stand-in for the elements that renderExternalIds reads and writes.
function makeDom(){
  const els = new Map();
  const el = id => {
    if (!els.has(id)) els.set(id, {
      id, value: "", isConnected: true, disabled: false, textContent: "", innerHTML: "",
      attrs: {}, focused: false,
      setAttribute(k, v){ this.attrs[k] = String(v); },
      getAttribute(k){ return this.attrs[k] ?? null; },
      removeAttribute(k){ delete this.attrs[k]; },
      focus(){ this.focused = true; },
      querySelectorAll(){ return []; },
    });
    return els.get(id);
  };
  return { el, els };
}

function externalIdsHarness(overrides){
  const dom = makeDom();
  const calls = [], toasts = [];
  const globals = Object.assign({
    ROUTE: { pid: "p1", _ptab: "settings" },
    PMAP: { p1: { id: "p1", name: "Desk", external_ids: { crm: "1234" } } },
    PROJECTS: [{ id: "p1", name: "Desk", external_ids: { crm: "1234" } }, { id: "p2", name: "Lamp", external_ids: {} }],
    $: id => dom.el(id),
    isRole: () => true,
    api: async (method, url, body) => { calls.push({ method, url, body }); return { project: { id: "p1", name: "Desk", external_ids: { crm: "1234", erp: "J-55" } } }; },
    toast: (msg, kind, opts) => toasts.push({ msg, kind, opts }),
  }, overrides || {});
  const ctx = loadFunctions(["renderExternalIds", "externalIdsHtml", "externalIdRows", "knownExternalSystems",
    "checkExternalSystem", "checkExternalId", "esc", "capFirst"], globals);
  return { ctx, dom, calls, toasts, globals };
}

test("renderExternalIds does nothing off the settings tab", () => {
  const h = externalIdsHarness({ ROUTE: { pid: "p1", _ptab: "items" } });
  const box = h.dom.el("ext-ids-section");
  h.ctx.renderExternalIds();
  assert.equal(box.innerHTML, "");
});

test("renderExternalIds rejects a bad system and does not call the API", async () => {
  const h = externalIdsHarness();
  h.ctx.renderExternalIds();
  const sys = h.dom.el("ext-system"), val = h.dom.el("ext-value");
  sys.value = "Bad Name!";
  val.value = "1";
  await h.dom.el("ext-add").onsubmit({ preventDefault() {} });
  assert.deepEqual(h.calls, []);
  assert.equal(h.dom.el("ext-system-msg").textContent, "Use lowercase letters, digits, dots, hyphens or underscores. Start with a letter or a digit.");
  assert.equal(sys.attrs["aria-invalid"], "true");
  assert.equal(val.attrs["aria-invalid"], undefined);
  assert.equal(sys.focused, true);
});

test("renderExternalIds rejects an empty ID under its own field", async () => {
  const h = externalIdsHarness();
  h.ctx.renderExternalIds();
  h.dom.el("ext-system").value = "erp";
  h.dom.el("ext-value").value = "   ";
  await h.dom.el("ext-add").onsubmit({ preventDefault() {} });
  assert.deepEqual(h.calls, []);
  assert.equal(h.dom.el("ext-value-msg").textContent, "Enter the ID.");
  assert.equal(h.dom.el("ext-value").attrs["aria-invalid"], "true");
  assert.equal(h.dom.el("ext-value").focused, true);
});

test("renderExternalIds saves a new ID, stores the project and draws again", async () => {
  const h = externalIdsHarness();
  h.ctx.renderExternalIds();
  h.dom.el("ext-system").value = " ERP ";
  h.dom.el("ext-value").value = " J-55 ";
  await h.dom.el("ext-add").onsubmit({ preventDefault() {} });
  assert.deepEqual(plain(h.calls), [{ method: "PUT", url: "/projects/p1/external-ids/erp", body: { external_id: "J-55" } }]);
  assert.deepEqual(plain(h.globals.PMAP.p1.external_ids), { crm: "1234", erp: "J-55" });
  assert.deepEqual(plain(h.globals.PROJECTS[0].external_ids), { crm: "1234", erp: "J-55" });
  assert.equal(h.globals.PROJECTS[1].name, "Lamp");
  assert.equal(h.toasts.length, 0, "a successful add shows no toast");
  assert.ok(h.dom.el("ext-system").focused);
});

test("renderExternalIds shows a 409 under the External ID field", async () => {
  const h = externalIdsHarness({
    api: async () => { const e = new Error("the crm ID 1234 is already on the project Lamp"); e.status = 409; throw e; },
  });
  h.ctx.renderExternalIds();
  h.dom.el("ext-system").value = "crm";
  h.dom.el("ext-value").value = "1234";
  await h.dom.el("ext-add").onsubmit({ preventDefault() {} });
  assert.equal(h.dom.el("ext-value-msg").textContent,
    "The crm ID 1234 is already on the project Lamp. Remove it from that project first, or check the ID.");
  assert.equal(h.dom.el("ext-value").attrs["aria-invalid"], "true");
  assert.equal(h.dom.el("ext-add-go").disabled, false);
  assert.equal(h.toasts.length, 0);
});

test("renderExternalIds shows a 422 under the System field when it names the system", async () => {
  const h = externalIdsHarness({
    api: async () => { const e = new Error("a system name is at most 40 characters"); e.status = 422; throw e; },
  });
  h.ctx.renderExternalIds();
  h.dom.el("ext-system").value = "erp";
  h.dom.el("ext-value").value = "1";
  await h.dom.el("ext-add").onsubmit({ preventDefault() {} });
  assert.equal(h.dom.el("ext-system-msg").textContent, "A system name is at most 40 characters.");
  assert.equal(h.dom.el("ext-system").attrs["aria-invalid"], "true");
});

test("renderExternalIds reports other errors as a toast", async () => {
  const h = externalIdsHarness({
    api: async () => { const e = new Error("cannot reach the server, so check that it is running"); e.status = 0; throw e; },
  });
  h.ctx.renderExternalIds();
  h.dom.el("ext-system").value = "erp";
  h.dom.el("ext-value").value = "1";
  await h.dom.el("ext-add").onsubmit({ preventDefault() {} });
  assert.equal(h.toasts.length, 1);
  assert.equal(h.toasts[0].kind, "err");
  assert.equal(h.toasts[0].msg, "External ID not saved: cannot reach the server, so check that it is running");
});

test("renderExternalIds shows the replace note for a system the project already has", () => {
  const h = externalIdsHarness();
  h.ctx.renderExternalIds();
  const sys = h.dom.el("ext-system");
  sys.value = " CRM ";
  sys.oninput();
  assert.equal(h.dom.el("ext-replace-note").textContent, "This project has a crm ID (1234). Adding replaces it.");
  assert.equal(h.dom.el("ext-add-go").textContent, "Replace external ID");
  sys.value = "erp";
  sys.oninput();
  assert.equal(h.dom.el("ext-replace-note").textContent, "");
  assert.equal(h.dom.el("ext-add-go").textContent, "Add external ID");
});

test("renderExternalIds removes an ID and offers Undo that puts it back", async () => {
  const removeButton = { dataset: { extRm: "crm" }, disabled: false, textContent: "Remove", onclick: null };
  const h = externalIdsHarness({
    api: async (method, url, body) => {
      h.calls.push({ method, url, body });
      if (method === "DELETE") return { project: { id: "p1", name: "Desk", external_ids: {} } };
      return { project: { id: "p1", name: "Desk", external_ids: { crm: "1234" } } };
    },
  });
  h.ctx.renderExternalIds();
  h.dom.el("ext-ids-section").querySelectorAll = () => [removeButton];
  h.ctx.renderExternalIds();
  await removeButton.onclick();
  assert.deepEqual(h.calls[0], { method: "DELETE", url: "/projects/p1/external-ids/crm", body: undefined });
  assert.equal(h.calls.length, 1);
  assert.deepEqual(plain(h.globals.PMAP.p1.external_ids), {});
  assert.equal(h.toasts.length, 1);
  assert.equal(h.toasts[0].msg, "Removed the crm ID 1234");
  assert.equal(h.toasts[0].kind, "ok");
  assert.equal(h.toasts[0].opts.action.label, "Undo");
  await h.toasts[0].opts.action.run();
  assert.deepEqual(plain(h.calls[1]), { method: "PUT", url: "/projects/p1/external-ids/crm", body: { external_id: "1234" } });
  assert.deepEqual(plain(h.globals.PMAP.p1.external_ids), { crm: "1234" });
});

test("renderExternalIds reports a failed removal and enables the button again", async () => {
  const removeButton = { dataset: { extRm: "crm" }, disabled: false, textContent: "Remove", onclick: null };
  const h = externalIdsHarness({
    api: async () => { const e = new Error("this project has no crm ID"); e.status = 404; throw e; },
  });
  h.ctx.renderExternalIds();
  h.dom.el("ext-ids-section").querySelectorAll = () => [removeButton];
  h.ctx.renderExternalIds();
  await removeButton.onclick();
  assert.equal(removeButton.disabled, false);
  assert.equal(removeButton.textContent, "Remove");
  assert.equal(h.toasts[0].msg, "External ID not removed: this project has no crm ID");
  assert.equal(h.toasts[0].kind, "err");
});

test("renderExternalIds writes no form and no Remove button for a viewer", () => {
  const h = externalIdsHarness({ isRole: () => false });
  h.ctx.renderExternalIds();
  const html = h.dom.el("ext-ids-section").innerHTML;
  assert.ok(html.includes("crm"));
  assert.ok(!html.includes("<form"));
  assert.ok(!html.includes("data-ext-rm"));
  assert.equal(h.dom.els.has("ext-add"), false, "no form element is looked up for a viewer");
});

test("renderExternalIds moves focus to the System field after Undo", async () => {
  const removeButton = { dataset: { extRm: "crm" }, disabled: false, textContent: "Remove", onclick: null };
  const h = externalIdsHarness({
    api: async (method, url, body) => {
      h.calls.push({ method, url, body });
      if (method === "DELETE") return { project: { id: "p1", name: "Desk", external_ids: {} } };
      return { project: { id: "p1", name: "Desk", external_ids: { crm: "1234" } } };
    },
  });
  h.ctx.renderExternalIds();
  h.dom.el("ext-ids-section").querySelectorAll = () => [removeButton];
  h.ctx.renderExternalIds();
  await removeButton.onclick();
  h.dom.el("ext-system").focused = false;
  h.dom.el("ext-value").focused = false;
  await h.toasts[0].opts.action.run();
  assert.equal(h.dom.el("ext-system").focused, true);
  assert.equal(h.dom.el("ext-value").focused, false);
});

test("renderExternalIds checks the System field on blur and clears the error as the user types", () => {
  const h = externalIdsHarness();
  h.ctx.renderExternalIds();
  const sys = h.dom.el("ext-system");
  sys.value = "bad name!";
  sys.onblur();
  assert.equal(h.dom.el("ext-system-msg").textContent,
    "Use lowercase letters, digits, dots, hyphens or underscores. Start with a letter or a digit.");
  assert.equal(sys.attrs["aria-invalid"], "true");
  sys.value = "crm";
  sys.oninput();
  assert.equal(h.dom.el("ext-system-msg").textContent, "");
  assert.equal(sys.attrs["aria-invalid"], undefined);
});

test("renderExternalIds leaves an empty External ID quiet on blur and checks a long one", () => {
  const h = externalIdsHarness();
  h.ctx.renderExternalIds();
  const val = h.dom.el("ext-value");
  val.value = "   ";
  val.onblur();
  assert.equal(h.dom.el("ext-value-msg").textContent, "");
  assert.equal(val.attrs["aria-invalid"], undefined);
  val.value = "x".repeat(201);
  val.onblur();
  assert.equal(h.dom.el("ext-value-msg").textContent, "Use at most 200 characters.");
  assert.equal(val.attrs["aria-invalid"], "true");
  val.value = "x".repeat(200);
  val.oninput();
  assert.equal(h.dom.el("ext-value-msg").textContent, "");
  assert.equal(val.attrs["aria-invalid"], undefined);
});

// Audit detail: the project and the job rows.
function detailContext(){
  const ctx = loadFunctions(["formatDetail", "clipText", "humanize", "ownEntry"], {
    PMAP: { P: { name: "Desk" } }, UMAP: {},
  });
  loadConst("DETAIL_LABELS", ctx);
  loadConst("UUID_RE", ctx);
  return ctx;
}

test("formatDetail leaves out the project when the sentence already names it", () => {
  const ctx = detailContext();
  const P = "P";
  assert.deepEqual(plain(ctx.formatDetail({ object_type: "item", detail: { project_id: P, item_id: "x", part_number: "BE-1" } })), []);
  assert.deepEqual(plain(ctx.formatDetail({ object_type: "project", detail: { project_id: P } })), []);
  assert.deepEqual(plain(ctx.formatDetail({ object_type: "production_job", detail: { project_id: P, part_number: "BE-1", status: "queued" } })),
    [["Status", "Queued"]]);
  assert.deepEqual(plain(ctx.formatDetail({ object_type: "print_job", detail: { project_id: P, part_number: "BE-1", status: "in_progress" } })),
    [["Status", "In progress"]]);
  assert.deepEqual(plain(ctx.formatDetail({ object_type: "document", detail: { project_id: P, item_id: "x", part_number: "BE-1" } })), []);
});

test("formatDetail shows the project for other object types", () => {
  const ctx = detailContext();
  // An event that names no part, such as one from an older server, keeps its project.
  assert.deepEqual(plain(ctx.formatDetail({ object_type: "item", detail: { project_id: "P" } })),
    [["Project", "Desk"]]);
  assert.deepEqual(plain(ctx.formatDetail({ object_type: "laser_nest", detail: { project_id: "P" } })),
    [["Project", "Desk"]]);
});

test("formatDetail shows the system, the external ID and the replaced value", () => {
  const ctx = detailContext();
  const ev = { object_type: "project", detail: {
    system: "crm", external_id: "1234", previous: "1000", external_ids: { crm: "1234" }, project_id: "P",
  } };
  assert.deepEqual(plain(ctx.formatDetail(ev)), [["System", "crm"], ["External ID", "1234"], ["Replaced", "1000"]]);
  // The server sends the detail keys in alphabetical order. The system still comes first.
  const sorted = { object_type: "project", detail: { external_id: "1234", previous: null, project_id: "P", system: "crm" } };
  assert.deepEqual(plain(ctx.formatDetail(sorted)), [["System", "crm"], ["External ID", "1234"]]);
});

test("feedIcon and EVENT_LABELS cover the external ID and job actions", () => {
  // feedIcon's source runs on into the EVENT_LABELS table, so loading feedIcon loads the table too.
  const ctx = loadFunctions(["feedIcon", "ownEntry"]);
  const labels = vm.runInContext("EVENT_LABELS", ctx);
  assert.equal(ctx.feedIcon("project.external_id_set"), "ic-project");
  assert.equal(ctx.feedIcon("project.external_id_removed"), "ic-project");
  assert.equal(labels["project.external_id_set"], "set an external ID on project {t}");
  assert.equal(labels["project.external_id_removed"], "removed an external ID from project {t}");
  assert.equal(labels["production_job.created"], "added a production job for {t}");
  assert.equal(labels["production_job.status_changed"], "changed the status of a production job for {t}");
  assert.equal(labels["print_job.created"], "added a print job for {t}");
  assert.equal(labels["print_job.status_changed"], "changed the status of a print job for {t}");
});

test("the new user-facing strings have no dashes or semicolons", () => {
  const start = app.indexOf("// A project's external IDs");
  const end = app.indexOf("// A manual export stays a STEP source");
  const block = app.slice(start, end);
  // Markup and inline styles are not user-facing text, so they are left out.
  const strings = (block.match(/"[^"\n]*"/g) || []).filter(s => !/[<]|style/.test(s));
  assert.ok(strings.length > 10, "the block has user-facing strings to check");
  for (const s of strings) {
    assert.ok(!/[–—;]/.test(s), "dash or semicolon in " + s);
  }
});
