//! A part with arcs keeps its shape from its DXF to the sheet DXF. The sheet DXF is read back and
//! assembled again, and its area, box and contours must be those of the part.

#![allow(clippy::unwrap_used)]

use std::f64::consts::PI;

use pdm_nesting::NestConfig;
use pdm_nesting::dxf::{self, Primitive};
use pdm_nesting::geom::{Point, Transform};
use pdm_nesting::part::{self, Part};
use pdm_nesting::sheet::{SheetLayout, SheetPlacement, export_sheet_dxf, sheet_primitives};

/// The chord tolerance of these tests, mm. Small, so that the areas are close to the exact ones.
const CHORD: f64 = 0.001;

fn p(x: f64, y: f64) -> Point {
    Point::new(x, y)
}

fn line(layer: &str, a: (f64, f64), b: (f64, f64)) -> Primitive {
    Primitive::Line {
        layer: layer.into(),
        start: p(a.0, a.1),
        end: p(b.0, b.1),
    }
}

fn arc(layer: &str, c: (f64, f64), radius: f64, start_deg: f64, end_deg: f64) -> Primitive {
    Primitive::Arc {
        layer: layer.into(),
        center: p(c.0, c.1),
        radius,
        start_deg,
        end_deg,
    }
}

/// A closed polyline of (x, y, bulge) vertices.
fn poly(layer: &str, v: &[(f64, f64, f64)]) -> Primitive {
    Primitive::Polyline {
        layer: layer.into(),
        points: v.iter().map(|(x, y, _)| p(*x, *y)).collect(),
        bulges: v
            .iter()
            .map(|(_, _, b)| (*b != 0.0).then_some(*b))
            .collect(),
        closed: true,
    }
}

fn assembled(prims: &[Primitive]) -> Part {
    let cut = ["OUTLINE".to_string(), "THROUGH".to_string()];
    let mut a =
        part::assemble_keeping_layers(prims, &cut, &[], CHORD, part::DEFAULT_JOIN_TOL).unwrap();
    assert!(
        a.open_chains.is_empty(),
        "{} open chains",
        a.open_chains.len()
    );
    assert_eq!(a.parts.len(), 1, "one part");
    a.parts.pop().unwrap()
}

/// The part on a sheet at `t`, written as the sheet DXF and read back.
fn round_trip(part: &Part, t: Transform) -> Part {
    let layout = SheetLayout {
        placements: vec![SheetPlacement {
            part_index: 0,
            copy_index: 0,
            item_id: 0,
            transform: t,
            host: None,
        }],
        strip_width: 0.0,
        utilization: 0.0,
        checked_gap_mm: None,
    };
    let text = dxf::write(
        &sheet_primitives(&layout, std::slice::from_ref(part)),
        None,
        "STOCK",
    );
    assembled(&dxf::parse(&text).unwrap().primitives)
}

/// A case: its name, the outline and the inside cut, the exact area of each, and the box (w, h).
struct Case {
    name: &'static str,
    prims: Vec<Primitive>,
    outer: f64,
    hole: f64,
    size: (f64, f64),
}

const R: f64 = 30.0;
/// The bulge of a quarter circle, tan(90 / 4 degrees).
fn quarter() -> f64 {
    (PI / 8.0).tan()
}

fn cases() -> Vec<Case> {
    let (w, h, o, t) = (300.0, 200.0, "OUTLINE", "THROUGH");
    let round = w * h - (4.0 - PI) * R * R;
    let slot = 80.0 * 20.0 + PI * 100.0;
    let arcs = || {
        vec![
            arc(o, (w - R, R), R, 270.0, 360.0),
            arc(o, (w - R, h - R), R, 0.0, 90.0),
            arc(o, (R, h - R), R, 90.0, 180.0),
            arc(o, (R, R), R, 180.0, 270.0),
        ]
    };
    // The sides in the order and the direction of the arcs, and the other way round.
    let ccw = [
        ((R, 0.0), (w - R, 0.0)),
        ((w, R), (w, h - R)),
        ((w - R, h), (R, h)),
        ((0.0, h - R), (0.0, R)),
    ];
    let sides = |flip: bool| {
        ccw.iter()
            .map(|(a, b)| {
                if flip {
                    line(o, *b, *a)
                } else {
                    line(o, *a, *b)
                }
            })
            .collect::<Vec<_>>()
    };
    let slot_arcs = || {
        vec![
            line(t, (110.0, 90.0), (190.0, 90.0)),
            arc(t, (190.0, 100.0), 10.0, 270.0, 450.0),
            line(t, (190.0, 110.0), (110.0, 110.0)),
            arc(t, (110.0, 100.0), 10.0, 90.0, 270.0),
        ]
    };
    let plain = || {
        poly(
            o,
            &[(0.0, 0.0, 0.0), (w, 0.0, 0.0), (w, h, 0.0), (0.0, h, 0.0)],
        )
    };
    let q = quarter();
    vec![
        Case {
            name: "round corners and a slot",
            prims: [sides(false), arcs(), slot_arcs()].concat(),
            outer: round,
            hole: slot,
            size: (w, h),
        },
        Case {
            name: "round corners, the sides drawn clockwise",
            prims: [sides(true), arcs(), slot_arcs()].concat(),
            outer: round,
            hole: slot,
            size: (w, h),
        },
        Case {
            name: "an inner fillet",
            prims: vec![
                line(o, (0.0, 0.0), (w, 0.0)),
                line(o, (w, 0.0), (w, 100.0)),
                line(o, (w, 100.0), (150.0 + R, 100.0)),
                arc(o, (150.0 + R, 100.0 + R), R, 180.0, 270.0),
                line(o, (150.0, 100.0 + R), (150.0, h)),
                line(o, (150.0, h), (0.0, h)),
                line(o, (0.0, h), (0.0, 0.0)),
            ],
            outer: w * 100.0 + 150.0 * 100.0 + (1.0 - PI / 4.0) * R * R,
            hole: 0.0,
            size: (w, h),
        },
        Case {
            name: "a polyline with outward bulges",
            prims: vec![poly(
                o,
                &[
                    (R, 0.0, 0.0),
                    (w - R, 0.0, q),
                    (w, R, 0.0),
                    (w, h - R, q),
                    (w - R, h, 0.0),
                    (R, h, q),
                    (0.0, h - R, 0.0),
                    (0.0, R, q),
                ],
            )],
            outer: round,
            hole: 0.0,
            size: (w, h),
        },
        Case {
            name: "the same polyline drawn clockwise",
            prims: vec![poly(
                o,
                &[
                    (0.0, R, 0.0),
                    (0.0, h - R, -q),
                    (R, h, 0.0),
                    (w - R, h, -q),
                    (w, h - R, 0.0),
                    (w, R, -q),
                    (w - R, 0.0, 0.0),
                    (R, 0.0, -q),
                ],
            )],
            outer: round,
            hole: 0.0,
            size: (w, h),
        },
        Case {
            name: "a polyline with an inward bulge",
            prims: vec![poly(
                o,
                &[
                    (0.0, 0.0, 0.0),
                    (w, 0.0, 0.0),
                    (w, 100.0, 0.0),
                    (150.0 + R, 100.0, -q),
                    (150.0, 100.0 + R, 0.0),
                    (150.0, h, 0.0),
                    (0.0, h, 0.0),
                ],
            )],
            outer: w * 100.0 + 150.0 * 100.0 + (1.0 - PI / 4.0) * R * R,
            hole: 0.0,
            size: (w, h),
        },
        Case {
            name: "a hole drawn as two half circles",
            prims: vec![
                plain(),
                arc(t, (80.0, 150.0), 4.0, 0.0, 180.0),
                arc(t, (80.0, 150.0), 4.0, 180.0, 360.0),
            ],
            outer: w * h,
            hole: PI * 16.0,
            size: (w, h),
        },
        Case {
            name: "a hole drawn as three arcs, one of them over 0 degrees",
            prims: vec![
                plain(),
                arc(t, (80.0, 150.0), 20.0, 300.0, 60.0),
                arc(t, (80.0, 150.0), 20.0, 60.0, 180.0),
                arc(t, (80.0, 150.0), 20.0, 180.0, 300.0),
            ],
            outer: w * h,
            hole: PI * 400.0,
            size: (w, h),
        },
        Case {
            name: "a slot drawn as a polyline",
            prims: vec![
                plain(),
                poly(
                    t,
                    &[
                        (110.0, 90.0, 0.0),
                        (190.0, 90.0, 1.0),
                        (190.0, 110.0, 0.0),
                        (110.0, 110.0, 1.0),
                    ],
                ),
            ],
            outer: w * h,
            hole: slot,
            size: (w, h),
        },
        Case {
            name: "a plain circle",
            prims: vec![
                plain(),
                Primitive::Circle {
                    layer: t.into(),
                    center: p(80.0, 150.0),
                    radius: 4.0,
                },
            ],
            outer: w * h,
            hole: PI * 16.0,
            size: (w, h),
        },
    ]
}

/// The differences between a part and the exact values, as text. Empty when all agree.
fn problems(part: &Part, c: &Case, size: Option<(f64, f64)>) -> Vec<String> {
    let mut out = Vec::new();
    let near = |a: f64, b: f64, tol: f64| (a - b).abs() <= tol;
    if !near(part.outer.area.abs(), c.outer, 1.0) {
        out.push(format!(
            "outline area {:.2}, expected {:.2}",
            part.outer.area.abs(),
            c.outer
        ));
    }
    let holes: f64 = part.holes.iter().map(|h| h.area.abs()).sum();
    if !near(holes, c.hole, 0.2) {
        out.push(format!(
            "inside cut area {holes:.2}, expected {:.2}",
            c.hole
        ));
    }
    if let Some((w, h)) = size {
        let s = part.size();
        if !near(s.0, w, 0.01) || !near(s.1, h, 0.01) {
            out.push(format!("box {:.3} x {:.3}, expected {w} x {h}", s.0, s.1));
        }
    }
    out
}

#[test]
fn a_part_with_arcs_is_read_with_its_own_shape() {
    let bad: Vec<String> = cases()
        .iter()
        .flat_map(|c| {
            problems(&assembled(&c.prims), c, Some(c.size))
                .into_iter()
                .map(|e| format!("{}: {e}", c.name))
        })
        .collect();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_part_with_arcs_keeps_its_shape_on_the_sheet() {
    let mut bad = Vec::new();
    for c in cases() {
        let part = assembled(&c.prims);
        for reflected in [false, true] {
            for rotation_deg in [0.0, 90.0, 180.0, 270.0, 37.0, -123.4] {
                let t = Transform {
                    reflected,
                    rotation_deg,
                    tx: 1000.0,
                    ty: 700.0,
                };
                let back = round_trip(&part, t);
                let size = match rotation_deg as i32 {
                    0 | 180 => Some(c.size),
                    90 | 270 => Some((c.size.1, c.size.0)),
                    _ => None,
                };
                bad.extend(problems(&back, &c, size).into_iter().map(|e| {
                    format!(
                        "{} (turned {rotation_deg}, mirrored {reflected}): {e}",
                        c.name
                    )
                }));
            }
        }
    }
    assert!(bad.is_empty(), "{} faults:\n{}", bad.len(), bad.join("\n"));
}

/// The cases of the fault list: a keyhole, a very small arc, and polyline bulges at 1 and above.
fn extra_cases() -> Vec<Case> {
    let (w, h, o) = (300.0, 200.0, "OUTLINE");
    let s3 = 3f64.sqrt();
    // The circle of radius 10 runs from 30 to 330 degrees (300 degrees). Its gap of 60 degrees
    // is closed by a slot to x = 20, which is 5 sqrt(3) from the centre line at the gap ends.
    let hx = 5.0 * s3;
    let keyhole = Case {
        name: "a keyhole: an arc over 180 degrees and a slot",
        prims: vec![
            arc(o, (0.0, 0.0), 10.0, 30.0, 330.0),
            line(o, (hx, -5.0), (20.0, -5.0)),
            line(o, (20.0, -5.0), (20.0, 5.0)),
            line(o, (20.0, 5.0), (hx, 5.0)),
        ],
        // (5 pi / 6) r^2 + (r^2 / 2) sin 60 + 2 r sin 30 L, with L = 20 - 5 sqrt(3) and r = 10,
        // which equals 250 pi / 3 + 200 - 25 sqrt(3).
        outer: 250.0 * PI / 3.0 + 200.0 - 25.0 * s3,
        hole: 0.0,
        size: (30.0, 20.0),
    };
    // A corner of radius 0.2 mm: the square loses 0.04 (1 - pi / 4) mm^2.
    let tiny = Case {
        name: "a corner of radius 0.2 mm on a plate",
        prims: vec![
            line(o, (0.2, 0.0), (w, 0.0)),
            line(o, (w, 0.0), (w, h)),
            line(o, (w, h), (0.0, h)),
            line(o, (0.0, h), (0.0, 0.2)),
            arc(o, (0.2, 0.2), 0.2, 180.0, 270.0),
        ],
        outer: w * h - 0.04 * (1.0 - PI / 4.0),
        hole: 0.0,
        size: (w, h),
    };
    // A closed polyline of the two vertices (0, 0) and (20, 0), with a bulge on the first side
    // and a line back. A bulge k is an arc of 4 atan(k) degrees; the area is the circular
    // segment on the bulge side of the chord.
    let bulge = |name: &'static str, k: f64, outer: f64, size: (f64, f64)| Case {
        name,
        prims: vec![poly(o, &[(0.0, 0.0, k), (20.0, 0.0, 0.0)])],
        outer,
        hole: 0.0,
        size,
    };
    // 270 degrees: r = 10 sqrt(2), the centre is (10, -10) for k > 0. The area is
    // pi r^2 - (r^2 / 2)(pi / 2 - 1) = 150 pi + 100. The box is 20 sqrt(2) by 10 + 10 sqrt(2).
    let k270 = (3.0 * PI / 8.0).tan();
    let major = 150.0 * PI + 100.0;
    let major_size = (20.0 * 2f64.sqrt(), 10.0 + 10.0 * 2f64.sqrt());
    vec![
        keyhole,
        tiny,
        bulge(
            "a polyline bulge of 1 (a half circle)",
            1.0,
            50.0 * PI,
            (20.0, 10.0),
        ),
        bulge(
            "a polyline bulge of -1 (a half circle, clockwise)",
            -1.0,
            50.0 * PI,
            (20.0, 10.0),
        ),
        bulge(
            "a polyline bulge of 2.414 (270 degrees)",
            k270,
            major,
            major_size,
        ),
        bulge(
            "a polyline bulge of -2.414 (270 degrees, clockwise)",
            -k270,
            major,
            major_size,
        ),
    ]
}

fn all_cases() -> Vec<Case> {
    let mut v = cases();
    v.extend(extra_cases());
    v
}

/// As `problems`, with the area limit of the outline given.
fn problems_with(part: &Part, c: &Case, size: Option<(f64, f64)>, area_tol: f64) -> Vec<String> {
    let mut out = Vec::new();
    if (part.outer.area.abs() - c.outer).abs() > area_tol {
        out.push(format!(
            "outline area {:.5}, expected {:.5}",
            part.outer.area.abs(),
            c.outer
        ));
    }
    let holes: f64 = part.holes.iter().map(|h| h.area.abs()).sum();
    if (holes - c.hole).abs() > 0.2 {
        out.push(format!(
            "inside cut area {holes:.2}, expected {:.2}",
            c.hole
        ));
    }
    if let Some((w, h)) = size {
        let s = part.size();
        if (s.0 - w).abs() > 0.01 || (s.1 - h).abs() > 0.01 {
            out.push(format!(
                "box {:.3} x {:.3}, expected {w:.3} x {h:.3}",
                s.0, s.1
            ));
        }
    }
    out
}

#[test]
fn the_extra_cases_are_read_with_their_own_shape() {
    let mut bad = Vec::new();
    for c in extra_cases() {
        let part = assembled(&c.prims);
        // The tiny corner differs from a sharp corner by 0.0086 mm^2, so its limit is 0.001.
        let tol = if c.name.starts_with("a corner") {
            0.001
        } else {
            1.0
        };
        bad.extend(
            problems_with(&part, &c, Some(c.size), tol)
                .into_iter()
                .map(|e| format!("{}: {e}", c.name)),
        );
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A curve of a source primitive, in the source frame.
#[derive(Clone, Copy, Debug)]
enum Curve {
    Seg(Point, Point),
    /// A circle arc: counter-clockwise from `start` degrees through `sweep` degrees.
    Arc {
        c: Point,
        r: f64,
        start: f64,
        sweep: f64,
    },
}

/// The counter-clockwise sweep from `s` to `e` degrees, in (0, 360].
fn ccw_sweep(s: f64, e: f64) -> f64 {
    let d = (e - s).rem_euclid(360.0);
    if d <= 1e-9 { 360.0 } else { d }
}

fn arc_point(c: Point, r: f64, deg: f64) -> Point {
    let a = deg.to_radians();
    Point::new(c.x + r * a.cos(), c.y + r * a.sin())
}

/// The arc of a bulge between `a` and `b`, from the sagitta s = |k| c / 2 and the radius
/// r = (c^2 / 4 + s^2) / (2 s). This is another formula from the crate's, so that one
/// mistake cannot be in both.
fn bulge_curve(a: Point, b: Point, k: f64) -> Curve {
    let c = (b.x - a.x).hypot(b.y - a.y);
    let (ux, uy) = ((b.x - a.x) / c, (b.y - a.y) / c);
    let mid = Point::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
    let s = k.abs() * c / 2.0;
    let r = (c * c / 4.0 + s * s) / (2.0 * s);
    // The centre is on the left of a to b for k > 0, on the right for k < 0, at r - s from the
    // middle of the chord. It is on the other side when r < s (an arc over 180 degrees).
    let d = k.signum() * (r - s);
    let cen = Point::new(mid.x - d * uy, mid.y + d * ux);
    let theta = 4.0 * k.abs().atan().to_degrees();
    let sa = (a.y - cen.y).atan2(a.x - cen.x).to_degrees();
    if k > 0.0 {
        Curve::Arc {
            c: cen,
            r,
            start: sa,
            sweep: theta,
        }
    } else {
        Curve::Arc {
            c: cen,
            r,
            start: sa - theta,
            sweep: theta,
        }
    }
}

/// The curves of the primitives. `only` keeps one layer.
fn curves(prims: &[Primitive], only: Option<&str>) -> Vec<Curve> {
    let keep = |l: &String| only.is_none_or(|w| l == w);
    let mut out = Vec::new();
    for prim in prims {
        match prim {
            Primitive::Line { layer, start, end } if keep(layer) => {
                out.push(Curve::Seg(*start, *end))
            }
            Primitive::Arc {
                layer,
                center,
                radius,
                start_deg,
                end_deg,
            } if keep(layer) => out.push(Curve::Arc {
                c: *center,
                r: *radius,
                start: *start_deg,
                sweep: ccw_sweep(*start_deg, *end_deg),
            }),
            Primitive::Circle {
                layer,
                center,
                radius,
            } if keep(layer) => {
                out.push(Curve::Arc {
                    c: *center,
                    r: *radius,
                    start: 0.0,
                    sweep: 360.0,
                });
            }
            Primitive::Polyline {
                layer,
                points,
                bulges,
                closed,
            } if keep(layer) => {
                let n = points.len();
                let pairs = if *closed { n } else { n - 1 };
                for i in 0..pairs {
                    let (a, b) = (points[i], points[(i + 1) % n]);
                    match bulges.get(i).copied().flatten() {
                        Some(k) if k != 0.0 => out.push(bulge_curve(a, b, k)),
                        _ => out.push(Curve::Seg(a, b)),
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether `deg` lies in the counter-clockwise range from `start` through `sweep` (with a
/// tolerance of 1e-6 degrees at both ends).
fn in_sweep(deg: f64, start: f64, sweep: f64) -> bool {
    let k = (deg - start).rem_euclid(360.0);
    k <= sweep + 1e-6 || 360.0 - k <= 1e-6
}

/// Whether `p` lies within 1e-6 mm of the arc and inside its sweep.
fn on_arc(p: Point, c: Point, r: f64, start: f64, sweep: f64) -> bool {
    let d = ((p.x - c.x).hypot(p.y - c.y) - r).abs();
    d <= 1e-6 && in_sweep((p.y - c.y).atan2(p.x - c.x).to_degrees(), start, sweep)
}

/// Nine points on an arc, from its start to its end.
fn sample(c: Point, r: f64, start: f64, sweep: f64) -> Vec<Point> {
    (0..=8)
        .map(|k| arc_point(c, r, start + sweep * k as f64 / 8.0))
        .collect()
}

/// The arcs of exported primitives: (centre, radius, start, sweep). A circle is a turn from 0.
fn exported_arcs(prims: &[Primitive]) -> Vec<(Point, f64, f64, f64)> {
    prims
        .iter()
        .filter_map(|p| match p {
            Primitive::Arc {
                center,
                radius,
                start_deg,
                end_deg,
                ..
            } => Some((
                *center,
                *radius,
                *start_deg,
                ccw_sweep(*start_deg, *end_deg),
            )),
            Primitive::Circle { center, radius, .. } => Some((*center, *radius, 0.0, 360.0)),
            _ => None,
        })
        .collect()
}

/// The transform of a whole sheet: its inverse, so that a sheet point maps to the source frame.
fn inverse(t: &Transform, p: Point) -> Point {
    let (dx, dy) = (p.x - t.tx, p.y - t.ty);
    let r = t.rotation_deg.to_radians();
    let (c, s) = (r.cos(), r.sin());
    let (x, y) = (c * dx + s * dy, -s * dx + c * dy);
    if t.reflected {
        Point::new(x, -y)
    } else {
        Point::new(x, y)
    }
}

fn one_placement(t: Transform) -> SheetLayout {
    SheetLayout {
        placements: vec![SheetPlacement {
            part_index: 0,
            copy_index: 0,
            item_id: 0,
            transform: t,
            host: None,
        }],
        strip_width: 0.0,
        utilization: 0.0,
        checked_gap_mm: None,
    }
}

const ROTATIONS: [f64; 6] = [0.0, 90.0, 180.0, 270.0, 37.0, -123.4];

fn shift_curve(cv: Curve, s: Point) -> Curve {
    let mv = |p: Point| Point::new(p.x + s.x, p.y + s.y);
    match cv {
        Curve::Seg(a, b) => Curve::Seg(mv(a), mv(b)),
        Curve::Arc { c, r, start, sweep } => Curve::Arc {
            c: mv(c),
            r,
            start,
            sweep,
        },
    }
}

/// The translation that assembly applied to the case: each part is anchored at its box corner.
/// It is the one translation that carries every source key point (line ends and arc centres)
/// onto a key point of the part's edges. It is found from the edges, so it is exact.
fn frame_shift(part: &Part, outline: &[Curve]) -> Point {
    let mut part_keys = Vec::new();
    for e in &part.outer.edges {
        match e {
            part::Edge::Line { a, b } => {
                part_keys.push(*a);
                part_keys.push(*b);
            }
            part::Edge::Arc { center, .. } => part_keys.push(*center),
        }
    }
    let src_keys: Vec<Point> = outline
        .iter()
        .flat_map(|cv| match *cv {
            Curve::Seg(a, b) => vec![a, b],
            Curve::Arc { c, .. } => vec![c],
        })
        .collect();
    let first = part_keys[0];
    for q in &src_keys {
        let s = Point::new(first.x - q.x, first.y - q.y);
        let ok = part_keys.iter().all(|p| {
            src_keys
                .iter()
                .any(|q2| (q2.x + s.x - p.x).abs() < 1e-7 && (q2.y + s.y - p.y).abs() < 1e-7)
        });
        if ok {
            return s;
        }
    }
    panic!("no translation carries the source onto the part");
}

#[test]
fn the_bulge_curves_of_the_test_meet_both_ends() {
    let (a, b) = (Point::new(0.0, 0.0), Point::new(20.0, 0.0));
    for k in [1.0, -1.0, 0.4142, -0.4142, 2.4142, -2.4142] {
        let Curve::Arc { c, r, start, sweep } = bulge_curve(a, b, k) else {
            panic!("an arc")
        };
        // A positive bulge runs from a to b; a negative one from b to a, counter-clockwise.
        let (first, last) = if k > 0.0 { (a, b) } else { (b, a) };
        assert!(arc_point(c, r, start).x.is_finite());
        assert!(
            (arc_point(c, r, start).x - first.x).abs() < 1e-3
                && (arc_point(c, r, start).y - first.y).abs() < 1e-3,
            "k {k}"
        );
        assert!(
            (arc_point(c, r, start + sweep).x - last.x).abs() < 1e-3
                && (arc_point(c, r, start + sweep).y - last.y).abs() < 1e-3,
            "k {k}"
        );
    }
}

/// The faults of the exported arcs of `cases`, each part turned by each of `rotations` and mirrored.
fn arc_faults(cases: &[Case], rotations: &[f64]) -> Vec<String> {
    let mut bad = Vec::new();
    for c in cases {
        let part = assembled(&c.prims);
        let shift = frame_shift(&part, &curves(&c.prims, Some("OUTLINE")));
        let src: Vec<(Point, f64, f64, f64)> = curves(&c.prims, None)
            .into_iter()
            .map(|cv| shift_curve(cv, shift))
            .filter_map(|cv| match cv {
                Curve::Arc { c, r, start, sweep } => Some((c, r, start, sweep)),
                Curve::Seg(..) => None,
            })
            .collect();
        for reflected in [false, true] {
            for &rotation_deg in rotations {
                let t = Transform {
                    reflected,
                    rotation_deg,
                    tx: 1000.0,
                    ty: 700.0,
                };
                let prims = sheet_primitives(&one_placement(t), std::slice::from_ref(&part));
                let exp = exported_arcs(&prims);
                let tag = format!("{} (turned {rotation_deg}, mirrored {reflected})", c.name);
                // The start of an ARC is from 0 to below 360 and its end from 0 to 360.
                for p in &prims {
                    if let Primitive::Arc {
                        start_deg, end_deg, ..
                    } = p
                        && !((0.0..360.0).contains(start_deg) && (0.0..=360.0).contains(end_deg))
                    {
                        bad.push(format!(
                            "{tag}: an exported arc from {start_deg} to {end_deg} degrees"
                        ));
                    }
                }
                for (ec, er, es, esw) in &exp {
                    for p in sample(*ec, *er, *es, *esw) {
                        let q = inverse(&t, p);
                        if !src
                            .iter()
                            .any(|(sc, sr, ss, ssw)| on_arc(q, *sc, *sr, *ss, *ssw))
                        {
                            bad.push(format!(
                                "{tag}: exported point ({:.4}, {:.4}) is on no source arc",
                                p.x, p.y
                            ));
                        }
                    }
                }
                for (sc, sr, ss, ssw) in &src {
                    for q in sample(*sc, *sr, *ss, *ssw) {
                        let p = t.apply(q);
                        if !exp
                            .iter()
                            .any(|(ec, er, es, esw)| on_arc(p, *ec, *er, *es, *esw))
                        {
                            bad.push(format!(
                                "{tag}: source point ({:.4}, {:.4}) is on no exported arc",
                                p.x, p.y
                            ));
                        }
                    }
                }
            }
        }
    }
    bad
}

fn assert_none(bad: &[String]) {
    let shown: Vec<&str> = bad.iter().take(40).map(String::as_str).collect();
    assert!(
        bad.is_empty(),
        "{} faults:\n{}",
        bad.len(),
        shown.join("\n")
    );
}

#[test]
fn every_arc_on_the_sheet_is_the_transformed_source_arc() {
    assert_none(&arc_faults(&all_cases(), &ROTATIONS));
}

/// An arc and its chord, with angles at the limits of a turn: below 0, over 0, ending at 0 or at
/// 360, and some turns further. Turned in steps of 15 degrees, many arcs start or end near 0.
#[test]
fn angles_at_the_limits_keep_the_arc() {
    let angles = [
        (-45.0, 45.0),
        (315.0, 45.0),
        (0.0, 45.0),
        (315.0, 360.0),
        (315.0, 0.0),
        (3645.0, 3690.0),
        (10.0, 350.0),
    ];
    let mut cases: Vec<Case> = Vec::new();
    for k in 0..20 {
        let (c, r) = (
            (-4.794 + 1.37 * f64::from(k), -6.484),
            5.35 + 3.77 * f64::from(k),
        );
        cases.extend(angles.into_iter().map(|(s, e)| {
            let at = |deg: f64| {
                let p = arc_point(Point::new(c.0, c.1), r, deg);
                (p.x, p.y)
            };
            Case {
                name: "an arc and its chord",
                prims: vec![arc("OUTLINE", c, r, s, e), line("OUTLINE", at(e), at(s))],
                outer: 0.0,
                hole: 0.0,
                size: (0.0, 0.0),
            }
        }));
    }
    let turns: Vec<f64> = (-24..=24).map(|k| f64::from(k) * 15.0).collect();
    assert_none(&arc_faults(&cases, &turns));
}

fn seg_dist(p: Point, a: Point, b: Point) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 0.0 {
        (((p.x - a.x) * dx + (p.y - a.y) * dy) / l2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (p.x - (a.x + t * dx)).hypot(p.y - (a.y + t * dy))
}

fn dist_to_curve(p: Point, cv: &Curve) -> f64 {
    match *cv {
        Curve::Seg(a, b) => seg_dist(p, a, b),
        Curve::Arc { c, r, start, sweep } => {
            if in_sweep((p.y - c.y).atan2(p.x - c.x).to_degrees(), start, sweep) {
                ((p.x - c.x).hypot(p.y - c.y) - r).abs()
            } else {
                let (a, b) = (arc_point(c, r, start), arc_point(c, r, start + sweep));
                (p.x - a.x)
                    .hypot(p.y - a.y)
                    .min((p.x - b.x).hypot(p.y - b.y))
            }
        }
    }
}

/// The two segments cross at a point inside both.
fn crosses(p1: Point, p2: Point, q1: Point, q2: Point) -> bool {
    let orient =
        |a: Point, b: Point, c: Point| (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    let (d1, d2) = (orient(q1, q2, p1), orient(q1, q2, p2));
    let (d3, d4) = (orient(p1, p2, q1), orient(p1, p2, q2));
    ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
}

#[test]
fn the_tessellated_outline_follows_the_source_and_does_not_cross_itself() {
    let mut bad = Vec::new();
    for c in all_cases() {
        let part = assembled(&c.prims);
        let pts = &part.outer.points;
        let n = pts.len();
        let shift = frame_shift(&part, &curves(&c.prims, Some("OUTLINE")));
        let outline: Vec<Curve> = curves(&c.prims, Some("OUTLINE"))
            .into_iter()
            .map(|cv| shift_curve(cv, shift))
            .collect();
        let lim = CHORD * 1.01 + 1e-9;
        // Each polygon side lies within the chord tolerance of the source outline.
        for i in 0..n {
            let (a, b) = (pts[i], pts[(i + 1) % n]);
            let m = Point::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
            let d = outline
                .iter()
                .map(|cv| dist_to_curve(m, cv))
                .fold(f64::INFINITY, f64::min);
            if d > lim {
                bad.push(format!("{}: side {i} is {d:.5} mm off the source", c.name));
                break;
            }
        }
        // Each sample of the source outline lies within the chord tolerance of the polygon.
        'src: for cv in &outline {
            let samples = match *cv {
                Curve::Seg(a, b) => vec![a, b],
                Curve::Arc { c, r, start, sweep } => sample(c, r, start, sweep),
            };
            for q in samples {
                let d = (0..n)
                    .map(|i| seg_dist(q, pts[i], pts[(i + 1) % n]))
                    .fold(f64::INFINITY, f64::min);
                if d > lim {
                    bad.push(format!(
                        "{}: source point ({:.4}, {:.4}) is {d:.5} mm off the polygon",
                        c.name, q.x, q.y
                    ));
                    break 'src;
                }
            }
        }
        // No two sides that are not neighbours cross.
        'cross: for i in 0..n {
            for j in (i + 2)..n {
                if i == 0 && j == n - 1 {
                    continue;
                }
                if crosses(pts[i], pts[(i + 1) % n], pts[j], pts[(j + 1) % n]) {
                    bad.push(format!("{}: sides {i} and {j} cross", c.name));
                    break 'cross;
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn a_sheet_of_four_placed_parts_reads_back_as_it_was_drawn() {
    let all = all_cases();
    // The slot (case 0), the inner fillet (case 2) and the 270 degree bulge (case 14).
    let source = [&all[0], &all[2], &all[14]];
    let parts: Vec<Part> = source.iter().map(|c| assembled(&c.prims)).collect();
    let placed = [
        (
            0usize,
            Transform {
                reflected: false,
                rotation_deg: 0.0,
                tx: 10.0,
                ty: 10.0,
            },
        ),
        (
            1,
            Transform {
                reflected: true,
                rotation_deg: 0.0,
                tx: 400.0,
                ty: 220.0,
            },
        ),
        (
            2,
            Transform {
                reflected: false,
                rotation_deg: 37.0,
                tx: 10.0,
                ty: 400.0,
            },
        ),
        (
            0,
            Transform {
                reflected: true,
                rotation_deg: 90.0,
                tx: 500.0,
                ty: 400.0,
            },
        ),
    ];
    let layout = SheetLayout {
        placements: placed
            .iter()
            .enumerate()
            .map(|(i, (pi, t))| SheetPlacement {
                part_index: *pi,
                copy_index: i,
                item_id: i as u64,
                transform: *t,
                host: None,
            })
            .collect(),
        strip_width: 0.0,
        utilization: 0.0,
        checked_gap_mm: None,
    };
    let labels: Vec<String> = (0..placed.len()).map(|i| format!("P{i}")).collect();
    let text = export_sheet_dxf(&layout, &parts, &labels, &NestConfig::default());
    let cut = ["OUTLINE".to_string(), "THROUGH".to_string()];
    let back = part::assemble_keeping_layers(
        &dxf::parse(&text).unwrap().primitives,
        &cut,
        &[],
        CHORD,
        part::DEFAULT_JOIN_TOL,
    )
    .unwrap();
    assert!(
        back.open_chains.is_empty(),
        "{} open chains",
        back.open_chains.len()
    );
    assert_eq!(back.parts.len(), placed.len(), "one part per placement");

    let bbox = |pts: &[Point]| {
        let xs = pts.iter().map(|p| p.x);
        let ys = pts.iter().map(|p| p.y);
        (
            xs.clone().fold(f64::INFINITY, f64::min),
            ys.clone().fold(f64::INFINITY, f64::min),
            xs.fold(f64::NEG_INFINITY, f64::max),
            ys.fold(f64::NEG_INFINITY, f64::max),
        )
    };
    // Size (width, height) of a point set.
    let size = |pts: &[Point]| {
        let (x0, y0, x1, y1) = bbox(pts);
        (x1 - x0, y1 - y0)
    };
    // Read-back parts are anchored at their box corner, so the placed parts are compared by size,
    // area and holes, not by position.
    let mut used = vec![false; back.parts.len()];
    let mut bad = Vec::new();
    for (i, (pi, t)) in placed.iter().enumerate() {
        let src = &parts[*pi];
        let case = source[*pi];
        let moved: Vec<Point> = src.outer.points.iter().map(|p| t.apply(*p)).collect();
        let (ew, eh) = size(&moved);
        let tag = format!("placement {i} ({})", case.name);
        // The unused read-back part closest in area and box size.
        let cost = |j: usize| {
            let got = &back.parts[j];
            let (gw, gh) = size(&got.outer.points);
            (got.outer.area.abs() - case.outer).abs() + (gw - ew).abs() + (gh - eh).abs()
        };
        let Some(j) = (0..back.parts.len())
            .filter(|j| !used[*j])
            .min_by(|a, b| cost(*a).total_cmp(&cost(*b)))
        else {
            bad.push(format!("{tag}: no part left"));
            continue;
        };
        used[j] = true;
        let got = &back.parts[j];
        let (gw, gh) = size(&got.outer.points);
        if (gw - ew).abs() > 0.01 || (gh - eh).abs() > 0.01 {
            bad.push(format!(
                "{tag}: box {gw:.3} x {gh:.3}, expected {ew:.3} x {eh:.3}"
            ));
        }
        if (got.outer.area.abs() - case.outer).abs() > 1.0 {
            bad.push(format!(
                "{tag}: area {:.3}, expected {:.3}",
                got.outer.area.abs(),
                case.outer
            ));
        }
        let holes: f64 = got.holes.iter().map(|h| h.area.abs()).sum();
        if got.holes.len() != src.holes.len() || (holes - case.hole).abs() > 0.2 {
            bad.push(format!(
                "{tag}: {} holes with area {holes:.2}, expected {} with {:.2}",
                got.holes.len(),
                src.holes.len(),
                case.hole
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
