#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `split::straighten`: turned and tilted fixture panels come out upright, with their box
//! at 0,0; synthetic rectangles check the turn itself.

use pdm_agent_solidcraft::split::dxf::{self, Primitive};
use pdm_agent_solidcraft::split::geom::Point;
use pdm_agent_solidcraft::split::straighten::{straighten, straighten_angle, straighten_dxf};

fn flat(name: &str) -> Vec<Primitive> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/split")
        .join(format!("flat-{name}.dxf"));
    dxf::parse(&std::fs::read_to_string(&path).unwrap()).unwrap().primitives
}

/// The exact box of the outline: line ends, polyline vertices, circles by centre and radius,
/// arcs by their ends and the quadrant points within their sweep. Test helper, independent of
/// the code under test.
fn outline_box(prims: &[Primitive]) -> (f64, f64, f64, f64) {
    let mut b = (f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut add = |p: Point| {
        b.0 = b.0.min(p.x);
        b.1 = b.1.min(p.y);
        b.2 = b.2.max(p.x);
        b.3 = b.3.max(p.y);
    };
    for p in prims.iter().filter(|p| p.layer() == "OUTLINE") {
        match p {
            Primitive::Line { start, end, .. } => {
                add(*start);
                add(*end);
            }
            Primitive::Polyline { points, .. } => points.iter().for_each(|q| add(*q)),
            Primitive::Circle { center, radius, .. } => {
                add(Point::new(center.x - radius, center.y - radius));
                add(Point::new(center.x + radius, center.y + radius));
            }
            Primitive::Arc { center, radius, start_deg, end_deg, .. } => {
                let at = |deg: f64| {
                    let r = deg.to_radians();
                    Point::new(center.x + radius * r.cos(), center.y + radius * r.sin())
                };
                add(at(*start_deg));
                add(at(*end_deg));
                let sweep = (end_deg - start_deg).rem_euclid(360.0);
                for q in [0.0, 90.0, 180.0, 270.0] {
                    if (q - start_deg).rem_euclid(360.0) <= sweep {
                        add(at(q));
                    }
                }
            }
            _ => {}
        }
    }
    b
}

fn assert_box(name: &str, prims: &[Primitive], w: f64, h: f64, tol: f64) {
    let (x0, y0, x1, y1) = outline_box(prims);
    assert!(x0.abs() < tol && y0.abs() < tol, "{name}: box starts at ({x0}, {y0})");
    assert!((x1 - w).abs() < tol && (y1 - h).abs() < tol, "{name}: box ends at ({x1}, {y1}), want ({w}, {h})");
}

#[test]
fn the_turn_of_an_upright_rectangle_is_zero_and_of_a_tall_one_ninety() {
    let wide = [Point::new(0.0, 0.0), Point::new(600.0, 0.0), Point::new(600.0, 400.0), Point::new(0.0, 400.0)];
    assert!(straighten_angle(&wide).abs() < 1e-9);
    let tall = [Point::new(0.0, 0.0), Point::new(400.0, 0.0), Point::new(400.0, 600.0), Point::new(0.0, 600.0)];
    assert!((straighten_angle(&tall) - 90.0).abs() < 1e-9);
}

#[test]
fn the_turn_undoes_a_known_turn() {
    for deg in [7.0_f64, 30.0, 45.0, 89.0, 123.0, 170.0] {
        let r = deg.to_radians();
        let turn = |x: f64, y: f64| Point::new(x * r.cos() - y * r.sin(), x * r.sin() + y * r.cos());
        let pts = [turn(0.0, 0.0), turn(600.0, 0.0), turn(600.0, 400.0), turn(0.0, 400.0)];
        let a = straighten_angle(&pts);
        assert!((0.0..180.0).contains(&a), "{deg}: {a} in [0, 180)");
        // Turning by `a` undoes `deg` up to a half turn.
        let back = (deg + a).rem_euclid(180.0);
        assert!(back < 1e-6 || (180.0 - back) < 1e-6, "{deg}: turned back by {a} leaves {back}");
    }
}

#[test]
fn a_square_turns_less_than_a_quarter_and_too_few_points_do_not_turn() {
    let r = 20.0_f64.to_radians();
    let turn = |x: f64, y: f64| Point::new(x * r.cos() - y * r.sin(), x * r.sin() + y * r.cos());
    let sq = [turn(0.0, 0.0), turn(100.0, 0.0), turn(100.0, 100.0), turn(0.0, 100.0)];
    let a = straighten_angle(&sq);
    assert!((0.0..90.0).contains(&a), "{a}");
    assert!(((20.0 + a).rem_euclid(90.0)).min(90.0 - (20.0 + a).rem_euclid(90.0)) < 1e-6, "{a}");
    assert_eq!(straighten_angle(&[]), 0.0);
    assert_eq!(straighten_angle(&[Point::new(3.0, 4.0)]), 0.0);
}

#[test]
fn turned_and_tilted_panels_come_out_upright() {
    for name in ["shelf", "shelf_copy", "shelf_turned90", "angled30", "tilted37", "holed"] {
        assert_box(name, &straighten(&flat(name)), 600.0, 400.0, 1e-6);
    }
    assert_box("door_copy", &straighten(&flat("door_copy")), 500.0, 300.0, 1e-6);
    assert_box("strip", &straighten(&flat("strip")), 600.0, 28.575, 1e-6);
}

#[test]
fn a_round_corner_counts_by_its_real_extent() {
    // 500 x 300 with one corner rounded (r 40): the box is still 500 x 300.
    for name in ["round", "round_turned23", "round_mirror"] {
        assert_box(name, &straighten(&flat(name)), 500.0, 300.0, 1e-4);
    }
}

#[test]
fn straightening_keeps_layers_kinds_and_order() {
    for name in ["round_turned23", "holed", "top_pocket"] {
        let before = flat(name);
        let after = straighten(&before);
        assert_eq!(before.len(), after.len(), "{name}");
        for (a, b) in before.iter().zip(&after) {
            assert_eq!(a.layer(), b.layer(), "{name}");
            assert_eq!(std::mem::discriminant(a), std::mem::discriminant(b), "{name}");
        }
    }
}

#[test]
fn a_turned_arc_keeps_its_radius_and_sweep() {
    let before = flat("round_turned23");
    let after = straighten(&before);
    for (a, b) in before.iter().zip(&after) {
        match (a, b) {
            (Primitive::Arc { radius: r1, start_deg: s1, end_deg: e1, .. }, Primitive::Arc { radius: r2, start_deg: s2, end_deg: e2, .. }) => {
                assert!((r1 - r2).abs() < 1e-9);
                let sweep1 = (e1 - s1).rem_euclid(360.0);
                let sweep2 = (e2 - s2).rem_euclid(360.0);
                assert!((sweep1 - sweep2).abs() < 1e-6, "sweep {sweep1} became {sweep2}");
                assert!((0.0..360.0).contains(s2) && (0.0..360.0).contains(e2), "angles {s2}, {e2} in [0, 360)");
            }
            (Primitive::Circle { radius: r1, .. }, Primitive::Circle { radius: r2, .. }) => assert!((r1 - r2).abs() < 1e-9),
            _ => {}
        }
    }
}

#[test]
fn straightening_twice_changes_nothing() {
    for name in ["angled30", "round_turned23", "tilted37"] {
        let once = straighten(&flat(name));
        let twice = straighten(&once);
        let (a, b) = (outline_box(&once), outline_box(&twice));
        assert!((a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6 && (a.2 - b.2).abs() < 1e-6 && (a.3 - b.3).abs() < 1e-6, "{name}: {a:?} vs {b:?}");
    }
}

#[test]
fn a_straightened_dxf_reads_back_with_its_layers() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/split/flat-round_turned23.dxf");
    let text = straighten_dxf(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let back = dxf::parse(&text).unwrap();
    let mut layers: Vec<String> = back.primitives.iter().map(Primitive::layer).collect();
    layers.sort();
    layers.dedup();
    assert_eq!(layers, ["CUT", "OUTLINE", "POCKET_TOP_Z12.650000_TO_19.000000_MM"]);
    assert_eq!(back.units, dxf::Unit::Mm);
    assert_box("round_turned23 via DXF", &back.primitives, 500.0, 300.0, 1e-4);
}

#[test]
fn a_flat_without_an_outline_layer_uses_all_its_geometry() {
    let prims = vec![
        Primitive::Line { layer: "CUT".into(), start: Point::new(10.0, 10.0), end: Point::new(10.0, 210.0) },
        Primitive::Line { layer: "CUT".into(), start: Point::new(10.0, 210.0), end: Point::new(60.0, 210.0) },
    ];
    let out = straighten(&prims);
    // 200 tall and 50 wide: turned a quarter, so the 200 side lies along X, and moved to 0,0.
    let xs: Vec<f64> = out.iter().flat_map(|p| match p { Primitive::Line { start, end, .. } => vec![start.x, end.x], _ => vec![] }).collect();
    let ys: Vec<f64> = out.iter().flat_map(|p| match p { Primitive::Line { start, end, .. } => vec![start.y, end.y], _ => vec![] }).collect();
    let (x0, x1) = xs.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| (a.min(*v), b.max(*v)));
    let (y0, y1) = ys.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| (a.min(*v), b.max(*v)));
    assert!(x0.abs() < 1e-9 && y0.abs() < 1e-9, "starts at ({x0}, {y0})");
    assert!((x1 - 200.0).abs() < 1e-9 && (y1 - 50.0).abs() < 1e-9, "ends at ({x1}, {y1})");
}
