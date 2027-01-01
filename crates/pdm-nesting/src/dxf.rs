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

    fn layer_mut(&mut self) -> &mut String {
        match self {
            Self::Line { layer, .. }
            | Self::Circle { layer, .. }
            | Self::Arc { layer, .. }
            | Self::Polyline { layer, .. }
            | Self::Point { layer, .. }
            | Self::Text { layer, .. } => layer,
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
    #[error("block '{block}' is inserted with two different scales, so its arcs are no circles any more")]
    MixedScales { block: String },
    #[error(
        "block '{block}' is inserted on layer '{layer}' with {columns} columns and {rows} rows: insert each copy on its own"
    )]
    BlockArray {
        block: String,
        layer: String,
        columns: u32,
        rows: u32,
    },
    #[error("{}", extrusion_message(kind, layer, block.as_deref()))]
    UnsupportedExtrusion {
        kind: String,
        layer: String,
        block: Option<String>,
    },
}

fn extrusion_message(kind: &str, layer: &str, block: Option<&str>) -> String {
    let within = block.map_or(String::new(), |b| format!(" in block '{b}'"));
    format!(
        "{kind} on layer '{layer}'{within} has an extrusion that is not 0,0,1 or 0,0,-1, so it is not flat on the drawing"
    )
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
    // SPLINE control points in file order as (x, y); a point whose y has not
    // arrived carries NaN, and the spline is then refused at expansion.
    spline_control: Vec<(f64, f64)>,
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
            // SPLINE geometry: control points (10/20), knots (40), weights (41)
            // and degree (71). Fit points (11/21), tangents (12/13) and the
            // tolerance codes (42/43/44) carry nothing the sampler needs.
            10 | 11 | 12 | 13 | 20 | 21 | 22 | 23 | 30 | 31 | 32 | 33 | 40 | 41 | 42 | 43 | 44
            | 71 | 72 | 73 | 74
                if raw.as_ref().is_some_and(|r| r.kind == "SPLINE") =>
            {
                if let Some(r) = raw.as_mut()
                    && let Ok(n) = value.parse::<f64>()
                {
                    match *code {
                        10 => r.spline_control.push((n, f64::NAN)),
                        20 => {
                            if let Some(last) = r.spline_control.last_mut()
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
            // 230 is the extrusion direction's z: -1 mirrors an ELLIPSE's sweep.
            30 | 11 | 21 | 31 | 12 | 22 | 32 | 13 | 23 | 33 | 210 | 220 | 230 => {
                if let Some(r) = raw.as_mut()
                    && let Ok(n) = value.parse::<f64>()
                {
                    r.nums.insert(*code, n);
                }
            }
            // INSERT rows (71) and columns (70) above 1 are refused at expansion.
            71 => {
                if let Some(r) = raw.as_mut()
                    && r.kind == "INSERT"
                    && let Ok(n) = value.parse::<f64>()
                {
                    r.nums.insert(71, n);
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
                // Group 70 flags: 1 closed, 8 three-dimensional, 16 and 64 meshes.
                let flags = ent.n_def(70, 0.0) as i32;
                if flags & (16 | 64) != 0 {
                    return Err(DxfError::UnsupportedEntity {
                        kind: "POLYLINE".into(),
                        layer,
                    });
                }
                let mut pts: Vec<Point> = Vec::new();
                let mut bulges: Vec<Option<f64>> = Vec::new();
                let mut j = idx + 1;
                while j < entities.len() && entities[j].kind == "VERTEX" {
                    let e = &entities[j];
                    j += 1;
                    let (Some(x), Some(y)) = (e.n(10), e.n(20)) else {
                        // Refused, so that no vertex is left out without a sign.
                        return Err(DxfError::UnsupportedEntity {
                            kind: "VERTEX".into(),
                            layer,
                        });
                    };
                    // A control point of a fitted spline is no point of the curve.
                    if e.n_def(70, 0.0) as i32 & 16 != 0 {
                        continue;
                    }
                    pts.push(Point::new(x, y));
                    // A three-dimensional polyline has no bulges.
                    bulges.push(if flags & 8 != 0 { None } else { e.n(42) });
                }
                if pts.len() < 2 {
                    return Err(DxfError::PolylineTooShort { layer });
                }
                let closed = flags & 1 != 0;
                // The points of a three-dimensional polyline are in drawing coordinates, so an
                // extrusion does not move them.
                let flip = if flags & 8 != 0 {
                    1.0
                } else {
                    flat_sign(ent, "POLYLINE", stack.last().map(String::as_str))?
                };
                let prim = Primitive::Polyline {
                    layer,
                    points: pts,
                    bulges,
                    closed,
                };
                out.push(orient(prim, flip)?);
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
                let flip = flat_sign(ent, "CIRCLE", stack.last().map(String::as_str))?;
                let prim = Primitive::Circle {
                    layer,
                    center,
                    radius,
                };
                out.push(orient(prim, flip)?);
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
                let flip = flat_sign(ent, "ARC", stack.last().map(String::as_str))?;
                let prim = Primitive::Arc {
                    layer,
                    center,
                    radius,
                    start_deg,
                    end_deg,
                };
                out.push(orient(prim, flip)?);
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
                let flip = flat_sign(ent, "LWPOLYLINE", stack.last().map(String::as_str))?;
                let prim = Primitive::Polyline {
                    layer,
                    points,
                    bulges,
                    closed,
                };
                out.push(orient(prim, flip)?);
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
                // Rows and columns above 1 place more than one copy. Refused, never cut as one copy.
                let (columns, rows) = (ent.n_def(70, 1.0), ent.n_def(71, 1.0));
                if columns > 1.0 || rows > 1.0 {
                    return Err(DxfError::BlockArray {
                        block,
                        layer: ent.layer.clone(),
                        columns: columns as u32,
                        rows: rows as u32,
                    });
                }
                let outer = stack.last().cloned();
                // The INSERT's own extrusion mirrors the whole placed block in x.
                let flip = flat_sign(ent, "INSERT", outer.as_deref())?;
                let pos = point2(ent, 10, 20, 30, &ent.layer)?;
                let sx = ent.n_def(41, 1.0);
                let sy = ent.n_def(42, 1.0);
                // The turn is group 50. Group 51 is not a turn of an INSERT.
                if sx == 0.0 || sy == 0.0 {
                    return Err(DxfError::BadArcRadius {
                        layer: ent.layer.clone(),
                    });
                }
                // The block's base point is the BLOCK row's codes 10 and 20.
                let base = members
                    .iter()
                    .find(|m| m.kind == "BLOCK")
                    .map_or(Point::new(0.0, 0.0), |b| {
                        Point::new(b.n_def(10, 0.0), b.n_def(20, 0.0))
                    });
                let turn = ent.n_def(50, 0.0).to_radians();
                let mut pl = Placement {
                    cos: turn.cos(),
                    sin: turn.sin(),
                    sx,
                    sy,
                    base,
                    pos,
                };
                if flip < 0.0 {
                    pl = pl.then_mirror_x();
                }
                stack.push(block.clone());
                let mut member_prims: Vec<Primitive> = Vec::new();
                let expanded = expand(
                    members.clone(),
                    blocks,
                    &mut member_prims,
                    depth + 1,
                    stack,
                    curve_tol,
                );
                stack.pop();
                expanded?;
                for mut p in member_prims {
                    // An entity on layer 0 of a block takes the layer of the INSERT. In a block in
                    // a block, an inner INSERT on layer 0 hands on the layer of the outer one.
                    let layer = p.layer_mut();
                    if matches!(layer.as_str(), "0" | "") && !ent.layer.is_empty() {
                        layer.clone_from(&ent.layer);
                    }
                    out.push(place(p, &pl, &block)?);
                }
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
                // `ellipse_polyline` reads the sign of the extrusion. A tilted one is refused here.
                flat_sign(ent, "ELLIPSE", stack.last().map(String::as_str))?;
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

/// Sample a curve into a polyline within `tol` of the true curve. `breaks` are
/// the parameters where the curve's formula may change (a spline's knots), in
/// rising order from its start to its end; each stretch between two is sampled
/// on its own. A closed curve's last point is left out when it is its first
/// again.
fn sample_curve<F: Fn(f64) -> Option<Point>>(f: &F, breaks: &[f64], closed: bool, tol: f64) -> Option<Vec<Point>> {
    let mut pts = Vec::new();
    for w in breaks.windows(2) {
        for c in 0..4 {
            let at = |i: i32| w[0] + (w[1] - w[0]) * f64::from(i) / 4.0;
            sample_chunk(f, at(c), at(c + 1), 0, tol, &mut pts)?;
        }
    }
    let end = f(*breaks.last()?)?;
    let start = *pts.first()?;
    if !closed || end.minus(start).len() > tol {
        pts.push(end);
    }
    Some(pts)
}

fn sample_chunk<F: Fn(f64) -> Option<Point>>(f: &F, a: f64, b: f64, depth: u32, tol: f64, out: &mut Vec<Point>) -> Option<()> {
    let pa = f(a)?;
    let pb = f(b)?;
    // Three points inside the stretch, not only its middle: an S-shaped stretch
    // crosses its own chord in the middle.
    let mut flat = true;
    for i in 1..4 {
        let p = f(a + (b - a) * f64::from(i) / 4.0)?;
        flat &= point_seg_dist(p, pa, pb) <= tol / 2.0;
    }
    if depth >= 16 || flat {
        out.push(pa);
        return Some(());
    }
    let mid = (a + b) / 2.0;
    sample_chunk(f, a, mid, depth + 1, tol, out)?;
    sample_chunk(f, mid, b, depth + 1, tol, out)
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
    Point::new(a.x + t * abx, a.y + t * aby).minus(p).len()
}

/// An ELLIPSE sampled into a polyline on its layer, closed when the ellipse
/// is whole. `None` when the entity lacks a usable major axis or ratio.
fn ellipse_polyline(ent: &Raw, tol: f64) -> Option<Primitive> {
    let center = point2(ent, 10, 20, 30, &ent.layer).ok()?;
    let (ax, ay) = (ent.n(11)?, ent.n(21)?);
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
    if !start.is_finite() || !end.is_finite() {
        return None;
    }
    let mut sweep = end - start;
    if sweep <= 0.0 {
        sweep += std::f64::consts::TAU;
    }
    let closed = sweep >= std::f64::consts::TAU - 1e-9;
    if closed {
        sweep = std::f64::consts::TAU;
    }
    let u = Point::new(ax / a_len, ay / a_len);
    // The minor axis is the extrusion direction crossed with the major axis: an
    // entity drawn from below (extrusion -Z) sweeps the other way.
    let side = if ent.n_def(230, 1.0) < 0.0 { -1.0 } else { 1.0 };
    let v = Point::new(-u.y * side, u.x * side);
    let b_len = a_len * ratio;
    let f = |theta: f64| {
        Some(Point::new(
            center.x + a_len * theta.cos() * u.x + b_len * theta.sin() * v.x,
            center.y + a_len * theta.cos() * u.y + b_len * theta.sin() * v.y,
        ))
    };
    let breaks: Vec<f64> = (0..=4).map(|i| start + sweep * f64::from(i) / 4.0).collect();
    let points = sample_curve(&f, &breaks, closed, tol)?;
    let bulges = vec![None; points.len()];
    Some(Primitive::Polyline {
        layer: ent.layer.clone(),
        points,
        bulges,
        closed,
    })
}

/// A SPLINE sampled into a polyline on its layer, closed when the spline is
/// flagged closed or periodic, or ends where it starts. `None` when the entity
/// doesn't give the whole curve: one with fit points only (each program draws
/// its own curve through them), or with a degree, knots or weights that don't
/// match its control points. Such a spline is refused, never cut as a guess.
fn spline_polyline(ent: &Raw, tol: f64) -> Option<Primitive> {
    let control: Vec<Point> = ent.spline_control.iter().map(|(x, y)| Point::new(*x, *y)).collect();
    if control.len() < 2 || control.iter().any(|p| !p.is_finite()) {
        return None;
    }
    let degree = ent.n_def(71, 3.0);
    if degree.fract() != 0.0 || !(1.0..=15.0).contains(&degree) || degree as usize >= control.len() {
        return None;
    }
    let degree = degree as usize;
    let weights = &ent.spline_weights;
    if !weights.is_empty() && (weights.len() != control.len() || weights.iter().any(|w| !w.is_finite() || *w <= 0.0)) {
        return None;
    }
    let knots = spline_knots(&ent.spline_knots, degree, control.len())?;
    // The knots that bound the curve and its spans, each once.
    let mut breaks: Vec<f64> = knots[degree..=control.len()].to_vec();
    breaks.dedup();
    if breaks.len() < 2 {
        return None;
    }
    let f = |t: f64| nurbs_point(&control, weights, &knots, degree, t);
    let flagged = ent.n(70).is_some_and(|f| f as i64 & 0b11 != 0);
    let closed = flagged || f(breaks[0])?.minus(f(*breaks.last()?)?).len() <= 1e-9;
    let points = sample_curve(&f, &breaks, closed, tol)?;
    let bulges = vec![None; points.len()];
    Some(Primitive::Polyline {
        layer: ent.layer.clone(),
        points,
        bulges,
        closed,
    })
}

/// The knot vector to evaluate a spline with: the file's, or a clamped uniform
/// one when the file gives none. `None` when the file's doesn't fit the spline.
fn spline_knots(file: &[f64], degree: usize, control_len: usize) -> Option<Vec<f64>> {
    let required = control_len + degree + 1;
    if !file.is_empty() {
        let usable = file.len() == required && file.iter().all(|k| k.is_finite()) && file.windows(2).all(|w| w[0] <= w[1]);
        return usable.then(|| file.to_vec());
    }
    // Clamped uniform: `degree + 1` copies of each end knot, evenly spaced
    // interior knots between them.
    let internal = control_len - degree - 1;
    let mut knots = vec![0.0f64; degree + 1];
    knots.extend((1..=internal).map(|i| i as f64 / (internal + 1) as f64));
    knots.extend(vec![1.0f64; degree + 1]);
    Some(knots)
}

/// The point at `t` of a (possibly rational) B-spline, by de Boor's algorithm.
/// Works for clamped and unclamped (periodic) knots alike. `weights` is empty
/// for a spline that isn't rational.
fn nurbs_point(control: &[Point], weights: &[f64], knots: &[f64], degree: usize, t: f64) -> Option<Point> {
    // The span `t` falls in; the curve's end belongs to its last real span.
    let mut span = (degree..control.len()).rev().find(|i| knots[*i] <= t && knots[*i] < knots[*i + 1]);
    if span.is_none() {
        span = (degree..control.len()).find(|i| knots[*i] < knots[*i + 1]);
    }
    let k = span?;
    let mut d: Vec<[f64; 3]> = (0..=degree)
        .map(|j| {
            let i = k - degree + j;
            let w = weights.get(i).copied().unwrap_or(1.0);
            [control[i].x * w, control[i].y * w, w]
        })
        .collect();
    for r in 1..=degree {
        for j in (r..=degree).rev() {
            let i = k - degree + j;
            let a = (t - knots[i]) / (knots[i + degree + 1 - r] - knots[i]);
            for c in 0..3 {
                d[j][c] = (1.0 - a) * d[j - 1][c] + a * d[j][c];
            }
        }
    }
    let [x, y, w] = d[degree];
    let p = Point::new(x / w, y / w);
    p.is_finite().then_some(p)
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

/// A block placement: p' = R * S * (p - base) + pos, with R a turn and S the signed
/// scales. A mirror is one negative scale. Both negative is a half turn.
#[derive(Debug, Clone, Copy)]
struct Placement {
    cos: f64,
    sin: f64,
    sx: f64,
    sy: f64,
    base: Point,
    pos: Point,
}

impl Placement {
    fn mirror_x() -> Self {
        Self {
            cos: 1.0,
            sin: 0.0,
            sx: -1.0,
            sy: 1.0,
            base: Point::new(0.0, 0.0),
            pos: Point::new(0.0, 0.0),
        }
    }

    fn map(&self, p: Point) -> Point {
        let x = (p.x - self.base.x) * self.sx;
        let y = (p.y - self.base.y) * self.sy;
        Point::new(
            self.cos * x - self.sin * y + self.pos.x,
            self.sin * x + self.cos * y + self.pos.y,
        )
    }

    /// The same placement with its result mirrored in x (F * P, F = x mirror).
    fn then_mirror_x(self) -> Self {
        Self {
            cos: self.cos,
            sin: -self.sin,
            sx: -self.sx,
            sy: self.sy,
            base: self.base,
            pos: Point::new(-self.pos.x, self.pos.y),
        }
    }

    /// Both scales have the same size, so a circle stays a circle.
    fn is_uniform(&self) -> bool {
        let k = self.sx.abs();
        (self.sy.abs() - k).abs() <= 1e-9 * k
    }

    /// One negative scale: the placement reverses the sense of the arcs.
    fn mirrored(&self) -> bool {
        self.sx * self.sy < 0.0
    }
}

/// The sign of the extrusion's z of a flat entity. The extrusion must be 0,0,1 or
/// 0,0,-1, so the entity lies flat on the drawing. Codes 210 and 220 are 0 when
/// missing, and 230 is 1 when missing.
fn flat_sign(ent: &Raw, kind: &str, block: Option<&str>) -> Result<f64> {
    let (ex, ey, ez) = (ent.n_def(210, 0.0), ent.n_def(220, 0.0), ent.n_def(230, 1.0));
    if ex.abs() > 1e-9 || ey.abs() > 1e-9 || (ez.abs() - 1.0).abs() > 1e-9 {
        return Err(DxfError::UnsupportedExtrusion {
            kind: kind.into(),
            layer: ent.layer.clone(),
            block: block.map(str::to_string),
        });
    }
    Ok(ez.signum())
}

/// An entity drawn from below (extrusion -Z) is mirrored in x on the drawing.
fn orient(prim: Primitive, flip: f64) -> Result<Primitive> {
    if flip < 0.0 {
        // A mirror of a uniform placement cannot refuse, so the block name is not read.
        place(prim, &Placement::mirror_x(), "")
    } else {
        Ok(prim)
    }
}

/// Place a primitive with `pl`. `block` names the block for the refusal of two
/// scales on an arc, a circle or a polyline with a bulge.
fn place(prim: Primitive, pl: &Placement, block: &str) -> Result<Primitive> {
    let refuse = || DxfError::MixedScales {
        block: block.to_string(),
    };
    let k = pl.sx.abs();
    Ok(match prim {
        Primitive::Line { layer, start, end } => Primitive::Line {
            layer,
            start: pl.map(start),
            end: pl.map(end),
        },
        Primitive::Point { layer, pos } => Primitive::Point {
            layer,
            pos: pl.map(pos),
        },
        Primitive::Text {
            layer,
            pos,
            height,
            content,
        } => Primitive::Text {
            layer,
            pos: pl.map(pos),
            height,
            content,
        },
        Primitive::Circle {
            layer,
            center,
            radius,
        } => {
            if !pl.is_uniform() {
                return Err(refuse());
            }
            Primitive::Circle {
                layer,
                center: pl.map(center),
                radius: radius * k,
            }
        }
        Primitive::Arc {
            layer,
            center,
            radius,
            start_deg,
            end_deg,
        } => {
            if !pl.is_uniform() {
                return Err(refuse());
            }
            // The image of the unit vector at angle a is at phi + a (turned), or at
            // phi - a when mirrored. A mirrored arc runs from phi - end to phi - start
            // counter-clockwise. The sweep stays end - start.
            let phi = pl.sin.atan2(pl.cos) + if pl.sx < 0.0 { std::f64::consts::PI } else { 0.0 };
            let start = if pl.mirrored() {
                phi - end_deg.to_radians()
            } else {
                phi + start_deg.to_radians()
            };
            let new_start = start.to_degrees().rem_euclid(360.0);
            // The sweep is in (0, 360], so the end never lies below the start.
            let sweep = (end_deg - start_deg).rem_euclid(360.0);
            let sweep = if sweep <= 1e-9 { 360.0 } else { sweep };
            Primitive::Arc {
                layer,
                center: pl.map(center),
                radius: radius * k,
                start_deg: new_start,
                end_deg: new_start + sweep,
            }
        }
        Primitive::Polyline {
            layer,
            points,
            bulges,
            closed,
        } => {
            let has_bulge = bulges.iter().any(|b| b.is_some_and(|v| v != 0.0));
            if has_bulge && !pl.is_uniform() {
                return Err(refuse());
            }
            // A bulge is the tangent of a quarter of the sweep. A mirror reverses the sweep.
            let bulges = if pl.mirrored() {
                bulges.into_iter().map(|b| b.map(|v| -v)).collect()
            } else {
                bulges
            };
            Primitive::Polyline {
                layer,
                points: points.into_iter().map(|p| pl.map(p)).collect(),
                bulges,
                closed,
            }
        }
    })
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

    /// The points of the one spline in a file with these codes after its layer.
    fn spline(codes: &str) -> Result<(Vec<Point>, bool)> {
        let d = parse(&format!("0\nSECTION\n2\nENTITIES\n0\nSPLINE\n8\nOUTLINE\n{codes}0\nENDSEC\n0\nEOF\n"))?;
        match &d.primitives[0] {
            Primitive::Polyline { points, closed, .. } => Ok((points.clone(), *closed)),
            other => panic!("expected a sampled spline, got {other:?}"),
        }
    }

    fn codes(code: i32, values: &[f64]) -> String {
        values.iter().map(|v| format!("{code}\n{v}\n")).collect()
    }

    fn controls(pts: &[(f64, f64)]) -> String {
        pts.iter().map(|(x, y)| format!("10\n{x}\n20\n{y}\n")).collect()
    }

    /// The largest distance of a sampled segment's points to `true_dist`'s curve.
    fn worst(points: &[Point], closed: bool, true_dist: impl Fn(Point) -> f64) -> f64 {
        let n = points.len();
        let segments = if closed { n } else { n - 1 };
        let mut worst: f64 = 0.0;
        for i in 0..segments {
            let (a, b) = (points[i], points[(i + 1) % n]);
            for s in 0..=8 {
                let t = f64::from(s) / 8.0;
                worst = worst.max(true_dist(Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)));
            }
        }
        worst
    }

    #[test]
    fn a_rational_spline_keeps_the_true_circle_within_the_tolerance() {
        // A whole circle of radius 50 as the usual nine-point rational quadratic.
        let h = std::f64::consts::FRAC_1_SQRT_2;
        let (points, closed) = spline(&format!(
            "70\n1\n71\n2\n{}{}{}",
            codes(40, &[0.0, 0.0, 0.0, 1.0, 1.0, 2.0, 2.0, 3.0, 3.0, 4.0, 4.0, 4.0]),
            codes(41, &[1.0, h, 1.0, h, 1.0, h, 1.0, h, 1.0]),
            controls(&[(50.0, 0.0), (50.0, 50.0), (0.0, 50.0), (-50.0, 50.0), (-50.0, 0.0), (-50.0, -50.0), (0.0, -50.0), (50.0, -50.0), (50.0, 0.0)]),
        ))
        .unwrap();
        assert!(closed);
        let off = worst(&points, closed, |p| (p.x.hypot(p.y) - 50.0).abs());
        assert!(off <= 0.01, "{off} mm off the circle");
        assert!(points.len() < 400, "{} points", points.len());
    }

    #[test]
    fn an_s_shaped_span_is_not_flattened_to_its_chord() {
        // One cubic span symmetric about its middle, which lies on the chord.
        let (points, _) = spline(&format!(
            "71\n3\n{}{}",
            codes(40, &[0.0, 0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0]),
            controls(&[(0.0, 0.0), (10.0, 40.0), (20.0, -40.0), (30.0, 0.0)]),
        ))
        .unwrap();
        // x = 30 t, so the true y follows from x.
        let off = worst(&points, false, |p| {
            let t = p.x / 30.0;
            (p.y - (120.0 * t * (1.0 - t) * (1.0 - t) - 120.0 * t * t * (1.0 - t))).abs()
        });
        assert!(off <= 0.05, "{off} mm off in y");
        // Many wiggles: each knot span is sampled on its own.
        let wave: Vec<(f64, f64)> = (0..40).map(|i| (f64::from(i) * 5.0, if i % 2 == 0 { 0.0 } else { 10.0 })).collect();
        let (points, _) = spline(&format!("71\n2\n{}", controls(&wave))).unwrap();
        assert!(points.len() > 38 * 4, "{} points", points.len());
    }

    #[test]
    fn a_periodic_spline_with_unclamped_knots_starts_on_its_curve() {
        // A uniform closed cubic: four controls wrapped by three. It never
        // touches its control points, the first one included.
        let c = [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0), (0.0, 0.0), (100.0, 0.0), (100.0, 100.0)];
        let knots: Vec<f64> = (0..11).map(f64::from).collect();
        let (points, closed) = spline(&format!("70\n3\n71\n3\n{}{}", codes(40, &knots), controls(&c))).unwrap();
        assert!(closed);
        // At its first knot: (P0 + 4 P1 + P2) / 6.
        assert!(points[0].minus(Point::new(500.0 / 6.0, 100.0 / 6.0)).len() < 1e-9, "{:?}", points[0]);
        assert!(points.iter().all(|p| p.x > 4.0 && p.x < 96.0 && p.y > 4.0 && p.y < 96.0), "off the curve");
    }

    #[test]
    fn a_spline_that_ends_at_its_start_is_closed_without_the_flag() {
        let (points, closed) = spline(&format!(
            "70\n0\n71\n2\n{}",
            controls(&[(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 0.0)])
        ))
        .unwrap();
        assert!(closed);
        assert!(points.last().unwrap().minus(points[0]).len() > 1e-6);
    }

    #[test]
    fn a_spline_that_does_not_give_its_curve_is_refused() {
        let square = controls(&[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)]);
        for (why, entity) in [
            ("fit points only", "74\n3\n11\n0.0\n21\n0.0\n11\n10.0\n21\n10.0\n11\n20.0\n21\n0.0\n".to_string()),
            ("too few knots", format!("71\n3\n{}{square}", codes(40, &[0.0, 0.0, 1.0, 1.0]))),
            ("falling knots", format!("71\n2\n{}{square}", codes(40, &[0.0, 0.0, 0.0, 2.0, 1.0, 1.0, 1.0]))),
            ("too few weights", format!("71\n3\n{}{square}", codes(41, &[1.0, 2.0]))),
            ("too few control points", format!("71\n5\n{square}")),
        ] {
            assert!(matches!(spline(&entity), Err(DxfError::UnsupportedEntity { .. })), "{why}");
        }
    }

    #[test]
    fn an_ellipse_arc_drawn_from_below_sweeps_the_other_way() {
        let d = parse(
            "0\nSECTION\n2\nENTITIES\n0\nELLIPSE\n8\ncut\n10\n100.0\n20\n100.0\n11\n30.0\n21\n0.0\n210\n0.0\n220\n0.0\n230\n-1.0\n40\n0.5\n41\n0.0\n42\n1.5707963267948966\n0\nENDSEC\n0\nEOF\n",
        )
        .unwrap();
        let Primitive::Polyline { points, .. } = &d.primitives[0] else { panic!("{:?}", d.primitives) };
        assert!(points.last().unwrap().minus(Point::new(100.0, 85.0)).len() < 1e-6, "{points:?}");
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
             0\nINSERT\n2\nB1\n10\n10.0\n20\n20.0\n50\n0.0\n41\n1.0\n42\n1.0\n\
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
