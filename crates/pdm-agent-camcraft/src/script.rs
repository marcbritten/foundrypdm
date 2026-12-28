//! The job scripts the agent runs through `camcraft-cli script`. Each script is a short program
//! that CamCraft runs with no window, and each one answers with its last expression as JSON.
//!
//! - [`build_script`]: template, then model, then the placement check, then the shop's build steps, then save.
//! - [`repoint_steps`]: before the save, points a template's post and machine at this computer's shop folder.
//! - [`report_script`]: a saved job's operations and report, with no generating.
//! - [`files_script`] and [`job_files`]: the setups, the machine and the operations of a saved job.
//!   The script only reads. [`job_files`] decides which posts the job reads.
//! - [`post_script`] and [`post_verdict`]: generate, verify, and post only when verify is clean.
//! - [`refresh_model_script`]: import a job's pinned model again when the job holds another version of it.
//!   Both the build and the refresh check the imported model against the design's box (`PLACE_JS`).
//!
//! - Every value goes into a script as JSON, which JavaScript reads as it is, so no path or tool
//!   name can turn into code. The scripts use plain ES5 and ES2015 only, because CamCraft runs them
//!   in boa.
//! - Each step's result is kept. The first failure stops a build before `save`, so a half-built
//!   job is never saved.
//! - The build script builds only. Generating toolpaths is part of [`post_script`], because
//!   generating a large model can take minutes [run 2026-11-22].

use crate::cli::RunOutcome;
use serde_json::{Value, json};
use std::path::Path;

/// The placement check (2026-12-12): the imported model must be where the design puts it (`EXPECT`, in mm).
/// It is shared by the build and the refresh scripts. Plain ES5 and ES2015 only.
const PLACE_JS: &str = r#"// The placement check: the imported model must be where the design puts it (EXPECT, in mm).
function norm(p) { return p.split("\\").join("/").toLowerCase(); }
const AXES = ["x", "y", "z"];
function mm(v) { return String(Math.round(v * 1000) / 1000); }
function boxText(b) { return AXES.map(function (a, i) { return a + " " + mm(b.min[i]) + ".." + mm(b.max[i]); }).join(", "); }
function isNum(v) { return typeof v === "number" && isFinite(v); }
function checkPlace(path) {
  const models = (cam.call("get_job", {summary: true}).models || []).filter(function (x) { return x.source && x.source.path && norm(x.source.path) === norm(path); });
  if (models.length === 0) throw new Error("the job holds no model linked to " + path + ", so the agent cannot check where CamCraft put it");
  const got = {min: [Infinity, Infinity, Infinity], max: [-Infinity, -Infinity, -Infinity]};
  models.forEach(function (x) {
    const b = x.bounds;
    if (!b || !b.min || !b.max) throw new Error("CamCraft gave no bounds for the model " + x.name);
    for (let i = 0; i < 3; i++) {
      if (!isNum(b.min[i]) || !isNum(b.max[i])) throw new Error("CamCraft gave no bounds for the model " + x.name);
      got.min[i] = Math.min(got.min[i], b.min[i]);
      got.max[i] = Math.max(got.max[i], b.max[i]);
    }
  });
  let worst = 0;
  let at = "";
  for (let i = 0; i < 3; i++) {
    const dmin = Math.abs(got.min[i] - EXPECT.min[i]);
    if (dmin > worst) { worst = dmin; at = AXES[i] + " min"; }
    const dmax = Math.abs(got.max[i] - EXPECT.max[i]);
    if (dmax > worst) { worst = dmax; at = AXES[i] + " max"; }
  }
  const names = models.map(function (x) { return x.name; }).join(", ");
  if (worst > EXPECT.tolerance_mm) {
    throw new Error("the model " + names + " is not where the design puts it. CamCraft has it at " + boxText(got) +
      " mm. The design has its bodies at " + boxText(EXPECT) + " mm. The largest difference is " + mm(worst) +
      " mm (" + at + "). The design may hold a placed or linked component that CamCraft did not place.");
  }
  return {model: names, bounds: got, largest_difference_mm: worst};
}
"#;

/// What to build.
pub struct BuildSpec<'a> {
    /// A template project: the machine, the post and the tools with their controller numbers.
    pub template: &'a Path,
    /// The pinned copy of the piece; `None` for a manual setup with no model.
    pub model: Option<&'a Path>,
    /// Where the job is saved.
    pub job: &'a Path,
    /// Shop build steps after the import, each `{tool, args}` for `cam.call`.
    pub steps: &'a [Value],
    /// The box the imported model must have, the `expect_bounds` argument: `{min, max, tolerance_mm}`.
    /// `None`: no placement check.
    pub expect: Option<&'a Value>,
}

fn js(v: impl Into<Value>) -> String {
    let v: Value = v.into();
    v.to_string()
}

fn path_js(p: &Path) -> String {
    js(p.to_string_lossy().replace('\\', "/"))
}

/// The build script: template, model, the placement check (when `expect` is set), build steps, save.
/// The first failure stops it, so a refused check saves nothing.
pub fn build_script(spec: &BuildSpec) -> String {
    let model = spec.model.map(path_js).unwrap_or_else(|| "null".into());
    let expect = spec.expect.map(|v| v.to_string()).unwrap_or_else(|| "null".into());
    format!(
        r#"// Built by the PDM agent. Template, model, placement check, build steps, save; the first failure stops it.
const TEMPLATE = {template};
const MODEL = {model};
const JOB = {job};
const CALLS = {calls};
const EXPECT = {expect};
{place}
const steps = [];
let failed = false;
function step(name, fn) {{
  if (failed) return null;
  try {{
    const r = fn();
    const s = JSON.stringify(r);
    steps.push({{ step: name, ok: true, answer: s && s.length > 2000 ? s.slice(0, 2000) + "..." : r }});
    return r;
  }} catch (e) {{
    failed = true;
    steps.push({{ step: name, ok: false, error: String(e) }});
    return null;
  }}
}}
step("load template", () => cam.load(TEMPLATE));
if (MODEL !== null) step("{import_step}", () => cam.import(MODEL));
if (MODEL !== null && EXPECT !== null) step("{check_step}", () => checkPlace(MODEL));
// A call may name the words CamCraft refuses it with when it was already done (`already_ok`).
for (const c of CALLS) step("call " + c.tool, () => {{
  try {{ return cam.call(c.tool, c.args || {{}}); }}
  catch (e) {{ if (c.already_ok && String(e).includes(c.already_ok)) return {{ already: String(e) }}; throw e; }}
}});
step("save job", () => cam.save(JOB));
// The machine is read after the save, on its own. A failed read does not fail the build.
let machine = null;
if (!failed) {{
  try {{
    const j = cam.call("get_job", {{summary: true}});
    machine = j.machine ? j.machine.path : null;
  }} catch (e) {{
    machine = null;
  }}
}}
({{ ok: !failed, steps: steps, machine: machine }})
"#,
        template = path_js(spec.template),
        job = path_js(spec.job),
        calls = js(Value::Array(spec.steps.to_vec())),
        expect = expect,
        place = PLACE_JS,
        import_step = pdm_agent_core::connector::IMPORT_MODEL_STEP,
        check_step = pdm_agent_core::connector::CHECK_PLACE_STEP,
    )
}

/// A script that reads a saved job: its operations, its report and its machine, with no generating.
pub fn report_script(job: &Path) -> String {
    format!(
        r#"// Built by the PDM agent: read a job's operations, report and machine.
cam.load({job});
const j = cam.call("get_job", {{summary: true}});
({{ operations: cam.operations(), report: cam.report(), machine: j.machine ? j.machine.path : null }})
"#,
        job = path_js(job)
    )
}

/// A script that reads a saved job's setups, its document machine, its operations and its models. It
/// judges nothing: [`job_files`] does.
pub fn files_script(job: &Path) -> String {
    format!(
        r#"// Built by the PDM agent: read a job's setups, machine and operations. Nothing is judged here.
cam.load({job});
const j = cam.call("get_job", {{summary: false}});
const machine = j.machine ? {{path: j.machine.path, has_definition: j.machine.definition !== null && j.machine.definition !== undefined}} : null;
({{
  setups: j.setups ? j.setups.map(function (s) {{ return {{name: s.name, post: s.post, posts_with: s.posts_with}}; }}) : null,
  machine: machine,
  models: j.models ? j.models.map(function (m) {{ return {{name: m.name, source: m.source || null}}; }}) : null,
  operations: j.operations ? j.operations.map(function (o) {{ return {{name: o.name, setup: o.setup}}; }}) : null
}})
"#,
        job = path_js(job)
    )
}

/// A script that posts a saved job. It generates every operation, verifies the whole job, and
/// posts only when verify is clean. It never saves the job.
///
/// With `cps`, CamCraft posts with that post file for this run only, and the job is not changed.
/// From CamCraft 0.34.0, verify loads the post file that each setup names. So before it generates,
/// the script gives `cps` to each declared setup that posts with a post file (`posts_with` ends in
/// `.cps`), with `set_setup_post`, in the loaded job only. A setup with a built-in post and the
/// implicit setup of a job with no declared setup keep their post.
pub fn post_script(job: &Path, out: &Path, cps: Option<&Path>) -> String {
    let (stand_in, post) = match cps {
        Some(c) => (
            format!(
                r#"// This computer's copy of the post file stands in for the one each setup names, in the loaded job only.
const setups = cam.call("get_job", {{summary: false}}).setups || [];
setups.forEach(function (s) {{
  if (typeof s.name === "string" && typeof s.posts_with === "string" && s.posts_with.toLowerCase().endsWith(".cps")) {{
    cam.call("set_setup_post", {{setup: s.name, post: {cps}}});
  }}
}});
"#,
                cps = path_js(c)
            ),
            format!("cam.post({{to: {}, cps: {}}})", path_js(out), path_js(c)),
        ),
        None => (String::new(), format!("cam.post({{to: {}}})", path_js(out))),
    };
    format!(
        r#"// Built by the PDM agent: generate, verify, then post only when verify is clean. Nothing is saved.
cam.load({job});
{stand_in}cam.generate();
const verify = cam.verify();
const post = verify.ok === true ? {post} : null;
({{ ok: verify.ok === true && post !== null, verify: verify, post: post }})
"#,
        job = path_js(job),
        stand_in = stand_in,
        post = post
    )
}

/// A script that imports a job's pinned model again when the job holds another version of it.
/// The model linked to `linked` (else `model`) is imported again from `model`, under its own name,
/// so it replaces the old copy, and the job is saved only then. With `expect`, the imported model
/// must have the design's box, checked after the import and before the save. A job with no model
/// linked to `linked` is refused. A refused import answers `ok: false` with the step "import model",
/// and a refused check with "check model place". Either saves nothing.
pub fn refresh_model_script(job: &Path, model: &Path, sha256: &str, linked: Option<&Path>, expect: Option<&Value>) -> String {
    let expect = expect.map(|v| v.to_string()).unwrap_or_else(|| "null".into());
    format!(
        r#"// Built by the PDM agent: import the job's pinned model again when the job holds another version of it.
const JOB = {job};
const MODEL = {model};
const LINKED = {linked};
const SHA = {sha};
const EXPECT = {expect};
cam.load({job});
{place}
function linked(path) {{
  const models = cam.call("get_job", {{summary: true}}).models || [];
  return models.filter(function (x) {{ return x.source && x.source.path && norm(x.source.path) === norm(path); }})[0];
}}
const m = linked(LINKED);
if (!m) throw new Error("the job holds no model linked to " + LINKED);
const from = m.source.sha256;
let refreshed = false;
let refused = null;
let refusedStep = "{import_step}";
if (m.source.sha256 !== SHA || norm(LINKED) !== norm(MODEL)) {{
  try {{ cam.import(MODEL, m.name); }} catch (e) {{ refused = String(e); }}
  if (refused === null && EXPECT !== null) {{
    try {{ checkPlace(MODEL); }} catch (e) {{ refused = String(e); refusedStep = "{check_step}"; }}
  }}
  if (refused === null) {{
    cam.save(JOB);
    refreshed = true;
  }}
}}
const now = refused === null ? linked(MODEL) : null;
(refused !== null
  ? {{ ok: false, step: refusedStep, error: refused, model: m.name }}
  : {{ ok: true, refreshed: refreshed, model: m.name, from_sha256: from, to_sha256: now ? now.source.sha256 : null }})
"#,
        job = path_js(job),
        model = path_js(model),
        linked = path_js(linked.unwrap_or(model)),
        sha = js(sha256),
        expect = expect,
        place = PLACE_JS,
        import_step = pdm_agent_core::connector::IMPORT_MODEL_STEP,
        check_step = pdm_agent_core::connector::CHECK_PLACE_STEP,
    )
}

/// What a build run said, step by step.
#[derive(Clone, Debug, PartialEq)]
pub struct BuildResult {
    pub ok: bool,
    pub steps: Vec<Value>,
    /// The job's machine file, read after the save. `None` when that read failed.
    pub machine: Option<String>,
}

impl BuildResult {
    pub fn from_answer(answer: &Value) -> Option<BuildResult> {
        Some(BuildResult {
            ok: answer.get("ok")?.as_bool()?,
            steps: answer.get("steps")?.as_array()?.clone(),
            machine: answer.get("machine").and_then(Value::as_str).map(str::to_string),
        })
    }

    /// The failing step and its error, when one failed.
    pub fn failure(&self) -> Option<String> {
        self.steps.iter().find(|s| s.get("ok") == Some(&Value::Bool(false))).map(|s| {
            format!(
                "{}: {}",
                s.get("step").and_then(Value::as_str).unwrap_or("a step"),
                s.get("error").and_then(Value::as_str).unwrap_or("no reason given")
            )
        })
    }

    /// The failing step's name and its error, when one failed.
    pub fn failed_step(&self) -> Option<(String, String)> {
        self.steps.iter().find(|s| s.get("ok") == Some(&Value::Bool(false))).map(|s| {
            (
                s.get("step").and_then(Value::as_str).unwrap_or("a step").to_string(),
                s.get("error").and_then(Value::as_str).unwrap_or("no reason given").to_string(),
            )
        })
    }
}

/// The post entry for one setup: a `.cps` path is a shop file, anything else a CamCraft post name.
fn post_entry(setup: Value, label: &str) -> Value {
    if label.to_ascii_lowercase().ends_with(".cps") {
        json!({"setup": setup, "kind": "file", "path": label})
    } else {
        json!({"setup": setup, "kind": "named", "name": label})
    }
}

/// What a saved job reads when it is posted, from [`files_script`]'s answer: `{posts, machines,
/// problems, models}`.
///
/// The models are passed on as CamCraft gave them, `{name, source: {path, sha256}}`, or null.
///
/// - Each setup posts with `posts_with`. A setup named null is the job's implicit setup.
/// - The document post is not listed. `posts_with` already shows where it is used.
/// - The machine is listed once, with `embedded` true when CamCraft has its definition.
/// - The reader fails closed. A missing list, a setup with no `posts_with`, a missing machine and
///   an operation on an unlisted setup are each a problem.
pub fn job_files(answer: &Value) -> Value {
    let mut problems: Vec<String> = Vec::new();
    let mut posts: Vec<Value> = Vec::new();
    let mut machines: Vec<Value> = Vec::new();
    let setups: Vec<Value> = answer.get("setups").and_then(Value::as_array).cloned().unwrap_or_default();
    let names: Vec<&str> = setups.iter().filter_map(|s| s.get("name").and_then(Value::as_str)).collect();
    if setups.is_empty() {
        problems.push("CamCraft listed no setups for the job".into());
    }
    for s in &setups {
        let name = s.get("name").and_then(Value::as_str);
        let place = name.map_or_else(|| "the job".to_string(), |n| format!("setup {n}"));
        let setup = name.map_or(Value::Null, |n| json!(n));
        match s.get("posts_with").and_then(Value::as_str) {
            Some(label) => posts.push(post_entry(setup, label)),
            None => problems.push(format!("{place}: CamCraft did not say which post it posts with")),
        }
    }
    match answer.get("machine") {
        Some(m) if m.is_object() => machines.push(json!({
            "setup": null,
            "label": m.get("path").cloned().unwrap_or(Value::Null),
            "embedded": m.get("has_definition") == Some(&Value::Bool(true)),
        })),
        _ => problems.push("CamCraft listed no machine for the job".into()),
    }
    match answer.get("operations").and_then(Value::as_array) {
        Some(ops) => {
            for op in ops {
                let op_name = op.get("name").and_then(Value::as_str).unwrap_or("(unnamed)");
                match op.get("setup") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(s)) if names.contains(&s.as_str()) => {}
                    Some(other) => problems.push(format!("operation {op_name}: its setup {other} is not a listed setup")),
                }
            }
        }
        None => problems.push("CamCraft listed no operations for the job".into()),
    }
    json!({"posts": posts, "machines": machines, "problems": problems, "models": answer.get("models").cloned().unwrap_or(Value::Null)})
}

/// The reasons a verify report gives for a job it refuses. Empty when it names none.
fn refusal_reasons(envelope: &Value) -> Vec<String> {
    let verify = &envelope["verify"];
    let mut why: Vec<String> = Vec::new();
    for p in verify["gate"]["problems"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        why.push(p.to_string());
    }
    if let Some(s) = verify["gate"]["skipped"].as_str() {
        why.push(format!("the gate was skipped: {s}"));
    }
    for h in verify["held_by"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        why.push(format!("held by {h}"));
    }
    for op in verify["operations"].as_array().into_iter().flatten() {
        let status = op.get("status").and_then(Value::as_str).unwrap_or("unknown");
        if status != "ok" {
            why.push(format!("{} is {status}", op.get("name").and_then(Value::as_str).unwrap_or("an operation")));
        }
    }
    why
}

/// A [`post_script`] run, read. `Ok` is the script's answer when verify was clean and the post ran.
/// Otherwise `Err` says why, and names the gate problems and `held_by` when the verify report has them.
///
/// The envelope is read before the exit code. CamCraft exits 1 for a script whose answer says
/// `ok: false`, and the envelope still prints on stdout.
pub fn post_verdict(run: &RunOutcome) -> Result<Value, String> {
    if run.timed_out {
        return Err("the run was stopped at the time limit".into());
    }
    let envelope = match run.json() {
        Some(v) if v.get("ok").is_some_and(Value::is_boolean) => v,
        _ => return Err(format!("the script gave no answer (exit {:?}): {}", run.code, run.stderr_tail())),
    };
    if envelope.get("ok") == Some(&Value::Bool(true)) && run.code == Some(0) {
        return Ok(envelope);
    }
    let why = refusal_reasons(&envelope);
    Err(if why.is_empty() { "CamCraft did not say the job is clean".into() } else { why.join(" / ") })
}

/// This computer's shop folder: where a template's shop files are pointed when it names another
/// computer's. `local` is the folder on disk. `dir` is the shop folder's project path, such as
/// `Shop` or `Admin/Shop`.
pub struct ShopFolder<'a> {
    /// The local root. A file under it is never pointed anywhere else: the shop check judges it as it is.
    pub root: &'a Path,
    pub local: &'a Path,
    pub dir: &'a str,
}

/// The calls that point a template's post and machine at this computer's shop folder, and a note
/// for each change. `template_files` is [`files_script`]'s answer for the template.
pub fn repoint_steps(template_files: &Value, shop: &ShopFolder) -> (Vec<Value>, Vec<Value>) {
    let mut calls: Vec<Value> = Vec::new();
    let mut notes: Vec<Value> = Vec::new();
    for s in template_files.get("setups").and_then(Value::as_array).into_iter().flatten() {
        let (Some(name), Some(posts_with)) = (s.get("name").and_then(Value::as_str), s.get("posts_with").and_then(Value::as_str)) else {
            continue;
        };
        if !posts_with.to_ascii_lowercase().ends_with(".cps") {
            continue;
        }
        if let Some(t) = twin(posts_with, shop) {
            calls.push(json!({"tool": "set_setup_post", "args": {"setup": name, "post": t}}));
            notes.push(json!({"what": format!("setup {name}'s post"), "from": posts_with, "to": t}));
        }
    }
    if let Some(path) = template_files.get("machine").and_then(|m| m.get("path")).and_then(Value::as_str)
        && let Some(t) = twin(path, shop)
    {
        calls.push(json!({"tool": "load_machine", "args": {"path": t}}));
        notes.push(json!({"what": "the machine", "from": path, "to": t}));
    }
    (calls, notes)
}

/// The repoint calls, then the build steps.
pub fn with_repoints(repoint: Vec<Value>, steps: &[Value]) -> Vec<Value> {
    let mut all = repoint;
    all.extend_from_slice(steps);
    all
}

/// The copy of a shop file in this computer's shop folder, when `path` is a shop file of another
/// computer. `None` when the file is already here, is not in a shop folder, or has no copy here.
/// A file under the local root is never pointed elsewhere, whatever folder it is in.
fn twin(path: &str, shop: &ShopFolder) -> Option<String> {
    let path = path.replace('\\', "/");
    let root_text = shop.root.display().to_string().replace('\\', "/");
    let root = root_text.trim_end_matches('/');
    if path.to_lowercase().starts_with(&format!("{}/", root.to_lowercase())) {
        return None;
    }
    let local_text = shop.local.display().to_string().replace('\\', "/");
    let local = local_text.trim_end_matches('/');
    if path.to_lowercase().starts_with(&format!("{}/", local.to_lowercase())) {
        return None;
    }
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let dir: Vec<&str> = shop.dir.split('/').filter(|p| !p.is_empty()).collect();
    let n = dir.len();
    if parts.len() < n + 1 {
        return None;
    }
    let file = parts[parts.len() - 1];
    let folders = &parts[parts.len() - 1 - n..parts.len() - 1];
    if !folders.iter().zip(&dir).all(|(a, b)| a.eq_ignore_ascii_case(b)) {
        return None;
    }
    let candidate = shop.local.join(file);
    candidate.is_file().then(|| candidate.display().to_string().replace('\\', "/"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn values_go_in_as_json_never_as_code() {
        let steps = vec![json!({"tool": "fit_stock", "args": {"margin": 2}})];
        let s = build_script(&BuildSpec {
            template: Path::new(r"C:\Shop\Router.camproj"),
            model: Some(Path::new("C:/PDM/CAM/A\"); evil(); (\"/model/A.sc")),
            job: Path::new("C:/PDM/CAM/A/A.camproj"),
            steps: &steps,
            expect: None,
        });
        assert!(s.contains(r#"const TEMPLATE = "C:/Shop/Router.camproj";"#), "{s}");
        assert!(s.contains(r#"const MODEL = "C:/PDM/CAM/A\"); evil(); (\"/model/A.sc";"#), "a quote in a path stays inside the string: {s}");
        assert!(s.contains(r#"const CALLS = [{"args":{"margin":2},"tool":"fit_stock"}];"#), "{s}");
        assert!(s.contains("step(\"save job\""));
    }

    #[test]
    fn no_model_means_no_import() {
        let s = build_script(&BuildSpec { template: Path::new("t.camproj"), model: None, job: Path::new("j.camproj"), steps: &[], expect: None });
        assert!(s.contains("const MODEL = null;"));
    }

    #[test]
    fn the_machine_is_read_after_the_save_outside_the_steps() {
        let s = build_script(&BuildSpec { template: Path::new("t.camproj"), model: None, job: Path::new("j.camproj"), steps: &[], expect: None });
        let save = s.find("step(\"save job\"").unwrap();
        let read = s.rfind("cam.call(\"get_job\", {summary: true})").unwrap();
        assert!(save < read && s.contains("if (!failed)"), "{s}");
    }

    #[test]
    fn results_name_the_failing_step() {
        let r = BuildResult::from_answer(&json!({"ok": false, "machine": "C:/Shop/router.mch", "steps": [
            {"step": "load template", "ok": true, "answer": {}},
            {"step": "import model", "ok": false, "error": "Error: face 12 capped"}
        ]}))
        .unwrap();
        assert!(!r.ok);
        assert_eq!(r.failure().unwrap(), "import model: Error: face 12 capped");
        assert_eq!(r.machine.as_deref(), Some("C:/Shop/router.mch"));
        assert!(BuildResult::from_answer(&json!({"steps": []})).is_none());
        let no_machine = BuildResult::from_answer(&json!({"ok": true, "steps": []})).unwrap();
        assert_eq!(no_machine.machine, None);
    }

    #[test]
    fn failed_step_gives_the_step_and_its_error() {
        let r = BuildResult::from_answer(&json!({"ok": false, "machine": null, "steps": [
            {"step": "load template", "ok": true, "answer": {}},
            {"step": "import model", "ok": false, "error": "Error: face 12 capped"}
        ]}))
        .unwrap();
        assert_eq!(r.failed_step(), Some(("import model".to_string(), "Error: face 12 capped".to_string())));
        let clean = BuildResult::from_answer(&json!({"ok": true, "steps": [{"step": "save job", "ok": true}]})).unwrap();
        assert_eq!(clean.failed_step(), None);
    }

    #[test]
    fn the_build_script_names_the_import_step_with_the_shared_constant() {
        let s = build_script(&BuildSpec { template: Path::new("t.camproj"), model: Some(Path::new("C:/m.sc")), job: Path::new("j.camproj"), steps: &[], expect: None });
        assert!(s.contains(&format!("step(\"{}\"", pdm_agent_core::connector::IMPORT_MODEL_STEP)), "{s}");
    }

    #[test]
    fn files_script_reads_setups_machine_and_operations_as_json() {
        let s = files_script(Path::new(r"C:\Jobs\Sheet 1.camproj"));
        assert!(s.contains(r#"cam.load("C:/Jobs/Sheet 1.camproj");"#), "{s}");
        assert!(s.contains(r#"cam.call("get_job", {summary: false})"#), "{s}");
        assert!(!s.contains("?.") && !s.contains("??"), "boa needs plain ES2015: {s}");
    }

    #[test]
    fn files_script_reads_the_models_and_where_each_came_from() {
        let s = files_script(Path::new("C:/Jobs/a.camproj"));
        assert!(s.contains("models: j.models ?"), "{s}");
        assert!(s.contains("source: m.source"), "{s}");
    }

    #[test]
    fn job_files_passes_the_models_on() {
        let models = json!([{"name": "Plate", "source": {"path": "C:/PDM/CAM/Plate/model/Plate.sc", "sha256": "ab"}}]);
        let v = job_files(&json!({"setups": [{"name": "S", "posts_with": "C:/Shop/a.cps"}], "machine": {"path": "C:/Shop/a.mch", "has_definition": true}, "operations": [], "models": models}));
        assert_eq!(v["models"], models);
        let v = job_files(&answer(json!([{"name": "S", "posts_with": "C:/Shop/a.cps"}]), json!({"path": "C:/Shop/a.mch", "has_definition": true}), json!([])));
        assert_eq!(v["models"], Value::Null, "an answer with no models gives none");
    }

    #[test]
    fn refresh_model_script_imports_the_linked_model_again_only_when_it_changed() {
        let s = refresh_model_script(Path::new(r"C:\Jobs\Plate.camproj"), Path::new(r#"C:\Jobs\model\Pl"ate.sc"#), "ab12", None, None);
        assert!(s.contains(r#"cam.load("C:/Jobs/Plate.camproj");"#), "{s}");
        assert!(s.contains(r#"const MODEL = "C:/Jobs/model/Pl\"ate.sc";"#), "a quote in a path stays inside the string: {s}");
        assert!(s.contains(r#"const LINKED = "C:/Jobs/model/Pl\"ate.sc";"#), "{s}");
        assert!(s.contains(r#"const SHA = "ab12";"#), "{s}");
        // The model is found by the file it is linked to, imported again under its own name, and the
        // job is saved only then.
        let import = s.find("cam.import(MODEL, m.name)").unwrap();
        let save = s.find("cam.save(JOB)").unwrap();
        let compare = s.find("m.source.sha256 !== SHA").unwrap();
        assert!(compare < import && import < save, "{s}");
        assert!(s.contains("the job holds no model linked to"), "a job with no linked model is refused: {s}");
        assert!(!s.contains("?.") && !s.contains("??"), "boa needs plain ES2015: {s}");
    }

    #[test]
    fn refresh_model_script_can_link_the_model_to_another_file_and_names_a_refused_import() {
        let s = refresh_model_script(
            Path::new(r"C:\Jobs\Plate.camproj"),
            Path::new(r"C:\Jobs\model\Plate.step"),
            "cd34",
            Some(Path::new(r"C:\Jobs\model\Plate.sc")),
            None,
        );
        assert!(s.contains(r#"const MODEL = "C:/Jobs/model/Plate.step";"#), "{s}");
        assert!(s.contains(r#"const LINKED = "C:/Jobs/model/Plate.sc";"#), "{s}");
        assert!(s.contains("const m = linked(LINKED);"), "{s}");
        assert!(s.contains("linked(MODEL)"), "{s}");
        let import = s.find("try { cam.import(MODEL, m.name); }").unwrap();
        let save = s.find("cam.save(JOB)").unwrap();
        assert!(import < save, "{s}");
        assert!(s.contains(r#"let refusedStep = "import model";"#), "{s}");
        assert!(s.contains("step: refusedStep"), "{s}");
        assert!(!s.contains("?.") && !s.contains("??"), "boa needs plain ES2015: {s}");
    }

    #[test]
    fn post_script_verifies_before_it_posts_and_never_saves() {
        let s = post_script(Path::new("C:/Jobs/a.camproj"), Path::new(r#"C:\Out\a "quoted".sbp"#), None);
        let verify = s.find("cam.verify()").unwrap();
        let post = s.find("cam.post(").unwrap();
        assert!(s.contains("cam.generate();") && verify < post, "{s}");
        assert!(s.contains(r#"cam.post({to: "C:/Out/a \"quoted\".sbp"})"#), "a quote in a path stays inside the string: {s}");
        assert!(!s.contains("cps"), "no post is named when none is given: {s}");
        assert!(!s.contains("cam.save"), "{s}");
        assert!(!s.contains("?.") && !s.contains("??"), "{s}");
        assert_eq!(
            s,
            "// Built by the PDM agent: generate, verify, then post only when verify is clean. Nothing is saved.\ncam.load(\"C:/Jobs/a.camproj\");\ncam.generate();\nconst verify = cam.verify();\nconst post = verify.ok === true ? cam.post({to: \"C:/Out/a \\\"quoted\\\".sbp\"}) : null;\n({ ok: verify.ok === true && post !== null, verify: verify, post: post })\n",
            "without cps the script is the same as before"
        );
    }

    #[test]
    fn post_script_can_post_with_this_computers_post_for_one_run() {
        let s = post_script(Path::new("C:/Jobs/a.camproj"), Path::new("C:/Out/a.sbp"), Some(Path::new(r#"C:\PDM\Shop\a "b".cps"#)));
        assert!(s.contains(r#"cam.post({to: "C:/Out/a.sbp", cps: "C:/PDM/Shop/a \"b\".cps"})"#), "{s}");
        assert!(!s.contains("cam.save"), "the job file is not changed: {s}");
        assert!(s.contains(r#"cam.call("set_setup_post", {setup: s.name, post: "C:/PDM/Shop/a \"b\".cps"});"#), "{s}");
        assert!(!s.contains("?.") && !s.contains("??"), "boa needs plain ES2015: {s}");
    }

    #[test]
    fn post_script_with_a_post_file_sets_the_setups_before_it_generates() {
        let s = post_script(Path::new("C:/Jobs/a.camproj"), Path::new("C:/Out/a.sbp"), Some(Path::new("C:/PDM/Shop/a.cps")));
        let order = [
            "cam.load(",
            r#"cam.call("get_job""#,
            r#"cam.call("set_setup_post""#,
            "cam.generate();",
            "cam.verify()",
            "cam.post(",
        ];
        let mut last = 0;
        for marker in order {
            let at = s.find(marker).unwrap();
            assert!(at >= last, "{marker} is out of order: {s}");
            last = at;
        }
        assert!(s.contains(r#"typeof s.name === "string""#), "the implicit setup is skipped: {s}");
        assert!(s.contains(r#".toLowerCase().endsWith(".cps")"#), "a built-in post is kept: {s}");
    }

    #[test]
    fn the_build_checks_the_model_place_after_the_import_and_before_the_steps_and_save() {
        let expect = json!({"min": [0.0, 0.0, 20.0], "max": [40.0, 30.0, 30.0], "tolerance_mm": 0.01});
        let steps = vec![json!({"tool": "fit_stock", "args": {"margin": 2}})];
        let s = build_script(&BuildSpec {
            template: Path::new("t.camproj"),
            model: Some(Path::new("C:/m.sc")),
            job: Path::new("j.camproj"),
            steps: &steps,
            expect: Some(&expect),
        });
        assert!(s.contains(&format!("const EXPECT = {expect};")), "{s}");
        let import = s.find("step(\"import model\"").unwrap();
        let check = s.find("step(\"check model place\"").unwrap();
        let calls = s.find("for (const c of CALLS)").unwrap();
        let save = s.find("step(\"save job\"").unwrap();
        assert!(import < check && check < calls && calls < save, "{s}");
        assert!(!s.contains("?.") && !s.contains("??"), "boa needs plain ES2015: {s}");
    }

    #[test]
    fn a_build_without_an_expectation_says_so_in_its_script() {
        let s = build_script(&BuildSpec { template: Path::new("t.camproj"), model: Some(Path::new("C:/m.sc")), job: Path::new("j.camproj"), steps: &[], expect: None });
        assert!(s.contains("const EXPECT = null;"), "{s}");
    }

    #[test]
    fn the_refresh_checks_the_place_before_the_save_and_names_the_refused_step() {
        let expect = json!({"min": [0.0, 0.0, 0.0], "max": [40.0, 30.0, 10.0], "tolerance_mm": 0.01});
        let s = refresh_model_script(
            Path::new(r"C:\Jobs\Plate.camproj"),
            Path::new(r"C:\Jobs\model\Plate.step"),
            "cd34",
            Some(Path::new(r"C:\Jobs\model\Plate.sc")),
            Some(&expect),
        );
        assert!(s.contains(&format!("const EXPECT = {expect};")), "{s}");
        let import = s.find("try { cam.import(MODEL, m.name); }").unwrap();
        let check = s.find("checkPlace(MODEL);").unwrap();
        let save = s.find("cam.save(JOB)").unwrap();
        assert!(import < check && check < save, "{s}");
        assert!(s.contains(r#"let refusedStep = "import model";"#), "{s}");
        assert!(s.contains(r#"refusedStep = "check model place";"#), "{s}");
        assert!(s.contains("step: refusedStep"), "{s}");
        let without = refresh_model_script(Path::new("C:/Jobs/a.camproj"), Path::new("C:/Jobs/model/a.sc"), "ab", None, None);
        assert!(without.contains("const EXPECT = null;"), "{without}");
    }

    /// A shop folder on this computer with `files` in it.
    fn here(files: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let shop = root.path().join("Shop");
        std::fs::create_dir_all(&shop).unwrap();
        for f in files {
            std::fs::write(shop.join(f), b"x").unwrap();
        }
        root
    }

    /// `files_script`'s answer for a template with one setup and a machine.
    fn template_reads(post: &str, machine: &str) -> Value {
        json!({"setups": [{"name": "Sheet", "post": post, "posts_with": post}], "machine": {"path": machine, "has_definition": true}, "operations": []})
    }

    fn slash(p: &Path) -> String {
        p.display().to_string().replace('\\', "/")
    }

    #[test]
    fn another_computers_shop_files_are_pointed_at_this_computers_shop_folder() {
        let root = here(&["router.cps", "router.mch"]);
        let local = root.path().join("Shop");
        let reads = template_reads("C:/Users/someone/PDM/Shop/router.cps", "C:/Users/someone/PDM/Shop/router.mch");
        let (calls, notes) = repoint_steps(&reads, &ShopFolder { root: root.path(), local: &local, dir: "Shop" });
        let post = slash(&local.join("router.cps"));
        let machine = slash(&local.join("router.mch"));
        assert_eq!(
            calls,
            vec![
                json!({"tool": "set_setup_post", "args": {"setup": "Sheet", "post": post}}),
                json!({"tool": "load_machine", "args": {"path": machine}}),
            ]
        );
        assert_eq!(
            notes,
            vec![
                json!({"what": "setup Sheet's post", "from": "C:/Users/someone/PDM/Shop/router.cps", "to": post}),
                json!({"what": "the machine", "from": "C:/Users/someone/PDM/Shop/router.mch", "to": machine}),
            ]
        );
    }

    #[test]
    fn shop_files_already_here_are_left_as_they_are() {
        let root = here(&["router.cps", "router.mch"]);
        let local = root.path().join("Shop");
        let reads = template_reads(&slash(&local.join("router.cps")), &slash(&local.join("router.mch")));
        let (calls, notes) = repoint_steps(&reads, &ShopFolder { root: root.path(), local: &local, dir: "Shop" });
        assert!(calls.is_empty() && notes.is_empty(), "{calls:?} {notes:?}");
    }

    #[test]
    fn only_a_file_in_another_shop_folder_with_a_twin_here_is_pointed_here() {
        let root = here(&["router.cps"]);
        let local = root.path().join("Shop");
        let shop = ShopFolder { root: root.path(), local: &local, dir: "Shop" };
        // No twin here: left as it is, so the shop check refuses it with both paths.
        let (calls, _) = repoint_steps(&template_reads("C:/Users/someone/PDM/Shop/other.cps", "C:/Users/someone/PDM/Shop/other.mch"), &shop);
        assert!(calls.is_empty(), "{calls:?}");
        // Not in a shop folder: left as it is (a post from Downloads stays refused).
        let (calls, _) = repoint_steps(&template_reads("C:/Users/someone/Downloads/router.cps", "C:/Users/someone/Tools/router.mch"), &shop);
        assert!(calls.is_empty(), "{calls:?}");
        // A built-in post name is not a file.
        let (calls, _) = repoint_steps(&template_reads("Fanuc (built-in)", "C:/Users/someone/Tools/router.mch"), &shop);
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn the_shop_folder_is_matched_by_whole_parts_and_without_case() {
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("Admin").join("Shop");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("router.cps"), b"x").unwrap();
        let shop = ShopFolder { root: root.path(), local: &local, dir: "Admin/Shop" };
        let (calls, _) = repoint_steps(&template_reads(r"D:\PDM\admin\SHOP\router.cps", "D:/x/y.mch"), &shop);
        assert_eq!(calls, vec![json!({"tool": "set_setup_post", "args": {"setup": "Sheet", "post": slash(&local.join("router.cps"))}})]);
        // `MyShop` is not `Shop`, and `Shop` alone is not `Admin/Shop`.
        let (calls, _) = repoint_steps(&template_reads("D:/PDM/Admin/MyShop/router.cps", "D:/x/y.mch"), &shop);
        assert!(calls.is_empty(), "{calls:?}");
        let (calls, _) = repoint_steps(&template_reads("D:/PDM/Other/Shop/router.cps", "D:/x/y.mch"), &shop);
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn a_file_under_this_computers_root_is_never_pointed_elsewhere() {
        let root = here(&["router.cps", "router.mch"]);
        let local = root.path().join("Shop");
        let project = root.path().join("Project A").join("Shop");
        let reads = template_reads(&slash(&project.join("router.cps")), &slash(&project.join("router.mch")));
        let (calls, notes) = repoint_steps(&reads, &ShopFolder { root: root.path(), local: &local, dir: "Shop" });
        assert!(calls.is_empty() && notes.is_empty(), "the shop check judges it as it is: {calls:?}");
    }

    #[test]
    fn a_setup_with_no_name_is_not_pointed_anywhere() {
        let root = here(&["router.cps"]);
        let local = root.path().join("Shop");
        let reads = json!({"setups": [{"name": null, "post": null, "posts_with": "C:/Users/someone/PDM/Shop/router.cps"}], "machine": null, "operations": []});
        let (calls, notes) = repoint_steps(&reads, &ShopFolder { root: root.path(), local: &local, dir: "Shop" });
        assert!(calls.is_empty() && notes.is_empty(), "{calls:?}");
    }

    #[test]
    fn repoint_calls_go_before_the_build_steps() {
        let repoint = vec![json!({"tool": "set_setup_post", "args": {"setup": "Sheet", "post": "C:/PDM/Shop/a.cps"}})];
        let build = vec![json!({"tool": "add_operation", "args": {"kind": "contour_2d"}})];
        assert_eq!(with_repoints(repoint.clone(), &build), vec![repoint[0].clone(), build[0].clone()]);
        assert_eq!(with_repoints(Vec::new(), &build), build);
    }

    fn answer(setups: Value, machine: Value, operations: Value) -> Value {
        json!({"setups": setups, "machine": machine, "operations": operations})
    }

    #[test]
    fn the_shop_template_posts_with_its_own_cps() {
        let cps = "C:/Shop/router-post.cps";
        let mch = "C:/Shop/router-machine.mch";
        let v = job_files(&answer(
            json!([{"name": "Sheet", "post": cps, "posts_with": cps}]),
            json!({"path": mch, "has_definition": true}),
            json!([]),
        ));
        assert_eq!(v["posts"], json!([{"setup": "Sheet", "kind": "file", "path": cps}]));
        assert_eq!(v["machines"], json!([{"setup": null, "label": mch, "embedded": true}]));
        assert_eq!(v["problems"], json!([]));
    }

    #[test]
    fn a_setup_on_a_built_in_post_is_named_and_so_is_a_missing_one() {
        let v = job_files(&answer(
            json!([
                {"name": "S1", "post": null, "posts_with": "Fanuc (built-in)"},
                {"name": "S2", "post": null, "posts_with": "Fanuc (built-in, missing)"}
            ]),
            json!({"path": "C:/Shop/a.mch", "has_definition": true}),
            json!([{"name": "Face1", "setup": "S1"}]),
        ));
        assert_eq!(
            v["posts"],
            json!([
                {"setup": "S1", "kind": "named", "name": "Fanuc (built-in)"},
                {"setup": "S2", "kind": "named", "name": "Fanuc (built-in, missing)"}
            ])
        );
        assert_eq!(v["problems"], json!([]));
    }

    #[test]
    fn a_null_setup_name_gives_the_jobs_post() {
        let v = job_files(&answer(
            json!([{"name": null, "post": null, "posts_with": "C:/Shop/Router.CPS"}]),
            json!({"path": "C:/Shop/a.mch", "has_definition": true}),
            json!([{"name": "Face1", "setup": null}]),
        ));
        assert_eq!(v["posts"], json!([{"setup": null, "kind": "file", "path": "C:/Shop/Router.CPS"}]));
        assert_eq!(v["problems"], json!([]));
    }

    #[test]
    fn a_machine_without_a_definition_is_not_embedded() {
        let v = job_files(&answer(
            json!([{"name": "Sheet", "posts_with": "C:/Shop/a.cps"}]),
            json!({"path": "C:/Shop/a.mch", "has_definition": false}),
            json!([]),
        ));
        assert_eq!(v["machines"], json!([{"setup": null, "label": "C:/Shop/a.mch", "embedded": false}]));
    }

    #[test]
    fn the_reader_fails_closed() {
        let v = job_files(&json!({"setups": [], "machine": null, "operations": null}));
        assert_eq!(v["posts"], json!([]));
        assert_eq!(v["problems"].as_array().unwrap().len(), 3, "{v}");

        let v = job_files(&answer(
            json!([{"name": "S1", "post": null}]),
            json!({"path": "C:/Shop/a.mch", "has_definition": true}),
            json!([{"name": "Face1", "setup": "S9"}]),
        ));
        let problems: Vec<&str> = v["problems"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(problems.iter().any(|p| p.contains("setup S1: CamCraft did not say which post")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("operation Face1") && p.contains("not a listed setup")), "{problems:?}");
    }

    fn run(code: Option<i32>, stdout: &str, stderr: &str) -> RunOutcome {
        RunOutcome { code, stdout: stdout.into(), stderr: stderr.into(), timed_out: false }
    }

    #[test]
    fn a_clean_post_gives_its_answer() {
        let env = r#"{"ok":true,"verify":{"ok":true,"gate":{"ok":true,"problems":[]},"held_by":[],"operations":[]},"post":{"path":"a.sbp"}}"#;
        let v = post_verdict(&run(Some(0), env, "")).unwrap();
        assert_eq!(v["post"]["path"], "a.sbp");
    }

    #[test]
    fn a_verify_that_is_not_clean_is_refused_with_its_problems() {
        // CamCraft exits 1 for an answer that says ok false, and prints the answer first.
        let env = r#"{"ok":false,"verify":{"ok":false,"gate":{"ok":false,"problems":["machine X: 1 limit problem(s): Face1: tool T1 runs 500000 rpm"]},"held_by":["Face1"],"operations":[{"name":"Face1","status":"ok"}]},"post":null}"#;
        let why = post_verdict(&run(Some(1), env, "camcraft-cli: the job is not clean")).unwrap_err();
        assert!(why.contains("1 limit problem(s)") && why.contains("held by Face1"), "{why}");
    }

    #[test]
    fn a_script_that_fails_is_refused_with_its_error() {
        let why = post_verdict(&run(Some(1), "", "camcraft-cli: post: the post file is missing")).unwrap_err();
        assert!(why.contains("gave no answer") && why.contains("the post file is missing"), "{why}");
        let timed = RunOutcome { code: None, stdout: String::new(), stderr: String::new(), timed_out: true };
        assert!(post_verdict(&timed).unwrap_err().contains("time limit"));
    }
}
