//! The one place Sparksmith calls Solidcraft's command API.
//!
//! Solidcraft commands take an ID and JSON parameters, and most have no
//! upstream parameter contract yet. These typed builders keep every command
//! name and parameter key in one module, so a Solidcraft API change breaks one
//! function here instead of string literals across the adapter. Tests run the
//! session with strict parameter checking for the commands that have
//! contracts.
#[cfg(test)]
mod deep_sc_tests;
pub mod files;
pub mod harness;

pub use self::harness::{
    WireHarnessScCreated, WireHarnessScSpec, add_wire_harnesses_to_doc, export_wire_harness_sc,
};

use crate::material::Material;
use crate::pad_outline::{Contour, bulge_midpoint};
use crate::{Error, Result};
use serde_json::{Value, json};
use solidcraft_engine::Session;
use sparksmith_core::Layer;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Default SolidCraft v0.64.0 native container file extension (without dot).
pub const DEFAULT_EXTENSION: &str = "sc";
/// Legacy SolidCraft container file extension still accepted when reading or
/// linking older CAD files (without dot).
pub const LEGACY_EXTENSION: &str = "solidcraft";
/// Reverse-DNS component metadata key attaching Sparksmith BOM / placement
/// identity to placed 3D components inside generated `.sc` documents.
pub const COMPONENT_METADATA_KEY: &str = "io.sparksmith.component";

/// Container generator metadata stamped into `container.json` on save.
pub fn generator_metadata() -> Value {
    json!({
        "name": "Sparksmith",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// Body names per `appearance.assign` call.
pub(crate) const APPEARANCE_CHUNK: usize = 1024;
/// Minimum hole count in a laminate slab before native export automatically
/// partitions the slab onto a 12 mm tile grid to avoid single-face
/// multi-thousand-hole kernel boolean stalls.
pub const NATIVE_TILE_MIN_HOLES: usize = 2_000;
/// Tile side length (mm) for tiled native laminate export.
pub const NATIVE_TILE_MM: f64 = 12.0;

/// A Solidcraft expression: a number (millimetres where a length is expected)
/// or an expression string such as `"board_thickness"` or `"2 mm + x"`.
#[derive(Clone, Debug)]
pub struct Expr(Value);

impl From<f64> for Expr {
    fn from(value: f64) -> Self {
        Self(json!(value))
    }
}
impl From<i32> for Expr {
    fn from(value: i32) -> Self {
        Self(json!(value))
    }
}
impl From<&str> for Expr {
    fn from(value: &str) -> Self {
        Self(json!(value))
    }
}
impl From<String> for Expr {
    fn from(value: String) -> Self {
        Self(json!(value))
    }
}

/// `value` millimetres as a Solidcraft expression, such as `3.1 mm`: the one
/// formatter for lengths written into expressions. A negative zero, which
/// rounding a tiny negative offset gives, is written as `0 mm`, so equal
/// lengths always read as the same expression in the saved model.
pub fn mm(value: f64) -> String {
    format!("{} mm", value + 0.0)
}

/// Identity of a created component and its occurrence in the root assembly.
#[derive(Clone, Copy, Debug)]
pub struct Created {
    pub component: u64,
    pub occurrence: u64,
}

/// An axis-aligned box in the active component.
pub struct BoxBody<'a> {
    pub name: &'a str,
    pub corner: [Expr; 3],
    pub size: [Expr; 3],
}

/// A body extruded from closed contours drawn on the active component's XY
/// plane, moved `offset` along its normal and extruded `height` along it.
/// Nesting is even-odd: a contour inside another is its hole.
pub struct ProfileBody<'a> {
    pub name: &'a str,
    pub offset: Expr,
    pub contours: &'a [Contour],
    pub height: Expr,
}

/// An origin plane of the active component. Sketch coordinates (u, v) lie
/// at [`Plane::sketch_point`]; the plane's offset and extrusions run along
/// its normal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plane {
    /// (u, v) → (u, v, offset); normal +z.
    Xy,
    /// (u, v) → (offset, u, v); normal +x.
    Yz,
    /// (u, v) → (u, offset, −v); normal +y.
    Xz,
}

impl Plane {
    fn name(self) -> &'static str {
        match self {
            Self::Xy => "XY",
            Self::Yz => "YZ",
            Self::Xz => "XZ",
        }
    }

    /// Where sketch point (u, v) lies, `offset` along the normal.
    pub fn sketch_point(self, [u, v]: [f64; 2], offset: f64) -> [f64; 3] {
        match self {
            Self::Xy => [u, v, offset],
            Self::Yz => [offset, u, v],
            Self::Xz => [u, offset, -v],
        }
    }
}

/// A rectangular body pattern: a direction, count and spacing, and an
/// optional second direction.
pub struct Pattern {
    pub dir1: [f64; 3],
    pub count1: Expr,
    pub spacing1: Expr,
    pub second: Option<([f64; 3], Expr, Expr)>,
}

/// An opaque physical look as a native file stores it.
pub struct Look<'a> {
    pub name: &'a str,
    pub srgb8: [u8; 3],
    pub metallic: f64,
    pub roughness: f64,
    /// Dielectric IOR in [1, 3] (ignored for metals, still required).
    pub ior: f64,
}

/// A joint origin on an occurrence: a point and unit z and x axes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JointFrame {
    pub point: [f64; 3],
    pub z: [f64; 3],
    pub x: [f64; 3],
}

impl JointFrame {
    pub const ORIGIN: Self = Self {
        point: [0.0; 3],
        z: [0.0, 0.0, 1.0],
        x: [1.0, 0.0, 0.0],
    };
}

/// Where a board joint holds an occurrence.
#[derive(Clone, Debug)]
pub enum Mount {
    /// On a board face: the top face (z = `board_thickness`, the
    /// occurrence's +z up) or hanging from the bottom face (z = 0, turned
    /// over).
    Side(Layer),
    /// Upright (the occurrence's +z up, unmirrored) with its origin at the
    /// board height `z`, a length expression: inner copper and vias.
    Height(Expr),
}

impl From<Layer> for Mount {
    fn from(side: Layer) -> Self {
        Self::Side(side)
    }
}

/// A planar joint attaching an occurrence to the board: on its top or
/// bottom face, or upright at a height inside it.
pub struct BoardJoint {
    pub board: u64,
    pub occurrence: u64,
    pub x: Expr,
    pub y: Expr,
    pub angle: Expr,
    pub mount: Mount,
}

/// A closed loop of [`Native::named_sketch`] whose curves carry ids.
pub enum NamedLoop<'a> {
    /// Lines and arcs, one id per segment.
    Outline {
        outline: &'a sparksmith_core::library::Outline,
        ids: Vec<String>,
    },
    Circle {
        center: [f64; 2],
        radius: f64,
        id: String,
    },
}

/// A native Solidcraft design under construction or opened from disk.
pub struct Native {
    session: Session,
    /// Set by another thread to stop a build at its next command.
    cancel: Option<Arc<AtomicBool>>,
    /// An export's progress and cancel ([`crate::export::Watch`]): each
    /// command is counted, and none runs once it is cancelled.
    watch: Option<Arc<crate::export::Watch>>,
}

/// MEASUREMENT SWITCH (repin-smlib): when SMLib's full check runs on Sparksmith's native builds.
/// Off by default on this branch, Solidcraft's `Validation::Off`; set
/// `SPARKSMITH_NATIVE_VALIDATION` to `each_feature` or `each_step` to run the check on demand. A
/// value it does not know runs Solidcraft's default check rather than skipping it.
pub(crate) fn build_validation() -> solidcraft_engine::kernel::Validation {
    use solidcraft_engine::kernel::Validation;
    match std::env::var("SPARKSMITH_NATIVE_VALIDATION") {
        Ok(mode) => Validation::parse(&mode).unwrap_or_default(),
        Err(_) => Validation::Off,
    }
}

impl Native {
    fn with(mut session: Session) -> Self {
        crate::ensure_engine_commands();
        session.set_validation(build_validation());
        let mut native = Self {
            session,
            cancel: None,
            watch: None,
        };
        if cfg!(test) {
            native.session.param_check = solidcraft_engine::schema::ParamCheck::Strict;
        }
        native
    }

    pub fn new(name: &str) -> Result<Self> {
        let mut native = Self::with(Session::default());
        native.call("file.new", json!({"name": name}))?;
        native.session.doc_mut().container_generator = Some(generator_metadata());
        Ok(native)
    }

    /// Open a `.solidcraft` design read-only.
    pub fn open(path: &str) -> Result<Self> {
        validate_path(path)?;
        let mut native = Self::with(Session::default());
        native.call("doc.open", json!({"path": path, "read_only": true}))?;
        Ok(native)
    }

    /// Open a `.solidcraft` design read-only, with `doc.open`'s reply
    /// (`newer_file` when a newer SolidCraft saved it).
    pub fn open_reporting(path: &str) -> Result<(Self, Value)> {
        validate_path(path)?;
        let mut native = Self::with(Session::default());
        let reply = native.call("doc.open", json!({"path": path, "read_only": true}))?;
        Ok((native, reply))
    }

    /// Open a `.sc` or `.solidcraft` design directly from raw bytes in memory
    /// (WASM-compatible, zero filesystem I/O).
    pub fn open_bytes(bytes: &[u8]) -> Result<Self> {
        let doc = solidcraft_engine::io::read_design(bytes)
            .map_err(|e| Error::Invalid(format!("solidcraft.read_design: {e}")))?;
        crate::ensure_engine_commands();
        let session = Session::opened_validating(doc, None, build_validation());
        Ok(Self::with(session))
    }

    /// Stop at the next command once `cancel` is set ([`Error::Cancelled`]).
    pub fn cancel_with(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = Some(cancel);
    }

    /// Count each command on `watch` and stop at the next one once it is
    /// cancelled ([`Error::Cancelled`]).
    pub fn watch_with(&mut self, watch: Arc<crate::export::Watch>) {
        self.watch = Some(watch);
    }

    /// Say on the watch, if there is one, that the build is in `stage`;
    /// refused once it is cancelled.
    pub(crate) fn stage(&self, stage: crate::export::Stage) -> Result<()> {
        match &self.watch {
            Some(watch) => watch.enter(stage),
            None => Ok(()),
        }
    }

    /// Drop the design's undo history: a built model is never undone, and
    /// each step holds a whole design.
    pub(crate) fn forget_history(&mut self) {
        self.session.undo.clear();
        self.session.redo.clear();
    }

    /// Activate a component of the root by id.
    pub fn activate(&mut self, component: u64) -> Result<()> {
        self.call("component.activate", json!({"component": component}))?;
        Ok(())
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    /// The evaluated design with its placements applied.
    pub fn world_state(&self) -> Result<std::sync::Arc<solidcraft_engine::doc::ModelState>> {
        world_state(&self.session)
    }

    /// No-op on vanilla upstream Solidcraft (commands evaluate eagerly).
    /// Retained so callers keep a single batching boundary.
    pub fn defer_evaluation(&mut self) -> Result<()> {
        Ok(())
    }

    /// No-op on vanilla upstream Solidcraft (commands already evaluated).
    pub fn evaluate_deferred(&mut self) -> Result<()> {
        Ok(())
    }

    /// The session itself, for adding an import feature from bytes
    /// already read (`models::imported`): Solidcraft's import commands
    /// read files by path, and a packed library asset has none.
    pub(crate) fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn parameter(&mut self, name: &str, expression: impl Into<String>) -> Result<()> {
        self.call(
            "parameters.add",
            json!({"name": name, "expression": expression.into()}),
        )?;
        Ok(())
    }

    /// Add or change many parameters in one command, from a JSON list of
    /// `{name, expression}` rows (all or nothing).
    pub fn import_parameters(&mut self, rows: &str) -> Result<()> {
        self.call("parameters.import", json!({"text": rows}))?;
        Ok(())
    }

    /// A unitless parameter (a count).
    pub fn count_parameter(&mut self, name: &str, value: u32) -> Result<()> {
        self.call(
            "parameters.add",
            json!({"name": name, "expression": value.to_string(), "unit": ""}),
        )?;
        Ok(())
    }

    pub fn change_parameters(&mut self, changes: Value) -> Result<()> {
        self.call("parameters.change", json!({"changes": changes}))?;
        Ok(())
    }

    /// Create a component under the root and make it active.
    pub fn component(&mut self, name: &str, grounded: bool) -> Result<Created> {
        self.activate_root()?;
        let reply = self.call(
            "component.create",
            json!({"name": name, "grounded": grounded}),
        )?;
        Ok(Created {
            component: id(&reply, "component")?,
            occurrence: id(&reply, "occurrence")?,
        })
    }

    pub fn activate_root(&mut self) -> Result<()> {
        self.call("component.activate", json!({"component": "root"}))?;
        Ok(())
    }

    pub fn solid_box(&mut self, body: BoxBody<'_>) -> Result<()> {
        let [length, width, height] = body.size.map(|e| e.0);
        let corner: Vec<Value> = body.corner.into_iter().map(|e| e.0).collect();
        self.call(
            "solid.box",
            json!({"name": body.name, "body_name": body.name, "corner": corner,
                "length": length, "width": width, "height": height}),
        )?;
        Ok(())
    }

    /// Extrude closed contours into a new body (never joined to the
    /// component's other bodies, so touching copper stays separate bodies).
    pub fn profile_body(&mut self, body: ProfileBody<'_>) -> Result<()> {
        let sketch = self.sketch(body.name, body.offset, body.contours)?;
        self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": body.height.0, "operation": "new",
                "name": body.name, "body_name": body.name}),
        )?;
        Ok(())
    }

    /// [`Self::profile_body`] for contours that do not nest (a track's
    /// stadium): every profile is extruded whole (`profiles: "all"`), so in
    /// a batch of put-off evaluation ([`Self::defer_evaluation`]) the
    /// sketch and its extrusion are evaluated with the rest of the board
    /// at its end instead of evaluating the pending design each. A contour
    /// inside another would be filled, not a hole: use
    /// [`Self::profile_body`] for those.
    pub fn whole_profile_body(&mut self, body: ProfileBody<'_>) -> Result<()> {
        let sketch = self.sketch(body.name, body.offset, body.contours)?;
        self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": body.height.0, "operation": "new",
                "profiles": "all", "name": body.name, "body_name": body.name}),
        )?;
        Ok(())
    }

    /// [`Self::profile_body`] for many contours (a laminate slab and its
    /// thousands of drills): the contours go into the sketch in one
    /// command, so building it does not grow with the square of their
    /// number. Overlapping contours are one boundary (the sketch's own
    /// arrangement unites them); nesting is even-odd. Returns the bodies
    /// made: `body.name`, then `body.name (2)`, … when the profile is in
    /// pieces (laminate left in a fill's clearance).
    pub fn batched_body(&mut self, body: ProfileBody<'_>) -> Result<Vec<String>> {
        let reply = self.call(
            "sketch.create",
            json!({"plane": Plane::Xy.name(), "offset": body.offset.0,
                "name": format!("{} sketch", body.name)}),
        )?;
        let sketch = id(&reply, "sketch")?;
        let drawing = dxf(body.contours)?;
        self.call(
            "sketch.insert_dxf",
            json!({"text": drawing, "tolerance": DXF_JOIN_MM}),
        )?;
        self.call("sketch.finish", json!({}))?;
        let reply = self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": body.height.0, "operation": "new",
                "name": body.name, "body_name": body.name}),
        )?;
        Ok(created_bodies(&reply, body.name))
    }

    /// A sketched board's slab: [`Self::batched_body`]'s holes inside
    /// `outline`, the outline drawn in a command of its own after the
    /// holes.
    pub fn outlined_slab(
        &mut self,
        body: ProfileBody<'_>,
        outline: &Contour,
    ) -> Result<Vec<String>> {
        let reply = self.call(
            "sketch.create",
            json!({"plane": Plane::Xy.name(), "offset": body.offset.0,
                "name": format!("{} sketch", body.name)}),
        )?;
        let sketch = id(&reply, "sketch")?;
        if !body.contours.is_empty() {
            let drawing = dxf(body.contours)?;
            self.call(
                "sketch.insert_dxf",
                json!({"text": drawing, "tolerance": DXF_JOIN_MM}),
            )?;
        }
        let drawing = dxf(std::slice::from_ref(outline))?;
        self.call(
            "sketch.insert_dxf",
            json!({"text": drawing, "tolerance": DXF_JOIN_MM}),
        )?;
        self.call("sketch.finish", json!({}))?;
        let reply = self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": body.height.0, "operation": "new",
                "name": body.name, "body_name": body.name}),
        )?;
        Ok(created_bodies(&reply, body.name))
    }

    /// A board slab: [`Self::batched_body`]'s holes inside the board
    /// outline, a rectangle from the origin to the length parameters
    /// `size` (`board_width`, `board_depth`), so the saved slab follows the
    /// board size.
    pub fn board_slab(&mut self, body: ProfileBody<'_>, size: [&str; 2]) -> Result<Vec<String>> {
        let reply = self.call(
            "sketch.create",
            json!({"plane": Plane::Xy.name(), "offset": body.offset.0,
                "name": format!("{} sketch", body.name)}),
        )?;
        let sketch = id(&reply, "sketch")?;
        if !body.contours.is_empty() {
            let drawing = dxf(body.contours)?;
            self.call(
                "sketch.insert_dxf",
                json!({"text": drawing, "tolerance": DXF_JOIN_MM}),
            )?;
        }
        let [w, d] = size;
        self.call(
            "sketch.line",
            json!({"points": [[0, 0], [w, 0], [w, d], [0, d]], "closed": true}),
        )?;
        self.call("sketch.finish", json!({}))?;
        let reply = self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": body.height.0, "operation": "new",
                "name": body.name, "body_name": body.name}),
        )?;
        Ok(created_bodies(&reply, body.name))
    }

    /// A board slab partitioned onto a deterministic `tile_mm` (12 mm) spatial
    /// grid so high-via-count native exports never build a single B-rep face
    /// with thousands of holes. Interior holes stay exact contours; holes
    /// straddling a tile border notch the tile boundary cleanly via exact
    /// nanometre integer overlay (`i_overlay`).
    pub fn tiled_slab(
        &mut self,
        body: ProfileBody<'_>,
        outline: &Contour,
        tile_mm: f64,
    ) -> Result<Vec<String>> {
        use i_overlay::core::fill_rule::FillRule;
        use i_overlay::core::overlay::Overlay;
        use i_overlay::core::overlay_rule::OverlayRule;
        use i_overlay::i_float::int::point::IntPoint;
        use sparksmith_core::library::Outline as CoreOutline;

        const UNITS: f64 = 1e6;
        const MAX_UNITS: i64 = 1_000_000_000;
        const MARGIN_MM: f64 = 1e-4;

        let side_f = (tile_mm * UNITS).round();
        if !(side_f >= 1e3 && side_f <= MAX_UNITS as f64) {
            return self.outlined_slab(body, outline);
        }
        let side = side_f as i64;
        let to_grid = |p: [f64; 2]| -> Option<IntPoint<i64>> {
            let x = (p[0] * UNITS).round();
            let y = (p[1] * UNITS).round();
            (x.is_finite()
                && y.is_finite()
                && x.abs() <= MAX_UNITS as f64
                && y.abs() <= MAX_UNITS as f64)
                .then_some(IntPoint::new(x as i64, y as i64))
        };
        let from_grid = |p: IntPoint<i64>| [p.x as f64 / UNITS, p.y as f64 / UNITS];
        let to_contour = |ring: &[IntPoint<i64>]| -> Option<Contour> {
            let points: Vec<[f64; 2]> = ring.iter().map(|p| from_grid(*p)).collect();
            if points.len() < 3 {
                return None;
            }
            CoreOutline::from_polygon_mm(&points)
                .ok()
                .map(Contour::Outline)
        };
        let rect_ring = |x0: i64, y0: i64, x1: i64, y1: i64| {
            vec![
                IntPoint::new(x0, y0),
                IntPoint::new(x1, y0),
                IntPoint::new(x1, y1),
                IntPoint::new(x0, y1),
            ]
        };

        let tol = crate::pad_outline::FLATTEN_TOLERANCE_MM;
        let flat_outline = outline.flatten(tol)?;
        let Some(outline_ring) = flat_outline
            .iter()
            .map(|p| to_grid(*p))
            .collect::<Option<Vec<IntPoint<i64>>>>()
        else {
            return self.outlined_slab(body, outline);
        };
        if outline_ring.len() < 3 {
            return self.outlined_slab(body, outline);
        }
        let mut lo = outline_ring[0];
        let mut hi = outline_ring[0];
        for p in &outline_ring {
            lo.x = lo.x.min(p.x);
            lo.y = lo.y.min(p.y);
            hi.x = hi.x.max(p.x);
            hi.y = hi.y.max(p.y);
        }

        // Bin holes by their tile spans so each tile only sees its local holes.
        let mut hole_boxes: Vec<([f64; 2], [f64; 2])> = Vec::with_capacity(body.contours.len());
        let mut tile_holes: std::collections::BTreeMap<(i64, i64), Vec<usize>> =
            std::collections::BTreeMap::new();
        for (idx, hole) in body.contours.iter().enumerate() {
            let (hlo, hhi) = hole.bounds(tol)?;
            hole_boxes.push((hlo, hhi));
            let c0 = ((hlo[0] - MARGIN_MM) * UNITS).floor() as i64;
            let c1 = ((hhi[0] + MARGIN_MM) * UNITS).ceil() as i64;
            let r0 = ((hlo[1] - MARGIN_MM) * UNITS).floor() as i64;
            let r1 = ((hhi[1] + MARGIN_MM) * UNITS).ceil() as i64;
            for col in c0.div_euclid(side)..=c1.div_euclid(side) {
                for row in r0.div_euclid(side)..=r1.div_euclid(side) {
                    tile_holes.entry((col, row)).or_default().push(idx);
                }
            }
        }

        let outline_shapes = vec![vec![outline_ring]];
        let mut created = Vec::new();
        let col_start = lo.x.div_euclid(side);
        let col_end = (hi.x - 1).max(lo.x).div_euclid(side);
        let row_start = lo.y.div_euclid(side);
        let row_end = (hi.y - 1).max(lo.y).div_euclid(side);

        for col in col_start..=col_end {
            let (x0, x1) = (col * side, (col + 1) * side);
            let strip = Overlay::<i64>::from_subj_and_clip(
                &outline_shapes,
                &rect_ring(x0, lo.y - 1, x1, hi.y + 1),
            )
            .overlay(OverlayRule::Intersect, FillRule::EvenOdd);
            if strip.is_empty() {
                continue;
            }
            for row in row_start..=row_end {
                let (y0, y1) = (row * side, (row + 1) * side);
                let mut cell_shapes =
                    Overlay::<i64>::from_subj_and_clip(&strip, &rect_ring(x0, y0, x1, y1))
                        .overlay(OverlayRule::Intersect, FillRule::EvenOdd);
                if cell_shapes.is_empty() {
                    continue;
                }
                let (wx0, wy0) = (x0 as f64 / UNITS, y0 as f64 / UNITS);
                let (wx1, wy1) = (x1 as f64 / UNITS, y1 as f64 / UNITS);
                let mut interior: Vec<usize> = Vec::new();
                let mut border_clips: Vec<Vec<IntPoint<i64>>> = Vec::new();
                if let Some(indices) = tile_holes.get(&(col, row)) {
                    for &hi_idx in indices {
                        let (hlo, hhi) = hole_boxes[hi_idx];
                        if hlo[0] > wx0 + MARGIN_MM
                            && hhi[0] < wx1 - MARGIN_MM
                            && hlo[1] > wy0 + MARGIN_MM
                            && hhi[1] < wy1 - MARGIN_MM
                        {
                            interior.push(hi_idx);
                        } else {
                            let flat = body.contours[hi_idx].flatten(tol / 10.0)?;
                            if let Some(ring) = flat
                                .iter()
                                .map(|p| to_grid(*p))
                                .collect::<Option<Vec<IntPoint<i64>>>>()
                                && ring.len() >= 3
                            {
                                border_clips.push(ring);
                            }
                        }
                    }
                }
                if !border_clips.is_empty() {
                    cell_shapes = Overlay::<i64>::from_subj_and_clip(&cell_shapes, &border_clips)
                        .overlay(OverlayRule::Difference, FillRule::NonZero);
                }
                for (piece_idx, shape) in cell_shapes.into_iter().enumerate() {
                    let Some(outer_ring) = shape.first() else {
                        continue;
                    };
                    let mut slo = [f64::INFINITY; 2];
                    let mut shi = [f64::NEG_INFINITY; 2];
                    for p in outer_ring {
                        let pt = from_grid(*p);
                        slo[0] = slo[0].min(pt[0]);
                        slo[1] = slo[1].min(pt[1]);
                        shi[0] = shi[0].max(pt[0]);
                        shi[1] = shi[1].max(pt[1]);
                    }
                    let mut contours: Vec<Contour> =
                        shape.iter().filter_map(|r| to_contour(r)).collect();
                    if contours.is_empty() {
                        continue;
                    }
                    for &hi_idx in &interior {
                        let (hlo, hhi) = hole_boxes[hi_idx];
                        if hlo[0] >= slo[0] - MARGIN_MM
                            && hhi[0] <= shi[0] + MARGIN_MM
                            && hlo[1] >= slo[1] - MARGIN_MM
                            && hhi[1] <= shi[1] + MARGIN_MM
                        {
                            contours.push(body.contours[hi_idx].clone());
                        }
                    }
                    let tile_name = if piece_idx == 0 {
                        format!("{}_tile_{col}_{row}", body.name)
                    } else {
                        format!("{}_tile_{col}_{row}_{piece_idx}", body.name)
                    };
                    let made = self.batched_body(ProfileBody {
                        name: &tile_name,
                        offset: body.offset.clone(),
                        contours: &contours,
                        height: body.height.clone(),
                    })?;
                    created.extend(made);
                }
            }
        }
        Ok(created)
    }

    /// Extrude closed contours drawn on an origin `plane` of the active
    /// component into a new body named `body.name`. [`Plane::sketch_point`]
    /// says where a sketch point lies.
    pub fn plane_body(&mut self, plane: Plane, body: ProfileBody<'_>) -> Result<()> {
        let sketch = self.sketch_on(body.name, plane, body.offset, body.contours)?;
        self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": body.height.0, "operation": "new",
                "name": body.name, "body_name": body.name}),
        )?;
        Ok(())
    }

    /// Copies of `bodies` in a rectangular pattern (counts include the
    /// originals); returns the originals, then the copies it made.
    pub fn pattern_bodies(
        &mut self,
        name: &str,
        bodies: &[&str],
        pattern: Pattern,
    ) -> Result<Vec<String>> {
        let mut params = json!({"bodies": bodies, "name": name,
            "dir1": pattern.dir1, "count1": pattern.count1.0, "spacing1": pattern.spacing1.0});
        if let (Some((dir, count, spacing)), Some(map)) = (pattern.second, params.as_object_mut()) {
            map.insert("dir2".into(), json!(dir));
            map.insert("count2".into(), count.0);
            map.insert("spacing2".into(), spacing.0);
        }
        let reply = self.call("solid.pattern.rectangular", params)?;
        let created = reply
            .get("created_bodies")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::Verification(format!("pattern {name} named no bodies")))?;
        Ok(bodies
            .iter()
            .map(|b| (*b).to_owned())
            .chain(created.iter().filter_map(|n| n.as_str().map(str::to_owned)))
            .collect())
    }

    /// Cut `tools` out of `target`, keeping the tools: a moulded body
    /// around the leads it holds, the two disjoint.
    pub fn cut_keeping(&mut self, name: &str, target: &str, tools: &[&str]) -> Result<()> {
        self.call(
            "solid.combine",
            json!({"target": target, "tools": tools, "operation": "cut", "keep_tools": true,
                "name": name}),
        )?;
        Ok(())
    }

    /// Cut a cylinder standing on `base` along +z out of `targets`.
    pub fn cylinder_cut(
        &mut self,
        name: &str,
        base: [Expr; 3],
        radius: Expr,
        height: Expr,
        targets: &[&str],
    ) -> Result<()> {
        let base: Vec<Value> = base.into_iter().map(|e| e.0).collect();
        self.call(
            "solid.cylinder",
            json!({"name": name, "base": base, "radius": radius.0, "height": height.0,
                "axis": "Z", "operation": "cut", "targets": targets}),
        )?;
        Ok(())
    }

    /// Round the edges of `body` passing through `edges` (one point on
    /// each, in the active component's frame) to `radius`. The edges are
    /// kept by the engine's naming history, so the round follows the
    /// body's driving parameters.
    pub fn fillet(
        &mut self,
        name: &str,
        body: &str,
        edges: &[[f64; 3]],
        radius: Expr,
    ) -> Result<()> {
        self.call(
            "solid.fillet",
            json!({"name": name, "body": body, "edges": edges, "radius": radius.0}),
        )?;
        Ok(())
    }

    /// The component named `name` and its first occurrence.
    pub fn find_component(&self, name: &str) -> Option<Created> {
        let doc = &self.session.doc;
        let component = doc.components.iter().find(|c| c.name == name)?.id;
        let occurrence = doc.occurrence_of(component)?.id;
        Some(Created {
            component,
            occurrence,
        })
    }

    /// Place `component` once more under the root, where its first
    /// occurrence is now; returns the new occurrence. Every occurrence
    /// shares the one definition.
    pub fn copy_occurrence(&mut self, component: u64) -> Result<u64> {
        self.activate_root()?;
        let reply = self.call("occurrence.copy", json!({"component": component}))?;
        id(&reply, "occurrence")
    }

    /// Place `component` once more under the root, moved `by` (world
    /// axes) from where its first occurrence is now, in one command;
    /// returns the new occurrence.
    pub fn copy_occurrence_by(&mut self, component: u64, by: [f64; 3]) -> Result<u64> {
        self.activate_root()?;
        let reply = self.call(
            "occurrence.copy",
            json!({"component": component, "translate": by}),
        )?;
        id(&reply, "occurrence")
    }

    /// Place `component` once per offset (world axes) from where its first
    /// occurrence is now; returns the new occurrences in the offsets' order.
    pub fn copy_occurrences(&mut self, component: u64, offsets: &[[f64; 3]]) -> Result<Vec<u64>> {
        if offsets.is_empty() {
            return Ok(Vec::new());
        }
        self.activate_root()?;
        let mut out = Vec::with_capacity(offsets.len());
        for &offset in offsets {
            let reply = self.call(
                "occurrence.copy",
                json!({"component": component, "translate": offset}),
            )?;
            out.push(id(&reply, "occurrence")?);
        }
        Ok(out)
    }

    /// Move an occurrence rigidly by a row-major 3×4 matrix (rotation then
    /// translation) and capture the position.
    pub fn move_occurrence(&mut self, occurrence: u64, matrix: [[f64; 4]; 3]) -> Result<()> {
        self.call(
            "occurrence.move",
            json!({"occurrence": occurrence, "matrix": matrix, "capture": true}),
        )?;
        Ok(())
    }

    /// Cut closed contours on the active component's XY plane (moved
    /// `offset` along its normal) `depth` along the normal out of `targets`.
    pub fn profile_cut(
        &mut self,
        name: &str,
        offset: Expr,
        contours: &[Contour],
        depth: Expr,
        targets: &[&str],
    ) -> Result<()> {
        let sketch = self.sketch(name, offset, contours)?;
        self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": depth.0, "operation": "cut",
                "name": name, "targets": targets}),
        )?;
        Ok(())
    }

    /// A finished sketch of closed contours; returns its feature id.
    fn sketch(&mut self, name: &str, offset: Expr, contours: &[Contour]) -> Result<u64> {
        self.sketch_on(name, Plane::Xy, offset, contours)
    }

    /// A finished sketch of closed contours on one of the active
    /// component's origin planes, moved `offset` along its normal.
    fn sketch_on(
        &mut self,
        name: &str,
        plane: Plane,
        offset: Expr,
        contours: &[Contour],
    ) -> Result<u64> {
        let reply = self.call(
            "sketch.create",
            json!({"plane": plane.name(), "offset": offset.0, "name": format!("{name} sketch")}),
        )?;
        let sketch = id(&reply, "sketch")?;
        for contour in contours {
            self.contour(contour)?;
        }
        self.call("sketch.finish", json!({}))?;
        Ok(sketch)
    }

    /// Draw one closed contour in the active sketch: a circle, a closed
    /// polyline, or runs of lines and three-point arcs joined end to end.
    fn contour(&mut self, contour: &Contour) -> Result<()> {
        let outline = match contour {
            Contour::Circle { center, radius } => {
                self.call(
                    "sketch.circle.center",
                    json!({"center": center, "radius": radius}),
                )?;
                return Ok(());
            }
            Contour::Outline(outline) => outline,
        };
        use sparksmith_core::library::Segment;
        if outline
            .segments
            .iter()
            .all(|s| matches!(s, Segment::Line { .. }))
        {
            let mut points = vec![outline.start.to_mm_f64()];
            points.extend(outline.segments.iter().map(Segment::to_mm));
            if points.len() > 2 && points.first() == points.last() {
                points.pop();
            }
            self.call("sketch.line", json!({"points": points, "closed": true}))?;
            return Ok(());
        }
        let mut from_nm = outline.start;
        let mut from = from_nm.to_mm_f64();
        let mut run: Vec<[f64; 2]> = vec![from];
        for segment in &outline.segments {
            match *segment {
                Segment::Line { to } => run.push(to.to_mm_f64()),
                Segment::Arc(arc) => {
                    let to = arc.end.to_mm_f64();
                    let bulge = arc.to_bulge(from_nm);
                    self.lines(&mut run)?;
                    self.call(
                        "sketch.arc.three_point",
                        json!({"start": from, "end": to, "through": bulge_midpoint(from, to, bulge)}),
                    )?;
                    run.clear();
                    run.push(to);
                }
            }
            from_nm = segment.to();
            from = from_nm.to_mm_f64();
        }
        self.lines(&mut run)
    }

    /// The next id the design gives a feature (or any other item that
    /// takes one): Solidcraft never reuses an id, so a feature made and
    /// deleted still uses its id.
    pub fn next_id(&self) -> u64 {
        self.session.doc.next_id.max(1)
    }

    /// The persistent names of `body`'s faces.
    pub fn face_names(&mut self, body: &str) -> Result<Vec<String>> {
        let reply = self.call("model.faces", json!({"body": body}))?;
        Ok(reply["faces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f["name"].as_str().map(str::to_owned))
            .collect())
    }

    /// Use up ids until the next is `to`: an empty sketch made and deleted
    /// per id (a feature that is never evaluated into anything). Refused
    /// when the next id is past `to` already, or an empty sketch does not
    /// use an id.
    pub fn use_ids_to(&mut self, to: u64) -> Result<()> {
        if self.next_id() > to {
            return Err(Error::Verification(format!(
                "the design's next id is {}, past {to}",
                self.next_id()
            )));
        }
        while self.next_id() < to {
            let before = self.next_id();
            let reply = self.call(
                "sketch.create",
                json!({"plane": Plane::Xy.name(), "name": "Unused id"}),
            )?;
            let sketch = id(&reply, "sketch")?;
            self.call("sketch.finish", json!({}))?;
            self.call("timeline.delete", json!({"features": [sketch]}))?;
            if self.next_id() <= before || self.next_id() > to {
                return Err(Error::Verification(format!(
                    "an unused sketch took ids {before} to {}, not one up to {to}",
                    self.next_id()
                )));
            }
        }
        Ok(())
    }

    /// A finished sketch named `name` on the plane through `origin` with
    /// axes `x` and `y` (its normal `x × y`), of closed loops whose curves
    /// carry the given ids (Solidcraft names an extrusion's side faces
    /// after them: `F<feature>:side:<id>`). Each loop is lines and arcs in
    /// the plane's coordinates, or a circle. Returns the sketch's feature id.
    pub fn named_sketch(
        &mut self,
        name: &str,
        plane: [[f64; 3]; 3],
        loops: &[NamedLoop<'_>],
    ) -> Result<u64> {
        let [origin, x, y] = plane;
        let reply = self.call(
            "sketch.create",
            json!({"plane": {"origin": origin, "x_dir": x, "y_dir": y}, "name": name}),
        )?;
        let sketch = id(&reply, "sketch")?;
        for named in loops {
            self.named_loop(named)?;
        }
        self.call("sketch.finish", json!({}))?;
        Ok(sketch)
    }

    fn named_loop(&mut self, named: &NamedLoop<'_>) -> Result<()> {
        use sparksmith_core::library::Segment;
        match named {
            NamedLoop::Circle { center, radius, id } => {
                self.call(
                    "sketch.circle.center",
                    json!({"center": center, "radius": radius, "id": id}),
                )?;
            }
            NamedLoop::Outline { outline, ids } => {
                if ids.len() != outline.segments.len() {
                    return Err(Error::Invalid("a named loop has one id per segment".into()));
                }
                let mut from_nm = outline.start;
                let mut from = from_nm.to_mm_f64();
                for (segment, id) in outline.segments.iter().zip(ids.iter()) {
                    match *segment {
                        Segment::Line { to } => {
                            self.call(
                                "sketch.line",
                                json!({"points": [from, to.to_mm_f64()], "ids": [id]}),
                            )?;
                        }
                        Segment::Arc(arc) => {
                            let to = arc.end.to_mm_f64();
                            let bulge = arc.to_bulge(from_nm);
                            self.call(
                                "sketch.arc.three_point",
                                json!({"start": from, "end": to,
                                    "through": bulge_midpoint(from, to, bulge), "id": id}),
                            )?;
                        }
                    }
                    from_nm = segment.to();
                    from = from_nm.to_mm_f64();
                }
            }
        }
        Ok(())
    }

    /// Extrude every profile of `sketch` by `distance` along its normal into
    /// a new body `body`, as the feature `name`. Returns the feature's id.
    pub fn extrude_new(
        &mut self,
        sketch: u64,
        distance: f64,
        name: &str,
        body: &str,
    ) -> Result<u64> {
        let reply = self.call(
            "solid.extrude",
            json!({"sketch": sketch, "distance": distance, "operation": "new",
                "name": name, "body_name": body}),
        )?;
        id(&reply, "feature")
    }

    /// Draw an open polyline run and restart it at its last point.
    fn lines(&mut self, run: &mut Vec<[f64; 2]>) -> Result<()> {
        if run.len() > 1 {
            self.call("sketch.line", json!({"points": run}))?;
        }
        if let Some(last) = run.last().copied() {
            run.clear();
            run.push(last);
        }
        Ok(())
    }

    /// Top-layer parts sit on the board's top face (flipped, offset by the
    /// board thickness); bottom-layer parts hang from its bottom face; a
    /// [`Mount::Height`] occurrence stands upright at its height.
    pub fn board_joint(&mut self, joint: BoardJoint) -> Result<()> {
        self.board_joint_at(joint, &JointFrame::ORIGIN, None)
    }

    /// [`Self::board_joint`] holding the occurrence by `frame` (in its
    /// definition's coordinates, the occurrence unmoved) instead of its
    /// origin, raised `lift` (a length expression) off the board face.
    pub fn board_joint_at(
        &mut self,
        joint: BoardJoint,
        frame: &JointFrame,
        lift: Option<&str>,
    ) -> Result<()> {
        self.call("joint.create", joint_params(&joint, frame, lift))?;
        Ok(())
    }

    /// Create [`Self::board_joint_at`] joints one by one via upstream
    /// `joint.create`, returning each created joint's SolidCraft ID in order.
    pub fn board_joints_with_ids(
        &mut self,
        joints: &[(BoardJoint, JointFrame, Option<String>)],
    ) -> Result<Vec<u64>> {
        let mut ids = Vec::with_capacity(joints.len());
        for (joint, frame, lift) in joints {
            let reply = self.call("joint.create", joint_params(joint, frame, lift.as_deref()))?;
            ids.push(id(&reply, "joint")?);
        }
        Ok(ids)
    }

    /// Create [`Self::board_joint_at`] joints one by one via upstream
    /// `joint.create`.
    pub fn board_joints(
        &mut self,
        joints: &[(BoardJoint, JointFrame, Option<String>)],
    ) -> Result<()> {
        let _ = self.board_joints_with_ids(joints)?;
        Ok(())
    }

    /// Assign a physical look to bodies, in chunks the command accepts. The
    /// look is stored in the native file, so Solidcraft shows the same
    /// material Sparksmith does.
    pub fn appearance(&mut self, bodies: &[&str], material: &Material) -> Result<()> {
        self.look(
            bodies,
            &Look {
                name: material.name,
                srgb8: material.srgb8(),
                metallic: material.metallic,
                roughness: material.roughness,
                ior: material.ior,
            },
        )
    }

    /// Assign an opaque physical look to bodies, in chunks the command
    /// accepts.
    pub fn look(&mut self, bodies: &[&str], look: &Look<'_>) -> Result<()> {
        let [r, g, b] = look.srgb8;
        let color = format!("#{r:02x}{g:02x}{b:02x}");
        for chunk in bodies.chunks(APPEARANCE_CHUNK) {
            self.call(
                "appearance.assign",
                json!({"bodies": chunk, "name": format!("Sparksmith {}", look.name),
                    "color": color, "opacity": 1.0,
                    "pbr": {"metallic": look.metallic, "roughness": look.roughness,
                        "dielectric_ior": look.ior}}),
            )?;
        }
        Ok(())
    }

    pub fn set_metadata(&mut self, key: &str, value: Value) -> Result<()> {
        self.call("document.metadata.set", json!({"values": {key: value}}))?;
        Ok(())
    }

    /// Attach a reverse-DNS metadata object (e.g. [`COMPONENT_METADATA_KEY`])
    /// onto a SolidCraft component definition via `component.metadata.set`.
    pub fn set_component_metadata(
        &mut self,
        component: u64,
        key: &str,
        value: Value,
    ) -> Result<()> {
        self.call(
            "component.metadata.set",
            json!({"component": component, "values": {key: value}}),
        )?;
        Ok(())
    }

    /// Store a raw file under SolidCraft's official `plugins/<plugin-id>/...`
    /// container slot (`doc.plugin_data`).
    pub fn set_plugin_file(&mut self, key: &str, bytes: Vec<u8>) -> Result<()> {
        if !solidcraft_engine::doc::plugin_data::valid_key(key) {
            return Err(Error::Invalid(format!(
                "invalid SolidCraft plugin data key `{key}`"
            )));
        }
        self.session
            .doc_mut()
            .plugin_data
            .insert(key.to_owned(), bytes.into());
        Ok(())
    }

    /// Read a raw file from SolidCraft's official `plugins/<plugin-id>/...`
    /// container slot (`doc.plugin_data`).
    pub fn plugin_file(&self, key: &str) -> Option<&[u8]> {
        self.session.doc.plugin_data.get(key).map(|b| b.as_bytes())
    }

    /// Configure SolidCraft's native configuration table (`config.configure`)
    /// with feature suppressions, joint suppressions, and/or parameters.
    pub fn configure_table(
        &mut self,
        features: &[u64],
        joints: &[u64],
        params: &[&str],
    ) -> Result<Value> {
        let mut obj = serde_json::Map::new();
        if !features.is_empty() {
            obj.insert("features".into(), json!(features));
        }
        if !joints.is_empty() {
            obj.insert("joints".into(), json!(joints));
        }
        if !params.is_empty() {
            obj.insert("params".into(), json!(params));
        }
        self.call("config.configure", Value::Object(obj))
    }

    /// Create or update one row in SolidCraft's native `ConfigTable`
    /// (`config.row`), which assigns a deterministic FNV-1a row identity.
    pub fn set_config_row(
        &mut self,
        name: &str,
        values: serde_json::Map<String, Value>,
    ) -> Result<Value> {
        self.call(
            "config.row",
            json!({"name": name, "values": Value::Object(values)}),
        )
    }

    /// Activate a named row in SolidCraft's native `ConfigTable`.
    pub fn activate_config_row(&mut self, row: &str) -> Result<Value> {
        self.call("config.activate", json!({"row": row}))
    }

    /// The first failed feature, if evaluation did not succeed.
    pub fn evaluation_error(&self) -> Option<String> {
        self.session
            .model
            .results
            .iter()
            .find(|f| f.error.is_some())
            .map(|f| format!("{}: {:?}", f.name, f.error))
    }

    /// Save a copy as a native container. Saving is an external effect, never
    /// an edit of this design, and refuses to overwrite an existing file.
    pub fn save_new(&self, output: files::NewFile<'_>) -> Result<()> {
        self.stage_new(output, output.path())
    }

    /// Write a new physical file for a later publication at `logical_destination`.
    /// Only `output` is written, through its create-only host. The upstream
    /// serializer uses the logical path for the saved name and relative links;
    /// an existing logical destination is neither opened nor replaced here.
    pub fn stage_new(&self, output: files::NewFile<'_>, logical_destination: &str) -> Result<()> {
        validate_path(output.path())?;
        validate_path(logical_destination)?;
        if Path::new(output.path()).try_exists()? {
            return Err(Error::Invalid(
                "output exists; choose a new .sc filename".into(),
            ));
        }
        output.writer.write_new(output.path(), &mut |staged| {
            validate_path(staged)?;
            let save_error = |error: String| Error::Engine {
                command: "file.save_as".into(),
                message: error,
            };
            solidcraft_engine::io::vfs::check(logical_destination)
                .map_err(|error| save_error(error.to_string()))?;
            // Resolve links against the source before the copy takes its final
            // location. Upstream owns both Save As naming and native encoding;
            // the host's temporary filename must affect neither name nor links.
            crate::ensure_engine_commands();
            let mut copy = Session::opened_at_validating(
                (*self.session.doc).clone(),
                None,
                self.session.path.as_deref(),
                build_validation(),
            );
            copy.path = Some(staged.to_owned());
            copy.follow_file_rename(staged, logical_destination);
            let bytes = copy
                .design_container(solidcraft_engine::io::DesignCompression::Fast, false, false)
                .map_err(|error| save_error(error.to_string()))?;
            std::fs::write(staged, bytes)?;
            Ok(())
        })
    }

    /// Write the design to a new exchange file at `path` with Solidcraft's
    /// `file.export` in `format` (`step`: an assembly of the parts' own
    /// designs and the board's bodies; `glb`: their meshes). Counted on the
    /// export's watch like every command.
    pub(crate) fn export_exchange(&mut self, path: &str, format: &str) -> Result<()> {
        if path.len() > 4095
            || Path::new(path)
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case(format))
        {
            return Err(Error::Invalid(format!(
                "use a .{format} path shorter than 4096 bytes"
            )));
        }
        self.call("file.export", json!({"path": path, "format": format}))
            .map(|_| ())
    }

    /// Escape hatch for commands without a typed builder yet (test fixtures).
    pub(crate) fn call(&mut self, command: &str, params: Value) -> Result<Value> {
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Relaxed))
        {
            return Err(Error::Cancelled);
        }
        if let Some(watch) = &self.watch {
            watch.command()?;
        }
        self.run(command, &params)
    }

    /// Run one command on the session.
    fn run(&mut self, command: &str, params: &Value) -> Result<Value> {
        self.session
            .execute(command, params)
            .map_err(|error| Error::Engine {
                command: command.into(),
                message: error.to_string(),
            })
    }
}

/// `joint.create`'s parameters for a [`BoardJoint`] holding `frame` of the
/// occurrence, raised `lift` off the board face.
fn joint_params(joint: &BoardJoint, frame: &JointFrame, lift: Option<&str>) -> Value {
    let (top, offset) = match (&joint.mount, lift) {
        (Mount::Side(Layer::Top), None) => (true, json!("board_thickness")),
        (Mount::Side(Layer::Bottom), None) => (false, json!("0 mm")),
        (Mount::Side(Layer::Top), Some(lift)) => {
            (true, json!(format!("board_thickness + ({lift})")))
        }
        (Mount::Side(Layer::Bottom), Some(lift)) => (false, json!(format!("- ({lift})"))),
        (Mount::Height(z), None) => (true, z.0.clone()),
        (Mount::Height(z), Some(lift)) => {
            let z = match &z.0 {
                Value::String(e) => e.clone(),
                other => other.as_f64().map_or_else(|| format!("{other} mm"), mm),
            };
            (true, json!(format!("({z}) + ({lift})")))
        }
    };
    json!({"type": "planar", "name": format!("placement-{}", joint.occurrence),
        "a": {"occurrence": joint.board, "point": [0, 0, 0], "z": [0, 0, 1], "x": [1, 0, 0]},
        "b": {"occurrence": joint.occurrence, "point": frame.point, "z": frame.z, "x": frame.x},
        "flip": top, "angle": 0,
        "offset": offset,
        "values": [joint.x.0, joint.y.0, joint.angle.0]})
}

/// How close two drawn points must be to be one sketch point in a batched
/// sketch: far below any copper or drill feature, above rounding.
/// The bodies an extrusion's reply says it made, or `name` alone when it
/// names none (a reply put off in a batch).
fn created_bodies(reply: &Value, name: &str) -> Vec<String> {
    let made: Vec<String> = reply
        .get("created_bodies")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if made.is_empty() {
        vec![name.to_owned()]
    } else {
        made
    }
}

const DXF_JOIN_MM: f64 = 1e-6;

/// Most bytes of one batched drawing (Solidcraft refuses drawings over 64 MiB).
const MAX_DRAWING_BYTES: usize = 48 << 20;

/// Closed contours as an ASCII DXF drawing in millimetres (circles, and
/// closed polylines whose arcs keep their bulge), the form Solidcraft's
/// sketch insert reads in one command. Numbers are written in Rust's
/// shortest round-trip form, so every coordinate is read back exactly.
fn dxf(contours: &[Contour]) -> Result<String> {
    use sparksmith_core::library::Segment;
    use std::fmt::Write;
    let mut out = String::from("0\nSECTION\n2\nENTITIES\n");
    let finite = |v: f64| {
        v.is_finite()
            .then_some(v)
            .ok_or_else(|| Error::Invalid("a sketch contour is not finite".into()))
    };
    for contour in contours {
        match contour {
            Contour::Circle { center, radius } => {
                let (x, y, r) = (finite(center[0])?, finite(center[1])?, finite(*radius)?);
                let _ = write!(out, "0\nCIRCLE\n8\n0\n10\n{x}\n20\n{y}\n40\n{r}\n");
            }
            Contour::Outline(outline) => {
                // Vertex k carries the bulge of the segment from it to the
                // next; the closing segment ends at the start again.
                let start_mm = outline.start.to_mm_f64();
                let mut vertices = vec![(start_mm, 0.0)];
                let mut from_nm = outline.start;
                for segment in &outline.segments {
                    let (to, bulge) = match *segment {
                        Segment::Line { to } => (to.to_mm_f64(), 0.0),
                        Segment::Arc(arc) => (arc.end.to_mm_f64(), arc.to_bulge(from_nm)),
                    };
                    if let Some(last) = vertices.last_mut() {
                        last.1 = bulge;
                    }
                    vertices.push((to, 0.0));
                    from_nm = segment.to();
                }
                // A closed polyline repeats no point: drop a final point
                // back at the start, keeping the bulge before it.
                if vertices.len() > 2 && vertices.last().map(|v| v.0) == Some(start_mm) {
                    vertices.pop();
                }
                let _ = write!(out, "0\nLWPOLYLINE\n8\n0\n90\n{}\n70\n1\n", vertices.len());
                for ([x, y], bulge) in vertices {
                    let (x, y, bulge) = (finite(x)?, finite(y)?, finite(bulge)?);
                    let _ = write!(out, "10\n{x}\n20\n{y}\n");
                    if bulge != 0.0 {
                        let _ = write!(out, "42\n{bulge}\n");
                    }
                }
            }
        }
        if out.len() > MAX_DRAWING_BYTES {
            return Err(Error::Invalid("the sketch has too many contours".into()));
        }
    }
    out.push_str("0\nENDSEC\n0\nEOF\n");
    Ok(out)
}

pub fn validate_path(path: &str) -> Result<()> {
    if path.len() > 4095
        || Path::new(path).extension().is_none_or(|ext| {
            !ext.eq_ignore_ascii_case(DEFAULT_EXTENSION)
                && !ext.eq_ignore_ascii_case(LEGACY_EXTENSION)
        })
    {
        return Err(Error::Invalid(
            "use a .sc or .solidcraft path shorter than 4096 bytes".into(),
        ));
    }
    Ok(())
}

pub(crate) fn id(reply: &Value, key: &str) -> Result<u64> {
    reply
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::Verification(format!("missing {key} in {reply}")))
}

/// The evaluated design of `session` with its placements applied. Placing can
/// fail (a definition that will not evaluate); that is an engine error here.
pub fn world_state(
    session: &Session,
) -> Result<std::sync::Arc<solidcraft_engine::doc::ModelState>> {
    session.world_state().map_err(|error| Error::Engine {
        command: "world state".into(),
        message: error.to_string(),
    })
}
