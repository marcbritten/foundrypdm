//! A minimal, explicit DXF reader for laser nesting.
//!
//! DXF is a stream of `(group_code, value)` pairs. This reader supports the
//! geometry a flat-pattern export needs: `LINE`, `CIRCLE`, `ARC`, `LWPOLYLINE`,
//! `POINT`, `SPLINE` and `ELLIPSE` (sampled into polylines on the entity's
//! layer, closed when the curve is closed), and simple `INSERT` (block
//! expansion with position/rotation/uniform scale). Open 2D `POLYLINE`
//! entities are reconstructed as polylines; known non-geometry entities are
//! ignored. Layer names come from group 8. Units come from the `$INSUNITS`
//! header variable.

use crate::geom::Point;
use std::collections::HashMap;
use thiserror::Error;

/// The physical units the source DXF was drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    /// Millimetres.
    Mm,
    /// Inches.
    Inch,
    /// The file declared no units; a caller must supply an explicit override.
    Unknown,
}

impl Unit {
    /// Convert a file length to millimetres.
    pub fn to_mm(self, value: f64) -> f64 {
        match self {
            Unit::Mm => value,
            Unit::Inch => value * 25.4,
            Unit::Unknown => value,
        }
    }

    /// Millimetres per one unit of this unit (1 for mm, 25.4 for inches). An unknown unit reads
    /// as millimetres, matching [`Unit::to_mm`].
    pub fn mm_per(self) -> f64 {
        match self {
            Unit::Mm => 1.0,
            Unit::Inch => 25.4,
            Unit::Unknown => 1.0,
        }
    }

    /// The DXF `$INSUNITS` group-70 code this unit is written as (4 millimetres, 1 inch). An
    /// unknown unit reads as millimetres, like the writer's default.
    pub fn insunits(self) -> i32 {
        match self {
            Unit::Inch => 1,
            _ => 4,
        }
    }

    fn from_insunits(code: i32) -> Option<Self> {
        // The DXF reference: $INSUNITS group-70 value 1 is inches (2 feet, 3 miles,
        // 4 millimetres, 5 centimetres, …). This reader only tells millimetres from
        // inches, so code 1 reads as inches and the other metric codes of 2..=9 as
        // millimetres; 10..=21 keep reading as inches (files from the CAD tools this
        // PDM feeds declare inches that way), 22 nanometres and the rest are unknown.
        Some(match code {
            1 => Unit::Inch,
            2..=9 => Unit::Mm,
            10..=21 => Unit::Inch,
            _ => Unit::Unknown,
        })
    }
}

/// A planar curve primitive, in the file's native units.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Primitive {
    /// A straight segment (open).
    Line {
        layer: String,
        start: Point,
        end: Point,
    },
    /// A full circle (closed).
    Circle {
        layer: String,
        center: Point,
        radius: f64,
    },
    /// A circular arc (open). Angles in degrees, counter-clockwise.
    Arc {
        layer: String,
        center: Point,
        radius: f64,
        start_deg: f64,
        end_deg: f64,
    },
    /// A polyline (LWPOLYLINE). `bulges` is per-vertex; `None` = straight edge.
    Polyline {
        layer: String,
        points: Vec<Point>,
        bulges: Vec<Option<f64>>,
        closed: bool,
    },
    /// A zero-length point (mark candidate).
    Point { layer: String, pos: Point },
    /// A single-line text annotation (label). Not cutting geometry.
    Text {
        layer: String,
        pos: Point,
        height: f64,
        content: String,
    },
}

/// Convert a parsed DXF to millimetres.
///
/// Unit precedence:
/// 1. `override_unit` — an explicit per-part unit ("mm" / "in" / "inch");
/// 2. the file's `$INSUNITS`, when the override is "unknown" or absent;
/// 3. `default_unit` — the nest-level default, when the file declares no units.
///
/// A file that declares no units and has no default is treated as millimetres.
pub fn to_mm(d: &Dxf, override_unit: &str, default_unit: &str) -> Vec<Primitive> {
    let effective = match parse_unit(override_unit) {
        Some(u) => u,
        None => match d.units {
            Unit::Unknown => parse_unit(default_unit).unwrap_or(Unit::Mm),
            other => other,
        },
    };
    let factor = if effective == Unit::Inch { 25.4 } else { 1.0 };
    if factor == 1.0 {
        return d.primitives.clone();
    }
    d.primitives
        .iter()
        .map(|p| scale_primitive(p, factor))
        .collect()
}

/// Parse a user-facing unit string. "unknown"/"" -> None (defer to the file).
fn parse_unit(s: &str) -> Option<Unit> {
    match s.trim().to_ascii_lowercase().as_str() {
        "mm" | "metric" => Some(Unit::Mm),
        "in" | "inch" | "inches" | "imperial" => Some(Unit::Inch),
        _ => None,
    }
}

/// Scale all coordinates (and radii) of a primitive by `f`.
pub fn scale_primitive(p: &Primitive, f: f64) -> Primitive {
    let spt = |pt: &Point| Point::new(pt.x * f, pt.y * f);
    match p {
        Primitive::Line { layer, start, end } => Primitive::Line {
            layer: layer.clone(),
            start: spt(start),
            end: spt(end),
        },
        Primitive::Circle {
            layer,
            center,
            radius,
        } => Primitive::Circle {
            layer: layer.clone(),
            center: spt(center),
            radius: radius * f,
        },
        Primitive::Arc {
            layer,
            center,
            radius,
            start_deg,
            end_deg,
        } => Primitive::Arc {
            layer: layer.clone(),
            center: spt(center),
            radius: radius * f,
            start_deg: *start_deg,
            end_deg: *end_deg,
        },
        Primitive::Polyline {
            layer,
            points,
            bulges,
            closed,
        } => Primitive::Polyline {
            layer: layer.clone(),
            points: points.iter().map(spt).collect(),
            bulges: bulges.clone(),
            closed: *closed,
        },
        Primitive::Point { layer, pos } => Primitive::Point {
            layer: layer.clone(),
            pos: spt(pos),
        },
        Primitive::Text {
            layer,
            pos,
            height,
            content,
        } => Primitive::Text {
            layer: layer.clone(),
            pos: spt(pos),
            height: height * f,
            content: content.clone(),
        },
    }
}

impl Primitive {
    /// The layer this primitive lives on.
    pub fn layer(&self) -> String {
        match self {
            Self::Line { layer, .. }
            | Self::Circle { layer, .. }
            | Self::Arc { layer, .. }
            | Self::Polyline { layer, .. }
            | Self::Point { layer, .. }
            | Self::Text { layer, .. } => layer.clone(),
        }
    }
}

/// A parsed DXF document.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Dxf {
    pub units: Unit,
    pub layers: Vec<String>,
    pub primitives: Vec<Primitive>,
}

#[derive(Debug, Error, PartialEq)]
pub enum DxfError {
    #[error("bad group code at line {0}: not an integer")]
    BadGroupCode(usize),
    #[error("unexpected end of file")]
    Eof,
    #[error("unsupported cut entity '{kind}' on layer '{layer}'")]
    UnsupportedEntity { kind: String, layer: String },
    #[error("polyline on layer '{layer}' has fewer than 2 vertices")]
    PolylineTooShort { layer: String },
    #[error("arc on layer '{layer}' has zero or negative radius")]
    BadArcRadius { layer: String },
    #[error("circle on layer '{layer}' has zero or negative radius")]
    BadCircleRadius { layer: String },
    #[error("block '{block}' referenced by INSERT not defined")]
    MissingBlock { block: String },
    #[error("INSERT recursion limit reached at block '{block}'")]
    InsertRecursion { block: String },
    #[error("non-finite coordinate in entity on layer '{layer}'")]
    NonFinite { layer: String },
}

type Result<T> = std::result::Result<T, DxfError>;

const INSERT_DEPTH_LIMIT: usize = 16;

#[derive(Debug, Clone, Default)]
struct Raw {
    kind: String,
    layer: String,
    block: Option<String>,
    nums: HashMap<i32, f64>,
    strs: HashMap<i32, String>,
    // LWPOLYLINE vertices in order as (x, y, bulge); bulge is per-vertex.
    verts: Vec<(f64, f64, Option<f64>)>,
    // SPLINE control points and fit points in file order as (x, y); a point
    // whose y has not arrived yet carries NaN and is dropped at expansion.
    spline_control: Vec<(f64, f64)>,
    spline_fit: Vec<(f64, f64)>,
    // SPLINE knot values and control-point weights, in file order.
    spline_knots: Vec<f64>,
    spline_weights: Vec<f64>,
}

impl Raw {
    fn n(&self, c: i32) -> Option<f64> {
        self.nums.get(&c).copied()
    }
    fn n_def(&self, c: i32, d: f64) -> f64 {
        self.n(c).unwrap_or(d)
    }
    fn s(&self, c: i32) -> Option<String> {
        self.strs.get(&c).cloned()
    }
}

/// Parse a DXF document from text.
pub fn parse(input: &str) -> Result<Dxf> {
    let lines: Vec<&str> = input.lines().collect();
    let mut pairs: Vec<(i32, String)> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let code_str = lines[i].trim();
        if code_str.is_empty() {
            i += 1;
            continue;
        }
        let code: i32 = code_str
            .parse()
            .map_err(|_| DxfError::BadGroupCode(i + 1))?;
        i += 1;
        let value = if i < lines.len() {
            let v = lines[i].trim();
            i += 1;
            v.to_string()
        } else {
            return Err(DxfError::Eof);
        };
        pairs.push((code, value));
    }

    // Walk the pairs: track the current section, header variable name, current
    // block, and accumulate the current raw entity until the next group 0.
    let mut units = Unit::Unknown;
    let mut layers: Vec<String> = Vec::new();
    let mut blocks: HashMap<String, Vec<Raw>> = HashMap::new();
    let mut top: Vec<Raw> = Vec::new();

    let mut section = String::new();
    let mut current_block: Option<String> = None;
    let mut hdr_var = String::new();
    let mut raw: Option<Raw> = None;
    let mut pending_section = false;

    let flush = |raw: &mut Option<Raw>,
                 top: &mut Vec<Raw>,
                 blocks: &mut HashMap<String, Vec<Raw>>,
                 current_block: &Option<String>| {
        if let Some(r) = raw.take() {
            match current_block {
                Some(b) => blocks.entry(b.clone()).or_default().push(r),
                None => top.push(r),
            }
        }
    };

    for (code, value) in &pairs {
        if *code == 0 {
            flush(&mut raw, &mut top, &mut blocks, &current_block);
            let k = value.to_ascii_uppercase();
            match k.as_str() {
                "SECTION" => {
                    pending_section = true;
                }
                "ENDSEC" => {
                    section.clear();
                }
                "EOF" => {}
                "TABLE" => {}
                "ENDTAB" => {}
                "BLOCK" => {
                    raw = Some(Raw {
                        kind: "BLOCK".into(),
                        ..Default::default()
                    });
                }
                "ENDBLK" => {
                    current_block = None;
                }
                "LAYER" => {
                    raw = Some(Raw {
                        kind: "LAYER".into(),
                        ..Default::default()
                    });
                }
                "INSERT" | "LINE" | "CIRCLE" | "ARC" | "LWPOLYLINE" | "POINT" | "SPLINE"
                | "ELLIPSE" | "POLYLINE" | "VERTEX" | "SEQEND" | "TEXT" | "MTEXT" => {
                    raw = Some(Raw {
                        kind: k,
                        ..Default::default()
                    });
                }
                _ => {
                    raw = None;
                }
            }
            continue;
        }

        if pending_section && *code == 2 {
            // The group-2 immediately after a SECTION row names the section.
            section = value.to_ascii_uppercase();
            pending_section = false;
            continue;
        }

        match *code {
            // SPLINE geometry: control points (10/20), fit points (11/21),
            // knots (40), weights (41) and degree (71). Tangents (12/13) and
            // the tolerance codes (42/43/44) carry nothing the sampler needs.
            10 | 11 | 12 | 13 | 20 | 21 | 22 | 23 | 30 | 31 | 32 | 33 | 40 | 41 | 42 | 43 | 44
            | 71 | 72 | 73 | 74
                if raw.as_ref().is_some_and(|r| r.kind == "SPLINE") =>
            {
                if let Some(r) = raw.as_mut()
                    && let Ok(n) = value.parse::<f64>()
                {
                    match *code {
                        10 => r.spline_control.push((n, f64::NAN)),
                        11 => r.spline_fit.push((n, f64::NAN)),
                        20 => {
                            if let Some(last) = r.spline_control.last_mut()
                                && last.1.is_nan()
                            {
                                last.1 = n;
                            }
                        }
                        21 => {
                            if let Some(last) = r.spline_fit.last_mut()
                                && last.1.is_nan()
                            {
                                last.1 = n;
                            }
                        }
                        40 => r.spline_knots.push(n),
                        41 => r.spline_weights.push(n),
                        71 => {
                            r.nums.insert(71, n);
                        }
                        _ => {}
                    }
                }
            }
            9 => {
                // Header variable name.
                if section == "HEADER" {
                    hdr_var = value.clone();
                }
            }
            2 => {
                if let Some(r) = raw.as_mut() {
                    match r.kind.as_str() {
                        "LAYER" | "INSERT" => {
                            r.block = Some(value.clone());
                        }
                        "BLOCK" => {
                            r.block = Some(value.clone());
                            current_block = Some(value.clone());
                        }
                        _ => {}
                    }
                }
            }
            8 => {
                if let Some(r) = raw.as_mut()
                    && !matches!(r.kind.as_str(), "LAYER" | "BLOCK")
                {
                    r.layer = value.clone();
                }
            }
            70 => {
                if section == "HEADER"
                    && hdr_var == "$INSUNITS"
                    && let Ok(c) = value.parse::<i32>()
                {
                    units = Unit::from_insunits(c).unwrap_or(units);
                }
                if let Some(r) = raw.as_mut()
                    && let Ok(n) = value.parse::<f64>()
                {
                    r.nums.insert(70, n);
                }
            }
            10 | 20 => {
                if let Some(r) = raw.as_mut() {
                    if r.kind == "LWPOLYLINE" {
                        if *code == 10 {
                            if let Ok(n) = value.parse::<f64>() {
                                r.verts.push((n, f64::NAN, None));
                            }
                        } else if let Some(last) = r.verts.last_mut()
                            && last.1.is_nan()
                            && let Ok(n) = value.parse::<f64>()
                        {
                            last.1 = n;
                        }
                    } else if let Ok(n) = value.parse::<f64>() {
                        r.nums.insert(*code, n);
                    }
                }
            }
            30 | 11 | 21 | 31 | 12 | 22 | 32 | 13 | 23 | 33 => {
                if let Some(r) = raw.as_mut()
                    && let Ok(n) = value.parse::<f64>()
                {
                    r.nums.insert(*code, n);
                }
            }
            40 | 41 | 42 | 43 | 44 | 50 | 51 | 52 => {
                if let Some(r) = raw.as_mut()
                    && let Ok(n) = value.parse::<f64>()
                {
                    if r.kind == "LWPOLYLINE" && *code == 42 {
                        if let Some(last) = r.verts.last_mut() {
                            last.2 = Some(n);
                        }
                    } else {
                        r.nums.insert(*code, n);
                    }
                }
            }
            // Text content (group 1) — store the raw string for TEXT/MTEXT.
            1 => {
                if let Some(r) = raw.as_mut() {
                    r.strs.insert(1, value.clone());
                }
            }
            _ => {}
        }
    }
    flush(&mut raw, &mut top, &mut blocks, &current_block);

    // Collect layer names.
    for r in top.iter().chain(blocks.values().flatten()) {
        if r.kind == "LAYER" {
            if let Some(name) = &r.block
                && !layers.contains(name)
            {
                layers.push(name.clone());
            }
        } else if !r.layer.is_empty() && !layers.contains(&r.layer) {
            layers.push(r.layer.clone());
        }
    }

    let mut primitives = Vec::new();
    // Curves are sampled to polylines within 0.01 mm of the true curve,
    // expressed in the file's own units.
    let curve_tol = if units == Unit::Inch {
        0.01 / 25.4
    } else {
        0.01
    };
    expand(
        top,
        &blocks,
        &mut primitives,
        0,
        &mut Vec::new(),
        curve_tol,
    )?;

    Ok(Dxf {
        units,
        layers,
        primitives,
    })
}

fn expand(
    entities: Vec<Raw>,
    blocks: &HashMap<String, Vec<Raw>>,
    out: &mut Vec<Primitive>,
    depth: usize,
    stack: &mut Vec<String>,
    curve_tol: f64,
) -> Result<()> {
    // First handle POLYLINE/VERTEX grouping: a POLYLINE is followed by VERTEX rows
    // until SEQEND. Reconstruct those as a single polyline primitive.
    let mut idx = 0;
    while idx < entities.len() {
        let ent = &entities[idx];
        match ent.kind.as_str() {
            "POLYLINE" => {
                let layer = ent.layer.clone();
                let mut pts: Vec<Point> = Vec::new();
                let mut j = idx + 1;
                while j < entities.len() && entities[j].kind == "VERTEX" {
                    let e = &entities[j];
                    if let (Some(x), Some(y)) = (e.n(10), e.n(20)) {
                        pts.push(Point::new(x, y));
                    }
                    j += 1;
                }
                if pts.len() < 2 {
                    return Err(DxfError::PolylineTooShort { layer });
                }
                out.push(Primitive::Polyline {
                    layer,
                    points: pts,
                    bulges: vec![None; 0],
                    closed: true,
                });
                idx = j;
                continue;
            }
            "VERTEX" | "SEQEND" => {
                idx += 1;
                continue;
            }
            "LINE" => {
                let layer = ent.layer.clone();
                let start = point2(ent, 10, 20, 30, &layer)?;
                let end = point2(ent, 11, 21, 31, &layer)?;
                out.push(Primitive::Line { layer, start, end });
            }
            "CIRCLE" => {
                let layer = ent.layer.clone();
                let center = point2(ent, 10, 20, 30, &layer)?;
                let radius = ent.n(40).ok_or(DxfError::Eof)?;
                if radius <= 0.0 {
                    return Err(DxfError::BadCircleRadius { layer });
                }
                out.push(Primitive::Circle {
                    layer,
                    center,
                    radius,
                });
            }
            "ARC" => {
                let layer = ent.layer.clone();
                let center = point2(ent, 10, 20, 30, &layer)?;
                let radius = ent.n(40).ok_or(DxfError::Eof)?;
                if radius <= 0.0 {
                    return Err(DxfError::BadArcRadius { layer });
                }
                let start_deg = ent.n(50).ok_or(DxfError::Eof)?;
                let end_deg = ent.n(51).ok_or(DxfError::Eof)?;
                out.push(Primitive::Arc {
                    layer,
                    center,
                    radius,
                    start_deg,
                    end_deg,
                });
            }
            "LWPOLYLINE" => {
                let layer = ent.layer.clone();
                if ent.verts.len() < 2 {
                    return Err(DxfError::PolylineTooShort { layer });
                }
                let points = ent
                    .verts
                    .iter()
                    .map(|(x, y, _)| Point::new(*x, if y.is_nan() { 0.0 } else { *y }))
                    .collect::<Vec<_>>();
                let bulges: Vec<Option<f64>> = ent.verts.iter().map(|(_, _, b)| *b).collect();
                let closed = matches!(ent.n(70), Some(f) if (f as i32 & 1) != 0);
                out.push(Primitive::Polyline {
                    layer,
                    points,
                    bulges,
                    closed,
                });
            }
            "POINT" => {
                let layer = ent.layer.clone();
                let pos = point2(ent, 10, 20, 30, &layer)?;
                out.push(Primitive::Point { layer, pos });
            }
            "TEXT" | "MTEXT" => {
                let layer = ent.layer.clone();
                if let (Some(x), Some(y)) = (ent.n(10), ent.n(20)) {
                    let content = ent.s(1).unwrap_or_default();
                    let height = ent.n_def(40, 1.0);
                    out.push(Primitive::Text {
                        layer,
                        pos: Point::new(x, y),
                        height,
                        content,
                    });
                }
            }
            "INSERT" => {
                let block = ent
                    .block
                    .clone()
                    .filter(|b| !b.is_empty())
                    .ok_or(DxfError::Eof)?;
                if depth >= INSERT_DEPTH_LIMIT {
                    return Err(DxfError::InsertRecursion { block });
                }
                let members = blocks.get(&block).ok_or_else(|| DxfError::MissingBlock {
                    block: block.clone(),
                })?;
                let pos = point2(ent, 10, 20, 30, &ent.layer)?;
                let sx = ent.n_def(41, 1.0);
                let sy = ent.n_def(42, 1.0);
                let rot = ent.n_def(51, 0.0);
                if sx == 0.0 || sy == 0.0 {
                    return Err(DxfError::BadArcRadius {
                        layer: ent.layer.clone(),
                    });
                }
                let r = rot.to_radians();
                let (cr, sr) = (r.cos(), r.sin());
                let map = move |p: Point| -> Point {
                    let x = p.x * sx;
                    let y = p.y * sy;
                    Point::new(cr * x - sr * y + pos.x, sr * x + cr * y + pos.y)
                };
                stack.push(block.clone());
                let mut member_prims: Vec<Primitive> = Vec::new();
                expand(
                    members.clone(),
                    blocks,
                    &mut member_prims,
                    depth + 1,
                    stack,
                    curve_tol,
                )?;
                for p in member_prims {
                    out.push(transform_primitive(p, &map));
                }
                stack.pop();
            }
            "SPLINE" => {
                match spline_polyline(ent, curve_tol) {
                    Some(polyline) => out.push(polyline),
                    None => {
                        return Err(DxfError::UnsupportedEntity {
                            kind: ent.kind.clone(),
                            layer: ent.layer.clone(),
                        });
                    }
                }
            }
            "ELLIPSE" => {
                match ellipse_polyline(ent, curve_tol) {
                    Some(polyline) => out.push(polyline),
                    None => {
                        return Err(DxfError::UnsupportedEntity {
                            kind: ent.kind.clone(),
                            layer: ent.layer.clone(),
                        });
                    }
                }
            }
            "BLOCK" | "ENDBLK" | "LAYER" => {}
            _ => {}
        }
        idx += 1;
    }
    Ok(())
}

/// Sample a curve into a polyline within `tol` of the true curve. The first
/// chunk's start is always emitted; interior chunk ends are emitted as the
/// next chunk's start. An open curve's final endpoint is appended; a closed
/// curve's final point (its start again) is not.
fn sample_curve<F: Fn(f64) -> Point>(f: &F, t0: f64, t1: f64, closed: bool, tol: f64) -> Vec<Point> {
    let mut pts = Vec::new();
    let chunks = 8;
    for c in 0..chunks {
        let a = t0 + (t1 - t0) * c as f64 / chunks as f64;
        let b = t0 + (t1 - t0) * (c + 1) as f64 / chunks as f64;
        sample_chunk(f, a, b, 0, tol, &mut pts);
    }
    if !closed {
        pts.push(f(t1));
    }
    pts
}

fn sample_chunk<F: Fn(f64) -> Point>(f: &F, a: f64, b: f64, depth: u32, tol: f64, out: &mut Vec<Point>) {
    let pa = f(a);
    let pb = f(b);
    if depth >= 24 || point_seg_dist(f((a + b) / 2.0), pa, pb) <= tol {
        out.push(pa);
        return;
    }
    let mid = (a + b) / 2.0;
    sample_chunk(f, a, mid, depth + 1, tol, out);
    sample_chunk(f, mid, b, depth + 1, tol, out);
}

fn point_seg_dist(p: Point, a: Point, b: Point) -> f64 {
    let abx = b.x - a.x;
    let aby = b.y - a.y;
    let len2 = abx * abx + aby * aby;
    if len2 <= 1e-18 {
        return p.minus(a).len();
    }
    let t = ((p.x - a.x) * abx + (p.y - a.y) * aby) / len2;
    let t = t.clamp(0.0, 1.0);
    Point::new(a.x + t * abx, a.y + t * aby)
        .minus(p)
        .len()
}

/// An ELLIPSE sampled into a polyline on its layer, closed when the ellipse
/// is whole. `None` when the entity lacks a usable major axis or ratio.
fn ellipse_polyline(ent: &Raw, tol: f64) -> Option<Primitive> {
    let center = point2(ent, 10, 20, 30, &ent.layer).ok()?;
    let axis = (ent.n(11), ent.n(21));
    let (ax, ay) = match axis {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => (x, y),
        _ => return None,
    };
    let a_len = ax.hypot(ay);
    if !a_len.is_finite() || a_len <= 0.0 {
        return None;
    }
    let ratio = ent.n_def(40, 1.0);
    if !ratio.is_finite() || ratio <= 0.0 || ratio > 1.0 {
        return None;
    }
    let start = ent.n_def(41, 0.0);
    let end = ent.n_def(42, std::f64::consts::TAU);
    let mut sweep = end - start;
    if sweep >= std::f64::consts::TAU - 1e-9 {
        sweep = std::f64::consts::TAU;
    } else if sweep <= 0.0 {
        sweep += std::f64::consts::TAU;
        if sweep > std::f64::consts::TAU - 1e-9 {
            sweep = std::f64::consts::TAU;
        }
    }
    let closed = sweep >= std::f64::consts::TAU - 1e-9;
    let u = Point::new(ax / a_len, ay / a_len);
    let v = Point::new(-u.y, u.x);
    let b_len = a_len * ratio;
    let f = |theta: f64| {
        Point::new(
            center.x + a_len * theta.cos() * u.x + b_len * theta.sin() * v.x,
            center.y + a_len * theta.cos() * u.y + b_len * theta.sin() * v.y,
        )
    };
    let points = if closed {
        sample_curve(&f, start, start + std::f64::consts::TAU, true, tol)
    } else {
        sample_curve(&f, start, start + sweep, false, tol)
    };
    if points.len() < 2 {
        return None;
    }
    let bulges = vec![None; points.len()];
    Some(Primitive::Polyline {
        layer: ent.layer.clone(),
        points,
        bulges,
        closed,
    })
}

/// A SPLINE sampled into a polyline on its layer, closed when the spline is
/// closed or periodic. `None` when the entity carries neither usable control
/// points nor fit points.
fn spline_polyline(ent: &Raw, tol: f64) -> Option<Primitive> {
    let closed = ent
        .n(70)
        .is_some_and(|f| f as i64 & 0b11 != 0);
    let control: Vec<Point> = ent
        .spline_control
        .iter()
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .map(|(x, y)| Point::new(*x, *y))
        .collect();
    if control.len() >= 2 {
        let degree = ent
            .n(71)
            .map(|d| d as i64)
            .unwrap_or(3)
            .clamp(1, control.len() as i64 - 1) as usize;
        if let Some(knots) = spline_knots(ent, degree, control.len()) {
            let t0 = knots[degree];
            let t1 = knots[knots.len() - degree - 1];
            if t1 > t0 {
                let weights = if ent.spline_weights.len() == control.len()
                    && ent
                        .spline_weights
                        .iter()
                        .all(|w| w.is_finite() && *w > 0.0)
                {
                    Some(ent.spline_weights.clone())
                } else {
                    None
                };
                let points = sample_curve(
                    &|t| {
                        nurbs_point(&control, weights.as_deref(), &knots, degree, t)
                            .unwrap_or(Point::new(0.0, 0.0))
                    },
                    t0,
                    t1,
                    closed,
                    tol,
                );
                if points.len() >= 2 {
                    let bulges = vec![None; points.len()];
                    return Some(Primitive::Polyline {
                        layer: ent.layer.clone(),
                        points,
                        bulges,
                        closed,
                    });
                }
            }
        }
    }
    // No usable control representation: a fit-point spline is drawn through
    // its fit points, which the file gives as the curve's own points.
    let fit: Vec<Point> = ent
        .spline_fit
        .iter()
        .filter(|(x, y)| x.is_finite() && y.is_finite())
        .map(|(x, y)| Point::new(*x, *y))
        .collect();
    if fit.len() >= 2 {
        return Some(Primitive::Polyline {
            layer: ent.layer.clone(),
            points: fit,
            bulges: vec![],
            closed,
        });
    }
    None
}

/// The knot vector to evaluate a control-point spline with: the file's when
/// it is complete, else a clamped uniform one. `None` when neither is usable.
fn spline_knots(ent: &Raw, degree: usize, control_len: usize) -> Option<Vec<f64>> {
    let required = control_len + degree + 1;
    if ent.spline_knots.len() >= required
        && ent
            .spline_knots
            .iter()
            .all(|k| k.is_finite())
        && ent.spline_knots[degree..].iter().any(|k| *k > ent.spline_knots[0])
    {
        return Some(ent.spline_knots[..required].to_vec());
    }
    if control_len < 2 || degree == 0 {
        return None;
    }
    // Clamped uniform: `degree + 1` copies of each end knot, evenly spaced
    // interior knots between them.
    let internal = control_len.saturating_sub(degree + 1);
    let mut knots = vec![0.0f64; degree + 1];
    for i in 1..=internal {
        knots.push(i as f64 / (internal + 1) as f64);
    }
    knots.extend(vec![1.0f64; degree + 1]);
    if knots.len() != required {
        return None;
    }
    Some(knots)
}

/// A point on a (possibly rational) B-spline curve, by Cox–de Boor recursion
/// over the weighted control points. `None` when the weights cancel out.
fn nurbs_point(
    control: &[Point],
    weights: Option<&[f64]>,
    knots: &[f64],
    degree: usize,
    t: f64,
) -> Option<Point> {
    if t <= knots[degree] {
        return Some(control[0]);
    }
    if t >= knots[knots.len() - degree - 1] {
        return Some(*control.last().unwrap());
    }
    let w = |i: usize| weights.map(|ws| ws[i]).unwrap_or(1.0);
    let mut num_x = 0.0;
    let mut num_y = 0.0;
    let mut den = 0.0;
    for i in 0..control.len() {
        let basis = bspline_basis(i, degree, t, knots);
        if basis == 0.0 {
            continue;
        }
        num_x += basis * w(i) * control[i].x;
        num_y += basis * w(i) * control[i].y;
        den += basis * w(i);
    }
    if den == 0.0 || !den.is_finite() {
        return None;
    }
    Some(Point::new(num_x / den, num_y / den))
}

fn bspline_basis(i: usize, degree: usize, t: f64, knots: &[f64]) -> f64 {
    if degree == 0 {
        return if t >= knots[i] && t < knots[i + 1] {
            1.0
        } else {
            0.0
        };
    }
    let mut v = 0.0;
    let d1 = knots[i + degree] - knots[i];
    if d1 > 0.0 {
        v += (t - knots[i]) / d1 * bspline_basis(i, degree - 1, t, knots);
    }
    let d2 = knots[i + degree + 1] - knots[i + 1];
    if d2 > 0.0 {
        v += (knots[i + degree + 1] - t) / d2 * bspline_basis(i + 1, degree - 1, t, knots);
    }
    v
}

fn point2(ent: &Raw, cx: i32, cy: i32, cz: i32, layer: &str) -> Result<Point> {
    let x = ent.n(cx).ok_or(DxfError::Eof)?;
    let y = ent.n(cy).ok_or(DxfError::Eof)?;
    let z = ent.n(cz).unwrap_or(0.0);
    let p = Point::new(x, y);
    if !p.is_finite() || !z.is_finite() {
        return Err(DxfError::NonFinite {
            layer: layer.into(),
        });
    }
    Ok(p)
}

fn transform_primitive(mut prim: Primitive, f: &impl Fn(Point) -> Point) -> Primitive {
    match &mut prim {
        Primitive::Line { start, end, .. } => {
            *start = f(*start);
            *end = f(*end);
        }
        Primitive::Circle { center, radius, .. } => {
            let c = f(*center);
            let p1 = f(Point::new(center.x + *radius, center.y));
            let r = (p1.x - c.x).hypot(p1.y - c.y);
            *center = c;
            *radius = if r > 0.0 { r } else { *radius };
        }
        Primitive::Arc {
            center,
            radius,
            start_deg,
            end_deg,
            ..
        } => {
            let c = f(*center);
            let p1 = f(Point::new(center.x + *radius, center.y));
            let r = (p1.x - c.x).hypot(p1.y - c.y);
            // Shift the angular range by the transform's rotation, read from the
            // image of the local x-axis.
            let o = f(Point::new(0.0, 0.0));
            let ex = f(Point::new(1.0, 0.0));
            let shift = (ex.x - o.x).atan2(ex.y - o.y) * 180.0 / std::f64::consts::PI;
            *center = c;
            *radius = if r > 0.0 { r } else { *radius };
            *start_deg += shift;
            *end_deg += shift;
        }
        Primitive::Polyline { points, .. } => {
            for p in points.iter_mut() {
                *p = f(*p);
            }
        }
        Primitive::Point { pos, .. } => *pos = f(*pos),
        Primitive::Text { pos, .. } => *pos = f(*pos),
    }
    prim
}

// ---------------------------------------------------------------------------
// DXF writer (R12-compatible; millimetres by default, $INSUNITS matches the unit).
// ---------------------------------------------------------------------------

/// Write primitives to a DXF string in millimetres. A leading stock rectangle,
/// if given, is emitted on `stock_layer`.
pub fn write(primitives: &[Primitive], stock: Option<(f64, f64)>, stock_layer: &str) -> String {
    write_units(primitives, stock, stock_layer, Unit::Mm)
}

/// As [`write`], but the geometry is emitted in `target`'s units: the coordinates,
/// radii and the stock rectangle are scaled from millimetres into the unit, and
/// the header's `$INSUNITS` matches, so a CAD program reads the file at the right
/// size. An unknown target reads as millimetres.
pub fn write_units(
    primitives: &[Primitive],
    stock: Option<(f64, f64)>,
    stock_layer: &str,
    target: Unit,
) -> String {
    // Millimetres in, target unit out: 1/25.4 for inches, 1 otherwise.
    let f = 1.0 / target.mm_per();
    let mut s = String::new();
    s.push_str("0\nSECTION\n2\nHEADER\n");
    s.push_str("9\n$ACADVER\n1\nAC1009\n");
    s.push_str("9\n$INSUNITS\n70\n");
    s.push_str(&target.insunits().to_string());
    s.push('\n');
    s.push_str("0\nENDSEC\n");
    let mut layers: Vec<String> = Vec::new();
    if stock.is_some() {
        layers.push(stock_layer.to_string());
    }
    for p in primitives {
        let l = p.layer();
        if !layers.contains(&l) {
            layers.push(l);
        }
    }
    s.push_str("0\nSECTION\n2\nTABLES\n");
    s.push_str("0\nTABLE\n2\nLAYER\n70\n");
    s.push_str(&layers.len().to_string());
    s.push('\n');
    for l in &layers {
        s.push_str("0\nLAYER\n2\n");
        s.push_str(l);
        s.push_str("\n70\n0\n62\n7\n6\nCONTINUOUS\n");
    }
    s.push_str("0\nENDTAB\n0\nENDSEC\n");
    s.push_str("0\nSECTION\n2\nENTITIES\n");
    if let Some((w, h)) = stock {
        let pts = [
            Point::new(0.0, 0.0),
            Point::new(w * f, 0.0),
            Point::new(w * f, h * f),
            Point::new(0.0, h * f),
        ];
        push_polyline(&mut s, stock_layer, &pts, &vec![None; pts.len()], true);
    }
    for p in primitives {
        if f == 1.0 {
            write_primitive(&mut s, p);
        } else {
            write_primitive(&mut s, &scale_primitive(p, f));
        }
    }
    s.push_str("0\nENDSEC\n0\nEOF\n");
    s
}

/// Rewrite a DXF document's geometry into `target`'s units: the primitives are
/// read as millimetres first (the file's own `$INSUNITS`, millimetres when it
/// declares none), then scaled into the target unit, and the writer emits the
/// matching `$INSUNITS` header. The input comes back unchanged when it already
/// is in `target`'s units.
pub fn convert_units(text: &str, target: Unit) -> Result<String> {
    let d = parse(text)?;
    let source = match d.units {
        Unit::Unknown => Unit::Mm,
        other => other,
    };
    if source == target {
        return Ok(text.to_string());
    }
    // to_mm reads the file as millimetres (its own $INSUNITS, millimetres when it
    // declares none); write_units scales the millimetres into the target unit and
    // declares the matching $INSUNITS.
    let mm = to_mm(&d, "unknown", "mm");
    Ok(write_units(&mm, None, "", target))
}

fn push_polyline(s: &mut String, layer: &str, pts: &[Point], bulges: &[Option<f64>], closed: bool) {
    s.push_str("0\nLWPOLYLINE\n8\n");
    s.push_str(layer);
    s.push_str("\n90\n");
    s.push_str(&pts.len().to_string());
    s.push('\n');
    s.push_str("70\n");
    s.push_str(&(if closed { 1 } else { 0 }).to_string());
    s.push('\n');
    for (i, p) in pts.iter().enumerate() {
        s.push_str("10\n");
        s.push_str(&fmt_num(p.x));
        s.push('\n');
        s.push_str("20\n");
        s.push_str(&fmt_num(p.y));
        s.push('\n');
        if let Some(b) = bulges.get(i).copied().flatten()
            && b.abs() > 1e-9
        {
            s.push_str("42\n");
            s.push_str(&fmt_num(b));
            s.push('\n');
        }
        s.push_str("43\n0.0\n");
    }
}

fn write_primitive(s: &mut String, p: &Primitive) {
    match p {
        Primitive::Line { layer, start, end } => {
            s.push_str("0\nLINE\n8\n");
            s.push_str(layer);
            s.push_str("\n10\n");
            s.push_str(&fmt_num(start.x));
            s.push_str("\n20\n");
            s.push_str(&fmt_num(start.y));
            s.push_str("\n30\n0.0\n11\n");
            s.push_str(&fmt_num(end.x));
            s.push_str("\n21\n");
            s.push_str(&fmt_num(end.y));
            s.push_str("\n31\n0.0\n");
        }
        Primitive::Circle {
            layer,
            center,
            radius,
        } => {
            s.push_str("0\nCIRCLE\n8\n");
            s.push_str(layer);
            s.push_str("\n10\n");
            s.push_str(&fmt_num(center.x));
            s.push_str("\n20\n");
            s.push_str(&fmt_num(center.y));
            s.push_str("\n30\n0.0\n40\n");
            s.push_str(&fmt_num(*radius));
            s.push('\n');
        }
        Primitive::Arc {
            layer,
            center,
            radius,
            start_deg,
            end_deg,
        } => {
            s.push_str("0\nARC\n8\n");
            s.push_str(layer);
            s.push_str("\n10\n");
            s.push_str(&fmt_num(center.x));
            s.push_str("\n20\n");
            s.push_str(&fmt_num(center.y));
            s.push_str("\n30\n0.0\n40\n");
            s.push_str(&fmt_num(*radius));
            s.push_str("\n50\n");
            s.push_str(&fmt_num(*start_deg));
            s.push_str("\n51\n");
            s.push_str(&fmt_num(*end_deg));
            s.push('\n');
        }
        Primitive::Polyline {
            layer,
            points,
            bulges,
            closed,
        } => push_polyline(s, layer, points, bulges, *closed),
        Primitive::Point { layer, pos } => {
            s.push_str("0\nPOINT\n8\n");
            s.push_str(layer);
            s.push_str("\n10\n");
            s.push_str(&fmt_num(pos.x));
            s.push_str("\n20\n");
            s.push_str(&fmt_num(pos.y));
            s.push_str("\n30\n0.0\n");
        }
        Primitive::Text {
            layer,
            pos,
            height,
            content,
        } => {
            s.push_str("0\nTEXT\n8\n");
            s.push_str(layer);
            s.push_str("\n10\n");
            s.push_str(&fmt_num(pos.x));
            s.push_str("\n20\n");
            s.push_str(&fmt_num(pos.y));
            s.push_str("\n30\n0.0\n40\n");
            s.push_str(&fmt_num(*height));
            s.push_str("\n1\n");
            s.push_str(content);
            s.push('\n');
        }
    }
}

fn fmt_num(v: f64) -> String {
    if v.is_finite() && v == v.round() && v.abs() < 1e15 {
        format!("{:.1}", v)
    } else {
        format!("{}", v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_line_and_circle() {
        let d = parse(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n30\n0.0\n11\n10.0\n21\n0.0\n31\n0.0\n\
             0\nCIRCLE\n8\ncut\n10\n5.0\n20\n5.0\n30\n0.0\n40\n2.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        assert_eq!(d.units, Unit::Mm);
        assert_eq!(d.primitives.len(), 2);
    }

    #[test]
    fn parse_inch_units() {
        let d = parse(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n10\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n30\n0.0\n11\n1.0\n21\n0.0\n31\n0.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        assert_eq!(d.units, Unit::Inch);
        assert!((Unit::Inch.to_mm(1.0) - 25.4).abs() < 1e-9);
    }

    #[test]
    fn to_mm_respects_insunits_when_override_unknown() {
        // A 1-inch line in an inch-declared file must become 25.4 mm when the
        // caller does not force a unit.
        let d = parse(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n10\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n30\n0.0\n11\n1.0\n21\n0.0\n31\n0.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        let mm = to_mm(&d, "unknown", "mm");
        match &mm[0] {
            Primitive::Line { end, .. } => assert!((end.x - 25.4).abs() < 1e-6),
            _ => panic!("expected line"),
        }
    }

    #[test]
    fn to_mm_explicit_override_wins_over_insunits() {
        // An mm-declared file, but the caller explicitly says the part is inches.
        let d = parse(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n30\n0.0\n11\n1.0\n21\n0.0\n31\n0.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        let mm = to_mm(&d, "in", "mm");
        match &mm[0] {
            Primitive::Line { end, .. } => assert!((end.x - 25.4).abs() < 1e-6),
            _ => panic!("expected line"),
        }
    }

    #[test]
    fn to_mm_default_applies_to_unitless_file() {
        // No $INSUNITS, no override, but the nest default is inches.
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n30\n0.0\n11\n1.0\n21\n0.0\n31\n0.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        assert_eq!(d.units, Unit::Unknown);
        let mm = to_mm(&d, "unknown", "in");
        match &mm[0] {
            Primitive::Line { end, .. } => assert!((end.x - 25.4).abs() < 1e-6),
            _ => panic!("expected line"),
        }
    }

    #[test]
    fn parse_lwpolyline_closed_with_bulge() {
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nLWPOLYLINE\n8\ncut\n90\n4\n70\n1\n\
             10\n0.0\n20\n0.0\n43\n0.0\n\
             10\n10.0\n20\n0.0\n42\n1.0\n43\n0.0\n\
             10\n10.0\n20\n10.0\n43\n0.0\n\
             10\n0.0\n20\n10.0\n43\n0.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        match &d.primitives[0] {
            Primitive::Polyline {
                points,
                bulges,
                closed,
                ..
            } => {
                assert!(*closed);
                assert_eq!(points.len(), 4);
                assert_eq!(bulges[1], Some(1.0));
            }
            _ => panic!("expected polyline"),
        }
    }

    #[test]
    fn write_roundtrip() {
        let src = parse(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nCIRCLE\n8\ncut\n10\n5.0\n20\n5.0\n30\n0.0\n40\n2.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        let out = write(&src.primitives, Some((50.0, 40.0)), "STOCK");
        let back = parse(&out).unwrap();
        assert_eq!(back.primitives.len(), 2); // stock + circle
        assert_eq!(back.units, Unit::Mm);
    }

    #[test]
    fn write_units_emits_inches_scaled_geometry() {
        // A 25.4 × 50.8 mm line and a 12.7 mm radius circle, written in inches.
        let src = parse(
            "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n11\n25.4\n21\n50.8\n\
             0\nCIRCLE\n8\ncut\n10\n25.4\n20\n25.4\n30\n0.0\n40\n12.7\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        let out = write_units(&src.primitives, Some((254.0, 127.0)), "STOCK", Unit::Inch);
        assert!(out.contains("$INSUNITS\n70\n1\n"), "header must declare inches");
        let back = parse(&out).unwrap();
        assert_eq!(back.units, Unit::Inch);
        // The stock rectangle comes first, then the line, then the circle.
        match &back.primitives[0] {
            Primitive::Polyline { points, .. } => {
                // 254 × 127 mm of stock is 10 × 5 in.
                let max_x = points.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
                let max_y = points.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
                assert!((max_x - 10.0).abs() < 1e-9, "stock x: {max_x}");
                assert!((max_y - 5.0).abs() < 1e-9, "stock y: {max_y}");
            }
            other => panic!("expected the stock polyline, got {other:?}"),
        }
        match &back.primitives[1] {
            Primitive::Line { start, end, .. } => {
                assert!((end.x - start.x - 1.0).abs() < 1e-9, "x: {}", end.x);
                assert!((end.y - start.y - 2.0).abs() < 1e-9, "y: {}", end.y);
            }
            other => panic!("expected line, got {other:?}"),
        }
        match &back.primitives[2] {
            Primitive::Circle { radius, .. } => {
                assert!((radius - 0.5).abs() < 1e-9, "r: {radius}");
            }
            other => panic!("expected circle, got {other:?}"),
        }
    }

    #[test]
    fn convert_units_mm_to_inches_and_back() {
        let mm_src = "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n11\n25.4\n21\n50.8\n\
             0\nENDSEC\n0\nEOF\n";
        let inch = convert_units(mm_src, Unit::Inch).unwrap();
        assert!(inch.contains("$INSUNITS\n70\n1\n"));
        let back = parse(&inch).unwrap();
        assert_eq!(back.units, Unit::Inch);
        match &back.primitives[0] {
            Primitive::Line { start, end, .. } => {
                assert!((end.x - start.x - 1.0).abs() < 1e-9);
                assert!((end.y - start.y - 2.0).abs() < 1e-9);
            }
            other => panic!("expected line, got {other:?}"),
        }
        // Back to millimetres: the original geometry.
        let mm = convert_units(&inch, Unit::Mm).unwrap();
        let back2 = parse(&mm).unwrap();
        assert_eq!(back2.units, Unit::Mm);
        match &back2.primitives[0] {
            Primitive::Line { start, end, .. } => {
                assert!((end.x - start.x - 25.4).abs() < 1e-9);
                assert!((end.y - start.y - 50.8).abs() < 1e-9);
            }
            other => panic!("expected line, got {other:?}"),
        }
    }

    #[test]
    fn convert_units_reads_an_inch_file_and_leaves_it_alone() {
        let inch_src = "0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n10\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n11\n1.0\n21\n2.0\n\
             0\nENDSEC\n0\nEOF\n";
        // Already inches: the file comes back unchanged.
        assert_eq!(convert_units(inch_src, Unit::Inch).unwrap(), inch_src);
        // An inch file exported as millimetres scales up by 25.4.
        let mm = convert_units(inch_src, Unit::Mm).unwrap();
        assert!(mm.contains("$INSUNITS\n70\n4\n"));
        let back = parse(&mm).unwrap();
        match &back.primitives[0] {
            Primitive::Line { start, end, .. } => {
                assert!((end.x - start.x - 25.4).abs() < 1e-9);
            }
            other => panic!("expected line, got {other:?}"),
        }
    }

    #[test]
    fn convert_units_rejects_unreadable_geometry() {
        // An unsupported entity cannot be rescaled: the caller keeps the stored file.
        let r = convert_units(
            "0\nSECTION\n2\nENTITIES\n0\nSPLINE\n8\ncut\n0\nENDSEC\n0\nEOF\n",
            Unit::Inch,
        );
        assert!(r.is_err());
    }

    #[test]
    fn reject_spline() {
        let r = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nSPLINE\n8\ncut\n\
             0\nENDSEC\n0\nEOF\n",
        );
        assert!(matches!(
            r,
            Err(DxfError::UnsupportedEntity { kind, .. }) if kind == "SPLINE"
        ));
    }

    #[test]
    fn ellipse_full_is_a_closed_polyline_on_its_layer() {
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nELLIPSE\n8\nTHROUGH\n10\n100.0\n20\n100.0\n30\n0.0\n11\n30.0\n21\n0.0\n31\n0.0\n40\n0.5\n41\n0.0\n42\n6.283185307179586\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        assert_eq!(d.primitives.len(), 1);
        match &d.primitives[0] {
            Primitive::Polyline {
                layer, points, closed, ..
            } => {
                assert_eq!(layer, "THROUGH");
                assert!(*closed);
                assert!(points.len() > 16, "sampled, not a stub: {}", points.len());
                let max_x = points.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
                let min_x = points.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
                let max_y = points.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
                let min_y = points.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
                assert!((max_x - 130.0).abs() < 1e-6, "max_x {max_x}");
                assert!((min_x - 70.0).abs() < 1e-6, "min_x {min_x}");
                assert!((max_y - 115.0).abs() < 1e-6, "max_y {max_y}");
                assert!((min_y - 85.0).abs() < 1e-6, "min_y {min_y}");
            }
            other => panic!("expected sampled ellipse polyline, got {other:?}"),
        }
    }

    #[test]
    fn ellipse_partial_is_an_open_polyline_with_exact_endpoints() {
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nELLIPSE\n8\ncut\n10\n100.0\n20\n100.0\n11\n30.0\n21\n0.0\n40\n0.5\n41\n0.0\n42\n1.5707963267948966\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        match &d.primitives[0] {
            Primitive::Polyline {
                points, closed, ..
            } => {
                assert!(!*closed);
                assert!(points.len() >= 2);
                assert!(
                    (points[0].x - 130.0).abs() < 1e-6 && (points[0].y - 100.0).abs() < 1e-6,
                    "start: {points:?}"
                );
                assert!(
                    (points[points.len() - 1].x - 100.0).abs() < 1e-6
                        && (points[points.len() - 1].y - 115.0).abs() < 1e-6,
                    "end: {points:?}"
                );
            }
            other => panic!("expected sampled ellipse polyline, got {other:?}"),
        }
    }

    #[test]
    fn ellipse_rotated_major_axis_starts_on_the_major_endpoint() {
        // Major axis vector (-20, -20): the curve starts at the centre plus it.
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nELLIPSE\n8\ncut\n10\n100.0\n20\n100.0\n11\n-20.0\n21\n-20.0\n40\n0.5\n41\n0.0\n42\n1.5707963267948966\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        match &d.primitives[0] {
            Primitive::Polyline { points, .. } => {
                assert!(points.len() >= 2);
                assert!(
                    (points[0].x - 80.0).abs() < 1e-6 && (points[0].y - 80.0).abs() < 1e-6,
                    "start must be the major-axis endpoint: {points:?}"
                );
            }
            other => panic!("expected sampled ellipse polyline, got {other:?}"),
        }
    }

    #[test]
    fn spline_with_control_points_is_sampled_not_the_control_polygon() {
        // Cubic Bezier through controls (0,0) (10,10) (20,10) (30,0): the
        // curve peaks at y = 7.5, well below the control polygon's 10.
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nSPLINE\n8\nOUTLINE\n70\n0\n71\n3\n73\n4\n40\n0.0\n40\n0.0\n40\n0.0\n40\n0.0\n40\n1.0\n40\n1.0\n40\n1.0\n40\n1.0\n\
             10\n0.0\n20\n0.0\n30\n0.0\n10\n10.0\n20\n10.0\n30\n0.0\n10\n20.0\n20\n10.0\n30\n0.0\n10\n30.0\n20\n0.0\n30\n0.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        match &d.primitives[0] {
            Primitive::Polyline {
                layer, points, closed, ..
            } => {
                assert_eq!(layer, "OUTLINE");
                assert!(!*closed);
                assert!(points.len() >= 2);
                assert!(
                    (points[0].x - 0.0).abs() < 1e-6 && (points[0].y - 0.0).abs() < 1e-6,
                    "start: {points:?}"
                );
                assert!(
                    (points[points.len() - 1].x - 30.0).abs() < 1e-6
                        && (points[points.len() - 1].y - 0.0).abs() < 1e-6,
                    "end: {points:?}"
                );
                let max_y = points.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
                assert!(max_y <= 7.5 + 1e-6, "sampled curve above the true peak: {max_y}");
                assert!(max_y > 6.0, "sampled curve must reach the peak: {max_y}");
            }
            other => panic!("expected sampled spline polyline, got {other:?}"),
        }
    }

    #[test]
    fn spline_outline_with_elliptical_cutout_assembles_as_a_part() {
        // A closed spline outline (square control loop) and a whole ellipse
        // cut-out: the sampled polylines must chain into one part with a hole.
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nSPLINE\n8\nOUTLINE\n70\n1\n71\n2\n\
             10\n0.0\n20\n0.0\n10\n100.0\n20\n0.0\n10\n100.0\n20\n100.0\n10\n0.0\n20\n100.0\n\
             0\nELLIPSE\n8\nTHROUGH\n10\n50.0\n20\n50.0\n11\n10.0\n21\n0.0\n40\n0.5\n41\n0.0\n42\n6.283185307179586\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        let mm = to_mm(&d, "unknown", "mm");
        let a = crate::part::assemble(
            &mm,
            &["OUTLINE".to_string(), "THROUGH".to_string()],
            &[],
            0.05,
            0.01,
        );
        let a = a.expect("spline outline + ellipse hole must assemble as one part with one hole");
        assert_eq!(a.parts.len(), 1);
        assert_eq!(a.parts[0].holes.len(), 1);
    }

    #[test]
    fn spline_fit_points_only_are_drawn_through_the_fit_points() {
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nSPLINE\n8\ncut\n74\n3\n\
             11\n0.0\n21\n0.0\n31\n0.0\n11\n10.0\n21\n10.0\n31\n0.0\n11\n20.0\n21\n0.0\n31\n0.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        match &d.primitives[0] {
            Primitive::Polyline { points, closed, .. } => {
                assert!(!*closed);
                assert_eq!(points.len(), 3);
                assert_eq!(points[1].x, 10.0);
                assert_eq!(points[1].y, 10.0);
            }
            other => panic!("expected fit-point polyline, got {other:?}"),
        }
    }

    #[test]
    fn spline_closed_flag_keeps_the_polyline_closed() {
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n\
             0\nSPLINE\n8\ncut\n70\n1\n71\n2\n\
             10\n0.0\n20\n0.0\n10\n10.0\n20\n0.0\n10\n10.0\n20\n10.0\n10\n0.0\n20\n10.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        match &d.primitives[0] {
            Primitive::Polyline { points, closed, .. } => {
                assert!(*closed);
                assert!(!points.is_empty());
                // No duplicate closing point: the last point is not the start.
                assert!(
                    points.last().map(|p| p.x) != Some(points[0].x)
                        || points.last().map(|p| p.y) != Some(points[0].y),
                    "closed polyline must not repeat its start"
                );
            }
            other => panic!("expected closed spline polyline, got {other:?}"),
        }
    }

    #[test]
    fn expand_insert_block() {
        let r = parse(
            "0\nSECTION\n2\nBLOCKS\n\
             0\nBLOCK\n2\nB1\n10\n0.0\n20\n0.0\n\
             0\nLINE\n8\ncut\n10\n0.0\n20\n0.0\n30\n0.0\n11\n5.0\n21\n0.0\n31\n0.0\n\
             0\nENDBLK\n0\nENDSEC\n\
             0\nSECTION\n2\nENTITIES\n\
             0\nINSERT\n2\nB1\n10\n10.0\n20\n20.0\n51\n0.0\n41\n1.0\n42\n1.0\n\
             0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        assert_eq!(r.primitives.len(), 1);
        match &r.primitives[0] {
            Primitive::Line { start, end, .. } => {
                assert!((start.x - 10.0).abs() < 1e-9);
                assert!((end.x - 15.0).abs() < 1e-9);
            }
            _ => panic!("expected line from block"),
        }
    }
}
