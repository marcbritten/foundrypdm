// The production package dialog (issue #187): the request body built from the
// dialog's controls, the summary toast from the server's x-package-summary
// header, and the Package buttons in the selection bulk bar and the item
// detail header. Run with: node --test crates/pdm-api/tests/web-ui-package.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8").replace(/\r\n/g, "\n");

function loadFunctions(names, globals){
  const context = vm.createContext(globals || {});
  for (const name of names){
    const start = app.indexOf("function " + name + "(");
    assert(start >= 0, "missing function " + name);
    const rest = app.slice(start);
    const end = rest.search(/\n(?:async )?function /);
    const text = app.slice(start, end < 0 ? app.length : start + end);
    vm.runInContext(text, context);
  }
  return context;
}
function ctx(){
  return loadFunctions(["packageRequestBody", "packageSummaryText"]);
}

test("the request body carries the selection, the formats, the policy and the children", () => {
  const c = ctx();
  // The body is built inside the vm context, whose objects have their own
  // prototypes: compare it as JSON, not with strict deepEqual.
  const body = c.packageRequestBody(["i1", "i2"], {
    native: true, step: true, pdf: false, dxf: true,
    version: "released", includeChildren: true,
  });
  assert.equal(
    JSON.stringify(body),
    JSON.stringify({
      items: ["i1", "i2"],
      formats: ["native", "step", "dxf"],
      version: "released",
      include_children: true,
    }),
  );
  // Nothing checked: the body carries no formats; the dialog refuses it
  // before sending (the server defaults to the native files for API clients).
  const empty = c.packageRequestBody(["i1"], { version: "latest" });
  assert.deepEqual(JSON.parse(JSON.stringify(empty.formats)), []);
  assert.equal(empty.version, "latest");
  assert.equal(empty.include_children, false);
  // An unknown policy value falls back to latest.
  assert.equal(c.packageRequestBody(["i1"], { native: true, version: "whatever" }).version, "latest");
});

test("the summary toast names the counts and says what to do about them", () => {
  const c = ctx();
  const text = c.packageSummaryText("items=3;files=7;queued=1;missing=2;bytes=12345");
  assert(text.includes("3 item(s)"), text);
  assert(text.includes("7 file(s)"), text);
  assert(text.includes("1 output(s) are being generated in the background"), text);
  assert(text.includes("build the package again"), text);
  assert(text.includes("2 output(s) are missing"), text);
  assert(text.includes("manifest.json"), text);
  // A clean package: just the counts.
  const clean = c.packageSummaryText("items=2;files=4;queued=0;missing=0;bytes=99");
  assert.equal(clean, "Package built: 2 item(s) · 4 file(s).");
  // A missing header reads as zeros, never a crash.
  assert(c.packageSummaryText("").includes("0 item(s)"));
});

test("Package is offered from the selection bulk bar and the item detail header", () => {
  // The bulk bar of the Items view.
  assert(app.includes("id='bpackage'"), "the bulk bar has a Package button");
  assert(app.includes("openPackageDialog([...ROUTE._sel], {})"), "it packages the selection");
  // The item detail header, next to Download.
  assert(app.includes("id='dpackage'"), "the item detail has a Package button");
  assert(app.includes("openPackageDialog([id], { assembly: it.classification })"),
    "it packages the item, pre-ticking children for an assembly");
  // The dialog itself: the four formats, the version policy and the children box.
  assert(app.includes("pkg-f-native") && app.includes("pkg-f-step") &&
    app.includes("pkg-f-pdf") && app.includes("pkg-f-dxf"), "the four format boxes");
  assert(app.includes("pkg-children"), "the include-children box");
  assert(app.includes("Released versions only"), "the released policy");
  assert(app.includes("Latest versions"), "the latest policy");
  // The build sends the request itself so the summary header can be read,
  // and a refusal (a released-only package meeting an unreleased item)
  // shows in the dialog.
  assert(app.includes("x-package-summary"), "the summary header is read");
  assert(app.includes("Pick at least one format."), "an empty format choice is refused");
  // The audit event has its phrase.
  assert(app.includes('"package.created":"built a production package"'), "the activity phrase");
});
