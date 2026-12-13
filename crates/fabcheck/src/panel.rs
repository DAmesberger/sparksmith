//! Panelization manufacturability checks: V-score copper clearance, mouse-bite
//! tab web integrity, tooling hole & asymmetric fiducial clearance, overhang
//! collision checks, and fabricator panel size / rail limits.
use crate::Point;

/// Default minimum copper clearance to a V-score cut line, mm.
pub const DEFAULT_VSCORE_COPPER_CLEARANCE_MM: f64 = 0.40;
/// Default minimum web remaining between adjacent mouse-bite perforations, mm.
pub const DEFAULT_MIN_TAB_WEB_MM: f64 = 0.25;
/// Default minimum distance from a tooling hole edge to the panel edge, mm.
pub const DEFAULT_TOOLING_EDGE_CLEARANCE_MM: f64 = 1.0;
/// Default minimum distance from a fiducial mask opening to the panel edge, mm.
pub const DEFAULT_FIDUCIAL_EDGE_CLEARANCE_MM: f64 = 0.5;
/// Default router bit diameter for tab-routed channels, mm.
pub const DEFAULT_ROUTER_BIT_MM: f64 = 2.0;

/// Axis-aligned 2D bounding box in panel millimetres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Box2 {
    pub min: Point,
    pub max: Point,
}

impl Box2 {
    pub fn width(&self) -> f64 {
        (self.max[0] - self.min[0]).max(0.0)
    }

    pub fn height(&self) -> f64 {
        (self.max[1] - self.min[1]).max(0.0)
    }

    pub fn intersects_strict(&self, other: &Self, eps: f64) -> bool {
        self.min[0] < other.max[0] - eps
            && self.max[0] > other.min[0] + eps
            && self.min[1] < other.max[1] - eps
            && self.max[1] > other.min[1] + eps
    }

    pub fn distance_to_segment(&self, a: Point, b: Point) -> f64 {
        // Check if segment crosses or enters box.
        if self.contains(a) || self.contains(b) || segment_intersects_box(a, b, *self) {
            return 0.0;
        }
        let corners = [
            [self.min[0], self.min[1]],
            [self.max[0], self.min[1]],
            [self.max[0], self.max[1]],
            [self.min[0], self.max[1]],
        ];
        let mut best = f64::INFINITY;
        for c in corners {
            best = best.min(point_segment_distance(c, a, b));
        }
        for i in 0..4 {
            let e0 = corners[i];
            let e1 = corners[(i + 1) % 4];
            best = best.min(point_segment_distance(a, e0, e1));
            best = best.min(point_segment_distance(b, e0, e1));
        }
        best
    }

    pub fn contains(&self, p: Point) -> bool {
        p[0] >= self.min[0] && p[0] <= self.max[0] && p[1] >= self.min[1] && p[1] <= self.max[1]
    }
}

/// One V-score cut line across the panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VScoreSegment {
    pub from: Point,
    pub to: Point,
}

/// Mouse-bite perforation parameters to check.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MouseBiteParams {
    pub hole_dia_mm: f64,
    pub pitch_mm: f64,
    pub hole_count: u32,
    pub tab_width_mm: f64,
    /// Minimum separation gap between adjacent unit boards (if multi-unit).
    pub inter_board_gap_mm: Option<f64>,
}

/// One placed tooling hole on the panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ToolingHoleCheck {
    pub at: Point,
    pub diameter_mm: f64,
}

/// One global SMT fiducial on the panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FiducialCheck {
    pub at: Point,
    pub pad_dia_mm: f64,
    pub mask_dia_mm: f64,
}

/// One overhanging part body projected into panel coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelOverhang {
    pub slot_index: usize,
    pub designator: String,
    /// Full body box in panel coordinates.
    pub body: Box2,
    /// Portion of the body extending outside its own unit board outline.
    pub overhang_box: Box2,
}

/// One unit board slot footprint in panel coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelSlotBox {
    pub slot_index: usize,
    pub label: String,
    pub outline: Box2,
}

/// Configurable rule thresholds for panel verification.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelRuleConfig {
    pub vscore_copper_clearance_mm: f64,
    pub min_tab_web_mm: f64,
    pub router_bit_mm: f64,
    pub min_rail_width_mm: Option<f64>,
    pub max_panel_x_mm: Option<f64>,
    pub max_panel_y_mm: Option<f64>,
    pub min_panel_x_mm: Option<f64>,
    pub min_panel_y_mm: Option<f64>,
}

impl Default for PanelRuleConfig {
    fn default() -> Self {
        Self {
            vscore_copper_clearance_mm: DEFAULT_VSCORE_COPPER_CLEARANCE_MM,
            min_tab_web_mm: DEFAULT_MIN_TAB_WEB_MM,
            router_bit_mm: DEFAULT_ROUTER_BIT_MM,
            min_rail_width_mm: None,
            max_panel_x_mm: None,
            max_panel_y_mm: None,
            min_panel_x_mm: None,
            min_panel_y_mm: None,
        }
    }
}

/// Complete geometric input to [`check_panel`].
#[derive(Clone, Debug)]
pub struct PanelCheckInput {
    pub panel_bounds: Box2,
    /// Rail widths `[top, bottom, left, right]`, mm.
    pub rails_mm: [f64; 4],
    pub slots: Vec<PanelSlotBox>,
    /// Copper feature bounding boxes in panel coordinates (pads, tracks, vias, fills).
    pub copper_boxes: Vec<Box2>,
    pub vscores: Vec<VScoreSegment>,
    pub mouse_bite: Option<MouseBiteParams>,
    pub tooling_holes: Vec<ToolingHoleCheck>,
    pub fiducials: Vec<FiducialCheck>,
    pub overhangs: Vec<PanelOverhang>,
    pub config: PanelRuleConfig,
}

/// One panel rule violation.
#[derive(Clone, Debug, PartialEq)]
pub struct PanelFinding {
    pub code: &'static str,
    pub message: String,
    pub at: Option<Point>,
}

/// Summary of all panel rule checks.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelCheckReport {
    pub findings: Vec<PanelFinding>,
}

impl PanelCheckReport {
    pub fn passed(&self) -> bool {
        self.findings.is_empty()
    }
}

/// Run all panelization rules on `input`.
pub fn check_panel(input: &PanelCheckInput) -> PanelCheckReport {
    let mut findings = Vec::new();
    check_panel_dimensions(input, &mut findings);
    check_slot_overlaps(input, &mut findings);
    check_vscore_board_intersections(input, &mut findings);
    check_vscore_copper_clearance(input, &mut findings);
    check_tab_web_integrity(input, &mut findings);
    check_tooling_fiducial_clearance(input, &mut findings);
    check_overhang_collisions(input, &mut findings);
    PanelCheckReport { findings }
}

/// Verify no V-score cut line passes through the interior of any unit board
/// slot (crucial for staggered / heterogeneous mixed-board panels).
pub fn check_vscore_board_intersections(input: &PanelCheckInput, out: &mut Vec<PanelFinding>) {
    const INTERIOR_EPS_MM: f64 = 0.05;
    for vs in &input.vscores {
        for slot in &input.slots {
            let b = slot.outline;
            if b.width() <= 2.0 * INTERIOR_EPS_MM || b.height() <= 2.0 * INTERIOR_EPS_MM {
                continue;
            }
            let shrunk = Box2 {
                min: [b.min[0] + INTERIOR_EPS_MM, b.min[1] + INTERIOR_EPS_MM],
                max: [b.max[0] - INTERIOR_EPS_MM, b.max[1] - INTERIOR_EPS_MM],
            };
            if segment_intersects_box(vs.from, vs.to, shrunk) {
                out.push(PanelFinding {
                    code: "panel.vscore_cuts_board",
                    message: format!(
                        "V-score line ({:.2}, {:.2})–({:.2}, {:.2}) mm cuts through unit board {}",
                        vs.from[0], vs.from[1], vs.to[0], vs.to[1], slot.label
                    ),
                    at: Some([(b.min[0] + b.max[0]) * 0.5, (b.min[1] + b.max[1]) * 0.5]),
                });
            }
        }
    }
}

fn check_panel_dimensions(input: &PanelCheckInput, out: &mut Vec<PanelFinding>) {
    let w = input.panel_bounds.width();
    let h = input.panel_bounds.height();
    let c = &input.config;
    if let Some(max_x) = c.max_panel_x_mm
        && w > max_x + 1e-4
    {
        out.push(PanelFinding {
            code: "panel.size_exceeded",
            message: format!("Panel width {w:.2} mm exceeds fabricator maximum {max_x:.2} mm"),
            at: None,
        });
    }
    if let Some(max_y) = c.max_panel_y_mm
        && h > max_y + 1e-4
    {
        out.push(PanelFinding {
            code: "panel.size_exceeded",
            message: format!("Panel height {h:.2} mm exceeds fabricator maximum {max_y:.2} mm"),
            at: None,
        });
    }
    if let Some(min_x) = c.min_panel_x_mm
        && w < min_x - 1e-4
    {
        out.push(PanelFinding {
            code: "panel.size_too_small",
            message: format!("Panel width {w:.2} mm is below fabricator minimum {min_x:.2} mm"),
            at: None,
        });
    }
    if let Some(min_y) = c.min_panel_y_mm
        && h < min_y - 1e-4
    {
        out.push(PanelFinding {
            code: "panel.size_too_small",
            message: format!("Panel height {h:.2} mm is below fabricator minimum {min_y:.2} mm"),
            at: None,
        });
    }
    if let Some(min_rail) = c.min_rail_width_mm {
        for (name, rail) in [
            ("top", input.rails_mm[0]),
            ("bottom", input.rails_mm[1]),
            ("left", input.rails_mm[2]),
            ("right", input.rails_mm[3]),
        ] {
            if rail > 1e-6 && rail < min_rail - 1e-4 {
                out.push(PanelFinding {
                    code: "panel.rail_too_narrow",
                    message: format!(
                        "Panel {name} rail is {rail:.2} mm; fabricator requires at least {min_rail:.2} mm"
                    ),
                    at: None,
                });
            }
        }
    }
}

fn check_slot_overlaps(input: &PanelCheckInput, out: &mut Vec<PanelFinding>) {
    for (i, a) in input.slots.iter().enumerate() {
        for b in input.slots.iter().skip(i + 1) {
            if a.outline.intersects_strict(&b.outline, 1e-4) {
                out.push(PanelFinding {
                    code: "panel.slot_overlap",
                    message: format!("Panel slots {} and {} overlap", a.label, b.label),
                    at: Some(a.outline.min),
                });
            }
        }
    }
}

/// Verify minimum copper-to-V-score clearance across all V-score lines.
pub fn check_vscore_copper_clearance(input: &PanelCheckInput, out: &mut Vec<PanelFinding>) {
    let limit = input.config.vscore_copper_clearance_mm;
    if limit <= 0.0 || input.vscores.is_empty() {
        return;
    }
    let mut worst: Option<(f64, Point)> = None;
    for vs in &input.vscores {
        for cu in &input.copper_boxes {
            let d = cu.distance_to_segment(vs.from, vs.to);
            if d < limit - 1e-4 && worst.is_none_or(|(w, _)| d < w) {
                let center = [(cu.min[0] + cu.max[0]) * 0.5, (cu.min[1] + cu.max[1]) * 0.5];
                worst = Some((d, center));
            }
        }
    }
    if let Some((gap, at)) = worst {
        out.push(PanelFinding {
            code: "panel.vscore_copper_clearance",
            message: format!(
                "Copper is {gap:.3} mm from a V-score line; needs at least {limit:.3} mm"
            ),
            at: Some(at),
        });
    }
}

/// Verify mouse-bite perforation web integrity, tab width fit, and router bit channel.
pub fn check_tab_web_integrity(input: &PanelCheckInput, out: &mut Vec<PanelFinding>) {
    let Some(mb) = input.mouse_bite else {
        return;
    };
    let web = mb.pitch_mm - mb.hole_dia_mm;
    if web < input.config.min_tab_web_mm - 1e-4 {
        out.push(PanelFinding {
            code: "panel.tab_web_too_thin",
            message: format!(
                "Mouse-bite web between holes is {web:.3} mm (pitch {:.3} - dia {:.3}); needs at least {:.3} mm",
                mb.pitch_mm, mb.hole_dia_mm, input.config.min_tab_web_mm
            ),
            at: None,
        });
    }
    let span = f64::from(mb.hole_count.saturating_sub(1)) * mb.pitch_mm + mb.hole_dia_mm;
    if span > mb.tab_width_mm + 1e-4 {
        out.push(PanelFinding {
            code: "panel.tab_width_exceeded",
            message: format!(
                "Mouse-bite perforation span {span:.3} mm exceeds tab width {:.3} mm",
                mb.tab_width_mm
            ),
            at: None,
        });
    }
    if let Some(gap) = mb.inter_board_gap_mm
        && gap > 1e-4
        && gap < input.config.router_bit_mm - 1e-4
    {
        out.push(PanelFinding {
            code: "panel.routing_channel_too_narrow",
            message: format!(
                "Inter-board routing gap is {gap:.3} mm; router bit needs at least {:.3} mm",
                input.config.router_bit_mm
            ),
            at: None,
        });
    }
}

/// Verify tooling holes and panel fiducials lie inside panel rails with edge
/// clearance, do not collide with unit boards or each other, and that panel
/// fiducials form an asymmetric pattern.
pub fn check_tooling_fiducial_clearance(input: &PanelCheckInput, out: &mut Vec<PanelFinding>) {
    let pb = input.panel_bounds;
    for hole in &input.tooling_holes {
        let r = hole.diameter_mm * 0.5;
        let edge_gap = [
            hole.at[0] - r - pb.min[0],
            pb.max[0] - (hole.at[0] + r),
            hole.at[1] - r - pb.min[1],
            pb.max[1] - (hole.at[1] + r),
        ]
        .into_iter()
        .fold(f64::INFINITY, f64::min);
        if edge_gap < DEFAULT_TOOLING_EDGE_CLEARANCE_MM - 1e-4 {
            out.push(PanelFinding {
                code: "panel.tooling_edge_clearance",
                message: format!(
                    "Tooling hole at ({:.2}, {:.2}) mm is {edge_gap:.2} mm from panel edge; needs at least {:.2} mm",
                    hole.at[0], hole.at[1], DEFAULT_TOOLING_EDGE_CLEARANCE_MM
                ),
                at: Some(hole.at),
            });
        }
        let hbox = Box2 {
            min: [hole.at[0] - r, hole.at[1] - r],
            max: [hole.at[0] + r, hole.at[1] + r],
        };
        for slot in &input.slots {
            if hbox.intersects_strict(&slot.outline, 1e-4) {
                out.push(PanelFinding {
                    code: "panel.tooling_on_board",
                    message: format!(
                        "Tooling hole at ({:.2}, {:.2}) mm intersects unit slot {}",
                        hole.at[0], hole.at[1], slot.label
                    ),
                    at: Some(hole.at),
                });
            }
        }
    }

    for fid in &input.fiducials {
        let r = fid.mask_dia_mm * 0.5;
        let edge_gap = [
            fid.at[0] - r - pb.min[0],
            pb.max[0] - (fid.at[0] + r),
            fid.at[1] - r - pb.min[1],
            pb.max[1] - (fid.at[1] + r),
        ]
        .into_iter()
        .fold(f64::INFINITY, f64::min);
        if edge_gap < DEFAULT_FIDUCIAL_EDGE_CLEARANCE_MM - 1e-4 {
            out.push(PanelFinding {
                code: "panel.fiducial_edge_clearance",
                message: format!(
                    "Panel fiducial at ({:.2}, {:.2}) mm mask opening is {edge_gap:.2} mm from panel edge; needs at least {:.2} mm",
                    fid.at[0], fid.at[1], DEFAULT_FIDUCIAL_EDGE_CLEARANCE_MM
                ),
                at: Some(fid.at),
            });
        }
        let fbox = Box2 {
            min: [fid.at[0] - r, fid.at[1] - r],
            max: [fid.at[0] + r, fid.at[1] + r],
        };
        for slot in &input.slots {
            if fbox.intersects_strict(&slot.outline, 1e-4) {
                out.push(PanelFinding {
                    code: "panel.fiducial_on_board",
                    message: format!(
                        "Panel fiducial at ({:.2}, {:.2}) mm intersects unit slot {}",
                        fid.at[0], fid.at[1], slot.label
                    ),
                    at: Some(fid.at),
                });
            }
        }
        for hole in &input.tooling_holes {
            let d = (fid.at[0] - hole.at[0]).hypot(fid.at[1] - hole.at[1]);
            let need = r + hole.diameter_mm * 0.5 + 0.5;
            if d < need - 1e-4 {
                out.push(PanelFinding {
                    code: "panel.fiducial_tooling_collision",
                    message: format!(
                        "Panel fiducial at ({:.2}, {:.2}) mm is too close to tooling hole ({d:.2} mm < {need:.2} mm)",
                        fid.at[0], fid.at[1]
                    ),
                    at: Some(fid.at),
                });
            }
        }
    }

    // Check 180-degree asymmetry of global panel fiducials when >= 3 exist.
    if input.fiducials.len() >= 3 {
        let cx = (pb.min[0] + pb.max[0]) * 0.5;
        let cy = (pb.min[1] + pb.max[1]) * 0.5;
        let symmetric_180 = input.fiducials.iter().all(|f| {
            let mirror = [2.0 * cx - f.at[0], 2.0 * cy - f.at[1]];
            input
                .fiducials
                .iter()
                .any(|g| (g.at[0] - mirror[0]).hypot(g.at[1] - mirror[1]) < 0.25)
        });
        if symmetric_180 {
            out.push(PanelFinding {
                code: "panel.fiducials_symmetric",
                message: "Panel fiducials are 180-degree symmetric; offset one fiducial so pick-and-place detects reversed panels".into(),
                at: None,
            });
        }
    }
}

/// Verify overhanging component bodies never intersect V-score lines, adjacent
/// unit boards, or other overhanging bodies.
pub fn check_overhang_collisions(input: &PanelCheckInput, out: &mut Vec<PanelFinding>) {
    for (idx, ov) in input.overhangs.iter().enumerate() {
        // 1. Overhanging body must never cross a V-score cut line.
        for vs in &input.vscores {
            if ov.overhang_box.distance_to_segment(vs.from, vs.to) < 0.05 {
                out.push(PanelFinding {
                    code: "panel.overhang_vscore_collision",
                    message: format!(
                        "Overhanging part {} in slot {} crosses a V-score cut line",
                        ov.designator,
                        ov.slot_index + 1
                    ),
                    at: Some([
                        (ov.overhang_box.min[0] + ov.overhang_box.max[0]) * 0.5,
                        (ov.overhang_box.min[1] + ov.overhang_box.max[1]) * 0.5,
                    ]),
                });
                break;
            }
        }
        // 2. Overhanging body must not collide with any other unit board outline.
        for slot in &input.slots {
            if slot.slot_index == ov.slot_index {
                continue;
            }
            if ov.overhang_box.intersects_strict(&slot.outline, 1e-4) {
                out.push(PanelFinding {
                    code: "panel.overhang_board_collision",
                    message: format!(
                        "Overhanging part {} in slot {} collides with unit board {}",
                        ov.designator,
                        ov.slot_index + 1,
                        slot.label
                    ),
                    at: Some(ov.overhang_box.min),
                });
            }
        }
        // 3. Overhanging body must not collide with another slot's overhanging body.
        for other in input.overhangs.iter().skip(idx + 1) {
            if other.slot_index == ov.slot_index {
                continue;
            }
            if ov.overhang_box.intersects_strict(&other.overhang_box, 1e-4) {
                out.push(PanelFinding {
                    code: "panel.overhang_part_collision",
                    message: format!(
                        "Overhanging part {} in slot {} collides with {} in slot {}",
                        ov.designator,
                        ov.slot_index + 1,
                        other.designator,
                        other.slot_index + 1
                    ),
                    at: Some(ov.overhang_box.min),
                });
            }
        }
    }
}

fn point_segment_distance(p: Point, a: Point, b: Point) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 0.0 {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / l2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let qx = a[0] + dx * t;
    let qy = a[1] + dy * t;
    (p[0] - qx).hypot(p[1] - qy)
}

fn segment_intersects_box(a: Point, b: Point, box2: Box2) -> bool {
    let mut t0 = 0.0f64;
    let mut t1 = 1.0f64;
    let d = [b[0] - a[0], b[1] - a[1]];
    for k in 0..2 {
        if d[k].abs() < 1e-12 {
            if a[k] < box2.min[k] || a[k] > box2.max[k] {
                return false;
            }
        } else {
            let inv = 1.0 / d[k];
            let mut n = (box2.min[k] - a[k]) * inv;
            let mut f = (box2.max[k] - a[k]) * inv;
            if n > f {
                std::mem::swap(&mut n, &mut f);
            }
            t0 = t0.max(n);
            t1 = t1.min(f);
            if t0 > t1 {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vscore_cutting_staggered_mixed_board_interior_is_flagged() {
        let input = PanelCheckInput {
            panel_bounds: Box2 {
                min: [0.0, 0.0],
                max: [100.0, 80.0],
            },
            rails_mm: [5.0, 5.0, 0.0, 0.0],
            slots: vec![
                PanelSlotBox {
                    slot_index: 0,
                    label: "MAIN".into(),
                    outline: Box2 {
                        min: [0.0, 5.0],
                        max: [60.0, 45.0],
                    },
                },
                PanelSlotBox {
                    slot_index: 1,
                    label: "UI".into(),
                    outline: Box2 {
                        min: [0.0, 47.0],
                        max: [40.0, 75.0],
                    },
                },
            ],
            copper_boxes: Vec::new(),
            // Vertical V-score at x=40 mm cuts straight through MAIN (0..60)!
            vscores: vec![VScoreSegment {
                from: [40.0, 0.0],
                to: [40.0, 80.0],
            }],
            mouse_bite: None,
            tooling_holes: Vec::new(),
            fiducials: Vec::new(),
            overhangs: Vec::new(),
            config: PanelRuleConfig::default(),
        };
        let report = check_panel(&input);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.code == "panel.vscore_cuts_board" && f.message.contains("MAIN")),
            "expected panel.vscore_cuts_board on MAIN, got {:?}",
            report.findings
        );
    }
}
