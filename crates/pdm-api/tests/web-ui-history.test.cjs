// History tools of the web portal: restore a project as of a date, compare two versions, and
// the retention card (Settings). Run with: node --test crates/pdm-api/tests/web-ui-history.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const routes = fs.readFileSync(path.join(__dirname, "../src/routes.rs"), "utf8");
const roles = fs.readFileSync(path.join(__dirname, "../src/roles.rs"), "utf8");
const db = fs.readFileSync(path.join(__dirname, "../../pdm-db/src/lib.rs"), "utf8");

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

const plain = v => JSON.parse(JSON.stringify(v));   // vm-built objects have their own prototypes

// ── restore a project as of a date ───────────────────────────────────────

// The skip texts of the restore dialog, read from app.js so the test uses the real ones.
const RESTORE_SKIP_TEXT = vm.runInNewContext("(" +
  app.match(/const RESTORE_SKIP_TEXT = (\{[\s\S]*?\n\});/)[1] + ")");

// The dialogs of a restore run, in order: the date and scope, the confirmation, the result.
// `answers` names what each dialog's submit receives; a missing entry cancels that dialog.
function restoreHarness(answers, apiCalls){
  const dialogs = [];
  const c = loadFunctions(["esc", "fmtDate", "restoreAsOfDialog"], {
    esc: s => String(s ?? ""), fmtDate: iso => String(iso || ""),
    RESTORE_SKIP_TEXT,
    ROUTE: { _folders: [{ id: "f1", name: "Frames", parent_id: null }] },
    toast: () => {}, render: () => {},
    api: async (method, url, body) => {
      apiCalls.push({ method, url, body });
      if (body && body.dry_run) return {
        as_of: body.as_of, dry_run: true, restored: 1, skipped: 1,
        items: [
          { item_id: "i1", part_number: "PN-1", action: "restored", from_version_id: "v1", from_seq: 2 },
          { item_id: "i2", part_number: "PN-2", action: "skipped", reason: "already_current", from_version_id: "v3", from_seq: 3 },
        ],
      };
      return {
        as_of: body.as_of, dry_run: false, restored: 1, skipped: 1,
        items: [
          { item_id: "i1", part_number: "PN-1", action: "restored", from_version_id: "v1", from_seq: 2,
            new_version_id: "v9", new_seq: 4 },
          { item_id: "i2", part_number: "PN-2", action: "skipped", reason: "already_current" },
        ],
      };
    },
    openModal: async (title, fields, sub, extra) => {
      dialogs.push({ title, fields, extra });
      const next = answers.shift();
      if (next === undefined || next === null) return null;   // the user cancels
      const values = {};
      for (const f of fields || []) values[f.id] = next[f.id] != null ? next[f.id] : (f.value != null ? f.value : "");
      return sub ? sub.onSubmit(values) : next;
    },
  });
  return { c, dialogs };
}

test("a restore previews the plan, confirms it, then checks the versions in again", async () => {
  const calls = [];
  const { c, dialogs } = restoreHarness(
    [{ date: "2026-12-01T14:30", folder: "f1" }, {}],
    calls);
  await c.restoreAsOfDialog("p1");
  // The first dialog asks for the date and the scope; the folder list comes from the project.
  assert.equal(dialogs[0].title, "Restore as of a date");
  const folderField = dialogs[0].fields.find(f => f.id === "folder");
  assert.deepEqual(plain(folderField.options.map(o => o.value)), ["", "f1"]);
  // The preview is a dry run of the whole request; the confirm names the plan.
  assert.deepEqual(plain(calls[0]), { method: "POST", url: "/projects/p1/restore-as-of",
    body: { as_of: "2026-12-01T14:30", folder_id: "f1", dry_run: true } });
  assert.equal(dialogs[1].title, "Restore 1 item?");
  assert.match(dialogs[1].extra, /PN-1/);
  assert.match(dialogs[1].extra, /skipped: already at that date/);
  // The run itself is the same request without the dry run.
  assert.deepEqual(plain(calls[1]), { method: "POST", url: "/projects/p1/restore-as-of",
    body: { as_of: "2026-12-01T14:30", folder_id: "f1", dry_run: false } });
  assert.equal(dialogs[2].title, "Restore finished");
  assert.match(dialogs[2].extra, /Restored 1 item/);
});

test("a restore that finds nothing to do says so and checks nothing in", async () => {
  const calls = [];
  // An empty plan: the first dialog's submit refuses, so the run never happens.
  const empty = loadFunctions(["esc", "fmtDate", "restoreAsOfDialog"], {
    esc: s => String(s ?? ""), fmtDate: iso => String(iso || ""),
    RESTORE_SKIP_TEXT,
    ROUTE: { _folders: [] }, toast: () => {}, render: () => {},
    api: async (method, url, body) => {
      calls.push({ method, url, body });
      return { as_of: body.as_of, dry_run: body.dry_run, restored: 0, skipped: 3, items: [] };
    },
    openModal: async (title, fields, sub) => {
      const values = {};
      for (const f of fields || []) values[f.id] = f.value != null ? f.value : "";
      values.date = "2026-12-01T14:30";
      return sub.onSubmit(values);
    },
  });
  await assert.rejects(() => empty.restoreAsOfDialog("p1"), /Nothing to restore/);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].body.dry_run, true);
});

test("cancelling the restore confirmation checks nothing in", async () => {
  const calls = [];
  const { c } = restoreHarness([{ date: "2026-12-01T14:30", folder: "" }, null], calls);
  await c.restoreAsOfDialog("p1");
  assert.equal(calls.length, 1, "only the dry run");
  assert.equal(calls[0].body.dry_run, true);
});

// ── the retention card ───────────────────────────────────────────────────

function stubEl(id){
  return { id, value: "", checked: false, disabled: false, hidden: false, type: "text",
    textContent: "", innerHTML: "", dataset: {}, style: {}, attrs: {}, handlers: {},
    classList: { add(){}, remove(){}, contains: () => false, toggle(){} },
    addEventListener(k, fn){ this.handlers[k] = fn; }, focus(){}, remove(){},
    closest(){ return { style: {}, dataset: {}, querySelector: () => null }; },
    querySelector(){ return null; }, querySelectorAll(){ return []; },
    setAttribute(k, v){ this.attrs[k] = v; }, getAttribute(k){ return this.attrs[k]; } };
}

function retentionHarness(settings, canEdit){
  const els = new Map();
  const $ = id => { if (!els.has(id)) els.set(id, stubEl(id)); return els.get(id); };
  const calls = [], notes = [];
  let state = settings;
  const c = loadFunctions(["esc", "bytes", "fmtDate", "setInput", "setSelect", "setHint", "fieldProblem",
    "unsavedHTML", "saveSection", "setSectionState", "wireDirty", "retentionCard", "retentionUsage"], {
    $, esc: s => String(s ?? ""),
    bytes: n => (n == null ? "—" : n + " B"), fmtDate: iso => String(iso || ""),
    isRole: () => canEdit !== false,
    toast: (m, k) => notes.push([m, k]),
    openModal: async (title, fields, sub, extra) => {
      // The prune confirmation: accept it.
      return sub ? sub.onSubmit({}) : null;
    },
    api: async (method, url, body) => {
      calls.push({ method, url, body });
      if (method === "GET" && url === "/settings/retention") return state;
      if (method === "PUT" && url === "/settings/retention"){
        state = { mode: body.mode, keep: body.keep,
          usage: { blobs: 3, bytes: 300, versions: 5, unreferenced_blobs: 0, unreferenced_bytes: 0 } };
        return state;
      }
      if (method === "POST" && url === "/settings/retention/prune"){
        return { dry_run: !!body.dry_run, mode: state.mode, keep: state.keep,
          versions: [{ version_id: "v1", item_id: "i1", part_number: "PN-1", seq: 1, committed_at: "2026-01-01T00:00:00Z" }],
          blobs: [{ blob_id: "b1", sha256: "aa", storage_key: "aa", size_bytes: 100 }],
          bytes_freed: 100, storage_errors: 0 };
      }
      throw new Error("unexpected API request " + method + " " + url);
    },
  });
  return { c, $, calls, notes, box: stubEl("retention-section") };
}

test("the retention card shows the storage used and saves the policy", async () => {
  const h = retentionHarness({ mode: "last_n", keep: 5,
    usage: { blobs: 12, bytes: 4096, versions: 30, unreferenced_blobs: 2, unreferenced_bytes: 200 } }, true);
  await h.c.retentionCard(h.box, true);
  assert.match(h.box.innerHTML, /Storage used: <b>4\.0 KB<\/b> in 12 stored files · 30 versions/);
  assert.match(h.box.innerHTML, /200 B<\/b> reclaimable \(2 stored files nothing references\)/);
  // The mode select offers the three policies, on the saved one; the keep field holds the saved count.
  assert.match(h.box.innerHTML, /value='released_plus_last_n'/);
  assert.match(h.box.innerHTML, /value='last_n' selected/);
  assert.match(h.box.innerHTML, /id='ret-keep'[^]*?value='5'/);
  // Saving sends the mode and the count, and the usage line follows the answer.
  h.$("ret-mode").value = "released_plus_last_n";
  h.$("ret-keep").value = "7";
  await h.$("ret-save").onclick();
  const put = h.calls.find(x => x.method === "PUT");
  assert.deepEqual(plain(put.body), { mode: "released_plus_last_n", keep: 7 });
  assert.match(h.box.innerHTML, /Storage used/);
});

test("the retention card previews and runs the pruning, naming what it removes", async () => {
  const h = retentionHarness({ mode: "last_n", keep: 2,
    usage: { blobs: 12, bytes: 4096, versions: 30, unreferenced_blobs: 0, unreferenced_bytes: 0 } }, true);
  await h.c.retentionCard(h.box, true);
  await h.$("ret-preview").onclick();
  const preview = h.calls.find(x => x.method === "POST");
  assert.deepEqual(plain(preview.body), { dry_run: true });
  assert.match(h.$("ret-plan").innerHTML, /would remove 1 version and 1 stored file · 100 B/);
  assert.match(h.$("ret-plan").innerHTML, /PN-1/);
  assert.match(h.$("ret-plan").innerHTML, /Nothing was removed/);
  // Prune now asks first, then runs for good.
  await h.$("ret-prune").onclick();
  const run = h.calls.filter(x => x.method === "POST").at(-1);
  assert.deepEqual(plain(run.body), { dry_run: false });
  assert.match(h.$("ret-plan").innerHTML, /Removed 1 version and 1 stored file · 100 B freed/);
  assert.match(h.notes.at(-1)[0], /Pruning finished/);
});

test("the retention card is an admin's card: a viewer gets nothing", async () => {
  const h = retentionHarness({ mode: "all", keep: 10, usage: {} }, false);
  await h.c.retentionCard(h.box, false);
  assert.equal(h.box.innerHTML, "");
  assert.equal(h.calls.length, 0);
});

// ── the routes, the policy and the database functions ───────────────────

test("the portal reads the history routes and the policy names them", () => {
  assert.match(routes, /\.route\(\s*"\/projects\/\{project_id\}\/restore-as-of",\s*post\(restore_as_of\),\s*\)/);
  assert.match(routes, /\.route\(\s*"\/items\/\{item_id\}\/versions\/compare",\s*get\(compare_versions\),\s*\)/);
  assert.match(routes, /"\s*\/settings\/retention",\s*get\(get_retention_settings\)\.put\(put_retention_settings\),/);
  assert.match(routes, /\.route\("\/settings\/retention\/prune", post\(run_retention_prune\)\)/);
  assert.match(roles, /\("POST", "\/projects\/\{project_id\}\/restore-as-of", Editor\)/);
  assert.match(roles, /\("PUT", "\/settings\/retention", Admin\)/);
  assert.match(roles, /\("POST", "\/settings\/retention\/prune", Admin\)/);
});

test("the database layer has the restore, the compare rebuild and the pruning", () => {
  assert.match(db, /pub async fn restore_project_as_of\(/);
  assert.match(db, /pub async fn properties_at\(/);
  assert.match(db, /pub async fn get_retention_policy\(/);
  assert.match(db, /pub async fn set_retention_policy\(/);
  assert.match(db, /pub async fn storage_usage\(/);
  assert.match(db, /pub async fn prune_retention\(/);
  // The pruning never removes a released version or one still referenced.
  assert.match(db, /file_revisions r/);
  assert.match(db, /FROM version_references vr/);
  assert.match(db, /release_documents/);
  assert.match(db, /print_jobs/);
  assert.match(db, /Unreferenced|unreferenced/);
});

test("the project settings tab offers the restore to editors", () => {
  assert.match(app, /rsOpen\.onclick = \(\) => restoreAsOfDialog\(pid\)/);
  assert.match(app, /isRole\("editor"\)[\s\S]{0,900}Restore as of a date/);
  assert.match(app, /retentionCard\(\$\("retention-section"\), canEdit\)/);
});