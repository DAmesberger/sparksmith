//! Re-export of the single-source-of-truth function-aware pin-swap engine
//! (`crate::layout::pin_swap`).
pub use crate::layout::pin_swap::{
    PinSwapCandidate, PinSwapOutcome, PinSwapPair, PinSwapRequest, PinSwapScope, PinSwapSummary,
    apply_pin_swap, build_swap_summary, compatible_swap_targets, measure_instance_airwire_metrics,
    optimize_board_pin_swaps,
};
