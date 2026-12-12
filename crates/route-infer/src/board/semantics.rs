//! Electrical meaning of pads and nets, derived from a [`Board`]: pin class
//! per pad, role per net, differential-pair partners and the design rules
//! that apply to a net (sample contract v2).
//!
//! Everything here is a heuristic over names plus the pin types the source
//! states; the tables below are the documentation. Nothing is stored in
//! `.srb`: changing a rule only needs re-rendering, not reconversion.
use std::collections::HashMap;

use crate::board::model::{Board, Nm, Pad, PinType, RulesSource};

/// Pin class of a pad (the `pins_*` channels and the cond histogram).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PinClass {
    PowerIn = 0,
    PowerOut = 1,
    Ground = 2,
    Output = 3,
    Input = 4,
    Bidirectional = 5,
    Passive = 6,
    Unknown = 7,
}

impl PinClass {
    /// Histogram order (`cond` features `pin_frac_*`).
    pub const ALL: [PinClass; 8] = [
        PinClass::PowerIn,
        PinClass::PowerOut,
        PinClass::Ground,
        PinClass::Output,
        PinClass::Input,
        PinClass::Bidirectional,
        PinClass::Passive,
        PinClass::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PinClass::PowerIn => "power_in",
            PinClass::PowerOut => "power_out",
            PinClass::Ground => "ground",
            PinClass::Output => "output",
            PinClass::Input => "input",
            PinClass::Bidirectional => "bidirectional",
            PinClass::Passive => "passive",
            PinClass::Unknown => "unknown",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

/// Role of a net (`cond` one-hot `role_*`, obstacle split, planes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum NetRole {
    Ground = 0,
    Supply = 1,
    Clock = 2,
    DiffPair = 3,
    FastBus = 4,
    SlowBus = 5,
    Analog = 6,
    Control = 7,
    Other = 8,
    /// Unnamed (auto-named) net on a board without pin types, or metadata dropped.
    Unknown = 9,
}

impl NetRole {
    /// One-hot order.
    pub const ALL: [NetRole; 10] = [
        NetRole::Ground,
        NetRole::Supply,
        NetRole::Clock,
        NetRole::DiffPair,
        NetRole::FastBus,
        NetRole::SlowBus,
        NetRole::Analog,
        NetRole::Control,
        NetRole::Other,
        NetRole::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            NetRole::Ground => "ground",
            NetRole::Supply => "supply",
            NetRole::Clock => "clock",
            NetRole::DiffPair => "diff_pair",
            NetRole::FastBus => "fast_bus",
            NetRole::SlowBus => "slow_bus",
            NetRole::Analog => "analog",
            NetRole::Control => "control",
            NetRole::Other => "other",
            NetRole::Unknown => "unknown",
        }
    }

    pub fn index(self) -> usize {
        self as usize
    }

    /// Ground or supply: the nets whose pours count as planes.
    pub fn is_power(self) -> bool {
        matches!(self, NetRole::Ground | NetRole::Supply)
    }
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

/// Upper-case leaf of a (hierarchical) net or pin name, without KiCad overbar
/// markup (`~{RESET}`), a leading `!`/`~`/`#`, and an Eagle `@n` pin suffix.
pub fn normalize(name: &str) -> String {
    let leaf = name.rsplit('/').next().unwrap_or(name);
    let leaf = leaf.split('@').next().unwrap_or(leaf);
    let mut out = String::with_capacity(leaf.len());
    for c in leaf.chars() {
        if !matches!(c, '~' | '{' | '}' | '!' | '#') {
            out.extend(c.to_uppercase());
        }
    }
    out
}

/// Alphanumeric tokens of a normalised name (split at every other character).
fn tokens(n: &str) -> Vec<&str> {
    n.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Token without trailing digits (`TX1` → `TX`, `I2C2` → `I2C`).
fn stem(t: &str) -> &str {
    let s = t.trim_end_matches(|c: char| c.is_ascii_digit());
    if s.is_empty() { t } else { s }
}

/// Auto-generated net name (no design intent): KiCad `Net-(…)` /
/// `unconnected-(…)`, Eagle `N$12`, old KiCad `N-000012`, reader-made `#12`, empty.
pub fn is_auto_name(name: &str) -> bool {
    let u = name.to_ascii_uppercase();
    if u.trim().is_empty() || u.contains("NET-(") || u.contains("UNCONNECTED-(") {
        return true;
    }
    let leaf = u.rsplit('/').next().unwrap_or(&u);
    let digits_after = |p: &str| {
        leaf.strip_prefix(p)
            .is_some_and(|r| !r.is_empty() && r.bytes().all(|c| c.is_ascii_digit()))
    };
    digits_after("N$") || digits_after("N-") || digits_after("#") || digits_after("NET")
}

/// Ground-like name: contains `GND`/`GROUND`, starts with `VSS`, or is `0V`/`EARTH`.
pub fn is_ground_name(name: &str) -> bool {
    let n = normalize(name);
    n.contains("GND")
        || n.contains("GROUND")
        || tokens(&n)
            .iter()
            .any(|t| t.starts_with("VSS") || *t == "0V" || *t == "EARTH")
}

/// A voltage written as a name: `3V3`, `5V`, `12V0`, `3.3V`, `1V8` (after an optional sign).
fn is_voltage(n: &str) -> bool {
    let n = n.trim_start_matches(['+', '-']);
    n.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && n.contains('V')
        && n.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'V' | '.' | '_' | 'P'))
}

/// How a rule matches a normalised name.
#[derive(Clone, Copy, Debug)]
enum Match {
    /// A token (or its stem without trailing digits) equals one of the words.
    Token(&'static [&'static str]),
    /// A token starts with one of the words.
    Prefix(&'static [&'static str]),
    /// The normalised name contains one of the words.
    Contains(&'static [&'static str]),
    /// The normalised name ends with one of the words.
    Suffix(&'static [&'static str]),
    /// The name is one of the words or ends with one after a non-alphanumeric
    /// character (`USB_D+`, not `LED+`).
    EndToken(&'static [&'static str]),
    /// The name starts with `+`, is a voltage (`3V3`), or `V<digit>…`.
    Voltage,
    /// A word from `.0` and a word from `.1` (both token matches).
    Both(&'static [&'static str], &'static [&'static str]),
}

/// Net-role rules by name, first match wins (diff pairs are found by partner
/// name, see [`partner_candidates`], and slot in after `Clock`; pin types are
/// consulted only when no name rule matches, see [`Semantics`]).
///
/// | # | role | matches (normalised upper-case leaf name, tokens split at non-alphanumerics) |
/// |---|---|---|
/// | 1 | ground | contains GND / GROUND; token VSS*; 0V; EARTH |
/// | 2 | analog | token VREF* / AREF* (references are analog, not supply) |
/// | 3 | analog / control | a power word and a measurement word (VBAT_SENSE) → analog; a power or bus word and an enable/status/button word (VBUS_EN, 3V3_PG, USB1_OC, BTN_PWR) → control |
/// | 4 | supply | leading `+`; voltage names 3V3 / 5V / 1.8V; V<digit>; VCC* VDD* VBUS VBAT VIN VSYS VMOT VPP VREG VLED VCORE VIO AVDD AVCC DVDD DVCC VAA; V+ V- BAT± PWR POWER VOUT VS BAT |
/// | 5 | slow_bus | protocol tokens that would otherwise read as clocks: SPI*, SCK, SCLK, SCL, SWCLK, SWDCLK, SWD, JTAG, TCK, I2C, SMBCLK |
/// | 6 | clock | token containing CLK / CLOCK; XTAL*, OSC*, XIN, XOUT, XI, XO, HSE, LSE, REFCLK |
/// | 7 | diff_pair | a partner net exists (`_P`/`_N`, `P`/`N`, `+`/`-`, `DP`/`DM`, CAN `H`/`L`) |
/// | 8 | fast_bus | USB*, ETH*, RMII, RGMII, MII, MDI*, HDMI, TMDS, DDR*, DQ, DQS, PCIE*, LVDS*, MIPI*, CSI, DSI, SATA, SERDES, QSPI, OSPI, SDIO, SDMMC, EMMC; DP / DM; a final token D± TX± RX± TD± RD± (`USB_D+`, not `LED+`) |
/// | 9 | slow_bus | I2C IIC TWI SDA SCL SMBUS SPI MOSI MISO CIPO COPI SDI SDO CS NCS SS NSS UART USART TX RX TXD RXD RTS CTS CAN CANH CANL LIN RS485 RS232 1WIRE ONEWIRE SWD SWDIO SWO JTAG TMS TDI TDO MDIO MDC I2S |
/// | 10 | analog | AIN ADC DAC AN<n> AOUT AUDIO MIC SPK LINE HP SENSE ISENSE VSENSE ISNS NTC THERM TEMP OPAMP AMP ANALOG POT PIEZO; IN+ / IN- |
/// | 11 | control | RESET RST NRST MCLR EN ENABLE BOOT* IRQ INT NINT INTR ALERT WAKE* PG PGOOD PWRGD FAULT SHDN SHUTDOWN SLEEP STBY STANDBY CE OE WE PROG MODE SEL READY RDY BUSY DRDY LATCH STROBE TRIG PWM BTN BUTTON KEY |
/// | 12 | — | pins: any ground pin and no more power pins than ground pins → ground; a power_out pin, or power_in pins without output/input/bidirectional pins → supply |
/// | 13 | other / unknown | named nets → other; auto-named nets → other if the board has pin types, else unknown |
const RULES: &[(NetRole, Match)] = &[
    (NetRole::Ground, Match::Contains(&["GND", "GROUND"])),
    (NetRole::Ground, Match::Prefix(&["VSS"])),
    (NetRole::Ground, Match::Token(&["0V", "EARTH"])),
    (NetRole::Analog, Match::Prefix(&["VREF", "AREF"])),
    (
        NetRole::Analog,
        Match::Both(
            &[
                "VBUS", "VCC", "VDD", "VIN", "VBAT", "BAT", "PWR", "VSYS", "VOUT", "VMOT",
            ],
            &["SENSE", "SNS", "ADC", "MEAS", "DIV", "MON"],
        ),
    ),
    (
        NetRole::Control,
        Match::Both(
            &[
                "VBUS", "VCC", "VDD", "VIN", "VBAT", "PWR", "POWER", "VSYS", "VOUT", "VMOT", "3V3",
                "5V", "12V", "1V8", "USB", "ETH", "HDMI",
            ],
            &[
                "EN", "ENABLE", "PG", "PGOOD", "PWRGD", "OK", "GOOD", "FAULT", "SHDN", "ON", "OFF",
                "CTRL", "STAT", "DET", "SW", "OC", "BTN", "BUTTON", "KEY", "LED",
            ],
        ),
    ),
    (NetRole::Supply, Match::Voltage),
    (
        NetRole::Supply,
        Match::Prefix(&[
            "VCC", "VDD", "VBUS", "VBAT", "VIN", "VSYS", "VMOT", "VPP", "VREG", "VLED", "VCORE",
            "VIO", "AVDD", "AVCC", "DVDD", "DVCC", "VAA", "VSUPPLY",
        ]),
    ),
    (
        NetRole::Supply,
        Match::Token(&[
            "PWR", "POWER", "VOUT", "VS", "VM", "VPWR", "VAUX", "VLOGIC", "BAT", "BATT", "VBATT",
        ]),
    ),
    (
        NetRole::Supply,
        Match::Suffix(&["V+", "V-", "BAT+", "BAT-"]),
    ),
    (NetRole::SlowBus, Match::Prefix(&["SPI"])),
    (
        NetRole::SlowBus,
        Match::Token(&[
            "SCK", "SCLK", "SCL", "SWCLK", "SWDCLK", "SWD", "JTAG", "TCK", "I2C", "SMBCLK",
        ]),
    ),
    (NetRole::Clock, Match::Contains(&["CLK", "CLOCK"])),
    (NetRole::Clock, Match::Prefix(&["XTAL", "OSC"])),
    (
        NetRole::Clock,
        Match::Token(&["XIN", "XOUT", "XI", "XO", "HSE", "LSE"]),
    ),
    (
        NetRole::FastBus,
        Match::Prefix(&[
            "USB", "ETH", "RMII", "RGMII", "MDI", "HDMI", "TMDS", "DDR", "PCIE", "LVDS", "MIPI",
            "SATA", "SERDES", "QSPI", "OSPI", "SDIO", "SDMMC", "EMMC",
        ]),
    ),
    (
        NetRole::FastBus,
        Match::Token(&["MII", "DQ", "DQS", "CSI", "DSI", "DP", "DM"]),
    ),
    (
        NetRole::FastBus,
        Match::EndToken(&[
            "D+", "D-", "TX+", "TX-", "RX+", "RX-", "TD+", "TD-", "RD+", "RD-", "USBD+", "USBD-",
        ]),
    ),
    (
        NetRole::SlowBus,
        Match::Token(&[
            "I2C", "IIC", "TWI", "SDA", "SMBUS", "SMBDAT", "MOSI", "MISO", "CIPO", "COPI", "SDI",
            "SDO", "CS", "NCS", "SS", "NSS", "UART", "USART", "TX", "RX", "TXD", "RXD", "RTS",
            "CTS", "CAN", "CANH", "CANL", "LIN", "RS485", "RS232", "1WIRE", "ONEWIRE", "SWD",
            "SWDIO", "SWO", "JTAG", "TMS", "TDI", "TDO", "MDIO", "MDC", "I2S",
        ]),
    ),
    (
        NetRole::Analog,
        Match::Token(&[
            "AIN", "ADC", "DAC", "AN", "AOUT", "AUDIO", "MIC", "SPK", "SPEAKER", "LINE", "HP",
            "HPL", "HPR", "SENSE", "ISENSE", "VSENSE", "ISNS", "NTC", "THERM", "TEMP", "OPAMP",
            "AMP", "ANALOG", "POT", "PIEZO",
        ]),
    ),
    (NetRole::Analog, Match::EndToken(&["IN+", "IN-"])),
    (
        NetRole::Control,
        Match::Token(&[
            "RESET", "RST", "NRST", "NRESET", "MCLR", "EN", "ENABLE", "NEN", "BOOT", "BOOTSEL",
            "IRQ", "INT", "NINT", "INTR", "ALERT", "WAKE", "WAKEUP", "PG", "PGOOD", "PWRGD",
            "FAULT", "NFAULT", "SHDN", "NSHDN", "SHUTDOWN", "SLEEP", "NSLEEP", "STBY", "STANDBY",
            "CE", "OE", "NOE", "WE", "PROG", "MODE", "SEL", "READY", "RDY", "BUSY", "DRDY",
            "LATCH", "STROBE", "TRIG", "TRIGGER", "PWM", "BTN", "BUTTON", "KEY",
        ]),
    ),
];

fn matches(m: Match, n: &str, toks: &[&str]) -> bool {
    let tok_eq = |words: &[&str]| {
        toks.iter()
            .any(|t| words.contains(t) || words.contains(&stem(t)))
    };
    match m {
        Match::Token(w) => tok_eq(w),
        Match::Prefix(w) => toks.iter().any(|t| w.iter().any(|p| t.starts_with(p))),
        Match::Contains(w) => w.iter().any(|x| n.contains(x)),
        Match::Suffix(w) => w.iter().any(|x| n.ends_with(x) && n.len() >= x.len()),
        Match::EndToken(w) => w.iter().any(|x| {
            n.strip_suffix(x).is_some_and(|rest| {
                rest.is_empty() || rest.ends_with(|c: char| !c.is_ascii_alphanumeric())
            })
        }),
        Match::Voltage => {
            n.starts_with('+')
                || is_voltage(n)
                || toks.iter().any(|t| {
                    is_voltage(t)
                        || (t.len() >= 2
                            && t.starts_with('V')
                            && t.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
                })
        }
        Match::Both(a, b) => tok_eq(a) && tok_eq(b) && toks.len() >= 2,
    }
}

/// Role from the name alone (rules 1–6 and 8–11); `None` = no rule matched.
/// Auto-generated names never match.
pub fn role_from_name(name: &str) -> Option<NetRole> {
    rule_of(name).map(|(_, r)| r)
}

/// Index into [`RULES`] of the first matching rule, and its role.
fn rule_of(name: &str) -> Option<(usize, NetRole)> {
    if is_auto_name(name) {
        return None;
    }
    let n = normalize(name);
    let toks = tokens(&n);
    RULES
        .iter()
        .position(|(_, m)| matches(*m, &n, &toks))
        .and_then(|i| RULES.get(i).map(|(r, _)| (i, *r)))
}

/// Rules before this index (ground … clock) outrank a diff-pair partner.
fn pair_rank() -> usize {
    RULES
        .iter()
        .position(|(r, _)| *r == NetRole::FastBus)
        .unwrap_or(RULES.len())
}

/// Possible differential-pair partner names (upper case) of a net name:
/// swap a trailing `+`/`-`, `P`/`N` (also `_P`/`_N`), `DP`/`DM`, and `H`/`L`
/// when the name mentions CAN; also before trailing digits (`TXP0` ↔ `TXN0`).
pub fn partner_candidates(name: &str) -> Vec<String> {
    let u = name.to_uppercase();
    let mut out: Vec<String> = Vec::new();
    let body_len = u.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let splits = [(u.as_str(), ""), (&u[..body_len], &u[body_len..])];
    for (body, digits) in splits {
        if body.len() < 2 {
            continue;
        }
        let mut push = |s: String| {
            if s != u && !out.contains(&s) {
                out.push(s);
            }
        };
        let swap_last =
            |from: char, to: char| body.strip_suffix(from).map(|b| format!("{b}{to}{digits}"));
        for (a, b) in [('+', '-'), ('-', '+'), ('P', 'N'), ('N', 'P')] {
            if let Some(s) = swap_last(a, b) {
                push(s);
            }
        }
        if let Some(b) = body.strip_suffix("DP") {
            push(format!("{b}DM{digits}"));
        }
        if let Some(b) = body.strip_suffix("DM") {
            push(format!("{b}DP{digits}"));
        }
        if u.contains("CAN") {
            for (a, b) in [('H', 'L'), ('L', 'H')] {
                if let Some(s) = swap_last(a, b) {
                    push(s);
                }
            }
        }
    }
    out
}

/// Pin class of a pad on a net called `net_name`.
///
/// | pin type (source) | class |
/// |---|---|
/// | power_in (`pwr`) | power_in, or ground if the pin or net name is ground-like |
/// | power_out (`sup`) | power_out, or ground likewise |
/// | output, tri_state (`hiz`), open_collector (`oc`), open_emitter | output |
/// | input (`in`) | input |
/// | bidirectional (`io`) | bidirectional |
/// | passive (`pas`) | passive |
/// | unspecified, free, no_connect (`nc`), none | unknown |
///
/// Any known type whose pin name is ground-like (GND, VSS, AGND, …) is ground.
pub fn pin_class(pad: &Pad, net_name: &str) -> PinClass {
    let base = match pad.pin_type {
        PinType::PowerIn => PinClass::PowerIn,
        PinType::PowerOut => PinClass::PowerOut,
        PinType::Output | PinType::TriState | PinType::OpenCollector | PinType::OpenEmitter => {
            PinClass::Output
        }
        PinType::Input => PinClass::Input,
        PinType::Bidirectional => PinClass::Bidirectional,
        PinType::Passive => PinClass::Passive,
        PinType::Unknown | PinType::Unspecified | PinType::Free | PinType::NoConnect => {
            PinClass::Unknown
        }
    };
    if pad.pin_type == PinType::Unknown {
        return base;
    }
    let power = matches!(base, PinClass::PowerIn | PinClass::PowerOut);
    if (!pad.pin_function.is_empty() && is_ground_name(&pad.pin_function))
        || (power && is_ground_name(net_name))
    {
        return PinClass::Ground;
    }
    base
}

/// Rule 12: role from the pin classes of a net's pads.
fn role_from_pins(counts: &[u32; 8]) -> Option<NetRole> {
    let c = |p: PinClass| counts[p.index()];
    let ground = c(PinClass::Ground);
    let power = c(PinClass::PowerIn) + c(PinClass::PowerOut);
    let signal = c(PinClass::Output) + c(PinClass::Input) + c(PinClass::Bidirectional);
    if ground > 0 && ground >= power {
        Some(NetRole::Ground)
    } else if c(PinClass::PowerOut) > 0 || (c(PinClass::PowerIn) > 0 && signal == 0) {
        Some(NetRole::Supply)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

/// Track width used when the board states no rule, nm.
pub const DEFAULT_TRACK_WIDTH: Nm = 250_000;
/// Clearance used when the board states no rule, nm.
pub const DEFAULT_CLEARANCE: Nm = 200_000;

/// The design rules for one net.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetRules {
    pub track_width: Nm,
    pub clearance: Nm,
    pub diff_pair_width: Nm,
    pub diff_pair_gap: Nm,
    /// The values come from the source's rules (not the fixed defaults).
    pub known: bool,
}

impl NetRules {
    /// The fixed defaults (no rules known).
    pub const DEFAULT: NetRules = NetRules {
        track_width: DEFAULT_TRACK_WIDTH,
        clearance: DEFAULT_CLEARANCE,
        diff_pair_width: DEFAULT_TRACK_WIDTH,
        diff_pair_gap: DEFAULT_CLEARANCE,
        known: false,
    };
}

/// Rules of `net`: its class (explicit, else the board's default class); a
/// value the class lacks comes from the default class, then the board-wide
/// default (Eagle `msWidth` / `mdWireWire`, KiCad setup clearance), then the
/// fixed defaults. Diff-pair width/gap default to the track width/clearance.
/// Boards without a rules source get [`NetRules::DEFAULT`]. Never looks at tracks.
pub fn net_rules(b: &Board, net: u32) -> NetRules {
    if b.rules_source == RulesSource::None {
        return NetRules::DEFAULT;
    }
    let class = b
        .nets
        .get(net as usize)
        .and_then(|n| n.class)
        .or(b.default_class)
        .and_then(|c| b.classes.get(usize::from(c)));
    let default = b.default_class.and_then(|c| b.classes.get(usize::from(c)));
    let pick = |f: fn(&crate::board::model::NetClass) -> Option<Nm>| {
        class.and_then(f).or_else(|| default.and_then(f))
    };
    let track_width = pick(|c| c.track_width)
        .or(b.default_track_width)
        .filter(|w| *w > 0)
        .unwrap_or(DEFAULT_TRACK_WIDTH);
    let clearance = pick(|c| c.clearance)
        .or(b.default_clearance)
        .filter(|w| *w > 0)
        .unwrap_or(DEFAULT_CLEARANCE);
    NetRules {
        track_width,
        clearance,
        diff_pair_width: pick(|c| c.diff_pair_width)
            .filter(|w| *w > 0)
            .unwrap_or(track_width),
        diff_pair_gap: pick(|c| c.diff_pair_gap)
            .filter(|w| *w > 0)
            .unwrap_or(clearance),
        known: true,
    }
}

// ---------------------------------------------------------------------------
// Per-board result
// ---------------------------------------------------------------------------

/// Marker for "no partner".
pub const NO_PARTNER: u32 = u32::MAX;

/// Pin classes, net roles and partners of one board.
#[derive(Clone, Debug, PartialEq)]
pub struct Semantics {
    /// Per pad.
    pub pad_class: Vec<PinClass>,
    /// Per net (index 0 = no net, always `Other`): from names and pin types.
    pub role: Vec<NetRole>,
    /// Per net, as if the board had no pin types (names only).
    pub role_no_pins: Vec<NetRole>,
    /// Per net: the differential-pair partner net, or [`NO_PARTNER`].
    pub partner: Vec<u32>,
    /// Some pad states its pin type.
    pub pin_info: bool,
    /// Share of copper pads on a net that state a pin type.
    pub pin_info_share: f64,
    /// Share of nets with ≥ 2 pads whose name is not auto-generated.
    pub named_net_share: f64,
    /// Number of differential pairs found.
    pub diff_pairs: u32,
    /// Copper slots with plane coverage: power layers or a ground/supply zone.
    pub plane_layers: u8,
}

impl Semantics {
    pub fn new(b: &Board) -> Self {
        let n = b.nets.len();
        let name = |i: u32| b.nets.get(i as usize).map_or("", |x| x.name.as_str());
        let pad_class: Vec<PinClass> = b.pads.iter().map(|p| pin_class(p, name(p.net))).collect();
        let mut counts = vec![[0u32; 8]; n];
        let mut pads_per_net = vec![0u32; n];
        let (mut on_net, mut known) = (0usize, 0usize);
        for (p, c) in b.pads.iter().zip(&pad_class) {
            if let Some(k) = counts.get_mut(p.net as usize) {
                k[c.index()] = k[c.index()].saturating_add(1);
            }
            if let Some(k) = pads_per_net.get_mut(p.net as usize) {
                *k = k.saturating_add(1);
            }
            if p.net != 0 && p.layers != 0 {
                on_net += 1;
                known += usize::from(p.pin_type != PinType::Unknown);
            }
        }
        let pin_info = b.pads.iter().any(|p| p.pin_type != PinType::Unknown);
        let by_rule: Vec<Option<(usize, NetRole)>> = (0..n)
            .map(|i| {
                if i == 0 {
                    None
                } else {
                    rule_of(name(i as u32))
                }
            })
            .collect();
        let by_name: Vec<Option<NetRole>> =
            by_rule.iter().map(|r| r.map(|(_, role)| role)).collect();
        let rank = pair_rank();

        // Partners: mutual candidates, both named, neither ground/supply by name.
        let mut index: HashMap<String, u32> = HashMap::with_capacity(n);
        for i in 1..n {
            index
                .entry(b.nets[i].name.to_uppercase())
                .or_insert(i as u32);
        }
        let eligible = |i: usize| {
            i != 0
                && !by_name
                    .get(i)
                    .copied()
                    .flatten()
                    .is_some_and(NetRole::is_power)
                && !is_auto_name(name(i as u32))
        };
        let mut partner = vec![NO_PARTNER; n];
        let mut diff_pairs = 0u32;
        // Explicit pairs (the project's rules) first; names fill in the rest.
        for &(p, m) in &b.diff_pairs {
            let (pu, mu) = (p as usize, m as usize);
            if pu == mu
                || pu == 0
                || mu == 0
                || pu >= n
                || mu >= n
                || partner[pu] != NO_PARTNER
                || partner[mu] != NO_PARTNER
            {
                continue;
            }
            partner[pu] = m;
            partner[mu] = p;
            diff_pairs += 1;
        }
        for i in 1..n {
            if partner[i] != NO_PARTNER || !eligible(i) {
                continue;
            }
            for cand in partner_candidates(name(i as u32)) {
                let Some(&j) = index.get(&cand) else { continue };
                let ju = j as usize;
                if ju == i || !eligible(ju) || partner[ju] != NO_PARTNER {
                    continue;
                }
                let back = partner_candidates(name(j))
                    .iter()
                    .any(|c| index.get(c) == Some(&(i as u32)));
                if back {
                    partner[i] = j;
                    partner[ju] = i as u32;
                    diff_pairs += 1;
                    break;
                }
            }
        }

        let resolve = |i: usize, use_pins: bool| -> NetRole {
            if i == 0 {
                return NetRole::Other;
            }
            let named = by_name[i];
            // Diff pairs rank right after clock (rules 1–6 win).
            let before_pair = by_rule[i].is_some_and(|(k, _)| k < rank);
            if partner[i] != NO_PARTNER && !before_pair {
                return NetRole::DiffPair;
            }
            if let Some(r) = named {
                return r;
            }
            if use_pins && let Some(r) = role_from_pins(&counts[i]) {
                return r;
            }
            if is_auto_name(name(i as u32)) && !(use_pins && pin_info) {
                NetRole::Unknown
            } else {
                NetRole::Other
            }
        };
        let role: Vec<NetRole> = (0..n).map(|i| resolve(i, true)).collect();
        let role_no_pins: Vec<NetRole> = (0..n).map(|i| resolve(i, false)).collect();

        let multi: Vec<usize> = (1..n).filter(|&i| pads_per_net[i] >= 2).collect();
        let named = multi
            .iter()
            .filter(|&&i| !is_auto_name(name(i as u32)))
            .count();
        let mut plane_layers = b.layer_power & b.layer_present;
        for z in &b.zones {
            if role.get(z.net as usize).is_some_and(|r| r.is_power()) {
                plane_layers |= 1 << (z.layer & 3);
            }
        }
        Semantics {
            pad_class,
            role,
            role_no_pins,
            partner,
            pin_info,
            pin_info_share: if on_net == 0 {
                0.0
            } else {
                known as f64 / on_net as f64
            },
            named_net_share: if multi.is_empty() {
                0.0
            } else {
                named as f64 / multi.len() as f64
            },
            diff_pairs,
            plane_layers,
        }
    }

    /// Nets (≥ 1) whose role is not `Other`/`Unknown`.
    pub fn nets_with_role(&self) -> usize {
        self.role
            .iter()
            .skip(1)
            .filter(|r| !matches!(r, NetRole::Other | NetRole::Unknown))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::model::{NO_FOOTPRINT, Net, NetClass, Pt, Shape, Zone};

    #[test]
    fn roles_by_name() {
        let r = |s: &str| role_from_name(s);
        assert_eq!(r("GND"), Some(NetRole::Ground));
        assert_eq!(r("/power/AGND"), Some(NetRole::Ground));
        assert_eq!(r("VSSA"), Some(NetRole::Ground));
        assert_eq!(r("+3V3"), Some(NetRole::Supply));
        assert_eq!(r("3.3V"), Some(NetRole::Supply));
        assert_eq!(r("VCC"), Some(NetRole::Supply));
        assert_eq!(r("VBUS"), Some(NetRole::Supply));
        assert_eq!(r("5V"), Some(NetRole::Supply));
        assert_eq!(r("VBUS_EN"), Some(NetRole::Control));
        assert_eq!(r("USB1_OC"), Some(NetRole::Control));
        assert_eq!(r("BTN_PWR"), Some(NetRole::Control));
        assert_eq!(r("VBAT_SENSE"), Some(NetRole::Analog));
        assert_eq!(r("SWD_CLK"), Some(NetRole::SlowBus));
        assert_eq!(r("LED+"), None);
        assert_eq!(r("BAT+"), Some(NetRole::Supply));
        assert_eq!(r("D+"), Some(NetRole::FastBus));
        assert_eq!(r("VREF"), Some(NetRole::Analog));
        assert_eq!(r("MCU_CLK"), Some(NetRole::Clock));
        assert_eq!(r("XTAL1"), Some(NetRole::Clock));
        assert_eq!(r("SPI_SCK"), Some(NetRole::SlowBus));
        assert_eq!(r("/I2C_SDA"), Some(NetRole::SlowBus));
        assert_eq!(r("UART1_TX"), Some(NetRole::SlowBus));
        assert_eq!(r("CAN_H"), Some(NetRole::SlowBus));
        assert_eq!(r("USB_D+"), Some(NetRole::FastBus));
        assert_eq!(r("ETH_TXD0"), Some(NetRole::FastBus));
        assert_eq!(r("AIN3"), Some(NetRole::Analog));
        assert_eq!(r("~{RESET}"), Some(NetRole::Control));
        assert_eq!(r("NRST"), Some(NetRole::Control));
        assert_eq!(r("LED1"), None);
        assert_eq!(r("Net-(U1-PA5)"), None);
        assert_eq!(r("N$12"), None);
        assert!(is_auto_name("unconnected-(U1-Pad3)"));
        assert!(!is_auto_name("NET_A"));
    }

    #[test]
    fn partners() {
        assert!(partner_candidates("USB_D+").contains(&"USB_D-".to_owned()));
        assert!(partner_candidates("/usb/DP").contains(&"/USB/DM".to_owned()));
        assert!(partner_candidates("TX_P").contains(&"TX_N".to_owned()));
        assert!(partner_candidates("LVDS_P0").contains(&"LVDS_N0".to_owned()));
        assert!(partner_candidates("CANH").contains(&"CANL".to_owned()));
        assert!(!partner_candidates("SH").contains(&"SL".to_owned()));
    }

    fn pad(net: u32, ty: PinType, function: &str) -> Pad {
        Pad {
            footprint: NO_FOOTPRINT,
            name: "1".into(),
            net,
            at: Pt::default(),
            layers: 1,
            shapes: vec![Shape::Circle {
                c: Pt::default(),
                r: 100_000,
            }],
            drill: None,
            pin_type: ty,
            pin_function: function.into(),
        }
    }

    fn board(names: &[&str]) -> Board {
        let mut b = Board::empty();
        b.layer_present = 0b1111;
        for n in names {
            b.nets.push(Net {
                name: (*n).into(),
                class: None,
            });
        }
        b
    }

    #[test]
    fn semantics_pairs_pins_and_planes() {
        let mut b = board(&[
            "USB_D+",
            "USB_D-",
            "+5V",
            "-5V",
            "Net-(U1-Pad3)",
            "Net-(U2-Pad1)",
            "Net-(U3-Pad1)",
            "SIG",
        ]);
        b.pads = vec![
            pad(5, PinType::PowerIn, "GND"),
            pad(5, PinType::Passive, ""),
            pad(6, PinType::PowerOut, "VOUT"),
            pad(6, PinType::PowerIn, "VDD"),
            pad(7, PinType::Output, "PA1"),
            pad(7, PinType::Input, "IN"),
            pad(8, PinType::Unknown, ""),
        ];
        b.zones.push(Zone {
            net: 3,
            layer: 1,
            outline: Shape::Circle {
                c: Pt::default(),
                r: 1,
            },
            fill: None,
        });
        b.zones.push(Zone {
            net: 8,
            layer: 2,
            outline: Shape::Circle {
                c: Pt::default(),
                r: 1,
            },
            fill: None,
        });
        b.layer_power = 0b0100;
        let s = Semantics::new(&b);
        assert_eq!(s.partner[1], 2);
        assert_eq!(s.partner[2], 1);
        assert_eq!(s.partner[3], NO_PARTNER, "+5V/-5V are supplies, not a pair");
        assert_eq!(s.diff_pairs, 1);
        assert_eq!(s.role[1], NetRole::DiffPair);
        assert_eq!(s.role[3], NetRole::Supply);
        assert_eq!(s.role[5], NetRole::Ground);
        assert_eq!(s.role[6], NetRole::Supply);
        assert_eq!(s.role[7], NetRole::Other);
        assert_eq!(s.role_no_pins[5], NetRole::Unknown);
        assert_eq!(s.pad_class[0], PinClass::Ground);
        assert_eq!(s.pad_class[2], PinClass::PowerOut);
        assert_eq!(s.pad_class[6], PinClass::Unknown);
        assert!(s.pin_info);
        assert!((s.pin_info_share - 6.0 / 7.0).abs() < 1e-9);
        assert_eq!(
            s.plane_layers, 0b0110,
            "power layer In2 + the +5V zone on In1, not SIG's zone"
        );
    }

    #[test]
    fn rules_come_from_classes_not_tracks() {
        let mut b = board(&["A", "B"]);
        assert_eq!(net_rules(&b, 1), NetRules::DEFAULT);
        b.rules_source = RulesSource::Project;
        b.classes = vec![
            NetClass {
                name: "Default".into(),
                clearance: Some(150_000),
                track_width: Some(200_000),
                diff_pair_width: None,
                diff_pair_gap: Some(100_000),
            },
            NetClass {
                name: "Power".into(),
                clearance: None,
                track_width: Some(800_000),
                ..NetClass::default()
            },
        ];
        b.default_class = Some(0);
        b.nets[2].class = Some(1);
        let a = net_rules(&b, 1);
        assert_eq!(
            (
                a.track_width,
                a.clearance,
                a.diff_pair_width,
                a.diff_pair_gap,
                a.known
            ),
            (200_000, 150_000, 200_000, 100_000, true)
        );
        let p = net_rules(&b, 2);
        assert_eq!(
            (p.track_width, p.clearance),
            (800_000, 150_000),
            "missing clearance inherits from Default"
        );
    }
}
