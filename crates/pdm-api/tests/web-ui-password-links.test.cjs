// Run with: node --test crates/pdm-api/tests/web-ui-password-links.test.cjs
// One-time password links in the portal: the token leaves the address bar, the page checks the
// link and sets the password, and an administrator mails a link or gets it to pass on.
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
    // Ends at the next function or section marker.
    const end = rest.search(/\n(?:async )?function |\n\/\/ ──/);
    vm.runInContext(app.slice(asyncStart, end < 0 ? app.length : start + end), context);
  }
  return context;
}

test("password links: the token leaves the address bar before anything reads it", () => {
  for (const [hash, want] of [["#pw=abc_DEF-123", "abc_DEF-123"], ["#/items", null], ["", null]]){
    const replaced = [];
    const c = loadFunctions(["takePasswordLinkToken"], {
      location:{ hash, pathname:"/", search:"?x=1" }, history:{ replaceState:(_, __, url) => replaced.push(url) }, decodeURIComponent,
    });
    assert.equal(c.takePasswordLinkToken(), want);
    assert.deepEqual(replaced, want ? ["/?x=1"] : [], "the fragment is dropped only for a link");
  }
});

test("password links: the fields must agree, the server sets it, and nobody is signed in", async () => {
  const posts = [], notices = [], titles = [], email = { value:"" };
  const answers = [{ new:"one passphrase", confirm:"other passphrase" }, { new:"good passphrase", confirm:"good passphrase" }];
  const c = loadFunctions(["linkPost", "passwordLinkPage"], {
    JSON, Error,
    fetch:async (path, opts) => {
      const body = JSON.parse(opts.body); posts.push({ path, body });
      const data = path.endsWith("/check") ? { email:"new@example.test", purpose:"invite", password_min_length:4 } : { ok:true, email:"new@example.test" };
      return { ok:true, status:200, json:async () => data };
    },
    openModal:async (title, fields) => { titles.push(title); assert.match(fields[0].label, /at least 4 characters/); return answers.shift(); },
    toast:m => notices.push(m), $:id => (id === "login_email" ? email : null),
  });
  assert.equal(await c.passwordLinkPage("tok123"), "set");
  assert.match(titles[0], /^Welcome: choose your password for new@example\.test$/);
  assert.deepEqual(posts.map(p => p.path), ["/auth/password-link/check", "/auth/password-link"], "one set, after the mismatch was caught here");
  assert.deepEqual(JSON.parse(JSON.stringify(posts[1].body)), { token:"tok123", password:"good passphrase" });
  assert.equal(email.value, "new@example.test", "the sign-in form is filled with the email, not signed in");
  assert.match(notices.join(" | "), /don't match.*Password set/);
});

test("password links: an unusable link says so by its code and asks nothing", async () => {
  const notices = [];
  let asked = false;
  const c = loadFunctions(["linkPost", "passwordLinkPage"], {
    JSON, Error,
    fetch:async () => ({ ok:false, status:400, json:async () => ({ error:{ code:"link_unusable", message:"This link can't be used." } }) }),
    openModal:async () => { asked = true; return null; }, toast:m => notices.push(m), $:() => null,
  });
  assert.equal(await c.passwordLinkPage("old"), "unusable");
  assert.equal(asked, false);
  assert.match(notices[0], /This link can't be used/);
});

test("password links: a refused password is shown and the link is not given up", async () => {
  const notices = [];
  const answers = [{ new:"abc", confirm:"abc" }, { new:"good passphrase", confirm:"good passphrase" }];
  const posts = [];
  const c = loadFunctions(["linkPost", "passwordLinkPage"], {
    JSON, Error,
    fetch:async (path) => {
      posts.push(path);
      if (path.endsWith("/check")) return { ok:true, status:200, json:async () => ({ email:"new@example.test", purpose:"reset" }) };
      if (posts.length === 2) return { ok:false, status:422, json:async () => ({ error:{ code:"validation", message:"password too short" } }) };
      return { ok:true, status:200, json:async () => ({ ok:true }) };
    },
    openModal:async () => answers.shift(), toast:m => notices.push(m), $:() => null,
  });
  assert.equal(await c.passwordLinkPage("tok"), "set");
  assert.equal(posts.length, 3, "check, one refused set, then the set that works");
  assert.match(notices.join(" | "), /password too short/);
});

test("password links: an administrator mails one, or gets it to pass on", async () => {
  for (const how of ["send", "show"]){
    const calls = [], modals = [], notices = [];
    const c = loadFunctions(["passwordLink"], {
      fmtDate:() => "soon",
      openModal:async (title, fields) => { modals.push({ title, fields }); return modals.length === 1 ? { how } : {}; },
      api:async (method, url, body) => { calls.push({ method, url, body });
        return how === "send" ? { emailed:true, link:null, expires_at:"x" } : { emailed:false, link:"https://pdm.example.test/#pw=abc", expires_at:"x" }; },
      toast:m => notices.push(m),
    });
    await c.passwordLink({ id:"u1", email:"a@example.test", display_name:"A" });
    assert.deepEqual(JSON.parse(JSON.stringify(calls)), [{ method:"POST", url:"/users/u1/password-link", body:{ send: how === "send" } }]);
    if (how === "send") assert.match(notices[0], /emailed to a@example.test/);
    else assert.equal(modals[1].fields[0].value, "https://pdm.example.test/#pw=abc", "shown in a field to copy");
  }
});

test("password links: the Users page has a link button beside the password button", () => {
  const rows = app.slice(app.indexOf("data-pw='\" + u.id"), app.indexOf("data-pw='\" + u.id") + 600);
  assert.match(rows, /data-link='" \+ u\.id/, "the link button is in the user row");
  assert.match(app, /v\.querySelectorAll\("\[data-link\]"\)\.forEach\(b => b\.addEventListener\("click", \(\) => passwordLink\(UMAP\[b\.dataset\.link\]\)\)\);/);
});

test("password links: a failed invite names the next step and sets no password", async () => {
  const dialogs = [];
  const c = loadFunctions(["inviteMailFailed"], {
    esc: s => String(s),
    openModal: async (title, fields, label, html) => { dialogs.push({ title, label, html }); return true; },
  });
  await c.inviteMailFailed("new@example.test", new Error("smtp refused"));
  assert.equal(dialogs[0].title, "Invite email not sent");
  assert.match(dialogs[0].html, /smtp refused/);
  assert.match(dialogs[0].html, /send a new link from Administration/);
});
