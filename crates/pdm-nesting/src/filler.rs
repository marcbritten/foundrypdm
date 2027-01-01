//! Filler copies: optional parts that use the space a finished nest leaves over.
//!
//! A filler copy is never demand. The solver does not see it, it opens no sheet, and a copy that
//! fits nowhere is left out without an error. The pass runs on solved sheets, after every ordinary
//! copy is placed, and only adds placements: nothing already on a sheet moves.
//!
//! The through cut-outs of all sheets are filled first, smallest first, then the open stock. The
//! open stock is swept from the nesting corner, so the gaps between the parts fill before the
//! off-cut. A blind pocket is not a cut-out. Every seat keeps the part spacing from every other
//! part and from the cut-out wall, the sheet margin, and the clearance of the mounting holes.

use crate::batch::{self, BatchSheet, NestLine};
use crate::geom::{BBox, Point, Transform, point_in_ring};
use crate::mount::MountPlacement;
use crate::part::Part;
use crate::sheet::{self, CopyRef, HostRef, SheetError, StockMapping};
use crate::{NestConfig, NestingCorner};

/// The filler copies of one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillerDemand {
    /// Index into the lines slice.
    pub line: usize,
    /// The most copies to place.
    pub most: usize,
    /// The copy index of the first filler copy (after the line's ordinary copies).
    pub first_copy: usize,
}

/// A solved sheet to fill.
pub struct FillSheet<'a> {
    pub sheet: &'a mut BatchSheet,
    /// This sheet's stock width and height, mm.
    pub stock: (f64, f64),
    /// The mounting holes already on the sheet, and the least distance (mm) from a hole centre
    /// to a part outline.
    pub mounts: Option<(&'a MountPlacement, f64)>,
}

/// A placed part, in stock space.
struct Obstacle {
    copy: CopyRef,
    ring: Vec<Point>,
    bbox: BBox,
    /// Its through cut-outs.
    holes: Vec<Hole>,
}

struct Hole {
    index: usize,
    ring: Vec<Point>,
    bbox: BBox,
    area: f64,
}

/// What a sweep of one sheet needs.
struct Field {
    obstacles: Vec<Obstacle>,
    /// Mounting-hole centres and the distance a part keeps from them.
    keep_out: Vec<Point>,
    keep_out_dist: f64,
    required: f64,
    /// Sweep from the right / from the top.
    flip_x: bool,
    flip_y: bool,
}

/// Place filler copies on the solved `sheets`. `stop` ends the pass early (time limit, or the nest
/// was cancelled); the copies placed so far stay. Returns how many copies were placed.
pub fn fill_sheets(
    sheets: &mut [FillSheet<'_>],
    demand: &[FillerDemand],
    lines: &[NestLine],
    parts: &[Part],
    cfg: &NestConfig,
    stop: &dyn Fn() -> bool,
) -> Result<usize, SheetError> {
    let mut order: Vec<FillerDemand> = demand.iter().copied().filter(|d| d.most > 0).collect();
    if order.is_empty() {
        return Ok(0);
    }
    // Same order as the solver's demand: priority, then the larger part first.
    let area = |d: &FillerDemand| parts[lines[d.line].part].area;
    order.sort_by(|a, b| {
        (lines[a.line].priority.cmp(&lines[b.line].priority))
            .then(area(b).total_cmp(&area(a)))
            .then(a.line.cmp(&b.line))
    });
    let mut used = vec![0usize; order.len()];

    let mut fields = Vec::with_capacity(sheets.len());
    for s in sheets.iter() {
        let sheet_cfg = sheet_config(cfg, s.stock);
        fields.push((
            field(s, lines, parts, &StockMapping::from_config(&sheet_cfg)?),
            sheet_cfg,
        ));
    }
    'fill: for in_cutouts in [true, false] {
        for (s, (field, sheet_cfg)) in sheets.iter_mut().zip(fields.iter_mut()) {
            for (d, used) in order.iter().zip(used.iter_mut()) {
                let line = &lines[d.line];
                let part = &parts[line.part];
                for region in regions(field, sheet_cfg, in_cutouts) {
                    for (rot, reflected) in orientations(sheet_cfg, part, line) {
                        if *used >= d.most {
                            break;
                        }
                        if stop() {
                            break 'fill;
                        }
                        let seats = sweep(
                            field, part, line, d, used, region, rot, reflected, stop,
                        );
                        for (copy, transform, host) in seats {
                            add_to_sheet(s, part, copy, transform, host, sheet_cfg)?;
                        }
                    }
                }
            }
        }
    }
    Ok(used.iter().sum())
}

fn sheet_config(cfg: &NestConfig, stock: (f64, f64)) -> NestConfig {
    let mut c = cfg.clone();
    (c.stock_width, c.stock_height) = stock;
    c
}

fn orientations(cfg: &NestConfig, part: &Part, line: &NestLine) -> Vec<(f64, bool)> {
    let flips: &[bool] = if line.allow_mirror { &[false, true] } else { &[false] };
    batch::line_rotations(cfg, part, line)
        .into_iter()
        .flat_map(|rot| flips.iter().map(move |f| (rot, *f)))
        .collect()
}

fn field(s: &FillSheet<'_>, lines: &[NestLine], parts: &[Part], mapping: &StockMapping) -> Field {
    let obstacles = s
        .sheet
        .layout
        .placements
        .iter()
        .filter_map(|pl| {
            let line = &lines[pl.part_index];
            let copy = CopyRef {
                part: pl.part_index,
                copy: pl.copy_index,
            };
            obstacle(copy, &parts[line.part], line, &pl.transform)
        })
        .collect();
    Field {
        obstacles,
        keep_out: s
            .mounts
            .iter()
            .flat_map(|(m, _)| m.holes.iter().map(|h| Point::new(h.x, h.y)))
            .collect(),
        keep_out_dist: s.mounts.map_or(0.0, |(_, d)| d),
        required: mapping.spacing(),
        flip_x: matches!(
            mapping.corner,
            NestingCorner::LowerRight | NestingCorner::UpperRight
        ),
        flip_y: matches!(
            mapping.corner,
            NestingCorner::UpperLeft | NestingCorner::UpperRight
        ),
    }
}

fn obstacle(copy: CopyRef, part: &Part, line: &NestLine, t: &Transform) -> Option<Obstacle> {
    let placed = |pts: &[Point]| pts.iter().map(|p| t.apply(*p)).collect::<Vec<_>>();
    let ring = placed(&crate::cutouts::collision_ring(part, line));
    let holes = part
        .holes
        .iter()
        .enumerate()
        .filter(|(_, h)| !h.blind)
        .filter_map(|(index, h)| {
            let ring = placed(&h.points);
            Some(Hole {
                index,
                bbox: BBox::from_points(ring.iter().copied())?,
                ring,
                area: h.area.abs(),
            })
        })
        .collect();
    Some(Obstacle {
        copy,
        bbox: BBox::from_points(ring.iter().copied())?,
        ring,
        holes,
    })
}

/// The boxes to sweep: every cut-out less the spacing, smallest first, or the stock less its margin.
fn regions(field: &Field, cfg: &NestConfig, in_cutouts: bool) -> Vec<BBox> {
    if !in_cutouts {
        let m = cfg.edge_margin;
        return vec![BBox {
            min_x: m,
            min_y: m,
            max_x: cfg.stock_width - m,
            max_y: cfg.stock_height - m,
        }];
    }
    let mut holes: Vec<&Hole> = field.obstacles.iter().flat_map(|o| &o.holes).collect();
    holes.sort_by(|a, b| a.area.total_cmp(&b.area));
    let r = field.required;
    holes
        .iter()
        .map(|h| BBox {
            min_x: h.bbox.min_x + r,
            min_y: h.bbox.min_y + r,
            max_x: h.bbox.max_x - r,
            max_y: h.bbox.max_y - r,
        })
        .collect()
}

/// One axis of a sweep: offsets `0..=span` from the corner side, as translations `lo..=hi`.
#[derive(Clone, Copy)]
struct Axis {
    lo: f64,
    hi: f64,
    flip: bool,
    step: f64,
}

impl Axis {
    /// None when the shape (`min..max` before its translation) does not fit the region.
    fn new(region: (f64, f64), shape: (f64, f64), flip: bool, required: f64) -> Option<Self> {
        let (lo, hi) = (region.0 - shape.0, region.1 - shape.1);
        if hi < lo - 1e-9 {
            return None;
        }
        let hi = hi.max(lo);
        Some(Self {
            lo,
            hi,
            flip,
            step: (required / 2.0).clamp(0.5, 5.0).max((hi - lo) / 400.0),
        })
    }

    fn span(&self) -> f64 {
        self.hi - self.lo
    }

    fn translation(&self, offset: f64) -> f64 {
        if self.flip { self.hi - offset } else { self.lo + offset }
    }

    /// The offset of a translation, when it is on this axis.
    fn offset(&self, translation: f64) -> Option<f64> {
        let o = if self.flip { self.hi - translation } else { translation - self.lo };
        (o >= 0.0 && o <= self.span()).then_some(o)
    }

    /// The next offset to try: a step further, or a nearer spot that touches a neighbour's
    /// clearance (`stops`), or the far end. None past the end.
    fn next(&self, offset: f64, stops: &[f64]) -> Option<f64> {
        if offset >= self.span() - 1e-9 {
            return None;
        }
        let limit = (offset + self.step).min(self.span());
        Some(
            stops
                .iter()
                .copied()
                .filter(|s| *s > offset + 1e-6)
                .fold(limit, f64::min),
        )
    }
}

/// The offsets where the shape's extent (`min..max`) sits exactly the spacing from an obstacle:
/// beside its outer box, and against the walls of its cut-outs.
fn stops_for<'a>(
    axis: &Axis,
    shape: (f64, f64),
    required: f64,
    obstacles: impl Iterator<Item = &'a Obstacle>,
    side: fn(&BBox) -> (f64, f64),
) -> Vec<f64> {
    let mut v = Vec::new();
    for o in obstacles {
        let (min, max) = side(&o.bbox);
        v.extend(axis.offset(max + required - shape.0));
        v.extend(axis.offset(min - required - shape.1));
        for h in &o.holes {
            let (min, max) = side(&h.bbox);
            v.extend(axis.offset(min + required - shape.0));
            v.extend(axis.offset(max - required - shape.1));
        }
    }
    v
}

type Seat = (CopyRef, Transform, Option<HostRef>);

/// Sweep one orientation over `region`, column by column from the corner side, and seat a copy at
/// every free spot. A spot refused once stays refused (the sheet only gets fuller), so one sweep
/// is enough. The seats are added to `field` as they are found.
#[allow(clippy::too_many_arguments)]
fn sweep(
    field: &mut Field,
    part: &Part,
    line: &NestLine,
    demand: &FillerDemand,
    used: &mut usize,
    region: BBox,
    rotation_deg: f64,
    reflected: bool,
    stop: &dyn Fn() -> bool,
) -> Vec<Seat> {
    let mut seats = Vec::new();
    let turned = Transform {
        reflected,
        rotation_deg,
        tx: 0.0,
        ty: 0.0,
    };
    let shape: Vec<Point> = crate::cutouts::collision_ring(part, line)
        .iter()
        .map(|p| turned.apply(*p))
        .collect();
    let Some(sb) = BBox::from_points(shape.iter().copied()) else {
        return seats;
    };
    let required = field.required;
    let (sx, sy) = ((sb.min_x, sb.max_x), (sb.min_y, sb.max_y));
    let (Some(ax), Some(ay)) = (
        Axis::new((region.min_x, region.max_x), sx, field.flip_x, required),
        Axis::new((region.min_y, region.max_y), sy, field.flip_y, required),
    ) else {
        return seats;
    };
    let side_x: fn(&BBox) -> (f64, f64) = |b| (b.min_x, b.max_x);
    let side_y: fn(&BBox) -> (f64, f64) = |b| (b.min_y, b.max_y);
    let mut stops_x = stops_for(&ax, sx, required, field.obstacles.iter(), side_x);
    let mut u = Some(0.0);
    while let Some(du) = u {
        if stop() {
            break;
        }
        let tx = ax.translation(du);
        // Only the parts that reach this column can block it.
        let mut near: Vec<usize> = (0..field.obstacles.len())
            .filter(|&i| {
                let b = &field.obstacles[i].bbox;
                b.min_x < sb.max_x + tx + required && b.max_x > sb.min_x + tx - required
            })
            .collect();
        let stops_y = stops_for(
            &ay,
            sy,
            required,
            near.iter().map(|&i| &field.obstacles[i]),
            side_y,
        );
        let mut v = Some(0.0);
        while let Some(dv) = v {
            if *used >= demand.most {
                return seats;
            }
            let ty = ay.translation(dv);
            let Some(host) = seat_at(field, &near, &shape, &sb, tx, ty) else {
                v = ay.next(dv, &stops_y);
                continue;
            };
            let transform = Transform { tx, ty, ..turned };
            let copy = CopyRef {
                part: demand.line,
                copy: demand.first_copy + *used,
            };
            let Some(placed) = obstacle(copy, part, line, &transform) else {
                return seats;
            };
            stops_x.extend(stops_for(&ax, sx, required, std::iter::once(&placed), side_x));
            near.push(field.obstacles.len());
            field.obstacles.push(placed);
            seats.push((copy, transform, host));
            *used += 1;
            // Straight past the copy just placed.
            let past = dv + sb.max_y - sb.min_y + required;
            v = (past <= ay.span()).then_some(past);
        }
        u = ax.next(du, &stops_x);
    }
    seats
}

/// Whether the shape may sit at this translation: None when not, else the cut-out it sits in (the
/// innermost one), or `Some(None)` in open stock.
fn seat_at(
    field: &Field,
    near: &[usize],
    shape: &[Point],
    sb: &BBox,
    tx: f64,
    ty: f64,
) -> Option<Option<HostRef>> {
    let required = field.required;
    let bbox = BBox {
        min_x: sb.min_x + tx,
        min_y: sb.min_y + ty,
        max_x: sb.max_x + tx,
        max_y: sb.max_y + ty,
    };
    let mut ring: Option<Vec<Point>> = None;
    let mut host: Option<(f64, HostRef)> = None;
    for o in near.iter().map(|&i| &field.obstacles[i]) {
        if !boxes_within(&bbox, &o.bbox, required) {
            continue;
        }
        let ring = ring.get_or_insert_with(|| {
            shape.iter().map(|p| Point::new(p.x + tx, p.y + ty)).collect()
        });
        if point_in_ring(ring[0], &o.ring) {
            // Inside the part's outline: only a through cut-out has room.
            let hole = o.holes.iter().find(|h| {
                boxes_within(&bbox, &h.bbox, 0.0)
                    && point_in_ring(ring[0], &h.ring)
                    && !closer_than(ring, &bbox, &h.ring, required)
            })?;
            if host.is_none_or(|(area, _)| hole.area < area) {
                host = Some((
                    hole.area,
                    HostRef {
                        part_index: o.copy.part,
                        copy_index: o.copy.copy,
                        hole: hole.index,
                    },
                ));
            }
        } else if closer_than(ring, &bbox, &o.ring, required) || point_in_ring(o.ring[0], ring) {
            return None;
        }
    }
    let r = field.keep_out_dist;
    for c in &field.keep_out {
        let point = BBox {
            min_x: c.x,
            min_y: c.y,
            max_x: c.x,
            max_y: c.y,
        };
        if !boxes_within(&bbox, &point, r) {
            continue;
        }
        let ring = ring.get_or_insert_with(|| {
            shape.iter().map(|p| Point::new(p.x + tx, p.y + ty)).collect()
        });
        if point_in_ring(*c, ring) || closer_than(ring, &bbox, &[*c], r) {
            return None;
        }
    }
    Some(host.map(|(_, h)| h))
}

fn boxes_within(a: &BBox, b: &BBox, d: f64) -> bool {
    a.min_x - b.max_x <= d && b.min_x - a.max_x <= d && a.min_y - b.max_y <= d && b.min_y - a.max_y <= d
}

/// Whether two rings come closer than `required` (less the layout check's tolerance). `a_box` is
/// the box of `a`. Only segments whose boxes are that close are measured.
fn closer_than(a: &[Point], a_box: &BBox, b: &[Point], required: f64) -> bool {
    let limit = required - sheet::SPACING_TOL;
    let seg_box = |p: Point, q: Point| BBox {
        min_x: p.x.min(q.x),
        min_y: p.y.min(q.y),
        max_x: p.x.max(q.x),
        max_y: p.y.max(q.y),
    };
    (0..b.len()).any(|j| {
        let (q1, q2) = (b[j], b[(j + 1) % b.len()]);
        let qb = seg_box(q1, q2);
        boxes_within(a_box, &qb, required)
            && (0..a.len()).any(|i| {
                let (p1, p2) = (a[i], a[(i + 1) % a.len()]);
                boxes_within(&seg_box(p1, p2), &qb, required)
                    && sheet::seg_seg_dist(p1, p2, q1, q2) < limit
            })
    })
}

/// Record a seated copy on its sheet.
fn add_to_sheet(
    s: &mut FillSheet<'_>,
    part: &Part,
    copy: CopyRef,
    transform: Transform,
    host: Option<HostRef>,
    cfg: &NestConfig,
) -> Result<(), SheetError> {
    let mapping = StockMapping::from_config(cfg)?;
    let sheet = &mut *s.sheet;
    // The strip must still reach the outermost part, measured from the nesting corner's side.
    if let Some(b) = BBox::from_points(part.outer.points.iter().map(|p| transform.apply(*p))) {
        let reach = match mapping.corner {
            NestingCorner::LowerRight | NestingCorner::UpperRight => cfg.stock_width - b.min_x,
            _ => b.max_x,
        };
        let strip = reach + mapping.gap_x.max(mapping.gap_y) / 2.0 - mapping.offset.x;
        sheet.strip_width = sheet.strip_width.max(strip);
        sheet.layout.strip_width = sheet.layout.strip_width.max(strip);
    }
    sheet.layout.utilization += part.area / (cfg.stock_width * cfg.stock_height);
    sheet.layout.placements.push(sheet::SheetPlacement {
        part_index: copy.part,
        copy_index: copy.copy,
        item_id: sheet::assign_item_ids(&[copy])[0],
        transform,
        host,
    });
    sheet.copies.push(copy);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GrainDir;
    use crate::dxf::Primitive as P;
    use crate::mount::MountHole;
    use crate::part::assemble;
    use crate::sheet::{SheetLayout, SheetPlacement};

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64, layer: &str) -> P {
        P::Polyline {
            layer: layer.into(),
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

    fn plate(w: f64, h: f64, hole: Option<(f64, f64, f64, f64)>) -> Part {
        let mut prims = vec![rect(0.0, 0.0, w, h, "cut")];
        prims.extend(hole.map(|(a, b, c, d)| rect(a, b, c, d, "cut")));
        let mut a = assemble(&prims, &["cut".to_string()], &[], 0.05, 0.01).unwrap();
        a.parts.pop().unwrap()
    }

    fn line(part: usize) -> NestLine {
        NestLine {
            part,
            quantity: 0,
            allow_mirror: false,
            grain: GrainDir::Any,
            step_angle: 90.0,
            priority: 1,
            use_bounding_box: false,
            label: String::new(),
        }
    }

    fn cfg(w: f64, h: f64) -> NestConfig {
        NestConfig {
            stock_width: w,
            stock_height: h,
            edge_margin: 10.0,
            gap_x: 5.0,
            gap_y: 5.0,
            ..Default::default()
        }
    }

    /// A sheet with copy 0 of line 0 at (x, y).
    fn sheet_at(x: f64, y: f64) -> BatchSheet {
        let copy = CopyRef { part: 0, copy: 0 };
        BatchSheet {
            copies: vec![copy],
            layout: SheetLayout {
                placements: vec![SheetPlacement {
                    part_index: 0,
                    copy_index: 0,
                    item_id: 0,
                    transform: Transform {
                        reflected: false,
                        rotation_deg: 0.0,
                        tx: x,
                        ty: y,
                    },
                    host: None,
                }],
                strip_width: 50.0,
                utilization: 0.0,
                checked_gap_mm: None,
            },
            strip_width: 50.0,
            tries: 1,
        }
    }

    fn fill(sheet: &mut BatchSheet, parts: &[Part], most: usize, cfg: &NestConfig) -> usize {
        let lines: Vec<NestLine> = (0..parts.len()).map(line).collect();
        let demand = [FillerDemand {
            line: 1,
            most,
            first_copy: 0,
        }];
        let mut sheets = [FillSheet {
            sheet,
            stock: (cfg.stock_width, cfg.stock_height),
            mounts: None,
        }];
        fill_sheets(&mut sheets, &demand, &lines, parts, cfg, &|| false).unwrap()
    }

    /// Every pair keeps the spacing (a hosted copy against its cut-out wall), all inside the margin.
    fn assert_valid(sheet: &BatchSheet, parts: &[Part], cfg: &NestConfig) {
        let pls = &sheet.layout.placements;
        let ring = |p: &SheetPlacement| -> Vec<Point> {
            let pts = &parts[p.part_index].outer.points;
            pts.iter().map(|q| p.transform.apply(*q)).collect()
        };
        for (i, a) in pls.iter().enumerate() {
            let ra = ring(a);
            for p in &ra {
                assert!(p.x >= 10.0 - 1e-6 && p.x <= cfg.stock_width - 10.0 + 1e-6);
                assert!(p.y >= 10.0 - 1e-6 && p.y <= cfg.stock_height - 10.0 + 1e-6);
            }
            for b in &pls[i + 1..] {
                let rb = ring(b);
                let hosted = b.host.is_some_and(|h| {
                    h.part_index == a.part_index && h.copy_index == a.copy_index
                });
                let against: Vec<Point> = if hosted {
                    let hole = &parts[a.part_index].holes[b.host.unwrap().hole];
                    hole.points.iter().map(|q| a.transform.apply(*q)).collect()
                } else {
                    assert!(!point_in_ring(rb[0], &ra) && !point_in_ring(ra[0], &rb));
                    ra.clone()
                };
                let d = sheet::min_ring_distance(&against, &rb);
                assert!(d + 2.0 * sheet::SPACING_TOL >= 5.0, "distance {d}");
            }
        }
    }

    #[test]
    fn fillers_take_the_cutout_then_the_open_stock() {
        // The cut-out has 50 x 50 of room: four 20 mm copies with 5 mm between them.
        let parts = [
            plate(100.0, 100.0, Some((20.0, 20.0, 80.0, 80.0))),
            plate(20.0, 20.0, None),
        ];
        let cfg = cfg(200.0, 120.0);
        let mut sheet = sheet_at(10.0, 10.0);
        assert_eq!(fill(&mut sheet, &parts, 6, &cfg), 6);
        assert_valid(&sheet, &parts, &cfg);
        let hosted = |p: &SheetPlacement| p.host.is_some();
        assert!(sheet.layout.placements[1..5].iter().all(hosted));
        assert!(!sheet.layout.placements[5..].iter().any(hosted));
        assert_eq!(sheet.copies.len(), 7);
    }

    #[test]
    fn fillers_pack_a_leftover_strip_and_stop_without_an_error() {
        // 75 x 100 of open stock right of the plate: 3 x 4 copies of 20 mm (5 mm apart).
        let parts = [plate(100.0, 100.0, None), plate(20.0, 20.0, None)];
        let cfg = cfg(200.0, 120.0);
        let mut sheet = sheet_at(10.0, 10.0);
        assert_eq!(fill(&mut sheet, &parts, 500, &cfg), 12);
        assert_valid(&sheet, &parts, &cfg);
        assert!(sheet.strip_width > 150.0, "the strip reaches the fillers");
        // The next pass finds no room.
        assert_eq!(fill(&mut sheet, &parts, 1, &cfg), 0);
    }

    #[test]
    fn the_open_stock_fills_from_the_nesting_corner() {
        let parts = [plate(100.0, 100.0, None), plate(20.0, 20.0, None)];
        for (corner, at, want) in [
            (NestingCorner::LowerLeft, (10.0, 10.0), (110.0, 115.0)),
            (NestingCorner::UpperRight, (290.0, 90.0), (270.0, 65.0)),
        ] {
            let mut cfg = cfg(400.0, 200.0);
            cfg.nesting_corner = corner;
            let mut sheet = sheet_at(at.0, at.1);
            fill(&mut sheet, &parts, 13, &cfg);
            assert_valid(&sheet, &parts, &cfg);
            let boxes: Vec<BBox> = sheet.layout.placements[1..]
                .iter()
                .map(|p| {
                    let pts = parts[1].outer.points.iter().map(|q| p.transform.apply(*q));
                    BBox::from_points(pts).unwrap()
                })
                .collect();
            // Three copies fit in each column beside the plate, so the 13th starts the fifth one:
            // the gap is full before the rest of the stock is used.
            let last = boxes.last().unwrap();
            assert!(
                (last.min_x - want.0).abs() < 1e-3 && (last.min_y - want.1).abs() < 1e-3,
                "{corner:?}: {last:?}"
            );
        }
    }

    #[test]
    fn a_blind_pocket_takes_no_filler() {
        let prims = [
            rect(0.0, 0.0, 100.0, 100.0, "OUTLINE"),
            rect(20.0, 20.0, 80.0, 80.0, "DEPTH_5"),
        ];
        let layers = ["OUTLINE".to_string(), "DEPTH_5".to_string()];
        let mut a =
            crate::part::assemble_keeping_layers(&prims, &layers, &[], 0.05, 0.01).unwrap();
        let parts = [a.parts.pop().unwrap(), plate(20.0, 20.0, None)];
        assert!(parts[0].holes[0].blind);
        let mut sheet = sheet_at(10.0, 10.0);
        assert_eq!(fill(&mut sheet, &parts, 4, &cfg(120.0, 120.0)), 0);
    }

    #[test]
    fn fillers_keep_clear_of_the_mounting_holes() {
        let parts = [plate(100.0, 100.0, None), plate(20.0, 20.0, None)];
        let cfg = cfg(200.0, 120.0);
        let mut sheet = sheet_at(10.0, 10.0);
        let mounts = MountPlacement {
            holes: vec![MountHole {
                x: 150.0,
                y: 60.0,
                diameter: 5.0,
            }],
            achieved_clearance: None,
            enough_room: true,
            note: None,
        };
        let demand = [FillerDemand {
            line: 1,
            most: 50,
            first_copy: 0,
        }];
        let mut sheets = [FillSheet {
            sheet: &mut sheet,
            stock: (200.0, 120.0),
            mounts: Some((&mounts, 15.0)),
        }];
        let lines = [line(0), line(1)];
        let n = fill_sheets(&mut sheets, &demand, &lines, &parts, &cfg, &|| false).unwrap();
        assert!(n > 0 && n < 12, "{n}");
        assert_valid(&sheet, &parts, &cfg);
        for p in &sheet.layout.placements[1..] {
            let ring: Vec<Point> =
                parts[1].outer.points.iter().map(|q| p.transform.apply(*q)).collect();
            let hole = [Point::new(150.0, 60.0)];
            assert!(sheet::min_ring_distance(&ring, &hole) >= 15.0 - 0.01);
            assert!(!point_in_ring(hole[0], &ring));
        }
    }

    #[test]
    fn a_stop_keeps_the_sheet_as_it_was() {
        let parts = [plate(100.0, 100.0, None), plate(20.0, 20.0, None)];
        let mut sheet = sheet_at(10.0, 10.0);
        let demand = [FillerDemand {
            line: 1,
            most: 5,
            first_copy: 0,
        }];
        let mut sheets = [FillSheet {
            sheet: &mut sheet,
            stock: (200.0, 120.0),
            mounts: None,
        }];
        let lines = [line(0), line(1)];
        let cfg = cfg(200.0, 120.0);
        let n = fill_sheets(&mut sheets, &demand, &lines, &parts, &cfg, &|| true).unwrap();
        assert_eq!((n, sheet.copies.len()), (0, 1));
    }
}
