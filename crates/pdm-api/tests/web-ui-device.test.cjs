// Desktop app sign-in in the web portal: the prompt opens only from ?device=, shows the app's name
// as plain text, approves through the approve route, and refuses through the deny route.
// Run with: node --test crates/pdm-api/tests/web-ui-device.test.cjs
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

// Lets the pending promises of the prompt run to their end.
const settle = async () => { for (let i = 0; i < 4; i++) await new Promise(r => setTimeout(r, 0)); };

// The portal's own calls for one prompt: the request, the dialog, the notices and the address bar.
function deviceEnv(choice){
  const calls = [], modals = [], notices = [];
  let replaced = null;
  const globals = {
    location: { search: "?device=bcdf-ghjk", pathname: "/", hash: "#/items" },
    history: { replaceState: (_, __, url) => { replaced = url; } },
    URLSearchParams, encodeURIComponent,
    api: async (method, url) => {
      calls.push(method + " " + url);
      if (method === "GET") return { user_code: "BCDF-GHJK", client: "<b>PC-7</b>", created_at: "x" };
      return { ok: true };
    },
    openModal: async (title, fields, submit, extraHtml) => {
      modals.push({ title, extraHtml, cancelLabel: submit.cancelLabel });
      // The dialog runs onSubmit when the user presses the submit button. Cancel resolves null.
      if (choice === null) return null;
      await submit.onSubmit({});
      return true;
    },
    toast: (message) => notices.push(message),
  };
  return { globals, calls, modals, notices, replaced: () => replaced };
}

test("no prompt opens without a ?device= code", async () => {
  const env = deviceEnv(true);
  env.globals.location = { search: "", pathname: "/", hash: "#/items" };
  const context = loadFunctions(["deviceSignInFromAddress", "deviceSignInPrompt"], env.globals);
  context.deviceSignInFromAddress();
  await settle();
  assert.deepEqual(env.calls, [], "no request is made");
  assert.deepEqual(env.modals, [], "no dialog opens");
  assert.equal(env.replaced(), null, "the address bar is not touched");
});

test("the prompt shows the app's name and code as plain text, and the code leaves the address bar", async () => {
  const env = deviceEnv(true);
  const context = loadFunctions(["esc", "deviceSignInFromAddress", "deviceSignInPrompt"], env.globals);
  context.deviceSignInFromAddress();
  await settle();
  assert.equal(env.replaced(), "/#/items", "the code leaves the address bar");
  assert.equal(env.calls[0], "GET /auth/device/bcdf-ghjk", "the prompt asks for the request by its code");
  assert.equal(env.modals.length, 1);
  assert.equal(env.modals[0].title, "Approve desktop sign-in?");
  assert.equal(env.modals[0].cancelLabel, "Refuse", "the second button refuses the sign-in");
  assert.match(env.modals[0].extraHtml, /Code: BCDF-GHJK/);
  assert.match(env.modals[0].extraHtml, /&lt;b&gt;PC-7&lt;\/b&gt;/, "the app's name is escaped, not shown as HTML");
  assert.doesNotMatch(env.modals[0].extraHtml, /<b>PC-7<\/b>/);
});

test("approve calls the approve route", async () => {
  const env = deviceEnv(true);
  const context = loadFunctions(["esc", "deviceSignInFromAddress", "deviceSignInPrompt"], env.globals);
  context.deviceSignInFromAddress();
  await settle();
  assert.deepEqual(env.calls, [
    "GET /auth/device/bcdf-ghjk",
    "POST /auth/device/BCDF-GHJK/approve",
  ]);
  assert.match(env.notices.join(" "), /signed in/);
});

test("refuse calls the deny route", async () => {
  const env = deviceEnv(null);
  const context = loadFunctions(["esc", "deviceSignInFromAddress", "deviceSignInPrompt"], env.globals);
  context.deviceSignInFromAddress();
  await settle();
  assert.deepEqual(env.calls, [
    "GET /auth/device/bcdf-ghjk",
    "POST /auth/device/BCDF-GHJK/deny",
  ]);
  assert.match(env.notices.join(" "), /refused/);
});
