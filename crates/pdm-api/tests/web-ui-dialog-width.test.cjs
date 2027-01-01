// Portal dialogs on a phone: the window fits a screen under 424 px with 12 px on each side, keeps
// its width from 424 px up, and wide content scrolls in the body instead of out of the window.
// Run with: node --test crates/pdm-api/tests/web-ui-dialog-width.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const read = f => fs.readFileSync(path.join(__dirname, "../static", f), "utf8").replace(/\r\n/g, "\n");
const css = read("style.css").replace(/\/\*[\s\S]*?\*\//g, "");
const app = read("app.js");

function ruleDecls(selector){
  const found = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)].filter(m => m[1].trim() === selector);
  assert(found.length > 0, "a rule for " + selector);
  return new Map(found.flatMap(m => m[2].split(";").map(d => d.match(/^\s*([-\w]+)\s*:\s*([\s\S]+?)\s*$/))
    .filter(Boolean).map(d => [d[1], d[2]])));
}

test("the dialog window keeps 12 px on each side of a narrow screen and its width from 424 px up", () => {
  const m = ruleDecls(".modal");
  assert.equal(m.get("min-width"), "min(400px, calc(100vw - 24px))");
  assert.equal(m.get("max-width"), "min(560px, calc(100vw - 24px))");
  assert.equal(m.get("width"), "94vw");
});

test("no dialog rule has a fixed minimum width that is wider than a phone", () => {
  const rules = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)].filter(r => /\.(modal|quickpv)\b/.test(r[1]));
  assert(rules.length > 5, "the dialog rules are found");
  for (const [, selector, body] of rules){
    assert(!/min-width\s*:\s*\d{3,}px/.test(body), selector.trim() + " has a fixed min-width: " + body.trim());
  }
});

test("wide content scrolls in the body, and a long title or button row stays in the window", () => {
  assert.equal(ruleDecls(".modal-body").get("overflow-x"), "auto");
  const h3 = ruleDecls(".modal-head h3");
  assert.equal(h3.get("min-width"), "0");
  assert.equal(h3.get("overflow-wrap"), "anywhere");
  assert.equal(ruleDecls(".modal-foot").get("flex-wrap"), "wrap");
});

test("the version picker of the quick preview is no wider than the dialog", () => {
  assert(app.includes('sel.style.maxWidth = "min(380px, 100%)"'), "the picker keeps to the body width");
});
