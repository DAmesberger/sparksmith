//! A package's 3D model source, the materials of its bodies, and where the
//! model sits relative to the footprint (`model_frame`).
//!
//! See `docs/component-model.md` (M1–M3 as built). Frames: footprint origin F →
//! datum D = F ∘ `Datum { offset, rotation }` → model frame M = D ∘
//! [`ModelPlacement`]. z = 0 is the seating plane (top of land copper).
use super::datum::{DatumName, PackageDatum, PackageDatumOrigin};
use super::port::{MatingPort, PortOrigin};
use super::{Datum, PackageDefinition};
use crate::diagnostics::{Error, Result};
use crate::geometry::{Transform3, finite_within};
use crate::materials::MaterialId;
use crate::units::{self, Angle, MILLIDEGREES_PER_TURN, Nm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Where a package's 3D model comes from.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum PackageModel {
    /// A box of the package envelope, labelled approximate.
    Envelope { material: MaterialId },
    /// A revisioned 3D library model with an explicit lead map
    /// ([`super::model3d`]).
    Library(super::model3d::LibraryModel),
    /// A parametric Solidcraft part file (a Model of format `solidcraft`)
    /// with values for some of its parameters ([`PartFileModel`]).
    PartFile(Box<PartFileModel>),
    /// No 3D body: the part is copper and markings only (a solder jumper,
    /// a test or contact pad, a fiducial, a logo), as its source has it.
    /// Nothing is drawn in 3D or exported.
    NoBody,
}

/// Values one part-file package gives.
pub const MAX_PART_VALUES: usize = 256;
/// Bytes of a part parameter name.
pub const MAX_PART_NAME: usize = 64;
/// Marking surfaces one part file offers.
pub const MAX_PART_SURFACES: usize = 16;
/// Bodies one part file may have (as a library model maps).
pub const MAX_PART_BODIES: u32 = 1024;
/// Largest literal a part value may be, in its own unit (mm, degrees or a
/// plain number).
const MAX_PART_LITERAL: i64 = 10_000;

/// A literal value of one part-file parameter: never an expression, so a
/// value cannot name another parameter, and an integer, so it hashes
/// canonically on every platform. JSON `{"nm": 3100000}` (a length in
/// nanometres), `{"mdeg": 45000}` (an angle in millidegrees),
/// `{"count": 25}` or `{"milli": 500}` (a plain number in thousandths).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PartValue {
    Nm(i64),
    Mdeg(i64),
    Count(u32),
    Milli(i64),
}

/// `v` / `scale` as an exact decimal, without trailing zeros: `3.1`, `-0.05`, `25`.
fn decimal(v: i64, scale: u64) -> String {
    let sign = if v < 0 { "-" } else { "" };
    let abs = v.unsigned_abs();
    let whole = abs / scale;
    let frac = abs % scale;
    if frac == 0 {
        return format!("{sign}{whole}");
    }
    let width = scale.ilog10() as usize;
    let digits = format!("{frac:0width$}");
    format!("{sign}{whole}.{}", digits.trim_end_matches('0'))
}

impl PartValue {
    /// A length of `mm`, rounded to the nanometre (input from a person or
    /// a command in millimetres); `None` when not finite or out of range.
    pub fn from_mm(mm: f64) -> Option<Self> {
        Nm::from_mm_f64_rounded(mm).ok().map(|n| Self::Nm(n.get()))
    }

    /// An angle of `deg` degrees, rounded to the millidegree.
    pub fn from_deg(deg: f64) -> Option<Self> {
        thousandths(deg).map(Self::Mdeg)
    }

    /// A plain number, rounded to the thousandth.
    pub fn from_number(v: f64) -> Option<Self> {
        thousandths(v).map(Self::Milli)
    }

    /// The value in its own unit (mm, degrees, the count or the number),
    /// for display and for comparing with a measured value.
    pub fn amount(self) -> f64 {
        match self {
            Self::Nm(v) => v as f64 / 1_000_000.0,
            Self::Mdeg(v) | Self::Milli(v) => v as f64 / 1000.0,
            Self::Count(n) => f64::from(n),
        }
    }

    /// The Solidcraft parameter unit the value needs: `mm`, `deg` or none.
    pub fn unit(self) -> &'static str {
        match self {
            Self::Nm(_) => "mm",
            Self::Mdeg(_) => "deg",
            Self::Count(_) | Self::Milli(_) => "",
        }
    }

    /// The value as a Solidcraft literal expression (`3.1 mm`, `45 deg`,
    /// `25`, `0.5`): an exact decimal of the integer, so it reads back
    /// to the same value on every platform.
    pub fn expression(self) -> String {
        match self {
            Self::Nm(v) => format!("{} mm", decimal(v, 1_000_000)),
            Self::Mdeg(v) => format!("{} deg", decimal(v, 1000)),
            Self::Count(n) => n.to_string(),
            Self::Milli(v) => decimal(v, 1000),
        }
    }

    /// The value for people: `4 mm`, `45°`, `25`, `0.5`.
    pub fn text(self) -> String {
        match self {
            Self::Mdeg(v) => format!("{}°", decimal(v, 1000)),
            other => other.expression(),
        }
    }

    /// Within ±10000 in its own unit (the document's geometry range).
    pub fn finite(self) -> bool {
        match self {
            Self::Nm(v) => v.unsigned_abs() <= MAX_PART_LITERAL.unsigned_abs() * 1_000_000,
            Self::Mdeg(v) | Self::Milli(v) => {
                v.unsigned_abs() <= MAX_PART_LITERAL.unsigned_abs() * 1000
            }
            Self::Count(n) => i64::from(n) <= MAX_PART_LITERAL,
        }
    }
}

/// `v` × 1000 rounded to an integer, within the literal range.
fn thousandths(v: f64) -> Option<i64> {
    let scaled = (v * 1000.0).round();
    let limit = (MAX_PART_LITERAL * 1000) as f64;
    (scaled.is_finite() && scaled.abs() <= limit).then_some(scaled as i64)
}

/// What a part file evaluated to when a package was given it: derived by
/// the host (`sparksmith_solidcraft::models::part_file`), stored so the core
/// lays out markings without evaluating Solidcraft, and rechecked by every
/// board build (`part_file.stale` on a difference).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PartDerived {
    /// Union of the bodies in the model frame, `[min, max]`.
    pub bounds_nm: [[Nm; 3]; 2],
    pub bodies: u32,
    /// Marking surfaces from the part's `marking-*` construction planes,
    /// model frame; the first is the default area.
    #[serde(default)]
    pub surfaces: Vec<super::marking::surface::AnchorInfo>,
    /// Datums the part file declares (`opening-*` construction planes,
    /// `axis-*` axes), model frame; copied into the package's datums when
    /// the part file is used (slice B2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub datums: Vec<super::datum::PackageDatum>,
    /// The part file's lead bodies and the package terminal each belongs
    /// to: a body of a lead material is bound to
    /// the terminal whose lead contact (a generated package's contact, or
    /// the centre of a pad of the package's footprint) lies under it, so
    /// it highlights and picks with that terminal's net. Found by the host
    /// from the evaluated bodies; nothing in the part file names a
    /// terminal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leads: Vec<LeadBody>,
}

/// A lead body of a part file and the package terminal it belongs to, by
/// the terminal's designation (`PackageTerminal::designation`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct LeadBody {
    /// The body's name in the part file.
    pub body: String,
    pub terminal: String,
}

impl PartDerived {
    /// The bounds `[min, max]`, mm.
    pub fn bounds(&self) -> [[f64; 3]; 2] {
        super::model3d::bounds_mm(self.bounds_nm)
    }
}

/// A package's part file: an exact Model revision (format `solidcraft`),
/// literal values by the part's own parameter names, and what it evaluated
/// to (docs/part-files.md).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PartFileModel {
    pub model: crate::ids::ModelRef,
    #[serde(default)]
    pub values: std::collections::BTreeMap<String, PartValue>,
    pub derived: PartDerived,
}

/// Whether `name` may name a part parameter: 1–64 ASCII letters, digits
/// and underscores, not starting with a digit.
pub fn part_parameter_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PART_NAME
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
}

impl PartFileModel {
    /// Problems with the values and derived data on their own (finding
    /// `part_file.values`): names, literals, bounds, body count and surfaces.
    pub fn problems(&self) -> Vec<String> {
        use super::marking::surface::SurfaceGeometry;
        let mut out = Vec::new();
        if self.values.len() > MAX_PART_VALUES {
            out.push(format!(
                "a part file takes at most {MAX_PART_VALUES} values"
            ));
        }
        for (name, value) in &self.values {
            if !part_parameter_name_ok(name) {
                out.push(format!(
                    "‘{}’ is not a parameter name (1–{MAX_PART_NAME} ASCII letters, digits and underscores)",
                    name.chars().take(80).collect::<String>()
                ));
            } else if !value.finite() {
                out.push(format!("the value of {name} must be within ±10000"));
            }
        }
        let d = &self.derived;
        let [lo, hi] = d.bounds_nm;
        if (0..3).any(|i| hi[i] <= lo[i]) {
            out.push("the derived bounds must be finite with positive size".into());
        }
        if d.bodies == 0 || d.bodies > MAX_PART_BODIES {
            out.push(format!("a part file has 1–{MAX_PART_BODIES} bodies"));
        }
        if d.surfaces.len() > MAX_PART_SURFACES {
            out.push(format!(
                "a part file offers at most {MAX_PART_SURFACES} marking surfaces"
            ));
        }
        let mut names = std::collections::BTreeSet::new();
        for s in &d.surfaces {
            if !part_parameter_name_ok(&s.name) || !names.insert(s.name.as_str()) {
                out.push(format!(
                    "marking surface ‘{}’ is unnamed or repeated",
                    s.name
                ));
            }
            if s.description.len() > super::MAX_LABEL {
                out.push(format!(
                    "marking surface {} has too long a description",
                    s.name
                ));
            }
            let ok = match &s.geometry {
                SurfaceGeometry::Plane(a) => {
                    finite_within(&a.normal)
                        && finite_within(&a.u_axis)
                        && a.size_nm.iter().all(|v| *v > Nm::ZERO)
                }
                SurfaceGeometry::Cylinder(c) => {
                    let unit = |v: &[f64; 3]| {
                        finite_within(v)
                            && ((v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt() - 1.0).abs() < 1e-6
                    };
                    unit(&c.axis)
                        && unit(&c.zero)
                        && (c.axis[0] * c.zero[0] + c.axis[1] * c.zero[1] + c.axis[2] * c.zero[2])
                            .abs()
                            < 1e-6
                        && c.radius_nm > Nm::ZERO
                        && c.length_nm > Nm::ZERO
                }
            };
            if !ok {
                out.push(format!(
                    "marking surface {} must be a plane or cylinder with finite unit axes and a positive size",
                    s.name
                ));
            }
        }
        out.extend(super::datum::datum_problems(&d.datums));
        if d.leads.len() > MAX_PART_BODIES as usize
            || d.leads
                .iter()
                .any(|l| l.body.is_empty() || l.body.len() > 256 || l.terminal.len() > 256)
            || d.leads.windows(2).any(|w| w[0].body >= w[1].body)
        {
            out.push(
                "the lead bodies must be named once each, sorted, and at most one per body".into(),
            );
        }
        out
    }

    /// The default marking area's size: the first surface's.
    pub fn default_area(&self) -> Option<[f64; 2]> {
        use super::marking::surface::SurfaceGeometry;
        self.derived.surfaces.iter().find_map(|s| match s.geometry {
            SurfaceGeometry::Plane(a) => Some(a.size()),
            SurfaceGeometry::Cylinder(_) => None,
        })
    }
}

impl QuickAction {
    /// The action's name in messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Rotate { .. } => "Rotate",
            Self::Flip => "Flip",
            Self::StandUp => "Stand up",
            Self::Seat => "Seat",
            Self::CentreOnPads => "Centre on pads",
            Self::Pin1ToPad1 => "Pin 1 to pad 1",
            Self::CentreOnCourtyard => "Centre on courtyard",
        }
    }
}

impl PackageModel {
    /// A short description for update diffs and the inspector.
    pub fn describe(&self) -> String {
        match self {
            // The material's id in words: its display name is shipped
            // data, which the core does not hold.
            Self::Envelope { material } => format!(
                "approximate envelope ({})",
                material.key().replace('_', " ")
            ),
            Self::Library(library) => format!("library model {}", library.model),
            Self::PartFile(part) => format!(
                "part file {} with {} value(s)",
                part.model,
                part.values.len()
            ),
            Self::NoBody => "no body".to_owned(),
        }
    }
}

impl Default for PackageModel {
    fn default() -> Self {
        Self::Envelope {
            material: MaterialId::EpoxyMould,
        }
    }
}

/// What a body of a model is, independent of its material.
#[derive(
    Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, PartialOrd, Ord, Hash,
)]
#[serde(rename_all = "snake_case")]
pub enum BodyRole {
    Body,
    Lead,
    Termination,
    ExposedPad,
    Lens,
    Sleeve,
    Marking,
    Other,
}

impl BodyRole {
    pub const ALL: [Self; 8] = [
        Self::Body,
        Self::Lead,
        Self::Termination,
        Self::ExposedPad,
        Self::Lens,
        Self::Sleeve,
        Self::Marking,
        Self::Other,
    ];
}

/// The model's rigid placement in the package datum frame: a translation,
/// then a rotation, intrinsic X → Y → Z. Stored in whole nanometres and
/// millidegrees (each angle reduced to one turn, the same rotation);
/// computed in millimetres and degrees ([`Self::translation`],
/// [`Self::rotation_deg`]) and stored again through the one crossing
/// ([`Self::from_mm`]). Commands and replies carry millimetres and degrees
/// ([`ModelPlacementParams`]). Quarter turns are evaluated exactly.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelPlacement {
    pub translation_nm: [Nm; 3],
    pub rotation_mdeg: [Angle; 3],
}

impl ModelPlacement {
    /// A computed placement, through the one crossing into stored lengths
    /// and angles.
    pub fn from_mm(translation: [f64; 3], rotation_deg: [f64; 3]) -> Result<Self> {
        let [x, y, z] = rotation_deg;
        Ok(Self {
            translation_nm: super::model3d::triple_nm(translation)?,
            rotation_mdeg: [
                Angle::from_degrees_f64_rounded(x)?,
                Angle::from_degrees_f64_rounded(y)?,
                Angle::from_degrees_f64_rounded(z)?,
            ],
        })
    }

    /// The translation, mm.
    pub fn translation(&self) -> [f64; 3] {
        self.translation_nm.map(Nm::to_mm_f64)
    }

    /// The rotation about x, y and z, degrees (0–360).
    pub fn rotation_deg(&self) -> [f64; 3] {
        self.rotation_mdeg.map(Angle::to_degrees_f64)
    }

    /// Every rotation angle a whole quarter turn.
    pub fn quarter_turns(&self) -> bool {
        self.rotation_mdeg
            .iter()
            .all(|a| a.millidegrees() % (MILLIDEGREES_PER_TURN / 4) == 0)
    }

    /// Model frame → datum frame.
    pub fn transform(&self) -> Transform3 {
        Transform3::translation(self.translation())
            .then(&Transform3::intrinsic_xyz(self.rotation_deg()))
    }
}

/// The wire form of [`ModelPlacement`]: millimetres and degrees. Written by
/// hand, not derived, because the payloads name the turn `rotation_deg`
/// (the derive would drop the suffix).
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelPlacementParams {
    /// Translation in mm.
    pub translation: [units::Length; 3],
    /// Rotation about x, y and z in degrees, intrinsic X → Y → Z.
    pub rotation_deg: [units::Degrees; 3],
}

impl From<ModelPlacement> for ModelPlacementParams {
    fn from(p: ModelPlacement) -> Self {
        Self {
            translation: p.translation_nm.map(units::Length),
            rotation_deg: p.rotation_mdeg.map(units::Degrees),
        }
    }
}

impl From<ModelPlacementParams> for ModelPlacement {
    fn from(p: ModelPlacementParams) -> Self {
        Self {
            translation_nm: p.translation.map(|l| l.0),
            rotation_mdeg: p.rotation_deg.map(|d| d.0),
        }
    }
}

/// Serde adapter: a [`ModelPlacement`] in a command payload or reply takes
/// the millimetre wire form ([`ModelPlacementParams`]).
pub mod model_placement_mm {
    use super::{ModelPlacement, ModelPlacementParams};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(p: &ModelPlacement, s: S) -> Result<S::Ok, S::Error> {
        ModelPlacementParams::from(*p).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ModelPlacement, D::Error> {
        ModelPlacementParams::deserialize(d).map(ModelPlacement::from)
    }
}

/// A one-click placement change; computed by the core and stored as a
/// [`ModelPlacement`] (never as an action).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuickAction {
    /// ±90° about a datum axis.
    Rotate { axis: Axis, quarter_turns: i8 },
    /// Turn the model over (180° about x).
    Flip,
    /// Y-up source model → Z-up.
    StandUp,
    /// Move the lowest lead contact onto the seating plane.
    Seat,
    /// Centre the model's lead contacts on the pads in x/y.
    CentreOnPads,
    /// Rotate in quarter turns so terminal 1's lead lands on pad 1.
    Pin1ToPad1,
    /// Centre the body over the footprint's courtyard (without one, over
    /// its pads and holes) in x/y.
    CentreOnCourtyard,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    X,
    Y,
    Z,
}

/// One edit of a package draft, applied in order by `library.edit_package`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(
    tag = "edit",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum PackageEdit {
    SetModel(PackageModel),
    /// The placement in millimetres and degrees.
    SetPlacement(
        #[serde(with = "model_placement_mm")]
        #[schemars(with = "ModelPlacementParams")]
        ModelPlacement,
    ),
    /// Computed into a [`ModelPlacement`] (`package_fit::apply_quick`).
    ApplyQuick(QuickAction),
    /// `package.datum.add`: declare a new datum, in millimetres. Refused
    /// when the package already has one of that name.
    AddDatum(
        #[serde(with = "datum_mm")]
        #[schemars(with = "super::datum::PackageDatumParams")]
        PackageDatum,
    ),
    /// `package.datum.edit`: replace the datum of the same name. The
    /// result counts as authored, so a part file no longer replaces it.
    /// Refused when there is none.
    SetDatum(
        #[serde(with = "datum_mm")]
        #[schemars(with = "super::datum::PackageDatumParams")]
        PackageDatum,
    ),
    /// `package.datum.remove`: remove the datum named so. Refused when
    /// there is none.
    RemoveDatum(DatumName),
    /// Declare a new mating port on the package. Refused when the package
    /// already has a port of that name or the port is invalid.
    AddPort(MatingPort),
    /// Replace an existing mating port of the same name. The result counts as
    /// authored. Refused when there is none or the port is invalid.
    ReplacePort(MatingPort),
    /// Remove the mating port with the given name. Refused when there is none.
    RemovePort(String),
}

/// Serde adapter: a [`PackageDatum`] in a command payload takes the
/// millimetre wire form ([`super::datum::PackageDatumParams`]).
pub mod datum_mm {
    use super::super::datum::{PackageDatum, PackageDatumParams};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(d: &PackageDatum, s: S) -> Result<S::Ok, S::Error> {
        PackageDatumParams::from(d.clone()).serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PackageDatum, D::Error> {
        PackageDatumParams::deserialize(d).map(PackageDatum::from)
    }
}

impl PackageEdit {
    /// A quick action relative to the footprint's pads.
    pub fn needs_footprint(&self) -> bool {
        matches!(
            self,
            Self::ApplyQuick(
                QuickAction::CentreOnPads
                    | QuickAction::Pin1ToPad1
                    | QuickAction::CentreOnCourtyard
            )
        )
    }
}

/// Apply `edits` to a copy of `package`. `ApplyQuick` actions relative to
/// pads (`CentreOnPads`, `Pin1ToPad1`) need the footprint and refuse here;
/// `package_fit::edit_package_in` takes it. Validation of the result is the
/// caller's (`PackageDefinition::findings`).
pub fn edit_package(
    package: &PackageDefinition,
    edits: &[PackageEdit],
) -> Result<PackageDefinition> {
    if edits.is_empty() || edits.len() > 256 {
        return Err(Error::Invalid(
            "library.edit_package takes 1–256 edits".into(),
        ));
    }
    let mut out = package.clone();
    for edit in edits {
        match edit {
            PackageEdit::SetModel(model) => {
                out.model = model.clone();
                // A part file's declared datums come with it, and go when
                // another model replaces it.
                let declared = match model {
                    PackageModel::PartFile(part) => part.derived.datums.as_slice(),
                    _ => &[],
                };
                out.replace_datums(PackageDatumOrigin::PartFile, declared);
            }
            PackageEdit::AddDatum(datum) => {
                if out.datum(&datum.name.0).is_some() {
                    return Err(Error::Invalid(format!(
                        "package.datum: the package already has a datum named {}",
                        datum.name.0
                    )));
                }
                out.datums.push(authored(datum)?);
            }
            PackageEdit::SetDatum(datum) => {
                let datum = authored(datum)?;
                let slot = out
                    .datums
                    .iter_mut()
                    .find(|d| d.name == datum.name)
                    .ok_or_else(|| no_datum(&datum.name))?;
                *slot = datum;
            }
            PackageEdit::RemoveDatum(name) => {
                let before = out.datums.len();
                out.datums.retain(|d| &d.name != name);
                if out.datums.len() == before {
                    return Err(no_datum(name));
                }
            }
            PackageEdit::AddPort(port) => {
                if out.port(&port.name).is_some() {
                    return Err(Error::Invalid(format!(
                        "The package already has a mating port named {}.",
                        port.name
                    )));
                }
                out.ports.push(authored_port(port, &out.terminals)?);
            }
            PackageEdit::ReplacePort(port) => {
                let port = authored_port(port, &out.terminals)?;
                let slot = out
                    .ports
                    .iter_mut()
                    .find(|p| p.name == port.name)
                    .ok_or_else(|| no_port(&port.name))?;
                *slot = port;
            }
            PackageEdit::RemovePort(name) => {
                let before = out.ports.len();
                out.ports.retain(|p| p.name != *name);
                if out.ports.len() == before {
                    return Err(no_port(name));
                }
            }
            // Whole nanometres and millidegrees: in range by type.
            PackageEdit::SetPlacement(placement) => out.placement = *placement,
            // Without a footprint here, the pad-relative actions refuse;
            // `package_fit::edit_package_in` supplies it.
            PackageEdit::ApplyQuick(action) => {
                out.placement = super::package_fit::apply_quick(&out, None, *action)?;
            }
        }
    }
    Ok(out)
}

/// A datum as an edit writes it: checked on its own, marked authored.
fn authored(datum: &PackageDatum) -> Result<PackageDatum> {
    if let Some(problem) = datum.problem() {
        return Err(Error::Invalid(format!("package.datum: {problem}")));
    }
    Ok(PackageDatum {
        origin: PackageDatumOrigin::Authored,
        ..datum.clone()
    })
}

fn no_datum(name: &DatumName) -> Error {
    Error::NotFound(format!(
        "package.datum: the package has no datum named {}",
        name.0
    ))
}

fn authored_port(
    port: &MatingPort,
    terminals: &[super::package::PackageTerminal],
) -> Result<MatingPort> {
    let problems = port.problems(terminals);
    if let Some(first) = problems.first() {
        return Err(Error::Invalid(format!("Mating port: {first}.")));
    }
    Ok(MatingPort {
        origin: PortOrigin::Authored,
        ..port.clone()
    })
}

fn no_port(name: &str) -> Error {
    Error::NotFound(format!("The package has no mating port named {name}."))
}

/// Model frame → footprint frame: `datum ∘ placement`. The one frame 2D,
/// 3D, the courtyard and checks use for a package model.
pub fn model_frame(datum: &Datum, placement: &ModelPlacement) -> Transform3 {
    let d = Transform3::translation([datum.offset()[0], datum.offset()[1], 0.0])
        .then(&Transform3::rot_z(datum.rotation_deg()));
    d.then(&placement.transform())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::support::{mdeg, pt};

    #[test]
    fn model_frame_composes_datum_then_placement() -> Result<()> {
        let datum = Datum {
            offset: pt([1.0, 2.0]),
            rotation_mdeg: mdeg(90.0),
        };
        let placement = ModelPlacement::from_mm([1.0, 0.0, 0.5], [0.0; 3])?;
        // The placement's +x lies along the datum's rotated axis (+y).
        let p = model_frame(&datum, &placement).apply([0.0; 3]);
        assert_eq!(p, [1.0, 3.0, 0.5]);
        Ok(())
    }

    #[test]
    fn edits_apply_in_order_and_refuse_without_change() -> Result<()> {
        let package = PackageDefinition::default();
        let placement = ModelPlacement::from_mm([0.0, 0.0, 0.1], [0.0, 0.0, 90.0])?;
        let edited = edit_package(&package, &[PackageEdit::SetPlacement(placement)]);
        assert_eq!(edited.map(|p| p.placement).ok(), Some(placement));
        // A placement that is not finite or beyond the stored range never
        // reaches the edit: the wire refuses it.
        assert!(ModelPlacement::from_mm([f64::NAN, 0.0, 0.0], [0.0; 3]).is_err());
        let bad = serde_json::json!({"edit": "set_placement", "value": {
            "translation": [1.0e7, 0.0, 0.0], "rotation_deg": [0.0, 0.0, 0.0]}});
        assert!(serde_json::from_value::<PackageEdit>(bad).is_err());
        assert!(edit_package(&package, &[]).is_err());
        Ok(())
    }

    #[test]
    fn a_set_placement_edit_carries_millimetres_and_degrees() -> Result<()> {
        let edit = serde_json::json!({"edit": "set_placement", "value": {
            "translation": [0.0, 0.5, -0.1], "rotation_deg": [-90.0, 0.0, 450.0]}});
        let PackageEdit::SetPlacement(p) = serde_json::from_value::<PackageEdit>(edit.clone())
            .map_err(|e| Error::Invalid(e.to_string()))?
        else {
            return Err(Error::Invalid("not a placement".into()));
        };
        assert_eq!(p.translation(), [0.0, 0.5, -0.1]);
        // Stored reduced to one turn: the same rotation.
        assert_eq!(p.rotation_deg(), [270.0, 0.0, 90.0]);
        let back = serde_json::to_value(PackageEdit::SetPlacement(p))
            .map_err(|e| Error::Invalid(e.to_string()))?;
        assert_eq!(
            back["value"]["translation"],
            serde_json::json!([0.0, 0.5, -0.1])
        );
        Ok(())
    }
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use crate::library::{FootprintDefinition, PackageDefinition};
    use crate::tests::support::{mdeg, nm, pt};

    #[test]
    fn quarter_turn_frames_are_exact_and_compose() -> Result<()> {
        let datum = Datum {
            offset: pt([0.5, -0.25]),
            rotation_mdeg: mdeg(-90.0),
        };
        let placement = ModelPlacement::from_mm([0.0, 0.0, 0.1], [90.0, 180.0, 270.0])?;
        assert!(placement.quarter_turns());
        let m = model_frame(&datum, &placement);
        for row in m.rotation {
            for v in row {
                assert!(v == 0.0 || v == 1.0 || v == -1.0, "{v}");
            }
        }
        // Intrinsic X→Y→Z: Rz first on the point, then Ry, then Rx, then D.
        let p = [1.0, 2.0, 3.0];
        let by_hand = {
            let z = Transform3::rot_z(270.0).apply(p);
            let y = Transform3::rot_y(180.0).apply(z);
            let x = Transform3::rot_x(90.0).apply(y);
            let t = [x[0], x[1], x[2] + 0.1];
            let d = Transform3::rot_z(-90.0).apply(t);
            [d[0] + 0.5, d[1] - 0.25, d[2]]
        };
        assert_eq!(m.apply(p), by_hand);
        Ok(())
    }

    #[test]
    fn the_envelope_outline_follows_the_model_frame() -> Result<()> {
        let mut package = PackageDefinition {
            envelope_nm: [nm(4.0), nm(2.0), nm(1.0)],
            ..PackageDefinition::default()
        };
        let mut footprint = FootprintDefinition::default();
        footprint.datum.offset = pt([1.0, 0.0]);
        let o = footprint.envelope_outline(&package);
        assert_eq!((o.min, o.max), ([-1.0, -1.0], [3.0, 1.0]));
        // A quarter turn about z and a placement shift both apply.
        package.placement = ModelPlacement::from_mm([0.0, 0.5, 0.0], [0.0, 0.0, 90.0])?;
        let o = footprint.envelope_outline(&package);
        assert_eq!((o.min, o.max), ([0.0, -1.5], [2.0, 2.5]));
        // Standing the model up (90° about x) shows its height as width.
        package.placement = ModelPlacement::from_mm([0.0; 3], [90.0, 0.0, 0.0])?;
        let o = footprint.envelope_outline(&package);
        assert_eq!((o.min, o.max), ([-1.0, -1.0], [3.0, 0.0]));
        Ok(())
    }
}
