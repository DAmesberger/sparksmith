//! `assembly check|bom|export-3d ASSEMBLY.sparksmith-asm.json`: multi-board
//! parametric assembly verification, cross-board ERC, 3D collision/clearance
//! checking, unified multi-board BOM + FFC/harness cut-list generation, and
//! 3D `.glb` / native SolidCraft `.sc` export.
use super::{Result, print};
use serde_json::json;
use sparksmith_assembly::{
    AssemblyCheckOptions, AssemblyCheckReport, AssemblyConnection, AssemblyMate,
    AssemblyMaterialKind, AssemblyMeshPart, AssemblySpec, BoardSourceRef, CableHarnessInput,
    CompatibilityMode, ConductorKind, FfcCableType, HarnessWire, MateKind, NetBridge,
    NetBridgePurpose, PinMapMode, PortRef, ResolvedAssembly, ResolvedHarness, bom,
    build_unified_bom_with_solver, check_placed_port_compatibility,
    check_resolved_assembly_with_options, collect_assembly_mesh_parts, resolve_all_interconnects,
};
use sparksmith_core::format::EditorFile;
use sparksmith_core::geometry::Transform3;
use sparksmith_core::model::board::BoardFeatureId;
use sparksmith_core::model::{Layer, PreservedEntry, Project};
use sparksmith_core::product::SHORT_NAME as CLI;
use sparksmith_core::units::{Angle, Nm};
use sparksmith_solidcraft::SolidCraftAssemblySolver;
use sparksmith_solidcraft::export::{
    AssemblyFlexBend, AssemblyGlbBoard, AssemblyGlbMeshPart, AssemblyGlbScene, WireHarnessScSpec,
    export_assembly_glb, export_wire_harness_sc,
};
use sparksmith_solidcraft::mechanical_mesh::AssemblyMechanicals;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The usage lines.
pub const USAGE: &str =
    "assembly check FILE.sparksmith-asm.json [--min-clearance-mm MM] [--check-mating-plugs]
                                   solve 3D parametric mates, FFC contact-side pin maps,
                                   cross-board ERC, and 3D collision/clearance checks
  assembly ports FILE.sparksmith-asm.json
                                   list all resolved MatingPorts across boards and
                                   linked mechanicals with compatibility matrix
  assembly mate FILE.sparksmith-asm.json [--add --id ID --port-a REF --port-b REF
                                   [--kind rigid|coaxial|planar|slider] [--clocking-deg DEG]
                                   [--offset-mm MM] | --remove ID]
                                   list, add, or remove mechanical mates with SolidCraft
                                   compatibility, DOF, and conflict feedback
  assembly connect FILE.sparksmith-asm.json [--direct|--ffc|--harness|--remove ID] ...
                                   create or remove DirectMate, FlexInterconnect, or
                                   CableHarness connections between compatible PortRefs
  assembly bridge-net FILE.sparksmith-asm.json [--add --id ID --board-a B --net-a N
                                   --board-b B --net-b N [--purpose PURPOSE]
                                   [--connection ID] [--note TEXT] | --remove ID]
                                   list, add, or remove explicit cross-board NetBridges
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
        [sub, rest @ ..] if sub == "ports" => run_ports(rest),
        [sub, rest @ ..] if sub == "mate" => run_mate(rest),
        [sub, rest @ ..] if sub == "connect" => run_connect(rest),
        [sub, rest @ ..] if sub == "bridge-net" => run_bridge_net(rest),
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

fn is_container_path(path: &Path) -> bool {
    path.is_dir()
        || path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("sparksmith"))
}

struct LoadedCliAssembly {
    spec: AssemblySpec,
    projects: BTreeMap<String, Project>,
    base_dir: Option<PathBuf>,
    container_entries: BTreeMap<String, PreservedEntry>,
    mechanical_manifest: Vec<(String, String)>,
}

fn load_assembly_check_context(asm_path: &Path) -> Result<LoadedCliAssembly> {
    if is_container_path(asm_path) {
        let multi =
            sparksmith_io::persistence::read_multi_board_project(asm_path).map_err(|e| {
                format!(
                    "cannot open multi-board project '{}': {e}",
                    asm_path.display()
                )
            })?;
        let asm_entry_path = multi
            .assemblies
            .first()
            .map(|a| a.path.clone())
            .or_else(|| {
                multi
                    .extra_entries
                    .keys()
                    .find(|k| k.starts_with("assemblies/") && k.ends_with(".json"))
                    .cloned()
            })
            .ok_or_else(|| {
                format!(
                    "multi-board project '{}' does not contain an embedded assembly manifest",
                    asm_path.display()
                )
            })?;
        let raw = multi.extra_entries.get(&asm_entry_path).ok_or_else(|| {
            format!(
                "embedded assembly '{asm_entry_path}' is missing from '{}'",
                asm_path.display()
            )
        })?;
        let spec: AssemblySpec = serde_json::from_slice(raw.as_slice()).map_err(|e| {
            format!(
                "invalid embedded assembly '{asm_entry_path}' in '{}': {e}",
                asm_path.display()
            )
        })?;
        spec.validate()?;

        let base_dir = asm_path.parent().map(Path::to_path_buf);
        let mut projects = BTreeMap::new();
        for entry in &spec.boards {
            match entry.source_ref() {
                Some(BoardSourceRef::ContainerBoard { board_id }) => {
                    let file = multi.boards.get(board_id).ok_or_else(|| {
                        format!(
                            "board '{}' references missing container board '{board_id}' in '{}'",
                            entry.id,
                            asm_path.display()
                        )
                    })?;
                    projects.insert(entry.id.clone(), file.project.clone());
                }
                Some(BoardSourceRef::ExternalProject {
                    project_path,
                    board_id,
                }) => {
                    let p = Path::new(project_path);
                    let full = if p.is_absolute() {
                        p.to_path_buf()
                    } else if let Some(dir) = base_dir.as_deref() {
                        dir.join(p)
                    } else {
                        p.to_path_buf()
                    };
                    let project = if let Some(slug) = board_id {
                        let loaded = sparksmith_io::persistence::read_multi_board_project(&full)?;
                        loaded
                            .boards
                            .get(slug)
                            .ok_or_else(|| {
                                format!(
                                    "board '{}' slug '{slug}' not found in '{}'",
                                    entry.id,
                                    full.display()
                                )
                            })?
                            .project
                            .clone()
                    } else {
                        sparksmith_io::persistence::read_project(&full)?.project
                    };
                    projects.insert(entry.id.clone(), project);
                }
                None => {
                    return Err(format!(
                        "board '{}' has neither project_path nor board_id",
                        entry.id
                    )
                    .into());
                }
            }
        }
        let mechanical_manifest = multi
            .mechanical
            .iter()
            .map(|m| (m.id.clone(), m.path.clone()))
            .collect();
        return Ok(LoadedCliAssembly {
            spec,
            projects,
            base_dir,
            container_entries: multi.extra_entries,
            mechanical_manifest,
        });
    }

    let (spec, projects) = load_assembly_and_projects(asm_path)?;
    Ok(LoadedCliAssembly {
        spec,
        projects,
        base_dir: asm_path.parent().map(Path::to_path_buf),
        container_entries: BTreeMap::new(),
        mechanical_manifest: Vec::new(),
    })
}

fn check_assembly_with_loaded_mechanicals(
    spec: &AssemblySpec,
    refs: &BTreeMap<String, &Project>,
    base_dir: Option<&Path>,
    container_entries: &BTreeMap<String, PreservedEntry>,
    mechanical_manifest: &[(String, String)],
    options: AssemblyCheckOptions,
) -> Result<AssemblyCheckReport> {
    let container_bytes: BTreeMap<String, &[u8]> = container_entries
        .iter()
        .map(|(k, v)| (k.clone(), v.as_slice()))
        .collect();
    let mechanicals =
        AssemblyMechanicals::load(spec, base_dir, &container_bytes, mechanical_manifest);
    let mech_ports = mechanicals.named_origin_ports();
    let resolved =
        ResolvedAssembly::solve_with(spec, refs, &mech_ports, &SolidCraftAssemblySolver)?;
    let mech_meshes = mechanicals.solid_meshes(&resolved);
    Ok(check_resolved_assembly_with_options(
        spec,
        &resolved,
        refs,
        &mech_meshes,
        options,
    )?)
}

fn run_check(args: &[String]) -> Result<()> {
    let [asm_arg, rest @ ..] = args else {
        return Err(format!(
            "usage: {CLI} assembly check FILE.(sparksmith-asm.json|sparksmith) [--min-clearance-mm MM] [--check-mating-plugs]"
        )
        .into());
    };
    let mut min_clearance_mm: Option<f64> = None;
    let mut check_mating_plugs = false;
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
            "--check-mating-plugs" => {
                check_mating_plugs = true;
            }
            other => return Err(format!("unknown option '{other}'").into()),
        }
    }

    let mut loaded = load_assembly_check_context(Path::new(asm_arg))?;
    if let Some(mm) = min_clearance_mm {
        loaded.spec.min_clearance_nm = Some(Nm::from_mm_f64_rounded(mm)?);
    }
    let refs: BTreeMap<String, &Project> = loaded
        .projects
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    let report = check_assembly_with_loaded_mechanicals(
        &loaded.spec,
        &refs,
        loaded.base_dir.as_deref(),
        &loaded.container_entries,
        &loaded.mechanical_manifest,
        AssemblyCheckOptions { check_mating_plugs },
    )?;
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

/// Parse a CLI `PortRef` string:
/// - `board:designator:port` -> `PortRef::Component`
/// - `board:hole_<id>:top|bottom` -> `PortRef::BoardHole`
/// - `mech:<mechanical>:<port>` -> `PortRef::Mechanical`
fn parse_port_ref(raw: &str) -> Result<PortRef> {
    let parts: Vec<&str> = raw.split(':').collect();
    let [a, b, c] = parts.as_slice() else {
        return Err(format!(
            "invalid port ref '{raw}': expected 'board:designator:port', 'board:hole_<id>:top|bottom', or 'mech:<id>:<port>'"
        )
        .into());
    };
    if *a == "mech" {
        if b.is_empty() || c.is_empty() {
            return Err(format!("invalid mechanical port ref '{raw}'").into());
        }
        return Ok(PortRef::mechanical(*b, *c));
    }
    if let Some(id_str) = b.strip_prefix("hole_") {
        let id: u32 = id_str
            .parse()
            .map_err(|_| format!("invalid board hole id in '{raw}'"))?;
        let face = match c.to_ascii_lowercase().as_str() {
            "top" => Layer::Top,
            "bottom" => Layer::Bottom,
            _ => {
                return Err(format!(
                    "invalid board hole face '{c}' in '{raw}': expected 'top' or 'bottom'"
                )
                .into());
            }
        };
        return Ok(PortRef::board_hole(*a, BoardFeatureId(id), face));
    }
    if a.is_empty() || b.is_empty() || c.is_empty() {
        return Err(format!("invalid component port ref '{raw}'").into());
    }
    Ok(PortRef::component(*a, *b, *c))
}

fn save_assembly_spec(asm_path: &Path, spec: &AssemblySpec) -> Result<()> {
    spec.validate()?;
    let bytes = serde_json::to_vec_pretty(spec)?;
    sparksmith_io::persistence::atomic_write(asm_path, &bytes)?;
    Ok(())
}

fn compatibility_modes_for_pair(
    a: &sparksmith_core::interface::package::PlacedPort,
    b: &sparksmith_core::interface::package::PlacedPort,
) -> Vec<(&'static str, sparksmith_assembly::CompatibilityReport)> {
    let modes = [
        (
            "mechanical_mate",
            CompatibilityMode::MechanicalMate {
                clocking_mdeg: Angle::ZERO,
            },
        ),
        (
            "direct_mate",
            CompatibilityMode::DirectMate {
                clocking_mdeg: Angle::ZERO,
            },
        ),
        (
            "flex_interconnect",
            CompatibilityMode::FlexInterconnect {
                cable_thickness_nm: None,
            },
        ),
        ("cable_harness", CompatibilityMode::CableHarness),
    ];
    modes
        .into_iter()
        .map(|(label, mode)| (label, check_placed_port_compatibility(a, b, mode)))
        .collect()
}

fn run_ports(args: &[String]) -> Result<()> {
    let [asm_arg] = args else {
        return Err(format!("usage: {CLI} assembly ports FILE.sparksmith-asm.json").into());
    };
    let (spec, projects) = load_assembly_and_projects(Path::new(asm_arg))?;
    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();
    let resolved = ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
    let ports = resolved.all_resolved_ports(&spec, &refs);

    let port_rows: Vec<serde_json::Value> = ports
        .iter()
        .map(|rp| {
            json!({
                "port_ref": rp.port_ref,
                "label": rp.port_ref.display_label(),
                "body": rp.port_ref.body_key().0,
                "is_mechanical": rp.port_ref.body_key().1,
                "interface": rp.local.interface,
                "keying": rp.local.keying,
                "origin_mm": rp.origin_mm,
                "mating_axis": rp.mating_axis,
                "index_axis": rp.index_axis,
                "engagement_mm": rp.local.engagement_mm,
                "contact_count": rp.contacts.len(),
                "external": rp.local.external,
            })
        })
        .collect();

    let mut compatibility_matrix: Vec<serde_json::Value> = Vec::new();
    for i in 0..ports.len() {
        for j in (i + 1)..ports.len() {
            let pa = &ports[i];
            let pb = &ports[j];
            if pa.port_ref.body_key() == pb.port_ref.body_key() {
                continue;
            }
            let modes = compatibility_modes_for_pair(&pa.local, &pb.local);
            let compatible_modes: Vec<&str> = modes
                .iter()
                .filter(|(_, r)| r.compatible)
                .map(|(name, _)| *name)
                .collect();
            if !compatible_modes.is_empty() {
                compatibility_matrix.push(json!({
                    "port_a": pa.port_ref.display_label(),
                    "port_b": pb.port_ref.display_label(),
                    "compatible_modes": compatible_modes,
                }));
            }
        }
    }

    print(&json!({
        "assembly": spec.name,
        "port_count": port_rows.len(),
        "ports": port_rows,
        "compatible_pairs": compatibility_matrix,
    }))
}

fn run_mate(args: &[String]) -> Result<()> {
    let [asm_arg, rest @ ..] = args else {
        return Err(format!(
            "usage: {CLI} assembly mate FILE.sparksmith-asm.json [--add --id ID --port-a REF --port-b REF [--kind rigid|coaxial|planar|slider] [--clocking-deg DEG] [--offset-mm MM] | --remove ID]"
        )
        .into());
    };
    let asm_path = Path::new(asm_arg);
    let (mut spec, projects) = load_assembly_and_projects(asm_path)?;
    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();

    let mut do_add = false;
    let mut remove_id: Option<String> = None;
    let mut mate_id: Option<String> = None;
    let mut port_a_raw: Option<String> = None;
    let mut port_b_raw: Option<String> = None;
    let mut kind_raw: Option<String> = None;
    let mut clocking_deg: f64 = 0.0;
    let mut offset_mm: f64 = 0.0;
    let mut min_mm: Option<f64> = None;
    let mut max_mm: Option<f64> = None;

    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--add" => do_add = true,
            "--remove" => {
                remove_id = Some(flags.next().ok_or("--remove requires a mate ID")?.clone());
            }
            "--id" => {
                mate_id = Some(flags.next().ok_or("--id requires a value")?.clone());
            }
            "--port-a" => {
                port_a_raw = Some(flags.next().ok_or("--port-a requires a port ref")?.clone());
            }
            "--port-b" => {
                port_b_raw = Some(flags.next().ok_or("--port-b requires a port ref")?.clone());
            }
            "--kind" => {
                kind_raw = Some(flags.next().ok_or("--kind requires a value")?.clone());
            }
            "--clocking-deg" => {
                let raw = flags.next().ok_or("--clocking-deg requires degrees")?;
                clocking_deg = raw
                    .parse()
                    .map_err(|_| format!("invalid --clocking-deg '{raw}'"))?;
            }
            "--offset-mm" => {
                let raw = flags.next().ok_or("--offset-mm requires mm")?;
                offset_mm = raw
                    .parse()
                    .map_err(|_| format!("invalid --offset-mm '{raw}'"))?;
            }
            "--min-mm" => {
                let raw = flags.next().ok_or("--min-mm requires mm")?;
                min_mm = Some(
                    raw.parse()
                        .map_err(|_| format!("invalid --min-mm '{raw}'"))?,
                );
            }
            "--max-mm" => {
                let raw = flags.next().ok_or("--max-mm requires mm")?;
                max_mm = Some(
                    raw.parse()
                        .map_err(|_| format!("invalid --max-mm '{raw}'"))?,
                );
            }
            other => return Err(format!("unknown option '{other}'").into()),
        }
    }

    let mut compatibility: Option<sparksmith_assembly::CompatibilityReport> = None;
    if let Some(id) = remove_id {
        let before = spec.mates.len();
        spec.mates.retain(|m| m.id != id);
        if spec.mates.len() == before {
            return Err(format!("mate '{id}' not found in '{}'", asm_path.display()).into());
        }
        save_assembly_spec(asm_path, &spec)?;
    } else if do_add {
        let port_a = parse_port_ref(port_a_raw.as_deref().ok_or("--port-a is required")?)?;
        let port_b = parse_port_ref(port_b_raw.as_deref().ok_or("--port-b is required")?)?;
        let id = match mate_id {
            Some(explicit) => {
                if spec.mate(&explicit).is_some() {
                    return Err(format!(
                        "mate '{explicit}' already exists; remove it first or choose a different --id"
                    )
                    .into());
                }
                explicit
            }
            None => spec.next_mate_id("mate_"),
        };
        let kind = match kind_raw.as_deref().unwrap_or("rigid") {
            "rigid" => MateKind::Rigid,
            "coaxial" => MateKind::Coaxial,
            "planar" | "planar_flush" => MateKind::PlanarFlush,
            "slider" => MateKind::Slider {
                min_nm: min_mm.map(Nm::from_mm_f64_rounded).transpose()?,
                max_nm: max_mm.map(Nm::from_mm_f64_rounded).transpose()?,
            },
            other => {
                return Err(format!(
                    "unknown --kind '{other}'; expected rigid|coaxial|planar|slider"
                )
                .into());
            }
        };
        let clocking_mdeg = Angle::from_degrees_f64_rounded(clocking_deg)?;
        let offset_nm = Nm::from_mm_f64_rounded(offset_mm)?;

        let pre_resolved =
            ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
        let rp_a = pre_resolved.resolve_port(&port_a, &refs)?;
        let rp_b = pre_resolved.resolve_port(&port_b, &refs)?;
        let compat = check_placed_port_compatibility(
            &rp_a.local,
            &rp_b.local,
            CompatibilityMode::MechanicalMate { clocking_mdeg },
        );
        if !compat.compatible {
            let msg = compat
                .issues
                .iter()
                .map(|i| i.message.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            return Err(format!("incompatible mate ports: {msg}").into());
        }
        compatibility = Some(compat);

        spec.mates.push(AssemblyMate {
            id,
            port_a,
            port_b,
            kind,
            clocking_mdeg,
            offset_nm,
            suppressed: false,
        });
        spec.validate()?;
        save_assembly_spec(asm_path, &spec)?;
    }

    let resolved = ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
    let board_dof: BTreeMap<String, usize> = resolved
        .boards
        .iter()
        .map(|(k, v)| (k.clone(), v.dof))
        .collect();
    print(&json!({
        "assembly": spec.name,
        "mate_count": spec.mates.len(),
        "mates": spec.mates,
        "compatibility": compatibility,
        "board_dof": board_dof,
        "conflicts": resolved.conflicts,
        "solver_errors": resolved.solver_errors,
    }))
}

fn parse_harness_wire_arg(raw: &str) -> Result<HarnessWire> {
    // Format: WIRE_ID:PORT_A#PIN_A->PORT_B#PIN_B[:AWG[:COLOR]]
    let (wire_id, rest) = raw.split_once(':').ok_or_else(|| {
        format!("invalid --wire '{raw}': expected WIRE_ID:PORT_A#PIN_A->PORT_B#PIN_B[:AWG[:COLOR]]")
    })?;
    let (lhs, rhs_all) = rest
        .split_once("->")
        .ok_or_else(|| format!("invalid --wire '{raw}': missing '->' separating endpoints"))?;
    let (from_port_raw, from_pin) = lhs
        .rsplit_once('#')
        .ok_or_else(|| format!("invalid --wire '{raw}': expected PORT_A#PIN_A before '->'"))?;
    let (to_port_raw, to_pin_and_opts) = rhs_all
        .rsplit_once('#')
        .ok_or_else(|| format!("invalid --wire '{raw}': expected PORT_B#PIN_B after '->'"))?;
    let tail_parts: Vec<&str> = to_pin_and_opts.split(':').collect();
    let to_pin = tail_parts
        .first()
        .copied()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("invalid --wire '{raw}': missing destination pin"))?;
    let awg: u8 = match tail_parts.get(1) {
        Some(raw_awg) => raw_awg
            .parse()
            .map_err(|_| format!("invalid AWG '{raw_awg}' in --wire '{raw}'"))?,
        None => 24,
    };
    let color = tail_parts
        .get(2)
        .copied()
        .filter(|s| !s.is_empty())
        .unwrap_or("GRY")
        .to_owned();
    Ok(HarnessWire {
        wire_id: wire_id.to_owned(),
        from_port: parse_port_ref(from_port_raw)?,
        from_pin: from_pin.to_owned(),
        to_port: parse_port_ref(to_port_raw)?,
        to_pin: to_pin.to_owned(),
        awg,
        color,
        signal_hint: None,
        waypoints_override_nm: None,
        conductor_kind: ConductorKind::DiscreteWire,
    })
}

fn run_connect(args: &[String]) -> Result<()> {
    let [asm_arg, rest @ ..] = args else {
        return Err(format!(
            "usage: {CLI} assembly connect FILE.sparksmith-asm.json [--direct|--ffc|--harness|--remove ID] ..."
        )
        .into());
    };
    let asm_path = Path::new(asm_arg);
    let (mut spec, projects) = load_assembly_and_projects(asm_path)?;
    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ConnectMode {
        List,
        Direct,
        Ffc,
        Harness,
        Remove,
    }
    let mut mode = ConnectMode::List;
    let mut conn_id: Option<String> = None;
    let mut remove_id: Option<String> = None;
    let mut port_a_raw: Option<String> = None;
    let mut port_b_raw: Option<String> = None;
    let mut pin_map_raw: Option<String> = None;
    let mut cable_type = FfcCableType::SameSideTypeA;
    let mut thickness_mm: f64 = 0.30;
    let mut min_bend_radius_mm: f64 = 2.0;
    let mut nominal_length_mm: Option<f64> = None;
    let mut slack_mm: f64 = 8.0;
    let mut part_number: Option<String> = None;
    let mut harness_name: Option<String> = None;
    let mut sleeve: Option<String> = None;
    let mut wire_args: Vec<String> = Vec::new();
    let mut isolated = false;

    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--direct" => mode = ConnectMode::Direct,
            "--ffc" => mode = ConnectMode::Ffc,
            "--harness" => mode = ConnectMode::Harness,
            "--remove" => {
                mode = ConnectMode::Remove;
                remove_id = Some(
                    flags
                        .next()
                        .ok_or("--remove requires a connection ID")?
                        .clone(),
                );
            }
            "--id" => {
                conn_id = Some(flags.next().ok_or("--id requires a value")?.clone());
            }
            "--port-a" => {
                port_a_raw = Some(flags.next().ok_or("--port-a requires a port ref")?.clone());
            }
            "--port-b" => {
                port_b_raw = Some(flags.next().ok_or("--port-b requires a port ref")?.clone());
            }
            "--pin-map" => {
                pin_map_raw = Some(flags.next().ok_or("--pin-map requires a value")?.clone());
            }
            "--cable-type" => {
                let raw = flags.next().ok_or("--cable-type requires type_a|type_d")?;
                cable_type = match raw.as_str() {
                    "type_a" | "same_side_type_a" => FfcCableType::SameSideTypeA,
                    "type_d" | "opposite_side_type_d" => FfcCableType::OppositeSideTypeD,
                    other => {
                        return Err(format!(
                            "unknown --cable-type '{other}'; expected type_a|type_d"
                        )
                        .into());
                    }
                };
            }
            "--thickness-mm" => {
                let raw = flags.next().ok_or("--thickness-mm requires mm")?;
                thickness_mm = raw
                    .parse()
                    .map_err(|_| format!("invalid --thickness-mm '{raw}'"))?;
            }
            "--min-bend-radius-mm" => {
                let raw = flags.next().ok_or("--min-bend-radius-mm requires mm")?;
                min_bend_radius_mm = raw
                    .parse()
                    .map_err(|_| format!("invalid --min-bend-radius-mm '{raw}'"))?;
            }
            "--nominal-length-mm" => {
                let raw = flags.next().ok_or("--nominal-length-mm requires mm")?;
                nominal_length_mm = Some(
                    raw.parse()
                        .map_err(|_| format!("invalid --nominal-length-mm '{raw}'"))?,
                );
            }
            "--slack-mm" => {
                let raw = flags.next().ok_or("--slack-mm requires mm")?;
                slack_mm = raw
                    .parse()
                    .map_err(|_| format!("invalid --slack-mm '{raw}'"))?;
            }
            "--part-number" => {
                part_number = Some(
                    flags
                        .next()
                        .ok_or("--part-number requires a value")?
                        .clone(),
                );
            }
            "--name" => {
                harness_name = Some(flags.next().ok_or("--name requires a value")?.clone());
            }
            "--sleeve" => {
                sleeve = Some(flags.next().ok_or("--sleeve requires a value")?.clone());
            }
            "--wire" => {
                wire_args.push(flags.next().ok_or("--wire requires a wire spec")?.clone());
            }
            "--isolated" => isolated = true,
            other => return Err(format!("unknown option '{other}'").into()),
        }
    }

    match mode {
        ConnectMode::List => {}
        ConnectMode::Remove => {
            let id = remove_id.ok_or("--remove requires a connection ID")?;
            let before = spec.connections.len();
            spec.connections.retain(|c| c.id() != id);
            if spec.connections.len() == before {
                return Err(format!("connection '{id}' not found").into());
            }
            save_assembly_spec(asm_path, &spec)?;
        }
        ConnectMode::Direct => {
            let port_a = parse_port_ref(port_a_raw.as_deref().ok_or("--port-a is required")?)?;
            let port_b = parse_port_ref(port_b_raw.as_deref().ok_or("--port-b is required")?)?;
            let resolved =
                ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
            let rp_a = resolved.resolve_port(&port_a, &refs)?;
            let rp_b = resolved.resolve_port(&port_b, &refs)?;
            let compat = check_placed_port_compatibility(
                &rp_a.local,
                &rp_b.local,
                CompatibilityMode::DirectMate {
                    clocking_mdeg: Angle::ZERO,
                },
            );
            if !compat.compatible {
                let msg = compat
                    .issues
                    .iter()
                    .map(|i| i.message.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(format!("incompatible direct_mate ports: {msg}").into());
            }
            let pin_map = match pin_map_raw.as_deref().unwrap_or("auto") {
                "auto" | "auto_from_geometry" => PinMapMode::AutoFromGeometry,
                "one_to_one" | "1:1" => PinMapMode::OneToOne,
                "reversed" => PinMapMode::Reversed,
                other => {
                    return Err(format!(
                        "unknown --pin-map '{other}'; expected auto|one_to_one|reversed"
                    )
                    .into());
                }
            };
            let id = match conn_id {
                Some(explicit) => {
                    if spec.connection(&explicit).is_some() {
                        return Err(format!(
                            "connection '{explicit}' already exists; remove it first or choose a different --id"
                        )
                        .into());
                    }
                    explicit
                }
                None => spec.next_connection_id("b2b_"),
            };
            spec.connections.push(AssemblyConnection::DirectMate {
                id,
                port_a,
                port_b,
                pin_map,
                isolated,
            });
            spec.validate()?;
            save_assembly_spec(asm_path, &spec)?;
        }
        ConnectMode::Ffc => {
            let port_a = parse_port_ref(port_a_raw.as_deref().ok_or("--port-a is required")?)?;
            let port_b = parse_port_ref(port_b_raw.as_deref().ok_or("--port-b is required")?)?;
            let thickness_nm = Nm::from_mm_f64_rounded(thickness_mm)?;
            let resolved =
                ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
            let rp_a = resolved.resolve_port(&port_a, &refs)?;
            let rp_b = resolved.resolve_port(&port_b, &refs)?;
            let compat = check_placed_port_compatibility(
                &rp_a.local,
                &rp_b.local,
                CompatibilityMode::FlexInterconnect {
                    cable_thickness_nm: Some(thickness_nm),
                },
            );
            if !compat.compatible {
                let msg = compat
                    .issues
                    .iter()
                    .map(|i| i.message.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(format!("incompatible FFC ports: {msg}").into());
            }
            let id = match conn_id {
                Some(explicit) => {
                    if spec.connection(&explicit).is_some() {
                        return Err(format!(
                            "connection '{explicit}' already exists; remove it first or choose a different --id"
                        )
                        .into());
                    }
                    explicit
                }
                None => spec.next_connection_id("ffc_"),
            };
            spec.connections.push(AssemblyConnection::FlexInterconnect {
                id,
                port_a,
                port_b,
                cable_type,
                thickness_nm,
                min_bend_radius_nm: Nm::from_mm_f64_rounded(min_bend_radius_mm)?,
                nominal_length_nm: nominal_length_mm.map(Nm::from_mm_f64_rounded).transpose()?,
                slack_nm: Nm::from_mm_f64_rounded(slack_mm)?,
                waypoints_nm: Vec::new(),
                part_number,
                expect_pin1_to_pin1: true,
                isolated,
            });
            spec.validate()?;
            save_assembly_spec(asm_path, &spec)?;
        }
        ConnectMode::Harness => {
            let id = match conn_id {
                Some(explicit) => {
                    if spec.connection(&explicit).is_some() {
                        return Err(format!(
                            "connection '{explicit}' already exists; remove it first or choose a different --id"
                        )
                        .into());
                    }
                    explicit
                }
                None => spec.next_connection_id("harness_"),
            };
            let name = harness_name.unwrap_or_else(|| id.clone());
            let mut wires: Vec<HarnessWire> = Vec::new();
            for raw in &wire_args {
                wires.push(parse_harness_wire_arg(raw)?);
            }
            if wires.is_empty() {
                let port_a = parse_port_ref(
                    port_a_raw
                        .as_deref()
                        .ok_or("provide --wire entries or --port-a and --port-b")?,
                )?;
                let port_b = parse_port_ref(
                    port_b_raw
                        .as_deref()
                        .ok_or("provide --wire entries or --port-a and --port-b")?,
                )?;
                let resolved =
                    ResolvedAssembly::solve_with_solver(&spec, &refs, &SolidCraftAssemblySolver)?;
                let rp_a = resolved.resolve_port(&port_a, &refs)?;
                let rp_b = resolved.resolve_port(&port_b, &refs)?;
                let compat = check_placed_port_compatibility(
                    &rp_a.local,
                    &rp_b.local,
                    CompatibilityMode::CableHarness,
                );
                if !compat.compatible {
                    let msg = compat
                        .issues
                        .iter()
                        .map(|i| i.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Err(format!("incompatible harness ports: {msg}").into());
                }
                let count = rp_a.contacts.len().min(rp_b.contacts.len()).max(1);
                for idx in 1..=count {
                    wires.push(HarnessWire {
                        wire_id: format!("W{idx}"),
                        from_port: port_a.clone(),
                        from_pin: idx.to_string(),
                        to_port: port_b.clone(),
                        to_pin: idx.to_string(),
                        awg: 24,
                        color: "GRY".into(),
                        signal_hint: None,
                        waypoints_override_nm: None,
                        conductor_kind: ConductorKind::DiscreteWire,
                    });
                }
            }
            spec.connections.push(AssemblyConnection::CableHarness {
                id,
                name,
                wires,
                waypoints_nm: Vec::new(),
                extra_termination_length_nm: Nm::from_mm_f64_rounded(10.0)?,
                sleeve,
                isolated,
            });
            spec.validate()?;
            save_assembly_spec(asm_path, &spec)?;
        }
    }

    let report = check_assembly_with_loaded_mechanicals(
        &spec,
        &refs,
        asm_path.parent(),
        &BTreeMap::new(),
        &[],
        AssemblyCheckOptions::default(),
    )?;
    print(&json!({
        "assembly": spec.name,
        "connection_count": spec.connections.len(),
        "connections": spec.connections,
        "cross_board_net_count": report.net_graph.nets.len(),
        "errors": report.errors().count(),
        "warnings": report.warnings().count(),
    }))
}

fn run_bridge_net(args: &[String]) -> Result<()> {
    let [asm_arg, rest @ ..] = args else {
        return Err(format!(
            "usage: {CLI} assembly bridge-net FILE.sparksmith-asm.json [--add --id ID --board-a B --net-a N --board-b B --net-b N [--purpose signal_alias|star_ground|kelvin_sense|shield_bond|supply_join] [--connection ID] [--note TEXT] | --remove ID]"
        )
        .into());
    };
    let asm_path = Path::new(asm_arg);
    let (mut spec, projects) = load_assembly_and_projects(asm_path)?;
    let refs: BTreeMap<String, &Project> = projects.iter().map(|(k, v)| (k.clone(), v)).collect();

    let mut do_add = false;
    let mut remove_id: Option<String> = None;
    let mut bridge_id: Option<String> = None;
    let mut board_a: Option<String> = None;
    let mut net_a: Option<String> = None;
    let mut board_b: Option<String> = None;
    let mut net_b: Option<String> = None;
    let mut connection_id: Option<String> = None;
    let mut purpose = NetBridgePurpose::SignalAlias;
    let mut note: Option<String> = None;

    let mut flags = rest.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--add" => do_add = true,
            "--remove" => {
                remove_id = Some(flags.next().ok_or("--remove requires a bridge ID")?.clone());
            }
            "--id" => {
                bridge_id = Some(flags.next().ok_or("--id requires a value")?.clone());
            }
            "--board-a" => {
                board_a = Some(flags.next().ok_or("--board-a requires a board ID")?.clone());
            }
            "--net-a" => {
                net_a = Some(flags.next().ok_or("--net-a requires a net name")?.clone());
            }
            "--board-b" => {
                board_b = Some(flags.next().ok_or("--board-b requires a board ID")?.clone());
            }
            "--net-b" => {
                net_b = Some(flags.next().ok_or("--net-b requires a net name")?.clone());
            }
            "--connection" => {
                connection_id = Some(
                    flags
                        .next()
                        .ok_or("--connection requires a connection ID")?
                        .clone(),
                );
            }
            "--purpose" => {
                let raw = flags.next().ok_or("--purpose requires a value")?;
                purpose = match raw.as_str() {
                    "signal_alias" => NetBridgePurpose::SignalAlias,
                    "star_ground" => NetBridgePurpose::StarGround,
                    "kelvin_sense" => NetBridgePurpose::KelvinSense,
                    "shield_bond" => NetBridgePurpose::ShieldBond,
                    "supply_join" => NetBridgePurpose::SupplyJoin,
                    other => {
                        return Err(format!(
                            "unknown --purpose '{other}'; expected signal_alias|star_ground|kelvin_sense|shield_bond|supply_join"
                        )
                        .into());
                    }
                };
            }
            "--note" => {
                note = Some(flags.next().ok_or("--note requires text")?.clone());
            }
            other => return Err(format!("unknown option '{other}'").into()),
        }
    }

    if let Some(id) = remove_id {
        let before = spec.net_bridges.len();
        spec.net_bridges.retain(|b| b.id != id);
        if spec.net_bridges.len() == before {
            return Err(format!("net_bridge '{id}' not found").into());
        }
        save_assembly_spec(asm_path, &spec)?;
    } else if do_add {
        let ba = board_a.ok_or("--board-a is required")?;
        let na = net_a.ok_or("--net-a is required")?;
        let bb = board_b.ok_or("--board-b is required")?;
        let nb = net_b.ok_or("--net-b is required")?;
        let id = match bridge_id {
            Some(explicit) => {
                if spec.net_bridge(&explicit).is_some() {
                    return Err(format!(
                        "net_bridge '{explicit}' already exists; remove it first or choose a different --id"
                    )
                    .into());
                }
                explicit
            }
            None => spec.next_bridge_id("bridge_"),
        };
        spec.net_bridges.push(NetBridge {
            id,
            connection_id,
            board_a: ba,
            net_a: na,
            board_b: bb,
            net_b: nb,
            purpose,
            note,
        });
        spec.validate()?;
        save_assembly_spec(asm_path, &spec)?;
    }

    let report = check_assembly_with_loaded_mechanicals(
        &spec,
        &refs,
        asm_path.parent(),
        &BTreeMap::new(),
        &[],
        AssemblyCheckOptions::default(),
    )?;
    let remaining_mismatches = report
        .findings
        .iter()
        .filter(|f| f.code == "assembly.net_name_mismatch")
        .count();
    print(&json!({
        "assembly": spec.name,
        "net_bridge_count": spec.net_bridges.len(),
        "net_bridges": spec.net_bridges,
        "remaining_net_name_mismatches": remaining_mismatches,
    }))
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
        AssemblyMaterialKind::KaptonPolyimide => ([0.78, 0.44, 0.06, 0.68], 0.0, 0.28, 0.65, "ffc"),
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
        check_assembly_with_solver,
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
    fn cli_assembly_check_catches_real_sc_enclosure_collision_and_passes_when_clear() -> Result<()>
    {
        use sparksmith_assembly::LinkedMechanicalRef;
        use sparksmith_solidcraft::linked_design::LinkedDesign;

        let dir = tempfile::tempdir()?;
        let asm_path = write_two_board_assembly(dir.path())?;
        let sc_path = dir.path().join("enclosure.sc");

        // Build a real SolidCraft `.sc` solid lid slicing right through `main` board (z = 0.5..3.0 mm).
        let mut sc = LinkedDesign::new("CliEnclosure")?;
        sc.solid_box("TopLid", [0.0, 0.0, 0.5], [55.0, 45.0, 2.5])?;
        let sc_str = sc_path.to_str().ok_or("non-utf8 tempdir path")?;
        let write_sc = |target: &str,
                        write: &mut dyn FnMut(&str) -> sparksmith_solidcraft::Result<()>|
         -> sparksmith_solidcraft::Result<()> { write(target) };
        sc.save(sparksmith_solidcraft::native::files::NewFile::new(
            sc_str, &write_sc,
        ))?;

        let mut spec: AssemblySpec = serde_json::from_slice(&std::fs::read(&asm_path)?)?;
        spec.linked_mechanicals
            .push(LinkedMechanicalRef::new("enclosure", "enclosure.sc"));
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;

        // Colliding enclosure must fail `assembly check`.
        let err = run(&["check".into(), asm_path.display().to_string()])
            .err()
            .ok_or("expected CLI assembly check to fail on colliding .sc lid")?;
        assert!(
            err.to_string().contains("assembly check failed"),
            "unexpected error: {err}"
        );

        // Move the enclosure +25 mm along Z so it clears both boards and harness -> passes!
        spec.linked_mechanicals[0].initial_pose = TransformSpec::new(
            [Nm::ZERO, Nm::ZERO, Nm::from_mm_f64_rounded(25.0)?],
            [Angle::ZERO; 3],
        );
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;
        run(&["check".into(), asm_path.display().to_string()])?;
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

    #[test]
    fn cli_assembly_ports_mate_connect_and_bridge_net_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("ui.sparksmith");
        let asm_path = dir.path().join("ports.sparksmith-asm.json");

        let attach_header_and_ffc =
            |proj: &mut Project, gender: PortGender, net_name: &str| -> Result<String> {
                if let Some(net) = proj.nets.first_mut() {
                    net.name = net_name.to_owned();
                }
                let inst = proj.instances.first().ok_or("demo instance")?.clone();
                let resolved = sparksmith_core::instances::resolve(&proj.library, &inst)?;
                let phys = resolved.physical.ok_or("physical package")?;
                let pkg_id = phys.package.id;
                if let Some(pkg) = proj.library.packages.iter_mut().find(|p| p.id == pkg_id) {
                    let t1 = pkg
                        .definition
                        .terminals
                        .first()
                        .ok_or("package terminal")?
                        .id;
                    pkg.definition.ports.push(MatingPort {
                        name: "hdr".into(),
                        frame: PortFrame {
                            origin_nm: [Nm::ZERO, Nm::ZERO, Nm::new(3_000_000)?],
                            mating_axis: [0.0, 0.0, 1.0],
                            index_axis: [1.0, 0.0, 0.0],
                        },
                        interface: PortInterface::PinHeader {
                            pitch_nm: Nm::new(2_540_000)?,
                            row_pitch_nm: None,
                            rows: 1,
                            columns: 1,
                            gender,
                            shrouded: false,
                            post_length_nm: Some(Nm::new(3_000_000)?),
                        },
                        keying: Keying::Symmetric180,
                        engagement_nm: Nm::new(2_000_000)?,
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
                Ok(inst.designator)
            };

        let mut e1 = Engine::demo()?.project().clone();
        e1.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        let mut e2 = Engine::demo()?.project().clone();
        e2.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        let c1 = attach_header_and_ffc(&mut e1, PortGender::Male, "SPI_MOSI")?;
        let c2 = attach_header_and_ffc(&mut e2, PortGender::Female, "LCD_DIN")?;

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

        let spec = AssemblySpec::new(
            "port-cli",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: None,
                    prefix: None,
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
                    title: None,
                    prefix: None,
                    board_id: None,
                    project_path: Some("ui.sparksmith".into()),
                    grounded: false,
                    initial_pose: TransformSpec::new(
                        [Nm::ZERO, Nm::ZERO, Nm::new(15_000_000)?],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;

        let port_a = format!("main:{c1}:hdr");
        let port_b = format!("ui:{c2}:hdr");
        let asm_str = asm_path.display().to_string();

        // 1. assembly ports
        run(&["ports".into(), asm_str.clone()])?;

        // 2. assembly mate --add & --remove
        run(&[
            "mate".into(),
            asm_str.clone(),
            "--add".into(),
            "--id".into(),
            "m_hdr".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
            "--kind".into(),
            "rigid".into(),
            "--offset-mm".into(),
            "12.0".into(),
        ])?;
        let (after_mate, _) = load_assembly_and_projects(&asm_path)?;
        assert_eq!(after_mate.mates.len(), 1);
        assert_eq!(after_mate.mates[0].id, "m_hdr");

        // 3. assembly connect --direct
        run(&[
            "connect".into(),
            asm_str.clone(),
            "--direct".into(),
            "--id".into(),
            "c_hdr".into(),
            "--port-a".into(),
            port_a,
            "--port-b".into(),
            port_b,
            "--pin-map".into(),
            "one_to_one".into(),
        ])?;
        let (after_conn, projs) = load_assembly_and_projects(&asm_path)?;
        assert_eq!(after_conn.connections.len(), 1);
        let refs: BTreeMap<String, &Project> = projs.iter().map(|(k, v)| (k.clone(), v)).collect();
        let pre_bridge = check_assembly_with_solver(&after_conn, &refs, &SolidCraftAssemblySolver)?;
        assert!(
            pre_bridge.has_code("assembly.net_name_mismatch"),
            "different net names SPI_MOSI vs LCD_DIN must trigger net_name_mismatch before bridge"
        );
        assert!(
            !pre_bridge.net_graph.nets.is_empty(),
            "assembly check report must populate CrossBoardNetGraph"
        );

        // 4. assembly bridge-net --add clears the net_name_mismatch warning!
        run(&[
            "bridge-net".into(),
            asm_str.clone(),
            "--add".into(),
            "--id".into(),
            "br_spi".into(),
            "--board-a".into(),
            "main".into(),
            "--net-a".into(),
            "SPI_MOSI".into(),
            "--board-b".into(),
            "ui".into(),
            "--net-b".into(),
            "LCD_DIN".into(),
            "--purpose".into(),
            "signal_alias".into(),
            "--connection".into(),
            "c_hdr".into(),
        ])?;
        let (after_bridge, _) = load_assembly_and_projects(&asm_path)?;
        assert_eq!(after_bridge.net_bridges.len(), 1);
        let post_bridge =
            check_assembly_with_solver(&after_bridge, &refs, &SolidCraftAssemblySolver)?;
        assert!(
            !post_bridge.has_code("assembly.net_name_mismatch"),
            "bridge-net must clear net_name_mismatch"
        );

        // 5. Remove bridge & mate cleanly
        run(&[
            "bridge-net".into(),
            asm_str.clone(),
            "--remove".into(),
            "br_spi".into(),
        ])?;
        run(&["mate".into(), asm_str, "--remove".into(), "m_hdr".into()])?;
        let (final_spec, _) = load_assembly_and_projects(&asm_path)?;
        assert!(final_spec.net_bridges.is_empty());
        assert!(final_spec.mates.is_empty());
        Ok(())
    }

    #[test]
    fn cli_assembly_delete_and_add_never_overwrites_existing_and_refuses_duplicate_explicit_ids()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("ui.sparksmith");
        let asm_path = dir.path().join("ids.sparksmith-asm.json");

        let attach_header =
            |proj: &mut Project, gender: PortGender, net_name: &str| -> Result<String> {
                if let Some(net) = proj.nets.first_mut() {
                    net.name = net_name.to_owned();
                }
                let inst = proj.instances.first().ok_or("demo instance")?.clone();
                let resolved = sparksmith_core::instances::resolve(&proj.library, &inst)?;
                let phys = resolved.physical.ok_or("physical package")?;
                let pkg_id = phys.package.id;
                if let Some(pkg) = proj.library.packages.iter_mut().find(|p| p.id == pkg_id) {
                    let t1 = pkg
                        .definition
                        .terminals
                        .first()
                        .ok_or("package terminal")?
                        .id;
                    pkg.definition.ports.push(MatingPort {
                        name: "hdr".into(),
                        frame: PortFrame {
                            origin_nm: [Nm::ZERO, Nm::ZERO, Nm::new(3_000_000)?],
                            mating_axis: [0.0, 0.0, 1.0],
                            index_axis: [1.0, 0.0, 0.0],
                        },
                        interface: PortInterface::PinHeader {
                            pitch_nm: Nm::new(2_540_000)?,
                            row_pitch_nm: None,
                            rows: 1,
                            columns: 1,
                            gender,
                            shrouded: false,
                            post_length_nm: Some(Nm::new(3_000_000)?),
                        },
                        keying: Keying::Symmetric180,
                        engagement_nm: Nm::new(2_000_000)?,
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
                Ok(inst.designator)
            };

        let mut e1 = Engine::demo()?.project().clone();
        e1.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        let mut e2 = Engine::demo()?.project().clone();
        e2.board_size = PointNm::from_mm_f64_rounded([40.0, 30.0])?;
        let c1 = attach_header(&mut e1, PortGender::Male, "SPI_MOSI")?;
        let c2 = attach_header(&mut e2, PortGender::Female, "LCD_DIN")?;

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

        let spec = AssemblySpec::new(
            "id-safety",
            vec![
                BoardEntry {
                    id: "main".into(),
                    title: None,
                    prefix: None,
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
                    title: None,
                    prefix: None,
                    board_id: None,
                    project_path: Some("ui.sparksmith".into()),
                    grounded: false,
                    initial_pose: TransformSpec::new(
                        [Nm::ZERO, Nm::ZERO, Nm::new(15_000_000)?],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
        );
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;

        let port_a = format!("main:{c1}:hdr");
        let port_b = format!("ui:{c2}:hdr");
        let asm_str = asm_path.display().to_string();

        // 1. Add mate_1 and mate_2 without --id, remove mate_1, add another without --id:
        //    must allocate a free ID (mate_1) and NEVER overwrite mate_2.
        run(&[
            "mate".into(),
            asm_str.clone(),
            "--add".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
            "--offset-mm".into(),
            "10.0".into(),
        ])?;
        run(&[
            "mate".into(),
            asm_str.clone(),
            "--add".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
            "--offset-mm".into(),
            "12.0".into(),
        ])?;
        run(&[
            "mate".into(),
            asm_str.clone(),
            "--remove".into(),
            "mate_1".into(),
        ])?;
        run(&[
            "mate".into(),
            asm_str.clone(),
            "--add".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
            "--offset-mm".into(),
            "14.0".into(),
        ])?;
        let (after_mates, _) = load_assembly_and_projects(&asm_path)?;
        assert_eq!(after_mates.mates.len(), 2, "mate_2 must not be overwritten");
        let m2 = after_mates
            .mate("mate_2")
            .ok_or("mate_2 was overwritten!")?;
        assert_eq!(m2.offset_nm, Nm::from_mm_f64_rounded(12.0)?);

        // Duplicate explicit --id must be refused on mate --add.
        let dup_mate = run(&[
            "mate".into(),
            asm_str.clone(),
            "--add".into(),
            "--id".into(),
            "mate_2".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
        ]);
        assert!(dup_mate.is_err(), "duplicate explicit mate --id must fail");

        // 2. Same delete+add & duplicate check for connections.
        run(&[
            "connect".into(),
            asm_str.clone(),
            "--direct".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
            "--pin-map".into(),
            "one_to_one".into(),
        ])?;
        run(&[
            "connect".into(),
            asm_str.clone(),
            "--direct".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
            "--pin-map".into(),
            "reversed".into(),
        ])?;
        run(&[
            "connect".into(),
            asm_str.clone(),
            "--remove".into(),
            "b2b_1".into(),
        ])?;
        run(&[
            "connect".into(),
            asm_str.clone(),
            "--direct".into(),
            "--port-a".into(),
            port_a.clone(),
            "--port-b".into(),
            port_b.clone(),
            "--pin-map".into(),
            "one_to_one".into(),
        ])?;
        let (after_conns, _) = load_assembly_and_projects(&asm_path)?;
        assert_eq!(
            after_conns.connections.len(),
            2,
            "b2b_2 must not be overwritten"
        );
        assert!(after_conns.connection("b2b_2").is_some());

        let dup_conn = run(&[
            "connect".into(),
            asm_str.clone(),
            "--direct".into(),
            "--id".into(),
            "b2b_2".into(),
            "--port-a".into(),
            port_a,
            "--port-b".into(),
            port_b,
        ]);
        assert!(
            dup_conn.is_err(),
            "duplicate explicit connection --id must fail"
        );

        // 3. Same delete+add & duplicate check for net bridges.
        run(&[
            "bridge-net".into(),
            asm_str.clone(),
            "--add".into(),
            "--board-a".into(),
            "main".into(),
            "--net-a".into(),
            "SPI_MOSI".into(),
            "--board-b".into(),
            "ui".into(),
            "--net-b".into(),
            "LCD_DIN".into(),
        ])?;
        run(&[
            "bridge-net".into(),
            asm_str.clone(),
            "--add".into(),
            "--board-a".into(),
            "main".into(),
            "--net-a".into(),
            "SPI_MOSI".into(),
            "--board-b".into(),
            "ui".into(),
            "--net-b".into(),
            "LCD_DIN".into(),
            "--note".into(),
            "keep bridge_2".into(),
        ])?;
        run(&[
            "bridge-net".into(),
            asm_str.clone(),
            "--remove".into(),
            "bridge_1".into(),
        ])?;
        run(&[
            "bridge-net".into(),
            asm_str.clone(),
            "--add".into(),
            "--board-a".into(),
            "main".into(),
            "--net-a".into(),
            "SPI_MOSI".into(),
            "--board-b".into(),
            "ui".into(),
            "--net-b".into(),
            "LCD_DIN".into(),
        ])?;
        let (after_bridges, _) = load_assembly_and_projects(&asm_path)?;
        assert_eq!(
            after_bridges.net_bridges.len(),
            2,
            "bridge_2 must not be overwritten"
        );
        let b2 = after_bridges
            .net_bridges
            .iter()
            .find(|b| b.id == "bridge_2")
            .ok_or("bridge_2 was overwritten!")?;
        assert_eq!(b2.note.as_deref(), Some("keep bridge_2"));

        let dup_bridge = run(&[
            "bridge-net".into(),
            asm_str,
            "--add".into(),
            "--id".into(),
            "bridge_2".into(),
            "--board-a".into(),
            "main".into(),
            "--net-a".into(),
            "SPI_MOSI".into(),
            "--board-b".into(),
            "ui".into(),
            "--net-b".into(),
            "LCD_DIN".into(),
        ]);
        assert!(
            dup_bridge.is_err(),
            "duplicate explicit bridge-net --id must fail"
        );
        Ok(())
    }
}
