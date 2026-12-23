//! The KiCad translator as entries (`kicad.*`, `library.match_generators`):
//! building blocks a plugin calls, never an import of their own (founder
//! decision, 25 November 2026: no menu item, palette command or command
//! line imports a KiCad project).
//!
//! - `kicad.read` reads a KiCad project the host attached to the session,
//!   by its title (never a path), once, and keeps it under a handle.
//! - `library.match_generators` says which shipped presets make a package.
//! - `kicad.compare_copper` compares a footprint's copper with a source
//!   part's.
//! - `kicad.build` builds the project from what was read, each part made as
//!   chosen; with no choices it is the import (`kicad_import::import`).
use super::{Error, Result, Session};
use crate::kicad_import::{self, Choice, Choices, Source};
use crate::kicad_models::presets::{Ask, Presets};
pub use crate::kicad_models::presets::MountingStyle;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::fabrication::ProfileChoice;
use sparksmith_core::library::Pad;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// The reads a session keeps at once; reading another releases the oldest.
pub const MAX_HELD: usize = 4;
/// Bytes a session keeps of read projects, all together.
pub const MAX_HELD_BYTES: usize = 64 << 20;
/// The longest title or handle a call may give, bytes.
const MAX_NAME: usize = 256;
/// The parts one build may name.
const MAX_CHOICES: usize = 10_000;
/// The undo step a build into the open project makes.
const IMPORT_STEP: &str = "Import a KiCad project";
/// The lands one match may give.
const MAX_LANDS: usize = 4_096;
/// The parameter constraints one match may give.
const MAX_PARAMS: usize = 64;

/// KiCad projects a host attached for a run: named by title. The host
/// alone knows where each is; a call never names a path.
pub trait KicadSources: Send {
    /// The attached projects' titles, in order.
    fn titles(&self) -> Vec<String>;
    /// Where `title`'s board, project file or folder is, for the session to
    /// read (the host's own knowledge; never shown to a caller).
    fn locate(&self, title: &str) -> std::result::Result<PathBuf, String>;
}

/// What a session holds of KiCad projects.
#[derive(Default)]
pub(super) struct Kicad {
    sources: Option<Box<dyn KicadSources>>,
    /// Reads by handle, oldest first.
    held: Vec<(String, Source)>,
    next: u64,
    presets: Presets,
}

fn refused(code: &str, message: String) -> Error {
    Error::refused(Box::new(crate::front::Error {
        code: code.to_owned(),
        message,
        ..crate::front::Error::default()
    }))
}

fn named(what: &str, text: &str) -> Result<()> {
    if text.is_empty() || text.len() > MAX_NAME || text.chars().any(char::is_control) {
        return Err(refused(
            "kicad.name",
            format!("give {what} as printable text of at most {MAX_NAME} bytes"),
        ));
    }
    Ok(())
}

/// `kicad.read`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadParams {
    /// The title of a KiCad project the host attached to this session.
    pub source: String,
}

/// `kicad.read`'s answer: the handle, and the tables.
#[derive(Serialize, JsonSchema)]
pub(super) struct ReadReply {
    /// What later calls name this read by.
    handle: String,
    sheets: Vec<SheetRow>,
    symbols: Vec<SymbolRow>,
    footprints: Vec<FootprintRow>,
    /// The distinct parts the footprints are, as a build makes them; a
    /// build's choice names a part by its index here.
    parts: Vec<PartRow>,
    nets: Vec<NetRow>,
    /// The project file's rules, when it has them.
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<RulesRow>,
    /// What the reader did not understand, or reads otherwise than KiCad:
    /// each case with its count.
    not_understood: Vec<CaseRow>,
}

#[derive(Serialize, JsonSchema)]
struct SheetRow {
    name: String,
    file: String,
}

#[derive(Serialize, JsonSchema)]
struct SymbolRow {
    lib_id: String,
    pins: usize,
    power: bool,
    uses: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
struct FootprintRow {
    reference: String,
    lib_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    part_number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    manufacturer: Option<String>,
    back: bool,
    at_mm: [f64; 2],
    angle_deg: f64,
    pads: usize,
    part: usize,
}

#[derive(Serialize, JsonSchema)]
struct PartRow {
    index: usize,
    lib_id: String,
    /// Null when it has none: every part has the key, so a list of the
    /// parts' values (`/parts/*/value`) stays aligned with the parts.
    value: Option<String>,
    /// Null when it has none, as `value`.
    part_number: Option<String>,
    /// The manufacturer its first footprint names; null when none, as
    /// `value`.
    manufacturer: Option<String>,
    /// Its `Datasheet` field when it is a web link: listed for the person
    /// to open, never fetched by the app. Null otherwise, as `value`.
    datasheet_url: Option<String>,
    /// Its `Datasheet` field when it names a PDF inside the project
    /// folder: the path relative to it, `/`-separated. Null otherwise,
    /// and for a name that leaves the folder (`..`, an absolute path, any
    /// variable but the project's own).
    datasheet_file: Option<String>,
    prefix: String,
    /// Its lands in the footprint's frame, as `library.match_generators`
    /// and `kicad.compare_copper` take them.
    lands: Vec<Pad>,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    /// Why it needs no body, as its source has it.
    #[serde(skip_serializing_if = "Option::is_none")]
    no_body: Option<String>,
    uses: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
struct NetRow {
    name: String,
    pads: usize,
}

#[derive(Serialize, JsonSchema)]
struct RulesRow {
    classes: Vec<String>,
    patterns: usize,
    assignments: usize,
}

#[derive(Serialize, JsonSchema)]
struct CaseRow {
    code: String,
    title: String,
    count: usize,
    /// Whether what it counts was not imported (the engine or a bound
    /// refused it): an import with any is partial.
    refused: bool,
}

/// `library.match_generators`: what is known of a package; any may be left
/// out.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MatchParams {
    /// Its lands, footprint-local (a `kicad.read` part's `lands`).
    #[serde(default)]
    pub lands: Option<Vec<Pad>>,
    /// Its terminal count.
    #[serde(default)]
    pub terminals: Option<usize>,
    /// Its lead pitch (as drawn) or least land spacing. A length
    /// as the surface takes one: millimetres, or text with a unit
    /// (`"0.5mm"`, `"500um"`).
    #[serde(default)]
    pub pitch: Option<sparksmith_core::units::Length>,
    /// A package name it should carry (`SOT-23-5`).
    #[serde(default)]
    pub package: Option<String>,
    /// The manufacturer part number.
    #[serde(default)]
    pub part_number: Option<String>,
    /// The designator prefix (`R`, `U`): a preset declares the ones it takes.
    #[serde(default)]
    pub prefix: Option<String>,
    /// The package's PCB mounting style (`surface_mount`, `through_hole`, or `mixed`).
    #[serde(default)]
    pub mounting: Option<MountingStyle>,
    /// Optional generator parameter constraints (e.g. `{"sides": "four"}`):
    /// presets declaring a contradicting value for a constrained parameter are
    /// excluded.
    #[serde(default)]
    pub params: BTreeMap<String, String>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct MatchReply {
    /// Every shipped preset, each with why it fits or not.
    presets: Vec<MatchRow>,
    /// The preset an import makes these lands with (`generator/preset`).
    #[serde(skip_serializing_if = "Option::is_none")]
    chosen: Option<String>,
    /// Why none is chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    unchosen: Option<String>,
    /// When no preset fits: those that miss one criterion other than the
    /// terminal count or mounting style and that the code or the part number
    /// names, in the rows' order, at most [`MAX_NEAR`]. Empty when any preset fits.
    near: Vec<NearRow>,
}

/// The near fits a reply lists at most.
const MAX_NEAR: usize = 32;

#[derive(Serialize, JsonSchema)]
struct NearRow {
    generator: String,
    preset: String,
    /// The one criterion it misses (`pitch`, `lands`, `package`, `part_number`).
    misses: Vec<&'static str>,
    why: String,
}

#[derive(Serialize, JsonSchema)]
struct MatchRow {
    name: String,
    generator: String,
    preset: String,
    fits: bool,
    why: String,
    /// The criteria asked that it fails (`terminals`, `mounting`, `params`,
    /// `pitch`, `lands`, `package`, `part_number`); empty when it fits.
    misses: Vec<&'static str>,
    /// The preset's actual PCB mounting style, derived from its electrical pads.
    #[serde(skip_serializing_if = "Option::is_none")]
    mounting: Option<MountingStyle>,
}

/// `kicad.compare_copper`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareParams {
    /// A footprint of this project's library.
    pub part: sparksmith_core::FootprintRef,
    /// A `kicad.read` handle.
    pub source: String,
    /// The source part, by its index among the read's parts.
    pub source_part: usize,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct CompareReply {
    identical: bool,
    differences: Vec<String>,
}

/// How one part is made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Make {
    /// As the import decides.
    Auto,
    /// A project part of the source's own lands.
    SourceLands,
    /// This shipped preset (`generator/preset`), when its lands fit.
    Preset(String),
    /// This revision of the open project's library (the component's lineage
    /// and revision), placed as that part, not made again: copied with its
    /// closure and posed on the source's lands. Its copper may differ from
    /// the file's; `kicad.compare_copper` says how.
    Library(sparksmith_core::ComponentRef),
}

/// One part's choice.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartChoice {
    /// The part, by its index among the read's parts.
    pub part: usize,
    pub make: Make,
}

/// `kicad.build`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildParams {
    /// The revision of the last reply; refused as stale when the document
    /// has moved since.
    pub expected_revision: u64,
    /// A `kicad.read` handle; released by the build.
    pub source: String,
    /// How parts are made; a part not named is made as the import decides.
    #[serde(default)]
    pub parts: Vec<PartChoice>,
    /// The fab profile the board's rules start from; the one a new board
    /// takes when left out.
    #[serde(default)]
    pub profile: Option<ProfileChoice>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct BuildReply {
    /// The new project's revision.
    revision: u64,
    /// What the build did, counted, with the cases it did not understand.
    report: Vec<CaseRow>,
    /// The report for people: counts only, no names from the file.
    summary: String,
    /// How each of the read's parts was made, by its index: what
    /// `kicad.compare_copper` then holds against the source.
    parts: Vec<BuiltPart>,
}

/// One part as the build made it.
#[derive(Serialize, JsonSchema)]
struct BuiltPart {
    part: usize,
    /// Placed as the library part it was chosen as (a copy an origin names).
    library: bool,
    /// Why a library part chosen for it was not placed, so it was made of
    /// the file's lands; null otherwise, so `/parts/*/refused` stays
    /// aligned.
    refused: Option<String>,
    /// The footprint its first use placed; null when it has none, so
    /// `/parts/*/footprint` stays aligned with the parts.
    footprint: Option<sparksmith_core::FootprintRef>,
    /// The generator that made it (`generator/preset`, or the generator
    /// alone); absent for a part of the source's own lands.
    #[serde(skip_serializing_if = "Option::is_none")]
    generator: Option<String>,
}

/// A `Datasheet` field that is a web link (`http` or `https`), as written.
fn datasheet_url(field: &str) -> Option<String> {
    let field = field.trim();
    let lower = field.to_ascii_lowercase();
    ((lower.starts_with("https://") || lower.starts_with("http://"))
        && !field.contains(char::is_whitespace))
    .then(|| field.to_owned())
}

/// A `Datasheet` field that names a PDF inside the project folder: the
/// path relative to it, `/`-separated. KiCad's `${KIPRJMOD}` is the
/// folder; an absolute path, another variable, a drive, `.` or `..` leave
/// it, and are not taken.
fn datasheet_file(field: &str) -> Option<String> {
    let field = field.trim().replace('\\', "/");
    if datasheet_url(&field).is_some() {
        return None;
    }
    let relative = field
        .strip_prefix("${KIPRJMOD}/")
        .or_else(|| field.strip_prefix("$(KIPRJMOD)/"))
        .unwrap_or(&field);
    let parts: Vec<&str> = relative.split('/').collect();
    let inside = !relative.is_empty()
        && !relative.starts_with('/')
        && !relative.contains('$')
        && !relative.contains(':')
        && parts
            .iter()
            .all(|p| !p.is_empty() && *p != "." && *p != "..");
    let pdf = relative.to_ascii_lowercase().ends_with(".pdf");
    (inside && pdf).then(|| relative.to_owned())
}

fn cases(report: &sparksmith_kicad::Report) -> Vec<CaseRow> {
    report
        .rows()
        .into_iter()
        .map(|row| CaseRow {
            code: row.code.to_owned(),
            title: row.title.to_owned(),
            count: row.count,
            refused: row.fidelity == sparksmith_kicad::Fidelity::Refused,
        })
        .collect()
}

impl Session {
    /// Lend the session KiCad projects for `kicad.read`, answering with
    /// what was attached before. What was read of the earlier ones is
    /// released.
    pub fn attach_kicad(
        &mut self,
        sources: Option<Box<dyn KicadSources>>,
    ) -> Option<Box<dyn KicadSources>> {
        self.kicad.held.clear();
        std::mem::replace(&mut self.kicad.sources, sources)
    }

    fn held(&self, handle: &str) -> Result<&Source> {
        named("the read's handle", handle)?;
        self.kicad
            .held
            .iter()
            .find(|(h, _)| h == handle)
            .map(|(_, s)| s)
            .ok_or_else(|| {
                refused(
                    "kicad.unknown_handle",
                    format!(
                        "no read is held as `{handle}`: it was built, released by newer reads, or never made; read the project again"
                    ),
                )
            })
    }

    /// `kicad.read`.
    pub(super) fn kicad_read(&mut self, params: ReadParams) -> Result<Value> {
        named("an attached project's title", &params.source)?;
        let Some(sources) = &self.kicad.sources else {
            return Err(refused(
                "kicad.no_sources",
                "this session has no KiCad project attached; the person attaches one, by dropping or picking it".into(),
            ));
        };
        if !sources.titles().contains(&params.source) {
            return Err(refused(
                "kicad.no_such_source",
                format!(
                    "no attached KiCad project is titled `{}`; the attached ones are {:?}",
                    params.source,
                    sources.titles()
                ),
            ));
        }
        let path = sources
            .locate(&params.source)
            .map_err(|why| refused("kicad.read", why))?;
        let source = kicad_import::read(&path).map_err(|why| refused("kicad.read", why))?;
        let inventory = source
            .inventory()
            .map_err(|why| refused("kicad.read", why))?;
        if source.len() > MAX_HELD_BYTES {
            return Err(refused(
                "kicad.too_large",
                format!(
                    "the project's files are {} bytes, more than the {MAX_HELD_BYTES} a session keeps",
                    source.len()
                ),
            ));
        }
        let held = &mut self.kicad.held;
        while held.len() >= MAX_HELD
            || !held.is_empty()
                && held.iter().map(|(_, s)| s.len()).sum::<usize>() + source.len() > MAX_HELD_BYTES
        {
            held.remove(0);
        }
        self.kicad.next += 1;
        let handle = format!("kicad-{}", self.kicad.next);
        held.push((handle.clone(), source));
        let reply = ReadReply {
            handle,
            sheets: inventory
                .sheets
                .into_iter()
                .map(|s| SheetRow {
                    name: s.name,
                    file: s.file,
                })
                .collect(),
            symbols: inventory
                .symbols
                .into_iter()
                .map(|s| SymbolRow {
                    lib_id: s.lib_id,
                    pins: s.pins,
                    power: s.power,
                    uses: s.uses,
                })
                .collect(),
            footprints: inventory
                .footprints
                .into_iter()
                .map(|f| FootprintRow {
                    reference: f.reference,
                    lib_id: f.lib_id,
                    value: f.value,
                    part_number: f.mpn,
                    manufacturer: f.manufacturer,
                    back: f.back,
                    at_mm: f.at_mm,
                    angle_deg: f.angle_deg,
                    pads: f.pads,
                    part: f.part,
                })
                .collect(),
            parts: inventory
                .parts
                .into_iter()
                .enumerate()
                .map(|(index, p)| PartRow {
                    index,
                    lib_id: p.lib_id,
                    value: p.value,
                    part_number: p.mpn,
                    manufacturer: p.manufacturer,
                    datasheet_url: p.datasheet.as_deref().and_then(datasheet_url),
                    datasheet_file: p.datasheet.as_deref().and_then(datasheet_file),
                    prefix: p.prefix,
                    lands: p.lands,
                    symbol: p.symbol,
                    no_body: p.no_body.map(str::to_owned),
                    uses: p.uses,
                })
                .collect(),
            nets: inventory
                .nets
                .into_iter()
                .map(|n| NetRow {
                    name: n.name,
                    pads: n.pads,
                })
                .collect(),
            rules: inventory.rules.map(|r| RulesRow {
                classes: r.classes,
                patterns: r.patterns,
                assignments: r.assignments,
            }),
            not_understood: cases(&inventory.report),
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// `library.match_generators`.
    pub(super) fn match_generators(&mut self, params: MatchParams) -> Result<Value> {
        if params.lands.as_ref().is_some_and(|l| l.len() > MAX_LANDS) {
            return Err(refused(
                "kicad.match",
                format!("give at most {MAX_LANDS} lands"),
            ));
        }
        if params.params.len() > MAX_PARAMS {
            return Err(refused(
                "kicad.match",
                format!("give at most {MAX_PARAMS} parameter constraints"),
            ));
        }
        for text in [&params.package, &params.part_number, &params.prefix]
            .into_iter()
            .flatten()
        {
            named("a package, part number or prefix", text)?;
        }
        for (key, value) in &params.params {
            named("a parameter name", key)?;
            named("a parameter value", value)?;
        }
        let pitch = params.pitch.map(|p| p.0.to_mm_f64());
        if pitch.is_some_and(|p| !(p > 0.0 && p < 1e3)) {
            return Err(refused(
                "kicad.match",
                "give the pitch as a positive length below 1000 mm".into(),
            ));
        }
        let ask = Ask {
            pads: params.lands.as_deref(),
            prefix: params.prefix.as_deref(),
            terminals: params.terminals,
            pitch_mm: pitch,
            package: params.package.as_deref(),
            mpn: params.part_number.as_deref(),
            mounting: params.mounting,
            params: (!params.params.is_empty()).then_some(&params.params),
        };
        let engine = &self.engine;
        let (rows, chosen) = self
            .kicad
            .presets
            .assess(engine, &ask)
            .map_err(|why| refused("kicad.match", why))?;
        let near = rows
            .iter()
            .filter(|a| a.near)
            .take(MAX_NEAR)
            .map(|a| NearRow {
                generator: a.generator.clone(),
                preset: a.preset.clone(),
                misses: a.misses.clone(),
                why: a.why.clone(),
            })
            .collect();
        let reply = MatchReply {
            presets: rows
                .into_iter()
                .map(|a| MatchRow {
                    name: a.name,
                    generator: a.generator,
                    preset: a.preset,
                    fits: a.fits,
                    why: a.why,
                    misses: a.misses,
                    mounting: a.mounting,
                })
                .collect(),
            near,
            chosen: chosen.as_ref().ok().cloned(),
            unchosen: chosen.err(),
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// `kicad.compare_copper`.
    pub(super) fn compare_copper(&mut self, params: CompareParams) -> Result<Value> {
        let inventory = self
            .held(&params.source)?
            .inventory()
            .map_err(|why| refused("kicad.compare", why))?;
        let part = inventory.parts.get(params.source_part).ok_or_else(|| {
            refused(
                "kicad.compare",
                format!(
                    "the read has {} parts; no part {}",
                    inventory.parts.len(),
                    params.source_part
                ),
            )
        })?;
        let footprint = self
            .engine
            .project()
            .library
            .footprint(params.part)
            .ok_or_else(|| {
                refused(
                    "kicad.compare",
                    "no such footprint revision in this project's library".into(),
                )
            })?;
        let compared = crate::kicad_models::compare_copper(&footprint.definition.pads, &part.lands);
        Ok(serde_json::to_value(CompareReply {
            identical: compared.identical,
            differences: compared.differences,
        })?)
    }

    /// `kicad.build`: the project read under `source`, built as the new
    /// project of this session; the read is released.
    pub(super) fn kicad_build(&mut self, params: BuildParams) -> Result<Value> {
        // The project this session started is filled, not replaced, while
        // nothing but its library and drafts (what this run's parts made)
        // changed since: they stay where they are. Any other unsaved work
        // is refused, never discarded.
        self.engine.check_revision(params.expected_revision)?;
        let fill = self.started_untouched();
        self.host_allows(!fill)?;
        if params.parts.len() > MAX_CHOICES {
            return Err(refused(
                "kicad.build",
                format!("name at most {MAX_CHOICES} parts"),
            ));
        }
        let source = self.held(&params.source)?.clone();
        let parts = source
            .inventory()
            .map_err(|why| refused("kicad.build", why))?
            .parts
            .len();
        let mut choices = Choices::new();
        for choice in params.parts {
            if choice.part >= parts {
                return Err(refused(
                    "kicad.build",
                    format!("the read has {parts} parts; no part {}", choice.part),
                ));
            }
            let make = match choice.make {
                Make::Auto => Choice::Auto,
                Make::SourceLands => Choice::SourceLands,
                Make::Preset(name) => {
                    named("a preset", &name)?;
                    Choice::Preset(name)
                }
                Make::Library(component) => {
                    if self.engine.project().library.component(component).is_none() {
                        return Err(refused(
                            "kicad.build",
                            format!(
                                "the library holds no component {} revision {}",
                                component.id.0, component.revision.0
                            ),
                        ));
                    }
                    Choice::Library(component)
                }
            };
            if choices.insert(choice.part, make).is_some() {
                return Err(refused(
                    "kicad.build",
                    format!("part {} is named twice", choice.part),
                ));
            }
        }
        let profile = match params.profile {
            Some(ProfileChoice::Profile(profile)) => *profile,
            Some(ProfileChoice::Id(id)) => {
                sparksmith_io::rule_profiles::for_new_board_from_env(Some(&id))?
            }
            None => sparksmith_io::rule_profiles::for_new_board_from_env(None)?,
        };
        let runtime = self
            .engine
            .generator_runtime()
            .cloned()
            .unwrap_or_else(super::generators::session_runtime);
        let built = kicad_import::build(
            fill.then(|| self.engine.fork()),
            &source,
            &profile,
            Some(runtime),
            &mut self.kicad.presets,
            &choices,
            Some(std::sync::Arc::new(self.engine.project().library.clone())),
        )
        .map_err(|why| refused("kicad.build", why))?;
        let inventory = source
            .inventory()
            .map_err(|why| refused("kicad.build", why))?;
        let project = built.engine.project();
        let made: Vec<BuiltPart> = inventory
            .parts
            .iter()
            .enumerate()
            .map(|(part, row)| {
                let instance = row
                    .uses
                    .first()
                    .and_then(|r| project.instance_by_designator(r));
                let footprint = instance
                    .and_then(|i| sparksmith_core::instances::resolve(&project.library, i).ok())
                    .and_then(|r| r.physical)
                    .map(|p| sparksmith_core::FootprintRef {
                        id: p.footprint.id,
                        revision: p.footprint.revision,
                    });
                let generator = instance.and_then(|i| {
                    project
                        .library
                        .generated
                        .iter()
                        .find(|g| g.root.id == i.component.id)
                        .map(|g| match &g.from.preset {
                            Some(preset) => format!("{}/{preset}", g.from.generator),
                            None => g.from.generator.clone(),
                        })
                });
                // Placed from a library: a copy an origin names, or the chosen
                // part itself, which the run's project already holds.
                let library = instance.is_some_and(|i| {
                    project
                        .library
                        .origins
                        .iter()
                        .any(|o| o.local.id == i.component.id)
                        || matches!(choices.get(&part), Some(Choice::Library(c)) if c.id == i.component.id)
                });
                let chosen = matches!(choices.get(&part), Some(Choice::Library(_)));
                let refused = (chosen && !library)
                    .then(|| {
                        let first = row.uses.first()?;
                        built
                            .report
                            .details()
                            .iter()
                            .find(|d| {
                                &d.footprint == first
                                    && d.placeholder
                                        == Some(sparksmith_kicad::report::Placeholder::LibraryPartRefused)
                            })
                            .map(|d| d.path.clone())
                    })
                    .flatten();
                BuiltPart {
                    part,
                    library,
                    refused,
                    footprint,
                    generator,
                }
            })
            .collect();
        if fill {
            // Built on a fork of the run's project: what it made lands as
            // one edit at the caller's revision, which one undo takes back,
            // and refused, never overwritten, if the project moved since.
            // The project stays the run's, unsaved.
            self.engine
                .adopt_built(params.expected_revision, built.engine, IMPORT_STEP)?;
        } else {
            self.engine.replace_document(built.engine.to_file())?;
            self.path = None;
            self.disk = None;
            self.unsaved = None;
            self.host_changed(super::FileChange::New {
                revision: self.engine.revision(),
            });
        }
        self.started = None;
        self.kicad.held.retain(|(h, _)| *h != params.source);
        Ok(serde_json::to_value(BuildReply {
            revision: self.engine.revision(),
            report: cases(&built.report),
            summary: built.report.summary(),
            parts: made,
        })?)
    }
}

#[cfg(test)]
#[path = "kicad_tests.rs"]
mod tests;
