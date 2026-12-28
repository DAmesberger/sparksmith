//! `cargo xtask clean-room`: no third-party EDA library data in the repository.
//!
//! Sparksmith does not copy KiCad libraries (CC-BY-SA) or library data of other EDA tools
//! (see `skills/sparksmith-libraries/SKILL.md#clean-room-sources`). Fixtures are original
//! synthetic data. The gate lists tracked and untracked-but-not-ignored files and fails on
//! EDA library file extensions, or on file contents that start like an EDA library or
//! design file. It cannot recognise data that was retyped by hand; review still applies.
use crate::{Result, root};
use std::fs::File;
use std::io::Read;
use std::process::Command;

/// Library and design file extensions of other EDA tools, compared case-insensitively.
const EXTENSIONS: &[&str] = &[
    "kicad_sym",
    "kicad_mod",
    "kicad_pcb",
    "kicad_sch",
    "kicad_pro",
    "kicad_dru",
    "schlib",
    "pcblib",
    "intlib",
    "schdoc",
    "pcbdoc",
    "lbr",
    "olb",
    "dcm",
];

/// 3D model formats (D1/D2, FD11): vendor and EDA models carry their own
/// licences, so a model file is refused unless it is an original fixture
/// listed in [`ORIGINAL_MODELS`].
const MODEL_EXTENSIONS: &[&str] = &["step", "stp", "glb", "gltf", "wrl"];

/// Repository paths of original model fixtures (authored for Sparksmith),
/// each reviewed when added.
const ORIGINAL_MODELS: &[&str] = &[];

/// Leading markers of EDA library and design files. Spelled in two parts so this source
/// file does not match itself.
const MARKERS: &[(&str, &str)] = &[
    ("(kicad_", "symbol_lib"),
    ("(kicad_", "pcb"),
    ("(kicad_", "sch"),
    ("EESchema-", "LIBRARY"),
    ("PCBNEW-", "LibModule"),
    ("(foot", "print \""),
    ("(mod", "ule \""),
];

/// Only the start of each file is inspected; the markers above are file headers.
const HEAD_BYTES: usize = 256;
const MAX_FILES: usize = 100_000;

pub fn check() -> Result<()> {
    let root = root()?;
    let paths = list_files(&root)?;
    let markers: Vec<String> = MARKERS.iter().map(|(a, b)| format!("{a}{b}")).collect();
    let mut violations = Vec::new();
    let mut count = 0usize;
    for path in paths {
        count += 1;
        if count > MAX_FILES {
            return Err("clean-room: too many files to check".into());
        }
        let lower = path.to_ascii_lowercase();
        if let Some(ext) = EXTENSIONS
            .iter()
            .find(|e| lower.ends_with(&format!(".{e}")))
        {
            violations.push(format!("{path}: EDA library/design file type `.{ext}`"));
            continue;
        }
        if let Some(ext) = MODEL_EXTENSIONS
            .iter()
            .find(|e| lower.ends_with(&format!(".{e}")))
            && !ORIGINAL_MODELS.contains(&path.as_str())
        {
            violations.push(format!(
                "{path}: 3D model file `.{ext}` that is not a listed original fixture (xtask/src/clean_room.rs ORIGINAL_MODELS)"
            ));
            continue;
        }
        let full = root.join(&path);
        if !full.is_file() {
            continue;
        }
        let mut head = Vec::with_capacity(HEAD_BYTES);
        File::open(&full)?
            .take(HEAD_BYTES as u64)
            .read_to_end(&mut head)?;
        let text = String::from_utf8_lossy(&head);
        let start = text.trim_start();
        if let Some(marker) = markers.iter().find(|m| start.starts_with(m.as_str())) {
            violations.push(format!("{path}: starts like EDA library data (`{marker}`)"));
        }
    }
    if violations.is_empty() {
        println!("clean-room: {count} files contain no EDA library data");
        return Ok(());
    }
    Err(format!(
        "third-party EDA library data is not allowed (skills/sparksmith-libraries/SKILL.md#clean-room-sources):\n  {}",
        violations.join("\n  ")
    )
    .into())
}

fn list_files(root: &std::path::Path) -> Result<Vec<String>> {
    if root.join(".git").exists() {
        let listed = Command::new("git")
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .current_dir(root)
            .output()?;
        if listed.status.success() {
            return Ok(listed
                .stdout
                .split(|b| *b == 0)
                .filter(|p| !p.is_empty())
                .map(|raw| String::from_utf8_lossy(raw).into_owned())
                .collect());
        }
    }
    let mut out = Vec::new();
    walk_files(root, root, &mut out)?;
    out.sort();
    Ok(out)
}

fn walk_files(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".git" || name == "target" || name == "node_modules" {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            walk_files(root, &path, out)?;
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}
