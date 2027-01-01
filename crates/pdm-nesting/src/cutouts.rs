//! Seat copies inside through cut-outs in a solved sheet layout.
//!
//! The solver treats each part as its opaque dilated outline, so it never seats
//! one part inside another's fully enclosed hole. This pass gives queued copies
//! first access to the cut-outs, then moves eligible copies already on the new
//! sheet. A nested copy keeps its line's allowed rotations and mirror setting,
//! and sits the full part spacing from the cut-out wall.
//!
//! The pass is opportunistic: a copy that fits no cut-out stays in the queue
//! for a later sheet. It is deterministic (demand order, smallest containing
//! hole first, first position found).

use crate::NestConfig;
use crate::batch::{self, BatchSheet, NestLine};
use crate::geom::{BBox, Point, Transform};
use crate::part::Part;
use crate::sheet::{self, CopyRef, HostRef, SheetLayout, StockMapping};
use std::borrow::Cow;
use std::time::Instant;

/// A cut-out that can seat a copy: the host placement, the host part's hole
/// index, and the hole's stock-space contour.
struct HoleSlot {
    host: CopyRef,
    hole: usize,
    points: Vec<Point>,
    bbox: BBox,
    area: f64,
}

/// Pull copies out of `remaining` into the cut-outs of the placed `sheets`.
/// The sheets are updated in place (their layouts gain placements with
/// `host` set, and `copies` gains the pulled refs). `deadline` caps the wall
/// clock the pass may take; the caller's overall budget still applies.
/// Returns how many queued copies were nested.
pub fn pull_into_cutouts(
    remaining: &mut Vec<CopyRef>,
    sheets: &mut [BatchSheet],
    lines: &[NestLine],
    parts: &[Part],
    cfg: &NestConfig,
    mapping: &StockMapping,
    deadline: Instant,
) -> usize {
    if !cfg.nest_in_cutouts || remaining.is_empty() || sheets.is_empty() {
        return 0;
    }
    let required = mapping.spacing();
    let mut nested = 0;
    // Demand order: priority, then area, then line/copy (the solver's order),
    // so the larger, earlier copies claim the cut-outs first.
    let mut i = 0;
    while i < remaining.len() && Instant::now() < deadline {
        let c = remaining[i];
        let line = &lines[c.part];
        let part = &parts[line.part];
        let placed = sheets.iter_mut().rev().find_map(|sheet| {
            let placement = find_seat(
                c,
                line,
                part,
                &sheet.layout,
                lines,
                parts,
                cfg,
                required,
                deadline,
            )?;
            sheet.layout.placements.push(placement);
            sheet.layout.utilization += part.area / (cfg.stock_width * cfg.stock_height);
            Some(sheet)
        });
        match placed {
            Some(sheet) => {
                sheet.copies.push(c);
                remaining.remove(i);
                nested += 1;
            }
            None => i += 1,
        }
    }
    nested
}

/// Free open stock by moving already placed copies into through cut-outs.
pub(crate) fn seat_placed_copies(
    sheet: &mut BatchSheet,
    lines: &[NestLine],
    parts: &[Part],
    cfg: &NestConfig,
    mapping: &StockMapping,
    deadline: Instant,
) {
    if !sheet.layout.placements.iter().any(|p| {
        parts[lines[p.part_index].part]
            .holes
            .iter()
            .any(|h| !h.blind)
    }) {
        return;
    }
    for &c in &sheet.copies {
        if Instant::now() >= deadline {
            break;
        }
        let placements = &sheet.layout.placements;
        let Some(index) = placements
            .iter()
            .position(|p| p.part_index == c.part && p.copy_index == c.copy && p.host.is_none())
        else {
            continue;
        };
        // A relocated host would leave its seated copies behind.
        if placements.iter().any(|p| {
            p.host
                .is_some_and(|h| h.part_index == c.part && h.copy_index == c.copy)
        }) {
            continue;
        }
        let line = &lines[c.part];
        if let Some(placement) = find_seat(
            c,
            line,
            &parts[line.part],
            &sheet.layout,
            lines,
            parts,
            cfg,
            mapping.spacing(),
            deadline,
        ) {
            sheet.layout.placements[index] = placement;
        }
    }
}

fn find_seat(
    c: CopyRef,
    line: &NestLine,
    part: &Part,
    layout: &SheetLayout,
    lines: &[NestLine],
    parts: &[Part],
    cfg: &NestConfig,
    required: f64,
    deadline: Instant,
) -> Option<sheet::SheetPlacement> {
    for slot in hole_slots(layout, lines, parts) {
        if Instant::now() >= deadline {
            break;
        }
        if slot.host == c {
            continue;
        }
        if let Some(t) = try_slot(
            c, line, part, &slot, layout, lines, parts, cfg, required, deadline,
        ) {
            return Some(sheet::SheetPlacement {
                part_index: c.part,
                copy_index: c.copy,
                item_id: ((c.part as u64) << 32) | (c.copy as u64),
                transform: t,
                host: Some(HostRef {
                    part_index: slot.host.part,
                    copy_index: slot.host.copy,
                    hole: slot.hole,
                }),
            });
        }
    }
    None
}

/// The sheet's nestable cut-outs, in stock space, smallest first (best fit).
fn hole_slots(layout: &SheetLayout, lines: &[NestLine], parts: &[Part]) -> Vec<HoleSlot> {
    let mut v = Vec::new();
    for pl in &layout.placements {
        let part = &parts[lines[pl.part_index].part];
        for (hi, h) in part.holes.iter().enumerate() {
            // A blind feature (a router `DEPTH_<mm>` pocket) leaves material
            // under it: not a cut-out a part can sit in.
            if h.blind {
                continue;
            }
            let points: Vec<Point> = h.points.iter().map(|p| pl.transform.apply(*p)).collect();
            if let Some(bbox) = BBox::from_points(points.iter().copied()) {
                v.push(HoleSlot {
                    host: CopyRef {
                        part: pl.part_index,
                        copy: pl.copy_index,
                    },
                    hole: hi,
                    points,
                    bbox,
                    area: h.area.abs(),
                });
            }
        }
    }
    v.sort_by(|a, b| a.area.total_cmp(&b.area));
    v
}

pub(crate) fn collision_ring<'a>(part: &'a Part, line: &NestLine) -> Cow<'a, [Point]> {
    if line.use_bounding_box {
        let bb = part.outer.bbox;
        Cow::Owned(vec![
            Point::new(bb.min_x, bb.min_y),
            Point::new(bb.max_x, bb.min_y),
            Point::new(bb.max_x, bb.max_y),
            Point::new(bb.min_x, bb.max_y),
        ])
    } else {
        Cow::Borrowed(&part.outer.points)
    }
}

/// A stock-space transform seating the copy in `slot`, or None.
fn try_slot(
    c: CopyRef,
    line: &NestLine,
    part: &Part,
    slot: &HoleSlot,
    layout: &SheetLayout,
    lines: &[NestLine],
    parts: &[Part],
    cfg: &NestConfig,
    required: f64,
    deadline: Instant,
) -> Option<Transform> {
    // The nominal shape to seat: the outline, or the outer bounding box when
    // the line nests by box (the solver's collision choice for that line).
    let local = collision_ring(part, line);

    // The host's cut-out wall provides clearance for the seat. If the host
    // itself sits in a cut-out, its placement also clears the ancestor walls.
    let mut excluded = vec![c, slot.host];
    let mut host = slot.host;
    while let Some(parent) = layout.placements.iter().find_map(|p| {
        (p.part_index == host.part && p.copy_index == host.copy)
            .then_some(p.host)
            .flatten()
    }) {
        host = CopyRef {
            part: parent.part_index,
            copy: parent.copy_index,
        };
        excluded.push(host);
    }
    let others: Vec<(Vec<Point>, BBox)> = layout
        .placements
        .iter()
        .filter_map(|pl| {
            if excluded.contains(&CopyRef {
                part: pl.part_index,
                copy: pl.copy_index,
            }) {
                return None;
            }
            let other_line = &lines[pl.part_index];
            let points = collision_ring(&parts[other_line.part], other_line)
                .iter()
                .map(|p| pl.transform.apply(*p))
                .collect::<Vec<_>>();
            let bbox = BBox::from_points(points.iter().copied())?;
            Some((points, bbox))
        })
        .collect();
    let (w, h) = (cfg.stock_width, cfg.stock_height);
    let m = cfg.edge_margin;

    for rot in batch::line_rotations(cfg, part, line) {
        for refl in [false, true]
            .into_iter()
            .filter(|f| !f || line.allow_mirror)
        {
            // Reflect across the local x axis, then rotate CCW: the
            // `Transform::apply` order, with no translation yet.
            let oriented: Vec<Point> = local
                .iter()
                .map(|p| Point::new(p.x, if refl { -p.y } else { p.y }))
                .map(|p| {
                    let r = rot.to_radians();
                    Point::new(p.x * r.cos() - p.y * r.sin(), p.x * r.sin() + p.y * r.cos())
                })
                .collect();
            let Some(ob) = BBox::from_points(oriented.iter().copied()) else {
                continue;
            };
            // The wall clearance must hold on both sides of the shape's
            // extent: its bounding box needs the spacing inside the hole's.
            if ob.width() + 2.0 * required > slot.bbox.width() + 1e-9
                || ob.height() + 2.0 * required > slot.bbox.height() + 1e-9
            {
                continue;
            }
            let lo_x = slot.bbox.min_x + required - ob.min_x;
            let hi_x = slot.bbox.max_x - required - ob.max_x;
            let lo_y = slot.bbox.min_y + required - ob.min_y;
            let hi_y = slot.bbox.max_y - required - ob.max_y;
            if hi_x < lo_x - 1e-9 || hi_y < lo_y - 1e-9 {
                continue;
            }
            // The translation samples, from the hole's lower-left outward, with
            // the far corner always tried: a tight fit at the ends is not
            // missed by the coarse step.
            let span_x = hi_x - lo_x;
            let span_y = hi_y - lo_y;
            let step = required.max(0.5).max(span_x / 100.0).max(span_y / 100.0);
            let xs: Vec<f64> = {
                let mut v = Vec::new();
                let mut x = lo_x;
                while x < hi_x - 1e-9 {
                    v.push(x);
                    x += step;
                }
                if v.last().is_none_or(|last| (hi_x - last).abs() > 1e-9) {
                    v.push(hi_x);
                }
                v
            };
            let ys: Vec<f64> = {
                let mut v = Vec::new();
                let mut y = lo_y;
                while y < hi_y - 1e-9 {
                    v.push(y);
                    y += step;
                }
                if v.last().is_none_or(|last| (hi_y - last).abs() > 1e-9) {
                    v.push(hi_y);
                }
                v
            };
            for ty in ys.iter() {
                'pos: for tx in xs.iter() {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    let t = Transform {
                        reflected: refl,
                        rotation_deg: rot,
                        tx: *tx,
                        ty: *ty,
                    };
                    let stock: Vec<Point> = local.iter().map(|p| t.apply(*p)).collect();
                    // The cut-out wall: no touch, no crossing, full spacing.
                    let d = sheet::min_ring_distance(&stock, &slot.points);
                    if d < 1e-9 || d + sheet::SPACING_TOL < required {
                        continue;
                    }
                    // Containment: with the rings that far apart, every vertex
                    // inside the hole ring means the whole shape inside it.
                    if !stock
                        .iter()
                        .all(|p| crate::geom::point_in_ring(*p, &slot.points))
                    {
                        continue;
                    }
                    // The stock margins: the shape sits in a hole that sits in a
                    // placed part that sits in the margins — checked anyway.
                    if stock.iter().any(|p| {
                        p.x < m - 1e-3 || p.y < m - 1e-3 || p.x > w - m + 1e-3 || p.y > h - m + 1e-3
                    }) {
                        continue;
                    }
                    // Every other copy's outline keeps the requested spacing
                    // (the host's outer ring is already out of `others`). The
                    // candidate's bounding box in stock space, for the prefilter.
                    let (cmin_x, cmax_x) = (ob.min_x + tx, ob.max_x + tx);
                    let (cmin_y, cmax_y) = (ob.min_y + ty, ob.max_y + ty);
                    for (opp, obb) in &others {
                        let x_gap = cmin_x.max(obb.min_x) - cmax_x.min(obb.max_x);
                        let y_gap = cmin_y.max(obb.min_y) - cmax_y.min(obb.max_y);
                        if x_gap > required || y_gap > required {
                            continue;
                        }
                        if sheet::min_ring_distance(&stock, opp) + sheet::SPACING_TOL < required
                            || crate::geom::point_in_ring(stock[0], opp)
                            || crate::geom::point_in_ring(opp[0], &stock)
                        {
                            continue 'pos;
                        }
                    }
                    return Some(t);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dxf::Primitive as P;
    use crate::part::assemble;
    use crate::sheet::SheetPlacement;

    /// A `w`×`h` outline with an optional `hw`×`hh` rectangular cut-out centred
    /// in it.
    fn plate_with_cutout(w: f64, h: f64, hw: Option<f64>) -> Part {
        let mut prims: Vec<P> = vec![P::Polyline {
            layer: "cut".into(),
            points: vec![
                Point::new(0.0, 0.0),
                Point::new(w, 0.0),
                Point::new(w, h),
                Point::new(0.0, h),
            ],
            bulges: vec![None; 4],
            closed: true,
        }];
        if let Some(cw) = hw {
            let ch = cw; // square cut-out
            let cx = (w - cw) / 2.0;
            let cy = (h - ch) / 2.0;
            prims.push(P::Polyline {
                layer: "cut".into(),
                points: vec![
                    Point::new(cx, cy),
                    Point::new(cx + cw, cy),
                    Point::new(cx + cw, cy + ch),
                    Point::new(cx, cy + ch),
                ],
                bulges: vec![None; 4],
                closed: true,
            });
        }
        assemble(&prims, &["cut".to_string()], &[], 0.05, 0.01)
            .unwrap()
            .parts
            .pop()
            .unwrap()
    }

    fn line(part: usize, quantity: u64) -> NestLine {
        NestLine {
            part,
            quantity,
            allow_mirror: false,
            grain: crate::GrainDir::Any,
            step_angle: 90.0,
            priority: 1,
            use_bounding_box: false,
            label: String::new(),
        }
    }

    /// A sheet with one host placement at the given transform and layout.
    fn sheet_with(
        host: (usize, usize),
        host_t: Transform,
        layout_extra: Vec<SheetPlacement>,
    ) -> BatchSheet {
        let mut placements = vec![SheetPlacement {
            part_index: host.0,
            copy_index: host.1,
            item_id: ((host.0 as u64) << 32) | host.1 as u64,
            transform: host_t,
            host: None,
        }];
        placements.extend(layout_extra);
        BatchSheet {
            copies: vec![CopyRef {
                part: host.0,
                copy: host.1,
            }],
            layout: SheetLayout {
                placements,
                strip_width: 100.0,
                utilization: 0.0,
                checked_gap_mm: None,
            },
            strip_width: 100.0,
            tries: 1,
        }
    }

    #[test]
    fn batch_uses_the_cutout_even_when_every_copy_fits_in_open_stock() {
        let parts = [
            plate_with_cutout(300.0, 300.0, None),
            plate_with_cutout(100.0, 100.0, Some(60.0)),
            plate_with_cutout(20.0, 20.0, None),
        ];
        // A fulfilled line keeps its index when the worker advances to a
        // smaller stock size, even if its part could not fit the new stock.
        let lines = [line(0, 0), line(1, 1), line(2, 1)];
        let mut cfg = NestConfig {
            stock_width: 200.0,
            stock_height: 130.0,
            edge_margin: 5.0,
            gap_x: 5.0,
            gap_y: 5.0,
            max_sheets: 1,
            ..Default::default()
        };
        let oracle = |instance: &crate::solver::SolverInstance| {
            Ok(crate::solver::SolverSolution {
                strip_width: 135.0,
                placed: instance
                    .items
                    .iter()
                    .map(|item| crate::solver::Placed {
                        item_id: item.id,
                        reflected: false,
                        rotation_deg: 0.0,
                        translation: [5.0 + 110.0 * (item.part_index - 1) as f64, 5.0],
                    })
                    .collect(),
            })
        };
        let ordinary = batch::run_batch(&lines, &parts, &cfg, oracle).unwrap();
        assert!(
            ordinary[0]
                .layout
                .placements
                .iter()
                .all(|p| p.host.is_none())
        );

        cfg.nest_in_cutouts = true;
        let nested = batch::run_batch(&lines, &parts, &cfg, oracle).unwrap();
        assert_eq!(nested[0].copies, ordinary[0].copies);
        assert_eq!(nested[0].layout.utilization, ordinary[0].layout.utilization);
        assert_eq!(
            nested[0].layout.placements[1].host,
            Some(HostRef {
                part_index: 1,
                copy_index: 0,
                hole: 0,
            })
        );
    }

    #[test]
    fn small_copies_seat_in_the_hole_while_they_fit() {
        // Host: a 100×100 plate with a 60×60 centred cut-out. Two 20 mm copies
        // fit side by side (45 mm across inside the 5 mm walls); a third does
        // not.
        let host = plate_with_cutout(100.0, 100.0, Some(60.0));
        let small = plate_with_cutout(20.0, 20.0, None);
        let parts = vec![host, small];
        let lines = vec![line(0, 1), line(1, 5)];
        let cfg = NestConfig {
            stock_width: 400.0,
            stock_height: 400.0,
            edge_margin: 10.0,
            gap_x: 5.0,
            gap_y: 5.0,
            chord_tol: 0.05,
            join_tol: 0.01,
            nest_in_cutouts: true,
            ..Default::default()
        };
        let mapping = StockMapping::from_config(&cfg).unwrap();
        let mut sheets = vec![sheet_with(
            (0, 0),
            Transform {
                reflected: false,
                rotation_deg: 0.0,
                tx: 100.0,
                ty: 100.0,
            },
            vec![],
        )];
        let mut remaining = (0..5).map(|i| CopyRef { part: 1, copy: i }).collect();
        let nested = pull_into_cutouts(
            &mut remaining,
            &mut sheets,
            &lines,
            &parts,
            &cfg,
            &mapping,
            Instant::now() + std::time::Duration::from_secs(10),
        );
        assert_eq!(
            nested, 4,
            "the 60 mm hole seats four 20 mm copies (a 2x2 with 5 mm gaps), not five"
        );
        assert_eq!(remaining.len(), 1, "the fifth copy waits for a later sheet");
        let pl = &sheets[0].layout.placements;
        assert_eq!(pl.len(), 5);
        let host_pts: Vec<Point> = parts[0].holes[0]
            .points
            .iter()
            .map(|p| pl[0].transform.apply(*p))
            .collect();
        for nested_pl in &pl[1..] {
            assert_eq!(
                nested_pl.host,
                Some(HostRef {
                    part_index: 0,
                    copy_index: 0,
                    hole: 0
                })
            );
            let stock: Vec<Point> = parts[1]
                .outer
                .points
                .iter()
                .map(|p| nested_pl.transform.apply(*p))
                .collect();
            let d = sheet::min_ring_distance(&stock, &host_pts);
            assert!(
                d + sheet::SPACING_TOL >= 5.0,
                "wall distance {d} must keep the 5 mm spacing"
            );
        }
    }

    #[test]
    fn a_copy_that_does_not_fit_stays_in_the_queue() {
        let host = plate_with_cutout(100.0, 100.0, Some(30.0));
        let small = plate_with_cutout(60.0, 20.0, None);
        let parts = vec![host, small];
        let lines = vec![line(0, 1), line(1, 1)];
        let cfg = NestConfig {
            stock_width: 400.0,
            stock_height: 400.0,
            edge_margin: 10.0,
            gap_x: 5.0,
            gap_y: 5.0,
            chord_tol: 0.05,
            join_tol: 0.01,
            nest_in_cutouts: true,
            ..Default::default()
        };
        let mapping = StockMapping::from_config(&cfg).unwrap();
        let mut sheets = vec![sheet_with(
            (0, 0),
            Transform {
                reflected: false,
                rotation_deg: 0.0,
                tx: 100.0,
                ty: 100.0,
            },
            vec![],
        )];
        let mut remaining = vec![CopyRef { part: 1, copy: 0 }];
        let nested = pull_into_cutouts(
            &mut remaining,
            &mut sheets,
            &lines,
            &parts,
            &cfg,
            &mapping,
            Instant::now() + std::time::Duration::from_secs(10),
        );
        assert_eq!(nested, 0);
        assert_eq!(remaining.len(), 1);
        assert_eq!(sheets[0].layout.placements.len(), 1);
    }

    /// A `w`×`h` outline with a `cw`×`ch` rectangular cut-out centred in it.
    fn plate_with_rect_cutout(w: f64, h: f64, cw: f64, ch: f64) -> Part {
        let mut prims: Vec<P> = vec![P::Polyline {
            layer: "cut".into(),
            points: vec![
                Point::new(0.0, 0.0),
                Point::new(w, 0.0),
                Point::new(w, h),
                Point::new(0.0, h),
            ],
            bulges: vec![None; 4],
            closed: true,
        }];
        let cx = (w - cw) / 2.0;
        let cy = (h - ch) / 2.0;
        prims.push(P::Polyline {
            layer: "cut".into(),
            points: vec![
                Point::new(cx, cy),
                Point::new(cx + cw, cy),
                Point::new(cx + cw, cy + ch),
                Point::new(cx, cy + ch),
            ],
            bulges: vec![None; 4],
            closed: true,
        });
        assemble(&prims, &["cut".to_string()], &[], 0.05, 0.01)
            .unwrap()
            .parts
            .pop()
            .unwrap()
    }

    #[test]
    fn rotations_are_honoured_for_a_seat() {
        // The copy is 30 wide × 50 tall. The cut-out is 60 wide × 40 tall with
        // 5 mm walls, leaving 50 × 30 of seat. At 0° the copy's 50 mm side
        // cannot pass the 30 mm clearance; turned 90° it is 50 wide × 30 tall
        // and fits exactly. So a seat exists only at the rotated orientation,
        // and the recorded rotation is that one, not 0°.
        let host = plate_with_rect_cutout(100.0, 100.0, 60.0, 40.0);
        let small = plate_with_cutout(30.0, 50.0, None);
        let parts = vec![host, small];
        let lines = vec![line(0, 1), line(1, 1)];
        let cfg = NestConfig {
            stock_width: 400.0,
            stock_height: 400.0,
            edge_margin: 10.0,
            gap_x: 5.0,
            gap_y: 5.0,
            chord_tol: 0.05,
            join_tol: 0.01,
            nest_in_cutouts: true,
            ..Default::default()
        };
        let mapping = StockMapping::from_config(&cfg).unwrap();
        let mut sheets = vec![sheet_with(
            (0, 0),
            Transform {
                reflected: false,
                rotation_deg: 0.0,
                tx: 100.0,
                ty: 100.0,
            },
            vec![],
        )];
        let mut remaining = vec![CopyRef { part: 1, copy: 0 }];
        let nested = pull_into_cutouts(
            &mut remaining,
            &mut sheets,
            &lines,
            &parts,
            &cfg,
            &mapping,
            Instant::now() + std::time::Duration::from_secs(10),
        );
        assert_eq!(nested, 1);
        let pl = &sheets[0].layout.placements[1];
        assert_eq!(pl.transform.rotation_deg, 90.0);
    }

    #[test]
    fn a_blind_feature_is_not_a_seat() {
        // A `DEPTH_5` pocket keeps material under it: the copy must not seat
        // there. Built by keeping layers (router mode).
        let prims = vec![
            P::Polyline {
                layer: "OUTLINE".into(),
                points: vec![
                    Point::new(0.0, 0.0),
                    Point::new(100.0, 0.0),
                    Point::new(100.0, 100.0),
                    Point::new(0.0, 100.0),
                ],
                bulges: vec![None; 4],
                closed: true,
            },
            P::Polyline {
                layer: "DEPTH_5".into(),
                points: vec![
                    Point::new(20.0, 20.0),
                    Point::new(80.0, 20.0),
                    Point::new(80.0, 80.0),
                    Point::new(20.0, 80.0),
                ],
                bulges: vec![None; 4],
                closed: true,
            },
        ];
        let legacy_host = crate::part::assemble_keeping_layers(
            &prims,
            &["OUTLINE".to_string(), "DEPTH_5".to_string()],
            &[],
            0.05,
            0.01,
        )
        .unwrap()
        .parts
        .pop()
        .unwrap();
        let cut_layers = ["OUTLINE".to_string(), "DEPTH_5".to_string()];
        let role_host = |blind_layers: &[String]| {
            crate::part::assemble_with_blind(
                &prims,
                &cut_layers,
                &[],
                blind_layers,
                0.05,
                0.01,
                true,
            )
            .unwrap()
            .parts
            .pop()
            .unwrap()
        };
        let lines = vec![line(0, 1), line(1, 1)];
        let cfg = NestConfig {
            stock_width: 400.0,
            stock_height: 400.0,
            edge_margin: 10.0,
            gap_x: 5.0,
            gap_y: 5.0,
            chord_tol: 0.05,
            join_tol: 0.01,
            nest_in_cutouts: true,
            ..Default::default()
        };
        let mapping = StockMapping::from_config(&cfg).unwrap();
        for (host, expected) in [
            (legacy_host, 0),
            (role_host(&["depth_5".into()]), 0),
            (role_host(&[]), 1),
        ] {
            assert_eq!(host.holes.len(), 1);
            let parts = [host, plate_with_cutout(20.0, 20.0, None)];
            let mut sheets = vec![sheet_with(
                (0, 0),
                Transform {
                    reflected: false,
                    rotation_deg: 0.0,
                    tx: 100.0,
                    ty: 100.0,
                },
                vec![],
            )];
            let mut remaining = vec![CopyRef { part: 1, copy: 0 }];
            let nested = pull_into_cutouts(
                &mut remaining,
                &mut sheets,
                &lines,
                &parts,
                &cfg,
                &mapping,
                Instant::now() + std::time::Duration::from_secs(10),
            );
            assert_eq!(nested, expected);
        }
    }

    #[test]
    fn the_option_off_is_a_noop() {
        let host = plate_with_cutout(100.0, 100.0, Some(60.0));
        let small = plate_with_cutout(20.0, 20.0, None);
        let parts = vec![host, small];
        let lines = vec![line(0, 1), line(1, 1)];
        let cfg = NestConfig {
            stock_width: 400.0,
            stock_height: 400.0,
            edge_margin: 10.0,
            gap_x: 5.0,
            gap_y: 5.0,
            chord_tol: 0.05,
            join_tol: 0.01,
            nest_in_cutouts: false,
            ..Default::default()
        };
        let mapping = StockMapping::from_config(&cfg).unwrap();
        let mut sheets = vec![sheet_with(
            (0, 0),
            Transform {
                reflected: false,
                rotation_deg: 0.0,
                tx: 100.0,
                ty: 100.0,
            },
            vec![],
        )];
        let mut remaining = vec![CopyRef { part: 1, copy: 0 }];
        let nested = pull_into_cutouts(
            &mut remaining,
            &mut sheets,
            &lines,
            &parts,
            &cfg,
            &mapping,
            Instant::now() + std::time::Duration::from_secs(10),
        );
        assert_eq!(nested, 0);
    }

    #[test]
    fn a_nested_copy_cannot_seat_in_its_own_host_when_too_big() {
        // Two 40×40 copies, one host with a 60×60 hole: only one seats, the
        // second would collide with the first inside the hole.
        let host = plate_with_cutout(100.0, 100.0, Some(60.0));
        let small = plate_with_cutout(40.0, 40.0, None);
        let parts = vec![host, small];
        let lines = vec![line(0, 1), line(1, 2)];
        let cfg = NestConfig {
            stock_width: 400.0,
            stock_height: 400.0,
            edge_margin: 10.0,
            gap_x: 5.0,
            gap_y: 5.0,
            chord_tol: 0.05,
            join_tol: 0.01,
            nest_in_cutouts: true,
            ..Default::default()
        };
        let mapping = StockMapping::from_config(&cfg).unwrap();
        let mut sheets = vec![sheet_with(
            (0, 0),
            Transform {
                reflected: false,
                rotation_deg: 0.0,
                tx: 100.0,
                ty: 100.0,
            },
            vec![],
        )];
        let mut remaining = vec![CopyRef { part: 1, copy: 0 }, CopyRef { part: 1, copy: 1 }];
        let nested = pull_into_cutouts(
            &mut remaining,
            &mut sheets,
            &lines,
            &parts,
            &cfg,
            &mapping,
            Instant::now() + std::time::Duration::from_secs(10),
        );
        assert_eq!(
            nested, 1,
            "the 60 mm hole with 5 mm walls holds one 40 mm copy"
        );
        assert_eq!(sheets[0].layout.placements.len(), 2);
    }
}
