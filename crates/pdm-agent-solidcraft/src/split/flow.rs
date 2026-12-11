//! The model split of one SolidCraft design in the PDM.
//!
//! A design with several bodies becomes one DXF item for each part. A part is a group of bodies
//! that are the same flat panel. `solidcraft-cli` measures and flattens each body on a copy of the
//! design that the PDM holds. The flats are straightened, rounded and compared. The DXF of each
//! part goes to the PDM, linked to the design version it came from.
//!
//! The steps call a [`SplitCli`], so a stand-in can take the place of `solidcraft-cli`. No step
//! saves the design.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pdm_agent_core::fsutil;
use pdm_agent_core::hash;
use pdm_agent_core::paths::ProjectPath;
use pdm_agent_core::server::{Item, Link, Server, ServerError};
use pdm_agent_core::workspace::{Generated, Workspace};
use serde_json::{Value, json};

use super::components::{self, BomRow, Component, Metadata};
use super::dxf::{self, Primitive};
use super::face_rule::{self, ModelFace, UpFace};
use super::geom::Point;
use super::layers;
use super::naming;
use super::part_key::{self, PART_TOLERANCE_MM, PartShape};
use super::straighten;
use crate::stamp;

/// One `solidcraft-cli run` of a list of commands on a design file.
pub trait SplitCli {
    /// Run `commands` (each `{"command": .., "params": ..}`) on the design at `design`. `work` is
    /// an empty folder for this run only: the script, the results and any exported file go there.
    /// Ok: the results, one for each command. Err: why the run failed, in one line.
    fn run(&self, design: &Path, commands: &[Value], work: &Path) -> Result<Vec<Value>, String>;
}

/// The installed `solidcraft-cli`.
pub struct InstalledCli {
    pub program: PathBuf,
    /// The longest one run may take.
    pub limit: Duration,
}

impl InstalledCli {
    /// `program` with a limit of 600 s for each run.
    pub fn new(program: PathBuf) -> Self {
        Self {
            program,
            limit: Duration::from_secs(600),
        }
    }
}

impl SplitCli for InstalledCli {
    fn run(&self, design: &Path, commands: &[Value], work: &Path) -> Result<Vec<Value>, String> {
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
        results
            .get("results")
            .and_then(Value::as_array)
            .or_else(|| results.as_array())
            .cloned()
            .ok_or_else(|| "solidcraft-cli gave no results".to_string())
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
    /// Why the component data could not be read. Always None: a failed component run stops the
    /// split before it writes anything.
    pub components_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct BodyReport {
    pub name: String,
    /// Rounded to 0.01 mm. None when the CLI gave none.
    pub thickness_mm: Option<f64>,
    /// "part", "refused" or "skipped".
    pub state: String,
    /// Why the body is refused.
    pub reason: Option<String>,
    /// The name of the part this body is in.
    pub part: Option<String>,
    /// The body definition: the name that the sheet commands take.
    pub definition: String,
    /// The owner component's name. None for a root body.
    pub component: Option<String>,
    /// The material of the definition.
    pub material: String,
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
    /// The part number, or None when no component of the part has one.
    pub part_number: Option<String>,
    /// The material of the part. Empty when no material was read.
    pub material: String,
    /// The owner component names of the part, sorted, without repeats.
    pub components: Vec<String>,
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
    /// The component runs ("parts" or "meta") failed. Nothing was written.
    Components(String),
}

impl fmt::Display for SplitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SplitError::NotInPdm(p) => write!(f, "{p} is not in the PDM. Check the design in first, then split it."),
            SplitError::Server(e) => write!(f, "{e}"),
            SplitError::Io(e) => write!(f, "{e}"),
            SplitError::Cli(e) => write!(f, "solidcraft-cli could not list the bodies: {e}"),
            SplitError::BadDownload(p) => write!(f, "the PDM copy of {p} does not match its SHA-256. Nothing was split."),
            SplitError::Components(reason) => {
                write!(f, "the design's components could not be read: {reason}. Nothing was written.")
            }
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

/// The pin folder and the work folder of one split, for the CLI runs.
struct Run<'a> {
    cli: &'a dyn SplitCli,
    design: &'a Path,
    work: &'a Path,
}

impl Run<'_> {
    /// Run `commands` in a new folder named `folder` under the work folder.
    fn exec(&self, folder: &str, commands: &[Value]) -> Result<Vec<Value>, String> {
        let dir = self.work.join(folder);
        std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make {}: {e}", dir.display()))?;
        self.cli.run(self.design, commands, &dir)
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

/// The text of a report for a body whose name is shared by another body.
const DUPLICATE: &str = "two or more bodies have this name";

/// The note for a part whose count is a length.
const LENGTH_NOTE: &str = "bom_quantity is a length and is not used";

/// The note for a part whose count differs from its counted bodies.
const COUNT_NOTE: &str = "the count comes from the bill of materials";

/// The component data of one design, as the runs gave it. Empty when a run failed.
#[derive(Default)]
struct ComponentData {
    components: Vec<Component>,
    metadata: HashMap<i64, Metadata>,
    rows: Vec<BomRow>,
    /// The material of each body, by name, from `inspect.measure {}`.
    materials: HashMap<String, String>,
}

/// One body definition: the bare name that the sheet commands take, with its owner and facts.
struct Definition {
    name: String,
    /// The non-root component that holds the definition. None for a root body.
    owner: Option<i64>,
    /// Why the owner is left out, if it is.
    left_out: Option<&'static str>,
    part_number: Option<String>,
    /// The owner's static material, else the body's material.
    material: String,
    /// The world bodies with this definition, placed copies included.
    world: usize,
    /// The placed copies that are left out by their path.
    skipped: usize,
    thickness: Option<f64>,
    flat: Option<Flat>,
    refusal: Option<String>,
}

/// The definitions that are one part: they share a part number and a material, and their shapes
/// match.
struct Group {
    /// The part number, or "" for none.
    part_number: String,
    material: String,
    /// Indices into the definitions, in order.
    defs: Vec<usize>,
}

/// What a body of the design gets in the split.
enum Outcome {
    /// The body is counted in its part.
    Part,
    /// The body is refused, with the reason.
    Refused(String),
    /// The body is left out, with the reason. `placed` is true when the body keeps the part of its
    /// definition (a placed copy, or a bare body whose path is left out).
    Skipped { reason: &'static str, placed: bool },
}

/// One body of the design, with its definition and its outcome.
struct BodyFact {
    name: String,
    /// The index of its definition.
    def: usize,
    outcome: Outcome,
    thickness: Option<f64>,
}

/// Run `component.list`, `component.metadata` and `assembly.bom` (run "parts" and run "meta"),
/// with the materials of the bodies. Any failure gives its reason.
fn read_components(run: &Run<'_>) -> Result<ComponentData, String> {
    let parts = run.exec(
        "parts",
        &[
            json!({"command": "inspect.measure", "params": {}}),
            json!({"command": "component.list", "params": {}}),
            json!({"command": "assembly.bom", "params": {"group_by": ["definition"]}}),
        ],
    )?;
    let materials = components::parse_materials(answer_at(&parts, 0)?);
    let components = components::parse_components(answer_at(&parts, 1)?)?;
    let rows = components::parse_bom(answer_at(&parts, 2)?)?;
    let ids: Vec<i64> = components
        .iter()
        .map(|c| c.id)
        .filter(|&id| id != components::ROOT)
        .collect();
    let mut metadata = HashMap::new();
    if !ids.is_empty() {
        let commands: Vec<Value> = ids
            .iter()
            .map(|id| json!({"command": "component.metadata", "params": {"component": id}}))
            .collect();
        for answer in run.exec("meta", &commands)? {
            let (id, data) = components::parse_metadata(&answer)?;
            metadata.insert(id, data);
        }
    }
    Ok(ComponentData {
        components,
        metadata,
        rows,
        materials,
    })
}

/// The answer at `index` of a run.
fn answer_at(answers: &[Value], index: usize) -> Result<&Value, String> {
    answers
        .get(index)
        .ok_or_else(|| "the answer had too few results".to_string())
}

/// One definition for each distinct body definition, in the order of the body list, with its
/// owner, its left-out reason, its part number and its material.
fn definitions(world: &[(String, String)], data: &ComponentData) -> Vec<Definition> {
    let mut defs: Vec<Definition> = Vec::new();
    for (_, def_name) in world {
        if defs.iter().any(|d| &d.name == def_name) {
            continue;
        }
        defs.push(definition(def_name, data));
    }
    for (_, def_name) in world {
        if let Some(def) = defs.iter_mut().find(|d| &d.name == def_name) {
            def.world += 1;
        }
    }
    defs
}

fn definition(name: &str, data: &ComponentData) -> Definition {
    let owner = components::owner_of(name, &data.components);
    let meta = owner.and_then(|c| data.metadata.get(&c));
    Definition {
        name: name.to_string(),
        owner,
        left_out: owner.and_then(|c| left_out_of(c, data)),
        part_number: meta.and_then(|m| m.part_number.clone()),
        material: meta
            .and_then(|m| m.material.clone())
            .or_else(|| data.materials.get(name).cloned())
            .unwrap_or_default(),
        world: 0,
        skipped: 0,
        thickness: None,
        flat: None,
        refusal: None,
    }
}

/// Why the owner `id` gives no cut part. A component left out by its own type or a parent's
/// type gives its reason. A component with bill of materials rows and a cut count of 0 (every
/// placement purchased or reference) gives "purchased placement" (rule 16a).
fn left_out_of(id: i64, data: &ComponentData) -> Option<&'static str> {
    if let Some(reason) = components::left_out_reason(id, &data.components, &data.metadata) {
        return Some(reason);
    }
    let rows = components::rows_of(id, &data.rows);
    if !rows.is_empty() && components::cut_count(&rows).0 == 0 {
        return Some("purchased placement");
    }
    None
}

/// Flatten each definition once, with its bare name. A left-out definition is not flattened. A
/// name that two bodies share is refused.
fn flatten_definitions(run: &Run<'_>, world: &[(String, String)], defs: &mut [Definition]) {
    for (index, def) in defs.iter_mut().enumerate() {
        if def.left_out.is_some() {
            continue;
        }
        let shared = world.iter().filter(|(name, _)| *name == def.name).count() > 1;
        if shared {
            def.refusal = Some(DUPLICATE.to_string());
            continue;
        }
        let (thickness, outcome) = flatten_body(run, index + 1, &def.name);
        def.thickness = thickness;
        match outcome {
            Ok(flat) => def.flat = Some(flat),
            Err(reason) => def.refusal = Some(reason),
        }
    }
}

/// The reason a body is left out by its occurrence path (rule 9). A placed copy takes its path
/// from its name. A bare body takes the first occurrences on its owner chain.
fn body_path_reason(name: &str, def_name: &str, owner: Option<i64>, comps: &[Component]) -> Option<&'static str> {
    let chain = owner.map(|o| components::owner_chain(o, comps)).unwrap_or_default();
    let path = if name == def_name {
        components::bare_path(&chain)
    } else {
        components::occurrence_path(name, def_name)
    };
    components::placement_left_out(&path, &chain)
}

/// A definition whose every body is left out by its path gets the reason of its first body. It is
/// then not flattened, and it makes no part.
fn mark_fully_skipped(world: &[(String, String)], defs: &mut [Definition], comps: &[Component]) {
    for def in defs.iter_mut() {
        if def.left_out.is_some() {
            continue;
        }
        let reasons: Vec<Option<&'static str>> = world
            .iter()
            .filter(|(_, d)| *d == def.name)
            .map(|(name, _)| body_path_reason(name, &def.name, def.owner, comps))
            .collect();
        if let (Some(Some(first)), true) = (reasons.first().copied(), reasons.iter().all(Option::is_some)) {
            def.left_out = Some(first);
        }
    }
}

/// The outcome of each body of the list, in list order. A placed copy whose path has a purchased
/// or reference occurrence is skipped, and counted as skipped in its definition.
fn body_facts(world: &[(String, String)], defs: &mut [Definition], comps: &[Component]) -> Vec<BodyFact> {
    let mut facts = Vec::new();
    for (name, def_name) in world {
        let Some(d) = defs.iter().position(|def| &def.name == def_name) else {
            continue;
        };
        let shared = world.iter().filter(|(n, _)| n == name).count() > 1;
        let Some(def) = defs.get_mut(d) else {
            continue;
        };
        let placed = name != def_name;
        let (outcome, thickness) = if shared {
            (Outcome::Refused(DUPLICATE.to_string()), None)
        } else if let Some(reason) = def.left_out {
            (Outcome::Skipped { reason, placed }, None)
        } else if let Some(reason) = def.refusal.clone() {
            (Outcome::Refused(reason), def.thickness)
        } else if let Some(reason) = body_path_reason(name, def_name, def.owner, comps) {
            def.skipped += 1;
            (Outcome::Skipped { reason, placed: true }, def.thickness)
        } else {
            (Outcome::Part, def.thickness)
        };
        facts.push(BodyFact {
            name: name.clone(),
            def: d,
            outcome,
            thickness,
        });
    }
    facts
}

/// The groups of the definitions that have a flat. Definitions are first split by part number
/// and material (both must match), then the shapes are grouped inside each split, as before.
fn make_groups(defs: &[Definition]) -> Vec<Group> {
    let mut buckets: Vec<(String, String, Vec<usize>)> = Vec::new();
    for (d, def) in defs.iter().enumerate() {
        if def.flat.is_none() {
            continue;
        }
        let number = def.part_number.clone().unwrap_or_default();
        match buckets
            .iter_mut()
            .find(|(n, m, _)| *n == number && *m == def.material)
        {
            Some((_, _, members)) => members.push(d),
            None => buckets.push((number, def.material.clone(), vec![d])),
        }
    }
    let mut groups = Vec::new();
    for (number, material, members) in buckets {
        let shapes: Vec<PartShape> = members
            .iter()
            .filter_map(|&d| defs.get(d)?.flat.as_ref().map(|flat| flat.shape.clone()))
            .collect();
        for local in part_key::group_parts(&shapes, PART_TOLERANCE_MM) {
            let group_defs = local.iter().filter_map(|&i| members.get(i).copied()).collect();
            groups.push(Group {
                part_number: number.clone(),
                material: material.clone(),
                defs: group_defs,
            });
        }
    }
    groups
}

/// The shape of the first definition of a group.
fn group_shape<'a>(group: &Group, defs: &'a [Definition]) -> Option<&'a PartShape> {
    group
        .defs
        .first()
        .and_then(|&d| defs.get(d))
        .and_then(|def| def.flat.as_ref())
        .map(|flat| &flat.shape)
}

/// The name of a group from its part number or its owner, when every definition agrees. None
/// when neither does.
fn group_candidate(group: &Group, defs: &[Definition], comps: &[Component]) -> Option<String> {
    if !group.part_number.is_empty() {
        return Some(naming::safe_name(&group.part_number));
    }
    let owners: Vec<Option<i64>> = group
        .defs
        .iter()
        .filter_map(|&d| defs.get(d))
        .map(|def| def.owner)
        .collect();
    let owner = components::all_same(&owners)?;
    comps
        .iter()
        .find(|c| c.id == owner)
        .map(|c| naming::safe_name(&c.name))
}

/// The final name of each group: the part number or the owner name when they agree, else the
/// name rule of [`naming::group_names`], then the shared-name rule of [`naming::resolve_names`].
fn part_names(groups: &[Group], defs: &[Definition], comps: &[Component]) -> Vec<String> {
    let body_names: Vec<Vec<String>> = groups
        .iter()
        .map(|g| {
            g.defs
                .iter()
                .filter_map(|&d| defs.get(d))
                .map(|def| def.name.clone())
                .collect()
        })
        .collect();
    let defaults = naming::group_names(&body_names);
    let candidates: Vec<String> = groups
        .iter()
        .zip(defaults)
        .map(|(g, default)| group_candidate(g, defs, comps).unwrap_or(default))
        .collect();
    let first_bodies: Vec<String> = body_names
        .iter()
        .map(|names| names.first().cloned().unwrap_or_default())
        .collect();
    naming::resolve_names(&candidates, &first_bodies)
}

/// The name of the part that group `j` is the mirror image of, if an earlier group is.
fn mirror_name(groups: &[Group], defs: &[Definition], names: &[String], j: usize) -> Option<String> {
    let shape = group_shape(groups.get(j)?, defs)?;
    (0..j)
        .find(|&k| {
            groups
                .get(k)
                .and_then(|g| group_shape(g, defs))
                .is_some_and(|other| part_key::mirror_pair(other, shape, PART_TOLERANCE_MM))
        })
        .and_then(|k| names.get(k).cloned())
}

/// The cut count of one definition, with the flags of its notes.
struct Cut {
    count: u64,
    /// A bill of materials row had a length unit.
    length: bool,
    /// The count differs from the counted bodies of the definition.
    mismatch: bool,
}

/// The cut count of a definition (rules 15 to 19). A definition whose owner has bill of materials
/// rows takes the cut count of its rows. Else it takes its world bodies, less its skipped copies.
fn cut_of(def: &Definition, data: &ComponentData, counted: usize) -> Cut {
    let rows = def
        .owner
        .map(|c| components::rows_of(c, &data.rows))
        .unwrap_or_default();
    if rows.is_empty() {
        return Cut {
            count: def.world.saturating_sub(def.skipped) as u64,
            length: false,
            mismatch: false,
        };
    }
    let (count, length) = components::cut_count(&rows);
    Cut {
        count,
        length,
        mismatch: count != counted as u64,
    }
}

/// The name of an owner component.
fn owner_name(owner: Option<i64>, comps: &[Component]) -> Option<String> {
    let id = owner?;
    comps.iter().find(|c| c.id == id).map(|c| c.name.clone())
}

/// The reason text of a part. One note is kept as it is. Two or more notes become sentences.
fn reason_text(notes: &[String]) -> Option<String> {
    match notes {
        [] => None,
        [one] => Some(one.clone()),
        many => {
            let sentences: Vec<&str> = many.iter().map(|n| n.trim_end_matches('.')).collect();
            Some(format!("{}.", sentences.join(". ")))
        }
    }
}

fn split_with_work(
    ws: &mut Workspace<'_>,
    design: &ProjectPath,
    item: &Item,
    run: &Run<'_>,
    working_copy: &str,
) -> Result<SplitReport, SplitError> {
    let listed = run
        .exec(
            "list",
            &[json!({"command": "inspect.measure", "params": {"names_only": true}})],
        )
        .map_err(SplitError::Cli)?;
    let listed_first = listed
        .first()
        .ok_or_else(|| SplitError::Cli("it gave no body list".to_string()))?;
    let world = components::parse_body_list(listed_first).map_err(SplitError::Cli)?;

    let data = read_components(run).map_err(SplitError::Components)?;
    let comps: &[Component] = &data.components;
    let mut defs = definitions(&world, &data);
    mark_fully_skipped(&world, &mut defs, comps);
    flatten_definitions(run, &world, &mut defs);
    let facts = body_facts(&world, &mut defs, comps);
    let groups = make_groups(&defs);
    let names = part_names(&groups, &defs, comps);
    let mirror_of: Vec<Option<String>> = (0..groups.len())
        .map(|j| mirror_name(&groups, &defs, &names, j))
        .collect();
    let group_of: Vec<Option<usize>> = (0..defs.len())
        .map(|d| groups.iter().position(|g| g.defs.contains(&d)))
        .collect();
    let cuts: Vec<Cut> = defs
        .iter()
        .enumerate()
        .map(|(d, def)| {
            let counted = facts
                .iter()
                .filter(|f| f.def == d && matches!(f.outcome, Outcome::Part))
                .count();
            cut_of(def, &data, counted)
        })
        .collect();

    let project = design.as_str().split('/').next().unwrap_or("");
    let stem = design.stem();
    let mut parts: Vec<PartReport> = Vec::new();
    for (j, group) in groups.iter().enumerate() {
        let name = names.get(j).cloned().unwrap_or_default();
        let path_text = format!("{project}/Parts/{stem}/{name}.dxf");
        let members: Vec<&Definition> = group.defs.iter().filter_map(|&d| defs.get(d)).collect();
        // A group holds only definitions with a flat, so the flat is always there.
        let Some(flat) = members.first().and_then(|def| def.flat.as_ref()) else {
            continue;
        };
        let group_cuts: Vec<&Cut> = group.defs.iter().filter_map(|&d| cuts.get(d)).collect();
        let count: u64 = group_cuts.iter().fold(0, |total, c| total.saturating_add(c.count));
        let mut notes: Vec<String> = Vec::new();
        if group_cuts.iter().any(|c| c.length) {
            notes.push(LENGTH_NOTE.to_string());
        }
        if group_cuts.iter().any(|c| c.mismatch) {
            notes.push(COUNT_NOTE.to_string());
        }
        let bodies: Vec<String> = facts
            .iter()
            .filter(|f| group.defs.contains(&f.def) && matches!(f.outcome, Outcome::Part))
            .map(|f| f.name.clone())
            .collect();
        let owners = components::sorted_unique(
            members
                .iter()
                .filter_map(|def| owner_name(def.owner, comps))
                .collect(),
        );
        let mut report = PartReport {
            name: name.clone(),
            path: path_text.clone(),
            count: count as usize,
            thickness_mm: round2(flat.thickness),
            size_mm: size_mm(&flat.prims),
            bodies: bodies.clone(),
            item: None,
            version: None,
            state: "failed".to_string(),
            reason: None,
            mirror_of: mirror_of.get(j).cloned().flatten(),
            part_number: (!group.part_number.is_empty()).then(|| group.part_number.clone()),
            material: group.material.clone(),
            components: owners.clone(),
        };
        let path = match ProjectPath::new(&path_text) {
            Ok(path) => path,
            Err(reason) => {
                notes.push(reason);
                report.reason = reason_text(&notes);
                parts.push(report);
                continue;
            }
        };
        let bytes = dxf::write(&flat.prims, None, "STOCK").into_bytes();
        let links = [Link {
            item: item.id.clone(),
            version: item.current.id.clone(),
        }];
        match ws.put_generated(&path, &bytes, &links) {
            Err(e) => notes.push(e.to_string()),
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
                    ("split.count", json!(count)),
                    ("split.source_path", json!(design.as_str())),
                    ("split.source_version", json!(item.current.number)),
                    ("split.bodies", json!(bodies)),
                    ("split.part_key", json!(hash::sha256_bytes(&bytes))),
                    ("split.mirror_of", json!(mirror_of.get(j).cloned().flatten().unwrap_or_default())),
                    ("split.part_number", json!(group.part_number)),
                    ("split.material", json!(group.material)),
                    ("split.components", json!(owners)),
                ];
                if let Err(e) = set_missing(ws.server(), &item_id, &wanted) {
                    notes.push(format!("the properties were not set: {e}"));
                }
            }
        }
        report.reason = reason_text(&notes);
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

    let body_reports: Vec<BodyReport> = facts
        .iter()
        .map(|fact| {
            let def = defs.get(fact.def);
            let (state, reason) = match &fact.outcome {
                Outcome::Part => ("part", None),
                Outcome::Refused(reason) => ("refused", Some(reason.clone())),
                Outcome::Skipped { reason, .. } => ("skipped", Some(reason.to_string())),
            };
            let in_part = matches!(
                fact.outcome,
                Outcome::Part | Outcome::Skipped { placed: true, .. }
            );
            let part = if in_part {
                group_of
                    .get(fact.def)
                    .copied()
                    .flatten()
                    .and_then(|j| names.get(j).cloned())
            } else {
                None
            };
            BodyReport {
                name: fact.name.clone(),
                definition: def.map(|d| d.name.clone()).unwrap_or_default(),
                component: owner_name(def.and_then(|d| d.owner), comps),
                material: def.map(|d| d.material.clone()).unwrap_or_default(),
                thickness_mm: fact.thickness.map(round2),
                state: state.to_string(),
                reason,
                part,
            }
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
        components_note: None,
    })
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
