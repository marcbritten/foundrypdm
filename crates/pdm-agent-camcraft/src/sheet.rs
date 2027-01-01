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
    /// The check that a part can be screwed down through its inside cuts before the outside cut.
    /// `None` when the shop set no `hold.screw`: the check is not run, and the parts are held by
    /// the `hold` settings instead, named in the answer and the setup sheet.
    pub screw: Option<ScrewSettings>,
    /// A `hold.screw` table was given, even if incomplete or invalid. An incomplete or invalid
    /// table refuses the outside cut of a router plan that sets no hold of its own. The setup sheet
    /// names the table when a plan's own hold is used, so the check is off because of the table,
    /// not because the shop set none.
    pub screw_named: bool,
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

/// How a part is checked for being screwed down to the table through its inside cuts,
/// between the inside cuts and the outside cut (the router's programs 2 and 3). Every value
/// is a shop value, with no default: the shop that hasn't given the check its thresholds sets
/// no `hold.screw`, says so, and holds the parts by the `hold` settings instead.
#[derive(Clone, Debug, PartialEq)]
pub struct ScrewSettings {
    /// The least round hole diameter, mm, that takes the screw. A round hole is a screw hole
    /// only within the screw system's sizes — from this diameter up to [`head_diameter`](Self::head_diameter):
    /// a hole wider than the head plus clearance has no material around it for the head to bear
    /// on, so the check does not take it as a screw position.
    pub screw_diameter: f64,
    /// The screw head's diameter plus clearance, mm: a non-round inside cut-out no smaller than
    /// this (its shorter side), whose box centre lies inside it with the whole head clear of its
    /// wall, takes the head; a round hole within the screw's sizes takes it at its centre. Its
    /// radius is how far a screw keeps from the part outline. A round hole at most this wide
    /// still leaves the head material to bear on around it; wider, it is a cut-out, not a screw
    /// hole.
    pub head_diameter: f64,
    /// The least screw positions a part needs to be screwed down: with one alone it can turn.
    /// A part matching [`large_when`](Self::large_when) may be screwed with one position, the
    /// vacuum table holding the rest.
    pub min_positions: u32,
    /// A part longer than `.0` whose shorter side is over `.1` (mm) may be screwed with one
    /// position, the vacuum table holding the rest.
    pub large_when: Option<(f64, f64)>,
    /// Extra safety, mm, beyond the head radius and the outside-cut tool radius, how far a
    /// screw must stay from the part outline (the same rule as the mounting holes).
    pub safety_margin: f64,
}

impl ScrewSettings {
    /// How far a screw centre must stay from the part outline, mm: the head radius plus the
    /// outside-cut tool radius plus the safety margin (the mounting holes' clearance).
    fn clearance(&self, outside_tool: f64) -> f64 {
        self.head_diameter / 2.0 + outside_tool / 2.0 + self.safety_margin
    }
}

/// One part's hold-down through its inside cuts, as checked before the outside cut: where it
/// is screwed, or why it is held by the shop's `hold` settings instead.
#[derive(Clone, Debug, PartialEq)]
pub struct PartScrew {
    /// The part's OUTLINE contour, by the features' id.
    pub part: String,
    /// Screwed down through its inside cuts; else held by the `hold` settings.
    pub screwed: bool,
    /// The inside cuts the screws go through, when screwed (contour ids).
    pub positions: Vec<String>,
    /// Why the part is not screwed, when `screwed` is false.
    pub why: Option<String>,
    /// The hold the part gets in the outside cut: screwed, or the shop's fallback.
    pub hold: HoldKind,
    /// Tabs, when the hold is tabs.
    pub tabs: Option<u32>,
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
const HOLD_KEYS: [&str; 7] = ["default", "tabs", "by_size", "vacuum_when", "onion_skin", "onion_skin_mm", "screw"];
const SCREW_KEYS: [&str; 8] = ["screw_diameter", "screw_diameter_mm", "head_diameter", "head_diameter_mm", "min_positions", "large_when", "safety_margin", "safety_margin_mm"];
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

/// The `hold.screw` table: the shop's thresholds for checking a part can be screwed down
/// through its inside cuts before the outside cut. `None` when the table is absent or any
/// threshold is missing or bad — a table that names some thresholds but misses others is named
/// for every missing one, so it can't silently turn the check off.
fn parse_screw(sm: &serde_json::Map<String, Value>, unit: f64, problems: &mut Vec<String>) -> Option<ScrewSettings> {
    for k in sm.keys() {
        if !SCREW_KEYS.contains(&k.as_str()) {
            problems.push(format!("unknown sheet hold screw setting `{k}` (known: {})", SCREW_KEYS.join(", ")));
        }
    }
    let mut positive_length = |key: &str| match length(sm, key, unit, "hold.screw.", problems) {
        Some(n) if n > 0.0 => Some(n),
        Some(_) => {
            problems.push(format!("sheet `hold.screw.{key}` must be above 0"));
            None
        }
        None => None,
    };
    let screw_diameter = positive_length("screw_diameter");
    let head_diameter = positive_length("head_diameter");
    let safety_margin = match length(sm, "safety_margin", unit, "hold.screw.", problems) {
        Some(n) if n >= 0.0 => Some(n),
        Some(_) => {
            problems.push("sheet `hold.screw.safety_margin` must be a number of mm, 0 or more".into());
            None
        }
        None => None,
    };
    let min_positions = match sm.get("min_positions") {
        None => None,
        Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n >= 1) {
            Some(n) => Some(n),
            None => {
                problems.push("sheet `hold.screw.min_positions` must be a whole number of screw positions, 1 or more".into());
                None
            }
        },
    };
    let large_when = match sm.get("large_when") {
        None => None,
        Some(v) => {
            let side = |k: &str| v.get(k).and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0).map(|n| n * unit);
            match (side("longer_than"), side("wider_than"), v.as_object().map(serde_json::Map::len)) {
                (Some(l), Some(w), Some(2)) => Some((l, w)),
                _ => {
                    problems.push("sheet `hold.screw.large_when` must be { longer_than, wider_than } in `units`: a part longer than the first and wider than the second may be screwed with one position on the vacuum".into());
                    None
                }
            }
        }
    };
    // A threshold the table doesn't name would turn the check off without saying so: name it.
    for key in ["screw_diameter", "head_diameter", "min_positions", "safety_margin"] {
        if !sm.contains_key(key) && !sm.contains_key(&format!("{key}_mm")) {
            problems.push(format!("sheet `hold.screw.{key}` is missing: the screw check needs every threshold (screw_diameter, head_diameter, min_positions, safety_margin; large_when is optional)"));
        }
    }
    match (screw_diameter, head_diameter, min_positions, safety_margin) {
        (Some(screw_diameter), Some(head_diameter), Some(min_positions), Some(safety_margin)) => Some(ScrewSettings {
            screw_diameter,
            head_diameter,
            min_positions,
            large_when,
            safety_margin,
        }),
        _ => None,
    }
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
                    if let Some(sc) = hm.get("screw") {
                        s.hold.screw_named = true;
                        match sc.as_object() {
                            None => problems.push("sheet `hold.screw` must be a table: { screw_diameter, head_diameter, min_positions, large_when, safety_margin }".into()),
                            Some(sm) => s.hold.screw = parse_screw(sm, unit, &mut problems),
                        }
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

pub(crate) fn path_js(p: &Path) -> String {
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

    /// The diameter when the contour is one full circle, including one drawn
    /// as two arcs.
    pub fn circle(&self) -> Option<f64> {
        let [w, h] = self.size();
        let round = self.closed && self.primitives <= 2 && (w - h).abs() <= TOL && w > 0.0;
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
    /// Each OUTLINE and THROUGH contour's geometry from the sheet DXF
    /// ([`Features::match_dxf_contours`]), by contour id. Empty until matched; the screw check
    /// runs only when every outline's and every through contour's ring is here.
    pub contour_rings: BTreeMap<String, Ring>,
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
        Ok(Features { chains, tools, cutting, recorded_gap: None, contour_rings: BTreeMap::new() })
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
        // The sheet DXF's 0,0 corner is the min corner of the STOCK chain, in CamCraft's job frame.
        // `from_answer` keeps exactly one STOCK chain. A `Features` built another way may have none;
        // then the field is null.
        let origin = self
            .chains
            .iter()
            .find(|c| layer_role(&c.layer) == Role::Stock)
            .map(|s| s.min);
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
                let centre = origin.map_or(Value::Null, |o| {
                    json!([
                        (c.min[0] + c.max[0]) / 2.0 - o[0],
                        (c.min[1] + c.max[1]) / 2.0 - o[1]
                    ])
                });
                json!({
                    "id": c.id,
                    "layer": c.layer,
                    "role": role,
                    "depth": depth,
                    "circle_diameter": c.circle(),
                    "size": [w, h],
                    "centre_from_sheet_corner": centre,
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

    /// Give every OUTLINE and THROUGH contour its geometry from the sheet DXF: the DXF's rings
    /// (each contour as the connected LINE, ARC, CIRCLE and LWPOLYLINE entities the nest writes
    /// on its layer) matched to the read's contours on their boxes. The read is centred on the
    /// stock, but the nest DXF starts at the stock corner. So the rings are first moved into the
    /// read's frame by the STOCK border (see [`stock_shift`]), and the rings kept are in that
    /// frame. A contour whose ring can't be matched or built gets none, and the screw check does
    /// not run without every contour's ring.
    pub fn match_dxf_contours(&mut self, dxf: &str) {
        let rings: Vec<Ring> = rings_by_layer(dxf).into_values().flatten().collect();
        let [dx, dy] = stock_shift(&self.chains, &rings);
        let rings: Vec<Ring> = rings.iter().map(|r| r.translated(dx, dy)).collect();
        self.contour_rings.clear();
        for c in &self.chains {
            let role = layer_role(&c.layer);
            if !matches!(role, Role::Outline | Role::Feature(Depth::Through)) || !c.closed {
                continue;
            }
            let matched: Vec<&Ring> = rings
                .iter()
                .filter(|r| layer_role(&r.layer) == role)
                .filter(|r| {
                    (0..2).all(|k| (r.min[k] - c.min[k]).abs() <= TOL && (r.max[k] - c.max[k]).abs() <= TOL)
                })
                .collect();
            // One ring on the contour's box: the read and the DXF agree on the contour. Two rings
            // on one box (or none) leave the contour without geometry, and its part unverified.
            if let [ring] = matched.as_slice() {
                self.contour_rings.insert(c.id.clone(), (*ring).clone());
            }
        }
    }
}

/// The shift, mm, that moves the sheet DXF's frame onto the read's frame. The read is centred on
/// the stock and the DXF starts at the stock corner, so the shift takes the DXF's STOCK border
/// corner to the read's STOCK chain corner. There is no shift unless the DXF has exactly one
/// STOCK ring, the read has exactly one STOCK chain, and both are the same size.
fn stock_shift(chains: &[Chain], rings: &[Ring]) -> [f64; 2] {
    let dxf_stock: Vec<&Ring> = rings
        .iter()
        .filter(|r| layer_role(&r.layer) == Role::Stock)
        .collect();
    let read_stock: Vec<&Chain> = chains
        .iter()
        .filter(|c| layer_role(&c.layer) == Role::Stock)
        .collect();
    let (ring, chain) = match (dxf_stock.as_slice(), read_stock.as_slice()) {
        ([ring], [chain]) => (ring, chain),
        _ => return [0.0, 0.0],
    };
    let d = [chain.min[0] - ring.min[0], chain.min[1] - ring.min[1]];
    let same_size = (0..2).all(|k| ((chain.max[k] - ring.max[k]) - d[k]).abs() <= TOL);
    if same_size { d } else { [0.0, 0.0] }
}

// ---------------------------------------------------------------------------------------------
// The sheet DXF's contour geometry (the screw check's outlines and inside cuts)
// ---------------------------------------------------------------------------------------------

/// How far an arc's flattening may cut inside it, mm: the flattened ring is then within this of
/// the real one everywhere, so a distance read off it is wrong by at most this much. The screw
/// check keeps [`FLAT_SAG`] more clearance than it measures, for that.
const FLAT_SAG: f64 = 0.01;
/// How close two DXF points must be to be the same point of a contour, mm.
const JOIN_TOL: f64 = 0.01;
/// How close a point may be to a ring's wall and still count as on it, mm.
const ON_TOL: f64 = 0.02;

/// One sheet contour's geometry, read from the sheet DXF: the closed ring the contour is made
/// of, flattened to a polygon fine enough (each arc within [`FLAT_SAG`] of the arc) that the
/// distances and containment read off it are wrong by at most that much. The screw check keeps
/// [`FLAT_SAG`] more clearance than it measures, for that. The read's contours give only boxes
/// ([`Chain`]); this is the geometry the check tells parts from their inside cuts with.
#[derive(Clone, Debug, PartialEq)]
pub struct Ring {
    layer: String,
    /// The ring's exact box, mm (arc extremes included), for matching the read's contours.
    min: [f64; 2],
    max: [f64; 2],
    /// The ring's points in order (arcs flattened), closed implicitly.
    flat: Vec<(f64, f64)>,
    /// The ring's area, mm² (the flattened polygon's |shoelace|), for the innermost-owner rule.
    area: f64,
}

impl Ring {
    /// This ring moved by (`dx`, `dy`), mm: its box and every one of its points. Its layer and
    /// area stay the same.
    fn translated(&self, dx: f64, dy: f64) -> Ring {
        Ring {
            layer: self.layer.clone(),
            min: [self.min[0] + dx, self.min[1] + dy],
            max: [self.max[0] + dx, self.max[1] + dy],
            flat: self.flat.iter().map(|&(x, y)| (x + dx, y + dy)).collect(),
            area: self.area,
        }
    }

    /// The least distance, mm, from `p` to the ring.
    fn distance(&self, p: (f64, f64)) -> f64 {
        let n = self.flat.len();
        if n < 2 {
            return f64::INFINITY;
        }
        let mut best = f64::INFINITY;
        for i in 0..n {
            best = best.min(point_seg_dist(p, self.flat[i], self.flat[(i + 1) % n]));
        }
        best
    }

    /// True when `p` lies inside the ring (a ray to +x crosses the ring an odd number of times;
    /// a point on the wall is not decided here — [`Ring::holds_point`] covers it).
    fn contains_point(&self, p: (f64, f64)) -> bool {
        point_in_ring(p, &self.flat)
    }

    /// True when `p` lies inside the ring or on its wall (within [`ON_TOL`] of it).
    fn holds_point(&self, p: (f64, f64)) -> bool {
        self.contains_point(p) || self.distance(p) <= ON_TOL
    }

    /// True when `inner` lies wholly inside this ring: its box inside this box, and every one of
    /// its points inside or on this wall. (For rings that don't cross — a nest's parts don't —
    /// that is containment; where they do, the answer is only as good as the vertices.)
    fn contains_ring(&self, inner: &Ring) -> bool {
        (0..2).all(|k| inner.min[k] >= self.min[k] - TOL && inner.max[k] <= self.max[k] + TOL)
            && inner.flat.iter().all(|v| self.holds_point(*v))
    }
}

/// The distance between two points.
fn point_dist(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// The least distance, mm, from `p` to the segment `a`–`b`.
fn point_seg_dist(p: (f64, f64), a: (f64, f64), b: (f64, f64)) -> f64 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let len2 = abx * abx + aby * aby;
    if len2 < 1e-18 {
        return point_dist(p, a);
    }
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / len2).clamp(0.0, 1.0);
    point_dist(p, (a.0 + t * abx, a.1 + t * aby))
}

/// True when `p` lies inside the closed polygon `ring` (a ray to +x crosses its edges an odd
/// number of times). A point on an edge is not decided here.
fn point_in_ring(p: (f64, f64), ring: &[(f64, f64)]) -> bool {
    let mut inside = false;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        if (a.1 > p.1) != (b.1 > p.1) {
            let x = a.0 + (p.1 - a.1) * (b.0 - a.0) / (b.1 - a.1);
            if p.0 < x {
                inside = !inside;
            }
        }
    }
    inside
}

/// The polygon's area, mm² (the |shoelace| of its points).
fn polygon_area(ring: &[(f64, f64)]) -> f64 {
    let mut sum = 0.0;
    for i in 0..ring.len() {
        let a = ring[i];
        let b = ring[(i + 1) % ring.len()];
        sum += a.0 * b.1 - b.0 * a.1;
    }
    (sum / 2.0).abs()
}

/// One contour segment as the DXF gives it: a line, or an arc (centre, radius, start angle in
/// radians, and sweep in radians). A positive sweep runs counter-clockwise from the start angle,
/// a negative one clockwise. The arc's points run from its start to its end in walk order.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Seg {
    Line { a: (f64, f64), b: (f64, f64) },
    Arc { c: (f64, f64), r: f64, a0: f64, sweep: f64 },
}

impl Seg {
    /// The segment walked the other way: a line runs from its other end; an arc starts at its
    /// old end and sweeps back through the same points with the opposite sign.
    fn reversed(self) -> Seg {
        match self {
            Seg::Line { a, b } => Seg::Line { a: b, b: a },
            Seg::Arc { c, r, a0, sweep } => Seg::Arc { c, r, a0: a0 + sweep, sweep: -sweep },
        }
    }

    /// The segment from `a` to `b` with the polyline vertex's bulge: a line when the bulge is
    /// (nearly) zero, else the arc it names, starting at `a` (a positive bulge: CCW from `a` to
    /// `b`; a negative one: CW from `a` to `b`).
    fn from_bulge(a: (f64, f64), b: (f64, f64), bulge: f64) -> Option<Seg> {
        let l = point_dist(a, b);
        if l <= 1e-9 || bulge.abs() <= 1e-9 {
            return Some(Seg::Line { a, b });
        }
        let s = bulge * l / 2.0; // the signed sagitta
        let r = (l * l / 4.0 + s * s) / (2.0 * s.abs());
        let mid = ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
        // The centre lies on the chord's normal, `r - |s|` from its midpoint: left of `a`→`b`
        // for a positive bulge, right for a negative one.
        let (nx, ny) = (-(b.1 - a.1) / l, (b.0 - a.0) / l);
        let sign = if bulge > 0.0 { 1.0 } else { -1.0 };
        let d = r - s.abs();
        let c = (mid.0 + sign * nx * d, mid.1 + sign * ny * d);
        let (a0, sweep) = if bulge > 0.0 {
            let a0 = (a.1 - c.1).atan2(a.0 - c.0);
            let a1 = (b.1 - c.1).atan2(b.0 - c.0);
            (a0, (a1 - a0).rem_euclid(std::f64::consts::TAU))
        } else {
            // A negative bulge runs CW from `a` to `b`: it starts at `a`, and its sweep is the
            // CCW sweep from `b` to `a`, negated.
            let a0 = (a.1 - c.1).atan2(a.0 - c.0);
            let b0 = (b.1 - c.1).atan2(b.0 - c.0);
            (a0, -(a0 - b0).rem_euclid(std::f64::consts::TAU))
        };
        // A full turn (the ends meet) keeps the direction of its sweep.
        let sweep = if sweep.abs() < 1e-9 { std::f64::consts::TAU.copysign(sweep) } else { sweep };
        Some(Seg::Arc { c, r, a0, sweep })
    }
}

/// An entity's curve: open segments to chain with its neighbours, or a closed entity on its own.
#[derive(Clone, Debug)]
enum Curve {
    /// Segments in order, from `a` to `b`.
    Open { a: (f64, f64), b: (f64, f64), segs: Vec<Seg> },
    /// Segments of a closed entity (a circle, a closed polyline).
    Closed { segs: Vec<Seg> },
}

/// One DXF entity being read, before its curve is built. Lengths start at NaN: an entity that
/// never gives one has no curve.
struct Ent {
    kind: String,
    layer: String,
    // LINE: start (10/20), end (11/21).
    ax: f64,
    ay: f64,
    bx: f64,
    by: f64,
    // CIRCLE / ARC: centre (10/20), radius (40); ARC: angles in degrees (50/51).
    cx: f64,
    cy: f64,
    rad: f64,
    a0: f64,
    a1: f64,
    // LWPOLYLINE: closed (70), vertices (10/20) with their bulge (42).
    closed: bool,
    verts: Vec<((f64, f64), f64)>,
    vx: Option<f64>,
    vy: Option<f64>,
}

impl Default for Ent {
    fn default() -> Self {
        Ent {
            kind: String::new(),
            layer: String::new(),
            ax: f64::NAN,
            ay: f64::NAN,
            bx: f64::NAN,
            by: f64::NAN,
            cx: f64::NAN,
            cy: f64::NAN,
            rad: f64::NAN,
            a0: f64::NAN,
            a1: f64::NAN,
            closed: false,
            verts: Vec::new(),
            vx: None,
            vy: None,
        }
    }
}

impl Ent {
    /// The entity's curve, when the check reads the entity type and its values.
    fn curve(&self) -> Option<Curve> {
        let fin = |v: f64| v.is_finite();
        match self.kind.as_str() {
            "LINE" if fin(self.ax) && fin(self.ay) && fin(self.bx) && fin(self.by) => Some(Curve::Open {
                a: (self.ax, self.ay),
                b: (self.bx, self.by),
                segs: vec![Seg::Line { a: (self.ax, self.ay), b: (self.bx, self.by) }],
            }),
            "CIRCLE" if fin(self.cx) && fin(self.cy) && fin(self.rad) && self.rad > 0.0 => Some(Curve::Closed {
                segs: vec![Seg::Arc { c: (self.cx, self.cy), r: self.rad, a0: 0.0, sweep: std::f64::consts::TAU }],
            }),
            "ARC" if fin(self.cx) && fin(self.cy) && fin(self.rad) && self.rad > 0.0 && fin(self.a0) && fin(self.a1) => {
                let a0 = self.a0.to_radians();
                let mut sweep = (self.a1 - self.a0).to_radians().rem_euclid(std::f64::consts::TAU);
                if sweep < 1e-9 {
                    sweep = std::f64::consts::TAU;
                }
                Some(Curve::Open {
                    a: (self.cx + self.rad * a0.cos(), self.cy + self.rad * a0.sin()),
                    b: (self.cx + self.rad * (a0 + sweep).cos(), self.cy + self.rad * (a0 + sweep).sin()),
                    segs: vec![Seg::Arc { c: (self.cx, self.cy), r: self.rad, a0, sweep }],
                })
            }
            "LWPOLYLINE" if self.verts.len() >= 2 && self.verts.iter().all(|((x, y), bulge)| x.is_finite() && y.is_finite() && bulge.is_finite()) => {
                let n = self.verts.len();
                let mut segs = Vec::new();
                for i in 0..n {
                    let (a, bulge) = self.verts[i];
                    let b = if self.closed {
                        self.verts[(i + 1) % n].0
                    } else if i + 1 < n {
                        self.verts[i + 1].0
                    } else {
                        break;
                    };
                    if let Some(s) = Seg::from_bulge(a, b, bulge) {
                        segs.push(s);
                    }
                }
                if segs.is_empty() {
                    return None;
                }
                if self.closed {
                    Some(Curve::Closed { segs })
                } else {
                    Some(Curve::Open { a: self.verts[0].0, b: self.verts[n - 1].0, segs })
                }
            }
            _ => None,
        }
    }
}

/// The DXF's ENTITIES as (layer, curve) pairs: each entity the check reads (LINE, ARC, CIRCLE,
/// LWPOLYLINE) becomes its curve; any other entity (text, splines, ...) is skipped.
fn dxf_curves(text: &str) -> Vec<(String, Curve)> {
    let mut out: Vec<(String, Curve)> = Vec::new();
    let mut e = Ent::default();
    let mut in_entities = false;
    let mut section_name_next = false;
    let mut lines = text.lines().map(str::trim);
    let number = |value: &str| value.parse::<f64>().ok().unwrap_or(f64::NAN);
    while let (Some(code), Some(value)) = (lines.next(), lines.next()) {
        match code.parse::<u32>() {
            Ok(0) => {
                if in_entities && let Some(curve) = e.curve() {
                    out.push((e.layer.clone(), curve));
                }
                e = Ent::default();
                e.kind = value.to_string();
                section_name_next = value == "SECTION";
                if value == "ENDSEC" {
                    in_entities = false;
                }
            }
            Ok(2) if section_name_next => {
                in_entities = value == "ENTITIES";
                section_name_next = false;
            }
            Ok(8) if in_entities => e.layer = value.to_string(),
            Ok(10) if in_entities => match e.kind.as_str() {
                "LINE" => e.ax = number(value),
                "CIRCLE" | "ARC" => e.cx = number(value),
                "LWPOLYLINE" => {
                    e.vx = Some(number(value));
                }
                _ => {}
            },
            Ok(20) if in_entities => match e.kind.as_str() {
                "LINE" => e.ay = number(value),
                "CIRCLE" | "ARC" => e.cy = number(value),
                "LWPOLYLINE" => {
                    e.vy = Some(number(value));
                    if let (Some(x), Some(y)) = (e.vx.take(), e.vy.take()) {
                        e.verts.push(((x, y), 0.0));
                    }
                }
                _ => {}
            },
            Ok(11) if in_entities && e.kind == "LINE" => e.bx = number(value),
            Ok(21) if in_entities && e.kind == "LINE" => e.by = number(value),
            Ok(40) if in_entities && (e.kind == "CIRCLE" || e.kind == "ARC") => e.rad = number(value),
            Ok(42) if in_entities && e.kind == "LWPOLYLINE" => {
                if let Some(last) = e.verts.last_mut() {
                    last.1 = number(value);
                }
            }
            Ok(50) if in_entities && e.kind == "ARC" => e.a0 = number(value),
            Ok(51) if in_entities && e.kind == "ARC" => e.a1 = number(value),
            Ok(70) if in_entities && e.kind == "LWPOLYLINE" => e.closed = value.parse::<u32>().is_ok_and(|v| v & 1 == 1),
            _ => {}
        }
    }
    if in_entities && let Some(curve) = e.curve() {
        out.push((e.layer.clone(), curve));
    }
    out
}

/// The arc's points, flattened to segments whose sagitta is at most [`FLAT_SAG`]: the first
/// point is the arc's start, the last its end. A negative `sweep` runs the points clockwise.
fn flatten_arc(c: (f64, f64), r: f64, a0: f64, sweep: f64, out: &mut Vec<(f64, f64)>) {
    let theta_max = 2.0 * (1.0 - FLAT_SAG / r).clamp(-1.0, 1.0).acos();
    let n = ((sweep.abs() / theta_max).ceil() as usize).clamp(1, 8192);
    for i in 0..=n {
        let a = a0 + sweep * (i as f64) / (n as f64);
        out.push((c.0 + r * a.cos(), c.1 + r * a.sin()));
    }
}

/// One ring from its segments: the flattened points (arcs within [`FLAT_SAG`]), the exact box
/// (arc extremes included) and the area. `None` when there is too little of a ring.
fn ring_from_segs(layer: &str, segs: &[Seg]) -> Option<Ring> {
    let mut flat: Vec<(f64, f64)> = Vec::new();
    let mut min = [f64::INFINITY, f64::INFINITY];
    let mut max = [f64::NEG_INFINITY, f64::NEG_INFINITY];
    let mut grow = |p: (f64, f64)| {
        min[0] = min[0].min(p.0);
        max[0] = max[0].max(p.0);
        min[1] = min[1].min(p.1);
        max[1] = max[1].max(p.1);
    };
    for seg in segs {
        match *seg {
            Seg::Line { a, b } => {
                flat.push(a);
                flat.push(b);
                grow(a);
                grow(b);
            }
            Seg::Arc { c, r, a0, sweep } => {
                flatten_arc(c, r, a0, sweep, &mut flat);
                let start = (c.0 + r * a0.cos(), c.1 + r * a0.sin());
                let end = (c.0 + r * (a0 + sweep).cos(), c.1 + r * (a0 + sweep).sin());
                grow(start);
                grow(end);
                // The box extremes the arc reaches: where it crosses each axis direction. The
                // arc covers the counter-clockwise span from `lo`, whichever way it is walked.
                let (lo, span) = if sweep < 0.0 { (a0 + sweep, -sweep) } else { (a0, sweep) };
                for k in 0..4 {
                    let axis = k as f64 * std::f64::consts::FRAC_PI_2;
                    if (axis - lo).rem_euclid(std::f64::consts::TAU) <= span + 1e-9 {
                        grow((c.0 + r * axis.cos(), c.1 + r * axis.sin()));
                    }
                }
            }
        }
    }
    if flat.len() < 3 {
        return None;
    }
    Some(Ring { layer: layer.to_string(), min, max, area: polygon_area(&flat), flat })
}

/// An open curve left to chain into a ring: its two endpoints and its segments.
type OpenCurve = ((f64, f64), (f64, f64), Vec<Seg>);

/// The rings of one layer: closed entities on their own, open entities chained by their
/// endpoints ([`JOIN_TOL`]). An open chain that doesn't close gives no ring (the read refuses
/// open contours, so this only happens when the DXF and the read disagree).
fn layer_rings(layer: &str, curves: Vec<Curve>) -> Vec<Ring> {
    let mut rings: Vec<Ring> = Vec::new();
    let mut open: Vec<OpenCurve> = Vec::new();
    for curve in curves {
        match curve {
            Curve::Closed { segs } => rings.extend(ring_from_segs(layer, &segs)),
            Curve::Open { a, b, segs } => open.push((a, b, segs)),
        }
    }
    while let Some((start, end0, segs)) = open.pop() {
        let mut segs = segs;
        let mut end = end0;
        let mut closed = point_dist(start, end) <= JOIN_TOL;
        while !closed {
            // The next curve at `end`, walked forwards or backwards.
            if let Some(i) = open.iter().position(|(sa, _, _)| point_dist(end, *sa) <= JOIN_TOL) {
                let (_, sb, more) = open.remove(i);
                segs.extend(more);
                end = sb;
            } else if let Some(i) = open.iter().position(|(_, sb, _)| point_dist(end, *sb) <= JOIN_TOL) {
                let (sa, _, more) = open.remove(i);
                segs.extend(more.into_iter().rev().map(Seg::reversed));
                end = sa;
            } else {
                break; // an open chain: no ring from it
            }
            closed = point_dist(start, end) <= JOIN_TOL;
        }
        if closed {
            rings.extend(ring_from_segs(layer, &segs));
        }
    }
    rings
}

/// The sheet DXF's contour geometry: its rings by layer, each contour's entities chained into
/// the ring the nest wrote it as.
fn rings_by_layer(text: &str) -> BTreeMap<String, Vec<Ring>> {
    let mut curves: BTreeMap<String, Vec<Curve>> = BTreeMap::new();
    for (layer, curve) in dxf_curves(text) {
        curves.entry(layer).or_default().push(curve);
    }
    curves
        .into_iter()
        .map(|(layer, curves)| {
            let rings = layer_rings(&layer, curves);
            (layer, rings)
        })
        .collect()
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
    /// The outside cut with no hold in the plan: each part is checked for screwing down
    /// through its inside cuts (the shop's `hold.screw` thresholds); a part that can't be
    /// held that way is held by the shop's `hold` settings instead, and named.
    ScrewCheck,
    /// The outside cut with no hold in the plan and no `hold.screw` thresholds: a part with an inside
    /// cut is held as screwed down through it, not verified; a part with no inside cut can't be, so
    /// it gets the shop's `hold` settings when the shop has them.
    InsideCutsOrShop,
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

/// A contour lies in the box of `outer` (touching its wall counts).
fn in_box(outer: &Chain, inner: &Chain) -> bool {
    (0..2).all(|k| inner.min[k] >= outer.min[k] - TOL && inner.max[k] <= outer.max[k] + TOL)
}

/// The outlines with their rings from the sheet DXF, for the ownership rule.
fn outlined_rings(features: &Features) -> Vec<(&Chain, &Ring)> {
    features
        .chains
        .iter()
        .filter(|c| layer_role(&c.layer) == Role::Outline)
        .filter_map(|c| features.contour_rings.get(&c.id).map(|r| (c, r)))
        .collect()
}

/// The part a contour belongs to: the innermost outline that holds its ring wholly (a part
/// nested in another's cut-out owns its own inside cuts, and a neighbouring part's holes are
/// never counted for it). `None` when no outline holds it, or its ring isn't known.
fn contour_owner<'a>(c: &'a Chain, rings: &'a BTreeMap<String, Ring>, outlines: &'a [(&'a Chain, &'a Ring)]) -> Option<&'a Chain> {
    let ring = rings.get(&c.id)?;
    outlines
        .iter()
        .filter(|(_, r)| r.contains_ring(ring))
        .min_by(|(a, ra), (b, rb)| ra.area.total_cmp(&rb.area).then_with(|| a.id.cmp(&b.id)))
        .map(|(o, _)| *o)
}

/// One part (an OUTLINE contour) checked for being screwed down through its inside cuts, before
/// the outside cut. Its screw positions are its own THROUGH contours — the innermost outline
/// holding each decides whose it is, so a part nested in this one's cut-out, or one beside it,
/// never contributes its cuts — that take a screw (a round hole from the screw's diameter to
/// the head's; a non-round cut-out at least the head across whose box centre lies inside the
/// cut-out with the whole head clear of its wall, so a diagonal slot or an L, C or ring-shaped
/// cut-out can't put the screw over solid material), that hold no other part
/// themselves, and that keep the shop's clearance to the part's real outline: the outline read
/// from the sheet DXF ([`Features::match_dxf_contours`]), not the contour's box, so a round
/// part's corner box can't overstate the clearance. The part is screwed when it has enough
/// positions, or one on a large part the vacuum table holds. The check needs every outline's
/// and every through contour's ring from the DXF; without them it verifies nothing.
fn part_screw(part: &Chain, features: &Features, screw: &ScrewSettings, outside_tool: Option<f64>) -> PartScrew {
    let tool = match outside_tool {
        Some(t) => t,
        None => {
            return PartScrew {
                part: part.id.clone(),
                screwed: false,
                positions: Vec::new(),
                why: Some("the outside tool isn't in the template, so the clearance to it can't be checked".into()),
                hold: HoldKind::Vacuum,
                tabs: None,
            };
        }
    };
    let outlines = outlined_rings(features);
    let outline_total = features.chains.iter().filter(|c| layer_role(&c.layer) == Role::Outline).count();
    let throughs: Vec<&Chain> = features
        .chains
        .iter()
        .filter(|c| c.closed && layer_role(&c.layer) == Role::Feature(Depth::Through))
        .collect();
    let expected = outline_total + throughs.len();
    if outlines.len() != outline_total || throughs.iter().any(|c| !features.contour_rings.contains_key(&c.id)) {
        return PartScrew {
            part: part.id.clone(),
            screwed: false,
            positions: Vec::new(),
            why: Some(format!(
                "the sheet DXF doesn't give the geometry of every outline and through contour ({} of {} matched), so a part's inside cuts can't be told from another part's",
                features.contour_rings.len(),
                expected
            )),
            hold: HoldKind::Vacuum,
            tabs: None,
        };
    }
    let Some(part_ring) = features.contour_rings.get(&part.id) else {
        return PartScrew {
            part: part.id.clone(),
            screwed: false,
            positions: Vec::new(),
            why: Some("the sheet DXF doesn't give the geometry of this part's outline".into()),
            hold: HoldKind::Vacuum,
            tabs: None,
        };
    };
    let keep = screw.clearance(tool);
    // Screw positions: the part's own through contours that take a screw at their size and hold
    // no part of their own.
    let mut sized: Vec<&Chain> = Vec::new();
    let mut holds_part = 0usize;
    for c in &throughs {
        // The cheap pre-filter: the part's box must hold the contour's box.
        if !in_box(part, c) {
            continue;
        }
        let Some(cr) = features.contour_rings.get(&c.id) else { continue };
        let owner = contour_owner(c, &features.contour_rings, &outlines).map(|o| o.id.as_str());
        if owner != Some(part.id.as_str()) {
            continue;
        }
        // A cut-out that holds another part takes no screw: the part sits where it would go.
        if outlines.iter().any(|(_, r)| cr.contains_ring(r)) {
            holds_part += 1;
            continue;
        }
        // A cut-out inside another inside cut of the same part takes no
        // screw: it is the loose piece of a ring cut, or a hole in a
        // cut-out, and a screw there holds nothing. A cut-out whose head
        // would overlap another inside cut inside it takes none either.
        // (A nested part's hole lies in the host's cut-out geometrically,
        // but its owner is the nested part, not this one.)
        if throughs
            .iter()
            .filter(|o| o.id != c.id)
            .filter(|o| {
                contour_owner(o, &features.contour_rings, &outlines)
                    .is_some_and(|owner| owner.id == part.id)
            })
            .any(|o| features.contour_rings.get(&o.id).is_some_and(|or| or.contains_ring(cr)))
        {
            continue;
        }
        if throughs
            .iter()
            .filter(|o| o.id != c.id)
            .filter(|o| {
                contour_owner(o, &features.contour_rings, &outlines)
                    .is_some_and(|owner| owner.id == part.id)
            })
            .any(|o| {
                features.contour_rings.get(&o.id).is_some_and(|or| {
                    // A contour inside this cut-out whose wall the head at
                    // the candidate's centre would overlap.
                    cr.contains_ring(or)
                        && or.distance(((c.min[0] + c.max[0]) / 2.0, (c.min[1] + c.max[1]) / 2.0))
                            < screw.head_diameter / 2.0
                })
            })
        {
            continue;
        }
        // A round hole within the screw system's sizes takes the screw with the head bearing on
        // the material around it; wider than the head plus clearance it is a cut-out, not a
        // screw hole. A non-round cut-out takes the screw only when the whole head fits in it at
        // its box centre: the box size alone would let a diagonal slot, or a concave/L/C/ring
        // shape whose box centre lies over solid material (or too close to its wall), pass.
        let takes_screw = match c.circle() {
            Some(d) => d + TOL >= screw.screw_diameter && d <= screw.head_diameter + TOL,
            None => {
                let centre = ((c.min[0] + c.max[0]) / 2.0, (c.min[1] + c.max[1]) / 2.0);
                // A cut-out exactly the head's size keeps the head at its
                // centre: the TOL slack covers both that and the FLAT_SAG the
                // flattened ring understates the wall by.
                shorter_side(c) + TOL >= screw.head_diameter
                    && cr.contains_point(centre)
                    && cr.distance(centre) >= screw.head_diameter / 2.0 - TOL
            }
        };
        if takes_screw {
            sized.push(*c);
        }
    }
    // The clearance to the part's real outline, read from the DXF: a position keeps the shop's
    // clearance plus the flattening tolerance the ring is read with.
    let mut positions: Vec<&Chain> = Vec::new();
    for c in sized.iter().copied() {
        let centre = ((c.min[0] + c.max[0]) / 2.0, (c.min[1] + c.max[1]) / 2.0);
        if part_ring.distance(centre) >= keep + FLAT_SAG {
            // Two contours at one centre (a ring cut's outer and inner) are
            // one screw position, not two.
            if positions
                .iter()
                .any(|p| point_dist(centre, ((p.min[0] + p.max[0]) / 2.0, (p.min[1] + p.max[1]) / 2.0)) <= TOL)
            {
                continue;
            }
            positions.push(c);
        }
    }
    let large = screw.large_when.is_some_and(|(l, w)| longest_side(part) > l + TOL && shorter_side(part) > w + TOL);
    // `hold` and `tabs` are set by [`part_hold`], which knows the part's hold.
    if positions.len() as u32 >= screw.min_positions || large && !positions.is_empty() {
        PartScrew {
            part: part.id.clone(),
            screwed: true,
            positions: positions.iter().map(|c| c.id.clone()).collect(),
            why: None,
            hold: HoldKind::Vacuum,
            tabs: None,
        }
    } else {
        PartScrew {
            part: part.id.clone(),
            screwed: false,
            positions: Vec::new(),
            why: Some(why_not_screwed(&sized, &positions, holds_part, keep, screw)),
            hold: HoldKind::Vacuum,
            tabs: None,
        }
    }
}

/// The shop's hold for a part that can't be screwed down: tabs by the part's size when the
/// shop has size bands, else the shop default. `None` when the shop has no hold to hold it by.
fn shop_hold_for(c: &Chain, settings: &SheetSettings) -> Option<(HoldKind, Option<u32>)> {
    if !settings.hold.by_size.is_empty() {
        match settings.hold.tabs_for(longest_side(c), shorter_side(c)) {
            Some(n) => Some((HoldKind::Tabs, Some(n))),
            None => Some((HoldKind::Vacuum, None)),
        }
    } else {
        settings.hold.default.map(|h| (h, if h == HoldKind::Tabs { settings.hold.tab_count } else { None }))
    }
}

/// The hold a part of a cut-out gets, and its screw check when the rule is the outside cut's
/// per-part check: the plan's hold for all its parts, else the shop's (tabs by size, or the
/// default). A part the check can't screw is held by the shop's hold; when the shop has none,
/// the refusal (`why`) names it. `screw` is the shop's check, set when the rule is the check.
/// Under `InsideCutsOrShop`, `inside_cuts` gives each part's candidate inside cuts: a part with
/// none is held by the shop's hold and named, a part with some keeps the screwed-through hold.
fn part_hold(
    c: &Chain, rule: CutHold, features: &Features, settings: &SheetSettings, screw: Option<&ScrewSettings>, outside_tool: Option<f64>,
    inside_cuts: Option<&BTreeMap<&str, Vec<&str>>>,
) -> (HoldKind, Option<u32>, Option<PartScrew>, Option<String>) {
    match rule {
        CutHold::One(h) => (h, if h == HoldKind::Tabs { settings.hold.tab_count } else { None }, None, None),
        CutHold::BySize => match settings.hold.tabs_for(longest_side(c), shorter_side(c)) {
            Some(n) => (HoldKind::Tabs, Some(n), None, None),
            None => (HoldKind::Vacuum, None, None, None),
        },
        CutHold::InsideCutsOrShop => {
            let has_inside_cut = inside_cuts
                .and_then(|m| m.get(c.id.as_str()))
                .is_some_and(|v| !v.is_empty());
            match shop_hold_for(c, settings) {
                Some((hold, tabs)) if !has_inside_cut => (
                    hold,
                    tabs,
                    Some(PartScrew {
                        part: c.id.clone(),
                        screwed: false,
                        positions: vec![],
                        why: Some(NO_INSIDE_CUT.into()),
                        hold,
                        tabs,
                    }),
                    None,
                ),
                // A part with an inside cut, or a shop with no hold to give: the old hold stands.
                _ => (HoldKind::ScrewedThroughInsideCuts, None, None, None),
            }
        }
        CutHold::ScrewCheck => match screw {
            // The rule is the check only when the shop has set hold.screw (see `rule` in plan_stage).
            None => unreachable!("the screw check runs only when the shop has set hold.screw"),
            Some(screw) => {
                let mut ps = part_screw(c, features, screw, outside_tool);
                let (hold, tabs, why) = if ps.screwed {
                    (HoldKind::ScrewedThroughInsideCuts, None, None)
                } else {
                    match shop_hold_for(c, settings) {
                        Some((h, t)) => (h, t, None),
                        None => (
                            HoldKind::Vacuum,
                            None,
                            Some(format!(
                                "part {} can't be screwed down through its inside cuts ({}) and the shop's hold settings hold it by nothing: set sheet.hold (a default, tabs or by_size), or give the part inside cuts that take a screw",
                                c.id,
                                ps.why.as_deref().unwrap_or("no reason given")
                            )),
                        ),
                    }
                };
                ps.hold = hold;
                ps.tabs = tabs;
                (hold, tabs, Some(ps), why)
            }
        }
    }
}

const NO_INSIDE_CUT: &str = "the part has no inside cut, so it can't be screwed down through one";

/// Why a part can't be screwed down through its inside cuts, as the check found it. `sized` are
/// the part's own inside cuts that take a screw; `held` of the cuts that would take one hold
/// another part instead; `positions` are the ones that keep the clearance; `keep` is the
/// clearance a screw position must keep from the outside cut (mm).
fn why_not_screwed(sized: &[&Chain], positions: &[&Chain], held: usize, keep: f64, screw: &ScrewSettings) -> String {
    let (sd, hd, min) = (screw.screw_diameter, screw.head_diameter, screw.min_positions);
    if sized.is_empty() {
        if held > 0 {
            format!(
                "the {held} inside cut{} that would take a screw hold{} another part, and no other inside cut does: no round hole from {sd:.3} to {hd:.3} mm, no cut-out at least {hd:.3} mm across holding the head at its centre",
                if held == 1 { "" } else { "s" },
                if held == 1 { "s" } else { "" },
            )
        } else {
            format!("no inside cut takes the screw: no round hole from {sd:.3} to {hd:.3} mm, no cut-out at least {hd:.3} mm across holding the head at its centre")
        }
    } else if positions.is_empty() {
        format!("no screw position keeps the {keep:.3} mm clearance from the outside cut")
    } else if positions.len() == 1 {
        // Here the part isn't large: a large part with one clear position would have passed.
        format!("only one screw position clears the outside cut, and the part isn't large enough for the vacuum; the shop needs {min}")
    } else if positions.len() < sized.len() {
        format!("only {} of the {} screw positions clear the outside cut; the shop needs {}", positions.len(), sized.len(), min)
    } else {
        format!("all {} screw positions clear the outside cut, but the shop needs {}", positions.len(), min)
    }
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
    /// The outside cut: each part checked for screwing down through its inside cuts — where it
    /// is screwed, or why it is held by the shop's `hold` settings instead.
    pub screws: Vec<PartScrew>,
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
        if !self.screws.is_empty() {
            out["screws"] = json!(self.screws.iter().map(|p| {
                let mut o = json!({"part": p.part, "screwed": p.screwed, "positions": p.positions});
                if let Some(w) = &p.why {
                    o["why"] = json!(w);
                }
                o
            }).collect::<Vec<_>>());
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

/// One hold group in the outside cut: the parts that share a hold, and, when the rule is the
/// per-part check, each part's screw check.
struct HoldGroup<'a> {
    hold: HoldKind,
    tabs: Option<u32>,
    parts: Vec<&'a Chain>,
    screws: Vec<PartScrew>,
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

/// Each part's candidate inside cuts (THROUGH contour ids), by its OUTLINE id: the cuts the part
/// owns on the DXF's real outlines when every outline's and through contour's geometry is there,
/// else by bounding box (a cut inside this part's box and no other part's box).
fn inside_cuts_by_part(features: &Features) -> BTreeMap<&str, Vec<&str>> {
    let outlines: Vec<&Chain> = features.chains.iter().filter(|c| layer_role(&c.layer) == Role::Outline).collect();
    let throughs: Vec<&Chain> = features.chains.iter().filter(|c| layer_role(&c.layer) == Role::Feature(Depth::Through)).collect();
    let by_geometry = outlines.iter().all(|o| features.contour_rings.contains_key(&o.id)) && throughs.iter().all(|c| features.contour_rings.contains_key(&c.id));
    let owner_outlines = outlined_rings(features);
    let contains = |outer: &Chain, inner: &Chain| (0..2).all(|axis| {
        outer.min[axis] < inner.min[axis] && inner.max[axis] < outer.max[axis]
    });
    let mut by_part: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for outline in &outlines {
        let candidates: Vec<&str> = if by_geometry {
            throughs
                .iter()
                .filter(|c| contour_owner(c, &features.contour_rings, &owner_outlines).is_some_and(|o| o.id == outline.id))
                .map(|c| c.id.as_str())
                .collect()
        } else {
            features
                .chains
                .iter()
                .filter(|c| {
                    layer_role(&c.layer) == Role::Feature(Depth::Through)
                        && contains(outline, c)
                        && outlines.iter().filter(|other| contains(other, c)).count() == 1
                })
                .map(|c| c.id.as_str())
                .collect()
        };
        by_part.insert(outline.id.as_str(), candidates);
    }
    by_part
}

/// The setup instructions use the same contour IDs and sheet coordinates as the feature read.
/// `programs` are the built programs in run order, each with its stage and its job file. The steps
/// are numbered in run order, so a skipped stage leaves no step and the programs renumber.
/// `screws` is each part checked for screwing down through its inside cuts (the outside cut).
/// With `hold.screw` set, the check ran and `screws` lists every part. With no `hold.screw`,
/// `screws` holds the records of the parts with no inside cut, which the shop's hold holds; the
/// other parts are not verified, so the sheet lists each part's candidate inside cuts. When
/// `screws` is empty, the plan says how the parts are held, or the shop set no thresholds.
pub fn router_setup_sheet(features: &Features, programs: &[(usize, std::path::PathBuf)], screws: &[PartScrew], settings: &SheetSettings) -> String {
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
    }
    // The per-part hold-down listing belongs to the outside cut (where the parts are cut free),
    // whatever stages the nest has: a nest of plain parts has no inside program, and its parts
    // still need their hold — or the warning that it wasn't verified — named before they're cut free.
    if has(2) || !screws.is_empty() {
        if settings.hold.screw.is_some() && !screws.is_empty() {
            let lead = if has(1) { "Clear any retained inside slugs, then screw" } else { "Screw" };
            text.push_str(&say(format!("{lead} each part down where it is checked below; the parts that are not are held as marked.")));
            for p in screws {
                if p.screwed {
                    let at = if p.positions.is_empty() { "its inside cuts".to_string() } else { p.positions.join(", ") };
                    text.push_str(&format!("   - Outline {} — screwed down through {}.\n", p.part, at));
                } else {
                    let tabs = p.tabs.map(|t| format!(" ({t} tabs)")).unwrap_or_default();
                    text.push_str(&format!(
                        "   - Outline {} — not screwed down ({}); held by {}{}.\n",
                        p.part,
                        p.why.as_deref().unwrap_or("no reason given"),
                        p.hold.name(),
                        tabs
                    ));
                }
            }
        } else {
            let why = if settings.hold.screw.is_some() {
                "the plan says how the parts are held (its cut-out's `hold`), so the per-part screw check did not run"
            } else if settings.hold.screw_named {
                "not verified: the sheet.hold.screw table is incomplete or invalid (its problems are named in the agent's configuration errors)"
            } else {
                "not verified: the agent's configuration sets no sheet.hold.screw thresholds"
            };
            let lead = if has(1) { "Clear any retained inside slugs and screw each part down through its inside cuts" } else { "Screw each part down through its inside cuts" };
            let outlines: Vec<&Chain> = features.chains.iter().filter(|c| layer_role(&c.layer) == Role::Outline).collect();
            // The parts with no inside cut are held by the shop's hold, as their records say.
            let shop_held = outlines
                .iter()
                .any(|o| screws.iter().any(|p| p.part == o.id));
            let shop_note = if shop_held {
                " A part with no inside cut is held by the shop's hold, as marked."
            } else {
                ""
            };
            text.push_str(&say(format!("{lead} — {why}. Verify each screw and clamp clears the outside toolpath.{shop_note}")));
            let inside = inside_cuts_by_part(features);
            for outline in &outlines {
                if let Some(p) = screws.iter().find(|p| p.part == outline.id) {
                    let tabs = p.tabs.map(|t| format!(" ({t} tabs)")).unwrap_or_default();
                    text.push_str(&format!(
                        "   - Outline {} — not screwed down ({}); held by {}{}.\n",
                        p.part,
                        p.why.as_deref().unwrap_or("no reason given"),
                        p.hold.name(),
                        tabs
                    ));
                } else {
                    let cuts = match inside.get(outline.id.as_str()) {
                        Some(candidates) if !candidates.is_empty() => candidates.join(", "),
                        _ => "confirm hold-down on this part".to_string(),
                    };
                    text.push_str(&format!("   - Outline {} — {cuts}\n", outline.id));
                }
            }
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
        // A shop that gave a hold.screw table wants the outside cut's screw check. When the table
        // is incomplete or invalid, the check can't run, and the old hold would hold every part as
        // screwed, with no tabs. So the outside cut is refused until the table is fixed.
        if op.kind.cuts_out()
            && op.hold.is_none()
            && stage == Some(2)
            && settings.hold.screw.is_none()
            && settings.hold.screw_named
        {
            bad("the outside cut checks each part for screwing down through its inside cuts, but the sheet.hold.screw table is incomplete or invalid (its problems are in the agent's configuration errors): fix the table, or remove it".into());
        }
        // A cut-out's hold: the plan's for all its parts; else, in the outside cut, each part is
        // checked for screwing down through its inside cuts (when the shop has given the check its
        // thresholds; without them, a part with an inside cut is held as screwed down through it, not
        // verified, and a part with none gets the shop's hold), else tabs by size when the shop has
        // size bands, else the shop default.
        let rule = if op.kind.cuts_out() {
            op.hold.map(CutHold::One).or_else(|| {
                if stage == Some(2) {
                    Some(if settings.hold.screw.is_some() {
                        CutHold::ScrewCheck
                    } else {
                        CutHold::InsideCutsOrShop
                    })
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
            screws: Vec::new(),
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
        // One operation per hold, each part checked for screwing down in the outside cut.
        let mut groups: Vec<HoldGroup> = Vec::new();
        let inside_cuts =
            (rule == CutHold::InsideCutsOrShop).then(|| inside_cuts_by_part(features));
        for c in outlines {
            let (hold, tabs, ps, why) = part_hold(
                c,
                rule,
                features,
                settings,
                settings.hold.screw.as_ref(),
                tool_d,
                inside_cuts.as_ref(),
            );
            if let Some(e) = why {
                bad(e);
            }
            // The shop hold the check fell back to needs its own settings.
            if matches!(rule, CutHold::ScrewCheck | CutHold::InsideCutsOrShop) {
                match hold {
                    HoldKind::Tabs if tabs.is_none() || settings.hold.tab_size.is_none() => bad("the outside cut's fallback to tabs needs sheet.hold.tabs width, height and count in the agent's configuration".into()),
                    HoldKind::OnionSkin if settings.hold.onion_skin.is_none() => bad("the outside cut's fallback to an onion skin needs sheet.hold.onion_skin in the agent's configuration".into()),
                    _ => {}
                }
            }
            match groups.iter_mut().find(|g| g.hold == hold && g.tabs == tabs) {
                Some(g) => {
                    g.parts.push(c);
                    if let Some(ps) = ps {
                        g.screws.push(ps);
                    }
                }
                None => groups.push(HoldGroup { hold, tabs, parts: vec![c], screws: ps.into_iter().collect() }),
            }
        }
        for g in groups {
            let n = count.entry(op.kind).or_insert(0);
            *n += 1;
            let mut made = built(format!("{} {}", op.kind.label(), n), &g.parts, Some(g.hold), g.tabs);
            made.screws = g.screws;
            ops.push(made);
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
        let sheet = router_setup_sheet(&f, &built, &[], &settings(tabs()));
        assert!(sheet.contains("Run program 1 — Sheet 1-1-mount."), "{sheet}");
        assert!(sheet.contains("Run program 2 — Sheet 1-3-outside."), "{sheet}");
        assert!(!sheet.contains("program 3"), "the skipped stage leaves no step: {sheet}");
        assert!(sheet.contains("mounting holes"), "{sheet}");
        // A full nest keeps its three steps.
        let (p3, f3) = router_fixture();
        let programs3 = router_programs(&p3, &f3, &settings(tabs()), PocketRoute::Pocket).unwrap();
        let built3: Vec<(usize, std::path::PathBuf)> = programs3.iter().map(|pr| (pr.stage, all[pr.stage].clone())).collect();
        let sheet3 = router_setup_sheet(&f3, &built3, &[], &settings(tabs()));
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
    fn the_feature_centre_is_measured_from_the_sheet_corner() {
        let sheet = Sheet {
            length: 2438.4,
            width: 1219.2,
            thickness: 19.0,
        };
        let answer = json!({
            "chains": [
                chain("s", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("o", "OUTLINE", [-1200.0, -600.0], [-1100.0, -500.0], 4, 400.0),
            ],
            "tools": [],
        });
        let f = Features::from_answer(&answer, &sheet).unwrap();
        let j = f.to_json();
        let c = &j["chains"][0]["centre_from_sheet_corner"];
        assert!((c[0].as_f64().unwrap() - 69.2).abs() < 1e-9, "{c}");
        assert!((c[1].as_f64().unwrap() - 59.6).abs() < 1e-9, "{c}");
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

    fn screw_settings() -> ScrewSettings {
        // Test values: a screw through an 8 mm hole, a 20 mm head, two positions, a part over
        // 500 x 150 large enough for one position on the vacuum, 1 mm of safety.
        ScrewSettings {
            screw_diameter: 8.0,
            head_diameter: 20.0,
            min_positions: 2,
            large_when: Some((500.0, 150.0)),
            safety_margin: 1.0,
        }
    }

    /// Parts for the screw check: `a` (300 x 200) has two screw holes that clear the outline,
    /// `b` (300 x 200) one, `c` (300 x 200) none, `d` (200 x 24) one that doesn't clear, and
    /// `e` (700 x 200) one, large enough for the vacuum to hold it with one. The sheet DXF gives
    /// every outline's and hole's real geometry (the read gives boxes only).
    fn screw_features() -> Features {
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:a", "OUTLINE", [-1000.0, -500.0], [-700.0, -300.0], 4, 2000.0),
                circle("sketch_chain:ah1", "THROUGH", -900.0, -400.0, 10.0),
                circle("sketch_chain:ah2", "THROUGH", -800.0, -400.0, 10.0),
                chain("sketch_chain:b", "OUTLINE", [0.0, -500.0], [300.0, -300.0], 4, 2000.0),
                circle("sketch_chain:bh1", "THROUGH", 150.0, -400.0, 10.0),
                chain("sketch_chain:c", "OUTLINE", [400.0, -500.0], [700.0, -300.0], 4, 2000.0),
                chain("sketch_chain:d", "OUTLINE", [400.0, 100.0], [600.0, 124.0], 4, 848.0),
                circle("sketch_chain:dh1", "THROUGH", 500.0, 112.0, 8.0),
                chain("sketch_chain:e", "OUTLINE", [-1100.0, 300.0], [-400.0, 500.0], 4, 3600.0),
                circle("sketch_chain:eh1", "THROUGH", -750.0, 400.0, 10.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(-1000.0, -500.0), (-700.0, -500.0), (-700.0, -300.0), (-1000.0, -300.0)]),
            dxf_circle("THROUGH", -900.0, -400.0, 5.0),
            dxf_circle("THROUGH", -800.0, -400.0, 5.0),
            dxf_lwpolyline("OUTLINE", &[(0.0, -500.0), (300.0, -500.0), (300.0, -300.0), (0.0, -300.0)]),
            dxf_circle("THROUGH", 150.0, -400.0, 5.0),
            dxf_lwpolyline("OUTLINE", &[(400.0, -500.0), (700.0, -500.0), (700.0, -300.0), (400.0, -300.0)]),
            dxf_lwpolyline("OUTLINE", &[(400.0, 100.0), (600.0, 100.0), (600.0, 124.0), (400.0, 124.0)]),
            dxf_circle("THROUGH", 500.0, 112.0, 4.0),
            dxf_lwpolyline("OUTLINE", &[(-1100.0, 300.0), (-400.0, 300.0), (-400.0, 500.0), (-1100.0, 500.0)]),
            dxf_circle("THROUGH", -750.0, 400.0, 5.0),
        ]));
        f
    }

    #[test]
    fn the_screw_check_thresholds_are_shop_values() {
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "hold": {"screw": {"screw_diameter": 8, "head_diameter": 20, "min_positions": 2, "large_when": {"longer_than": 500, "wider_than": 150}, "safety_margin": 1}}
        })));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(s.hold.screw, Some(screw_settings()));
        // The same table in inches.
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "units": "in",
            "hold": {"screw": {"screw_diameter": 1, "head_diameter": 2, "min_positions": 2, "safety_margin": 0.5}}
        })));
        assert!(problems.is_empty(), "{problems:?}");
        let screw = s.hold.screw.as_ref().unwrap();
        assert_eq!(screw.screw_diameter, 25.4);
        assert_eq!(screw.head_diameter, 50.8);
        assert_eq!(screw.safety_margin, 12.7);
        for (settings, part) in [
            (json!({"hold": {"screw": {"screw_diameter": 0, "head_diameter": 20, "min_positions": 2, "safety_margin": 1}}}), "screw_diameter` must be above 0"),
            (json!({"hold": {"screw": {"screw_diameter": 8, "head_diameter": 20, "min_positions": 0, "safety_margin": 1}}}), "min_positions` must be a whole number"),
            (json!({"hold": {"screw": {"screw_diameter": 8, "head_diameter": 20, "min_positions": 2, "large_when": {"longer_than": 500}, "safety_margin": 1}}}), "large_when` must be { longer_than, wider_than }"),
            (json!({"hold": {"screw": {"screw_diameter": 8, "head_diameter": 20, "min_positions": 2, "safety_margin": -1}}}), "safety_margin` must be a number of mm, 0 or more"),
            (json!({"hold": {"screw": 5}}), "hold.screw` must be a table"),
            (json!({"hold": {"screw": {"screw_diameter": 8, "head_diameter": 20, "min_positions": 2, "safety_margin": 1, "bolt_size": 8}}}), "unknown sheet hold screw setting"),
        ] {
            let (_, problems) = SheetSettings::parse(Some(&settings));
            assert_eq!(problems.len(), 1, "{settings}");
            assert!(problems[0].contains(part), "{problems:?}");
        }
        // A table that names some thresholds but misses others can't silently turn the check
        // off: every missing threshold is named, and the check is not set.
        let (s, problems) = SheetSettings::parse(Some(&json!({
            "hold": {"screw": {"screw_diameter": 8, "head_diameter": 20, "min_positions": 2}}
        })));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("hold.screw.safety_margin` is missing"), "{problems:?}");
        assert_eq!(s.hold.screw, None, "the check is not set");
        let (s, problems) = SheetSettings::parse(Some(&json!({"hold": {"screw": {"screw_diameter": 8}}})));
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("hold.screw.head_diameter` is missing")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("hold.screw.min_positions` is missing")), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains("hold.screw.safety_margin` is missing")), "{problems:?}");
        assert_eq!(s.hold.screw, None);
        // No table at all: the shop set no thresholds, the check is not run, and nothing is
        // refused over it.
        let (s, problems) = SheetSettings::parse(Some(&json!({"hold": {"default": "vacuum"}})));
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(s.hold.screw, None);
    }

    fn screw_plan() -> SheetPlan {
        // Every contour of the nest, as a plan covers them all.
        plan(vec![
            op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:a", "sketch_chain:b", "sketch_chain:c", "sketch_chain:d", "sketch_chain:e"], None),
            op(OpKind::InsideCutOut, "1/4 Compression", &["sketch_chain:ah1", "sketch_chain:ah2", "sketch_chain:bh1", "sketch_chain:dh1", "sketch_chain:eh1"], None),
            op(OpKind::MountHoles, "1/4 Compression", &["mount1"], None),
        ])
    }

    #[test]
    fn the_outside_cut_checks_each_part_and_names_the_ones_it_cannot_screw() {
        let f = screw_features();
        let p = screw_plan();
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let [fallback, screwed]: &[BuiltOp; 2] = outside.operations.as_slice().try_into().unwrap();
        assert_eq!(fallback.name, "Cut out 1");
        assert_eq!(fallback.hold, Some(HoldKind::Tabs));
        assert_eq!(fallback.tabs, Some(4));
        assert_eq!(fallback.chains, vec!["sketch_chain:d", "sketch_chain:b", "sketch_chain:c"]);
        assert_eq!(screwed.name, "Cut out 2");
        assert_eq!(screwed.hold, Some(HoldKind::ScrewedThroughInsideCuts));
        assert_eq!(screwed.tabs, None);
        assert_eq!(screwed.chains, vec!["sketch_chain:a", "sketch_chain:e"]);
        // Each part's check, in the outside cut's answer and in the operation's hold.
        assert_eq!(screwed.screws.len(), 2);
        let a = screwed.screws.iter().find(|ps| ps.part == "sketch_chain:a").unwrap();
        assert!(a.screwed);
        assert_eq!(a.positions, vec!["sketch_chain:ah1", "sketch_chain:ah2"]);
        assert_eq!(a.hold, HoldKind::ScrewedThroughInsideCuts);
        assert_eq!(a.tabs, None);
        assert_eq!(fallback.screws.len(), 3);
        assert!(!fallback.screws.iter().any(|ps| ps.screwed));
        let why = |part: &str| fallback.screws.iter().find(|ps| ps.part == part).unwrap().why.clone().unwrap();
        assert!(why("sketch_chain:d").starts_with("no screw position keeps the 14.175 mm clearance"), "{:?}", why("sketch_chain:d"));
        assert!(why("sketch_chain:b").contains("only one screw position clears the outside cut"), "{:?}", why("sketch_chain:b"));
        assert!(why("sketch_chain:c").starts_with("no inside cut takes the screw"), "{:?}", why("sketch_chain:c"));
        assert!(fallback.screws.iter().all(|ps| ps.hold == HoldKind::Tabs && ps.tabs == Some(4)));
        // The build answer carries the check too.
        let answer = screwed.json();
        assert_eq!(answer["screws"][0]["part"], "sketch_chain:a");
        assert_eq!(answer["screws"][0]["screwed"], true);
        assert_eq!(answer["screws"][0]["positions"], json!(["sketch_chain:ah1", "sketch_chain:ah2"]));
        assert!(answer["screws"][0].get("why").is_none());
        let answer = fallback.json();
        assert_eq!(answer["screws"][0]["part"], "sketch_chain:d");
        assert_eq!(answer["screws"][0]["screwed"], false);
        assert!(answer["screws"][0]["why"].as_str().unwrap().contains("clearance"));
        // The setup sheet names every part: where it is screwed, or why it is held another way.
        let screws: Vec<PartScrew> = outside.operations.iter().flat_map(|o| o.screws.clone()).collect();
        let sheet = router_setup_sheet(&f, &setup_programs(), &screws, &settings(hold));
        assert!(sheet.contains("Outline sketch_chain:a — screwed down through sketch_chain:ah1, sketch_chain:ah2."), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:b — not screwed down (only one screw position clears the outside cut, and the part isn't large enough for the vacuum; the shop needs 2); held by tabs (4 tabs)."), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:c — not screwed down (no inside cut takes the screw: no round hole from 8.000 to 20.000 mm, no cut-out at least 20.000 mm across holding the head at its centre); held by tabs (4 tabs)."), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:d — not screwed down (no screw position keeps the 14.175 mm clearance from the outside cut); held by tabs (4 tabs)."), "{sheet}");
        // The steps keep the shop's holds: tabs on the fallback, nothing on the screwed one.
        let cut1 = outside.steps.iter().find(|s| s["args"]["name"] == "Cut out 1").unwrap();
        assert_eq!(cut1["args"]["params"]["tab_count"], json!(4));
        let cut2 = outside.steps.iter().find(|s| s["args"]["name"] == "Cut out 2").unwrap();
        assert!(cut2["args"]["params"].get("tab_count").is_none(), "{cut2}");
    }

    #[test]
    fn a_large_part_is_screwed_with_one_position_the_vacuum_holding_the_rest() {
        let f = screw_features();
        let p = screw_plan();
        // Without the check, part e would fall back to this vacuum default: the one position it
        // gets is only allowed because it is large.
        let hold = HoldSettings { default: Some(HoldKind::Vacuum), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let ps = outside.operations.iter().flat_map(|o| &o.screws).find(|ps| ps.part == "sketch_chain:e").unwrap();
        assert!(ps.screwed, "{:?}", ps.why);
        assert_eq!(ps.positions, vec!["sketch_chain:eh1"]);
        assert_eq!(ps.hold, HoldKind::ScrewedThroughInsideCuts);
        assert_eq!(ps.tabs, None);
        let sheet = router_setup_sheet(&f, &setup_programs(), &outside.operations.iter().flat_map(|o| o.screws.clone()).collect::<Vec<_>>(), &settings(hold));
        assert!(sheet.contains("Outline sketch_chain:e — screwed down through sketch_chain:eh1."), "{sheet}");
    }

    #[test]
    fn a_part_the_shop_can_hold_by_nothing_refuses_the_build_by_name() {
        let f = screw_features();
        let p = screw_plan();
        // The check is usable, but the shop has set no hold to hold a part the check can't screw by.
        let hold = HoldSettings { screw: Some(screw_settings()), ..HoldSettings::default() };
        let err = router_programs(&p, &f, &settings(hold), PocketRoute::Pocket).unwrap_err().join("\n");
        assert!(err.contains("program 3: operation 1 (Cut out): part sketch_chain:c can't be screwed down through its inside cuts (no inside cut takes the screw: no round hole from 8.000 to 20.000 mm, no cut-out at least 20.000 mm across holding the head at its centre) and the shop's hold settings hold it by nothing"), "{err}");
        assert!(err.contains("part sketch_chain:b can't be screwed down") && err.contains("part sketch_chain:d can't be screwed down"), "{err}");
        assert!(!err.contains("part sketch_chain:a can't be screwed") && !err.contains("part sketch_chain:e can't be screwed"), "the parts that are screwed down are not refused: {err}");
    }

    #[test]
    fn without_screw_thresholds_a_part_with_no_inside_cut_gets_the_shop_hold() {
        let f = screw_features();
        let p = screw_plan();
        let hold = HoldSettings { default: Some(HoldKind::Vacuum), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        let ops = &programs[2].operations;
        assert_eq!(
            ops.len(),
            2,
            "no thresholds: the parts with inside cuts and the part without one are held apart"
        );
        let through = ops
            .iter()
            .find(|o| o.hold == Some(HoldKind::ScrewedThroughInsideCuts))
            .unwrap();
        assert_eq!(
            through.chains.len(),
            4,
            "a, b, d and e have inside cuts: {:?}",
            through.chains
        );
        assert!(!through.chains.contains(&"sketch_chain:c".to_string()));
        assert!(through.screws.is_empty());
        let shop = ops
            .iter()
            .find(|o| o.hold == Some(HoldKind::Vacuum))
            .unwrap();
        assert_eq!(shop.chains, vec!["sketch_chain:c".to_string()]);
        assert_eq!(
            shop.screws.len(),
            1,
            "one record for part c: {:?}",
            shop.screws
        );
        let ps = &shop.screws[0];
        assert_eq!(ps.part, "sketch_chain:c");
        assert!(!ps.screwed);
        assert_eq!(ps.why.as_deref(), Some(NO_INSIDE_CUT));
        assert_eq!(ps.hold, HoldKind::Vacuum);
        let screws: Vec<PartScrew> = ops.iter().flat_map(|o| o.screws.clone()).collect();
        let sheet = router_setup_sheet(&f, &setup_programs(), &screws, &settings(hold));
        assert!(sheet.contains("not verified: the agent's configuration sets no sheet.hold.screw thresholds"), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:a — sketch_chain:ah1, sketch_chain:ah2"), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:b — sketch_chain:bh1"), "{sheet}");
        assert!(
            sheet.contains("Outline sketch_chain:c — not screwed down (the part has no inside cut, so it can't be screwed down through one); held by vacuum."),
            "{sheet}"
        );
        assert!(
            sheet.contains("A part with no inside cut is held by the shop's hold, as marked."),
            "{sheet}"
        );
        // A partly filled hold.screw table is not the same as no table: the setup sheet names
        // the incomplete table instead of claiming the shop set no thresholds.
        let (partial, problems) = SheetSettings::parse(Some(&json!({"hold": {"screw": {"screw_diameter": 8}}})));
        assert!(!problems.is_empty());
        assert_eq!(partial.hold.screw, None);
        assert!(partial.hold.screw_named);
        let sheet = router_setup_sheet(&f, &setup_programs(), &[], &partial);
        assert!(sheet.contains("not verified: the sheet.hold.screw table is incomplete or invalid"), "{sheet}");
        assert!(!sheet.contains("sets no sheet.hold.screw thresholds"), "{sheet}");
    }

    #[test]
    fn an_incomplete_screw_table_refuses_the_outside_cut() {
        let f = screw_features();
        let (incomplete, problems) = SheetSettings::parse(Some(
            &json!({"hold": {"default": "vacuum", "screw": {"screw_diameter": 8}}}),
        ));
        assert!(!problems.is_empty());
        assert_eq!(incomplete.hold.screw, None);
        assert!(incomplete.hold.screw_named);
        let mut s = settings(HoldSettings::default());
        s.hold = incomplete.hold.clone();
        // No hold of its own: the outside cut would screw every part down, so the plan is refused.
        let errors = router_programs(&screw_plan(), &f, &s, PocketRoute::Pocket)
            .err()
            .unwrap();
        let text = errors.join("\n");
        assert!(
            text.contains("the sheet.hold.screw table is incomplete or invalid"),
            "{text}"
        );
        // A plan whose outside cut sets its own hold is not refused.
        let mut own = screw_plan();
        own.operations[0].hold = Some(HoldKind::Vacuum);
        let programs = router_programs(&own, &f, &s, PocketRoute::Pocket).unwrap();
        let [cut]: &[BuiltOp; 1] = programs[2].operations.as_slice().try_into().unwrap();
        assert_eq!(cut.hold, Some(HoldKind::Vacuum));
    }

    /// A router plan in the nest's form: every contour covered, one op per stage.
    fn router_screw_plan(cut_out: &[&str], inside: &[&str]) -> SheetPlan {
        let mut p = plan(vec![
            op(OpKind::CutOut, "1/4 Compression", cut_out, None),
            op(OpKind::InsideCutOut, "1/4 Compression", inside, None),
            op(OpKind::MountHoles, "1/4 Compression", &["mount1"], None),
        ]);
        p.mode = SheetMode::Router3Stage;
        p
    }

    /// The setup sheet's job files, one per stage, as the build names them.
    fn setup_programs() -> Vec<(usize, std::path::PathBuf)> {
        let names = ["mount", "inside", "outside"];
        (0..3)
            .map(|stage| (stage, std::path::PathBuf::from(format!("Sheet 1-{}-{}.camproj", stage + 1, names[stage]))))
            .collect()
    }

    #[test]
    fn a_part_nested_in_another_owns_its_own_holes_and_a_cutout_holding_a_part_takes_no_screw() {
        // A (400 x 300) has two screw holes and a big cut-out; B (100 x 100) is nested in the
        // cut-out with a hole of its own. P (300 x 200) has one cut-out, and Q (60 x 60) is
        // nested in it.
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:a", "OUTLINE", [0.0, 0.0], [400.0, 300.0], 4, 1400.0),
                chain("sketch_chain:cutA", "THROUGH", [125.0, 75.0], [275.0, 225.0], 4, 600.0),
                chain("sketch_chain:b", "OUTLINE", [150.0, 100.0], [250.0, 200.0], 4, 400.0),
                circle("sketch_chain:hb", "THROUGH", 200.0, 150.0, 10.0),
                circle("sketch_chain:h1", "THROUGH", 50.0, 50.0, 10.0),
                circle("sketch_chain:h2", "THROUGH", 350.0, 250.0, 10.0),
                chain("sketch_chain:p", "OUTLINE", [500.0, 0.0], [800.0, 200.0], 4, 1000.0),
                chain("sketch_chain:cutP", "THROUGH", [600.0, 50.0], [700.0, 150.0], 4, 400.0),
                chain("sketch_chain:q", "OUTLINE", [620.0, 70.0], [680.0, 130.0], 4, 240.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(0.0, 0.0), (400.0, 0.0), (400.0, 300.0), (0.0, 300.0)]),
            dxf_lwpolyline("THROUGH", &[(125.0, 75.0), (275.0, 75.0), (275.0, 225.0), (125.0, 225.0)]),
            dxf_lwpolyline("OUTLINE", &[(150.0, 100.0), (250.0, 100.0), (250.0, 200.0), (150.0, 200.0)]),
            dxf_circle("THROUGH", 200.0, 150.0, 5.0),
            dxf_circle("THROUGH", 50.0, 50.0, 5.0),
            dxf_circle("THROUGH", 350.0, 250.0, 5.0),
            dxf_lwpolyline("OUTLINE", &[(500.0, 0.0), (800.0, 0.0), (800.0, 200.0), (500.0, 200.0)]),
            dxf_lwpolyline("THROUGH", &[(600.0, 50.0), (700.0, 50.0), (700.0, 150.0), (600.0, 150.0)]),
            dxf_lwpolyline("OUTLINE", &[(620.0, 70.0), (680.0, 70.0), (680.0, 130.0), (620.0, 130.0)]),
        ]));
        // The nested parts' boxes overlap, so the outside cut's gap check needs the nest's record.
        f.recorded_gap = Some(10.0);
        let p = router_screw_plan(
            &["sketch_chain:a", "sketch_chain:b", "sketch_chain:p", "sketch_chain:q"],
            &["sketch_chain:cutA", "sketch_chain:hb", "sketch_chain:h1", "sketch_chain:h2", "sketch_chain:cutP"],
        );
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let screws: Vec<&PartScrew> = outside.operations.iter().flat_map(|o| &o.screws).collect();
        // A is screwed through its own holes: the cut-out that holds B takes no screw (the part
        // sits where it would go), and B's hole is B's, not A's.
        let a = screws.iter().find(|ps| ps.part == "sketch_chain:a").unwrap();
        assert!(a.screwed, "{:?}", a.why);
        assert_eq!(a.positions, vec!["sketch_chain:h1", "sketch_chain:h2"], "{:?}", a.positions);
        let b = screws.iter().find(|ps| ps.part == "sketch_chain:b").unwrap();
        assert!(!b.screwed);
        assert!(b.why.as_deref().unwrap().starts_with("only one screw position clears"), "{:?}", b.why);
        // P's only cut-out holds Q: no screw position for P.
        let pp = screws.iter().find(|ps| ps.part == "sketch_chain:p").unwrap();
        assert!(!pp.screwed);
        assert!(pp.why.as_deref().unwrap().starts_with("the 1 inside cut that would take a screw holds another part"), "{:?}", pp.why);
        let q = screws.iter().find(|ps| ps.part == "sketch_chain:q").unwrap();
        assert!(!q.screwed);
        assert!(q.why.as_deref().unwrap().starts_with("no inside cut takes the screw"), "{:?}", q.why);
    }

    #[test]
    fn a_neighbouring_parts_hole_is_never_counted_for_the_other_part() {
        // A is an L whose box reaches over B, which nests into the L's corner: B's hole lies in
        // A's box but not in A's material, so it is B's — and A has none of its own.
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:a", "OUTLINE", [0.0, 0.0], [300.0, 300.0], 6, 1400.0),
                chain("sketch_chain:b", "OUTLINE", [150.0, 150.0], [280.0, 280.0], 4, 520.0),
                circle("sketch_chain:hb", "THROUGH", 215.0, 215.0, 10.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(0.0, 0.0), (300.0, 0.0), (300.0, 100.0), (100.0, 100.0), (100.0, 300.0), (0.0, 300.0)]),
            dxf_lwpolyline("OUTLINE", &[(150.0, 150.0), (280.0, 150.0), (280.0, 280.0), (150.0, 280.0)]),
            dxf_circle("THROUGH", 215.0, 215.0, 5.0),
        ]));
        // B's box lies inside A's: the outside cut's gap check needs the nest's record.
        f.recorded_gap = Some(10.0);
        let p = router_screw_plan(&["sketch_chain:a", "sketch_chain:b"], &["sketch_chain:hb"]);
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let screws: Vec<&PartScrew> = outside.operations.iter().flat_map(|o| &o.screws).collect();
        let a = screws.iter().find(|ps| ps.part == "sketch_chain:a").unwrap();
        // By the boxes alone B's hole would be A's; on the real outlines it is B's, and A has
        // no inside cut of its own.
        assert!(!a.screwed);
        assert!(a.why.as_deref().unwrap().starts_with("no inside cut takes the screw"), "{:?}", a.why);
        let b = screws.iter().find(|ps| ps.part == "sketch_chain:b").unwrap();
        assert!(!b.screwed);
        assert!(b.why.as_deref().unwrap().starts_with("only one screw position clears"), "{:?}", b.why);
    }

    #[test]
    fn a_round_hole_wider_than_the_head_is_no_screw_hole() {
        // W (300 x 200) has two holes within the screw system's sizes; V (300 x 200) has one
        // hole wider than the head plus clearance: the head has no material to bear on around
        // it, so V has no screw position.
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:w", "OUTLINE", [0.0, 0.0], [300.0, 200.0], 4, 1000.0),
                circle("sketch_chain:wh1", "THROUGH", 75.0, 100.0, 15.0),
                circle("sketch_chain:wh2", "THROUGH", 225.0, 100.0, 15.0),
                chain("sketch_chain:v", "OUTLINE", [400.0, 0.0], [700.0, 200.0], 4, 1000.0),
                circle("sketch_chain:vh", "THROUGH", 550.0, 100.0, 30.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(0.0, 0.0), (300.0, 0.0), (300.0, 200.0), (0.0, 200.0)]),
            dxf_circle("THROUGH", 75.0, 100.0, 7.5),
            dxf_circle("THROUGH", 225.0, 100.0, 7.5),
            dxf_lwpolyline("OUTLINE", &[(400.0, 0.0), (700.0, 0.0), (700.0, 200.0), (400.0, 200.0)]),
            dxf_circle("THROUGH", 550.0, 100.0, 15.0),
        ]));
        let p = router_screw_plan(&["sketch_chain:w", "sketch_chain:v"], &["sketch_chain:wh1", "sketch_chain:wh2", "sketch_chain:vh"]);
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let screws: Vec<&PartScrew> = outside.operations.iter().flat_map(|o| &o.screws).collect();
        let w = screws.iter().find(|ps| ps.part == "sketch_chain:w").unwrap();
        assert!(w.screwed, "{:?}", w.why);
        assert_eq!(w.positions, vec!["sketch_chain:wh1", "sketch_chain:wh2"]);
        let v = screws.iter().find(|ps| ps.part == "sketch_chain:v").unwrap();
        assert!(!v.screwed);
        assert!(v.why.as_deref().unwrap().starts_with("no inside cut takes the screw: no round hole from 8.000 to 20.000 mm"), "{:?}", v.why);
    }

    #[test]
    fn the_clearance_is_to_the_real_outline_not_to_the_box() {
        // A round part (diameter 200) with a hole whose centre reads 35 mm from the box wall
        // but is 8 mm from the round outline: the box would pass it, the outline doesn't.
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                circle("sketch_chain:p", "OUTLINE", 0.0, 0.0, 200.0),
                circle("sketch_chain:h", "THROUGH", 65.0, 65.0, 10.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[dxf_circle("OUTLINE", 0.0, 0.0, 100.0), dxf_circle("THROUGH", 65.0, 65.0, 5.0)]));
        let p = router_screw_plan(&["sketch_chain:p"], &["sketch_chain:h"]);
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold), PocketRoute::Pocket).unwrap();
        let ps = programs[2].operations.iter().flat_map(|o| &o.screws).find(|ps| ps.part == "sketch_chain:p").unwrap();
        assert!(!ps.screwed);
        assert!(ps.why.as_deref().unwrap().starts_with("no screw position keeps the 14.175 mm clearance from the outside cut"), "{:?}", ps.why);
    }

    #[test]
    fn a_large_part_with_two_positions_passes_when_the_shop_needs_three() {
        // The large-part rule is "at least one position on the vacuum", not "exactly one":
        // L (700 x 200, large) passes with two when the shop needs three; S (300 x 200, not
        // large) fails with the same two.
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:l", "OUTLINE", [0.0, 0.0], [700.0, 200.0], 4, 1800.0),
                circle("sketch_chain:lh1", "THROUGH", 100.0, 100.0, 10.0),
                circle("sketch_chain:lh2", "THROUGH", 600.0, 100.0, 10.0),
                chain("sketch_chain:s", "OUTLINE", [800.0, 0.0], [1100.0, 200.0], 4, 1000.0),
                circle("sketch_chain:sh1", "THROUGH", 900.0, 100.0, 10.0),
                circle("sketch_chain:sh2", "THROUGH", 1000.0, 100.0, 10.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(0.0, 0.0), (700.0, 0.0), (700.0, 200.0), (0.0, 200.0)]),
            dxf_circle("THROUGH", 100.0, 100.0, 5.0),
            dxf_circle("THROUGH", 600.0, 100.0, 5.0),
            dxf_lwpolyline("OUTLINE", &[(800.0, 0.0), (1100.0, 0.0), (1100.0, 200.0), (800.0, 200.0)]),
            dxf_circle("THROUGH", 900.0, 100.0, 5.0),
            dxf_circle("THROUGH", 1000.0, 100.0, 5.0),
        ]));
        let p = router_screw_plan(&["sketch_chain:l", "sketch_chain:s"], &["sketch_chain:lh1", "sketch_chain:lh2", "sketch_chain:sh1", "sketch_chain:sh2"]);
        let screw = ScrewSettings { min_positions: 3, ..screw_settings() };
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let screws: Vec<&PartScrew> = outside.operations.iter().flat_map(|o| &o.screws).collect();
        let l = screws.iter().find(|ps| ps.part == "sketch_chain:l").unwrap();
        assert!(l.screwed, "{:?}", l.why);
        assert_eq!(l.positions, vec!["sketch_chain:lh1", "sketch_chain:lh2"]);
        let s = screws.iter().find(|ps| ps.part == "sketch_chain:s").unwrap();
        assert!(!s.screwed);
        assert!(s.why.as_deref().unwrap().starts_with("all 2 screw positions clear the outside cut, but the shop needs 3"), "{:?}", s.why);
    }

    #[test]
    fn a_non_round_cutout_takes_a_screw_only_inside_its_shape_and_clear_of_its_wall() {
        // Each 300 x 200 part has two cut-outs whose boxes are wider than the 20 mm head:
        // R's are 40 x 40 rectangles, so the whole head fits inside them at their centres;
        // S's are 100 x 5 slots turned 45° — their boxes are ~74 mm across (the old box rule
        // passed them), but a screw at the box centre is only 2.5 mm from the slot wall;
        // L's are L-shaped with a 60 x 60 box whose centre lies over solid material, not the
        // cut-out (the old box rule passed them too).
        let rot = |x: f64, y: f64| ((x - y) / 2.0_f64.sqrt(), (x + y) / 2.0_f64.sqrt());
        let slot = |cx: f64, cy: f64| -> Vec<(f64, f64)> {
            [(50.0, -2.5), (50.0, 2.5), (-50.0, 2.5), (-50.0, -2.5)]
                .iter()
                .map(|(x, y)| {
                    let (px, py) = rot(*x, *y);
                    (cx + px, cy + py)
                })
                .collect()
        };
        let bounds = |pts: &[(f64, f64)]| {
            let min = [pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min), pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min)];
            let max = [pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max), pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max)];
            (min, max)
        };
        let r1 = (55.0, 80.0, 95.0, 120.0);
        let r2 = (205.0, 80.0, 245.0, 120.0);
        let s1_pts = slot(475.0, 100.0);
        let s2_pts = slot(625.0, 100.0);
        let l1_pts = [(845.0, 70.0), (905.0, 70.0), (905.0, 90.0), (865.0, 90.0), (865.0, 130.0), (845.0, 130.0)];
        let l2_pts = [(995.0, 70.0), (1055.0, 70.0), (1055.0, 90.0), (1015.0, 90.0), (1015.0, 130.0), (995.0, 130.0)];
        let poly = |id: &str, layer: &str, pts: &[(f64, f64)]| {
            let (min, max) = bounds(pts);
            chain(id, layer, min, max, pts.len() as u64, 0.0)
        };
        let rect = |id: &str, layer: &str, (x0, y0, x1, y1): (f64, f64, f64, f64)| {
            chain(id, layer, [x0, y0], [x1, y1], 4, 2.0 * ((x1 - x0) + (y1 - y0)))
        };
        let chains = vec![
            chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
            rect("sketch_chain:r", "OUTLINE", (0.0, 0.0, 300.0, 200.0)),
            rect("sketch_chain:r1", "THROUGH", r1),
            rect("sketch_chain:r2", "THROUGH", r2),
            rect("sketch_chain:s", "OUTLINE", (400.0, 0.0, 700.0, 200.0)),
            poly("sketch_chain:s1", "THROUGH", &s1_pts),
            poly("sketch_chain:s2", "THROUGH", &s2_pts),
            rect("sketch_chain:l", "OUTLINE", (800.0, 0.0, 1100.0, 200.0)),
            poly("sketch_chain:l1", "THROUGH", &l1_pts),
            poly("sketch_chain:l2", "THROUGH", &l2_pts),
            circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
        ];
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": chains,
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(0.0, 0.0), (300.0, 0.0), (300.0, 200.0), (0.0, 200.0)]),
            dxf_lwpolyline("THROUGH", &[(r1.0, r1.1), (r1.2, r1.1), (r1.2, r1.3), (r1.0, r1.3)]),
            dxf_lwpolyline("THROUGH", &[(r2.0, r2.1), (r2.2, r2.1), (r2.2, r2.3), (r2.0, r2.3)]),
            dxf_lwpolyline("OUTLINE", &[(400.0, 0.0), (700.0, 0.0), (700.0, 200.0), (400.0, 200.0)]),
            dxf_lwpolyline("THROUGH", &s1_pts),
            dxf_lwpolyline("THROUGH", &s2_pts),
            dxf_lwpolyline("OUTLINE", &[(800.0, 0.0), (1100.0, 0.0), (1100.0, 200.0), (800.0, 200.0)]),
            dxf_lwpolyline("THROUGH", &l1_pts),
            dxf_lwpolyline("THROUGH", &l2_pts),
        ]));
        // The old box-only rule would have taken the slot and L boxes.
        for id in ["sketch_chain:s1", "sketch_chain:s2", "sketch_chain:l1", "sketch_chain:l2"] {
            let c = f.chains.iter().find(|c| c.id == id).unwrap();
            assert!(shorter_side(c) + TOL >= screw_settings().head_diameter, "{id} box would have passed the box rule");
        }
        let p = router_screw_plan(
            &["sketch_chain:r", "sketch_chain:s", "sketch_chain:l"],
            &["sketch_chain:r1", "sketch_chain:r2", "sketch_chain:s1", "sketch_chain:s2", "sketch_chain:l1", "sketch_chain:l2"],
        );
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let screws: Vec<&PartScrew> = outside.operations.iter().flat_map(|o| &o.screws).collect();
        let r = screws.iter().find(|ps| ps.part == "sketch_chain:r").unwrap();
        assert!(r.screwed, "{:?}", r.why);
        assert_eq!(r.positions, vec!["sketch_chain:r1", "sketch_chain:r2"]);
        for id in ["sketch_chain:s", "sketch_chain:l"] {
            let ps = screws.iter().find(|ps| ps.part == id).unwrap();
            assert!(!ps.screwed, "{id} must not take the screw");
            assert!(ps.why.as_deref().unwrap().starts_with("no inside cut takes the screw"), "{id}: {:?}", ps.why);
        }
    }

    #[test]
    fn the_hold_list_is_printed_when_the_nest_has_no_inside_program() {
        // A nest of plain parts: no THROUGH contour, so the inside stage is empty and skipped.
        // The outside cut still names each part's hold, and warns when the screw check didn't run.
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:p", "OUTLINE", [100.0, 0.0], [400.0, 200.0], 4, 1000.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[dxf_lwpolyline("OUTLINE", &[(100.0, 0.0), (400.0, 0.0), (400.0, 200.0), (100.0, 200.0)])]));
        let mut p = plan(vec![
            op(OpKind::CutOut, "1/4 Compression", &["sketch_chain:p"], None),
            op(OpKind::MountHoles, "1/4 Compression", &["mount1"], None),
        ]);
        p.mode = SheetMode::Router3Stage;
        let all = [
            std::path::PathBuf::from("Sheet 1-1-mount.camproj"),
            std::path::PathBuf::from("Sheet 1-2-inside.camproj"),
            std::path::PathBuf::from("Sheet 1-3-outside.camproj"),
        ];
        // With the screw check on: the part can't be screwed (no inside cut), and the hold it
        // falls back to is named before the outside program cuts it free.
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        assert_eq!(programs.iter().map(|pr| pr.stage).collect::<Vec<_>>(), vec![0, 2]);
        let outside = programs.iter().find(|pr| pr.stage == 2).unwrap();
        let screws: Vec<PartScrew> = outside.operations.iter().flat_map(|o| o.screws.clone()).collect();
        assert_eq!(screws.len(), 1);
        assert!(!screws[0].screwed);
        let built: Vec<(usize, std::path::PathBuf)> = programs.iter().map(|pr| (pr.stage, all[pr.stage].clone())).collect();
        let sheet = router_setup_sheet(&f, &built, &screws, &settings(hold));
        assert!(sheet.contains("Screw each part down where it is checked below; the parts that are not are held as marked."), "{sheet}");
        assert!(!sheet.contains("Clear any retained inside slugs"), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:p — not screwed down (no inside cut takes the screw"), "{sheet}");
        assert!(sheet.contains("held by tabs (4 tabs)."), "{sheet}");
        let hold_at = sheet.find("Outline sketch_chain:p — not screwed down").unwrap();
        let outside_at = sheet.find("Run program 2 — Sheet 1-3-outside.").unwrap();
        assert!(hold_at < outside_at, "the hold is named before the outside program cuts the part free: {sheet}");
        // With no hold.screw table: the parts are still listed, with the warning that they were
        // not verified — not cut free on vacuum with no mention at all.
        let vacuum = HoldSettings { default: Some(HoldKind::Vacuum), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(vacuum.clone()), PocketRoute::Pocket).unwrap();
        let outside = programs.iter().find(|pr| pr.stage == 2).unwrap();
        // Part p has no inside cut, so the shop's hold (vacuum) holds it, and its record says why.
        let screws: Vec<PartScrew> = outside
            .operations
            .iter()
            .flat_map(|o| o.screws.clone())
            .collect();
        assert_eq!(screws.len(), 1);
        assert_eq!(screws[0].why.as_deref(), Some(NO_INSIDE_CUT));
        let built: Vec<(usize, std::path::PathBuf)> = programs.iter().map(|pr| (pr.stage, all[pr.stage].clone())).collect();
        let sheet = router_setup_sheet(&f, &built, &screws, &settings(vacuum));
        assert!(
            sheet.contains("Screw each part down through its inside cuts — not verified: the agent's configuration sets no sheet.hold.screw thresholds. Verify each screw and clamp clears the outside toolpath. A part with no inside cut is held by the shop's hold, as marked."),
            "{sheet}"
        );
        assert!(
            sheet.contains("Outline sketch_chain:p — not screwed down (the part has no inside cut, so it can't be screwed down through one); held by vacuum."),
            "{sheet}"
        );
        assert!(
            sheet
                .find("Outline sketch_chain:p — not screwed down")
                .unwrap()
                < sheet.find("Run program 2 — Sheet 1-3-outside.").unwrap(),
            "{sheet}"
        );
        assert!(!sheet.contains("program 3"), "the skipped stage leaves no step: {sheet}");
    }

    #[test]
    fn without_screw_thresholds_and_no_shop_hold_the_old_hold_stands() {
        let f = screw_features();
        let mut p = screw_plan();
        // The inside cut-outs take their own hold: with no default, a plan's cut-out with no hold is refused.
        p.operations[1].hold = Some(HoldKind::Vacuum);
        let hold = HoldSettings::default();
        let programs =
            router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        let [cut]: &[BuiltOp; 1] = programs[2].operations.as_slice().try_into().unwrap();
        assert_eq!(
            cut.hold,
            Some(HoldKind::ScrewedThroughInsideCuts),
            "no shop hold to give part c: the old hold stands"
        );
        assert_eq!(cut.chains.len(), 5);
        assert!(cut.screws.is_empty());
        let sheet = router_setup_sheet(&f, &setup_programs(), &[], &settings(hold));
        assert!(
            sheet.contains("Outline sketch_chain:c — confirm hold-down on this part"),
            "{sheet}"
        );
    }

    #[test]
    fn without_screw_thresholds_a_part_with_no_inside_cut_gets_tabs_by_size() {
        let f = screw_features();
        let p = screw_plan();
        let hold = HoldSettings {
            tab_count: Some(4),
            tab_size: Some((8.0, 3.0)),
            by_size: vec![(250.0, 2), (500.0, 6)],
            ..HoldSettings::default()
        };
        let programs =
            router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        let ops = &programs[2].operations;
        let shop = ops
            .iter()
            .find(|o| o.chains.contains(&"sketch_chain:c".to_string()))
            .unwrap();
        assert_eq!(
            shop.hold,
            Some(HoldKind::Tabs),
            "part c is 300 mm long: the 500 mm band"
        );
        assert_eq!(shop.tabs, Some(6));
        assert_eq!(shop.chains, vec!["sketch_chain:c".to_string()]);
        for o in ops
            .iter()
            .filter(|o| !o.chains.contains(&"sketch_chain:c".to_string()))
        {
            assert_eq!(
                o.hold,
                Some(HoldKind::ScrewedThroughInsideCuts),
                "{:?}",
                o.chains
            );
            assert!(o.screws.is_empty());
        }
    }

    #[test]
    fn without_the_dxf_geometry_the_check_verifies_nothing_and_says_so() {
        // The read gives boxes only: without the DXF's rings the check can't tell a part's
        // inside cuts from another part's, so no part is verified and each is held by the
        // shop's hold, named.
        let answer = json!({
            "tools": [{"name": "1/4 Compression", "definition": {"diameter": 6.35, "cutting_data": [{"material": "unknown", "feed": 5080, "stepdown": 6.35}]}}],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:a", "OUTLINE", [0.0, 0.0], [300.0, 200.0], 4, 1000.0),
                circle("sketch_chain:ah1", "THROUGH", 150.0, 100.0, 10.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let f = Features::from_answer(&answer, &SHEET).unwrap();
        let p = router_screw_plan(&["sketch_chain:a"], &["sketch_chain:ah1"]);
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        let ps = outside.operations.iter().flat_map(|o| &o.screws).find(|ps| ps.part == "sketch_chain:a").unwrap();
        assert!(!ps.screwed);
        assert!(ps.why.as_deref().unwrap().contains("the sheet DXF doesn't give the geometry of every outline and through contour (0 of 2 matched)"), "{:?}", ps.why);
        assert_eq!(ps.hold, HoldKind::Tabs);
        let sheet = router_setup_sheet(&f, &setup_programs(), &outside.operations.iter().flat_map(|o| o.screws.clone()).collect::<Vec<_>>(), &settings(hold));
        assert!(sheet.contains("Outline sketch_chain:a — not screwed down (the sheet DXF doesn't give the geometry"), "{sheet}");
    }

    #[test]
    fn a_plan_hold_on_the_outside_cut_is_said_on_the_setup_sheet() {
        // The plan holds every part with tabs: the per-part screw check does not run, and the
        // setup sheet says the plan holds the parts instead of claiming the thresholds are
        // missing — while still listing each part's candidate inside cuts.
        let f = screw_features();
        let mut p = screw_plan();
        p.operations[0].hold = Some(HoldKind::Tabs);
        let hold = HoldSettings { default: Some(HoldKind::Tabs), tab_count: Some(4), tab_size: Some((8.0, 3.0)), screw: Some(screw_settings()), ..HoldSettings::default() };
        let programs = router_programs(&p, &f, &settings(hold.clone()), PocketRoute::Pocket).unwrap();
        let outside = &programs[2];
        assert!(outside.operations.iter().all(|o| o.screws.is_empty()), "the plan's hold stands: no per-part check ran");
        assert!(outside.operations.iter().all(|o| o.hold == Some(HoldKind::Tabs) && o.tabs == Some(4)));
        let sheet = router_setup_sheet(&f, &setup_programs(), &[], &settings(hold));
        assert!(sheet.contains("the plan says how the parts are held (its cut-out's `hold`), so the per-part screw check did not run"), "{sheet}");
        assert!(!sheet.contains("no sheet.hold.screw thresholds"), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:a — sketch_chain:ah1, sketch_chain:ah2"), "{sheet}");
        assert!(sheet.contains("Outline sketch_chain:c — confirm hold-down on this part"), "{sheet}");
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

    /// One closed LWPOLYLINE entity on `layer`, with the bulge (42) of each vertex.
    fn dxf_bulged(layer: &str, pts: &[((f64, f64), f64)]) -> String {
        let mut s = format!("0\nLWPOLYLINE\n8\n{layer}\n90\n{}\n70\n1\n", pts.len());
        for ((x, y), bulge) in pts {
            s.push_str(&format!("10\n{x}\n20\n{y}\n42\n{bulge}\n"));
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

    /// One ARC entity on `layer`: centre (10/20), radius (40), CCW from 50 to 51 degrees.
    fn dxf_arc(layer: &str, cx: f64, cy: f64, r: f64, from_deg: f64, to_deg: f64) -> String {
        format!("0\nARC\n8\n{layer}\n10\n{cx}\n20\n{cy}\n40\n{r}\n50\n{from_deg}\n51\n{to_deg}\n")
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
    fn dxf_rings_chain_the_entities_and_read_arcs_and_bulges() {
        // A closed polyline with a bulge: the arc runs CCW from (0,0) to (10,0), so below the
        // chord through (5,-5), and the chord back. An ARC entity and a LINE chain into the
        // same ring by their endpoints, and the circle stands on its own.
        let bulged = "0\nLWPOLYLINE\n8\nOUTLINE\n90\n2\n70\n1\n10\n0.0\n20\n0.0\n42\n1.0\n10\n10.0\n20\n0.0\n";
        let rings = rings_by_layer(&dxf_doc(&[bulged.to_string(), dxf_circle("THROUGH", 5.0, -2.5, 1.0)]));
        let outline = rings.get("OUTLINE").unwrap();
        assert_eq!(outline.len(), 1, "one ring from the closed polyline");
        // The exact box: the arc's bottom extreme, not the flattened points' near-miss of it.
        assert!((outline[0].min[0]).abs() < 1e-9 && (outline[0].min[1] + 5.0).abs() < 1e-9, "{:?}", outline[0].min);
        assert!((outline[0].max[0] - 10.0).abs() < 1e-9 && (outline[0].max[1]).abs() < 1e-9, "{:?}", outline[0].max);
        assert!(outline[0].contains_point((5.0, -2.5)), "inside the half-disc");
        assert!(!outline[0].contains_point((5.0, 2.5)), "above the chord is outside");
        assert!((outline[0].distance((5.0, 1.0)) - 1.0).abs() < 0.02, "the chord side is 1 mm off");
        assert_eq!(rings.get("THROUGH").unwrap().len(), 1, "the circle is a ring on its own");
        // The same half-disc from an ARC entity (180° to 360°) and a LINE, chained by endpoints.
        let chained = rings_by_layer(&dxf_doc(&[dxf_arc("OUTLINE", 5.0, 0.0, 5.0, 180.0, 360.0), dxf_line("OUTLINE", (10.0, 0.0), (0.0, 0.0))]));
        let o2 = chained.get("OUTLINE").unwrap();
        assert_eq!(o2.len(), 1, "the arc and the line chain into one ring");
        assert!((o2[0].min[1] + 5.0).abs() < 1e-9 && (o2[0].max[0] - 10.0).abs() < 1e-9, "{:?}", o2[0].min);
        // An open chain that doesn't close gives no ring.
        let open = rings_by_layer(&dxf_doc(&[dxf_line("OUTLINE", (0.0, 0.0), (10.0, 0.0)), dxf_line("OUTLINE", (50.0, 50.0), (60.0, 50.0))]));
        assert!(open.get("OUTLINE").unwrap().is_empty(), "two disjoint lines are no ring");
    }

    #[test]
    fn match_dxf_contours_matches_the_read_by_their_boxes() {
        let answer = json!({
            "tools": [],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:outA", "OUTLINE", [-1200.0, -600.0], [-600.0, -200.0], 4, 2000.0),
                circle("sketch_chain:h35", "THROUGH", -1100.0, -400.0, 35.0),
                circle("mount1", "MOUNT", 0.0, 10.0, 10.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        // The outline as four LINEs (chained into its ring), the hole as a CIRCLE, both in the
        // nest frame (the read's centred frame plus (1219.2, 609.6)). The stock border and the
        // mount hole are matched to nothing (the check reads outlines and through contours only).
        f.match_dxf_contours(&dxf_doc(&[
            dxf_line("OUTLINE", (19.2, 9.6), (619.2, 9.6)),
            dxf_line("OUTLINE", (619.2, 9.6), (619.2, 409.6)),
            dxf_line("OUTLINE", (619.2, 409.6), (19.2, 409.6)),
            dxf_line("OUTLINE", (19.2, 409.6), (19.2, 9.6)),
            dxf_circle("THROUGH", 119.2, 209.6, 17.5),
            dxf_lwpolyline("STOCK", &[(0.0, 0.0), (2438.4, 0.0), (2438.4, 1219.2), (0.0, 1219.2)]),
            dxf_circle("MOUNT", 1219.2, 619.6, 5.0),
        ]));
        assert_eq!(f.contour_rings.len(), 2, "the outline (four chained lines) and the hole");
        assert!(f.contour_rings.contains_key("sketch_chain:outA"));
        assert!(f.contour_rings.contains_key("sketch_chain:h35"));
        // A ring on another box matches no contour, and a contour with no ring gets none.
        let mut g = Features::from_answer(&answer, &SHEET).unwrap();
        g.match_dxf_contours(&dxf_doc(&[
            dxf_line("OUTLINE", (0.0, 0.0), (100.0, 0.0)),
            dxf_line("OUTLINE", (100.0, 0.0), (100.0, 50.0)),
            dxf_line("OUTLINE", (100.0, 50.0), (0.0, 50.0)),
            dxf_line("OUTLINE", (0.0, 50.0), (0.0, 0.0)),
        ]));
        assert!(g.contour_rings.is_empty(), "a ring on another box matches no contour");
    }

    /// The centred read of a 600 x 400 mm part with two 8 mm through holes, on a sheet of
    /// the SHEET size: the STOCK chain runs from (-L/2, -W/2) to (L/2, W/2).
    fn centred_read() -> Value {
        json!({
            "tools": [],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:outline", "OUTLINE", [-300.0, -200.0], [300.0, 200.0], 4, 2000.0),
                circle("sketch_chain:h1", "THROUGH", -150.0, 0.0, 8.0),
                circle("sketch_chain:h2", "THROUGH", 150.0, 0.0, 8.0),
            ],
        })
    }

    #[test]
    fn match_dxf_contours_moves_a_nest_dxf_into_the_reads_frame() {
        let mut f = Features::from_answer(&centred_read(), &SHEET).unwrap();
        // The same geometry in the nest frame: the sheet starts at its corner, so every
        // point moves by (+1219.2, +609.6).
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline(
                "STOCK",
                &[(0.0, 0.0), (2438.4, 0.0), (2438.4, 1219.2), (0.0, 1219.2)],
            ),
            dxf_lwpolyline(
                "OUTLINE",
                &[
                    (919.2, 409.6),
                    (1519.2, 409.6),
                    (1519.2, 809.6),
                    (919.2, 809.6),
                ],
            ),
            dxf_circle("THROUGH", 1069.2, 609.6, 4.0),
            dxf_circle("THROUGH", 1369.2, 609.6, 4.0),
        ]));
        assert_eq!(
            f.contour_rings.len(),
            3,
            "the outline and both holes get a ring"
        );
        for c in f.chains.iter().filter(|c| c.id != "sketch_chain:stock") {
            assert!(f.contour_rings.contains_key(&c.id), "{} has no ring", c.id);
            let ring = &f.contour_rings[&c.id];
            for k in 0..2 {
                assert!(
                    (ring.min[k] - c.min[k]).abs() <= TOL,
                    "{} min[{k}]: ring {} read {}",
                    c.id,
                    ring.min[k],
                    c.min[k]
                );
                assert!(
                    (ring.max[k] - c.max[k]).abs() <= TOL,
                    "{} max[{k}]: ring {} read {}",
                    c.id,
                    ring.max[k],
                    c.max[k]
                );
            }
        }
    }

    #[test]
    fn the_screw_check_screws_a_part_matched_in_the_nest_frame() {
        let mut f = Features::from_answer(&centred_read(), &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline(
                "STOCK",
                &[(0.0, 0.0), (2438.4, 0.0), (2438.4, 1219.2), (0.0, 1219.2)],
            ),
            dxf_lwpolyline(
                "OUTLINE",
                &[
                    (919.2, 409.6),
                    (1519.2, 409.6),
                    (1519.2, 809.6),
                    (919.2, 809.6),
                ],
            ),
            dxf_circle("THROUGH", 1069.2, 609.6, 4.0),
            dxf_circle("THROUGH", 1369.2, 609.6, 4.0),
        ]));
        let outline = f
            .chains
            .iter()
            .find(|c| c.id == "sketch_chain:outline")
            .unwrap();
        // The shop test values: a 4.826 mm screw, a 9.906 mm head, two positions, 3.048 mm of
        // safety. The 9.525 mm outside tool sets the clearance from the outline.
        let screw = ScrewSettings {
            screw_diameter: 4.826,
            head_diameter: 9.906,
            min_positions: 2,
            large_when: None,
            safety_margin: 3.048,
        };
        let ps = part_screw(outline, &f, &screw, Some(9.525));
        assert!(ps.screwed, "{:?}", ps.why);
        assert!(
            ps.positions.contains(&"sketch_chain:h1".to_string()),
            "{:?}",
            ps.positions
        );
        assert!(
            ps.positions.contains(&"sketch_chain:h2".to_string()),
            "{:?}",
            ps.positions
        );
    }

    #[test]
    fn a_ring_cut_is_not_screwed_down_through_its_loose_middle() {
        // A ring cut: an outer circle at the head's size and an inner hole at
        // the screw's size, at one centre. Neither is a screw position: the
        // inner lies inside the outer, and the outer's head would overlap the
        // inner's wall.
        let answer = json!({
            "tools": [],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:outline", "OUTLINE", [-300.0, -200.0], [300.0, 200.0], 4, 2000.0),
                circle("sketch_chain:ring_outer", "THROUGH", -150.0, 0.0, 20.0),
                circle("sketch_chain:ring_inner", "THROUGH", -150.0, 0.0, 8.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(-300.0, -200.0), (300.0, -200.0), (300.0, 200.0), (-300.0, 200.0)]),
            dxf_circle("THROUGH", -150.0, 0.0, 10.0),
            dxf_circle("THROUGH", -150.0, 0.0, 4.0),
        ]));
        let outline = f.chains.iter().find(|c| c.id == "sketch_chain:outline").unwrap();
        let ps = part_screw(outline, &f, &screw_settings(), Some(9.525));
        assert!(!ps.screwed, "{:?}", ps.why);
        assert!(ps.positions.is_empty());
    }

    #[test]
    fn concentric_holes_count_as_one_centre() {
        let answer = json!({
            "tools": [],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:outline", "OUTLINE", [-300.0, -200.0], [300.0, 200.0], 4, 2000.0),
                circle("sketch_chain:h1", "THROUGH", -150.0, 0.0, 8.0),
                circle("sketch_chain:h2", "THROUGH", -150.0, 0.0, 8.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(-300.0, -200.0), (300.0, -200.0), (300.0, 200.0), (-300.0, 200.0)]),
            dxf_circle("THROUGH", -150.0, 0.0, 4.0),
            dxf_circle("THROUGH", -150.0, 0.0, 4.0),
        ]));
        let outline = f.chains.iter().find(|c| c.id == "sketch_chain:outline").unwrap();
        let ps = part_screw(outline, &f, &screw_settings(), Some(9.525));
        assert!(!ps.screwed, "{:?}", ps.why);
        assert!(ps.positions.is_empty());
    }

    #[test]
    fn a_hole_drawn_as_two_arcs_still_takes_a_screw() {
        // One hole is a full circle split into two arcs; the other is a plain
        // circle. Both are screw positions, so the part is screwed.
        let answer = json!({
            "tools": [],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:outline", "OUTLINE", [-300.0, -200.0], [300.0, 200.0], 4, 2000.0),
                chain("sketch_chain:h1", "THROUGH", [-154.0, -4.0], [-146.0, 4.0], 2, std::f64::consts::PI * 8.0),
                circle("sketch_chain:h2", "THROUGH", 150.0, 0.0, 8.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(-300.0, -200.0), (300.0, -200.0), (300.0, 200.0), (-300.0, 200.0)]),
            dxf_arc("THROUGH", -150.0, 0.0, 4.0, 0.0, 180.0),
            dxf_arc("THROUGH", -150.0, 0.0, 4.0, 180.0, 360.0),
            dxf_circle("THROUGH", 150.0, 0.0, 4.0),
        ]));
        let outline = f.chains.iter().find(|c| c.id == "sketch_chain:outline").unwrap();
        let ps = part_screw(outline, &f, &screw_settings(), Some(9.525));
        assert!(ps.screwed, "{:?}", ps.why);
        assert_eq!(ps.positions.len(), 2);
    }

    #[test]
    fn a_cut_out_exactly_the_head_size_still_takes_a_screw() {
        // A square cut-out exactly the screw head across, plus a plain screw
        // hole: the square is a screw position at its box centre.
        let answer = json!({
            "tools": [],
            "chains": [
                chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                chain("sketch_chain:outline", "OUTLINE", [-300.0, -200.0], [300.0, 200.0], 4, 2000.0),
                chain("sketch_chain:slot", "THROUGH", [-160.0, -10.0], [-140.0, 10.0], 4, 80.0),
                circle("sketch_chain:h2", "THROUGH", 150.0, 0.0, 8.0),
            ],
        });
        let mut f = Features::from_answer(&answer, &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline("OUTLINE", &[(-300.0, -200.0), (300.0, -200.0), (300.0, 200.0), (-300.0, 200.0)]),
            dxf_lwpolyline("THROUGH", &[(-160.0, -10.0), (-140.0, -10.0), (-140.0, 10.0), (-160.0, 10.0)]),
            dxf_circle("THROUGH", 150.0, 0.0, 4.0),
        ]));
        let outline = f.chains.iter().find(|c| c.id == "sketch_chain:outline").unwrap();
        let ps = part_screw(outline, &f, &screw_settings(), Some(9.525));
        assert!(ps.screwed, "{:?}", ps.why);
        assert_eq!(ps.positions.len(), 2);
    }

    #[test]
    fn a_dxf_with_no_stock_border_is_taken_as_drawn_in_the_reads_frame() {
        let mut f = Features::from_answer(&centred_read(), &SHEET).unwrap();
        f.match_dxf_contours(&dxf_doc(&[
            dxf_lwpolyline(
                "OUTLINE",
                &[
                    (-300.0, -200.0),
                    (300.0, -200.0),
                    (300.0, 200.0),
                    (-300.0, 200.0),
                ],
            ),
            dxf_circle("THROUGH", -150.0, 0.0, 4.0),
            dxf_circle("THROUGH", 150.0, 0.0, 4.0),
        ]));
        assert_eq!(
            f.contour_rings.len(),
            3,
            "no STOCK border means no shift: the centred DXF matches the read"
        );
        let outline = &f.contour_rings["sketch_chain:outline"];
        assert!(
            (outline.min[0] + 300.0).abs() < TOL && (outline.min[1] + 200.0).abs() < TOL,
            "{:?}",
            outline.min
        );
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

    // -----------------------------------------------------------------------------------------
    // Arcs walked backwards: the same ring whichever way the contour is drawn
    // -----------------------------------------------------------------------------------------

    /// One piece of a contour in walk order: a line from `a` to `b`, or an ARC entity (centre,
    /// radius, CCW start and end in degrees; an ARC is always drawn CCW).
    #[derive(Clone, Copy)]
    enum Walk {
        Line((f64, f64), (f64, f64)),
        Arc((f64, f64), f64, f64, f64),
    }

    /// The pieces as DXF entities, walked forwards (each as it is drawn).
    fn walk_fwd(items: &[Walk]) -> Vec<String> {
        items
            .iter()
            .map(|it| match *it {
                Walk::Line(a, b) => dxf_line("OUTLINE", a, b),
                Walk::Arc(c, r, from, to) => dxf_arc("OUTLINE", c.0, c.1, r, from, to),
            })
            .collect()
    }

    /// The same pieces walked backwards: the reverse order, each line from its other end.
    fn walk_back(items: &[Walk]) -> Vec<String> {
        items
            .iter()
            .rev()
            .map(|it| match *it {
                Walk::Line(a, b) => dxf_line("OUTLINE", b, a),
                Walk::Arc(c, r, from, to) => dxf_arc("OUTLINE", c.0, c.1, r, from, to),
            })
            .collect()
    }

    /// The pieces, rotated so that piece `k` is the last entity of the file (the one a chain
    /// starts from).
    fn starting_at(items: &[Walk], k: usize) -> Vec<Walk> {
        items[k + 1..].iter().chain(items[..=k].iter()).copied().collect()
    }

    /// A 400 x 300 plate: R30 corners at three corners, a sharp corner at (400, 0).
    /// In walk order counter-clockwise.
    fn plate_items() -> Vec<Walk> {
        vec![
            Walk::Line((400.0, 0.0), (400.0, 270.0)),
            Walk::Arc((370.0, 270.0), 30.0, 0.0, 90.0),
            Walk::Line((370.0, 300.0), (30.0, 300.0)),
            Walk::Arc((30.0, 270.0), 30.0, 90.0, 180.0),
            Walk::Line((0.0, 270.0), (0.0, 30.0)),
            Walk::Arc((30.0, 30.0), 30.0, 180.0, 270.0),
            Walk::Line((30.0, 0.0), (400.0, 0.0)),
        ]
    }

    /// The plate's two 8 mm holes, each 15 mm inside a round corner on its diagonal.
    fn plate_holes() -> (f64, Vec<String>) {
        let k = 15.0 / 2f64.sqrt();
        (k, vec![dxf_circle("THROUGH", 30.0 - k, 30.0 - k, 4.0), dxf_circle("THROUGH", 370.0 + k, 270.0 + k, 4.0)])
    }

    /// The OUTLINE ring of a DXF made of `entities`: exactly one.
    fn outline_ring(entities: &[String]) -> Ring {
        let mut rings = rings_by_layer(&dxf_doc(entities)).remove("OUTLINE").unwrap_or_default();
        assert_eq!(rings.len(), 1, "one outline ring");
        rings.remove(0)
    }

    /// True when two segments cross at a point that is not an end of either.
    fn segments_cross(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
        let side = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0);
        side(a, b, c) * side(a, b, d) < 0.0 && side(c, d, a) * side(c, d, b) < 0.0
    }

    /// True when the ring's flattened polygon crosses itself.
    fn crosses_itself(ring: &Ring) -> bool {
        let p = &ring.flat;
        let n = p.len();
        (0..n).any(|i| (i + 2..n).any(|j| !(i == 0 && j == n - 1) && segments_cross(p[i], p[(i + 1) % n], p[j], p[(j + 1) % n])))
    }

    /// The 400 x 300 plate's exact area, mm²: the box less three R30 corners.
    fn plate_area() -> f64 {
        120000.0 - 3.0 * 900.0 * (1.0 - std::f64::consts::FRAC_PI_4)
    }

    fn assert_plate_ring(ring: &Ring, how: &str) {
        let area = plate_area();
        assert!((ring.area - area).abs() <= area * 0.001, "{how}: area {} mm2, want {area} mm2", ring.area);
        assert!(
            (ring.min[0] - 0.0).abs() < 1e-6 && (ring.min[1] - 0.0).abs() < 1e-6 && (ring.max[0] - 400.0).abs() < 1e-6 && (ring.max[1] - 300.0).abs() < 1e-6,
            "{how}: box {:?} to {:?}, want 0,0 to 400,300",
            ring.min,
            ring.max
        );
        assert!(!crosses_itself(ring), "{how}: the ring crosses itself");
    }

    #[test]
    fn a_ring_with_round_corners_is_the_same_whichever_way_it_is_drawn() {
        let items = plate_items();
        let bulge = std::f64::consts::FRAC_PI_8.tan();
        let ccw_bulges = vec![
            ((400.0, 0.0), 0.0),
            ((400.0, 270.0), bulge),
            ((370.0, 300.0), 0.0),
            ((30.0, 300.0), bulge),
            ((0.0, 270.0), 0.0),
            ((0.0, 30.0), bulge),
            ((30.0, 0.0), 0.0),
        ];
        let cw_bulges = vec![
            ((400.0, 0.0), 0.0),
            ((30.0, 0.0), -bulge),
            ((0.0, 30.0), 0.0),
            ((0.0, 270.0), -bulge),
            ((30.0, 300.0), 0.0),
            ((370.0, 300.0), -bulge),
            ((400.0, 270.0), 0.0),
        ];
        let cases: Vec<(&str, Vec<String>)> = vec![
            ("counter-clockwise, starting with a line", walk_fwd(&items)),
            ("clockwise, starting with a line", walk_back(&items)),
            ("counter-clockwise, starting with an arc", walk_fwd(&starting_at(&items, 1))),
            ("clockwise, starting with an arc", walk_back(&starting_at(&items, 3))),
        ];
        for (how, entities) in &cases {
            assert_plate_ring(&outline_ring(entities), how);
        }
        let lw = |pts: &[((f64, f64), f64)]| vec![dxf_bulged("OUTLINE", pts)];
        assert_plate_ring(&outline_ring(&lw(&ccw_bulges)), "LWPOLYLINE, positive bulges");
        assert_plate_ring(&outline_ring(&lw(&cw_bulges)), "LWPOLYLINE, negative bulges");
    }

    #[test]
    fn an_l_with_an_inner_fillet_is_the_same_whichever_way_it_is_drawn() {
        let items = vec![
            Walk::Line((0.0, 0.0), (300.0, 0.0)),
            Walk::Line((300.0, 0.0), (300.0, 100.0)),
            Walk::Line((300.0, 100.0), (120.0, 100.0)),
            Walk::Arc((120.0, 120.0), 20.0, 180.0, 270.0),
            Walk::Line((100.0, 120.0), (100.0, 200.0)),
            Walk::Line((100.0, 200.0), (0.0, 200.0)),
            Walk::Line((0.0, 200.0), (0.0, 0.0)),
        ];
        // The L is 40 000 mm2; the fillet adds the corner square less its quarter disk.
        let area = 40000.0 + 400.0 - 100.0 * std::f64::consts::PI;
        let cases: Vec<(&str, Vec<String>)> = vec![
            ("as drawn", walk_fwd(&items)),
            ("reversed", walk_back(&items)),
            ("starting with the arc", walk_fwd(&starting_at(&items, 3))),
            ("reversed, starting with the arc", walk_back(&starting_at(&items, 3))),
        ];
        for (how, entities) in &cases {
            let ring = outline_ring(entities);
            assert!((ring.area - area).abs() <= area * 0.001, "{how}: area {} mm2, want {area} mm2", ring.area);
            assert!(ring.min == [0.0, 0.0] && ring.max[0] == 300.0 && ring.max[1] == 200.0, "{how}: box {:?} to {:?}", ring.min, ring.max);
            assert!(!crosses_itself(&ring), "{how}: the ring crosses itself");
            assert!(ring.contains_point((105.0, 105.0)), "{how}: a point 1.2 mm inside the fillet is inside");
            assert!(!ring.contains_point((107.0, 107.0)), "{how}: a point 1.6 mm outside the fillet is outside");
        }
    }

    #[test]
    fn the_plate_takes_two_screws_whichever_way_it_is_drawn() {
        let (k, holes) = plate_holes();
        let items = plate_items();
        let screw = ScrewSettings { screw_diameter: 4.826, head_diameter: 9.906, min_positions: 2, large_when: None, safety_margin: 3.048 };
        for (how, outline) in [("counter-clockwise", walk_fwd(&items)), ("clockwise", walk_back(&items))] {
            let mut entities = outline;
            entities.extend(holes.iter().cloned());
            let answer = json!({
                "tools": [],
                "chains": [
                    chain("sketch_chain:stock", "STOCK", [-1219.2, -609.6], [1219.2, 609.6], 4, 7315.2),
                    chain("sketch_chain:outline", "OUTLINE", [0.0, 0.0], [400.0, 300.0], 8, 1000.0),
                    circle("sketch_chain:h1", "THROUGH", 30.0 - k, 30.0 - k, 8.0),
                    circle("sketch_chain:h2", "THROUGH", 370.0 + k, 270.0 + k, 8.0),
                ],
            });
            let mut f = Features::from_answer(&answer, &SHEET).unwrap();
            f.match_dxf_contours(&dxf_doc(&entities));
            let outline = f.chains.iter().find(|c| c.id == "sketch_chain:outline").unwrap();
            let ps = part_screw(outline, &f, &screw, Some(9.525));
            assert!(ps.screwed, "{how}: {:?}", ps.why);
            assert_eq!(ps.positions.len(), 2, "{how}: two positions");
        }
    }

    #[test]
    fn the_distance_to_a_round_corner_is_the_distance_to_its_arc_whichever_way_it_is_drawn() {
        let (k, _) = plate_holes();
        let items = plate_items();
        let centre = (370.0 + k, 270.0 + k);
        // The hole centre is 15 mm inside the arc of its corner (centre 370, 270, R30).
        for (how, entities) in [("counter-clockwise", walk_fwd(&items)), ("clockwise", walk_back(&items))] {
            let ring = outline_ring(&entities);
            let d = ring.distance(centre);
            assert!((d - 15.0).abs() <= FLAT_SAG + 1e-9, "{how}: {d} mm, want 15 mm within {FLAT_SAG} mm");
        }
    }
}
