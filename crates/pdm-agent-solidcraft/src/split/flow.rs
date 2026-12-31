//! The model split of one SolidCraft design in the PDM.
//!
//! A design with several bodies becomes one DXF item for each part. A part is a group of bodies
//! that are the same flat panel. `solidcraft-cli` measures and flattens each body on a copy of the
//! design that the PDM holds. The flats are straightened, rounded and compared. The DXF of each
//! part goes to the PDM, linked to the design version it came from.
//!
//! The steps call a [`SplitCli`], so a stand-in can take the place of `solidcraft-cli`. No step
//! saves the design.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pdm_agent_core::config::RebuiltBodies;
use pdm_agent_core::fsutil;
use pdm_agent_core::hash;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{BomType, Item, Link, LinkKind, Server, ServerError};
use pdm_agent_core::workspace::{Generated, Workspace};
use serde_json::{Value, json};

use super::dxf::{self, Primitive};
use super::face_rule::{self, ModelFace, UpFace};
use super::geom::Point;
use super::layers;
use super::naming;
use super::part_key::{self, PART_TOLERANCE_MM, PartShape};
use super::straighten;
use crate::rebuilt::{self, Rebuilt};
use crate::stamp;

/// One `solidcraft-cli run` of a list of commands on a design file.
pub trait SplitCli {
    /// Run `commands` (each `{"command": .., "params": ..}`) on the design at `design`. `work` is
    /// an empty folder for this run only: the script, the results and any exported file go there.
    /// Ok: the results, one for each command. Err: why the run failed, in one line.
    fn run(&self, design: &Path, commands: &[Value], work: &Path) -> Result<Vec<Value>, String>;

    /// [`SplitCli::run`], with the `rebuilt_differently` list of the run (SolidCraft 0.77.0 and later).
    /// The default gives no list.
    fn run_rebuilt(&self, design: &Path, commands: &[Value], work: &Path) -> Result<(Vec<Value>, Vec<String>), String> {
        self.run(design, commands, work).map(|results| (results, Vec::new()))
    }

    /// What the split does with a design that `solidcraft-cli` rebuilt differently. The default warns.
    fn rebuilt_bodies(&self) -> RebuiltBodies {
        RebuiltBodies::Warn
    }
}

/// The installed `solidcraft-cli`.
pub struct InstalledCli {
    pub program: PathBuf,
    /// The longest one run may take.
    pub limit: Duration,
    /// What the split does with a design that the CLI rebuilt differently (the connector setting).
    pub rebuilt_bodies: RebuiltBodies,
}

impl InstalledCli {
    /// `program` with a limit of 600 s for each run and the `warn` setting.
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            limit: Duration::from_secs(600),
            rebuilt_bodies: RebuiltBodies::Warn,
        }
    }

    /// The same CLI with the connector's `rebuilt_bodies` setting.
    pub fn with_rebuilt_bodies(mut self, rebuilt_bodies: RebuiltBodies) -> Self {
        self.rebuilt_bodies = rebuilt_bodies;
        self
    }
}

impl SplitCli for InstalledCli {
    fn run(&self, design: &Path, commands: &[Value], work: &Path) -> Result<Vec<Value>, String> {
        self.run_rebuilt(design, commands, work).map(|(results, _)| results)
    }

    fn run_rebuilt(&self, design: &Path, commands: &[Value], work: &Path) -> Result<(Vec<Value>, Vec<String>), String> {
        let script = work.join("script.json");
        std::fs::write(&script, json!({ "commands": commands }).to_string())
            .map_err(|e| format!("couldn't write {}: {e}", script.display()))?;
        let results_path = work.join("results.json");
        let mut cmd = std::process::Command::new(&self.program);
        cmd.arg("run")
            .arg(&script)
            .arg("--in")
            .arg(design)
            .arg("--results")
            .arg("--timings")
            .arg("--json-out")
            .arg(&results_path)
            .arg("--quiet");
        let (code, stderr, timed_out) = stamp::run_limited(cmd, self.limit)
            .map_err(|e| format!("couldn't start {}: {e}", self.program.display()))?;
        if timed_out {
            return Err(format!("solidcraft-cli took longer than {} s", self.limit.as_secs()));
        }
        let parsed = std::fs::read_to_string(&results_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        let Some(results) = parsed else {
            return Err(match code {
                Some(code) => format!("solidcraft-cli stopped with exit code {code}: {stderr}"),
                None => format!("solidcraft-cli stopped with no exit code: {stderr}"),
            });
        };
        if let Some(error) = results.get("error") {
            return Err(error_text(error));
        }
        let rebuilt = rebuilt::listed(&results);
        let list = results
            .get("results")
            .and_then(Value::as_array)
            .or_else(|| results.as_array())
            .cloned()
            .ok_or_else(|| "solidcraft-cli gave no results".to_string())?;
        Ok((list, rebuilt))
    }

    fn rebuilt_bodies(&self) -> RebuiltBodies {
        self.rebuilt_bodies
    }
}

/// The text of an error value: the value itself when it is a string, else its `message` or
/// `error` string, else the value as JSON text.
fn error_text(error: &Value) -> String {
    if let Some(text) = error.as_str() {
        return text.to_string();
    }
    for key in ["message", "error"] {
        if let Some(text) = error.get(key).and_then(Value::as_str) {
            return text.to_string();
        }
    }
    error.to_string()
}

/// The split of one design, as it was made. Field names are snake_case in JSON.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SplitReport {
    /// The design's project path.
    pub design: String,
    pub design_item: String,
    /// The design version that the split read (its number).
    pub design_version: u32,
    /// "same", "differs" or "missing": the working copy against that version.
    pub working_copy: String,
    pub bodies: Vec<BodyReport>,
    pub parts: Vec<PartReport>,
    /// Project paths of part items under this design's parts folder that this split did not make.
    /// They stay in the PDM.
    pub gone: Vec<String>,
    /// What solidcraft-cli said it rebuilt with another shape than the bodies saved in the design: its texts.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rebuilt_differently: Vec<String>,
    /// The note of what the split did with that design, and what to do.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuilt_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BodyReport {
    pub name: String,
    /// Rounded to 0.01 mm. None when the CLI gave none.
    pub thickness_mm: Option<f64>,
    /// "part" or "refused".
    pub state: String,
    /// Why the body is refused.
    pub reason: Option<String>,
    /// The name of the part this body is in.
    pub part: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PartReport {
    pub name: String,
    /// The part's project path.
    pub path: String,
    pub count: usize,
    /// Rounded to 0.01 mm.
    pub thickness_mm: f64,
    /// Width and height of the straightened outline in mm, rounded to 0.01, longer side first.
    pub size_mm: [f64; 2],
    pub bodies: Vec<String>,
    /// The part's item id. None when the part failed before the item was made.
    pub item: Option<String>,
    /// The number of the part item's newest version.
    pub version: Option<u32>,
    /// "added", "new_version", "unchanged" or "failed".
    pub state: String,
    /// Why the part failed, or a note (for example, that the properties were not set).
    pub reason: Option<String>,
    /// The name of the part that this part is the mirror image of.
    pub mirror_of: Option<String>,
}

/// Why the split did not run.
#[derive(Debug)]
pub enum SplitError {
    /// The design is not in the PDM: check it in first.
    NotInPdm(String),
    /// The server refused or failed.
    Server(ServerError),
    /// A local file could not be read or written.
    Io(std::io::Error),
    /// The run that lists the bodies failed.
    Cli(String),
    /// The downloaded version does not match its SHA-256.
    BadDownload(String),
    /// The design has a changed body and the connector setting is `refuse`. The whole note.
    Rebuilt(String),
}

impl fmt::Display for SplitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SplitError::NotInPdm(p) => write!(f, "{p} is not in the PDM. Check the design in first, then split it."),
            SplitError::Server(e) => write!(f, "{e}"),
            SplitError::Io(e) => write!(f, "{e}"),
            SplitError::Cli(e) => write!(f, "solidcraft-cli could not list the bodies: {e}"),
            SplitError::BadDownload(p) => write!(f, "the PDM copy of {p} does not match its SHA-256. Nothing was split."),
            SplitError::Rebuilt(note) => write!(f, "{note}"),
        }
    }
}

impl std::error::Error for SplitError {}

impl From<ServerError> for SplitError {
    fn from(e: ServerError) -> Self {
        SplitError::Server(e)
    }
}

impl From<std::io::Error> for SplitError {
    fn from(e: std::io::Error) -> Self {
        SplitError::Io(e)
    }
}

/// One flattened body: its thickness and its router primitives, and its shape for comparing.
struct Flat {
    thickness: f64,
    prims: Vec<Primitive>,
    shape: PartShape,
}

/// One body of the design, with its flat or the reason it is refused.
struct Body {
    name: String,
    thickness: Option<f64>,
    flat: Option<Flat>,
    refusal: Option<String>,
}

/// The pin folder and the work folder of one split, for the CLI runs.
struct Run<'a> {
    cli: &'a dyn SplitCli,
    design: &'a Path,
    work: &'a Path,
}

impl Run<'_> {
    /// Run `commands` in a new folder named `folder` under the work folder.
    fn exec(&self, folder: &str, commands: &[Value]) -> Result<Vec<Value>, String> {
        self.exec_rebuilt(folder, commands).map(|(results, _)| results)
    }

    /// [`Run::exec`], with the list of what the CLI rebuilt differently in this run.
    fn exec_rebuilt(&self, folder: &str, commands: &[Value]) -> Result<(Vec<Value>, Vec<String>), String> {
        let dir = self.work.join(folder);
        std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make {}: {e}", dir.display()))?;
        self.cli.run_rebuilt(self.design, commands, &dir)
    }
}

/// Split the design at `design` into one DXF item for each part. Each part links to the design
/// version that the split read. The working copy is only compared, never changed.
pub fn split_design(ws: &mut Workspace<'_>, design: &ProjectPath, cli: &dyn SplitCli) -> Result<SplitReport, SplitError> {
    let item = ws
        .server()
        .find(design)?
        .ok_or_else(|| SplitError::NotInPdm(design.to_string()))?;
    let bytes = ws.server().download(&item.current.id)?;
    if hash::sha256_bytes(&bytes) != item.current.sha256 {
        return Err(SplitError::BadDownload(design.to_string()));
    }
    let split_dir = ws.root().join(".pdm-agent").join("split");
    let pin = split_dir.join("pin").join(design.file_name());
    fsutil::replace_file(&pin, &bytes, true)?;

    let local = ws.local_path(design);
    let working_copy = if !local.is_file() {
        "missing"
    } else if hash::sha256_file(&local)?.0 == item.current.sha256 {
        "same"
    } else {
        "differs"
    };

    let work = split_dir.join("work");
    match std::fs::remove_dir_all(&work) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    std::fs::create_dir_all(&work)?;
    let run = Run {
        cli,
        design: pin.as_path(),
        work: work.as_path(),
    };
    let result = split_with_work(ws, design, &item, &run, working_copy);
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn split_with_work(
    ws: &mut Workspace<'_>,
    design: &ProjectPath,
    item: &Item,
    run: &Run<'_>,
    working_copy: &str,
) -> Result<SplitReport, SplitError> {
    let (listed, rebuilt_lines) = run
        .exec_rebuilt(
            "list",
            &[json!({"command": "inspect.measure", "params": {"names_only": true}})],
        )
        .map_err(SplitError::Cli)?;
    let bodies_list = listed
        .first()
        .and_then(|r| r.get("bodies"))
        .and_then(Value::as_array)
        .ok_or_else(|| SplitError::Cli("it gave no body list".to_string()))?;
    let names: Vec<String> = bodies_list.iter().filter_map(body_name).collect();

    let sketches = std::fs::read(run.design).map(|b| rebuilt::sketch_names(&b)).unwrap_or_default();
    let rebuilt = Rebuilt::sort(rebuilt_lines, &sketches);
    let name = format!("{} version {}", design.as_str(), item.current.number);
    if rebuilt.changes_bodies() && run.cli.rebuilt_bodies() == RebuiltBodies::Refuse {
        return Err(SplitError::Rebuilt(rebuilt.note(
            &name,
            "The connector setting rebuilt_bodies is \"refuse\", so the split made no parts.",
            crate::rebuilt::WHAT_TO_DO,
        )));
    }
    let (rebuilt_differently, rebuilt_note) = if rebuilt.is_empty() {
        (Vec::new(), None)
    } else {
        let did = if rebuilt.changes_bodies() {
            "The split used the rebuilt bodies."
        } else {
            "No body changed, so the split went on."
        };
        (rebuilt.lines.clone(), Some(rebuilt.note(&name, did, crate::rebuilt::WHAT_TO_DO)))
    };

    let mut bodies: Vec<Body> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let duplicate = names.iter().filter(|n| *n == name).count() > 1;
        let (thickness, outcome) = if duplicate {
            (None, Err("two or more bodies have this name".to_string()))
        } else {
            flatten_body(run, index + 1, name)
        };
        let (flat, refusal) = match outcome {
            Ok(flat) => (Some(flat), None),
            Err(reason) => (None, Some(reason)),
        };
        bodies.push(Body {
            name: name.clone(),
            thickness,
            flat,
            refusal,
        });
    }

    // Group the bodies that have a flat. `shapes` and `flat_bodies` line up by position.
    let flat_bodies: Vec<usize> = (0..bodies.len()).filter(|&k| bodies[k].flat.is_some()).collect();
    let shapes: Vec<PartShape> = flat_bodies
        .iter()
        .filter_map(|&k| bodies[k].flat.as_ref().map(|flat| flat.shape.clone()))
        .collect();
    let shape_groups: Vec<Vec<usize>> = part_key::group_parts(&shapes, PART_TOLERANCE_MM);
    let group_bodies: Vec<Vec<usize>> = shape_groups
        .iter()
        .map(|group| group.iter().map(|&s| flat_bodies[s]).collect())
        .collect();
    let body_names: Vec<Vec<String>> = group_bodies
        .iter()
        .map(|group| group.iter().map(|&k| bodies[k].name.clone()).collect())
        .collect();
    let part_names = naming::group_names(&body_names);
    let mirror_of: Vec<Option<String>> = (0..shape_groups.len())
        .map(|j| {
            (0..j)
                .find(|&k| {
                    part_key::mirror_pair(&shapes[shape_groups[k][0]], &shapes[shape_groups[j][0]], PART_TOLERANCE_MM)
                })
                .map(|k| part_names[k].clone())
        })
        .collect();

    let mut group_of: Vec<Option<usize>> = vec![None; bodies.len()];
    for (j, group) in group_bodies.iter().enumerate() {
        for &k in group {
            group_of[k] = Some(j);
        }
    }

    let project = design.as_str().split('/').next().unwrap_or("");
    let stem = design.stem();
    let mut parts: Vec<PartReport> = Vec::new();
    for (j, group) in group_bodies.iter().enumerate() {
        let name = part_names[j].clone();
        let path_text = format!("{project}/Parts/{stem}/{name}.dxf");
        let Some(flat) = group.first().and_then(|&k| bodies[k].flat.as_ref()) else {
            parts.push(PartReport {
                name,
                path: path_text,
                count: group.len(),
                thickness_mm: 0.0,
                size_mm: [0.0, 0.0],
                bodies: Vec::new(),
                item: None,
                version: None,
                state: "failed".to_string(),
                reason: Some("the part has no flat body".to_string()),
                mirror_of: mirror_of[j].clone(),
            });
            continue;
        };
        let mut report = PartReport {
            name: name.clone(),
            path: path_text.clone(),
            count: group.len(),
            thickness_mm: round2(flat.thickness),
            size_mm: size_mm(&flat.prims),
            bodies: group.iter().map(|&k| bodies[k].name.clone()).collect(),
            item: None,
            version: None,
            state: "failed".to_string(),
            reason: None,
            mirror_of: mirror_of[j].clone(),
        };
        let path = match ProjectPath::new(&path_text) {
            Ok(path) => path,
            Err(reason) => {
                report.reason = Some(reason);
                parts.push(report);
                continue;
            }
        };
        let bytes = dxf::write(&flat.prims, None, "STOCK").into_bytes();
        let links = [Link {
            item: item.id.clone(),
            version: item.current.id.clone(),
            kind: LinkKind::Model,
            bom_type: BomType::Normal,
        }];
        match ws.put_generated(&path, &bytes, &links) {
            Err(e) => report.reason = Some(e.to_string()),
            Ok(generated) => {
                let (item_id, number, state) = match generated {
                    Generated::Added(part) => (part.id, part.current.number, "added"),
                    Generated::NewVersion(version) => (version.item, version.number, "new_version"),
                    Generated::Unchanged(version) => (version.item, version.number, "unchanged"),
                };
                report.item = Some(item_id.clone());
                report.version = Some(number);
                report.state = state.to_string();
                let wanted: Vec<(&str, Value)> = vec![
                    ("split.thickness_mm", json!(round2(flat.thickness))),
                    ("split.count", json!(group.len())),
                    ("split.source_path", json!(design.as_str())),
                    ("split.source_version", json!(item.current.number)),
                    ("split.bodies", json!(report.bodies)),
                    ("split.part_key", json!(hash::sha256_bytes(&bytes))),
                    ("split.mirror_of", json!(mirror_of[j].clone().unwrap_or_default())),
                ];
                if let Err(e) = set_missing(ws.server(), &item_id, &wanted) {
                    report.reason = Some(format!("the properties were not set: {e}"));
                }
            }
        }
        parts.push(report);
    }

    let part_paths: Vec<String> = parts.iter().map(|p| p.path.clone()).collect();
    let prefix = format!("{project}/Parts/{stem}/");
    let mut gone: Vec<String> = ws
        .server()
        .items()?
        .into_iter()
        .map(|i| i.path.as_str().to_string())
        .filter(|p| {
            p.strip_prefix(prefix.as_str())
                .is_some_and(|rest| !rest.contains('/') && rest.to_ascii_lowercase().ends_with(".dxf"))
        })
        .filter(|p| !part_paths.contains(p))
        .collect();
    gone.sort();

    let body_reports: Vec<BodyReport> = bodies
        .iter()
        .enumerate()
        .map(|(k, body)| match group_of[k] {
            Some(j) => BodyReport {
                name: body.name.clone(),
                thickness_mm: body.thickness.map(round2),
                state: "part".to_string(),
                reason: None,
                part: Some(part_names[j].clone()),
            },
            None => BodyReport {
                name: body.name.clone(),
                thickness_mm: body.thickness.map(round2),
                state: "refused".to_string(),
                reason: body.refusal.clone(),
                part: None,
            },
        })
        .collect();

    Ok(SplitReport {
        design: design.to_string(),
        design_item: item.id.clone(),
        design_version: item.current.number,
        working_copy: working_copy.to_string(),
        bodies: body_reports,
        parts,
        gone,
        rebuilt_differently,
        rebuilt_note,
    })
}

/// The name of one body in the CLI's list: a string, or an object with a string `name`.
fn body_name(entry: &Value) -> Option<String> {
    entry
        .as_str()
        .or_else(|| entry.get("name").and_then(Value::as_str))
        .map(str::to_string)
}

/// The flat of body `i` (1-based), or the reason it is refused. The thickness is the body's, when
/// the CLI gave one.
fn flatten_body(run: &Run<'_>, i: usize, name: &str) -> (Option<f64>, Result<Flat, String>) {
    let measured = match run.exec(
        &format!("b{i}-measure"),
        &[
            json!({"command": "sheet.measure_body", "params": {"body": name}}),
            json!({"command": "model.faces", "params": {"body": name}}),
        ],
    ) {
        Ok(results) => results,
        Err(reason) => return (None, Err(reason)),
    };
    let Some(thickness) = measured
        .first()
        .and_then(|r| r.get("thickness_mm"))
        .and_then(Value::as_f64)
    else {
        return (None, Err("solidcraft-cli gave no thickness".to_string()));
    };
    let faces_value = measured
        .get(1)
        .and_then(|r| r.get("faces"))
        .cloned()
        .unwrap_or(Value::Null);
    let faces: Vec<ModelFace> = match serde_json::from_value(faces_value) {
        Ok(faces) => faces,
        Err(_) => return (Some(thickness), Err("solidcraft-cli gave no face list".to_string())),
    };
    (Some(thickness), flatten_face(run, i, name, thickness, &faces))
}

/// Flatten body `i` with the up face that the faces give, then make its router flat.
fn flatten_face(run: &Run<'_>, i: usize, name: &str, thickness: f64, faces: &[ModelFace]) -> Result<Flat, String> {
    let face = match face_rule::up_face(faces, thickness) {
        UpFace::NotAPanel => return Err("not a flat panel: no two opposite faces are the thickness apart".to_string()),
        UpFace::BothSides => return Err("pockets open from both faces: it needs two setups".to_string()),
        UpFace::Default => None,
        UpFace::Face(face) => Some(face),
    };
    let folder = format!("b{i}-flat");
    let flat_path = run.work.join(&folder).join("flat.dxf");
    let mut params = json!({"body": name, "new_rule": format!("split {i}")});
    if let Some(face) = &face {
        params["face"] = json!(face);
    }
    let commands = [
        json!({"command": "sheet.recognize", "params": params}),
        json!({"command": "sheet.flat_pattern", "params": {"body": name}}),
        json!({"command": "sheet.export_dxf", "params": {
            "body": name,
            "path": flat_path.to_string_lossy().into_owned(),
            "curves": "arcs",
        }}),
    ];
    run.exec(&folder, &commands)?;
    let text = std::fs::read_to_string(&flat_path).map_err(|e| format!("couldn't read the flat pattern: {e}"))?;
    let parsed = dxf::parse(&text).map_err(|e| e.to_string())?;
    let prims = dxf::to_mm(&parsed, "unknown", "mm");
    if prims.is_empty() {
        return Err("the flat pattern is empty".to_string());
    }
    let router = layers::to_router_layers(&prims)?;
    let flat = quantize(&straighten::straighten(&router));
    let shape = part_key::part_shape(&flat, thickness);
    Ok(Flat {
        thickness,
        prims: flat,
        shape,
    })
}

/// Set each property whose value is missing or different. A rerun of the same design version
/// sends nothing.
fn set_missing(server: &dyn Server, item: &str, wanted: &[(&str, Value)]) -> Result<(), ServerError> {
    let have = server.properties(item)?;
    for (key, value) in wanted {
        if have.get(*key) != Some(value) {
            server.set_property(item, key, value)?;
        }
    }
    Ok(())
}

/// The width and height of the outline, rounded to 0.01 mm, longer side first. `[0.0, 0.0]` when
/// there is nothing to measure.
fn size_mm(prims: &[Primitive]) -> [f64; 2] {
    match straighten::outline_size(prims) {
        Some((w, h)) => {
            let (long, short) = if w >= h { (w, h) } else { (h, w) };
            [round2(long), round2(short)]
        }
        None => [0.0, 0.0],
    }
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Steps per mm (0.0001 mm), per degree (0.0001 degree) and per bulge unit (0.000001).
const MM_STEPS: f64 = 10_000.0;
const DEGREE_STEPS: f64 = 10_000.0;
const BULGE_STEPS: f64 = 1_000_000.0;

/// Round `value` to `steps` parts per unit. A zero result is `0.0`, never `-0.0`.
fn tidy(value: f64, steps: f64) -> f64 {
    let rounded = (value * steps).round() / steps;
    if rounded == 0.0 { 0.0 } else { rounded }
}

fn tidy_point(p: Point) -> Point {
    Point::new(tidy(p.x, MM_STEPS), tidy(p.y, MM_STEPS))
}

/// An arc angle, rounded and then put in `[0, 360)`.
fn tidy_angle(deg: f64) -> f64 {
    let turned = tidy(tidy(deg, DEGREE_STEPS).rem_euclid(360.0), DEGREE_STEPS);
    if turned >= 360.0 { 0.0 } else { turned }
}

/// The same primitives with each number rounded: positions, radii and text heights to 0.0001 mm,
/// arc angles to 0.0001 degree in `[0, 360)`, and bulges to 0.000001. Layers, order, kinds, text
/// and the `closed` flag stay as they are. The same part then gives the same DXF bytes on every run.
pub fn quantize(prims: &[Primitive]) -> Vec<Primitive> {
    prims.iter().map(quantize_one).collect()
}

fn quantize_one(prim: &Primitive) -> Primitive {
    match prim {
        Primitive::Line { layer, start, end } => Primitive::Line {
            layer: layer.clone(),
            start: tidy_point(*start),
            end: tidy_point(*end),
        },
        Primitive::Circle { layer, center, radius } => Primitive::Circle {
            layer: layer.clone(),
            center: tidy_point(*center),
            radius: tidy(*radius, MM_STEPS),
        },
        Primitive::Arc {
            layer,
            center,
            radius,
            start_deg,
            end_deg,
        } => Primitive::Arc {
            layer: layer.clone(),
            center: tidy_point(*center),
            radius: tidy(*radius, MM_STEPS),
            start_deg: tidy_angle(*start_deg),
            end_deg: tidy_angle(*end_deg),
        },
        Primitive::Polyline {
            layer,
            points,
            bulges,
            closed,
        } => Primitive::Polyline {
            layer: layer.clone(),
            points: points.iter().map(|q| tidy_point(*q)).collect(),
            bulges: bulges.iter().map(|b| b.map(|v| tidy(v, BULGE_STEPS))).collect(),
            closed: *closed,
        },
        Primitive::Point { layer, pos } => Primitive::Point {
            layer: layer.clone(),
            pos: tidy_point(*pos),
        },
        Primitive::Text {
            layer,
            pos,
            height,
            content,
        } => Primitive::Text {
            layer: layer.clone(),
            pos: tidy_point(*pos),
            height: tidy(*height, MM_STEPS),
            content: content.clone(),
        },
    }
}
