//! A SolidCraft linked design, opened in Sparksmith's own engine: the
//! headless side of the board → assembly link (docs/architecture/
//! board-interface.md, "Link updates"). It links a published board
//! interface as SolidCraft's Insert Design does, re-reads it as Update
//! Links does, and reports its bodies' faces and its features' failures.
//!
//! Slice B3 uses it to check that a linked design follows a published board
//! (a wall with a cutout projected from an opening, a boss on a mounting
//! hole). Slice B4 reads a saved linked design the board is linked to (the
//! component that links the board's design and the board frame in it, the
//! faces the board follows traced in the board plane, its parameters, the
//! features that use the board's datums) and runs the dry run of a publish
//! on a scratch copy of it.
use crate::native::{BoxBody, Native, id};
use crate::{Error, Result};
use serde_json::{Value, json};
use solidcraft_engine::doc::FeatureKind;
use solidcraft_engine::doc::joints::Constraint;
use solidcraft_engine::sketch::LinkSource;
use sparksmith_core::geometry::Transform3;
use sparksmith_core::ids::ContentHash;
use sparksmith_core::interface::assembly_link::{ConnectorPoseRead, LinkParamRead};
use sparksmith_core::interface::{AssemblyEffect, EffectKind, Sidecar};
use sparksmith_core::library::footprint_source::ParamName;
use sparksmith_core::model::Project;
use sparksmith_core::model::assembly_link::{
    ClearanceEnvelope, ClearanceGrid, MAX_CLEARANCE_CELLS, MAX_CLEARANCE_DIM, UseKind,
};
use sparksmith_core::model::dimension::{BodyName, FaceName, ModelFaceRef};
use sparksmith_core::units::{Nm, PointNm};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// One face of an evaluated body, as Solidcraft names and places it.
#[derive(Clone, Debug, PartialEq)]
pub struct Face {
    /// Its persistent name in this design (a linked face's is
    /// `F<feature>:link:<digest>`).
    pub name: String,
    /// A point on the face, which a pick at it finds.
    pub point: [f64; 3],
    pub centroid: [f64; 3],
    /// A plane face's outward normal.
    pub normal: Option<[f64; 3]>,
    pub area: f64,
}

/// What `component.update_links` did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LinkUpdate {
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
    pub failed: Vec<String>,
    pub warnings: Vec<String>,
}

/// What SolidCraft says of a feature, by its name in the linked design:
/// why it does not evaluate ([`LinkedDesign::feature_errors`]) or its
/// warning ([`LinkedDesign::feature_warnings`]).
#[derive(Clone, Debug, PartialEq)]
pub struct FeatureNote {
    pub feature_id: u64,
    pub feature: String,
    pub error: String,
}

fn new_feature_errors(before: Vec<FeatureNote>, after: Vec<FeatureNote>) -> Vec<FeatureNote> {
    let mut seen: BTreeSet<_> = before.into_iter().map(|note| note.feature_id).collect();
    after
        .into_iter()
        .filter(|note| seen.insert(note.feature_id))
        .collect()
}

/// Whether a projected sketch adds a body or cuts the bodies it meets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    New,
    Cut,
}

/// An linked design.
pub struct LinkedDesign {
    native: Native,
}

fn vec3(value: &Value) -> Option<[f64; 3]> {
    let list = value.as_array()?;
    let mut out = [0.0; 3];
    for (slot, v) in out.iter_mut().zip(list.iter()) {
        *slot = v.as_f64()?;
    }
    (list.len() == 3).then_some(out)
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.get("name").and_then(Value::as_str).map(str::to_owned))
        })
        .collect()
}

impl LinkedDesign {
    /// A new, empty linked design.
    pub fn new(name: &str) -> Result<Self> {
        Ok(Self {
            native: Native::new(name)?,
        })
    }

    /// Link the published board design at `path` as a grounded component
    /// `name`; returns the linked bodies' names.
    pub fn link(&mut self, path: &str, name: &str) -> Result<Vec<String>> {
        self.link_with_options(path, name, false, false, None)
    }

    /// Link the published board design at `path` as a grounded flexible
    /// subassembly (`structure: true, flexible: true`), preserving its
    /// sub-components (`LinkTree`) so parent assembly constraints can
    /// reposition connectors/parts as `PlacedPose`s.
    pub fn link_flexible(&mut self, path: &str, name: &str) -> Result<Vec<String>> {
        self.link_with_options(path, name, true, true, None)
    }

    /// Link the published board design at `path` with explicit `structure`,
    /// `flexible`, and optional `parameters` overrides (`DesignLink::parameters`).
    pub fn link_with_options(
        &mut self,
        path: &str,
        name: &str,
        structure: bool,
        flexible: bool,
        parameters: Option<&BTreeMap<String, String>>,
    ) -> Result<Vec<String>> {
        crate::native::validate_path(path)?;
        let mut params = json!({"path": path, "name": name});
        if structure || flexible {
            params["structure"] = json!(true);
        }
        if flexible {
            params["flexible"] = json!(true);
        }
        if let Some(map) = parameters
            && !map.is_empty()
        {
            params["parameters"] = json!(map);
        }
        let reply = self.native.call("component.insert_design", params)?;
        let occurrence = id(&reply, "occurrence")?;
        self.native.call(
            "occurrence.ground",
            json!({"occurrence": occurrence, "grounded": true}),
        )?;
        Ok(strings(&reply["bodies"]))
    }

    /// Set `DesignLink::parameters` on linked component `component` and rebuild it.
    pub fn set_link_parameters(
        &mut self,
        component: u64,
        parameters: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.native.call(
            "component.set_link_parameters",
            json!({"component": component, "parameters": parameters}),
        )?;
        Ok(())
    }

    /// Create a SolidCraft assembly constraint (`mate`, `flush`, `distance`, …)
    /// between `a` and `b` in this linked design.
    pub fn constrain(
        &mut self,
        kind: &str,
        a: Value,
        b: Value,
        offset: Option<f64>,
        name: Option<&str>,
    ) -> Result<Value> {
        let mut params = json!({"type": kind, "a": a, "b": b});
        if let Some(gap) = offset {
            params["offset"] = json!(gap);
        }
        if let Some(label) = name {
            params["name"] = json!(label);
        }
        self.native.call("assembly.constraint.create", params)
    }

    /// Underlying SolidCraft native design (for inspection and test fixtures).
    pub fn native(&self) -> &Native {
        &self.native
    }

    /// Mutable access to the underlying SolidCraft native design (for fixtures).
    pub fn native_mut(&mut self) -> &mut Native {
        &mut self.native
    }

    /// Read every linked design again (SolidCraft's Update Links).
    pub fn update_links(&mut self) -> Result<LinkUpdate> {
        let reply = self.native.call("component.update_links", json!({}))?;
        Ok(LinkUpdate {
            updated: strings(&reply["updated"]),
            unchanged: strings(&reply["unchanged"]),
            failed: strings(&reply["failed"]),
            warnings: strings(&reply["warnings"]),
        })
    }

    /// The faces of `body`.
    pub fn faces(&mut self, body: &str) -> Result<Vec<Face>> {
        let reply = self.native.call("model.faces", json!({"body": body}))?;
        let mut out = Vec::new();
        let faces = reply["faces"].as_array().ok_or_else(|| {
            Error::Verification(format!(
                "The model reader returned no face list for ‘{body}’."
            ))
        })?;
        for face in faces {
            let (Some(name), Some(point), Some(centroid)) = (
                face["name"].as_str(),
                vec3(&face["point"]),
                vec3(&face["centroid"]),
            ) else {
                return Err(Error::Verification(format!(
                    "a face without a name or place: {face}"
                )));
            };
            out.push(Face {
                name: name.to_owned(),
                point,
                centroid,
                normal: vec3(&face["plane_normal"]),
                area: face["area"].as_f64().unwrap_or(0.0),
            });
        }
        Ok(out)
    }

    /// A box body `name` from `corner`, `size` long, wide and high.
    pub fn solid_box(&mut self, name: &str, corner: [f64; 3], size: [f64; 3]) -> Result<()> {
        self.native.solid_box(BoxBody {
            name,
            corner: corner.map(Into::into),
            size: size.map(Into::into),
        })
    }

    /// Add a named joint origin (`doc.assembly.origins`) on the root occurrence.
    pub fn add_named_origin(
        &mut self,
        name: &str,
        point: [f64; 3],
        z: [f64; 3],
        x: Option<[f64; 3]>,
    ) -> Result<()> {
        let mut params = json!({
            "name": name,
            "occurrence": 0,
            "point": point,
            "z": z,
        });
        if let Some(x_dir) = x {
            params["x"] = json!(x_dir);
        }
        self.native.call("joint.origin", params)?;
        Ok(())
    }

    /// A sketch `name` on the plane `[origin, x, y]` projecting the face of
    /// the linked `body` at `at` (the edges follow that face when the link
    /// is updated), extruded by `distance` along the plane's normal into a
    /// new body or cutting the bodies it meets.
    ///
    /// SolidCraft does not update the projection of a face whose boundary
    /// loops fall on one another in the sketch, a hole's wall seen along
    /// its axis: it keeps the outline first drawn and says so in a warning
    /// on the feature ([`Self::feature_warnings`]). Project the hole's rim
    /// instead ([`Self::projected_edge`]).
    pub fn projected(
        &mut self,
        name: &str,
        plane: [[f64; 3]; 3],
        body: &str,
        at: [f64; 3],
        distance: f64,
        operation: Operation,
    ) -> Result<()> {
        self.projection(
            name,
            plane,
            json!({"face": at, "body": body}),
            distance,
            operation,
        )
    }

    /// [`Self::projected`] for the edge of the linked `body` through `at`: a
    /// hole's rim gives its circle, which follows the hole.
    pub fn projected_edge(
        &mut self,
        name: &str,
        plane: [[f64; 3]; 3],
        body: &str,
        at: [f64; 3],
        distance: f64,
        operation: Operation,
    ) -> Result<()> {
        self.projection(
            name,
            plane,
            json!({"edge": at, "body": body}),
            distance,
            operation,
        )
    }

    fn projection(
        &mut self,
        name: &str,
        plane: [[f64; 3]; 3],
        reference: Value,
        distance: f64,
        operation: Operation,
    ) -> Result<()> {
        let [origin, x, y] = plane;
        let reply = self.native.call(
            "sketch.create",
            json!({"plane": {"origin": origin, "x_dir": x, "y_dir": y}, "name": name}),
        )?;
        let sketch = id(&reply, "sketch")?;
        self.native
            .call("sketch.project", json!({"refs": [reference]}))?;
        self.native.call("sketch.finish", json!({}))?;
        let operation = match operation {
            Operation::New => "new",
            Operation::Cut => "cut",
        };
        let mut params = json!({"sketch": sketch, "distance": distance, "operation": operation,
            "profiles": "all", "name": name});
        if operation == "new" {
            params["body_name"] = json!(name);
        }
        self.native.call("solid.extrude", params)?;
        Ok(())
    }

    /// Every feature SolidCraft evaluated with a warning, with its message:
    /// among them a sketch whose projection kept its last outline instead
    /// of following its source, and the feature built from it.
    pub fn feature_warnings(&self) -> Vec<FeatureNote> {
        let session = self.native.session();
        session
            .model
            .results
            .iter()
            .filter_map(|r| {
                let error = r.warning.clone()?;
                let feature = session
                    .doc
                    .features
                    .iter()
                    .find(|f| f.id == r.id)
                    .map_or_else(|| r.name.clone(), |f| f.name.clone());
                Some(FeatureNote {
                    feature_id: r.id,
                    feature,
                    error,
                })
            })
            .collect()
    }

    /// Every feature that does not evaluate, with Solidcraft's message.
    pub fn feature_errors(&self) -> Vec<FeatureNote> {
        let session = self.native.session();
        session
            .model
            .results
            .iter()
            .filter_map(|r| {
                let error = r.error.clone()?;
                let feature = session
                    .doc
                    .features
                    .iter()
                    .find(|f| f.id == r.id)
                    .map_or_else(|| r.name.clone(), |f| f.name.clone());
                Some(FeatureNote {
                    feature_id: r.id,
                    feature,
                    error,
                })
            })
            .collect()
    }
}

// Slice B4: reading a linked design the board is linked to, and the dry run.

/// Parse SolidCraft's `DesignLink::file_sha256` digest string (accepting both
/// legacy bare 64-hex digests and SolidCraft v77 `content-v1:<64-hex>` content
/// fingerprints).
pub fn parse_design_link_digest(digest: &str) -> Option<ContentHash> {
    let hex = digest.strip_prefix("content-v1:").unwrap_or(digest);
    ContentHash::parse(hex)
}

/// Compute the exact link digest SolidCraft records on `DesignLink::file_sha256`
/// when a linked design embeds the `.solidcraft` file at `path`.
pub fn design_link_digest(path: &Path) -> Option<ContentHash> {
    let bytes = std::fs::read(path).ok()?;
    if let Ok(hex) = solidcraft_engine::io::design_content_sha256(&bytes)
        && let Some(hash) = ContentHash::parse(&hex)
    {
        return Some(hash);
    }
    let digest = solidcraft_engine::doc::DesignLink::file_digest(&bytes);
    parse_design_link_digest(&digest)
}

/// How far (mm) a face's centroid may move and still count as unmoved.
const MOVED_MM: f64 = 1e-6;
/// Default uniform cell pitch (mm) for board-frame clearance sampling.
pub const DEFAULT_CLEARANCE_STEP_MM: f64 = 2.0;
/// Minimum allowed clearance grid pitch (mm).
const MIN_CLEARANCE_STEP_MM: f64 = 0.25;
/// Geometric tolerance (mm) for clearance height classification.
const CLEARANCE_EPS_MM: f64 = 1e-4;

/// The component of a linked design that links the board's published design,
/// and the board's frame in it.
#[derive(Clone, Debug, PartialEq)]
pub struct BoardLink {
    pub component: u64,
    /// The board component's placement occurrence id in the linked design.
    pub occurrence: u64,
    /// Its name in the linked design.
    pub name: String,
    /// The Import feature that holds the linked bodies.
    pub feature: u64,
    /// The linked design's world frame to the board's frame.
    pub to_board: Transform3,
    /// The linked bodies, by their names in the linked design.
    pub bodies: Vec<String>,
    /// SHA-256 of the board's design file as the linked design last read it
    /// (SolidCraft keeps it on the link), when it keeps one: the older-board
    /// check.
    pub file_sha256: Option<ContentHash>,
    /// Local sub-component IDs kept under `DesignLink::tree` (`LinkTree::components`).
    pub tree_components: BTreeSet<u64>,
    /// Local sub-occurrence IDs kept under `DesignLink::tree` (`LinkTree::occurrences`).
    pub tree_occurrences: BTreeSet<u64>,
    /// Whether `occurrence` is flexible in `LinkTree::flexible`.
    pub flexible: bool,
    /// Parameter overrides stored on `DesignLink::parameters` (param name → expression).
    pub link_parameters: BTreeMap<String, String>,
}

impl BoardLink {
    /// Whether `component` belongs to the linked board (either the linked top
    /// component itself or any sub-component inside its `LinkTree`).
    pub fn owns_component(&self, component: u64) -> bool {
        component == self.component || self.tree_components.contains(&component)
    }
}

/// A linked design feature that uses a published datum, as its sketch's
/// links say, or a joint that places the board by one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Use {
    /// The feature's (or joint's) name in the linked design.
    pub feature: String,
    pub feature_id: u64,
    pub token: String,
    pub via: UseKind,
}

/// A linked design feature attached to a face of the board's design that no
/// slot carries (section 2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Unexported {
    pub feature: String,
    /// The board design's body, by its name there ("U1 model"); empty when
    /// only a face name says it is the board's.
    pub body: String,
}

/// What a reference to the board's design is, by the slot that carries it.
enum Carried<'a> {
    /// Not the board's.
    Elsewhere,
    /// A slot's: the datum's token.
    Slot(&'a str),
    /// The board's, but no slot carries it.
    Unexported,
}

/// Linked design features one dependency walk visits, at most.
const MAX_WALK: usize = 4096;

/// The published datums by what names them in the linked design: their bodies
/// (by token) and their faces (by SolidCraft's digest of the published
/// face name), with the slab's own token.
struct Slots<'a> {
    tokens: BTreeSet<&'a str>,
    by_digest: BTreeMap<String, &'a str>,
    /// The outline datum's token: every face of the slab is its slot's.
    slab: Option<&'a str>,
    /// The board top's and bottom's tokens.
    caps: BTreeSet<&'a str>,
    linked: BTreeSet<&'a str>,
}

impl<'a> Slots<'a> {
    fn new(link: &'a BoardLink, sidecar: &'a Sidecar) -> Self {
        let mut by_digest = BTreeMap::new();
        for d in &sidecar.datums {
            for face in d.faces.values() {
                by_digest
                    .entry(link_digest(face))
                    .or_insert(d.token.as_str());
            }
        }
        Self {
            tokens: sidecar.datums.iter().map(|d| d.token.as_str()).collect(),
            by_digest,
            slab: sidecar
                .datums
                .iter()
                .find(|d| d.role == "board.outline")
                .map(|d| d.token.as_str()),
            caps: sidecar
                .datums
                .iter()
                .filter(|d| d.role == "board.top" || d.role == "board.bottom")
                .map(|d| d.token.as_str())
                .collect(),
            linked: link.bodies.iter().map(String::as_str).collect(),
        }
    }

    /// The datum a linked face name (`F<feature>:link:<digest>`) is of.
    fn by_face(&self, face: &str) -> Option<&'a str> {
        let (_, digest) = face.split_once(":link:")?;
        self.by_digest
            .get(digest.get(..16).unwrap_or(digest))
            .copied()
    }

    /// What a sketch link to `body` references: its face by name, or, for
    /// an edge, a datum one of the edge's two faces is of (a hole's rim is
    /// its wall's before it is the board's top or bottom), else the body as
    /// a whole.
    fn carried_by(&self, body: &str, link: &solidcraft_engine::sketch::Link) -> Carried<'a> {
        let edge_face = link.edge_name.as_deref().and_then(|edge| {
            let faces = || edge.split('|').filter_map(|f| Some((f, self.by_face(f)?)));
            faces()
                .find(|(_, token)| !self.caps.contains(token))
                .or_else(|| faces().next())
                .map(|(face, _)| face)
        });
        self.carried(body, link.face_name.as_deref().or(edge_face))
    }

    /// A reference to `body` (its face `face`, when it names one).
    fn carried(&self, body: &str, face: Option<&str>) -> Carried<'a> {
        if !self.linked.contains(body) {
            return Carried::Elsewhere;
        }
        if let Some(token) = self.tokens.get(body) {
            return Carried::Slot(token);
        }
        if let Some(token) = face.and_then(|f| self.by_face(f)) {
            return Carried::Slot(token);
        }
        match self.slab {
            Some(token) if body == crate::interface::SLAB => Carried::Slot(token),
            _ => Carried::Unexported,
        }
    }
}

/// Every string in a value that names a linked face.
fn linked_faces(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) if text.contains(":link:") => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|v| linked_faces(v, out)),
        Value::Object(map) => map.values().for_each(|v| linked_faces(v, out)),
        _ => {}
    }
}

/// The features a non-sketch feature's own fields name: a `sketch` or
/// `profile` id, or a persistent face name (`F12:side:l3`).
fn named_features(value: &Value, out: &mut Vec<u64>) {
    match value {
        Value::String(text) => out.extend(feature_of(text)),
        Value::Array(items) => items.iter().for_each(|v| named_features(v, out)),
        Value::Object(map) => {
            for (key, v) in map {
                match (key.as_str(), v.as_u64()) {
                    ("sketch" | "profile" | "feature", Some(id)) => out.push(id),
                    _ => named_features(v, out),
                }
            }
        }
        _ => {}
    }
}

/// SolidCraft's digest of a linked design's face name, as a linked face's
/// name carries it (`F<feature>:link:<digest>`): FNV-1a over the name.
fn link_digest(name: &str) -> String {
    let digest = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{digest:016x}")
}

/// The feature id a persistent face name starts with (`F12:side:l3` → 12).
fn feature_of(face: &str) -> Option<u64> {
    let rest = face.strip_prefix('F')?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    rest.get(..end)?.parse().ok()
}

fn to_transform(m: &solidcraft_engine::doc::Mat) -> Transform3 {
    // Solidcraft's matrices are column-major: m[column][row].
    Transform3 {
        rotation: std::array::from_fn(|i| std::array::from_fn(|j| m[j][i])),
        translation: [m[3][0], m[3][1], m[3][2]],
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn mm_words(v: f64) -> String {
    sparksmith_core::layout::limits::mm(v)
}

/// "2 mm along X" for an offset.
fn offset_words(d: [f64; 3]) -> String {
    let big: Vec<usize> = (0..3).filter(|k| d[*k].abs() > MOVED_MM).collect();
    match big.as_slice() {
        [k] => format!(
            "{} mm along {}",
            mm_words(d[*k].abs()),
            ["X", "Y", "Z"].get(*k).copied().unwrap_or("X")
        ),
        _ => format!(
            "{} mm",
            mm_words((d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt())
        ),
    }
}

impl LinkedDesign {
    /// Open a saved linked design read-only (a copy the caller made, so
    /// nothing the user saved is ever touched). `true` with it when a newer
    /// SolidCraft saved it: what this build cannot read is then missing.
    pub fn open(path: &str) -> Result<(Self, bool)> {
        let (native, reply) = Native::open_reporting(path)?;
        let newer = reply.get("newer_file").is_some_and(|v| !v.is_null());
        Ok((Self { native }, newer))
    }

    /// Open a saved `.sc` / `.solidcraft` design directly from raw bytes in
    /// memory (e.g. an in-container `mechanical/<id>.sc` archive payload).
    pub fn open_bytes(bytes: &[u8]) -> Result<Self> {
        Ok(Self {
            native: Native::open_bytes(bytes)?,
        })
    }

    /// Save this design as a new file (test fixtures).
    pub fn save(&self, output: crate::native::files::NewFile<'_>) -> Result<()> {
        self.native.save_new(output)
    }

    /// Extract all non-excluded mechanical body meshes (preserving `tri_face`,
    /// `edges`, `edge_faces`, persistent face names, and analytic face surfaces)
    /// plus non-excluded `doc.assembly.origins` (`NamedOrigin`s) as
    /// [`sparksmith_core::interface::package::PlacedPort`]s.
    pub fn extract_mechanical_bodies(
        &self,
        exclude_board: Option<&BoardLink>,
    ) -> Result<crate::mechanical_mesh::LoadedMechanicalDesign> {
        crate::mechanical_mesh::extract_mechanical_bodies(&self.native, exclude_board)
    }

    /// The component that links `design` (the board's published design),
    /// matched by its link resolving to that file, never by name. Link
    /// paths relative to the linked design resolve against `folder`, where the
    /// user keeps it.
    pub fn board_link(&self, folder: &Path, design: &Path) -> Result<BoardLink> {
        let session = self.native.session();
        let doc = &session.doc;
        // Opened from a copy, SolidCraft reads a relative link against the
        // copy's folder; it is the user's folder that holds the design.
        let opened_in = session
            .path
            .as_deref()
            .and_then(|p| Path::new(p).parent().map(Path::to_path_buf));
        // SolidCraft keeps a link it read on open as the resolved file (symlinks followed, as
        // /tmp is /private/tmp on macOS), so the copy's folder is matched in that form too.
        let opened_in_resolved = opened_in
            .as_deref()
            .and_then(|at| std::fs::canonicalize(at).ok());
        let mut found = doc.links.iter().filter(|(_, link)| {
            let stored = Path::new(&link.path);
            let relative = match &opened_in {
                Some(at) if stored.is_absolute() => stored
                    .strip_prefix(at)
                    .ok()
                    .or_else(|| stored.strip_prefix(opened_in_resolved.as_deref()?).ok()),
                _ => None,
            };
            let resolved = match relative {
                Some(rest) => folder.join(rest),
                None if stored.is_relative() => folder.join(stored),
                None => stored.to_path_buf(),
            };
            same_file(&resolved, design)
        });
        let (component, link) = found.next().ok_or_else(|| {
            Error::Invalid(format!(
                "assembly.board: the linked design does not link this board's published design \
                 ({}); insert it in SolidCraft with Insert Design, or relink",
                design.display()
            ))
        })?;
        if found.next().is_some() {
            return Err(Error::Invalid(
                "assembly.board: the assembly links the board's design twice; keep one".into(),
            ));
        }
        let mut occurrences = doc.occurrences.iter().filter(|o| o.component == *component);
        let occurrence = occurrences.next().ok_or_else(|| {
            Error::Invalid("assembly.board: the board's component is not placed".into())
        })?;
        if occurrences.next().is_some() {
            return Err(Error::Invalid(
                "assembly.board: the board is placed more than once in the linked design; the board \
                 frame must be one"
                    .into(),
            ));
        }
        let world = solidcraft_engine::doc::joints::occurrence_world(doc, occurrence.id);
        let inverse = solidcraft_engine::doc::mat_inverse(&world).ok_or_else(|| {
            Error::Invalid("assembly.board: the board's placement cannot be inverted".into())
        })?;
        let name = doc
            .components
            .iter()
            .find(|c| c.id == *component)
            .map_or_else(|| "Board".to_owned(), |c| c.name.clone());
        let bodies = doc
            .features
            .iter()
            .find(|f| f.id == link.feature)
            .map(|f| f.body_names.clone())
            .unwrap_or_default();
        let (tree_components, tree_occurrences, flexible) = match &link.tree {
            Some(tree) => (
                tree.components.values().copied().collect(),
                tree.occurrences.values().copied().collect(),
                tree.flexible.contains_key(&occurrence.id),
            ),
            None => (BTreeSet::new(), BTreeSet::new(), false),
        };
        Ok(BoardLink {
            component: *component,
            occurrence: occurrence.id,
            name,
            feature: link.feature,
            to_board: to_transform(&inverse),
            bodies,
            file_sha256: link
                .file_sha256
                .as_deref()
                .and_then(parse_design_link_digest),
            tree_components,
            tree_occurrences,
            flexible,
            link_parameters: link.parameters.clone(),
        })
    }

    /// Read board parameter overrides set on `DesignLink::parameters`,
    /// evaluating each expression in the linked design's parameter context
    /// into millimetres.
    pub fn link_parameters(&self, link: &BoardLink) -> Vec<LinkParamRead> {
        let doc = &self.native.session().doc;
        let mut out = Vec::new();
        for (name, expr) in &link.link_parameters {
            let param = ParamName(name.clone());
            if !param.valid() {
                continue;
            }
            let evaluated = doc
                .eval(expr, solidcraft_engine::doc::expr::Kind::Length)
                .ok()
                .or_else(|| parse_mm_literal(expr));
            let Some(value_mm) = evaluated.filter(|v| v.is_finite() && v.abs() <= 10_000.0) else {
                continue;
            };
            out.push(LinkParamRead {
                name: param,
                value_mm,
                expression: expr.clone(),
            });
        }
        out
    }

    /// Read connector / part poses driven by flexible subassembly poses
    /// (`LinkTree` + `assembly.poses` [`PlacedPose`]) and parent assembly
    /// constraints (`Constraint::{Distance, Mate, Flush}`) in the linked design.
    pub fn connector_poses(&self, link: &BoardLink, project: &Project) -> Vec<ConnectorPoseRead> {
        let doc = &self.native.session().doc;
        let Some(design_link) = doc.links.get(&link.component) else {
            return Vec::new();
        };
        let Some(tree) = &design_link.tree else {
            return Vec::new();
        };

        // Map local sub-occurrence id -> constraining parent Distance/Mate/Flush description.
        let mut constraint_sources: BTreeMap<u64, String> = BTreeMap::new();
        for joint in &doc.assembly.joints {
            if joint.suppressed {
                continue;
            }
            let Some(rule) = joint.constraint else {
                continue;
            };
            if !matches!(
                rule,
                Constraint::Distance | Constraint::Mate | Constraint::Flush
            ) {
                continue;
            }
            let label = format!("{} constraint ‘{}’", constraint_word(rule), joint.name);
            for side in [&joint.a, &joint.b] {
                let target = side.part();
                if link.tree_occurrences.contains(&target) {
                    constraint_sources
                        .entry(target)
                        .or_insert_with(|| label.clone());
                }
            }
        }

        let mut out = Vec::new();
        for &local_occ_id in tree.occurrences.values() {
            let Some(occ) = doc.occurrences.iter().find(|o| o.id == local_occ_id) else {
                continue;
            };
            let Some(comp) = doc.components.iter().find(|c| c.id == occ.component) else {
                continue;
            };
            let Some(meta) = comp.metadata.0.get(crate::native::COMPONENT_METADATA_KEY) else {
                continue;
            };
            // Skip shared multi-instance definitions whose single metadata cannot
            // unambiguously identify which occurrence maps to which refdes.
            if meta.get("instance_ids").is_some() {
                continue;
            }
            let instance_id = meta.get("instance_id").and_then(Value::as_u64);
            let Some(designator) = meta
                .get("refdes")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains(','))
            else {
                continue;
            };
            let matched_instance = instance_id
                .filter(|id| project.placement_of(*id).is_some())
                .or_else(|| {
                    project
                        .instances
                        .iter()
                        .find(|i| {
                            i.designator == designator && project.placement_of(i.id).is_some()
                        })
                        .map(|i| i.id)
                });
            let Some(inst_id) = matched_instance else {
                continue;
            };

            // Locate the flexible PlacedPose for this sub-occurrence under the
            // board occurrence (empty `through` = direct child of board).
            let placed_pose = doc.assembly.poses.iter().find(|p| {
                p.occurrence == link.occurrence && p.inner == local_occ_id && p.through.is_empty()
            });
            let Some(pose) = placed_pose else {
                continue;
            };

            let baseline = occ.transform;
            let current = pose.transform;
            let Some(inv_base) = solidcraft_engine::doc::mat_inverse(&baseline) else {
                continue;
            };
            let delta = solidcraft_engine::doc::mat_mul(&current, &inv_base);
            let delta_t = to_transform(&delta);
            // Relative Z rotation from R_delta = R1 * R0^T (rotation row-major:
            // R_delta[1][0] = sin(theta), R_delta[0][0] = cos(theta)).
            let d_rot_deg = delta_t.rotation[1][0]
                .atan2(delta_t.rotation[0][0])
                .to_degrees();

            // Prefer the exported baseline pose recorded in component metadata
            // so repeated reads before re-publishing are 100% idempotent (zero
            // double-offset!). Fall back to the project's current placement only
            // for legacy exports lacking `placement_mm`.
            let (base_pos, base_rot) = match (
                meta.get("placement_mm").and_then(|v| {
                    let arr = v.as_array()?;
                    if arr.len() == 2 {
                        Some([arr[0].as_f64()?, arr[1].as_f64()?])
                    } else {
                        None
                    }
                }),
                meta.get("rotation_deg").and_then(Value::as_f64),
            ) {
                (Some(pos), Some(rot)) => (pos, rot),
                _ => match project.placement_of(inst_id) {
                    Some(p) => (p.position_mm(), p.rotation_deg()),
                    None => continue,
                },
            };

            let moved_pt = delta_t.apply([base_pos[0], base_pos[1], 0.0]);
            let target_pos = [moved_pt[0], moved_pt[1]];
            let target_rot = base_rot + d_rot_deg;

            let dx = target_pos[0] - base_pos[0];
            let dy = target_pos[1] - base_pos[1];
            if dx.hypot(dy) <= MOVED_MM && d_rot_deg.abs() <= 1e-6 {
                continue;
            }
            if !target_pos.iter().all(|v| v.is_finite()) || !target_rot.is_finite() {
                continue;
            }
            let source = constraint_sources
                .get(&local_occ_id)
                .cloned()
                .unwrap_or_else(|| "Flexible subassembly pose".into());
            out.push(ConnectorPoseRead {
                instance: Some(inst_id),
                designator: designator.to_owned(),
                position_mm: target_pos,
                rotation_deg: target_rot,
                source,
            });
        }
        out.sort_by(|a, b| a.designator.cmp(&b.designator));
        out
    }

    /// Trace the face `face` of linked design body `body` (picked at `pick`,
    /// linked design frame) in the board plane: a face square to the board as
    /// its line, a vertical cylinder as its axis point. With it, a point on
    /// the face where it is now (the pick, unless the face moved).
    pub fn trace(
        &self,
        link: &BoardLink,
        body: &str,
        face: &str,
        pick: [f64; 3],
    ) -> sparksmith_core::diagnostics::Result<(
        sparksmith_core::layout::dimensions::model::Traced,
        [f64; 3],
    )> {
        let state = self
            .native
            .world_state()
            .map_err(|e| sparksmith_core::diagnostics::Error::Invalid(e.to_string()))?;
        let pick_nm = [
            sparksmith_core::units::Nm::from_mm_f64_rounded(pick[0])?,
            sparksmith_core::units::Nm::from_mm_f64_rounded(pick[1])?,
            sparksmith_core::units::Nm::from_mm_f64_rounded(pick[2])?,
        ];
        let reference = ModelFaceRef {
            body: BodyName(body.to_owned()),
            face: FaceName(face.to_owned()),
            pick: pick_nm,
        };
        let words = format!("the linked design's face ‘{face}’ of ‘{body}’");
        crate::board::model_refs::trace_linked_face(&state, &reference, &words, &link.to_board)
    }

    /// The value of the linked design's user parameter `name` in mm, when it is
    /// a length.
    pub fn parameter_mm(&self, name: &str) -> Option<f64> {
        let (values, _) = self.native.session().doc.param_values();
        let value = values.get(name)?;
        (value.len == 1 && value.ang == 0).then_some(value.v)
    }

    /// Set the linked design's user parameter `name` (test fixtures).
    pub fn set_parameter(&mut self, name: &str, expression: &str) -> Result<()> {
        self.native.parameter(name, expression.to_owned())
    }

    /// Every linked design feature whose sketch projects or intersects a body
    /// of the linked board that a slot of `sidecar` carries (a datum's own
    /// body, named by its token; a face the sidecar lists for a datum; any
    /// face of the board slab, the outline's slot), and every joint that
    /// places the board by a face a slot carries: the consumers, by slot.
    pub fn uses(&self, link: &BoardLink, sidecar: &Sidecar) -> Vec<Use> {
        let slots = Slots::new(link, sidecar);
        let mut out = BTreeSet::new();
        for feature in &self.native.session().doc.features {
            let FeatureKind::Sketch { sketch, .. } = &feature.kind else {
                continue;
            };
            for l in &sketch.links {
                let Some(body) = link_body(&l.source) else {
                    continue;
                };
                if let Carried::Slot(token) = slots.carried_by(body, l) {
                    out.insert(Use {
                        feature: feature.name.clone(),
                        feature_id: feature.id,
                        token: token.to_owned(),
                        via: UseKind::Sketch,
                    });
                }
            }
        }
        out.extend(self.joint_uses(link, &slots).0);
        out.into_iter().collect()
    }

    /// Every linked design feature (and joint) attached to a face of the
    /// linked board that no slot carries: section 2's parts, laminate and
    /// pads, whose names may move to another body when the board changes.
    pub fn unexported(&self, link: &BoardLink, sidecar: &Sidecar) -> Vec<Unexported> {
        let slots = Slots::new(link, sidecar);
        let mut out = BTreeSet::new();
        for feature in &self.native.session().doc.features {
            let FeatureKind::Sketch { sketch, .. } = &feature.kind else {
                continue;
            };
            for l in &sketch.links {
                let Some(body) = link_body(&l.source) else {
                    continue;
                };
                if let Carried::Unexported = slots.carried_by(body, l) {
                    out.insert(Unexported {
                        feature: feature.name.clone(),
                        body: body.to_owned(),
                    });
                }
            }
        }
        out.extend(self.joint_uses(link, &slots).1);
        out.into_iter().collect()
    }

    /// The joints that hold the board's occurrence by one of its faces:
    /// those on a face a slot carries, and those on one no slot carries.
    fn joint_uses(&self, link: &BoardLink, slots: &Slots<'_>) -> (Vec<Use>, Vec<Unexported>) {
        let doc = &self.native.session().doc;
        let board_occurrences: BTreeSet<u64> = doc
            .occurrences
            .iter()
            .filter(|o| o.component == link.component)
            .map(|o| o.id)
            .collect();
        let mut uses = Vec::new();
        let mut unexported = Vec::new();
        for joint in &doc.assembly.joints {
            if joint.suppressed {
                continue;
            }
            for origin in [&joint.a, &joint.b] {
                if !board_occurrences.contains(&origin.part()) {
                    continue;
                }
                let mut faces = Vec::new();
                if let Ok(snap) = serde_json::to_value(&origin.snap) {
                    linked_faces(&snap, &mut faces);
                }
                for face in faces {
                    match slots.by_face(&face) {
                        Some(token) => uses.push(Use {
                            feature: joint.name.clone(),
                            feature_id: joint.id,
                            token: token.to_owned(),
                            via: UseKind::Joint,
                        }),
                        None => unexported.push(Unexported {
                            feature: joint.name.clone(),
                            body: String::new(),
                        }),
                    }
                }
            }
        }
        (uses, unexported)
    }

    /// The sketch whose plane a face lies on, when that is all that places
    /// it: the start cap of an extrude (`F<n>:start`) whose sketch is on a
    /// fixed plane (an origin plane, or one given by numbers). That
    /// sketch's projections shape the profile in the plane, the face's
    /// extent, never where the face is.
    fn plane_of(&self, face: &str) -> Option<u64> {
        let (_, role) = face.split_once(':')?;
        if role != "start" {
            return None;
        }
        let doc = &self.native.session().doc;
        let made = feature_of(face)?;
        let FeatureKind::Extrude { sketch, .. } = &doc.features.iter().find(|f| f.id == made)?.kind
        else {
            return None;
        };
        let FeatureKind::Sketch { plane, .. } =
            &doc.features.iter().find(|f| f.id == sketch.0)?.kind
        else {
            return None;
        };
        use solidcraft_engine::doc::PlaneRef;
        matches!(
            plane,
            PlaneRef::Origin { .. } | PlaneRef::Custom { .. } | PlaneRef::Placed { .. }
        )
        .then_some(sketch.0)
    }

    /// The board's datums the linked design geometry under the face `face`
    /// (a persistent name) is built on: walking back from the feature that
    /// made the face through the sketches, faces and bodies it is made
    /// from to every reference a slot carries, and every joint that places
    /// the board (the board frame, and the face's trace with it, depends
    /// on those). The linked design half of the cycle graph. A datum that
    /// only shapes the profile of the sketch whose fixed plane the face
    /// lies on sets the face's extent, not its position: it reads as
    /// [`UseKind::Extent`], unless the face is built on it another way too.
    pub fn built_on(&self, link: &BoardLink, sidecar: &Sidecar, face: &str) -> Vec<Use> {
        let slots = Slots::new(link, sidecar);
        let doc = &self.native.session().doc;
        let mut out: BTreeSet<Use> = self.joint_uses(link, &slots).0.into_iter().collect();
        let plane = self.plane_of(face);
        // Each feature with whether what it is built on reaches the face
        // only through the plane sketch's profile (its extent).
        let mut queue: Vec<(u64, bool)> =
            feature_of(face).map(|f| (f, false)).into_iter().collect();
        let mut seen = BTreeSet::new();
        while let Some((id, extent)) = queue.pop() {
            if seen.len() >= MAX_WALK || !seen.insert((id, extent)) {
                continue;
            }
            let extent = extent || Some(id) == plane;
            let via = if extent {
                UseKind::Extent
            } else {
                UseKind::Sketch
            };
            let Some(feature) = doc.features.iter().find(|f| f.id == id) else {
                continue;
            };
            if feature.id == link.feature {
                continue;
            }
            match &feature.kind {
                FeatureKind::Sketch { sketch, .. } => {
                    for l in &sketch.links {
                        let Some(body) = link_body(&l.source) else {
                            continue;
                        };
                        match slots.carried_by(body, l) {
                            Carried::Slot(token) => {
                                out.insert(Use {
                                    feature: feature.name.clone(),
                                    feature_id: feature.id,
                                    token: token.to_owned(),
                                    via,
                                });
                            }
                            Carried::Unexported => {}
                            Carried::Elsewhere => match l.face_name.as_deref().and_then(feature_of)
                            {
                                Some(made) => queue.push((made, extent)),
                                // A whole body: every feature that shaped it.
                                None => queue.extend(
                                    doc.features
                                        .iter()
                                        .filter(|f| f.body_names.iter().any(|b| b == body))
                                        .map(|f| (f.id, extent)),
                                ),
                            },
                        }
                    }
                }
                FeatureKind::Extrude { sketch, .. } => queue.push((sketch.0, extent)),
                kind => {
                    if let Ok(value) = serde_json::to_value(kind) {
                        let mut named = Vec::new();
                        named_features(&value, &mut named);
                        queue.extend(named.into_iter().map(|f| (f, extent)));
                        let mut faces = Vec::new();
                        linked_faces(&value, &mut faces);
                        for face in faces {
                            if let Some(token) = slots.by_face(&face) {
                                out.insert(Use {
                                    feature: feature.name.clone(),
                                    feature_id: feature.id,
                                    token: token.to_owned(),
                                    via,
                                });
                            }
                        }
                    }
                }
            }
        }
        // A datum the face is built on by position too is a position use.
        let placed: BTreeSet<String> = out
            .iter()
            .filter(|u| u.via != UseKind::Extent)
            .map(|u| u.token.clone())
            .collect();
        out.into_iter()
            .filter(|u| u.via != UseKind::Extent || !placed.contains(&u.token))
            .collect()
    }

    /// Process one eligible local body at a time. Face names persist within
    /// their body. A read failure must identify the body before publication.
    fn visit_own_faces(
        &mut self,
        link: &BoardLink,
        mut visit: impl FnMut(&str, Vec<Face>),
    ) -> Result<()> {
        let state = self.native.world_state()?;
        for body in &state.bodies {
            if !link.owns_component(body.component) && !body.body.is_mesh() {
                let faces = self.faces(&body.name).map_err(|error| {
                    Error::Verification(format!(
                        "Could not compare faces of ‘{}’. {error}",
                        body.name
                    ))
                })?;
                visit(&body.name, faces);
            }
        }
        Ok(())
    }

    fn feature_name(&self, id: u64) -> Option<String> {
        self.native
            .session()
            .doc
            .features
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.name.clone())
    }

    /// The sketch a feature is made from (an extrude's), or itself.
    fn source_sketch(&self, id: u64) -> u64 {
        match self
            .native
            .session()
            .doc
            .features
            .iter()
            .find(|f| f.id == id)
            .map(|f| &f.kind)
        {
            Some(FeatureKind::Extrude { sketch, .. }) => sketch.0,
            _ => id,
        }
    }

    /// The dry run (docs/architecture/board-interface.md, "Link updates"):
    /// point this linked design's board link at the candidate design (as
    /// `component.relink` does), evaluate, and report in the linked design's
    /// own names the features that would move, fail or leave a joint
    /// unsolved, and a sentence per feature on a datum that SolidCraft
    /// warns on. `published` is the sidecar the assembly links now, which
    /// says which datum each feature uses; `candidate` the one about to be
    /// published. Run it on a copy: the design is changed in memory.
    pub fn dry_run(
        &mut self,
        link: &BoardLink,
        design: &str,
        published: &Sidecar,
        candidate: &Sidecar,
    ) -> Result<(Vec<AssemblyEffect>, Vec<String>)> {
        let uses = self.uses(link, published);
        let unexported = self.unexported(link, published);
        let before_errors = self.feature_errors();
        let mut before = BTreeMap::new();
        self.visit_own_faces(link, |body, faces| {
            let geometry: BTreeMap<_, _> = faces
                .into_iter()
                .map(|f| (f.name, (f.centroid, f.normal)))
                .collect();
            before.insert(body.to_owned(), geometry);
        })?;
        let relinked = self.native.call(
            "component.relink",
            json!({"component": link.component, "path": design}),
        );
        let mut effects = Vec::new();
        let reply = match relinked {
            Ok(reply) => reply,
            Err(error) => {
                // The board's own bodies would not evaluate: everything
                // that uses them fails.
                let text = error.to_string();
                for u in &uses {
                    effects.push(failure(
                        u,
                        &u.feature,
                        (u.via != UseKind::Joint).then_some(u.feature_id),
                        &text,
                        published,
                        candidate,
                    ));
                }
                return Ok((effects, Vec::new()));
            }
        };
        let mut reported = BTreeSet::new();
        let notes = new_feature_errors(before_errors, self.feature_errors());
        let failing: BTreeSet<u64> = notes.iter().map(|n| n.feature_id).collect();
        for note in notes {
            reported.insert(note.feature_id);
            let sketch = self.source_sketch(note.feature_id);
            // An operation failing with its own source sketch is that
            // sketch's failure, named once.
            if sketch != note.feature_id && failing.contains(&sketch) {
                continue;
            }
            let used = uses.iter().find(|u| {
                u.via != UseKind::Joint
                    && (u.feature_id == note.feature_id || u.feature_id == sketch)
            });
            let effect = match used {
                Some(u) => failure(
                    u,
                    &note.feature,
                    Some(note.feature_id),
                    &note.error,
                    published,
                    candidate,
                ),
                None => AssemblyEffect {
                    feature: note.feature.clone(),
                    feature_id: Some(note.feature_id),
                    effect: EffectKind::Fails,
                    datum: None,
                    message: format!(
                        "The linked design's ‘{}’ would fail: {}",
                        note.feature, note.error
                    ),
                },
            };
            effects.push(effect);
        }
        // A feature on a datum that SolidCraft warns on: a projection that
        // kept its last outline does not follow, and says so only there.
        // Each source sketch once, in its own words where it has them.
        let mut warnings = Vec::new();
        let notes = self.feature_warnings();
        let warned: BTreeSet<u64> = notes.iter().map(|n| n.feature_id).collect();
        for note in notes {
            let sketch = self.source_sketch(note.feature_id);
            if reported.contains(&note.feature_id)
                || reported.contains(&sketch)
                || (sketch != note.feature_id && warned.contains(&sketch))
            {
                continue;
            }
            let Some(u) = uses.iter().find(|u| {
                u.via != UseKind::Joint
                    && (u.feature_id == note.feature_id || u.feature_id == sketch)
            }) else {
                continue;
            };
            let named = published.datums.iter().find(|d| d.token == u.token);
            warnings.push(format!(
                "The linked design's ‘{}’ uses {} and may not follow it. SolidCraft warns: {}",
                note.feature,
                named.map_or(u.token.as_str(), |d| d.name.as_str()),
                note.error
            ));
        }
        for joint in strings(&reply["joint_errors"]) {
            effects.push(AssemblyEffect {
                feature: joint.clone(),
                feature_id: None,
                effect: EffectKind::JointUnsolved,
                datum: None,
                message: format!("Joint ‘{joint}’ would no longer solve"),
            });
        }
        // Features on faces no slot carries may follow another body after
        // the publish, whatever the dry run shows now.
        let mut named = BTreeSet::new();
        for u in unexported {
            if !named.insert(u.feature.clone()) {
                continue;
            }
            // The part the body is, as the sidecar names it: a package's
            // body is named by its package, not by its part.
            let part = match published.part_of(&u.body) {
                Some(p) => p.designator.clone(),
                None if u.body.is_empty() => "the board".to_owned(),
                None => format!("the board's ‘{}’", u.body),
            };
            effects.push(AssemblyEffect {
                feature: u.feature.clone(),
                feature_id: None,
                effect: EffectKind::UnexportedReference,
                datum: None,
                message: sparksmith_core::interface::findings::assembly_unexported_face(
                    &format!("‘{}’", u.feature),
                    &part,
                    Vec::new(),
                )
                .message,
            });
        }
        // Resolve the owning feature of each body locally: when an assembly's
        // timeline exceeds upstream Solidcraft's global MAX_DEPTH (400), face
        // names fall back to `<body>:face:<k>` without an `F<id>:` prefix.
        let mut body_owners: BTreeMap<String, u64> = BTreeMap::new();
        for f in self
            .native
            .session()
            .doc
            .features
            .iter()
            .filter(|f| !f.suppressed)
        {
            if !matches!(f.kind, FeatureKind::Sketch { .. }) {
                body_owners.insert(f.name.clone(), f.id);
            }
            for b in &f.body_names {
                body_owners.insert(b.clone(), f.id);
            }
        }
        // A feature moved when one of its faces left its plane (or, not
        // being a plane, moved at all); a face that only slid within its
        // plane (a wall face around a moved hole) does not count, but its
        // shift still says how far the feature went.
        let mut shifted: BTreeMap<u64, ([f64; 3], bool)> = BTreeMap::new();
        self.visit_own_faces(link, |body, faces| {
            let Some(previous) = before.remove(body) else {
                return;
            };
            let fallback_feature = body_owners.get(body).copied();
            for face in faces {
                let Some((center, normal)) = previous.get(&face.name) else {
                    continue;
                };
                let Some(feature) = feature_of(&face.name).or(fallback_feature) else {
                    continue;
                };
                let d = [
                    face.centroid[0] - center[0],
                    face.centroid[1] - center[1],
                    face.centroid[2] - center[2],
                ];
                if d.iter().all(|v| v.abs() <= MOVED_MM) {
                    continue;
                }
                let left = normal
                    .is_none_or(|n| (n[0] * d[0] + n[1] * d[1] + n[2] * d[2]).abs() > MOVED_MM);
                let entry = shifted.entry(feature).or_insert((d, false));
                if d.iter().map(|v| v.abs()).sum::<f64>() > entry.0.iter().map(|v| v.abs()).sum() {
                    entry.0 = d;
                }
                entry.1 |= left;
            }
        })?;
        let moved: BTreeMap<u64, [f64; 3]> = shifted
            .into_iter()
            .filter(|(_, (_, left))| *left)
            .map(|(f, (d, _))| (f, d))
            .collect();
        for (feature, d) in moved {
            let name = self
                .feature_name(feature)
                .unwrap_or_else(|| format!("F{feature}"));
            if reported.contains(&feature) {
                continue;
            }
            let sketch = self.source_sketch(feature);
            let used = uses.iter().find(|u| {
                u.via != UseKind::Joint && (u.feature_id == sketch || u.feature_id == feature)
            });
            let named = used.and_then(|u| published.datums.iter().find(|d| d.token == u.token));
            let message = match (used, named) {
                (_, Some(datum)) => format!(
                    "The linked design's ‘{name}’ follows {}: it moves {}",
                    datum.name,
                    offset_words(d)
                ),
                (Some(u), None) => format!(
                    "The linked design's ‘{name}’ follows {}: it moves {}",
                    u.token,
                    offset_words(d)
                ),
                (None, None) => format!("The linked design's ‘{name}’ moves {}", offset_words(d)),
            };
            effects.push(AssemblyEffect {
                feature: name,
                feature_id: Some(feature),
                effect: EffectKind::Moves,
                datum: named.map(|d| d.id),
                message,
            });
        }
        Ok((effects, warnings))
    }

    /// Sample non-board solid bodies from this linked design into a board-frame
    /// [`ClearanceEnvelope`] on a deterministic grid covering `[board_min, board_max]`.
    ///
    /// Clearances are measured upward from `top_z_mm` (`+Z`) and downward from
    /// `bottom_z_mm` (`-Z`, stored as non-negative distances). Any non-board
    /// solid penetrating the seating plane produces `0` clearance.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_clearance(
        &self,
        link: &BoardLink,
        board_min: [f64; 2],
        board_max: [f64; 2],
        top_z_mm: f64,
        bottom_z_mm: f64,
        source_sha256: Option<ContentHash>,
        step_mm: Option<f64>,
    ) -> Result<ClearanceEnvelope> {
        let lo = [
            board_min[0].min(board_max[0]),
            board_min[1].min(board_max[1]),
        ];
        let hi = [
            board_min[0].max(board_max[0]),
            board_min[1].max(board_max[1]),
        ];
        let width = hi[0] - lo[0];
        let height = hi[1] - lo[1];
        if !width.is_finite()
            || !height.is_finite()
            || !top_z_mm.is_finite()
            || !bottom_z_mm.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return Err(Error::Invalid(
                "clearance sampling requires a finite, non-empty board rectangle".into(),
            ));
        }

        let (step_mm, cols, rows) =
            choose_clearance_grid(width, height, step_mm.unwrap_or(DEFAULT_CLEARANCE_STEP_MM));
        let origin = PointNm::from_mm_f64_rounded(lo)
            .map_err(|e| Error::Invalid(format!("clearance origin out of range: {e}")))?;
        let step_nm = Nm::from_mm_f64_rounded(step_mm)
            .map_err(|e| Error::Invalid(format!("clearance step out of range: {e}")))?;
        let ox = origin.x_nm.to_mm_f64();
        let oy = origin.y_nm.to_mm_f64();
        let step = step_nm.to_mm_f64();
        let cols_us = usize::try_from(cols)
            .map_err(|_| Error::Invalid("clearance grid columns overflow".into()))?;
        let rows_us = usize::try_from(rows)
            .map_err(|_| Error::Invalid("clearance grid rows overflow".into()))?;
        let count = cols_us
            .checked_mul(rows_us)
            .filter(|&n| n <= MAX_CLEARANCE_CELLS)
            .ok_or_else(|| Error::Invalid("clearance grid exceeds cell limit".into()))?;

        let mut top_mm: Vec<Option<f64>> = vec![None; count];
        let mut bottom_mm: Vec<Option<f64>> = vec![None; count];

        let state = self.native.world_state()?;
        let grid_x_end = ox + cols as f64 * step;
        let grid_y_end = oy + rows as f64 * step;

        for body in &state.bodies {
            if link.owns_component(body.component) {
                continue;
            }
            let mesh = body.mesh();
            if mesh.triangles.is_empty() {
                continue;
            }
            let mut up_parity = vec![0u32; count];
            let mut down_parity = vec![0u32; count];

            for tri in &mesh.triangles {
                let Some([p0, p1, p2]) = mesh.tri(tri) else {
                    continue;
                };
                let a = link.to_board.apply([p0.x, p0.y, p0.z]);
                let b = link.to_board.apply([p1.x, p1.y, p1.z]);
                let c = link.to_board.apply([p2.x, p2.y, p2.z]);

                let tx0 = a[0].min(b[0]).min(c[0]);
                let tx1 = a[0].max(b[0]).max(c[0]);
                let ty0 = a[1].min(b[1]).min(c[1]);
                let ty1 = a[1].max(b[1]).max(c[1]);
                if tx1 < ox || tx0 > grid_x_end || ty1 < oy || ty0 > grid_y_end {
                    continue;
                }

                let c0 =
                    (((tx0 - ox) / step).floor() as isize).clamp(0, cols_us as isize - 1) as usize;
                let c1 =
                    (((tx1 - ox) / step).floor() as isize).clamp(0, cols_us as isize - 1) as usize;
                let r0 =
                    (((ty0 - oy) / step).floor() as isize).clamp(0, rows_us as isize - 1) as usize;
                let r1 =
                    (((ty1 - oy) / step).floor() as isize).clamp(0, rows_us as isize - 1) as usize;

                let inset = step * 0.1;
                for row in r0..=r1 {
                    let y0 = oy + row as f64 * step;
                    let y1 = y0 + step;
                    let cy = y0 + 0.5 * step;
                    let py_parity = cy + 2.91e-5 * step;
                    for col in c0..=c1 {
                        let idx = row * cols_us + col;
                        let x0 = ox + col as f64 * step;
                        let x1 = x0 + step;
                        let cx = x0 + 0.5 * step;
                        let px_parity = cx + 1.37e-5 * step;

                        if let Some(z) = triangle_z_at_xy(a, b, c, px_parity, py_parity) {
                            if z > top_z_mm + CLEARANCE_EPS_MM {
                                up_parity[idx] = up_parity[idx].saturating_add(1);
                            }
                            if z < bottom_z_mm - CLEARANCE_EPS_MM {
                                down_parity[idx] = down_parity[idx].saturating_add(1);
                            }
                        }

                        let sample_pts = [
                            [cx, cy],
                            [x0 + inset, y0 + inset],
                            [x1 - inset, y0 + inset],
                            [x1 - inset, y1 - inset],
                            [x0 + inset, y1 - inset],
                        ];
                        for [px, py] in sample_pts {
                            if let Some(z) = triangle_z_at_xy(a, b, c, px, py) {
                                record_z_hit(
                                    z,
                                    top_z_mm,
                                    bottom_z_mm,
                                    &mut top_mm[idx],
                                    &mut bottom_mm[idx],
                                );
                            }
                        }

                        // Catch small ribs/bosses whose vertices sit strictly
                        // inside the cell interior.
                        for v in [a, b, c] {
                            if v[0] > x0 + CLEARANCE_EPS_MM
                                && v[0] < x1 - CLEARANCE_EPS_MM
                                && v[1] > y0 + CLEARANCE_EPS_MM
                                && v[1] < y1 - CLEARANCE_EPS_MM
                            {
                                record_z_hit(
                                    v[2],
                                    top_z_mm,
                                    bottom_z_mm,
                                    &mut top_mm[idx],
                                    &mut bottom_mm[idx],
                                );
                            }
                        }

                        // Catch narrow diagonal ribs whose edges cross the inset
                        // cell box without hitting the 5 sample points.
                        let ibox = [x0 + inset, y0 + inset, x1 - inset, y1 - inset];
                        for (u, v) in [(a, b), (b, c), (c, a)] {
                            if let Some((t0, t1)) = clip_segment_xy(u, v, ibox) {
                                let z0 = u[2] + (v[2] - u[2]) * t0;
                                let z1 = u[2] + (v[2] - u[2]) * t1;
                                record_z_hit(
                                    z0,
                                    top_z_mm,
                                    bottom_z_mm,
                                    &mut top_mm[idx],
                                    &mut bottom_mm[idx],
                                );
                                record_z_hit(
                                    z1,
                                    top_z_mm,
                                    bottom_z_mm,
                                    &mut top_mm[idx],
                                    &mut bottom_mm[idx],
                                );
                            }
                        }
                    }
                }
            }

            for idx in 0..count {
                if up_parity[idx] % 2 == 1 {
                    top_mm[idx] = Some(0.0);
                }
                if down_parity[idx] % 2 == 1 {
                    bottom_mm[idx] = Some(0.0);
                }
            }
        }

        let to_nm_vec = |vals: Vec<Option<f64>>| -> Result<Vec<Option<Nm>>> {
            vals.into_iter()
                .map(|opt| match opt {
                    Some(v) => Nm::from_mm_f64_rounded(v.max(0.0))
                        .map(Some)
                        .map_err(|e| Error::Invalid(format!("clearance value out of range: {e}"))),
                    None => Ok(None),
                })
                .collect()
        };

        Ok(ClearanceEnvelope {
            source_sha256,
            grid: ClearanceGrid {
                origin,
                step_nm,
                cols,
                rows,
                top_nm: to_nm_vec(top_mm)?,
                bottom_nm: to_nm_vec(bottom_mm)?,
            },
        })
    }

    /// Refresh the board's [`ClearanceEnvelope`] when missing, stale relative
    /// to `current_sha256`, or no longer covering `[board_min, board_max]`.
    /// Returns the refreshed envelope and whether it changed from `existing`.
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_clearance(
        &self,
        link: &BoardLink,
        board_min: [f64; 2],
        board_max: [f64; 2],
        top_z_mm: f64,
        bottom_z_mm: f64,
        current_sha256: ContentHash,
        existing: Option<&ClearanceEnvelope>,
    ) -> Result<(ClearanceEnvelope, bool)> {
        if let Some(prev) = existing
            && prev.is_valid()
            && !prev.is_stale(current_sha256)
            && grid_covers_board(&prev.grid, board_min, board_max)
        {
            return Ok((prev.clone(), false));
        }
        let sampled = self.sample_clearance(
            link,
            board_min,
            board_max,
            top_z_mm,
            bottom_z_mm,
            Some(current_sha256),
            None,
        )?;
        let changed = existing != Some(&sampled);
        Ok((sampled, changed))
    }
}

/// Choose a deterministic step and grid dimensions `(step_mm, cols, rows)`
/// staying within [`MAX_CLEARANCE_DIM`] and [`MAX_CLEARANCE_CELLS`].
fn choose_clearance_grid(width: f64, height: f64, requested_step_mm: f64) -> (f64, u32, u32) {
    let mut step = if requested_step_mm.is_finite() {
        requested_step_mm.max(MIN_CLEARANCE_STEP_MM)
    } else {
        DEFAULT_CLEARANCE_STEP_MM
    };
    let min_dim_step = (width.max(height)) / f64::from(MAX_CLEARANCE_DIM);
    let min_cell_step = ((width * height) / MAX_CLEARANCE_CELLS as f64).sqrt();
    if step < min_dim_step || step < min_cell_step {
        step = (min_dim_step.max(min_cell_step) * 2.0).ceil() / 2.0;
    }
    loop {
        let cols = ((width / step).ceil().max(1.0) as u32).min(MAX_CLEARANCE_DIM);
        let rows = ((height / step).ceil().max(1.0) as u32).min(MAX_CLEARANCE_DIM);
        let covers_x = f64::from(cols) * step + CLEARANCE_EPS_MM >= width;
        let covers_y = f64::from(rows) * step + CLEARANCE_EPS_MM >= height;
        let cells_ok = (cols as usize).saturating_mul(rows as usize) <= MAX_CLEARANCE_CELLS;
        if covers_x && covers_y && cells_ok {
            return (step, cols, rows);
        }
        step = ((step * 1.25) * 2.0).ceil() / 2.0;
    }
}

fn grid_covers_board(grid: &ClearanceGrid, board_min: [f64; 2], board_max: [f64; 2]) -> bool {
    let lo = [
        board_min[0].min(board_max[0]),
        board_min[1].min(board_max[1]),
    ];
    let hi = [
        board_min[0].max(board_max[0]),
        board_min[1].max(board_max[1]),
    ];
    let ox = grid.origin.x_nm.to_mm_f64();
    let oy = grid.origin.y_nm.to_mm_f64();
    let step = grid.step_nm.to_mm_f64();
    let gx1 = ox + f64::from(grid.cols) * step;
    let gy1 = oy + f64::from(grid.rows) * step;
    ox <= lo[0] + CLEARANCE_EPS_MM
        && oy <= lo[1] + CLEARANCE_EPS_MM
        && gx1 >= hi[0] - CLEARANCE_EPS_MM
        && gy1 >= hi[1] - CLEARANCE_EPS_MM
}

/// Evaluate exact `z` on triangle `(a, b, c)` at `(px, py)` when the triangle
/// has non-degenerate XY area and `(px, py)` falls inside or on its boundary.
fn triangle_z_at_xy(a: [f64; 3], b: [f64; 3], c: [f64; 3], px: f64, py: f64) -> Option<f64> {
    let v0x = b[0] - a[0];
    let v0y = b[1] - a[1];
    let v1x = c[0] - a[0];
    let v1y = c[1] - a[1];
    let denom = v0x * v1y - v1x * v0y;
    if denom.abs() <= 1e-12 {
        return None;
    }
    let rx = px - a[0];
    let ry = py - a[1];
    let inv = 1.0 / denom;
    let v = (rx * v1y - v1x * ry) * inv;
    let w = (v0x * ry - rx * v0y) * inv;
    let u = 1.0 - v - w;
    let tol = -1e-9;
    if u >= tol && v >= tol && w >= tol {
        Some(u * a[2] + v * b[2] + w * c[2])
    } else {
        None
    }
}

/// Liang-Barsky clip of 2D segment `(u.xy, v.xy)` against `[x0, y0, x1, y1]`.
fn clip_segment_xy(u: [f64; 3], v: [f64; 3], rect: [f64; 4]) -> Option<(f64, f64)> {
    let dx = v[0] - u[0];
    let dy = v[1] - u[1];
    let mut t0 = 0.0_f64;
    let mut t1 = 1.0_f64;
    let checks = [
        (-dx, u[0] - rect[0]),
        (dx, rect[2] - u[0]),
        (-dy, u[1] - rect[1]),
        (dy, rect[3] - u[1]),
    ];
    for (p, q) in checks {
        if p.abs() <= 1e-12 {
            if q < 0.0 {
                return None;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > t1 {
                    return None;
                }
                if r > t0 {
                    t0 = r;
                }
            } else {
                if r < t0 {
                    return None;
                }
                if r < t1 {
                    t1 = r;
                }
            }
        }
    }
    (t0 <= t1).then_some((t0, t1))
}

fn record_z_hit(
    z: f64,
    top_z_mm: f64,
    bottom_z_mm: f64,
    top_clear: &mut Option<f64>,
    bottom_clear: &mut Option<f64>,
) {
    if !z.is_finite() {
        return;
    }
    if z >= top_z_mm - CLEARANCE_EPS_MM {
        let d = (z - top_z_mm).max(0.0);
        *top_clear = Some(top_clear.map_or(d, |prev| prev.min(d)));
    }
    if z <= bottom_z_mm + CLEARANCE_EPS_MM {
        let d = (bottom_z_mm - z).max(0.0);
        *bottom_clear = Some(bottom_clear.map_or(d, |prev| prev.min(d)));
    }
}

fn constraint_word(rule: Constraint) -> &'static str {
    match rule {
        Constraint::Distance => "Distance",
        Constraint::Mate => "Mate",
        Constraint::Flush => "Flush",
        _ => "Assembly",
    }
}

fn parse_mm_literal(expr: &str) -> Option<f64> {
    let trimmed = expr.trim();
    let num = trimmed
        .strip_suffix("mm")
        .or_else(|| trimmed.strip_suffix("MM"))
        .unwrap_or(trimmed)
        .trim();
    num.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// The body a sketch link names.
fn link_body(source: &LinkSource) -> Option<&str> {
    match source {
        LinkSource::Face { body, .. }
        | LinkSource::Edge { body, .. }
        | LinkSource::Vertex { body, .. }
        | LinkSource::Body { body } => Some(body.as_str()),
        _ => None,
    }
}

/// A feature that would fail, in the user's words: the datum it uses and
/// why.
fn failure(
    u: &Use,
    feature: &str,
    feature_id: Option<u64>,
    error: &str,
    published: &Sidecar,
    candidate: &Sidecar,
) -> AssemblyEffect {
    let named = published.datums.iter().find(|d| d.token == u.token);
    let name = named.map_or_else(|| u.token.clone(), |d| d.name.clone());
    let gone = !candidate.datums.iter().any(|d| d.token == u.token);
    let message = if gone {
        format!(
            "The linked design's ‘{}’ uses {name}, which this publish removes, so it would fail",
            feature
        )
    } else {
        format!(
            "The linked design's ‘{}’ uses {name} and would fail: {error}",
            feature
        )
    };
    AssemblyEffect {
        feature: feature.to_owned(),
        feature_id,
        effect: EffectKind::Fails,
        datum: named.map(|d| d.id),
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_named_features_enter_failure_by_native_id() {
        let note = |id| FeatureNote {
            feature_id: id,
            feature: "Opening".into(),
            error: "projection failed".into(),
        };
        let previous = vec![note(17)];
        let failures = new_feature_errors(previous, vec![note(17), note(23), note(23), note(31)]);
        assert_eq!(failures, [note(23), note(31)]);
    }

    #[test]
    fn linked_design_low_ceiling_clearance_triggers_and_clears_eval_height() -> Result<()> {
        use sparksmith_core::model::assembly_link::{AssemblyLink, BoardSide};
        use sparksmith_core::model::floorplan::RoughPosition;
        use sparksmith_core::plan::notes::{NoteKind, NoteStatus, eval_height};
        use sparksmith_core::units::{Angle, Nm, PointNm};
        use sparksmith_core::{CopperLayer, Engine, Layer};

        let mut project = Engine::demo()
            .map_err(|e| Error::Invalid(e.to_string()))?
            .project()
            .clone();
        let board_bounds = project.board().bounds();
        let top_z = project
            .stackup
            .copper_span(CopperLayer::Top)
            .map(|(_, hi)| hi)
            .unwrap_or_else(|| project.stackup.laminate_mm());
        let bottom_z = project
            .stackup
            .copper_span(CopperLayer::Bottom)
            .map(|(lo, _)| lo)
            .unwrap_or(0.0);

        // Pick a demo instance with a known package height.
        let (inst_id, part_h) = project
            .instances
            .iter()
            .find_map(|inst| {
                let res = sparksmith_core::instances::resolve(&project.library, inst).ok()?;
                let h = res.physical?.package.definition.envelope()[2];
                (h.is_finite() && h > 0.0).then_some((inst.id, h))
            })
            .ok_or_else(|| Error::Verification("demo has an instance with height".into()))?;

        // Create a linked design containing a low-ceiling solid above the left
        // half of the board, positioned strictly lower than `part_h` above `top_z`.
        let mut design = LinkedDesign::new("ShroudClearanceTest")?;
        let mid_x = 0.5 * (board_bounds.min[0] + board_bounds.max[0]);
        let ceiling_clearance = (part_h * 0.5).max(0.15);
        let ceiling_z = top_z + ceiling_clearance;
        design.solid_box(
            "LowCeiling",
            [board_bounds.min[0], board_bounds.min[1], ceiling_z],
            [
                mid_x - board_bounds.min[0],
                board_bounds.max[1] - board_bounds.min[1],
                2.0,
            ],
        )?;

        // Board sits in world frame at identity in a distinct component id so
        // `LowCeiling` (component 0) is treated as a non-board solid.
        let board_link = BoardLink {
            component: 999,
            occurrence: 999,
            name: "Board".into(),
            feature: 999,
            to_board: Transform3::IDENTITY,
            bodies: Vec::new(),
            file_sha256: None,
            tree_components: BTreeSet::new(),
            tree_occurrences: BTreeSet::new(),
            flexible: false,
            link_parameters: BTreeMap::new(),
        };

        let hash_v1 = ContentHash([11; 32]);
        let (envelope_v1, changed_v1) = design.refresh_clearance(
            &board_link,
            board_bounds.min,
            board_bounds.max,
            top_z,
            bottom_z,
            hash_v1,
            None,
        )?;
        assert!(changed_v1);
        assert!(envelope_v1.is_valid());
        assert!(!envelope_v1.is_stale(hash_v1));

        // Same hash -> refresh reports unchanged without rebuilding.
        let (_, changed_same) = design.refresh_clearance(
            &board_link,
            board_bounds.min,
            board_bounds.max,
            top_z,
            bottom_z,
            hash_v1,
            Some(&envelope_v1),
        )?;
        assert!(!changed_same);

        // Verify left half sees the low ceiling and right half is unobstructed.
        let left_x = board_bounds.min[0] + 0.25 * (board_bounds.max[0] - board_bounds.min[0]);
        let right_x = board_bounds.min[0] + 0.75 * (board_bounds.max[0] - board_bounds.min[0]);
        let mid_y = 0.5 * (board_bounds.min[1] + board_bounds.max[1]);
        let left_pt = PointNm::from_mm_f64_rounded([left_x, mid_y])
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let right_pt = PointNm::from_mm_f64_rounded([right_x, mid_y])
            .map_err(|e| Error::Invalid(e.to_string()))?;
        let left_avail = envelope_v1
            .min_clearance_in_rect_nm(BoardSide::Top, left_pt, left_pt)
            .ok_or_else(|| Error::Verification("left half should report low ceiling".into()))?;
        assert!(
            (left_avail.to_mm_f64() - ceiling_clearance).abs() < 0.02,
            "expected ~{ceiling_clearance} mm clearance, got {} mm",
            left_avail.to_mm_f64()
        );
        assert_eq!(
            envelope_v1.min_clearance_in_rect_nm(BoardSide::Top, right_pt, right_pt),
            None
        );

        // Attach the sampled clearance envelope to the project's assembly links.
        let link_id = project
            .allocate_assembly_link()
            .map_err(|e| Error::Verification(e.to_string()))?;
        project.assembly_links.push(AssemblyLink {
            id: link_id,
            label: "Shroud".into(),
            assembly_hint: "shroud.solidcraft".into(),
            design_hint: "board.solidcraft".into(),
            component: "Board".into(),
            file_sha256: hash_v1,
            board_revision: None,
            references: Vec::new(),
            bindings: Vec::new(),
            consumers: Vec::new(),
            board_sha256: None,
            unexported: Vec::new(),
            cycles: Vec::new(),
            agreed: Vec::new(),
            clearance: Some(envelope_v1.clone()),
            next_ref: 1,
        });

        // Tall part under the low ceiling -> eval_height emits Short violation.
        let rough_under = RoughPosition {
            instance: inst_id,
            position: left_pt,
            rotation_mdeg: Angle::ZERO,
            side: Layer::Top,
        };
        let note_under = eval_height(&project, &rough_under);
        assert_eq!(note_under.kind, NoteKind::Height);
        assert_eq!(note_under.status, NoteStatus::Short);
        assert!(note_under.reason.contains("exceeds"));

        // Move the part to the unobstructed right half -> violation clears immediately.
        let rough_clear = RoughPosition {
            position: right_pt,
            ..rough_under
        };
        let note_clear = eval_height(&project, &rough_clear);
        assert_eq!(note_clear.kind, NoteKind::Height);
        assert_eq!(note_clear.status, NoteStatus::Fits);

        // Add a bottom obstacle and change content hash -> stale detection refreshes clearance.
        design.solid_box(
            "BottomTray",
            [board_bounds.min[0], board_bounds.min[1], bottom_z - 5.0],
            [
                board_bounds.max[0] - board_bounds.min[0],
                board_bounds.max[1] - board_bounds.min[1],
                2.0,
            ],
        )?;
        let hash_v2 = ContentHash([22; 32]);
        assert!(envelope_v1.is_stale(hash_v2));
        let (envelope_v2, changed_v2) = design.refresh_clearance(
            &board_link,
            board_bounds.min,
            board_bounds.max,
            top_z,
            bottom_z,
            hash_v2,
            Some(&envelope_v1),
        )?;
        assert!(changed_v2);
        let bottom_avail = envelope_v2
            .min_clearance_in_rect_nm(BoardSide::Bottom, right_pt, right_pt)
            .ok_or_else(|| Error::Verification("bottom tray clearance missing".into()))?;
        assert!(
            (bottom_avail.to_mm_f64() - 3.0).abs() < 0.02,
            "expected ~3.0 mm bottom clearance, got {} mm",
            bottom_avail.to_mm_f64()
        );
        let _ = Nm::ZERO;
        Ok(())
    }
}
