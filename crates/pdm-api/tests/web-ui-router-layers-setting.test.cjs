// The organisation's router-layers switch in the Settings nesting defaults card.
// Run with: node --test crates/pdm-api/tests/web-ui-router-layers-setting.test.cjs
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
function constValue(name){
  const m = app.match(new RegExp("\\nconst " + name + " = ([\\s\\S]*?\\]);\\r?\\n"));
  assert(m, "missing const " + name);
  return vm.runInNewContext("(" + m[1] + ")");
}
function classList(){
  const s = new Set();
  return { add: c => s.add(c), remove: c => s.delete(c), contains: c => s.has(c),
    toggle: (c, on) => { if (on === undefined ? !s.has(c) : on) s.add(c); else s.delete(c); return s.has(c); } };
}
function stubEl(id){
  return { id, value: "", checked: false, disabled: false, hidden: false, type: "text", textContent: "",
    innerHTML: "", dataset: {}, style: {}, classList: classList(), attrs: {},
    addEventListener(){}, focus(){}, select(){}, remove(){}, closest(){ return null; },
    querySelector(){ return null; }, querySelectorAll(){ return []; },
    setAttribute(k, v){ this.attrs[k] = v; }, getAttribute(k){ return this.attrs[k]; } };
}
const flush = () => new Promise(r => setImmediate(r));

const CARD_FNS = ["viewSettings", "setSectionState", "wireDirty", "unsavedEdits", "guardUnsavedEdits",
  "saveSection", "unsavedHTML", "setHint", "setInput", "setSelect", "secretHint", "nestDefaultsBody",
  "lengthToMm", "mmToText", "nestBlankHint", "fieldProblem", "prefixTable", "wirePrefixTable", "themePickerHTML",
  "markPicked", "wireThemePicker", "gpuPickerHTML", "wireGpuPicker", "mailWarning", "mailWarnHTML", "myPasswordAllowed",
  "mailSettingsRead", "mailCardHTML", "wireMail", "mailNeedsConnection", "mailOAuthStatus", "mailOAuthStatusHTML",
  "mailOAuthHTML", "syncMailMode", "mailFormBody", "mailOrigin", "mailRefusedText", "takeMailFragment",
  "mailConnectErrorText", "mailTakeSecret", "mountHoleDisplay"];

// Renders the Settings page with the org's saved nest defaults, then returns the stubs.
async function settingsWith(savedDefaults){
  const els = new Map();
  const $ = id => { if (!els.has(id)) els.set(id, stubEl(id)); return els.get(id); };
  const calls = [];
  const v = stubEl("view");
  const ctx = loadFunctions(CARD_FNS, {
    $, ROUTE:{ name:"settings" }, TOOL:{}, ME: null, window:{ addEventListener(){} }, document:{ querySelector: () => null },
    location:{ origin:"http://pdm.test" }, localStorage:{ getItem: () => null },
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
    api: async (method, url, body) => {
      calls.push({ method, url, body });
      if (method === "GET"){
        if (url.endsWith("part-number-prefixes")) return { prefixes: [] };
        if (url.endsWith("gpu-policy")) return { gpu_policy:"auto" };
        if (url.endsWith("/mail")) return { host:"", port:587, configured:false };
        if (url.endsWith("/onshape")) return { configured:false };
        if (url === "/projects") return { projects: [] };
        if (url.endsWith("preview-style")) return { preview_style:"transparent" };
        if (url.endsWith("nest-defaults")) return { defaults: savedDefaults };
      }
      if (url === "/settings/nest-defaults") return { defaults: body };
      return {};
    },
  });
  await ctx.viewSettings(v);
  return { $, v, calls };
}

test("the router layers box shows the saved setting and saves its state as routerLayers", async () => {
  const on = await settingsWith({ routerLayers: true });
  assert.match(on.v.innerHTML, /id='nd-router' type='checkbox' style='width:auto' checked>/,
    "a saved routerLayers: true shows as checked");

  const off = await settingsWith(null);
  assert.doesNotMatch(off.v.innerHTML, /id='nd-router' type='checkbox' style='width:auto' checked>/,
    "no saved setting shows the box unchecked");
  assert.match(off.v.innerHTML, /Off by default\./);

  off.$("nd-router").checked = true;
  off.$("nd-units").value = "in"; off.$("nd-punit").value = "auto";
  off.$("nd-grain").value = "along_length"; off.$("nd-corner").value = "lower_left";
  await off.$("nd-save").onclick(); await flush();
  const put = off.calls.find(c => c.method === "PUT" && c.url === "/settings/nest-defaults");
  assert.ok(put, "the nesting defaults were saved");
  assert.equal(put.body.routerLayers, true, "the checkbox state goes into the saved body");
});
