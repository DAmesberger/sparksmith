//! `assembly check|bom ASSEMBLY.sparksmith-asm.json`: multi-board parametric
//! assembly verification, cross-board ERC, 3D collision/clearance checking,
//! and unified multi-board BOM + FFC/harness cut-list generation.
use super::{Result, print};
use serde_json::json;
use sparksmith_assembly::{AssemblySpec, bom, build_unified_bom, check_assembly};
use sparksmith_core::model::Project;
use sparksmith_core::product::SHORT_NAME as CLI;
use sparksmith_core::units::Nm;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The usage lines.
pub const USAGE: &str = "assembly check FILE.sparksmith-asm.json [--min-clearance-mm MM]
                                   solve 3D parametric mates, FFC contact-side pin maps,
                                   cross-board ERC, and 3D collision/clearance checks
  assembly bom FILE.sparksmith-asm.json [--out-dir DIR]
                                   roll up unified multi-board BOM, FFC ribbons, and wire
                                   harness cut-list (writes CSVs when --out-dir is given)";

/// Dispatch `assembly <subcommand> ...`.
pub fn run(args: &[String]) -> Result<()> {
    match args {
        [sub, rest @ ..] if sub == "check" => run_check(rest),
        [sub, rest @ ..] if sub == "bom" => run_bom(rest),
        _ => Err(format!("usage: {CLI} {USAGE}").into()),
    }
}

/// Load an `.sparksmith-asm.json` manifest and all its referenced child `.sparksmith` projects.
pub fn load_assembly_and_projects(
    asm_path: &Path,
) -> Result<(AssemblySpec, BTreeMap<String, Project>)> {
    let bytes = std::fs::read(asm_path)
        .map_err(|e| format!("cannot read assembly '{}': {e}", asm_path.display()))?;
    let spec: AssemblySpec = serde_json::from_slice(&bytes)
        .map_err(|e| format!("invalid assembly manifest '{}': {e}", asm_path.display()))?;
    spec.validate()?;

    let base_dir = asm_path.parent().unwrap_or_else(|| Path::new("."));
    let mut projects = BTreeMap::new();
    for entry in &spec.boards {
        let p = Path::new(&entry.project_path);
        let full: PathBuf = if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        };
        let editor_file = sparksmith_io::persistence::read_project(&full).map_err(|e| {
            format!(
                "cannot load board '{}' from '{}': {e}",
                entry.id,
                full.display()
            )
        })?;
        projects.insert(entry.id.clone(), editor_file.project);
    }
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
    let report = check_assembly(&spec, &refs)?;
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
    let unified = build_unified_bom(&spec, &refs)?;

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

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assembly::{BoardEntry, BoardPlacement, BoardSubstrate, WireHarnessLink};
    use sparksmith_core::Engine;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};
    use sparksmith_core::units::Angle;

    #[test]
    fn cli_assembly_check_and_bom_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("ui.sparksmith");
        let asm_path = dir.path().join("rig.sparksmith-asm.json");
        let bom_out = dir.path().join("bom-out");

        let mut e1 = Engine::demo()?.project().clone();
        e1.board_size = [50.0, 40.0];
        let mut e2 = Engine::demo()?.project().clone();
        e2.board_size = [35.0, 25.0];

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

        let spec = AssemblySpec {
            schema_version: 1,
            name: "cli-rig".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "main".into(),
                    title: Some("Main".into()),
                    prefix: Some("B1".into()),
                    project_path: "main.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::ZERO; 3],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                },
                BoardEntry {
                    id: "ui".into(),
                    title: Some("UI".into()),
                    prefix: Some("B2".into()),
                    project_path: "ui.sparksmith".into(),
                    placement: BoardPlacement::Explicit {
                        origin_nm: [Nm::new(70_000_000)?, Nm::ZERO, Nm::ZERO],
                        rotation_mdeg: [Angle::ZERO; 3],
                    },
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                },
            ],
            linked_mechanical: None,
            interconnects: Vec::<sparksmith_assembly::Interconnect>::new(),
            min_clearance_nm: None,
            panel_defaults: None,
        };
        let _ = std::marker::PhantomData::<WireHarnessLink>;
        std::fs::write(&asm_path, serde_json::to_string_pretty(&spec)?)?;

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
}
