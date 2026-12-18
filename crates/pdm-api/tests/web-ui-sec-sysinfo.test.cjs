// Run with: node --test crates/pdm-api/tests/web-ui-sec-sysinfo.test.cjs
// The System page shows what describes the whole server only to host admins; everyone else
// gets the build, CAD CLI version, GPU policy and their own organization's counts, and
// "Only a host admin can see ..." where the rest would be. Each bundled tool's card carries
// the Install switch, the repository field, the version menu and the buttons: a host admin
// changes them, everyone else reads. A field an env var locks shows the variable's name.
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

const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&":"&amp;", "<":"&lt;", ">":"&gt;", '"':"&quot;", "'":"&#39;" }[c]));
const own = { projects:3, items:7, files:9, revisions:2 };

// One bundled tool's GET answer, as the server returns it.
const tool = (over) => Object.assign({
  enabled: true, repo: "upstream/tool", version: "latest", default_repo: "upstream/tool",
  locked_by_env: { repo: null, version: null }, auto_update_env_off: false,
  versions: [{ value: "latest", label: "Latest stable (1.0)" }, { value: "v0.9", label: "Pinned 0.9" }],
  provenance: { channel: "latest", tag: "v1.0", marker: "v1.0", repo: "upstream/tool" },
  needs_install: false, installed: "1.0", latest: "v1.0", update_available: false,
}, over);

const answers = {
  org: {
    host_details:false, pdm:{ version:"9.9.9", build:"T-1", update_available:true, latest:"9.9.10" }, solidcraft_cli:{ present:true, version:"cli 1.2.3" },
    gpu:{ policy:"auto" }, counts:own,
  },
  host: {
    host_details:true, pdm:{ version:"9.9.9", build:"T-1", update_available:true, latest:"9.9.10", releases_url:"https://updates.example/rel" },
    solidcraft_cli:{ present:true, version:"cli 1.2.3", path:"/opt/bin/cad-cli" },
    gpu:{ policy:"auto", survey:{ lands_on:"Test adapter", backends:["vulkan"] } },
    postgres:{ version:"PostgreSQL 16", ok:true },
    storage:{ kind:"local", local_path:"/var/lib/pdm/blobs",
      vault_check:{ path:"/var/lib/pdm/blobs", ok:false, checks:[
        { name:"permissions", status:"pass", detail:"the folder exists and can be listed" },
        { name:"writes", status:"fail", detail:"writing a probe file failed: read-only file system" },
        { name:"sync_compat", status:"warn", detail:"2 cloud-sync trace(s) among 40 entries" } ] } },
    uptime_seconds:90,
    // The worker registry: the local worker takes every kind; a remote one
    // (another server or container) took the two heavy kinds and stopped beating.
    workers:[
      { name:"pdm-worker", kinds:[], build:"V.01-101", host:"orion", last_seen:new Date(Date.now() - 2000).toISOString(), online:true, running:2 },
      { name:"spark-worker", kinds:["cad.solidcraft", "onshape.import"], build:"V.01-101", host:"spark", last_seen:new Date(Date.now() - 120000).toISOString(), online:false, running:0 },
    ],
    counts:{ organizations:4, users:12, ...own },
  },
};

// The tool answers per kind. `locked` marks a deployment whose env var locks the
// Dutchman repository and version.
function toolAnswers(kind, locked){
  const host = kind === "host";
  const dm = tool({
    repo: "dutchman-cad/dutchman",
    locked_by_env: locked ? { repo: "PDM_DUTCHMAN_REPO", version: "PDM_DUTCHMAN_CHANNEL" } : { repo: null, version: null },
    path: host ? "/opt/bin/dm" : null,
    settings: { channel: "latest" },
    channels: [{ value: "latest", label: "Latest" }],
    // The org view shows the on-demand note instead of a version.
    installed: host ? "1.0" : null,
  });
  if (locked){ dm.version = "nightly"; dm.provenance.channel = "nightly"; }
  return {
    "/settings/cad-cli": tool({ repo: "tangency-labs/solidcraft", default_repo: "tangency-labs/solidcraft",
      installed: "cli 1.2.3", path: host ? "/opt/bin/cad-cli" : null, latest: host ? "cli 9" : null }),
    "/settings/solidcraft-web": tool({ repo: "tangency-labs/solidcraft", default_repo: "tangency-labs/solidcraft",
      dir: host ? "/opt/pdm/portal/editors/solidcraft" : null, installed: host ? "0.40.1" : null }),
    "/settings/dutchman": dm,
    "/settings/artcraft": { editors: [
      tool({ tool: "pdfcraft", app: "pdfcraft", name: "PdfCraft", repo: "storytold/pdfcraft", default_repo: "storytold/pdfcraft",
        dir: host ? "/opt/pdm/portal/editors/pdfcraft" : null, installed: host ? "0.15.0" : null }),
      tool({ tool: "cadcraft", app: "cadcraft", name: "CadCraft", repo: "storytold/cadcraft", default_repo: "storytold/cadcraft",
        dir: host ? "/opt/pdm/portal/editors/cadcraft" : null, installed: host ? "0.14.0" : null }),
    ] },
  };
}

async function renderSystem(kind, meHost, locked, overrides = {}){
  const v = { innerHTML:"" }, els = {}, calls = [];
  const tools = toolAnswers(kind, locked);
  const ctx = loadFunctions(["viewSystem", "vaultCheckLine", "vaultCheckDetails", "isHostAdmin", "hostOnlyNote", "hostSeeNote", "fmtUptime", "fmtAgo"], {
    ME:{ host_admin:meHost === undefined ? kind === "host" : meHost, user:{ role:"admin", active:true } }, esc, toast(){},
    confirm: () => true,
    $:id => (els[id] = els[id] || {}),
    api: async (method, url, body) => {
      calls.push({ method, url, body });
      if (url === "/system-info") return answers[kind];
      if (tools[url]) return tools[url];
      if (/\/settings\/tools\/[^/]+\/versions$/.test(url)) {
        return { versions: [{ value: "latest", label: "Latest stable" }, { value: "nightly", label: "Nightly" }] };
      }
      return {};
    },
    ...overrides,
  });
  ctx.viewSystem(v);
  for (let i = 0; i < 20 && !v.innerHTML.includes("Counts"); i++) await new Promise(r => setImmediate(r));
  return { html: v.innerHTML, els, calls };
}

test("an org admin, editor or viewer sees the build and own counts, not the server", async () => {
  const { html } = await renderSystem("org");
  for (const kept of ["T-1", "Projects (this organization)", ">7<", "Policy"])
    assert.ok(html.includes(kept), "keeps " + kept);
  for (const hidden of ["PostgreSQL", "Object storage", "Organizations", "Users<", "Uptime", "Binary path", "Lands on",
                        "Test adapter", "/opt/bin", "GitHub latest", "<a href='https://updates", "pdm-repo-edit"])
    assert.ok(!html.includes(hidden), "hides " + hidden);
  assert.ok(html.includes("available 9.9.10"), "says an update exists, without the link");
  assert.ok(html.includes("Not installed. The server gets it when a job needs it."), "Dutchman state without the path");
  // Where the bundled tools come from: the release repos are public, so everyone sees them.
  assert.ok(html.includes("Repository"), "shows the Repository fields");
  for (const shown of ["github.com/tangency-labs/solidcraft", "github.com/dutchman-cad/dutchman",
                       "github.com/storytold/pdfcraft", "github.com/storytold/cadcraft"])
    assert.ok(html.includes(shown), "shows " + shown);
  assert.doesNotMatch(html, /Repository<\/td><td class='mono'><a href='https:\/\/updates/,
    "no PDM release-host row without the host admin's releases_url");
  assert.match(html, /Infrastructure<\/h2><p class='dim host-only'>Only a host admin can see this\.<\/p>/);
  assert.match(html, /Only a host admin can see which hardware the renderer uses\./);
  assert.match(html, /Only a host admin can see which workers claim jobs and where they run\./);
  assert.match(html, /Only a host admin can see the server-wide counts\./);
  // The tool controls are there but read-only: no repo save/reset (host admin
  // controls), and the install/remove buttons are disabled.
  for (const id of ["cli-repo-save", "cli-repo-reset", "dm-repo-save", "scweb-repo-save",
                    "craft-pdfcraft-repo-save"])
    assert.ok(!html.includes("id='" + id + "'"), "org admin has no " + id);
  for (const id of ["cli-install-btn", "cli-remove-btn"])
    assert.match(html, new RegExp("id='" + id + "'[^>]* disabled"), id + " disabled");
  // The registry itself stays out of the org view, even the worker names.
  assert.ok(!html.includes("pdm-worker") && !html.includes("spark-worker"), "no worker rows for an org admin");
});

test("a host admin sees everything and no 'can see' notes", async () => {
  const { html } = await renderSystem("host");
  for (const shown of ["PostgreSQL 16", "Object storage", "Organizations", ">12<", "Uptime", "Binary path", "/opt/bin/cad-cli",
                       "/opt/bin/dm", "Test adapter", "GitHub latest", "<a href='https://updates.example/rel'", "pdm-repo-edit",
                       "github.com/tangency-labs/solidcraft", "github.com/dutchman-cad/dutchman",
                       "github.com/storytold/pdfcraft", "github.com/storytold/cadcraft",
                       "Reset to upstream", "Install now", "Remove installed files",
                       // The vault folder and its check (System › Infrastructure).
                       "Vault folder", "/var/lib/pdm/blobs", "Vault check", "1 problem",
                       "[FAIL] writes — writing a probe file failed: read-only file system",
                       "[WARN] sync_compat", "Check vault folder"])
    assert.ok(html.includes(shown), "shows " + shown);
  // The worker registry: the local worker with every kind, the remote one with
  // its two kinds, its build and host, and the stopped one marked offline.
  assert.ok(html.includes("Workers"), "has the Workers card");
  assert.ok(html.includes("pdm-worker") && html.includes("spark-worker"), "lists both workers");
  assert.ok(html.includes("every job kind"), "an empty kind list reads as every job kind");
  assert.ok(html.includes("cad.solidcraft, onshape.import"), "lists the remote worker's kinds");
  assert.ok(html.includes("2 running"), "shows the running count");
  assert.ok(html.includes(">online<") && html.includes(">offline<"), "shows the online state");
  assert.ok(html.includes("V.01-101") && html.includes("spark"), "shows the build and the host");
  assert.doesNotMatch(html, /id='(cli-upd|dm-upd|scweb-upd)' class='primary' disabled/);
  assert.doesNotMatch(html, /Only a host admin can see/);
  // The Install switch, repository field and version menu of every tool.
  for (const key of ["cli", "dm", "scweb", "craft-pdfcraft", "craft-cadcraft"]){
    assert.match(html, new RegExp("id='" + key + "-install'"), key + " install switch");
    assert.match(html, new RegExp("id='" + key + "-repo'"), key + " repository field");
    assert.match(html, new RegExp("id='" + key + "-version'"), key + " version menu");
    assert.match(html, new RegExp("id='" + key + "-install-btn'"), key + " install button");
  }
  // The version menu carries the server's list, the current version selected.
  assert.match(html, /<option value='latest' selected>Latest stable \(1\.0\)<\/option>/);
  assert.match(html, /<option value='v0\.9'>Pinned 0\.9<\/option>/);
  // Every tool card warns that the server runs binaries from its repository.
  assert.equal(
    (html.match(/The server downloads and runs binaries from this repository\./g) || []).length,
    5,
    "one warning per tool card"
  );
});

test("the vault check cell follows the report, and missing reports say so", async () => {
  const ctx = loadFunctions(["vaultCheckLine", "vaultCheckDetails"], { esc });
  assert.match(ctx.vaultCheckLine(null), /not run yet/);
  assert.equal(ctx.vaultCheckDetails(null), "");
  const ok = { ok:true, checks:[{ name:"writes", status:"pass", detail:"fine" }] };
  assert.match(ctx.vaultCheckLine(ok), />OK</);
  assert.equal(ctx.vaultCheckDetails(ok), "");
  const bad = { ok:false, checks:[
    { name:"writes", status:"fail", detail:"read-only file system" },
    { name:"sync_compat", status:"warn", detail:"2 cloud-sync trace(s)" } ] };
  assert.match(ctx.vaultCheckLine(bad), />1 problem</);
  const detail = ctx.vaultCheckDetails(bad);
  assert.match(detail, /\[FAIL\] writes — read-only file system/);
  assert.match(detail, /\[WARN\] sync_compat — 2 cloud-sync trace\(s\)/);
  assert.ok(!detail.includes("writes\", status"), "the report's own shape never leaks into the page");
});

test("the page follows the server's answer, not the browser's idea of the role", async () => {
  // A stale ME that still says host admin reveals nothing the server left out and does not
  // offer the host admin's controls.
  const { html } = await renderSystem("org", true);
  assert.match(html, /Infrastructure<\/h2><p class='dim host-only'>Only a host admin can see this\.<\/p>/);
  for (const id of ["cli-install-btn", "dm-install-btn", "scweb-install-btn"])
    assert.match(html, new RegExp("id='" + id + "' class='primary' disabled>"), id);
  for (const key of ["cli", "dm", "scweb", "craft-pdfcraft", "craft-cadcraft"]){
    assert.match(html, new RegExp("id='" + key + "-install'[^>]* disabled"), key + " install switch");
    assert.match(html, new RegExp("id='" + key + "-repo'[^>]* disabled"), key + " repository field");
    assert.match(html, new RegExp("id='" + key + "-version'[^>]* disabled"), key + " version menu");
  }
  assert.equal((html.match(/Only a host admin can change this/g) || []).length, 4);
});

test("an env var locks its field and the panel names the variable", async () => {
  const { html } = await renderSystem("host", true, true);
  // The repository and version fields are disabled with the variable's name …
  assert.match(html, /id='dm-repo'[^>]* disabled title='PDM_DUTCHMAN_REPO locks the repository'/);
  assert.match(html, /id='dm-version'[^>]* disabled title='PDM_DUTCHMAN_CHANNEL locks the version'/);
  assert.match(html, /PDM_DUTCHMAN_REPO locks this for this deployment/);
  assert.match(html, /PDM_DUTCHMAN_CHANNEL locks this for this deployment/);
  // … and there is no way to save a repo for that tool.
  assert.ok(!html.includes("id='dm-repo-save'"), "no repo save under the lock");
  assert.ok(!html.includes("id='dm-repo-reset'"), "no repo reset under the lock");
  // The other tools keep their controls.
  assert.ok(html.includes("id='cli-repo-save'"), "CLI repo still saveable");
});

test("an env opt-out keeps the saved Install state visible and blocks the download", async () => {
  const v = { innerHTML:"" }, els = {};
  const tools = toolAnswers("host", false);
  // The deployment opts the CAD CLI's downloads out (PDM_CLI_UPDATE=0); the
  // saved record stays on.
  tools["/settings/cad-cli"] = Object.assign({}, tools["/settings/cad-cli"], {
    auto_update_env_off: true, update_env: "PDM_CLI_UPDATE",
  });
  const ctx = loadFunctions(["viewSystem", "vaultCheckLine", "vaultCheckDetails", "isHostAdmin", "hostOnlyNote", "hostSeeNote", "fmtUptime", "fmtAgo"], {
    ME:{ host_admin:true, user:{ role:"admin", active:true } }, esc, toast(){},
    confirm: () => true,
    $:id => (els[id] = els[id] || {}),
    api: async (method, url) => {
      if (url === "/system-info") return answers.host;
      if (tools[url]) return tools[url];
      if (/\/settings\/tools\/[^/]+\/versions$/.test(url)) {
        return { versions: [{ value: "latest", label: "Latest stable" }] };
      }
      return {};
    },
  });
  ctx.viewSystem(v);
  for (let i = 0; i < 20 && !v.innerHTML.includes("Counts"); i++) await new Promise(r => setImmediate(r));
  const html = v.innerHTML;
  // The Install switch shows the saved record (on) and the env var locks it …
  assert.match(html, /id='cli-install'[^>]* checked[^>]* disabled/, "saved state, locked");
  assert.match(html, /PDM_CLI_UPDATE keeps this deployment from downloading the tool/);
  // … and "Install now" is disabled with the variable's name, as the server refuses it.
  assert.match(
    html,
    /id='cli-install-btn'[^>]* disabled title='PDM_CLI_UPDATE keeps this deployment from downloading the tool'/
  );
  // The other tools keep their Install now buttons.
  assert.match(html, /id='dm-install-btn' class='primary'>/, "other tools unaffected");
});

test("saving the repository sends the typed value and reloads the version menu", async () => {
  const { html, els, calls } = await renderSystem("host");
  assert.ok(html.includes("id='cli-repo-save'"));
  // The input element exists in the real DOM; the mock creates elements on demand.
  els["cli-repo"] = { value: " fork/solidcraft " };
  await els["cli-repo-save"].onclick();
  const put = calls.find(c => c.method === "PUT" && c.url === "/settings/tools/cad-cli");
  assert.ok(put, "PUT /settings/tools/cad-cli sent");
  // The body comes from the page's realm: compare its JSON.
  assert.equal(JSON.stringify(put.body), JSON.stringify({ repo: "fork/solidcraft" }), "the typed repo, trimmed");
  // The version menu is then reloaded from the new repo.
  const vers = calls.find(c => c.method === "GET" && c.url === "/settings/tools/cad-cli/versions");
  assert.ok(vers, "versions reloaded after the repo save");
});

test("the Install switch and the version menu PUT their field", async () => {
  const { els, calls } = await renderSystem("host");
  els["cli-install"].checked = false;
  await els["cli-install"].onchange();
  assert.equal(JSON.stringify(calls.find(c => c.url === "/settings/tools/cad-cli" && c.method === "PUT").body),
    JSON.stringify({ enabled: false }), "install off");
  els["dm-version"].value = "nightly";
  await els["dm-version"].onchange();
  assert.equal(JSON.stringify(calls.find(c => c.url === "/settings/tools/dutchman" && c.method === "PUT").body),
    JSON.stringify({ version: "nightly" }), "version picked");
  // Install now and remove go to the tool's endpoints.
  await els["scweb-install-btn"].onclick();
  assert.ok(calls.some(c => c.method === "POST" && c.url === "/settings/tools/solidcraft-web/install"), "install now");
  await els["craft-cadcraft-remove-btn"].onclick();
  assert.ok(calls.some(c => c.method === "DELETE" && c.url === "/settings/tools/cadcraft/files"), "remove files");
});

test("a refused repo keeps the typed value and shows the error", async () => {
  const v = { innerHTML:"" }, els = {};
  let refused = false;
  const ctx = loadFunctions(["viewSystem", "vaultCheckLine", "vaultCheckDetails", "isHostAdmin", "hostOnlyNote", "hostSeeNote", "fmtUptime", "fmtAgo"], {
    ME:{ host_admin:true, user:{ role:"admin", active:true } }, esc, toast(){}, confirm: () => true,
    $:id => (els[id] = els[id] || {}),
    api: async (method, url, body) => {
      if (url === "/system-info") return answers.host;
      if (method === "PUT" && url === "/settings/tools/cad-cli"){
        refused = true;
        const err = new Error("repository fork/solidcraft not found on GitHub");
        throw err;
      }
      if (/\/settings\/(cad-cli|dutchman|solidcraft-web|artcraft)$/.test(url)) return toolAnswers("host")[url];
      return {};
    },
  });
  ctx.viewSystem(v);
  for (let i = 0; i < 20 && !v.innerHTML.includes("Counts"); i++) await new Promise(r => setImmediate(r));
  els["cli-repo"] = { value: "fork/solidcraft" };
  await els["cli-repo-save"].onclick();
  assert.ok(refused, "the save was sent");
  // The input keeps what was typed and the button is usable again.
  assert.equal(els["cli-repo"].value, "fork/solidcraft");
  assert.equal(els["cli-repo-save"].disabled, false);
});
test("a host admin can submit a new release repository and refresh the System page", async () => {
  const requests = [];
  const tools = toolAnswers("host", false);
  let pdm = { ...answers.host.pdm, repo_override:"team/old", default_repo:"team/default" };
  const { els } = await renderSystem("host", true, false, {
    openModal: async (title, fields, options) => {
      assert.equal(fields[0].value, "team/old");
      assert.equal(fields[0].placeholder, "team/default");
      return options.onSubmit({ repo:"team/new" });
    },
    api: async (method, url, body) => {
      requests.push({ method, url, body });
      if (method === "PUT" && url === "/settings/pdm-release-repo") {
        pdm = { ...pdm, repo_override:body.repo, releases_url:"https://updates.example/team/new/releases" };
        return { ok:true };
      }
      if (url === "/system-info") return { ...answers.host, pdm };
      if (tools[url]) return tools[url];
      if (/\/settings\/tools\/[^/]+\/versions$/.test(url)) {
        return { versions: [{ value: "latest", label: "Latest stable" }] };
      }
      return {};
    },
  });
  await els["pdm-repo-edit"].onclick();
  assert.deepEqual(requests.filter(r => r.method === "PUT").map(r => [r.url, r.body.repo]), [
    ["/settings/pdm-release-repo", "team/new"],
  ]);
  assert.equal(requests.filter(r => r.url === "/system-info").length, 2);
});
