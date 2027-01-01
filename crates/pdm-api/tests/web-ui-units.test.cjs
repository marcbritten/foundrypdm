// Settings › Units: the shared length formatting (fmtLen/fmtVol/fmtMass), the
// units state loaded from /settings/units, the sheet-metal and tooltip readers
// that follow the display unit, and the Settings card that saves the org
// defaults and the member's own overrides.
// Run with: node --test crates/pdm-api/tests/web-ui-units.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

function loadFunctions(names, context){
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
// A top-level `const NAME = …;` from app.js, evaluated on its own.
function constBlock(name){
  const start = app.indexOf("const " + name + " = ");
  assert(start >= 0, "missing const " + name);
  return app.slice(start, app.indexOf(";\n", start) + 2);
}

// A sandbox with the units helpers, a localStorage stub and (optionally) a
// server answer to apply. Without UNITS the helpers keep their built-in
// defaults, like a page whose settings have not loaded yet.
function unitsCtx(options = {}){
  const store = new Map();
  const localStorage = {
    getItem: k => (store.has(k) ? store.get(k) : null),
    setItem: (k, v) => store.set(k, String(v)),
    removeItem: k => store.delete(k),
  };
  const ctx = vm.createContext({
    localStorage,
    toast(){},
    api: options.api || (async () => { throw new Error("no server"); }),
  });
  vm.runInContext(constBlock("UNITS_DEFAULT_ORG").replace(/^const /, "var "), ctx);
  loadFunctions(["esc", "fmtNum", "unitsState", "displayUnit", "unitsPrecision", "unitsApply",
    "unitsCacheRead", "unitsRemember", "lenNum", "fmtVol", "fmtMass", "fmtLen"], ctx);
  if (options.units) vm.runInContext("unitsApply(__units)", Object.assign(ctx, { __units: options.units }));
  ctx.store = store;
  return ctx;
}

// ── the shared formatting helpers ──────────────────────────────────────────

test("lengths format in millimetres by default, with the precision setting", () => {
  const ctx = unitsCtx();
  assert.equal(ctx.fmtLen(762), "762 mm", "whole millimetres stay whole");
  assert.equal(ctx.fmtLen(12.345), "12.35 mm", "two decimals by default");
  assert.equal(ctx.fmtLen(10, "in"), "0.394 in", "an explicit unit converts");
  assert.equal(ctx.fmtLen(NaN), "—");
  assert.equal(ctx.lenNum(25.4), "25.4", "lenNum carries no unit");
  // The precision setting changes the decimals, per unit.
  const fine = unitsCtx({ units: { org: { display: "mm", export: "mm", nest: "in",
    precision: { mm: 1, in: 4 } }, user: { display: null, export: null } } });
  assert.equal(fine.fmtLen(12.345), "12.3 mm", "0.1 mm precision");
  assert.equal(fine.fmtLen(10, "in"), "0.3937 in", "0.001 in precision");
  assert.equal(fine.displayUnit(), "mm");
});

test("volume and mass follow the display unit", () => {
  const ctx = unitsCtx();
  assert.equal(ctx.fmtVol(98765), "98,765 mm³");
  assert.equal(ctx.fmtMass(432, "g"), "432 g");
  assert.equal(ctx.fmtMass(0.2, "kg"), "0.2 kg");
  assert.equal(ctx.fmtMass(5, ""), "5", "an unknown unit is shown as it came");
  const inch = unitsCtx({ units: { org: { display: "in", export: "mm", nest: "in",
    precision: { mm: 2, in: 3 } }, user: { display: null, export: null } } });
  assert.equal(inch.fmtLen(762), "30 in", "762 mm is 30 in");
  assert.equal(inch.fmtVol(16387.064), "1 in³");
  assert.equal(inch.fmtMass(453.59237, "g"), "1 lb");
  assert.equal(inch.fmtMass(0.45359237, "kg"), "1 lb");
});

// ── the units state: server answer, overrides, cache ───────────────────────

test("the member's overrides win where set, the org default otherwise", () => {
  const ctx = unitsCtx({ units: {
    org: { display: "mm", export: "mm", nest: "in", precision: { mm: 2, in: 3 } },
    user: { display: "in", export: null },
  } });
  assert.equal(ctx.displayUnit(), "in", "the member's display override wins");
  assert.equal(vm.runInContext("UNITS.export", ctx), "mm", "the clear export follows the org");
  assert.equal(vm.runInContext("UNITS.nest", ctx), "in");
});

test("the units are cached for the next page load and survive a failed fetch", async () => {
  const answer = {
    org: { display: "in", export: "in", nest: "mm", precision: { mm: 1, in: 4 } },
    user: { display: null, export: null },
    effective: { display: "in", export: "in", nest: "mm", precision: { mm: 1, in: 4 } },
  };
  let fail = false;
  const ctx = unitsCtx({ api: async (method, url) => {
    if (fail) throw new Error("offline");
    assert.equal(method + " " + url, "GET /settings/units");
    return answer;
  } });
  loadFunctions(["refreshUnits"], ctx);
  await vm.runInContext("refreshUnits()", ctx);
  assert.equal(ctx.displayUnit(), "in");
  assert.equal(ctx.fmtLen(25.4), "1 in");
  // The answer is kept for the next load.
  const cached = JSON.parse(ctx.store.get("pdm_units"));
  assert.deepEqual(cached.org, answer.org);
  // A failed fetch leaves the cached value in place.
  fail = true;
  const ctx2 = unitsCtx({ api: async () => { throw new Error("offline"); } });
  ctx2.store.set("pdm_units", JSON.stringify({ org: answer.org, user: answer.user }));
  loadFunctions(["refreshUnits"], ctx2);
  await vm.runInContext("refreshUnits()", ctx2);
  assert.equal(vm.runInContext("UNITS.nest", ctx2), "mm", "the cached units are applied");
});

// ── the views that read the units ──────────────────────────────────────────

test("a fresh nest panel starts in the organization's nesting unit", () => {
  const ctx = unitsCtx({ units: { org: { display: "mm", export: "mm", nest: "mm",
    precision: { mm: 2, in: 3 } }, user: { display: null, export: null } } });
  loadFunctions(["ncDefaultState"], ctx);
  assert.equal(vm.runInContext("ncDefaultState().units", ctx), "mm");
  // Without the setting, the panel's built-in default is inches.
  const bare = unitsCtx();
  loadFunctions(["ncDefaultState"], bare);
  assert.equal(vm.runInContext("ncDefaultState().units", bare), "in");
});

test("the sheet-metal views read the display unit until their own control is used", () => {
  const ctx = unitsCtx({ units: { org: { display: "in", export: "mm", nest: "in",
    precision: { mm: 2, in: 3 } }, user: { display: null, export: null } } });
  loadFunctions(["smDisp", "smBadge", "esc"], ctx);
  assert.equal(vm.runInContext("smDisp()", ctx), "in", "the org's display unit reads through");
  // The view's own Display control wins when it has been used.
  ctx.store.set("pdm_display_unit", "mm");
  assert.equal(vm.runInContext("smDisp()", ctx), "mm");
  ctx.store.delete("pdm_display_unit");
  // The item tooltip carries the thickness in the display unit.
  const it = { sheet_metal: true, sheet_metal_thickness_mm: 25.4 };
  assert.match(vm.runInContext("smBadge(__it)", Object.assign(ctx, { __it: it })), /1 in/);
  const mmCtx = unitsCtx();
  loadFunctions(["smDisp", "smBadge", "esc", "fmtLen", "unitsState", "displayUnit", "unitsPrecision"], mmCtx);
  assert.match(vm.runInContext("smBadge(__it)", Object.assign(mmCtx, { __it: it })), /25\.4 mm/);
});

// ── the Settings card ──────────────────────────────────────────────────────

function stubEl(id){
  return { id, value: "", checked: false, disabled: false, hidden: false, type: "text", textContent: "",
    innerHTML: "", dataset: {}, style: {}, classList: (() => { const s = new Set();
      return { add: c => s.add(c), remove: c => s.delete(c), contains: c => s.has(c),
        toggle: (c, on) => { const use = on === undefined ? !s.has(c) : !!on;
          if (use) s.add(c); else s.delete(c); return use; } }; })(),
    attrs: {}, addEventListener(){}, focus(){}, select(){}, remove(){}, closest(){ return null; },
    querySelector(){ return null; }, querySelectorAll(){ return []; },
    setAttribute(k, v){ this.attrs[k] = v; }, getAttribute(k){ return k in this.attrs ? this.attrs[k] : null; } };
}
const flush = () => new Promise(r => setImmediate(r));
// A body built inside the vm sandbox has the sandbox's prototypes: compare as JSON.
const plain = v => JSON.parse(JSON.stringify(v));

const CARD_FNS = ["viewSettings", "setSectionState", "wireDirty", "unsavedEdits", "guardUnsavedEdits",
  "saveSection", "unsavedHTML", "setHint", "setInput", "setSelect", "secretHint", "nestDefaultsBody",
  "lengthToMm", "mmToText", "nestBlankHint", "fieldProblem", "prefixTable", "wirePrefixTable", "themePickerHTML",
  "markPicked", "wireThemePicker", "gpuPickerHTML", "wireGpuPicker", "mailWarning", "mailWarnHTML", "myPasswordAllowed",
  "mailSettingsRead", "mailCardHTML", "wireMail", "mailNeedsConnection", "mailOAuthStatus", "mailOAuthStatusHTML",
  "mailOAuthHTML", "syncMailMode", "mailFormBody", "mailOrigin", "mailRefusedText", "takeMailFragment",
  "mailConnectErrorText", "mailTakeSecret", "mountHoleDisplay",
  // The units helpers the card's save handlers call.
  "unitsState", "displayUnit", "unitsPrecision", "unitsApply", "unitsRemember"];

function constValue(name){
  const m = app.match(new RegExp("\\nconst " + name + " = ([\\s\\S]*?\\]);\\r?\\n"));
  assert(m, "missing const " + name);
  return vm.runInNewContext("(" + m[1] + ")");
}

// Renders the Settings page with a saved units answer, then returns the stubs.
async function settingsWith(unitsAnswer){
  const els = new Map();
  const $ = id => { if (!els.has(id)) els.set(id, stubEl(id)); return els.get(id); };
  const calls = [];
  const v = stubEl("view");
  const ctx = loadFunctions(CARD_FNS, vm.createContext({
    $, ROUTE:{ name:"settings" }, TOOL:{}, ME: null, window:{ addEventListener(){} }, document:{ querySelector: () => null },
    location:{ origin:"http://pdm.test" }, localStorage:{ getItem: () => null, setItem(){} },
    esc: s => String(s ?? ""), isRole: () => true, myName: () => "Admin", currentTheme: () => "dark",
    THEMES: constValue("THEMES"), GPU_POLICIES: constValue("GPU_POLICIES"),
    NEST_LEN_FIELDS: constValue("NEST_LEN_FIELDS"), MOUNT_HOLE_FIELDS: constValue("MOUNT_HOLE_FIELDS"),
    toast(){}, render(){},
    addPrefix(){}, changePassword(){}, editPrefix(){}, deletePrefix(){}, applyTheme(){},
    releaseApprovalCard(){}, releaseDrawingPdfCard(){}, revisionSchemeCard(){}, retentionCard(){}, mountBrandingCard(){},
    keyRefusal: (refusals => e => !!e && refusals.includes(e.reason))(constValue("KEY_REFUSALS")),
    MAIL_MODES: constValue("MAIL_MODES"), MAIL_NOTE: "", MAIL_ANSWER: null,
    fontPickerHTML: () => "", wireFontPicker(){},
    THEME_SWATCHES: constValue("THEME_SWATCHES"),
    isHostAdmin: () => false, hostOnlyNote: () => "",
    UNITS_DEFAULT_ORG: { display: "mm", export: "mm", nest: "in", precision: { mm: 2, in: 3 } },
    api: async (method, url, body) => {
      calls.push({ method, url, body });
      if (method === "GET"){
        if (url.endsWith("part-number-prefixes")) return { prefixes: [] };
        if (url.endsWith("gpu-policy")) return { gpu_policy:"auto" };
        if (url.endsWith("/mail")) return { host:"", port:587, configured:false };
        if (url.endsWith("/onshape")) return { configured:false };
        if (url === "/projects") return { projects: [] };
        if (url.endsWith("preview-style")) return { preview_style:"transparent" };
        if (url.endsWith("nest-defaults")) return { defaults: null };
        if (url.endsWith("/settings/units")) return unitsAnswer;
      }
      return {};
    },
  }));
  await ctx.viewSettings(v);
  return { $, v, calls };
}

const SAVED_UNITS = {
  org: { display: "in", export: "mm", nest: "in", precision: { mm: 2, in: 3 } },
  user: { display: null, export: null },
  effective: { display: "in", export: "mm", nest: "in", precision: { mm: 2, in: 3 } },
};

test("the Units card shows the org defaults and saves them", async () => {
  const { $, v, calls } = await settingsWith(SAVED_UNITS);
  assert.match(v.innerHTML, /<h2 class='sec'>Units<\/h2>/, "the card is there");
  assert.match(v.innerHTML, /id='u-display'[\s\S]*?<option value='in' selected>/, "the saved display unit shows");
  assert.match(v.innerHTML, /id='u-export'[\s\S]*?<option value='mm' selected>/);
  assert.match(v.innerHTML, /id='u-nest'[\s\S]*?<option value='in' selected>/);
  assert.match(v.innerHTML, /id='u-prec-mm'[^>]*value='2'/);
  assert.match(v.innerHTML, /id='u-prec-in'[^>]*value='3'/);
  // The member's own selects offer the org default to follow.
  assert.match(v.innerHTML, /id='u-my-display'[\s\S]*?<option value='' selected>/, "no override shows the org default option");
  assert.match(v.innerHTML, /Use organization default \(in\)/);

  $("u-display").value = "mm";
  $("u-export").value = "mm";
  $("u-nest").value = "in";
  $("u-prec-mm").value = "1";
  $("u-prec-in").value = "3";
  await $("u-save").onclick();
  await flush();
  const put = calls.find(x => x.method === "PUT" && x.url === "/settings/units");
  assert(put, "the org units are saved");
  assert.deepEqual(plain(put.body), { display: "mm", export: "mm", nest: "in", precision: { mm: 1, in: 3 } });
});

test("a bad decimal-place count is flagged, not saved", async () => {
  const { $, v, calls } = await settingsWith(SAVED_UNITS);
  $("u-prec-mm").value = "9";
  await $("u-save").onclick();
  await flush();
  assert(!calls.some(x => x.method === "PUT" && x.url === "/settings/units"), "nothing is sent");
  assert.match($("u-prec-mm-hint").textContent, /whole number from 0 to 6/, "the hint says what is wrong");
  assert.match(v.innerHTML, /Save units/);
});

test("the member saves their own overrides, and nulls follow the organization", async () => {
  const { $, calls } = await settingsWith(SAVED_UNITS);
  $("u-my-display").value = "mm";
  await $("u-my-save").onclick();
  await flush();
  const put = calls.find(x => x.method === "PUT" && x.url === "/me/units");
  assert(put, "the personal preferences are saved");
  assert.deepEqual(plain(put.body), { display: "mm", export: null });
  // Clearing the override sends null, so the organization default reads through.
  $("u-my-display").value = "";
  await $("u-my-save").onclick();
  await flush();
  const puts = calls.filter(x => x.method === "PUT" && x.url === "/me/units");
  assert.deepEqual(plain(puts[1].body), { display: null, export: null });
});