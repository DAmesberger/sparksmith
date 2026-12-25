//! An original KiCad project for the KiCad-import tests and demonstration,
//! written here and never in the product (feature `test-fixtures`): a
//! 60-footprint board of invented parts, its project file and invented
//! datasheets as small text PDFs. No KiCad library or file is read or
//! copied; the footprints are written from their lands.
use sparksmith_core::library::Pad;
use std::io::Result;
use std::path::{Path, PathBuf};

/// Two 0603 chip lands, 1.5 mm apart.
pub fn chip(name: &str, at: [f64; 2], value: &str) -> String {
    format!(
        r#"(footprint "Original:Chip0603" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "{value}")
        (pad "1" smd roundrect (at -0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A"))
        (pad "2" smd roundrect (at 0.75 0) (size 0.85 0.95) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net 2 "B")))"#,
        at[0], at[1]
    )
}

/// Six gull-wing lands on a 0.95 mm pitch, rows 2.6 mm apart (a SOT-23-6's).
pub fn six(name: &str, at: [f64; 2], value: &str, mpn: &str) -> String {
    let mut out = format!(
        r#"(footprint "Original:Six" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "{value}"){}"#,
        at[0],
        at[1],
        if mpn.is_empty() {
            String::new()
        } else {
            format!(r#" (property "MPN" "{mpn}")"#)
        }
    );
    for (number, x, y, net) in [
        (1, -0.95, 1.3, 1),
        (2, 0.0, 1.3, 2),
        (3, 0.95, 1.3, 3),
        (4, 0.95, -1.3, 4),
        (5, 0.0, -1.3, 1),
        (6, -0.95, -1.3, 2),
    ] {
        out.push_str(&format!(
            r#"(pad "{number}" smd roundrect (at {x} {y}) (size 0.6 1.0) (roundrect_rratio 0.25) (layers "F.Cu" "F.Paste" "F.Mask") (net {net} "{}"))"#,
            ["", "A", "B", "C", "D"][net]
        ));
    }
    out.push(')');
    out
}

/// Three lands no shipped preset makes: an odd triangle.
pub fn odd(name: &str, at: [f64; 2], value: &str, mpn: &str) -> String {
    format!(
        r#"(footprint "Original:Odd" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "{value}"){}
        (pad "1" smd rect (at -1.3 0) (size 0.7 0.4) (layers "F.Cu" "F.Paste" "F.Mask") (net 3 "C"))
        (pad "2" smd rect (at 1.1 0.2) (size 0.5 0.9) (layers "F.Cu" "F.Paste" "F.Mask") (net 4 "D"))
        (pad "3" smd rect (at 0.2 2.7) (size 1.2 0.3) (layers "F.Cu" "F.Paste" "F.Mask") (net 1 "A")))"#,
        at[0],
        at[1],
        if mpn.is_empty() {
            String::new()
        } else {
            format!(r#" (property "MPN" "{mpn}")"#)
        }
    )
}

/// An original board of 60 footprints and 10 distinct parts: 32 chip
/// passives in five values, 20 SOT-23-6 parts in three, two odd parts with
/// a part number no preset makes, and six odd ones with none.
pub fn sixty() -> String {
    sixty_with(&|name, at| six(name, at, "Regulator", "EXR-6DBVR"))
}

/// [`sixty`] with the regulators' footprints `regulator` writes.
pub fn sixty_with(regulator: &dyn Fn(&str, [f64; 2]) -> String) -> String {
    let mut footprints = Vec::new();
    let mut slot = 0usize;
    let mut at = || {
        let k = slot;
        slot += 1;
        [8.0 + (k % 12) as f64 * 9.0, 6.0 + (k / 12) as f64 * 7.0]
    };
    let n = |prefix: &str, count: &mut usize| {
        *count += 1;
        format!("{prefix}{count}")
    };
    let (mut r, mut c, mut u, mut j) = (0, 0, 0, 0);
    for (value, count) in [("10k", 8), ("4k7", 6), ("1k", 4)] {
        for _ in 0..count {
            footprints.push(chip(&n("R", &mut r), at(), value));
        }
    }
    for (value, count) in [("100n", 10), ("1u", 4)] {
        for _ in 0..count {
            footprints.push(chip(&n("C", &mut c), at(), value));
        }
    }
    for (value, mpn, count) in [
        ("Regulator", "EXR-6DBVR", 6),
        ("Switch", "EXS-6DBVR", 4),
        ("Buffer", "", 10),
    ] {
        for _ in 0..count {
            let name = n("U", &mut u);
            footprints.push(if value == "Regulator" {
                regulator(&name, at())
            } else {
                six(&name, at(), value, mpn)
            });
        }
    }
    for _ in 0..2 {
        footprints.push(odd(&n("U", &mut u), at(), "Sensor", "EXQ-3"));
    }
    for _ in 0..6 {
        footprints.push(odd(&n("J", &mut j), at(), "Pads", ""));
    }
    debug_assert_eq!(footprints.len(), 60);
    format!(
        r#"(kicad_pcb (version 20240108) (generator "sparksmith kicad-import test")
        (general (thickness 1.6)) (layers (0 "F.Cu" signal) (31 "B.Cu" signal))
        (net 0 "") (net 1 "A") (net 2 "B") (net 3 "C") (net 4 "D")
        (gr_rect (start 0 0) (end 120 60) (stroke (width 0.1) (type default)) (layer "Edge.Cuts"))
        {})"#,
        footprints.concat()
    )
}

/// The project folder of the board `text`.
pub fn project_of(dir: &Path, text: &str) -> Result<PathBuf> {
    std::fs::write(dir.join("sixty.kicad_pcb"), text)?;
    let pro = dir.join("sixty.kicad_pro");
    std::fs::write(&pro, "{}")?;
    Ok(pro)
}

/// A KiCad footprint drawing `pads` (a library footprint's), each grown by
/// `grow` mm on both sides: the file a designer would have for that part.
pub fn drawn(name: &str, at: [f64; 2], pads: &[Pad], grow: f64) -> String {
    use sparksmith_core::library::PadShape;
    let mut out = format!(
        r#"(footprint "Original:Drawn" (layer "F.Cu") (at {} {})
        (property "Reference" "{name}") (property "Value" "Regulator") (property "MPN" "EXR-6DBVR")"#,
        at[0], at[1]
    );
    for (k, pad) in pads.iter().enumerate() {
        let [x, y] = pad.position.to_mm_f64();
        let angle = pad.rotation_mdeg.to_degrees_f64();
        let shape = match &pad.shape {
            PadShape::Rect { size } => {
                let [w, h] = size.to_mm_f64();
                format!(
                    "rect (at {x} {} {angle}) (size {} {})",
                    -y,
                    w + grow,
                    h + grow
                )
            }
            PadShape::RoundRect {
                size, radius_ratio, ..
            } => {
                let [w, h] = size.to_mm_f64();
                format!(
                    "roundrect (at {x} {} {angle}) (size {} {}) (roundrect_rratio {radius_ratio})",
                    -y,
                    w + grow,
                    h + grow
                )
            }
            other => format!("rect (at {x} {}) (size 0.5 0.5) ; {other:?}", -y),
        };
        out.push_str(&format!(
            r#"(pad "{}" smd {shape} (layers "F.Cu" "F.Paste" "F.Mask") (net {} "{}"))"#,
            pad.number,
            k % 4 + 1,
            ["A", "B", "C", "D"][k % 4]
        ));
    }
    out.push(')');
    out
}

/// [`sixty`] whose sensors' `Datasheet` field is `datasheet`.
pub fn sixty_with_datasheet(datasheet: &str) -> String {
    sixty().replace(
        r#"(property "MPN" "EXQ-3")"#,
        &format!(r#"(property "MPN" "EXQ-3") (property "Datasheet" "{datasheet}")"#),
    )
}

/// A one-page PDF whose page reads `text`, then enough other words to be
/// read as text (a page with few reads as a drawing).
pub fn pdf(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let page = format!(
        "{text} {}",
        "ELECTRICAL CHARACTERISTICS AND ORDERING ".repeat(14)
    );
    std::fs::write(path, super::text_pdf(&[&page]))?;
    Ok(())
}

/// A three-page datasheet as part design reads it: the pin table (with
/// `number` on it), the SOT-23-6 drawing, the ordering table printing
/// `number`. Each page has words enough to be read as text.
pub fn part_sheet(path: &Path, number: &str) -> Result<()> {
    part_sheet_with(path, number, "4 NC -")
}

/// [`part_sheet`] whose pin table prints pin 4 as `pin4`.
pub fn part_sheet_with(path: &Path, number: &str, pin4: &str) -> Result<()> {
    let words = |first: &str, more: &str| format!("{first} {}", more.repeat(14));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(
        path,
        super::text_pdf(&[
            &words(
                &format!(
                    "{number} PIN TABLE PIN NAME TYPE 1 IN P 2 GND P 3 EN I {pin4} 5 OUT O 6 FB I"
                ),
                "PIN 1 IN PIN 2 GND PIN 3 EN ",
            ),
            &words(
                "PACKAGE OUTLINE SOT-23-6 6 LEADS 0.95 MM PITCH LEAD WIDTH 0.5 MM BODY 3 MM BY 1.6 MM SPAN 3.3 MM",
                "ALL DIMENSIONS IN MILLIMETRES ",
            ),
            &words(
                &format!("ORDERING INFORMATION {number} SOT-23-6 TAPE AND REEL"),
                "ORDERABLE PART NUMBERS ",
            ),
        ]),
    )?;
    Ok(())
}

/// The demonstration project of milestone 3, written into `dir`: the
/// 60-footprint board with
/// - its regulators drawn with `wide` (the lands of a SOT-23-6 whose lead
///   span no shipped preset has), as EXW-6 by Exemplar, with its datasheet
///   in `sheets/` (pin 4 a switch output, since the board wires it): the
///   part K2 makes as a child and places from the library;
/// - the sensor EXQ-3 by Exemplar, with its datasheet in `sheets/`: a
///   second child that makes and publishes it;
/// - the pads J1 and J2 as EXP-2, whose datasheet field is a web link and
///   whose one-page note in `sheets/` holds no pin table: a child that
///   fails, left open with its reason.
///
/// Answers the project file's path.
pub fn kicad_demo(dir: &Path, wide: &[Pad]) -> Result<PathBuf> {
    let text = sixty_with(&|name, at| {
        drawn(name, at, wide, 0.0).replace(
            r#"(property "Value" "Regulator") (property "MPN" "EXR-6DBVR")"#,
            r#"(property "Value" "Wide") (property "MPN" "EXW-6") (property "Manufacturer" "Exemplar")"#,
        )
    })
    .replace(
        r#"(property "MPN" "EXQ-3")"#,
        r#"(property "MPN" "EXQ-3") (property "Manufacturer" "Exemplar")"#,
    );
    let pads = |reference: &str| {
        (
            format!(r#"(property "Reference" "{reference}") (property "Value" "Pads")"#),
            format!(
                r#"(property "Reference" "{reference}") (property "Value" "Pads") (property "MPN" "EXP-2") (property "Datasheet" "https://example.com/exp2.pdf")"#
            ),
        )
    };
    let mut text = text;
    for reference in ["J1", "J2"] {
        let (from, to) = pads(reference);
        text = text.replace(&from, &to);
    }
    let project = project_of(dir, &text)?;
    part_sheet_with(&dir.join("sheets/exw6.pdf"), "EXW-6", "4 SW O")?;
    part_sheet(&dir.join("sheets/exq3.pdf"), "EXQ-3")?;
    pdf(&dir.join("sheets/exp2.pdf"), "EXP-2 PADS ONE PAGE NOTE")?;
    Ok(project)
}

/// The pads of the SOT-23-6 the tabbed generator makes, on `session`, with
/// a lead span of 3.3 mm instead of its preset's 2.8 mm: lands no shipped
/// preset fits, which part design makes from a datasheet stating that span.
pub fn wide_pads(
    session: &mut sparksmith_automation::Session,
) -> std::result::Result<Vec<Pad>, String> {
    let made = session.dispatch(
        serde_json::json!({"command": "library.generate_part", "params": {
        "generator": "tabbed", "scope": "component", "preset": "tabbed-sot-23-6",
        "params": {"span": 3_300_000},
        "expected_revision": session.engine().revision()}}),
    );
    if made["ok"] != true {
        return Err(format!("the wide part was not made: {made}"));
    }
    let library = &session.engine().project().library;
    let footprint = library
        .generated
        .last()
        .ok_or("the generator made no part")?
        .refs()
        .map_err(|e| e.to_string())?
        .footprint;
    Ok(library
        .footprint(footprint)
        .ok_or("the made part has no footprint")?
        .definition
        .pads
        .clone())
}
