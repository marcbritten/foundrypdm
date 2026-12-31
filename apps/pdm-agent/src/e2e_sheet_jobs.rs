//! The sheet-jobs end-to-end harness.
//!
//! It drives the agent's own MCP tools (`PdmTools`, through the same `Handler::call` path the MCP
//! server uses) against a throwaway PDM server and the installed CamCraft. The test returns at once
//! unless `PDM_E2E_PHASE` names a phase: `seed`, `run`, `queue`, `collect`, `router` or `floor`.
//! Each phase writes `<phase>.json` into `PDM_E2E_OUT` (its steps, its asks, and the failure if
//! any) before it asserts.
//!
//! The shop values come from the TOML file that `PDM_E2E_SETTINGS` names: `template` (the sheet
//! template's file name in the Shop folder), `cut_tool` and `hole_tool` (bit names in the template),
//! `hole_tool_mm` (the hole bit's diameter) and `sheet` (the lines under `[connector.settings.sheet]`).
//!
//! With `PDM_E2E_DESIGN` (a `.sc` file), the seed phase puts the design in the PDM and splits it
//! with `pdm_split`. Without it, `PDM_E2E_PARTS` works as before. `PDM_SOLIDCRAFT_CLI` names the
//! `solidcraft-cli` to use (default: `solidcraft-cli` on the path).
//!
//! Phase `router` queues a router job for sheet 1 of the nest in `PDM_E2E_NESTS` on its own pool,
//! runs it, and checks the programs, the setup sheet and the NC provenance. A sheet with no inside
//! contours gets no inside program.
//!
//! Phase `floor` pulls every released program to the floor folder. Two programs with the same
//! file name collide there: the agent refuses the second one, because another job's program holds
//! the file. The harness then pulls that program again under a name with its nest folder in front.
//! Each collision is recorded. The end state must show one read-only file per released program.
//!
//! Phase `queue` (the engineer's PC, after `run`) queues each sheet job on the server for a CAM PC.
//! Between `queue` and `collect`, the CAM PC runs `pdm-agent serve` with a `[runner]` section. That
//! agent claims the jobs, builds and posts them, and sends the CAM records. Phase `collect` waits for
//! the jobs, checks each result, and compares its program with the local flow's copy. `PDM_E2E_POOL`
//! names the queue pool (default `cam`). `PDM_E2E_WAIT_SECONDS` is how long `collect` waits (default 1800).
//!
//! Nothing here changes product code. Every ask is allowed, and the ask texts are kept as evidence.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::mcp_server::{Approver, PdmTools};
use pdm_agent_core::config::AgentConfig;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::registry::Registry;
use pdm_agent_core::server::{AgentJob, Holder, Server};
use pdm_agent_core::workspace::Workspace;
use pdm_agent_mcp_lite::server::Handler;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const PHASE_VAR: &str = "PDM_E2E_PHASE";
/// The configuration's `cam_jobs_dir` and `shop_dir`, as project folders.
const CAM_JOBS: &str = "CAM";
const SHOP: &str = "Shop";

/// The agent's configuration for this run. Placeholders: `<ROOT>`, `<STATE>`, `<TEMPLATE>`,
/// `<SHEET>` (the settings file's `sheet` lines), and `<FLOOR_LINE>` (a `floor_dir` line, or
/// nothing). Top-level keys stay above the `[[connector]]` table.
const CONFIG: &str = r#"local_root = "<ROOT>"
cam_jobs_dir = "CAM"
shop_dir = "Shop"
<FLOOR_LINE>

[[connector]]
id = "camcraft"
kind = "camcraft"

[connector.settings]
state_dir = "<STATE>"

[connector.settings.sheet]
template = "<TEMPLATE>"
<SHEET>
"#;

/// The environment of one phase. Variables that only one phase uses (`PDM_E2E_DESIGN`,
/// `PDM_E2E_PARTS`, `PDM_E2E_PROJECT`, `PDM_E2E_NESTS`) are read by that phase. `PDM_E2E_SETTINGS` names the
/// settings file that holds the shop values.
struct Env {
    server: String,
    token_file: PathBuf,
    root: PathBuf,
    floor: Option<PathBuf>,
    out: PathBuf,
    settings: Settings,
}

/// The shop values of a run, from the file that `PDM_E2E_SETTINGS` names.
struct Settings {
    template: String,
    cut_tool: String,
    hole_tool: String,
    hole_tool_mm: f64,
    sheet: String,
}

/// What a phase records as it goes: its steps (under a key each), and every ask's text.
#[derive(Default)]
struct Evidence {
    steps: Map<String, Value>,
    asks: Rc<RefCell<Vec<String>>>,
}

/// Allows every ask and keeps its text.
struct Recording(Rc<RefCell<Vec<String>>>);

impl Approver for Recording {
    fn approve(&self, question: &str) -> bool {
        self.0.borrow_mut().push(question.to_string());
        true
    }
}

#[test]
fn e2e_sheet_jobs() {
    let Ok(phase) = std::env::var(PHASE_VAR) else {
        eprintln!("skipped: set {PHASE_VAR} to seed, run, queue, collect, router or floor to run the sheet-jobs harness");
        return;
    };
    if !matches!(phase.as_str(), "seed" | "run" | "queue" | "collect" | "router" | "floor") {
        panic!("{PHASE_VAR} is `{phase}`: expected seed, run, queue, collect, router or floor");
    }
    let env = match read_env() {
        Ok(env) => env,
        Err(e) => panic!("sheet-jobs {phase}: {e}"),
    };
    let mut ev = Evidence::default();
    let outcome = match phase.as_str() {
        "seed" => seed(&env, &mut ev),
        "run" => run(&env, &mut ev),
        "queue" => queue(&env, &mut ev),
        "collect" => collect(&env, &mut ev),
        "router" => router(&env, &mut ev),
        _ => floor(&env, &mut ev),
    };
    if let Err(e) = ev.finish(&env, &phase, outcome) {
        panic!("sheet-jobs {phase} failed: {e}");
    }
}

fn var(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} must be set for this phase"))
}

fn read_env() -> Result<Env, String> {
    let root = PathBuf::from(var("PDM_E2E_ROOT")?);
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let own = PathBuf::from(home).join("PDM").display().to_string().to_ascii_lowercase();
        if root.display().to_string().trim_end_matches(['\\', '/']).to_ascii_lowercase() == own {
            return Err("PDM_E2E_ROOT is the user's own PDM folder: the harness needs a throwaway root".into());
        }
    }
    Ok(Env {
        server: var("PDM_E2E_SERVER")?,
        token_file: PathBuf::from(var("PDM_E2E_TOKEN_FILE")?),
        root,
        floor: std::env::var_os("PDM_E2E_FLOOR").map(PathBuf::from),
        out: PathBuf::from(var("PDM_E2E_OUT")?),
        settings: read_settings(Path::new(&var("PDM_E2E_SETTINGS")?))?,
    })
}

/// Reads the shop values from the settings file. Every key is required.
fn read_settings(path: &Path) -> Result<Settings, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let table = toml::from_str::<toml::Table>(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let string = |key: &str| match table.get(key).and_then(toml::Value::as_str) {
        Some(s) => Ok(s.to_string()),
        None => Err(format!("{}: `{key}` must be set (a string)", path.display())),
    };
    let hole_tool_mm = match table.get("hole_tool_mm") {
        Some(toml::Value::Float(f)) => *f,
        Some(toml::Value::Integer(i)) => *i as f64,
        _ => return Err(format!("{}: `hole_tool_mm` must be set (a number)", path.display())),
    };
    Ok(Settings {
        template: string("template")?,
        cut_tool: string("cut_tool")?,
        hole_tool: string("hole_tool")?,
        hole_tool_mm,
        sheet: string("sheet")?,
    })
}

impl Evidence {
    /// Writes `<phase>.json` with the steps, the asks and the outcome. Then returns the outcome,
    /// which fails when an ask has no text.
    fn finish(self, env: &Env, phase: &str, outcome: Result<(), String>) -> Result<(), String> {
        let asks = self.asks.borrow().clone();
        let outcome = match outcome {
            Err(e) => Err(e),
            Ok(()) if asks.iter().any(|a| a.trim().is_empty()) => Err("an ask had no text: each ask must name its action".to_string()),
            Ok(()) => Ok(()),
        };
        let doc = json!({
            "phase": phase,
            "result": if outcome.is_ok() { "passed" } else { "failed" },
            "failure": outcome.as_ref().err(),
            "steps": Value::Object(self.steps),
            "asks": asks,
        });
        std::fs::create_dir_all(&env.out).map_err(|e| format!("{}: {e}", env.out.display()))?;
        let path = env.out.join(format!("{phase}.json"));
        let text = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
        eprintln!("sheet-jobs {phase}: wrote {}", path.display());
        outcome
    }
}

/// `Ok(())` when `ok`; otherwise the message as the failure.
fn check(ok: bool, msg: String) -> Result<(), String> {
    if ok { Ok(()) } else { Err(msg) }
}

fn slash(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn project(p: &str) -> Result<ProjectPath, String> {
    ProjectPath::new(p).map_err(|e| format!("{p}: {e}"))
}

/// The files in `dir` (plain names, sorted), optionally only those with extension `ext`.
fn files_in(dir: &Path, ext: Option<&str>) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = entry.path();
        let wanted = match ext {
            Some(x) => path.extension().is_some_and(|e| e.eq_ignore_ascii_case(x)),
            None => true,
        };
        if path.is_file() && wanted {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// The agent's configuration for this run, with the shop values from the settings file.
fn config(env: &Env) -> Result<AgentConfig, String> {
    let floor = match &env.floor {
        Some(f) => format!("floor_dir = \"{}\"", slash(f)),
        None => String::new(),
    };
    let text = CONFIG
        .replace("<ROOT>", &slash(&env.root))
        .replace("<STATE>", &slash(&env.root.join(".cc-state")))
        .replace("<TEMPLATE>", &slash(&env.root.join(SHOP).join(&env.settings.template)))
        .replace("<SHEET>", env.settings.sheet.trim_end())
        .replace("<FLOOR_LINE>", &floor);
    AgentConfig::from_toml(&text).map_err(|e| format!("the harness's agent configuration: {e}"))
}

/// The PDM server as the token in `PDM_E2E_TOKEN_FILE` signs in to it. The token is never printed.
fn connect(env: &Env) -> Result<pdm_agent_http::HttpServer, String> {
    let token = std::fs::read_to_string(&env.token_file).map_err(|e| format!("{}: {e}", env.token_file.display()))?;
    pdm_agent_http::HttpServer::connect(&env.server, token.trim(), Duration::from_secs(60)).map_err(|e| format!("{}: {e}", env.server))
}

fn workspace<'s>(env: &Env, server: &'s pdm_agent_http::HttpServer) -> Result<Workspace<'s>, String> {
    let holder: Holder = server.holder(&Holder::this_computer().host);
    Workspace::open(&env.root, server, holder).map_err(|e| format!("the local root {}: {e}", env.root.display()))
}

/// The agent's MCP tools over this workspace and registry, as `mcp --in-process` builds them.
fn tool_set<'w, 's>(ws: &'w mut Workspace<'s>, reg: &'w mut Registry, env: &Env, asks: &Rc<RefCell<Vec<String>>>, cam_pool: Option<String>) -> Result<PdmTools<'w, 's>, String> {
    Ok(PdmTools {
        workspace: ws,
        registry: reg,
        approver: Box::new(Recording(Rc::clone(asks))),
        cam_jobs_dir: Some(project(CAM_JOBS)?),
        shop_dir: Some(project(SHOP)?),
        floor_dir: env.floor.clone(),
        solidcraft_cli: std::env::var_os("PDM_SOLIDCRAFT_CLI").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("solidcraft-cli")),
        solidcraft_rebuilt_bodies: pdm_agent_core::config::RebuiltBodies::Warn,
        cam_pool,
        program_extension: None,
    })
}

/// Calls a tool. `Err` holds the tool's error text, or says it answered with no object.
fn call(t: &mut PdmTools<'_, '_>, name: &str, args: Value) -> Result<Value, String> {
    let out = t.call(name, &args).ok_or_else(|| format!("the agent has no tool `{name}`"))?;
    if out.is_error {
        return Err(out.text);
    }
    out.structured.ok_or_else(|| format!("{name} answered without an object: {}", out.text))
}

/// The error text of a call that must be refused. An answer is a failure.
fn refusal(t: &mut PdmTools<'_, '_>, name: &str, args: Value) -> Result<String, String> {
    match call(t, name, args) {
        Ok(v) => Err(format!("{name} should have been refused, but it answered {v}")),
        Err(text) => Ok(text),
    }
}

/// Whether the PDM holds `path` as an item. `pdm_item` says "isn't in the PDM" when it doesn't.
fn is_item(t: &mut PdmTools<'_, '_>, path: &str) -> Result<bool, String> {
    match call(t, "pdm_item", json!({"path": path})) {
        Ok(_) => Ok(true),
        Err(text) if text.contains("isn't in the PDM") => Ok(false),
        Err(text) => Err(format!("pdm_item {path}: {text}")),
    }
}

/// The evidence of an earlier phase, `<name>.json` in the output folder.
fn read_phase(env: &Env, name: &str) -> Result<Value, String> {
    let path = env.out.join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e} (the {name} phase writes it)", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn read_run(env: &Env) -> Result<Value, String> {
    read_phase(env, "run")
}

/// The CAM pool the queue phase uses: `PDM_E2E_POOL`, or `cam`.
fn pool_name() -> String {
    std::env::var("PDM_E2E_POOL").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "cam".to_string())
}

/// How long the collect phase waits for the jobs: `PDM_E2E_WAIT_SECONDS`, or 1800.
fn wait_limit() -> Result<Duration, String> {
    match std::env::var("PDM_E2E_WAIT_SECONDS") {
        Err(_) => Ok(Duration::from_secs(1800)),
        Ok(text) => text.trim().parse::<u64>().map(Duration::from_secs).map_err(|_| format!("PDM_E2E_WAIT_SECONDS is `{text}`: expected whole seconds")),
    }
}

// ---------------------------------------------------------------------------------------------
// Phase seed: the shop files and the parts go under the PDM.
// ---------------------------------------------------------------------------------------------

fn seed(env: &Env, ev: &mut Evidence) -> Result<(), String> {
    let server = connect(env)?;
    let config = config(env)?;
    let mut ws = workspace(env, &server)?;
    let mut reg = crate::registry(&config);
    ws.set_lock_conventions(reg.lock_conventions());
    ws.set_design_stamp(config.design_stamp_key.clone(), reg.design_stamps());
    let mut t = tool_set(&mut ws, &mut reg, env, &ev.asks, None)?;

    // The shop files and the template are already in the shop folder: add each one not yet an item.
    let shop_files = files_in(&env.root.join(SHOP), None)?;
    let template = &env.settings.template;
    check(shop_files.iter().any(|n| n == template), format!("the shop folder has no `{template}`: the template must be there before seeding"))?;
    let mut shop_added = Vec::new();
    let mut shop_already = Vec::new();
    for name in &shop_files {
        let path = format!("{SHOP}/{name}");
        if is_item(&mut t, &path)? {
            shop_already.push(path);
        } else {
            shop_added.push(call(&mut t, "pdm_add", json!({"path": path}))?);
        }
    }

    ev.steps.insert("shop".into(), json!({"added": shop_added, "already_items": shop_already}));

    // With PDM_E2E_DESIGN, the design is split into parts (seed_split). Without it, the parts come
    // from PDM_E2E_PARTS: each <part>.dxf is copied into the project folder, then added.
    let design = std::env::var("PDM_E2E_DESIGN").unwrap_or_default();
    if !design.trim().is_empty() {
        let project_name = var("PDM_E2E_PROJECT")?;
        return seed_split(&mut t, env, design.trim(), &project_name, ev);
    }
    let parts_dir = PathBuf::from(var("PDM_E2E_PARTS")?);
    let project_name = var("PDM_E2E_PROJECT")?;
    let parts = files_in(&parts_dir, Some("dxf"))?;
    check(!parts.is_empty(), format!("no .dxf parts in {}", parts_dir.display()))?;
    let project_dir = env.root.join(&project_name);
    std::fs::create_dir_all(&project_dir).map_err(|e| format!("{}: {e}", project_dir.display()))?;
    let mut parts_added = Vec::new();
    for name in &parts {
        let dest = project_dir.join(name);
        std::fs::copy(parts_dir.join(name), &dest).map_err(|e| format!("copying {name} into {}: {e}", dest.display()))?;
        parts_added.push(call(&mut t, "pdm_add", json!({"path": format!("{project_name}/{name}")}))?);
    }

    ev.steps.insert("parts".into(), json!({"count": parts.len(), "added": parts_added}));
    Ok(())
}

/// Phase seed with `PDM_E2E_DESIGN`: the design goes under the PDM (unless it is one already), then
/// `pdm_split` makes its parts. The evidence is written first; a failed part then fails the phase.
fn seed_split(t: &mut PdmTools<'_, '_>, env: &Env, design: &str, project_name: &str, ev: &mut Evidence) -> Result<(), String> {
    let source = PathBuf::from(design);
    let file_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("PDM_E2E_DESIGN {design} has no file name"))?
        .to_string();
    let path = format!("{project_name}/{file_name}");
    if !is_item(t, &path)? {
        let dir = env.root.join(project_name);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let dest = dir.join(&file_name);
        std::fs::copy(&source, &dest).map_err(|e| format!("copying {design} into {}: {e}", dest.display()))?;
        call(t, "pdm_add", json!({"path": path}))?;
    }
    let report = call(t, "pdm_split", json!({"path": path}))?;

    let part_list = report["parts"].as_array().cloned().unwrap_or_default();
    let parts: Vec<Value> = part_list
        .iter()
        .map(|p| {
            json!({
                "path": p["path"], "item": p["item"], "version": p["version"], "state": p["state"],
                "count": p["count"], "thickness_mm": p["thickness_mm"], "size_mm": p["size_mm"],
                "bodies": p["bodies"], "mirror_of": p["mirror_of"],
            })
        })
        .collect();
    let refused: Vec<Value> = report["bodies"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|b| b["state"].as_str() == Some("refused"))
        .map(|b| json!({"name": b["name"], "reason": b["reason"]}))
        .collect();
    let part_count = parts.len();
    ev.steps.insert(
        "split".into(),
        json!({
            "design": path,
            "design_version": report["design_version"],
            "working_copy": report["working_copy"],
            "parts": parts,
            "refused": refused,
            "gone": report["gone"],
        }),
    );
    ev.steps.insert("parts".into(), json!({"count": part_count, "from_split": true}));

    let failed: Vec<String> = part_list
        .iter()
        .filter(|p| p["state"].as_str() == Some("failed"))
        .map(|p| format!("{}: {}", p["path"].as_str().unwrap_or_default(), p["reason"].as_str().unwrap_or("no reason given")))
        .collect();
    if !failed.is_empty() {
        return Err(format!("{} part(s) failed to split: {}", failed.len(), failed.join("; ")));
    }
    check(part_count > 0, format!("the split of {path} made no part"))
}

// ---------------------------------------------------------------------------------------------
// Phase run: pull the nests' sheets, plan and build each sheet job, post it.
// ---------------------------------------------------------------------------------------------

/// The contours of one sheet, grouped by what the plan does with them.
#[derive(Default)]
struct Groups {
    cut: Vec<String>,
    holes: Vec<String>,
    pockets: Vec<String>,
    left_out: Vec<Value>,
}

/// Sorts each contour into a plan group. A THROUGH circle no wider than the hole tool has no tool
/// here, so it fails the sheet. A contour the plan does not cut (a non-round DEPTH shape, an unknown
/// layer) is listed in `left_out` as evidence.
fn group_contours(what: &str, chains: &[Value], s: &Settings) -> Result<Groups, String> {
    let mut g = Groups::default();
    for c in chains {
        let id = c["id"].as_str().map(str::to_owned).ok_or_else(|| format!("{what}: a contour has no id: {c}"))?;
        let role = c["role"].as_str().unwrap_or_default();
        let circle = c["circle_diameter"].as_f64();
        let depth = &c["depth"];
        if role == "outline" {
            g.cut.push(id);
        } else if role != "mount" && depth.as_str() == Some("through") {
            match circle {
                None => g.cut.push(id),
                Some(d) if d > s.hole_tool_mm => g.holes.push(id),
                Some(d) => {
                    return Err(format!(
                        "{what}: THROUGH circle {id} is {d} mm, no wider than the hole tool {} ({} mm): the plan has no tool for it",
                        s.hole_tool, s.hole_tool_mm
                    ));
                }
            }
        } else if depth.as_f64().is_some() && circle.is_some() {
            g.pockets.push(id);
        } else {
            g.left_out.push(json!({"id": id, "role": role, "depth": depth, "circle_diameter": circle}));
        }
    }
    Ok(g)
}

/// One sheet of a pulled nest: features and their checks, the swapped-size refusal, the plan, the
/// build, the second build's refusal, and the post. Its posted copy goes into `PDM_E2E_OUT`.
fn sheet(t: &mut PdmTools<'_, '_>, env: &Env, nest: &str, n: u64, dxf: &str, posted: &mut Vec<Value>) -> Result<Value, String> {
    let what = format!("nest {nest} sheet {n} ({dxf})");

    // 1. Features, and the checks on what the agent read.
    let f = call(t, "pdm_cam_sheet_features", json!({"dxf": dxf}))?;
    let sheet_note = f["sheet"].clone();
    check(sheet_note["size_from"].as_str() == Some("the STOCK border"), format!("{what}: the size should come from the STOCK border, got {}", sheet_note["size_from"]))?;
    check(
        sheet_note["thickness_from"].as_str().is_some_and(|s| s.starts_with("the nest")),
        format!("{what}: the thickness should come from the nest, got {}", sheet_note["thickness_from"]),
    )?;
    let tools = f["tools"].as_array().cloned().unwrap_or_default();
    let tool_named = |name: &str| tools.iter().find(|x| x["name"].as_str() == Some(name)).cloned();
    let s = &env.settings;
    check(tool_named(&s.cut_tool).is_some(), format!("{what}: the template has no tool `{}`", s.cut_tool))?;
    let hole = tool_named(&s.hole_tool).ok_or_else(|| format!("{what}: the template has no tool `{}`", s.hole_tool))?;
    check(
        hole["diameter"].as_f64().is_some_and(|d| (d - s.hole_tool_mm).abs() < 0.01),
        format!("{what}: `{}` should be {} mm, the template says {}", s.hole_tool, s.hole_tool_mm, hole["diameter"]),
    )?;
    if let Some(missing) = f.get("missing_settings") {
        check(missing.as_array().is_some_and(Vec::is_empty), format!("{what}: the agent's settings are missing {missing}"))?;
    }

    // 2. The same sheet with length and width swapped is refused.
    let length = sheet_note["length_mm"].as_f64().ok_or_else(|| format!("{what}: no length_mm in the sheet note"))?;
    let width = sheet_note["width_mm"].as_f64().ok_or_else(|| format!("{what}: no width_mm in the sheet note"))?;
    let thickness = sheet_note["thickness_mm"].as_f64().ok_or_else(|| format!("{what}: no thickness_mm in the sheet note"))?;
    let swapped = refusal(t, "pdm_cam_sheet_features", json!({"dxf": dxf, "sheet": {"length": width, "width": length, "thickness": thickness}}))?;
    check(swapped.contains("another sheet size"), format!("{what}: the swapped size should be refused as another sheet size, got: {swapped}"))?;

    // 3. The plan: cut-outs with the cut tool, holes and pockets with the hole tool.
    let chains = f["chains"].as_array().cloned().unwrap_or_default();
    let groups = group_contours(&what, &chains, s)?;
    check(!groups.cut.is_empty(), format!("{what}: no outline or THROUGH contour to cut out"))?;
    let mut operations = vec![json!({"kind": "cut_out", "tool": s.cut_tool, "chains": groups.cut})];
    if !groups.holes.is_empty() {
        operations.push(json!({"kind": "holes", "tool": s.hole_tool, "chains": groups.holes}));
    }
    if !groups.pockets.is_empty() {
        operations.push(json!({"kind": "pocket", "tool": s.hole_tool, "chains": groups.pockets}));
    }
    let folder = dxf.rsplit_once('/').map(|(folder, _)| folder).ok_or_else(|| format!("{what}: the DXF is not in a folder"))?;
    let program = format!("Sheet {n}.sbp");
    let job = format!("{folder}/Sheet {n}/Sheet {n}.camproj");
    let plan = json!({"dxf": dxf, "job": job, "operations": operations});

    // 4. The build, and each operation's name, hold, tabs and feeds. The agent makes one cut-out
    // operation per hold (vacuum or tabs), so a plan's one cut_out can become several operations.
    let built = call(t, "pdm_cam_sheet_job", json!({"plan": plan.clone()}))?;
    let built_ops = built["operations"].as_array().cloned().unwrap_or_default();
    let names: Vec<String> = built_ops.iter().map(|o| o["name"].as_str().unwrap_or_default().to_owned()).collect();
    let listed = names.join(", ");
    let named = |prefix: &str| names.iter().filter(|n| n.starts_with(prefix)).count();
    let planned = |kind: &str| operations.iter().filter(|o| o["kind"].as_str() == Some(kind)).count();
    check(
        named("Holes ") == planned("holes"),
        format!("{what}: the plan has {} holes operations, but the job has {} starting \"Holes \". Built operations: {listed}", planned("holes"), named("Holes ")),
    )?;
    check(
        named("Pocket ") == planned("pocket"),
        format!("{what}: the plan has {} pocket operations, but the job has {} starting \"Pocket \". Built operations: {listed}", planned("pocket"), named("Pocket ")),
    )?;
    check(
        named("Cut out ") + named("Inside cut-outs ") > 0,
        format!("{what}: the job has no operation starting \"Cut out \" or \"Inside cut-outs \". Built operations: {listed}"),
    )?;
    check(
        names.iter().all(|n| ["Holes ", "Pocket ", "Cut out ", "Inside cut-outs "].iter().any(|p| n.starts_with(*p))),
        format!("{what}: the job has an operation with no known name. Built operations: {listed}"),
    )?;

    // 5. A second build over the same job is refused.
    let again = refusal(t, "pdm_cam_sheet_job", json!({"plan": plan.clone()}))?;
    check(
        again.contains("already exists") && (again.contains("never builds over") || again.contains("never built over")),
        format!("{what}: a second build should be refused (never built over), got: {again}"),
    )?;

    // 6. The post, and the copy in the output folder (named with the nest, as nests share names).
    let answer = call(t, "pdm_cam_post", json!({"path": job, "out": program}))?;
    let file = answer["file"].as_str().ok_or_else(|| format!("{what}: the post gave no file: {answer}"))?;
    // The program starts with the nest name from the sidecar beside the DXF, not the nest id.
    let side_name = ProjectPath::new(dxf).map_err(|e| format!("{what}: {e}"))?;
    let side = pdm_agent_camcraft::sheet::nest_sidecar(&side_name.to_local(&env.root)).ok_or_else(|| format!("{what}: no nest sidecar beside the DXF"))?;
    let posted_name = answer["posted"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default();
    check(
        posted_name.to_ascii_lowercase().starts_with(&format!("{} ", side.name.to_ascii_lowercase())),
        format!("{what}: the program {posted_name:?} should start with the nest name {:?}", side.name),
    )?;
    std::fs::create_dir_all(&env.out).map_err(|e| format!("{}: {e}", env.out.display()))?;
    let copy_name = format!("{nest}-Sheet {n}.sbp");
    let copy = env.out.join(&copy_name);
    std::fs::copy(file, &copy).map_err(|e| format!("copying the posted {file}: {e}"))?;
    let (sha, bytes) = pdm_agent_core::hash::sha256_file(&copy).map_err(|e| format!("{}: {e}", copy.display()))?;
    posted.push(json!({"nest": nest, "sheet": n, "job": job, "program": program, "copy": copy_name, "sha256": sha, "bytes": bytes}));

    Ok(json!({
        "sheet": n,
        "dxf": dxf,
        "features": f,
        "swapped_refusal": swapped,
        "plan": plan,
        "built": built,
        "built_again_refusal": again,
        "posted": answer,
        "copy": copy_name,
        "sha256": sha,
        "left_out": groups.left_out,
    }))
}

/// The router stages a job built, by their job files in run order: 0 = mount holes, 1 = inside, 2 = outside
/// (`ROUTER_STAGES`). The agent skips a stage the sheet has no contours for (upstream c0d56ad), so a sheet of
/// plain parts has no inside stage. The mounting holes and the outside cut are always there, and
/// `has_inside` says whether the sheet has inside contours, so the inside stage must be there exactly then.
fn router_stages(jobs: &[String], has_inside: bool) -> Result<Vec<usize>, String> {
    let mut found = Vec::with_capacity(jobs.len());
    for job in jobs {
        let index = pdm_agent_core::cam::ROUTER_STAGES
            .iter()
            .position(|stage| job.ends_with(&format!("-{stage}.camproj")))
            .ok_or_else(|| format!("job file {job} has no router stage name"))?;
        found.push(index);
    }
    let expected: Vec<usize> = if has_inside {
        vec![0, 1, 2]
    } else {
        vec![0, 2]
    };
    if found != expected {
        return Err(format!(
            "router stages {found:?} differ from the expected {expected:?} for job files {jobs:?}"
        ));
    }
    Ok(found)
}

/// The setup sheet's four checks for `count` programs. The sheet must name the mounting holes. It must
/// have one "run program <n>" step for each program (any case). It must not name a program after the
/// last one. It must have the hold-down step, "screw each part down", before the outside cut. The lead
/// of that step depends on the inside program and on the shop's hold.screw setting. Every form of it
/// says "screw each part down".
fn check_router_setup_sheet(setup: &str, count: usize) -> Result<(), String> {
    let text = setup.to_lowercase();
    let refuse = |rule: &str| format!("the setup sheet {rule}: {setup}");
    if !text.contains("mounting holes") {
        return Err(refuse("does not name the mounting holes"));
    }
    for n in 1..=count {
        if !text.contains(&format!("run program {n}")) {
            return Err(refuse(&format!("has no \"run program {n}\" step")));
        }
    }
    if text.contains(&format!("run program {}", count + 1)) {
        return Err(refuse(&format!(
            "names a program after the last one ({count})"
        )));
    }
    if !text.contains("screw each part down") {
        return Err(refuse(
            "has no hold-down step (\"screw each part down\") before the outside cut",
        ));
    }
    Ok(())
}

/// Live router run through the same queue payload as the nest page, including the durable
/// setup sheet and each NC download. Use a unique pool on the disposable server.
fn router(env: &Env, ev: &mut Evidence) -> Result<(), String> {
    use crate::cam_queue::{SHEET, claim, run_claimed};
    use pdm_agent_core::config::RunnerConfig;

    let nest = var("PDM_E2E_NESTS")?;
    let extension = std::env::var("PDM_E2E_PROGRAM_EXTENSION").unwrap_or_else(|_| "nc".into());
    let server = connect(env)?;
    let config = config(env)?;
    let mut ws = workspace(env, &server)?;
    let mut reg = crate::registry(&config);
    let mut tools = tool_set(&mut ws, &mut reg, env, &ev.asks, None)?;
    tools.program_extension = Some(extension);
    let settings = &env.settings;
    let cfg = RunnerConfig { pool: pool_name(), kinds: vec![SHEET.into()], every_seconds: 5, lease_seconds: 1800 };
    let requested = server.queue_job(SHEET, &cfg.pool, &json!({"router": {
        "nest": nest, "sheet_index": 0,
        "mount_tool": settings.hole_tool, "inside_tool": settings.hole_tool, "outside_tool": settings.cut_tool,
    }})).map_err(|e| e.to_string())?;
    let job = claim(&server, &cfg).map_err(|e| e.to_string())?.ok_or("the router request was not claimed")?;
    check(job.id == requested.id, "use a pool dedicated to the router test".into())?;
    let done = run_claimed(&mut tools, &cfg, &job, &|message| eprintln!("{message}")).ok_or("no final router job")?;
    ev.steps.insert("job".into(), json!({"status": done.status, "error": done.last_error, "result": done.result}));
    check(done.status == "done", format!("{} {}", done.status, done.last_error))?;
    let result = done.result.ok_or("no router result")?;
    check(result["setup_sheet"]["version_id"].is_string(), "no stored setup sheet".into())?;
    let jobs: Vec<String> = result["job"]
        .as_array()
        .ok_or("no router job files")?
        .iter()
        .map(|job| job.as_str().map(str::to_owned).ok_or("no router job files"))
        .collect::<Result<_, _>>()?;
    let first = jobs.first().ok_or("no router job files")?;
    let folder = first
        .rsplit_once('/')
        .map(|(folder, _)| folder)
        .ok_or("the router job has no folder")?;
    let dxf = format!("{folder}/Sheet 1.dxf");
    let features = call(&mut tools, "pdm_cam_sheet_features", json!({"dxf": dxf}))?;
    let has_inside = features["chains"].as_array().is_some_and(|chains| {
        chains.iter().any(|chain| {
            let layer = chain["layer"]
                .as_str()
                .unwrap_or_default()
                .to_ascii_uppercase();
            layer == "THROUGH" || layer.starts_with("DEPTH_")
        })
    });
    let stages = router_stages(&jobs, has_inside)?;
    ev.steps.insert(
        "stages".into(),
        json!({"jobs": jobs.clone(), "stages": stages.clone(), "has_inside": has_inside}),
    );
    let posted = result["posted"]
        .as_array()
        .ok_or("no router programs were posted")?;
    check(
        posted.len() == stages.len(),
        format!(
            "expected {} router programs (stages {stages:?}): {posted:?}",
            stages.len()
        ),
    )?;

    let token = std::fs::read_to_string(&env.token_file).map_err(|e| e.to_string())?;
    let setup_id = result["setup_sheet"]["version_id"].as_str().ok_or("no setup sheet version")?;
    let setup = ureq::get(&format!("{}/versions/{setup_id}/blob", env.server.trim_end_matches('/')))
        .set("Authorization", &format!("Bearer {}", token.trim()))
        .call().map_err(|e| e.to_string())?
        .into_string().map_err(|e| e.to_string())?;
    check_router_setup_sheet(&setup, stages.len())?;
    let mut shared = None;
    for (index, row) in posted.iter().enumerate() {
        let id = row["id"].as_str().ok_or("no NC record id")?;
        check(row["stage"] == index + 1, format!("router stages are out of order: {posted:?}"))?;
        let program = server.cam_program(id).map_err(|e| e.to_string())?;
        let data = server.cam_program_file(id).map_err(|e| e.to_string())?;
        check(!data.is_empty() && pdm_agent_core::hash::sha256_bytes(&data) == program.sha256, format!("bad NC download {id}"))?;
        let body = ureq::get(&format!("{}/nc-programs/{id}", env.server.trim_end_matches('/')))
            .set("Authorization", &format!("Bearer {}", token.trim()))
            .call().map_err(|e| e.to_string())?
            .into_string().map_err(|e| e.to_string())?;
        let response: Value = serde_json::from_str(&body).map_err(|e| e.to_string())?;
        let provenance = &response["nc_program"]["router_sheet"];
        check(provenance["nest_id"] == nest && provenance["stage"] == index + 1 && provenance["sheet_index"] == 0,
            format!("incorrect nest provenance: {provenance}"))?;
        let versions = &provenance["source_versions"];
        check(versions.as_array().is_some_and(|sources| !sources.is_empty()), format!("no source versions: {provenance}"))?;
        if let Some(expected) = &shared {
            check(versions == expected, "router programs have different source versions".into())?;
        } else {
            shared = Some(versions.clone());
        }
    }
    Ok(())
}

/// One nest's entry in the evidence: its name, its pull answer, and the sheets done so far.
fn nest_entry(nest: &str, pull: &Value, sheets: &[Value]) -> Value {
    json!({"nest": nest, "pull": pull, "sheets": sheets})
}

/// Puts the nests and the posted copies into the evidence, so a failed run still shows them.
fn record(ev: &mut Evidence, nests: &[Value], posted: &[Value]) {
    ev.steps.insert("nests".into(), Value::Array(nests.to_vec()));
    ev.steps.insert("posted".into(), Value::Array(posted.to_vec()));
}

fn run(env: &Env, ev: &mut Evidence) -> Result<(), String> {
    let nests: Vec<String> = var("PDM_E2E_NESTS")?.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
    check(!nests.is_empty(), "PDM_E2E_NESTS names no nest".to_string())?;
    let server = connect(env)?;
    let config = config(env)?;
    let mut ws = workspace(env, &server)?;
    let mut reg = crate::registry(&config);
    ws.set_lock_conventions(reg.lock_conventions());
    ws.set_design_stamp(config.design_stamp_key.clone(), reg.design_stamps());
    let mut t = tool_set(&mut ws, &mut reg, env, &ev.asks, None)?;

    let mut posted = Vec::new();
    let mut nest_steps = Vec::new();
    for nest in &nests {
        let pulled = call(&mut t, "pdm_nest_sheet_pull", json!({"nest": nest}))?;
        let sheets = pulled["sheets"].as_array().cloned().unwrap_or_default();
        check(!sheets.is_empty(), format!("nest {nest}: the pull gave no sheets: {pulled}"))?;
        let mut sheet_steps: Vec<Value> = Vec::new();
        // The pull goes into the evidence before any sheet runs, so a failed sheet keeps it.
        nest_steps.push(nest_entry(nest, &pulled, &sheet_steps));
        let slot = nest_steps.len() - 1;
        record(ev, &nest_steps, &posted);
        for s in &sheets {
            let n = s["sheet"].as_u64().ok_or_else(|| format!("nest {nest}: a pulled sheet has no number"))?;
            let dxf = s["dxf"].as_str().ok_or_else(|| format!("nest {nest} sheet {n}: no DXF path"))?.to_owned();
            match sheet(&mut t, env, nest, n, &dxf, &mut posted) {
                Ok(step) => {
                    sheet_steps.push(step);
                    nest_steps[slot] = nest_entry(nest, &pulled, &sheet_steps);
                    record(ev, &nest_steps, &posted);
                }
                Err(e) => {
                    // Keep the sheets done so far, and name the sheet that failed, then stop the run.
                    let mut entry = nest_entry(nest, &pulled, &sheet_steps);
                    entry["failed_sheet"] = json!(n);
                    entry["error"] = json!(&e);
                    nest_steps[slot] = entry;
                    record(ev, &nest_steps, &posted);
                    return Err(e);
                }
            }
        }
    }

    let jobs = call(&mut t, "pdm_cam_jobs", json!({}))?;
    ev.steps.insert("cam_jobs".into(), jobs);

    // The posted programs are only queued in the local outbox until they are sent: send them now,
    // as the running agent does, then check that every record reached the server.
    drop(t);
    let sent = pdm_agent_core::cam::send_cam_records(&ws).map_err(|e| format!("sending the CAM records: {e}"))?;
    let refused: Vec<Value> = sent.refused.iter().map(|(id, why)| json!({"id": id, "why": why})).collect();
    let still_waiting = pdm_agent_core::cam::CamRecords::load(ws.root()).map_err(|e| format!("the CAM outbox: {e}"))?.waiting();
    ev.steps.insert(
        "cam_send".into(),
        json!({
            "sent": sent.sent,
            "waiting_after_send": sent.waiting,
            "why": sent.why,
            "summary": sent.summary(),
            "refused": refused,
            "outbox_waiting_now": still_waiting,
        }),
    );
    let refusals = sent.refused.iter().map(|(id, why)| format!("{id}: {why}")).collect::<Vec<_>>().join("; ");
    check(sent.refused.is_empty(), format!("the server refused {} CAM record(s): {refusals}", sent.refused.len()))?;
    check(
        still_waiting == 0,
        format!("{still_waiting} CAM record(s) are still in the outbox after sending: {}", sent.why.clone().unwrap_or_default()),
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Phase queue: the engineer's agent queues each sheet job on the server, for a CAM PC to run.
// ---------------------------------------------------------------------------------------------

/// Queues each sheet of the run phase as a CAM job. The job file sits in a `runner` folder beside
/// the local flow's, so the two programs can be compared. Each queued job is recorded at once.
fn queue(env: &Env, ev: &mut Evidence) -> Result<(), String> {
    let run_doc = read_run(env)?;
    check(run_doc["result"].as_str() == Some("passed"), "run.json did not pass: fix the run phase, then run it again".to_string())?;
    let pool = pool_name();
    let server = connect(env)?;
    let config = config(env)?;
    let mut ws = workspace(env, &server)?;
    let mut reg = crate::registry(&config);
    ws.set_lock_conventions(reg.lock_conventions());
    ws.set_design_stamp(config.design_stamp_key.clone(), reg.design_stamps());
    let mut t = tool_set(&mut ws, &mut reg, env, &ev.asks, Some(pool.clone()))?;

    let mut queued: Vec<Value> = Vec::new();
    for nest in run_doc["steps"]["nests"].as_array().cloned().unwrap_or_default() {
        let nest_id = nest["nest"].as_str().unwrap_or_default().to_owned();
        for s in nest["sheets"].as_array().cloned().unwrap_or_default() {
            let n = s["sheet"].as_u64().ok_or_else(|| format!("nest {nest_id}: a run sheet has no number"))?;
            let what = format!("nest {nest_id} sheet {n}");
            let mut plan = s["plan"].clone();
            let dxf = plan["dxf"].as_str().ok_or_else(|| format!("{what}: the run plan has no dxf"))?.to_owned();
            let folder = dxf.rsplit_once('/').map(|(folder, _)| folder.to_owned()).ok_or_else(|| format!("{what}: the DXF is not in a folder"))?;
            let job = format!("{folder}/Sheet {n} runner/Sheet {n}.camproj");
            plan["job"] = json!(job);
            let program = format!("Sheet {n}.sbp");
            let answer = call(&mut t, "pdm_cam_queue_sheet", json!({"plan": plan, "pool": pool, "post_out": program}))
                .map_err(|e| format!("{what}: queueing {job}: {e}"))?;
            let id = answer["id"].as_str().ok_or_else(|| format!("{what}: the queue gave no job id: {answer}"))?;
            queued.push(json!({
                "nest": nest_id, "sheet": n, "job_id": id, "job": job, "program": program,
                "local_copy": s["copy"], "local_sha256": s["sha256"],
            }));
            ev.steps.insert("queued".into(), Value::Array(queued.clone()));
        }
    }
    check(!queued.is_empty(), "no sheet was queued: the run phase has no sheets".to_string())?;
    let listing = call(&mut t, "pdm_cam_queued", json!({}))?;
    ev.steps.insert("queued_listing".into(), listing);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Phase collect: the queued jobs are run by the CAM PC. Their results and programs are checked.
// ---------------------------------------------------------------------------------------------

/// The job id of one queued entry.
fn queued_id(q: &Value) -> Result<String, String> {
    q["job_id"].as_str().map(str::to_owned).ok_or_else(|| format!("a queued job has no job_id: {q}"))
}

/// One line for an open job: its status, progress and note, or that the server gave no answer.
fn describe_open(id: &str, job: Option<&AgentJob>) -> String {
    match job {
        None => format!("{id}: no answer from the server"),
        Some(j) => format!("{id}: status {}, progress {}, note {:?}", j.status, j.progress.map_or("none".to_string(), |p| p.to_string()), j.progress_note),
    }
}

/// Polls the server every 10 seconds until each queued job is final, or the time limit passes.
/// Each poll prints the count of final jobs.
fn wait_for_jobs(server: &dyn Server, queued: &[Value], latest: &mut BTreeMap<String, AgentJob>, limit: Duration) -> Result<(), String> {
    let ids: Vec<String> = queued.iter().map(queued_id).collect::<Result<_, _>>()?;
    let started = Instant::now();
    loop {
        for id in &ids {
            if latest.get(id).is_some_and(AgentJob::is_final) {
                continue;
            }
            let job = server.job(id).map_err(|e| format!("job {id}: {e}"))?;
            latest.insert(id.clone(), job);
        }
        let open: Vec<String> = ids.iter().filter(|id| !latest.get(*id).is_some_and(AgentJob::is_final)).cloned().collect();
        eprintln!("collect: {} of {} jobs final", ids.len() - open.len(), ids.len());
        if open.is_empty() {
            return Ok(());
        }
        if started.elapsed() >= limit {
            let described: Vec<String> = open.iter().map(|id| describe_open(id, latest.get(id))).collect();
            return Err(format!("{} job(s) still open after {} s: {}", open.len(), limit.as_secs(), described.join("; ")));
        }
        std::thread::sleep(Duration::from_secs(10));
    }
}

/// The queue entry with the job's answer from the server added.
fn job_entry(q: &Value, job: &AgentJob) -> Value {
    let mut entry = q.clone();
    entry["status"] = json!(job.status);
    entry["attempts"] = json!(job.attempts);
    entry["requested_by"] = json!(job.requested_by);
    entry["claimed_by"] = json!(job.claimed_by);
    entry["last_error"] = json!(job.last_error);
    entry["progress_note"] = json!(job.progress_note);
    entry["result"] = json!(job.result);
    entry
}

/// Checks each queued job, one at a time, and records it in `out`. A job's posted program is
/// fetched from the server, written to the output folder, and compared with the local flow's copy.
fn check_jobs(server: &dyn Server, env: &Env, queued: &[Value], latest: &BTreeMap<String, AgentJob>, out: &mut Vec<Value>) -> Result<(), String> {
    for q in queued {
        let id = queued_id(q)?;
        let nest = q["nest"].as_str().unwrap_or_default();
        let sheet = q["sheet"].as_u64().unwrap_or_default();
        let what = format!("nest {nest} sheet {sheet}");
        let job = latest.get(&id).ok_or_else(|| format!("{what}: the server gave no answer for job {id}"))?;
        out.push(job_entry(q, job));
        let at = out.len() - 1;

        check(job.status == "done", format!("{what}: job {id} is {}, not done: {}", job.status, job.last_error))?;
        let claimed = job.claimed_by.as_deref().unwrap_or_default();
        check(
            !claimed.is_empty() && Some(claimed) != job.requested_by.as_deref(),
            format!("{what}: job {id} was claimed by {claimed:?}, not by the CAM PC (requested by {:?})", job.requested_by),
        )?;
        let result = job.result.as_ref().ok_or_else(|| format!("{what}: job {id} has no result"))?;
        let posted = result["posted"].as_array().cloned().unwrap_or_default();
        check(posted.len() == 1, format!("{what}: the result lists {} posted program(s), expected one", posted.len()))?;
        let posted_sha = posted[0]["sha256"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("{what}: the posted program has no sha256"))?.to_owned();
        check(result["records"]["waiting"].as_u64() == Some(0), format!("{what}: {} CAM record(s) still waiting", result["records"]["waiting"]))?;
        check(result["records"]["error"].is_null(), format!("{what}: the CAM records failed: {}", result["records"]["error"]))?;

        // The program as the server keeps it, matched by its hash.
        let job_path = result["job"].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("{what}: the result gives no job path"))?;
        let programs = server.cam_programs(Some(job_path)).map_err(|e| format!("{what}: listing the programs of {job_path}: {e}"))?;
        let program = programs.iter().find(|p| p.sha256 == posted_sha).ok_or_else(|| format!("{what}: the server keeps no program with sha256 {posted_sha} for {job_path}"))?;
        let bytes = server.cam_program_file(&program.id).map_err(|e| format!("{what}: program {}: {e}", program.id))?;
        let name = format!("{nest}-Sheet {sheet}-runner.sbp");
        let path = env.out.join(&name);
        std::fs::create_dir_all(&env.out).map_err(|e| format!("{}: {e}", env.out.display()))?;
        std::fs::write(&path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        let (sha, _) = pdm_agent_core::hash::sha256_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        check(sha == posted_sha, format!("{what}: {name} hashes to {sha}, the posted program to {posted_sha}"))?;

        // The local flow's copy of the same sheet, compared line by line.
        let local_name = q["local_copy"].as_str().unwrap_or_default();
        let local = std::fs::read_to_string(env.out.join(local_name)).map_err(|e| format!("{what}: the local copy {local_name}: {e}"))?;
        let runner = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let compare = compare_programs(&local, &runner);
        out[at]["compare"] = json!(match &compare {
            Ok(outcome) => outcome.to_string(),
            Err(e) => format!("differs: {e}"),
        });
        compare.map_err(|e| format!("{what}: the runner's program differs from the local copy {local_name}: {e}"))?;
    }
    Ok(())
}

fn collect(env: &Env, ev: &mut Evidence) -> Result<(), String> {
    let queue_doc = read_phase(env, "queue")?;
    check(queue_doc["result"].as_str() == Some("passed"), "queue.json did not pass: fix the queue phase, then run it again".to_string())?;
    let queued: Vec<Value> = queue_doc["steps"]["queued"].as_array().cloned().unwrap_or_default();
    check(!queued.is_empty(), "queue.json lists no queued job: run the queue phase first".to_string())?;
    let limit = wait_limit()?;
    let server = connect(env)?;
    let config = config(env)?;
    let mut ws = workspace(env, &server)?;
    let mut reg = crate::registry(&config);
    ws.set_lock_conventions(reg.lock_conventions());
    ws.set_design_stamp(config.design_stamp_key.clone(), reg.design_stamps());
    let mut t = tool_set(&mut ws, &mut reg, env, &ev.asks, None)?;

    let mut latest: BTreeMap<String, AgentJob> = BTreeMap::new();
    let mut jobs: Vec<Value> = Vec::new();
    let outcome = match wait_for_jobs(&server, &queued, &mut latest, limit) {
        Ok(()) => check_jobs(&server, env, &queued, &latest, &mut jobs),
        Err(e) => {
            // Keep what the server said about each job, so a timeout shows its state.
            for q in &queued {
                if let Some(job) = queued_id(q).ok().and_then(|id| latest.get(&id)) {
                    jobs.push(job_entry(q, job));
                }
            }
            Err(e)
        }
    };
    ev.steps.insert("jobs".into(), Value::Array(jobs));
    outcome?;

    let listing = call(&mut t, "pdm_cam_queued", json!({}))?;
    ev.steps.insert("queued_listing".into(), listing);
    Ok(())
}

/// Compares the local flow's program with the runner's. Equal text is identical. Text that matches
/// once the OpenSBP comment lines are left out is identical apart from comments. Otherwise the error
/// names the first differing line, counted without the comment lines.
fn compare_programs(local: &str, runner: &str) -> Result<&'static str, String> {
    if local == runner {
        return Ok("identical");
    }
    let plain = |text: &str| -> Vec<String> { text.lines().filter(|l| !l.trim_start().starts_with('\'')).map(str::to_owned).collect() };
    let (a, b) = (plain(local), plain(runner));
    if a == b {
        return Ok("identical apart from comments");
    }
    let first = a.iter().zip(b.iter()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
    Err(format!("line {} differs (comment lines left out): local {}, runner {}", first + 1, line_at(&a, first), line_at(&b, first)))
}

/// The line at `i` (0-based), quoted, or a note that there is none.
fn line_at(lines: &[String], i: usize) -> String {
    lines.get(i).map_or_else(|| "(no line)".to_string(), |l| format!("{l:?}"))
}

// ---------------------------------------------------------------------------------------------
// Phase floor: the viewer sees the released programs and pulls them to the floor folder.
// ---------------------------------------------------------------------------------------------

fn floor(env: &Env, ev: &mut Evidence) -> Result<(), String> {
    let floor_dir = env.floor.clone().ok_or_else(|| "PDM_E2E_FLOOR must be set for the floor phase".to_string())?;
    let run_doc = read_run(env)?;
    let posted = run_doc["steps"]["posted"].as_array().cloned().unwrap_or_default();
    check(!posted.is_empty(), "run.json lists no posted programs: run the run phase first".to_string())?;

    let server = connect(env)?;
    let config = config(env)?;
    let mut ws = workspace(env, &server)?;
    let mut reg = crate::registry(&config);
    ws.set_lock_conventions(reg.lock_conventions());
    ws.set_design_stamp(config.design_stamp_key.clone(), reg.design_stamps());
    let mut t = tool_set(&mut ws, &mut reg, env, &ev.asks, None)?;

    let programs = call(&mut t, "pdm_cam_programs", json!({}))?;
    let listed = programs["programs"].as_array().cloned().unwrap_or_default();
    let released: Vec<Value> = listed.into_iter().filter(|p| p["release_state"].as_str() == Some("released")).collect();
    check(!released.is_empty(), "no released program: the PE must release the posted programs before the floor pull".to_string())?;

    // Released programs that share a plain file name (case-insensitive). Each one after the first
    // is a collision: the floor file holds the first job's program, so the agent refuses it.
    let mut per_name: BTreeMap<String, usize> = BTreeMap::new();
    for p in &released {
        *per_name.entry(program_file_name(p).to_ascii_lowercase()).or_default() += 1;
    }
    let expected_collisions: usize = per_name.values().map(|n| n.saturating_sub(1)).sum();

    let mut pulls = Vec::new();
    let mut kept: Vec<(PathBuf, String, String)> = Vec::new();
    let mut collisions: Vec<Value> = Vec::new();
    for p in &released {
        let record = p["id"].as_str().ok_or_else(|| format!("a program has no id: {p}"))?;
        let job = p["job"].as_str().ok_or_else(|| format!("program {record} has no job"))?;
        let record_sha = p["sha256"].as_str().ok_or_else(|| format!("program {record} has no sha256"))?;
        // The copy this run posted for the same job, if any, to compare the bytes with.
        let posted_here = posted.iter().find(|e| e["job"].as_str() == Some(job));
        // No `name` first. The agent refuses a file that another job's program holds. The pull is
        // then sent again under a name with the nest folder in front.
        let pulled = match call(&mut t, "pdm_cam_pull", json!({"record": record})) {
            Ok(v) => v,
            Err(text) if text.contains("for another job") => {
                let nest = job
                    .split("Nests/")
                    .nth(1)
                    .and_then(|rest| rest.split('/').next())
                    .ok_or_else(|| format!("{job} has no nest folder after Nests/, so a collision has no name to use"))?;
                let name = format!("{nest} {}", program_file_name(p));
                collisions.push(json!({"record": record, "job": job, "error": text}));
                call(&mut t, "pdm_cam_pull", json!({"record": record, "name": name}))?
            }
            Err(text) => return Err(text),
        };
        let file = PathBuf::from(pulled["file"].as_str().ok_or_else(|| format!("program {record}: the pull gave no file"))?);
        let label = format!("the pulled program {record} ({job})");

        check(file.starts_with(&floor_dir), format!("{label} is at {}, not in the floor folder {}", file.display(), floor_dir.display()))?;
        let readonly = std::fs::metadata(&file).map_err(|e| format!("{}: {e}", file.display()))?.permissions().readonly();
        check(readonly, format!("{label} is not read-only"))?;
        let (sha, _) = pdm_agent_core::hash::sha256_file(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        check(sha == record_sha, format!("{label}: its bytes hash to {sha}, the record says {record_sha}"))?;
        check(pulled["sha256"].as_str() == Some(sha.as_str()), format!("{label}: the pull reports {}, the file hashes to {sha}", pulled["sha256"]))?;
        if let Some(entry) = posted_here {
            let posted_sha = entry["sha256"].as_str().unwrap_or_default();
            check(sha == posted_sha, format!("{label}: its bytes hash to {sha}, the posted copy to {posted_sha}"))?;
        }
        kept.push((file, record_sha.to_string(), label));
        pulls.push(pulled);
    }

    let collision_count = collisions.len();
    ev.steps.insert("programs".into(), programs);
    ev.steps.insert("pulls".into(), Value::Array(pulls));
    ev.steps.insert("collisions".into(), Value::Array(collisions));

    // The end state, after every pull: each released program has its own file, read-only, with
    // its record's bytes. Two programs never share a file.
    let mut distinct: BTreeSet<String> = BTreeSet::new();
    for (file, record_sha, label) in &kept {
        check(file.is_file(), format!("{label}: {} is gone after the pulls", file.display()))?;
        let readonly = std::fs::metadata(file).map_err(|e| format!("{}: {e}", file.display()))?.permissions().readonly();
        check(readonly, format!("{label}: {} is not read-only at the end", file.display()))?;
        let (sha, _) = pdm_agent_core::hash::sha256_file(file).map_err(|e| format!("{}: {e}", file.display()))?;
        check(&sha == record_sha, format!("{label}: at the end {} hashes to {sha}, the record says {record_sha}", file.display()))?;
        distinct.insert(file.display().to_string().to_ascii_lowercase());
    }
    check(
        distinct.len() == released.len(),
        format!("{} released program(s) left {} file(s) on the floor: one file each is expected", released.len(), distinct.len()),
    )?;
    check(
        collision_count == expected_collisions,
        format!("{collision_count} collision(s) on the floor, expected {expected_collisions} from the shared file names"),
    )?;
    Ok(())
}

/// A released program's file name: the last part of its program path.
fn program_file_name(p: &Value) -> String {
    p["program"].as_str().unwrap_or_default().rsplit('/').next().unwrap_or_default().to_string()
}

#[test]
fn the_settings_file_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let example = r#"template = "Router Sheet.camproj"
cut_tool = "T2 3/8 Compression"
hole_tool = "T4 1/4 Compression"
hole_tool_mm = 6.35
sheet = """
zero = { x = "max", y = "min", z = "min" }
units = "in"
"""
"#;
    std::fs::write(&path, example).unwrap();
    let s = read_settings(&path).unwrap();
    assert_eq!(s.template, "Router Sheet.camproj");
    assert_eq!(s.cut_tool, "T2 3/8 Compression");
    assert_eq!(s.hole_tool, "T4 1/4 Compression");
    assert!((s.hole_tool_mm - 6.35).abs() < 1e-9, "hole_tool_mm is {}", s.hole_tool_mm);
    assert_eq!(s.sheet, "zero = { x = \"max\", y = \"min\", z = \"min\" }\nunits = \"in\"\n");

    // A file with no cut_tool is refused, and the error names the key.
    std::fs::write(&path, example.replace("cut_tool", "cut_bit")).unwrap();
    let err = read_settings(&path).err().unwrap();
    assert!(err.contains("cut_tool"), "{err}");

    // An integer diameter reads as a float.
    std::fs::write(&path, example.replace("6.35", "6")).unwrap();
    assert!((read_settings(&path).unwrap().hole_tool_mm - 6.0).abs() < 1e-9);

    // The settings reach the agent's CamCraft connector through the configuration.
    std::fs::write(&path, example).unwrap();
    let settings = read_settings(&path).unwrap();
    let root = dir.path().to_path_buf();
    let env = Env {
        server: "http://127.0.0.1:1".into(),
        token_file: dir.path().join("token"),
        root: root.clone(),
        floor: None,
        out: root,
        settings,
    };
    let config = config(&env).unwrap();
    let camcraft = &config.connectors[0];
    assert_eq!(camcraft.settings["sheet"]["units"], "in");
    assert!(camcraft.settings["sheet"]["template"].as_str().unwrap().ends_with("Router Sheet.camproj"));
}

#[test]
fn programs_that_differ_only_in_comments_compare_as_identical_apart_from_comments() {
    let local = "' Sheet 1 from the local flow\nMS,1,1\n  ' a comment\nJ2,0,0\n";
    let runner = "MS,1,1\nJ2,0,0\n";
    assert_eq!(compare_programs(local, runner), Ok("identical apart from comments"));
}

#[test]
fn identical_programs_compare_as_identical() {
    let text = "' note\nMS,1,1\nJ2,0,0\n";
    assert_eq!(compare_programs(text, text), Ok("identical"));
}

#[test]
fn a_changed_move_is_a_difference_with_its_line() {
    let local = "' note\nMS,1,1\nJ2,0,0\nMZ,-1\n";
    let runner = "MS,1,1\nJ2,0,0.5\nMZ,-1\n";
    let err = compare_programs(local, runner).unwrap_err();
    assert!(err.contains("line 2"), "{err}");
    assert!(err.contains("J2,0,0.5"), "{err}");
}

#[test]
fn router_stages_with_inside_cuts_are_mount_inside_outside() {
    let jobs = vec![
        "Nest/Sheet 1 runner/Sheet 1-1-mount.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-2-inside.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-3-outside.camproj".to_string(),
    ];
    assert_eq!(router_stages(&jobs, true), Ok(vec![0, 1, 2]));
}

#[test]
fn router_stages_of_plain_parts_skip_the_inside_program() {
    let jobs = vec![
        "Nest/Sheet 1 runner/Sheet 1-1-mount.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-3-outside.camproj".to_string(),
    ];
    assert_eq!(router_stages(&jobs, false), Ok(vec![0, 2]));
}

#[test]
fn router_stages_refuse_a_missing_inside_program_when_the_sheet_has_inside_cuts() {
    let jobs = vec![
        "Nest/Sheet 1 runner/Sheet 1-1-mount.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-3-outside.camproj".to_string(),
    ];
    assert!(router_stages(&jobs, true).is_err());
}

#[test]
fn router_stages_refuse_an_inside_program_on_plain_parts() {
    let jobs = vec![
        "Nest/Sheet 1 runner/Sheet 1-1-mount.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-2-inside.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-3-outside.camproj".to_string(),
    ];
    assert!(router_stages(&jobs, false).is_err());
}

#[test]
fn router_stages_refuse_a_missing_mount_or_outside_program() {
    let no_mount = vec![
        "Nest/Sheet 1 runner/Sheet 1-2-inside.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-3-outside.camproj".to_string(),
    ];
    assert!(router_stages(&no_mount, true).is_err());
    let no_outside = vec![
        "Nest/Sheet 1 runner/Sheet 1-1-mount.camproj".to_string(),
        "Nest/Sheet 1 runner/Sheet 1-2-inside.camproj".to_string(),
    ];
    assert!(router_stages(&no_outside, true).is_err());
}

#[test]
fn router_stages_refuse_a_job_file_with_no_stage_name() {
    let jobs = vec!["Nest/Sheet 1 runner/Sheet 1.camproj".to_string()];
    assert!(router_stages(&jobs, false).is_err());
}

#[test]
fn the_setup_sheet_of_two_programs_needs_the_hold_down_and_no_third() {
    let text = "# Router programs\n\n1. Run program 1 \u{2014} a.\n2. Screw the sheet down through the 4 mounting holes.\n3. Run program 2 \u{2014} b.\n";
    let with_hold_down = format!(
        "{text}4. Screw each part down where it is checked below; the parts that are not are held as marked.\n"
    );
    assert_eq!(check_router_setup_sheet(&with_hold_down, 2), Ok(()));
    assert!(check_router_setup_sheet(text, 2).is_err());
    assert!(check_router_setup_sheet(&with_hold_down, 3).is_err());
    let inside_hold_down = format!(
        "{text}4. Screw each part down through its inside cuts \u{2014} not verified: the agent's configuration sets no sheet.hold.screw thresholds.\n"
    );
    assert_eq!(check_router_setup_sheet(&inside_hold_down, 2), Ok(()));
}

#[test]
fn the_setup_sheet_of_three_programs_needs_the_hold_down_and_program_3() {
    let text = "# Router programs\n\n1. Run program 1 \u{2014} a.\n2. Screw the sheet down through the 8 mounting holes.\n3. Run program 2 \u{2014} b.\n4. Clear any retained inside slugs, then screw each part down where it is checked below; the parts that are not are held as marked.\n5. After every part is secure, run program 3 \u{2014} c.\n";
    assert_eq!(check_router_setup_sheet(text, 3), Ok(()));
    let inside_variant = "# Router programs\n\n1. Run program 1 \u{2014} a.\n2. Screw the sheet down through the 8 mounting holes.\n3. Run program 2 \u{2014} b.\n4. Clear any retained inside slugs and screw each part down through its inside cuts \u{2014} not verified.\n5. After every part is secure, run program 3 \u{2014} c.\n";
    assert_eq!(check_router_setup_sheet(inside_variant, 3), Ok(()));
    let without_three = text.replace("run program 3", "run the last one");
    assert!(check_router_setup_sheet(&without_three, 3).is_err());
    let without_holes = text.replace("mounting holes", "holes");
    assert!(check_router_setup_sheet(&without_holes, 3).is_err());
}
