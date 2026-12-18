// Guideline gaps in the web portal: sentence-case labels (Y5), units in column heads (Y6),
// a meta line that survives the WCAG text-spacing overrides, the product name on the System page (B5)
// and the spacing scale in the shared layout rules (L5).
// Run with: node --test crates/pdm-api/tests/web-ui-polish-guidelines.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const STATIC = path.join(__dirname, "../static");
const css = fs.readFileSync(path.join(STATIC, "style.css"), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
const app = fs.readFileSync(path.join(STATIC, "app.js"), "utf8");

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
const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&":"&amp;", "<":"&lt;", ">":"&gt;", "\"":"&quot;", "'":"&#39;" })[c]);
// Flat list of { selector, decls } for every rule, @media bodies included.
const RULES = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map(m => ({
  selector: m[1].trim().replace(/\s+/g, " "),
  decls: new Map(m[2].split(";").map(d => d.match(/^\s*([-\w]+)\s*:\s*([\s\S]+?)\s*$/)).filter(Boolean).map(d => [d[1], d[2]])),
}));
const rule = sel => { const r = RULES.filter(x => x.selector === sel); assert(r.length, "a rule for " + sel); return new Map(r.flatMap(x => [...x.decls])); };
const kinds = () => loadFunctions(["kindSvg", "kindInfo", "itemType"],
  { CAD_EXTS:constValue("CAD_EXTS"), GCODE_EXTS:constValue("GCODE_EXTS"), esc });

// The product name keeps its slight tracking: it is a name, not a label.
// The laser nest panel rules (.ln-*, .nc-*) belong to the nest panel work and change there.
const keepsTracking = sel => [".auth-logo", ".sb-brand"].includes(sel) || /(^|[\s,])\.(ln|nc)-/.test(sel);

test("labels and headings are not uppercased or letter-spaced in the stylesheet (Y5)", () => {
  const found = RULES.filter(r => {
    const tt = r.decls.get("text-transform"), ls = r.decls.get("letter-spacing");
    return (tt && !["none", "inherit"].includes(tt)) || (ls && !["normal", "0", "inherit"].includes(ls));
  }).map(r => r.selector);
  for (const sel of found) assert(keepsTracking(sel), sel + " sets capitals or letter spacing");
  for (const sel of ["h2.sec", "th", ".auth-h", ".divider", ".badge", ".arch", ".feed .day", ".tfield label", ".tsec h3"]){
    const d = rule(sel);
    assert(!d.has("text-transform") && !d.has("letter-spacing"), sel + " is in sentence case and untracked");
  }
});

test("no inline style or script uppercases or tracks a heading (Y5)", () => {
  assert.doesNotMatch(app, /text-transform:\s*uppercase/);
  assert.doesNotMatch(app, /letter-spacing\s*:/);
  assert.doesNotMatch(app, /\.style\.(letterSpacing|textTransform)\b/);
});

test("file badges say words in sentence case and keep format codes (Y5)", () => {
  const ctx = kinds();
  const label = (mime, name) => ctx.kindInfo(mime, name).label;
  assert.equal(label("image/png", "logo.png"), "Image");
  assert.equal(label("text/plain", "notes.txt"), "Text");
  assert.equal(label("", "design.onshape-bundle"), "Onshape");
  assert.equal(label("", "op10.nc"), "G-code");
  assert.equal(label("application/x-unknown", ""), "File");
  // Format codes are the names of the formats, so they keep their capitals.
  assert.equal(label("", "bracket.step"), "STEP");
  assert.equal(label("application/dxf", "flat.dxf"), "DXF");
  assert.equal(label("application/pdf", "drawing.pdf"), "PDF");
  assert.equal(label("", "part.sc"), "SC");
  // A G-code file is not a solid model.
  assert.equal(ctx.itemType({ mime_type:"", filename:"op10.nc" }), "—");
  assert.equal(ctx.itemType({ mime_type:"", filename:"bracket.step" }), "Solid");
});

test("the Items kind filters show the same words as the badges (Y5)", () => {
  const line = app.split("\n").find(l => l.includes("chip(\"_kind\",\"k\",k,l)"));
  assert(line, "the kind filter chips are built from a list of key and label pairs");
  const pairs = vm.runInNewContext("(" + line.slice(line.indexOf("[["), line.indexOf("]]") + 2) + ")");
  const ctx = kinds();
  const sample = { cad:["application/octet-stream", "model.bin"], img:["image/png", "logo.png"],
    pdf:["application/pdf", "drawing.pdf"], dxf:["application/dxf", "flat.dxf"], txt:["text/plain", "notes.txt"] };
  assert.deepEqual(Array.from(pairs, p => String(p[0])), Object.keys(sample));
  for (const [key, chipLabel] of pairs) assert.equal(chipLabel, ctx.kindInfo(...sample[key]).label, "the " + key + " chip");
});

test("cutting data puts the feed units in the column heads, not in every cell (Y6)", () => {
  for (const units of ["mm", "in"]){
    const v = { innerHTML:"", querySelectorAll:() => [] };
    const ctx = loadFunctions(["renderToolCutting"], {
      esc, $:() => ({}), emptyState:() => "", toast(){}, api(){}, confirm(){ return false; },
      TOOL:{ id:"t1", data:{ units }, cutting:[
        { id:"c1", label:"Rough", material:"Aluminum", finish:"rough", spindle_speed:18000, cutting_feedrate:2400, feed_per_tooth:0.045 },
        { id:"c2", label:"Finish", material:"MDF", finish:"finish", spindle_speed:null, cutting_feedrate:null, feed_per_tooth:null }] },
    });
    ctx.renderToolCutting(v);
    const html = v.innerHTML;
    assert.match(html, new RegExp("<th class='num'>Cutting feed \\(" + units + "/min\\)</th>"));
    assert.match(html, new RegExp("<th class='num'>Feed/tooth \\(" + units + "\\)</th>"));
    assert.match(html, /<th class='num'>Spindle \(rpm\)<\/th>/);
    assert.match(html, /<td class='mono muted num'>2400<\/td>/);
    assert.match(html, /<td class='mono muted num'>0\.045<\/td>/);
    const body = html.slice(html.indexOf("<tbody>"));
    assert.doesNotMatch(body, /\/min|\b(mm|in)<\/td>/, "cells carry no unit");
  }
});

test("sheet metal standards put the thickness unit in the column head (Y6)", () => {
  const ctx = loadFunctions(["smNum", "smLen", "smThickLabel", "smRow", "smTable"], { esc });
  const m = { thicknesses:[{ thickness_mm:1.6, thickness_gauge:"14 ga", min_bend_radius_mm:1.6, k_factor:0.4,
    bend_deduction_mm:2.9, bend_allowance_mm:3.4, notes:"" }] };
  const mm = ctx.smTable(m, "mm");
  assert.match(mm, /<th>Thickness \(mm\)<\/th>/);
  assert.match(mm, /<tr><td>1\.6 <span class='muted dim'>· 14 ga<\/span><\/td>/);
  assert.doesNotMatch(mm.slice(mm.indexOf("<tbody>")), / mm/, "no unit in the cells");
  assert.match(mm, /<td class='num'>0\.4<\/td>/);
  const inch = ctx.smTable(m, "in");
  assert.match(inch, /<th>Thickness \(in · US gauge\)<\/th>/);
  assert.match(inch, /<tr><td>0\.063 <b>14 ga<\/b> <span class='muted dim'>· 1\.6 mm<\/span><\/td>/,
    "The inch value has no mark. The millimeter value beside it keeps its unit, because it differs from the head.");
  assert.doesNotMatch(inch, /&Prime;/);
});

test("the meta line on a dashboard card wraps instead of clipping (WCAG text spacing)", () => {
  // The meta line has no tooltip, so clipped text would be lost.
  const mt = rule(".dcard .mt");
  assert(!mt.has("white-space") && !mt.has("overflow") && !mt.has("text-overflow"), ".dcard .mt is not clipped");
  assert.equal(mt.get("overflow-wrap"), "anywhere");
  // The cards sit in grid tracks with a fixed minimum, so breaking a long word cannot narrow a card.
  assert.match(rule(".cards").get("grid-template-columns"), /minmax\(/);
});

test("the spacing scale has six steps and four half steps in px (L5)", () => {
  const steps = {};
  for (const [p, v] of rule(":root")) if (p.startsWith("--sp-")) steps[p] = v;
  assert.deepEqual(steps, {
    "--sp-1":"4px", "--sp-2":"8px", "--sp-3":"12px", "--sp-4":"16px", "--sp-5":"24px", "--sp-6":"32px",
    "--sp-0-5":"2px", "--sp-1-5":"6px", "--sp-2-5":"10px", "--sp-3-5":"14px",
  });
  const used = new Set([...css.matchAll(/var\((--sp-[\d-]+)/g)].map(m => m[1]));
  for (const name of used) assert(name in steps, name + " is a step of the scale");
});

test("the shared layout rules take their spacing from the scale with no change in px (L5)", () => {
  const steps = {};
  for (const [p, v] of rule(":root")) if (p.startsWith("--sp-")) steps[p] = v;
  const resolve = v => v.replace(/var\((--sp-[\d-]+)(?:,[^)]*)?\)/g, (_, n) => steps[n]);
  // Each value is the px the rule had before it moved to tokens.
  const SHARED = {
    "button":{ padding:"6px 11px" },
    ".seg button":{ padding:"5px 12px" },
    "input, select, textarea":{ padding:"7px 10px" },
    ".row":{ gap:"8px", margin:"6px 0" },
    "#topbar":{ gap:"10px", padding:"10px 16px" },
    "#view":{ padding:"16px" },
    "h2.sec":{ margin:"22px 0 8px" },
    ".head":{ gap:"10px", "margin-bottom":"10px" },
    ".card":{ padding:"14px" },
    ".grid2":{ gap:"14px" },
    ".grid3":{ gap:"14px" },
    "th, td":{ padding:"8px 10px" },
    "table.dense th, table.dense td, html.dense table th, html.dense table td":{ padding:"4px 8px" },
    ".tabs":{ gap:"2px", margin:"10px 0 14px" },
    ".tab":{ padding:"7px 14px", "margin-bottom":"-2px", gap:"6px" },
    ".modal-head":{ padding:"12px 16px" },
    ".modal-body":{ padding:"14px 16px" },
    ".modal-field":{ "margin-bottom":"12px" },
    ".modal-field label":{ "margin-bottom":"4px" },
    ".modal-foot":{ gap:"8px", padding:"12px 16px" },
    ".detailPane .panel-head":{ padding:"12px 14px" },
    ".detailPane .panel-body":{ padding:"14px" },
    ".detailPane .panel-foot":{ padding:"10px 14px", gap:"8px" },
    ".auth-h":{ margin:"0 0 8px" },
    ".divider":{ gap:"10px", margin:"16px 0" },
    ".feed .day":{ padding:"6px 10px 2px", "margin-bottom":"6px" },
    ".tfield label":{ "margin-bottom":"4px" },
    ".tsec h3":{ "margin-bottom":"10px" },
  };
  // Raw lengths that stay, each with a reason. 5, 7 and 11px are control padding that sets control
  // heights (L3) and no step matches. 22px is the section head's top margin. -2px pulls a tab over the
  // 2px border of its strip, so it follows the border width, not the scale.
  const RAW = new Set(["5px", "7px", "11px", "22px", "-2px"]);
  for (const [sel, want] of Object.entries(SHARED)){
    const got = {};
    for (const [p, v] of rule(sel)){
      if (!/^(padding|margin|gap)(-|$)/.test(p)) continue;
      got[p] = resolve(v);
      for (const part of v.replace(/var\([^)]*\)/g, "").trim().split(/\s+/).filter(Boolean))
        assert(part === "0" || RAW.has(part), sel + " " + p + " has the raw length " + part);
    }
    assert.deepEqual(got, want, sel + " keeps its spacing in px");
  }
});

test("the System page names the product beside its version (B5)", async () => {
  const v = { innerHTML:"" };
  const ctx = loadFunctions(["viewSystem", "isHostAdmin", "hostOnlyNote", "hostSeeNote", "fmtUptime", "fmtAgo"], {
    ME:{ host_admin:false, user:{ role:"admin", active:true } }, esc, toast(){}, $:() => ({}),
    api:async (method, url) => url === "/system-info"
      ? { host_details:false, pdm:{ version:"9.9.9", build:"T-1" }, solidcraft_cli:{ present:false }, gpu:{ policy:"auto" }, counts:{} }
      : {},
  });
  ctx.viewSystem(v);
  for (let i = 0; i < 20 && !v.innerHTML.includes("Counts"); i++) await new Promise(r => setImmediate(r));
  assert.match(v.innerHTML, /<h2 class='sec'>PDM server<\/h2><table><tr><td class='dim'>Product<\/td><td>Foundry PDM<\/td><\/tr>/);
  assert.match(v.innerHTML, /<td>Foundry PDM<\/td><\/tr><tr><td class='dim'>Package version<\/td><td class='mono'>9\.9\.9<\/td><\/tr>/);
});
