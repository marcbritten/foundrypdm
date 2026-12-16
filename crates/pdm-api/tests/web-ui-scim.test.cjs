// Leaver sync (SCIM) card on the admin page: the card shows only when
// GET /scim/status says enabled, lists the unlinked and uncovered accounts with their counts, says
// None for an empty list, escapes server text, and shows the two help lines exactly.
// Run with: node --test crates/pdm-api/tests/web-ui-scim.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

// Loads the named functions of app.js into a fresh vm context with the given globals.
function loadFunctions(names, globals){
  const context = vm.createContext(globals);
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing function " + name);
    const asyncStart = app.slice(start - 6, start) === "async " ? start - 6 : start;
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function |\n\/\/ ──/);
    vm.runInContext(app.slice(asyncStart, end < 0 ? app.length : start + end), context);
  }
  return context;
}

const HELP_UNLINKED = "Unlinked accounts come from the identity provider but match no company sign-in user here.";
const HELP_UNCOVERED = "These company sign-in users get no leaver sync. Check their email at the identity provider.";

const ENABLED = {
  enabled: true,
  unlinked: [
    { user_name: "jdoe", email: "jdoe@example.test", active: true },
    { user_name: "old.user", email: "old@example.test", active: false }
  ],
  uncovered: [
    { id: "u-7", email: "pat@example.test", display_name: "Pat Lee" }
  ]
};

// Card HTML for a status object, built the way viewAdmin builds it (the status is awaited first).
function cardFor(status){
  const ctx = loadFunctions(["esc", "scimLoadStatus", "scimCardHTML"], {
    api: async (m, url) => {
      assert.equal(m, "GET");
      assert.equal(url, "/scim/status");
      return status;
    }
  });
  return ctx.scimLoadStatus().then(st => ctx.scimCardHTML(st));
}

test("the card is empty when SCIM is disabled", async () => {
  assert.equal(await cardFor({ enabled: false }), "");
  assert.equal(await cardFor({}), "", "a reply without enabled is treated as off");
});

test("a failed status request shows nothing and logs nothing", async () => {
  const logs = [];
  const ctx = loadFunctions(["esc", "scimLoadStatus", "scimCardHTML"], {
    api: async () => { throw new Error("401 token=secret-value"); }
  });
  const origLog = console.log, origErr = console.error, origWarn = console.warn;
  console.log = (...a) => logs.push(a); console.error = (...a) => logs.push(a); console.warn = (...a) => logs.push(a);
  try {
    const st = await ctx.scimLoadStatus();
    assert.equal(st, null);
    assert.equal(ctx.scimCardHTML(st), "");
  } finally {
    console.log = origLog; console.error = origErr; console.warn = origWarn;
  }
  assert.equal(logs.length, 0);
});

test("the card shows both lists, the counts and the exact help lines when enabled", async () => {
  const html = await cardFor(ENABLED);
  assert.match(html, /<h2 class='sec'>Leaver sync \(SCIM\)<\/h2>/);
  assert.match(html, /Unlinked accounts \(2\)/);
  assert.match(html, /Company sign-in users not covered \(1\)/);
  assert.ok(html.includes(HELP_UNLINKED), "unlinked help line");
  assert.ok(html.includes(HELP_UNCOVERED), "uncovered help line");
  assert.match(html, /<td>jdoe<\/td><td>jdoe@example\.test<\/td><td>Active<\/td>/);
  assert.match(html, /<td>old\.user<\/td><td>old@example\.test<\/td><td>Inactive<\/td>/);
  assert.match(html, /<td>Pat Lee<\/td><td>pat@example\.test<\/td>/);
  assert.doesNotMatch(html, /None/, "no empty-list text when both lists have rows");
});

test("an empty list says None and its count is 0", async () => {
  const html = await cardFor({ enabled: true, unlinked: [], uncovered: [] });
  assert.match(html, /Unlinked accounts \(0\)/);
  assert.match(html, /not covered \(0\)/);
  assert.equal(html.split("<p class='dim'>None</p>").length - 1, 2, "None under each empty list");
  assert.doesNotMatch(html, /<table/);
});

test("a missing list counts as empty", async () => {
  const html = await cardFor({ enabled: true });
  assert.match(html, /Unlinked accounts \(0\)/);
  assert.match(html, /not covered \(0\)/);
});

test("server text is escaped in the card", async () => {
  const html = await cardFor({
    enabled: true,
    unlinked: [{ user_name: "<img src=x onerror=alert(1)>", email: "\"a\"<b>@example.test", active: true }],
    uncovered: [{ id: "u-1", email: "x@example.test", display_name: "<script>alert(2)</script>" }]
  });
  assert.doesNotMatch(html, /<img/);
  assert.doesNotMatch(html, /<script/);
  assert.match(html, /&lt;img src=x onerror=alert\(1\)&gt;/);
  assert.match(html, /&lt;script&gt;alert\(2\)&lt;\/script&gt;/);
  assert.match(html, /&quot;a&quot;&lt;b&gt;@example\.test/);
});

// viewAdmin wires the card in: hidden when the status is off, shown with both lists when it is on.
async function adminHTML(status){
  const els = new Map();
  const $ = id => {
    if (!els.has(id)) els.set(id, { id, hidden: false, disabled: false, textContent: "", value: "", onclick: null });
    return els.get(id);
  };
  const v = { innerHTML: "", querySelectorAll: () => [] };
  const ctx = loadFunctions(["esc", "viewAdmin", "scimLoadStatus", "scimCardHTML", "releaseMessagesLoad", "releaseMessagesHTML", "wireReleaseMessages", "rmKindName", "rmSecretName", "rmStatusName", "rmEndpointUrl"], {
    $, v, isRole: () => true, myName: () => "Admin", ME: { user: { role: "admin" } },
    SSO_ON: false, USERS: [], UMAP: {}, ssoLoadConfig: async () => null,
    usersTable: () => "", auditTable: () => "", themePickerHTML: () => "", wireThemePicker: () => {},
    userAv: () => "", fmtDate: () => "", actorName: () => "",
    addUser() {}, inviteUser() {}, go() {}, giveToken() {}, resetPassword() {}, editUser() {},
    toggleUserActive() {}, toggleHostAdmin() {}, unlockSignIn() {}, passwordLink() {}, ssoUseCompany() {},
    ssoConfirmLink() {}, ssoRemoveLink() {},
    api: async (m, url) => {
      if (url === "/scim/status") return status;
      if (url === "/users") return { users: [] };
      if (url === "/settings/mail") return { configured: true };
      return {};
    }
  });
  await ctx.viewAdmin(v);
  return v.innerHTML;
}

test("the admin page hides the card when SCIM is disabled", async () => {
  const html = await adminHTML({ enabled: false });
  assert.doesNotMatch(html, /Leaver sync \(SCIM\)/);
});

test("the admin page shows the card with both lists when SCIM is enabled", async () => {
  const html = await adminHTML(ENABLED);
  assert.match(html, /Leaver sync \(SCIM\)/);
  assert.match(html, /Unlinked accounts \(2\)/);
  assert.ok(html.includes(HELP_UNCOVERED));
});
