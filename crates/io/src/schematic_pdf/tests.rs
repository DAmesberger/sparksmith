use super::*;
use sparksmith_core::geometry::Bounds;
use sparksmith_core::library::TextMetric;
use sparksmith_core::model::{LabelKind, PortShape, PowerStyle, SheetItem};
use sparksmith_core::schematic::SchematicCommand as C;
use sparksmith_core::{Engine, Operation, Outcome};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

/// A sheet point a test writes in mm; test points lie within the range.
fn pt(p: [f64; 2]) -> sparksmith_core::units::PointNm {
    sparksmith_core::units::PointNm::from_mm_f64_rounded(p).unwrap_or_default()
}

fn nm(mm: f64) -> sparksmith_core::units::Nm {
    sparksmith_core::units::Nm::from_mm_f64_rounded(mm).unwrap_or_default()
}

fn apply(
    engine: &mut Engine,
    command: C,
) -> std::result::Result<Outcome, Box<dyn std::error::Error>> {
    Ok(engine.apply(engine.revision(), Operation::Schematic(command))?)
}

/// The demo with a second sheet used by a sheet symbol on the first, a
/// global label and a power port on it, and a note on the first.
fn two_sheets() -> std::result::Result<(Engine, SheetId), Box<dyn std::error::Error>> {
    let mut engine = Engine::demo()?;
    let Outcome::SheetSymbolPlaced { child, .. } = apply(
        &mut engine,
        C::PlaceSheetSymbol {
            sheet: None,
            child: None,
            name: Some("Power supply".into()),
            position: pt([150.0, -40.0]),
            size: pt([40.0, 30.0]),
        },
    )?
    else {
        return Err("no sheet symbol".into());
    };
    apply(
        &mut engine,
        C::PlaceLabel {
            sheet: Some(child),
            name: "VBUS".into(),
            kind: LabelKind::Global {
                shape: PortShape::Input,
            },
            position: pt([60.0, -60.0]),
            rotation: Default::default(),
            attach: None,
        },
    )?;
    apply(
        &mut engine,
        C::PlaceLabel {
            sheet: Some(child),
            name: "GND".into(),
            kind: LabelKind::Power {
                style: PowerStyle::Ground,
            },
            position: pt([80.0, -80.0]),
            rotation: Default::default(),
            attach: None,
        },
    )?;
    apply(
        &mut engine,
        C::AddDrawing {
            sheet: None,
            item: SheetItem::Text {
                at: pt([20.0, -150.0]),
                text: "Printed note".into(),
                height_nm: nm(2.5),
                rotation: Default::default(),
            },
        },
    )?;
    Ok((engine, child))
}

fn find(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
        .windows(needle.len())
        .filter(|w| *w == needle)
        .count()
}

fn pages(pdf: &[u8]) -> usize {
    find(pdf, b"/Type /Page") - find(pdf, b"/Type /Pages")
}

#[test]
fn every_sheet_prints_one_page_with_its_title_block_and_text() -> TestResult {
    let (engine, _) = two_sheets()?;
    let pdf = schematic_pdf(engine.project(), &[])?;
    assert!(pdf.starts_with(b"%PDF-"));
    assert!(pdf.trim_ascii_end().ends_with(b"%%EOF"));
    assert_eq!(find(&pdf, b"/Type /Pages"), 1);
    assert_eq!(find(&pdf, b"/MediaBox"), 2, "one page per sheet");
    assert_eq!(pages(&pdf), 2);
    for text in [
        "1 of 2",
        "2 of 2",
        "Power supply",
        "Printed note",
        "VBUS",
        "GND",
        engine.project().name.as_str(),
    ] {
        let literal = format!("({text})");
        assert!(
            find(&pdf, literal.as_bytes()) > 0,
            "{literal} is drawn as text"
        );
    }
    // A4 landscape: 297 × 210 mm in points.
    assert!(find(&pdf, b"/MediaBox [0 0 841.8898 595.2756]") == 2);
    Ok(())
}

#[test]
fn a_sheet_symbol_links_to_its_child_page() -> TestResult {
    let (engine, child) = two_sheets()?;
    let pdf = schematic_pdf(engine.project(), &[])?;
    assert_eq!(find(&pdf, b"/Subtype /Link"), 1);
    assert_eq!(find(&pdf, b"/S /GoTo"), 1);
    // Printing the parent alone leaves nothing to link to.
    let first = engine.project().sheets.first();
    assert_ne!(first, child);
    let alone = schematic_pdf(engine.project(), &[first])?;
    assert_eq!(find(&alone, b"/Subtype /Link"), 0);
    Ok(())
}

#[test]
fn a_selection_prints_in_page_order_and_refuses_unknown_sheets() -> TestResult {
    let (engine, child) = two_sheets()?;
    let one = schematic_pdf(engine.project(), &[child, child])?;
    assert_eq!(pages(&one), 1);
    assert!(find(&one, b"(2 of 2)") > 0);
    assert_eq!(find(&one, b"(1 of 2)"), 0);
    let error = schematic_pdf(engine.project(), &[SheetId(99)]);
    assert!(matches!(error, Err(Error::Invalid(_))));
    Ok(())
}

#[test]
fn export_writes_the_file_atomically_and_counts_pages() -> TestResult {
    let (engine, _) = two_sheets()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("schematic.pdf");
    let refuse = WriteProtected::Refuse;
    let count = export_schematic_pdf(engine.project(), &[], &path, refuse)?;
    assert_eq!(count, 2);
    let bytes = std::fs::read(&path)?;
    assert!(bytes.starts_with(b"%PDF-"));
    let other = dir.path().join("x.pdf");
    assert!(export_schematic_pdf(engine.project(), &[SheetId(42)], &other, refuse).is_err());
    assert!(!other.exists());
    Ok(())
}

/// A write-protected PDF is replaced only when the person said so, and stays
/// write-protected.
#[test]
fn a_write_protected_pdf_is_replaced_only_when_told() -> TestResult {
    let (engine, _) = two_sheets()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("schematic.pdf");
    std::fs::write(&path, b"theirs")?;
    let writable = std::fs::metadata(&path)?.permissions();
    let mut protected = writable.clone();
    protected.set_readonly(true);
    std::fs::set_permissions(&path, protected.clone())?;
    let refused = export_schematic_pdf(engine.project(), &[], &path, WriteProtected::Refuse);
    assert!(
        matches!(refused, Err(Error::WriteProtected(_))),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path)?, b"theirs");
    export_schematic_pdf(engine.project(), &[], &path, WriteProtected::Replace)?;
    assert!(std::fs::read(&path)?.starts_with(b"%PDF-"));
    assert_eq!(std::fs::metadata(&path)?.permissions(), protected);
    assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
    std::fs::set_permissions(&path, writable)?;
    Ok(())
}

#[test]
fn ohm_is_spelled_out_for_the_winansi_font() {
    assert_eq!(printable("10 kΩ ±5%"), "10 kOhm ±5%");
    assert_eq!(printable("a–b"), "a–b");
}

/// Whether two boxes overlap by more than touching.
fn overlap(a: &Bounds, b: &Bounds) -> bool {
    a.min[0] < b.max[0] && b.min[0] < a.max[0] && a.min[1] < b.max[1] && b.min[1] < a.max[1]
}

fn ink(d: &Drawing, m: TextMetric) -> Vec<Bounds> {
    d.strokes
        .iter()
        .map(|s| s.shape.bounds(s.width))
        .chain(d.texts.iter().map(|t| t.bounds(m)))
        .collect()
}

/// The gap a label keeps from pin names, numbers and no-connect crosses
/// in this check, mm: about a printed stroke.
const MARK_GAP_MM: f64 = 0.1;

/// The ESP32 dev board's 133 labels and power ports, all attached to pins
/// (gap 22 of docs/e2e-esp32-devboard.md): none overlaps a symbol body or
/// another label on either sheet, nor runs into a pin name or number or a
/// no-connect cross, and the print draws exactly them.
#[test]
fn the_esp32_board_labels_clear_bodies_and_each_other() -> TestResult {
    let path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    ));
    let project = crate::read_project(path)?.project;
    // Label text measured as it prints (capitals in Helvetica).
    let m: TextMetric = scene::LABEL_METRIC;
    assert_eq!(project.sheets.list.len(), 2);
    let mut found = Vec::new();
    let mut count = 0;
    for sheet in project.sheets.list.iter().map(|s| s.id) {
        let printed = scene::sheet_scene(&project, sheet);
        let bodies: Vec<Bounds> = printed
            .units
            .iter()
            .flat_map(|u| &u.shapes)
            .filter(|s| s.fill == Fill::Body)
            .map(|s| s.shape.bounds(0.0))
            .collect();
        // Pin names and numbers, each with the space between it and its
        // pin line (a label's stem must not run under a number), and the
        // no-connect crosses: a label keeps a visible gap from them, across
        // the pin for pin text, all round for a cross. (text, box, gap).
        let marks: Vec<(String, Bounds, Point)> = printed
            .units
            .iter()
            .flat_map(|u| &u.pins)
            .flat_map(|p| {
                let horizontal =
                    (p.end[0] - p.body_end[0]).abs() >= (p.end[1] - p.body_end[1]).abs();
                p.name.iter().chain(&p.number).map(move |t| {
                    let b = t.bounds(m);
                    // Down to the pin line: only a label's leader, which
                    // continues the pin as a wire does, may run under it.
                    let toward = |lo: f64, hi: f64, line: f64| (lo.min(line), hi.max(line));
                    let (region, gap) = if horizontal {
                        let (lo, hi) = toward(b.min[1], b.max[1], p.end[1]);
                        (
                            Bounds {
                                min: [b.min[0], lo],
                                max: [b.max[0], hi],
                            },
                            [0.0, MARK_GAP_MM],
                        )
                    } else {
                        let (lo, hi) = toward(b.min[0], b.max[0], p.end[0]);
                        (
                            Bounds {
                                min: [lo, b.min[1]],
                                max: [hi, b.max[1]],
                            },
                            [MARK_GAP_MM, 0.0],
                        )
                    };
                    (format!("pin text {}", t.text), region, gap)
                })
            })
            .chain(printed.no_connects.iter().map(|p| {
                (
                    "a no-connect cross".to_owned(),
                    Bounds::point(*p).inflated(sparksmith_core::schematic::NO_CONNECT_MM),
                    [MARK_GAP_MM, MARK_GAP_MM],
                )
            }))
            .collect();
        let drawn = scene::sheet_labels(&project, sheet);
        count += drawn.len();
        let name = |id| {
            project
                .label(id)
                .map(|l| l.name.clone())
                .unwrap_or_default()
        };
        for (i, (id, d)) in drawn.iter().enumerate() {
            let boxes = ink(d, m);
            // The label without its leader (a wire-width line from the pin).
            let symbol: Vec<Bounds> = d
                .strokes
                .iter()
                .filter(|s| s.width != scene::WIRE_MM)
                .map(|s| s.shape.bounds(s.width))
                .chain(d.texts.iter().map(|t| t.bounds(m)))
                .collect();
            if bodies.iter().any(|b| boxes.iter().any(|x| overlap(x, b))) {
                found.push(format!("{} ({id}) over a symbol", name(*id)));
            }
            for (what, mark, [gx, gy]) in &marks {
                let grown = |b: &Bounds| Bounds {
                    min: [b.min[0] - gx, b.min[1] - gy],
                    max: [b.max[0] + gx, b.max[1] + gy],
                };
                if symbol.iter().any(|b| overlap(&grown(b), mark)) {
                    found.push(format!("{} ({id}) against {what}", name(*id)));
                }
            }
            for (other, e) in drawn.iter().skip(i + 1) {
                let theirs = ink(e, m);
                if boxes.iter().any(|b| theirs.iter().any(|t| overlap(b, t))) {
                    found.push(format!(
                        "{} ({id}) over {} ({other})",
                        name(*id),
                        name(*other)
                    ));
                }
            }
            // The print draws this same placement.
            for t in &d.texts {
                assert!(printed.items.texts.contains(t), "{} printed", t.text);
            }
        }
    }
    assert_eq!(count, 133);
    assert!(found.is_empty(), "{} overlaps: {found:#?}", found.len());
    Ok(())
}

/// A rounded wire corner prints as its arc, flattened to the curve
/// tolerance (the PDF writer has no arcs): many more line segments than the
/// sharp corner. Where the arc runs is checked on the scene in core.
#[test]
fn a_rounded_wire_corner_prints_as_its_arc() -> TestResult {
    use sparksmith_core::model::{Corner, FreeEnd};
    use sparksmith_core::schematic::WireTarget;
    let mut engine = Engine::default();
    let free = |p: Point| FreeEnd::new(p).map(WireTarget::Free).ok_or("free");
    apply(
        &mut engine,
        C::DrawWire {
            sheet: None,
            from: free([20.0, -20.0])?,
            corners: vec![Corner::sharp(pt([60.0, -20.0]))],
            to: free([60.0, -60.0])?,
        },
    )?;
    let wire = engine.project().wires.first().map(|w| w.id).ok_or("wire")?;
    let segments = |pdf: &[u8]| find(pdf, b" l\n");
    let sharp = schematic_pdf(engine.project(), &[])?;
    apply(
        &mut engine,
        C::SetWireRadius {
            wire,
            index: 0,
            radius: nm(10.0),
        },
    )?;
    let rounded = schematic_pdf(engine.project(), &[])?;
    // A 10 mm quarter arc within 0.02 mm of its chords takes about 13.
    assert!(
        segments(&rounded) >= segments(&sharp) + 10,
        "{} then {}",
        segments(&sharp),
        segments(&rounded)
    );
    Ok(())
}

#[test]
fn printing_a_repeated_sheet_links_to_each_channel() -> TestResult {
    let (mut engine, child) = two_sheets()?;
    let top = engine.project().sheets.first();
    let symbol = engine
        .project()
        .sheet_symbols
        .first()
        .ok_or("symbol")?
        .clone();
    engine.apply(
        engine.revision(),
        Operation::Schematic(
            sparksmith_core::schematic::SchematicCommand::PlaceSheetSymbol {
                sheet: Some(top),
                child: Some(child),
                name: Some("Second channel".into()),
                position: symbol.position,
                size: symbol.size,
            },
        ),
    )?;
    let pdf = schematic_pdf(engine.project(), &[])?;
    assert_eq!(pages(&pdf), 3);
    assert_eq!(find(&pdf, b"/Subtype /Link"), 2);
    assert!(find(&pdf, b"(3 of 3)") > 0);
    assert!(find(&pdf, b"(Second channel)") >= 2);
    Ok(())
}

/// Parse every single-segment stroked line (`x1 y1 m\nx2 y2 l\nS`) from an
/// uncompressed PDF stream, returning pairs of `[x, y]` in points.
fn pdf_line_segments(pdf: &[u8]) -> Vec<([f64; 2], [f64; 2])> {
    let text = String::from_utf8_lossy(pdf);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for w in lines.windows(3) {
        if w[2].trim() != "S" {
            continue;
        }
        let m: Vec<&str> = w[0].split_whitespace().collect();
        let l: Vec<&str> = w[1].split_whitespace().collect();
        if m.len() == 3
            && m[2] == "m"
            && l.len() == 3
            && l[2] == "l"
            && let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
                m[0].parse::<f64>(),
                m[1].parse::<f64>(),
                l[0].parse::<f64>(),
                l[1].parse::<f64>(),
            )
        {
            out.push(([x1, y1], [x2, y2]));
        }
    }
    out
}

#[test]
fn schematic_pdf_renders_rich_text_plain_spans_scripts_and_exact_overline_bars() -> TestResult {
    use sparksmith_core::functions::{
        Direction, Drive, Function, FunctionEdit, SignalKind, TerminalFunctions,
    };
    use sparksmith_core::library::{
        ComponentDefinition, Definition, DefinitionMeta, Terminal, TerminalClass, symbol_blocks,
    };
    use sparksmith_core::{
        FunctionId, InstanceCommand, LibraryCommand, Revision, SymbolRef, TerminalId,
    };

    let mut engine = Engine::default();
    let mk_fn = |id: u32, label: &str, drive: Drive| Function {
        id: FunctionId(id),
        label: label.to_owned(),
        direction: if drive == Drive::None {
            Direction::Input
        } else {
            Direction::Bidirectional
        },
        signal: SignalKind::Digital,
        drive,
        resource_role: None,
        mux: None,
        mux_table: None,
        source: None,
        electrical: None,
        output_enable: None,
    };
    let comp_def = ComponentDefinition {
        next_local: 100,
        designator_prefix: "U".to_owned(),
        terminals: vec![
            Terminal {
                id: TerminalId(1),
                name: "R/~{W}".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![mk_fn(10, "R/~{W}", Drive::None)],
                    design_default: Some(FunctionId(10)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            Terminal {
                id: TerminalId(2),
                name: "~{OE}".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![mk_fn(20, "~{OE}", Drive::None)],
                    design_default: Some(FunctionId(20)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            Terminal {
                id: TerminalId(3),
                name: "V_{CC}".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![mk_fn(30, "V_{CC}", Drive::None)],
                    design_default: Some(FunctionId(30)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            Terminal {
                id: TerminalId(4),
                name: "D^{+}".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![mk_fn(40, "D^{+}", Drive::None)],
                    design_default: Some(FunctionId(40)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            Terminal {
                id: TerminalId(5),
                name: "~{V_{CC}}".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![mk_fn(50, "~{V_{CC}}", Drive::OpenDrain)],
                    design_default: Some(FunctionId(50)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
            Terminal {
                id: TerminalId(6),
                name: "IO4".to_owned(),
                class: TerminalClass::Electrical(TerminalFunctions {
                    functions: vec![
                        mk_fn(60, "gpio4", Drive::PushPull),
                        mk_fn(61, "uart0_txd", Drive::PushPull),
                    ],
                    design_default: Some(FunctionId(60)),
                    gpio: None,
                    options: Vec::new(),
                }),
                note: None,
            },
        ],
        ..ComponentDefinition::default()
    };

    let Outcome::DraftCreated { id: comp_id } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "RichPinIC".to_owned(),
                ..DefinitionMeta::default()
            },
            definition: Definition::Component(ComponentDefinition::default()),
        }),
    )?
    else {
        return Err("no comp draft".into());
    };
    let terms: Vec<(TerminalId, &str)> = comp_def
        .terminals
        .iter()
        .map(|t| (t.id, t.name.as_str()))
        .collect();
    let sym_def = symbol_blocks::named_block_symbol(comp_id, &terms)?;
    let Outcome::DraftCreated { id: sym_id } = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "RichPinIC Sym".to_owned(),
                ..DefinitionMeta::default()
            },
            definition: Definition::Symbol(sym_def),
        }),
    )?
    else {
        return Err("no sym draft".into());
    };
    let mut comp_with_rep = comp_def;
    comp_with_rep.representations.push(SymbolRef {
        id: sym_id,
        revision: Revision(1),
    });
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Edit {
            edits: vec![sparksmith_core::library::DraftEdit {
                id: comp_id,
                meta: DefinitionMeta {
                    name: "RichPinIC".to_owned(),
                    ..DefinitionMeta::default()
                },
                definition: Definition::Component(comp_with_rep),
            }],
        }),
    )?;
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![sym_id, comp_id],
            close: true,
        }),
    )?;
    let Outcome::InstancePlaced { instance, .. } = engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::Place(
            sparksmith_core::instances::NewInstance {
                component: sparksmith_core::ComponentRef {
                    id: comp_id,
                    revision: Revision(1),
                },
                representation: Some(sym_id),
                unit: None,
                physical: None,
                designator: Some("U1".to_owned()),
                properties: Vec::new(),
                sheet: None,
                position: Some(pt([80.0, -80.0])),
            },
        )),
    )?
    else {
        return Err("not placed".into());
    };
    // Select peripheral function `uart0_txd` on IO4 so dynamic label prints in PDF.
    engine.apply(
        engine.revision(),
        Operation::Instance(InstanceCommand::SelectFunctions {
            instance,
            edits: vec![FunctionEdit {
                terminal: TerminalId(6),
                function: Some(FunctionId(61)),
            }],
        }),
    )?;
    // Also add a vertical (90°) note with `~{RESET}` to test rotated overline bars.
    apply(
        &mut engine,
        C::AddDrawing {
            sheet: None,
            item: SheetItem::Text {
                at: pt([160.0, -90.0]),
                text: "~{RESET}".into(),
                height_nm: nm(2.0),
                rotation: sparksmith_core::library::Rotation::R90,
            },
        },
    )?;

    let pdf = schematic_pdf(engine.project(), &[])?;
    let stream = String::from_utf8_lossy(&pdf);

    // 1. Plain text emitted cleanly without raw markup delimiters.
    assert!(stream.contains("(R/W) Tj"), "R/~{{W}} emits (R/W) Tj");
    assert!(stream.contains("(OE) Tj"), "~{{OE}} emits (OE) Tj");
    assert!(stream.contains("(RESET) Tj"), "~{{RESET}} emits (RESET) Tj");
    assert!(stream.contains("(V) Tj") && stream.contains("(CC) Tj"));
    assert!(stream.contains("(D) Tj") && stream.contains("(+) Tj"));
    assert!(
        !stream.contains("~{"),
        "raw ~{{ markup must never appear in schematic PDF"
    );
    assert!(
        !stream.contains("_{"),
        "raw _{{ markup must never appear in schematic PDF"
    );
    assert!(
        !stream.contains("^{"),
        "raw ^{{ markup must never appear in schematic PDF"
    );
    // Dynamic active-function pin label appears in PDF stream (WinAnsi 0xB7 middle dot,
    // which pdf-writer emits as a hex string `<...> Tj`).
    let shown_texts: Vec<String> = stream
        .lines()
        .filter_map(|l| l.strip_suffix(" Tj"))
        .map(|t| {
            if let Some(hex) = t.strip_prefix('<').and_then(|t| t.strip_suffix('>')) {
                (0..hex.len() / 2)
                    .filter_map(|k| u8::from_str_radix(hex.get(2 * k..2 * k + 2)?, 16).ok())
                    .map(char::from)
                    .collect()
            } else {
                t.trim_start_matches('(').trim_end_matches(')').to_owned()
            }
        })
        .collect();
    assert!(
        shown_texts.iter().any(|s| s == "IO4 \u{00b7} uart0_txd"),
        "dynamic pin-mux label IO4 · uart0_txd must print in schematic PDF; got {shown_texts:?}"
    );

    // 2. Exact overline vector stroke above "W" ONLY for pin `R/~{W}`:
    //    pin height = 1.0 mm -> size = 1.0 / 0.718 mm -> width("W") * 72/25.4 pt.
    let pt_per_mm = 72.0 / 25.4;
    let pin_size = sparksmith_core::library::graphics::PIN_TEXT_HEIGHT_MM / CAP_HEIGHT;
    let expected_w_len_pt = crate::pdf::text_width("W", pin_size) * pt_per_mm;
    let expected_rw_len_pt = crate::pdf::text_width("R/W", pin_size) * pt_per_mm;
    let segs = pdf_line_segments(&pdf);
    let has_w_overline = segs.iter().any(|(a, b)| {
        (a[1] - b[1]).abs() < 0.05 && ((b[0] - a[0]).abs() - expected_w_len_pt).abs() < 0.15
    });
    assert!(
        has_w_overline,
        "expected horizontal overline segment of length {expected_w_len_pt:.2} pt above W only (not {expected_rw_len_pt:.2} pt)"
    );
    let has_full_rw_overline = segs.iter().any(|(a, b)| {
        (a[1] - b[1]).abs() < 0.05 && ((b[0] - a[0]).abs() - expected_rw_len_pt).abs() < 0.05
    });
    assert!(
        !has_full_rw_overline,
        "R/~{{W}} must not draw an overline spanning the full R/W width"
    );

    // 3. Rotated 90° `~{RESET}` emits a vertical overline bar (constant x, length == width("RESET")).
    let note_size = 2.0 / CAP_HEIGHT;
    let expected_reset_len_pt = crate::pdf::text_width("RESET", note_size) * pt_per_mm;
    let has_vertical_reset_bar = segs.iter().any(|(a, b)| {
        (a[0] - b[0]).abs() < 0.05 && ((b[1] - a[1]).abs() - expected_reset_len_pt).abs() < 0.2
    });
    assert!(
        has_vertical_reset_bar,
        "rotated 90° ~{{RESET}} must emit a vertical overline bar of length {expected_reset_len_pt:.2} pt"
    );

    Ok(())
}

#[test]
fn color_and_monochrome_schematic_pdf_emit_expected_palettes() -> TestResult {
    use sparksmith_core::model::{BusKind, FreeEnd};
    use sparksmith_core::schematic::WireTarget;

    let (mut engine, child) = two_sheets()?;
    let top = engine.project().sheets.first();

    // Add a local net label, a bus + bus entry, a signal wire, and a no-connect
    // so every semantic element in the colour palette is exercised.
    apply(
        &mut engine,
        C::PlaceLabel {
            sheet: Some(top),
            name: "USB_CC1".into(),
            kind: LabelKind::Local,
            position: pt([60.0, -90.0]),
            rotation: Default::default(),
            attach: None,
        },
    )?;
    let free = |p: Point| FreeEnd::new(p).map(WireTarget::Free).ok_or("free");
    apply(
        &mut engine,
        C::DrawWire {
            sheet: Some(top),
            from: free([25.0, -110.0])?,
            corners: vec![],
            to: free([75.0, -110.0])?,
        },
    )?;
    apply(
        &mut engine,
        C::AddBus {
            sheet: Some(top),
            points: vec![pt([25.0, -130.0]), pt([95.0, -130.0])],
            label: Some("DATA[0..3]".into()),
            kind: BusKind::Vector {
                base: "DATA".into(),
                start: 0,
                end: 3,
            },
        },
    )?;
    let bus = engine
        .project()
        .buses
        .last()
        .map(|b| b.id)
        .ok_or("no bus")?;
    apply(
        &mut engine,
        C::AddBusEntry {
            bus,
            at: pt([40.0, -127.46]),
            delta: pt([2.54, -2.54]),
            member: "DATA[0]".into(),
        },
    )?;
    let _ = child;

    let default_pdf = schematic_pdf(engine.project(), &[])?;
    let explicit_color =
        schematic_pdf_with_style(engine.project(), &[], SchematicPdfStyle::Color)?;
    let mono_pdf = schematic_pdf_with_style(engine.project(), &[], SchematicPdfStyle::Monochrome)?;

    assert_eq!(
        default_pdf, explicit_color,
        "schematic_pdf must default to SchematicPdfStyle::Color"
    );

    let color_stream = String::from_utf8_lossy(&default_pdf);
    let mono_stream = String::from_utf8_lossy(&mono_pdf);

    // Colour PDF must emit distinct RGB operators for each schematic semantic layer:
    // - forest green wires (`0 0.48 0.2 RG`)
    assert!(
        color_stream.contains("0 0.48 0.2 RG"),
        "expected forest-green signal wire strokes in colour PDF"
    );
    // - crimson power ports (`0.72 0.1 0.14 RG` / `rg`)
    assert!(
        color_stream.contains("0.72 0.1 0.14 RG") && color_stream.contains("0.72 0.1 0.14 rg"),
        "expected crimson power-port strokes and labels in colour PDF"
    );
    // - deep maroon symbol outlines (`0.52 0.08 0.08 RG`)
    assert!(
        color_stream.contains("0.52 0.08 0.08 RG"),
        "expected maroon symbol outlines in colour PDF"
    );
    // - steel-blue label outline + pale-blue fill
    assert!(
        color_stream.contains("0.12 0.34 0.68 RG") && color_stream.contains("0.93 0.96 1 rg"),
        "expected steel-blue/pale-blue net-label pill styling in colour PDF"
    );
    // - cobalt-blue buses
    assert!(
        color_stream.contains("0.08 0.3 0.72 RG"),
        "expected cobalt-blue bus strokes in colour PDF"
    );
    // - indigo/teal sheet symbols
    assert!(
        color_stream.contains("0.12 0.42 0.52 RG"),
        "expected indigo/teal sheet symbol strokes in colour PDF"
    );
    // - distinct bold navy refdes (`/F2` + `0.12 0.18 0.46 rg`) vs dark teal value (`0.08 0.36 0.36 rg`)
    assert!(
        color_stream.contains("0.12 0.18 0.46 rg") && color_stream.contains("/F2 "),
        "expected bold dark-navy refdes text in colour PDF"
    );
    assert!(
        color_stream.contains("0.08 0.36 0.36 rg"),
        "expected dark-teal value text in colour PDF"
    );

    // Also verify filled IC symbol bodies (ivory fill) & amber-red no-connect crosses
    // on the full ESP32-S31 example schematic, and strict grayscale in Monochrome mode.
    let esp_path = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith"
    ));
    let esp_project = crate::read_project(esp_path)?.project;
    let esp_color = schematic_pdf(&esp_project, &[])?;
    let esp_color_stream = String::from_utf8_lossy(&esp_color);
    assert!(
        esp_color_stream.contains("0.996 0.988 0.945 rg"),
        "expected subtle ivory symbol body fill in colour PDF"
    );
    assert!(
        esp_color_stream.contains("0.78 0.2 0.1 RG"),
        "expected warm amber-red no-connect crosses in colour PDF"
    );
    let esp_mono = schematic_pdf_with_style(&esp_project, &[], SchematicPdfStyle::Monochrome)?;
    let esp_mono_stream = String::from_utf8_lossy(&esp_mono);
    assert!(
        !esp_mono_stream.contains(" RG\n") && !esp_mono_stream.contains(" rg\n"),
        "monochrome ESP32 PDF must emit zero RGB operators"
    );

    // Monochrome PDF must emit strictly grayscale/black ink (ZERO RGB operators!).
    assert!(
        !mono_stream.contains(" RG\n") && !mono_stream.contains(" rg\n"),
        "monochrome PDF must emit strictly grayscale/black operators with zero RGB strokes/fills"
    );
    assert!(
        mono_stream.contains("0 G\n") && mono_stream.contains("0 g\n"),
        "monochrome PDF must emit black ink operators"
    );
    assert!(
        mono_stream.contains("(USB_CC1) Tj")
            && mono_stream.contains("(VBUS) Tj")
            && mono_stream.contains("(GND) Tj"),
        "monochrome PDF must still render all schematic text"
    );

    Ok(())
}
