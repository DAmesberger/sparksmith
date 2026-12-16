//! `panel mixed`: heterogeneous / mixed-board smart panelization and atomic
//! staged Gerber X2 / Excellon / native multi-step ODB++ / unified CPL & BOM
//! export via `sparksmith_io::fabrication::export_mixed_panel_staged`.
use super::{Result, assembly, print};
use serde_json::json;
use sparksmith_core::fabrication::mixed_panel::MixedPanelSuggestRequest;
use sparksmith_core::fabrication::panel_suggest::DepanelPreference;
use sparksmith_core::fabrication::{
    FabricationOptions, Outputs, ReleaseCapabilities, ReleaseKind, ReleasePlan,
};
use sparksmith_core::format::EditorFile;
use sparksmith_core::layout::CheckSettings;
use sparksmith_core::product::SHORT_NAME as CLI;
use sparksmith_core::rules::RuleProfile;
use sparksmith_core::units::Nm;
use sparksmith_io::fabrication::{
    MixedPanelBoard, MixedPanelExportRequest, export_mixed_panel_staged, plan_mixed_panel,
};
use sparksmith_io::rule_profiles::{self, ProfileLibrary};
use sparksmith_io::settings::UserDirs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

/// The usage line(s).
pub const USAGE: &str =
    "panel mixed (--assembly FILE.sparksmith-asm.json | --board ID=FILE.sparksmith[:COUNT]...)
      --out OUT_DIR|OUT.zip [--zip] [--odb] [--profile ID] [--max-x MM] [--max-y MM]
      [--rail MM] [--prefer auto|vscore|mouse_bite|hybrid] [--stem NAME]
                                   pack multiple distinct boards onto one shared fab panel
                                   with real per-board preflight + readback and write merged
                                   Gerber X2, V-score, routing, Excellon, unified CPL/BOM,
                                   and optional multi-step ODB++ .tgz";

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

fn resolve_profile(spec: &str) -> Result<RuleProfile> {
    let p = Path::new(spec);
    if p.is_file() {
        return Ok(rule_profiles::read_profile_file(p)?);
    }
    let library = ProfileLibrary::from_dirs(&UserDirs::from_env()?)?;
    Ok(library.get(spec)?)
}

fn refill_loaded_fills(project: &mut sparksmith_core::model::Project) -> Result<()> {
    let mut cache = sparksmith_core::layout::fill::FillCache::default();
    let computed = sparksmith_core::layout::fill::compute_stale(project, &mut cache)?;
    for (id, copper) in computed {
        if let Some(fill) = project.fills.iter_mut().find(|f| f.id == id) {
            fill.computed = Some(copper);
        }
    }
    Ok(())
}

struct LoadedBoard {
    id: String,
    prefix: String,
    title: Option<String>,
    project_path: Option<String>,
    file: EditorFile,
    count: u32,
}

fn run_mixed(args: &[String]) -> Result<()> {
    let mut assembly_path: Option<PathBuf> = None;
    let mut board_args: Vec<BoardArg> = Vec::new();
    let mut out_path: Option<PathBuf> = None;
    let mut zip = false;
    let mut odb = false;
    let mut profile_arg: Option<String> = None;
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
                let dir = flags
                    .next()
                    .ok_or("--out requires a directory or .zip path")?;
                out_path = Some(PathBuf::from(dir));
            }
            "--zip" => zip = true,
            "--odb" => odb = true,
            "--profile" => match flags.next() {
                Some(id) if !id.starts_with("--") => profile_arg = Some(id.clone()),
                _ => return Err("--profile needs a profile id or file".into()),
            },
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

    let out_path = out_path
        .ok_or_else(|| format!("--out OUT_DIR|OUT.zip is required; usage: {CLI} {USAGE}"))?;
    if out_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        zip = true;
    }

    let profile = match profile_arg.as_deref() {
        Some(spec) => Some(resolve_profile(spec)?),
        None => None,
    };

    let mut owned_boards: Vec<LoadedBoard> = Vec::new();
    if let Some(asm_p) = &assembly_path {
        let (spec, mut loaded) = assembly::load_assembly_and_editor_files(asm_p)?;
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
            if let Some(mut file) = loaded.remove(&b.id) {
                refill_loaded_fills(&mut file.project)?;
                owned_boards.push(LoadedBoard {
                    id: b.id.clone(),
                    prefix: b.effective_prefix().to_owned(),
                    title: b.title.clone(),
                    project_path: b.project_path.clone(),
                    file,
                    count,
                });
            }
        }
    }
    for ba in board_args {
        let mut editor_file = sparksmith_io::persistence::read_project(&ba.path).map_err(|e| {
            format!(
                "cannot load board '{}' from '{}': {e}",
                ba.id,
                ba.path.display()
            )
        })?;
        refill_loaded_fills(&mut editor_file.project)?;
        owned_boards.push(LoadedBoard {
            id: ba.id.clone(),
            prefix: ba.id,
            title: None,
            project_path: Some(ba.path.display().to_string()),
            file: editor_file,
            count: ba.count,
        });
    }

    if owned_boards.is_empty() {
        return Err(format!(
            "specify --assembly FILE.sparksmith-asm.json or at least one --board ID=FILE.sparksmith; usage: {CLI} {USAGE}"
        )
        .into());
    }

    let boards: Vec<MixedPanelBoard<'_>> = owned_boards
        .iter()
        .map(|b| MixedPanelBoard {
            id: b.id.as_str(),
            prefix: b.prefix.as_str(),
            title: b.title.as_deref(),
            project_path: b.project_path.as_deref(),
            project: &b.file.project,
            drafts: &b.file.drafts,
            count: b.count,
        })
        .collect();

    let plan = plan_mixed_panel(&boards, &request)?;
    let outputs = Outputs {
        odb,
        ..ReleaseCapabilities::for_kind(ReleaseKind::MixedPanel).default_outputs()
    };
    ReleasePlan::resolve(ReleaseKind::MixedPanel, outputs)?;
    let opts = FabricationOptions {
        outputs,
        ..FabricationOptions::default()
    };
    let export_req = MixedPanelExportRequest {
        output: out_path.clone(),
        zip,
        stem,
        profile,
        options: opts,
        boards: &boards,
        plan: &plan,
    };
    let exported = export_mixed_panel_staged(&export_req, &CheckSettings::default(), &mut |_| {
        ControlFlow::Continue(())
    })?;
    let suggestion = &plan.suggestion;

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
        "input_fingerprint": exported.input_fingerprint,
        "revision": exported.revision,
        "output_dir": out_path.display().to_string(),
        "zip": zip,
        "files": exported.report.files,
        "preflight": exported.report.preflight,
        "board_preflights": exported.board_preflights,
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
    use sparksmith_core::format::{EditorFile, FILE_VERSION};

    fn showcase_project() -> Result<sparksmith_core::model::Project> {
        let engine = sparksmith_automation::session::showcase(
            sparksmith_core::library::standards::Context::fixture()?,
            &sparksmith_core::StackupPresets::fixture()?,
            sparksmith_core::rules::fixtures::prototype()?,
        )?;
        Ok(engine.project().clone())
    }

    #[test]
    fn cli_panel_mixed_staged_exports_directory_odb_and_zip() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let dir = tempfile::tempdir()?;
        let p1 = dir.path().join("main.sparksmith");
        let p2 = dir.path().join("sub.sparksmith");
        let out_dir = dir.path().join("panel-out");
        let out_zip = dir.path().join("panel-out.zip");

        let e1 = showcase_project()?;
        let e2 = showcase_project()?;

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

        run(&[
            "mixed".into(),
            "--board".into(),
            format!("B1={}", p1.display()),
            "--board".into(),
            format!("B2={}:2", p2.display()),
            "--out".into(),
            out_zip.display().to_string(),
            "--zip".into(),
            "--stem".into(),
            "duo".into(),
        ])?;
        assert!(out_zip.is_file());
        let zip_bytes = std::fs::read(&out_zip)?;
        assert!(zip_bytes.starts_with(b"PK\x03\x04"));
        Ok(())
    }
}
