#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! `split::face_rule`: the up face of the fixture panels, from their `model.faces` lists
//! (`tests/fixtures/split/faces-*.json`, `solidcraft-cli` 0.51.2), and synthetic cases.

use pdm_agent_solidcraft::split::face_rule::{ModelFace, UpFace, up_face};

fn faces(name: &str) -> (Vec<ModelFace>, f64) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/split")
        .join(format!("faces-{name}.json"));
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let faces: Vec<ModelFace> = serde_json::from_value(v["faces"].clone()).unwrap();
    (faces, v["thickness_mm"].as_f64().unwrap())
}

fn up(name: &str) -> UpFace {
    let (f, t) = faces(name);
    up_face(&f, t)
}

#[test]
fn panels_without_pockets_keep_solidcrafts_choice() {
    for name in ["shelf", "shelf_turned90", "small", "thick", "ell", "door", "holed", "angled30", "tilted37"] {
        assert_eq!(up(name), UpFace::Default, "{name}");
    }
}

#[test]
fn a_pocket_cut_from_the_top_puts_the_top_face_up() {
    assert_eq!(up("top_pocket"), UpFace::Face("F1:+z".into()));
}

#[test]
fn a_pocket_cut_from_the_bottom_puts_the_bottom_face_up() {
    assert_eq!(up("bottom_pocket"), UpFace::Face("F3:-z".into()));
}

#[test]
fn pockets_on_both_faces_are_refused() {
    assert_eq!(up("both_pockets"), UpFace::BothSides);
}

#[test]
fn round_pockets_and_pattern_copies_name_their_own_face() {
    assert_eq!(up("round"), UpFace::Face("F1:+z".into()));
    assert_eq!(up("round_turned23"), UpFace::Face("F1:+z@F5.1".into()));
    assert_eq!(up("round_mirror"), UpFace::Face("F1:+z@F7.1".into()));
}

#[test]
fn a_strip_uses_the_thickness_measure_body_reports() {
    // The strip is 600 x 20 x 28.575 mm; sheet.measure_body reports 20 mm (its largest faces).
    assert_eq!(up("strip"), UpFace::Default);
    let (f, _) = faces("strip");
    assert_eq!(up_face(&f, 28.575), UpFace::Default, "the other pair of faces is 28.575 mm apart");
    assert_eq!(up_face(&f, 25.0), UpFace::NotAPanel, "no pair of faces is 25 mm apart");
}

#[test]
fn the_wrong_thickness_is_not_a_panel() {
    let (f, _) = faces("shelf");
    assert_eq!(up_face(&f, 18.0), UpFace::NotAPanel);
    assert_eq!(up_face(&[], 19.0), UpFace::NotAPanel);
}

fn face(name: &str, area: f64, centroid: [f64; 3], normal: Option<[f64; 3]>) -> ModelFace {
    ModelFace { name: name.into(), area, centroid, plane_normal: normal }
}

#[test]
fn a_curved_face_is_no_floor_and_a_floor_on_a_big_face_plane_is_no_pocket() {
    let base = vec![
        face("top", 1000.0, [0.0, 0.0, 10.0], Some([0.0, 0.0, 1.0])),
        face("bottom", 1000.0, [0.0, 0.0, 0.0], Some([0.0, 0.0, -1.0])),
        face("side", 100.0, [5.0, 0.0, 5.0], Some([1.0, 0.0, 0.0])),
        face("hole wall", 50.0, [1.0, 1.0, 5.0], None),
    ];
    assert_eq!(up_face(&base, 10.0), UpFace::Default);
    // A face on the top's own plane (a raised boss's top, say) is no pocket floor.
    let mut same_plane = base.clone();
    same_plane.push(face("flush", 10.0, [2.0, 2.0, 10.0], Some([0.0, 0.0, 1.0])));
    assert_eq!(up_face(&same_plane, 10.0), UpFace::Default);
    // A floor 0.0005 mm inside the top's plane is within the tolerance: still no pocket.
    let mut noise = base.clone();
    noise.push(face("noise", 10.0, [2.0, 2.0, 9.9995], Some([0.0, 0.0, 1.0])));
    assert_eq!(up_face(&noise, 10.0), UpFace::Default);
    // A real floor facing up, 4 mm down.
    let mut pocket = base;
    pocket.push(face("floor", 10.0, [2.0, 2.0, 6.0], Some([0.0, 0.0, 1.0])));
    assert_eq!(up_face(&pocket, 10.0), UpFace::Face("top".into()));
}

#[test]
fn the_largest_pair_wins_when_two_pairs_are_the_thickness_apart() {
    // A 10 x 10 x 10 cube with a 2 mm deep pocket in its top: three pairs are 10 apart, the top
    // pair (smaller by the pocket) and two side pairs. The side pairs are larger, so they are the
    // big faces, and the pocket floor (facing up) is not parallel to them: no pocket.
    let cube = vec![
        face("top", 96.0, [0.0, 0.0, 10.0], Some([0.0, 0.0, 1.0])),
        face("bottom", 100.0, [0.0, 0.0, 0.0], Some([0.0, 0.0, -1.0])),
        face("+x", 100.0, [5.0, 0.0, 5.0], Some([1.0, 0.0, 0.0])),
        face("-x", 100.0, [-5.0, 0.0, 5.0], Some([-1.0, 0.0, 0.0])),
        face("+y", 100.0, [0.0, 5.0, 5.0], Some([0.0, 1.0, 0.0])),
        face("-y", 100.0, [0.0, -5.0, 5.0], Some([0.0, -1.0, 0.0])),
        face("floor", 4.0, [0.0, 0.0, 8.0], Some([0.0, 0.0, 1.0])),
    ];
    assert_eq!(up_face(&cube, 10.0), UpFace::Default);
}

#[test]
fn faces_read_from_model_faces_json_ignore_other_keys() {
    let v = serde_json::json!([{"area": 2.0, "centroid": [1.0, 2.0, 3.0], "exact": true, "index": 0,
        "name": "F1:+z", "plane_normal": [0.0, 0.0, 1.0], "point": [1.0, 2.0, 3.0]},
        {"area": 3.0, "centroid": [0.0, 0.0, 0.0], "name": "F1:cyl", "point": [0.0, 0.0, 0.0]}]);
    let f: Vec<ModelFace> = serde_json::from_value(v).unwrap();
    assert_eq!(f[0].plane_normal, Some([0.0, 0.0, 1.0]));
    assert_eq!(f[1].plane_normal, None);
}
