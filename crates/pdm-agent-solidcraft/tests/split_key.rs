#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `split::part_key` on synthetic, already straight flats: what makes two flats the same
//! part, mirror pairs, and grouping.

use pdm_agent_solidcraft::split::dxf::Primitive;
use pdm_agent_solidcraft::split::geom::Point;
use pdm_agent_solidcraft::split::part_key::{
    FeatureClass, PART_TOLERANCE_MM, feature_class, group_parts, mirror_pair, part_shape, same_part,
};

const TOL: f64 = PART_TOLERANCE_MM;

fn line(layer: &str, a: (f64, f64), b: (f64, f64)) -> Primitive {
    Primitive::Line { layer: layer.into(), start: Point::new(a.0, a.1), end: Point::new(b.0, b.1) }
}

fn circle(layer: &str, c: (f64, f64), r: f64) -> Primitive {
    Primitive::Circle { layer: layer.into(), center: Point::new(c.0, c.1), radius: r }
}

/// A w x h rectangle outline drawn as four lines from the lower-left corner.
fn rect(w: f64, h: f64) -> Vec<Primitive> {
    vec![
        line("OUTLINE", (0.0, 0.0), (w, 0.0)),
        line("OUTLINE", (w, 0.0), (w, h)),
        line("OUTLINE", (w, h), (0.0, h)),
        line("OUTLINE", (0.0, h), (0.0, 0.0)),
    ]
}

fn with(mut base: Vec<Primitive>, extra: Vec<Primitive>) -> Vec<Primitive> {
    base.extend(extra);
    base
}

#[test]
fn layer_names_give_the_feature_class() {
    assert_eq!(feature_class("OUTLINE"), FeatureClass::Outline);
    assert_eq!(feature_class("CUT"), FeatureClass::Through);
    assert_eq!(feature_class("THROUGH"), FeatureClass::Through);
    match feature_class("POCKET_TOP_Z12.650000_TO_19.000000_MM") {
        FeatureClass::Pocket(d) => assert!((d - 6.35).abs() < 1e-9, "{d}"),
        other => panic!("{other:?}"),
    }
    match feature_class("DEPTH_6.35") {
        FeatureClass::Pocket(d) => assert!((d - 6.35).abs() < 1e-9, "{d}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(feature_class("BEND_UP"), FeatureClass::Other("BEND_UP".into()));
    assert_eq!(feature_class("POCKET_BOTTOM_Z0.000000_TO_6.350000_MM"), FeatureClass::Other("POCKET_BOTTOM_Z0.000000_TO_6.350000_MM".into()));
}

#[test]
fn the_same_rectangle_drawn_from_another_corner_is_the_same_part() {
    let a = part_shape(&rect(600.0, 400.0), 19.0);
    // The same outline, drawn clockwise from the top-right corner.
    let b = part_shape(
        &[
            line("OUTLINE", (600.0, 400.0), (600.0, 0.0)),
            line("OUTLINE", (600.0, 0.0), (0.0, 0.0)),
            line("OUTLINE", (0.0, 0.0), (0.0, 400.0)),
            line("OUTLINE", (0.0, 400.0), (600.0, 400.0)),
        ],
        19.0,
    );
    assert!(same_part(&a, &b, TOL));
    assert_eq!(a.feature_count(), 4);
}

#[test]
fn a_polyline_outline_matches_the_same_outline_drawn_as_lines() {
    let a = part_shape(&rect(600.0, 400.0), 19.0);
    let b = part_shape(
        &[Primitive::Polyline {
            layer: "OUTLINE".into(),
            points: vec![Point::new(0.0, 0.0), Point::new(600.0, 0.0), Point::new(600.0, 400.0), Point::new(0.0, 400.0)],
            bulges: vec![None; 4],
            closed: true,
        }],
        19.0,
    );
    assert!(same_part(&a, &b, TOL));
}

#[test]
fn a_hole_matches_at_a_half_turn_but_not_as_a_mirror_image() {
    let hole_at = |x: f64, y: f64| part_shape(&with(rect(600.0, 400.0), vec![circle("CUT", (x, y), 17.5)]), 19.0);
    let a = hole_at(100.0, 100.0);
    // A half turn of the panel moves the hole to (500, 300).
    assert!(same_part(&a, &hole_at(500.0, 300.0), TOL));
    // (100, 300) is the mirror image across the long axis: a different part, and a mirror pair.
    let m = hole_at(100.0, 300.0);
    assert!(!same_part(&a, &m, TOL));
    assert!(mirror_pair(&a, &m, TOL));
    // A symmetric part is never its own mirror pair.
    let centred = hole_at(300.0, 200.0);
    assert!(same_part(&centred, &centred, TOL));
    assert!(!mirror_pair(&centred, &centred, TOL));
}

#[test]
fn a_square_matches_at_a_quarter_turn() {
    let a = part_shape(&with(rect(400.0, 400.0), vec![circle("CUT", (50.0, 100.0), 5.0)]), 19.0);
    // A quarter turn counter-clockwise about the centre moves (50, 100) to (300, 50).
    let b = part_shape(&with(rect(400.0, 400.0), vec![circle("CUT", (300.0, 50.0), 5.0)]), 19.0);
    assert!(same_part(&a, &b, TOL));
}

#[test]
fn thickness_depth_size_and_extra_features_all_count() {
    let base = || with(rect(600.0, 400.0), vec![circle("POCKET_TOP_Z12.650000_TO_19.000000_MM", (300.0, 200.0), 25.0)]);
    let a = part_shape(&base(), 19.0);
    assert!(!same_part(&a, &part_shape(&base(), 28.575, ), TOL), "thickness");
    let deeper = with(rect(600.0, 400.0), vec![circle("POCKET_TOP_Z12.000000_TO_19.000000_MM", (300.0, 200.0), 25.0)]);
    assert!(!same_part(&a, &part_shape(&deeper, 19.0), TOL), "pocket depth 7 vs 6.35");
    let router = with(rect(600.0, 400.0), vec![circle("DEPTH_6.35", (300.0, 200.0), 25.0)]);
    assert!(same_part(&a, &part_shape(&router, 19.0), TOL), "the router layer names the same depth");
    let through = with(rect(600.0, 400.0), vec![circle("CUT", (300.0, 200.0), 25.0)]);
    assert!(!same_part(&a, &part_shape(&through, 19.0), TOL), "a pocket is not a through hole");
    let wider = with(rect(600.0, 400.0), vec![circle("POCKET_TOP_Z12.650000_TO_19.000000_MM", (300.0, 200.0), 26.0)]);
    assert!(!same_part(&a, &part_shape(&wider, 19.0), TOL), "radius");
    let extra = with(base(), vec![circle("CUT", (50.0, 50.0), 5.0)]);
    assert!(!same_part(&a, &part_shape(&extra, 19.0), TOL), "an extra hole");
    assert!(!same_part(&part_shape(&extra, 19.0), &a, TOL), "an extra hole, the other way round");
    let other = with(base(), vec![line("BEND_UP", (0.0, 200.0), (600.0, 200.0))]);
    assert!(!same_part(&a, &part_shape(&other, 19.0), TOL), "an unknown layer counts");
    let longer = with(rect(600.5, 400.0), vec![circle("POCKET_TOP_Z12.650000_TO_19.000000_MM", (300.0, 200.0), 25.0)]);
    assert!(!same_part(&a, &part_shape(&longer, 19.0), TOL), "0.5 mm longer");
}

#[test]
fn float_noise_within_the_tolerance_does_not_split_a_part() {
    let a = part_shape(&with(rect(600.0, 400.0), vec![circle("CUT", (100.0, 100.0), 17.5)]), 19.0);
    let noisy = vec![
        line("OUTLINE", (0.000_003, -0.000_002), (600.004, 0.000_001)),
        line("OUTLINE", (600.004, 0.000_001), (599.996, 400.002)),
        line("OUTLINE", (599.996, 400.002), (-0.000_004, 399.997)),
        line("OUTLINE", (-0.000_004, 399.997), (0.000_003, -0.000_002)),
        circle("CUT", (100.003, 99.998), 17.502),
    ];
    assert!(same_part(&a, &part_shape(&noisy, 19.004), TOL));
    // Outside the tolerance: a hole 0.05 mm off.
    let off = part_shape(&with(rect(600.0, 400.0), vec![circle("CUT", (100.05, 100.0), 17.5)]), 19.0);
    assert!(!same_part(&a, &off, TOL));
}

#[test]
fn text_is_not_a_feature() {
    let a = part_shape(&rect(600.0, 400.0), 19.0);
    let labelled = with(
        rect(600.0, 400.0),
        vec![Primitive::Text { layer: "TEXT_LABEL".into(), pos: Point::new(10.0, 10.0), height: 5.0, content: "P1".into() }],
    );
    assert!(same_part(&a, &part_shape(&labelled, 19.0), TOL));
}

#[test]
fn groups_come_in_first_member_order_with_ascending_indices() {
    let hole_at = |x: f64, y: f64| part_shape(&with(rect(600.0, 400.0), vec![circle("CUT", (x, y), 17.5)]), 19.0);
    let shapes = vec![
        hole_at(100.0, 100.0),            // 0: A
        part_shape(&rect(300.0, 200.0), 19.0), // 1: B
        hole_at(500.0, 300.0),            // 2: A, half turn
        hole_at(100.0, 300.0),            // 3: C, A's mirror image
        part_shape(&rect(300.0, 200.0), 19.0), // 4: B
        hole_at(100.0, 100.0),            // 5: A
    ];
    assert_eq!(group_parts(&shapes, TOL), vec![vec![0, 2, 5], vec![1, 4], vec![3]]);
    assert_eq!(group_parts(&[], TOL), Vec::<Vec<usize>>::new());
}
