// Release messages card on the admin page (app.js releaseMessagesHTML): null gives nothing, the
// help line and the empty texts are exact, kinds and secret states get their names, server text is
// escaped, and only a failed delivery gets the "Try again" button.
// Run with: node --test crates/pdm-api/tests/web-ui-release-messages.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");

// Loads the named functions of app.js into a fresh vm context with the given globals.
function loadFunctions(names, globals){
  const context = vm.createContext(globals || {});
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

const HELP = "The server sends a signed message to each endpoint when a release is published, when a newer release supersedes a release, when an item becomes obsolete, when a version is checked in, when a handoff is requested, and when an approval is needed. A Slack, Discord or Teams endpoint gets the chat service's own message instead of the signed JSON.";
const NAMES = ["esc", "fmtDate", "rmKindName", "rmPresetName", "rmSecretName", "rmStatusName", "rmEndpointUrl", "releaseMessagesHTML"];

function html(rm){
  return loadFunctions(NAMES).releaseMessagesHTML(rm);
}

const ID_A = "11111111-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const ID_B = "22222222-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

const TWO_ENDPOINTS = {
  endpoints: [
    { id: ID_A, url: "https://erp.example.test/hook", kinds: ["release.published", "item.obsoleted"],
      enabled: true, secret_state: "sealed", preset: "", created_at: "2026-12-01T10:00:00Z", updated_at: "2026-12-01T10:00:00Z" },
    { id: ID_B, url: "https://erp2.example.test/hook", kinds: ["release.superseded"],
      enabled: false, secret_state: "plain", preset: "slack", created_at: "2026-12-01T10:00:00Z", updated_at: "2026-12-01T10:00:00Z" }
  ],
  deliveries: []
};

test("null gives an empty string", () => {
  assert.equal(html(null), "");
});

test("no endpoints and no deliveries show the help line, both empty texts and the Add button", () => {
  const out = html({ endpoints: [], deliveries: [] });
  assert.match(out, /<h2 class='sec'>Release messages<\/h2>/);
  assert.ok(out.includes(HELP), "help line");
  assert.ok(out.includes("<p class='dim'>No endpoints</p>"));
  assert.ok(out.includes("<p class='dim'>No deliveries</p>"));
  assert.ok(out.includes("id='rm-add'"), "Add button");
  assert.ok(out.includes("Add endpoint"));
});

test("two endpoints show kinds, format, status, secret state and the toggle text", () => {
  const out = html(TWO_ENDPOINTS);
  assert.ok(out.includes("Release published, Item obsolete"), "kinds of the first endpoint");
  assert.ok(out.includes("Release superseded"), "kind of the second endpoint");
  assert.ok(out.includes("<td>Signed JSON</td>"), "format of the first endpoint");
  assert.ok(out.includes("<td>Slack</td>"), "format of the second endpoint");
  assert.ok(out.includes("<td>On</td>"));
  assert.ok(out.includes("<td>Off</td>"));
  assert.ok(out.includes("<td>Sealed</td>"));
  assert.ok(out.includes("<td>Not sealed</td>"));
  assert.ok(out.includes("Turn off"));
  assert.ok(out.includes("Turn on"));
  assert.ok(out.includes("data-rm-toggle='" + ID_A + "'"));
  assert.ok(out.includes("data-rm-del='" + ID_B + "'"));
  assert.doesNotMatch(out, /No endpoints/);
});

test("the seven message kinds and the four formats get their names", () => {
  const f = loadFunctions(NAMES);
  assert.equal(f.rmKindName("release.published"), "Release published");
  assert.equal(f.rmKindName("release.superseded"), "Release superseded");
  assert.equal(f.rmKindName("release.drawings"), "Drawing PDFs made");
  assert.equal(f.rmKindName("item.obsoleted"), "Item obsolete");
  assert.equal(f.rmKindName("item.checked_in"), "Check-in");
  assert.equal(f.rmKindName("checkout.handoff_requested"), "Handoff requested");
  assert.equal(f.rmKindName("approval.requested"), "Approval needed");
  assert.equal(f.rmKindName("weird.kind"), "weird.kind");
  assert.equal(f.rmPresetName(""), "Signed JSON");
  assert.equal(f.rmPresetName("slack"), "Slack");
  assert.equal(f.rmPresetName("discord"), "Discord");
  assert.equal(f.rmPresetName("teams"), "Teams");
});

test("a URL with a script tag comes out escaped", () => {
  const out = html({ endpoints: [{ id: ID_A, url: "https://x.example.test/<script>alert(1)</script>",
    kinds: [], enabled: true, secret_state: "sealed" }], deliveries: [] });
  assert.doesNotMatch(out, /<script/);
  assert.ok(out.includes("https://x.example.test/&lt;script&gt;alert(1)&lt;/script&gt;"));
});

test("three deliveries show their status names, and only the failed row gets Try again", () => {
  const out = html({
    endpoints: TWO_ENDPOINTS.endpoints,
    deliveries: [
      { id: "d-1", outbox_id: "o-1", endpoint_id: ID_A, kind: "release.published", status: "pending",
        attempts: 0, last_error: "", created_at: "2026-12-02T08:00:00Z" },
      { id: "d-2", outbox_id: "o-2", endpoint_id: ID_A, kind: "item.obsoleted", status: "delivered",
        attempts: 1, last_error: "", created_at: "2026-12-02T09:00:00Z" },
      { id: "d-3", outbox_id: "o-3", endpoint_id: ID_B, kind: "release.superseded", status: "failed",
        attempts: 10, last_error: "HTTP 503", created_at: "2026-12-02T10:00:00Z" }
    ]
  });
  assert.ok(out.includes("Waiting"));
  assert.ok(out.includes("Delivered"));
  assert.ok(out.includes("Failed"));
  const retryRows = out.split("<tr>").filter(r => r.includes("data-rm-retry"));
  assert.equal(retryRows.length, 1, "exactly one Try again button");
  assert.match(retryRows[0], /Failed/);
  assert.ok(retryRows[0].includes("data-rm-retry='d-3'"));
  assert.ok(out.includes("https://erp.example.test/hook"), "endpoint URL in the delivery row");
  assert.ok(out.includes("HTTP 503"));
});

test("a last error with markup comes out escaped", () => {
  const out = html({
    endpoints: [],
    deliveries: [{ id: "d-9", outbox_id: "o-9", endpoint_id: "99999999-zzzz", kind: "item.obsoleted",
      status: "pending", attempts: 0, last_error: "<b>x</b>", created_at: "2026-12-02T10:00:00Z" }]
  });
  assert.ok(out.includes("&lt;b&gt;x&lt;/b&gt;"));
  assert.doesNotMatch(out, /<b>x<\/b>/);
  assert.ok(out.includes(">99999999<"), "unknown endpoint shows the first 8 characters of its id");
});
