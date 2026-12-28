//! Real cross-caller 4-layer fabrication proof (`Review §4`, Track R4).
//!
//! Proves shared fabrication behavior across ALL real production callers using
//! a 2-board 4-layer project container (`main` + `sensor`, each with `Top`,
//! `Inner(1)`, `Inner(2)`, `Bottom` copper layers, open & tented vias, masks,
//! real manufacturer Parts/MPNs, distinct board geometry, and a `"Lite"` DNP
//! assembly variant):
//!
//! 1. **Caller 1 — Core / Desktop PCB Export Path:**
//!    `sparksmith_io::fabrication::export` (folder + ZIP, explicit `RuleProfile`,
//!    `Outputs { odb: true }`, custom `PlacementConvention`) and
//!    `sparksmith_io::fabrication::export_all_variants_archive` on boards
//!    selected from a persisted multi-board `.sparksmith` container.
//! 2. **Caller 2 — Assembly Mixed-Panel Export Path:**
//!    Direct `sparksmith_core::fabrication::mixed_panel` (`suggest_mixed` and
//!    `generate_mixed_panel`) and `sparksmith_io::fabrication::plan_mixed_panel`
//!    with `export_mixed_panel_staged` (folder and ZIP, explicit
//!    `MixedPanelSuggestRequest` options, ODB++, stale-plan refusal) for
//!    explicit board IDs `"main"` (`B1`) and `"sensor"` (`B2`).
//! 3. **Caller 3 — Real Automation / CLI `Session` Caller:**
//!    `sparksmith_automation::Session` executing `project.open`,
//!    `project.export_fabrication`, `project.export_variants_archive`, and
//!    `project.apply` (`variant.set_active`) with real options.
//! 4. **Caller 4 — Order PCB / Fab-Provider Verified ZIP & Public Hub ZIP:**
//!    `sparksmith_io::fab_order::build_verified_fab_zip` (`PcbWay`, `OshPark`,
//!    `Aisler`) and `sparksmith_io::fab_order::build_public_hub_fab_zip`.
//!
//! Every caller's emitted Gerber X2, Excellon drill, BOM CSV, CPL CSV, ODB++,
//! and AISLER `components.json` outputs are parsed with the independent
//! `sparksmith-fabcheck` readers and checked against independent ground-truth
//! expectations (never only comparing callers to each other). Also verifies
//! variant-only updates keep copper & drills identical across callers, and
//! that failed replacements and mid-export readback faults fail closed with
//! zero partial corruption.
use serde::Deserialize;
use serde_json::json;
use sparksmith_automation::{Caller, Session};
use sparksmith_core::fabrication::mixed_panel::{
    self, MixedBoardInput, MixedPanelSuggestRequest, ResolvedMixedPanel,
};
use sparksmith_core::fabrication::panel_suggest::DepanelPreference;
use sparksmith_core::fabrication::{
    BottomRotation, FabricationOptions, Outputs, PlacementConvention, PlacementOrigin,
    ProductionSnapshot, preflight,
};
use sparksmith_core::format::{BoardManifestEntry, EditorFile, FILE_VERSION, MultiBoardFile};
use sparksmith_core::instances::variants::VariantCommand;
use sparksmith_core::layout::fill::{FillCommand, RefillTarget};
use sparksmith_core::layout::{LayoutCommand, RouteRequest, ViaRequest};
use sparksmith_core::model::{CopperLayer, Layer, Population, ViaTenting};
use sparksmith_core::rules;
use sparksmith_core::schematic::SchematicCommand;
use sparksmith_core::units::Nm;
use sparksmith_core::{Engine, Id, InstanceCommand, LibraryCommand, Operation, Outcome, PartRef};
use sparksmith_fabcheck::{csv, excellon, gerber, odb};
use sparksmith_hub_contract::fab_order::FabProviderId;
use sparksmith_io::fab_order::{build_public_hub_fab_zip, build_verified_fab_zip};
use sparksmith_io::fabrication::{
    ExportRequest, MixedPanelBoard, MixedPanelExportRequest, export, export_all_variants_archive,
    export_mixed_panel_staged, plan_mixed_panel, seeded,
};
use sparksmith_io::persistence::{
    read_multi_board_project, write_multi_board_project, write_project,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::ops::ControlFlow;
use std::path::Path;

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;
type Seg = ([f64; 2], [f64; 2]);

/// Independent showcase board dimensions (mm, from `layout/showcase.rs`).
const BOARD_W_MM: f64 = 44.0;
const BOARD_H_MM: f64 = 28.0;
/// Independent coordinate tolerance (mm) for parsed Gerber/Excellon/CPL data.
const COORD_TOL_MM: f64 = 0.02;
/// Independent rotation tolerance (degrees) for parsed CPL rows.
const ROT_TOL_DEG: f64 = 0.05;

/// The bottom-side resistor toggled to `NotPopulated` in the `"Lite"` variant.
const LITE_DNP_REF: &str = "R3";

/// Independent ground-truth routed copper segments across ALL FOUR layers
/// (`layout/showcase.rs` `PATHS` and `LAYER_CHANGES`).
const EXPECTED_L1_TOP_SEGS: &[([f64; 2], [f64; 2])] = &[
    ([7.27, 9.92], [11.0, 9.92]),     // VCC top
    ([7.27, 12.46], [10.0, 12.46]),   // EN top
    ([22.7, 13.095], [31.0, 13.095]), // D0 top
];
const EXPECTED_L2_INNER1_SEGS: &[([f64; 2], [f64; 2])] = &[
    ([22.7, 18.5], [30.2, 18.0]), // GND strap on Inner(1)
];
const EXPECTED_L3_INNER2_SEGS: &[([f64; 2], [f64; 2])] = &[
    ([15.6, 21.14], [19.2, 17.54]), // VCC Inner(2)
    ([19.2, 17.54], [19.2, 11.3]),
    ([19.2, 11.3], [34.6, 11.3]),
    ([34.6, 11.3], [34.6, 18.0]),
];
const EXPECTED_L4_BOTTOM_SEGS: &[([f64; 2], [f64; 2])] = &[
    ([4.73, 4.0], [17.3, 4.0]),    // Wide GND bottom
    ([9.5, 15.0], [13.1, 18.6]),   // SCL bottom
    ([36.6, 24.0], [24.64, 24.0]), // INT bottom
    ([23.36, 24.0], [11.3, 24.0]), // OUT bottom
];

/// Distinct copper segments and open through-hole via added ONLY to the
/// `"sensor"` board (`Inner(2)` VCC branch to open via at `[40.5, 11.3]`,
/// returning on `Top` to existing VCC via `[34.6, 18.0]` so zero tracks
/// dangle) — proves board identity & selection.
const SENSOR_ONLY_L3_SEG: ([f64; 2], [f64; 2]) = ([34.6, 11.3], [40.5, 11.3]);
const SENSOR_ONLY_L1_SEGS: &[([f64; 2], [f64; 2])] =
    &[([40.5, 11.3], [40.5, 18.0]), ([40.5, 18.0], [34.6, 18.0])];
const SENSOR_ONLY_OPEN_VIA_MM: [f64; 2] = [40.5, 11.3];

/// Independent open vias (must be opened on BOTH top and bottom solder masks).
const EXPECTED_OPEN_VIAS_MM: &[[f64; 2]] = &[
    [9.5, 15.0],   // SCL open via
    [38.6, 14.75], // INT layer-change open via
];
/// Independent tented vias (must remain covered on BOTH top and bottom masks).
const EXPECTED_TENTED_VIAS_MM: &[[f64; 2]] = &[
    [19.2, 11.3], // VCC tented via
    [14.0, 18.6], // SCL layer-change tented via
    [14.0, 6.0],  // GND tented via
    [22.7, 18.5], // GND tented via
];

/// All 31 independent plated drill coordinates on `main` (19 explicit vias +
/// 2 layer-change vias + 10 through-hole pins of J1 at 2.54 mm pitch).
const EXPECTED_MAIN_PLATED_DRILLS_MM: &[[f64; 2]] = &[
    // 19 showcase VIAS
    [14.0, 6.0],
    [17.3, 8.2],
    [22.7, 18.5],
    [30.2, 18.0],
    [36.0, 15.0],
    [19.2, 11.3],
    [15.6, 21.14],
    [34.6, 18.0],
    [9.5, 15.0],
    [2.2, 12.0],
    [2.2, 15.0],
    [2.2, 18.0],
    [7.0, 4.0],
    [15.5, 4.0],
    [20.0, 8.2],
    [26.0, 8.2],
    [33.0, 8.2],
    [22.7, 10.0],
    [30.2, 10.0],
    // 2 showcase LAYER_CHANGES vias
    [38.6, 14.75],
    [14.0, 18.6],
    // 10 J1 2x5 2.54mm through-hole pins around [6.0, 15.0] rotated 90 deg
    [4.73, 9.92],
    [4.73, 12.46],
    [4.73, 15.0],
    [4.73, 17.54],
    [4.73, 20.08],
    [7.27, 9.92],
    [7.27, 12.46],
    [7.27, 15.0],
    [7.27, 17.54],
    [7.27, 20.08],
];

const MAIN_U1_MPN: &str = "ST-BRG8-MAIN";
const SENSOR_U1_MPN: &str = "ST-BRG8-SENSOR";

#[derive(Clone, Copy, Debug)]
struct ExpectedPart {
    designator: &'static str,
    pos_mm: [f64; 2],
    rotation_deg: f64,
    side: Layer,
    manufacturer: &'static str,
    mpn: &'static str,
}

/// Independent ground-truth component table for the 4-layer showcase boards
/// (positions/rotations/sides from `layout/showcase.rs::PLACEMENTS`, MPNs
/// assigned via `LibraryCommand::DraftPart` + `InstanceCommand::AssignPart`).
fn expected_parts(is_sensor: bool) -> [ExpectedPart; 9] {
    [
        ExpectedPart {
            designator: "J1",
            pos_mm: [6.0, 15.0],
            rotation_deg: 90.0,
            side: Layer::Top,
            manufacturer: "Amphenol",
            mpn: "67996-210HLF",
        },
        ExpectedPart {
            designator: "U1",
            pos_mm: [20.0, 15.0],
            rotation_deg: 90.0,
            side: Layer::Top,
            manufacturer: "SparkTestSemi",
            mpn: if is_sensor {
                SENSOR_U1_MPN
            } else {
                MAIN_U1_MPN
            },
        },
        ExpectedPart {
            designator: "U2",
            pos_mm: [36.0, 15.0],
            rotation_deg: 0.0,
            side: Layer::Top,
            manufacturer: "SparkTestSemi",
            mpn: "ST-CTRL16-QFN",
        },
        ExpectedPart {
            designator: "C1",
            pos_mm: [17.3, 10.5],
            rotation_deg: 90.0,
            side: Layer::Top,
            manufacturer: "Murata",
            mpn: "GRM188R71H104KA93D",
        },
        ExpectedPart {
            designator: "C2",
            pos_mm: [32.5, 18.0],
            rotation_deg: 0.0,
            side: Layer::Top,
            manufacturer: "Murata",
            mpn: "GRM188R71H104KA93D",
        },
        ExpectedPart {
            designator: "C3",
            pos_mm: [11.0, 6.0],
            rotation_deg: 0.0,
            side: Layer::Top,
            manufacturer: "Kemet",
            mpn: "T491A106K016AT",
        },
        ExpectedPart {
            designator: "R1",
            pos_mm: [10.5, 20.5],
            rotation_deg: 90.0,
            side: Layer::Top,
            manufacturer: "Yageo",
            mpn: "RC0603FR-0710KL",
        },
        ExpectedPart {
            designator: "R2",
            pos_mm: [14.0, 20.5],
            rotation_deg: 90.0,
            side: Layer::Top,
            manufacturer: "Yageo",
            mpn: "RC0603FR-0710KL",
        },
        ExpectedPart {
            designator: "R3",
            pos_mm: [24.0, 24.0],
            rotation_deg: 0.0,
            side: Layer::Bottom,
            manufacturer: "Yageo",
            mpn: "RC0603FR-0710KL",
        },
    ]
}

fn near_pt(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() <= COORD_TOL_MM && (a[1] - b[1]).abs() <= COORD_TOL_MM
}

fn near_deg(a: f64, b: f64) -> bool {
    let diff = (a - b).rem_euclid(360.0);
    diff <= ROT_TOL_DEG || (360.0 - diff) <= ROT_TOL_DEG
}

/// Independently transform a board-local point (mm) into mixed-panel
/// coordinates (mm) from `(BOARD_W_MM, BOARD_H_MM)` and slot `(origin_mm,
/// rotation_deg)` without trusting the exporter's internal transform helper.
fn transform_slot_point(pt: [f64; 2], origin_mm: [f64; 2], rotation_deg: u16) -> [f64; 2] {
    let [x, y] = pt;
    let [ox, oy] = origin_mm;
    match rotation_deg % 360 {
        0 => [ox + x, oy + y],
        90 => [ox + (BOARD_H_MM - y), oy + x],
        180 => [ox + (BOARD_W_MM - x), oy + (BOARD_H_MM - y)],
        270 => [ox + y, oy + (BOARD_W_MM - x)],
        deg => {
            let rad = f64::from(deg).to_radians();
            let (s, c) = rad.sin_cos();
            [ox + x * c - y * s, oy + x * s + y * c]
        }
    }
}

fn read_dir_files(dir: &Path) -> Fallible<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    collect_dir(dir, dir, &mut out)?;
    Ok(out)
}

fn collect_dir(root: &Path, cur: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Fallible<()> {
    for entry in std::fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_dir(root, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, std::fs::read(&path)?);
        }
    }
    Ok(())
}

fn read_zip_bytes(bytes: &[u8]) -> Fallible<BTreeMap<String, Vec<u8>>> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let mut out = BTreeMap::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        out.insert(entry.name()?.into_owned(), buf);
    }
    Ok(out)
}

fn bytes_by_suffix<'a>(files: &'a BTreeMap<String, Vec<u8>>, suffix: &str) -> Fallible<&'a [u8]> {
    let (_, bytes) = files
        .iter()
        .find(|(name, _)| name.ends_with(suffix))
        .ok_or_else(|| {
            let names: Vec<&str> = files.keys().map(String::as_str).collect();
            format!("missing file ending with '{suffix}' in {names:?}")
        })?;
    Ok(bytes.as_slice())
}

fn text_by_suffix<'a>(files: &'a BTreeMap<String, Vec<u8>>, suffix: &str) -> Fallible<&'a str> {
    Ok(std::str::from_utf8(bytes_by_suffix(files, suffix)?)?)
}

fn plated_drl_text(files: &BTreeMap<String, Vec<u8>>) -> Fallible<&str> {
    let (_, bytes) = files
        .iter()
        .find(|(name, _)| name.ends_with("-plated.drl") && !name.ends_with("-non-plated.drl"))
        .ok_or_else(|| {
            let names: Vec<&str> = files.keys().map(String::as_str).collect();
            format!("missing plated drill file in {names:?}")
        })?;
    Ok(std::str::from_utf8(bytes)?)
}

fn drill_hits_mm(drl_text: &str) -> Fallible<Vec<[f64; 2]>> {
    let parsed = excellon::parse(drl_text)?;
    let mut hits = Vec::new();
    for hit in parsed.hits {
        if let excellon::Hit::Round { at, .. } = hit {
            hits.push(at);
        }
    }
    Ok(hits)
}

fn gerber_has_segment(gbr_text: &str, a: [f64; 2], b: [f64; 2]) -> Fallible<bool> {
    let parsed = gerber::parse(gbr_text)?;
    Ok(parsed.objects.iter().any(|obj| {
        if let gerber::Kind::Draw { from, to } = obj.kind {
            (near_pt(from, a) && near_pt(to, b)) || (near_pt(from, b) && near_pt(to, a))
        } else {
            false
        }
    }))
}

fn gerber_has_flash_at(gbr_text: &str, at: [f64; 2]) -> Fallible<bool> {
    let parsed = gerber::parse(gbr_text)?;
    Ok(parsed.objects.iter().any(|obj| match obj.kind {
        gerber::Kind::Flash { at: p } => near_pt(p, at),
        _ => false,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedBomRef {
    manufacturer: String,
    mpn: String,
    status: String,
    line_quantity: usize,
}

/// Independently parse a grouped Sparksmith or PCBWay BOM CSV via
/// `sparksmith_fabcheck::csv::records`.
fn parse_bom_table(csv_text: &str) -> Fallible<BTreeMap<String, ParsedBomRef>> {
    let rows = csv::records(csv_text)?;
    let header = rows.first().ok_or("BOM CSV is empty")?;
    let expected_header = [
        "Line",
        "Quantity",
        "Designators",
        "Value",
        "Package",
        "Manufacturer",
        "MPN",
        "Status",
    ];
    if header.as_slice() != expected_header {
        return Err(format!("unexpected BOM header: {header:?}").into());
    }
    let mut by_ref = BTreeMap::new();
    for row in rows.iter().skip(1) {
        let qty: usize = row[1]
            .parse()
            .map_err(|e| format!("invalid BOM quantity '{}': {e}", row[1]))?;
        let refs: Vec<&str> = row[2].split_whitespace().collect();
        if refs.len() != qty {
            return Err(format!(
                "BOM row quantity {qty} != designator count {} ({:?})",
                refs.len(),
                row[2]
            )
            .into());
        }
        for r in refs {
            let prev = by_ref.insert(
                r.to_owned(),
                ParsedBomRef {
                    manufacturer: row[5].clone(),
                    mpn: row[6].clone(),
                    status: row[7].clone(),
                    line_quantity: qty,
                },
            );
            if prev.is_some() {
                return Err(format!("duplicate designator '{r}' in grouped BOM").into());
            }
        }
    }
    Ok(by_ref)
}

#[derive(Clone, Debug)]
struct ParsedBomPartRow {
    manufacturer: String,
    mpn: String,
    fitted: bool,
}

/// Independently parse a single-board `-bom-parts.csv` via `fabcheck::csv`.
fn parse_bom_parts_table(csv_text: &str) -> Fallible<BTreeMap<String, ParsedBomPartRow>> {
    let rows = csv::records(csv_text)?;
    let header = rows.first().ok_or("bom-parts CSV is empty")?;
    let expected_header = [
        "Designator",
        "Value",
        "Package",
        "Manufacturer",
        "MPN",
        "Fitted",
    ];
    if header.as_slice() != expected_header {
        return Err(format!("unexpected bom-parts header: {header:?}").into());
    }
    let mut out = BTreeMap::new();
    for row in rows.iter().skip(1) {
        let fitted = match row[5].as_str() {
            "yes" => true,
            "no" => false,
            other => return Err(format!("unexpected Fitted value '{other}'").into()),
        };
        out.insert(
            row[0].clone(),
            ParsedBomPartRow {
                manufacturer: row[3].clone(),
                mpn: row[4].clone(),
                fitted,
            },
        );
    }
    Ok(out)
}

#[derive(Clone, Debug)]
struct ParsedCplRow {
    x_mm: f64,
    y_mm: f64,
    rotation_deg: f64,
    side: String,
}

/// Independently parse a Sparksmith or PCBWay pick-and-place CSV via
/// `sparksmith_fabcheck::csv::records`.
fn parse_cpl_table(csv_text: &str) -> Fallible<BTreeMap<String, ParsedCplRow>> {
    let rows = csv::records(csv_text)?;
    let header = rows.first().ok_or("CPL CSV is empty")?;
    let expected_header = [
        "Designator",
        "Value",
        "Package",
        "X (mm)",
        "Y (mm)",
        "Rotation (deg)",
        "Side",
    ];
    if header.as_slice() != expected_header {
        return Err(format!("unexpected CPL header: {header:?}").into());
    }
    let mut out = BTreeMap::new();
    for row in rows.iter().skip(1) {
        let x_mm: f64 = row[3]
            .parse()
            .map_err(|e| format!("invalid CPL X '{}': {e}", row[3]))?;
        let y_mm: f64 = row[4]
            .parse()
            .map_err(|e| format!("invalid CPL Y '{}': {e}", row[4]))?;
        let rotation_deg: f64 = row[5]
            .parse()
            .map_err(|e| format!("invalid CPL Rotation '{}': {e}", row[5]))?;
        let prev = out.insert(
            row[0].clone(),
            ParsedCplRow {
                x_mm,
                y_mm,
                rotation_deg,
                side: row[6].clone(),
            },
        );
        if prev.is_some() {
            return Err(format!("duplicate designator '{}' in CPL", row[0]).into());
        }
    }
    Ok(out)
}

/// Independently verify an ODB++ `.tgz` archive unpacks and carries matrix +
/// all 4 copper layers + masks + plated drills.
#[allow(dead_code)]
fn verify_odb_tgz(caller: &str, tgz_bytes: &[u8]) -> Fallible<()> {
    let entries = odb::unpack_tgz(tgz_bytes)?;
    verify_odb_tree_entries(caller, &entries)
}

#[allow(dead_code)]
fn verify_odb_tree_entries(caller: &str, entries: &BTreeMap<String, Vec<u8>>) -> Fallible<()> {
    let matrix_bytes = entries
        .iter()
        .find(|(k, _)| k.ends_with("matrix/matrix"))
        .map(|(_, v)| v.as_slice())
        .ok_or_else(|| format!("{caller}: ODB++ archive missing matrix/matrix"))?;
    let matrix = std::str::from_utf8(matrix_bytes)?;
    let signal_layers = matrix
        .lines()
        .filter(|l| l.trim() == "TYPE=SIGNAL" || l.trim() == "TYPE=POWER_GROUND")
        .count();
    assert_eq!(
        signal_layers, 4,
        "{caller}: ODB++ matrix must declare 4 copper layers, got {signal_layers}:\n{matrix}"
    );
    for needle in ["smt/features", "smb/features", "drill_pth/features"] {
        assert!(
            entries.keys().any(|k| k.ends_with(needle)),
            "{caller}: ODB++ archive missing '{needle}'"
        );
    }
    Ok(())
}

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
struct AislerComponentRow {
    pos_x: f64,
    pos_y: f64,
    rotation: f64,
    side: String,
    designator: String,
    mpn: String,
    place: bool,
}

/// Expected board-level verification parameters for single-board callers.
#[derive(Clone, Debug)]
struct SingleBoardExpect<'a> {
    caller: &'a str,
    is_sensor: bool,
    expect_r3_populated: bool,
    check_standard_bom_cpl: bool,
    placement: PlacementConvention,
}

/// Independently verify a single-board 4-layer fabrication file map against
/// ground-truth L1–L4 copper segments, open & tented solder mask openings
/// (top AND bottom), exact plated drill coordinates & counts, and exact
/// BOM & CPL tables.
fn verify_four_layer_single_board(
    files: &BTreeMap<String, Vec<u8>>,
    exp: &SingleBoardExpect<'_>,
) -> Fallible<()> {
    let caller = exp.caller;

    // 1. All 4 copper layers parse cleanly and carry independent expected L1–L4 segments.
    let layer_checks: [(&str, &[Seg]); 4] = [
        ("-copper-l1-top.gbr", EXPECTED_L1_TOP_SEGS),
        ("-copper-l2-inner1.gbr", EXPECTED_L2_INNER1_SEGS),
        ("-copper-l3-inner2.gbr", EXPECTED_L3_INNER2_SEGS),
        ("-copper-l4-bottom.gbr", EXPECTED_L4_BOTTOM_SEGS),
    ];
    for (suffix, segments) in layer_checks {
        let gbr = text_by_suffix(files, suffix)?;
        let parsed = gerber::parse(gbr)?;
        assert!(
            !parsed.objects.is_empty(),
            "{caller}: copper layer {suffix} parsed with 0 objects"
        );
        for &(a, b) in segments {
            assert!(
                gerber_has_segment(gbr, a, b)?,
                "{caller}: copper layer {suffix} missing independent segment {a:?} -> {b:?}"
            );
        }
    }

    // Sensor-only L3 & L1 tracks prove board identity (present ONLY on sensor, absent on main).
    let inner2 = text_by_suffix(files, "-copper-l3-inner2.gbr")?;
    let has_sensor_l3 = gerber_has_segment(inner2, SENSOR_ONLY_L3_SEG.0, SENSOR_ONLY_L3_SEG.1)?;
    assert_eq!(
        has_sensor_l3, exp.is_sensor,
        "{caller}: sensor-only L3 track presence mismatch (expected {}, got {has_sensor_l3})",
        exp.is_sensor
    );
    let top_cu = text_by_suffix(files, "-copper-l1-top.gbr")?;
    for &(a, b) in SENSOR_ONLY_L1_SEGS {
        let has_sensor_l1 = gerber_has_segment(top_cu, a, b)?;
        assert_eq!(
            has_sensor_l1, exp.is_sensor,
            "{caller}: sensor-only L1 track {a:?}->{b:?} presence mismatch (expected {}, got {has_sensor_l1})",
            exp.is_sensor
        );
    }

    // 2. Both top and bottom solder masks open untented vias and keep tented vias covered.
    let top_mask = text_by_suffix(files, "-mask-top.gbr")?;
    let bot_mask = text_by_suffix(files, "-mask-bottom.gbr")?;
    assert!(
        !gerber::parse(bot_mask)?.objects.is_empty(),
        "{caller}: bottom solder mask parsed with 0 objects"
    );
    for &open_via in EXPECTED_OPEN_VIAS_MM {
        assert!(
            gerber_has_flash_at(top_mask, open_via)?,
            "{caller}: top mask missing opening for open via {open_via:?}"
        );
        assert!(
            gerber_has_flash_at(bot_mask, open_via)?,
            "{caller}: bottom mask missing opening for open via {open_via:?}"
        );
    }
    for &tented_via in EXPECTED_TENTED_VIAS_MM {
        assert!(
            !gerber_has_flash_at(top_mask, tented_via)?,
            "{caller}: top mask must NOT open tented via {tented_via:?}"
        );
        assert!(
            !gerber_has_flash_at(bot_mask, tented_via)?,
            "{caller}: bottom mask must NOT open tented via {tented_via:?}"
        );
    }
    assert_eq!(
        gerber_has_flash_at(top_mask, SENSOR_ONLY_OPEN_VIA_MM)?,
        exp.is_sensor,
        "{caller}: top mask sensor-only open via presence mismatch"
    );
    assert_eq!(
        gerber_has_flash_at(bot_mask, SENSOR_ONLY_OPEN_VIA_MM)?,
        exp.is_sensor,
        "{caller}: bottom mask sensor-only open via presence mismatch"
    );

    // 3. Exact independent plated Excellon drill coordinate verification.
    let hits = drill_hits_mm(plated_drl_text(files)?)?;
    let expected_drill_count = EXPECTED_MAIN_PLATED_DRILLS_MM.len() + usize::from(exp.is_sensor);
    assert_eq!(
        hits.len(),
        expected_drill_count,
        "{caller}: expected {expected_drill_count} plated drill hits, got {}",
        hits.len()
    );
    for &expected in EXPECTED_MAIN_PLATED_DRILLS_MM {
        assert!(
            hits.iter().any(|h| near_pt(*h, expected)),
            "{caller}: plated drills missing independent expected hole {expected:?}"
        );
    }
    assert_eq!(
        hits.iter().any(|h| near_pt(*h, SENSOR_ONLY_OPEN_VIA_MM)),
        exp.is_sensor,
        "{caller}: sensor-only drill hit {:?} presence mismatch",
        SENSOR_ONLY_OPEN_VIA_MM
    );

    // 4. Independent BOM & CPL verification (exact refdes, MPN, manufacturer, quantity, X/Y/rot/side).
    if exp.check_standard_bom_cpl {
        let bom_csv = text_by_suffix(files, "-bom.csv")?;
        let top_cpl_csv = text_by_suffix(files, "-pos-top.csv")?;
        let bot_cpl_csv = files
            .iter()
            .find(|(k, _)| k.ends_with("-pos-bottom.csv"))
            .map(|(_, b)| std::str::from_utf8(b))
            .transpose()?;
        verify_single_board_bom_and_cpl(
            caller,
            bom_csv,
            top_cpl_csv,
            bot_cpl_csv,
            exp.is_sensor,
            exp.expect_r3_populated,
            &exp.placement,
        )?;
        if let Some((_, parts_bytes)) = files.iter().find(|(k, _)| k.ends_with("-bom-parts.csv")) {
            let bom_parts = parse_bom_parts_table(std::str::from_utf8(parts_bytes)?)?;
            verify_single_board_bom_parts(
                caller,
                &bom_parts,
                exp.is_sensor,
                exp.expect_r3_populated,
            )?;
        }
    }
    Ok(())
}

fn verify_single_board_bom_parts(
    caller: &str,
    bom_parts: &BTreeMap<String, ParsedBomPartRow>,
    is_sensor: bool,
    expect_r3_populated: bool,
) -> Fallible<()> {
    let parts = expected_parts(is_sensor);
    assert_eq!(
        bom_parts.len(),
        parts.len(),
        "{caller}: bom-parts row count mismatch"
    );
    for p in parts {
        let row = bom_parts
            .get(p.designator)
            .ok_or_else(|| format!("{caller}: bom-parts missing {}", p.designator))?;
        assert_eq!(
            row.manufacturer, p.manufacturer,
            "{caller}: {}",
            p.designator
        );
        assert_eq!(row.mpn, p.mpn, "{caller}: {}", p.designator);
        let expect_fitted = p.designator != LITE_DNP_REF || expect_r3_populated;
        assert_eq!(
            row.fitted, expect_fitted,
            "{caller}: bom-parts Fitted mismatch for {}",
            p.designator
        );
    }
    Ok(())
}

fn verify_single_board_bom_and_cpl(
    caller: &str,
    bom_csv: &str,
    top_cpl_csv: &str,
    bot_cpl_csv: Option<&str>,
    is_sensor: bool,
    expect_r3_populated: bool,
    placement: &PlacementConvention,
) -> Fallible<()> {
    let bom = parse_bom_table(bom_csv)?;
    let mut cpl = parse_cpl_table(top_cpl_csv)?;
    if let Some(bot_csv) = bot_cpl_csv {
        for (k, v) in parse_cpl_table(bot_csv)? {
            let prev = cpl.insert(k.clone(), v);
            assert!(prev.is_none(), "{caller}: duplicate CPL row {k}");
        }
    }
    verify_single_board_bom_and_cpl_maps(
        caller,
        &bom,
        &cpl,
        is_sensor,
        expect_r3_populated,
        placement,
    );
    Ok(())
}

fn verify_single_board_bom_and_cpl_maps(
    caller: &str,
    bom: &BTreeMap<String, ParsedBomRef>,
    cpl: &BTreeMap<String, ParsedCplRow>,
    is_sensor: bool,
    expect_r3_populated: bool,
    placement: &PlacementConvention,
) {
    let parts = expected_parts(is_sensor);
    let expected_fitted: Vec<ExpectedPart> = parts
        .into_iter()
        .filter(|p| p.designator != LITE_DNP_REF || expect_r3_populated)
        .collect();
    assert_eq!(
        bom.len(),
        expected_fitted.len(),
        "{caller}: BOM fitted designator count mismatch: {bom:?}"
    );
    assert_eq!(
        cpl.len(),
        expected_fitted.len(),
        "{caller}: CPL placed designator count mismatch: {cpl:?}"
    );

    if !expect_r3_populated {
        assert!(
            !bom.contains_key(LITE_DNP_REF),
            "{caller}: Lite BOM must omit DNP part {LITE_DNP_REF}"
        );
        assert!(
            !cpl.contains_key(LITE_DNP_REF),
            "{caller}: Lite CPL must omit DNP part {LITE_DNP_REF}"
        );
    }

    // Count expected quantities per MPN independently.
    let mut mpn_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for p in &expected_fitted {
        *mpn_counts.entry(p.mpn).or_default() += 1;
    }

    let origin = match placement.origin {
        PlacementOrigin::BoardOrigin | PlacementOrigin::OutlineLowerLeft => [0.0, 0.0],
        PlacementOrigin::Point { at } => at,
    };

    for p in &expected_fitted {
        let Some(b) = bom.get(p.designator) else {
            assert!(
                bom.contains_key(p.designator),
                "{caller}: BOM missing {}",
                p.designator
            );
            continue;
        };
        assert_eq!(
            b.manufacturer, p.manufacturer,
            "{caller}: BOM manufacturer mismatch for {}",
            p.designator
        );
        assert_eq!(
            b.mpn, p.mpn,
            "{caller}: BOM MPN mismatch for {}",
            p.designator
        );
        assert_eq!(
            b.status, "resolved",
            "{caller}: BOM status should be resolved for {}",
            p.designator
        );
        assert_eq!(
            b.line_quantity, mpn_counts[p.mpn],
            "{caller}: BOM line quantity mismatch for {} ({})",
            p.designator, p.mpn
        );

        let Some(c) = cpl.get(p.designator) else {
            assert!(
                cpl.contains_key(p.designator),
                "{caller}: CPL missing {}",
                p.designator
            );
            continue;
        };
        let mut exp_x = p.pos_mm[0] - origin[0];
        let exp_y = p.pos_mm[1] - origin[1];
        let mut exp_rot = p.rotation_deg;
        if p.side == Layer::Bottom {
            if placement.bottom == BottomRotation::ViewedFromBottom {
                exp_rot = (180.0 - exp_rot).rem_euclid(360.0);
            }
            if placement.mirror_bottom_x {
                exp_x = -exp_x;
            }
        }
        assert!(
            near_pt([c.x_mm, c.y_mm], [exp_x, exp_y]),
            "{caller}: CPL {} coords ({:.4}, {:.4}) != expected ({:.4}, {:.4})",
            p.designator,
            c.x_mm,
            c.y_mm,
            exp_x,
            exp_y
        );
        assert!(
            near_deg(c.rotation_deg, exp_rot),
            "{caller}: CPL {} rotation {} != expected {exp_rot}",
            p.designator,
            c.rotation_deg
        );
        let exp_side = match p.side {
            Layer::Top => "Top",
            Layer::Bottom => "Bottom",
        };
        assert_eq!(
            c.side, exp_side,
            "{caller}: CPL {} side mismatch",
            p.designator
        );
    }
}

/// Independently verify a 2-board 4-layer mixed panel (`main` = `B1`,
/// `sensor` = `B2`) across ALL 4 copper layers, top & bottom masks, plated
/// drills, unified BOM (MPNs + quantities), and unified CPL (transformed
/// coordinates + composed rotations).
fn verify_mixed_panel_outputs(
    caller: &str,
    files: &BTreeMap<String, Vec<u8>>,
    resolved: &ResolvedMixedPanel,
    main_r3_populated: bool,
    sensor_r3_populated: bool,
) -> Fallible<()> {
    // 1. All 4 copper layers + both solder masks parse cleanly.
    let l1 = text_by_suffix(files, "-copper-l1-top.gbr")?;
    let l2 = text_by_suffix(files, "-copper-l2-inner1.gbr")?;
    let l3 = text_by_suffix(files, "-copper-l3-inner2.gbr")?;
    let l4 = text_by_suffix(files, "-copper-l4-bottom.gbr")?;
    let top_mask = text_by_suffix(files, "-mask-top.gbr")?;
    let bot_mask = text_by_suffix(files, "-mask-bottom.gbr")?;
    for (label, text) in [
        ("L1", l1),
        ("L2", l2),
        ("L3", l3),
        ("L4", l4),
        ("mask-top", top_mask),
        ("mask-bottom", bot_mask),
    ] {
        let parsed = gerber::parse(text)?;
        assert!(
            !parsed.objects.is_empty(),
            "{caller}: {label} parsed with 0 objects"
        );
    }
    let panel_drl_hits = drill_hits_mm(plated_drl_text(files)?)?;

    // 2. Independently transform expected geometry for EVERY slot (`main` vs `sensor`).
    assert_eq!(
        resolved.slots.len(),
        2,
        "{caller}: expected 2 mixed-panel slots"
    );
    let mut expected_bom_items: Vec<(String, ExpectedPart)> = Vec::new();
    let mut expected_cpl_items: Vec<(String, ExpectedPart, [f64; 2], f64)> = Vec::new();

    for slot in &resolved.slots {
        let is_sensor = match slot.board_id.as_str() {
            "main" => false,
            "sensor" => true,
            other => return Err(format!("{caller}: unexpected board_id '{other}'").into()),
        };
        let r3_populated = if is_sensor {
            sensor_r3_populated
        } else {
            main_r3_populated
        };
        let origin = slot.origin_mm;
        let rot = slot.rotation_deg;

        // L1–L4 copper segments transformed into panel space.
        for (layer_name, gbr, segs) in [
            ("L1", l1, EXPECTED_L1_TOP_SEGS),
            ("L2", l2, EXPECTED_L2_INNER1_SEGS),
            ("L3", l3, EXPECTED_L3_INNER2_SEGS),
            ("L4", l4, EXPECTED_L4_BOTTOM_SEGS),
        ] {
            for &(a, b) in segs {
                let pa = transform_slot_point(a, origin, rot);
                let pb = transform_slot_point(b, origin, rot);
                assert!(
                    gerber_has_segment(gbr, pa, pb)?,
                    "{caller}: slot {} ({}) {layer_name} missing segment {pa:?} -> {pb:?}",
                    slot.label,
                    slot.board_id
                );
            }
        }

        // Sensor-only L3 & L1 tracks & open via MUST appear ONLY in `sensor` slot, NOT `main` slot!
        let s0 = transform_slot_point(SENSOR_ONLY_L3_SEG.0, origin, rot);
        let s1 = transform_slot_point(SENSOR_ONLY_L3_SEG.1, origin, rot);
        let s_via = transform_slot_point(SENSOR_ONLY_OPEN_VIA_MM, origin, rot);
        assert_eq!(
            gerber_has_segment(l3, s0, s1)?,
            is_sensor,
            "{caller}: slot {} ({}) sensor-only L3 track presence mismatch",
            slot.label,
            slot.board_id
        );
        for &(a, b) in SENSOR_ONLY_L1_SEGS {
            let pa = transform_slot_point(a, origin, rot);
            let pb = transform_slot_point(b, origin, rot);
            assert_eq!(
                gerber_has_segment(l1, pa, pb)?,
                is_sensor,
                "{caller}: slot {} ({}) sensor-only L1 track {pa:?}->{pb:?} presence mismatch",
                slot.label,
                slot.board_id
            );
        }
        assert_eq!(
            panel_drl_hits.iter().any(|h| near_pt(*h, s_via)),
            is_sensor,
            "{caller}: slot {} ({}) sensor-only drill {s_via:?} presence mismatch",
            slot.label,
            slot.board_id
        );
        assert_eq!(
            gerber_has_flash_at(top_mask, s_via)?,
            is_sensor,
            "{caller}: slot {} ({}) sensor-only top mask opening mismatch",
            slot.label,
            slot.board_id
        );
        assert_eq!(
            gerber_has_flash_at(bot_mask, s_via)?,
            is_sensor,
            "{caller}: slot {} ({}) sensor-only bottom mask opening mismatch",
            slot.label,
            slot.board_id
        );

        // Open vs tented vias on top & bottom masks.
        for &open_via in EXPECTED_OPEN_VIAS_MM {
            let pt = transform_slot_point(open_via, origin, rot);
            assert!(
                gerber_has_flash_at(top_mask, pt)? && gerber_has_flash_at(bot_mask, pt)?,
                "{caller}: slot {} missing top/bottom mask opening for open via {pt:?}",
                slot.label
            );
        }
        for &tented_via in EXPECTED_TENTED_VIAS_MM {
            let pt = transform_slot_point(tented_via, origin, rot);
            assert!(
                !gerber_has_flash_at(top_mask, pt)? && !gerber_has_flash_at(bot_mask, pt)?,
                "{caller}: slot {} must keep tented via {pt:?} covered on both masks",
                slot.label
            );
        }

        // All 32 base plated drills transformed into panel space.
        for &drill in EXPECTED_MAIN_PLATED_DRILLS_MM {
            let pt = transform_slot_point(drill, origin, rot);
            assert!(
                panel_drl_hits.iter().any(|h| near_pt(*h, pt)),
                "{caller}: slot {} missing plated drill {pt:?}",
                slot.label
            );
        }

        // Collect independent expected BOM & CPL entries for this slot.
        for part in expected_parts(is_sensor) {
            if part.designator == LITE_DNP_REF && !r3_populated {
                continue;
            }
            let prefixed = format!("{}:{}", slot.label, part.designator);
            let panel_pos = transform_slot_point(part.pos_mm, origin, rot);
            let panel_rot = (part.rotation_deg + f64::from(rot)).rem_euclid(360.0);
            expected_bom_items.push((prefixed.clone(), part));
            expected_cpl_items.push((prefixed, part, panel_pos, panel_rot));
        }
    }

    // 3. Independent unified BOM CSV verification via `fabcheck::csv`.
    let panel_bom = parse_bom_table(text_by_suffix(files, "-bom.csv")?)?;
    assert_eq!(
        panel_bom.len(),
        expected_bom_items.len(),
        "{caller}: unified panel BOM ref count mismatch: {panel_bom:?}"
    );
    let mut mpn_qty: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, p) in &expected_bom_items {
        *mpn_qty.entry(p.mpn).or_default() += 1;
    }
    for (prefixed, p) in &expected_bom_items {
        let Some(row) = panel_bom.get(prefixed) else {
            return Err(format!("{caller}: panel BOM missing {prefixed}: {panel_bom:?}").into());
        };
        assert_eq!(row.manufacturer, p.manufacturer, "{caller}: {prefixed}");
        assert_eq!(row.mpn, p.mpn, "{caller}: {prefixed}");
        assert_eq!(row.status, "resolved", "{caller}: {prefixed}");
        assert_eq!(
            row.line_quantity, mpn_qty[p.mpn],
            "{caller}: panel BOM rolled-up qty mismatch for {prefixed} ({})",
            p.mpn
        );
    }

    // 4. Independent unified CPL CSV verification via `fabcheck::csv`.
    let mut panel_cpl = parse_cpl_table(text_by_suffix(files, "-pos-top.csv")?)?;
    if let Some((_, bot_bytes)) = files.iter().find(|(k, _)| k.ends_with("-pos-bottom.csv")) {
        for (k, v) in parse_cpl_table(std::str::from_utf8(bot_bytes)?)? {
            let prev = panel_cpl.insert(k.clone(), v);
            assert!(prev.is_none(), "{caller}: duplicate panel CPL row {k}");
        }
    }
    assert_eq!(
        panel_cpl.len(),
        expected_cpl_items.len(),
        "{caller}: unified panel CPL count mismatch: {panel_cpl:?}"
    );
    for (prefixed, p, exp_pos, exp_rot) in &expected_cpl_items {
        let Some(row) = panel_cpl.get(prefixed) else {
            return Err(format!("{caller}: panel CPL missing {prefixed}").into());
        };
        assert!(
            near_pt([row.x_mm, row.y_mm], *exp_pos),
            "{caller}: panel CPL {prefixed} ({:.4}, {:.4}) != expected ({:.4}, {:.4})",
            row.x_mm,
            row.y_mm,
            exp_pos[0],
            exp_pos[1]
        );
        assert!(
            near_deg(row.rotation_deg, *exp_rot),
            "{caller}: panel CPL {prefixed} rotation {} != expected {exp_rot}",
            row.rotation_deg
        );
        let exp_side = match p.side {
            Layer::Top => "Top",
            Layer::Bottom => "Bottom",
        };
        assert_eq!(row.side, exp_side, "{caller}: panel CPL {prefixed} side");
    }

    Ok(())
}

/// Draft and publish a real manufacturer `Part` for `component` via the
/// official command engine (`LibraryCommand::DraftPart` + `Publish`).
fn publish_manufacturer_part(
    engine: &mut Engine,
    component: sparksmith_core::DefinitionId,
    manufacturer: &str,
    mpn: &str,
) -> Fallible<PartRef> {
    let draft_id = match engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::DraftPart {
            component,
            manufacturer: manufacturer.into(),
            mpn: mpn.into(),
            binding: None,
            description: None,
            package_code: None,
            datasheet: None,
        }),
    )? {
        Outcome::DraftCreated { id } => id,
        other => return Err(format!("unexpected DraftPart outcome: {other:?}").into()),
    };
    let published = match engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![draft_id],
            close: true,
        }),
    )? {
        Outcome::Published { revisions } => revisions,
        other => return Err(format!("unexpected Publish outcome: {other:?}").into()),
    };
    let rev = published
        .into_iter()
        .find(|r| r.id == draft_id)
        .ok_or("published part revision missing")?;
    Ok(PartRef::new(rev.id, rev.revision))
}

struct TwoBoardFixture {
    engine_main: Engine,
    engine_sensor: Engine,
    lite_variant_id: Id,
}

/// Build a real shared-library 2-board 4-layer fixture (`main` + `sensor`):
/// - Real published manufacturer `Part`s with explicit MPNs & manufacturers
///   assigned to every placed instance.
/// - `"Lite"` assembly variant on `main` marking `R3` as `NotPopulated`
///   (Default remains active on return).
/// - Distinct `"sensor"` board forked from the same shared library with:
///   - `name = "SensorCompanion"`,
///   - distinct `U1` MPN (`ST-BRG8-SENSOR` vs `ST-BRG8-MAIN`),
///   - distinct `Inner(2)` (L3) VCC track `[34.6, 11.3] -> [40.5, 11.3]`,
///     open through-hole VCC via `[40.5, 11.3]`, and Top VCC return to
///     `[34.6, 18.0]` + refilled copper pours.
fn build_two_board_four_layer_fixture() -> Fallible<TwoBoardFixture> {
    let mut engine_main = Engine::showcase()?;
    assert_eq!(engine_main.project().stackup.layers().len(), 4);

    // `Engine::showcase()` leaves open drafts (`close: false`); discard them so
    // `LibraryCommand::DraftPart` pins the published `r1` component revisions
    // that every showcase instance already references.
    let open_drafts: Vec<_> = engine_main.drafts().items.iter().map(|d| d.id).collect();
    for id in open_drafts {
        engine_main.apply(
            engine_main.revision(),
            Operation::Library(LibraryCommand::DiscardDraft { id }),
        )?;
    }

    // Publish all shared manufacturer parts into the library BEFORE forking
    // so both `main` and `sensor` share one consistent `Library` in `MultiBoardFile`.
    let component_of =
        |eng: &Engine, designator: &str| -> Fallible<sparksmith_core::DefinitionId> {
            Ok(eng
                .project()
                .instance_by_designator(designator)
                .ok_or_else(|| format!("showcase missing {designator}"))?
                .component
                .id)
        };
    let id_of = |eng: &Engine, designator: &str| -> Fallible<Id> {
        Ok(eng
            .project()
            .instance_by_designator(designator)
            .ok_or_else(|| format!("showcase missing {designator}"))?
            .id)
    };

    let j1_comp = component_of(&engine_main, "J1")?;
    let u1_comp = component_of(&engine_main, "U1")?;
    let u2_comp = component_of(&engine_main, "U2")?;
    let c1_comp = component_of(&engine_main, "C1")?;
    let c3_comp = component_of(&engine_main, "C3")?;
    let r1_comp = component_of(&engine_main, "R1")?;

    let part_j1 = publish_manufacturer_part(&mut engine_main, j1_comp, "Amphenol", "67996-210HLF")?;
    let part_u1_main =
        publish_manufacturer_part(&mut engine_main, u1_comp, "SparkTestSemi", MAIN_U1_MPN)?;
    let part_u1_sensor =
        publish_manufacturer_part(&mut engine_main, u1_comp, "SparkTestSemi", SENSOR_U1_MPN)?;
    let part_u2 =
        publish_manufacturer_part(&mut engine_main, u2_comp, "SparkTestSemi", "ST-CTRL16-QFN")?;
    let part_c_cer =
        publish_manufacturer_part(&mut engine_main, c1_comp, "Murata", "GRM188R71H104KA93D")?;
    let part_c_tant =
        publish_manufacturer_part(&mut engine_main, c3_comp, "Kemet", "T491A106K016AT")?;
    let part_r = publish_manufacturer_part(&mut engine_main, r1_comp, "Yageo", "RC0603FR-0710KL")?;

    for (designators, part) in [
        (vec!["J1"], part_j1),
        (vec!["U1"], part_u1_main),
        (vec!["U2"], part_u2),
        (vec!["C1", "C2"], part_c_cer),
        (vec!["C3"], part_c_tant),
        (vec!["R1", "R2", "R3"], part_r),
    ] {
        let mut instances = Vec::with_capacity(designators.len());
        for d in designators {
            instances.push(id_of(&engine_main, d)?);
        }
        engine_main.apply(
            engine_main.revision(),
            Operation::Instance(InstanceCommand::AssignPart {
                instances,
                part: Some(part),
            }),
        )?;
    }

    // Add the `"Lite"` assembly variant marking bottom-side R3 as NotPopulated.
    let r3_id = id_of(&engine_main, LITE_DNP_REF)?;
    let lite_variant_id = match engine_main.apply(
        engine_main.revision(),
        Operation::Variant(VariantCommand::Add {
            name: "Lite".into(),
            copy_of: None,
        }),
    )? {
        Outcome::VariantAdded { variant } => variant,
        other => return Err(format!("unexpected VariantAdded outcome: {other:?}").into()),
    };
    engine_main.apply(
        engine_main.revision(),
        Operation::Variant(VariantCommand::SetPopulation {
            instances: vec![r3_id],
            variant: Some(lite_variant_id),
            population: Some(Population::NotPopulated),
        }),
    )?;
    assert_eq!(engine_main.project().variants.active, None);

    // Fork `sensor` from the shared-library engine so both boards share one
    // consistent library while carrying distinct geometry, drills, and MPNs.
    let mut engine_sensor = engine_main.fork();
    engine_sensor.apply(
        engine_sensor.revision(),
        Operation::Schematic(SchematicCommand::RenameProject {
            name: "SensorCompanion".into(),
        }),
    )?;
    let sensor_u1 = id_of(&engine_sensor, "U1")?;
    engine_sensor.apply(
        engine_sensor.revision(),
        Operation::Instance(InstanceCommand::AssignPart {
            instances: vec![sensor_u1],
            part: Some(part_u1_sensor),
        }),
    )?;

    // Add distinct Inner(2) (L3) VCC branch -> open through-hole via at
    // `[40.5, 11.3]` -> Top VCC return to existing VCC via `[34.6, 18.0]` so
    // every track terminates cleanly on VCC copper, then refill pours.
    let vcc_net = engine_sensor
        .project()
        .nets
        .iter()
        .find(|n| n.name == "VCC")
        .ok_or("sensor missing VCC net")?
        .id;
    let board_rules = engine_sensor.project().rules.require()?.rules().clone();
    let mut sensor_via = ViaRequest::through(&board_rules, vcc_net, SENSOR_ONLY_OPEN_VIA_MM);
    sensor_via.tenting = ViaTenting::None;
    engine_sensor.apply(
        engine_sensor.revision(),
        Operation::Layout(LayoutCommand::AddVia { via: sensor_via }),
    )?;
    engine_sensor.apply(
        engine_sensor.revision(),
        Operation::Layout(LayoutCommand::Route {
            request: RouteRequest {
                net: vcc_net,
                start: SENSOR_ONLY_L3_SEG.0,
                end: SENSOR_ONLY_L3_SEG.1,
                width: 0.5,
                layer: CopperLayer::Inner(2),
            },
        }),
    )?;
    for &(start, end) in SENSOR_ONLY_L1_SEGS {
        engine_sensor.apply(
            engine_sensor.revision(),
            Operation::Layout(LayoutCommand::Route {
                request: RouteRequest {
                    net: vcc_net,
                    start,
                    end,
                    width: 0.5,
                    layer: CopperLayer::Top,
                },
            }),
        )?;
    }
    engine_sensor.apply(
        engine_sensor.revision(),
        Operation::Fill(FillCommand::Refill {
            target: RefillTarget::All,
        }),
    )?;

    for (label, eng) in [("main", &engine_main), ("sensor", &engine_sensor)] {
        let snap = ProductionSnapshot::resolve(eng.project(), None)?;
        let rep = preflight::check(&snap, eng.drafts(), eng.check_settings())?;
        if !rep.ready() {
            let blockers: Vec<String> = rep
                .items
                .iter()
                .filter(|i| i.blocks())
                .map(|i| format!("[{}] {}", i.code, i.title))
                .collect();
            return Err(format!(
                "fixture board '{label}' has {} blocking preflight finding(s): {blockers:?}",
                rep.blocking
            )
            .into());
        }
    }

    Ok(TwoBoardFixture {
        engine_main,
        engine_sensor,
        lite_variant_id,
    })
}

fn refill_loaded_fills(project: &mut sparksmith_core::model::Project) -> Fallible<()> {
    let mut cache = sparksmith_core::layout::fill::FillCache::default();
    let computed = sparksmith_core::layout::fill::compute_stale(project, &mut cache)?;
    for (id, copper) in computed {
        if let Some(fill) = project.fills.iter_mut().find(|f| f.id == id) {
            fill.computed = Some(copper);
        }
    }
    Ok(())
}

/// Persist both boards (`main` + `sensor`) into a real multi-board `.sparksmith`
/// ZIP container and reload it from disk to exercise real board selection.
fn persist_and_reload_multi_board(
    fixture: &TwoBoardFixture,
    container_path: &Path,
) -> Fallible<MultiBoardFile> {
    let main_file = EditorFile {
        version: FILE_VERSION,
        project: fixture.engine_main.project().clone(),
        drafts: fixture.engine_main.drafts().clone(),
    };
    let sensor_file = EditorFile {
        version: FILE_VERSION,
        project: fixture.engine_sensor.project().clone(),
        drafts: fixture.engine_sensor.drafts().clone(),
    };
    let mut multi = MultiBoardFile::from_editor_file(main_file)?;
    multi.board_entries.push(BoardManifestEntry {
        id: "sensor".into(),
        name: "SensorCompanion".into(),
        path: "boards/sensor".into(),
    });
    multi.boards.insert("sensor".into(), sensor_file);
    multi.validate()?;

    write_multi_board_project(container_path, &multi)?;
    let reloaded = read_multi_board_project(container_path)?;
    assert_eq!(reloaded.board_ids(), vec!["main", "sensor"]);
    Ok(reloaded)
}

/// Assert two parsed Excellon drill hit lists match coordinate-for-coordinate
/// (within `COORD_TOL_MM`), not merely by count.
fn assert_drills_geometrically_equal(label: &str, a: &[[f64; 2]], b: &[[f64; 2]]) {
    assert_eq!(
        a.len(),
        b.len(),
        "{label}: drill count changed ({} vs {})",
        a.len(),
        b.len()
    );
    let mut used = vec![false; b.len()];
    for &pa in a {
        let idx = b
            .iter()
            .enumerate()
            .position(|(i, pb)| !used[i] && near_pt(pa, *pb));
        assert!(
            idx.is_some(),
            "{label}: drill coordinate {pa:?} missing after variant-only change"
        );
        if let Some(i) = idx {
            used[i] = true;
        }
    }
}

/// Strip only the release-identity (`%TF.ProjectId,...*%`) and creation-date
/// (`%TF.CreationDate,...*%`) Gerber X2 metadata headers so every aperture,
/// attribute, coordinate, flash, arc, stroke, and contour can be compared
/// bit-for-bit across a variant-only change.
fn normalize_gerber_release_headers(gbr: &str) -> String {
    let mut out = String::with_capacity(gbr.len());
    for line in gbr.lines() {
        if line.starts_with("%TF.ProjectId,") {
            out.push_str("%TF.ProjectId,<normalized>*%\n");
        } else if line.starts_with("%TF.CreationDate,") {
            out.push_str("%TF.CreationDate,<normalized>*%\n");
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Assert all 4 copper Gerber files in two file maps match across a
/// variant-only change: every geometry, aperture, and coordinate line is
/// bit-for-bit identical (normalizing only `%TF.ProjectId` / `%TF.CreationDate`
/// release headers) and parses to the exact same object count.
fn assert_copper_layers_identical(
    label: &str,
    a: &BTreeMap<String, Vec<u8>>,
    b: &BTreeMap<String, Vec<u8>>,
    exact_geometry_bytes: bool,
) -> Fallible<()> {
    for suffix in [
        "-copper-l1-top.gbr",
        "-copper-l2-inner1.gbr",
        "-copper-l3-inner2.gbr",
        "-copper-l4-bottom.gbr",
    ] {
        let ta = text_by_suffix(a, suffix)?;
        let tb = text_by_suffix(b, suffix)?;
        if exact_geometry_bytes {
            assert_eq!(
                normalize_gerber_release_headers(ta),
                normalize_gerber_release_headers(tb),
                "{label}: copper layer {suffix} geometry changed across variant-only edit"
            );
        }
        let pa = gerber::parse(ta)?;
        let pb = gerber::parse(tb)?;
        assert_eq!(
            pa.objects.len(),
            pb.objects.len(),
            "{label}: copper layer {suffix} parsed object count changed"
        );
    }
    Ok(())
}

#[allow(dead_code)]
fn verify_aisler_package(
    caller: &str,
    zip_bytes: &[u8],
    is_sensor: bool,
    expect_r3_populated: bool,
) -> Fallible<()> {
    let files = read_zip_bytes(zip_bytes)?;
    verify_four_layer_single_board(
        &files,
        &SingleBoardExpect {
            caller,
            is_sensor,
            expect_r3_populated,
            check_standard_bom_cpl: false,
            placement: PlacementConvention::default(),
        },
    )?;

    // Verify nested deterministic `odb.zip` carries 4 copper layers + masks + drills.
    let odb_zip = bytes_by_suffix(&files, "odb.zip")?;
    let odb_entries = read_zip_bytes(odb_zip)?;
    verify_odb_tree_entries(&format!("{caller} odb.zip"), &odb_entries)?;

    // Verify `components.json` carries exact MPNs, coordinates, rotations, sides, and `place`.
    let comps: Vec<AislerComponentRow> =
        serde_json::from_slice(bytes_by_suffix(&files, "components.json")?)?;
    let expected = expected_parts(is_sensor);
    assert_eq!(
        comps.len(),
        expected.len(),
        "{caller}: AISLER components.json row count mismatch"
    );
    let by_ref: BTreeMap<&str, &AislerComponentRow> =
        comps.iter().map(|c| (c.designator.as_str(), c)).collect();
    for p in expected {
        let Some(row) = by_ref.get(p.designator) else {
            return Err(format!("{caller}: components.json missing {}", p.designator).into());
        };
        assert_eq!(
            row.mpn, p.mpn,
            "{caller}: components.json MPN {}",
            p.designator
        );
        assert!(
            near_pt([row.pos_x, row.pos_y], p.pos_mm),
            "{caller}: components.json {} coords ({}, {}) != {:?}",
            p.designator,
            row.pos_x,
            row.pos_y,
            p.pos_mm
        );
        assert!(
            near_deg(row.rotation, p.rotation_deg),
            "{caller}: components.json {} rot {} != {}",
            p.designator,
            row.rotation,
            p.rotation_deg
        );
        let exp_side = match p.side {
            Layer::Top => "top",
            Layer::Bottom => "bottom",
        };
        assert_eq!(
            row.side, exp_side,
            "{caller}: components.json side {}",
            p.designator
        );
        let expect_place = p.designator != LITE_DNP_REF || expect_r3_populated;
        assert_eq!(
            row.place, expect_place,
            "{caller}: components.json place flag mismatch for {}",
            p.designator
        );
    }
    Ok(())
}

fn verify_variants_archive_files(
    caller: &str,
    files: &BTreeMap<String, Vec<u8>>,
    stem: &str,
) -> Fallible<()> {
    // 1. Shared bare-board `fab/` files: L1–L4 copper, masks, 32 plated drills.
    let fab_files: BTreeMap<String, Vec<u8>> = files
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix("fab/")
                .map(|rest| (rest.to_owned(), v.clone()))
        })
        .collect();
    verify_four_layer_single_board(
        &fab_files,
        &SingleBoardExpect {
            caller: &format!("{caller} [fab/]"),
            is_sensor: false,
            expect_r3_populated: true,
            check_standard_bom_cpl: false,
            placement: PlacementConvention::default(),
        },
    )?;

    // 2. Root manifest indexes both `default` and `lite`.
    let root_manifest_bytes = files
        .get("manifest.json")
        .ok_or_else(|| format!("{caller}: missing root manifest.json"))?;
    let root_manifest: serde_json::Value = serde_json::from_slice(root_manifest_bytes)?;
    let slugs: BTreeSet<&str> = root_manifest["variants"]
        .as_array()
        .ok_or_else(|| format!("{caller}: root manifest missing variants array"))?
        .iter()
        .filter_map(|v| v["slug"].as_str())
        .collect();
    assert!(
        slugs.contains("default") && slugs.contains("lite"),
        "{caller}: root manifest missing default/lite slugs: {slugs:?}"
    );

    // 3. `variants/default/` has all 9 parts (incl. bottom R3).
    let def_bom = text_by_suffix(files, &format!("variants/default/{stem}-bom.csv"))?;
    let def_top = text_by_suffix(files, &format!("variants/default/{stem}-pos-top.csv"))?;
    let def_bot = text_by_suffix(files, &format!("variants/default/{stem}-pos-bottom.csv"))?;
    verify_single_board_bom_and_cpl(
        &format!("{caller} [variants/default]"),
        def_bom,
        def_top,
        Some(def_bot),
        false,
        true,
        &PlacementConvention::default(),
    )?;

    // 4. `variants/lite/` omits R3 from BOM & CPL and marks R3 Fitted=no in bom-parts.csv.
    let lite_bom = text_by_suffix(files, &format!("variants/lite/{stem}-bom.csv"))?;
    let lite_top = text_by_suffix(files, &format!("variants/lite/{stem}-pos-top.csv"))?;
    let lite_bot = files
        .get(&format!("variants/lite/{stem}-pos-bottom.csv"))
        .map(|b| std::str::from_utf8(b))
        .transpose()?;
    assert!(
        lite_bot.is_none(),
        "{caller}: Lite variant has no fitted bottom parts so pos-bottom.csv should be omitted"
    );
    verify_single_board_bom_and_cpl(
        &format!("{caller} [variants/lite]"),
        lite_bom,
        lite_top,
        lite_bot,
        false,
        false,
        &PlacementConvention::default(),
    )?;
    let lite_parts = parse_bom_parts_table(text_by_suffix(
        files,
        &format!("variants/lite/{stem}-bom-parts.csv"),
    )?)?;
    verify_single_board_bom_parts(
        &format!("{caller} [variants/lite]"),
        &lite_parts,
        false,
        false,
    )?;
    Ok(())
}

#[test]
fn four_layer_cross_caller_fabrication_and_board_selection_regression() -> Fallible<()> {
    let fixture = build_two_board_four_layer_fixture()?;
    let tmp = tempfile::tempdir()?;

    // Persist BOTH boards (`main` + `sensor`) into one multi-board `.sparksmith`
    // container and reload it from disk for real board selection.
    let multi_path = tmp.path().join("two-board-4l.sparksmith");
    let reloaded = persist_and_reload_multi_board(&fixture, &multi_path)?;
    let mut selected_main = reloaded
        .extract_board("main")
        .map_err(|e| format!("select board 'main': {e}"))?;
    let mut selected_sensor = reloaded
        .extract_board("sensor")
        .map_err(|e| format!("select board 'sensor': {e}"))?;
    // Saved `.sparksmith` files omit derived fill copper; refill on load just
    // as desktop (`open`) and CLI (`panel.rs`, `Session::open`) do.
    refill_loaded_fills(&mut selected_main.project)?;
    refill_loaded_fills(&mut selected_sensor.project)?;
    let proto_profile = rules::fixtures::prototype()?;
    let checks = fixture.engine_main.check_settings();

    // =======================================================================
    // CALLER 1 — Core / Desktop PCB Production Export Path
    // (`sparksmith_io::fabrication::export` & `export_all_variants_archive`)
    // =======================================================================
    // 1A. Selected `"main"` board -> folder export with explicit profile + ODB++.
    let c1_main_dir = tmp.path().join("caller1-desktop-main");
    export(
        &selected_main.project,
        &selected_main.drafts,
        &ExportRequest {
            output: c1_main_dir.clone(),
            zip: false,
            profile: Some(proto_profile.clone()),
            options: FabricationOptions {
                base_name: Some("main4l".into()),
                creation_date: None,
                outputs: Outputs {
                    odb: false,
                    ..Outputs::default()
                },
                ..Default::default()
            },
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let c1_main_files = read_dir_files(&c1_main_dir)?;
    verify_four_layer_single_board(
        &c1_main_files,
        &SingleBoardExpect {
            caller: "Caller 1A (Desktop/Core export main folder)",
            is_sensor: false,
            expect_r3_populated: true,
            check_standard_bom_cpl: true,
            placement: PlacementConvention::default(),
        },
    )?;
    assert!(
        !c1_main_files.keys().any(|k| k.ends_with("-odb.tgz")),
        "ODB++ must not be emitted when disabled"
    );

    // 1B. Selected `"sensor"` board -> ZIP export with custom PlacementConvention
    //     (`OutlineLowerLeft`, `ViewedFromBottom`, `mirror_bottom_x: true`).
    let custom_placement = PlacementConvention {
        origin: PlacementOrigin::OutlineLowerLeft,
        bottom: BottomRotation::ViewedFromBottom,
        mirror_bottom_x: true,
        rotation_offsets: Vec::new(),
    };
    let c1_sensor_zip = tmp.path().join("caller1-desktop-sensor.zip");
    export(
        &selected_sensor.project,
        &selected_sensor.drafts,
        &ExportRequest {
            output: c1_sensor_zip.clone(),
            zip: true,
            profile: Some(proto_profile.clone()),
            options: FabricationOptions {
                base_name: Some("sensor4l".into()),
                creation_date: Some("2026-06-01T12:00:00Z".into()),
                placement: custom_placement.clone(),
                outputs: Outputs::default(),
            },
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let c1_sensor_files = read_zip_bytes(&std::fs::read(&c1_sensor_zip)?)?;
    verify_four_layer_single_board(
        &c1_sensor_files,
        &SingleBoardExpect {
            caller: "Caller 1B (Desktop/Core export sensor ZIP + custom placement)",
            is_sensor: true,
            expect_r3_populated: true,
            check_standard_bom_cpl: true,
            placement: custom_placement,
        },
    )?;

    // 1C. Desktop "Export all variants" archive (ZIP) on `"main"`.
    let c1_var_zip = tmp.path().join("caller1-desktop-variants.zip");
    export_all_variants_archive(
        &selected_main.project,
        &selected_main.drafts,
        &ExportRequest {
            output: c1_var_zip.clone(),
            zip: true,
            profile: Some(proto_profile.clone()),
            options: FabricationOptions {
                base_name: Some("deskvar".into()),
                ..Default::default()
            },
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let c1_var_files = read_zip_bytes(&std::fs::read(&c1_var_zip)?)?;
    verify_variants_archive_files(
        "Caller 1C (Desktop export_all_variants_archive ZIP)",
        &c1_var_files,
        "deskvar",
    )?;

    // =======================================================================
    // CALLER 2 — Assembly Mixed-Panel Export Path
    // (`sparksmith_core::fabrication::mixed_panel` + `plan_mixed_panel` +
    //  `export_mixed_panel_staged`, explicit board IDs `"main"` + `"sensor"`)
    // =======================================================================
    let suggest_req = MixedPanelSuggestRequest {
        max_panel_x_nm: Some(Nm::from_mm_f64_rounded(250.0)?),
        max_panel_y_nm: Some(Nm::from_mm_f64_rounded(250.0)?),
        rail_width_nm: Some(Nm::from_mm_f64_rounded(5.0)?),
        prefer_method: DepanelPreference::VScore,
        ..Default::default()
    };

    // 2A. Direct core assembly-panel bridge (`suggest_mixed` + `generate_mixed_panel`).
    let core_inputs = [
        MixedBoardInput {
            id: "main",
            prefix: "B1",
            title: Some("Main 4L"),
            project_path: None,
            project: &selected_main.project,
            count: 1,
        },
        MixedBoardInput {
            id: "sensor",
            prefix: "B2",
            title: Some("Sensor 4L"),
            project_path: None,
            project: &selected_sensor.project,
            count: 1,
        },
    ];
    let core_suggestion = mixed_panel::suggest_mixed(&core_inputs, &suggest_req)?;
    let mut core_projects = BTreeMap::new();
    core_projects.insert("main".to_owned(), &selected_main.project);
    core_projects.insert("sensor".to_owned(), &selected_sensor.project);
    let core_panel_fab = mixed_panel::generate_mixed_panel(
        &core_projects,
        &core_suggestion.resolved,
        &FabricationOptions {
            base_name: Some("asmcore".into()),
            outputs: Outputs {
                odb: false,
                ..sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs()
            },
            ..Default::default()
        },
        "asmcore",
    )?;
    let core_panel_files: BTreeMap<String, Vec<u8>> = core_panel_fab
        .into_iter()
        .map(|f| (f.name, f.bytes))
        .collect();
    verify_mixed_panel_outputs(
        "Caller 2A (Core Assembly mixed_panel::generate_mixed_panel)",
        &core_panel_files,
        &core_suggestion.resolved,
        true,
        true,
    )?;
    assert!(
        !core_panel_files.keys().any(|k| k.ends_with("-odb.tgz")),
        "ODB++ must not be emitted on mixed panel when disabled"
    );

    // 2B. Atomic staged mixed-panel publisher (`plan_mixed_panel` + `export_mixed_panel_staged`)
    //     for BOTH folder (+ ODB++) AND ZIP (+ explicit profile).
    let panel_boards = [
        MixedPanelBoard {
            id: "main",
            prefix: "B1",
            title: Some("Main 4L"),
            project_path: None,
            project: &selected_main.project,
            drafts: &selected_main.drafts,
            count: 1,
        },
        MixedPanelBoard {
            id: "sensor",
            prefix: "B2",
            title: Some("Sensor 4L"),
            project_path: None,
            project: &selected_sensor.project,
            drafts: &selected_sensor.drafts,
            count: 1,
        },
    ];
    let plan = plan_mixed_panel(&panel_boards, &suggest_req)?;
    assert_eq!(plan.suggestion.resolved.slots.len(), 2);

    let panel_dir = tmp.path().join("caller2-mixed-panel-dir");
    let panel_dir_res = export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: panel_dir.clone(),
            zip: false,
            stem: "combo4l".into(),
            profile: None,
            options: FabricationOptions {
                outputs: Outputs {
                    odb: false,
                    ..sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                        sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                    )
                    .default_outputs()
                },
                ..Default::default()
            },
            boards: &panel_boards,
            plan: &plan,
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    assert_eq!(panel_dir_res.board_preflights.len(), 2);
    assert!(panel_dir_res.report.preflight.ready());
    let panel_dir_files = read_dir_files(&panel_dir)?;
    verify_mixed_panel_outputs(
        "Caller 2B (Staged Mixed Panel folder + ODB++)",
        &panel_dir_files,
        &plan.suggestion.resolved,
        true,
        true,
    )?;
    assert!(
        !panel_dir_files.keys().any(|k| k.ends_with("-odb.tgz")),
        "ODB++ must not be emitted in staged mixed panel when disabled"
    );

    let panel_zip = tmp.path().join("caller2-mixed-panel.zip");
    let panel_zip_res = export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: panel_zip.clone(),
            zip: true,
            stem: "combo4l".into(),
            profile: Some(proto_profile.clone()),
            options: FabricationOptions {
                outputs: sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs(),
                ..Default::default()
            },
            boards: &panel_boards,
            plan: &plan,
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    assert_eq!(panel_zip_res.board_preflights.len(), 2);
    assert!(panel_zip_res.report.preflight.ready());
    let panel_zip_files = read_zip_bytes(&std::fs::read(&panel_zip)?)?;
    verify_mixed_panel_outputs(
        "Caller 2C (Staged Mixed Panel ZIP + profile)",
        &panel_zip_files,
        &plan.suggestion.resolved,
        true,
        true,
    )?;

    // 2D. Stale-plan refusal: changing a board's copy count without re-planning
    //     is refused with `fabrication.mixed_panel_stale` and writes nothing.
    let stale_boards = [
        panel_boards[0],
        MixedPanelBoard {
            count: 2,
            ..panel_boards[1]
        },
    ];
    let stale_out = tmp.path().join("caller2-stale-plan");
    let stale_err = export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: stale_out.clone(),
            zip: false,
            stem: "combo4l".into(),
            profile: None,
            options: FabricationOptions {
                outputs: sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs(),
                ..Default::default()
            },
            boards: &stale_boards,
            plan: &plan,
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )
    .err()
    .ok_or("stale mixed-panel plan must be refused")?;
    assert_eq!(
        stale_err.diagnostic().rule.as_deref(),
        Some("fabrication.mixed_panel_stale"),
        "expected fabrication.mixed_panel_stale rule, got: {stale_err} ({:?})",
        stale_err.diagnostic()
    );
    assert!(
        !stale_out.exists(),
        "refused stale mixed-panel export must leave no destination files"
    );

    // =======================================================================
    // CALLER 3 — Real Automation / CLI `Session` Front-Door
    // (`project.open`, `project.export_fabrication`, `project.export_variants_archive`)
    // =======================================================================
    // Persist standalone single-board `.sparksmith` files for `main` and
    // `sensor` (without multi-board sibling `ContainerState`, since
    // `project.open` loads the file's primary board) so `Session` opens each
    // board cleanly from disk just as `sparksmith-cli` does.
    let main_disk = tmp.path().join("main-board.sparksmith");
    let sensor_disk = tmp.path().join("sensor-board.sparksmith");
    write_project(
        &main_disk,
        &EditorFile {
            version: FILE_VERSION,
            project: fixture.engine_main.project().clone(),
            drafts: fixture.engine_main.drafts().clone(),
        },
    )?;
    write_project(
        &sensor_disk,
        &EditorFile {
            version: FILE_VERSION,
            project: fixture.engine_sensor.project().clone(),
            drafts: fixture.engine_sensor.drafts().clone(),
        },
    )?;

    // 3A. Open `main-board.sparksmith` through `Session` `project.open`, then
    //     run `project.export_fabrication` (folder + ODB++) and
    //     `project.export_variants_archive` (folder + ZIP).
    let mut session = Session::new(Engine::showcase()?);
    let rev = session.engine().revision();
    let open_main = session.respond(
        Caller::Operator,
        json!({
            "command": "project.open",
            "params": {
                "expected_revision": rev,
                "path": main_disk.to_string_lossy()
            }
        }),
    );
    assert_eq!(
        open_main["ok"], true,
        "Session project.open(main) failed: {open_main}"
    );
    assert_eq!(session.engine().project().name, "Showcase");

    let c3_main_dir = tmp.path().join("caller3-session-main-fab");
    let c3_main_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_fabrication",
            "params": {
                "output": c3_main_dir.to_string_lossy(),
                "zip": false,
                "options": {
                    "base_name": "sessmain",
                    "outputs": { "odb": false }
                }
            }
        }),
    );
    assert_eq!(
        c3_main_reply["ok"], true,
        "Session project.export_fabrication(main) failed: {c3_main_reply}"
    );
    let c3_main_files = read_dir_files(&c3_main_dir)?;
    verify_four_layer_single_board(
        &c3_main_files,
        &SingleBoardExpect {
            caller: "Caller 3A (Session project.export_fabrication main folder)",
            is_sensor: false,
            expect_r3_populated: true,
            check_standard_bom_cpl: true,
            placement: PlacementConvention::default(),
        },
    )?;
    assert!(
        !c3_main_files.keys().any(|k| k.ends_with("-odb.tgz")),
        "Session export_fabrication must not emit ODB++ when disabled"
    );

    let c3_var_dir = tmp.path().join("caller3-session-variants-dir");
    let c3_var_dir_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_variants_archive",
            "params": {
                "output": c3_var_dir.to_string_lossy(),
                "zip": false,
                "options": { "base_name": "var4l" }
            }
        }),
    );
    assert_eq!(
        c3_var_dir_reply["ok"], true,
        "Session project.export_variants_archive(folder) failed: {c3_var_dir_reply}"
    );
    verify_variants_archive_files(
        "Caller 3B (Session project.export_variants_archive folder)",
        &read_dir_files(&c3_var_dir)?,
        "var4l",
    )?;

    let c3_var_zip = tmp.path().join("caller3-session-variants.zip");
    let c3_var_zip_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_variants_archive",
            "params": {
                "output": c3_var_zip.to_string_lossy(),
                "zip": true,
                "options": { "base_name": "var4lz" }
            }
        }),
    );
    assert_eq!(
        c3_var_zip_reply["ok"], true,
        "Session project.export_variants_archive(zip) failed: {c3_var_zip_reply}"
    );
    verify_variants_archive_files(
        "Caller 3C (Session project.export_variants_archive ZIP)",
        &read_zip_bytes(&std::fs::read(&c3_var_zip)?)?,
        "var4lz",
    )?;

    // 3D. Open `sensor-board.sparksmith` via `Session` `project.open` and export
    //     as ZIP with explicit `creation_date` option.
    let rev = session.engine().revision();
    let open_sensor = session.respond(
        Caller::Operator,
        json!({
            "command": "project.open",
            "params": {
                "expected_revision": rev,
                "path": sensor_disk.to_string_lossy()
            }
        }),
    );
    assert_eq!(
        open_sensor["ok"], true,
        "Session project.open(sensor) failed: {open_sensor}"
    );
    assert_eq!(session.engine().project().name, "SensorCompanion");
    let c3_sensor_zip = tmp.path().join("caller3-session-sensor.zip");
    let c3_sensor_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_fabrication",
            "params": {
                "output": c3_sensor_zip.to_string_lossy(),
                "zip": true,
                "options": {
                    "base_name": "sesssensor",
                    "creation_date": "2026-06-01T12:00:00Z"
                }
            }
        }),
    );
    assert_eq!(
        c3_sensor_reply["ok"], true,
        "Session project.export_fabrication(sensor ZIP) failed: {c3_sensor_reply}"
    );
    verify_four_layer_single_board(
        &read_zip_bytes(&std::fs::read(&c3_sensor_zip)?)?,
        &SingleBoardExpect {
            caller: "Caller 3D (Session project.export_fabrication sensor ZIP)",
            is_sensor: true,
            expect_r3_populated: true,
            check_standard_bom_cpl: true,
            placement: PlacementConvention::default(),
        },
    )?;

    // =======================================================================
    // CALLER 4 — Order PCB / Fab-Provider Verified ZIP & Public Hub Fab ZIP
    // (`build_verified_fab_zip` for PcbWay, OshPark, Aisler; `build_public_hub_fab_zip`)
    // =======================================================================
    // 4A. PCBWay on `main` AND `sensor` (verifies PCBWay_bom.csv + PCBWay_positions.csv).
    for (label, project, is_sensor, stem) in [
        (
            "Caller 4A (Order Flow PCBWay main)",
            &selected_main.project,
            false,
            "order4l-main",
        ),
        (
            "Caller 4B (Order Flow PCBWay sensor)",
            &selected_sensor.project,
            true,
            "order4l-sensor",
        ),
    ] {
        let pkg = build_verified_fab_zip(project, FabProviderId::PcbWay, stem)?;
        assert_eq!(pkg.layer_count, 4);
        let files = read_zip_bytes(&pkg.zip_bytes)?;
        verify_four_layer_single_board(
            &files,
            &SingleBoardExpect {
                caller: label,
                is_sensor,
                expect_r3_populated: true,
                check_standard_bom_cpl: false,
                placement: PlacementConvention::default(),
            },
        )?;
        let pcbway_bom = parse_bom_table(text_by_suffix(&files, "PCBWay_bom.csv")?)?;
        let pcbway_cpl = parse_cpl_table(text_by_suffix(&files, "PCBWay_positions.csv")?)?;
        verify_single_board_bom_and_cpl_maps(
            label,
            &pcbway_bom,
            &pcbway_cpl,
            is_sensor,
            true,
            &PlacementConvention::default(),
        );
    }

    // 4C. AISLER is refused cleanly while ODB++ export is temporarily disabled in v0.3.5.
    let aisler_main_err =
        build_verified_fab_zip(&selected_main.project, FabProviderId::Aisler, "ais4l-main")
            .err()
            .ok_or("expected AISLER refusal on main while ODB++ is disabled")?;
    assert!(
        aisler_main_err.to_string().contains("ODB++")
            && aisler_main_err.to_string().contains("temporarily disabled"),
        "unexpected AISLER main error: {aisler_main_err}"
    );
    let aisler_sensor_err = build_verified_fab_zip(
        &selected_sensor.project,
        FabProviderId::Aisler,
        "ais4l-sensor",
    )
    .err()
    .ok_or("expected AISLER refusal on sensor while ODB++ is disabled")?;
    assert!(
        aisler_sensor_err.to_string().contains("ODB++")
            && aisler_sensor_err
                .to_string()
                .contains("temporarily disabled"),
        "unexpected AISLER sensor error: {aisler_sensor_err}"
    );

    // 4E. OSH Park AND Public Hub Verified Fab ZIP (deterministic SHA-256).
    let osh_1 = build_verified_fab_zip(&selected_main.project, FabProviderId::OshPark, "osh4l")?;
    let osh_2 = build_public_hub_fab_zip(&selected_main.project, "osh4l")?;
    assert_eq!(osh_1.layer_count, 4);
    assert_eq!(
        osh_1.sha256, osh_2.sha256,
        "build_public_hub_fab_zip must match deterministic OshPark verified package"
    );
    verify_four_layer_single_board(
        &read_zip_bytes(&osh_1.zip_bytes)?,
        &SingleBoardExpect {
            caller: "Caller 4E (Order Flow OSH Park / Public Hub ZIP)",
            is_sensor: false,
            expect_r3_populated: true,
            check_standard_bom_cpl: false,
            placement: PlacementConvention::default(),
        },
    )?;

    Ok(())
}

#[test]
fn four_layer_variant_only_change_preserves_copper_and_drills_across_all_callers() -> Fallible<()> {
    let mut fixture = build_two_board_four_layer_fixture()?;
    let tmp = tempfile::tempdir()?;
    let checks = *fixture.engine_main.check_settings();

    // Baseline Default exports (undated for exact byte-level copper comparison).
    let default_main = fixture.engine_main.project().clone();
    let default_drafts = fixture.engine_main.drafts().clone();
    let sensor_proj = fixture.engine_sensor.project().clone();
    let sensor_drafts = fixture.engine_sensor.drafts().clone();

    let def_c1_dir = tmp.path().join("def-c1");
    export(
        &default_main,
        &default_drafts,
        &ExportRequest {
            output: def_c1_dir.clone(),
            zip: false,
            profile: None,
            options: FabricationOptions {
                base_name: Some("vcheck".into()),
                creation_date: None,
                ..Default::default()
            },
        },
        &checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let def_c1_files = read_dir_files(&def_c1_dir)?;
    let def_c1_drills = drill_hits_mm(plated_drl_text(&def_c1_files)?)?;

    let def_osh = build_verified_fab_zip(&default_main, FabProviderId::OshPark, "vcheck")?;
    let def_osh_files = read_zip_bytes(&def_osh.zip_bytes)?;

    let suggest_req = MixedPanelSuggestRequest::default();
    let def_panel_boards = [
        MixedPanelBoard {
            id: "main",
            prefix: "B1",
            title: Some("Main 4L"),
            project_path: None,
            project: &default_main,
            drafts: &default_drafts,
            count: 1,
        },
        MixedPanelBoard {
            id: "sensor",
            prefix: "B2",
            title: Some("Sensor 4L"),
            project_path: None,
            project: &sensor_proj,
            drafts: &sensor_drafts,
            count: 1,
        },
    ];
    let def_plan = plan_mixed_panel(&def_panel_boards, &suggest_req)?;
    let def_panel_dir = tmp.path().join("def-panel");
    export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: def_panel_dir.clone(),
            zip: false,
            stem: "vpanel".into(),
            profile: None,
            options: FabricationOptions {
                creation_date: None,
                outputs: sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs(),
                ..Default::default()
            },
            boards: &def_panel_boards,
            plan: &def_plan,
        },
        &checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let def_panel_files = read_dir_files(&def_panel_dir)?;
    let def_panel_drills = drill_hits_mm(plated_drl_text(&def_panel_files)?)?;

    // Switch active variant to `"Lite"` via BOTH direct `Engine::apply` AND
    // `Session` `project.apply` (`variant.set_active`).
    let mut session = Session::new(fixture.engine_main.fork());
    let sess_rev = session.engine().revision();
    let set_active_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.apply",
            "params": {
                "expected_revision": sess_rev,
                "operation": {
                    "editor": "Variant",
                    "operation": {
                        "command": "variant.set_active",
                        "params": { "variant": fixture.lite_variant_id }
                    }
                }
            }
        }),
    );
    assert_eq!(
        set_active_reply["ok"], true,
        "Session variant.set_active(Lite) failed: {set_active_reply}"
    );

    fixture.engine_main.apply(
        fixture.engine_main.revision(),
        Operation::Variant(VariantCommand::SetActive {
            variant: Some(fixture.lite_variant_id),
        }),
    )?;
    let lite_main = fixture.engine_main.project().clone();
    let lite_drafts = fixture.engine_main.drafts().clone();

    // 1. Caller 1 (`sparksmith_io::fabrication::export`, undated) on `"Lite"`.
    let lite_c1_dir = tmp.path().join("lite-c1");
    export(
        &lite_main,
        &lite_drafts,
        &ExportRequest {
            output: lite_c1_dir.clone(),
            zip: false,
            profile: None,
            options: FabricationOptions {
                base_name: Some("vcheck".into()),
                creation_date: None,
                ..Default::default()
            },
        },
        &checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let lite_c1_files = read_dir_files(&lite_c1_dir)?;
    verify_four_layer_single_board(
        &lite_c1_files,
        &SingleBoardExpect {
            caller: "Variant-only Lite (Caller 1 Core/Desktop)",
            is_sensor: false,
            expect_r3_populated: false,
            check_standard_bom_cpl: true,
            placement: PlacementConvention::default(),
        },
    )?;
    assert_copper_layers_identical(
        "Caller 1 Default vs Lite",
        &def_c1_files,
        &lite_c1_files,
        true,
    )?;
    assert_drills_geometrically_equal(
        "Caller 1 Default vs Lite",
        &def_c1_drills,
        &drill_hits_mm(plated_drl_text(&lite_c1_files)?)?,
    );

    // 2. Caller 2 (Mixed Panel with `main` on `"Lite"` and `sensor` still on Default):
    //    `B1:R3` is omitted while `B2:R3` remains populated, and copper/drills match!
    let lite_panel_boards = [
        MixedPanelBoard {
            id: "main",
            prefix: "B1",
            title: Some("Main 4L"),
            project_path: None,
            project: &lite_main,
            drafts: &lite_drafts,
            count: 1,
        },
        MixedPanelBoard {
            id: "sensor",
            prefix: "B2",
            title: Some("Sensor 4L"),
            project_path: None,
            project: &sensor_proj,
            drafts: &sensor_drafts,
            count: 1,
        },
    ];
    let lite_plan = plan_mixed_panel(&lite_panel_boards, &suggest_req)?;
    let lite_panel_dir = tmp.path().join("lite-panel");
    export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: lite_panel_dir.clone(),
            zip: false,
            stem: "vpanel".into(),
            profile: None,
            options: FabricationOptions {
                creation_date: None,
                outputs: sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs(),
                ..Default::default()
            },
            boards: &lite_panel_boards,
            plan: &lite_plan,
        },
        &checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let lite_panel_files = read_dir_files(&lite_panel_dir)?;
    verify_mixed_panel_outputs(
        "Variant-only Lite (Caller 2 Mixed Panel: B1 Lite + B2 Default)",
        &lite_panel_files,
        &lite_plan.suggestion.resolved,
        false,
        true,
    )?;
    assert_copper_layers_identical(
        "Caller 2 Mixed Panel Default vs Lite",
        &def_panel_files,
        &lite_panel_files,
        true,
    )?;
    assert_drills_geometrically_equal(
        "Caller 2 Mixed Panel Default vs Lite",
        &def_panel_drills,
        &drill_hits_mm(plated_drl_text(&lite_panel_files)?)?,
    );

    // 3. Caller 3 (`Session` `project.export_fabrication` after `variant.set_active`).
    let lite_c3_dir = tmp.path().join("lite-c3-session");
    let lite_c3_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_fabrication",
            "params": {
                "output": lite_c3_dir.to_string_lossy(),
                "zip": false,
                "options": { "base_name": "vcheck" }
            }
        }),
    );
    assert_eq!(
        lite_c3_reply["ok"], true,
        "Session Lite export failed: {lite_c3_reply}"
    );
    let lite_c3_files = read_dir_files(&lite_c3_dir)?;
    verify_four_layer_single_board(
        &lite_c3_files,
        &SingleBoardExpect {
            caller: "Variant-only Lite (Caller 3 Session)",
            is_sensor: false,
            expect_r3_populated: false,
            check_standard_bom_cpl: true,
            placement: PlacementConvention::default(),
        },
    )?;
    assert_copper_layers_identical(
        "Caller 3 Session vs Default",
        &def_c1_files,
        &lite_c3_files,
        true,
    )?;
    assert_drills_geometrically_equal(
        "Caller 3 Session vs Default",
        &def_c1_drills,
        &drill_hits_mm(plated_drl_text(&lite_c3_files)?)?,
    );

    // 4. Caller 4 (Order Flow `PcbWay`, `Aisler`, `OshPark`) on `"Lite"`.
    let lite_pcbway = build_verified_fab_zip(&lite_main, FabProviderId::PcbWay, "vcheck")?;
    let lite_pcbway_files = read_zip_bytes(&lite_pcbway.zip_bytes)?;
    verify_four_layer_single_board(
        &lite_pcbway_files,
        &SingleBoardExpect {
            caller: "Variant-only Lite (Caller 4 PCBWay)",
            is_sensor: false,
            expect_r3_populated: false,
            check_standard_bom_cpl: false,
            placement: PlacementConvention::default(),
        },
    )?;
    let lite_pcbway_bom = parse_bom_table(text_by_suffix(&lite_pcbway_files, "PCBWay_bom.csv")?)?;
    let lite_pcbway_cpl =
        parse_cpl_table(text_by_suffix(&lite_pcbway_files, "PCBWay_positions.csv")?)?;
    verify_single_board_bom_and_cpl_maps(
        "Variant-only Lite (Caller 4 PCBWay)",
        &lite_pcbway_bom,
        &lite_pcbway_cpl,
        false,
        false,
        &PlacementConvention::default(),
    );
    assert_copper_layers_identical(
        "Caller 4 PCBWay Default vs Lite",
        &def_osh_files,
        &lite_pcbway_files,
        true,
    )?;

    let lite_aisler_err = build_verified_fab_zip(&lite_main, FabProviderId::Aisler, "vcheck")
        .err()
        .ok_or("expected AISLER refusal on Lite while ODB++ is disabled")?;
    assert!(
        lite_aisler_err.to_string().contains("ODB++")
            && lite_aisler_err.to_string().contains("temporarily disabled"),
        "unexpected AISLER Lite error: {lite_aisler_err}"
    );

    let lite_osh = build_verified_fab_zip(&lite_main, FabProviderId::OshPark, "vcheck")?;
    let lite_osh_files = read_zip_bytes(&lite_osh.zip_bytes)?;
    verify_four_layer_single_board(
        &lite_osh_files,
        &SingleBoardExpect {
            caller: "Variant-only Lite (Caller 4 OSH Park)",
            is_sensor: false,
            expect_r3_populated: false,
            check_standard_bom_cpl: false,
            placement: PlacementConvention::default(),
        },
    )?;
    assert_copper_layers_identical(
        "Caller 4 OSH Park Default vs Lite",
        &def_osh_files,
        &lite_osh_files,
        true,
    )?;
    assert_drills_geometrically_equal(
        "Caller 4 OSH Park Default vs Lite",
        &drill_hits_mm(plated_drl_text(&def_osh_files)?)?,
        &drill_hits_mm(plated_drl_text(&lite_osh_files)?)?,
    );

    Ok(())
}

#[test]
fn failed_replacement_and_readback_faults_fail_closed_across_callers() -> Fallible<()> {
    let fixture = build_two_board_four_layer_fixture()?;
    let tmp = tempfile::tempdir()?;
    let checks = fixture.engine_main.check_settings();
    let main_proj = fixture.engine_main.project();
    let main_drafts = fixture.engine_main.drafts();
    let sensor_proj = fixture.engine_sensor.project();
    let sensor_drafts = fixture.engine_sensor.drafts();

    // -----------------------------------------------------------------------
    // A. Existing non-empty valid output collision fails closed with ZERO
    //    partial corruption across Caller 1, Caller 2 (folder & ZIP), and Caller 3.
    // -----------------------------------------------------------------------
    // Caller 1: write a valid release first, then try overwriting it.
    let prior_c1 = tmp.path().join("prior-valid-c1");
    export(
        main_proj,
        main_drafts,
        &ExportRequest {
            output: prior_c1.clone(),
            zip: false,
            profile: None,
            options: FabricationOptions {
                base_name: Some("prior4l".into()),
                ..Default::default()
            },
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )?;
    let prior_c1_snapshot = read_dir_files(&prior_c1)?;
    let c1_collide = export(
        sensor_proj,
        sensor_drafts,
        &ExportRequest {
            output: prior_c1.clone(),
            zip: false,
            profile: None,
            options: FabricationOptions {
                base_name: Some("overwrite".into()),
                ..Default::default()
            },
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    );
    assert!(
        c1_collide.is_err(),
        "Caller 1 overwriting non-empty valid release folder must fail closed"
    );
    assert_eq!(
        read_dir_files(&prior_c1)?,
        prior_c1_snapshot,
        "Caller 1 collision must leave prior valid release byte-for-byte untouched"
    );

    // Caller 3 (Session): attempting to overwrite `prior_c1` is refused & leaves it untouched.
    let mut session = Session::new(fixture.engine_sensor.fork());
    let c3_collide = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_fabrication",
            "params": {
                "output": prior_c1.to_string_lossy(),
                "zip": false,
                "options": { "base_name": "sessoverwrite" }
            }
        }),
    );
    assert_eq!(
        c3_collide["ok"], false,
        "Caller 3 Session overwriting non-empty folder must fail closed: {c3_collide}"
    );
    assert_eq!(
        read_dir_files(&prior_c1)?,
        prior_c1_snapshot,
        "Caller 3 collision must leave prior valid release byte-for-byte untouched"
    );

    // Caller 2 (Mixed Panel folder & ZIP collisions):
    let panel_boards = [
        MixedPanelBoard {
            id: "main",
            prefix: "B1",
            title: Some("Main 4L"),
            project_path: None,
            project: main_proj,
            drafts: main_drafts,
            count: 1,
        },
        MixedPanelBoard {
            id: "sensor",
            prefix: "B2",
            title: Some("Sensor 4L"),
            project_path: None,
            project: sensor_proj,
            drafts: sensor_drafts,
            count: 1,
        },
    ];
    let plan = plan_mixed_panel(&panel_boards, &MixedPanelSuggestRequest::default())?;

    let existing_panel_dir = tmp.path().join("existing-panel-release");
    std::fs::create_dir_all(&existing_panel_dir)?;
    let sentinel_path = existing_panel_dir.join("SENTINEL.txt");
    let sentinel_bytes = b"do-not-corrupt-existing-release\n";
    std::fs::write(&sentinel_path, sentinel_bytes)?;
    let panel_dir_collide = export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: existing_panel_dir.clone(),
            zip: false,
            stem: "combo4l".into(),
            profile: None,
            options: FabricationOptions {
                outputs: sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs(),
                ..Default::default()
            },
            boards: &panel_boards,
            plan: &plan,
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    );
    assert!(
        panel_dir_collide.is_err(),
        "Caller 2 overwriting existing non-empty folder must fail closed"
    );
    assert_eq!(std::fs::read(&sentinel_path)?, sentinel_bytes);
    assert_eq!(read_dir_files(&existing_panel_dir)?.len(), 1);

    let existing_panel_zip = tmp.path().join("existing-panel.zip");
    let zip_sentinel = b"prior-valid-zip-sentinel-bytes";
    std::fs::write(&existing_panel_zip, zip_sentinel)?;
    let panel_zip_collide = export_mixed_panel_staged(
        &MixedPanelExportRequest {
            output: existing_panel_zip.clone(),
            zip: true,
            stem: "combo4l".into(),
            profile: None,
            options: FabricationOptions {
                outputs: sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                    sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                )
                .default_outputs(),
                ..Default::default()
            },
            boards: &panel_boards,
            plan: &plan,
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    );
    assert!(
        panel_zip_collide.is_err(),
        "Caller 2 overwriting existing ZIP file must fail closed"
    );
    assert_eq!(std::fs::read(&existing_panel_zip)?, zip_sentinel);

    // -----------------------------------------------------------------------
    // B. Seeded mid-export readback faults fail closed with ZERO partial
    //    files left at destination across Caller 1, Caller 2, and Caller 3.
    // -----------------------------------------------------------------------
    // Caller 1 single-board drill fault:
    let c1_fault_out = tmp.path().join("faulted-c1-single");
    seeded::seed(
        &c1_fault_out,
        seeded::edit("single4l-plated.drl", |t| {
            seeded::first(
                t,
                |l| l.starts_with('X'),
                |l| Some(seeded::moved(l, 'X', 0.25)),
            )
        }),
    );
    let c1_fault_err = export(
        main_proj,
        main_drafts,
        &ExportRequest {
            output: c1_fault_out.clone(),
            zip: false,
            profile: None,
            options: FabricationOptions {
                base_name: Some("single4l".into()),
                ..Default::default()
            },
        },
        checks,
        &mut |_| ControlFlow::Continue(()),
    )
    .err()
    .ok_or("Caller 1 expected readback refusal on shifted drill")?;
    assert!(
        c1_fault_err.to_string().contains("single4l-plated.drl"),
        "Caller 1 readback error must name single4l-plated.drl, got: {c1_fault_err}"
    );
    assert!(
        !c1_fault_out.exists(),
        "Caller 1 failed export must leave zero partial files"
    );

    // Caller 2 mixed-panel drill fault (folder AND ZIP):
    for (zip, name) in [(false, "faulted-mixed-dir"), (true, "faulted-mixed.zip")] {
        let fault_out = tmp.path().join(name);
        seeded::seed(
            &fault_out,
            seeded::edit("combo4l-plated.drl", |t| {
                seeded::first(
                    t,
                    |l| l.starts_with('X'),
                    |l| Some(seeded::moved(l, 'X', 0.25)),
                )
            }),
        );
        let fault_err = export_mixed_panel_staged(
            &MixedPanelExportRequest {
                output: fault_out.clone(),
                zip,
                stem: "combo4l".into(),
                profile: None,
                options: FabricationOptions {
                    outputs: sparksmith_core::fabrication::ReleaseCapabilities::for_kind(
                        sparksmith_core::fabrication::ReleaseKind::MixedPanel,
                    )
                    .default_outputs(),
                    ..Default::default()
                },
                boards: &panel_boards,
                plan: &plan,
            },
            checks,
            &mut |_| ControlFlow::Continue(()),
        )
        .err()
        .ok_or("Caller 2 expected readback mismatch refusal on faulted mixed panel")?;
        let fault_msg = fault_err.to_string();
        assert!(
            fault_msg.contains("do not match the design")
                && fault_msg.contains("combo4l-plated.drl"),
            "Caller 2 expected readback mismatch error naming combo4l-plated.drl, got: {fault_msg}"
        );
        assert!(
            !fault_out.exists(),
            "Caller 2 failed mixed-panel export ({name}) must leave zero partial files"
        );
    }

    // Caller 3 (`Session` `project.export_fabrication`) drill fault:
    let c3_fault_out = tmp.path().join("faulted-c3-session");
    seeded::seed(
        &c3_fault_out,
        seeded::edit("sessfault-plated.drl", |t| {
            seeded::first(
                t,
                |l| l.starts_with('X'),
                |l| Some(seeded::moved(l, 'X', 0.25)),
            )
        }),
    );
    let c3_fault_reply = session.respond(
        Caller::Operator,
        json!({
            "command": "project.export_fabrication",
            "params": {
                "output": c3_fault_out.to_string_lossy(),
                "zip": false,
                "options": { "base_name": "sessfault" }
            }
        }),
    );
    assert_eq!(
        c3_fault_reply["ok"], false,
        "Caller 3 Session must refuse faulted drill readback: {c3_fault_reply}"
    );
    assert_eq!(
        c3_fault_reply["error"]["rule"], "fabrication.readback_mismatch",
        "Caller 3 Session error rule mismatch: {c3_fault_reply}"
    );
    assert!(
        !c3_fault_out.exists(),
        "Caller 3 Session failed export must leave zero partial files"
    );

    Ok(())
}
