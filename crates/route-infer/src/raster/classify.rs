//! Net-class category (power / high-speed / analog / default) from the
//! net-class name when it is informative, else from the net name.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Power,
    HighSpeed,
    Analog,
    Default,
}

fn has(s: &str, words: &[&str]) -> bool {
    words.iter().any(|w| s.contains(w))
}

fn from_class(name: &str) -> Option<Category> {
    let n = name.to_ascii_uppercase();
    if has(
        &n,
        &[
            "POWER",
            "PWR",
            "GND",
            "SUPPLY",
            "VCC",
            "VBAT",
            "HIGH_CURRENT",
            "HIGHCURRENT",
            "MOTOR",
        ],
    ) {
        Some(Category::Power)
    } else if has(
        &n,
        &[
            "USB",
            "DIFF",
            "HDMI",
            "LVDS",
            "ETH",
            "PCIE",
            "DDR",
            "MIPI",
            "CLK",
            "CLOCK",
            "RF",
            "OHM",
            "IMPED",
            "HS",
            "HIGHSPEED",
            "HIGH_SPEED",
            "FAST",
            "SERDES",
            "SATA",
            "ANT",
        ],
    ) {
        Some(Category::HighSpeed)
    } else if has(
        &n,
        &["ANALOG", "AUDIO", "SENSE", "ADC", "DAC", "MIC", "SIGNAL_A"],
    ) {
        Some(Category::Analog)
    } else {
        None
    }
}

fn from_net(name: &str) -> Category {
    // Hierarchical names: keep the last component.
    let leaf = name.rsplit('/').next().unwrap_or(name);
    let n = leaf.to_ascii_uppercase();
    let n = n
        .trim_start_matches('~')
        .trim_start_matches('{')
        .trim_end_matches('}');
    let b = n.as_bytes();
    let starts_digit_v = b.first().is_some_and(u8::is_ascii_digit)
        && n.contains('V')
        && n.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'V' | '.' | '_' | 'P'));
    let v_digit = b.len() >= 2 && b[0] == b'V' && b[1].is_ascii_digit();
    if n.starts_with('+')
        || (n.starts_with('-') && n.contains('V'))
        || starts_digit_v
        || v_digit
        || has(
            n,
            &[
                "GND", "VCC", "VDD", "VSS", "VEE", "VBAT", "VBUS", "VIN", "VSYS", "VMOT", "VOUT",
                "PWR", "POWER", "VSUPPLY", "VPP", "VREG", "VLED",
            ],
        )
        || n == "V+"
        || n == "V-"
    {
        if has(n, &["AGND", "AVDD", "AVCC", "VREF"]) {
            return Category::Analog;
        }
        return Category::Power;
    }
    let diff_suffix = ["_DP", "_DM", "D+", "D-", "TX+", "TX-", "RX+", "RX-"]
        .iter()
        .any(|s| n.ends_with(s))
        && n.len() > 2;
    if has(
        n,
        &[
            "USB", "HDMI", "LVDS", "PCIE", "ETH", "RGMII", "RMII", "MDI", "DDR", "MIPI", "SATA",
            "CLK", "XTAL", "OSC", "RF_", "ANT", "TMDS", "SERDES", "QSPI", "SDIO",
        ],
    ) || n == "DP"
        || n == "DM"
        || n == "D+"
        || n == "D-"
        || diff_suffix
    {
        return Category::HighSpeed;
    }
    if has(
        n,
        &[
            "AIN", "ADC", "DAC", "AUDIO", "MIC", "SPK", "ANALOG", "SENSE", "VREF", "AREF", "NTC",
            "THERM", "OPAMP", "LINE_IN", "LINE_OUT", "HP_", "AGND", "AVDD",
        ],
    ) {
        return Category::Analog;
    }
    Category::Default
}

/// Category of a net.
pub fn categorize(net_name: &str, class_name: Option<&str>) -> Category {
    class_name
        .and_then(from_class)
        .unwrap_or_else(|| from_net(net_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heuristics() {
        assert_eq!(categorize("GND", None), Category::Power);
        assert_eq!(categorize("/power/+3V3", None), Category::Power);
        assert_eq!(categorize("3V3", None), Category::Power);
        assert_eq!(categorize("/USB_D+", None), Category::HighSpeed);
        assert_eq!(categorize("Net-(U1-PA5)", None), Category::Default);
        assert_eq!(categorize("MIC_IN", None), Category::Analog);
        assert_eq!(categorize("SDA", Some("Default")), Category::Default);
        assert_eq!(categorize("SDA", Some("Power")), Category::Power);
        assert_eq!(categorize("X", Some("USB_90ohm")), Category::HighSpeed);
        assert_eq!(categorize("AGND", None), Category::Analog);
    }
}
