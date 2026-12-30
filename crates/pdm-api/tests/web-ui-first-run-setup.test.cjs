// The portal's first-run setup page (card:64): a server with no accounts shows a setup form
// instead of sign-in; submitting it makes the organization and the first admin and signs the
// new admin straight in. Run with:
//   node --test crates/pdm-api/tests/web-ui-first-run-setup.test.cjs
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

// A stand-in element: classList add/remove/contains, hidden, value, textContent, focus, disabled.
function el(value){
  const classes = new Set();
  return {
    value: value || "",
    hidden: false,
    disabled: false,
    textContent: "",
    focused: false,
    classList: {
      add: c => classes.add(c),
      remove: c => classes.delete(c),
      contains: c => classes.has(c),
    },
    focus(){ this.focused = true; },
  };
}

function context(opts){
  opts = opts || {};
  const els = opts.els || {};
  // Every element the setup page touches, so the tests can set values before the first $ call.
  for (const id of ["login-view", "setup-view", "setup_password_label", "setup_code_f", "setup_org",
    "setup_name", "setup_email", "setup_password", "setup_project", "setup_code", "setup-msg", "setup-go"]) {
    if (!els[id]) els[id] = el();
  }
  els["setup-msg"].hidden = true;   // the error box starts hidden, as in the page
  const calls = { posts: [], toasts: [], workspace: 0, reloads: 0 };
  const c = loadFunctions(["setupStatusCheck", "showSetupView", "setupShowError", "setupSubmit"], {
    $: id => els[id] || (els[id] = el()),
    api: async (method, p, body) => {
      if (p === "/setup/status") return opts.status || { setup_needed: true, code_required: true, password_min_length: 8 };
      calls.posts.push({ method, p, body });
      if (opts.postError) throw opts.postError;
      return opts.postResult || { token: "pdm_abc", org: { id: "o1" }, user: { id: "u1", role: "admin" }, password_min_length: 8 };
    },
    toast: (m, kind, ms) => calls.toasts.push({ m, kind, ms }),
    enterWorkspace: () => { calls.workspace++; },
    localStorage: { setItem: (k, v) => calls.token = v },
    setTimeout: fn => fn(),
    location: { reload: () => calls.reloads++ },
    TOKEN: "",
    ME: null,
  });
  return { c, els, calls };
}

test("the setup page shows when the server has no accounts, and hides sign-in", () => {
  const { c, els } = context();
  c.showSetupView({ setup_needed: true, code_required: true, password_min_length: 8 });
  assert(els["login-view"].classList.contains("hidden"), "sign-in is hidden");
  assert(!els["setup-view"].classList.contains("hidden"), "the setup page shows");
  assert.equal(els["setup_password_label"].textContent, "Password (at least 8 characters)");
  assert.equal(els["setup_code_f"].hidden, false, "a guarded server asks for the code");
  assert(els["setup_org"].focused, "the first field has the focus");
});

test("an open setup page (PDM_SETUP_CODE=off) does not ask for a code, and the default rule is 4", () => {
  const { c, els } = context();
  c.showSetupView({ setup_needed: true, code_required: false });
  assert.equal(els["setup_code_f"].hidden, true, "no code field");
  assert.equal(els["setup_password_label"].textContent, "Password (at least 4 characters)");
});

test("a filled form posts the setup and signs the new admin in", async () => {
  const { c, els, calls } = context();
  els["setup_org"].value = " Acme ";
  els["setup_name"].value = "Sam Lee";
  els["setup_email"].value = "sam@acme.test";
  els["setup_password"].value = "s3kr3t!";
  els["setup_project"].value = "Frame redesign";
  els["setup_code"].value = "ABCD-2345-EFGH";
  els["setup_code_f"].hidden = false;
  await c.setupSubmit();
  assert.equal(calls.posts.length, 1);
  // The posted body, as JSON: the vm context builds it with its own prototypes.
  assert.equal(JSON.stringify(calls.posts[0].body), JSON.stringify({
    org: "Acme", name: "Sam Lee", email: "sam@acme.test", password: "s3kr3t!",
    project: "Frame redesign", code: "ABCD-2345-EFGH",
  }));
  assert.equal(calls.token, "pdm_abc", "the new session is kept");
  assert.equal(calls.workspace, 1, "the workspace opens");
  assert(els["setup-view"].classList.contains("hidden"), "the setup page closes");
});

test("an empty optional project is not sent, and an open page sends no code", async () => {
  const { c, els, calls } = context();
  els["setup_org"].value = "Acme";
  els["setup_name"].value = "Sam";
  els["setup_email"].value = "sam@acme.test";
  els["setup_password"].value = "s3kr3t!";
  els["setup_project"].value = "   ";
  els["setup_code_f"].hidden = true;
  await c.setupSubmit();
  assert.equal(calls.posts[0].body.project, null);
  assert.equal("code" in calls.posts[0].body, false, "no code on an open page");
});

test("a missing field is refused before any request", async () => {
  const { c, els, calls } = context();
  els["setup_org"].value = "Acme";
  els["setup_name"].value = "";
  await c.setupSubmit();
  assert.equal(calls.posts.length, 0, "nothing was posted");
  assert.equal(els["setup-msg"].hidden, false, "the page says what is missing");
  assert.equal(els["setup-msg"].textContent, "Please fill in every field.");
});

test("a setup that lost the race reloads the sign-in page", async () => {
  const err = new Error("this server is already set up — sign in instead");
  err.status = 409;
  const { c, els, calls } = context({ postError: err });
  els["setup_org"].value = "Acme";
  els["setup_name"].value = "Sam";
  els["setup_email"].value = "sam@acme.test";
  els["setup_password"].value = "s3kr3t!";
  await c.setupSubmit();
  assert.equal(calls.reloads >= 1, true, "the page reloads");
  assert.equal(calls.workspace, 0);
  assert.equal(calls.toasts.length, 1);
  assert(calls.toasts[0].m.includes("already set up"));
});

test("a refused setup shows the server's words and keeps the button usable", async () => {
  const err = new Error("that setup code is not right");
  err.status = 403;
  const { c, els } = context({ postError: err });
  els["setup_org"].value = "Acme";
  els["setup_name"].value = "Sam";
  els["setup_email"].value = "sam@acme.test";
  els["setup_password"].value = "s3kr3t!";
  els["setup_code_f"].hidden = false;
  await c.setupSubmit();
  assert.equal(els["setup-msg"].textContent, "that setup code is not right");
  assert.equal(els["setup-go"].disabled, false, "they can try the code again");
  assert(!els["setup-view"].classList.contains("hidden"), "the setup form stays for a new try");
});

test("the status check answers null when the server cannot be reached, so sign-in stays", async () => {
  // api throws for a server that is down; setupStatusCheck swallows it and answers null.
  const broken = loadFunctions(["setupStatusCheck"], {
    api: async () => { throw new Error("cannot reach the server"); },
  });
  assert.equal(await broken.setupStatusCheck(), null);
});