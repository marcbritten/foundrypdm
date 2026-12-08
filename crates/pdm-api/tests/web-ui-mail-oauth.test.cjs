// The mail card's sign-in parts : the Google account (signed in) mode, JMAP with
// OpenID Connect, the callback address and connection line, Connect and Disconnect mailbox, and the
// connect fragment with its messages. Run with: node --test crates/pdm-api/tests/web-ui-mail-oauth.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const nodeCrypto = require("node:crypto");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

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
// A top-level const of app.js, evaluated on its own.
function constValue(name){
  const start = app.indexOf("const " + name + " = ");
  assert(start >= 0, "missing const " + name);
  const text = app.slice(start, app.indexOf("];", start) + 2);
  return vm.runInContext(text + "\n" + name, vm.createContext({}));
}

const plain = v => JSON.parse(JSON.stringify(v));
const escMail = s => String(s ?? "").replace(/[&<>"']/g, c => ({ "&":"&amp;", "<":"&lt;", ">":"&gt;", "\"":"&quot;", "'":"&#39;" }[c]));
const SECRET = "000102030405060708090a0b0c0d0e0f".repeat(2); // what fakeCrypto makes
const WEB_CRYPTO = globalThis.crypto;
const GENERIC = "The mailbox was not connected. Try again.";
const PUBLIC = "https://pdm.example.test";
const CALLBACK = PUBLIC + "/auth/oauth/mail/callback";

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
function fakeEl(id){
  return { id, value: "", hidden: false, disabled: false, textContent: "", innerHTML: "", dataset: {}, attrs: {},
    closest(){ return null; }, focus(){}, setAttribute(k, v){ this.attrs[k] = v; },
    classList: { add(){}, remove(){}, toggle(){} } };
}
// Elements are made on first use, so any id a handler reads exists.
function fakeDom(){
  const els = new Map();
  const $ = id => { if (!els.has(id)) els.set(id, fakeEl(id)); return els.get(id); };
  return { $, els };
}
// The text of the first element whose open tag has this id, or null.
function tag(html, id){
  const m = new RegExp("<[^>]*id='" + id + "'[^>]*>").exec(html);
  return m ? m[0] : null;
}

// ── the mail card ──────────────────────────────────────────────────────

const MAIL_MODES = constValue("MAIL_MODES");
const CARD_FNS = ["mailWarning", "mailWarnHTML", "mailCardHTML", "unsavedHTML", "mailNeedsConnection",
  "mailOAuthHTML", "mailOAuthStatusHTML", "mailOAuthStatus", "setInput", "setSelect", "setHint", "secretHint"];
function card(mail, canEdit){
  const c = loadFunctions(CARD_FNS, { esc: escMail, MAIL_MODES });
  return c.mailCardHTML(mail, canEdit !== false);
}
const CONNECTED = { connected: true, kind: "google", account_email: "pdm@example.test", status: "ok",
  connected_at: "2031-02-03T04:05:06Z", callback_url: CALLBACK };

test("the mode list offers Google account (signed in) between Gmail API and JMAP", () => {
  assert.deepEqual(plain(MAIL_MODES.map(m => m[0])), ["smtp", "gmail_api", "gmail_signed_in", "jmap"]);
  assert.equal(MAIL_MODES[2][1], "Google account (signed in)");
  const html = card({ mode: "gmail_signed_in" });
  assert.match(html, /<option value='gmail_signed_in' selected>Google account \(signed in\)<\/option>/);
});

test("JMAP offers Token and OpenID Connect, with Token as the default", () => {
  const html = card({ mode: "jmap" });
  assert.match(html, /<option value='token' selected>Token<\/option>/);
  assert.match(html, /<option value='oidc'>OpenID Connect<\/option>/);
  assert.equal(tag(html, "mail-auth-token").includes(" hidden"), false, "the token field shows");
  assert.equal(tag(html, "mail-auth-oidc").includes(" hidden"), true, "the OpenID Connect fields hide");
});

test("OpenID Connect shows the issuer and the scopes placeholder, and hides the token field", () => {
  const html = card({ mode: "jmap", jmap_auth: "oidc", oauth_issuer: "https://id.example.test", oauth_scopes: "" });
  assert.match(html, /<option value='oidc' selected>OpenID Connect<\/option>/);
  assert.match(html, /<input id='mail-oauth-issuer' placeholder='https:\/\/auth\.example\.com' value='https:\/\/id\.example\.test'/);
  assert.match(html, /<input id='mail-oauth-scopes' placeholder='openid email offline_access' value=''/);
  assert.equal(tag(html, "mail-auth-oidc").includes(" hidden"), false);
  assert.equal(tag(html, "mail-auth-token").includes(" hidden"), true);
});

test("Google account (signed in) shows the client fields and the connect block, and hides the JMAP part", () => {
  const html = card({ mode: "gmail_signed_in", oauth_client_id: "123.apps", oauth_client_secret_set: true, oauth: {} });
  assert.equal(tag(html, "mail-part-signed").includes(" hidden"), false, "the signed-in part shows");
  assert.match(html, /<div id='mail-part-jmap' hidden>/);
  assert.equal(tag(html, "mail-oauth").includes(" hidden"), false, "the connect block shows");
  assert.match(html, /<input id='mail-oauth-client-id' value='123\.apps'/);
  assert.match(html, /<input id='mail-oauth-secret' type='password'/);
  assert.doesNotMatch(html, /mail-oauth-secret'[^>]*value='[^']+'/, "the stored client secret is never sent to the page");
});

test("the connect block hides for the modes that send without a sign-in", () => {
  for (const mail of [{ mode: "smtp" }, { mode: "gmail_api" }, { mode: "jmap", jmap_auth: "token" }]){
    assert.equal(tag(card(mail), "mail-oauth").includes(" hidden"), true, JSON.stringify(mail));
  }
});

test("the callback address is read-only when set", () => {
  const html = card({ mode: "gmail_signed_in", oauth: CONNECTED });
  assert.match(html, /<input id='mail-oauth-callback' readonly value='https:\/\/pdm\.example\.test\/auth\/oauth\/mail\/callback'>/);
});

test("without PDM_PUBLIC_URL the card says so and shows no callback field", () => {
  const html = card({ mode: "gmail_signed_in", oauth: { connected: false, callback_url: null } });
  assert.match(html, /Set PDM_PUBLIC_URL on the server to connect a mailbox\./);
  assert.doesNotMatch(html, /id='mail-oauth-callback'/);
});

test("the connection line says Connected as, Reconnect needed or Not connected, with the email escaped", () => {
  const c = loadFunctions(["mailOAuthStatus"], {});
  assert.equal(c.mailOAuthStatus({ connected: true, status: "ok", account_email: "pdm@example.test" }), "Connected as pdm@example.test");
  assert.equal(c.mailOAuthStatus({ connected: true, status: "reconnect", account_email: "pdm@example.test" }), "Reconnect needed");
  assert.equal(c.mailOAuthStatus({ connected: false }), "Not connected");
  assert.equal(c.mailOAuthStatus(undefined), "Not connected");
  const html = card({ mode: "gmail_signed_in", oauth: { ...CONNECTED, account_email: "<b>x</b>@example.test" } });
  assert.match(html, /<p class='dim' id='mail-oauth-state'>Connected as &lt;b&gt;x&lt;\/b&gt;@example.test<\/p>/);
});

test("the buttons show, and Disconnect mailbox is off while nothing is connected", () => {
  const off = card({ mode: "gmail_signed_in", oauth: { connected: false, callback_url: CALLBACK } });
  assert.match(off, />Connect mailbox<\/button>/);
  assert.match(off, /<button id='mail-oauth-disconnect' disabled>Disconnect mailbox<\/button>/);
  const on = card({ mode: "gmail_signed_in", oauth: CONNECTED });
  assert.match(on, /<button id='mail-oauth-disconnect'>Disconnect mailbox<\/button>/);
  assert.doesNotMatch(card({ mode: "gmail_signed_in", oauth: CONNECTED }, false), /mail-oauth-connect/, "no buttons for a non-admin");
});

test("the card escapes the server's callback address and client ID", () => {
  const html = card({ mode: "gmail_signed_in", oauth_client_id: "<i>1</i>", oauth: { ...CONNECTED, callback_url: "https://x.test/<script>" } });
  assert.doesNotMatch(html, /<script>|<i>1<\/i>/);
  assert.match(html, /https:\/\/x\.test\/&lt;script&gt;/);
  assert.match(html, /value='&lt;i&gt;1&lt;\/i&gt;'/);
});

// The mode and sign-in method decide which parts and which connect block show.
test("syncMailMode shows the connect block only for the signed-in modes", () => {
  const cases = [
    { mode: "gmail_signed_in", auth: "token", conn: true, token: false, oidc: false },
    { mode: "jmap", auth: "oidc", conn: true, token: false, oidc: true },
    { mode: "jmap", auth: "token", conn: false, token: true, oidc: false },
    { mode: "smtp", auth: "token", conn: false, token: false, oidc: false },
    { mode: "gmail_api", auth: "oidc", conn: false, token: false, oidc: false },
  ];
  for (const k of cases){
    const d = fakeDom();
    d.$("mail-mode").value = k.mode;
    d.$("mail-jmap-auth").value = k.auth;
    const c = loadFunctions(["syncMailMode", "mailNeedsConnection"], { $: d.$ });
    c.syncMailMode();
    assert.equal(!d.$("mail-oauth").hidden, k.conn, JSON.stringify(k) + " connect block");
    assert.equal(!d.$("mail-auth-token").hidden, k.token, JSON.stringify(k) + " token field");
    assert.equal(!d.$("mail-auth-oidc").hidden, k.oidc, JSON.stringify(k) + " OpenID Connect fields");
    const parts = { smtp: "mail-part-smtp", gmail_api: "mail-part-gmail", gmail_signed_in: "mail-part-signed", jmap: "mail-part-jmap" };
    const shown = Object.keys(parts).filter(m => !d.$(parts[m]).hidden);
    assert.deepEqual(plain(shown), [k.mode], "only the chosen mode's part shows");
  }
});

// ── Connect and Disconnect mailbox ─────────────────────────────────────

const WIRE_FNS = ["wireMail", "mailFormBody", "saveSection", "setSectionState", "syncMailMode", "mailNeedsConnection",
  "mailOAuthStatusHTML", "mailOAuthStatus", "mailOrigin", "mailRefusedText", "ssoRandomHex", "ssoHex", "ssoSha256Hex",
  "mailWarning", "mailWarnHTML", "fieldProblem", "setHint", "unsavedHTML", "setInput", "setSelect", "secretHint"];
function wire(opts){
  opts = opts || {};
  const d = fakeDom(), calls = [], toasts = [], assigned = [], asked = [], ss = storage(opts.session);
  const loc = { origin: PUBLIC, hash: "", pathname: "/", search: "", assign(to){ assigned.push(to); } };
  const view = fakeEl("view");
  const ctx = loadFunctions(WIRE_FNS, {
    $: d.$, esc: escMail, toast: (m, k) => toasts.push({ m, k }), GS_ADMIN: null, MAIL_NOTE: opts.note || "",
    keyRefusal: (refusals => e => !!e && refusals.includes(e.reason))(constValue("KEY_REFUSALS")),
    location: loc, sessionStorage: ss, crypto: fakeCrypto(), TextEncoder, URL,
    confirm: m => { asked.push(m); return opts.confirm === undefined ? true : opts.confirm; },
    api: async (method, p, body) => {
      calls.push({ method, path: p, body });
      if (!opts.api) throw new Error("no request was expected: " + p);
      return opts.api(method, p, body);
    },
  });
  return { ctx, d, calls, toasts, assigned, asked, ss, view, loc };
}
// A form with the Google settings filled in and a callback address.
function fillGoogle(h, callback){
  h.d.$("mail-mode").value = "gmail_signed_in";
  h.d.$("mail-from").value = "pdm@example.test";
  h.d.$("mail-oauth-client-id").value = "123.apps";
  h.d.$("mail-oauth-secret").value = "shh";
  h.d.$("mail-oauth-callback").value = callback === undefined ? CALLBACK : callback;
}
const started = { url: "https://id.example.test/authorize?state=x" };

test("Connect mailbox saves the form, then starts the sign-in with the SHA-256 hex of the secret text", async () => {
  const h = wire({ session: {}, api: async (m, p) => {
    if (m === "PUT") return { configured: true };
    if (p === "/settings/mail/oauth/start") return started;
    throw new Error("unexpected " + p);
  } });
  h.ctx.wireMail(h.view);
  fillGoogle(h);
  await h.d.$("mail-oauth-connect").onclick();
  const put = h.calls.find(c => c.method === "PUT");
  assert.equal(put.path, "/settings/mail");
  assert.equal(put.body.mode, "gmail_signed_in");
  assert.equal(put.body.oauth_client_id, "123.apps");
  assert.equal(put.body.oauth_client_secret, "shh");
  const start = h.calls.find(c => c.path === "/settings/mail/oauth/start");
  assert.deepEqual(Object.keys(start.body), ["browser_hash"], "only the hash leaves the browser");
  assert.equal(start.body.browser_hash, nodeCrypto.createHash("sha256").update(SECRET, "utf8").digest("hex"),
    "the hash is taken over the 64 hex characters, not the bytes");
  assert.ok(h.calls.indexOf(put) < h.calls.indexOf(start), "the form is saved before the start");
  assert.equal(h.ss.map.get("pdm_mail_secret"), SECRET, "the secret stays in sessionStorage for the collect");
  assert.deepEqual(h.assigned, [started.url]);
});

test("Connect mailbox off the public origin says where to open the PDM and sends nothing", async () => {
  const h = wire({ api: async () => { throw new Error("no request expected"); } });
  h.ctx.wireMail(h.view);
  fillGoogle(h, "https://other.example.test/auth/oauth/mail/callback");
  await h.d.$("mail-oauth-connect").onclick();
  assert.equal(h.d.$("mail-err").textContent, "Open the PDM at https://other.example.test to connect the mailbox.");
  assert.equal(h.calls.length, 0, "no save and no start");
  assert.equal(h.ss.map.size, 0, "no secret is stored");
});

test("Connect mailbox with no callback address says to set PDM_PUBLIC_URL and sends nothing", async () => {
  const h = wire({ api: async () => { throw new Error("no request expected"); } });
  h.ctx.wireMail(h.view);
  fillGoogle(h, "");
  await h.d.$("mail-oauth-connect").onclick();
  assert.equal(h.d.$("mail-err").textContent, "Set PDM_PUBLIC_URL on the server to connect a mailbox.");
  assert.equal(h.calls.length, 0);
});

test("a refused save shows the server message under the form and starts nothing", async () => {
  const message = "No settings key is set. Set PDM_SETTINGS_KEY_FILE, then restart the server.";
  const refused = Object.assign(new Error("conflict: " + message), { reason: "settings_key_not_set", detail: message });
  const h = wire({ api: async () => { throw refused; } });
  h.ctx.wireMail(h.view);
  fillGoogle(h);
  await h.d.$("mail-oauth-connect").onclick();
  assert.equal(h.d.$("mail-err").textContent, message);
  assert.equal(h.calls.filter(c => c.path.endsWith("/oauth/start")).length, 0);
  assert.equal(h.toasts.length, 0, "no toast for a refusal shown under the form");
});

test("a refused mail save shows the key-required message under the form and says what to do", async () => {
  const message = "The new mail secret was not saved. No settings key is set, and PDM_SETTINGS_KEY_REQUIRED is on. Set PDM_SETTINGS_KEY_FILE to a key file, then restart the server. See \"Settings key\" in docs/docker-server.md.";
  const refused = Object.assign(new Error("conflict: " + message), { status: 409, reason: "settings_key_not_set", detail: message });
  const h = wire({ api: async () => { throw refused; } });
  h.ctx.wireMail(h.view);
  h.d.$("mail-pass").value = "new-pw";
  await h.d.$("mail-save").onclick();
  assert.equal(h.d.$("mail-err").textContent, message);
  assert.match(h.d.$("mail-err").textContent, /PDM_SETTINGS_KEY_FILE/);
  assert.match(h.d.$("mail-err").textContent, /docs\/docker-server\.md/);
  assert.equal(h.toasts.length, 0, "no toast for a refusal shown under the form");
});

test("a refused start shows the server message and removes the secret", async () => {
  const detail = "Save the client ID and secret first.";
  const h = wire({ session: {}, api: async (m, p) => {
    if (m === "PUT") return { configured: true };
    throw Object.assign(new Error("conflict: " + detail), { detail });
  } });
  h.ctx.wireMail(h.view);
  fillGoogle(h);
  await h.d.$("mail-oauth-connect").onclick();
  assert.equal(h.d.$("mail-err").textContent, detail);
  assert.equal(h.ss.map.has("pdm_mail_secret"), false, "the secret is removed when the start fails");
  assert.deepEqual(h.assigned, []);
});

test("Disconnect mailbox asks first and sends nothing when the admin says no", async () => {
  const h = wire({ confirm: false, api: async () => { throw new Error("no request expected"); } });
  h.ctx.wireMail(h.view);
  await h.d.$("mail-oauth-disconnect").onclick();
  assert.equal(h.asked.length, 1);
  assert.match(h.asked[0], /Disconnect the mailbox/);
  assert.equal(h.calls.length, 0);
});

test("Disconnect mailbox sends DELETE after the confirm and shows Not connected", async () => {
  const h = wire({ confirm: true, api: async (m, p) => {
    if (m === "DELETE" && p === "/settings/mail/oauth") return { revoked: true, oauth: { connected: false, callback_url: CALLBACK } };
    throw new Error("unexpected " + m + " " + p);
  } });
  h.ctx.wireMail(h.view);
  await h.d.$("mail-oauth-disconnect").onclick();
  assert.deepEqual(h.calls.map(c => c.method + " " + c.path), ["DELETE /settings/mail/oauth"]);
  assert.equal(h.d.$("mail-err").textContent, "");
  assert.match(h.d.$("mail-oauth-status").innerHTML, /<p class='dim' id='mail-oauth-state'>Not connected<\/p>/);
});

test("when the provider did not revoke the access, the admin is told to revoke it in the provider's account", async () => {
  const h = wire({ confirm: true, api: async (m, p) => {
    if (m === "DELETE" && p === "/settings/mail/oauth") return { revoked: false, oauth: { connected: false, callback_url: CALLBACK } };
    throw new Error("unexpected " + m + " " + p);
  } });
  h.ctx.wireMail(h.view);
  await h.d.$("mail-oauth-disconnect").onclick();
  assert.match(h.d.$("mail-err").textContent, /Revoke it in the provider's account settings/);
});

test("the form sends the sign-in method and the OpenID Connect fields, the client secret untrimmed", () => {
  const h = wire({});
  h.d.$("mail-mode").value = "jmap";
  h.d.$("mail-jmap-auth").value = "oidc";
  h.d.$("mail-oauth-issuer").value = " https://id.example.test ";
  h.d.$("mail-oauth-client-id").value = " c1 ";
  h.d.$("mail-oauth-secret").value = " s1 ";
  h.d.$("mail-oauth-scopes").value = " openid email ";
  const body = h.ctx.mailFormBody();
  assert.equal(body.jmap_auth, "oidc");
  assert.equal(body.oauth_issuer, "https://id.example.test");
  assert.equal(body.oauth_client_id, "c1");
  assert.equal(body.oauth_client_secret, " s1 ");
  assert.equal(body.oauth_scopes, "openid email");
});

// ── the connect fragment ───────────────────────────────────────────────

const FRAG_FNS = ["takeMailFragment", "mailConnectErrorText", "mailTakeSecret", "mailConnectOnLoad", "mailRefusedText",
  "mailSettingsRead", "takeSsoFragment"];
function frag(opts){
  opts = opts || {};
  const ss = storage(opts.session), log = [], goes = [], calls = [];
  const loc = { origin: PUBLIC, pathname: "/", search: "", hash: opts.hash || "" };
  const hist = { replaceState(_s, _t, url){
    log.push("replace " + url);
    const m = /^([^?#]*)(\?[^#]*)?(#.*)?$/.exec(url);
    loc.pathname = m[1]; loc.search = m[2] || ""; loc.hash = m[3] || "";
  } };
  const ctx = loadFunctions(FRAG_FNS, {
    location: loc, history: hist, sessionStorage: ss, TOKEN: opts.token === undefined ? "tok" : opts.token,
    MAIL_NOTE: "", MAIL_ANSWER: null, go: name => { goes.push(name); },
    api: async (method, p, body) => {
      calls.push({ method, path: p, body, sawSecret: ss.map.has("pdm_mail_secret") });
      if (!opts.api) throw new Error("no request expected: " + p);
      return opts.api(method, p, body);
    },
  });
  return { ctx, ss, log, goes, calls, loc };
}
const ANSWER = { configured: true, mode: "gmail_signed_in", oauth: CONNECTED };

test("the connect fragment is cleared first, then collected with the browser secret, which is removed before the request", async () => {
  const h = frag({ hash: "#mailconnect=HAND123", session: { pdm_mail_secret: SECRET },
    api: async () => ANSWER });
  const got = h.ctx.takeMailFragment();
  assert.deepEqual(plain(got), { handoff: "HAND123" });
  assert.equal(h.loc.hash, "", "the address no longer holds the hand-off");
  assert.equal(h.log.length, 1, "one replaceState, before any request");
  await h.ctx.mailConnectOnLoad(got);
  assert.equal(h.calls.length, 1);
  assert.equal(h.calls[0].method, "POST");
  assert.equal(h.calls[0].path, "/settings/mail/oauth/collect");
  assert.deepEqual(plain(h.calls[0].body), { handoff: "HAND123", browser_secret: SECRET });
  assert.equal(h.calls[0].sawSecret, false, "the secret was removed before the POST");
  assert.deepEqual(h.goes, ["settings"]);
  assert.deepEqual(plain(await h.ctx.mailSettingsRead()), ANSWER, "the Settings page draws from the collect answer");
  assert.equal(h.calls.length, 1, "the answer is used once, with no second read");
});

test("without the browser secret the server is not asked and the generic message shows", async () => {
  const h = frag({ session: {}, api: async () => { throw new Error("must not be asked"); } });
  await h.ctx.mailConnectOnLoad({ handoff: "HAND123" });
  assert.equal(h.calls.length, 0);
  assert.equal(h.ctx.MAIL_NOTE, GENERIC);
  assert.equal(h.ctx.MAIL_ANSWER, null);
});

test("without a session token the server is not asked and the page stays put", async () => {
  const h = frag({ token: "", session: { pdm_mail_secret: SECRET }, api: async () => { throw new Error("must not be asked"); } });
  await h.ctx.mailConnectOnLoad({ handoff: "HAND123" });
  assert.equal(h.calls.length, 0);
  assert.equal(h.goes.length, 0);
  assert.equal(h.ss.map.has("pdm_mail_secret"), false, "the secret is removed on every path");
});

test("each connect error fragment shows its message, and the secret is removed", async () => {
  const cases = [
    ["provider_error", "The provider did not finish the sign-in. Try again."],
    ["flow_invalid", "The connect step expired. Start it again."],
    ["token_invalid", "The provider's answer did not pass the checks. Try again or ask your IT admin."],
    ["no_email", "The provider did not send an email address. Add the email scope."],
    ["no_refresh_token", "The provider gave no refresh token. Check the offline access setting and connect again."],
    ["something_else", GENERIC],
  ];
  for (const [reason, text] of cases){
    const h = frag({ hash: "#mailconnect_error=" + reason, session: { pdm_mail_secret: SECRET }, api: async () => { throw new Error("no"); } });
    const got = h.ctx.takeMailFragment();
    assert.deepEqual(plain(got), { error: reason });
    await h.ctx.mailConnectOnLoad(got);
    assert.equal(h.ctx.MAIL_NOTE, text, reason);
    assert.equal(h.calls.length, 0, reason + ": no collect");
    assert.equal(h.ss.map.has("pdm_mail_secret"), false, reason + ": secret removed");
    assert.deepEqual(h.goes, ["settings"]);
  }
});

test("a collect refusal from the server shows its message, and any other failure the generic one", async () => {
  const detail = "The Google account is other@example.test, but the From address is pdm@example.test. Sign in as the From address, or change the From address.";
  const refused = frag({ hash: "#mailconnect=H", session: { pdm_mail_secret: SECRET },
    api: async () => { throw Object.assign(new Error("conflict: " + detail), { reason: "mail_account_mismatch", detail }); } });
  await refused.ctx.mailConnectOnLoad({ handoff: "H" });
  assert.equal(refused.ctx.MAIL_NOTE, detail);
  const other = frag({ hash: "#mailconnect=H", session: { pdm_mail_secret: SECRET },
    api: async () => { throw Object.assign(new Error("boom"), { reason: "flow_gone" }); } });
  await other.ctx.mailConnectOnLoad({ handoff: "H" });
  assert.equal(other.ctx.MAIL_NOTE, GENERIC);
});

test("#mailconnect is left to the SSO take: the SSO fragment reader ignores it", () => {
  const h = frag({ hash: "#mailconnect=HAND123" });
  assert.equal(h.ctx.takeSsoFragment(), null);
  assert.equal(h.log.length, 0, "the SSO take does not clear the mail fragment");
  assert.equal(h.ctx.takeMailFragment().handoff, "HAND123");
});

test("the Settings page shows a start-up message once, in the mail card", () => {
  const h = wire({ note: "The connect step expired. Start it again." });
  h.ctx.wireMail(h.view);
  assert.equal(h.d.$("mail-err").textContent, "The connect step expired. Start it again.");
  assert.equal(h.ctx.MAIL_NOTE, "", "the message is cleared after it shows");
});
