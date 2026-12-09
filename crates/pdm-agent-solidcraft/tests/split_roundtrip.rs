#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The split fixtures survive `dxf::parse` and `dxf::write` unchanged, so a flat can be
//! straightened by parsing, turning and writing it again.
//!
//! The fixtures are `solidcraft-cli` 0.51.2 exports (`sheet.export_dxf`, `curves: "arcs"`) of test
//! panels: see `tests/fixtures/split/fixtures.json`.

use pdm_agent_solidcraft::split::dxf::{self, Primitive};

fn fixture_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/split")
}

fn flats() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(fixture_dir())
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            let name = p.file_name()?.to_str()?.to_string();
            (name.starts_with("flat-") && name.ends_with(".dxf"))
                .then(|| (name, std::fs::read_to_string(&p).unwrap()))
        })
        .collect();
    out.sort();
    assert!(out.len() >= 18, "the fixture flats are there");
    out
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

fn same(a: &Primitive, b: &Primitive) -> bool {
    match (a, b) {
        (
            Primitive::Line { layer: la, start: sa, end: ea },
            Primitive::Line { layer: lb, start: sb, end: eb },
        ) => la == lb && close(sa.x, sb.x) && close(sa.y, sb.y) && close(ea.x, eb.x) && close(ea.y, eb.y),
        (
            Primitive::Circle { layer: la, center: ca, radius: ra },
            Primitive::Circle { layer: lb, center: cb, radius: rb },
        ) => la == lb && close(ca.x, cb.x) && close(ca.y, cb.y) && close(*ra, *rb),
        (
            Primitive::Arc { layer: la, center: ca, radius: ra, start_deg: s1, end_deg: e1 },
            Primitive::Arc { layer: lb, center: cb, radius: rb, start_deg: s2, end_deg: e2 },
        ) => la == lb && close(ca.x, cb.x) && close(ca.y, cb.y) && close(*ra, *rb) && close(*s1, *s2) && close(*e1, *e2),
        (
            Primitive::Polyline { layer: la, points: pa, bulges: ba, closed: ca },
            Primitive::Polyline { layer: lb, points: pb, bulges: bb, closed: cb },
        ) => {
            la == lb
                && ca == cb
                && pa.len() == pb.len()
                && pa.iter().zip(pb).all(|(p, q)| close(p.x, q.x) && close(p.y, q.y))
                && ba.iter().zip(bb).all(|(x, y)| match (x, y) {
                    (Some(x), Some(y)) => close(*x, *y),
                    (None, None) => true,
                    _ => false,
                })
        }
        _ => a == b,
    }
}

#[test]
fn every_fixture_flat_survives_parse_and_write() {
    for (name, text) in flats() {
        let first = dxf::parse(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(!first.primitives.is_empty(), "{name}: has geometry");
        assert!(
            first.primitives.iter().any(|p| p.layer() == "OUTLINE"),
            "{name}: has an outline"
        );
        let written = dxf::write(&first.primitives, None, "STOCK");
        let second = dxf::parse(&written).unwrap_or_else(|e| panic!("{name} written: {e}"));
        assert_eq!(first.primitives.len(), second.primitives.len(), "{name}: primitive count");
        for (a, b) in first.primitives.iter().zip(&second.primitives) {
            assert!(same(a, b), "{name}: {a:?} became {b:?}");
        }
        assert_eq!(second.units, dxf::Unit::Mm, "{name}: millimetres");
    }
}
