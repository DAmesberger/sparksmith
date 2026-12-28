//! Pure, deterministic ODB++ v8.1 generator reading directly from the
//! resolved production project ([`ProductionSnapshot`]).
//!
//! Written independently from the public ODB++ v8.1 format specification
//! (`UNITS=MM`, 6-decimal nanometre coordinates). Every copper, mask, paste,
//! silkscreen, profile, drill, component and EDA net feature is derived from
//! the exact same design inventory as the Gerber X2 and Excellon writers so
//! both outputs share one single source of truth.
//!
//! When `Project::production.panel` is set, the generated archive emits both
//! the unit `pcb` step and a `panel` step whose `stephdr` contains native
//! ODB++ `STEP-REPEAT` references to `pcb`, together with panel profile,
//! rail fiducials, tooling / mouse-bite NPTH drills and V-score lines.
use super::artwork;
use super::assembly::{self, PlacementConvention};
use super::drill::{self, DrillHole, DrillSpanPair, DrillTable, HoleFeature};
use super::gerber::Seg;
use super::job;
use super::panel::{self, ResolvedPanel};
use super::snapshot::Identity;
use super::{FabFile, FabricationOptions, FileGroup};
use crate::completeness;
use crate::diagnostics::{Error, Result};
use crate::geometry::{Point, Shape, Transform2};
use crate::ids::Id;
use crate::layout::physical::LandOwner;
use crate::layout::{self, BoardDrawing, PlacedItem, PlacedPad};
use crate::library::{CHECK_CHORD_MM, OffsetPiece, Outline, PadKind, PadShape, PasteRule};
use crate::model::board::CutoutKind;
use crate::model::fill::FilledRegion;
use crate::model::panel::PanelLayout;
use crate::model::{CopperLayer, Layer, Project};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

/// ODB++ v8.1 reserved unconnected-net sentinel emitted at EDA net index `0`
/// so unconnected component pads (`TOP ... 0 0 ...`) never alias real nets.
pub const UNCONNECTED_NET_NAME: &str = "$NONE$";

/// ODB++ v8.1 fixed system `.drill` OPTION attribute indices (`plated;non_plated;via`).
pub(crate) const ODB_DRILL_OPTION_PLATED: u32 = 0;
pub(crate) const ODB_DRILL_OPTION_NON_PLATED: u32 = 1;
pub(crate) const ODB_DRILL_OPTION_VIA: u32 = 2;

/// A complete, deterministic ODB++ v8.1 directory tree (`archive path -> bytes`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OdbTree {
    pub root: String,
    pub files: BTreeMap<String, Vec<u8>>,
}

impl OdbTree {
    /// Pack this tree into a deterministic `.tgz` (`.tar.gz`) archive.
    pub fn to_tgz(&self) -> Result<Vec<u8>> {
        pack_tgz(&self.files)
    }
}

/// Pack a deterministic ODB++ `.tgz` archive from sorted `(path, bytes)` entries.
pub fn pack_tgz(files: &BTreeMap<String, Vec<u8>>) -> Result<Vec<u8>> {
    sparksmith_fabcheck::odb::pack_tgz(files)
        .map_err(|e| Error::Invalid(format!("fabrication.odb: {e}")))
}

/// Unpack a `.tgz` archive into sorted `(path, bytes)` entries.
pub fn unpack_tgz(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    sparksmith_fabcheck::odb::unpack_tgz(bytes)
        .map_err(|e| Error::Invalid(format!("fabrication.odb: {e}")))
}

/// Canonical ODB++ copper layer name matching stackup order.
pub fn copper_layer_name(project: &Project, layer: CopperLayer) -> String {
    let n = project.stackup.index(layer).map_or(1, |i| i + 1);
    copper_layer_name_at(n, layer)
}

fn copper_layer_name_at(one_based_index: usize, layer: CopperLayer) -> String {
    match layer {
        CopperLayer::Top => format!("l{one_based_index}_top"),
        CopperLayer::Bottom => format!("l{one_based_index}_bottom"),
        CopperLayer::Inner(k) => format!("l{one_based_index}_inner{k}"),
    }
}

/// Build the `{stem}-odb.tgz` [`FabFile`] for `project`.
pub fn archive_file(
    project: &Project,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<FabFile> {
    let tree = build_tree(project, identity, options, stem)?;
    let bytes = tree.to_tgz()?;
    Ok(FabFile {
        name: format!("{stem}-odb.tgz"),
        group: FileGroup::Odb,
        description: "ODB++ v8.1 manufacturing archive".into(),
        bytes,
    })
}

/// Build the complete ODB++ v8.1 file tree for `project`.
pub fn build_tree(
    project: &Project,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<OdbTree> {
    super::representable(project)?;
    let root = stem.to_owned();
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut put = |rel: &str, content: String| {
        files.insert(format!("{root}/{rel}"), content.into_bytes());
    };

    let board = OdbBoard::of(project);
    let unit_holes = drill::holes(project);
    let unit_drill_table = drill::table(&unit_holes);
    let panel_resolved = project
        .production
        .panel
        .as_ref()
        .map(|spec| ResolvedPanel::resolve(project, spec))
        .transpose()?;

    // 1. misc/info & misc/attrlist
    put("misc/info", render_info(identity, options));
    put("misc/attrlist", render_misc_attrlist(project, identity));

    // 2. Unit step (`steps/pcb`) layers & matrix descriptors
    let mut matrix_layers: Vec<MatrixLayerSpec> = Vec::new();
    let copper_layers = project.stackup.layers();
    let first_copper = copper_layers
        .first()
        .map(|l| copper_layer_name(project, *l))
        .unwrap_or_else(|| "l1_top".into());
    let last_copper = copper_layers
        .last()
        .map(|l| copper_layer_name(project, *l))
        .unwrap_or_else(|| "l2_bottom".into());

    // Top silkscreen
    let sst = if project.stackup.silkscreen_top {
        render_legend_layer(&board, Layer::Top)?
    } else {
        None
    };
    if let Some(layer_text) = sst {
        matrix_layers.push(MatrixLayerSpec::board("SILK_SCREEN", "sst", "POSITIVE"));
        put("steps/pcb/layers/sst/features", layer_text);
        put(
            "steps/pcb/layers/sst/attrlist",
            layer_attrlist("Legend,Top"),
        );
    }

    // Top paste
    if let Some(layer_text) = render_paste_layer(&board, Layer::Top)? {
        matrix_layers.push(MatrixLayerSpec::board("SOLDER_PASTE", "spt", "POSITIVE"));
        put("steps/pcb/layers/spt/features", layer_text);
        put("steps/pcb/layers/spt/attrlist", layer_attrlist("Paste,Top"));
    }

    // Top mask
    if project.stackup.mask_top {
        matrix_layers.push(MatrixLayerSpec::board("SOLDER_MASK", "smt", "POSITIVE"));
        put(
            "steps/pcb/layers/smt/features",
            render_mask_layer(&board, Layer::Top)?,
        );
        put(
            "steps/pcb/layers/smt/attrlist",
            layer_attrlist("Soldermask,Top"),
        );
    }

    // Copper layers (top to bottom) + feature indices for EDA data
    let mut eda_layer_names = Vec::new();
    let mut net_feature_refs: BTreeMap<Id, Vec<(usize, usize)>> = BTreeMap::new();
    for (layer_idx, layer) in copper_layers.iter().enumerate() {
        let name = copper_layer_name(project, *layer);
        eda_layer_names.push(name.clone());
        let ltype = match layer {
            CopperLayer::Top | CopperLayer::Bottom => "SIGNAL",
            CopperLayer::Inner(_) => "SIGNAL",
        };
        matrix_layers.push(MatrixLayerSpec::board(ltype, &name, "POSITIVE"));
        let (feat_text, net_fids) = render_copper_layer(&board, *layer)?;
        for (net_id, fid) in net_fids {
            net_feature_refs
                .entry(net_id)
                .or_default()
                .push((layer_idx, fid));
        }
        put(&format!("steps/pcb/layers/{name}/features"), feat_text);
        put(
            &format!("steps/pcb/layers/{name}/attrlist"),
            layer_attrlist(&artwork::copper_function(project, *layer)),
        );
    }

    // Bottom mask
    if project.stackup.mask_bottom {
        matrix_layers.push(MatrixLayerSpec::board("SOLDER_MASK", "smb", "POSITIVE"));
        put(
            "steps/pcb/layers/smb/features",
            render_mask_layer(&board, Layer::Bottom)?,
        );
        put(
            "steps/pcb/layers/smb/attrlist",
            layer_attrlist("Soldermask,Bot"),
        );
    }

    // Bottom paste
    if let Some(layer_text) = render_paste_layer(&board, Layer::Bottom)? {
        matrix_layers.push(MatrixLayerSpec::board("SOLDER_PASTE", "spb", "POSITIVE"));
        put("steps/pcb/layers/spb/features", layer_text);
        put("steps/pcb/layers/spb/attrlist", layer_attrlist("Paste,Bot"));
    }

    // Bottom silkscreen
    if project.stackup.silkscreen_bottom
        && let Some(layer_text) = render_legend_layer(&board, Layer::Bottom)?
    {
        matrix_layers.push(MatrixLayerSpec::board("SILK_SCREEN", "ssb", "POSITIVE"));
        put("steps/pcb/layers/ssb/features", layer_text);
        put(
            "steps/pcb/layers/ssb/attrlist",
            layer_attrlist("Legend,Bot"),
        );
    }

    // Plated drills (through-hole + optional per-span blind/buried/microvia layers)
    if !drill::has_non_through_vias(project) {
        let has_pth = unit_holes.iter().any(|h| h.plated);
        if has_pth {
            matrix_layers.push(MatrixLayerSpec::drill(
                "drill_pth",
                &first_copper,
                &last_copper,
            ));
            put(
                "steps/pcb/layers/drill_pth/features",
                render_drill_layer(project, &unit_holes, true)?,
            );
            put(
                "steps/pcb/layers/drill_pth/tools",
                render_drill_tools(project, &unit_drill_table, true),
            );
            put(
                "steps/pcb/layers/drill_pth/attrlist",
                layer_attrlist("Plated,PTH"),
            );
        }
    } else {
        let layer_count = copper_layers.len();
        let spanned = drill::span_holes(project);
        let mut pth_holes = Vec::new();
        let mut by_pair: BTreeMap<DrillSpanPair, Vec<DrillHole>> = BTreeMap::new();
        for item in spanned {
            if !item.hole.plated {
                continue;
            }
            let pair = DrillSpanPair::of(item.span, &copper_layers).unwrap_or(DrillSpanPair {
                lo: 0,
                hi: layer_count.saturating_sub(1),
                microvia: false,
            });
            if pair.is_through(layer_count) {
                pth_holes.push(item.hole);
            } else {
                by_pair.entry(pair).or_default().push(item.hole);
            }
        }
        if !pth_holes.is_empty() {
            let pth_table = drill::table(&pth_holes);
            matrix_layers.push(MatrixLayerSpec::drill(
                "drill_pth",
                &first_copper,
                &last_copper,
            ));
            put(
                "steps/pcb/layers/drill_pth/features",
                render_drill_layer(project, &pth_holes, true)?,
            );
            put(
                "steps/pcb/layers/drill_pth/tools",
                render_drill_tools(project, &pth_table, true),
            );
            put(
                "steps/pcb/layers/drill_pth/attrlist",
                layer_attrlist("Plated,PTH"),
            );
        }
        for (pair, pair_holes) in by_pair {
            let lyr_name = pair.odb_layer_name(layer_count);
            let start_name = copper_layer_name(project, copper_layers[pair.lo]);
            let end_name = copper_layer_name(project, copper_layers[pair.hi]);
            let pair_table = drill::table(&pair_holes);
            matrix_layers.push(MatrixLayerSpec::drill(&lyr_name, &start_name, &end_name));
            put(
                &format!("steps/pcb/layers/{lyr_name}/features"),
                render_drill_layer(project, &pair_holes, true)?,
            );
            put(
                &format!("steps/pcb/layers/{lyr_name}/tools"),
                render_drill_tools_for_pair(project, &pair_table, true, pair.microvia),
            );
            put(
                &format!("steps/pcb/layers/{lyr_name}/attrlist"),
                layer_attrlist(pair.odb_attr(layer_count)),
            );
        }
    }

    // Non-plated drills (unit or panel tooling/mouse-bite)
    let panel_has_npth = panel_resolved
        .as_ref()
        .is_some_and(|p| !p.tooling_holes.is_empty() || !p.mouse_bite_holes.is_empty());
    let unit_has_npth = unit_holes.iter().any(|h| !h.plated);
    if unit_has_npth || panel_has_npth {
        matrix_layers.push(MatrixLayerSpec::drill(
            "drill_npth",
            &first_copper,
            &last_copper,
        ));
        if unit_has_npth {
            put(
                "steps/pcb/layers/drill_npth/features",
                render_drill_layer(project, &unit_holes, false)?,
            );
            put(
                "steps/pcb/layers/drill_npth/tools",
                render_drill_tools(project, &unit_drill_table, false),
            );
        } else {
            put("steps/pcb/layers/drill_npth/features", "UNITS=MM\n".into());
        }
        put(
            "steps/pcb/layers/drill_npth/attrlist",
            layer_attrlist("NonPlated,NPTH"),
        );
    }

    // V-score layer (panel only when V-scores exist)
    let has_vscore = panel_resolved
        .as_ref()
        .is_some_and(|p| !p.vscores.is_empty());
    if has_vscore {
        matrix_layers.push(MatrixLayerSpec::board("ROUT", "vscore", "POSITIVE"));
        put("steps/pcb/layers/vscore/features", "UNITS=MM\n".into());
        put("steps/pcb/layers/vscore/attrlist", layer_attrlist("VScore"));
    }

    // Components (top & bottom) + EDA data
    let comp_data =
        render_components_and_eda(project, &board, &eda_layer_names, &net_feature_refs)?;
    if !comp_data.top_components.is_empty() {
        matrix_layers.push(MatrixLayerSpec::board(
            "COMPONENT",
            "comp_+_top",
            "POSITIVE",
        ));
        put(
            "steps/pcb/layers/comp_+_top/components",
            comp_data.top_components,
        );
    }
    if !comp_data.bot_components.is_empty() {
        matrix_layers.push(MatrixLayerSpec::board(
            "COMPONENT",
            "comp_+_bot",
            "POSITIVE",
        ));
        put(
            "steps/pcb/layers/comp_+_bot/components",
            comp_data.bot_components,
        );
    }

    put("steps/pcb/stephdr", render_unit_stephdr());
    put("steps/pcb/profile", render_unit_profile(project)?);
    put("steps/pcb/eda/data", comp_data.eda_data);

    // 3. Optional panel step (`steps/panel`) with native Step-and-Repeat!
    let mut step_names = vec!["pcb"];
    if let (Some(spec), Some(resolved)) = (&project.production.panel, &panel_resolved) {
        step_names.push("panel");
        put("steps/panel/stephdr", render_panel_stephdr(spec, resolved));
        put("steps/panel/profile", render_panel_profile(resolved));

        // Panel NPTH drills (tooling holes + mouse-bite perforations)
        if panel_has_npth {
            let mut panel_npth = Vec::new();
            panel_npth.extend(resolved.tooling_holes.iter().cloned());
            panel_npth.extend(resolved.mouse_bite_holes.iter().cloned());
            let tbl = drill::table(&panel_npth);
            put(
                "steps/panel/layers/drill_npth/features",
                render_drill_layer(project, &panel_npth, false)?,
            );
            put(
                "steps/panel/layers/drill_npth/tools",
                render_drill_tools(project, &tbl, false),
            );
            put(
                "steps/panel/layers/drill_npth/attrlist",
                layer_attrlist("NonPlated,NPTH,Panel"),
            );
        }

        // Panel V-score lines
        if has_vscore {
            put(
                "steps/panel/layers/vscore/features",
                render_vscore_layer(resolved),
            );
            put(
                "steps/panel/layers/vscore/attrlist",
                layer_attrlist("VScore"),
            );
        }

        // Panel rail fiducials on outer copper and solder mask layers
        let top_fids: Vec<_> = resolved
            .fiducials
            .iter()
            .filter(|f| f.side == Layer::Top)
            .copied()
            .collect();
        let bot_fids: Vec<_> = resolved
            .fiducials
            .iter()
            .filter(|f| f.side == Layer::Bottom)
            .copied()
            .collect();
        if !top_fids.is_empty() {
            put(
                &format!("steps/panel/layers/{first_copper}/features"),
                render_fiducial_copper(&top_fids),
            );
            if project.stackup.mask_top {
                put(
                    "steps/panel/layers/smt/features",
                    render_fiducial_mask(&top_fids),
                );
            }
        }
        if !bot_fids.is_empty() {
            put(
                &format!("steps/panel/layers/{last_copper}/features"),
                render_fiducial_copper(&bot_fids),
            );
            if project.stackup.mask_bottom {
                put(
                    "steps/panel/layers/smb/features",
                    render_fiducial_mask(&bot_fids),
                );
            }
        }
    }

    // 4. matrix/matrix
    put("matrix/matrix", render_matrix(&step_names, &matrix_layers));

    Ok(OdbTree { root, files })
}

/// Build the `{stem}-odb.tgz` [`FabFile`] for a heterogeneous / mixed-board
/// panel with one ODB++ step per distinct board (`steps/pcb_<id>/`) and a
/// `steps/panel/` step referencing each board via native `STEP-REPEAT`.
pub fn mixed_panel_archive_file(
    stackup: &super::mixed_panel::ResolvedMixedPanelStackup,
    boards: &BTreeMap<String, &Project>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<FabFile> {
    let tree = build_mixed_panel_tree(stackup, boards, resolved, identity, options, stem)?;
    let bytes = tree.to_tgz()?;
    Ok(FabFile {
        name: format!("{stem}-odb.tgz"),
        group: FileGroup::Odb,
        description: "Mixed-board panel ODB++ v8.1 multi-step manufacturing archive".into(),
        bytes,
    })
}

/// Build the complete deterministic multi-step ODB++ v8.1 directory tree for
/// a heterogeneous / mixed-board panel.
pub fn build_mixed_panel_tree(
    stackup: &super::mixed_panel::ResolvedMixedPanelStackup,
    boards: &BTreeMap<String, &Project>,
    resolved: &super::mixed_panel::ResolvedMixedPanel,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
) -> Result<OdbTree> {
    let root = stem.to_owned();
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut put = |rel: &str, content: String| {
        files.insert(format!("{root}/{rel}"), content.into_bytes());
    };

    put("misc/info", render_info(identity, options));
    put(
        "misc/attrlist",
        render_misc_attrlist_values(stackup.thickness_mm, stackup.pad_finish, identity),
    );

    let copper_layers = &stackup.copper_layers;
    let first_copper = copper_layers
        .first()
        .map(|l| copper_layer_name_at(1, *l))
        .unwrap_or_else(|| "l1_top".into());
    let last_copper = copper_layers
        .last()
        .map(|l| copper_layer_name_at(copper_layers.len(), *l))
        .unwrap_or_else(|| "l2_bottom".into());

    let mut matrix_layers: Vec<MatrixLayerSpec> = Vec::new();
    let mut layer_registered: BTreeSet<String> = BTreeSet::new();
    let mut ensure_layer = |spec: MatrixLayerSpec| {
        if layer_registered.insert(spec.name.clone()) {
            matrix_layers.push(spec);
        }
    };

    // Register shared stackup layers in deterministic board order.
    if stackup.silkscreen_top {
        ensure_layer(MatrixLayerSpec::board("SILK_SCREEN", "sst", "POSITIVE"));
    }
    ensure_layer(MatrixLayerSpec::board("SOLDER_PASTE", "spt", "POSITIVE"));
    if stackup.mask_top {
        ensure_layer(MatrixLayerSpec::board("SOLDER_MASK", "smt", "POSITIVE"));
    }
    for (idx, layer) in copper_layers.iter().enumerate() {
        let name = copper_layer_name_at(idx + 1, *layer);
        ensure_layer(MatrixLayerSpec::board("SIGNAL", &name, "POSITIVE"));
    }
    if stackup.mask_bottom {
        ensure_layer(MatrixLayerSpec::board("SOLDER_MASK", "smb", "POSITIVE"));
    }
    ensure_layer(MatrixLayerSpec::board("SOLDER_PASTE", "spb", "POSITIVE"));
    if stackup.silkscreen_bottom {
        ensure_layer(MatrixLayerSpec::board("SILK_SCREEN", "ssb", "POSITIVE"));
    }

    let mut any_pth = false;
    let mut any_npth = !resolved.tooling_holes.is_empty() || !resolved.mouse_bite_holes.is_empty();
    let mut span_pairs: BTreeSet<drill::DrillSpanPair> = BTreeSet::new();
    let layer_count = copper_layers.len();
    let mut any_top_comp = false;
    let mut any_bot_comp = false;
    let mut step_names: Vec<String> = Vec::new();

    // Emit one complete ODB++ step per distinct board in the panel.
    for (bid, meta) in &resolved.boards {
        let project = boards.get(bid).copied().ok_or_else(|| {
            Error::Invalid(format!(
                "fabrication.odb: missing project for mixed-panel board '{bid}'"
            ))
        })?;
        super::representable(project)?;
        let step = &meta.step_name;
        step_names.push(step.clone());
        let board = OdbBoard::of(project);

        if stackup.silkscreen_top
            && let Some(layer_text) = render_legend_layer(&board, Layer::Top)?
        {
            put(&format!("steps/{step}/layers/sst/features"), layer_text);
            put(
                &format!("steps/{step}/layers/sst/attrlist"),
                layer_attrlist("Legend,Top"),
            );
        }
        if let Some(layer_text) = render_paste_layer(&board, Layer::Top)? {
            put(&format!("steps/{step}/layers/spt/features"), layer_text);
            put(
                &format!("steps/{step}/layers/spt/attrlist"),
                layer_attrlist("Paste,Top"),
            );
        }
        if stackup.mask_top {
            put(
                &format!("steps/{step}/layers/smt/features"),
                render_mask_layer(&board, Layer::Top)?,
            );
            put(
                &format!("steps/{step}/layers/smt/attrlist"),
                layer_attrlist("Soldermask,Top"),
            );
        }

        let mut eda_layer_names = Vec::new();
        let mut net_feature_refs: BTreeMap<Id, Vec<(usize, usize)>> = BTreeMap::new();
        for (layer_idx, layer) in copper_layers.iter().enumerate() {
            let name = copper_layer_name_at(layer_idx + 1, *layer);
            eda_layer_names.push(name.clone());
            let (feat_text, net_fids) = render_copper_layer(&board, *layer)?;
            for (net_id, fid) in net_fids {
                net_feature_refs
                    .entry(net_id)
                    .or_default()
                    .push((layer_idx, fid));
            }
            put(&format!("steps/{step}/layers/{name}/features"), feat_text);
            put(
                &format!("steps/{step}/layers/{name}/attrlist"),
                layer_attrlist(&artwork::copper_function(project, *layer)),
            );
        }

        if stackup.mask_bottom {
            put(
                &format!("steps/{step}/layers/smb/features"),
                render_mask_layer(&board, Layer::Bottom)?,
            );
            put(
                &format!("steps/{step}/layers/smb/attrlist"),
                layer_attrlist("Soldermask,Bot"),
            );
        }
        if let Some(layer_text) = render_paste_layer(&board, Layer::Bottom)? {
            put(&format!("steps/{step}/layers/spb/features"), layer_text);
            put(
                &format!("steps/{step}/layers/spb/attrlist"),
                layer_attrlist("Paste,Bot"),
            );
        }
        if stackup.silkscreen_bottom
            && let Some(layer_text) = render_legend_layer(&board, Layer::Bottom)?
        {
            put(&format!("steps/{step}/layers/ssb/features"), layer_text);
            put(
                &format!("steps/{step}/layers/ssb/attrlist"),
                layer_attrlist("Legend,Bot"),
            );
        }

        let unit_spanned = drill::span_holes(project);
        let mut pth_holes = Vec::new();
        let mut npth_holes = Vec::new();
        let mut by_pair: BTreeMap<drill::DrillSpanPair, Vec<DrillHole>> = BTreeMap::new();
        for item in unit_spanned {
            if !item.hole.plated {
                npth_holes.push(item.hole);
                continue;
            }
            let pair = drill::DrillSpanPair::of(item.span, copper_layers).ok_or_else(|| {
                Error::Unsupported(
                    "fabrication.via_span: a via span references layers not present in the board stackup"
                        .into(),
                )
            })?;
            if pair.is_through(layer_count) {
                pth_holes.push(item.hole);
            } else {
                by_pair.entry(pair).or_default().push(item.hole);
            }
        }
        if !pth_holes.is_empty() {
            any_pth = true;
            let pth_table = drill::table(&pth_holes);
            put(
                &format!("steps/{step}/layers/drill_pth/features"),
                render_drill_layer(project, &pth_holes, true)?,
            );
            put(
                &format!("steps/{step}/layers/drill_pth/tools"),
                render_drill_tools(project, &pth_table, true),
            );
            put(
                &format!("steps/{step}/layers/drill_pth/attrlist"),
                layer_attrlist("Plated,PTH"),
            );
        }
        if !npth_holes.is_empty() {
            any_npth = true;
            let npth_table = drill::table(&npth_holes);
            put(
                &format!("steps/{step}/layers/drill_npth/features"),
                render_drill_layer(project, &npth_holes, false)?,
            );
            put(
                &format!("steps/{step}/layers/drill_npth/tools"),
                render_drill_tools(project, &npth_table, false),
            );
            put(
                &format!("steps/{step}/layers/drill_npth/attrlist"),
                layer_attrlist("NonPlated,NPTH"),
            );
        }
        for (pair, pair_holes) in by_pair {
            span_pairs.insert(pair);
            let layer_name = pair.odb_layer_name(layer_count);
            let pair_table = drill::table(&pair_holes);
            put(
                &format!("steps/{step}/layers/{layer_name}/features"),
                render_drill_layer(project, &pair_holes, true)?,
            );
            put(
                &format!("steps/{step}/layers/{layer_name}/tools"),
                render_drill_tools(project, &pair_table, true),
            );
            put(
                &format!("steps/{step}/layers/{layer_name}/attrlist"),
                layer_attrlist(pair.odb_attr(layer_count)),
            );
        }

        let comp_data =
            render_components_and_eda(project, &board, &eda_layer_names, &net_feature_refs)?;
        if !comp_data.top_components.is_empty() {
            any_top_comp = true;
            put(
                &format!("steps/{step}/layers/comp_+_top/components"),
                comp_data.top_components,
            );
        }
        if !comp_data.bot_components.is_empty() {
            any_bot_comp = true;
            put(
                &format!("steps/{step}/layers/comp_+_bot/components"),
                comp_data.bot_components,
            );
        }

        put(&format!("steps/{step}/stephdr"), render_unit_stephdr());
        put(
            &format!("steps/{step}/profile"),
            render_unit_profile(project)?,
        );
        put(&format!("steps/{step}/eda/data"), comp_data.eda_data);
    }

    if any_pth {
        ensure_layer(MatrixLayerSpec::drill(
            "drill_pth",
            &first_copper,
            &last_copper,
        ));
    }
    if any_npth {
        ensure_layer(MatrixLayerSpec::drill(
            "drill_npth",
            &first_copper,
            &last_copper,
        ));
    }
    for pair in span_pairs {
        let start_name = copper_layers
            .get(pair.lo)
            .map(|l| copper_layer_name_at(pair.lo + 1, *l))
            .unwrap_or_else(|| first_copper.clone());
        let end_name = copper_layers
            .get(pair.hi)
            .map(|l| copper_layer_name_at(pair.hi + 1, *l))
            .unwrap_or_else(|| last_copper.clone());
        ensure_layer(MatrixLayerSpec::drill(
            &pair.odb_layer_name(layer_count),
            &start_name,
            &end_name,
        ));
    }
    let has_vscore = !resolved.vscores.is_empty();
    if has_vscore {
        ensure_layer(MatrixLayerSpec::board("ROUT", "vscore", "POSITIVE"));
    }
    let has_rout = !resolved.routed_slots.is_empty();
    if has_rout {
        ensure_layer(MatrixLayerSpec::board("ROUT", "rout", "POSITIVE"));
    }
    if any_top_comp {
        ensure_layer(MatrixLayerSpec::board(
            "COMPONENT",
            "comp_+_top",
            "POSITIVE",
        ));
    }
    if any_bot_comp {
        ensure_layer(MatrixLayerSpec::board(
            "COMPONENT",
            "comp_+_bot",
            "POSITIVE",
        ));
    }

    // Emit the `panel` step referencing each distinct board step via STEP-REPEAT!
    step_names.push("panel".to_owned());
    let mut stephdr = render_unit_stephdr();
    for slot in &resolved.slots {
        let cw_angle = (360 - (slot.rotation_deg % 360)) % 360;
        let _ = writeln!(stephdr, "\nSTEP-REPEAT {{");
        let _ = writeln!(stephdr, "    NAME={}", slot.step_name);
        let _ = writeln!(stephdr, "    X={}", fmt_mm(slot.transform.translate[0]));
        let _ = writeln!(stephdr, "    Y={}", fmt_mm(slot.transform.translate[1]));
        let _ = writeln!(stephdr, "    DX=0.000000");
        let _ = writeln!(stephdr, "    DY=0.000000");
        let _ = writeln!(stephdr, "    NX=1");
        let _ = writeln!(stephdr, "    NY=1");
        let _ = writeln!(stephdr, "    ANGLE={}", fmt_mm(f64::from(cw_angle)));
        let _ = writeln!(stephdr, "    MIRROR=NO");
        let _ = writeln!(stephdr, "}}");
    }
    put("steps/panel/stephdr", stephdr);

    // Panel perimeter profile (ODB++ island contours are clockwise)
    let b = resolved.panel_bounds;
    let mut prof = String::from("UNITS=MM\nS P 0\n");
    let _ = writeln!(prof, "OB {} {} I", fmt_mm(b.min[0]), fmt_mm(b.min[1]));
    let _ = writeln!(prof, "OS {} {}", fmt_mm(b.min[0]), fmt_mm(b.max[1]));
    let _ = writeln!(prof, "OS {} {}", fmt_mm(b.max[0]), fmt_mm(b.max[1]));
    let _ = writeln!(prof, "OS {} {}", fmt_mm(b.max[0]), fmt_mm(b.min[1]));
    let _ = writeln!(prof, "OS {} {}", fmt_mm(b.min[0]), fmt_mm(b.min[1]));
    prof.push_str("OE\nSE\n");
    put("steps/panel/profile", prof);

    if !resolved.tooling_holes.is_empty() || !resolved.mouse_bite_holes.is_empty() {
        let panel_drill_project = resolved
            .boards
            .keys()
            .find_map(|bid| boards.get(bid).copied())
            .ok_or_else(|| {
                Error::Invalid("fabrication.odb: no boards in resolved mixed panel".into())
            })?;
        let mut panel_npth = Vec::new();
        panel_npth.extend(resolved.tooling_holes.iter().cloned());
        panel_npth.extend(resolved.mouse_bite_holes.iter().cloned());
        let tbl = drill::table(&panel_npth);
        put(
            "steps/panel/layers/drill_npth/features",
            render_drill_layer(panel_drill_project, &panel_npth, false)?,
        );
        put(
            "steps/panel/layers/drill_npth/tools",
            render_drill_tools(panel_drill_project, &tbl, false),
        );
        put(
            "steps/panel/layers/drill_npth/attrlist",
            layer_attrlist("NonPlated,NPTH,Panel"),
        );
    }

    if has_vscore {
        let mut w = FeatureWriter::new();
        let sym = w.round_sym(panel::VSCORE_PEN_MM);
        for line in &resolved.vscores {
            w.line(line.from, line.to, sym, &[]);
        }
        put("steps/panel/layers/vscore/features", w.finish());
        put(
            "steps/panel/layers/vscore/attrlist",
            layer_attrlist("VScore"),
        );
    }

    if has_rout {
        let mut w = FeatureWriter::new();
        for slot in &resolved.routed_slots {
            let sym = w.round_sym(slot.width_mm.max(0.1));
            w.line(slot.from, slot.to, sym, &[]);
        }
        put("steps/panel/layers/rout/features", w.finish());
        put(
            "steps/panel/layers/rout/attrlist",
            layer_attrlist("Routing"),
        );
    }

    let top_fids: Vec<_> = resolved
        .fiducials
        .iter()
        .filter(|f| f.side == Layer::Top)
        .copied()
        .collect();
    let bot_fids: Vec<_> = resolved
        .fiducials
        .iter()
        .filter(|f| f.side == Layer::Bottom)
        .copied()
        .collect();
    if !top_fids.is_empty() {
        put(
            &format!("steps/panel/layers/{first_copper}/features"),
            render_fiducial_copper(&top_fids),
        );
        if stackup.mask_top {
            put(
                "steps/panel/layers/smt/features",
                render_fiducial_mask(&top_fids),
            );
        }
    }
    if !bot_fids.is_empty() {
        put(
            &format!("steps/panel/layers/{last_copper}/features"),
            render_fiducial_copper(&bot_fids),
        );
        if stackup.mask_bottom {
            put(
                "steps/panel/layers/smb/features",
                render_fiducial_mask(&bot_fids),
            );
        }
    }

    let step_refs: Vec<&str> = step_names.iter().map(String::as_str).collect();
    put("matrix/matrix", render_matrix(&step_refs, &matrix_layers));

    Ok(OdbTree { root, files })
}

// ---------------------------------------------------------------------------
// Formatting & metadata helpers
// ---------------------------------------------------------------------------

fn fmt_mm(v: f64) -> String {
    let s = format!("{v:.6}");
    if s == "-0.000000" {
        "0.000000".into()
    } else {
        s
    }
}

/// Format a dimension in micrometres for ODB++ standard symbol names (`UNITS=MM`).
fn fmt_um(mm: f64) -> String {
    let um = (mm * 1000.0 * 1000.0).round() / 1000.0;
    let s = format!("{um:.3}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".into()
    } else {
        trimmed.to_owned()
    }
}

fn sanitize_token(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "UNNAMED".into()
    } else {
        cleaned
    }
}

fn odb_timestamp(creation_date: Option<&str>) -> String {
    let Some(iso) = creation_date else {
        return "19700101.000000".into();
    };
    // Convert YYYY-MM-DDThh:mm:ssZ -> YYYYMMDD.HHMMSS deterministically.
    let digits: String = iso.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 14 {
        format!("{}.{}", &digits[0..8], &digits[8..14])
    } else {
        "19700101.000000".into()
    }
}

fn render_info(identity: &Identity, options: &FabricationOptions) -> String {
    let ts = odb_timestamp(options.creation_date.as_deref());
    let mut s = String::new();
    let _ = writeln!(s, "UNITS=MM");
    let _ = writeln!(s, "ODB_VERSION_MAJOR=8");
    let _ = writeln!(s, "ODB_VERSION_MINOR=1");
    let _ = writeln!(
        s,
        "ODB_SOURCE={} {}",
        crate::product_name!(),
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(s, "CREATION_DATE={ts}");
    let _ = writeln!(s, "SAVE_DATE={ts}");
    let _ = writeln!(s, "SAVE_APP={}", crate::product_name!());
    let _ = writeln!(s, "SAVE_USER=sparksmith");
    let _ = writeln!(s, "PROJECT_NAME={}", identity.name);
    let _ = writeln!(s, "PROJECT_GUID={}", identity.guid);
    let _ = writeln!(s, "PROJECT_REVISION={}", identity.revision);
    s
}

fn render_misc_attrlist(project: &Project, identity: &Identity) -> String {
    render_misc_attrlist_values(
        project.stackup.thickness_mm(),
        project.fabrication.pad_finish,
        identity,
    )
}

fn render_misc_attrlist_values(
    thickness_mm: f64,
    pad_finish: crate::model::PadFinish,
    identity: &Identity,
) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "UNITS=MM");
    let _ = writeln!(s, ".project_name = {}", identity.name);
    let _ = writeln!(s, ".project_guid = {}", identity.guid);
    let _ = writeln!(s, ".project_revision = {}", identity.revision);
    let _ = writeln!(s, ".board_thickness = {}", fmt_mm(thickness_mm));
    let _ = writeln!(s, ".pad_finish = {}", job::finish(pad_finish));
    s
}

fn layer_attrlist(function: &str) -> String {
    format!("UNITS=MM\n.layer_function = {function}\n")
}

struct MatrixLayerSpec {
    context: &'static str,
    layer_type: &'static str,
    name: String,
    polarity: &'static str,
    start_name: String,
    end_name: String,
}

impl MatrixLayerSpec {
    fn board(layer_type: &'static str, name: &str, polarity: &'static str) -> Self {
        Self {
            context: "BOARD",
            layer_type,
            name: name.to_owned(),
            polarity,
            start_name: String::new(),
            end_name: String::new(),
        }
    }

    fn drill(name: &str, start: &str, end: &str) -> Self {
        Self {
            context: "BOARD",
            layer_type: "DRILL",
            name: name.to_owned(),
            polarity: "POSITIVE",
            start_name: start.to_owned(),
            end_name: end.to_owned(),
        }
    }
}

fn render_matrix(steps: &[&str], layers: &[MatrixLayerSpec]) -> String {
    let mut s = String::new();
    for (idx, step) in steps.iter().enumerate() {
        let _ = writeln!(s, "STEP {{");
        let _ = writeln!(s, "    COL={}", idx + 1);
        let _ = writeln!(s, "    NAME={step}");
        let _ = writeln!(s, "}}\n");
    }
    for (idx, l) in layers.iter().enumerate() {
        let _ = writeln!(s, "LAYER {{");
        let _ = writeln!(s, "    ROW={}", idx + 1);
        let _ = writeln!(s, "    CONTEXT={}", l.context);
        let _ = writeln!(s, "    TYPE={}", l.layer_type);
        let _ = writeln!(s, "    NAME={}", l.name);
        let _ = writeln!(s, "    POLARITY={}", l.polarity);
        let _ = writeln!(s, "    START_NAME={}", l.start_name);
        let _ = writeln!(s, "    END_NAME={}", l.end_name);
        let _ = writeln!(s, "    OLD_NAME=");
        let _ = writeln!(s, "}}\n");
    }
    s
}

fn render_unit_stephdr() -> String {
    let mut s = String::new();
    let _ = writeln!(s, "UNITS=MM");
    let _ = writeln!(s, "X_DATUM=0.000000");
    let _ = writeln!(s, "Y_DATUM=0.000000");
    let _ = writeln!(s, "X_ORIGIN=0.000000");
    let _ = writeln!(s, "Y_ORIGIN=0.000000");
    let _ = writeln!(s, "TOP_ACTIVE=0.000000");
    let _ = writeln!(s, "BOTTOM_ACTIVE=0.000000");
    let _ = writeln!(s, "RIGHT_ACTIVE=0.000000");
    let _ = writeln!(s, "LEFT_ACTIVE=0.000000");
    let _ = writeln!(s, "AFFECTING_BOM=");
    let _ = writeln!(s, "AFFECTING_BOM_CHANGED=0");
    s
}

fn render_panel_stephdr(spec: &crate::model::panel::PanelSpec, resolved: &ResolvedPanel) -> String {
    let mut s = render_unit_stephdr();
    // Use compact single STEP-REPEAT for uniform non-alternating grid, else
    // explicit STEP-REPEAT per slot preserving exact rotation & origin.
    match &spec.layout {
        PanelLayout::Grid {
            cols,
            rows,
            pitch_x_nm,
            pitch_y_nm,
            alternate_rows_180: false,
            alternate_cols_180: false,
        } => {
            if let Some(first) = resolved.slots.first() {
                let _ = writeln!(s, "\nSTEP-REPEAT {{");
                let _ = writeln!(s, "    NAME=pcb");
                let _ = writeln!(s, "    X={}", fmt_mm(first.transform.translate[0]));
                let _ = writeln!(s, "    Y={}", fmt_mm(first.transform.translate[1]));
                let _ = writeln!(s, "    DX={}", fmt_mm(pitch_x_nm.to_mm_f64()));
                let _ = writeln!(s, "    DY={}", fmt_mm(pitch_y_nm.to_mm_f64()));
                let _ = writeln!(s, "    NX={cols}");
                let _ = writeln!(s, "    NY={rows}");
                let _ = writeln!(s, "    ANGLE=0.000000");
                let _ = writeln!(s, "    MIRROR=NO");
                let _ = writeln!(s, "}}");
            }
        }
        _ => {
            for slot in &resolved.slots {
                // ODB++ STEP-REPEAT ANGLE is clockwise degrees.
                let cw_angle = (360 - (slot.rotation_deg % 360)) % 360;
                let _ = writeln!(s, "\nSTEP-REPEAT {{");
                let _ = writeln!(s, "    NAME=pcb");
                let _ = writeln!(s, "    X={}", fmt_mm(slot.transform.translate[0]));
                let _ = writeln!(s, "    Y={}", fmt_mm(slot.transform.translate[1]));
                let _ = writeln!(s, "    DX=0.000000");
                let _ = writeln!(s, "    DY=0.000000");
                let _ = writeln!(s, "    NX=1");
                let _ = writeln!(s, "    NY=1");
                let _ = writeln!(s, "    ANGLE={}", fmt_mm(f64::from(cw_angle)));
                let _ = writeln!(s, "    MIRROR=NO");
                let _ = writeln!(s, "}}");
            }
        }
    }
    s
}

fn render_unit_profile(project: &Project) -> Result<String> {
    let board = project.board();
    let mut s = String::from("UNITS=MM\nS P 0\n");
    let (start, segs) = artwork::outline_path(&board.outer, &Transform2::default());
    write_odb_contour(&mut s, true, start, &segs);
    for cutout in &board.cutouts {
        if matches!(cutout.kind, CutoutKind::Slot { plated: true }) {
            super::representable(project)?;
            continue;
        }
        let (start, segs) = artwork::outline_path(&cutout.outline, &Transform2::default());
        write_odb_contour(&mut s, false, start, &segs);
    }
    s.push_str("SE\n");
    Ok(s)
}

fn render_panel_profile(resolved: &ResolvedPanel) -> String {
    let b = resolved.panel_bounds;
    // ODB++ island contours are clockwise.
    let mut s = String::from("UNITS=MM\nS P 0\n");
    let _ = writeln!(s, "OB {} {} I", fmt_mm(b.min[0]), fmt_mm(b.min[1]));
    let _ = writeln!(s, "OS {} {}", fmt_mm(b.min[0]), fmt_mm(b.max[1]));
    let _ = writeln!(s, "OS {} {}", fmt_mm(b.max[0]), fmt_mm(b.max[1]));
    let _ = writeln!(s, "OS {} {}", fmt_mm(b.max[0]), fmt_mm(b.min[1]));
    let _ = writeln!(s, "OS {} {}", fmt_mm(b.min[0]), fmt_mm(b.min[1]));
    s.push_str("OE\nSE\n");
    s
}

fn write_odb_contour(out: &mut String, island: bool, start: Point, segs: &[Seg]) {
    let kind = if island { "I" } else { "H" };
    let _ = writeln!(out, "OB {} {} {kind}", fmt_mm(start[0]), fmt_mm(start[1]));
    for seg in segs {
        match *seg {
            Seg::Line(to) => {
                let _ = writeln!(out, "OS {} {}", fmt_mm(to[0]), fmt_mm(to[1]));
            }
            Seg::Arc {
                to,
                center,
                ccw,
                full: _,
            } => {
                let cw = if ccw { "N" } else { "Y" };
                let _ = writeln!(
                    out,
                    "OC {} {} {} {} {cw}",
                    fmt_mm(to[0]),
                    fmt_mm(to[1]),
                    fmt_mm(center[0]),
                    fmt_mm(center[1])
                );
            }
        }
    }
    out.push_str("OE\n");
}

fn ring_signed_area2(ring: &[Point]) -> f64 {
    let mut area2 = 0.0;
    for (i, &a) in ring.iter().enumerate() {
        let b = ring[(i + 1) % ring.len()];
        area2 += a[0] * b[1] - b[0] * a[1];
    }
    area2
}

fn write_polygon_contour(out: &mut String, island: bool, ring: &[Point]) {
    let pts = if ring.len() >= 2 && ring.first() == ring.last() {
        &ring[..ring.len() - 1]
    } else {
        ring
    };
    if pts.len() < 3 {
        return;
    }
    // ODB++ v8.1 surface contour winding: islands (`I`) are clockwise
    // (negative signed area in Y-up), holes (`H`) are counter-clockwise
    // (positive signed area in Y-up).
    let area2 = ring_signed_area2(pts);
    let reverse = if island { area2 > 0.0 } else { area2 < 0.0 };
    let kind = if island { "I" } else { "H" };
    if reverse {
        let first = pts[pts.len() - 1];
        let _ = writeln!(out, "OB {} {} {kind}", fmt_mm(first[0]), fmt_mm(first[1]));
        for p in pts[..pts.len() - 1].iter().rev() {
            let _ = writeln!(out, "OS {} {}", fmt_mm(p[0]), fmt_mm(p[1]));
        }
        let _ = writeln!(out, "OS {} {}", fmt_mm(first[0]), fmt_mm(first[1]));
    } else {
        let first = pts[0];
        let _ = writeln!(out, "OB {} {} {kind}", fmt_mm(first[0]), fmt_mm(first[1]));
        for p in &pts[1..] {
            let _ = writeln!(out, "OS {} {}", fmt_mm(p[0]), fmt_mm(p[1]));
        }
        let _ = writeln!(out, "OS {} {}", fmt_mm(first[0]), fmt_mm(first[1]));
    }
    out.push_str("OE\n");
}

// ---------------------------------------------------------------------------
// Feature file builder (symbol table + attribute table + feature records)
// ---------------------------------------------------------------------------

/// Typed ODB++ v8.1 feature attribute value.
///
/// - `Bool`: emits `<attr_idx>` with no value.
/// - `Option(idx)`: emits `<attr_idx>=<idx>` directly using the fixed ODB++
///   system enum option index without writing into the `&` text lookup table.
/// - `Text(s)`: interns `s` in the `&` text lookup table and emits
///   `<attr_idx>=<text_idx>` (or `<attr_idx>` if empty).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttrValue<'a> {
    Bool,
    Option(u32),
    Text(&'a str),
}

struct FeatureWriter {
    symbols: Vec<String>,
    symbol_index: BTreeMap<String, u32>,
    attr_names: Vec<String>,
    attr_name_index: BTreeMap<String, u32>,
    attr_texts: Vec<String>,
    attr_text_index: BTreeMap<String, u32>,
    body: String,
    feature_count: usize,
}

impl FeatureWriter {
    fn new() -> Self {
        Self {
            symbols: Vec::new(),
            symbol_index: BTreeMap::new(),
            attr_names: Vec::new(),
            attr_name_index: BTreeMap::new(),
            attr_texts: Vec::new(),
            attr_text_index: BTreeMap::new(),
            body: String::new(),
            feature_count: 0,
        }
    }

    fn sym(&mut self, name: String) -> u32 {
        if let Some(&id) = self.symbol_index.get(&name) {
            return id;
        }
        let id = self.symbols.len() as u32;
        self.symbols.push(name.clone());
        self.symbol_index.insert(name, id);
        id
    }

    fn round_sym(&mut self, dia_mm: f64) -> u32 {
        self.sym(format!("r{}", fmt_um(dia_mm)))
    }

    fn attr_suffix(&mut self, attrs: &[(&str, AttrValue<'_>)]) -> String {
        let mut parts = Vec::new();
        for &(k, val) in attrs {
            if k.is_empty() {
                continue;
            }
            let ki = if let Some(&id) = self.attr_name_index.get(k) {
                id
            } else {
                let id = self.attr_names.len() as u32;
                self.attr_names.push(k.to_owned());
                self.attr_name_index.insert(k.to_owned(), id);
                id
            };
            match val {
                AttrValue::Bool => parts.push(format!("{ki}")),
                AttrValue::Option(opt_idx) => parts.push(format!("{ki}={opt_idx}")),
                AttrValue::Text(v) => {
                    if v.is_empty() {
                        parts.push(format!("{ki}"));
                    } else {
                        let vi = if let Some(&id) = self.attr_text_index.get(v) {
                            id
                        } else {
                            let id = self.attr_texts.len() as u32;
                            self.attr_texts.push(v.to_owned());
                            self.attr_text_index.insert(v.to_owned(), id);
                            id
                        };
                        parts.push(format!("{ki}={vi}"));
                    }
                }
            }
        }
        if parts.is_empty() {
            String::new()
        } else {
            format!(";{}", parts.join(","))
        }
    }

    fn line(&mut self, from: Point, to: Point, sym: u32, attrs: &[(&str, AttrValue<'_>)]) -> usize {
        let suffix = self.attr_suffix(attrs);
        let _ = writeln!(
            self.body,
            "L {} {} {} {} {sym} P 0{suffix}",
            fmt_mm(from[0]),
            fmt_mm(from[1]),
            fmt_mm(to[0]),
            fmt_mm(to[1]),
        );
        let id = self.feature_count;
        self.feature_count += 1;
        id
    }

    fn arc(
        &mut self,
        from: Point,
        to: Point,
        center: Point,
        sym: u32,
        ccw: bool,
        attrs: &[(&str, AttrValue<'_>)],
    ) -> usize {
        let cw = if ccw { "N" } else { "Y" };
        let suffix = self.attr_suffix(attrs);
        let _ = writeln!(
            self.body,
            "A {} {} {} {} {} {} {sym} P 0 {cw}{suffix}",
            fmt_mm(from[0]),
            fmt_mm(from[1]),
            fmt_mm(to[0]),
            fmt_mm(to[1]),
            fmt_mm(center[0]),
            fmt_mm(center[1]),
        );
        let id = self.feature_count;
        self.feature_count += 1;
        id
    }

    fn pad(&mut self, at: Point, sym: u32, orient: u8, attrs: &[(&str, AttrValue<'_>)]) -> usize {
        let suffix = self.attr_suffix(attrs);
        let _ = writeln!(
            self.body,
            "P {} {} {sym} P 0 {orient}{suffix}",
            fmt_mm(at[0]),
            fmt_mm(at[1]),
        );
        let id = self.feature_count;
        self.feature_count += 1;
        id
    }

    fn surface_begin(&mut self, attrs: &[(&str, AttrValue<'_>)]) -> usize {
        let suffix = self.attr_suffix(attrs);
        let _ = writeln!(self.body, "S P 0{suffix}");
        let id = self.feature_count;
        self.feature_count += 1;
        id
    }

    fn surface_end(&mut self) {
        self.body.push_str("SE\n");
    }

    fn is_empty(&self) -> bool {
        self.feature_count == 0
    }

    fn finish(self) -> String {
        let mut out = String::from("UNITS=MM\n");
        for (i, sym) in self.symbols.iter().enumerate() {
            let _ = writeln!(out, "${i} {sym}");
        }
        for (i, name) in self.attr_names.iter().enumerate() {
            let _ = writeln!(out, "@{i} {name}");
        }
        for (i, text) in self.attr_texts.iter().enumerate() {
            let _ = writeln!(out, "&{i} {text}");
        }
        out.push_str(&self.body);
        out
    }
}

// ---------------------------------------------------------------------------
// Shared board inventory (matching `artwork.rs`)
// ---------------------------------------------------------------------------

/// Deterministic bijective net table mapping each source `Net::id` to its
/// 1-based ODB++ EDA net index and unambiguous ODB++ token.
///
/// Index `0` is reserved for [`UNCONNECTED_NET_NAME`] (`$NONE$`), so
/// unconnected component pads (`net_idx == 0`) never alias real nets and
/// colliding sanitized tokens (such as `BUS[0]` and `BUS_0_`) never collapse.
struct OdbNetTable {
    by_id: BTreeMap<Id, (u32, String)>,
    ordered: Vec<(Id, String)>,
}

impl OdbNetTable {
    fn build(project: &Project, pads: &[PlacedPad]) -> Self {
        let mut source_ids: Vec<(Id, String)> = Vec::with_capacity(project.nets.len());
        let mut seen: BTreeSet<Id> = BTreeSet::new();
        for net in &project.nets {
            if seen.insert(net.id) {
                source_ids.push((net.id, net.name.clone()));
            }
        }
        // Include any net ID referenced by copper features even if absent from
        // `project.nets`, in deterministic `Id` order.
        let mut extra: BTreeSet<Id> = BTreeSet::new();
        for track in &project.tracks {
            if !seen.contains(&track.net) {
                extra.insert(track.net);
            }
        }
        for via in &project.vias {
            if !seen.contains(&via.net) {
                extra.insert(via.net);
            }
        }
        for fill in &project.fills {
            if let Some(net) = fill.net
                && !seen.contains(&net)
            {
                extra.insert(net);
            }
        }
        for pad in pads {
            if let Some(net) = pad.net
                && !seen.contains(&net)
            {
                extra.insert(net);
            }
        }
        for id in extra {
            source_ids.push((id, project.net_name(id).to_owned()));
        }

        // Count base sanitized tokens to detect collisions deterministically.
        let mut base_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut exact_match_counts: BTreeMap<String, usize> = BTreeMap::new();
        for (_, raw_name) in &source_ids {
            let base = sanitize_token(raw_name);
            *base_counts.entry(base.clone()).or_insert(0) += 1;
            if *raw_name == base {
                *exact_match_counts.entry(base).or_insert(0) += 1;
            }
        }

        let mut used_tokens: BTreeSet<String> = BTreeSet::new();
        used_tokens.insert(UNCONNECTED_NET_NAME.to_owned());

        // Pre-reserve clean tokens that are globally unique (or uniquely exact
        // matches in a collision group) so collision disambiguation suffixes
        // never steal another net's clean name.
        let mut pre_assigned: BTreeMap<Id, String> = BTreeMap::new();
        for (id, raw_name) in &source_ids {
            let base = sanitize_token(raw_name);
            let is_unique = base_counts.get(&base).copied().unwrap_or(0) == 1;
            let is_unique_exact =
                *raw_name == base && exact_match_counts.get(&base).copied().unwrap_or(0) == 1;
            if (is_unique || is_unique_exact) && used_tokens.insert(base.clone()) {
                pre_assigned.insert(*id, base);
            }
        }

        let mut by_id: BTreeMap<Id, (u32, String)> = BTreeMap::new();
        let mut ordered: Vec<(Id, String)> = Vec::with_capacity(source_ids.len());
        for (id, raw_name) in source_ids {
            let token = if let Some(clean) = pre_assigned.remove(&id) {
                clean
            } else {
                let base = sanitize_token(&raw_name);
                let mut candidate = format!("{base}__n{id}");
                let mut extra_suffix = 1u32;
                while !used_tokens.insert(candidate.clone()) {
                    candidate = format!("{base}__n{id}_{extra_suffix}");
                    extra_suffix = extra_suffix.saturating_add(1);
                }
                candidate
            };
            // Real nets are 1-based; index 0 is reserved for `$NONE$`.
            let net_num = (ordered.len() as u32).saturating_add(1);
            by_id.insert(id, (net_num, token.clone()));
            ordered.push((id, token));
        }
        Self { by_id, ordered }
    }

    fn token(&self, net: Option<Id>) -> Option<&str> {
        let id = net?;
        self.by_id.get(&id).map(|(_, tok)| tok.as_str())
    }

    fn index(&self, net: Option<Id>) -> u32 {
        net.and_then(|id| self.by_id.get(&id).map(|(idx, _)| *idx))
            .unwrap_or(0)
    }
}

struct OdbBoard<'a> {
    project: &'a Project,
    pads: Vec<PlacedPad>,
    bridges: Vec<layout::PlacedBridge>,
    labels: BTreeMap<(Id, crate::ids::PadId), String>,
    designators: BTreeMap<Id, String>,
    nets: OdbNetTable,
    mask_expansion: f64,
    paste_reduction: f64,
}

impl<'a> OdbBoard<'a> {
    fn of(project: &'a Project) -> Self {
        let rules = project.rules.effective();
        let pads = layout::placed_pads(project);
        let nets = OdbNetTable::build(project, &pads);
        Self {
            project,
            pads,
            bridges: layout::placed_bridges(project),
            labels: layout::pad_labels(project),
            designators: project
                .instances
                .iter()
                .map(|i| (i.id, i.designator.clone()))
                .collect(),
            nets,
            mask_expansion: rules.mask.expansion_nm.to_mm_f64(),
            paste_reduction: rules.paste.reduction_nm.to_mm_f64(),
        }
    }

    fn net_token(&self, net: Option<Id>) -> Option<&str> {
        self.nets.token(net)
    }

    fn net_num(&self, net: Option<Id>) -> u32 {
        self.nets.index(net)
    }

    fn designator(&self, instance: Id) -> &str {
        self.designators.get(&instance).map_or("", String::as_str)
    }
}

fn render_copper_layer(
    board: &OdbBoard<'_>,
    layer: CopperLayer,
) -> Result<(String, Vec<(Id, usize)>)> {
    let project = board.project;
    let mut w = FeatureWriter::new();
    let mut net_fids: Vec<(Id, usize)> = Vec::new();

    // 1. Filled regions unioned per net (native ODB++ surfaces with islands + holes).
    let mut by_net: BTreeMap<Option<Id>, Vec<&[FilledRegion]>> = BTreeMap::new();
    for fill in project.fills.iter().filter(|f| f.layer == layer) {
        if let Some(copper) = &fill.computed
            && !copper.regions.is_empty()
        {
            by_net.entry(fill.net).or_default().push(&copper.regions);
        }
    }
    for (net, pours) in by_net {
        let regions = match pours.as_slice() {
            pours if pours.iter().any(|p| !layout::fill::sound(p)) => {
                Cow::Owned(layout::fill::united(pours.iter().flat_map(|p| p.iter())))
            }
            [only] => Cow::Borrowed(*only),
            many => Cow::Owned(layout::fill::copper_union(
                many.iter().flat_map(|pour| pour.iter()),
                &[],
            )),
        };
        let net_name = board.net_token(net);
        for region in regions.iter() {
            let attrs: Vec<(&str, AttrValue<'_>)> = match net_name {
                Some(tok) => vec![(".net_name", AttrValue::Text(tok))],
                None => Vec::new(),
            };
            let fid = w.surface_begin(&attrs);
            write_polygon_contour(&mut w.body, true, &region.outer_mm());
            for hole in region.holes_mm() {
                write_polygon_contour(&mut w.body, false, &hole);
            }
            w.surface_end();
            if let Some(net_id) = net {
                net_fids.push((net_id, fid));
            }
        }
    }

    // 2. Etched bridges
    for bridge in board.bridges.iter().filter(|b| b.layer == layer) {
        let des = board.designator(bridge.instance);
        let (start, segs) = artwork::outline_path(&bridge.outline, &Transform2::IDENTITY);
        w.surface_begin(&[(".comp_name", AttrValue::Text(des))]);
        write_odb_contour(&mut w.body, true, start, &segs);
        w.surface_end();
    }

    // 3. Tracks
    for track in project.tracks.iter().filter(|t| t.layer == layer) {
        let sym = w.round_sym(track.width_mm());
        let attrs: Vec<(&str, AttrValue<'_>)> = match board.net_token(Some(track.net)) {
            Some(tok) => vec![(".net_name", AttrValue::Text(tok))],
            None => Vec::new(),
        };
        let fid = w.line(track.start_mm(), track.end_mm(), sym, &attrs);
        net_fids.push((track.net, fid));
    }

    // 4. Vias
    let stack = project.stackup.layers();
    for via in project.vias.iter().filter(|v| v.on(layer, &stack)) {
        let sym = w.round_sym(via.diameter_mm());
        let mut attrs: Vec<(&str, AttrValue<'_>)> = Vec::with_capacity(2);
        if let Some(tok) = board.net_token(Some(via.net)) {
            attrs.push((".net_name", AttrValue::Text(tok)));
        }
        attrs.push((".via", AttrValue::Bool));
        let fid = w.pad(via.position_mm(), sym, 0, &attrs);
        net_fids.push((via.net, fid));
    }

    // 5. Mounting hole washers & pads
    let lands = layout::physical::lands_of(project, &board.pads);
    for land in lands.iter().filter(|l| l.on(layer)) {
        if let (LandOwner::Washer { .. }, Shape::Circle { center, radius }) =
            (land.owner, &land.outline)
        {
            let sym = w.round_sym(2.0 * radius);
            w.pad(*center, sym, 0, &[]);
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
        let exact = match &pad.pad.shape {
            PadShape::Custom { outline } => Some(outline),
            _ => None,
        };
        let net_name = board.net_token(pad.net);
        let des = board.designator(pad.instance);
        let label = board
            .labels
            .get(&(pad.instance, pad.pad.id))
            .map(String::as_str)
            .unwrap_or("");
        let mut attrs: Vec<(&str, AttrValue<'_>)> = Vec::new();
        if let Some(tok) = net_name {
            attrs.push((".net_name", AttrValue::Text(tok)));
        }
        if !des.is_empty() {
            attrs.push((".comp_name", AttrValue::Text(des)));
        }
        if !label.is_empty() {
            attrs.push((".pad_name", AttrValue::Text(label)));
        }
        if matches!(pad.pad.kind, PadKind::Smd | PadKind::ExposedThermal) {
            attrs.push((".smd", AttrValue::Bool));
        }
        let fids = emit_odb_land(&mut w, &shape, exact, &pad.pad_transform(), &attrs);
        if let Some(net_id) = pad.net {
            for fid in fids {
                net_fids.push((net_id, fid));
            }
        }
    }

    Ok((w.finish(), net_fids))
}

fn render_mask_layer(board: &OdbBoard<'_>, side: Layer) -> Result<String> {
    let project = board.project;
    let mut w = FeatureWriter::new();
    let e = board.mask_expansion;

    let stack = project.stackup.layers();
    for via in project
        .vias
        .iter()
        .filter(|v| !v.is_tented_on(side) && v.on(CopperLayer::from(side), &stack))
    {
        let sym = w.round_sym(via.mask_opening(e));
        w.pad(via.position_mm(), sym, 0, &[]);
    }
    for hole in &project.board().holes {
        let size = if hole.plated {
            hole.pad_diameter_mm().unwrap_or_else(|| hole.drill_mm())
        } else {
            hole.drill_mm()
        };
        let sym = w.round_sym(size + 2.0 * e);
        w.pad(hole.at_mm(), sym, 0, &[]);
    }
    for pad in &board.pads {
        let on = match pad.pad.kind {
            PadKind::PlatedThrough | PadKind::NonPlatedHole => true,
            _ => pad.layer == side,
        };
        if !on {
            continue;
        }
        let exact = match (&pad.pad.shape, pad.mask_expansion(e)) {
            (PadShape::Custom { outline }, Some(0.0)) => Some(outline),
            _ => None,
        };
        for piece in pad.mask_pieces(e, CHECK_CHORD_MM) {
            emit_odb_opening(&mut w, &piece, exact, &pad.pad_transform());
        }
    }
    Ok(w.finish())
}

fn render_paste_layer(board: &OdbBoard<'_>, side: Layer) -> Result<Option<String>> {
    let mut w = FeatureWriter::new();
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
            emit_odb_opening(&mut w, piece, exact, &t);
        }
    }
    Ok((!w.is_empty()).then(|| w.finish()))
}

fn render_legend_layer(board: &OdbBoard<'_>, side: Layer) -> Result<Option<String>> {
    let mut w = FeatureWriter::new();
    let silk = board.project.rules.effective().silkscreen;
    for graphic in layout::placed_graphics(board.project) {
        if graphic.layer != BoardDrawing::Silkscreen(side) {
            continue;
        }
        let des = graphic.instance().map(|id| board.designator(id));
        let attrs: Vec<(&str, AttrValue<'_>)> = des
            .filter(|d| !d.is_empty())
            .map(|d| vec![(".comp_name", AttrValue::Text(d))])
            .unwrap_or_default();
        match &graphic.item {
            PlacedItem::Shape {
                shape,
                width,
                filled,
            } => {
                for (start, segs, closed) in artwork::shape_paths(shape) {
                    if *filled && closed {
                        w.surface_begin(&attrs);
                        write_odb_contour(&mut w.body, true, start, &segs);
                        w.surface_end();
                    }
                    if *width > 0.0 {
                        let sym = w.round_sym(*width);
                        emit_odb_stroke(&mut w, sym, start, &segs, &attrs);
                    }
                }
            }
            PlacedItem::Text(text) => {
                let strokes = layout::legend::text_strokes(text, &silk);
                if strokes.strokes.is_empty() {
                    continue;
                }
                let sym = w.round_sym(strokes.width);
                for stroke in &strokes.strokes {
                    let Some((first, rest)) = stroke.split_first() else {
                        continue;
                    };
                    if rest.is_empty() {
                        w.pad(*first, sym, 0, &attrs);
                    } else {
                        let mut cur = *first;
                        for p in rest {
                            w.line(cur, *p, sym, &attrs);
                            cur = *p;
                        }
                    }
                }
            }
        }
    }
    Ok((!w.is_empty()).then(|| w.finish()))
}

fn emit_odb_stroke(
    w: &mut FeatureWriter,
    sym: u32,
    start: Point,
    segs: &[Seg],
    attrs: &[(&str, AttrValue<'_>)],
) {
    let mut cur = start;
    for seg in segs {
        match *seg {
            Seg::Line(to) => {
                w.line(cur, to, sym, attrs);
                cur = to;
            }
            Seg::Arc {
                to,
                center,
                ccw,
                full: _,
            } => {
                w.arc(cur, to, center, sym, ccw, attrs);
                cur = to;
            }
        }
    }
}

fn emit_odb_opening(
    w: &mut FeatureWriter,
    piece: &OffsetPiece,
    exact: Option<&Outline>,
    t: &Transform2,
) {
    if piece.holes.is_empty() {
        emit_odb_land(w, &piece.outer, exact, t, &[]);
        return;
    }
    let outer = piece.outer.transformed(t).flatten(CHECK_CHORD_MM);
    w.surface_begin(&[]);
    write_polygon_contour(&mut w.body, true, &outer);
    for hole in &piece.holes {
        let pts: Vec<Point> = hole.iter().map(|p| t.apply(*p)).collect();
        write_polygon_contour(&mut w.body, false, &pts);
    }
    w.surface_end();
}

fn emit_odb_land(
    w: &mut FeatureWriter,
    shape: &Shape,
    exact: Option<&Outline>,
    t: &Transform2,
    attrs: &[(&str, AttrValue<'_>)],
) -> Vec<usize> {
    if let Some(outline) = exact {
        let (start, segs) = artwork::outline_path(outline, t);
        let fid = w.surface_begin(attrs);
        write_odb_contour(&mut w.body, true, start, &segs);
        w.surface_end();
        return vec![fid];
    }
    if let Shape::Circle { center, radius } = shape {
        let sym = w.round_sym(2.0 * radius);
        return vec![w.pad(t.apply(*center), sym, 0, attrs)];
    }
    if let Shape::Polygon { points, radii } = shape
        && let Some([bw, bh]) = centered_box_size(points)
    {
        let rot = t.rotation_deg.rem_euclid(360.0);
        let quarter = {
            let q = rot / 90.0;
            ((q - q.round()).abs() < 1e-9).then(|| (q.round() as i64).rem_euclid(4))
        };
        let mut corners = [0.0; 4];
        for (c, v) in corners.iter_mut().zip(radii) {
            *c = *v;
        }
        let max_r = corners.iter().copied().fold(0.0, f64::max);
        let tol = 1e-9;
        if let Some(q) = quarter {
            let (a, b) = if q % 2 == 1 { (bh, bw) } else { (bw, bh) };
            if max_r <= tol {
                let sym = w.sym(format!("rect{}x{}", fmt_um(a), fmt_um(b)));
                return vec![w.pad(t.translate, sym, 0, attrs)];
            }
            let half_short = a.min(b) * 0.5;
            if corners.iter().all(|v| (*v - half_short).abs() <= tol) {
                let sym = if (a - b).abs() <= tol {
                    w.round_sym(a)
                } else {
                    w.sym(format!("oval{}x{}", fmt_um(a), fmt_um(b)))
                };
                return vec![w.pad(t.translate, sym, 0, attrs)];
            }
            if corners.iter().all(|v| (*v - max_r).abs() <= tol) && max_r < half_short {
                let sym = w.sym(format!(
                    "rect{}x{}xr{}",
                    fmt_um(a),
                    fmt_um(b),
                    fmt_um(max_r)
                ));
                return vec![w.pad(t.translate, sym, 0, attrs)];
            }
        }
    }
    // General rotated / custom / asymmetric rounded pad: exact ODB++ surface!
    let mut fids = Vec::new();
    for (start, segs, _) in artwork::shape_paths(&shape.transformed(t)) {
        let fid = w.surface_begin(attrs);
        write_odb_contour(&mut w.body, true, start, &segs);
        w.surface_end();
        fids.push(fid);
    }
    fids
}

fn centered_box_size(points: &[Point]) -> Option<Point> {
    let [a, b, c, d] = points else {
        return None;
    };
    let (x, y) = (c[0], c[1]);
    let close = |p: &Point, q: [f64; 2]| (p[0] - q[0]).abs() < 1e-9 && (p[1] - q[1]).abs() < 1e-9;
    (x > 0.0 && y > 0.0 && close(a, [-x, -y]) && close(b, [x, -y]) && close(d, [-x, y]))
        .then_some([2.0 * x, 2.0 * y])
}

// ---------------------------------------------------------------------------
// Drill, V-score & panel fiducial layers
// ---------------------------------------------------------------------------

fn render_drill_layer(project: &Project, holes: &[DrillHole], plated: bool) -> Result<String> {
    let drill_files = project.rules.profile.as_ref().map(|p| &p.drill_files);
    let file_size = |d: f64| drill_files.map_or(d, |f| f.file_size(d, plated));
    let mut w = FeatureWriter::new();
    for hole in holes.iter().filter(|h| h.plated == plated) {
        let dia = file_size(hole.feature.diameter());
        let sym = w.round_sym(dia);
        let drill_opt = if hole.plated {
            match hole.function {
                drill::HoleFunction::Via => ODB_DRILL_OPTION_VIA,
                _ => ODB_DRILL_OPTION_PLATED,
            }
        } else {
            ODB_DRILL_OPTION_NON_PLATED
        };
        let attrs = [(".drill", AttrValue::Option(drill_opt))];
        match hole.feature {
            HoleFeature::Round { at, .. } => {
                w.pad(at, sym, 0, &attrs);
            }
            HoleFeature::Slot { from, to, .. } => {
                w.line(from, to, sym, &attrs);
            }
            HoleFeature::Rect {
                at,
                size,
                rotation_deg,
            } => {
                let (from, to, _) = HoleFeature::rect_slot_endpoints(at, size, rotation_deg);
                w.line(from, to, sym, &attrs);
            }
        }
    }
    Ok(w.finish())
}

fn render_drill_tools(project: &Project, table: &DrillTable, plated: bool) -> String {
    render_drill_tools_for_pair(project, table, plated, false)
}

fn render_drill_tools_for_pair(
    project: &Project,
    table: &DrillTable,
    plated: bool,
    laser: bool,
) -> String {
    let drill_files = project.rules.profile.as_ref().map(|p| &p.drill_files);
    let file_size = |d: f64| drill_files.map_or(d, |f| f.file_size(d, plated));
    let type2 = if laser { "LASER" } else { "STANDARD" };
    let mut s = String::from("UNITS=MM\nTHICKNESS=0\nUSER_PARAMS=\n");
    for tool in table.tools.iter().filter(|t| t.plated == plated) {
        let finish_um = tool.diameter * 1000.0;
        let drill_um = file_size(tool.diameter) * 1000.0;
        let ttype = if tool.plated {
            match tool.function {
                drill::HoleFunction::Via => "VIA",
                _ => "PLATED",
            }
        } else {
            "NON_PLATED"
        };
        let _ = writeln!(s, "\nTOOLS {{");
        let _ = writeln!(s, "    NUM={}", tool.number);
        let _ = writeln!(s, "    TYPE={ttype}");
        let _ = writeln!(s, "    TYPE2={type2}");
        let _ = writeln!(s, "    MIN_TOL=0");
        let _ = writeln!(s, "    MAX_TOL=0");
        let _ = writeln!(s, "    BIT=");
        let _ = writeln!(s, "    FINISH_SIZE={finish_um:.3}");
        let _ = writeln!(s, "    DRILL_SIZE={drill_um:.3}");
        let _ = writeln!(s, "}}");
    }
    s
}

fn render_vscore_layer(resolved: &ResolvedPanel) -> String {
    let mut w = FeatureWriter::new();
    let sym = w.round_sym(panel::VSCORE_PEN_MM);
    for line in &resolved.vscores {
        w.line(line.from, line.to, sym, &[]);
    }
    w.finish()
}

fn render_fiducial_copper(fids: &[panel::ResolvedFiducial]) -> String {
    let mut w = FeatureWriter::new();
    for f in fids {
        let sym = w.round_sym(f.pad_dia_mm);
        w.pad(
            f.at,
            sym,
            0,
            &[(".fiducial_name", AttrValue::Text("panel_fiducial"))],
        );
    }
    w.finish()
}

fn render_fiducial_mask(fids: &[panel::ResolvedFiducial]) -> String {
    let mut w = FeatureWriter::new();
    for f in fids {
        let sym = w.round_sym(f.mask_dia_mm);
        w.pad(f.at, sym, 0, &[]);
    }
    w.finish()
}

// ---------------------------------------------------------------------------
// Components (`comp_+_top` / `comp_+_bot`) & EDA data (`eda/data`)
// ---------------------------------------------------------------------------

struct CompEdaOutput {
    top_components: String,
    bot_components: String,
    eda_data: String,
}

/// Convert a Sparksmith placement angle (CCW degrees as seen from the top,
/// where bottom placements reflect across the local X-axis `y -> -y` before
/// rotating CCW) into the ODB++ v8.1 `CMP` rotation angle (CW degrees, applied
/// before mirroring in X `x -> -x` when `side == Layer::Bottom`).
///
/// Exact matrix equivalence:
/// - Top (`N`): `R_cw(alpha) = R_ccw(theta)` => `alpha = (360 - theta) mod 360`.
/// - Bottom (`M`): ODB++ applies `F_x * R_cw(alpha) = R_ccw(alpha) * F_x`,
///   while Sparksmith applies `R_ccw(theta) * F_y = R_ccw(theta + 180) * F_x`,
///   so `alpha = (theta + 180) mod 360`.
pub(crate) fn odb_cmp_rotation_deg(ccw_deg: f64, side: Layer) -> f64 {
    let raw = match side {
        Layer::Top => (360.0 - ccw_deg).rem_euclid(360.0),
        Layer::Bottom => (ccw_deg + 180.0).rem_euclid(360.0),
    };
    let rounded = (raw * 1000.0).round() / 1000.0;
    if rounded >= 360.0 || rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn render_components_and_eda(
    project: &Project,
    board: &OdbBoard<'_>,
    eda_layer_names: &[String],
    net_feature_refs: &BTreeMap<Id, Vec<(usize, usize)>>,
) -> Result<CompEdaOutput> {
    let rows = assembly::rows(project, &PlacementConvention::default())?;

    // Collect distinct packages (by sanitized package name) for EDA `PKG` table.
    let mut pkg_index: BTreeMap<String, u32> = BTreeMap::new();
    let mut pkg_pins: Vec<(String, BTreeSet<String>)> = Vec::new();
    for row in &rows {
        let pkg = sanitize_token(&row.package);
        let idx = if let Some(&id) = pkg_index.get(&pkg) {
            id as usize
        } else {
            let id = pkg_pins.len() as u32;
            pkg_index.insert(pkg.clone(), id);
            pkg_pins.push((pkg, BTreeSet::new()));
            id as usize
        };
        for pad in board.pads.iter().filter(|p| p.instance == row.instance) {
            if let Some(lbl) = board.labels.get(&(pad.instance, pad.pad.id)) {
                pkg_pins[idx].1.insert(sanitize_token(lbl));
            }
        }
    }

    let mut top = String::new();
    let mut bot = String::new();
    for row in &rows {
        let target = match row.side {
            Layer::Top => &mut top,
            Layer::Bottom => &mut bot,
        };
        if target.is_empty() {
            target.push_str("UNITS=MM\n");
        }
        let pkg_token = sanitize_token(&row.package);
        let pkg_ref = pkg_index.get(&pkg_token).copied().unwrap_or(0);
        let mirror = if row.side == Layer::Bottom { "M" } else { "N" };
        let comp_name = sanitize_token(&row.designator);
        let mpn = project
            .instance(row.instance)
            .and_then(|inst| completeness::assembly(project, inst).purchase.mpn)
            .unwrap_or_default();
        let part_name = if mpn.is_empty() {
            pkg_token.clone()
        } else {
            sanitize_token(&mpn)
        };
        let odb_rot = odb_cmp_rotation_deg(row.rotation_deg, row.side);
        let _ = writeln!(
            target,
            "CMP {pkg_ref} {} {} {:.3} {mirror} {comp_name} {part_name}",
            fmt_mm(row.x),
            fmt_mm(row.y),
            odb_rot
        );
        let _ = writeln!(target, "PRP VALUE '{}'", row.value.replace('\'', ""));
        let _ = writeln!(target, "PRP PACKAGE '{}'", row.package.replace('\'', ""));
        if !mpn.is_empty() {
            let _ = writeln!(target, "PRP MPN '{}'", mpn.replace('\'', ""));
        }
        for (pin_idx, pad) in board
            .pads
            .iter()
            .filter(|p| p.instance == row.instance)
            .enumerate()
        {
            let pos = pad.pad_transform().translate;
            let lbl = board
                .labels
                .get(&(pad.instance, pad.pad.id))
                .map(|s| sanitize_token(s))
                .unwrap_or_else(|| format!("{}", pin_idx + 1));
            let net_idx = board.net_num(pad.net);
            let _ = writeln!(
                target,
                "TOP {pin_idx} {} {} 0.000 {mirror} {net_idx} 0 {lbl}",
                fmt_mm(pos[0]),
                fmt_mm(pos[1])
            );
        }
    }

    // Build `eda/data` with `$NONE$` at index 0 and bijective real nets at 1..=N.
    let mut eda = String::new();
    let _ = writeln!(
        eda,
        "HDR {} {}",
        crate::product_name!(),
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(eda, "UNITS=MM");
    if !eda_layer_names.is_empty() {
        let _ = writeln!(eda, "LYR {}", eda_layer_names.join(" "));
    }
    let _ = writeln!(eda, "NET {UNCONNECTED_NET_NAME}");
    for (net_id, net_name) in &board.nets.ordered {
        let _ = writeln!(eda, "NET {net_name}");
        if let Some(fids) = net_feature_refs.get(net_id) {
            let _ = writeln!(eda, "SNT TOP");
            for &(lyr_idx, fid) in fids {
                let _ = writeln!(eda, "FID C {lyr_idx} {fid}");
            }
        }
    }
    for (pkg_name, pins) in &pkg_pins {
        let _ = writeln!(
            eda,
            "PKG {pkg_name} 0.000000 0.000000 0.000000 0.000000 0.000000"
        );
        for pin in pins {
            let _ = writeln!(eda, "PIN {pin} S 0.000000 0.000000 0.000000 U S");
        }
    }

    Ok(CompEdaOutput {
        top_components: top,
        bot_components: bot,
        eda_data: eda,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::fabrication::{self, Outputs, ProductionSnapshot, readback};
    use crate::ids::PadId;
    use crate::library::{Datum, Hole, MaskRule, Pad, PadSide};
    use crate::model::{Via, ViaFill, ViaSpan, ViaTenting};
    use crate::units::{Angle, Nm, PointNm};
    use sparksmith_fabcheck::odb as fab_odb;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    /// Independent ODB++ v8.1 `CMP` forward transform from package-datum frame
    /// to board space: rotate clockwise by `rot_cw_deg`, mirror across Y-axis
    /// (`x -> -x`) when `mirror` is true, then translate by `(x, y)`.
    fn odb_spec_cmp_apply(comp: &fab_odb::OdbComponent, p_local: Point) -> Point {
        let (s, c) = comp.rotation.to_radians().sin_cos();
        let rx = c * p_local[0] + s * p_local[1];
        let ry = -s * p_local[0] + c * p_local[1];
        let mx = if comp.mirror { -rx } else { rx };
        [comp.x + mx, comp.y + ry]
    }

    fn odb_only_options() -> FabricationOptions {
        FabricationOptions {
            outputs: Outputs {
                gerber: false,
                drill: false,
                assembly: false,
                drawings: false,
                odb: true,
                ipc2581: false,
            },
            ..FabricationOptions::default()
        }
    }

    /// CF-01: Hand-computed fixture test verifying ODB++ v8.1 `CMP` clockwise
    /// rotation and bottom X-mirror composition across 0°, 45°, 90°, 180°, 270°
    /// on both top (`N`) and bottom (`M`) sides for an asymmetric footprint pad.
    #[test]
    fn cf01_odb_cmp_asymmetric_top_and_bottom_rotations_and_pin_coords() -> TestResult {
        let engine = Engine::demo()?;
        let mut base = engine.project().clone();
        base.board_size = PointNm::from_mm_f64_rounded([40.0, 40.0])?;
        base.tracks.clear();
        base.vias.clear();
        base.fills.clear();
        base.placements.truncate(1);

        let inst_id = base.placements[0].instance;
        let inst = base
            .instance(inst_id)
            .ok_or("demo placement instance missing")?
            .clone();
        let designator = inst.designator.clone();
        let physical = crate::instances::variants::fitted(&base, &inst)
            .physical
            .ok_or("demo instance has no fitted footprint")?;
        let fp_id = physical.footprint.id;
        let fp_rev = physical.footprint.revision;

        // Place pad 0 at exact asymmetric datum-frame coordinate (2.0, 1.0) mm
        // and pad 1 at (-1.5, 0.5) mm with datum at origin 0°.
        let pin0_local: Point = [2.0, 1.0];
        let pin1_local: Point = [-1.5, 0.5];
        {
            let fp = base
                .library
                .footprints
                .iter_mut()
                .find(|f| f.id == fp_id && f.revision == fp_rev)
                .ok_or("footprint not found in library")?;
            fp.definition.datum = Datum::default();
            assert!(fp.definition.pads.len() >= 2, "expected at least 2 pads");
            fp.definition.pads[0].position = PointNm::from_mm_f64_rounded(pin0_local)?;
            fp.definition.pads[1].position = PointNm::from_mm_f64_rounded(pin1_local)?;
        }

        let origin: Point = [10.0, 20.0];
        base.placements[0].position = PointNm::from_mm_f64_rounded(origin)?;

        let s2 = std::f64::consts::FRAC_1_SQRT_2; // sqrt(2) / 2
        // (side, sparksmith_ccw_deg, expected_odb_cw_deg, expected_mirror, hand_computed_pin0_board)
        let cases: [(Layer, f64, f64, bool, Point); 10] = [
            // Top (`N`): R_cw(360 - theta) * (2, 1) + (10, 20)
            (Layer::Top, 0.0, 0.0, false, [12.0, 21.0]),
            (
                Layer::Top,
                45.0,
                315.0,
                false,
                [10.0 + s2, 20.0 + 3.0 * s2],
            ),
            (Layer::Top, 90.0, 270.0, false, [9.0, 22.0]),
            (Layer::Top, 180.0, 180.0, false, [8.0, 19.0]),
            (Layer::Top, 270.0, 90.0, false, [11.0, 18.0]),
            // Bottom (`M`): F_x * R_cw(theta + 180) * (2, 1) + (10, 20)
            // equals Sparksmith R_ccw(theta) * F_y * (2, 1) + (10, 20).
            (Layer::Bottom, 0.0, 180.0, true, [12.0, 19.0]),
            (
                Layer::Bottom,
                45.0,
                225.0,
                true,
                [10.0 + 3.0 * s2, 20.0 + s2],
            ),
            (Layer::Bottom, 90.0, 270.0, true, [11.0, 22.0]),
            (Layer::Bottom, 180.0, 0.0, true, [8.0, 21.0]),
            (Layer::Bottom, 270.0, 90.0, true, [9.0, 18.0]),
        ];

        let opts = odb_only_options();
        for (side, ccw_deg, want_odb_rot, want_mirror, want_pin0) in cases {
            let mut project = base.clone();
            project.placements[0].layer = side;
            project.placements[0].rotation_mdeg = Angle::from_degrees_f64_rounded(ccw_deg)?;

            let snapshot = ProductionSnapshot::resolve(&project, None)?;
            let identity = Identity {
                name: snapshot.project().name.clone(),
                ..Identity::default()
            };
            let stem = fabrication::base_name(snapshot.project(), &opts)?;
            let odb_file = archive_file(snapshot.project(), &identity, &opts, &stem)?;
            let archive = fab_odb::parse_tgz(&odb_file.bytes)?;
            let pcb = archive.steps.get("pcb").ok_or("missing pcb step")?;

            let comps = match side {
                Layer::Top => &pcb.components_top,
                Layer::Bottom => &pcb.components_bot,
            };
            let comp = comps
                .iter()
                .find(|c| c.name == designator)
                .ok_or("missing component in ODB++ archive")?;

            assert_eq!(
                comp.mirror, want_mirror,
                "side={side:?} ccw={ccw_deg}: wrong mirror flag"
            );
            assert!(
                (comp.rotation - want_odb_rot).abs() < 1e-3,
                "side={side:?} ccw={ccw_deg}: got ODB rot {}, expected {want_odb_rot}",
                comp.rotation
            );

            // Apply true ODB++ v8.1 CMP transform to pin 0 and pin 1 and verify
            // exact agreement with hand-computed coordinates, TOP pins, and Sparksmith.
            let got_pin0 = odb_spec_cmp_apply(comp, pin0_local);
            assert!(
                (got_pin0[0] - want_pin0[0]).hypot(got_pin0[1] - want_pin0[1]) < 1e-5,
                "side={side:?} ccw={ccw_deg}: ODB CMP pin0 {got_pin0:?} != hand-computed {want_pin0:?}"
            );
            let placed = layout::placed_pads(&project);
            let ss_pin0 = placed[0].pad_transform().translate;
            let ss_pin1 = placed[1].pad_transform().translate;
            assert!(
                (got_pin0[0] - ss_pin0[0]).hypot(got_pin0[1] - ss_pin0[1]) < 1e-5,
                "side={side:?} ccw={ccw_deg}: ODB CMP pin0 {got_pin0:?} != Sparksmith {ss_pin0:?}"
            );
            let got_pin1 = odb_spec_cmp_apply(comp, pin1_local);
            assert!(
                (got_pin1[0] - ss_pin1[0]).hypot(got_pin1[1] - ss_pin1[1]) < 1e-5,
                "side={side:?} ccw={ccw_deg}: ODB CMP pin1 {got_pin1:?} != Sparksmith {ss_pin1:?}"
            );
            assert!(
                (comp.pins[0].x - want_pin0[0]).hypot(comp.pins[0].y - want_pin0[1]) < 1e-5,
                "side={side:?} ccw={ccw_deg}: TOP pin0 ({}, {}) != {want_pin0:?}",
                comp.pins[0].x,
                comp.pins[0].y
            );

            // Round-trip readback must pass cleanly.
            let pairs = vec![(odb_file.name.clone(), odb_file.bytes.clone())];
            let found = readback::check(
                &readback::Set {
                    snapshot: &snapshot,
                    options: &opts,
                    identity: &identity,
                    drawing: None,
                },
                &pairs,
                &mut |_| true,
            )?;
            assert!(
                found.is_empty(),
                "side={side:?} ccw={ccw_deg}: readback mismatches: {found:?}"
            );
        }
        Ok(())
    }

    /// CF-02: Regression test proving ODB++ `.drill` emits fixed v8.1 system
    /// OPTION indices (`0=plated`, `1=non_plated`, `2=via`) with no `&` text
    /// lookup entries even when an NPTH hole appears first (and when a via
    /// appears before a PTH pad), and readback verifies every hole's plating.
    #[test]
    fn cf02_odb_drill_option_indices_when_npth_appears_first() -> TestResult {
        let engine = Engine::demo()?;
        let mut project = engine.project().clone();
        project.board_size = PointNm::from_mm_f64_rounded([40.0, 40.0])?;
        project.tracks.clear();
        project.vias.clear();
        project.fills.clear();
        project.placements.truncate(1);
        project.placements[0].position = PointNm::from_mm_f64_rounded([15.0, 15.0])?;
        project.placements[0].rotation_mdeg = Angle::ZERO;
        project.placements[0].layer = Layer::Top;

        // 1. Direct `render_drill_layer` test with NPTH FIRST before PTH & Via.
        let mixed_holes = vec![
            DrillHole {
                feature: HoleFeature::Round {
                    at: [5.0, 5.0],
                    diameter: 3.2,
                },
                plated: false,
                function: drill::HoleFunction::Mechanical,
                fill: ViaFill::None,
                net: None,
                component: None,
                pad: None,
            },
            DrillHole {
                feature: HoleFeature::Round {
                    at: [10.0, 5.0],
                    diameter: 1.0,
                },
                plated: true,
                function: drill::HoleFunction::ComponentPin,
                fill: ViaFill::None,
                net: None,
                component: None,
                pad: None,
            },
            DrillHole {
                feature: HoleFeature::Round {
                    at: [15.0, 5.0],
                    diameter: 0.3,
                },
                plated: true,
                function: drill::HoleFunction::Via,
                fill: ViaFill::None,
                net: None,
                component: None,
                pad: None,
            },
        ];
        let npth_text = render_drill_layer(&project, &mixed_holes, false)?;
        assert!(
            !npth_text.lines().any(|l| l.starts_with('&')),
            "NPTH drill features must not emit & text lookup table:\n{npth_text}"
        );
        assert!(npth_text.contains("@0 .drill\n"));
        assert!(
            npth_text
                .lines()
                .any(|l| l.starts_with("P 5.000000 5.000000 ") && l.ends_with(";0=1")),
            "NPTH hole must use fixed option index 1 (non_plated):\n{npth_text}"
        );

        let pth_text = render_drill_layer(&project, &mixed_holes, true)?;
        assert!(
            !pth_text.lines().any(|l| l.starts_with('&')),
            "PTH drill features must not emit & text lookup table:\n{pth_text}"
        );
        assert!(
            pth_text
                .lines()
                .any(|l| l.starts_with("P 10.000000 5.000000 ") && l.ends_with(";0=0")),
            "PTH hole must use fixed option index 0 (plated):\n{pth_text}"
        );
        assert!(
            pth_text
                .lines()
                .any(|l| l.starts_with("P 15.000000 5.000000 ") && l.ends_with(";0=2")),
            "Via hole must use fixed option index 2 (via):\n{pth_text}"
        );

        // Also test via-first ordering in `drill_pth` (the exact CF-02 failure mode
        // where via previously got index 0 and PTH got index 1 = non_plated).
        let via_first = vec![mixed_holes[2].clone(), mixed_holes[1].clone()];
        let via_first_text = render_drill_layer(&project, &via_first, true)?;
        assert!(!via_first_text.lines().any(|l| l.starts_with('&')));
        assert!(
            via_first_text
                .lines()
                .any(|l| l.starts_with("P 15.000000 5.000000 ") && l.ends_with(";0=2")),
            "Via appearing first must still use option index 2:\n{via_first_text}"
        );
        assert!(
            via_first_text
                .lines()
                .any(|l| l.starts_with("P 10.000000 5.000000 ") && l.ends_with(";0=0")),
            "PTH appearing after via must still use option index 0:\n{via_first_text}"
        );

        // 2. Full project archive test: NPTH pad first in footprint, followed by
        //    PTH pad, plus a board via.
        let inst_id = project.placements[0].instance;
        let inst = project
            .instance(inst_id)
            .ok_or("missing demo instance")?
            .clone();
        let physical = crate::instances::variants::fitted(&project, &inst)
            .physical
            .ok_or("missing demo footprint")?;
        let fp_id = physical.footprint.id;
        let fp_rev = physical.footprint.revision;
        {
            let fp = project
                .library
                .footprints
                .iter_mut()
                .find(|f| f.id == fp_id && f.revision == fp_rev)
                .ok_or("footprint not found")?;
            fp.definition.datum = Datum::default();
            // Convert pad 0 into a plated through-hole pad.
            fp.definition.pads[0].kind = PadKind::PlatedThrough;
            fp.definition.pads[0].position = PointNm::from_mm_f64_rounded([-2.0, 0.0])?;
            fp.definition.pads[0].shape = PadShape::Circle {
                diameter_nm: Nm::from_mm_f64_rounded(1.6)?,
            };
            fp.definition.pads[0].hole = Some(Hole::round_mm(0.8, true)?);
            fp.definition.pads[0].paste = PasteRule::None;

            // Insert an NPTH pad FIRST (index 0) before the PTH pad!
            let npth_pad = Pad {
                id: PadId(99),
                kind: PadKind::NonPlatedHole,
                fiducial_role: None,
                terminal: None,
                number: "MH1".into(),
                position: PointNm::from_mm_f64_rounded([0.0, 3.0])?,
                rotation_mdeg: Angle::ZERO,
                side: PadSide::Top,
                shape: PadShape::Circle {
                    diameter_nm: Nm::from_mm_f64_rounded(2.2)?,
                },
                hole: Some(Hole::round_mm(1.6, false)?),
                mask: MaskRule::Inherit,
                paste: PasteRule::None,
                vias: Vec::new(),
            };
            fp.definition.pads.insert(0, npth_pad);
            fp.definition.next_local = fp.definition.next_local.max(100);
        }
        let net_id = project.nets.first().ok_or("missing demo net")?.id;
        let via_id = project.next_id;
        project.next_id += 1;
        project.vias.push(Via {
            id: via_id,
            net: net_id,
            position: PointNm::from_mm_f64_rounded([25.0, 15.0])?,
            drill_nm: Nm::from_mm_f64_rounded(0.3)?,
            diameter_nm: Nm::from_mm_f64_rounded(0.6)?,
            span: ViaSpan::Through,
            tenting: ViaTenting::None,
            fill: ViaFill::None,
            backdrill: None,
            locked: false,
        });

        let opts = odb_only_options();
        let snapshot = ProductionSnapshot::resolve(&project, None)?;
        let identity = Identity {
            name: snapshot.project().name.clone(),
            ..Identity::default()
        };
        let stem = fabrication::base_name(snapshot.project(), &opts)?;
        let odb_file = archive_file(snapshot.project(), &identity, &opts, &stem)?;
        let archive = fab_odb::parse_tgz(&odb_file.bytes)?;
        let pcb = archive.steps.get("pcb").ok_or("missing pcb step")?;

        let lyr_pth = pcb.layers.get("drill_pth").ok_or("missing drill_pth")?;
        assert!(
            lyr_pth.attr_texts.is_empty(),
            "drill_pth must have empty attr_texts: {:?}",
            lyr_pth.attr_texts
        );
        let pth_opts: BTreeSet<&str> = lyr_pth
            .features
            .iter()
            .filter_map(|f| f.attrs().get(".drill").map(String::as_str))
            .collect();
        assert_eq!(pth_opts, BTreeSet::from(["0", "2"]));

        let lyr_npth = pcb.layers.get("drill_npth").ok_or("missing drill_npth")?;
        assert!(
            lyr_npth.attr_texts.is_empty(),
            "drill_npth must have empty attr_texts: {:?}",
            lyr_npth.attr_texts
        );
        let npth_opts: BTreeSet<&str> = lyr_npth
            .features
            .iter()
            .filter_map(|f| f.attrs().get(".drill").map(String::as_str))
            .collect();
        assert_eq!(npth_opts, BTreeSet::from(["1"]));

        let pairs = vec![(odb_file.name.clone(), odb_file.bytes.clone())];
        let found = readback::check(
            &readback::Set {
                snapshot: &snapshot,
                options: &opts,
                identity: &identity,
                drawing: None,
            },
            &pairs,
            &mut |_| true,
        )?;
        assert!(found.is_empty(), "readback mismatches: {found:?}");
        Ok(())
    }

    /// CF-06: Verify `write_polygon_contour` normalizes island contours to
    /// clockwise (`I`) and hole contours to counter-clockwise (`H`).
    #[test]
    fn cf06_polygon_contour_winding_is_cw_for_islands_and_ccw_for_holes() {
        let ccw_square = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
        let cw_square = [[0.0, 0.0], [0.0, 10.0], [10.0, 10.0], [10.0, 0.0]];

        let parse_ring = |s: &str| -> Vec<Point> {
            s.lines()
                .filter_map(|l| {
                    let parts: Vec<&str> = l.split_whitespace().collect();
                    match parts.first().copied() {
                        Some("OB" | "OS") if parts.len() >= 3 => {
                            Some([parts[1].parse().unwrap_or(0.0), parts[2].parse().unwrap_or(0.0)])
                        }
                        _ => None,
                    }
                })
                .collect()
        };

        for input in [ccw_square, cw_square] {
            let mut island_out = String::new();
            write_polygon_contour(&mut island_out, true, &input);
            let ring = parse_ring(&island_out);
            assert!(
                ring_signed_area2(&ring) < 0.0,
                "island must be clockwise:\n{island_out}"
            );

            let mut hole_out = String::new();
            write_polygon_contour(&mut hole_out, false, &input);
            let ring = parse_ring(&hole_out);
            assert!(
                ring_signed_area2(&ring) > 0.0,
                "hole must be counter-clockwise:\n{hole_out}"
            );
        }
    }
}
