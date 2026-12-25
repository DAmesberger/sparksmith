//! Panel geometry resolution, panelized production helpers and `fabcheck::panel`
//! integration.
//!
//! A [`PanelSpec`] stored on `Project::production.panel` is resolved against
//! the unit board outline into concrete slot transforms, panel bounds, V-score
//! lines, mouse-bite perforation drills, tooling holes, rail fiducials and
//! projected part overhangs.
use super::assembly::{self, BottomRotation, PlacementConvention, PlacementOrigin, PlacementRow};
use super::drill::{self, DrillHole, HoleFeature, HoleFunction};
use super::gerber::{Aperture, Seg, Writer};
use super::snapshot::Identity;
use super::{FabFile, FabricationOptions, FileGroup};
use crate::completeness;
use crate::diagnostics::{Error, Result};
use crate::geometry::{Bounds, Point, Transform2};
use crate::instances;
use crate::layout::board_edge::BoardEdges;
use crate::layout::{self, CopperRing};
use crate::library::PackageModel;
use crate::model::panel::{DepanelMethod, MouseBiteSpec, PanelEdge, PanelLayout, PanelSpec};
use crate::model::{Layer, Project, ViaFill};
use sparksmith_fabcheck::panel::{
    self as fc_panel, Box2, FiducialCheck, MouseBiteParams, PanelCheckInput, PanelCheckReport,
    PanelOverhang, PanelRuleConfig, PanelSlotBox, ToolingHoleCheck, VScoreSegment,
};
use std::collections::BTreeSet;

/// Pen diameter used on `{stem}-vscore.gbr`, mm.
pub const VSCORE_PEN_MM: f64 = 0.1;

/// Orientation of a V-score cut line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VScoreAxis {
    Horizontal,
    Vertical,
}

/// One resolved V-score cut line across the panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VScoreLine {
    pub from: Point,
    pub to: Point,
    pub axis: VScoreAxis,
}

/// One placed unit-board slot inside the panel.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedSlot {
    pub index: usize,
    pub col: Option<u32>,
    pub row: Option<u32>,
    pub label: String,
    /// Lower-left corner of the slot's occupied bounding box in panel mm.
    pub origin_mm: Point,
    /// Counter-clockwise rotation in whole degrees (`0`, `90`, `180`, `270`).
    pub rotation_deg: u16,
    /// Transform mapping unit-board mm to panel mm.
    pub transform: Transform2,
    /// Occupied bounding box of the unit board outline in panel mm.
    pub box_mm: Box2,
}

/// One resolved global fiducial on the panel rails.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedFiducial {
    pub at: Point,
    pub pad_dia_mm: f64,
    pub mask_dia_mm: f64,
    pub side: Layer,
}

/// Overhang of one placed component body past the unit board outline.
#[derive(Clone, Debug, PartialEq)]
pub struct UnitOverhang {
    pub designator: String,
    pub layer: Layer,
    /// Body box in unit-board mm.
    pub body: Bounds,
    /// Overhang distance past each cardinal edge of the unit board, mm (`> 0`
    /// means the body extends past that edge).
    pub north_mm: f64,
    pub south_mm: f64,
    pub east_mm: f64,
    pub west_mm: f64,
}

impl UnitOverhang {
    pub fn max_mm(&self) -> f64 {
        self.north_mm
            .max(self.south_mm)
            .max(self.east_mm)
            .max(self.west_mm)
    }

    /// Which cardinal unit edges this body overhangs.
    pub fn edges(&self) -> Vec<PanelEdge> {
        let mut out = Vec::new();
        if self.north_mm > 1e-4 {
            out.push(PanelEdge::North);
        }
        if self.south_mm > 1e-4 {
            out.push(PanelEdge::South);
        }
        if self.east_mm > 1e-4 {
            out.push(PanelEdge::East);
        }
        if self.west_mm > 1e-4 {
            out.push(PanelEdge::West);
        }
        out
    }
}

/// Complete resolved geometry of a panelized project.
#[derive(Clone, Debug)]
pub struct ResolvedPanel {
    pub unit_bounds: Bounds,
    pub panel_bounds: Box2,
    pub rails_mm: [f64; 4],
    pub slots: Vec<ResolvedSlot>,
    pub vscores: Vec<VScoreLine>,
    pub tooling_holes: Vec<DrillHole>,
    pub mouse_bite_holes: Vec<DrillHole>,
    pub fiducials: Vec<ResolvedFiducial>,
    pub unit_overhangs: Vec<UnitOverhang>,
    pub panel_overhangs: Vec<PanelOverhang>,
    pub inter_board_gap_mm: Option<f64>,
}

/// Compute the rigid 2D transform mapping unit-board coordinates (whose outline
/// has bounding box `unit_bounds`) into panel space so its rotated outline's
/// lower-left corner lands at `origin_mm`.
pub fn slot_transform(unit_bounds: Bounds, origin_mm: Point, rotation_deg: u16) -> Transform2 {
    let [min_x, min_y] = unit_bounds.min;
    let [max_x, max_y] = unit_bounds.max;
    let translate = match rotation_deg % 360 {
        90 => [origin_mm[0] + max_y, origin_mm[1] - min_x],
        180 => [origin_mm[0] + max_x, origin_mm[1] + max_y],
        270 => [origin_mm[0] - min_y, origin_mm[1] + max_x],
        _ => [origin_mm[0] - min_x, origin_mm[1] - min_y],
    };
    Transform2 {
        translate,
        rotation_deg: f64::from(rotation_deg % 360),
        mirror: false,
    }
}

/// Collect every fitted component body that overhangs the unit board outline,
/// combining `layout::bodies::bodies(project)`, package model / envelope
/// bounds, and `BoardEdges::overhang`.
pub fn unit_overhangs(project: &Project) -> Vec<UnitOverhang> {
    let unit_bounds = project.board().bounds();
    let edges = BoardEdges::of(project);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    // First use `layout::bodies::bodies` for every part with lead contacts.
    let report = layout::bodies::bodies(project);
    for placed in &report.parts {
        seen.insert(placed.instance);
        if let Some(ov) = overhang_from_box(
            &placed.designator,
            placed.layer,
            placed.body,
            unit_bounds,
            &edges,
        ) {
            out.push(ov);
        }
    }

    // Also inspect all remaining fitted placements (e.g. parts using envelope
    // models or part files without stored lead contacts) so no overhanging
    // connector or shroud is ever missed.
    for placement in &project.placements {
        if seen.contains(&placement.instance) {
            continue;
        }
        let Some(inst) = project.instance(placement.instance) else {
            continue;
        };
        let decision = completeness::assembly(project, inst);
        if !decision.populated() {
            continue;
        }
        let Some(physical) = instances::variants::fitted(project, inst).physical else {
            continue;
        };
        let package = &physical.package.definition;
        let corners = match &package.model {
            PackageModel::PartFile(part) => {
                let [lo, hi] = part.derived.bounds();
                std::array::from_fn(|i| {
                    [
                        if i & 1 == 0 { lo[0] } else { hi[0] },
                        if i & 2 == 0 { lo[1] } else { hi[1] },
                        if i & 4 == 0 { lo[2] } else { hi[2] },
                    ]
                })
            }
            _ => package.envelope_corners(),
        };
        let Ok(to_board) = layout::model_to_board(placement, package, &project.stackup) else {
            continue;
        };
        let projected = corners.map(|c| {
            let p = to_board.apply(c);
            [p[0], p[1]]
        });
        let Some(body) = Bounds::of(projected) else {
            continue;
        };
        if let Some(ov) =
            overhang_from_box(&inst.designator, placement.layer, body, unit_bounds, &edges)
        {
            out.push(ov);
        }
    }

    out.sort_by_key(|a| instances::designator_key(&a.designator));
    out
}

fn overhang_from_box(
    designator: &str,
    layer: Layer,
    body: Bounds,
    unit_bounds: Bounds,
    edges: &BoardEdges,
) -> Option<UnitOverhang> {
    let ring = CopperRing::of_shape(
        &crate::geometry::Shape::Rect {
            a: body.min,
            b: body.max,
            radius: 0.0,
        },
        false,
    );
    let off = edges.overhang(&ring);
    let north = (body.max[1] - unit_bounds.max[1]).max(0.0);
    let south = (unit_bounds.min[1] - body.min[1]).max(0.0);
    let east = (body.max[0] - unit_bounds.max[0]).max(0.0);
    let west = (unit_bounds.min[0] - body.min[0]).max(0.0);
    if off <= 1e-4 && north <= 1e-4 && south <= 1e-4 && east <= 1e-4 && west <= 1e-4 {
        return None;
    }
    Some(UnitOverhang {
        designator: designator.to_owned(),
        layer,
        body,
        north_mm: north,
        south_mm: south,
        east_mm: east,
        west_mm: west,
    })
}

impl ResolvedPanel {
    /// Resolve `spec` against `project`'s board outline and placed parts.
    pub fn resolve(project: &Project, spec: &PanelSpec) -> Result<Self> {
        spec.validate()?;
        let unit_bounds = project.board().bounds();
        let unit_w = unit_bounds.size()[0];
        let unit_h = unit_bounds.size()[1];
        if unit_w <= 0.0 || unit_h <= 0.0 {
            return Err(Error::Invalid(
                "fabrication.panel: board outline has zero area".into(),
            ));
        }

        let rail_t = spec.rails.top_nm.to_mm_f64();
        let rail_b = spec.rails.bottom_nm.to_mm_f64();
        let rail_l = spec.rails.left_nm.to_mm_f64();
        let rail_r = spec.rails.right_nm.to_mm_f64();
        let rails_mm = [rail_t, rail_b, rail_l, rail_r];

        let mut slots = Vec::with_capacity(spec.unit_count());
        let mut inter_board_gap_mm = None;

        let panel_bounds = match &spec.layout {
            PanelLayout::Grid {
                cols,
                rows,
                pitch_x_nm,
                pitch_y_nm,
                alternate_rows_180,
                alternate_cols_180,
            } => {
                let px = pitch_x_nm.to_mm_f64();
                let py = pitch_y_nm.to_mm_f64();
                let gap_x = if *cols > 1 { Some(px - unit_w) } else { None };
                let gap_y = if *rows > 1 { Some(py - unit_h) } else { None };
                inter_board_gap_mm = match (gap_x, gap_y) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                let mut idx = 0usize;
                for row in 0..*rows {
                    for col in 0..*cols {
                        let ox = rail_l + f64::from(col) * px;
                        let oy = rail_b + f64::from(row) * py;
                        let flip = (*alternate_rows_180 && row % 2 == 1)
                            ^ (*alternate_cols_180 && col % 2 == 1);
                        let rot = if flip { 180 } else { 0 };
                        let transform = slot_transform(unit_bounds, [ox, oy], rot);
                        slots.push(ResolvedSlot {
                            index: idx,
                            col: Some(col),
                            row: Some(row),
                            label: format!("C{}R{}", col + 1, row + 1),
                            origin_mm: [ox, oy],
                            rotation_deg: rot,
                            transform,
                            box_mm: Box2 {
                                min: [ox, oy],
                                max: [ox + unit_w, oy + unit_h],
                            },
                        });
                        idx += 1;
                    }
                }
                let max_x = rail_l + f64::from(cols.saturating_sub(1)) * px + unit_w + rail_r;
                let max_y = rail_b + f64::from(rows.saturating_sub(1)) * py + unit_h + rail_t;
                Box2 {
                    min: [0.0, 0.0],
                    max: [max_x, max_y],
                }
            }
            PanelLayout::Mixed { slots: spec_slots } => {
                let mut lo = [f64::INFINITY, f64::INFINITY];
                let mut hi = [f64::NEG_INFINITY, f64::NEG_INFINITY];
                let mut idx = 0usize;
                for s in spec_slots {
                    let base_origin = s.origin.to_mm_f64();
                    let rot = s.rotation_deg() % 360;
                    let (sw, sh) = if rot == 90 || rot == 270 {
                        (unit_h, unit_w)
                    } else {
                        (unit_w, unit_h)
                    };
                    let (cols, rows, px, py) = match s.array {
                        Some(a) => (
                            a.cols,
                            a.rows,
                            a.pitch_x_nm.to_mm_f64(),
                            a.pitch_y_nm.to_mm_f64(),
                        ),
                        None => (1, 1, 0.0, 0.0),
                    };
                    for r in 0..rows {
                        for c in 0..cols {
                            let origin = [
                                base_origin[0] + f64::from(c) * px,
                                base_origin[1] + f64::from(r) * py,
                            ];
                            let transform = slot_transform(unit_bounds, origin, rot);
                            let b = Box2 {
                                min: origin,
                                max: [origin[0] + sw, origin[1] + sh],
                            };
                            lo[0] = lo[0].min(b.min[0]);
                            lo[1] = lo[1].min(b.min[1]);
                            hi[0] = hi[0].max(b.max[0]);
                            hi[1] = hi[1].max(b.max[1]);
                            let label = match (&s.label, s.array) {
                                (Some(base), Some(_)) => format!("{base}_C{}R{}", c + 1, r + 1),
                                (Some(base), None) => base.clone(),
                                (None, Some(_)) => format!("U{}_C{}R{}", idx + 1, c + 1, r + 1),
                                (None, None) => format!("U{}", idx + 1),
                            };
                            slots.push(ResolvedSlot {
                                index: idx,
                                col: s.array.map(|_| c),
                                row: s.array.map(|_| r),
                                label,
                                origin_mm: origin,
                                rotation_deg: rot,
                                transform,
                                box_mm: b,
                            });
                            idx += 1;
                        }
                    }
                }
                Box2 {
                    min: [lo[0] - rail_l, lo[1] - rail_b],
                    max: [hi[0] + rail_r, hi[1] + rail_t],
                }
            }
        };

        let unit_ovs = unit_overhangs(project);
        let panel_overhangs = project_overhangs(&slots, &unit_ovs);

        let (vscore_h, vscore_v) = vscore_axes(spec);
        let vscores = compute_vscores(panel_bounds, &slots, vscore_h, vscore_v);

        let tooling_holes: Vec<DrillHole> = spec
            .tooling_holes
            .iter()
            .map(|h| DrillHole {
                feature: HoleFeature::Round {
                    at: h.at.to_mm_f64(),
                    diameter: h.diameter_nm.to_mm_f64(),
                },
                plated: false,
                function: HoleFunction::Mechanical,
                fill: ViaFill::None,
                net: None,
                component: None,
                pad: None,
            })
            .collect();

        let mouse_bite_holes = match spec.mouse_bite_spec() {
            Some(mb) => compute_mouse_bites(
                panel_bounds,
                &slots,
                &panel_overhangs,
                mb,
                vscore_h,
                vscore_v,
            ),
            None => Vec::new(),
        };

        let fiducials: Vec<ResolvedFiducial> = spec
            .fiducials
            .iter()
            .map(|f| ResolvedFiducial {
                at: f.at.to_mm_f64(),
                pad_dia_mm: f.pad_diameter_nm.to_mm_f64(),
                mask_dia_mm: f.mask_diameter_nm.to_mm_f64(),
                side: f.side,
            })
            .collect();

        Ok(Self {
            unit_bounds,
            panel_bounds,
            rails_mm,
            slots,
            vscores,
            tooling_holes,
            mouse_bite_holes,
            fiducials,
            unit_overhangs: unit_ovs,
            panel_overhangs,
            inter_board_gap_mm,
        })
    }

    /// Area utilization in parts per million (`0..=1_000_000`).
    pub fn utilization_ppm(&self) -> u32 {
        let panel_area = self.panel_bounds.width() * self.panel_bounds.height();
        if panel_area <= 0.0 {
            return 0;
        }
        let unit_area = self.unit_bounds.size()[0] * self.unit_bounds.size()[1];
        let ratio = (unit_area * self.slots.len() as f64 / panel_area).clamp(0.0, 1.0);
        (ratio * 1_000_000.0).round() as u32
    }
}

fn vscore_axes(spec: &PanelSpec) -> (bool, bool) {
    match spec.depanel {
        DepanelMethod::VScore => (true, true),
        DepanelMethod::MouseBite { .. } => (false, false),
        DepanelMethod::Hybrid => {
            let avoided = spec
                .rationale
                .as_ref()
                .map(|r| r.avoided_vscore_edges.as_slice())
                .unwrap_or(&[]);
            let forbid_h =
                avoided.contains(&PanelEdge::North) || avoided.contains(&PanelEdge::South);
            let forbid_v = avoided.contains(&PanelEdge::East) || avoided.contains(&PanelEdge::West);
            (
                spec.hybrid_vscore_horizontal.unwrap_or(!forbid_h),
                spec.hybrid_vscore_vertical.unwrap_or(!forbid_v),
            )
        }
    }
}

fn compute_vscores(
    panel: Box2,
    slots: &[ResolvedSlot],
    horizontal: bool,
    vertical: bool,
) -> Vec<VScoreLine> {
    let mut lines = Vec::new();
    let quant = |v: f64| (v * 1e4).round() as i64;
    let eps = 0.01;
    if vertical {
        let mut xs = BTreeSet::new();
        for s in slots {
            for x in [s.box_mm.min[0], s.box_mm.max[0]] {
                if x > panel.min[0] + eps && x < panel.max[0] - eps {
                    xs.insert(quant(x));
                }
            }
        }
        for qx in xs {
            let x = qx as f64 / 1e4;
            lines.push(VScoreLine {
                from: [x, panel.min[1]],
                to: [x, panel.max[1]],
                axis: VScoreAxis::Vertical,
            });
        }
    }
    if horizontal {
        let mut ys = BTreeSet::new();
        for s in slots {
            for y in [s.box_mm.min[1], s.box_mm.max[1]] {
                if y > panel.min[1] + eps && y < panel.max[1] - eps {
                    ys.insert(quant(y));
                }
            }
        }
        for qy in ys {
            let y = qy as f64 / 1e4;
            lines.push(VScoreLine {
                from: [panel.min[0], y],
                to: [panel.max[0], y],
                axis: VScoreAxis::Horizontal,
            });
        }
    }
    lines
}

fn compute_mouse_bites(
    panel: Box2,
    slots: &[ResolvedSlot],
    overhangs: &[PanelOverhang],
    mb: MouseBiteSpec,
    vscore_h: bool,
    vscore_v: bool,
) -> Vec<DrillHole> {
    let dia = mb.hole_dia_nm.to_mm_f64();
    let pitch = mb.pitch_nm.to_mm_f64();
    let count = mb.hole_count;
    let tab_w = mb.tab_width_nm.to_mm_f64();
    let half_span = f64::from(count.saturating_sub(1)) * pitch * 0.5;
    let eps = 0.05;
    let mut holes = Vec::new();

    let mut push_tab = |center: Point, horizontal: bool| {
        for k in 0..count {
            let off = -half_span + f64::from(k) * pitch;
            let at = if horizontal {
                [center[0] + off, center[1]]
            } else {
                [center[0], center[1] + off]
            };
            holes.push(DrillHole {
                feature: HoleFeature::Round { at, diameter: dia },
                plated: false,
                function: HoleFunction::Mechanical,
                fill: ViaFill::None,
                net: None,
                component: None,
                pad: None,
            });
        }
    };

    let tab_clear_of_overhang = |center: Point, horizontal: bool| -> bool {
        let tab_box = if horizontal {
            Box2 {
                min: [center[0] - tab_w * 0.5, center[1] - dia],
                max: [center[0] + tab_w * 0.5, center[1] + dia],
            }
        } else {
            Box2 {
                min: [center[0] - dia, center[1] - tab_w * 0.5],
                max: [center[0] + dia, center[1] + tab_w * 0.5],
            }
        };
        !overhangs
            .iter()
            .any(|ov| ov.overhang_box.intersects_strict(&tab_box, 0.0))
    };

    for slot in slots {
        let b = slot.box_mm;
        let w = b.width();
        let h = b.height();
        // Horizontal edges (bottom & top of slot) when horizontal seams are not V-scored.
        if !vscore_h {
            let xs: Vec<f64> = if w >= 3.0 * tab_w {
                vec![b.min[0] + w / 3.0, b.min[0] + 2.0 * w / 3.0]
            } else {
                vec![(b.min[0] + b.max[0]) * 0.5]
            };
            for y in [b.min[1], b.max[1]] {
                if y > panel.min[1] + eps && y < panel.max[1] - eps {
                    for &x in &xs {
                        if tab_clear_of_overhang([x, y], true) {
                            push_tab([x, y], true);
                        }
                    }
                }
            }
        }
        // Vertical edges (left & right of slot) when vertical seams are not V-scored.
        if !vscore_v {
            let ys: Vec<f64> = if h >= 3.0 * tab_w {
                vec![b.min[1] + h / 3.0, b.min[1] + 2.0 * h / 3.0]
            } else {
                vec![(b.min[1] + b.max[1]) * 0.5]
            };
            for x in [b.min[0], b.max[0]] {
                if x > panel.min[0] + eps && x < panel.max[0] - eps {
                    for &y in &ys {
                        if tab_clear_of_overhang([x, y], false) {
                            push_tab([x, y], false);
                        }
                    }
                }
            }
        }
    }
    holes
}

fn project_overhangs(slots: &[ResolvedSlot], unit_ovs: &[UnitOverhang]) -> Vec<PanelOverhang> {
    let mut out = Vec::new();
    for slot in slots {
        for ov in unit_ovs {
            let corners = [
                [ov.body.min[0], ov.body.min[1]],
                [ov.body.max[0], ov.body.min[1]],
                [ov.body.max[0], ov.body.max[1]],
                [ov.body.min[0], ov.body.max[1]],
            ]
            .map(|p| slot.transform.apply(p));
            let Some(b) = Bounds::of(corners) else {
                continue;
            };
            let body = Box2 {
                min: b.min,
                max: b.max,
            };
            // Compute the protruding portion outside this slot's outline box.
            let sb = slot.box_mm;
            // Create one overhang record per protruding side so collision tests
            // only flag the part sticking past the board edge.
            let strips = [
                (body.max[1] > sb.max[1] + 1e-4).then_some(Box2 {
                    min: [body.min[0], sb.max[1]],
                    max: [body.max[0], body.max[1]],
                }),
                (body.min[1] < sb.min[1] - 1e-4).then_some(Box2 {
                    min: [body.min[0], body.min[1]],
                    max: [body.max[0], sb.min[1]],
                }),
                (body.max[0] > sb.max[0] + 1e-4).then_some(Box2 {
                    min: [sb.max[0], body.min[1]],
                    max: [body.max[0], body.max[1]],
                }),
                (body.min[0] < sb.min[0] - 1e-4).then_some(Box2 {
                    min: [body.min[0], body.min[1]],
                    max: [sb.min[0], body.max[1]],
                }),
            ];
            for strip in strips.into_iter().flatten() {
                out.push(PanelOverhang {
                    slot_index: slot.index,
                    designator: ov.designator.clone(),
                    body,
                    overhang_box: strip,
                });
            }
        }
    }
    out
}

/// Run all `fabcheck::panel` rules against `project` with `spec`.
pub fn check(project: &Project, spec: &PanelSpec) -> Result<PanelCheckReport> {
    let resolved = ResolvedPanel::resolve(project, spec)?;
    Ok(check_resolved(project, spec, &resolved))
}

/// Run all `fabcheck::panel` rules on an already-resolved panel.
pub fn check_resolved(
    project: &Project,
    spec: &PanelSpec,
    resolved: &ResolvedPanel,
) -> PanelCheckReport {
    let mut config = PanelRuleConfig::default();
    if let Some(limits) = project
        .rules
        .profile
        .as_ref()
        .and_then(|p| p.panel.as_ref())
    {
        config.vscore_copper_clearance_mm = limits.vscore_copper_clearance_nm.to_mm_f64();
        config.router_bit_mm = limits.router_bit_dia_nm.to_mm_f64();
        config.min_rail_width_mm = Some(limits.min_rail_width_nm.to_mm_f64());
        config.max_panel_x_mm = Some(limits.max_panel_x_nm.to_mm_f64());
        config.max_panel_y_mm = Some(limits.max_panel_y_nm.to_mm_f64());
        config.min_panel_x_mm = limits.min_panel_x_nm.map(crate::units::Nm::to_mm_f64);
        config.min_panel_y_mm = limits.min_panel_y_nm.map(crate::units::Nm::to_mm_f64);
    }

    let unit_copper = collect_unit_copper_boxes(project);
    let mut copper_boxes = Vec::with_capacity(unit_copper.len() * resolved.slots.len());
    for slot in &resolved.slots {
        for cu in &unit_copper {
            let corners = [
                [cu.min[0], cu.min[1]],
                [cu.max[0], cu.min[1]],
                [cu.max[0], cu.max[1]],
                [cu.min[0], cu.max[1]],
            ]
            .map(|p| slot.transform.apply(p));
            if let Some(b) = Bounds::of(corners) {
                copper_boxes.push(Box2 {
                    min: b.min,
                    max: b.max,
                });
            }
        }
    }

    let mouse_bite = spec.mouse_bite_spec().map(|mb| MouseBiteParams {
        hole_dia_mm: mb.hole_dia_nm.to_mm_f64(),
        pitch_mm: mb.pitch_nm.to_mm_f64(),
        hole_count: mb.hole_count,
        tab_width_mm: mb.tab_width_nm.to_mm_f64(),
        inter_board_gap_mm: resolved.inter_board_gap_mm,
    });

    let input = PanelCheckInput {
        panel_bounds: resolved.panel_bounds,
        rails_mm: resolved.rails_mm,
        slots: resolved
            .slots
            .iter()
            .map(|s| PanelSlotBox {
                slot_index: s.index,
                label: s.label.clone(),
                outline: s.box_mm,
            })
            .collect(),
        copper_boxes,
        vscores: resolved
            .vscores
            .iter()
            .map(|v| VScoreSegment {
                from: v.from,
                to: v.to,
            })
            .collect(),
        mouse_bite,
        tooling_holes: resolved
            .tooling_holes
            .iter()
            .filter_map(|h| match h.feature {
                HoleFeature::Round { at, diameter } => Some(ToolingHoleCheck {
                    at,
                    diameter_mm: diameter,
                }),
                HoleFeature::Slot { .. } | HoleFeature::Rect { .. } => None,
            })
            .collect(),
        fiducials: resolved
            .fiducials
            .iter()
            .map(|f| FiducialCheck {
                at: f.at,
                pad_dia_mm: f.pad_dia_mm,
                mask_dia_mm: f.mask_dia_mm,
            })
            .collect(),
        overhangs: resolved.panel_overhangs.clone(),
        config,
    };
    fc_panel::check_panel(&input)
}

pub(super) fn collect_unit_copper_boxes(project: &Project) -> Vec<Bounds> {
    let mut out = Vec::new();
    for t in &project.tracks {
        let r = t.width_mm() * 0.5;
        let b = Bounds::point(t.start_mm())
            .including(t.end_mm())
            .inflated(r);
        out.push(b);
    }
    for v in &project.vias {
        let r = v.diameter_mm() * 0.5;
        out.push(Bounds::point(v.position_mm()).inflated(r));
    }
    for pad in layout::placed_pads(project) {
        if let Some(shape) = pad.pad.shape.grown(0.0, crate::library::CHECK_CHORD_MM) {
            let pts = shape
                .transformed(&pad.pad_transform())
                .flatten(crate::library::CHECK_CHORD_MM);
            if let Some(b) = Bounds::of(pts) {
                out.push(b);
            }
        }
    }
    for fill in &project.fills {
        if let Some(computed) = &fill.computed {
            for region in &computed.regions {
                if let Some(b) = Bounds::of(region.outer.iter().map(|p| p.to_mm_f64())) {
                    out.push(b);
                }
            }
        }
    }
    out
}

/// Emit `{stem}-vscore.gbr` when the panel has V-score lines.
pub fn vscore_gerber(
    resolved: &ResolvedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Option<FabFile>> {
    if resolved.vscores.is_empty() {
        return Ok(None);
    }
    let mut attributes = super::artwork::common_attributes(identity, options);
    attributes.push(("FileFunction", "Other,VScore".into()));
    attributes.push(("FilePolarity", "Positive".into()));
    let mut w = Writer::new(&attributes);
    let pen = w.aperture(Aperture::circle(VSCORE_PEN_MM)?, None);
    for line in &resolved.vscores {
        w.stroke(pen, line.from, &[Seg::Line(line.to)])?;
    }
    Ok(Some(FabFile {
        name: format!("{stem}-vscore.gbr"),
        group: FileGroup::Gerber,
        description: "Panel V-score cut lines".into(),
        bytes: w.finish()?,
    }))
}

/// All drill holes of a panel: every unit board's holes transformed into every
/// slot, plus panel tooling holes and mouse-bite NPTH perforation holes.
pub fn panel_holes(project: &Project, resolved: &ResolvedPanel) -> Vec<DrillHole> {
    panel_span_holes(project, resolved)
        .into_iter()
        .map(|item| item.hole)
        .collect()
}

/// All drill holes of a panel paired with their physical copper layer span:
/// every unit board's spanned holes transformed into every slot, plus panel
/// tooling holes and mouse-bite NPTH perforation holes (`ViaSpan::Through`).
pub fn panel_span_holes(project: &Project, resolved: &ResolvedPanel) -> Vec<drill::SpanDrillHole> {
    let unit = drill::span_holes(project);
    let mut out = Vec::with_capacity(
        unit.len() * resolved.slots.len()
            + resolved.tooling_holes.len()
            + resolved.mouse_bite_holes.len(),
    );
    for slot in &resolved.slots {
        for item in &unit {
            let feature = match item.hole.feature {
                HoleFeature::Round { at, diameter } => HoleFeature::Round {
                    at: slot.transform.apply(at),
                    diameter,
                },
                HoleFeature::Slot { from, to, width } => HoleFeature::Slot {
                    from: slot.transform.apply(from),
                    to: slot.transform.apply(to),
                    width,
                },
                HoleFeature::Rect {
                    at,
                    size,
                    rotation_deg,
                } => {
                    let center = slot.transform.apply(at);
                    let (c, s) = crate::geometry::cos_sin(rotation_deg);
                    let axis_end = slot.transform.apply([at[0] + c, at[1] + s]);
                    let rot = (axis_end[1] - center[1])
                        .atan2(axis_end[0] - center[0])
                        .to_degrees()
                        .rem_euclid(180.0);
                    HoleFeature::Rect {
                        at: center,
                        size,
                        rotation_deg: rot,
                    }
                }
            };
            out.push(drill::SpanDrillHole {
                hole: DrillHole {
                    feature,
                    plated: item.hole.plated,
                    function: item.hole.function,
                    fill: item.hole.fill,
                    net: item.hole.net,
                    component: item.hole.component,
                    pad: item.hole.pad.clone(),
                },
                span: item.span,
            });
        }
    }
    for hole in resolved
        .tooling_holes
        .iter()
        .chain(&resolved.mouse_bite_holes)
    {
        out.push(drill::SpanDrillHole {
            hole: hole.clone(),
            span: crate::model::ViaSpan::Through,
        });
    }
    out
}

/// Resolve the panel pick-and-place reference origin under `convention`.
pub(crate) fn panel_placement_origin(
    panel_bounds_min: Point,
    convention: &PlacementConvention,
) -> Point {
    match convention.origin {
        PlacementOrigin::BoardOrigin => [0.0, 0.0],
        PlacementOrigin::OutlineLowerLeft => panel_bounds_min,
        PlacementOrigin::Point { at } => at,
    }
}

/// Transform one board-local [`PlacementRow`] into panel coordinates under a
/// resolved slot transform, slot rotation, panel reference `origin`,
/// `convention`, and caller-chosen disambiguated `designator`.
pub(crate) fn transform_panel_placement_row(
    row: &PlacementRow,
    slot_transform: &Transform2,
    slot_rotation_deg: u16,
    origin: Point,
    convention: &PlacementConvention,
    designator: String,
) -> PlacementRow {
    let p = slot_transform.apply([row.x, row.y]);
    let mut x = p[0] - origin[0];
    let y = p[1] - origin[1];
    let mut rot = (row.rotation_deg + f64::from(slot_rotation_deg)).rem_euclid(360.0);
    if row.side == Layer::Bottom {
        if convention.bottom == BottomRotation::ViewedFromBottom {
            rot = (180.0 - rot).rem_euclid(360.0);
        }
        if convention.mirror_bottom_x {
            x = -x;
        }
    }
    let rot = ((rot * 1000.0).round() / 1000.0).rem_euclid(360.0);
    PlacementRow {
        instance: row.instance,
        designator,
        value: row.value.clone(),
        package: row.package.clone(),
        x: x + 0.0,
        y: y + 0.0,
        rotation_deg: rot + 0.0,
        side: row.side,
    }
}

/// Panelized pick-and-place rows with transformed coordinates, rotations and
/// per-slot disambiguated designators (`R1_C1R1`).
pub fn panel_placement_rows(
    project: &Project,
    resolved: &ResolvedPanel,
    convention: &PlacementConvention,
) -> Result<Vec<PlacementRow>> {
    convention.validate()?;
    let unit_raw = assembly::rows(
        project,
        &PlacementConvention {
            origin: PlacementOrigin::BoardOrigin,
            bottom: BottomRotation::ViewedFromTop,
            mirror_bottom_x: false,
            rotation_offsets: convention.rotation_offsets.clone(),
        },
    )?;
    let origin = panel_placement_origin(resolved.panel_bounds.min, convention);
    let mut out = Vec::with_capacity(unit_raw.len() * resolved.slots.len());
    for slot in &resolved.slots {
        for row in &unit_raw {
            out.push(transform_panel_placement_row(
                row,
                &slot.transform,
                slot.rotation_deg,
                origin,
                convention,
                format!("{}_{}", row.designator, slot.label),
            ));
        }
    }
    Ok(out)
}

/// Panelized pick-and-place and quantity-scaled BOM CSV files.
pub fn panel_assembly_files(
    project: &Project,
    resolved: &ResolvedPanel,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let rows = panel_placement_rows(project, resolved, &options.placement)?;
    let mut out = Vec::new();
    for (side, suffix, description) in [
        (Layer::Top, "pos-top", "Panel pick-and-place, top side"),
        (
            Layer::Bottom,
            "pos-bottom",
            "Panel pick-and-place, bottom side",
        ),
    ] {
        let side_rows: Vec<PlacementRow> =
            rows.iter().filter(|r| r.side == side).cloned().collect();
        if side_rows.is_empty() {
            continue;
        }
        out.push(FabFile {
            name: format!("{stem}-{suffix}.csv"),
            group: FileGroup::Assembly,
            description: description.into(),
            bytes: assembly::placement_csv(&side_rows).into_bytes(),
        });
    }
    out.push(FabFile {
        name: format!("{stem}-bom.csv"),
        group: FileGroup::Assembly,
        description: "Panel bill of materials, quantity-scaled".into(),
        bytes: panel_bom_csv(project, resolved)?.into_bytes(),
    });
    out.push(FabFile {
        name: format!("{stem}-bom-parts.csv"),
        group: FileGroup::Assembly,
        description: "Panel bill of materials, one row per placed part".into(),
        bytes: panel_bom_parts_csv(project, resolved)?.into_bytes(),
    });
    Ok(out)
}

fn csv_record(out: &mut String, fields: &[&str]) {
    let quoted: Vec<String> = fields.iter().map(|f| assembly::csv_field(f)).collect();
    out.push_str(&quoted.join(","));
    out.push('\n');
}

/// Quantity-scaled grouped BOM for a panel.
pub fn panel_bom_csv(project: &Project, resolved: &ResolvedPanel) -> Result<String> {
    let report = completeness::bom(project)?;
    let mult = resolved.slots.len();
    let mut out = String::new();
    csv_record(
        &mut out,
        &[
            "Line",
            "Quantity",
            "Designators",
            "Value",
            "Package",
            "Manufacturer",
            "MPN",
            "Status",
        ],
    );
    for (k, line) in report.lines.iter().filter(|l| l.fitted).enumerate() {
        let value = match line.instances.first().and_then(|id| project.instance(*id)) {
            Some(first) => {
                assembly::instance_value(project, first, &completeness::assembly(project, first))?
            }
            None => String::new(),
        };
        let pkg = line
            .instances
            .first()
            .and_then(|id| project.instance(*id))
            .and_then(|i| assembly::package_name(project, i))
            .unwrap_or_default();
        let mut expanded = Vec::with_capacity(line.designators.len() * mult);
        for slot in &resolved.slots {
            for d in &line.designators {
                expanded.push(format!("{d}_{}", slot.label));
            }
        }
        let status = match line.state {
            completeness::PurchasingState::Resolved => "resolved",
            completeness::PurchasingState::Unresolved => "unresolved",
            completeness::PurchasingState::NoPart => "no part",
        };
        csv_record(
            &mut out,
            &[
                &(k + 1).to_string(),
                &(usize::try_from(line.quantity).unwrap_or(0) * mult).to_string(),
                &expanded.join(" "),
                &value,
                &pkg,
                line.manufacturer.as_deref().unwrap_or(""),
                line.mpn.as_deref().unwrap_or(""),
                status,
            ],
        );
    }
    Ok(out)
}

/// Per-instance panel BOM CSV (`{stem}-bom-parts.csv`).
pub fn panel_bom_parts_csv(project: &Project, resolved: &ResolvedPanel) -> Result<String> {
    let mut insts: Vec<&crate::model::ComponentInstance> = project
        .instances
        .iter()
        .filter(|i| instances::on_bom(&project.library, i))
        .collect();
    insts.sort_by(|a, b| {
        instances::designator_key(&a.designator)
            .cmp(&instances::designator_key(&b.designator))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut out = String::new();
    csv_record(
        &mut out,
        &[
            "Designator",
            "Value",
            "Package",
            "Manufacturer",
            "MPN",
            "Fitted",
        ],
    );
    for slot in &resolved.slots {
        for inst in &insts {
            let decision = completeness::assembly(project, inst);
            let value = assembly::instance_value(project, inst, &decision)?;
            let des = format!("{}_{}", inst.designator, slot.label);
            csv_record(
                &mut out,
                &[
                    &des,
                    &value,
                    &assembly::package_name(project, inst).unwrap_or_default(),
                    decision.purchase.manufacturer.as_deref().unwrap_or(""),
                    decision.purchase.mpn.as_deref().unwrap_or(""),
                    if decision.populated() { "yes" } else { "no" },
                ],
            );
        }
    }
    Ok(out)
}
