//! Supply-chain intelligence, integer-micro cost rollups, and verified
//! alternate part fit reports.
//!
//! All types here are pure, deterministic, and offline-first (no network, no
//! filesystem, no floating-point money math). Volatile supply quotes live only
//! in memory and in external user caches — they are never persisted into
//! `.sparksmith` project files (invariant D9) and never mutate
//! `PartDefinition`.
pub mod supply;
