//! `panel mixed`: heterogeneous / mixed-board smart panelization and merged
//! Gerber X2 / Excellon / native multi-step ODB++ / unified CPL & BOM export.
use super::{Result, assembly, print};
use serde_json::json;
use sparksmith_core::fabrication::mixed_panel::{self, MixedBoardInput, MixedPanelSuggestRequest};
use sparksmith_core::fabrication::panel_suggest::DepanelPreference;
use sparksmith_core::fabrication::{FabricationOptions, Outputs};
use sparksmith_core::model::Project;
use sparksmith_core::product::SHORT_NAME as CLI;
use sparksmith_core::units::Nm;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The usage line(s).
pub const USAGE: &str =
    "panel mixed (--assembly FILE.sparksmith-asm.json | --board ID=FILE.sparksmith[:COUNT]...)
      --out OUT_DIR [--odb] [--max-x MM] [--max-y MM] [--rail MM]
      [--prefer auto|vscore|mouse_bite|hybrid] [--stem NAME]
                                   pack multiple distinct boards onto one shared fab panel
                                   and write merged Gerber X2, V-score, routing, Excellon,
                                   unified CPL/BOM, and optional multi-step ODB++ .tgz";

/// Dispatch `panel <subcommand> ...`.
pub fn run(args: &[String]) -> Result<()> {
    match args {
        [sub, rest @ ..] if sub == "mixed" => run_mixed(rest),
        _ => Err(format!("usage: {CLI} {USAGE}").into()),
    }
}

struct BoardArg {
    id: String,
    path: PathBuf,
    count: u32,
}

fn parse_board_arg(raw: &str) -> Result<BoardArg> {
    let (id, rest) = raw
        .split_once('=')
        .ok_or_else(|| format!("--board expects ID=FILE.sparksmith[:COUNT], got '{raw}'"))?;
    if id.is_empty() {
        return Err("--board id cannot be empty".into());
    }
    // Check for trailing `:COUNT` (keeping Windows/drive letters or colons safe by checking integer suffix).
    let (path_str, count) = match rest.rsplit_once(':') {
        Some((p, c)) if !p.is_empty() && c.bytes().all(|b| b.is_ascii_digit()) => {
            let n: u32 = c
                .parse()
                .map_err(|_| format!("invalid --board count '{c}'"))?;
            if n == 0 {
                return Err("--board count must be >= 1".into());
            }
            (p, n)
        }
        _ => (rest, 1u32),
    };
    Ok(BoardArg {
        id: id.to_owned(),
        path: PathBuf::from(path_str),
        count,
    })
}

fn run_mixed(args: &[String]) -> Result<()> {
    let mut assembly_path: Option<PathBuf> = None;
    let mut board_args: Vec<BoardArg> = Vec::new();
    let mut out_dir: Option<PathBuf> = None;
    let mut odb = false;
    let mut stem = String::from("mixed-panel");
    let mut request = MixedPanelSuggestRequest::default();

    let mut flags = args.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--assembly" => {
                let p = flags.next().ok_or("--assembly requires a file path")?;
                assembly_path = Some(PathBuf::from(p));
            }
            "--board" => {
                let raw = flags
                    .next()
                    .ok_or("--board requires ID=FILE.sparksmith[:COUNT]")?;
                board_args.push(parse_board_arg(raw)?);
            }
            "--out" => {
                let dir = flags.next().ok_or("--out requires a directory path")?;
                out_dir = Some(PathBuf::from(dir));
            }
            "--odb" => odb = true,
            "--stem" => {
                stem = flags.next().ok_or("--stem requires a name")?.clone();
            }
            "--max-x" => {
                let mm = parse_pos_mm(flags.next(), "--max-x")?;
                request.max_panel_x_nm = Some(Nm::from_mm_f64_rounded(mm)?);
            }
            "--max-y" => {
                let mm = parse_pos_mm(flags.next(), "--max-y")?;
                request.max_panel_y_nm = Some(Nm::from_mm_f64_rounded(mm)?);
            }
            "--rail" => {
                let mm = parse_pos_mm(flags.next(), "--rail")?;
                request.rail_width_nm = Some(Nm::from_mm_f64_rounded(mm)?);
            }
            "--prefer" => {
                let val = flags
                    .next()
                    .ok_or("--prefer requires auto|vscore|mouse_bite|hybrid")?;
                request.prefer_method = match val.as_str() {
                    "auto" => DepanelPreference::Auto,
                    "vscore" => DepanelPreference::VScore,
                    "mouse_bite" => DepanelPreference::MouseBite,
                    "hybrid" => DepanelPreference::Hybrid,
                    other => {
                        return Err(format!(
                            "invalid --prefer '{other}'; expected auto|vscore|mouse_bite|hybrid"
                        )
                        .into());
                    }
                };
            }
            other => return Err(format!("unknown option '{other}'; usage: {CLI} {USAGE}").into()),
        }
    }

    let out_dir =
        out_dir.ok_or_else(|| format!("--out OUT_DIR is required; usage: {CLI} {USAGE}"))?;

    let mut owned_projects: Vec<(String, String, Option<String>, Project, u32)> = Vec::new();
    if let Some(asm_p) = &assembly_path {
        let (spec, loaded) = assembly::load_assembly_and_projects(asm_p)?;
        if stem == "mixed-panel" {
            let cleaned: String = spec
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
            if !cleaned.trim_matches('_').is_empty() {
                stem = cleaned;
            }
        }
        let defaults = spec.panel_defaults.as_ref();
        for b in &spec.boards {
            let count = defaults
                .and_then(|d| d.counts.get(&b.id).copied())
                .unwrap_or(1)
                .max(1);
            if let Some(proj) = loaded.get(&b.id) {
                owned_projects.push((
                    b.id.clone(),
                    b.effective_prefix().to_owned(),
                    Some(b.project_path.clone()),
                    proj.clone(),
                    count,
                ));
            }
        }
    }
    for ba in board_args {
        let editor_file = sparksmith_io::persistence::read_project(&ba.path).map_err(|e| {
            format!(
                "cannot load board '{}' from '{}': {e}",
                ba.id,
                ba.path.display()
            )
        })?;
        owned_projects.push((
            ba.id.clone(),
            ba.id,
            Some(ba.path.display().to_string()),
            editor_file.project,
            ba.count,
        ));
    }

    if owned_projects.is_empty() {
        return Err(format!(
            "specify --assembly FILE.sparksmith-asm.json or at least one --board ID=FILE.sparksmith; usage: {CLI} {USAGE}"
        )
        .into());
    }

    let inputs: Vec<MixedBoardInput<'_>> = owned_projects
        .iter()
        .map(|(id, prefix, path, proj, count)| MixedBoardInput {
            id: id.as_str(),
            prefix: prefix.as_str(),
            title: None,
            project_path: path.as_deref(),
            project: proj,
            count: *count,
        })
        .collect();
    let project_refs: BTreeMap<String, &Project> = owned_projects
        .iter()
        .map(|(id, _, _, proj, _)| (id.clone(), proj))
        .collect();

    let suggestion = mixed_panel::suggest_mixed(&inputs, &request)?;
    let opts = FabricationOptions {
        outputs: Outputs {
            odb,
            ..Outputs::default()
        },
        ..FabricationOptions::default()
    };
    let files =
        mixed_panel::generate_mixed_panel(&project_refs, &suggestion.resolved, &opts, &stem)?;

    std::fs::create_dir_all(&out_dir)?;
    let mut written = Vec::with_capacity(files.len() + 1);
    for f in &files {
        let target = Path::new(&out_dir).join(&f.name);
        std::fs::write(&target, &f.bytes)?;
        written.push(f.name.clone());
    }
    let spec_path = Path::new(&out_dir).join(format!("{stem}-panel-spec.json"));
    std::fs::write(&spec_path, serde_json::to_string_pretty(&suggestion.spec)?)?;
    written.push(format!("{stem}-panel-spec.json"));

    print(&json!({
        "panel_width_mm": suggestion.panel_width_nm.to_mm_f64(),
        "panel_height_mm": suggestion.panel_height_nm.to_mm_f64(),
        "distinct_boards": suggestion.distinct_boards,
        "unit_count": suggestion.unit_count,
        "utilization_ppm": suggestion.utilization_ppm,
        "vscore_lines": suggestion.resolved.vscores.len(),
        "routed_slots": suggestion.resolved.routed_slots.len(),
        "mouse_bite_holes": suggestion.resolved.mouse_bite_holes.len(),
        "tooling_holes": suggestion.resolved.tooling_holes.len(),
        "fiducials": suggestion.resolved.fiducials.len(),
        "check_findings": suggestion.check_findings,
        "output_dir": out_dir.display().to_string(),
        "files": written,
    }))
}

fn parse_pos_mm(arg: Option<&String>, flag: &str) -> Result<f64> {
    let raw = arg.ok_or_else(|| format!("{flag} requires a positive number in mm"))?;
    let val: f64 = raw
        .parse()
        .map_err(|_| format!("invalid {flag} value '{raw}'"))?;
    if !val.is_finite() || val <= 0.0 {
        return Err(format!("{flag} must be a positive finite number").into());
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};

    #[test]
    fn cli_panel_mixed_generates_gerbers_cpl_bom_and_odb() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("sub.sparksmith");
        let out_dir = dir.path().join("panel-out");

        let mut e1 = Engine::demo()?.project().clone();
        e1.board_size = [50.0, 35.0];
        let mut e2 = Engine::demo()?.project().clone();
        e2.board_size = [30.0, 20.0];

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

        run(&[
            "mixed".into(),
            "--board".into(),
            format!("B1={}", p1.display()),
            "--board".into(),
            format!("B2={}:2", p2.display()),
            "--out".into(),
            out_dir.display().to_string(),
            "--odb".into(),
            "--stem".into(),
            "duo".into(),
        ])?;

        assert!(out_dir.join("duo-panel-spec.json").is_file());
        assert!(out_dir.join("duo-profile.gbr").is_file());
        assert!(out_dir.join("duo-pos-top.csv").is_file());
        assert!(out_dir.join("duo-bom.csv").is_file());
        assert!(out_dir.join("duo-odb.tgz").is_file());
        Ok(())
    }
}
