//! What a KiCad project holds, read once and built from nothing: its
//! sheets, symbols, footprints, the distinct parts they are with their
//! uses, nets, rules and what the reader did not understand. The parts are
//! grouped exactly as an import groups them ([`crate::import::group`]), so
//! a part named here is the part a build makes.
use crate::board;
use crate::import::{FootprintFacts, Grouped, ImportError, footprint_facts, group};
use crate::report::{Case, Report};
use crate::schematic::{Schematic, SchematicFiles};
use sparksmith_core::library::Pad;
use std::collections::BTreeMap;

/// One sheet of the schematic.
#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub name: String,
    pub file: String,
}

/// One library symbol the schematic places.
#[derive(Clone, Debug, PartialEq)]
pub struct Symbol {
    pub lib_id: String,
    pub pins: usize,
    pub power: bool,
    /// The references placing it.
    pub uses: Vec<String>,
}

/// One footprint on the board.
#[derive(Clone, Debug, PartialEq)]
pub struct Footprint {
    pub reference: String,
    pub lib_id: String,
    pub value: Option<String>,
    pub mpn: Option<String>,
    pub manufacturer: Option<String>,
    pub back: bool,
    /// Its place in KiCad's frame, mm, and its angle, degrees.
    pub at_mm: [f64; 2],
    pub angle_deg: f64,
    pub pads: usize,
    /// The part it is, by index into [`Inventory::parts`].
    pub part: usize,
}

/// A distinct part: the footprints one definition makes.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub lib_id: String,
    pub value: Option<String>,
    pub mpn: Option<String>,
    /// The manufacturer its first footprint names.
    pub manufacturer: Option<String>,
    /// The `Datasheet` property of its first footprint, as written.
    pub datasheet: Option<String>,
    /// The designator prefix of its first reference.
    pub prefix: String,
    /// Its lands in the footprint's frame, as the part's pads would be.
    pub lands: Vec<Pad>,
    /// The library symbol its references place, when the schematic has one.
    pub symbol: Option<String>,
    /// Why it needs no body, as its source has it; `None` for a part that
    /// needs one ([`crate::models::no_body`]).
    pub no_body: Option<&'static str>,
    /// Its references, in board order.
    pub uses: Vec<String>,
}

/// One net with the pads on it.
#[derive(Clone, Debug, PartialEq)]
pub struct Net {
    pub name: String,
    pub pads: usize,
}

/// The project file's rules, when it has them.
#[derive(Clone, Debug, PartialEq)]
pub struct Rules {
    pub classes: Vec<String>,
    pub patterns: usize,
    pub assignments: usize,
}

/// Everything [`inventory`] read.
#[derive(Clone, Debug, PartialEq)]
pub struct Inventory {
    pub sheets: Vec<Sheet>,
    pub symbols: Vec<Symbol>,
    pub footprints: Vec<Footprint>,
    pub parts: Vec<Part>,
    pub nets: Vec<Net>,
    pub rules: Option<Rules>,
    /// What the reader did not understand or reads differently, counted.
    pub report: Report,
}

/// Read a KiCad board `bytes` with its project file and schematic files,
/// as an import would, and say what it holds.
pub fn inventory(
    bytes: &[u8],
    project_file: Option<&[u8]>,
    schematic: Option<SchematicFiles<'_>>,
) -> Result<Inventory, ImportError> {
    let mut report = Report::default();
    let rules = match project_file.map(crate::project::read) {
        Some(Ok(rules)) => Some(Rules {
            classes: rules
                .default
                .iter()
                .chain(&rules.classes)
                .map(|c| c.name.clone())
                .collect(),
            patterns: rules.patterns.len(),
            assignments: rules.assignments.len(),
        }),
        Some(Err(crate::project::ReadError::Invalid)) => {
            report.add(Case::ProjectUnreadable);
            None
        }
        Some(Err(error)) => {
            return Err(ImportError::Refused {
                step: "project rules",
                reason: error.to_string(),
            });
        }
        None => {
            report.add(Case::NoProject);
            None
        }
    };
    let board = board::read(bytes, &mut report)?;
    report.format_version = board.version;
    report.counts.copper_layers = board.copper.len();
    report.counts.footprints = board.footprints.len();
    let schematic = match schematic.map(crate::schematic::read) {
        Some(Ok(schematic)) => Some(schematic),
        Some(Err(_)) => {
            report.add(Case::SchematicUnreadable);
            None
        }
        None => None,
    };
    let FootprintFacts {
        by_reference,
        part_numbers,
        values,
        ..
    } = footprint_facts(&board, schematic.as_ref());
    let Grouped {
        board_nets,
        definitions,
        uses,
        ..
    } = group(
        &board,
        &by_reference,
        &values,
        &part_numbers,
        true,
        &mut report,
    )?;
    let mut parts: Vec<Part> = Vec::with_capacity(definitions.len());
    for (k, definition) in definitions.into_iter().enumerate() {
        let first = board
            .footprints
            .iter()
            .zip(&uses)
            .find(|(_, u)| **u == k)
            .map(|(fp, _)| fp);
        let no_body = if definition.tie.is_some() {
            Some("fabricated copper tie")
        } else {
            first.and_then(|fp| crate::models::no_body(fp, board_nets))
        };
        let symbol = schematic.as_ref().and_then(|s| {
            let reference = first?.reference.to_ascii_uppercase();
            s.sheets.iter().find_map(|sheet| {
                let file = s.files.get(&sheet.file)?;
                file.symbols
                    .iter()
                    .find(|sym| s.reference(sheet, sym).0.to_ascii_uppercase() == reference)
                    .map(|sym| sym.lib_id.clone())
            })
        });
        parts.push(Part {
            lib_id: first.map(|fp| fp.lib_id.clone()).unwrap_or_default(),
            value: definition.value,
            mpn: definition.mpn,
            manufacturer: uses
                .iter()
                .position(|u| *u == k)
                .and_then(|n| part_numbers.get(n))
                .and_then(|p| p.manufacturer.clone()),
            datasheet: uses
                .iter()
                .position(|u| *u == k)
                .and_then(|n| part_numbers.get(n))
                .and_then(|p| p.datasheet.clone()),
            prefix: first.map_or_else(
                || "U".to_owned(),
                |fp| crate::import::prefix_of(&fp.reference),
            ),
            lands: definition.pads,
            symbol,
            no_body,
            uses: board
                .footprints
                .iter()
                .zip(&uses)
                .filter(|(_, u)| **u == k)
                .map(|(fp, _)| fp.reference.clone())
                .collect(),
        });
    }
    let footprints = board
        .footprints
        .iter()
        .enumerate()
        .map(|(n, fp)| {
            let part = part_numbers.get(n).cloned().unwrap_or_default();
            Footprint {
                reference: fp.reference.clone(),
                lib_id: fp.lib_id.clone(),
                value: values.get(n).cloned().flatten(),
                mpn: part.mpn,
                manufacturer: part.manufacturer,
                back: fp.back,
                at_mm: fp.at.map(|v| v as f64 / 1e6),
                angle_deg: fp.angle,
                pads: fp.pads.len(),
                part: uses.get(n).copied().unwrap_or_default(),
            }
        })
        .collect();
    let mut net_pads: BTreeMap<String, usize> = BTreeMap::new();
    for pad in board.footprints.iter().flat_map(|fp| &fp.pads) {
        if let Some((_, name)) = &pad.net {
            *net_pads.entry(name.clone()).or_default() += 1;
        }
    }
    let nets = net_pads
        .into_iter()
        .map(|(name, pads)| Net { name, pads })
        .collect();
    let (sheets, symbols) = match &schematic {
        Some(s) => (sheets_of(s), symbols_of(s)),
        None => (Vec::new(), Vec::new()),
    };
    Ok(Inventory {
        sheets,
        symbols,
        footprints,
        parts,
        nets,
        rules,
        report,
    })
}

fn sheets_of(schematic: &Schematic) -> Vec<Sheet> {
    schematic
        .sheets
        .iter()
        .map(|s| Sheet {
            name: s.name.clone(),
            file: s.file.clone(),
        })
        .collect()
}

fn symbols_of(schematic: &Schematic) -> Vec<Symbol> {
    let mut by_lib: BTreeMap<String, Symbol> = BTreeMap::new();
    for sheet in &schematic.sheets {
        let Some(file) = schematic.files.get(&sheet.file) else {
            continue;
        };
        for placed in &file.symbols {
            let (reference, _) = schematic.reference(sheet, placed);
            let lib = file.lib.get(&placed.lib_id);
            let row = by_lib
                .entry(placed.lib_id.clone())
                .or_insert_with(|| Symbol {
                    lib_id: placed.lib_id.clone(),
                    pins: lib.map_or(0, |l| l.pins.len()),
                    power: lib.is_some_and(|l| l.power),
                    uses: Vec::new(),
                });
            if !row.uses.contains(&reference) {
                row.uses.push(reference);
            }
        }
    }
    by_lib.into_values().collect()
}
