#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The split steps together on the fixture flats: straighten, then the shape, then the
//! groups. The fixtures are the bodies of four test models (`fixtures.json`), flattened with the
//! up face from the face rule.

use pdm_agent_solidcraft::split::dxf;
use pdm_agent_solidcraft::split::part_key::{PART_TOLERANCE_MM, PartShape, group_parts, mirror_pair, part_shape};
use pdm_agent_solidcraft::split::straighten::straighten;

/// The fixture flats in a fixed order, with their thicknesses.
const FLATS: [(&str, f64); 18] = [
    ("shelf", 19.0),
    ("shelf_copy", 19.0),
    ("shelf_turned90", 19.0),
    ("small", 19.0),
    ("thick", 28.575),
    ("ell", 19.0),
    ("ell_mirror", 19.0),
    ("door", 19.0),
    ("door_copy", 19.0),
    ("holed", 19.0),
    ("angled30", 19.0),
    ("tilted37", 19.0),
    ("top_pocket", 19.0),
    ("bottom_pocket", 19.0),
    ("strip", 20.0),
    ("round", 19.0),
    ("round_turned23", 19.0),
    ("round_mirror", 19.0),
];

fn shape(name: &str, thickness: f64) -> PartShape {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/split")
        .join(format!("flat-{name}.dxf"));
    let prims = dxf::parse(&std::fs::read_to_string(&path).unwrap()).unwrap().primitives;
    part_shape(&straighten(&prims), thickness)
}

fn names(group: &[usize]) -> Vec<&'static str> {
    group.iter().map(|i| FLATS[*i].0).collect()
}

#[test]
fn the_fixture_bodies_group_into_their_parts() {
    let shapes: Vec<PartShape> = FLATS.iter().map(|(n, t)| shape(n, *t)).collect();
    let groups: Vec<Vec<&str>> = group_parts(&shapes, PART_TOLERANCE_MM).iter().map(|g| names(g)).collect();
    assert_eq!(
        groups,
        vec![
            // Three shelves (one turned 90 degrees), one turned 30 degrees, one tilted 37 degrees.
            vec!["shelf", "shelf_copy", "shelf_turned90", "angled30", "tilted37"],
            vec!["small"],
            vec!["thick"],
            vec!["ell"],
            vec!["ell_mirror"],
            vec!["door", "door_copy"],
            vec!["holed"],
            // A centred pocket, modelled from the top and from the bottom: the same part.
            vec!["top_pocket", "bottom_pocket"],
            vec!["strip"],
            vec!["round", "round_turned23"],
            vec!["round_mirror"],
        ]
    );
}

#[test]
fn mirror_images_are_found_as_pairs() {
    assert!(mirror_pair(&shape("ell", 19.0), &shape("ell_mirror", 19.0), PART_TOLERANCE_MM));
    assert!(mirror_pair(&shape("round", 19.0), &shape("round_mirror", 19.0), PART_TOLERANCE_MM));
    assert!(!mirror_pair(&shape("shelf", 19.0), &shape("angled30", 19.0), PART_TOLERANCE_MM));
    assert!(!mirror_pair(&shape("round", 19.0), &shape("round_turned23", 19.0), PART_TOLERANCE_MM));
}
