// Project covers are fitted to the card and loaded as their own file, not inlined in the
// project list. Run with: node --test crates/pdm-api/tests/web-ui-project-cover.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const STATIC = path.join(__dirname, "../static");
const app = fs.readFileSync(path.join(STATIC, "app.js"), "utf8");
const css = fs.readFileSync(path.join(STATIC, "style.css"), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");

function loadFunctions(names){
  const context = vm.createContext({});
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

function ruleDecls(selector){
  const found = [...css.matchAll(/([^{}]+)\{([^{}]*)\}/g)].filter(m => m[1].trim() === selector);
  assert(found.length > 0, "a rule for " + selector);
  return new Map(found.flatMap(m => m[2].split(";").map(d => d.match(/^\s*([-\w]+)\s*:\s*([\s\S]+?)\s*$/))
    .filter(Boolean).map(d => [d[1], d[2]])));
}

const { coverFitSize, projectCover } = loadFunctions(["coverFitSize", "projectCover"]);

test("a cover fits inside the card frame and is not upscaled", () => {
  // Same frame as COVER_MAX_W / COVER_MAX_H in project_image.rs: 800×200.
  // The function runs in a vm, so compare the numbers rather than the object.
  const wide = coverFitSize(2000, 100);
  assert.equal(wide.w, 800);
  assert.equal(wide.h, 40);
  const square = coverFitSize(1000, 1000);
  assert.equal(square.w, 200);
  assert.equal(square.h, 200);
  const small = coverFitSize(40, 20);
  assert.equal(small.w, 40);
  assert.equal(small.h, 20);
});

const ITEM_A = "11111111-1111-4111-8111-111111111111";
const ITEM_B = "22222222-2222-4222-8222-222222222222";

test("project cards point at the cover file and do not inline the bytes", () => {
  const html = projectCover({ id:"p1", has_image:true, image_data:"data:image/jpeg;base64,AAAA" }, "pcard-cover");
  assert.match(html, /data-cover='\/projects\/p1\/cover'/);
  assert.doesNotMatch(html, /src=/);
  assert.doesNotMatch(html, /AAAA/);
  assert.equal(projectCover({ id:"p1", image_data:"data:image/jpeg;base64,AAAA" }, "pcard-cover"), "");
  assert.match(
    projectCover({ id:"p1", has_image:true, main_assembly_id:"item-9" }, "explorer-cover"),
    /data-thumb='\/items\/item-9\/thumbnail'/
  );
});

test("a project with no cover shows a collage of item thumbnails", () => {
  const html = projectCover({
    id:"p1",
    cover_item_ids:[ITEM_A, "not-an-id", ITEM_B, ITEM_A, ITEM_B, ITEM_A]
  }, "pcard-cover");
  assert.match(html, /pcov-collage/);
  assert.match(html, /data-n='2'/);
  assert.match(html, new RegExp("data-thumb='/items/" + ITEM_A + "/thumbnail'"));
  assert.match(html, new RegExp("data-thumb='/items/" + ITEM_B + "/thumbnail'"));
  assert.doesNotMatch(html, /not-an-id/);
  assert.doesNotMatch(html, /src=/);
  assert.equal(projectCover({ id:"p1", cover_item_ids:[] }, "pcard-cover"), "");
  const covered = projectCover({
    id:"p1", has_image:true, cover_item_ids:[ITEM_A]
  }, "pcard-cover");
  assert.match(covered, /data-cover=/);
  assert.doesNotMatch(covered, /pcov-collage/);
  const main = projectCover({
    id:"p1", main_assembly_id:"item-9", cover_item_ids:[ITEM_A]
  }, "explorer-cover");
  assert.match(main, /data-thumb='\/items\/item-9\/thumbnail'/);
  assert.doesNotMatch(main, /pcov-collage/);
});

test("cover frames show the whole image", () => {
  for (const selector of [".explorer-cover", ".pcard-cover", ".cover-prev"]) {
    assert.equal(ruleDecls(selector).get("object-fit"), "contain", selector);
  }
  assert.equal(ruleDecls(".pcov-collage").get("display"), "grid");
  assert.equal(ruleDecls(".pcov img").get("object-fit"), "cover");
  const square = ruleDecls('.explorer-cover.pcov-collage[data-n="3"], .explorer-cover.pcov-collage[data-n="4"]');
  assert.equal(square.get("grid-template-columns"), "repeat(2, minmax(0, 1fr))");
});
