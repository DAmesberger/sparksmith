//! `esp-idf`: a C header for ESP-IDF's GPIO driver (`driver/gpio.h`):
//! `#define <NAME>_GPIO GPIO_NUM_<n>` per assigned pin with a GPIO
//! identity, its pull as a `gpio_pull_mode_t` value and its initial level,
//! and a `gpio_num_t` table. ESP32-family parts number their GPIOs in one
//! space, so `<n>` is the pin's GPIO index whatever its port. Peripheral
//! signals are routed in each driver's own configuration (the GPIO matrix
//! or IO MUX), so a peripheral pin's role and mux code are comments only.
//! Pins on their default function get no macros; a comment lists them.
use crate::text::{comment, level_name, lower_ident, preamble};
use sparksmith_core::firmware::{FirmwarePin, PinConfigReport, sanitise};
use sparksmith_core::functions::{Level, Pull};
use std::fmt::Write;

/// ESP-IDF's `gpio_pull_mode_t` value for `pull`.
fn pull_mode(pull: Pull) -> &'static str {
    match pull {
        Pull::None => "GPIO_FLOATING",
        Pull::Up => "GPIO_PULLUP_ONLY",
        Pull::Down => "GPIO_PULLDOWN_ONLY",
    }
}

pub fn emit(report: &PinConfigReport) -> String {
    let device = sanitise(&report.device.designator);
    let guard = format!("SPARKSMITH_ESP_IDF_PINS_{device}_H");
    let table = lower_ident(&report.device.designator);
    let mut out = String::from("/*\n");
    for line in preamble(report) {
        let _ = writeln!(out, " * {line}");
    }
    out.push_str(
        " * ESP-IDF: GPIO_NUM_<n> is each pin's GPIO index; route peripheral signals in\n \
         * the driver's own pin configuration (for example uart_set_pin).\n */\n",
    );
    let _ = writeln!(out, "#ifndef {guard}\n#define {guard}\n");
    out.push_str("#include \"driver/gpio.h\"\n\n");
    let assigned: Vec<&FirmwarePin> = report.pins.iter().filter(|p| p.assigned).collect();
    let defaults: Vec<&FirmwarePin> = report.pins.iter().filter(|p| !p.assigned).collect();
    if !defaults.is_empty() {
        out.push_str("/* Left on their default function, so no macros:\n");
        for pin in &defaults {
            let _ = writeln!(
                out,
                " *   {}: {}",
                comment(&pin.name),
                comment(&pin.function)
            );
        }
        out.push_str(" */\n\n");
    }
    let mut numbered: Vec<&str> = Vec::new();
    for pin in &assigned {
        let name = &pin.firmware_name;
        let mut about = format!("{}: {}", comment(&pin.name), comment(&pin.function));
        if let (Some(peripheral), Some(role)) = (&pin.peripheral, &pin.role) {
            let _ = write!(about, " ({} {})", comment(peripheral), comment(role));
        }
        if let Some(mux) = &pin.mux {
            let _ = write!(about, ", mux {}", comment(mux));
        }
        let _ = writeln!(out, "/* {about} */");
        match &pin.gpio {
            Some(gpio) => {
                let _ = writeln!(out, "#define {name}_GPIO GPIO_NUM_{}", gpio.index);
                numbered.push(name);
            }
            None => out.push_str("/* no GPIO identity, so no GPIO_NUM */\n"),
        }
        if let Some(pull) = pin.pull {
            let _ = writeln!(out, "#define {name}_PULL {}", pull_mode(pull));
        }
        if let Some(level) = pin.initial {
            let value = match level {
                Level::Low => 0,
                Level::High => 1,
            };
            let _ = writeln!(
                out,
                "#define {name}_INITIAL_LEVEL {value} /* {} */",
                level_name(level)
            );
        }
        out.push('\n');
    }
    let _ = writeln!(out, "#define {device}_GPIO_COUNT {}", numbered.len());
    if numbered.is_empty() {
        let _ = writeln!(
            out,
            "/* {} has no assigned pins with a GPIO number. */",
            comment(&report.device.designator)
        );
    } else {
        let _ = writeln!(
            out,
            "static const gpio_num_t {table}_gpios[{device}_GPIO_COUNT] = {{"
        );
        for name in &numbered {
            let _ = writeln!(out, "    {name}_GPIO,");
        }
        out.push_str("};\n");
    }
    let _ = writeln!(out, "\n#endif /* {guard} */");
    out
}
