// Company sign-in (OpenID Connect) in the web portal: the sign-in button, the start on the public
// origin, the hand-off and its collect, the refusal messages and the admin buttons per state.
// Run with: node --test crates/pdm-api/tests/web-ui-sso.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const nodeCrypto = require("node:crypto");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const html = fs.readFileSync(path.join(__dirname, "../static/index.html"), "utf8");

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

// Values made inside the vm context have another realm's prototypes: compare them as plain JSON.
const plain = v => JSON.parse(JSON.stringify(v));
const GENERIC = "The company sign-in did not finish. Try again.";
// The browser secret the stub makes: 32 bytes 0..15, so every byte has a leading zero digit in hex.
const SECRET = "000102030405060708090a0b0c0d0e0f".repeat(2);
const WEB_CRYPTO = globalThis.crypto;

function fakeCrypto(){
  return {
    getRandomValues: arr => { for (let i = 0; i < arr.length; i++) arr[i] = i % 16; return arr; },
    subtle: WEB_CRYPTO.subtle,
  };
}
function storage(init){
  const map = new Map(Object.entries(init || {}));
  return { map, getItem: k => (map.has(k) ? map.get(k) : null), setItem: (k, v) => { map.set(k, String(v)); },
    removeItem: k => { map.delete(k); } };
}
function fakeLocation(full){
  const u = new URL(full);
  const loc = { origin: u.origin, pathname: u.pathname, search: u.search, hash: u.hash, assigned: [] };
  loc.assign = to => { loc.assigned.push(to); };
  return loc;
}
function fakeDom(){
  const els = new Map();
  const $ = id => {
    if (!els.has(id)) els.set(id, { id, hidden: false, disabled: false, textContent: "", value: "",
      classList: { add(){}, remove(){} } });
    return els.get(id);
  };
  return { $, els };
}

// A portal page at `url` with the sign-in helpers loaded. `api` answers the requests the page makes.
const SSO_FNS = ["takeSsoFragment", "ssoSafeReturnPath", "ssoHex", "ssoRandomHex",
  "ssoSha256Hex", "ssoErrorText", "ssoShowError", "ssoLoadConfig", "ssoHopToPublic", "ssoReturnPath", "ssoBegin", "ssoCollect", "ssoOnLoad"];
const settle = () => new Promise(r => setTimeout(r, 50));
function sso(opts){
  opts = opts || {};
  const calls = [], toasts = [], entered = { n: 0 };
  const loc = fakeLocation(opts.url || "http://127.0.0.1:18091/projects");
  const hist = { calls: [], replaceState: (_s, _t, url) => {
    hist.calls.push(url);
    const m = /^([^?#]*)(\?[^#]*)?(#.*)?$/.exec(url);
    loc.pathname = m[1]; loc.search = m[2] || ""; loc.hash = m[3] || "";
  } };
  const ss = storage(opts.session), ls = storage(opts.local), dom = fakeDom();
  const globals = {
    $: dom.$, location: loc, history: hist, sessionStorage: ss, localStorage: ls,
    crypto: fakeCrypto(), TextEncoder, URL, URLSearchParams,
    api: async (method, p, body) => {
      calls.push({ method, path: p, body });
      if (!opts.api) throw new Error("no request was expected: " + p);
      return opts.api(method, p, body);
    },
    toast: (msg, kind) => { toasts.push({ msg, kind }); },
    enterWorkspace: () => { entered.n++; },
    deviceSignInFromAddress: () => { entered.device = (entered.device || 0) + 1; },
    TOKEN: "", ME: null, SSO_ON: false, SSO_CFG: null,
  };
  const ctx = loadFunctions(SSO_FNS, globals);
  return { ctx, loc, hist, ss, ls, dom, calls, toasts, entered };
}

// ── the sign-in button and the public origin ───────────────────────────

test("the company sign-in button shows only when the server has it on, with the server's text", async () => {
  const on = sso({ api: async () => ({ enabled: true, button: "Sign in with <b>Acme</b> account",
    public_url: "https://pdm.example.test" }) });
  await on.ctx.ssoLoadConfig();
  assert.equal(on.dom.$("sso-box").hidden, false);
  assert.equal(on.dom.$("sso-start").textContent, "Sign in with <b>Acme</b> account", "set as text, not markup");
  assert.equal(on.ctx.SSO_ON, true);

  const off = sso({ api: async () => ({ enabled: false }) });
  await off.ctx.ssoLoadConfig();
  assert.equal(off.dom.$("sso-box").hidden, true);
  assert.equal(off.ctx.SSO_ON, false);

  const broken = sso({ api: async () => { throw new Error("network error"); } });
  await broken.ctx.ssoLoadConfig();
  assert.equal(broken.dom.$("sso-box").hidden, true, "a failed config request leaves the button off");
});

test("the public-origin hop keeps the path and sets #sso_start, with no request and no stored secret", () => {
  const h = sso({ url: "http://127.0.0.1:18091/projects" });
  assert.equal(h.ctx.ssoHopToPublic({ public_url: "https://pdm.example.test/" }), true);
  assert.deepEqual(h.loc.assigned, ["https://pdm.example.test/projects#sso_start"]);
  assert.equal(h.calls.length, 0, "the hop asks the server for nothing");
  assert.equal(h.ss.map.size, 0, "no secret is stored on the wrong origin");
});

test("a page already on the public origin does not hop", () => {
  const h = sso({ url: "https://pdm.example.test/projects" });
  assert.equal(h.ctx.ssoHopToPublic({ public_url: "https://pdm.example.test" }), false);
  assert.equal(h.loc.assigned.length, 0);
});

test("#sso_start clears itself and starts the flow on the public origin", async () => {
  const h = sso({ url: "https://pdm.example.test/projects?tab=1#sso_start", api: async (m, p) => {
    if (p === "/auth/oidc/start") return { url: "https://auth.example.test/authorize?x=1" };
    throw new Error("unexpected " + p);
  } });
  assert.deepEqual(plain(h.ctx.takeSsoFragment()), { start: true });
  assert.equal(h.loc.hash, "", "the fragment is cleared");
  assert.equal(h.loc.search, "?tab=1", "the rest of the address is kept");
  await h.ctx.ssoBegin();
  const start = h.calls.find(c => c.path === "/auth/oidc/start");
  assert.equal(start.method, "POST");
  assert.equal(start.body.return_path, "/", "every company sign-in returns to /");
  assert.match(start.body.browser_hash, /^[0-9a-f]{64}$/);
  const stored = h.ss.map.get("pdm_sso_secret");
  assert.equal(stored, SECRET, "the browser secret is kept in sessionStorage, with its leading zeros");
  assert.equal(start.body.browser_hash, nodeCrypto.createHash("sha256").update(stored).digest("hex"));
  assert.deepEqual(h.loc.assigned, ["https://auth.example.test/authorize?x=1"]);
});

test("a company sign-in keeps a waiting desktop sign-in code in its return path", async () => {
  const h = sso({ url: "https://pdm.example.test/?device=BCDF-GHJK#sso_start", api: async (m, p) => {
    if (p === "/auth/oidc/start") return { url: "https://auth.example.test/authorize?x=1" };
    throw new Error("unexpected " + p);
  } });
  h.ctx.takeSsoFragment();
  await h.ctx.ssoBegin();
  const start = h.calls.find(c => c.path === "/auth/oidc/start");
  assert.equal(start.body.return_path, "/?device=BCDF-GHJK", "the desktop prompt opens after the sign-in");
});

test("a failed start removes the secret, enables the button and shows the message", async () => {
  const h = sso({ url: "https://pdm.example.test/", api: async () => {
    const e = new Error("Too many sign-ins are in progress. Try again in a few minutes."); e.status = 429; throw e;
  } });
  h.dom.$("sso-start").disabled = false;
  await h.ctx.ssoBegin();
  assert.equal(h.ss.map.has("pdm_sso_secret"), false);
  assert.equal(h.dom.$("sso-start").disabled, false);
  assert.equal(h.loc.assigned.length, 0);
  assert.match(h.toasts[0].msg, /Too many sign-ins are in progress/);
});

test("#sso= is read and cleared before anything else, and leaves the other parts of the address", () => {
  const h = sso({ url: "https://pdm.example.test/projects#sso=HANDOFF_VALUE" });
  assert.deepEqual(plain(h.ctx.takeSsoFragment()), { handoff: "HANDOFF_VALUE" });
  assert.deepEqual(h.hist.calls, ["/projects"]);
  assert.equal(h.loc.hash, "");
  const other = sso({ url: "https://pdm.example.test/#/projects" });
  assert.equal(other.ctx.takeSsoFragment(), null);
  assert.equal(other.hist.calls.length, 0, "a route fragment is left for the router");
});

test("#sso_start on the public origin sends the start and assigns only the provider address", async () => {
  const h = sso({ url: "https://pdm.example.test/#sso_start", api: async (m, p) => {
    if (p === "/auth/oidc/start") return { url: "https://auth.example.test/authorize?y=2" };
    throw new Error("unexpected " + p);
  } });
  assert.equal(h.ctx.ssoOnLoad(h.ctx.takeSsoFragment(), Promise.resolve({ public_url: "https://pdm.example.test" })), true);
  await settle();
  assert.equal(h.calls.filter(c => c.path === "/auth/oidc/start").length, 1);
  assert.deepEqual(h.loc.assigned, ["https://auth.example.test/authorize?y=2"], "no hop to the public address");
});

test("#sso_start on an origin other than public_url starts no flow and names the public address", async () => {
  const h = sso({ url: "http://127.0.0.1:18091/#sso_start", api: async () => { throw new Error("no request expected"); } });
  h.ctx.ssoOnLoad(h.ctx.takeSsoFragment(), Promise.resolve({ public_url: "https://pdm.example.test" }));
  await settle();
  assert.equal(h.calls.length, 0, "no start request");
  assert.equal(h.ss.map.has("pdm_sso_secret"), false, "no secret is stored on the wrong origin");
  assert.deepEqual(h.loc.assigned, [], "no hop and no provider address");
  assert.equal(h.dom.$("sso-msg").textContent, "Open the PDM at https://pdm.example.test to use the company sign-in.");
  assert.equal(h.dom.$("sso-msg").hidden, false);
});

test("#sso_start with company sign-in off does nothing", async () => {
  const h = sso({ url: "https://pdm.example.test/#sso_start", api: async () => { throw new Error("no request"); } });
  assert.equal(h.ctx.ssoOnLoad({ start: true }, Promise.resolve(null)), true);
  await settle();
  assert.equal(h.calls.length, 0);
  assert.equal(h.loc.assigned.length, 0);
});

test("a hand-off takes the start-up: collect runs and no other start-up does", async () => {
  const h = sso({ url: "https://pdm.example.test/#sso=HANDOFF_VALUE", session: { pdm_sso_secret: SECRET },
    local: { pdm_token: "pdm_saved" }, api: async () => ({ token: "pdm_new", user: { id: "u1", sign_in: "password" }, return_path: "/" }) });
  assert.equal(h.ctx.ssoOnLoad({ handoff: "HANDOFF_VALUE" }, Promise.resolve(null)), true);
  await settle();
  assert.deepEqual(h.calls.map(c => c.path), ["/auth/oidc/collect"], "no session check with the saved token");
});

test("an error fragment shows its message and takes the start-up", () => {
  const h = sso({ url: "https://pdm.example.test/#sso_error=no_account" });
  assert.equal(h.ctx.ssoOnLoad({ error: "no_account" }, Promise.resolve(null)), true);
  assert.equal(h.dom.$("sso-msg").textContent, "You have no PDM account. Ask a PDM admin.");
  assert.equal(h.ctx.ssoOnLoad(null, Promise.resolve(null)), false, "no fragment, normal start-up");
});

test("ssoOnLoad never hops: the hop belongs to the button", () => {
  const start = app.indexOf("function ssoOnLoad(");
  const body = app.slice(start, app.indexOf("// Company sign-in cell of a user row", start));
  assert.doesNotMatch(body, /ssoHopToPublic/);
});

test("the fragment is the first statement of init, so nothing runs before it", () => {
  const initStart = app.indexOf("(function init(){");
  const at = app.indexOf("takeSsoFragment();", initStart);
  assert(at > initStart, "init takes the fragment");
  const before = app.slice(initStart, at).replace(/\/\/[^\n]*\n/g, "").replace(/\s+/g, "");
  assert.equal(before, "(functioninit(){constsso=", "only comments and the opening line come before the fragment");
  assert.match(app.slice(at, app.indexOf("const ssoCfg", at)), /takePasswordLinkToken/, "the password link comes after it");
});

test("#sso_error= is read and cleared, and its reason shows as the sign-in message", () => {
  const h = sso({ url: "https://pdm.example.test/#sso_error=link_pending" });
  const frag = h.ctx.takeSsoFragment();
  assert.deepEqual(plain(frag), { error: "link_pending" });
  assert.equal(h.loc.hash, "");
  h.ctx.ssoShowError(frag.error);
  assert.equal(h.dom.$("sso-msg").hidden, false);
  assert.equal(h.dom.$("sso-msg").textContent,
    "Another PDM admin must confirm the link to your company account. Ask a PDM admin, then sign in again.");
});

// ── the hand-off and collect ───────────────────────────────────────────

test("collect keeps the token, opens the safe return path and runs the normal start-up", async () => {
  const h = sso({ url: "https://pdm.example.test/#sso=HANDOFF_VALUE", session: { pdm_sso_secret: SECRET },
    api: async (m, p) => {
      if (p === "/auth/oidc/collect") return { token: "pdm_web_token", user: { id: "u1", email: "a@x.test", role: "editor" },
        org: { id: "o1" }, return_path: "/projects" };
      throw new Error("unexpected " + p);
    } });
  assert.equal(await h.ctx.ssoCollect("HANDOFF_VALUE"), true);
  const col = h.calls.find(c => c.path === "/auth/oidc/collect");
  assert.equal(col.body.handoff, "HANDOFF_VALUE");
  assert.equal(col.body.browser_secret, SECRET);
  assert.equal(h.ss.map.has("pdm_sso_secret"), false, "the secret is removed after collect");
  assert.equal(h.ls.map.get("pdm_token"), "pdm_web_token");
  assert.equal(h.ctx.TOKEN, "pdm_web_token");
  assert.equal(h.entered.device, 1, "a waiting desktop sign-in prompt can open after the start-up");
  assert.equal(h.ctx.ME.user.id, "u1");
  assert.equal(h.hist.calls.at(-1), "/projects", "the return path replaces the address");
  assert.equal(h.entered.n, 1);
});

test("a collect failure shows the generic message and removes the secret", async () => {
  const h = sso({ session: { pdm_sso_secret: SECRET }, api: async () => {
    const e = new Error("The sign-in did not finish. Start it again."); e.status = 400; throw e;
  } });
  assert.equal(await h.ctx.ssoCollect("HANDOFF_VALUE"), false);
  assert.equal(h.dom.$("sso-msg").textContent, GENERIC);
  assert.equal(h.dom.$("sso-msg").hidden, false);
  assert.equal(h.ss.map.has("pdm_sso_secret"), false);
  assert.equal(h.ls.map.has("pdm_token"), false);
  assert.equal(h.ctx.TOKEN, "");
  assert.equal(h.entered.n, 0);
});

test("without the browser secret the server is not asked, and the message is the generic one", async () => {
  const h = sso({ api: async () => { throw new Error("should not be called"); } });
  assert.equal(await h.ctx.ssoCollect("HANDOFF_VALUE"), false);
  assert.equal(h.calls.length, 0, "no collect, so no throttle count");
  assert.equal(h.dom.$("sso-msg").textContent, GENERIC);
});

test("an unsafe return path from the server is replaced by / before the address is set", async () => {
  const unsafe = ["//evil.example.test/", "/\\evil.example.test", "https://evil.example.test/", "/x\r\ny", "/" + "a".repeat(600)];
  for (const rp of unsafe){
    const h = sso({ session: { pdm_sso_secret: SECRET }, api: async () => ({ token: "t", user: { id: "u" }, return_path: rp }) });
    assert.equal(await h.ctx.ssoCollect("H"), true);
    assert.equal(h.hist.calls.at(-1), "/", JSON.stringify(rp));
    assert.equal(h.entered.n, 1);
  }
});

test("a return path is same-origin only: one slash, no backslash or control character, at most 512 characters", () => {
  const c = sso({}).ctx;
  for (const good of ["/", "/projects", "/?device=ABC123", "/a/b?c=d#e", "/" + "a".repeat(511)])
    assert.equal(c.ssoSafeReturnPath(good), good, good.slice(0, 20));
  const bad = ["", "x", "//evil.example.test/x", "/\\evil.example.test", "\\\\evil", "https://evil.example.test/",
    "/a\rb", "/a\nb", "/a\\b", "/\t/evil.example.test", "/a\x00b", "/a\x7fb", "/" + "a".repeat(512)];
  for (const b of bad) assert.equal(c.ssoSafeReturnPath(b), "/", JSON.stringify(b));
  assert.equal(c.ssoSafeReturnPath(undefined), "/");
});

// ── the refusal messages ───────────────────────────────────────────────

test("each refusal reason has its message, and an unknown reason has the generic one", () => {
  const c = sso({}).ctx;
  const texts = {
    no_account: "You have no PDM account. Ask a PDM admin.",
    not_staff: "This account cannot use the company sign-in. Sign in with your password.",
    inactive: "Your PDM account is turned off. Ask a PDM admin.",
    password_account: "Your PDM account uses a password. Sign in with your password.",
    link_pending: "Another PDM admin must confirm the link to your company account. Ask a PDM admin, then sign in again.",
    link_conflict: "Your PDM account is linked to another company account. Ask a PDM admin.",
    no_email: "The company sign-in did not send an email address. Ask your IT admin.",
    email_unverified: "The company sign-in says your email address is not checked. Ask your IT admin.",
  };
  for (const [reason, text] of Object.entries(texts)) assert.equal(c.ssoErrorText(reason), text, reason);
  for (const other of ["provider_error", "constructor", "__proto__", ""]) assert.equal(c.ssoErrorText(other), GENERIC, other);
  assert.equal(c.ssoErrorText(), GENERIC);
});

// ── the admin list ─────────────────────────────────────────────────────

const ADMIN_FNS = ["esc", "fmtDate", "hostLock", "ssoSignInCell", "ssoButtons", "ssoUseCompany", "ssoConfirmLink", "ssoRemoveLink"];
function admin(opts){
  opts = opts || {};
  const calls = [], modals = [], toasts = [], renders = { n: 0 };
  const ctx = loadFunctions(ADMIN_FNS, {
    api: async (method, p, body) => { calls.push({ method, path: p, body }); return {}; },
    openModal: async (title, fields, submit, extra) => {
      modals.push({ title, label: submit.label, danger: !!submit.danger, extra });
      if (opts.cancel) return null;
      return submit.onSubmit ? submit.onSubmit({}) : {};
    },
    toast: (msg, kind) => { toasts.push({ msg, kind }); },
    render: () => { renders.n++; },
    myId: () => "me-id",
    isHostAdmin: () => false,
  });
  return { ctx, calls, modals, toasts, renders };
}

test("the buttons follow the user's sign-in method and link state", () => {
  const c = admin().ctx;
  const pw = { id: "u1", kind: "staff", sign_in: "password", sso_link: "none" };
  assert.match(c.ssoButtons(pw, true), /data-sso-use='u1'/);
  assert.doesNotMatch(c.ssoButtons(pw, false), /data-sso-use/, "hidden when company sign-in is off");
  assert.match(c.ssoButtons({ id: "u9", kind: "staff" }, true), /data-sso-use='u9'/, "a missing sign_in counts as password");
  assert.equal(c.ssoButtons({ ...pw, kind: "outside" }, true), "", "an outside account gets no company buttons");
  assert.doesNotMatch(c.ssoButtons({ ...pw, sign_in: "sso" }, true), /data-sso-use/);

  const pending = { id: "u2", kind: "staff", sign_in: "sso", sso_link: "pending" };
  const own = c.ssoButtons({ ...pending, id: "me-id" }, true);
  assert.doesNotMatch(own, /data-sso-confirm/, "no confirm on your own row");
  assert.match(own, /data-sso-remove='me-id'/);
  const other = c.ssoButtons(pending, true);
  assert.match(other, /data-sso-confirm='u2'/);
  assert.match(other, /data-sso-remove='u2'/);

  const linked = c.ssoButtons({ ...pending, sso_link: "linked" }, true);
  assert.doesNotMatch(linked, /data-sso-confirm/);
  assert.match(linked, /data-sso-remove='u2'/);

  assert.doesNotMatch(c.ssoButtons({ ...pw, sso_link: undefined }, true), /data-sso-remove|data-sso-confirm/);
});

test("the company buttons are locked on a host admin's row for an org admin, like the other account buttons", () => {
  const c = admin().ctx;
  const host = { id: "h1", kind: "staff", is_host_admin: true, sign_in: "password", sso_link: "pending" };
  for (const b of ["data-sso-use", "data-sso-confirm", "data-sso-remove"])
    assert.match(c.ssoButtons(host, true), new RegExp(b + "='h1'[^>]* disabled title="), b);
  assert.doesNotMatch(c.ssoButtons({ ...host, is_host_admin: false }, true), /disabled/);
});

test("the sign-in method audit line names the values as the portal does, not as lifecycle states", () => {
  const c = loadFunctions(["signInLabel", "formatDetail"], {
    UUID_RE: /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i,
    clipText: (s, n) => String(s).slice(0, n), bytes: n => String(n),
    PMAP: {}, UMAP: {}, DETAIL_LABELS: {}, ownEntry: () => null, humanize: s => s,
    lifecycleLabel: s => "LC:" + s,
  });
  assert.equal(c.signInLabel("password"), "Password");
  assert.equal(c.signInLabel("sso"), "Company sign-in");
  const pairs = plain(c.formatDetail({ action: "user.sign_in_method", object_type: "user", object_id: "x",
    detail: { from: "password", to: "sso" } }));
  assert.deepEqual(pairs, [["Sign-in method", "Password to Company sign-in"]]);
  // Other events keep the lifecycle wording.
  const other = plain(c.formatDetail({ action: "item.checkin", detail: { from: "wip", to: "released" } }));
  assert.deepEqual(other, [["Lifecycle state", "LC:wip to LC:released"]]);
});

test("the link cell shows the method, the state and the link details, escaped", () => {
  const c = admin().ctx;
  const cell = c.ssoSignInCell({ kind: "staff", sign_in: "sso", sso_link: "pending",
    sso_link_email: "<img src=x onerror=1>@x.test", sso_link_subject: "sub-1",
    sso_link_created_at: "2026-11-30T10:00:00Z" });
  assert.match(cell, /Company sign-in/);
  assert.match(cell, /Link pending/);
  assert.doesNotMatch(cell, /<img/, "the email is escaped");
  assert.match(cell, /&lt;img/);
  assert.match(cell, /sub-1/);
  assert.match(cell, /2026-11-30 10:00:00 UTC/);
  assert.match(c.ssoSignInCell({ kind: "staff", sign_in: "password", sso_link: "none" }), /No link/);
  assert.match(c.ssoSignInCell({ kind: "staff", sign_in: "sso", sso_link: "linked", sso_link_email: "a@x.test",
    sso_link_subject: "s", sso_link_created_at: "2026-11-30T10:00:00Z" }), /Linked/);
  assert.match(c.ssoSignInCell({ kind: "outside" }), /Password/);
});

test("Use company sign-in asks first, then changes the sign-in method", async () => {
  const h = admin();
  await h.ctx.ssoUseCompany({ id: "u1", email: "a@x.test" });
  assert.equal(h.modals[0].label, "Use company sign-in");
  assert.equal(h.modals[0].danger, false);
  assert.match(h.modals[0].extra, /pdm-cli/);
  assert.equal(h.calls.length, 1);
  assert.equal(h.calls[0].method, "PUT");
  assert.equal(h.calls[0].path, "/users/u1/sign-in");
  assert.deepEqual(plain(h.calls[0].body), { sign_in: "sso" });
  assert.equal(h.renders.n, 1);
});

test("Confirm link posts to the confirm route", async () => {
  const h = admin();
  await h.ctx.ssoConfirmLink({ id: "u2", email: "b@x.test" });
  assert.equal(h.calls.length, 1);
  assert.equal(h.calls[0].method, "POST");
  assert.equal(h.calls[0].path, "/users/u2/sso-link/confirm");
  assert.equal(h.renders.n, 1);
});

test("Remove link asks first with a danger button, then deletes the link", async () => {
  const h = admin();
  await h.ctx.ssoRemoveLink({ id: "u3", email: "c@x.test" });
  assert.equal(h.modals[0].label, "Remove link");
  assert.equal(h.modals[0].danger, true);
  assert.equal(h.calls.length, 1);
  assert.equal(h.calls[0].method, "DELETE");
  assert.equal(h.calls[0].path, "/users/u3/sso-link");
});

test("cancelling Remove link sends nothing", async () => {
  const h = admin({ cancel: true });
  await h.ctx.ssoRemoveLink({ id: "u3", email: "c@x.test" });
  assert.equal(h.calls.length, 0);
  assert.equal(h.renders.n, 0);
});

test("the source has the Sign-in column, the admin call, the box above the form and the button wiring", () => {
  assert.match(app, /<th>Status<\/th><th>Sign-in<\/th><th>Since<\/th>/);
  assert.match(app, /usersTable\(us\.users \|\| \[\], SSO_ON\)/);
  const login = html.slice(html.indexOf('<div id="login-view"'), html.indexOf('<div id="ws"'));
  const box = login.indexOf('<div id="sso-box" class="f" hidden>');
  const form = login.indexOf('<form id="signin-form">');
  assert(box > 0 && box < form, "the company button comes before the password form");
  assert.match(login, /<button id="sso-start" type="button" class="primary"><\/button>/);
  assert.match(login, /<div id="sso-msg" class="errbox" role="alert" hidden><\/div>/);
  assert.match(app, /\$\("sso-start"\)\.onclick = \(\) => \{ if \(SSO_CFG && !ssoHopToPublic\(SSO_CFG\)\) ssoBegin\(\); \};/);
});
