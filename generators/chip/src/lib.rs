//! The chip generator: two-terminal chip parts (resistors, capacitors,
//! inductors, ferrite beads and LEDs) as a symbol, package, footprint and
//! 3D model.
//!
//! Estimated lands are the manufacturer's recommended reflow pattern for
//! the body's size code, 01005 to 2512 (the middle of each range in
//! Panasonic's chip resistor land pattern table; `SIZE_LANDS`). A body of
//! no listed size gets the host's estimate: from 1608 up a land of
//! termination + 0.6 mm by width + 0.2 mm centred on each termination,
//! below it a land reaching a quarter of the body length past the end, as
//! wide as the body. The heel is trimmed so the two lands stay the
//! project's least chip land gap apart. A preset may give the part's own
//! recommended lands instead (`lands: explicit`).
//!
//! The presets are the chip starter table, in nm, with its citations.
#![cfg_attr(target_arch = "wasm32", no_std)]

include!("family.rs");
use sparksmith_generator_sdk::{Generator, export_generator};
pub struct Chip;
export_generator!(Chip);
impl Generator for Chip {
    fn describe() -> Description {
        description()
    }

    fn generate(request: &Request) -> Result<Generation, Vec<Problem>> {
        generate(request)
    }
}

#[cfg(test)]
mod tests;
