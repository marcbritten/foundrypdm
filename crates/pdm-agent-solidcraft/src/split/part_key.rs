//! Whether two flats are the same part, and grouping.
//! Ported from FoundryPDM `pdm-nesting` (MIT, see `LICENSE-FoundryPDM`).
//!
//! Two flats are the same part when they have the same thickness and the same outline, through
//! cut-outs and pockets (with their depths), at any of four quarter turns. A mirror image is a
//! different part. Every doubt counts as "different": a false "same" would cut a wrong part.
//!
//! The flats are compared after [`super::straighten`], with a tolerance: float noise from a turn
//! must not split identical parts.

use super::dxf::Primitive;
use super::geom::Point;

/// The tolerance the model-parts job compares with, mm.
pub const PART_TOLERANCE_MM: f64 = 0.01;

/// What a feature is, from its layer.
///
/// - `OUTLINE`: the outline.
/// - `CUT` or `THROUGH`: a through cut-out.
/// - `POCKET_TOP_Z<z0>_TO_<z1>_MM`: a pocket `z1 - z0` deep; `DEPTH_<d>`: a pocket `d` deep. The
///   two namings of one depth are the same class.
/// - Any other layer: its own class, by exact name. Text is not a feature.
#[derive(Debug, Clone, PartialEq)]
pub enum FeatureClass {
    Outline,
    Through,
    /// A pocket this deep, mm.
    Pocket(f64),
    /// Any other layer, by name.
    Other(String),
}

/// A flat as the comparison sees it: its thickness and its features, each in a canonical form.
///
/// Built from straightened primitives by [`part_shape`]. The fields are private so that the
/// comparison owns their form.
#[derive(Debug, Clone)]
pub struct PartShape {
    thickness_mm: f64,
    features: Vec<Feature>,
}

/// One feature: its class and its geometry, in mm.
#[derive(Debug, Clone)]
struct Feature {
    class: FeatureClass,
    geometry: Geometry,
}

/// Geometry in a canonical form. A polyline is split into its segments (lines, and arcs from
/// bulges) when the shape is built.
#[derive(Debug, Clone)]
enum Geometry {
    /// A straight segment; its ends in either order.
    Segment { a: [f64; 2], b: [f64; 2] },
    /// An arc: centre, radius, and its two ends taken counter-clockwise. `start` is where the
    /// counter-clockwise sweep begins and `end` where it stops. The arc on the other side of the
    /// same circle has its ends swapped, so it does not match.
    Arc {
        center: [f64; 2],
        radius: f64,
        start: [f64; 2],
        end: [f64; 2],
    },
    /// A full circle.
    Circle { center: [f64; 2], radius: f64 },
}

impl PartShape {
    /// The panel's thickness, mm.
    pub fn thickness_mm(&self) -> f64 {
        self.thickness_mm
    }

    /// How many features the shape holds (each polyline segment counts once).
    pub fn feature_count(&self) -> usize {
        self.features.len()
    }
}

/// The class of a layer name (see [`FeatureClass`]).
pub fn feature_class(layer: &str) -> FeatureClass {
    match layer {
        "OUTLINE" => FeatureClass::Outline,
        "CUT" | "THROUGH" => FeatureClass::Through,
        _ => match pocket_depth(layer) {
            Some(depth) => FeatureClass::Pocket(depth),
            None => FeatureClass::Other(layer.to_string()),
        },
    }
}

/// The depth in mm of a pocket layer name, or `None` when the name is not one.
fn pocket_depth(layer: &str) -> Option<f64> {
    if let Some(rest) = layer.strip_prefix("POCKET_TOP_Z") {
        let body = rest.strip_suffix("_MM")?;
        let (z0, z1) = body.split_once("_TO_")?;
        let z0: f64 = z0.parse().ok()?;
        let z1: f64 = z1.parse().ok()?;
        return (z0.is_finite() && z1.is_finite() && z1 > z0).then_some(z1 - z0);
    }
    if let Some(text) = layer.strip_prefix("DEPTH_") {
        let depth: f64 = text.parse().ok()?;
        return (depth.is_finite() && depth > 0.0).then_some(depth);
    }
    None
}

/// The shape of a straightened flat `thickness_mm` thick.
pub fn part_shape(prims: &[Primitive], thickness_mm: f64) -> PartShape {
    let mut features = Vec::new();
    for prim in prims {
        match prim {
            Primitive::Line { layer, start, end } => features.push(Feature {
                class: feature_class(layer),
                geometry: Geometry::Segment {
                    a: pt(start),
                    b: pt(end),
                },
            }),
            Primitive::Circle {
                layer,
                center,
                radius,
            } => features.push(Feature {
                class: feature_class(layer),
                geometry: Geometry::Circle {
                    center: pt(center),
                    radius: *radius,
                },
            }),
            Primitive::Arc {
                layer,
                center,
                radius,
                start_deg,
                end_deg,
            } => {
                let c = pt(center);
                features.push(Feature {
                    class: feature_class(layer),
                    geometry: Geometry::Arc {
                        center: c,
                        radius: *radius,
                        start: on_circle(c, *radius, *start_deg),
                        end: on_circle(c, *radius, *end_deg),
                    },
                });
            }
            Primitive::Polyline {
                layer,
                points,
                bulges,
                closed,
            } => {
                let n = points.len();
                let count = if *closed { n } else { n.saturating_sub(1) };
                for (i, p1) in points.iter().enumerate().take(count) {
                    let p1 = pt(p1);
                    let p2 = pt(&points[(i + 1) % n]);
                    let geometry = match bulges.get(i).copied().flatten() {
                        Some(bulge) if bulge != 0.0 => bulge_arc(p1, p2, bulge),
                        _ => Geometry::Segment { a: p1, b: p2 },
                    };
                    features.push(Feature {
                        class: feature_class(layer),
                        geometry,
                    });
                }
            }
            Primitive::Point { layer, pos } => features.push(Feature {
                class: feature_class(layer),
                geometry: Geometry::Segment {
                    a: pt(pos),
                    b: pt(pos),
                },
            }),
            Primitive::Text { .. } => {}
        }
    }
    PartShape {
        thickness_mm,
        features,
    }
}

/// Whether `a` and `b` are the same part within `tol_mm`.
///
/// The thicknesses must agree within `tol_mm`. For each of four quarter turns of `b` (about 0,0,
/// then moved so that its outline's box starts at 0,0 again), every feature of `a` must match a
/// different feature of `b` of the same class and kind, with every coordinate and radius within
/// `tol_mm`, and both must hold the same number of features. One turn that matches is enough.
pub fn same_part(a: &PartShape, b: &PartShape, tol_mm: f64) -> bool {
    if !within(a.thickness_mm - b.thickness_mm, tol_mm) || a.features.len() != b.features.len() {
        return false;
    }
    let a = normalise(a);
    let mut turned = b.clone();
    for _ in 0..4 {
        if features_match(&a, &normalise(&turned), tol_mm) {
            return true;
        }
        turned = map_shape(&turned, &|p| [-p[1], p[0]], false);
    }
    false
}

/// Whether `b` is the mirror image of `a`: not the same part, but the same part once `b` is
/// reflected (y becomes -y, then moved so that its outline's box starts at 0,0).
pub fn mirror_pair(a: &PartShape, b: &PartShape, tol_mm: f64) -> bool {
    !same_part(a, b, tol_mm) && same_part(a, &map_shape(b, &|p| [p[0], -p[1]], true), tol_mm)
}

/// Group shapes that are the same part: each group lists indices into `shapes`, ascending.
/// Groups come in the order of their first member. A shape joins the first group whose first
/// member it matches by [`same_part`].
pub fn group_parts(shapes: &[PartShape], tol_mm: f64) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, shape) in shapes.iter().enumerate() {
        let found = groups
            .iter()
            .position(|group| same_part(&shapes[group[0]], shape, tol_mm));
        match found {
            Some(k) => groups[k].push(i),
            None => groups.push(vec![i]),
        }
    }
    groups
}

/// A point `[x, y]` in mm.
type P = [f64; 2];

/// Angle slack in degrees for arc quadrant checks.
const EPS_DEG: f64 = 1e-9;

fn pt(p: &Point) -> P {
    [p.x, p.y]
}

fn within(diff: f64, tol: f64) -> bool {
    diff.abs() <= tol
}

fn near(p: &P, q: &P, tol: f64) -> bool {
    within(p[0] - q[0], tol) && within(p[1] - q[1], tol)
}

/// The point at `deg` on the circle of `center` and `radius`.
fn on_circle(center: P, radius: f64, deg: f64) -> P {
    let t = deg.to_radians();
    [center[0] + radius * t.cos(), center[1] + radius * t.sin()]
}

/// The arc a polyline segment from `p1` to `p2` makes with `bulge` (tan of a quarter of the
/// sweep; negative is clockwise). A zero-length segment stays a point.
fn bulge_arc(p1: P, p2: P, bulge: f64) -> Geometry {
    let (dx, dy) = (p2[0] - p1[0], p2[1] - p1[1]);
    let len = dx.hypot(dy);
    if len == 0.0 {
        return Geometry::Segment { a: p1, b: p2 };
    }
    let m = [(p1[0] + p2[0]) / 2.0, (p1[1] + p2[1]) / 2.0];
    let ab = bulge.abs();
    let radius = len * (1.0 + bulge * bulge) / (4.0 * ab);
    // Signed distance from the chord midpoint to the centre, along the chord's left normal.
    let offset = len * (1.0 - bulge * bulge) / (4.0 * ab);
    let side = if bulge > 0.0 { 1.0 } else { -1.0 };
    let center = [
        m[0] - side * offset * dy / len,
        m[1] + side * offset * dx / len,
    ];
    if bulge > 0.0 {
        Geometry::Arc {
            center,
            radius,
            start: p1,
            end: p2,
        }
    } else {
        Geometry::Arc {
            center,
            radius,
            start: p2,
            end: p1,
        }
    }
}

/// Adds the ends of an arc and the quadrant points (0, 90, 180, 270 degrees) that lie on it.
fn arc_extent(center: P, radius: f64, start: P, end: P, out: &mut Vec<P>) {
    out.push(start);
    out.push(end);
    let angle = |p: P| (p[1] - center[1]).atan2(p[0] - center[0]).to_degrees();
    let from = angle(start);
    let mut sweep = (angle(end) - from).rem_euclid(360.0);
    if sweep < EPS_DEG || sweep > 360.0 - EPS_DEG {
        sweep = 360.0;
    }
    let quadrants = [
        (radius, 0.0, 0.0),
        (0.0, radius, 90.0),
        (-radius, 0.0, 180.0),
        (0.0, -radius, 270.0),
    ];
    for (dx, dy, deg) in quadrants {
        let mut d = (deg - from).rem_euclid(360.0);
        if d > 360.0 - EPS_DEG {
            d = 0.0;
        }
        if d <= sweep + EPS_DEG {
            out.push([center[0] + dx, center[1] + dy]);
        }
    }
}

fn feature_points(feature: &Feature, out: &mut Vec<P>) {
    match &feature.geometry {
        Geometry::Segment { a, b } => {
            out.push(*a);
            out.push(*b);
        }
        Geometry::Circle { center, radius } => {
            let (cx, cy, r) = (center[0], center[1], *radius);
            out.extend([[cx - r, cy], [cx + r, cy], [cx, cy - r], [cx, cy + r]]);
        }
        Geometry::Arc {
            center,
            radius,
            start,
            end,
        } => {
            arc_extent(*center, *radius, *start, *end, out);
        }
    }
}

/// Moves the shape so that the box of its OUTLINE features (all features when there is no
/// OUTLINE) starts at 0,0.
fn normalise(shape: &PartShape) -> PartShape {
    let has_outline = shape
        .features
        .iter()
        .any(|f| matches!(f.class, FeatureClass::Outline));
    let mut points = Vec::new();
    for feature in &shape.features {
        if !has_outline || matches!(feature.class, FeatureClass::Outline) {
            feature_points(feature, &mut points);
        }
    }
    if points.is_empty() {
        return shape.clone();
    }
    let min_x = points.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
    let min_y = points.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
    map_shape(shape, &|p| [p[0] - min_x, p[1] - min_y], false)
}

/// Applies `f` to every point and centre. A mirroring map also swaps each arc's ends, because a
/// reflected counter-clockwise arc runs clockwise.
fn map_shape(shape: &PartShape, f: &dyn Fn(P) -> P, mirrored: bool) -> PartShape {
    let features = shape
        .features
        .iter()
        .map(|feature| {
            let geometry = match &feature.geometry {
                Geometry::Segment { a, b } => Geometry::Segment { a: f(*a), b: f(*b) },
                Geometry::Circle { center, radius } => Geometry::Circle {
                    center: f(*center),
                    radius: *radius,
                },
                Geometry::Arc {
                    center,
                    radius,
                    start,
                    end,
                } => {
                    let (s, e) = (f(*start), f(*end));
                    let (start, end) = if mirrored { (e, s) } else { (s, e) };
                    Geometry::Arc {
                        center: f(*center),
                        radius: *radius,
                        start,
                        end,
                    }
                }
            };
            Feature {
                class: feature.class.clone(),
                geometry,
            }
        })
        .collect();
    PartShape {
        thickness_mm: shape.thickness_mm,
        features,
    }
}

fn class_matches(x: &FeatureClass, y: &FeatureClass, tol: f64) -> bool {
    match (x, y) {
        (FeatureClass::Outline, FeatureClass::Outline)
        | (FeatureClass::Through, FeatureClass::Through) => true,
        (FeatureClass::Pocket(p), FeatureClass::Pocket(q)) => within(p - q, tol),
        (FeatureClass::Other(p), FeatureClass::Other(q)) => p == q,
        _ => false,
    }
}

fn geometry_matches(x: &Geometry, y: &Geometry, tol: f64) -> bool {
    match (x, y) {
        (Geometry::Segment { a: a1, b: b1 }, Geometry::Segment { a: a2, b: b2 }) => {
            (near(a1, a2, tol) && near(b1, b2, tol)) || (near(a1, b2, tol) && near(b1, a2, tol))
        }
        (
            Geometry::Circle {
                center: c1,
                radius: r1,
            },
            Geometry::Circle {
                center: c2,
                radius: r2,
            },
        ) => near(c1, c2, tol) && within(r1 - r2, tol),
        (
            Geometry::Arc {
                center: c1,
                radius: r1,
                start: s1,
                end: e1,
            },
            Geometry::Arc {
                center: c2,
                radius: r2,
                start: s2,
                end: e2,
            },
        ) => near(c1, c2, tol) && within(r1 - r2, tol) && near(s1, s2, tol) && near(e1, e2, tol),
        _ => false,
    }
}

/// Greedy first-match: every feature of `a` takes a distinct feature of `b`. Both shapes must
/// already hold the same number of features.
fn features_match(a: &PartShape, b: &PartShape, tol: f64) -> bool {
    let mut used = vec![false; b.features.len()];
    for fa in &a.features {
        let found = b.features.iter().enumerate().position(|(i, fb)| {
            !used[i]
                && class_matches(&fa.class, &fb.class, tol)
                && geometry_matches(&fa.geometry, &fb.geometry, tol)
        });
        let Some(i) = found else {
            return false;
        };
        used[i] = true;
    }
    true
}
