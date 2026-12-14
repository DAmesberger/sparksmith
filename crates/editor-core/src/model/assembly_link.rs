//! The assembly link's stored data (docs/architecture/board-interface.md,
//! "Link updates"; docs/board-sketch-references.md §7): which linked design
//! the board is linked to, the linked design geometry the board follows
//! (followed faces), the linked design parameters board parameters take
//! (bindings), what the linked design uses of the board (consumers), and a
//! snapshot of all of it as last read, so the project opens, solves and
//! checks without the linked design file. Data only; the rules and the
//! `assembly.*` commands live in `crate::interface::assembly_link`, and reading
//! the linked design is the host's.
use crate::ids::ContentHash;
use crate::library::footprint_source::{ParamName, SketchRef};
pub use crate::model::Layer as BoardSide;
use crate::model::dimension::{
    BodyName, FaceName, FeatureGeometry, FollowedFaceId, ReferenceStatus,
};
use crate::model::interface::{DatumId, PublishedDatum, Slot};
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Followed faces one link holds.
pub const MAX_FOLLOWED_FACES: usize = 256;
/// Parameter bindings one link holds.
pub const MAX_ASSEMBLY_BINDINGS: usize = 64;
/// Linked design features one link records as using the board's datums.
pub const MAX_CONSUMERS: usize = 4096;
/// Datums one followed face's linked design geometry is recorded as built
/// on, and loops the link records.
pub const MAX_BUILT_ON: usize = 256;
/// Bytes of the linked design's path as the project stores it.
pub const MAX_ASSEMBLY_PATH: usize = 4096;
/// Bytes of a linked design name (a feature, body, component or parameter
/// name) the link stores.
pub const MAX_ASSEMBLY_NAME: usize = 256;
/// Maximum columns or rows along either axis of a [`ClearanceGrid`].
pub const MAX_CLEARANCE_DIM: u32 = 512;
/// Maximum cells stored in one [`ClearanceGrid`].
pub const MAX_CLEARANCE_CELLS: usize = 65_536;
/// Maximum assembly links one board may hold simultaneously.
pub const MAX_ASSEMBLY_LINKS: usize = 32;

/// Project-local identity of a linked mechanical assembly; never reused.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
)]
#[serde(transparent)]
pub struct AssemblyLinkId(pub u32);

/// One link from this board to a linked mechanical design.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AssemblyLink {
    /// Stable project-local identity of this link; never reused.
    pub id: AssemblyLinkId,
    /// Human-readable label for this link (e.g. `"Main Chassis"`, `"Top Lid"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Where the linked design was, as the user gave it (absolute, or
    /// relative to the project's folder). A hint for the desktop and for
    /// messages: every request that reads the linked design names its file, so
    /// the permission gate sees it, and is refused when it is not this one
    /// (`assembly.relink` changes it).
    pub assembly_hint: String,
    /// Where the board's published design was, which the assembly links
    /// and whose sidecar names the datums; a hint, like
    /// [`Self::assembly_hint`].
    pub design_hint: String,
    /// The linked design component that links this board's published design
    /// (matched by its link resolving to that file, never by name); its
    /// name in the linked design, for messages.
    pub component: String,
    /// SHA-256 of the linked design file's bytes when the board last read it:
    /// a different hash is "the linked design changed".
    pub file_sha256: ContentHash,
    /// The interface revision the assembly linked when it was read, if
    /// the published sidecar beside the linked design said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_revision: Option<u32>,
    /// Linked design geometry the board follows, by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<FollowedFace>,
    /// Board parameters set from linked design parameters.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<AssemblyBinding>,
    /// Linked design features that use the board's datums, as last read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumers: Vec<Consumer>,
    /// SHA-256 of the board's published design file as the linked design's
    /// link to it last read it (SolidCraft keeps it on the link), when
    /// the linked design keeps one: another hash than the last publish's is
    /// "the linked design holds an older board" (slice B5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board_sha256: Option<ContentHash>,
    /// Linked design features attached to a face of the board's design that no
    /// slot carries (section 2: parts, laminate, pads), as last read. Such a
    /// face may move to another body when the board changes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unexported: Vec<UnexportedUse>,
    /// Loops between the two files: a followed face whose linked design
    /// geometry is built on a datum that itself follows the reference on
    /// the board. Derived after every edit that can change them
    /// (`interface::assembly_link::follow_cycles`); a loop through
    /// positions blocks fabrication output, one through extents only is
    /// advisory.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cycles: Vec<AssemblyCycle>,
    /// The datums the link uses (its consumers' and what its followed
    /// faces are built on), with the content hash each had in the publish
    /// the linked design held when the two last agreed. A datum whose hash
    /// differs now is one the board changed since: where the linked
    /// design changed what depends on it too, the two conflict and an
    /// update asks which side wins (`assembly.record_update`'s `resolve`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agreed: Vec<PublishedDatum>,
    /// Sampled 3D vertical clearance envelope above and below the board from
    /// non-board solid bodies in the linked design, stored in integer
    /// nanometres.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearance: Option<ClearanceEnvelope>,
    /// Next [`FollowedFaceId`]; ids are never reused.
    pub next_ref: u32,
}

/// How a linked design feature uses a datum.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord,
)]
#[serde(rename_all = "snake_case")]
pub enum UseKind {
    /// A sketch projects or intersects the datum's geometry.
    #[default]
    Sketch,
    /// A joint places the board by it: the whole board frame in the
    /// linked design, and every followed face with it, depends on it.
    Joint,
    /// A sketch projects the datum only to shape a profile in its own
    /// plane, and the followed face is that sketch's plane: the datum sets
    /// the face's extent, never its position. Only a followed face's
    /// [`FollowedFace::built_on`] says this.
    Extent,
}

impl UseKind {
    fn is_sketch(&self) -> bool {
        *self == Self::Sketch
    }
}

/// A linked design feature attached to a face of the board's design that is
/// not exported (no slot carries it).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct UnexportedUse {
    /// The feature's name in the linked design ("Lid rib").
    pub feature: String,
    /// The board design's body it is attached to, by its name there
    /// ("pkg15r1 body (pkg15r1:2)").
    pub body: String,
    /// The part that body belongs to, from the published sidecar's
    /// [`PartBody`](crate::interface::sidecar::PartBody) list: SolidCraft
    /// names a part's body by its package, so this, not the body's name,
    /// says which part it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<crate::ids::Id>,
}

/// A loop between the two files: the board follows followed face
/// `reference`, whose linked design geometry is built on `datum` through the
/// linked design's `feature`, and `datum` moves when the reference does.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct AssemblyCycle {
    pub reference: FollowedFaceId,
    pub datum: DatumId,
    /// The linked design feature (or joint) that uses the datum, by its name
    /// there.
    pub feature: String,
    #[serde(default, skip_serializing_if = "UseKind::is_sketch")]
    pub via: UseKind,
}

/// One piece of linked design geometry the board follows (§7.2): a face of an
/// linked design body, by its persistent Solidcraft name and a pick point on
/// it, traced along the board's normal into the board plane. Its trace is
/// fixed geometry of the board sketch, owned by the reference
/// ([`Self::sketch`]), so board curves are dimensioned to it; only a
/// assembly update moves it.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FollowedFace {
    pub id: FollowedFaceId,
    /// The linked design body, by its name there.
    pub body: BodyName,
    /// The face's persistent name in the linked design.
    pub face: FaceName,
    /// A point on the face, linked design frame, in nanometres; it moves with
    /// the face when an update finds the face elsewhere.
    pub pick: [Nm; 3],
    /// For people ("Far wall · face"); never identity.
    pub name: String,
    /// The snapshot: its trace in the board plane, board mm, as last read.
    /// A lost or inexact reference keeps the last geometry.
    pub geometry: FeatureGeometry,
    pub status: ReferenceStatus,
    /// Why it is inexact or lost, in the user's words.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// The board-sketch point or construction line that holds the trace,
    /// fixed and owned by this reference.
    pub sketch: SketchRef,
    /// The board's datums the linked design geometry under this face is built
    /// on, as last read: through the sketches its feature is made from,
    /// and every joint that places the board. A datum here that follows
    /// this reference on the board is a loop (`assembly.cycle`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub built_on: Vec<Consumer>,
}

/// A board parameter set from a linked design user parameter (§7.2). Units
/// are checked; names are never matched automatically.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AssemblyBinding {
    pub board_param: ParamName,
    /// The linked design's parameter, by its name there.
    pub assembly_param: String,
    /// The snapshot: its value when last read, in integer nanometres.
    pub value_nm: Nm,
}

/// A linked design feature that uses one of the board's published datums
/// (a sketch projecting a datum's face, a joint on it), as the board last
/// read the linked design. A consumer whose datum no longer resolves is a
/// broken reference (`assembly.reference_lost`), a warning that blocks
/// publishing to the linked design until it is resolved.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct Consumer {
    /// The feature's name in the linked design ("USB opening").
    pub feature: String,
    /// The datum it uses.
    pub datum: DatumId,
    /// The slot that carries it in the published design: the linked design's
    /// link names a face or body of that slot. The board checks the
    /// consumer by its slot, which is never reused.
    pub slot: Slot,
    /// A sketch, or a joint that places the board.
    #[serde(default, skip_serializing_if = "UseKind::is_sketch")]
    pub via: UseKind,
    /// The datum's token as published (`i80.opening`).
    pub token: String,
    /// The datum's display name as published ("J1 opening").
    pub name: String,
}

/// Uniform 2D clearance height map in the board frame, stored exclusively in
/// integer nanometres.
///
/// Cell `(col, row)` spans
/// `[origin.x_nm + col * step_nm, origin.x_nm + (col + 1) * step_nm]` by
/// `[origin.y_nm + row * step_nm, origin.y_nm + (row + 1) * step_nm]` and is
/// stored at row-major index `row * cols + col`.
///
/// Each entry in `top_nm` is the minimum available vertical height above the
/// board's top seating face (`+Z`); each entry in `bottom_nm` is the minimum
/// available vertical height below the board's bottom seating face (`-Z`) as a
/// non-negative distance. `None` indicates no non-board solid obstructs that
/// cell on that side.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClearanceGrid {
    pub origin: PointNm,
    pub step_nm: Nm,
    pub cols: u32,
    pub rows: u32,
    #[serde(default)]
    pub top_nm: Vec<Option<Nm>>,
    #[serde(default)]
    pub bottom_nm: Vec<Option<Nm>>,
}

impl ClearanceGrid {
    /// Total cell count (`cols * rows`) when within [`MAX_CLEARANCE_CELLS`].
    pub fn cell_count(&self) -> Option<usize> {
        let count = usize::try_from(self.cols)
            .ok()?
            .checked_mul(usize::try_from(self.rows).ok()?)?;
        (count <= MAX_CLEARANCE_CELLS).then_some(count)
    }

    /// Structural validity: positive step, bounded dimensions, matching cell
    /// counts, and non-negative clearances.
    pub fn is_valid(&self) -> bool {
        if self.step_nm.get() <= 0
            || self.cols == 0
            || self.rows == 0
            || self.cols > MAX_CLEARANCE_DIM
            || self.rows > MAX_CLEARANCE_DIM
        {
            return false;
        }
        let Some(count) = self.cell_count() else {
            return false;
        };
        if self.top_nm.len() != count || self.bottom_nm.len() != count {
            return false;
        }
        let non_negative =
            |slice: &[Option<Nm>]| slice.iter().all(|v| v.is_none_or(|nm| nm.get() >= 0));
        non_negative(&self.top_nm) && non_negative(&self.bottom_nm)
    }

    /// Row-major index of `(col, row)`.
    pub fn cell_index(&self, col: u32, row: u32) -> Option<usize> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        let row_us = usize::try_from(row).ok()?;
        let cols_us = usize::try_from(self.cols).ok()?;
        let col_us = usize::try_from(col).ok()?;
        row_us.checked_mul(cols_us)?.checked_add(col_us)
    }

    /// Lower-left and upper-right corners of cell `(col, row)` in board nm.
    pub fn cell_bounds_nm(&self, col: u32, row: u32) -> Option<(PointNm, PointNm)> {
        if col >= self.cols || row >= self.rows || self.step_nm.get() <= 0 {
            return None;
        }
        let step = i128::from(self.step_nm.get());
        let x0 = i128::from(self.origin.x_nm.get()) + i128::from(col) * step;
        let y0 = i128::from(self.origin.y_nm.get()) + i128::from(row) * step;
        let x1 = x0 + step;
        let y1 = y0 + step;
        let to_nm = |v: i128| i64::try_from(v).ok().and_then(Nm::try_new);
        Some((
            PointNm::new(to_nm(x0)?, to_nm(y0)?),
            PointNm::new(to_nm(x1)?, to_nm(y1)?),
        ))
    }

    /// Underlying clearance slice for `side`.
    pub fn side_slice(&self, side: BoardSide) -> &[Option<Nm>] {
        match side {
            BoardSide::Top => &self.top_nm,
            BoardSide::Bottom => &self.bottom_nm,
        }
    }

    /// Clearance stored at cell `(col, row)` on `side`.
    pub fn get(&self, side: BoardSide, col: u32, row: u32) -> Option<Nm> {
        let idx = self.cell_index(col, row)?;
        self.side_slice(side).get(idx).copied().flatten()
    }

    /// Minimum available clearance on `side` over every cell overlapping the
    /// axis-aligned rectangle `[min, max]` in board coordinates. Returns `None`
    /// when the rectangle falls outside the grid or every overlapped cell is
    /// unobstructed.
    pub fn min_clearance_in_rect_nm(
        &self,
        side: BoardSide,
        min: PointNm,
        max: PointNm,
    ) -> Option<Nm> {
        if !self.is_valid() {
            return None;
        }
        let step = i128::from(self.step_nm.get());
        let ox = i128::from(self.origin.x_nm.get());
        let oy = i128::from(self.origin.y_nm.get());
        let rx0 = i128::from(min.x_nm.get().min(max.x_nm.get()));
        let rx1 = i128::from(min.x_nm.get().max(max.x_nm.get()));
        let ry0 = i128::from(min.y_nm.get().min(max.y_nm.get()));
        let ry1 = i128::from(min.y_nm.get().max(max.y_nm.get()));

        let (c0, c1) = covered_range(ox, step, self.cols, rx0, rx1)?;
        let (r0, r1) = covered_range(oy, step, self.rows, ry0, ry1)?;

        let slice = self.side_slice(side);
        let cols = usize::try_from(self.cols).ok()?;
        let mut best: Option<Nm> = None;
        for row in r0..=r1 {
            let base = usize::try_from(row).ok()?.checked_mul(cols)?;
            for col in c0..=c1 {
                let idx = base.checked_add(usize::try_from(col).ok()?)?;
                if let Some(val) = slice.get(idx).copied().flatten() {
                    best = Some(match best {
                        Some(prev) => prev.min(val),
                        None => val,
                    });
                }
            }
        }
        best
    }
}

/// Inclusive cell index range along one axis overlapping `[lo, hi]`.
fn covered_range(origin: i128, step: i128, count: u32, lo: i128, hi: i128) -> Option<(u32, u32)> {
    if step <= 0 || count == 0 {
        return None;
    }
    let grid_end = origin + i128::from(count) * step;
    if hi < origin || lo > grid_end {
        return None;
    }
    let last = i128::from(count - 1);
    let raw_start = (lo - origin).div_euclid(step);
    let raw_end = if hi == lo {
        raw_start
    } else {
        (hi - origin - 1).div_euclid(step)
    };
    if raw_end < 0 || raw_start > last {
        return None;
    }
    let start = raw_start.clamp(0, last) as u32;
    let end = raw_end.clamp(0, last) as u32;
    (start <= end).then_some((start, end))
}

/// Sampled 3D vertical clearance envelope above and below the board from
/// non-board solid bodies in the linked design.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClearanceEnvelope {
    /// SHA-256 of the linked design file from which this envelope was sampled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<ContentHash>,
    /// Sampled clearance grid in board coordinates.
    pub grid: ClearanceGrid,
}

impl ClearanceEnvelope {
    /// Whether the underlying grid passes structural validation.
    pub fn is_valid(&self) -> bool {
        self.grid.is_valid()
    }

    /// Whether this envelope was sampled from a different linked design file
    /// content hash than `current_sha256`.
    pub fn is_stale(&self, current_sha256: ContentHash) -> bool {
        self.source_sha256 != Some(current_sha256)
    }

    /// Minimum available clearance on `side` over `[min, max]` in board nm.
    pub fn min_clearance_in_rect_nm(
        &self,
        side: BoardSide,
        min: PointNm,
        max: PointNm,
    ) -> Option<Nm> {
        self.grid.min_clearance_in_rect_nm(side, min, max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nm(mm: i64) -> Nm {
        Nm::new(mm * 1_000_000).unwrap_or(Nm::ZERO)
    }

    fn pt(x_mm: i64, y_mm: i64) -> PointNm {
        PointNm::new(nm(x_mm), nm(y_mm))
    }

    #[test]
    fn clearance_grid_min_in_rect_and_stale_detection() {
        let mut top = vec![None; 12];
        // 4 cols × 3 rows, 2 mm step from (0, 0) -> covers [0..8] × [0..6].
        // Left half (cols 0, 1) has 3 mm ceiling; col 0 row 0 has tighter 2 mm rib.
        for row in 0..3 {
            top[row * 4] = Some(nm(3));
            top[row * 4 + 1] = Some(nm(3));
        }
        top[0] = Some(nm(2));

        let mut bottom = vec![None; 12];
        bottom[4 + 2] = Some(nm(4));

        let hash_a = ContentHash([1; 32]);
        let hash_b = ContentHash([2; 32]);
        let env = ClearanceEnvelope {
            source_sha256: Some(hash_a),
            grid: ClearanceGrid {
                origin: pt(0, 0),
                step_nm: nm(2),
                cols: 4,
                rows: 3,
                top_nm: top,
                bottom_nm: bottom,
            },
        };
        assert!(env.is_valid());
        assert!(!env.is_stale(hash_a));
        assert!(env.is_stale(hash_b));

        // Rect covering cell (0,0) and (1,0) sees the 2 mm minimum.
        assert_eq!(
            env.min_clearance_in_rect_nm(BoardSide::Top, pt(1, 1), pt(3, 1)),
            Some(nm(2))
        );
        // Rect on upper-left half sees 3 mm.
        assert_eq!(
            env.min_clearance_in_rect_nm(BoardSide::Top, pt(1, 3), pt(3, 5)),
            Some(nm(3))
        );
        // Rect strictly on unobstructed right half sees None.
        assert_eq!(
            env.min_clearance_in_rect_nm(BoardSide::Top, pt(4, 0), pt(8, 6)),
            None
        );
        // Bottom side cell (2, 1) -> [4..6] × [2..4] sees 4 mm.
        assert_eq!(
            env.min_clearance_in_rect_nm(BoardSide::Bottom, pt(5, 3), pt(5, 3)),
            Some(nm(4))
        );
        // Outside grid sees None.
        assert_eq!(
            env.min_clearance_in_rect_nm(BoardSide::Top, pt(20, 20), pt(22, 22)),
            None
        );
    }

    #[test]
    fn assembly_link_legacy_json_without_clearance_deserializes()
    -> Result<(), Box<dyn std::error::Error>> {
        let legacy = serde_json::json!({
            "id": 1,
            "label": "Main",
            "assembly_hint": "assembly.sc",
            "design_hint": "board.sc",
            "component": "Board",
            "file_sha256": ContentHash([9; 32]),
            "next_ref": 1
        });
        let link: AssemblyLink = serde_json::from_value(legacy)?;
        assert_eq!(link.id, AssemblyLinkId(1));
        assert_eq!(link.label, "Main");
        assert!(link.clearance.is_none());
        Ok(())
    }
}
