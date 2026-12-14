//! The Gerber job file (`.gbrjob`), from Ucamco's public Gerber Job File
//! format: JSON with the generating software, the release identity, board
//! size, layer count, thickness and finish, the outer-layer design rules,
//! every file with its file function and polarity, and the material
//! stackup top to bottom. Keys are written in sorted order, so the same
//! design gives the same bytes.
use super::snapshot::Identity;
use super::{FabFile, FabricationOptions, FileGroup};
use crate::diagnostics::Result;
use crate::model::{DielectricKind, MaskColour, PadFinish, Project, SilkscreenColour};
use crate::rules::CopperObject;
use serde_json::{Value, json};

/// 6 decimals: sums of layer thicknesses print without binary noise.
fn mm(v: f64) -> Value {
    json!((v * 1e6).round() / 1e6)
}

/// The job file's finish name.
pub fn finish(finish: PadFinish) -> &'static str {
    match finish {
        PadFinish::Enig => "ENIG",
        PadFinish::Hasl => "HAL SnPb",
        PadFinish::LeadFreeHasl => "HAL lead-free",
        PadFinish::Osp => "OSP",
        PadFinish::ImmersionSilver => "Immersion Silver",
    }
}

fn mask_colour(c: MaskColour) -> &'static str {
    match c {
        MaskColour::Green => "Green",
        MaskColour::Blue => "Blue",
        MaskColour::Red => "Red",
        MaskColour::Purple => "Purple",
        MaskColour::Yellow => "Yellow",
        MaskColour::Black => "Black",
        MaskColour::White => "White",
        MaskColour::Clear => "Clear",
    }
}

fn legend_colour(c: SilkscreenColour) -> &'static str {
    match c {
        SilkscreenColour::White => "White",
        SilkscreenColour::Black => "Black",
        SilkscreenColour::Yellow => "Yellow",
    }
}

/// The file function and polarity a file declares in its own attributes
/// (`%TF.FileFunction,…*%` or `; #@! TF.FileFunction,…`).
fn declared(file: &FabFile) -> Option<(String, String)> {
    let text = std::str::from_utf8(&file.bytes).ok()?;
    let mut function = None;
    let mut polarity = None;
    for line in text.lines().take(64) {
        let line = line
            .trim_start_matches("; #@! ")
            .trim_start_matches('%')
            .trim_end_matches('%')
            .trim_end_matches('*');
        if let Some(v) = line.strip_prefix("TF.FileFunction,") {
            function = Some(v.to_string());
        } else if let Some(v) = line.strip_prefix("TF.FilePolarity,") {
            polarity = Some(v.to_string());
        }
    }
    Some((function?, polarity.unwrap_or_else(|| "Positive".into())))
}

/// The `.gbrjob` describing the Gerber and drill files among `files`.
pub fn file(
    project: &Project,
    identity: &Identity,
    options: &FabricationOptions,
    stem: &str,
    files: &[FabFile],
) -> Result<FabFile> {
    let size = match &project.production.panel {
        Some(spec) => {
            let resolved = super::panel::ResolvedPanel::resolve(project, spec)?;
            [
                resolved.panel_bounds.width(),
                resolved.panel_bounds.height(),
            ]
        }
        None => project.board().bounds().size(),
    };
    let stackup = &project.stackup;
    let rules = project.rules.effective();
    let c = &rules.copper.clearance;
    let mut header = json!({
        "GenerationSoftware": {
            "Vendor": crate::product::NAME,
            "Application": crate::product::NAME,
            "Version": env!("CARGO_PKG_VERSION"),
        },
    });
    if let (Some(date), Some(h)) = (&options.creation_date, header.as_object_mut()) {
        h.insert("CreationDate".into(), json!(date));
    }
    let files_attributes: Vec<Value> = files
        .iter()
        .filter(|f| matches!(f.group, FileGroup::Gerber | FileGroup::Drill))
        .filter_map(|f| {
            let (function, polarity) = declared(f)?;
            Some(json!({
                "Path": f.name,
                "FileFunction": function,
                "FilePolarity": polarity,
            }))
        })
        .collect();
    let fab = &project.fabrication;
    let mut materials = Vec::new();
    if stackup.silkscreen_top {
        materials.push(json!({"Type": "Legend", "Name": "Top legend", "Color": legend_colour(fab.silkscreen_colour)}));
    }
    if stackup.mask_top {
        materials.push(json!({"Type": "SolderMask", "Name": "Top solder mask", "Color": mask_colour(fab.mask_colour), "Thickness": mm(stackup.mask_nm.to_mm_f64())}));
    }
    let layers = stackup.layers();
    for (i, layer) in layers.iter().enumerate() {
        if let Some(foil) = stackup.copper.get(i) {
            materials.push(json!({
                "Type": "Copper",
                "Name": format!("{} copper", layer.name()),
                "Thickness": mm(foil.thickness_mm()),
            }));
        }
        if let Some(d) = stackup.dielectrics.get(i) {
            let kind_name = match d.kind {
                DielectricKind::Core => "Core",
                DielectricKind::Prepreg => "Prepreg",
                DielectricKind::FlexCore => "Flex core",
                DielectricKind::Coverlay => "Coverlay",
                DielectricKind::Adhesive => "Adhesive",
                DielectricKind::Stiffener => "Stiffener",
            };
            let mut row = json!({
                "Type": "Dielectric",
                "Name": format!("{kind_name} {}", i + 1),
                "Material": "FR4",
                "Thickness": mm(d.thickness_mm()),
            });
            // The glass, and the fabricator's stackup the layer is of.
            let glass = d.glass.designation().map(|g| format!("{g} glass"));
            let picked = stackup.picked().map(|p| format!("stackup {}", p.name));
            let notes: Vec<String> = glass.into_iter().chain(picked).collect();
            if let (false, Some(row)) = (notes.is_empty(), row.as_object_mut()) {
                row.insert("Notes".into(), json!(notes.join(", ")));
            }
            materials.push(row);
        }
    }
    if stackup.mask_bottom {
        materials.push(json!({"Type": "SolderMask", "Name": "Bottom solder mask", "Color": mask_colour(fab.mask_colour), "Thickness": mm(stackup.mask_nm.to_mm_f64())}));
    }
    if stackup.silkscreen_bottom {
        materials.push(json!({"Type": "Legend", "Name": "Bottom legend", "Color": legend_colour(fab.silkscreen_colour)}));
    }
    let mut job = json!({
        "Header": header,
        "GeneralSpecs": {
            "ProjectId": {
                "Name": identity.name,
                "GUID": identity.guid,
                "Revision": identity.revision,
            },
            "Size": {"X": mm(size[0]), "Y": mm(size[1])},
            "LayerNumber": layers.len(),
            "BoardThickness": mm(stackup.thickness_mm()),
            "Finish": finish(fab.pad_finish),
        },
        "DesignRules": [{
            "Layers": "Outer",
            "PadToPad": mm(c.get(CopperObject::Pad, CopperObject::Pad)),
            "PadToTrack": mm(c.get(CopperObject::Pad, CopperObject::Track)),
            "TrackToTrack": mm(c.get(CopperObject::Track, CopperObject::Track)),
            "TrackToRegion": mm(c.get(CopperObject::Track, CopperObject::Fill)),
            "RegionToRegion": mm(c.get(CopperObject::Fill, CopperObject::Fill)),
            "MinLineWidth": mm(rules.copper.track_width_min_nm.to_mm_f64()),
        }],
        "FilesAttributes": files_attributes,
        "MaterialStackup": materials,
    });
    // "This via protection types present": the IPC-4761 types the drill
    // tools carry; left out when none does.
    let protection: std::collections::BTreeSet<&str> = project
        .vias
        .iter()
        .filter_map(|v| v.fill.ipc_4761())
        .collect();
    if !protection.is_empty() {
        job["GeneralSpecs"]["ViaProtection"] = json!(protection);
    }
    let mut bytes = serde_json::to_vec_pretty(&job)?;
    bytes.push(b'\n');
    Ok(FabFile {
        name: format!("{stem}.gbrjob"),
        group: FileGroup::Job,
        description: "Gerber job file (stackup, thickness, finish, layer order)".into(),
        bytes,
    })
}
