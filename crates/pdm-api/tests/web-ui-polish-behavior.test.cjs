// Dialogs that keep typed input when a request fails, the web editor's check-in note in the app's
// dialog, the skip link, failed bulk rows that stay selected, and touch and forced-colors CSS.
// Run with: node --test crates/pdm-api/tests/web-ui-polish-behavior.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const read = f => fs.readFileSync(path.join(__dirname, "../static", f), "utf8").replace(/\r\n/g, "\n");
const app = read("app.js"), editors = read("editors.js"), html = read("index.html"), css = read("style.css");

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
// Values made inside the vm context have its own prototypes; compare them as plain data.
const plain = x => JSON.parse(JSON.stringify(x));

// openModal with the onSubmit contract: each entry of `tries` is what the user has in the fields
// at one press of the button. A thrown error stays in the dialog (logged), and the next try runs.
// The dialog resolves onSubmit's result (or the values) on success, or null when the tries run out
// (the user cancels).
function fakeModal(tries, log){
  return async (title, fields, opt, extra, into) => {
    log.title = title; log.fields = fields; log.into = into;
    assert.ok(opt && typeof opt.onSubmit === "function", title + ": the dialog stays open while its request runs");
    assert.ok(opt.busyLabel, title + ": the busy button says what is happening");
    log.open = true;
    try {
      for (const v of tries){
        try { const r = await opt.onSubmit(v); return r === undefined || r === null ? v : r; }
        catch(e){ log.errors.push({ message: e.message, field: e.field || null }); }
      }
      return null;
    } finally { log.open = false; }
  };
}
const newLog = () => ({ errors: [] });

// The argument text of an openModal(...) call that starts with `head`, found by bracket matching.
function modalCalls(head){
  const out = [];
  for (let i = app.indexOf("openModal(" + head); i >= 0; i = app.indexOf("openModal(" + head, i + 1)){
    let depth = 0, q = null;
    for (let j = i + "openModal".length; j < app.length; j++){
      const c = app[j];
      if (q){ if (c === "\\") j++; else if (c === q) q = null; continue; }
      if (c === "\"" || c === "'" || c === "`"){ q = c; continue; }
      if ("([{".includes(c)) depth++;
      else if (")]}".includes(c) && --depth === 0){ out.push(app.slice(i, j + 1)); break; }
    }
  }
  return out;
}

test("every dialog that used to close before its request now keeps it open (onSubmit)", () => {
  const dialogs = [
    ['"New project"', "Create project"], ['"Edit project"', "Save changes"], ['"New folder"', "Create folder"],
    ['"New item"', "Create item"], ['"New tool"', "Create tool"], ['"Add sheet-metal standard"', "Add standard"],
    ['"Add user"', "Add user"], ['"Edit user: "', "Save"], ['"Create API token: "', "Create"],
    ['"Change password: "', "Change password"], ['existing ? "Edit cutting data"', "Add"],
    ['"Restore v"', "Restore"], ['"Release revision"', "Release v"], ['"Upload "', "Upload"],
  ];
  for (const [head, label] of dialogs){
    const calls = modalCalls(head).filter(c => c.includes('"' + label + '"'));
    assert.ok(calls.length, "found the " + head + " dialog");
    for (const c of calls) assert.match(c, /onSubmit:/, head + " opts into onSubmit");
  }
});

test("Add user: a refused email stays in the dialog with every typed value, and the retry goes through", async () => {
  const log = newLog(), sent = [], notices = [];
  const ctx = loadFunctions(["pwMin", "roleOptions", "addUser"], {ME: null,
    openModal: fakeModal([
      { email: "taken@example.test", display_name: "Ann", role: "editor", password: "secret1" },
      { email: "ann@example.test", display_name: "Ann", role: "editor", password: "secret1" },
    ], log),
    api: async (m, url, body) => { sent.push(plain(body));
      if (sent.length === 1) throw new Error("a user with this email already exists"); return { user: {} }; },
    SSO_ON: false, toast: (m, k) => notices.push([m, k]), render(){},
  });
  await ctx.addUser();
  assert.deepEqual(log.errors, [{ message: "a user with this email already exists", field: null }]);
  assert.equal(sent.length, 2);
  assert.equal(sent[1].email, "ann@example.test");
  assert.deepEqual(notices, [["User “ann@example.test” added", "ok"]], "no error toast, one success");
});

test("Edit user and Create API token keep the dialog open on a refusal", async () => {
  const log = newLog(), notices = [];
  let n = 0;
  const ctx = loadFunctions(["roleOptions", "editUser", "giveToken"], {
    openModal: async (title, fields, opt) => {
      if (typeof opt === "string") { log.shown = title; return null; }   // the one-time token display
      return fakeModal([{ display_name: "A", role: "admin", active: "true", name: "web" }, { display_name: "A", role: "editor", active: "true", name: "ci" }], log)(title, fields, opt);
    },
    api: async (m, url) => { if (++n % 2) throw new Error("refused"); return url.endsWith("/tokens") ? { token: "pdm_x" } : { user: { active: true } }; },
    myId: () => "me", ME: {}, toast: (m, k) => notices.push([m, k]), render(){}, signout(){},
  });
  await ctx.editUser({ id: "u1", email: "u@example.test", display_name: "", role: "editor", active: true });
  await ctx.giveToken({ id: "u1", email: "u@example.test" });
  assert.equal(log.errors.length, 2, "each refusal was shown in its dialog");
  assert.deepEqual(notices, [["User “u@example.test” updated", "ok"]]);
  assert.equal(log.shown, "API token for u@example.test", "the token shows once it is made");
});

test("Change password: a mismatch marks the confirm field, a wrong current password stays in the dialog, no sign-in prompt", async () => {
  const log = newLog(), posts = [], notices = [];
  const ctx = loadFunctions(["pwMin", "changePassword"], {
    ME: { user: {} }, myName: () => "Ann", TOKEN: "t", JSON,
    api: () => assert.fail("api() would treat the 401 as an ended session"),
    fetch: async (url, o) => { posts.push(JSON.parse(o.body));
      return posts.length === 1 ? { ok: false, status: 401, json: async () => ({ error: "current password is wrong" }) }
                                : { ok: true, status: 204, json: async () => null }; },
    openModal: fakeModal([
      { current: "old", new: "newpass", confirm: "newpas" },
      { current: "bad", new: "newpass", confirm: "newpass" },
      { current: "old", new: "newpass", confirm: "newpass" },
    ], log),
    toast: (m, k) => notices.push([m, k]),
  });
  await ctx.changePassword();
  assert.equal(log.errors[0].field, "confirm");
  assert.match(log.errors[0].message, /^The new passwords do not match\./);
  assert.deepEqual(log.errors[1], { message: "Could not change the password: current password is wrong", field: null });
  assert.equal(posts.length, 2, "the mismatch sent nothing");
  assert.deepEqual(notices, [["Password changed", "ok"]]);
});

test("Cutting data: a refused row stays in the dialog, and the table gets the row once it is saved", async () => {
  const log = newLog(), notices = [];
  let n = 0;
  const TOOL = { id: "t1", data: { units: "mm" }, cutting: [] };
  const ctx = loadFunctions(["addOrEditCutting", "numOrNull"], {
    TOOL, cuttingDataFields: () => [], renderToolTab(){}, toast: (m, k) => notices.push([m, k]), Number, String, isNaN,
    openModal: fakeModal([{ label: "Alu", material: "Aluminum", finish: "rough", spindle_speed: "18000" },
                          { label: "Alu", material: "Aluminum", finish: "rough", spindle_speed: "18000" }], log),
    api: async (m, url, body) => { if (++n === 1) throw new Error("server busy"); return { cutting_data: { id: "c1", spindle_speed: body.spindle_speed } }; },
  });
  await ctx.addOrEditCutting(null);
  assert.equal(log.errors.length, 1);
  assert.deepEqual(plain(TOOL.cutting), [{ id: "c1", spindle_speed: 18000 }]);
  assert.deepEqual(notices, [["Cutting data added", "ok"]]);
});

test("Release: a refused label stays in the dialog with the note, and the retry releases", async () => {
  const log = newLog(), notices = [], posts = [], reloads = [];
  const head = { id: "v3", seq: 3, author_name: "Ana", committed_at: "2026-11-20T14:05:00Z" };
  const ctx = loadFunctions(["releaseItem", "releaseItemNow", "releaseRebuiltHTML", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
    DETAIL: { id: "item", revs: [{}], data: { head_version: head, lock: null } },
    openModal: fakeModal([{ label: "A", note: "first article" }, { label: "B", note: "first article" }], log),
    api: async (m, url, body) => {
      if (m === "GET") return { head_version: head };
      posts.push(plain(body));
      if (body.label === "A") throw new Error("revision label 'A' already exists");
      return { status: "released", revision: { label: body.label } };
    },
    esc: String, fmtTime: () => "", myId: () => "me", lockName: () => "", Date, String, location: { hostname: "h" },
    toast: (m, k) => notices.push([m, k]), refreshApprovalsBadge(){}, CUR_RELOAD: () => reloads.push(log.open),
  });
  await ctx.releaseItem();
  assert.deepEqual(log.errors, [{ message: "revision label 'A' already exists", field: null }]);
  assert.deepEqual(posts.map(p => p.note), ["first article", "first article"], "the note was kept for the retry");
  assert.deepEqual(notices, [["Released as revision B", "ok"]]);
  assert.deepEqual(reloads, [false], "one redraw, after the dialog gave focus back");
});

test("Restore: a refusal that is not a newer version stays in the dialog", async () => {
  const log = newLog(), notices = [];
  let n = 0;
  const detail = { id: "item", cmp: new Set(["x"]), data: { head_version: { id: "v4", seq: 4 }, file: { filename: "p.step" } } };
  const ctx = loadFunctions(["restoreVersion"], {
    DETAIL: detail, CUR_RELOAD: null, toast: (m, k) => notices.push([m, k]),
    commitVersion: async () => { if (++n === 1) throw new Error("the blob is missing"); return { version: { seq: 5 } }; },
    openModal: fakeModal([{ msg: "Restore of v2" }, { msg: "Restore of v2" }], log),
  });
  await ctx.restoreVersion({ seq: 2, mime_type: "" });
  assert.deepEqual(log.errors, [{ message: "the blob is missing", field: null }]);
  assert.deepEqual(notices, [["Restored v2 as v5", "ok"]]);
  assert.equal(detail.cmp.size, 0);
});

test("Upload: a part number in use is refused beside its field before any bytes are sent", async () => {
  const urls = [];
  const items = [{ part_number: "BE-000001" }, { part_number: "BE-000001-2" }, { part_number: "XBE-000001" }];
  const ctx = loadFunctions(["uploadPartNumbersFree"], {
    api: async (m, url) => { urls.push(url); return { items }; }, encodeURIComponent, Array,
  });
  await assert.rejects(ctx.uploadPartNumbersFree("BE-000001", [{}]),
    e => e.field === "pn" && /^BE-000001 is already in use\. Type another part number, or leave it blank/.test(e.message));
  await assert.rejects(ctx.uploadPartNumbersFree("BE-000001", [{}, {}, {}]),
    e => e.field === "pn" && /^BE-000001-2 is already in use/.test(e.message), "files get -1, -2, -3");
  await ctx.uploadPartNumbersFree("BE-000009", [{}]);
  assert.match(urls[0], /^\/items\?include_archived=true&limit=200&q=BE-000001$/);
  urls.length = 0;
  await ctx.uploadPartNumbersFree("", [{}]);
  assert.deepEqual(urls, [], "a blank part number is assigned by the server: nothing to check");
  const offline = loadFunctions(["uploadPartNumbersFree"], { api: async () => { throw new Error("offline"); }, encodeURIComponent, Array });
  await offline.uploadPartNumbersFree("BE-000001", [{}]);   // a failed lookup does not block the upload
});

test("Upload dialog: the typed values survive the refusal and come back with the retry", async () => {
  const log = newLog();
  const ctx = loadFunctions(["uploadModal", "uploadPartNumbersFree", "categoryOptions", "folderPathOptions"], {
    ROUTE: { pid: "p1", _folders: [] }, esc: String, bytes: String, encodeURIComponent, Array,
    api: async (m, url) => url.startsWith("/settings") ? { prefixes: [] } : { items: [{ part_number: "BE-7" }] },
    openModal: fakeModal([{ desc: "Drain tray", pn: "BE-7", cls: "BE", folder: "", msg: "first cut" },
                          { desc: "Drain tray", pn: "", cls: "BE", folder: "", msg: "first cut" }], log),
  });
  const f = await ctx.uploadModal("p1", [{ name: "a.step", size: 1 }]);
  assert.equal(log.errors[0].field, "pn");
  assert.deepEqual(plain(f), { desc: "Drain tray", pn: "", cls: "BE", folder: "", msg: "first cut" });
});

test("bulk: rows that failed stay selected with the reason, the rest are deselected", async () => {
  const sel = new Set(["a", "b", "c"]);
  let drawn = 0;
  const ROUTE = { _sel: sel };
  const ctx = loadFunctions(["bulkKeepFailed", "bulkBarHTML"], { ROUTE, refreshExpTable: () => { drawn++; }, esc: String });
  await ctx.bulkKeepFailed(["a", "b", "c"], async out => {
    out.report = "Checked out 2 of 3 items. Not checked out: BE-2 (locked by Ann).";
    sel.delete("b"); sel.add("d");   // ticked while it ran
    return ["b"];
  });
  assert.equal(ROUTE._sel, sel, "the same Set, so a reload that is still running sees it");
  assert.deepEqual([...sel].sort(), ["b", "d"], "the failed row is selected again, a row ticked meanwhile stays");
  sel.delete("d");
  assert.equal(drawn, 1);
  let bar = ctx.bulkBarHTML();
  assert.match(bar, /<b>1 selected<\/b>/);
  assert.match(bar, /<span class='errtext' id='bulkwhy'>Checked out 2 of 3 items\. Not checked out: BE-2 \(locked by Ann\)\.<\/span>/);
  sel.add("c");
  bar = ctx.bulkBarHTML();
  assert.doesNotMatch(bar, /bulkwhy/, "a changed selection drops the reason");
  sel.delete("c");
  assert.doesNotMatch(ctx.bulkBarHTML(), /bulkwhy/, "and it does not come back");
  await ctx.bulkKeepFailed(["b"], async () => null);
  assert.deepEqual([...sel], ["b"], "a cancelled action leaves the selection");
  await ctx.bulkKeepFailed(["b"], async () => []);
  assert.equal(sel.size, 0, "all done: nothing stays selected");
  assert.equal(ctx.bulkBarHTML(), "");
  // Leaving the page while it runs: the page now on screen keeps its own selection.
  sel.add("x");
  await ctx.bulkKeepFailed(["x"], async () => { ctx.ROUTE = { name: "items", _sel: new Set(["y"]) }; return []; });
  assert.deepEqual([...sel], ["x"]);
  assert.deepEqual([...ctx.ROUTE._sel], ["y"]);
  assert.equal(drawn, 2, "no redraw for a page that is gone");
});

test("bulk helpers give the report text to the list and keep their return value", async () => {
  const notices = [];
  const ctx = loadFunctions(["checkoutBulk", "bulkRun", "bulkReport", "bulkItem"], {
    api: async (m, url) => { if (url.includes("/b/")) throw new Error("locked by Ann"); return {}; },
    cachedItem: id => ({ part_number: "BE-" + id }), location: { hostname: "h" }, CUR_RELOAD: null,
    toast: (m, k) => notices.push([m, k]),
  });
  const out = {};
  const failed = await ctx.checkoutBulk(["a", "b"], out);
  assert.deepEqual(plain(failed), ["b"]);
  assert.equal(out.report, "Checked out 1 of 2 items. Not checked out: BE-b (locked by Ann).");
  assert.deepEqual(notices, [[out.report, "err"]], "the toast still says it");
  assert.deepEqual(plain(await ctx.checkoutBulk(["a"])), [], "out is optional");
});

test("the explorer's bulk buttons keep the failed rows selected", () => {
  const wire = app.slice(app.indexOf("function wireBulk("), app.indexOf("async function refreshExpTable("));
  for (const call of ["moveItems(ROUTE.pid, ids, null, out)", "assignOwner(ids, null, out)", "checkoutBulk(ids, out)"])
    assert.ok(wire.includes("bulkKeepFailed(ids, out => " + call + ")"), call);
});

test("the check-in note of a web editor is asked in the app's dialog, inside the editor", async () => {
  let seen;
  const ctx = loadFunctions(["editorNoteDialog"], {
    openModal: async (title, fields, opt, extra, into) => { seen = { title, fields, opt, into }; return opt.onSubmit({ msg: "thinner wall" }); },
  });
  const ran = [];
  const r = await ctx.editorNoteDialog({ value: "Edited in SolidCraft web", into: "editor-dialog", run: async m => { ran.push(m); return { seq: 4 }; } });
  assert.equal(seen.title, "Check in new version");
  assert.equal(seen.into, "editor-dialog");
  assert.deepEqual(plain(seen.fields), [{ id: "msg", label: "Check-in note", value: "Edited in SolidCraft web" }]);
  assert.equal(seen.opt.label, "Check in");
  assert.deepEqual(ran, ["thinner wall"]);
  assert.deepEqual(plain(r), { seq: 4 });
  for (const fn of ["openWebEditor", "openSolidcraftWeb", "newPartInSolidcraftWeb"]){
    const body = app.slice(app.indexOf("function " + fn + "("), app.indexOf("\n}\n", app.indexOf("function " + fn + "(")));
    assert.match(body, /askNote: o => editorNoteDialog\(o\)/, fn + " passes the dialog");
  }
});

// A small editor host: only the DOM methods editors.js uses.
function editorHost(){
  const storage = new Map(), listeners = {};
  let dialog;
  function element(tag){
    const children = new Map();
    const own = {};
    const el = { tagName: tag, style: {}, hidden: false, disabled: false, textContent: "",
      setAttribute(){}, addEventListener(t, fn){ (own[t] = own[t] || []).push(fn); }, fire(t){ for (const fn of own[t] || []) fn({}); },
      appendChild(){}, showModal(){}, close(){}, remove(){}, focus(){},
      querySelector(s){ if (!children.has(s)) children.set(s, element(s)); return children.get(s); } };
    if (tag === "dialog") dialog = el;
    if (tag === "iframe") el.contentWindow = { solidcraft: { execute: async (_, a) => { storage.set("solidcraft.file." + a.path.replace("/opfs/", ""), "tdesign"); } } };
    return el;
  }
  const window = { localStorage: { getItem: k => storage.get(k), removeItem: k => storage.delete(k) },
    addEventListener(t, fn){ (listeners[t] = listeners[t] || []).push(fn); }, removeEventListener(){} };
  const context = vm.createContext({ window, document: { createElement: element, body: { appendChild(){} } },
    navigator: {}, location: { origin: "http://test" }, Blob, TextEncoder, Uint8Array, ArrayBuffer, Promise,
    URL: { createObjectURL: () => "blob:", revokeObjectURL(){} }, setTimeout: () => 0, clearTimeout(){},
    fetch: async () => ({ ok: true }), confirm: () => true,
    prompt: () => assert.fail("the browser prompt is not used when the host passes askNote") });
  vm.runInContext(editors, context);
  // Whether leaving the page now asks first (edits not checked in, or a check-in running).
  const unloadBlocked = () => { let b = false; for (const fn of listeners.beforeunload || []) fn({ preventDefault(){ b = true; } }); return b; };
  return { PdmEditors: window.PdmEditors, get dialog(){ return dialog; }, listeners, unloadBlocked };
}

test("SolidCraft editor: the note comes from the host's dialog, cancel keeps the edits marked, a refusal keeps it open", async () => {
  const host = editorHost(), asked = [], notes = [];
  let fail = true, answer = "cancel";
  const askNote = async ({ value, into, run }) => {
    asked.push({ value, into });
    if (answer === "cancel") return null;
    try { return await run(value + " A"); }
    catch(e){ notes.push("shown: " + e.message); return run(value + " B"); }
  };
  await host.PdmEditors.openSolidcraft({ version: { seq: 1 }, name: "design.sc", designUrl: "/d", askNote,
    checkin: async (bytes, message) => { notes.push(message); if (fail){ fail = false; throw new Error("network offline"); } return { seq: 2 }; } });
  host.dialog.querySelector("iframe").fire("load");   // the frame cannot be watched here, so it counts as edited
  assert.equal(host.unloadBlocked(), true);
  const save = host.dialog.querySelector("[data-checkin]");
  assert.equal(await save.onclick(), false, "cancelled: the close question still offers Check in");
  assert.equal(save.disabled, false, "not left busy");
  assert.equal(host.unloadBlocked(), true, "the edits are still marked as not checked in");
  answer = "retry";
  assert.equal(await save.onclick(), true);
  assert.deepEqual(asked.map(a => a.value), ["Edited in SolidCraft web", "Edited in SolidCraft web"]);
  assert.equal(asked[1].into, host.dialog, "the dialog opens inside the editor");
  assert.deepEqual(notes, ["Edited in SolidCraft web A", "shown: network offline", "Edited in SolidCraft web B"]);
  assert.match(host.dialog.querySelector("[role=status]").textContent, /Checked in as v2/);
  assert.equal(host.unloadBlocked(), false, "checked in: nothing left to lose");
});

test("CADCraft and PdfCraft editors ask for the note in the host's dialog too", async () => {
  const host = editorHost(), messages = [];
  const app2 = { id: "cadcraft", label: "CADCraft", extension: "dxf", mime: "application/dxf" };
  await host.PdmEditors.open({ app: app2, name: "plate.dxf", version: { seq: 3 }, load: async () => new ArrayBuffer(1),
    checkin: async (bytes, message) => { messages.push(message); return { seq: 4 }; },
    askNote: async ({ value, into, run }) => { assert.equal(into, host.dialog); return run(value + " (holes moved)"); } });
  const frame = host.dialog.querySelector("iframe");
  for (const fn of host.listeners.message) fn({ origin: "http://test", source: frame.contentWindow, data: { type: "cadcraft:save", bytes: new Uint8Array([1]), name: "plate.dxf" } });
  await host.dialog.querySelector("[data-checkin]").onclick();
  assert.deepEqual(messages, ["Edited in CADCraft (holes moved)"]);
  assert.match(host.dialog.querySelector("[role=status]").textContent, /Checked in v4/);
});

test("skip link: the first Tab stop of the workspace, before the sidebar, and it does not change the address", () => {
  const ws = html.slice(html.indexOf("<div id=\"ws\""));
  const firstFocusable = ws.match(/<(a [^>]*href|button|input|select|textarea)[^>]*>/)[0];
  assert.match(firstFocusable, /^<a id="skiplink" class="skip-link" href="#view">/);
  assert.ok(ws.indexOf("id=\"skiplink\"") < ws.indexOf("<nav id=\"sidebar\""), "outside and before the sidebar");
  assert.match(app, /\$\("skiplink"\)\.addEventListener\("click", skipToContent\)/);
  const heading = { attrs: {}, hasAttribute(k){ return k in this.attrs; }, focused: 0, focus(){ this.focused++; } };
  const view = { querySelector: s => (s === "h1, h2, h3" ? heading : null) };
  const ctx = loadFunctions(["skipToContent"], { $: id => (id === "view" ? view : null) });
  let prevented = false;
  ctx.skipToContent({ preventDefault(){ prevented = true; } });
  assert.ok(prevented, "#view is not a route: the address stays");
  assert.equal(heading.tabIndex, -1);
  assert.equal(heading.focused, 1);
  // A view with no heading: the view itself takes focus.
  const bare = { attrs: {}, hasAttribute(){ return false; }, focus(){ this.focused = true; }, querySelector: () => null };
  loadFunctions(["skipToContent"], { $: () => bare }).skipToContent({ preventDefault(){} });
  assert.equal(bare.focused, true);
});

test("skip link CSS: hidden until focused, then shown above the sidebar", () => {
  assert.match(css, /\.skip-link \{ position:absolute; width:1px; height:1px; overflow:hidden; clip-path:inset\(50%\);/);
  const shown = css.match(/\.skip-link:focus \{([^}]*)\}/)[1];
  for (const d of ["position:fixed", "clip-path:none", "z-index:70", "background:var(--panel2)", "color:var(--fg)"])
    assert.ok(shown.includes(d), d);
});

test("BX10: on coarse pointers, text fields and selects use the 16px step, codes included", () => {
  const rule = css.match(/@media \(pointer: coarse\) \{ input, select, textarea, input\.mono, textarea\.mono \{ font-size:var\(--fs-lg\); \} \}/);
  assert.ok(rule, "coarse-pointer rule");
  assert.match(css, /--fs-lg:1rem;/, "--fs-lg is 16px at the browser's default text size");
});

test("BX9: in forced colors, selections that are only a fill or an accent border get the system highlight", () => {
  const at = css.indexOf("@media (forced-colors: active) {");
  const block = css.slice(at);
  const body = block.slice(0, block.indexOf("\n}\n"));
  for (const sel of [".chip.on", ".seg button.on", ".tree .tnode.on"])
    assert.ok(body.includes(sel), sel);
  assert.match(body, /forced-color-adjust:none;\s*background:Highlight; color:HighlightText; border-color:Highlight;/);
  assert.match(body, /\.tab\.on \{ border-bottom-color:Highlight; text-decoration:underline;/);
  assert.match(body, /\.theme-card\.on \{ outline:2px solid Highlight;/);
  assert.match(body, /:is\(\.chip\.on, \.seg button\.on, \.tree \.tnode\.on, \.theme-card\.on\):focus-visible \{ outline-color:CanvasText; \}/,
    "focus stays visible on a highlighted control");
  assert.doesNotMatch(body, /#[0-9a-fA-F]{3,8}\b|rgba?\(|hsla?\(|var\(--/, "system colors only");
  // A media query adds no weight: each base rule it overrides must come earlier in the file.
  for (const base of [".seg button.on {", ".chip.on {", ".tree .tnode.on {", ".tab.on {", ".theme-card.on {"]){
    const i = css.indexOf(base);
    assert.ok(i >= 0 && i < at, base + " is declared before the forced-colors block");
    assert.equal(css.indexOf(base, at + body.length), -1, base + " is not declared again after it");
  }
});
