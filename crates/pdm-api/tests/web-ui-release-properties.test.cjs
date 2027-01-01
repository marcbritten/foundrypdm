// The required properties of a production release (Settings, Release checks) and the release dialog note.
// Run with: node --test crates/pdm-api/tests/web-ui-release-properties.test.cjs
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

const settle = () => new Promise(resolve => setTimeout(resolve, 0));
const escFn = loadFunctions(["esc"], {}).esc;

const off3 = { part: { mode:"off", keys:[] }, assembly: { mode:"off", keys:[] }, drawing: { mode:"off", keys:[] } };
// The part's own element. The Remove buttons exist only while the list shows them, as in a real page.
function harness(cfg, canEdit){
  const els = new Map(), focus = [], notes = [], calls = [];
  const fake = id => {
    if (!els.has(id)) els.set(id, { id, value:"", disabled:false, textContent:"", innerHTML:"", attrs:{},
      onclick:null, onsubmit:null, onchange:null,
      focus(){ focus.push(id); }, setAttribute(k, v){ this.attrs[k] = v; }, removeAttribute(k){ delete this.attrs[k]; } });
    return els.get(id);
  };
  const $ = id => {
    const rm = /^rp-(part|assembly|drawing)-rm-\d+$/.exec(id);
    if (rm){
      const list = els.get("rp-" + rm[1] + "-list");
      return list && list.innerHTML.includes("id='" + id + "'") ? fake(id) : null;
    }
    return fake(id);
  };
  const api = async (method, url, body) => {
    calls.push({ method, url, body });
    if (url !== "/settings/release-properties") return { require_approval_on_release:false };
    if (method === "PUT"){
      if (cfg.put) throw cfg.put;
      return { ...off3, ...(cfg.answer || {}), ...body, used_keys: cfg.used || [] };
    }
    if (cfg.get instanceof Error) throw cfg.get;
    return cfg.get;
  };
  const c = loadFunctions(["releaseApprovalCard"], {
    $, esc: escFn, api, toast: (m, k) => notes.push([m, k]) });
  const box = { innerHTML:"" };
  const removeEvent = (kind, index) => {
    const btn = { dataset: { rpKind: kind, rpIndex: String(index) } };
    fake("rp-" + kind + "-list").onclick({ target: { closest: () => btn } });
  };
  return { c, $, calls, notes, focus, box, removeEvent,
    run: async () => { await c.releaseApprovalCard(box, canEdit); await settle(); } };
}

const off = { mode:"off", keys:[] };
const empty = { part: off, assembly: off, drawing: off, used_keys: [] };

test("the Settings page has its own slot after the unreleased parts control", async () => {
  assert.match(app, /<div id='release-bom-check'><\/div>" \+\n    "<div id='release-properties'><\/div>" \+/);
  assert.match(app, /releasePropertiesPart\(\$\("release-properties"\), canEdit\);/);
});

test("the card shows the heading, the help text and a fieldset for each kind, all off by default", async () => {
  const h = harness({ get: empty }, true);
  await h.run();
  const part = h.$("release-properties").innerHTML;
  assert.match(part, /<h2 class='sec'>Required properties<\/h2>/);
  assert.match(part, /A production release checks that each property in the list has a value\. A check-in never asks for one\. Default: off\./);
  assert.match(part, /An assembly is a design that uses other designs\. A part is a design that uses none\. A drawing is a drawing file\./);
  for (const [k, title] of [["part","Parts"], ["assembly","Assemblies"], ["drawing","Drawings"]]){
    assert.match(part, new RegExp("<fieldset id='rp-" + k + "-set'><legend>" + title + "</legend>"));
    assert.match(part, new RegExp("<label for='rp-" + k + "-mode'>When a value is missing</label>"));
    assert.match(part, new RegExp("<select id='rp-" + k + "-mode' aria-describedby='rp-hint'><option value='off' selected>Do not check</option>" +
      "<option value='warn'>Warn and release</option><option value='strict'>Refuse a production release</option></select>"));
    assert.match(part, new RegExp("<input id='rp-" + k + "-input' list='rp-" + k + "-opts'"));
    assert.match(part, new RegExp("<button type='submit' id='rp-" + k + "-add'>Add property</button>"));
  }
  assert.match(part, /<button id='rp-save'>Save required properties<\/button>/);
  assert.match(part, /<span class='dim' id='rp-state' role='status'><\/span>/);
});

test("the card shows the saved keys, each with a Remove button that names its key", async () => {
  const h = harness({ get: { ...empty, part: { mode:"strict", keys:["material", "finish"] } } }, true);
  await h.run();
  const list = h.$("rp-part-list").innerHTML;
  assert.match(list, /<span class='mono'>material<\/span> <button type='button' class='small' id='rp-part-rm-0' data-rp-kind='part' data-rp-index='0' aria-label='Remove material'>Remove<\/button>/);
  assert.match(list, /aria-label='Remove finish'/);
  assert.match(h.$("release-properties").innerHTML, /<option value='strict' selected>Refuse a production release<\/option>/);
});

test("the datalist offers description first, then the used keys, without duplicates", async () => {
  const h = harness({ get: { ...empty, used_keys: ["material", "description", "finish", "material"] } }, true);
  await h.run();
  const m = /<datalist id='rp-part-opts'>(.*?)<\/datalist>/.exec(h.$("release-properties").innerHTML);
  assert.ok(m, "datalist present");
  assert.deepEqual([...m[1].matchAll(/value='([^']*)'/g)].map(x => x[1]), ["description", "material", "finish"]);
});

test("adding a key trims the text, keeps the focus in the input, and changes nothing on the server", async () => {
  const h = harness({ get: empty }, true);
  await h.run();
  h.$("rp-part-input").value = "  material  ";
  const ev = { preventDefault(){ this.prevented = true; } };
  h.$("rp-part-form").onsubmit(ev);
  assert.equal(ev.prevented, true, "Enter does not submit the page");
  assert.match(h.$("rp-part-list").innerHTML, /<span class='mono'>material<\/span>/);
  assert.equal(h.$("rp-part-input").value, "");
  assert.equal(h.$("rp-part-msg").textContent, "Added material.");
  assert.equal(h.$("rp-state").textContent, "Unsaved changes");
  assert.equal(h.focus.at(-1), "rp-part-input");
  assert.equal(h.calls.filter(x => x.method === "PUT").length, 0, "adding does not save");
});

test("an empty or blank text adds nothing", async () => {
  const h = harness({ get: empty }, true);
  await h.run();
  h.$("rp-part-input").value = "   ";
  h.$("rp-part-form").onsubmit({ preventDefault(){} });
  assert.match(h.$("rp-part-list").innerHTML, /No properties yet\./);
  assert.equal(h.$("rp-part-msg").textContent, "Type a property name first.");
  assert.equal(h.$("rp-state").textContent, "");
});

test("a key that is in the list already is not added twice, and the input says so", async () => {
  const h = harness({ get: { ...empty, part: { mode:"off", keys:["material"] } } }, true);
  await h.run();
  h.$("rp-part-input").value = " material ";
  h.$("rp-part-form").onsubmit({ preventDefault(){} });
  assert.equal((h.$("rp-part-list").innerHTML.match(/<li>/g) || []).length, 1);
  assert.equal(h.$("rp-part-msg").textContent, "material is already in the list.");
  assert.equal(h.$("rp-part-input").attrs["aria-invalid"], "true");
  assert.equal(h.focus.at(-1), "rp-part-input");
});

test("removing a key moves the focus to the next Remove button, or to the input when none is left", async () => {
  const h = harness({ get: { ...empty, part: { mode:"warn", keys:["material", "finish"] } } }, true);
  await h.run();
  h.removeEvent("part", 0);
  assert.doesNotMatch(h.$("rp-part-list").innerHTML, /Remove material/);
  assert.equal(h.$("rp-part-msg").textContent, "Removed material.");
  assert.equal(h.focus.at(-1), "rp-part-rm-0", "the next key took the place of the removed one");
  h.removeEvent("part", 0);
  assert.match(h.$("rp-part-list").innerHTML, /No properties yet\./);
  assert.equal(h.focus.at(-1), "rp-part-input");
  assert.equal(h.$("rp-state").textContent, "Unsaved changes");
});

test("a key with quotes, angle brackets and a comma is shown escaped, removed and saved as typed", async () => {
  const key = "a<b>\"c',d";
  const h = harness({ get: empty }, true);
  await h.run();
  h.$("rp-part-input").value = key;
  h.$("rp-part-form").onsubmit({ preventDefault(){} });
  const list = h.$("rp-part-list").innerHTML;
  assert.doesNotMatch(list, /<b>/, "no raw tag");
  assert.match(list, /<span class='mono'>a&lt;b&gt;&quot;c&#39;,d<\/span>/);
  assert.match(list, /aria-label='Remove a&lt;b&gt;&quot;c&#39;,d'/);
  await h.$("rp-save").onclick();
  const put = h.calls.find(x => x.method === "PUT");
  assert.deepEqual(JSON.parse(JSON.stringify(put.body.part.keys)), [key], "the key is saved as typed");
  h.removeEvent("part", 0);
  assert.match(h.$("rp-part-list").innerHTML, /No properties yet\./, "the key is removed");
});

test("saving sends only the kinds that changed, in one PUT, and shows the server answer in place", async () => {
  // The server answer holds a rule that another admin saved after this page loaded.
  const strict = { mode:"strict", keys:["mass"] };
  const h = harness({ get: empty, answer: { assembly: strict } }, true);
  await h.run();
  h.$("rp-part-input").value = "material";
  h.$("rp-part-form").onsubmit({ preventDefault(){} });
  h.$("rp-drawing-mode").value = "strict";
  h.$("rp-drawing-mode").onchange();
  await h.$("rp-save").onclick();
  const puts = h.calls.filter(x => x.method === "PUT");
  assert.equal(puts.length, 1, "one PUT");
  assert.equal(puts[0].url, "/settings/release-properties");
  // The body is built in the vm context, so compare a JSON copy.
  assert.deepEqual(JSON.parse(JSON.stringify(puts[0].body)), {
    part: { mode:"off", keys:["material"] },
    drawing: { mode:"strict", keys:[] } }, "the assembly rule of the old page is not sent");
  assert.equal(h.$("rp-assembly-mode").value, "strict", "the card shows the rule of the other admin");
  assert.match(h.$("rp-assembly-list").innerHTML, /Remove mass/);
  assert.equal(h.$("rp-state").textContent, "Saved");
  assert.equal(h.$("rp-save").disabled, false);
  assert.equal(h.$("rp-save").textContent, "Save required properties");
  await h.$("rp-save").onclick();
  assert.equal(h.calls.filter(x => x.method === "PUT").length, 1, "nothing changed, so nothing is sent");
  assert.equal(h.$("rp-state").textContent, "No changes to save");
});

test("a name that is typed but not added is saved too, and a duplicate stops the save", async () => {
  const h = harness({ get: empty }, true);
  await h.run();
  h.$("rp-part-input").value = " material ";
  await h.$("rp-save").onclick();
  const puts = () => h.calls.filter(x => x.method === "PUT");
  assert.deepEqual(JSON.parse(JSON.stringify(puts()[0].body.part.keys)), ["material"]);
  assert.equal(h.$("rp-state").textContent, "Saved");
  h.$("rp-part-input").value = "material";
  await h.$("rp-save").onclick();
  assert.equal(puts().length, 1, "the duplicate is not sent");
  assert.equal(h.$("rp-part-msg").textContent, "material is already in the list.");
});

test("the three kinds cannot change while a save runs", async () => {
  const h = harness({ get: empty }, true);
  await h.run();
  h.$("rp-part-input").value = "material";
  const run = h.$("rp-save").onclick();
  assert.equal(h.$("rp-part-set").disabled, true);
  await run;
  assert.equal(h.$("rp-part-set").disabled, false);
  assert.equal(h.$("rp-save").disabled, false);
});

test("a failed save says so, keeps the choices, and enables the button again", async () => {
  const h = harness({ get: empty, put: new Error("admin only") }, true);
  await h.run();
  h.$("rp-assembly-input").value = "finish";
  h.$("rp-assembly-form").onsubmit({ preventDefault(){} });
  await h.$("rp-save").onclick();
  assert.deepEqual(h.notes[0], ["Required properties not saved: admin only", "err"]);
  assert.match(h.$("rp-assembly-list").innerHTML, /aria-label='Remove finish'/, "the key stays in the list");
  assert.equal(h.$("rp-save").disabled, false);
});

test("members see the values and no controls to change them", async () => {
  const h = harness({ get: { ...empty, part: { mode:"strict", keys:["material"] } } }, false);
  await h.run();
  const part = h.$("release-properties").innerHTML;
  assert.match(part, /<select id='rp-part-mode' aria-describedby='rp-hint' disabled>/);
  assert.match(h.$("rp-part-list").innerHTML, /<span class='mono'>material<\/span>/);
  assert.doesNotMatch(h.$("rp-part-list").innerHTML, /Remove/);
  assert.doesNotMatch(part, /rp-part-form|rp-save|Add property/);
});

test("a server without the capability answers 404, and the part shows nothing", async () => {
  const h = harness({ get: Object.assign(new Error("not found"), { status: 404 }) }, true);
  await h.run();
  assert.equal(h.$("release-properties").innerHTML, "");
  assert.match(h.box.innerHTML, /id='ra-on'/, "the approval card still shows");
});

test("a failed load says so and offers to try again", async () => {
  const cfg = { get: new Error("network error") };
  const h = harness(cfg, true);
  await h.run();
  assert.match(h.$("release-properties").innerHTML, /Required properties not loaded: network error/);
  cfg.get = { ...empty, part: { mode:"warn", keys:["finish"] } };
  await h.$("rp-retry").onclick();
  assert.match(h.$("rp-part-list").innerHTML, /aria-label='Remove finish'/);
});

// The release dialog: the required properties of the version. The strict line is for production only.
const dialogEsc = escFn;
function dialogHarness(props, opts = {}){
  const modals = [];
  const noteEl = { style: {} };
  const ctx = loadFunctions(["esc", "releaseKindOf", "releaseItem", "releaseItemNow", "releaseRebuiltHTML", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
    DETAIL: { id: "item", revs: [], data: { head_version: { id: "v27", seq: 27, author_name: "Ana", committed_at: "2026-11-20T14:05:00Z" }, lock: null } },
    openModal: async (title, fields, opt, extra) => { modals.push({ title, fields, extra }); return null; },
    api: async (method, url) => {
      if (url.includes("/bom?limit=500")) return { warnings: [] };
      if (url === "/settings/release-bom") return { release_bom_check: "warn" };
      if (url.endsWith("/release-properties")) {
        if (props instanceof Error) throw props;
        return props;
      }
      if (url.endsWith("?kind=preliminary")) return { label: "P1" };
      if (url.endsWith("/revisions/next")) return { label: "B" };
      return { head_version: { id: "v27", seq: 27 } };
    },
    document: { getElementById: id => id === "rp-strict-note" ? noteEl : null },
    toast: () => {}, refreshApprovalsBadge() {}, CUR_RELOAD: null,
  });
  return { ctx, modals, noteEl };
}

test("a warn organization lists the missing keys in the release dialog, with no strict line", async () => {
  const h = dialogHarness({ kind: "part", kind_assumed: false, mode: "warn", required: ["material", "finish"], missing: ["material", "finish"] });
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /No value for these required properties: material, finish\./);
  assert.doesNotMatch(h.modals[0].extra, /id='rp-strict-note'/);
  assert.doesNotMatch(h.modals[0].extra, /refuses a production release until/);
});

test("a strict organization adds the line for a production release, and hides it for a preliminary one", async () => {
  const h = dialogHarness({ kind: "part", kind_assumed: false, mode: "strict", required: ["material"], missing: ["material"], from_design: ["material"] });
  await h.ctx.releaseItem();
  const line = "This organization refuses a production release until each one has a value. Set the values on the item page, or set material in the design properties and check in the design with the agent.";
  assert.match(h.modals[0].extra, new RegExp("<div id='rp-strict-note'>" + line + "</div>"));
  const field = h.modals[0].fields.find(f => f.id === "kind");
  field.onChange("preliminary", { label: { value: "" } });
  assert.equal(h.noteEl.style.display, "none");
  field.onChange("production", { label: { value: "" } });
  assert.equal(h.noteEl.style.display, "");
});

test("a strict line with an empty from_design names only the item page", async () => {
  const h = dialogHarness({ kind: "drawing", kind_assumed: false, mode: "strict", required: ["material"], missing: ["material"], from_design: [] });
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /<div id='rp-strict-note'>This organization refuses a production release until each one has a value\. Set the values on the item page\.<\/div>/);
  assert.doesNotMatch(h.modals[0].extra, /design properties/);
});

test("a strict line for an answer without from_design names only the item page", async () => {
  const h = dialogHarness({ kind: "part", kind_assumed: false, mode: "strict", required: ["erp.cost_center"], missing: ["erp.cost_center"] });
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /<div id='rp-strict-note'>This organization refuses a production release until each one has a value\. Set the values on the item page\.<\/div>/);
  assert.doesNotMatch(h.modals[0].extra, /design properties/);
});

test("a key with HTML characters in from_design is escaped in the strict line", async () => {
  const h = dialogHarness({ kind: "part", kind_assumed: false, mode: "strict", required: ["<i>x</i>", "a\"b"], missing: ["<i>x</i>", "a\"b"], from_design: ["<i>x</i>", "a\"b"] });
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /or set &lt;i&gt;x&lt;\/i&gt;, a&quot;b in the design properties/);
  assert.doesNotMatch(h.modals[0].extra, /<i>x<\/i>/);
});

test("a strict organization with nothing missing shows no required property note", async () => {
  const h = dialogHarness({ kind: "part", kind_assumed: false, mode: "strict", required: ["material"], missing: [] });
  await h.ctx.releaseItem();
  assert.doesNotMatch(h.modals[0].extra, /No value for these required properties/);
  assert.doesNotMatch(h.modals[0].extra, /rp-strict-note/);
});

test("an assumed part gets the sentence about the rule for parts, even with nothing missing", async () => {
  const h = dialogHarness({ kind: "part", kind_assumed: true, mode: "off", required: [], missing: [] });
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /The PDM cannot tell if this design is a part or an assembly, because its client did not report the designs that it uses\. The rule for parts applies\./);
});

test("a key with HTML characters is escaped in the release dialog", async () => {
  const h = dialogHarness({ kind: "drawing", kind_assumed: false, mode: "warn", required: ["<i>x</i>"], missing: ["<i>x</i>", "a\"b"] });
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /No value for these required properties: &lt;i&gt;x&lt;\/i&gt;, a&quot;b\./);
  assert.doesNotMatch(h.modals[0].extra, /<i>x<\/i>/);
});

test("a failed read of the required properties shows nothing and the release dialog still opens", async () => {
  const h = dialogHarness(new Error("network error"));
  await h.ctx.releaseItem();
  assert.equal(h.modals.length, 1, "the dialog opens");
  assert.doesNotMatch(h.modals[0].extra, /required properties|PDM cannot tell/);
});
