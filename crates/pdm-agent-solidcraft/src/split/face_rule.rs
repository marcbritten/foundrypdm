//! Which face of a panel is up on the router.
//! Ported from FoundryPDM `pdm-nesting` (MIT, see `LICENSE-FoundryPDM`).
//!
//! `sheet.recognize` takes the larger of a panel's two big faces as the sheet's surface. A pocket
//! cut into a face makes that face smaller, so a panel pocketed from the top would be flattened
//! as seen from the bottom, and its pockets would come out on `POCKET_BOTTOM_…` layers. The up
//! face is the face the pockets open from: the job passes its name to `sheet.recognize` as
//! `face`.
//!
//! The two big faces are a pair of parallel, opposite planar faces exactly the panel's thickness
//! apart (the thickness `sheet.measure_body` reports). A pocket floor is a planar face parallel to
//! them that lies strictly between their planes. It faces the side its pocket opens from.

use serde::Deserialize;

/// One face as `solidcraft-cli`'s `model.faces` lists it (other keys are ignored).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ModelFace {
    /// The face's name, which `sheet.recognize` takes as `face` (e.g. `F1:+z`, `F1:+z@F5.1`).
    pub name: String,
    /// Area, mm².
    pub area: f64,
    /// The area centroid, mm (on a planar face it lies in the face's plane).
    pub centroid: [f64; 3],
    /// The outward unit normal of a planar face; absent on a curved face.
    #[serde(default)]
    pub plane_normal: Option<[f64; 3]>,
}

/// Which face is up on the router.
#[derive(Debug, Clone, PartialEq)]
pub enum UpFace {
    /// No pocket: SolidCraft's own choice stands (`sheet.recognize` without `face`).
    Default,
    /// The face the pockets open from, by name: pass it to `sheet.recognize` as `face`.
    Face(String),
    /// Pockets open from both big faces: the body needs two setups, so it is refused.
    BothSides,
    /// No pair of parallel, opposite planar faces is `thickness_mm` apart: not a flat panel.
    NotAPanel,
}

/// Two unit normals are parallel when their dot product is within this of 1 (or -1).
pub const NORMAL_TOLERANCE: f64 = 1e-6;
/// Two plane distances agree when they differ by less than this, mm.
pub const DISTANCE_TOLERANCE_MM: f64 = 1e-3;

/// The up face of a panel `thickness_mm` thick, from its `model.faces` list.
///
/// The big faces are the pair of parallel, opposite planar faces whose planes are
/// `thickness_mm` apart, with the largest area together when there is more than one such pair.
/// Pocket floors are the planar faces parallel to the big faces whose plane lies strictly between
/// theirs (by more than [`DISTANCE_TOLERANCE_MM`]). Floors that face one big face's way only give
/// that big face; floors facing both ways give [`UpFace::BothSides`]; no floor gives
/// [`UpFace::Default`]; no pair gives [`UpFace::NotAPanel`].
pub fn up_face(faces: &[ModelFace], thickness_mm: f64) -> UpFace {
    let planar: Vec<(&ModelFace, [f64; 3])> = faces
        .iter()
        .filter_map(|face| face.plane_normal.map(|n| (face, n)))
        .collect();

    // The big faces: the first pair with the largest combined area. `f` is the top along its normal.
    let mut best: Option<(usize, usize, f64)> = None;
    for (i, &(f, nf)) in planar.iter().enumerate() {
        for (j, &(g, ng)) in planar.iter().enumerate() {
            if i == j || dot(nf, ng) >= -1.0 + NORMAL_TOLERANCE {
                continue;
            }
            let off_f = dot(f.centroid, nf);
            let off_g = dot(g.centroid, nf);
            if ((off_f - off_g) - thickness_mm).abs() >= DISTANCE_TOLERANCE_MM {
                continue;
            }
            let area = f.area + g.area;
            if best.is_none_or(|(_, _, best_area)| area > best_area) {
                best = Some((i, j, area));
            }
        }
    }
    let Some((fi, gi, _)) = best else {
        return UpFace::NotAPanel;
    };

    // The pocket floors: planar faces parallel to the big faces, strictly between their planes.
    let (f, n) = planar[fi];
    let g = planar[gi].0;
    let off_f = dot(f.centroid, n);
    let off_g = dot(g.centroid, n);
    let mut toward_f = false;
    let mut toward_g = false;
    for &(h, nh) in &planar {
        let facing = dot(nh, n);
        if facing.abs() <= 1.0 - NORMAL_TOLERANCE {
            continue;
        }
        let d = dot(h.centroid, n);
        if d > off_g + DISTANCE_TOLERANCE_MM && d < off_f - DISTANCE_TOLERANCE_MM {
            if facing > 0.0 {
                toward_f = true;
            } else {
                toward_g = true;
            }
        }
    }

    match (toward_f, toward_g) {
        (true, true) => UpFace::BothSides,
        (true, false) => UpFace::Face(f.name.clone()),
        (false, true) => UpFace::Face(g.name.clone()),
        (false, false) => UpFace::Default,
    }
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
