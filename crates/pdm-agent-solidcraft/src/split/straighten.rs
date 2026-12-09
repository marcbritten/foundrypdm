//! Straighten a flat pattern: turn it so that the smallest rectangle around its outline lies along
//! X, with its longer side along X, and move it so that its box starts at 0,0.
//! Ported from FoundryPDM `pdm-nesting` (MIT, see `LICENSE-FoundryPDM`).
//!
//! `sheet.export_dxf` writes a flat where the panel sits in the model, turned with it: a panel
//! turned 30° comes out turned 30°. Straightening makes the same part come out the same way, so
//! that [`super::part_key`] can compare flats and the nest starts from an upright part.

use std::cmp::Ordering;

use super::dxf::{self, DxfError, Primitive};
use super::geom::Point;

/// The outline's layer: the points of its primitives decide the turn and the box. A flat without
/// it uses every primitive except text.
pub const OUTLINE_LAYER: &str = "OUTLINE";

/// The largest angle, in degrees, between two sampled points on a curve.
const SAMPLE_STEP_DEG: f64 = 5.0;

/// The turn, in degrees counter-clockwise and in `[0, 180)`, that lays the smallest-area
/// rectangle around `points` along X with its longer side along X.
///
/// Uses the convex hull (rotating calipers over the hull's edge directions). When two
/// rectangles have the same area (within 1e-9 of the larger), the smaller turn wins; a square
/// gives a turn in `[0, 90)`. Fewer than two distinct points give 0.
pub fn straighten_angle(points: &[Point]) -> f64 {
    let hull = convex_hull(points.iter().copied().filter(|p| p.is_finite()).collect());
    if hull.len() < 2 {
        return 0.0;
    }
    let edges: Vec<(Point, Point)> = if hull.len() == 2 {
        vec![(hull[0], hull[1])]
    } else {
        hull.iter()
            .copied()
            .zip(hull.iter().copied().cycle().skip(1))
            .collect()
    };

    let mut best: Option<(f64, f64)> = None; // (area, turn in degrees)
    for (a, b) in edges {
        let phi = (b.y - a.y).atan2(b.x - a.x);
        let (sin, cos) = (-phi).sin_cos();
        let mut bounds = Bounds::empty();
        for p in &hull {
            bounds.add(rotate(*p, sin, cos));
        }
        let mut turn = (-phi).to_degrees();
        if bounds.height() > bounds.width() {
            turn += 90.0;
        }
        let turn = normalise_turn(turn);
        let area = bounds.width() * bounds.height();
        best = match best {
            Some(current) if !better(area, turn, current) => Some(current),
            _ => Some((area, turn)),
        };
    }
    best.map_or(0.0, |(_, turn)| turn)
}

/// Straighten primitives: turn every one by [`straighten_angle`] of the outline's points about
/// 0,0, then move all of them so that the outline's box starts at 0,0.
///
/// - The turn's points: line ends, polyline vertices, and points along every arc, circle and
///   polyline bulge, at most 5° apart.
/// - The box is exact: an arc or circle counts by its real extent (its ends, and the points at
///   0°, 90°, 180° and 270° that lie within its sweep), not by sampled points.
/// - A turned arc keeps its centre, radius and sweep: its angles move by the turn, normalised to
///   `[0, 360)`. Polyline bulges stay as they are. Text and points move with the rest.
/// - Layers, primitive order and primitive kinds stay as they are.
pub fn straighten(prims: &[Primitive]) -> Vec<Primitive> {
    let has_outline = prims.iter().any(|p| p.layer() == OUTLINE_LAYER);
    let in_frame = |p: &Primitive| {
        if has_outline {
            p.layer() == OUTLINE_LAYER
        } else {
            !matches!(p, Primitive::Text { .. })
        }
    };

    let mut samples = Vec::new();
    for p in prims.iter().filter(|p| in_frame(p)) {
        sample_into(p, &mut samples);
    }
    let turn_deg = straighten_angle(&samples);

    let turned: Vec<Primitive> = prims.iter().map(|p| turn(p, turn_deg)).collect();
    let mut bounds = Bounds::empty();
    for p in turned.iter().filter(|p| in_frame(p)) {
        add_extent(p, &mut bounds);
    }
    let (dx, dy) = if bounds.is_empty() {
        (0.0, 0.0)
    } else {
        (-bounds.min_x, -bounds.min_y)
    };
    turned
        .iter()
        .map(|p| map_points(p, |q| Point::new(q.x + dx, q.y + dy)))
        .collect()
}

/// The width and height, in mm, of the exact box around the outline (every primitive except text
/// when there is no `OUTLINE` layer). `None` when there is nothing to measure.
pub fn outline_size(prims: &[Primitive]) -> Option<(f64, f64)> {
    let has_outline = prims.iter().any(|p| p.layer() == OUTLINE_LAYER);
    let in_frame = |p: &Primitive| {
        if has_outline {
            p.layer() == OUTLINE_LAYER
        } else {
            !matches!(p, Primitive::Text { .. })
        }
    };
    let mut bounds = Bounds::empty();
    for p in prims.iter().filter(|p| in_frame(p)) {
        add_extent(p, &mut bounds);
    }
    if bounds.is_empty() {
        None
    } else {
        Some((bounds.width(), bounds.height()))
    }
}

/// Parse a flat-pattern DXF, straighten it and write it again (`dxf::write`, no stock).
pub fn straighten_dxf(text: &str) -> Result<String, DxfError> {
    let parsed = dxf::parse(text)?;
    Ok(dxf::write(&straighten(&parsed.primitives), None, "STOCK"))
}

/// Andrew's monotone chain. Returns the hull in counter-clockwise order without repeated
/// endpoints; fewer than three non-collinear points give the distinct points in sorted order.
fn convex_hull(mut pts: Vec<Point>) -> Vec<Point> {
    pts.sort_by(|a, b| {
        a.x.partial_cmp(&b.x)
            .unwrap_or(Ordering::Equal)
            .then(a.y.partial_cmp(&b.y).unwrap_or(Ordering::Equal))
    });
    pts.dedup();
    if pts.len() < 3 {
        return pts;
    }
    fn cross(o: Point, a: Point, b: Point) -> f64 {
        (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
    }
    let mut lower: Vec<Point> = Vec::new();
    for &p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<Point> = Vec::new();
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

/// Whether a candidate `(area, turn)` beats the current best. Areas within 1e-9 of the larger
/// are equal, and then the smaller turn wins.
fn better(area: f64, turn: f64, current: (f64, f64)) -> bool {
    let (best_area, best_turn) = current;
    if (area - best_area).abs() <= 1e-9 * area.max(best_area) {
        turn < best_turn
    } else {
        area < best_area
    }
}

/// A turn in degrees, in `[0, 180)`.
fn normalise_turn(deg: f64) -> f64 {
    let t = deg.rem_euclid(180.0);
    if t >= 180.0 { 0.0 } else { t }
}

/// Rotate a point counter-clockwise about 0,0 by the angle whose sine and cosine are given.
fn rotate(p: Point, sin: f64, cos: f64) -> Point {
    Point::new(p.x * cos - p.y * sin, p.x * sin + p.y * cos)
}

/// The point at `deg` on the circle of `radius` about `center`.
fn on_circle(center: Point, radius: f64, deg: f64) -> Point {
    let (sin, cos) = deg.to_radians().sin_cos();
    Point::new(center.x + radius * cos, center.y + radius * sin)
}

/// The counter-clockwise sweep in degrees from `start` to `end`, in `[0, 360)`.
fn sweep(start: f64, end: f64) -> f64 {
    (end - start).rem_euclid(360.0)
}

/// An arc, counter-clockwise from `start_deg` through `sweep_deg`, made by a polyline bulge.
struct BulgeArc {
    center: Point,
    radius: f64,
    start_deg: f64,
    sweep_deg: f64,
}

/// The arc from `a` to `b` with the given bulge (tan of a quarter of the sweep; negative is
/// clockwise). `None` for a straight edge.
fn bulge_arc(a: Point, b: Point, bulge: f64) -> Option<BulgeArc> {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let chord = dx.hypot(dy);
    if bulge.abs() < 1e-12 || chord < 1e-12 {
        return None;
    }
    let theta = 4.0 * bulge.atan();
    let half = chord / 2.0;
    let (sin_half, cos_half) = (theta / 2.0).sin_cos();
    if sin_half.abs() < 1e-12 {
        return None;
    }
    let radius = half / sin_half.abs();
    // Signed distance from the chord's midpoint to the centre, along the left normal.
    let offset = half * cos_half / sin_half;
    let mid = Point::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
    let center = Point::new(mid.x - dy / chord * offset, mid.y + dx / chord * offset);
    let a_deg = (a.y - center.y).atan2(a.x - center.x).to_degrees();
    let b_deg = (b.y - center.y).atan2(b.x - center.x).to_degrees();
    let (start_deg, sweep_deg) = if theta > 0.0 {
        (a_deg, theta.to_degrees())
    } else {
        (b_deg, -theta.to_degrees())
    };
    Some(BulgeArc {
        center,
        radius,
        start_deg,
        sweep_deg,
    })
}

/// The arcs that the bulged segments of a polyline make.
fn polyline_arcs(points: &[Point], bulges: &[Option<f64>], closed: bool) -> Vec<BulgeArc> {
    let n = points.len();
    (0..n)
        .filter_map(|i| {
            let j = if i + 1 < n {
                i + 1
            } else if closed {
                0
            } else {
                return None;
            };
            let bulge = bulges.get(i).copied().flatten()?;
            bulge_arc(points[i], points[j], bulge)
        })
        .collect()
}

/// Append points along an arc, both ends included, at most [`SAMPLE_STEP_DEG`] apart.
fn push_arc_samples(
    out: &mut Vec<Point>,
    center: Point,
    radius: f64,
    start_deg: f64,
    sweep_deg: f64,
) {
    let steps = ((sweep_deg / SAMPLE_STEP_DEG).ceil() as usize).max(1);
    for i in 0..=steps {
        let deg = start_deg + sweep_deg * i as f64 / steps as f64;
        out.push(on_circle(center, radius, deg));
    }
}

/// The points that decide the turn for one primitive.
fn sample_into(p: &Primitive, out: &mut Vec<Point>) {
    match p {
        Primitive::Line { start, end, .. } => out.extend([*start, *end]),
        Primitive::Circle { center, radius, .. } => {
            push_arc_samples(out, *center, *radius, 0.0, 360.0)
        }
        Primitive::Arc {
            center,
            radius,
            start_deg,
            end_deg,
            ..
        } => push_arc_samples(
            out,
            *center,
            *radius,
            *start_deg,
            sweep(*start_deg, *end_deg),
        ),
        Primitive::Polyline {
            points,
            bulges,
            closed,
            ..
        } => {
            out.extend(points.iter().copied());
            for arc in polyline_arcs(points, bulges, *closed) {
                push_arc_samples(out, arc.center, arc.radius, arc.start_deg, arc.sweep_deg);
            }
        }
        Primitive::Point { pos, .. } => out.push(*pos),
        Primitive::Text { .. } => {}
    }
}

/// Grow the box by an arc: its two ends, and the quadrant points that lie within its sweep.
fn add_arc_extent(bounds: &mut Bounds, center: Point, radius: f64, start_deg: f64, sweep_deg: f64) {
    bounds.add(on_circle(center, radius, start_deg));
    bounds.add(on_circle(center, radius, start_deg + sweep_deg));
    for q in [0.0, 90.0, 180.0, 270.0] {
        if (q - start_deg).rem_euclid(360.0) <= sweep_deg {
            bounds.add(on_circle(center, radius, q));
        }
    }
}

/// Grow the box by the exact extent of one primitive. Text does not count.
fn add_extent(p: &Primitive, bounds: &mut Bounds) {
    match p {
        Primitive::Line { start, end, .. } => {
            bounds.add(*start);
            bounds.add(*end);
        }
        Primitive::Circle { center, radius, .. } => {
            bounds.add(Point::new(center.x - radius, center.y - radius));
            bounds.add(Point::new(center.x + radius, center.y + radius));
        }
        Primitive::Arc {
            center,
            radius,
            start_deg,
            end_deg,
            ..
        } => add_arc_extent(
            bounds,
            *center,
            *radius,
            *start_deg,
            sweep(*start_deg, *end_deg),
        ),
        Primitive::Polyline {
            points,
            bulges,
            closed,
            ..
        } => {
            for v in points {
                bounds.add(*v);
            }
            for arc in polyline_arcs(points, bulges, *closed) {
                add_arc_extent(bounds, arc.center, arc.radius, arc.start_deg, arc.sweep_deg);
            }
        }
        Primitive::Point { pos, .. } => bounds.add(*pos),
        Primitive::Text { .. } => {}
    }
}

/// Turn one primitive counter-clockwise about 0,0. Arc angles move by the turn.
fn turn(p: &Primitive, turn_deg: f64) -> Primitive {
    let (sin, cos) = turn_deg.to_radians().sin_cos();
    let mut out = map_points(p, |q| rotate(q, sin, cos));
    if let Primitive::Arc {
        start_deg, end_deg, ..
    } = &mut out
    {
        *start_deg = (*start_deg + turn_deg).rem_euclid(360.0);
        *end_deg = (*end_deg + turn_deg).rem_euclid(360.0);
    }
    out
}

/// Copy a primitive with every position (centres, ends, vertices, points, text anchors) mapped
/// by `f`. Radii, angles, bulges and closure stay as they are.
fn map_points(p: &Primitive, f: impl Fn(Point) -> Point) -> Primitive {
    match p {
        Primitive::Line { layer, start, end } => Primitive::Line {
            layer: layer.clone(),
            start: f(*start),
            end: f(*end),
        },
        Primitive::Circle {
            layer,
            center,
            radius,
        } => Primitive::Circle {
            layer: layer.clone(),
            center: f(*center),
            radius: *radius,
        },
        Primitive::Arc {
            layer,
            center,
            radius,
            start_deg,
            end_deg,
        } => Primitive::Arc {
            layer: layer.clone(),
            center: f(*center),
            radius: *radius,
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
            points: points.iter().map(|q| f(*q)).collect(),
            bulges: bulges.clone(),
            closed: *closed,
        },
        Primitive::Point { layer, pos } => Primitive::Point {
            layer: layer.clone(),
            pos: f(*pos),
        },
        Primitive::Text {
            layer,
            pos,
            height,
            content,
        } => Primitive::Text {
            layer: layer.clone(),
            pos: f(*pos),
            height: *height,
            content: content.clone(),
        },
    }
}

/// The exact box of a set of primitives, grown one primitive at a time.
#[derive(Clone, Copy)]
struct Bounds {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl Bounds {
    fn empty() -> Self {
        Self {
            min_x: f64::INFINITY,
            min_y: f64::INFINITY,
            max_x: f64::NEG_INFINITY,
            max_y: f64::NEG_INFINITY,
        }
    }

    fn add(&mut self, p: Point) {
        self.min_x = self.min_x.min(p.x);
        self.min_y = self.min_y.min(p.y);
        self.max_x = self.max_x.max(p.x);
        self.max_y = self.max_y.max(p.y);
    }

    fn is_empty(&self) -> bool {
        self.min_x > self.max_x
    }

    fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    fn height(&self) -> f64 {
        self.max_y - self.min_y
    }
}
