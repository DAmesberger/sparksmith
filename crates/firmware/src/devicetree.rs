//! `devicetree`: a generic devicetree include (`.dtsi`) in the generic pin
//! configuration binding: under `&pinctrl`, one `<group>_default` state per
//! enabled peripheral (and one for the assigned plain GPIOs), each pin a
//! subnode with `pins`, `function`, its bias (`bias-pull-up`,
//! `bias-pull-down`, `bias-disable`) and initial level (`output-low`,
//! `output-high`); each peripheral node then takes its state through
//! `pinctrl-0` and is enabled. Pin and function names are the library's;
//! a SoC's pin controller binding may name them differently, so the file
//! says it is a starting point. A peripheral of kind `debug` (SWD, JTAG)
//! gets no node: the SoC configures its debug port, so it is listed in a
//! comment only. Pins on their default function are left out.
use crate::text::{comment, lower_ident, preamble};
use sparksmith_core::firmware::{FirmwarePin, PinConfigReport};
use sparksmith_core::functions::{Level, Pull};
use std::fmt::Write;

/// A devicetree string literal: quotes and backslashes escaped, bytes
/// outside printable ASCII as two-digit hex escapes (`\xNN`, which reads
/// at most two digits).
fn dt_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for byte in text.bytes() {
        match byte {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            0x20..=0x7e => out.push(char::from(byte)),
            _ => {
                let _ = write!(out, "\\x{byte:02x}");
            }
        }
    }
    out.push('"');
    out
}

/// A node name from a label: lower case, `-` for `_`.
fn node_name(label: &str) -> String {
    label.replace('_', "-")
}

/// One pin's configuration subnode, indented by `indent`.
fn pin_node(out: &mut String, pin: &FirmwarePin, indent: &str) {
    let node = node_name(&lower_ident(&pin.firmware_name));
    let mut about = comment(&pin.name);
    if let Some(role) = &pin.role {
        let _ = write!(about, " as {}", comment(role));
    }
    if let Some(mux) = &pin.mux {
        let _ = write!(about, ", mux {}", comment(mux));
    }
    let _ = writeln!(out, "{indent}/* {about} */");
    let _ = writeln!(out, "{indent}{node} {{");
    let _ = writeln!(out, "{indent}    pins = {};", dt_string(&pin.name));
    let _ = writeln!(out, "{indent}    function = {};", dt_string(&pin.function));
    match pin.pull {
        Some(Pull::Up) => {
            let _ = writeln!(out, "{indent}    bias-pull-up;");
        }
        Some(Pull::Down) => {
            let _ = writeln!(out, "{indent}    bias-pull-down;");
        }
        Some(Pull::None) => {
            let _ = writeln!(out, "{indent}    bias-disable;");
        }
        None => {}
    }
    match pin.initial {
        Some(Level::Low) => {
            let _ = writeln!(out, "{indent}    output-low;");
        }
        Some(Level::High) => {
            let _ = writeln!(out, "{indent}    output-high;");
        }
        None => {}
    }
    let _ = writeln!(out, "{indent}}};");
}

pub fn emit(report: &PinConfigReport) -> String {
    let mut out = String::from("/*\n");
    for line in preamble(report) {
        let _ = writeln!(out, " * {line}");
    }
    out.push_str(
        " * Generic pin configuration binding (pins, function, bias-*, output-*).\n \
         * Starting point; check pin and function names against your SoC's pin\n \
         * controller binding.\n */\n",
    );
    // (label, pins) of each state, in report order.
    let mut states: Vec<(String, Vec<&FirmwarePin>)> = Vec::new();
    let mut enabled: Vec<(String, String)> = Vec::new();
    for peripheral in &report.peripherals {
        if peripheral
            .kind
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case("debug"))
        {
            let _ = writeln!(
                out,
                "\n/* {} (debug): {}. The SoC configures its debug port; no node emitted. */",
                comment(&peripheral.label),
                comment(&peripheral.roles.join(", "))
            );
            continue;
        }
        let pins: Vec<&FirmwarePin> = report
            .pins
            .iter()
            .filter(|p| p.assigned && p.peripheral.as_deref() == Some(peripheral.label.as_str()))
            .collect();
        let label = lower_ident(&peripheral.label);
        let about = format!(
            "{}{}: {}",
            comment(&peripheral.label),
            peripheral
                .kind
                .as_deref()
                .map_or_else(String::new, |k| format!(" ({})", comment(k))),
            comment(&peripheral.roles.join(", "))
        );
        enabled.push((label.clone(), about));
        states.push((label, pins));
    }
    let plain: Vec<&FirmwarePin> = report
        .pins
        .iter()
        .filter(|p| p.assigned && p.peripheral.is_none())
        .collect();
    if !plain.is_empty() {
        // Prefixed so a peripheral label (UART0, GPIO) does not take it.
        states.push(("sparksmith_gpios".to_owned(), plain));
    }
    if states.iter().any(|(_, pins)| !pins.is_empty()) {
        out.push_str("\n&pinctrl {\n");
        for (label, pins) in states.iter().filter(|(_, pins)| !pins.is_empty()) {
            let _ = writeln!(out, "    {label}_default: {}-default {{", node_name(label));
            for pin in pins {
                pin_node(&mut out, pin, "        ");
            }
            out.push_str("    };\n");
        }
        out.push_str("};\n");
    }
    for (label, about) in &enabled {
        let has_state = states
            .iter()
            .any(|(l, pins)| l == label && !pins.is_empty());
        let _ = writeln!(out, "\n/* {about} */\n&{label} {{");
        if has_state {
            let _ = writeln!(
                out,
                "    pinctrl-names = \"default\";\n    pinctrl-0 = <&{label}_default>;"
            );
        }
        out.push_str("    status = \"okay\";\n};\n");
    }
    out
}
