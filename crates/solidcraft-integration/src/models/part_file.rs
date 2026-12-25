//! Lean parts (docs/part-files.md): a package's 3D body is an
//! ordinary parametric Solidcraft design, a **part file**, built at the
//! package's literal parameter values through Solidcraft's engine.
//!
//! Sparksmith reads what it needs by convention over generic Solidcraft
//! features, and checks the conventions itself ([`evaluate`]'s findings):
//! the design origin is the footprint origin and z = 0 the seating plane;
//! each body's appearance is named after a Sparksmith material
//! ([`material_of`]); a construction plane `marking-<name>` with the length
//! parameters `marking_<name>_u` and `marking_<name>_v` is a marking
//! surface, and a construction axis `marking-<name>` with the lengths
//! `marking_<name>_r` and `marking_<name>_l` (and optionally
//! `marking_<name>_from`) a cylindrical one (a radial
//! capacitor's sleeve, [`marking_cylinder`]); a construction point `pin1`
//! marks pin 1.
//!
//! Package datums (slice B2, docs/architecture/board-interface.md) are
//! declared the same way ([`DATUM_CONVENTION`]): a construction plane
//! `opening` or `opening-<suffix>` is the datum `opening` or
//! `opening_<suffix>`, a rectangle in the plane sized by the lengths
//! `<datum>_u` (along the plane's x) and `<datum>_v`, its corners rounded
//! by `<datum>_r` when given, swept `<datum>_depth` along the plane's
//! normal (a volume) when given, with the clearance `<datum>_clearance`
//! when given; the normal points out of the part, along the mating plug's
//! way in. A construction axis `axis` or `axis-<suffix>` is the datum
//! `axis` or `axis_<suffix>`, its diameter `<datum>_d` when given. Every
//! declared datum is marked external: it was declared for the linked design.
//!
//! [`insert`] adds an evaluated part's history to a board design as one
//! component definition, parameters prefixed, so the saved board stays
//! parametric. It uses only the pinned fork's public API (the spike's typed
//! insert, `tests/template_spike.rs`).
use super::{GeneratedBody, ModelDefinition, PARAMETER_PREFIX, look};
use crate::geom::prelude::*;
use crate::native::Native;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use solidcraft_engine::Session;
use solidcraft_engine::doc::construct::ConstructGeom;
use solidcraft_engine::doc::{Document, FeatureKind, ModelState, clone_expression};
use sparksmith_core::library::BodyRole;
use sparksmith_core::library::bundle::{MAX_ASSET_BYTES, asset_hash};
use sparksmith_core::library::datum::{
    DatumFrame, DatumName, DatumProfile, MAX_PACKAGE_DATUMS, PART_FILE_AXIS, PART_FILE_OPENING,
    PackageDatum, PackageDatumGeometry, PackageDatumOrigin, PackageDatumParams,
};
use sparksmith_core::library::marking::surface::{AnchorInfo, CylinderArea, SurfaceGeometry};
use sparksmith_core::library::model3d::MarkingArea;
use sparksmith_core::library::package_model::{
    LeadBody, MAX_PART_BODIES, MAX_PART_SURFACES, MAX_PART_VALUES, PartDerived, PartValue,
    part_parameter_name_ok,
};
use sparksmith_core::materials::MaterialId;
use sparksmith_core::units::Nm;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

/// Literal values by the part's own parameter names.
pub type PartValues = BTreeMap<String, PartValue>;

/// The prefix of a marking-surface construction plane.
pub const MARKING_PLANE: &str = "marking-";
/// The default marking area's plane.
pub const DEFAULT_MARKING: &str = "marking-top";
/// The pin-1 construction point.
pub const PIN1_POINT: &str = "pin1";
/// The datum convention in one line, for the check's description.
pub const DATUM_CONVENTION: &str = "package datums from opening-<name> construction planes \
    (sized by <datum>_u and <datum>_v, optional <datum>_r, <datum>_depth and \
    <datum>_clearance; the normal points out along the plug's way in) and axis-<name> \
    construction axes (optional diameter <datum>_d)";
/// The lowest geometry lies this close to z = 0, mm.
pub const SEATING_TOLERANCE_MM: f64 = 0.01;
/// Cold evaluation above this is advisory `part_file.slow`, ms (a target).
pub const SLOW_MS: f64 = 100.0;
/// Evaluated parts the cache keeps (a target bound: more than the distinct
/// parts of a large board, so building it again, opening it again or
/// tracing a reference evaluates none of them again; the named-design
/// cache keeps as many).
pub const CACHE_ENTRIES: usize = 256;
/// Failing features a finding names.
const NAMED_FAILURES: usize = 16;
/// Longest definition name (as for generated models).
const MAX_STEM: usize = 64;

/// One finding of the convention check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PartFinding {
    pub code: String,
    pub blocking: bool,
    pub message: String,
}

/// A user parameter of the part as evaluated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PartParameter {
    pub name: String,
    pub expression: String,
    /// `mm`, `deg` or empty.
    pub unit: String,
    /// The value in the parameter's own unit, when it evaluated.
    pub value: Option<f64>,
    /// Given by the request (a literal override).
    pub given: bool,
}

/// One body of the part.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PartBody {
    /// The body's name in the part file.
    pub name: String,
    /// The appearance name the file gives it.
    pub appearance: Option<String>,
    /// The Sparksmith material that name maps to.
    pub material: Option<MaterialId>,
    pub bounds_mm: [[f64; 3]; 2],
}

/// A part file evaluated at some values: everything a package, the check
/// and a board build need, and the evaluated source the insert clones.
#[derive(Clone)]
pub struct EvaluatedPart {
    /// `PartKey`: SHA-256 of the asset hash and the canonical values.
    pub key: [u8; 32],
    pub parameters: Vec<PartParameter>,
    pub bodies: Vec<PartBody>,
    /// Marking surfaces, the default (`marking-top`) first.
    pub surfaces: Vec<AnchorInfo>,
    pub pin1: Option<[f64; 3]>,
    /// Other named construction points.
    pub points: Vec<(String, [f64; 3])>,
    /// Package datums the part declares, model frame.
    pub datums: Vec<PackageDatum>,
    pub bounds_mm: [[f64; 3]; 2],
    pub findings: Vec<PartFinding>,
    /// Cold evaluation time of this parameter set, ms.
    pub evaluate_ms: f64,
    /// The source design with the values applied.
    source: Arc<Document>,
    /// Its evaluated bodies, with their persistent face names: what
    /// dimension references to the part's faces are traced on
    /// (`crate::board::model_refs`).
    state: Arc<ModelState>,
    /// Declared mid-mount depth below the board seating plane (`z = 0`), mm (0 when absent).
    mid_mount_depth_mm: f64,
}

impl std::fmt::Debug for EvaluatedPart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvaluatedPart")
            .field("key", &hex(&self.key))
            .field("bodies", &self.bodies.len())
            .field("surfaces", &self.surfaces.len())
            .field("findings", &self.findings)
            .finish_non_exhaustive()
    }
}

/// The check report agents, the CLI and the UI read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PartReport {
    pub key: String,
    pub parameters: Vec<PartParameter>,
    pub bodies: Vec<PartBody>,
    pub surfaces: Vec<AnchorInfo>,
    pub pin1: Option<[f64; 3]>,
    pub points: Vec<(String, [f64; 3])>,
    /// Package datums the part declares, model frame, millimetres.
    #[serde(default)]
    pub datums: Vec<PackageDatumParams>,
    pub bounds_mm: [[f64; 3]; 2],
    pub findings: Vec<PartFinding>,
    pub evaluate_ms: f64,
    /// The check passes: no blocking finding.
    pub ok: bool,
}

impl EvaluatedPart {
    /// Whether a finding blocks assignment and build.
    pub fn blocked(&self) -> bool {
        self.findings.iter().any(|f| f.blocking)
    }

    /// The report of this evaluation.
    pub fn report(&self) -> PartReport {
        PartReport {
            key: hex(&self.key),
            parameters: self.parameters.clone(),
            bodies: self.bodies.clone(),
            surfaces: self.surfaces.clone(),
            pin1: self.pin1,
            points: self.points.clone(),
            datums: self.datums.iter().cloned().map(Into::into).collect(),
            bounds_mm: self.bounds_mm,
            findings: self.findings.clone(),
            evaluate_ms: self.evaluate_ms,
            ok: !self.blocked(),
        }
    }

    /// The board definition name of this parameter set:
    /// `pkgp<first 12 hex of the key>`.
    pub fn stem(&self) -> String {
        format!("{PARAMETER_PREFIX}p{}", &hex(&self.key)[..12])
    }

    /// The evaluated bodies of the part, in the model frame.
    pub fn state(&self) -> &ModelState {
        &self.state
    }

    /// The first blocking finding as a refusal.
    pub fn refusal(&self) -> Option<Error> {
        self.findings
            .iter()
            .find(|f| f.blocking)
            .map(|f| Error::Invalid(format!("{}: {}", f.code, f.message)))
    }

    /// Declared mid-mount depth below the seating plane (`z = 0`), in mm (`0.0` when absent).
    pub fn mid_mount_depth_mm(&self) -> f64 {
        self.mid_mount_depth_mm
    }
}

/// What a package stores of an evaluation (rechecked by every build): the
/// bounds through the one crossing into stored nanometres.
pub fn derived(part: &EvaluatedPart) -> Result<PartDerived> {
    Ok(PartDerived {
        bounds_nm: sparksmith_core::library::model3d::bounds_nm(part.bounds_mm)
            .map_err(|e| Error::Invalid(format!("part_file.bounds: {e}")))?,
        bodies: u32::try_from(part.bodies.len()).unwrap_or(u32::MAX),
        surfaces: part.surfaces.clone(),
        datums: part.datums.clone(),
        leads: Vec::new(),
    })
}

/// Whether a build's evaluation still matches what a package stored:
/// body count equal, bounds and surfaces within the recheck tolerance.
pub fn matches(stored: &PartDerived, now: &PartDerived) -> bool {
    let tol = super::imported::RECHECK_TOLERANCE_MM;
    let close = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tol);
    let area = |s: &AnchorInfo| match s.geometry {
        SurfaceGeometry::Plane(a) => Some(a),
        SurfaceGeometry::Cylinder(_) => None,
    };
    // Datums compare in millimetres (directions unitless), every number
    // within the recheck tolerance.
    let datums = |d: &PartDerived| {
        d.datums
            .iter()
            .map(|d| serde_json::to_value(PackageDatumParams::from(d.clone())).ok())
            .collect::<Vec<_>>()
    };
    let (was, is) = (datums(stored), datums(now));
    stored.bodies == now.bodies
        && was.len() == is.len()
        && was
            .iter()
            .zip(&is)
            .all(|(a, b)| matches!((a, b), (Some(a), Some(b)) if same_json(a, b, tol)))
        && close(&stored.bounds().concat(), &now.bounds().concat())
        && stored.surfaces.len() == now.surfaces.len()
        && stored.surfaces.iter().zip(&now.surfaces).all(|(a, b)| {
            a.name == b.name
                && match (area(a), area(b)) {
                    (Some(x), Some(y)) => {
                        close(&x.origin(), &y.origin())
                            && close(&x.normal, &y.normal)
                            && close(&x.u_axis, &y.u_axis)
                            && close(&x.size(), &y.size())
                    }
                    _ => match (&a.geometry, &b.geometry) {
                        (SurfaceGeometry::Cylinder(x), SurfaceGeometry::Cylinder(y)) => {
                            close(&x.base(), &y.base())
                                && close(&x.axis, &y.axis)
                                && close(&x.zero, &y.zero)
                                && close(&[x.radius(), x.length()], &[y.radius(), y.length()])
                                && x.along_u == y.along_u
                        }
                        _ => false,
                    },
                }
        })
}

/// Two JSON values equal but for numbers, which agree within `tol`.
fn same_json(a: &serde_json::Value, b: &serde_json::Value, tol: f64) -> bool {
    use serde_json::Value as V;
    match (a, b) {
        (V::Number(x), V::Number(y)) => match (x.as_f64(), y.as_f64()) {
            (Some(x), Some(y)) => (x - y).abs() <= tol,
            _ => false,
        },
        (V::Array(x), V::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_json(x, y, tol))
        }
        (V::Object(x), V::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| same_json(v, w, tol)))
        }
        _ => a == b,
    }
}

/// The Sparksmith material an appearance name means: a [`MaterialId`] in
/// kebab case (`nickel-silver`), case and `-`, `_` or space not told
/// apart. This is the one place a part's looks map, so a future material
/// graph named the same way maps the same way.
pub fn material_of(appearance: &str) -> Option<MaterialId> {
    let trimmed = appearance.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let key: String = trimmed
        .chars()
        .map(|c| match c {
            '-' | ' ' => '_',
            c => c.to_ascii_lowercase(),
        })
        .collect();
    serde_json::from_value(serde_json::Value::String(key)).ok()
}

/// Whether `name` explicitly names a mechanical board-retention feature
/// (locating peg, snap-in clip, mounting boss, alignment post, bushing, or
/// shell stake) that legitimately extends below the `z = 0` seating plane
/// into a board hole.
pub fn is_retention_feature_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.trim_end_matches(|c: char| c.is_ascii_digit()))
        .filter(|t| !t.is_empty())
        .collect();
    let has_token = tokens.iter().any(|&t| {
        matches!(
            t,
            "peg"
                | "pegs"
                | "clip"
                | "clips"
                | "boss"
                | "bosses"
                | "post"
                | "posts"
                | "locating"
                | "snap"
                | "snaps"
                | "bushing"
                | "bushings"
                | "stake"
                | "stakes"
        )
    });
    let has_pin_loc = tokens.windows(2).any(|w| w[0] == "pin" && w[1] == "loc");
    has_token || has_pin_loc
}

/// Like [`seated_bottom`], also returning the body name(s) that produced the
/// lowest `z` (for enriched seating diagnostics).
fn seated_bottom_with_name(bodies: &[PartBody]) -> Option<(f64, Vec<&str>)> {
    if bodies.is_empty() {
        return None;
    }
    let considered: Vec<(f64, &str)> = bodies
        .iter()
        .filter(|b| {
            role_of(b.material) == BodyRole::Termination || !is_retention_feature_name(&b.name)
        })
        .map(|b| {
            let bottom = b.bounds_mm[0][2];
            let effective = if role_of(b.material) == BodyRole::Termination {
                bottom.max(0.0)
            } else {
                bottom
            };
            (effective, b.name.as_str())
        })
        .collect();
    let entries: Vec<(f64, &str)> = if considered.is_empty() {
        bodies
            .iter()
            .map(|b| (b.bounds_mm[0][2], b.name.as_str()))
            .collect()
    } else {
        considered
    };
    let low = entries.iter().map(|(z, _)| *z).reduce(f64::min)?;
    let names: Vec<&str> = entries
        .iter()
        .filter(|(z, _)| (*z - low).abs() <= 1e-6)
        .map(|(_, name)| *name)
        .collect();
    Some((low, names))
}

/// The bottom of the part as it sits on the board: the lowest body, a
/// lead counting from the seating plane at the lowest (since a lead of a
/// lead material may reach below it, as a through-hole post or wire does),
/// and explicitly named mechanical board-retention features (pegs, clips,
/// bosses, locating posts, bushings, stakes) excluded from the seating-plane
/// minimum provided at least one non-retention body exists. `None` without
/// bodies.
pub fn seated_bottom(bodies: &[PartBody]) -> Option<f64> {
    seated_bottom_with_name(bodies).map(|(low, _)| low)
}

/// A part-file body's role, from its material: a body plated or made in a
/// lead finish (gold, tin, solder, nickel, copper alloys, brass) is a
/// termination, drawn and listed as a lead; clear or diffuse silicone is a
/// lens and a resistor overcoat `other`, as the generated chip models give
/// them; every other body (mould, ceramic, board, a nickel-silver or
/// aluminium can) is the body. Display only: terminals and pads stay the
/// package's.
pub fn role_of(material: Option<MaterialId>) -> BodyRole {
    use MaterialId as M;
    match material {
        Some(
            M::Gold
            | M::TinMatte
            | M::TinBright
            | M::SolderSac
            | M::Nickel
            | M::CopperAlloy
            | M::PhosphorBronze
            | M::Brass,
        ) => BodyRole::Termination,
        // A clear or diffuse encapsulant over an emitter, and a resistor's
        // overcoat on its body, as the generated models give them.
        Some(M::SiliconeClear | M::SiliconeDiffuse) => BodyRole::Lens,
        Some(M::ResistorOvercoat) => BodyRole::Other,
        // A polarity band or other mark made as a body.
        Some(
            M::EpoxyLaserMarked
            | M::MetalLaserMarked
            | M::MarkingInkWhite
            | M::MarkingInkBlack
            | M::PadPrintInk,
        ) => BodyRole::Marking,
        _ => BodyRole::Body,
    }
}

/// The appearance name a part file gives a material's bodies.
pub fn appearance_name(material: MaterialId) -> String {
    serde_json::to_value(material)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', "-")))
        .unwrap_or_default()
}

/// The material table a part file's appearances name, for the check.
pub fn materials() -> Vec<(String, MaterialId)> {
    MaterialId::ALL
        .into_iter()
        .map(|m| (appearance_name(m), m))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// `PartKey` of `bytes` at `values`.
pub fn key(bytes: &[u8], values: &PartValues) -> Result<[u8; 32]> {
    let mut input = asset_hash(bytes).0.to_vec();
    input.extend(serde_json::to_vec(values)?);
    Ok(asset_hash(&input).0)
}

/// The process-wide cache of evaluated parts, least recently used last.
struct Cache {
    entries: VecDeque<Arc<EvaluatedPart>>,
    hits: u64,
    evaluations: u64,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(Cache {
            entries: VecDeque::new(),
            hits: 0,
            evaluations: 0,
        })
    })
}

/// (cache hits, evaluations) so far, process-wide.
pub fn cache_counts() -> (u64, u64) {
    cache().lock().map_or((0, 0), |c| (c.hits, c.evaluations))
}

/// A generator's integer `values` typed by the part file's own units
/// (`as_is`, the file evaluated without values): nanometres for a length
/// parameter, millidegrees for an angle, the count for a unitless one.
/// Refused, in a sentence naming the value, when one is not a whole
/// number, names no parameter of the file or does not fit its unit.
pub fn generator_values(
    as_is: &EvaluatedPart,
    values: &sparksmith_generators::abi::v1::Params,
) -> std::result::Result<PartValues, String> {
    use sparksmith_generators::abi::v1::ParamValue;
    let mut out = PartValues::new();
    for (name, value) in values {
        let ParamValue::Int(int) = value else {
            return Err(format!(
                "the generator gives the part file's \"{name}\" a value that is not a whole number"
            ));
        };
        let parameter = as_is
            .parameters
            .iter()
            .find(|p| &p.name == name)
            .ok_or_else(|| {
                format!(
                    "the generator gives a value to \"{name}\", which its part file does not have"
                )
            })?;
        let value = match parameter.unit.as_str() {
            "mm" => PartValue::Nm(Nm::new(*int).map_err(|e| format!("\"{name}\": {e}"))?.get()),
            "deg" => PartValue::Mdeg(*int),
            "" => PartValue::Count(
                u32::try_from(*int)
                    .map_err(|_| format!("\"{name}\" is a count; {int} is not one"))?,
            ),
            other => {
                return Err(format!(
                    "the part file's \"{name}\" is in {other}, which a generator cannot set"
                ));
            }
        };
        out.insert(name.clone(), value);
    }
    Ok(out)
}

/// Evaluate `bytes` at `values`, from the cache when this key was
/// evaluated before. Refuses an unreadable or oversized file, a malformed
/// value and a value that names no user parameter or has the wrong unit;
/// every other problem is a finding of the result.
pub fn evaluate(bytes: &[u8], values: &PartValues) -> Result<Arc<EvaluatedPart>> {
    check_request(bytes, values)?;
    let key = key(bytes, values)?;
    if let Ok(mut c) = cache().lock()
        && let Some(at) = c.entries.iter().position(|e| e.key == key)
        && let Some(hit) = c.entries.remove(at)
    {
        c.hits += 1;
        c.entries.push_front(Arc::clone(&hit));
        return Ok(hit);
    }
    let part = Arc::new(evaluate_now(bytes, values, key)?);
    if let Ok(mut c) = cache().lock() {
        c.evaluations += 1;
        c.entries.push_front(Arc::clone(&part));
        c.entries.truncate(CACHE_ENTRIES);
    }
    Ok(part)
}

fn check_request(bytes: &[u8], values: &PartValues) -> Result<()> {
    if bytes.is_empty() {
        return Err(Error::Invalid(
            "part_file.read: the part file is empty".into(),
        ));
    }
    if bytes.len() > MAX_ASSET_BYTES {
        return Err(Error::Invalid(format!(
            "part_file.read: the part file has {} bytes; a part file has at most {MAX_ASSET_BYTES}",
            bytes.len()
        )));
    }
    if values.len() > MAX_PART_VALUES {
        return Err(Error::Invalid(format!(
            "part_file.value: at most {MAX_PART_VALUES} values"
        )));
    }
    for (name, value) in values {
        if !part_parameter_name_ok(name) {
            return Err(Error::Invalid(format!(
                "part_file.value: ‘{}’ is not a parameter name",
                name.chars().take(80).collect::<String>()
            )));
        }
        if !value.finite() {
            return Err(Error::Invalid(format!(
                "part_file.value: the value of {name} must be finite and within ±10000"
            )));
        }
    }
    Ok(())
}

fn finding(code: &str, blocking: bool, message: String) -> PartFinding {
    PartFinding {
        code: code.into(),
        blocking,
        message,
    }
}

fn arr(v: crate::geom::Vec3) -> [f64; 3] {
    [v.x, v.y, v.z]
}

fn evaluate_now(bytes: &[u8], values: &PartValues, key: [u8; 32]) -> Result<EvaluatedPart> {
    let mut doc = solidcraft_engine::io::read_design(bytes)
        .map_err(|e| Error::Invalid(format!("part_file.read: {e}")))?;
    // The values, as literal expressions of user parameters.
    for (name, value) in values {
        let Some(param) = doc.params.iter_mut().find(|p| &p.name == name && !p.model) else {
            return Err(Error::Invalid(format!(
                "part_file.value: the part file has no user parameter {name}"
            )));
        };
        if param.unit != value.unit() {
            return Err(Error::Invalid(format!(
                "part_file.value: {name} is in ‘{}’; the value is in ‘{}’",
                param.unit,
                value.unit()
            )));
        }
        param.expr = value.expression();
    }
    #[cfg(not(target_arch = "wasm32"))]
    let clock = std::time::Instant::now();
    crate::ensure_engine_commands();
    let session = Session::opened_validating(doc, None, crate::native::build_validation());
    #[cfg(not(target_arch = "wasm32"))]
    let evaluate_ms = clock.elapsed().as_secs_f64() * 1e3;
    #[cfg(target_arch = "wasm32")]
    let evaluate_ms = 0.0;
    let doc = Arc::clone(&session.doc);
    let mut findings = Vec::new();
    // Structure.
    let nested = doc.features.iter().filter(|f| f.component != 0).count();
    if nested > 0 || !doc.occurrences.is_empty() || !doc.assembly.joints.is_empty() {
        findings.push(finding(
            "part_file.structure",
            true,
            format!(
                "a part file keeps its features in the root component, with no occurrences or joints \
                 ({nested} feature(s) in subcomponents, {} occurrence(s), {} joint(s))",
                doc.occurrences.len(),
                doc.assembly.joints.len()
            ),
        ));
    }
    if doc.features.iter().any(|f| {
        matches!(
            f.kind,
            FeatureKind::Import { .. } | FeatureKind::MeshImport { .. }
        )
    }) {
        findings.push(finding(
            "part_file.import",
            false,
            "the part file imports geometry; record its source licence on the model".into(),
        ));
    }
    let failed: Vec<String> = session
        .model
        .results
        .iter()
        .filter_map(|r| r.error.as_ref().map(|e| format!("{}: {e}", r.name)))
        .collect();
    if !failed.is_empty() {
        findings.push(finding(
            "part_file.feature",
            true,
            format!(
                "{} feature(s) fail at these values: {}",
                failed.len(),
                failed
                    .iter()
                    .take(NAMED_FAILURES)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        ));
    }
    // Parameters.
    let (vals, _) = doc.param_values();
    let parameters: Vec<PartParameter> = doc
        .params
        .iter()
        .filter(|p| !p.model)
        .map(|p| PartParameter {
            name: p.name.clone(),
            expression: p.expr.clone(),
            unit: p.unit.clone(),
            value: doc.param_display_value(&vals, &p.name),
            given: values.contains_key(&p.name),
        })
        .collect();
    let length = |name: &str| {
        vals.get(name)
            .filter(|v| v.len == 1 && v.ang == 0)
            .map(|v| v.v)
    };
    // Bodies and materials.
    let state = crate::native::world_state(&session)?;
    let mut bodies = Vec::with_capacity(state.bodies.len());
    let mut union: Option<[[f64; 3]; 2]> = None;
    for body in &state.bodies {
        let mesh = body.mesh();
        let mut lo = [f64::INFINITY; 3];
        let mut hi = [f64::NEG_INFINITY; 3];
        let mut any = false;
        for p in &mesh.positions {
            if p.x.is_finite() && p.y.is_finite() && p.z.is_finite() {
                lo[0] = lo[0].min(p.x);
                lo[1] = lo[1].min(p.y);
                lo[2] = lo[2].min(p.z);
                hi[0] = hi[0].max(p.x);
                hi[1] = hi[1].max(p.y);
                hi[2] = hi[2].max(p.z);
                any = true;
            }
        }
        let bounds = if any {
            [lo, hi]
        } else {
            let b = body.outline_bounds();
            [arr(b.min), arr(b.max)]
        };
        union = Some(match union {
            None => bounds,
            Some([l, h]) => [
                [0, 1, 2].map(|i| l[i].min(bounds[0][i])),
                [0, 1, 2].map(|i| h[i].max(bounds[1][i])),
            ],
        });
        let appearance = doc.model_body_look(body).map(|l| l.name);
        bodies.push(PartBody {
            name: body.name.clone(),
            material: appearance.as_deref().and_then(material_of),
            appearance,
            bounds_mm: bounds,
        });
    }
    let mid_mount_depth = match length("mid_mount_depth") {
        Some(d) => {
            if !d.is_finite() || !(0.0..=25.0).contains(&d) {
                findings.push(finding(
                    "part_file.seating",
                    true,
                    format!(
                        "mid_mount_depth must be finite and within 0..=25 mm (got {d:.3} mm)"
                    ),
                ));
                0.0
            } else {
                d
            }
        }
        None => {
            if doc
                .params
                .iter()
                .any(|p| !p.model && p.name == "mid_mount_depth")
            {
                findings.push(finding(
                    "part_file.seating",
                    true,
                    "mid_mount_depth must be a length parameter in mm".into(),
                ));
            }
            0.0
        }
    };
    let bounds_mm = union.unwrap_or_default();
    let count = u32::try_from(bodies.len()).unwrap_or(u32::MAX);
    if bodies.is_empty() {
        findings.push(finding(
            "part_file.empty",
            true,
            "the part file has no bodies".into(),
        ));
    } else if count > MAX_PART_BODIES {
        findings.push(finding(
            "part_file.bodies",
            true,
            format!("the part file has {count} bodies; at most {MAX_PART_BODIES}"),
        ));
    } else {
        let (low, offenders) = seated_bottom_with_name(&bodies)
            .unwrap_or_else(|| (bounds_mm[0][2], Vec::new()));
        let expected_low = -mid_mount_depth;
        if (low - expected_low).abs() > SEATING_TOLERANCE_MM {
            let who = if offenders.is_empty() {
                String::new()
            } else {
                let shown: Vec<&str> = offenders.iter().copied().take(4).collect();
                format!(" (body: {})", shown.join(", "))
            };
            let hint = if mid_mount_depth == 0.0 && low < -SEATING_TOLERANCE_MM {
                " If this is a below-board mechanical retention feature, model it as a separate body named with a retention keyword (peg, clip, boss, post, locating, snap, bushing, or stake); if this is a mid-mount connector sitting inside a board cutout, declare mid_mount_depth."
            } else {
                ""
            };
            let message = if mid_mount_depth > 0.0 {
                format!(
                    "the lowest geometry{who} (a lead from the seating plane down not counted) is at z = {low:.3} mm; declared mid_mount_depth = {mid_mount_depth:.3} mm expects z = {expected_low:.3} mm (±{SEATING_TOLERANCE_MM} mm).{hint}"
                )
            } else {
                format!(
                    "the lowest geometry{who} (a lead from the seating plane down not counted) is at z = {low:.3} mm; the seating plane is z = 0 (±{SEATING_TOLERANCE_MM} mm).{hint}"
                )
            };
            findings.push(finding("part_file.seating", true, message));
        } else if mid_mount_depth > SEATING_TOLERANCE_MM {
            let extends_above = bounds_mm[1][2] > SEATING_TOLERANCE_MM;
            let has_seating_termination = bodies.iter().any(|b| {
                role_of(b.material) == BodyRole::Termination
                    && b.bounds_mm[0][2] <= SEATING_TOLERANCE_MM
                    && b.bounds_mm[1][2] >= -SEATING_TOLERANCE_MM
            });
            if !extends_above && !has_seating_termination {
                findings.push(finding(
                    "part_file.seating",
                    true,
                    format!(
                        "part declares mid_mount_depth = {mid_mount_depth:.3} mm, but its highest geometry is at z = {:.3} mm with no termination at z = 0; a mid-mount part must extend above the seating plane z = 0 or have terminations at z = 0",
                        bounds_mm[1][2]
                    ),
                ));
            }
        }
        let [lo, hi] = bounds_mm;
        if !(lo[0] <= 0.0 && hi[0] >= 0.0 && lo[1] <= 0.0 && hi[1] >= 0.0) {
            findings.push(finding(
                "part_file.origin",
                false,
                "the design origin (the footprint origin) lies outside the part's xy bounds".into(),
            ));
        }
    }
    let unmapped: Vec<String> = bodies
        .iter()
        .filter(|b| b.material.is_none())
        .map(|b| match &b.appearance {
            Some(a) => format!("{} (‘{a}’)", b.name),
            None => format!("{} (no appearance)", b.name),
        })
        .collect();
    if !unmapped.is_empty() {
        findings.push(finding(
            "part_file.material",
            true,
            format!(
                "{} body(ies) have no appearance named after a {} material: {}",
                unmapped.len(),
                sparksmith_core::product::NAME,
                unmapped
                    .iter()
                    .take(8)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    // Construction geometry: marking planes, declared datums and named
    // points.
    let mut surfaces: Vec<AnchorInfo> = Vec::new();
    let mut pin1 = None;
    let mut points = Vec::new();
    let mut marking_problems = Vec::new();
    let mut datums: Vec<PackageDatum> = Vec::new();
    let mut datum_problems = Vec::new();
    let mut declare = |datum: std::result::Result<PackageDatum, String>| match datum {
        Ok(d) if datums.iter().any(|e| e.name == d.name) => {
            datum_problems.push(format!("two datums are named {}", d.name.0));
        }
        Ok(d) => datums.push(d),
        Err(problem) => datum_problems.push(problem),
    };
    for c in &state.construct {
        match &c.geom {
            ConstructGeom::Plane(plane) if declares(&c.name, PART_FILE_OPENING) => {
                declare(plane_datum(&c.name, plane, &length));
            }
            ConstructGeom::Axis { origin, dir } if declares(&c.name, PART_FILE_AXIS) => {
                declare(axis_datum(&c.name, *origin, *dir, &length));
            }
            ConstructGeom::Plane(plane) => {
                let Some(rest) = c.name.strip_prefix(MARKING_PLANE) else {
                    continue;
                };
                let stem = rest.replace('-', "_");
                if !part_parameter_name_ok(&stem) {
                    marking_problems.push(format!("‘{}’ is not a marking name", c.name));
                    continue;
                }
                let (u, v) = (format!("marking_{stem}_u"), format!("marking_{stem}_v"));
                let (Some(su), Some(sv)) = (length(&u), length(&v)) else {
                    marking_problems.push(format!(
                        "{} needs the length parameters {u} and {v}",
                        c.name
                    ));
                    continue;
                };
                if !(su.is_finite() && sv.is_finite() && su > 0.0 && sv > 0.0) {
                    marking_problems.push(format!("{} needs a positive size", c.name));
                    continue;
                }
                if surfaces.iter().any(|s| s.name == stem) {
                    marking_problems.push(format!("two marking surfaces are named {stem}"));
                    continue;
                }
                let (Some(ux), Some(n)) = (plane.x.normalized(), plane.normal().normalized())
                else {
                    marking_problems.push(format!("{} has no direction", c.name));
                    continue;
                };
                let Ok(area) = MarkingArea::from_mm(arr(plane.origin), arr(n), arr(ux), [su, sv])
                else {
                    marking_problems.push(format!("{} lies beyond ±2 m", c.name));
                    continue;
                };
                surfaces.push(AnchorInfo {
                    name: stem.clone(),
                    description: format!("the part file's marking plane {}", c.name),
                    geometry: SurfaceGeometry::Plane(area),
                });
            }
            ConstructGeom::Axis { origin, dir } => {
                let Some(rest) = c.name.strip_prefix(MARKING_PLANE) else {
                    continue;
                };
                match marking_cylinder(rest, arr(*origin), arr(*dir), &length) {
                    Ok(_) if surfaces.iter().any(|s| s.name == rest.replace('-', "_")) => {
                        marking_problems.push(format!(
                            "two marking surfaces are named {}",
                            rest.replace('-', "_")
                        ));
                    }
                    Ok(anchor) => surfaces.push(anchor),
                    Err(problem) => marking_problems.push(problem),
                }
            }
            ConstructGeom::Point(p) if c.name == PIN1_POINT => pin1 = Some(arr(*p)),
            ConstructGeom::Point(p) => points.push((c.name.clone(), arr(*p))),
        }
    }
    if surfaces.len() > MAX_PART_SURFACES {
        marking_problems.push(format!(
            "{} marking planes; at most {MAX_PART_SURFACES}",
            surfaces.len()
        ));
    }
    if datums.len() > MAX_PACKAGE_DATUMS {
        datum_problems.push(format!(
            "{} datums; a package declares at most {MAX_PACKAGE_DATUMS}",
            datums.len()
        ));
    }
    if !datum_problems.is_empty() {
        findings.push(finding("part_file.datum", true, datum_problems.join("; ")));
    }
    if !marking_problems.is_empty() {
        findings.push(finding(
            "part_file.marking",
            true,
            marking_problems.join("; "),
        ));
    } else if surfaces.is_empty() {
        findings.push(finding(
            "part_file.no_marking",
            false,
            "no marking plane (`marking-<name>`): markings use the envelope's top".into(),
        ));
    }
    // The default area first.
    let top = DEFAULT_MARKING[MARKING_PLANE.len()..].replace('-', "_");
    if let Some(at) = surfaces.iter().position(|s| s.name == top) {
        let s = surfaces.remove(at);
        surfaces.insert(0, s);
    }
    if evaluate_ms > SLOW_MS {
        findings.push(finding(
            "part_file.slow",
            false,
            format!("the part took {evaluate_ms:.0} ms to build (aim for {SLOW_MS:.0} ms)"),
        ));
    }
    Ok(EvaluatedPart {
        key,
        parameters,
        bodies,
        surfaces,
        pin1,
        points,
        datums,
        bounds_mm,
        findings,
        evaluate_ms,
        source: doc,
        state,
        mid_mount_depth_mm: mid_mount_depth,
    })
}

/// Whether a construction feature's name declares a datum of `prefix`:
/// the prefix alone or followed by `-`.
fn declares(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// The datum name a declaring feature gives, or why it gives none.
fn datum_name(feature: &str, prefix: &str) -> std::result::Result<DatumName, String> {
    DatumName::from_part_file(feature, prefix).ok_or_else(|| {
        format!(
            "‘{}’ does not make a datum name ({prefix} or {prefix}-<suffix> in lower case \
             letters, digits and -, at most {} bytes)",
            feature.chars().take(40).collect::<String>(),
            sparksmith_core::library::datum::MAX_DATUM_NAME
        )
    })
}

fn stored(mm: f64, what: &str) -> std::result::Result<Nm, String> {
    Nm::from_mm_f64_rounded(mm).map_err(|e| format!("{what}: {e}"))
}

fn triple(mm: [f64; 3], what: &str) -> std::result::Result<[Nm; 3], String> {
    Ok([
        stored(mm[0], what)?,
        stored(mm[1], what)?,
        stored(mm[2], what)?,
    ])
}

/// An `opening-*` plane as a package datum: a rectangle `<datum>_u` ×
/// `<datum>_v` in the plane, rounded by `<datum>_r`, swept `<datum>_depth`
/// along the normal when given.
fn plane_datum(
    feature: &str,
    plane: &solidcore_record::Plane,
    length: &impl Fn(&str) -> Option<f64>,
) -> std::result::Result<PackageDatum, String> {
    let name = datum_name(feature, PART_FILE_OPENING)?;
    let n = &name.0;
    let (Some(u), Some(v)) = (length(&format!("{n}_u")), length(&format!("{n}_v"))) else {
        return Err(format!(
            "{feature} needs the length parameters {n}_u and {n}_v"
        ));
    };
    let (Some(x), Some(y)) = (plane.x.normalized(), plane.y.normalized()) else {
        return Err(format!("{feature} has no direction"));
    };
    let profile = DatumProfile::Rect {
        size_nm: [stored(u, feature)?, stored(v, feature)?],
        corner_radius_nm: stored(length(&format!("{n}_r")).unwrap_or(0.0), feature)?,
    };
    let frame = DatumFrame {
        origin_nm: triple(arr(plane.origin), feature)?,
        x: arr(x),
        y: arr(y),
    };
    let geometry = match length(&format!("{n}_depth")) {
        Some(depth) => PackageDatumGeometry::Volume {
            frame,
            profile,
            height_nm: stored(depth, feature)?,
        },
        None => PackageDatumGeometry::Profile { frame, profile },
    };
    declared(name, geometry, length)
}

/// An `axis-*` construction axis as a package datum, its diameter
/// `<datum>_d` when given.
fn axis_datum(
    feature: &str,
    origin: crate::geom::Vec3,
    dir: crate::geom::Vec3,
    length: &impl Fn(&str) -> Option<f64>,
) -> std::result::Result<PackageDatum, String> {
    let name = datum_name(feature, PART_FILE_AXIS)?;
    let Some(direction) = dir.normalized() else {
        return Err(format!("{feature} has no direction"));
    };
    let diameter_nm = match length(&format!("{}_d", name.0)) {
        Some(d) => Some(stored(d, feature)?),
        None => None,
    };
    let geometry = PackageDatumGeometry::Axis {
        point_nm: triple(arr(origin), feature)?,
        direction: arr(direction),
        diameter_nm,
    };
    declared(name, geometry, length)
}

/// A declared datum, external, with its `<datum>_clearance` when given,
/// checked on its own.
fn declared(
    name: DatumName,
    geometry: PackageDatumGeometry,
    length: &impl Fn(&str) -> Option<f64>,
) -> std::result::Result<PackageDatum, String> {
    let clearance_nm = match length(&format!("{}_clearance", name.0)) {
        Some(c) => Some(stored(c, &name.0)?),
        None => None,
    };
    let datum = PackageDatum {
        name,
        geometry,
        clearance_nm,
        external: true,
        origin: PackageDatumOrigin::PartFile,
    };
    match datum.problem() {
        Some(problem) => Err(problem),
        None => Ok(datum),
    }
}

fn valid_stem(stem: &str) -> bool {
    stem.len() <= MAX_STEM
        && stem.starts_with(PARAMETER_PREFIX)
        && stem.len() > PARAMETER_PREFIX.len()
        && stem.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// How far a lead contact may lie outside a lead body's footprint, mm:
/// the generated parts' envelope tolerance.
pub const LEAD_TOLERANCE_MM: f64 = 0.01;

/// The part's lead bodies bound to terminals:
/// every body of a lead material (role [`BodyRole::Termination`]) under a
/// contact, `(terminal designation, [x, y] mm in the model frame)`, is
/// bound to that contact's terminal; a body under no contact stays
/// unbound. When `strict` (a generated part's lead contacts), a contact
/// under no lead body and a body under the contacts of two terminals are
/// refused, naming them; otherwise (contacts from footprint pads, which
/// need not have a lead body each) the first is skipped and the second
/// body left unbound. Sorted by body name. Generic: the part file names no
/// terminal, and nothing is added to Solidcraft.
pub fn lead_bodies(
    part: &EvaluatedPart,
    contacts: &[(String, [f64; 2])],
    strict: bool,
) -> std::result::Result<Vec<LeadBody>, String> {
    let mut bound: BTreeMap<&str, &str> = BTreeMap::new();
    let mut ambiguous: std::collections::BTreeSet<&str> = Default::default();
    for (terminal, [x, y]) in contacts {
        let under: Vec<&PartBody> = part
            .bodies
            .iter()
            .filter(|b| {
                role_of(b.material) == BodyRole::Termination
                    && *x >= b.bounds_mm[0][0] - LEAD_TOLERANCE_MM
                    && *x <= b.bounds_mm[1][0] + LEAD_TOLERANCE_MM
                    && *y >= b.bounds_mm[0][1] - LEAD_TOLERANCE_MM
                    && *y <= b.bounds_mm[1][1] + LEAD_TOLERANCE_MM
            })
            .collect();
        if under.is_empty() && strict {
            return Err(format!(
                "lead {terminal} touches the board at ({x}, {y}) mm, under no lead body of its part file"
            ));
        }
        for body in under {
            match bound.insert(&body.name, terminal) {
                Some(other) if other != terminal && strict => {
                    return Err(format!(
                        "the lead body {} lies over the contacts of terminals {other} and {terminal}",
                        body.name
                    ));
                }
                Some(other) if other != terminal => {
                    ambiguous.insert(&body.name);
                }
                _ => {}
            }
        }
    }
    Ok(bound
        .into_iter()
        .filter(|(body, _)| !ambiguous.contains(body))
        .map(|(body, terminal)| LeadBody {
            body: body.to_owned(),
            terminal: terminal.to_owned(),
        })
        .collect())
}

/// Add `part`'s history to `native` as the component definition `stem`
/// ([`insert_design`]), the bodies' roles and materials from their looks
/// and each lead body's package terminal from `terminals` (body name to
/// terminal id, slice B2). Refuses a blocked part. Leaves the root
/// component active.
pub fn insert(
    native: &mut Native,
    stem: &str,
    part: &EvaluatedPart,
    terminals: &BTreeMap<String, u32>,
) -> Result<ModelDefinition> {
    if let Some(refusal) = part.refusal() {
        return Err(refusal);
    }
    let bodies: Vec<GeneratedBody> = part
        .bodies
        .iter()
        .map(|b| GeneratedBody {
            name: b.name.clone(),
            role: role_of(b.material),
            material: b.material.unwrap_or(MaterialId::EpoxyMould),
            terminal: terminals.get(&b.name).copied(),
        })
        .collect();
    insert_design(native, stem, &part.source, &bodies)
}

/// Add a standalone design's history to `native` as the component
/// definition `stem`: every root feature of `src` cloned with complete
/// name maps (feature ids, feature names and body names `<stem> <name>`,
/// every parameter, feature input and dimension `<stem>_<name>`), user
/// parameters copied with their (literal or renamed) expressions, one
/// evaluation, the looks of `bodies` (by their names in `src`) assigned
/// from their materials. A part file and a generated model's standalone
/// design (`super::named`) are inserted this way. Refuses a name the
/// design already uses and any inserted feature failing; it runs inside a
/// board build, which is discarded whole on a refusal. Leaves the root
/// component active.
pub fn insert_design(
    native: &mut Native,
    stem: &str,
    src: &Document,
    bodies: &[GeneratedBody],
) -> Result<ModelDefinition> {
    if !valid_stem(stem) {
        return Err(Error::Invalid(format!(
            "model.name: `{stem}` must start with `{PARAMETER_PREFIX}` and use at most \
             {MAX_STEM} ASCII letters, digits and underscores"
        )));
    }
    if native.find_component(stem).is_some() {
        return Err(Error::Invalid(format!(
            "model.name: the design already has a definition named {stem}"
        )));
    }
    let parameters: BTreeMap<String, String> = src
        .param_defs()
        .into_iter()
        .map(|d| {
            let renamed = format!("{stem}_{}", d.name);
            (d.name, renamed)
        })
        .collect();
    let body_name = |n: &str| format!("{stem} {n}");
    let mut renamed: BTreeMap<String, String> = bodies
        .iter()
        .map(|b| (b.name.clone(), body_name(&b.name)))
        .collect();
    for f in &src.features {
        for n in f.body_names.iter().chain(&f.participants) {
            renamed.entry(n.clone()).or_insert_with(|| body_name(n));
        }
    }
    let created = native.component(stem, false)?;
    let session = native.session_mut();
    let engine = |message: String| Error::Engine {
        command: "part_file.insert".into(),
        message,
    };
    {
        let doc = session.doc_mut();
        let taken: BTreeSet<String> = doc.param_defs().into_iter().map(|d| d.name).collect();
        if let Some(clash) = parameters.values().find(|n| taken.contains(*n)) {
            return Err(Error::Invalid(format!(
                "part_file.insert: the design already has a parameter {clash}"
            )));
        }
        let mut next = doc.next_id.max(1);
        let mut ids = BTreeMap::new();
        let mut names = BTreeMap::new();
        for f in &src.features {
            ids.insert(f.id, next);
            next = next
                .checked_add(1)
                .ok_or_else(|| Error::Invalid("part_file.insert: feature ids ran out".into()))?;
            names.insert(f.name.clone(), format!("{stem} {}", f.name));
        }
        if let Some(clash) = names.values().find(|n| doc.find_feature(n).is_some()) {
            return Err(Error::Invalid(format!(
                "part_file.insert: the design already has a feature {clash}"
            )));
        }
        doc.next_id = next;
        for p in &src.params {
            let mut q = p.clone();
            q.name = parameters
                .get(&p.name)
                .cloned()
                .unwrap_or_else(|| format!("{stem}_{}", p.name));
            q.expr = clone_expression(&p.expr, &parameters);
            doc.params.push(q);
        }
        for f in &src.features {
            let mut g = f.clone();
            g.remap_clone(&ids, &names, &renamed, &parameters, None)
                .map_err(|e| engine(format!("{}: {e}", f.name)))?;
            // The clone leaves a sketch pattern's inputs (count, spacing,
            // angle, Quantity) naming the source's parameters; rename them
            // with the rest.
            if let FeatureKind::Sketch { sketch, .. } = &mut g.kind {
                for pattern in &mut sketch.patterns {
                    for e in pattern
                        .expressions
                        .values_mut()
                        .chain(pattern.count_expression.as_mut())
                    {
                        *e = clone_expression(e, &parameters);
                    }
                }
            }
            g.id = ids.get(&f.id).copied().unwrap_or_default();
            g.name = names.get(&f.name).cloned().unwrap_or_default();
            g.component = created.component;
            doc.features.push(g);
        }
    }
    session.refresh();
    // Upstream Solidcraft caps persistent face/edge naming depth at 400 across
    // the document's timeline. Once a large board passes that depth, newly built
    // bodies carry positional face names (`{body}:face:{k}`), so inserted
    // features whose stored persistent `edge_names`/`face_names` expect
    // feature-based names fail with `Reselect`. Clearing those persistent names
    // on the newly inserted component lets Solidcraft resolve via geometric
    // `edge_refs` and positions instead.
    let prefix = format!("{stem} ");
    let hit_depth_reselect = session.model.results.iter().any(|r| {
        r.name.starts_with(&prefix)
            && r.error
                .as_deref()
                .is_some_and(|e| solidcraft_engine::doc::reselect_parts(e).is_some())
    });
    if hit_depth_reselect {
        let mut cleared = false;
        {
            let doc = session.doc_mut();
            for f in &mut doc.features {
                if f.component == created.component
                    && (!f.edge_names.is_empty() || !f.face_names.is_empty())
                {
                    f.edge_names.clear();
                    f.face_names.clear();
                    cleared = true;
                }
            }
        }
        if cleared {
            session.refresh();
        }
    }
    if let Some(error) = session
        .model
        .results
        .iter()
        .filter(|r| r.name.starts_with(&prefix))
        .find_map(|r| r.error.as_ref().map(|e| format!("{}: {e}", r.name)))
    {
        return Err(Error::Verification(format!(
            "model.build: {stem} did not build in the board: {error}"
        )));
    }
    let state = session.model.state();
    let built: BTreeSet<String> = state
        .bodies
        .iter()
        .filter(|b| b.name.starts_with(&format!("{stem} ")))
        .map(|b| b.name.clone())
        .collect();
    let expected: BTreeSet<String> = bodies.iter().map(|b| body_name(&b.name)).collect();
    if built != expected {
        return Err(Error::Verification(format!(
            "model.build: {stem} built {} bodies in the board, expected {}",
            built.len(),
            expected.len()
        )));
    }
    let generated: Vec<GeneratedBody> = bodies
        .iter()
        .map(|b| GeneratedBody {
            name: body_name(&b.name),
            ..b.clone()
        })
        .collect();
    let mut by_material: BTreeMap<MaterialId, Vec<&str>> = BTreeMap::new();
    for b in &generated {
        by_material.entry(b.material).or_default().push(&b.name);
    }
    for (id, names) in by_material {
        let def = look::definition(id)?;
        native.look(&names, &look::saved(&def))?;
    }
    native.activate_root()?;
    Ok(ModelDefinition {
        component: stem.to_owned(),
        bodies: generated,
    })
}

#[cfg(test)]
#[path = "part_file_tests.rs"]
mod tests;

/// A cylindrical marking surface from the construction axis
/// `marking-<rest>`: the side of radius `marking_<stem>_r` along the
/// axis' direction for `marking_<stem>_l`, starting `marking_<stem>_from`
/// (when the file has it, else 0) from the axis' origin. Angle 0 faces +x
/// (the package's length direction, where a radial part's lead 2 stands),
/// or +y for an axis along x; the chart's u runs round an upright axis (a
/// radial sleeve) and along any other (an axial body).
fn marking_cylinder(
    rest: &str,
    origin: [f64; 3],
    dir: [f64; 3],
    length: &impl Fn(&str) -> Option<f64>,
) -> std::result::Result<AnchorInfo, String> {
    let name = format!("{MARKING_PLANE}{rest}");
    let stem = rest.replace('-', "_");
    if !part_parameter_name_ok(&stem) {
        return Err(format!("‘{name}’ is not a marking name"));
    }
    let (r, l) = (format!("marking_{stem}_r"), format!("marking_{stem}_l"));
    let (Some(radius), Some(along)) = (length(&r), length(&l)) else {
        return Err(format!("{name} needs the length parameters {r} and {l}"));
    };
    if !(radius.is_finite() && along.is_finite() && radius > 0.0 && along > 0.0) {
        return Err(format!("{name} needs a positive radius and length"));
    }
    let norm = (dir[0] * dir[0] + dir[1] * dir[1] + dir[2] * dir[2]).sqrt();
    if !(norm.is_finite() && norm > 1e-12) {
        return Err(format!("{name} has no direction"));
    }
    let axis = dir.map(|v| v / norm);
    let from = length(&format!("marking_{stem}_from")).unwrap_or(0.0);
    if !from.is_finite() {
        return Err(format!("{name} needs a finite start"));
    }
    let origin: [f64; 3] = std::array::from_fn(|k| origin[k] + from * axis[k]);
    // +x made square to the axis, or +y when the axis runs along x.
    let pick = if axis[0].abs() > 0.9 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let dot = pick[0] * axis[0] + pick[1] * axis[1] + pick[2] * axis[2];
    let zero: [f64; 3] = std::array::from_fn(|k| pick[k] - dot * axis[k]);
    let zn = (zero[0] * zero[0] + zero[1] * zero[1] + zero[2] * zero[2]).sqrt();
    let zero = zero.map(|v| v / zn);
    let along_u = axis[2].abs() < 0.5;
    let area = CylinderArea::from_mm(origin, axis, zero, radius, along, along_u)
        .map_err(|_| format!("{name} lies beyond ±2 m"))?;
    Ok(AnchorInfo {
        name: stem,
        description: format!("the part file's marking cylinder {name}"),
        geometry: SurfaceGeometry::Cylinder(area),
    })
}

#[cfg(test)]
mod round_body_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn horizontal_cylinder_seated_at_zero_uses_tight_mesh_bounds()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        crate::ensure_engine_commands();
        let mut s = Session::default();
        s.execute("file.new", &json!({"name": "round_body"}))
            .map_err(|e| format!("{e:?}"))?;
        let made = s
            .execute(
                "solid.cylinder",
                &json!({
                    "name": "barrel",
                    "body_name": "barrel",
                    "base": [-4.0, 0.0, 2.5],
                    "axis": [1.0, 0.0, 0.0],
                    "radius": 2.5,
                    "height": 8.0,
                    "operation": "new",
                }),
            )
            .map_err(|e| format!("{e:?}"))?;
        let body_name = made["created_bodies"][0].clone();
        s.execute(
            "appearance.assign",
            &json!({"bodies": [body_name], "name": "epoxy-mould", "color": "#202020", "opacity": 1.0}),
        )
        .map_err(|e| format!("{e:?}"))?;
        let bytes = solidcraft_engine::io::write_design(&s.doc).map_err(|e| format!("{e:?}"))?;

        let evaluated = evaluate(&bytes, &PartValues::new())?;
        assert!(
            !evaluated.blocked(),
            "horizontal cylinder seated at z = 0 must not be blocked: {:?}",
            evaluated.findings
        );
        assert!(
            evaluated
                .findings
                .iter()
                .all(|f| f.code != "part_file.seating"),
            "unexpected seating finding: {:?}",
            evaluated.findings
        );
        let (low, names) =
            seated_bottom_with_name(&evaluated.bodies).ok_or("expected seated bottom")?;
        assert_eq!(names, vec!["barrel"]);
        assert!(
            low.abs() <= SEATING_TOLERANCE_MM,
            "expected seated bottom near 0.0 mm, got {low} mm"
        );
        let derived_part = derived(&evaluated)?;
        let z_min_mm = derived_part.bounds_nm[0][2].to_mm_f64();
        let z_max_mm = derived_part.bounds_nm[1][2].to_mm_f64();
        assert!(
            z_min_mm.abs() <= SEATING_TOLERANCE_MM,
            "expected tight z_min ~ 0.0 mm, got {z_min_mm} mm"
        );
        assert!(
            (z_max_mm - 5.0).abs() <= SEATING_TOLERANCE_MM,
            "expected tight z_max ~ 5.0 mm, got {z_max_mm} mm"
        );
        Ok(())
    }
}
