//! Sheet mounting (hold-down) holes: the nest places screw holes in the sheet's scrap area so the
//! operator can clamp the sheet to the spoilboard before the outside cut. The nest writes them on
//! the `MOUNT` layer ([`crate::cnc_layers::MOUNT`]); the first program of a router sheet drills
//! them.
//!
//! Clearance rule. A hole centre must be at least `screw head radius + outside-cut tool radius +
//! safety margin` from every part `OUTLINE`: the outside cut runs on the outside of the outline, so
//! the tool's edge reaches `tool radius` past it, and the screw head must clear the tool's path. A
//! hole must be at least `edge_margin` from the stock edge. No hole may lie inside a part's inner
//! cut-out (a part nested into one counts like any other part, and the rest is scrap); a hole also
//! keeps the head radius clear of a cut-out wall, so the head never overlaps it.
//!
//! Placement. Candidates are a fine grid over the free area (stock inset by the edge margin, minus
//! every outline grown by the clearance and every cut-out grown by the head radius). The four sheet
//! corners are seeded first, then holes are added farthest-first while keeping the target spacing,
//! until the free area is covered or the most-holes limit is reached. A nest that leaves no room
//! reports it and places no hole that breaks the rule.
//!
//! This is pure (no I/O), so it runs in the worker's `spawn_blocking` and is unit-tested here.

use crate::cnc_layers::MOUNT;
use crate::geom::{Point, point_in_ring};
use crate::part::Part;
use crate::sheet::SheetLayout;
use serde::{Deserialize, Serialize};

/// How far (mm) a candidate must clear an obstacle before it is taken as free, so the placed holes
/// keep the full requested clearance once float rounding is in.
const FREE_EPS: f64 = 0.001;

/// Shop values for placing the sheet's mounting holes. Every one is a shop value; there are no
/// hidden defaults (a nest without a complete set places no holes and says so).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountHoleSettings {
    /// The hole the screw goes through, its diameter in mm.
    pub hole_diameter: f64,
    /// The screw head's diameter, mm: the head must sit fully outside the part's outside cut.
    pub screw_head_diameter: f64,
    /// The outside-cut tool's diameter, mm: its edge reaches this far past the outline.
    pub outside_tool_diameter: f64,
    /// Extra safety, mm, beyond the head and the tool.
    pub safety_margin: f64,
    /// How far a hole must stay from the stock edge, mm.
    pub edge_margin: f64,
    /// The target centre-to-centre spacing of the holes, mm.
    pub target_spacing: f64,
    /// The fewest holes to place, when the sheet has room.
    pub min_holes: u32,
    /// The most holes to place.
    pub max_holes: u32,
}

impl MountHoleSettings {
    /// The problems with the values, all at once. Empty when they may be used.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let pos = |v: f64| v.is_finite() && v > 0.0;
        if !pos(self.hole_diameter) {
            problems.push("the mounting hole's diameter must be above 0 (mm)".into());
        }
        if !pos(self.screw_head_diameter) {
            problems.push("the screw head's diameter must be above 0 (mm)".into());
        }
        if !pos(self.outside_tool_diameter) {
            problems.push("the outside-cut tool's diameter must be above 0 (mm)".into());
        }
        if !(self.safety_margin.is_finite() && self.safety_margin >= 0.0) {
            problems.push("the safety margin must be a number of mm, 0 or more".into());
        }
        if !pos(self.edge_margin) {
            problems.push("the edge margin must be above 0 (mm)".into());
        }
        if !pos(self.target_spacing) {
            problems.push("the target spacing must be above 0 (mm)".into());
        }
        if self.min_holes == 0 {
            problems.push("at least one mounting hole is asked for".into());
        }
        if self.max_holes < self.min_holes {
            problems.push("the most holes is below the fewest".into());
        }
        problems
    }

    /// The least distance (mm) of a hole centre to any part outline: the head plus the tool plus
    /// the safety margin.
    pub fn clearance(&self) -> f64 {
        self.screw_head_diameter / 2.0 + self.outside_tool_diameter / 2.0 + self.safety_margin
    }

    /// The screw head's radius, mm: how far a hole keeps from a cut-out wall.
    pub fn head_radius(&self) -> f64 {
        self.screw_head_diameter / 2.0
    }
}

/// One mounting hole, in stock coordinates (mm), as the nest placed it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountHole {
    pub x: f64,
    pub y: f64,
    /// The hole's diameter, mm (the shop's screw-clearance size).
    pub diameter: f64,
}

/// The mounting holes of one sheet, and what the placement achieved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountPlacement {
    /// The holes placed (empty when the sheet has no room).
    pub holes: Vec<MountHole>,
    /// The clearance actually reached: the least distance (mm) of any hole centre to any part
    /// `OUTLINE`, on the real geometry. `None` when no hole was placed.
    pub achieved_clearance: Option<f64>,
    /// Whether the sheet had room for the requested holes.
    pub enough_room: bool,
    /// When the ask could not be met, what that is.
    pub note: Option<String>,
}

/// The layer the holes are written on.
pub const LAYER: &str = MOUNT;

/// The mounting holes of one nested sheet. `stock` is the sheet's (width, height) in mm; the
/// layout and parts give the placed outlines and cut-outs in stock space. See the module docs for
/// the clearance rule and the placement. A sheet with no room places no hole that breaks the rule
/// and says so in [`MountPlacement`].
pub fn place_mount_holes(
    layout: &SheetLayout,
    parts: &[Part],
    stock: (f64, f64),
    cfg: &MountHoleSettings,
) -> MountPlacement {
    let (w, h) = stock;
    let clearance = cfg.clearance();
    let head_r = cfg.head_radius();

    // The placed geometry in stock space: every part's outer contour, and every inner cut-out.
    let mut outlines: Vec<Vec<Point>> = Vec::new();
    let mut cutouts: Vec<Vec<Point>> = Vec::new();
    for pl in &layout.placements {
        let part = parts.get(pl.part_index);
        let Some(part) = part else { continue };
        let t = pl.transform;
        outlines.push(part.outer.points.iter().map(|p| t.apply(*p)).collect());
        for hole in &part.holes {
            cutouts.push(hole.points.iter().map(|p| t.apply(*p)).collect());
        }
    }
    // A ring's box, grown by the clearance it must keep, for the cheap pre-check.
    let grown = |ring: &[Point], grow: f64| -> Option<(f64, f64, f64, f64)> {
        let bb = crate::geom::BBox::from_points(ring.iter().copied())?;
        Some((bb.min_x - grow, bb.min_y - grow, bb.max_x + grow, bb.max_y + grow))
    };
    let outline_boxes: Vec<Option<(f64, f64, f64, f64)>> = outlines.iter().map(|r| grown(r, clearance)).collect();
    let cutout_boxes: Vec<Option<(f64, f64, f64, f64)>> = cutouts.iter().map(|r| grown(r, head_r)).collect();

    // A candidate is free when it is inside the stock (inset by the edge margin) and clears every
    // outline by the clearance, and every cut-out by the head radius, and is inside no cut-out.
    let em = cfg.edge_margin;
    let is_free = |p: Point| -> bool {
        if p.x < em || p.y < em || p.x > w - em || p.y > h - em {
            return false;
        }
        // Only a ring whose grown box reaches the point needs the exact check: the rest is
        // farther than the clearance (or the head radius) by construction.
        let near = |box_: &Option<(f64, f64, f64, f64)>| -> bool {
            match box_.as_ref() {
                Some(&(x0, y0, x1, y1)) => (x0..=x1).contains(&p.x) && (y0..=y1).contains(&p.y),
                None => false,
            }
        };
        for (i, ring) in outlines.iter().enumerate() {
            if near(&outline_boxes[i]) && (point_in_ring(p, ring) || point_ring_dist(p, ring) < clearance + FREE_EPS) {
                return false;
            }
        }
        for (i, ring) in cutouts.iter().enumerate() {
            if near(&cutout_boxes[i]) && (point_in_ring(p, ring) || point_ring_dist(p, ring) < head_r + FREE_EPS) {
                return false;
            }
        }
        true
    };

    // Candidate grid over the inset stock. The cell is a fraction of the target spacing, fine
    // enough to land a hole at the corners and at the spacing, and capped so a large sheet does
    // not build too many cells.
    let gs = (cfg.target_spacing / 4.0).clamp(20.0, 60.0);
    let x0 = em;
    let x1 = w - em;
    let y0 = em;
    let y1 = h - em;
    if !(x1 > x0 && y1 > y0) {
        return MountPlacement {
            holes: Vec::new(),
            achieved_clearance: None,
            enough_room: false,
            note: Some("the sheet is too small for a mounting hole inside its edge margin".into()),
        };
    }
    let mut cand: Vec<Point> = Vec::new();
    let mut y = y0;
    while y <= y1 + 1e-9 {
        let mut x = x0;
        while x <= x1 + 1e-9 {
            let p = Point::new(x, y);
            if is_free(p) {
                cand.push(p);
            }
            x += gs;
        }
        y += gs;
    }
    if cand.is_empty() {
        return MountPlacement {
            holes: Vec::new(),
            achieved_clearance: None,
            enough_room: false,
            note: Some(
                "the nest leaves no room for a mounting hole clear of the outside cut: every free spot is within the clearance of a part, a cut-out or the edge"
                    .into(),
            ),
        };
    }

    let spacing = cfg.target_spacing;
    let max_holes = cfg.max_holes as usize;
    let mut holes: Vec<Point> = Vec::new();

    // Seed the four sheet corners first, nearest free candidate to each corner.
    let corners = [
        Point::new(x0, y0),
        Point::new(x1, y0),
        Point::new(x1, y1),
        Point::new(x0, y1),
    ];
    for c in corners {
        if holes.len() >= max_holes {
            break;
        }
        let best = cand
            .iter()
            .copied()
            .filter(|p| holes.iter().all(|q| p.minus(*q).len() >= spacing - 1e-9))
            .min_by(|a, b| a.minus(c).len().total_cmp(&b.minus(c).len()));
        if let Some(p) = best {
            holes.push(p);
        }
    }

    // Farthest-first fill: keep adding the free candidate farthest from the placed holes while it
    // is at least the spacing away from all of them, until the area is covered or the cap is hit.
    while holes.len() < max_holes {
        let mut best: Option<(Point, f64)> = None;
        for p in cand.iter().copied() {
            if holes.iter().any(|q| q.minus(p).len() < 1e-9) {
                continue; // already placed
            }
            let min_d = holes.iter().map(|q| q.minus(p).len()).fold(f64::INFINITY, f64::min);
            if min_d < spacing - 1e-9 {
                continue; // too close to a placed hole
            }
            match best {
                None => best = Some((p, min_d)),
                Some((_, b)) if min_d > b => best = Some((p, min_d)),
                _ => {}
            }
        }
        // Covered: no free spot is farther than the spacing from a hole.
        let Some((p, _)) = best else { break };
        holes.push(p);
    }

    let diameter = cfg.hole_diameter;
    let placed: Vec<MountHole> = holes
        .iter()
        .map(|p| MountHole { x: p.x, y: p.y, diameter })
        .collect();
    // The clearance actually reached, on the real geometry: the least distance of any hole centre
    // to any part outline.
    let achieved = holes
        .iter()
        .map(|p| {
            outlines
                .iter()
                .filter(|r| !r.is_empty())
                .map(|r| point_ring_dist(*p, r))
                .fold(f64::INFINITY, f64::min)
        })
        .fold(f64::INFINITY, f64::min);
    let achieved = (achieved.is_finite()).then_some(achieved);

    let enough = placed.len() >= cfg.min_holes as usize;
    let note = if placed.is_empty() {
        Some("no mounting hole fits clear of the outside cut on this sheet".into())
    } else if !enough {
        Some(format!(
            "only {} of the {} fewest mounting holes fit clear of the outside cut on this sheet",
            placed.len(),
            cfg.min_holes
        ))
    } else {
        None
    };

    MountPlacement {
        holes: placed,
        achieved_clearance: achieved,
        enough_room: enough,
        note,
    }
}

/// Measure the clearance again after parts were added around the holes (filler copies).
pub fn remeasure_clearance(mounts: &mut MountPlacement, layout: &SheetLayout, parts: &[Part]) {
    let nearest = layout
        .placements
        .iter()
        .filter_map(|pl| Some((pl, parts.get(pl.part_index)?)))
        .flat_map(|(pl, part)| {
            let ring: Vec<Point> = part.outer.points.iter().map(|p| pl.transform.apply(*p)).collect();
            let near = |h: &MountHole| point_ring_dist(Point::new(h.x, h.y), &ring);
            mounts.holes.iter().map(near).collect::<Vec<_>>()
        })
        .fold(f64::INFINITY, f64::min);
    mounts.achieved_clearance = nearest.is_finite().then_some(nearest);
}

/// The least distance (mm) of a point to a closed ring (its segments).
fn point_ring_dist(p: Point, ring: &[Point]) -> f64 {
    let n = ring.len();
    if n < 3 {
        return f64::INFINITY;
    }
    let mut best = f64::INFINITY;
    for i in 0..n {
        let a = ring[i];
        let b = ring[(i + 1) % n];
        best = best.min(point_seg_dist(p, a, b));
    }
    best
}

/// The least distance (mm) of a point to a segment.
fn point_seg_dist(p: Point, a: Point, b: Point) -> f64 {
    let abx = b.x - a.x;
    let aby = b.y - a.y;
    let len2 = abx * abx + aby * aby;
    if len2 < 1e-18 {
        return p.minus(a).len();
    }
    let t = ((p.x - a.x) * abx + (p.y - a.y) * aby) / len2;
    let t = t.clamp(0.0, 1.0);
    let proj = Point::new(a.x + t * abx, a.y + t * aby);
    p.minus(proj).len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxf::Primitive as P;
    use crate::geom::{point_in_ring, Transform};
    use crate::part::assemble;
    use crate::sheet::{SheetLayout, SheetPlacement};

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> P {
        P::Polyline {
            layer: "cut".into(),
            points: vec![
                Point::new(x0, y0),
                Point::new(x1, y0),
                Point::new(x1, y1),
                Point::new(x0, y1),
            ],
            bulges: vec![None; 4],
            closed: true,
        }
    }

    /// A `w` x `h` part at the origin (local coords), with an optional inner `cutout` rect.
    /// `assemble` normalises the part to its own origin; the placement transform puts it in stock.
    fn rect_part(w: f64, h: f64, cutout: Option<(f64, f64, f64, f64)>) -> Part {
        let mut prims = vec![rect(0.0, 0.0, w, h)];
        if let Some(c) = cutout {
            prims.push(rect(c.0, c.1, c.2, c.3));
        }
        assemble(&prims, &["cut".to_string()], &[], 0.05, 0.01)
            .unwrap()
            .parts
            .pop()
            .unwrap()
    }

    /// A layout placing the i-th part at `pos[i]` (a stock translation).
    fn layout(parts: &[Part], pos: &[(f64, f64)]) -> SheetLayout {
        SheetLayout {
            placements: parts
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    let (x, y) = pos[i];
                    SheetPlacement {
                        part_index: i,
                        copy_index: 0,
                        item_id: i as u64,
                        transform: Transform {
                            reflected: false,
                            rotation_deg: 0.0,
                            tx: x,
                            ty: y,
                        },
                        host: None,
                    }
                })
                .collect(),
            strip_width: 0.0,
            utilization: 0.0,
            checked_gap_mm: None,
        }
    }

    fn settings() -> MountHoleSettings {
        MountHoleSettings {
            hole_diameter: 8.0,
            screw_head_diameter: 15.0,
            outside_tool_diameter: 6.0,
            safety_margin: 2.0,
            edge_margin: 20.0,
            target_spacing: 100.0,
            min_holes: 4,
            max_holes: 24,
        }
    }

    // A 100 x 100 part centred in a 400 x 300 sheet: [150,250] x [100,200].
    fn centred() -> (Vec<Part>, Vec<(f64, f64)>) {
        (vec![rect_part(100.0, 100.0, None)], vec![(150.0, 100.0)])
    }

    #[test]
    fn holes_clear_the_outline_by_the_full_clearance() {
        let (parts, pos) = centred();
        let lay = layout(&parts, &pos);
        let s = settings();
        let clearance = s.clearance();
        let placed = place_mount_holes(&lay, &parts, (400.0, 300.0), &s);
        assert!(!placed.holes.is_empty(), "a roomy sheet takes mounting holes: {:?}", placed.note);
        assert!(placed.enough_room, "{:?}", placed.note);
        // The part's outline in stock space.
        let t = lay.placements[0].transform;
        let outline: Vec<Point> = parts[0].outer.points.iter().map(|p| t.apply(*p)).collect();
        for h in &placed.holes {
            let p = Point::new(h.x, h.y);
            // On the real geometry, not the box: at least the clearance from the outline.
            let d = point_ring_dist(p, &outline);
            assert!(d >= clearance - 1e-6, "hole ({},{}) is {d} from the outline, wants {clearance}", h.x, h.y);
            // Inside the edge margin.
            assert!(h.x >= s.edge_margin && h.y >= s.edge_margin && h.x <= 400.0 - s.edge_margin && h.y <= 300.0 - s.edge_margin);
        }
        // The clearance actually reached is at least the requested one.
        let achieved = placed.achieved_clearance.unwrap();
        assert!(achieved >= clearance - 1e-6, "{achieved} < {clearance}");
    }

    #[test]
    fn no_hole_lies_inside_a_cutout() {
        // A 200 x 200 part at (100,50) with a 100 x 100 cut-out at local (50,50):
        // the cut-out sits at [150,250] x [100,200] in stock.
        let parts = vec![rect_part(200.0, 200.0, Some((50.0, 50.0, 150.0, 150.0)))];
        assert_eq!(parts[0].holes.len(), 1, "the inner rect must assemble as a cut-out");
        let lay = layout(&parts, &[(100.0, 50.0)]);
        let s = settings();
        let head_r = s.head_radius();
        let placed = place_mount_holes(&lay, &parts, (400.0, 300.0), &s);
        let t = lay.placements[0].transform;
        let cutout: Vec<Point> = parts[0].holes[0].points.iter().map(|p| t.apply(*p)).collect();
        for h in &placed.holes {
            let p = Point::new(h.x, h.y);
            assert!(!point_in_ring(p, &cutout), "hole ({},{}) is inside the cut-out", h.x, h.y);
            let d = point_ring_dist(p, &cutout);
            assert!(d >= head_r - 1e-6, "hole ({},{}) is {d} from the cut-out wall, wants {head_r}", h.x, h.y);
        }
    }

    #[test]
    fn a_packed_sheet_reports_no_room_and_places_nothing() {
        // A part spanning the sheet: its grown outline covers the inset area, so nothing fits.
        let parts = vec![rect_part(380.0, 280.0, None)];
        let lay = layout(&parts, &[(10.0, 10.0)]);
        let s = settings();
        let placed = place_mount_holes(&lay, &parts, (400.0, 300.0), &s);
        assert!(placed.holes.is_empty(), "no hole may break the clearance rule: {:?}", placed.holes);
        assert!(!placed.enough_room);
        assert!(placed.note.is_some(), "a packed sheet says why it has no room");
    }

    #[test]
    fn the_corners_are_seeded_when_there_is_room() {
        let (parts, pos) = centred();
        let lay = layout(&parts, &pos);
        let s = settings();
        let placed = place_mount_holes(&lay, &parts, (400.0, 300.0), &s);
        let in_corner = |h: &MountHole, cx: f64, cy: f64| (h.x - cx).abs() <= 60.0 && (h.y - cy).abs() <= 60.0;
        for (cx, cy) in [(20.0, 20.0), (380.0, 20.0), (380.0, 280.0), (20.0, 280.0)] {
            assert!(
                placed.holes.iter().any(|h| in_corner(h, cx, cy)),
                "expected a hole near corner ({cx},{cy}): {:?}",
                placed.holes
            );
        }
    }

    #[test]
    fn holes_keep_the_target_spacing_apart() {
        let (parts, pos) = centred();
        let lay = layout(&parts, &pos);
        let s = settings();
        let placed = place_mount_holes(&lay, &parts, (400.0, 300.0), &s);
        for i in 0..placed.holes.len() {
            for j in (i + 1)..placed.holes.len() {
                let a = Point::new(placed.holes[i].x, placed.holes[i].y);
                let b = Point::new(placed.holes[j].x, placed.holes[j].y);
                assert!(
                    a.minus(b).len() >= s.target_spacing - 1e-6,
                    "holes {i} and {j} are {} apart, want {}",
                    a.minus(b).len(),
                    s.target_spacing
                );
            }
        }
    }

    #[test]
    fn the_most_holes_caps_the_corner_seeds_too() {
        let (parts, pos) = centred();
        let lay = layout(&parts, &pos);
        let s = MountHoleSettings {
            min_holes: 1,
            max_holes: 2,
            ..settings()
        };
        let placed = place_mount_holes(&lay, &parts, (400.0, 300.0), &s);
        assert_eq!(placed.holes.len(), 2, "{:?}", placed.note);
    }

    #[test]
    fn settings_refuse_bad_values() {
        let s = MountHoleSettings {
            hole_diameter: 0.0,
            ..settings()
        };
        assert!(!s.validate().is_empty());
        let s = MountHoleSettings {
            max_holes: 2,
            min_holes: 4,
            ..settings()
        };
        assert!(s.validate().iter().any(|p| p.contains("below the fewest")));
        assert!(settings().validate().is_empty(), "a sane set has no problems");
    }
}
