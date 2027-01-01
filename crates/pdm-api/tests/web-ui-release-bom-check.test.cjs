// The unreleased parts setting (release_bom_check), shown in the release approval card of Settings.
// Run with: node --test crates/pdm-api/tests/web-ui-release-bom-check.test.cjs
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

// The approval card starts the unreleased parts part without waiting for it, so each test waits a tick.
const settle = () => new Promise(resolve => setTimeout(resolve, 0));

// `cfg.get` is the reply of GET /settings/release-bom, or an Error. `cfg.put` is an Error for a
// failed save, or null. A test changes `cfg` to change what the next call gives.
function harness(cfg, canEdit){
  const els = new Map();
  const $ = id => { if (!els.has(id)) els.set(id, { id, value:"", disabled:false, textContent:"" }); return els.get(id); };
  const notes = [], calls = [];
  const c = loadFunctions(["releaseApprovalCard"], {
    $, esc: s => String(s), toast: (m, k) => notes.push([m, k]),
    api: async (method, url, body) => {
      calls.push({ method, url, body });
      if (url !== "/settings/release-bom") return { require_approval_on_release:false };
      if (method === "PUT") {
        if (cfg.put) throw cfg.put;
        // `cfg.putReply` is the answer of a server that stores something other than what was sent.
        return cfg.putReply || { release_bom_check: body.release_bom_check, release_bom_skip_purchased: body.release_bom_skip_purchased };
      }
      if (cfg.get instanceof Error) throw cfg.get;
      return cfg.get;
    } });
  const box = { innerHTML:"" };
  return { c, $, calls, notes, box, run: async () => { await c.releaseApprovalCard(box, canEdit); await settle(); } };
}

test("the Settings page shows the unreleased parts control beside the approval switch", async () => {
  assert.match(app, /releaseApprovalCard\(\$\("release-approval"\), canEdit\)/, "viewSettings does not show the card");
  assert.match(app, /<div id='release-bom-check'><\/div>/, "viewSettings has no slot for the control");
  const h = harness({ get:{ release_bom_check:"warn" } }, true);
  await h.run();
  const part = h.$("release-bom-check").innerHTML;
  assert.match(part, /<label for='rb-mode'>Unreleased parts in a release<\/label>/);
  assert.match(part, /<option value='warn' selected>Warn and release<\/option>/);
  assert.match(part, /<option value='strict'>Refuse a production release<\/option>/);
  assert.match(part, /The default is to warn\./);
  assert.ok(h.calls.some(x => x.url === "/settings/release-bom"), "the setting is read");
});

test("a strict organization shows refuse as the selected option", async () => {
  const h = harness({ get:{ release_bom_check:"strict" } }, true);
  await h.run();
  const part = h.$("release-bom-check").innerHTML;
  assert.match(part, /<option value='strict' selected>Refuse a production release<\/option>/);
  assert.doesNotMatch(part, /<option value='warn' selected>/);
});

test("saving the unreleased parts setting sends both choices in one PUT and shows it saved in place", async () => {
  const h = harness({ get:{ release_bom_check:"warn" } }, true);
  await h.run();
  h.$("rb-mode").value = "strict";
  h.$("rb-skip").checked = true;
  await h.$("rb-save").onclick();
  const puts = h.calls.filter(x => x.method === "PUT");
  assert.equal(puts.length, 1, "one PUT for both controls");
  const put = puts[0];
  assert.equal(JSON.stringify(put.body), JSON.stringify({ release_bom_check:"strict", release_bom_skip_purchased:true }));
  assert.equal(put.url, "/settings/release-bom");
  assert.equal(h.$("rb-state").textContent, "Saved");
  assert.equal(h.$("rb-save").disabled, false);
});

test("a failed save says so and keeps the choice", async () => {
  const h = harness({ get:{ release_bom_check:"warn" }, put: new Error("admin only") }, true);
  await h.run();
  h.$("rb-mode").value = "strict";
  h.$("rb-skip").checked = true;
  await h.$("rb-save").onclick();
  assert.deepEqual(h.notes[0], ["Unreleased parts setting not saved: admin only", "err"]);
  assert.equal(h.$("rb-mode").value, "strict");
  assert.equal(h.$("rb-skip").checked, true, "the skip choice stays too");
  assert.equal(h.$("rb-skip").disabled, false, "both controls are enabled again");
});

test("the purchased parts checkbox is off by default, with its label and help text", async () => {
  const h = harness({ get:{ release_bom_check:"warn", release_bom_skip_purchased:false } }, true);
  await h.run();
  const part = h.$("release-bom-check").innerHTML;
  assert.match(part, /<input id='rb-skip' type='checkbox' aria-describedby='rb-skip-hint'> Purchased parts need no production release<\/label>/);
  assert.doesNotMatch(part, /id='rb-skip'[^>]*checked/);
  assert.match(part, /<p class='dim' id='rb-skip-hint'>When on, a purchased part without a production release gives no warning and does not refuse a release\. Default: off\.<\/p>/);
});

test("the purchased parts checkbox is checked when the organization turned it on", async () => {
  const h = harness({ get:{ release_bom_check:"strict", release_bom_skip_purchased:true } }, true);
  await h.run();
  assert.match(h.$("release-bom-check").innerHTML, /<input id='rb-skip' type='checkbox' aria-describedby='rb-skip-hint' checked>/);
});

test("an answer from an older server, with no skip setting, shows the checkbox off and still saves", async () => {
  const h = harness({ get:{ release_bom_check:"strict" }, putReply:{ release_bom_check:"strict" } }, true);
  await h.run();
  assert.match(h.$("release-bom-check").innerHTML, /<option value='strict' selected>/);
  assert.doesNotMatch(h.$("release-bom-check").innerHTML, /id='rb-skip'[^>]*checked/);
  h.$("rb-mode").value = "strict";
  h.$("rb-skip").checked = true;
  h.$("rb-skip").onchange();
  assert.equal(h.$("rb-state").textContent, "Unsaved changes");
  await h.$("rb-save").onclick();
  assert.equal(h.$("rb-state").textContent, "Saved");
  assert.equal(h.$("rb-skip").checked, false, "an answer with no skip setting reads as off");
});

test("the answer of the save sets both controls", async () => {
  const h = harness({ get:{ release_bom_check:"warn", release_bom_skip_purchased:false },
    putReply:{ release_bom_check:"strict", release_bom_skip_purchased:true } }, true);
  await h.run();
  h.$("rb-mode").value = "warn";
  h.$("rb-skip").checked = true;
  await h.$("rb-save").onclick();
  assert.equal(h.$("rb-mode").value, "strict");
  assert.equal(h.$("rb-skip").checked, true);
  assert.equal(h.$("rb-state").textContent, "Saved");
});

test("the Unsaved changes text follows either control and clears when both match the saved values", async () => {
  const h = harness({ get:{ release_bom_check:"warn", release_bom_skip_purchased:false } }, true);
  await h.run();
  h.$("rb-mode").value = "warn"; // The harness does not read the select option. Set the saved value here.
  h.$("rb-skip").checked = true;
  h.$("rb-skip").onchange();
  assert.equal(h.$("rb-state").textContent, "Unsaved changes", "the checkbox alone");
  h.$("rb-skip").checked = false;
  h.$("rb-skip").onchange();
  assert.equal(h.$("rb-state").textContent, "", "back to the saved value");
  h.$("rb-mode").value = "strict";
  h.$("rb-mode").onchange();
  assert.equal(h.$("rb-state").textContent, "Unsaved changes", "the select alone");
  h.$("rb-mode").value = "warn";
  h.$("rb-mode").onchange();
  assert.equal(h.$("rb-state").textContent, "");
});

test("members see the purchased parts checkbox disabled and have no save button", async () => {
  const h = harness({ get:{ release_bom_check:"warn", release_bom_skip_purchased:true } }, false);
  await h.run();
  const part = h.$("release-bom-check").innerHTML;
  assert.match(part, /<input id='rb-skip' type='checkbox' aria-describedby='rb-skip-hint' checked disabled>/);
  assert.doesNotMatch(part, /rb-save/);
});

test("members who are not admins see the setting but cannot change it", async () => {
  const h = harness({ get:{ release_bom_check:"strict" } }, false);
  await h.run();
  const part = h.$("release-bom-check").innerHTML;
  assert.match(part, /<select id='rb-mode' aria-describedby='rb-hint' disabled>/);
  assert.doesNotMatch(part, /rb-save/);
});

test("a failed load says so, keeps the approval card, and offers to try again", async () => {
  const cfg = { get: new Error("network error") };
  const h = harness(cfg, true);
  await h.run();
  assert.match(h.$("release-bom-check").innerHTML, /not loaded: network error/);
  assert.match(h.box.innerHTML, /id='ra-on'/, "the approval card still shows");
  cfg.get = { release_bom_check:"strict" };
  await h.$("rb-retry").onclick();
  assert.match(h.$("release-bom-check").innerHTML, /<option value='strict' selected>/);
});

// The release dialog (issue #220): the sentence about a strict organization follows the warnings.
const STRICT_SENTENCE = "This organization refuses a production release while a part has no production release or is not in the PDM.";

function dialogHarness(setting, warnings){
  const modals = [];
  const ctx = loadFunctions(["esc", "releaseKindOf", "releaseItem", "releaseItemNow", "releaseRebuiltHTML", "unresolvedWarningHTML", "lockSummary", "clockTime"], {
    DETAIL: { id: "item", revs: [], data: { head_version: { id: "v27", seq: 27, author_name: "Ana", committed_at: "2026-11-20T14:05:00Z" }, lock: null } },
    openModal: async (title, fields, opt, extra) => { modals.push({ title, fields, extra }); return null; },
    api: async (method, url) => {
      if (url.includes("/bom?limit=500")) return { warnings };
      if (url === "/settings/release-bom") return { release_bom_check: setting };
      if (url.endsWith("?kind=preliminary")) return { label: "P1" };
      if (url.endsWith("/revisions/next")) return { label: "B" };
      return { head_version: { id: "v27", seq: 27 } };
    },
    toast: () => {}, refreshApprovalsBadge() {}, CUR_RELOAD: null,
  });
  return { ctx, modals };
}

const unreleased = { code: "child_unreleased", child_item_id: "item-b", part_number: "CH-2", version: 1, name: null };
const obsolete = { code: "child_obsolete", child_item_id: "item-c", part_number: "CH-3", version: 1, name: null };
const name = { code: "unresolved_reference", child_item_id: null, part_number: "", version: null, name: "far.sc" };

test("a strict organization says below the warnings that the release is refused", async () => {
  const h = dialogHarness("strict", [unreleased]);
  await h.ctx.releaseItem();
  const note = h.modals[0].extra;
  assert.match(note, new RegExp("id='bom-strict-note'>" + STRICT_SENTENCE));
  assert.ok(note.indexOf(STRICT_SENTENCE) > note.indexOf("CH-2 has no release"), "the sentence is below the list");
});

test("a phantom with unknown bodies gives no strict sentence, even in strict", async () => {
  const phantom = { code: "phantom_bodies_unknown", child_item_id: "item-p", part_number: "PH-1", version: 1, name: null };
  const h = dialogHarness("strict", [phantom]);
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /PH-1 is a phantom, and the PDM cannot tell if it has bodies of its own/);
  assert.doesNotMatch(h.modals[0].extra, /refuses a production release/);
});

test("a name that the PDM does not hold and a preliminary child also get the sentence in strict", async () => {
  const preliminary = { ...unreleased, code: "child_preliminary" };
  const named = dialogHarness("strict", [name]);
  await named.ctx.releaseItem();
  assert.match(named.modals[0].extra, new RegExp(STRICT_SENTENCE));
  const pre = dialogHarness("strict", [preliminary]);
  await pre.ctx.releaseItem();
  assert.match(pre.modals[0].extra, new RegExp(STRICT_SENTENCE));
});

test("a warn organization lists the warnings with no strict sentence", async () => {
  const h = dialogHarness("warn", [unreleased, name]);
  await h.ctx.releaseItem();
  assert.match(h.modals[0].extra, /CH-2 has no release/);
  assert.doesNotMatch(h.modals[0].extra, /refuses a production release/);
});

test("an obsolete child gets the strict sentence only when it has no production release", async () => {
  // An obsolete child with no release gives both codes for one child item.
  const both = { ...unreleased, child_item_id: "item-c", part_number: "CH-3" };
  const noRelease = dialogHarness("strict", [obsolete, both]);
  await noRelease.ctx.releaseItem();
  assert.match(noRelease.modals[0].extra, new RegExp(STRICT_SENTENCE));
  assert.match(noRelease.modals[0].extra, /CH-3 is obsolete/);
  assert.match(noRelease.modals[0].extra, /CH-3 has no release/);
  // An obsolete child with a production release gives only child_obsolete.
  const released = dialogHarness("strict", [obsolete]);
  await released.ctx.releaseItem();
  assert.doesNotMatch(released.modals[0].extra, /refuses a production release/);
  assert.match(released.modals[0].extra, /CH-3 is obsolete/);
  // A warn organization lists both codes and gives no strict sentence.
  const warn = dialogHarness("warn", [obsolete, both]);
  await warn.ctx.releaseItem();
  assert.doesNotMatch(warn.modals[0].extra, /refuses a production release/);
  assert.match(warn.modals[0].extra, /CH-3 is obsolete/);
  assert.match(warn.modals[0].extra, /CH-3 has no release/);
});
