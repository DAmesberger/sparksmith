//! The neutral board model the rasteriser reads, and the electrical meaning
//! (pin classes, net roles, differential pairs, rules) derived from it.
//!
//! Boards with more than four copper layers are not representable (the
//! model's four layer slots); the adapter refuses them.

pub mod model;
pub mod semantics;
pub mod summary;

pub use model::Board;
