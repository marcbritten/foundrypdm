// The minimum password length in the portal's password fields comes from the server
// (`password_min_length` in the answers of /me, /auth/login and /auth/password-link/check). With no
// answer, the portal uses 4, the server's default.
// Run with: node --test crates/pdm-api/tests/web-ui-password-min.test.cjs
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

test("the Add user form shows the minimum from the server's answer (4 without one)", async () => {
  for (const [me, want] of [[{ password_min_length: 8 }, 8], [{}, 4]]){
    const shown = [];
    const c = loadFunctions(["pwMin", "addUser"], {
      ME: me, SSO_ON: false, roleOptions: () => [],
      openModal: async (title, fields) => { shown.push(fields); return null; },
    });
    await c.addUser();
    const pw = shown[0].find(f => f.id === "password");
    assert.equal(pw.label, "Password (at least " + want + " characters)");
  }
});

test("the password link page shows at least 8 when the server reports 8", async () => {
  const labels = [];
  const c = loadFunctions(["linkPost", "passwordLinkPage"], {
    JSON, Error,
    fetch: async () => ({ ok:true, status:200, json: async () => ({ email:"new@example.test", purpose:"reset", password_min_length:8 }) }),
    openModal: async (title, fields) => { labels.push(fields[0].label); return null; },
    toast: () => {}, $: () => null,
  });
  assert.equal(await c.passwordLinkPage("tok123"), "cancelled");
  assert.equal(labels[0], "New password (at least 8 characters)");
});
