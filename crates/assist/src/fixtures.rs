//! Test fixtures, never in the product: an invented radio module, EXR-22,
//! its datasheet as a small text PDF, and the answers a model gives the
//! datasheet workflow's three judgement steps for it. The desktop's and the
//! CLI's tests run the workflow on these (feature `test-fixtures`).
use serde_json::{Value, json};

pub mod kicad;

/// A valid PDF, written by hand, with one page per text and a known size
/// (612 × 792 points); a page with empty text has none, and a text's lines
/// are the page's lines.
pub fn text_pdf(pages: &[&str]) -> Vec<u8> {
    let mut objects: Vec<String> = Vec::new();
    let n = pages.len();
    let kids: Vec<String> = (0..n).map(|k| format!("{} 0 R", 4 + 2 * k)).collect();
    objects.push("<< /Type /Catalog /Pages 2 0 R >>".into());
    objects.push(format!(
        "<< /Type /Pages /Kids [{}] /Count {n} >>",
        kids.join(" ")
    ));
    objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into());
    for (k, text) in pages.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {} 0 R /Resources << /Font << /F1 3 0 R >> >> >>",
            5 + 2 * k
        ));
        let stream = if text.is_empty() {
            // A filled square, so a drawing-only page renders something.
            "0 0 0 rg 100 100 200 200 re f".to_owned()
        } else if text.contains('\n') {
            // One text line per line, 14 points apart.
            let lines: Vec<String> = text.lines().map(|l| format!("({l}) Tj T*")).collect();
            format!("BT /F1 10 Tf 14 TL 36 760 Td {} ET", lines.join(" "))
        } else {
            format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET")
        };
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (k, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", k + 1).as_bytes());
    }
    let xref = out.len();
    let count = objects.len() + 1;
    out.extend_from_slice(format!("xref\n0 {count}\n0000000000 65535 f \n").as_bytes());
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    out
}

/// EXR-22: 8 + 6 + 8 castellated pads at 1.27 mm and a 2 × 2 ground array
/// (terminal 23). Invented for the tests.
pub fn pinout() -> Value {
    let mut pins = Vec::new();
    for n in 1..=22u32 {
        let (name, functions, default) = match n {
            1 | 22 => (
                format!("GND{n}"),
                json!([{"label": "gnd", "direction": "power_input", "signal": "power"}]),
                "gnd",
            ),
            2 => (
                "VCC".to_owned(),
                json!([{"label": "vcc", "direction": "power_input", "signal": "power"}]),
                "vcc",
            ),
            _ => {
                let g = n - 3;
                let mut f = vec![
                    json!({"label": "gpio_in", "direction": "input", "signal": "digital"}),
                    json!({"label": "gpio_out", "direction": "output", "signal": "digital", "drive": "push_pull"}),
                ];
                if g == 0 {
                    f.push(json!({"label": "uart0_tx", "direction": "output", "signal": "digital", "drive": "push_pull", "peripheral": "UART0", "role": "tx", "mux": "F1"}));
                }
                (format!("IO{g}"), json!(f), "gpio_in")
            }
        };
        pins.push(
            json!({"row": format!("r{n}"), "number": {"MOD": n.to_string()}, "name": name,
            "class": "electrical", "functions": functions, "default": default,
            "source": {"page": 3, "table": "Table 1"}}),
        );
    }
    pins.push(
        json!({"row": "r23", "number": {"MOD": "23"}, "name": "EPAD", "class": "electrical",
        "functions": [{"label": "gnd", "direction": "power_input", "signal": "power"}],
        "default": "gnd", "source": {"page": 9, "table": "Figure 4"}}),
    );
    json!({
        "format": 1,
        "device": {"name": "EXR-22 radio module", "reference": {"title": "EXR-22 datasheet (fictitious)", "document_revision": "1"}},
        "variants": [{"name": "MOD", "terminal_count": 23}],
        "peripherals": [{"label": "UART0", "kind": "uart", "roles": [{"label": "tx", "signal": "TX", "required_when_used": true}]}],
        "pins": pins,
        "rules": [{"label": "io0_strap", "script": "if active(\"IO0\", \"uart0_tx\") { warn(\"IO0 selects the boot mode at reset\", [\"IO0\"]) } else { ok() }", "source": {"page": 5}}],
    })
}

/// EXR-22's pin table as the plan gives it (`pin_table`): the pinout's
/// names, each pin's kind from its functions (a GPIO's `io`).
pub fn pin_table() -> Value {
    let pinout = pinout();
    let entries: Vec<String> = pinout["pins"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|row| {
            let directions: Vec<&str> = row["functions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|f| f["direction"].as_str())
                .collect();
            let kind = match directions.as_slice() {
                ["input", "output", ..] => "io",
                [one] => one,
                _ => "passive",
            };
            format!(
                "{}={}:{kind}",
                row["number"]["MOD"].as_str().unwrap_or_default(),
                row["name"].as_str().unwrap_or_default()
            )
        })
        .collect();
    json!(entries)
}

/// Canonical integer-nanometre parameters for the EXR-22 module generator.
pub fn module_params() -> Value {
    json!({
        "width": 14_000_000,
        "length": 20_000_000,
        "height": 2_800_000,
        "board_thickness": 800_000,
        "antenna_length": 5_000_000,
        "can_width": 12_000_000,
        "can_length": 12_400_000,
        "can_x": 0,
        "can_y": -2_200_000,
        "pitch": 1_270_000,
        "pad_length": 1_000_000,
        "pad_width": 800_000,
        "castellation": 500_000,
        "land_width": 800_000,
        "land_outer": 400_000,
        "land_inner": 0,
        "row_sides": ["left", "bottom", "right"],
        "row_counts": [8, 6, 8],
        "row_x": [-6_500_000, -3_175_000, 6_500_000],
        "row_y": [2_200_000, -9_500_000, -6_690_000],
        "ground": true,
        "single_numbers": [],
        "single_x": [],
        "single_y": [],
        "single_length": [],
        "single_width": [],
        "keepout": true,
        "ground_rows": 2,
        "ground_columns": 2,
        "ground_pitch_x": 2_000_000,
        "ground_pitch_y": 2_000_000,
        "ground_size_x": 1_200_000,
        "ground_size_y": 1_200_000,
        "ground_x": 0,
        "ground_y": -3_000_000,
        "ground_rotation": 0,
        "ground_number": "23",
        "keepout_left": 0,
        "keepout_right": 0,
        "keepout_top": 0
    })
}

/// EXR-22's package plan parameters: the module generator values, the pin table
/// and its (invented) part number.
pub fn plan_params() -> Value {
    let mut params = module_params();
    params["pin_table"] = pin_table();
    params["part_numbers"] = json!(["Exemplar Radio Works=EXR-22"]);
    params
}

/// EXR-22's datasheet: a pin table on page 1 and a drawing on page 2, at
/// `path`.
pub fn exr22_datasheet(path: &std::path::Path) -> std::io::Result<()> {
    let table = format!(
        "EXR-22 PIN TABLE {}",
        "PIN 1 GND PIN 2 VCC PIN 3 IO0 ".repeat(12)
    );
    std::fs::write(path, text_pdf(&[&table, ""]))
}

/// The answers to the datasheet workflow's judgement steps for EXR-22, by
/// step: the package plan, the pinout document and the review report.
pub fn exr22_answers() -> [(&'static str, Value); 3] {
    [
        (
            "plan",
            json!({"generator": "module", "params": plan_params(),
                "why": "EXR-22 module, drawing on page 9",
                "pages": "exr22.pdf: pinout 1, drawing 2, land pattern 2"}),
        ),
        ("pinout", json!({"document": pinout()})),
        (
            "report",
            json!({"report": {
                "part": "EXR-22", "summary": "Synthetic module.",
                "sources": [{"name": "DS", "title": "EXR-22 datasheet", "revision": "1"}],
                "values": [{"item": "pitch", "value": "1.27 mm",
                    "source": {"document": "DS", "page": 9, "location": "Figure 4"}, "confidence": "high"}],
                "open_questions": ["Ground array optional?"]}}),
        ),
    ]
}
