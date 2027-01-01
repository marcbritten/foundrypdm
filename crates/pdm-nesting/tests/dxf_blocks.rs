//! The DXF reader places a block as DXF does: p' = R * S * (p - base) + position.
//! Each case draws a shape as a block and directly. The test puts the direct drawing
//! through the formula on sampled points, and compares the result with the reader's output.

#![allow(clippy::unwrap_used)]

use pdm_nesting::dxf::{self, DxfError, Primitive};
use pdm_nesting::geom::Point;
use pdm_nesting::part::{self, Part};

/// Tolerance of the point comparisons, mm.
const TOL: f64 = 1e-9;
/// Chord tolerance of the assembled parts, mm.
const CHORD: f64 = 0.001;

/// One placement step: p' = R(turn) * S * (p - base) + pos, with S = diag(sx, sy).
#[derive(Clone, Copy)]
struct Pl {
    /// Degrees, counter-clockwise.
    turn: f64,
    sx: f64,
    sy: f64,
    base: (f64, f64),
    pos: (f64, f64),
}

impl Pl {
    fn at(turn: f64, sx: f64, sy: f64, pos: (f64, f64)) -> Self {
        Pl {
            turn,
            sx,
            sy,
            base: (0.0, 0.0),
            pos,
        }
    }

    fn apply(&self, p: Point) -> Point {
        let x = (p.x - self.base.0) * self.sx;
        let y = (p.y - self.base.1) * self.sy;
        let (s, c) = self.turn.to_radians().sin_cos();
        Point::new(c * x - s * y + self.pos.0, s * x + c * y + self.pos.1)
    }

    fn mirrored(&self) -> bool {
        self.sx * self.sy < 0.0
    }
}

fn p(x: f64, y: f64) -> Point {
    Point::new(x, y)
}

/// The steps apply from the innermost block outward.
fn map(q: Point, chain: &[Pl]) -> Point {
    chain.iter().fold(q, |r, pl| pl.apply(r))
}

fn chain_mirrored(chain: &[Pl]) -> bool {
    chain.iter().filter(|pl| pl.mirrored()).count() % 2 == 1
}

/// Nine points on an arc, counter-clockwise from `start` over its sweep (end - start, 0 to 360).
fn arc_pts(c: Point, r: f64, start: f64, end: f64) -> Vec<Point> {
    let mut sweep = (end - start).rem_euclid(360.0);
    if sweep == 0.0 {
        sweep = 360.0;
    }
    (0..=8)
        .map(|i| {
            let a = (start + sweep * f64::from(i) / 8.0).to_radians();
            p(c.x + r * a.cos(), c.y + r * a.sin())
        })
        .collect()
}

/// Eight points of a bulge segment from `a` (included) towards `b` (not included).
/// A positive bulge runs counter-clockwise, and it bulges to the right of a -> b.
fn bulge_pts(a: Point, b: Point, bulge: f64) -> Vec<Point> {
    if bulge == 0.0 {
        return vec![a];
    }
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let chord = dx.hypot(dy);
    let mid = p((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
    // Unit right normal of a -> b.
    let right = p(dy / chord, -dx / chord);
    // Signed sagitta: positive bulges to the right.
    let s = bulge * chord / 2.0;
    let r = (chord * chord / 4.0 + s * s) / (2.0 * s.abs());
    // The centre lies on the other side of the chord from the bulge.
    let d = bulge.signum() * (r - s.abs());
    let centre = p(mid.x - right.x * d, mid.y - right.y * d);
    let a0 = (a.y - centre.y).atan2(a.x - centre.x);
    let sweep = 4.0 * bulge.atan();
    (0..8)
        .map(|i| {
            let t = a0 + sweep * f64::from(i) / 8.0;
            p(centre.x + r * t.cos(), centre.y + r * t.sin())
        })
        .collect()
}

/// The sample points of a polyline, segment by segment.
fn poly_pts(points: &[Point], bulges: &[Option<f64>], closed: bool) -> Vec<Point> {
    let n = points.len();
    let segs = if closed { n } else { n - 1 };
    let mut out = Vec::new();
    for i in 0..segs {
        let j = (i + 1) % n;
        let b = bulges.get(i).copied().flatten().unwrap_or(0.0);
        out.extend(bulge_pts(points[i], points[j], b));
    }
    if !closed {
        out.push(points[n - 1]);
    }
    out
}

fn close(a: Point, b: Point, what: &str) {
    assert!(
        (a.x - b.x).abs() <= TOL && (a.y - b.y).abs() <= TOL,
        "{what}: {a:?} != {b:?}"
    );
}

/// Compare the reader's output with the direct drawing put through `chain`.
fn check_same(actual: &[Primitive], direct: &[Primitive], chain: &[Pl], label: &str) {
    assert_eq!(actual.len(), direct.len(), "{label}: primitive count");
    let mirror = chain_mirrored(chain);
    for (k, (a, d)) in actual.iter().zip(direct).enumerate() {
        let what = format!("{label}, primitive {k}");
        match (a, d) {
            (
                Primitive::Line {
                    start: a0, end: a1, ..
                },
                Primitive::Line {
                    start: d0, end: d1, ..
                },
            ) => {
                close(*a0, map(*d0, chain), &what);
                close(*a1, map(*d1, chain), &what);
            }
            (Primitive::Point { pos: a0, .. }, Primitive::Point { pos: d0, .. }) => {
                close(*a0, map(*d0, chain), &what);
            }
            (
                Primitive::Arc {
                    center,
                    radius,
                    start_deg,
                    end_deg,
                    ..
                },
                Primitive::Arc {
                    center: dc,
                    radius: dr,
                    start_deg: ds,
                    end_deg: de,
                    ..
                },
            ) => {
                // A mirrored arc runs the other way, so its direct samples come back in reverse.
                let want: Vec<Point> = arc_pts(*dc, *dr, *ds, *de)
                    .into_iter()
                    .map(|q| map(q, chain))
                    .collect();
                let want: Vec<Point> = if mirror {
                    want.into_iter().rev().collect()
                } else {
                    want
                };
                let got = arc_pts(*center, *radius, *start_deg, *end_deg);
                assert_eq!(got.len(), want.len());
                for (g, w) in got.iter().zip(&want) {
                    close(*g, *w, &what);
                }
            }
            (
                Primitive::Circle { center, radius, .. },
                Primitive::Circle {
                    center: dc,
                    radius: dr,
                    ..
                },
            ) => {
                close(*center, map(*dc, chain), &what);
                let k: f64 = chain.iter().map(|pl| pl.sx.abs()).product();
                assert!((*radius - *dr * k).abs() <= TOL, "{what}: radius");
                for q in arc_pts(*dc, *dr, 0.0, 360.0) {
                    let m = map(q, chain);
                    let dist = (m.x - center.x).hypot(m.y - center.y);
                    assert!(
                        (dist - *radius).abs() <= TOL,
                        "{what}: point off the circle"
                    );
                }
            }
            (
                Primitive::Polyline {
                    points,
                    bulges,
                    closed,
                    ..
                },
                Primitive::Polyline {
                    points: dp,
                    bulges: db,
                    closed: dclosed,
                    ..
                },
            ) => {
                assert_eq!(closed, dclosed, "{what}: closed flag");
                let want: Vec<Point> = poly_pts(dp, db, *dclosed)
                    .into_iter()
                    .map(|q| map(q, chain))
                    .collect();
                let got = poly_pts(points, bulges, *closed);
                assert_eq!(got.len(), want.len(), "{what}: sample count");
                for (g, w) in got.iter().zip(&want) {
                    close(*g, *w, &what);
                }
            }
            _ => panic!("{what}: kinds differ: {a:?} / {d:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// DXF text
// ---------------------------------------------------------------------------

fn file(blocks: &str, ents: &str) -> String {
    format!(
        "0\nSECTION\n2\nBLOCKS\n{blocks}0\nENDSEC\n0\nSECTION\n2\nENTITIES\n{ents}0\nENDSEC\n0\nEOF\n"
    )
}

fn block_def(name: &str, base: (f64, f64), body: &str) -> String {
    format!(
        "0\nBLOCK\n8\n0\n2\n{name}\n10\n{}\n20\n{}\n{body}0\nENDBLK\n",
        base.0, base.1
    )
}

/// An INSERT with turn (code 50), scales (41, 42) and any extra codes.
fn insert(name: &str, pos: (f64, f64), turn: f64, sx: f64, sy: f64, extra: &str) -> String {
    format!(
        "0\nINSERT\n8\n0\n2\n{name}\n10\n{}\n20\n{}\n41\n{sx}\n42\n{sy}\n50\n{turn}\n{extra}",
        pos.0, pos.1
    )
}

/// Shapes on layer cut, in their own coordinates.
fn shape(name: &str) -> String {
    match name {
        // A slot of 100 x 20: two lines and two half circles of radius 10.
        "slot" => "0\nLINE\n8\ncut\n10\n10\n20\n10\n11\n90\n21\n10\n\
                   0\nLINE\n8\ncut\n10\n90\n20\n-10\n11\n10\n21\n-10\n\
                   0\nARC\n8\ncut\n10\n90\n20\n0\n40\n10\n50\n-90\n51\n90\n\
                   0\nARC\n8\ncut\n10\n10\n20\n0\n40\n10\n50\n90\n51\n270\n"
            .into(),
        // A D: a half circle of radius 20 on the right, closed by a line.
        "d" => "0\nARC\n8\ncut\n10\n0\n20\n0\n40\n20\n50\n-90\n51\n90\n\
                0\nLINE\n8\ncut\n10\n0\n20\n20\n11\n0\n21\n-20\n"
            .into(),
        // A closed polyline with bulges of 0.5 and -0.4.
        "poly" => "0\nLWPOLYLINE\n8\ncut\n90\n4\n70\n1\n\
                   10\n0\n20\n0\n\
                   10\n50\n20\n0\n42\n0.5\n\
                   10\n50\n20\n30\n\
                   10\n0\n20\n30\n42\n-0.4\n"
            .into(),
        // A circle of radius 8, off the centre.
        "circle" => "0\nCIRCLE\n8\ncut\n10\n30\n20\n5\n40\n8\n".into(),
        // One straight line.
        "line" => "0\nLINE\n8\ncut\n10\n0\n20\n0\n11\n10\n21\n5\n".into(),
        other => panic!("no shape {other}"),
    }
}

fn direct(name: &str) -> Vec<Primitive> {
    dxf::parse(&file("", &shape(name))).unwrap().primitives
}

fn placements() -> Vec<(&'static str, Pl)> {
    vec![
        ("no placement", Pl::at(0.0, 1.0, 1.0, (0.0, 0.0))),
        ("turn 30", Pl::at(30.0, 1.0, 1.0, (40.0, 60.0))),
        ("turn 90", Pl::at(90.0, 1.0, 1.0, (40.0, 60.0))),
        ("turn -120", Pl::at(-120.0, 1.0, 1.0, (40.0, 60.0))),
        ("scale 2", Pl::at(0.0, 2.0, 2.0, (-30.0, 10.0))),
        ("mirror x", Pl::at(0.0, -1.0, 1.0, (40.0, 60.0))),
        ("mirror y", Pl::at(0.0, 1.0, -1.0, (40.0, 60.0))),
        ("both (half turn)", Pl::at(0.0, -1.0, -1.0, (40.0, 60.0))),
        (
            "mirror x with turn 30",
            Pl::at(30.0, -1.0, 1.0, (40.0, 60.0)),
        ),
    ]
}

const SHAPES: [&str; 4] = ["slot", "d", "poly", "circle"];

// ---------------------------------------------------------------------------
// 1. A block drawn with a placement equals the direct drawing
// ---------------------------------------------------------------------------

#[test]
fn every_block_placement_matches_the_direct_drawing() {
    for name in SHAPES {
        for (label, pl) in placements() {
            let blocks = block_def("B", (0.0, 0.0), &shape(name));
            let ents = insert("B", (pl.pos.0, pl.pos.1), pl.turn, pl.sx, pl.sy, "");
            let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
            check_same(&got, &direct(name), &[pl], &format!("{name}, {label}"));
        }
    }
}

#[test]
fn a_base_point_that_is_not_zero_is_taken_off_the_block() {
    for name in SHAPES {
        // The base (5, -3) is at the insertion point (100, 50) after the placement.
        let base = (5.0, -3.0);
        let pl = Pl {
            base,
            ..Pl::at(30.0, -1.0, 1.0, (100.0, 50.0))
        };
        let blocks = block_def("B", base, &shape(name));
        let ents = insert("B", (100.0, 50.0), 30.0, -1.0, 1.0, "");
        let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
        check_same(&got, &direct(name), &[pl], &format!("{name}, base point"));
    }
}

#[test]
fn a_block_in_a_block_with_two_turns_matches_the_direct_drawing() {
    for name in SHAPES {
        // Inner: A turned 30 degrees, at (10, 5). Outer: B turned 60 degrees, base (2, 1), at (100, -20).
        let inner = Pl::at(30.0, 1.0, 1.0, (10.0, 5.0));
        let outer = Pl {
            base: (2.0, 1.0),
            ..Pl::at(60.0, 1.0, 1.0, (100.0, -20.0))
        };
        let blocks = block_def("A", (0.0, 0.0), &shape(name))
            + &block_def(
                "B",
                (2.0, 1.0),
                &insert("A", (10.0, 5.0), 30.0, 1.0, 1.0, ""),
            );
        let ents = insert("B", (100.0, -20.0), 60.0, 1.0, 1.0, "");
        let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
        check_same(
            &got,
            &direct(name),
            &[inner, outer],
            &format!("{name}, two turns"),
        );

        // The same with a mirror inside and a turn of -45 degrees outside.
        let inner = Pl::at(30.0, -1.0, 1.0, (10.0, 5.0));
        let outer = Pl {
            base: (2.0, 1.0),
            ..Pl::at(-45.0, 1.0, 1.0, (100.0, -20.0))
        };
        let blocks = block_def("A", (0.0, 0.0), &shape(name))
            + &block_def(
                "B",
                (2.0, 1.0),
                &insert("A", (10.0, 5.0), 30.0, -1.0, 1.0, ""),
            );
        let ents = insert("B", (100.0, -20.0), -45.0, 1.0, 1.0, "");
        let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
        check_same(
            &got,
            &direct(name),
            &[inner, outer],
            &format!("{name}, mirror inside"),
        );
    }
}

// ---------------------------------------------------------------------------
// 2. Extrusion 0,0,-1 gives the same part as the plain drawing
// ---------------------------------------------------------------------------

const OUTLINE: &str = "OUTLINE";
const THROUGH: &str = "THROUGH";
const EXT: &str = "210\n0\n220\n0\n230\n-1\n";

fn line_e(layer: &str, a: (f64, f64), b: (f64, f64)) -> String {
    format!(
        "0\nLINE\n8\n{layer}\n10\n{}\n20\n{}\n11\n{}\n21\n{}\n",
        a.0, a.1, b.0, b.1
    )
}

fn rect_e(layer: &str, x0: f64, y0: f64, x1: f64, y1: f64) -> String {
    line_e(layer, (x0, y0), (x1, y0))
        + &line_e(layer, (x1, y0), (x1, y1))
        + &line_e(layer, (x1, y1), (x0, y1))
        + &line_e(layer, (x0, y1), (x0, y0))
}

fn arc_e(layer: &str, c: (f64, f64), r: f64, s: f64, e: f64, ext: bool) -> String {
    format!(
        "0\nARC\n8\n{layer}\n10\n{}\n20\n{}\n40\n{r}\n{}50\n{s}\n51\n{e}\n",
        c.0,
        c.1,
        if ext { EXT } else { "" }
    )
}

fn circle_e(layer: &str, c: (f64, f64), r: f64, ext: bool) -> String {
    format!(
        "0\nCIRCLE\n8\n{layer}\n10\n{}\n20\n{}\n40\n{r}\n{}",
        c.0,
        c.1,
        if ext { EXT } else { "" }
    )
}

/// A closed LWPOLYLINE of (x, y, bulge) vertices. A bulge of 0 is no bulge.
fn lw_e(layer: &str, v: &[(f64, f64, f64)], ext: bool) -> String {
    let mut s = format!("0\nLWPOLYLINE\n8\n{layer}\n90\n{}\n70\n1\n", v.len());
    for (x, y, b) in v {
        s += &format!("10\n{x}\n20\n{y}\n");
        if *b != 0.0 {
            s += &format!("42\n{b}\n");
        }
    }
    if ext {
        s += EXT;
    }
    s
}

fn assembled_one(text: &str) -> Part {
    let prims = dxf::parse(text).unwrap().primitives;
    let cut = [OUTLINE.to_string(), THROUGH.to_string()];
    let mut a =
        part::assemble_keeping_layers(&prims, &cut, &[], CHORD, part::DEFAULT_JOIN_TOL).unwrap();
    assert!(
        a.open_chains.is_empty(),
        "{} open chains",
        a.open_chains.len()
    );
    assert_eq!(a.parts.len(), 1, "one part");
    a.parts.pop().unwrap()
}

fn assert_same_part(plain: &str, ext: &str, label: &str) {
    let a = assembled_one(&file("", plain));
    let b = assembled_one(&file("", ext));
    assert!(
        (a.area - b.area).abs() < 1e-6,
        "{label}: area {} vs {}",
        a.area,
        b.area
    );
    let (ba, bb) = (a.bbox(), b.bbox());
    assert!(
        (ba.min_x - bb.min_x).abs() < TOL && (ba.max_x - bb.max_x).abs() < TOL,
        "{label}: box x"
    );
    assert!(
        (ba.min_y - bb.min_y).abs() < TOL && (ba.max_y - bb.max_y).abs() < TOL,
        "{label}: box y"
    );
    // The same outline at the same place, not only one of the same size.
    for (one, other, how) in [(&a, &b, "missing"), (&b, &a, "extra")] {
        for p in &one.outer.points {
            let near = other
                .outer
                .points
                .iter()
                .any(|q| (p.x - q.x).hypot(p.y - q.y) < 1e-6);
            assert!(
                near,
                "{label}: outline point ({:.3}, {:.3}) is {how}",
                p.x, p.y
            );
        }
    }
    // Each hole at its place.
    assert_eq!(a.holes.len(), b.holes.len(), "{label}: holes");
    for h in &a.holes {
        let near = b.holes.iter().any(|g| {
            (h.bbox.min_x - g.bbox.min_x).abs() < 1e-6
                && (h.bbox.min_y - g.bbox.min_y).abs() < 1e-6
                && (h.area.abs() - g.area.abs()).abs() < 1e-6
        });
        assert!(
            near,
            "{label}: no hole at ({:.3}, {:.3})",
            h.bbox.min_x, h.bbox.min_y
        );
    }
}

#[test]
fn extrusion_minus_z_gives_the_plain_part_e_cases() {
    // A plate with a D-shaped cut. The cut is written with x negated and the extrusion -Z.
    let plain = rect_e(OUTLINE, 0.0, 0.0, 300.0, 200.0)
        + &line_e(THROUGH, (100.0, 120.0), (100.0, 80.0))
        + &arc_e(THROUGH, (100.0, 100.0), 20.0, 270.0, 90.0, false);
    let ext = rect_e(OUTLINE, 0.0, 0.0, 300.0, 200.0)
        + &line_e(THROUGH, (100.0, 120.0), (100.0, 80.0))
        + &arc_e(THROUGH, (-100.0, 100.0), 20.0, 90.0, 270.0, true);
    assert_same_part(&plain, &ext, "e");
}

#[test]
fn extrusion_minus_z_gives_the_plain_part_e2_cases() {
    let plain = rect_e(OUTLINE, -150.0, -100.0, 150.0, 100.0)
        + &circle_e(THROUGH, (100.0, 50.0), 10.0, false);
    let ext = rect_e(OUTLINE, -150.0, -100.0, 150.0, 100.0)
        + &circle_e(THROUGH, (-100.0, 50.0), 10.0, true);
    assert_same_part(&plain, &ext, "e2");
}

#[test]
fn extrusion_minus_z_gives_the_plain_part_e3_cases() {
    // An L with a bulge on its top edge, so that a mirror image is another shape. The ext copy
    // negates x and the bulge.
    let plain_v = [
        (0.0, 0.0, 0.0),
        (300.0, 0.0, 0.0),
        (300.0, 80.0, 0.0),
        (100.0, 80.0, 0.0),
        (100.0, 200.0, 0.5),
        (0.0, 200.0, 0.0),
    ];
    let ext_v: Vec<(f64, f64, f64)> = plain_v.iter().map(|(x, y, b)| (-x, *y, -b)).collect();
    let plain = lw_e(OUTLINE, &plain_v, false) + &circle_e(THROUGH, (50.0, 150.0), 10.0, false);
    let ext = lw_e(OUTLINE, &ext_v, true) + &circle_e(THROUGH, (-50.0, 150.0), 10.0, true);
    assert_same_part(&plain, &ext, "e3");
}

#[test]
fn an_arc_over_zero_degrees_with_extrusion_minus_z_is_the_plain_arc() {
    // Plain: 350 to 20 degrees, counter-clockwise. Stored mirror: 160 to -170 (180 - end, 180 - start).
    let plain = dxf::parse(&file(
        "",
        &arc_e("THROUGH", (0.0, 0.0), 30.0, 350.0, 20.0, false),
    ))
    .unwrap()
    .primitives;
    let ext = dxf::parse(&file(
        "",
        &arc_e("THROUGH", (0.0, 0.0), 30.0, 160.0, -170.0, true),
    ))
    .unwrap()
    .primitives;
    check_same(&ext, &plain, &[], "arc over zero");
}

#[test]
fn an_insert_with_extrusion_minus_z_mirrors_the_placed_block() {
    for name in ["d", "poly", "slot"] {
        let blocks = block_def("B", (0.0, 0.0), &shape(name));
        let ents = insert("B", (10.0, 0.0), 30.0, 1.0, 1.0, "230\n-1\n");
        let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
        // The placed block, then a mirror in x of the whole drawing.
        let chain = [
            Pl::at(30.0, 1.0, 1.0, (10.0, 0.0)),
            Pl::at(0.0, -1.0, 1.0, (0.0, 0.0)),
        ];
        check_same(
            &got,
            &direct(name),
            &chain,
            &format!("{name}, insert extrusion"),
        );
    }
}

#[test]
fn a_plain_z_value_changes_nothing() {
    // Elevation 5 (code 30) and thickness (code 39) do not change the drawing seen from above.
    let with_z = dxf::parse(&file(
        "",
        "0\nARC\n8\ncut\n10\n1\n20\n2\n30\n5\n40\n3\n50\n10\n51\n100\n39\n4\n",
    ))
    .unwrap();
    let without = dxf::parse(&file(
        "",
        "0\nARC\n8\ncut\n10\n1\n20\n2\n40\n3\n50\n10\n51\n100\n",
    ))
    .unwrap();
    assert_eq!(with_z.primitives, without.primitives);
}

#[test]
fn an_insert_turn_is_read_from_code_50_not_51() {
    // Only code 51 is present. DXF has no turn there, so the block keeps its place.
    let blocks = block_def("B", (0.0, 0.0), &shape("line"));
    let ents = "0\nINSERT\n8\n0\n2\nB\n10\n0\n20\n0\n41\n1\n42\n1\n51\n90\n";
    let got = dxf::parse(&file(&blocks, ents)).unwrap().primitives;
    check_same(
        &got,
        &direct("line"),
        &[Pl::at(0.0, 1.0, 1.0, (0.0, 0.0))],
        "code 51 only",
    );
}

// ---------------------------------------------------------------------------
// 3. Refusals
// ---------------------------------------------------------------------------

#[test]
fn two_scales_refuse_a_block_with_an_arc_circle_or_bulge() {
    for name in ["slot", "d", "circle", "poly"] {
        let blocks = block_def("B", (0.0, 0.0), &shape(name));
        let ents = insert("B", (0.0, 0.0), 0.0, 2.0, 1.0, "");
        let err = dxf::parse(&file(&blocks, &ents)).unwrap_err();
        assert_eq!(err, DxfError::MixedScales { block: "B".into() }, "{name}");
        assert_eq!(
            err.to_string(),
            "block 'B' is inserted with two different scales, so its arcs are no circles any more"
        );
    }
}

#[test]
fn two_scales_still_place_lines_and_points() {
    let blocks = block_def("B", (0.0, 0.0), &shape("line"));
    let ents = insert("B", (5.0, 1.0), 0.0, 2.0, 1.0, "");
    let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
    check_same(
        &got,
        &direct("line"),
        &[Pl::at(0.0, 2.0, 1.0, (5.0, 1.0))],
        "two scales, line",
    );
}

#[test]
fn two_scales_in_an_inner_block_name_the_inner_block() {
    // The outer block is uniform. The arc fails in the block that has the two scales.
    let blocks = block_def("A", (0.0, 0.0), &shape("d"))
        + &block_def("B", (0.0, 0.0), &insert("A", (0.0, 0.0), 0.0, 2.0, 1.0, ""));
    let ents = insert("B", (0.0, 0.0), 30.0, 1.0, 1.0, "");
    let err = dxf::parse(&file(&blocks, &ents)).unwrap_err();
    assert_eq!(err, DxfError::MixedScales { block: "A".into() });
}

#[test]
fn rows_or_columns_above_one_are_refused() {
    for (extra, columns, rows) in [
        ("71\n2\n", 1, 2),
        ("70\n3\n", 3, 1),
        ("70\n3\n71\n2\n", 3, 2),
    ] {
        let blocks = block_def("TAB", (0.0, 0.0), &shape("line"));
        let ents = insert("TAB", (0.0, 0.0), 0.0, 1.0, 1.0, extra);
        let err = dxf::parse(&file(&blocks, &ents)).unwrap_err();
        let want = DxfError::BlockArray {
            block: "TAB".into(),
            layer: "0".into(),
            columns,
            rows,
        };
        assert_eq!(err, want, "{extra}");
        assert_eq!(
            err.to_string(),
            format!(
                "block 'TAB' is inserted on layer '0' with {columns} columns and {rows} rows: insert each copy on its own"
            )
        );
    }
}

#[test]
fn a_tilted_extrusion_is_refused() {
    let cases = [
        (
            "ARC",
            "0\nARC\n8\ncut\n10\n0\n20\n0\n40\n5\n50\n0\n51\n90\n210\n0.6\n",
        ),
        (
            "CIRCLE",
            "0\nCIRCLE\n8\ncut\n10\n0\n20\n0\n40\n5\n220\n0.1\n",
        ),
        (
            "LWPOLYLINE",
            "0\nLWPOLYLINE\n8\ncut\n90\n2\n70\n0\n10\n0\n20\n0\n10\n5\n20\n0\n230\n0.5\n",
        ),
        (
            "ELLIPSE",
            "0\nELLIPSE\n8\ncut\n10\n0\n20\n0\n11\n30\n21\n0\n40\n0.5\n41\n0\n42\n6.283185307179586\n210\n0.5\n220\n0\n230\n0.866\n",
        ),
    ];
    for (kind, ent) in cases {
        let err = dxf::parse(&file("", ent)).unwrap_err();
        assert!(
            matches!(&err, DxfError::UnsupportedExtrusion { kind: k, layer, block: None } if k == kind && layer == "cut"),
            "{kind}: {err:?}"
        );
        assert!(err.to_string().contains(kind), "{err}");
    }
    // A tilted extrusion on an INSERT names the INSERT.
    let blocks = block_def("B", (0.0, 0.0), &shape("line"));
    let ents = insert("B", (0.0, 0.0), 0.0, 1.0, 1.0, "220\n0.1\n");
    let err = dxf::parse(&file(&blocks, &ents)).unwrap_err();
    assert!(
        matches!(&err, DxfError::UnsupportedExtrusion { kind, .. } if kind == "INSERT"),
        "{err:?}"
    );
}

#[test]
fn a_tilted_extrusion_inside_a_block_names_the_block() {
    let blocks = block_def(
        "B",
        (0.0, 0.0),
        "0\nCIRCLE\n8\ncut\n10\n0\n20\n0\n40\n5\n230\n0.5\n",
    );
    let ents = insert("B", (0.0, 0.0), 0.0, 1.0, 1.0, "");
    let err = dxf::parse(&file(&blocks, &ents)).unwrap_err();
    assert!(
        matches!(&err, DxfError::UnsupportedExtrusion { kind, block: Some(b), .. } if kind == "CIRCLE" && b == "B"),
        "{err:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. POLYLINE with VERTEX rows (DXF R12)
// ---------------------------------------------------------------------------

/// Four vertices of the poly shape: (x, y, bulge, vertex flags). A bulge of 0 is none.
fn poly_verts() -> [(f64, f64, f64, i32); 4] {
    [
        (0.0, 0.0, 0.0, 0),
        (50.0, 0.0, 0.5, 0),
        (50.0, 30.0, 0.0, 0),
        (0.0, 30.0, -0.4, 0),
    ]
}

/// A POLYLINE with VERTEX rows, group 70 flags `flags`, and SEQEND.
fn polyline_e(layer: &str, verts: &[(f64, f64, f64, i32)], flags: i32, ext: bool) -> String {
    let mut s = format!("0\nPOLYLINE\n8\n{layer}\n66\n1\n70\n{flags}\n");
    if ext {
        s += EXT;
    }
    for (x, y, b, vf) in verts {
        s += &format!("0\nVERTEX\n8\n{layer}\n10\n{x}\n20\n{y}\n70\n{vf}\n");
        if *b != 0.0 {
            s += &format!("42\n{b}\n");
        }
    }
    s += &format!("0\nSEQEND\n8\n{layer}\n");
    s
}

#[test]
fn polyline_matches_the_lwpolyline_directly() {
    let got = dxf::parse(&file("", &polyline_e("cut", &poly_verts(), 1, false)))
        .unwrap()
        .primitives;
    check_same(&got, &direct("poly"), &[], "polyline, direct");
}

#[test]
fn polyline_in_a_block_matches_with_every_placement() {
    for (label, pl) in placements() {
        let blocks = block_def("B", (0.0, 0.0), &polyline_e("cut", &poly_verts(), 1, false));
        let ents = insert("B", pl.pos, pl.turn, pl.sx, pl.sy, "");
        let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
        check_same(&got, &direct("poly"), &[pl], &format!("polyline, {label}"));
    }
}

#[test]
fn polyline_with_extrusion_minus_z_is_the_plain_polyline() {
    // Stored mirror in x: x negated, and the bulges of the mirror change sign.
    let verts = [
        (0.0, 0.0, 0.0, 0),
        (-50.0, 0.0, -0.5, 0),
        (-50.0, 30.0, 0.0, 0),
        (0.0, 30.0, 0.4, 0),
    ];
    let got = dxf::parse(&file("", &polyline_e("cut", &verts, 1, true)))
        .unwrap()
        .primitives;
    check_same(&got, &direct("poly"), &[], "polyline, extrusion -Z");
}

#[test]
fn open_polyline_closed_by_a_line_is_the_closed_one() {
    let rect = [
        (0.0, 0.0, 0.0, 0),
        (100.0, 0.0, 0.0, 0),
        (100.0, 50.0, 0.0, 0),
        (0.0, 50.0, 0.0, 0),
    ];
    let closed = polyline_e("OUTLINE", &rect, 1, false);
    let open = polyline_e("OUTLINE", &rect, 0, false) + &line_e("OUTLINE", (0.0, 50.0), (0.0, 0.0));
    let got = dxf::parse(&file("", &polyline_e("OUTLINE", &rect, 0, false)))
        .unwrap()
        .primitives;
    assert!(matches!(got[0], Primitive::Polyline { closed: false, .. }));
    assert_same_part(&closed, &open, "open polyline closed by a line");
}

#[test]
fn an_open_polyline_that_returns_to_its_start_is_the_closed_one() {
    // Old exporters write the first point again and set no closed flag. The last side has a bulge.
    let q = (std::f64::consts::PI / 8.0).tan();
    let plate = [
        (0.0, 30.0, q, 0),
        (30.0, 0.0, 0.0, 0),
        (100.0, 0.0, 0.0, 0),
        (100.0, 50.0, 0.0, 0),
        (0.0, 50.0, 0.0, 0),
    ];
    let mut again = plate.to_vec();
    again.push((0.0, 30.0, 0.0, 0));
    let lw: Vec<(f64, f64, f64)> = plate.iter().map(|(x, y, b, _)| (*x, *y, *b)).collect();
    let closed = lw_e("OUTLINE", &lw, false);
    let open = polyline_e("OUTLINE", &again, 0, false);
    assert_same_part(&closed, &open, "open polyline back at its start");
}

#[test]
fn a_first_point_that_is_written_twice_with_its_arc_changes_nothing() {
    // A closed outline whose last row is the first one again, with the same bulge.
    let q = (std::f64::consts::PI / 8.0).tan();
    let plate = [
        (0.0, 30.0, q, 0),
        (30.0, 0.0, 0.0, 0),
        (100.0, 0.0, 0.0, 0),
        (100.0, 50.0, 0.0, 0),
        (0.0, 50.0, 0.0, 0),
    ];
    let mut twice = plate.to_vec();
    twice.push(plate[0]);
    let once = polyline_e("OUTLINE", &plate, 1, false);
    let twice = polyline_e("OUTLINE", &twice, 1, false);
    assert_same_part(&once, &twice, "first point written twice");
}

#[test]
fn spline_control_vertices_are_left_out() {
    let mut verts = poly_verts().to_vec();
    verts.push((25.0, 10.0, 0.0, 16));
    let got = dxf::parse(&file("", &polyline_e("cut", &verts, 1, false)))
        .unwrap()
        .primitives;
    assert_eq!(got.len(), 1);
    check_same(&got, &direct("poly"), &[], "spline control vertex");
}

#[test]
fn a_mesh_is_refused() {
    for flags in [16, 64, 17] {
        let err =
            dxf::parse(&file("", &polyline_e("cut", &poly_verts(), flags, false))).unwrap_err();
        assert!(
            matches!(&err, DxfError::UnsupportedEntity { kind, .. } if kind == "POLYLINE"),
            "flags {flags}: {err:?}"
        );
    }
}

#[test]
fn a_vertex_without_coordinates_is_refused() {
    let text = "0\nPOLYLINE\n8\ncut\n66\n1\n70\n0\n\
         0\nVERTEX\n8\ncut\n10\n0\n20\n0\n\
         0\nVERTEX\n8\ncut\n20\n5\n\
         0\nVERTEX\n8\ncut\n10\n5\n20\n5\n\
         0\nSEQEND\n8\ncut\n";
    let err = dxf::parse(&file("", text)).unwrap_err();
    assert!(
        matches!(&err, DxfError::UnsupportedEntity { kind, .. } if kind == "VERTEX"),
        "{err:?}"
    );
}

#[test]
fn a_three_dimensional_polyline_has_no_bulges() {
    let got = dxf::parse(&file("", &polyline_e("cut", &poly_verts(), 9, false)))
        .unwrap()
        .primitives;
    match &got[0] {
        Primitive::Polyline {
            points,
            bulges,
            closed,
            ..
        } => {
            assert!(*closed);
            assert_eq!(bulges.len(), points.len());
            assert!(bulges.iter().all(Option::is_none));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_three_dimensional_polyline_is_not_mirrored_by_its_extrusion() {
    // Its points are in drawing coordinates. So 0,0,-1 mirrors nothing, and a tilted one is fine.
    let plain = polyline_e("cut", &poly_verts(), 9, false);
    let want = dxf::parse(&file("", &plain)).unwrap().primitives;
    for ext in [EXT, "210\n0.6\n220\n0\n230\n0.8\n"] {
        let text = plain.replacen("70\n9\n", &format!("70\n9\n{ext}"), 1);
        assert!(text.contains(ext));
        let got = dxf::parse(&file("", &text)).unwrap().primitives;
        assert_eq!(got, want);
    }
}

#[test]
fn an_entity_on_layer_0_of_a_block_takes_the_layer_of_the_insert() {
    let on = |layer: &str, ins: &str| ins.replacen("8\n0\n", &format!("8\n{layer}\n"), 1);
    let pocket = rect_e("0", 0.0, 0.0, 60.0, 40.0);
    let hole = circle_e("THROUGH", (90.0, 20.0), 4.0, false);
    let place = |name: &str| insert(name, (100.0, 50.0), 0.0, 1.0, 1.0, "");
    let layers = |blocks: &str, ents: &str| -> Vec<String> {
        let d = dxf::parse(&file(blocks, ents)).unwrap();
        d.primitives.iter().map(Primitive::layer).collect()
    };
    let depth = "DEPTH_6.35";
    // The pocket takes the layer of the INSERT. The hole has its own layer and keeps it.
    let b = block_def("B", (0.0, 0.0), &(pocket.clone() + &hole));
    let want = [depth, depth, depth, depth, "THROUGH"];
    assert_eq!(layers(&b, &on(depth, &place("B"))), want);
    // Through a block in a block: an inner INSERT on layer 0 hands on the outer layer.
    let outer = block_def("A", (0.0, 0.0), &place("B"));
    assert_eq!(layers(&(b.clone() + &outer), &on(depth, &place("A"))), want);
    // An inner INSERT on a layer of its own gives that one.
    let outer = block_def("A", (0.0, 0.0), &on("DEPTH_3", &place("B")));
    let inner = ["DEPTH_3", "DEPTH_3", "DEPTH_3", "DEPTH_3", "THROUGH"];
    assert_eq!(
        layers(&(b.clone() + &outer), &on(depth, &place("A"))),
        inner
    );
    // With the INSERT on layer 0, and outside of a block, layer 0 stays.
    assert_eq!(layers(&b, &place("B"))[0], "0");
    assert_eq!(layers("", &pocket), ["0"; 4]);

    // The nest keeps the depth: the pocket is a blind contour of the part on its router layer.
    let plate = rect_e(OUTLINE, 0.0, 0.0, 300.0, 200.0);
    let d = dxf::parse(&file(&b, &(plate + &on(depth, &place("B"))))).unwrap();
    let cut = [OUTLINE, THROUGH, depth].map(String::from);
    let part = part::assemble_keeping_layers(&d.primitives, &cut, &[], 0.01, 0.01)
        .unwrap()
        .parts
        .pop()
        .unwrap();
    assert!(part.has_blind_features(), "the pocket is blind");
    let mut on_part: Vec<&str> = part.holes.iter().map(|h| h.layer.as_str()).collect();
    on_part.sort_unstable();
    assert_eq!(on_part, [depth, THROUGH]);
}

#[test]
fn a_mirrored_arc_in_a_turned_block_has_a_sweep_in_zero_to_360() {
    // The arc from 350 to 20 degrees is a 30 degree sweep, whatever the placement.
    let blocks = block_def(
        "B",
        (0.0, 0.0),
        "0\nARC\n8\ncut\n10\n0\n20\n0\n40\n30\n50\n350\n51\n20\n",
    );
    let ents = insert("B", (0.0, 0.0), 30.0, -1.0, 1.0, "");
    let got = dxf::parse(&file(&blocks, &ents)).unwrap().primitives;
    match &got[0] {
        Primitive::Arc {
            start_deg, end_deg, ..
        } => {
            let sweep = end_deg - start_deg;
            assert!(sweep > 0.0 && sweep <= 360.0, "{sweep}");
            assert!((sweep - 30.0).abs() < TOL, "{sweep}");
        }
        other => panic!("{other:?}"),
    }
}
