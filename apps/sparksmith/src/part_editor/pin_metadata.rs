//! Shared pin electrical, signal, drive, class and datasheet provenance
//! presentation and editing for the Component Editor (Symbol and Pins tabs).
//!
//! All controls go through [`crate::kit`] so every row matches the design
//! system in both editable and read-only modes (with crisp full-contrast
//! `kit::value_row` read-only values alongside `disabled_alpha = 0.92`).
//! Validation mirrors [`PinElectrical::within_bounds`] and core bounds.
use super::sentence;
use crate::kit;
use egui::Ui;
use sparksmith_core::TerminalId;
use sparksmith_core::functions::{
    Direction, Drive, EnablePolarity, Function, MAX_ELECTRICAL_SOURCE, OutputEnable, PinElectrical,
    SignalKind, SourceSpan,
};
use sparksmith_core::ids::{MAX_LABEL, printable};
use sparksmith_core::library::{Terminal, TerminalClass};

/// All terminal directions in canonical inspector order.
pub(super) const DIRECTIONS: [Direction; 6] = [
    Direction::Passive,
    Direction::Input,
    Direction::Output,
    Direction::Bidirectional,
    Direction::PowerInput,
    Direction::PowerOutput,
];

/// All terminal signal kinds in canonical inspector order.
pub(super) const SIGNALS: [(SignalKind, &str); 4] = [
    (SignalKind::Unspecified, "Unspecified"),
    (SignalKind::Digital, "Digital"),
    (SignalKind::Analog, "Analog"),
    (SignalKind::Power, "Power"),
];

/// All terminal drive modes in canonical inspector order.
///
/// Kept in one place with [`drive_label`] and [`drive_rows`] so adding
/// `Drive::TriState` + output-enable control pin & polarity is a drop-in
/// extension here.
pub(super) const DRIVES: [(Drive, &str); 6] = [
    (Drive::None, "None"),
    (Drive::PushPull, "Push-pull"),
    (Drive::OpenDrain, "Open-drain"),
    (Drive::OpenSource, "Open-source"),
    (Drive::TriState, "Tri-state"),
    (Drive::Unspecified, "Unspecified"),
];

pub(super) const ENABLE_POLARITIES: [(EnablePolarity, &str); 2] = [
    (EnablePolarity::ActiveLow, "Active low"),
    (EnablePolarity::ActiveHigh, "Active high"),
];

/// Human-readable label for a [`Direction`].
pub(super) fn direction_label(direction: Direction) -> String {
    sentence(direction.label())
}

/// Human-readable label for a [`SignalKind`].
pub(super) fn signal_label(signal: SignalKind) -> &'static str {
    match signal {
        SignalKind::Unspecified => "Unspecified",
        SignalKind::Digital => "Digital",
        SignalKind::Analog => "Analog",
        SignalKind::Power => "Power",
    }
}

/// Human-readable label for a [`Drive`].
pub(super) fn drive_label(drive: Drive) -> &'static str {
    match drive {
        Drive::None => "None",
        Drive::PushPull => "Push-pull",
        Drive::OpenDrain => "Open-drain",
        Drive::OpenSource => "Open-source",
        Drive::TriState => "Tri-state",
        Drive::Unspecified => "Unspecified",
    }
}

pub(super) fn enable_polarity_label(polarity: EnablePolarity) -> &'static str {
    match polarity {
        EnablePolarity::ActiveHigh => "Active high",
        EnablePolarity::ActiveLow => "Active low",
    }
}

/// Format an integer scaled by `scale` (1_000 or 1_000_000) without trailing
/// fractional zeros, preserving exact integer precision.
fn format_scaled_u64(value: u64, scale: u64, unit: &str) -> String {
    let whole = value / scale;
    let frac = value % scale;
    if frac == 0 {
        return format!("{whole} {unit}");
    }
    let digits = if scale == 1_000_000 { 6 } else { 3 };
    let frac_str = format!("{frac:0digits$}");
    let trimmed = frac_str.trim_end_matches('0');
    format!("{whole}.{trimmed} {unit}")
}

/// Format millivolts concisely and losslessly (`"1.8 V"`, `"-300 mV"`, `"0 V"`).
pub(super) fn format_voltage_mv(mv: i64) -> String {
    if mv == 0 {
        return "0 V".to_owned();
    }
    let abs = mv.unsigned_abs();
    if abs >= 1_000 {
        let sign = if mv < 0 { "-" } else { "" };
        format!("{sign}{}", format_scaled_u64(abs, 1_000, "V"))
    } else {
        format!("{mv} mV")
    }
}

/// Format a voltage min/max pair for concise display (`"1.8 V – 3.6 V"`).
pub(super) fn format_voltage_range(min_mv: Option<i64>, max_mv: Option<i64>) -> Option<String> {
    match (min_mv, max_mv) {
        (Some(lo), Some(hi)) => Some(format!(
            "{} \u{2013} {}",
            format_voltage_mv(lo),
            format_voltage_mv(hi)
        )),
        (Some(lo), None) => Some(format!("\u{2265} {}", format_voltage_mv(lo))),
        (None, Some(hi)) => Some(format!("\u{2264} {}", format_voltage_mv(hi))),
        (None, None) => None,
    }
}

/// Format microamps concisely and losslessly (`"20 mA"`, `"250 µA"`, `"1.5 A"`).
pub(super) fn format_current_ua(ua: u32) -> String {
    let v = u64::from(ua);
    if v >= 1_000_000 {
        format_scaled_u64(v, 1_000_000, "A")
    } else if v >= 1_000 {
        format_scaled_u64(v, 1_000, "mA")
    } else {
        format!("{ua} \u{00b5}A")
    }
}

/// Format kilohertz concisely and losslessly (`"50 MHz"`, `"400 kHz"`, `"1.2 GHz"`).
pub(super) fn format_rate_khz(khz: u64) -> String {
    if khz >= 1_000_000 {
        format_scaled_u64(khz, 1_000_000, "GHz")
    } else if khz >= 1_000 {
        format_scaled_u64(khz, 1_000, "MHz")
    } else {
        format!("{khz} kHz")
    }
}

/// Format picoseconds (`"500 ps"`).
pub(super) fn format_edge_ps(ps: u32) -> String {
    format!("{ps} ps")
}

/// Format a [`SourceSpan`] datasheet page/table provenance citation.
pub(super) fn format_source_span(source: &SourceSpan) -> String {
    match (source.page, source.table.as_deref().map(str::trim)) {
        (Some(page), Some(table)) if !table.is_empty() => format!("p. {page} \u{00b7} {table}"),
        (Some(page), _) => format!("p. {page}"),
        (None, Some(table)) if !table.is_empty() => table.to_owned(),
        (None, _) => "Imported".to_owned(),
    }
}

/// Collect unique formatted datasheet citations from all functions of `terminal`.
pub(super) fn terminal_source_summary(terminal: &Terminal) -> Option<String> {
    let functions = terminal.functions()?;
    let mut parts: Vec<String> = Vec::new();
    for function in &functions.functions {
        if let Some(source) = &function.source {
            let text = format_source_span(source);
            if !parts.contains(&text) {
                parts.push(text);
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// One-line summary of non-empty [`PinElectrical`] ratings for tooltips and
/// compact cards.
pub(super) fn electrical_summary(elec: &PinElectrical) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(v) = format_voltage_range(elec.voltage_min_mv, elec.voltage_max_mv) {
        parts.push(v);
    }
    if let Some(ua) = elec.current_max_ua {
        parts.push(format_current_ua(ua));
    }
    if let Some(khz) = elec.max_rate_khz {
        parts.push(format_rate_khz(khz));
    }
    if let Some(ps) = elec.min_edge_ps {
        parts.push(format!("edge {}", format_edge_ps(ps)));
    }
    (!parts.is_empty()).then(|| parts.join(" \u{00b7} "))
}

/// Split trimmed numeric text into `(number_part, unit_part)`.
fn split_number_and_unit(raw: &str) -> (&str, &str) {
    let trimmed = raw.trim();
    let split = trimmed
        .find(|c: char| !matches!(c, '0'..='9' | '.' | '+' | '-' | ' '))
        .unwrap_or(trimmed.len());
    (trimmed[..split].trim(), trimmed[split..].trim())
}

/// Parse a voltage string in V or mV (bare number defaults to mV).
pub(super) fn parse_voltage_mv(raw: &str) -> Result<Option<i64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (num_str, unit) = split_number_and_unit(trimmed);
    let value: f64 = num_str
        .parse()
        .map_err(|_| "Enter a voltage such as 3.3 V or -300 mV".to_owned())?;
    if !value.is_finite() {
        return Err("Voltage must be a finite number".to_owned());
    }
    let scale = match unit.to_ascii_lowercase().as_str() {
        "" | "mv" => 1.0,
        "v" => 1_000.0,
        _ => return Err("Use V or mV, such as 3.3 V or -300 mV".to_owned()),
    };
    let scaled = value * scale;
    // ±1 MV in millivolts keeps integer conversion exact and bounded.
    if !scaled.is_finite() || !(-1_000_000_000.0..=1_000_000_000.0).contains(&scaled) {
        return Err("Voltage is outside the supported range".to_owned());
    }
    Ok(Some(scaled.round() as i64))
}

/// Parse a max current string in µA, mA or A (bare number defaults to µA).
pub(super) fn parse_current_ua(raw: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (num_str, unit) = split_number_and_unit(trimmed);
    let value: f64 = num_str
        .parse()
        .map_err(|_| "Enter a current such as 20 mA or 500 \u{00b5}A".to_owned())?;
    if !value.is_finite() || value < 0.0 {
        return Err("Current must be zero or positive".to_owned());
    }
    let unit_norm = unit
        .replace(['\u{00b5}', '\u{03bc}'], "u")
        .to_ascii_lowercase();
    let scale = match unit_norm.as_str() {
        "" | "ua" => 1.0,
        "ma" => 1_000.0,
        "a" => 1_000_000.0,
        _ => return Err("Use \u{00b5}A, mA or A, such as 20 mA".to_owned()),
    };
    let scaled = (value * scale).round();
    if !scaled.is_finite() || scaled < 0.0 || scaled > f64::from(u32::MAX) {
        return Err("Current exceeds the supported rating limit".to_owned());
    }
    Ok(Some(scaled as u32))
}

/// Parse a max rate string in kHz, MHz or GHz (bare number defaults to kHz).
pub(super) fn parse_rate_khz(raw: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (num_str, unit) = split_number_and_unit(trimmed);
    let value: f64 = num_str
        .parse()
        .map_err(|_| "Enter a rate such as 50 MHz or 400 kHz".to_owned())?;
    if !value.is_finite() || value < 0.0 {
        return Err("Rate must be zero or positive".to_owned());
    }
    let scale = match unit.to_ascii_lowercase().as_str() {
        "" | "khz" => 1.0,
        "mhz" => 1_000.0,
        "ghz" => 1_000_000.0,
        _ => return Err("Use kHz, MHz or GHz, such as 50 MHz".to_owned()),
    };
    let scaled = (value * scale).round();
    // Cap at 1e15 kHz (exact in f64 mantissa & well below u64::MAX).
    if !scaled.is_finite() || !(0.0..=1_000_000_000_000_000.0).contains(&scaled) {
        return Err("Rate exceeds the supported rating limit".to_owned());
    }
    Ok(Some(scaled as u64))
}

/// Parse a minimum edge time in ps or ns (bare number defaults to ps).
pub(super) fn parse_edge_ps(raw: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (num_str, unit) = split_number_and_unit(trimmed);
    let value: f64 = num_str
        .parse()
        .map_err(|_| "Enter an edge time such as 500 ps or 2.5 ns".to_owned())?;
    if !value.is_finite() || value < 0.0 {
        return Err("Edge time must be zero or positive".to_owned());
    }
    let scale = match unit.to_ascii_lowercase().as_str() {
        "" | "ps" => 1.0,
        "ns" => 1_000.0,
        _ => return Err("Use ps or ns, such as 500 ps".to_owned()),
    };
    let scaled = (value * scale).round();
    if !scaled.is_finite() || scaled < 0.0 || scaled > f64::from(u32::MAX) {
        return Err("Edge time exceeds the supported rating limit".to_owned());
    }
    Ok(Some(scaled as u32))
}

/// Parse a 1-based datasheet page number (empty clears).
pub(super) fn parse_source_page(raw: &str) -> Result<Option<u16>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let stripped = trimmed
        .strip_prefix("p.")
        .or_else(|| trimmed.strip_prefix("P."))
        .unwrap_or(trimmed)
        .trim();
    let page: u16 = stripped
        .parse()
        .map_err(|_| "Page must be a whole number from 1 to 65535".to_owned())?;
    if page == 0 {
        return Err("Page numbers start at 1".to_owned());
    }
    Ok(Some(page))
}

/// Validate a [`PinElectrical`] citation string against [`MAX_ELECTRICAL_SOURCE`].
pub(super) fn validate_electrical_source(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !printable(trimmed) {
        return Err("Citation must be printable text".to_owned());
    }
    if trimmed.len() > MAX_ELECTRICAL_SOURCE {
        return Err(format!(
            "Citation has at most {MAX_ELECTRICAL_SOURCE} bytes"
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

/// Render the drive selector (and future tri-state output-enable rows).
///
/// Structured as one helper taking `control_pins` so adding
/// `Drive::TriState { .. }` with `Output enable` (control pin selector +
/// `Active high` / `Active low` polarity) after `b1/tristate-drive-erc` merges
/// is a self-contained ~10-line drop-in here.
pub(super) fn drive_rows(
    ui: &mut Ui,
    function: &mut Function,
    control_pins: &[(TerminalId, String)],
    editable: bool,
) {
    if editable {
        let drives: Vec<_> = DRIVES.iter().map(|(d, l)| (*d, (*l).to_owned())).collect();
        if kit::choice_row(ui, "Drive", &mut function.drive, &drives)
            && function.drive != Drive::TriState
        {
            function.output_enable = None;
        }
        if function.drive == Drive::TriState {
            let mut control = function.output_enable.map(|oe| oe.control);
            let mut control_options: Vec<(Option<TerminalId>, String)> =
                vec![(None, "Internal / register".to_owned())];
            control_options.extend(
                control_pins
                    .iter()
                    .map(|(tid, name)| (Some(*tid), name.clone())),
            );
            if kit::choice_row(ui, "Output enable", &mut control, &control_options) {
                function.output_enable = control.map(|c| OutputEnable {
                    control: c,
                    polarity: function
                        .output_enable
                        .map_or(EnablePolarity::ActiveLow, |oe| oe.polarity),
                });
            }
            if let Some(mut oe) = function.output_enable {
                let polarities: Vec<_> = ENABLE_POLARITIES
                    .iter()
                    .map(|(p, l)| (*p, (*l).to_owned()))
                    .collect();
                if kit::choice_row(ui, "Enable polarity", &mut oe.polarity, &polarities) {
                    function.output_enable = Some(oe);
                }
            }
        }
    } else {
        kit::value_row(ui, "Drive", drive_label(function.drive));
        if function.drive == Drive::TriState {
            match function.output_enable {
                Some(oe) => {
                    let pin_name = control_pins
                        .iter()
                        .find(|(tid, _)| *tid == oe.control)
                        .map(|(_, name)| name.as_str())
                        .unwrap_or("Unknown pin");
                    kit::value_row(
                        ui,
                        "Output enable",
                        &format!("{pin_name} ({})", enable_polarity_label(oe.polarity)),
                    );
                }
                None => {
                    kit::value_row(ui, "Output enable", "Internal / register");
                }
            }
        }
    }
}

/// Render `Direction`, `Signal`, and `Drive` rows for `function`.
///
/// Uses `kit::choice_row` when `editable` and full-contrast `kit::value_row`
/// when read-only.
pub(super) fn direction_signal_drive_rows(
    ui: &mut Ui,
    function: &mut Function,
    control_pins: &[(TerminalId, String)],
    editable: bool,
) {
    if editable {
        let directions: Vec<_> = DIRECTIONS
            .iter()
            .map(|d| (*d, direction_label(*d)))
            .collect();
        let signals: Vec<_> = SIGNALS.iter().map(|(s, l)| (*s, (*l).to_owned())).collect();
        kit::choice_row(ui, "Direction", &mut function.direction, &directions);
        kit::choice_row(ui, "Signal", &mut function.signal, &signals);
    } else {
        kit::value_row(ui, "Direction", &direction_label(function.direction));
        kit::value_row(ui, "Signal", signal_label(function.signal));
    }
    drive_rows(ui, function, control_pins, editable);
}

/// Render a clear audit row for non-electrical terminals (`Device NC` vs `Reserved`).
pub(super) fn class_audit_row(ui: &mut Ui, terminal: &Terminal) {
    match &terminal.class {
        TerminalClass::Electrical(_) => {}
        TerminalClass::DeviceNc => {
            kit::value_row(ui, "Audit", "Device NC \u{00b7} never wired");
        }
        TerminalClass::Reserved => {
            kit::value_row(ui, "Audit", "Reserved by device \u{00b7} never wired");
        }
    }
}

/// A single validated text input row reusing `pins_tab::checked_row` so Esc
/// reverts invalid text through the single allowlisted pin-field helper.
fn validated_text_row<T: PartialEq>(
    ui: &mut Ui,
    _id_salt: &str,
    label: &str,
    current: &str,
    hint: &str,
    parse: impl Fn(&str) -> Result<T, String>,
    current_value: &T,
) -> Option<T> {
    let text = super::pins_tab::checked_row(ui, label, current, hint, |raw| parse(raw).err())?;
    parse(&text).ok().filter(|parsed| parsed != current_value)
}

/// Render and (when `editable`) edit [`PinElectrical`] ratings on `function`.
///
/// Enforces [`PinElectrical::within_bounds`] inline: invalid text or inverted
/// voltage bounds (`min > max`) stay marked in the field and are never stored.
pub(super) fn electrical_ratings_rows(ui: &mut Ui, function: &mut Function, editable: bool) {
    if !editable {
        match function.electrical.as_ref().filter(|e| !e.is_empty()) {
            None => {
                kit::value_row(ui, "Ratings", "None declared");
            }
            Some(elec) => {
                if let Some(range) = format_voltage_range(elec.voltage_min_mv, elec.voltage_max_mv)
                {
                    kit::value_row(ui, "Voltage", &range);
                }
                if let Some(ua) = elec.current_max_ua {
                    kit::value_row(ui, "Max current", &format_current_ua(ua));
                }
                if let Some(khz) = elec.max_rate_khz {
                    kit::value_row(ui, "Max rate", &format_rate_khz(khz));
                }
                if let Some(ps) = elec.min_edge_ps {
                    kit::value_row(ui, "Min edge", &format_edge_ps(ps));
                }
                if let Some(src) = elec.source.as_deref().filter(|s| !s.trim().is_empty()) {
                    kit::value_row(ui, "Citation", src);
                }
            }
        }
        return;
    }

    let mut elec = function.electrical.clone().unwrap_or_default();
    let mut changed = false;

    let min_current = elec
        .voltage_min_mv
        .map(format_voltage_mv)
        .unwrap_or_default();
    let max_for_min_check = elec.voltage_max_mv;
    if let Some(next_min) = validated_text_row(
        ui,
        "voltage-min",
        "Voltage min",
        &min_current,
        "1.8 V or -300 mV",
        |raw| {
            let parsed = parse_voltage_mv(raw)?;
            let probe = PinElectrical {
                voltage_min_mv: parsed,
                voltage_max_mv: max_for_min_check,
                ..PinElectrical::default()
            };
            if !probe.within_bounds() {
                return Err("Min voltage must be \u{2264} max voltage".to_owned());
            }
            Ok(parsed)
        },
        &elec.voltage_min_mv,
    ) {
        elec.voltage_min_mv = next_min;
        changed = true;
    }

    let max_current = elec
        .voltage_max_mv
        .map(format_voltage_mv)
        .unwrap_or_default();
    let min_for_max_check = elec.voltage_min_mv;
    if let Some(next_max) = validated_text_row(
        ui,
        "voltage-max",
        "Voltage max",
        &max_current,
        "3.6 V or 5500 mV",
        |raw| {
            let parsed = parse_voltage_mv(raw)?;
            let probe = PinElectrical {
                voltage_min_mv: min_for_max_check,
                voltage_max_mv: parsed,
                ..PinElectrical::default()
            };
            if !probe.within_bounds() {
                return Err("Max voltage must be \u{2265} min voltage".to_owned());
            }
            Ok(parsed)
        },
        &elec.voltage_max_mv,
    ) {
        elec.voltage_max_mv = next_max;
        changed = true;
    }

    let cur_current = elec
        .current_max_ua
        .map(format_current_ua)
        .unwrap_or_default();
    if let Some(next_ua) = validated_text_row(
        ui,
        "current-max",
        "Max current",
        &cur_current,
        "20 mA or 500 \u{00b5}A",
        parse_current_ua,
        &elec.current_max_ua,
    ) {
        elec.current_max_ua = next_ua;
        changed = true;
    }

    let rate_current = elec.max_rate_khz.map(format_rate_khz).unwrap_or_default();
    if let Some(next_khz) = validated_text_row(
        ui,
        "max-rate",
        "Max rate",
        &rate_current,
        "50 MHz or 400 kHz",
        parse_rate_khz,
        &elec.max_rate_khz,
    ) {
        elec.max_rate_khz = next_khz;
        changed = true;
    }

    let edge_current = elec.min_edge_ps.map(format_edge_ps).unwrap_or_default();
    if let Some(next_ps) = validated_text_row(
        ui,
        "min-edge",
        "Min edge",
        &edge_current,
        "500 ps or 2 ns",
        parse_edge_ps,
        &elec.min_edge_ps,
    ) {
        elec.min_edge_ps = next_ps;
        changed = true;
    }

    let src_current = elec.source.clone().unwrap_or_default();
    if let Some(next_src) = validated_text_row(
        ui,
        "elec-source",
        "Citation",
        &src_current,
        "Table 5, p. 18",
        validate_electrical_source,
        &elec.source,
    ) {
        elec.source = next_src;
        changed = true;
    }

    if changed && elec.within_bounds() {
        function.electrical = (!elec.is_empty()).then_some(elec);
    }
}

/// Render and (when `editable`) edit [`SourceSpan`] datasheet page/table provenance.
pub(super) fn source_span_rows(ui: &mut Ui, source: &mut Option<SourceSpan>, editable: bool) {
    if let Some(span) = source.as_ref() {
        kit::value_row(ui, "Source", &format_source_span(span));
    } else if !editable {
        kit::value_row(ui, "Source", "Not cited");
    }
    if !editable {
        return;
    }

    let mut span = source.clone().unwrap_or_default();
    let mut changed = false;

    let page_text = span.page.map(|p| p.to_string()).unwrap_or_default();
    if let Some(next_page) = validated_text_row(
        ui,
        "source-page",
        "Datasheet page",
        &page_text,
        "e.g. 14",
        parse_source_page,
        &span.page,
    ) {
        span.page = next_page;
        changed = true;
    }

    let table_text = span.table.clone().unwrap_or_default();
    if let Some(next_table) = validated_text_row(
        ui,
        "source-table",
        "Datasheet table",
        &table_text,
        "e.g. Table 4",
        |raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if !printable(trimmed) {
                return Err("Table label must be printable text".to_owned());
            }
            if trimmed.len() > MAX_LABEL {
                return Err(format!("Table label has at most {MAX_LABEL} bytes"));
            }
            Ok(Some(trimmed.to_owned()))
        },
        &span.table,
    ) {
        span.table = next_table;
        changed = true;
    }

    if changed {
        *source = if span.page.is_none() && span.table.is_none() {
            None
        } else {
            Some(span)
        };
    }
}
