//! Fabrication output tests: an original Gerber/Excellon reader and
//! rasteriser, format details, and raster comparisons of the written
//! layers against the core's geometry.
//!
//! The reader (`reader`, `excellon_reader`) and rasteriser (`raster`) are
//! `sparksmith-fabcheck`'s, written from Ucamco's public Gerber Layer Format
//! Specification and the public Excellon format description, for
//! verification only. `expected`
//! rasterises the core's own geometry (pads, tracks, vias, fill regions,
//! mask openings, the board outline and drills) without the writer, so a
//! comparison checks the written files against an independent rendering.
#![allow(dead_code)]

mod compare;
mod expected;
mod identity;
mod inventory;
mod ipc2581;
mod layers;
mod mixed_panel;
mod odb_panel;
mod off_board;
mod preflight;
mod proof;
mod random;
mod readback;
mod second;
mod suggest;
mod ties;
mod units;
mod variants_archive;
mod waivers;

use super::readback::oracle;
use sparksmith_fabcheck::excellon as excellon_reader;
use sparksmith_fabcheck::gerber as reader;
use sparksmith_fabcheck::raster;

pub(crate) type Fallible<T> = std::result::Result<T, Box<dyn std::error::Error>>;
