//! The Gerber X2 layers of a board: one file per copper layer, solder mask
//! and paste per side, legend per side and the board profile.
//!
//! - **Copper** (`Copper,Ln,Top|Inr|Bot`, positive). Computed fill copper
//!   is unioned per net before plotting. The largest outer ring is drawn
//!   first, each region dark and its holes clear, so a
//!   later (smaller) region inside a hole survives and nothing drawn after
//!   the fills is ever erased. Then tracks (round aperture draws, so the
//!   ends are exactly round), vias, board mounting-hole rings and pads.
//!   Pads are flashed: circles and axis-aligned rectangles and obrounds as
//!   standard apertures, rotated ones and rounded rectangles as macros of
//!   exact rectangles and circles; custom outlines are regions with exact
//!   arcs. Object attributes name the net (`.N`), the pad (`.P`) and the
//!   component (`.C`).
//! - **Solder mask** (`Soldermask`, negative: the image is the openings).
//!   Each pad's land grown by its mask rule (inherited pads by the design
//!   rules' mask expansion), open vias grown the same, mounting holes. A
//!   notch the growth closes stays mask: the opening is a region with a
//!   cut-in, which clears no other opening.
//! - **Paste** (`Paste`, positive). Each surface pad's land shrunk by its
//!   paste rule (inherited pads by the rules' paste reduction), every piece
//!   of it, or its explicit windows.
//! - **Legend** (`Legend`, positive). Footprint silkscreen strokes with a
//!   round pen and filled shapes as regions; text in Sparksmith's stroke font
//!   (`layout::legend`). The legend is not clipped at mask openings; the
//!   pre-flight check reports ink over pads.
//! - **Profile** (`Profile,NP`). The outer outline, cutouts and non-plated
//!   slots, with exact arcs. Plated straight slots are routed in the plated
//!   drill file instead.
use super::gerber::{Aperture, Seg, Writer, escape, macro_body, units};
use super::snapshot::Identity;
use super::{FabFile, FabricationOptions, FileGroup};
use crate::diagnostics::{Error, Result};
use crate::geometry::{Point, Shape, Transform2, rounded_path, signed_area2};
use crate::ids::Id;
use crate::layout::physical::LandOwner;
use crate::layout::{self, PlacedPad};
use crate::layout::{BoardDrawing, PlacedItem};
use crate::library::{CHECK_CHORD_MM, OffsetPiece, Outline, PadKind, PadShape, PasteRule, Segment};
use crate::model::board::CutoutKind;
use crate::model::fill::FilledRegion;
use crate::model::{CopperLayer, Layer, Project};
use std::borrow::Cow;
use std::collections::BTreeMap;

/// The pen the profile is drawn with, mm (its centre line is the edge).
pub const PROFILE_PEN_MM: f64 = 0.05;

/// The file attributes every layer of one set shares: the generating
/// software, the creation date when asked, the release identity
/// (`.ProjectId,<name>,<guid>,<revision>`) and that all share coordinates.
pub(super) fn common_attributes(
    identity: &Identity,
    options: &FabricationOptions,
) -> Vec<(&'static str, String)> {
    let mut out = vec![(
        "GenerationSoftware",
        format!(
            "{0},{0},{1}",
            crate::product::NAME,
            env!("CARGO_PKG_VERSION")
        ),
    )];
    if let Some(date) = &options.creation_date {
        out.push(("CreationDate", escape(date)));
    }
    out.push((
        "ProjectId",
        format!(
            "{},{},{}",
            escape(&identity.name),
            identity.guid,
            escape(&identity.revision)
        ),
    ));
    out.push(("SameCoordinates", String::new()));
    out
}

/// The X2 file function of a copper layer: `Copper,L2,Inr`.
pub fn copper_function(project: &Project, layer: CopperLayer) -> String {
    let n = project.stackup.index(layer).map_or(1, |i| i + 1);
    let side = match layer {
        CopperLayer::Top => "Top",
        CopperLayer::Bottom => "Bot",
        CopperLayer::Inner(_) => "Inr",
    };
    format!("Copper,L{n},{side}")
}

/// The file name part of a copper layer: `copper-l2-inner1`.
pub fn copper_name(project: &Project, layer: CopperLayer) -> String {
    let n = project.stackup.index(layer).map_or(1, |i| i + 1);
    match layer {
        CopperLayer::Top => format!("copper-l{n}-top"),
        CopperLayer::Bottom => format!("copper-l{n}-bottom"),
        CopperLayer::Inner(k) => format!("copper-l{n}-inner{k}"),
    }
}

fn side_word(side: Layer) -> &'static str {
    match side {
        Layer::Top => "top",
        Layer::Bottom => "bottom",
    }
}

fn side_code(side: Layer) -> &'static str {
    match side {
        Layer::Top => "Top",
        Layer::Bottom => "Bot",
    }
}

/// What the layers read once per set.
struct Board<'a> {
    project: &'a Project,
    pads: Vec<PlacedPad>,
    bridges: Vec<layout::PlacedBridge>,
    labels: BTreeMap<(Id, crate::ids::PadId), String>,
    designators: BTreeMap<Id, String>,
    mask_expansion: f64,
    paste_reduction: f64,
}

impl<'a> Board<'a> {
    fn of(project: &'a Project) -> Self {
        let rules = project.rules.effective();
        Self {
            project,
            pads: layout::placed_pads(project),
            bridges: layout::placed_bridges(project),
            labels: layout::pad_labels(project),
            designators: project
                .instances
                .iter()
                .map(|i| (i.id, i.designator.clone()))
                .collect(),
            mask_expansion: rules.mask.expansion_nm.to_mm_f64(),
            paste_reduction: rules.paste.reduction_nm.to_mm_f64(),
        }
    }

    fn net(&self, net: Option<Id>) -> String {
        net.map(|n| escape(self.project.net_name(n)))
            .unwrap_or_default()
    }

    fn designator(&self, instance: Id) -> String {
        escape(self.designators.get(&instance).map_or("", String::as_str))
    }

    fn pad_attributes(&self, pad: &PlacedPad) -> Vec<(&'static str, String)> {
        let designator = self.designator(pad.instance);
        let label = self
            .labels
            .get(&(pad.instance, pad.pad.id))
            .map(|l| escape(l))
            .unwrap_or_default();
        let mut out = vec![("C", designator.clone())];
        if !label.is_empty() {
            out.push(("P", format!("{designator},{label}")));
        }
        out.push(("N", self.net(pad.net)));
        out
    }
}

/// Every Gerber layer file of `project`, copper top to bottom, then mask,
/// paste and legend (top, bottom) and the profile.
pub fn layers(
    project: &Project,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let board = Board::of(project);
    let common = common_attributes(identity, options);
    let mut files = Vec::new();
    for layer in project.stackup.layers() {
        let mut attributes = common.clone();
        attributes.push(("FileFunction", copper_function(project, layer)));
        attributes.push(("FilePolarity", "Positive".into()));
        let bytes = copper(&board, layer, &attributes)?;
        files.push(FabFile {
            name: format!("{stem}-{}.gbr", copper_name(project, layer)),
            group: FileGroup::Gerber,
            description: format!("{} copper", layer.name()),
            bytes,
        });
    }
    for side in [Layer::Top, Layer::Bottom] {
        let masked = match side {
            Layer::Top => project.stackup.mask_top,
            Layer::Bottom => project.stackup.mask_bottom,
        };
        if !masked {
            continue;
        }
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Soldermask,{}", side_code(side))));
        attributes.push(("FilePolarity", "Negative".into()));
        files.push(FabFile {
            name: format!("{stem}-mask-{}.gbr", side_word(side)),
            group: FileGroup::Gerber,
            description: format!("Solder mask {} (openings)", side_word(side)),
            bytes: mask(&board, side, &attributes)?,
        });
    }
    for side in [Layer::Top, Layer::Bottom] {
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Paste,{}", side_code(side))));
        attributes.push(("FilePolarity", "Positive".into()));
        if let Some(bytes) = paste(&board, side, &attributes)? {
            files.push(FabFile {
                name: format!("{stem}-paste-{}.gbr", side_word(side)),
                group: FileGroup::Gerber,
                description: format!("Solder paste {}", side_word(side)),
                bytes,
            });
        }
    }
    for side in [Layer::Top, Layer::Bottom] {
        let printed = match side {
            Layer::Top => project.stackup.silkscreen_top,
            Layer::Bottom => project.stackup.silkscreen_bottom,
        };
        if !printed {
            continue;
        }
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Legend,{}", side_code(side))));
        attributes.push(("FilePolarity", "Positive".into()));
        if let Some(bytes) = legend(&board, side, &attributes)? {
            files.push(FabFile {
                name: format!("{stem}-legend-{}.gbr", side_word(side)),
                group: FileGroup::Gerber,
                description: format!("Legend (silkscreen) {}", side_word(side)),
                bytes,
            });
        }
    }
    let mut attributes = common;
    attributes.push(("FileFunction", "Profile,NP".into()));
    attributes.push(("FilePolarity", "Positive".into()));
    files.push(FabFile {
        name: format!("{stem}-profile.gbr"),
        group: FileGroup::Gerber,
        description: "Board profile (outline, cutouts and slots)".into(),
        bytes: profile(project, &attributes)?,
    });
    Ok(files)
}

/// Panelized Gerber X2 layers for `project` under `resolved`, replicating
/// every unit layer through each slot transform, adding panel rail fiducials,
/// panel perimeter profile and `{stem}-vscore.gbr` when V-scores exist.
pub fn layers_panel(
    project: &Project,
    resolved: &super::panel::ResolvedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let board = Board::of(project);
    let common = common_attributes(identity, options);
    let mut files = Vec::new();
    for layer in project.stackup.layers() {
        let mut attributes = common.clone();
        attributes.push(("FileFunction", copper_function(project, layer)));
        attributes.push(("FilePolarity", "Positive".into()));
        let bytes = copper_panel(&board, resolved, layer, &attributes)?;
        files.push(FabFile {
            name: format!("{stem}-{}.gbr", copper_name(project, layer)),
            group: FileGroup::Gerber,
            description: format!("{} copper (panel)", layer.name()),
            bytes,
        });
    }
    for side in [Layer::Top, Layer::Bottom] {
        let masked = match side {
            Layer::Top => project.stackup.mask_top,
            Layer::Bottom => project.stackup.mask_bottom,
        };
        if !masked {
            continue;
        }
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Soldermask,{}", side_code(side))));
        attributes.push(("FilePolarity", "Negative".into()));
        files.push(FabFile {
            name: format!("{stem}-mask-{}.gbr", side_word(side)),
            group: FileGroup::Gerber,
            description: format!("Solder mask {} (panel openings)", side_word(side)),
            bytes: mask_panel(&board, resolved, side, &attributes)?,
        });
    }
    for side in [Layer::Top, Layer::Bottom] {
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Paste,{}", side_code(side))));
        attributes.push(("FilePolarity", "Positive".into()));
        if let Some(bytes) = paste_panel(&board, resolved, side, &attributes)? {
            files.push(FabFile {
                name: format!("{stem}-paste-{}.gbr", side_word(side)),
                group: FileGroup::Gerber,
                description: format!("Solder paste {} (panel)", side_word(side)),
                bytes,
            });
        }
    }
    for side in [Layer::Top, Layer::Bottom] {
        let printed = match side {
            Layer::Top => project.stackup.silkscreen_top,
            Layer::Bottom => project.stackup.silkscreen_bottom,
        };
        if !printed {
            continue;
        }
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Legend,{}", side_code(side))));
        attributes.push(("FilePolarity", "Positive".into()));
        if let Some(bytes) = legend_panel(&board, resolved, side, &attributes)? {
            files.push(FabFile {
                name: format!("{stem}-legend-{}.gbr", side_word(side)),
                group: FileGroup::Gerber,
                description: format!("Legend (silkscreen) {} (panel)", side_word(side)),
                bytes,
            });
        }
    }
    let mut attributes = common;
    attributes.push(("FileFunction", "Profile,NP".into()));
    attributes.push(("FilePolarity", "Positive".into()));
    files.push(FabFile {
        name: format!("{stem}-profile.gbr"),
        group: FileGroup::Gerber,
        description: "Panel profile (outer perimeter, unit outlines and cutouts)".into(),
        bytes: profile_panel(project, resolved, &attributes)?,
    });
    if let Some(vscore) = super::panel::vscore_gerber(resolved, identity, options, stem)? {
        files.push(vscore);
    }
    Ok(files)
}

/// Merged Gerber X2 layers for a heterogeneous / mixed-board panel combining
/// multiple distinct boards, rail fiducials, outer panel perimeter, per-board
/// outlines & cutouts, continuous V-score cut lines, and routed separation slots.
pub(super) fn layers_mixed_panel(
    stackup: &super::mixed_panel::ResolvedMixedPanelStackup,
    boards_map: &BTreeMap<String, &Project>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<Vec<FabFile>> {
    let boards: BTreeMap<&str, Board<'_>> = boards_map
        .iter()
        .map(|(k, p)| (k.as_str(), Board::of(p)))
        .collect();
    let common = common_attributes(identity, options);
    let mut files = Vec::new();

    for (k, &layer) in stackup.copper_layers.iter().enumerate() {
        let n = k + 1;
        let (file_part, side) = match layer {
            CopperLayer::Top => (format!("copper-l{n}-top"), "Top"),
            CopperLayer::Bottom => (format!("copper-l{n}-bottom"), "Bot"),
            CopperLayer::Inner(i) => (format!("copper-l{n}-inner{i}"), "Inr"),
        };
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Copper,L{n},{side}")));
        attributes.push(("FilePolarity", "Positive".into()));
        let bytes = copper_mixed_panel(&boards, resolved, layer, &attributes)?;
        files.push(FabFile {
            name: format!("{stem}-{file_part}.gbr"),
            group: FileGroup::Gerber,
            description: format!("{} copper (mixed panel)", layer.name()),
            bytes,
        });
    }

    for side in [Layer::Top, Layer::Bottom] {
        let masked = match side {
            Layer::Top => stackup.mask_top,
            Layer::Bottom => stackup.mask_bottom,
        };
        if !masked {
            continue;
        }
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Soldermask,{}", side_code(side))));
        attributes.push(("FilePolarity", "Negative".into()));
        files.push(FabFile {
            name: format!("{stem}-mask-{}.gbr", side_word(side)),
            group: FileGroup::Gerber,
            description: format!("Solder mask {} (mixed panel openings)", side_word(side)),
            bytes: mask_mixed_panel(&boards, resolved, side, &attributes)?,
        });
    }

    for side in [Layer::Top, Layer::Bottom] {
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Paste,{}", side_code(side))));
        attributes.push(("FilePolarity", "Positive".into()));
        if let Some(bytes) = paste_mixed_panel(&boards, resolved, side, &attributes)? {
            files.push(FabFile {
                name: format!("{stem}-paste-{}.gbr", side_word(side)),
                group: FileGroup::Gerber,
                description: format!("Solder paste {} (mixed panel)", side_word(side)),
                bytes,
            });
        }
    }

    for side in [Layer::Top, Layer::Bottom] {
        let printed = match side {
            Layer::Top => stackup.silkscreen_top,
            Layer::Bottom => stackup.silkscreen_bottom,
        };
        if !printed {
            continue;
        }
        let mut attributes = common.clone();
        attributes.push(("FileFunction", format!("Legend,{}", side_code(side))));
        attributes.push(("FilePolarity", "Positive".into()));
        if let Some(bytes) = legend_mixed_panel(&boards, resolved, side, &attributes)? {
            files.push(FabFile {
                name: format!("{stem}-legend-{}.gbr", side_word(side)),
                group: FileGroup::Gerber,
                description: format!("Legend (silkscreen) {} (mixed panel)", side_word(side)),
                bytes,
            });
        }
    }

    let mut attributes = common;
    attributes.push(("FileFunction", "Profile,NP".into()));
    attributes.push(("FilePolarity", "Positive".into()));
    files.push(FabFile {
        name: format!("{stem}-profile.gbr"),
        group: FileGroup::Gerber,
        description: "Mixed-board panel profile (perimeter, board outlines and cutouts)".into(),
        bytes: profile_mixed_panel(boards_map, resolved, &attributes)?,
    });
    if let Some(vscore) =
        super::mixed_panel::mixed_vscore_gerber(resolved, identity, options, stem)?
    {
        files.push(vscore);
    }
    if let Some(rout) = super::mixed_panel::mixed_rout_gerber(resolved, identity, options, stem)? {
        files.push(rout);
    }
    Ok(files)
}

fn copper_mixed_panel(
    boards: &BTreeMap<&str, Board<'_>>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    layer: CopperLayer,
    attributes: &[(&str, String)],
) -> Result<Vec<u8>> {
    let mut w = Writer::new(attributes);
    for slot in &resolved.slots {
        let Some(board) = boards.get(slot.board_id.as_str()) else {
            continue;
        };
        let project = board.project;
        let lands = layout::physical::lands_of(project, &board.pads);
        let placed: BTreeMap<(Id, crate::ids::PadId), &PlacedPad> = board
            .pads
            .iter()
            .map(|p| ((p.instance, p.pad.id), p))
            .collect();
        let st = &slot.transform;
        for fill in project.fills.iter().filter(|f| f.layer == layer) {
            if let Some(computed) = &fill.computed {
                for region in &computed.regions {
                    let outer: Vec<Point> = region
                        .outer
                        .iter()
                        .map(|p| st.apply(p.to_mm_f64()))
                        .collect();
                    let holes: Vec<Vec<Point>> = region
                        .holes
                        .iter()
                        .map(|h| h.iter().map(|p| st.apply(p.to_mm_f64())).collect())
                        .collect();
                    w.object(&[("N", board.net(fill.net))]);
                    w.polarity(true);
                    if holes.is_empty() {
                        polygon_region(&mut w, Some("Conductor"), &outer)?;
                    } else {
                        polygon_region(&mut w, Some("Conductor"), &cut_in(outer, holes)?)?;
                    }
                }
            }
        }
        w.polarity(true);
        for bridge in board.bridges.iter().filter(|b| b.layer == layer) {
            let (start, segs) = outline_path(&bridge.outline, st);
            w.object(&[("C", slot.disambiguate(&board.designator(bridge.instance)))]);
            w.region(Some("EtchedComponent"), start, &segs)?;
        }
        for track in project.tracks.iter().filter(|t| t.layer == layer) {
            let d = w.aperture(Aperture::circle(track.width_mm())?, Some("Conductor"));
            w.object(&[("N", board.net(Some(track.net)))]);
            w.stroke(
                d,
                st.apply(track.start_mm()),
                &[Seg::Line(st.apply(track.end_mm()))],
            )?;
        }
        let stack = project.stackup.layers();
        for via in project.vias.iter().filter(|v| v.on(layer, &stack)) {
            let d = w.aperture(Aperture::circle(via.diameter_mm())?, Some("ViaPad"));
            w.object(&[("N", board.net(Some(via.net)))]);
            w.flash(d, st.apply(via.position_mm()))?;
        }
        for l in lands.iter().filter(|l| l.on(layer)) {
            if let (LandOwner::Washer { .. }, Shape::Circle { center, radius }) =
                (l.owner, &l.outline)
            {
                let d = w.aperture(Aperture::circle(2.0 * radius)?, Some("WasherPad"));
                w.object(&[]);
                w.flash(d, st.apply(*center))?;
            }
        }
        for l in lands.iter().filter(|l| l.on(layer)) {
            let LandOwner::Pad { instance, pad } = l.owner else {
                continue;
            };
            let Some(pad) = placed.get(&(instance, pad)) else {
                continue;
            };
            let Some(shape) = pad.pad.shape.grown(0.0, CHECK_CHORD_MM) else {
                continue;
            };
            let mut attrs = board.pad_attributes(pad);
            for (k, v) in &mut attrs {
                if *k == "C" && !v.is_empty() {
                    *v = slot.disambiguate(v);
                }
            }
            w.object(&attrs);
            let exact = match &pad.pad.shape {
                PadShape::Custom { outline } => Some(outline),
                _ => None,
            };
            land(
                &mut w,
                &shape,
                exact,
                &pad.pad_transform().then(st),
                Some(pad_function(pad)),
            )?;
        }
    }
    let fid_side = match layer {
        CopperLayer::Top => Some(Layer::Top),
        CopperLayer::Bottom => Some(Layer::Bottom),
        CopperLayer::Inner(_) => None,
    };
    if let Some(side) = fid_side {
        w.object(&[]);
        for fid in resolved.fiducials.iter().filter(|f| f.side == side) {
            let d = w.aperture(
                Aperture::circle(fid.pad_dia_mm)?,
                Some("FiducialPad,Global"),
            );
            w.flash(d, fid.at)?;
        }
    }
    w.object(&[]);
    w.finish()
}

fn mask_mixed_panel(
    boards: &BTreeMap<&str, Board<'_>>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    side: Layer,
    attributes: &[(&str, String)],
) -> Result<Vec<u8>> {
    let mut w = Writer::new(attributes);
    for slot in &resolved.slots {
        let Some(board) = boards.get(slot.board_id.as_str()) else {
            continue;
        };
        let project = board.project;
        let e = board.mask_expansion;
        let st = &slot.transform;
        let stack = project.stackup.layers();
        for via in project
            .vias
            .iter()
            .filter(|v| !v.is_tented_on(side) && v.on(CopperLayer::from(side), &stack))
        {
            let d = w.aperture(Aperture::circle(via.mask_opening(e))?, None);
            w.flash(d, st.apply(via.position_mm()))?;
        }
        for hole in &project.board().holes {
            let size = if hole.plated {
                hole.pad_diameter_mm().unwrap_or_else(|| hole.drill_mm())
            } else {
                hole.drill_mm()
            };
            let d = w.aperture(Aperture::circle(size + 2.0 * e)?, None);
            w.flash(d, st.apply(hole.at_mm()))?;
        }
        for pad in &board.pads {
            let on = match pad.pad.kind {
                PadKind::PlatedThrough | PadKind::NonPlatedHole => true,
                _ => pad.layer == side,
            };
            if !on {
                continue;
            }
            let Some(by) = pad.mask_expansion(e) else {
                continue;
            };
            let exact = match &pad.pad.shape {
                PadShape::Custom { outline } if by == 0.0 => Some(outline),
                _ => None,
            };
            for piece in pad.pad.shape.offset_pieces(by, CHECK_CHORD_MM) {
                opening(&mut w, &piece, exact, &pad.pad_transform().then(st))?;
            }
        }
    }
    for fid in resolved.fiducials.iter().filter(|f| f.side == side) {
        let d = w.aperture(Aperture::circle(fid.mask_dia_mm)?, None);
        w.flash(d, fid.at)?;
    }
    w.finish()
}

fn paste_mixed_panel(
    boards: &BTreeMap<&str, Board<'_>>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    side: Layer,
    attributes: &[(&str, String)],
) -> Result<Option<Vec<u8>>> {
    let mut w = Writer::new(attributes);
    let mut any = false;
    for slot in &resolved.slots {
        let Some(board) = boards.get(slot.board_id.as_str()) else {
            continue;
        };
        let st = &slot.transform;
        for pad in board.pads.iter().filter(|p| {
            p.layer == side
                && crate::instances::ties::prints_paste(board.project, p.instance, p.terminal)
        }) {
            let t = pad.pad_transform().then(st);
            let shrink = |by: f64| pad.pad.shape.offset_pieces(-by, CHECK_CHORD_MM);
            let pieces: Vec<OffsetPiece> = match &pad.pad.paste {
                PasteRule::Inherit => match pad.pad.kind {
                    PadKind::Smd | PadKind::ExposedThermal | PadKind::Mechanical
                        if pad.pad.hole.is_none() =>
                    {
                        shrink(board.paste_reduction)
                    }
                    _ => Vec::new(),
                },
                PasteRule::None => Vec::new(),
                PasteRule::Reduction(r) => shrink(r.to_mm_f64()),
                PasteRule::Windows(windows) => windows
                    .iter()
                    .map(|win| OffsetPiece {
                        outer: win.shape.to_mm(),
                        holes: Vec::new(),
                    })
                    .collect(),
            };
            for piece in &pieces {
                let exact = match (&pad.pad.shape, &pad.pad.paste) {
                    (PadShape::Custom { outline }, PasteRule::Reduction(r)) if r.get() == 0 => {
                        Some(outline)
                    }
                    (PadShape::Custom { outline }, PasteRule::Inherit)
                        if board.paste_reduction == 0.0 =>
                    {
                        Some(outline)
                    }
                    _ => None,
                };
                opening(&mut w, piece, exact, &t)?;
                any = true;
            }
        }
    }
    if !any {
        return Ok(None);
    }
    w.finish().map(Some)
}

fn legend_mixed_panel(
    boards: &BTreeMap<&str, Board<'_>>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    side: Layer,
    attributes: &[(&str, String)],
) -> Result<Option<Vec<u8>>> {
    let mut w = Writer::new(attributes);
    let mut any = false;
    for slot in &resolved.slots {
        let Some(board) = boards.get(slot.board_id.as_str()) else {
            continue;
        };
        let silk = board.project.rules.effective().silkscreen;
        let graphics = layout::placed_graphics(board.project);
        let st = &slot.transform;
        for graphic in &graphics {
            if graphic.layer != BoardDrawing::Silkscreen(side) {
                continue;
            }
            match graphic.instance() {
                Some(instance) => {
                    w.object(&[("C", slot.disambiguate(&board.designator(instance)))])
                }
                None => w.object(&[]),
            }
            match &graphic.item {
                PlacedItem::Shape {
                    shape,
                    width,
                    filled,
                } => {
                    for (start, segs, closed) in shape_paths(&shape.transformed(st)) {
                        if *filled && closed {
                            w.region(None, start, &segs)?;
                            any = true;
                        }
                        if *width > 0.0 {
                            let d = w.aperture(Aperture::circle(*width)?, None);
                            w.stroke(d, start, &segs)?;
                            any = true;
                        }
                    }
                }
                PlacedItem::Text(text) => {
                    let strokes = layout::legend::text_strokes(text, &silk);
                    if strokes.strokes.is_empty() {
                        continue;
                    }
                    let d = w.aperture(Aperture::circle(strokes.width)?, None);
                    for stroke in &strokes.strokes {
                        let pts: Vec<Point> = stroke.iter().map(|p| st.apply(*p)).collect();
                        let Some((first, rest)) = pts.split_first() else {
                            continue;
                        };
                        if rest.is_empty() {
                            w.flash(d, *first)?;
                        } else {
                            let segs: Vec<Seg> = rest.iter().map(|p| Seg::Line(*p)).collect();
                            w.stroke(d, *first, &segs)?;
                        }
                        any = true;
                    }
                }
            }
        }
    }
    w.object(&[]);
    if !any {
        return Ok(None);
    }
    w.finish().map(Some)
}

fn profile_mixed_panel(
    boards_map: &BTreeMap<String, &Project>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    attributes: &[(&str, String)],
) -> Result<Vec<u8>> {
    let mut w = Writer::new(attributes);
    let d = w.aperture(Aperture::circle(PROFILE_PEN_MM)?, Some("Profile"));
    let pb = resolved.panel_bounds;
    w.stroke(
        d,
        [pb.min[0], pb.min[1]],
        &[
            Seg::Line([pb.max[0], pb.min[1]]),
            Seg::Line([pb.max[0], pb.max[1]]),
            Seg::Line([pb.min[0], pb.max[1]]),
            Seg::Line([pb.min[0], pb.min[1]]),
        ],
    )?;
    for slot in &resolved.slots {
        let Some(project) = boards_map.get(&slot.board_id).copied() else {
            continue;
        };
        let board = project.board();
        let (start, segs) = outline_path(&board.outer, &slot.transform);
        w.stroke(d, start, &segs)?;
        for cutout in &board.cutouts {
            if matches!(cutout.kind, CutoutKind::Slot { plated: true }) {
                super::representable(project)?;
                continue;
            }
            let (start, segs) = outline_path(&cutout.outline, &slot.transform);
            w.stroke(d, start, &segs)?;
        }
    }
    w.finish()
}

fn copper_panel(
    board: &Board<'_>,
    resolved: &super::panel::ResolvedPanel,
    layer: CopperLayer,
    attributes: &[(&str, String)],
) -> Result<Vec<u8>> {
    let project = board.project;
    let mut w = Writer::new(attributes);
    let lands = layout::physical::lands_of(project, &board.pads);
    let placed: BTreeMap<(Id, crate::ids::PadId), &PlacedPad> = board
        .pads
        .iter()
        .map(|p| ((p.instance, p.pad.id), p))
        .collect();
    for slot in &resolved.slots {
        let st = &slot.transform;
        for fill in project.fills.iter().filter(|f| f.layer == layer) {
            if let Some(computed) = &fill.computed {
                for region in &computed.regions {
                    let outer: Vec<Point> = region
                        .outer
                        .iter()
                        .map(|p| st.apply(p.to_mm_f64()))
                        .collect();
                    let holes: Vec<Vec<Point>> = region
                        .holes
                        .iter()
                        .map(|h| h.iter().map(|p| st.apply(p.to_mm_f64())).collect())
                        .collect();
                    w.object(&[("N", board.net(fill.net))]);
                    w.polarity(true);
                    if holes.is_empty() {
                        polygon_region(&mut w, Some("Conductor"), &outer)?;
                    } else {
                        polygon_region(&mut w, Some("Conductor"), &cut_in(outer, holes)?)?;
                    }
                }
            }
        }
        w.polarity(true);
        for bridge in board.bridges.iter().filter(|b| b.layer == layer) {
            let (start, segs) = outline_path(&bridge.outline, st);
            w.object(&[(
                "C",
                format!("{}_{}", board.designator(bridge.instance), slot.label),
            )]);
            w.region(Some("EtchedComponent"), start, &segs)?;
        }
        for track in project.tracks.iter().filter(|t| t.layer == layer) {
            let d = w.aperture(Aperture::circle(track.width_mm())?, Some("Conductor"));
            w.object(&[("N", board.net(Some(track.net)))]);
            w.stroke(
                d,
                st.apply(track.start_mm()),
                &[Seg::Line(st.apply(track.end_mm()))],
            )?;
        }
        let stack = project.stackup.layers();
        for via in project.vias.iter().filter(|v| v.on(layer, &stack)) {
            let d = w.aperture(Aperture::circle(via.diameter_mm())?, Some("ViaPad"));
            w.object(&[("N", board.net(Some(via.net)))]);
            w.flash(d, st.apply(via.position_mm()))?;
        }
        for l in lands.iter().filter(|l| l.on(layer)) {
            if let (LandOwner::Washer { .. }, Shape::Circle { center, radius }) =
                (l.owner, &l.outline)
            {
                let d = w.aperture(Aperture::circle(2.0 * radius)?, Some("WasherPad"));
                w.object(&[]);
                w.flash(d, st.apply(*center))?;
            }
        }
        for l in lands.iter().filter(|l| l.on(layer)) {
            let LandOwner::Pad { instance, pad } = l.owner else {
                continue;
            };
            let Some(pad) = placed.get(&(instance, pad)) else {
                continue;
            };
            let Some(shape) = pad.pad.shape.grown(0.0, CHECK_CHORD_MM) else {
                continue;
            };
            let mut attrs = board.pad_attributes(pad);
            for (k, v) in &mut attrs {
                if *k == "C" && !v.is_empty() {
                    *v = format!("{v}_{}", slot.label);
                }
            }
            w.object(&attrs);
            let exact = match &pad.pad.shape {
                PadShape::Custom { outline } => Some(outline),
                _ => None,
            };
            land(
                &mut w,
                &shape,
                exact,
                &pad.pad_transform().then(st),
                Some(pad_function(pad)),
            )?;
        }
    }
    // Panel rail fiducials on outer copper layers.
    let fid_side = match layer {
        CopperLayer::Top => Some(Layer::Top),
        CopperLayer::Bottom => Some(Layer::Bottom),
        CopperLayer::Inner(_) => None,
    };
    if let Some(side) = fid_side {
        w.object(&[]);
        for fid in resolved.fiducials.iter().filter(|f| f.side == side) {
            let d = w.aperture(
                Aperture::circle(fid.pad_dia_mm)?,
                Some("FiducialPad,Global"),
            );
            w.flash(d, fid.at)?;
        }
    }
    w.object(&[]);
    w.finish()
}

fn mask_panel(
    board: &Board<'_>,
    resolved: &super::panel::ResolvedPanel,
    side: Layer,
    attributes: &[(&str, String)],
) -> Result<Vec<u8>> {
    let project = board.project;
    let mut w = Writer::new(attributes);
    let e = board.mask_expansion;
    for slot in &resolved.slots {
        let st = &slot.transform;
        let stack = project.stackup.layers();
        for via in project
            .vias
            .iter()
            .filter(|v| !v.is_tented_on(side) && v.on(CopperLayer::from(side), &stack))
        {
            let d = w.aperture(Aperture::circle(via.mask_opening(e))?, None);
            w.flash(d, st.apply(via.position_mm()))?;
        }
        for hole in &project.board().holes {
            let size = if hole.plated {
                hole.pad_diameter_mm().unwrap_or_else(|| hole.drill_mm())
            } else {
                hole.drill_mm()
            };
            let d = w.aperture(Aperture::circle(size + 2.0 * e)?, None);
            w.flash(d, st.apply(hole.at_mm()))?;
        }
        for pad in &board.pads {
            let on = match pad.pad.kind {
                PadKind::PlatedThrough | PadKind::NonPlatedHole => true,
                _ => pad.layer == side,
            };
            if !on {
                continue;
            }
            let Some(by) = pad.mask_expansion(e) else {
                continue;
            };
            let exact = match &pad.pad.shape {
                PadShape::Custom { outline } if by == 0.0 => Some(outline),
                _ => None,
            };
            for piece in pad.pad.shape.offset_pieces(by, CHECK_CHORD_MM) {
                opening(&mut w, &piece, exact, &pad.pad_transform().then(st))?;
            }
        }
    }
    for fid in resolved.fiducials.iter().filter(|f| f.side == side) {
        let d = w.aperture(Aperture::circle(fid.mask_dia_mm)?, None);
        w.flash(d, fid.at)?;
    }
    w.finish()
}

fn paste_panel(
    board: &Board<'_>,
    resolved: &super::panel::ResolvedPanel,
    side: Layer,
    attributes: &[(&str, String)],
) -> Result<Option<Vec<u8>>> {
    let mut w = Writer::new(attributes);
    let mut any = false;
    for slot in &resolved.slots {
        let st = &slot.transform;
        for pad in board.pads.iter().filter(|p| {
            p.layer == side
                && crate::instances::ties::prints_paste(board.project, p.instance, p.terminal)
        }) {
            let t = pad.pad_transform().then(st);
            let shrink = |by: f64| pad.pad.shape.offset_pieces(-by, CHECK_CHORD_MM);
            let pieces: Vec<OffsetPiece> = match &pad.pad.paste {
                PasteRule::Inherit => match pad.pad.kind {
                    PadKind::Smd | PadKind::ExposedThermal | PadKind::Mechanical
                        if pad.pad.hole.is_none() =>
                    {
                        shrink(board.paste_reduction)
                    }
                    _ => Vec::new(),
                },
                PasteRule::None => Vec::new(),
                PasteRule::Reduction(r) => shrink(r.to_mm_f64()),
                PasteRule::Windows(windows) => windows
                    .iter()
                    .map(|win| OffsetPiece {
                        outer: win.shape.to_mm(),
                        holes: Vec::new(),
                    })
                    .collect(),
            };
            for piece in &pieces {
                let exact = match (&pad.pad.shape, &pad.pad.paste) {
                    (PadShape::Custom { outline }, PasteRule::Reduction(r)) if r.get() == 0 => {
                        Some(outline)
                    }
                    (PadShape::Custom { outline }, PasteRule::Inherit)
                        if board.paste_reduction == 0.0 =>
                    {
                        Some(outline)
                    }
                    _ => None,
                };
                opening(&mut w, piece, exact, &t)?;
                any = true;
            }
        }
    }
    if !any {
        return Ok(None);
    }
    w.finish().map(Some)
}

fn legend_panel(
    board: &Board<'_>,
    resolved: &super::panel::ResolvedPanel,
    side: Layer,
    attributes: &[(&str, String)],
) -> Result<Option<Vec<u8>>> {
    let mut w = Writer::new(attributes);
    let mut any = false;
    let silk = board.project.rules.effective().silkscreen;
    let graphics = layout::placed_graphics(board.project);
    for slot in &resolved.slots {
        let st = &slot.transform;
        for graphic in &graphics {
            if graphic.layer != BoardDrawing::Silkscreen(side) {
                continue;
            }
            match graphic.instance() {
                Some(instance) => w.object(&[(
                    "C",
                    format!("{}_{}", board.designator(instance), slot.label),
                )]),
                None => w.object(&[]),
            }
            match &graphic.item {
                PlacedItem::Shape {
                    shape,
                    width,
                    filled,
                } => {
                    for (start, segs, closed) in shape_paths(&shape.transformed(st)) {
                        if *filled && closed {
                            w.region(None, start, &segs)?;
                            any = true;
                        }
                        if *width > 0.0 {
                            let d = w.aperture(Aperture::circle(*width)?, None);
                            w.stroke(d, start, &segs)?;
                            any = true;
                        }
                    }
                }
                PlacedItem::Text(text) => {
                    let strokes = layout::legend::text_strokes(text, &silk);
                    if strokes.strokes.is_empty() {
                        continue;
                    }
                    let d = w.aperture(Aperture::circle(strokes.width)?, None);
                    for stroke in &strokes.strokes {
                        let pts: Vec<Point> = stroke.iter().map(|p| st.apply(*p)).collect();
                        let Some((first, rest)) = pts.split_first() else {
                            continue;
                        };
                        if rest.is_empty() {
                            w.flash(d, *first)?;
                        } else {
                            let segs: Vec<Seg> = rest.iter().map(|p| Seg::Line(*p)).collect();
                            w.stroke(d, *first, &segs)?;
                        }
                        any = true;
                    }
                }
            }
        }
    }
    w.object(&[]);
    if !any {
        return Ok(None);
    }
    w.finish().map(Some)
}

fn profile_panel(
    project: &Project,
    resolved: &super::panel::ResolvedPanel,
    attributes: &[(&str, String)],
) -> Result<Vec<u8>> {
    let board = project.board();
    let mut w = Writer::new(attributes);
    let d = w.aperture(Aperture::circle(PROFILE_PEN_MM)?, Some("Profile"));
    // Outer panel perimeter
    let pb = resolved.panel_bounds;
    w.stroke(
        d,
        [pb.min[0], pb.min[1]],
        &[
            Seg::Line([pb.max[0], pb.min[1]]),
            Seg::Line([pb.max[0], pb.max[1]]),
            Seg::Line([pb.min[0], pb.max[1]]),
            Seg::Line([pb.min[0], pb.min[1]]),
        ],
    )?;
    // Unit outlines & non-plated cutouts in every slot
    for slot in &resolved.slots {
        let (start, segs) = outline_path(&board.outer, &slot.transform);
        w.stroke(d, start, &segs)?;
        for cutout in &board.cutouts {
            if matches!(cutout.kind, CutoutKind::Slot { plated: true }) {
                super::representable(project)?;
                continue;
            }
            let (start, segs) = outline_path(&cutout.outline, &slot.transform);
            w.stroke(d, start, &segs)?;
        }
    }
    w.finish()
}

/// The X2 aperture function of a pad's copper.
fn pad_function(pad: &PlacedPad) -> &'static str {
    match pad.pad.kind {
        PadKind::PlatedThrough => "ComponentPad",
        PadKind::Fiducial => match pad.pad.fiducial_role {
            Some(crate::library::FiducialRole::Global) => "FiducialPad,Global",
            _ => "FiducialPad,Local",
        },
        PadKind::Smd | PadKind::ExposedThermal | PadKind::Mechanical | PadKind::NonPlatedHole => {
            if pad.pad.hole.is_some() {
                "ComponentPad"
            } else {
                "SMDPad,CuDef"
            }
        }
    }
}

fn copper(board: &Board<'_>, layer: CopperLayer, attributes: &[(&str, String)]) -> Result<Vec<u8>> {
    let project = board.project;
    let mut w = Writer::new(attributes);
    // A hole only removes copper from its own pour. Compose all pours of
    // a net before drawing any clear objects on the shared layer image.
    let mut by_net: BTreeMap<Option<Id>, Vec<&[FilledRegion]>> = BTreeMap::new();
    for fill in project.fills.iter().filter(|f| f.layer == layer) {
        if let Some(copper) = &fill.computed
            && !copper.regions.is_empty()
        {
            by_net.entry(fill.net).or_default().push(&copper.regions);
        }
    }
    let mut unions = Vec::new();
    for (net, pours) in by_net {
        let regions = match pours.as_slice() {
            // Regions no fill computation returns: plotted one by one, a
            // region's holes would erase the copper of another.
            pours if pours.iter().any(|p| !layout::fill::sound(p)) => {
                Cow::Owned(layout::fill::united(pours.iter().flat_map(|p| p.iter())))
            }
            [only] => Cow::Borrowed(*only),
            many => Cow::Owned(layout::fill::copper_union(
                many.iter().flat_map(|pour| pour.iter()),
                &[],
            )),
        };
        unions.push((net, regions));
    }
    let mut regions: Vec<_> = unions
        .iter()
        .flat_map(|(net, regions)| {
            regions
                .iter()
                .map(move |region| (signed_area2(&region.outer_mm()).abs(), *net, region))
        })
        .collect();
    // Material nested inside a hole, including another net, is added last.
    regions.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (k, (_, net, region)) in regions.iter().enumerate() {
        let net = *net;
        w.object(&[("N", board.net(net))]);
        w.polarity(true);
        polygon_region(&mut w, Some("Conductor"), &region.outer_mm())?;
        if !region.holes.is_empty() {
            w.polarity(false);
            for hole in region.holes_mm() {
                polygon_region(&mut w, None, &hole)?;
            }
            // Nets whose pours overlap (which the check never lets out) keep
            // their copper in each other's holes: what the holes just
            // cleared of a larger pour is drawn again.
            for (_, other, under) in regions.iter().take(k).filter(|r| r.1 != net) {
                let lost = layout::fill::copper_in_holes(under, region);
                if lost.is_empty() {
                    continue;
                }
                w.object(&[("N", board.net(*other))]);
                w.polarity(true);
                for piece in lost {
                    polygon_region(
                        &mut w,
                        Some("Conductor"),
                        &cut_in(piece.outer_mm(), piece.holes_mm())?,
                    )?;
                }
            }
        }
    }
    w.polarity(true);
    for bridge in board.bridges.iter().filter(|b| b.layer == layer) {
        let nets = bridge
            .nets
            .iter()
            .map(|n| board.net(Some(*n)))
            .collect::<Vec<_>>()
            .join(",");
        w.object(&[("C", board.designator(bridge.instance)), ("N", nets)]);
        let (start, segments) = outline_path(&bridge.outline, &Transform2::IDENTITY);
        w.region(Some("EtchedComponent"), start, &segments)?;
    }
    for track in project.tracks.iter().filter(|t| t.layer == layer) {
        let d = w.aperture(Aperture::circle(track.width_mm())?, Some("Conductor"));
        w.object(&[("N", board.net(Some(track.net)))]);
        w.stroke(d, track.start_mm(), &[Seg::Line(track.end_mm())])?;
    }
    let stack = project.stackup.layers();
    for via in project.vias.iter().filter(|v| v.on(layer, &stack)) {
        let d = w.aperture(Aperture::circle(via.diameter_mm())?, Some("ViaPad"));
        w.object(&[("N", board.net(Some(via.net)))]);
        w.flash(d, via.position_mm())?;
    }
    // Every land of the board's physical inventory on this layer: the
    // washers of plated mounting holes, then the pads with copper, with
    // or without a net (what the checks measure is what is plotted).
    let lands = layout::physical::lands_of(project, &board.pads);
    for land in lands.iter().filter(|l| l.on(layer)) {
        if let (LandOwner::Washer { .. }, Shape::Circle { center, radius }) =
            (land.owner, &land.outline)
        {
            let d = w.aperture(Aperture::circle(2.0 * radius)?, Some("WasherPad"));
            w.object(&[]);
            w.flash(d, *center)?;
        }
    }
    let placed: BTreeMap<(Id, crate::ids::PadId), &PlacedPad> = board
        .pads
        .iter()
        .map(|p| ((p.instance, p.pad.id), p))
        .collect();
    for copper in lands.iter().filter(|l| l.on(layer)) {
        let LandOwner::Pad { instance, pad } = copper.owner else {
            continue;
        };
        let Some(pad) = placed.get(&(instance, pad)) else {
            continue;
        };
        let Some(shape) = pad.pad.shape.grown(0.0, CHECK_CHORD_MM) else {
            continue;
        };
        w.object(&board.pad_attributes(pad));
        let exact = match &pad.pad.shape {
            PadShape::Custom { outline } => Some(outline),
            _ => None,
        };
        land(
            &mut w,
            &shape,
            exact,
            &pad.pad_transform(),
            Some(pad_function(pad)),
        )?;
    }
    w.object(&[]);
    w.finish()
}

fn mask(board: &Board<'_>, side: Layer, attributes: &[(&str, String)]) -> Result<Vec<u8>> {
    let project = board.project;
    let mut w = Writer::new(attributes);
    let e = board.mask_expansion;
    let stack = project.stackup.layers();
    for via in project
        .vias
        .iter()
        .filter(|v| !v.is_tented_on(side) && v.on(CopperLayer::from(side), &stack))
    {
        let d = w.aperture(Aperture::circle(via.mask_opening(e))?, None);
        w.flash(d, via.position_mm())?;
    }
    for hole in project.board().holes.iter() {
        let size = if hole.plated {
            hole.pad_diameter_mm().unwrap_or_else(|| hole.drill_mm())
        } else {
            hole.drill_mm()
        };
        let d = w.aperture(Aperture::circle(size + 2.0 * e)?, None);
        w.flash(d, hole.at_mm())?;
    }
    for pad in &board.pads {
        let on = match pad.pad.kind {
            PadKind::PlatedThrough | PadKind::NonPlatedHole => true,
            _ => pad.layer == side,
        };
        if !on {
            continue;
        }
        let Some(by) = pad.mask_expansion(e) else {
            continue;
        };
        let exact = match &pad.pad.shape {
            PadShape::Custom { outline } if by == 0.0 => Some(outline),
            _ => None,
        };
        for piece in pad.pad.shape.offset_pieces(by, CHECK_CHORD_MM) {
            opening(&mut w, &piece, exact, &pad.pad_transform())?;
        }
    }
    w.finish()
}

/// One piece of a mask or paste opening, placed by `t`.
fn opening(
    w: &mut Writer,
    piece: &OffsetPiece,
    exact: Option<&Outline>,
    t: &Transform2,
) -> Result<()> {
    if piece.holes.is_empty() {
        return land(w, &piece.outer, exact, t, None);
    }
    let outer = piece.outer.transformed(t).flatten(CHECK_CHORD_MM);
    let holes: Vec<Vec<Point>> = piece
        .holes
        .iter()
        .map(|h| h.iter().map(|p| t.apply(*p)).collect())
        .collect();
    polygon_region(w, None, &cut_in(outer, holes)?)
}

/// One contour round `outer` and, along cut-ins, round each of `holes`: the
/// Gerber region of a shape with holes. Each cut-in is one horizontal
/// segment drawn there and back, from a hole's leftmost point to the
/// contour to its left, as the Gerber specification asks of cut-ins.
/// Unlike clear polarity, it erases nothing drawn before.
fn cut_in(mut outer: Vec<Point>, mut holes: Vec<Vec<Point>>) -> Result<Vec<Point>> {
    if signed_area2(&outer) < 0.0 {
        outer.reverse();
    }
    let leftmost = |h: &[Point]| {
        (0..h.len()).min_by(|a, b| {
            h[*a][0]
                .total_cmp(&h[*b][0])
                .then(h[*a][1].total_cmp(&h[*b][1]))
        })
    };
    for hole in &mut holes {
        if signed_area2(hole) > 0.0 {
            hole.reverse();
        }
        if let Some(k) = leftmost(hole) {
            hole.rotate_left(k);
        }
    }
    // Leftmost first: whatever lies left of a hole is in the contour.
    holes.retain(|h| h.len() >= 3);
    holes.sort_by(|a, b| {
        a[0][0]
            .total_cmp(&b[0][0])
            .then(a[0][1].total_cmp(&b[0][1]))
    });
    for hole in holes {
        let from = hole[0];
        let n = outer.len();
        let hit = (0..n)
            .filter_map(|i| {
                let (a, b) = (outer[i], outer[(i + 1) % n]);
                if (a[1] > from[1]) == (b[1] > from[1]) {
                    return None;
                }
                let x = a[0] + (from[1] - a[1]) / (b[1] - a[1]) * (b[0] - a[0]);
                (x <= from[0]).then_some((x, i))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0));
        let Some((x, i)) = hit else {
            return Err(Error::Invalid(
                "fabrication.region: a hole of a shape lies outside it".into(),
            ));
        };
        let mut around = vec![[x, from[1]]];
        around.extend(&hole);
        around.extend([from, [x, from[1]]]);
        outer.splice(i + 1..i + 1, around);
    }
    Ok(outer)
}

fn paste(board: &Board<'_>, side: Layer, attributes: &[(&str, String)]) -> Result<Option<Vec<u8>>> {
    let mut w = Writer::new(attributes);
    let mut any = false;
    for pad in board.pads.iter().filter(|p| {
        p.layer == side
            && crate::instances::ties::prints_paste(board.project, p.instance, p.terminal)
    }) {
        let t = pad.pad_transform();
        let shrink = |by: f64| pad.pad.shape.offset_pieces(-by, CHECK_CHORD_MM);
        let pieces: Vec<OffsetPiece> = match &pad.pad.paste {
            PasteRule::Inherit => match pad.pad.kind {
                PadKind::Smd | PadKind::ExposedThermal | PadKind::Mechanical
                    if pad.pad.hole.is_none() =>
                {
                    shrink(board.paste_reduction)
                }
                _ => Vec::new(),
            },
            PasteRule::None => Vec::new(),
            PasteRule::Reduction(r) => shrink(r.to_mm_f64()),
            PasteRule::Windows(windows) => windows
                .iter()
                .map(|w| OffsetPiece {
                    outer: w.shape.to_mm(),
                    holes: Vec::new(),
                })
                .collect(),
        };
        for piece in &pieces {
            let exact = match (&pad.pad.shape, &pad.pad.paste) {
                (PadShape::Custom { outline }, PasteRule::Reduction(r)) if r.get() == 0 => {
                    Some(outline)
                }
                (PadShape::Custom { outline }, PasteRule::Inherit)
                    if board.paste_reduction == 0.0 =>
                {
                    Some(outline)
                }
                _ => None,
            };
            opening(&mut w, piece, exact, &t)?;
            any = true;
        }
    }
    if !any {
        return Ok(None);
    }
    w.finish().map(Some)
}

fn legend(
    board: &Board<'_>,
    side: Layer,
    attributes: &[(&str, String)],
) -> Result<Option<Vec<u8>>> {
    let mut w = Writer::new(attributes);
    let mut any = false;
    let silk = board.project.rules.effective().silkscreen;
    for graphic in layout::placed_graphics(board.project) {
        if graphic.layer != BoardDrawing::Silkscreen(side) {
            continue;
        }
        match graphic.instance() {
            Some(instance) => w.object(&[("C", board.designator(instance))]),
            None => w.object(&[]),
        }
        match &graphic.item {
            PlacedItem::Shape {
                shape,
                width,
                filled,
            } => {
                for (start, segs, closed) in shape_paths(shape) {
                    if *filled && closed {
                        w.region(None, start, &segs)?;
                        any = true;
                    }
                    if *width > 0.0 {
                        let d = w.aperture(Aperture::circle(*width)?, None);
                        w.stroke(d, start, &segs)?;
                        any = true;
                    }
                }
            }
            PlacedItem::Text(text) => {
                let strokes = layout::legend::text_strokes(text, &silk);
                if strokes.strokes.is_empty() {
                    continue;
                }
                let d = w.aperture(Aperture::circle(strokes.width)?, None);
                for stroke in &strokes.strokes {
                    let Some((first, rest)) = stroke.split_first() else {
                        continue;
                    };
                    if rest.is_empty() {
                        w.flash(d, *first)?;
                    } else {
                        let segs: Vec<Seg> = rest.iter().map(|p| Seg::Line(*p)).collect();
                        w.stroke(d, *first, &segs)?;
                    }
                    any = true;
                }
            }
        }
    }
    w.object(&[]);
    if !any {
        return Ok(None);
    }
    w.finish().map(Some)
}

fn profile(project: &Project, attributes: &[(&str, String)]) -> Result<Vec<u8>> {
    let board = project.board();
    let mut w = Writer::new(attributes);
    let d = w.aperture(Aperture::circle(PROFILE_PEN_MM)?, Some("Profile"));
    let (start, segs) = outline_path(&board.outer, &Transform2::default());
    w.stroke(d, start, &segs)?;
    for cutout in &board.cutouts {
        // The plated drill file routes a plated slot; one it cannot route
        // is never milled here, unplated (`super::representable`).
        if matches!(cutout.kind, CutoutKind::Slot { plated: true }) {
            super::representable(project)?;
            continue;
        }
        let (start, segs) = outline_path(&cutout.outline, &Transform2::default());
        w.stroke(d, start, &segs)?;
    }
    w.finish()
}

/// An exact outline (lines and arcs) through `t` as a path; a reflection
/// reverses every arc.
pub fn outline_path(outline: &Outline, t: &Transform2) -> (Point, Vec<Seg>) {
    let start_nm = outline.start;
    let start = t.apply(start_nm.to_mm_f64());
    let mut from_nm = start_nm;
    let mut segs = Vec::with_capacity(outline.segments.len());
    for s in &outline.segments {
        let to_nm = s.to();
        let to = t.apply(to_nm.to_mm_f64());
        match *s {
            Segment::Arc(arc_nm) => {
                let full = from_nm == to_nm;
                if full || arc_nm.to_bulge(from_nm).abs() > 1e-12 {
                    let center = t.apply(arc_nm.centre.to_mm_f64());
                    let ccw = matches!(
                        arc_nm.direction,
                        crate::units::ArcDirection::CounterClockwise
                    ) ^ t.mirror;
                    segs.push(Seg::Arc {
                        to,
                        center,
                        ccw,
                        full,
                    });
                } else {
                    segs.push(Seg::Line(to));
                }
            }
            Segment::Line { .. } => segs.push(Seg::Line(to)),
        }
        from_nm = to_nm;
    }
    (start, segs)
}

/// A flattened ring as a closed region.
fn polygon_region(w: &mut Writer, function: Option<&str>, ring: &[Point]) -> Result<()> {
    let Some((first, rest)) = ring.split_first() else {
        return Ok(());
    };
    if rest.len() < 2 {
        return Ok(());
    }
    let mut segs: Vec<Seg> = rest.iter().map(|p| Seg::Line(*p)).collect();
    segs.push(Seg::Line(*first));
    w.region(function, *first, &segs)
}

/// The closed or open paths a drawn shape strokes, with exact arcs:
/// `(start, segments, closed)`.
pub fn shape_paths(shape: &Shape) -> Vec<(Point, Vec<Seg>, bool)> {
    let arc_end = |center: Point, radius: f64, deg: f64| {
        let (c, s) = crate::geometry::cos_sin(deg);
        [center[0] + radius * c, center[1] + radius * s]
    };
    let from_primitives = |prims: &[Shape], closed: bool| -> Vec<(Point, Vec<Seg>, bool)> {
        let mut start = None;
        let mut segs = Vec::new();
        for p in prims {
            match *p {
                Shape::Line { a, b } => {
                    start.get_or_insert(a);
                    segs.push(Seg::Line(b));
                }
                Shape::Arc {
                    center,
                    radius,
                    start_deg,
                    sweep_deg,
                } => {
                    let full = sweep_deg.abs() >= 360.0 - 1e-9;
                    let s = arc_end(center, radius, start_deg);
                    start.get_or_insert(s);
                    segs.push(Seg::Arc {
                        to: if full {
                            s
                        } else {
                            arc_end(center, radius, start_deg + sweep_deg)
                        },
                        center,
                        ccw: sweep_deg > 0.0,
                        full,
                    });
                }
                _ => {}
            }
        }
        start.map(|s| vec![(s, segs, closed)]).unwrap_or_default()
    };
    let corners = |points: &[Point], radii: &[f64], closed: bool| {
        if radii.iter().any(|r| *r > 0.0) {
            return from_primitives(&rounded_path(points, radii, closed), closed);
        }
        let Some((first, rest)) = points.split_first() else {
            return Vec::new();
        };
        let mut segs: Vec<Seg> = rest.iter().map(|p| Seg::Line(*p)).collect();
        if closed {
            segs.push(Seg::Line(*first));
        }
        vec![(*first, segs, closed)]
    };
    match shape {
        Shape::Line { a, b } => vec![(*a, vec![Seg::Line(*b)], false)],
        Shape::Polyline { points, radii } => corners(points, radii, false),
        Shape::Polygon { points, radii } => corners(points, radii, true),
        Shape::Rect { a, b, radius } => {
            let box_ = crate::geometry::Bounds::point(*a).including(*b);
            corners(&box_.corners(), &[*radius; 4], true)
        }
        Shape::Circle { center, radius } => {
            let start = [center[0] + radius, center[1]];
            vec![(
                start,
                vec![Seg::Arc {
                    to: start,
                    center: *center,
                    ccw: true,
                    full: true,
                }],
                true,
            )]
        }
        Shape::Arc {
            center,
            radius,
            start_deg,
            sweep_deg,
        } => {
            let start = arc_end(*center, *radius, *start_deg);
            let full = sweep_deg.abs() >= 360.0 - 1e-9;
            let to = if full {
                start
            } else {
                arc_end(*center, *radius, start_deg + sweep_deg)
            };
            vec![(
                start,
                vec![Seg::Arc {
                    to,
                    center: *center,
                    ccw: *sweep_deg > 0.0,
                    full,
                }],
                full,
            )]
        }
    }
}

/// Draw one land (pad-frame `shape`, centred on the pad origin) placed by
/// `t`: a standard or macro flash where the shape allows, else a region
/// (with `exact`'s arcs for an unchanged custom outline).
fn land(
    w: &mut Writer,
    shape: &Shape,
    exact: Option<&Outline>,
    t: &Transform2,
    function: Option<&str>,
) -> Result<()> {
    if let Some(outline) = exact {
        let (start, segs) = outline_path(outline, t);
        return w.region(function, start, &segs);
    }
    if let Shape::Circle { center, radius } = shape {
        let d = w.aperture(Aperture::circle(2.0 * radius)?, function);
        return w.flash(d, t.apply(*center));
    }
    if let Shape::Polygon { points, radii } = shape
        && let Some(size) = box_size(points)
    {
        let mut corners = [0.0; 4];
        for (corner, value) in corners.iter_mut().zip(radii) {
            *corner = *value;
        }
        // The flash macro uses a single fillet radius. Other windows use
        // the polygon's fitted tangent arcs, including after a side flip.
        let radius = corners.iter().copied().fold(0.0, f64::max);
        if radius <= size[0].min(size[1]) / 2.0 && corners.iter().all(|r| *r == 0.0 || *r == radius)
        {
            let aperture = box_aperture(size, corners, t.rotation_deg, t.mirror)?;
            let d = w.aperture(aperture, function);
            return w.flash(d, t.translate);
        }
    }
    for (start, segs, _) in shape_paths(&shape.transformed(t)) {
        w.region(function, start, &segs)?;
    }
    Ok(())
}

/// The full size of a box centred on the origin with corners
/// counter-clockwise from the lower left (`[-x,-y], [x,-y], [x,y], [-x,y]`).
fn box_size(points: &[Point]) -> Option<Point> {
    let [a, b, c, d] = points else {
        return None;
    };
    let (x, y) = (c[0], c[1]);
    let close = |p: &Point, q: [f64; 2]| (p[0] - q[0]).abs() < 1e-9 && (p[1] - q[1]).abs() < 1e-9;
    (x > 0.0 && y > 0.0 && close(a, [-x, -y]) && close(b, [x, -y]) && close(d, [-x, y]))
        .then_some([2.0 * x, 2.0 * y])
}

/// A box `size` with corner radii `r` (lower left, lower right, upper
/// right, upper left), reflected across its x axis when `mirror`, then
/// turned `rotation_deg`, as one aperture.
fn box_aperture(size: Point, r: [f64; 4], rotation_deg: f64, mirror: bool) -> Result<Aperture> {
    let r = if mirror { [r[3], r[2], r[1], r[0]] } else { r };
    let [w, h] = size;
    let rot = rotation_deg.rem_euclid(360.0);
    let quarter = {
        let q = rot / 90.0;
        ((q - q.round()).abs() < 1e-9).then(|| (q.round() as i64).rem_euclid(4))
    };
    let tol = 1e-9;
    let half_short = w.min(h) / 2.0;
    if r.iter().all(|v| *v <= tol) {
        if let Some(q) = quarter {
            let (a, b) = if q % 2 == 1 { (h, w) } else { (w, h) };
            return Ok(Aperture::Rect(units(a)?, units(b)?));
        }
        return Ok(Aperture::Macro(macro_body(&[vec![
            21.0, 1.0, w, h, 0.0, 0.0, rot,
        ]])));
    }
    if r.iter().all(|v| (*v - half_short).abs() <= tol) {
        if (w - h).abs() <= tol {
            return Aperture::circle(w);
        }
        if let Some(q) = quarter {
            let (a, b) = if q % 2 == 1 { (h, w) } else { (w, h) };
            return Ok(Aperture::Obround(units(a)?, units(b)?));
        }
        let (long, short, turn) = if w >= h {
            (w, h, rot)
        } else {
            (h, w, rot + 90.0)
        };
        let turn = turn.rem_euclid(360.0);
        let c = (long - short) / 2.0;
        return Ok(Aperture::Macro(macro_body(&[
            vec![21.0, 1.0, long - short, short, 0.0, 0.0, turn],
            vec![1.0, 1.0, short, c, 0.0, turn],
            vec![1.0, 1.0, short, -c, 0.0, turn],
        ])));
    }
    // A rounded rectangle whose rounded corners share one radius: two
    // crossing bands, a circle at each rounded corner and a square at each
    // sharp one.
    let radius = r.iter().copied().fold(0.0, f64::max);
    let (x, y) = (w / 2.0, h / 2.0);
    let mut prims = Vec::new();
    if h - 2.0 * radius > tol {
        prims.push(vec![21.0, 1.0, w, h - 2.0 * radius, 0.0, 0.0, rot]);
    }
    if w - 2.0 * radius > tol {
        prims.push(vec![21.0, 1.0, w - 2.0 * radius, h, 0.0, 0.0, rot]);
    }
    let corners = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]];
    for (k, [sx, sy]) in corners.iter().enumerate() {
        if r[k] > tol {
            prims.push(vec![
                1.0,
                1.0,
                2.0 * radius,
                sx * (x - radius),
                sy * (y - radius),
                rot,
            ]);
        } else {
            prims.push(vec![
                21.0,
                1.0,
                radius,
                radius,
                sx * (x - radius / 2.0),
                sy * (y - radius / 2.0),
                rot,
            ]);
        }
    }
    Ok(Aperture::Macro(macro_body(&prims)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_become_standard_apertures_at_quarter_turns_and_macros_otherwise() -> Result<()> {
        let mm = |v: f64| units(v);
        assert_eq!(
            box_aperture([2.0, 1.0], [0.0; 4], 90.0, false)?,
            Aperture::Rect(mm(1.0)?, mm(2.0)?)
        );
        assert_eq!(
            box_aperture([2.0, 1.0], [0.5; 4], 180.0, true)?,
            Aperture::Obround(mm(2.0)?, mm(1.0)?)
        );
        assert_eq!(
            box_aperture([1.0, 1.0], [0.5; 4], 33.0, false)?,
            Aperture::Circle(mm(1.0)?)
        );
        assert_eq!(
            box_aperture([2.0, 1.0], [0.0; 4], 30.0, false)?,
            Aperture::Macro("21,1,2,1,0,0,30*\n".into())
        );
        // A rotated obround: the long axis turns with it.
        assert_eq!(
            box_aperture([1.0, 3.0], [0.5; 4], 10.0, false)?,
            Aperture::Macro("21,1,2,1,0,0,100*\n1,1,1,1,0,100*\n1,1,1,-1,0,100*\n".into())
        );
        // A D-shape (left corners rounded), reflected: still the left
        // corners, but upper and lower swap.
        let Aperture::Macro(body) = box_aperture([2.0, 1.0], [0.25, 0.0, 0.0, 0.25], 0.0, false)?
        else {
            return Err(crate::Error::Invalid("not a macro".into()));
        };
        assert_eq!(
            body,
            "21,1,2,0.5,0,0,0*\n21,1,1.5,1,0,0,0*\n1,1,0.5,-0.75,-0.25,0*\n21,1,0.25,0.25,0.875,-0.375,0*\n21,1,0.25,0.25,0.875,0.375,0*\n1,1,0.5,-0.75,0.25,0*\n"
        );
        Ok(())
    }
}
