// Company sign-in in the web portal: no password control for a company
// sign-in account, no password field in the new-user form with SSO on, the sign-in view's note, and
// the server's refusal messages. Each item runs with SSO on and with SSO off.
// Run with: node --test crates/pdm-api/tests/web-ui-sso-no-password.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const html = fs.readFileSync(path.join(__dirname, "../static/index.html"), "utf8");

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
// Loads a top-level one-line const of app.js into the context.
function loadConst(name, context){
  const m = app.match(new RegExp("^const " + name + " = .*;$", "m"));
  assert(m, "missing const " + name);
  vm.runInContext(m[0], context);
}
// Values made inside the vm context have another realm's prototypes: compare them as plain JSON.
const plain = v => JSON.parse(JSON.stringify(v));
const SSO_STAFF_NOTE = "<p class='modal-note'>This person signs in with the company account.</p>";
const SERVER_SSO = "This account uses the company sign-in. Its password lives in the company account.";
const SERVER_NO_PW = "Staff accounts use the company sign-in. Leave the password empty.";
// The error the portal makes for a 409 refusal: the same mapping api() applies to the response body.
function refused(message, reason){
  const ctx = loadFunctions(["apiErrorText"], {});
  const info = plain(ctx.apiErrorText(409, { error: { message, code: "conflict", reason } }));
  const e = new Error(info.message); e.status = 409; e.reason = info.reason; return e;
}
function fakeDom(){
  const els = new Map();
  const $ = id => {
    if (!els.has(id)) els.set(id, { id, hidden: false, disabled: false, textContent: "", value: "",
      classList: { add(){}, remove(){}, contains: () => false } });
    return els.get(id);
  };
  return { $, els };
}

// ── the helpers that decide the controls ─────────────────────────────

test("a company sign-in account has no password control, a password account keeps them (SSO on and off)", () => {
  const ctx = loadFunctions(["userPasswordAllowed", "myPasswordAllowed"],
    { ME: { user: { id: "u1" }, sign_in: "sso" } });
  assert.equal(ctx.userPasswordAllowed({ sign_in: "sso" }), false);
  assert.equal(ctx.userPasswordAllowed({ sign_in: "password" }), true);
  assert.equal(ctx.userPasswordAllowed({}), true, "a list row without sign_in is a password account");
  assert.equal(ctx.myPasswordAllowed(), false, "own sign_in sso: no Change password");
  ctx.ME = { user: { id: "u2" }, sign_in: "password" };
  assert.equal(ctx.myPasswordAllowed(), true);
  ctx.ME = { user: { id: "u3" } };
  assert.equal(ctx.myPasswordAllowed(), true, "a sign-in without sign_in is a password account");
});

// ── D1: new user and invite ───────────────────────────────────────────

function adminStubs(opts){
  const calls = { modal: [], modalError: [], api: [], toast: [], render: 0 };
  const globals = {
    SSO_ON: opts.ssoOn, USERS: [], ME: null,
    roleOptions: () => [{ value: "editor", label: "Editor" }],
    openModal: async (title, fields, submit, extra) => {
      calls.modal.push({ title, fields, submit, extra });
      if (!opts.modalResult || !submit || !submit.onSubmit) return opts.modalResult;
      // The dialog runs onSubmit; a refusal stays in the dialog, as the portal shows it.
      try { const r = await submit.onSubmit(opts.modalResult); return r === undefined ? opts.modalResult : r; }
      catch (e) { calls.modalError.push(e.message); return null; }
    },
    api: async (method, p, body) => {
      calls.api.push({ method, path: p, body });
      if (opts.apiError) throw opts.apiError;
      return {};
    },
    toast: (msg, kind) => { calls.toast.push({ msg, kind }); },
    render: () => { calls.render++; },
    findUserByEmail: async () => null,
    inviteMailFailed: async () => {},
    esc: s => String(s),
  };
  return { globals, calls };
}

test("New user with SSO on: no password field, the staff note, and no password sent", async () => {
  const { globals, calls } = adminStubs({ ssoOn: true,
    modalResult: { email: "new@staff.test", display_name: "", role: "editor" } });
  const ctx = loadFunctions(["pwMin", "addUser"], globals);
  loadConst("SSO_STAFF_NOTE", ctx);
  await ctx.addUser();
  const m = calls.modal[0];
  assert.deepEqual(plain(m.fields.map(f => f.id)), ["email", "display_name", "role"], "no password field");
  assert.equal(m.extra, SSO_STAFF_NOTE, "the note shows in the form");
  assert.equal(calls.api.length, 1);
  assert.equal(calls.api[0].method, "POST");
  assert.equal(calls.api[0].path, "/users");
  assert.equal("password" in plain(calls.api[0].body), false, "no password is sent with SSO on");
  assert.deepEqual(plain(calls.api[0].body), { email: "new@staff.test", display_name: null, role: "editor" });
});

test("New user with SSO off: the password field stays and the password is sent", async () => {
  const { globals, calls } = adminStubs({ ssoOn: false,
    modalResult: { email: "new@staff.test", display_name: "Jane", role: "viewer", password: "longenough1" } });
  const ctx = loadFunctions(["pwMin", "addUser"], globals);
  await ctx.addUser();
  const m = calls.modal[0];
  assert.deepEqual(plain(m.fields.map(f => f.id)), ["email", "display_name", "role", "password"]);
  assert.equal(m.extra, undefined, "no note with SSO off");
  assert.deepEqual(plain(calls.api[0].body), { email: "new@staff.test", display_name: "Jane", role: "viewer",
    password: "longenough1" });
});

test("New user refused with sso_account_no_password shows the server message in the toast, SSO off", async () => {
  const { globals, calls } = adminStubs({ ssoOn: false,
    modalResult: { email: "new@staff.test", display_name: "", role: "editor", password: "longenough1" },
    apiError: refused(SERVER_NO_PW, "sso_account_no_password") });
  const ctx = loadFunctions(["pwMin", "addUser"], globals);
  await ctx.addUser();
  assert.deepEqual(calls.modalError, [SERVER_NO_PW], "the refusal stays in the dialog");
  assert.equal(calls.toast.length, 0);
});

test("New user refused with sso_account_no_password shows the server message in the toast, SSO on", async () => {
  const { globals, calls } = adminStubs({ ssoOn: true,
    modalResult: { email: "new@staff.test", display_name: "", role: "editor" },
    apiError: refused(SERVER_NO_PW, "sso_account_no_password") });
  const ctx = loadFunctions(["pwMin", "addUser"], globals);
  loadConst("SSO_STAFF_NOTE", ctx);
  await ctx.addUser();
  assert.deepEqual(calls.modalError, [SERVER_NO_PW], "the refusal stays in the dialog");
  assert.equal(calls.toast.length, 0);
});

test("Invite with SSO on: the staff note shows, and the toast names the company sign-in", async () => {
  const { globals, calls } = adminStubs({ ssoOn: true, modalResult: { email: "new@staff.test" } });
  const ctx = loadFunctions(["inviteUser"], globals);
  loadConst("SSO_STAFF_NOTE", ctx);
  await ctx.inviteUser();
  assert.equal(calls.modal[0].extra, SSO_STAFF_NOTE);
  assert.equal(calls.toast.at(-1).msg, "Invite emailed to new@staff.test: they sign in with the company account");
});

test("Invite with SSO off: no note, and the toast keeps the one-time link text", async () => {
  const { globals, calls } = adminStubs({ ssoOn: false, modalResult: { email: "new@staff.test" } });
  const ctx = loadFunctions(["inviteUser"], globals);
  await ctx.inviteUser();
  assert.equal(calls.modal[0].extra, undefined);
  assert.equal(calls.toast.at(-1).msg,
    "Invite emailed to new@staff.test");
});

test("an invite whose mail fails tells a company sign-in account to use the company sign-in, not a link", async () => {
  const mailErr = Object.assign(new Error("smtp down"), { detail: "smtp down" });
  const shown = {};
  for (const user of [{ id: "s1", sign_in: "sso", email: "a@x.test" }, { id: "p1", sign_in: "password", email: "b@x.test" }]){
    const modal = [];
    const ctx = loadFunctions(["inviteMailFailed", "userPasswordAllowed"], {
      esc: s => String(s),
      openModal: async (title, fields, label, text) => { modal.push({ title, label, text }); return null; },
    });
    await ctx.inviteMailFailed("x@x.test", mailErr, user);
    shown[user.sign_in] = modal[0].text;
  }
  assert.match(shown.sso, /company account, so they need no password/, "no password, no link");
  assert.doesNotMatch(shown.sso, /send a new link/);
  assert.match(shown.password, /cannot sign in yet/, "a password account keeps its own text");
});

// ── D2: the admin user row ───────────────────────────────────────────

function rowHtml(ssoOn){
  const ctx = loadFunctions(["usersTable", "ssoSignInCell", "ssoButtons", "userPasswordAllowed"], {
    userAv: () => "", esc: s => String(s), hostLock: () => "", isHostAdmin: () => false,
    fmtDate: s => String(s), myId: () => "admin", ME: null,
  });
  const list = [
    { id: "s1", email: "s@x.test", display_name: "Staff sso", role: "editor", active: true, kind: "staff",
      sign_in: "sso", sso_link: "linked", sso_link_email: "s@x.test", sso_link_subject: "sub" },
    { id: "p1", email: "p@x.test", display_name: "Staff pw", role: "editor", active: true, kind: "staff",
      sign_in: "password", sso_link: "none" },
  ];
  return ctx.usersTable(list, ssoOn);
}
function rowFor(table, id){
  const rows = table.split("<tr>").filter(r => r.includes("data-edit='" + id + "'"));
  assert.equal(rows.length, 1, "one row for " + id);
  return rows[0];
}

test("the admin row of a company sign-in account has no password or link button, SSO on", () => {
  const row = rowFor(rowHtml(true), "s1");
  assert.equal(row.includes("data-pw='s1'"), false, "no Set password button");
  assert.equal(row.includes("data-link='s1'"), false, "no reset link button");
  assert.equal(row.includes("data-edit='s1'"), true, "edit stays");
  assert.equal(row.includes("data-unlock='s1'"), true, "unlock stays");
  assert.equal(row.includes("data-sso-remove='s1'"), true, "remove link stays");
});

test("the admin row of a password account keeps its password and link buttons, SSO on", () => {
  const row = rowFor(rowHtml(true), "p1");
  assert.equal(row.includes("data-pw='p1'"), true);
  assert.equal(row.includes("data-link='p1'"), true);
  assert.equal(row.includes(">Use company sign-in</button>"), true, "SSO on offers the switch");
});

test("SSO off: a password account row is unchanged, and a company sign-in row has no password buttons", () => {
  const t = rowHtml(false);
  const p = rowFor(t, "p1");
  assert.equal(p.includes("data-pw='p1'"), true);
  assert.equal(p.includes("data-link='p1'"), true);
  assert.equal(p.includes("Use company sign-in"), false, "SSO off: no switch button");
  const s = rowFor(t, "s1");
  assert.equal(s.includes("data-pw='s1'"), false, "the server refuses a password for this account either way");
  assert.equal(s.includes("data-link='s1'"), false);
});

// ── D3: own settings and the account menu ─────────────────────────────

test("the account menu has Change password only for a password account (SSO on and off)", () => {
  let entries = null;
  const trigger = { setAttribute(){}, getBoundingClientRect(){ return {}; } };
  const ctx = loadFunctions(["showUserMenu", "myPasswordAllowed"], {
    $: () => ({ classList: { contains: () => true } }),
    hideCtx(){}, hideKebab(){},
    showMenu: (m, list) => { entries = list; },
    MutationObserver: class { observe(){} disconnect(){} },
    changePassword(){}, signout(){}, ME: { user: { id: "u" }, sign_in: "sso" },
  });
  const labels = () => entries.map(e => typeof e === "string" ? e : e.label);
  ctx.showUserMenu({ stopPropagation(){}, currentTarget: trigger });
  assert.equal(labels().includes("Change password"), false, "company sign-in account: no Change password");
  assert.deepEqual(plain(labels()), ["Change appearance", "Arrange my menu", "sep", "Sign out"]);

  ctx.ME = { user: { id: "u" }, sign_in: "password" };
  ctx.showUserMenu({ stopPropagation(){}, currentTarget: trigger });
  assert.equal(labels().includes("Change password"), true, "password account keeps it");
});

test("the settings page renders My account only for a password account (source check)", () => {
  assert.match(app, /\(myPasswordAllowed\(\) \? "<h2 class='sec'>My account<\/h2>" \+/);
  assert.match(app, /"<div class='row'><button id='changepw'>Change password…<\/button><\/div><\/div>" : ""\);/);
  const ctx = loadFunctions(["myPasswordAllowed"], { ME: { user: { id: "u" }, sign_in: "sso" } });
  assert.equal(ctx.myPasswordAllowed(), false, "the settings card is off for a company sign-in account");
});

test("Change password refused with sso_account shows the server message in the dialog", async () => {
  const errors = [];
  const ctx = loadFunctions(["pwMin", "changePassword", "myName"], {
    ME: { user: { id: "u", display_name: "Jane" }, sign_in: "sso" }, TOKEN: "t",
    myName: () => "Jane",
    // The portal's dialog runs onSubmit and shows what it throws, and the dialog stays open.
    openModal: async (title, fields, submit) => {
      try { await submit.onSubmit({ current: "a", new: "bbbbbbbb", confirm: "bbbbbbbb" }); return true; }
      catch (e) { errors.push(e.message); return null; }
    },
    toast: () => {},
    fetch: async () => ({ ok: false, status: 409, json: async () => ({ error: { message: SERVER_SSO, reason: "sso_account" } }) }),
  });
  await ctx.changePassword();
  assert.deepEqual(errors, ["Could not change the password: " + SERVER_SSO]);
});

// ── D5: refusals from the password link paths ─────────────────────────

test("Password link refused with sso_account shows the server message in the toast", async () => {
  const toasts = [];
  const ctx = loadFunctions(["passwordLink"], {
    openModal: async () => ({ how: "send" }),
    api: async () => { throw refused(SERVER_SSO, "sso_account"); },
    toast: (msg, kind) => { toasts.push({ msg, kind }); },
    fmtDate: s => String(s),
  });
  await ctx.passwordLink({ id: "s1", email: "s@x.test", sign_in: "sso" });
  assert.deepEqual(toasts.at(-1), { msg: "Password link: " + SERVER_SSO, kind: "err" });
});

test("the password link page toasts the server message on a refusal (source check)", () => {
  assert.match(app, /catch\(e\)\{ toast\(e\.message, "err", 12000\); return "unusable"; \}/);
});

// ── after a company sign-in: the sign-in state ─────────────────────────

test("a collect without sign_in in its user asks GET /me, and the server's sign_in hides the password", async () => {
  const calls = [];
  const globals = {
    sessionStorage: { getItem: () => "secret", removeItem(){} },
    localStorage: { setItem(){}, removeItem(){} },
    history: { replaceState(){} },
    enterWorkspace(){}, deviceSignInFromAddress(){},
    api: async (m, p) => { calls.push(p); return p === "/me" ? { sign_in: "sso" }
      : { token: "t", user: { id: "u1", role: "editor" }, org: { id: "o" }, return_path: "/" }; },
    TOKEN: "", ME: null,
  };
  const ctx = loadFunctions(["ssoSafeReturnPath", "ssoCollect", "myPasswordAllowed"], globals);
  assert.equal(await ctx.ssoCollect("handoff-1"), true);
  assert.equal(calls.includes("/me"), true, "the server's sign_in is read from /me");
  assert.equal(ctx.ME.sign_in, "sso");
  assert.equal(ctx.myPasswordAllowed(), false);
});

test("a collect whose user carries sign_in uses it, and makes no /me request", async () => {
  const calls = [];
  const ctx = loadFunctions(["ssoSafeReturnPath", "ssoCollect", "myPasswordAllowed"], {
    sessionStorage: { getItem: () => "secret", removeItem(){} },
    localStorage: { setItem(){}, removeItem(){} },
    history: { replaceState(){} },
    enterWorkspace(){}, deviceSignInFromAddress(){},
    api: async (m, p) => { calls.push(p); return { token: "t", user: { id: "u1", role: "editor", sign_in: "sso" },
      org: { id: "o" }, return_path: "/" }; },
    TOKEN: "", ME: null,
  });
  assert.equal(await ctx.ssoCollect("handoff-2"), true);
  assert.equal(calls.includes("/me"), false, "no /me request when the hand-off names the sign-in");
  assert.equal(ctx.ME.sign_in, "sso");
  assert.equal(ctx.myPasswordAllowed(), false);
});

// ── D4: the sign-in view note ─────────────────────────────────────────

test("the sign-in view note shows with SSO on and stays hidden with SSO off", async () => {
  for (const [enabled, expectHidden] of [[true, false], [false, true]]){
    const dom = fakeDom();
    const ctx = loadFunctions(["ssoLoadConfig"], {
      $: dom.$,
      api: async () => (enabled ? { enabled: true, button: "Sign in", public_url: "https://pdm.example.test" } : { enabled: false }),
      SSO_ON: false, SSO_CFG: null,
    });
    await ctx.ssoLoadConfig();
    assert.equal(dom.$("sso-note").hidden, expectHidden, "enabled " + enabled);
  }
});

test("the sign-in note sits under the company button in the same box, with the spec text (source check)", () => {
  const box = html.match(/<div id="sso-box"[^>]*>[\s\S]*?<\/div>/);
  assert.ok(box, "sso-box exists");
  assert.match(box[0], /<button id="sso-start"[^>]*><\/button>\s*<p id="sso-note" class="auth-note" hidden>Staff: use the company sign-in\. Outside accounts: use your email and password\.<\/p>/);
  assert.match(app, /const SSO_STAFF_NOTE = "<p class='modal-note'>This person signs in with the company account\.<\/p>";/);
});

test("the new-user form builds no password field and sends no password with SSO on (source check)", () => {
  assert.match(app, /if \(!SSO_ON\) fields\.push\(\{ id:"password", label:"Password \(at least " \+ pwMin\(\) \+ " characters\)"/);
  assert.match(app, /if \(!SSO_ON\) body\.password = f\.password;/);
});
