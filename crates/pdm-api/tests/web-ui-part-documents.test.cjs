// Part documents checks for the web portal (issue #83): the item page's Files tab lists the
// documents a part owns and the shared documents linked to it; a release pins their exact
// versions; a document's where-used lists the parts that own or link it.
// Run with: node --test crates/pdm-api/tests/web-ui-part-documents.test.cjs
const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const app = fs.readFileSync(path.join(__dirname, "../static/app.js"), "utf8");
const routes = fs.readFileSync(path.join(__dirname, "../src/routes.rs"), "utf8");
const db = fs.readFileSync(path.join(__dirname, "../../pdm-db/src/lib.rs"), "utf8");
const migrate = fs.readFileSync(path.join(__dirname, "../../pdm-db/src/migrate.rs"), "utf8");
const roles = fs.readFileSync(path.join(__dirname, "../src/roles.rs"), "utf8");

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
const esc = s => String(s).replace(/[&<>"']/g, c => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", "\"": "&quot;", "'": "&#39;" })[c]);
const DOC_OWNED = {
  document_id: "doc1", part_number: "DOC-000001", description: "", classification: "DOC",
  owned: true, role: "owned", filename: "bearing-datasheet.pdf", mime_type: "application/pdf",
  head_version_id: "v9", head_seq: 2, head_committed_at: "2026-12-13T10:00:00Z",
  head_sha256: "ab", versions: 2,
};
const DOC_SHARED = {
  document_id: "doc2", part_number: "DOC-000002", description: "", classification: "DOC",
  owned: false, role: "datasheet", filename: "safety-sheet.pdf", mime_type: "application/pdf",
  head_version_id: "v3", head_seq: 1, head_committed_at: "2026-12-12T10:00:00Z",
  head_sha256: "cd", versions: 1,
};
const rows = (docs, canEdit) =>
  loadFunctions(["filesRowsHtml"], { esc, kindBadge: () => "PDF", fmtTime: () => "1d ago" }).filesRowsHtml(docs, canEdit);

test("the Files tab rows show name, part number, type, source, versions and the right actions", () => {
  const html = rows([DOC_OWNED, DOC_SHARED], true);
  assert.match(html, /<a href='#\/items\/doc1'>bearing-datasheet\.pdf<\/a>/);
  assert.match(html, /<div class='dim mono'[^>]*>DOC-000001<\/div>/);
  assert.match(html, /<span class='badge'>Owned<\/span>/);
  assert.match(html, /v2 · 2 versions/);
  assert.match(html, /data-fpreview='doc1'/);
  assert.match(html, /data-fnew='doc1'/);
  assert.match(html, /data-fdel='doc1'/, "an owned document is deleted, not unlinked");
  assert.doesNotMatch(html, /data-funlink='doc1'/);
  assert.match(html, /<span class='dim'>Shared · datasheet<\/span>/);
  assert.match(html, /data-funlink='doc2'/, "a shared document is unlinked, not deleted");
  assert.doesNotMatch(html, /data-fdel='doc2'/);
});

test("a viewer keeps Preview but no edit actions, and a document without a version says so", () => {
  const html = rows([DOC_OWNED], false);
  assert.match(html, /data-fpreview='doc1'/, "preview is a read action, open to every member");
  assert.doesNotMatch(html, /data-f(new|del|unlink)/);
  const bare = rows([{ ...DOC_SHARED, filename: "", head_version_id: null, head_seq: null,
    head_committed_at: null, versions: 0 }], true);
  assert.match(bare, /\(no file\)/);
  assert.match(bare, /<span class='dim'>no version yet<\/span>/);
  assert.doesNotMatch(bare, /data-fpreview/, "a document without a version has nothing to preview");
});

test("the release pins cell lists each pinned document with its role, part number and version", () => {
  const c = loadFunctions(["revisionDocumentsCell"], { esc });
  assert.equal(c.revisionDocumentsCell({}), "<span class='dim'>—</span>");
  assert.equal(c.revisionDocumentsCell({ documents: [] }), "<span class='dim'>—</span>");
  const html = c.revisionDocumentsCell({ documents: [
    { role: "owned", part_number: "DOC-000001", shared: false, filename: "bearing.pdf", seq: 2 },
    { role: "datasheet", part_number: "DOC-000002", shared: true, filename: "safety.pdf", seq: 1 },
  ]});
  assert.match(html, /<summary>2 pinned<\/summary>/);
  assert.match(html, /owned<\/td><td><span class='mono'>DOC-000001<\/span><\/td><td>bearing\.pdf <span class='dim'>v2<\/span>/);
  assert.match(html, /datasheet<\/td><td><span class='mono'>DOC-000002<\/span> <span class='dim'>shared<\/span><\/td><td>safety\.pdf <span class='dim'>v1<\/span>/);
});

test("the where-used count and tab cover the parts that own or link the item as a document", () => {
  const W = {
    nc_programs: [], nests: [], production_jobs: [], assemblies: [],
    document_parts: [
      { item_id: "p1", part_number: "SC-000001", description: "Bracket", owned: true, role: "owned" },
      { item_id: "p2", part_number: "SC-000002", description: "", owned: false, role: "datasheet" },
    ],
  };
  const h = loadFunctions(["whereUsedCount"], {});
  assert.equal(h.whereUsedCount({ where_used: W, limit: 200 }), 2);
  assert.equal(h.whereUsedCount({ where_used: { ...W, document_parts: [] }, limit: 200 }), null);
  const box = { innerHTML: "" };
  const ctx = loadFunctions(["whereUsedRows", "versionChangeTag", "enumLabel", "whereUsedCount", "tabWhereUsed"], {
    ENUM_LABELS: {}, esc, fmtDate: () => "", fmtTime: () => "1d ago",
    DETAIL: { id: "doc", data: { head_version: null }, whereUsed: { where_used: W, limit: 200 } },
  });
  ctx.tabWhereUsed(box);
  assert.match(box.innerHTML, /<h3 class='sec'>Documents<\/h3>/);
  assert.match(box.innerHTML, /<a href='#\/items\/p1'>SC-000001<\/a> <span class='dim'>Bracket<\/span><\/td><td>Owns this document/);
  assert.match(box.innerHTML, /<a href='#\/items\/p2'>SC-000002<\/a><\/td><td>Links to this document · datasheet/);
});

test("the release dialog says which documents it pins, and the Files tab is wired to the API", () => {
  assert.match(app, /const docs = DETAIL\.docs \|\| \[\];/);
  assert.match(app, /The release also pins/);
  assert.match(app, /api\("GET", "\/items\/" \+ id \+ "\/documents"\)/);
  assert.match(app, /api\("POST", "\/items\/" \+ DETAIL\.id \+ "\/documents"/);
  assert.match(app, /api\("POST", "\/items\/" \+ DETAIL\.id \+ "\/document-links"/);
  assert.match(app, /api\("DELETE", "\/items\/" \+ DETAIL\.id \+ "\/documents\/" \+ documentId\)/);
  assert.match(app, /api\("DELETE", "\/items\/" \+ DETAIL\.id \+ "\/document-links\/" \+ documentId\)/);
  assert.match(app, /\["files", "Files", \(DETAIL\.docs \|\| \[\]\)\.length \|\| null\],/);
  assert.match(app, /else if \(t === "files"\) tabFiles\(box\);/);
});

test("the server has the four routes, the editor roles, the migration and the capability", () => {
  assert.match(routes, /\.route\(\s*"\/items\/\{item_id\}\/documents",\s*get\(list_item_documents\)\.post\(create_item_document\),\s*\)/);
  assert.match(routes, /\.route\(\s*"\/items\/\{item_id\}\/documents\/\{document_id\}",\s*delete\(delete_item_document\),\s*\)/);
  assert.match(routes, /\.route\("\/items\/\{item_id\}\/document-links", post\(link_item_document\)\)/);
  assert.match(routes, /\.route\(\s*"\/items\/\{item_id\}\/document-links\/\{document_id\}",\s*delete\(unlink_item_document\),\s*\)/);
  assert.match(routes, /"part_documents",/);
  for (const entry of [
    ["POST", "/items/{item_id}/documents"],
    ["DELETE", "/items/{item_id}/documents/{document_id}"],
    ["POST", "/items/{item_id}/document-links"],
    ["DELETE", "/items/{item_id}/document-links/{document_id}"],
  ])
    assert.ok(roles.includes(`("${entry[0]}", "${entry[1]}", Editor)`), entry.join(" "));
  assert.match(migrate, /\(61, MIGRATION_0061\)/);
  assert.match(migrate, /0061_part_documents\.sql/);
});

test("the database hides owned documents from the lists and pins them at release", () => {
  assert.match(db, /AND i\.document_of IS NULL/, "the item lists skip documents a part owns");
  assert.match(db, /WHERE org_id = \$1 AND archived_at IS NULL AND document_of IS NULL/);
  const rel = db.slice(db.indexOf("async fn release_revision_in("), db.indexOf("async fn refuse_second_label("));
  assert.match(rel, /pin_release_documents\(&mut \*tx, org_id, revision\.id, item_id\)\.await\?;/,
    "the release pins the part's documents in its own transaction");
  assert.match(db, /INSERT INTO release_documents \(org_id, revision_id, item_id, document_id, version_id,/);
  assert.match(db, /pub async fn document_where_used\(/);
  assert.match(db, /pub async fn list_part_documents\(/);
  assert.match(db, /pub async fn create_owned_document\(/);
  assert.match(db, /pub async fn link_document\(/);
  assert.match(db, /pub async fn unlink_document\(/);
  assert.match(db, /pub async fn revision_documents\(/);
});

test("the review fixes: archived documents stay out of the pins and deletable, documents nest nowhere, moves and checkouts are guarded", () => {
  // pinable_documents leaves archived documents out (both halves of the union).
  const pin = db.slice(db.indexOf("pub async fn pinable_documents("), db.indexOf("fn document_pin_changes("));
  assert.ok(pin.includes("d.document_of = $2 AND d.archived_at IS NULL"), "owned half filters archived");
  assert.ok(pin.includes("l.item_id = $2 AND d.archived_at IS NULL"), "shared half filters archived");
  // A request stores the documents it would pin; approving after a change refuses.
  assert.match(db, /release_documents =\s+Some\(serde_json::to_value\(&docs\)/,
    "create_approval_request captures the documents at request time");
  assert.match(db, /conflict_because\(\s*"release_documents_changed"/,
    "decide_approval_request refuses when the documents changed");
  assert.match(db, /fn document_pin_changes\(/);
  // A document cannot own or link a document.
  assert.match(db, /a document cannot own documents/);
  assert.match(db, /a document cannot link documents/);
  // The part's owned document record includes archived documents (the delete finds them).
  assert.match(db, /pub async fn owned_document_record\(/);
  // A move takes the part's owned documents with it.
  assert.match(db, /UPDATE items SET folder_id = \$3\s+WHERE document_of = \$1 AND org_id = \$2/);
  // Deleting a part refuses while one of its documents is checked out.
  assert.match(db, /a document of this item has an active checkout lock/);
});

test("the approval dialog shows the documents the request pins, and the delete dialog says the server may refuse", () => {
  const c = loadFunctions(["approvalPinsNote"], { esc });
  assert.equal(c.approvalPinsNote(null), "");
  assert.equal(c.approvalPinsNote({ release_documents: [] }), "");
  const note = c.approvalPinsNote({ release_documents: [
    { filename: "bearing.pdf", part_number: "DOC-1", seq: 2, shared: false },
    { filename: "", part_number: "DOC-2", seq: 1, shared: true },
  ]});
  assert.match(note, /Approving also pins 2 documents/);
  assert.match(note, /<span class='mono'>bearing\.pdf<\/span> v2/);
  assert.match(note, /<span class='mono'>DOC-2<\/span> v1 \(shared\)/);
  assert.match(note, /checked in since the request refuses the approval/);
  const one = c.approvalPinsNote({ release_documents: [{ filename: "a.pdf", seq: 1, shared: false }] });
  assert.match(one, /pins 1 document:/);
  // The delete dialog no longer promises what the deferred foreign key refuses.
  const del = app.slice(app.indexOf("async function deleteOwnedDocument("),
    app.indexOf("async function unlinkSharedDocument("));
  assert.match(del, /server refuses the delete/);
  assert.doesNotMatch(del, /can no longer be opened/);
});

test("the audit actions have plain-language labels and icons", () => {
  for (const a of ["item.document_added", "item.document_linked", "item.document_unlinked", "item.document_deleted"]) {
    assert.ok(app.includes(`"${a}":`), a + " has a label or an icon");
  }
  assert.match(app, /"item\.document_added":"added a document to \{t\}"/);
  assert.match(app, /"item\.document_unlinked":"unlinked a document from \{t\}"/);
});