//! Slice D4: instance markings, display-only vector decals
//! derived from fields and Part top-mark data (founder decision F7).
//!
//! Markings are never saved to `.solidcraft`, never in fabrication output
//! and never change geometry. Precedence: the instance's `replace`, then
//! the Part's `top_mark`, then the component's `marking`, then none. A
//! marking that cannot be represented draws nothing and gets an Info
//! finding (`marking.unrepresentable`, `marking.does_not_fit`); a wrong
//! code is never drawn. [`MarkingLayout`] is the 2D result the integration
//! crate (`sparksmith-solidcraft::marking`, D5) turns into a decal mesh.
pub mod artwork;
pub mod codes;
mod layout;
pub mod matrix;
mod params;
pub mod surface;
mod template;
#[cfg(test)]
mod tests;

use crate::diagnostics::{Finding, ObjectRef, Result, Stage};

/// `nm` as a constant (within bounds by construction; else 0).
const fn const_nm(nm: i64) -> Nm {
    match Nm::try_new(nm) {
        Some(v) => v,
        None => Nm::ZERO,
    }
}

use crate::ids::{ContentHash, DefinitionId, FieldRef, MAX_LABEL};
use crate::materials::MaterialId;
use crate::units::{Nm, PointNm};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use codes::CodeScheme;
pub use matrix::{Ecc, Symbol, Symbology};
pub use params::{
    AreaChoiceParams, InstanceMarkingParams, MarkingItemParams, MarkingSpecParams, PlacementParams,
    WrapParams, instance_mm, placement_mm,
};
pub use surface::{BoxFace, Chart, Placement, SurfaceGeometry, SurfaceRef, Wrap};

/// Further decals one marking spec carries, each on its own surface.
pub const MAX_DECALS: usize = 4;
/// Largest generated 2D code side, mm.
pub const MAX_CODE_MM: f64 = 50.0;
/// [`MAX_CODE_MM`] as stored.
pub const MAX_CODE_NM: Nm = const_nm(50_000_000);

/// Items one marking spec lists.
pub const MAX_MARKING_ITEMS: usize = 8;
/// Bytes of one text template.
pub const MAX_TEMPLATE: usize = 128;
/// Instance variables (`date_code`, `lot`) one instance sets.
pub const MAX_MARKING_VARS: usize = 8;
/// Bytes of one instance variable name or value.
pub const MAX_MARKING_VAR: usize = 32;
/// Entries of one spec's code table.
pub const MAX_MARKING_CODES: usize = 64;
/// Bytes of a code table's part number or code.
pub const MAX_MARKING_CODE: usize = 64;
/// Smallest legible text height by default, mm (an estimate for laser
/// marking on a 0603; data, not a rule).
pub const DEFAULT_MIN_TEXT_HEIGHT_MM: f64 = 0.3;
/// Advance of one character as a fraction of the text height: the box
/// width a laid line may use is `chars × TEXT_ADVANCE × height_mm`. D5
/// scales glyph outlines to stay inside it.
pub const TEXT_ADVANCE: f64 = 0.6;
/// The gap between stacked lines as a fraction of the minimum height.
pub const LINE_GAP: f64 = 0.5;
/// The clear margin around the marking area's edge as a fraction of its
/// smaller side.
pub const AREA_MARGIN: f64 = 0.05;
/// Bytes of one rendered line.
pub const MAX_RENDERED_LINE: usize = 128;
/// Largest marking area side, mm (bounds arithmetic, not a rule).
pub const MAX_AREA_MM: f64 = 1000.0;
/// [`MAX_AREA_MM`] as stored.
pub const MAX_AREA_NM: Nm = const_nm(1_000_000_000);
/// Media type of packed marking artwork.
pub const ARTWORK_MEDIA_TYPE: &str = "image/svg+xml";
/// Bytes of one packed artwork file (the SVG reader's limit).
pub const MAX_ARTWORK_BYTES: usize = 1 << 20;

/// A text template over fields: `{mpn}`, `{manufacturer}`,
/// `{field:<id>}`, `{field:<id>|code3}`, `{var:date_code}`,
/// `{designator}`. Checked at publish (`marking.template`).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(transparent)]
pub struct Template(pub String);

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    #[default]
    Centre,
    Start,
    End,
}

/// Where in the marking area an item sits.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Anchor {
    #[default]
    Centre,
    /// The pin-1 corner of the area.
    Pin1Corner,
    /// The −x (anode, pin 1) end.
    Start,
    End,
}

/// A polarity mark's shape.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PolarityMark {
    Dot,
    Bar,
    Band,
    /// An electrolytic's negative stripe: a band with minus signs left
    /// open in it.
    Stripe,
}

/// One item of a marking. Sizes are stored in whole nanometres; commands
/// carry millimetres ([`MarkingItemParams`]).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "item", rename_all = "snake_case", deny_unknown_fields)]
pub enum MarkingItem {
    /// Auto-fit to the area when `height_nm` is `None`.
    Text {
        template: Template,
        #[serde(default)]
        height_nm: Option<Nm>,
        #[serde(default)]
        align: Align,
    },
    /// A generated value code ([`codes`]).
    Code { scheme: CodeScheme, field: FieldRef },
    /// User-supplied SVG artwork, packed by hash in `Library::assets` as
    /// [`ARTWORK_MEDIA_TYPE`] (`library.pack_artwork`), licence-gated like
    /// models: publishing needs the artwork packed and its licence stated
    /// (`marking.artwork`). Sparksmith ships no vendor logos.
    Artwork {
        svg: ContentHash,
        /// Width and height.
        size_nm: [Nm; 2],
        #[serde(default)]
        anchor: Anchor,
        /// The artwork's licence (an SPDX id or the owner's terms), at
        /// most [`MAX_LABEL`] bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        licence: Option<String>,
    },
    Polarity {
        mark: PolarityMark,
        #[serde(default)]
        at: Anchor,
    },
    /// Axial THT colour bands (IEC 60062).
    Bands {
        value: FieldRef,
        #[serde(default)]
        tolerance: Option<FieldRef>,
    },
    /// A generated 2D code (QR) whose payload is a text template over the
    /// instance's fields (`{designator}`, `{field:<id>}`, `{var:lot}`),
    /// `size_nm` the symbol's side without its quiet zone.
    Code2d {
        #[serde(default)]
        symbology: Symbology,
        payload: Template,
        size_nm: Nm,
        #[serde(default)]
        anchor: Anchor,
        #[serde(default)]
        ecc: Ecc,
    },
    /// An aluminium electrolytic's marking from its values: the
    /// capacitance in µF and the rated voltage as text lines, and the
    /// negative stripe with minus signs on the negative lead's side
    /// (lead 2, +x; angle 0 of a radial sleeve).
    Electrolytic {
        capacitance: FieldRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        voltage: Option<FieldRef>,
        #[serde(default = "default_true")]
        stripe: bool,
    },
}

fn default_true() -> bool {
    true
}

/// The marking area: the model's (generated family top face or
/// `ModelDefinition::marking_area`), or an explicit rectangle on the top
/// face in the package frame.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "area", rename_all = "snake_case", deny_unknown_fields)]
pub enum AreaChoice {
    #[default]
    FromModel,
    Explicit {
        centre: PointNm,
        /// Length and width.
        size_nm: [Nm; 2],
    },
}

/// How the marking is applied, which picks its display material and how
/// far it stands off its face.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Finish {
    /// Laser marking on a moulded body: `EpoxyLaserMarked`.
    #[default]
    LaserEtch,
    /// Laser marking on metal (a shield can): `MetalLaserMarked`, darker,
    /// matte and slightly rough, still metal, so it follows the can's
    /// lighting.
    LaserEtchMetal,
    /// White marking ink or silkscreen: `MarkingInkWhite`, raised.
    InkWhite,
    /// Ink or silkscreen of a chosen sRGB colour: `MarkingInkWhite`'s
    /// optics with that colour, raised.
    Ink { colour: [u8; 3] },
    /// Pad-printed ink of a chosen sRGB colour: `PadPrintInk`'s optics
    /// (thinner, glossier than screen ink).
    PadPrint { colour: [u8; 3] },
    /// Engraved: no material of its own; the face's own look with its
    /// walls shaded by tilted normals (bump only, no geometry).
    Engraved,
    /// Printed adhesive label (paper or polyimide barcode/part label
    /// affixed to a module or relay): `MarkingInkWhite`'s matte optics,
    /// raised slightly above the face.
    PrintedLabel,
}

impl Finish {
    /// The cited material whose optics the finish takes ([`Self::colour`]
    /// replaces its colour). An engraving takes its face's material; this
    /// is the look used where that is unknown.
    pub fn material(self) -> MaterialId {
        match self {
            Self::LaserEtch | Self::Engraved => MaterialId::EpoxyLaserMarked,
            Self::LaserEtchMetal => MaterialId::MetalLaserMarked,
            Self::InkWhite | Self::Ink { .. } | Self::PrintedLabel => MaterialId::MarkingInkWhite,
            Self::PadPrint { .. } => MaterialId::PadPrintInk,
        }
    }

    /// The chosen sRGB colour replacing the material's.
    pub fn colour(self) -> Option<[u8; 3]> {
        match self {
            Self::Ink { colour } | Self::PadPrint { colour } => Some(colour),
            _ => None,
        }
    }

    /// How far the decal stands off its face, mm: an etch or engraving
    /// is drawn just clear of it (no depth of its own, 5 µm), screen ink
    /// on a raised layer of a typical legend thickness (est. 15 µm), pad
    /// print thinner (est. 8 µm), printed adhesive label slightly thicker
    /// (est. 25 µm).
    pub fn lift_mm(self) -> f64 {
        match self {
            Self::LaserEtch | Self::LaserEtchMetal | Self::Engraved => 0.005,
            Self::InkWhite | Self::Ink { .. } => 0.015,
            Self::PadPrint { .. } => 0.008,
            Self::PrintedLabel => 0.025,
        }
    }

    /// A short name for the UI and messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::LaserEtch => "Laser etched",
            Self::LaserEtchMetal => "Laser etched (metal)",
            Self::InkWhite => "White ink",
            Self::Ink { .. } => "Ink",
            Self::PadPrint { .. } => "Pad print",
            Self::Engraved => "Engraved",
            Self::PrintedLabel => "Printed label",
        }
    }
}

/// A component's generic marking or a Part's exact top mark.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MarkingSpec {
    /// At most [`MAX_MARKING_ITEMS`].
    pub items: Vec<MarkingItem>,
    #[serde(default)]
    pub area: AreaChoice,
    #[serde(default)]
    pub finish: Finish,
    /// Smallest legible text height; [`DEFAULT_MIN_TEXT_HEIGHT_MM`] when
    /// `None`.
    #[serde(default)]
    pub min_text_height_nm: Option<Nm>,
    /// The height lines without their own height are set at, as the part
    /// carries its print (a generator preset's `marking_height`); a line
    /// too long for the area at it is set smaller, never below the
    /// minimum. Fitted to the area, at most
    /// [`layout::MAX_AUTO_TEXT_HEIGHT_MM`], when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_height_nm: Option<Nm>,
    /// The surface the marking maps onto and how it is placed there
    /// ([`surface`]); the model's top marking area when default.
    #[serde(default, skip_serializing_if = "Placement::is_default")]
    pub placement: Placement,
    /// Further decals of the same part, each its own items, surface and
    /// finish (a can marking and a silkscreen on the module board): at
    /// most [`MAX_DECALS`], and they carry no decals of their own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decals: Vec<MarkingSpec>,
    /// The manufacturer's top-mark code of each orderable part number (a
    /// package marking table), keyed as [`code_key`] writes the part
    /// number; `{code}` draws the placed part's. At most
    /// [`MAX_MARKING_CODES`] entries of at most [`MAX_MARKING_CODE`] bytes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub codes: BTreeMap<String, String>,
}

/// How a code table keys a part number: upper case, without spaces, so
/// `lmq66430mc3rxbrq1` and `LMQ66430MC3RXBRQ1` are one part number.
pub fn code_key(mpn: &str) -> String {
    mpn.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_uppercase)
        .collect()
}

impl MarkingSpec {
    /// The smallest legible text height, mm.
    pub fn min_text_height_mm(&self) -> f64 {
        self.min_text_height_nm
            .map_or(DEFAULT_MIN_TEXT_HEIGHT_MM, Nm::to_mm_f64)
    }

    /// The tallest an auto-fitted line is set, mm.
    pub fn text_height_mm(&self) -> f64 {
        self.text_height_nm
            .map_or(layout::MAX_AUTO_TEXT_HEIGHT_MM, Nm::to_mm_f64)
    }

    /// Persistence bounds.
    pub fn within_bounds(&self) -> bool {
        self.items.len() <= MAX_MARKING_ITEMS
            && self.items.iter().all(|item| match item {
                MarkingItem::Text { template, .. } => template.0.len() <= MAX_TEMPLATE,
                MarkingItem::Code2d { payload, .. } => payload.0.len() <= MAX_TEMPLATE,
                MarkingItem::Artwork { licence, .. } => {
                    licence.as_ref().is_none_or(|l| l.len() <= MAX_LABEL)
                }
                _ => true,
            })
            && self.decals.len() <= MAX_DECALS
            && self
                .decals
                .iter()
                .all(|d| d.decals.is_empty() && d.within_bounds())
            && self.codes.len() <= MAX_MARKING_CODES
            && self.codes.iter().all(|(mpn, code)| {
                [mpn, code].iter().all(|t| {
                    !t.is_empty() && t.len() <= MAX_MARKING_CODE && !t.chars().any(char::is_control)
                })
            })
    }

    /// The artwork hashes the spec and its decals name, in item order.
    pub fn artwork(&self) -> impl Iterator<Item = ContentHash> + '_ {
        self.all()
            .flat_map(|spec| spec.items.iter())
            .filter_map(|item| match item {
                MarkingItem::Artwork { svg, .. } => Some(*svg),
                _ => None,
            })
    }

    /// This spec and its decals, the spec first.
    pub fn all(&self) -> impl Iterator<Item = &MarkingSpec> + '_ {
        std::iter::once(self).chain(self.decals.iter())
    }
}

/// Whether `library` packs `hash` as marking artwork: [`ARTWORK_MEDIA_TYPE`],
/// at most [`MAX_ARTWORK_BYTES`], UTF-8 text.
pub fn artwork_packed(library: &super::Library, hash: &ContentHash) -> Option<bool> {
    let asset = library.assets.iter().find(|a| a.hash == *hash)?;
    Some(
        asset.media_type == ARTWORK_MEDIA_TYPE
            && asset.data.len() <= MAX_ARTWORK_BYTES
            && std::str::from_utf8(asset.data.as_slice()).is_ok(),
    )
}

/// Publish findings of a spec's artwork against `library`
/// (`marking.artwork`, blocking): each artwork packed as SVG text and its
/// licence stated, as a model's must be.
pub fn artwork_findings(
    library: &super::Library,
    owner: DefinitionId,
    spec: &MarkingSpec,
) -> Vec<Finding> {
    let mut problems = Vec::new();
    let items = spec.all().flat_map(|s| s.items.iter());
    for (index, item) in items.enumerate() {
        let MarkingItem::Artwork { svg, licence, .. } = item else {
            continue;
        };
        let n = index + 1;
        match artwork_packed(library, svg) {
            None => problems.push(format!(
                "item {n}: artwork {svg} is not packed in the project; import the SVG again"
            )),
            Some(false) => problems.push(format!(
                "item {n}: asset {svg} is not SVG artwork ({ARTWORK_MEDIA_TYPE} text of at most {} KiB)",
                MAX_ARTWORK_BYTES >> 10
            )),
            Some(true) => {}
        }
        if licence.as_deref().map(str::trim).is_none_or(str::is_empty) {
            problems.push(format!("item {n}: state the artwork's licence"));
        }
    }
    problems
        .into_iter()
        .map(|problem| {
            Finding::blocking(
                crate::diagnostics::FindingCode::MarkingArtwork,
                format!("Marking: {problem}."),
                vec![ObjectRef::Definition { id: owner }],
                Stage::Publish,
            )
        })
        .collect()
}

/// Snapshot rule of markings (`Library::validate`): every published
/// component marking's and Part top mark's artwork is packed as SVG.
pub fn snapshot_problems(library: &super::Library) -> Result<()> {
    let specs = library
        .components
        .iter()
        .filter_map(|c| c.definition.marking.as_deref().map(|s| (&c.meta.name, s)))
        .chain(
            library
                .parts
                .iter()
                .filter_map(|p| p.definition.top_mark.as_deref().map(|s| (&p.meta.name, s))),
        );
    for (name, spec) in specs {
        for hash in spec.artwork() {
            if artwork_packed(library, &hash) != Some(true) {
                return Err(crate::diagnostics::Error::Invalid(format!(
                    "marking.artwork: the marking of ‘{name}’ names artwork {hash}, which the project does not pack as SVG"
                )));
            }
        }
    }
    Ok(())
}

/// An instance's marking choices.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct InstanceMarking {
    #[serde(default)]
    pub hide: bool,
    /// Template variables (`date_code`, `lot`): at most
    /// [`MAX_MARKING_VARS`] of at most [`MAX_MARKING_VAR`] bytes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<MarkingSpec>,
}

impl InstanceMarking {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
    /// Persistence bounds: the variable count and sizes, variable names,
    /// and the replacing spec's bounds.
    pub fn within_bounds(&self) -> bool {
        self.vars.len() <= MAX_MARKING_VARS
            && self.vars.iter().all(|(name, value)| {
                template::var_name_valid(name)
                    && value.len() <= MAX_MARKING_VAR
                    && !value.chars().any(char::is_control)
            })
            && self.replace.as_ref().is_none_or(MarkingSpec::within_bounds)
    }
}

/// One laid-out line of text, in the area's 2D frame (mm, origin at the
/// area centre, +x along the area's u axis, +y towards the pin-1 side).
/// `origin` is the bottom-left corner of the line's box, which is
/// `text.chars().count() × TEXT_ADVANCE × height_mm` wide and `height_mm`
/// tall.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LaidText {
    pub text: String,
    pub height_mm: f64,
    pub origin: [f64; 2],
}

/// One laid-out element of a marking.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "element", rename_all = "snake_case")]
pub enum LaidElement {
    Text(LaidText),
    /// A generated 2D code: `origin` is the symbol's centre, each module
    /// `module_mm` square; row 0 of `symbol` is at +y.
    Matrix {
        symbol: Symbol,
        origin: [f64; 2],
        module_mm: f64,
    },
    /// `origin` is the artwork's centre. `bound` holds the values of an
    /// artwork template's placeholders and conditions for this part
    /// ([`artwork`], [`bind_artwork`]); empty for plain artwork.
    Artwork {
        svg: ContentHash,
        origin: [f64; 2],
        size_mm: [f64; 2],
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        bound: BTreeMap<String, String>,
    },
    /// `origin` is the mark's centre; a dot is a circle of diameter
    /// `size_mm[0]`, a bar, a band and a stripe are rectangles (a stripe
    /// with minus signs open in it). On a full-turn wrap a stripe may
    /// reach past the chart's edge: it continues round the seam.
    Polarity {
        mark: PolarityMark,
        origin: [f64; 2],
        size_mm: [f64; 2],
    },
    /// Colour bands from the −x end: indices into the shipped IEC 60062
    /// colour code ([`codes::ColourCode`]: 0–9 the digits, 10 gold, 11
    /// silver). Band `i` of `n` is centred at
    /// `x = (i − (n − 1) / 2) × pitch_mm` and spans the area's height.
    Bands {
        colours: Vec<u8>,
        pitch_mm: f64,
    },
}

/// The resolved marking of one instance: what D5 draws.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MarkingLayout {
    pub elements: Vec<LaidElement>,
    pub finish: Finish,
    /// Advisory findings (`marking.unrepresentable`, `marking.does_not_fit`).
    pub findings: Vec<Finding>,
    /// Where the layout goes ([`MarkingSpec::placement`]); a reply carries
    /// it in millimetres ([`PlacementParams`]).
    #[serde(
        default,
        skip_serializing_if = "Placement::is_default",
        with = "placement_mm"
    )]
    #[schemars(with = "PlacementParams")]
    pub placement: Placement,
    /// The layouts of the spec's further decals.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decals: Vec<MarkingLayout>,
}

impl MarkingLayout {
    /// This layout and its decals' layouts.
    pub fn all(&self) -> impl Iterator<Item = &MarkingLayout> + '_ {
        std::iter::once(self).chain(self.decals.iter())
    }

    /// Whether nothing at all is drawn.
    pub fn is_blank(&self) -> bool {
        self.all().all(|l| l.elements.is_empty())
    }
}

/// What a marking reads: the resolved field texts and values the layout
/// needs, gathered by the caller (instances, D4).
#[derive(Clone, Debug, Default)]
pub struct MarkingInputs {
    pub designator: String,
    pub mpn: Option<String>,
    pub manufacturer: Option<String>,
    /// Field values by field lineage, as typed text and (for quantities)
    /// the SI value.
    pub fields: BTreeMap<DefinitionId, (String, Option<f64>)>,
    /// Field names by field lineage, so a message names a field as the
    /// user sees it (‘Capacitance’), never by its internal id.
    pub field_names: BTreeMap<DefinitionId, String>,
    pub vars: BTreeMap<String, String>,
    /// The spec's code table ([`MarkingSpec::codes`]); the layout fills it
    /// from the spec it lays out.
    pub codes: BTreeMap<String, String>,
    /// The marking area's size, mm.
    pub area_mm: [f64; 2],
    /// The chart the area lies in (flat, or round a cylinder).
    pub chart: Chart,
    /// Which corner (`[sx, sy]`, each `±1.0`) of the layout chart sits nearest
    /// Pin 1. Derived from the package's Pin-1 lead contact projected onto the
    /// marking surface; defaults to `[-1.0, -1.0]` (`-x, -y`, matching
    /// JEDEC/IPC leaded packages such as SOT-23, SOIC, QFP, QFN, DIP).
    pub pin1_corner: Option<[f64; 2]>,
}

impl MarkingInputs {
    /// A field as a message names it: `field ‘Capacitance’`, or `a field
    /// this component no longer lists` when its name is unknown.
    pub fn field_label(&self, id: DefinitionId) -> String {
        match self.field_names.get(&id) {
            Some(name) if !name.trim().is_empty() => format!("field ‘{name}’"),
            _ => "a field this component no longer lists".into(),
        }
    }
}

/// The spec that applies: instance `replace`, then Part, then component.
pub fn effective<'a>(
    instance: &'a InstanceMarking,
    part: Option<&'a MarkingSpec>,
    component: Option<&'a MarkingSpec>,
) -> Option<&'a MarkingSpec> {
    if instance.hide {
        return None;
    }
    instance.replace.as_ref().or(part).or(component)
}

/// Lay out `spec` for `inputs`: text lines stacked and auto-fitted in the
/// area, codes chosen (an `Auto` list picks the first representable code
/// that fits at the minimum legible height), polarity marks, artwork and
/// colour bands placed. An item that cannot be represented or does not fit
/// draws nothing and adds an Info finding; findings name no objects (the
/// caller adds the instance). Errors only on non-finite inputs.
pub fn layout(spec: &MarkingSpec, inputs: &MarkingInputs) -> Result<MarkingLayout> {
    layout::run(spec, inputs)
}

/// A spec's region and chart on its surface, for [`layout_with`].
pub type Region<'a> = dyn Fn(&MarkingSpec) -> Option<([f64; 2], Chart)> + 'a;

/// Bind the artwork templates of `laid` (the layout of `spec` for
/// `inputs`, its decals those of `spec`'s decals in order): each artwork
/// element whose SVG text `svg` gives and which is a template gets the
/// values of its placeholders and conditions for this part, each spec's
/// code table read for `{code}` ([`artwork::bindings`]).
pub fn bind_artwork<'a>(
    laid: &mut MarkingLayout,
    spec: &MarkingSpec,
    inputs: &MarkingInputs,
    svg: &dyn Fn(&ContentHash) -> Option<&'a str>,
) {
    let one = |laid: &mut MarkingLayout, spec: &MarkingSpec| {
        let mut with_codes = None;
        for element in &mut laid.elements {
            let LaidElement::Artwork {
                svg: hash, bound, ..
            } = element
            else {
                continue;
            };
            let Some(text) = svg(hash).filter(|t| artwork::is_template(t)) else {
                continue;
            };
            let inputs = with_codes.get_or_insert_with(|| MarkingInputs {
                codes: if spec.codes.is_empty() {
                    inputs.codes.clone()
                } else {
                    spec.codes.clone()
                },
                ..inputs.clone()
            });
            *bound = artwork::bindings(text, inputs);
        }
    };
    one(laid, spec);
    for (laid, spec) in laid.decals.iter_mut().zip(&spec.decals) {
        one(laid, spec);
    }
}

/// Lay out `spec` and its decals, each in the area and chart `region`
/// gives for it (the region of its surface; [`Placement::layout_area`] is
/// applied here). A decal whose surface `region` cannot find lays out in
/// no area and says so.
pub fn layout_with(
    spec: &MarkingSpec,
    inputs: &MarkingInputs,
    region: &Region<'_>,
) -> Result<MarkingLayout> {
    let one = |s: &MarkingSpec| -> Result<MarkingLayout> {
        let mut inputs = inputs.clone();
        let (area, chart) = region(s).unwrap_or(([0.0, 0.0], Chart::Flat));
        inputs.area_mm = s.placement.layout_area(area);
        // A turned or mirrored layout is no longer square to the wrap's
        // angles: its marks are placed as on a flat chart.
        inputs.chart = match chart {
            Chart::Wrap {
                radius_mm,
                centre,
                span,
                along_u,
            } if s.placement.rotation_mdeg == crate::units::Angle::ZERO && !s.placement.mirror => {
                Chart::Wrap {
                    radius_mm: radius_mm / s.placement.scale.max(1e-9),
                    centre,
                    span,
                    along_u,
                }
            }
            _ => Chart::Flat,
        };
        let mut laid = layout::run(s, &inputs)?;
        laid.placement = s.placement.clone();
        Ok(laid)
    };
    let mut out = one(spec)?;
    for decal in spec.decals.iter().take(MAX_DECALS) {
        let mut laid = one(decal)?;
        out.findings.append(&mut laid.findings);
        out.decals.push(laid);
    }
    Ok(out)
}

/// Lay out `spec` and its decals on `package`, resolving each decal's surface
/// region and Pin-1 corner quadrant from `package`'s lead contacts.
pub fn layout_on_package(
    library: &super::Library,
    package: Option<&super::PackageDefinition>,
    spec: &MarkingSpec,
    inputs: &MarkingInputs,
) -> Result<MarkingLayout> {
    let one = |s: &MarkingSpec| -> Result<MarkingLayout> {
        let mut inputs = inputs.clone();
        let (area, chart) = surface_region(library, package, s.area, &s.placement)
            .unwrap_or(([0.0, 0.0], Chart::Flat));
        inputs.area_mm = s.placement.layout_area(area);
        inputs.chart = match chart {
            Chart::Wrap {
                radius_mm,
                centre,
                span,
                along_u,
            } if s.placement.rotation_mdeg == crate::units::Angle::ZERO && !s.placement.mirror => {
                Chart::Wrap {
                    radius_mm: radius_mm / s.placement.scale.max(1e-9),
                    centre,
                    span,
                    along_u,
                }
            }
            _ => Chart::Flat,
        };
        if inputs.pin1_corner.is_none() {
            inputs.pin1_corner =
                package.and_then(|p| package_pin1_corner(library, p, s.area, &s.placement));
        }
        let mut laid = layout::run(s, &inputs)?;
        laid.placement = s.placement.clone();
        Ok(laid)
    };
    let mut out = one(spec)?;
    for decal in spec.decals.iter().take(MAX_DECALS) {
        let mut laid = one(decal)?;
        out.findings.append(&mut laid.findings);
        out.decals.push(laid);
    }
    Ok(out)
}

/// The planar marking surface (in package model coordinates) for `placement`
/// on `package`, if the surface is planar.
pub fn surface_plane(
    library: &super::Library,
    package: &super::PackageDefinition,
    area: AreaChoice,
    placement: &Placement,
) -> Option<super::model3d::MarkingArea> {
    use super::model3d::MarkingArea;
    use super::package_model::PackageModel;
    match &placement.on {
        SurfaceRef::Anchor { name } => match surface::package_anchor(package, name)?.geometry {
            SurfaceGeometry::Plane(a) => Some(a),
            SurfaceGeometry::Cylinder(_) => None,
        },
        SurfaceRef::Face { face } => face.of_box(package.envelope()).ok(),
        SurfaceRef::Model => match area {
            AreaChoice::Explicit { centre, size_nm } => {
                let [cx, cy] = centre.to_mm_f64();
                let [_, _, h] = package.envelope();
                MarkingArea::from_mm(
                    [cx, cy, h],
                    [0.0, 0.0, 1.0],
                    [1.0, 0.0, 0.0],
                    size_nm.map(Nm::to_mm_f64),
                )
                .ok()
            }
            AreaChoice::FromModel => match &package.model {
                PackageModel::PartFile(part) => {
                    part.derived.surfaces.iter().find_map(|a| match a.geometry {
                        SurfaceGeometry::Plane(plane) => Some(plane),
                        SurfaceGeometry::Cylinder(_) => None,
                    })
                }
                PackageModel::Library(model) => library
                    .model(model.model)
                    .and_then(|m| m.definition.marking_area),
                PackageModel::Envelope { .. } => {
                    let [l, w, h] = package.envelope();
                    MarkingArea::from_mm([0.0, 0.0, h], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [l, w])
                        .ok()
                }
                PackageModel::NoBody => None,
            },
        },
    }
}

/// Which corner (`[sx, sy]`, each `±1.0`) of `placement`'s layout chart sits
/// nearest `package`'s Pin-1 lead contact. Returns `None` when `package` has
/// no lead contacts or the marking surface is non-planar.
pub fn package_pin1_corner(
    library: &super::Library,
    package: &super::PackageDefinition,
    area: AreaChoice,
    placement: &Placement,
) -> Option<[f64; 2]> {
    let lead = package
        .leads
        .iter()
        .find(|l| {
            package
                .terminal(l.terminal)
                .is_some_and(|t| t.designation == "1" || t.designation.eq_ignore_ascii_case("A1"))
        })
        .or_else(|| package.leads.first())?;
    let plane = surface_plane(library, package, area, placement)?;
    let dot3 = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let cross3 = |a: [f64; 3], b: [f64; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let norm3 = |v: [f64; 3]| -> Option<[f64; 3]> {
        let l = dot3(v, v).sqrt();
        (l.is_finite() && l > 1e-9).then_some([v[0] / l, v[1] / l, v[2] / l])
    };
    let n = norm3(plane.normal)?;
    let u_proj = [
        plane.u_axis[0] - n[0] * dot3(plane.u_axis, n),
        plane.u_axis[1] - n[1] * dot3(plane.u_axis, n),
        plane.u_axis[2] - n[2] * dot3(plane.u_axis, n),
    ];
    let u = norm3(u_proj)?;
    let v = cross3(n, u);
    let [px, py] = lead.contact.to_mm_f64();
    let origin = plane.origin();
    let d = [px - origin[0], py - origin[1], -origin[2]];
    let offset = placement.offset_mm();
    let du = dot3(d, u) - offset[0];
    let dv = dot3(d, v) - offset[1];
    let (s, c) = (-placement.rotation_deg()).to_radians().sin_cos();
    let rx = c * du - s * dv;
    let ry = s * du + c * dv;
    let lu = if placement.mirror { -rx } else { rx };
    let lv = ry;
    let sx = if lu > 1e-6 { 1.0 } else { -1.0 };
    let sy = if lv > 1e-6 { 1.0 } else { -1.0 };
    Some([sx, sy])
}

/// The region and chart of `placement`'s surface on `package`: the model
/// area for [`SurfaceRef::Model`] (`area`'s explicit size, else
/// [`package_area`]), a box face of the form's envelope, or a named
/// anchor ([`surface::anchors`]).
pub fn surface_region(
    library: &super::Library,
    package: Option<&super::PackageDefinition>,
    area: AreaChoice,
    placement: &Placement,
) -> Option<([f64; 2], Chart)> {
    match &placement.on {
        SurfaceRef::Model => match area {
            AreaChoice::Explicit { size_nm, .. } => Some((size_nm.map(Nm::to_mm_f64), Chart::Flat)),
            AreaChoice::FromModel => package
                .and_then(|p| package_area(library, p))
                .map(|a| (a, Chart::Flat)),
        },
        SurfaceRef::Face { face } => {
            let package = package?;
            let envelope = package.envelope();
            let size = face.of_box_size(envelope);
            size.iter()
                .all(|s| positive(*s))
                .then_some((size, Chart::Flat))
        }
        SurfaceRef::Anchor { name } => {
            let found = surface::package_anchor(package?, name)?;
            surface::region(&found.geometry, placement)
        }
    }
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value <= MAX_AREA_MM
}

/// A stored size above zero and at most [`MAX_AREA_NM`].
fn positive_nm(value: Nm) -> bool {
    value > Nm::ZERO && value <= MAX_AREA_NM
}

/// Publish findings of a marking spec (`marking.template`): bounds,
/// template syntax, code schemes and sizes. They block publishing.
pub fn spec_findings(owner: DefinitionId, spec: &MarkingSpec) -> Vec<Finding> {
    let mut problems = Vec::new();
    if spec.decals.len() > MAX_DECALS {
        problems.push(format!(
            "a marking carries at most {MAX_DECALS} further decals"
        ));
    }
    if spec.decals.iter().any(|d| !d.decals.is_empty()) {
        problems.push("a marking's decals carry no decals of their own".into());
    }
    for (k, s) in spec.all().enumerate() {
        let whose = if k == 0 {
            String::new()
        } else {
            format!("decal {k}: ")
        };
        problems.extend(
            one_spec_problems(s)
                .into_iter()
                .map(|p| format!("{whose}{p}")),
        );
    }
    problems
        .into_iter()
        .map(|problem| {
            Finding::blocking(
                crate::diagnostics::FindingCode::MarkingTemplate,
                format!("Marking: {problem}."),
                vec![ObjectRef::Definition { id: owner }],
                Stage::Publish,
            )
        })
        .collect()
}

fn one_spec_problems(spec: &MarkingSpec) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(problem) = spec.placement.problem() {
        problems.push(problem);
    }
    if spec.items.len() > MAX_MARKING_ITEMS {
        problems.push(format!("a marking lists at most {MAX_MARKING_ITEMS} items"));
    }
    if spec.min_text_height_nm.is_some_and(|h| !positive_nm(h)) {
        problems.push("the minimum text height must be a positive size".into());
    }
    if spec.text_height_nm.is_some_and(|h| !positive_nm(h)) {
        problems.push("the text height must be a positive size".into());
    }
    if let AreaChoice::Explicit { centre, size_nm } = spec.area
        && (!size_nm.iter().all(|s| positive_nm(*s))
            || ![centre.x_nm, centre.y_nm]
                .iter()
                .all(|c| c.abs() <= MAX_AREA_NM))
    {
        problems.push("the explicit marking area needs a finite centre and positive size".into());
    }
    for (index, item) in spec.items.iter().enumerate() {
        let n = index + 1;
        match item {
            MarkingItem::Text {
                template,
                height_nm,
                ..
            } => {
                if template.0.len() > MAX_TEMPLATE {
                    problems.push(format!(
                        "item {n}: a template is at most {MAX_TEMPLATE} bytes"
                    ));
                } else if let Err(problem) = template::parse(&template.0) {
                    problems.push(format!("item {n}: {problem} in \"{}\"", template.0));
                }
                if height_nm.is_some_and(|h| !positive_nm(h)) {
                    problems.push(format!("item {n}: the text height must be a positive size"));
                }
            }
            MarkingItem::Code { scheme, .. } => {
                if let Some(problem) = scheme.problem() {
                    problems.push(format!("item {n}: {problem}"));
                }
            }
            MarkingItem::Artwork {
                size_nm, licence, ..
            } => {
                if !size_nm.iter().all(|s| positive_nm(*s)) {
                    problems.push(format!("item {n}: artwork needs a positive size"));
                }
                if licence
                    .as_ref()
                    .is_some_and(|l| l.len() > MAX_LABEL || l.chars().any(char::is_control))
                {
                    problems.push(format!(
                        "item {n}: an artwork licence is at most {MAX_LABEL} bytes of text"
                    ));
                }
            }
            MarkingItem::Code2d {
                payload, size_nm, ..
            } => {
                if payload.0.len() > MAX_TEMPLATE {
                    problems.push(format!(
                        "item {n}: a payload template is at most {MAX_TEMPLATE} bytes"
                    ));
                } else if let Err(problem) = template::parse(&payload.0) {
                    problems.push(format!("item {n}: {problem} in \"{}\"", payload.0));
                }
                if !(*size_nm > Nm::ZERO && *size_nm <= MAX_CODE_NM) {
                    problems.push(format!(
                        "item {n}: a 2D code's side is a positive size of at most {MAX_CODE_MM} mm"
                    ));
                }
            }
            MarkingItem::Polarity { .. }
            | MarkingItem::Bands { .. }
            | MarkingItem::Electrolytic { .. } => {}
        }
    }
    problems
}

/// The marking area size a package's model offers, mm: a library model's
/// `marking_area`, a part file's first marking surface, otherwise the
/// envelope's length and width. `None` when there is none.
pub fn package_area(
    library: &super::Library,
    package: &super::PackageDefinition,
) -> Option<[f64; 2]> {
    use super::package_model::PackageModel;
    let size = match &package.model {
        PackageModel::Library(model) => library
            .model(model.model)
            .and_then(|m| m.definition.marking_area)
            .map(|area| area.size())?,
        PackageModel::PartFile(part) => part.default_area()?,
        PackageModel::Envelope { .. } => {
            let [l, w, _] = package.envelope();
            [l, w]
        }
        PackageModel::NoBody => return None,
    };
    size.iter().all(|s| positive(*s)).then_some(size)
}
