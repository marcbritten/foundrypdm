//! CamCraft as an `pdm_agent_core` connector (kind `camcraft`).
//!
//! | Operation | How |
//! |---|---|
//! | `cam_build_job` `{job, model?, template?, shop?, expect_bounds?}` | A job script with no window: template, pinned model, the placement check when `expect_bounds` is given, the shop's build steps, save. Never over an existing job. `shop` `{folder, dir, root}` points the template's post and machine from another computer's shop folder at this computer's copies before the save, and the answer lists them as `repointed`. The machine is read after the save |
//! | `cam_job_status` `{job}` | `get_job` from the window that has the job open. Else a headless script: `operations()`, `report()` and the machine |
//! | `cam_job_files` `{job}` | A job script that reads the setups, machine and operations. [`crate::script::job_files`] says which posts the job reads, with no window |
//! | `cam_post` `{job, out, cps?}` | A job script that generates, verifies, and posts only when verify is clean, only while no window the agent knows has the job open. `cps` (this computer's post) posts with that file for this run only, and stands in for each setup's post file in the loaded job (CamCraft 0.34.0 verifies the post that a setup names). Any refusal renames an output at `out` to `*.not-verified` |
//! | `cam_refresh_model` `{job, model, sha256, linked?, expect_bounds?}` | A job script with no window that imports the pinned model again under its own name when the job holds another version, and saves the job. With `expect_bounds` the imported model is checked against the box before the save. Refused while a CamCraft window has the job open |
//! | `open` | `camcraft-ui --mcp-port <free port> <job>`, recorded so the window can be read (0.25.0 and later) |
//! | `open_documents` | `get_job` from each recorded window that still answers (no unsaved flag: CamCraft gives none) |
//! | `cam_sheet_features` `{dxf, sheet}` | A job script that loads the sheet template, places the nested sheet DXF and lists its contours and the template's tools. Saves nothing |
//! | `cam_build_sheet_job` `{plan, shop?}` | Reads the sheet again, checks the plan against it ([`crate::sheet::plan_steps`]), then builds and saves the job from the template. Never over an existing job. `shop` repoints the template's shop files as in `cam_build_job`, and the answer lists them as `repointed` |
//!
//! Settings (`[connector.settings]`): `template`, `build_steps` (`[{tool, args}]`), `pinned_version`,
//! `build_seconds`, `report_seconds`, `post_seconds`, `state_dir`, and `sheet` (see
//! [`crate::sheet::SheetSettings`]). No shop value has a default.

use crate::cli::{CamCraftPrograms, Version};
use crate::script::{BuildResult, BuildSpec, ShopFolder, build_script, files_script, job_files, post_script, post_verdict, refresh_model_script, repoint_steps, report_script, with_repoints};
use crate::sheet::{Features, Sheet, SheetMode, SheetPlan, SheetSettings, features_script, nest_part_gap, path_js, plan_steps, resolve_sheet, router_programs};
use crate::window::{WindowRecord, Windows, free_port};
use pdm_agent_core::config::ConnectorConfig;
use pdm_agent_core::connector::{Connector, ConnectorError, ConnectorInfo, ConnectorStatus, OpenDocument, Operation, Result, unsupported};
use pdm_agent_core::hash::sha256_file;
use pdm_agent_core::lock::now_secs;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const KNOWN_SETTINGS: [&str; 8] = ["template", "build_steps", "pinned_version", "build_seconds", "report_seconds", "post_seconds", "state_dir", "sheet"];
const READ_TIMEOUT: Duration = Duration::from_secs(5);

struct Settings {
    template: Option<PathBuf>,
    build_steps: Vec<Value>,
    pinned: Option<Version>,
    build: Duration,
    report: Duration,
    post: Duration,
    state_dir: PathBuf,
    sheet: SheetSettings,
}

fn default_state_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("pdm-agent"))
        .unwrap_or_else(|| std::env::temp_dir().join("pdm-agent"))
}

fn parse_settings(v: &Value) -> (Settings, Vec<String>) {
    let mut problems = Vec::new();
    let empty = serde_json::Map::new();
    let map = v.as_object().unwrap_or(&empty);
    for k in map.keys() {
        if !KNOWN_SETTINGS.contains(&k.as_str()) {
            problems.push(format!("unknown setting `{k}` (known: {})", KNOWN_SETTINGS.join(", ")));
        }
    }
    let secs = |k: &str, default: u64, problems: &mut Vec<String>| match map.get(k) {
        None => Duration::from_secs(default),
        Some(v) => match v.as_u64() {
            Some(n) if n > 0 => Duration::from_secs(n),
            _ => {
                problems.push(format!("`{k}` must be a whole number of seconds"));
                Duration::from_secs(default)
            }
        },
    };
    let build = secs("build_seconds", 300, &mut problems);
    let report = secs("report_seconds", 120, &mut problems);
    let post = secs("post_seconds", 600, &mut problems);
    let build_steps = match map.get("build_steps") {
        None => Vec::new(),
        Some(Value::Array(steps)) => {
            for (i, s) in steps.iter().enumerate() {
                if s.get("tool").and_then(Value::as_str).is_none() || s.get("args").is_some_and(|a| !a.is_object()) {
                    problems.push(format!("build_steps[{i}] needs `tool` (text) and, if any, `args` (a table)"));
                }
            }
            steps.clone()
        }
        Some(_) => {
            problems.push("`build_steps` must be a list of { tool, args }".into());
            Vec::new()
        }
    };
    let pinned = match map.get("pinned_version").map(|v| v.as_str().and_then(Version::parse)) {
        None => None,
        Some(Some(v)) => Some(v),
        Some(None) => {
            problems.push("`pinned_version` must look like \"0.26.0\"".into());
            None
        }
    };
    let template = map.get("template").and_then(Value::as_str).map(PathBuf::from);
    let state_dir = map.get("state_dir").and_then(Value::as_str).map(PathBuf::from).unwrap_or_else(default_state_dir);
    let (sheet, sheet_problems) = SheetSettings::parse(map.get("sheet"));
    problems.extend(sheet_problems);
    (Settings { template, build_steps, pinned, build, report, post, state_dir, sheet }, problems)
}

pub struct CamCraftConnector {
    info: ConnectorInfo,
    programs: CamCraftPrograms,
    settings: Settings,
    problems: Vec<String>,
    version: Option<std::result::Result<Version, String>>,
    windows: Windows,
}

fn arg_path(args: &Value, key: &str) -> Option<PathBuf> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)
}

fn failed(e: impl Into<String>) -> ConnectorError {
    ConnectorError::Failed(e.into())
}

/// The `expect_bounds` argument (2026-12-12): the box the imported model must have. Missing or null gives
/// None (no placement check). Else `min` and `max` are arrays of three finite numbers, and `tolerance_mm`
/// is a finite number that is not negative. Anything else is refused before the CAM program runs.
fn expect_bounds(args: &Value) -> Result<Option<Value>> {
    let v = match args.get("expect_bounds") {
        None | Some(Value::Null) => return Ok(None),
        Some(v) => v,
    };
    let point = |key: &str| -> Option<[f64; 3]> {
        let a = v.get(key)?.as_array()?;
        if a.len() != 3 {
            return None;
        }
        let mut out = [0.0; 3];
        for (o, x) in out.iter_mut().zip(a) {
            *o = x.as_f64().filter(|n| n.is_finite())?;
        }
        Some(out)
    };
    let tolerance = v.get("tolerance_mm").and_then(Value::as_f64).filter(|t| t.is_finite() && *t >= 0.0);
    match (point("min"), point("max"), tolerance) {
        (Some(min), Some(max), Some(tolerance_mm)) => Ok(Some(json!({"min": min, "max": max, "tolerance_mm": tolerance_mm}))),
        _ => Err(failed("`expect_bounds` must be {min: [x, y, z], max: [x, y, z], tolerance_mm}")),
    }
}

impl CamCraftConnector {
    pub fn from_config(config: &ConnectorConfig) -> CamCraftConnector {
        let (settings, problems) = parse_settings(&config.settings);
        let windows = Windows::new(settings.state_dir.join("camcraft-windows.json"));
        CamCraftConnector {
            info: ConnectorInfo { id: config.id.clone(), kind: config.kind.name().into(), extensions: config.effective_extensions() },
            programs: CamCraftPrograms::locate(config.cli.as_deref(), config.program.as_deref()),
            settings,
            problems,
            version: None,
            windows,
        }
    }

    pub fn programs(&self) -> &CamCraftPrograms {
        &self.programs
    }

    fn version(&mut self) -> std::result::Result<Version, String> {
        if self.version.is_none() {
            self.version = Some(self.programs.version());
        }
        self.version.clone().unwrap_or_else(|| Err("no version".into()))
    }

    /// The installed build, refused when it isn't the shop's pinned one.
    fn ready(&mut self) -> std::result::Result<Version, String> {
        let v = self.version()?;
        match self.settings.pinned {
            Some(p) if p != v => Err(format!("the installed CamCraft is {v}, but the shop's pinned build is {p}")),
            _ => Ok(v),
        }
    }

    fn scratch(&self) -> PathBuf {
        self.settings.state_dir.join("camcraft-scripts")
    }

    /// The calls that point the template's shop files at this computer's shop folder, and a note for
    /// each, when `args` names one as `shop: {folder, dir, root}`. Nothing when it names none.
    fn repoints(&mut self, template: &Path, args: &Value) -> Result<(Vec<Value>, Vec<Value>)> {
        let shop = match args.get("shop") {
            None | Some(Value::Null) => return Ok((vec![], vec![])),
            Some(s) => s,
        };
        let (Some(root), Some(folder), Some(dir)) = (shop["root"].as_str(), shop["folder"].as_str(), shop["dir"].as_str()) else {
            return Err(failed("`shop` must be {folder, dir, root}"));
        };
        let run = self.programs.script(&files_script(template), &self.scratch(), self.settings.report).map_err(failed)?;
        if run.timed_out {
            return Err(failed(format!("reading the template's shop files was stopped after {} s", self.settings.report.as_secs())));
        }
        match run.json() {
            Some(answer) if run.code == Some(0) => Ok(repoint_steps(&answer, &ShopFolder { root: Path::new(root), local: Path::new(folder), dir })),
            _ => Err(failed(format!("CamCraft couldn't read the template's shop files (exit {:?}): {}", run.code, run.stderr_tail()))),
        }
    }

    /// Build a job from a template and a model. With `expect_bounds`, the script checks the imported model
    /// against that box before it saves the job.
    fn build_job(&mut self, args: &Value) -> Result<Value> {
        let v = self.ready().map_err(ConnectorError::Off)?;
        let job = arg_path(args, "job").ok_or_else(|| failed("cam_build_job needs `job`"))?;
        let template = arg_path(args, "template")
            .or_else(|| self.settings.template.clone())
            .ok_or_else(|| ConnectorError::Unsupported(Operation::CamBuildJob, "no template: set `template` in [connector.settings]".into()))?;
        let model = arg_path(args, "model");
        let expect = expect_bounds(args)?;
        if job.exists() {
            return Err(failed(format!("{} already exists; a job is never built over", job.display())));
        }
        if !template.is_file() {
            return Err(failed(format!("the template {} isn't there", template.display())));
        }
        if let Some(m) = &model
            && !m.is_file()
        {
            return Err(failed(format!("the model {} isn't there", m.display())));
        }
        if let Some(dir) = job.parent() {
            std::fs::create_dir_all(dir).map_err(|e| failed(format!("{}: {e}", dir.display())))?;
        }
        let (repoint, notes) = self.repoints(&template, args)?;
        let steps = with_repoints(repoint, &self.settings.build_steps);
        let js = build_script(&BuildSpec { template: &template, model: model.as_deref(), job: &job, steps: &steps, expect: expect.as_ref() });
        let out = self.programs.script(&js, &self.scratch(), self.settings.build).map_err(failed)?;
        if out.timed_out {
            return Err(failed(format!("the build was stopped after {} s", self.settings.build.as_secs())));
        }
        let result = out.json().as_ref().and_then(BuildResult::from_answer).ok_or_else(|| {
            failed(format!("camcraft-cli script gave no step results (exit {:?}): {}", out.code, out.stderr_tail()))
        })?;
        if !result.ok {
            return Err(match result.failed_step() {
                Some((step, error)) => ConnectorError::StepFailed { step, error },
                None => failed("the build stopped at a step"),
            });
        }
        Ok(json!({
            "job": job.display().to_string(),
            "template": template.display().to_string(),
            "template_sha256": sha256_file(&template).map(|(s, _)| s).unwrap_or_default(),
            "model": model.map(|m| m.display().to_string()),
            "camcraft": v.to_string(),
            "machine": result.machine,
            "repointed": notes,
            "steps": result.steps.len(),
        }))
    }

    /// The template sheet jobs start from: the sheet's own, else the connector's.
    fn sheet_template(&self) -> Option<PathBuf> {
        self.settings.sheet.template.as_ref().map(PathBuf::from).or_else(|| self.settings.template.clone())
    }

    /// The sheet template's tools (name and diameter), read by loading the
    /// template only. Nothing is saved.
    fn template_tools(&mut self) -> Result<Value> {
        self.ready().map_err(ConnectorError::Off)?;
        let template = self
            .sheet_template()
            .ok_or_else(|| failed("no template: set `sheet.template` or `template` in [connector.settings]"))?;
        if !template.is_file() {
            return Err(failed(format!("the template {} isn't there", template.display())));
        }
        let script = format!(
            "cam.load({});\nconst job = cam.call(\"get_job\", {{ summary: true }});\n(job.tools)",
            path_js(&template)
        );
        let run = self.programs.script(&script, &self.scratch(), self.settings.report).map_err(failed)?;
        if run.timed_out {
            return Err(failed("reading the template's tools was stopped"));
        }
        let Some(answer) = run.json() else {
            return Err(failed(format!(
                "CamCraft couldn't read the template (exit {:?}): {}",
                run.code,
                run.stderr_tail()
            )));
        };
        let tools = answer
            .as_array()
            .map(|ts| {
                ts.iter()
                    .filter_map(|t| {
                        Some(json!({
                            "name": t.get("name")?.as_str()?.to_owned(),
                            "diameter": t.pointer("/definition/diameter")?.as_f64()?,
                        }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if tools.is_empty() {
            return Err(failed("the template lists no tools"));
        }
        Ok(json!({ "tools": tools }))
    }

    /// Read a sheet as a build would place it: its contours and the template's tools.
    fn read_sheet(&mut self, dxf: &Path, sheet: &Sheet, router: bool) -> Result<(PathBuf, Features)> {
        self.ready().map_err(ConnectorError::Off)?;
        sheet.check().map_err(failed)?;
        let template = self
            .sheet_template()
            .ok_or_else(|| ConnectorError::Unsupported(Operation::CamSheetFeatures, "no template: set `sheet.template` or `template` in [connector.settings]".into()))?;
        if !template.is_file() {
            return Err(failed(format!("the template {} isn't there", template.display())));
        }
        if !dxf.is_file() {
            return Err(failed(format!("the sheet {} isn't there", dxf.display())));
        }
        let run = self.programs.script(&features_script(&template, dxf, sheet), &self.scratch(), self.settings.report).map_err(failed)?;
        if run.timed_out {
            return Err(failed(format!("reading the sheet was stopped after {} s", self.settings.report.as_secs())));
        }
        let answer = match run.json() {
            Some(a) if run.code == Some(0) => a,
            _ => return Err(failed(format!("CamCraft couldn't read the sheet (exit {:?}): {}", run.code, run.stderr_tail()))),
        };
        if router && (!answer["operations"].as_array().is_some_and(Vec::is_empty)
            || !answer["setups"].as_array().is_some_and(|setups| setups.len() <= 1))
        {
            return Err(failed("router programs require a sheet template with one setup and no operations"));
        }
        let mut features = Features::from_answer(&answer, sheet).map_err(failed)?;
        // The gap a PDM nest proved between its parts, from the comment it writes at the top of
        // the sheet DXF (2026-11-27). CamCraft's reader skips comments, so this reads the file.
        let text = std::fs::read(dxf).map_err(|e| failed(format!("{}: {e}", dxf.display())))?;
        features.recorded_gap = nest_part_gap(&String::from_utf8_lossy(&text));
        // The real outlines and inside cuts for the screw check: the sheet DXF's own geometry,
        // matched to the read's contours (the read gives boxes only).
        features.match_dxf_contours(&String::from_utf8_lossy(&text));
        Ok((template, features))
    }

    fn sheet_features(&mut self, args: &Value) -> Result<Value> {
        let dxf = arg_path(args, "dxf").ok_or_else(|| failed("cam_sheet_features needs `dxf`, the nested sheet"))?;
        let given: Option<Sheet> = match args.get("sheet") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value(v.clone())
                    .map_err(|e| failed(format!("cam_sheet_features `sheet` must be {{length, width, thickness}} in mm ({e})")))?,
            ),
        };
        let (sheet, note) = resolve_sheet(&dxf, given.as_ref()).map_err(failed)?;
        let (template, features) = self.read_sheet(&dxf, &sheet, false)?;
        let mut out = features.to_json();
        out["template"] = json!(template.display().to_string());
        out["missing_settings"] = json!(self.settings.sheet.missing());
        out["sheet"] = note;
        Ok(out)
    }

    fn build_sheet_job(&mut self, args: &Value) -> Result<Value> {
        let mut plan: SheetPlan = serde_json::from_value(args.get("plan").cloned().unwrap_or(Value::Null)).map_err(|e| failed(format!("the plan can't be read: {e}")))?;
        let job = PathBuf::from(&plan.job);
        let router = plan.mode == SheetMode::Router3Stage;
        if !router && job.exists() {
            return Err(failed(format!("{} already exists; a job is never built over", job.display())));
        }
        let v = self.ready().map_err(ConnectorError::Off)?;
        let (sheet, note) = resolve_sheet(Path::new(&plan.dxf), plan.sheet.as_ref()).map_err(failed)?;
        plan.sheet = Some(sheet);
        let fingerprints = |dxf: &Path, template: &Path| {
            [dxf, template].map(|path| sha256_file(path).map(|(sha, _)| sha).map_err(|e| failed(format!("{}: {e}", path.display()))))
        };
        let dxf = Path::new(&plan.dxf);
        let original = if router {
            let template = self.sheet_template().ok_or_else(|| failed("no sheet template"))?;
            let [sheet, template] = fingerprints(dxf, &template);
            Some([sheet?, template?])
        } else {
            None
        };
        let (template, features) = self.read_sheet(dxf, &sheet, router)?;
        let route = self.settings.sheet.pockets.resolve(v);
        let nest = if router { crate::sheet::nest_sidecar(Path::new(&plan.dxf)) } else { None };
        if let Some(nest) = &nest {
            if nest.mount.as_ref().is_some_and(|mount| !mount.enough_room) {
                return Err(failed("the nest did not have room for its mounting holes"));
            }
            if let Some(limit) = nest.mount.as_ref().and_then(|mount| mount.outside_tool_diameter_mm) {
                for op in plan.operations.iter().filter(|op| op.kind == crate::sheet::OpKind::CutOut) {
                    if features.tools.get(&op.tool).is_some_and(|diameter| *diameter > limit + 1e-9) {
                        return Err(failed(format!("outside tool {} exceeds the {limit} mm cutter used to place the nest's mounting holes", op.tool)));
                    }
                }
            }
            if plan.material.is_none() {
                plan.material = nest.material.as_deref().map(|m| m.trim().to_ascii_lowercase())
                    .filter(|m| crate::sheet::CAMCRAFT_MATERIALS.contains(&m.as_str()));
            }
        }
        let refused = |p: Vec<String>| failed(format!("the plan was refused:\n- {}", p.join("\n- ")));
        let (paths, programs) = if router {
            let paths = pdm_agent_core::cam::router_job_paths(&job).ok_or_else(|| failed("the router job needs a file name"))?;
            (paths.into_iter().collect::<Vec<_>>(), router_programs(&plan, &features, &self.settings.sheet, route).map_err(refused)?)
        } else {
            let (operations, steps) = plan_steps(&plan, &features, &self.settings.sheet, route).map_err(refused)?;
            (vec![job.clone()], vec![crate::sheet::RouterProgram { stage: 0, operations, steps }])
        };
        // Each part checked for screwing down through its inside cuts, for the setup sheet.
        let screws: Vec<crate::sheet::PartScrew> = programs.iter().flat_map(|p| p.operations.iter().flat_map(|o| o.screws.clone())).collect();
        let (repoint, notes) = self.repoints(&template, args)?;
        let dir = job.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(dir).map_err(|e| failed(format!("{}: {e}", dir.display())))?;
        let mut reserved = Vec::new();
        // The job files keep their stage names (a skipped stage leaves no file); the answer and the
        // setup sheet number the programs by their place in the run.
        let mut sheet_paths: Vec<(usize, PathBuf)> = Vec::new();
        let built = (|| {
            let mut answers = Vec::new();
            for program in &programs {
                let path = paths
                    .get(program.stage)
                    .ok_or_else(|| failed(format!("the router program for stage {} has no job path", program.stage)))?;
                std::fs::OpenOptions::new().write(true).create_new(true).open(path)
                    .map_err(|e| failed(format!("{}: {e}", path.display())))?;
                reserved.push(path.clone());
                let steps = with_repoints(repoint.clone(), &program.steps);
                let result = self.save_sheet_job(&template, path, &steps)?;
                let mut answer = json!({
                    "job": path.display().to_string(),
                    "template": template.display().to_string(),
                    "template_sha256": sha256_file(&template).map(|(s, _)| s).unwrap_or_default(),
                    "sheet_dxf": plan.dxf,
                    "sheet_dxf_sha256": sha256_file(Path::new(&plan.dxf)).map(|(s, _)| s).unwrap_or_default(),
                    "camcraft": v.to_string(),
                    "pockets": route.as_str(),
                    "machine": result.machine,
                    "operations": program.operations.iter().map(|o| o.json()).collect::<Vec<_>>(),
                    "part_gap": features.part_gap_json(),
                    "sheet": note,
                    "repointed": notes,
                    "steps": result.steps.len(),
                });
                if router {
                    answer["stage"] = json!(answers.len() + 1);
                    sheet_paths.push((program.stage, path.clone()));
                    if let Some(nest) = &nest {
                        let sheet_index = nest.sheet.checked_sub(1).ok_or_else(|| failed("the nest sidecar has an invalid sheet number"))?;
                        answer["router_sheet"] = json!({"nest_id": nest.nest, "sheet_index": sheet_index, "stage": answers.len() + 1});
                    }
                    answer["job_sha256"] = json!(sha256_file(path).map_err(|e| failed(e.to_string()))?.0);
                }
                answers.push(answer);
            }
            if let Some(original) = original {
                let [sheet, template] = fingerprints(dxf, &template);
                if original != [sheet?, template?] {
                    return Err(failed("the nest DXF or sheet template changed during the router build"));
                }
            }
            Ok(answers)
        })();
        let answers = match built {
            Ok(answers) => answers,
            Err(error) => {
                for path in reserved {
                    let _ = std::fs::remove_file(path);
                }
                return Err(error);
            }
        };
        if router {
            Ok(json!({
                "job": job.display().to_string(),
                "programs": answers,
                "setup_sheet": crate::sheet::router_setup_sheet(&features, &sheet_paths, &screws, &self.settings.sheet),
            }))
        } else {
            answers.into_iter().next().ok_or_else(|| failed("the sheet build returned no job"))
        }
    }

    fn save_sheet_job(&self, template: &Path, job: &Path, steps: &[Value]) -> Result<BuildResult> {
        let js = build_script(&BuildSpec { template, model: None, job, steps, expect: None });
        let out = self.programs.script(&js, &self.scratch(), self.settings.build).map_err(failed)?;
        if out.timed_out {
            return Err(failed(format!("the build was stopped after {} s", self.settings.build.as_secs())));
        }
        let result = out.json().as_ref().and_then(BuildResult::from_answer).ok_or_else(|| {
            failed(format!("camcraft-cli script gave no step results (exit {:?}): {}", out.code, out.stderr_tail()))
        })?;
        if !result.ok {
            return Err(failed(format!("the build stopped at {}", result.failure().unwrap_or_else(|| "a step".into()))));
        }
        Ok(result)
    }

    fn job_status(&mut self, args: &Value) -> Result<Value> {
        let job = arg_path(args, "job").ok_or_else(|| failed("cam_job_status needs `job`"))?;
        let mut out = json!({"job": job.display().to_string(), "machine": null});
        match self.windows.with_job(&job, READ_TIMEOUT) {
            Some((rec, Some(live))) => {
                out["open_in_window"] = json!(true);
                out["port"] = json!(rec.port);
                out["models"] = live.get("models").cloned().unwrap_or(Value::Null);
                out["operations"] = live.get("operations").cloned().unwrap_or(Value::Null);
                out["machine"] = live.get("machine").and_then(|m| m.get("path")).cloned().unwrap_or(Value::Null);
                return Ok(out);
            }
            // A window started with this job didn't answer: busy or starting. Say so, and read
            // the saved file below.
            Some((rec, None)) => {
                out["open_in_window"] = json!("unknown");
                out["port"] = json!(rec.port);
                out["note"] = json!("a CamCraft window started with this job didn't answer (busy or starting); it may have it open");
            }
            None => out["open_in_window"] = json!(false),
        }
        self.ready().map_err(ConnectorError::Off)?;
        let run = self.programs.script(&report_script(&job), &self.scratch(), self.settings.report).map_err(failed)?;
        match run.json() {
            Some(answer) if run.code == Some(0) => {
                out["operations"] = answer.get("operations").cloned().unwrap_or(Value::Null);
                out["report"] = answer.get("report").cloned().unwrap_or(Value::Null);
                out["machine"] = answer.get("machine").cloned().unwrap_or(Value::Null);
            }
            _ => out["report_error"] = json!(if run.timed_out { "stopped at the time limit".to_string() } else { run.stderr_tail() }),
        }
        Ok(out)
    }

    /// The posts and machine a saved job reads when it is posted, read by CamCraft with no window.
    fn read_job_files(&mut self, args: &Value) -> Result<Value> {
        let job = arg_path(args, "job").ok_or_else(|| failed("cam_job_files needs `job`"))?;
        self.ready().map_err(ConnectorError::Off)?;
        if !job.is_file() {
            return Err(failed(format!("{} isn't there", job.display())));
        }
        let run = self.programs.script(&files_script(&job), &self.scratch(), self.settings.report).map_err(failed)?;
        if run.timed_out {
            return Err(failed(format!("reading the job was stopped after {} s", self.settings.report.as_secs())));
        }
        match run.json() {
            Some(answer) if run.code == Some(0) => Ok(job_files(&answer)),
            _ => Err(failed(format!("CamCraft couldn't read the job (exit {:?}): {}", run.code, run.stderr_tail()))),
        }
    }

    fn post(&mut self, args: &Value) -> Result<Value> {
        let job = arg_path(args, "job").ok_or_else(|| failed("cam_post needs `job`"))?;
        let out_file = arg_path(args, "out").ok_or_else(|| failed("cam_post needs `out`, the NC file"))?;
        if !job.is_file() {
            return Err(failed(format!("{} isn't there", job.display())));
        }
        match self.windows.with_job(&job, READ_TIMEOUT) {
            Some((rec, Some(_))) => {
                return Err(failed(format!(
                    "{} is open in a CamCraft window (port {}); save and close it there first, so the post is what PE sees",
                    job.display(),
                    rec.port
                )));
            }
            // Fails closed: a window started with this job that doesn't answer may still have it open.
            Some((rec, None)) => {
                return Err(failed(format!(
                    "a CamCraft window started with {} (port {}) didn't answer, so the agent can't tell whether it still has the job open; close that window, or try again in a moment",
                    job.display(),
                    rec.port
                )));
            }
            None => {}
        }
        self.ready().map_err(ConnectorError::Off)?;
        let cps = arg_path(args, "cps");
        if let Some(c) = &cps
            && !c.is_file()
        {
            return Err(failed(format!("the post {} isn't there", c.display())));
        }
        let run = self.programs.script(&post_script(&job, &out_file, cps.as_deref()), &self.scratch(), self.settings.post).map_err(failed)?;
        match post_verdict(&run) {
            Ok(answer) => Ok(json!({"posted": out_file.display().to_string(), "answer": answer})),
            Err(why) => {
                // Fails closed: an output left at `out` by an older run, or by a post that a time
                // limit stopped during the write, is kept under a name that says it wasn't verified.
                let mut kept = String::new();
                if out_file.exists() {
                    let renamed = PathBuf::from(format!("{}.not-verified", out_file.display()));
                    if std::fs::rename(&out_file, &renamed).is_ok() {
                        kept = format!(". The output was renamed to {}", renamed.display());
                    }
                }
                Err(failed(format!("the post was refused ({why}){kept}")))
            }
        }
    }

    /// Import a job's pinned model again, when the job holds another version of it, and save the job.
    /// `sha256` is the pinned version's. The pinned file must be that version. With `linked`, the model
    /// linked to that file is imported again from `model`, so the job then links `model`. With
    /// `expect_bounds`, the imported model is checked against that box before the save. A job open in
    /// a CamCraft window is refused: CamCraft imports the linked model again there by itself.
    fn refresh_model(&mut self, args: &Value) -> Result<Value> {
        let job = arg_path(args, "job").ok_or_else(|| failed("cam_refresh_model needs `job`"))?;
        let model = arg_path(args, "model").ok_or_else(|| failed("cam_refresh_model needs `model`, the pinned copy"))?;
        let linked = arg_path(args, "linked");
        let sha = args.get("sha256").and_then(Value::as_str).ok_or_else(|| failed("cam_refresh_model needs `sha256`, the pinned version's"))?;
        let expect = expect_bounds(args)?;
        if !job.is_file() {
            return Err(failed(format!("{} isn't there", job.display())));
        }
        let now = sha256_file(&model).map(|(s, _)| s).map_err(|e| failed(format!("{}: {e}", model.display())))?;
        if now != sha {
            return Err(failed(format!("{} isn't the version the agent pins, so it isn't imported", model.display())));
        }
        match self.windows.with_job(&job, READ_TIMEOUT) {
            Some((rec, Some(_))) => {
                return Err(failed(format!(
                    "{} is open in a CamCraft window (port {}). CamCraft imports the linked model again there. Save the job in the window",
                    job.display(),
                    rec.port
                )));
            }
            // Fails closed: a window started with this job that doesn't answer may still have it open.
            Some((rec, None)) => {
                return Err(failed(format!(
                    "a CamCraft window started with {} (port {}) didn't answer, so the agent can't tell whether it still has the job open; close that window, or try again in a moment",
                    job.display(),
                    rec.port
                )));
            }
            None => {}
        }
        self.ready().map_err(ConnectorError::Off)?;
        let run = self.programs.script(&refresh_model_script(&job, &model, sha, linked.as_deref(), expect.as_ref()), &self.scratch(), self.settings.build).map_err(failed)?;
        if run.timed_out {
            return Err(failed(format!("importing the model again was stopped after {} s", self.settings.build.as_secs())));
        }
        let answer = match run.json() {
            Some(a) if refresh_answer_counts(run.code, &a) => a,
            _ => return Err(failed(format!("CamCraft couldn't import the model again (exit {:?}): {}", run.code, run.stderr_tail()))),
        };
        refresh_answer(&job, &model, sha, &answer)
    }
}

/// Whether the refresh script's answer counts. camcraft-cli exits 1 after a failed `cam.*` call,
/// also when the script caught it and answered. So a refused import (`ok: false` with its step)
/// counts with any exit code. Any other answer counts only with exit 0.
fn refresh_answer_counts(code: Option<i32>, answer: &Value) -> bool {
    code == Some(0) || (answer["ok"] == false && answer["step"].is_string())
}

/// Read the refresh script's answer. A refused import gives [`ConnectorError::StepFailed`] with the
/// step and the program's words. An imported copy must be the pinned version.
fn refresh_answer(job: &Path, model: &Path, sha: &str, answer: &Value) -> Result<Value> {
    if answer["ok"] == false {
        return Err(ConnectorError::StepFailed {
            step: answer["step"].as_str().unwrap_or(pdm_agent_core::connector::IMPORT_MODEL_STEP).to_string(),
            error: answer["error"].as_str().unwrap_or("no reason given").to_string(),
        });
    }
    if answer["to_sha256"].as_str() != Some(sha) {
        return Err(failed(format!("CamCraft imported {} again, but its copy is not the pinned version", model.display())));
    }
    Ok(json!({
        "job": job.display().to_string(),
        "model": answer["model"].clone(),
        "refreshed": answer["refreshed"].clone(),
        "from_sha256": answer["from_sha256"].clone(),
        "to_sha256": answer["to_sha256"].clone(),
    }))
}

impl Connector for CamCraftConnector {
    fn info(&self) -> &ConnectorInfo {
        &self.info
    }

    fn operations(&mut self) -> BTreeSet<Operation> {
        let Ok(v) = self.ready() else { return BTreeSet::new() };
        let mut ops: BTreeSet<Operation> =
            [Operation::CamJobStatus, Operation::CamPost, Operation::CamJobFiles, Operation::CamRefreshModel, Operation::OpenDocuments].into_iter().collect();
        if self.settings.template.is_some() {
            ops.insert(Operation::CamBuildJob);
        }
        if self.sheet_template().is_some() {
            ops.insert(Operation::CamSheetFeatures);
            ops.insert(Operation::CamTemplateTools);
            if self.settings.sheet.missing().is_empty() {
                ops.insert(Operation::CamBuildSheetJob);
            }
        }
        if v >= Version::OPENS_FILE_ARGUMENT {
            ops.insert(Operation::Open);
        }
        ops
    }

    fn status(&mut self) -> ConnectorStatus {
        let v = match self.ready() {
            Ok(v) => v,
            Err(e) => return ConnectorStatus::Off(e),
        };
        let mut notes = self.problems.clone();
        if self.settings.template.is_none() {
            notes.push("no `template` in [connector.settings], so jobs can't be built".into());
        }
        let sheet_missing = self.settings.sheet.missing();
        if self.sheet_template().is_some() && !sheet_missing.is_empty() {
            notes.push(format!("sheet jobs can be read but not built until {} are set", sheet_missing.join(", ")));
        }
        if v < Version::OPENS_FILE_ARGUMENT {
            notes.push(format!("CamCraft {v} can't open a job named at start (0.25.0 can)"));
        }
        if notes.is_empty() { ConnectorStatus::Ready } else { ConnectorStatus::Limited(format!("CamCraft {v}: {}", notes.join("; "))) }
    }

    fn open(&mut self, path: &Path, read_only: bool) -> Result<()> {
        if read_only {
            return Err(ConnectorError::Unsupported(Operation::OpenReadOnly, "CamCraft has no read-only open in this build".into()));
        }
        let v = self.ready().map_err(ConnectorError::Off)?;
        if v < Version::OPENS_FILE_ARGUMENT {
            return Err(ConnectorError::Unsupported(Operation::Open, format!("CamCraft {v} can't open a job named at start (0.25.0 can)")));
        }
        let port = free_port().map_err(|e| failed(e.to_string()))?;
        // The window's own log stays out of the agent's output.
        let child = Command::new(&self.programs.ui)
            .arg("--mcp-port")
            .arg(port.to_string())
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| failed(format!("couldn't start {}: {e}", self.programs.ui.display())))?;
        self.windows
            .add(WindowRecord { port, job: path.display().to_string(), pid: child.id(), started: now_secs() })
            .map_err(failed)
    }

    fn open_documents(&mut self) -> Result<Vec<OpenDocument>> {
        Ok(self
            .windows
            .live(READ_TIMEOUT)
            .into_iter()
            .map(|(rec, job)| {
                let path = job.get("document").and_then(Value::as_str).map(PathBuf::from);
                let name = path
                    .as_ref()
                    .and_then(|p| p.file_stem())
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("untitled (port {})", rec.port));
                OpenDocument { name, path, dirty: None, read_only: None, active: false }
            })
            .collect())
    }

    fn call(&mut self, op: Operation, args: &Value) -> Result<Value> {
        match op {
            Operation::CamBuildJob => self.build_job(args),
            Operation::CamJobStatus => self.job_status(args),
            Operation::CamPost => self.post(args),
            Operation::CamSheetFeatures => self.sheet_features(args),
            Operation::CamBuildSheetJob => self.build_sheet_job(args),
            Operation::CamJobFiles => self.read_job_files(args),
            Operation::CamRefreshModel => self.refresh_model(args),
            Operation::CamTemplateTools => self.template_tools(),
            other => Err(unsupported(other)),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use pdm_agent_core::config::AgentConfig;

    fn connector(settings: &str) -> CamCraftConnector {
        let c = AgentConfig::from_toml(&format!(
            "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\ncli = \"C:/no/such/camcraft-cli.exe\"\n[connector.settings]\n{settings}"
        ))
        .unwrap();
        CamCraftConnector::from_config(&c.connectors[0])
    }

    #[test]
    fn settings_are_checked_by_name() {
        let c = connector("template = \"C:/Shop/router.camproj\"\nbuild_seconds = 0\ncolour = \"red\"\nbuild_steps = [{ tool = \"fit_stock\", args = { margin = 2 } }, { args = 1 }]\npinned_version = \"soon\"\n");
        let all = c.problems.join("\n");
        assert!(all.contains("unknown setting `colour`"), "{all}");
        assert!(all.contains("build_seconds"), "{all}");
        assert!(all.contains("build_steps[1]"), "{all}");
        assert!(all.contains("pinned_version"), "{all}");
        assert_eq!(c.settings.template.as_deref(), Some(Path::new("C:/Shop/router.camproj")));
    }

    #[test]
    fn a_missing_camcraft_is_off_and_offers_nothing() {
        let mut c = connector("");
        assert!(matches!(c.status(), ConnectorStatus::Off(why) if why.contains("camcraft-cli")));
        assert!(c.operations().is_empty());
        assert!(matches!(c.call(Operation::CamBuildJob, &json!({"job": "x"})), Err(ConnectorError::Off(_))));
        assert!(matches!(c.call(Operation::Export, &json!({})), Err(ConnectorError::Unsupported(..))));
    }

    #[test]
    fn expect_bounds_is_checked_by_shape() {
        assert_eq!(expect_bounds(&json!({})).unwrap(), None);
        assert_eq!(expect_bounds(&json!({"expect_bounds": null})).unwrap(), None);
        let ok = expect_bounds(&json!({"expect_bounds": {"min": [0, 0, 20], "max": [40, 30, 30], "tolerance_mm": 0.01}})).unwrap();
        assert_eq!(ok, Some(json!({"min": [0.0, 0.0, 20.0], "max": [40.0, 30.0, 30.0], "tolerance_mm": 0.01})));
        let want = "`expect_bounds` must be {min: [x, y, z], max: [x, y, z], tolerance_mm}";
        let refused = |v: Value| expect_bounds(&json!({"expect_bounds": v})).unwrap_err().to_string();
        assert!(refused(json!({"min": [0, 0], "max": [40, 30, 30], "tolerance_mm": 0.01})).contains(want), "two numbers");
        assert!(refused(json!({"min": [0, 0, "0"], "max": [40, 30, 30], "tolerance_mm": 0.01})).contains(want), "a string");
        assert!(refused("a box".into()).contains(want), "a string for the whole box");
        assert!(refused(json!({"min": [0, 0, 0], "max": [40, 30, 30], "tolerance_mm": -0.01})).contains(want), "a negative tolerance");
        assert!(refused(json!({"min": [0, 0, 0], "max": [40, 30, 30]})).contains(want), "no tolerance");
    }

    #[test]
    fn a_refused_refresh_answer_is_a_step_failure() {
        let job = Path::new("C:/Jobs/Plate.camproj");
        let model = Path::new("C:/Jobs/model/Plate.step");
        let answer = json!({"ok": false, "step": "import model", "error": "Error: import: unsupported version", "model": "Plate"});
        let e = refresh_answer(job, model, "ab", &answer);
        assert!(
            matches!(&e, Err(ConnectorError::StepFailed { step, error }) if step.as_str() == pdm_agent_core::connector::IMPORT_MODEL_STEP && error.contains("unsupported version")),
            "{e:?}"
        );
    }

    #[test]
    fn a_refresh_answer_must_hold_the_pinned_version() {
        let job = Path::new("C:/Jobs/Plate.camproj");
        let model = Path::new("C:/Jobs/model/Plate.sc");
        let other = json!({"ok": true, "refreshed": true, "model": "Plate", "from_sha256": "old", "to_sha256": "other"});
        let e = refresh_answer(job, model, "ab", &other).unwrap_err().to_string();
        assert!(e.contains("not the pinned version"), "{e}");
        let same = json!({"ok": true, "refreshed": true, "model": "Plate", "from_sha256": "old", "to_sha256": "ab"});
        let v = refresh_answer(job, model, "ab", &same).unwrap();
        assert_eq!(v["refreshed"], json!(true));
        assert_eq!(v["to_sha256"], json!("ab"));
    }

    #[test]
    fn a_refused_import_counts_with_any_exit_code() {
        let refused = json!({"ok": false, "step": "import model", "error": "Error: import: unsupported version"});
        assert!(refresh_answer_counts(Some(1), &refused));
        assert!(refresh_answer_counts(Some(0), &refused));
        let done = json!({"ok": true, "refreshed": true, "to_sha256": "ab"});
        assert!(refresh_answer_counts(Some(0), &done));
        assert!(!refresh_answer_counts(Some(1), &done), "an import that went through must exit 0");
        assert!(!refresh_answer_counts(Some(1), &json!({"ok": false})), "a refusal must name its step");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod post_guard {
    use super::*;
    use pdm_agent_core::config::AgentConfig;
    use std::net::TcpListener;

    #[test]
    fn a_post_is_refused_while_a_window_started_with_the_job_doesnt_answer() {
        let dir = tempfile::tempdir().unwrap();
        let job = dir.path().join("Plate.camproj");
        std::fs::write(&job, b"{\"version\": 78}").unwrap();
        let state = dir.path().join("state");
        let toml = |p: &Path| p.display().to_string().replace('\\', "/");
        let c = AgentConfig::from_toml(&format!(
            "[[connector]]\nid = \"camcraft\"\nkind = \"camcraft\"\ncli = \"C:/no/such/camcraft-cli.exe\"\n[connector.settings]\nstate_dir = \"{}\"\n",
            toml(&state)
        ))
        .unwrap();
        let mut c = CamCraftConnector::from_config(&c.connectors[0]);
        // A window whose one session is taken: it accepts, and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        Windows::new(state.join("camcraft-windows.json"))
            .add(WindowRecord { port, job: job.display().to_string(), pid: 1, started: 0 })
            .unwrap();
        match c.call(Operation::CamPost, &json!({"job": toml(&job), "out": toml(&dir.path().join("Plate.sbp"))})) {
            Err(ConnectorError::Failed(why)) => assert!(why.contains("didn't answer") && why.contains(&port.to_string()), "{why}"),
            other => panic!("{other:?}"),
        }
        assert!(!dir.path().join("Plate.sbp").exists());
        drop(listener);
    }
}
