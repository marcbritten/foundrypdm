//! Router plans build three jobs from one sheet and template. CamCraft can split a
//! post by setup or operation. Its script posts the whole document.
//! Separate jobs keep the agent's existing one-job, one-verified-file post and
//! provenance flow and give the operator a stop for each change in workholding.
//!
//! Sheet jobs: a nested sheet DXF made into a CamCraft job of holes, pockets and cut-outs.
//!
//! - **Depth comes from the model, by layer** [decided 2026-11-25: depths from the SolidCraft model].
//!   The model's export writes each contour on a layer that says how deep it goes, and the nest
//!   keeps every contour's layer (pdm-nesting `sheet_primitives`):
//!   - `OUTLINE`: a part's outline, cut through.
//!   - `THROUGH`: a feature cut through (a hole, an inside cut-out).
//!   - `DEPTH_<mm>`: a feature this deep from the top face (`DEPTH_6.35`).
//!   - `STOCK`: the sheet border the nest writes. Never machined.
//!
//!   A contour on any other layer has no depth from the model. A plan may give one for it
//!   (`depth_source: "plan"` in the answer); a plan depth that disagrees with the model's is refused.
//! - **Two runs, both through job scripts.** [`features_script`] reads the sheet with CamCraft's own
//!   DXF reader and lists its contours, so the ids an AI picks are the ids the build uses (they are
//!   the same from run to run [checked 2026-11-25]). [`plan_steps`] turns a [`SheetPlan`] into the
//!   `{tool, args}` steps [`crate::script::build_script`] runs after the template.
//! - **The agent is the guard.** A job script skips CamCraft's in-window approval, so only the
//!   steps below are ever written (no step comes from the plan as it is), cut-outs always come last,
//!   a hole must be wider than its tool, and the sheet border must lie on the stock.
//! - **What CamCraft can cut from a DXF**: holes and cut-outs are 2D Contours [run 2026-11-25].
//!   A pocket is a 2D Pocket on its picked contours, with its islands, on CamCraft 0.29.0 or later
//!   (route `pocket`; `auto` picks it on that build) [CamCraft #1867, PR #5029]. On older CamCraft
//!   (route `circular`) a pocket must be round: it goes in as a Circular operation at the circle's
//!   centre. Any other pocket is refused by name.
//!   An island is a closed contour on the pocket's own layer inside it, and it is cut with the pocket.
//!   A contour on another DEPTH_ layer inside a pocket is a separate, deeper or shallower pocket, not an island.
//! - **Shop values are settings, never defaults:** the work zero, how far a through cut goes into
//!   the bed, the coolant, and how a cut-out part is held (tabs or an onion skin).

use crate::cli::Version;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The profile name the sheet goes in as, in both runs (chain ids are read under it).
pub const PROFILE: &str = "sheet";
/// How close two lengths must be, mm.
const TOL: f64 = 0.01;

// ---------------------------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------------------------

/// How a cut-out part stays put while the last pass cuts round it [decided 2026-11-26: tabs are
/// optional; the vacuum table alone holds large parts].
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    /// The vacuum table alone: cut fully through, no tabs, no skin.
    Vacuum,
    Tabs,
    OnionSkin,
    #[serde(skip)]
    ScrewedThroughInsideCuts,
}

impl HoldKind {
    fn name(self) -> &'static str {
        match self {
            HoldKind::Vacuum => "vacuum",
            HoldKind::Tabs => "tabs",
            HoldKind::OnionSkin => "onion_skin",
            HoldKind::ScrewedThroughInsideCuts => "screwed_through_inside_cuts",
        }
    }
}

/// The `hold` table: a default for cut-outs, and the shop's tab and onion-skin sizes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HoldSettings {
    pub default: Option<HoldKind>,
    /// Tabs on a part when no size band says otherwise.
    pub tab_count: Option<u32>,
    /// Tab width and height, mm.
    pub tab_size: Option<(f64, f64)>,
    /// Tabs by the part's longest side: `(up to, mm; tab
    /// count)`, rising; the last may have no limit (infinite). A part longer than a limited last
    /// band is held by the vacuum table alone.
    pub by_size: Vec<(f64, u32)>,
    /// Vacuum alone, before any band, for a part longer than `.0` whose shorter side is over `.1`
    /// (mm).
    pub vacuum_when: Option<(f64, f64)>,
    /// The skin left on the last pass, mm.
    pub onion_skin: Option<f64>,
}

impl HoldSettings {
    /// Tabs for a part of this longest and shorter side (mm): `None` = vacuum alone.
    pub fn tabs_for(&self, longest: f64, shorter: f64) -> Option<u32> {
        if self.vacuum_when.is_some_and(|(l, w)| longest > l + TOL && shorter > w + TOL) {
            return None;
        }
        self.by_size.iter().find(|(up_to, _)| longest <= *up_to + TOL).map(|(_, n)| *n)
    }
}

/// How a cut-out enters its cut [decided 2026-11-27: the ramp is a setting, because materials
/// and bits change the feeds, speeds and ramp angle].
///
/// Always a ramp along the cut itself and no lead, so the bit never leaves its own path and the
/// nest's gap between parts is all it needs. CamCraft's own default is an 8 mm straight lead-in,
/// which runs past the part along an edge [read in CamCraft 0.27 `seed_contour`]. The ramp's angle
/// (and its feed, if the shop sets one) is a shop value: a default, and rules for a material, a
/// tool or both. Feeds and speeds of the cut itself stay in CamCraft's tool library, per material
/// (each tool's `cutting_data` rows); a plan's `material` picks them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CutOutSettings {
    /// Degrees from the horizontal.
    pub ramp_angle: Option<f64>,
    /// mm/min; CamCraft's own when absent.
    pub ramp_feed: Option<f64>,
    pub ramps: Vec<RampRule>,
}

/// A ramp for cut-outs on one material, with one tool, or both.
#[derive(Clone, Debug, PartialEq)]
pub struct RampRule {
    /// A CamCraft workpiece material word (`mdf`, `plywood`, ...), as a plan's `material` names it.
    pub material: Option<String>,
    /// A tool of the template, by name.
    pub tool: Option<String>,
    /// Degrees.
    pub angle: f64,
    /// mm/min.
    pub feed: Option<f64>,
}

impl RampRule {
    fn describe(&self) -> String {
        rule_name("ramp", &self.material, &self.tool)
    }
}

/// How a rule by material and/or tool names itself in a build answer.
fn rule_name(what: &str, material: &Option<String>, tool: &Option<String>) -> String {
    match (material, tool) {
        (Some(m), Some(t)) => format!("the {what} rule for {m} with \"{t}\""),
        (Some(m), None) => format!("the {what} rule for {m}"),
        (None, Some(t)) => format!("the {what} rule for \"{t}\""),
        (None, None) => format!("a {what} rule"),
    }
}

/// Among rules by material and/or tool, the one for `tool` on `material`: the rule naming both,
/// else the one naming the tool, else the one naming the material (the first of each in the list).
fn pick_rule<'a, R>(rules: &'a [R], names: impl Fn(&R) -> (&Option<String>, &Option<String>), material: Option<&str>, tool: &str) -> Option<&'a R> {
    let same = |a: &Option<String>, b: Option<&str>| matches!((a, b), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b.trim()));
    rules
        .iter()
        .filter(|r| {
            let (m, t) = names(r);
            (m.is_none() || same(m, material)) && (t.is_none() || same(t, Some(tool)))
        })
        .min_by_key(|r| match names(r) {
            (Some(_), Some(_)) => 0,
            (None, Some(_)) => 1,
            _ => 2,
        })
}

/// The ramp a cut-out enters with, and the setting it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Ramp {
    /// Degrees.
    pub angle: f64,
    /// mm/min; CamCraft's own when absent.
    pub feed: Option<f64>,
    pub from: String,
}

/// The steepest ramp a setting may give, degrees.
pub const MAX_RAMP_DEG: f64 = 45.0;

impl CutOutSettings {
    /// The ramp for a cut-out with `tool` on `material`: the rule naming both, else the one naming
    /// the tool, else the one naming the material (the first of each in the list), else the default.
    pub fn ramp_for(&self, material: Option<&str>, tool: &str) -> Option<Ramp> {
        match pick_rule(&self.ramps, |r| (&r.material, &r.tool), material, tool) {
            Some(r) => Some(Ramp { angle: r.angle, feed: r.feed.or(self.ramp_feed), from: r.describe() }),
            None => self.ramp_angle.map(|a| Ramp { angle: a, feed: self.ramp_feed, from: "the shop's default (sheet.cut_out.ramp_angle)".into() }),
        }
    }
}

/// Straight plunges: into a hole or a pocket, and back down after a tab. A shop value, as CamCraft's
/// tool library has no plunge feed: a default, and rules for a material, a tool or both, picked as
/// the ramp's are. Written to each operation's `plunge_feed` [CamCraft 0.27, run 2026-11-27: it
/// covers every straight plunge, tabs included (`links.approach.plunge_feed` misses the plunges
/// after tabs), and setting the material afterwards keeps it]. Absent: CamCraft's own.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlungeSettings {
    /// mm/min.
    pub feed: Option<f64>,
    pub rules: Vec<PlungeRule>,
}

/// A plunge feed on one material, with one tool, or both.
#[derive(Clone, Debug, PartialEq)]
pub struct PlungeRule {
    /// A CamCraft workpiece material word, as a plan's `material` names it.
    pub material: Option<String>,
    /// A tool of the template, by name.
    pub tool: Option<String>,
    /// mm/min.
    pub feed: f64,
}

/// The plunge feed an operation gets, and the setting it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Plunge {
    /// mm/min.
    pub feed: f64,
    pub from: String,
}

/// CamCraft's own plunge feed, mm/min, when the shop sets none [CamCraft 0.27 `list_operation_types`].
pub const CAMCRAFT_PLUNGE_FEED: f64 = 300.0;

impl PlungeSettings {
    /// The plunge feed for an operation with `tool` on `material`: the most specific rule (as
    /// [`CutOutSettings::ramp_for`]), else the default.
    pub fn plunge_for(&self, material: Option<&str>, tool: &str) -> Option<Plunge> {
        match pick_rule(&self.rules, |r| (&r.material, &r.tool), material, tool) {
            Some(r) => Some(Plunge { feed: r.feed, from: rule_name("plunge", &r.material, &r.tool) }),
            None => self.feed.map(|feed| Plunge { feed, from: "the shop's default (sheet.plunge.feed)".into() }),
        }
    }
}

/// How the sheet job makes a pocket (`[connector.settings.sheet] pockets`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PocketRoute {
    /// `pocket` on CamCraft 0.29.0 or later, else `circular`.
    #[default]
    Auto,
    /// A 2D Pocket on the picked chains, with islands (CamCraft 0.29.0 or later, or a build of CamCraft main after PR #5029).
    Pocket,
    /// The old route: one Circular operation for each round pocket. Every other pocket is refused.
    Circular,
}

impl PocketRoute {
    /// The route a build makes: `Auto` is `pocket` on a CamCraft that takes picked DXF chains in a
    /// 2D Pocket, else `circular`. `Pocket` and `Circular` stay as they are.
    pub fn resolve(self, camcraft: Version) -> PocketRoute {
        match self {
            PocketRoute::Auto if camcraft >= Version::POCKETS_TAKE_DXF_CHAINS => PocketRoute::Pocket,
            PocketRoute::Auto => PocketRoute::Circular,
            route => route,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PocketRoute::Auto => "auto",
            PocketRoute::Pocket => "pocket",
            PocketRoute::Circular => "circular",
        }
    }
}

/// The `[connector.settings.sheet]` table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SheetSettings {
    /// A template for sheet jobs; the connector's `template` when absent.
    pub template: Option<String>,
    /// The work zero as a corner of the stock: `{x, y, z}`, each `min`, `center` or `max`.
    pub zero: Option<Value>,
    /// How far a through cut goes below the sheet bottom, mm (0 is allowed).
    pub through_allowance: Option<f64>,
    pub coolant: Option<String>,
    /// How a pocket is made; `Auto` when absent.
    pub pockets: PocketRoute,
    pub hold: HoldSettings,
    pub cut_out: CutOutSettings,
    pub plunge: PlungeSettings,
}

const SHEET_KEYS: [&str; 10] = ["template", "zero", "units", "through_allowance", "through_allowance_mm", "coolant", "pockets", "hold", "cut_out", "plunge"];
/// The workpiece materials CamCraft 0.27.0's `set_work_material` and `set_stock_material` take
/// (read from its refusal, 2026-11-27). A plan's `material` and a ramp rule's must be one.
pub const CAMCRAFT_MATERIALS: [&str; 12] = [
    "mdf", "plywood", "hardwood", "softwood", "acrylic", "hdpe", "plastics_pom", "aluminium_6061", "mild_steel", "stainless_304", "grey_cast_iron", "brass",
];

/// `None` when `m` is one of [`CAMCRAFT_MATERIALS`], else the refusal.
fn material_problem(m: &str, at: &str) -> Option<String> {
    (!CAMCRAFT_MATERIALS.iter().any(|w| w.eq_ignore_ascii_case(m.trim())))
        .then(|| format!("{at} \"{m}\" isn't a CamCraft material; it takes only: {}", CAMCRAFT_MATERIALS.join(", ")))
}

const CUT_OUT_KEYS: [&str; 4] = ["ramp_angle", "ramp_feed", "ramp_feed_mm", "ramps"];
const RAMP_KEYS: [&str; 5] = ["material", "tool", "angle", "ramp_feed", "ramp_feed_mm"];
const PLUNGE_KEYS: [&str; 3] = ["feed", "feed_mm", "rules"];
const PLUNGE_RULE_KEYS: [&str; 4] = ["material", "tool", "feed", "feed_mm"];
const HOLD_KEYS: [&str; 6] = ["default", "tabs", "by_size", "vacuum_when", "onion_skin", "onion_skin_mm"];
/// The deepest a through cut may go below the sheet, mm.
pub const MAX_THROUGH_MM: f64 = 5.0;

/// A ramp angle: degrees above 0 and up to [`MAX_RAMP_DEG`].
fn ramp_angle(v: &Value, at: &str, problems: &mut Vec<String>) -> Option<f64> {
    match v.as_f64() {
        Some(n) if n > 0.0 && n <= MAX_RAMP_DEG => Some(n),
        _ => {
            problems.push(format!("sheet `{at}` must be degrees above 0 and up to {MAX_RAMP_DEG}"));
            None
        }
    }
}

/// A feed: `key` in `units` per minute, or `key_mm` in mm per minute; above 0.
fn feed_setting(map: &serde_json::Map<String, Value>, key: &str, unit: f64, at: &str, problems: &mut Vec<String>) -> Option<f64> {
    match length(map, key, unit, at, problems) {
        Some(n) if n > 0.0 => Some(n),
        Some(_) => {
            problems.push(format!("sheet `{at}{key}` must be above 0"));
            None
        }
        None => None,
    }
}

/// Rules by material, tool or both, listed at `at` (e.g. `cut_out.ramps`): each a table naming at
/// least one, a material being a CamCraft word, and no two for the same pair. `value` reads the
/// rest of a rule, given its place with a trailing dot (`None`: refused, and it said why).
fn parse_rules<T>(
    rows: &Value,
    at: &str,
    what: &str,
    keys: &[&str],
    default: &str,
    problems: &mut Vec<String>,
    mut value: impl FnMut(&serde_json::Map<String, Value>, &str, &mut Vec<String>) -> Option<T>,
) -> Vec<(Option<String>, Option<String>, T)> {
    let shape = keys.iter().filter(|k| !k.ends_with("_mm")).copied().collect::<Vec<_>>().join(", ");
    let Some(rows) = rows.as_array() else {
        problems.push(format!("sheet `{at}` must be a list of {{ {shape} }}"));
        return Vec::new();
    };
    let mut out: Vec<(Option<String>, Option<String>, T)> = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let name = format!("{at}[{}]", i + 1);
        let Some(rm) = r.as_object() else {
            problems.push(format!("sheet `{name}` must be a table: {{ {shape} }}"));
            continue;
        };
        for k in rm.keys() {
            if !keys.contains(&k.as_str()) {
                problems.push(format!("unknown sheet {what} setting `{name}.{k}` (known: {})", keys.join(", ")));
            }
        }
        let word = |k: &str| rm.get(k).and_then(Value::as_str).map(str::trim).filter(|w| !w.is_empty()).map(str::to_owned);
        let (material, tool) = (word("material"), word("tool"));
        if let Some(p) = material.as_deref().and_then(|m| material_problem(m, &format!("sheet `{name}.material`"))) {
            problems.push(p);
            continue;
        }
        if material.is_none() && tool.is_none() {
            problems.push(format!("sheet `{name}` names neither a material nor a tool; the default is `{default}`"));
            continue;
        }
        let Some(v) = value(rm, &format!("{name}."), problems) else { continue };
        let same = |a: &Option<String>, b: &Option<String>| match (a, b) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        };
        if out.iter().any(|(m, t, _)| same(m, &material) && same(t, &tool)) {
            problems.push(format!("sheet `{name}` repeats an earlier rule's material and tool"));
            continue;
        }
        out.push((material, tool, v));
    }
    out
}

/// The `cut_out` table: the default ramp, and rules by material and tool.
fn parse_cut_out(cm: &serde_json::Map<String, Value>, unit: f64, problems: &mut Vec<String>) -> CutOutSettings {
    let mut c = CutOutSettings::default();
    for k in cm.keys() {
        if !CUT_OUT_KEYS.contains(&k.as_str()) {
            problems.push(format!("unknown sheet cut_out setting `{k}` (known: {})", CUT_OUT_KEYS.join(", ")));
        }
    }
    c.ramp_angle = cm.get("ramp_angle").and_then(|v| ramp_angle(v, "cut_out.ramp_angle", problems));
    c.ramp_feed = feed_setting(cm, "ramp_feed", unit, "cut_out.", problems);
    if let Some(rows) = cm.get("ramps") {
        c.ramps = parse_rules(rows, "cut_out.ramps", "ramp", &RAMP_KEYS, "cut_out.ramp_angle", problems, |rm, at, problems| {
            let angle = match rm.get("angle") {
                None => {
                    problems.push(format!("sheet `{at}angle` is missing (degrees)"));
                    None
                }
                Some(v) => ramp_angle(v, &format!("{at}angle"), problems),
            }?;
            Some((angle, feed_setting(rm, "ramp_feed", unit, at, problems)))
        })
        .into_iter()
        .map(|(material, tool, (angle, feed))| RampRule { material, tool, angle, feed })
        .collect();
    }
    c
}

/// The `plunge` table: the default plunge feed, and rules by material and tool.
fn parse_plunge(pm: &serde_json::Map<String, Value>, unit: f64, problems: &mut Vec<String>) -> PlungeSettings {
    let mut p = PlungeSettings::default();
    for k in pm.keys() {
        if !PLUNGE_KEYS.contains(&k.as_str()) {
            problems.push(format!("unknown sheet plunge setting `{k}` (known: {})", PLUNGE_KEYS.join(", ")));
        }
    }
    p.feed = feed_setting(pm, "feed", unit, "plunge.", problems);
    if let Some(rows) = pm.get("rules") {
        p.rules = parse_rules(rows, "plunge.rules", "plunge", &PLUNGE_RULE_KEYS, "plunge.feed", problems, |rm, at, problems| {
            if !rm.contains_key("feed") && !rm.contains_key("feed_mm") {
                problems.push(format!("sheet `{at}feed` is missing (in `units` per minute)"));
                return None;
            }
            feed_setting(rm, "feed", unit, at, problems)
        })
        .into_iter()
        .map(|(material, tool, feed)| PlungeRule { material, tool, feed })
        .collect();
    }
    p
}

/// A length setting: `<key>` in the table's `units`, or `<key>_mm` in mm; both is a problem.
fn length(map: &serde_json::Map<String, Value>, key: &str, mm_per_unit: f64, at: &str, problems: &mut Vec<String>) -> Option<f64> {
    let mm_key = format!("{key}_mm");
    match (map.get(key), map.get(&mm_key)) {
        (Some(_), Some(_)) => {
            problems.push(format!("sheet `{at}{key}` and `{at}{mm_key}` are both set; keep one"));
            None
        }
        (Some(v), None) => match v.as_f64() {
            Some(n) if n.is_finite() => Some(n * mm_per_unit),
            _ => {
                problems.push(format!("sheet `{at}{key}` must be a number"));
                None
            }
        },
        (None, Some(v)) => match v.as_f64() {
            Some(n) if n.is_finite() => Some(n),
            _ => {
                problems.push(format!("sheet `{at}{mm_key}` must be a number"));
                None
            }
        },
        (None, None) => None,
    }
}
const COOLANTS: [&str; 5] = ["off", "flood", "mist", "air", "through-tool"];

impl SheetSettings {
    /// Read the table; every problem is named.
    pub fn parse(v: Option<&Value>) -> (SheetSettings, Vec<String>) {
        let mut s = SheetSettings::default();
        let mut problems = Vec::new();
        let Some(v) = v else { return (s, problems) };
        let Some(map) = v.as_object() else {
            problems.push("`sheet` must be a table".into());
            return (s, problems);
        };
        for k in map.keys() {
            if !SHEET_KEYS.contains(&k.as_str()) {
                problems.push(format!("unknown sheet setting `{k}` (known: {})", SHEET_KEYS.join(", ")));
            }
        }
        s.template = map.get("template").and_then(Value::as_str).map(str::to_owned);
        // Lengths without `_mm` are in `units` (the shop works in inches); sizes in a plan are mm.
        let unit = match map.get("units").map(Value::as_str) {
            None | Some(Some("mm")) => 1.0,
            Some(Some("in")) => 25.4,
            _ => {
                problems.push("sheet `units` must be \"mm\" or \"in\"".into());
                1.0
            }
        };
        if let Some(z) = map.get("zero") {
            let ok = ["x", "y", "z"].iter().all(|a| z.get(a).and_then(Value::as_str).is_some_and(|c| ["min", "center", "max"].contains(&c)));
            if ok {
                s.zero = Some(json!({"x": z["x"], "y": z["y"], "z": z["z"]}));
            } else {
                problems.push("sheet `zero` must be { x, y, z }, each \"min\", \"center\" or \"max\"".into());
            }
        }
        match length(map, "through_allowance", unit, "", &mut problems) {
            Some(n) if (0.0..=MAX_THROUGH_MM).contains(&n) => s.through_allowance = Some(n),
            Some(n) => problems.push(format!("sheet `through_allowance` is {n:.3} mm; it must be from 0 to {MAX_THROUGH_MM} mm")),
            None => {}
        }
        if let Some(c) = map.get("coolant") {
            match c.as_str() {
                Some(c) if COOLANTS.contains(&c) => s.coolant = Some(c.into()),
                _ => problems.push(format!("sheet `coolant` must be one of {}", COOLANTS.join(", "))),
            }
        }
        let pockets = map.get("pockets").map(|p| p.as_str().unwrap_or_default().to_ascii_lowercase());
        s.pockets = match pockets.as_deref() {
            None | Some("auto") => PocketRoute::Auto,
            Some("pocket") => PocketRoute::Pocket,
            Some("circular") => PocketRoute::Circular,
            Some(_) => {
                problems.push("`sheet.pockets` must be \"auto\", \"pocket\" or \"circular\"".into());
                PocketRoute::Auto
            }
        };
        if let Some(h) = map.get("hold") {
            match h.as_object() {
                None => problems.push("sheet `hold` must be a table: { default, tabs = { count, width, height }, onion_skin }".into()),
                Some(hm) => {
                    for k in hm.keys() {
                        if !HOLD_KEYS.contains(&k.as_str()) {
                            problems.push(format!("unknown sheet hold setting `{k}` (known: {})", HOLD_KEYS.join(", ")));
                        }
                    }
                    if let Some(d) = hm.get("default") {
                        match serde_json::from_value::<HoldKind>(d.clone()) {
                            Ok(k) => s.hold.default = Some(k),
                            Err(_) => problems.push("sheet `hold.default` must be \"vacuum\", \"tabs\" or \"onion_skin\"".into()),
                        }
                    }
                    if let Some(t) = hm.get("tabs") {
                        let width = t.get("width").and_then(Value::as_f64).filter(|n| *n > 0.0).map(|n| n * unit);
                        let height = t.get("height").and_then(Value::as_f64).filter(|n| *n > 0.0).map(|n| n * unit);
                        match (width, height) {
                            (Some(w), Some(ht)) => s.hold.tab_size = Some((w, ht)),
                            _ => problems.push("sheet `hold.tabs` needs width and height (in `units`, above 0)".into()),
                        }
                        match t.get("count") {
                            None => {}
                            Some(c) => match c.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0) {
                                Some(c) => s.hold.tab_count = Some(c),
                                None => problems.push("sheet `hold.tabs.count` must be a whole number above 0".into()),
                            },
                        }
                    }
                    if let Some(b) = hm.get("by_size") {
                        // The last band may leave out `up_to`: no limit.
                        let bands: Option<Vec<(f64, u32)>> = b.as_array().and_then(|rows| {
                            rows.iter()
                                .enumerate()
                                .map(|(i, r)| {
                                    let row = r.as_object()?;
                                    let tabs = r.get("tabs")?.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)?;
                                    match r.get("up_to") {
                                        None if i + 1 == rows.len() && row.len() == 1 => Some((f64::INFINITY, tabs)),
                                        Some(u) if row.len() == 2 => Some((u.as_f64().filter(|n| n.is_finite() && *n > 0.0)? * unit, tabs)),
                                        _ => None,
                                    }
                                })
                                .collect()
                        });
                        match bands {
                            Some(bands) if !bands.is_empty() && bands.windows(2).all(|w| w[0].0 < w[1].0) => s.hold.by_size = bands,
                            _ => problems.push(
                                "sheet `hold.by_size` must be a list of { up_to, tabs } (up_to in `units`, rising; the last may leave it out for no limit; tabs a whole number)".into(),
                            ),
                        }
                    }
                    if let Some(v) = hm.get("vacuum_when") {
                        let side = |k: &str| v.get(k).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0).map(|n| n * unit);
                        match (side("longer_than"), side("wider_than"), v.as_object().map(serde_json::Map::len)) {
                            (Some(l), Some(w), Some(2)) => s.hold.vacuum_when = Some((l, w)),
                            _ => problems.push("sheet `hold.vacuum_when` must be { longer_than, wider_than } in `units`: the longest side over the first and the shorter side over the second".into()),
                        }
                    }
                    match length(hm, "onion_skin", unit, "hold.", &mut problems) {
                        Some(n) if n > 0.0 => s.hold.onion_skin = Some(n),
                        Some(_) => problems.push("sheet `hold.onion_skin` must be above 0".into()),
                        None => {}
                    }
                }
            }
        }
        if let Some(c) = map.get("cut_out") {
            match c.as_object() {
                None => problems.push("sheet `cut_out` must be a table: { ramp_angle, ramp_feed, ramps }".into()),
                Some(cm) => s.cut_out = parse_cut_out(cm, unit, &mut problems),
            }
        }
        if let Some(p) = map.get("plunge") {
            match p.as_object() {
                None => problems.push("sheet `plunge` must be a table: { feed, rules }".into()),
                Some(pm) => s.plunge = parse_plunge(pm, unit, &mut problems),
            }
        }
        (s, problems)
    }

    /// What a sheet job still needs before one can be built (the hold only matters for cut-outs).
    pub fn missing(&self) -> Vec<&'static str> {
        let mut m = Vec::new();
        if self.zero.is_none() {
            m.push("sheet.zero");
        }
        if self.through_allowance.is_none() {
            m.push("sheet.through_allowance");
        }
        if self.coolant.is_none() {
            m.push("sheet.coolant");
        }
        m
    }
}

// ---------------------------------------------------------------------------------------------
// Features
// ---------------------------------------------------------------------------------------------

/// The sheet's size, mm: length along X, width along Y, thickness.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct Sheet {
    pub length: f64,
    pub width: f64,
    pub thickness: f64,
}

impl Sheet {
    pub fn check(&self) -> Result<(), String> {
        let ok = |n: f64| n.is_finite() && n > 0.0;
        if ok(self.length) && ok(self.width) && ok(self.thickness) {
            Ok(())
        } else {
            Err("the sheet's length, width and thickness must be numbers above 0 (mm)".into())
        }
    }
}

fn js(v: impl Into<Value>) -> String {
    let v: Value = v.into();
    v.to_string()
}

fn path_js(p: &Path) -> String {
    js(p.to_string_lossy().replace('\\', "/"))
}

/// The steps that put the sheet on the stock: stock, DXF, the DXF's 0,0 on the stock's corner.
fn placing_steps(dxf: &Path, sheet: &Sheet) -> Vec<Value> {
    vec![
        json!({"tool": "set_stock", "args": {"box": {"dx": sheet.length, "dy": sheet.width, "dz": sheet.thickness}}}),
        json!({"tool": "import_dxf", "args": {"path": dxf.to_string_lossy().replace('\\', "/"), "name": PROFILE}}),
        // The stock box is centred on the origin; the nest's sheet starts at its own 0,0.
        json!({"tool": "move_dxf_profile", "args": {"name": PROFILE, "position": [-sheet.length / 2.0, -sheet.width / 2.0]}}),
    ]
}

/// A script that reads the sheet: the template's tools and the sheet's contours, placed as a build
/// would place them. Nothing is saved.
pub fn features_script(template: &Path, dxf: &Path, sheet: &Sheet) -> String {
    format!(
        r#"// Built by the PDM agent: read a sheet's contours. Nothing is saved.
cam.load({template});
const STEPS = {steps};
for (const s of STEPS) cam.call(s.tool, s.args);
const job = cam.call("get_job", {{ summary: true }});
const feats = cam.call("list_features", {{ model: {profile}, kinds: ["chains"], limit: 5000 }});
({{ tools: job.tools, operations: job.operations, setups: job.setups, profile: (job.profiles || []).find(p => p.profile === {profile}) || null, chains: feats.chains, truncated: feats.truncated }})
"#,
        template = path_js(template),
        steps = js(Value::Array(placing_steps(dxf, sheet))),
        profile = js(PROFILE),
    )
}

/// How deep a contour goes, as its layer says.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Depth {
    Through,
    Blind(f64),
}

impl Depth {
    fn json(self) -> Value {
        match self {
            Depth::Through => json!("through"),
            Depth::Blind(d) => json!(d),
        }
    }
}

/// What a layer name says, by the model-export convention.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Role {
    Stock,
    Outline,
    Feature(Depth),
    /// The nest's sheet hold-down holes (the `MOUNT` layer); drilled, clear of the outside cut.
    Mount,
    /// A layer outside the convention: no depth from the model.
    Unknown,
}

pub fn layer_role(layer: &str) -> Role {
    let up = layer.trim().to_ascii_uppercase();
    match up.as_str() {
        "STOCK" => Role::Stock,
        "OUTLINE" => Role::Outline,
        "THROUGH" => Role::Feature(Depth::Through),
        "MOUNT" => Role::Mount,
        _ => match up.strip_prefix("DEPTH_").and_then(|d| d.parse::<f64>().ok()) {
            Some(d) if d.is_finite() && d > 0.0 => Role::Feature(Depth::Blind(d)),
            _ => Role::Unknown,
        },
    }
}

/// One contour of the sheet.
#[derive(Clone, Debug, PartialEq)]
pub struct Chain {
    pub id: String,
    pub layer: String,
    pub closed: bool,
    pub primitives: u64,
    pub min: [f64; 2],
    pub max: [f64; 2],
    pub length: f64,
}

impl Chain {
    fn from_json(v: &Value) -> Option<Chain> {
        let pt = |k: &str| -> Option<[f64; 2]> {
            let a = v.get("bounds")?.get(k)?.as_array()?;
            Some([a.first()?.as_f64()?, a.get(1)?.as_f64()?])
        };
        Some(Chain {
            id: v.get("id")?.as_str()?.to_owned(),
            layer: v.get("layer").and_then(Value::as_str).unwrap_or("").to_owned(),
            closed: v.get("closed")?.as_bool()?,
            primitives: v.get("primitives").and_then(Value::as_u64).unwrap_or(0),
            min: pt("min")?,
            max: pt("max")?,
            length: v.get("length").and_then(Value::as_f64).unwrap_or(0.0),
        })
    }

    fn size(&self) -> [f64; 2] {
        [self.max[0] - self.min[0], self.max[1] - self.min[1]]
    }

    /// The diameter when the contour is one full circle.
    pub fn circle(&self) -> Option<f64> {
        let [w, h] = self.size();
        let round = self.closed && self.primitives == 1 && (w - h).abs() <= TOL && w > 0.0;
        (round && (self.length - std::f64::consts::PI * w).abs() <= 0.001 * self.length.max(1.0)).then_some(w)
    }
}

/// What a PDM nest writes at the top of its sheet DXF, as a DXF comment (group 999), before the
/// gap between parts (pdm-nesting `NEST_RECORD_PREFIX`, FoundryPDM pull request #12).
pub const NEST_RECORD_PREFIXES: [&str; 1] = ["FoundryPDM nest:"];
/// How much wider than a bit a nest's part spacing must be for the bit to fit the gap the nest
/// proves, mm: the nest allows 0.05 mm of curve on each part and 0.001 mm of rounding.
pub const NEST_GAP_ALLOWANCE_MM: f64 = 0.101;

/// The least distance between two parts' real outlines that a PDM nest proved, from the
/// `part_gap_mm=` of its record (2026-11-27). `None` when the sheet has no record, or one that
/// can't be read: the agent then measures the parts' outer boxes instead.
pub fn nest_part_gap(dxf: &str) -> Option<f64> {
    let mut lines = dxf.lines();
    while let (Some(code), Some(value)) = (lines.next(), lines.next()) {
        if code.trim() != "999" {
            continue;
        }
        let Some(rest) = NEST_RECORD_PREFIXES.iter().find_map(|p| value.trim().strip_prefix(p)) else { continue };
        let gap = rest.split_whitespace().find_map(|t| t.strip_prefix("part_gap_mm="))?.parse::<f64>().ok()?;
        return (gap.is_finite() && gap >= 0.0).then_some(gap);
    }
    None
}

/// Where the gap between parts comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PartGap {
    /// The nest's own record: proved for the parts' real outlines.
    Recorded(f64),
    /// No record: the least distance between two parts' outer boxes (no more than their real
    /// gap, so a check against it is on the safe side, and too strict for parts that nest into
    /// each other's notches).
    Boxes(f64),
    /// No record and fewer than two parts: nothing to keep apart.
    None,
}

/// One row of a tool's cutting data in CamCraft's tool library: feeds for one workpiece material,
/// or the tool's default row (`unknown`).
#[derive(Clone, Debug, PartialEq)]
pub struct CutRow {
    pub material: String,
    /// mm/min.
    pub feed: Option<f64>,
    /// mm.
    pub stepdown: Option<f64>,
    /// mm.
    pub stepover: Option<f64>,
}

/// The feeds an operation runs at, and the row they came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Feeds {
    pub feed: f64,
    pub stepdown: Option<f64>,
    pub stepover: Option<f64>,
    pub from: String,
}

/// The tool's row for `material`, else its default row (`unknown`) [decided 2026-11-27: feeds and
/// speeds by material and bit]. CamCraft itself re-seeds an operation's feed only from a row that
/// names the stated material, so without one an operation would cut at the operation kind's own
/// default (1200 mm/min) [CamCraft 0.27, run 2026-11-27]: the agent sets the row's values itself.
fn feeds_for(rows: &[CutRow], tool: &str, material: Option<&str>) -> Option<Feeds> {
    let row = |m: &str| rows.iter().find(|r| r.material.eq_ignore_ascii_case(m) && r.feed.is_some_and(|f| f > 0.0));
    let (r, from) = match material.map(str::trim).filter(|m| !m.is_empty()).and_then(|m| row(m).map(|r| (r, m))) {
        Some((r, m)) => (r, format!("\"{tool}\"'s cutting data for {m}")),
        None => {
            let r = row("unknown")?;
            let why = material.map(|m| format!(" (it has none for {})", m.trim())).unwrap_or_default();
            (r, format!("\"{tool}\"'s default cutting data{why}"))
        }
    };
    Some(Feeds { feed: r.feed?, stepdown: r.stepdown.filter(|n| *n > 0.0), stepover: r.stepover.filter(|n| *n > 0.0), from })
}

/// The sheet as read: its contours, the template's tools (name to diameter) and their cutting
/// data, and the nest's record of the gap between parts when the sheet has one.
#[derive(Clone, Debug, PartialEq)]
pub struct Features {
    pub chains: Vec<Chain>,
    pub tools: BTreeMap<String, f64>,
    /// Each tool's cutting-data rows, by tool name.
    pub cutting: BTreeMap<String, Vec<CutRow>>,
    /// The nest's `part_gap_mm` ([`nest_part_gap`]); the reader of the DXF file sets it.
    pub recorded_gap: Option<f64>,
}

/// The least distance between two boxes (0 when they overlap).
fn box_distance(a: &Chain, b: &Chain) -> f64 {
    let dx = (a.min[0].max(b.min[0]) - a.max[0].min(b.max[0])).max(0.0);
    let dy = (a.min[1].max(b.min[1]) - a.max[1].min(b.max[1])).max(0.0);
    dx.hypot(dy)
}

impl Features {
    /// Read a [`features_script`] answer, and check the sheet border lies on the stock.
    pub fn from_answer(answer: &Value, sheet: &Sheet) -> Result<Features, String> {
        if answer.get("truncated") == Some(&Value::Bool(true)) {
            return Err("the sheet has more contours than one listing holds".into());
        }
        if let Some(p) = answer.get("profile") {
            let rejected = p.pointer("/chains/rejected").and_then(Value::as_u64).unwrap_or(0);
            let open = p.pointer("/chains/open").and_then(Value::as_u64).unwrap_or(0);
            if rejected > 0 || open > 0 {
                return Err(format!("CamCraft read the sheet with {open} open and {rejected} rejected contours; a nest gives only closed ones"));
            }
        }
        let chains: Vec<Chain> = answer
            .get("chains")
            .and_then(Value::as_array)
            .ok_or("the read gave no contours")?
            .iter()
            .map(|c| Chain::from_json(c).ok_or_else(|| format!("a contour CamCraft listed can't be read: {c}")))
            .collect::<Result<_, _>>()?;
        let stock: Vec<&Chain> = chains.iter().filter(|c| layer_role(&c.layer) == Role::Stock).collect();
        let [hl, hw] = [sheet.length / 2.0, sheet.width / 2.0];
        let on_stock = |c: &Chain| (c.min[0] + hl).abs() <= TOL && (c.min[1] + hw).abs() <= TOL && (c.max[0] - hl).abs() <= TOL && (c.max[1] - hw).abs() <= TOL;
        match stock.as_slice() {
            [c] if on_stock(c) => {}
            [c] => {
                return Err(format!(
                    "the sheet border (STOCK) runs {:.3},{:.3} to {:.3},{:.3}, not the {} x {} stock: the nest is for another sheet size",
                    c.min[0] + hl,
                    c.min[1] + hw,
                    c.max[0] + hl,
                    c.max[1] + hw,
                    sheet.length,
                    sheet.width
                ));
            }
            [] => return Err("the sheet has no STOCK border, so the agent can't check it lies on the stock".into()),
            _ => return Err("the sheet has more than one STOCK border".into()),
        }
        let tools = answer
            .get("tools")
            .and_then(Value::as_array)
            .map(|ts| {
                ts.iter()
                    .filter_map(|t| Some((t.get("name")?.as_str()?.to_owned(), t.pointer("/definition/diameter")?.as_f64()?)))
                    .collect()
            })
            .unwrap_or_default();
        let num = |v: &Value, k: &str| v.get(k).and_then(Value::as_f64).filter(|n| n.is_finite());
        let cutting = answer
            .get("tools")
            .and_then(Value::as_array)
            .map(|ts| {
                ts.iter()
                    .filter_map(|t| {
                        let rows = t.pointer("/definition/cutting_data")?.as_array()?;
                        let rows = rows
                            .iter()
                            .filter_map(|r| Some(CutRow { material: r.get("material")?.as_str()?.to_owned(), feed: num(r, "feed"), stepdown: num(r, "stepdown"), stepover: num(r, "stepover") }))
                            .collect();
                        Some((t.get("name")?.as_str()?.to_owned(), rows))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Features { chains, tools, cutting, recorded_gap: None })
    }

    /// The gap between parts: the nest's record, else the closest two part outlines' boxes.
    pub fn part_gap(&self) -> PartGap {
        if let Some(g) = self.recorded_gap {
            return PartGap::Recorded(g);
        }
        let outlines: Vec<&Chain> = self.chains.iter().filter(|c| layer_role(&c.layer) == Role::Outline).collect();
        let mut least: Option<f64> = None;
        for (i, a) in outlines.iter().enumerate() {
            for b in &outlines[i + 1..] {
                let d = box_distance(a, b);
                least = Some(least.map_or(d, |l| l.min(d)));
            }
        }
        least.map_or(PartGap::None, PartGap::Boxes)
    }

    /// The gap between parts and where it comes from, for an answer.
    pub fn part_gap_json(&self) -> Value {
        match self.part_gap() {
            PartGap::Recorded(g) => json!({"mm": g, "from": "the nest's record (its spacing check, curves included)"}),
            PartGap::Boxes(g) => json!({"mm": g, "from": "the parts' outer boxes: the sheet has no nest record, so this is on the safe side and too strict for parts that nest into each other's notches"}),
            PartGap::None => json!({"mm": null, "from": "fewer than two parts on the sheet"}),
        }
    }

    /// The answer for an MCP client: each contour with what the model says of it.
    pub fn to_json(&self) -> Value {
        let chains: Vec<Value> = self
            .chains
            .iter()
            .filter(|c| layer_role(&c.layer) != Role::Stock)
            .map(|c| {
                let (role, depth) = match layer_role(&c.layer) {
                    Role::Outline => ("outline", Depth::Through.json()),
                    Role::Feature(d) => ("feature", d.json()),
                    Role::Mount => ("mount", Depth::Through.json()),
                    _ => ("unknown", Value::Null),
                };
                let [w, h] = c.size();
                json!({
                    "id": c.id,
                    "layer": c.layer,
                    "role": role,
                    "depth": depth,
                    "circle_diameter": c.circle(),
                    "size": [w, h],
                    "centre_from_sheet_corner": [(c.min[0] + c.max[0]) / 2.0, (c.min[1] + c.max[1]) / 2.0],
                })
            })
            .collect();
        json!({
            "chains": chains,
            "tools": self.tools.iter().map(|(n, d)| json!({"name": n, "diameter": d, "cutting_data_for": self.cutting.get(n).map(|rows| rows.iter().map(|r| r.material.clone()).collect::<Vec<_>>()).unwrap_or_default()})).collect::<Vec<_>>(),
            "layers": "OUTLINE = part outline, through; THROUGH = through feature; DEPTH_<mm> = that deep from the top; MOUNT = the sheet's hold-down holes; other layers carry no depth from the model",
            "part_gap": self.part_gap_json(),
            "cut_out_tool": "a cut-out of part outlines takes a tool no wider than part_gap.mm, or it cuts into the next part",
        })
    }
}

// ---------------------------------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    MountHoles,
    /// Round holes, cut on the inside of each circle.
    Holes,
    /// Areas cleared to a depth.
    Pocket,
    InsideCutOut,
    /// Parts cut out round their outline, always last.
    CutOut,
}

impl OpKind {
    fn cuts_out(self) -> bool {
        matches!(self, Self::InsideCutOut | Self::CutOut)
    }

    fn stage(self) -> usize {
        match self {
            Self::MountHoles => 0,
            Self::Holes | Self::Pocket | Self::InsideCutOut => 1,
            Self::CutOut => 2,
        }
    }

    fn label(self) -> &'static str {
        match self {
            OpKind::MountHoles => "Mount holes",
            OpKind::Holes => "Holes",
            OpKind::InsideCutOut => "Inside cut-outs",
            OpKind::Pocket => "Pocket",
            OpKind::CutOut => "Cut out",
        }
    }
}

/// A depth a plan may give, for contours whose layer gives none.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum PlanDepth {
    Mm(f64),
    Word(String),
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PlanOp {
    pub kind: OpKind,
    /// A tool of the template, by name.
    pub tool: String,
    /// Contour ids from the features read.
    pub chains: Vec<String>,
    /// Only for contours on a layer with no depth: "through" or mm.
    #[serde(default)]
    pub depth: Option<PlanDepth>,
    /// Cut-outs only: how the parts are held; the settings' `hold.default` when absent.
    #[serde(default)]
    pub hold: Option<HoldKind>,
    /// Through holes and cut-outs only: how far below the sheet this operation cuts, mm; the
    /// settings' `through_allowance` when absent.
    #[serde(default)]
    pub through_allowance_mm: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SheetMode {
    #[default]
    Single,
    #[serde(rename = "router_3_stage")]
    Router3Stage,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SheetPlan {
    /// The nested sheet DXF.
    pub dxf: String,
    /// The job to save; never one that exists.
    pub job: String,
    /// The sheet's size and thickness. Left out: the size comes from the STOCK border and the
    /// thickness from the nest (see [`resolve_sheet`]).
    #[serde(default)]
    pub sheet: Option<Sheet>,
    pub operations: Vec<PlanOp>,
    #[serde(default)]
    pub mode: SheetMode,
    /// The sheet's material, one of [`CAMCRAFT_MATERIALS`]: each op's feed and stepdown (and a
    /// pocket's stepover) come from its tool's `cutting_data` row for it, else the tool's default
    /// row (`unknown`), and it picks the cut-out ramp rule; it's also set as the job's work and
    /// stock material. Absent: each tool's default row and the default ramp. The spindle speed is
    /// the row's for the material where a tool has one, else the tool's own; straight plunges run
    /// at the shop's plunge feed (`sheet.plunge`), else CamCraft's own (300 mm/min).
    #[serde(default)]
    pub material: Option<String>,
}

/// How a plan's cut-out holds its parts.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CutHold {
    One(HoldKind),
    /// Tabs by the part's longest side (the shop's size bands), vacuum past the last band.
    BySize,
}

/// A contour's longest side, mm (its bounding box).
fn longest_side(c: &Chain) -> f64 {
    let [w, h] = c.size();
    w.max(h)
}

/// A contour's shorter side, mm (its bounding box).
fn shorter_side(c: &Chain) -> f64 {
    let [w, h] = c.size();
    w.min(h)
}

/// One operation as it will be built.
#[derive(Clone, Debug, PartialEq)]
pub struct BuiltOp {
    pub name: String,
    pub kind: OpKind,
    pub tool: String,
    pub depth: Depth,
    pub depth_source: &'static str,
    pub chains: Vec<String>,
    /// Cut-outs: how the parts are held, and the tabs on each when tabbed.
    pub hold: Option<HoldKind>,
    pub tabs: Option<u32>,
    /// Through operations: below the sheet, mm, and whether the plan set it.
    pub through: Option<(f64, &'static str)>,
    /// Cut-outs: the ramp they enter with (no lead).
    pub ramp: Option<Ramp>,
    /// The feeds from the tool's cutting data.
    pub feeds: Option<Feeds>,
    /// The straight plunges' feed: the shop's (`sheet.plunge`), else CamCraft's own.
    pub plunge: Option<Plunge>,
    /// Pockets: the contours added to this operation as islands of its pockets, in order.
    pub islands: Vec<String>,
}

impl BuiltOp {
    pub fn json(&self) -> Value {
        let entry = self.ramp.as_ref().map(|r| json!({"entry": "ramp along the cut", "lead": "none", "ramp_angle_deg": r.angle, "ramp_feed_mm_min": r.feed, "from": r.from}));
        let feeds = self.feeds.as_ref().map(|f| json!({"feed_mm_min": f.feed, "stepdown_mm": f.stepdown, "stepover_mm": f.stepover, "from": f.from}));
        let plunge = match &self.plunge {
            Some(p) => json!({"feed_mm_min": p.feed, "from": p.from}),
            None => json!({"feed_mm_min": CAMCRAFT_PLUNGE_FEED, "from": "CamCraft's own: the agent's configuration sets no sheet.plunge"}),
        };
        let mut out = json!({"name": self.name, "kind": self.kind.label(), "tool": self.tool, "depth": self.depth.json(), "depth_source": self.depth_source, "contours": self.chains.len(), "hold": self.hold.map(HoldKind::name), "tabs": self.tabs, "below_sheet_mm": self.through.map(|t| t.0), "below_sheet_source": self.through.map(|t| t.1), "entry": entry, "feeds": feeds, "plunge": plunge});
        if !self.islands.is_empty() {
            out["islands_added"] = json!(self.islands);
        }
        out
    }
}

/// The closed contours on the same layer that lie inside `outer`'s box (touching its wall counts):
/// the island candidates of a pocket. A pocket's boss sits on the pocket's own layer, so it is one of these.
fn islands_inside<'a>(outer: &Chain, all: &'a [Chain]) -> Vec<&'a Chain> {
    all.iter()
        .filter(|q| q.id != outer.id && q.closed && q.layer.eq_ignore_ascii_case(&outer.layer))
        .filter(|q| (0..2).all(|k| q.min[k] >= outer.min[k] - TOL && q.max[k] <= outer.max[k] + TOL))
        .collect()
}

/// The words CamCraft answers when a material is stated a second time: the step then counts as
/// done (a template may already state it) [CamCraft 0.27, run 2026-11-27].
const WORK_MATERIAL_ALREADY: &str = "that workpiece material is already stated";
const STOCK_MATERIAL_ALREADY: &str = "already states that workpiece material";

fn plan_depth(d: &PlanDepth) -> Result<Depth, String> {
    match d {
        PlanDepth::Word(w) if w.eq_ignore_ascii_case("through") => Ok(Depth::Through),
        PlanDepth::Mm(n) if n.is_finite() && *n > 0.0 => Ok(Depth::Blind(*n)),
        _ => Err("a plan `depth` must be \"through\" or a number of mm above 0".into()),
    }
}

/// One depth for all the operation's contours: the model's where the layer gives one, else the plan's.
fn resolve_depth(op: &PlanOp, chains: &[&Chain]) -> Result<(Depth, &'static str), String> {
    let planned = op.depth.as_ref().map(plan_depth).transpose()?;
    let mut model: Option<Depth> = None;
    let mut unknown = false;
    for c in chains {
        let d = match layer_role(&c.layer) {
            Role::Outline | Role::Mount => Depth::Through,
            Role::Feature(d) => d,
            _ => {
                unknown = true;
                continue;
            }
        };
        match model {
            Some(m) if !same_depth(m, d) => return Err(format!("its contours have different depths in the model ({} and {}); split it", depth_text(m), depth_text(d))),
            _ => model = Some(d),
        }
    }
    match (model, planned, unknown) {
        (Some(m), Some(p), _) if !same_depth(m, p) => {
            Err(format!("the plan says {} but the model says {}; the model's depth wins, so take the plan's out", depth_text(p), depth_text(m)))
        }
        (Some(_), None, true) => Err("some of its contours have a depth from the model and some have none; split it".into()),
        (Some(m), _, _) => Ok((m, "model")),
        (None, Some(p), _) => Ok((p, "plan")),
        (None, None, _) => Err("its contours have no depth from the model (their layer isn't OUTLINE, THROUGH or DEPTH_<mm>) and the plan gives none".into()),
    }
}

fn same_depth(a: Depth, b: Depth) -> bool {
    match (a, b) {
        (Depth::Through, Depth::Through) => true,
        (Depth::Blind(x), Depth::Blind(y)) => (x - y).abs() <= TOL,
        _ => false,
    }
}

fn depth_text(d: Depth) -> String {
    match d {
        Depth::Through => "through".into(),
        Depth::Blind(n) => format!("{n} mm"),
    }
}

/// Check a plan against the sheet read, and give the operations and the build steps.
/// Every problem is named, all at once. `route` is the pocket route, already resolved for the
/// CamCraft build; `Auto` is treated as `Circular`.
pub fn plan_steps(plan: &SheetPlan, features: &Features, settings: &SheetSettings, route: PocketRoute) -> Result<(Vec<BuiltOp>, Vec<Value>), Vec<String>> {
    plan_stage(plan, features, settings, route, None)
}

/// One router program: the operations and steps of one stage. `stage` is the stage it cuts
/// (0 = mount holes, 1 = inside, 2 = outside), which picks its job file; a build runs the
/// programs in order and numbers them by their place in the run, so a skipped stage leaves no
/// program and no step.
#[derive(Debug)]
pub struct RouterProgram {
    pub stage: usize,
    pub operations: Vec<BuiltOp>,
    pub steps: Vec<Value>,
}

pub fn router_programs(plan: &SheetPlan, features: &Features, settings: &SheetSettings, route: PocketRoute) -> Result<Vec<RouterProgram>, Vec<String>> {
    let mut programs = Vec::new();
    let mut problems = Vec::new();
    let mut listed = BTreeSet::new();
    for id in plan.operations.iter().flat_map(|op| &op.chains) {
        if !listed.insert(id) {
            problems.push(format!("contour {id} is in more than one operation"));
        }
    }
    let assigned: BTreeSet<_> = plan.operations.iter().flat_map(|op| &op.chains).collect();
    // A pocket takes the islands inside it that the plan leaves out (`plan_stage` adds them and
    // reports them as `islands_added`), so one is not "missing from the plan".
    let by_id: BTreeMap<&str, &Chain> = features.chains.iter().map(|c| (c.id.as_str(), c)).collect();
    let auto_islands: BTreeSet<&str> = plan
        .operations
        .iter()
        .filter(|op| op.kind == OpKind::Pocket)
        .flat_map(|op| op.chains.iter().filter_map(|id| by_id.get(id.as_str()).copied()))
        .filter(|c| c.closed && matches!(layer_role(&c.layer), Role::Feature(Depth::Blind(_))))
        .flat_map(|p| islands_inside(p, &features.chains))
        .filter(|q| !assigned.contains(&q.id))
        .map(|q| q.id.as_str())
        .collect();
    for chain in &features.chains {
        if layer_role(&chain.layer) != Role::Stock && !assigned.contains(&chain.id) && !auto_islands.contains(chain.id.as_str()) {
            problems.push(format!("contour {} on {} is missing from the plan", chain.id, chain.layer));
        }
    }
    if plan.operations.is_empty() {
        problems.push("the plan has no operations".into());
    }
    for stage in 0..3 {
        let mut stage_plan = plan.clone();
        stage_plan.operations.retain(|op| op.kind.stage() == stage);
        if stage_plan.operations.is_empty() {
            // A stage the plan gives no operations for is skipped, not refused: a nest of plain
            // parts has no inside program, and a nest with no mounting holes has no first one.
            continue;
        }
        match plan_stage(&stage_plan, features, settings, route, Some(stage)) {
            Ok((operations, steps)) => programs.push(RouterProgram { stage, operations, steps }),
            Err(errors) => problems.extend(errors.into_iter().map(|error| format!("program {}: {error}", stage + 1))),
        }
    }
    if problems.is_empty() { Ok(programs) } else { Err(problems) }
}

/// The setup instructions use the same contour IDs and sheet coordinates as the feature read.
/// `programs` are the built programs in run order, each with its stage and its job file. The steps
/// are numbered in run order, so a skipped stage leaves no step and the programs renumber.
pub fn router_setup_sheet(features: &Features, programs: &[(usize, std::path::PathBuf)]) -> String {
    let name = |stage: usize| {
        programs
            .iter()
            .find(|(s, _)| *s == stage)
            .map(|(_, p)| p.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_owned())
            .unwrap_or_default()
    };
    let number = |stage: usize| programs.iter().position(|(s, _)| *s == stage).map_or(0, |i| i + 1);
    let has = |stage: usize| programs.iter().any(|(s, _)| *s == stage);
    let mounts = features.chains.iter().filter(|c| layer_role(&c.layer) == Role::Mount).count();
    let mut text = String::from("# Router programs\n\n");
    let mut step = 0usize;
    let mut say = |line: String| {
        step += 1;
        format!("{step}. {line}\n")
    };
    if has(0) {
        text.push_str(&say(format!("Run program {} — {}.", number(0), name(0))));
        text.push_str(&say(format!("Screw the sheet down through the {mounts} mounting holes.")));
    }
    if has(1) {
        text.push_str(&say(format!("Run program {} — {}.", number(1), name(1))));
        text.push_str(&say("Clear any retained inside slugs and screw each part down through its inside cuts. Verify each screw and clamp clears the outside toolpath.".to_string()));
        let outlines: Vec<_> = features.chains.iter().filter(|c| layer_role(&c.layer) == Role::Outline).collect();
        let contains = |outer: &Chain, inner: &Chain| (0..2).all(|axis| {
            outer.min[axis] < inner.min[axis] && inner.max[axis] < outer.max[axis]
        });
        for outline in &outlines {
            let candidates = features.chains.iter().filter(|c| {
                layer_role(&c.layer) == Role::Feature(Depth::Through)
                    && contains(outline, c)
                    && outlines.iter().filter(|other| contains(other, c)).count() == 1
            }).map(|c| c.id.as_str()).collect::<Vec<_>>();
            let cuts = if candidates.is_empty() { "confirm hold-down on this part".to_string() } else { candidates.join(", ") };
            text.push_str(&format!("   - Outline {} — {cuts}\n", outline.id));
        }
    }
    if has(2) {
        let run = if has(1) { format!("After every part is secure, run program {} — {}.", number(2), name(2)) } else { format!("Run program {} — {}.", number(2), name(2)) };
        text.push_str(&say(run));
    }
    text
}

fn plan_stage(
    plan: &SheetPlan, features: &Features, settings: &SheetSettings, route: PocketRoute, stage: Option<usize>,
) -> Result<(Vec<BuiltOp>, Vec<Value>), Vec<String>> {
    let pocket_route = route == PocketRoute::Pocket;
    let Some(sheet) = plan.sheet else {
        return Err(vec!["the plan has no sheet. Resolve the sheet before the plan is checked.".into()]);
    };
    let mut problems: Vec<String> = Vec::new();
    if let Err(e) = sheet.check() {
        problems.push(e);
    }
    let missing = settings.missing();
    if !missing.is_empty() {
        problems.push(format!("the agent's configuration lacks {} (shop values have no default)", missing.join(", ")));
    }
    if plan.operations.is_empty() {
        problems.push("the plan has no operations".into());
    }
    if let Some(p) = plan.material.as_deref().filter(|m| !m.trim().is_empty()).and_then(|m| material_problem(m, "the plan's material")) {
        problems.push(p);
    }
    let by_id: BTreeMap<&str, &Chain> = features.chains.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut used: BTreeSet<&str> = BTreeSet::new();
    let mut ops: Vec<BuiltOp> = Vec::new();
    // Holes, then pockets, then cut-outs: a part is never cut free before its features are made.
    let mut order: Vec<(usize, &PlanOp)> = plan.operations.iter().enumerate().collect();
    order.sort_by_key(|(i, op)| (op.kind, *i));
    let mut count: BTreeMap<OpKind, usize> = BTreeMap::new();
    let mut inside_count = 0usize;
    // Which operation (by plan index) holds each listed contour, for the island rule.
    let mut owner: BTreeMap<&str, usize> = BTreeMap::new();
    for (j, op) in plan.operations.iter().enumerate() {
        for id in &op.chains {
            owner.entry(id.as_str()).or_insert(j);
        }
    }
    for (i, op) in order {
        let at = format!("operation {} ({})", i + 1, op.kind.label());
        let mut bad = |p: String| problems.push(format!("{at}: {p}"));
        let tool_d = features.tools.get(&op.tool).copied();
        if tool_d.is_none() {
            bad(format!("the template has no tool \"{}\" (it has: {})", op.tool, features.tools.keys().cloned().collect::<Vec<_>>().join(", ")));
        }
        if op.chains.is_empty() {
            bad("it names no contours".into());
            continue;
        }
        let mut chains: Vec<&Chain> = Vec::new();
        for id in &op.chains {
            match by_id.get(id.as_str()) {
                None => bad(format!("there is no contour {id} on the sheet")),
                Some(c) if layer_role(&c.layer) == Role::Stock => bad("the sheet border (STOCK) is never machined".into()),
                Some(c) if !c.closed && stage.is_some() => bad(format!("contour {id} on {} is open", c.layer)),
                Some(c) if !used.insert(c.id.as_str()) => bad(format!("contour {id} is in more than one operation")),
                Some(c) => chains.push(c),
            }
        }
        for c in &chains {
            let role = layer_role(&c.layer);
            let allowed = match (stage, op.kind) {
                (Some(0), OpKind::MountHoles) => role == Role::Mount,
                (Some(1), OpKind::Holes) => matches!(role, Role::Feature(_)),
                (Some(1), OpKind::Pocket) => matches!(role, Role::Feature(Depth::Blind(_))),
                (Some(1), OpKind::InsideCutOut) => role == Role::Feature(Depth::Through),
                (Some(2), OpKind::CutOut) => role == Role::Outline,
                (None, OpKind::MountHoles | OpKind::InsideCutOut) => false,
                (None, _) => role != Role::Mount,
                _ => false,
            };
            if !allowed {
                bad(format!("contour {} on {} is not allowed in {}", c.id, c.layer, op.kind.label()));
            }
        }
        // The island rule (a pocket's boss is a second contour inside it, on its layer). An island
        // is cut with its pocket, so it must be in the same operation: an island not listed here is
        // added to this operation, and one that another operation holds is refused by name.
        let mut added: Vec<&Chain> = Vec::new();
        let mut island_ids: BTreeSet<&str> = BTreeSet::new();
        // (pocket, island) for each island candidate of a listed pocket.
        let mut pairs: Vec<(&str, &str)> = Vec::new();
        if op.kind == OpKind::Pocket {
            for p in chains.iter().filter(|c| c.closed && matches!(layer_role(&c.layer), Role::Feature(Depth::Blind(_)))) {
                for q in islands_inside(p, &features.chains) {
                    match owner.get(q.id.as_str()).copied() {
                        Some(j) if j != i => {
                            let other = plan.operations.get(j).map_or("another", |o| o.kind.label());
                            bad(format!(
                                "contour {} lies inside pocket contour {} of this operation, but operation {} ({other}) has it. Put an island in its pocket's operation.",
                                q.id,
                                p.id,
                                j + 1
                            ));
                        }
                        // Listed here already, or added by an earlier pocket of this operation.
                        Some(_) => {}
                        None => {
                            owner.insert(q.id.as_str(), i);
                            added.push(q);
                        }
                    }
                    island_ids.insert(q.id.as_str());
                    pairs.push((p.id.as_str(), q.id.as_str()));
                }
            }
        }
        for c in &chains {
            match op.kind {
                OpKind::MountHoles => match (c.circle(), tool_d) {
                    (None, _) => bad(format!("mount hole {} isn't a circle", c.id)),
                    (Some(d), Some(t)) if d <= t + TOL => bad(format!("mount hole {} is {d:.3} mm; select a smaller end mill for helical milling", c.id)),
                    _ => {}
                },
                OpKind::Holes => match (c.circle(), tool_d) {
                    (None, _) => bad(format!("contour {} isn't a circle", c.id)),
                    (Some(d), Some(t)) if d <= t + TOL => bad(format!("hole {} is {d:.3} mm, no wider than the {t:.3} mm tool; it needs a drill or a smaller tool", c.id)),
                    (Some(d), Some(t)) if stage == Some(1) && layer_role(&c.layer) == Role::Feature(Depth::Through) && d > 2.0 * t =>
                        bad(format!("hole {} leaves a slug; use inside_cut_out and specify how it is held", c.id)),
                    _ => {}
                },
                OpKind::InsideCutOut => {
                    if tool_d.is_some_and(|t| shorter_side(c) <= t + TOL) {
                        bad(format!("inside cut-out {} is no wider than the tool", c.id));
                    }
                }
                OpKind::CutOut => match layer_role(&c.layer) {
                    Role::Feature(Depth::Blind(_)) => bad(format!("contour {} is a blind feature (layer {}); pocket it", c.id, c.layer)),
                    Role::Unknown => bad(format!(
                        "contour {} is on layer {}, so the agent can't tell a part outline from an inside cut-out; a cut-out takes OUTLINE and THROUGH contours only",
                        c.id, c.layer
                    )),
                    _ => {}
                },
                OpKind::Pocket if layer_role(&c.layer) == Role::Outline => bad(format!("contour {} is a part outline; pocket its features", c.id)),
                // An island is not a pocket outline: no round or width check.
                OpKind::Pocket if island_ids.contains(c.id.as_str()) => {}
                // The pocket route: one 2D Pocket takes the picked contours, so only the width is
                // checked (the shorter side of a contour's box, or a circle's diameter).
                OpKind::Pocket if pocket_route => {
                    let w = c.circle().unwrap_or_else(|| shorter_side(c));
                    if let Some(t) = tool_d.filter(|t| w <= t + TOL) {
                        bad(format!("pocket {} is {w:.3} mm across, no wider than the {t:.3} mm tool", c.id));
                    }
                }
                // The circular route [run 2026-11-25]: one Circular op per round pocket. It cuts a
                // whole circle, so a round pocket with an island would lose the island.
                OpKind::Pocket => match (c.circle(), tool_d) {
                    (None, _) => bad(format!(
                        "contour {} isn't round. The circular pocket route takes only round pockets. Set sheet.pockets to \"pocket\" on CamCraft 0.29.0 or later.",
                        c.id
                    )),
                    (Some(d), Some(t)) if d <= t + TOL => bad(format!("pocket {} is {d:.3} mm, no wider than the {t:.3} mm tool", c.id)),
                    (Some(_), _) => {
                        if let Some(island) = pairs.iter().find(|(p, _)| *p == c.id.as_str()).map(|(_, q)| *q) {
                            bad(format!(
                                "pocket {} has an island ({island}). A Circular operation would cut it away. Set sheet.pockets to \"pocket\" on CamCraft 0.29.0 or later.",
                                c.id
                            ));
                        }
                    }
                },
            }
        }
        // A bit cutting round a part outline takes its width of material outside the part: wider
        // than the gap the nest left, it cuts into the next part (2026-11-27). Inside cut-outs
        // (THROUGH) aren't between parts, so they don't count here.
        if let (OpKind::CutOut, Some(t)) = (op.kind, tool_d)
            && chains.iter().any(|c| layer_role(&c.layer) == Role::Outline)
        {
            let need = t + NEST_GAP_ALLOWANCE_MM;
            let nest_again = format!("nest the sheet again with part spacing of at least {need:.3} mm ({:.3} in), or use a narrower tool", need / 25.4);
            match features.part_gap() {
                PartGap::Recorded(g) if t > g + 1e-9 => bad(format!(
                    "the {t:.3} mm tool \"{}\" is wider than the {g:.3} mm the nest left between parts, so it would cut into the next part: {nest_again}",
                    op.tool
                )),
                // Overlapping boxes are parts that nest into each other's notches: their real gap
                // may be wide enough, but only the nest's record can say so.
                PartGap::Boxes(g) if g <= 1e-9 => bad(format!(
                    "the sheet doesn't record the gap its nest left between parts (it wasn't nested by this PDM, was nested by a PDM server without the gap record, or was changed since), and two parts nest into each other's outer boxes, so the gap can't be checked from the outlines alone: nest the sheet again in this PDM (it records the gap it checked), with part spacing of at least {need:.3} mm ({:.3} in) for the {t:.3} mm tool \"{}\"",
                    need / 25.4,
                    op.tool
                )),
                PartGap::Boxes(g) if t > g + 1e-9 => bad(format!(
                    "the sheet doesn't record the gap its nest left between parts (it wasn't nested by this PDM, was nested by a PDM server without the gap record, or was changed since), and by their outer boxes two parts are only {g:.3} mm apart, less than the {t:.3} mm tool \"{}\": {nest_again}",
                    op.tool
                )),
                _ => {}
            }
        }
        // A cut-out's hold: the plan's for all its parts; else tabs by size when the shop has size
        // bands; else the shop default.
        let rule = if op.kind.cuts_out() {
            op.hold.map(CutHold::One).or_else(|| {
                if stage == Some(2) {
                    Some(CutHold::One(HoldKind::ScrewedThroughInsideCuts))
                } else if !settings.hold.by_size.is_empty() {
                    Some(CutHold::BySize)
                } else {
                    settings.hold.default.map(CutHold::One)
                }
            })
        } else {
            if op.hold.is_some() {
                bad("only a cut-out takes `hold`".into());
            }
            None
        };
        match (op.kind, rule) {
            (kind, None) if kind.cuts_out() => {
                bad("say how the parts are held: `hold` = \"vacuum\", \"tabs\" or \"onion_skin\" (no sheet.hold.default or by_size is set)".into())
            }
            (_, Some(CutHold::One(HoldKind::Tabs))) if settings.hold.tab_size.is_none() || settings.hold.tab_count.is_none() => {
                bad("tabs were asked for, but the agent's configuration lacks sheet.hold.tabs width, height or count".into())
            }
            (_, Some(CutHold::BySize)) if settings.hold.tab_size.is_none() => {
                bad("tabs by size need sheet.hold.tabs width and height in the agent's configuration".into())
            }
            (_, Some(CutHold::One(HoldKind::OnionSkin))) if settings.hold.onion_skin.is_none() => {
                bad("an onion skin was asked for, but the agent's configuration has no sheet.hold.onion_skin".into())
            }
            _ => {}
        }
        let (depth, source) = match resolve_depth(op, &chains) {
            Ok(d) => d,
            Err(e) => {
                bad(e);
                continue;
            }
        };
        match (op.kind, depth) {
            (kind, Depth::Blind(_)) if kind.cuts_out() => bad("a cut-out goes through; its depth must be through".into()),
            (OpKind::Pocket, Depth::Through) => bad("a pocket has a floor; a through area is a cut-out of a feature (use holes, or THROUGH contours in a cut-out)".into()),
            (_, Depth::Blind(d)) if d >= sheet.thickness - TOL => bad(format!("{d} mm is not less than the {} mm sheet", sheet.thickness)),
            _ => {}
        }
        let through = match (depth, op.through_allowance_mm, settings.through_allowance) {
            (Depth::Blind(_), Some(_), _) => {
                bad("`through_allowance_mm` is only for through cuts; this one is blind".into());
                None
            }
            (Depth::Blind(_), None, _) => None,
            (Depth::Through, Some(a), _) if !(0.0..=MAX_THROUGH_MM).contains(&a) => {
                bad(format!("`through_allowance_mm` is {a}; it must be from 0 to {MAX_THROUGH_MM} mm"));
                None
            }
            (Depth::Through, Some(a), _) => Some((a, "plan")),
            (Depth::Through, None, Some(a)) => Some((a, "settings")),
            // Missing settings are named once, above.
            (Depth::Through, None, None) => None,
        };
        // A cut-out ramps in along the cut, with no lead [decided 2026-11-27]; the angle is the shop's.
        let ramp = match op.kind {
            kind if kind.cuts_out() => {
                let r = settings.cut_out.ramp_for(plan.material.as_deref(), &op.tool);
                if r.is_none() {
                    bad(format!(
                        "no ramp angle for a cut-out with \"{}\"{}: set sheet.cut_out.ramp_angle, or a rule in sheet.cut_out.ramps, in the agent's configuration (a shop value)",
                        op.tool,
                        plan.material.as_deref().map(|m| format!(" on {m}")).unwrap_or_default()
                    ));
                }
                r
            }
            _ => None,
        };
        // Feeds from the shop's tool library, never CamCraft's operation defaults.
        let feeds = feeds_for(features.cutting.get(&op.tool).map(Vec::as_slice).unwrap_or_default(), &op.tool, plan.material.as_deref());
        if feeds.is_none() && tool_d.is_some() {
            bad(format!(
                "the template's tool \"{}\" has no cutting data (feeds) for {}, nor a default row: add them in CamCraft's tool library; without them CamCraft would cut at its own 1200 mm/min",
                op.tool,
                plan.material.as_deref().unwrap_or("any material")
            ));
        }
        // Straight plunges at the shop's feed for this bit and material, never faster than its cut.
        let plunge = settings.plunge.plunge_for(plan.material.as_deref(), &op.tool);
        if let (Some(p), Some(f)) = (&plunge, &feeds)
            && p.feed > f.feed + 1e-9
        {
            bad(format!(
                "the plunge feed of {:.0} mm/min ({}) is faster than \"{}\"'s cut feed of {:.0} mm/min ({}): set a slower plunge for this bit, with a rule naming it in sheet.plunge.rules",
                p.feed, p.from, op.tool, f.feed, f.from
            ));
        }
        let built = |name: String, chains: &[&Chain], hold: Option<HoldKind>, tabs: Option<u32>| BuiltOp {
            name,
            kind: op.kind,
            tool: op.tool.clone(),
            depth,
            depth_source: source,
            chains: chains.iter().map(|c| c.id.clone()).collect(),
            hold,
            tabs,
            through,
            ramp: ramp.clone(),
            feeds: feeds.clone(),
            plunge: plunge.clone(),
            islands: Vec::new(),
        };
        let Some(rule) = rule.filter(|_| op.kind.cuts_out()) else {
            let n = count.entry(op.kind).or_insert(0);
            *n += 1;
            let mut made = built(format!("{} {}", op.kind.label(), n), &chains, None, None);
            made.islands = added.iter().map(|c| c.id.clone()).collect();
            ops.push(made);
            continue;
        };
        // Inside cut-outs (THROUGH) first, all before any part is cut free; they are scrap, cut
        // fully through. Then the parts, smallest first [decided 2026-11-26], one operation per hold.
        let (inside, mut outlines): (Vec<&Chain>, Vec<&Chain>) = chains.iter().copied().partition(|c| stage.is_none() && layer_role(&c.layer) != Role::Outline);
        outlines.sort_by(|a, b| longest_side(a).total_cmp(&longest_side(b)));
        if !inside.is_empty() {
            inside_count += 1;
            ops.push(built(format!("Inside cut-outs {inside_count}"), &inside, Some(HoldKind::Vacuum), None));
        }
        let mut groups: Vec<(Option<u32>, Vec<&Chain>)> = Vec::new();
        for c in outlines {
            let tabs = match rule {
                CutHold::BySize => settings.hold.tabs_for(longest_side(c), shorter_side(c)),
                CutHold::One(HoldKind::Tabs) => settings.hold.tab_count,
                CutHold::One(_) => None,
            };
            match groups.iter_mut().find(|(t, _)| *t == tabs) {
                Some((_, g)) => g.push(c),
                None => groups.push((tabs, vec![c])),
            }
        }
        for (tabs, group) in groups {
            let hold = match (rule, tabs) {
                (_, Some(_)) => HoldKind::Tabs,
                (CutHold::One(h), None) => h,
                (CutHold::BySize, None) => HoldKind::Vacuum,
            };
            let n = count.entry(op.kind).or_insert(0);
            *n += 1;
            ops.push(built(format!("{} {}", op.kind.label(), n), &group, Some(hold), tabs));
        }
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let (Some(zero), Some(_), Some(coolant)) = (&settings.zero, settings.through_allowance, &settings.coolant) else {
        return Err(vec!["the sheet settings are incomplete".into()]);
    };
    // The tool library's feeds for this material (or the tool's default row), set on every
    // operation: `stepover` only where the kind has one. Then the shop's plunge feed.
    let set_feeds = |params: &mut Value, op: &BuiltOp, stepover: bool| {
        if let Some(f) = &op.feeds {
            params["feed"] = json!(f.feed);
            if let Some(d) = f.stepdown {
                params["stepdown"] = json!(d);
            }
            if let (true, Some(o)) = (stepover, f.stepover) {
                params["stepover"] = json!(o);
            }
        }
        if let Some(p) = &op.plunge {
            params["plunge_feed"] = json!(p.feed);
        }
    };
    let mut steps = placing_steps(Path::new(&plan.dxf), &sheet);
    steps.push(json!({"tool": "set_wcs", "args": {"stock_point": zero}}));
    for op in &ops {
        let top = json!({"reference": "top_of_stock", "offset": 0});
        if let (OpKind::Pocket, Depth::Blind(d)) = (op.kind, op.depth) {
            if pocket_route {
                // One 2D Pocket on all the operation's contours, islands included, as the 2D Contour
                // steps below are built.
                let mut params = json!({"top_z": top.clone(), "bottom_z": {"reference": "top_of_stock", "offset": -d}});
                set_feeds(&mut params, op, true);
                steps.push(json!({"tool": "add_operation", "args": {"kind": "pocket", "name": op.name, "source": PROFILE, "tool": op.tool, "params": params}}));
                let picks: Vec<Value> = op.chains.iter().chain(op.islands.iter()).map(|id| json!({"id": id, "model": PROFILE})).collect();
                steps.push(json!({"tool": "set_operation_geometry", "args": {"operation": op.name, "picks": picks}}));
                steps.push(json!({"tool": "set_operation_coolant", "args": {"name": op.name, "coolant": coolant}}));
                continue;
            }
            // One Circular operation for each round pocket: its centre (world, as placed) and radius.
            for (k, id) in op.chains.iter().enumerate() {
                let Some(c) = by_id.get(id.as_str()) else { return Err(vec![format!("{}: contour {id} went missing", op.name)]) };
                let name = if op.chains.len() == 1 { op.name.clone() } else { format!("{} #{}", op.name, k + 1) };
                let centre = [(c.min[0] + c.max[0]) / 2.0, (c.min[1] + c.max[1]) / 2.0];
                let radius = (c.max[0] - c.min[0]) / 2.0;
                let mut params = json!({"center": centre, "radius": radius, "top_z": top.clone(), "bottom_z": {"reference": "top_of_stock", "offset": -d}});
                set_feeds(&mut params, op, true);
                steps.push(json!({"tool": "add_operation", "args": {"kind": "circular", "name": name, "source": "stock", "tool": op.tool, "params": params}}));
                steps.push(json!({"tool": "set_operation_coolant", "args": {"name": name, "coolant": coolant}}));
            }
            continue;
        }
        let below = op.through.map(|t| t.0).unwrap_or(0.0);
        let through_bottom = json!({"reference": "bottom_of_stock", "offset": -below});
        if op.kind == OpKind::MountHoles {
            let tool = features.tools[&op.tool];
            for (index, id) in op.chains.iter().enumerate() {
                let c = by_id[id.as_str()];
                let radius = c.size()[0] / 2.0;
                let center = [(c.min[0] + c.max[0]) / 2.0, (c.min[1] + c.max[1]) / 2.0];
                let name = format!("{} #{}", op.name, index + 1);
                let mut params = json!({
                    "center": center, "radius": radius, "top_z": top, "bottom_z": through_bottom,
                    "entry": "helix", "helix_radius": (radius - tool / 2.0) / 2.0,
                });
                set_feeds(&mut params, op, true);
                steps.push(json!({"tool": "add_operation", "args": {"kind": "circular", "name": name, "source": "stock", "tool": op.tool, "params": params}}));
                steps.push(json!({"tool": "set_operation_coolant", "args": {"name": name, "coolant": coolant}}));
            }
            continue;
        }
        let (kind, side, mut params) = match (op.kind, op.depth) {
            (OpKind::Pocket, Depth::Blind(_)) => continue,
            (OpKind::Holes, Depth::Blind(d)) => ("contour", Some("inside"), json!({"side": "inside", "top_z": top, "bottom_z": {"reference": "top_of_stock", "offset": -d}})),
            (OpKind::Holes, Depth::Through) => ("contour", Some("inside"), json!({"side": "inside", "top_z": top, "bottom_z": through_bottom})),
            // A cut-out goes round the outline, through; its THROUGH features (inside cut-outs) on the inside.
            (OpKind::CutOut, _) => ("contour", None, json!({"side": if stage == Some(2) { "outside" } else { "auto" }, "top_z": top, "bottom_z": through_bottom})),
            (OpKind::InsideCutOut, _) => ("contour", Some("inside"), json!({"side": "inside", "top_z": top, "bottom_z": through_bottom})),
            (OpKind::MountHoles, _) => unreachable!(),
            (OpKind::Pocket, Depth::Through) => return Err(vec![format!("{}: a pocket can't be through", op.name)]),
        };
        if op.kind.cuts_out() {
            // In along the cut on a ramp, no lead: the bit never leaves its own path, so the gap
            // the nest left between parts is all it needs (see `CutOutSettings`).
            let Some(ramp) = &op.ramp else { return Err(vec![format!("{}: no ramp", op.name)]) };
            let mut approach = json!({"ramp_angle": ramp.angle});
            if let Some(f) = ramp.feed {
                approach["ramp_feed"] = json!(f);
            }
            params["lead"] = json!("none");
            params["entry"] = json!("ramp");
            params["links"] = json!({"approach": approach});
            match (op.hold, op.tabs, settings.hold.tab_size, settings.hold.onion_skin) {
                // The vacuum table alone: fully through, as a hole is.
                (Some(HoldKind::Vacuum | HoldKind::ScrewedThroughInsideCuts), _, _, _) => {}
                (Some(HoldKind::Tabs), Some(count), Some((width, height)), _) => {
                    params["tab_count"] = json!(count);
                    params["tab_width"] = json!(width);
                    params["tab_height"] = json!(height);
                }
                (Some(HoldKind::OnionSkin), _, _, Some(skin)) => params["bottom_z"] = json!({"reference": "bottom_of_stock", "offset": skin}),
                _ => return Err(vec![format!("{}: no usable hold", op.name)]),
            }
        }
        set_feeds(&mut params, op, false);
        steps.push(json!({"tool": "add_operation", "args": {"kind": kind, "name": op.name, "source": PROFILE, "tool": op.tool, "params": params}}));
        let picks: Vec<Value> = op
            .chains
            .iter()
            .map(|id| {
                let side = side.unwrap_or_else(|| if by_id.get(id.as_str()).is_some_and(|c| layer_role(&c.layer) == Role::Outline) { "outside" } else { "inside" });
                match kind {
                    "contour" => json!({"id": id, "model": PROFILE, "side": side}),
                    _ => json!({"id": id, "model": PROFILE}),
                }
            })
            .collect();
        steps.push(json!({"tool": "set_operation_geometry", "args": {"operation": op.name, "picks": picks}}));
        steps.push(json!({"tool": "set_operation_coolant", "args": {"name": op.name, "coolant": coolant}}));
    }
    // The sheet's material, after the operations, as the document's and the stock's. Where a tool
    // has a row naming it, stating the work material re-seeds each operation's feed and stepdown
    // and the spindle speed from that row (the values the agent set, and the row's rpm); the
    // plunge feed is kept [CamCraft 0.27, run 2026-11-27]. The plan's word was checked above.
    if let Some(m) = plan.material.as_deref().map(|m| m.trim().to_ascii_lowercase()).filter(|m| !m.is_empty()) {
        steps.push(json!({"tool": "set_work_material", "args": {"material": m}, "already_ok": WORK_MATERIAL_ALREADY}));
        steps.push(json!({"tool": "set_stock_material", "args": {"material": m}, "already_ok": STOCK_MATERIAL_ALREADY}));
    }
    Ok((ops, steps))
}

// ---------------------------------------------------------------------------------------------
// The sheet's size and thickness from the nest (TK2)
// ---------------------------------------------------------------------------------------------

/// What a pulled sheet's `Sheet N.nest` says (`Sheet N.nest.json` for a pull before 2026-12-08),
/// written beside `Sheet N.dxf` by `pdm_nest_sheet_pull` (F1).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct NestSidecar {
    pub nest: String,
    pub name: String,
    pub sheet: u32,
    pub thickness_mm: Option<f64>,
    pub material: Option<String>,
    /// The mounting (hold-down) holes the nest placed on the sheet (the sheet DXF's `MOUNT`
    /// layer) and the clearance they achieved; `None` when the nest placed none (or the pull
    /// predates the field).
    #[serde(default)]
    pub mount: Option<SheetMount>,
}

/// The sheet's mounting holes from its `Sheet N.nest` sidecar, in stock coordinates (mm).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SheetMount {
    /// The outside cutter diameter allowed by the mounting-hole placement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outside_tool_diameter_mm: Option<f64>,
    pub holes: Vec<SheetMountHole>,
    /// The least distance (mm) of a hole centre to any part `OUTLINE`; `None` when no hole was
    /// placed.
    pub achieved_clearance_mm: Option<f64>,
    /// Whether the sheet had room for the requested holes.
    pub enough_room: bool,
    /// When the ask could not be met, what that is.
    pub note: Option<String>,
}

/// One mounting hole, in the sheet's stock coordinates (mm).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct SheetMountHole {
    pub x: f64,
    pub y: f64,
    /// The hole's diameter, mm.
    pub diameter_mm: f64,
}

/// The extent of the STOCK border so far: (min x, max x, min y, max y), mm.
type Extent = (f64, f64, f64, f64);

/// Grow the extent by `points` when `layer` is STOCK. The points are emptied either way.
fn add_stock_points(extent: &mut Option<Extent>, layer: &str, points: &mut Vec<(f64, f64)>) {
    if layer.eq_ignore_ascii_case("STOCK") {
        for &(x, y) in points.iter() {
            *extent = Some(match *extent {
                None => (x, x, y, y),
                Some((x0, x1, y0, y1)) => (x0.min(x), x1.max(x), y0.min(y), y1.max(y)),
            });
        }
    }
    points.clear();
}

/// The length and width, mm, of the STOCK border in a sheet DXF's ENTITIES: the extent of every
/// point (group codes 10 and 20) of each entity on layer `STOCK`, and a LINE's end point (11 and
/// 21). `Err` when there is none.
pub fn stock_size_from_dxf(text: &str) -> Result<(f64, f64), String> {
    let mut lines = text.lines().map(str::trim);
    let mut extent: Option<Extent> = None;
    let mut in_entities = false;
    let mut section_name_next = false;
    let mut entity = String::new();
    let mut layer = String::new();
    let mut points: Vec<(f64, f64)> = Vec::new();
    let mut start_x: Option<f64> = None;
    let mut end_x: Option<f64> = None;
    while let (Some(code), Some(value)) = (lines.next(), lines.next()) {
        let Ok(code) = code.parse::<u32>() else { continue };
        let number = value.parse::<f64>().ok();
        match code {
            // A new entity or section. The entity before it ends here, so its points count now.
            0 => {
                add_stock_points(&mut extent, &layer, &mut points);
                layer.clear();
                start_x = None;
                end_x = None;
                entity = value.to_string();
                section_name_next = value == "SECTION";
                if value == "ENDSEC" {
                    in_entities = false;
                }
            }
            2 if section_name_next => {
                in_entities = value == "ENTITIES";
                section_name_next = false;
            }
            8 if in_entities => layer = value.to_string(),
            10 if in_entities => start_x = number,
            20 if in_entities => {
                if let (Some(x), Some(y)) = (start_x.take(), number) {
                    points.push((x, y));
                }
            }
            11 if in_entities && entity == "LINE" => end_x = number,
            21 if in_entities && entity == "LINE" => {
                if let (Some(x), Some(y)) = (end_x.take(), number) {
                    points.push((x, y));
                }
            }
            _ => {}
        }
    }
    add_stock_points(&mut extent, &layer, &mut points);
    match extent {
        Some((x0, x1, y0, y1)) => Ok((x1 - x0, y1 - y0)),
        None => Err("the sheet has no STOCK border".into()),
    }
}

/// The sidecar beside `dxf` and what it says: `<stem>.nest`, else `<stem>.nest.json` (see
/// [`pdm_agent_core::cam::nest_sidecar_beside`]). `None` when neither is there, or the one found is
/// unreadable.
fn nest_sidecar_at(dxf: &Path) -> Option<(PathBuf, NestSidecar)> {
    let path = pdm_agent_core::cam::nest_sidecar_beside(dxf)?;
    let side = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    Some((path, side))
}

/// What the sidecar beside `dxf` says: `<stem>.nest`, else `<stem>.nest.json`. `None` when
/// neither is there, or the one found is unreadable.
pub fn nest_sidecar(dxf: &Path) -> Option<NestSidecar> {
    nest_sidecar_at(dxf).map(|(_, side)| side)
}

/// The sheet a sheet job uses, and a note of where each value came from (see the spec's TK2).
/// `given` is the plan's sheet, if the plan has one. The size comes from the STOCK border; the
/// thickness comes from the nest, else from the plan.
pub fn resolve_sheet(dxf: &Path, given: Option<&Sheet>) -> Result<(Sheet, Value), String> {
    let bytes = std::fs::read(dxf).map_err(|e| format!("{}: {e}", dxf.display()))?;
    let (length, width) = stock_size_from_dxf(&String::from_utf8_lossy(&bytes))?;
    if let Some(g) = given.filter(|g| (g.length - length).abs() > TOL || (g.width - width).abs() > TOL) {
        return Err(format!(
            "the plan's sheet is {:.3} x {:.3} mm, but the sheet's STOCK border is {length:.3} x {width:.3} mm: the nest is for another sheet size",
            g.length, g.width
        ));
    }
    let side = nest_sidecar_at(dxf);
    let nest_thickness = side.as_ref().and_then(|(_, s)| s.thickness_mm);
    let side_name = side.as_ref().and_then(|(path, _)| path.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (thickness, thickness_from) = match (nest_thickness, given) {
        (Some(n), Some(g)) if (n - g.thickness).abs() > TOL => {
            return Err(format!("the plan's thickness is {:.3} mm, but the nest says {n:.3} mm: check which one is right", g.thickness));
        }
        (Some(n), _) => (n, format!("the nest ({side_name})")),
        (None, Some(g)) => (g.thickness, "the plan".to_string()),
        (None, None) => {
            return Err("no sheet thickness: give sheet.thickness, or pull the sheet with pdm_nest_sheet_pull so the nest's thickness comes with it".into());
        }
    };
    let note = json!({
        "length_mm": length,
        "width_mm": width,
        "thickness_mm": thickness,
        "size_from": "the STOCK border",
        "thickness_from": thickness_from,
    });
    Ok((Sheet { length, width, thickness }, note))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const SHEET: Sheet = Sheet { length: 2438.4, width: 1219.2, thickness: 19.0 };

    fn chain(id: &str, layer: &str, min: [f64; 2], max: [f64; 2], primitives: u64, length: f64) -> Value {
        json!({"id": id, "layer": layer, "closed": true, "primitives": primitives, "length": length, "bounds": {"min": [min[0], min[1], 19], "max": [max[0], max[1], 19]}})
    }

    fn circle(id: &str, layer: &str, cx: f64, cy: f64, d: f64) -> Value {
        chain(id, layer, [cx - d / 2.0, cy - d / 2.0], [cx + d / 2.0, cy + d / 2.0], 1, std::f64::consts::PI * d)
    }

    fn features() -> Features {
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}, {"name": "3/8 Flat", "definition": {"diameter": 9.525, "cutting_data": [{"material": "unknown", "feed": 5080}]}}],
            "profile": {"chains": {"closed": 9, "open": 0, "rejected": 0}},
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:outA", "OUTLINE", [-1200.0, -600.0], [-600.0, -200.0], 8, 2000.0),
                circle("sketch_chain:h35", "THROUGH", -1100.0, -400.0, 35.0),
                circle("sketch_chain:h5", "THROUGH", -1000.0, -400.0, 5.0),
                circle("sketch_chain:pk", "DEPTH_6.35", -850.0, -400.0, 50.0),
                chain("sketch_chain:pkrect", "DEPTH_6.35", [-900.0, -300.0], [-800.0, -250.0], 4, 300.0),
                chain("sketch_chain:pkrect2", "DEPTH_6.35", [-900.0, -200.0], [-800.0, -150.0], 4, 300.0),
                chain("sketch_chain:pkisle", "DEPTH_6.35", [-860.0, -280.0], [-840.0, -270.0], 4, 60.0),
                chain("sketch_chain:pk2wall", "DEPTH_6.35", [-900.0, -180.0], [-890.0, -170.0], 4, 40.0),
                circle("sketch_chain:pkboss", "DEPTH_6.35", -850.0, -400.0, 10.0),
                chain("sketch_chain:pknarrow", "DEPTH_6.35", [-504.0, 280.0], [-496.0, 320.0], 4, 96.0),
                circle("sketch_chain:legacy", "cut", -700.0, -400.0, 50.0),
            ],
            "truncated": false,
        });
        Features::from_answer(&answer, &SHEET).unwrap()
    }

    fn settings(hold: HoldSettings) -> SheetSettings {
        // A 3° ramp: a test value, not the shop's.
        SheetSettings {
            template: None,
            zero: Some(json!({"x": "max", "y": "min", "z": "min"})),
            through_allowance: Some(0.5),
            coolant: Some("off".into()),
            pockets: PocketRoute::Auto,
            hold,
            cut_out: CutOutSettings { ramp_angle: Some(3.0), ..CutOutSettings::default() },
            plunge: PlungeSettings::default(),
        }
    }

    fn tabs() -> HoldSettings {
        HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), ..HoldSettings::default() }
    }

    fn op(kind: OpKind, tool: &str, chains: &[&str], depth: Option<PlanDepth>) -> PlanOp {
        PlanOp { kind, tool: tool.into(), chains: chains.iter().map(|s| s.to_string()).collect(), depth, hold: None, through_allowance_mm: None }
    }

    fn plan(ops: Vec<PlanOp>) -> SheetPlan {
        SheetPlan { dxf: "C:/N/sheet1.dxf".into(), job: "C:/J/sheet1.camproj".into(), sheet: Some(SHEET), operations: ops, material: None, mode: SheetMode::Single }
    }

    fn router_fixture() -> (SheetPlan, Features) {
        let mut f = features();
        let keep = ["sketch_chain:stock", "sketch_chain:outA", "sketch_chain:h35", "sketch_chain:pk"];
        f.chains.retain(|c| keep.contains(&c.id.as_str()));
        f.chains.push(Chain::from_json(&circle("mount1", "MOUNT", 0.0, 10.0, 10.0)).unwrap());
        let tool = "1/4 Compression";
        let mut p = plan(vec![
            op(OpKind::CutOut, tool, &["sketch_chain:outA"], None),
            op(OpKind::Pocket, tool, &["sketch_chain:pk"], None),
            op(OpKind::InsideCutOut, tool, &["sketch_chain:h35"], None),
            op(OpKind::MountHoles, tool, &["mount1"], None),
        ]);
        p.mode = SheetMode::Router3Stage;
        p.material = Some("mdf".into());
        (p, f)
    }

    #[test]
    fn router_job_steps_share_stock_zero_and_material_and_keep_the_cut_sides() {
        let (p, f) = router_fixture();
        let programs = router_programs(&p, &f, &settings(tabs()), PocketRoute::Pocket).unwrap();
        let [mount, inside, outside]: &[RouterProgram; 3] = programs.as_slice().try_into().unwrap();
        assert_eq!(mount.stage, 0);
        assert_eq!(inside.stage, 1);
        assert_eq!(outside.stage, 2);
        assert_eq!(mount.operations[0].kind, OpKind::MountHoles);
        assert_eq!(inside.operations[0].kind, OpKind::Pocket);
        assert_eq!(inside.operations[1].hold, Some(HoldKind::Tabs));
        assert_eq!(outside.operations[0].hold, Some(HoldKind::ScrewedThroughInsideCuts));
        let args = |program: &RouterProgram, tool: &str| {
            program.steps.iter().filter(|step| step["tool"] == tool).map(|step| step["args"].clone()).collect::<Vec<_>>()
        };
        for tool in ["set_stock", "set_wcs", "set_work_material", "set_stock_material"] {
            assert_eq!(args(mount, tool).len(), 1);
            assert_eq!(args(mount, tool), args(inside, tool));
            assert_eq!(args(mount, tool), args(outside, tool));
        }
        assert_eq!(args(mount, "add_operation")[0]["params"]["entry"], "helix");
        assert_eq!(args(mount, "add_operation")[0]["params"]["radius"], 5.0);
        assert_eq!(args(inside, "set_operation_geometry")[1]["picks"][0]["side"], "inside");
        assert_eq!(args(outside, "set_operation_geometry")[0]["picks"][0]["side"], "outside");
        assert_eq!(args(outside, "add_operation")[0]["params"]["bottom_z"]["reference"], "bottom_of_stock");
    }

    #[test]
    fn router_refuses_missing_duplicate_misplaced_and_unheld_contours_by_name() {
        let (mut p, f) = router_fixture();
        p.operations.remove(1);
        p.operations[1].chains.push("sketch_chain:outA".into());
        let err = router_programs(&p, &f, &settings(HoldSettings::default()), PocketRoute::Pocket).err().unwrap().join("\n");
        assert!(err.contains("contour sketch_chain:pk on DEPTH_6.35 is missing"), "{err}");
        assert!(err.contains("contour sketch_chain:outA is in more than one operation"), "{err}");
        assert!(err.contains("contour sketch_chain:outA on OUTLINE is not allowed in Inside cut-outs"), "{err}");
        assert!(err.contains("say how the parts are held"), "{err}");

        let (mut p, f) = router_fixture();
        p.operations[2].kind = OpKind::Holes;
        let err = router_programs(&p, &f, &settings(tabs()), PocketRoute::Pocket).err().unwrap().join("\n");
        assert!(err.contains("hole sketch_chain:h35 leaves a slug"), "{err}");
    }

    #[test]
    fn an_empty_stage_is_skipped_and_the_programs_renumber() {
        // A nest of plain parts: no THROUGH and no DEPTH contour, so the inside stage is empty.
        let mut f = features();
        f.chains.retain(|c| ["sketch_chain:stock", "sketch_chain:outA"].contains(&c.id.as_str()));
        f.chains.push(Chain::from_json(&circle("mount1", "MOUNT", 0.0, 10.0, 10.0)).unwrap());
        let mut p = plan(vec![
            op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None),
            op(OpKind::MountHoles, "1/4 Compression", &["mount1"], None),
        ]);
        p.mode = SheetMode::Router3Stage;
        let programs = router_programs(&p, &f, &settings(tabs()), PocketRoute::Pocket).unwrap();
        let stages: Vec<usize> = programs.iter().map(|pr| pr.stage).collect();
        assert_eq!(stages, vec![0, 2], "the empty inside stage is skipped, not refused");
        // The job files keep their stage names; the run numbers renumber.
        let all = [
            std::path::PathBuf::from("Sheet 1-1-mount.camproj"),
            std::path::PathBuf::from("Sheet 1-2-inside.camproj"),
            std::path::PathBuf::from("Sheet 1-3-outside.camproj"),
        ];
        let built: Vec<(usize, std::path::PathBuf)> = programs.iter().map(|pr| (pr.stage, all[pr.stage].clone())).collect();
        let sheet = router_setup_sheet(&f, &built);
        assert!(sheet.contains("Run program 1 — Sheet 1-1-mount."), "{sheet}");
        assert!(sheet.contains("Run program 2 — Sheet 1-3-outside."), "{sheet}");
        assert!(!sheet.contains("program 3"), "the skipped stage leaves no step: {sheet}");
        assert!(sheet.contains("mounting holes"), "{sheet}");
        // A full nest keeps its three steps.
        let (p3, f3) = router_fixture();
        let programs3 = router_programs(&p3, &f3, &settings(tabs()), PocketRoute::Pocket).unwrap();
        let built3: Vec<(usize, std::path::PathBuf)> = programs3.iter().map(|pr| (pr.stage, all[pr.stage].clone())).collect();
        let sheet3 = router_setup_sheet(&f3, &built3);
        assert!(sheet3.contains("Run program 1 — ") && sheet3.contains("Run program 2 — ") && sheet3.contains("run program 3 — "), "{sheet3}");
    }

    #[test]
    fn a_router_plan_with_no_operations_is_refused() {
        let (mut p, f) = router_fixture();
        p.operations.clear();
        let err = router_programs(&p, &f, &settings(tabs()), PocketRoute::Pocket).err().unwrap().join("\n");
        assert!(err.contains("the plan has no operations"), "{err}");
    }

    #[test]
    fn a_pocket_takes_the_island_the_plan_leaves_out() {
        // pkisle lies inside pkrect on its own layer: the plan lists only the pocket, and the
        // island is added to it, not refused as missing from the plan.
        let mut f = features();
        f.chains.retain(|c| ["sketch_chain:stock", "sketch_chain:outA", "sketch_chain:pkrect", "sketch_chain:pkisle"].contains(&c.id.as_str()));
        f.chains.push(Chain::from_json(&circle("mount1", "MOUNT", 0.0, 10.0, 10.0)).unwrap());
        let mut p = plan(vec![
            op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pkrect"], None),
            op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None),
            op(OpKind::MountHoles, "1/4 Compression", &["mount1"], None),
        ]);
        p.mode = SheetMode::Router3Stage;
        let programs = router_programs(&p, &f, &settings(tabs()), PocketRoute::Pocket).unwrap();
        let inside = programs.iter().find(|pr| pr.stage == 1).unwrap();
        assert_eq!(inside.operations[0].islands, vec!["sketch_chain:pkisle".to_string()]);
        // An island another operation holds is still refused by name.
        let mut p2 = p.clone();
        p2.operations.push(op(OpKind::Holes, "1/4 Compression", &["sketch_chain:pkisle"], None));
        let err = router_programs(&p2, &f, &settings(tabs()), PocketRoute::Pocket).err().unwrap().join("\n");
        assert!(err.contains("lies inside pocket contour sketch_chain:pkrect"), "{err}");
    }

    #[test]
    fn layers_carry_the_models_depth() {
        assert_eq!(layer_role("stock"), Role::Stock);
        assert_eq!(layer_role("OUTLINE"), Role::Outline);
        assert_eq!(layer_role("Through"), Role::Feature(Depth::Through));
        assert_eq!(layer_role("DEPTH_6.35"), Role::Feature(Depth::Blind(6.35)));
        assert_eq!(layer_role("MOUNT"), Role::Mount);
        assert_eq!(layer_role("DEPTH_-2"), Role::Unknown);
        assert_eq!(layer_role("cut"), Role::Unknown);
    }

    #[test]
    fn a_nest_for_another_sheet_is_refused() {
        let answer = json!({"chains": [chain("s", "STOCK", [-1000.0, -600.0], [1000.0, 600.0], 4, 0.0)], "tools": []});
        let e = Features::from_answer(&answer, &SHEET).unwrap_err();
        assert!(e.contains("another sheet size"), "{e}");
        let none = json!({"chains": [], "tools": []});
        assert!(Features::from_answer(&none, &SHEET).unwrap_err().contains("no STOCK border"));
    }

    #[test]
    fn cut_outs_go_last_and_steps_are_only_the_known_tools() {
        let p = plan(vec![
            op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None),
            op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], None),
            op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h35"], None),
        ]);
        let (ops, steps) = plan_steps(&p, &features(), &settings(tabs()), PocketRoute::Pocket).unwrap();
        let kinds: Vec<OpKind> = ops.iter().map(|o| o.kind).collect();
        assert_eq!(kinds, vec![OpKind::Holes, OpKind::Pocket, OpKind::CutOut]);
        assert!(ops.iter().all(|o| o.depth_source == "model"));
        let allowed = ["set_stock", "import_dxf", "move_dxf_profile", "set_wcs", "add_operation", "set_operation_geometry", "set_operation_coolant"];
        assert!(steps.iter().all(|s| allowed.contains(&s["tool"].as_str().unwrap())));
        let pocket = steps.iter().find(|s| s["tool"] == "add_operation" && s["args"]["name"] == "Pocket 1").unwrap();
        assert_eq!(pocket["args"]["kind"], "pocket");
        assert_eq!(pocket["args"]["params"]["bottom_z"], json!({"reference": "top_of_stock", "offset": -6.35}));
        // The pocket's contour and its boss, both picked in the one 2D Pocket.
        let picks = steps.iter().find(|s| s["tool"] == "set_operation_geometry" && s["args"]["operation"] == "Pocket 1").unwrap();
        assert_eq!(picks["args"]["picks"], json!([{"id": "sketch_chain:pk", "model": "sheet"}, {"id": "sketch_chain:pkboss", "model": "sheet"}]));
        let cut = steps.iter().find(|s| s["args"]["name"] == "Cut out 1").unwrap();
        assert_eq!(cut["args"]["params"]["tab_count"], json!(4));
        assert_eq!(cut["args"]["params"]["bottom_z"], json!({"reference": "bottom_of_stock", "offset": -0.5}));
        let geo = steps.iter().find(|s| s["tool"] == "set_operation_geometry" && s["args"]["operation"] == "Cut out 1").unwrap();
        assert_eq!(geo["args"]["picks"][0]["side"], "outside");
    }

    #[test]
    fn the_models_depth_wins_and_a_conflict_is_refused() {
        // On the pocket route the island is no refusal, so only the depth is named.
        let p = plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], Some(PlanDepth::Mm(3.0)))]);
        let e = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Pocket).unwrap_err().join("\n");
        assert!(e.contains("the model says 6.35 mm"), "{e}");
        // A layer with no depth needs one from the plan, and says where it came from.
        let p = plan(vec![op(OpKind::Holes, "1/4 Compression", &["sketch_chain:legacy"], Some(PlanDepth::Word("through".into())))]);
        let (ops, _) = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap();
        assert_eq!(ops[0].depth_source, "plan");
        let p = plan(vec![op(OpKind::Holes, "1/4 Compression", &["sketch_chain:legacy"], None)]);
        assert!(plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap_err().join("\n").contains("no depth from the model"));
    }

    #[test]
    fn unsafe_plans_name_every_problem() {
        let p = plan(vec![
            op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h5", "sketch_chain:pkrect", "sketch_chain:nope"], None),
            op(OpKind::Holes, "Mystery", &["sketch_chain:stock"], None),
            op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], None),
            op(OpKind::Pocket, "3/8 Flat", &["sketch_chain:pkrect2"], None),
            op(OpKind::CutOut, "3/8 Flat", &["sketch_chain:outA", "sketch_chain:legacy"], None),
        ]);
        let e = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("can't tell a part outline from an inside cut-out"), "{e}");
        assert!(e.contains("no wider than the 6.350 mm tool"), "{e}");
        assert!(e.contains("isn't a circle"), "{e}");
        assert!(e.contains("no contour sketch_chain:nope"), "{e}");
        assert!(e.contains("no tool \"Mystery\""), "{e}");
        assert!(e.contains("STOCK) is never machined"), "{e}");
        assert!(e.contains("say how the parts are held"), "{e}");
        assert!(e.contains("contour sketch_chain:pkrect2 isn't round"), "{e}");
        // The round pocket is wider than its tool, so its width is fine. It is refused for its island.
        assert!(!e.contains("pocket sketch_chain:pk is "), "a round pocket wider than its tool is not refused for its width: {e}");
        assert!(e.contains("pocket sketch_chain:pk has an island (sketch_chain:pkboss)"), "{e}");
    }

    #[test]
    fn the_pocket_route_makes_one_2d_pocket_with_its_islands() {
        let p = plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pkrect"], None)]);
        let (ops, steps) = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Pocket).unwrap();
        assert_eq!(ops[0].islands, vec!["sketch_chain:pkisle".to_string()]);
        assert_eq!(ops[0].json()["islands_added"], json!(["sketch_chain:pkisle"]));
        let adds: Vec<&Value> = steps.iter().filter(|s| s["tool"] == "add_operation").collect();
        assert_eq!(adds.len(), 1, "{steps:?}");
        assert_eq!(adds[0]["args"]["kind"], "pocket");
        assert_eq!(adds[0]["args"]["source"], "sheet");
        assert_eq!(adds[0]["args"]["params"]["bottom_z"], json!({"reference": "top_of_stock", "offset": -6.35}));
        let geo = steps.iter().find(|s| s["tool"] == "set_operation_geometry").unwrap();
        assert_eq!(geo["args"]["operation"], "Pocket 1");
        assert_eq!(geo["args"]["picks"], json!([{"id": "sketch_chain:pkrect", "model": "sheet"}, {"id": "sketch_chain:pkisle", "model": "sheet"}]));
        assert!(geo["args"]["picks"].as_array().unwrap().iter().all(|p| p.get("side").is_none()), "a 2D Pocket takes no side");
    }

    #[test]
    fn an_island_in_another_operation_is_refused_by_name() {
        let p = plan(vec![
            op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pkrect"], None),
            op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pkisle"], None),
        ]);
        let e = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Pocket).unwrap_err().join("\n");
        assert!(e.contains("operation 1 (Pocket): contour sketch_chain:pkisle lies inside pocket contour sketch_chain:pkrect of this operation"), "{e}");
        assert!(e.contains("but operation 2 (Pocket) has it. Put an island in its pocket's operation."), "{e}");
    }

    #[test]
    fn an_island_touching_its_pocket_wall_is_still_an_island() {
        // pk2wall sits inside pkrect2 and touches its left wall.
        let p = plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pkrect2"], None)]);
        let (ops, steps) = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Pocket).unwrap();
        assert_eq!(ops[0].islands, vec!["sketch_chain:pk2wall".to_string()]);
        let geo = steps.iter().find(|s| s["tool"] == "set_operation_geometry").unwrap();
        assert_eq!(geo["args"]["picks"], json!([{"id": "sketch_chain:pkrect2", "model": "sheet"}, {"id": "sketch_chain:pk2wall", "model": "sheet"}]));
    }

    #[test]
    fn the_pocket_route_takes_a_round_pocket_and_its_boss() {
        let p = plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], None)]);
        let (ops, steps) = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Pocket).unwrap();
        assert_eq!(ops[0].islands, vec!["sketch_chain:pkboss".to_string()]);
        let adds: Vec<&Value> = steps.iter().filter(|s| s["tool"] == "add_operation").collect();
        assert_eq!(adds.len(), 1, "{steps:?}");
        assert_eq!(adds[0]["args"]["kind"], "pocket");
        let geo = steps.iter().find(|s| s["tool"] == "set_operation_geometry").unwrap();
        assert_eq!(geo["args"]["picks"], json!([{"id": "sketch_chain:pk", "model": "sheet"}, {"id": "sketch_chain:pkboss", "model": "sheet"}]));
    }

    #[test]
    fn a_pocket_no_wider_than_the_tool_is_refused() {
        let p = plan(vec![op(OpKind::Pocket, "3/8 Flat", &["sketch_chain:pknarrow"], None)]);
        let e = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Pocket).unwrap_err().join("\n");
        assert!(e.contains("pocket sketch_chain:pknarrow is 8.000 mm across, no wider than the 9.525 mm tool"), "{e}");
    }

    #[test]
    fn the_circular_route_refuses_a_round_pocket_with_an_island() {
        let p = plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], None)]);
        let e = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("pocket sketch_chain:pk has an island (sketch_chain:pkboss). A Circular operation would cut it away."), "{e}");
    }

    #[test]
    fn the_circular_route_still_refuses_a_square_pocket() {
        let p = plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pkrect2"], None)]);
        let e = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("contour sketch_chain:pkrect2 isn't round. The circular pocket route takes only round pockets."), "{e}");
    }

    #[test]
    fn the_circular_route_makes_a_round_pocket() {
        let p = plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pkboss"], None)]);
        let (_, steps) = plan_steps(&p, &features(), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap();
        let adds: Vec<&Value> = steps.iter().filter(|s| s["tool"] == "add_operation").collect();
        assert_eq!(adds.len(), 1, "{steps:?}");
        assert_eq!(adds[0]["args"]["kind"], "circular");
        assert_eq!(adds[0]["args"]["params"]["center"], json!([-850.0, -400.0]));
        assert_eq!(adds[0]["args"]["params"]["radius"], json!(5.0));
        assert_eq!(adds[0]["args"]["params"]["bottom_z"], json!({"reference": "top_of_stock", "offset": -6.35}));
        let name = adds[0]["args"]["name"].clone();
        assert!(steps.iter().all(|s| !(s["tool"] == "set_operation_geometry" && s["args"]["operation"] == name)), "{steps:?}");
    }

    #[test]
    fn pocket_route_settings_parse() {
        let parse_pockets = |v: Value| SheetSettings::parse(Some(&json!({"pockets": v})));
        let (s, problems) = SheetSettings::parse(Some(&json!({})));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(s.pockets, PocketRoute::Auto, "absent is auto");
        for (text, route) in [
            ("auto", PocketRoute::Auto),
            ("Auto", PocketRoute::Auto),
            ("pocket", PocketRoute::Pocket),
            ("POCKET", PocketRoute::Pocket),
            ("circular", PocketRoute::Circular),
            ("Circular", PocketRoute::Circular),
        ] {
            let (s, problems) = parse_pockets(json!(text));
            assert!(problems.is_empty(), "{text}: {problems:?}");
            assert_eq!(s.pockets, route, "{text}");
        }
        let (s, problems) = parse_pockets(json!("round"));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("sheet.pockets"), "{problems:?}");
        assert_eq!(s.pockets, PocketRoute::Auto);
    }

    #[test]
    fn auto_resolves_by_camcraft_version() {
        let v028 = Version::parse("0.28.0").unwrap();
        let v029 = Version::parse("0.29.0").unwrap();
        let v0301 = Version::parse("0.30.1").unwrap();
        assert_eq!(PocketRoute::Auto.resolve(v028), PocketRoute::Circular);
        assert_eq!(PocketRoute::Auto.resolve(v029), PocketRoute::Pocket);
        assert_eq!(PocketRoute::Auto.resolve(v0301), PocketRoute::Pocket);
        assert_eq!(PocketRoute::Pocket.resolve(v028), PocketRoute::Pocket);
        assert_eq!(PocketRoute::Circular.resolve(v0301), PocketRoute::Circular);
        assert_eq!(PocketRoute::Auto.as_str(), "auto");
        assert_eq!(PocketRoute::Pocket.as_str(), "pocket");
        assert_eq!(PocketRoute::Circular.as_str(), "circular");
    }

    #[test]
    fn tabs_are_optional_and_vacuum_cuts_fully_through() {
        // No tab sizes at all: a vacuum cut-out still builds, fully through, with no tabs.
        let vacuum_only = HoldSettings { default: Some(HoldKind::Vacuum), ..HoldSettings::default() };
        let p = plan(vec![op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None)]);
        let (ops, steps) = plan_steps(&p, &features(), &settings(vacuum_only.clone()), PocketRoute::Circular).unwrap();
        assert_eq!(ops[0].hold, Some(HoldKind::Vacuum));
        let cut = steps.iter().find(|s| s["args"]["name"] == "Cut out 1").unwrap();
        assert!(cut["args"]["params"].get("tab_count").is_none(), "{cut}");
        assert_eq!(cut["args"]["params"]["bottom_z"], json!({"reference": "bottom_of_stock", "offset": -0.5}));
        // A plan may ask for tabs on one cut-out (small parts): refused while no tab sizes are set.
        let mut small = op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None);
        small.hold = Some(HoldKind::Tabs);
        let e = plan_steps(&plan(vec![small.clone()]), &features(), &settings(vacuum_only), PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("lacks sheet.hold.tabs width, height or count"), "{e}");
        let (ops, _) = plan_steps(&plan(vec![small]), &features(), &settings(tabs()), PocketRoute::Circular).unwrap();
        assert_eq!(ops[0].hold, Some(HoldKind::Tabs));
        // Only a cut-out takes a hold.
        let mut holes = op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h35"], None);
        holes.hold = Some(HoldKind::Vacuum);
        assert!(plan_steps(&plan(vec![holes]), &features(), &settings(tabs()), PocketRoute::Circular).unwrap_err().join("\n").contains("only a cut-out takes `hold`"));
    }

    #[test]
    fn settings_may_be_in_inches_and_a_plan_may_set_its_own_through_depth() {
        // Test tabs: 0.15 in high, 0.25 in wide.
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "units": "in", "zero": {"x": "max", "y": "min", "z": "min"}, "through_allowance": 0.02, "coolant": "off",
            "hold": {"default": "vacuum", "tabs": {"count": 4, "width": 0.25, "height": 0.15}, "onion_skin": 0.01}
        })));
        assert!(problems.is_empty(), "{problems:?}");
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(close(s.through_allowance.unwrap(), 0.508));
        let (w, h) = s.hold.tab_size.unwrap();
        assert!(s.hold.tab_count == Some(4) && close(w, 6.35) && close(h, 3.81));
        assert!(close(s.hold.onion_skin.unwrap(), 0.254));
        let (_, problems) = SheetSettings::parse(Some(&json!({"units": "ft", "through_allowance": 1, "through_allowance_mm": 1})));
        assert_eq!(problems.len(), 2, "{problems:?}");
        let (_, problems) = SheetSettings::parse(Some(&json!({"units": "in", "through_allowance": 0.5})));
        assert!(problems[0].contains("12.700 mm"), "{problems:?}");

        // The default from the settings, or the plan's own for one operation.
        let mut deeper = op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h35"], None);
        deeper.through_allowance_mm = Some(1.0);
        let p = plan(vec![deeper, op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None)]);
        let (ops, steps) = plan_steps(&p, &features(), &settings(tabs()), PocketRoute::Circular).unwrap();
        assert_eq!(ops[0].through, Some((1.0, "plan")));
        assert_eq!(ops[1].through, Some((0.5, "settings")));
        let holes = steps.iter().find(|s| s["args"]["name"] == "Holes 1").unwrap();
        assert_eq!(holes["args"]["params"]["bottom_z"], json!({"reference": "bottom_of_stock", "offset": -1.0}));
        let cut = steps.iter().find(|s| s["args"]["name"] == "Cut out 1").unwrap();
        assert_eq!(cut["args"]["params"]["bottom_z"], json!({"reference": "bottom_of_stock", "offset": -0.5}));
        // Not on a blind cut, and never past the limit.
        let mut blind = op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], None);
        blind.through_allowance_mm = Some(1.0);
        let mut too_deep = op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h35"], None);
        too_deep.through_allowance_mm = Some(9.0);
        let e = plan_steps(&plan(vec![blind, too_deep]), &features(), &settings(tabs()), PocketRoute::Pocket).unwrap_err().join("\n");
        assert!(e.contains("only for through cuts") && e.contains("from 0 to 5 mm"), "{e}");
    }

    #[test]
    fn tabs_go_by_part_size_smallest_parts_first_and_large_parts_on_vacuum() {
        // Bands are test values in inches: up to 12 in: 4 tabs,
        // up to 24 in: 6 tabs, longer: vacuum.
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "units": "in", "zero": {"x": "max", "y": "min", "z": "min"}, "through_allowance": 0.02, "coolant": "off",
            "hold": {"tabs": {"width": 0.25, "height": 0.15}, "by_size": [{"up_to": 12, "tabs": 4}, {"up_to": 24, "tabs": 6}]}, "cut_out": {"ramp_angle": 3}
        })));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(s.hold.tabs_for(200.0, 100.0), Some(4));
        assert_eq!(s.hold.tabs_for(304.8, 100.0), Some(4), "up to and including the band's size");
        assert_eq!(s.hold.tabs_for(500.0, 100.0), Some(6));
        assert_eq!(s.hold.tabs_for(700.0, 100.0), None, "past the last band: vacuum");
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:big", "OUTLINE", [-1200.0, -600.0], [-400.0, 0.0], 4, 2800.0),
                chain("sketch_chain:mid", "OUTLINE", [0.0, 0.0], [450.0, 300.0], 4, 1500.0),
                chain("sketch_chain:small", "OUTLINE", [500.0, 0.0], [700.0, 150.0], 4, 700.0),
                chain("sketch_chain:small2", "OUTLINE", [800.0, 0.0], [950.0, 100.0], 4, 500.0),
                chain("sketch_chain:slot", "THROUGH", [-1000.0, -500.0], [-900.0, -480.0], 4, 240.0),
            ],
        });
        let f = Features::from_answer(&answer, &SHEET).unwrap();
        let ids = ["sketch_chain:big", "sketch_chain:slot", "sketch_chain:mid", "sketch_chain:small", "sketch_chain:small2"];
        let p = plan(vec![op(OpKind::CutOut, "1/4 Compression", &ids, None)]);
        let (ops, steps) = plan_steps(&p, &f, &s, PocketRoute::Circular).unwrap();
        type Row<'a> = (&'a str, Option<HoldKind>, Option<u32>, Vec<&'a str>);
        let got: Vec<Row> =
            ops.iter().map(|o| (o.name.as_str(), o.hold, o.tabs, o.chains.iter().map(String::as_str).collect())).collect();
        assert_eq!(
            got,
            vec![
                ("Inside cut-outs 1", Some(HoldKind::Vacuum), None, vec!["sketch_chain:slot"]),
                ("Cut out 1", Some(HoldKind::Tabs), Some(4), vec!["sketch_chain:small2", "sketch_chain:small"]),
                ("Cut out 2", Some(HoldKind::Tabs), Some(6), vec!["sketch_chain:mid"]),
                ("Cut out 3", Some(HoldKind::Vacuum), None, vec!["sketch_chain:big"]),
            ]
        );
        let cut2 = steps.iter().find(|s| s["tool"] == "add_operation" && s["args"]["name"] == "Cut out 2").unwrap();
        assert_eq!(cut2["args"]["params"]["tab_count"], json!(6));
        assert!((cut2["args"]["params"]["tab_width"].as_f64().unwrap() - 6.35).abs() < 1e-9);
        let cut3 = steps.iter().find(|s| s["tool"] == "add_operation" && s["args"]["name"] == "Cut out 3").unwrap();
        assert!(cut3["args"]["params"].get("tab_count").is_none());
        // A plan's own hold still wins for all its parts.
        let mut all_vacuum = op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:small", "sketch_chain:mid"], None);
        all_vacuum.hold = Some(HoldKind::Vacuum);
        let (ops, _) = plan_steps(&plan(vec![all_vacuum]), &f, &s, PocketRoute::Circular).unwrap();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].hold, Some(HoldKind::Vacuum));
        // Bad bands are named.
        let (_, problems) = SheetSettings::parse(Some(&json!({"hold": {"by_size": [{"up_to": 24, "tabs": 6}, {"up_to": 12, "tabs": 4}]}})));
        assert!(problems[0].contains("rising"), "{problems:?}");
    }

    #[test]
    fn ucs_bands_four_under_six_inches_six_over_and_vacuum_past_18_by_6() {
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "units": "in", "zero": {"x": "max", "y": "min", "z": "min"}, "through_allowance_mm": 0.5, "coolant": "off",
            "hold": {"tabs": {"width": 0.25, "height": 0.15}, "by_size": [{"up_to": 6, "tabs": 4}, {"tabs": 6}],
                     "vacuum_when": {"longer_than": 18, "wider_than": 6}}
        })));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(s.through_allowance, Some(0.5));
        let inch = |n: f64| n * 25.4;
        assert_eq!(s.hold.tabs_for(inch(5.0), inch(3.0)), Some(4), "under 6 in");
        assert_eq!(s.hold.tabs_for(inch(6.0), inch(6.0)), Some(4), "6 in is still the first band");
        assert_eq!(s.hold.tabs_for(inch(12.0), inch(8.0)), Some(6), "over 6 in");
        assert_eq!(s.hold.tabs_for(inch(30.0), inch(4.0)), Some(6), "long but narrow: still tabs");
        assert_eq!(s.hold.tabs_for(inch(18.0), inch(10.0)), Some(6), "18 in itself isn't over 18");
        assert_eq!(s.hold.tabs_for(inch(24.0), inch(10.0)), None, "over 18 by over 6: vacuum alone");
        assert_eq!(s.hold.tabs_for(inch(96.0), inch(48.0)), None);
        // Only the last band may leave out its limit, and vacuum_when needs both sides.
        for bad in [
            json!({"hold": {"by_size": [{"tabs": 4}, {"up_to": 6, "tabs": 6}]}}),
            json!({"hold": {"vacuum_when": {"longer_than": 18}}}),
        ] {
            assert_eq!(SheetSettings::parse(Some(&bad)).1.len(), 1, "{bad}");
        }
    }

    #[test]
    fn missing_shop_settings_stop_the_build() {
        let p = plan(vec![op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h35"], None)]);
        let e = plan_steps(&p, &features(), &SheetSettings::default(), PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("sheet.zero") && e.contains("sheet.through_allowance") && e.contains("sheet.coolant"), "{e}");
    }

    #[test]
    fn settings_are_checked_by_name() {
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "zero": {"x": "max", "y": "min", "z": "min"}, "through_allowance_mm": 0.5, "coolant": "off",
            "hold": {"default": "vacuum", "tabs": {"count": 4, "width": 8, "height": 3}}, "colour": "red"
        })));
        assert_eq!(problems, vec!["unknown sheet setting `colour` (known: template, zero, units, through_allowance, through_allowance_mm, coolant, pockets, hold, cut_out, plunge)".to_string()]);
        assert_eq!(s.hold, HoldSettings { default: Some(HoldKind::Vacuum), tab_count: Some(4), tab_size: Some((8.0, 3.0)), ..HoldSettings::default() });
        assert!(s.missing().is_empty());
        let (_, problems) = SheetSettings::parse(Some(&json!({"zero": {"x": "left"}, "through_allowance_mm": 9, "coolant": "water", "hold": {"default": "glue"}})));
        assert_eq!(problems.len(), 4, "{problems:?}");
    }

    #[test]
    fn the_read_script_places_the_sheet_as_the_build_does() {
        let s = features_script(Path::new(r"C:\Shop\Sheet.camproj"), Path::new("C:/N/a\"b.dxf"), &SHEET);
        assert!(s.contains(r#"cam.load("C:/Shop/Sheet.camproj");"#), "{s}");
        assert!(s.contains(r#""path":"C:/N/a\"b.dxf""#), "a quote in a path stays inside the string: {s}");
        assert!(s.contains(r#""position":[-1219.2,-609.6]"#), "{s}");
    }

    /// A sheet of two part outlines `apart` mm apart along X, an inside cut-out, and the
    /// template's tools: T2 (3/8 compression, the sheet cut-out bit) and 1/4.
    fn two_parts(apart: f64, recorded_gap: Option<f64>) -> Features {
        let answer = json!({
            "tools": [{"name": "T2 3/8 Compression", "definition": {"diameter": 9.525, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 9.525}, {"material": "mdf", "feed": 10160, "stepdown": 9.525, "stepover": 4.0}]}}, {"name": "T4 1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:a", "OUTLINE", [-1000.0, -500.0], [-500.0, 0.0], 4, 2000.0),
                chain("sketch_chain:b", "OUTLINE", [-500.0 + apart, -500.0], [0.0 + apart, 0.0], 4, 2000.0),
                chain("sketch_chain:slot", "THROUGH", [-800.0, -300.0], [-700.0, -295.0], 4, 210.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.recorded_gap = recorded_gap;
        f
    }

    fn cut_out(tool: &str, chains: &[&str]) -> SheetPlan {
        plan(vec![PlanOp { hold: Some(HoldKind::Vacuum), ..op(OpKind::CutOut, tool, chains, None) }])
    }

    #[test]
    fn the_nests_record_of_the_gap_is_read_from_its_comment() {
        let rec = "999\nFoundryPDM nest: part_gap_mm=9.424 (the least distance between parts the nest checked, curves included)\n0\nSECTION\n2\nHEADER\n0\nENDSEC\n0\nEOF\n";
        assert_eq!(nest_part_gap(rec), Some(9.424));
        // Another program's record is not read.
        assert_eq!(nest_part_gap(&rec.replace("FoundryPDM nest:", "Other nest:")), None);
        // A comment anywhere counts; other comments don't.
        assert_eq!(nest_part_gap("0\nSECTION\n999\nmade by hand\n999\nFoundryPDM nest: part_gap_mm=6.249\n0\nEOF\n"), Some(6.249));
        assert_eq!(nest_part_gap("0\nSECTION\n2\nENTITIES\n0\nENDSEC\n0\nEOF\n"), None);
        // A record that can't be read counts as none: the agent then measures the boxes.
        assert_eq!(nest_part_gap("999\nFoundryPDM nest: part_gap_mm=wide\n0\nEOF\n"), None);
        assert_eq!(nest_part_gap("999\nFoundryPDM nest: spacing unknown\n0\nEOF\n"), None);
        assert_eq!(nest_part_gap("999\nFoundryPDM nest: part_gap_mm=-1\n0\nEOF\n"), None);
        // A 999 in a value's place (an odd line) isn't a group code.
        assert_eq!(nest_part_gap("1\n999\nFoundryPDM nest: part_gap_mm=5\n0\n"), None);
    }

    #[test]
    fn a_cut_out_bit_wider_than_the_nests_gap_is_refused() {
        let s = settings(HoldSettings::default());
        // The nest proved 6.249 mm (6.35 mm spacing, less 0.101): T2 at 9.525 mm doesn't fit.
        let e = plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:a", "sketch_chain:b"]), &two_parts(6.35, Some(6.249)), &s, PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("the 9.525 mm tool \"T2 3/8 Compression\" is wider than the 6.249 mm the nest left between parts"), "{e}");
        assert!(e.contains("part spacing of at least 9.626 mm (0.379 in)"), "{e}");
        // Nor does the 1/4 in bit, by a tenth of a millimetre: the curve allowance.
        let e = plan_steps(&cut_out("T4 1/4 Compression", &["sketch_chain:a"]), &two_parts(6.35, Some(6.249)), &s, PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("at least 6.451 mm"), "{e}");
        // Nested at 9.626 mm, the nest proves 9.525 mm: T2 fits, with no clearance to spare.
        assert!(plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:a", "sketch_chain:b"]), &two_parts(9.626, Some(9.525)), &s, PocketRoute::Circular).is_ok());
        // The record wins over the boxes: these are 50 mm apart, but the nest proved only 6.249.
        assert!(plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:b"]), &two_parts(50.0, Some(6.249)), &s, PocketRoute::Circular).is_err());
    }

    #[test]
    fn without_a_record_the_parts_boxes_decide() {
        let s = settings(HoldSettings::default());
        let e = plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:a"]), &two_parts(8.0, None), &s, PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("doesn't record the gap") && e.contains("by their outer boxes two parts are only 8.000 mm apart"), "{e}");
        assert!(plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:a"]), &two_parts(10.0, None), &s, PocketRoute::Circular).is_ok());
        assert_eq!(two_parts(10.0, None).part_gap(), PartGap::Boxes(10.0));
        // Parts that nest into each other's boxes: refused, but not as "too close": re-nest here.
        let e = plan_steps(&cut_out("T4 1/4 Compression", &["sketch_chain:a"]), &two_parts(-40.0, None), &s, PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("nest into each other's outer boxes") && e.contains("nest the sheet again in this PDM") && e.contains("at least 6.451 mm"), "{e}");
        assert!(!e.contains("only 0.000 mm apart"), "{e}");
        // A lone part has nothing to keep apart.
        assert_eq!(features().part_gap(), PartGap::None);
    }

    #[test]
    fn an_inside_cut_out_alone_isnt_held_to_the_gap_between_parts() {
        let s = settings(HoldSettings::default());
        // Only THROUGH contours: scrap inside a part, not between parts.
        let (ops, _) = plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:slot"]), &two_parts(1.0, Some(1.0)), &s, PocketRoute::Circular).unwrap();
        assert_eq!(ops[0].name, "Inside cut-outs 1");
    }

    #[test]
    fn cut_outs_ramp_in_along_the_cut_with_no_lead() {
        let s = settings(HoldSettings::default());
        let p = plan(vec![
            PlanOp { hold: Some(HoldKind::Vacuum), ..op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None) },
            op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h35"], None),
        ]);
        let (ops, steps) = plan_steps(&p, &features(), &s, PocketRoute::Circular).unwrap();
        let cut = steps.iter().find(|st| st["tool"] == "add_operation" && st["args"]["name"] == "Cut out 1").unwrap();
        assert_eq!(cut["args"]["params"]["lead"], json!("none"));
        assert_eq!(cut["args"]["params"]["entry"], json!("ramp"));
        assert_eq!(cut["args"]["params"]["links"], json!({"approach": {"ramp_angle": 3.0}}));
        // Holes keep CamCraft's own entry.
        let holes = steps.iter().find(|st| st["tool"] == "add_operation" && st["args"]["name"] == "Holes 1").unwrap();
        assert!(holes["args"]["params"].get("entry").is_none() && holes["args"]["params"].get("lead").is_none());
        let cut_op = ops.iter().find(|o| o.kind == OpKind::CutOut).unwrap().json();
        assert_eq!(cut_op["entry"]["ramp_angle_deg"], json!(3.0));
        assert!(cut_op["entry"]["from"].as_str().unwrap().contains("default"));
        // No angle anywhere: the cut-out is refused, by name.
        let none = SheetSettings { cut_out: CutOutSettings::default(), ..s };
        let e = plan_steps(&p, &features(), &none, PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("no ramp angle for a cut-out with \"1/4 Compression\"") && e.contains("sheet.cut_out.ramp_angle"), "{e}");
    }

    #[test]
    fn the_most_specific_ramp_rule_wins_and_brings_its_feed() {
        let c = CutOutSettings {
            ramp_angle: Some(3.0),
            ramp_feed: Some(2540.0),
            ramps: vec![
                RampRule { material: Some("mdf".into()), tool: None, angle: 5.0, feed: Some(5080.0) },
                RampRule { material: None, tool: Some("T2 3/8 Compression".into()), angle: 2.0, feed: None },
                RampRule { material: Some("mdf".into()), tool: Some("T2 3/8 Compression".into()), angle: 4.0, feed: None },
            ],
        };
        let r = c.ramp_for(Some("MDF"), "t2 3/8 compression").unwrap();
        assert_eq!((r.angle, r.feed), (4.0, Some(2540.0)), "material and tool; the default feed");
        assert!(r.from.contains("mdf") && r.from.contains("T2 3/8 Compression"), "{}", r.from);
        assert_eq!(c.ramp_for(Some("plywood"), "T2 3/8 Compression").unwrap().angle, 2.0, "the tool's rule");
        let r = c.ramp_for(Some("mdf"), "T4 1/4 Compression").unwrap();
        assert_eq!((r.angle, r.feed), (5.0, Some(5080.0)), "the material's rule, with its own feed");
        let r = c.ramp_for(None, "T4 1/4 Compression").unwrap();
        assert_eq!((r.angle, r.feed), (3.0, Some(2540.0)), "the default");
        assert_eq!(CutOutSettings::default().ramp_for(Some("mdf"), "T2"), None);
    }

    #[test]
    fn ramp_settings_are_read_in_the_shops_units_and_checked() {
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "units": "in", "cut_out": {"ramp_angle": 3, "ramp_feed": 100, "ramps": [
                {"material": "mdf", "angle": 4, "ramp_feed": 200},
                {"tool": "T2 3/8 Compression", "angle": 2.5}
            ]}
        })));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(s.cut_out.ramp_angle, Some(3.0));
        assert!((s.cut_out.ramp_feed.unwrap() - 2540.0).abs() < 1e-9, "100 in/min");
        assert_eq!(s.cut_out.ramps.len(), 2);
        assert!((s.cut_out.ramps[0].feed.unwrap() - 5080.0).abs() < 1e-9);
        let (_, problems) = SheetSettings::parse(Some(&json!({"cut_out": {"ramp_angle": 0, "ramps": [
            {"angle": 3},
            {"material": "mdf"},
            {"material": "mdf", "angle": 60},
            {"material": "mdf", "angle": 3, "speed": 1},
            {"material": "MDF", "angle": 4},
            {"material": "melamine", "angle": 3}
        ], "lead": "arc"}})));
        let all = problems.join("\n");
        for want in ["`cut_out.ramp_angle` must be degrees above 0", "names neither a material nor a tool", "`cut_out.ramps[2].angle` is missing",
                     "`cut_out.ramps[3].angle` must be degrees", "unknown sheet ramp setting `cut_out.ramps[4].speed`", "repeats an earlier rule",
                     "unknown sheet cut_out setting `lead`", "`cut_out.ramps[6].material` \"melamine\" isn't a CamCraft material; it takes only: mdf, plywood"] {
            assert!(all.contains(want), "{want} in:\n{all}");
        }
    }

    #[test]
    fn the_sheets_material_picks_feeds_after_the_operations() {
        let p = SheetPlan { material: Some(" MDF ".into()), ..cut_out("T2 3/8 Compression", &["sketch_chain:a"]) };
        let (_, steps) = plan_steps(&p, &two_parts(20.0, Some(19.0)), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap();
        let n = steps.len();
        assert_eq!(steps[n - 2], json!({"tool": "set_work_material", "args": {"material": "mdf"}, "already_ok": WORK_MATERIAL_ALREADY}));
        assert_eq!(steps[n - 1], json!({"tool": "set_stock_material", "args": {"material": "mdf"}, "already_ok": STOCK_MATERIAL_ALREADY}));
        assert!(steps[..n - 2].iter().any(|st| st["tool"] == "add_operation"), "the operations come first");
        // A word CamCraft doesn't take is refused before anything is built, with the words it takes.
        let p = SheetPlan { material: Some("melamine".into()), ..cut_out("T2 3/8 Compression", &["sketch_chain:a"]) };
        let e = plan_steps(&p, &two_parts(20.0, Some(19.0)), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap_err().join("
");
        assert!(e.contains("the plan's material \"melamine\" isn't a CamCraft material; it takes only: mdf, plywood, hardwood"), "{e}");
        // No material: no material steps.
        let (_, steps) = plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:a"]), &two_parts(20.0, Some(19.0)), &settings(HoldSettings::default()), PocketRoute::Circular).unwrap();
        assert!(!steps.iter().any(|st| st["tool"].as_str().is_some_and(|t| t.ends_with("_material"))));
        // A plan names its material in JSON as `material`.
        let p: SheetPlan = serde_json::from_value(json!({"dxf": "a.dxf", "job": "j.camproj", "sheet": {"length": 1, "width": 1, "thickness": 1}, "operations": [], "material": "plywood"})).unwrap();
        assert_eq!(p.material.as_deref(), Some("plywood"));
    }

    #[test]
    fn plunge_settings_are_read_in_the_shops_units_and_checked() {
        // Test values, not the shop's.
        let (s, problems) = SheetSettings::parse(Some(&json!({"units": "in", "plunge": {"feed": 50, "rules": [
            {"material": "mdf", "feed": 110},
            {"tool": "T2 3/8 Compression", "feed_mm": 2540},
            {"material": "mdf", "tool": "T2 3/8 Compression", "feed": 200}
        ]}})));
        assert!(problems.is_empty(), "{problems:?}");
        let p = &s.plunge;
        assert!((p.feed.unwrap() - 1270.0).abs() < 1e-9, "50 in/min");
        assert!((p.rules[0].feed - 2794.0).abs() < 1e-9, "110 in/min");
        assert!((p.rules[1].feed - 2540.0).abs() < 1e-9, "feed_mm is mm/min");
        // The rule naming both, then the tool's, then the material's, then the default.
        let both = p.plunge_for(Some("MDF"), "t2 3/8 compression").unwrap();
        assert!((both.feed - 5080.0).abs() < 1e-9 && both.from == "the plunge rule for mdf with \"T2 3/8 Compression\"", "{both:?}");
        assert!((p.plunge_for(Some("plywood"), "T2 3/8 Compression").unwrap().feed - 2540.0).abs() < 1e-9, "the tool's rule");
        assert!((p.plunge_for(Some("mdf"), "T4 1/4 Compression").unwrap().feed - 2794.0).abs() < 1e-9, "the material's rule");
        let d = p.plunge_for(None, "T4 1/4 Compression").unwrap();
        assert!((d.feed - 1270.0).abs() < 1e-9 && d.from.contains("sheet.plunge.feed"), "{d:?}");
        assert_eq!(PlungeSettings::default().plunge_for(Some("mdf"), "T2"), None, "no setting: CamCraft's own");

        let (_, problems) = SheetSettings::parse(Some(&json!({"plunge": {"feed": 0, "speed": 3, "rules": [
            {"feed": 100},
            {"material": "mdf"},
            {"material": "mdf", "feed": -1},
            {"material": "melamine", "feed": 100},
            {"tool": "T2", "feed": 100},
            {"tool": "t2", "feed_mm": 90},
            {"material": "mdf", "feed": 100, "angle": 3}
        ]}})));
        let all = problems.join("\n");
        for want in [
            "`plunge.feed` must be above 0",
            "unknown sheet plunge setting `speed`",
            "`plunge.rules[1]` names neither a material nor a tool; the default is `plunge.feed`",
            "`plunge.rules[2].feed` is missing",
            "`plunge.rules[3].feed` must be above 0",
            "`plunge.rules[4].material` \"melamine\" isn't a CamCraft material",
            "`plunge.rules[6]` repeats an earlier rule's material and tool",
            "unknown sheet plunge setting `plunge.rules[7].angle`",
        ] {
            assert!(all.contains(want), "{want} in:\n{all}");
        }
        let (_, problems) = SheetSettings::parse(Some(&json!({"plunge": 5})));
        assert!(problems.join("\n").contains("sheet `plunge` must be a table: { feed, rules }"), "{problems:?}");
    }

    #[test]
    fn every_operation_plunges_at_the_shops_feed_never_faster_than_its_cut() {
        let p = plan(vec![
            op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:outA"], None),
            op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], None),
            op(OpKind::Holes, "1/4 Compression", &["sketch_chain:h35"], None),
        ]);
        // No plunge setting: CamCraft's own, and the answer says so.
        let (ops, steps) = plan_steps(&p, &features(), &settings(tabs()), PocketRoute::Pocket).unwrap();
        assert!(steps.iter().filter(|st| st["tool"] == "add_operation").all(|st| st["args"]["params"].get("plunge_feed").is_none()));
        let j = ops[0].json();
        assert_eq!(j["plunge"]["feed_mm_min"], json!(CAMCRAFT_PLUNGE_FEED));
        assert!(j["plunge"]["from"].as_str().unwrap().contains("CamCraft's own"), "{j}");
        // The shop's: on the holes' contour, the pocket's 2D Pocket and the cut-out's contour.
        let s = SheetSettings { plunge: PlungeSettings { feed: Some(1270.0), rules: Vec::new() }, ..settings(tabs()) };
        let (ops, steps) = plan_steps(&p, &features(), &s, PocketRoute::Pocket).unwrap();
        let adds: Vec<&Value> = steps.iter().filter(|st| st["tool"] == "add_operation").collect();
        assert_eq!(adds.iter().map(|st| st["args"]["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["contour", "pocket", "contour"]);
        assert!(adds.iter().all(|st| st["args"]["params"]["plunge_feed"] == json!(1270.0)), "{adds:?}");
        assert!(ops.iter().all(|o| o.json()["plunge"] == json!({"feed_mm_min": 1270.0, "from": "the shop's default (sheet.plunge.feed)"})));
        // Faster than the bit's cut (5080 mm/min): refused, naming both and where each came from.
        let fast = SheetSettings { plunge: PlungeSettings { feed: Some(1270.0), rules: vec![PlungeRule { material: None, tool: Some("1/4 Compression".into()), feed: 6000.0 }] }, ..settings(tabs()) };
        let e = plan_steps(&p, &features(), &fast, PocketRoute::Pocket).unwrap_err().join("\n");
        assert!(e.contains("the plunge feed of 6000 mm/min (the plunge rule for \"1/4 Compression\") is faster than \"1/4 Compression\"'s cut feed of 5080 mm/min"), "{e}");
        assert_eq!(e.matches("is faster than").count(), 3, "once for each operation: {e}");
    }

    #[test]
    fn feeds_come_from_the_tool_library_for_the_material_else_the_default_row() {
        let s = settings(HoldSettings::default());
        // MDF: T2's MDF row; the cut-out's contour gets its feed and stepdown.
        let p = SheetPlan { material: Some("MDF".into()), ..cut_out("T2 3/8 Compression", &["sketch_chain:a", "sketch_chain:b"]) };
        let (ops, steps) = plan_steps(&p, &two_parts(20.0, Some(19.0)), &s, PocketRoute::Circular).unwrap();
        let cut = steps.iter().find(|st| st["tool"] == "add_operation").unwrap();
        assert_eq!((cut["args"]["params"]["feed"].clone(), cut["args"]["params"]["stepdown"].clone()), (json!(10160.0), json!(9.525)));
        assert!(cut["args"]["params"].get("stepover").is_none(), "a contour has no stepover");
        assert!(ops[0].json()["feeds"]["from"].as_str().unwrap().contains("cutting data for MDF"));
        // Plywood: T2 has no plywood row, so its default row, said so.
        let p = SheetPlan { material: Some("plywood".into()), ..cut_out("T2 3/8 Compression", &["sketch_chain:a"]) };
        let (ops, steps) = plan_steps(&p, &two_parts(20.0, Some(19.0)), &s, PocketRoute::Circular).unwrap();
        let cut = steps.iter().find(|st| st["tool"] == "add_operation").unwrap();
        assert_eq!(cut["args"]["params"]["feed"], json!(5080.0));
        assert!(ops[0].json()["feeds"]["from"].as_str().unwrap().contains("default cutting data (it has none for plywood)"));
        // A pocket takes the stepover too.
        let p = SheetPlan { material: Some("mdf".into()), ..plan(vec![op(OpKind::Pocket, "1/4 Compression", &["sketch_chain:pk"], None)]) };
        let (_, steps) = plan_steps(&p, &features(), &s, PocketRoute::Pocket).unwrap();
        let pocket = steps.iter().find(|st| st["tool"] == "add_operation").unwrap();
        assert_eq!(pocket["args"]["params"]["feed"], json!(5080.0), "1/4 has only a default row");
        // A tool with no cutting data at all is refused, by name.
        let mut f = two_parts(20.0, Some(19.0));
        f.cutting.clear();
        let e = plan_steps(&cut_out("T2 3/8 Compression", &["sketch_chain:a"]), &f, &s, PocketRoute::Circular).unwrap_err().join("\n");
        assert!(e.contains("has no cutting data (feeds)") && e.contains("1200 mm/min"), "{e}");
        let rows = vec![CutRow { material: "mdf".into(), feed: Some(10160.0), stepdown: None, stepover: Some(3.0) }];
        assert_eq!(feeds_for(&rows, "T", Some("mdf")).unwrap().stepover, Some(3.0));
        assert_eq!(feeds_for(&rows, "T", Some("plywood")), None, "no row for it and no default row");
    }

    #[test]
    fn the_features_answer_says_where_the_gap_comes_from() {
        let j = two_parts(6.35, Some(6.249)).to_json();
        assert_eq!(j["part_gap"]["mm"], json!(6.249));
        assert!(j["part_gap"]["from"].as_str().unwrap().starts_with("the nest's record"));
        let j = two_parts(12.0, None).to_json();
        assert_eq!(j["part_gap"]["mm"], json!(12.0));
        assert!(j["part_gap"]["from"].as_str().unwrap().starts_with("the parts' outer boxes"));
        assert!(j["cut_out_tool"].as_str().unwrap().contains("no wider than part_gap.mm"));
    }

    // -----------------------------------------------------------------------------------------
    // TK2: the sheet's size and thickness from the nest
    // -----------------------------------------------------------------------------------------

    /// One LWPOLYLINE entity on `layer`, through the points `pts`.
    fn dxf_lwpolyline(layer: &str, pts: &[(f64, f64)]) -> String {
        let mut s = format!("0\nLWPOLYLINE\n8\n{layer}\n90\n{}\n70\n1\n", pts.len());
        for (x, y) in pts {
            s.push_str(&format!("10\n{x}\n20\n{y}\n"));
        }
        s
    }

    /// One LINE entity on `layer`, from `a` to `b` (group codes 10/20 and 11/21).
    fn dxf_line(layer: &str, a: (f64, f64), b: (f64, f64)) -> String {
        format!("0\nLINE\n8\n{layer}\n10\n{}\n20\n{}\n11\n{}\n21\n{}\n", a.0, a.1, b.0, b.1)
    }

    /// One CIRCLE entity on `layer`: its centre is its 10/20 point.
    fn dxf_circle(layer: &str, cx: f64, cy: f64, r: f64) -> String {
        format!("0\nCIRCLE\n8\n{layer}\n10\n{cx}\n20\n{cy}\n40\n{r}\n")
    }

    /// A DXF document with `entities` in its ENTITIES section. Its HEADER holds a point far away
    /// (`$EXTMIN`), which is not an entity and must not count.
    fn dxf_doc(entities: &[String]) -> String {
        let mut s = String::from("0\nSECTION\n2\nHEADER\n9\n$EXTMIN\n10\n-5000\n20\n-5000\n0\nENDSEC\n0\nSECTION\n2\nENTITIES\n");
        for e in entities {
            s.push_str(e);
        }
        s.push_str("0\nENDSEC\n0\nEOF\n");
        s
    }

    /// A sheet DXF in the form the nest writes: a STOCK border of `l` x `w` from 0,0, and one
    /// OUTLINE part inside it.
    fn sheet_dxf(l: f64, w: f64) -> String {
        dxf_doc(&[
            dxf_lwpolyline("STOCK", &[(0.0, 0.0), (l, 0.0), (l, w), (0.0, w)]),
            dxf_lwpolyline("OUTLINE", &[(100.0, 100.0), (400.0, 100.0), (400.0, 300.0), (100.0, 300.0)]),
        ])
    }

    fn assert_size(got: Result<(f64, f64), String>, want: (f64, f64)) {
        let (l, w) = got.unwrap();
        assert!((l - want.0).abs() < 1e-9 && (w - want.1).abs() < 1e-9, "the STOCK border reads as {l} x {w} mm, want {} x {} mm", want.0, want.1);
    }

    /// A sidecar as `pdm_nest_sheet_pull` writes it, with `thickness` (or null).
    fn sidecar_json(thickness: Option<f64>) -> String {
        json!({"nest": "N-42", "name": "Lobby tops", "sheet": 1, "thickness_mm": thickness, "material": "Plywood"}).to_string()
    }

    fn put(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    fn stock_sheet(thickness: f64) -> Sheet {
        Sheet { length: 2438.4, width: 1219.2, thickness }
    }

    #[test]
    fn stock_size_is_the_extent_of_the_points_on_the_stock_layer_only() {
        // An OUTLINE point far outside the border, a THROUGH circle outside it and the header's
        // point must not change the size.
        let text = dxf_doc(&[
            dxf_lwpolyline("STOCK", &[(0.0, 0.0), (2438.4, 0.0), (2438.4, 1219.2), (0.0, 1219.2)]),
            dxf_lwpolyline("OUTLINE", &[(100.0, 100.0), (900.0, 100.0), (3000.0, -200.0)]),
            dxf_circle("THROUGH", 3000.0, 2000.0, 35.0),
        ]);
        assert_size(stock_size_from_dxf(&text), (2438.4, 1219.2));
    }

    #[test]
    fn a_stock_border_drawn_as_four_lines_gives_the_same_size() {
        let (l, w) = (2438.4, 1219.2);
        let text = dxf_doc(&[
            dxf_line("STOCK", (0.0, 0.0), (l, 0.0)),
            dxf_line("STOCK", (l, 0.0), (l, w)),
            dxf_line("STOCK", (l, w), (0.0, w)),
            dxf_line("STOCK", (0.0, w), (0.0, 0.0)),
            dxf_lwpolyline("OUTLINE", &[(100.0, 100.0), (3000.0, -200.0)]),
        ]);
        assert_size(stock_size_from_dxf(&text), (l, w));
    }

    #[test]
    fn a_stock_border_away_from_the_origin_still_gives_its_size() {
        let text = dxf_doc(&[dxf_lwpolyline("STOCK", &[(100.0, 50.0), (2538.4, 50.0), (2538.4, 1269.2), (100.0, 1269.2)])]);
        assert_size(stock_size_from_dxf(&text), (2438.4, 1219.2));
    }

    #[test]
    fn a_dxf_with_windows_line_endings_gives_the_same_size() {
        let text = sheet_dxf(2438.4, 1219.2).replace('\n', "\r\n");
        assert_size(stock_size_from_dxf(&text), (2438.4, 1219.2));
    }

    #[test]
    fn a_sheet_with_no_stock_entity_is_refused_by_name() {
        let text = dxf_doc(&[dxf_lwpolyline("OUTLINE", &[(100.0, 100.0), (400.0, 100.0), (400.0, 300.0)])]);
        let err = stock_size_from_dxf(&text).unwrap_err();
        assert!(err.contains("no STOCK border"), "a sheet with no STOCK entity says so by name: {err}");
    }

    #[test]
    fn the_sidecar_beside_the_sheet_reads_back_every_field() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", &sidecar_json(Some(19.05)));
        assert_eq!(
            nest_sidecar(&dxf),
            Some(NestSidecar {
                nest: "N-42".into(),
                name: "Lobby tops".into(),
                sheet: 1,
                thickness_mm: Some(19.05),
                material: Some("Plywood".into()),
                // A sidecar written before the field had it reads `mount: None`.
                mount: None,
            }),
            "Sheet 1.dxf reads Sheet 1.nest beside it, every field"
        );
    }

    #[test]
    fn a_sidecar_mount_reads_back_its_holes_and_its_clearance() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        let text = json!({
            "nest": "N-42", "name": "Lobby tops", "sheet": 1, "thickness_mm": 19.05, "material": "Plywood",
            "mount": {
                "holes": [
                    { "x": 20.0, "y": 20.0, "diameter_mm": 8.0 },
                    { "x": 2418.4, "y": 1199.2, "diameter_mm": 8.0 },
                ],
                "achieved_clearance_mm": 12.5,
                "enough_room": true,
                "note": null,
            },
        })
        .to_string();
        put(dir.path(), "Sheet 1.nest", &text);
        assert_eq!(
            nest_sidecar(&dxf).unwrap().mount,
            Some(SheetMount {
                outside_tool_diameter_mm: None,
                holes: vec![
                    SheetMountHole { x: 20.0, y: 20.0, diameter_mm: 8.0 },
                    SheetMountHole { x: 2418.4, y: 1199.2, diameter_mm: 8.0 },
                ],
                achieved_clearance_mm: Some(12.5),
                enough_room: true,
                note: None,
            }),
            "the mount's holes and the clearance they achieved read back"
        );
    }

    #[test]
    fn a_missing_sidecar_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        assert_eq!(nest_sidecar(&dxf), None, "there is no Sheet 1.nest beside the DXF");
    }

    #[test]
    fn an_old_sidecar_is_read_when_there_is_no_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest.json", &sidecar_json(Some(19.05)));
        assert_eq!(nest_sidecar(&dxf).unwrap().thickness_mm, Some(19.05), "the old name is read");
        let (_, note) = resolve_sheet(&dxf, None).unwrap();
        assert_eq!(note["thickness_from"], "the nest (Sheet 1.nest.json)", "note: {note}");
    }

    #[test]
    fn the_new_sidecar_wins_when_both_are_there() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", &sidecar_json(Some(19.05)));
        put(dir.path(), "Sheet 1.nest.json", &sidecar_json(Some(28.575)));
        assert_eq!(nest_sidecar(&dxf).unwrap().thickness_mm, Some(19.05), "the new name wins");
        let (_, note) = resolve_sheet(&dxf, None).unwrap();
        assert_eq!(note["thickness_from"], "the nest (Sheet 1.nest)", "note: {note}");
    }

    #[test]
    fn a_sidecar_that_is_not_valid_json_gives_none() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", "{ \"nest\": \"N-42\", thickness_mm: 19.05");
        assert_eq!(nest_sidecar(&dxf), None, "a sidecar that doesn't parse is unreadable");
    }

    #[test]
    fn a_null_thickness_reads_as_none_and_the_rest_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", &sidecar_json(None));
        let side = nest_sidecar(&dxf).unwrap();
        assert_eq!(side.thickness_mm, None, "thickness_mm null reads as None");
        assert_eq!(side.nest, "N-42", "the other fields still read");
    }

    #[test]
    fn with_no_plan_sheet_the_size_comes_from_stock_and_the_thickness_from_the_nest() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", &sidecar_json(Some(19.05)));
        let (sheet, note) = resolve_sheet(&dxf, None).unwrap();
        assert!(
            (sheet.length - 2438.4).abs() < 1e-9 && (sheet.width - 1219.2).abs() < 1e-9 && (sheet.thickness - 19.05).abs() < 1e-9,
            "the sheet is {sheet:?}, want 2438.4 x 1219.2 x 19.05 mm"
        );
        assert_eq!(note["size_from"], "the STOCK border", "note: {note}");
        assert!(note["thickness_from"].as_str().unwrap().starts_with("the nest"), "note: {note}");
    }

    #[test]
    fn with_no_plan_sheet_and_no_sidecar_the_thickness_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        let err = resolve_sheet(&dxf, None).unwrap_err();
        assert!(err.contains("no sheet thickness"), "neither the plan nor a nest gives a thickness: {err}");
    }

    #[test]
    fn a_plan_sheet_that_matches_the_stock_is_used_and_its_thickness_is_from_the_plan() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        let (sheet, note) = resolve_sheet(&dxf, Some(&stock_sheet(19.05))).unwrap();
        assert!(
            (sheet.length - 2438.4).abs() < 1e-9 && (sheet.width - 1219.2).abs() < 1e-9 && (sheet.thickness - 19.05).abs() < 1e-9,
            "the sheet is {sheet:?}, want 2438.4 x 1219.2 x 19.05 mm"
        );
        assert_eq!(note["thickness_from"], "the plan", "note: {note}");
        assert_eq!(note["size_from"], "the STOCK border", "note: {note}");
    }

    #[test]
    fn a_plan_sheet_with_length_and_width_swapped_is_refused_as_another_sheet_size() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        let given = Sheet { length: 1219.2, width: 2438.4, thickness: 19.05 };
        let err = resolve_sheet(&dxf, Some(&given)).unwrap_err();
        assert!(err.contains("another sheet size"), "the plan's size is not the STOCK border's: {err}");
    }

    #[test]
    fn a_plan_thickness_and_the_nests_that_differ_are_refused_naming_both() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", &sidecar_json(Some(28.575)));
        let err = resolve_sheet(&dxf, Some(&stock_sheet(19.05))).unwrap_err();
        assert!(err.contains("19.05") && err.contains("28.575"), "the refusal names both thicknesses: {err}");
    }

    #[test]
    fn thicknesses_within_a_hundredth_of_a_mm_agree_and_the_nests_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", &sidecar_json(Some(19.05)));
        let (sheet, note) = resolve_sheet(&dxf, Some(&stock_sheet(19.055))).unwrap();
        assert!((sheet.thickness - 19.05).abs() < 1e-9, "19.055 and 19.05 agree within 0.01 mm; the nest's 19.05 is used: {sheet:?}");
        assert!(note["thickness_from"].as_str().unwrap().starts_with("the nest"), "note: {note}");
    }

    #[test]
    fn a_dxf_with_no_stock_border_is_refused_even_with_a_plan_sheet_and_a_nest() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(
            dir.path(),
            "Sheet 1.dxf",
            &dxf_doc(&[dxf_lwpolyline("OUTLINE", &[(100.0, 100.0), (400.0, 100.0), (400.0, 300.0)])]),
        );
        put(dir.path(), "Sheet 1.nest", &sidecar_json(Some(19.05)));
        let err = resolve_sheet(&dxf, Some(&stock_sheet(19.05))).unwrap_err();
        assert!(err.contains("no STOCK border"), "{err}");
    }

    #[test]
    fn a_nest_with_no_thickness_leaves_the_plans_thickness() {
        let dir = tempfile::tempdir().unwrap();
        let dxf = put(dir.path(), "Sheet 1.dxf", &sheet_dxf(2438.4, 1219.2));
        put(dir.path(), "Sheet 1.nest", &sidecar_json(None));
        let (sheet, note) = resolve_sheet(&dxf, Some(&stock_sheet(28.575))).unwrap();
        assert!((sheet.thickness - 28.575).abs() < 1e-9, "the nest gives no thickness, so the plan's is used: {sheet:?}");
        assert_eq!(note["thickness_from"], "the plan", "note: {note}");
    }

    #[test]
    fn the_end_points_of_stock_lines_count() {
        // Two open LINE entities: only their end points (group codes 11 and 21) reach the far
        // corner, so a reader of 10/20 alone would see a border 0 mm wide.
        let text = dxf_doc(&[dxf_line("STOCK", (0.0, 0.0), (2438.4, 0.0)), dxf_line("STOCK", (2438.4, 0.0), (2438.4, 1219.2))]);
        assert_size(stock_size_from_dxf(&text), (2438.4, 1219.2));
    }
}
