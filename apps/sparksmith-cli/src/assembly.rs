//! `assembly check|bom|export-3d ASSEMBLY.sparksmith-asm.json`: multi-board
//! parametric assembly verification, cross-board ERC, 3D collision/clearance
//! checking, unified multi-board BOM + FFC/harness cut-list generation, and
//! 3D `.glb` / native SolidCraft `.sc` export.
use super::{Result, print};
use serde_json::json;
use sparksmith_assembly::{
    AssemblyConnection, AssemblyMaterialKind, AssemblyMeshPart, AssemblySpec, BoardSourceRef,
    CableHarnessInput, HarnessWire, ResolvedAssembly, ResolvedHarness, bom,
    build_unified_bom_with_solver, check_assembly_with_solver, collect_assembly_mesh_parts,
    resolve_all_interconnects,
};
use sparksmith_core::format::EditorFile;
use sparksmith_core::geometry::Transform3;
use sparksmith_core::model::Project;
use sparksmith_core::product::SHORT_NAME as CLI;
use sparksmith_core::units::Nm;
use sparksmith_solidcraft::SolidCraftAssemblySolver;
use sparksmith_solidcraft::export::{
    AssemblyFlexBend, AssemblyGlbBoard, AssemblyGlbMeshPart, AssemblyGlbScene, WireHarnessScSpec,
    export_assembly_glb, export_wire_harness_sc,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The usage lines.
pub const USAGE: &str = "assembly check FILE.sparksmith-asm.json [--min-clearance-mm MM]
                                   solve 3D parametric mates, FFC contact-side pin maps,
                                   cross-board ERC, and 3D collision/clearance checks
  assembly bom FILE.sparksmith-asm.json [--out-dir DIR]
                                   roll up unified multi-board BOM, FFC ribbons, and wire
                                   harness cut-list (writes CSVs when --out-dir is given)
  assembly export-3d FILE.sparksmith-asm.json --out OUT.(glb|sc) [--harness-sc OUT.sc]
                                   export a solved multi-board assembly to binary glTF 2.0
                                   (.glb) and/or native SolidCraft (.sc) wire-harness routes";

/// Dispatch `assembly <subcommand> ...`.
pub fn run(args: &[String]) -> Result<()> {
    match args {
        [sub, rest @ ..] if sub == "check" => run_check(rest),
        [sub, rest @ ..] if sub == "bom" => run_bom(rest),
        [sub, rest @ ..] if sub == "export-3d" => run_export_3d(rest),
        _ => Err(format!("usage: {CLI} {USAGE}").into()),
    }
}

/// Load a `.sparksmith-asm.json` manifest and all its referenced child `.sparksmith` files.
pub fn load_assembly_and_editor_files(
    asm_path: &Path,
) -> Result<(AssemblySpec, BTreeMap<String, EditorFile>)> {
    let bytes = std::fs::read(asm_path)
        .map_err(|e| format!("cannot read assembly '{}': {e}", asm_path.display()))?;
    let spec: AssemblySpec = serde_json::from_slice(&bytes)
        .map_err(|e| format!("invalid assembly manifest '{}': {e}", asm_path.display()))?;
    spec.validate()?;

    let base_dir = asm_path.parent().unwrap_or_else(|| Path::new("."));
    let mut files = BTreeMap::new();
    for entry in &spec.boards {
        let full: PathBuf = match entry.source_ref() {
            Some(BoardSourceRef::ExternalProject { project_path, .. }) => {
                let p = Path::new(project_path);
                if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    base_dir.join(p)
                }
            }
            Some(BoardSourceRef::ContainerBoard { board_id }) => {
                return Err(format!(
                    "board '{}' references in-container board 'boards/{board_id}' without an external project_path; open the containing .sparksmith archive directly",
                    entry.id
                )
                .into());
            }
            None => {
                return Err(
                    format!("board '{}' has neither project_path nor board_id", entry.id).into(),
                );
            }
        };
        let editor_file = sparksmith_io::persistence::read_project(&full).map_err(|e| {
            format!(
                "cannot load board '{}' from '{}': {e}",
                entry.id,
                full.display()
            )
        })?;
        files.insert(entry.id.clone(), editor_file);
    }
    Ok((spec, files))
}

/// Load a `.sparksmith-asm.json` manifest and all its referenced child `.sparksmith` projects.
pub fn load_assembly_and_projects(
    asm_path: &Path,
) -> Result<(AssemblySpec, BTreeMap<String, Project>)> {
    let (spec, files) = load_assembly_and_editor_files(asm_path)?;
    let projects = files.into_iter().map(|(k, v)| (k, v.project)).collect();
    Ok((spec, projects))
}

fn run_check(args: &[String]) -> Result<()> {
    let [asm_arg, rest @ ..] = args else {
        return Err(format!(
            "usage: {CLI} assembly check FILE.sparksmith-asm.json [--min-clearance-mm MM]"
        )
        .into());
    };
    let mut min_clearance_mm: Option<f64> = None;
    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--min-clearance-mm" => {
                let raw = flags
                    .next()
                    .ok_or("--min-clearance-mm requires a numeric value in mm")?;
                let val: f64 = raw
                    .parse()
                    .map_err(|_| format!("invalid --min-clearance-mm value '{raw}'"))?;
                if !val.is_finite() || val < 0.0 {
                    return Err("--min-clearance-mm must be a non-negative finite number".into());
                }
                min_clearance_mm = Some(val);
            }
            other => return Err(format!("unknown option '{other}'").into()),
        }
    }

    let (mut spec, projects) = load_assembly_and_projects(Path::new(asm_arg))?;
    if let Some(mm) = min_clearance_mm {
        spec.min_clearance_nm = Some(Nm::from_mm_f64_rounded(mm)?);
    }
    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();
    let report = check_assembly_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
    let passed = report.passed();
    print(&json!({
        "passed": passed,
        "errors": report.errors().count(),
        "warnings": report.warnings().count(),
        "report": report,
    }))?;
    if !passed {
        return Err(format!(
            "assembly check failed with {} error(s)",
            report.errors().count()
        )
        .into());
    }
    Ok(())
}

fn run_bom(args: &[String]) -> Result<()> {
    let [asm_arg, rest @ ..] = args else {
        return Err(
            format!("usage: {CLI} assembly bom FILE.sparksmith-asm.json [--out-dir DIR]").into(),
        );
    };
    let mut out_dir: Option<PathBuf> = None;
    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--out-dir" => {
                let dir = flags.next().ok_or("--out-dir requires a directory path")?;
                out_dir = Some(PathBuf::from(dir));
            }
            other => return Err(format!("unknown option '{other}'").into()),
        }
    }

    let (spec, projects) = load_assembly_and_projects(Path::new(asm_arg))?;
    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();
    let unified = build_unified_bom_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;

    let mut written = Vec::new();
    if let Some(dir) = out_dir {
        std::fs::create_dir_all(&dir)?;
        let bom_path = dir.join("unified-bom.csv");
        std::fs::write(&bom_path, bom::unified_bom_csv(&unified))?;
        written.push(bom_path.display().to_string());
        if !unified.harness_wires.is_empty() {
            let cut_path = dir.join("harness-cut-list.csv");
            std::fs::write(&cut_path, bom::harness_cut_list_csv(&unified))?;
            written.push(cut_path.display().to_string());
        }
    }

    print(&json!({
        "assembly": unified.assembly_name,
        "line_count": unified.lines.len(),
        "ffc_count": unified.ffc_ribbons.len(),
        "harness_wire_count": unified.harness_wires.len(),
        "written_files": written,
        "bom": unified,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Export3dFormat {
    Glb,
    Sc,
}

fn classify_3d_output(path: &Path) -> Result<Export3dFormat> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("glb") => Ok(Export3dFormat::Glb),
        Some("sc" | "solidcraft") => Ok(Export3dFormat::Sc),
        _ => Err(format!(
            "unsupported --out extension '{}'; expected .glb or .sc",
            path.display()
        )
        .into()),
    }
}

fn transform3_to_mat4(t: &Transform3) -> [[f64; 4]; 4] {
    let r = t.rotation;
    let p = t.translation;
    [
        [r[0][0], r[0][1], r[0][2], p[0]],
        [r[1][0], r[1][1], r[1][2], p[1]],
        [r[2][0], r[2][1], r[2][2], p[2]],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

fn material_pbr(material: &AssemblyMaterialKind) -> ([f32; 4], f32, f32, f32, &'static str) {
    match material {
        AssemblyMaterialKind::KaptonPolyimide => ([0.78, 0.44, 0.06, 0.92], 0.0, 0.28, 0.65, "ffc"),
        AssemblyMaterialKind::CopperTrace => ([0.78, 0.48, 0.28, 1.0], 0.90, 0.25, 0.0, "ffc"),
        AssemblyMaterialKind::GoldContact => ([0.95, 0.78, 0.26, 1.0], 0.95, 0.18, 0.0, "ffc"),
        AssemblyMaterialKind::Stiffener => ([0.20, 0.24, 0.28, 1.0], 0.10, 0.55, 0.0, "stiffener"),
        AssemblyMaterialKind::WireInsulation { color } => {
            (wire_color_rgba(color), 0.0, 0.42, 0.15, "harness")
        }
        AssemblyMaterialKind::ConnectorBody => ([0.14, 0.14, 0.16, 1.0], 0.0, 0.45, 0.10, "b2b"),
        AssemblyMaterialKind::PinMetal => ([0.84, 0.85, 0.87, 1.0], 0.92, 0.22, 0.0, "b2b"),
    }
}

fn wire_color_rgba(color: &str) -> [f32; 4] {
    match color.trim().to_ascii_lowercase().as_str() {
        "red" => [0.76, 0.14, 0.12, 1.0],
        "black" => [0.10, 0.10, 0.11, 1.0],
        "white" => [0.90, 0.90, 0.90, 1.0],
        "green" => [0.14, 0.58, 0.24, 1.0],
        "blue" => [0.12, 0.34, 0.74, 1.0],
        "yellow" => [0.88, 0.76, 0.14, 1.0],
        "orange" => [0.88, 0.42, 0.10, 1.0],
        "brown" => [0.42, 0.24, 0.12, 1.0],
        "purple" | "violet" => [0.48, 0.20, 0.66, 1.0],
        "gray" | "grey" => [0.48, 0.50, 0.52, 1.0],
        _ => [0.22, 0.24, 0.28, 1.0],
    }
}

fn map_mesh_part_to_glb(part: &AssemblyMeshPart, index: usize) -> AssemblyGlbMeshPart {
    let (base_color, metallic, roughness, clearcoat, role) = material_pbr(&part.material);
    let clean_id: String = part
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let id = if clean_id.trim_matches('_').is_empty() {
        format!("part_{index}")
    } else {
        clean_id
    };
    let positions_mm = part
        .positions_mm
        .iter()
        .map(|&[x, y, z]| [x as f32, y as f32, z as f32])
        .collect();
    let normals = part
        .normals
        .iter()
        .map(|&[x, y, z]| [x as f32, y as f32, z as f32])
        .collect();
    let mut indices = Vec::with_capacity(part.triangles.len() * 3);
    for &[a, b, c] in &part.triangles {
        indices.push(a);
        indices.push(b);
        indices.push(c);
    }
    AssemblyGlbMeshPart {
        id,
        label: part.name.clone(),
        kind: "ic".into(),
        role: role.into(),
        default_opacity: 1.0,
        explode_axis_mm: [0.0, 0.0, 1.0],
        explode_distance_mm: 15.0,
        base_color,
        metallic,
        roughness,
        clearcoat,
        positions_mm,
        normals,
        indices,
    }
}

fn estimate_bundle_diameter_mm(wires: &[HarnessWire]) -> f64 {
    let wire_count = wires.len().max(1);
    let max_wire_r = wires
        .iter()
        .map(|w| {
            let bare_dia = 0.127 * 92.0_f64.powf((36.0 - f64::from(w.awg)) / 39.0);
            let bare_r = bare_dia * 0.5;
            match w.conductor_kind {
                sparksmith_assembly::ConductorKind::DiscreteWire => {
                    (bare_r * 1.65).clamp(0.25, 2.5)
                }
                sparksmith_assembly::ConductorKind::TwistedPair => (bare_r * 1.55).clamp(0.25, 2.2),
                sparksmith_assembly::ConductorKind::CoaxialShielded => {
                    (bare_r * 2.40).clamp(0.45, 3.5)
                }
            }
        })
        .fold(0.5_f64, f64::max);
    let radius = max_wire_r * (1.8 + (wire_count as f64).sqrt() * 0.65);
    (radius * 2.0).max(1.0)
}

fn collect_wire_harness_sc_specs(
    spec: &AssemblySpec,
    resolved: &ResolvedAssembly,
    projects: &BTreeMap<String, &Project>,
) -> Result<Vec<WireHarnessScSpec>> {
    let mut specs = Vec::new();
    for conn in &spec.connections {
        let AssemblyConnection::CableHarness {
            id,
            name,
            wires,
            waypoints_nm,
            extra_termination_length_nm,
            sleeve,
            ..
        } = conn
        else {
            continue;
        };
        let resolved_harness = ResolvedHarness::resolve(
            CableHarnessInput {
                id,
                name,
                wires,
                waypoints_nm,
                extra_termination_length_nm: *extra_termination_length_nm,
                sleeve: sleeve.as_deref(),
            },
            resolved,
            projects,
        )?;
        let trunk_wps: Vec<[f64; 3]> = waypoints_nm
            .iter()
            .map(|p| [p[0].to_mm_f64(), p[1].to_mm_f64(), p[2].to_mm_f64()])
            .collect();
        let waypoints_mm = if let Some(first_wire) = resolved_harness.wires.first() {
            if trunk_wps.is_empty() {
                first_wire.path_mm.clone()
            } else {
                let mut pts = Vec::with_capacity(trunk_wps.len() + 2);
                if let Some(&start) = first_wire.path_mm.first() {
                    pts.push(start);
                }
                pts.extend(trunk_wps);
                if let Some(&end) = first_wire.path_mm.last() {
                    pts.push(end);
                }
                pts
            }
        } else {
            trunk_wps
        };
        if waypoints_mm.len() < 2 {
            continue;
        }
        specs.push(WireHarnessScSpec {
            id: id.clone(),
            label: name.clone(),
            waypoints_mm,
            bundle_diameter_mm: estimate_bundle_diameter_mm(wires),
        });
    }
    Ok(specs)
}

fn write_harness_sc(name: &str, specs: &[WireHarnessScSpec], out_path: &Path) -> Result<u64> {
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let out_str = out_path
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 output path '{}'", out_path.display()))?;
    let native = export_wire_harness_sc(name, specs)?;
    native.save_new(sparksmith_automation::native_files::new_file(out_str))?;
    Ok(std::fs::metadata(out_path)?.len())
}

fn run_export_3d(args: &[String]) -> Result<()> {
    let [asm_arg, rest @ ..] = args else {
        return Err(format!(
            "usage: {CLI} assembly export-3d FILE.sparksmith-asm.json --out OUT.(glb|sc) [--harness-sc OUT.sc]"
        )
        .into());
    };
    let mut out_path: Option<PathBuf> = None;
    let mut harness_sc_path: Option<PathBuf> = None;
    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--out" => {
                let raw = flags.next().ok_or("--out requires an output file path")?;
                out_path = Some(PathBuf::from(raw));
            }
            "--harness-sc" => {
                let raw = flags
                    .next()
                    .ok_or("--harness-sc requires a .sc output file path")?;
                harness_sc_path = Some(PathBuf::from(raw));
            }
            other => return Err(format!("unknown option '{other}'").into()),
        }
    }
    let out_path = out_path.ok_or_else(|| {
        format!(
            "--out OUT.(glb|sc) is required; usage: {CLI} assembly export-3d FILE.sparksmith-asm.json --out OUT.(glb|sc) [--harness-sc OUT.sc]"
        )
    })?;
    let format = classify_3d_output(&out_path)?;

    let (spec, projects) = load_assembly_and_projects(Path::new(asm_arg))?;
    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();
    let resolved = ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
    let resolved_interconnects = resolve_all_interconnects(&spec, &resolved, &refs)?;
    let mesh_parts = collect_assembly_mesh_parts(&spec, &resolved, &resolved_interconnects);
    let harness_specs = collect_wire_harness_sc_specs(&spec, &resolved, &refs)?;

    let (out_bytes, parts_count) = match format {
        Export3dFormat::Glb => {
            let mut boards = Vec::with_capacity(spec.boards.len());
            for (idx, entry) in spec.boards.iter().enumerate() {
                let project = refs
                    .get(&entry.id)
                    .copied()
                    .ok_or_else(|| format!("missing loaded board '{}'", entry.id))?;
                let rb = resolved
                    .boards
                    .get(&entry.id)
                    .ok_or_else(|| format!("missing solved transform for board '{}'", entry.id))?;
                let flex_bends = rb
                    .effective_bends
                    .iter()
                    .map(|b| AssemblyFlexBend {
                        axis_origin_mm: [
                            b.axis_origin_nm[0].to_mm_f64(),
                            b.axis_origin_nm[1].to_mm_f64(),
                        ],
                        axis_dir_deg: b.axis_dir_mdeg.to_degrees_f64(),
                        bend_radius_mm: b.bend_radius_nm.to_mm_f64(),
                        bend_angle_deg: b.bend_angle_mdeg.to_degrees_f64(),
                    })
                    .collect();
                boards.push(AssemblyGlbBoard {
                    id: entry.id.clone(),
                    label: entry.title.clone().unwrap_or_else(|| entry.id.clone()),
                    project,
                    transform_mm: transform3_to_mat4(&rb.transform),
                    explode_axis_mm: [0.0, 0.0, 1.0],
                    explode_distance_mm: (idx as f64) * 15.0,
                    flex_bends,
                });
            }
            let glb_parts: Vec<AssemblyGlbMeshPart> = mesh_parts
                .iter()
                .enumerate()
                .map(|(i, p)| map_mesh_part_to_glb(p, i))
                .collect();
            let parts_count = glb_parts.len();
            let scene = AssemblyGlbScene {
                boards,
                parts: glb_parts,
            };
            let glb_bytes = export_assembly_glb(&scene)?;
            if let Some(parent) = out_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            sparksmith_io::persistence::atomic_write(&out_path, &glb_bytes)?;
            (glb_bytes.len() as u64, parts_count)
        }
        Export3dFormat::Sc => {
            let bytes = write_harness_sc(&spec.name, &harness_specs, &out_path)?;
            (bytes, harness_specs.len())
        }
    };

    let mut summary = json!({
        "assembly": spec.name,
        "output": out_path.display().to_string(),
        "bytes": out_bytes,
        "boards": spec.boards.len(),
        "parts": parts_count,
    });
    if let Some(harness_out) = harness_sc_path {
        let harness_bytes = write_harness_sc(&spec.name, &harness_specs, &harness_out)?;
        summary["harness_sc"] = json!(harness_out.display().to_string());
        summary["harness_sc_bytes"] = json!(harness_bytes);
        summary["harnesses"] = json!(harness_specs.len());
    }
    print(&summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assembly::{
        BoardEntry, BoardSubstrate, ConductorKind, HarnessWire, PortRef, TransformSpec,
    };
    use sparksmith_core::Engine;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};
    use sparksmith_core::library::port::{
        EntryOrientation, Keying, MatingPort, PortContact, PortFrame, PortGender, PortInterface,
        PortOrigin,
    };
    use sparksmith_core::units::{Angle, PointNm};

    fn attach_wtb_port(proj: &mut Project) -> Result<(String, String)> {
        let inst = proj.instances.first().ok_or("demo instance")?.clone();
        let resolved = sparksmith_core::instances::resolve(&proj.library, &inst)?;
        let phys = resolved.physical.ok_or("physical package")?;
        let pkg_id = phys.package.id;
        let pad_name = phys
            .footprint
            .definition
            .pads
            .first()
            .map(|p| p.number.clone())
            .unwrap_or_else(|| "1".into());
        if let Some(pkg) = proj.library.packages.iter_mut().find(|p| p.id == pkg_id) {
            let t1 = pkg
                .definition
                .terminals
                .first()
                .ok_or("package terminal")?
                .id;
            pkg.definition.ports.push(MatingPort {
                name: "mating".into(),
                frame: PortFrame {
                    origin_nm: [Nm::ZERO, Nm::ZERO, Nm::new(3_000_000)?],
                    mating_axis: [0.0, 0.0, 1.0],
                    index_axis: [1.0, 0.0, 0.0],
                },
                interface: PortInterface::WireToBoard {
                    family: "jst-sh".into(),
                    pitch_nm: Nm::new(1_000_000)?,
                    positions: 1,
                    gender: PortGender::Male,
                    entry: EntryOrientation::Vertical,
                },
                keying: Keying::Polarized,
                engagement_nm: Nm::ZERO,
                keepout: None,
                contacts: vec![PortContact {
                    index: 1,
                    terminal: t1,
                    position_nm: [Nm::ZERO, Nm::ZERO, Nm::new(3_000_000)?],
                    contact_side: None,
                }],
                external: false,
                origin: PortOrigin::Authored,
            });
        }
        Ok((inst.designator, pad_name))
    }

    fn write_two_board_assembly(dir: &Path) -> Result<PathBuf> {
        let p1 = dir.join("main.sparksmith");
        let p2 = dir.join("ui.sparksmith");
        let asm_path = dir.join("rig.sparksmith-asm.json");

        let mut e1 = Engine::demo()?.project().clone();
        e1.board_size = PointNm::from_mm_f64_rounded([50.0, 40.0])?;
        let mut e2 = Engine::demo()?.project().clone();
        e2.board_size = PointNm::from_mm_f64_rounded([35.0, 25.0])?;

        let (c1, pin1) = attach_wtb_port(&mut e1)?;
        let (c2, pin2) = attach_wtb_port(&mut e2)?;

        sparksmith_io::persistence::write_project(
            &p1,
            &EditorFile {
                version: FILE_VERSION,
                project: e1,
                drafts: Default::default(),
            },
        )?;
        sparksmith_io::persistence::write_project(
            &p2,
            &EditorFile {
                version: FILE_VERSION,
                project: e2,
                drafts: Default::default(),
            },
        )?;

        let mut spec = AssemblySpec::new(
            "cli-rig",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Main".into()),
                    prefix: Some("B1".into()),
                    board_id: None,
                    project_path: Some("main.sparksmith".into()),
                    grounded: true,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "ui".into(),
                    title: Some("UI".into()),
                    prefix: Some("B2".into()),
                    board_id: None,
                    project_path: Some("ui.sparksmith".into()),
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [Nm::new(70_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        spec.connections = vec![AssemblyConnection::CableHarness {
            id: "h1".into(),
            name: "Power Trunk".into(),
            wires: vec![HarnessWire {
                wire_id: "W1".into(),
                from_port: PortRef::component("main", c1, "mating"),
                from_pin: pin1,
                to_port: PortRef::component("ui", c2, "mating"),
                to_pin: pin2,
                awg: 24,
                color: "RED".into(),
                signal_hint: Some("VIN".into()),
                waypoints_override_nm: None,
                conductor_kind: ConductorKind::DiscreteWire,
            }],
            waypoints_nm: vec![[
                Nm::new(35_000_000)?,
                Nm::new(10_000_000)?,
                Nm::new(15_000_000)?,
            ]],
            extra_termination_length_nm: Nm::new(10_000_000)?,
            sleeve: Some("PET 4mm".into()),
            isolated: true,
        }];
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;
        Ok(asm_path)
    }

    #[test]
    fn cli_assembly_check_and_bom_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let asm_path = write_two_board_assembly(dir.path())?;
        let bom_out = dir.path().join("bom-out");

        run(&["check".into(), asm_path.display().to_string()])?;
        run(&[
            "bom".into(),
            asm_path.display().to_string(),
            "--out-dir".into(),
            bom_out.display().to_string(),
        ])?;
        assert!(bom_out.join("unified-bom.csv").is_file());
        Ok(())
    }

    #[test]
    fn cli_assembly_export_3d_writes_valid_glb_and_sc() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let asm_path = write_two_board_assembly(dir.path())?;
        let glb_out = dir.path().join("rig.glb");
        let harness_sc = dir.path().join("rig-harness.sc");
        let direct_sc = dir.path().join("direct-harness.sc");

        run(&[
            "export-3d".into(),
            asm_path.display().to_string(),
            "--out".into(),
            glb_out.display().to_string(),
            "--harness-sc".into(),
            harness_sc.display().to_string(),
        ])?;
        let glb = std::fs::read(&glb_out)?;
        assert!(glb.len() > 20, "glb should be non-empty");
        assert_eq!(&glb[..4], b"glTF", "glb must start with glTF magic header");

        let sc1 = std::fs::read(&harness_sc)?;
        assert!(!sc1.is_empty(), "harness .sc file should be non-empty");
        assert_eq!(
            &sc1[..4],
            b"PK\x03\x04",
            "SolidCraft .sc is a ZIP container"
        );

        run(&[
            "export-3d".into(),
            asm_path.display().to_string(),
            "--out".into(),
            direct_sc.display().to_string(),
        ])?;
        let sc2 = std::fs::read(&direct_sc)?;
        assert!(!sc2.is_empty());
        assert_eq!(&sc2[..4], b"PK\x03\x04");
        Ok(())
    }
}
