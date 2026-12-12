//! The routing prior's rasteriser: one [`Board`] + a [`Spec`] + a seed → one
//! sample of the model's input contract (version [`CONTRACT_VERSION`]; version
//! 1 with `Spec::contract = 1`), bit for bit as the checkpoint was trained on.
//! Sparksmith only renders in inference mode (`Spec::inference`).
//!
//! Deterministic: the only randomness is a [`rng::Rng`] seeded from the
//! caller's seed, drawn in a fixed order.

pub mod classify;
pub mod draw;
pub mod prepared;
pub mod rng;
pub mod sample;

pub use crate::board::Board;
pub use prepared::Prepared;
pub use sample::{Meta, RenderError, Sample, Spec, TileCenter, ZoneMode, render};

/// Contract version rendered by default (37 input / 7 context / 33 cond).
/// Version 1 (16 / 7 / 12) is rendered with `Spec::contract = 1`.
pub const CONTRACT_VERSION: u32 = 2;
/// Contract versions [`render`] implements.
pub const CONTRACT_VERSIONS: [u32; 2] = [1, 2];
/// Copper layer slots.
pub const MAX_LAYERS: usize = 4;

/// Contract 1 `input` channel names, in order.
pub const INPUT_CHANNELS_V1: [&str; 16] = [
    "obstacle_0",
    "obstacle_1",
    "obstacle_2",
    "obstacle_3",
    "target_pads_0",
    "target_pads_1",
    "target_pads_2",
    "target_pads_3",
    "keepout_0",
    "keepout_1",
    "keepout_2",
    "keepout_3",
    "board",
    "ratsnest",
    "courtyard",
    "drill",
];

/// Contract 2 `input` channel names, in order.
pub const INPUT_CHANNELS: [&str; 37] = [
    "obstacle_ground_0",
    "obstacle_ground_1",
    "obstacle_ground_2",
    "obstacle_ground_3",
    "obstacle_supply_0",
    "obstacle_supply_1",
    "obstacle_supply_2",
    "obstacle_supply_3",
    "obstacle_signal_0",
    "obstacle_signal_1",
    "obstacle_signal_2",
    "obstacle_signal_3",
    "target_pads_0",
    "target_pads_1",
    "target_pads_2",
    "target_pads_3",
    "keepout_0",
    "keepout_1",
    "keepout_2",
    "keepout_3",
    "board",
    "ratsnest",
    "courtyard",
    "drill",
    "plane_0",
    "plane_1",
    "plane_2",
    "plane_3",
    "partner_pads",
    "partner_copper_0",
    "partner_copper_1",
    "partner_copper_2",
    "partner_copper_3",
    "pins_power",
    "pins_drive",
    "pins_input",
    "pins_passive_unknown",
];

/// `context` channel names, in order (the same in contracts 1 and 2).
pub const CONTEXT_CHANNELS: [&str; 7] = [
    "board",
    "copper_0",
    "copper_1",
    "copper_2",
    "copper_3",
    "target_pads",
    "tile_window",
];

/// Contract 1 `cond` feature names, in order.
pub const COND_FEATURES_V1: [&str; 12] = [
    "layer_present_0",
    "layer_present_1",
    "layer_present_2",
    "layer_present_3",
    "class_power",
    "class_highspeed",
    "class_analog",
    "class_default",
    "track_width_mm",
    "clearance_mm",
    "pitch_mm",
    "log_target_pads",
];

/// Contract 2 `cond` feature names, in order.
pub const COND_FEATURES: [&str; 33] = [
    "layer_present_0",
    "layer_present_1",
    "layer_present_2",
    "layer_present_3",
    "class_power",
    "class_highspeed",
    "class_analog",
    "class_default",
    "track_width_mm",
    "clearance_mm",
    "pitch_mm",
    "log_target_pads",
    "role_ground",
    "role_supply",
    "role_clock",
    "role_diff_pair",
    "role_fast_bus",
    "role_slow_bus",
    "role_analog",
    "role_control",
    "role_other",
    "role_unknown",
    "pin_frac_power_in",
    "pin_frac_power_out",
    "pin_frac_ground",
    "pin_frac_output",
    "pin_frac_input",
    "pin_frac_bidirectional",
    "pin_frac_passive",
    "pin_frac_unknown",
    "has_partner",
    "pin_info_known",
    "rules_known",
];

/// `input` channel names of a contract version.
pub fn input_channels(contract: u32) -> Option<&'static [&'static str]> {
    match contract {
        1 => Some(&INPUT_CHANNELS_V1),
        2 => Some(&INPUT_CHANNELS),
        _ => None,
    }
}

/// `context` channel names of a contract version.
pub fn context_channels(contract: u32) -> Option<&'static [&'static str]> {
    CONTRACT_VERSIONS
        .contains(&contract)
        .then_some(&CONTEXT_CHANNELS[..])
}

/// `cond` feature names of a contract version.
pub fn cond_features(contract: u32) -> Option<&'static [&'static str]> {
    match contract {
        1 => Some(&COND_FEATURES_V1),
        2 => Some(&COND_FEATURES),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
