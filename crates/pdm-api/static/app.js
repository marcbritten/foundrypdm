/* Foundry PDM web workspace — talks to the PDM API with a Bearer token.
   Sections: dashboard, projects, explorer, files, parts, bom, mfg, machines,
   tasks, search, admin, item detail. Automatic refresh is opt-in. */
"use strict";
(() => {
// ── helpers ──────────────────────────────────────────────────────────────
const $ = id => document.getElementById(id);
function esc(s){ return String(s ?? "").replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;","\"":"&quot;","'":"&#39;"}[c])); }
function fmtTime(iso){ if(!iso) return "—"; const s=(Date.now()-Date.parse(iso))/1000;
  if (isNaN(s)) return String(iso).slice(0,10);
  if (s<60) return "just now"; if (s<3600) return Math.floor(s/60)+"m ago";
  if (s<86400) return Math.floor(s/3600)+"h ago"; if (s<7*86400) return Math.floor(s/86400)+"d ago";
  return String(iso).slice(0,10); }
function fmtDate(iso){ return iso ? String(iso).slice(0,19).replace("T"," ")+" UTC" : "—"; }
function bytes(n){ if (n==null||n==="") return "—"; n=Number(n); if (isNaN(n)) return "—";
  if (n<1024) return n+" B"; if (n<1048576) return (n/1024).toFixed(1)+" KB"; return (n/1048576).toFixed(1)+" MB"; }
function shaShort(s){ return s ? String(s).slice(0,12)+"…" : "—"; }
function itemName(it){ return (it && (it.description || it.part_number)) || "unnamed item"; }
// Host admins change what the whole server shares (CAD CLI, web editor, Dutchman channel,
// GPU policy); everyone else sees those controls read-only with this note.
// (GET /me reports host_admin; right after sign-in ME is built from the login reply's user.)
function isHostAdmin(){
  if (!ME) return false;
  if (typeof ME.host_admin === "boolean") return ME.host_admin;
  const u = ME.user; return !!(u && u.is_host_admin && u.active && u.role === "admin"); }
function hostOnlyNote(h){ return "<p class='dim host-only'>" + ((h === undefined ? isHostAdmin() : h)
  ? "This applies to the whole server, not just this organization."
  : "Only a host admin can change this. It applies to the whole server, not just this organization.") + "</p>"; }
// What describes the whole server (infrastructure, server-wide counts, the renderer's hardware)
// is shown to host admins only; GET /system-info leaves it out for everyone else.
function hostSeeNote(what){ return "<p class='dim host-only'>Only a host admin can see " + (what || "this") + ".</p>"; }
// Account buttons on a host admin's row: only another host admin may use them.
function hostLock(u){ return u && u.is_host_admin && !isHostAdmin()
  ? " disabled title='Only a host admin can change a host admin&#39;s account'" : ""; }
function myId(){ return ME && ME.user ? ME.user.id : null; }
function myName(){ return ME && ME.user ? (ME.user.display_name || ME.user.email) : ""; }
function isRole(min){ const r = ME && ME.user ? ME.user.role : "viewer";
  const L = {viewer:0, operator:1, editor:2, admin:3}; return (L[r]??0) >= (L[min]??0); }
// ── state ────────────────────────────────────────────────────────────────
let TOKEN = localStorage.getItem("pdm_token") || "";
let ME = null;
// Which bundled tools this server offers: the `tools` of GET /capabilities,
// read once when the workspace opens (each tool's Install switch lives in
// Settings › System). Null until the first read or on a server that does not
// answer; toolOn() fails open, so the buttons stay as they are.
let TOOLS = null;
function toolOn(name){
  const t = TOOLS && TOOLS[name];
  return !t || t.enabled !== false;
}
async function loadTools(){
  try {
    const d = await api("GET", "/capabilities");
    TOOLS = d.tools || null;
  } catch(e){ TOOLS = null; }
}
let ROUTE = { name:"dashboard", origin:"dashboard" };
let PROJECTS = [], PMAP = {}, USERS = [], UMAP = {};
let ALLITEMS = [], ALLITEMS_AT = 0;
let CUR_RELOAD = null;
let AUTH_BUSY = false;
const POLL_MS = 6000;
let AUTO_REFRESH = localStorage.getItem("pdm_auto_refresh") === "true";
const THUMB_CACHE = new Map();
const BLOB_MAP = new Map();
let PZ = null;

// ── API ──────────────────────────────────────────────────────────────────
// A failed request throws an Error whose message reads on its own or after a "Could not …: " prefix:
// the server's message without its category prefix, or a plain sentence for the status when the
// body is empty, an HTML error page (a proxy's 502) or too long to be a message. The error also
// carries status, code (the server's error code) and detail (the cleaned server text, may be "").
async function api(method, path, body, rawBody, retried){
  const headers = {}, sentToken = TOKEN;
  if (TOKEN) headers["Authorization"] = "Bearer " + TOKEN;
  let payload;
  if (rawBody !== undefined) payload = rawBody;
  else if (body !== undefined){ headers["Content-Type"] = "application/json"; payload = JSON.stringify(body); }
  let r;
  try { r = await fetch(path, { method, headers, body: payload }); }
  catch(e){ const ne = new Error("cannot reach the server, so check that it is running"); ne.status = 0; ne.code = "network"; throw ne; }
  const ctype = r.headers.get("content-type") || "";
  let data;
  if (ctype.includes("application/json")) data = await r.json().catch(()=>null);
  else if (ctype.startsWith("text/")) data = await r.text();
  else data = await r.arrayBuffer();
  if (!r.ok){
    const info = apiErrorText(r.status, data);
    const e = new Error(info.message);
    e.status = r.status; e.code = info.code; e.detail = info.detail; e.reason = info.reason;
    // A signed-in session ended (it expired, was signed out in another tab, or the account was
    // disabled): keep the page and what was typed on it, ask for the password again, then repeat
    // this request once. The sign-in dialog opens above an open web editor, so its model is kept.
    if (r.status === 401 && ME && !AUTH_BUSY && !retried && !String(path).startsWith("/auth/")){
      // Connected with an API token (no password to ask for): back to the sign-in form, but never
      // reload under an open web editor, which would lose its model.
      if (!ME.user){
        if (!document.querySelector("dialog.web-editor[open]")) location.reload();
        throw e;
      }
      // Sent before a sign-in that has happened since: just send it again with the new token.
      if (TOKEN !== sentToken || await reauth(false, info.code === "session_expired"))
        return api(method, path, body, rawBody, true);
    }
    throw e;
  }
  return data;
}
// ── Units (Settings › Units) ─────────────────────────────────────────────
// Lengths are stored in millimetres; these settings choose the unit the portal
// displays and the unit flat-pattern DXF exports are written in. The org
// defaults and this member's overrides come from the server (GET
// /settings/units) and are kept in localStorage so the next page load starts
// with them. The nest panel's own selector and the org's nest defaults still
// override the nesting unit per job. The views read the units through the
// guarded helpers below (displayUnit, unitsPrecision), so a view sliced into a
// test sandbox without UNITS keeps its built-in defaults.
const UNITS_DEFAULT_ORG = { display: "mm", export: "mm", nest: "in", precision: { mm: 2, in: 3 } };
// The effective units: the member's overrides where set, the org defaults otherwise.
let UNITS = {
  org: UNITS_DEFAULT_ORG,
  user: { display: null, export: null },
  display: "mm", export: "mm", nest: "in", precision: { mm: 2, in: 3 },
};
function unitsState(){ return (typeof UNITS !== "undefined" && UNITS) ? UNITS : null; }
// The unit lengths are displayed in, until the settings say otherwise.
function displayUnit(){ const s = unitsState(); return (s && s.display) || "mm"; }
// Decimal places for one unit, from the precision setting (default mm 2, in 3).
function unitsPrecision(unit){
  const s = unitsState();
  const n = s && s.precision ? (unit === "in" ? s.precision.in : s.precision.mm) : null;
  return (typeof n === "number" && n >= 0 && n <= 6) ? Math.round(n) : (unit === "in" ? 3 : 2);
}
// Apply a server answer { org, user } (or the localStorage cache): the effective
// units are recomputed from it.
function unitsApply(d){
  const org = Object.assign({}, UNITS_DEFAULT_ORG, (d && d.org) || {});
  if (!org.precision || typeof org.precision !== "object") org.precision = { mm: 2, in: 3 };
  const user = Object.assign({ display: null, export: null }, (d && d.user) || {});
  UNITS = {
    org, user,
    display: user.display || org.display || "mm",
    export: user.export || org.export || "mm",
    nest: org.nest || "in",
    precision: org.precision,
  };
  return UNITS;
}
function unitsCacheRead(){
  try {
    const v = JSON.parse(localStorage.getItem("pdm_units"));
    return v && v.org ? v : null;
  } catch (e){ return null; }
}
// Keep a server answer { org, user } (a save's response, or the fetch's) as the
// current units, for this page and the next load.
function unitsRemember(d){
  unitsApply(d);
  try {
    localStorage.setItem("pdm_units", JSON.stringify({ org: (d && d.org) || null, user: (d && d.user) || null }));
  } catch (e){}
}
// Fetch the org defaults and this member's overrides, keep them for the next
// page load and apply them now. A failed fetch leaves the cached value (or the
// built-in defaults) in place.
async function refreshUnits(){
  try {
    unitsRemember(await api("GET", "/settings/units"));
  } catch (e){
    const c = unitsCacheRead();
    if (c) unitsApply(c);
  }
}
// The cached units, applied before the first render.
(function(){ const c = unitsCacheRead(); if (c) unitsApply(c); })();

// The number part of a stored millimetre length in the display unit (or `unit`
// when given), without the unit suffix: for "W × L × H unit" rows.
function lenNum(mm, unit){
  const u = (unit === "in" || unit === "mm") ? unit : displayUnit();
  const n = Number(mm) / (u === "in" ? 25.4 : 1);
  if (!isFinite(n)) return "—";
  return String(+n.toFixed(unitsPrecision(u)));
}
// A stored volume in mm³, in the display unit's cubic unit (mm³ or in³).
function fmtVol(mm3){
  const n = Number(mm3);
  if (!isFinite(n)) return "—";
  if (displayUnit() === "in") return fmtNum(n / 16387.064) + " in³";
  return fmtNum(n) + " mm³";
}
// A measured mass: grams and kilograms stay as measured in millimetre display;
// inch display reads pounds. An unknown unit is shown as it came.
function fmtMass(v, unit){
  const n = Number(v);
  if (!isFinite(n)) return "—";
  if (displayUnit() === "in" && (unit === "g" || unit === "kg")){
    return fmtNum((unit === "kg" ? n * 1000 : n) / 453.59237) + " lb";
  }
  return fmtNum(n) + (unit ? " " + unit : "");
}
function apiErrorText(status, data){
  let detail = "", code = "", reason = "";
  if (data && typeof data === "object" && data.error){
    if (typeof data.error === "string") detail = data.error;
    else { detail = data.error.message || ""; code = data.error.code || ""; reason = data.error.reason || ""; }
  } else if (typeof data === "string") detail = data.trim();
  if (/<\s*(!doctype|html|head|body)\b/i.test(detail) || detail.length > 300) detail = "";
  detail = detail
    .replace(/^(not found|conflict|forbidden|bad request|validation error|database error|storage error|internal error|integrity mismatch):\s*/i, "")
    .replace(/\b(size|limit) (\d{4,})\b/g, (m, w, n) => w + " " + bytes(n));
  // A 404's text is mostly the missing record's id or a bare noun ("item 3fa8…", "laser nest"), and a
  // server fault's text is for the log: those keep the plain sentence as the message and the server
  // text as detail only. A 404 that says something ("no versions", "sheet DXF not produced") stays.
  const says = status === 404 && /\b(no|not)\b/i.test(detail) && !/[0-9a-f]{8}-[0-9a-f]{4}/i.test(detail);
  const own = (status === 404 && !says) || status >= 500;
  let plain;
  if (status === 401) plain = code === "session_expired"
    ? "your session expired, so sign in again to continue"
    : "your session ended, so sign in again to continue";
  else if (status === 403) plain = "the server refused access to this";
  else if (status === 404) plain = "not found, maybe because someone deleted it";
  else if (status === 409) plain = "someone else changed it first, so reload and try again";
  else if (status === 413) plain = "the file is larger than the server accepts";
  else if (status === 502 || status === 503 || status === 504)
    plain = "the server did not answer, so try again in a moment or check the server log";
  else if (status >= 500) plain = "the server had a problem, so check the server log if it keeps happening";
  else plain = "the server refused the request";
  const message = status === 401 || (status === 404 && !says) ? plain
    : (!own && detail) || plain + " (HTTP " + status + ")";
  return { message, detail, code, reason };
}
// One sign-in dialog for every request that hit the ended session; resolves true once signed in.
// Declining keeps the page as it is and offers the dialog again from a message.
let REAUTH = null, REAUTH_DECLINED = false;
// Shown once (not re-announced while it is still on screen). After signing in from it, the view is
// rebuilt only if it never finished loading (no reload hook yet), so typed work is not wiped.
function signedOutNotice(){
  const msg = "You are signed out. Changes are not saved until you sign in again.";
  const host = placeToasts();
  if (host && [...host.querySelectorAll(".toast.err")].some(t => t.dataset.msg === msg)) return;
  toast(msg, "err", { action: { label:"Sign in", run: () => reauth(true).then(ok => { if (ok && !CUR_RELOAD) render(false); }) } });
}
function reauth(again, expired){
  if (REAUTH) return REAUTH;
  if (REAUTH_DECLINED && !again){ signedOutNotice(); return Promise.resolve(false); }
  REAUTH_DECLINED = false;
  const u = ME && ME.user;
  REAUTH = openModal("Sign in again", [
    { id:"email", label:"Email", value: u ? (u.email || "") : "", required:true, autocomplete:"username" },
    { id:"password", label:"Password", type:"password", required:true, autocomplete:"current-password" },
    { id:"org", label:"Organization (only if your email is in several)", autocomplete:"off",
      value: ($("login_org") && $("login_org").value) || "" },
  ], { label:"Sign in", busyLabel:"Signing in…", onSubmit: async v => {
    let r;
    try {
      r = await fetch("/auth/login", { method:"POST", headers:{ "Content-Type":"application/json" },
        body: JSON.stringify({ username: v.email.trim(), password: v.password, ...(v.org.trim() ? { org: v.org.trim() } : {}) }) });
    } catch(e){ throw new Error("cannot reach the server, so check that it is running"); }
    const d = await r.json().catch(() => ({}));
    if (!r.ok) throw new Error(r.status === 401 ? "The email or password is not right." : apiErrorText(r.status, d).message);
    return d;
  } }, "<p class='modal-note'>" + (expired ? "Your session expired." : "Your session ended.") +
    " Sign in to carry on: what you typed on this page stays, " +
    "and the change you were making is sent again.</p>").then(d => {
    if (!d || !d.token){
      REAUTH_DECLINED = true;
      signedOutNotice();
      return false;
    }
    // Someone else signed in on this page: start their workspace fresh.
    if (d.user && ME.user && d.user.id !== ME.user.id){ localStorage.setItem("pdm_token", d.token); location.reload(); return false; }
    TOKEN = d.token; localStorage.setItem("pdm_token", TOKEN);
    if (d.user) ME.user = d.user;   // a changed role shows in the menus
    return true;
  }).finally(() => { REAUTH = null; });
  return REAUTH;
}

// ── toasts ───────────────────────────────────────────────────────────────
// Information (role=status) hides by itself; errors (role=alert) stay until dismissed. opts is the
// old hide delay in ms, or { ms, action: { label, run } } for a button such as Undo.
function toast(msg, kind, opts){
  const host = placeToasts(); if (!host) return;
  const o = typeof opts === "number" ? { ms: opts } : (opts || {});
  const isErr = kind === "err";
  const region = host.querySelector(isErr ? "[role=alert]" : "[role=status]") || host;
  for (const old of [...region.children])
    if (!isErr || old.dataset.msg === String(msg)) old.remove();
  while (isErr && region.children.length >= 3) region.firstElementChild.remove();
  const t = document.createElement("div");
  t.className = "toast " + (kind || ""); t.dataset.msg = String(msg);
  if (isErr){
    const ic = document.createElement("span"); ic.className = "ticon"; ic.setAttribute("aria-hidden", "true");
    ic.innerHTML = "<svg class='icon sm'><use href='#ic-warning'/></svg>"; t.appendChild(ic);
  }
  const text = document.createElement("span"); text.className = "tmsg"; text.textContent = msg; t.appendChild(text);
  const close = () => { clearTimeout(t._timer); t.remove(); };
  if (o.action){
    const b = document.createElement("button"); b.type = "button"; b.className = "small";
    b.textContent = o.action.label;
    b.onclick = () => { close(); o.action.run(); };
    t.appendChild(b);
  }
  if (isErr){
    const x = document.createElement("button"); x.type = "button"; x.className = "small";
    x.textContent = "Dismiss"; x.onclick = close; t.appendChild(x);
  } else t._timer = setTimeout(close, o.ms || (o.action ? 8000 : 4200));
  region.appendChild(t);
}
// A modal <dialog> sits in the top layer and makes the rest of the page inert, so the messages
// live in the topmost open one, else on the page. `leaving` is a dialog that is closing (with any
// dialog inside it). The container is kept by reference, so a dialog removed by other code cannot
// take it away for good.
function placeToasts(leaving){
  const host = placeToasts.host || (placeToasts.host = $("toast"));
  if (!host) return null;
  const modal = [...document.querySelectorAll("dialog[open]")]
    .filter(d => d.matches(":modal") && !(leaving && leaving.contains(d))).pop();
  const want = modal || document.body;
  if (host.parentNode !== want){
    want.appendChild(host);
    // (A dialog that opened again straight away keeps them.)
    if (modal) modal.addEventListener("close", () => placeToasts(modal.open ? null : modal), { once:true });
  }
  return host;
}

// ── thumbnails (auth-gated → fetch with the token, cache object URLs) ────
const THUMB_GEN = new Map();
async function thumbUrl(src){
  if (!src) return null;
  if (THUMB_CACHE.has(src)) return THUMB_CACHE.get(src);
  const gen = THUMB_GEN.get(src) || 0;
  try {
    const r = await fetch(src, { cache:"no-store", headers: { "Authorization": "Bearer " + TOKEN } });
    if (!r.ok) return null;
    const u = URL.createObjectURL(await r.blob());
    // A save can drop this path while the fetch is still running. Keep the new image.
    if ((THUMB_GEN.get(src) || 0) !== gen){ URL.revokeObjectURL(u); return THUMB_CACHE.get(src) || null; }
    THUMB_CACHE.set(src, u);
    return u;
  } catch(e){ return null; }
}
function dropThumb(src){
  THUMB_GEN.set(src, (THUMB_GEN.get(src) || 0) + 1);
  const old = THUMB_CACHE.get(src);
  if (old){ URL.revokeObjectURL(old); THUMB_CACHE.delete(src); }
}
async function attachThumbs(root){
  const thumbs = [...root.querySelectorAll("[data-thumb]")].map(async el => {
    const src = el.getAttribute("data-thumb");
    if (!src || el.querySelector("img")) return;
    const u = await thumbUrl(src);
    if (u) el.innerHTML = "<img src='" + u + "' alt='' loading='lazy'>";
  });
  // Project covers are their own small files (data-cover), not bytes inside the project list.
  const covers = [...root.querySelectorAll("[data-cover]")].map(async img => {
    const src = img.getAttribute("data-cover");
    if (!src || img.getAttribute("src")) return;
    const u = await thumbUrl(src);
    if (u) img.src = u;
  });
  await Promise.all(thumbs.concat(covers));
}

// ── organization branding ────────────────────────────────────────────────
// An admin's display name, logo and color overrides (Settings, Branding), checked and stored by
// the server (/settings/branding). Before sign-in, index.html links the sign-in organization's
// /public/branding.css and init shows /public/branding's name and logo; after sign-in the user's
// own organization's branding replaces both. Colors are token values only, written as
// html[data-theme="…"]{--token:#rrggbb} the way the server writes them. ?nobrand in the address
// turns the colors off for one visit.
const BRAND_THEMES = [["dark", "Dark"], ["light", "Light"], ["slate", "Slate"], ["contrast", "High contrast"]];
const BRAND_TOKEN_LABELS = {
  bg:"Page background", panel:"Panels and cards", panel2:"Raised panels and fields",
  line:"Lines and borders", fg:"Text", dim:"Muted text", acc:"Accent: links, selection, focus ring",
  ok:"Success", err:"Error", warn:"Warning", hover:"Row under the pointer", active:"Selected row",
  head:"Table heads", "on-acc":"Text on accent fills", "primary-bg":"Primary button",
  "primary-border":"Primary button edge", "primary-hover":"Primary button under the pointer",
  "primary-fg":"Primary button text", "seg-on-bg":"Selected segment", "field-line":"Form field edges",
  "mark-dim":"Placeholder mark in empty previews", "text-2":"Secondary text",
  "life-wip":"Lifecycle: work in progress", "life-in-review":"Lifecycle: in review",
  "life-draft":"Lifecycle: draft", "life-released":"Lifecycle: released",
  "life-obsolete":"Lifecycle: obsolete", "life-deprecated":"Lifecycle: deprecated",
  "life-lock":"Lifecycle: locked"
};
// Pairs checked as colors are chosen, at the WCAG 2.2 AA minimums: [ink, surface, minimum, label].
const BRAND_PAIRS = [
  ["fg", "bg", 4.5, "Text on the page"], ["fg", "panel", 4.5, "Text on panels"],
  ["fg", "panel2", 4.5, "Text on raised panels"], ["dim", "panel", 4.5, "Muted text on panels"],
  ["text-2", "panel", 4.5, "Secondary text on panels"], ["acc", "panel", 4.5, "Links and accent text"],
  ["on-acc", "acc", 4.5, "Text on accent fills (selected tabs and rows)"],
  ["primary-fg", "primary-bg", 4.5, "Primary button text"],
  ["ok", "panel", 4.5, "Success text"], ["err", "panel", 4.5, "Error text"],
  ["warn", "panel", 4.5, "Warning text"], ["fg", "hover", 4.5, "Text on the row under the pointer"],
  ["fg", "active", 4.5, "Text on selected rows"], ["dim", "head", 4.5, "Table head text"],
  ["acc", "seg-on-bg", 4.5, "Text on the selected segment"],
  ["primary-fg", "primary-hover", 4.5, "Primary button text under the pointer"],
  ["life-wip", "panel", 4.5, "Lifecycle: work in progress"], ["life-in-review", "panel", 4.5, "Lifecycle: in review"],
  ["life-draft", "panel", 4.5, "Lifecycle: draft"], ["life-released", "panel", 4.5, "Lifecycle: released"],
  ["life-obsolete", "panel", 4.5, "Lifecycle: obsolete"], ["life-deprecated", "panel", 4.5, "Lifecycle: deprecated"],
  ["life-lock", "panel", 4.5, "Lifecycle: locked"],
  ["acc", "bg", 3, "Focus ring on the page"], ["field-line", "panel", 3, "Form field edges"]
];
let BRAND_ORG = false;   // the signed-in organization's branding is on screen; the public one must not replace it
function brandOff(search){
  return /[?&]nobrand(?:[=&]|$)/.test(search == null ? location.search : search);
}
// "#rrggbb" in lower case from "#rgb", "#rrggbb" or an opaque "rgb(…)"; null for anything else.
function brandHex(v){
  const s = String(v == null ? "" : v).trim().toLowerCase();
  if (/^#[0-9a-f]{6}$/.test(s)) return s;
  let m = s.match(/^#([0-9a-f])([0-9a-f])([0-9a-f])$/);
  if (m) return "#" + m[1] + m[1] + m[2] + m[2] + m[3] + m[3];
  m = s.match(/^rgba?\(\s*(\d+)[\s,]+(\d+)[\s,]+(\d+)\s*(?:[,/]\s*([\d.]+%?)\s*)?\)$/);
  if (m && (m[4] === undefined || m[4] === "1" || m[4] === "100%"))
    return "#" + [m[1], m[2], m[3]].map(n => Math.min(255, Number(n)).toString(16).padStart(2, "0")).join("");
  return null;
}
// WCAG 2.x contrast ratio of two colors (1 to 21), or null when either is not a plain color.
function contrastRatio(a, b){
  const lum = c => {
    const h = brandHex(c); if (!h) return null;
    const [r, g, bl] = [1, 3, 5].map(i => parseInt(h.slice(i, i + 2), 16) / 255)
      .map(x => x <= 0.03928 ? x / 12.92 : Math.pow((x + 0.055) / 1.055, 2.4));
    return 0.2126 * r + 0.7152 * g + 0.0722 * bl;
  };
  const la = lum(a), lb = lum(b);
  if (la == null || lb == null) return null;
  return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05);
}
// The pairs that fall below their minimum with `effective` (token -> color), as
// { fg, bg, min, label, ratio }. A pair with a color that is not plain is skipped.
function brandingWarnings(effective, pairs){
  const out = [];
  for (const [fg, bg, min, label] of pairs){
    const ratio = contrastRatio(effective[fg], effective[bg]);
    if (ratio != null && ratio < min) out.push({ fg, bg, min, label, ratio });
  }
  return out;
}
// Accent colors for each theme from one brand color: lightened on dark panels, darkened on light
// ones, in 2% steps until it reads at 4.5:1 on every surface accent text sits on (the panel, the
// selected segment and the selected row), with black or white text on it, whichever contrasts
// more. High contrast is left alone unless withContrast. defaults: theme -> token -> color.
function deriveAccent(hex, defaults, withContrast){
  const base = brandHex(hex), out = {};
  if (!base) return out;
  const mix = (a, b, t) => "#" + [1, 3, 5].map(i => {
    const x = parseInt(a.slice(i, i + 2), 16), y = parseInt(b.slice(i, i + 2), 16);
    return Math.round(x + (y - x) * t).toString(16).padStart(2, "0");
  }).join("");
  for (const theme of ["dark", "light", "slate", "contrast"]){
    if (theme === "contrast" && !withContrast) continue;
    const set = (defaults || {})[theme] || {}, panel = brandHex(set.panel);
    if (!panel) continue;
    const surfaces = [panel, brandHex(set["seg-on-bg"]), brandHex(set.active)].filter(Boolean);
    const worst = c => Math.min(...surfaces.map(s => contrastRatio(c, s)));
    const toward = contrastRatio(panel, "#ffffff") > contrastRatio(panel, "#000000") ? "#ffffff" : "#000000";
    let acc = base;
    for (let step = 1; step <= 50 && worst(acc) < 4.5; step++) acc = mix(base, toward, step * 0.02);
    const onAcc = contrastRatio("#000000", acc) >= contrastRatio("#ffffff", acc) ? "#000000" : "#ffffff";
    out[theme] = { acc, "on-acc": onAcc };
  }
  return out;
}
// The stylesheet for color overrides, built like the server's /public/branding.css: one rule per
// theme, html[data-theme="…"]{--token:#rrggbb;…}, from allow-listed themes and tokens and #rrggbb
// values only, in a stable order.
function brandCss(colors, tokens){
  const allowed = new Set((tokens || []).filter(t => /^[a-z0-9-]+$/.test(t)));
  let out = "";
  for (const theme of Object.keys(colors || {}).sort()){
    if (!["dark", "light", "slate", "contrast"].includes(theme)) continue;
    const set = colors[theme] || {};
    const decls = Object.keys(set).sort()
      .filter(k => allowed.has(k) && /^#[0-9a-fA-F]{6}$/.test(String(set[k])))
      .map(k => "--" + k + ":" + String(set[k]).toLowerCase());
    if (decls.length) out += "html[data-theme=\"" + theme + "\"]{" + decls.join(";") + "}\n";
  }
  return out;
}
// The `colors` of PUT /settings/branding that turns the saved overrides into the pending ones:
// new and changed tokens with their value, removed ones as null, a theme left with none as null.
function brandColorPatch(saved, pending){
  const out = {};
  for (const theme of ["dark", "light", "slate", "contrast"]){
    const s = (saved || {})[theme] || {}, p = (pending || {})[theme] || {};
    if (!Object.keys(p).length){ if (Object.keys(s).length) out[theme] = null; continue; }
    const t = {};
    for (const k of Object.keys(p)) if (p[k] !== s[k]) t[k] = p[k];
    for (const k of Object.keys(s)) if (!(k in p)) t[k] = null;
    if (Object.keys(t).length) out[theme] = t;
  }
  return out;
}
// Shows an organization's name and logo in place of the product's: sidebar, sign-in card, tab
// title and, when chosen, the tab icon. b = { name, showName, logoSrc, faviconSrc }, or null for
// the product's own. The name goes in as text, never as HTML. A logo that fails to load falls
// back to the mark and the name.
function applyBrandIdentity(b, doc){
  const name = (b && b.name) || "Foundry PDM";
  const logo = (b && b.logoSrc) || "";
  const showName = !logo || b.showName !== false;
  const names = [...doc.querySelectorAll("[data-brand-name]")];
  for (const el of names){ el.textContent = name; el.title = name; el.hidden = !showName; }
  for (const el of doc.querySelectorAll("[data-brand-mark]")){
    el.textContent = "";
    el.classList.toggle("has-logo", Boolean(logo));
    el.classList.toggle("logo-only", Boolean(logo) && !showName);
    if (!logo){ el.textContent = "⬢"; continue; }
    const img = doc.createElement("img");
    img.className = "brand-logo";
    img.alt = showName ? "" : name;
    img.onerror = () => {
      if (img.parentNode !== el) return;   // already replaced by a newer logo
      el.textContent = "⬢"; el.classList.toggle("has-logo", false); el.classList.toggle("logo-only", false);
      for (const n of names) n.hidden = false;
    };
    img.src = logo;
    el.appendChild(img);
  }
  doc.title = name + " — Workspace";
  const fav = doc.getElementById("favicon");
  if (fav){
    if (!fav.dataset.productHref) fav.dataset.productHref = fav.getAttribute("href");
    fav.setAttribute("href", (b && b.faviconSrc) || fav.dataset.productHref);
  }
}
// The signed-in organization's colors as a <style> after style.css; the sign-in organization's
// #brand-css is switched off, since the signed-in one always wins. Nothing with ?nobrand.
function applyBrandColors(colors, tokens, doc, search){
  const link = doc.getElementById("brand-css");
  if (link) link.disabled = true;
  let el = doc.getElementById("org-brand");
  if (brandOff(search)){ if (el) el.remove(); return; }
  if (!el){ el = doc.createElement("style"); el.id = "org-brand"; doc.head.appendChild(el); }
  el.textContent = brandCss(colors, tokens);
}
// Before sign-in: the sign-in organization's name and logo (its colors come from #brand-css).
function loadPublicBranding(){
  api("GET", "/public/branding").then(b => {
    if (BRAND_ORG || !b) return;
    applyBrandIdentity({ name: b.display_name, showName: b.show_name_with_logo !== false,
      logoSrc: b.logo_url, faviconSrc: b.favicon_url }, document);
  }).catch(() => {});
}
// After sign-in (and after each branding change): the user's organization's branding. A server
// without branding keeps the product's.
async function loadOrgBranding(view){
  if (!view){
    try { view = await api("GET", "/settings/branding"); }
    catch(e){
      // Signed in, but the organization's branding could not be read: show the product's own,
      // not the sign-in organization's, which may be another organization's.
      BRAND_ORG = true;
      applyBrandIdentity(null, document);
      const link = document.getElementById("brand-css");
      if (link) link.disabled = true;
      return null;
    }
  }
  BRAND_ORG = true;
  const logoSrc = view.logo ? await thumbUrl(view.logo.url) : null;
  applyBrandIdentity({ name: view.display_name, showName: view.show_name_with_logo !== false,
    logoSrc, faviconSrc: view.favicon_from_logo ? logoSrc : null }, document);
  applyBrandColors(view.colors, view.tokens, document);
  if (brandOff() && !loadOrgBranding.told){
    loadOrgBranding.told = true;
    toast("Organization colors are off for this visit. Remove ?nobrand from the address to turn them back on.", "ok");
  }
  return view;
}
// Each token's color in `theme` with `overrides` (token -> color) applied, as the browser computes
// it: style.css holds the defaults, so they are read back, not copied here. Branding rules match
// <html> only, so this probe always starts from the defaults.
function themeColors(theme, tokens, overrides, doc){
  const probe = doc.createElement("div");
  probe.setAttribute("data-theme", theme);
  probe.hidden = true;
  for (const [k, val] of Object.entries(overrides || {})) probe.style.setProperty("--" + k, val);
  doc.body.appendChild(probe);
  const cs = getComputedStyle(probe), out = {};
  for (const t of tokens || []){ const hex = brandHex(cs.getPropertyValue("--" + t)); if (hex) out[t] = hex; }
  probe.remove();
  return out;
}
// Canvas size for a logo that is redrawn: about 160 px tall, at most 2048 px wide and at least 16 px
// each way; an image without a size of its own (some SVGs) is drawn 160 px square.
function logoCanvasSize(w, h){
  if (!(w > 0 && h > 0)) return { w: 160, h: 160 };
  let ch = 160, cw = Math.round(w * ch / h);
  if (cw > 2048){ cw = 2048; ch = Math.max(16, Math.round(h * cw / w)); }
  return { w: Math.max(16, cw), h: ch };
}
// The file to upload as the logo. PNG and WebP go as they are when the server takes them (at
// most 256 KB and 2048 px, at least 16 px); SVG, and anything larger, is redrawn as a PNG about
// 160 px tall that keeps its transparency. An SVG is only ever loaded as an image, so any
// script in it never runs.
async function prepareLogo(file){
  const svg = file.type === "image/svg+xml" || /\.svg$/i.test(file.name || "");
  if (!svg && file.type !== "image/png" && file.type !== "image/webp")
    throw new Error("choose a PNG, WebP or SVG file.");
  const url = URL.createObjectURL(file);
  try {
    const img = await new Promise((resolve, reject) => {
      const i = new Image();
      i.onload = () => resolve(i);
      i.onerror = () => reject(new Error("that file could not be read as an image."));
      i.src = url;
    });
    const w = img.naturalWidth, h = img.naturalHeight;
    if (!svg && (w < 16 || h < 16)) throw new Error("the image is " + w + " × " + h + " px. It must be at least 16 px wide and 16 px tall.");
    if (!svg && file.size <= 256 * 1024 && w <= 2048 && h <= 2048) return file;
    const size = logoCanvasSize(w, h);
    const canvas = document.createElement("canvas");
    canvas.width = size.w; canvas.height = size.h;
    canvas.getContext("2d").drawImage(img, 0, 0, size.w, size.h);
    const blob = await new Promise(resolve => canvas.toBlob(resolve, "image/png"));
    if (!blob) throw new Error("that image could not be converted to PNG.");
    if (blob.size > 256 * 1024) throw new Error("the converted logo is larger than 256 KB. Try a simpler image.");
    return blob;
  } finally { URL.revokeObjectURL(url); }
}

// Settings, Branding (admins only): mounted under the page head by viewSettings. Unsaved edits are
// kept in BRAND_EDIT, so a re-render of Settings (the theme picker, Refresh, another card's save)
// does not lose them.
let BRAND_EDIT = null;
async function mountBrandingCard(v, focusHead){
  const head = v.querySelector(".head");
  if (!head) return;
  const sec = document.createElement("section");
  sec.setAttribute("aria-labelledby", "brand-sec-h");
  sec.innerHTML = "<h2 class='sec' id='brand-sec-h' tabindex='-1'>Branding</h2><div class='card' id='brand-card'><p class='dim'>Loading branding…</p></div>";
  head.after(sec);
  if (focusHead) sec.querySelector("#brand-sec-h").focus();
  const card = sec.querySelector("#brand-card");
  let view;
  try { view = await api("GET", "/settings/branding"); }
  catch(e){
    if (!card.isConnected) return;
    if (e.status === 404){
      card.innerHTML = "<p class='dim'>This server does not support branding yet. Update the server to set a name, logo and colors here.</p>";
      return;
    }
    card.innerHTML = "<p class='errtext' role='alert'>Could not load the branding settings: " + esc(e.message) + "</p>" +
      "<button type='button' id='brand-retry'>Retry</button>";
    card.querySelector("#brand-retry").onclick = () => { sec.remove(); mountBrandingCard(v, true); };
    return;
  }
  if (!card.isConnected) return;
  renderBrandEditor(card, brandEditState(view));
}
// The editor's state for `view`. A draft from before a re-render is kept: typed name and logo
// options always, pending colors when they were made against the same saved colors.
function brandEditState(view){
  const prev = BRAND_EDIT;
  const st = { view, theme: currentTheme(), colors: brandCopy(view.colors), defaults: {},
    allOpen: false, accentHc: false, draft: {} };
  if (prev){
    st.draft = prev.draft;
    if (JSON.stringify(prev.view.colors || {}) === JSON.stringify(view.colors || {}))
      Object.assign(st, { theme: prev.theme, colors: prev.colors, allOpen: prev.allOpen, accentHc: prev.accentHc });
  }
  if (!BRAND_THEMES.some(([id]) => id === st.theme)) st.theme = "dark";
  for (const [t] of BRAND_THEMES) st.defaults[t] = themeColors(t, view.tokens, null, document);
  BRAND_EDIT = st;
  return st;
}
function brandCopy(colors){
  const out = {};
  for (const [t, m] of Object.entries(colors || {})) out[t] = { ...m };
  return out;
}
function renderBrandEditor(card, st){
  const b = st.view, logo = b.logo, d = st.draft;
  const showName = "show" in d ? d.show : b.show_name_with_logo !== false;
  const favicon = "fav" in d ? d.fav : Boolean(b.favicon_from_logo);
  card.innerHTML =
    "<p class='dim'>Shown to everyone in this organization: in the sidebar, on the sign-in page and in the browser tab.</p>" +
    "<p class='dim'>" + (b.signin_org
      ? "Sign-in page: shows this branding. Anyone who can reach this server sees the name and logo there."
      : "Sign-in page: shows the default name and colors. On a server with several organizations, the server setting PDM_SIGNIN_ORG chooses which one it shows.") + "</p>" +
    "<h3 class='brand-h'>Name</h3>" +
    "<div class='modal-field'><label for='brand-name'>Display name</label>" +
    "<input id='brand-name' maxlength='60' placeholder='Foundry PDM' value='" + esc("name" in d ? d.name : (b.display_name || "")) + "' aria-describedby='brand-name-hint brand-name-err'>" +
    "<p class='dim' id='brand-name-hint'>Replaces the product name in the sidebar, on the sign-in page and in the browser tab. Up to 60 characters. When it is empty, the portal shows Foundry PDM.</p>" +
    "<p class='errtext' id='brand-name-err' role='alert'></p></div>" +
    "<div class='row'><button type='button' id='brand-name-save'>Save name</button><span class='dim' id='brand-name-status' role='status'></span></div>" +
    "<h3 class='brand-h'>Logo</h3>" +
    "<div class='brand-tiles'>" + BRAND_THEMES.map(([t, label]) =>
      "<div class='brand-tile' data-theme='" + t + "'>" + (logo
        ? "<img class='brand-logo' data-brand-tile alt='Logo on the " + esc(label) + " theme'>"
        : "<span class='muted'>" + esc(label) + ": no logo, the mark and name are shown</span>") + "</div>").join("") + "</div>" +
    "<p class='dim'>" + (logo ? esc(logo.width + " × " + logo.height + " px, " + (logo.mime === "image/webp" ? "WebP" : "PNG") + ", " + bytes(logo.bytes)) + ". " : "") +
    "PNG or WebP up to 256 KB. Your browser converts an SVG to PNG. The logo is shown up to 28 px tall in the sidebar and 40 px on the sign-in page, so upload at least twice that. " +
    "The tiles show it on each theme's panels, with this organization's colors.</p>" +
    "<div class='row'><input type='file' id='brand-file' accept='.png,.webp,.svg,image/png,image/webp,image/svg+xml' hidden>" +
    "<button type='button' id='brand-upload'>" + (logo ? "Replace logo…" : "Upload logo…") + "</button>" +
    (logo ? "<button type='button' class='danger' id='brand-logo-remove'>Remove logo</button>" : "") +
    "<span class='dim' id='brand-logo-status' role='status'></span></div>" +
    "<p class='errtext' id='brand-logo-err' role='alert'></p>" +
    "<div class='row'><label><input type='checkbox' id='brand-showname'" + (showName ? " checked" : "") + "> Show the name next to the logo</label></div>" +
    "<div class='row'><label><input type='checkbox' id='brand-favicon'" + (favicon ? " checked" : "") + "> Use the logo as the browser tab icon</label></div>" +
    "<div class='row'><button type='button' id='brand-opts-save'>Save logo options</button><span class='dim' id='brand-opts-status' role='status'></span></div>" +
    "<p class='errtext' id='brand-opts-err' role='alert'></p>" +
    "<h3 class='brand-h'>Colors</h3><div id='brand-colors'></div>" +
    "<h3 class='brand-h'>Reset</h3>" +
    "<div class='row'><button type='button' class='danger' id='brand-reset'>Reset all branding</button></div>" +
    "<p class='dim'>Removes the name, the logo and the color overrides of every theme. If the colors ever make the workspace hard to read, " +
    "add <span class='mono brand-nowrap'>?nobrand</span> to the address, before the #, to turn them off for that visit.</p>";
  if (logo) thumbUrl(logo.url).then(u => { if (u) card.querySelectorAll("[data-brand-tile]").forEach(img => { img.src = u; }); });

  const input = card.querySelector("#brand-name");
  input.oninput = () => { d.name = input.value; };
  card.querySelector("#brand-showname").onchange = e => { d.show = e.target.checked; };
  card.querySelector("#brand-favicon").onchange = e => { d.fav = e.target.checked; };
  // Saves one part of the settings: busy, then "Saved." or the error under the part.
  const saveButton = (id, label, statusId, errId, body, done) => {
    const btn = card.querySelector(id);
    btn.onclick = async () => {
      if (btn.disabled) return;
      const status = card.querySelector(statusId), err = card.querySelector(errId);
      status.textContent = ""; err.textContent = "";
      btn.disabled = true; btn.textContent = "Saving…";
      try {
        st.view = await api("PUT", "/settings/branding", body());
        done();
        await loadOrgBranding(st.view);
        status.textContent = "Saved.";
      } catch(e){ err.textContent = "Could not save: " + e.message; }
      finally { btn.disabled = false; btn.textContent = label; }
    };
  };
  saveButton("#brand-name-save", "Save name", "#brand-name-status", "#brand-name-err",
    () => ({ display_name: input.value.trim() || null }), () => { delete d.name; });
  saveButton("#brand-opts-save", "Save logo options", "#brand-opts-status", "#brand-opts-err",
    () => ({ show_name_with_logo: card.querySelector("#brand-showname").checked,
      favicon_from_logo: card.querySelector("#brand-favicon").checked }),
    () => { delete d.show; delete d.fav; });

  const file = card.querySelector("#brand-file"), up = card.querySelector("#brand-upload");
  up.onclick = () => { if (!up.disabled) file.click(); };
  file.onchange = async () => {
    const f = file.files && file.files[0];
    file.value = "";
    if (!f || up.disabled) return;
    const err = card.querySelector("#brand-logo-err"), label = up.textContent;
    err.textContent = "";
    up.disabled = true; up.textContent = "Uploading…";
    try {
      const blob = await prepareLogo(f);
      st.view = await api("PUT", "/settings/branding/logo", undefined, blob);
      await loadOrgBranding(st.view);
      if (!card.isConnected) return;
      renderBrandEditor(card, st);
      card.querySelector("#brand-logo-status").textContent = "Logo saved.";
      card.querySelector("#brand-upload").focus();
    } catch(e){
      err.textContent = "Could not upload the logo: " + e.message;
      up.disabled = false; up.textContent = label; up.focus();
    }
  };
  const rm = card.querySelector("#brand-logo-remove");
  if (rm) rm.onclick = async () => {
    const view = await openModal("Remove the logo?", [], { label:"Remove logo", busyLabel:"Removing…", danger:true,
      onSubmit: () => api("DELETE", "/settings/branding/logo") },
      "<p>The sidebar and the sign-in page go back to the mark and the name. To undo, upload the logo again.</p>");
    if (!view) return;
    st.view = view;
    await loadOrgBranding(view);
    if (!card.isConnected) return;
    renderBrandEditor(card, st);
    card.querySelector("#brand-logo-status").textContent = "Logo removed.";
    card.querySelector("#brand-upload").focus();
  };
  card.querySelector("#brand-reset").onclick = async () => {
    const view = await openModal("Reset all branding?", [], { label:"Reset branding", busyLabel:"Resetting…", danger:true,
      onSubmit: () => api("DELETE", "/settings/branding") },
      "<p>The display name, the logo and the color overrides of all four themes are removed for everyone in this organization.</p>");
    if (!view) return;
    st.view = view; st.colors = {}; st.draft = {};
    await loadOrgBranding(view);
    if (!card.isConnected) return;
    renderBrandEditor(card, st);
    card.querySelector("#brand-reset").focus();
  };
  renderBrandColors(card, st);
}
function brandEffective(st, theme){
  return themeColors(theme, st.view.tokens, st.colors[theme], document);
}
function brandDirty(st){
  return Object.keys(brandColorPatch(st.view.colors, st.colors)).length > 0;
}
// CSS that previews the pending colors: on the sample and logo tiles of every theme, and, with
// pageToo, on the page itself. The page rules match only while the Branding card is on the page
// (:has), so leaving Settings ends the preview, and their specificity beats the saved colors'
// rules whatever the order. An override being removed shows what the token falls back to.
// eff: theme -> token -> color with the pending overrides applied.
function brandPreviewCss(saved, pending, eff, tokens, pageToo){
  let css = "";
  for (const t of ["dark", "light", "slate", "contrast"]){
    const pend = (pending || {})[t] || {}, set = { ...pend };
    for (const k of Object.keys((saved || {})[t] || {}))
      if (!(k in pend) && eff && eff[t] && eff[t][k]) set[k] = eff[t][k];
    const rule = brandCss({ [t]: set }, tokens);
    if (!rule) continue;
    const body = rule.slice(rule.indexOf("{"));
    css += ".brand-sample[data-theme=\"" + t + "\"], .brand-tile[data-theme=\"" + t + "\"]" + body;
    if (pageToo) css += "html[data-theme=\"" + t + "\"]:has(#brand-card)" + body;
  }
  return css;
}
function brandPreview(st){
  const eff = {};
  for (const [t] of BRAND_THEMES) eff[t] = brandEffective(st, t);
  const css = brandPreviewCss(st.view.colors, st.colors, eff, st.view.tokens, !brandOff());
  let el = $("brand-preview");
  if (!css){ if (el) el.remove(); return; }
  if (!el){ el = document.createElement("style"); el.id = "brand-preview"; document.head.appendChild(el); }
  el.textContent = css;
}
function renderBrandColors(card, st){
  const box = card.querySelector("#brand-colors");
  if (!box) return;
  const t = st.theme, tokens = st.view.tokens || [], pend = st.colors[t] || {};
  const label = (BRAND_THEMES.find(([id]) => id === t) || [t, t])[1];
  const eff = brandEffective(st, t), defs = st.defaults[t] || {};
  box.innerHTML =
    "<p class='dim'>Each theme keeps its own colors, high contrast included. As you choose, the portal lists text that falls below WCAG AA. You can still save.</p>" +
    "<div class='row'><span class='dim' id='brand-theme-l'>Theme</span><div class='seg' role='group' aria-labelledby='brand-theme-l'>" +
    BRAND_THEMES.map(([id, name]) => "<button type='button' data-brand-theme='" + id + "' aria-pressed='" + (id === t) + "'" +
      (id === t ? " class='on'" : "") + ">" + esc(name) + "</button>").join("") + "</div></div>" +
    "<div class='row'><label for='brand-accent'>Brand accent</label>" +
    "<input type='color' class='brand-color' id='brand-accent' value='" + esc(eff.acc || "#000000") + "'>" +
    "<label><input type='checkbox' id='brand-accent-hc'" + (st.accentHc ? " checked" : "") + "> Include high contrast</label>" +
    "<button type='button' id='brand-accent-apply'>Apply to all themes</button></div>" +
    "<p class='dim'>Sets each theme's accent from one color, lightened or darkened until it reads at 4.5:1 on that theme's panels, with black or white text on it. Save colors to keep it.</p>" +
    "<div class='brand-samples' aria-hidden='true'>" + BRAND_THEMES.map(([id, name]) =>
      "<div class='brand-sample' data-theme='" + id + "'><strong>" + esc(name) + "</strong>" +
      "<span>Body text</span><span class='muted'>Muted text</span><span class='brand-s-acc'>Link text</span>" +
      "<span><span class='brand-s-fill'>Selected</span> <span class='brand-s-btn'>Primary</span></span>" +
      "<span><span class='brand-s-ok'>Released</span> · <span class='brand-s-warn'>Check</span> · <span class='brand-s-err'>Failed</span></span></div>").join("") +
    "</div>" +
    "<div id='brand-warn' role='status'></div>" +
    "<details id='brand-all'" + (st.allOpen ? " open" : "") + "><summary>All colors: " + esc(label) + "</summary>" +
    "<div class='brand-table-wrap'><table><thead><tr><th>Color</th><th>Default</th><th>This organization</th><th></th></tr></thead><tbody>" +
    tokens.map(k => {
      const changed = k in pend, name = BRAND_TOKEN_LABELS[k] || k;
      return "<tr data-brand-token='" + esc(k) + "'><td><label for='bc-" + esc(k) + "'>" + esc(name) + "</label> <span class='dim mono'>--" + esc(k) + "</span></td>" +
        "<td class='mono'>" + esc(defs[k] || "—") + "</td>" +
        "<td><input type='color' class='brand-color' id='bc-" + esc(k) + "' value='" + esc(eff[k] || "#000000") + "'> <span class='mono' data-brand-value>" + (changed ? esc(pend[k]) : "") + "</span></td>" +
        "<td><span class='brand-changed' data-brand-changed" + (changed ? "" : " hidden") + ">Changed</span> " +
        "<button type='button' class='small' data-brand-token-reset='" + esc(k) + "'" + (changed ? "" : " disabled") +
        " aria-label='Reset " + esc(name) + " to default'>Reset</button></td></tr>";
    }).join("") +
    "</tbody></table></div></details>" +
    "<div class='row'><button type='button' id='brand-colors-save'>Save colors</button>" +
    "<button type='button' id='brand-colors-discard'>Discard changes</button>" +
    "<button type='button' id='brand-theme-reset'>Reset " + esc(label) + " to defaults</button>" +
    "<span class='dim' id='brand-colors-status' role='status'>" + (brandDirty(st) ? "Unsaved changes" : "") + "</span></div>" +
    "<p class='errtext' id='brand-colors-err' role='alert'></p>";
  const again = focusId => { renderBrandColors(card, st); const el = card.querySelector(focusId); if (el) el.focus(); };
  box.querySelectorAll("[data-brand-theme]").forEach(b => b.onclick = () => {
    st.theme = b.dataset.brandTheme; again("[data-brand-theme='" + st.theme + "']");
  });
  box.querySelector("#brand-all").ontoggle = e => { st.allOpen = e.target.open; };
  box.querySelector("#brand-accent-hc").onchange = e => { st.accentHc = e.target.checked; };
  box.querySelector("#brand-accent-apply").onclick = () => {
    // Measured on each theme's panel as this organization has it, pending changes included.
    const panels = {};
    for (const [id] of BRAND_THEMES) panels[id] = brandEffective(st, id);
    const derived = deriveAccent(box.querySelector("#brand-accent").value, panels, st.accentHc);
    for (const [theme, set] of Object.entries(derived)) st.colors[theme] = { ...(st.colors[theme] || {}), ...set };
    again("#brand-accent-apply");
  };
  box.querySelectorAll("tr[data-brand-token]").forEach(tr => {
    const k = tr.dataset.brandToken, inp = tr.querySelector("input[type=color]");
    inp.oninput = () => {
      st.colors[t] = st.colors[t] || {};
      st.colors[t][k] = inp.value.toLowerCase();
      tr.querySelector("[data-brand-value]").textContent = st.colors[t][k];
      tr.querySelector("[data-brand-changed]").hidden = false;
      tr.querySelector("[data-brand-token-reset]").disabled = false;
      box.querySelector("#brand-colors-status").textContent = brandDirty(st) ? "Unsaved changes" : "";
      brandPreview(st);
    };
    inp.onchange = () => refreshBrandWarnings(card, st);
    tr.querySelector("[data-brand-token-reset]").onclick = () => {
      if (st.colors[t]) delete st.colors[t][k];
      st.allOpen = true;
      again("#bc-" + k);
    };
  });
  box.querySelector("#brand-colors-discard").onclick = () => { st.colors = brandCopy(st.view.colors); again("#brand-colors-discard"); };
  box.querySelector("#brand-theme-reset").onclick = () => { delete st.colors[t]; again("#brand-theme-reset"); };
  box.querySelector("#brand-colors-save").onclick = () => saveBrandColors(card, st);
  refreshBrandWarnings(card, st);
  brandPreview(st);
}
// Contrast warnings for the theme being edited (with a fix for text on fills) and a count for the
// others. They never stop a save.
function refreshBrandWarnings(card, st){
  const box = card.querySelector("#brand-warn");
  if (!box) return;
  const all = BRAND_THEMES.map(([id, name]) => {
    const eff = brandEffective(st, id);
    return { id, name, eff, warn: brandingWarnings(eff, BRAND_PAIRS) };
  });
  const cur = all.find(x => x.id === st.theme);
  const ink = bg => contrastRatio("#000000", bg) >= contrastRatio("#ffffff", bg) ? "#000000" : "#ffffff";
  const others = all.filter(x => x.id !== st.theme && x.warn.length).map(x => x.name + ": " + x.warn.length);
  box.innerHTML = (cur.warn.length
    ? "<p class='brand-warn-h'>Contrast warnings, " + esc(cur.name) + ":</p><ul class='brand-warn'>" + cur.warn.map(w =>
      "<li>" + esc(w.label) + ": " + (Math.floor(w.ratio * 100) / 100).toFixed(2) + ":1, needs " + w.min + ":1" +
      ((w.fg === "on-acc" || w.fg === "primary-fg")
        ? " <button type='button' class='small' data-brand-fix='" + w.fg + "' data-ink='" + ink(cur.eff[w.bg]) + "'>Use " +
          (ink(cur.eff[w.bg]) === "#000000" ? "black" : "white") + " text</button>" : "") + "</li>").join("") + "</ul>"
    : "<p class='dim'>No contrast warnings for " + esc(cur.name) + ".</p>") +
    (others.length ? "<p class='dim'>Other themes with warnings: " + esc(others.join(", ")) + ".</p>" : "");
  box.querySelectorAll("[data-brand-fix]").forEach(b => b.onclick = () => {
    st.colors[st.theme] = { ...(st.colors[st.theme] || {}), [b.dataset.brandFix]: b.dataset.ink };
    renderBrandColors(card, st);
    const save = card.querySelector("#brand-colors-save"); if (save) save.focus();
  });
}
// Saves the pending colors. With contrast warnings it asks first (it never refuses). While the
// request runs the colors editor is inert, so nothing can be changed or sent twice.
async function saveBrandColors(card, st){
  const box = card.querySelector("#brand-colors");
  if (!box || st.saving) return;
  const patch = brandColorPatch(st.view.colors, st.colors);
  if (!Object.keys(patch).length){ card.querySelector("#brand-colors-status").textContent = "No changes to save."; return; }
  card.querySelector("#brand-colors-err").textContent = "";
  const warned = BRAND_THEMES.map(([id, name]) => [name, brandingWarnings(brandEffective(st, id), BRAND_PAIRS).length])
    .filter(([, n]) => n > 0).map(([name, n]) => name + ": " + n + (n === 1 ? " pair" : " pairs"));
  const send = () => api("PUT", "/settings/branding", { colors: patch });
  let view = null;
  if (warned.length){
    view = await openModal("Save colors with contrast warnings?", [], { label:"Save colors anyway", busyLabel:"Saving…", onSubmit: send },
      "<p>Some text falls below WCAG AA (" + esc(warned.join(", ")) + "), so people may find it hard to read. You can change the colors again at any time.</p>");
    if (!view) return;
  } else {
    const btn = card.querySelector("#brand-colors-save");
    st.saving = true; box.inert = true; btn.textContent = "Saving…";
    try { view = await send(); }
    catch(e){
      box.inert = false; btn.textContent = "Save colors";
      const err = card.querySelector("#brand-colors-err");
      if (err) err.textContent = "Could not save the colors: " + e.message;
      return;
    } finally { st.saving = false; }
  }
  st.view = view; st.colors = brandCopy(view.colors);
  applyBrandColors(view.colors, view.tokens, document);
  if (!card.isConnected) return;
  box.inert = false;
  renderBrandColors(card, st);
  card.querySelector("#brand-colors-status").textContent = "Colors saved.";
  card.querySelector("#brand-colors-save").focus();
}

// ── file kinds / badges ──────────────────────────────────────────────────
function kindSvg(id){ return "<svg class='icon sm'><use href='#" + id + "'/></svg>"; }
const CAD_EXTS = ["solidcraft","solvecraft","step","stp","igs","iges","stl","obj","3mf","glb","gltf",
  "ipt","iam","fcstd","3dm","sldprt","sldasm","slddrw","cgr","prt","x_t","f3d","sat",
  "sab","smt","smb","idw","ipj","jt","wrl","dwg"];
const GCODE_EXTS = ["nc","ngc","gcode","post","tap","mpf","clp"];
function kindInfo(mime, filename){
  const n = String(filename || "").toLowerCase(); const m = String(mime || "");
  const ext = n.slice(n.lastIndexOf(".") + 1);
  if (n.endsWith(".dxf") || m.includes("dxf")) return { label:"DXF", cls:"dxf", icon: kindSvg("ic-ftype-dxf") };
  if (n.endsWith(".pdf") || m.includes("pdf")) return { label:"PDF", cls:"pdf", icon: kindSvg("ic-ftype-pdf") };
  if (m.startsWith("image/")) return { label:"Image", cls:"img", icon: kindSvg("ic-image") };
  if (ext === "sc" || ext === "solidcraft" || ext === "solvecraft")
    return { label:"SC", cls:"cad", icon: kindSvg("ic-ftype-cad") };
  if (ext === "onshape-bundle")
    return { label:"Onshape", cls:"cad", icon: kindSvg("ic-ftype-cad") };
  if (GCODE_EXTS.includes(ext)) return { label:"G-code", cls:"cad", icon: kindSvg("ic-gcode") };
  // CAD files badge with their real format (F3D, STEP, STL, FCSTD, …) so the
  // list shows what each file actually is.
  if (CAD_EXTS.includes(ext)) return { label: ext.toUpperCase().slice(0, 8), cls:"cad", icon: kindSvg("ic-ftype-cad") };
  if (m.startsWith("text/") || ["txt","csv","md"].includes(ext))
    return { label:"Text", cls:"", icon: kindSvg("ic-ftype-txt") };
  if (m === "" || m === "application/octet-stream" || m.includes("solidcraft"))
    return { label:"CAD", cls:"cad", icon: kindSvg("ic-ftype-cad") };
  return { label: ext ? ext.toUpperCase().slice(0,6) : "File", cls:"", icon: kindSvg("ic-file") };
}
function kindBadge(mime, filename){ const k = kindInfo(mime, filename);
  return "<span class='badge " + k.cls + "' title='" + esc((mime || "") + (filename ? " · " + filename : "")) + "'>" +
    k.icon + esc(k.label) + "</span>"; }
// Lifecycle states as a word, a class and, for the two that decide whether a part
// may be used, an icon: a state never depends on its color alone.
const LIFECYCLE = {
  wip:       { label:"WIP",       cls:"wip" },
  in_review: { label:"In review", cls:"in-review" },
  released:  { label:"Released",  cls:"released", icon:"ic-check" },
  release:   { label:"Released",  cls:"released", icon:"ic-check" },
  obsolete:  { label:"Obsolete",  cls:"obsolete", icon:"ic-ban" },
  draft:     { label:"Draft",     cls:"draft" },
};
function ownEntry(map, key){ return Object.prototype.hasOwnProperty.call(map, key) ? map[key] : null; }
function humanize(code){ const s = String(code ?? "").replace(/[._]+/g, " ").replace(/\s+/g, " ").trim();
  return s ? s[0].toUpperCase() + s.slice(1) : ""; }
function lifecycleLabel(s){ const k = String(s || "wip"); const st = ownEntry(LIFECYCLE, k);
  return st ? st.label : humanize(k); }
function statusBadge(label, cls, icon){
  return "<span class='state " + cls + "'>" +
    (icon ? "<svg class='icon' aria-hidden='true'><use href='#" + icon + "'/></svg>" : "") +
    esc(label) + "</span>"; }
function stateBadge(s){ const k = String(s || "wip"); const st = ownEntry(LIFECYCLE, k);
  return st ? statusBadge(st.label, st.cls, st.icon) : statusBadge(humanize(k), "other"); }
function archBadge(a){ return a ? "<span class='arch'>archived</span>" : ""; }
function revBadge(l){ return l ? "<span class='rev'>" + esc(l) + "</span>" : ""; }
function userAv(u, off){ const nm = (u && (u.display_name || u.email)) || "?";
  const init = nm.split(/\s+/).map(p => p[0] || "").join("").slice(0,2).toUpperCase();
  return "<span class='avatar" + (off ? " off" : "") + "'>" + esc(init) + "</span>"; }
function lockName(lock){ if (!lock) return ""; const u = UMAP[lock.user_id];
  return (u && (u.display_name || u.email)) || ("user " + String(lock.user_id).slice(0,8)); }
function actorName(ev){ const u = UMAP[ev.actor_id];
  return (u && (u.display_name || u.email)) || (ev.actor_name || "system"); }

// ── modal (fields: {id,label,type,options,value,required,placeholder,autocomplete}) ───
// `submit` is the button label, or { label, busyLabel, danger, onSubmit }. Without onSubmit the
// promise resolves with the field values as soon as the form is submitted. With onSubmit(values)
// the dialog stays open while it runs (fields and buttons disabled, button shows busyLabel, a second
// submit does nothing); a thrown error is shown inside the dialog (err.field marks that field) and
// the user can correct and retry; the promise resolves with onSubmit's result (or the values) once
// it succeeds. Cancel, Escape and the close button resolve null. A native modal <dialog> keeps focus
// inside and stacks above any open dialog (`into` is still honoured), and focus returns to the
// control that opened it.
function openModal(title, fields, submit, extraHtml, into){
  const opt = submit && typeof submit === "object" ? submit : { label: submit };
  const label = opt.label || "Save";
  return new Promise(resolve => {
    const opener = document.activeElement;
    const uid = "md" + Math.random().toString(36).slice(2, 8);
    const wrap = document.createElement("dialog"); wrap.className = "modal-backdrop";
    wrap.setAttribute("aria-labelledby", uid + "-t");
    const win = document.createElement("div"); win.className = "modal";
    const head = document.createElement("div"); head.className = "modal-head";
    const ht = document.createElement("h3"); ht.id = uid + "-t"; ht.textContent = title; head.appendChild(ht);
    const x = document.createElement("button"); x.type = "button"; x.className = "modal-x"; x.textContent = "✕";
    x.setAttribute("aria-label", "Close"); x.title = "Close"; head.appendChild(x);
    // A real form: reportValidity() (below) is a form method — a plain div threw and the
    // upload never left the page. onsubmit keeps Enter in a field from navigating away.
    const body = document.createElement("form"); body.className = "modal-body";
    if (extraHtml) body.innerHTML = extraHtml;
    const inputs = {};
    for (const f of fields){
      const div = document.createElement("div"); div.className = "modal-field";
      const lab = document.createElement("label"); lab.textContent = f.label || f.id; div.appendChild(lab);
      let el;
      if (f.type === "select"){ el = document.createElement("select"); }
      else if (f.type === "textarea"){ el = document.createElement("textarea"); el.rows = 4; }
      else { el = document.createElement("input"); el.type = f.type === "password" ? "password" : "text"; }
      el.id = uid + "-" + f.id; lab.htmlFor = el.id;
      if (f.placeholder) el.placeholder = f.placeholder;
      if (f.autocomplete) el.setAttribute("autocomplete", f.autocomplete);
      if (f.required) el.required = true;
      if (f.options) for (const o of f.options){ const op = document.createElement("option");
        const isObj = typeof o === "object" && o !== null;
        op.value = isObj ? o.value : o; op.textContent = isObj ? o.label : o; el.appendChild(op); }
      if (f.value !== undefined) el.value = f.value;
      // A field can react to a change of its own value, for example to fill another field.
      if (f.onChange) el.addEventListener("change", () => f.onChange(el.value, inputs));
      div.appendChild(el); body.appendChild(div); inputs[f.id] = el;
    }
    const err = document.createElement("div"); err.className = "modal-err"; err.id = uid + "-err";
    err.setAttribute("role", "alert"); err.hidden = true; body.appendChild(err);
    const foot = document.createElement("div"); foot.className = "modal-foot";
    const cancel = document.createElement("button"); cancel.type = "button"; cancel.textContent = opt.cancelLabel || "Cancel";
    const ok = document.createElement("button"); ok.type = "button"; ok.textContent = label;
    ok.className = opt.danger ? "danger" : "primary";
    foot.appendChild(cancel); foot.appendChild(ok);
    const values = () => { const v = {}; for (const k in inputs) v[k] = inputs[k].value; return v; };
    const start = JSON.stringify(values());
    let busy = false, gone = false, settled = false;
    const settle = v => { if (!settled){ settled = true; resolve(v); } };
    const teardown = () => {
      if (gone) return; gone = true;
      document.removeEventListener("keydown", onKey);
      // Messages shown while the dialog was open move out to the dialog under it, or the page.
      placeToasts(wrap);
      if (wrap.open && wrap.close) wrap.close();
      wrap.remove();
      if (opener && opener.isConnected && opener.focus) opener.focus();
    };
    const finish = v => { teardown(); settle(v); };
    // While a request runs the dialog stays; if the browser closes it anyway, the result is still
    // delivered (an error as a message) when the request ends.
    const dismiss = () => { if (busy) teardown(); else finish(null); };
    const onKey = e => { if (e.key === "Escape" && !busy && document.querySelector(".modal-backdrop:last-of-type") === wrap) finish(null); };
    cancel.onclick = dismiss;
    x.onclick = dismiss;
    // Escape while a request runs does nothing. The browser can still close a dialog without asking
    // (a second Escape while busy, or one Escape that also closes a dialog opened on top of it, such
    // as the sign-in after a session ended): unless this code closed it, it opens again.
    // One Escape closes one dialog: the browser sends it to every dialog opened without a click
    // (the sign-in over a busy delete), and only the first one takes it.
    wrap.addEventListener("cancel", e => {
      e.preventDefault();
      if (busy || openModal.escTaken) return;
      openModal.escTaken = true; setTimeout(() => { openModal.escTaken = false; }, 0);
      dismiss();
    });
    wrap.addEventListener("close", () => {
      if (gone) return;
      if (wrap.isConnected && typeof wrap.showModal === "function"){
        try { wrap.showModal(); placeToasts(); return; } catch(e){}
      }
      dismiss();
    });
    // A click beside the dialog closes it only while nothing has been typed (not on its scrollbar).
    wrap.onmousedown = e => {
      if (e.target !== wrap || busy || JSON.stringify(values()) !== start) return;
      if (wrap.clientWidth && (e.offsetX >= wrap.clientWidth || e.offsetY >= wrap.clientHeight)) return;
      finish(null);
    };
    const setBusy = on => {
      busy = on;
      for (const k in inputs) inputs[k].disabled = on;
      ok.disabled = cancel.disabled = x.disabled = on;
      ok.textContent = on ? (opt.busyLabel || "Working…") : label;
      wrap.setAttribute("aria-busy", on ? "true" : "false");
    };
    const showErr = (msg, field) => {
      msg = String(msg || "This did not finish. Try again.");
      err.textContent = msg.charAt(0).toUpperCase() + msg.slice(1); err.hidden = false;
      for (const k in inputs){ inputs[k].removeAttribute("aria-invalid"); inputs[k].removeAttribute("aria-describedby"); }
      const el = field && inputs[field];
      if (el){ el.setAttribute("aria-invalid", "true"); el.setAttribute("aria-describedby", err.id); }
      const to = el || body.querySelector("input,select,textarea") || ok;
      if (to && to.focus) to.focus();
    };
    const submitForm = async () => {
      if (busy || gone) return;
      if (!body.reportValidity()) return;
      const v = values();
      if (!opt.onSubmit) return finish(v);
      err.hidden = true;
      setBusy(true);
      try {
        const r = await opt.onSubmit(v);
        busy = false;
        finish(r === undefined || r === null ? v : r);   // null is not a cancel
      } catch(e){
        busy = false;
        if (gone){ settle(null); toast("Could not finish “" + title.replace(/\?$/, "") + "”: " + e.message, "err"); return; }
        setBusy(false);
        showErr(e.message, e.field);
      }
    };
    body.onsubmit = e => { e.preventDefault(); submitForm(); };
    const implicitSubmit = document.createElement("button");
    implicitSubmit.type = "submit"; implicitSubmit.hidden = true;
    body.appendChild(implicitSubmit);
    ok.onclick = submitForm;
    win.appendChild(head); win.appendChild(body); win.appendChild(foot);
    wrap.appendChild(win); (into || document.body).appendChild(wrap);
    if (typeof wrap.showModal === "function") wrap.showModal();
    else { wrap.setAttribute("open", ""); document.addEventListener("keydown", onKey); }
    const first = body.querySelector("input,select,textarea") || cancel; if (first) first.focus();
  });
}

// ── auth ─────────────────────────────────────────────────────────────────
function authBusy(on, label){ if (!$("signin")) return; AUTH_BUSY = on;
  $("signin").disabled = on;
  const c = $("connect"); c.disabled = on;
  c.textContent = on ? (label || "Connecting…") : "Connect"; }

async function connectFromToken(){
  const typed = $("token").value.trim();
  if (typed) TOKEN = typed;
  if (!TOKEN){ toast("Sign in, or enter an API token", "err"); return; }
  const silent = !typed && !!localStorage.getItem("pdm_token");
  if (silent) authBusy(true, "Connecting…");
  try {
    ME = await api("GET", "/me");
    localStorage.setItem("pdm_token", TOKEN);
    enterWorkspace();
    deviceSignInFromAddress();
  } catch(e){
    authBusy(false);
    if (silent){ TOKEN = ""; localStorage.removeItem("pdm_token");
      $("login-view").classList.remove("hidden");
      toast(e.status === 401 ? "Your session expired. Sign in again."
        : "Your saved session did not work: " + e.message + ". Sign in again.", "err", 6000); }
    else toast("Could not connect: " + e.message, "err");
  }
}

async function signin(){
  const email = $("login_email").value.trim(), pw = $("login_password").value;
  const org = $("login_org").value.trim();
  if (!email || !pw){ toast("Enter your email and password", "err"); return; }
  authBusy(true, "Signing in…");
  try {
    const r = await fetch("/auth/login", { method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ username: email, password: pw, ...(org ? { org } : {}) }) });
    const d = await r.json().catch(()=>({}));
    if (!r.ok){
      if (signinNeedsOrg(r.status, d, org)){ authBusy(false); showOrgField(); return; }
      throw new Error(r.status === 401 ? (org ? "the email, password or organization is not right" : "the email or password is not right") :
        (d.error && d.error.message) || ("HTTP " + r.status));
    }
    TOKEN = d.token; localStorage.setItem("pdm_token", TOKEN);
    $("login_password").value = "";
    ME = { org_id: d.org && d.org.id, user: d.user, scopes: "full", password_min_length: d.password_min_length };
    enterWorkspace();
    deviceSignInFromAddress();
  } catch(e){ authBusy(false); toast("Sign in failed: " + e.message, "err"); }
}

// ── first-run setup ───────────────────────────────────────────────────────
// A server with no accounts yet shows a setup page instead of sign-in (card:64): it makes the
// organization, the first admin (you) and an optional first project, then signs you in. Once
// an account exists the server closes it — GET /setup/status says so — and this never shows.
async function setupStatusCheck(){
  try { return await api("GET", "/setup/status"); }
  catch(e){ return null; }
}

function showSetupView(d){
  $("login-view").classList.add("hidden");
  $("setup-view").classList.remove("hidden");
  const min = (d && d.password_min_length) || 4;
  $("setup_password_label").textContent = "Password (at least " + min + " characters)";
  $("setup_code_f").hidden = !(d && d.code_required);
  $("setup_org").focus();
}

function setupShowError(msg){
  const b = $("setup-msg");
  b.textContent = msg;
  b.hidden = false;
}

async function setupSubmit(){
  const body = {
    org: $("setup_org").value.trim(),
    name: $("setup_name").value.trim(),
    email: $("setup_email").value.trim(),
    password: $("setup_password").value,
    project: $("setup_project").value.trim() || null,
  };
  if (!$("setup_code_f").hidden) body.code = $("setup_code").value.trim();
  if (!body.org || !body.name || !body.email || !body.password){
    setupShowError("Please fill in every field.");
    return;
  }
  const btn = $("setup-go");
  btn.disabled = true;
  try {
    const d = await api("POST", "/setup", body);
    TOKEN = d.token;
    localStorage.setItem("pdm_token", TOKEN);
    ME = { org_id: d.org && d.org.id, user: d.user, scopes: "full", password_min_length: d.password_min_length };
    $("setup-view").classList.add("hidden");
    enterWorkspace();
  } catch(e){
    btn.disabled = false;
    if (e.status === 409){
      // Someone else finished the setup first (another browser, or the CLI): back to sign-in.
      toast("This server is already set up. Opening the sign-in page…", "err", 6000);
      setTimeout(() => location.reload(), 1500);
      return;
    }
    setupShowError(e.message);
  }
}

// Desktop app sign-in. A desktop app opens /?device=CODE. Once the user is signed in, the portal
// shows the app's name and code, and the user approves or refuses. Nothing is approved on load.
function deviceSignInFromAddress(){
  const code = new URLSearchParams(location.search).get("device");
  if (!code) return;
  history.replaceState(null, "", location.pathname + location.hash);
  deviceSignInPrompt(code);
}

// Refuse, Escape and the close button refuse the request. An unexpected request is refused when the
// user closes the dialog.
async function deviceSignInPrompt(code){
  let req;
  try { req = await api("GET", "/auth/device/" + encodeURIComponent(code)); }
  catch(e){ toast("This desktop sign-in expired or is not known: " + e.message, "err", 6000); return; }
  const approved = await openModal("Approve desktop sign-in?", [],
    { label: "Approve sign-in", busyLabel: "Approving…", cancelLabel: "Refuse", onSubmit: async () => {
      await api("POST", "/auth/device/" + encodeURIComponent(req.user_code) + "/approve"); return true; } },
    "<p class='modal-note'>A desktop app asks to sign in as you.</p>" +
    "<p class='modal-note'>Desktop app: " + esc(req.client || "(no name)") + "<br>Code: " + esc(req.user_code) + "</p>" +
    "<p class='modal-note'>Approve only if the desktop app shows this same code. If you did not start a sign-in, select Refuse. If you close this dialog, the sign-in is refused.</p>");
  if (approved === null){
    try {
      await api("POST", "/auth/device/" + encodeURIComponent(req.user_code) + "/deny");
      toast("Desktop sign-in refused", "err", 6000);
    } catch(e){ toast("Desktop sign-in: " + e.message, "err"); }
    return;
  }
  toast("The desktop app is signed in. You can close this tab.", "ok", 6000);
}

// /auth/login answers 400 bad_request when the email exists in several organizations
// and none was named (its only 400 for a well-formed request); ask for the organization.
function signinNeedsOrg(status, d, org){
  return status === 400 && !org && !!(d && d.error && d.error.code === "bad_request");
}
function showOrgField(){
  const f = $("login_org_f");
  f.hidden = false;
  $("login_org").required = true;
  $("login_org").focus();
  // A different email may belong to one organization only: ask again if it does not.
  $("login_email").addEventListener("input", () => {
    f.hidden = true; $("login_org").required = false; $("login_org").value = "";
  }, { once: true });
}

async function signout(){
  AUTH_BUSY = true;
  if (TOKEN){ try { await api("POST", "/auth/logout"); } catch(e){} }
  TOKEN = ""; ME = null; localStorage.removeItem("pdm_token");
  location.reload();
}

// ── company sign-in (OpenID Connect) ─────────────────────────────────────
// The flow starts and ends on the public origin, where sessionStorage and crypto.subtle work.
// The browser secret stays in sessionStorage. The server keeps only its SHA-256 hash.
let SSO_ON = false, SSO_CFG = null;
// Reads the company sign-in fragment and clears it at once, before the router or the password link
// reads the address.
function takeSsoFragment(){
  const h = location.hash || "";
  let found = null;
  if (h.startsWith("#sso=")) found = { handoff: h.slice(5) };
  else if (h.startsWith("#sso_error=")) found = { error: h.slice(11) };
  else if (h === "#sso_start") found = { start: true };
  if (found){ try { history.replaceState(null, "", location.pathname + location.search); } catch(e){} }
  return found;
}
// A same-origin path only: one "/" at the start, no "//" or "/\", no control characters or
// backslash, 512 characters at most.
function ssoSafeReturnPath(p){
  if (typeof p !== "string" || p.length > 512 || !/^\/(?![\/\\])/.test(p) || /[\x00-\x1f\x7f\\]/.test(p)) return "/";
  return p;
}
function ssoHex(bytes){ return Array.from(bytes, b => b.toString(16).padStart(2, "0")).join(""); }
function ssoRandomHex(n){ const b = new Uint8Array(n); crypto.getRandomValues(b); return ssoHex(b); }
async function ssoSha256Hex(text){
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return ssoHex(new Uint8Array(d));
}
// The sign-in view's text for a refusal reason. No reason, or a reason not listed, gives the generic text.
function ssoErrorText(reason){
  const text = {
    no_account: "You have no PDM account. Ask a PDM admin.",
    not_staff: "This account cannot use the company sign-in. Sign in with your password.",
    inactive: "Your PDM account is turned off. Ask a PDM admin.",
    password_account: "Your PDM account uses a password. Sign in with your password.",
    link_pending: "Another PDM admin must confirm the link to your company account. Ask a PDM admin, then sign in again.",
    link_conflict: "Your PDM account is linked to another company account. Ask a PDM admin.",
    no_email: "The company sign-in did not send an email address. Ask your IT admin.",
    email_unverified: "The company sign-in says your email address is not checked. Ask your IT admin."
  };
  return Object.prototype.hasOwnProperty.call(text, reason) ? text[reason] : "The company sign-in did not finish. Try again.";
}
function ssoShowError(reason){
  const msg = $("sso-msg");
  if (msg){ msg.textContent = ssoErrorText(reason); msg.hidden = false; }
}
// GET /auth/oidc/config: shows the company sign-in button when the server has it on.
async function ssoLoadConfig(){
  let cfg = null;
  try { cfg = await api("GET", "/auth/oidc/config"); } catch(e){ cfg = null; }
  SSO_CFG = cfg && cfg.enabled ? cfg : null;
  SSO_ON = !!SSO_CFG;
  const box = $("sso-box"), btn = $("sso-start");
  if (box && btn){
    btn.textContent = SSO_ON ? (cfg.button || "Sign in with company account") : "";
    box.hidden = !SSO_ON;
  }
  const note = $("sso-note");
  if (note) note.hidden = !SSO_ON;
  return SSO_CFG;
}
// The flow starts on the public origin. From another origin this sends the page there with #sso_start
// and returns true, so nothing else runs here. Returns false when the page is already on that origin.
function ssoHopToPublic(cfg){
  let origin = "";
  try { origin = new URL(cfg.public_url).origin; }
  catch(e){ toast("The company sign-in address is not valid. Ask a PDM admin.", "err", 6000); return true; }
  if (origin === location.origin) return false;
  location.assign(cfg.public_url.replace(/\/+$/, "") + location.pathname + location.search + "#sso_start");
  return true;
}
// Where the portal opens after a company sign-in: "/", or "/?device=CODE" while a desktop app waits
// for approval, so that the prompt opens after the sign-in.
function ssoReturnPath(){
  const code = new URLSearchParams(location.search).get("device");
  return code ? "/?device=" + encodeURIComponent(code) : "/";
}
// Makes the browser secret, sends its hash, then opens the provider's sign-in page.
async function ssoBegin(){
  const btn = $("sso-start");
  if (btn) btn.disabled = true;
  try {
    const secret = ssoRandomHex(32);
    sessionStorage.setItem("pdm_sso_secret", secret);
    const hash = await ssoSha256Hex(secret);
    const r = await api("POST", "/auth/oidc/start", { browser_hash: hash, return_path: ssoReturnPath() });
    if (!r || typeof r.url !== "string") throw new Error("the server sent no sign-in address");
    location.assign(r.url);
  } catch(e){
    try { sessionStorage.removeItem("pdm_sso_secret"); } catch(_){}
    if (btn) btn.disabled = false;
    toast("Company sign-in: " + e.message, "err", 6000);
  }
}
// Collects the hand-off with the browser secret. The secret is removed first, on every path. Without a
// secret the server is not asked, so a failure does not count in the sign-in throttle.
async function ssoCollect(handoff){
  let secret = "";
  try {
    secret = sessionStorage.getItem("pdm_sso_secret") || "";
    sessionStorage.removeItem("pdm_sso_secret");
  } catch(e){ secret = ""; }
  let d = null;
  if (handoff && secret){
    try { d = await api("POST", "/auth/oidc/collect", { handoff: handoff, browser_secret: secret }); }
    catch(e){ d = null; }
  }
  if (!d || !d.token || !d.user){ ssoShowError(); return false; }
  // The same sign-in state as a password sign-in, then the normal start-up.
  TOKEN = d.token; localStorage.setItem("pdm_token", TOKEN);
  // The sign-in method comes from the server: the hand-off's user, else GET /me, before the password controls render.
  let signIn = d.user.sign_in || d.sign_in;
  if (!signIn){ try { signIn = (await api("GET", "/me")).sign_in; } catch(e){ signIn = undefined; } }
  ME = { org_id: d.org && d.org.id, user: d.user, scopes: "full", sign_in: signIn, password_min_length: d.password_min_length };
  try { history.replaceState(null, "", ssoSafeReturnPath(d.return_path)); } catch(e){}
  enterWorkspace();
  deviceSignInFromAddress();
  return true;
}
// Start-up for the company sign-in fragment. Returns true when it took over the start-up. The start
// never hops: only the button hops, so a public address that redirects cannot make a loop.
function ssoOnLoad(frag, cfgPromise){
  if (!frag) return false;
  if (frag.handoff !== undefined){ $("login-view").classList.remove("hidden"); ssoCollect(frag.handoff); return true; }
  if (frag.error !== undefined){ $("login-view").classList.remove("hidden"); ssoShowError(frag.error); return true; }
  if (frag.start){
    $("login-view").classList.remove("hidden");
    cfgPromise.then(cfg => {
      if (!cfg) return;
      let pub = "";
      try { pub = new URL(cfg.public_url).origin; } catch(e){}
      if (pub === location.origin){ ssoBegin(); return; }
      // Only the public origin holds the browser secret, so this page stops and names that address.
      const msg = $("sso-msg");
      if (msg){ msg.textContent = "Open the PDM at " + cfg.public_url + " to use the company sign-in."; msg.hidden = false; }
    });
    return true;
  }
  return false;
}
// Company sign-in: an account that uses it has no PDM password, so the portal shows no password control for it.
function userPasswordAllowed(u){ return !(u && u.sign_in === "sso"); }
function myPasswordAllowed(){ return !(ME && ME.sign_in === "sso"); }
const SSO_STAFF_NOTE = "<p class='modal-note'>This person signs in with the company account.</p>";
// Company sign-in cell of a user row: the sign-in method, the link state and, for a link, its details.
function ssoSignInCell(u){
  if (u.kind === "outside") return "<span class='muted'>Password</span>";
  const method = u.sign_in === "sso" ? "Company sign-in" : "Password";
  const link = u.sso_link || "none";
  const state = link === "pending" ? "Link pending" : link === "linked" ? "Linked" : "No link";
  let html = "<span>" + esc(method) + "</span><br><span class='dim'>" + esc(state) + "</span>";
  if (link !== "none") html += "<br><span class='dim mono'>Email at link: " + esc(u.sso_link_email || "—") + "</span>" +
    "<br><span class='dim mono'>Subject: " + esc(u.sso_link_subject || "—") + "</span>" +
    "<br><span class='dim'>Link made " + esc(fmtDate(u.sso_link_created_at)) + "</span>";
  return html;
}
// Company sign-in buttons of a user row. Admin only. Confirm link is not offered on your own row.
function ssoButtons(u, ssoOn){
  let b = "";
  if (ssoOn && u.kind !== "outside" && (u.sign_in || "password") === "password")
    b += " <button class='small' data-sso-use='" + esc(u.id) + "'" + hostLock(u) + ">Use company sign-in</button>";
  if (u.sso_link === "pending" && u.id !== myId())
    b += " <button class='small' data-sso-confirm='" + esc(u.id) + "'" + hostLock(u) + ">Confirm link</button>";
  if (u.sso_link === "pending" || u.sso_link === "linked")
    b += " <button class='small' data-sso-remove='" + esc(u.id) + "'" + hostLock(u) + ">Remove link</button>";
  return b;
}
// Admin: makes a staff user's sign-in the company sign-in. Only pdm-cli moves a user back to a password.
async function ssoUseCompany(u){
  const ok = await openModal("Use company sign-in for " + u.email + "?", [],
    { label: "Use company sign-in", busyLabel: "Saving…", onSubmit: async () => {
      await api("PUT", "/users/" + u.id + "/sign-in", { sign_in: "sso" }); return true; } },
    "<p class='modal-note'>The sign-in method changes to the company account. Only pdm-cli on the server can move this user back to a password.</p>");
  if (!ok) return;
  toast("Company sign-in set for “" + u.email + "”", "ok");
  render(false);
}
// Admin: confirms a pending company link. The server refuses a confirm by the user themself.
async function ssoConfirmLink(u){
  try {
    await api("POST", "/users/" + u.id + "/sso-link/confirm");
    toast("Company link confirmed for “" + u.email + "”", "ok");
    render(false);
  } catch(e){ toast("Confirm link: " + e.message, "err"); }
}
// Admin: removes a user's company link after a confirm dialog.
async function ssoRemoveLink(u){
  const ok = await openModal("Remove the company link for " + u.email + "?", [],
    { label: "Remove link", busyLabel: "Removing…", danger: true, onSubmit: async () => {
      await api("DELETE", "/users/" + u.id + "/sso-link"); return true; } },
    "<p class='modal-note'>The link to this company account is removed. The next company sign-in makes a new link.</p>");
  if (!ok) return;
  toast("Company link removed for “" + u.email + "”", "ok");
  render(false);
}

async function loadCommon(){
  const [pj, us] = await Promise.all([api("GET", "/projects?include_archived=true"), api("GET", "/users")]);
  PROJECTS = pj.projects || []; USERS = us.users || [];
  PMAP = {}; for (const p of PROJECTS) PMAP[p.id] = p;
  UMAP = {}; for (const u of USERS) UMAP[u.id] = u;
}

async function enterWorkspace(){
  authBusy(false);
  $("login-view").classList.add("hidden");
  $("ws").classList.remove("hidden");
  const u = ME.user;
  $("userchip").textContent = u ? (u.display_name || u.email) : "service account";
  $("sb-user").innerHTML = "<span class='sb-ic'><svg class='icon' aria-hidden='true'><use href='#ic-user'/></svg></span>" + (u
    ? "<span class='sb-tx'>" + esc(u.display_name || u.email) + " <span class='dim'>" + esc(u.role) + "</span></span>"
    : "<span class='sb-tx'>service account</span>");
  if ($("sidebar").classList.contains("rail")) setNavRail(true, document, null);   // the tooltip follows the name
  $("userkebab").hidden = !u;
  document.querySelectorAll(".sb-admin").forEach(a => a.hidden = !(u && u.role === "admin"));
  refreshOrgFont();
  loadTools();
  // The units the views format lengths with; awaited before the first render so
  // the first view already reads them (the cached units cover a failed fetch).
  const unitsReady = refreshUnits();
  try {
    const d = await api("GET", "/version");
    const parts = [d.version ? "v" + d.version : null, d.build, d.commit].filter(Boolean);
    if (parts.length) $("buildinfo").textContent = parts.join(" · ");
  } catch(e){}
  await unitsReady;
  loadOrgBranding();
  loadNavMenu();
  syncNav();
  const r = routeFromHash();
  if (r){ ROUTE = r; syncNav(); render(true); }
  else go("dashboard");
  refreshApprovalsBadge();
  liveConnect();
}

// ── routing / rendering ─────────────────────────────────────────────────
// Hash routing: every go() writes #/… so back/forward, refresh and shared
// links all survive. Transient view state (loaded items, selection, expanded
// tree nodes) is dropped on navigation and refetched.
const LEGACY_NAME = { files:"items", parts:"items", tasks:"approvals" };
const NAV_NAMES = ["dashboard","projects","explorer","items","search","mfg","machines","tools",
  "post-processors","sheet-metal","laser-nests","jobs","approvals","activity","bom","system","settings","admin","menu"];
function go(name, extra){
  name = LEGACY_NAME[name] || name;
  ROUTE = { name, origin: name };
  if (extra) Object.assign(ROUTE, extra);
  if (name === "detail"){
    ROUTE.origin = (extra && extra.origin) || "dashboard";
    DETAIL.tab = (extra && extra._tab) || "overview";
    if (extra && extra._tab) delete ROUTE._tab;
  }
  if (name === "explorer") ROUTE.origin = "projects";
  if (name === "tool"){
    TOOL.tab = (extra && extra._tab) || "general";
    if (extra && extra._tab) delete ROUTE._tab;
  }
  syncNav(); render(true);
  pushHash();
}
function pushHash(){
  const h = routeToHash();
  if (h && location.hash !== h) history.pushState(null, "", h);
}
// While typing in a filter: keep the address current without a history step per key.
function replaceHash(){
  const h = routeToHash();
  if (h && location.hash !== h) history.replaceState(null, "", h);
}
// List state lives in the address so Back, reload and shared links keep it.
// Defaults are left out to keep plain links short.
const ITEMS_SORTS = ["modified_at","part_number","created_at","classification"];
const EXPLORER_SORTS = ["modified_at","_name","part_number","owner_name"];
function hashQuery(pairs){
  const q = pairs.filter(p => p[1] != null && p[1] !== "")
    .map(p => p[0] + "=" + encodeURIComponent(p[1]));
  return q.length ? "?" + q.join("&") : "";
}
function routeToHash(r){
  r = r || ROUTE;
  const n = r.name;
  const nd = (v, d) => (v && v !== d) ? v : null;
  if (n === "explorer")
    return "#/projects/" + r.pid + hashQuery([["tab", nd(r._ptab, "items")], ["folder", r._folder],
      ["q", r._q], ["sort", nd(r._sort, "modified_at")], ["dir", nd(r._dir, "desc")]]);
  if (n === "detail")
    return "#/items/" + r.id + hashQuery([["tab", nd(r._tab || (r === ROUTE ? DETAIL.tab : ""), "overview")]]);
  if (n === "tool")
    return "#/tools/" + r.toolid + hashQuery([["tab", nd(r._tab || (r === ROUTE ? TOOL.tab : ""), "general")]]);
  if (n === "laser-nests" && r.nest) return "#/laser-nests/" + encodeURIComponent(r.nest);
  let q = [];
  if (n === "items")
    q = [["kind", nd(r._kind, "all")], ["cls", nd(r._cls, "all")], ["sm", nd(r._sm, "all")], ["q", r._q],
      ["sort", nd(r._sort, "modified_at")], ["dir", nd(r._dir, "desc")], ["page", r._page > 1 ? String(r._page) : null]];
  if (n === "search")
    q = [["q", r.q], ["prop", r._sprop], ["propv", r._spropv],
      ["cfrom", r._scfrom], ["cto", r._scto], ["mfrom", r._smfrom], ["mto", r._smto],
      ["mby", r._smb], ["uin", r._susedin], ["uses", r._suses],
      ["sort", nd(r._ssort, "modified_at")], ["dir", nd(r._sdir, "desc")],
      ["page", r._spage > 1 ? String(r._spage) : null]];
  if (n === "approvals") q = [["tab", nd(r._atab, "mine")]];
  if (n === "mfg") q = [["focus", r.focus || null]];
  if (n === "bom") q = [["project", r.pid || null]];
  return "#/" + n + hashQuery(q);
}
function routeFromHash(hash){
  const h = (hash != null ? hash : location.hash || "").replace(/^#\/?/, "");
  if (!h) return null;
  const qi = h.indexOf("?");
  const path = qi >= 0 ? h.slice(0, qi) : h;
  const q = {};
  if (qi >= 0) for (const kv of h.slice(qi + 1).split("&")){
    const i = kv.indexOf("=");
    if (i <= 0) continue;
    try { q[decodeURIComponent(kv.slice(0, i))] = decodeURIComponent(kv.slice(i + 1)); }
    catch(e){}
  }
  const seg = path.split("/").filter(Boolean);
  const pick = (v, allowed, d) => allowed.includes(v) ? v : d;
  const dir = v => pick(v, ["asc","desc"], "desc");
  if (seg.length === 1){
    const n = seg[0];
    if (!NAV_NAMES.includes(n)) return null;
    const r = { name:n, origin:n };
    if (n === "search"){
      if (q.q) r.q = q.q;
      r._sprop = q.prop || ""; r._spropv = q.propv || "";
      r._scfrom = q.cfrom || ""; r._scto = q.cto || "";
      r._smfrom = q.mfrom || ""; r._smto = q.mto || "";
      r._smb = q.mby || ""; r._susedin = q.uin || ""; r._suses = q.uses || "";
      r._ssort = pick(q.sort, ITEMS_SORTS, "modified_at"); r._sdir = dir(q.dir);
      r._spage = Math.max(1, parseInt(q.page, 10) || 1);
    }
    if (n === "items"){
      r._kind = q.kind || "all"; r._cls = q.cls || "all"; r._sm = pick(q.sm, ["all","on","off"], "all");
      r._q = q.q || ""; r._sort = pick(q.sort, ITEMS_SORTS, "modified_at"); r._dir = dir(q.dir);
      r._page = Math.max(1, parseInt(q.page, 10) || 1);
    }
    if (n === "approvals") r._atab = q.tab || "mine";
    if (n === "bom") r.pid = q.project || "";
    if (n === "mfg" && /^(nc|pj)-[0-9a-f-]+$/.test(q.focus || "")) r.focus = q.focus;
    return r;
  }
  if (seg[0] === "projects" && seg.length === 2){
    const r = { name:"explorer", origin:"projects", pid:seg[1] };
    if (q.tab && ["items","activity","manufacturing","settings"].includes(q.tab)) r._ptab = q.tab;
    if (q.folder) r._folder = q.folder;
    r._q = q.q || ""; r._sort = pick(q.sort, EXPLORER_SORTS, "modified_at"); r._dir = dir(q.dir);
    return r;
  }
  if (seg[0] === "items" && seg.length === 2){
    const tabs = detailTabs().map(t => t[0]);
    return { name:"detail", origin:"items", id:seg[1], _tab: tabs.includes(q.tab) ? q.tab : "overview" };
  }
  if (seg[0] === "tools" && seg.length === 2)
    return { name:"tool", origin:"tools", toolid:seg[1], _tab: q.tab || "general" };
  if (seg[0] === "laser-nests" && seg.length === 2)
    return { name:"laser-nests", origin:"laser-nests", nest:seg[1] };
  return null;
}
function sameRoute(r){ return routeToHash(r) === routeToHash(ROUTE); }
// The skip link puts focus on the view's heading (or the view), past the sidebar. The address
// stays as it is: "#view" is not a route, and Back would then land on it.
function skipToContent(e){
  e.preventDefault();
  const v = $("view"), h = v.querySelector("h1, h2, h3") || v;
  if (!h.hasAttribute("tabindex")) h.tabIndex = -1;
  h.focus();
}
function onHashNav(){
  const r = routeFromHash();
  if (!r || sameRoute(r)) return;
  ROUTE = r;
  syncNav(); render(true);
}
function navTarget(){
  const map = { dashboard:"dashboard", projects:"projects", explorer:"projects",
    items:"items", files:"items", parts:"items", bom:"items", search:"search",
    mfg:"mfg", machines:"machines", tools:"tools", tool:"tools",
    "post-processors":"post-processors",
    "sheet-metal":"sheet-metal", "laser-nests":"laser-nests", jobs:"jobs",
    approvals:"approvals", tasks:"approvals",
    activity:"activity", system:"system", settings:"settings", admin:"admin", menu:"menu",
    detail: ROUTE.origin === "explorer" ? "projects" : "items" };
  return map[ROUTE.name] || "dashboard";
}
function syncNav(){
  const target = navTarget();
  document.querySelectorAll(".sb-link, .bb-link").forEach(a => {
    const on = a.dataset.nav === target;
    a.classList.toggle("on", on);
    if (on) a.setAttribute("aria-current", "page"); else a.removeAttribute("aria-current");
  });
  const names = { dashboard:"Dashboard", projects:"Projects", explorer:"Project",
    items:"Items", search:"Search", mfg:"Manufacturing", machines:"Machines & tools",
    tools:"Tool library", "post-processors":"Post-processors", "sheet-metal":"Sheet metal standards",
    "laser-nests":"Nesting", jobs:"Jobs",
    approvals:"Approvals", activity:"Activity", bom:"Bill of materials",
    system:"System", settings:"Settings", admin:"Administration", menu:"Arrange my menu", detail:"Item" };
  let c = names[ROUTE.name] || "";
  if (ROUTE.name === "explorer" && PMAP[ROUTE.pid]) c = PMAP[ROUTE.pid].name;
  if (ROUTE.name === "detail" && DETAIL.id && DETAIL.data) c = itemName(DETAIL.data.item);
  if (ROUTE.name === "tool" && TOOL.data) c = TOOL.data.name;
  $("crumb").textContent = c;
  $("crumb").title = c;
}
// ── sidebar: folding groups, icon rail and phone drawer ──
// Each group folds on its own. A folded group still shows the current page and a link with a
// count. The menu button folds the whole sidebar to an icon rail on wide screens and opens it as a
// drawer on narrow ones (up to 900px, the same break as the bottom bar). This browser keeps the
// folded groups and the rail in localStorage.
function navFoldedGroups(store){
  try { const v = JSON.parse(store.getItem("pdm_nav_folded") || "[]"); return Array.isArray(v) ? v : []; }
  catch(e){ return []; }
}
function setNavGroupFolded(sec, folded, store){
  sec.classList.toggle("folded", folded);
  const head = sec.querySelector(".sb-head");
  if (head) head.setAttribute("aria-expanded", String(!folded));
  if (!store) return;
  const id = sec.dataset.group, list = navFoldedGroups(store).filter(g => g !== id);
  if (folded) list.push(id);
  try { store.setItem("pdm_nav_folded", JSON.stringify(list)); } catch(e){}
}
function wireNavGroups(root, store){
  const folded = navFoldedGroups(store);
  root.querySelectorAll(".sb-section[data-group]").forEach(sec => {
    setNavGroupFolded(sec, folded.includes(sec.dataset.group), null);
    const head = sec.querySelector(".sb-head");
    if (head) head.onclick = () => {
      const opening = sec.classList.contains("folded");
      setNavGroupFolded(sec, !opening, store);
      // "Close my other groups when I open a group": the groups that hold this one, and the ones
      // inside it, stay as they are.
      if (opening && typeof NAV_MENU !== "undefined" && NAV_MENU.close_others)
        root.querySelectorAll(".sb-section[data-group]").forEach(o => {
          if (o !== sec && !o.contains(sec) && !sec.contains(o) && !o.classList.contains("folded")) setNavGroupFolded(o, true, store);
        });
    };
  });
}
function navIsDrawer(){ return window.matchMedia("(max-width: 900px)").matches; }
function syncMenuBtn(root){
  const b = root.getElementById("menubtn"), sb = root.getElementById("sidebar");
  if (!b || !sb) return;
  const drawer = navIsDrawer();
  const open = drawer ? sb.classList.contains("open") : !sb.classList.contains("rail");
  b.setAttribute("aria-expanded", String(open));
  b.title = drawer ? (open ? "Close the sidebar" : "Open the sidebar")
    : (open ? "Show only icons in the sidebar" : "Show the full sidebar");
}
// The rail hides the labels: each link and the account button keep their name and get it as a tooltip.
function setNavRail(on, root, store){
  const sb = root.getElementById("sidebar");
  sb.classList.toggle("rail", on);
  sb.querySelectorAll(".sb-link, .sb-userbtn").forEach(a => {
    const t = a.querySelector(".sb-tx");
    a.title = on && t ? t.textContent.trim() : "";
  });
  if (store) try { if (on) store.setItem("pdm_nav_rail", "1"); else store.removeItem("pdm_nav_rail"); } catch(e){}
  syncMenuBtn(root);
}
// Opening the drawer moves focus into it. Closing it moves focus to the menu button when the caller
// asks or when focus was in the drawer, so focus never stays on a link that is out of sight.
function setNavDrawer(open, root, refocus){
  const sb = root.getElementById("sidebar"), shade = root.getElementById("sb-backdrop");
  const inside = !open && sb.contains(root.activeElement);
  sb.classList.toggle("open", open);
  if (shade) shade.hidden = !open;
  syncMenuBtn(root);
  if (open){ const f = sb.querySelector("button, a[href]"); if (f) f.focus(); }
  else if (refocus || inside){ const b = root.getElementById("menubtn"); if (b) b.focus(); }
}
function toggleNav(root, store){
  const sb = root.getElementById("sidebar");
  if (navIsDrawer()) setNavDrawer(!sb.classList.contains("open"), root, false);
  else setNavRail(!sb.classList.contains("rail"), root, store);
}
function wireSidebar(root, store){
  wireNavGroups(root, store);
  let rail = false;
  try { rail = store.getItem("pdm_nav_rail") === "1"; } catch(e){}
  setNavRail(rail, root, null);
  root.getElementById("menubtn").onclick = () => toggleNav(root, store);
  root.getElementById("sb-backdrop").onclick = () => setNavDrawer(false, root, true);
  root.addEventListener("keydown", e => {
    if (e.key !== "Escape" || !root.getElementById("sidebar").classList.contains("open")) return;
    if (root.querySelector(".modal-backdrop, dialog[open], .ctxmenu:not(.hidden), .kebabmenu:not(.hidden)")) return;
    setNavDrawer(false, root, true);
  });
  // Focus that leaves the open drawer closes it (Tab past the last link reaches the menu button),
  // so focus never sits behind the backdrop. The account menu opens from the drawer and keeps it.
  root.addEventListener("focusin", e => {
    const sb = root.getElementById("sidebar");
    if (sb.classList.contains("open") && !sb.contains(e.target)
      && !(e.target.closest && e.target.closest(".kebabmenu"))) setNavDrawer(false, root, false);
  });
  window.addEventListener("resize", () => {
    if (!navIsDrawer() && root.getElementById("sidebar").classList.contains("open")) setNavDrawer(false, root, false);
    syncMenuBtn(root);
  });
}
// ── each person's own menu (Arrange my menu) ──
// The server keeps each person's menu (`/me/menu`): the order of the sidebar links, their own
// groups (three levels at most), names, icons and hidden links. `items: null` is the default menu,
// which is the sidebar in index.html. A link that a stored menu does not name (a screen added in a
// later version) joins its default group, or the end of the menu. The menu changes only the
// sidebar: every screen keeps its own role checks.
function navBase(root){
  if (root._navBase) return root._navBase;
  const base = { groups: [], links: Object.create(null), icons: Object.create(null) };
  root.querySelectorAll("#sidebar .sb-section[data-group]").forEach(sec => {
    const g = { key: sec.dataset.group, label: sec.querySelector(".sb-head .sb-tx").textContent.trim(),
      icon: sec.querySelector(".sb-head .sb-ic").innerHTML, items: [] };
    sec.querySelectorAll(".sb-link[data-nav]").forEach(a => {
      base.links[a.dataset.nav] = a;
      base.icons[a.dataset.nav] = a.querySelector(".sb-ic").innerHTML;
      g.items.push(a.dataset.nav);
    });
    base.groups.push(g);
  });
  root._navBase = base;
  return base;
}
function navDefaultItems(base){
  return base.groups.map(g => ({ group: g.label, key: g.key, items: g.items.map(nav => ({ nav })) }));
}
function navFindGroup(list, key){
  for (const n of list){
    if (n.group === undefined) continue;
    if (n.key === key) return n;
    const f = navFindGroup(n.items || [], key);
    if (f) return f;
  }
  return null;
}
// The menu to show: the stored one (or the default) with each link once and every link present.
function navEffectiveItems(stored, base){
  if (!Array.isArray(stored)) return navDefaultItems(base);
  const seen = new Set();
  const clean = list => (Array.isArray(list) ? list : []).flatMap(n => {
    if (n && typeof n.nav === "string"){
      if (!base.links[n.nav] || seen.has(n.nav)) return [];
      seen.add(n.nav);
      return [Object.assign({}, n)];
    }
    if (n && typeof n.group === "string") return [Object.assign({}, n, { items: clean(n.items) })];
    return [];
  });
  const items = clean(stored);
  for (const g of base.groups) for (const nav of g.items){
    if (seen.has(nav)) continue;
    const home = navFindGroup(items, g.key);
    if (home) home.items.push({ nav }); else items.push({ nav });
    seen.add(nav);
  }
  return items;
}
// An icon from the bundled Font Awesome sprites ("solid/house"), or "" when the name is not one.
function faIconSvg(icon){
  const m = /^(solid|regular)\/([a-z0-9-]+)$/.exec(String(icon || ""));
  return m ? "<svg class='icon fa' aria-hidden='true'><use href='/static/icons/" + m[1] + ".svg#" + m[2] + "'/></svg>" : "";
}
function navNodeIcon(node, base){
  const own = faIconSvg(node.icon);
  if (own) return own;
  if (node.group === undefined) return base.icons[node.nav] || "";
  const g = node.key && base.groups.find(x => x.key === node.key);
  return g ? g.icon : "<svg class='icon'><use href='#ic-folder'/></svg>";
}
function navNodeName(node, base){
  if (node.group !== undefined) return node.group;
  const a = base.links[node.nav];
  return a ? a.querySelector(".sb-tx").textContent.trim() : node.nav;
}
// Builds the sidebar's groups from a menu. The links are the page's own elements, moved, so their
// ids, counts and click handlers stay. A hidden link or group is left out.
function renderNavMenu(root, items, base){
  const nav = root.querySelector("#sidebar .sb-nav");
  let n = 0;
  const build = (list, path) => {
    const out = [];
    for (const node of list){
      if (node.hidden) continue;
      if (node.group === undefined){
        const a = base.links[node.nav];
        if (!a) continue;
        a.querySelector(".sb-ic").innerHTML = navNodeIcon(node, base);
        out.push(a);
        continue;
      }
      const id = "sbg-m" + (++n);
      const sec = root.createElement("div");
      sec.className = "sb-section";
      sec.dataset.group = node.key || "g:" + path.concat(node.group).join("/");
      const head = root.createElement("button");
      head.type = "button"; head.className = "sb-head";
      head.setAttribute("aria-expanded", "true"); head.setAttribute("aria-controls", id);
      head.innerHTML = "<span class='sb-ic'>" + navNodeIcon(node, base) + "</span><span class='sb-tx'></span>" +
        "<svg class='icon sb-chev'><use href='#ic-chevron'/></svg>";
      head.querySelector(".sb-tx").textContent = node.group;
      const box = root.createElement("div");
      box.className = "sb-items"; box.id = id;
      for (const el of build(node.items || [], path.concat(node.group))) box.appendChild(el);
      sec.appendChild(head); sec.appendChild(box);
      out.push(sec);
    }
    return out;
  };
  const els = build(items, []);
  nav.textContent = "";
  for (const el of els) nav.appendChild(el);
}
function applyNavMenu(){
  const base = navBase(document);
  renderNavMenu(document, navEffectiveItems(NAV_MENU.items, base), base);
  wireNavGroups(document, localStorage);
  setNavRail($("sidebar").classList.contains("rail"), document, null);
  syncNav();
}
async function loadNavMenu(){
  if (!ME || !ME.user) return;
  navBase(document);
  try { Object.assign(NAV_MENU, await api("GET", "/me/menu"), { loaded: true }); }
  catch(e){ return; }   // the default menu stays; Arrange my menu shows the error with Retry
  if (NAV_MENU.items) applyNavMenu();
}

// Moves on the Arrange my menu page. A path is the list of indexes from the top of the menu.
function amLevels(node){
  return node.group === undefined ? 0 : 1 + Math.max(0, ...(node.items || []).map(amLevels));
}
function amList(items, path){
  let list = items;
  for (const i of path.slice(0, -1)) list = list[i].items;
  return list;
}
function amCan(items, path, op){
  const list = amList(items, path), i = path[path.length - 1], node = list[i];
  if (!node) return false;
  if (op === "up") return i > 0;
  if (op === "down") return i < list.length - 1;
  if (op === "out") return path.length > 1;
  if (op === "into"){
    const prev = list[i - 1];
    return Boolean(prev) && prev.group !== undefined && path.length + amLevels(node) <= 3;
  }
  return false;
}
// Moves an entry and returns its new path, or null when the move is not possible.
function amMove(items, path, op){
  if (!amCan(items, path, op)) return null;
  const list = amList(items, path), i = path[path.length - 1], parent = path.slice(0, -1);
  if (op === "up" || op === "down"){
    const j = op === "up" ? i - 1 : i + 1;
    [list[i], list[j]] = [list[j], list[i]];
    return parent.concat(j);
  }
  const [node] = list.splice(i, 1);
  if (op === "into"){
    const g = list[i - 1];
    g.items = g.items || [];
    g.items.push(node);
    return parent.concat(i - 1, g.items.length - 1);
  }
  const outer = amList(items, parent), gi = parent[parent.length - 1];
  outer.splice(gi + 1, 0, node);
  return parent.slice(0, -1).concat(gi + 1);
}
function amPathOf(list, ref, path){
  for (let i = 0; i < list.length; i++){
    if (list[i] === ref) return (path || []).concat(i);
    if (list[i].items){ const p = amPathOf(list[i].items, ref, (path || []).concat(i)); if (p) return p; }
  }
  return null;
}
// Drag and drop: puts the entry at `from` just before the entry at `to`. Null when not possible.
function amMoveBefore(items, from, to){
  if (to.length >= from.length && from.every((v, k) => to[k] === v)) return null;   // into itself
  const node = amList(items, from)[from[from.length - 1]], target = amList(items, to)[to[to.length - 1]];
  if (!node || !target || to.length - 1 + amLevels(node) > 3) return null;
  amList(items, from).splice(from[from.length - 1], 1);
  const p = amPathOf(items, target);
  amList(items, p).splice(p[p.length - 1], 0, node);
  return p;
}
// Remove group: its entries move up a level, to where the group was.
function amRemoveGroup(items, path){
  const list = amList(items, path), i = path[path.length - 1], node = list[i];
  if (!node || node.group === undefined) return false;
  list.splice(i, 1, ...(node.items || []));
  return true;
}
function amGroups(list){
  return list.flatMap(n => n.group !== undefined ? [n, ...amGroups(n.items || [])] : []);
}
// What is wrong with a group name, in words, or "" when it is good.
function amNameProblem(name, items, except){
  const t = String(name || "").trim();
  if (!t) return "Type a name for the group.";
  if ([...t].length > 60) return "Use 60 characters or fewer.";
  if (/[<>\u0000-\u001f\u007f-\u009f]/.test(t)) return "Leave out < and > and control characters.";
  if (amGroups(items).some(g => g !== except && g.group.toLowerCase() === t.toLowerCase()))
    return "You have a group with this name. Pick another name.";
  return "";
}
// One row per entry. A group's entries sit in a nested list with a guide line along their left.
function amRowsHtml(items, all, base, path){
  return items.map((node, i) => {
    const p = (path || []).concat(i), id = "am-n-" + p.join("-"), isG = node.group !== undefined;
    const dis = op => amCan(all, p, op) ? "" : " aria-disabled='true'";
    const btn = (act, label, extra, on) => "<button type='button' class='small" + (on ? " on" : "") + "' data-act='" + act +
      "' aria-describedby='" + id + "'" + (extra || "") + ">" + label + "</button>";
    const tags = [isG ? "Group" : "", node.hidden ? "Hidden" : "", node.nav === "admin" ? "Admins only" : ""].filter(Boolean);
    return "<li class='am-item' data-path='" + p.join(".") + "'>" +
      "<div class='am-row" + (isG ? " am-group" : "") + "' draggable='true'>" +
      "<span class='am-grip' aria-hidden='true'><svg class='icon'><use href='#ic-grip'/></svg></span>" +
      "<span class='am-ic'>" + navNodeIcon(node, base) + "</span>" +
      "<span class='am-name' id='" + id + "'>" + esc(navNodeName(node, base)) + "</span>" +
      tags.map(t => "<span class='am-tag'>" + t + "</span>").join("") +
      "<span class='am-btns'>" + btn("up", "Up", dis("up")) + btn("down", "Down", dis("down")) +
      btn("into", "Into group above", dis("into")) + (p.length > 1 ? btn("out", "Out of group", dis("out")) : "") +
      "<span class='seg' role='group' aria-label='Show in the sidebar'>" +
      btn("show", "Show", " aria-pressed='" + !node.hidden + "'", !node.hidden) +
      btn("hide", "Hide", " aria-pressed='" + Boolean(node.hidden) + "'", Boolean(node.hidden)) + "</span>" +
      (isG ? btn("rename", "Rename") + btn("remove", "Remove group") : "") +
      btn("icon", "Change icon") + "</span></div>" +
      (isG ? "<ul class='am-sub'>" + (node.items && node.items.length ? amRowsHtml(node.items, all, base, p)
        : "<li class='am-empty'>This group is empty.</li>") + "</ul>" : "") +
      "</li>";
  }).join("");
}
async function viewArrangeMenu(v){
  const base = navBase(document);
  if (!ME || !ME.user){
    v.innerHTML = emptyState("ic-user", "Arrange my menu", "An API token session has no menu of its own. Sign in with your email to arrange your menu.");
    return;
  }
  if (!NAV_MENU.loaded){
    v.innerHTML = "<p class='dim'>Loading your menu…</p>";
    try { Object.assign(NAV_MENU, await api("GET", "/me/menu"), { loaded: true }); if (NAV_MENU.items) applyNavMenu(); }
    catch(e){
      v.innerHTML = "<h2>Arrange my menu</h2><div class='card' role='alert'><p>Your menu did not load: " + esc(e.message) +
        ". The sidebar shows the default menu.</p><button type='button' id='am-retry'>Retry</button></div>";
      $("am-retry").onclick = () => viewArrangeMenu(v);
      return;
    }
  }
  const items = JSON.parse(JSON.stringify(navEffectiveItems(NAV_MENU.items, base)));
  v.innerHTML = "<h2>Arrange my menu</h2>" +
    "<p>Put your screens in the order you want. Make your own groups. Groups can go three levels deep.</p>" +
    "<p class='dim am-note'>This is your own menu.</p>" +
    "<p class='dim am-note'>Drag a row by its handle, or use the buttons next to it.</p>" +
    "<div class='am-opt'><label><input type='checkbox' id='am-close' aria-describedby='am-close-help'" + (NAV_MENU.close_others ? " checked" : "") +
    "> <b>Close my other groups when I open a group</b></label> <span id='am-close-st' class='dim' role='status'></span>" +
    "<p class='dim am-note' id='am-close-help'>The groups that hold the open group stay open. The portal saves this choice at once.</p></div>" +
    "<ul class='am-list' id='am-list'></ul>" +
    "<div class='am-add'><label for='am-new'>Name of the new group</label>" +
    "<div class='am-add-row'><input id='am-new' maxlength='60' autocomplete='off' aria-describedby='am-new-err'>" +
    "<button type='button' class='small' id='am-add'>Add the group</button></div><span id='am-new-err' class='am-err' role='alert'></span></div>" +
    "<div class='am-foot'><button type='button' class='primary' id='am-save'>Save my menu</button>" +
    "<button type='button' id='am-reset'>Reset my menu</button>" +
    "<button type='button' id='am-cancel'>Cancel</button></div>" +
    "<p id='am-live' role='status'></p><p id='am-err' class='am-err' role='alert'></p>";
  const list = $("am-list"), live = $("am-live"), errBox = $("am-err");
  const say = t => { errBox.textContent = ""; live.textContent = t; };
  const fail = t => { live.textContent = ""; errBox.textContent = t; };
  const rowOf = path => list.querySelector("li[data-path='" + path.join(".") + "']");
  const draw = (focusPath, act) => {
    if (list._closePicker) list._closePicker();
    list.innerHTML = amRowsHtml(items, items, base);
    if (!focusPath) return;
    let p = focusPath.slice(), li = rowOf(p);
    while (!li && p.length){
      if (p[p.length - 1] > 0) p[p.length - 1]--; else p = p.slice(0, -1);
      li = p.length ? rowOf(p) : null;
    }
    if (!li){ const h = v.querySelector("h2"); h.tabIndex = -1; h.focus(); return; }
    const row = li.querySelector(":scope > .am-row");
    const b = row.querySelector("button[data-act='" + act + "']") || row.querySelector("button");
    if (b) b.focus();
  };
  draw();
  list.onclick = async e => {
    const b = e.target.closest("button[data-act]");
    if (!b || b.disabled || b.getAttribute("aria-disabled") === "true") return;
    const li = b.closest("li[data-path]"), path = li.dataset.path.split(".").map(Number), act = b.dataset.act;
    const node = amList(items, path)[path[path.length - 1]], name = navNodeName(node, base);
    if (["up", "down", "into", "out"].includes(act)){
      const to = amMove(items, path, act);
      if (!to) return;
      draw(to, act);
      say(name + ({ up: " moved up.", down: " moved down.", into: " moved into the group above.", out: " moved out of its group." })[act]);
    } else if (act === "show" || act === "hide"){
      if (act === "hide") node.hidden = true; else delete node.hidden;
      draw(path, act);
      say(name + (act === "hide" ? " is hidden from the sidebar." : " shows in the sidebar."));
    } else if (act === "remove"){
      amRemoveGroup(items, path);
      draw(path, "up");
      say("Group " + name + " removed. Its screens moved up a level.");
    } else if (act === "rename"){
      const r = await openModal("Rename the group", [{ id: "name", label: "Name of the group", value: node.group, required: true }],
        { label: "Rename the group", onSubmit: async f => {
          const p = amNameProblem(f.name, items, node);
          if (p){ const er = new Error(p); er.field = "name"; throw er; }
          return f;
        } });
      if (!r) return;
      node.group = r.name.trim();
      draw(path, "rename");
      say("Group renamed to " + node.group + ".");
    } else if (act === "icon"){
      const ic = await pickIcon(name, node.icon, li);
      if (ic === undefined) return;
      if (ic) node.icon = ic; else delete node.icon;
      draw(path, "icon");
      say(ic ? "Icon changed for " + name + "." : name + " uses its default icon.");
    }
  };
  // Drag and drop is a shortcut for the mouse. Every move also works with the buttons. A row dropped
  // on a row goes above it. A row dropped on "This group is empty." goes into that group.
  let dragFrom = null;
  const clearDrop = () => list.querySelectorAll(".am-drop").forEach(x => x.classList.remove("am-drop"));
  list.ondragstart = e => {
    const li = e.target.closest("li[data-path]");
    if (!li) return;
    dragFrom = li.dataset.path;
    e.dataTransfer.setData("text/plain", dragFrom);
    e.dataTransfer.effectAllowed = "move";
  };
  list.ondragover = e => {
    const t = e.target.closest(".am-row, .am-empty");
    if (!t || !dragFrom) return;
    e.preventDefault();
    clearDrop();
    t.classList.add("am-drop");
  };
  list.ondragend = () => { dragFrom = null; clearDrop(); };
  list.ondrop = e => {
    const t = e.target.closest(".am-row, .am-empty");
    if (!t || !dragFrom) return;
    e.preventDefault();
    const from = dragFrom.split(".").map(Number), to = t.closest("li[data-path]") || t.parentNode.closest("li[data-path]");
    dragFrom = null;
    const name = navNodeName(amList(items, from)[from[from.length - 1]], base);
    const toPath = to.dataset.path.split(".").map(Number);
    if (toPath.join(".") === from.join(".") && !t.classList.contains("am-empty")){ draw(); return; }
    const p = t.classList.contains("am-empty") ? amMoveIntoEmpty(items, from, toPath) : amMoveBefore(items, from, toPath);
    if (!p){ draw(); fail(name + " cannot go there. Groups can go three levels deep, and a group cannot go into itself."); return; }
    draw(p, "up");
    say(name + " moved.");
  };
  $("am-add").onclick = () => {
    const box = $("am-new"), p = amNameProblem(box.value, items);
    $("am-new-err").textContent = p;
    box.setAttribute("aria-invalid", p ? "true" : "false");
    if (p){ box.focus(); return; }
    items.push({ group: box.value.trim(), items: [] });
    box.value = "";
    draw([items.length - 1], "up");
    say("Group " + items[items.length - 1].group + " added at the end. Save my menu to keep it.");
  };
  $("am-new").onkeydown = e => { if (e.key === "Enter"){ e.preventDefault(); $("am-add").click(); } };
  let busy = false;
  $("am-save").onclick = async () => {
    if (busy) return;
    busy = true;
    const b = $("am-save");
    b.disabled = true; b.textContent = "Saving…";
    try {
      Object.assign(NAV_MENU, await api("PUT", "/me/menu", { items }));
      applyNavMenu();
      say("Your menu is saved. The sidebar shows it now.");
    } catch(e){ fail("Your menu was not saved: " + e.message + ". Your changes are still here. Try again."); }
    finally { busy = false; b.disabled = false; b.textContent = "Save my menu"; }
  };
  $("am-reset").onclick = async () => {
    const r = await openModal("Reset my menu?", [], { label: "Reset my menu", danger: true, busyLabel: "Resetting…",
      onSubmit: () => api("DELETE", "/me/menu") },
      "<p>Your order, groups, names, icons and hidden screens go back to the default menu. You cannot undo this.</p>");
    if (!r) return;
    Object.assign(NAV_MENU, r);
    applyNavMenu();
    await viewArrangeMenu(v);
    $("am-live").textContent = "Your menu is the default menu again.";
    $("am-reset").focus();
  };
  $("am-cancel").onclick = () => { if (history.length > 1) history.back(); else go("dashboard"); };
  $("am-close").onchange = async e => {
    const cb = e.target, want = cb.checked, st = $("am-close-st");
    cb.disabled = true; st.textContent = "Saving…";
    try { NAV_MENU.close_others = (await api("PUT", "/me/menu", { close_others: want })).close_others; st.textContent = "Saved."; }
    catch(er){ cb.checked = !want; st.textContent = ""; fail("The option was not saved: " + er.message + ". Try again."); }
    finally { cb.disabled = false; }
  };
}
// Drag and drop onto an empty group: the entry goes into it. Null when that is not possible.
function amMoveIntoEmpty(items, from, groupPath){
  if (groupPath.length >= from.length && from.every((v, k) => groupPath[k] === v)) return null;
  const node = amList(items, from)[from[from.length - 1]], group = amList(items, groupPath)[groupPath[groupPath.length - 1]];
  if (!node || !group || group.group === undefined || groupPath.length + amLevels(node) > 3) return null;
  amList(items, from).splice(from[from.length - 1], 1);
  group.items = group.items || [];
  group.items.push(node);
  return amPathOf(items, node);
}

// Icon picker. The search list (static/icons/index.json) loads the first time the picker opens.
function loadIconIndex(){
  if (!NAV_MENU.iconIndex)
    NAV_MENU.iconIndex = fetch("/static/icons/index.json").then(r => {
      if (!r.ok) throw new Error("the server answered " + r.status);
      return r.json();
    }).catch(e => { NAV_MENU.iconIndex = null; throw e; });
  return NAV_MENU.iconIndex;
}
// Icons whose name or search words hold every typed word, best match first, as "solid/name".
function searchIcons(index, q, limit){
  const words = String(q || "").toLowerCase().trim().split(/\s+/).filter(Boolean);
  if (!words.length) return { total: 0, icons: [] };
  const hits = [];
  for (const [name, styles, kw] of (index && index.icons) || []){
    let score = 0;
    for (const w of words){
      const s = name === w ? 0 : name.startsWith(w) ? 1 : name.includes(w) ? 2 : (" " + kw).includes(" " + w) ? 3 : kw.includes(w) ? 4 : -1;
      if (s < 0){ score = -1; break; }
      score += s;
    }
    if (score < 0) continue;
    for (const st of styles) hits.push({ score, name, st });
  }
  hits.sort((a, b) => a.score - b.score || (a.name < b.name ? -1 : a.name > b.name ? 1 : 0) || (a.st === "s" ? -1 : 1));
  return { total: hits.length, icons: hits.slice(0, limit).map(h => (h.st === "s" ? "solid/" : "regular/") + h.name) };
}
// The icon picker opens as a panel under the entry's row. Focus goes to the search field. Escape or
// Close closes it, and focus goes back to Change icon. Resolves with "solid/name" or "regular/name",
// null for "Use the default", or undefined when closed without a choice.
function pickIcon(name, current, host){
  return new Promise(resolve => {
    const list = host.closest(".am-list");
    if (list && list._closePicker) list._closePicker();
    const opener = document.activeElement;
    const panel = document.createElement("div");
    panel.className = "ip-panel";
    panel.setAttribute("role", "group");
    panel.setAttribute("aria-labelledby", "ip-t");
    panel.innerHTML = "<p class='ip-title' id='ip-t'></p>" +
      
      "<div class='ip-field'><input id='ip-q' type='text' autocomplete='off' spellcheck='false' aria-labelledby='ip-t' aria-describedby='ip-hint'>" +
      "<button type='button' class='ip-clear' aria-label='Clear the search' title='Clear the search'>×</button></div>" +
      "<p id='ip-hint' class='dim am-note'>Type part of an icon's name, such as user or folder. Then click the icon you want.</p>" +
      "<p id='ip-st' class='dim am-note' role='status'></p><p id='ip-err' class='am-err' role='alert'></p>" +
      "<div id='ip-res' class='ip-grid'></div>" +
      "<div class='ip-foot'><button type='button' class='small' id='ip-def'" + (current ? "" : " disabled") + ">Use the default</button>" +
      "<button type='button' class='small' id='ip-close'>Close</button></div>";
    panel.querySelector("#ip-t").textContent = "Find an icon for " + name;
    host.querySelector(":scope > .am-row").after(panel);
    let done = false, index = null, timer = 0;
    const finish = val => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (list && list._closePicker === close) list._closePicker = null;
      panel.remove();
      if (opener && opener.isConnected) opener.focus();
      resolve(val);
    };
    const close = () => finish(undefined);
    if (list) list._closePicker = close;
    panel.onkeydown = e => { if (e.key === "Escape"){ e.preventDefault(); e.stopPropagation(); close(); } };
    panel.querySelector("#ip-close").onclick = close;
    panel.querySelector("#ip-def").onclick = () => finish(null);
    const q = panel.querySelector("#ip-q"), res = panel.querySelector("#ip-res"), st = panel.querySelector("#ip-st");
    panel.querySelector(".ip-clear").onclick = () => { q.value = ""; show(); q.focus(); };
    res.onclick = e => { const b = e.target.closest("button[data-icon]"); if (b) finish(b.dataset.icon); };
    const show = () => {
      if (!index) return;
      const typed = q.value.trim(), r = searchIcons(index, typed, 60);
      res.innerHTML = r.icons.map(ic => "<button type='button' class='ip-icon' data-icon='" + esc(ic) + "' aria-pressed='" + (ic === current) +
        "' aria-label='" + esc(ic.split("/")[1] + ", " + ic.split("/")[0]) + "' title='" + esc(ic.split("/")[1]) + "'>" + faIconSvg(ic) + "</button>").join("");
      st.textContent = !typed ? "" : !r.total ? "No icon matches " + typed + ". Try another word."
        : r.total > r.icons.length ? r.total + " icons match. The first " + r.icons.length + " show. Type more words to narrow the list."
        : r.total === 1 ? "1 icon matches." : r.total + " icons match.";
    };
    q.oninput = () => { clearTimeout(timer); timer = setTimeout(show, 120); };
    q.focus();
    st.textContent = "Loading the icon list…";
    loadIconIndex().then(ix => { index = ix; if (!done){ st.textContent = ""; show(); } })
      .catch(e => { st.textContent = ""; panel.querySelector("#ip-err").textContent = "The icon list did not load: " + e.message + ". Close this and try again."; });
  });
}
const NAV_MENU = { items: null, close_others: false, loaded: false, iconIndex: null };
const DETAIL = { id:null, tab:"overview", data:null, revs:[], comments:[], props:[], cmp:new Set(),
  pvSeq:null, folderCache:null, docs:[] };
const TOOL = { id:null, tab:"general", data:null, cutting:[], docs:[] };
// The view we rendered before this one, so a page can tell an entry (focus its box) from a
// re-render (keep the user's place).
let PREVIOUS_ROUTE_NAME = "";

async function render(skeleton){
  const v = $("view");
  // A re-render replaces the view; put keyboard focus back where it was.
  return keepFocus(v, () => renderView(v, skeleton));
}
async function renderView(v, skeleton){
  if (skeleton){ v.innerHTML = "<div class='skel'><span class='spinner'></span> loading…</div>"; CUR_RELOAD = null; ITEM_ROWS.clear(); }
  const entering = PREVIOUS_ROUTE_NAME !== ROUTE.name;
  try {
    switch (ROUTE.name){
      case "dashboard": await viewDashboard(v); break;
      case "projects": await viewProjects(v); break;
      case "explorer": await viewExplorer(v); break;
      case "items": await viewItems(v); break;
      case "mfg": await viewMfg(v); break;
      case "machines": await viewMachines(v); break;
      case "tools": await viewTools(v); break;
      case "tool": await viewToolDetail(v); break;
      case "post-processors": await viewPostProcessors(v); break;
      case "sheet-metal": await viewSheetMetal(v); break;
      case "laser-nests": await viewLaserNests(v); if (skeleton) openNestFromRoute(v); break;
      case "jobs": await viewJobs(v); break;
      case "approvals": await viewApprovals(v); break;
      case "activity": await viewActivity(v); break;
      case "bom": await viewBom(v); break;
      case "search": await viewSearch(v, entering); break;
      case "system": viewSystem(v); break;
      case "settings": await viewSettings(v); break;
      case "menu": await viewArrangeMenu(v); break;
      case "admin": await viewAdmin(v); break;
      case "detail": await viewDetail(v); break;
      default: viewSoon(v, bigIcon("ic-warning"), "Not found", "Pick a section from the sidebar.");
    }
  } catch(e){
    if (e.status === 401) return;
    v.innerHTML = "<div class='errbox'>" + esc(e.message) + "</div>" +
      "<div class='row'><button class='primary' id='retry'>Retry</button></div>";
    $("retry").onclick = () => render(true);
  }
  PREVIOUS_ROUTE_NAME = ROUTE.name;
  CUR_RELOAD = () => render(false);
}
// #/laser-nests/{id} opens the list with that nest expanded.
function openNestFromRoute(v){
  if (!ROUTE.nest || NC.active) return;
  const row = [...v.querySelectorAll(".ln-row")].find(r => r.dataset.id === ROUTE.nest);
  if (!row){ toast("That nest was not found. It may have been deleted."); return; }
  const box = document.getElementById("ln-" + ROUTE.nest);
  if (!box || box.dataset.loaded !== "1") toggleNestDetail(row);
  row.scrollIntoView({ block:"nearest" });
}
// Background jobs (conversions, previews, imports, nests): the API keeps the latest 100.
async function viewJobs(v){
  const d = await api("GET", "/jobs?limit=100");
  const jobs = d.jobs || [];
  v.innerHTML = "<div class='head'><h2>Jobs</h2><span class='dim'><span id='jobscount'>" +
    jobsCountText(jobs.length) + "</span>" +
    ": conversions, previews, imports and nests. Work past the task limit waits in the queue.</span></div>" +
    "<div id='jobslist'>" + jobsTable(jobs) + "</div>";
}

// ── keyboard and focus ──────────────────────────────────────────────────
// Where focus sits, as a selector that still finds it after a re-render.
function focusSelector(el){
  if (!el || !el.getAttribute) return null;
  const q = v => "\"" + String(v).replace(/["\\]/g, "\\$&") + "\"";
  if (el.id) return "#" + (window.CSS && CSS.escape ? CSS.escape(el.id) : el.id);
  for (const a of ["data-fk", "data-sel"])
    if (el.hasAttribute(a)) return "[" + a + "=" + q(el.getAttribute(a)) + "]";
  return null;
}
// Run fn (which may rebuild `root`); if that drops focus, put it back on the
// matching control and keep any text typed meanwhile. When the control is gone
// (a new view opened from inside the old one), focus the new view's heading so
// keyboard users carry on from there instead of the top of the page.
async function keepFocus(root, fn){
  const ae = document.activeElement;
  const inRoot = !!(ae && root && ae !== root && root.contains(ae));
  const sel = inRoot ? focusSelector(ae) : null;
  const caret = sel && typeof ae.selectionStart === "number" ? [ae.selectionStart, ae.selectionEnd] : null;
  try { return await fn(); }
  finally {
    const now = document.activeElement;
    if (inRoot && (!now || now === document.body || !now.isConnected)){
      const el = sel ? root.querySelector(sel) : null;
      if (el){
        el.focus({ preventScroll:true });
        if (caret && el.value !== ae.value){
          el.value = ae.value;
          el.dispatchEvent(new Event("input", { bubbles:true }));
        }
        if (caret && el.setSelectionRange) try { el.setSelectionRange(caret[0], caret[1]); } catch(e){}
      } else if (root.id === "view"){
        const h = root.querySelector("h2, h3") || root;
        if (!h.hasAttribute("tabindex")) h.tabIndex = -1;
        h.focus({ preventScroll:true });
      }
    }
  }
}
// Click-only blocks in views (cards, tree nodes, tiles, nest rows, chips) get a
// tab stop and open with Enter or Space; div tab strips get tab roles.
const KBD_CLICK = ".pcard[data-pid], .dcard[data-id], .kpi.clickable, .ln-row, span.chip";
const KBD_INNER = "button, a[href], input, select, textarea";
function kbdUpgrade(root){
  root.querySelectorAll(".tabs").forEach(list => {
    list.setAttribute("role", "tablist");
    const tabs = [...list.querySelectorAll(".tab")];
    const cur = tabs.find(t => t.classList.contains("on")) || tabs[0];
    for (const t of tabs){
      t.setAttribute("role", "tab");
      t.setAttribute("aria-selected", String(t === cur && t.classList.contains("on")));
      t.tabIndex = t === cur ? 0 : -1;
    }
  });
  // role=button only while the block holds no controls of its own (an
  // expanded nest row gains buttons; they must stay reachable).
  root.querySelectorAll(KBD_CLICK).forEach(el => {
    if (!el.hasAttribute("tabindex")) el.tabIndex = 0;
    const inner = el.querySelector(KBD_INNER);
    if (!inner && !el.hasAttribute("role")){ el.setAttribute("role", "button"); el.dataset.kbdRole = "1"; }
    else if (inner && el.dataset.kbdRole){ el.removeAttribute("role"); delete el.dataset.kbdRole; }
  });
}
function kbdKeys(e){
  const t = e.target;
  if (!t || !t.matches) return;
  if (t.matches("[role=tab]")){
    const list = t.closest("[role=tablist]");
    const tabs = list ? [...list.querySelectorAll("[role=tab]")] : [t];
    const i = tabs.indexOf(t);
    // Manual activation: arrows move focus, Enter or Space opens the tab. Panels
    // load from the server, so selecting on every arrow press would race.
    const j = { ArrowRight:i + 1, ArrowLeft:i - 1, Home:0, End:tabs.length - 1 }[e.key];
    if (j !== undefined){
      e.preventDefault();
      tabs[(j + tabs.length) % tabs.length].focus();
      return;
    }
  }
  if ((e.key === "Enter" || e.key === " ") && t.tagName !== "BUTTON" && t.tagName !== "A" &&
      t.matches(KBD_CLICK + ", [role=tab]")){
    e.preventDefault(); t.click();
  }
}
// Item page "Back": return to the exact list (filters, sort, page) it was opened from.
function leaveDetail(){
  const r = ROUTE._back ? routeFromHash(ROUTE._back) : null;
  if (r){ ROUTE = r; syncNav(); render(true); pushHash(); return; }
  go(ROUTE.origin || "dashboard", { pid: ROUTE._epid || undefined });
}
function viewSoon(v, ic, title, text){
  v.innerHTML = "<div class='soon'><span class='ic'>" + ic + "</span><h3>" + esc(title) +
    "</h3><p>" + esc(text) + "</p></div>";
}

// ── shared layout components (§4.4) ─────────────────────────────────────
function bigIcon(id, size){
  const s = size || 30;
  return "<svg class='icon' style='width:" + s + "px;height:" + s + "px' aria-hidden='true'><use href='#" + id + "'/></svg>";
}
function emptyState(ic, title, text, ctaHtml){
  return "<div class='emptyState'><span class='ic'>" + bigIcon(ic, 34) + "</span>" +
    "<h3>" + esc(title) + "</h3><p>" + esc(text) + "</p>" +
    (ctaHtml || "") + "</div>";
}
function kpiTile(ic, label, value, sub, nav){
  return "<div class='kpi" + (nav ? " clickable" : "") + "'" + (nav ? " data-knav='" + nav + "'" : "") + ">" +
    "<span class='ic'>" + bigIcon(ic, 17) + "</span>" +
    "<div style='min-width:0'><div class='v'>" + value + "</div><div class='l'>" + esc(label) + "</div>" +
    (sub ? "<div class='sub'>" + sub + "</div>" : "") + "</div></div>";
}
function kpiStrip(k){
  if (!k) return "";
  const tiles = [
    kpiTile("ic-items", "Items", k.items ?? 0, null, "items"),
    kpiTile("ic-lock", "Locked items", (k.open_checkouts_mine ?? 0) + " of " + (k.open_checkouts ?? 0), "mine / all", "items"),
    kpiTile("ic-approval", "Pending approvals", k.pending_approvals_mine ?? 0,
      (k.pending_approvals_mine ?? 0) === (k.pending_approvals ?? 0) ? "pending, yours" : (k.pending_approvals ?? 0) + " in the organization", "approvals"),
    kpiTile("ic-revision", "Released", k.released_items ?? 0, null, "items"),
    kpiTile("ic-activity", "Jobs", (k.running_jobs ?? 0) + " running · " + (k.queued_jobs ?? 0) + " queued",
      (k.failed_jobs ? k.failed_jobs + " failed" : "no failures"), "jobs"),
    kpiTile("ic-download", "Storage", bytes(k.storage_bytes ?? 0), null, null),
  ];
  return "<div class='kpiStrip' style='margin-bottom:14px'>" + tiles.join("") + "</div>";
}
function feedIcon(action){
  const m = {
    "item.checkin":"ic-lock", "item.checkout":"ic-lock", "item.undo_checkout":"ic-lock",
    "item.handoff_requested":"ic-bell", "item.handoff_answered":"ic-lock",
    "item.handoff_cancelled":"ic-lock",
    "item.release":"ic-revision", "item.released":"ic-revision",
    "item.release_requested":"ic-approval", "item.lifecycle_transitioned":"ic-revision",
    "approval.requested":"ic-approval", "approval.decided":"ic-approval",
    "approval.approve":"ic-approval", "approval.reject":"ic-approval",
    "nc_program.released":"ic-revision", "nc_program.withdrawn":"ic-revision", "nc_program.floor_edit":"ic-warning",
    "cam_project.built":"ic-revision", "cam_project.refreshed":"ic-revision",
    "item.comment":"ic-comment", "folder.created":"ic-folder", "project.created":"ic-project",
    "project.archived":"ic-project", "project.unarchived":"ic-project", "project.deleted":"ic-project",
    "project.external_id_set":"ic-project", "project.external_id_removed":"ic-project",
    "user.created":"ic-settings", "user.login":"ic-settings", "user.token_created":"ic-settings",
    "service_account.created":"ic-settings", "service_account.deleted":"ic-settings",
    "service_account.token_created":"ic-settings", "service_account.token_deleted":"ic-settings",
    "release_endpoint.created":"ic-settings", "release_endpoint.updated":"ic-settings",
    "release_endpoint.deleted":"ic-settings", "release_endpoint.secret_changed":"ic-settings",
    "release_endpoint.tested":"ic-settings", "release_delivery.retried":"ic-settings",
    "setup.complete":"ic-settings",
    "item.created":"ic-plus", "item.updated":"ic-plus", "item.archived":"ic-warning",
    "item.unarchived":"ic-warning", "item.deleted":"ic-warning",
    "item.property_set":"ic-plus", "item.property_deleted":"ic-warning",
    "item.external_id_set":"ic-items", "item.external_id_deleted":"ic-items",
    "release.sync_status_set":"ic-revision",
    "item.document_added":"ic-plus", "item.document_linked":"ic-plus",
    "item.document_deleted":"ic-warning", "item.document_unlinked":"ic-warning",
  };
  return m[action] || "ic-activity";
}
// Plain-language phrases for audit event codes, one table for the feed, the item
// Activity tab and the audit log. "{t}" is where the event's object goes; a phrase
// without it names no object. Codes missing here are shown humanised (eventSentence).
const EVENT_LABELS = {
  "mail.oauth_connected":"connected the mail sign-in", "mail.oauth_disconnected":"disconnected the mail sign-in",
  "mail.oauth_reconnect_needed":"the mail sign-in needs a reconnect",
  "item.created":"created {t}", "item.updated":"updated {t}",
  "item.checkin":"checked in {t}", "item.checkout":"checked out {t}",
  "item.undo_checkout":"ended the lock on {t}",
  "item.handoff_requested":"asked for a handoff of {t}",
  "item.handoff_answered":"answered the handoff request for {t}",
  "item.handoff_cancelled":"cancelled the handoff request for {t}",
  "item.restored":"restored {t} from history",
  "item.release":"released {t}", "item.released":"released {t}",
  "item.release_requested":"requested release of {t}",
  "item.lifecycle_transitioned":"changed the state of {t}",
  "item.comment":"commented on {t}",
  "item.archived":"archived {t}", "item.unarchived":"unarchived {t}", "item.deleted":"deleted {t}",
  "item.property_set":"changed a property of {t}", "item.property_deleted":"deleted a property of {t}",
  "item.external_id_set":"set an external ID on item {t}",
  "item.external_id_deleted":"removed an external ID from item {t}",
  "release.sync_status_set":"set the ERP sync status of {t}",
  "item.document_added":"added a document to {t}", "item.document_deleted":"deleted a document of {t}",
  "item.document_linked":"linked a document to {t}", "item.document_unlinked":"unlinked a document from {t}",
  "item.sheet_metal":"changed the sheet-metal settings of {t}",
  "item.flat_pattern":"attached a flat pattern to {t}",
  "item.flat_pattern_generate":"requested a flat pattern for {t}",
  "item.router_part":"made {t} a router part",
  "item.router_part_unmark":"removed the router-part flag from {t}",
  "item.output_regenerate":"requested a regenerated output for {t}",
  "package.created":"built a production package",
  "release.drawings_requested":"requested the drawing PDFs of a release",
  "approval.requested":"requested approval for {t}",
  "approval.decided":"decided on the release of {t}",
  "approval.approve":"approved the release of {t}",
  "approval.reject":"rejected the release of {t}",
  "nc_program.released":"released an NC program for {t}", "nc_program.withdrawn":"withdrew an NC program for {t}",
  "nc_program.floor_edit":"recorded a shop-floor edit of {t}",
  "cam_project.built":"built CAM project {t}", "cam_project.refreshed":"refreshed CAM project {t}",
  "folder.created":"created folder {t}",
  "project.created":"created project {t}", "project.updated":"updated project {t}",
  "project.archived":"archived project {t}", "project.unarchived":"unarchived project {t}",
  "project.deleted":"deleted project {t}",
  "project.restored":"restored project {t} from history",
  "project.main_assembly_set":"set the main assembly of {t}",
  "project.main_assembly_cleared":"cleared the main assembly of {t}",
  "project.onshape_import":"imported {t} from Onshape",
  "onshape.send":"sent {t} from Onshape",
  "user.created":"added user {t}", "user.invited":"invited {t}", "user.updated":"updated user {t}",
  "user.login":"signed in", "user.password_changed":"changed their password",
  "setup.complete":"set up this server",
  "user.password_set":"set a new password for {t}",
  "user.password_link_made":"made a password link for {t}", "user.password_set_by_link":"chose a password with a link",
  "user.sign_in_cleared":"unlocked the sign-in of {t}",
  "user.kind_changed":"changed the account kind of {t}",
  "outside.download":"downloaded {t} with an outside account",
  "project.member_added":"gave an outside account access to {t}",
  "project.member_removed":"removed an outside account's access to {t}",
  "user.token_created":"created an access token for {t}",
  "service_account.created":"created the service account {t}",
  "service_account.deleted":"deleted the service account {t}",
  "service_account.token_created":"created a token for the service account {t}",
  "service_account.token_deleted":"revoked a token of the service account {t}",
  "release_endpoint.created":"added a release message endpoint",
  "release_endpoint.updated":"changed a release message endpoint",
  "release_endpoint.deleted":"deleted a release message endpoint",
  "release_endpoint.secret_changed":"made a new secret for a release message endpoint",
  "release_endpoint.tested":"sent a test message to a release message endpoint",
  "release_delivery.retried":"queued a release message again",
  "version.convert_solidcraft":"queued a design conversion of {t}",
  "version.regenerate_preview":"queued a new preview of {t}",
  "version.export_model":"queued a 3D model export of {t}",
  "laser_nest.create":"queued a nest", "laser_nest.rerun":"re-ran a nest",
  "laser_nest.cancel":"cancelled a nest",
  "job.cancel_requested":"asked to end a background task",
  "job.cancelled":"ended a background task",
  "org.branding_updated":"changed the branding colors", "org.branding_reset":"reset the branding",
  "org.branding_logo_set":"uploaded a new logo", "org.branding_logo_cleared":"removed the logo",
  "org.reading_font_updated":"changed the organization's default font",
  "org.units_updated":"changed the organization's default units",
  "org.revision_scheme_updated":"changed the revision scheme",
  // Server-wide settings a host admin changes (System › System).
  "host.tool_setting_updated":"changed the install settings of a bundled tool",
  "host.tool_files_removed":"removed the installed files of a bundled tool",
  "project.external_id_set":"set an external ID on project {t}",
  "project.external_id_removed":"removed an external ID from project {t}",
  "production_job.created":"added a production job for {t}",
  "production_job.status_changed":"changed the status of a production job for {t}",
  "print_job.created":"added a print job for {t}",
  "print_job.status_changed":"changed the status of a print job for {t}",
  // Company sign-in and its admin controls.
  "user.sign_in_sso":"signed in with the company account",
  "user.sso_link":"linked the company account of {t}",
  "user.sso_link_pending":"asked for a link to the company account of {t}",
  "user.sso_link_confirmed":"confirmed the company account link of {t}",
  "user.sso_link_removed":"removed the company account link of {t}",
  "user.sign_in_method":"changed the sign-in method of {t}",
  // Desktop app sign-in and access tokens.
  "auth.device_sign_in":"signed in a desktop app", "auth.device_approved":"approved a desktop sign-in",
  "auth.device_denied":"refused a desktop sign-in", "auth.token_revoked":"revoked an access token",
  // Version retention (Settings): the policy change and the pruning that follows it.
  "settings.retention":"changed the version retention policy",
  "settings.retention_pruned":"pruned versions by the retention policy",
};
// The event as HTML: its phrase with the object linked, or the humanised code.
function eventSentence(ev, targetHtml){
  const code = String((ev && ev.action) || "");
  const target = targetHtml != null ? targetHtml : feedTarget(ev);
  const tpl = ownEntry(EVENT_LABELS, code);
  if (tpl == null) return esc(humanize(code) || "Event") + (target ? " · " + target : "");
  const i = tpl.indexOf("{t}");
  return i < 0 ? esc(tpl) : esc(tpl.slice(0, i)) + (target || "it") + esc(tpl.slice(i + 3));
}
function capFirst(s){ return s ? s[0].toUpperCase() + s.slice(1) : s; }
// Event detail as readable "Key: value" pairs. Ids and hashes are left out (the
// admin audit log keeps the raw event); user ids become names.
const DETAIL_LABELS = {
  revision:"Revision", version_seq:"Version", commit_message:"Check-in note", note:"Note", body:"Comment",
  filename:"File", part_number:"Part number", name:"Name", project:"Project",
  description:"Description", display_name:"Name", email:"Email", role:"Role", active:"Active",
  token_name:"API token", workstation:"Workstation", assignees:"Assignees", owner_id:"Owner", url:"Link",
  size_bytes:"Size", system:"System", external_id:"External ID", previous:"Replaced", status:"Status",
  key:"Property", old_value:"Old value", new_value:"New value", value_type:"Type",
  as_of:"As of", restored:"Restored", skipped:"Skipped", keep:"Kept per item", mode:"Mode",
  versions_removed:"Versions removed", blobs_removed:"Files removed", bytes_freed:"Bytes freed",
  storage_errors:"Storage errors",
};
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
function clipText(s, n){ s = String(s); return s.length > n ? s.slice(0, n - 1) + "…" : s; }
// The sign-in values an audit event carries (user.sign_in_method) as the portal names them.
function signInLabel(v){ return v === "password" ? "Password" : v === "sso" ? "Company sign-in" : String(v); }
function formatDetail(ev){
  const d = ev && ev.detail;
  if (!d || typeof d !== "object" || Array.isArray(d)) return [];
  const out = [];
  const signIn = ev && ev.action === "user.sign_in_method";
  const stateLabel = v => (signIn ? signInLabel(v) : lifecycleLabel(v));
  if (d.from != null && d.to != null) out.push([signIn ? "Sign-in method" : "Lifecycle state", stateLabel(d.from) + " to " + stateLabel(d.to)]);
  // The key feedTarget names the object by, and a project's own name, are already in the sentence.
  const named = d.part_number ? "part_number" : d.name ? "name" : d.filename ? "filename" : "";
  const userName = id => { const u = UMAP[id]; return u ? (u.display_name || u.email) : ""; };
  for (const k of Object.keys(d)){
    const v = d[k];
    if (v == null || v === "" || (Array.isArray(v) && !v.length)) continue;
    if ((k === "from" || k === "to") && d.from != null && d.to != null) continue;
    if (k === named || (k === "project" && ev.object_type === "project")) continue;
    // The decision is already in the sentence (approval.approve / approval.reject).
    if (k === "sha256" || k === "version" || k === "decision" || k === "id") continue;
    let val;
    // Left out when the sentence names the project itself, or names a part (an item or a job's item):
    // most events carry the project now, and every feed line would repeat it.
    if (k === "project_id"){
      if (!PMAP[v] || ev.object_type === "project" || d.part_number) continue;
      out.push(["Project", clipText(PMAP[v].name, 120)]); continue;
    }
    // Checked before the "_id" rule below, which would leave the external ID out. The system goes
    // first, so the pair reads "System: crm · External ID: 1042" whatever the key order.
    if (k === "system" && d.external_id != null) continue;
    if (k === "external_id"){
      if (d.system != null && d.system !== "") out.push([DETAIL_LABELS.system, clipText(String(d.system), 120)]);
      out.push([DETAIL_LABELS.external_id, clipText(String(v), 120)]); continue;
    }
    if (k === "status") val = humanize(v);
    else if (k === "from" || k === "to") val = stateLabel(v);
    else if (k === "owner_id"){ val = userName(v); if (!val) continue; }
    else if (k === "assignees"){
      const ids = Array.isArray(v) ? v : [v];
      const names = ids.map(userName).filter(Boolean);
      val = names.length === ids.length ? names.join(", ") : ids.length + (ids.length === 1 ? " person" : " people");
    }
    else if (k.endsWith("_id") || (typeof v === "string" && UUID_RE.test(v))) continue;
    else if (k === "size_bytes" && typeof v === "number") val = bytes(v);
    else if (k === "revision" && typeof v !== "string") continue;
    else if (typeof v === "boolean") val = v ? "yes" : "no";
    else if (Array.isArray(v)){
      if (v.some(x => (x && typeof x === "object") || (typeof x === "string" && UUID_RE.test(x)))) continue;
      val = v.join(", ");
    }
    else if (typeof v === "object") continue;
    else val = String(v);
    out.push([ownEntry(DETAIL_LABELS, k) || humanize(k), clipText(val, 120)]);
  }
  return out;
}
function detailText(pairs){ return pairs.map(p => esc(p[0]) + ": " + esc(p[1])).join(" · "); }
function feedDayLabel(iso){
  const d = new Date(iso);
  if (isNaN(d.getTime())) return "Earlier";
  const day = x => x.toDateString();
  const now = new Date();
  if (day(d) === day(now)) return "Today";
  const yest = new Date(now.getTime() - 86400000);
  if (day(d) === day(yest)) return "Yesterday";
  return d.toLocaleDateString(undefined, { year:"numeric", month:"short", day:"numeric" });
}
function feedTarget(ev){
  if (!ev || !ev.object_type) return "";
  const d = (ev.detail && typeof ev.detail === "object" && !Array.isArray(ev.detail)) ? ev.detail : {};
  const label = d.part_number || d.name || d.filename || "";
  const itemLink = (id, l) => "<a href='#/items/" + esc(id) + "'>" + (l ? esc(l) : "an item") + "</a>";
  if (ev.object_type === "item" && ev.object_id) return itemLink(ev.object_id, label);
  if (ev.object_type === "approval" || ev.object_type === "approval_request")
    return d.item_id ? itemLink(d.item_id, d.part_number) : "an approval";
  if (ev.object_type === "project" && ev.object_id && PMAP[ev.object_id])
    return "<a href='#/projects/" + esc(ev.object_id) + "'>" + esc(PMAP[ev.object_id].name) + "</a>";
  if (ev.object_type === "user"){
    const u = ev.object_id ? UMAP[ev.object_id] : null;
    const n = (u && (u.display_name || u.email)) || d.display_name || d.email || "";
    return n ? esc(n) : "a user";
  }
  if (label) return esc(label);
  const noun = humanize(ev.object_type).toLowerCase();
  return (/^[aeiou]/.test(noun) ? "an " : "a ") + esc(noun);
}
function feed(events, max){
  const list = max ? (events || []).slice(0, max) : (events || []);
  if (!list.length)
    return emptyState("ic-activity", "Nothing here yet",
      "Check-ins, releases, approvals and uploads will appear in this feed.");
  let h = "<div class='feed'>", last = "";
  for (const ev of list){
    const lbl = feedDayLabel(ev.at);
    if (lbl !== last){ h += "<div class='day'>" + esc(lbl) + "</div>"; last = lbl; }
    const pairs = formatDetail(ev);
    h += "<div class='event'>" +
      "<span class='ic'>" + kindSvg(feedIcon(ev.action)) + "</span>" +
      "<div class='body'><div class='who'>" + esc(actorName(ev)) + "</div>" +
      "<div class='what'>" + eventSentence(ev) +
      (pairs.length ? " · " + detailText(pairs.slice(0, 3)) : "") + "</div>" +
      "<div class='when'>" + fmtTime(ev.at) + "</div></div></div>";
  }
  return h + "</div>";
}

// ── approvals (shared by dashboard widget, approval center, detail) ─────
// The approval requests the lists show, by id, so the decision dialog can show what a request releases.
const APPR_SEEN = {};
// The note the approval dialog adds when the request stored the documents it pins (issue #83):
// what approving will pin, and that a change since the request refuses the approval.
function approvalPinsNote(a){
  const ds = (a && a.release_documents) || [];
  if (!ds.length) return "";
  const list = ds.map(x => "<span class='mono'>" + esc(x.filename || x.part_number) + "</span> v" +
    (x.seq == null ? "?" : x.seq) + (x.shared ? " (shared)" : "")).join(", ");
  return "<p class='modal-note'>Approving also pins " + ds.length +
    (ds.length === 1 ? " document" : " documents") + ": " + list +
    ". A document added, removed or checked in since the request refuses the approval.</p>";
}
async function decideApproval(id, decision){
  const approve = decision === "approve";
  const a = APPR_SEEN[id];
  const prelim = !!a && a.release_kind === "preliminary";
  let extra;
  if (approve){
    if (a && a.release_snapshot){
      extra = "<p class='modal-note'>Approving releases these values:</p>" +
        snapshotTable(a.release_snapshot);
    } else if (a){
      extra = "<p class='modal-note'>This request has no stored values. " +
        "The release keeps the values at approval.</p>";
    }
    extra = (extra || "") + approvalPinsNote(a);
  }
  if (prelim) extra = "<p class='modal-note'>This request asks for a preliminary release. The item keeps the state that it had before the request.</p>" + (extra || "");
  const title = prelim
    ? (approve ? "Approve preliminary release" : "Reject preliminary release")
    : (approve ? "Approve release" : "Reject release");
  const f = await openModal(title,
    [{ id:"note", label:"Note (optional)", type:"textarea",
       placeholder: approve ? "e.g. meets the release criteria" : "e.g. the hole positions are wrong" }],
    { label: approve ? "Approve" : "Reject", busyLabel: approve ? "Approving…" : "Rejecting…",
      onSubmit: v => api("POST", "/approvals/" + id + "/decide", { decision, note: v.note || null }) }, extra);
  if (!f) return;
  // The approval leaves the list in place; the release itself happens on the item's page.
  if (approve) toast(prelim ? "Approved. The preliminary release is made." : "Approved. The item is released.", "ok");
  ALLITEMS = [];
  CUR_RELOAD && CUR_RELOAD();
  refreshApprovalsBadge();
}
async function refreshApprovalsBadge(kpis){
  try {
    let n = null;
    if (kpis && kpis.pending_approvals_mine != null) n = kpis.pending_approvals_mine;
    else {
      const d = await api("GET", "/approvals?status=pending&mine=true&limit=1");
      n = d.total || 0;
    }
    const b = $("nb-approvals");
    if (!b) return;
    b.textContent = n > 0 ? String(n) : "";
    b.style.display = n > 0 ? "" : "none";
  } catch(e){}
}
// Asks first (the portal has no way back), names the item and the change, and explains the
// server's refusal when the organization has no lifecycle rules. The new state shows on the item.
async function doLifecycle(id, state, it){
  const pn = (it && it.part_number) || "this item";
  const to = lifecycleLabel(state);
  const from = it && it.lifecycle_state ? lifecycleLabel(it.lifecycle_state) : "";
  const f = await openModal("Mark " + pn + " as " + state + "?", [],
    { label: "Mark " + state, busyLabel: "Saving…", onSubmit: async () => {
      try { await api("PATCH", "/items/" + id + "/lifecycle", { state }); }
      catch(e){
        if (/no lifecycle definition/i.test(e.message))
          throw new Error("This organization has no lifecycle rules set up, so items cannot change lifecycle state from here.");
        throw e;
      }
    } },
    "<p class='modal-note'>Its lifecycle state changes " + (from ? "from " + esc(from) + " " : "") + "to " + esc(to) + ".</p>");
  if (!f) return;
  ALLITEMS = [];
  CUR_RELOAD && CUR_RELOAD();
}

// ── shared data ─────────────────────────────────────────────────────────
// Item lists come from the server a page at a time (at most 200 rows). Follow
// has_more so counts, the folder tree and client-side filters see every item.
// `isCurrent` stops early when the user has moved on; `maxPages` bounds a huge
// project. Returns { items, total, complete }.
async function fetchAllItems(path, isCurrent, maxPages){
  const sep = path.includes("?") ? "&" : "?";
  const byId = new Map();
  let total = 0, complete = true;
  for (let page = 1; ; page++){
    const d = await api("GET", path + sep + "limit=200&page=" + page);
    const rows = d.items || [];
    for (const it of rows) byId.set(it.id, it);
    total = d.total != null ? d.total : byId.size;
    if (!d.has_more || !rows.length) break;
    if ((isCurrent && !isCurrent()) || page >= (maxPages || 50)){ complete = false; break; }
  }
  return { items: [...byId.values()], total: Math.max(total, byId.size), complete };
}
// Item count per project, archived items included, from one request for all
// projects. A failed request shows no counts.
async function projectItemCounts(projects){
  const out = {};
  try {
    const d = await api("GET", "/projects/item-counts");
    const counts = (d && d.item_counts) || {};
    for (const p of projects) out[p.id] = counts[p.id] != null ? counts[p.id] : 0;
  } catch(e){}
  return out;
}
function sortItems(list, key, dir){
  const m = dir === "asc" ? 1 : -1;
  const val = x => key === "_name" ? itemName(x).toLowerCase()
    : (key === "modified_at" ? (Date.parse(x[key]) || 0) : String(x[key] ?? "").toLowerCase());
  return [...list].sort((a, b) => {
    const av = val(a), bv = val(b);
    if (typeof av === "number") return (av - bv) * m;
    return av < bv ? -m : av > bv ? m : 0;
  });
}

// Sheet-metal parts carry a sheet_metal spec; the ▸ marks a flat pattern
// that can be exported.
function smBadge(it){
  if (!it.sheet_metal) return "";
  const tip = ["Sheet metal part"];
  if (it.sheet_metal_material) tip.push(it.sheet_metal_material);
  if (it.sheet_metal_thickness_mm != null) tip.push(fmtLen(it.sheet_metal_thickness_mm));
  if (it.sheet_metal_flat_pattern) tip.push("flat pattern available");
  else tip.push("no flat pattern attached yet");
  return "<span class='badge sm' title='" + esc(tip.join(" · ")) + "'>SM" +
    (it.sheet_metal_flat_pattern ? " ▸" : "") + "</span>";
}

// 3D model type column: a sheet-metal part, a solid, or not a 3D model.
function itemType(it){
  if (it.sheet_metal) return "<span class='smtype'>Sheet metal</span>";
  const k = kindInfo(it.mime_type, it.filename);
  if (k.cls === "cad" && k.label !== "G-code") return "Solid";
  return "—";
}

// ── shared item table ───────────────────────────────────────────────────
// Rows drawn by itemsTable, by id, so a row's menu can find its item in any list.
const ITEM_ROWS = new Map();
// sort = { key, dir } marks the sorted column (aria-sort) when given.
// hide, when given, is a Set of column keys left out (see ITEM_COLUMNS).
function itemsTable(list, showProject, selSet, sort, hide){
  const on = key => !(hide && hide.has(key));
  if (!on("project")) showProject = false;
  if (!list.length) return "<div class='empty'>No items match. Upload a file or create an item.</div>";
  for (const it of list) ITEM_ROWS.set(it.id, it);
  // Sort buttons only where the caller sorts (sort given); elsewhere plain headings.
  const sortTh = (key, label) => !sort ? "<th>" + label + "</th>" : "<th class='sortable' data-s='" + key + "'" +
    (sort && sort.key === key ? " aria-sort='" + (sort.dir === "asc" ? "ascending" : "descending") + "'" : "") +
    "><button type='button' class='thsort' data-fk='sort:" + key + "'>" + label + "</button></th>";
  const head = "<thead><tr>" +
    (selSet ? "<th style='width:28px'></th>" : "") +
    sortTh("_name", "Name") + (on("pn") ? sortTh("part_number", "Part number") : "") +
    (on("type") ? "<th>Type</th>" : "") +
    (showProject ? "<th>Project</th>" : "") +
    (on("state") ? "<th>State</th>" : "") + (on("version") ? "<th>Version</th>" : "") +
    (on("modified") ? sortTh("modified_at", "Modified") : "") + (on("owner") ? sortTh("owner_name", "Owner") : "") +
    (on("lock") ? "<th>Lock</th>" : "") +
    "<th style='width:32px'></th></tr></thead>";
  const rows = list.map(it => {
    const k = kindInfo(it.mime_type, it.filename);
    const nm = itemName(it);
    const type = itemType(it);
    return "<tr class='clickable" + (it.archived_at ? " archived" : "") + "' data-id='" + it.id + "'>" +
      (selSet ? "<td><input type='checkbox' data-sel='" + it.id + "' aria-label='Select " + esc(nm) + "'" +
        (selSet.has(it.id) ? " checked" : "") + " onclick='event.stopPropagation()'></td>" : "") +
      "<td><span class='namecell'><span class='thumb-sm' data-thumb='/items/" + it.id + "/thumbnail'></span>" +
        "<span class='fileicon' title='" + esc(k.label) + "'>" + k.icon + "</span>" +
        "<a class='nm' href='#/items/" + it.id + "' data-fk='item:" + it.id + "' title='" + esc(nm) + "'>" +
        esc(nm) + "</a>" + archBadge(it.archived_at) + "</span></td>" +
       (on("pn") ? "<td class='mono pn'>" + esc(it.part_number) + "</td>" : "") +
       (on("type") ? "<td class='muted'>" + [kindBadge(it.mime_type, it.filename), type === "—" ? "" : type, smBadge(it)]
         .filter(Boolean).join(" ") + "</td>" : "") +
       (showProject ? "<td class='muted'>" + esc(it._project || PMAP[it.project_id]?.name || "—") + "</td>" : "") +
      (on("state") ? "<td>" + stateBadge(it.lifecycle_state) + "</td>" : "") +
      (on("version") ? "<td style='white-space:nowrap'>" + itemVersionText(it) + "</td>" : "") +
      (on("modified") ? "<td class='muted'>" + fmtTime(it.modified_at) + "</td>" : "") +
      (on("owner") ? "<td class='muted'>" + esc(it.owner_name || "—") + "</td>" : "") +
      (on("lock") ? "<td>" + lockText(it) + "</td>" : "") +
      "<td style='text-align:right'><button class='kebab-btn' data-kb='item' data-kid='" + it.id +
        "' title='Item actions'>⋮</button></td>" +
      "</tr>";
  }).join("");
  return "<table>" + head + "<tbody>" + rows + "</tbody></table>";
}
function itemVersionText(it){
  return (it.head_version_seq != null ? "v" + it.head_version_seq : "—") +
    (it.latest_revision ? " " + revBadge(it.latest_revision) : "");
}
function lockText(it){
  return it.locked_by ? "<span style='color:var(--warn)' title='checked out'>" + kindSvg("ic-lock") + " " +
    esc(it.locked_by) + "</span>" : "";
}

// ── Items page display options (kept per browser) ──────────────────────
// view: details (table), list (compact names in columns) or tiles (cards with a large preview).
// size: preview size, s to xl. group: how rows are gathered under headings. hide: table columns left out.
const ITEM_VIEWS = [["details","Details"],["list","List"],["tiles","Tiles"]];
const ITEM_SIZES = [["s","S"],["m","M"],["l","L"],["xl","XL"]];
const ITEM_GROUPS = [["none","No grouping"],["folder","Project › folder"],["project","Project"],
  ["classification","Category"],["type","File type"],["state","State"],["owner","Owner"]];
const ITEM_COLUMNS = [["pn","Part number"],["type","Type"],["project","Project"],["state","State"],
  ["version","Version"],["modified","Modified"],["owner","Owner"],["lock","Lock"]];
function itemsViewPrefs(raw){
  let v = raw;
  if (typeof raw === "string"){ try { v = JSON.parse(raw); } catch(e){ v = null; } }
  if (!v || typeof v !== "object") v = {};
  const pick = (x, list, d) => list.some(o => o[0] === x) ? x : d;
  const cols = ITEM_COLUMNS.map(c => c[0]);
  return {
    view: pick(v.view, ITEM_VIEWS, "details"),
    size: pick(v.size, ITEM_SIZES, "m"),
    group: pick(v.group, ITEM_GROUPS, "none"),
    hide: Array.isArray(v.hide) ? [...new Set(v.hide.filter(k => cols.includes(k)))] : [],
  };
}
function loadItemsView(){
  try { return itemsViewPrefs(localStorage.getItem("pdm_items_view")); } catch(e){ return itemsViewPrefs(null); }
}
function saveItemsView(p){
  try { localStorage.setItem("pdm_items_view", JSON.stringify(itemsViewPrefs(p))); } catch(e){}
}
// The heading an item goes under. folderPath maps a folder id to "Folder / Subfolder".
function itemGroupLabel(it, by, folderPath){
  const proj = it._project || (typeof PMAP !== "undefined" && PMAP[it.project_id] && PMAP[it.project_id].name) || "No project";
  switch (by){
    case "project": return proj;
    case "folder": {
      const f = it.folder_id ? ((folderPath && folderPath[it.folder_id]) || "Unknown folder") : "";
      return f ? proj + " › " + f : proj + " › (project root)";
    }
    case "classification": return it.classification || "No category";
    case "type": return it.sheet_metal ? "Sheet metal" : kindInfo(it.mime_type, it.filename).label;
    case "state": return lifecycleLabel(it.lifecycle_state);
    case "owner": return it.owner_name || "No owner";
    default: return "";
  }
}
// Groups in name order (a project's root before its folders); items keep the order they came in.
function groupItems(list, by, folderPath){
  if (!by || by === "none") return [{ label:"", items:list }];
  const m = new Map();
  for (const it of list){
    const k = itemGroupLabel(it, by, folderPath);
    if (!m.has(k)) m.set(k, []);
    m.get(k).push(it);
  }
  const rootLast = k => k.endsWith("(project root)") ? k.replace("(project root)", "") : k + " ";
  return [...m.entries()]
    .sort((a, b) => (by === "folder" ? rootLast(a[0]).localeCompare(rootLast(b[0])) : a[0].localeCompare(b[0])))
    .map(([label, items]) => ({ label, items }));
}
// Folder paths for the projects in a list, fetched once per project and kept for a minute.
const FOLDER_PATHS = new Map();
async function itemsFolderPaths(list){
  const pids = [...new Set(list.map(it => it.project_id).filter(Boolean))];
  const out = {};
  await Promise.all(pids.map(async pid => {
    let c = FOLDER_PATHS.get(pid);
    if (!c || Date.now() - c.at > 60000){
      const folders = await api("GET", "/projects/" + pid + "/folders").then(d => d.folders || []).catch(() => null);
      if (!folders) return;
      c = { at: Date.now(), paths: Object.fromEntries(folderPathOptions(folders).filter(o => o.value).map(o => [o.value, o.label])) };
      FOLDER_PATHS.set(pid, c);
    }
    Object.assign(out, c.paths);
  }));
  return out;
}
// List and Tiles views: one card per item, the same click, menu and selection as a table row.
function itemsTiles(list, selSet, mode){
  for (const it of list) ITEM_ROWS.set(it.id, it);
  return "<div class='itiles " + (mode === "list" ? "ilist" : "igrid") + "' role='list'>" + list.map(it => {
    const k = kindInfo(it.mime_type, it.filename);
    const nm = itemName(it);
    const sel = selSet ? "<input type='checkbox' class='itsel' data-sel='" + it.id + "' aria-label='Select " + esc(nm) + "'" +
      (selSet.has(it.id) ? " checked" : "") + " onclick='event.stopPropagation()'>" : "";
    const kebab = "<button class='kebab-btn' data-kb='item' data-kid='" + it.id + "' title='Item actions'>⋮</button>";
    const name = "<a class='nm' href='#/items/" + it.id + "' data-fk='item:" + it.id + "' title='" + esc(nm) + "'>" + esc(nm) + "</a>";
    if (mode === "list")
      return "<div class='itile clickable" + (it.archived_at ? " archived" : "") + (selSet && selSet.has(it.id) ? " picked" : "") +
        "' role='listitem' data-id='" + it.id + "'>" + sel +
        "<span class='thumb-sm' data-thumb='/items/" + it.id + "/thumbnail'></span>" +
        "<span class='itx'>" + name + "<span class='mono dim pn'>" + esc(it.part_number) + "</span></span>" +
        archBadge(it.archived_at) + kebab + "</div>";
    return "<div class='itile clickable" + (it.archived_at ? " archived" : "") + (selSet && selSet.has(it.id) ? " picked" : "") +
      "' role='listitem' data-id='" + it.id + "'>" +
      "<div class='itop'>" + sel + "<div class='grow'></div>" + kebab + "</div>" +
      "<span class='thumb-sm ibig' data-thumb='/items/" + it.id + "/thumbnail'></span>" +
      "<div class='itx'>" + name +
        "<div class='mono dim pn'>" + esc(it.part_number) + "</div>" +
        "<div class='imeta'>" + kindBadge(it.mime_type, it.filename) + smBadge(it) + stateBadge(it.lifecycle_state) +
          "<span class='dim'>" + itemVersionText(it) + "</span>" + archBadge(it.archived_at) + "</div>" +
        (it.locked_by ? "<div class='imeta'>" + lockText(it) + "</div>" : "") +
      "</div></div>";
  }).join("") + "</div>";
}
// The display menu on the Items page: view, preview size, grouping and table columns.
function itemsDisplayBar(p){
  const seg = (attr, list, cur, label) => "<div class='seg' role='group' aria-label='" + label + "'>" +
    list.map(([v, l]) => "<button type='button' data-fk='" + attr + ":" + v + "' data-" + attr + "='" + v + "' aria-pressed='" + (cur === v) + "'" +
      (cur === v ? " class='on'" : "") + ">" + l + "</button>").join("") + "</div>";
  return "<div class='row idisp' style='margin-bottom:8px'>" +
    "<span class='dim'>View</span>" + seg("iv", ITEM_VIEWS, p.view, "View") +
    "<span class='dim'>Preview size</span>" + seg("isz", ITEM_SIZES, p.size, "Preview size") +
    "<label class='dim' for='igroup'>Group by</label><select id='igroup'>" +
      ITEM_GROUPS.map(([v, l]) => "<option value='" + v + "'" + (p.group === v ? " selected" : "") + ">" + l + "</option>").join("") +
    "</select>" +
    (p.view === "details" ?
      "<details class='icols'><summary>Columns</summary><div class='icolsmenu'>" +
        ITEM_COLUMNS.map(([k, l]) => "<label><input type='checkbox' data-fk='icol:" + k + "' data-icol='" + k + "'" +
          (p.hide.includes(k) ? "" : " checked") + "> " + l + "</label>").join("") +
      "</div></details>" : "") +
    "</div>";
}

function wireItemTable(container, opts){
  container.querySelectorAll("tr.clickable, .itile.clickable").forEach(tr => {
    tr.addEventListener("click", e => {
      // The name is a real link: Ctrl/Cmd/Shift-click opens it in a new tab or window.
      const a = e.target.closest && e.target.closest("a[href]");
      if (a && (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey)) return;
      if (a) e.preventDefault();
      openDetail(tr.dataset.id);
    });
    tr.addEventListener("contextmenu", e => {
      e.preventDefault();
      const it = (opts.findItem ? opts.findItem(tr.dataset.id) : null) ||
        (ROUTE._items || ALLITEMS).find(x => x.id === tr.dataset.id) || ITEM_ROWS.get(tr.dataset.id);
      if (it) showCtxMenu(e.clientX, e.clientY, it);
    });
  });
  if (opts.onSort) container.querySelectorAll("th.sortable").forEach(th =>
    th.addEventListener("click", () => opts.onSort(th.dataset.s)));
  if (opts.onSel) container.querySelectorAll("[data-sel]").forEach(cb =>
    cb.addEventListener("change", () => {
      if (cb.checked) opts.selSet.add(cb.dataset.sel); else opts.selSet.delete(cb.dataset.sel);
      opts.onSel();
    }));
  wireKebabs(container);
}
function openDetail(id){ go("detail", { id, origin: ROUTE.name === "explorer" ? "explorer" : ROUTE.name,
  _epid: ROUTE.pid || null, _back: routeToHash() }); }

// ── item actions menus (right-click and ⋮ share one list) ───────────────
// The item a menu acts on: the open item page, a loaded list row, or a fresh fetch (Items, Search and
// the Dashboard keep no row cache, so their menus used to do nothing or guess the archived state).
function cachedItem(id){
  if (ROUTE.name === "detail" && DETAIL.id === id && DETAIL.data && DETAIL.data.item) return DETAIL.data.item;
  return (ROUTE._items || []).find(x => x.id === id) || ALLITEMS.find(x => x.id === id) || null;
}
async function menuItem(id){
  return cachedItem(id) || (await api("GET", "/items/" + id)).item;
}
// Hard delete of a project or an item needs the role the server names (PDM_HARD_DELETE_ROLE).
function canHardDelete(){ return isRole((ME && ME.hard_delete_role) || "editor"); }
// Filtered by role (viewers browse and download; editors change) and by state. On the item's own
// page the header already offers opening, uploading and releasing. `handoffs` is the item's open
// handoff request, when the caller loaded it (issue #189).
function itemMenuEntries(it, handoffs){
  const ed = isRole("editor"), pid = it._project_id || it.project_id || ROUTE.pid;
  const onPage = ROUTE.name === "detail" && DETAIL.id === it.id;
  const entries = [];
  if (!onPage){
    entries.push({ label:"Open details", key:"↵", act: () => openDetail(it.id) });
    // The quick preview needs a stored file to show; an item without a version has none.
    if (it.head_version_seq) entries.push({ label:"Preview", act: () => quickPreview(it.id) });
  }
  if (it.head_version_seq) entries.push({ label:"Download latest", act: () => downloadLatest(it) });
  const editor = webEditorFor(it.mime_type, it.filename);
  if (it.head_version_seq && editor) entries.push({ label:"Open in " + editor.label + " (web)", act: () => openWebEditor(it.id) });
  if (it.head_version_seq && ed && convertibleByName(it.filename) && toolOn("dutchman"))
    entries.push({ label:"Import to SolidCraft (Dutchman)", act: () => importItemHead(it) });
  if (it.locked_by && it.locked_by === myName()) entries.push({ label:"Undo checkout", act: () => doUndo(it.id, it) });
  else if (ed && !it.locked_by && !it.archived_at) entries.push({ label:"Check out", act: () => doCheckout(it.id, it) });
  // Handoff requests (issue #189): someone else holds the check-out and nobody asked yet; or you
  // hold it and a request waits for your answer.
  const handoff = openHandoff(handoffs);
  if (it.locked_by && it.locked_by === myName() && handoff && handoff.holder_id === myId())
    entries.push({ label:"Handoff request — answer…", act: () => doHandoffReply(handoff) });
  else if (it.locked_by && it.locked_by !== myName() && !handoff)
    entries.push({ label:"Request handoff…", act: () => doHandoffRequest(it) });
  if (ed && !onPage && !it.archived_at) entries.push({ label:"Open to check in a new version", act: () => openDetail(it.id) });
  if (!ed) return entries;
  entries.push("sep");
  entries.push({ label:"Rename…", act: () => doRenameItem(it.id, it) });
  entries.push({ label:"Move to folder…", act: () => moveItems(pid, [it.id], [it]) });
  entries.push({ label:"Assign owner…", act: () => assignOwner([it.id], [it]) });
  if (pid){
    const mainId = PMAP[pid] && PMAP[pid].main_assembly_id;
    entries.push(mainId === it.id
      ? { label:"Unset main assembly", act: () => setMainAssembly(pid, null) }
      : { label:"Set as main assembly", act: () => setMainAssembly(pid, it.id) });
  }
  if (!onPage && !it.archived_at) entries.push({ label:"Open to release", act: () => openDetail(it.id) });
  if (!it.archived_at && it.lifecycle_state === "released")
    entries.push({ label:"Mark obsolete…", act: () => doLifecycle(it.id, "obsolete", it) });
  entries.push("sep");
  entries.push({ label: it.archived_at ? "Unarchive" : "Archive", act: () => doArchiveItem(it.id, it) });
  if (canHardDelete()) entries.push({ label:"Delete…", danger:true, act: () => doDeleteItem(it.id, it) });
  return entries;
}
// Menu items are buttons: arrow keys move, Escape closes and returns focus to what opened the menu.
function showMenu(m, entries, trigger, place){
  const cls = m.id === "ctxmenu" ? "ci" : "ki";
  m.setAttribute("role", "menu");
  m.innerHTML = entries.length ? entries.map((en, i) => en === "sep" ? "<div class='sep' role='separator'></div>" :
    "<button type='button' role='menuitem' class='" + cls + (en.danger ? " danger" : "") + "' data-i='" + i + "'><span>" +
    esc(en.label) + "</span>" + (en.key ? "<span class='k'>" + esc(en.key) + "</span>" : "") + "</button>").join("")
    : "<div class='ki-note dim'>Your role can view this but not change it.</div>";
  m.classList.remove("hidden");
  m._trigger = trigger || null;
  place(m);
  const btns = [...m.querySelectorAll("button[role=menuitem]")];
  const close = refocus => { m.classList.add("hidden"); if (refocus && m._trigger && m._trigger.isConnected) m._trigger.focus(); };
  m.onclick = e => { const b = e.target.closest("button[data-i]"); if (!b) return;
    const en = entries[+b.dataset.i]; close(true); if (en && en.act) en.act(); };
  m.onkeydown = e => {
    const i = btns.indexOf(document.activeElement);
    if (e.key === "ArrowDown" || e.key === "ArrowUp"){
      e.preventDefault();
      const n = btns.length; if (!n) return;
      btns[((i < 0 ? (e.key === "ArrowDown" ? -1 : 0) : i) + (e.key === "ArrowDown" ? 1 : n - 1)) % n].focus();
    } else if (e.key === "Home" || e.key === "End"){ e.preventDefault(); if (btns.length) btns[e.key === "Home" ? 0 : btns.length - 1].focus(); }
    else if (e.key === "Escape"){ e.preventDefault(); e.stopPropagation(); close(true); }
    else if (e.key === "Tab") close(true);
  };
  if (btns.length) btns[0].focus();
}
function showCtxMenu(x, y, it, trigger, handoffs){
  hideKebab();
  showMenu($("ctxmenu"), itemMenuEntries(it, handoffs), trigger || document.activeElement, m => {
    const r = m.getBoundingClientRect();
    m.style.left = Math.max(4, Math.min(x, innerWidth - r.width - 8)) + "px";
    m.style.top = Math.max(4, Math.min(y, innerHeight - r.height - 8)) + "px";
  });
}
// Closing a menu (or opening another) also cancels one still waiting for its item to load.
function hideCtx(){ MENU_SEQ.n++; $("ctxmenu").classList.add("hidden"); }
const MENU_SEQ = { n: 0 };
document.addEventListener("click", e => { if (!e.target.closest("#ctxmenu")) hideCtx(); });
document.addEventListener("scroll", hideCtx, true);
window.addEventListener("resize", hideCtx);
// Item rows whose list keeps no row cache: the row's own handler shows nothing, so the menu is shown
// here from the item fetched by id. The capture-phase hide stops a menu from another row lingering.
document.addEventListener("contextmenu", () => hideCtx(), true);
document.addEventListener("contextmenu", async e => {
  const tr = e.target.closest && e.target.closest("tr.clickable[data-id]");
  if (!tr || !tr.querySelector("button.kebab-btn[data-kb='item']")) return;
  if (!$("ctxmenu").classList.contains("hidden")) return;
  e.preventDefault();
  const x = e.clientX, y = e.clientY, kb = tr.querySelector("button.kebab-btn"), seq = MENU_SEQ.n;
  let it, handoffs;
  try {
    // The handoff requests load with the item, so the menu can offer the holder's answer (issue #189).
    [it, handoffs] = await Promise.all([menuItem(tr.dataset.id), handoffsOf(tr.dataset.id)]);
  }
  catch(err){ toast("Could not load the item's actions: " + err.message, "err"); return; }
  if (seq === MENU_SEQ.n && tr.isConnected) showCtxMenu(x, y, it, kb, handoffs);
});

// ── kebab (⋮) menu: the item actions above, or edit / archive / delete for projects ──
async function openKebabMenu(ev, id, kind){
  ev.stopPropagation();
  const trigger = ev.currentTarget;
  const m = $("kebabmenu");
  if (!m.classList.contains("hidden") && m._trigger === trigger){ hideKebab(); return; }
  hideCtx();
  let entries;
  if (kind === "proj"){
    const p = PMAP[id];
    entries = !isRole("editor") ? [] : [
      { label: "Edit", act: () => doEditProject(id) },
      { label: p && p.archived_at ? "Unarchive" : "Archive", act: () => doArchiveProject(id) },
      "sep",
      ...(canHardDelete() ? [{ label: "Delete…", danger: true, act: () => doDeleteProject(id) }] : []),
    ];
  } else {
    const seq = MENU_SEQ.n;
    let it, handoffs;
    try {
      // The handoff requests load with the item, so the menu can offer the holder's answer (issue #189).
      [it, handoffs] = await Promise.all([menuItem(id), handoffsOf(id)]);
    }
    catch(e){ toast("Could not load the item's actions: " + e.message, "err"); return; }
    if (seq !== MENU_SEQ.n || !trigger.isConnected) return;   // closed or left meanwhile
    entries = itemMenuEntries(it, handoffs);
  }
  showMenu(m, entries, trigger, menu => {
    const r = trigger.getBoundingClientRect();
    const left = Math.max(6, Math.min(r.right - menu.offsetWidth, innerWidth - menu.offsetWidth - 6));
    let top = r.bottom + 4;
    if (top + menu.offsetHeight > innerHeight - 6) top = Math.max(6, r.top - menu.offsetHeight - 4);
    menu.style.left = left + "px";
    menu.style.top = top + "px";
  });
}
function hideKebab(){ MENU_SEQ.n++; const m = $("kebabmenu"); if (m) m.classList.add("hidden"); }
function wireKebabs(container){
  container.querySelectorAll("button.kebab-btn[data-kid]").forEach(b => {
    b.setAttribute("aria-haspopup", "menu");
    if (!b.getAttribute("aria-label")) b.setAttribute("aria-label", b.title || "Actions");
    b.addEventListener("click", e => openKebabMenu(e, b.dataset.kid, b.dataset.kb || "item"));
  });
}
document.addEventListener("click", e => {
  if (!e.target.closest("#kebabmenu") && !e.target.closest("button.kebab-btn")) hideKebab();
});
// "End" buttons on queued or running tasks: task menu, dashboard Active jobs, Jobs page.
document.addEventListener("click", e => {
  const b = e.target.closest("button[data-jend]");
  if (b) endJob(b.dataset.jend, b);
});
document.addEventListener("keydown", e => { if (e.key === "Escape"){ hideKebab(); hideCtx(); } });
document.addEventListener("scroll", hideKebab, true);

// Archive and unarchive run at once and offer Undo (archived items leave the lists). `item`, when the
// caller has it, says which way to go; otherwise the item is looked up so the state is never guessed.
async function doArchiveItem(id, item){
  let it = item;
  if (!it){
    try { it = await menuItem(id); }
    catch(e){ toast("Could not archive the item: " + e.message, "err"); return; }
  }
  const was = !!it.archived_at, pn = it.part_number || "the item";
  try {
    await api("PATCH", "/items/" + id + (was ? "/unarchive" : "/archive"));
    ALLITEMS = [];
    CUR_RELOAD && CUR_RELOAD();
    const now = Object.assign({}, it, { archived_at: was ? null : new Date().toISOString() });
    toast((was ? "Unarchived " : "Archived ") + pn, "ok",
      { action: { label:"Undo", run: () => doArchiveItem(id, now) } });
  } catch(e){ toast("Could not " + (was ? "unarchive " : "archive ") + pn + ": " + e.message, "err"); }
}
// Deleting cannot be undone: the dialog names the item and what goes with it, asks for its part
// number, and keeps a wrong entry or a server error in the dialog.
async function doDeleteItem(id, item){
  let it = item;
  if (!it){
    try { it = await menuItem(id); }
    catch(e){ toast("Could not delete the item: " + e.message, "err"); return; }
  }
  const pn = it.part_number || "", n = Number(it.head_version_seq) || 0;
  const what = n ? "the item and its " + n + (n === 1 ? " version" : " versions") : "the item";
  const ok = await openModal("Delete " + pn + (it.description ? " (" + it.description + ")" : "") + "?", [
    { id:"confirm", label:"Type " + pn + " to confirm", required:true, autocomplete:"off" }
  ], { label:"Delete item", busyLabel:"Deleting…", danger:true, onSubmit: async v => {
    if (v.confirm.trim().toUpperCase() !== pn.toUpperCase())
      throw Object.assign(new Error("Type " + pn + " exactly to confirm."), { field:"confirm" });
    await api("DELETE", "/items/" + id);
  } }, "<p class='modal-note'>Deletes " + esc(what) + ". This cannot be undone." +
    (it.latest_revision ? " It has released revision " + esc(it.latest_revision) + "." : "") + "</p>");
  if (!ok) return;
  ALLITEMS = [];
  if (ROUTE.name === "detail" && DETAIL.id === id){
    toast("Deleted " + pn, "ok");
    go(ROUTE.origin || "dashboard", { pid: ROUTE._epid || undefined });
  } else CUR_RELOAD && CUR_RELOAD();
}
async function doArchiveProject(id, project){
  const p = project || PMAP[id] || { id, name: "the project" };
  const was = !!p.archived_at;
  try {
    await api("PATCH", "/projects/" + id + (was ? "/unarchive" : "/archive"));
    await loadCommon();
    CUR_RELOAD && CUR_RELOAD();
    const now = Object.assign({}, p, { archived_at: was ? null : new Date().toISOString() });
    toast((was ? "Unarchived project " : "Archived project ") + p.name, "ok",
      { action: { label:"Undo", run: () => doArchiveProject(id, now) } });
  } catch(e){ toast("Could not " + (was ? "unarchive " : "archive ") + "project " + p.name + ": " + e.message, "err"); }
}
function loadImg(src){ return new Promise((res, rej) => { const im = new Image();
  im.onload = () => res(im); im.onerror = () => rej(new Error("could not load image")); im.src = src; }); }
function drawJpeg(img, w, h, q){ const c = document.createElement("canvas"); c.width = w; c.height = h;
  const g = c.getContext("2d");
  // JPEG has no transparency. White is the matte of the file, not a theme color.
  g.fillStyle = "white"; g.fillRect(0, 0, w, h); g.drawImage(img, 0, 0, w, h);
  return c.toDataURL("image/jpeg", q); }
// Fit inside the project card at 2× (about 400×100 CSS px). Same frame as the server.
// Never upscales. Keep this in step with COVER_MAX_W / COVER_MAX_H in project_image.rs.
function coverFitSize(w, h){
  w = w || 1; h = h || 1;
  const s = Math.min(1, 800 / w, 200 / h);
  return { w: Math.max(1, Math.round(w * s)), h: Math.max(1, Math.round(h * s)) };
}
async function coverFromFile(file){
  const target = 80000;
  const url = URL.createObjectURL(file);
  let img;
  try { img = await loadImg(url); } finally { URL.revokeObjectURL(url); }
  let size = coverFitSize(img.naturalWidth, img.naturalHeight);
  for (let q = 0.8; q >= 0.35; q -= 0.15) {
    const data = drawJpeg(img, size.w, size.h, q);
    if (data.length <= target) return data;
  }
  size = coverFitSize(Math.round(size.w * 0.6), Math.round(size.h * 0.6));
  const data = drawJpeg(img, size.w, size.h, 0.5);
  if (data.length > target) throw new Error("image is still too large after resizing");
  return data;
}
async function doEditProject(id){
  const p = PMAP[id];
  let coverData = null;
  let coverDirty = false;
  const hasCover = !!(p && p.has_image);
  const coverHtml =
    "<div class='modal-field' style='margin-bottom:12px'>" +
      "<label>Cover image</label>" +
      "<div class='coverpick'>" +
        "<img id='covprev' class='cover-prev' alt='' style='display:none'>" +
        "<div class='cover-actions'>" +
          "<input type='file' id='covfile' accept='image/png,image/jpeg,image/webp,image/gif'>" +
          "<button type='button' id='covrm' class='link' " +
            (hasCover ? "" : "style='display:none'") + ">Remove</button>" +
        "</div>" +
      "</div>" +
    "</div>";
  const modal = openModal("Edit project", [
    { id:"name", label:"Name", required:true, placeholder:"e.g. Structural Frames",
      value: p ? p.name : "" },
    { id:"description", label:"Description", placeholder:"optional",
      value: p ? (p.description || "") : "" }
  ], { label:"Save changes", busyLabel:"Saving…", onSubmit: async f => {
    const body = { name: f.name, description: f.description || null };
    if (coverDirty) body.image_data = coverData === null ? "" : coverData;
    // The dialog holds its fields while the request runs. The cover controls are held here.
    const held = [fileIn, rmBtn].filter(c => c && !c.disabled);
    for (const c of held) c.disabled = true;
    try {
      await api("PATCH", "/projects/" + id, body);
      if (coverDirty) dropThumb("/projects/" + id + "/cover");
    }
    finally { for (const c of held) c.disabled = false; }
  } }, coverHtml);
  const prev = $("covprev"), fileIn = $("covfile"), rmBtn = $("covrm");
  const show = src => {
    if (!prev) return;
    if (src){ prev.src = src; prev.style.display = ""; }
    else { prev.removeAttribute("src"); prev.style.display = "none"; }
  };
  if (prev){
    if (hasCover) thumbUrl("/projects/" + id + "/cover").then(u => { if (u && !coverDirty) show(u); });
    prev.onerror = () => show(null);
    fileIn.onchange = async () => {
      const file = fileIn.files[0]; if (!file) return;
      fileIn.disabled = true;
      try { coverData = await coverFromFile(file); coverDirty = true; show(coverData);
        rmBtn.style.display = ""; }
      catch(e){ toast("Image: " + e.message, "err"); }
      finally { fileIn.disabled = false; }
    };
    rmBtn.onclick = () => { coverData = null; coverDirty = true; show(null);
      fileIn.value = ""; rmBtn.style.display = "none"; };
  }
  const f = await modal;
  if (!f) return;
  toast("Project updated", "ok");
  await loadCommon().catch(() => {});
  CUR_RELOAD && CUR_RELOAD();
}
// Deleting a project takes its items with it, so the user types the project's name.
async function doDeleteProject(id){
  if (!PMAP[id]) await loadCommon().catch(() => {});
  const p = PMAP[id];
  // Never ask for a name the dialog cannot show.
  if (!p || !String(p.name || "").trim()){
    toast("Could not delete the project: it is no longer in the list. Reload, then try again.", "err"); return;
  }
  const n = await api("GET", "/projects/" + id + "/items?limit=1&include_archived=true")
    .then(d => d.total).catch(() => null);
  const items = n == null ? "all its items" : n === 1 ? "its 1 item" : "its " + n + " items";
  const ok = await openModal("Delete project " + p.name + "?", [
    { id:"confirm", label:"Type the project name to confirm", required:true, autocomplete:"off" }
  ], { label:"Delete project", busyLabel:"Deleting…", danger:true, onSubmit: async v => {
    if (v.confirm.trim() !== p.name.trim())
      throw Object.assign(new Error("Type " + p.name + " exactly to confirm."), { field:"confirm" });
    await api("DELETE", "/projects/" + id);
  } }, "<p class='modal-note'>Deletes the project and " + esc(items) +
    ", with all their versions and files. This cannot be undone.</p>");
  if (!ok) return;
  ALLITEMS = [];
  await loadCommon().catch(() => {});
  if (ROUTE.name === "explorer" && ROUTE.pid === id){ toast("Deleted project " + p.name, "ok"); go("projects"); }
  else CUR_RELOAD && CUR_RELOAD();
}

// ── project main assembly ───────────────────────────────────────────────
// The project cover, in order: the main assembly's thumbnail, the uploaded cover,
// then a collage of a few item thumbnails. At most four, matching PROJECT_COLS in pdm-db.
// `cls` is the sizing class (explorer-cover / pcard-cover).
function projectCover(p, cls){
  if (!p) return "";
  if (p.main_assembly_id)
    return "<span class='" + cls + " pcov' data-thumb='/items/" + p.main_assembly_id + "/thumbnail'></span>";
  if (p.has_image)
    return "<img class='" + cls + "' alt='' loading='lazy' data-cover='/projects/" + p.id + "/cover'>";
  const ids = [];
  if (Array.isArray(p.cover_item_ids)){
    for (const id of p.cover_item_ids){
      if (ids.length >= 4) break;
      if (typeof id === "string" &&
          /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(id) &&
          !ids.includes(id))
        ids.push(id);
    }
  }
  if (!ids.length) return "";
  const cells = ids.map(id =>
    "<span class='pcov-cell' data-thumb='/items/" + id + "/thumbnail'></span>").join("");
  return "<span class='" + cls + " pcov pcov-collage' data-n='" + ids.length + "' aria-hidden='true'>" +
    cells + "</span>";
}
async function setMainAssembly(pid, itemId){
  if (!pid){ toast("Open a project first", "err"); return; }
  try {
    const d = await api("PUT", "/projects/" + pid + "/main-assembly", { item_id: itemId || null });
    const upd = d.project;
    if (PMAP[pid]) PMAP[pid] = upd;
    const ix = PROJECTS.findIndex(x => x.id === pid);
    if (ix >= 0) PROJECTS[ix] = upd;
    toast(itemId ? "Main assembly set" : "Main assembly cleared", "ok");
    ALLITEMS = []; ALLITEMS_AT = 0;
    CUR_RELOAD && CUR_RELOAD();
  } catch(e){ toast("Main assembly: " + e.message, "err"); }
}
async function chooseMainAssembly(pid){
  const p = PMAP[pid] || {};
  let items = (ROUTE._items || []).filter(i => !i.archived_at);
  if (!items.length){
    try {
      const d = await fetchAllItems("/projects/" + pid + "/items");
      items = d.items.filter(i => !i.archived_at);
    } catch(e){ toast("Load items: " + e.message, "err"); return; }
  }
  if (!items.length){ toast("No items in this project yet", "err"); return; }
  items = items.slice().sort((a, b) =>
    ((b.classification === "ASM") - (a.classification === "ASM")) ||
    a.part_number.localeCompare(b.part_number));
  const opts = items.map(i => ({ value: i.id,
    label: "[" + i.classification + "] " + i.part_number + " · " + (i.description || "(no description)") }));
  const f = await openModal("Main assembly", [
    { id:"item", label:"Item to build the BOM from", type:"select",
      options: opts, value: p.main_assembly_id || "" }
  ], "Set as main assembly");
  if (!f) return;
  await setMainAssembly(pid, f.item || null);
}

// ── item actions (shared) ───────────────────────────────────────────────
// A second click while the request runs does nothing. The lock shows on the row or page, so a
// checkout has no toast; undoing one offers Undo.
async function doCheckout(id, item){
  if (doCheckout.busy.has(id)) return;
  doCheckout.busy.add(id);
  const pn = ((item || cachedItem(id) || {}).part_number) || "the item";
  try {
    await api("POST", "/items/" + id + "/checkout", { workstation: location.hostname });
    if (ROUTE.name === "detail" && DETAIL.id === id) render(false);
    else CUR_RELOAD && CUR_RELOAD();
  } catch(e){ toast("Could not check out " + pn + ": " + e.message, "err"); }
  finally { doCheckout.busy.delete(id); }
}
doCheckout.busy = new Set();
// The lease calls name this computer, so the server matches the lease holder (see lockHeldError).
function workstationQuery(){ return "workstation=" + encodeURIComponent(location.hostname); }
// The same user's lease on another computer. The user takes it over on purpose: the dialog asks
// first, and says that unsaved work on that computer is not checked in.
async function takeOverLease(itemId, lock){
  const ws = (lock && lock.workstation) || "another computer";
  const ok = await openModal("Take over the lease from " + ws + "?", [],
    { label: "Take over", busyLabel: "Taking over…", onSubmit: async () => {
      await api("DELETE", "/items/" + itemId + "/checkout?" + workstationQuery() + "&force=true");
      await api("POST", "/items/" + itemId + "/checkout", { workstation: location.hostname });
      return true; } },
    "<p class='modal-note'>Unsaved work on that computer is not checked in.</p>");
  if (!ok) return;
  toast("Lease taken over from " + ws, "ok");
  CUR_RELOAD && CUR_RELOAD();
}
// An admin ends another user's lease. The dialog asks first and names the holder; the reason goes
// into the audit log (the server requires it for this case).
async function releaseLease(itemId, lock){
  const who = lockName(lock) || "another user";
  const ok = await openModal("Release the lease held by " + who + "?", [
    { id:"reason", label:"Reason (goes into the audit log)", required:true,
      placeholder:"e.g. the holder is on leave, the part is needed now" }
  ], { label: "Release lease", danger: true, busyLabel: "Releasing…", onSubmit: async f => {
      await api("DELETE", "/items/" + itemId + "/checkout?" + workstationQuery() +
        "&force=true&reason=" + encodeURIComponent(f.reason));
      return true; } },
    "<p class='modal-note'>Unsaved work on their computer is not checked in.</p>");
  if (!ok) return;
  toast("Lease released", "ok");
  CUR_RELOAD && CUR_RELOAD();
}
async function doUndo(id, item){
  if (doUndo.busy.has(id)) return;
  doUndo.busy.add(id);
  const it = item || cachedItem(id), pn = (it && it.part_number) || "the item";
  try {
    await api("DELETE", "/items/" + id + "/checkout?" + workstationQuery());
    if (ROUTE.name === "detail" && DETAIL.id === id) render(false);
    else CUR_RELOAD && CUR_RELOAD();
    toast("Lock ended for " + pn, "ok", { action: { label:"Undo", run: () => doCheckout(id, it) } });
  } catch(e){ toast("Could not end the lock on " + pn + ": " + e.message, "err"); }
  finally { doUndo.busy.delete(id); }
}
doUndo.busy = new Set();

// ── handoff requests (issue #189) ─────────────────────────────────────────
// Ask the holder of a check-out to hand the item over. The holder sees the request on the item
// page, by mail, and as a live hint; they answer it, check in, or end the lock instead. The
// request also goes out as a webhook message to the organization's endpoints.
async function handoffsOf(id){
  try { return (await api("GET", "/items/" + id + "/handoffs")).requests || []; }
  catch(e){ return []; }
}
// The open request of a list of handoff requests, or null. An item has at most one open request.
function openHandoff(requests){
  return (requests || []).find(r => r.status === "open") || null;
}
// "Request handoff…": a message for the holder, then the request. The server refuses a second
// open request for the item, so the dialog shows the refusal as it is.
async function doHandoffRequest(it){
  const pn = (it && it.part_number) || "the item";
  const f = await openModal("Request a handoff of " + pn, [
    { id:"msg", label:"Message for the holder", type:"textarea", placeholder:"Why do you need it? (optional)" }
  ], { label:"Send request", busyLabel:"Sending…", onSubmit: async vals => {
    return await api("POST", "/items/" + it.id + "/handoff", { message: vals.msg || "" });
  } });
  if (!f) return;
  toast("Handoff requested. The holder is notified in the portal" +
    (f.emailed ? " and by mail" : "") + ".", "ok", 8000);
  CUR_RELOAD && CUR_RELOAD();
}
// "Answer…": the holder replies to an open request.
async function doHandoffReply(request){
  const f = await openModal("Handoff request from " + request.requested_by_name, [
    { id:"answer", label:"Your answer", type:"textarea", required:true,
      placeholder:"e.g. I'll check it in within the hour" }
  ], { label:"Send answer", busyLabel:"Sending…", onSubmit: async vals => {
    return await api("POST", "/items/" + request.item_id + "/handoffs/" + request.id + "/reply",
      { answer: vals.answer });
  } },
  "<div class='modal-note'>Their message: " +
    (request.message ? esc(request.message) : "—") + "</div>");
  if (!f) return;
  toast("Answer sent", "ok");
  CUR_RELOAD && CUR_RELOAD();
}
// The requester withdraws their own open request.
async function doHandoffCancel(request){
  const done = await openModal("Cancel the handoff request?", [],
    { label:"Cancel request", danger:true, busyLabel:"Cancelling…", onSubmit: async () => {
      await api("DELETE", "/items/" + request.item_id + "/handoffs/" + request.id);
      return true;
    } });
  if (!done) return;
  toast("Handoff request cancelled", "ok");
  CUR_RELOAD && CUR_RELOAD();
}
// The open handoff requests of the item, as a banner on the item page: the holder answers, the
// requester can cancel, anyone else sees the ask. "" when there is none.
function handoffBannerHtml(requests){
  const r = openHandoff(requests);
  if (!r) return "";
  let msg = "🤝 " + esc(r.requested_by_name) + " asked for a handoff of this item";
  if (r.message) msg += ": “" + esc(r.message) + "”";
  let buttons = "";
  if (r.holder_id === myId()) buttons = "<button class='small' id='dhandoff-reply'>Answer…</button>";
  else if (r.requested_by === myId())
    buttons = "<button class='small' id='dhandoff-cancel'>Cancel request</button>";
  return "<div class='banner' role='status' style='margin-bottom:8px'>" +
    "<span style='flex:1 1 16rem'>" + msg + "</span>" + buttons + "</div>";
}
// The holder of a new handoff request is told, wherever they are in the app. The live hint does
// not name the holder, so the item's open requests are read to find out. Anyone else gets nothing.
async function notifyHandoff(itemId){
  const requests = await handoffsOf(itemId);
  const r = openHandoff(requests);
  if (!r || r.holder_id !== myId()) return;
  toast("🤝 " + r.requested_by_name + " asked you for a handoff of " +
    (r.part_number || itemId) + ".", "ok",
    { ms: 12000, action: { label: "Open", run: () => openDetail(itemId) } });
}
async function saveVersionBlob(v, fallbackName){
  const buf = await api("GET", "/versions/" + v.id + "/blob");
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([buf]));
  a.download = fallbackName || ("version-" + v.seq);
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 4000);
}
// Bulk export of flat patterns: one DXF per sheet-metal part plus a
// manifest.json that reports which parts had no pattern yet.
async function exportFlatPatterns(ids){
  if (!ids.length) return toast("Select items to export first", "err");
  try {
    const buf = await api("GET", "/sheet-metal/flat-patterns?items=" + ids.join(","));
    const a = document.createElement("a");
    a.href = URL.createObjectURL(new Blob([buf], { type: "application/zip" }));
    a.download = "flat-patterns.zip";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 4000);
    toast("Flat patterns exported (" + ids.length + " item(s)). The manifest.json file lists any parts without a flat pattern.", "ok");
  } catch(e){ toast("Could not export the flat patterns: " + e.message, "err"); }
}

// ── Package for production (issue #187) ──────────────────────────────────
// One ZIP of the chosen formats for a list of items (or an assembly and its
// children), with a manifest.json naming every file's part number, revision,
// version and SHA-256. Missing STEP and flat-pattern outputs are generated by
// the worker when the server may run them (the manifest lists the queued
// jobs); everything else is reported missing with its reason.

// The request body of POST /packages from the dialog's controls. Pure, so the
// UI tests can check it without a server. An empty formats list is left empty:
// the dialog refuses it before sending (the server defaults to the native
// files for API clients that send none).
function packageRequestBody(ids, controls){
  const formats = [];
  if (controls.native) formats.push("native");
  if (controls.step) formats.push("step");
  if (controls.pdf) formats.push("pdf");
  if (controls.dxf) formats.push("dxf");
  return {
    items: ids,
    formats,
    version: controls.version === "released" ? "released" : "latest",
    include_children: !!controls.includeChildren,
  };
}

// The toast line from the x-package-summary header the server sends with the
// ZIP: "items=3;files=7;queued=1;missing=2;bytes=12345".
function packageSummaryText(header){
  const p = {};
  for (const kv of String(header || "").split(";")){
    const i = kv.indexOf("=");
    if (i > 0) p[kv.slice(0, i)] = Number(kv.slice(i + 1)) || 0;
  }
  let text = "Package built: " + (p.items || 0) + " item(s) · " + (p.files || 0) + " file(s).";
  if (p.queued)
    text += " " + p.queued + " output(s) are being generated in the background — build the package again once they finish.";
  if (p.missing)
    text += " " + p.missing + " output(s) are missing — manifest.json lists what and why.";
  return text;
}

// The Package dialog: the formats, the version policy and whether to follow an
// assembly's children, then the ZIP download. `opts.assembly` pre-ticks the
// children box for an assembly item. The build sends the request itself (not
// through api()) so the summary header can be read; a refusal (a released-only
// package meeting an unreleased item) shows in the dialog.
async function openPackageDialog(ids, opts){
  opts = opts || {};
  if (!ids.length){ toast("Select items to package first", "err"); return; }
  const extra =
    "<div class='modal-field'><label>Formats</label>" +
    "<div class='row' style='gap:14px;flex-wrap:wrap;margin:0'>" +
    "<label style='display:inline-flex;gap:5px;align-items:center'><input type='checkbox' id='pkg-f-native' checked> Native files</label>" +
    "<label style='display:inline-flex;gap:5px;align-items:center'><input type='checkbox' id='pkg-f-step'> STEP models</label>" +
    "<label style='display:inline-flex;gap:5px;align-items:center'><input type='checkbox' id='pkg-f-pdf'> PDF drawings</label>" +
    "<label style='display:inline-flex;gap:5px;align-items:center'><input type='checkbox' id='pkg-f-dxf'> Flat patterns (DXF)</label>" +
    "</div></div>" +
    "<div class='modal-field'><label style='display:inline-flex;gap:5px;align-items:center'>" +
    "<input type='checkbox' id='pkg-children'" + (opts.assembly === "ASM" ? " checked" : "") +
    "> Include assembly children (the parts the versions reference)</label></div>" +
    "<p class='modal-note'>A released-only package refuses items without a production release. " +
    "Missing STEP and flat-pattern outputs are generated in the background when the server can; " +
    "the manifest.json in the ZIP names every file and lists what is queued or missing.</p>";
  const built = await openModal("Package " + ids.length + " item(s) for production", [
    { id: "version", label: "Versions", type: "select",
      options: [ { value: "latest", label: "Latest versions" },
                 { value: "released", label: "Released versions only" } ],
      value: "latest" },
  ], { label: "Build package", busyLabel: "Building…",
    onSubmit: async values => {
      const controls = {
        native: $("pkg-f-native").checked,
        step: $("pkg-f-step").checked,
        pdf: $("pkg-f-pdf").checked,
        dxf: $("pkg-f-dxf").checked,
        version: values.version,
        includeChildren: $("pkg-children").checked,
      };
      const body = packageRequestBody(ids, controls);
      if (!body.formats.length) throw new Error("Pick at least one format.");
      const headers = { "Content-Type": "application/json" };
      if (TOKEN) headers["Authorization"] = "Bearer " + TOKEN;
      const r = await fetch("/packages", { method: "POST", headers, body: JSON.stringify(body) });
      if (!r.ok){
        let msg = "HTTP " + r.status;
        try {
          const d = await r.json();
          if (d && d.error && d.error.message) msg = d.error.message;
        } catch(e){ /* the body is not JSON */ }
        throw new Error(r.status === 401 ? "your session ended — sign in again to continue" : msg);
      }
      const buf = await r.arrayBuffer();
      const summary = r.headers.get("x-package-summary") || "";
      const a = document.createElement("a");
      a.href = URL.createObjectURL(new Blob([buf], { type: "application/zip" }));
      a.download = "package-" + new Date().toISOString().slice(0, 10) + ".zip";
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 4000);
      toast(packageSummaryText(summary), "ok", 9000);
      return true;
    } }, extra);
  return built;
}

// ── Laser nesting (Sparrow) ─────────────────────────────────────────────
// ── Laser nest create panel ─────────────────────────────────────────────
// A full panel inside the Laser Nests view (not a modal), laid out like a
// professional nesting tool: a "Sheets | Parts" tab pair. The Sheets tab holds
// the stock size / grain / corner / spacing / origin; the Parts tab is a
// master-detail part list (each part has quantity, mirror mode, grain, step
// angle, priority, label, bounding-box / common-edge flags) plus the common
// part parameters. `NC.active` (module state, not a route flag) survives
// timer-driven re-renders so the panel is not clobbered by auto-refresh.
function ncDefaultState(){
  return {
    cands: [], lines: [], active: false, tab: "sheets", selPart: 0, selSheet: 0,
    // The org's nesting default (Settings › Units) starts the panel; the org's
    // nest defaults and the panel's own selector override it per job.
    units: (typeof UNITS !== "undefined" && UNITS && UNITS.nest) || "in",
    // Sheet-size definitions, in the current unit; the worker works through
    // them in order. quantity null = as many as needed.
    sheets: [ { width: 48, length: 96, asNeeded: true, quantity: 1 } ],
    margin: 0.39, grain: "along_length", corner: "lower_left", fill: "auto",
    guillotine: false, autoOrigins: true, ssd: 0, originX: 0, originY: 0,
    spacingX: 0.2, spacingY: 0.2, addLabels: false, optPairs: false, fillAll: false,
    nestInCutouts: false,
    partUnit: "auto",
    // Panel bookkeeping. The org defaults are applied once per fresh panel, so
    // leaving the view and coming back keeps the user's edits.
    name: "", defaultsApplied: false, defaultsNote: "", unitNote: "", touched: {},
    preflight: {}, preflightMsg: "", busy: false,
    // Parts SolidCraft rebuilt with another shape: item_id → line text, and the message above the
    // part list, in the warning color.
    rebuilt: {}, rebuiltMsg: "",
    // Per-item flat-pattern layer lists, fetched on demand for the line's
    // "what each layer is" controls: item_id → {status, layers?} | {status, err?}.
    layerInfo: {},
  };
}
let NC = ncDefaultState();

// Apply the org's saved nest defaults (Settings → Laser nesting) to a fresh
// panel state; leaves anything the defaults don't set untouched.
function ncApplyDefaults(d){
  if (!d) return;
  // The defaults' sizes are in their own unit: convert the built-in values
  // first, so a size the defaults leave out keeps its physical length.
  if ((d.units === "in" || d.units === "mm") && d.units !== NC.units) ncConvertUnits(d.units);
  if (d.length != null) NC.sheets[0].length = d.length;
  if (d.width != null) NC.sheets[0].width = d.width;
  if (d.margin != null) NC.margin = d.margin;
  if (d.spacingX != null) NC.spacingX = d.spacingX;
  if (d.spacingY != null) NC.spacingY = d.spacingY;
  if (d.grainDirection) NC.grain = d.grainDirection;
  if (d.nestingCorner) NC.corner = d.nestingCorner;
  if (d.guillotine != null) NC.guillotine = d.guillotine;
  if (d.addPartLabels != null) NC.addLabels = d.addPartLabels;
  if (d.nestInCutouts != null) NC.nestInCutouts = d.nestInCutouts;
  if (d.partUnit) NC.partUnit = d.partUnit;
}

function ncDefaultLine(itemId){
  return { item_id: itemId, quantity:1, mirror_mode:"original",
    grain:"any", step_angle:90, priority:1, label:"", use_bounding_box:false,
    common_edge:false, min_qty:0, filler_qty:0, filler:false };
}

// ── What each layer is on the nest ──────────────────────────────────────
// A part line can pin the role of the layers of its flat pattern: cut
// (through), blind (to a depth, for a router), mark (bend/etch lines that
// follow the part) or ignore. "Auto" (the default) leaves it to the names.
// The roles live on the line (`l.layers`: layer → role, `l.layerDepths`:
// layer → mm); only non-auto roles are sent to the API.
const NC_LAYER_ROLES = [
  ["cut", "Cut (through)"],
  ["blind", "Blind (depth)"],
  ["mark", "Mark"],
  ["ignore", "Ignore"],
];
// The line's layer roles ready for the API: an array of {layer, role,
// depth_mm?}, or undefined when every layer stays on auto, or {error: layer}
// when a blind layer has no usable depth.
function ncLineRoles(l){
  if (!l.layers || !Object.keys(l.layers).length) return undefined;
  let bad = null;
  const roles = Object.keys(l.layers).map(k => {
    const role = l.layers[k];
    if (role === "auto" || !role) return null;
    const r = { layer: k, role };
    if (role === "blind"){
      const d = l.layerDepths ? l.layerDepths[k] : null;
      if (d == null || isNaN(d) || d <= 0){ bad = k; return null; }
      r.depth_mm = d;
    }
    return r;
  }).filter(Boolean);
  if (bad) return { error: bad };
  return roles.length ? roles : undefined;
}
// The "what each layer is" block of the selected line: the flat pattern's
// layers with a role pick each. Replaces only this block (outerHTML), so the
// line's other controls keep their state and bindings.
function ncLayerBoxHtml(l){
  const info = NC.layerInfo[l.item_id];
  let body;
  if (!info || info.status === "loading")
    body = "<div class='dim'>Loading the layers…</div>";
  else if (info.status === "err")
    body = "<div class='dim'>The flat pattern's layers could not be listed" +
      (info.err ? " (" + esc(info.err) + ")" : "") +
      ". The nest uses the layers as drawn.</div>" +
      "<div class='nc-row'><button class='small' id='ncLayerRetry'>Retry</button></div>";
  else if (!info.layers.length)
    body = "<div class='dim'>No layers with geometry.</div>";
  else
    body = info.layers.map((x, k) => {
      const role = (l.layers && l.layers[x.layer]) || "auto";
      const opt = "<option value='auto' " + (role === "auto" ? "selected" : "") + ">" +
        "Auto (guesses " + x.auto + ")" + "</option>" +
        NC_LAYER_ROLES.map(r =>
          "<option value='" + r[0] + "'" + (role === r[0] ? " selected" : "") + ">" + r[1] + "</option>"
        ).join("");
      let html = "<div class='nc-layrow'><label><span class='layname'>" + esc(x.layer) + "</span>" +
        "<select id='nc_layer_" + k + "' data-layer='" + esc(x.layer) + "'>" + opt + "</select></label></div>";
      if (role === "blind"){
        const d = l.layerDepths && l.layerDepths[x.layer] != null ? l.layerDepths[x.layer]
          : (x.depth_mm != null ? x.depth_mm : "");
        html += "<div class='nc-layrow nc-laydepth'><label>Blind depth, mm" +
          "<input id='nc_layerdepth_" + k + "' type='number' min='0.001' step='0.001' value='" + d + "'></label></div>";
      }
      return html;
    }).join("");
  return "<div class='nc-layers' id='ncLayerBox'>" +
    "<div class='nc-grouptitle'>Layers — what each is on this nest</div>" +
    body +
    "</div>";
}
function ncRefreshLayerBox(){
  const l = NC.lines[NC.selPart];
  const box = $("ncLayerBox");
  if (!l || !box) return;
  box.outerHTML = ncLayerBoxHtml(l);
  ncBindLayers(l);
}
async function ncLoadLayers(l){
  if (!l) return;
  const id = l.item_id;
  if (NC.layerInfo[id]) return;   // already loading or loaded
  NC.layerInfo[id] = { status: "loading" };
  let ok = true;
  try {
    const d = await api("GET", "/items/" + id + "/flat-pattern/layers");
    ok = !!(NC.layerInfo[id] && NC.layerInfo[id].status === "loading");
    if (ok) NC.layerInfo[id] = { status: "ok", layers: d.layers || [] };
  } catch(e){
    ok = !!(NC.layerInfo[id] && NC.layerInfo[id].status === "loading");
    if (ok) NC.layerInfo[id] = { status: "err", err: e.message };
  }
  if (!ok) return;   // a newer fetch replaced this one; it will render
  if (NC.lines[NC.selPart] === l) ncRefreshLayerBox();
}
function ncBindLayers(l){
  const box = $("ncLayerBox");
  if (!box) return;
  box.querySelectorAll("select[data-layer]").forEach(sel => {
    sel.onchange = () => {
      if (!l.layers) l.layers = {};
      if (sel.value === "auto") delete l.layers[sel.dataset.layer];
      else l.layers[sel.dataset.layer] = sel.value;
      ncRefreshLayerBox();   // shows/hides the blind depth input
      ncFieldCheck();
    };
  });
  box.querySelectorAll("input[type=number]").forEach(inp => {
    inp.oninput = () => {
      const k = inp.id.slice("nc_layerdepth_".length);
      const sel = $("nc_layer_" + k);
      if (!sel) return;
      if (!l.layerDepths) l.layerDepths = {};
      l.layerDepths[sel.dataset.layer] = ncParse(inp.value);
    };
  });
  const retry = $("ncLayerRetry");
  if (retry) retry.onclick = () => {
    delete NC.layerInfo[l.item_id];
    ncLoadLayers(l);
  };
}

// True when a checked-in file name ends in ".dxf" (any case), the same test the
// server uses before it nests a part's own file as its flat pattern.
function ncIsDxf(filename){
  return String(filename || "").split(".").pop().toLowerCase() === "dxf";
}
// A checked-in DXF can nest without a sheet-metal spec. Page both lists
// independently and show each item once, preferring an attached flat pattern.
async function loadNestableParts(){
  const d = await api("GET", "/sheet-metal");
  const specs = new Map((d.sheet_metal || []).map(s => [s.item_id, s]));
  const candidates = new Map();
  for (const filter of ["sheet_metal=true", "kind=dxf"]){
    for (let page = 1; ; page++){
      const p = await api("GET", "/items?" + filter + "&limit=200&page=" + page);
      for (const it of p.items || []){
        const spec = specs.get(it.id);
        const dxf = ncIsDxf(it.filename);
        if (!spec && !dxf) continue;
        const attached = !!spec?.flat_pattern_sha;
        candidates.set(it.id, {
          id: it.id, name: it.part_number || it.filename || it.id.slice(0,8),
          hasFlat: attached || dxf, fromDxfFile: !attached && dxf,
          material: spec?.material || ""
        });
      }
      if (!p.has_more) break;
    }
  }
  return [...candidates.values()].sort((a,b) => a.name.localeCompare(b.name));
}

// ── lengths and units ────────────────────────────────────────────────────
// Millimetres per unit of the panel's length fields.
const NC_MM = { mm: 1, in: 25.4 };
// Panel fields that hold a length in the panel's unit (besides sheet sizes).
const NC_LEN_KEYS = ["margin", "ssd", "originX", "originY", "spacingX", "spacingY"];
// What the server uses for a blank field, in millimetres.
const NC_BLANK_MM = { margin: 10, spacingX: 5, spacingY: 5, ssd: 0, originX: 0, originY: 0 };
// A typed number, parsed strictly: "" → null (blank), anything else that is
// not a plain decimal → NaN ("1,5" or "3/8" are not read as 1 or 3).
function ncParse(v){
  if (typeof v === "number") return isFinite(v) ? v : NaN;
  const s = String(v == null ? "" : v).trim();
  if (s === "") return null;
  const n = /^[-+]?(\d+\.?\d*|\.\d+)(e[-+]?\d+)?$/i.test(s) ? Number(s) : NaN;
  return isFinite(n) ? n : NaN;
}
// A value for an input in `unit`. What the user typed is shown as typed; a
// converted number gets enough decimals (mm 3, in 4) to read back exactly.
function ncShow(v, unit){
  if (typeof v !== "number") return v == null ? "" : String(v);
  return String(+v.toFixed(unit === "mm" ? 3 : 4));
}
// A length for reading, not editing: up to 2 decimals in mm and 3 in inches,
// trailing zeros dropped. `v` is already in `unit`.
function lenText(v, unit){
  const n = ncParse(v);
  if (n === null || isNaN(n)) return "—";
  return String(+n.toFixed(unit === "in" ? 3 : 2));
}
// A stored millimetre length in the reader's unit ("mm" or "in"), with the unit.
// Without `unit` it reads in the display unit from Settings › Units. This is the
// portal's one length formatter: every length view goes through it.
function fmtLen(mm, unit){
  const u = (unit === "in" || unit === "mm") ? unit : displayUnit();
  const n = Number(mm) / (u === "in" ? 25.4 : 1);
  if (!isFinite(n)) return "—";
  return String(+n.toFixed(unitsPrecision(u))) + " " + u;
}
// "W × L unit" for two stored millimetre lengths.
function fmtSize(wMm, lMm, unit){
  const k = unit === "in" ? 25.4 : 1;
  return lenText(Number(wMm) / k, unit) + " × " + lenText(Number(lMm) / k, unit) + " " + (unit === "in" ? "in" : "mm");
}
// Switch the panel to `to`, converting every length so the physical sizes stay
// the same (48 × 96 in becomes 1219.2 × 2438.4 mm). Blank fields stay blank and
// text that is not a number is left for the field check to flag.
function ncConvertUnits(to){
  const from = NC.units;
  if (to === from || !NC_MM[to] || !NC_MM[from]) return false;
  const f = NC_MM[from] / NC_MM[to];
  const conv = v => { const n = ncParse(v); return (n === null || isNaN(n)) ? v : +(n * f).toFixed(9); };
  NC.sheets.forEach(sh => { sh.width = conv(sh.width); sh.length = conv(sh.length); });
  for (const k of NC_LEN_KEYS) NC[k] = conv(NC[k]);
  NC.units = to;
  return true;
}

// Everything that stops the nest from being queued, as [{ id, tab, msg }]:
// `id` is the input that shows the message (null when no field does).
function ncProblems(){
  const u = NC.units, out = [];
  if (!NC.lines.length) out.push({ id: null, tab: "parts", msg: "Add at least one part" });
  NC.sheets.forEach((sh, i) => {
    for (const [key, id] of [["width", "nc_wid"], ["length", "nc_len"]]){
      const n = ncParse(sh[key]);
      if (n === null || isNaN(n) || n <= 0)
        out.push({ id: i === NC.selSheet ? id : null, tab: "sheets",
          msg: "Sheet #" + (i+1) + " " + key + " must be a number greater than 0 (" + u + ")" });
    }
  });
  const fields = [
    ["nc_margin", "margin", "Sheet margin", true, "sheets"],
    ["nc_ox", "originX", "Origin X", false, "sheets"],
    ["nc_oy", "originY", "Origin Y", false, "sheets"],
    ["nc_ssd", "ssd", "Distance between sheets", true, "sheets"],
    ["nc_spx", "spacingX", "Horizontal part spacing", true, "parts"],
    ["nc_spy", "spacingY", "Vertical part spacing", true, "parts"],
  ];
  for (const [id, key, label, nonNeg, tab] of fields){
    const n = ncParse(NC[key]);
    if (n === null) continue;   // blank: the server's default, shown as the placeholder
    if (isNaN(n) || (nonNeg && n < 0))
      out.push({ id, tab, msg: label + " must be " + (nonNeg ? "a number of 0 or more" : "a number") + " (" + u + ")" });
  }
  return out;
}
// Show each touched field's problem under it, and keep Queue nest in step.
function ncFieldCheck(){
  const probs = ncProblems();
  document.querySelectorAll(".nc input[data-len]").forEach(inp => {
    const p = probs.find(x => x.id === inp.id);
    const show = !!(p && NC.touched[inp.id]);
    inp.setAttribute("aria-invalid", show ? "true" : "false");
    const e = $(inp.id + "_err");
    if (e) e.textContent = show ? p.msg : "";
  });
  ncUpdateQueue(probs);
}
// Queue nest is disabled while anything is missing or invalid, and says why.
function ncUpdateQueue(probs){
  const q = $("ncQueue"), why = $("ncQueueWhy");
  if (!q || NC.busy) return;
  probs = probs || ncProblems();
  q.disabled = probs.length > 0;
  if (!why) return;
  const p = probs[0];
  why.textContent = !p ? "" : p.msg +
    (probs.length > 1 ? " (and " + (probs.length - 1) + " more)" : "") +
    (p.tab !== NC.tab ? ". See the " + (p.tab === "sheets" ? "Sheets" : "Parts") + " tab." : "");
}
// A length input in the panel's unit, with its message line. A blank field
// shows, as its placeholder, the default the server will use.
function ncLenInput(id, label, value, blankKey, describedBy){
  const u = NC.units;
  const ph = blankKey ? " placeholder='" + lenText(NC_BLANK_MM[blankKey] / NC_MM[u], u) + " (default)'" : "";
  return "<label><span id='" + id + "_lbl'>" + label + " <span class='dim'>(" + u + ")</span></span>" +
    "<input id='" + id + "' data-len inputmode='decimal' autocomplete='off' value='" + esc(ncShow(value, u)) + "'" + ph +
    " aria-labelledby='" + id + "_lbl' aria-describedby='" + id + "_err" + (describedBy ? " " + describedBy : "") + "'>" +
    "<span class='nc-err' id='" + id + "_err'></span></label>";
}
function ncBind(id, fn){
  const el = $(id);
  if (el){ el.onchange = e => fn(e.target); el.oninput = e => fn(e.target); }
}
// Length fields: check as the user types once the field has been left once.
function ncBindLen(id, apply){
  const el = $(id);
  if (!el) return;
  const upd = () => {
    apply(el.value);
    const note = $("ncUnitNote"); if (note) note.textContent = "";
    ncSheetChrome(); ncFieldCheck();
  };
  el.oninput = upd;
  el.onchange = () => { NC.touched[id] = true; upd(); };
}
// "Saved with the run, not applied yet": options the nesting engine records on
// the run (and in the package manifest) but does not use to place parts.
function ncAdvisory(id, body){
  return "<div class='nc-advisory'>" +
    "<div class='nc-advhead' id='" + id + "'>Saved with the run, not applied yet</div>" +
    "<div class='dim nc-advnote'>The nest records these for later steps. The nesting engine does not use them to place parts.</div>" +
    body + "</div>";
}

// ── option builders ──────────────────────────────────────────────────────
function ncOpt(pairs, sel){
  return pairs.map(([v,l]) =>
    "<option value='" + v + "'" + (v===sel?" selected":"") + ">" + l + "</option>").join("");
}
const NC_SHEET_GRAIN = [["along_length","Vertical"],["along_width","Horizontal"],["any","Ignore"]];
const NC_CORNER = [["lower_left","Lower left"],["lower_right","Lower right"],
  ["upper_left","Upper left"],["upper_right","Upper right"]];
const NC_FILL = [["auto","Calculate"],["lr","Left → Right"],["rl","Right → Left"],
  ["tb","Top → Bottom"],["bt","Bottom → Top"]];
const NC_PART_GRAIN = [["any","Ignore"],["along_length","Along length"],["along_width","Across"]];
// "Original Only" is the default: a flipped copy is cut with the sheet's bottom face up, which
// is wrong for sheet with one good face (brushed, coated, film-protected, laminated, veneered).
const NC_MIRROR = [["original","Original only (do not mirror)"],["both","Both"],["mirror","Mirror only"]];
const NC_STEP = [[90,"90°"],[45,"45°"],[30,"30°"],[180,"180°"]];

// ── previews ─────────────────────────────────────────────────────────────
// Drawing colors come from the theme's drawing tokens (today's colors as
// the fallback); `style` is used because SVG attributes do not take var().
function ncSheetPreview(i){
  const sh = NC.sheets[i] || NC.sheets[0];
  const Wn = ncParse(sh.width), Ln = ncParse(sh.length);
  const L = Ln > 0 ? Ln : 1, W = Wn > 0 ? Wn : 1;
  const boxW = 320, boxH = 200, pad = 14;
  const s = Math.min((boxW-2*pad)/W, (boxH-2*pad)/L);
  const w = W*s, h = L*s;
  const x = (boxW-w)/2, y = (boxH-h)/2;
  const grain = "style='stroke:var(--draw-grain, #3a3)'", grainFill = "style='fill:var(--draw-grain, #3a3)'";
  const grainText = "style='fill:var(--draw-text, #8a8)'";
  let arrow = "";
  if (NC.grain === "along_length"){
    const cx = x + 10, cy = y + h/2, a = 18;
    arrow = "<line x1='"+cx+"' y1='"+(cy-a)+"' x2='"+cx+"' y2='"+(cy+a)+"' " + grain + " stroke-width='1.5'/>" +
      "<polygon points='"+cx+","+(cy+a+4)+" "+(cx-3)+","+(cy+a)+" "+(cx+3)+","+(cy+a)+"' " + grainFill + "/>" +
      "<polygon points='"+cx+","+(cy-a-4)+" "+(cx-3)+","+(cy-a)+" "+(cx+3)+","+(cy-a)+"' " + grainFill + "/>" +
      "<text x='"+(cx+6)+"' y='"+(cy+3)+"' " + grainText + ">Grain</text>";
  } else if (NC.grain === "along_width"){
    const cy = y + 10, cx = x + w/2, a = 18;
    arrow = "<line x1='"+(cx-a)+"' y1='"+cy+"' x2='"+(cx+a)+"' y2='"+cy+"' " + grain + " stroke-width='1.5'/>" +
      "<polygon points='"+(cx+a+4)+","+cy+" "+(cx+a)+","+(cy-3)+" "+(cx+a)+","+(cy+3)+"' " + grainFill + "/>" +
      "<polygon points='"+(cx-a-4)+","+cy+" "+(cx-a)+","+(cy-3)+" "+(cx-a)+","+(cy+3)+"' " + grainFill + "/>" +
      // Under the arrow, inside the sheet. A short sheet has no room above the size label, so the
      // label goes just above the sheet there (a short sheet leaves space above it in the drawing).
      (h >= 56
        ? "<text x='"+cx+"' y='"+(cy+6)+"' text-anchor='middle' dominant-baseline='hanging' " + grainText + ">Grain</text>"
        : "<text x='"+cx+"' y='"+(y-6)+"' text-anchor='middle' " + grainText + ">Grain</text>");
  }
  const size = lenText(sh.width, NC.units) + " × " + lenText(sh.length, NC.units) + " " + NC.units;
  // The stylesheet sizes the labels (.nc-sheetpreview text) and ncKeepTextSize keeps them at that size.
  return "<svg class='nc-preview nc-sheetpreview' viewBox='0 0 "+boxW+" "+boxH+"' role='img' aria-label='Sheet " + size + "'" +
    " aria-describedby='ncSheetSum'>" +
    "<rect x='0' y='0' width='"+boxW+"' height='"+boxH+"' style='fill:var(--canvas, #111)'/>" +
    "<rect x='"+x+"' y='"+y+"' width='"+w+"' height='"+h+"' fill='none' style='stroke:var(--draw-sheet, #3c3)' stroke-width='1.5'/>" +
    "<text x='"+(x+w/2)+"' y='"+(y+h-6)+"' style='fill:var(--draw-text, #6c6)' text-anchor='middle'>"+
    size + "</text>" + arrow + "</svg>";
}
// The text line under the sheet drawing (BX3): which sheet size, the size, how many
// sheets and the grain.
function ncSheetSummary(i){
  const sh = NC.sheets[i] || NC.sheets[0];
  const grain = { along_length: " Grain: vertical.", along_width: " Grain: horizontal." }[NC.grain] || "";
  return "Sheet size " + (i + 1) + " of " + NC.sheets.length + ": " +
    lenText(sh.width, NC.units) + " × " + lenText(sh.length, NC.units) + " " + NC.units + ". " +
    (sh.asNeeded ? "As many sheets as needed." : "Quantity: " + sh.quantity + ".") + grain;
}
// Text in a drawing is sized in drawing units, so it shrinks when the drawing does.
// This sets --nc-text-scale on the drawing so its text stays at the size the
// stylesheet gives it (the label size). One sheet drawing is on screen at a time,
// so the observer follows only the newest one.
const NC_TEXT_RO = typeof ResizeObserver === "undefined" ? null
  : new ResizeObserver(entries => entries.forEach(e => ncFitText(e.target, e.contentRect)));
// `box` is the drawing's content box (the observer's contentRect). Without it the
// client size is used, which some browsers report as 0 for an SVG: then the
// observer's first report sets the scale.
function ncFitText(svg, box){
  const vb = svg && svg.viewBox && svg.viewBox.baseVal;
  const b = box || (svg ? { width: svg.clientWidth, height: svg.clientHeight } : null);
  if (!vb || !vb.width || !vb.height || !b || !b.width || !b.height) return;
  const s = Math.min(b.width / vb.width, b.height / vb.height);
  svg.style.setProperty("--nc-text-scale", s > 0 && s < 1 ? String(1 / s) : "1");
}
function ncKeepTextSize(svg){
  if (!svg) return;
  ncFitText(svg);
  if (NC_TEXT_RO){ NC_TEXT_RO.disconnect(); NC_TEXT_RO.observe(svg); }
}
function ncPartPreview(){
  const i = NC.selPart, l = NC.lines[i];
  const cand = l && NC.cands.find(c => c.id === l.item_id);
  const img = (cand && cand.hasFlat)
    ? "<span data-thumb='/items/" + cand.id + "/flat-pattern/preview' class='nc-partimg' role='img'" +
      " aria-label='Flat pattern of " + esc(cand.name) + "' aria-describedby='ncPartSum'></span>"
    : "<div class='nc-preview nc-partimg' style='display:flex;align-items:center;justify-content:center;color:var(--draw-text, #666);font-size:var(--fs-sm)'>" +
      (cand ? "No flat pattern yet" : "Select a part") + "</div>";
  return "<div class='nc-previewwrap'>" + img +
    "<div class='nc-legend'>" +
    "<span><i style='background:var(--draw-profile, #3c3)'></i>Profile</span>" +
    "<span><i style='background:var(--draw-hole, #c33)'></i>Hole</span>" +
    "<span><i style='background:var(--draw-ignore, #888)'></i>Ignore</span></div></div>" +
    (cand && cand.hasFlat ? "<div class='dim' id='ncPartSum'>" + esc(ncPartSummary(cand)) + "</div>" : "");
}
// The text line under the flat-pattern drawing (BX3): the part, where the drawing
// comes from and the material. The server does not report the flat pattern's size.
function ncPartSummary(cand){
  return cand.name + ": drawn from " +
    (cand.fromDxfFile ? "its checked-in DXF file." : "its attached flat pattern.") +
    (cand.material ? " Material: " + cand.material + "." : "");
}

// ── Sheets tab ───────────────────────────────────────────────────────────
function ncSheetRow(sh, i){
  return "<div class='nc-sheetrow" + (i===NC.selSheet?" sel":"") + "' data-i='"+i+"'>" +
    "Sheet #"+(i+1)+": " + lenText(sh.width, NC.units) + " × " + lenText(sh.length, NC.units) + " " + NC.units +
    (sh.asNeeded ? " · as needed" : " · ×" + sh.quantity) + "</div>";
}
function ncSheetsHtml(){
  const u = NC.units;
  const sh = NC.sheets[NC.selSheet] || NC.sheets[0];
  return "<div class='nc-cols'>" +
    "<div class='nc-col'>" +
      "<div class='nc-boxhead'>Sheet List <span class='dim'>" + NC.sheets.length + " of " + NC.sheets.length + "</span></div>" +
      "<div class='nc-sheetlist' id='ncSheetList'>" + NC.sheets.map(ncSheetRow).join("") + "</div>" +
      "<div class='nc-partlistbtns'><button class='small' id='ncAddSheet'>+ Add sheet size</button>" +
      "<button class='small' id='ncRmSheet'>Remove</button></div>" +
      ncSheetPreview(NC.selSheet) +
      "<div class='dim' id='ncSheetSum'>" + esc(ncSheetSummary(NC.selSheet)) + "</div>" +
      "<div class='nc-group'>" +
        "<div class='nc-grouptitle' id='ncSheetTitle'>Sheet #" + (NC.selSheet+1) + " (" + u + ")</div>" +
        "<div class='nc-row2'>" + ncLenInput("nc_wid", "Width", sh.width) + ncLenInput("nc_len", "Length", sh.length) + "</div>" +
        "<div class='nc-row2'>" +
          "<label class='nc-check'><input id='nc_asneeded' type='checkbox'" + (sh.asNeeded?" checked":"") + "> As many as needed</label>" +
          "<label>Quantity<input id='nc_sqty' type='number' min='1' value='" + sh.quantity + "'" + (sh.asNeeded?" disabled":"") + "></label>" +
        "</div>" +
      "</div>" +
    "</div>" +
    "<div class='nc-col'>" +
      "<div class='nc-group'>" +
        "<div class='nc-grouptitle'>Common parameters (all sheets)</div>" +
        (NC.defaultsNote ? "<div class='nc-err' role='alert'>" + esc(NC.defaultsNote) + "</div>" : "") +
        "<div class='nc-row'><label>Units of measure<select id='nc_units'>" + ncOpt([["in","Inches"],["mm","Millimetres"]], u) + "</select></label>" +
          "<span class='dim' id='ncUnitNote' role='status'></span></div>" +
        "<div class='nc-row'><label>Grain direction<select id='nc_grain'>" + ncOpt(NC_SHEET_GRAIN, NC.grain) + "</select></label></div>" +
        "<div class='nc-row'><label>Nesting corner<select id='nc_corner'>" + ncOpt(NC_CORNER, NC.corner) + "</select></label></div>" +
        "<div class='nc-row2'>" + ncLenInput("nc_margin", "Sheet margin", NC.margin, "margin") + "</div>" +
        "<div class='nc-row2'>" +
          ncLenInput("nc_ox", "Origin X", NC.originX, "originX") + ncLenInput("nc_oy", "Origin Y", NC.originY, "originY") +
        "</div>" +
        ncAdvisory("ncAdvSheets",
          "<div class='nc-row'><label>Fill direction<select id='nc_fill' aria-describedby='ncAdvSheets'>" + ncOpt(NC_FILL, NC.fill) + "</select></label></div>" +
          "<div class='nc-row'><label class='nc-check'><input id='nc_gull' type='checkbox' aria-describedby='ncAdvSheets'" + (NC.guillotine?" checked":"") + "> Guillotine cut</label></div>" +
          "<div class='nc-row'><label class='nc-check'><input id='nc_autoorig' type='checkbox' aria-describedby='ncAdvSheets'" + (NC.autoOrigins?" checked":"") + "> Automatic sheet origins</label></div>" +
          "<div class='nc-row2'>" + ncLenInput("nc_ssd", "Distance between sheets", NC.ssd, "ssd", "ncAdvSheets") + "</div>") +
      "</div>" +
    "</div>" +
  "</div>";
}
function ncRerenderSheets(){
  const box = $("ncSheetTab");
  if (box){ box.innerHTML = ncSheetsHtml(); ncBindSheets(); ncFieldCheck(); }
}
// Typing updates only the chrome (list rows, preview, title) so the input
// keeps focus; structural changes (select/add/remove a sheet) re-render all.
function ncSheetChrome(){
  const sl = $("ncSheetList");
  if (sl){
    sl.innerHTML = NC.sheets.map(ncSheetRow).join("");
    sl.querySelectorAll(".nc-sheetrow").forEach(row => {
      row.onclick = () => { NC.selSheet = +row.dataset.i; ncRerenderSheets(); };
    });
  }
  const pv = document.querySelector(".nc-sheetpreview");
  if (pv){
    pv.outerHTML = ncSheetPreview(NC.selSheet);
    ncKeepTextSize(document.querySelector(".nc-sheetpreview"));
  }
  const sum = $("ncSheetSum");
  if (sum) sum.textContent = ncSheetSummary(NC.selSheet);
  const g = $("ncSheetTitle");
  if (g) g.textContent = "Sheet #" + (NC.selSheet+1) + " (" + NC.units + ")";
}
function ncBindSheets(){
  const sheet = NC.sheets[NC.selSheet];
  ncBindLen("nc_wid", v => { sheet.width = v; });
  ncBindLen("nc_len", v => { sheet.length = v; });
  ncBind("nc_asneeded", t => { sheet.asNeeded = t.checked;
    const q = $("nc_sqty"); if (q) q.disabled = t.checked; ncSheetChrome(); });
  ncBind("nc_sqty", t => { sheet.quantity = Math.max(1, parseInt(t.value,10)||1); ncSheetChrome(); });
  ncBind("nc_units", t => {
    // A select fires both input and change: convert once.
    if (t.value === NC.units || !ncConvertUnits(t.value)) return;
    ncRerenderSheets();
    ncRerenderParams();
    const sel = $("nc_units"); if (sel) sel.focus();
    NC.unitNote = "Converted to " + (NC.units === "mm" ? "millimetres" : "inches") + ".";
    // Set after the re-render so the status region announces it.
    setTimeout(() => { const n = $("ncUnitNote"); if (n) n.textContent = NC.unitNote; }, 50);
  });
  ncBindLen("nc_ox", v => { NC.originX = v; });
  ncBindLen("nc_oy", v => { NC.originY = v; });
  ncBind("nc_grain", t => { NC.grain = t.value; ncSheetChrome(); });
  ncBind("nc_corner", t => NC.corner = t.value);
  ncBind("nc_fill", t => NC.fill = t.value);
  ncBind("nc_gull", t => NC.guillotine = t.checked);
  ncBind("nc_autoorig", t => NC.autoOrigins = t.checked);
  ncBindLen("nc_ssd", v => { NC.ssd = v; });
  ncBindLen("nc_margin", v => { NC.margin = v; });
  ncSheetChrome();
  const add = $("ncAddSheet");
  if (add) add.onclick = () => {
    const last = NC.sheets[NC.sheets.length-1];
    NC.sheets.push({ width: last.width, length: last.length, asNeeded: false, quantity: 1 });
    NC.selSheet = NC.sheets.length - 1;
    ncRerenderSheets();
  };
  const rm = $("ncRmSheet");
  if (rm) rm.onclick = () => {
    if (NC.sheets.length <= 1) return;
    NC.sheets.splice(NC.selSheet, 1);
    NC.selSheet = Math.max(0, NC.selSheet - 1);
    ncRerenderSheets();
  };
}

// ── Parts tab: searchable picker + master–detail lines ───────────────────
function ncPartName(id){
  const c = NC.cands.find(x => x.id === id);
  if (c) return c.name;
  // A line opened from an earlier run keeps that run's part number.
  const l = NC.lines.find(x => x.item_id === id && x.pn);
  return l ? l.pn : (id ? id.slice(0,8) : "—");
}
// The picker: search box + checkable rows with flat-pattern thumbnails.
function ncPickerHtml(){
  const rows = NC.cands.map(c =>
    "<label class='nc-pickrow'>" +
    "<input type='checkbox' class='nc-pick' value='" + c.id + "' data-has='" + (c.hasFlat?"1":"0") + "'>" +
    "<span class='nc-pickthumb' data-id='" + c.id + "' data-thumb='/items/" + c.id + "/flat-pattern/preview'></span>" +
    "<span class='nc-pickname'>" + esc(c.name) +
    (c.hasFlat ? "" : " <span class='badge'>needs flat pattern</span>") +
    "</span></label>").join("");
  return "<div class='nc-group'>" +
    "<div class='nc-grouptitle'>Add parts</div>" +
    "<input id='ncSearch' class='nc-search' placeholder='Search parts…' autocomplete='off' aria-label='Search parts'>" +
    "<div class='nc-picklist' id='ncPickList'>" + (rows || "<div class='dim'>No DXF files or sheet-metal parts yet. " +
      "Check in a DXF or mark a part as sheet metal.</div>") + "</div>" +
    "<div class='row' style='margin-top:8px'><button class='small' id='ncAddSelected'>Add selected</button></div>" +
    "</div>";
}
function ncPartListHtml(){
  return NC.lines.map((l, i) => {
    const name = ncPartName(l.item_id);
    const pf = (NC.preflight[l.item_id] || "").replace(/^validation error:\s*/i, "");
    const rb = (NC.rebuilt || {})[l.item_id] || "";
    return "<div class='nc-partrow" + (i===NC.selPart?" sel":"") + "' data-i='"+i+"'>" +
      "<b>" + esc(name) + "</b> " + (l.filler ? "filler, up to " + l.quantity : "×" + l.quantity) +
      (l.mirror_mode && l.mirror_mode!=="original" ? " · " + ({both:"flips allowed",mirror:"mirror-only"}[l.mirror_mode]) : "") +
      " <button type='button' class='nc-rmline' data-i='"+i+"' title='Remove this line' aria-label='Remove " + esc(name) + "'>×</button>" +
      (pf ? "<span class='nc-err nc-lineerr'>" + esc(pf) +
        (/flat.?pattern/i.test(pf) ? ". Open the item's Sheet metal tab." : "") + "</span>" : "") +
      (rb ? "<span class='nc-linewarn nc-lineerr'>" + esc(rb) + "</span>" : "") +
      "</div>";
  }).join("");
}
// The mark on a part line that SolidCraft rebuilt with another shape. It is short, because the
// part list is small. The message above the list says what to do.
function ncRebuiltLineText(part){
  return "Rebuilt by SolidCraft: the flat pattern has the rebuilt shape.";
}
// The body of the dialog before a nest is queued with rebuilt parts. The texts are escaped.
function ncRebuiltConfirmHTML(parts){
  const list = parts || [];
  const n = list.length;
  return "<p>SolidCraft rebuilt the design of " + (n === 1 ? "1 part" : n + " parts") +
    " with another shape than the one saved in it, so " +
    (n === 1 ? "the flat pattern has" : "their flat patterns have") + " the rebuilt shape:</p><ul>" +
    list.map(p => "<li><b>" + esc(p.part_number) + "</b>: " + esc((p.rebuilt_bodies || []).join(" | ")) + "</li>").join("") +
    "</ul><p>" + esc(REBUILT_WHAT_TO_DO) + "</p>";
}
function ncPartParamsHtml(){
  const i = NC.selPart; const l = NC.lines[i];
  const line = !l
    ? "<div class='nc-group'><div class='dim'>" + (NC.lines.length ? "Select a line in the part list to set its quantity and options."
        : "Add parts to set their quantity and options.") + "</div></div>"
    : "<div class='nc-group'>" +
      "<div class='nc-grouptitle'>Parameters: " + esc(ncPartName(l.item_id)) + "</div>" +
      "<div class='nc-row2'>" +
        "<label>" + (l.filler ? "Most copies" : "Quantity") + "<input id='nc_qty' type='number' min='1' value='"+l.quantity+"'></label>" +
        "<label>Priority<input id='nc_prio' type='number' min='1' value='"+l.priority+"'><span class='dim'>Lower numbers are placed first</span></label>" +
      "</div>" +
      "<div class='nc-row'><label class='nc-check'><input id='nc_filler' type='checkbox' aria-describedby='ncFillerNote'" + (l.filler?" checked":"") + "> Filler part</label>" +
        "<span class='dim' id='ncFillerNote'>Copies only go in cut-outs and gaps the other parts leave. They never add a sheet.</span></div>" +
      (l.filler ? "" : "<div class='nc-row'><label>Extra filler copies<input id='nc_fillqty' type='number' min='0' value='"+l.filler_qty+"'>" +
        "<span class='dim'>On top of the quantity, only where there is space left</span></label></div>") +
      "<div class='nc-row2'>" +
        "<label>Step angle<select id='nc_step'>" + ncOpt(NC_STEP, l.step_angle) + "</select><span class='dim'>Rotation steps, combined with the grain</span></label>" +
        "<label>Label<input id='nc_label' value='"+esc(l.label)+"' placeholder='P"+(i+1)+"'><span class='dim'>Drawn when Add part labels is on</span></label>" +
      "</div>" +
      "<div class='nc-row'><label>Grain direction<select id='nc_pgrain'>" + ncOpt(NC_PART_GRAIN, l.grain) + "</select></label></div>" +
      "<div class='nc-row'><label>Mirror<select id='nc_mirror'>" + ncOpt(NC_MIRROR, l.mirror_mode) + "</select></label></div>" +
      ncLayerBoxHtml(l) +
      "<div class='nc-row'><label class='nc-check'><input id='nc_usebb' type='checkbox'" + (l.use_bounding_box?" checked":"") + "> Use bounding box (nest by the outer rectangle)</label></div>" +
      ncAdvisory("ncAdvPart",
        "<div class='nc-row2'>" +
          "<label>Minimum qty<input id='nc_minqty' type='number' min='0' value='"+l.min_qty+"' aria-describedby='ncAdvPart'></label>" +
        "</div>" +
        "<div class='nc-row'><label class='nc-check'><input id='nc_commedge' type='checkbox' aria-describedby='ncAdvPart'" + (l.common_edge?" checked":"") + "> Common edge</label></div>") +
      "</div>";
  return line +
    "<div class='nc-group'>" +
      "<div class='nc-grouptitle'>Common parameters (all parts)</div>" +
      "<div class='nc-row2'>" +
        ncLenInput("nc_spx", "Part spacing, horizontal", NC.spacingX, "spacingX") +
        ncLenInput("nc_spy", "Part spacing, vertical", NC.spacingY, "spacingY") +
      "</div>" +
      "<div class='nc-row'><label class='nc-check'><input id='nc_addlabels' type='checkbox'" + (NC.addLabels?" checked":"") + "> Add part labels</label></div>" +
      "<div class='nc-row'><label class='nc-check'><input id='nc_nestcutouts' type='checkbox'" + (NC.nestInCutouts?" checked":"") + "> Nest in cut-outs</label></div>" +
      "<div class='nc-row'><label>Part source unit<select id='nc_punit'>" + ncOpt([["auto","Auto (file units)"],["in","Inches"],["mm","Millimetres"]], NC.partUnit) + "</select></label></div>" +
      ncAdvisory("ncAdvAll",
        "<div class='nc-row2'>" +
          "<label class='nc-check'><input id='nc_optpairs' type='checkbox' aria-describedby='ncAdvAll'" + (NC.optPairs?" checked":"") + "> Optimized pairs</label>" +
          "<label class='nc-check'><input id='nc_fillall' type='checkbox' aria-describedby='ncAdvAll'" + (NC.fillAll?" checked":"") + "> Fill all sheets</label>" +
        "</div>") +
    "</div>";
}
function ncPartsHtml(){
  return "<div class='nc-cols'>" +
    "<div class='nc-col'>" +
      ncPickerHtml() +
      "<div class='nc-boxhead'>Part list <span class='dim'>" + NC.lines.length + " line(s)</span></div>" +
      (NC.preflightMsg ? "<div class='nc-err' role='alert'>" + esc(NC.preflightMsg) + "</div>" : "") +
      (NC.rebuiltMsg ? "<div class='nc-warnmsg' role='alert'>" + esc(NC.rebuiltMsg) + "</div>" : "") +
      "<div class='nc-partlist' id='ncPartList'>" + (NC.lines.length ? ncPartListHtml()
        : "<div class='dim'>No parts yet. Tick parts above and choose Add selected.</div>") + "</div>" +
      ncPartPreview() +
    "</div>" +
    "<div class='nc-col' id='ncPartParams'>" + ncPartParamsHtml() + "</div>" +
  "</div>";
}
function ncRebindParts(){
  // Picker: live search filter + add-selected (independent lines may repeat a part).
  const search = $("ncSearch");
  if (search) search.oninput = () => {
    const q = search.value.trim().toLowerCase();
    document.querySelectorAll("#ncPickList .nc-pickrow").forEach(row => {
      const name = (row.querySelector(".nc-pickname").textContent || "").toLowerCase();
      row.style.display = (!q || name.includes(q)) ? "" : "none";
    });
  };
  const addSel = $("ncAddSelected");
  if (addSel) addSel.onclick = () => {
    const picked = [...document.querySelectorAll(".nc-pick:checked")].map(c => c.value);
    if (!picked.length) return toast("Tick one or more parts first", "err");
    picked.forEach(id => NC.lines.push(ncDefaultLine(id)));
    NC.selPart = NC.lines.length - 1;
    NC.preflight = {}; NC.preflightMsg = ""; NC.rebuilt = {}; NC.rebuiltMsg = "";
    ncRerenderParts();
  };
  const list = $("ncPartList");
  if (list){
    list.querySelectorAll(".nc-partrow").forEach(row => {
      row.onclick = e => {
        if (e.target.classList.contains("nc-rmline")) return;
        NC.selPart = +row.dataset.i;
        ncRerenderParts();
      };
    });
    // Per-line remove; the list may become empty.
    list.querySelectorAll(".nc-rmline").forEach(btn => {
      btn.onclick = e => {
        e.stopPropagation();
        NC.lines.splice(+btn.dataset.i, 1);
        NC.selPart = Math.max(0, Math.min(NC.selPart, NC.lines.length - 1));
        NC.preflight = {}; NC.preflightMsg = ""; NC.rebuilt = {}; NC.rebuiltMsg = "";
        ncRerenderParts();
      };
    });
  }
  // Flat-pattern thumbnails for the picker + preview; fall back to the
  // rendered 3D thumbnail when a part has no flat pattern yet.
  const tab = document.getElementById("ncPartsTab");
  if (tab) attachThumbs(tab).then(() => {
    tab.querySelectorAll(".nc-pickthumb").forEach(el => {
      if (el.querySelector("img") || !el.dataset.id) return;
      thumbUrl("/items/" + el.dataset.id + "/thumbnail").then(u => {
        if (u && !el.querySelector("img"))
          el.innerHTML = "<img src='" + u + "' alt='' loading='lazy'>";
      });
    });
  });
  ncBindParams();
  // The selected line's layer list, if not fetched yet.
  ncLoadLayers(NC.lines[NC.selPart]);
}
// The right-hand column: the selected line's options + the all-parts options.
function ncBindParams(){
  ncBindLen("nc_spx", v => { NC.spacingX = v; });
  ncBindLen("nc_spy", v => { NC.spacingY = v; });
  ncBind("nc_addlabels", t => NC.addLabels = t.checked);
  ncBind("nc_nestcutouts", t => NC.nestInCutouts = t.checked);
  ncBind("nc_optpairs", t => NC.optPairs = t.checked);
  ncBind("nc_fillall", t => NC.fillAll = t.checked);
  ncBind("nc_punit", t => NC.partUnit = t.value);
  const l = NC.lines[NC.selPart];
  if (!l) return;
  ncBind("nc_qty", t => l.quantity = Math.max(1, parseInt(t.value,10)||1));
  ncBind("nc_minqty", t => l.min_qty = parseInt(t.value,10)||0);
  ncBind("nc_fillqty", t => l.filler_qty = Math.max(0, parseInt(t.value,10)||0));
  ncBind("nc_filler", t => {
    // A checkbox fires both input and change: render once.
    if (l.filler === t.checked) return;
    l.filler = t.checked;
    ncRerenderParts();
    const box = $("nc_filler"); if (box) box.focus();
  });
  ncBind("nc_step", t => l.step_angle = parseFloat(t.value)||90);
  ncBind("nc_prio", t => l.priority = parseInt(t.value,10)||1);
  ncBind("nc_label", t => l.label = t.value);
  ncBind("nc_pgrain", t => l.grain = t.value);
  ncBind("nc_mirror", t => l.mirror_mode = t.value);
  ncBind("nc_usebb", t => l.use_bounding_box = t.checked);
  ncBind("nc_commedge", t => l.common_edge = t.checked);
}
function ncRerenderParts(){
  const box = $("ncPartsTab");
  if (box){ box.innerHTML = ncPartsHtml(); ncRebindParts(); ncFieldCheck(); }
}
function ncRerenderParams(){
  const box = $("ncPartParams");
  if (box){ box.innerHTML = ncPartParamsHtml(); ncBindParams(); ncFieldCheck(); }
}

async function renderNestCreate(v){
  NC.cands = await loadNestableParts();
  // Pre-fill the sheet/part defaults from the org's saved settings, once per
  // fresh panel: coming back to an open panel keeps the user's edits.
  if (!NC.defaultsApplied){
    NC.defaultsApplied = true;
    try { const d = await api("GET", "/settings/nest-defaults"); ncApplyDefaults(d.defaults); }
    catch(e){ NC.defaultsNote = "The nesting defaults of the organization did not load: " + e.message +
      ". The panel shows its built-in values."; }
  }
  // Drop any preselection carried on the route (consumed into NC.lines by the
  // entry points). A new nest starts with no parts: nothing is added unpicked.
  delete ROUTE._parts;
  NC.selPart = Math.max(0, Math.min(NC.selPart, NC.lines.length - 1));
  if (!NC.name) NC.name = "Nest " + new Date().toISOString().slice(0,10);
  v.innerHTML =
    "<div class='head'><h2>New nest</h2>" +
    "<div class='nc-tabs'>" +
    "<button class='nc-tab" + (NC.tab==="sheets"?" on":"") + "' id='ncTabSheetsBtn'>Sheets</button>" +
    "<button class='nc-tab" + (NC.tab==="parts"?" on":"") + "' id='ncTabPartsBtn'>Parts</button>" +
    "</div>" +
    "<div class='grow'></div>" +
    "<label class='dim nc-namewrap'>Nest name <input id='nc_name' style='width:200px' value='" + esc(NC.name) + "'></label>" +
    "<button class='small' id='ncBack'>← Back</button></div>" +
    "<div class='card nc'>" +
    "<div id='ncSheetTab' style='" + (NC.tab==="sheets"?"":"display:none") + "'>" + ncSheetsHtml() + "</div>" +
    "<div id='ncPartsTab' style='" + (NC.tab==="parts"?"":"display:none") + "'>" + ncPartsHtml() + "</div>" +
    "<div class='nc-foot'>" +
      "<span class='dim'>Parts nest on the selected sheets. The sheet DXF is in millimetres, for a laser or a router.</span>" +
      "<div class='grow'></div>" +
      "<span class='dim' id='ncQueueWhy' role='status'></span>" +
      "<button class='primary' id='ncQueue' aria-describedby='ncQueueWhy'>Queue nest</button>" +
    "</div>" +
    "</div>";
  $("ncTabSheetsBtn").onclick = () => ncSwitchTab("sheets");
  $("ncTabPartsBtn").onclick = () => ncSwitchTab("parts");
  $("ncBack").onclick = () => { NC.active = false; go("laser-nests"); };
  $("nc_name").oninput = e => { NC.name = e.target.value; };
  $("ncQueue").onclick = () => queueLaserNest();
  ncBindSheets();
  ncRebindParts();
  ncFieldCheck();
}
function ncSwitchTab(tab){
  NC.tab = tab;
  $("ncSheetTab").style.display = tab === "sheets" ? "" : "none";
  $("ncPartsTab").style.display = tab === "parts" ? "" : "none";
  $("ncTabSheetsBtn").className = "nc-tab" + (tab === "sheets" ? " on" : "");
  $("ncTabPartsBtn").className = "nc-tab" + (tab === "parts" ? " on" : "");
  if (tab === "parts") attachThumbs($("ncPartsTab"));
  ncUpdateQueue();
}

async function queueLaserNest(){
  if (!NC.lines.length) return toast("Add at least one part", "err");
  if (NC.lines.every(l => l.filler)) return toast("Add at least one part that is not a filler part", "err");
  if (NC.sheets.some(sh => !isFinite(num(sh.width)) || num(sh.width) <= 0 ||
      !isFinite(num(sh.length)) || num(sh.length) <= 0))
    return toast("Sheet width and length must be positive numbers", "err");
  const mirrorMap = { original: [false, false], both: [false, true], mirror: [true, false] };
  // A blind layer needs its depth: check every line before the request goes out.
  for (const l of NC.lines){
    const roles = ncLineRoles(l);
    if (roles && roles.error)
      return toast("Set a blind depth (mm) for layer " + roles.error + " on " + ncPartName(l.item_id), "err");
  }
  const lines = NC.lines.map(l => {
    const mm = mirrorMap[l.mirror_mode] || [false, false];
    const roles = ncLineRoles(l);
    const row = {
      item_id: l.item_id,
      quantity: Math.max(1, l.quantity | 0),
      mirror: mm[0], allow_mirror: mm[1],
      grain: l.grain || "any",
      step_angle: l.step_angle || 90,
      priority: l.priority || 1,
      label: l.label || "",
      use_bounding_box: !!l.use_bounding_box,
      common_edge: !!l.common_edge,
      min_qty: l.min_qty | 0,
      filler_qty: l.filler ? 0 : l.filler_qty | 0,
      filler: !!l.filler,
    };
    // Only when the line pins at least one layer's role; all-auto sends
    // nothing and the nest keeps the name-based detection.
    if (Array.isArray(roles)) row.layer_roles = roles;
    return row;
  });
  // Lengths go in the panel's unit (`units`); a blank field goes as null and
  // the server uses its default (the field's placeholder).
  const body = {
    name: $("nc_name").value.trim() || "Nest",
    units: NC.units,
    stock_width_mm: num(NC.sheets[0].width),
    stock_height_mm: num(NC.sheets[0].length),
    sheets: NC.sheets.map(sh => ({
      width_mm: num(sh.width),
      length_mm: num(sh.length),
      quantity: sh.asNeeded ? null : Math.max(1, sh.quantity | 0),
    })),
    edge_margin_mm: num(NC.margin),
    spacing_x_mm: num(NC.spacingX),
    spacing_y_mm: num(NC.spacingY),
    // With both spacings 0 the worker falls back to the uniform gap, which
    // defaults to 5 mm: send it as 0 too so 0 × 0 really means touching.
    part_gap_mm: num(NC.spacingX) === 0 && num(NC.spacingY) === 0 ? 0 : undefined,
    grain_direction: NC.grain,
    nesting_corner: NC.corner,
    origin_x_mm: num(NC.originX),
    origin_y_mm: num(NC.originY),
    sheet_sheet_distance_mm: num(NC.ssd),
    guillotine: NC.guillotine,
    add_part_labels: NC.addLabels,
    fill_direction: NC.fill,
    auto_sheet_origins: NC.autoOrigins,
    fill_all_sheets: NC.fillAll,
    optimized_pairs: NC.optPairs,
    nest_in_cutouts: NC.nestInCutouts,
    default_part_unit: NC.partUnit !== "auto" ? NC.partUnit : undefined,
    parts: lines,
  };
  const q = $("ncQueue");
  try {
    NC.busy = true; q.disabled = true; q.textContent = "Queueing…";
    const pre = await api("POST", "/laser-nests/validate", body);
    NC.rebuilt = {}; NC.rebuiltMsg = "";
    ((pre && pre.rebuilt_parts) || []).forEach(p => { NC.rebuilt[p.item_id] = ncRebuiltLineText(p); });
    if (pre && pre.ok === false){
      const n = (pre.problems || []).length, msgs = [];
      if (n) msgs.push(n === 1 ? "One part line needs attention (marked below)." : n + " part lines need attention (marked below).");
      if (pre.mixed_material) msgs.push("The parts are different materials: nest each material separately.");
      if (pre.mixed_thickness) msgs.push("The parts are different thicknesses: nest each thickness separately.");
      // Only materials or thicknesses differ, no part line is broken: that is
      // the user's call, not an error — ask to nest them together anyway.
      const mixedOnly = n === 0 && (pre.mixed_material || pre.mixed_thickness);
      if (mixedOnly){
        const reasons = [];
        if (pre.mixed_material) reasons.push("materials");
        if (pre.mixed_thickness) reasons.push("thicknesses");
        if (!confirm("The selected parts have different " + reasons.join(" and ") +
            ". Nest them in the same run anyway?")){
          NC.preflight = {};
          NC.preflightMsg = msgs.join(" ");
          NC.busy = false; q.textContent = "Queue nest";
          ncSwitchTab("parts");
          ncRerenderParts();
          return;
        }
        body.mixed_ok = true;
      } else {
        // Show each problem on its part line, and what to do, on the Parts tab.
        NC.preflight = {};
        (pre.problems || []).forEach(p => { NC.preflight[p.item_id] = p.problem; });
        NC.preflightMsg = msgs.join(" ");
        NC.busy = false; q.textContent = "Queue nest";
        ncSwitchTab("parts");
        ncRerenderParts();
        return;
      }
    }
    const rebuilt = (pre && pre.rebuilt_parts) || [];
    if (rebuilt.length && (await openModal("Queue the nest with rebuilt parts?", [],
        { label: "Queue nest" }, ncRebuiltConfirmHTML(rebuilt))) === null){
      NC.preflight = {};
      NC.preflightMsg = "";
      NC.rebuiltMsg = "SolidCraft rebuilt parts of this nest with another shape (marked below). " + REBUILT_WHAT_TO_DO;
      NC.busy = false; q.textContent = "Queue nest";
      ncSwitchTab("parts");
      ncRerenderParts();
      // The dialog gives the focus back while the button is still disabled, so give it again.
      q.focus();
      return;
    }
    const r = await api("POST", "/laser-nests", body);
    NC = ncDefaultState();
    toast("Nest queued (" + r.nest.status + ")", "ok");
    go("laser-nests");
  } catch(e){ toast("Create failed: " + e.message, "err");
    NC.busy = false;
    const q2 = $("ncQueue"); if (q2) q2.textContent = "Queue nest";
    ncUpdateQueue(); }   // re-check: fields stay editable while the request runs
}

// Thin wrapper so the Items bulk action still works: it jumps to the Laser
// Nests view and opens the create panel (Parts tab) with those parts pre-added.
function openLaserNestDialog(itemIds){
  if (!itemIds.length) return toast("Select one or more items first", "err");
  NC = ncDefaultState();
  NC.lines = itemIds.map(id => ({ item_id: id, quantity: 1, mirror_mode: "original",
    grain: "any", step_angle: 90, priority: 1, label: "", use_bounding_box: false,
    common_edge: false, min_qty: 0, filler_qty: 0, filler: false }));
  NC.active = true; NC.tab = "parts"; NC.selPart = 0;
  go("laser-nests");
}
function num(s, d){ const n = parseFloat(s); return isFinite(n) ? n : (d === undefined ? NaN : d); }

// Open the create panel filled from a finished, failed or cancelled run, so it
// can be changed (another sheet size, fewer copies) and queued as a new nest.
// Sizes come back in the reader's display unit.
function editNestAsNew(n, parts){
  NC = ncDefaultState();
  NC.defaultsApplied = true;   // the run's own values, not the org defaults
  NC.units = "mm";
  NC.name = n.name;
  const defs = (n.sheet_defs && n.sheet_defs.length) ? n.sheet_defs
    : [{ widthMm: n.stock_width_mm, lengthMm: n.stock_height_mm, quantity: null }];
  NC.sheets = defs.map(d => ({ width: d.widthMm, length: d.lengthMm,
    asNeeded: d.quantity == null, quantity: d.quantity || 1 }));
  NC.margin = n.edge_margin_mm; NC.spacingX = n.spacing_x_mm; NC.spacingY = n.spacing_y_mm;
  NC.originX = n.origin_x_mm || 0; NC.originY = n.origin_y_mm || 0;
  NC.ssd = n.sheet_sheet_distance_mm || 0;
  NC.grain = n.grain_direction || "along_length"; NC.corner = n.nesting_corner || "lower_left";
  NC.fill = n.fill_direction || "auto";
  NC.guillotine = !!n.guillotine; NC.autoOrigins = n.auto_sheet_origins !== false;
  NC.addLabels = !!n.add_part_labels; NC.optPairs = !!n.optimized_pairs; NC.fillAll = !!n.fill_all_sheets;
  NC.nestInCutouts = !!n.nest_in_cutouts;
  // Stored as a concrete unit; "mm" behaves like Auto (a file's own units win).
  NC.partUnit = n.default_part_unit === "in" ? "in" : "auto";
  NC.lines = [...parts].sort((a, b) => (a.ordinal || 0) - (b.ordinal || 0)).map(p => {
    const l = {
      item_id: p.item_id, quantity: p.quantity,
      mirror_mode: p.mirror ? "mirror" : (p.allow_mirror ? "both" : "original"),
      grain: p.part_grain || "any", step_angle: p.step_angle || 90, priority: p.priority || 1,
      label: p.label || "", use_bounding_box: !!p.use_bounding_box, common_edge: !!p.common_edge,
      min_qty: p.min_qty || 0, filler_qty: p.filler_qty || 0, filler: !!p.filler, pn: p.part_number,
      layers: {}, layerDepths: {} };
    (p.layer_roles || []).forEach(r => {
      l.layers[r.layer] = r.role;
      if (r.depth_mm != null) l.layerDepths[r.layer] = r.depth_mm;
    });
    return l;
  });
  // The run's values are stored in millimetres; the panel opens in the org's
  // nesting default unit (Settings › Units), like a fresh panel.
  if ((typeof UNITS !== "undefined" && UNITS && UNITS.nest) === "in") ncConvertUnits("in");
  NC.active = true; NC.tab = "sheets"; NC.selPart = 0;
  go("laser-nests");
}

// Laser Nests view: a create panel (when "New nest" is active) plus history.
async function viewLaserNests(v){
  if (NC.active){
    // Already rendered this panel (e.g. a timer re-render) → keep it as-is so
    // the user's in-progress form is not wiped.
    if (v.querySelector(".nc")) return;
    v.innerHTML = "<div class='head'><h2>Nesting</h2><span class='spinner'></span> Loading parts…</div>";
    try { await renderNestCreate(v); }
    catch(e){
      v.innerHTML = "<div class='head'><h2>Nesting</h2><div class='grow'></div>" +
        "<button class='small' id='ncBack'>← Back</button></div>" +
        emptyState("ic-warning", "The nesting parts did not load", e.message,
          "<button class='small' id='ncRetry'>Retry</button>");
      $("ncBack").onclick = () => { NC.active = false; go("laser-nests"); };
      $("ncRetry").onclick = () => go("laser-nests");
    }
    return;
  }
  let d;
  try { d = await api("GET", "/laser-nests?limit=50"); }
  catch(e){ v.innerHTML = "<div class='head'><h2>Nesting</h2></div>" + emptyState("ic-warning", "Could not load the nests", e.message); return; }
  const nests = d.nests || [];
  if (ROUTE.nest && !nests.some(n => n.id === ROUTE.nest)){
    const one = await api("GET", "/laser-nests/" + encodeURIComponent(ROUTE.nest)).catch(() => null);
    if (one && one.detail && one.detail.nest) nests.unshift(one.detail.nest);
  }
  const disp = smDisp();
  v.innerHTML =
    "<div class='head'><h2>Nesting</h2>" +
    "<span class='dim'>Flat patterns laid out on sheets for a laser or a router.</span>" +
    "<div class='grow'></div>" +
    "<span class='dim'>Sizes in:</span> " +
    "<div class='seg' id='ln-disp'>" +
    "<button data-disp='mm' class='" + (disp === "mm" ? "on" : "") + "'>mm</button>" +
    "<button data-disp='in' class='" + (disp === "in" ? "on" : "") + "'>inch</button>" +
    "</div>" +
    "<button class='primary' id='lnNew'>+ New nest</button></div>" +
    (nests.length
      ? "<div class='card ln-list'>" + nests.map(n => nestRow(n, typeof TASKS !== "undefined" ? TASKS.jobs : null)).join("") + "</div>"
      : emptyState("ic-sheet-metal", "No nests yet",
          "Choose DXF files or sheet-metal parts here or in Items."));
  $("ln-disp").onclick = e => {
    const b = e.target.closest("[data-disp]"); if (!b) return;
    localStorage.setItem("pdm_display_unit", b.dataset.disp);
    render(false);
  };
  const nn = $("lnNew");
  if (nn) nn.onclick = () => { NC = ncDefaultState(); NC.active = true; go("laser-nests"); };
  v.querySelectorAll(".ln-row").forEach(row => {
    row.onclick = () => toggleNestDetail(row);
  });
}
function statusPill(s){
  const cls = { completed:"ok", running:"run", queued:"run", failed:"err", cancelled:"dim" }[s] || "dim";
  return "<span class='ln-status " + cls + "'>" + esc(s) + "</span>";
}
// A run's error in plain words; the engine's own message follows as detail.
function nestErrorText(err){
  const m = /partial demand: (\d+) copies could not be placed within (\d+) sheets/.exec(err || "");
  if (!m) return esc(err);
  const k = +m[1];
  return (k === 1 ? "1 copy" : k + " copies") + " did not fit. Add a sheet size, allow more sheets or " +
    "reduce quantities, then use Edit and re-run. Details: " + esc(err);
}
// The banner at the top of a finished nest that has rebuilt parts. "" when there are none.
function nestRebuiltHtml(parts){
  if (!Array.isArray(parts) || !parts.length) return "";
  return "<div class='banner' role='alert'><div><b>Rebuilt by SolidCraft.</b> SolidCraft rebuilt the design of " +
    (parts.length === 1 ? "this part with another shape than the one saved in it, so its flat pattern in this nest has"
      : "these parts with another shape than the one saved in it, so their flat patterns in this nest have") +
    " the rebuilt shape:<ul>" +
    parts.map(p => "<li><b>" + esc(p.part_number) + "</b>: " + esc((p.rebuilt_bodies || []).join(" | ")) + "</li>").join("") +
    "</ul>" + esc(REBUILT_WHAT_TO_DO) + " Then nest the parts again.</div></div>";
}
function nestRow(n, jobs){
  const u = smDisp();
  const grain = (n.grain_direction && n.grain_direction !== "any")
    ? " · grain " + esc(n.grain_direction.replace("along_","")) : "";
  const prog = (typeof nestProgressInner === "function") ? nestProgressInner(n, jobs) : "";
  return "<div class='ln-row' data-id='" + n.id + "' data-status='" + esc(n.status) + "'>" +
    "<div class='ln-top'><b>" + esc(n.name) + "</b> " + statusPill(n.status) +
    " <span class='ln-prog'>" + prog + "</span>" +
    (n.stale ? " <span class='badge'>stale</span>" : "") +
    // The parts that SolidCraft rebuilt. A server that does not send the key gives none.
    (Array.isArray(n.rebuilt_parts) && n.rebuilt_parts.length
      ? " <span class='badge' title='" + esc(n.rebuilt_parts.map(p => p.part_number).join(", ")) +
        "'>rebuilt parts: " + n.rebuilt_parts.length + "</span>" : "") +
    " <span class='dim'>" + fmtSize(n.stock_width_mm, n.stock_height_mm, u) +
    grain +
    (n.material ? " · " + esc(n.material) : "") + " · " + fmtTime(n.created_at) + "</span></div>" +
    (n.stale ? "<div class='dim ln-err'>Stale: " + esc(n.stale_reason || "a source part changed after this run") + "</div>" : "") +
    (n.error ? "<div class='dim ln-err'>" + nestErrorText(n.error) + "</div>" : "") +
    "<div class='ln-detail' id='ln-" + n.id + "'></div>" +
    "</div>";
}
async function toggleNestDetail(row, force){
  const id = row.dataset.id;
  const box = document.getElementById("ln-" + id);
  if (!box) return;
  // A poll that sees a new status passes force so an open nest loads its sheets
  // instead of only folding shut.
  if (box.dataset.loaded === "1" && !force){ box.style.display = box.style.display === "none" ? "" : "none"; return; }
  box.style.display = "";
  box.innerHTML = "<span class='dim'>loading…</span>";
  try {
    const d = await api("GET", "/laser-nests/" + id);
    const det = d.detail, n = det.nest;
    const sheets = det.sheets || [];
    const u = smDisp();
    const spacing = (n.spacing_x_mm || n.spacing_y_mm)
      ? " · spacing " + fmtSize(n.spacing_x_mm, n.spacing_y_mm, u) : "";
    const margin = n.edge_margin_mm != null ? " · margin " + fmtLen(n.edge_margin_mm, u) : "";
    const grain = (n.grain_direction && n.grain_direction !== "any")
      ? " · grain " + n.grain_direction.replace("along_","") : "";
    const corner = (n.nesting_corner && n.nesting_corner !== "lower_left")
      ? " · " + n.nesting_corner.replace(/_/g," ") : "";
    const defs = (n.sheet_defs && n.sheet_defs.length > 1)
      ? " · sizes: " + n.sheet_defs.map(d2 => fmtSize(d2.widthMm, d2.lengthMm, u) +
          (d2.quantity == null ? " (as needed)" : " ×" + d2.quantity)).join(", ") : "";
    // Copies placed for each line (a filler line's quantity is only the most it may get).
    const placed = {};
    (det.placements||[]).forEach(pl => { placed[pl.part_index] = (placed[pl.part_index] || 0) + 1; });
    const copies = p => n.status !== "completed" ? (p.filler ? 0 : p.quantity)
      : p.filler || p.filler_qty ? placed[p.ordinal] || 0 : p.quantity;
    const partLines = (det.parts||[]).map(p => {
      const tags = [];
      const rebuiltBadge = (p.rebuilt_bodies && p.rebuilt_bodies.length)
        ? " <span class='badge' title='" + esc(p.rebuilt_bodies.join(" | ")) + "'>rebuilt by SolidCraft</span>" : "";
      if (p.filler) tags.push("filler, up to " + p.quantity);
      else if (p.filler_qty) tags.push("up to " + p.filler_qty + " extra as filler");
      if (p.mirror) tags.push("mirrored");
      if (p.allow_mirror) tags.push("flips allowed");
      if (p.part_grain && p.part_grain !== "any") tags.push(p.part_grain.replace("along_","") + " grain");
      if (p.step_angle && p.step_angle !== 90) tags.push(p.step_angle + "° steps");
      if (p.use_bounding_box) tags.push("bounding box");
      if (p.label) tags.push("“" + p.label + "”");
      return "<div class='ln-partline'><b>" + esc(p.part_number) + "</b> ×" + copies(p) + rebuiltBadge +
        (tags.length ? " <span class='dim'>(" + esc(tags.join(", ")) + ")</span>" : "") + "</div>";
    }).join("");
    const noSheets = { failed: "No sheets: the run failed.", cancelled: "No sheets: the run was cancelled.",
      completed: "No sheets were produced." }[n.status] || "No sheets yet (still " + esc(n.status) + ").";
    const finished = ["completed", "failed", "cancelled"].includes(n.status);
    box.innerHTML = nestRebuiltHtml(det.rebuilt_parts) +
      "<div class='ln-meta dim'>" + (det.parts||[]).reduce((a,p)=>a+copies(p),0) +
      " part(s) across " + det.parts.length + " line item(s) · " + sheets.length + " sheet(s)" +
      spacing + margin + esc(grain) + esc(corner) + defs + "</div>" +
      (partLines ? "<div class='ln-partlines dim'>" + partLines + "</div>" : "") +
      (sheets.length ? "<div class='ln-sheets'>" + sheets.map(s => sheetCard(n.id, s, nestSheetSize(n, u))).join("") + "</div>" :
        "<div class='dim'>" + noSheets + "</div>") +
      (finished ? "<div class='ln-actions'>" +
        (n.status === "completed" ? "<button class='small' data-act='pkg'>Download package (.zip)</button>" : "") +
        "<button class='small' data-act='rerun'>Re-run</button>" +
        "<button class='small' data-act='edit'>Edit and re-run</button></div>" : "") +
      (n.status === "running" || n.status === "queued" ? "<div class='ln-actions'><button class='small' data-act='cancel'>Cancel</button></div>" : "");
    box.dataset.loaded = "1";
    const act = (name, fn) => { const b = box.querySelector("[data-act=" + name + "]");
      if (b) b.onclick = e => { e.stopPropagation(); fn(); }; };
    act("pkg", () => downloadNestPackage(n.id, n.name));
    act("rerun", () => rerunNest(n.id));
    act("edit", () => editNestAsNew(n, det.parts || []));
    act("cancel", () => cancelNest(n.id));
    box.querySelectorAll("[data-dl]").forEach(b =>
      b.onclick = e => { e.stopPropagation(); downloadNestSheet(n.id, b.dataset.dl, n.name); });
    if (n.status === "completed" && box.querySelector("[data-router]")){
      for (const sheet of sheets){
        const area = box.querySelector("[data-router='" + sheet.sheet_index + "']");
        if (area) area.querySelector("button").onclick = () => queueRouterPrograms(n, sheet, box);
      }
      refreshRouterPrograms(n.id, box);
    }
    // Previews (authenticated SVG).
    for (const s of sheets){
      if (!s.preview_sha) continue;
      fetch("/laser-nests/" + n.id + "/sheets/" + s.sheet_index + "/preview",
        { headers: { "Authorization": "Bearer " + TOKEN } })
        .then(r => r.ok ? r.blob() : Promise.reject(new Error("preview failed")))
        .then(b => { const el = box.querySelector("img[data-sheet='" + s.sheet_index + "']");
          if (el) el.src = URL.createObjectURL(b); })
        .catch(() => {});
    }
  } catch(e){
    box.innerHTML = "<span class='dim'>failed to load: " + esc(e.message) + "</span>";
  }
}
// The sheet size of every sheet of a nest that uses one size ("" when it uses
// several: the server does not say which sheet has which size).
function nestSheetSize(n, unit){
  const defs = (n.sheet_defs || []).filter(d => d && d.widthMm > 0 && d.lengthMm > 0);
  const sizes = new Set(defs.map(d => d.widthMm + "x" + d.lengthMm));
  if (sizes.size > 1) return "";
  if (defs.length) return fmtSize(defs[0].widthMm, defs[0].lengthMm, unit);
  return n.stock_width_mm > 0 && n.stock_height_mm > 0 ? fmtSize(n.stock_width_mm, n.stock_height_mm, unit) : "";
}
// A finished sheet: its drawing and the text line that describes it (BX3).
function sheetCard(nestId, s, size){
  const sum = "lnsum-" + nestId + "-" + s.sheet_index;
  return "<div class='ln-sheet'><img data-sheet='" + s.sheet_index + "' alt='Layout of sheet " + s.sheet_index + "'" +
    " aria-describedby='" + sum + "' class='ln-preview'>" +
    "<div class='ln-sheetmeta' id='" + sum + "'>Sheet " + s.sheet_index + (size ? " · " + esc(size) : "") +
    " · " + s.placed_count + " part(s)" +
    (s.strip_width_mm ? " · strip " + fmtLen(s.strip_width_mm, smDisp()) : "") +
    (s.utilization ? " · " + Math.round(s.utilization*100) + "% fill" : "") +
    "</div>" +
    (s.dxf_sha ? "<button class='small' data-dl='" + s.sheet_index + "'>DXF</button>" : "") +
    (s.dxf_sha && s.mounts && isRole("editor") ?
      "<div data-router='" + s.sheet_index + "'><button class='small'" +
      (!s.mounts.enough_room || !s.mounts.holes?.length ? " disabled title='This sheet needs a complete mounting-hole layout'" : "") +
      ">Build router programs</button><div data-router-result aria-live='polite'></div></div>" : "") +
    (s.dxf_sha && s.mounts && (!s.mounts.enough_room || !s.mounts.holes?.length) ?
      "<div class='dim'>Mounting holes: " + esc(s.mounts.note || "no mounting holes were placed on this sheet.") + " <a href='#' onclick='event.preventDefault();go(\"settings\")'>Settings › Nesting defaults</a></div>" : "") +
    "</div>";
}
const CAMCRAFT_MATERIALS = ["mdf", "plywood", "hardwood", "softwood", "acrylic", "hdpe", "plastics_pom", "aluminium_6061", "mild_steel", "stainless_304", "grey_cast_iron", "brass"];
async function queueRouterPrograms(nest, sheet, box){
  let runners = [];
  try {
    const r = await api("GET", "/runners");
    if (Array.isArray(r.runners)) runners = r.runners;
  } catch(e) { /* fall back to typed tool names */ }
  const rememberedPool = (() => { try { return localStorage.getItem("router_pool") || ""; } catch(e) { return ""; } })();
  const rememberedTools = (() => { try { return JSON.parse(localStorage.getItem("router_tools") || "{}"); } catch(e) { return {}; } })();
  const selectedPool = runners.find(r => r.pool === rememberedPool) || runners[0] || null;
  // The outside tool the nest kept its mounting holes clear of, as its manifest records it.
  const widestOutside = sheet.mounts?.outside_tool_diameter_mm;
  const toolOptions = (entry) => (entry && Array.isArray(entry.tools) && entry.tools.length)
    ? entry.tools.filter(t => typeof t.name === "string" && typeof t.diameter === "number" && t.diameter > 0)
        .map(t => ({ value: t.name, label: `${t.name} (Ø ${t.diameter} mm)`, diameter: t.diameter }))
    : null;
  const pickTool = { value: "", label: "Select a tool" };
  const fields = [];
  if (runners.length) {
    fields.push({
      id: "pool", label: "CAM runner pool", type: "select",
      options: runners.map(r => ({ value: r.pool, label: r.online ? r.pool : `${r.pool} (no runner online)` })),
      value: selectedPool ? selectedPool.pool : undefined,
      onChange: (value, inputs) => {
        const entry = runners.find(r => r.pool === value);
        for (const id of ["mount_tool", "inside_tool", "outside_tool"]) {
          // A pool whose runner couldn't read its template lists no tools: they are typed then.
          const opts = toolOptions(entry);
          const el = document.createElement(opts ? "select" : "input");
          el.id = inputs[id].id; el.required = true;
          for (const o of opts ? [pickTool, ...opts] : []) {
            const op = document.createElement("option"); op.value = o.value; op.textContent = o.label; el.appendChild(op);
          }
          inputs[id].replaceWith(el);
          inputs[id] = el;
        }
      },
    });
  } else {
    fields.push({ id: "pool", label: "CAM runner pool", required: true });
  }
  for (const [id, label] of [
    ["mount_tool", "Program 1 mounting-hole end mill"],
    ["inside_tool", "Program 2 inside-cut tool"],
    ["outside_tool", "Program 3 outside-cut tool"],
  ]) {
    const opts = toolOptions(selectedPool);
    if (opts) {
      fields.push({ id, label, type: "select", required: true, options: [pickTool, ...opts],
        value: opts.some(o => o.value === rememberedTools[id]) ? rememberedTools[id] : "" });
    } else {
      fields.push({ id, label, required: true });
    }
  }
  if (nest.material && typeof nest.material === "string" && nest.material.trim() !== "") {
    const match = CAMCRAFT_MATERIALS.find(m => m === nest.material.trim().toLowerCase());
    fields.push({
      id: "material", label: "CamCraft material", type: "select", required: true,
      options: [{ value: "", label: "Select the CamCraft material" }, ...CAMCRAFT_MATERIALS.map(m => ({ value: m, label: m }))],
      value: match || "",
    });
  }
  fields.push({
    id: "inside_hold", label: "Inside cut-out hold", type: "select",
    options: [
      { value: "", label: "Shop default" },
      { value: "vacuum", label: "Vacuum" },
      { value: "tabs", label: "Tabs" },
      { value: "onion_skin", label: "Onion skin" },
    ],
  });
  const queued = await openModal("Build router programs", fields, {
    label: "Queue build and post",
    busyLabel: "Queuing…",
    onSubmit: async values => {
      const pool = String(values.pool ?? "").trim();
      const tools = {
        mount_tool: String(values.mount_tool ?? "").trim(),
        inside_tool: String(values.inside_tool ?? "").trim(),
        outside_tool: String(values.outside_tool ?? "").trim(),
      };
      if (!pool || !tools.mount_tool || !tools.inside_tool || !tools.outside_tool) {
        throw new Error("Enter the CAM pool and all three template tool names.");
      }
      const entry = runners.find(r => r.pool === pool);
      const outside = entry?.tools?.find(t => t.name === tools.outside_tool);
      if (outside && widestOutside > 0 && outside.diameter > widestOutside + 0.001) {
        throw new Error("The outside tool is " + outside.diameter + " mm wide. This nest placed its mounting holes for one of up to " + widestOutside + " mm, so the cut could run into them. Pick a narrower tool, or set the outside-cut tool diameter in Nesting defaults and nest again.");
      }
      if (nest.material && typeof nest.material === "string" && nest.material.trim() !== "" && !values.material) {
        throw new Error("Pick the CamCraft material for this nest's material; without it the tools would run at their default cutting data.");
      }
      try {
        localStorage.setItem("router_pool", pool);
        localStorage.setItem("router_tools", JSON.stringify(tools));
      } catch(e) {}
      const router = { nest: nest.id, sheet_index: sheet.sheet_index, ...tools };
      if (values.inside_hold) router.inside_hold = values.inside_hold;
      if (values.material) router.material = values.material;
      const job = await api("POST", "/jobs", { kind: "cam.sheet", pool, max_attempts: 1, payload: { router } });
      if (entry && !entry.online) toast("Queued, but no CAM runner has reported from " + pool + " in the last 10 minutes. The job waits until one asks for work.", "err", 10000);
      return job;
    },
  }, "<p>Use the tool names from the CamCraft sheet template. The CAM runner verifies and posts each job in order.</p>");
  if (queued) refreshRouterPrograms(nest.id, box);
}

async function refreshRouterPrograms(nestId, box){
  clearTimeout(box.routerRefresh);
  const request = Symbol();
  box.routerRequest = request;
  try {
    const {jobs} = await api("GET", "/jobs?router_nest=" + encodeURIComponent(nestId));
    if (!box.isConnected || box.routerRequest !== request) return;
    let active = false;
    for (const area of box.querySelectorAll("[data-router]")){
      const job = jobs.find(j => String(j.payload?.router?.sheet_index) === area.dataset.router);
      if (!job) continue;
      const result = area.querySelector("[data-router-result]");
      const building = ["queued", "running"].includes(job.status);
      const button = area.querySelector("button");
      if (!button.title) button.disabled = building;
      active ||= building;
      if (building) {
        result.textContent = job.progress_note || (job.status === "queued" ? "Queued for CAM runner" : "Building router programs…");
      } else if (job.status === "done" && job.result?.posted?.length > 0) {
        const programs = job.result.posted.slice().sort((a,b) => a.stage - b.stage);
        const setup = job.result.setup_sheet;
        result.innerHTML = "<ol>" + programs.map(program =>
          "<li><button class='small' data-nc='" + esc(program.id) + "'>" + esc(program.name) + "</button></li>").join("") +
          "</ol>" + (setup ? "<button class='small' data-setup>Download setup sheet</button>" : "");
        for (const item of result.querySelectorAll("[data-nc]")){
          item.onclick = () => downloadDesign("/nc-programs/" + encodeURIComponent(item.dataset.nc) + "/file", item.textContent);
        }
        if (setup) result.querySelector("[data-setup]").onclick = () =>
          downloadDesign("/versions/" + encodeURIComponent(setup.version_id) + "/blob", setup.name);
      } else {
        result.textContent = job.last_error || job.status;
      }
    }
    if (active) box.routerRefresh = setTimeout(() => {
      if (box.isConnected) refreshRouterPrograms(nestId, box);
    }, 2500);
  } catch(e) {
    if (box.isConnected && box.routerRequest === request){
      for (const status of box.querySelectorAll("[data-router-result]")) status.textContent = e.message;
    }
  }
}
// Download names carry the nest's name, so repeated downloads do not pile up
// as "nest-package (1).zip"; characters a file system refuses become "-".
function nestFileName(name, suffix){
  const base = String(name || "").replace(/[\\/:*?"<>|\x00-\x1f]+/g, "-").replace(/\s+/g, " ").trim();
  return (base || "nest") + suffix;
}
async function downloadNestSheet(nestId, idx, name){
  try {
    const buf = await api("GET", "/laser-nests/" + nestId + "/sheets/" + idx + "/dxf");
    saveBuffer(buf, nestFileName(name, " - sheet " + idx + ".dxf"), "application/dxf");
  } catch(e){ toast("Download failed: " + e.message, "err"); }
}
async function downloadNestPackage(nestId, name){
  try {
    const buf = await api("GET", "/laser-nests/" + nestId + "/package");
    saveBuffer(buf, nestFileName(name, ".zip"), "application/zip");
  } catch(e){ toast("Package download failed: " + e.message, "err"); }
}
function saveBuffer(buf, name, type){
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([buf], { type }));
  a.download = name; a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 4000);
}
async function cancelNest(nestId){
  try { await api("POST", "/laser-nests/" + nestId + "/cancel"); toast("Nest cancelled", "ok"); go("laser-nests"); }
  catch(e){ toast("Could not cancel the nest: " + e.message, "err"); }
}
async function rerunNest(nestId){
  try { const r = await api("POST", "/laser-nests/" + nestId + "/rerun"); toast("Re-run queued. Status: " + humanize(r.nest.status), "ok"); go("laser-nests"); }
  catch(e){ toast("Could not re-run the nest: " + e.message, "err"); }
}
async function downloadLatest(it){
  try {
    const d = await api("GET", "/items/" + it.id);
    const head = d.head_version;
    if (!head){ toast(it.part_number + " has no versions to download yet", "err"); return; }
    await saveVersionBlob(head, head.filename || it.filename || it.part_number);
  } catch(e){ toast("Could not download " + it.part_number + ": " + e.message, "err"); }
}
// The tag a version row shows: "Design change" for the first check-in of a major version after
// V1, "Minor update" for a later check-in in the same major version, nothing for the first
// version. The portal shows one number (v5); the API keeps version and revision.
function versionChangeTag(v){
  if (!v || v.version == null || v.revision == null) return "";
  if (v.revision > 1) return "Minor update";
  return v.version > 1 ? "Design change" : "";
}
// The check-in question "What changed?". A design change starts a new major version and flags
// NC programs and laser nests made from this item for review. A minor update stays in the
// current major version. Both give the next v number. Nothing is preselected: the user answers.
function changeKindField(head){
  return { id:"change", label:"What changed? (required)", type:"select", required:true, value:"",
    options:[{ value:"", label:"Choose one" },
      { value:"design", label:"Design change" },
      { value:"minor", label:"Minor update" }] };
}
// A local clock time ("17:05"), with the date when it is not today. For a lock's end (fmtTime
// only knows the past) and for messages that stay on screen (a relative time goes stale).
function clockTime(iso){
  const t = Date.parse(iso);
  if (isNaN(t)) return "—";
  const d = new Date(t), p = n => String(n).padStart(2, "0");
  const hm = p(d.getHours()) + ":" + p(d.getMinutes());
  return d.toDateString() === new Date().toDateString() ? hm
    : d.getFullYear() + "-" + p(d.getMonth() + 1) + "-" + p(d.getDate()) + " " + hm;
}
// "checked out by Ana on WS-12 3h ago · lock ends at 17:05" (item header, release dialog).
// Checkouts made in this portal record the server's host name as the workstation.
function lockSummary(lock){
  const ws = !lock.workstation ? "" : lock.workstation === location.hostname ? " in the web portal" : " on " + lock.workstation;
  return "checked out by " + (lock.user_id === myId() ? "you" : lockName(lock)) + ws + " " +
    fmtTime(lock.acquired_at) + " · lock ends at " + clockTime(lock.lease_expires_at);
}
function lockHeldError(lock){
  if (lock.user_id === myId()){
    const e = new Error("You have this item checked out on " + (lock.workstation || "another computer") +
      " (lock ends at " + clockTime(lock.lease_expires_at) + "). Open the item and choose Take over, then try again.");
    e.lockHeld = true;
    return e;
  }
  const e = new Error(lockName(lock) + " has this item checked out (lock ends at " + clockTime(lock.lease_expires_at) +
    "). Ask them to check in or to choose Undo checkout, then try again.");
  e.lockHeld = true;
  return e;
}
// The head moved on from the version the user worked from: say who checked in what, and
// what to do. err.conflict.seq is the newer version, for the banner's Download button.
function newerVersionError(head, base){
  const what = "v" + head.seq + " was checked in by " + (head.author_name || "someone") + " at " +
    clockTime(head.committed_at) + (base != null ? " after you opened v" + base : "");
  const e = new Error(what + ". Your file was not checked in. Download v" + head.seq +
    ", merge your changes, then check in again.");
  e.conflict = { seq: head.seq, what };
  return e;
}
// Refuse early, before a lock or an upload, when the item moved on from `base` or someone
// else holds it. `base` is the seq of the version the user was looking at, null for an item
// with no versions yet, or "head" for a file that goes on top of whatever is current (an
// import not started from a version on screen). Returns the item as read.
async function checkinPrecheck(itemId, base){
  if (base === undefined) throw new Error("The check-in did not say which version it builds on.");
  const cur = await api("GET", "/items/" + itemId);
  const head = cur.head_version;
  if (head && base !== "head" && head.seq !== base) throw newerVersionError(head, base);
  if (cur.lock && (cur.lock.user_id !== myId() || (cur.lock.workstation && cur.lock.workstation !== location.hostname)))
    throw lockHeldError(cur.lock);
  return cur;
}
// Turn the server's check-in refusals (409) into what happened and what to do next.
async function checkinRefusal(itemId, e, base){
  if (e.status !== 409) return e;
  const msg = String(e.message || ""), reason = e.reason || "";
  try {
    if (reason === "stale_base" || /stale base|no base version/.test(msg)){
      const h = (await api("GET", "/items/" + itemId)).head_version;
      if (h) return newerVersionError(h, base);
    } else if (reason === "held_elsewhere" || /locked by another user|lock held by another user/.test(msg)){
      const l = (await api("GET", "/items/" + itemId)).lock;
      if (l) return lockHeldError(l);
    } else if (reason === "not_checked_out" || /no active checkout/.test(msg)){
      return new Error("Your lock ended before the check-in finished. Check out again, then try again.");
    }
  } catch(_){ /* keep the server's own words below */ }
  return e;
}
// Check an uploaded blob in as the next version on top of `base` (see checkinPrecheck), sending
// that base so the server refuses a stale one too. Checks the item out when it is free and lets
// go of that checkout again if the check-in fails: a refused check-in never leaves a lock behind.
async function commitVersion(itemId, base, blob, fields){
  const cur = await checkinPrecheck(itemId, base);
  const took = !cur.lock;
  if (took) await api("POST", "/items/" + itemId + "/checkout", { workstation: location.hostname });
  try {
    const d = await api("POST", "/items/" + itemId + "/checkin",
      Object.assign({ sha256: blob.sha256, size: blob.size_bytes, base_version: base, workstation: location.hostname }, fields));
    ALLITEMS = []; ALLITEMS_AT = 0;
    return { version: d.version, cur };
  } catch(e){
    if (took) await api("DELETE", "/items/" + itemId + "/checkout?" + workstationQuery()).catch(() => {});
    throw await checkinRefusal(itemId, e, base);
  }
}
// PUT /blobs with upload progress (fetch reports none). Sends the File itself rather than a
// copy read into memory. onProgress(loaded, total) in bytes.
function uploadBlob(data, onProgress){
  return new Promise((resolve, reject) => {
    const x = new XMLHttpRequest();
    x.open("PUT", "/blobs");
    if (TOKEN) x.setRequestHeader("Authorization", "Bearer " + TOKEN);
    if (onProgress) x.upload.onprogress = e => { if (e.lengthComputable) onProgress(e.loaded, e.total); };
    x.onload = () => {
      let d = null;
      try { d = JSON.parse(x.responseText); } catch(_){}
      if (x.status >= 200 && x.status < 300 && d && d.blob) return resolve(d);
      let msg = d && d.error ? (typeof d.error === "string" ? d.error : d.error.message) : "";
      if (x.status === 413) msg = "The file is larger than this server accepts.";
      else if (x.status === 401) msg = "Your session has ended. Sign in again, then try again.";
      const e = new Error(msg || "The server did not accept the file.");
      e.status = x.status;
      reject(e);
    };
    x.onerror = () => reject(new Error("The connection dropped during the upload. Check the network, then try again."));
    x.send(data);
  });
}
// Upload a file and check it in on top of `base` (see checkinPrecheck). With "head", the head
// as read before the upload is the base: a version checked in during the upload still wins.
// newVersion: true for a design change (a new major version, V2 - R1, which flags NC programs
// and laser nests made from the old one for review), false for a minor update (V1 - R2).
async function checkinItem(itemId, file, msg, filename, base, onProgress, newVersion){
  const cur = await checkinPrecheck(itemId, base);
  if (base === "head") base = cur.head_version ? cur.head_version.seq : null;
  const up = await uploadBlob(file, onProgress);
  return commitVersion(itemId, base, up.blob, {
    commit_message: msg || "", filename: filename || file.name, mime_type: file.type || null,
    new_version: newVersion === true,
  });
}
// A floating panel listing uploads with their progress, outcome and a Retry for failures.
// It stays until closed so failures are not missed; leaving the page while one runs asks first.
let UPLOAD_PANEL = null;
function uploadPanel(){
  if (UPLOAD_PANEL && UPLOAD_PANEL.el.isConnected) return UPLOAD_PANEL;
  const el = document.createElement("div");
  el.className = "card";
  el.setAttribute("role", "region");
  el.setAttribute("aria-label", "Uploads");
  // Below dialogs (their backdrop is z-index 120) and above the page; a toast keeps its own
  // corner below the panel.
  el.style.cssText = "position:fixed;right:18px;bottom:18px;z-index:110;width:min(420px,calc(100vw - 36px));" +
    "max-height:min(40vh,16rem);overflow:auto;box-shadow:var(--shadow)";
  el.innerHTML = "<div class='row' style='margin-top:0'><b class='grow'>Uploads</b>" +
    "<button class='small' data-upclose>Close</button></div><div data-uprows></div>";
  document.body.appendChild(el);
  // Leave room for a toast, and for the phone layout's bottom navigation bar when it shows.
  const place = () => {
    const bar = $("bottombar");
    el.style.bottom = (18 + 64 + (bar && bar.offsetHeight ? bar.offsetHeight : 0)) + "px";
  };
  place();
  window.addEventListener("resize", place);
  let running = 0;
  const guard = e => { if (running){ e.preventDefault(); e.returnValue = ""; } };
  window.addEventListener("beforeunload", guard);
  const close = el.querySelector("[data-upclose]");
  const sync = () => { close.disabled = running > 0; close.title = running ? "Uploads are still running" : ""; };
  close.onclick = () => {
    if (running) return;
    window.removeEventListener("beforeunload", guard); window.removeEventListener("resize", place);
    el.remove(); UPLOAD_PANEL = null;
  };
  const add = name => {
    const r = document.createElement("div");
    r.style.cssText = "border-top:1px solid var(--line);padding:6px 0";
    // Steps and outcomes are announced (role=status / alert); the running percentage is not,
    // so a screen reader is not flooded by every progress event.
    r.innerHTML = "<div class='row' style='margin:0'><span class='grow' style='overflow-wrap:anywhere'></span>" +
      "<span class='dim' data-uppct></span></div>" +
      "<progress max='100' value='0' style='width:100%'></progress><div class='dim' role='status'></div>";
    r.querySelector(".grow").textContent = name;
    el.querySelector("[data-uprows]").appendChild(r);
    el.scrollTop = el.scrollHeight;
    const bar = r.querySelector("progress"), line = r.querySelector("[role=status]"), pct = r.querySelector("[data-uppct]");
    const actions = r.querySelector(".row");
    const clearActions = () => actions.querySelectorAll("button").forEach(b => b.remove());
    running++; sync();
    let open = true;
    const finish = () => { if (open){ open = false; running--; sync(); } };
    const reopen = () => { if (!open){ open = true; running++; sync(); } };
    return {
      progress(loaded, total){
        bar.value = total ? Math.round(100 * loaded / total) : 0;
        pct.textContent = bar.value + "% of " + bytes(total);
      },
      step(text){
        reopen(); clearActions(); bar.hidden = false;
        line.setAttribute("role", "status"); line.style.color = ""; line.textContent = text;
      },
      done(text, buttons){
        finish(); bar.value = 100; pct.textContent = ""; line.textContent = text;
        for (const [label, fn] of buttons || []){
          const b = document.createElement("button"); b.className = "small"; b.textContent = label; b.onclick = fn;
          actions.appendChild(b);
        }
      },
      fail(text, retry){
        finish(); bar.hidden = true; pct.textContent = "";
        line.setAttribute("role", "alert"); line.style.color = "var(--err)"; line.textContent = text;
        if (retry){
          const b = document.createElement("button"); b.className = "small"; b.textContent = retry[0];
          b.onclick = retry[1];
          actions.appendChild(b);
        }
      },
    };
  };
  UPLOAD_PANEL = { el, add };
  return UPLOAD_PANEL;
}

// Open immutable vault bytes in a same-origin Craft editor. Keep the base pinned
// to the version actually opened, rather than silently rebasing stale edits.
async function openWebEditor(itemId, versionId){
  try {
    const d = await api("GET", "/items/" + itemId);
    let version = versionId ? (d.versions || []).find(v => v.id === versionId) : d.head_version;
    if (!version) throw new Error("No version available to open");
    const openedVersionId = version.id;
    const filename = sourceFilename(version, d) || d.item.filename || "";
    const app = webEditorFor(version.mime_type || (d.file && d.file.mime_type), filename);
    if (!app) throw new Error("No web editor is available for this file type");
    const name = filename || (d.item.part_number + "." + app.extension);
    await PdmEditors.open({ app, name, version,
      load: async () => {
        const r = await fetch("/versions/" + openedVersionId + "/blob", { headers: { Authorization:"Bearer " + TOKEN } });
        if (!r.ok) throw new Error("HTTP " + r.status);
        return r.arrayBuffer();
      },
      checkin: isRole("editor") ? async (buffer, message) => {
        await checkinPrecheck(itemId, version.seq);
        const up = await uploadBlob(new Blob([buffer]));
        const result = await commitVersion(itemId, version.seq, up.blob,
          { commit_message:message, filename:name, mime_type:app.mime });
        version = result.version;
        return version;
      } : null,
      onSaved: () => { if (CUR_RELOAD) CUR_RELOAD(); },
      askNote: o => editorNoteDialog(o),
    });
  } catch(e){ toast("Web editor: " + e.message, "err"); }
}
// A web editor's check-in note, asked in this app's dialog inside the editor (`into`). The dialog
// stays open while run(note) checks the edit in, so a refusal shows there with the note kept.
function editorNoteDialog({ value, into, run }){
  return openModal("Check in new version", [
    { id:"msg", label:"Check-in note", value }
  ], { label:"Check in", busyLabel:"Checking in…", onSubmit: v => run(v.msg) }, null, into);
}

// ── bulk / folder / owner / upload ──────────────────────────────────────
// Bulk actions go on past a failure and then say which items were not changed and why. Each
// returns the ids that failed (empty when all went through, null when cancelled). `out`, when
// given, gets the report text (out.report) for a list that keeps the failed rows selected.
async function bulkRun(ids, one){
  const failed = [];
  for (const id of ids){
    try { await one(id); } catch(e){ failed.push({ id, why: e.message }); }
  }
  return failed;
}
// `known` are item rows the caller already has (a menu passes its item), used for part numbers.
function bulkItem(id, known){ return (known || []).find(x => x && x.id === id) || cachedItem(id); }
function bulkReport(ids, failed, done, notDone, known){
  const name = id => { const it = bulkItem(id, known); return it ? it.part_number : "an item no longer listed"; };
  const n = ids.length, ok = n - failed.length;
  const count = k => k + (k === 1 ? " item" : " items");
  if (!failed.length) return done + " " + count(n) + ".";
  const shown = failed.slice(0, 5).map(f => name(f.id) + " (" + f.why + ")").join(", ");
  return done + " " + ok + " of " + count(n) + ". " + notDone + ": " + shown +
    (failed.length > 5 ? ", and " + (failed.length - 5) + " more" : "") + ".";
}
function itemCountLabel(ids, known){
  const one = ids.length === 1 && bulkItem(ids[0], known);
  return one ? one.part_number : ids.length + (ids.length === 1 ? " item" : " items");
}
async function moveItems(pid, ids, known, out){
  const folders = ROUTE._folders ||
    await api("GET", "/projects/" + pid + "/folders").then(d => d.folders).catch(() => []);
  // The impact list comes first for a single item (issue #184): what the move affects and
  // which links held by name it can leave unresolvable. A bulk move shows none: the list is
  // per item. A failed load says so and the move goes on.
  let impactHtml = "";
  if (ids.length === 1){
    try { impactHtml = impactSummaryHtml(await fetchImpact(ids[0], "move"), "move"); }
    catch(e){ impactHtml = "<div class='modal-note dim' style='margin-bottom:10px'>The impact list did not load (" + esc(e.message) + ").</div>"; }
  }
  let failed = null;
  const f = await openModal("Move " + itemCountLabel(ids, known) + " to a folder", [
    { id:"folder", label:"Folder", type:"select",
      options:[{value:"",label:"(project root)"}].concat(folders.map(x=>({value:x.id,label:x.name}))) }
  ], { label:"Move", busyLabel:"Moving…", onSubmit: async v => {
    failed = await bulkRun(ids, id => api("PUT", "/items/" + id, { folder_id: v.folder || null }));
  } }, impactHtml || null);
  if (!f) return null;
  ALLITEMS = [];
  CUR_RELOAD && CUR_RELOAD();
  // Moved items can leave the folder on screen, so the result is reported either way.
  const report = bulkReport(ids, failed, "Moved", "Not moved", known);
  if (out) out.report = report;
  toast(report, failed.length ? "err" : "ok");
  return failed.map(x => x.id);
}
async function assignOwner(ids, known, out){
  const one = ids.length === 1 ? bulkItem(ids[0], known) : null;
  let failed = null;
  const f = await openModal("Assign an owner to " + itemCountLabel(ids, known), [
    { id:"owner", label:"Owner", type:"select", value: one && one.owner_id ? one.owner_id : undefined,
      options: USERS.map(u=>({value:u.id,label:u.display_name||u.email})) }
  ], { label:"Assign owner", busyLabel:"Assigning…", onSubmit: async v => {
    failed = await bulkRun(ids, id => api("PUT", "/items/" + id, { owner_id: v.owner }));
  } });
  if (!f) return null;
  ALLITEMS = [];
  CUR_RELOAD && CUR_RELOAD();
  if (failed.length){
    const report = bulkReport(ids, failed, "Assigned", "Not changed", known);
    if (out) out.report = report;
    toast(report, "err");
  }
  return failed.map(x => x.id);
}
async function checkoutBulk(ids, out){
  if (checkoutBulk.busy) return null;   // a second click while the first run is going does nothing
  checkoutBulk.busy = true;
  try {
    const failed = await bulkRun(ids, id => api("POST", "/items/" + id + "/checkout", { workstation: location.hostname }));
    CUR_RELOAD && CUR_RELOAD();
    if (failed.length){
      const report = bulkReport(ids, failed, "Checked out", "Not checked out");
      if (out) out.report = report;
      toast(report, "err");
    }
    return failed.map(x => x.id);
  } finally { checkoutBulk.busy = false; }
}
// Category choices for a new item: the org's configured categories (Settings ▸ Part-number
// prefixes) first, then the legacy classes that aren't configured yet. The part-number
// prefix is resolved server-side from the chosen category.
async function categoryOptions(){
  const configured = (await api("GET", "/settings/part-number-prefixes")
    .catch(() => ({ prefixes: [] }))).prefixes || [];
  const opts = configured.map(p => ({ value:p.category, label:p.category + " (" + p.prefix + ")" }));
  for (const legacy of ["BE","ASM","MFG","SC"])
    if (!configured.some(p => String(p.category).toLowerCase() === legacy.toLowerCase()))
      opts.push({ value:legacy, label:legacy + " (no prefix configured)" });
  return opts;
}
// Folder choices labelled with their path ("Housings / Rev B"), so folders that share a
// name can be told apart; the project root first.
function folderPathOptions(folders){
  const byId = {};
  for (const f of folders) byId[f.id] = f;
  const pathOf = f => {
    const names = [];
    for (let x = f, n = 0; x && n < 64; x = byId[x.parent_id], n++) names.unshift(x.name);
    return names.join(" / ");
  };
  return [{ value:"", label:"(project root)" }].concat(
    folders.map(f => ({ value:f.id, label:pathOf(f) })).sort((a, b) => a.label.localeCompare(b.label)));
}
async function uploadModal(pid, files){
  const folders = ROUTE._folders || [];
  const extra = files && files.length
    ? "<div class='modal-note' style='margin-bottom:10px'>" +
      [...files].map(f => "• " + esc(f.name) + " (" + bytes(f.size) + ")").join("<br>") + "</div>"
    : null;
  const clsOpts = await categoryOptions();
  // Upload into the folder the explorer is showing, so the new items stay in view.
  const here = ROUTE.pid === pid && folders.some(x => x.id === ROUTE._folder) ? ROUTE._folder : "";
  return openModal("Upload " + (files ? files.length + " file(s)" : "file(s)"), [
    { id:"desc", label:"Item description (one item for each file, blank uses the file name)", placeholder:"e.g. Drain tray" },
    { id:"pn", label:"Part number (blank = auto-assign from the category prefix)" },
    { id:"cls", label:"Category", type:"select", options: clsOpts, value: clsOpts[0].value },
    { id:"folder", label:"Folder", type:"select", options: folderPathOptions(folders), value: here },
    { id:"msg", label:"Check-in note", placeholder:"e.g. initial upload" },
  ], { label:"Upload", busyLabel:"Checking the part number…", onSubmit: f => uploadPartNumbersFree(f.pn, files) }, extra);
}
// A typed part number that is in use is refused here, beside its field, with everything typed
// kept. After the dialog closes the item is made only once the bytes are up, and a refused part
// number there could only be retried as it was. A failed lookup skips the check.
async function uploadPartNumbersFree(pn, files){
  if (!pn) return;
  const n = files ? files.length : 1;
  const want = n > 1 ? Array.from({ length: n }, (x, i) => pn + "-" + (i + 1)) : [pn];
  const d = await api("GET", "/items?include_archived=true&limit=200&q=" + encodeURIComponent(pn)).catch(() => null);
  const used = want.filter(p => ((d && d.items) || []).some(it => it.part_number === p));
  if (!used.length) return;
  throw Object.assign(new Error((used.length === 1 ? used[0] + " is" : used.join(", ") + " are") +
    " already in use. Type another part number, or leave it blank to get the next number."), { field: "pn" });
}
// Each file: upload the bytes first (with progress), then create the item and check the
// file in as v1. A file that fails before the item exists leaves nothing behind; a check-in
// that fails after it keeps the uploaded bytes and offers "Retry into <part number>".
async function doUpload(pid, f, files){
  if (!files.length){ toast("No files to upload", "err"); return; }
  const panel = uploadPanel();
  const target = f.folder || null;
  const folderLabel = target
    ? (folderPathOptions(ROUTE._folders || []).find(o => o.value === target) || {}).label || "the chosen folder"
    : "the project root";
  // Offer "Show" when the items landed outside the folder on screen.
  const inView = () => ROUTE.name === "explorer" && ROUTE.pid === pid && (ROUTE._folder || null) === target;
  const showFolder = () => {
    if (ROUTE.name === "explorer" && ROUTE.pid === pid){ ROUTE._folder = target; render(false); }
    else go("explorer", { pid, _folder: target });
  };
  const refresh = () => {
    ALLITEMS = []; ALLITEMS_AT = 0;
    if ((ROUTE.name === "explorer" && ROUTE.pid === pid) ||
        (ROUTE.name === "detail" && DETAIL.data)) render(false);
    else CUR_RELOAD && CUR_RELOAD();
  };
  let n = 0;
  for (const file of files){
    const i = n++;
    const row = panel.add(file.name);
    const desc = f.desc || file.name.replace(/\.[^.]+$/, "");
    const pn = f.pn ? (files.length > 1 ? f.pn + "-" + (i + 1) : f.pn) : null;
    const fields = { commit_message: f.msg || "upload", filename: file.name, mime_type: file.type || null };
    let blob = null, item = null;
    const attempt = async () => {
      try {
        if (!blob){ row.step("Uploading…"); blob = (await uploadBlob(file, (a, b) => row.progress(a, b))).blob; }
        if (!item){
          row.step("Creating the item…");
          item = (await api("POST", "/projects/" + pid + "/items", {
            description: desc, part_number: pn, classification: f.cls, folder_id: f.folder || null })).item;
        }
        row.step("Checking in " + item.part_number + "…");
        const r = await commitVersion(item.id, null, blob, fields);
        row.done(item.part_number + " v" + r.version.seq + " · in " + folderLabel,
          inView() ? [] : [["Show", showFolder]]);
        refresh();
      } catch(e){
        row.fail(item ? item.part_number + " was created but the file was not checked in: " + e.message
                      : (blob ? "Not added: " : "Not uploaded: ") + e.message,
          [item ? "Retry into " + item.part_number : "Retry", attempt]);
        if (item) refresh();
      }
    };
    await attempt();
  }
}
function pickFiles(pid){
  const inp = document.createElement("input");
  inp.type = "file"; inp.multiple = true;
  inp.onchange = async () => {
    const files = [...inp.files];
    if (!files.length) return;
    const f = await uploadModal(pid, files);
    if (f) doUpload(pid, f, files);
  };
  inp.click();
}

// ── dashboard ───────────────────────────────────────────────────────────
function docCards(items){
  if (!items.length)
    return emptyState("ic-download", "Nothing modified yet",
      "Upload a file into a project and it shows up here with its rendered preview.");
  return items.map(it => {
    const k = kindInfo(it.mime_type, it.filename);
    return "<div class='dcard' data-id='" + it.id + "'>" +
      "<span class='thumb-lg' data-thumb='/items/" + it.id + "/thumbnail'></span>" +
      "<div class='nm' title='" + esc(itemName(it)) + "'>" + esc(itemName(it)) + " " + revBadge(it.latest_revision) + "</div>" +
      "<div class='mt'>" + esc(it._project || "") + " · " + k.icon + " " + esc(k.label) +
      " · " + fmtTime(it.modified_at) + "</div></div>";
  }).join("");
}
function projCards(list){
  if (!list.length)
    return emptyState("ic-project", "No projects yet",
      "A project groups folders and items under one part-number namespace.",
      "<div><button class='cta' data-go='projects'>Create your first project</button></div>");
  return list.map(p => "<div class='pcard" + (p.archived_at ? " archived" : "") + "' data-pid='" + p.id + "'>" +
    projectCover(p, "pcard-cover") +
    "<div class='t' title='" + esc(p.name) + "'>" + kindSvg("ic-project") + " " + esc(p.name) + archBadge(p.archived_at) + "</div>" +
    "<div class='m'>" + esc(p.description || "") + "</div>" +
    "<div class='m'>created " + fmtTime(p.created_at) + "</div>" +
    "<button class='kebab-btn' data-kb='proj' data-kid='" + p.id + "' title='Project actions'>⋮</button>" +
    "</div>").join("");
}
function collabChips(){
  if (!USERS.length) return "<span class='dim'>loading…</span>";
  return USERS.map(u => "<span class='collab'>" + userAv(u, !u.active) +
    "<span>" + esc(u.display_name || u.email) + "</span>" +
    "<span class='dim'>" + esc(u.role) + "</span></span>").join("");
}
function apprMiniTable(list){
  if (!list.length) return "<div class='empty'>Nothing waits for you. Approval requests that you made or that name you appear here.</div>";
  return "<table><thead><tr><th>Item</th><th>Requested by</th><th>Since</th><th></th></tr></thead><tbody>" +
    list.map(a => {
      APPR_SEEN[a.id] = a;
      return "<tr class='clickable' data-aid='" + a.id + "'>" +
      "<td class='mono'>" + esc(a.item_part_number || "no item") +
      (a.release_kind === "preliminary" ? " <span class='dim'>preliminary</span>" : "") + "</td>" +
      "<td class='muted'>" + esc(a.requested_by_name || "—") + "</td>" +
      "<td class='muted'>" + fmtTime(a.created_at) + "</td>" +
      "<td style='white-space:nowrap'>" +
      (isRole("editor") ?
        "<button class='small' data-ap='" + a.id + "'>Approve</button> " +
        "<button class='small' data-rj='" + a.id + "'>Reject</button>" : "") +
      "</td></tr>";
    }).join("") +
    "</tbody></table>";
}
// The words people see for the worker's job kinds. An unknown kind shows in plain words (humanize).
const JOB_KINDS = { "preview.render":"Preview", "preview.model":"3D model", "cad.convert":"CAD conversion", "cad.solidcraft":"SolidCraft import",
  "design.analyze":"Design analysis", "sheet.flat-pattern":"Flat pattern", "laser.nest":"Nest",
  "onshape.import":"Onshape import", "onshape.folder-sync":"Onshape folder sync" };
// Job states in words. "dead" is a job that failed on its last attempt;
// "cancelled" is one the org ended (queued or running).
const JOB_STATES = { dead:"Failed, no retries left", cancelled:"Ended" };
function jobStateLabel(s){ return ownEntry(JOB_STATES, String(s || "")) || humanize(s); }
function jobKindLabel(kind){ const k = ownEntry(JOB_KINDS, String(kind || "")); return k || humanize(kind); }
const JOB_NAMES = {
  "laser.nest":"Nest", "design.analyze":"Measure design", "preview.render":"Preview",
  "preview.model":"3D model export", "cad.convert":"Convert CAD", "cad.solidcraft":"SolidCraft conversion",
  "sheet.flat-pattern":"Flat pattern", "onshape.import":"Onshape import",
  "onshape.folder-sync":"Onshape folder sync"
};
function jobName(j){
  const kind = j && j.kind;
  // A SolidCraft conversion the worker routes through Dutchman is named for it.
  if (kind === "cad.solidcraft" && j.payload && j.payload.converter === "dutchman") return "Dutchman conversion";
  return ownEntry(JOB_NAMES, kind) || kind || "Task";
}
function jobDetail(j){
  const p = (j && j.payload) || {};
  const bits = [];
  if (p.filename) bits.push(String(p.filename));
  if (p.name) bits.push(String(p.name));
  if (j && j.progress_note && j.progress_note !== "Done" && j.progress_note !== "Starting")
    bits.push(String(j.progress_note));
  return bits.filter(Boolean).join(" · ");
}
function taskGroups(jobs){
  const list = jobs || [];
  return {
    running: list.filter(j => j.status === "running"),
    queued: list.filter(j => j.status === "queued")
  };
}
// One line for the header button: how much is running, how much is still waiting.
function taskSummary(jobs){
  const g = taskGroups(jobs);
  const n = g.running.length, q = g.queued.length;
  if (!n && !q) return { label:"Tasks", pct:0, indeterminate:false, idle:true };
  const known = g.running.map(j => j.progress).filter(p => typeof p === "number");
  const pct = known.length ? Math.round(known.reduce((a, b) => a + b, 0) / known.length) : 0;
  let label = (n ? n + " running" : "Idle") + (q ? " · " + q + " queued" : "");
  // One running task: the stage is more useful than "1 running" while the bar sits
  // on a coarse percent (most kinds report a single step until they finish).
  if (n === 1){
    const only = g.running[0];
    const note = only.progress_note && only.progress_note !== "Starting" && only.progress_note !== "Done"
      ? only.progress_note : "";
    const pctBit = typeof only.progress === "number" ? only.progress + "%" : "";
    const stage = [note, pctBit].filter(Boolean).join(" ");
    if (stage) label = stage + (q ? " · " + q + " queued" : "");
  }
  return { label, pct, indeterminate: n > 0 && !known.length, idle: false };
}
function jobsCountText(n){
  return n >= 100 ? "The latest 100 background jobs" :
    n + " recent background job" + (n === 1 ? "" : "s");
}
function progressBarHtml(pct, indeterminate, wide){
  const w = Math.max(0, Math.min(100, Number(pct) || 0));
  return "<span class='pbar" + (indeterminate ? " indeterminate" : "") + (wide ? " wide" : "") + "'>" +
    "<span style='width:" + (indeterminate ? "40%" : w + "%") + "'></span></span>";
}
function taskDropHtml(jobs){
  const g = taskGroups(jobs);
  const foot = "<div class='row' style='margin-top:8px'><button type='button' class='small' id='taskall'>All jobs</button></div>";
  if (!g.running.length && !g.queued.length)
    return "<p class='dim taskempty'>Nothing is running or waiting.</p>" + foot;
  const row = j => {
    const known = typeof j.progress === "number";
    const ending = j.status === "running" && j.cancel_requested;
    const state = j.status === "queued" ? "Queued" : (ending ? "Ending…" : (known ? j.progress + "%" : "Running"));
    const endBtn = isRole("editor")
      ? "<button class='small taskend' data-jend='" + esc(j.id) + "' title='End this task'>End</button>" : "";
    return "<div class='taskrow'><div class='taskhd'><span><span>" + esc(jobName(j)) + "</span>" +
      " <span class='dim'>" + state + "</span></span>" + endBtn + "</div>" +
      (jobDetail(j) ? "<div class='dim tasksub'>" + esc(jobDetail(j)) + "</div>" : "") +
      (j.status === "running" && !ending ? progressBarHtml(known ? j.progress : 0, !known, true) : "") +
      "</div>";
  };
  let html = "";
  if (g.running.length) html += "<div class='tasksec'>Running</div>" + g.running.map(row).join("");
  if (g.queued.length) html += "<div class='tasksec'>Queue</div>" + g.queued.map(row).join("");
  return html + foot;
}
function jobProgressHtml(j){
  if (!j) return "";
  if (j.status === "queued") return "<span class='dim'>Queued</span>";
  if (j.status === "failed" || j.status === "dead"){
    const note = j.kind === "onshape.folder-sync" && j.progress_note ? " · " + esc(j.progress_note) : "";
    return "<span class='dim'>Stopped" + note + "</span>";
  }
  if (j.status === "cancelled") return "<span class='dim'>Ended</span>";
  if (j.status === "done") return progressBarHtml(100, false, false) +
    (j.progress_note && j.progress_note !== "Done" ? " <span class='dim'>" + esc(j.progress_note) + "</span>" : "");
  const known = typeof j.progress === "number";
  return progressBarHtml(known ? j.progress : 0, !known, false) +
    (j.progress_note ? " <span class='dim'>" + esc(j.progress_note) + "</span>" : "");
}
function jobsTable(list){
  if (!list.length) return "<div class='empty'>No background jobs.</div>";
  const stat = s => s === "done" ? "done" : (s === "failed" || s === "dead" ? "failed" :
    (s === "cancelled" ? "cancelled" :
    (s === "queued" || s === "pending" ? "pending" : "active")));
  const endBtn = j => (j.status === "queued" || j.status === "running") && isRole("editor")
    ? "<button class='small' data-jend='" + esc(j.id) + "' title='End this task'>End</button>" : "";
  return "<table><thead><tr><th>Job</th><th>Status</th><th>Progress</th><th>Attempts</th><th>Since</th><th>Error</th><th></th></tr></thead><tbody>" +
    list.map(j => "<tr data-jid='" + esc(j.id) + "'><td title='" + esc(j.kind) + "'>" + esc(jobKindLabel(j.kind)) +
      (j.kind === "onshape.folder-sync" && j.payload && j.payload.name ? "<div class='dim'>" + esc(j.payload.name) + "</div>" : "") + "</td>" +
      "<td><span class='jobstat " + stat(j.status) + "'>" + esc(jobStateLabel(j.status)) + "</span></td>" +
      "<td>" + jobProgressHtml(j) + "</td>" +
      "<td class='muted'>" + j.attempts + "/" + j.max_attempts + "</td>" +
      "<td class='muted'>" + fmtTime(j.created_at) + "</td>" +
      "<td class='dim mono' style='max-width:170px;overflow:hidden;text-overflow:ellipsis' title='" + esc(j.last_error || "") + "'>" +
      esc(j.last_error || "") + "</td>" +
      "<td style='white-space:nowrap'>" + endBtn(j) + "</td></tr>").join("") +
    "</tbody></table>";
}
// End a queued or running task: queued tasks settle at once, and the worker
// kills a running task's process within a second of the request.
async function endJob(id, btn){
  if (!ME || !TOKEN || !id) return;
  if (btn) btn.disabled = true;
  if (!confirm("End this task? Running work is stopped where it is; queued work does not start.")) {
    if (btn) btn.disabled = false;
    return;
  }
  try {
    await api("POST", "/jobs/" + id + "/cancel");
    toast("Task ended.", "ok", 4000);
  } catch(e){
    toast("Could not end the task: " + e.message, "err", 6000);
    if (btn) btn.disabled = false;
    return;
  }
  refreshTasks();
}
// Header task menu. Polled with fetch so a stale sign-in does not open the
// sign-in dialog on its own; live job events refresh it as well.
const TASKS = { jobs: [], open: false, busy: false };
function paintTasks(jobs){
  TASKS.jobs = jobs || [];
  const s = taskSummary(TASKS.jobs);
  const label = $("tasklabel");
  if (label) label.textContent = s.label;
  const bar = $("taskbar"), fill = $("taskbar-fill");
  if (bar){
    bar.hidden = s.idle;
    bar.classList.toggle("indeterminate", s.indeterminate);
  }
  if (fill) fill.style.width = s.indeterminate ? "" : s.pct + "%";
  const btn = $("taskbtn");
  if (btn){
    btn.setAttribute("aria-expanded", TASKS.open ? "true" : "false");
    btn.title = s.idle ? "Background tasks" : s.label;
  }
  const drop = $("taskdrop");
  if (drop){
    drop.hidden = !TASKS.open;
    if (TASKS.open){
      const html = taskDropHtml(TASKS.jobs);
      if (drop.dataset.html !== html){
        drop.dataset.html = html;
        drop.innerHTML = html;
        const all = $("taskall");
        if (all) all.onclick = () => { TASKS.open = false; paintTasks(TASKS.jobs); go("jobs"); };
      }
    }
  }
}
// Replace one jobs table. The active list drops a job the moment it finishes,
// so a cell patched from that list stays on "Running" forever. The Jobs page
// therefore redraws the latest 100, and the dashboard redraws Active jobs.
function paintJobList(id, list){
  const el = document.getElementById(id);
  if (!el) return;
  const html = jobsTable(list || []);
  if (el.dataset.html === html) return;
  el.dataset.html = html;
  el.innerHTML = html;
}
// Progress for a nest row, from the job that carries that nest id. Empty once
// the nest has left the queue, so a finished row keeps its status pill only.
function nestProgressInner(n, jobs){
  if (!n || !jobs || (n.status !== "running" && n.status !== "queued")) return "";
  const job = jobs.find(j => j && j.payload && String(j.payload.nest_id) === String(n.id) &&
    (j.status === "running" || j.status === "queued"));
  if (!job || job.status !== "running") return "";
  const known = typeof job.progress === "number";
  const note = job.progress_note && job.progress_note !== "Starting" && job.progress_note !== "Done"
    ? " <span class='dim'>" + esc(job.progress_note) + "</span>" : "";
  return progressBarHtml(known ? job.progress : 0, !known, false) + note;
}
function nestListSignature(n, jobs){
  const job = (jobs || []).find(j => j && j.payload && String(j.payload.nest_id) === String(n.id) &&
    (j.status === "running" || j.status === "queued"));
  return [n.status, n.error || "", n.stale ? "1" : "0", n.stale_reason || "", String(Array.isArray(n.rebuilt_parts) ? n.rebuilt_parts.length : 0),
    job ? [job.status, typeof job.progress === "number" ? job.progress : "", job.progress_note || ""].join(":") : ""
  ].join("|");
}
// Patch the nest list without rebuilding an open detail. A status change on an
// open nest reloads that detail in place (sheets appear when the run finishes).
function paintNestList(nests, jobs){
  if (typeof NC !== "undefined" && NC.active) return;
  const view = document.getElementById("view");
  if (!view) return;
  let list = view.querySelector(".ln-list");
  if (!list){
    if (!nests.length) return;
    const empty = view.querySelector(".empty");
    if (!empty || !empty.replaceWith) return;
    list = document.createElement("div");
    list.className = "card ln-list";
    empty.replaceWith(list);
  }
  const rows = new Map([...list.querySelectorAll(".ln-row")].map(row => [row.dataset.id, row]));
  const frag = document.createDocumentFragment();
  const reopen = [];
  for (const n of nests){
    const id = String(n.id);
    const prev = rows.get(id);
    const sig = nestListSignature(n, jobs);
    if (prev && prev.dataset.sig === sig){
      frag.appendChild(prev);
      rows.delete(id);
      continue;
    }
    const detail = prev && prev.querySelector(".ln-detail");
    const loaded = !!(detail && detail.dataset.loaded === "1");
    const open = loaded && detail.style.display !== "none";
    const prevStatus = prev ? (prev.dataset.status || "") : "";
    const holder = document.createElement("div");
    holder.innerHTML = nestRow(n, jobs);
    const fresh = holder.firstElementChild;
    if (!fresh) continue;
    if (loaded){
      const slot = fresh.querySelector(".ln-detail");
      if (slot) slot.replaceWith(detail);
    }
    fresh.dataset.sig = sig;
    fresh.dataset.status = String(n.status || "");
    fresh.onclick = () => toggleNestDetail(fresh);
    frag.appendChild(fresh);
    rows.delete(id);
    if (open && prevStatus !== String(n.status || "")) reopen.push(fresh);
  }
  for (const row of rows.values()){
    const detail = row.querySelector(".ln-detail");
    if (detail && detail.dataset.loaded === "1" && detail.style.display !== "none")
      frag.appendChild(row);
  }
  list.replaceChildren(frag);
  for (const row of reopen) toggleNestDetail(row, true);
}
async function refreshNestList(jobs){
  if (typeof NC !== "undefined" && NC.active) return;
  const r = await fetch("/laser-nests?limit=50", {
    headers: { "Authorization": "Bearer " + TOKEN }, cache: "no-store"
  });
  if (!r.ok) return;
  const d = await r.json();
  paintNestList(d.nests || [], jobs || []);
}
async function refreshTasks(){
  if (!ME || !TOKEN || TASKS.busy || document.hidden) return;
  TASKS.busy = true;
  try {
    const headers = { "Authorization": "Bearer " + TOKEN };
    const r = await fetch("/jobs?active=1&limit=40", { headers, cache: "no-store" });
    if (!r.ok) return;
    const active = ((await r.json()).jobs) || [];
    paintTasks(active);
    if (ROUTE.name === "dashboard") paintJobList("activejobs", active);
    if (ROUTE.name === "jobs"){
      const full = await fetch("/jobs?limit=100", { headers, cache: "no-store" });
      if (full.ok){
        const body = await full.json();
        const jobs = body.jobs || [];
        paintJobList("jobslist", jobs);
        const count = $("jobscount");
        if (count) count.textContent = jobsCountText(jobs.length);
      }
    }
    if (ROUTE.name === "laser-nests") await refreshNestList(active);
  } catch(e) { /* the next poll tries again */ }
  finally { TASKS.busy = false; }
}
async function viewDashboard(v){
  if (!PROJECTS.length || !USERS.length) await loadCommon();
  const home = await api("GET", "/home").catch(() => null);
  const k = home && home.kpis ? home.kpis : null;
  const guide = await gettingStartedHTML(k);
  const recent = await api("GET", "/items?limit=5&sort=modified_at&dir=desc")
    .then(d => (d.items || []).map(it => Object.assign({}, it,
      { _project: PMAP[it.project_id] ? PMAP[it.project_id].name : "—" })))
    .catch(() => []);
  const mfgRel = await api("GET", "/items?limit=5&classification=MFG&state=released&sort=modified_at&dir=desc")
    .then(d => (d.items || []).map(it => Object.assign({}, it,
      { _project: PMAP[it.project_id] ? PMAP[it.project_id].name : "—" })))
    .catch(() => []);
  v.innerHTML =
    "<div class='head'><h2>Dashboard</h2>" +
    "<span class='dim muted' id='refreshstatus'>" + refreshModeLabel() + "</span></div>" +
    guide +
    kpiStrip(k) +
    "<div class='grid2'>" +
      "<div><h2 class='sec'>Activity</h2>" +
        feed(home ? home.recent_audit : [], 8) +
        (home && home.recent_audit && home.recent_audit.length ?
          "<div class='row' style='margin-top:6px'><button id='dallact' class='small'>All activity →</button></div>" : "") +
      "</div>" +
      "<div>" +
        "<h2 class='sec'>Recently changed items</h2>" +
        "<div class='cards'>" + docCards(recent) + "</div>" +
        "<h2 class='sec'>Projects</h2>" +
        "<div class='cards'>" +
          projCards(PROJECTS.filter(p => !p.archived_at).slice(0, 4)) + "</div>" +
        "<h2 class='sec'>My approvals</h2>" +
        apprMiniTable(home && home.my_approvals ? home.my_approvals : []) +
        "<h2 class='sec'>Active jobs</h2>" +
        "<div id='activejobs'>" +
        jobsTable(home && home.active_jobs ? home.active_jobs : []) +
        "</div>" +
        "<h2 class='sec'>Active collaborators</h2>" +
        "<div class='chips'>" + collabChips() + "</div>" +
        "<h2 class='sec'>Released manufacturing packages</h2>" +
        (mfgRel.length ? itemsTable(mfgRel, true) :
          "<div class='empty'>No released manufacturing packages yet.</div>") +
      "</div>" +
    "</div>";
  v.querySelectorAll(".dcard[data-id]").forEach(c => c.addEventListener("click", () => openDetail(c.dataset.id)));
  v.querySelectorAll(".pcard[data-pid]").forEach(c => c.addEventListener("click", () => go("explorer", { pid: c.dataset.pid })));
  v.querySelectorAll(".kpi.clickable[data-knav]").forEach(c =>
    c.addEventListener("click", () => go(c.dataset.knav)));
  const g = v.querySelector("[data-go='projects']");
  if (g) g.onclick = () => go("projects");
  wireGettingStarted(v);
  const da = $("dallact");
  if (da) da.onclick = () => go("activity");
  v.querySelectorAll("[data-ap]").forEach(b =>
    b.addEventListener("click", e => { e.stopPropagation(); decideApproval(b.dataset.ap, "approve"); }));
  v.querySelectorAll("[data-rj]").forEach(b =>
    b.addEventListener("click", e => { e.stopPropagation(); decideApproval(b.dataset.rj, "reject"); }));
  v.querySelectorAll("tr.clickable[data-aid]").forEach(tr =>
    tr.addEventListener("click", () => {
      const a = (home && home.my_approvals || []).find(x => x.id === tr.dataset.aid);
      if (a && a.item_id) openDetail(a.item_id);
    }));
  wireItemTable(v, {});
  wireKebabs(v);
  await attachThumbs(v);
  refreshApprovalsBadge(k);
}

// ── projects ────────────────────────────────────────────────────────────
async function viewProjects(v){
  if (!PROJECTS.length) await loadCommon();
  const counts = await projectItemCounts(PROJECTS);
  const sorted = [...PROJECTS].sort((a, b) => (Date.parse(b.created_at) || 0) - (Date.parse(a.created_at) || 0));
  v.innerHTML =
    "<div class='head'><h2>Projects</h2><div class='grow'></div>" +
    "<button id='newproj' class='primary'>＋ New project</button></div>" +
    (sorted.length ? "<div class='cards'>" +
    sorted.map(p => "<div class='pcard" + (p.archived_at ? " archived" : "") + "' data-pid='" + p.id + "'>" +
       projectCover(p, "pcard-cover") +
       "<div class='t' title='" + esc(p.name) + "'>" + kindSvg("ic-project") + " " + esc(p.name) + archBadge(p.archived_at) + "</div>" +
      "<div class='m'>" + esc(p.description || "no description") + "</div>" +
      "<div class='m'>" + (counts[p.id] != null ? counts[p.id] + " items · " : "") + "created " + fmtTime(p.created_at) + "</div>" +
      "<button class='kebab-btn' data-kb='proj' data-kid='" + p.id + "' title='Project actions'>⋮</button>" +
      "</div>").join("") +
    "</div>" :
    emptyState("ic-project", "No projects yet",
      "A project holds folders and items. Create one to start uploading.",
      "<div><button class='cta' id='newproj2'>＋ New project</button></div>"));
  v.querySelectorAll(".pcard[data-pid]").forEach(c => c.addEventListener("click", () => go("explorer", { pid: c.dataset.pid })));
  wireKebabs(v);
  attachThumbs(v);
  const startNew = async () => {
    // A refused name (one that exists) shows in the dialog, and what was typed stays.
    const d = await openModal("New project", [
      { id:"name", label:"Name", required:true, placeholder:"e.g. Structural Frames" },
      { id:"description", label:"Description", placeholder:"optional" }
    ], { label:"Create project", busyLabel:"Creating…", onSubmit: f =>
      api("POST", "/projects", { name: f.name, description: f.description || null }) });
    if (!d) return;
    toast("Project “" + d.project.name + "” created", "ok");
    await loadCommon().catch(() => {});
    go("explorer", { pid: d.project.id });
  };
  $("newproj").onclick = startNew;
  const n2 = $("newproj2");
  if (n2) n2.onclick = startNew;
}

// ── items (org-wide, server-filtered; replaces files + parts) ───────────
async function viewItems(v){
  if (!PROJECTS.length || !USERS.length) await loadCommon();
  if (!ROUTE._kind) ROUTE._kind = "all";
  if (!ROUTE._cls) ROUTE._cls = "all";
  if (ROUTE._sm === undefined) ROUTE._sm = "all";
  if (ROUTE._q === undefined) ROUTE._q = "";
  if (!ROUTE._sort) ROUTE._sort = "modified_at";
  if (!ROUTE._dir) ROUTE._dir = "desc";
  if (!ROUTE._page) ROUTE._page = 1;
  if (!(ROUTE._sel instanceof Set)) ROUTE._sel = new Set();
  const params = new URLSearchParams({
    limit: "100", page: String(ROUTE._page),
    sort: ROUTE._sort, dir: ROUTE._dir });
  if (ROUTE._kind !== "all") params.set("kind", ROUTE._kind);
  if (ROUTE._cls !== "all") params.set("classification", ROUTE._cls);
  if (ROUTE._sm === "on") params.set("sheet_metal", "true");
  if (ROUTE._sm === "off") params.set("sheet_metal", "false");
  if (ROUTE._q) params.set("q", ROUTE._q);
  const asked = routeToHash();
  const d = await api("GET", "/items?" + params.toString());
  // The filter runs as you type: a slower, older answer must not replace a newer one.
  if (ROUTE.name !== "items" || routeToHash() !== asked) return;
  const loaded = (d.items || []).map(it => Object.assign({}, it, {
    _project_id: it.project_id,
    _project: PMAP[it.project_id] ? PMAP[it.project_id].name : "—" }));
  const total = d.total != null ? d.total : loaded.length;
  const pages = Math.max(1, Math.ceil(total / (d.limit || 100)));
  const chip = (key, attr, val, label) =>
    "<button type='button' class='chip" + (ROUTE[key] === val ? " on" : "") + "' aria-pressed='" +
    (ROUTE[key] === val) + "' data-fk='" + attr + ":" + val + "' data-" + attr + "='" + val + "'>" + label + "</button>";
  v.innerHTML =
    "<div class='head'><h2>Items</h2>" +
    "<span class='dim muted'>" + total + " item(s) across all projects · filters run on the server</span></div>" +
    "<div class='chips' style='margin-bottom:6px'>" +
      chip("_kind","k","all","All kinds") +
      [["cad","CAD"],["img","Image"],["pdf","PDF"],["dxf","DXF"],["txt","Text"]].map(([k, l]) => chip("_kind","k",k,l)).join("") + "</div>" +
    "<div class='chips' style='margin-bottom:10px'>" +
      chip("_cls","c","all","All categories") +
      ["BE","ASM","MFG","SC"].map(c => chip("_cls","c",c,c)).join("") + "</div>" +
    "<div class='chips' style='margin-bottom:6px'>" +
      chip("_sm","sm","all","All items") +
      chip("_sm","sm","on","Sheet metal") +
      chip("_sm","sm","off","Not sheet metal") + "</div>" +
    "<div class='row' style='margin-bottom:8px'>" +
      "<input id='iq' aria-label='Filter items' placeholder='Filter: name, part number, description…' value='" + esc(ROUTE._q) + "' style='width:280px'>" +
      "<select id='isort' aria-label='Sort by'>" +
        "<option value='modified_at'>Last modified</option>" +
        "<option value='part_number'>Part number</option>" +
        "<option value='created_at'>Created</option>" +
        "<option value='classification'>Category</option>" +
      "</select>" +
      "<select id='idir' aria-label='Sort direction'>" + dirOptions(ROUTE._sort) + "</select>" +
      "<div class='grow'></div>" +
      (pages > 1 ?
        "<button id='iprev' class='small'" + (ROUTE._page <= 1 ? " disabled" : "") + ">← Prev</button> " +
        "<span class='dim'>page " + ROUTE._page + " / " + pages + "</span> " +
        "<button id='inext' class='small'" + (ROUTE._page >= pages ? " disabled" : "") + ">Next →</button>"
        : "") +
    "</div>" +
    "<div id='idispwrap'></div>" +
    "<div id='itwrap'></div>";
  const wrap = $("itwrap");
  const P = loadItemsView();
  if (!(ROUTE._gshut instanceof Set)) ROUTE._gshut = new Set();
  let folderPath = null;
  const bulkBar = () => {
    const n = ROUTE._sel.size;
    if (!n) return "";
    return "<div class='bulkbar'><b>" + n + " selected</b>" +
      "<button class='small' id='bsmflat'>Export flat patterns</button>" +
      "<button class='small' id='bpackage' title='Package the selection for production: one ZIP with a manifest'>Package</button>" +
      "<button class='small primary' id='blast'>Create nest</button>" +
      "<div class='grow'></div>" +
      "<button class='small' id='bsmclear'>Clear</button></div>";
  };
  const fill = async (list) => { await keepFocus(wrap, async () => {
    // Name and owner have no server sort, so they order the rows on this page.
    const note = ROUTE._lsort && pages > 1 ? "<div class='dim' style='margin:4px 0'>Sorted by " +
      (ROUTE._lsort === "_name" ? "name" : "owner") + " within this page only (page " + ROUTE._page +
      " of " + pages + ").</div>" : "";
    const sort = ROUTE._lsort ? { key:ROUTE._lsort, dir:ROUTE._ldir } : { key:ROUTE._sort, dir:ROUTE._dir };
    const hide = new Set(P.hide);
    const body = part => P.view === "details" ? itemsTable(part, true, ROUTE._sel, sort, hide)
      : itemsTiles(part, ROUTE._sel, P.view);
    const groups = groupItems(list, P.group, folderPath);
    const grouped = P.group === "none" ? body(list) : (pages > 1 ?
      "<div class='dim' style='margin:4px 0'>Grouped within this page only (page " + ROUTE._page + " of " + pages + ").</div>" : "") +
      groups.map(g => "<details class='igrp'" + (ROUTE._gshut.has(g.label) ? "" : " open") + " data-g='" + esc(g.label) + "'>" +
        "<summary><b>" + esc(g.label) + "</b> <span class='dim'>" + g.items.length + "</span></summary>" +
        body(g.items) + "</details>").join("");
    wrap.className = "isz-" + P.size + " iv-" + P.view;
    wrap.innerHTML = bulkBar() + note + (list.length ? grouped :
      emptyState("ic-items", "No items match",
        "Upload a file into a project, or widen the kind, category or text filters.",
        "<div><button class='cta' id='iproj'>Open projects</button></div>"));
    const ip = $("iproj"); if (ip) ip.onclick = () => go("projects");
    const bf = $("bsmflat"); if (bf) bf.onclick = () => exportFlatPatterns([...ROUTE._sel]);
    const bp = $("bpackage"); if (bp) bp.onclick = () => openPackageDialog([...ROUTE._sel], {});
    const bl = $("blast"); if (bl) bl.onclick = () => openLaserNestDialog([...ROUTE._sel]);
    const bc = $("bsmclear"); if (bc) bc.onclick = () => { ROUTE._sel.clear(); fill(shown()); };
    wrap.querySelectorAll("details.igrp").forEach(d => d.addEventListener("toggle", () => {
      if (d.open) ROUTE._gshut.delete(d.dataset.g); else ROUTE._gshut.add(d.dataset.g);
    }));
    wireItemTable(wrap, {
      onSort: k => {
        if (k === "_name" || k === "owner_name"){
          if (ROUTE._lsort === k) ROUTE._ldir = ROUTE._ldir === "asc" ? "desc" : "asc";
          else { ROUTE._lsort = k; ROUTE._ldir = "asc"; }
          fill(shown());
          return;
        }
        ROUTE._lsort = null;
        if (ROUTE._sort === k) ROUTE._dir = ROUTE._dir === "asc" ? "desc" : "asc";
        else { ROUTE._sort = k; ROUTE._dir = defaultDir(k); }
        ROUTE._page = 1;
        pushHash();
        render(false);
      },
      onSel: () => fill(shown()),
      selSet: ROUTE._sel,
    });
  }); await attachThumbs(wrap); };
  const shown = () => {
    let list = loaded;
    if (ROUTE._lsort) list = sortItems(list, ROUTE._lsort, ROUTE._ldir || "asc");
    return list;
  };
  const drawDisplay = () => {
    const box = $("idispwrap");
    if (!box) return;
    const wasOpen = !!box.querySelector("details.icols[open]");
    box.innerHTML = itemsDisplayBar(P);
    if (wasOpen){ const d = box.querySelector("details.icols"); if (d) d.open = true; }
    const changed = async () => {
      saveItemsView(P);
      if (P.group === "folder" && !folderPath) folderPath = await itemsFolderPaths(loaded);
      await keepFocus(box, async () => drawDisplay());
      await fill(shown());
    };
    box.querySelectorAll("[data-iv]").forEach(b => b.onclick = () => { P.view = b.dataset.iv; changed(); });
    box.querySelectorAll("[data-isz]").forEach(b => b.onclick = () => { P.size = b.dataset.isz; changed(); });
    $("igroup").onchange = e => { P.group = e.target.value; changed(); };
    box.querySelectorAll("[data-icol]").forEach(cb => cb.onchange = () => {
      const k = cb.dataset.icol;
      P.hide = cb.checked ? P.hide.filter(x => x !== k) : P.hide.concat(k);
      changed();
    });
  };
  if (P.group === "folder") folderPath = await itemsFolderPaths(loaded);
  if (ROUTE.name !== "items" || routeToHash() !== asked) return;
  drawDisplay();
  await fill(shown());
  $("isort").value = ROUTE._sort;
  $("idir").value = ROUTE._dir;
  // Every change is kept in the address (Back and reload return to it); the
  // text filter applies as you type, without a history step per key.
  const apply = (commit) => { commit ? pushHash() : replaceHash(); render(false); };
  const applyQ = (commit) => {
    const el = $("iq");
    if (!el || ROUTE.name !== "items") return;
    const q = el.value.trim();
    if (q === ROUTE._q){ if (commit) pushHash(); return; }
    ROUTE._q = q; ROUTE._page = 1; apply(commit);
  };
  let qTimer = null;
  $("iq").addEventListener("input", () => { clearTimeout(qTimer); qTimer = setTimeout(() => applyQ(false), 300); });
  $("iq").addEventListener("keydown", e => { if (e.key === "Enter"){ clearTimeout(qTimer); applyQ(true); } });
  $("isort").onchange = e => {
    ROUTE._sort = e.target.value; ROUTE._dir = defaultDir(ROUTE._sort);
    ROUTE._lsort = null; ROUTE._page = 1; apply(true);
  };
  $("idir").onchange = e => { ROUTE._dir = e.target.value; ROUTE._page = 1; apply(true); };
  v.querySelectorAll(".chip[data-k]").forEach(c => c.addEventListener("click", () => {
    ROUTE._kind = c.dataset.k; ROUTE._page = 1; apply(true);
  }));
  v.querySelectorAll(".chip[data-c]").forEach(c => c.addEventListener("click", () => {
    ROUTE._cls = c.dataset.c; ROUTE._page = 1; apply(true);
  }));
  v.querySelectorAll(".chip[data-sm]").forEach(c => c.addEventListener("click", () => {
    ROUTE._sm = c.dataset.sm; ROUTE._page = 1; apply(true);
  }));
  const ip = $("iprev"), inx = $("inext");
  if (ip) ip.onclick = () => { ROUTE._page = Math.max(1, ROUTE._page - 1); apply(true); };
  if (inx) inx.onclick = () => { ROUTE._page = Math.min(pages, ROUTE._page + 1); apply(true); };
}
// Sort direction words that fit the key: dates newest/oldest, text A to Z.
function defaultDir(key){ return key === "modified_at" || key === "created_at" ? "desc" : "asc"; }
function dirOptions(key){
  const dated = key === "modified_at" || key === "created_at";
  return dated
    ? "<option value='desc'>Newest first</option><option value='asc'>Oldest first</option>"
    : "<option value='asc'>A to Z</option><option value='desc'>Z to A</option>";
}

// Words for the stored codes the machine, post-processor and manufacturing pages show.
const ENUM_LABELS = {
  machine_kind: { cnc_mill:"CNC mill", cnc_lathe:"CNC lathe", cnc_laser:"CNC laser", router:"Router",
    printer:"Printer", other:"Other" },
  maintenance: { ok:"OK", due:"Due", overdue:"Overdue" },
  dialect: { gcode:"G-code", rs274ngc:"RS274/NGC", fanuc:"Fanuc", heidenhain:"Heidenhain", other:"Other" },
  job_status: { pending:"Pending", in_progress:"In progress", done:"Done", rework:"Rework",
    queued:"Queued", printing:"Printing", failed:"Failed", cancelled:"Cancelled" },
};
function enumLabel(kind, v){
  const m = ENUM_LABELS[kind];
  if (m && m[v]) return m[v];
  return v ? String(v).replace(/_/g, " ") : "—";
}
function enumOptions(kind){ return Object.entries(ENUM_LABELS[kind]).map(([value, label]) => ({ value, label })); }

// ── machines & tools registry (MFG master data) ─────────────────────────
async function viewMachines(v){
  if (!PROJECTS.length) await loadCommon();
  const [md, td, ncd] = await Promise.all([
    api("GET", "/machines").catch(() => ({ machines: [] })),
    api("GET", "/tools").catch(() => ({ tools: [] })),
    api("GET", "/nc-programs").catch(() => ({ nc_programs: [] }))
  ]);
  const machines = md.machines || [], tools = td.tools || [];
  const inUse = id => (ncd.nc_programs || []).filter(p => p.machine_id === id).length;
  v.innerHTML =
    "<div class='head'><h2>Machines &amp; tools</h2>" +
    "<span class='dim muted'>shop-floor master data referenced by NC programs and production jobs</span>" +
    "<div class='grow'></div>" +
    "<button id='newmachine' class='small'>＋ Machine</button>" +
    "<button id='newtool' class='primary small'>＋ Tool</button></div>" +
    "<div class='card'><h2 class='sec'>Machines (" + machines.length + ")</h2>" +
      (machines.length ?
        "<table><thead><tr><th>Name</th><th>Kind</th><th>Manufacturer / model</th>" +
        "<th>Axes</th><th>In use</th><th>Maintenance</th></tr></thead><tbody>" +
        machines.map(m => "<tr>" +
          "<td><b>" + esc(m.name) + "</b></td>" +
          "<td class='muted'>" + esc(enumLabel("machine_kind", m.kind)) + "</td>" +
          "<td class='muted'>" + esc(((m.manufacturer || "") + " " + (m.model || "")).trim() || "—") + "</td>" +
          "<td class='muted'>" + esc((m.axes || []).join(", ")) + "</td>" +
          "<td class='muted'>" + (inUse(m.id) || "—") + "</td>" +
          "<td class='muted'>" + esc(enumLabel("maintenance", m.maintenance_status)) + "</td>" +
          "</tr>").join("") + "</tbody></table>" :
        emptyState("ic-machine", "No machines yet",
          "Register the CNC mills, lathes, lasers and printers that production jobs run on.")) +
    "</div>" +
    "<div class='card' style='margin-top:12px'><h2 class='sec'>Tool library (" + tools.length + ")</h2>" +
      (tools.length ?
        "<table><thead><tr><th>Name</th><th>Kind</th><th>Inventory</th><th>Materials</th></tr></thead><tbody>" +
        tools.map(t => "<tr>" +
          "<td><b>" + esc(t.name) + "</b></td>" +
          "<td class='muted'>" + esc(kindLabel(t.kind)) + "</td>" +
          "<td class='muted'>" + (t.inventory != null ? t.inventory : "—") + "</td>" +
          "<td class='muted dim'>" + esc((t.material_compatibility || []).join(", ")) + "</td>" +
          "</tr>").join("") + "</tbody></table>" :
        emptyState("ic-tool", "No tools yet",
          "Add the end mills, drills and other tooling that CAM programs select from.")) +
    "</div>";
  // The new row shows in the table, so success needs no message; a refusal stays in the dialog.
  $("newmachine").onclick = async () => {
    const f = await openModal("New machine", [
      { id:"name", label:"Name", required:true, placeholder:"e.g. Shop mill 1" },
      { id:"kind", label:"Kind", type:"select", options:enumOptions("machine_kind"), value:"cnc_mill" },
      { id:"manufacturer", label:"Manufacturer", placeholder:"optional" },
      { id:"model", label:"Model", placeholder:"optional" },
      { id:"maintenance", label:"Maintenance status", type:"select",
        options:enumOptions("maintenance"), value:"ok" },
    ], { label:"Add machine", busyLabel:"Adding…", onSubmit: f => api("POST", "/machines", {
        name: f.name, kind: f.kind,
        manufacturer: f.manufacturer || null, model: f.model || null,
        maintenance_status: f.maintenance || null }) });
    if (f) render(false);
  };
  $("newtool").onclick = async () => {
    const f = await openModal("New tool", [
      { id:"name", label:"Name", required:true, placeholder:"e.g. 10 mm 4-flute end mill" },
      { id:"kind", label:"Kind", type:"select", options:TOOL_KINDS, value:"end_mill" },
      { id:"inventory", label:"Inventory count", placeholder:"0" },
      { id:"materials", label:"Compatible materials (comma-separated)", placeholder:"e.g. Aluminum, Steel" },
    ], { label:"Add tool", busyLabel:"Adding…", onSubmit: f => api("POST", "/tools", {
        name: f.name, kind: f.kind,
        inventory: f.inventory === "" ? null : Number(f.inventory),
        material_compatibility: f.materials
          ? f.materials.split(",").map(s => s.trim()).filter(Boolean) : null }) });
    if (f) render(false);
  };
}

// ── tool library (General / Cutter / Cutting data / Post processor) ─────
const TOOL_KINDS = [
  { value:"end_mill", label:"End mill" }, { value:"drill", label:"Drill" },
  { value:"tap", label:"Tap" }, { value:"reamer", label:"Reamer" },
  { value:"face_mill", label:"Face mill" }, { value:"chamfer", label:"Chamfer" },
  { value:"turning", label:"Turning" }, { value:"holder", label:"Holder" },
  { value:"insert", label:"Insert" }];
function kindLabel(k){ const f = TOOL_KINDS.find(x => x.value === k);
  return f ? f.label : (k || "—"); }
// Geometry fields offered per tool kind; values stored in dimensions JSONB,
// in the tool's units (mm or in).
const TOOL_GEOMETRY = {
  end_mill: [["diameter","Diameter"],["flute_length","Cutting length"],
    ["overall_length","Overall length"],["corner_radius","Corner radius"],
    ["shank_diameter","Shank diameter"]],
  drill: [["diameter","Diameter"],["overall_length","Overall length"],
    ["point_angle","Point angle (deg)"],["shank_diameter","Shank diameter"]],
  tap: [["diameter","Major diameter"],["thread_pitch","Thread pitch"],
    ["overall_length","Overall length"],["chamfer_angle","Chamfer angle (deg)"]],
  reamer: [["diameter","Diameter"],["flute_length","Cutting length"],
    ["overall_length","Overall length"]],
  face_mill: [["diameter","Diameter"],["cutter_diameter","Cutter diameter"],
    ["overall_length","Overall length"]],
  chamfer: [["diameter","Diameter"],["chamfer_angle","Chamfer angle (deg)"],
    ["overall_length","Overall length"]],
  turning: [["width","Insert width"],["length","Insert length"],
    ["thickness","Insert thickness"],["nose_radius","Nose radius"]],
  holder: [["shank_diameter","Shank diameter"],["collet_size","Collet size"],
    ["overall_length","Overall length"]],
  insert: [["width","Insert width"],["length","Insert length"],
    ["thickness","Insert thickness"],["nose_radius","Nose radius"]],
};
const TOOL_MATERIALS = ["Solid carbide","Coated carbide","HSS","HSS (coated)","Carbide (indexable)",
  "Cermet","Ceramic","Diamond (PCD)","CBN","High-speed steel","Other"];
const FINISHES = ["roughing","semi-finishing","finishing","deep slotting","general"];

async function viewTools(v){
  const d = await api("GET", "/tools").catch(() => ({ tools: [] }));
  const tools = d.tools || [];
  v.innerHTML =
    "<div class='head'><h2>Tool library</h2>" +
    "<span class='dim muted'>cutter geometry, cutting data and machine tool numbers</span>" +
    "<div class='grow'></div>" +
    "<button id='newtool' class='primary'>＋ New tool</button></div>" +
    "<div class='card'>" +
    (tools.length ?
      "<table><thead><tr><th>Name</th><th>Type</th><th>Vendor</th><th>Part no.</th>" +
      "<th>Units</th><th>Flutes</th><th>Tool no.</th><th>Inventory</th></tr></thead><tbody>" +
      tools.map(t => "<tr class='toolrow' data-id='" + t.id + "' style='cursor:pointer'>" +
        "<td><b>" + esc(t.name) + "</b>" +
        (t.description ? "<div class='dim'>" + esc(t.description).slice(0, 90) + "</div>" : "") + "</td>" +
        "<td class='muted'>" + esc(kindLabel(t.kind)) + "</td>" +
        "<td class='muted'>" + esc(t.vendor || "—") + "</td>" +
        "<td class='muted mono'>" + esc(t.part_number || "—") + "</td>" +
        "<td class='muted'>" + esc(t.units || "mm") + "</td>" +
        "<td class='muted'>" + (t.flutes != null ? t.flutes : "—") + "</td>" +
        "<td class='muted mono'>" + (t.tool_number != null ? "T" + t.tool_number : "—") + "</td>" +
        "<td class='muted'>" + (t.inventory != null ? t.inventory : "—") + "</td>" +
        "</tr>").join("") + "</tbody></table>" :
      emptyState("ic-tool", "No tools yet",
        "Create tools with their cutter geometry, cutting data and machine tool numbers.")) +
    "</div>";
  v.querySelectorAll(".toolrow").forEach(r =>
    r.addEventListener("click", () => go("tool", { toolid: r.dataset.id, _tab:"general" })));
  $("newtool").onclick = async () => {
    const r = await openModal("New tool", [
      { id:"name", label:"Name", required:true,
        placeholder:"e.g. 10 - Ø0.38645\" R0.03543\" (3/8 High Feed O2R 2FL)" },
      { id:"kind", label:"Type of tool", type:"select", options:TOOL_KINDS },
      { id:"units", label:"Units", type:"select",
        options:[{ value:"mm", label:"Millimetre (mm)" }, { value:"in", label:"Inch (in)" }] },
      { id:"vendor", label:"Vendor", placeholder:"optional" },
      { id:"part_number", label:"Part number", placeholder:"optional" },
      { id:"description", label:"Description", type:"textarea", placeholder:"optional" },
    ], { label:"Create tool", busyLabel:"Creating…", onSubmit: f => api("POST", "/tools", {
      name: f.name, kind: f.kind, units: f.units || "mm",
      vendor: f.vendor || null, part_number: f.part_number || null,
      description: f.description || null }) });
    if (!r) return;
    go("tool", { toolid: r.tool.id, _tab:"general" });
  };
}

async function viewToolDetail(v){
  if (ROUTE._tab){ TOOL.tab = ROUTE._tab; delete ROUTE._tab; }
  const id = ROUTE.toolid;
  const d = await api("GET", "/tools/" + id);
  TOOL.id = id; TOOL.data = d.tool; TOOL.cutting = d.cutting_data || []; TOOL.docs = d.documents || [];
  // A draft with no edits is redrawn from the record just loaded, so others' changes show.
  if (TOOL.draft && TOOL.draft.id === id && !TOOL.draft.dirty) TOOL.draft = null;
  const t = TOOL.data;
  const tabCount = k => k === "cutting" ? TOOL.cutting.length : k === "general" ? TOOL.docs.length : 0;
  v.innerHTML =
    "<div class='head'><button id='tback' class='small'>← Tool library</button>" +
    "<h2>" + esc(t.name) + "</h2>" +
    "<span class='dim muted'>" + esc(kindLabel(t.kind)) + " · " + esc(t.units || "mm") +
    (t.tool_number != null ? " · T" + t.tool_number : "") + "</span>" +
    "<div class='grow'></div>" +
    "<span class='sec-state dim' role='status' id='tool-state'></span>" +
    "<button id='tsave' class='primary small'>Save tool</button>" +
    "<button id='tdel' class='small'>Delete</button></div>" +
    "<div class='tabs'>" +
    [["general","General"],["cutter","Cutter"],["cutting","Cutting data"],["post","Post-processor"]]
      .map(x => "<div class='tab" + (TOOL.tab === x[0] ? " on" : "") + "' data-t='" + x[0] + "'>" +
        x[1] + (tabCount(x[0]) ? " <span class='count'>" + tabCount(x[0]) + "</span>" : "") +
        "</div>").join("") +
    "</div><div id='ttab'></div>";
  $("tback").onclick = () => go("tools");
  v.querySelectorAll(".tab").forEach(x => x.addEventListener("click", () => {
    TOOL.tab = x.dataset.t;
    v.querySelectorAll(".tab").forEach(y => y.classList.toggle("on", y === x));
    pushHash(); renderToolTab();
  }));
  $("tsave").onclick = saveTool;
  // Typed values go into the tool's draft, so they survive a tab switch or a re-render.
  const onEdit = e => {
    const id = e.target && e.target.id || "";
    if (!TOOL_FIELDS.some(f => f[0] === id) && !id.startsWith("geom-")) return; // e.g. the document file picker
    if (captureToolInputs().touched.size){ TOOL.draft.dirty = true; toolStateText(); }
  };
  $("ttab").addEventListener("input", onEdit);
  $("ttab").addEventListener("change", onEdit);
  guardUnsavedEdits();
  toolStateText();
  $("tdel").onclick = async () => {
    if (!confirm("Delete tool \"" + t.name + "\"? Its cutting data and documents are removed too.")) return;
    try { await api("DELETE", "/tools/" + id); toast("Tool deleted", "ok"); go("tools"); }
    catch(e){ toast("Delete tool: " + e.message, "err"); }
  };
  renderToolTab();
}
// One draft per tool: every tab renders from it and Save tool sends it whole. It is
// dropped only when the tool is saved or another tool is opened.
const TOOL_FIELDS = [["g-desc","description"],["g-vendor","vendor"],["g-pn","part_number"],["g-link","link"],
  ["c-kind","kind"],["c-units","units"],["c-rotation","rotation"],["c-flutes","flutes"],
  ["c-material","tool_material"],["p-tnum","tool_number"]];
function toolDraft(){
  if (!TOOL.draft || TOOL.draft.id !== TOOL.id){
    const t = Object.assign({}, TOOL.data || {});
    t.dimensions = Object.assign({}, t.dimensions || {});
    TOOL.draft = { id: TOOL.id, t, dirty: false, touched: new Set() };
  }
  return TOOL.draft;
}
// Copy whichever editor fields are on screen into the draft, noting the ones that changed:
// only those are sent, so a save never writes back values someone else changed meanwhile.
function captureToolInputs(){
  const d = toolDraft();
  const shown = v => String(v ?? "");
  for (const [id, key] of TOOL_FIELDS){
    const el = $(id);
    if (el && el.value !== shown(d.t[key])){ d.t[key] = el.value; d.touched.add(key); }
  }
  const tab = $("ttab");
  if (tab) tab.querySelectorAll("[id^='geom-']").forEach(el => {
    const k = el.id.slice(5);
    if (el.value !== shown(d.t.dimensions[k])){ d.t.dimensions[k] = el.value; d.touched.add("dimensions"); }
  });
  return d;
}

function toolStateText(text){
  const s = $("tool-state");
  if (!s) return;
  const dirty = !!(TOOL.draft && TOOL.draft.id === TOOL.id && TOOL.draft.dirty);
  const next = text || (dirty ? "Unsaved changes" : "");
  if (s.textContent !== next) s.textContent = next; // live region: only on a change
  s.classList.toggle("unsaved", dirty && !text);
}
function renderToolTab(){
  const v = $("ttab");
  if (!v) return;
  if (TOOL.tab === "cutter") renderToolCutter(v);
  else if (TOOL.tab === "cutting") renderToolCutting(v);
  else if (TOOL.tab === "post") renderToolPost(v);
  else renderToolGeneral(v);
}
function tf(label, inputHtml){
  return "<div class='tfield'><label>" + label + "</label>" + inputHtml + "</div>";
}
function renderToolGeneral(v){
  const t = toolDraft().t;
  v.innerHTML =
    "<div class='card'>" +
    tf("Description", "<textarea id='g-desc' rows='3'>" + esc(t.description || "") + "</textarea>") +
    "<div class='tgrid'>" +
    tf("Vendor", "<input id='g-vendor' value='" + esc(t.vendor || "") + "' placeholder='optional'>") +
    tf("Part number", "<input id='g-pn' class='mono' value='" + esc(t.part_number || "") + "' placeholder='optional'>") +
    tf("Link", "<input id='g-link' value='" + esc(t.link || "") + "' placeholder='https://…'>") +
    "</div>" +
    "<div style='margin-top:14px'><button id='tsave2' class='small'>Save tool</button></div></div>" +
    "<div class='card' style='margin-top:12px'><h2 class='sec'>Documents (" + TOOL.docs.length + ")</h2>" +
    (TOOL.docs.length ?
      "<table><thead><tr><th>Name</th><th class='num'>Size</th><th>Added</th><th></th></tr></thead><tbody>" +
      TOOL.docs.map(doc => "<tr>" +
        "<td><b>" + kindBadge(doc.content_type, doc.filename) + " " + esc(doc.filename) + "</b></td>" +
        "<td class='muted num'>" + bytes(doc.size_bytes) + "</td>" +
        "<td class='muted'>" + fmtTime(doc.created_at) + "</td>" +
        "<td style='text-align:right;white-space:nowrap'>" +
        "<button class='small' data-dl='" + doc.id + "'>Download</button> " +
        "<button class='small' data-dx='" + doc.id + "'>Remove</button></td></tr>").join("") +
      "</tbody></table>" :
      emptyState("ic-file", "No documents attached",
        "Attach datasheets, drawings or vendor files to this tool.")) +
    "<div style='margin-top:10px'><input type='file' id='g-file' class='hidden'>" +
    "<button id='gup' class='small primary'>⬆ Upload document</button></div></div>";
  $("tsave2").onclick = saveTool;
  $("gup").onclick = () => $("g-file").click();
  $("g-file").onchange = e => { uploadToolDoc(e.target.files[0]); e.target.value = ""; };
  v.querySelectorAll("[data-dl]").forEach(b =>
    b.onclick = () => downloadToolDoc(TOOL.docs.find(x => x.id === b.dataset.dl)));
  v.querySelectorAll("[data-dx]").forEach(b =>
    b.onclick = async () => {
      try { await api("DELETE", "/tools/" + TOOL.id + "/documents/" + b.dataset.dx);
        TOOL.docs = TOOL.docs.filter(x => x.id !== b.dataset.dx);
        toast("Document removed", "ok"); renderToolTab();
      } catch(e){ toast("Remove document: " + e.message, "err"); }
    });
}
function renderToolCutter(v){
  const t = toolDraft().t;
  const dims = t.dimensions || {};
  const geoms = TOOL_GEOMETRY[t.kind] || [];
  v.innerHTML =
    "<div class='card'>" +
    "<div class='tgrid'>" +
    tf("Type of tool", "<select id='c-kind'>" +
      TOOL_KINDS.map(k => "<option value='" + k.value + "'" +
        (k.value === t.kind ? " selected" : "") + ">" + k.label + "</option>").join("") + "</select>") +
    tf("Units", "<select id='c-units'>" +
      ["mm","in"].map(u => "<option value='" + u + "'" + (u === (t.units || "mm") ? " selected" : "") + ">" +
        (u === "mm" ? "Millimetre (mm)" : "Inch (in)") + "</option>").join("") + "</select>") +
    tf("Rotation", "<select id='c-rotation'>" +
      ["cw","ccw"].map(r => "<option value='" + r + "'" + (r === (t.rotation || "cw") ? " selected" : "") + ">" +
        (r === "cw" ? "Clockwise (CW)" : "Counter-clockwise (CCW)") + "</option>").join("") + "</select>") +
    tf("Flutes / cutting edges", "<input id='c-flutes' type='number' min='0' step='1' value='" +
      (t.flutes != null ? t.flutes : "") + "'>") +
    "</div>" +
    "<div class='tsec'><h3>Material</h3>" +
    tf("Cutter material", "<select id='c-material'>" +
      "<option value=''></option>" +
      (t.tool_material && !TOOL_MATERIALS.includes(t.tool_material) ?
        "<option value='" + esc(t.tool_material) + "' selected>" + esc(t.tool_material) + "</option>" : "") +
      TOOL_MATERIALS.map(m => "<option" + (m === t.tool_material ? " selected" : "") + ">" + m + "</option>").join("") +
      "</select>") +
    "</div>" +
    (geoms.length ?
      "<div class='tsec'><h3>Geometry (" + esc(kindLabel(t.kind)) + ", in " + esc(t.units || "mm") + ")</h3>" +
      "<div class='tgrid'>" +
      geoms.map(g => "<div class='tfield'><label>" + g[1] + "</label>" +
        "<input id='geom-" + g[0] + "' type='number' step='any' value='" +
        (dims[g[0]] != null ? esc(String(dims[g[0]])) : "") + "'></div>").join("") +
      "</div></div>" : "") +
    "<div style='margin-top:14px'><button id='tsave3' class='small'>Save tool</button></div></div>";
  $("c-kind").onchange = () => { captureToolInputs(); renderToolTab(); };
  $("tsave3").onclick = saveTool;
}
function renderToolCutting(v){
  const u = TOOL.data.units || "mm";
  v.innerHTML =
    "<div class='card'><h2 class='sec'>Cutting data (" + TOOL.cutting.length + ")</h2>" +
    "<div class='dim muted' style='margin-bottom:10px'>One row per material / finish required. Feed values are in " +
    esc(u) + "/min, feed-per-tooth in " + esc(u) + ", spindle in rpm.</div>" +
    (TOOL.cutting.length ?
      "<table><thead><tr><th>Label</th><th>Material</th><th>Finish</th><th class='num'>Spindle (rpm)</th>" +
      "<th class='num'>Cutting feed (" + esc(u) + "/min)</th><th class='num'>Feed/tooth (" + esc(u) + ")</th><th></th></tr></thead><tbody>" +
      TOOL.cutting.map(c => "<tr>" +
        "<td><b>" + esc(c.label || "—") + "</b></td>" +
        "<td class='muted'>" + esc(c.material || "—") + "</td>" +
        "<td class='muted'>" + esc(c.finish || "—") + "</td>" +
        "<td class='mono muted num'>" + (c.spindle_speed != null ? c.spindle_speed : "—") + "</td>" +
        "<td class='mono muted num'>" + (c.cutting_feedrate != null ? c.cutting_feedrate : "—") + "</td>" +
        "<td class='mono muted num'>" + (c.feed_per_tooth != null ? c.feed_per_tooth : "—") + "</td>" +
        "<td style='text-align:right;white-space:nowrap'>" +
        "<button class='small' data-ce='" + c.id + "'>Edit</button> " +
        "<button class='small' data-cd='" + c.id + "'>Delete</button></td></tr>").join("") +
      "</tbody></table>" :
      emptyState("ic-tool", "No cutting data yet",
        "Add speeds and feedrates for the materials and finishes this tool is used on.")) +
    "<div style='margin-top:10px'><button id='cadd' class='small primary'>＋ Add cutting data</button></div></div>";
  $("cadd").onclick = () => addOrEditCutting(null);
  v.querySelectorAll("[data-ce]").forEach(b =>
    b.onclick = () => addOrEditCutting(TOOL.cutting.find(x => x.id === b.dataset.ce)));
  v.querySelectorAll("[data-cd]").forEach(b =>
    b.onclick = async () => {
      if (!confirm("Delete this cutting-data row?")) return;
      try { await api("DELETE", "/tools/" + TOOL.id + "/cutting-data/" + b.dataset.cd);
        TOOL.cutting = TOOL.cutting.filter(x => x.id !== b.dataset.cd);
        toast("Cutting data deleted", "ok"); renderToolTab();
      } catch(e){ toast("Delete cutting data: " + e.message, "err"); }
    });
}
function cuttingDataFields(existing, u){
  const g = k => existing && existing[k] != null ? String(existing[k]) : "";
  return [
    { id:"label", label:"Label", placeholder:"e.g. Steel roughing" },
    { id:"material", label:"Material", placeholder:"e.g. Aluminum 6061" },
    { id:"finish", label:"Finish required", type:"select",
      options:FINISHES, value:existing ? (existing.finish || "roughing") : "roughing" },
    { id:"spindle_speed", label:"Spindle speed (rpm)", placeholder:"e.g. 9000", value:g("spindle_speed") },
    { id:"surface_speed", label:"Surface speed", placeholder:"optional", value:g("surface_speed") },
    { id:"ramp_spindle_speed", label:"Ramp spindle speed (rpm)", placeholder:"optional", value:g("ramp_spindle_speed") },
    { id:"cutting_feedrate", label:"Cutting feedrate (" + u + "/min)", placeholder:"e.g. 41.5", value:g("cutting_feedrate") },
    { id:"feed_per_tooth", label:"Feed per tooth (" + u + ")", placeholder:"e.g. 0.007", value:g("feed_per_tooth") },
    { id:"lead_in_feedrate", label:"Lead-in feedrate (" + u + "/min)", placeholder:"optional", value:g("lead_in_feedrate") },
    { id:"lead_out_feedrate", label:"Lead-out feedrate (" + u + "/min)", placeholder:"optional", value:g("lead_out_feedrate") },
    { id:"transition_feedrate", label:"Transition feedrate (" + u + "/min)", placeholder:"optional", value:g("transition_feedrate") },
    { id:"ramp_feedrate", label:"Ramp feedrate (" + u + "/min)", placeholder:"optional", value:g("ramp_feedrate") },
    { id:"ramp_angle", label:"Ramp angle (deg)", placeholder:"optional", value:g("ramp_angle") },
    { id:"plunge_feedrate", label:"Plunge feedrate (" + u + "/min)", placeholder:"optional", value:g("plunge_feedrate") },
    { id:"plunge_feed_per_rev", label:"Plunge feed per revolution (" + u + ")", placeholder:"optional", value:g("plunge_feed_per_rev") },
  ];
}
function numOrNull(s){ s = String(s ?? "").trim(); if (s === "") return null;
  const v = Number(s); return isNaN(v) ? null : v; }
async function addOrEditCutting(existing){
  const u = TOOL.data.units || "mm";
  const f = await openModal(existing ? "Edit cutting data" : "Add cutting data",
    cuttingDataFields(existing, u), { label: existing ? "Save" : "Add", busyLabel: existing ? "Saving…" : "Adding…",
    onSubmit: async f => {
      const body = {
        label: f.label || null, material: f.material || null, finish: f.finish,
        spindle_speed: numOrNull(f.spindle_speed), surface_speed: numOrNull(f.surface_speed),
        ramp_spindle_speed: numOrNull(f.ramp_spindle_speed),
        cutting_feedrate: numOrNull(f.cutting_feedrate), feed_per_tooth: numOrNull(f.feed_per_tooth),
        lead_in_feedrate: numOrNull(f.lead_in_feedrate),
        lead_out_feedrate: numOrNull(f.lead_out_feedrate),
        transition_feedrate: numOrNull(f.transition_feedrate),
        ramp_feedrate: numOrNull(f.ramp_feedrate), ramp_angle: numOrNull(f.ramp_angle),
        plunge_feedrate: numOrNull(f.plunge_feedrate),
        plunge_feed_per_rev: numOrNull(f.plunge_feed_per_rev),
      };
      if (existing){
        const r = await api("PUT", "/tools/" + TOOL.id + "/cutting-data/" + existing.id, body);
        const i = TOOL.cutting.findIndex(x => x.id === existing.id);
        if (i >= 0) TOOL.cutting[i] = r.cutting_data;
      } else {
        const r = await api("POST", "/tools/" + TOOL.id + "/cutting-data", body);
        TOOL.cutting.push(r.cutting_data);
      }
    } });
  if (!f) return;
  toast(existing ? "Cutting data saved" : "Cutting data added", "ok");
  renderToolTab();
}
function renderToolPost(v){
  const t = toolDraft().t;
  v.innerHTML =
    "<div class='card'><h2 class='sec'>Post-processor</h2>" +
    "<div class='dim muted' style='margin-bottom:10px'>The tool number this cutter is loaded at on the machine, " +
    "as the post-processor writes it in the tool table.</div>" +
    "<div class='tgrid'>" +
    tf("Tool number in machine", "<input id='p-tnum' type='number' min='0' step='1' value='" +
      (t.tool_number != null ? t.tool_number : "") + "' placeholder='e.g. 10'>") +
    "</div>" +
    (TOOL.data.tool_number != null ?
      "<div class='dim' style='margin-top:8px'>Currently T" + TOOL.data.tool_number + ".</div>" : "") +
    "<div style='margin-top:14px'><button id='tsave4' class='small'>Save tool</button></div></div>";
  $("tsave4").onclick = saveTool;
}
// The body for PUT /tools/{id}: the fields edited in the draft. Geometry goes with a type
// change or a geometry edit, holding only the keys of the draft's type.
function collectToolEdits(){
  const d = toolDraft(), t = d.t;
  const txt = v => { const s = String(v ?? "").trim(); return s === "" ? null : s; };
  const num = v => { const s = String(v ?? "").trim(); if (s === "") return null;
    const n = Number(s); return isNaN(n) ? null : n; };
  const edits = {};
  for (const [, key] of TOOL_FIELDS){
    if (!d.touched.has(key)) continue;
    edits[key] = key === "flutes" || key === "tool_number" ? num(t[key]) : txt(t[key]);
  }
  if (d.touched.has("dimensions") || d.touched.has("kind")){
    const dims = {};
    for (const [k] of TOOL_GEOMETRY[t.kind] || []){
      const s = String(t.dimensions[k] ?? "").trim();
      if (s !== ""){ const n = Number(s); dims[k] = isNaN(n) ? s : n; }
    }
    edits.dimensions = Object.keys(dims).length ? dims : null;
  }
  return edits;
}
async function saveTool(){
  if (TOOL.saving) return;
  captureToolInputs();
  const edits = collectToolEdits();
  if (!Object.keys(edits).length){ toolStateText("No changes to save"); return; }
  TOOL.saving = true;
  // Fields stay locked while the request runs, so nothing typed meanwhile is lost.
  const locked = [...document.querySelectorAll("#view .head button, #ttab input, #ttab select, #ttab textarea, #ttab button")]
    .filter(el => !el.disabled);
  locked.forEach(el => { el.disabled = true; });
  toolStateText("Saving…");
  try {
    TOOL.data = (await api("PUT", "/tools/" + TOOL.id, edits)).tool;
    TOOL.draft = null;
    await render(false);
    toolStateText("Saved");
  } catch(e){
    toolStateText();
    toast("Tool not saved: " + e.message, "err");
  } finally {
    TOOL.saving = false;
    locked.forEach(el => { if (el.isConnected) el.disabled = false; });
  }
}

async function uploadToolDoc(file){
  if (!file) return;
  try {
    const r = await api("PUT", "/blobs", undefined, file);
    const d = await api("POST", "/tools/" + TOOL.id + "/documents", {
      filename: file.name, blob_id: r.blob.id, content_type: file.type || null });
    TOOL.docs.push(d.document);
    toast("Document attached", "ok");
    renderToolTab();
  } catch(e){ toast("Upload document: " + e.message, "err"); }
}
async function downloadToolDoc(doc){
  if (!doc) return;
  try {
    const r = await fetch("/tools/" + TOOL.id + "/documents/" + doc.id + "/download",
      { headers: { "Authorization": "Bearer " + TOKEN } });
    if (!r.ok) throw new Error("HTTP " + r.status);
    const u = URL.createObjectURL(await r.blob());
    const a = document.createElement("a");
    a.href = u; a.download = doc.filename; document.body.appendChild(a);
    a.click(); a.remove();
    setTimeout(() => URL.revokeObjectURL(u), 10000);
  } catch(e){ toast("Download: " + e.message, "err"); }
}

// ── post-processor registry ─────────────────────────────────────────────
async function viewPostProcessors(v){
  const d = await api("GET", "/post-processors").catch(() => ({ post_processors: [] }));
  const list = d.post_processors || [];
  v.innerHTML =
    "<div class='head'><h2>Post-processors</h2>" +
    "<span class='dim muted'>G-code dialect generators pinned per machine kind</span>" +
    "<div class='grow'></div>" +
    "<button id='newpp' class='primary'>＋ Post-processor</button></div>" +
    (list.length ?
      "<table><thead><tr><th>Name</th><th>Dialect</th><th>Machine kind</th><th>Version</th><th>Added</th></tr></thead><tbody>" +
      list.map(p => "<tr>" +
        "<td><b>" + esc(p.name) + "</b></td>" +
        "<td class='mono muted'>" + esc(enumLabel("dialect", p.dialect)) + "</td>" +
        "<td class='muted'>" + esc(enumLabel("machine_kind", p.machine_kind)) + "</td>" +
        "<td class='muted'>" + esc(p.version || "—") + "</td>" +
        "<td class='muted'>" + fmtDate(p.created_at) + "</td>" +
        "</tr>").join("") + "</tbody></table>" :
      emptyState("ic-tool", "No post-processors yet",
        "Add the G-code post-processors NC programs are generated with."));
  $("newpp").onclick = async () => {
    const f = await openModal("New post-processor", [
      { id:"name", label:"Name", required:true, placeholder:"e.g. Haas VF-2 G-code" },
      { id:"dialect", label:"Dialect", type:"select", options:enumOptions("dialect"), value:"gcode" },
      { id:"machine_kind", label:"Machine kind", type:"select",
        options:enumOptions("machine_kind"), value:"cnc_mill" },
      { id:"version", label:"Version", placeholder:"optional" },
    ], { label:"Add post-processor", busyLabel:"Adding…", onSubmit: f => api("POST", "/post-processors", {
        name: f.name, dialect: f.dialect,
        machine_kind: f.machine_kind, version: f.version || null }) });
    if (f) render(false);
  };
}

// ── manufacturing hub (P0-1 console against existing routes) ────────────
const MFG_STEPS = ["needs_cad","in_cam","ready_for_machining","being_machined",
  "awaiting_inspection","completed"];
const MFG_STEP_LABEL = { needs_cad:"needs CAD", in_cam:"in CAM",
  ready_for_machining:"ready to machine", being_machined:"machining",
  awaiting_inspection:"inspection", completed:"done" };
function mfgStepper(status){
  if (status === "rejected")
    return "<div class='stepper'><span class='s failed'>rejected</span></div>";
  const idx = MFG_STEPS.indexOf(status);
  if (idx < 0) return "<span class='dim'>" + esc(status || "—") + "</span>";
  return "<div class='stepper' style='flex-wrap:wrap'>" + MFG_STEPS.map((s, i) =>
    (i < idx ? "<span class='s done'><svg class='icon' aria-hidden='true'><use href='#ic-check'/></svg>" :
     i === idx ? "<span class='s active' aria-current='step'>" : "<span class='s queued'>") +
    MFG_STEP_LABEL[s] + "</span>").join("<span class='dim'>›</span>") + "</div>";
}
// The note field of the NC program release and withdrawal dialogs. The note is optional.
function ncNoteField(value){
  return { id:"note", label:"Note", type:"textarea", placeholder:"Optional", value: value || "" };
}
// The release dialog asks for an optional note and sends { note }. When the server answers 409
// with reason needs_acknowledge (the source has a newer version), the dialog shows the server's
// message and a second dialog offers "Release anyway", which sends acknowledge. Cancel sends
// nothing. Resolves true when the program was released, false when the user cancelled. The
// optional program names its failed checks in the second dialog. The optional rebuilt argument
// (see ncProgramRebuiltParts) shows the parts that SolidCraft rebuilt on the sheet of the program.
async function releaseNcProgramFlow(send, program, rebuilt = { parts: [] }){
  let note = "";
  const banner = ncRebuiltReleaseHTML(rebuilt);
  const first = await openModal("Release NC program", [ncNoteField("")], { label:"Release", busyLabel:"Releasing…",
    onSubmit: async v => {
      note = v.note || "";
      try { await send({ note }); return { released:true }; }
      catch(e){ if (e.reason === "needs_acknowledge") return { message: e.message }; throw e; }
    } }, banner);
  if (first === null) return false;
  if (first.released) return true;
  const again = await openModal("Release anyway?", [ncNoteField(note)],
    { label:"Release anyway", busyLabel:"Releasing…",
      onSubmit: async v => { await send({ note: v.note || "", acknowledge: true }); return true; } },
    "<p>" + esc(first.message) + "</p>" + ncFailedChecksHTML((program || {}).checks) + banner);
  return again !== null;
}
// The parts of a nest that SolidCraft rebuilt, limited to the part versions on the sheet of an NC
// program. Empty when the program has no router sheet or the nest detail has no rebuilt parts.
function ncRebuiltOnSheet(program, detail){
  const sheet = program && program.router_sheet;
  const rebuilt = detail && Array.isArray(detail.rebuilt_parts) ? detail.rebuilt_parts : [];
  if (!sheet || !rebuilt.length) return [];
  const placed = Array.isArray(sheet.source_versions) ? sheet.source_versions : [];
  return rebuilt.filter(p => placed.some(v => v.item_id === p.item_id && v.file_version_id === p.file_version_id));
}
// The rebuilt parts on the sheet of an NC program, read from its nest. A read that fails returns
// the error text, so the dialog can say why the parts are not shown.
async function ncProgramRebuiltParts(program){
  const sheet = program && program.router_sheet;
  if (!sheet || !sheet.nest_id) return { parts: [] };
  try {
    const d = await api("GET", "/laser-nests/" + encodeURIComponent(sheet.nest_id));
    return { parts: ncRebuiltOnSheet(program, d.detail) };
  } catch(e){ return { parts: [], error: e.message }; }
}
// The banner of the release dialogs for the rebuilt parts on the sheet. "" when there are none
// and no read failed. Every server text is escaped.
function ncRebuiltReleaseHTML(rebuilt){
  const parts = rebuilt && Array.isArray(rebuilt.parts) ? rebuilt.parts : [];
  if (!parts.length){
    return rebuilt && rebuilt.error ?
      "<p class='dim'>The portal could not read the nest of this program, so it cannot show the parts that SolidCraft rebuilt: " +
      esc(rebuilt.error) + ".</p>" : "";
  }
  return "<div class='banner' role='alert'><div><b>Rebuilt by SolidCraft.</b> SolidCraft rebuilt the design of " +
    (parts.length === 1 ? "this part" : "these parts") + " on the sheet of this program with another shape than the one saved in it. " +
    "The flat pattern, the nest and this program have the rebuilt shape:" +
    "<ul>" + parts.map(p => "<li><b>" + esc(p.part_number) + "</b>: " + esc((p.rebuilt_bodies || []).join(" | ")) + "</li>").join("") + "</ul>" +
    esc(REBUILT_WHAT_TO_DO) + " Then nest the parts again and make the program again. Release this program only if the rebuilt shape is correct.</div></div>";
}
// The release log of one NC program. Each event shows the action, the user, the time and the note.
function ncReleaseHistoryHTML(releases){
  if (!releases.length) return "<p class='muted'>No release events yet.</p>";
  const action = { released:"Released", withdrawn:"Withdrawn" };
  return "<ol>" + releases.map(r =>
    "<li><strong>" + esc(action[r.action] || r.action) + "</strong> · " + esc(r.by_name || "Removed user") +
    " · " + esc(fmtTime(r.at)) +
    (r.note ? "<div class='dim' style='white-space:pre-line'>" + esc(r.note) + "</div>" : "") + "</li>").join("") + "</ol>";
}
// The shop-floor buttons on an NC program row. Download needs a released program with a file.
// Pulls needs the editor role. Inputs is for every signed-in user.
function ncFileButtons(p, canEdit){
  return (p.released && p.gcode_sha256 ? "<button class='small' data-ncd='" + esc(p.id) + "'>Download</button> " : "") +
    "<button class='small' data-nci='" + esc(p.id) + "'>Inputs</button> " +
    (canEdit ? "<button class='small' data-ncl='" + esc(p.id) + "'>Pulls</button> " : "") +
    (canEdit ? "<button class='small' data-nfe='" + esc(p.id) + "'>Floor edits</button> " : "");
}
// The failed checks of an NC program: the check name and its detail. Empty when none failed.
// Every server text is escaped.
function ncFailedChecksHTML(checks){
  const failed = (Array.isArray(checks) ? checks : []).filter(c => !c.passed);
  if (!failed.length) return "";
  return "<ul class='dim'>" + failed.map(c => "<li><span class='mono'>" + esc(String(c.name || "")) + "</span>" +
    (c.detail ? " · " + esc(String(c.detail)).replace(/\n/g, "<br>") : "") + "</li>").join("") + "</ul>";
}
// The generator, its version, the warning count and the checks of an NC program row. Empty when
// none is set. A failed check shows its count and its names. When every check passed, it says so.
function ncProvenanceHTML(p){
  const parts = [];
  if (p.generator) parts.push(esc(p.generator) + (p.generator_version ? " " + esc(p.generator_version) : ""));
  const n = (p.warnings || []).length;
  if (n) parts.push("<span class='state outdated'>" + n + (n === 1 ? " warning" : " warnings") + "</span>");
  const checks = Array.isArray(p.checks) ? p.checks : [];
  const failed = checks.filter(c => !c.passed).length;
  if (failed) parts.push("<span class='state outdated'>" + failed + (failed === 1 ? " failed check" : " failed checks") + "</span>");
  else if (checks.length) parts.push("All " + checks.length + " checks passed");
  return parts.length ? "<div class='dim'>" + parts.join(" · ") + "</div>" + ncFailedChecksHTML(checks) : "";
}
// The inputs of an NC program: role, item, version number, short digest, and a mark for a newer
// version. nameOf gives the item's name for an item id. Every server text is escaped.
function ncInputsHTML(inputs, nameOf){
  if (!inputs.length) return "<p class='muted'>No inputs recorded.</p>";
  return "<table><thead><tr><th>Role</th><th>Item</th><th>Version</th><th>Digest</th><th></th></tr></thead><tbody>" +
    inputs.map(i => "<tr>" +
      "<td>" + esc(i.role) + "</td>" +
      "<td>" + esc(nameOf(i.item_id)) + "</td>" +
      "<td class='muted'>" + (i.version_seq == null ? "—" : "v" + esc(String(i.version_seq))) + "</td>" +
      "<td class='mono muted'>" + esc(String(i.sha256 || "").slice(0, 12)) + "</td>" +
      "<td>" + (i.outdated ? "<span class='state outdated'>Newer version</span>" : "") + "</td>" +
      "</tr>").join("") + "</tbody></table>";
}
// The floor-edit log of an NC program: when noticed, who, the digest after the edit, the counts,
// the note and the changed lines with their marks. Every server text is escaped.
// The computer, the user on it, the file name and the file time of a floor edit. Only the parts
// that the client sent are shown.
function ncFloorEditOriginHTML(e){
  const parts = [];
  if (e.workstation) parts.push("Computer " + esc(e.workstation));
  if (e.os_user) parts.push("User " + esc(e.os_user));
  if (e.file_name) parts.push("File " + esc(e.file_name));
  if (e.file_modified_at) parts.push("File time " + esc(fmtTime(e.file_modified_at)));
  return parts.length ? "<div class='dim'>" + parts.join(" · ") + "</div>" : "";
}
function ncFloorEditsHTML(edits){
  if (!edits.length) return "<p class='muted'>No floor edits yet.</p>";
  return "<ol>" + edits.map(e =>
    "<li><strong>" + esc(fmtTime(e.noticed_at)) + "</strong> · " + esc(e.recorded_by_name || "Removed user") +
    " · <span class='mono'>" + esc(String(e.sha256_after || "").slice(0, 12)) + "</span>" +
    " · " + esc(String(e.lines_added ?? "?")) + " added, " + esc(String(e.lines_removed ?? "?")) + " removed" +
    ncFloorEditOriginHTML(e) +
    (e.note ? "<div class='dim' style='white-space:pre-line'>" + esc(e.note) + "</div>" : "") +
    (Array.isArray(e.lines) && e.lines.length
      ? "<pre class='mono' style='white-space:pre-wrap'>" +
        e.lines.map(l => esc(String(l.op)) + " " + esc(String(l.at)) + " " + esc(String(l.text))).join("\n") + "</pre>"
      : "<div class='dim'>The changed lines were not listed.</div>") +
    "</li>").join("") + "</ol>";
}
// The pull log of an NC program: who, when, and the first 12 characters of the digest.
function ncPullsHTML(pulls){
  if (!pulls.length) return "<p class='muted'>No downloads yet.</p>";
  return "<ol>" + pulls.map(p =>
    "<li><strong>" + esc(p.by_name || "Removed user") + "</strong> · " + esc(fmtTime(p.at)) +
    " · <span class='mono'>" + esc(String(p.sha256 || "").slice(0, 12)) + "</span></li>").join("") + "</ol>";
}
// Save the G-code file of an NC program under the name the server sends in content-disposition.
async function downloadNcProgramFile(id){
  try {
    const r = await fetch("/nc-programs/" + encodeURIComponent(id) + "/file",
      { headers: { "Authorization": "Bearer " + TOKEN } });
    if (!r.ok) throw new Error("HTTP " + r.status);
    const m = /filename="([^"]*)"/.exec(r.headers.get("content-disposition") || "");
    const name = m ? m[1] : id + ".nc";
    const u = URL.createObjectURL(await r.blob());
    const a = document.createElement("a");
    a.href = u; a.download = name; document.body.appendChild(a);
    a.click(); a.remove();
    setTimeout(() => URL.revokeObjectURL(u), 10000);
  } catch(e){ toast("Download: " + e.message, "err"); }
}
async function viewMfg(v){
  if (!PROJECTS.length) await loadCommon();
  const [dash, ncd, jbd, prd, ind, md] = await Promise.all([
    api("GET", "/manufacturing/dashboard").catch(() => ({ items: [], buckets: {} })),
    api("GET", "/nc-programs").catch(() => ({ nc_programs: [] })),
    api("GET", "/production-jobs").catch(() => ({ production_jobs: [] })),
    api("GET", "/print-jobs").catch(() => ({ print_jobs: [] })),
    api("GET", "/inspections").catch(() => ({ inspections: [] })),
    api("GET", "/machines").catch(() => ({ machines: [] }))
  ]);
  const shownIds = [...(dash.items || []), ...(ncd.nc_programs || []), ...(jbd.production_jobs || []),
    ...(prd.print_jobs || []), ...(ind.inspections || [])].map(r => r.item_id);
  const itemMap = await itemsById(shownIds);
  const machMap = {};
  for (const m of md.machines || []) machMap[m.id] = m.name;
  const nameOf = id => {
    const it = itemMap[id];
    if (it) return "<a href='#/items/" + id + "'>" + esc(itemName(it)) + "</a>";
    return "item " + String(id || "").slice(0, 8);
  };
  const ncs = ncd.nc_programs || [], jobs = jbd.production_jobs || [],
        prints = prd.print_jobs || [], inSp = ind.inspections || [];
  // A production job names its item through its NC program (the server does not fill item_id).
  const ncItem = {}, jobItem = {};
  for (const p of ncs) ncItem[p.id] = p.item_id;
  for (const j of jobs) jobItem[j.id] = j.item_id || ncItem[j.nc_program_id];
  const canEditMfg = isRole("editor");
  v.innerHTML =
    "<div class='head'><h2>Manufacturing</h2>" +
    "<span class='dim muted'>" + (dash.items || []).length + " item(s) in the manufacturing pipeline · " +
    ncs.length + " NC program(s) · " + jobs.length + " production job(s)</span></div>" +
    "<div class='card'><h2 class='sec'>Item pipeline</h2>" +
    ((dash.items || []).length ?
      "<table><thead><tr><th>Item</th><th>Pipeline</th><th>NC</th><th>Jobs</th></tr></thead><tbody>" +
      dash.items.map(r => "<tr>" +
        "<td>" + nameOf(r.item_id) + "</td>" +
        "<td>" + mfgStepper(r.status) + "</td>" +
        "<td class='muted'>" + r.nc_programs + "</td>" +
        "<td class='muted'>" + r.production_jobs + "</td>" +
        "</tr>").join("") + "</tbody></table>" :
      emptyState("ic-manufacturing", "No items in the manufacturing pipeline",
        "An item shows here when it has a setup, a CAM project or an NC program.")) +
    "</div>" +
    "<div class='card' style='margin-top:12px'><h2 class='sec'>NC programs</h2>" +
    (ncs.length ?
      "<table><thead><tr><th>Item</th><th>Machine</th><th>Released</th><th>Source</th><th>Created</th><th></th></tr></thead><tbody>" +
      ncs.map(p => "<tr id='nc-" + esc(p.id) + "'>" +
        "<td>" + nameOf(p.item_id) + "</td>" +
        "<td class='muted'>" + esc(machMap[p.machine_id] || "—") + "</td>" +
        "<td>" + (p.released ? "<span class='state released'>Released</span>" :
          "<span class='dim'>Not released</span>") +
          (p.outdated ? " <span class='state outdated' title='Someone checked in a design change after this NC program'>Outdated</span>" : "") +
        "</td>" +
        "<td class='mono muted'>" + (p.gcode_sha256 ? shaShort(p.gcode_sha256) : "—") + ncProvenanceHTML(p) + "</td>" +
        "<td class='muted'>" + fmtTime(p.created_at) + "</td>" +
        "<td style='white-space:nowrap'>" +
          (!p.released ? "<button class='small' data-ncr='" + p.id + "'>Release</button> " : "") +
          (p.released && canEditMfg ? "<button class='small' data-ncw='" + p.id + "'>Withdraw</button> " : "") +
          ncFileButtons(p, canEditMfg) + "<button class='small' data-nch='" + p.id + "'>History</button>" +
        "</td>" +
        "</tr>").join("") + "</tbody></table>" :
      "<div class='empty'>No NC programs yet.</div>") +
    "</div>" +
    "<div class='card' style='margin-top:12px'><h2 class='sec'>Production jobs</h2>" +
    (jobs.length ?
      "<table><thead><tr><th>Item</th><th>Machine</th><th>Operator</th><th>Status</th><th>Finished</th><th></th></tr></thead><tbody>" +
      jobs.map(j => "<tr id='pj-" + esc(j.id) + "'>" +
        "<td>" + (jobItem[j.id] ? nameOf(jobItem[j.id]) : "—") + "</td>" +
        "<td class='muted'>" + esc(machMap[j.machine_id] || "—") + "</td>" +
        "<td class='muted'>" + esc(j.operator || "—") + "</td>" +
        "<td><span class='jobstat " + j.status + "'>" + esc(enumLabel("job_status", j.status)) + "</span></td>" +
        "<td class='muted'>" + fmtTime(j.completed_at || j.created_at) + "</td>" +
        "<td style='white-space:nowrap'>" +
          (j.status === "pending" ? "<button class='small' data-ps='" + j.id + "' data-to='in_progress'>Start</button> " : "") +
          (j.status === "in_progress" ?
            "<button class='small' data-ps='" + j.id + "' data-to='done'>Done</button> " +
            "<button class='small' data-ps='" + j.id + "' data-to='rework'>Rework</button>" : "") +
        "</td>" +
        "</tr>").join("") + "</tbody></table>" :
      "<div class='empty'>No production jobs yet.</div>") +
    "</div>" +
    "<div class='grid2' style='margin-top:12px'>" +
      "<div class='card'><h2 class='sec'>Print jobs</h2>" +
      (prints.length ?
        "<table><thead><tr><th>Item</th><th>Material</th><th>Status</th><th></th></tr></thead><tbody>" +
        prints.map(p => "<tr>" +
          "<td>" + nameOf(p.item_id) + "</td>" +
          "<td class='muted'>" + esc(p.material || "—") + "</td>" +
          "<td><span class='jobstat " + p.status + "'>" + esc(enumLabel("job_status", p.status)) + "</span></td>" +
          "<td style='white-space:nowrap'>" +
            (p.status === "queued" ? "<button class='small' data-pjs='" + p.id + "' data-to='printing'>Start</button> " : "") +
            ((p.status === "queued" || p.status === "printing") ?
              "<button class='small' data-pjs='" + p.id + "' data-to='done'>Done</button>" : "") +
          "</td>" +
          "</tr>").join("") + "</tbody></table>" :
        "<div class='empty'>No print jobs yet.</div>") +
      "</div>" +
      "<div class='card'><h2 class='sec'>Inspections</h2>" +
      (inSp.length ?
        "<table><thead><tr><th>Result</th><th>Item</th><th>Notes</th><th>When</th></tr></thead><tbody>" +
        inSp.map(i => "<tr>" +
          "<td>" + (i.passed == null ? "<span class='dim'>Pending</span>" :
            i.passed ? "<span class='state released'>Passed</span>" :
            "<span class='state failed'>Failed</span>") + "</td>" +
          "<td>" + (i.item_id || jobItem[i.production_job_id] ? nameOf(i.item_id || jobItem[i.production_job_id]) : "—") + "</td>" +
          "<td class='dim muted'>" + esc(i.notes || "") + "</td>" +
          "<td class='muted'>" + fmtTime(i.created_at) + "</td>" +
          "</tr>").join("") + "</tbody></table>" :
        "<div class='empty'>No inspection records yet.</div>") +
      "</div>" +
    "</div>";
  // Each button is busy while its request runs; the new state shows in the table, a failure in a
  // message that stays.
  const act = (b, busyLabel, run, failed) => b.addEventListener("click", async () => {
    if (b.disabled) return;
    const was = b.textContent; b.disabled = true; b.textContent = busyLabel;
    try { await run(); render(false); }
    catch(e){ b.disabled = false; b.textContent = was; toast(failed + ": " + e.message, "err"); }
  });
  const STEP = { in_progress:["Starting…", "Could not start the job"], printing:["Starting…", "Could not start the print"],
    done:["Saving…", "Could not mark it done"], rework:["Saving…", "Could not send it for rework"] };
  const step = to => STEP[to] || ["Saving…", "Could not change the status"];
  v.querySelectorAll("[data-ncr]").forEach(b => b.addEventListener("click", async () => {
    if (b.disabled) return;
    const program = ncs.find(n => n.id === b.dataset.ncr) || {};
    b.disabled = true;
    try {
      const rebuilt = await ncProgramRebuiltParts(program);
      if (await releaseNcProgramFlow(body => api("POST", "/nc-programs/" + b.dataset.ncr + "/release", body), program, rebuilt)) render(false);
    }
    catch(e){ toast("Could not release the NC program: " + e.message, "err"); }
    finally { b.disabled = false; }
  }));
  v.querySelectorAll("[data-ncw]").forEach(b => b.addEventListener("click", async () => {
    if (b.disabled) return;
    const done = await openModal("Withdraw NC program", [ncNoteField("")], { label:"Withdraw", busyLabel:"Withdrawing…",
      onSubmit: v => api("POST", "/nc-programs/" + b.dataset.ncw + "/withdraw", { note: v.note || "" }) });
    if (done !== null) render(false);
  }));
  v.querySelectorAll("[data-nch]").forEach(b => b.addEventListener("click", async () => {
    try {
      const d = await api("GET", "/nc-programs/" + b.dataset.nch + "/releases");
      await openModal("Release history", [], { label:"Close" }, ncReleaseHistoryHTML(d.releases || []));
    } catch(e){ toast("Could not load the history: " + e.message, "err"); }
  }));
  v.querySelectorAll("[data-ncd]").forEach(b => b.addEventListener("click", () => downloadNcProgramFile(b.dataset.ncd)));
  v.querySelectorAll("[data-nfe]").forEach(b => b.addEventListener("click", async () => {
    try {
      const d = await api("GET", "/nc-programs/" + b.dataset.nfe + "/floor-edits");
      await openModal("Floor edits", [], { label:"Close" }, ncFloorEditsHTML(d.floor_edits || []));
    } catch(e){ toast("Could not load the floor edits: " + e.message, "err"); }
  }));
  v.querySelectorAll("[data-nci]").forEach(b => b.addEventListener("click", async () => {
    try {
      const d = await api("GET", "/nc-programs/" + b.dataset.nci + "/inputs");
      const names = await itemsById((d.inputs || []).map(i => i.item_id));
      const nameOf = id => names[id] ? itemName(names[id]) : "item " + String(id || "").slice(0, 8);
      await openModal("Inputs", [], { label:"Close" }, ncInputsHTML(d.inputs || [], nameOf));
    } catch(e){ toast("Could not load the inputs: " + e.message, "err"); }
  }));
  v.querySelectorAll("[data-ncl]").forEach(b => b.addEventListener("click", async () => {
    try {
      const d = await api("GET", "/nc-programs/" + b.dataset.ncl + "/pulls");
      await openModal("Pulls", [], { label:"Close" }, ncPullsHTML(d.pulls || []));
    } catch(e){ toast("Could not load the pulls: " + e.message, "err"); }
  }));
  v.querySelectorAll("[data-ps]").forEach(b => act(b, step(b.dataset.to)[0],
    () => api("POST", "/production-jobs/" + b.dataset.ps + "/status", { status: b.dataset.to }), step(b.dataset.to)[1]));
  v.querySelectorAll("[data-pjs]").forEach(b => act(b, step(b.dataset.to)[0],
    () => api("POST", "/print-jobs/" + b.dataset.pjs + "/status", { status: b.dataset.to }), step(b.dataset.to)[1]));
  // Opened from an item's Where used tab: that NC program's or production job's row takes focus.
  const focusRow = ROUTE.focus && document.getElementById(ROUTE.focus);
  if (focusRow){ focusRow.tabIndex = -1; focusRow.scrollIntoView({ block:"center" }); focusRow.focus({ preventScroll:true }); }
}
// The items a page names, looked up by id on the server (archived items included,
// at most 100 ids a request). An item that fails to load stays unnamed.
async function itemsById(ids){
  const want = [...new Set(ids.filter(Boolean))], map = {};
  const chunks = [];
  for (let i = 0; i < want.length; i += 100) chunks.push(want.slice(i, i + 100));
  await Promise.all(chunks.map(async chunk => {
    const d = await api("GET", "/items/lookup?ids=" + chunk.join(",")).catch(() => null);
    for (const it of (d && d.items) || []) map[it.id] = it;
  }));
  return map;
}

// ── sheet-metal standards library (MFG reference data) ──────────────────
function smNum(x){ const n = Number(x); return (x === "" || isNaN(n)) ? "—" : n; }
function smUnit(){ return localStorage.getItem("pdm_sm_unit") === "saes" ? "saes" : "metric"; }
// The sheet-metal view's own Display control wins when it has been used; until
// then the lengths read in the organization's display unit (Settings › Units).
function smDisp(){
  const v = localStorage.getItem("pdm_display_unit");
  if (v === "in" || v === "mm") return v;
  return displayUnit();
}
function smLen(x, disp){
  if (disp === "in"){
    const i = Number(x) / 25.4;
    return (x === "" || x === null || x === undefined || isNaN(i)) ? "—" : i.toFixed(3);
  }
  return smNum(x);
}
function smThickLabel(t, disp){
  if (disp === "in"){
    const inch = t.thickness_in !== undefined ? Number(t.thickness_in) : Number(t.thickness_mm) / 25.4;
    return inch.toFixed(3) +
      (t.thickness_gauge ? " <b>" + esc(t.thickness_gauge) + "</b>" : "") +
      " <span class='muted dim'>· " + smNum(t.thickness_mm) + " mm</span>";
  }
  return smNum(t.thickness_mm) +
    (t.thickness_gauge ? " <span class='muted dim'>· " + esc(t.thickness_gauge) + "</span>" : "");
}
function smRow(t, disp){
  return "<tr><td>" + smThickLabel(t, disp) + "</td>" +
    "<td class='num'>" + smLen(t.min_bend_radius_mm, disp) + "</td>" +
    "<td class='num'>" + smNum(t.k_factor) + "</td>" +
    "<td class='num'>" + smLen(t.bend_deduction_mm, disp) + "</td>" +
    "<td class='num'>" + smLen(t.bend_allowance_mm, disp) + "</td>" +
    "<td class='muted dim'>" + esc(t.notes || "") + "</td></tr>";
}
function smTable(m, disp){
  const u = disp === "in" ? "in" : "mm";
  const head = "<thead><tr><th>" + (disp === "in" ? "Thickness (in · US gauge)" : "Thickness (mm)") + "</th><th class='num'>Min bend radius (" + u + ")</th>" +
    "<th class='num'>K-factor</th><th class='num'>Bend deduction 90° (" + u + ")</th><th class='num'>Bend allowance 90° (" + u + ")</th><th>Notes</th></tr></thead>";
  const rows = (m.thicknesses || []).map(t => smRow(t, disp)).join("");
  return "<table>" + head + "<tbody>" + rows + "</tbody></table>";
}
function smGroupLabel(g, m){
  const den = m.density_g_cm3 ? " <span class='muted dim'>· " + smNum(m.density_g_cm3) + " g/cm³</span>" : "";
  return "<h2 class='sec'>" + esc(m.material) + den +
    (g ? " <span class='muted dim'>(group: " + esc(g) + ")</span>" : "") + "</h2>";
}
async function viewSheetMetal(v){
  const saes = smUnit() === "saes";
  const disp = smDisp();
  const d = await api("GET", "/sheet-materials?unit=" + (saes ? "saes" : "metric"));
  const mats = d.materials || [];
  const groups = [];
  for (const m of mats) if (!groups.includes(m.group)) groups.push(m.group);
  v.innerHTML =
    "<div class='head'><h2>Sheet metal standards</h2>" +
    "<span class='dim muted'>" + mats.length + " material(s) · reusable bend-property reference, " +
    "seeded from the common-material catalog. The Sheet metal tab of an item offers their material names.</span>" +
    "<div class='grow'></div>" +
    "<span class='dim'>Filter:</span> " +
    "<div class='seg' id='sm-unit'>" +
    "<button data-unit='metric' class='" + (saes ? "" : "on") + "'>Metric</button>" +
    "<button data-unit='saes' class='" + (saes ? "on" : "") + "'>SAE / Imperial</button>" +
    "</div>" +
    "<span class='dim'>Display:</span> " +
    "<div class='seg' id='sm-disp'>" +
    "<button data-disp='mm' class='" + (disp === "mm" ? "on" : "") + "'>mm</button>" +
    "<button data-disp='in' class='" + (disp === "in" ? "on" : "") + "'>inch</button>" +
    "</div>" +
    "<button id='sm-add' class='primary'>＋ Add standard</button></div>" +
    groups.map(g =>
      "<h2 class='sec' style='margin-top:16px'>" + esc(g) + "</h2>" +
      mats.filter(m => m.group === g).map(m =>
        "<div style='margin:8px 0 14px'><div class='row'><b>" + esc(m.material) + "</b>" +
        (m.density_g_cm3 ? "<span class='badge'>ρ " + smNum(m.density_g_cm3) + " g/cm³</span>" : "") +
        "<span class='dim muted'>" + (m.thicknesses || []).length + " thickness(es)</span></div>" +
        smTable(m, disp) + "</div>").join("")
    ).join("");
  $("sm-unit").onclick = async e => {
    const b = e.target.closest("[data-unit]"); if (!b) return;
    localStorage.setItem("pdm_sm_unit", b.dataset.unit);
    for (const x of $("sm-unit").children) x.classList.toggle("on", x === b);
    await render(false);
  };
  $("sm-disp").onclick = async e => {
    const b = e.target.closest("[data-disp]"); if (!b) return;
    localStorage.setItem("pdm_display_unit", b.dataset.disp);
    for (const x of $("sm-disp").children) x.classList.toggle("on", x === b);
    await render(false);
  };
  $("sm-add").onclick = async () => {
    const f = await openModal("Add sheet-metal standard", [
      { id:"material_group", label:"Material group", required:true, placeholder:"e.g. Aluminum / Steel / Stainless" },
      { id:"material", label:"Material", required:true, placeholder:"e.g. Aluminum 5052-H32" },
      { id:"thickness_mm", label:"Thickness (mm)", required:true, placeholder:"e.g. 1.5" },
      { id:"thickness_gauge", label:"US gauge (optional)", placeholder:"e.g. 16 ga" },
      { id:"density_g_cm3", label:"Density g/cm³ (optional)", placeholder:"e.g. 2.66" },
      { id:"min_bend_radius_mm", label:"Min bend radius mm (optional)", placeholder:"e.g. 0.75" },
      { id:"k_factor", label:"K-factor (optional)", placeholder:"e.g. 0.33" },
      { id:"bend_deduction_mm", label:"Bend deduction 90° mm (optional)", placeholder:"e.g. 2.1" },
      { id:"bend_allowance_mm", label:"Bend allowance 90° mm (optional)", placeholder:"e.g. 3.1" },
      { id:"notes", label:"Notes (optional)", type:"textarea", placeholder:"e.g. typical 90° air bend, V-die opening ~8t" }
    ], { label:"Add standard", busyLabel:"Adding…", onSubmit: async f => {
      const num = x => x.trim() === "" ? null : Number(x);
      const body = {
        material_group: f.material_group.trim(),
        material: f.material.trim(),
        thickness_mm: num(f.thickness_mm),
        thickness_gauge: f.thickness_gauge.trim() || null,
        density_g_cm3: num(f.density_g_cm3),
        min_bend_radius_mm: num(f.min_bend_radius_mm),
        k_factor: num(f.k_factor),
        bend_deduction_mm: num(f.bend_deduction_mm),
        bend_allowance_mm: num(f.bend_allowance_mm),
        notes: f.notes.trim() || null
      };
      // A value that is not a number is marked on its field, never sent as empty.
      const bad = (id, msg) => { throw Object.assign(new Error(msg), { field: id }); };
      if (body.thickness_mm === null || !Number.isFinite(body.thickness_mm)) bad("thickness_mm", "Thickness (mm) must be a number, for example 1.5.");
      const names = { density_g_cm3:"Density", min_bend_radius_mm:"Min bend radius", k_factor:"K-factor",
        bend_deduction_mm:"Bend deduction", bend_allowance_mm:"Bend allowance" };
      for (const id in names)
        if (body[id] !== null && !Number.isFinite(body[id])) bad(id, names[id] + " must be a number, or leave it blank.");
      await api("POST", "/sheet-materials", body);
      return body;
    } });
    if (!f) return;
    toast("Standard added: " + f.material + " " + f.thickness_mm + " mm", "ok");
    render(false);
  };
}
// ── approval center (P0-2): inbox, decisions, routing ───────────────────
// A decided request stores the decision itself ("approve" / "reject") as its status.
const APPROVAL_STATES = {
  pending:  { label:"Pending",  cls:"draft" },
  approve:  { label:"Approved", cls:"released", icon:"ic-check" },
  approved: { label:"Approved", cls:"released", icon:"ic-check" },
  reject:   { label:"Rejected", cls:"rejected" },
  rejected: { label:"Rejected", cls:"rejected" },
};
function apprFullTable(list){
  const canDecide = a => a.status === "pending" && isRole("editor");
  return "<table><thead><tr><th>Item</th><th>Requester</th><th>Assignees</th>" +
    "<th>Status</th><th>Since</th><th></th></tr></thead><tbody>" +
    list.map(a => {
      APPR_SEEN[a.id] = a;
      const requester = a.requested_by_name ||
        (UMAP[a.requested_by] ? (UMAP[a.requested_by].display_name || UMAP[a.requested_by].email) : "—");
      const assignees = (a.assignees || [])
        .map(uid => UMAP[uid] ? (UMAP[uid].display_name || UMAP[uid].email) : "user")
        .join(", ") || "—";
      const st = ownEntry(APPROVAL_STATES, String(a.status || "")) ||
        { label: humanize(a.status) || "Unknown", cls: "other" };
      const mine = myId() && (a.assignees || []).includes(myId());
      return "<tr class='clickable' data-aid='" + a.id + "'>" +
        "<td>" + (a.item_part_number ?
          "<span class='mono'>" + esc(a.item_part_number) + "</span>" :
          "<span class='dim'>no item</span>") +
        (a.release_kind === "preliminary" ? " <span class='dim'>preliminary</span>" : "") + "</td>" +
        "<td class='muted'>" + esc(requester) + "</td>" +
        "<td class='muted'>" + esc(assignees) +
          (mine && a.status === "pending" ? " <span class='dim' style='font-size:var(--fs-sm)'>(you)</span>" : "") + "</td>" +
        "<td>" + statusBadge(st.label, st.cls, st.icon) + "</td>" +
        "<td class='muted'>" + fmtTime(a.created_at) + "</td>" +
        "<td style='white-space:nowrap'>" +
          (canDecide(a) ?
            "<button class='small' data-ap='" + a.id + "'>Approve</button> " +
            "<button class='small' data-rj='" + a.id + "'>Reject</button>" : "") +
        "</td></tr>";
    }).join("") + "</tbody></table>";
}
async function viewApprovals(v){
  if (!ROUTE._atab) ROUTE._atab = "mine";
  const tabs = [["mine","Needs my approval"],["requested","I requested"],["all","All"]];
  v.innerHTML =
    "<div class='head'><h2>Approvals</h2>" +
    "<span class='dim muted'>release requests routed to editors and admins</span></div>" +
    "<div class='tabs'>" + tabs.map(t =>
      "<div class='tab" + (ROUTE._atab === t[0] ? " on" : "") + "' data-at='" + t[0] + "'>" +
      t[1] + "</div>").join("") + "</div>" +
    "<div id='awrap'><div class='skel'><span class='spinner'></span> loading…</div></div>";
  v.querySelectorAll(".tab[data-at]").forEach(t => t.addEventListener("click", () => {
    ROUTE._atab = t.dataset.at;
    v.querySelectorAll(".tab").forEach(x => x.classList.toggle("on", x === t));
    pushHash();
    loadApprovals();
  }));
  await loadApprovals();
  async function loadApprovals(){
    const box = $("awrap");
    if (!box) return;
    const params = new URLSearchParams({ limit: "100" });
    if (ROUTE._atab === "mine"){ params.set("status", "pending"); params.set("mine", "true"); }
    else if (ROUTE._atab === "requested") params.set("status", "pending");
    let d;
    try { d = await api("GET", "/approvals?" + params.toString()); }
    catch(e){
      box.innerHTML = emptyState("ic-approval", "Could not load approvals", e.message,
        "<div><button class='cta' id='aretry'>Retry</button></div>");
      const r = $("aretry"); if (r) r.onclick = () => loadApprovals();
      return;
    }
    let list = d.approvals || [];
    if (ROUTE._atab === "requested") list = list.filter(a => a.requested_by === myId());
    box.innerHTML = list.length ? apprFullTable(list) :
      emptyState("ic-approval",
        ROUTE._atab === "mine" ? "Nothing needs your approval" :
        ROUTE._atab === "requested" ? "You have not requested any approvals" :
        "No approvals yet",
        "When Release approval is on, each release makes an approval request, and the request shows here.",
        "<div><button class='cta' data-go='items'>Browse items</button></div>");
    const g = box.querySelector("[data-go]");
    if (g) g.onclick = () => go("items");
    box.querySelectorAll("[data-ap]").forEach(b =>
      b.addEventListener("click", e => { e.stopPropagation(); decideApproval(b.dataset.ap, "approve"); }));
    box.querySelectorAll("[data-rj]").forEach(b =>
      b.addEventListener("click", e => { e.stopPropagation(); decideApproval(b.dataset.rj, "reject"); }));
    box.querySelectorAll("tr.clickable[data-aid]").forEach(tr =>
      tr.addEventListener("click", () => {
        const a = list.find(x => x.id === tr.dataset.aid);
        if (a && a.item_id) openDetail(a.item_id);
      }));
  }
}

// ── org-wide activity feed ──────────────────────────────────────────────
async function viewActivity(v){
  if (!USERS.length || !PROJECTS.length) await loadCommon();
  const limit = Math.min(200, ROUTE._alimit || 100);
  const d = await api("GET", "/audit?limit=" + limit).catch(() => ({ events: [] }));
  const evs = d.events || [];
  v.innerHTML =
    "<div class='head'><h2>Activity</h2>" +
    "<span class='dim muted'>Audit trail for the whole organization, newest first</span></div>" +
    feed(evs) +
    (evs.length && limit < 200 ?
      "<div class='row' style='justify-content:center;margin-top:8px'>" +
      "<button id='amore' class='small'>Load older events</button></div>" : "");
  const m = $("amore");
  if (m) m.onclick = () => { ROUTE._alimit = 200; render(false); };
}
// The /search query string of the search page, from its route state; unset filters stay out
// so a plain "?q=…" link keeps working.
function searchRequestParams(r){
  const p = new URLSearchParams();
  p.set("limit", "100");
  p.set("page", String(r._spage || 1));
  p.set("sort", r._ssort || "modified_at");
  p.set("dir", r._sdir || "desc");
  if (r.q) p.set("q", r.q);
  if (r._sprop){ p.set("property_key", r._sprop); if (r._spropv) p.set("property_value", r._spropv); }
  if (r._scfrom) p.set("created_from", r._scfrom);
  if (r._scto) p.set("created_to", r._scto);
  if (r._smfrom) p.set("modified_from", r._smfrom);
  if (r._smto) p.set("modified_to", r._smto);
  if (r._smb) p.set("modified_by", r._smb);
  if (r._susedin) p.set("used_in", r._susedin);
  if (r._suses) p.set("uses", r._suses);
  return p.toString();
}
// A query or a filter is active, so the page runs a search instead of showing its hint.
function searchActive(r){
  return !!(r.q || r._sprop || r._scfrom || r._scto || r._smfrom || r._smto || r._smb || r._susedin || r._suses);
}
// The "Used in" and "Uses" filters pick an item by part number: type, pick one of the top
// matches, or clear it. The picked id rides the route; the part number is kept beside it and
// re-resolved on a fresh render so shared links still show it.
async function searchItemPicker(boxId, key, label){
  const box = $(boxId);
  if (!box) return;
  box.innerHTML =
    "<div class='spick'>" +
    "<input id='" + boxId + "in' placeholder='" + label + " (part number)'>" +
    (ROUTE[key] ? "<button type='button' class='small spickx' aria-label='Clear " + label + "'>×</button>" : "") +
    "<div class='spicklist' id='" + boxId + "list'></div></div>";
  const inp = $(boxId + "in");
  if (ROUTE[key] && ROUTE[key + "_name"]) inp.value = ROUTE[key + "_name"];
  if (ROUTE[key] && !ROUTE[key + "_name"]){
    try {
      const d = await api("GET", "/items/lookup?ids=" + encodeURIComponent(ROUTE[key]));
      const it = (d.items || [])[0];
      if (it && $(boxId + "in")){ ROUTE[key + "_name"] = it.part_number; inp.value = it.part_number; }
    } catch(e){}
  }
  let timer = null;
  inp.oninput = () => {
    clearTimeout(timer);
    timer = setTimeout(async () => {
      const q = inp.value.trim();
      const list = $(boxId + "list");
      if (!list || !q) return;
      try {
        const d = await api("GET", "/items?q=" + encodeURIComponent(q) + "&limit=8");
        const items = d.items || [];
        list.innerHTML = items.length ? items.map(it =>
          "<div class='spickrow' data-id='" + it.id + "'><b>" + esc(it.part_number) + "</b>" +
          (it.description ? " <span class='dim'>" + esc(it.description) + "</span>" : "") + "</div>").join("")
          : "<div class='dim'>No item matches</div>";
        list.querySelectorAll(".spickrow").forEach(row => row.onclick = () => {
          const it = items.find(x => x.id === row.dataset.id);
          if (!it) return;
          ROUTE[key] = it.id;
          ROUTE[key + "_name"] = it.part_number;
          ROUTE._spage = 1;
          pushHash();
          render(false);
        });
      } catch(e){
        const list = $(boxId + "list");
        if (list) list.innerHTML = "<div class='dim'>" + esc(e.message) + "</div>";
      }
    }, 250);
  };
  const x = box.querySelector(".spickx");
  if (x) x.onclick = () => {
    ROUTE[key] = "";
    ROUTE[key + "_name"] = "";
    ROUTE._spage = 1;
    pushHash();
    render(false);
  };
}
async function viewSearch(v, entering){
  if (!PROJECTS.length || !USERS.length) await loadCommon();
  if (ROUTE.q === undefined) ROUTE.q = $("globsearch").value || "";
  for (const k of ["_sprop","_spropv","_scfrom","_scto","_smfrom","_smto","_smb","_susedin","_suses"])
    if (ROUTE[k] === undefined) ROUTE[k] = "";
  if (!ROUTE._ssort) ROUTE._ssort = "modified_at";
  if (!ROUTE._sdir) ROUTE._sdir = "desc";
  if (!ROUTE._spage) ROUTE._spage = 1;
  const userOpt = u => "<option value='" + u.id + "'>" + esc(u.display_name || u.email) + "</option>";
  v.innerHTML =
    "<div class='head'><h2>Search</h2>" +
    "<span class='dim muted' id='smeta'>Filters run on the server, across all projects</span></div>" +
    "<div class='row' style='margin-bottom:8px'>" +
      "<input id='sq' style='flex:1;max-width:520px' " +
      "placeholder='part number, description or filename…' value='" + esc(ROUTE.q) + "'>" +
      "<button id='sbtn' class='primary'>Search</button></div>" +
    "<details class='sfilters'" + (searchActive(ROUTE) ? " open" : "") + ">" +
      "<summary>Filters</summary>" +
      "<div class='row' style='margin-bottom:6px'>" +
        "<input id='sprop' style='width:180px' placeholder='Property (material)' value='" + esc(ROUTE._sprop) + "' aria-label='Property'>" +
        "<input id='spropv' style='width:180px' placeholder='Value (6061)' value='" + esc(ROUTE._spropv) + "' aria-label='Property value'>" +
        "<span class='dim'>no value = has property</span></div>" +
      "<div class='row' style='margin-bottom:6px'>" +
        "<label>Created from <input type='date' id='scfrom' value='" + esc(ROUTE._scfrom) + "'></label>" +
        "<label>to <input type='date' id='scto' value='" + esc(ROUTE._scto) + "'></label>" +
        "<label>Modified from <input type='date' id='smfrom' value='" + esc(ROUTE._smfrom) + "'></label>" +
        "<label>to <input type='date' id='smto' value='" + esc(ROUTE._smto) + "'></label></div>" +
      "<div class='row'>" +
        "<label>Modified by <select id='smb'><option value=''>Anyone</option>" + USERS.map(userOpt).join("") + "</select></label>" +
        "<label>Used in <span id='spickuin' style='display:inline-block;min-width:220px'></span></label>" +
        "<label>Uses <span id='spickuses' style='display:inline-block;min-width:220px'></span></label></div>" +
    "</details>" +
    "<div class='row' style='margin-bottom:8px'>" +
      "<select id='ssort' aria-label='Sort by'>" +
        "<option value='modified_at'>Last modified</option>" +
        "<option value='part_number'>Part number</option>" +
        "<option value='created_at'>Created</option>" +
        "<option value='classification'>Category</option></select>" +
      "<select id='sdir' aria-label='Sort direction'>" + dirOptions(ROUTE._ssort) + "</select>" +
      "<div class='grow'></div>" +
      "<span id='spagebox'></span></div>" +
    "<div id='sres'>" + (searchActive(ROUTE) ? "<div class='skel'><span class='spinner'></span> searching…</div>" :
      "<div class='empty'>Type a query or add a filter to search all projects.</div>") + "</div>";
  await searchItemPicker("spickuin", "_susedin", "Used in");
  await searchItemPicker("spickuses", "_suses", "Uses");
  if (searchActive(ROUTE)){
    // The filter runs as it changes: a slower, older answer must not replace a newer one.
    const asked = routeToHash();
    try {
      const d = await api("GET", "/search?" + searchRequestParams(ROUTE));
      if (ROUTE.name !== "search" || routeToHash() !== asked) return;
      const items = (d.results || []).map(it => Object.assign({}, it,
        { _project: PMAP[it.project_id] ? PMAP[it.project_id].name : "?", _project_id: it.project_id }));
      const total = d.total != null ? d.total : items.length;
      const pages = Math.max(1, Math.ceil(total / (d.limit || 100)));
      $("sres").innerHTML = items.length ? itemsTable(items, true) :
        emptyState("ic-search", "No results", "Nothing matches this search across part numbers, descriptions, filenames and properties.");
      $("smeta").textContent = total + " item(s) match";
      const box = $("spagebox");
      if (box) box.innerHTML = pages > 1 ?
        "<button id='sprev' class='small'" + (ROUTE._spage <= 1 ? " disabled" : "") + ">← Prev</button> " +
        "<span class='dim'>page " + ROUTE._spage + " / " + pages + "</span> " +
        "<button id='snext' class='small'" + (ROUTE._spage >= pages ? " disabled" : "") + ">Next →</button>" : "";
      const sp = $("sprev"), sn = $("snext");
      if (sp) sp.onclick = () => { ROUTE._spage = Math.max(1, ROUTE._spage - 1); pushHash(); render(false); };
      if (sn) sn.onclick = () => { ROUTE._spage = Math.min(pages, ROUTE._spage + 1); pushHash(); render(false); };
      await attachThumbs($("sres"));
      wireItemTable($("sres"), {});
    } catch(e){ $("sres").innerHTML = "<div class='errbox'>" + esc(e.message) + "</div>"; }
  }
  $("ssort").value = ROUTE._ssort;
  $("sdir").value = ROUTE._sdir;
  $("ssort").onchange = e => {
    ROUTE._ssort = e.target.value; ROUTE._sdir = defaultDir(ROUTE._ssort);
    ROUTE._spage = 1; pushHash(); render(false);
  };
  $("sdir").onchange = e => { ROUTE._sdir = e.target.value; ROUTE._spage = 1; pushHash(); render(false); };
  const rerun = () => { ROUTE._spage = 1; pushHash(); render(false); };
  // Text filters apply as you type (without a history step per key); the rest run on change.
  const debounced = (el, routeKey) => {
    let t = null;
    el.addEventListener("input", () => {
      clearTimeout(t);
      t = setTimeout(() => {
        const v = el.value.trim();
        if (v === (ROUTE[routeKey] || "")) return;
        ROUTE[routeKey] = v; ROUTE._spage = 1; replaceHash(); render(false);
      }, 300);
    });
  };
  debounced($("sq"), "q");
  debounced($("sprop"), "_sprop");
  debounced($("spropv"), "_spropv");
  $("sq").addEventListener("keydown", e => {
    if (e.key !== "Enter") return;
    const t = $("sq").value.trim();
    if (t !== (ROUTE.q || "")) ROUTE.q = t;
    rerun();
  });
  $("sbtn").onclick = () => {
    const t = $("sq").value.trim();
    if (t !== (ROUTE.q || "")) ROUTE.q = t;
    rerun();
  };
  for (const [id, key] of [["scfrom","_scfrom"],["scto","_scto"],["smfrom","_smfrom"],["smto","_smto"]]){
    $(id).onchange = e => { ROUTE[key] = e.target.value; rerun(); };
  }
  // The select is rebuilt on every render: show the active filter (also from a shared link).
  $("smb").value = ROUTE._smb || "";
  $("smb").onchange = e => { ROUTE._smb = e.target.value; rerun(); };
  // Focus the box only on a fresh entry (the global search hands off here), not on a filter re-render.
  if (entering && ROUTE.q) $("sq").focus();
}

// ── themes ──────────────────────────────────────────────────────────────
// Theme picker swatches: these tokens, each drawn inside its theme's own data-theme scope, so the
// colors come from that theme's block in style.css and cannot drift from it.
const THEME_SWATCHES = ["--bg", "--panel", "--acc", "--fg"];
const THEMES = [
  { id:"dark", name:"Dark", desc:"Midnight (default)" },
  { id:"light", name:"Light", desc:"Bright workspace" },
  { id:"slate", name:"Slate", desc:"Cool grey, cyan accent" },
  { id:"contrast", name:"High contrast", desc:"Maximum readability" }
];
function currentTheme(){
  return localStorage.getItem("pdm_theme") || "dark";
}
function applyTheme(id){
  // index.html's <head> script applies the stored theme before first paint with the same
  // ids and fallback; keep the two in step (tests/web-ui-tokens.test.cjs checks this).
  if (!THEMES.some(t => t.id === id)) id = "dark";
  document.documentElement.setAttribute("data-theme", id);
  localStorage.setItem("pdm_theme", id);
}
function themePickerHTML(){
  const cur = currentTheme();
  return "<div class='theme-grid'>" + THEMES.map(t =>
    "<button type='button' class='theme-card" + (t.id === cur ? " on" : "") + "' data-theme-id='" + t.id + "' aria-pressed='" + (t.id === cur) + "'>" +
    "<div class='theme-swatches'>" + THEME_SWATCHES.map(c => "<span data-theme='" + t.id + "' style='background:var(" + c + ")'></span>").join("") + "</div>" +
    "<strong>" + esc(t.name) + "</strong><span class='dim'>" + esc(t.desc) + "</span></button>"
  ).join("") + "</div>";
}
// Mark the picked card in place; re-rendering the page would wipe unsaved edits.
function markPicked(root, attr, id){
  root.querySelectorAll("[" + attr + "]").forEach(b => {
    const on = b.getAttribute(attr) === id;
    b.classList.toggle("on", on);
    b.setAttribute("aria-pressed", String(on));
  });
}
function wireThemePicker(root){
  root = root || document;
  root.querySelectorAll("[data-theme-id]").forEach(b => {
    b.onclick = () => { applyTheme(b.dataset.themeId); markPicked(root, "data-theme-id", currentTheme()); };
  });
}

// ── fonts ───────────────────────────────────────────────────────────────
// Font choices beside the theme. Each member picks per browser; "Organization default", the
// default, follows the faces an admin set for the organization (GET /settings/reading-font,
// cached in localStorage as pdm_org_font so the next page load paints with it). index.html's
// <head> script resolves the same keys, ids and cache before first paint; keep the two in step
// (tests/web-ui-fonts.test.cjs checks this). style.css maps each face id to a bundled face.
function fontSettings(){
  return [
    { key:"pdm_font_ui", org:"ui", attr:"data-font-ui", id:"font-ui", label:"Reading font",
      hint:"Menus, tables, forms and messages.",
      options:[{ id:"system", name:"System default" }, { id:"atkinson", name:"Atkinson Hyperlegible Next" }] },
    { key:"pdm_font_mono", org:"mono", attr:"data-font-mono", id:"font-mono", label:"Code font",
      hint:"Part numbers, revisions, file hashes and other codes.",
      options:[{ id:"system", name:"System default" }, { id:"atkinson", name:"Atkinson Hyperlegible Mono" }] }
  ];
}
// The organization's default faces as last fetched ({ ui, mono }), or {} when unknown.
function orgFont(){
  try { const v = JSON.parse(localStorage.getItem("pdm_org_font")); return v && typeof v === "object" ? v : {}; }
  catch (e){ return {}; }
}
function orgFace(setting, org){
  return setting.options.some(o => o.id === org[setting.org]) ? org[setting.org] : "system";
}
function orgOptionName(setting, org){
  return "Organization default (" + setting.options.find(o => o.id === orgFace(setting, org)).name + ")";
}
// The member's own choice, or "org" when they follow the organization default.
function currentFont(setting){
  const id = localStorage.getItem(setting.key);
  return setting.options.some(o => o.id === id) ? id : "org";
}
function effectiveFont(setting){
  const own = currentFont(setting);
  return own === "org" ? orgFace(setting, orgFont()) : own;
}
function applyFonts(){
  for (const s of fontSettings()){
    const id = effectiveFont(s);
    if (id === "system") document.documentElement.removeAttribute(s.attr);
    else document.documentElement.setAttribute(s.attr, id);
  }
}
// A face id is the member's own choice; anything else ("org") follows the organization again.
function applyFont(setting, id){
  if (setting.options.some(o => o.id === id)) localStorage.setItem(setting.key, id);
  else localStorage.removeItem(setting.key);
  applyFonts();
}
// Text size for this browser: scales the root font size, so every --fs-* step grows with it.
// index.html puts the default (112) on <html>, and its <head> script applies a stored choice before first
// paint with the same key and ids. The ids are percents: 100, 112 (112.5) and 125.
function textSizeOptions(){
  return [{ id:"100", name:"Smaller (100%)" }, { id:"112", name:"Default (112.5%)" }, { id:"125", name:"Larger (125%)" }];
}
function currentTextSize(){
  const id = localStorage.getItem("pdm_text_size");
  return textSizeOptions().some(o => o.id === id) ? id : "112";
}
// Default keeps nothing in storage, so this browser follows a later change of the default.
function applyTextSize(id){
  if (!textSizeOptions().some(o => o.id === id)) id = "112";
  document.documentElement.setAttribute("data-text-size", id);
  if (id === "112") localStorage.removeItem("pdm_text_size");
  else localStorage.setItem("pdm_text_size", id);
}
function textSizeHTML(){
  const cur = currentTextSize();
  return "<div class='row'><label for='text-size'>Text size</label><select id='text-size' aria-describedby='text-size-hint'>" +
    textSizeOptions().map(o => "<option value='" + o.id + "'" + (o.id === cur ? " selected" : "") + ">" + esc(o.name) + "</option>").join("") +
    "</select></div><p class='dim' id='text-size-hint'>Sets the size of all text in the workspace, and the default is 112.5% of your browser's text size.</p>";
}
function fontPickerHTML(){
  const org = orgFont();
  return fontSettings().map(s => {
    const cur = currentFont(s);
    const opts = [{ id:"org", name:orgOptionName(s, org) }].concat(s.options);
    return "<div class='row'><label for='" + s.id + "'>" + esc(s.label) + "</label>" +
      "<select id='" + s.id + "' data-font-key='" + s.key + "' aria-describedby='" + s.id + "-hint'>" +
      opts.map(o => "<option value='" + o.id + "'" + (o.id === cur ? " selected" : "") + ">" + esc(o.name) + "</option>").join("") +
      "</select></div><p class='dim' id='" + s.id + "-hint'>" + esc(s.hint) +
      " Default: Organization default, which is System default (your device's own font) until an admin picks another.</p>";
  }).join("") + textSizeHTML() +
    "<p class='dim'>Atkinson Hyperlegible is designed so that similar characters, such as 0 and O or 1, l and I, are easy to tell apart. " +
    "This browser keeps your font and text size choices. The fonts come with this server, so nothing is downloaded from the internet.</p>" +
    (isRole("admin") ? orgFontPickerHTML(org) : "");
}
function orgFontPickerHTML(org){
  return "<p class='dim' id='org-font-hint'><strong>Organization default</strong> (admins): the fonts for everyone in this " +
    "organization who keeps Organization default above. Default: System default.</p>" +
    fontSettings().map(s =>
      "<div class='row'><label for='org-" + s.id + "'>Organization " + esc(s.label.toLowerCase()) + "</label>" +
      "<select id='org-" + s.id + "' data-org-font='" + s.org + "' aria-describedby='org-font-hint'>" +
      s.options.map(o => "<option value='" + o.id + "'" + (o.id === orgFace(s, org) ? " selected" : "") + ">" + esc(o.name) + "</option>").join("") +
      "</select></div>").join("") +
    "<div class='row'><button type='button' id='org-font-save' disabled>Save organization default</button>" +
    "<span class='dim' id='org-font-status' role='status'>Loading the current organization default…</span>" +
    "<button type='button' id='org-font-retry' hidden>Retry</button></div>";
}
function wireFontPicker(root){
  const settings = fontSettings();
  root.querySelectorAll("[data-font-key]").forEach(sel => {
    sel.onchange = () => applyFont(settings.find(s => s.key === sel.dataset.fontKey), sel.value);
  });
  const size = root.querySelector("#text-size");
  if (size) size.onchange = () => applyTextSize(size.value);
  root.querySelectorAll("[data-org-font]").forEach(sel => { sel.onchange = () => { sel.dataset.edited = "1"; }; });
  const save = root.querySelector("#org-font-save"), retry = root.querySelector("#org-font-retry");
  if (save) save.onclick = () => saveOrgFont(root, save);
  if (retry) retry.onclick = () => loadOrgFont(root);
  return loadOrgFont(root);
}
// Load the organization default into the picker. Save stays off until it has loaded: saving the
// cached or fallback value would overwrite a default this browser has not seen.
async function loadOrgFont(root){
  const save = root.querySelector("#org-font-save"), status = root.querySelector("#org-font-status"),
    retry = root.querySelector("#org-font-retry");
  if (status) status.textContent = "Loading the current organization default…";
  if (retry) retry.hidden = true;
  const ok = await refreshOrgFont();
  syncFontPicker(root);
  if (save) save.disabled = !ok;
  if (status) status.textContent = ok ? "" : "The current organization default could not be loaded, so it cannot be changed now.";
  if (retry) retry.hidden = ok;
  return ok;
}
// Show a new organization default in the picker: the "Organization default (…)" labels, and the
// admin selects unless the admin has started changing them.
function syncFontPicker(root){
  const org = orgFont();
  for (const s of fontSettings()){
    const opt = root.querySelector("[data-font-key='" + s.key + "'] option[value='org']");
    if (opt) opt.textContent = orgOptionName(s, org);
    const sel = root.querySelector("[data-org-font='" + s.org + "']");
    if (sel && !sel.dataset.edited) sel.value = orgFace(s, org);
  }
}
// The cache records when its value was fetched (or saved), so an older answer cannot replace it.
function cacheOrgFont(v, at){
  localStorage.setItem("pdm_org_font", JSON.stringify({ ui:v.ui, mono:v.mono, at:at }));
}
// Fetch the organization default, keep it for the next page load and apply it now. An answer to a
// request that started before the cached value was stored (a save in this browser) is dropped. On
// failure the cached value (or the system font) stays. Answers whether the value was loaded.
async function refreshOrgFont(){
  const started = Date.now();
  let ok = true;
  try {
    const v = await api("GET", "/settings/reading-font");
    const at = orgFont().at;
    // A cached time in the future (the clock was set back) counts as no time at all.
    if (!(at >= started && at <= Date.now())) cacheOrgFont(v, started);
  } catch (e){ ok = false; }
  applyFonts();
  return ok;
}
async function saveOrgFont(root, btn){
  if (btn.disabled) return;
  const body = {};
  root.querySelectorAll("[data-org-font]").forEach(sel => { body[sel.dataset.orgFont] = sel.value; });
  const label = btn.textContent;
  btn.disabled = true; btn.textContent = "Saving…";
  try {
    cacheOrgFont(await api("PUT", "/settings/reading-font", body), Date.now());
    root.querySelectorAll("[data-org-font]").forEach(sel => { delete sel.dataset.edited; });
    applyFonts(); syncFontPicker(root);
    toast("Organization default font saved", "ok");
  } catch (e){
    toast("Organization default font not saved: " + e.message, "err");
  } finally {
    btn.disabled = false; btn.textContent = label;
  }
}

const GPU_POLICIES = [
  { id:"auto", name:"Auto", desc:"GPU if present, else CPU (default)" },
  { id:"hardware", name:"GPU", desc:"Require the machine GPU" },
  { id:"software", name:"GPU software", desc:"Driver on CPU (llvmpipe)" },
  { id:"cpu", name:"CPU", desc:"SolidCraft CPU rasterizer" }
];
function gpuPickerHTML(cur, canEdit){
  return "<div class='theme-grid'>" + GPU_POLICIES.map(t =>
    "<button type='button' class='theme-card" + (t.id === cur ? " on" : "") + "' data-gpu-id='" + t.id + "'" +
    " aria-pressed='" + (t.id === cur) + "'" + (canEdit ? "" : " disabled") + ">" +
    "<strong>" + esc(t.name) + "</strong><span class='dim'>" + esc(t.desc) + "</span></button>"
  ).join("") + "</div>";
}
function wireGpuPicker(root, canEdit){
  if (!canEdit) return;
  root = root || document;
  const cards = [...root.querySelectorAll("[data-gpu-id]")];
  cards.forEach(b => {
    b.onclick = async () => {
      if (b.classList.contains("on") || b.disabled) return;
      cards.forEach(x => x.disabled = true);
      try {
        const d = await api("PUT", "/settings/gpu-policy", { gpu_policy: b.dataset.gpuId });
        markPicked(root, "data-gpu-id", d.gpu_policy || b.dataset.gpuId);
      } catch(e){ toast("GPU policy not saved: " + e.message, "err"); }
      finally { cards.forEach(x => x.disabled = false); }
    };
  });
}

// ── administration ──────────────────────────────────────────────────────
function usersTable(list, ssoOn){
  if (!list.length) return "<div class='empty'>No users.</div>";
  return "<table><thead><tr><th>User</th><th>Email</th><th>Role</th><th>Status</th><th>Sign-in</th><th>Since</th><th></th></tr></thead><tbody>" +
    list.map(u => "<tr>" +
      "<td><span style='display:inline-flex;gap:8px;align-items:center'>" + userAv(u, !u.active) +
        "<span>" + esc(u.display_name || "—") + "</span></span></td>" +
      "<td class='mono'>" + esc(u.email) + "</td>" +
      "<td>" + esc(u.role) + (u.is_host_admin ? " <span class='dim'>· host admin</span>" : "") + "</td>" +
      "<td class='muted'>" + (u.active ? "Active" : "Disabled") + "</td>" +
      "<td>" + ssoSignInCell(u) + "</td>" +
       "<td class='muted'>" + String(u.created_at || "").slice(0, 10) + "</td>" +
        "<td style='white-space:nowrap'><button class='small' data-edit='" + u.id + "'" + hostLock(u) + ">edit</button> " +
        (userPasswordAllowed(u) ? "<button class='small' data-pw='" + u.id + "'" + hostLock(u) + ">password</button> " : "") +
        (userPasswordAllowed(u) ? "<button class='small' data-link='" + u.id + "'" + hostLock(u) + " title='A one-time link to choose a password'>link</button> " : "") +
        "<button class='small' data-unlock='" + u.id + "'" + hostLock(u) + " title='Clear failed sign-ins and any wait or hold'>unlock</button> " +
        "<button class='small' data-tok='" + u.id + "'" + hostLock(u) + ">＋ token</button> " +
        "<button class='small' data-active='" + u.id + "'" + hostLock(u) + ">" + (u.active ? "Disable" : "Enable") + "</button>" +
        (isHostAdmin() && u.active && u.role === "admin"
          ? " <button class='small' data-hostadm='" + u.id + "'>" + (u.is_host_admin ? "Revoke host admin" : "Make host admin") + "</button>"
          : "") + ssoButtons(u, ssoOn) + "</td>" +
       "</tr>").join("") + "</tbody></table>" +
    (list.some(u => hostLock(u)) ? "<p class='dim'>Only a host admin can change a host admin's account.</p>" : "");
}
function auditTable(list){
  if (!list.length) return "<div class='empty'>No audit events.</div>";
  return "<table><thead><tr><th>When</th><th>Actor</th><th>Action</th><th>Detail</th></tr></thead><tbody>" +
    list.map(ev => {
      // Admins keep the stored event, code and ids included, behind a toggle.
      const raw = JSON.stringify({ action: ev.action, object_type: ev.object_type,
        object_id: ev.object_id, detail: ev.detail }, null, 2);
      return "<tr><td class='muted'>" + fmtDate(ev.at) + "</td>" +
        "<td class='muted'>" + esc(actorName(ev)) + "</td>" +
        "<td>" + capFirst(eventSentence(ev)) + "</td>" +
        "<td class='dim' style='max-width:340px'>" + detailText(formatDetail(ev)) +
        "<details class='rawev'><summary>Raw event</summary><pre class='mono'>" + esc(raw) +
        "</pre></details></td></tr>";
    }).join("") + "</tbody></table>";
}
// Settings card: should a release wait for an approval? (org setting, default off).
// It loads and saves on its own, so it never redraws the rest of the Settings page.
async function releaseApprovalCard(box, canEdit){
  if (!box) return;
  box.innerHTML = "<h2 class='sec'>Release approval</h2><div class='card'><p class='dim'>Loading…</p></div>";
  let on;
  try { on = !!(await api("GET", "/settings/release-approval")).require_approval_on_release; }
  catch(e){
    box.innerHTML = "<h2 class='sec'>Release approval</h2><div class='card'><p>Release approval setting not loaded: " +
      esc(e.message) + "</p><button id='ra-retry'>Try again</button></div>";
    $("ra-retry").onclick = () => releaseApprovalCard(box, canEdit);
    return;
  }
  box.innerHTML = "<h2 class='sec'>Release approval</h2><div class='card'>" +
    "<label><input id='ra-on' type='checkbox'" + (on ? " checked" : "") + (canEdit ? "" : " disabled") +
    " aria-describedby='ra-hint'> Releases need an approval first</label>" +
    "<p class='dim' id='ra-hint'>When on, Release opens an approval request and puts the item in review. " +
    "The request goes to every active editor and admin unless the release names its approvers; the revision is made when it is approved. " +
    "When off, Release makes the revision at once. Default: off.</p>" +
    (canEdit ? "<div class='row'><button id='ra-save'>Save release approval</button>" +
      "<span class='dim' id='ra-state' role='status'></span></div>" : "") + "</div>";
  // The unreleased parts setting (issue #220): a second part of the release approval card.
  // It loads and saves on its own, so it never redraws the rest of the Settings page.
  async function releaseBomPart(part, canEdit){
    if (!part) return;
    part.innerHTML = "<h2 class='sec'>Release checks</h2><div class='card'><p class='dim'>Loading…</p></div>";
    let cfg;
    try { cfg = (await api("GET", "/settings/release-bom")) || {}; }
    catch(e){
      part.innerHTML = "<h2 class='sec'>Release checks</h2><div class='card'><p>Unreleased parts setting not loaded: " +
        esc(e.message) + "</p><button id='rb-retry'>Try again</button></div>";
      $("rb-retry").onclick = () => releaseBomPart(part, canEdit);
      return;
    }
    // An answer from an older server has no skip setting: it counts as off.
    const mode = cfg.release_bom_check === "strict" ? "strict" : "warn";
    const skip = cfg.release_bom_skip_purchased === true;
    const sel = (v) => mode === v ? " selected" : "";
    const dis = canEdit ? "" : " disabled";
    part.innerHTML = "<h2 class='sec'>Release checks</h2><div class='card'>" +
      "<div class='row'><label for='rb-mode'>Unreleased parts in a release</label>" +
      "<select id='rb-mode' aria-describedby='rb-hint'" + dis + ">" +
      "<option value='warn'" + sel("warn") + ">Warn and release</option>" +
      "<option value='strict'" + sel("strict") + ">Refuse a production release</option></select></div>" +
      "<p class='dim' id='rb-hint'>A production release with a part that has no production release, or a part that is not in the PDM, is refused when this is set to refuse. The default is to warn.</p>" +
      "<label><input id='rb-skip' type='checkbox' aria-describedby='rb-skip-hint'" + (skip ? " checked" : "") + dis +
      "> Purchased parts need no production release</label>" +
      "<p class='dim' id='rb-skip-hint'>When on, a purchased part without a production release gives no warning and does not refuse a release. Default: off.</p>" +
      (canEdit ? "<div class='row'><button id='rb-save'>Save unreleased parts setting</button>" +
        "<span class='dim' id='rb-state' role='status'></span></div>" : "") + "</div>";
    const selEl = $("rb-mode"), skipEl = $("rb-skip"), save = $("rb-save"), state = $("rb-state");
    if (!save) return;
    let saved = mode, savedSkip = skip;
    const showChanges = () => {
      state.textContent = selEl.value !== saved || skipEl.checked !== savedSkip ? "Unsaved changes" : "";
    };
    selEl.onchange = showChanges;
    skipEl.onchange = showChanges;
    save.onclick = async () => {
      if (save.disabled) return;
      save.disabled = selEl.disabled = skipEl.disabled = true; save.textContent = "Saving…";
      try {
        const d = await api("PUT", "/settings/release-bom", { release_bom_check: selEl.value, release_bom_skip_purchased: skipEl.checked });
        saved = d.release_bom_check === "strict" ? "strict" : "warn";
        savedSkip = d.release_bom_skip_purchased === true;
        selEl.value = saved;
        skipEl.checked = savedSkip;
        state.textContent = "Saved";
      } catch(e){ toast("Unreleased parts setting not saved: " + e.message, "err"); }
      finally { save.disabled = selEl.disabled = skipEl.disabled = false; save.textContent = "Save unreleased parts setting"; }
    };
  }
  releaseBomPart($("release-bom-check"), canEdit);
  // The required properties of a production release (Settings, Release checks). It loads and saves on
  // its own, in one PUT for the kinds that changed. A server without the capability answers 404: the part shows nothing.
  async function releasePropertiesPart(part, canEdit){
    if (!part) return;
    const kinds = [["part", "Parts"], ["assembly", "Assemblies"], ["drawing", "Drawings"]];
    const modes = [["off", "Do not check"], ["warn", "Warn and release"], ["strict", "Refuse a production release"]];
    const norm = raw => {
      const out = {};
      for (const [k] of kinds){
        const r = (raw && raw[k]) || {};
        out[k] = { mode: modes.some(m => m[0] === r.mode) ? r.mode : "off",
          keys: Array.isArray(r.keys) ? r.keys.map(String) : [] };
      }
      return out;
    };
    let cur, saved, usedKeys = [];
    const showState = () => {
      const st = $("rp-state");
      if (st) st.textContent = JSON.stringify(cur) !== saved ? "Unsaved changes" : "";
    };
    const setMsg = (kind, text) => { const m = $("rp-" + kind + "-msg"); if (m) m.textContent = text; };
    // The datalist offers description first, then the keys that the items use, without duplicates.
    const options = () => {
      const seen = new Set(), out = [];
      for (const key of ["description", ...usedKeys]) if (!seen.has(key)) { seen.add(key); out.push(key); }
      return out.map(key => "<option value='" + esc(key) + "'></option>").join("");
    };
    const renderList = kind => {
      const list = $("rp-" + kind + "-list");
      if (!list) return;
      const keys = cur[kind].keys;
      list.innerHTML = keys.length ? keys.map((key, i) => "<li><span class='mono'>" + esc(key) + "</span>" +
        (canEdit ? " <button type='button' class='small' id='rp-" + kind + "-rm-" + i + "' data-rp-kind='" + kind +
          "' data-rp-index='" + i + "' aria-label='Remove " + esc(key) + "'>Remove</button>" : "") + "</li>").join("")
        : "<li class='dim'>No properties yet.</li>";
    };
    // Adds the typed name to the list of the kind. False when there is none, or it is in the list already.
    const addKey = kind => {
      const input = $("rp-" + kind + "-input");
      const text = input.value.trim();
      if (!text){ setMsg(kind, "Type a property name first."); input.focus(); return false; }
      if (cur[kind].keys.includes(text)){
        input.setAttribute("aria-invalid", "true");
        setMsg(kind, text + " is already in the list.");
        input.focus();
        return false;
      }
      input.removeAttribute("aria-invalid");
      cur[kind].keys.push(text);
      input.value = "";
      renderList(kind); showState();
      setMsg(kind, "Added " + text + ".");
      input.focus();
      return true;
    };
    const draw = () => {
      const dis = canEdit ? "" : " disabled";
      part.innerHTML = "<h2 class='sec'>Required properties</h2><div class='card'>" +
        "<p class='dim' id='rp-hint'>A production release checks that each property in the list has a value. A check-in never asks for one. Default: off.</p>" +
        "<p class='dim' id='rp-kinds-hint'>An assembly is a design that uses other designs. A part is a design that uses none. A drawing is a drawing file.</p>" +
        kinds.map(([k, title]) => "<fieldset id='rp-" + k + "-set'><legend>" + title + "</legend>" +
          "<div class='row'><label for='rp-" + k + "-mode'>When a value is missing</label>" +
          "<select id='rp-" + k + "-mode' aria-describedby='rp-hint'" + dis + ">" +
          modes.map(([v, t]) => "<option value='" + v + "'" + (cur[k].mode === v ? " selected" : "") + ">" + t + "</option>").join("") +
          "</select></div>" +
          "<p class='dim' id='rp-" + k + "-keys-label'>Properties to check</p>" +
          "<ul id='rp-" + k + "-list' aria-labelledby='rp-" + k + "-keys-label'></ul>" +
          (canEdit ? "<form id='rp-" + k + "-form' class='row' novalidate>" +
            "<label for='rp-" + k + "-input'>Property name</label>" +
            "<input id='rp-" + k + "-input' list='rp-" + k + "-opts' autocomplete='off' aria-describedby='rp-" + k + "-msg'>" +
            "<datalist id='rp-" + k + "-opts'>" + options() + "</datalist>" +
            "<button type='submit' id='rp-" + k + "-add'>Add property</button>" +
            "</form>" : "") +
          "<p class='dim' id='rp-" + k + "-msg' role='status'></p></fieldset>").join("") +
        "<div class='row'>" + (canEdit ? "<button id='rp-save'>Save required properties</button>" : "") +
        "<span class='dim' id='rp-state' role='status'></span></div></div>";
      for (const [k] of kinds){
        renderList(k);
        const list = $("rp-" + k + "-list");
        if (list) list.onclick = ev => {
          const b = ev.target && ev.target.closest ? ev.target.closest("button[data-rp-index]") : null;
          if (!b || !canEdit) return;
          const i = Number(b.dataset.rpIndex);
          const removed = cur[k].keys.splice(i, 1)[0];
          renderList(k); showState();
          setMsg(k, "Removed " + removed + ".");
          // The next key moves into this place. With no key left there, the focus goes to the input.
          const next = $("rp-" + k + "-rm-" + i) || $("rp-" + k + "-input");
          if (next) next.focus();
        };
        const sel = $("rp-" + k + "-mode");
        if (sel) sel.onchange = () => { cur[k].mode = sel.value; showState(); };
        const form = $("rp-" + k + "-form");
        if (form) form.onsubmit = ev => { ev.preventDefault(); addKey(k); };
      }
      const save = $("rp-save");
      if (save) save.onclick = async () => {
        if (save.disabled) return;
        // A name that is typed but not added yet is part of what the admin wants to save.
        for (const [k] of kinds) if ($("rp-" + k + "-input").value.trim() && !addKey(k)) return;
        // Only the kinds that changed: a rule that another admin saved after this page loaded stays.
        const before = JSON.parse(saved), changes = {};
        for (const [k] of kinds) if (JSON.stringify(cur[k]) !== JSON.stringify(before[k])) changes[k] = cur[k];
        if (!Object.keys(changes).length){ $("rp-state").textContent = "No changes to save"; return; }
        const lock = on => { save.disabled = on; for (const [k] of kinds) $("rp-" + k + "-set").disabled = on; };
        lock(true); save.textContent = "Saving…";
        try {
          const d = await api("PUT", "/settings/release-properties", changes);
          cur = norm(d); saved = JSON.stringify(cur);
          if (Array.isArray(d && d.used_keys)) usedKeys = d.used_keys;
          for (const [k] of kinds){
            renderList(k);
            const sel = $("rp-" + k + "-mode"); if (sel) sel.value = cur[k].mode;
            const dl = $("rp-" + k + "-opts"); if (dl) dl.innerHTML = options();
          }
          const st = $("rp-state"); if (st) st.textContent = "Saved";
        } catch(e){ toast("Required properties not saved: " + e.message, "err"); }
        finally { lock(false); save.textContent = "Save required properties"; }
      };
    };
    part.innerHTML = "<h2 class='sec'>Required properties</h2><div class='card'><p class='dim'>Loading…</p></div>";
    let raw;
    try { raw = (await api("GET", "/settings/release-properties")) || {}; }
    catch(e){
      if (e.status === 404){ part.innerHTML = ""; return; }
      part.innerHTML = "<h2 class='sec'>Required properties</h2><div class='card'><p>Required properties not loaded: " +
        esc(e.message) + "</p><button id='rp-retry'>Try again</button></div>";
      $("rp-retry").onclick = () => releasePropertiesPart(part, canEdit);
      return;
    }
    cur = norm(raw); saved = JSON.stringify(cur);
    usedKeys = Array.isArray(raw.used_keys) ? raw.used_keys : [];
    draw();
  }
  releasePropertiesPart($("release-properties"), canEdit);
  const cb = $("ra-on"), save = $("ra-save"), state = $("ra-state");
  if (!save) return;
  cb.onchange = () => { state.textContent = cb.checked !== on ? "Unsaved changes" : ""; };
  save.onclick = async () => {
    if (save.disabled) return;
    save.disabled = cb.disabled = true; save.textContent = "Saving…";
    try {
      const d = await api("PUT", "/settings/release-approval", { require_approval_on_release: cb.checked });
      on = !!d.require_approval_on_release;
      cb.checked = on;
      state.textContent = "Saved";
    } catch(e){ toast("Release approval not saved: " + e.message, "err"); }
    finally { save.disabled = cb.disabled = false; save.textContent = "Save release approval"; }
  };
}

// Settings card: should each release make a fixed PDF of each drawing? (org setting, default off).
// Like releaseApprovalCard, it loads and saves on its own.
async function releaseDrawingPdfCard(box, canEdit){
  if (!box) return;
  box.innerHTML = "<h2 class='sec'>Release PDFs</h2><div class='card'><p class='dim'>Loading…</p></div>";
  let on;
  try { on = !!(await api("GET", "/settings/release-drawing-pdf")).release_drawing_pdf; }
  catch(e){
    box.innerHTML = "<h2 class='sec'>Release PDFs</h2><div class='card'><p>Release PDF setting not loaded: " +
      esc(e.message) + "</p><button id='rp-retry'>Try again</button></div>";
    $("rp-retry").onclick = () => releaseDrawingPdfCard(box, canEdit);
    return;
  }
  box.innerHTML = "<h2 class='sec'>Release PDFs</h2><div class='card'>" +
    "<label><input id='rp-on' type='checkbox'" + (on ? " checked" : "") + (canEdit ? "" : " disabled") +
    " aria-describedby='rp-hint'> Make a PDF of each drawing at release</label>" +
    "<p class='dim' id='rp-hint'>When on, each release makes a fixed PDF of each drawing of the release, " +
    "with the release label, kind, date and approver in the title block. " +
    "The released design files do not change. The server needs the SolidCraft CLI. Default: off.</p>" +
    (canEdit ? "<div class='row'><button id='rp-save'>Save release PDFs</button>" +
      "<span class='dim' id='rp-state' role='status'></span></div>" : "") + "</div>";
  const cb = $("rp-on"), save = $("rp-save"), state = $("rp-state");
  if (!save) return;
  cb.onchange = () => { state.textContent = cb.checked !== on ? "Unsaved changes" : ""; };
  save.onclick = async () => {
    if (save.disabled) return;
    save.disabled = cb.disabled = true; save.textContent = "Saving…";
    try {
      const d = await api("PUT", "/settings/release-drawing-pdf", { release_drawing_pdf: cb.checked });
      on = !!d.release_drawing_pdf;
      cb.checked = on;
      state.textContent = "Saved";
    } catch(e){ toast("Release PDFs not saved: " + e.message, "err"); }
    finally { save.disabled = cb.disabled = false; save.textContent = "Save release PDFs"; }
  };
}

// The "Revision scheme" card (Settings): the scheme the organization uses for production
// release labels and the prefix for preliminary labels. An admin's card.
async function revisionSchemeCard(box, canEdit, current){
  if (!box) return;
  if (!current){ box.innerHTML = "<p>Revision settings could not be loaded. Reload Settings to try again.</p>"; return; }
  const scheme = current.scheme;
  const prefix = current.preliminary_prefix;
  const SCHEME_OPTS = [
    ["letters", "Letters (A, B, … Z, AA)"],
    ["numbers", "Numbers (1, 2, 3…)"],
    ["numbers-padded", "Numbers, zero-padded (01, 02…)"],
    ["asme", "ASME style letters (no I/O/Q/S/X/Z)"],
  ];
  box.innerHTML = "<h2 class='sec'>Revision scheme</h2><div class='card'>" +
    "<p class='dim' id='rs-hint'>The next production label follows this scheme. Preliminary labels use " +
    "<b>" + esc(prefix) + "</b>1, <b>" + esc(prefix) + "</b>2 and so on. " +
    "Existing labels are kept when the scheme changes. Default: letters with <b>P</b> prefix.</p>" +
    "<div class='grid2'>" +
    setSelect("rs-scheme", "Production scheme", SCHEME_OPTS, scheme,
      Object.assign({ hint:"How the next production label is written." }, { canEdit })) +
    setInput("rs-prefix", "Preliminary prefix", prefix,
      Object.assign({ hint:"One or more letters, no digit. Default: P." }, { canEdit })) +
    "</div>" +
    (canEdit ? "<div class='row'><button id='rs-save'>Save revision scheme</button>" +
    "<span class='dim' id='rs-state' role='status'></span></div>" : "") + "</div>";
  const schemeSel = $("rs-scheme"), prefixIn = $("rs-prefix"), save = $("rs-save"), state = $("rs-state");
  if (!save) return;
  let changed = false;
  const noteChange = () => { changed = schemeSel.value !== scheme || prefixIn.value !== prefix; state.textContent = changed ? "Unsaved changes" : ""; };
  schemeSel.onchange = noteChange;
  prefixIn.oninput = noteChange;
  save.onclick = async () => {
    if (save.disabled) return;
    const newPrefix = prefixIn.value.trim();
    if (newPrefix === "" || !newPrefix.split("").every(c => (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z'))){
      fieldProblem("rs-prefix", "Enter one or more letters, with no digit.");
      prefixIn.focus();
      return;
    }
    save.disabled = schemeSel.disabled = prefixIn.disabled = true; save.textContent = "Saving…";
    try {
      const d = await api("PUT", "/settings/revision-scheme", {
        scheme: schemeSel.value,
        preliminary_prefix: newPrefix,
      });
      revisionSchemeCard(box, canEdit, d);
      $("rs-state").textContent = "Saved";
    } catch(e){ toast("Revision scheme not saved: " + e.message, "err"); }
    finally { save.disabled = schemeSel.disabled = prefixIn.disabled = false; save.textContent = "Save revision scheme"; }
  };
}
// The "History & retention" card (Settings): how much the vault holds, which versions the
// organization keeps, and the pruning that removes what the policy does not keep. An admin's
// card: the setting, the preview and the pruning are admin actions.
async function retentionCard(box, canEdit){
  if (!box) return;
  if (!canEdit){ box.innerHTML = ""; return; }
  box.innerHTML = "<h2 class='sec'>History &amp; retention</h2><div class='card'><p class='dim'>Loading…</p></div>";
  let d;
  try { d = await api("GET", "/settings/retention"); }
  catch(e){
    box.innerHTML = "<h2 class='sec'>History &amp; retention</h2><div class='card'>" +
      "<p>Retention settings not loaded: " + esc(e.message) + "</p>" +
      "<button id='ret-retry'>Try again</button></div>";
    $("ret-retry").onclick = () => retentionCard(box, canEdit);
    return;
  }
  const usage = d.usage || {};
  const reclaim = usage.unreferenced_bytes
    ? " · <b>" + bytes(usage.unreferenced_bytes) + "</b> reclaimable (" +
      (usage.unreferenced_blobs || 0) + " stored files nothing references)"
    : "";
  box.innerHTML = "<h2 class='sec'>History &amp; retention</h2>" +
    "<div class='card' data-section='retention'>" +
    "<p class='dim'>Storage used: <b>" + bytes(usage.bytes) + "</b> in " + (usage.blobs || 0) +
    " stored files · " + (usage.versions || 0) + " versions" + reclaim + ".</p>" +
    "<div class='grid2'>" +
      setSelect("ret-mode", "Keep", [
        ["all", "Every version"],
        ["last_n", "The last N versions of every item"],
        ["released_plus_last_n", "Released versions plus the last N"],
      ], d.mode || "all", { hint: "Pruning never removes a released version or one still referenced, whatever this is." }) +
      setInput("ret-keep", "N versions kept per item", d.keep == null ? 10 : d.keep,
        { type:"number", inputmode:"numeric", hint:"From 1 to 1000." }) +
    "</div>" +
    "<div class='row' style='margin-top:10px'><button id='ret-save'>Save retention</button>" +
    "<span class='dim' id='ret-state' role='status'></span>" + unsavedHTML() + "</div>" +
    "<div style='margin-top:12px;border-top:1px solid var(--line);padding-top:12px'>" +
    "<p class='dim'>Pruning removes the versions this policy does not keep, then deletes the stored files nothing references anymore. " +
    "Preview it first: it names every version and file the run would remove. Nothing is ever removed that a release, a surviving version, " +
    "a manufacturing record or an open checkout still names.</p>" +
    "<div class='row'><button id='ret-preview'>Preview pruning</button> " +
    "<button id='ret-prune' class='danger'>Prune now</button></div>" +
    "<div id='ret-plan' role='status' aria-live='polite'></div>" +
    "</div></div>";
  // The card rendered after the page's own wiring ran; mark its section dirty the same way.
  wireDirty(box);
  const modeSel = $("ret-mode"), keepIn = $("ret-keep");
  const showKeep = () => {
    const field = keepIn.closest(".modal-field");
    if (field) field.style.display = modeSel.value === "all" ? "none" : "";
  };
  modeSel.addEventListener("change", showKeep);
  showKeep();
  $("ret-save").onclick = () => {
    const mode = modeSel.value;
    const keepRaw = keepIn.value.trim();
    const keepN = Number(keepRaw === "" ? "10" : keepRaw);
    if (mode !== "all" && (!Number.isInteger(keepN) || keepN < 1 || keepN > 1000)){
      fieldProblem("ret-keep", "Enter a whole number from 1 to 1000.");
      keepIn.focus();
      return;
    }
    return saveSection($("ret-save"), "Saving…", "Retention",
      () => api("PUT", "/settings/retention", { mode, keep: keepN })).then(saved => {
        if (!saved) return;
        retentionUsage(saved.usage);
      });
  };
  const planHtml = (p, ran) => {
    const versions = p.versions || [], blobs = p.blobs || [];
    const head = ran
      ? "Removed " + versions.length + " version" + (versions.length === 1 ? "" : "s") + " and " +
        blobs.length + " stored file" + (blobs.length === 1 ? "" : "s") + " · " + bytes(p.bytes_freed) + " freed" +
        (p.storage_errors ? " · " + p.storage_errors + " storage delete" + (p.storage_errors === 1 ? "" : "s") + " failed (logged on the server)" : "") +
        "."
      : "The run would remove " + versions.length + " version" + (versions.length === 1 ? "" : "s") +
        " and " + blobs.length + " stored file" + (blobs.length === 1 ? "" : "s") + " · " +
        bytes(p.bytes_freed) + ".";
    const list = versions.slice(0, 50).map(v =>
      "<li><span class='mono'>" + esc(v.part_number) + "</span> v" + esc(v.seq) +
      " (" + esc(fmtDate(v.committed_at)) + ")</li>").join("");
    return "<p style='margin:8px 0'>" + esc(head) + "</p>" +
      (list ? "<ul style='margin:0;padding-left:18px;max-height:16rem;overflow:auto'>" + list + "</ul>" +
        (versions.length > 50 ? "<p class='dim'>…and " + (versions.length - 50) + " more.</p>" : "") : "") +
      (ran ? "" : "<p class='dim' style='margin-top:8px'>Nothing was removed. Prune now runs it for good.</p>");
  };
  $("ret-preview").onclick = async () => {
    const btn = $("ret-preview"), plan = $("ret-plan");
    btn.disabled = true; btn.textContent = "Reading…";
    try {
      const p = await api("POST", "/settings/retention/prune", { dry_run: true });
      plan.innerHTML = planHtml(p, false);
    } catch(e){ toast("Pruning preview failed: " + e.message, "err"); }
    finally { btn.disabled = false; btn.textContent = "Preview pruning"; }
  };
  $("ret-prune").onclick = async () => {
    const ok = await openModal("Prune now?", [], {
      label:"Prune", busyLabel:"Pruning…", danger:true,
      onSubmit: async () => await api("POST", "/settings/retention/prune", { dry_run: false }),
    }, "<p class='modal-note'>Removes the versions the policy does not keep and deletes the stored files nothing references anymore. " +
      "Released versions and versions still referenced are never removed. This cannot be undone.</p>");
    if (!ok) return;
    $("ret-plan").innerHTML = planHtml(ok, true);
    try { retentionUsage((await api("GET", "/settings/retention")).usage); } catch(e){}
    toast("Pruning finished: " + (ok.versions || []).length + " versions, " + bytes(ok.bytes_freed), "ok");
  };
}
// The usage line of the retention card after a change, so the numbers on screen are the saved ones.
function retentionUsage(usage){
  if (!usage) return;
  const card = $("ret-mode") && $("ret-mode").closest(".card");
  if (!card) return;
  const p = card.querySelector("p.dim");
  if (!p) return;
  const reclaim = usage.unreferenced_bytes
    ? " · <b>" + bytes(usage.unreferenced_bytes) + "</b> reclaimable (" +
      (usage.unreferenced_blobs || 0) + " stored files nothing references)"
    : "";
  p.innerHTML = "Storage used: <b>" + bytes(usage.bytes) + "</b> in " + (usage.blobs || 0) +
    " stored files · " + (usage.versions || 0) + " versions" + reclaim + ".";
}

function genPassword(){
  const c = "abcdefghjkmnpqrstuvwxyzABCDEFGHJKMNPQRSTUVWXYZ23456789";
  let s = "";
  for (let i = 0; i < 12; i++) s += c[Math.floor(Math.random() * c.length)];
  return s;
}
// Role picker options, lowest rank first; each role can also do everything the ones before it can.
function roleOptions(){
  return [
    { value:"viewer", label:"Viewer: reads and comments" },
    { value:"operator", label:"Operator: also records shop floor job progress and inspections" },
    { value:"editor", label:"Editor: also changes items, files, tools and manufacturing records" },
    { value:"admin", label:"Admin: also manages users and settings" }
  ];
}
// The least password length the server takes (`password_min_length` from /me, /auth/login or
// /auth/password-link/check). 4 until the server says otherwise.
function pwMin(){ return (ME && ME.password_min_length) || 4; }
async function addUser(){
  // With SSO on, a new staff account signs in with the company account: the form has no password field.
  const fields = [
    { id:"email", label:"Email", required:true, placeholder:"name@company.com", type:"text" },
    { id:"display_name", label:"Display name", placeholder:"e.g. Jane" },
    { id:"role", label:"Role", type:"select",
      options:roleOptions(), value:"editor" }
  ];
  if (!SSO_ON) fields.push({ id:"password", label:"Password (at least " + pwMin() + " characters)", required:true, type:"password" });
  const f = await openModal("Add user", fields, { label:"Add user", busyLabel:"Adding…", onSubmit: async f => {
    const body = { email: f.email, display_name: f.display_name || null, role: f.role };
    if (!SSO_ON) body.password = f.password;
    await api("POST", "/users", body);
  } }, SSO_ON ? SSO_STAFF_NOTE : undefined);
  if (!f) return;
  toast("User “" + f.email + "” added", "ok");
  render(false);
}
async function inviteUser(){
  const known = new Set(USERS.map(u => String(u.email).toLowerCase()));
  const r = await openModal("Invite user", [
    { id:"email", label:"Email", required:true, placeholder:"name@company.com", type:"text" },
    { id:"display_name", label:"Display name", placeholder:"e.g. Jane" },
     { id:"role", label:"Role", type:"select",
       options:roleOptions(), value:"editor" }
   ], { label:"Send invite", busyLabel:"Sending…", onSubmit: async f => {
     const email = f.email.trim();
     try {
       await api("POST", "/users/invite", { email, display_name: f.display_name || null, role: f.role });
       return { email };
     } catch(e){
       // The email step comes last: a failed send can leave a new account nobody can use.
       const made = known.has(email.toLowerCase()) ? null : await findUserByEmail(email);
       if (!made) throw e;
       return { email, made, err: e };
     }
   } }, SSO_ON ? SSO_STAFF_NOTE : undefined);
  if (!r) return;
  render(false);
  if (r.made) await inviteMailFailed(r.email, r.err, r.made);
  else if (SSO_ON) toast("Invite emailed to " + r.email + ": they sign in with the company account", "ok", 7000);
  else toast("Invite emailed to " + r.email, "ok");
}
// Read the user list rather than the error text to learn whether the account exists.
async function findUserByEmail(email){
  return api("GET", "/users")
    .then(d => (d.users || []).find(u => String(u.email).toLowerCase() === email.toLowerCase()) || null)
    .catch(() => null);
}
async function inviteMailFailed(email, err, user){
  if (user && !userPasswordAllowed(user)){
    await openModal("Invite email not sent", [], "Close",
      "<p><b>" + esc(email) + "</b> was added, but the notice email failed: " + esc(err.detail || err.message) + "</p>" +
      "<p>They sign in with the company account, so they need no password. Fix the mail settings, then tell them to sign in at the portal.</p>");
    return;
  }
  await openModal("Invite email not sent", [], "Close",
    "<p><b>" + esc(email) + "</b> was added, but the invite email failed: " + esc(err.detail || err.message) + "</p>" +
    "<p>They cannot sign in yet. Fix the mail settings, then send a new link from Administration.</p>");
}

async function editUser(u){
  const d = await openModal("Edit user: " + u.email, [
    { id:"display_name", label:"Display name", value:u.display_name || "" },
    { id:"role", label:"Role", type:"select",
      options:roleOptions(), value:u.role },
    { id:"active", label:"Account status", type:"select",
      options:[{value:"true",label:"Active"},{value:"false",label:"Disabled"}], value:String(u.active) }
  ], { label:"Save", busyLabel:"Saving…", onSubmit: f => api("PUT", "/users/" + u.id, {
    display_name: f.display_name, role: f.role, active: f.active === "true"
  }) });
  if (!d) return;
  if (u.id === myId()){
    ME.user = d.user;
    if (!d.user.active){ await signout(); return; }
  }
  toast("User “" + u.email + "” updated", "ok");
  render(false);
}
// Grant or revoke host admin (shown to host admins only; the server refuses the last one).
// The row's new label is the confirmation; errors stay in the dialog.
async function toggleHostAdmin(u){
  const grant = !u.is_host_admin, self = u.id === myId();
  const ok = await openModal(grant ? "Make " + u.email + " a host admin?" : "Revoke host admin from " + u.email + "?", [],
    { label: grant ? "Make host admin" : "Revoke host admin", busyLabel: grant ? "Granting…" : "Revoking…", danger: !grant,
      onSubmit: async () => { await api("PUT", "/users/" + u.id + "/host-admin", { host_admin: grant }); return true; } },
    "<p class='modal-note'>" + (grant
      ? "Host admins change what every organization on this server shares (CAD CLI, web editor, Dutchman channel, GPU policy) and can make other admins host admins."
      : "They stay an admin of their organization." + (self ? " This is your account: you will no longer be able to change server-wide settings." : "")) + "</p>");
  if (!ok) return;
  if (!grant && self) ME.host_admin = false;
  render(false);
}
// Admin: clear a user's failed sign-ins and any wait or hold.
async function unlockSignIn(u){
  const who = u.display_name || u.email;
  try {
    const r = await api("DELETE", "/users/" + u.id + "/sign-in-lock");
    toast(r && r.cleared ? "Sign-in unlocked for " + who : "No failed sign-ins for " + who, "ok");
  } catch(e){ toast("Unlock: " + e.message, "err"); }
}
async function toggleUserActive(u){
  const active = !u.active;
  if (!active && !confirm("Disable account for " + u.email + "? Sign-in and existing API tokens will be blocked until the account is enabled again." +
    (u.id === myId() ? " This is your account. You will be signed out." : ""))) return;
  try {
    await api("PUT", "/users/" + u.id, { active });
    toast("Account “" + u.email + "” " + (active ? "enabled" : "disabled"), "ok");
    if (!active && u.id === myId()) { await signout(); return; }
    render(false);
  } catch(e){ toast("Could not change the account status: " + e.message, "err"); }
}
async function giveToken(u){
  const d = await openModal("Create API token: " + u.email, [
    { id:"name", label:"Token name", value:"web" }
  ], { label:"Create", busyLabel:"Creating…", onSubmit: f =>
    api("POST", "/users/" + u.id + "/tokens", { name: f.name || "web" }) });
  if (!d) return;
  openModal("API token for " + u.email, [
    { id:"tok", label:"Share this token now. The portal shows it only once.", type:"textarea", value: d.token }
  ], "Done");
}

// ── account: user menu + password change / reset ────────────────────────
// Opened from the account button at the foot of the sidebar (and the account button in the top bar
// on narrow screens). A token session has no password or settings of its own: it gets Sign out only.
function showUserMenu(ev){
  ev.stopPropagation();
  const trigger = ev.currentTarget, m = $("kebabmenu");
  if (!m.classList.contains("hidden") && m._trigger === trigger){ hideKebab(); return; }
  hideCtx();
  const entries = ME && ME.user ? [
    ...(myPasswordAllowed() ? [{ label: "Change password", act: () => changePassword() }] : []),
    { label: "Change appearance", act: () => {
      if ($("sidebar").classList.contains("open")) setNavDrawer(false, document, false);
      go("settings"); } },
    { label: "Arrange my menu", act: () => {
      if ($("sidebar").classList.contains("open")) setNavDrawer(false, document, false);
      go("menu"); } },
    "sep",
    { label: "Sign out", danger: true, act: () => signout() },
  ] : [{ label: "Sign out", danger: true, act: () => signout() }];
  showMenu(m, entries, trigger, menu => {
    const r = trigger.getBoundingClientRect();
    const left = Math.max(6, Math.min(r.left, innerWidth - menu.offsetWidth - 6));
    let top = r.bottom + 4;
    if (top + menu.offsetHeight > innerHeight - 6) top = Math.max(6, r.top - menu.offsetHeight - 4);
    menu.style.left = left + "px";
    menu.style.top = top + "px";
  });
  // The button says whether its menu is open. Any way the menu closes, or another menu takes its
  // place, sets it back.
  trigger.setAttribute("aria-expanded", "true");
  const watch = new MutationObserver(() => {
    if (!m.classList.contains("hidden") && m._trigger === trigger) return;
    trigger.setAttribute("aria-expanded", "false");
    watch.disconnect();
  });
  watch.observe(m, { attributes:true, attributeFilter:["class"], childList:true });
}

async function changePassword(){
  if (!ME.user) return;
  const f = await openModal("Change password: " + myName(), [
    { id:"current", label:"Current password", required:true, type:"password" },
    { id:"new", label:"New password (at least " + pwMin() + " characters)", required:true, type:"password" },
    { id:"confirm", label:"Confirm new password", required:true, type:"password" }
  ], { label:"Change password", busyLabel:"Changing…", onSubmit: async f => {
    if (f.new !== f.confirm)
      throw Object.assign(new Error("The new passwords do not match. Type the same password in both fields."), { field:"confirm" });
    // Raw fetch: api() treats a 401 as an ended session and asks to sign in again,
    // which is wrong when only the current password is wrong.
    let r;
    try {
      r = await fetch("/me/password", {
        method: "POST",
        headers: { "Authorization": "Bearer " + TOKEN, "Content-Type": "application/json" },
        body: JSON.stringify({ current: f.current, new: f.new })
      });
    } catch(e){ throw new Error("Could not reach the server, so check that it is running."); }
    if (!r.ok){
      let msg = "HTTP " + r.status;
      const d = await r.json().catch(() => null);
      if (d && d.error) msg = typeof d.error === "string" ? d.error : (d.error.message || msg);
      throw new Error("Could not change the password: " + msg);
    }
  } });
  if (!f) return;
  toast("Password changed", "ok");
}

// Copy text to the clipboard; falls back to selecting the field where the Clipboard API
// is missing (plain-http hosts). Resolves true when the text was copied.
async function copyText(text, field){
  try { await navigator.clipboard.writeText(text); return true; }
  catch(e){
    if (!field) return false;
    field.focus(); field.select();
    try { return document.execCommand("copy"); } catch(_){ return false; }
  }
}
// Show / Hide and Copy buttons for a password field in a dialog.
function wireSecretField(field, showBtn, copyBtn){
  if (!field) return;
  if (showBtn) showBtn.onclick = () => {
    const hide = field.type === "text";
    field.type = hide ? "password" : "text";
    showBtn.textContent = hide ? "Show" : "Hide";
    showBtn.setAttribute("aria-pressed", String(!hide));
  };
  if (copyBtn) copyBtn.onclick = async () => {
    // The fallback selects the text, which a password field does not allow: show it first.
    const viaApi = await copyText(field.value, null);
    if (!viaApi && field.type === "password" && showBtn) showBtn.onclick();
    const ok = viaApi || await copyText(field.value, field);
    copyBtn.textContent = ok ? "Copied" : "Copy";
    if (!ok) toast("Not copied. The password is selected: copy it with Ctrl+C (Cmd+C on a Mac).", "err");
    else setTimeout(() => { copyBtn.textContent = "Copy"; }, 2000);
  };
}
function secretFieldHTML(id, label, value, editable){
  return "<div class='modal-field'><label for='" + id + "'>" + esc(label) + "</label>" +
    "<div class='row' style='margin:0;flex-wrap:nowrap'><input id='" + id + "' type='text' class='mono' spellcheck='false' autocomplete='off'" +
    (editable ? " required minlength='4'" : " readonly") + " value='" + esc(value) + "' style='flex:1'>" +
    "<button type='button' class='small' id='" + id + "-show' aria-pressed='true'>Hide</button>" +
    "<button type='button' class='small' id='" + id + "-copy'>Copy</button></div></div>";
}

// Admin: set a brand-new password for any user (no current password needed). The
// generated password is shown so it can be shared; the admin may type another instead.
async function resetPassword(u){
  const who = u.display_name || u.email;
  let field = null;
  const pending = openModal("Reset password for " + who, [],
    { label:"Reset password", busyLabel:"Resetting…", onSubmit: async () => {
      const pw = field.value;
      await api("POST", "/users/" + u.id + "/password", { password: pw });
      return { pw };
    } },
    secretFieldHTML("rp-new", "New password (at least " + pwMin() + " characters)", genPassword(), true) +
    "<p class='dim'>A password was generated for you. You can type your own instead.</p>");
  field = $("rp-new");
  wireSecretField(field, $("rp-new-show"), $("rp-new-copy"));
  const r = await pending;
  if (!r || !r.pw) return;
  const pw = r.pw;
  const done = openModal("New password for " + who, [], "Done",
    "<p>Share it with " + esc(who) + " securely. It is not shown again.</p>" +
    secretFieldHTML("rp-done", "New password", pw, false));
  wireSecretField($("rp-done"), $("rp-done-show"), $("rp-done-copy"));
  await done;
}
// ── one-time password links ─────────────────────────────────────────────
// The token is in the address fragment (#pw=...). Browsers don't send the fragment to the server.
// It is taken out of the address at once, before the hash router reads the address.
function takePasswordLinkToken(){
  const h = location.hash || "";
  if (!h.startsWith("#pw=")) return null;
  history.replaceState(null, "", location.pathname + location.search);
  try { return decodeURIComponent(h.slice(4)); } catch(e){ return h.slice(4); }
}
async function linkPost(path, body){
  const r = await fetch(path, { method:"POST", headers:{ "Content-Type":"application/json" }, body: JSON.stringify(body) });
  const d = await r.json().catch(() => ({}));
  if (!r.ok){
    const err = new Error((d.error && d.error.message) || ("HTTP " + r.status));
    err.code = d.error ? d.error.code : undefined;
    throw err;
  }
  return d;
}
// Choose a password with a link: first whose link it is, then the password. The server checks the
// password before it uses the link. Nobody is signed in: the person signs in with the new password.
async function passwordLinkPage(token){
  let info;
  try { info = await linkPost("/auth/password-link/check", { token }); }
  catch(e){ toast(e.message, "err", 12000); return "unusable"; }
  for (;;){
    const f = await openModal((info.purpose === "invite" ? "Welcome: choose your password" : "Choose a new password") + " for " + info.email, [
      { id:"new", label:"New password (at least " + (info.password_min_length || 4) + " characters)", required:true, type:"password" },
      { id:"confirm", label:"Confirm new password", required:true, type:"password" }
    ], "Set password");
    if (!f) return "cancelled";
    if (f.new !== f.confirm){ toast("The passwords don't match", "err"); continue; }
    try {
      await linkPost("/auth/password-link", { token, password: f.new });
      toast("Password set. Sign in with it.", "ok", 8000);
      const em = $("login_email"); if (em) em.value = info.email;
      return "set";
    } catch(e){
      toast(e.message, "err", 10000);
      if (e.code === "link_unusable") return "unusable";
    }
  }
}
// Admin: a one-time link for a user to choose a password. It is mailed, or shown to pass on by hand.
async function passwordLink(u){
  const who = u.display_name || u.email;
  const f = await openModal("Password link for " + who, [
    { id:"how", label:"How", type:"select", value:"send", options:[
      { value:"send", label:"Email it to " + u.email },
      { value:"show", label:"Show it here, to pass on yourself" }] }
  ], "Make link");
  if (!f) return;
  try {
    const r = await api("POST", "/users/" + u.id + "/password-link", { send: f.how === "send" });
    if (r.link) await openModal("One-time link for " + who, [
      { id:"link", label:"Works once, until " + fmtDate(r.expires_at) + ". Making another voids it.", value:r.link }], "Done");
    else toast("Link emailed to " + u.email + ". It works until " + fmtDate(r.expires_at), "ok", 7000);
  } catch(e){ toast("Password link: " + e.message, "err", 8000); }
}

// ── system (server + bundled SolidCraft CLI + infrastructure) ────────────
function fmtUptime(sec){
  if (sec == null) return "—";
  sec = Math.floor(sec);
  const d = Math.floor(sec / 86400); sec -= d * 86400;
  const h = Math.floor(sec / 3600); sec -= h * 3600;
  const m = Math.floor(sec / 60); sec -= m * 60;
  const p = [];
  if (d) p.push(d + "d"); if (h) p.push(h + "h"); if (m) p.push(m + "m");
  p.push(sec + "s");
  return p.join(" ");
}
// The vault folder check result as one cell (System › Infrastructure, host admins). The
// report comes from GET /system-info; null means the check never ran (or storage is S3).
function vaultCheckLine(rep){
  if (!rep) return "<span class='dim'>not run yet</span>";
  const checks = rep.checks || [];
  const bad = checks.filter(c => c.status === "fail").length;
  const warned = checks.filter(c => c.status === "warn").length;
  if (!bad && !warned) return "<span style='color:var(--ok)'>OK</span>";
  if (bad) return "<span style='color:var(--err)'>" + bad + " problem" + (bad === 1 ? "" : "s") + "</span>";
  return "<span style='color:var(--warn)'>" + warned + " warning" + (warned === 1 ? "" : "s") + "</span>";
}

// The failed and warned checks of the vault folder report, listed under the Infrastructure
// table. Empty when everything passed or nothing ran.
function vaultCheckDetails(rep){
  if (!rep) return "";
  const issues = (rep.checks || []).filter(c => c.status !== "pass");
  if (!issues.length) return "";
  return "<div class='dim' style='margin-top:6px'>" +
    issues.map(c => "<div>[" + (c.status === "fail" ? "FAIL" : "WARN") + "] " +
      esc(c.name) + " — " + esc(c.detail) + "</div>").join("") +
    "</div>";
}


// A short "how long ago" for timestamps already subtracted from now, in seconds.
function fmtAgo(sec){
  if (sec == null || !isFinite(sec) || sec < 0) return "—";
  return fmtUptime(sec);
}
function viewSystem(v){
  v.innerHTML =
    "<div class='head'><h2>System</h2>" +
    "<span class='dim muted'>PDM server · bundled SolidCraft CLI · infrastructure</span>" +
    "<div class='grow'></div><button id='sys-refresh' class='primary'>⟳ Refresh</button></div>" +
    "<div class='skel'><span class='spinner'></span> loading…</div>";
  const load = async () => {
    try {
      const [d, cad, scweb, dm, ac] = await Promise.all([
        api("GET", "/system-info"),
        api("GET", "/settings/cad-cli").catch(() => ({})),
        api("GET", "/settings/solidcraft-web").catch(() => ({})),
        api("GET", "/settings/dutchman").catch(() => ({})),
        api("GET", "/settings/artcraft").catch(() => ({}))
      ]);
      const row = (k, val) =>
        "<tr><td class='dim'>" + k + "</td><td class='mono'>" +
        (val == null ? "—" : esc(String(val))) + "</td></tr>";
      // The server's answer decides, so a stale role in this browser shows nothing extra.
      const host = d.host_details === true;
      const hostDis = host ? "" : " disabled";
      // ── Bundled tools: Install switch, repository, version ─────────────
      // Each tool card gets the same controls (a host admin changes them,
      // everyone else reads): the Install switch, an editable owner/repo
      // field with a link to its releases and a reset, the version menu, and
      // the buttons. An env var that is set locks its field and the Install
      // switch, and the panel shows the variable's name.
      const envNote = name => "<span class='dim'> " + esc(name) + " locks this for this deployment</span>";
      // The installed cell: the version, where the installed build came from,
      // and the badge when it doesn't match the settings or a newer release exists.
      // `note` replaces the plain "not installed" (Dutchman explains its on-demand pull).
      const toolInstalled = (o, note) => {
        const ver = o.installed
          ? esc(String(o.installed))
          : "<span class='dim'>" + esc(note || "not installed") + "</span>";
        const prov = o.provenance && (o.provenance.tag || o.provenance.repo)
          ? " · " + [o.provenance.tag, o.provenance.repo].filter(Boolean).map(esc).join(" · ")
          : "";
        const badge = o.needs_install
          ? " · <span style='color:var(--warn)'>Needs install</span>"
          : o.update_available
            ? " · <span style='color:var(--ok)'>Update available</span>"
            : "";
        return ver + prov + badge;
      };
      const toolControls = (key, tool, o, offNote) => {
        const lock = o.locked_by_env || {};
        const envOff = !!o.auto_update_env_off;
        const envVar = o.update_env || "env";
        const versions = (o.versions || o.channels || []).map(c =>
          "<option value='" + esc(c.value) + "'" +
          (c.value === o.version ? " selected" : "") +
          ">" + esc(c.label || c.value) + "</option>").join("");
        return "<div class='row'><label for='" + key + "-install'><input type='checkbox' id='" + key +
          "-install'" + (o.enabled !== false ? " checked" : "") +
          (hostDis || (envOff ? " disabled" : "")) + "> Install</label>" +
          (envOff ? "<span class='dim'> " + esc(envVar) +
            " keeps this deployment from downloading the tool</span>" : "") + "</div>" +
          "<p class='dim'>" + esc(offNote) + "</p>" +
          "<div class='row'><label for='" + key + "-repo'>Repository</label>" +
          "<input id='" + key + "-repo' class='mono' style='width:220px' spellcheck='false' " +
          "placeholder='owner/repo' data-upstream='" + esc(o.default_repo || "") +
          "' value='" + esc(o.repo || "") + "'" +
          (lock.repo ? " disabled title='" + esc(lock.repo) + " locks the repository'>" : hostDis) + "> " +
          "<a class='dim' href='https://github.com/" + esc(o.repo || "") +
          "/releases' target='_blank' rel='noreferrer'>releases ↗</a>" +
          (host && !lock.repo
            ? " <button id='" + key + "-repo-reset'>Reset to upstream</button> " +
              "<button id='" + key + "-repo-save' class='primary'>Save repository</button>"
            : "") +
          (lock.repo ? envNote(lock.repo) : "") + "</div>" +
          "<p class='dim' style='color:var(--warn)'>The server downloads and runs binaries " +
          "from this repository.</p>" +
          "<div class='row'><label for='" + key + "-version'>Version</label>" +
          "<select id='" + key + "-version'" +
          (lock.version ? " disabled title='" + esc(lock.version) + " locks the version'>" : hostDis) +
          ">" + versions + "</select>" +
          (lock.version ? envNote(lock.version) : "") + "</div>" +
          "<div class='row'><button id='" + key + "-install-btn' class='primary'" +
          (o.enabled === false
            ? " disabled title='The Install switch is off'"
            : envOff
              ? " disabled title='" + esc(envVar) +
                " keeps this deployment from downloading the tool'"
              : hostDis) +
          ">Install now</button> " +
          "<button id='" + key + "-remove-btn'" + hostDis + ">Remove installed files</button></div>";
      };
      const pdm = d.pdm || {}, cli = d.solidcraft_cli || {}, pg = d.postgres || {},
            st = d.storage || {}, c = d.counts || {}, gpu = d.gpu || {},
            workers = Array.isArray(d.workers) ? d.workers : [];
      const survey = gpu.survey || {};
      const chosen = survey.chosen || {};
      const lands = survey.lands_on || survey.renderer || chosen.name || null;
      v.innerHTML =
        "<div class='head'><h2>System</h2>" +
        "<span class='dim muted'>PDM server · bundled SolidCraft CLI · infrastructure</span>" +
        "<div class='grow'></div><button id='sys-refresh' class='primary'>⟳ Refresh</button></div>" +
        "<div class='grid2'>" +
        "<div class='card'><h2 class='sec'>PDM server</h2><table>" +
          // The product name stays here when an organization brands the portal, so support can see what runs (guideline B5).
          "<tr><td class='dim'>Product</td><td>Foundry PDM</td></tr>" +
          row("Package version", pdm.version) +
          row("Build", pdm.build) +
          // The PDM's own release host (private): host admins only, so the row appears for them only.
          (pdm.releases_url
            ? "<tr><td class='dim'>Repository</td><td class='mono'><a href='" + esc(pdm.releases_url) +
              "' target='_blank' rel='noopener'>" + esc(pdm.releases_url) + "</a>" +
              (host ? " <button id='pdm-repo-edit'>Change repository</button>" : "") + "</td></tr>"
            : "") +
          "<tr><td class='dim'>Update</td><td class='mono'>" +
            (pdm.update_available
              ? (pdm.releases_url
                ? "<a href='" + esc(pdm.releases_url) + "' target='_blank' rel='noopener'>available " +
                  esc(String(pdm.latest != null ? pdm.latest : "?")) + "</a>"
                : "available " + esc(String(pdm.latest != null ? pdm.latest : "?")))
              : (pdm.latest != null ? "up to date" : "—")) +
          "</td></tr>" +
          row("Git commit", pdm.commit) + row("Built at", pdm.built_at) +
          (host ? row("Uptime", fmtUptime(d.uptime_seconds)) : "") + "</table></div>" +
        "<div class='card'><h2 class='sec'>SolidCraft CAD CLI</h2><table>" +
          "<tr><td class='dim'>Installed</td><td class='mono'>" + toolInstalled(cad) + "</td></tr>" +
          (host ? row("Binary path", cli.path) : "") +
          (host ? row("GitHub latest", cad.latest || "—") : "") +
          "</table>" +
          (cli.present ? "" : "<p class='dim'>Not bundled, so the worker skips CAD jobs</p>") +
          (cli.error ? "<p class='dim errtext'>" + esc(cli.error) + "</p>" : "") +
          toolControls("cli", "cad-cli", cad,
            "The engine the worker drives for analysis, previews and CAD restatement. " +
            "With Install off the server never downloads or updates it, and those jobs stop.") +
          hostOnlyNote(host) +
          "</div>" +
        "<div class='card'><h2 class='sec'>Dutchman (feature-tree converter)</h2><table>" +
          "<tr><td class='dim'>Installed</td><td class='mono'>" +
            toolInstalled(dm, dm.settings ? "Not installed. The server gets it when a job needs it." : null) +
          "</td></tr>" +
          (host ? row("Binary path", dm.path) : "") +
          "</table>" +
          (dm.error ? "<p class='dim errtext'>" + esc(dm.error) + "</p>" : "") +
          toolControls("dm", "dutchman", dm,
            "Decodes native CAD (Fusion, Inventor, SolidWorks, FreeCAD, CATIA, Rhino, " +
            "ACIS, STEP, Onshape bundles) into SolidCraft designs with editable feature history. " +
            "With Install off the server never downloads or updates it, and Onshape import " +
            "and Convert to SolidCraft stop working.") +
          hostOnlyNote(host) +
          "<h2 class='sec' style='margin-top:12px'>Conversion settings (this organization)</h2>" +
          "<div class='row'><label for='dm-preset'>Preset</label>" +
          "<select id='dm-preset'>" + ["fast","standard","full"].map(p =>
            "<option value='" + p + "'" + ((dm.settings||{}).preset === p ? " selected" : "") + ">" + p + "</option>").join("") +
          "</select>" +
          "<label for='dm-parts'>Part positions</label>" +
          "<select id='dm-parts'>" + ["smart","last-shown","first-placed"].map(p =>
            "<option value='" + p + "'" + ((dm.settings||{}).part_positions === p ? " selected" : "") + ">" + p + "</option>").join("") +
          "</select></div>" +
          "<div class='row'><label for='dm-verify'><input type='checkbox' id='dm-verify'" +
            (((dm.settings||{}).verify !== false) ? " checked" : "") + "> Verify history in SolidCraft</label>" +
          "<label for='dm-timeout'>Timeout (s, 0 = 1800)</label>" +
          "<input id='dm-timeout' type='number' min='0' max='7200' step='60' style='width:90px' value='" +
            ((dm.settings||{}).timeout_secs || 0) + "'></div>" +
          "<div class='row'><label for='dm-onshape-calls'>Onshape fetch calls (0 = 200)</label>" +
          "<input id='dm-onshape-calls' type='number' min='0' max='10000' step='10' style='width:110px' value='" +
            ((dm.settings||{}).onshape_max_calls || 0) + "'></div>" +
          "<div class='row'><button id='dm-save'>Save conversion settings</button></div>" +
          "</div>" +
        "<div class='card'><h2 class='sec'>SolidCraft web editor</h2><table>" +
          "<tr><td class='dim'>Installed</td><td class='mono'>" + toolInstalled(scweb) + "</td></tr>" +
          (host ? row("GitHub latest", scweb.latest) : "") +
          "</table>" +
          (scweb.error ? "<p class='dim errtext'>" + esc(scweb.error) + "</p>" : "") +
          toolControls("scweb", "solidcraft-web", scweb,
            "Serves “Edit in SolidCraft web” from the portal origin; open editors pick up a " +
            "new build on the next open. With Install off the server never downloads or updates " +
            "it, and “Edit in SolidCraft web” stops.") +
          hostOnlyNote(host) +
          "</div>" +
         "<div class='card'><h2 class='sec'>ArtCraft editors (PdfCraft / CadCraft)</h2>" +
           (ac.error ? "<p class='dim errtext'>" + esc(ac.error) + "</p>" : "") +
           // Each editor is its own tool: its own record, repo and version.
           (ac.editors || []).map(e =>
             "<h2 class='sec' style='margin-top:12px'>" + esc(String(e.name || e.app)) + "</h2>" +
             "<table>" +
             "<tr><td class='dim'>Installed</td><td class='mono'>" +
               toolInstalled(e, e.installed ? null : "unmarked (image pin)") + "</td></tr>" +
             (host && e.dir ? row("Directory", e.dir) : "") +
             "</table>" +
             toolControls("craft-" + e.app, e.app, e,
               "The editor served to “Edit in …” windows; open editors pick up a new build on " +
               "the next open. With Install off the server never downloads or updates it, and " +
               "the editor button stops.")
           ).join("") +
           hostOnlyNote(host) +
           "</div>" +
         "<div class='card'><h2 class='sec'>Preview renderer</h2><table>" +
          row("Policy", gpu.policy) +
          (host
            ? row("Lands on", lands) +
              row("Adapter", chosen.name || chosen.adapter || chosen.info || null) +
              row("Backends", Array.isArray(survey.backends) ? survey.backends.join(", ") : survey.backends)
            : "") +
          "</table>" +
          (host ? "" : hostSeeNote("which hardware the renderer uses")) +
          (gpu.error ? "<p class='dim errtext'>" + esc(gpu.error) + "</p>" : "") + "</div>" +
        // Workers (issue #135): who claims the job queue — a worker on another
        // server or container registers itself here. Host admins only.
        "<div class='card'><h2 class='sec'>Workers</h2>" +
          (host
            ? (workers.length
                ? "<table>" + workers.map(w => {
                    const ago = w.last_seen
                      ? fmtAgo((Date.now() - Date.parse(w.last_seen)) / 1000)
                      : "—";
                    const kinds = Array.isArray(w.kinds) && w.kinds.length
                      ? w.kinds.join(", ")
                      : "every job kind";
                    return "<tr><td class='dim'>" + esc(String(w.name || "?")) +
                      (w.online === false ? " <span class='dim'>(last beat " + esc(ago) + ")</span>" : "") +
                      "</td><td class='mono'>" +
                      (w.online === false ? "<span class='dim'>offline</span>" : "<span style='color:var(--ok)'>online</span>") +
                      " · " + esc(kinds) +
                      " · " + (w.running || 0) + " running" +
                      (w.build ? " · " + esc(String(w.build)) : "") +
                      (w.host ? " · " + esc(String(w.host)) : "") +
                      "</td></tr>";
                  }).join("") + "</table>"
                : "<p class='dim'>No worker has checked in yet.</p>")
            : hostSeeNote("which workers claim jobs and where they run")) +
          "<p class='dim'>Background jobs run on workers. A worker on another server or " +
          "container checks in here (PDM_WORKER_NAME) and can take chosen job kinds " +
          "(PDM_WORKER_KINDS), so heavy work such as Dutchman conversions runs away from the " +
          "server — see docs/remote-workers.md.</p>" +
          "</div>" +
        "<div class='card'><h2 class='sec'>Infrastructure</h2>" +
          (host
            ? "<table>" +
              row("PostgreSQL", pg.version ? pg.version + (pg.ok === false ? " (offline)" : "") : "—") +
              row("Object storage", st.kind || "—") +
              row("Storage endpoint", st.endpoint || "—") +
              row("Bucket", st.bucket || "—") +
              (st.kind === "local" ? row("Vault folder", st.local_path || "—") : "") +
              (st.kind === "local" ? row("Vault check", vaultCheckLine(st.vault_check)) : "") + "</table>" +
              (st.kind === "local" ? vaultCheckDetails(st.vault_check) : "") +
              (st.kind === "local"
                ? "<div class='row'><button id='vault-check' class='primary'" + hostDis + ">Check vault folder</button></div>" +
                  "<p class='dim'>Checks the folder before the server writes to it: permissions, writes, " +
                  "interprocess locking, atomic replacement and cloud-sync compatibility. Failed checks " +
                  "block uploads until the folder is fixed and re-checked." + hostOnlyNote(host)
                : "")
            : hostSeeNote()) + "</div>" +
        "<div class='card'><h2 class='sec'>Counts</h2><table>" +
          (host ? row("Organizations", c.organizations) + row("Users", c.users) : "") +
          row("Projects (this organization)", c.projects) + row("Items (this organization)", c.items) +
          row("Files (this organization)", c.files) + row("Revisions (this organization)", c.revisions) + "</table>" +
          (host ? "" : hostSeeNote("the server-wide counts")) + "</div>" +
        "</div>";
      $("sys-refresh").onclick = load;
      if (host && pdm.releases_url) $("pdm-repo-edit").onclick = async () => {
        const saved = await openModal("PDM release repository", [
          { id:"repo", label:"Owner/repo or repository URL on this Gitea server",
            value:pdm.repo_override || "", placeholder:pdm.default_repo }
        ], { label:"Save repository", busyLabel:"Saving…",
          onSubmit: fields => api("PUT", "/settings/pdm-release-repo", { repo:fields.repo })
        }, "<p class='dim'>Applies to the whole server. Leave blank to use the deployment default.</p>");
        if (saved) {
          toast("PDM release repository saved", "ok");
          load();
        }
      };
      const vchk = $("vault-check");
      if (vchk) vchk.onclick = async () => {
        vchk.disabled = true; vchk.textContent = "Checking…";
        try {
          const r = await api("POST", "/host/vault-check", {});
          const checks = r.checks || [];
          const bad = checks.filter(c => c.status === "fail").length;
          const warned = checks.filter(c => c.status === "warn").length;
          if (!bad && !warned) toast("Vault folder is ready", "ok");
          else if (bad) toast("Vault folder: " + bad + " problem(s), " + warned + " warning(s)", "err");
          else toast("Vault folder: " + warned + " warning(s)", "ok");
          load();
        } catch(e){ toast("Vault check: " + e.message, "err"); vchk.disabled = false; vchk.textContent = "Check vault folder"; }
      };
      // ── Tool controls wiring ───────────────────────────────────────────
      // The version menu of a tool, reloaded from its repo after the repo
      // changes (the menu lists what that repo actually publishes).
      const refreshVersions = async (key, tool) => {
        const sel = $(key + "-version");
        if (!sel) return;
        try {
          const r = await api("GET", "/settings/tools/" + tool + "/versions");
          const cur = sel.value;
          sel.innerHTML = (r.versions || [])
            .map(v => "<option value='" + esc(v.value) + "'>" + esc(v.label || v.value) + "</option>")
            .join("");
          if (Array.from(sel.options).some(op => op.value === cur)) sel.value = cur;
        } catch(e){ /* keep the menu that is there */ }
      };
      const wireTool = (key, tool) => {
        const inst = $(key + "-install");
        if (inst && !inst.disabled) inst.onchange = async () => {
          try {
            await api("PUT", "/settings/tools/" + tool, { enabled: inst.checked });
            toast(tool + (inst.checked ? " install on" : " install off"), "ok");
            load();
          } catch(e){ toast(tool + " install: " + e.message, "err"); inst.checked = !inst.checked; }
        };
        const reset = $(key + "-repo-reset");
        if (reset) reset.onclick = () => {
          const input = $(key + "-repo");
          if (input) input.value = input.dataset.upstream || "";
        };
        const save = $(key + "-repo-save");
        if (save) save.onclick = async () => {
          const input = $(key + "-repo");
          if (!input) return;
          save.disabled = true;
          try {
            await api("PUT", "/settings/tools/" + tool, { repo: input.value.trim() });
            toast("Repository saved", "ok");
            await refreshVersions(key, tool);
            load();
          } catch(e){
            // Keep what was typed: the error names why the repo was refused.
            toast("Repository: " + e.message, "err");
            save.disabled = false;
          }
        };
        const version = $(key + "-version");
        if (version && !version.disabled) version.onchange = async () => {
          version.disabled = true;
          try {
            await api("PUT", "/settings/tools/" + tool, { version: version.value });
            toast("Version " + version.value + " — the server installs it now", "ok");
            load();
          } catch(e){ toast("Version: " + e.message, "err"); version.disabled = false; }
        };
        const install = $(key + "-install-btn");
        if (install && !install.disabled) install.onclick = async () => {
          install.disabled = true; install.textContent = "Installing…";
          try {
            const r = await api("POST", "/settings/tools/" + tool + "/install", {});
            toast(r.installed ? tool + " " + r.installed : tool + " is current", "ok");
            load();
          } catch(e){
            toast(tool + " install: " + e.message, "err");
            install.disabled = false; install.textContent = "Install now";
          }
        };
        const remove = $(key + "-remove-btn");
        if (remove && !remove.disabled) remove.onclick = async () => {
          if (!confirm("Remove the installed " + tool + " files from this server? " +
            "The Install switch turns off, so the server will not download the tool again " +
            "until you turn Install back on.")) return;
          remove.disabled = true;
          try {
            const r = await api("DELETE", "/settings/tools/" + tool + "/files");
            toast("Removed " + ((r.removed || []).length || "no") + " file(s)", "ok");
            load();
          } catch(e){ toast("Remove: " + e.message, "err"); remove.disabled = false; }
        };
      };
      wireTool("cli", "cad-cli");
      wireTool("dm", "dutchman");
      wireTool("scweb", "solidcraft-web");
      for (const e of (ac.editors || [])) wireTool("craft-" + e.app, e.app);
       const dsave = $("dm-save");
       if (dsave) dsave.onclick = async () => {
        dsave.disabled = true;
        try {
          await api("PUT", "/settings/dutchman", {
            preset: $("dm-preset").value,
            part_positions: $("dm-parts").value,
            verify: $("dm-verify").checked,
            timeout_secs: Number($("dm-timeout").value || 0),
            onshape_max_calls: Number($("dm-onshape-calls").value || 0)
          });
          toast("Dutchman settings saved", "ok");
          load();
        } catch(e){ toast("Dutchman settings: " + e.message, "err"); dsave.disabled = false; }
      };
    } catch(e){
      v.innerHTML = "<div class='errbox'>" + esc(e.message) + "</div>" +
        "<div class='row'><button class='primary' id='sys-retry'>Retry</button></div>";
      const r = $("sys-retry"); if (r) r.onclick = () => viewSystem(v);
    }
  };
  $("sys-refresh").onclick = load;
  load();
}

// ── settings (org part-number prefixes) ─────────────────────────────────
// ── settings sections ───────────────────────────────────────────────────
// Each Settings section saves on its own. Typing in a section marks it "Unsaved
// changes"; saving updates only that section, so edits elsewhere on the page stay.
function setSectionState(sec, state){
  if (!sec) return;
  sec.classList.toggle("dirty", state === "unsaved");
  const s = sec.querySelector(".sec-state");
  if (!s) return;
  // A live region: write only on a change, so a screen reader does not repeat it per key.
  const text = state === "unsaved" ? "Unsaved changes" : state === "saved" ? "Saved" : "";
  if (s.textContent !== text) s.textContent = text;
  s.classList.toggle("unsaved", state === "unsaved");
}
function wireDirty(root){
  root.querySelectorAll("[data-section]").forEach(sec => {
    const touch = () => { sec.dataset.rev = String((Number(sec.dataset.rev) || 0) + 1); setSectionState(sec, "unsaved"); };
    sec.addEventListener("input", touch);
    sec.addEventListener("change", touch);
  });
}
function unsavedEdits(){
  return !!document.querySelector("#view [data-section].dirty") ||
    (ROUTE.name === "tool" && !!(TOOL.draft && TOOL.draft.dirty));
}
let UNSAVED_GUARD = false;
function guardUnsavedEdits(){
  if (UNSAVED_GUARD) return;
  UNSAVED_GUARD = true;
  window.addEventListener("beforeunload", e => { if (unsavedEdits()){ e.preventDefault(); e.returnValue = ""; } });
}
// Run one section's save with a busy button; say "Saved" only when nothing was typed
// while the request ran. Resolves to the server's answer, or null on failure.
// The refusals about the settings key or a saved secret. They show under the mail form, not as a toast.
const KEY_REFUSALS = ["settings_key_not_set", "settings_key_broken", "settings_secret_unreadable",
  "mail_account_mismatch", "mail_identity_missing", "mail_reconnect_needed"];
const keyRefusal = e => !!e && KEY_REFUSALS.includes(e.reason);
// The one warning line for the mail card. The settings key comes first, then the saved secrets.
function mailWarning(mail){
  const key = mail.secrets_key;
  if (key === "broken") return "The settings key file is missing or not valid. Restore it, then restart the server.";
  if (key === "not_set" && (mail.password_state === "unreadable" || mail.jmap_token_state === "unreadable"))
    return "A saved password or token cannot be opened, because no settings key is set. Set PDM_SETTINGS_KEY_FILE to the key that sealed it, then restart the server.";
  if (key === "not_set" && mail.secrets_plain) return "Secrets are stored without encryption. Set PDM_SETTINGS_KEY_FILE to seal them.";
  if (key === "ready" && (mail.password_state === "unreadable" || mail.jmap_token_state === "unreadable"))
    return "A saved password or token does not open with this settings key. Restore the old key file and restart the server, or enter the password or token again.";
  return "";
}
// The warning banner, or nothing. The save handler redraws it from the saved settings.
function mailWarnHTML(text){
  return text ? "<div class='banner' id='mail-warn' role='status'><span style='flex:1 1 16rem'>" + esc(text) + "</span></div>" : "";
}
// ── Mail card and sign-in ───────────────────────────────────────────────
// The send modes of the mail card. A signed-in Google account sends through the Gmail API.
const MAIL_MODES = [["smtp","SMTP"],["gmail_api","Gmail API (Google Workspace)"],["gmail_signed_in","Google account (signed in)"],["jmap","JMAP"]];
// The answer of the mail connect step, shown once on the Settings page. The state the page reads next.
let MAIL_NOTE = "", MAIL_ANSWER = null;
// A signed-in Google account and JMAP with OpenID Connect need one browser sign-in by an admin.
function mailNeedsConnection(mode, auth){ return mode === "gmail_signed_in" || (mode === "jmap" && auth === "oidc"); }
// The connection line. A token is never shown. The server sends the account email and the status.
function mailOAuthStatus(o){
  if (!o || !o.connected) return "Not connected";
  return o.status === "reconnect" ? "Reconnect needed" : "Connected as " + (o.account_email || "");
}
// The callback address, the connection line and the two buttons. Only this part is redrawn.
function mailOAuthStatusHTML(mail, canEdit){
  const o = mail.oauth || {}, cb = o.callback_url;
  return "<div class='modal-field'><label for='mail-oauth-callback'>Callback address</label>" +
    (cb ? "<input id='mail-oauth-callback' readonly value='" + esc(cb) + "'>"
      : "<p class='dim' id='mail-oauth-callback-note'>Set PDM_PUBLIC_URL on the server to connect a mailbox.</p>") +
    "</div><p class='dim' id='mail-oauth-state'>" + esc(mailOAuthStatus(o)) + "</p>" +
    (canEdit ? "<div class='row'><button id='mail-oauth-connect'>Connect mailbox</button>" +
      "<button id='mail-oauth-disconnect'" + (o.connected ? "" : " disabled") + ">Disconnect mailbox</button></div>" : "");
}
// The client fields of the connect block, then the status part. The client secret is write-only.
function mailOAuthHTML(mail, canEdit){
  return "<div class='grid2'>" +
    setInput("mail-oauth-client-id", "Client ID", mail.oauth_client_id || "", { canEdit }) +
    setInput("mail-oauth-secret", "Client secret", "", { canEdit, type:"password",
      hint: secretHint(mail.oauth_client_secret_set) }) +
    "</div><div id='mail-oauth-status'>" + mailOAuthStatusHTML(mail, canEdit) + "</div>";
}
// The mail card: the send mode and its fields, the sign-in block, and the save and test buttons.
function mailCardHTML(mail, canEdit){
  const ro = { canEdit };
  const mailMode = mail.mode || "smtp";
  const auth = mail.jmap_auth === "oidc" ? "oidc" : "token";
  const gm = mail.gmail || {};
  return "<div class='card' data-section='mail'><p class='dim'>Mail sent when you invite a user or send a password link.</p>" +
    "<div id='mail-warn-slot'>" + mailWarnHTML(mailWarning(mail)) + "</div>" +
    "<div class='grid2'>" +
      setSelect("mail-mode", "Mode", MAIL_MODES, mailMode, Object.assign({ hint:"Default: SMTP." }, ro)) +
      setInput("mail-from", "From address", mail.from, Object.assign({ placeholder:"Foundry PDM <pdm@example.com>" }, ro)) +
      setInput("mail-url", "Sign-in URL (optional)", mail.login_url, Object.assign({ wide:true, placeholder:"https://pdm.example.com" }, ro)) +
    "</div>" +
    "<div id='mail-part-smtp'" + (mailMode === "smtp" ? "" : " hidden") + "><div class='grid2'>" +
      setInput("mail-host", "Host", mail.host, ro) +
      setInput("mail-port", "Port", mail.port || 587, Object.assign({ inputmode:"numeric", hint:"Default: 587." }, ro)) +
      setInput("mail-user", "Username", mail.username, ro) +
      setInput("mail-pass", "Password", "", Object.assign({ type:"password", hint: secretHint(mail.password_set) }, ro)) +
      setSelect("mail-tls", "Encryption", [["starttls","STARTTLS (587)"],["tls","TLS (465)"],["none","None"]],
        mail.tls || "starttls", Object.assign({ hint:"Default: STARTTLS." }, ro)) +
    "</div></div>" +
    "<div id='mail-part-gmail'" + (mailMode === "gmail_api" ? "" : " hidden") + ">" +
      "<p class='dim'>The key comes from the server file named by <span class='mono'>PDM_GMAIL_SERVICE_ACCOUNT_FILE</span>. This page never takes or shows the key. Give the client ID to Google Workspace with the <span class='mono'>gmail.send</span> scope for domain-wide delegation.</p>" +
      "<div class='grid2'>" +
        setInput("mail-gmail-email", "Client email", gm.client_email || "",
          { canEdit:false, hint: gm.key_file_set ? "" : "No key file is set on the server." }) +
        setInput("mail-gmail-id", "Client ID", gm.client_id || "", { canEdit:false }) +
      "</div>" +
      (gm.problem ? "<div class='errbox'>" + esc(gm.problem) + "</div>" : "") +
    "</div>" +
    "<div id='mail-part-signed'" + (mailMode === "gmail_signed_in" ? "" : " hidden") + ">" +
      "<p class='dim'>Sign in once with the Google account that matches the From address. Mail goes through the Gmail API.</p>" +
    "</div>" +
    "<div id='mail-part-jmap'" + (mailMode === "jmap" ? "" : " hidden") + "><div class='grid2'>" +
      setInput("mail-jmap-url", "Session address", mail.jmap_session_url,
        Object.assign({ wide:true, placeholder:"https://jmap.example.com/.well-known/jmap" }, ro)) +
      setSelect("mail-jmap-auth", "Sign-in method", [["token","Token"],["oidc","OpenID Connect"]], auth,
        Object.assign({ hint:"Default: Token." }, ro)) +
      "</div>" +
      "<div class='grid2' id='mail-auth-token'" + (auth === "token" ? "" : " hidden") + ">" +
        setInput("mail-jmap-token", "API token", "", Object.assign({ type:"password", hint: secretHint(mail.jmap_token_set) }, ro)) +
      "</div>" +
      "<div class='grid2' id='mail-auth-oidc'" + (auth === "oidc" ? "" : " hidden") + ">" +
        setInput("mail-oauth-issuer", "Issuer address", mail.oauth_issuer,
          Object.assign({ wide:true, placeholder:"https://auth.example.com" }, ro)) +
        setInput("mail-oauth-scopes", "Scopes", mail.oauth_scopes,
          Object.assign({ wide:true, placeholder:"openid email offline_access" }, ro)) +
      "</div>" +
    "</div>" +
    "<div class='mail-oauth' id='mail-oauth'" + (mailNeedsConnection(mailMode, auth) ? "" : " hidden") + ">" +
      mailOAuthHTML(mail, canEdit) + "</div>" +
    (canEdit ? "<p class='errtext' id='mail-err' role='alert'></p><div class='row' style='margin-top:10px'><button id='mail-save'>Save mail</button><button id='mail-test'>Send test</button>" +
      "<span class='dim' id='mail-stat'>" + (mail.configured ? "Status: configured" : "Status: not configured") + "</span>" + unsavedHTML() + "</div>" : "") +
    "</div>";
}
// The settings to save, from the mail card. A blank secret keeps the stored value on the server.
function mailFormBody(port){
  const field = (id, fallback) => ($(id) ? $(id).value : fallback);
  return {
    mode: $("mail-mode").value || "smtp", host: $("mail-host").value.trim(), port,
    username: $("mail-user").value.trim(), password: $("mail-pass").value, from: $("mail-from").value.trim(),
    tls: $("mail-tls").value, login_url: $("mail-url").value.trim(),
    jmap_session_url: $("mail-jmap-url").value.trim(), jmap_token: $("mail-jmap-token").value,
    jmap_auth: field("mail-jmap-auth", "token"),
    oauth_issuer: field("mail-oauth-issuer", "").trim(),
    oauth_client_id: field("mail-oauth-client-id", "").trim(),
    oauth_client_secret: field("mail-oauth-secret", ""),
    oauth_scopes: field("mail-oauth-scopes", "").trim()
  };
}
// Shows the parts of the chosen send mode and sign-in method. The connect block shows only when it applies.
function syncMailMode(){
  const mode = $("mail-mode").value, auth = $("mail-jmap-auth").value;
  $("mail-part-smtp").hidden = mode !== "smtp";
  $("mail-part-gmail").hidden = mode !== "gmail_api";
  $("mail-part-signed").hidden = mode !== "gmail_signed_in";
  $("mail-part-jmap").hidden = mode !== "jmap";
  $("mail-auth-token").hidden = !(mode === "jmap" && auth === "token");
  $("mail-auth-oidc").hidden = !(mode === "jmap" && auth === "oidc");
  $("mail-oauth").hidden = !mailNeedsConnection(mode, auth);
}
// The origin of a callback address, or "" when the address is not valid.
function mailOrigin(url){ try { return new URL(url).origin; } catch(e){ return ""; } }
// The text for a refusal from the server, or the generic text when the server sent none.
function mailRefusedText(e){ return (e && (e.detail || e.message)) || "The mailbox was not connected. Try again."; }
// The mail connect fragment, #mailconnect=<hand-off> or #mailconnect_error=<reason>. The address is cleared first.
function takeMailFragment(){
  const h = location.hash || "";
  let found = null;
  if (h.startsWith("#mailconnect=")) found = { handoff: h.slice(13) };
  else if (h.startsWith("#mailconnect_error=")) found = { error: h.slice(19) };
  if (found){ try { history.replaceState(null, "", location.pathname + location.search); } catch(e){} }
  return found;
}
// The message for a connect error reason. Any other reason gives the generic message.
function mailConnectErrorText(reason){
  const text = {
    provider_error: "The provider did not finish the sign-in. Try again.",
    flow_invalid: "The connect step expired. Start it again.",
    token_invalid: "The provider's answer did not pass the checks. Try again or ask your IT admin.",
    no_email: "The provider did not send an email address. Add the email scope.",
    no_refresh_token: "The provider gave no refresh token. Check the offline access setting and connect again."
  };
  return Object.prototype.hasOwnProperty.call(text, reason) ? text[reason] : "The mailbox was not connected. Try again.";
}
// Reads and removes the browser secret of the mail connect. It is removed on every path.
function mailTakeSecret(){
  let secret = "";
  try { secret = sessionStorage.getItem("pdm_mail_secret") || ""; sessionStorage.removeItem("pdm_mail_secret"); } catch(e){ secret = ""; }
  return secret;
}
// The mail settings for the Settings page: the collect answer once, else a fresh read.
function mailSettingsRead(){
  const a = MAIL_ANSWER; MAIL_ANSWER = null;
  return a ? Promise.resolve(a) : api("GET", "/settings/mail");
}
// Start-up for a mail connect fragment. Without the browser secret the server is not asked.
// The result shows on the Settings page, in the mail card.
async function mailConnectOnLoad(frag){
  const secret = mailTakeSecret();
  let d = null, note = mailConnectErrorText(frag.error);
  if (frag.error === undefined && frag.handoff && secret && TOKEN){
    try { d = await api("POST", "/settings/mail/oauth/collect", { handoff: frag.handoff, browser_secret: secret }); }
    catch(e){ note = ["mail_account_mismatch", "mail_identity_missing", "mail_reconnect_needed"].includes(e.reason) ? mailRefusedText(e) : mailConnectErrorText(); }
  }
  if (d){ MAIL_ANSWER = d; MAIL_NOTE = ""; } else MAIL_NOTE = note;
  if (TOKEN) go("settings");
}
// The mail card's behaviour: the mode and sign-in method switches, Save, Send test, and Connect or
// Disconnect mailbox. Every message goes under the form.
function wireMail(v){
  const mailErr = text => { if ($("mail-err")) $("mail-err").textContent = text; };
  const showRefusal = e => { const k = keyRefusal(e); if (k) mailErr(e.detail || e.message); return k; };
  const wireConnect = () => {
    const connect = $("mail-oauth-connect");
    if (connect) connect.onclick = async () => {
      mailErr("");
      const cb = $("mail-oauth-callback"), origin = cb ? mailOrigin(cb.value) : "";
      if (!origin){ mailErr("Set PDM_PUBLIC_URL on the server to connect a mailbox."); return; }
      if (origin !== location.origin){ mailErr("Open the PDM at " + origin + " to connect the mailbox."); return; }
      const ps = $("mail-port").value.trim();
      const port = ps === "" ? 587 : Number(ps);
      if (!Number.isInteger(port) || port < 1 || port > 65535){
        fieldProblem("mail-port", "Enter a whole number from 1 to 65535, or leave it blank for 587.");
        $("mail-port").focus();
        return;
      }
      let refused = null;
      const d = await saveSection(connect, "Connecting…", "Mail settings", () => api("PUT", "/settings/mail", mailFormBody(port)).catch(e => { refused = e; e.quiet = true; throw e; }));
      if (!d){ if (!showRefusal(refused)) mailErr(mailRefusedText(refused)); return; }
      try {
        const secret = ssoRandomHex(32);
        sessionStorage.setItem("pdm_mail_secret", secret);
        const r = await api("POST", "/settings/mail/oauth/start", { browser_hash: await ssoSha256Hex(secret) });
        if (!r || typeof r.url !== "string") throw new Error("the server sent no sign-in address");
        location.assign(r.url);
      } catch(e){
        try { sessionStorage.removeItem("pdm_mail_secret"); } catch(_){}
        mailErr(mailRefusedText(e));
      }
    };
    const disc = $("mail-oauth-disconnect");
    if (disc) disc.onclick = async () => {
      if (!confirm("Disconnect the mailbox? Mail stops until an admin connects it again.")) return;
      mailErr("");
      try {
        const d = await api("DELETE", "/settings/mail/oauth");
        $("mail-oauth-status").innerHTML = mailOAuthStatusHTML(d, true);
        wireConnect();
        // The server tried to revoke the grant at the provider. When it could not, the admin revokes it there.
        if (d.revoked === false) mailErr("The mailbox is disconnected here, but the access was not revoked at the provider. Revoke it in the provider's account settings.");
      } catch(e){ if (!showRefusal(e)) toast("Mailbox: " + e.message, "err"); }
    };
  };
  if ($("mail-mode")) $("mail-mode").onchange = syncMailMode;
  if ($("mail-jmap-auth")) $("mail-jmap-auth").onchange = syncMailMode;
  wireConnect();
  const mailSave = $("mail-save");
  if (mailSave) mailSave.onclick = async () => {
    const ps = $("mail-port").value.trim();
    const port = ps === "" ? 587 : Number(ps);
    if (!Number.isInteger(port) || port < 1 || port > 65535){
      fieldProblem("mail-port", "Enter a whole number from 1 to 65535, or leave it blank for 587.");
      $("mail-port").focus();
      return;
    }
    const sentPass = $("mail-pass").value;
    const sentToken = $("mail-jmap-token").value;
    const sentSecret = $("mail-oauth-secret") ? $("mail-oauth-secret").value : "";
    mailErr("");
    let refused = null;
    const d = await saveSection(mailSave, "Saving…", "Mail settings", () => api("PUT", "/settings/mail", mailFormBody(port)).catch(e => { refused = e; if (keyRefusal(e)) e.quiet = true; throw e; }));
    if (!d){ showRefusal(refused); return; }
    // The saved settings decide the warning again, so a fixed key or secret clears it without a reload.
    if ($("mail-warn-slot")) $("mail-warn-slot").innerHTML = mailWarnHTML(mailWarning(d));
    GS_ADMIN = null; // the dashboard guide reads mail status again
    if ($("mail-pass").value === sentPass) $("mail-pass").value = "";
    if ($("mail-pass-hint")) $("mail-pass-hint").textContent = secretHint(d.password_set);
    if ($("mail-jmap-token").value === sentToken) $("mail-jmap-token").value = "";
    if ($("mail-jmap-token-hint")) $("mail-jmap-token-hint").textContent = secretHint(d.jmap_token_set);
    if ($("mail-oauth-secret-hint")) $("mail-oauth-secret-hint").textContent = secretHint(d.oauth_client_secret_set);
    if ($("mail-oauth-secret") && $("mail-oauth-secret").value === sentSecret){ $("mail-oauth-secret").value = ""; }
    if ($("mail-port").value.trim() === ps) $("mail-port").value = String(d.port || port);
    if ($("mail-stat")) $("mail-stat").textContent = d.configured ? "Status: configured" : "Status: not configured";
    if ($("mail-oauth-status")){ $("mail-oauth-status").innerHTML = mailOAuthStatusHTML(d, true); wireConnect(); }
  };
  const mailTest = $("mail-test");
  if (mailTest) mailTest.onclick = async () => {
    if (mailTest.disabled) return;
    mailTest.disabled = true; mailTest.textContent = "Sending…";
    mailErr("");
    try {
      const d = await api("POST", "/settings/mail/test", {});
      toast("Test message sent to " + (d.to || "you"), "ok");
    } catch(e){
      if (!showRefusal(e)) toast("Test message not sent: " + e.message, "err");
    }
    finally { mailTest.disabled = false; mailTest.textContent = "Send test"; }
  };
  // The result of the connect step, from the start-up fragment, shows once.
  const mailNote = MAIL_NOTE; MAIL_NOTE = "";
  if (mailNote) mailErr(mailNote);
}
async function saveSection(btn, busyLabel, what, send){
  if (!btn || btn.disabled) return null;
  const sec = btn.closest("[data-section]");
  const rev = sec ? sec.dataset.rev : undefined;
  const label = btn.textContent;
  btn.disabled = true; btn.textContent = busyLabel;
  try {
    const d = await send();
    if (sec && sec.dataset.rev === rev) setSectionState(sec, "saved");
    return d;
  } catch(e){ if (!(e && e.quiet)) toast(what + " not saved: " + e.message, "err"); return null; }
  finally { btn.disabled = false; btn.textContent = label; }
}
function unsavedHTML(){ return "<span class='sec-state dim' role='status'></span>"; }
function setHint(id, text){ return text ? "<div class='set-hint dim' id='" + id + "-hint'>" + text + "</div>" : ""; }
// A labelled text input for a Settings card; hint (HTML) sits under it.
function setInput(id, label, value, o){
  o = o || {};
  return "<div class='modal-field'" + (o.wide ? " style='grid-column:1/-1'" : "") + ">" +
    "<label for='" + id + "'>" + label + "</label>" +
    "<input id='" + id + "'" + (o.type ? " type='" + o.type + "'" : "") +
    (o.cls ? " class='" + o.cls + "'" : "") +
    (o.inputmode ? " inputmode='" + o.inputmode + "'" : "") +
    (o.placeholder ? " placeholder='" + esc(o.placeholder) + "'" : "") +
    (o.hint ? " aria-describedby='" + id + "-hint'" : "") +
    " value='" + esc(value == null ? "" : String(value)) + "'" + (o.canEdit === false ? " disabled" : "") + ">" +
    setHint(id, o.hint) + "</div>";
}
function setSelect(id, label, options, cur, o){
  o = o || {};
  return "<div class='modal-field'><label for='" + id + "'>" + label + "</label>" +
    "<select id='" + id + "'" + (o.hint ? " aria-describedby='" + id + "-hint'" : "") + (o.canEdit === false ? " disabled" : "") + ">" +
    options.map(([v, l]) => "<option value='" + v + "'" + (v === cur ? " selected" : "") + ">" + esc(l) + "</option>").join("") +
    "</select>" + setHint(id, o.hint) + "</div>";
}
// Say what is wrong with a field in its hint line, until the field is edited again.
function fieldProblem(id, msg){
  const el = $(id), h = $(id + "-hint");
  if (!el) return;
  el.setAttribute("aria-invalid", "true");
  if (!h){ toast(msg, "err"); return; }
  if (h.dataset.hint === undefined) h.dataset.hint = h.textContent;
  h.textContent = msg; h.classList.add("set-err");
  el.addEventListener("input", () => {
    el.removeAttribute("aria-invalid");
    h.textContent = h.dataset.hint; h.classList.remove("set-err");
  }, { once: true });
}
function secretHint(isSet){
  return isSet ? "Set. Leave blank to keep the current one." : "Not set.";
}

// Laser-nest defaults. Keys follow pdm_core::NestDefaults (serde camelCase): the
// server silently drops any other key, which is how "Part source unit" never saved.
const NEST_LEN_FIELDS = [["nd-width","width","Sheet width"],["nd-length","length","Sheet length"],
  ["nd-margin","margin","Sheet margin"],["nd-spx","spacingX","Part spacing (H)"],["nd-spy","spacingY","Part spacing (V)"]];
const MOUNT_HOLE_FIELDS = [["mh-hole","holeDiameter","Mounting hole diameter"],["mh-head","screwHeadDiameter","Screw head diameter"],["mh-tool","outsideToolDiameter","Outside-cut tool diameter"],["mh-safety","safetyMargin","Mounting safety margin"],["mh-edge","edgeMargin","Mounting edge margin"],["mh-spacing","targetSpacing","Mounting hole target spacing"],["mh-min","minHoles","Minimum mounting holes"],["mh-max","maxHoles","Maximum mounting holes"]];
function nestDefaultsBody(f){
  const body = { units: f.units, partUnit: f.partUnit, grainDirection: f.grainDirection,
    nestingCorner: f.nestingCorner, guillotine: !!f.guillotine, addPartLabels: !!f.addPartLabels,
    nestInCutouts: !!f.nestInCutouts, routerLayers: !!f.routerLayers };
  const bad = [];
  for (const [, key, label] of NEST_LEN_FIELDS){
    const s = String(f[key] ?? "").trim();
    const n = Number(s);
    if (s === "") body[key] = null;
    else if (isFinite(n) && n >= 0) body[key] = n;
    else bad.push(label);
  }
  return { body, bad };
}
// Switching units re-expresses each length from its exact size, so in → mm → in gives
// back what was typed. null = blank or not a number (left as typed).
function lengthToMm(s, unit){
  s = String(s ?? "").trim();
  const v = Number(s);
  return s === "" || !isFinite(v) ? null : (unit === "in" ? v * 25.4 : v);
}
function mmToText(mm, unit){
  return String(Number((unit === "in" ? mm / 25.4 : mm).toFixed(unit === "in" ? 4 : 3)));
}
// A saved mounting-hole value in the unit shown (mm values are stored).
function mountHoleDisplay(mountHoles, key, unit){
  const v = mountHoles && mountHoles[key];
  if (typeof v !== "number" || !isFinite(v)) return "";
  if (key === "minHoles" || key === "maxHoles") return String(v);
  return mmToText(v, unit);
}

// What the New laser nest panel uses for a blank length: its built-in value (ncDefaultState),
// said in the unit shown, with the built-in figure when that differs. "" when unknown.
function nestBlankHint(key, unit){
  const d = typeof ncDefaultState === "function" ? ncDefaultState() : null;
  if (!d || (d.units !== "in" && d.units !== "mm")) return "";
  const s0 = d.sheets && d.sheets[0] || {};
  const v = { width: s0.width, length: s0.length, margin: d.margin, spacingX: d.spacingX, spacingY: d.spacingY }[key];
  if (typeof v !== "number") return "";
  if (unit === d.units) return "Blank: " + v + " " + unit + ".";
  return "Blank: " + mmToText(lengthToMm(v, d.units), unit) + " " + unit + " (" + v + " " + d.units + ").";
}

async function viewSettings(v){
  const canEdit = isRole("admin");
  const [d, gp, mail, osh, proj, preview, nestDef, taskLim, unitsD, revScheme] = await Promise.all([
    api("GET", "/settings/part-number-prefixes").catch(() => ({ prefixes: [] })),
    api("GET", "/settings/gpu-policy").catch(() => ({ gpu_policy: "auto" })),
    mailSettingsRead().catch(() => ({})),
    api("GET", "/settings/onshape").catch(() => ({})),
    api("GET", "/projects").catch(() => ({ projects: [] })),
    api("GET", "/settings/preview-style").catch(() => ({preview_style:"transparent"})),
    api("GET", "/settings/nest-defaults").catch(() => ({ defaults: null })),
    api("GET", "/settings/worker-limits").catch(() => ({ max_tasks: null, cpu_cores: null, cpu_count: null })),
    api("GET", "/settings/units").catch(() => null),
    api("GET", "/settings/revision-scheme").catch(() => null)
  ]);
  const nd = nestDef.defaults || {};
  const prefixes = d.prefixes || [];
  const gpuPolicy = gp.gpu_policy || "auto";
  const ro = { canEdit };
  const ndUnits = nd.units === "mm" ? "mm" : "in";
  // Units (Settings › Units): the org defaults and this member's overrides. A
  // failed fetch falls back to what the portal already has (the cached units).
  const uState = (typeof UNITS !== "undefined" && UNITS) ? UNITS : null;
  const uOrg = (unitsD && unitsD.org) || (uState && uState.org)
    || { display: "mm", export: "mm", nest: "in", precision: { mm: 2, in: 3 } };
  const uUser = (unitsD && unitsD.user) || (uState && uState.user)
    || { display: null, export: null };
  const uPrecision = uOrg.precision || { mm: 2, in: 3 };
  const UNIT_OPTS = [["mm", "Millimetres (mm)"], ["in", "Inches (in)"]];
  const MY_DISPLAY_OPTS = [["", "Use organization default (" + uOrg.display + ")"]].concat(UNIT_OPTS);
  const MY_EXPORT_OPTS = [["", "Use organization default (" + uOrg.export + ")"]].concat(UNIT_OPTS);
  v.innerHTML =
    "<div class='head'><h2>Settings</h2>" +
    "<span class='dim muted'>organization settings · shared by the web workspace and the desktop app</span>" +
    "</div>" +
    "<h2 class='sec'>Appearance</h2>" +
    "<div class='card'><p class='dim'>Colour theme for this browser. Stored locally.</p>" +
    themePickerHTML() + fontPickerHTML() + "</div>" +
    "<h2 class='sec'>Units</h2>" +
    "<div class='card' data-section='units'><p class='dim'>Lengths are stored in millimetres; these settings choose the unit the portal shows and the unit exports write. " +
    "They apply to the 3D preview's labels, the dimensions panel, Measure, sheet-metal thicknesses and item tooltips. " +
    "Flat-pattern DXF downloads, the multi-item DXF export and production packages are rescaled into the export unit " +
    "(the file's $INSUNITS header follows it). STEP and PDF exports keep the units their CAD tool wrote.</p>" +
    "<div class='grid2'>" +
      setSelect("u-display", "Display units", UNIT_OPTS, uOrg.display,
        Object.assign({ hint:"Default: Millimetres." }, ro)) +
      setSelect("u-export", "Export / DXF units", UNIT_OPTS, uOrg.export,
        Object.assign({ hint:"Default: Millimetres." }, ro)) +
      setSelect("u-nest", "Nesting default", UNIT_OPTS, uOrg.nest,
        Object.assign({ hint:"A fresh nest panel starts in this unit. The Nesting defaults form's own unit and the panel's selector still override it per job. Default: Inches." }, ro)) +
      setInput("u-prec-mm", "Decimal places (mm)", uPrecision.mm,
        Object.assign({ inputmode:"numeric", hint:"0 to 6. Default: 2 (0.01 mm)." }, ro)) +
      setInput("u-prec-in", "Decimal places (in)", uPrecision.in,
        Object.assign({ inputmode:"numeric", hint:"0 to 6. Default: 3 (0.001 in)." }, ro)) +
    "</div>" +
    (canEdit ? "<div class='row' style='margin-top:10px'><button id='u-save'>Save units</button>" + unsavedHTML() + "</div>" : "") +
    "</div>" +
    "<div class='card' data-section='units-me'><p class='dim'>Your own units, for yourself only. Clearing an override follows the organization again.</p>" +
    "<div class='grid2'>" +
      setSelect("u-my-display", "Display units", MY_DISPLAY_OPTS, uUser.display || "", {}) +
      setSelect("u-my-export", "Export / DXF units", MY_EXPORT_OPTS, uUser.export || "", {}) +
    "</div>" +
    "<div class='row' style='margin-top:10px'><button id='u-my-save'>Save my unit preferences</button></div>" +
    "</div>" +
    "<h2 class='sec'>Preview renderer</h2>" +
    "<div class='card'><p class='dim'>Transparent product renders use the CPU product-image renderer, with no grid or axes. " +
    "Viewport snapshots retain the original background and use the GPU policy below. Regenerate an existing preview to apply a new style.</p>" +
    "<div class='row' data-section='preview-style'><label for='preview-style'>Preview style</label><select id='preview-style' aria-describedby='preview-style-hint'" + (canEdit ? "" : " disabled") + ">" +
    "<option value='transparent'" + (preview.preview_style !== "viewport" ? " selected" : "") + ">Transparent product render</option>" +
    "<option value='viewport'" + (preview.preview_style === "viewport" ? " selected" : "") + ">Viewport snapshot (background, grid and axes)</option></select>" +
    (canEdit ? "<button id='preview-style-save'>Save preview style</button>" + unsavedHTML() : "") + "</div>" +
    "<p class='dim' id='preview-style-hint'>Default: Transparent product render.</p>" +
    gpuPickerHTML(gpuPolicy, isHostAdmin()) + hostOnlyNote() + "</div>" +
    "<h2 class='sec'>Background tasks</h2>" +
    "<div class='card' data-section='tasks'><p class='dim'>Nests, previews, conversions and imports run in the background. " +
    "Each worker runs only this many at once; the rest wait in the queue, in the order they were added. " +
    "Each running task is asked to use at most this many CPU cores.</p>" +
    "<div class='grid2'>" +
      setInput("task-max", "Tasks at once", taskLim.max_tasks == null ? "" : taskLim.max_tasks,
        Object.assign({ inputmode:"numeric", placeholder:"2",
          hint:"From 1 to 64, per worker. Blank saves 2. Until you save, each worker uses PDM_WORKER_CONCURRENCY (built-in 2)." },
          { canEdit: isHostAdmin() })) +
      setInput("task-cores", "CPU cores per task", taskLim.cpu_cores == null ? "" : taskLim.cpu_cores,
        Object.assign({ inputmode:"numeric", placeholder:"0",
          hint:"0 uses every core" + (taskLim.cpu_count ? " (" + taskLim.cpu_count + " on this machine)" : "") +
            ". The nesting solver, OpenMP and BLAS are told this limit. Blank saves 0." },
          { canEdit: isHostAdmin() })) +
    "</div>" +
    (isHostAdmin() ? "<div class='row' style='margin-top:10px'><button id='task-lim-save'>Save task limits</button>" + unsavedHTML() + "</div>" : "") +
    hostOnlyNote() + "</div>" +
    "<div id='retention-section'></div>" +
    "<h2 class='sec'>Mail server</h2>" +
    mailCardHTML(mail, canEdit) +
    "<h2 class='sec'>Onshape</h2>" +
    "<div class='card' data-section='os'><p class='dim'>Register an Onshape OAuth app, then an <b>Element right panel</b> extension (Part Studio and Assembly) whose Action URL is:</p>" +
    "<p class='mono' style='word-break:break-all'>" + esc(location.origin) + "/static/onshape.html?documentId={$documentId}&amp;workspaceId={$workspaceOrVersionId}&amp;elementId={$elementId}&amp;server=https://cad.onshape.com</p>" +
    "<p class='dim'>Subscribe your Onshape company to the app. CAD users open the panel in Onshape and click Send. The PDM server exports the STEP file, because Onshape does not allow API calls from the browser.</p>" +
    "<div class='grid2'>" +
      setInput("os-base", "Base URL", osh.base_url || "https://cad.onshape.com", Object.assign({ hint:"Default: https://cad.onshape.com" }, ro)) +
      setInput("os-key", "Access key", osh.access_key, ro) +
      setInput("os-secret", "Secret", "", Object.assign({ type:"password", wide:true, hint: secretHint(osh.secret_set) }, ro)) +
      "<div class='modal-field' style='grid-column:1/-1'><label for='os-proj'>Default PDM project</label><select id='os-proj'" + (canEdit?"":" disabled") + ">" +
        "<option value=''>—</option>" +
        (proj.projects||[]).map(p => "<option value='"+p.id+"'" + (String(osh.default_project_id||"")===String(p.id)?" selected":"") + ">"+esc(p.name)+"</option>").join("") +
      "</select></div>" +
      "<div class='modal-field' style='grid-column:1/-1'><label><input id='os-folder-sync' type='checkbox' style='width:auto'" + (osh.folder_sync_enabled ? " checked" : "") + (canEdit ? "" : " disabled") + "> Enable Onshape folder sync</label>" +
      setHint("os-folder-sync", "Default: off.") + "</div>" +
      "<div class='modal-field' style='grid-column:1/-1'><label><input id='os-folder-router' type='checkbox' style='width:auto'" + (osh.folder_sync_router ? " checked" : "") + (canEdit ? "" : " disabled") + "> Treat synced parts as router parts</label>" +
      setHint("os-folder-router", "Folder sync imports parts, not assemblies, as router parts and queues their flat-pattern DXF. Default: off.") + "</div>" +
    "</div>" +
    (canEdit ? "<div class='row' style='margin-top:10px'><button id='os-save'>Save Onshape</button>" +
      "<span class='dim' id='os-stat'>" + (osh.configured ? "Status: configured" : "Status: not configured") + "</span>" + unsavedHTML() + "</div>" : "") +
    "</div>" +
    "<h2 class='sec'>Nesting defaults</h2>" +
    "<div class='card' data-section='nd'><p class='dim'>Pre-fills the New nest panel. A blank field keeps the panel's built-in value, shown under it. " +
    "Units of measure applies to the sheet and spacing fields. A change converts the values on screen.</p>" +
    "<div class='grid2'>" +
      setSelect("nd-units", "Units of measure", [["in","Inches"],["mm","Millimetres"]], ndUnits, Object.assign({ hint:"Default: Inches." }, ro)) +
      setSelect("nd-punit", "Part source unit", [["auto","Auto (file units)"],["in","Inches"],["mm","Millimetres"]],
        nd.partUnit || "auto", Object.assign({ hint:"Default: Auto (file units)." }, ro)) +
      NEST_LEN_FIELDS.map(([id, key, label]) => setInput(id, label + " (<span class='nd-u'>" + ndUnits + "</span>)", nd[key],
        Object.assign({ inputmode:"decimal", hint: nestBlankHint(key, ndUnits) }, ro))).join("") +
      setSelect("nd-grain", "Grain direction", [["along_length","Vertical"],["along_width","Horizontal"],["any","Ignore"]],
        nd.grainDirection || "along_length", Object.assign({ hint:"Default: Vertical." }, ro)) +
      setSelect("nd-corner", "Nesting corner", [["lower_left","Lower left"],["lower_right","Lower right"],["upper_left","Upper left"],["upper_right","Upper right"]],
        nd.nestingCorner || "lower_left", Object.assign({ hint:"Default: Lower left." }, ro)) +
      "<div class='modal-field'><label><input id='nd-gull' type='checkbox' style='width:auto'" + (nd.guillotine?" checked":"") + (canEdit?"":" disabled") + "> Guillotine cut</label>" + setHint("nd-gull", "Default: off.") + "</div>" +
      "<div class='modal-field'><label><input id='nd-labels' type='checkbox' style='width:auto'" + (nd.addPartLabels?" checked":"") + (canEdit?"":" disabled") + "> Add part labels</label>" + setHint("nd-labels", "Default: off.") + "</div>" +
      "<div class='modal-field'><label><input id='nd-cutouts' type='checkbox' style='width:auto'" + (nd.nestInCutouts?" checked":"") + (canEdit?"":" disabled") + "> Nest in cut-outs</label>" + setHint("nd-cutouts", "Seat part copies inside open cut-outs of already-placed parts, so a run finishes on fewer sheets. Default: off.") + "</div>" +
      "<div class='modal-field'><label><input id='nd-router' type='checkbox' style='width:auto'" + (nd.routerLayers?" checked":"") + (canEdit?"":" disabled") + "> Router layers</label>" + setHint("nd-router", "Flat patterns and nests keep the layers a CNC router needs: OUTLINE, THROUGH and DEPTH_&lt;mm&gt;. Off by default.") + "</div>" +
      "<div class='modal-field' style='grid-column:1/-1'><h3 class='sec'>Mounting holes</h3><p class='dim'>Shop values for the hold-down holes a router nest places on each sheet. Lengths use the unit above and are stored in millimetres. Clearing every field removes the saved values; a router nest then places no mounting holes.</p></div>" +
      MOUNT_HOLE_FIELDS.map(([id, key, label]) => setInput(id, label + (key === "minHoles" || key === "maxHoles" ? "" : " (<span class='nd-u'>" + ndUnits + "</span>)"), mountHoleDisplay(nd.mountHoles, key, ndUnits),
        Object.assign({ inputmode:"decimal", hint: "Mounting-hole value, stored in millimetres." }, ro))).join("") +
    "</div>" +
    (canEdit ? "<div class='row' style='margin-top:10px'><button id='nd-save'>Save nesting defaults</button>" + unsavedHTML() + "</div>" : "") +
    "</div>" +
    "<div class='head'><h2 class='sec' style='margin:0'>Part-number prefixes</h2>" +
    "<div class='grow'></div>" +
    (canEdit ? "<button id='pn-add'><svg class='icon'><use href='#ic-plus'/></svg> Add prefix</button>" : "") +
    "</div>" +
    "<div class='card'><p class='dim'>When a part number is left blank on upload or create, the server auto-assigns one as " +
    "<b class='mono'>PREFIX-000001</b>, <b class='mono'>PREFIX-000002</b>, … The prefix is looked up from the item's " +
    "<b>category</b> below. Categories with no configured prefix fall back to the category name itself.</p>" +
    "<div id='pn-table'>" + prefixTable(prefixes, canEdit) + "</div>" +
    "<p class='dim muted' style='margin-top:10px'>Existing items keep their part numbers. A new prefix applies only to part numbers that the server assigns after the change.</p></div>" +
    "<div id='release-approval'></div>" +
    "<div id='release-bom-check'></div>" +
    "<div id='release-properties'></div>" +
    "<div id='release-drawing-pdf'></div>" +
    "<div id='revision-scheme'></div>" +
    (myPasswordAllowed() ? "<h2 class='sec'>My account</h2>" +
    "<div class='card'><p class='dim'>Password for your account (" + esc(myName()) + "). " +
    "Admins can also reset the password of any user in Administration.</p>" +
    "<div class='row'><button id='changepw'>Change password…</button></div></div>" : "");
  const addBtn = $("pn-add");
  if (addBtn) addBtn.onclick = () => addPrefix();
  const cpBtn = $("changepw");
  if (cpBtn) cpBtn.onclick = () => changePassword();
  releaseApprovalCard($("release-approval"), canEdit);
  releaseDrawingPdfCard($("release-drawing-pdf"), canEdit);
  revisionSchemeCard($("revision-scheme"), canEdit, revScheme);
  retentionCard($("retention-section"), canEdit);
  wireFontPicker(v);
  wireThemePicker(v);
  if (canEdit) mountBrandingCard(v);
  wireGpuPicker(v, isHostAdmin());
  wirePrefixTable(v);
  wireDirty(v);
  guardUnsavedEdits();
  if ($("preview-style-save")) $("preview-style-save").onclick = () =>
    saveSection($("preview-style-save"), "Saving…", "Preview style",
      () => api("PUT", "/settings/preview-style", { preview_style: $("preview-style").value }));
  const uSave = $("u-save");
  if (uSave) uSave.onclick = () => {
    // Decimal places: whole numbers 0 to 6; a blank or bad value is flagged.
    const places = id => {
      const raw = $(id).value.trim();
      const n = Number(raw);
      if (raw === "" || !Number.isInteger(n) || n < 0 || n > 6){
        fieldProblem(id, "Enter a whole number from 0 to 6.");
        $(id).focus();
        return null;
      }
      return n;
    };
    const precMm = places("u-prec-mm"), precIn = places("u-prec-in");
    if (precMm === null || precIn === null) return;
    return saveSection(uSave, "Saving…", "Units", () => api("PUT", "/settings/units", {
      display: $("u-display").value,
      export: $("u-export").value,
      nest: $("u-nest").value,
      precision: { mm: precMm, in: precIn },
    })).then(saved => { if (saved) unitsRemember(saved); });
  };
  const uMySave = $("u-my-save");
  if (uMySave) uMySave.onclick = () =>
    saveSection(uMySave, "Saving…", "My unit preferences", () => api("PUT", "/me/units", {
      display: $("u-my-display").value || null,
      export: $("u-my-export").value || null,
    })).then(saved => { if (saved) unitsRemember(saved); });
  if ($("task-lim-save")) $("task-lim-save").onclick = () => {
    const maxRaw = $("task-max").value.trim();
    const coresRaw = $("task-cores").value.trim();
    const maxN = Number(maxRaw === "" ? "2" : maxRaw);
    const coresN = Number(coresRaw === "" ? "0" : coresRaw);
    if (!Number.isInteger(maxN) || maxN < 1 || maxN > 64){
      fieldProblem("task-max", "Enter a whole number from 1 to 64, or leave it blank for 2.");
      $("task-max").focus();
      return;
    }
    if (!Number.isInteger(coresN) || coresN < 0 || coresN > 256){
      fieldProblem("task-cores", "Enter a whole number from 0 to 256, or leave it blank to use every core.");
      $("task-cores").focus();
      return;
    }
    return saveSection($("task-lim-save"), "Saving…", "Task limits",
      () => api("PUT", "/settings/worker-limits", { max_tasks: maxN, cpu_cores: coresN })).then(saved => {
        if (!saved) return;
        if ($("task-max").value.trim() === maxRaw) $("task-max").value = String(saved.max_tasks);
        if ($("task-cores").value.trim() === coresRaw) $("task-cores").value = String(saved.cpu_cores);
      });
  };
  wireMail(v);
  const osSave = $("os-save");
  if (osSave) osSave.onclick = async () => {
    const sentSecret = $("os-secret").value;
    const d = await saveSection(osSave, "Saving…", "Onshape settings", () => api("PUT", "/settings/onshape", {
      base_url: $("os-base").value.trim(),
      access_key: $("os-key").value.trim(),
      secret: $("os-secret").value,
      default_project_id: $("os-proj").value || null,
      folder_sync_enabled: $("os-folder-sync").checked,
      folder_sync_router: $("os-folder-router").checked
    }));
    if (!d) return;
    if ($("os-secret").value === sentSecret) $("os-secret").value = "";
    if ($("os-secret-hint")) $("os-secret-hint").textContent = secretHint(d.secret_set);
    if ($("os-stat")) $("os-stat").textContent = d.configured ? "Status: configured" : "Status: not configured";
  };
  // The lengths typed or saved, in mm: the text shown is rounded, more so after a unit change.
  const exactLengths = {};
  const ndUnitSel = $("nd-units");
  if (ndUnitSel){
    let shown = ndUnitSel.value;
    const exact = exactLengths;
    for (const [id] of NEST_LEN_FIELDS){
      exact[id] = lengthToMm($(id).value, shown);
      $(id).addEventListener("input", () => { exact[id] = lengthToMm($(id).value, shown); });
    }
    for (const [id, key] of MOUNT_HOLE_FIELDS){
      if (key === "minHoles" || key === "maxHoles") continue;
      exact[id] = typeof nd.mountHoles?.[key] === "number" ? nd.mountHoles[key] : lengthToMm($(id).value, shown);
      $(id).addEventListener("input", () => { exact[id] = lengthToMm($(id).value, shown); });
    }
    ndUnitSel.addEventListener("change", () => {
      shown = ndUnitSel.value;
      for (const [id] of NEST_LEN_FIELDS) if (exact[id] != null) $(id).value = mmToText(exact[id], shown);
      for (const [id, key] of MOUNT_HOLE_FIELDS){
        if (key === "minHoles" || key === "maxHoles") continue;
        if (exact[id] != null) $(id).value = mmToText(exact[id], shown);
      }
      v.querySelectorAll(".nd-u").forEach(s => s.textContent = shown);
      for (const [id, key] of NEST_LEN_FIELDS){ const h = $(id + "-hint"); if (h) h.textContent = nestBlankHint(key, shown); }
    });
  }
  const ndSave = $("nd-save");
  if (ndSave) ndSave.onclick = async () => {
    const f = { units: $("nd-units").value, partUnit: $("nd-punit").value,
      grainDirection: $("nd-grain").value, nestingCorner: $("nd-corner").value,
      guillotine: $("nd-gull").checked, addPartLabels: $("nd-labels").checked,
      nestInCutouts: $("nd-cutouts").checked, routerLayers: $("nd-router").checked };
    for (const [id, key] of NEST_LEN_FIELDS) f[key] = $(id).value;
    const { body, bad } = nestDefaultsBody(f);
    if (bad.length){
      const ids = NEST_LEN_FIELDS.filter(x => bad.includes(x[2])).map(x => x[0]);
      ids.forEach(id => fieldProblem(id, "Enter a number of 0 or more, or leave it blank."));
      $(ids[0]).focus();
      return;
    }
    // Mounting holes: every field blank clears the saved values; a partial
    // or out-of-range table is flagged field by field, mirroring
    // MountHoleSettings::validate.
    const mountVals = MOUNT_HOLE_FIELDS.map(([id, key]) => [id, key, String($(id).value ?? "").trim()]);
    if (mountVals.every(([, , v]) => v === "")){
      body.mountHoles = null;
    } else {
      const badIds = [];
      for (const [id, key, raw] of mountVals){
        if (raw === "" || !isFinite(Number(raw))) { badIds.push(id); continue; }
        const n = Number(raw);
        if (key === "minHoles" || key === "maxHoles"){
          if (!Number.isInteger(n) || n < 1) badIds.push(id);
        } else if (key === "safetyMargin"){
          if (n < 0) badIds.push(id);
        } else if (n <= 0) badIds.push(id);
      }
      const minReq = mountVals.find(([id]) => id === "mh-min");
      const maxReq = mountVals.find(([id]) => id === "mh-max");
      if (minReq && maxReq && minReq[2] !== "" && maxReq[2] !== "" && Number(maxReq[2]) < Number(minReq[2])) {
        badIds.push("mh-max");
      }
      if (badIds.length){
        for (const id of badIds) {
          fieldProblem(id, "Mounting-hole values must be complete and in range: hole, head and tool diameters, edge margin and target spacing above 0; safety margin 0 or more; hole counts whole, at least 1, and maximum at least the minimum.");
        }
        return;
      }
      const mh = {};
      for (const [id, key] of MOUNT_HOLE_FIELDS){
        if (key === "minHoles" || key === "maxHoles") mh[key] = Number($(id).value);
        else mh[key] = exactLengths[id] ?? lengthToMm($(id).value, $("nd-units").value);
      }
      body.mountHoles = mh;
    }
    await saveSection(ndSave, "Saving…", "Nesting defaults", () => api("PUT", "/settings/nest-defaults", body));
  };
}
function prefixTable(prefixes, canEdit){
  if (!prefixes.length)
    return "<div class='empty'>No prefixes configured yet." + (canEdit ? " Add one above." : "") + "</div>";
  const rows = prefixes.map(p =>
    "<tr><td class='mono'>" + esc(p.prefix) + "</td>" +
    "<td>" + esc(p.category) + "</td>" +
    (canEdit ? "<td style='white-space:nowrap'>" +
      "<button class='small' data-edit='" + esc(p.category) + "'>Edit</button> " +
      "<button class='small danger' data-del='" + esc(p.category) + "' data-prefix='" + esc(p.prefix) + "'>Delete</button></td>" : "") +
    "</tr>").join("");
  return "<table><thead><tr><th>Prefix</th><th>Category</th>" +
    (canEdit ? "<th></th>" : "") + "</tr></thead><tbody>" + rows + "</tbody></table>";
}
// Wire the prefix table's buttons once it is in the page (it used to be wired on a
// detached copy, so Edit and Delete did nothing).
function wirePrefixTable(root){
  root.querySelectorAll("[data-edit]").forEach(b => b.onclick = () => editPrefix(b.dataset.edit));
  root.querySelectorAll("[data-del]").forEach(b => b.onclick = () => deletePrefix(b.dataset.del, b.dataset.prefix));
}
// Redraw only the prefix table, leaving unsaved edits in other sections alone.
async function refreshPrefixes(){
  const box = $("pn-table");
  if (!box) return;
  GS_ADMIN = null; // the dashboard guide reads prefixes again
  try {
    const d = await api("GET", "/settings/part-number-prefixes");
    box.innerHTML = prefixTable(d.prefixes || [], isRole("admin"));
    wirePrefixTable(box);
  } catch(e){ toast("Prefix list not refreshed: " + e.message, "err"); }
}
async function addPrefix(){
  const f = await openModal("Add part-number prefix", [
    { id:"category", label:"Category", required:true, placeholder:"e.g. Drain Tray" },
    { id:"prefix", label:"Prefix", required:true, placeholder:"e.g. DT" }
  ], { label:"Add prefix", busyLabel:"Adding…", onSubmit: f => api("POST", "/settings/part-number-prefixes",
    { category: f.category.trim(), prefix: f.prefix.trim() }) });
  if (f) await refreshPrefixes();
}
async function editPrefix(category){
  let p = null;
  try {
    const d = await api("GET", "/settings/part-number-prefixes");
    p = (d.prefixes || []).find(x => x.category === category) || null;
  } catch(e){ toast("Prefix not loaded: " + e.message, "err"); return; }
  const f = await openModal("Edit prefix for " + category, [
    { id:"prefix", label:"Prefix", required:true, value: p ? p.prefix : "" }
  ], { label:"Save prefix", busyLabel:"Saving…", onSubmit: f => api("POST", "/settings/part-number-prefixes",
    { category: category, prefix: f.prefix.trim() }) });
  if (f) await refreshPrefixes();
}
async function deletePrefix(category, prefix){
  const ok = await openModal("Delete prefix " + (prefix || "") + " for " + category + "?", [],
    { label:"Delete prefix", busyLabel:"Deleting…", danger:true, onSubmit: async () => {
      await api("DELETE", "/settings/part-number-prefixes/" + encodeURIComponent(category));
      return true;
    } },
    "<p>New items in <b>" + esc(category) + "</b> will then be numbered with the category name as their prefix. " +
    "Existing part numbers do not change.</p>");
  if (ok) await refreshPrefixes();
}
// ── getting started (dashboard) ─────────────────────────────────────────
// Stays until every step is done or the user hides it (per browser). Admin-only steps
// are shown to admins only. Mail and prefix status are re-read at most once a minute.
let GS_ADMIN = null, GS_ADMIN_AT = 0;

function gettingStartedSteps(s){
  const steps = [
    { key:"project", text:"Create a project", done: s.projects > 0, go:"projects", btn:"Open projects" },
    { key:"upload", text:"Upload a file: open a project and choose Upload, or drop files on it",
      done: s.items > 0, go:"projects", btn:"Open projects" },
  ];
  if (s.admin) steps.push(
    { key:"mail", text:"Set up the mail server (needed to send invites)", done: !!s.mail, go:"settings", btn:"Open Settings" },
    { key:"invite", text:"Invite a teammate", done: s.users > 1, go:"admin", btn:"Open Administration" },
    { key:"prefix", text:"Set part-number prefixes (optional)", done: s.prefixes > 0, go:"settings", btn:"Open Settings", optional:true });
  return steps;
}
async function gettingStartedHTML(k){
  let hidden = false;
  try { hidden = localStorage.getItem("pdm_getting_started") === "hidden"; } catch(e){}
  if (hidden || !k) return "";
  const admin = isRole("admin");
  if (admin && (!GS_ADMIN || Date.now() - GS_ADMIN_AT > 60000)){
    const [mail, pn] = await Promise.all([
      api("GET", "/settings/mail").catch(() => null),
      api("GET", "/settings/part-number-prefixes").catch(() => null)]);
    GS_ADMIN = { mail: mail ? !!mail.configured : null, prefixes: pn ? (pn.prefixes || []).length : null };
    GS_ADMIN_AT = Date.now();
  }
  const steps = gettingStartedSteps({ admin, projects: PROJECTS.length, items: k.items || 0,
    users: USERS.length, mail: admin && GS_ADMIN.mail !== false, prefixes: admin ? (GS_ADMIN.prefixes ?? 1) : 0 });
  if (steps.every(s => s.done || s.optional)) return "";
  return "<div class='card' id='getting-started' style='margin-bottom:14px'>" +
    "<div class='head'><h2 class='sec' style='margin:0'>Get started</h2><div class='grow'></div>" +
    "<button class='small' id='gs-hide'>Hide this guide</button></div>" +
    "<ol class='gs-steps'>" + steps.map(s => "<li>" +
      (s.done ? "<span class='dim'>" + esc(s.text) + " (done)</span>" :
        esc(s.text) + " <button class='small' data-gs='" + s.go + "'>" + esc(s.btn) + "</button>") +
      "</li>").join("") + "</ol></div>";
}
function wireGettingStarted(v){
  v.querySelectorAll("[data-gs]").forEach(b => b.onclick = () => go(b.dataset.gs));
  const hide = $("gs-hide");
  if (hide) hide.onclick = () => {
    try { localStorage.setItem("pdm_getting_started", "hidden"); } catch(e){}
    const card = $("getting-started");
    if (card) card.remove();
  };
}

// Leaver sync: the status of the SCIM link. The request fails quietly, and the card then stays hidden.
async function scimLoadStatus(){
  try {
    const d = await api("GET", "/scim/status");
    return d && d.enabled ? d : null;
  } catch(_){ return null; }
}
// The "Leaver sync (SCIM)" card. It shows only when the server reports SCIM on. Server text goes through esc().
function scimCardHTML(st){
  if (!st) return "";
  const unlinked = st.unlinked || [], uncovered = st.uncovered || [];
  const none = "<p class='dim'>None</p>";
  const unRows = unlinked.map(r => "<tr><td>" + esc(r.user_name) + "</td><td>" + esc(r.email) +
    "</td><td>" + (r.active ? "Active" : "Inactive") + "</td></tr>").join("");
  const covRows = uncovered.map(r => "<tr><td>" + esc(r.display_name) + "</td><td>" + esc(r.email) + "</td></tr>").join("");
  return "<h2 class='sec'>Leaver sync (SCIM)</h2>" +
    "<div class='card'>" +
    "<p><b>Unlinked accounts (" + unlinked.length + ")</b></p>" +
    "<p class='dim'>Unlinked accounts come from the identity provider but match no company sign-in user here.</p>" +
    (unlinked.length ? "<table><thead><tr><th>User name</th><th>Email</th><th>Status</th></tr></thead><tbody>" + unRows + "</tbody></table>" : none) +
    "<p style='margin-top:14px'><b>Company sign-in users not covered (" + uncovered.length + ")</b></p>" +
    "<p class='dim'>These company sign-in users get no leaver sync. Check their email at the identity provider.</p>" +
    (uncovered.length ? "<table><thead><tr><th>Name</th><th>Email</th></tr></thead><tbody>" + covRows + "</tbody></table>" : none) +
    "</div>";
}
// Release messages: the endpoints that get the signed release messages, and the last deliveries.
// The request fails quietly, and the section then stays hidden. Server text goes through esc().
async function releaseMessagesLoad(){
  try {
    const [e, d] = await Promise.all([
      api("GET", "/release-messages/endpoints"),
      api("GET", "/release-messages/deliveries?limit=20")
    ]);
    return { endpoints: (e && e.endpoints) || [], deliveries: (d && d.deliveries) || [] };
  } catch(_){ return null; }
}
function rmKindName(kind){
  switch (kind){
    case "release.published": return "Release published";
    case "release.superseded": return "Release superseded";
    case "release.drawings": return "Drawing PDFs made";
    case "item.obsoleted": return "Item obsolete";
    case "item.checked_in": return "Check-in";
    case "checkout.handoff_requested": return "Handoff requested";
    case "approval.requested": return "Approval needed";
    default: return esc(kind);
  }
}
// The message format of an endpoint: the signed JSON envelope, or a chat service's own message.
function rmPresetName(preset){
  switch (preset){
    case "slack": return "Slack";
    case "discord": return "Discord";
    case "teams": return "Teams";
    default: return "Signed JSON";
  }
}
function rmSecretName(state){
  switch (state){
    case "sealed": return "Sealed";
    case "plain": return "Not sealed";
    case "unreadable": return "Cannot be read";
    default: return esc(state);
  }
}
function rmStatusName(status){
  switch (status){
    case "pending": return "Waiting";
    case "delivered": return "Delivered";
    case "failed": return "Failed";
    default: return esc(status);
  }
}
// The URL of the endpoint with this id, or the first 8 characters of the id when it is not listed.
function rmEndpointUrl(rm, id){
  const ep = (rm.endpoints || []).find(e => e.id === id);
  return esc(ep ? ep.url : String(id || "").slice(0, 8));
}
// The "Release messages" card on the admin page. It is "" when the load failed.
function releaseMessagesHTML(rm){
  if (!rm) return "";
  const eps = rm.endpoints || [], dels = rm.deliveries || [];
  const epRows = eps.map(ep =>
    "<tr><td>" + esc(ep.url) + "</td>" +
    "<td>" + (ep.kinds || []).map(rmKindName).join(", ") + "</td>" +
    "<td>" + rmPresetName(ep.preset) + "</td>" +
    "<td>" + (ep.enabled ? "On" : "Off") + "</td>" +
    "<td>" + rmSecretName(ep.secret_state) + "</td>" +
    "<td style='white-space:nowrap'>" +
    "<button class='small' data-rm-toggle='" + esc(ep.id) + "'>" + (ep.enabled ? "Turn off" : "Turn on") + "</button> " +
    "<button class='small' data-rm-secret='" + esc(ep.id) + "'>New secret</button> " +
    "<button class='small' data-rm-test='" + esc(ep.id) + "'>Send test message</button> " +
    "<button class='small danger' data-rm-del='" + esc(ep.id) + "'>Delete endpoint</button>" +
    "</td></tr>").join("");
  const delRows = dels.map(d =>
    "<tr><td class='muted'>" + fmtDate(d.created_at) + "</td>" +
    "<td>" + rmEndpointUrl(rm, d.endpoint_id) + "</td>" +
    "<td>" + rmKindName(d.kind) + "</td>" +
    "<td>" + rmStatusName(d.status) + "</td>" +
    "<td>" + esc(d.attempts) + "</td>" +
    "<td>" + esc(d.last_error) + "</td>" +
    "<td>" + (d.status === "failed" ? "<button class='small' data-rm-retry='" + esc(d.id) + "'>Try again</button>" : "") +
    "</td></tr>").join("");
  return "<h2 class='sec'>Release messages</h2>" +
    "<div class='card'>" +
    "<p class='dim'>The server sends a signed message to each endpoint when a release is published, when a newer release supersedes a release, when an item becomes obsolete, when a version is checked in, when a handoff is requested, and when an approval is needed. A Slack, Discord or Teams endpoint gets the chat service's own message instead of the signed JSON.</p>" +
    "<div class='row'><button id='rm-add' class='small'><svg class='icon'><use href='#ic-plus'/></svg> Add endpoint</button></div>" +
    (eps.length ? "<table><thead><tr><th>URL</th><th>Message kinds</th><th>Format</th><th>Status</th><th>Secret</th><th></th></tr></thead><tbody>" + epRows + "</tbody></table>" : "<p class='dim'>No endpoints</p>") +
    "<p style='margin-top:14px'><b>Last deliveries</b></p>" +
    (dels.length ? "<table><thead><tr><th>Time</th><th>Endpoint</th><th>Message kind</th><th>Status</th><th>Tries</th><th>Last error</th><th></th></tr></thead><tbody>" + delRows + "</tbody></table>" : "<p class='dim'>No deliveries</p>") +
    "</div>";
}
// Shows a new endpoint secret once. The dialog stays until the admin closes it.
function releaseSecretDialog(secret){
  return openModal("Endpoint secret", [
    { id:"sec", label:"Copy this secret now. The portal shows it only once. The endpoint uses it to check each message.", type:"textarea", value: secret }
  ], "Close");
}
// Wires the buttons of the Release messages card. Does nothing when the load failed.
function wireReleaseMessages(v, rm){
  if (!rm) return;
  const find = id => (rm.endpoints || []).find(e => e.id === id);
  const run = async (failText, fn) => {
    try { await fn(); } catch(e){ toast(failText + e.message, "err"); }
  };
  const addBtn = v.querySelectorAll("#rm-add")[0];
  if (addBtn) addBtn.onclick = async () => {
    const d = await openModal("Add endpoint", [
      { id:"url", label:"URL", placeholder:"https://erp.example.com/pdm-messages", required:true },
      { id:"k_pub", label:"Release published", type:"select", value:"yes",
        options:[{ value:"yes", label:"Send" }, { value:"no", label:"Do not send" }] },
      { id:"k_sup", label:"Release superseded", type:"select", value:"yes",
        options:[{ value:"yes", label:"Send" }, { value:"no", label:"Do not send" }] },
      { id:"k_drw", label:"Drawing PDFs made", type:"select", value:"yes",
        options:[{ value:"yes", label:"Send" }, { value:"no", label:"Do not send" }] },
      { id:"k_obs", label:"Item obsolete", type:"select", value:"yes",
        options:[{ value:"yes", label:"Send" }, { value:"no", label:"Do not send" }] },
      { id:"k_chk", label:"Check-in", type:"select", value:"yes",
        options:[{ value:"yes", label:"Send" }, { value:"no", label:"Do not send" }] },
      { id:"k_ho", label:"Handoff requested", type:"select", value:"yes",
        options:[{ value:"yes", label:"Send" }, { value:"no", label:"Do not send" }] },
      { id:"k_apr", label:"Approval needed", type:"select", value:"yes",
        options:[{ value:"yes", label:"Send" }, { value:"no", label:"Do not send" }] },
      { id:"preset", label:"Message format", type:"select", value:"json",
        options:[
          { value:"json", label:"Signed JSON" },
          { value:"slack", label:"Slack incoming webhook" },
          { value:"discord", label:"Discord incoming webhook" },
          { value:"teams", label:"Teams incoming webhook" }
        ] }
    ], { label:"Add endpoint", busyLabel:"Adding…", onSubmit: async f => {
      const kinds = [];
      if (f.k_pub === "yes") kinds.push("release.published");
      if (f.k_sup === "yes") kinds.push("release.superseded");
      if (f.k_drw === "yes") kinds.push("release.drawings");
      if (f.k_obs === "yes") kinds.push("item.obsoleted");
      if (f.k_chk === "yes") kinds.push("item.checked_in");
      if (f.k_ho === "yes") kinds.push("checkout.handoff_requested");
      if (f.k_apr === "yes") kinds.push("approval.requested");
      if (!kinds.length) throw new Error("Choose at least one message kind.");
      const body = { url: f.url, kinds };
      if (f.preset && f.preset !== "json") body.preset = f.preset;
      return api("POST", "/release-messages/endpoints", body);
    } });
    if (!d) return;
    toast("Endpoint added", "ok");
    render(false);
    await releaseSecretDialog(d.secret);
  };
  v.querySelectorAll("[data-rm-toggle]").forEach(b => b.addEventListener("click", () => {
    const ep = find(b.dataset.rmToggle); if (!ep) return;
    run("Could not change the endpoint: ", async () => {
      await api("PATCH", "/release-messages/endpoints/" + ep.id, { enabled: !ep.enabled });
      toast(ep.enabled ? "Endpoint turned off" : "Endpoint turned on", "ok");
      render(false);
    });
  }));
  v.querySelectorAll("[data-rm-secret]").forEach(b => b.addEventListener("click", () => {
    const ep = find(b.dataset.rmSecret); if (!ep) return;
    run("Could not make a new secret: ", async () => {
      if (!confirm("Make a new secret for " + ep.url + "? The old secret stops working at once.")) return;
      const d = await api("POST", "/release-messages/endpoints/" + ep.id + "/secret");
      toast("New secret made", "ok");
      render(false);
      await releaseSecretDialog(d.secret);
    });
  }));
  v.querySelectorAll("[data-rm-test]").forEach(b => b.addEventListener("click", () => {
    const ep = find(b.dataset.rmTest); if (!ep) return;
    run("Could not send the test message: ", async () => {
      const d = await api("POST", "/release-messages/endpoints/" + ep.id + "/test");
      if (d.delivered) toast("Test message delivered", "ok");
      else toast("Test message not delivered: " + (d.status ? "HTTP " + d.status : d.error), "err");
    });
  }));
  v.querySelectorAll("[data-rm-del]").forEach(b => b.addEventListener("click", () => {
    const ep = find(b.dataset.rmDel); if (!ep) return;
    run("Could not delete the endpoint: ", async () => {
      if (!confirm("Delete the endpoint " + ep.url + "? Its deliveries are deleted too.")) return;
      await api("DELETE", "/release-messages/endpoints/" + ep.id);
      toast("Endpoint deleted", "ok");
      render(false);
    });
  }));
  v.querySelectorAll("[data-rm-retry]").forEach(b => b.addEventListener("click", () => {
    run("Could not queue the delivery again: ", async () => {
      await api("POST", "/release-messages/deliveries/" + b.dataset.rmRetry + "/retry");
      toast("Delivery queued again", "ok");
      render(false);
    });
  }));
}
async function viewAdmin(v){
  if (!isRole("admin")){
    v.innerHTML = "<div class='card' style='max-width:560px'><h2>Administration</h2>" +
      "<p class='dim'>The Administration section is for admins. You are signed in as " +
      "<b>" + esc(myName()) + "</b> with role <b>" + esc(ME && ME.user ? ME.user.role : "?") + "</b>.</p></div>";
    return;
  }
  const [us, aud, vs, mail, , scim, rm] = await Promise.all([
    api("GET", "/users"),
    api("GET", "/audit?limit=100").catch(() => ({ events: [] })),
    api("GET", "/version").catch(() => ({})),
    api("GET", "/settings/mail").catch(() => null),
    ssoLoadConfig(),
    scimLoadStatus(),
    releaseMessagesLoad()
  ]);
  USERS = us.users || [];
  UMAP = {};
  for (const u of USERS) UMAP[u.id] = u;
  // Invites are emailed: without a mail server the server refuses them, so say so here.
  const noMail = !!mail && !mail.configured;
  v.innerHTML =
    "<div class='head'><h2>Administration</h2><div class='grow'></div>" +
    "<button id='adduser' class='primary'><svg class='icon'><use href='#ic-plus'/></svg> Add user</button>" +
    "<button id='invbtn'" + (noMail ? " disabled aria-describedby='inv-why'" : "") + "><svg class='icon'><use href='#ic-plus'/></svg> Invite user</button></div>" +
    (noMail ? "<p class='dim' id='inv-why'>Invite user needs a mail server. " +
      "<a href='#/settings' id='inv-setup'>Set up the mail server in Settings</a>, or use Add user and share the password yourself.</p>" : "") +
    "<h2 class='sec'>Appearance</h2>" +
    "<div class='card'><p class='dim'>Colour theme for the web workspace. Stored in this browser.</p>" +
    themePickerHTML() + "</div>" +
    "<h2 class='sec'>Users</h2>" + usersTable(us.users || [], SSO_ON) +
    scimCardHTML(scim) +
    releaseMessagesHTML(rm) +
    "<h2 class='sec'>Audit log</h2>" +
    "<div style='max-height:420px;overflow:auto'>" + auditTable(aud.events || []) + "</div>" +
    "<h2 class='sec'>My client settings (JSON)</h2>" +
    "<div class='card'><textarea id='setjson' rows='6' class='mono' style='width:100%'>{}</textarea>" +
    "<div class='row'><button id='setsave' class='primary'>Save settings</button>" +
    "<span id='setstat' class='dim'></span></div></div>" +
    "<h2 class='sec'>Server build</h2>" +
    "<div class='card dim mono'>" + esc(JSON.stringify(vs)) +
    "<div style='margin-top:10px'><button class='small' id='syslink'>System status →</button></div></div>";
  $("adduser").onclick = addUser;
  $("invbtn").onclick = inviteUser;
  if ($("inv-setup")) $("inv-setup").onclick = e => { e.preventDefault(); go("settings"); };
  $("syslink").onclick = () => go("system");
  wireThemePicker(v);
  wireReleaseMessages(v, rm);
  v.querySelectorAll("[data-tok]").forEach(b => b.addEventListener("click", () => giveToken(UMAP[b.dataset.tok])));
  v.querySelectorAll("[data-pw]").forEach(b => b.addEventListener("click", () => resetPassword(UMAP[b.dataset.pw])));
  v.querySelectorAll("[data-link]").forEach(b => b.addEventListener("click", () => passwordLink(UMAP[b.dataset.link])));
  v.querySelectorAll("[data-unlock]").forEach(b => b.addEventListener("click", () => unlockSignIn(UMAP[b.dataset.unlock])));
  v.querySelectorAll("[data-edit]").forEach(b => b.addEventListener("click", () => editUser(UMAP[b.dataset.edit])));
  v.querySelectorAll("[data-active]").forEach(b => b.addEventListener("click", () => toggleUserActive(UMAP[b.dataset.active])));
  v.querySelectorAll("[data-hostadm]").forEach(b => b.addEventListener("click", () => toggleHostAdmin(UMAP[b.dataset.hostadm])));
  v.querySelectorAll("[data-sso-use]").forEach(b => b.addEventListener("click", () => ssoUseCompany(UMAP[b.dataset.ssoUse])));
  v.querySelectorAll("[data-sso-confirm]").forEach(b => b.addEventListener("click", () => ssoConfirmLink(UMAP[b.dataset.ssoConfirm])));
  v.querySelectorAll("[data-sso-remove]").forEach(b => b.addEventListener("click", () => ssoRemoveLink(UMAP[b.dataset.ssoRemove])));
  $("setsave").onclick = async () => {
    try {
      const payload = JSON.parse($("setjson").value || "{}");
      await api("PUT", "/me/settings", { payload });
      $("setstat").textContent = "saved " + new Date().toLocaleTimeString();
    } catch(e){ $("setstat").textContent = "JSON error: " + e.message; }
  };
  api("GET", "/me/settings")
    .then(d => { $("setjson").value = JSON.stringify(d.payload != null ? d.payload : {}, null, 2); })
    .catch(() => { $("setjson").value = "{}"; });
}

// ── project explorer ────────────────────────────────────────────────────
function bulkBarHTML(){
  const n = ROUTE._sel ? ROUTE._sel.size : 0;
  // The reason for a failed bulk action shows while the selection is still the rows that failed.
  const note = ROUTE._bulkNote;
  const why = note && note.ids.length === n && note.ids.every(id => ROUTE._sel.has(id)) ? note.text : "";
  if (!why) ROUTE._bulkNote = null;
  if (!n) return "";
  return "<div class='bulkbar' id='bulkbar'><b>" + n + " selected</b>" +
    "<button class='small' id='bmove'>Move to folder</button>" +
    "<button class='small' id='bowner'>Assign owner</button>" +
    "<button class='small' id='bco'>Check out</button>" +
    "<button class='small' id='bflat'>Export flat patterns</button>" +
    "<div class='grow'></div>" +
    "<button class='small' id='bclear'>Clear</button></div>" +
    (why ? "<div class='row'><span class='errtext' id='bulkwhy'>" + esc(why) + "</span></div>" : "");
}
// After a bulk action on `ids` the rows that failed stay selected and the bar says why. The rows
// that went through are no longer selected, and rows ticked while it ran stay ticked. A cancelled
// action (null) leaves the selection as it was, and so does leaving the page while it runs. The
// Set is changed in place, so a reload that is still running draws the new selection.
async function bulkKeepFailed(ids, run){
  const route = ROUTE, sel = route._sel, out = {};
  const failed = await run(out);
  if (!failed || ROUTE !== route) return;
  for (const id of ids) if (!failed.includes(id)) sel.delete(id);
  for (const id of failed) sel.add(id);
  route._bulkNote = failed.length ? { ids: failed.slice(), text: out.report || "" } : null;
  refreshExpTable();
}
function wireBulk(){
  const ids = [...ROUTE._sel];
  const bm = $("bmove"), bo = $("bowner"), bc = $("bco"), bf = $("bflat"), bl = $("bclear");
  if (bm) bm.onclick = () => bulkKeepFailed(ids, out => moveItems(ROUTE.pid, ids, null, out));
  if (bo) bo.onclick = () => bulkKeepFailed(ids, out => assignOwner(ids, null, out));
  if (bc) bc.onclick = () => bulkKeepFailed(ids, out => checkoutBulk(ids, out));
  if (bf) bf.onclick = () => exportFlatPatterns(ids);
  if (bl) bl.onclick = () => { ROUTE._sel.clear(); refreshExpTable(); };
}
async function refreshExpTable(){
  const wrap = $("exptablewrap");
  if (!wrap) return;
  const q = ROUTE._q.toLowerCase();
  let list = (ROUTE._items || []).filter(it => !q ||
    (it.part_number || "").toLowerCase().includes(q) ||
    (it.description || "").toLowerCase().includes(q) ||
    (it.filename || "").toLowerCase().includes(q));
  if (ROUTE._folder) list = list.filter(it => it.folder_id === ROUTE._folder);
  list = sortItems(list, ROUTE._sort, ROUTE._dir);
  // Draw 200 rows at a time; the counts, filter and sort still cover every item.
  const key = [ROUTE.pid, ROUTE._q, ROUTE._folder, ROUTE._sort, ROUTE._dir].join("|");
  if (ROUTE._shownKey !== key){ ROUTE._shownKey = key; ROUTE._shown = 200; }
  const shown = list.slice(0, ROUTE._shown), rest = list.length - shown.length;
  await keepFocus(wrap, async () => {
    wrap.innerHTML = bulkBarHTML() + itemsTable(shown, false, ROUTE._sel, { key:ROUTE._sort, dir:ROUTE._dir }) +
      (rest > 0 ? "<div class='row'><button class='small' id='exmore'>Show " + Math.min(200, rest) +
        " more</button><span class='dim'>" + shown.length + " of " + list.length + " shown</span></div>" : "");
    wireItemTable(wrap, {
      onSort: k => {
        if (ROUTE._sort === k) ROUTE._dir = ROUTE._dir === "asc" ? "desc" : "asc";
        else { ROUTE._sort = k; ROUTE._dir = defaultDir(k); }
        pushHash();
        syncExpSort();
        refreshExpTable();
      },
      onSel: () => refreshExpTable(),
      selSet: ROUTE._sel,
    });
    wireBulk();
    const more = $("exmore");
    if (more) more.onclick = async () => {
      const first = ROUTE._shown;
      ROUTE._shown += 200;
      await refreshExpTable();
      const links = wrap.querySelectorAll("a.nm");
      if (links[first]) links[first].focus();
    };
  });
  await attachThumbs(wrap);
}
// Sort controls follow a header click; direction words follow the key.
function syncExpSort(){
  const s = $("exsort"), d = $("exdir");
  if (s) s.value = ROUTE._sort;
  if (d){ d.innerHTML = dirOptions(ROUTE._sort); d.value = ROUTE._dir; }
}
// Folder, expand and sort changes redraw from the loaded items, without refetching.
async function refreshExplorer(){
  const tree = $("exptree");
  if (tree) await keepFocus(tree, async () => { tree.innerHTML = treeHTML(); wireExpTree(); });
  await refreshExpTable();
}
function treeHTML(){
  const folders = ROUTE._folders || [], items = ROUTE._items || [];
  const byPar = {};
  for (const f of folders){
    const k = f.parent_id || "root";
    (byPar[k] = byPar[k] || []).push(f);
  }
  for (const k in byPar) byPar[k].sort((a, b) => a.name.localeCompare(b.name));
  const count = fid => items.filter(it => it.folder_id === fid).length;
  let h = "";
  const rootItems = items.filter(i => !i.folder_id);
  // One tab stop for the whole tree (the selected folder); arrows move inside it.
  const sel = on => " role='treeitem' aria-selected='" + on + "' tabindex='" + (on ? 0 : -1) + "'";
  h += "<div class='tnode" + (!ROUTE._folder ? " on" : "") + "' data-f='' data-fk='f:'" + sel(!ROUTE._folder) +
    " style='padding-left:8px'>" +
    "<span class='caret'></span><span class='ficon'>" + kindSvg("ic-project") + "</span><span>Project root</span>" +
    "<span class='cnt'>" + rootItems.length + "</span></div>";
  const node = (f, depth) => {
    const open = ROUTE._expanded.has(f.id);
    const kids = byPar[f.id] || [];
    h += "<div class='tnode" + (ROUTE._folder === f.id ? " on" : "") + "' data-f='" + f.id +
      "' data-fk='f:" + f.id + "'" + sel(ROUTE._folder === f.id) +
      (kids.length ? " aria-expanded='" + (open && kids.length > 0) + "'" : "") +
      " style='padding-left:" + (10 + depth * 14) + "px'>" +
      "<span class='caret" + (kids.length ? " tog" : "") + "' data-c='" + f.id + "'>" +
      (open && kids.length ? "▾" : "▸") + "</span>" +
      "<span class='ficon'>" + kindSvg("ic-folder") + "</span><span title='" + esc(f.name) + "'>" + esc(f.name) + "</span>" +
      "<span class='cnt'>" + count(f.id) + "</span></div>";
    if (open){
      for (const it of items.filter(i => i.folder_id === f.id))
        h += "<div class='tnode' data-i='" + it.id + "' data-fk='i:" + it.id + "' role='treeitem' tabindex='-1'" +
          " style='padding-left:" + (10 + (depth + 1) * 14) + "px'>" +
          "<span class='caret'></span><span class='ficon'>" +
          kindInfo(it.mime_type, it.filename).icon + "</span>" +
          "<span title='" + esc(itemName(it)) + "'>" + esc(itemName(it)) + "</span></div>";
      for (const k2 of kids) node(k2, depth + 1);
    }
  };
  for (const f of byPar["root"] || []) node(f, 0);
  return h;
}
function wireExpTree(){
  const tree = $("exptree");
  if (!tree) return;
  tree.querySelectorAll(".tnode[data-f]").forEach(n =>
    n.addEventListener("click", () => {
      const f = n.dataset.f || null;
      ROUTE._folder = ROUTE._folder === f ? null : f;
      pushHash();
      refreshExplorer();
    }));
  tree.querySelectorAll(".caret.tog").forEach(c =>
    c.addEventListener("click", e => {
      e.stopPropagation();
      const id = c.dataset.c;
      if (ROUTE._expanded.has(id)) ROUTE._expanded.delete(id);
      else ROUTE._expanded.add(id);
      refreshExplorer();
    }));
  tree.querySelectorAll(".tnode[data-i]").forEach(n =>
    n.addEventListener("click", () => openDetail(n.dataset.i)));
  tree.onkeydown = e => treeKeys(tree, e);
}
// Tree keys: Up/Down/Home/End move, Enter/Space open, Right/Left open and
// close a folder that has subfolders.
function treeKeys(tree, e){
  const nodes = [...tree.querySelectorAll(".tnode")];
  const i = nodes.indexOf(document.activeElement);
  if (i < 0) return;
  const n = nodes[i];
  const j = { ArrowDown:Math.min(nodes.length - 1, i + 1), ArrowUp:Math.max(0, i - 1),
    Home:0, End:nodes.length - 1 }[e.key];
  if (j !== undefined){
    e.preventDefault();
    nodes.forEach(x => x.tabIndex = -1);
    nodes[j].tabIndex = 0;
    nodes[j].focus();
    return;
  }
  if (e.key === "Enter" || e.key === " "){ e.preventDefault(); n.click(); return; }
  const id = n.dataset.f;
  if (!id || !n.hasAttribute("aria-expanded")) return;
  const open = ROUTE._expanded.has(id);
  if ((e.key === "ArrowRight" && !open) || (e.key === "ArrowLeft" && open)){
    e.preventDefault();
    if (open) ROUTE._expanded.delete(id); else ROUTE._expanded.add(id);
    refreshExplorer();
  }
}
// Project home (§4.1.2): one header + tabbed body. The explorer is the
// Items tab; Activity/BOM/Manufacturing/Settings round it out.
async function viewExplorer(v){
  const pid = ROUTE.pid;
  if (!pid){ go("projects"); return; }
  if (!PMAP[pid]) await loadCommon();
  const proj = PMAP[pid];
  if (!ROUTE._ptab) ROUTE._ptab = "items";
  const r0 = ROUTE;
  const [d, fd] = await Promise.all([
    fetchAllItems("/projects/" + pid + "/items", () => ROUTE === r0),
    api("GET", "/projects/" + pid + "/folders").catch(() => ({ folders: [] }))]);
  if (ROUTE !== r0) return;
  ROUTE._items = d.items;
  ROUTE._folders = fd.folders || [];
  const countText = d.complete ? d.total + " items"
    : "showing " + d.items.length + " of " + d.total + " items (use Search for the rest)";
  if (!ROUTE._q) ROUTE._q = "";
  if (!ROUTE._sort) ROUTE._sort = "modified_at";
  if (!ROUTE._dir) ROUTE._dir = "desc";
  if (!(ROUTE._sel instanceof Set)) ROUTE._sel = new Set();
  if (!(ROUTE._expanded instanceof Set)) ROUTE._expanded = new Set(ROUTE._folders.map(f => f.id));
  const ptabs = [["items","Items"],["activity","Activity"],
    ["manufacturing","Manufacturing"],["settings","Settings"]];
  v.innerHTML =
     "<div class='head'>" +
    "<button id='backproj' class='small'>← Projects</button>" +
     projectCover(proj, "explorer-cover") +
    "<h2>" + esc(proj ? proj.name : "Project") + archBadge(proj && proj.archived_at) + "</h2>" +
    "<span class='dim'>" + esc(proj ? (proj.description || "") : "") + "</span>" +
    "<span class='dim muted'>" + countText + " · created " +
    fmtTime(proj ? proj.created_at : null) + "</span>" +
    "<div class='grow'></div>" +
     "<button id='newfolder' class='small'>＋ Folder</button>" +
     "<button id='newitem' class='small'>＋ Item</button>" +
     (isRole("editor") ? "<button id='newscpart' class='small' title='Model a new design in the SolidCraft web CAD app. Check in then stores it as a new item. A blank part number gets the next number.'>✎ New item in SolidCraft web</button>" : "") +
     "<button id='uploadbtn' class='primary small'>⬆ Upload</button>" +
    "<button id='projkebab' class='kebab-btn vis' title='Project actions'>⋮</button>" +
    "</div>" +
    tabStripHtml(ptabs, ROUTE._ptab, "ptab") +
    "<div id='ptab'></div>";
  v.querySelectorAll(".tab[data-ptab]").forEach(t => t.addEventListener("click", () => {
    ROUTE._ptab = t.dataset.ptab;
    markTab(t);
    pushHash();
    renderProjectTab(v);
  }));
  $("backproj").onclick = () => go("projects");
  $("projkebab").addEventListener("click", e => openKebabMenu(e, pid, "proj"));
  $("newfolder").onclick = async () => {
    const f = await openModal("New folder", [
      { id:"name", label:"Name", required:true, placeholder:"e.g. Housings" },
      { id:"parent", label:"Parent folder (for nesting)", type:"select",
        options:[{value:"",label:"(project root)"}]
          .concat((ROUTE._folders || []).map(x => ({ value:x.id, label:x.name }))) }
    ], { label:"Create folder", busyLabel:"Creating…", onSubmit: f =>
      api("POST", "/projects/" + pid + "/folders", { name: f.name, parent_id: f.parent || null }) });
    if (!f) return;
    toast("Folder created", "ok");
    render(false);
  };
  $("newitem").onclick = async () => {
    const d2 = await openModal("New item", [
      { id:"desc", label:"Description", required:true, placeholder:"e.g. Mounting bracket" },
      { id:"pn", label:"Part number (blank = auto-assign)" },
      { id:"cls", label:"Category", type:"select", options:["BE","ASM","MFG","SC"], value:"BE" },
      { id:"folder", label:"Folder", type:"select",
        options:[{value:"",label:"(project root)"}]
          .concat((ROUTE._folders || []).map(x => ({ value:x.id, label:x.name }))) }
    ], { label:"Create item", busyLabel:"Creating…", onSubmit: f =>
      api("POST", "/projects/" + pid + "/items",
        { part_number: f.pn || null, description: f.desc,
          classification: f.cls, folder_id: f.folder || null }) });
    if (!d2) return;
    toast("Item created: " + d2.item.part_number, "ok");
    render(false);
  };
  const nsp = $("newscpart");
  if (nsp) nsp.onclick = () => newPartInSolidcraftWeb(pid);
  $("uploadbtn").onclick = () => pickFiles(pid);
  attachThumbs(v);
  await renderProjectTab(v);
}
async function renderProjectTab(v){
  const box = $("ptab");
  if (!box) return;
  if (ROUTE._ptab === "activity") await projectActivityTab(box);
  else if (ROUTE._ptab === "manufacturing") await projectMfgTab(box);
  else if (ROUTE._ptab === "settings") { projectSettingsTab(box); renderExternalIds(); }
  else await projectItemsTab(box);
}
// A tab strip of real buttons in a tablist; kbdKeys moves along it with the arrow keys.
function tabStripHtml(tabs, cur, attr){
  return "<div class='tabs' role='tablist'>" + tabs.map(t =>
    "<button type='button' role='tab' class='tab" + (cur === t[0] ? " on" : "") +
    "' aria-selected='" + (cur === t[0]) + "' tabindex='" + (cur === t[0] ? 0 : -1) +
    "' data-fk='tab:" + t[0] + "' data-" + attr + "='" + t[0] + "'>" + t[1] +
    (t[2] != null ? " <span class='count'>" + t[2] + "</span>" : "") + "</button>").join("") + "</div>";
}
function markTab(t){
  t.closest(".tabs").querySelectorAll(".tab").forEach(x => {
    const on = x === t;
    x.classList.toggle("on", on);
    x.setAttribute("aria-selected", String(on));
    x.tabIndex = on ? 0 : -1;
  });
}
async function projectItemsTab(box){
  box.innerHTML =
    "<div class='explorer' id='droproot'>" +
      "<div class='tree' id='exptree' role='tree' aria-label='Folders'>" + treeHTML() + "</div>" +
      "<div>" +
        "<div class='row' style='margin-bottom:8px'>" +
          "<input id='exq' aria-label='Filter items in this project' placeholder='Filter by part number, description, file name…' value='" + esc(ROUTE._q) + "' style='min-width:200px;flex:1'>" +
          "<select id='exsort' aria-label='Sort by'>" +
            "<option value='modified_at'>Last modified</option>" +
            "<option value='_name'>Name</option>" +
            "<option value='part_number'>Part number</option>" +
            "<option value='owner_name'>Owner</option>" +
          "</select>" +
          "<select id='exdir' aria-label='Sort direction'>" + dirOptions(ROUTE._sort) + "</select>" +
        "</div>" +
        "<div id='exptablewrap'></div>" +
      "</div>" +
      "<div class='dropzone hidden' id='dz'>⬆ Drop files to upload into " +
      esc(PMAP[ROUTE.pid] ? PMAP[ROUTE.pid].name : "this project") + "</div>" +
    "</div>";
  $("exsort").value = ROUTE._sort;
  $("exdir").value = ROUTE._dir;
  $("exsort").onchange = e => { ROUTE._sort = e.target.value; ROUTE._dir = defaultDir(ROUTE._sort); pushHash(); syncExpSort(); refreshExpTable(); };
  $("exdir").onchange = e => { ROUTE._dir = e.target.value; pushHash(); refreshExpTable(); };
  $("exq").addEventListener("input", e => { ROUTE._q = e.target.value; replaceHash(); refreshExpTable(); });
  wireExpTree();
  await refreshExpTable();
  // drag & drop
  const dr = $("droproot");
  let dragN = 0;
  dr.addEventListener("dragenter", e => { e.preventDefault(); dragN++; $("dz").classList.remove("hidden"); });
  dr.addEventListener("dragover", e => e.preventDefault());
  dr.addEventListener("dragleave", e => {
    e.preventDefault();
    if (--dragN <= 0){ dragN = 0; $("dz").classList.add("hidden"); }
  });
  dr.addEventListener("drop", async e => {
    e.preventDefault(); dragN = 0; $("dz").classList.add("hidden");
    const files = [...e.dataTransfer.files];
    if (!files.length) return;
    const f = await uploadModal(ROUTE.pid, files);
    if (f) doUpload(ROUTE.pid, f, files);
  });
}
async function projectActivityTab(box){
  if (!USERS.length) await loadCommon();
  const d = await api("GET", "/audit?limit=200").catch(() => ({ events: [] }));
  const pid = ROUTE.pid;
  const itemIds = new Set((ROUTE._items || []).map(i => i.id));
  const evs = (d.events || []).filter(ev =>
    (ev.object_type === "project" && ev.object_id === pid) ||
    (ev.object_type === "item" && itemIds.has(ev.object_id)));
  // The audit API returns at most the organisation's latest 200 events, with no
  // older pages, so say what was searched rather than "no activity".
  box.innerHTML = evs.length ? feed(evs) :
    emptyState("ic-activity", "No project activity in the latest 200 events",
      "The portal searches only the latest 200 events of the organization. Check-ins, releases and folder changes in this project appear when they happen. Older events do not show here.");
}
async function projectMfgTab(box){
  const mfg = (ROUTE._items || []).filter(it => it.classification === "MFG");
  box.innerHTML = mfg.length ? itemsTable(mfg, false) :
    emptyState("ic-manufacturing", "No manufacturing items in this project",
      "Create items in the MFG category. Their NC programs and production jobs show in the manufacturing hub.",
      "<div><button class='cta' data-go='mfg'>Open the manufacturing hub</button></div>");
  const g = box.querySelector("[data-go]");
  if (g) g.onclick = () => go("mfg");
  await attachThumbs(box);
  wireItemTable(box, {});
}
async function projectSettingsTab(box){
  const pid = ROUTE.pid;
  const p = PMAP[pid] || {};
  const main = p.main_assembly_id
    ? (ROUTE._items || []).find(i => i.id === p.main_assembly_id) : null;
  const maSection =
    "<div style='margin-top:14px;border-top:1px solid var(--line);padding-top:14px'>" +
      "<h2 class='sec' style='margin-bottom:6px'>Main assembly</h2>" +
      "<p class='dim' style='font-size:var(--fs-sm);margin:0 0 10px'>The item that the bill of materials starts from. Its preview is also the image of this project.</p>" +
      (main
        ? "<div class='row' style='align-items:center'>" +
            "<span class='thumb-sm pcov' data-thumb='/items/" + main.id + "/thumbnail'></span>" +
            "<div style='min-width:0'><div class='mono'>" + esc(main.part_number) + "</div>" +
            "<div class='dim'>" + esc(main.description || "(no description)") + "</div></div>" +
            "<div class='grow'></div>" +
            "<button class='small' id='ma-change'>Change</button> " +
            "<button class='small' id='ma-clear'>Clear</button>" +
          "</div>"
        : "<div class='row'><button class='cta' id='ma-set'>Set main assembly…</button></div>") +
      (p.main_assembly_id
        ? "<p style='margin:10px 0 0'><a id='ma-bom' href='#/bom?project=" + encodeURIComponent(pid) + "'>Open the bill of materials</a></p>" : "") +
    "</div>";
  box.innerHTML =
    "<div class='card' style='max-width:640px'>" +
    "<h2 class='sec'>Project settings</h2>" +
    "<div class='dmeta' style='margin:0'>" +
      "<div><span class='k'>Name</span> " + esc(p.name || "—") + "</div>" +
      "<div><span class='k'>Description</span> " + esc(p.description || "—") + "</div>" +
      "<div><span class='k'>Items</span> " + (ROUTE._items || []).length + "</div>" +
      "<div><span class='k'>Folders</span> " + (ROUTE._folders || []).length + "</div>" +
      "<div><span class='k'>Created</span> " + fmtDate(p.created_at) + "</div>" +
      "<div><span class='k'>State</span> " +
      (p.archived_at ? archBadge(true) : "<span class='dim'>active</span>") + "</div>" +
    "</div>" +
    maSection +
    "<div id='ext-ids-section' style='margin-top:var(--sp-3-5);border-top:1px solid var(--line);padding-top:var(--sp-3-5)'></div>" +
    "<div id='onshape-folder-section' style='margin-top:14px;border-top:1px solid var(--line);padding-top:14px'><h2 class='sec'>Onshape folder sync</h2><p class='dim'>Loading…</p></div>" +
    // The bundle import needs Dutchman; a server that turned it off in
    // Settings › System does not offer it (the route refuses it too).
    (toolOn("dutchman") ?
    "<div id='os-import-section' style='margin-top:14px;border-top:1px solid var(--line);padding-top:14px'>" +
    "<h2 class='sec'>Import from Onshape (Dutchman)</h2>" +
    "<p class='dim'>Fetches one Part Studio straight from Onshape with the Dutchman Onshape reader " +
    "(the Onshape API keys of the organization), checks the .onshape-bundle in as a new version, and converts it " +
    "to a SolidCraft design. The Dutchman channel must reference a build with the Onshape reader " +
    "(System › Dutchman). Re-importing the same Part Studio adds a version to the existing item.</p>" +
    "<div class='modal-field'><label>Part Studio URL</label>" +
    "<input id='os-import-url' placeholder='https://cad.onshape.com/documents/&lt;id&gt;/w/&lt;workspace&gt;/e/&lt;element&gt;'></div>" +
    "<div class='modal-field'><label>Name / part number (optional)</label><input id='os-import-name'></div>" +
    "<div class='row'><label style='display:inline-flex;gap:6px;align-items:center'><input type='checkbox' id='os-import-convert' checked> Check in the converted SolidCraft design</label> " +
    "<button id='os-import-go' class='primary'>Import</button></div>" +
    "<h3>Manual STEP fallback</h3>" +
    "<p class='dim'>Export STEP from Onshape, then upload it here to convert its geometry to SolidCraft. " +
    "This does not require Onshape API keys or the Dutchman Onshape reader. STEP does not include the original feature history. " +
    "The Part Studio URL above is optional for this upload. When you give it, the upload uses the linked item. This includes an item that a failed import left behind.</p>" +
    "<div class='modal-field'><label for='os-step-file'>Onshape STEP export</label><input id='os-step-file' type='file' accept='.step,.stp'></div>" +
    "<button id='os-step-go'>Upload STEP</button>" +
    "<p id='os-import-status' role='status' aria-live='polite' style='white-space:pre-wrap'></p>" +
    "</div>"
    : "") +
    (isRole("editor")
      ? "<div style='margin-top:14px;border-top:1px solid var(--line);padding-top:14px'>" +
        "<h2 class='sec'>Restore from history</h2>" +
        "<p class='dim' style='font-size:var(--fs-sm)'>Put this project (or one folder) back to the versions it held at a chosen time, as new check-ins — after a bad change or a corruption. " +
        "Items already at that time, items made after it and items someone has checked out are skipped and reported. Nothing is deleted: the history stays.</p>" +
        "<div class='row'><button id='rs-open' class='cta'>Restore as of a date…</button></div>" +
        "</div>"
      : "") +
    "<p class='dim' style='font-size:var(--fs-sm);margin-top:12px'>Part-number prefixes and release approval apply to the whole organization. Set them in Settings. Use the project menu (⋮) to archive or delete this project.</p>" +
    "</div>";
  const setBtn = $("ma-set"), chg = $("ma-change"), clr = $("ma-clear");
  if (setBtn) setBtn.onclick = () => chooseMainAssembly(pid);
  if (chg) chg.onclick = () => chooseMainAssembly(pid);
  if (clr) clr.onclick = () => setMainAssembly(pid, null);
  const rsOpen = $("rs-open");
  if (rsOpen) rsOpen.onclick = () => restoreAsOfDialog(pid);
  attachThumbs(box);
  const section = $("onshape-folder-section");
  try {
    const data = await api("GET", "/projects/" + pid + "/onshape-folder");
    if (!section.isConnected) return;
    if (!data.enabled) {
      section.innerHTML = "<h2 class='sec'>Onshape folder sync</h2><p class='dim'>Disabled in organization Settings.</p>";
    } else {
    const link = data.link;
    const result = link && link.result || {};
    section.innerHTML = "<h2 class='sec'>Onshape folder sync</h2>" +
      "<p class='dim'>Imports STEP files for parts and assemblies in the selected folder's direct documents, using each document's default workspace. Existing items in other projects are reported as conflicts.</p>" +
      "<div class='modal-field'><label>Onshape folder ID</label><input id='os-folder-id' value='" + esc(link ? link.folder_id : "") + "' placeholder='Onshape folder ID'></div>" +
      "<div class='row'><button id='os-folder-save'>Link folder</button> " + (link ? "<button id='os-folder-run' class='primary'" + (link.status === "running" ? " disabled" : "") + ">" + (link.status === "running" ? (link.cancel_requested ? "Ending…" : "Syncing…") : "Sync now") + "</button>" +
        (link.status === "running" && !link.cancel_requested && isRole("editor") ? "<button id='os-folder-end' title='Stop the sync between documents; what is imported so far stands'>End sync</button>" : "") : "") + "</div>" +
      (link ? "<p class='dim'>Linked: " + esc(link.folder_name) + " · " + esc(link.status === "cancelled" ? "ended" : link.status) + "</p>" : "") +
      (result.imported != null ? "<p>Imported or updated " + esc(result.imported) + " item(s) from " + esc(result.documents) + " document(s).</p>" : "") +
      (result.error ? "<p class='err'>" + esc(result.error) + "</p>" : "") +
      ((result.conflicts || []).length ? "<p>Conflicts:</p><ul>" + result.conflicts.map(x => "<li>" + esc(x) + "</li>").join("") + "</ul>" : "") +
      ((result.errors || []).length ? "<p>Errors:</p><ul>" + result.errors.map(x => "<li>" + esc(x) + "</li>").join("") + "</ul>" : "");
    $("os-folder-save").onclick = async () => {
      try { await api("PUT", "/projects/" + pid + "/onshape-folder", {folder_id:$("os-folder-id").value.trim()}); await renderProjectTab(); }
      catch(e){ toast("Onshape folder: " + e.message, "err"); }
    };
    const run = $("os-folder-run");
    if (run) run.onclick = async () => {
      try {
        await api("POST", "/projects/" + pid + "/onshape-folder/sync", {});
        refreshTasks();
        await renderProjectTab();
      }
      catch(e){ toast("Onshape sync: " + e.message, "err"); }
    };
    const endSync = $("os-folder-end");
    if (endSync) endSync.onclick = async () => {
      if (!confirm("End the sync now? It stops between documents; what is imported so far stands.")) return;
      try { await api("POST", "/projects/" + pid + "/onshape-folder/sync/end", {}); await renderProjectTab(); }
      catch(e){ toast("Onshape sync: " + e.message, "err"); }
    };
    if (link && link.status === "running") setTimeout(() => { if (section.isConnected && ROUTE.pid === pid && ROUTE._ptab === "settings") renderProjectTab(); }, 5000);
    }
  } catch(e) { if (section.isConnected) section.textContent = "Onshape folder sync: " + e.message; }
  const osGo = $("os-import-go");
  const stepGo = $("os-step-go"), status = $("os-import-status");
  stepGo.onclick = async () => {
    const file = $("os-step-file").files[0];
    if (!file) { toast("Choose an exported STEP file first", "err"); return; }
    const options = {
      url: $("os-import-url").value.trim(), name: $("os-import-name").value.trim(),
      convert: $("os-import-convert").checked
    };
    stepGo.disabled = true; osGo.disabled = true;
    status.textContent = "Uploading STEP" + (options.convert ? " and converting to SolidCraft…" : "…");
    try {
      const result = await importOnshapeStep(pid, file, options);
      status.textContent = "STEP saved to " + result.item.part_number + " as v" + result.version.seq +
        (options.convert ? ". The SolidCraft design is checked in. See the item's Versions tab." : ". See the item's Versions tab.");
      toast("Onshape STEP import complete", "ok");
    } catch(e) {
      status.textContent = "Could not import the STEP file: " + e.message;
      toast(status.textContent, "err", 10000);
    } finally {
      stepGo.disabled = false; osGo.disabled = false;
    }
  };
  if (osGo) osGo.onclick = async () => {
    const url = $("os-import-url").value.trim();
    if (!url) { toast("Paste a Part Studio link first", "err"); return; }
    const name = $("os-import-name").value.trim() || undefined;
    const convert = $("os-import-convert").checked;
    osGo.disabled = true; stepGo.disabled = true; osGo.textContent = "Importing…";
    status.textContent = "Starting Onshape import…";
    try {
      const r = await api("POST", "/projects/" + pid + "/onshape-import", {
        url, name
      });
      if (r.split) {
        status.textContent = "This Part Studio has several parts: " + (r.imported?.length ? r.imported.length + " part(s) imported as their own items." : "no part was imported.") + (r.errors?.length ? " Errors: " + r.errors.join("; ") : "");
        toast("Multi-part Part Studio: parts were imported separately", r.errors?.length ? "err" : "ok", 10000);
        return;
      }
      status.textContent = "Fetching from Onshape. Job: " + r.job.id + " (see Jobs).";
      toast("Getting the Part Studio from Onshape. This can take a while…", "ok", 10000);
      if (!await waitForVersionJob(r.job.id, { isConnected: true })) return;
      if (convert) {
        toast("Importing to SolidCraft…", "ok", 10000);
        const d = await api("GET", "/items/" + r.item.id);
        if (!d.head_version) throw new Error("the imported item has no version");
        await importVersionToSolidcraft(r.item.id, d.head_version);
      }
      toast("Onshape import complete", "ok");
      ALLITEMS = []; ALLITEMS_AT = 0;
      if (box.isConnected && ROUTE.pid === pid && ROUTE._ptab === "settings") await renderProjectTab();
    } catch(e) {
      status.textContent += "\nOnshape import failed: " + e.message +
        "\nYou can upload an exported STEP below to import the geometry instead.";
      toast("Onshape import: " + e.message, "err", 10000);
    } finally {
      stepGo.disabled = false;
      if (osGo.isConnected) { osGo.disabled = false; osGo.textContent = "Import"; }
    }
  };
}

// Puts a project (or one folder of it) back to the versions it held at a chosen time, as new
// check-ins. The date and the scope come first; a dry run shows the plan before anything is
// written; the result names every item, restored and skipped.
const RESTORE_SKIP_TEXT = {
  already_current: "already at that date",
  no_version_at_date: "made after that date (no version at it)",
  checked_out: "checked out",
};
async function restoreAsOfDialog(pid){
  const folders = ROUTE._folders || [];
  const asked = await openModal("Restore as of a date", [
    { id:"date", label:"Date and time (UTC)", placeholder:"2026-12-01T14:30", required:true },
    { id:"folder", label:"Restore", type:"select", value:"",
      options:[{value:"",label:"Entire project"}]
        .concat(folders.map(x => ({ value:x.id, label:x.name }))) },
  ], {
    label:"Preview", busyLabel:"Reading history…",
    onSubmit: async f => {
      const plan = await api("POST", "/projects/" + pid + "/restore-as-of",
        { as_of: f.date.trim(), folder_id: f.folder || null, dry_run: true });
      if (!plan.restored)
        throw new Error("Nothing to restore: every item in scope is already at that date, or was made after it.");
      return { date: f.date.trim(), folder: f.folder || null, plan };
    },
  }, "<div class='modal-note' style='margin-bottom:10px'>Every item whose head is not the version it held at that time gets that version checked in again, as a new version, with its references and preview. " +
    "Items already at the time, items made after it and items someone has checked out are skipped and reported. The history stays; nothing is deleted.</div>");
  if (!asked) return;
  const { date, folder, plan } = asked;
  const items = plan.items || [];
  const restored = items.filter(x => x.action === "restored");
  const skipped = items.filter(x => x.action !== "restored");
  const listHtml = list => list.length
    ? "<ul style='margin:6px 0;padding-left:18px'>" + list.map(x =>
        "<li><span class='mono'>" + esc(x.part_number) + "</span> " +
        (x.action === "restored"
          ? "v" + esc(x.from_seq) + " → new version"
          : "skipped: " + esc(RESTORE_SKIP_TEXT[x.reason] || x.reason || "unknown reason")) + "</li>").join("") + "</ul>"
    : "";
  const go2 = await openModal("Restore " + restored.length + " item" + (restored.length === 1 ? "" : "s") + "?", [], {
    label:"Restore", busyLabel:"Restoring…", danger:true,
    onSubmit: async () => await api("POST", "/projects/" + pid + "/restore-as-of",
      { as_of: date, folder_id: folder, dry_run: false }),
  }, "<div class='modal-note'>Back to <b>" + esc(fmtDate(plan.as_of)) + "</b>:</div>" +
    "<p style='margin:6px 0'><b>Restore (" + restored.length + ")</b></p>" + listHtml(restored) +
    (skipped.length ? "<p style='margin:6px 0'><b>Skip (" + skipped.length + ")</b></p>" + listHtml(skipped) : ""));
  if (!go2) return;
  const done = go2.items || [];
  const okN = done.filter(x => x.action === "restored").length;
  const skipN = done.length - okN;
  await openModal("Restore finished", [], { label:"Done" },
    "<p>Restored " + okN + " item" + (okN === 1 ? "" : "s") + " to " + esc(fmtDate(go2.as_of)) +
    (skipN ? "; skipped " + skipN + "." : ".") + "</p>" +
    (skipN ? listHtml(done.filter(x => x.action !== "restored")) : ""));
  toast("Restored " + okN + " item" + (okN === 1 ? "" : "s"), "ok");
  render(false);
}

// A project's external IDs (its external_ids object from the API) as [system, id] pairs, by system.
function externalIdRows(ids){
  if (!ids || typeof ids !== "object" || Array.isArray(ids)) return [];
  return Object.keys(ids).sort().map(s => [s, String(ids[s])]);
}
// The sorted unique system names that the projects of the array use. The add form offers them.
function knownExternalSystems(projects){
  const set = new Set();
  for (const p of projects || []){
    if (p && p.external_ids && typeof p.external_ids === "object")
      for (const s of Object.keys(p.external_ids)) set.add(s);
  }
  return [...set].sort();
}
// The rule the server applies to a system name. The value is the name as the server stores it.
function checkExternalSystem(raw){
  const value = String(raw ?? "").trim().toLowerCase();
  if (!value) return { value, error: "Enter a system name." };
  if (value.length > 40) return { value, error: "Use at most 40 characters." };
  if (!/^[a-z0-9][a-z0-9._-]*$/.test(value))
    return { value, error: "Use lowercase letters, digits, dots, hyphens or underscores. Start with a letter or a digit." };
  return { value, error: "" };
}
// The rule the server applies to an external ID. Case is kept.
function checkExternalId(raw){
  const value = String(raw ?? "").trim();
  if (!value) return { value, error: "Enter the ID." };
  if ([...value].length > 200) return { value, error: "Use at most 200 characters." };
  if (/[\u0000-\u001f\u007f-\u009f]/.test(value)) return { value, error: "Remove the control characters." };
  return { value, error: "" };
}
// The External IDs section of a project's settings: the table of IDs and, for editors, the add form.
// Every value is escaped. A viewer gets no Remove button and no form.
function externalIdsHtml(p, canEdit, systems){
  const rows = externalIdRows(p && p.external_ids);
  let html =
    "<h2 class='sec' style='margin-bottom:6px'>External IDs</h2>" +
    "<p class='dim' style='font-size:var(--fs-sm);margin:0 0 10px'>The IDs that outside systems, such as a CRM or an ERP, use for this project. An outside system can find this project by its ID through the API.</p>";
  if (rows.length){
    html += "<table><thead><tr><th>System</th><th>External ID</th>" + (canEdit ? "<th></th>" : "") + "</tr></thead><tbody>" +
      rows.map(r => "<tr><td class='mono'>" + esc(r[0]) + "</td><td class='mono'>" + esc(r[1]) + "</td>" +
        (canEdit ? "<td style='white-space:nowrap'><button type='button' class='small' data-ext-rm='" + esc(r[0]) +
          "' aria-label='Remove the " + esc(r[0]) + " ID'>Remove</button></td>" : "") + "</tr>").join("") +
      "</tbody></table>";
  } else {
    html += "<p class='dim'>" + (canEdit
      ? "No external IDs yet. Add the ID that an outside system uses for this project."
      : "No external IDs yet. An editor can add the ID that an outside system uses for this project.") + "</p>";
  }
  if (canEdit){
    html += "<form id='ext-add' novalidate>" +
      "<div class='modal-field'><label for='ext-system'>System</label>" +
      "<input id='ext-system' list='ext-systems' autocomplete='off' placeholder='e.g. crm' aria-describedby='ext-system-msg'>" +
      "<datalist id='ext-systems'>" + (systems || []).map(s => "<option value='" + esc(s) + "'></option>").join("") + "</datalist>" +
      "<p id='ext-system-msg' class='errtext'></p></div>" +
      "<div class='modal-field'><label for='ext-value'>External ID</label>" +
      "<input id='ext-value' autocomplete='off' placeholder='e.g. 1042' aria-describedby='ext-value-msg'>" +
      "<p id='ext-value-msg' class='errtext'></p></div>" +
      "<p id='ext-replace-note' role='status' class='dim'></p>" +
      "<button type='submit' id='ext-add-go'>Add external ID</button>" +
      "</form>";
  }
  return html;
}
// Draw the External IDs section in the settings tab and wire it. projectSettingsTab writes the empty
// section first, so this only fills it. Each change stores the project the server returns and draws again.
function renderExternalIds(){
  const box = $("ext-ids-section");
  if (!box || !box.isConnected || ROUTE._ptab !== "settings") return;
  const pid = ROUTE.pid;
  const canEdit = isRole("editor");
  box.innerHTML = externalIdsHtml(PMAP[pid] || {}, canEdit, knownExternalSystems(PROJECTS));
  if (!canEdit) return;
  const storeProject = proj => {
    PMAP[proj.id] = proj;
    const i = PROJECTS.findIndex(x => x.id === proj.id);
    if (i >= 0) PROJECTS[i] = proj;
  };
  const idsNow = () => (PMAP[pid] && PMAP[pid].external_ids) || {};
  const form = $("ext-add"), sys = $("ext-system"), val = $("ext-value");
  const sysMsg = $("ext-system-msg"), valMsg = $("ext-value-msg");
  const note = $("ext-replace-note"), go = $("ext-add-go");
  const showErr = (input, msg, text) => {
    msg.textContent = text || "";
    if (text) input.setAttribute("aria-invalid", "true"); else input.removeAttribute("aria-invalid");
  };
  const syncNote = () => {
    const ids = idsNow();
    const s = checkExternalSystem(sys.value).value;
    const has = !!s && Object.prototype.hasOwnProperty.call(ids, s);
    note.textContent = has ? "This project has a " + s + " ID (" + ids[s] + "). Adding replaces it." : "";
    go.textContent = has ? "Replace external ID" : "Add external ID";
  };
  // Check on blur, then keep a shown error up to date while the user types.
  sys.onblur = () => { if (sys.value.trim()) showErr(sys, sysMsg, checkExternalSystem(sys.value).error); };
  sys.oninput = () => {
    syncNote();
    if (sys.getAttribute("aria-invalid") === "true") showErr(sys, sysMsg, checkExternalSystem(sys.value).error);
  };
  val.onblur = () => { if (val.value.trim()) showErr(val, valMsg, checkExternalId(val.value).error); };
  val.oninput = () => {
    if (val.getAttribute("aria-invalid") === "true") showErr(val, valMsg, checkExternalId(val.value).error);
  };
  form.onsubmit = async ev => {
    ev.preventDefault();
    const s = checkExternalSystem(sys.value), v = checkExternalId(val.value);
    showErr(sys, sysMsg, s.error);
    showErr(val, valMsg, v.error);
    if (s.error || v.error){ (s.error ? sys : val).focus(); return; }
    go.disabled = true; go.textContent = "Adding…";
    try {
      const res = await api("PUT", "/projects/" + pid + "/external-ids/" + encodeURIComponent(s.value), { external_id: v.value });
      storeProject(res.project);
      renderExternalIds();
      const again = $("ext-system"); if (again) again.focus();
    } catch(e){
      if (!form.isConnected) return;
      go.disabled = false; syncNote();
      if (e.status === 409){
        showErr(val, valMsg, capFirst(e.message).replace(/\.?$/, ".") + " Remove it from that project first, or check the ID.");
        val.focus();
      } else if (e.status === 400 || e.status === 422){
        const onSystem = /system/i.test(e.message);
        showErr(onSystem ? sys : val, onSystem ? sysMsg : valMsg, capFirst(e.message).replace(/\.?$/, "."));
        (onSystem ? sys : val).focus();
      } else toast("External ID not saved: " + e.message, "err");
    }
  };
  box.querySelectorAll("[data-ext-rm]").forEach(b => b.onclick = async () => {
    const s = b.dataset.extRm;
    const old = idsNow()[s];
    b.disabled = true; b.textContent = "Removing…";
    try {
      const res = await api("DELETE", "/projects/" + pid + "/external-ids/" + encodeURIComponent(s));
      storeProject(res.project);
      renderExternalIds();
      const f = $("ext-system"); if (f) f.focus();
      toast("Removed the " + s + " ID " + old, "ok", { action: { label: "Undo", run: async () => {
        try {
          const back = await api("PUT", "/projects/" + pid + "/external-ids/" + encodeURIComponent(s), { external_id: old });
          storeProject(back.project);
          renderExternalIds();
          const f2 = $("ext-system"); if (f2) f2.focus();
        } catch(e){ toast("External ID not restored: " + e.message, "err"); }
      } } });
    } catch(e){
      b.disabled = false; b.textContent = "Remove";
      toast("External ID not removed: " + e.message, "err");
    }
  });
}

// A manual export stays a STEP source; linking it to Onshape never changes the
// format passed to Dutchman. No Onshape network access or API keys are needed.
async function importOnshapeStep(pid, file, options){
  if (!/\.(step|stp)$/i.test(file.name)) throw new Error("Choose a .step or .stp file");
  if (!file.size) throw new Error("The STEP file is empty");
  let source = null, item;
  if (options.url) {
    const match = options.url.match(/^https:\/\/(?:cad\.)?onshape\.com\/documents\/([a-f\d]{24})\/(w|v)\/([a-f\d]{24})\/e\/([a-f\d]{24})(?:[/?#]|$)/i);
    if (!match) throw new Error("Use a Part Studio workspace or version URL, or leave the URL blank");
    source = { document:match[1], element:match[4] };
    const found = await api("GET", "/integrations/onshape/lookup?document_id=" + source.document + "&element_id=" + source.element);
    item = found.item;
    if (item && item.project_id !== pid)
      throw new Error("This Part Studio is already linked to an item in another project");
  }
  if (!item) {
    const created = await api("POST", "/projects/" + pid + "/items", {
      description:options.name || file.name.replace(/\.[^.]+$/, ""),
      part_number:options.name || null, classification:"BE", folder_id:null
    });
    item = created.item;
  }
  if (source) {
    for (const [key, value] of [["onshape.document_id", source.document], ["onshape.element_id", source.element], ["onshape.url", options.url]])
      await api("PUT", "/items/" + item.id + "/properties/" + encodeURIComponent(key), { value, value_type:"string" });
  }
  const result = await checkinItem(item.id, file, "Manual Onshape STEP export" + (options.url ? " from " + options.url : ""), undefined, "head");
  ALLITEMS = []; ALLITEMS_AT = 0;
  if (options.convert) {
    try {
      await importVersionToSolidcraft(item.id, result.version);
    } catch(e) {
      throw new Error("STEP saved to " + item.part_number + " as v" + result.version.seq +
        ", but the SolidCraft conversion did not finish: " + String(e.message).replace(/\.$/, "") + ". Choose Convert to SolidCraft again on the item's Versions tab.");
    }
  }
  return { item, version:result.version };
}

// ── item detail ─────────────────────────────────────────────────────────
function detailTabs(){
  const d = DETAIL.data;
  const vs = d && d.versions ? d.versions.length : 0;
  return [
    ["overview", "Overview"],
    ["preview", "Preview"],
    ["versions", "Versions", vs || null],
    ["files", "Files", (DETAIL.docs || []).length || null],
    ["revisions", "Revisions", (DETAIL.revs || []).length || null],
    ["outputs", "Outputs"],
    ["mfg", "Sheet metal"],
    ["whereused", "Where used", DETAIL.whereUsedCount || null],
    ["comments", "Comments", (DETAIL.comments || []).length || null],
    ["activity", "Activity"],
    ["perm", "Access"],
  ];
}
function sourceFilename(vv, d){ return vv.filename || (d.file && d.file.filename) || ""; }
function versionDownloadName(vv,d){
  const name=sourceFilename(vv,d)||d.item.part_number, dot=name.lastIndexOf(".");
  return dot>0 ? name.slice(0,dot)+"-v"+vv.seq+name.slice(dot) : name+"-v"+vv.seq;
}
async function downloadDesign(path, filename){
  try {
    const buf = await api("GET", path);
    const a = document.createElement("a");
    a.href = URL.createObjectURL(new Blob([buf]));
    a.download = filename;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 4000);
  } catch(e){ toast("Download: " + e.message, "err"); }
}
// Formats the server's `cad.solidcraft` job converts: native CAD goes through
// Dutchman (feature history where it maps), geometry-only formats through the
// SolidCraft CLI.
const CONVERTIBLE_EXTS = ["f3d","f3z","sldprt","sldasm","catpart","pvz","sat","sab","smt","smb",
  "onshape-bundle",
  "step","stp","igs","iges","ipt","iam","fcstd","3dm","stl","obj","3mf","glb","gltf"];
function extOf(filename){
  const n = String(filename || ""); const dot = n.lastIndexOf(".");
  return dot > 0 ? n.slice(dot + 1).toLowerCase() : "";
}
function nativeConversionAllowed(vv, d){
  const ext = String(vv.native_format || extOf(sourceFilename(vv,d))).toLowerCase();
  return CONVERTIBLE_EXTS.includes(ext);
}
function convertibleByName(filename){
  return CONVERTIBLE_EXTS.includes(extOf(filename));
}
function serverPreviewAllowed(vv,d){
  return nativeConversionAllowed(vv,d) || /\.(sc|solidcraft|solvecraft|json)$/i.test(sourceFilename(vv,d));
}
// The web editor a file opens in, when the server offers it: a tool turned
// off in Settings › System is not offered (PdmEditors.forFile knows the file
// types; the Install switch decides).
function webEditorFor(mime, name){
  const app = PdmEditors.forFile(mime, name);
  return app && toolOn(app.id) ? app : null;
}
function nativeAction(vv,d){
  if (!toolOn("dutchman")) return "";
  if (!vv || !isRole("editor") || (!vv.derived_solidcraft_sha256 && !nativeConversionAllowed(vv,d))) return "";
  return "<button class='small' data-native='" + vv.id +
    "' title='Import this version into SolidCraft with Dutchman (keeping the editable feature tree where it maps) and check the result in as a new version'>" +
    "Convert to SolidCraft</button>";
}
// ── SolidCraft web (the CAD app, bundled in the image and run in a same-origin
// iframe): it fetches the version's design bytes from PDM's public design route,
// and "Save to PDM" checks the edited design back in as a new immutable version. ──
function isNativeDesign(vv,d){
  return /\.(sc|solidcraft|solvecraft|json)$/i.test(sourceFilename(vv,d));
}
function solidcraftWebOpenable(vv,d){
  if (!vv) return false;
  // The server turned the SolidCraft web editor off in Settings › System:
  // there is nothing to open it in.
  if (!toolOn("solidcraft-web")) return false;
  if (isNativeDesign(vv,d)) return true;
  if (vv.derived_solidcraft_sha256) return true;
  return isRole("editor") && nativeConversionAllowed(vv,d);
}
async function openSolidcraftWeb(itemId, versionId){
  try {
    const d = await api("GET", "/items/" + itemId);
    const version = versionId ? (d.versions || []).find(v => v.id === versionId) : d.head_version;
    if (!version) throw new Error("No version available to open");
    const openedVersionId = version.id;
    let designName;
    if (isNativeDesign(version,d)){
      designName = sourceFilename(version,d);
    } else {
      if (!version.derived_solidcraft_sha256){
        const result = await api("POST", "/versions/" + openedVersionId + "/solidcraft");
        if (!result.artifact.sha256 && result.job) await waitForVersionJob(result.job.id, { isConnected:true });
        const data = await api("GET", "/items/" + itemId);
        const cur = (data.versions || []).find(v => v.id === openedVersionId);
        if (!cur || !cur.derived_solidcraft_sha256)
          throw new Error((cur && cur.derived_solidcraft_error) || "No SolidCraft design available for this version");
      }
      const meta = await api("GET", "/versions/" + openedVersionId + "/solidcraft");
      designName = meta.filename;
    }
    if (!designName) throw new Error("This version has no file name to open");
    // The editor's fetch sends no credentials, so it gets a short-lived signed link;
    // Download original asks for a fresh one.
    const designLink = async () => (await api("POST", "/versions/" + openedVersionId + "/design-link")).url;
    await PdmEditors.openSolidcraft({ version, name: designName,
      designUrl: await designLink(), designLink,
      checkin: isRole("editor") ? makeScCheckin(itemId, version, designName) : null,
      onSaved: () => { if (CUR_RELOAD) CUR_RELOAD(); },
      askNote: o => editorNoteDialog(o),
    });
  } catch(e){ toast("SolidCraft web: " + e.message, "err", 8000); }
}
// Check the design bytes into the item as a new immutable version (checking
// the item out first when unheld). base null = the item's first version.
async function scCheckin(itemId, base, versionId, designName, buffer, message){
  const cur = await api("GET", "/items/" + itemId);
  if (base !== null && (!cur.head_version || cur.head_version.id !== versionId))
    throw new Error("The current version changed after you opened this design. Download your edits and compare them with the latest version.");
  if (cur.lock && (cur.lock.user_id !== myId() || (cur.lock.workstation && cur.lock.workstation !== location.hostname)))
    throw lockHeldError(cur.lock);
  // A checkout taken here is let go again if the check-in fails, so no lock is left behind.
  const took = !cur.lock;
  if (took) await api("POST", "/items/" + itemId + "/checkout", { workstation:location.hostname });
  let result;
  try {
    const up = await api("PUT", "/blobs", null, new Uint8Array(buffer));
    result = await api("POST", "/items/" + itemId + "/checkin", {
      sha256:up.blob.sha256, base_version:base, commit_message:message,
      filename:designName, mime_type:"application/octet-stream", workstation:location.hostname,
    });
  } catch(e){
    if (took) await api("DELETE", "/items/" + itemId + "/checkout?" + workstationQuery()).catch(() => {});
    throw e;
  }
  ALLITEMS = []; ALLITEMS_AT = 0;
  return result.version;
}
// Successive check-ins of one design (the editor's Save to PDM button): the
// base tracks the newest version this session checked in.
function makeScCheckin(itemId, version, designName){
  let head = version;
  return async (buffer, message) => {
    const v = await scCheckin(itemId, head.seq, head.id, designName, buffer, message);
    head = v;
    return v;
  };
}
// "New part in SolidCraft web" (project explorer): a blank SolidCraft web
// session; Save to PDM asks for the item's metadata (part number blank =
// auto-assign from the org's prefix) and checks the design in as v1.
async function newPartInSolidcraftWeb(pid){
  try {
    const fd = await api("GET", "/projects/" + pid + "/folders").catch(() => ({ folders: [] }));
    const folders = fd.folders || [];
    await PdmEditors.openSolidcraft({
      createNew: isRole("editor") ? async (buffer, into) => {
        const cls = await categoryOptions();
        const f = await openModal("New item", [
          { id:"desc", label:"Description", required:true, placeholder:"e.g. Mounting bracket" },
          { id:"pn", label:"Part number (blank = auto-assign from the category prefix)" },
          { id:"cls", label:"Category", type:"select", options:cls, value:cls[0].value },
          { id:"folder", label:"Folder", type:"select", options:folderPathOptions(folders) },
          { id:"msg", label:"Version message", value:"Created in SolidCraft web" },
        ], "Create part", null, into);
        if (!f) return null;
        const created = await api("POST", "/projects/" + pid + "/items",
          { part_number: f.pn || null, description: f.desc,
            classification: f.cls, folder_id: f.folder || null });
        const item = created.item;
        const filename = item.part_number + ".sc";
        const version = await scCheckin(item.id, null, null, filename, buffer, f.msg || "Created in SolidCraft web");
        return { item, version, checkin: makeScCheckin(item.id, version, filename) };
      } : null,
      onSaved: () => { render(false); },
      askNote: o => editorNoteDialog(o),
    });
  } catch(e){ toast("SolidCraft web: " + e.message, "err", 8000); }
}
function wireNativeActions(root){
  root.querySelectorAll("[data-native]").forEach(b => { b.onclick = () => nativeVersionAction(b.dataset.native,b); });
}
// Dutchman feature-tree conversions can run for many minutes, so the poll is
// generous (15 min); the Dashboard's Active jobs list shows progress meanwhile.
async function waitForVersionJob(id,button){
  for (let i=0;i<900;i++) {
    if (!button.isConnected) return false;
    const {job} = await api("GET","/jobs/"+id);
    if (job.status === "done") return true;
    if (["dead","failed"].includes(job.status)) throw new Error(job.last_error || "Processing failed");
    if (job.status === "cancelled") throw new Error("The task was ended while it was running.");
    await new Promise(resolve=>setTimeout(resolve,1000));
  }
  throw new Error("Still processing. The Dashboard shows the progress under Active jobs. Choose the action again later to get the result.");
}
async function refreshVersionInfo(itemId,vid){
  const data = await api("GET","/items/"+itemId);
  if (DETAIL.id !== itemId || !$("dtab")) return null;
  DETAIL.data = data;
  const vv = data.versions.find(v=>v.id===vid);
  return vv;
}
// Shared "import to SolidCraft": converts the given version through the
// server's `cad.solidcraft` job (Dutchman for native CAD, with the feature
// tree where it maps; the SolidCraft CLI for geometry-only formats), then
// checks the resulting .sc in as a new immutable version. The source version
// is preserved.
async function importVersionToSolidcraft(itemId, version, button){
  if (!version.derived_solidcraft_sha256){
    if (button) button.textContent = "Converting…";
    const result = await api("POST","/versions/"+version.id+"/solidcraft");
    if (!result.artifact.sha256 && result.job)
      await waitForVersionJob(result.job.id, { isConnected: () => true });
    const data = await api("GET","/items/"+itemId);
    const cur = data.versions.find(v=>v.id===version.id);
    if (!cur || !cur.derived_solidcraft_sha256)
      throw new Error((cur && cur.derived_solidcraft_error) || "The conversion did not produce a native design");
  }
  const meta = await api("GET","/versions/"+version.id+"/solidcraft");
  const item = await api("GET","/items/"+itemId);
  const dup = (item.versions||[]).find(v=>v.sha256 === meta.artifact.sha256);
  if (dup){ toast("Already imported to SolidCraft. See v"+dup.seq+".","ok"); return; }
  if (item.lock && (item.lock.user_id !== myId() || (item.lock.workstation && item.lock.workstation !== location.hostname)))
    throw lockHeldError(item.lock);
  if (button) button.textContent = "Checking in…";
  if (!item.lock) await api("POST","/items/"+itemId+"/checkout",{workstation:location.hostname});
  const bytes = await api("GET","/versions/"+version.id+"/solidcraft/blob");
  const up = await api("PUT","/blobs",null,new Uint8Array(bytes));
  const attempt = await api("POST","/items/"+itemId+"/checkin",{
    sha256:up.blob.sha256, size:up.blob.size_bytes,
    base_version: item.head_version ? item.head_version.seq : null,
    commit_message:"Converted v"+version.seq+" to SolidCraft",
    filename:meta.filename, mime_type:"application/octet-stream", workstation:location.hostname,
  });
  toast("Imported to SolidCraft as v"+attempt.version.seq+". The source version stays as it was.","ok",7000);
  ALLITEMS = []; ALLITEMS_AT = 0;
  CUR_RELOAD && CUR_RELOAD();
}
// From the version rows / item header (detail view).
async function nativeVersionAction(vid,button){
  const itemId = DETAIL.id;
  const version = DETAIL.data.versions.find(v=>v.id===vid);
  if (!version) return;
  button.disabled = true;
  try {
    await importVersionToSolidcraft(itemId, version, button);
  } catch(e){ toast("Could not convert to SolidCraft: "+e.message,"err",8000); }
  finally {
    button.disabled=false;
    button.textContent = "Convert to SolidCraft";
  }
}
// From the items list (right-click menu and ⋮): import the item's head version.
async function importItemHead(it){
  try {
    const d = await api("GET", "/items/" + it.id);
    const vv = d.head_version;
    if (!vv) throw new Error("No version to import");
    if (isNativeDesign(vv, d)) { toast("Already a native SolidCraft design","ok"); return; }
    if (!nativeConversionAllowed(vv, d)) throw new Error("This file type does not convert to SolidCraft");
    toast("Importing to SolidCraft with Dutchman. This can take a few minutes…","ok",10000);
    await importVersionToSolidcraft(it.id, vv);
  } catch(e){ toast("Could not import to SolidCraft: "+e.message,"err",8000); }
}
async function regenerateVersionPreview(vid,button){
  const itemId=DETAIL.id;
  button.disabled=true;button.textContent="Rendering…";
  try {
    const {job}=await api("POST","/versions/"+vid+"/preview");
    if (!await waitForVersionJob(job.id,button)) return;
    const vv=await refreshVersionInfo(itemId,vid);
    if (!vv) return;
    if (vv.thumbnail_error) throw new Error(vv.thumbnail_error);
    if (!vv.thumbnail_sha256) throw new Error("No preview was produced");
    const paths=["/versions/"+vid+"/thumbnail"];
    if (DETAIL.data.head_version.id===vid) paths.push("/items/"+itemId+"/thumbnail");
    for(const path of paths){ const old=THUMB_CACHE.get(path); if(old)URL.revokeObjectURL(old); THUMB_CACHE.delete(path); }
    document.querySelectorAll("[data-thumb]").forEach(el=>{if(paths.includes(el.getAttribute("data-thumb")))el.replaceChildren();});
    await attachThumbs(document);
    if(DETAIL.tab==="preview" && $("pvver") && $("pvver").value===vid) await loadPreview(vid);
    toast("Preview regenerated","ok");
  } catch(e){toast("Preview: "+e.message,"err",8000);}
  finally{button.disabled=false;button.textContent="Regenerate preview";}
}
async function viewDetail(v){
  const id = ROUTE.id;
  if (!PROJECTS.length || !USERS.length) await loadCommon();
  const [d, revs, coms, used, docs, handoffs] = await Promise.all([
    api("GET", "/items/" + id),
    api("GET", "/items/" + id + "/revisions").catch(() => ({ revisions: [] })),
    api("GET", "/items/" + id + "/comments").catch(() => ({ comments: [] })),
    api("GET", "/items/" + id + "/where-used").catch(e => ({ error: e.message })),
    api("GET", "/items/" + id + "/documents").catch(() => ({ documents: [] })),
    // The open handoff requests (issue #189): the banner and the header button read them.
    api("GET", "/items/" + id + "/handoffs").catch(() => ({ requests: [] }))
  ]);
  DETAIL.id = id;
  DETAIL.data = d;
  DETAIL.revs = revs.revisions || [];
  DETAIL.comments = coms.comments || [];
  DETAIL.whereUsed = used;
  DETAIL.whereUsedCount = whereUsedCount(used);
  DETAIL.docs = docs.documents || [];
  DETAIL.handoffs = handoffs.requests || [];
  DETAIL.folderCache = null;
  if (ROUTE._tab){ DETAIL.tab = ROUTE._tab; delete ROUTE._tab; }
  const it = d.item, head = d.head_version, lock = d.lock;
  const proj = PMAP[it.project_id] || {};
  // This computer holds the lease when the user holds it on this host. The same user on another
  // computer holds it elsewhere: the user may take it over. An admin may release any lease.
  const mine = !!lock && lock.user_id === myId() && (!lock.workstation || lock.workstation === location.hostname);
  const takeOver = !!lock && lock.user_id === myId() && !mine;
  const releasable = !!lock && lock.user_id !== myId() && isRole("admin");
  v.innerHTML =
    "<div class='row' style='margin-bottom:4px'>" +
    "<button id='dback' class='small'>← " + esc(ROUTE.origin === "explorer" ? (proj.name || "Project") : "Back") + "</button>" +
    "</div>" +
    "<div class='dhead'>" +
      "<span class='thumb' data-thumb='/items/" + id + "/thumbnail' style='width:52px;height:52px'></span>" +
      "<div style='min-width:0'>" +
        "<div class='nm'>" + esc(itemName(it)) + " " + revBadge(it.latest_revision) + archBadge(it.archived_at) + "</div>" +
        "<div class='dim'>" + esc(it.part_number) + " · " + esc(proj.name || "") + " · " +
        esc(it.classification || "") + " " + stateBadge(it.lifecycle_state) +
        (lock ? " · <span style='color:var(--warn)'>" + kindSvg("ic-lock") + " " + esc(lockSummary(lock)) + "</span>" : "") +
        "</div>" +
      "</div>" +
      "<div class='grow'></div>" +
      (head && solidcraftWebOpenable(head,d) ?
        "<button id='dscweb' class='small' title='Open the current version in the SolidCraft web CAD app'>Edit in SolidCraft</button>" : "") +
      (head ? "<button id='ddownload' class='small'>Download</button>" : "") +
      (head ? "<button id='dpackage' class='small' title='Package this item (and its children) for production: one ZIP with a manifest'>Package</button>" : "") +
      (head ? nativeAction(head,d) : "") +
      (head && webEditorFor(head.mime_type || (d.file && d.file.mime_type), d.file && d.file.filename) ?
        "<button id='dwebeditor' class='small'>Open in web editor</button>" : "") +
      "<button id='dco' class='small'" + (lock && !mine ? " disabled" : "") + ">" +
        (lock ? (mine ? "Undo checkout" : "Checked out") : "Check out") + "</button>" +
      (takeOver ? "<button id='dtake' class='small'>Take over</button>" : "") +
      (releasable ? "<button id='drelease' class='small'>Release lease</button>" : "") +
      (lock && lock.user_id !== myId() && !openHandoff(DETAIL.handoffs) ?
        "<button id='dhandoff' class='small' title='Ask the holder to hand this item over'>Request handoff</button>" : "") +
      "<input type='file' id='dfile' class='hidden'>" +
      "<button id='dnew' class='small primary'" + (lock && !mine ? " disabled title='" +
        esc(lockName(lock) + " has this item checked out. You can check in a new version after they check in or choose Undo checkout.") + "'" : "") +
        ">⬆ Check in</button>" +
      "<button id='drel' class='small'" + (head ? "" : " disabled") + ">Release revision</button>" +
      "<button id='dkebab' class='kebab-btn vis' title='Item actions'>⋮</button>" +
    "</div>" +
    (DETAIL.conflict && DETAIL.conflict.itemId === id ? conflictBannerHtml() : "<div id='dbanner'></div>") +
    handoffBannerHtml(DETAIL.handoffs) +
    tabStripHtml(detailTabs(), DETAIL.tab, "t") +
    "<div id='dtab'></div>";
  await attachThumbs(v);
  v.querySelectorAll(".tab[data-t]").forEach(t => t.addEventListener("click", () => {
    DETAIL.tab = t.dataset.t;
    markTab(t);
    pushHash();
    renderDetailTab();
  }));
  $("dback").onclick = leaveDetail;
  if ($("dscweb")) $("dscweb").onclick = () => openSolidcraftWeb(id);
  if ($("ddownload")) $("ddownload").onclick = () => downloadLatest({ id, filename:d.file && d.file.filename, part_number:it.part_number });
  if ($("dpackage")) $("dpackage").onclick = () => openPackageDialog([id], { assembly: it.classification });
  if ($("dwebeditor")) $("dwebeditor").onclick = () => openWebEditor(id);
  wireNativeActions(v);
  if ($("dtake")) $("dtake").onclick = () => takeOverLease(id, lock);
  if ($("drelease")) $("drelease").onclick = () => releaseLease(id, lock);
  if ($("dhandoff")) $("dhandoff").onclick = () => doHandoffRequest(d.item);
  const dhandoffReply = $("dhandoff-reply");
  if (dhandoffReply) dhandoffReply.onclick = () => doHandoffReply(openHandoff(DETAIL.handoffs));
  const dhandoffCancel = $("dhandoff-cancel");
  if (dhandoffCancel) dhandoffCancel.onclick = () => doHandoffCancel(openHandoff(DETAIL.handoffs));
  $("dco").onclick = async () => {
    try {
      if (lock) await api("DELETE", "/items/" + id + "/checkout?" + workstationQuery());
      else await api("POST", "/items/" + id + "/checkout", { workstation: location.hostname });
      toast(lock ? "Lock ended" : "Checked out", "ok");
      CUR_RELOAD && CUR_RELOAD();
    } catch(e){ toast((lock ? "Could not end the lock: " : "Could not check out: ") + e.message, "err"); }
  };
  $("dnew").onclick = () => { $("dfile").click(); };
  $("dfile").onchange = async e => {
    const file = e.target.files[0];
    e.target.value = "";
    if (!file) return;
    // The new version goes on top of the version this page shows; if someone checked in a
    // newer one meanwhile, the check-in is refused instead of silently replacing theirs.
    const base = head ? head.seq : null;
    // The impact list comes first (issue #184): what this check-in affects and which links
    // break. An item nobody uses has an empty list; a failed load says so and goes on.
    let impact = null, impactNote = "";
    try { impact = await fetchImpact(id, "revise"); }
    catch(e){ impactNote = "<div class='modal-note dim' style='margin-bottom:10px'>The impact list did not load (" + esc(e.message) + ").</div>"; }
    const f = await openModal("Check in new version", [
      { id:"msg", label:"Check-in note", placeholder:"e.g. moved the mounting holes" }
    ].concat(head ? [changeKindField(head)] : []), "Check in v" + ((base || 0) + 1),
      impactNote + impactSummaryHtml(impact, "revise") +
      "<div class='modal-note' style='margin-bottom:10px'>" + esc(file.name) + " (" + bytes(file.size) + ")" +
      (head ? " · goes on top of v" + base + ", the version shown on this page.<br>A design change flags the NC programs " +
        "and nests made from this item for review. A minor update (a drawing or property change, with no change to the geometry) does not." : "") +
      "</div>");
    if (!f) return;
    const row = uploadPanel().add(it.part_number + ": " + file.name);
    try {
      const r = await checkinItem(id, file, f.msg || "", file.name, base, (a, b) => row.progress(a, b), f.change === "design");
      row.done("Checked in as v" + r.version.seq + (versionChangeTag(r.version) ? " (" + versionChangeTag(r.version) + ")" : ""));
      DETAIL.conflict = null;
      CUR_RELOAD && CUR_RELOAD();
      // Re-link (issue #184): the users of the version this replaces can be pointed at the new
      // one — all at once, one by one, or picked.
      if (base != null) await offerRelink(id, r.version.seq, r.version.id);
    } catch(err){
      row.fail(err.conflict ? "Not checked in: v" + err.conflict.seq + " is newer. See the item page." : "Not checked in: " + err.message);
      if (err.conflict){ DETAIL.conflict = { itemId: id, text: err.message, seq: err.conflict.seq }; CUR_RELOAD && CUR_RELOAD(); }
    }
  };
  $("drel").onclick = releaseItem;
  $("dkebab").addEventListener("click", e => openKebabMenu(e, id, "item"));
  const dr = $("drefresh");
  if (dr) dr.onclick = () => { DETAIL.conflict = null; CUR_RELOAD && CUR_RELOAD(); };
  const dn = $("ddlnewer");
  if (dn) dn.onclick = async () => {
    const vv = (d.versions || []).find(x => x.seq === DETAIL.conflict.seq);
    if (!vv){ toast("v" + DETAIL.conflict.seq + " is not on this page yet. Reload, then download it.", "err"); return; }
    dn.disabled = true; dn.textContent = "Downloading…";
    try { await saveVersionBlob(vv, versionDownloadName(vv, d)); }
    catch(e){ toast("Download failed: " + e.message, "err"); }
    finally { dn.disabled = false; dn.textContent = "Download v" + vv.seq; }
  };
  const dd = $("ddismiss");
  if (dd) dd.onclick = () => { DETAIL.conflict = null; render(false); };
  renderDetailTab();
}
// A check-in or restore the server refused because a newer version exists. It stays (and is
// announced) until dismissed; the newer version can be downloaded to merge with.
function conflictBannerHtml(){
  const c = DETAIL.conflict;
  return "<div class='banner' role='alert'><span style='flex:1 1 16rem'>" + esc(c.text) + "</span>" +
    (c.seq ? "<button class='small' id='ddlnewer'>Download v" + c.seq + "</button>" : "") +
    "<button class='small' id='drefresh'>Reload</button>" +
    "<button class='small' id='ddismiss'>Dismiss</button></div>";
}
async function renderDetailTab(){
  const box = $("dtab");
  if (!box) return;
  const t = DETAIL.tab;
  if (t === "overview" || !detailTabs().some(x => x[0] === t)) await tabOverview(box);
  else if (t === "preview") await tabPreview(box);
  else if (t === "versions") await tabVersions(box);
  else if (t === "files") tabFiles(box);
  else if (t === "revisions") tabRevisions(box);
  else if (t === "outputs") await tabOutputs(box);
  else if (t === "comments") tabComments(box);
  else if (t === "activity") await tabActivity(box);
  else if (t === "perm") tabPermissions(box);
  else if (t === "mfg") await tabSheetMetal(box);
  else if (t === "whereused") tabWhereUsed(box);
}

// ── where used tab: the NC programs, nests and production jobs that use a version of this item ──
function whereUsedCount(used){
  const w = used && used.where_used;
  if (!w) return null;
  const lists = [w.nc_programs || [], w.nests || [], w.production_jobs || [],
    w.assemblies || [], w.document_parts || []];
  const n = lists.reduce((sum, l) => sum + l.length, 0);
  if (!n) return null;
  return lists.some(l => l.length >= used.limit) ? n + "+" : n;
}
// One row for each record, by kind (NC programs, nests, production jobs), each kind newest first.
// A row older than the newest version says so in words.
function whereUsedRows(w, headSeq){
  const cap = s => s ? String(s).charAt(0).toUpperCase() + String(s).slice(1).replace(/_/g, " ") : "—";
  const ver = r => ({ seq: r.version_seq == null ? null : r.version_seq,
    tag: r.version_seq == null ? "" : versionChangeTag({ version: r.version, revision: r.revision }),
    older: r.version_seq != null && headSeq != null && r.version_seq < headSeq });
  const rows = [];
  for (const r of w.nc_programs || []) rows.push(Object.assign({ kind: "NC program", href: "#/mfg?focus=nc-" + r.id, name: r.machine || "",
    state: (r.released ? "Released" : "Not released") + (r.outdated ? " · Outdated" : ""), created: r.created_at }, ver(r)));
  for (const r of w.nests || []) rows.push(Object.assign({ kind: "Nest", href: "#/laser-nests/" + r.id,
    name: r.name + (r.quantity > 1 ? " (" + r.quantity + " pieces)" : ""),
    state: cap(r.status) + (r.stale ? " · Stale" : ""), created: r.created_at }, ver(r)));
  for (const r of w.production_jobs || []) rows.push(Object.assign({ kind: "Production job", href: "#/mfg?focus=pj-" + r.id,
    name: [r.machine, r.operator].filter(Boolean).join(" · "),
    state: cap(enumLabel("job_status", r.status)), created: r.created_at }, ver(r)));
  return rows;
}
function tabWhereUsed(box){
  const used = DETAIL.whereUsed;
  if (!used || used.error || !used.where_used){
    box.innerHTML = "<div class='card' role='alert'><p>The Where used list did not load" + (used && used.error ? ": " + esc(used.error) : "") +
      ". Try again.</p><button type='button' id='wu-retry'>Retry</button></div>";
    // Retry loads the item page again, so the list and the count on the tab both come back.
    $("wu-retry").onclick = e => { e.target.disabled = true; e.target.textContent = "Loading…"; if (CUR_RELOAD) CUR_RELOAD(); };
    return;
  }
  const head = DETAIL.data.head_version, w = used.where_used;
  const rows = whereUsedRows(w, head ? head.seq : null);
  const asm = w.assemblies || [];
  const relParents = w.released_parents || [];
  const docParts = w.document_parts || [];
  if (!rows.length && !asm.length && !relParents.length && !docParts.length){
    box.innerHTML = "<div class='empty'>No NC program, nest or production job uses this item yet. " +
      "Make NC programs and production jobs on the Manufacturing page, and nests on the Nesting page.</div>";
    return;
  }
  // The manufacturing rows come first, as before. The assemblies follow: the items whose newest version uses this item.
  let html = "";
  if (rows.length){
    const full = ["nc_programs", "nests", "production_jobs"].some(k => (w[k] || []).length >= used.limit);
    html = (asm.length ? "<h3 class='sec'>Manufacturing</h3>" : "") +
      "<table><thead><tr><th>Kind</th><th>Name</th><th>Version</th><th>State</th><th>Created</th></tr></thead><tbody>" +
      rows.map(r => "<tr><td>" + esc(r.kind) + "</td>" +
        "<td><a href='" + esc(r.href) + "'>" + esc(r.name || "Open the " + (r.kind === "NC program" ? r.kind : r.kind.toLowerCase())) + "</a></td>" +
        "<td>" + (r.seq == null ? "<span class='dim'>No version recorded</span>"
          : "v" + r.seq + (r.tag ? " · " + esc(r.tag) : "") + (r.older ? " <span class='dim'>older version</span>" : "")) + "</td>" +
        "<td>" + esc(r.state) + "</td>" +
        "<td class='muted' title='" + fmtDate(r.created) + "'>" + fmtTime(r.created) + "</td></tr>").join("") +
      "</tbody></table>" +
      (full ? "<div class='dim' style='margin-top:8px'>Each kind shows its newest " + used.limit + " records.</div>" : "");
  }
  if (asm.length){
    html += "<h3 class='sec'>Assemblies</h3>" +
      "<table><thead><tr><th>Item</th><th>Version</th></tr></thead><tbody>" +
      asm.map(a => "<tr><td><a href='#/items/" + esc(a.item_id) + "'>" + esc(a.item_number || "Open the item") + "</a></td>" +
        "<td>v" + esc(a.version) + "</td></tr>").join("") +
      "</tbody></table>" +
      (asm.length >= used.limit ? "<div class='dim' style='margin-top:8px'>The list shows its first " + used.limit + " assemblies.</div>" : "");
  }
  // The released parents: the releases that pin a version of this item. Each row shows the
  // parent's release, the version it uses, and any newer release of this item.
  if (relParents.length){
    html += "<h3 class='sec'>Released parents</h3>" +
      "<table><thead><tr><th>Parent</th><th>Revision</th><th>State</th><th>Uses</th>" +
      "<th>Release of this part then</th><th>Newer release</th></tr></thead><tbody>" +
      relParents.map(p => "<tr><td><a href='#/items/" + esc(p.item_id) + "'>" + esc(p.part_number || "Open the part") + "</a></td>" +
        "<td>" + esc(p.label) + " <span class='dim'>" + esc(p.kind) + "</span></td>" +
        "<td>" + esc(p.state) + "</td>" +
        "<td>v" + esc(p.uses_version) + ", " + esc(p.kind_of_use) + ", " + esc(p.occurrences) +
          (p.occurrences === 1 ? " occurrence" : " occurrences") + "</td>" +
        "<td>" + (p.child_release_label ? esc(p.child_release_label) : "None") + "</td>" +
        "<td>" + (p.newer_release ? "<strong>" + esc(p.newer_release.label) + " v" + esc(p.newer_release.version) + "</strong>" : "") + "</td></tr>").join("") +
      "</tbody></table>" +
      (relParents.length >= used.limit ? "<div class='dim' style='margin-top:8px'>The list shows its first " + used.limit + " released parents.</div>" : "");
  }
  if (docParts.length){
    // The parts that use this item as a document: the part it belongs to, and the parts that
    // link to it as a shared document (issue #83).
    html += "<h3 class='sec'>Documents</h3>" +
      "<table><thead><tr><th>Part</th><th>Relation</th></tr></thead><tbody>" +
      docParts.map(p => "<tr><td><a href='#/items/" + esc(p.item_id) + "'>" + esc(p.part_number || "Open the part") + "</a>" +
        (p.description ? " <span class='dim'>" + esc(p.description) + "</span>" : "") + "</td>" +
        "<td>" + (p.owned ? "Owns this document" : "Links to this document" +
          (p.role && p.role !== "document" ? " · " + esc(p.role) : "")) + "</td></tr>").join("") +
      "</tbody></table>" +
      (docParts.length >= used.limit ? "<div class='dim' style='margin-top:8px'>The list shows its first " + used.limit + " parts.</div>" : "");
  }
  box.innerHTML = html;
}
// The count of items a version uses, as the version list shows it. Empty for a version that uses none.
function usesItemsText(n){
  return n ? "Uses " + n + (n === 1 ? " item" : " items") : "";
}
// The count of files a version uses that the PDM does not hold. Empty for a version that has none.
function unresolvedReferencesText(n){
  return n ? n + " unresolved " + (n === 1 ? "reference" : "references") : "";
}
// The release dialog warning for a version with unresolved references. It names the first five.
// The release is not refused, so the warning is only text. Empty for a version with none.
async function unresolvedWarningHTML(version){
  const n = version.unresolved_references || 0;
  if (!n) return "";
  const page = await api("GET", "/versions/" + version.id + "/unresolved-references?offset=0&limit=5").catch(() => null);
  const names = page && Array.isArray(page.unresolved_references) ? page.unresolved_references.map(r => r.name) : [];
  return "<div class='modal-note' style='margin-bottom:10px;color:var(--warn)'>This version uses " + n +
    (n === 1 ? " file that is not in the PDM." : " files that are not in the PDM.") +
    (names.length ? "<br>First names: " + names.map(esc).join(", ") + (n > names.length ? ", and more." : ".") : "") +
    "</div>";
}

// ── impact and re-link (issue #184) ──────────────────────────────────────
//
// Before a rename, a move or a new revision, the item shows what it affects: the assemblies and
// drawings that use it, the manufacturing records and document parts that pin or link it, and
// the links held by name. After a new version, the users of the version it replaced can be
// re-linked to the new one — all at once, one by one, or picked with checkboxes.

// The impact view of an item. `op` is "rename", "move" or "revise" (left out: the view without
// breaks). It throws when the load fails.
function fetchImpact(id, op){
  return api("GET", "/items/" + id + "/impact" + (op ? "?op=" + encodeURIComponent(op) : ""));
}

// The impact list for a dialog: who uses the item, and what the operation breaks. Empty when the
// item has no users and the operation breaks nothing. `op` names the operation, or is left out
// for the plain view.
function impactSummaryHtml(impact, op){
  const w = impact && impact.impact;
  if (!w) return "";
  const asm = w.assemblies || [];
  const nc = (w.nc_programs || []).length, nests = (w.nests || []).length;
  const jobs = (w.production_jobs || []).length, docs = (w.document_parts || []).length;
  const unresolved = w.unresolved_references || [];
  if (!asm.length && !nc && !nests && !jobs && !docs && !unresolved.length) return "";
  const lines = [];
  if (asm.length){
    const shown = asm.slice(0, 8).map(a =>
      "<a href='#/items/" + esc(a.item_id) + "'>" + esc(a.part_number || "the item") + "</a> " +
      "(v" + esc(a.version) + " uses v" + esc(a.uses_version) + ", " + esc(a.kind) +
      (a.occurrences > 1 ? " ×" + esc(a.occurrences) : "") + ")").join(" · ");
    lines.push("<li>" + asm.length + (asm.length === 1 ? " item uses" : " items use") +
      " this item: " + shown + (asm.length > 8 ? ", and " + (asm.length - 8) + " more." : ".") + "</li>");
  }
  const mfg = [];
  if (nc) mfg.push(nc + (nc === 1 ? " NC program" : " NC programs"));
  if (nests) mfg.push(nests + (nests === 1 ? " nest" : " nests"));
  if (jobs) mfg.push(jobs + (jobs === 1 ? " production job" : " production jobs"));
  if (mfg.length) lines.push("<li>" + mfg.join(", ") + " use or run a version of it.</li>");
  if (docs) lines.push("<li>" + docs + (docs === 1 ? " part links" : " parts link") + " to it as a document.</li>");
  if (unresolved.length) lines.push("<li>" + unresolved.length +
    (unresolved.length === 1 ? " file holds" : " files hold") + " a link to it by name: " +
    unresolved.slice(0, 5).map(u => "“" + esc(u.name) + "”").join(", ") +
    (unresolved.length > 5 ? ", and more." : ".") + "</li>");
  let html = "<div class='modal-note' style='margin-bottom:10px'><b>What this affects</b>" +
    "<ul style='margin:6px 0 0 18px;padding:0'>" + lines.join("") + "</ul>";
  if (op === "rename"){
    html += "<div style='margin-top:6px'>The references stay intact: they point at versions, " +
      "not at the part number.</div>";
  } else if (op === "move"){
    html += "<div style='margin-top:6px'>The references stay intact: they point at versions, not " +
      "at paths. Links held by name may not resolve after the move.</div>";
  } else if (op === "revise"){
    const pins = (impact.breaks || []).filter(b => b.kind === "assembly");
    const flags = (impact.breaks || []).filter(b => b.kind !== "assembly");
    if (pins.length) html += "<div style='margin-top:6px'>" + pins.length +
      (pins.length === 1 ? " item pins" : " items pin") + " the version this check-in replaces. " +
      "After the check-in you can re-link " + (pins.length === 1 ? "it" : "them") + " to the new version.</div>";
    if (flags.length){
      const ncN = flags.filter(b => b.kind === "nc_program").length;
      const nestN = flags.filter(b => b.kind === "nest").length;
      const what = [ncN ? ncN + (ncN === 1 ? " NC program" : " NC programs") : "",
        nestN ? nestN + (nestN === 1 ? " nest" : " nests") : ""].filter(Boolean).join(" and ");
      html += "<div style='margin-top:6px;color:var(--warn)'>A design change also flags " + what +
        " made from this item for review.</div>";
    }
  }
  return html + "</div>";
}

// The re-link candidates of an item: the users that pin a version older than `targetSeq` (the
// new head). A row the server would skip — a released head or a checked-out item — carries its
// reason and cannot be picked.
function relinkCandidates(impact, targetSeq){
  const w = impact && impact.impact;
  if (!w || targetSeq == null) return [];
  return (w.assemblies || [])
    .filter(a => a.uses_version < targetSeq)
    .map(a => ({
      item_id: a.item_id, part_number: a.part_number, description: a.description,
      version: a.version, uses_version: a.uses_version, kind: a.kind, occurrences: a.occurrences,
      skip: a.released ? "released" : a.locked ? "checked_out" : null,
    }))
    .sort((x, y) => String(x.part_number).localeCompare(String(y.part_number)));
}

// The re-link table: one row per candidate, with its checkbox. Released and checked-out rows
// carry their reason and cannot be picked; every other row starts ticked.
function relinkTableHtml(rows){
  if (!rows.length) return "<div class='dim'>Nothing to re-link.</div>";
  return "<table><thead><tr><th></th><th>Item</th><th>Uses</th><th></th></tr></thead><tbody>" +
    rows.map(r => "<tr>" +
      "<td><input type='checkbox' class='rl-pick' value='" + esc(r.item_id) +
        "' aria-label='Re-link " + esc(r.part_number) + "'" + (r.skip ? " disabled" : " checked") + "></td>" +
      "<td><a href='#/items/" + esc(r.item_id) + "'>" + esc(r.part_number || "Open the item") + "</a>" +
        (r.description ? " <span class='dim'>" + esc(r.description) + "</span>" : "") + "</td>" +
      "<td>v" + esc(r.uses_version) + (r.occurrences > 1 ? " ×" + esc(r.occurrences) : "") +
        " <span class='dim'>" + esc(r.kind) + "</span></td>" +
      "<td>" + (r.skip
        ? "<span class='dim' title='The server skips this item'>" +
          (r.skip === "released" ? "Released" : "Checked out") + "</span>"
        : "<button type='button' class='small rl-one' data-id='" + esc(r.item_id) + "'>Re-link</button>") +
      "</td></tr>").join("") +
    "</tbody></table>";
}

// The plain words for a skip reason, as the server sends it.
function relinkSkipText(reason){
  return ({
    archived: "archived",
    checked_out: "checked out by someone",
    released: "released",
    newer_pinned: "already uses a newer version",
    up_to_date: "already uses this version",
    changed: "changed while the request ran",
  })[reason] || String(reason || "unknown reason");
}

// The report of one re-link call: what was re-linked and what was skipped, with reasons.
function relinkResultHtml(result){
  const done = (result && result.relinked) || [], skipped = (result && result.skipped) || [];
  if (!done.length && !skipped.length) return "<div class='dim'>Nothing was re-linked.</div>";
  let html = "";
  if (done.length) html += "<div class='modal-note' style='margin-top:8px'>Re-linked " + done.length +
    (done.length === 1 ? " item." : " items.") + "</div>";
  if (skipped.length) html += "<div class='modal-note' style='margin-top:8px;color:var(--warn)'>Not re-linked: " +
    skipped.slice(0, 5).map(s => esc(s.part_number) + " (" + esc(relinkSkipText(s.reason)) + ")").join(", ") +
    (skipped.length > 5 ? ", and " + (skipped.length - 5) + " more" : "") + ".</div>";
  return html;
}

// The re-link dialog: the items that use an older version of the item. Each has a checkbox.
// "Re-link all" relinks every eligible user at once, a row's "Re-link" button relinks that one,
// and "Re-link picked" relinks the ticked ones. The list refreshes after each call, so
// re-linked items leave it, and the report of each call stays until the next one.
function openRelinkModal(itemId, rows, targetSeq, targetId){
  return new Promise(resolve => {
    const wrap = document.createElement("dialog");
    wrap.className = "modal-backdrop";
    const win = document.createElement("div");
    win.className = "modal";
    const head = document.createElement("div");
    head.className = "modal-head";
    const ht = document.createElement("h3");
    ht.textContent = "Re-link to v" + targetSeq;
    head.appendChild(ht);
    const x = document.createElement("button");
    x.type = "button"; x.className = "modal-x"; x.textContent = "✕";
    x.setAttribute("aria-label", "Close"); x.title = "Close";
    head.appendChild(x);
    const body = document.createElement("div");
    body.className = "modal-body";
    body.innerHTML = "<div class='modal-note' style='margin-bottom:10px'>These items use an older " +
      "version of this item. Re-linking gives each of them a new revision whose references point " +
      "at v" + targetSeq + ". Their bytes do not change.</div>" +
      "<div data-rllist></div><div data-rlresult></div>";
    const foot = document.createElement("div");
    foot.className = "modal-foot";
    const all = document.createElement("button");
    all.type = "button"; all.textContent = "Re-link all";
    const picked = document.createElement("button");
    picked.type = "button"; picked.className = "primary"; picked.textContent = "Re-link picked";
    const done = document.createElement("button");
    done.type = "button"; done.textContent = "Done";
    foot.appendChild(all); foot.appendChild(picked); foot.appendChild(done);
    win.appendChild(head); win.appendChild(body); win.appendChild(foot);
    wrap.appendChild(win);
    document.body.appendChild(wrap);
    const opener = document.activeElement;
    if (typeof wrap.showModal === "function") wrap.showModal();
    let current = rows, busy = false, settled = false;
    const listEl = body.querySelector("[data-rllist]");
    const resultEl = body.querySelector("[data-rlresult]");
    const close = () => {
      if (settled) return;
      settled = true;
      if (wrap.open && wrap.close) wrap.close();
      wrap.remove();
      // K5: focus returns to what opened the dialog.
      if (opener && opener.isConnected && opener.focus) opener.focus();
      resolve(current);
    };
    x.onclick = close;
    done.onclick = close;
    wrap.addEventListener("cancel", e => { e.preventDefault(); close(); });
    const render = () => {
      listEl.innerHTML = relinkTableHtml(current);
      listEl.querySelectorAll("button.rl-one").forEach(b => { b.onclick = () => call([b.dataset.id]); });
      const n = listEl.querySelectorAll(".rl-pick:checked").length;
      picked.textContent = n ? "Re-link picked (" + n + ")" : "Re-link picked";
      picked.disabled = !n || busy;
      all.disabled = !current.some(r => !r.skip) || busy;
      done.disabled = busy;
      x.disabled = busy;
    };
    const call = async ids => {
      if (busy) return;
      busy = true;
      resultEl.innerHTML = "<div class='dim'>Re-linking…</div>";
      render();
      try {
        // The version the title names, not whatever the head is by the time the user clicks.
        const body = ids ? { item_ids: ids } : {};
        if (targetId) body.to_version_id = targetId;
        const result = await api("POST", "/items/" + itemId + "/relink", body);
        resultEl.innerHTML = relinkResultHtml(result);
        const impact = await fetchImpact(itemId).catch(() => null);
        current = impact ? relinkCandidates(impact, targetSeq) : [];
        if (!current.length) resultEl.innerHTML +=
          "<div class='modal-note' style='margin-top:6px'>Everything that could be re-linked is.</div>";
      } catch(e){
        resultEl.innerHTML = "<div class='modal-err' role='alert'>" + esc(e.message) + "</div>";
      }
      busy = false;
      render();
    };
    all.onclick = () => call(null);
    picked.onclick = () => {
      const ids = [...listEl.querySelectorAll(".rl-pick:checked")].map(c => c.value);
      if (ids.length) call(ids);
    };
    render();
  });
}

// After a check-in that moved the head: offer to re-link the users of the version it replaced.
// A failed impact load offers nothing; so does an item nobody uses any more.
async function offerRelink(itemId, newHeadSeq, newHeadId){
  if (newHeadSeq == null) return;
  let impact;
  try { impact = await fetchImpact(itemId); } catch(e){ return; }
  const rows = relinkCandidates(impact, newHeadSeq);
  if (!rows.length) return;
  await openRelinkModal(itemId, rows, newHeadSeq, newHeadId);
  CUR_RELOAD && CUR_RELOAD();
}

// Rename (issue #184): the impact list comes first. A part number is not a name a link is held
// by, so the references stay intact; the dialog says so. The audit row carries both numbers.
async function doRenameItem(id, it){
  const old = (it && it.part_number) || "";
  let impact = null, impactNote = "";
  try { impact = await fetchImpact(id, "rename"); }
  catch(e){ impactNote = "<div class='modal-note dim' style='margin-bottom:10px'>The impact list did not load (" + esc(e.message) + ").</div>"; }
  const f = await openModal("Rename " + (old || "this item"), [
    { id:"part_number", label:"Part number", value: old, required:true }
  ], { label:"Rename", busyLabel:"Renaming…", onSubmit: async v => {
      const pn = (v.part_number || "").trim();
      if (!pn) throw Object.assign(new Error("Enter the new part number."), { field:"part_number" });
      await api("PUT", "/items/" + id, { part_number: pn });
  } }, impactNote + impactSummaryHtml(impact, "rename"));
  if (!f) return;
  ALLITEMS = [];
  toast("Renamed " + (old || "the item") + " to " + ((f.part_number || "").trim()), "ok");
  CUR_RELOAD && CUR_RELOAD();
}

// ── sheet metal tab (MFG): spec + flat-pattern DXF attach/download ─────
async function tabSheetMetal(box){
  const it = DETAIL.data.item;
  const d = await api("GET", "/items/" + it.id + "/sheet-metal");
  const spec = d.sheet_metal_spec || null;
  const mats = await api("GET", "/sheet-materials").catch(() => ({ materials: [] }));
  const matNames = [...new Set((mats.materials || []).map(m => m.material).filter(Boolean))];
  const edit = isRole("editor");
  const specLine = (k, v) => "<div><span class='k'>" + k + "</span> " + (v != null && v !== "" ? esc(String(v)) : "—") + "</div>";
  // Lengths read in the display unit chosen on Sheet Metal Standards, with the
  // stored millimetres shown exactly: nests compare thickness exactly, so two
  // values must never look the same when they are not. The inputs below stay
  // in millimetres, the stored unit, so a converted value is never written back.
  const disp = smDisp();
  const smLenText = mm => disp === "in" ? String(+(Number(mm) / 25.4).toFixed(4)) + " in (" + mm + " mm)" : mm + " mm";
  box.innerHTML =
    "<div class='head'>" +
      "<h2>Sheet metal</h2>" +
      "<span class='dim muted'>" + (spec
        ? "Marked as a sheet metal part. It shows under the Items › Sheet metal filter, and you can export its flat pattern with others"
        : "Flag this part as sheet metal to separate it from ordinary 3D models") + "</span>" +
    "</div>" +
    "<div class='grid2'>" +
      "<div class='card'>" +
        "<h3 class='sec'>Spec</h3>" +
        "<div class='dmeta' style='margin:0'>" +
          specLine("Material", spec && spec.material) +
          specLine("Thickness", spec && spec.thickness_mm != null ? smLenText(spec.thickness_mm) : null) +
          specLine("Bend radius", spec && spec.bend_radius_mm != null ? smLenText(spec.bend_radius_mm) : null) +
          specLine("K-factor", spec && spec.k_factor != null ? spec.k_factor : null) +
        "</div>" +
        (edit ?
          "<div style='margin-top:12px'>" +
            "<div class='row'>" +
              "<input id='sm-mat' list='sm-mat-names' placeholder='Material (e.g. Steel 1.1512)' value='" +
                esc((spec && spec.material) || "") + "' style='flex:1;min-width:160px'>" +
              "<datalist id='sm-mat-names'>" + matNames.map(n => "<option value='" + esc(n) + "'>").join("") + "</datalist>" +
            "</div>" +
            "<div class='row' style='margin-top:6px'>" +
              "<input id='sm-thick' type='number' step='0.01' min='0' placeholder='Thickness (mm)' aria-label='Thickness (mm)' value='" +
                (spec && spec.thickness_mm != null ? spec.thickness_mm : "") + "' style='width:110px'>" +
              "<input id='sm-br' type='number' step='0.01' min='0' placeholder='Bend radius (mm)' aria-label='Bend radius (mm)' value='" +
                (spec && spec.bend_radius_mm != null ? spec.bend_radius_mm : "") + "' style='width:110px'>" +
              "<input id='sm-kf' type='number' step='0.001' placeholder='K-factor' value='" +
                (spec && spec.k_factor != null ? spec.k_factor : "") + "' style='width:90px'>" +
              "<button id='sm-save' class='primary small'>" + (spec ? "Save spec" : "Mark as sheet metal") + "</button>" +
            "</div>" +
          "</div>" : "") +
      "</div>" +
      "<div class='card'>" +
        "<h3 class='sec'>Flat pattern (DXF)</h3>" +
        (d.router_part ? "<p class='dim' style='margin:0 0 8px'>Router part. " +
          (d.router_status === "generating" ? "Its flat-pattern DXF is being generated." :
           d.router_status === "failed" ? "Generation failed: " + esc(d.router_error || "the flat-pattern job failed") :
           d.router_status === "ready" ? "Its flat-pattern DXF is attached below." :
           "No flat-pattern DXF has been generated for it yet.") + "</p>" : "") +
        (edit && d.onshape_origin ?
          "<div class='row' style='margin:0 0 8px'><button class='small danger' id='sm-router-toggle'>" + (d.router_part ? "Not a router part" : "Make router part") + "</button></div>" : "") +
        (spec && spec.flat_pattern_sha
          ? "<p class='dim' style='margin:0 0 8px'>Attached · sha256 " + esc(spec.flat_pattern_sha.slice(0, 16)) + "…</p>" +
            "<div class='row'>" +
              "<button class='primary small' id='sm-dl'>Download flat pattern</button>" +
              (edit ? "<button class='small' id='sm-replace'>Replace…</button>" +
                "<button class='small' id='sm-gen'>Regenerate from 3D model</button>" : "") +
            "</div>"
          : "<p class='dim' style='margin:0 0 8px'>No flat pattern attached yet. For a SolidCraft sheet metal design, the server makes the flat pattern from the 3D model. For other designs, export the flat pattern from your CAD system as DXF and attach it." +
            (spec ? "" : " The spec on the left is optional. You can generate or attach a flat pattern first.") + "</p>" +
            (edit ? "<div class='row'>" +
              "<button class='primary small' id='sm-gen'>Generate from 3D model</button>" +
              "<button class='small' id='sm-attach'>Attach flat pattern (DXF)…</button>" +
            "</div>" : "")) +
        (edit ? "<input type='file' id='sm-file' accept='.dxf,application/dxf' style='display:none'>" : "") +
      "</div>" +
    "</div>";
  const save = $("sm-save");
  if (save) save.onclick = async () => {
    const num = x => x.trim() === "" ? null : Number(x);
    const thick = num($("sm-thick").value), br = num($("sm-br").value), kf = num($("sm-kf").value);
    if ((thick != null && isNaN(thick)) || (br != null && isNaN(br)) || (kf != null && isNaN(kf)))
      return toast("Numeric fields must be numbers", "err");
    try {
      await api("POST", "/items/" + it.id + "/sheet-metal", {
        material: $("sm-mat").value.trim() || null,
        thickness_mm: thick, bend_radius_mm: br, k_factor: kf,
      });
      toast(spec ? "Spec saved" : "Part flagged as sheet metal", "ok");
      DETAIL.data = null;
      await render(false);
    } catch(e){ toast("Save failed: " + e.message, "err"); }
  };
  const dl = $("sm-dl");
  if (dl) dl.onclick = async () => {
    try {
      const buf = await api("GET", "/items/" + it.id + "/flat-pattern");
      const a = document.createElement("a");
      a.href = URL.createObjectURL(new Blob([buf], { type: "application/dxf" }));
      a.download = it.part_number + "-flat.dxf";
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 4000);
    } catch(e){ toast("Download failed: " + e.message, "err"); }
  };
  const gen = $("sm-gen");
  if (gen) gen.onclick = async () => {
    gen.disabled = true;
    const prev = gen.textContent;
    gen.textContent = "Generating…";
    try {
      const d = await api("POST", "/items/" + it.id + "/flat-pattern/generate", {});
      let job = d.job;
      for (let i = 0; i < 80; i++){
        await new Promise(r => setTimeout(r, 1500));
        try { job = (await api("GET", "/jobs/" + job.id)).job; } catch(e){ continue; }
        if (job.status === "done" || job.status === "failed" || job.status === "dead") break;
      }
      if (job.status === "done") toast("Flat pattern generated", "ok");
      else toast("No flat pattern yet. Job status: " + jobStateLabel(job.status) + ". " + (job.last_error || "The job can still finish in the background."), "err");
      DETAIL.data = null;
      await render(false);
      return;
    } catch(e){ toast("Generate failed: " + e.message, "err"); }
    gen.disabled = false;
    gen.textContent = prev;
  };
  const rt = $("sm-router-toggle");
  if (rt) rt.onclick = async () => {
    try {
      await api("POST", "/items/" + it.id + "/router-part", { make: !d.router_part });
      toast(d.router_part ? "Router-part flag removed" : "Router part: flat-pattern generation queued", "ok");
      DETAIL.data = null;
      await render(false);
    } catch(e){ toast("Router-part change failed: " + e.message, "err"); }
  };
  const pick = () => $("sm-file").click();
  const rep = $("sm-replace"); if (rep) rep.onclick = pick;
  const att = $("sm-attach"); if (att) att.onclick = pick;
  const fi = $("sm-file");
  if (fi) fi.onchange = async () => {
    const f = fi.files && fi.files[0];
    if (!f) return;
    fi.value = "";
    try {
      const buf = await f.arrayBuffer();
      await api("POST", "/items/" + it.id + "/flat-pattern", null, new Uint8Array(buf));
      toast("Flat pattern attached", "ok");
      DETAIL.data = null;
      await render(false);
    } catch(e){ toast("Attach failed: " + e.message, "err"); }
  };
}

// ── outputs tab: the item's generated files, their provenance and staleness ──
// Issue #86: every generated file (flat pattern DXF, STEP, PDF) records the
// exact version and inputs it came from. Outputs are never edited in place:
// regenerating appends a new recorded output, so one pinned to a release keeps
// its own. The server computes each state; these helpers only present it.

// What to do when SolidCraft rebuilt a design with another shape than the one saved in it.
const REBUILT_WHAT_TO_DO = "Open the design in the current version of SolidCraft, compare it with the bodies saved in it, and save it. Then check it in and make the flat pattern again.";

// The kinds with a regenerate action on the server (a PDF generator does not
// exist yet). Kept next to the badge mapping so both stay in step.
const OUTPUT_KINDS = {
  flat_pattern_dxf: { label: "Flat pattern (DXF)", badge: "dxf", tag: "DXF" },
  step: { label: "STEP model", badge: "cad", tag: "STEP" },
  pdf: { label: "PDF drawing", badge: "pdf", tag: "PDF" },
};
const OUTPUT_STATES = {
  current: { label: "Current", cls: "current" },
  stale: { label: "Stale", cls: "stale" },
  tampered: { label: "Modified outside the PDM", cls: "tampered" },
  unavailable: { label: "Unavailable", cls: "unavailable" },
};

// The state pill. The server's reason (why it is stale, what changed) rides
// in the title, so the pill stays short.
function outputStatePill(o){
  const st = OUTPUT_STATES[o.state] || { label: o.state, cls: "" };
  const title = o.state_reason ? " title='" + esc(o.state_reason) + "'" : "";
  return "<span class='state " + st.cls + "'" + title + ">" + esc(st.label) + "</span>";
}

// The inputs the generator saw, in words. Only the flat pattern records inputs
// that mean something to a person (the router-layers setting and which design
// source was used); a STEP's only input is its source version.
function outputInputsText(o){
  if (o.origin === "uploaded") return "—";
  const inp = o.inputs || {};
  if (o.kind === "flat_pattern_dxf"){
    const parts = [];
    if (inp.router_layers != null) parts.push("router layers " + (inp.router_layers ? "on" : "off"));
    if (inp.design_source) parts.push(inp.design_source === "native" ? "native design" : "converted design");
    return parts.length ? parts.join(" · ") : "—";
  }
  return "—";
}

// The file name a download gets: the part number plus the kind's suffix, the
// same rule the server's download name uses.
function outputDownloadName(partNumber, kind){
  const clean = String(partNumber || "output").replace(/[/\\:]/g, "_");
  const suffix = kind === "flat_pattern_dxf" ? "-flat.dxf"
    : kind === "step" ? ".step"
    : kind === "pdf" ? ".pdf" : ".bin";
  return clean + suffix;
}

// The mark in the row of a flat pattern that SolidCraft rebuilt with another body shape. "" when
// SolidCraft named no changed body. The texts are in the notes above the table.
function outputRebuiltHtml(o){
  const bodies = (o && o.rebuilt_bodies) || [];
  return bodies.length
    ? " <span class='badge' title='" + esc(bodies.join(" | ")) + "'>rebuilt by SolidCraft</span>" : "";
}
// The notes above the outputs table for the current outputs that SolidCraft rebuilt: a banner for
// those with a changed body, and a quiet line for each one with changed sketches only. They are
// outside the table, so that they keep the full width on a narrow screen. "" when there are none.
function outputsRebuiltHtml(rows){
  const current = (rows || []).filter(o => o.state === "current");
  const name = o => (OUTPUT_KINDS[o.kind] || { label: o.kind }).label +
    (o.source_version_seq != null ? ", v" + o.source_version_seq : "");
  const bodies = current.filter(o => (o.rebuilt_bodies || []).length);
  const sketches = current.filter(o => !(o.rebuilt_bodies || []).length && (o.rebuilt_differently || []).length);
  return (bodies.length ? "<div class='banner' role='status'><div><b>Rebuilt by SolidCraft.</b> SolidCraft rebuilt " +
    "this design with another shape than the one saved in it, so " +
    (bodies.length === 1 ? "this flat pattern has" : "these flat patterns have") + " the rebuilt shape:<ul>" +
    bodies.map(o => "<li><b>" + esc(name(o)) + "</b>: " + esc((o.rebuilt_differently || []).join(" | ")) + "</li>").join("") +
    "</ul>" + esc(REBUILT_WHAT_TO_DO) + "</div></div>" : "") +
    sketches.map(o => "<div class='dim muted' style='font-size:var(--fs-sm)'>" + esc(name(o)) +
      ": SolidCraft rebuilt sketches of this design differently. The bodies did not change. SolidCraft said: " +
      esc(o.rebuilt_differently.join(" | ")) + ".</div>").join("");
}
// One row. The regenerate button is the supported way to refresh an output;
// there is no edit or replace for a recorded output (a hand-attached DXF goes
// through the Sheet metal tab and is labelled as such here).
function outputRowHtml(o, canEdit){
  const kind = OUTPUT_KINDS[o.kind] || { label: o.kind, badge: "", tag: o.kind };
  const src = o.source_version_seq != null ? "v" + o.source_version_seq : "—";
  const pinned = o.pinned_release
    ? " <span class='rev' title='pinned: its source version was released as " + esc(o.pinned_release) + "'>" + esc(o.pinned_release) + "</span>"
    : "";
  const regen = canEdit && (o.kind === "flat_pattern_dxf" || o.kind === "step")
    ? " <button class='small' data-output-regen='" + esc(o.kind) + "' data-output-id='" + esc(o.id) + "'>Regenerate</button>"
    : "";
  // The server marks the flat pattern the item actually carries (the
  // sheet-metal spec's) so several "current" rows never leave the reader
  // guessing which one the item resolves to.
  const inUse = o.in_use
    ? " <span class='badge' title='the current flat pattern of this item'>in use</span>"
    : "";
  // A release PDF names its release and its drawing.
  const rel = o.release
    ? " <span class='badge' title='the release this output belongs to'>Release " + esc(o.release.label) + "</span>" +
      (o.release.kind === "preliminary" ? " <span class='badge'>preliminary</span>" : "")
    : "";
  const drawing = o.drawing_name
    ? "<div class='dim muted' style='font-size:var(--fs-sm)'>" + esc(o.drawing_name) + "</div>" : "";
  const rebuilt = outputRebuiltHtml(o);
  return "<tr>" +
    "<td><span class='badge " + kind.badge + "'>" + esc(kind.tag) + "</span> " + esc(kind.label) +
      (o.origin === "uploaded" ? " <span class='badge' title='attached by hand, not generated'>hand-attached</span>" : "") +
      inUse + rebuilt + rel + drawing + "</td>" +
    "<td>" + outputStatePill(o) +
      (o.state_reason && o.state !== "current"
        ? "<div class='dim muted' style='font-size:var(--fs-sm)'>" + esc(o.state_reason) + "</div>" : "") + "</td>" +
    "<td>" + src + pinned + "</td>" +
    "<td class='muted'>" + esc(o.generator || "—") + "</td>" +
    "<td class='muted'>" + esc(outputInputsText(o)) + "</td>" +
    "<td class='muted' title='" + esc(o.sha256 || "") + "'>" + bytes(o.size_bytes) + "</td>" +
    "<td class='muted' title='" + fmtDate(o.created_at) + "'>" + fmtTime(o.created_at) + "</td>" +
    "<td><button class='small' data-output-download='" + esc(o.id) + "'>Download</button>" + regen + "</td>" +
    "</tr>";
}

// The whole tab body: the table, or the empty state with what produces each
// kind. Pure so the UI tests can check the wording without a server.
function outputsTableHtml(rows, canEdit){
  if (!rows.length){
    return "<div class='empty'>No generated outputs yet. A flat pattern DXF comes from the " +
      "Sheet metal tab (Generate from 3D model, or attach one from your CAD system). " +
      "A STEP model is made automatically when a convertible CAD file is checked in.</div>";
  }
  return outputsRebuiltHtml(rows) +
    "<table><thead><tr><th>Output</th><th>State</th><th>Source</th><th>Generator</th>" +
    "<th>Inputs</th><th>Size</th><th>Generated</th><th></th></tr></thead><tbody>" +
    rows.map(o => outputRowHtml(o, canEdit)).join("") + "</tbody></table>" +
    "<div class='dim' style='font-size:var(--fs-sm);margin-top:8px'>Each output records the exact " +
    "version and inputs it was generated from. Outputs are never edited in place: regenerating adds " +
    "a new one, and an output whose source version was released stays pinned to that release " +
    "(shown as its label). The flat pattern marked “in use” is the item's current one. An output " +
    "marked “Modified outside the PDM” no longer matches its recorded SHA-256 — regenerate it. " +
    "A flat pattern marked “rebuilt by SolidCraft” has the shape that this version of SolidCraft rebuilt, " +
    "not the shape saved in the design.</div>";
}

async function tabOutputs(box){
  const it = DETAIL.data.item;
  const canEdit = isRole("editor");
  let d;
  try {
    d = await api("GET", "/items/" + it.id + "/outputs");
  } catch(e){
    box.innerHTML = emptyState("ic-warning", "The outputs did not load", e.message, "");
    return;
  }
  const paint = fresh => {
    box.innerHTML = outputsTableHtml(fresh.outputs || [], canEdit);
    wireOutputs(box, it, canEdit, fresh, async () => {
      // After a regeneration job settles, refetch so the new output shows up
      // and the refreshed ones lose their stale badge.
      const next = await api("GET", "/items/" + it.id + "/outputs").catch(() => null);
      if (next) paint(next);
    });
  };
  paint(d);
}

// Wires the download and regenerate buttons of a rendered outputs table. The
// optional `onRegenerated` runs after a regeneration job settles.
function wireOutputs(box, it, canEdit, d, onRegenerated){
  box.querySelectorAll("[data-output-download]").forEach(button => button.addEventListener("click", async () => {
    const o = (d.outputs || []).find(x => x.id === button.dataset.outputDownload);
    if (!o) return;
    try {
      const buf = await api("GET", "/items/" + it.id + "/outputs/" + encodeURIComponent(o.id));
      const a = document.createElement("a");
      a.href = URL.createObjectURL(new Blob([buf]));
      a.download = outputDownloadName(it.part_number, o.kind);
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 4000);
    } catch(e){ toast("Download failed: " + e.message, "err"); }
  }));
  box.querySelectorAll("[data-output-regen]").forEach(button => button.addEventListener("click", async () => {
    const kind = button.dataset.outputRegen;
    button.disabled = true;
    const prev = button.textContent;
    button.textContent = "Queued…";
    try {
      const r = await api("POST", "/items/" + it.id + "/outputs/regenerate", { kind });
      let job = r.job;
      for (let i = 0; i < 80; i++){
        await new Promise(res => setTimeout(res, 1500));
        try { job = (await api("GET", "/jobs/" + job.id)).job; } catch(e){ continue; }
        if (job.status === "done" || job.status === "failed" || job.status === "dead") break;
      }
      if (job.status === "done") toast("Output regenerated", "ok");
      else toast("Regeneration did not finish: " + jobStateLabel(job.status) + ". " +
        (job.last_error || "The job can still finish in the background."), "err");
    } catch(e){ toast("Regenerate failed: " + e.message, "err"); }
    button.disabled = false;
    button.textContent = prev;
    if (onRegenerated) await onRegenerated(kind);
  }));
}

// The rows of the Properties card. An editor gets a Delete button on each row that the server
// did not compute. The button holds the row's index, never the key, because a key can hold any text.
function propertyRows(list, canEdit){
  if (!list.length) return "<tr><td class='dim' colspan='5'>No custom properties stored.</td></tr>";
  return list.map((p, i) => {
    const label = "Delete property " + esc(p.prop_key || "");
    return "<tr><td class='mono muted'>" + esc(p.prop_key || "") + "</td>" +
      "<td>" + esc(typeof p.value === "object" ? JSON.stringify(p.value) : String(p.value != null ? p.value : "")) + "</td>" +
      "<td class='dim'>" + esc(p.value_type || "") + "</td>" +
      (p.computed ? "<td class='dim' title='computed by the server'>⚙</td>" : "<td></td>") +
      (canEdit && !p.computed
        ? "<td><button class='small danger' data-prop-del='" + i + "' aria-label='" + label + "' title='" + label + "'>Delete</button></td>"
        : "<td></td>") +
      "</tr>";
  }).join("");
}

// Asks before it deletes one property of an item. Resolves true when the server deleted it.
async function deleteProperty(itemId, key){
  const ok = await openModal("Delete property " + key + "?", [],
    { label:"Delete property", busyLabel:"Deleting…", danger:true, onSubmit: async () => {
      await api("DELETE", "/items/" + itemId + "/properties/" + encodeURIComponent(key));
      return true;
    } },
    "<p class='modal-note'>Deletes the property <b>" + esc(key) + "</b> from this item. The activity log keeps its last value.</p>");
  return !!ok;
}

// ── overview tab ──
async function tabOverview(box){
  const d = DETAIL.data, it = d.item, head = d.head_version;
  const proj = PMAP[it.project_id] || {};
  const [flds, props] = await Promise.all([
    api("GET", "/projects/" + it.project_id + "/folders").catch(() => ({ folders: [] })),
    api("GET", "/items/" + it.id + "/properties").catch(() => ({ properties: [] }))
  ]);
  DETAIL.folderCache = flds.folders || [];
  const list = props.properties || [];
  box.innerHTML =
    "<div class='grid2'>" +
      "<div class='card'>" +
        "<h3 class='dim' style='margin:0 0 10px;font-size:var(--fs-sm)'>Details</h3>" +
        "<div class='dmeta' style='margin:0'>" +
          "<div><span class='k'>Part number</span> <span class='mono'>" + esc(it.part_number) + "</span></div>" +
          "<div><span class='k'>Project</span> " + esc(proj.name || "—") + "</div>" +
          "<div><span class='k'>Category</span> " + esc(it.classification || "—") + "</div>" +
          "<div><span class='k'>Lifecycle state</span> " + stateBadge(it.lifecycle_state) + "</div>" +
          "<div><span class='k'>Latest revision</span> " +
            (it.latest_revision ? "<span class='rev'>" + esc(it.latest_revision) + "</span>" : "—") + "</div>" +
          "<div><span class='k'>Current version</span> " +
            (head ? "v" + head.seq + (versionChangeTag(head) ? " · " + versionChangeTag(head) : "") +
              " · " + bytes(head.size_bytes) : "—") + "</div>" +
          "<div><span class='k'>File</span> " +
            (d.file ? esc(d.file.filename || "—") + " " + kindBadge(d.file.mime_type, d.file.filename) : "no file yet") + "</div>" +
          "<div><span class='k'>Owner</span> " + esc(it.owner_name || "—") + "</div>" +
          "<div><span class='k'>Created</span> " + fmtDate(it.created_at) + "</div>" +
          "<div><span class='k'>Modified</span> " + fmtTime(it.modified_at) +
            (it.modified_by ? " by " + esc(it.modified_by) : "") + "</div>" +
        "</div>" +
        "<div class='row'><input id='od' value='" + esc(it.description || "") + "' placeholder='description' style='flex:1'></div>" +
        "<div class='row'>" +
          "<select id='ofolder'><option value=''> (no folder)</option>" +
            DETAIL.folderCache.map(f => "<option value='" + f.id + "'" +
              (f.id === it.folder_id ? " selected" : "") + ">" + esc(f.name) + "</option>").join("") +
          "</select>" +
          "<select id='oowner'><option value=''> (keep owner)</option>" +
            USERS.map(u => "<option value='" + u.id + "'" +
              (u.id === it.owner_id ? " selected" : "") + ">" +
              esc(u.display_name || u.email) + "</option>").join("") +
          "</select>" +
          "<button id='osave' class='small'>Save</button>" +
        "</div>" +
      "</div>" +
      "<div class='card'>" +
        "<h3 class='dim' style='margin:0 0 10px;font-size:var(--fs-sm)'>Properties</h3>" +
        "<table style='margin:0 0 8px'><tbody>" +
          propertyRows(list, isRole("editor")) +
        "</tbody></table>" +
        "<div class='row'>" +
          "<input id='pk' placeholder='key' style='width:140px'>" +
          "<input id='pv' placeholder='value' style='flex:1;max-width:190px'>" +
          "<select id='pt' style='width:110px'><option value='text'>text</option><option value='number'>number</option></select>" +
          "<button id='padd' class='small'>＋</button>" +
        "</div>" +
      "</div>" +
    "</div>";
  $("osave").onclick = async () => {
    const body = { description: $("od").value };
    const fid = $("ofolder").value, oid = $("oowner").value;
    if (fid) body.folder_id = fid;
    else if (it.folder_id) body.folder_id = null;
    if (oid) body.owner_id = oid;
    try {
      await api("PUT", "/items/" + it.id, body);
      toast("Saved", "ok");
      CUR_RELOAD && CUR_RELOAD();
    } catch(e){ toast("Save: " + e.message, "err"); }
  };
  box.querySelectorAll("[data-prop-del]").forEach(b => b.onclick = async () => {
    const p = list[Number(b.dataset.propDel)];
    if (!p) return;
    if (await deleteProperty(it.id, p.prop_key)){
      toast("Property " + p.prop_key + " deleted", "ok");
      CUR_RELOAD && CUR_RELOAD();
    }
  });
  $("padd").onclick = async () => {
    const k = $("pk").value.trim();
    if (!k){ toast("Property key required", "err"); return; }
    const isNum = $("pt").value === "number";
    const raw = $("pv").value;
    const val = isNum && raw.trim() !== "" ? Number(raw) : raw;
    try {
      await api("PUT", "/items/" + it.id + "/properties/" + encodeURIComponent(k),
        { value: val, value_type: $("pt").value });
      toast("Property saved", "ok");
      CUR_RELOAD && CUR_RELOAD();
    } catch(e){ toast("Property: " + e.message, "err"); }
  };
}

// ── preview tab (rendered PNG with pan/zoom; 2D for image/PDF/DXF) ───────
let PZV = null;
let DXF_PREVIEW_DISPOSE = null;
// ctl wires the zoom buttons and the zoom label when the host has them:
// { zin, zout, fit, one, label }. Any of them may be missing (the quick preview and
// the item page each pass their own); wheel and drag pan/zoom work without them.
function setupPanzoom(port, img, ctl){
  ctl = ctl || {};
  PZV = { port: port, img: img, s: 1, x: 0, y: 0 };
  const zlab = ctl.label;
  function applyPZ(){
    img.style.transform = "translate(" + PZV.x + "px," + PZV.y + "px) scale(" + PZV.s + ")";
    if (zlab) zlab.textContent = Math.round(PZV.s * 100) + "%";
  }
  PZV.apply = applyPZ;
  PZV.zoomAt = (px, py, f) => {
    const ns = Math.min(12, Math.max(0.05, PZV.s * f));
    PZV.x = px - (px - PZV.x) * (ns / PZV.s);
    PZV.y = py - (py - PZV.y) * (ns / PZV.s);
    PZV.s = ns;
    applyPZ();
  };
  PZV.fit = () => {
    const r = port.getBoundingClientRect();
    const iw = img.naturalWidth || 1, ih = img.naturalHeight || 1;
    PZV.s = Math.min(r.width * 0.95 / iw, r.height * 0.95 / ih, 2);
    PZV.x = 0; PZV.y = 0;
    applyPZ();
  };
  PZV.one = () => { PZV.s = 1; PZV.x = 0; PZV.y = 0; applyPZ(); };
  applyPZ();
  img.onload = () => PZV && PZV.fit();
  if (img.complete && img.naturalWidth) PZV.fit();
  setTimeout(() => PZV && PZV.fit(), 150);
  port.onwheel = e => {
    e.preventDefault();
    if (!PZV) return;
    const r = port.getBoundingClientRect();
    PZV.zoomAt(e.clientX - r.left - r.width / 2, e.clientY - r.top - r.height / 2,
      e.deltaY < 0 ? 1.2 : 1 / 1.2);
  };
  let drag = null;
  port.onpointerdown = e => {
    if (e.button !== 0) return;
    drag = { x: e.clientX, y: e.clientY };
    try { port.setPointerCapture(e.pointerId); } catch(x){}
  };
  port.onpointermove = e => {
    if (!drag || !PZV) return;
    PZV.x += e.clientX - drag.x; PZV.y += e.clientY - drag.y;
    drag = { x: e.clientX, y: e.clientY };
    PZV.apply();
  };
  port.onpointerup = port.onpointercancel = () => { drag = null; };
  const zin = ctl.zin, zout = ctl.zout, fitb = ctl.fit, o100 = ctl.one;
  if (zin) zin.onclick = () => PZV && PZV.zoomAt(0, 0, 1.25);
  if (zout) zout.onclick = () => PZV && PZV.zoomAt(0, 0, 0.8);
  if (fitb) fitb.onclick = () => PZV && PZV.fit();
  if (o100) o100.onclick = () => PZV && PZV.one();
}
async function tabPreview(box){
  const d = DETAIL.data, head = d.head_version;
  if (!head){
    box.innerHTML = "<div class='pv-empty'><span class='big'>◻</span><div>No versions yet.</div>" +
      "<div class='pv-hint'>Use “⬆ Check in” in the header to check in a file.</div></div>";
    return;
  }
  box.innerHTML =
    "<div class='row' style='margin-bottom:8px'>" +
      "<label class='dim' for='pvver'>preview version</label>" +
      "<select id='pvver' style='max-width:380px'>" +
        (d.versions || []).map(vv =>
          "<option value='" + vv.id + "'" + (vv.id === head.id ? " selected" : "") + ">v" + vv.seq +
          " · " + esc(vv.author_name || "?") + " · " + fmtTime(vv.committed_at) +
          (["PDF", "DXF"].includes(kindInfo(vv.mime_type, d.file && d.file.filename).label) ? "" :
            vv.thumbnail_sha256 ? "" : vv.thumbnail_error ? " · no preview" : " · no image yet") + "</option>").join("") +
      "</select>" +
    "</div>" +
    "<div class='pv-wrap'>" +
      "<div class='pv-vport' id='pvport'>" +
        "<div class='pv-canvas' id='pvcanvas'><div class='pv-empty' style='height:100%'><span class='big spinner'></span></div></div>" +
      "</div>" +
      "<div class='pv-side'>" +
        "<div class='pv-ctl'>" +
          "<button id='pvzin' title='Zoom in'>＋</button>" +
          "<button id='pvzout' title='Zoom out'>−</button>" +
          "<span class='zlabel' id='pvzlab'>…</span>" +
          "<button id='pvfit' title='Fit to view'>Fit</button>" +
          "<button id='pv100' title='Actual size'>100%</button>" +
        "</div>" +
        "<div class='pv-hint' id='pvhint'></div>" +
        "<div id='pvside3d'></div>" +
        "<button id='pvdwn' style='width:100%'>⬇ Download file</button>" +
        "<div id='pvscweb'></div>" +
        "<div id='pvnative'></div>" +
        "<div id='pvdims'></div>" +
        (isRole("editor") ? "<button id='pvregen' style='width:100%' title='Render the preview again with the current Preview renderer style'>Regenerate preview</button>" : "") +
        (webEditorFor(head.mime_type || (d.file && d.file.mime_type), d.file && d.file.filename) ?
          "<button id='pvwebeditor' style='width:100%'>Open in web editor</button>" : "") +
      "</div>" +
    "</div>";
  $("pvver").onchange = e => loadPreview(e.target.value);
  if ($("pvwebeditor")) $("pvwebeditor").onclick = () => openWebEditor(d.item.id, $("pvver").value);
  $("pvdwn").onclick = async () => {
    const cur = $("pvver") ? $("pvver").value : "";
    const vv = (d.versions || []).find(x => x.id === cur) || head;
    try {
      const buf = await api("GET", "/versions/" + vv.id + "/blob");
      const a = document.createElement("a");
      a.href = URL.createObjectURL(new Blob([buf]));
      a.download = versionDownloadName(vv,d);
      a.click();
      setTimeout(() => URL.revokeObjectURL(a.href), 4000);
    } catch(e2){ toast("Download: " + e2.message, "err"); }
  };
  await loadPreview($("pvver").value);
}
async function loadPreview(vid){
  // A preview that is replaced (or no longer exists) lets go of its DXF viewer first.
  if (DXF_PREVIEW_DISPOSE){ DXF_PREVIEW_DISPOSE(); DXF_PREVIEW_DISPOSE = null; }
  PZV = null;
  const canvas = $("pvcanvas"), port = $("pvport"), hint = $("pvhint");
  if (!canvas) return;
  const d = DETAIL.data;
  const vv = (d.versions || []).find(x => x.id === vid) || d.head_version;
  if (!vv){
    canvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big'>◻</span><div>No version selected.</div></div>";
    return;
  }
  if ($("pvnative")){ $("pvnative").innerHTML=nativeAction(vv,d); wireNativeActions($("pvnative")); }
  const scweb = $("pvscweb");
  if (scweb){
    scweb.innerHTML = solidcraftWebOpenable(vv,d)
      ? "<button id='pvscwebbtn' style='width:100%' title='Open this version in the SolidCraft web CAD app. Check in there adds the edited design as a new version.'>✎ Edit in SolidCraft web</button>"
      : "";
    const scb = $("pvscwebbtn");
    if (scb) scb.onclick = () => openSolidcraftWeb(d.item.id, vv.id);
  }
  if ($("pvregen")) {
    $("pvregen").classList.toggle("hidden",!serverPreviewAllowed(vv,d));
    $("pvregen").onclick=()=>regenerateVersionPreview(vv.id,$("pvregen"));
  }
  await renderVersionPreview({
    canvas: canvas, port: port, hint: hint,
    ctl: { zin: $("pvzin"), zout: $("pvzout"), fit: $("pvfit"), one: $("pv100"), label: $("pvzlab") },
    ctlGroup: port.parentElement ? port.parentElement.querySelector(".pv-ctl") : null,
    urls: PREVIEW_URLS,
    sideBox: $("pvside3d"), dimsBox: $("pvdims"),
    itemId: DETAIL.id,
    // After a model export lands: re-read the item so every panel sees the new
    // version, then re-render the selected one.
    reload: async () => {
      const itemId = DETAIL.id;
      const data = await api("GET", "/items/" + itemId);
      if (DETAIL.id !== itemId) return;
      DETAIL.data = data;
      const sel = $("pvver");
      if (sel) await loadPreview(sel.value);
    },
  }, vv, d);
}
// The object URLs of the last preview render on the item page. A new render revokes them
// once its loading state has replaced the old markup; the quick preview revokes its own
// when its dialog closes.
const PREVIEW_URLS = [];
// Show one version's stored file in a preview surface, picking the viewer by file kind:
// an image pans and zooms, a PDF opens in the browser's viewer, a DXF draws in CADCraft,
// and CAD shows the interactive 3D model when the worker exported one (rotate, pan, zoom,
// fit, bounding box and point-to-point measurement), else the server's rendered preview
// (or says why there is none). The item page's Preview tab and the vault browser's quick
// preview both use it, so the two never drift.
// host = { canvas, port, hint, ctl, ctlGroup, urls, sideBox?, dimsBox?, itemId?, reload?,
//          mode?, viewer? }: ctl wires the zoom buttons ({zin,zout,fit,one,label}, see
// setupPanzoom); ctlGroup is the zoom button column, hidden for the viewers that bring
// their own controls; urls collects the object URLs and is emptied of the previous
// render's URLs when this render starts; sideBox/dimsBox are side-panel slots this render
// fills (the 3D/image toggle and the dimensions panel); mode "2d" forces the rendered
// image over the 3D model; viewer is the live PdmModelViewer, disposed on the next render.
async function renderVersionPreview(host, vv, d){
  if (DXF_PREVIEW_DISPOSE){ DXF_PREVIEW_DISPOSE(); DXF_PREVIEW_DISPOSE = null; }
  if (host.viewer){ try { host.viewer.dispose(); } catch(e){} host.viewer = null; }
  // The side slots belong to the CAD branch; every other kind starts clean.
  if (host.sideBox) host.sideBox.innerHTML = "";
  if (host.dimsBox) host.dimsBox.innerHTML = "";
  PZV = null;
  const canvas = host.canvas, port = host.port, hint = host.hint;
  if (!canvas) return;
  const fn = sourceFilename(vv, d) || (d.item && d.item.filename) || "";
  canvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big spinner'></span><div>loading preview…</div></div>";
  if (hint) hint.textContent = "";
  // The old markup is gone with the loading state: its object URLs can go now.
  if (host.urls){ for (const u of host.urls) URL.revokeObjectURL(u); host.urls.length = 0; }
  // Remove handlers from an image preview before mounting an interactive viewer.
  if (port) port.onwheel = port.onpointerdown = port.onpointermove = port.onpointerup = port.onpointercancel = null;
  const k = kindInfo(vv.mime_type, fn);
  if (host.ctlGroup) host.ctlGroup.classList.toggle("hidden", k.label === "DXF" || k.label === "PDF");
  const track = u => { if (host.urls) host.urls.push(u); };
  try {
    if (k.cls === "img"){
      const buf = await api("GET", "/versions/" + vv.id + "/blob");
      const url = URL.createObjectURL(new Blob([buf], { type: vv.mime_type || "image/png" }));
      track(url);
      canvas.innerHTML = "";
      const img = document.createElement("img");
      img.alt = "preview"; img.src = url;
      canvas.appendChild(img);
      if (hint) hint.textContent = "Image. Drag to pan, scroll to zoom.";
      if (port) setupPanzoom(port, img, host.ctl);
    } else if (k.label === "PDF"){
      const buf = await api("GET", "/versions/" + vv.id + "/blob");
      const url = URL.createObjectURL(new Blob([buf], { type: "application/pdf" }));
      track(url);
      canvas.innerHTML = "";
      const frame = document.createElement("iframe");
      frame.src = url; frame.title = "PDF preview";
      canvas.appendChild(frame);
      if (hint) hint.textContent = "PDF preview. Use the pan and zoom controls of the PDF viewer.";
    } else if (k.label === "DXF"){
      DXF_PREVIEW_DISPOSE = PdmEditors.preview({ container: canvas,
        name: fn || d.item.part_number + ".dxf",
        load: async signal => {
          const r = await fetch("/versions/" + vv.id + "/blob", {
            headers:{ Authorization:"Bearer " + TOKEN }, signal,
          });
          if (!r.ok) throw new Error("Could not load v" + vv.seq + " (HTTP " + r.status + ")");
          return r.arrayBuffer();
        },
        onStatus: message => { if (hint) hint.textContent = message; },
      });
    } else {
      // CAD: the interactive 3D model when the worker exported one; the rendered
      // PNG stays the fallback and the "no model" state.
      const hasModel = !!vv.model_sha256;
      const show3d = hasModel && host.mode !== "2d" && !!window.PdmModelViewer;
      if (show3d){
        if (host.ctlGroup) host.ctlGroup.classList.add("hidden");
        await mountModelViewer(host, vv, d);
        return;
      }
      if (host.ctlGroup) host.ctlGroup.classList.remove("hidden");
      let url = null;
      if (vv.thumbnail_sha256){
        const r = await fetch("/versions/" + vv.id + "/thumbnail",
          { cache:"no-store", headers: { Authorization: "Bearer " + TOKEN } });
        if (r.ok) url = URL.createObjectURL(await r.blob());
      }
      if (url){
        track(url);
        canvas.innerHTML = "";
        const img = document.createElement("img");
        img.className = "model-preview"; img.alt = "rendered preview"; img.src = url;
        canvas.appendChild(img);
        if (hint) hint.textContent = "Rendered preview of this version. Drag to pan · scroll to zoom.";
        if (port) setupPanzoom(port, img, host.ctl);
      } else if (vv.thumbnail_error){
        canvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big'>!</span>" +
          "<div>No rendered preview for v" + vv.seq + ".</div>" +
          "<div class='pv-hint'>" + esc(vv.thumbnail_error) + "</div>" +
          (vv.model_error ? "<div class='pv-hint'>The 3D model job recorded: " + esc(vv.model_error) + "</div>" : "") +
          "<div class='pv-hint'>You can still download the file (⬇).</div></div>";
      } else {
        canvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big'>⬢</span>" +
          "<div>No preview yet for v" + vv.seq + ".</div>" +
          "<div class='pv-hint'>The server renders a preview image and exports a 3D model for CAD files " +
          "(designs, STEP/IGES, FreeCAD, Rhino, Inventor and meshes, and other B-rep CAD after conversion). " +
          "The Jobs page shows the status of background jobs.</div></div>";
      }
      fillPreviewSide(host, vv, d, false, null);
      if (!hasModel) await modelExportPanel(host, vv, d);
    }
  } catch(e){
    canvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big'>!</span>" +
      "<div>Preview failed: " + esc(e.message) + "</div>" +
      "<div class='pv-hint'>You can still download the file (⬇).</div></div>";
  }
}

// ── the 3D model viewer's side of the preview ──────────────────────────────
// The worker's `preview.model` job exports an OBJ mesh per version; these helpers
// mount it (model-viewer.js), keep the dimensions panel and the 3D/image toggle
// in step, and offer the export when a version has no model yet.

// The file types the server can export a model for — the mirror of the
// worker's preview plan (pdm-core PREVIEW_DIRECT_EXTS + PREVIEW_CONVERT_EXTS).
const MODEL_EXPORT_EXTS = [
  "sc","solvecraft","solidcraft","json","step","stp","igs","iges","fcstd","3dm",
  "ipt","iam","3mf","stl","obj","glb","gltf",
  "sldprt","sldasm","slddrw","cgr","prt","x_t","f3d","sat","sab","smt","smb","idw","ipj","jt","wrl",
];
function modelExportable(vv, d){
  return MODEL_EXPORT_EXTS.includes(extOf(sourceFilename(vv, d) || (d.file && d.file.filename) || ""));
}
// A measured quantity (volume, mass): grouped thousands, sensible decimals.
function fmtNum(v){
  if (!Number.isFinite(v)) return "?";
  const a = Math.abs(v);
  if (a >= 1000) return Math.round(v).toLocaleString("en-US");
  const s = a >= 10 ? v.toFixed(1) : v.toFixed(2);
  return s.includes(".") ? s.replace(/0+$/, "").replace(/\.$/, "") : s;
}
// The design.analyze measurements (the JSON of solvecraft-cli eval) as panel
// facts. The shape is the CLI's; read it leniently and show only what is there.
function measurementFacts(m){
  if (!m || typeof m !== "object" || Array.isArray(m) || m.skipped) return null;
  const num = v => (typeof v === "number" && Number.isFinite(v)) ? v : null;
  const tot = (m.total && typeof m.total === "object" && !Array.isArray(m.total)) ? m.total : {};
  const pick = vals => { for (const v of vals){ const n = num(v); if (n !== null) return n; } return null; };
  const vol = pick([tot.volume_mm3, tot.volume, m.volume_mm3, m.volume]);
  const massG = pick([tot.mass_g, m.mass_g]);
  const massKg = pick([tot.mass_kg, m.mass_kg]);
  const massAny = pick([tot.mass, m.mass]);
  const mass = massG !== null ? { v: massG, u: "g" }
    : massKg !== null ? { v: massKg, u: "kg" }
    : massAny !== null ? { v: massAny, u: "" } : null;
  const bodies = num(m.body_count) !== null ? num(m.body_count)
    : (Array.isArray(m.bodies) ? m.bodies.length : null);
  return (vol !== null || mass || bodies !== null) ? { vol, mass, bodies } : null;
}
// The dimensions panel: the mesh's bounding box and triangle count (from the
// viewer), then whatever design.analyze measured (volume, mass, body count).
// Lengths, volume and mass read in the display unit from Settings › Units; the
// viewer's own labels go through the same fmtLen.
function renderDimsPanel(box, vv, d, dims){
  if (!box) return;
  const rows = [];
  if (dims && Array.isArray(dims.extents)){
    const e = dims.extents;
    rows.push(["Bounding box (X × Y × Z)", lenNum(e[0]) + " × " + lenNum(e[1]) + " × " +
      lenNum(e[2]) + " " + displayUnit()]);
    if (dims.triangles != null) rows.push(["Mesh", fmtNum(dims.triangles) + " triangles"]);
  }
  const facts = measurementFacts(vv && vv.measurements);
  if (facts){
    if (facts.vol !== null) rows.push(["Volume", fmtVol(facts.vol)]);
    if (facts.mass) rows.push(["Mass", fmtMass(facts.mass.v, facts.mass.u)]);
    if (facts.bodies !== null) rows.push(["Bodies", String(facts.bodies)]);
  }
  if (!rows.length){ box.innerHTML = ""; return; }
  box.innerHTML = "<div class='pv-dims'><div class='pv-dims-t'>Dimensions</div>" +
    rows.map(r => "<div class='pv-dims-r'><span class='dim'>" + esc(r[0]) +
      "</span><span class='v'>" + esc(r[1]) + "</span></div>").join("") +
    "</div>";
}
// The side-panel slots of a CAD preview: the 3D/image toggle (when a model
// exists) and the dimensions panel. is3d says which surface is on screen;
// dims is the viewer's bounding box once it has loaded one.
function fillPreviewSide(host, vv, d, is3d, dims){
  const side = host.sideBox;
  if (side){
    side.innerHTML = "";
    if (vv.model_sha256 && window.PdmModelViewer){
      const b = document.createElement("button");
      b.type = "button"; b.style.width = "100%";
      b.textContent = is3d ? "Show rendered image" : "Show 3D model";
      b.title = is3d
        ? "The flat render the server made of this version"
        : "Rotate and measure the exported 3D model";
      b.onclick = () => { host.mode = is3d ? "2d" : "3d"; renderVersionPreview(host, vv, d); };
      side.appendChild(b);
    }
  }
  renderDimsPanel(host.dimsBox, vv, d, dims);
}
// Mount the interactive 3D viewer for a version's exported model. On a load
// failure or missing WebGL it falls back to the rendered image path.
async function mountModelViewer(host, vv, d){
  const canvas = host.canvas;
  canvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big spinner'></span><div>loading 3D model…</div></div>";
  let text;
  try {
    const r = await fetch("/versions/" + vv.id + "/model",
      { cache:"no-store", headers: { Authorization: "Bearer " + TOKEN } });
    if (!r.ok){
      throw new Error(r.status === 404
        ? "The 3D model is not available for this version."
        : "Could not load the 3D model (HTTP " + r.status + ").");
    }
    text = await r.text();
  } catch(e){
    canvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big'>!</span>" +
      "<div>" + esc(e.message) + "</div>" +
      "<div class='pv-hint'>You can still download the file (⬇).</div></div>";
    fillPreviewSide(host, vv, d, false, null);
    return;
  }
  canvas.innerHTML = "";
  let lastDims = null;
  const viewer = window.PdmModelViewer.mount(canvas, {
    text,
    // The overlay labels (bounding box, measure) read in the display unit from
    // Settings › Units, through the portal's one length formatter.
    fmtLen: mm => fmtLen(mm),
    onStatus: msg => { if (host.hint) host.hint.textContent = msg || ""; },
    // The viewer reports its bounding box as soon as the mesh is parsed (that
    // happens inside mount); measurements keep the panel in step with it.
    onDims: dims => { lastDims = dims; fillPreviewSide(host, vv, d, true, dims); },
    onMeasures: () => fillPreviewSide(host, vv, d, true, lastDims),
  });
  if (!viewer){
    // No WebGL here: show the rendered image instead.
    host.mode = "2d";
    await renderVersionPreview(host, vv, d);
    return;
  }
  host.viewer = viewer;
  fillPreviewSide(host, vv, d, true, lastDims);
}
// The side-panel extras of a CAD preview without a 3D model yet: while an
// export runs, a status chip; otherwise an export button for editors.
async function modelExportPanel(host, vv, d){
  const side = host.sideBox;
  if (!side || !modelExportable(vv, d) || !isRole("editor")) return;
  let running = false;
  try {
    const { jobs } = await api("GET", "/jobs?active=1");
    running = (jobs || []).some(j => j.kind === "preview.model" && j.payload && j.payload.version_id === vv.id);
  } catch(e){ /* the job list is a nicety; the button stands without it */ }
  if (running){
    const chip = document.createElement("div");
    chip.className = "pv-hint";
    chip.textContent = "3D model export is running…";
    side.appendChild(chip);
    return;
  }
  const b = document.createElement("button");
  b.type = "button"; b.style.width = "100%";
  b.textContent = "Export 3D model";
  b.title = "Export this version as an OBJ mesh the 3D viewer can rotate and measure";
  b.onclick = () => regenerateVersionModel(host, vv, b);
  side.appendChild(b);
}
// Queue the version's model export and re-render once it lands. Mirrors
// regenerateVersionPreview (the thumbnail's own regenerate button).
async function regenerateVersionModel(host, vv, button){
  button.disabled = true; button.textContent = "Exporting…";
  try {
    const { job } = await api("POST", "/versions/" + vv.id + "/model");
    if (!await waitForVersionJob(job.id, button)) return;
    if (host.reload) await host.reload();
    else toast("3D model exported — reopen the preview to see it", "ok");
  } catch(e){ toast("3D model: " + e.message, "err", 8000); }
  finally { button.disabled = false; button.textContent = "Export 3D model"; }
}

// ── quick preview (vault browser) ────────────────────────────────────────
// The Preview entry in an item's context and ⋮ menus opens the stored file in place,
// without leaving the list: the same viewers as the item page's Preview tab (one shared
// renderer, renderVersionPreview), a picker for the item's stored versions, and a
// download for the selected one. Every byte comes from the same signed, organization-
// scoped routes the item page uses (GET /items/{id}, /versions/{id}/blob and
// /versions/{id}/thumbnail), so preview and download carry the same access rules.
// Formats without a viewer say so and offer the download.
async function quickPreview(itemId){
  let d;
  try { d = await api("GET", "/items/" + itemId); }
  catch(e){ toast("Could not open the preview: " + e.message, "err"); return; }
  const it = d.item;
  // vs and head are re-read by the reload path (a 3D model export landing).
  let vs = d.versions || [], head = d.head_version;
  const opener = document.activeElement;
  // The object URLs of this dialog's previews, revoked when it closes. A new render
  // revokes the previous one's URLs once its loading state has replaced the old markup.
  const urls = [];
  const uid = "qpv" + Math.random().toString(36).slice(2, 8);
  const wrap = document.createElement("dialog");
  wrap.className = "modal-backdrop quickpv-backdrop";
  wrap.setAttribute("aria-labelledby", uid + "-t");
  const win = document.createElement("div"); win.className = "modal quickpv";
  const headBar = document.createElement("div"); headBar.className = "modal-head";
  const ht = document.createElement("h3"); ht.id = uid + "-t";
  ht.textContent = itemName(it) + " · " + it.part_number;
  headBar.appendChild(ht);
  const x = document.createElement("button"); x.type = "button"; x.className = "modal-x"; x.textContent = "✕";
  x.setAttribute("aria-label", "Close preview"); x.title = "Close"; headBar.appendChild(x);
  const body = document.createElement("div"); body.className = "modal-body quickpv-body";

  // The version picker and the file's kind and size, over the preview surface.
  const metaRow = document.createElement("div"); metaRow.className = "row qpv-meta";
  let sel = null;
  // The picker's options, rebuilt from `vs` (the reload path refreshes them).
  const fillVersionOptions = () => {
    if (!sel) return;
    const cur = sel.value;
    sel.innerHTML = "";
    for (const vv of vs){
      const op = document.createElement("option"); op.value = vv.id;
      op.textContent = "v" + vv.seq + " · " + (vv.author_name || "?") + " · " + fmtTime(vv.committed_at) +
        (["PDF", "DXF"].includes(kindInfo(vv.mime_type, sourceFilename(vv, d)).label) ? "" :
          vv.thumbnail_sha256 ? "" : vv.thumbnail_error ? " · no preview" : " · no image yet");
      sel.appendChild(op);
    }
    if (cur && Array.from(sel.options).some(o => o.value === cur)) sel.value = cur;
  };
  if (vs.length){
    const lab = document.createElement("label"); lab.className = "dim"; lab.textContent = "Version";
    lab.htmlFor = uid + "-ver";
    sel = document.createElement("select"); sel.id = uid + "-ver"; sel.style.maxWidth = "min(380px, 100%)";
    fillVersionOptions();
    metaRow.appendChild(lab); metaRow.appendChild(sel);
  }
  const shown = head || vs[0] || null;
  const meta = document.createElement("span"); meta.className = "dim grow";
  if (shown) meta.innerHTML = kindBadge(shown.mime_type, sourceFilename(shown, d)) +
    " · " + bytes(shown.size_bytes) + " · " + vs.length + (vs.length === 1 ? " version" : " versions");
  else meta.textContent = "No file yet";
  metaRow.appendChild(meta);
  body.appendChild(metaRow);

  const pvwrap = document.createElement("div"); pvwrap.className = "pv-wrap";
  const vport = document.createElement("div"); vport.className = "pv-vport";
  const vcanvas = document.createElement("div"); vcanvas.className = "pv-canvas";
  vport.appendChild(vcanvas);
  const side = document.createElement("div"); side.className = "pv-side";
  const ctlRow = document.createElement("div"); ctlRow.className = "pv-ctl";
  const mkBtn = (txt, title) => { const b = document.createElement("button");
    b.type = "button"; b.textContent = txt; if (title) b.title = title; return b; };
  const bIn = mkBtn("＋", "Zoom in"), bOut = mkBtn("−", "Zoom out");
  const zlab = document.createElement("span"); zlab.className = "zlabel"; zlab.textContent = "…";
  const bFit = mkBtn("Fit", "Fit to view"), b100 = mkBtn("100%", "Actual size");
  ctlRow.appendChild(bIn); ctlRow.appendChild(bOut); ctlRow.appendChild(zlab);
  ctlRow.appendChild(bFit); ctlRow.appendChild(b100);
  const hint = document.createElement("div"); hint.className = "pv-hint";
  const sideBox = document.createElement("div");
  const dl = document.createElement("button"); dl.type = "button"; dl.id = uid + "-dl"; dl.style.width = "100%";
  dl.innerHTML = kindSvg("ic-download") + " Download";
  const scwebBox = document.createElement("div");
  const dimsBox = document.createElement("div");
  const detailsBtn = document.createElement("button"); detailsBtn.type = "button";
  detailsBtn.style.width = "100%"; detailsBtn.textContent = "Open details";
  side.appendChild(ctlRow); side.appendChild(hint); side.appendChild(sideBox); side.appendChild(dl);
  side.appendChild(scwebBox); side.appendChild(detailsBtn); side.appendChild(dimsBox);
  pvwrap.appendChild(vport); pvwrap.appendChild(side);
  body.appendChild(pvwrap);

  let gone = false;
  const shut = () => {
    if (gone) return; gone = true;
    if (DXF_PREVIEW_DISPOSE){ DXF_PREVIEW_DISPOSE(); DXF_PREVIEW_DISPOSE = null; }
    PZV = null;
    if (qHost.viewer){ try { qHost.viewer.dispose(); } catch(e){} qHost.viewer = null; }
    for (const u of urls) URL.revokeObjectURL(u);
    urls.length = 0;
    if (wrap.open && wrap.close) wrap.close();
    wrap.remove();
    if (opener && opener.isConnected && opener.focus) opener.focus();
  };
  x.onclick = shut;
  // Escape (the dialog's cancel) and a click on the dimmed backdrop close the preview.
  wrap.addEventListener("cancel", e => { e.preventDefault(); shut(); });
  wrap.onmousedown = e => { if (e.target === wrap) shut(); };

  const selected = () => (sel ? vs.find(vv => vv.id === sel.value) : null) || head || vs[0] || null;
  // The dialog's preview host, shared by every render so the 3D viewer and the
  // side panels survive a version switch; `reload` re-reads the item after a
  // 3D model export lands.
  const qHost = {
    canvas: vcanvas, port: vport, hint: hint,
    ctl: { zin: bIn, zout: bOut, fit: bFit, one: b100, label: zlab },
    ctlGroup: ctlRow,
    urls: urls,
    sideBox: sideBox, dimsBox: dimsBox,
    itemId: it.id,
    reload: async () => {
      const data = await api("GET", "/items/" + it.id);
      d = data;
      vs = data.versions || [];
      head = data.head_version;
      fillVersionOptions();
      await renderSelected();
    },
  };
  // Renders run one after another: switching versions quickly keeps the last choice on
  // screen instead of letting a slow earlier read finish on top of it.
  let rendering = Promise.resolve();
  const renderSelectedNow = async () => {
    const vv = selected();
    if (!vv) return;
    scwebBox.innerHTML = "";
    if (solidcraftWebOpenable(vv, d)){
      const b = document.createElement("button"); b.type = "button"; b.style.width = "100%";
      b.title = "Open this version in the SolidCraft web CAD app. Check in there adds the edited design as a new version.";
      b.textContent = "Edit in SolidCraft web";
      b.onclick = () => openSolidcraftWeb(it.id, vv.id);
      scwebBox.appendChild(b);
    }
    await renderVersionPreview(qHost, vv, d);
  };
  const renderSelected = () => { rendering = rendering.then(renderSelectedNow); return rendering; };
  dl.onclick = () => {
    const vv = selected();
    if (vv) downloadDesign("/versions/" + vv.id + "/blob", versionDownloadName(vv, d));
  };
  detailsBtn.onclick = () => { shut(); openDetail(it.id); };

  if (!vs.length){
    // S6: the empty state names what is missing and the next step; the download says why.
    vcanvas.innerHTML = "<div class='pv-empty' style='height:100%'><span class='big'>◻</span>" +
      "<div>This item has no file yet.</div>" +
      "<div class='pv-hint'>Upload a file or check in a design; it appears here at once.</div></div>";
    ctlRow.classList.add("hidden");
    dl.disabled = true; dl.title = "There is no file to download yet";
  } else {
    if (sel){ sel.value = head ? head.id : vs[0].id; sel.onchange = () => renderSelected(); }
    await renderSelected();
  }

  win.appendChild(headBar); win.appendChild(body);
  wrap.appendChild(win);
  document.body.appendChild(wrap);
  if (typeof wrap.showModal === "function") wrap.showModal();
  else wrap.setAttribute("open", "");
  if (sel) sel.focus(); else x.focus();
}

// ── files tab (issue #83): the documents a part owns and the shared documents linked to it ──
// An owned document is stored under the part: it is an item of its own (its versions, its
// preview, its own page) that this list shows, and it goes with the part when the part is
// deleted. A shared document is kept in one managed place and linked by its id, so moving the
// document keeps the link working, and its where-used lists every part that links to it. A
// release of the part pins the exact version of every document of this list.
function filesRowsHtml(docs, canEdit){
  return docs.map(doc => {
    const name = doc.filename || "(no file)";
    const verTxt = doc.head_version_id
      ? "v" + doc.head_seq + " · " + doc.versions + (doc.versions === 1 ? " version" : " versions")
      : "<span class='dim'>no version yet</span>";
    const source = doc.owned
      ? "<span class='badge'>Owned</span>"
      : "<span class='dim'>Shared" +
        (doc.role && doc.role !== "document" ? " · " + esc(doc.role) : "") + "</span>";
    const acts = [];
    if (doc.head_version_id) acts.push("<button class='small' data-fpreview='" + doc.document_id + "'>Preview</button>");
    if (canEdit) acts.push("<button class='small' data-fnew='" + doc.document_id + "'>New version</button>");
    if (canEdit && doc.owned) acts.push("<button class='small' data-fdel='" + doc.document_id + "'>Delete</button>");
    if (canEdit && !doc.owned) acts.push("<button class='small' data-funlink='" + doc.document_id + "'>Unlink</button>");
    return "<tr>" +
      "<td><a href='#/items/" + doc.document_id + "'>" + esc(name) + "</a>" +
        "<div class='dim mono' style='font-size:var(--fs-sm)'>" + esc(doc.part_number) + "</div></td>" +
      "<td>" + kindBadge(doc.mime_type, name) + "</td>" +
      "<td>" + source + "</td>" +
      "<td>" + verTxt + "</td>" +
      "<td class='muted'>" + (doc.head_committed_at ? fmtTime(doc.head_committed_at) : "—") + "</td>" +
      "<td style='white-space:nowrap'>" + acts.join(" ") + "</td></tr>";
  }).join("");
}
function tabFiles(box){
  const docs = DETAIL.docs || [];
  const canEdit = isRole("editor");
  box.innerHTML =
    (canEdit ?
      "<div class='row' style='margin-bottom:10px'>" +
        "<button class='small primary' id='fup'>⬆ Upload document</button>" +
        "<button class='small' id='flink'>Link shared document…</button>" +
        "<input type='file' id='ffile' class='hidden'>" +
      "</div>" : "") +
    (docs.length ?
      "<table><thead><tr><th>Document</th><th>Type</th><th>Source</th><th>Versions</th>" +
      "<th>Updated</th><th></th></tr></thead><tbody>" + filesRowsHtml(docs, canEdit) + "</tbody></table>" +
      "<div class='dim' style='font-size:var(--fs-sm);margin-top:8px'>A document the part owns is stored under the part and goes with it. " +
      "A shared document is kept in one place and linked by its id: moving it keeps every link working. " +
      "Releasing the part pins the exact version of every document of this list.</div>" :
      "<div class='empty'>No documents yet. " +
      (canEdit ? "Upload a document the part owns (a datasheet, a drawing, a certificate), or link a shared document kept elsewhere."
               : "This part has no documents yet.") + "</div>");
  if (!canEdit) return;
  $("fup").onclick = () => $("ffile").click();
  $("ffile").onchange = async e => {
    const file = e.target.files[0];
    e.target.value = "";
    if (!file) return;
    const row = uploadPanel().add(DETAIL.data.item.part_number + ": " + file.name);
    try {
      const up = await uploadBlob(file, (a, b) => row.progress(a, b));
      await api("POST", "/items/" + DETAIL.id + "/documents", {
        filename: file.name, sha256: up.blob.sha256, mime_type: file.type || null,
      });
      row.done("Document uploaded");
      ALLITEMS = []; ALLITEMS_AT = 0;
      CUR_RELOAD && CUR_RELOAD();
    } catch(err){ row.fail("Not uploaded: " + err.message); }
  };
  $("flink").onclick = async () => {
    const pick = await linkDocumentDialog();
    if (!pick) return;
    try {
      await api("POST", "/items/" + DETAIL.id + "/document-links",
        { document_id: pick.document_id, role: pick.role });
      toast("Document linked", "ok");
      CUR_RELOAD && CUR_RELOAD();
    } catch(e){ toast("Could not link the document: " + e.message, "err"); }
  };
  box.querySelectorAll("[data-fpreview]").forEach(b =>
    b.addEventListener("click", () => quickPreview(b.dataset.fpreview)));
  box.querySelectorAll("[data-fnew]").forEach(b =>
    b.addEventListener("click", () => newDocumentVersion(b.dataset.fnew)));
  box.querySelectorAll("[data-fdel]").forEach(b =>
    b.addEventListener("click", () => deleteOwnedDocument(b.dataset.fdel)));
  box.querySelectorAll("[data-funlink]").forEach(b =>
    b.addEventListener("click", () => unlinkSharedDocument(b.dataset.funlink)));
}
// A new version of a document: upload, then check in on top of the version this list shows.
// The document is an item like any other, so the same check-in flow serves it.
async function newDocumentVersion(documentId){
  const doc = (DETAIL.docs || []).find(x => x.document_id === documentId);
  if (!doc) return;
  const inp = document.createElement("input");
  inp.type = "file";
  inp.onchange = async () => {
    const file = inp.files[0];
    if (!file) return;
    const row = uploadPanel().add(doc.part_number + ": " + file.name);
    try {
      const base = doc.head_version_id ? doc.head_seq : null;
      const r = await commitVersion(documentId, base, await uploadBlob(file, (a, b) => row.progress(a, b)),
        { commit_message: "" });
      row.done("Checked in as v" + r.version.seq);
      CUR_RELOAD && CUR_RELOAD();
    } catch(err){ row.fail("Not checked in: " + err.message); }
  };
  inp.click();
}
async function deleteOwnedDocument(documentId){
  const doc = (DETAIL.docs || []).find(x => x.document_id === documentId);
  const name = doc ? doc.filename || doc.part_number : documentId;
  const f = await openModal("Delete document", [], { label: "Delete", danger: true },
    "<div class='modal-note' style='margin-bottom:10px'>Delete “" + esc(name) + "” from this part? " +
    "The document and its versions go with it. If a release pinned one of its versions, the " +
    "server refuses the delete: the release keeps that version.</div>");
  if (!f) return;
  try {
    await api("DELETE", "/items/" + DETAIL.id + "/documents/" + documentId);
    toast("Document deleted", "ok");
    CUR_RELOAD && CUR_RELOAD();
  } catch(e){ toast("Could not delete the document: " + e.message, "err"); }
}
async function unlinkSharedDocument(documentId){
  const doc = (DETAIL.docs || []).find(x => x.document_id === documentId);
  const name = doc ? doc.filename || doc.part_number : documentId;
  const f = await openModal("Unlink document", [], { label: "Unlink", danger: true },
    "<div class='modal-note' style='margin-bottom:10px'>Unlink “" + esc(name) + "” from this part? " +
    "The document stays where it is; the other parts that link to it are untouched.</div>");
  if (!f) return;
  try {
    await api("DELETE", "/items/" + DETAIL.id + "/document-links/" + documentId);
    toast("Document unlinked", "ok");
    CUR_RELOAD && CUR_RELOAD();
  } catch(e){ toast("Could not unlink the document: " + e.message, "err"); }
}
// The "Link shared document" dialog: search items by part number or description, pick one,
// and say what it is to the part. The link names the document by its id, so a later move of
// the document keeps the link working. Resolves to { document_id, role } or null.
function linkDocumentDialog(){
  return new Promise(resolve => {
    const opener = document.activeElement;
    let picked = null;
    const wrap = document.createElement("dialog");
    wrap.className = "modal-backdrop";
    const win = document.createElement("div");
    win.className = "modal";
    win.innerHTML =
      "<div class='modal-head'><h3>Link shared document</h3>" +
      "<button type='button' class='modal-x' aria-label='Close'>✕</button></div>" +
      "<div class='modal-body'>" +
      "<div class='modal-note' style='margin-bottom:10px'>A shared document is kept in one place and linked from parts by its id. " +
      "Search for the document item (a part number or a description), then link it.</div>" +
      "<div class='row'><input id='ldq' style='flex:1' placeholder='part number or description…'>" +
      "<button type='button' class='small' id='ldsearch'>Search</button></div>" +
      "<div id='ldres' style='max-height:240px;overflow:auto;margin:10px 0'></div>" +
      "<div class='row'><label class='dim' for='ldrole'>Role</label>" +
      "<input id='ldrole' style='flex:1' value='document' placeholder='datasheet, drawing, certificate…'></div>" +
      "</div>" +
      "<div class='modal-foot'><button type='button' class='small' id='ldcancel'>Cancel</button>" +
      "<button type='button' class='small primary' id='ldok' disabled>Link</button></div>";
    wrap.appendChild(win);
    document.body.appendChild(wrap);
    const shut = v => {
      if (wrap.open && wrap.close) wrap.close();
      wrap.remove();
      if (opener && opener.isConnected && opener.focus) opener.focus();
      resolve(v);
    };
    win.querySelector(".modal-x").onclick = () => shut(null);
    $("ldcancel").onclick = () => shut(null);
    wrap.addEventListener("cancel", e => { e.preventDefault(); shut(null); });
    const run = async () => {
      const t = $("ldq").value.trim();
      if (!t) return;
      $("ldres").innerHTML = "<div class='skel'><span class='spinner'></span> searching…</div>";
      try {
        const d = await api("GET", "/search?q=" + encodeURIComponent(t) + "&limit=20");
        const items = d.results || [];
        picked = null;
        $("ldok").disabled = true;
        $("ldres").innerHTML = items.length ?
          items.map(it =>
            "<label class='row' style='gap:8px;padding:4px 0;border-bottom:1px solid var(--line)'>" +
            "<input type='radio' name='ldpick' value='" + it.id + "'>" +
            "<span><b>" + esc(it.part_number) + "</b> " + esc(it.description || "") +
            " <span class='dim'>" + esc(it.classification || "") + "</span></span></label>").join("") :
          "<div class='dim'>Nothing matches “" + esc(t) + "”. Documents a part owns are not listed here: " +
          "link a document item that no part owns.</div>";
        $("ldres").querySelectorAll("input[name=ldpick]").forEach(r =>
          r.addEventListener("change", () => { picked = r.value; $("ldok").disabled = false; }));
      } catch(e){ $("ldres").innerHTML = "<div class='errbox'>" + esc(e.message) + "</div>"; }
    };
    $("ldsearch").onclick = run;
    $("ldq").addEventListener("keydown", e => { if (e.key === "Enter") run(); });
    $("ldok").onclick = () => {
      if (!picked) return;
      const role = $("ldrole").value.trim() || "document";
      shut({ document_id: picked, role });
    };
    if (typeof wrap.showModal === "function") wrap.showModal();
    else wrap.setAttribute("open", "");
    $("ldq").focus();
  });
}

// ── versions tab ──
async function tabVersions(box){
  const d = DETAIL.data, vs = d.versions || [], head = d.head_version;
  if (!vs.length){
    box.innerHTML = "<div class='empty'>No versions yet. Check in a file to make v1.</div>";
    return;
  }
  box.innerHTML =
    "<div id='cmpbox'></div>" +
    "<table><thead><tr>" +
    "<th style='width:30px'></th><th>Version</th><th>Type</th><th class='num'>Size</th><th>File hash</th>" +
    "<th>Author</th><th>Checked in</th><th>Check-in note</th><th></th>" +
    "</tr></thead><tbody>" +
    vs.map(vv =>
      "<tr>" +
      "<td><input type='checkbox' data-cmp='" + vv.id + "'" +
        (DETAIL.cmp.has(vv.id) ? " checked" : "") + " title='Select two versions to compare'></td>" +
      "<td><span style='display:inline-flex;align-items:center;gap:6px'>" +
        "<span class='thumb-sm" +
        ((!vv.thumbnail_sha256 && vv.thumbnail_error) ? " thumb-err" : "") + "'" +
        ((!vv.thumbnail_sha256 && vv.thumbnail_error) ? " title='No preview: " + esc(vv.thumbnail_error) + "'" : "") +
        " data-thumb='" +
        (vv.thumbnail_sha256 ? "/versions/" + vv.id + "/thumbnail" : "") + "'></span>" +
        "<b>v" + vv.seq + "</b>" +
        (versionChangeTag(vv) ? " <span class='dim' style='white-space:nowrap'>" + versionChangeTag(vv) + "</span>" : "") +
        (head && head.id === vv.id ? " <span class='badge'>Current</span>" : "") +
        (vv.reference_items ? " <span class='dim' style='white-space:nowrap'>" + usesItemsText(vv.reference_items) + "</span>" : "") +
        (vv.unresolved_references ? " <span class='dim' style='white-space:nowrap'>" + unresolvedReferencesText(vv.unresolved_references) + "</span>" : "") + "</span></td>" +
      "<td>" + kindBadge(vv.mime_type, sourceFilename(vv,d) || vv.native_format) + "</td>" +
      "<td class='muted num'>" + bytes(vv.size_bytes) + "</td>" +
      "<td class='mono muted' title='" + esc(vv.sha256 || "") + "'>" + shaShort(vv.sha256) + "</td>" +
      "<td class='muted'>" + esc(vv.author_name || "—") + "</td>" +
      "<td class='muted' title='" + fmtDate(vv.committed_at) + "'>" + fmtTime(vv.committed_at) + "</td>" +
      "<td class='muted' style='max-width:220px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap' " +
        "title='" + esc(vv.commit_message || "") + "'>" + esc(vv.commit_message || "") + "</td>" +
      "<td style='white-space:nowrap'>" +
        "<button class='small' data-dl='" + vv.id + "' title='Download this version'>⬇</button>" +
        nativeAction(vv,d) +
        (webEditorFor(vv.mime_type, d.file && d.file.filename) ?
          "<button class='small' data-web='" + vv.id + "'>Open in web editor</button>" : "") +
        (head && head.id !== vv.id ?
          "<button class='small' data-rs='" + vv.id + "' title='Check in this version again as the new current version'>↺ Restore</button>" : "") +
      "</td></tr>").join("") +
    "</tbody></table>" +
    "<div class='dim' style='font-size:var(--fs-sm);margin-top:8px'>Tick two versions to compare them: type, size, hash, properties, the versions and files each uses, and the previews side by side. " +
    "A version never changes. Restore adds a new version and keeps the history.</div>";
  await attachThumbs(box);
  box.querySelectorAll("[data-cmp]").forEach(cb => cb.addEventListener("change", () => {
    if (cb.checked) DETAIL.cmp.add(cb.dataset.cmp);
    else DETAIL.cmp.delete(cb.dataset.cmp);
    if (DETAIL.cmp.size > 2) DETAIL.cmp.delete([...DETAIL.cmp][0]);
    updateCompare(box, vs);
  }));
  box.querySelectorAll("[data-dl]").forEach(b => b.addEventListener("click", async () => {
    const vv = vs.find(x => x.id === b.dataset.dl);
    if (!vv) return;
    await downloadDesign("/versions/" + vv.id + "/blob", versionDownloadName(vv,d));
  }));
  box.querySelectorAll("[data-rs]").forEach(b => b.addEventListener("click", () => {
    const vv = vs.find(x => x.id === b.dataset.rs);
    if (vv) restoreVersion(vv);
  }));
  box.querySelectorAll("[data-web]").forEach(b => b.addEventListener("click", () => openWebEditor(d.item.id, b.dataset.web)));
  wireNativeActions(box);
  updateCompare(box, vs);
}
// The two checked versions side by side, from `GET /items/{id}/versions/compare`: their type,
// size, hash, author and note, the item's properties at each version's check-in time, and the
// versions and files each uses. The last request wins; a refusal stays in the box.
let CMP_REQ = 0;
async function updateCompare(box, vs){
  const cbox = box.querySelector("#cmpbox");
  if (!cbox) return;
  const ids = [...DETAIL.cmp];
  if (ids.length !== 2){ cbox.innerHTML = ""; return; }
  const req = ++CMP_REQ;
  cbox.innerHTML = "<div class='card dim'>Comparing…</div>";
  let d;
  try {
    d = await api("GET", "/items/" + DETAIL.id + "/versions/compare?a=" + ids[0] + "&b=" + ids[1]);
  } catch(e){
    if (req === CMP_REQ) cbox.innerHTML = "<div class='card err'>Compare: " + esc(e.message) + "</div>";
    return;
  }
  if (req !== CMP_REQ) return;
  cbox.innerHTML = compareHtml(d);
  attachThumbs(cbox);
}
// One side of the comparison table. A value that differs from the other side is bold and the row
// says "Changed", not only coloured. `props` is a list of [key, value] pairs from the audit log.
function compareHtml(d){
  const va = d.a, vb = d.b;
  // A changed row is marked by a word and bold values, not only by its background.
  const cmpRow = (name, ha, hb, diff) =>
    "<tr" + (diff ? " style='background:var(--active)'" : "") + "><td class='dim'>" + name + "</td>" +
    "<td>" + (diff ? "<b>" + ha + "</b>" : ha) + "</td><td>" + (diff ? "<b>" + hb + "</b>" : hb) + "</td>" +
    "<td>" + (diff ? "<b>Changed</b>" : "") + "</td></tr>";
  const row = (name, va2, vb2) => {
    const sa = String(va2 != null ? va2 : ""), sb = String(vb2 != null ? vb2 : "");
    return cmpRow(name, esc(sa), esc(sb), sa !== sb);
  };
  const ka = kindInfo(va.mime_type, va.filename || ""), kb = kindInfo(vb.mime_type, vb.filename || "");
  const typeRow = cmpRow("Type", ka.icon + " " + esc(ka.label), kb.icon + " " + esc(kb.label), ka.label !== kb.label);
  const propText = v => typeof v === "object" && v !== null ? JSON.stringify(v) : String(v != null ? v : "");
  // The properties of both sides, one row per key: a key only one side has shows on the other as
  // "—" and counts as changed.
  const keys = [...new Set([...(va.properties || []), ...(vb.properties || [])].map(p => p[0]))].sort();
  const propOf = (side, k) => {
    const found = (side.properties || []).find(p => p[0] === k);
    return found ? propText(found[1]) : "";
  };
  const propRows = keys.length
    ? keys.map(k => row(k, propOf(va, k) || "—", propOf(vb, k) || "—")).join("")
    : "<tr><td class='dim' colspan='4'>No properties at either version.</td></tr>";
  // The versions each side uses, by version id and kind: a version only one side uses says so,
  // and the kind and the count changes mark the row too.
  const refKey = r => r.version_id + "|" + r.kind;
  const refsOf = side => side.references || [];
  const aIds = new Set(refsOf(va).map(refKey)), bIds = new Set(refsOf(vb).map(refKey));
  const refLabel = r => "<a href='#/items/" + esc(r.item_id) + "'>" + esc(r.item_number) + "</a> v" +
    esc(r.version) + (r.kind && r.kind !== "model" ? " (" + esc(r.kind) + ")" : "") +
    (r.occurrences > 1 ? " ×" + esc(r.occurrences) : "");
  const refCell = (side, otherIds) => {
    const list = refsOf(side);
    if (!list.length) return "<span class='dim'>Uses nothing.</span>";
    return "<ul style='margin:4px 0;padding-left:16px'>" + list.map(r =>
      "<li>" + refLabel(r) + (otherIds.has(refKey(r)) ? "" :
        " <span class='dim'>(only in v" + esc(side.seq) + ")</span>") + "</li>").join("") + "</ul>";
  };
  const unresolvedCell = side => (side.unresolved_references || []).length
    ? "<ul style='margin:4px 0;padding-left:16px'>" + side.unresolved_references.map(r =>
        "<li>" + esc(r.name) + (r.occurrences > 1 ? " ×" + esc(r.occurrences) : "") + "</li>").join("") + "</ul>"
    : "<span class='dim'>None.</span>";
  const previewCell = side => side.thumbnail_sha256
    ? "<span class='thumb-sm pcov' data-thumb='/versions/" + side.id + "/thumbnail'></span>"
    : "<span class='dim'>No preview stored.</span>";
  const sameRefs = [...aIds].sort().join("|") === [...bIds].sort().join("|");
  const usesRow = cmpRow("Uses", refCell(va, bIds), refCell(vb, aIds), !sameRefs);
  const unresolvedRow = cmpRow("Unresolved files", unresolvedCell(va), unresolvedCell(vb),
    JSON.stringify(va.unresolved_references || []) !== JSON.stringify(vb.unresolved_references || []));
  return "<div class='card' style='margin-bottom:10px'>" +
    "<b style='font-size:var(--fs-base)'>Comparing v" + esc(va.seq) + " ↔ v" + esc(vb.seq) + "</b>" +
    "<div class='grid2' style='margin-top:10px'>" +
      "<div><div class='dim' style='font-size:var(--fs-sm)'>v" + esc(va.seq) + " preview</div>" + previewCell(va) + "</div>" +
      "<div><div class='dim' style='font-size:var(--fs-sm)'>v" + esc(vb.seq) + " preview</div>" + previewCell(vb) + "</div>" +
    "</div>" +
    "<table style='margin-top:8px'><thead><tr><th></th><th>v" + esc(va.seq) + "</th><th>v" + esc(vb.seq) + "</th>" +
    "<th></th></tr></thead><tbody>" +
    typeRow +
    row("Size", bytes(va.size_bytes), bytes(vb.size_bytes)) +
    row("File hash", va.sha256 || "", vb.sha256 || "") +
    row("Author", va.author_name || "", vb.author_name || "") +
    row("Checked in", fmtDate(va.committed_at), fmtDate(vb.committed_at)) +
    row("Check-in note", va.commit_message || "", vb.commit_message || "") +
    usesRow + unresolvedRow +
    "</tbody></table>" +
    "<h3 class='dim' style='margin:12px 0 4px;font-size:var(--fs-sm)'>Properties at each version</h3>" +
    "<p class='dim' style='font-size:var(--fs-sm);margin:0 0 6px'>" + esc(d.properties_note || "") + "</p>" +
    "<table><thead><tr><th></th><th>v" + esc(va.seq) + "</th><th>v" + esc(vb.seq) + "</th><th></th></tr></thead><tbody>" +
    propRows + "</tbody></table></div>";
}
async function restoreVersion(vv){
  const id = DETAIL.id;
  // Other refusals stay in the dialog with the note. A newer version closes it: the item page
  // banner says why and offers that version.
  const d2 = await openModal("Restore v" + vv.seq + " as a new version", [
    { id:"msg", label:"Check-in note",
      value: "Restore of v" + vv.seq + (vv.commit_message ? " (" + vv.commit_message + ")" : "") }
  ], { label:"Restore", busyLabel:"Restoring…", onSubmit: async f => {
    // Restore on top of the head this page shows, never a newer one checked in meanwhile.
    const shown = DETAIL.data.head_version;
    try {
      return await commitVersion(id, shown ? shown.seq : null, vv, {
        commit_message: f.msg || "",
        filename: (DETAIL.data.file && DETAIL.data.file.filename) || null,
        mime_type: vv.mime_type || null,
      });
    } catch(e){
      if (!e.conflict) throw e;
      DETAIL.conflict = { itemId: id, seq: e.conflict.seq, text: "v" + vv.seq + " was not restored: " +
        e.conflict.what + ". Look at v" + e.conflict.seq + " first, then restore again if you still need to." };
      return { conflict: true };
    }
  } });
  if (!d2) return;
  if (!d2.conflict){
    toast("Restored v" + vv.seq + " as v" + d2.version.seq, "ok");
    DETAIL.cmp.clear();
  }
  CUR_RELOAD && CUR_RELOAD();
}

// ── revisions tab / release ──
// The kind of a release. Releases from older servers have none and are production releases.
function releaseKindOf(r){ return r && r.kind === "preliminary" ? "preliminary" : "production"; }
// The warning of the release dialog for a flat pattern that SolidCraft rebuilt with another shape.
// Only the newest generated flat pattern of the released version counts: a hand-attached DXF gives
// no texts, and texts about sketches only give no warning. "" when there is nothing to say.
function releaseRebuiltHTML(outputs, version){
  const row = (outputs || []).find(o => o && o.kind === "flat_pattern_dxf" && o.origin === "generated" && o.source_version_id === (version && version.id));
  if (!version || !row || !Array.isArray(row.rebuilt_bodies) || !row.rebuilt_bodies.length) return "";
  const texts = Array.isArray(row.rebuilt_differently) && row.rebuilt_differently.length ? row.rebuilt_differently : row.rebuilt_bodies;
  return "<div class='modal-note' style='margin-bottom:10px;color:var(--warn)'><b>Rebuilt by SolidCraft.</b> SolidCraft rebuilt this design with another shape than the one saved in it, so the flat pattern of v" + esc(version.seq) + " has the rebuilt shape. If this release makes a PDF of a drawing, the PDF shows the shape that was saved. SolidCraft said: " + esc(texts.join(" | ")) + ". " + esc(REBUILT_WHAT_TO_DO) + "</div>";
}
// The server picks the next label (A to Z, then AA, after the latest release). A version can have one
// preliminary release and one production release. The dialog asks for both kinds and stops early only
// for a version with a production release.
async function releaseItem(){
  // A second click while the label loads or the dialog is open does nothing.
  if (releaseItem.busy) return;
  releaseItem.busy = true;
  try { await releaseItemNow(); }
  finally { releaseItem.busy = false; }
}
async function releaseItemNow(){
  const id = DETAIL.id;
  const head = DETAIL.data.head_version;
  if (!head){ toast("Check in a version first", "err"); return; }
  const done = (DETAIL.revs || []).find(r => r.version_id === head.id && releaseKindOf(r) === "production");
  if (done){
    // The page may be old: a newer version gets the usual "checked in after" banner instead.
    const now = (await api("GET", "/items/" + id).catch(() => ({}))).head_version;
    if (now && now.id !== head.id){
      DETAIL.conflict = { itemId: id, seq: now.seq, text: "Not released: v" + now.seq + " was checked in by " +
        (now.author_name || "someone") + " at " + clockTime(now.committed_at) + " after this page loaded. " +
        "Look at v" + now.seq + ", then release again." };
      CUR_RELOAD && CUR_RELOAD();
      return;
    }
    toast("v" + head.seq + " is already released as revision " + done.label + ". Check in a new version, then release that version.", "err");
    return;
  }
  const next = { production: "", preliminary: "" };
  try { next.production = (await api("GET", "/items/" + id + "/revisions/next")).label || ""; }
  catch(e){}   // an empty label still gets the next label from the server
  try { next.preliminary = (await api("GET", "/items/" + id + "/revisions/next?kind=preliminary")).label || ""; }
  catch(e){}   // an empty label still gets the next P label from the server
  // Say exactly which version is released; the server releases the head at that moment.
  const lock = DETAIL.data.lock;
  const unresolved = await unresolvedWarningHTML(head);
  // The BOM warnings of the version (issue #220). A failed read shows nothing, and the release goes ahead.
  const bomDoc = await api("GET", "/versions/" + head.id + "/bom?limit=500").catch(() => null);
  const bomList = bomDoc && Array.isArray(bomDoc.warnings) ? bomDoc.warnings : [];
  const bomTexts = { unresolved_reference: "is not in the PDM", child_obsolete: "is obsolete",
    child_unreleased: "has no release", child_preliminary: "has only a preliminary release",
    phantom_bodies_unknown: "is a phantom, and the PDM cannot tell if it has bodies of its own" };
  const bomStrict = bomList.some(w => ["unresolved_reference", "child_unreleased", "child_preliminary"].includes(w.code)) &&
    (await api("GET", "/settings/release-bom").catch(() => ({}))).release_bom_check === "strict";
  const bomStrictNote = bomStrict ? "<div id='bom-strict-note'>This organization refuses a production release while a part has no production release or is not in the PDM.</div>" : "";
  const bomWarn = !bomList.length ? "" : "<div class='modal-note' style='margin-bottom:10px;color:var(--warn)'>" +
    "Warnings about the parts of this version:<ul>" + bomList.map(w => "<li>" +
      esc(w.code === "unresolved_reference" ? (w.name || "A name") : (w.part_number || "A part")) + " " +
      esc(bomTexts[w.code] || "has a warning") + "</li>").join("") + "</ul>" + bomStrictNote + "</div>";
  // The required properties of the version (Settings, Release checks). A failed read shows nothing, and the release goes ahead.
  const reqProps = await api("GET", "/versions/" + head.id + "/release-properties").catch(() => null);
  const reqMissing = reqProps && Array.isArray(reqProps.missing) ? reqProps.missing : [];
  const reqFromDesign = reqProps && Array.isArray(reqProps.from_design) ? reqProps.from_design : [];
  const reqHint = reqFromDesign.length ? ", or set " + esc(reqFromDesign.join(", ")) + " in the design properties and check in the design with the agent." : ".";
  const reqStrictNote = reqMissing.length && reqProps.mode === "strict" ? "<div id='rp-strict-note'>This organization refuses a production release until each one has a value. Set the values on the item page" + reqHint + "</div>" : "";
  const reqWarn = (reqMissing.length ? "<div class='modal-note' style='margin-bottom:10px;color:var(--warn)'>" +
    "No value for these required properties: " + esc(reqMissing.join(", ")) + "." + reqStrictNote + "</div>" : "") +
    (reqProps && reqProps.kind_assumed ? "<div class='modal-note' style='margin-bottom:10px'>The PDM cannot tell if this design is a part or an assembly, " +
    "because its client did not report the designs that it uses. The rule for parts applies.</div>" : "");
  // The flat pattern of the version, when SolidCraft rebuilt it with another shape. A failed read shows nothing, and the release goes ahead.
  const outputsDoc = await api("GET", "/items/" + id + "/outputs").catch(() => null);
  const rebuiltWarn = releaseRebuiltHTML(outputsDoc && Array.isArray(outputsDoc.outputs) ? outputsDoc.outputs : [], head);
  // The documents the release also pins (issue #83): every document of the part at its head
  // version now. The server pins them in the same transaction as the revision.
  const docs = DETAIL.docs || [];
  const docsNote = docs.length ?
    "<div class='modal-note' style='margin-bottom:10px'>The release also pins " +
    docs.length + (docs.length === 1 ? " document" : " documents") + ": " +
    docs.map(x => "<span class='mono'>" + esc(x.filename || x.part_number) + "</span> v" +
      (x.head_seq == null ? "?" : x.head_seq) + (x.owned ? "" : " (shared)") +
      (x.head_version_id ? "" : " — no version yet, not pinned")).join(", ") +
    ". Later versions and moves never change this release.</div>" : "";
  const prelim = (DETAIL.revs || []).find(r => r.version_id === head.id && releaseKindOf(r) === "preliminary");
  const kindNote = (prelim ? "<br>v" + esc(head.seq) + " has preliminary release " + esc(prelim.label) +
    ". A production release of v" + esc(head.seq) + " is possible." : "") +
    "<br>A preliminary release sends v" + esc(head.seq) + " out for approval. It gets the next P label and does not mark the item released.";
  const note = unresolved + bomWarn + reqWarn + rebuiltWarn + docsNote + "<div class='modal-note' style='margin-bottom:10px'>Releases v" + head.seq + ", checked in by " +
    esc(head.author_name || "someone") + " at " + clockTime(head.committed_at) + "." +
    (lock ? "<br><span style='color:var(--warn)'>This item is " + esc(lockSummary(lock)) +
      ". If a newer version is checked in first, this release stops so you can look at it.</span>" : "") +
    "<br>Where releases need approval, the approval releases v" + head.seq +
    " with the label and note entered here. An empty label gets the next label, " +
    "and an empty note gets the approver's note." + kindNote + "</div>";
  // The label follows the release kind until the user types a label of their own.
  let filled = next.production;
  const f = await openModal("Release revision", [
    { id:"kind", label:"Release kind", type:"select", value:"production", options:[
      { value:"production", label:"Production release" }, { value:"preliminary", label:"Preliminary release" } ],
      onChange: (v, inputs) => {
        const strictNote = typeof document !== "undefined" && document.getElementById("bom-strict-note");
        if (strictNote) strictNote.style.display = v === "production" ? "" : "none";
        const reqNote = typeof document !== "undefined" && document.getElementById("rp-strict-note");
        if (reqNote) reqNote.style.display = v === "production" ? "" : "none";
        if (inputs.label.value !== filled && inputs.label.value !== "") return;
        filled = next[v] || "";
        inputs.label.value = filled;
      } },
    { id:"label", label:"Revision label", value: next.production },
    { id:"note", label:"Release note", placeholder:"optional" }
  ], { label:"Release v" + head.seq, busyLabel:"Releasing…", onSubmit: async f => {
    // A refusal (a label in use) stays in the dialog with what was typed. A newer version
    // closes it: the item page banner says why.
    const now = (await api("GET", "/items/" + id)).head_version;
    if (now && now.id !== head.id){
      DETAIL.conflict = { itemId: id, seq: now.seq, text: "Not released: v" + now.seq + " was checked in by " +
        (now.author_name || "someone") + " at " + clockTime(now.committed_at) + " after this page loaded. " +
        "Look at v" + now.seq + ", then release again." };
      return;
    }
    const r = await api("POST", "/items/" + id + "/release",
      { version_id: head.id, kind: f.kind || "production", label: f.label || null, note: f.note || null });
    const preliminary = f.kind === "preliminary";
    if (r.status === "pending_approval"){
      toast(preliminary
        ? "Sent for approval. Approval makes a preliminary release of v" + head.seq +
          (f.label ? " as revision " + f.label : " with the next P label") + "."
        : "Sent for approval. Approval releases v" + head.seq +
          (f.label ? " as revision " + f.label : " with the next revision label") + ".", "ok", 8000);
      DETAIL.tab = "overview";
    } else if (preliminary){
      toast("Preliminary release " + (r.revision ? r.revision.label : "") + " made", "ok");
      DETAIL.tab = "revisions";
    } else {
      toast("Released as revision " + (r.revision ? r.revision.label : ""), "ok");
      DETAIL.tab = "revisions";
    }
    refreshApprovalsBadge();
  } }, note);
  // Redrawn once the dialog has closed and given focus back, so the redraw keeps that focus.
  if (f && CUR_RELOAD) CUR_RELOAD();
}
// The values a release snapshot holds, as a small table: part number, description, then each property.
function snapshotTable(s){
  const val = v => v === null || v === undefined ? "" : typeof v === "object" ? JSON.stringify(v) : String(v);
  const rows = [
    "<tr><td class='muted'>Part number</td><td><span class='mono'>" + esc(s.part_number) + "</span></td></tr>",
    "<tr><td class='muted'>Description</td><td>" + esc(s.description) + "</td></tr>"
  ].concat((s.properties || []).map(p =>
    "<tr><td class='mono muted'>" + esc(p.key) + "</td><td>" + esc(val(p.value)) + "</td></tr>"));
  return "<table class='snapshot'><tbody>" + rows.join("") + "</tbody></table>";
}

// The Values cell of a revision: the values it released, or "not recorded" for a release made
// before releases kept them.
function revisionValuesCell(r){
  if (!r || r.snapshot == null) return "<span class='dim'>not recorded</span>";
  return "<details><summary>Show values</summary>" + snapshotTable(r.snapshot) + "</details>";
}
// The Documents cell of a revision: the documents the release pinned (issue #83) — every
// document of the part at its exact version. Releases made before part documents pin none.
function revisionDocumentsCell(r){
  const ds = (r && r.documents) || [];
  if (!ds.length) return "<span class='dim'>—</span>";
  return "<details><summary>" + ds.length + " pinned</summary><table class='snapshot'><tbody>" +
    ds.map(x => "<tr><td class='muted'>" + esc(x.role || "document") + "</td>" +
      "<td><span class='mono'>" + esc(x.part_number) + "</span>" +
      (x.shared ? " <span class='dim'>shared</span>" : "") + "</td>" +
      "<td>" + esc(x.filename || "") + " <span class='dim'>v" + esc(x.seq) + "</span></td></tr>").join("") +
    "</tbody></table></details>";
}

// The Drawings cell of a release (pure, so the UI tests can call it): the fixed PDFs the release
// made, or the state of the job that makes them. `revId` is the release that "Make PDFs" sends.
function revisionDrawingsCell(d, isAdmin, revId){
  const state = d && d.state;
  const pdfs = ((d && d.drawings) || []).map(x => "<button class='small' data-release-pdf='" + esc(x.url) + "' data-release-pdf-name='" + esc(x.name) +
    "' title='" + esc(bytes(x.size_bytes)) + "'>" +
    "PDF: " + esc(x.name) + "</button>");
  const make = isAdmin && (state === "none" || state === "failed") ?
    "<button class='small' data-release-make-pdfs='" + esc(revId || "") + "'>Make PDFs</button>" : "";
  let text = "";
  if (state === "pending") text = "<span class='dim'>Making PDFs…</span>";
  else if (state === "failed") text = "<span class='dim' title='" + esc(d.error || "") + "'>PDFs failed</span>";
  else if (!pdfs.length) text = "<span class='dim'>—</span>";
  return [pdfs.join(" "), text, make].filter(Boolean).join(" ");
}

// The ERP sync cell of a release (issue #156 part 3, pure so the UI tests can call it): the sync
// status of the release in each system, or a dash when none was recorded. `d` is the answer of
// GET /releases/{id}/sync.
function revisionSyncCell(d){
  const rows = (d && d.sync) || [];
  if (!rows.length) return "<span class='dim'>—</span>";
  return rows.map(r => {
    const cls = r.status === "synced" ? "released" : r.status === "failed" ? "failed" : "draft";
    const title = r.status === "synced" ? (r.erp_reference || "") : r.status === "failed" ? (r.reason || "") : "";
    return "<span class='state " + cls + "'" + (title ? " title='" + esc(title) + "'" : "") + ">" +
      esc(r.system) + ": " + esc(r.status) + "</span>";
  }).join(" ");
}

// The Release kind cell: Production, or Preliminary for a release that was sent out for approval.
function revisionKindCell(r){
  return releaseKindOf(r) === "preliminary" ? "<span class='state draft'>Preliminary</span>" : "Production";
}
// A preliminary release can become the production release of the same version, unless that version
// already has a production release. Only editors release, and not on an archived item.
function canPromote(r, revs){
  if (releaseKindOf(r) !== "preliminary") return false;
  const list = revs || [];
  const vs = (DETAIL.data && DETAIL.data.versions) || [];
  const seqOf = id => { const v = vs.find(x => x.id === id); return v ? v.seq : 0; };
  if (list.some(x => x.version_id === r.version_id && releaseKindOf(x) === "production")) return false;
  // The server refuses a promotion while a production release sits on a newer version.
  const mine = seqOf(r.version_id);
  if (list.some(x => releaseKindOf(x) === "production" && seqOf(x.version_id) > mine)) return false;
  if (!isRole("editor")) return false;
  return !(DETAIL.data && DETAIL.data.item && DETAIL.data.item.archived_at);
}
// Releases the version of a preliminary release as a production release. It can be an older version:
// the version that went out for approval is the version that is released.
async function promoteRevision(r){
  if (promoteRevision.busy) return;
  promoteRevision.busy = true;
  try {
    const id = DETAIL.id;
    const head = DETAIL.data.head_version;
    const vv = (DETAIL.data.versions || []).find(v => v.id === r.version_id);
    const seq = vv ? vv.seq : "";
    let next = "";
    try { next = (await api("GET", "/items/" + id + "/revisions/next")).label || ""; }
    catch(e){}   // an empty label still gets the next label from the server
    let note = "<div class='modal-note'>Releases v" + esc(seq) + ", the version of preliminary release " + esc(r.label) + ", as a production release.";
    if (head && head.id !== r.version_id) note += "<br>v" + esc(head.seq) + " is newer. This release does not include it.";
    note += "<br>The release keeps the part number, description and properties that the item has now.";
    note += "<br>Where releases need approval, the approval releases v" + esc(seq) + " with the label and note entered here.</div>";
    const f = await openModal("Release " + r.label + " as production", [
      { id:"label", label:"Revision label", value: next },
      { id:"note", label:"Release note", placeholder:"optional" }
    ], { label: "Release v" + seq, busyLabel: "Releasing…", onSubmit: async f => {
      const res = await api("POST", "/items/" + id + "/release",
        { version_id: r.version_id, kind: "production", label: f.label || null, note: f.note || null });
      if (res.status === "pending_approval"){
        toast("Sent for approval. Approval releases v" + seq + " as a production release.", "ok", 8000);
      } else {
        toast("Released as revision " + (res.revision ? res.revision.label : ""), "ok");
      }
      DETAIL.tab = "revisions";
      refreshApprovalsBadge();
    } }, note);
    if (f && CUR_RELOAD) CUR_RELOAD();
  } finally { promoteRevision.busy = false; }
}

function tabRevisions(box){
  const revs = DETAIL.revs, vs = DETAIL.data.versions || [];
  const byId = {}; vs.forEach(v => byId[v.id] = v);
  box.innerHTML = revs.length ?
    "<table><thead><tr><th>Revision</th><th>Release kind</th><th>Scheme</th><th>Version</th><th>Type</th><th>Released by</th><th>When</th><th>Release note</th><th>Values</th><th>Documents</th><th>BOM</th><th>Drawings</th><th>ERP sync</th><th>File</th></tr></thead><tbody>" +
    revs.map(r => {
      const vv = byId[r.version_id];
      return "<tr>" +
      "<td><span class='rev'>" + esc(r.label) + "</span></td>" +
      "<td>" + revisionKindCell(r) + "</td>" +
      "<td class='muted'>" + esc(r.scheme || "") + "</td>" +
      "<td>" + (vv ? "v" + vv.seq : "—") + "</td>" +
      "<td>" + (vv ? kindBadge(vv.mime_type, vv.native_format || sourceFilename(vv, DETAIL.data)) : "—") + "</td>" +
      "<td class='muted'>" + esc((UMAP[r.released_by] && (UMAP[r.released_by].display_name || UMAP[r.released_by].email)) || "—") + "</td>" +
      "<td class='muted' title='" + fmtDate(r.released_at) + "'>" + fmtTime(r.released_at) + "</td>" +
      "<td class='muted'>" + esc(r.release_note || "") + "</td>" +
      "<td>" + revisionValuesCell(r) + "</td>" +
      "<td>" + revisionDocumentsCell(r) + "</td>" +
      "<td>" + (r.bom_recorded_at ? "<button class='small' data-revision-bom='" + esc(r.id) + "'>View BOM</button>" : "—") + "</td>" +
      "<td><span data-revision-drawings='" + esc(r.id) + "' class='muted'>…</span></td>" +
      "<td><span data-revision-sync='" + esc(r.id) + "' class='muted'>…</span></td>" +
      "<td>" + (canPromote(r, revs) ? "<button class='small' data-revision-promote='" + esc(r.id) + "'>Release as production</button> " : "") +
      (vv ? "<button class='small' data-revision-download='" + esc(r.id) + "'>Download</button>" : "") + "</td></tr>";
    }).join("") +
    "</tbody></table>" +
    "<div class='dim' style='font-size:var(--fs-sm);margin-top:8px'>A revision is a label that a release puts on one version. " +
    "It never changes, and a release never overwrites a version. Each release keeps the part number, description and properties that it released, " +
    "and pins the exact version of every document of the part. " +
    "A preliminary release sends a version out for approval. It does not mark the item released. " +
    "When the organization makes release PDFs, each release gets a fixed PDF of each drawing, " +
    "with the release label, kind, date and approver in its title block.</div>" + bomCompareFormHTML(revs) :
    "<div class='empty'>No revisions yet. Use “Release revision” in the header to release the current version " +
    "using your organization’s revision scheme.</div>";
  // The Drawings cell of each release: one GET per release, and only that cell changes. The cell
  // follows its job while the state is pending. One click handler on the cell covers its buttons.
  // An older server answers 404 for the route, so the cell then shows a dash, with no toast.
  const isAdmin = isRole("admin");
  const clean = s => String(s || "").replace(/[/\\:]/g, "_");
  const readDrawings = id => api("GET", "/releases/" + encodeURIComponent(id) + "/drawings");
  const fillDrawings = (cell, d) => {
    const id = cell.dataset.revisionDrawings;
    const revision = revs.find(r => r.id === id);
    const makePdfs = async () => {
      const prev = cell.innerHTML;
      cell.innerHTML = "<span class='dim'>Making PDFs…</span>";
      try { await api("POST", "/releases/" + encodeURIComponent(id) + "/drawings"); }
      catch(e){
        // 409: a job of this release is already queued or running, so follow that job.
        if (e.status !== 409){ cell.innerHTML = prev; toast("PDFs not made: " + e.message, "err"); return; }
      }
      followDrawings(cell, id);
    };
    cell.innerHTML = revisionDrawingsCell(d, isAdmin, id);
    cell.onclick = event => {
      const pdf = event.target.closest("[data-release-pdf]");
      if (pdf){
        const name = [DETAIL.data.item.part_number || "release", revision ? revision.label : "", pdf.dataset.releasePdfName]
          .map(clean).filter(Boolean).join("-") + ".pdf";
        return downloadDesign(pdf.dataset.releasePdf, name);
      }
      if (event.target.closest("[data-release-make-pdfs]")) return makePdfs();
    };
    if (d && d.state === "pending") followDrawings(cell, id);
  };
  // Reads the state again while the cell is shown: every 2 seconds for the first 2 minutes, then
  // every 10 seconds, until the job ends. One cell runs one loop.
  const followDrawings = async (cell, id) => {
    if (cell.dataset.following) return;
    cell.dataset.following = "1";
    try {
      for (let i = 0; ; i++){
        await new Promise(res => setTimeout(res, i < 60 ? 2000 : 10000));
        if (!cell.isConnected) return;
        const now = await readDrawings(id).catch(() => null);
        if (now && now.state !== "pending"){ fillDrawings(cell, now); return; }
      }
    } finally { delete cell.dataset.following; }
  };
  box.querySelectorAll("[data-revision-drawings]").forEach(cell => {
    readDrawings(cell.dataset.revisionDrawings)
      .then(d => fillDrawings(cell, d))
      // A failed read shows a dash, and an admin still gets "Make PDFs", which never replaces a PDF.
      .catch(() => fillDrawings(cell, { state: "none", drawings: [] }));
  });
  // The ERP sync cell of each release (issue #156 part 3): one GET per release, and only that
  // cell changes. An older server answers 404 for the route, so the cell then shows a dash.
  box.querySelectorAll("[data-revision-sync]").forEach(cell => {
    api("GET", "/releases/" + encodeURIComponent(cell.dataset.revisionSync) + "/sync")
      .then(d => { cell.innerHTML = revisionSyncCell(d); })
      .catch(() => { cell.innerHTML = revisionSyncCell(null); });
  });
  box.querySelectorAll("[data-revision-download]").forEach(button => button.addEventListener("click", () => {
    const revision = revs.find(r => r.id === button.dataset.revisionDownload);
    if (!revision) return;
    const version = byId[revision.version_id];
    // Browsers normalize dot segments in URLs. Older releases can have those labels.
    const path = revision.label === "." || revision.label === ".."
      ? "/versions/" + version.id + "/blob"
      : "/items/" + DETAIL.id + "/revisions/" + encodeURIComponent(revision.label) + "/blob";
    return downloadDesign(path, sourceFilename(version, DETAIL.data) || DETAIL.data.item.part_number);
  }));
  box.querySelectorAll("[data-revision-promote]").forEach(button => button.addEventListener("click", () => {
    const revision = revs.find(r => r.id === button.dataset.revisionPromote);
    if (revision) return promoteRevision(revision);
  }));
  box.querySelectorAll("[data-revision-bom]").forEach(button => button.addEventListener("click", () => {
    return showRevisionBom(box, button.dataset.revisionBom);
  }));
  box.querySelectorAll("[data-bom-compare]").forEach(button => button.addEventListener("click", () => compareReleaseBoms(box)));
}

// ── BOM of a release (issue #220) ──
// The BOM that a release wrote: the lines of each reference, frozen at the release. The lower
// levels are not stored. The server computes them from the pinned references of each child.

// One warning as one line of plain text. Only the part number or the name, then what is wrong.
function bomWarningText(w){
  const texts = {
    unresolved_reference: "is not in the PDM",
    child_obsolete: "is obsolete",
    child_unreleased: "has no release",
    child_preliminary: "has only a preliminary release",
    phantom_bodies_unknown: "is a phantom, and the PDM cannot tell if it has bodies of its own"
  };
  const what = w.code === "unresolved_reference" ? (w.name || "A name") : (w.part_number || "A part");
  return esc(what) + " " + esc(texts[w.code] || "has a warning");
}

// The BOM type of one line, escaped. A line with no type is Normal, as before. An unknown word shows as it is.
function bomTypeText(l){
  const words = { normal: "Normal", phantom: "Phantom", reference: "Reference", purchased: "Purchased", inseparable: "Inseparable" };
  const t = l && l.bom_type ? String(l.bom_type) : "normal";
  return esc(Object.prototype.hasOwnProperty.call(words, t) ? words[t] : t);
}

// The lines that the BOM does not count: a reference, and a phantom with no row of its own. The note
// says why each one is no row. `list` is `not_counted` of the answer. It gives "" when the list is empty.
function bomNotCountedHTML(list){
  if (!list || !list.length) return "";
  const rows = list.map(l => {
    const part = l.child_item_id
      ? "<a href='#/items/" + esc(l.child_item_id) + "'><span class='mono'>" + esc(l.part_number) + "</span></a>"
      : "<span class='mono'>" + esc(l.name) + "</span>";
    const note = l.bom_type === "phantom" ? "Its parts count in this BOM" : l.bom_type === "reference" ? "For reference only" : "";
    return "<tr><td>" + part + "</td><td>" + bomTypeText(l) + "</td><td>" + esc(l.occurrences) + "</td>" +
      "<td class='muted'>" + esc(note) + "</td></tr>";
  }).join("");
  return "<div style='font-weight:600;margin:12px 0 4px'>Not counted</div>" +
    "<table><thead><tr><th>Part number</th><th>BOM type</th><th>Uses</th><th>Note</th></tr></thead><tbody>" +
    rows + "</tbody></table>";
}

// The BOM box of a release: the heading, the view buttons, the counts, the warnings, then the
// parts, the drawings and the names that the PDM does not hold. `d` is the answer of
// GET /releases/{id}/bom. `view` is `flat` for the flat list, else the level view.
function bomBoxHTML(d, view){
  const h = d.release || {};
  const c = d.counts || {};
  const warnings = d.warnings || [];
  const lines = d.lines || [];
  const flat = view === "flat";
  const resolved = lines.filter(l => l.child_item_id);
  const parts = resolved.filter(l => l.kind === "model" || l.kind === "assembly");
  const drawings = resolved.filter(l => l.kind === "drawing");
  const names = lines.filter(l => !l.child_item_id);
  const bom = d.bom || null;
  const count = (n, one, many) => esc(n) + " " + (n === 1 ? one : many);
  let html = "<div style='font-weight:600;margin:16px 0 4px'>BOM of " + esc(h.part_number) +
    " revision " + esc(h.label || "") + "</div>" +
    "<div class='dim'>" + count(c.parts, "part", "parts") + ", " + count(c.drawings, "drawing", "drawings") + ", " +
    esc(c.unresolved) + " not in the PDM, " + count(c.warnings, "warning", "warnings") +
    (c.not_counted > 0 ? ", " + esc(c.not_counted) + " not counted" : "") + ".</div>" +
    (bom ? "<div class='dim'>Recorded at " + esc(fmtDate(bom.recorded_at)) + "</div>" : "") +
    bomToolbarHTML(flat ? "flat" : "level", true);
  if (warnings.length){
    html += "<ul>" + warnings.map(w => "<li>" + bomWarningText(w) + "</li>").join("") + "</ul>";
  }
  if (flat){
    html += bomFlatTable(lines);
  } else {
    html += "<table><thead><tr><th>Part number</th><th>Description</th><th>Version</th><th>Quantity</th><th>BOM type</th><th>Release</th><th>Note</th><th></th></tr></thead><tbody>" +
      bomBranchRows(parts, 0) +
      "</tbody></table>";
    if (drawings.length){
      html += "<div style='font-weight:600;margin:12px 0 4px'>Drawn sources</div>" +
        "<table><thead><tr><th>Part number</th><th>Version</th><th>Drawings</th></tr></thead><tbody>" +
        drawings.map(l => "<tr><td><a href='#/items/" + esc(l.child_item_id) + "'><span class='mono'>" + esc(l.part_number) + "</span></a></td>" +
          "<td>v" + esc(l.version) + "</td><td>" + esc(l.occurrences) + "</td></tr>").join("") +
        "</tbody></table>";
    }
    if (names.length){
      html += "<div style='font-weight:600;margin:12px 0 4px'>Not in the PDM</div>" +
        "<table><thead><tr><th>Name</th><th>Kind</th><th>Uses</th><th>BOM type</th></tr></thead><tbody>" +
        names.map(l => "<tr><td class='mono'>" + esc(l.name) + "</td><td>" + esc(l.kind) + "</td><td>" + esc(l.occurrences) +
          "</td><td>" + bomTypeText(l) + "</td></tr>").join("") +
        "</tbody></table>";
    }
  }
  html += bomNotCountedHTML(Array.isArray(d.not_counted) ? d.not_counted : []);
  if ((d.total || 0) > lines.length){
    html += "<div class='dim' style='margin-top:8px'>Showing " + esc(lines.length) + " of " + esc(d.total) + " lines.</div>";
  }
  return html;
}

// The buttons above the BOM box. The flat list and the levels switch each other. The CSV button
// is left out when the read failed.
function bomToolbarHTML(view, withCsv){
  return "<div style='margin:12px 0 8px'>" +
    (view === "flat" ? "<button class='small' data-bom-view='level'>Show levels</button>"
      : "<button class='small' data-bom-view='flat'>Show flat list</button>") +
    (withCsv ? " <button class='small' data-bom-csv='1'>Download CSV</button>" : "") +
    "</div>";
}

// One row of a part line. `depth` is 0 for a line of the release and one more for each level below.
// A line with children gets an Open button, which shows its lines under it.
function bomPartRow(l, depth){
  const notes = [];
  if (l.newer_release_label) notes.push("Newer release " + esc(l.newer_release_label));
  if (l.has_children) notes.push("Has parts");
  const open = l.has_children ? "<button class='small' data-bom-open='" + esc(l.child_version_id) + "'>Open</button>" : "";
  return "<tr data-bom-depth='" + depth + "'>" +
    "<td style='padding-left:" + (8 + depth * 20) + "px'><a href='#/items/" + esc(l.child_item_id) + "'><span class='mono'>" + esc(l.part_number) + "</span></a></td>" +
    "<td>" + esc(l.description) + "</td>" +
    "<td>v" + esc(l.version) + "</td>" +
    "<td>" + esc(l.occurrences) + "</td>" +
    "<td>" + bomTypeText(l) + "</td>" +
    "<td>" + (l.release_label ? esc(l.release_label) + " " + revisionKindCell({ kind: l.release_kind }) : "None") + "</td>" +
    "<td class='muted'>" + notes.join("<br>") + "</td>" +
    "<td>" + open + "</td></tr>";
}

// One row of a name that the PDM does not hold, below the release.
function bomNameRow(l, depth){
  return "<tr data-bom-depth='" + depth + "'>" +
    "<td style='padding-left:" + (8 + depth * 20) + "px'><span class='mono'>" + esc(l.name) + "</span></td>" +
    "<td></td><td></td><td>" + esc(l.occurrences) + "</td><td>" + bomTypeText(l) + "</td><td></td>" +
    "<td class='muted'>Not in the PDM</td><td></td></tr>";
}

// The rows of the lines below one level. A level with no lines says so.
function bomBranchRows(lines, depth){
  if (!lines.length){
    return "<tr data-bom-depth='" + depth + "'><td colspan='8' class='dim'>No parts.</td></tr>";
  }
  return lines.map(l => l.child_item_id ? bomPartRow(l, depth) : bomNameRow(l, depth)).join("");
}

// The flat list: one row for each part and each name under the release, with its quantity and level.
function bomFlatTable(lines){
  const rows = lines.map(l => {
    const named = !l.child_item_id;
    const part = named
      ? "<span class='mono'>" + esc(l.name) + "</span>"
      : "<a href='#/items/" + esc(l.child_item_id) + "'><span class='mono'>" + esc(l.part_number) + "</span></a>";
    let release = "";
    if (!named) release = l.release_label ? esc(l.release_label) + " " + revisionKindCell({ kind: l.release_kind }) : "None";
    return "<tr><td>" + part + "</td><td>" + esc(l.description) + "</td>" +
      "<td>" + (named ? "" : "v" + esc(l.version)) + "</td>" +
      "<td>" + esc(l.quantity ?? l.occurrences) + "</td>" +
      "<td>" + bomTypeText(l) + "</td>" +
      "<td>" + release + "</td>" +
      "<td>" + esc(l.level) + "</td></tr>";
  }).join("");
  return "<table><thead><tr><th>Part number</th><th>Description</th><th>Version</th><th>Quantity</th><th>BOM type</th><th>Release</th><th>Level</th></tr></thead><tbody>" +
    (rows || "<tr><td colspan='7' class='dim'>No parts.</td></tr>") + "</tbody></table>";
}

// The file name of the CSV of a release BOM. It follows the server rule: each character that is
// not an ASCII letter, a digit, `.`, `_` or `-` becomes `_`.
function bomFileName(release, flat){
  const name = (release.part_number || "") + "-" + (release.label || "") + (flat ? "-flat-bom.csv" : "-bom.csv");
  return Array.from(name, ch => /[A-Za-z0-9._-]/.test(ch) ? ch : "_").join("");
}

// Loads one view of a release BOM into `out` and shows it. A failed read keeps the view buttons
// and shows the message of the server.
async function renderReleaseBom(out, revisionId, view){
  const flat = view === "flat";
  out.dataset.release = revisionId;
  out.dataset.view = flat ? "flat" : "level";
  out.onclick = e => bomBoxClick(out, e);
  out.innerHTML = "<div class='dim' style='margin-top:12px'>Loading the BOM…</div>";
  try {
    const d = await api("GET", "/releases/" + encodeURIComponent(revisionId) + "/bom?limit=500" + (flat ? "&view=flat" : ""));
    out.dataset.csvName = bomFileName(d.release || {}, flat);
    out.innerHTML = bomBoxHTML(d, out.dataset.view);
  } catch(e){
    out.innerHTML = bomToolbarHTML(out.dataset.view, false) +
      "<div class='empty'>Could not load the BOM: " + esc(e.message) + "</div>";
  }
}

// The clicks in the BOM box: the view buttons, the CSV button and the Open buttons.
function bomBoxClick(out, e){
  const b = e.target && e.target.closest ? e.target.closest("button") : null;
  if (!b || !out.contains(b)) return;
  if (b.dataset.bomView) return renderReleaseBom(out, out.dataset.release, b.dataset.bomView);
  if (b.dataset.bomCsv) return downloadBomCsv(out);
  if (b.dataset.bomOpen) return toggleBomBranch(out, b);
}

// The CSV of the view that shows.
function downloadBomCsv(out){
  const flat = out.dataset.view === "flat";
  downloadDesign("/releases/" + encodeURIComponent(out.dataset.release) + "/bom?format=csv" + (flat ? "&view=flat" : ""),
    out.dataset.csvName || "bom.csv");
}

// Shows the lines below a part, or closes them. The rows below a part go with it when it closes.
async function toggleBomBranch(out, button){
  const row = button.closest("tr");
  const depth = Number(row.dataset.bomDepth || 0);
  if (button.dataset.bomOpened === "1"){
    let next = row.nextElementSibling;
    while (next && next.dataset.bomDepth !== undefined && Number(next.dataset.bomDepth) > depth){
      const after = next.nextElementSibling;
      next.remove();
      next = after;
    }
    button.dataset.bomOpened = "";
    button.textContent = "Open";
    return;
  }
  button.disabled = true;
  try {
    const d = await api("GET", "/releases/" + encodeURIComponent(out.dataset.release) +
      "/bom?parent=" + encodeURIComponent(button.dataset.bomOpen) + "&limit=500");
    const holder = document.createElement("tbody");
    holder.innerHTML = bomBranchRows(d.lines || [], depth + 1);
    let anchor = row;
    Array.from(holder.children).forEach(tr => { anchor.after(tr); anchor = tr; });
    button.dataset.bomOpened = "1";
    button.textContent = "Close";
  } catch(e){
    toast("Could not open the parts: " + e.message, "err");
  } finally {
    button.disabled = false;
  }
}

// Loads the BOM of a release and shows it below the revisions table. A failed read says so in the box.
async function showRevisionBom(box, revisionId){
  let out = box.querySelector("#revbom");
  if (!out){
    out = document.createElement("div");
    out.id = "revbom";
    box.appendChild(out);
  }
  return renderReleaseBom(out, revisionId, "level");
}

// The controls that compare the BOMs of two releases. They show under the table when two or more
// releases have a BOM. The older release starts first and the newer release starts last.
function bomCompareFormHTML(revs){
  const withBom = revs.filter(r => r.bom_recorded_at);
  if (withBom.length < 2) return "";
  const options = selected => withBom.map((r, i) => "<option value='" + esc(r.id) + "'" +
    (i === selected ? " selected" : "") + ">" + esc(r.label) + " " + esc(releaseKindOf(r)) + "</option>").join("");
  return "<div class='bom-compare' style='margin-top:12px'>" +
    "<div style='font-weight:600;margin-bottom:4px'>Compare BOMs</div>" +
    "<div class='row' style='align-items:center'>" +
    "<label for='bom-cmp-a'>Older release</label> <select id='bom-cmp-a'>" + options(0) + "</select> " +
    "<label for='bom-cmp-b'>Newer release</label> <select id='bom-cmp-b'>" + options(withBom.length - 1) + "</select> " +
    "<button class='small' data-bom-compare='1'>Compare</button>" +
    "</div></div>";
}

// Compares the BOMs of the two chosen releases. The result shows in the BOM box under the table.
async function compareReleaseBoms(box){
  const older = box.querySelector("#bom-cmp-a"), newer = box.querySelector("#bom-cmp-b");
  if (!older || !newer) return;
  let out = box.querySelector("#revbom");
  if (!out){
    out = document.createElement("div");
    out.id = "revbom";
    box.appendChild(out);
  }
  out.onclick = null;
  out.innerHTML = "<div class='dim' style='margin-top:12px'>Comparing the BOMs…</div>";
  try {
    const d = await api("GET", "/items/" + encodeURIComponent(DETAIL.id) + "/revisions/compare?a=" +
      encodeURIComponent(older.value) + "&b=" + encodeURIComponent(newer.value));
    out.innerHTML = bomCompareHTML(d);
  } catch(e){
    out.innerHTML = "<div class='empty'>Could not compare the BOMs: " + esc(e.message) + "</div>";
  }
}

// The BOM types of one side of a comparison, as one line such as "BOM type: 3 normal, 1 purchased".
// The five known types come first, in that order, then any other word. A side with only normal uses
// gives "". `types` maps each type to its count (`bom_types`).
function bomTypesHTML(types){
  if (!types || typeof types !== "object") return "";
  const known = ["normal", "phantom", "reference", "purchased", "inseparable"];
  const words = known.concat(Object.keys(types).filter(w => !known.includes(w)));
  const counted = words.filter(w => Number(types[w]) > 0);
  if (!counted.some(w => w !== "normal")) return "";
  return "BOM type: " + counted.map(w => esc(types[w]) + " " + esc(w)).join(", ");
}

// The result of a BOM comparison: the heading and the counts, then a table of the lines that changed,
// were added or were removed. The lines that did not change fold under a details element. A value that
// changed is bold. `d` is the answer of GET /items/{id}/revisions/compare.
function bomCompareHTML(d){
  const c = d.counts || {};
  const entries = d.entries || [];
  const a = d.a || {}, b = d.b || {};
  const statusText = { added: "Added", removed: "Removed", changed: "Changed", same: "Same" };
  const mark = (text, on) => on ? "<b>" + text + "</b>" : text;
  const versionText = list => (list || []).length
    ? (list.length > 1 ? "Versions " : "Version ") + list.map(v => "v" + esc(v)).join(", ")
    : "No version";
  const sideCell = (side, changes) => {
    if (!side) return "<span class='dim'>Not in this release</span>";
    const release = side.release_label
      ? "Release " + esc(side.release_label) + " " + revisionKindCell({ kind: side.release_kind })
      : "No release";
    const types = bomTypesHTML(side.bom_types);
    return mark("Quantity " + esc(side.quantity), changes.includes("quantity")) + "<br>" +
      mark(versionText(side.versions), changes.includes("version")) + "<br>" +
      mark(release, changes.includes("release")) +
      (types ? "<br>" + mark(types, changes.includes("bom_type")) : "");
  };
  const rowHTML = e => {
    const part = e.child_item_id
      ? "<a href='#/items/" + esc(e.child_item_id) + "'><span class='mono'>" + esc(e.part_number) + "</span></a>"
      : "<span class='mono'>" + esc(e.name) + "</span>";
    const changes = e.changes || [];
    return "<tr><td>" + part + "</td><td>" + esc(statusText[e.status] || e.status) + "</td>" +
      "<td>" + esc(changes.map(c => c === "bom_type" ? "BOM type" : c).join(", ")) + "</td>" +
      "<td>" + sideCell(e.a, changes) + "</td><td>" + sideCell(e.b, changes) + "</td></tr>";
  };
  const tableHTML = rows => "<table><thead><tr><th>Part number</th><th>Status</th><th>Change</th>" +
    "<th>Before</th><th>After</th></tr></thead><tbody>" + rows.map(rowHTML).join("") + "</tbody></table>";
  const changed = entries.filter(e => e.status !== "same");
  const same = entries.filter(e => e.status === "same");
  let html = "<div style='font-weight:600;margin:16px 0 4px'>BOM compare of " + esc(a.part_number || "") +
    " revisions " + esc(a.label || "") + " and " + esc(b.label || "") + "</div>" +
    "<div class='dim'>" + esc(c.changed || 0) + " changed, " + esc(c.added || 0) + " added, " +
    esc(c.removed || 0) + " removed, " + esc(c.same || 0) + " same.</div>";
  html += changed.length ? tableHTML(changed) : "<div class='dim' style='margin-top:8px'>No line changed.</div>";
  if (same.length){
    html += "<details style='margin-top:8px'><summary>Show the " + esc(same.length) +
      " lines that did not change</summary>" + tableHTML(same) + "</details>";
  }
  return html;
}

// The bill of materials page. It shows the newest production release of the main assembly of the
// project that the address names (`#/bom?project=<id>`).
async function viewBom(v){
  if (!PROJECTS.length) await loadCommon();
  const pid = ROUTE.pid || "";
  const proj = PMAP[pid] || null;
  v.innerHTML = "<div class='row' style='align-items:center;margin-bottom:12px'>" +
    "<label for='bom-project'>Project</label> <select id='bom-project'>" +
    "<option value=''>Choose a project</option>" +
    PROJECTS.map(p => "<option value='" + esc(p.id) + "'" + (p.id === pid ? " selected" : "") + ">" + esc(p.name) + "</option>").join("") +
    "</select></div><div id='bom-body'></div>";
  v.querySelector("#bom-project").onchange = e => {
    const id = e.target.value;
    location.hash = "#/bom" + (id ? "?project=" + encodeURIComponent(id) : "");
  };
  const body = v.querySelector("#bom-body");
  const say = text => { body.innerHTML = "<div class='dim'>" + esc(text) + "</div>"; };
  if (!proj) return say("Choose a project to see its bill of materials.");
  if (!proj.main_assembly_id) return say("This project has no main assembly. Set one in the project settings to see its BOM here.");
  const revs = (await api("GET", "/items/" + encodeURIComponent(proj.main_assembly_id) + "/revisions")).revisions || [];
  const prods = revs.filter(r => r.kind === "production");
  if (!prods.length) return say("The main assembly has no production release yet.");
  const newest = prods.reduce((a, b) => (Date.parse(b.released_at) >= Date.parse(a.released_at) ? b : a));
  await showRevisionBom(body, newest.id);
}

// ── comments / activity / permissions tabs ──
function tabComments(box){
  const cs = DETAIL.comments;
  box.innerHTML =
    "<div class='comments'>" +
    (cs.length ? cs.map(c => "<div class='comment'>" +
      "<div class='meta'><b>" + esc(c.author_name || "?") + "</b> · " + fmtTime(c.created_at) + "</div>" +
      esc(c.body) + "</div>").join("") :
      "<div class='empty'>No comments yet. Add the first comment.</div>") +
    "</div>" +
    "<div class='comment-input'>" +
      "<textarea id='comtxt' placeholder='Add a comment…'></textarea>" +
      "<button id='compost' class='primary'>Post</button>" +
    "</div>";
  // The comment appears in the list once posted; while posting the button is busy, and on a failure
  // the typed text stays.
  $("compost").onclick = async () => {
    const ta = $("comtxt"), b = $("compost");
    if (b.disabled) return;
    const t = ta.value.trim();
    if (!t){ ta.value = ""; ta.required = true; ta.reportValidity(); return; }
    b.disabled = true; b.textContent = "Posting…";
    try {
      await api("POST", "/items/" + DETAIL.id + "/comments", { body: t });
      if (CUR_RELOAD) CUR_RELOAD();
      else { ta.value = ""; b.disabled = false; b.textContent = "Post"; }
    } catch(e){
      b.disabled = false; b.textContent = "Post";
      toast("Could not post the comment: " + e.message, "err");
    }
  };
  $("comtxt").addEventListener("keydown", e => {
    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") $("compost").click();
  });
}
async function tabActivity(box){
  const d = await api("GET", "/audit?item=" + DETAIL.id + "&limit=50").catch(() => ({ events: [] }));
  const evs = d.events || [];
  box.innerHTML = evs.length ?
    "<table style='max-width:860px'><thead><tr><th>When</th><th>Actor</th><th>Action</th><th>Detail</th></tr></thead><tbody>" +
    evs.map(ev => "<tr>" +
      "<td class='muted' title='" + fmtDate(ev.at) + "'>" + fmtTime(ev.at) + "</td>" +
      "<td class='muted'>" + esc(actorName(ev)) + "</td>" +
      "<td>" + capFirst(eventSentence(ev,
        ev.object_type === "item" || /^approval/.test(ev.object_type || "") ? "this item" : undefined)) + "</td>" +
      "<td class='dim'>" + detailText(formatDetail(ev)) + "</td></tr>").join("") +
    "</tbody></table>" :
    "<div class='empty'>No activity recorded for this item yet.</div>";
}
function tabPermissions(box){
  // Items have no permissions of their own: access follows the user's role in
  // the organisation. Show who holds the item and what this user may do.
  const it = DETAIL.data.item, lock = DETAIL.data.lock;
  const role = ME && ME.user ? ME.user.role : null;
  const allows = { viewer:"browse, preview and download items",
    editor:"browse and download items, check them out and in, comment and release",
    admin:"do everything an editor can, and manage users, tokens and settings" };
  box.innerHTML =
    "<div class='card' style='max-width:640px'>" +
      "<div class='dmeta' style='margin:0'>" +
        "<div><span class='k'>Owner</span> " + esc(it.owner_name || "—") + "</div>" +
        "<div><span class='k'>Checked out</span> " +
          (lock ? esc(lockName(lock)) + (lock.workstation ? " on " + esc(lock.workstation) : "") : "no") + "</div>" +
        "<div><span class='k'>Your role</span> " + esc(role || "none (API token)") + "</div>" +
      "</div>" +
      (role ? "<p>As " + esc(role) + " you can " + esc(allows[role] || allows.viewer) + ".</p>" : "") +
      "<p class='dim'>Access to items follows the role of each user in the organization. An item has no permissions of its own.</p>" +
    "</div>";
}

// Full view renders replace controls, previews and scroll state. Keep timer-
// driven renders opt-in; explicit refresh and updates after an action still work.
function refreshModeLabel(){
  if (LIVE.state === "live") return AUTO_REFRESH ? "Live: lists update as things change"
    : "Live: a bar offers Refresh when something changes";
  if (LIVE.state === "signedout") return "Live updates paused: sign in again to resume";
  return AUTO_REFRESH ? "Auto-refresh every " + POLL_MS / 1000 + "s" : "Manual refresh";
}
// Whether a timer or a live update may rebuild the view now. Editing pages, and anything the user
// is in the middle of (a dialog or menu, a focused field, selected rows, the nest panel or an
// expanded nest), are left alone: a field may hold a draft after it loses focus.
function canRerender(){
  if (!ME || document.hidden || AUTH_BUSY) return false;
  if (LIVE_EDIT_PAGES.includes(ROUTE.name)) return false;
  if (document.querySelector(".modal-backdrop, dialog[open], .ctxmenu:not(.hidden), .kebabmenu:not(.hidden)")) return false;
  const ae = document.activeElement;
  if (ae && ae !== document.body &&
    (ae.isContentEditable || ["INPUT", "TEXTAREA", "SELECT", "IFRAME"].includes(ae.tagName))) return false;
  if (document.querySelector("#view .bulkbar")) return false;
  if (ROUTE.name === "laser-nests" && (NC.active ||
    [...document.querySelectorAll("#view .ln-detail")].some(b => b.dataset.loaded === "1" && b.style.display !== "none")))
    return false;
  return true;
}
function startPolling(){
  // Opted-in list views refresh on a timer while live updates are not connected, and always on
  // pages that live updates do not cover. Not while signed out: that waits for the user.
  setInterval(() => {
    if (!AUTO_REFRESH || LIVE.state === "signedout" || !canRerender()) return;
    if (LIVE.state === "live" && LIVE_ROUTES.includes(ROUTE.name)) return;
    if (CUR_RELOAD) Promise.resolve(CUR_RELOAD()).catch(() => {});
    refreshApprovalsBadge();
  }, POLL_MS);
  // A web editor makes no PDM requests while someone models in it, so an open editor in a
  // visible tab counts as use: the sign-in doesn't idle out (its lifetime still applies).
  // A raw fetch, so an ended sign-in never reloads the page under the editor.
  setInterval(() => {
    if (!ME || !TOKEN || document.hidden || !document.querySelector("dialog.web-editor[open]")) return;
    fetch("/me", { headers: { "Authorization": "Bearer " + TOKEN } }).catch(() => {});
  }, 30000);
}

// ── live updates ────────────────────────────────────────────────────────
// GET /events/stream pushes a short hint whenever something is recorded in the organization's
// activity log, including background jobs. It is read with fetch() so the sign-in's bearer header
// goes along (an EventSource cannot send it). With Auto-refresh on, list views refresh when a hint
// concerns them; otherwise, and on editing pages or while the user is busy (canRerender), a bar
// says who changed what and offers Refresh. A dropped stream reconnects with a growing pause and
// catches up from the last audit id it saw; meanwhile Auto-refresh falls back to the timer.
const LIVE_FIRST_MS = 15000;   // no first event by then: a proxy is holding the stream back
const LIVE_STALL_MS = 60000;   // silence longer than two heartbeats: the connection is gone
const LIVE_BATCH_MS = 500;     // one check-in brings several hints; refresh once
const LIVE_HIDDEN_MS = 30000;
const LIVE_GAP_MS = 3000;      // at most one live refresh this often, never two at once
const LIVE_EDIT_PAGES = ["detail", "settings", "admin", "tool", "menu"];
// Pages whose changes are in the activity log (liveConcerns); the rest keep the timed refresh.
const LIVE_ROUTES = ["detail", "admin", "jobs", "laser-nests", "approvals", "activity", "dashboard",
  "projects", "explorer", "items", "search", "mfg"];
const LIVE = { state:"off", ctl:null, lastId:null, backoff:0, retryTimer:null, hideTimer:null,
  authTimer:null, pending:[], batchTimer:null, deferTimer:null, barRoute:null, barTimer:null,
  refreshing:false, lastRefresh:0, refreshTimer:null, news:null };

// Server-Sent Events framing: complete events ("\n\n"-terminated) out of `buf`, and the rest.
// Comment lines (the heartbeat) carry no event.
function sseParse(buf){
  buf = buf.replace(/\r\n/g, "\n");
  const events = [];
  let i;
  while ((i = buf.indexOf("\n\n")) >= 0){
    const block = buf.slice(0, i); buf = buf.slice(i + 2);
    const ev = { event:"message", data:"", id:null }, data = [];
    let any = false;
    for (const line of block.split("\n")){
      if (!line || line[0] === ":") continue;
      const c = line.indexOf(":");
      const field = c < 0 ? line : line.slice(0, c);
      let value = c < 0 ? "" : line.slice(c + 1);
      if (value[0] === " ") value = value.slice(1);
      if (field === "event") ev.event = value;
      else if (field === "data") data.push(value);
      else if (field === "id") ev.id = value;
      else continue;
      any = true;
    }
    if (any){ ev.data = data.join("\n"); events.push(ev); }
  }
  return { events, rest: buf };
}
function liveJson(s){ try { return JSON.parse(s); } catch(e){ return null; } }
function liveStatus(){ const el = $("refreshstatus"); if (el) el.textContent = refreshModeLabel(); }

async function liveConnect(){
  liveStop();
  clearInterval(LIVE.authTimer);
  if (!ME || !TOKEN || document.hidden) return;
  const ctl = new AbortController(), token = TOKEN;
  LIVE.ctl = ctl; LIVE.state = "connecting";
  let ready = false, heard = Date.now();
  const watchdog = setInterval(() => {
    const quiet = Date.now() - heard;
    if ((!ready && quiet > LIVE_FIRST_MS) || quiet > LIVE_STALL_MS) ctl.abort();
  }, 2000);
  try {
    const url = "/events/stream" + (LIVE.lastId != null ? "?since=" + encodeURIComponent(LIVE.lastId) : "");
    const r = await fetch(url, { headers: { "Authorization": "Bearer " + token, "Accept": "text/event-stream" },
      cache: "no-store", signal: ctl.signal });
    if (r.status === 401) return liveSignedOut(ctl, token);
    if (!r.ok || !r.body) throw new Error("HTTP " + r.status);
    const reader = r.body.getReader(), dec = new TextDecoder();
    let buf = "";
    for (;;){
      const { value, done } = await reader.read();
      if (done) break;
      heard = Date.now();
      const p = sseParse(buf + dec.decode(value, { stream:true }));
      buf = p.rest;
      for (const ev of p.events){
        const d = liveJson(ev.data) || {};
        if (ev.event === "change") liveQueue(d);
        else if (ev.event === "reset") liveQueue({ object_type:"*" });
        else if (ev.event === "ready"){
          ready = true; LIVE.backoff = 0; LIVE.state = "live"; liveStatus();
          LIVE.lastId = Math.max(LIVE.lastId || 0, Number(d.last_id) || 0);
        } else if (ev.event === "resync"){
          // Hints were dropped on the way: reconnect at once and catch up from lastId.
          LIVE.ctl = null; ctl.abort(); setTimeout(liveConnect, 0); return;
        } else if (ev.event === "expired") return liveSignedOut(ctl, token);
      }
    }
  } catch(e){ /* aborted, or the network went away */ }
  finally { clearInterval(watchdog); }
  if (LIVE.ctl === ctl) liveRetry();
}
// Stop this tab's stream (hidden tab, or a new connection replacing it). A paused stream keeps
// watching for a new sign-in.
function liveStop(){
  clearTimeout(LIVE.retryTimer);
  const c = LIVE.ctl; LIVE.ctl = null;
  if (c) c.abort();
  if (LIVE.state !== "signedout"){ LIVE.state = "off"; liveStatus(); }
}
function liveRetry(){
  LIVE.ctl = null; LIVE.state = "down"; liveStatus();
  const wait = Math.min(60000, 2000 * 2 ** LIVE.backoff) * (0.75 + Math.random() / 2);
  LIVE.backoff = Math.min(LIVE.backoff + 1, 5);
  clearTimeout(LIVE.retryTimer);
  LIVE.retryTimer = setTimeout(liveConnect, wait);
}
// The sign-in behind the stream ended. Nothing is asked here: the next request the user makes
// meets the usual in-place sign-in, and once a new sign-in is in place the stream resumes.
function liveSignedOut(ctl, token){
  if (LIVE.ctl === ctl) LIVE.ctl = null;
  ctl.abort();
  // Already signed in again (a request met the sign-in dialog first): carry on with the new one.
  if (TOKEN && TOKEN !== token){ LIVE.state = "off"; setTimeout(liveConnect, 0); return; }
  LIVE.state = "signedout"; liveStatus();
  // A message with a Sign in button, not the sign-in dialog: the user may not be at the desk. None
  // while the sign-in dialog is already open.
  if (ME && ME.user && !REAUTH) signedOutNotice();
  clearInterval(LIVE.authTimer);
  LIVE.authTimer = setInterval(() => {
    if (!TOKEN || TOKEN === token) return;
    clearInterval(LIVE.authTimer); LIVE.state = "off"; liveConnect();
  }, 2000);
}

function liveQueue(h){
  if (h.audit_id != null) LIVE.lastId = Math.max(LIVE.lastId || 0, Number(h.audit_id) || 0);
  LIVE.pending.push(h);
  if (!LIVE.batchTimer) LIVE.batchTimer = setTimeout(liveFlush, LIVE_BATCH_MS);
}
// Does this hint change what the current page shows? ("*": not known, so yes.)
function liveConcerns(h){
  const t = h.object_type || "", a = h.action || "";
  if (t === "*") return true;
  if (/^user\.(login|token_created|password_changed)$/.test(a)) return false;
  switch (ROUTE.name){
    case "detail": {
      const id = DETAIL.id, vs = (DETAIL.data && DETAIL.data.versions) || [];
      return !!id && (h.object_id === id || h.item_id === id ||
        (t === "version" && vs.some(v => v.id === h.object_id)));
    }
    case "admin": return t === "user";
    case "jobs": return t === "job";
    case "laser-nests": return t === "laser_nest" || (t === "job" && !!h.nest_id);
    case "approvals": return t === "approval_request" || /^item\.(release|lifecycle)/.test(a);
    case "activity": return t !== "job";
    case "dashboard": return true;
    case "projects": case "explorer": case "items": case "search": case "mfg":
      return ["item", "project", "folder", "version"].includes(t) ||
        (t === "job" && a !== "job.started" && !!h.item_id);
    default: return false;   // settings, tools, machines…: nothing there is recorded yet
  }
}
function liveFlush(){
  LIVE.batchTimer = null;
  const hints = LIVE.pending; LIVE.pending = [];
  if (!ME) return;
  // A handoff request (issue #189): the hint does not name the holder, so the item's open
  // requests are read to find out whether this user is the one asked.
  for (const h of hints){
    if (h.action === "item.handoff_requested" && h.item_id) notifyHandoff(h.item_id);
  }
  if (AUTO_REFRESH && hints.some(h => h.object_type === "*" || h.object_type === "approval_request" ||
    /^item\.(release|lifecycle)/.test(h.action || ""))) refreshApprovalsBadge();
  if (hints.some(h => h.object_type === "job" || h.object_type === "*")) refreshTasks();
  const mine = hints.filter(liveConcerns);
  if (!mine.length) return;
  // Any change refreshes an opted-in list, the user's own too: a desktop client or agent acting as
  // them changes it from elsewhere (the gap keeps an action's own refresh from doubling up).
  if (AUTO_REFRESH && canRerender()) return liveRefresh();
  // The bar is for other people's changes: the user's own are on the page they made them on. A
  // job starting is news only where jobs are listed.
  const news = mine.filter(h => !(h.actor_id && h.actor_id === myId()) &&
    (h.action !== "job.started" || ROUTE.name === "jobs" || ROUTE.name === "dashboard"));
  if (!news.length) return;
  LIVE.news = news[news.length - 1];
  liveBar(LIVE.news);
  // A list view that was busy refreshes by itself once the user is done.
  if (AUTO_REFRESH && !LIVE_EDIT_PAGES.includes(ROUTE.name)) liveDefer(ROUTE);
}
// Refresh the list now, or once the last refresh is LIVE_GAP_MS old and finished, so a burst of
// changes (an import, a run of jobs) costs one refresh every few seconds, not two a second.
function liveRefresh(){
  liveBarHide();
  clearTimeout(LIVE.refreshTimer); LIVE.refreshTimer = null;
  const wait = LIVE.lastRefresh + LIVE_GAP_MS - Date.now();
  if (LIVE.refreshing || wait > 0){
    const route = ROUTE;
    LIVE.refreshTimer = setTimeout(() => {
      LIVE.refreshTimer = null;
      if (ROUTE !== route) return;   // navigated: that view loaded fresh
      if (canRerender()) liveRefresh();
      else { liveBar(LIVE.news || {}); liveDefer(route); }
    }, Math.max(wait, 250));
    return;
  }
  if (!CUR_RELOAD) return;
  LIVE.refreshing = true; LIVE.lastRefresh = Date.now();
  Promise.resolve().then(CUR_RELOAD).catch(() => {}).finally(() => { LIVE.refreshing = false; });
}
function liveDefer(route){
  clearInterval(LIVE.deferTimer);
  LIVE.deferTimer = setInterval(() => {
    if (ROUTE !== route || !LIVE.barRoute){ clearInterval(LIVE.deferTimer); return; }
    if (canRerender()){ clearInterval(LIVE.deferTimer); liveRefresh(); }
  }, 1000);
}
function liveWho(h){
  if (h.object_type === "*") return "Updated while this page was not connected";
  if (h.actor_id){
    const u = UMAP[h.actor_id];
    return "Updated by " + (u ? (u.display_name || u.email) : "another user");
  }
  if (h.object_type === "job")
    return h.action === "job.failed" ? "A background job failed" :
      h.action === "job.cancelled" ? "A background job ended" :
      h.action === "job.started" ? "A background job started" : "A background job finished";
  return "Updated";
}
// The bar sits in a polite live region that is always on the page, so screen readers announce
// it; it never takes focus, and it goes away on navigation.
function liveBar(h){
  const region = $("livebar");
  if (!region) return;
  region.style.top = ($("topbar") ? $("topbar").offsetHeight : 0) + "px";
  let bar = region.querySelector(".livebar");
  if (!bar){
    bar = document.createElement("div"); bar.className = "livebar";
    const msg = document.createElement("span"); msg.className = "livemsg";
    const again = document.createElement("button"); again.type = "button"; again.className = "small";
    again.textContent = "Refresh";
    again.onclick = () => { liveBarHide(); if (CUR_RELOAD) CUR_RELOAD(); else render(true); };
    const x = document.createElement("button"); x.type = "button"; x.className = "small";
    x.textContent = "Dismiss"; x.onclick = liveBarHide;
    bar.append(msg, again, x);
    region.appendChild(bar);
  }
  // Rewritten only when it says something new, so a screen reader is not told the same twice.
  const msg = bar.querySelector(".livemsg"), text = liveWho(h) + ".";
  if (msg.textContent !== text) msg.textContent = text;
  LIVE.barRoute = ROUTE;
  clearInterval(LIVE.barTimer);
  LIVE.barTimer = setInterval(() => { if (ROUTE !== LIVE.barRoute) liveBarHide(); }, 500);
}
function liveBarHide(){
  clearInterval(LIVE.barTimer); clearInterval(LIVE.deferTimer);
  LIVE.barRoute = null;
  const region = $("livebar");
  if (!region) return;
  // Pressed from the keyboard: keep focus on the page (the view's heading), not lost to <body>.
  const hadFocus = region.contains(document.activeElement);
  region.textContent = "";
  const v = $("view"), h = hadFocus && v ? v.querySelector("h2, h3") || v : null;
  if (h){ if (!h.hasAttribute("tabindex")) h.tabIndex = -1; h.focus({ preventScroll:true }); }
}

// ── init ────────────────────────────────────────────────────────────────
(function init(){
  // The company sign-in fragment and the password link are read first, so the router sees a clean
  // address.
  const sso = takeSsoFragment();
  // The mail connect fragment is read and cleared next. The SSO take leaves a #mailconnect address alone.
  const mailFrag = takeMailFragment();
  const linkToken = takePasswordLinkToken();
  applyTheme(currentTheme());
  $("themebtn").onclick = () => {
    const i = THEMES.findIndex(t => t.id === currentTheme());
    applyTheme(THEMES[(i + 1) % THEMES.length].id);
  };
  // Nav entries are real links (#/name): a plain click starts the section fresh,
  // Ctrl/Cmd/Shift-click or middle-click opens it in a new tab or window.
  document.querySelectorAll(".sb-link, .bb-link").forEach(a =>
    a.addEventListener("click", e => {
      if (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
      if ($("sidebar").classList.contains("open")) setNavDrawer(false, document, false);
      go(a.dataset.nav);
    }));
  $("skiplink").addEventListener("click", skipToContent);
  window.addEventListener("popstate", onHashNav);
  window.addEventListener("hashchange", () => {
    const t = takePasswordLinkToken();
    if (t) passwordLinkPage(t);
  });
  window.addEventListener("hashchange", onHashNav);
  let kbdQueued = false;
  new MutationObserver(recs => {
    // Thumbnails arrive one by one and change nothing focusable: skip them.
    if (kbdQueued || recs.every(r => r.target.closest && r.target.closest("[data-thumb]"))) return;
    kbdQueued = true;
    requestAnimationFrame(() => { kbdQueued = false; kbdUpgrade($("view")); });
  }).observe($("view"), { childList:true, subtree:true, attributes:true, attributeFilter:["class"] });
  $("view").addEventListener("keydown", kbdKeys);
  const dens = localStorage.getItem("pdm_density");
  if (dens === "compact") document.documentElement.classList.add("dense");
  const densityBtn = $("densitybtn");
  if (densityBtn){
    densityBtn.textContent = dens === "compact" ? "Compact" : "Comfortable";
    densityBtn.onclick = () => {
      const on = document.documentElement.classList.toggle("dense");
      localStorage.setItem("pdm_density", on ? "compact" : "comfortable");
      densityBtn.textContent = on ? "Compact" : "Comfortable";
    };
  }
  wireSidebar(document, localStorage);
  const taskBtn = $("taskbtn");
  if (taskBtn) taskBtn.onclick = e => {
    e.stopPropagation();
    TASKS.open = !TASKS.open;
    paintTasks(TASKS.jobs);
    if (TASKS.open) refreshTasks();
  };
  document.addEventListener("click", e => {
    const menu = $("taskmenu");
    if (!TASKS.open || (menu && menu.contains(e.target))) return;
    TASKS.open = false;
    paintTasks(TASKS.jobs);
  });
  document.addEventListener("keydown", e => {
    if (e.key !== "Escape" || !TASKS.open) return;
    TASKS.open = false;
    paintTasks(TASKS.jobs);
  });
  setInterval(refreshTasks, 3000);
  $("refreshbtn").onclick = () => (CUR_RELOAD ? CUR_RELOAD() : render(true));
  $("refreshbtn").addEventListener("click", () => liveBarHide());
  const autoRefresh = document.createElement("button");
  autoRefresh.id = "autorefreshbtn";
  autoRefresh.className = "small";
  autoRefresh.title = "Refresh list views as soon as something changes (every six seconds when live updates are " +
    "not available). Editing pages, and pages you are busy on, show a Refresh bar instead.";
  const updateRefreshMode = () => {
    autoRefresh.textContent = "Auto-refresh: " + (AUTO_REFRESH ? "On" : "Off");
    autoRefresh.setAttribute("aria-pressed", String(AUTO_REFRESH));
    const status = $("refreshstatus");
    if (status) status.textContent = refreshModeLabel();
  };
  autoRefresh.onclick = () => {
    AUTO_REFRESH = !AUTO_REFRESH;
    localStorage.setItem("pdm_auto_refresh", String(AUTO_REFRESH));
    updateRefreshMode();
  };
  $("refreshbtn").after(autoRefresh);
  updateRefreshMode();
  const liveRegion = document.createElement("div");
  liveRegion.id = "livebar"; liveRegion.setAttribute("role", "status");
  $("topbar").after(liveRegion);
  // Live updates follow the tab: a hidden tab lets its stream go (browsers allow only a few open
  // connections per server) and catches up when it is shown again.
  document.addEventListener("visibilitychange", () => {
    clearTimeout(LIVE.hideTimer);
    if (document.hidden) LIVE.hideTimer = setTimeout(liveStop, LIVE_HIDDEN_MS);
    else if (ME && !LIVE.ctl && LIVE.state !== "signedout") liveConnect();
  });
  $("sbuserbtn").onclick = showUserMenu;
  $("userkebab").onclick = showUserMenu;
  $("signin-form").onsubmit = e => { e.preventDefault(); signin(); };
  $("setup-form").onsubmit = e => { e.preventDefault(); setupSubmit(); };
  $("token-form").onsubmit = e => { e.preventDefault(); connectFromToken(); };
  $("sso-start").onclick = () => { if (SSO_CFG && !ssoHopToPublic(SSO_CFG)) ssoBegin(); };
  $("globsearch").addEventListener("keydown", e => {
    if (e.key === "Enter"){
      const q = e.target.value.trim();
      if (q){ e.target.value = ""; go("search", { q }); }
    }
  });
  document.addEventListener("keydown", e => {
    if (e.key === "/" && !e.ctrlKey && !e.metaKey){
      const ae = document.activeElement;
      if (ae && (ae.tagName === "INPUT" || ae.tagName === "TEXTAREA")) return;
      e.preventDefault();
      const g = $("globsearch");
      if (g && !g.classList.contains("hidden")) g.focus();
    }
  });
  api("GET", "/version").then(d => {
    const parts = [d.version ? "v" + d.version : null, d.build, d.commit,
      d.built_at ? "built " + d.built_at : null].filter(Boolean);
    // The product name stays here when an organization brands the sign-in card.
    if (parts.length) $("authbuild").textContent = "Foundry PDM " + parts.join(" · ");
  }).catch(() => {});
  loadPublicBranding();
  startPolling();
  const ssoCfg = ssoLoadConfig();
  if (mailFrag) mailConnectOnLoad(mailFrag);
  // First-run: a server with no accounts shows the setup page instead of sign-in (card:64).
  setupStatusCheck().then(d => {
    if (d && d.setup_needed){ showSetupView(d); return; }
    if (linkToken){ $("login-view").classList.remove("hidden"); passwordLinkPage(linkToken); }
    // The company sign-in fragment takes the start-up, so a saved token cannot race its collect.
    else if (ssoOnLoad(sso, ssoCfg)){ /* the company sign-in runs the start-up */ }
    else if (TOKEN) connectFromToken();
    else $("login-view").classList.remove("hidden");
  });
})();
})();
