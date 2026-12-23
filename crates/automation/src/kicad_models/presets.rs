//! The shipped generators' presets, indexed by manifest revision: which package a
//! source footprint's lands are ([`Presets::identify`]). The part itself is
//! made by the preset's generator with the source's lands as its land
//! pattern ([`super::parts`]), so identifying a package never changes a pad.
use super::lands::{self, Fit, Lands, Polarity};
use super::{BTreeMap, Engine, ModelPlacement, Pad};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sparksmith_core::ids::ContentHash;
use sparksmith_core::library::PadKind;
use sparksmith_core::library::generated::{self, GeneratorRuntime, expand};
use sparksmith_core::library::package_fit::land_miss;
use sparksmith_core::units::Nm;
use sparksmith_generators::abi::v1;
use sparksmith_io::generator_bundle::GeneratorBundle;
use sparksmith_io::shipped::Shelf;
use sparksmith_io::shipped::ShippedLibrary;
use sparksmith_kicad::models::Facts;
use std::path::{Path, PathBuf};
use std::sync::Arc;

// A preset identifies the *package*; its lands are one design choice among
// many (designers size lands and pad spans for their process). Matching
// therefore holds land centres to a package-relative bound, the land
// pattern's overall extent (which carries the body size) moderately, and
// single land sizes only loosely ([`lands`] says how lands pair).

/// Least bound on each land centre's distance from the preset's, after the
/// best common translation and quarter turn: 0.15 mm.
pub(super) const CENTRE_FLOOR_NM: f64 = 150_000.0;
/// The bound grows to this fraction of the preset's smallest centre-to-centre
/// distance (its pitch, or a two-pad part's span) when that is larger. 15%
/// admits common chip land spans (a 0603 chip's pads 1.3 to 1.65 mm apart).
pub(super) const CENTRE_FRACTION: f64 = 0.15;
/// Lands of at most this many pads need a preset of the designator's prefix
/// or the footprint's name.
const PREFIX_REQUIRED_MAX_PADS: usize = 2;
/// Presets whose centre errors differ by at most 1 µm are equally near.
const TIE_NM: f64 = 1_000.0;
/// A footprint's body outline tells a preset when its extent is within this
/// fraction of the preset's body along each axis ...
const BODY_FRACTION: f64 = 0.15;
/// ... and the next preset's is at least this fraction further off.
const BODY_MARGIN: f64 = 0.02;
/// A name or alias names a preset in a footprint's name only when it has
/// at least this many letters and digits, one of them a digit (so "module"
/// or "size B" never do).
const MIN_NAME_CHARS: usize = 4;

pub(super) struct Candidate {
    pub(super) bundle: Arc<GeneratorBundle>,
    /// What matching and the build read of the preset's generation.
    pub(super) shape: Shape,
    /// The generator's name in the shipped library and the preset's key.
    pub(super) generator: String,
    pub(super) preset: String,
    pub(super) scope: v1::Scope,
    /// The preset's own parameters.
    pub(super) params: v1::Params,
    lands: Lands,
    tolerance_nm: f64,
    pub(super) name: String,
    /// The preset's key and aliases, as letters and digits in upper case.
    names: Vec<String>,
    /// The same names as declared, in upper case with each run of
    /// separators one `-` ([`spell`]): where a name's parts begin.
    spelled: Vec<String>,
    /// The choices the preset makes away from its generator's defaults
    /// (`socket` of a header's style, `black` of a shroud's colour), in
    /// lower case: a variant whose lands are another preset's too.
    departures: Vec<String>,
}

/// Physical PCB mounting style of a package or generator preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MountingStyle {
    SurfaceMount,
    ThroughHole,
    Mixed,
}

impl MountingStyle {
    /// Human-readable label for match explanations.
    pub fn label(self) -> &'static str {
        match self {
            Self::SurfaceMount => "surface-mount",
            Self::ThroughHole => "through-hole",
            Self::Mixed => "mixed-mount",
        }
    }
}

impl Candidate {
    /// Count of distinct electrical package terminals on this preset,
    /// excluding mechanical / mounting pads that have no terminal binding.
    /// Falls back to physical land count only for mechanical-only parts with
    /// zero electrical terminals (e.g. fiducials or standoffs).
    fn electrical_terminal_count(&self) -> usize {
        let count = self
            .shape
            .terminals
            .iter()
            .filter(|t| !t.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        if count > 0 { count } else { self.lands.len() }
    }

    /// Derive the preset's mounting style from its electrical pads.
    /// Inspects pads whose index has a non-empty entry in `self.shape.terminals`,
    /// falling back to all pads that are not `PadKind::NonPlatedHole` and not
    /// `PadKind::Fiducial`. NPTH locating holes on an SMT part never make it
    /// through-hole or mixed.
    pub(crate) fn mounting_style(&self) -> Option<MountingStyle> {
        let has_declared_terminals = self.shape.terminals.iter().any(|t| !t.is_empty());
        let mut has_smd = false;
        let mut has_pth = false;
        for (idx, pad) in self.shape.pads.iter().enumerate() {
            let is_electrical = if has_declared_terminals {
                self.shape
                    .terminals
                    .get(idx)
                    .is_some_and(|t| !t.is_empty())
            } else {
                !matches!(pad.kind, PadKind::NonPlatedHole | PadKind::Fiducial)
            };
            if !is_electrical {
                continue;
            }
            match pad.kind {
                PadKind::Smd | PadKind::ExposedThermal => has_smd = true,
                PadKind::PlatedThrough => has_pth = true,
                PadKind::NonPlatedHole | PadKind::Fiducial | PadKind::Mechanical => {}
            }
        }
        match (has_smd, has_pth) {
            (true, false) => Some(MountingStyle::SurfaceMount),
            (false, true) => Some(MountingStyle::ThroughHole),
            (true, true) => Some(MountingStyle::Mixed),
            (false, false) => None,
        }
    }
}

/// What matching and the build read of a preset's generation, and nothing
/// more: the preset index keeps this, never a whole generation (a part is
/// generated whole only when it is built, [`super::parts`]).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Shape {
    /// The land pattern its footprint expands to (`expand::land_pattern`).
    pub(super) pads: Vec<Pad>,
    /// Each footprint pad's package terminal, in the footprint's order.
    pub(super) terminals: Vec<String>,
    /// Each package terminal's component terminal; empty for a package.
    pub(super) binding: Vec<(String, String)>,
    /// The component's designator prefix; `None` for a package.
    pub(super) prefix: Option<String>,
    /// Each lead's key and contact point, nanometres.
    pub(super) leads: Vec<(String, [i64; 3])>,
    /// The polar pads' polarity, by pad label.
    polarity: BTreeMap<String, Polarity>,
    /// The body's length and width (the package envelope), millimetres.
    body_mm: [f64; 2],
    /// The courtyard's extent, millimetres.
    courtyard_mm: Option<[f64; 2]>,
}

/// One preset in the index: its key, scope and parameters, the names and
/// departures matching reads, and its [`Shape`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Indexed {
    key: String,
    scope: v1::Scope,
    params: v1::Params,
    names: Vec<String>,
    #[serde(default)]
    spelled: Vec<String>,
    departures: Vec<String>,
    shape: Shape,
}

/// The preset index of one generator bundle: [`INDEX_FILE`] beside its
/// manifest, written by `cargo xtask generators build --ship` and compared
/// by `generators check`; or the same, made live and kept in the user's
/// cache. It is used only for the bundle (`generator.json`'s hash) and the
/// format it was built from; otherwise the presets are generated live.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Index {
    pub(crate) format: u32,
    pub(crate) bundle: ContentHash,
    pub(crate) presets: Vec<Indexed>,
}

/// The preset index's file in a generator's bundle folder.
pub(crate) const INDEX_FILE: &str = "presets.json";
/// The index format this program writes and reads.
pub(crate) const INDEX_FORMAT: u32 = 2;
/// Largest index read.
const INDEX_BYTES: u64 = 32 * 1024 * 1024;
#[derive(Default)]
pub(crate) struct Presets {
    /// The runtime the importer chose; else the
    /// engine's, else the process's.
    runtime: Option<Arc<dyn GeneratorRuntime + Send + Sync>>,
    candidates: Option<Vec<Candidate>>,
    revision: Option<Vec<(String, ContentHash)>>,
    // Partial candidates are private until every eligible preset is indexed.
    partial: Vec<Candidate>,
    next_generator: usize,
    active: Option<(Arc<GeneratorBundle>, v1::Description, usize)>,
    permanent_failure: Option<String>,
    refresh: bool,
    matches: BTreeMap<ContentHash, Result<Found, Miss>>,
    /// The active generator's presets generated live so far, kept in
    /// the cache once all are.
    live: Vec<Indexed>,
    /// Where presets generated live are kept by bundle hash (the user's
    /// cache); `None`: kept nowhere. Unset: [`default_cache`].
    pub(super) cache: Option<Option<PathBuf>>,
    /// A test of generating live: no stored index is read.
    #[cfg(test)]
    pub(super) live_only: bool,
}

/// The user's cache folder for preset indexes made live; none in a test
/// build, so a test never writes the person's cache.
fn default_cache() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| dirs.cache.join("preset-index"))
}

/// The cache file of bundle `hash` of generator `name`.
fn cache_file(dir: &Path, name: &str, hash: ContentHash) -> PathBuf {
    dir.join(format!("{name}-{hash}.json"))
}
/// The package a footprint's lands are: a preset, and how they fit it.
#[derive(Clone, Debug)]
pub(super) struct Found {
    pub(super) index: usize,
    /// The preset's frame in the footprint's: a quarter turn, then an
    /// offset in whole nanometres.
    pub(super) placement: ModelPlacement,
    /// How the lands paired and the preset was told apart, in words.
    pub(super) notes: Vec<String>,
    /// Each footprint pad (by index) with the preset pad its land paired.
    pub(super) pads: Vec<(usize, usize)>,
    /// The preset (`generator/key`).
    pub(super) name: String,
}

/// Two pitches within this are one, mm.
const PITCH_MM: f64 = 0.005;

/// What a caller asks of a package (`library.match_generators`); any part
/// may be left out.
#[derive(Default)]
pub(crate) struct Ask<'a> {
    pub(crate) pads: Option<&'a [Pad]>,
    pub(crate) prefix: Option<&'a str>,
    pub(crate) terminals: Option<usize>,
    pub(crate) pitch_mm: Option<f64>,
    pub(crate) package: Option<&'a str>,
    pub(crate) mpn: Option<&'a str>,
    pub(crate) mounting: Option<MountingStyle>,
    pub(crate) params: Option<&'a BTreeMap<String, String>>,
}

/// One preset against an [`Ask`].
#[derive(Clone, Debug)]
pub(crate) struct Assessed {
    pub(crate) name: String,
    pub(crate) generator: String,
    pub(crate) preset: String,
    pub(crate) fits: bool,
    pub(crate) why: String,
    /// The criteria asked that it fails, each once, in the order checked:
    /// `terminals`, `mounting`, `params`, `pitch`, `lands`, `package`,
    /// `part_number`.
    pub(crate) misses: Vec<&'static str>,
    /// No preset fits, and this one misses a single criterion other than
    /// the terminal count or mounting style while the code or the part
    /// number names it: a near fit, which a caller may offer beside working
    /// the package out from its drawing.
    pub(crate) near: bool,
    /// The preset's actual mounting style, derived from its electrical pads.
    pub(crate) mounting: Option<MountingStyle>,
}

/// Letters and digits only, upper case: how names compare.
fn plain(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `text` in upper case with each run of other characters than letters
/// and digits one `-`, none at either end: `SOT-23 (DBV)` is `SOT-23-DBV`.
fn spell(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_uppercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// The names a package code the caller gave is printed as, spelled
/// ([`spell`]): the code as a whole, the code without what is in brackets,
/// and each bracketed vendor code (`SOT-23 (DBV)` is `SOT-23-DBV`,
/// `SOT-23` and `DBV`). Nothing is made up: no pin-count suffix is run on.
/// Names shorter than three letters and digits are left out.
fn code_names(package: &str) -> Vec<String> {
    let mut outer = String::new();
    let mut inner: Vec<String> = Vec::new();
    let mut depth = 0usize;
    for c in package.chars() {
        match c {
            '(' | '[' => {
                depth += 1;
                inner.push(String::new());
            }
            ')' | ']' => depth = depth.saturating_sub(1),
            c if depth > 0 => {
                if let Some(last) = inner.last_mut() {
                    last.push(c);
                }
            }
            c => outer.push(c),
        }
    }
    let mut names: Vec<String> = std::iter::once(package.to_owned())
        .chain(std::iter::once(outer))
        .chain(inner)
        .map(|n| spell(&n))
        .filter(|n| plain(n).len() >= 3)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The polarity of each of a generation's pads, by label, when the part
/// names its terminals `+` and `−` (or anode and cathode).
fn polarities(generation: &v1::Generation) -> BTreeMap<String, Polarity> {
    let mut out = BTreeMap::new();
    let Some(component) = &generation.component else {
        return out;
    };
    for pad in &generation.footprint.pads {
        let polarity = generation
            .binding
            .iter()
            .find(|b| b.package_terminal == pad.terminal)
            .and_then(|b| component.terminals.iter().find(|t| t.key == b.terminal))
            .and_then(|t| Polarity::of(&t.name));
        if let Some(polarity) = polarity {
            out.insert(
                pad.number.clone().unwrap_or_else(|| pad.key.clone()),
                polarity,
            );
        }
    }
    out
}

fn mm2(v: [i64; 2]) -> [f64; 2] {
    v.map(|n| n as f64 / 1e6)
}

/// Why a preset could not be indexed: a call that may succeed when tried
/// again (cancelled), or a preset that never will.
enum Failure {
    Retry(String),
    Permanent(String),
}

/// The scope a generator's presets are indexed in: as parts when it makes
/// them, else as packages; `None` when it makes no packages.
fn indexed_scope(desc: &v1::Description) -> Option<v1::Scope> {
    if !desc.scopes().contains(&v1::Scope::Package) {
        None
    } else if desc.scopes().contains(&v1::Scope::Component) {
        Some(v1::Scope::Component)
    } else {
        Some(v1::Scope::Package)
    }
}

/// `preset` generated and indexed.
fn generate_indexed(
    runtime: &dyn GeneratorRuntime,
    bundle: &GeneratorBundle,
    desc: &v1::Description,
    preset: &v1::Preset,
    scope: v1::Scope,
) -> Result<Indexed, Failure> {
    let request = generated::complete(desc, scope, &preset.params)
        .map_err(|e| Failure::Permanent(e.to_string()))?;
    let generation = runtime
        .generate(&bundle.module, &request)
        .map_err(|e| Failure::Retry(e.to_string()))?
        .generation;
    indexed(desc, preset, scope, &generation).map_err(Failure::Permanent)
}

/// What the index keeps of `preset`, generated as `generation`.
fn indexed(
    description: &v1::Description,
    preset: &v1::Preset,
    scope: v1::Scope,
    generation: &v1::Generation,
) -> Result<Indexed, String> {
    let pads = expand::land_pattern(generation).map_err(|e| e.to_string())?;
    let envelope = generation.package.geometry.envelope_nm;
    let courtyard = &generation.footprint.courtyard;
    let courtyard_mm = (!courtyard.is_empty()).then(|| {
        let lo = [0, 1].map(|a| courtyard.iter().map(|p| p[a]).min().unwrap_or(0));
        let hi = [0, 1].map(|a| courtyard.iter().map(|p| p[a]).max().unwrap_or(0));
        mm2([hi[0] - lo[0], hi[1] - lo[1]])
    });
    let departures = description
        .params()
        .iter()
        .filter(|p| matches!(p.ty, v1::ParamType::Enum { .. }))
        .filter_map(|p| match (preset.params.get(&p.key), &p.default) {
            (Some(v1::ParamValue::Text(chosen)), v1::ParamValue::Text(default))
                if chosen != default =>
            {
                Some(chosen.to_lowercase())
            }
            _ => None,
        })
        .collect();
    let kept = |n: &&String| {
        let n = plain(n);
        n.len() >= MIN_NAME_CHARS && n.bytes().any(|b| b.is_ascii_digit())
    };
    let names = std::iter::once(&preset.key)
        .chain(&preset.aliases)
        .filter(kept)
        .map(|n| plain(n))
        .collect();
    let spelled = std::iter::once(&preset.key)
        .chain(&preset.aliases)
        .filter(kept)
        .map(|n| spell(n))
        .collect();
    Ok(Indexed {
        key: preset.key.clone(),
        scope,
        params: preset.params.clone(),
        names,
        spelled,
        departures,
        shape: Shape {
            pads,
            terminals: generation
                .footprint
                .pads
                .iter()
                .map(|p| p.terminal.clone())
                .collect(),
            binding: generation
                .binding
                .iter()
                .map(|b| (b.package_terminal.clone(), b.terminal.clone()))
                .collect(),
            prefix: generation.component.as_ref().map(|c| c.prefix.clone()),
            leads: generation
                .package
                .geometry
                .leads
                .iter()
                .map(|l| (l.key.clone(), l.contact))
                .collect(),
            polarity: polarities(generation),
            body_mm: mm2([envelope[0], envelope[1]]),
            courtyard_mm,
        },
    })
}

/// The candidate `indexed` is, of generator `name`'s `bundle`.
fn candidate(name: &str, bundle: &Arc<GeneratorBundle>, indexed: Indexed) -> Candidate {
    let Indexed {
        key,
        scope,
        params,
        names,
        spelled,
        departures,
        shape,
    } = indexed;
    let lands = Lands::new(&shape.pads, |label| shape.polarity.get(label).copied());
    let tolerance_nm = lands.tolerance_nm(CENTRE_FLOOR_NM, CENTRE_FRACTION);
    Candidate {
        bundle: bundle.clone(),
        generator: name.to_owned(),
        name: format!("{name}/{key}"),
        preset: key,
        scope,
        params,
        lands,
        tolerance_nm,
        names,
        spelled,
        departures,
        shape,
    }
}

/// The bytes of the file at `path`, if it reads and holds at most `limit`.
fn read_at_most(path: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// The index made for bundle `hash` of generator `name` and this format:
/// the one shipped beside its manifest, else the one kept in `cache`.
/// Any other (another bundle's, another format, unreadable) is not used.
fn stored_index(
    library: &ShippedLibrary,
    cache: Option<&Path>,
    name: &str,
    hash: ContentHash,
) -> Option<Index> {
    let shipped = library
        .read(
            Shelf::Generators,
            &format!("{name}/{INDEX_FILE}"),
            INDEX_BYTES,
        )
        .ok();
    let usable = |bytes: Vec<u8>| {
        serde_json::from_slice::<Index>(&bytes)
            .ok()
            .filter(|index| index.format == INDEX_FORMAT && index.bundle == hash)
    };
    shipped.and_then(usable).or_else(|| {
        let path = cache_file(cache?, name, hash);
        let bytes = read_at_most(&path, INDEX_BYTES)?;
        usable(bytes)
    })
}

impl Presets {
    /// Called once per import. Recheck the library revision before the first
    /// footprint search; keep no previous project's geometry match cache.
    pub(super) fn start_import(&mut self, runtime: Arc<dyn GeneratorRuntime + Send + Sync>) {
        self.runtime = Some(runtime);
        self.matches.clear();
        self.refresh = true;
    }

    fn check_revision(&mut self, library: &ShippedLibrary) -> Result<(), String> {
        let revision = library
            .generator_revisions()
            .map_err(|e| format!("Preset catalog incomplete: {e}"))?;
        if self.revision.as_ref() != Some(&revision) {
            self.revision = Some(revision);
            self.candidates = None;
            self.partial.clear();
            self.active = None;
            self.next_generator = 0;
            self.matches.clear();
            self.permanent_failure = None;
        }
        Ok(())
    }

    fn load(&mut self, runtime: &dyn GeneratorRuntime) -> Result<(), String> {
        if !self.refresh && self.candidates.is_some() {
            return Ok(());
        }
        let library = ShippedLibrary::locate().map_err(|e| e.to_string())?;
        self.load_from(&library, runtime)
    }

    fn load_from(
        &mut self,
        library: &ShippedLibrary,
        runtime: &dyn GeneratorRuntime,
    ) -> Result<(), String> {
        super::check_cancelled().map_err(|reason| {
            format!(
                "Preset catalog incomplete: indexed {} presets. {reason}",
                self.partial.len()
            )
        })?;
        self.check_revision(library)?;
        self.refresh = false;
        let total = self.revision.as_ref().map_or(0, Vec::len);
        self.resume(library, runtime).map_err(|reason| format!(
            "Preset catalog incomplete: indexed {} presets, finished {} of {total} generators. {reason}",
            self.partial.len(), self.next_generator
        ))
    }

    fn resume(
        &mut self,
        library: &ShippedLibrary,
        runtime: &dyn GeneratorRuntime,
    ) -> Result<(), String> {
        if self.candidates.is_some() {
            return Ok(());
        }
        if let Some(failure) = &self.permanent_failure {
            return Err(failure.clone());
        }
        let revision = self.revision.clone().ok_or("Missing generator revisions")?;
        let cache = self.cache.get_or_insert_with(default_cache).clone();
        while let Some((name, hash)) = revision.get(self.next_generator) {
            super::check_cancelled()?;
            if self.active.is_none() {
                let bundle = library.generator(name).map_err(|e| e.to_string())?;
                if bundle.hash != *hash {
                    return Err(format!(
                        "Generator {name} changed during indexing. Retry to use its new revision."
                    ));
                }
                let bundle = Arc::new(bundle);
                // The index made for this bundle: its presets as they were
                // generated, without generating one.
                if let Some(index) = self
                    .reads_indexes()
                    .then(|| stored_index(library, cache.as_deref(), name, *hash))
                    .flatten()
                {
                    for indexed in index.presets {
                        self.partial.push(candidate(name, &bundle, indexed));
                    }
                    self.next_generator += 1;
                    continue;
                }
                super::check_cancelled()?;
                let desc = runtime
                    .describe(&bundle.module)
                    .map_err(|e| format!("Generator {name}: {e}"))?;
                self.live.clear();
                self.active = Some((bundle, desc, 0));
            }
            let Some((bundle, desc, next)) = &mut self.active else {
                return Err("Missing active generator".into());
            };
            if let Some(scope) = indexed_scope(desc) {
                while let Some(preset) = desc.presets().get(*next) {
                    super::check_cancelled()?;
                    // A cancellation belongs to this attempt: the cursor
                    // stays, and the failed call is retried.
                    let indexed = match generate_indexed(runtime, bundle, desc, preset, scope) {
                        Ok(indexed) => indexed,
                        Err(Failure::Retry(why)) => {
                            return Err(format!("Generator {name}/{}: {why}", preset.key));
                        }
                        Err(Failure::Permanent(why)) => {
                            let reason = format!("Invalid preset {name}/{}: {why}", preset.key);
                            self.permanent_failure = Some(reason.clone());
                            return Err(reason);
                        }
                    };
                    self.partial.push(candidate(name, bundle, indexed.clone()));
                    self.live.push(indexed);
                    *next += 1;
                }
            }
            // Made live: kept by bundle hash, so the next session reads it.
            if let Some(dir) = &cache {
                let index = Index {
                    format: INDEX_FORMAT,
                    bundle: *hash,
                    presets: std::mem::take(&mut self.live),
                };
                if let Ok(text) = serde_json::to_vec(&index) {
                    // A cache that cannot be written only costs the next
                    // session the same generation.
                    let _ = std::fs::create_dir_all(dir).and_then(|()| {
                        sparksmith_io::persistence::atomic_write(
                            &cache_file(dir, name, *hash),
                            &text,
                        )
                        .map_err(std::io::Error::other)
                    });
                }
            }
            self.live.clear();
            self.active = None;
            self.next_generator += 1;
        }
        super::check_cancelled()?;
        self.candidates = Some(std::mem::take(&mut self.partial));
        Ok(())
    }

    /// Whether stored indexes are read (always, but in a test of generating
    /// live).
    fn reads_indexes(&self) -> bool {
        #[cfg(test)]
        {
            !self.live_only
        }
        #[cfg(not(test))]
        {
            true
        }
    }

    /// The index of bundle `bundle` of generator `name`, generated live:
    /// what `generators build --ship` writes as its [`INDEX_FILE`].
    #[cfg(test)]
    pub(crate) fn live_index(
        name: &str,
        bundle: &Arc<GeneratorBundle>,
        runtime: &dyn GeneratorRuntime,
    ) -> Result<Index, String> {
        let desc = runtime
            .describe(&bundle.module)
            .map_err(|e| format!("Generator {name}: {e}"))?;
        let mut presets = Vec::new();
        if let Some(scope) = indexed_scope(&desc) {
            for preset in desc.presets() {
                presets.push(
                    generate_indexed(runtime, bundle, &desc, preset, scope).map_err(|f| {
                        let (Failure::Retry(why) | Failure::Permanent(why)) = f;
                        format!("Generator {name}/{}: {why}", preset.key)
                    })?,
                );
            }
        }
        Ok(Index {
            format: INDEX_FORMAT,
            bundle: bundle.hash,
            presets,
        })
    }

    /// The preset `pads` (a footprint's lands) are, or why none is; the
    /// placed part's manufacturer part number `mpn`, when it names one of
    /// the fitting presets, chooses among them.
    pub(super) fn identify(
        &mut self,
        engine: &Engine,
        pads: &[Pad],
        prefix: &str,
        facts: &Facts,
        mpn: Option<&str>,
        only: Option<&str>,
    ) -> Result<Result<Found, Miss>, String> {
        super::check_cancelled()?;
        if pads.iter().all(|p| p.number.trim().is_empty()) {
            return Ok(Err(Miss::NoLands));
        }
        let runtime = self
            .runtime
            .clone()
            .or_else(|| engine.generator_runtime().cloned())
            .unwrap_or_else(crate::session::generators::session_runtime);
        self.load(runtime.as_ref())?;
        let Some(candidates) = &self.candidates else {
            return Ok(Err(Miss::NoPreset));
        };
        let mut geometry: Vec<_> = pads
            .iter()
            .map(|p| {
                (
                    &p.number,
                    p.kind,
                    &p.hole,
                    p.side,
                    p.position,
                    p.rotation_mdeg,
                    &p.shape,
                )
            })
            .collect();
        geometry.sort_by(|a, b| a.0.cmp(b.0));
        let key = sparksmith_core::library::bundle::asset_hash(
            &serde_json::to_vec(&(
                geometry,
                prefix,
                &facts.name,
                &facts.value,
                &facts.description,
                facts.fab_extent_nm,
                facts.courtyard_extent_nm,
                mpn,
                only,
            ))
            .map_err(|e| e.to_string())?,
        );
        let found = if let Some(found) = self.matches.get(&key) {
            found.clone()
        } else {
            let imported = Lands::new(pads, Polarity::of);
            let mut fitting = Vec::new();
            let mut nearest: Option<(usize, Fit)> = None;
            let mut off_lands: Option<(usize, String, f64)> = None;
            for (index, candidate) in candidates.iter().enumerate() {
                super::check_cancelled()?;
                if only.is_some_and(|name| name != candidate.name) {
                    continue;
                }
                let Some(fit) = lands::fit(&imported, &candidate.lands, candidate.tolerance_nm)
                else {
                    continue;
                };
                if fit.error_nm <= fit.tolerance_nm {
                    // The body's leads, not only its lands, must land: a
                    // preset whose lead contacts miss these lands by the
                    // board check's rule is the wrong body for them.
                    match lead_off_land(pads, candidate, &fit.placement) {
                        None => fitting.push((index, fit)),
                        Some((lead, miss)) => {
                            if off_lands.as_ref().is_none_or(|(_, _, m)| miss < *m) {
                                off_lands = Some((index, lead, miss));
                            }
                        }
                    }
                } else if nearest
                    .as_ref()
                    .is_none_or(|(_, n)| fit.excess() < n.excess())
                {
                    nearest = Some((index, fit));
                }
            }
            let found = if fitting.is_empty() {
                Err(match (off_lands, nearest) {
                    (Some((index, lead, miss_mm)), _) => Miss::LeadOffLand {
                        nearest: candidates[index].name.clone(),
                        lead,
                        miss_mm,
                    },
                    (None, Some((index, fit))) => Miss::NoFit {
                        nearest: candidates[index].name.clone(),
                        error_nm: fit.error_nm,
                        tolerance_nm: fit.tolerance_nm,
                    },
                    (None, None) => Miss::NoPreset,
                })
            } else {
                choose(candidates, fitting, prefix, facts, mpn)
            };
            self.matches.insert(key, found.clone());
            found
        };
        Ok(found)
    }

    /// Every shipped preset against what is asked of it, each with why it
    /// fits or not, and the one the import would choose for `ask`'s lands.
    pub(crate) fn assess(
        &mut self,
        engine: &Engine,
        ask: &Ask<'_>,
    ) -> Result<(Vec<Assessed>, Result<String, String>), String> {
        let runtime = self.runtime(engine);
        self.load(runtime.as_ref())?;
        let chosen = match ask.pads {
            Some(pads) => match self.identify(
                engine,
                pads,
                ask.prefix.unwrap_or_default(),
                &Facts::default(),
                ask.mpn,
                None,
            )? {
                Ok(found) => Ok(found.name),
                Err(miss) => Err(miss.to_string()),
            },
            None => Err("no lands given, so none is chosen".to_owned()),
        };
        let Some(candidates) = &self.candidates else {
            return Ok((Vec::new(), chosen));
        };
        let imported = ask.pads.map(|p| Lands::new(p, Polarity::of));
        // A code names a preset when one of its printed names is the
        // preset's key or one of its declared aliases, whole, or leads one,
        // ending where a part of it ends: `SOT-23` names `SOT-23` and the
        // family's `SOT-23-5` and `SOT-23-6`, never by a guessed suffix. A
        // code that names no preset that fits decides nothing: the
        // terminals, the pitch and the lands then do.
        let asked = ask.package.map(code_names);
        let named = |candidate: &Candidate| {
            asked.as_ref().is_some_and(|asked| {
                asked.iter().any(|a| {
                    let plain_a = plain(a);
                    candidate.spelled.iter().any(|n| {
                        n == a || (n.starts_with(a.as_str()) && n[a.len()..].starts_with('-'))
                    }) || candidate.names.iter().any(|n| n == &plain_a)
                })
            })
        };
        // First what the geometry says of each preset; then the code, which
        // decides only among the presets the geometry leaves: a preset it
        // names that does not fit otherwise (the 3-lead SOT-23 for a code
        // "SOT-23" with five terminals) rules out none of the others.
        // The part number names a preset by the longest of its declared
        // names that leads the number, ending where a part ends
        // (`ESP32-S31-WROOM-3` leads `ESP32-S31-WROOM-3-N16R32V`; of that
        // and `WROOM-3`, the longer). Without a code it decides among the
        // presets that fit; with one, it is said.
        let by_mpn = |candidate: &Candidate| -> usize {
            ask.mpn.map_or(0, |mpn| {
                candidate
                    .names
                    .iter()
                    .filter(|n| names_apart(mpn, n))
                    .map(String::len)
                    .max()
                    .unwrap_or(0)
            })
        };
        let mut out = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            super::check_cancelled()?;
            let mut fits = true;
            let mut why = Vec::new();
            let mut misses: Vec<&'static str> = Vec::new();
            if let Some(terminals) = ask.terminals {
                let n = candidate.electrical_terminal_count();
                if n != terminals && by_mpn(candidate) > 0 {
                    // A count read off the pages decides only among the
                    // presets nothing names: one the part number names
                    // keeps its own, and the pins are held to it later.
                    why.push(format!(
                        "{n} lands, not the {terminals} asked; the part number names it, so its own count stands"
                    ));
                } else if n != terminals {
                    fits = false;
                    misses.push("terminals");
                    why.push(format!("{n} lands, not {terminals}"));
                }
            }
            let candidate_mounting = candidate.mounting_style();
            if let Some(asked_mount) = ask.mounting
                && candidate_mounting != Some(asked_mount)
            {
                fits = false;
                misses.push("mounting");
                let explanation = match candidate_mounting {
                    Some(actual) => {
                        format!("{} preset, not {}", actual.label(), asked_mount.label())
                    }
                    None => format!(
                        "preset has no electrical pads, not {}",
                        asked_mount.label()
                    ),
                };
                why.push(explanation);
            }
            if let Some(asked_params) = ask.params {
                let mut param_missed = false;
                for (key, expected) in asked_params {
                    if let Some(actual) = candidate.params.get(key)
                        && !param_matches(actual, expected)
                    {
                        fits = false;
                        param_missed = true;
                        why.push(format!(
                            "{key} is {}, not {expected}",
                            format_param_value(actual)
                        ));
                    }
                }
                if param_missed {
                    misses.push("params");
                }
            }
            if let Some(pitch) = ask.pitch_mm {
                // A drawing prints the lead pitch (e), which on a package with
                // a lead left out between two others (a three-lead SOT-23) is
                // half its least land spacing: either is the pitch asked.
                let lead = lead_pitch_mm(&candidate.params);
                let least = candidate.lands.pitch_mm();
                let near =
                    |own: Option<f64>| own.is_some_and(|own| (own - pitch).abs() <= PITCH_MM);
                if !(near(lead) || near(least)) {
                    fits = false;
                    misses.push("pitch");
                    why.push(match (lead, least) {
                        (Some(lead), Some(least)) if (lead - least).abs() > PITCH_MM => format!(
                            "pitch {lead:.3} mm (lands {least:.3} mm apart), not {pitch} mm"
                        ),
                        (Some(own), _) | (None, Some(own)) => {
                            format!("pitch {own:.3} mm, not {pitch} mm")
                        }
                        (None, None) => "one land, no pitch".to_owned(),
                    });
                }
            }
            if let (Some(imported), Some(pads)) = (&imported, ask.pads) {
                match lands::fit(imported, &candidate.lands, candidate.tolerance_nm) {
                    None => {
                        fits = false;
                        misses.push("lands");
                        why.push("its lands do not pair with these".to_owned());
                    }
                    Some(fit) if fit.error_nm > fit.tolerance_nm => {
                        fits = false;
                        misses.push("lands");
                        why.push(format!(
                            "land centres up to {:.3} mm off, {:.3} mm allowed",
                            fit.error_nm / 1e6,
                            fit.tolerance_nm / 1e6
                        ));
                    }
                    Some(fit) => match lead_off_land(pads, candidate, &fit.placement) {
                        Some((lead, miss)) => {
                            fits = false;
                            misses.push("lands");
                            why.push(format!("lead {lead} misses its land by {miss:.3} mm"));
                        }
                        None => why.push(format!("lands fit within {:.3} mm", fit.error_nm / 1e6)),
                    },
                }
            }
            out.push((
                Assessed {
                    name: candidate.name.clone(),
                    generator: candidate.generator.clone(),
                    preset: candidate.preset.clone(),
                    fits,
                    why: String::new(),
                    misses,
                    near: false,
                    mounting: candidate_mounting,
                },
                why,
            ));
        }
        // Without a terminal count the geometry has not told a family's
        // variants apart, and a family name one of them declares ("SOT-23"
        // on the 3-lead preset, also the 5- and 6-lead parts' family) would
        // pick it silently: then the name decides nothing.
        let code_decides = candidates
            .iter()
            .zip(&out)
            .any(|(candidate, (assessed, _))| {
                named(candidate)
                    && (assessed.fits
                        || matches!(
                            assessed.misses.as_slice(),
                            [one] if *one != "terminals" && *one != "mounting" && *one != "params"
                        ))
            });
        let longest = candidates
            .iter()
            .zip(&out)
            .filter(|(_, (assessed, _))| assessed.fits)
            .map(|(candidate, _)| by_mpn(candidate))
            .max()
            .unwrap_or(0);
        let mut out: Vec<(bool, Assessed)> = candidates
            .iter()
            .zip(out)
            .map(|(candidate, (mut assessed, mut why))| {
                if let Some(package) = ask.package {
                    let said = if !code_decides {
                        format!("no preset that fits is named {package}, so it decides nothing")
                    } else if named(candidate) {
                        format!("named {package}")
                    } else {
                        assessed.fits = false;
                        assessed.misses.push("package");
                        format!("not named {package}")
                    };
                    why.insert(0, said);
                }
                if let Some(mpn) = ask.mpn {
                    let length = by_mpn(candidate);
                    if ask.package.is_none() && longest > 0 {
                        if length == longest {
                            why.insert(0, format!("named by the part number {mpn}"));
                        } else {
                            assessed.fits = false;
                            assessed.misses.push("part_number");
                            why.insert(0, format!("not named by the part number {mpn}"));
                        }
                    } else if length > 0 {
                        why.push("the part number names it".to_owned());
                    }
                }
                if why.is_empty() {
                    why.push("nothing asked rules it out".to_owned());
                }
                assessed.why = why.join("; ");
                // Near: one criterion missed, never the count or mounting style,
                // by a preset the code or the part number names; settled below,
                // once it is known whether any preset fits.
                assessed.near = !assessed.fits
                    && matches!(
                        assessed.misses.as_slice(),
                        [one] if *one != "terminals" && *one != "mounting" && *one != "params"
                    )
                    && ((ask.package.is_some() && named(candidate)) || by_mpn(candidate) > 0);
                (
                    named(candidate)
                        || (ask.package.is_none() && longest > 0 && by_mpn(candidate) == longest),
                    assessed,
                )
            })
            .collect();
        // The rows in the order every caller shows them: the presets the
        // code names first, then those that fit, each group in the
        // library's order (the sort is stable).
        out.sort_by_key(|(named, assessed)| (!*named, !assessed.fits));
        if out.iter().any(|(_, a)| a.fits) {
            for (_, assessed) in &mut out {
                assessed.near = false;
            }
        }
        let out: Vec<Assessed> = out.into_iter().map(|(_, assessed)| assessed).collect();
        // Without lands, what is asked chooses only when exactly one preset
        // fits it; several are never picked between silently.
        let chosen = match (ask.pads, &chosen) {
            (None, Err(_))
                if ask.package.is_some()
                    || ask.terminals.is_some()
                    || ask.mpn.is_some()
                    || ask.mounting.is_some()
                    || ask.params.is_some_and(|p| !p.is_empty()) =>
            {
                let fitting: Vec<&Assessed> = out.iter().filter(|a| a.fits).collect();
                match fitting.as_slice() {
                    [one] => Ok(one.name.clone()),
                    [] => Err("no preset fits what is asked".to_owned()),
                    several => Err(format!(
                        "{} presets fit what is asked ({}); choose one",
                        several.len(),
                        several
                            .iter()
                            .map(|a| a.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                }
            }
            _ => chosen,
        };
        Ok((out, chosen))
    }

    /// The preset `found` names.
    pub(super) fn candidate(&self, index: usize) -> Option<&Candidate> {
        self.candidates.as_ref()?.get(index)
    }

    /// The runtime presets are made with.
    pub(super) fn runtime(&self, engine: &Engine) -> Arc<dyn GeneratorRuntime + Send + Sync> {
        self.runtime
            .clone()
            .or_else(|| engine.generator_runtime().cloned())
            .unwrap_or_else(crate::session::generators::session_runtime)
    }

    /// When the part number `mpn` names a package other than `found`'s
    /// (another preset's name or alias, standing apart in it), or carries
    /// the matched preset's name run on into a variant of it (`…-1U` for a
    /// `…-1` preset), the finding naming both; the lands are kept as they
    /// are. `None` when the part number agrees or names no shipped package.
    pub(super) fn contradiction(&self, mpn: &str, found: Option<&Found>) -> Option<String> {
        if self.refresh {
            return None;
        }
        let candidates = self.candidates.as_ref()?;
        let matched = found.and_then(|f| candidates.get(f.index));
        let named_apart: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| c.names.iter().any(|n| names_apart(mpn, n)))
            .collect();
        let lands = |c: &Candidate| c.name.clone();
        if let Some(matched) = matched {
            if named_apart.iter().any(|c| std::ptr::eq(*c, matched)) {
                return None;
            }
            // The longest name of another package the part number carries
            // standing apart (a name the matched package also carries, an
            // alias several packages share like `QFP-64`, names no other),
            // against the longest of the matched package's names it runs
            // on past: the longer tells what the part number names
            // (`SOT-23-6X` runs on past `SOT-23-6`, though `SOT-23` stands
            // apart in it).
            let other = named_apart
                .iter()
                .filter_map(|c| {
                    let n = c
                        .names
                        .iter()
                        .filter(|n| names_apart(mpn, n) && !matched.names.contains(n))
                        .map(String::len)
                        .max()?;
                    Some((*c, n))
                })
                .max_by_key(|(_, n)| *n);
            let variant = matched
                .names
                .iter()
                .filter(|n| runs_on(mpn, n))
                .max_by_key(|n| n.len());
            match (other, variant) {
                (Some((_, n)), Some(name)) if name.len() > n => {
                    return Some(variant_finding(mpn, name, &lands(matched)));
                }
                (Some((other, _)), _) => {
                    return Some(format!(
                        "the part number {mpn} names the package {}, but the lands are the package {}; the lands are kept as the source has them",
                        lands(other),
                        lands(matched)
                    ));
                }
                (None, Some(name)) => return Some(variant_finding(mpn, name, &lands(matched))),
                (None, None) => {}
            }
            return None;
        }
        named_apart.first().map(|c| {
            format!(
                "the part number {mpn} names the package {}, but the lands match no shipped package; the lands are kept as the source has them",
                lands(c)
            )
        })
    }
}

/// The finding for a part number that runs a matched package's name on.
fn variant_finding(mpn: &str, name: &str, package: &str) -> String {
    format!(
        "the part number {mpn} is a variant of {name}, not the package {package} the lands are (its name runs on past {name}); the lands are kept as the source has them"
    )
}

/// Where `name` (a preset name, plain) occurs in `mpn` (plain), each
/// occurrence's end.
fn occurrences(mpn: &str, name: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(at) = mpn.get(from..).and_then(|rest| rest.find(name)) {
        let start = from + at;
        out.push((start, start + name.len()));
        from = start + 1;
    }
    out
}

/// Whether `mpn` names `name` standing apart: at its start, ending where a
/// separator or the end follows in the written part number.
fn names_apart(mpn: &str, name: &str) -> bool {
    let written = written_plain(mpn);
    occurrences(&written.plain, name)
        .iter()
        .any(|&(start, end)| start == 0 && written.boundary_after(end))
}

/// Whether `mpn` begins with `name` run on into more letters or digits
/// with no separator between (`ESP32-S3-WROOM-1U` past `ESP32-S3-WROOM-1`).
fn runs_on(mpn: &str, name: &str) -> bool {
    let written = written_plain(mpn);
    occurrences(&written.plain, name)
        .iter()
        .any(|&(start, end)| {
            start == 0 && end < written.plain.len() && !written.boundary_after(end)
        })
}

/// A part number as letters and digits, with where its separators were.
struct Written {
    plain: String,
    /// For each plain character, whether a separator follows it in the
    /// written text.
    separated: Vec<bool>,
}
impl Written {
    fn boundary_after(&self, end: usize) -> bool {
        end >= self.plain.len() || end == 0 || self.separated.get(end - 1).copied().unwrap_or(true)
    }
}
fn written_plain(text: &str) -> Written {
    let mut plain = String::new();
    let mut separated = Vec::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            plain.push(c.to_ascii_uppercase());
            separated.push(false);
        } else if let Some(last) = separated.last_mut() {
            *last = true;
        }
    }
    Written { plain, separated }
}

/// Why no preset model was chosen.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Miss {
    /// No numbered lands to compare.
    NoLands,
    /// No preset has these numbered lands of these kinds.
    NoPreset,
    /// Presets with these lands, none within the centre bound.
    NoFit {
        nearest: String,
        error_nm: f64,
        tolerance_nm: f64,
    },
    /// Equally near presets that neither the name, the reference prefix
    /// nor the body outline tells apart.
    Tie { presets: Vec<String> },
    /// Presets fit, but none declares a prefix that begins the designator's.
    PrefixMismatch { nearest: String },
    /// A plated pad fits a preset's land round a non-plated hole, but the
    /// footprint's name does not name the preset.
    Unnamed { nearest: String },
    /// Presets' land centres fit, but a lead of each misses its land by
    /// the board check's rule: the body is wrong for these lands.
    LeadOffLand {
        nearest: String,
        lead: String,
        miss_mm: f64,
    },
}
impl std::fmt::Display for Miss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoLands => write!(f, "no numbered lands to match a shipped preset"),
            Self::NoPreset => write!(
                f,
                "no shipped preset has these lands (count, numbers, kind, side, hole, shape, sizes and extent)"
            ),
            Self::NoFit {
                nearest,
                error_nm,
                tolerance_nm,
            } => write!(
                f,
                "nearest shipped preset {nearest} has a pad centre {:.3} mm off (limit {:.3} mm)",
                error_nm / 1e6,
                tolerance_nm / 1e6
            ),
            Self::PrefixMismatch { nearest } => write!(
                f,
                "nearest shipped preset {nearest} fits the lands, but its reference prefix does not begin the designator's"
            ),
            Self::Tie { presets } => write!(
                f,
                "tie: shipped presets {} fit equally and neither the footprint's name, the reference prefix nor a body outline chooses one",
                presets.join(", ")
            ),
            Self::Unnamed { nearest } => write!(
                f,
                "shipped preset {nearest} has a land round a non-plated hole where the footprint has a plated pad; such lands do not tell the part, and the footprint's name does not name it"
            ),
            Self::LeadOffLand {
                nearest,
                lead,
                miss_mm,
            } => write!(
                f,
                "nearest shipped preset {nearest} fits the land centres, but its lead {lead} would miss its land by {miss_mm:.3} mm"
            ),
        }
    }
}

/// How long a preset name or alias of `candidate` the footprint's name
/// carries (0 for none). A name ending (or starting) in a digit must not run
/// on into another digit: "1X1" is not in "1X10".
fn named(candidate: &Candidate, footprint: &str) -> usize {
    let footprint = plain(footprint);
    let bytes = footprint.as_bytes();
    let mut best = 0;
    for name in &candidate.names {
        let mut from = 0;
        while let Some(at) = footprint
            .get(from..)
            .and_then(|rest| rest.find(name.as_str()))
        {
            let start = from + at;
            let end = start + name.len();
            let digit =
                |i: Option<usize>| i.and_then(|i| bytes.get(i)).is_some_and(u8::is_ascii_digit);
            let runs_on = (name.as_bytes().last().is_some_and(u8::is_ascii_digit)
                && digit(Some(end)))
                || (name.as_bytes().first().is_some_and(u8::is_ascii_digit)
                    && digit(start.checked_sub(1)));
            if !runs_on {
                best = best.max(name.len());
                break;
            }
            from = start + 1;
        }
    }
    best
}

/// The worst lead of `candidate` placed at `placement` (model frame →
/// these lands' frame) that misses the copper lands of its number by the
/// board check's lead-on-land rule ([`land_miss`]), and by how much (mm);
/// `None` when every lead lands.
fn lead_off_land(
    pads: &[Pad],
    candidate: &Candidate,
    placement: &ModelPlacement,
) -> Option<(String, f64)> {
    let frame = placement.transform();
    let mut worst: Option<(String, f64)> = None;
    for (lead, contact) in &candidate.shape.leads {
        let [x, y, _] = contact.map(|v| Nm::new(v).map_or(f64::NAN, Nm::to_mm_f64));
        let q = frame.apply([x, y, 0.0]);
        let o = frame.apply_vector([x, y, 0.0]);
        // The lands the lead's number names, read as matching reads them
        // (`01` is `1`, `41_3` a sub-pad of `41`).
        let key = lands::Key::of(lead);
        let miss = pads
            .iter()
            .filter(|p| {
                matches!(p.kind, PadKind::Smd | PadKind::PlatedThrough)
                    && lands::Key::of(&p.number) == key
            })
            .map(|p| land_miss(p, [q[0], q[1]], [o[0], o[1]]))
            .reduce(f64::min);
        if let Some(miss) = miss.filter(|m| *m > LEAD_MISS_EPSILON_MM)
            && worst.as_ref().is_none_or(|(_, w)| miss > *w)
        {
            worst = Some((lead.clone(), miss));
        }
    }
    worst
}

/// A miss below a nanometre is on the land (rounding).
const LEAD_MISS_EPSILON_MM: f64 = 1e-6;

/// How far a body outline of `extent` mm is from the preset's at the fit's
/// quarter turn, as the larger relative difference of the two axes.
fn body_distance(extent: [f64; 2], preset: [f64; 2], fit: &Fit) -> f64 {
    let turn = fit.placement.rotation_deg()[2].round() as i64;
    let preset = if turn.rem_euclid(180) == 90 {
        [preset[1], preset[0]]
    } else {
        preset
    };
    (0..2)
        .map(|a| {
            if preset[a] > 0.0 {
                (extent[a] - preset[a]).abs() / preset[a]
            } else {
                f64::INFINITY
            }
        })
        .fold(0.0, f64::max)
}

/// Variants of a package that share its lands (a female socket and a male
/// pin header, a shroud's colours) told apart by evidence: a preset whose
/// choices depart from its generator's defaults ([`Candidate::departures`])
/// is shown when the part number or the footprint's name names it, or
/// every word of each such choice (`socket`, `smd` and `bottom` of
/// `socket_smd_bottom`) appears in the part number, the footprint's name,
/// the part's value or the footprint's description;
/// then the generator's presets of the same kind (component prefix)
/// without that evidence give way to it. Without evidence a departing
/// preset gives way to a fitting preset of the same generator and kind
/// that keeps the defaults (the male header); where none fits (the lands
/// are the variant's own), to its plain twin with the same leads and lands
/// ([`twin`]), at the variant's fit; else it stays.
fn by_evidence(
    candidates: &[Candidate],
    pool: Vec<(usize, Fit)>,
    facts: &Facts,
    mpn: Option<&str>,
    notes: &mut Vec<String>,
) -> Vec<(usize, Fit)> {
    let text = [
        facts.name.as_str(),
        &facts.value,
        &facts.description,
        mpn.unwrap_or_default(),
    ]
    .join(" ")
    .to_lowercase();
    let shown = |index: usize| {
        let c = &candidates[index];
        // Named by the part number or the footprint's name, or every word
        // of its choices written somewhere.
        let named_so = mpn.is_some_and(|mpn| c.names.iter().any(|n| names_apart(mpn, n)))
            || named(c, &facts.name) > 0;
        !c.departures.is_empty()
            && (named_so
                || c.departures.iter().all(|choice| {
                    choice
                        .split(['_', '-', ' '])
                        .filter(|w| !w.is_empty())
                        .all(|w| text.contains(w))
                }))
    };
    // Variants of one another: one generator's presets of one kind of
    // part (the component's prefix) with the same lead positions (a
    // socket and a male header share leads; an 0603 and an 0805 do not).
    let kind = |index: usize| {
        let c = &candidates[index];
        let prefix = c.shape.prefix.as_deref().unwrap_or_default();
        (c.generator.as_str(), prefix, lead_footprint(c))
    };
    let kinds: std::collections::BTreeSet<(&str, &str, LeadFootprint)> =
        pool.iter().map(|(i, _)| kind(*i)).collect();
    let mut kept = Vec::with_capacity(pool.len());
    let mut dropped = Vec::new();
    for of_kind in kinds {
        let of: Vec<&(usize, Fit)> = pool.iter().filter(|(i, _)| kind(*i) == of_kind).collect();
        let evidenced = of.iter().any(|(i, _)| shown(*i));
        let plain = of.iter().any(|(i, _)| candidates[*i].departures.is_empty());
        for entry in of {
            let c = &candidates[entry.0];
            if evidenced {
                if shown(entry.0) {
                    kept.push(entry.clone());
                } else {
                    dropped.push(c.name.clone());
                }
            } else if c.departures.is_empty() || plain {
                if c.departures.is_empty() {
                    kept.push(entry.clone());
                } else {
                    dropped.push(c.name.clone());
                }
            } else if let Some(twin) = twin(candidates, entry.0) {
                // Its lands are the variant's own (a socket's oval lands
                // a male header's footprint may have too), so no plain
                // preset fits them; the plain twin with the same leads at
                // the same places takes its fit.
                dropped.push(c.name.clone());
                kept.push((twin, entry.1.clone()));
            } else {
                kept.push(entry.clone());
            }
        }
    }
    if !dropped.is_empty() {
        dropped.sort();
        notes.push(format!(
            "Variants without evidence in the part number, name, value or description set aside: {}.",
            dropped.join(", ")
        ));
    }
    // The pool's order (preset order) decides nothing; keep it anyway.
    kept.sort_by_key(|(i, _)| *i);
    kept
}

type LeadFootprint = Vec<(String, [i64; 2])>;

fn lead_footprint(c: &Candidate) -> LeadFootprint {
    let mut leads: Vec<(String, [i64; 2])> = c
        .shape
        .leads
        .iter()
        .map(|(key, contact)| (key.clone(), [contact[0], contact[1]]))
        .collect();
    leads.sort();
    leads
}

/// The preset of `index`'s generator and kind that keeps its generator's
/// defaults and has the same leads at the same places and the same lands
/// in the same order (a male pin header of a socket's pins and pitch).
fn twin(candidates: &[Candidate], index: usize) -> Option<usize> {
    let of = &candidates[index];
    let prefix = |c: &Candidate| c.shape.prefix.clone();
    let pads = |c: &Candidate| c.shape.terminals.clone();
    candidates.iter().position(|c| {
        c.departures.is_empty()
            && c.generator == of.generator
            && prefix(c) == prefix(of)
            && lead_footprint(c) == lead_footprint(of)
            && pads(c) == pads(of)
    })
}

/// The fitting presets narrowed, in order, by a preset the part number
/// `mpn` names standing apart (the longest such name), else by a preset the
/// footprint's name names (the longest such name), else by the longest
/// declared prefix that begins the designator's ("RFB" is a resistor's "R", "FB" a ferrite
/// bead's); then the nearest centres decide, and among equally near ones
/// the footprint's body outline (fabrication layer, else courtyard). A tie
/// is no choice. Two-pad lands (chip resistors, capacitors, inductors,
/// LEDs, diodes) do not tell the body type, so there a preset neither named
/// nor of the designator's prefix keeps the placeholder: a wrong-looking
/// body is worse. Multi-pad packages (SOT, SO, QFN) keep their body
/// whatever the designator. A plated pad standing for a land round a
/// non-plated hole needs the name: a plated mounting hole has those lands.
fn choose(
    candidates: &[Candidate],
    fitting: Vec<(usize, Fit)>,
    prefix: &str,
    facts: &Facts,
    mpn: Option<&str>,
) -> Result<Found, Miss> {
    let nearest_name = |pool: &[(usize, Fit)]| {
        let best = pool
            .iter()
            .map(|(_, f)| f.error_nm)
            .fold(f64::INFINITY, f64::min);
        pool.iter()
            .find(|(_, f)| f.error_nm <= best)
            .map(|(i, _)| candidates[*i].name.clone())
            .unwrap_or_default()
    };
    let mut notes = Vec::new();
    let in_mpn = |index: &usize| {
        mpn.and_then(|mpn| {
            candidates[*index]
                .names
                .iter()
                .filter(|n| names_apart(mpn, n))
                .map(String::len)
                .max()
        })
        .unwrap_or(0)
    };
    let by_mpn = fitting.iter().map(|(i, _)| in_mpn(i)).max().unwrap_or(0);
    let by_name = fitting
        .iter()
        .map(|(i, _)| named(&candidates[*i], &facts.name))
        .max()
        .unwrap_or(0);
    let pool: Vec<(usize, Fit)> = if by_mpn > 0 {
        notes.push(format!(
            "Named by the part number {:?}.",
            mpn.unwrap_or_default()
        ));
        fitting
            .into_iter()
            .filter(|(i, _)| in_mpn(i) == by_mpn)
            .collect()
    } else if by_name > 0 {
        notes.push(format!("Named by the footprint's name {:?}.", facts.name));
        fitting
            .into_iter()
            .filter(|(i, _)| named(&candidates[*i], &facts.name) == by_name)
            .collect()
    } else {
        let (cross, fitting): (Vec<_>, Vec<_>) =
            fitting.into_iter().partition(|(_, f)| f.cross_kind);
        if fitting.is_empty() {
            return Err(Miss::Unnamed {
                nearest: nearest_name(&cross),
            });
        }
        // The generator supplies this optional appearance hint. It never
        // replaces geometry matching or changes electrical definitions.
        let declared = |index: &usize| {
            candidates[*index]
                .shape
                .prefix
                .as_ref()
                .map(|p| p.to_ascii_uppercase())
                .filter(|p| !p.is_empty() && prefix.to_ascii_uppercase().starts_with(p.as_str()))
                .map_or(0, |p| p.len())
        };
        let longest = fitting.iter().map(|(i, _)| declared(i)).max().unwrap_or(0);
        let two_pad = fitting
            .first()
            .is_some_and(|(i, _)| candidates[*i].lands.len() <= PREFIX_REQUIRED_MAX_PADS);
        if longest == 0 && two_pad {
            return Err(Miss::PrefixMismatch {
                nearest: nearest_name(&fitting),
            });
        }
        // (With `longest == 0`, every fitting multi-pad preset stays.)
        fitting
            .into_iter()
            .filter(|(i, _)| declared(i) == longest)
            .collect()
    };
    let pool = by_evidence(candidates, pool, facts, mpn, &mut notes);
    let best = pool
        .iter()
        .map(|(_, f)| f.error_nm)
        .fold(f64::INFINITY, f64::min);
    let mut nearest: Vec<_> = pool
        .into_iter()
        .filter(|(_, f)| f.error_nm <= best + TIE_NM)
        .collect();
    if nearest.len() > 1 {
        let outline = match (facts.fab_extent_nm, facts.courtyard_extent_nm) {
            (Some(fab), _) => Some(("fabrication outline", fab, None)),
            (None, Some(courtyard)) => Some(("courtyard", courtyard, Some(()))),
            (None, None) => None,
        };
        if let Some((what, extent, courtyard)) = outline {
            let extent = extent.map(|n| n.to_mm_f64());
            let distance = |(i, fit): &(usize, Fit)| {
                let c = &candidates[*i];
                match courtyard {
                    None => body_distance(extent, c.shape.body_mm, fit),
                    Some(()) => c
                        .shape
                        .courtyard_mm
                        .map_or(f64::INFINITY, |p| body_distance(extent, p, fit)),
                }
            };
            let mut ranked: Vec<(f64, usize)> = nearest
                .iter()
                .enumerate()
                .map(|(k, entry)| (distance(entry), k))
                .collect();
            ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
            if let [(first, k), (second, _), ..] = ranked.as_slice()
                && *first <= BODY_FRACTION
                && *second - *first >= BODY_MARGIN
            {
                let chosen = nearest.swap_remove(*k);
                notes.push(format!(
                    "Told apart by the footprint's {what} ({:.2} × {:.2} mm).",
                    extent[0], extent[1]
                ));
                nearest = vec![chosen];
            }
        }
    }
    match nearest.as_slice() {
        [(index, fit)] => {
            if !fit.pairing.is_empty() {
                notes.insert(0, format!("Lands paired: {}.", fit.pairing.join(", ")));
            }
            Ok(Found {
                index: *index,
                placement: fit.placement,
                notes,
                pads: fit.pads.clone(),
                name: candidates[*index].name.clone(),
            })
        }
        _ => {
            let mut presets: Vec<String> = nearest
                .iter()
                .map(|(i, _)| candidates[*i].name.clone())
                .collect();
            presets.sort();
            Err(Miss::Tie { presets })
        }
    }
}

/// The lead pitch a preset is made at: its `pitch` parameter, a length in
/// nanometres, when its generator has one.
fn lead_pitch_mm(params: &v1::Params) -> Option<f64> {
    match params.get("pitch")? {
        v1::ParamValue::Int(nm) if *nm > 0 => Some(*nm as f64 / 1e6),
        _ => None,
    }
}

/// Whether a preset parameter value matches a caller-supplied text constraint.
fn param_matches(actual: &v1::ParamValue, expected: &str) -> bool {
    match actual {
        v1::ParamValue::Text(s) => s.eq_ignore_ascii_case(expected),
        v1::ParamValue::Int(n) => expected.trim().parse::<i64>().is_ok_and(|want| want == *n),
        v1::ParamValue::Bool(b) => match expected.trim().to_ascii_lowercase().as_str() {
            "true" => *b,
            "false" => !*b,
            _ => false,
        },
        v1::ParamValue::List(_) => false,
    }
}

fn format_param_value(val: &v1::ParamValue) -> String {
    match val {
        v1::ParamValue::Text(s) => s.clone(),
        v1::ParamValue::Int(n) => n.to_string(),
        v1::ParamValue::Bool(b) => b.to_string(),
        v1::ParamValue::List(_) => "[…]".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::library::{CornerMask, PadShape};
    use sparksmith_core::units::{Angle, Nm, PointNm};
    use sparksmith_core::{PackageTerminalId, PadId};
    type Fallible = Result<(), Box<dyn std::error::Error>>;

    fn fit(imported: &[Pad], preset: &[Pad]) -> Option<Fit> {
        let preset = Lands::new(preset, |_| None);
        let tolerance = preset.tolerance_nm(CENTRE_FLOOR_NM, CENTRE_FRACTION);
        lands::fit(&Lands::new(imported, Polarity::of), &preset, tolerance)
    }

    /// Two numbered lands of `size` mm, `span` mm apart, as round rects.
    fn chip(span: f64, size: [f64; 2]) -> Result<Vec<Pad>, sparksmith_core::Error> {
        [(-0.5 * span, "1"), (0.5 * span, "2")]
            .into_iter()
            .enumerate()
            .map(|(n, (x, number))| {
                let mut pad = Pad::smd_rect(
                    PadId(n as u32 + 1),
                    PackageTerminalId(n as u32 + 1),
                    number,
                    PointNm::from_mm_f64_rounded([x, 0.0])?,
                    PointNm::from_mm_f64_rounded(size)?,
                );
                pad.shape = PadShape::round_rect_mm(size, 0.25, None, CornerMask::ALL)?;
                Ok(pad)
            })
            .collect()
    }
    fn accepted(imported: &[Pad], preset: &[Pad]) -> bool {
        fit(imported, preset).is_some_and(|f| f.error_nm <= f.tolerance_nm)
    }
    fn candidates(presets: &Presets) -> Result<&Vec<Candidate>, String> {
        presets
            .candidates
            .as_ref()
            .ok_or_else(|| "No presets".to_owned())
    }
    fn lands_of(presets: &Presets, name: &str) -> Result<Vec<Pad>, String> {
        candidates(presets)?
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| format!("No {name} preset"))
            .map(|c| c.shape.pads.clone())
    }
    fn loaded() -> Result<Presets, String> {
        let mut presets = Presets::default();
        let runtime = crate::session::generators::fixture_runtime();
        presets.load(runtime.as_ref())?;
        Ok(presets)
    }

    #[test]
    fn a_fit_finds_the_pose_and_bounds_centres_relative_to_the_package() -> Fallible {
        let source = chip(1.6, [0.7, 0.8])?;
        let mut moved = source.clone();
        for pad in &mut moved {
            let p = pad.position.to_mm_f64();
            pad.position = PointNm::from_mm_f64_rounded([-p[1] + 3.0, p[0] + 4.0])?;
            pad.rotation_mdeg = Angle::from_degrees_f64_rounded(90.0)?;
        }
        let pose = fit(&moved, &source).ok_or("rotated fit missing")?;
        assert_eq!(pose.placement.translation(), [3.0, 4.0, 0.0]);
        assert_eq!(pose.placement.rotation_deg(), [0.0, 0.0, 90.0]);
        assert!(pose.error_nm < 1.0);
        // The bound is the larger of 0.15 mm and 15% of the 1.6 mm span:
        // 0.24 mm per pad, so the span may differ by up to 0.48 mm.
        assert!((pose.tolerance_nm - 240_000.0).abs() < 1.0);
        let [x, y] = moved[1].position.to_mm_f64();
        moved[1].position = PointNm::from_mm_f64_rounded([x, y + 0.47])?;
        assert!(
            accepted(&moved, &source),
            "a wider span of the same package"
        );
        moved[1].position = PointNm::from_mm_f64_rounded([x, y + 0.49])?;
        assert!(!accepted(&moved, &source), "beyond the centre bound");
        moved[1].position = PointNm::from_mm_f64_rounded([x, y])?;
        moved[1].rotation_mdeg = Angle::from_degrees_f64_rounded(90.1)?;
        assert!(accepted(&moved, &source), "inclusive 0.1 degree limit");
        moved[1].rotation_mdeg = Angle::from_degrees_f64_rounded(90.101)?;
        assert!(
            fit(&moved, &source).is_none(),
            "one millidegree beyond limit"
        );
        let mut duplicate = source.clone();
        duplicate[1].number = "1".into();
        assert!(fit(&duplicate, &source).is_none());
        // Land sizes only loosely: a third larger still fits, twice not.
        assert!(accepted(&chip(1.6, [0.95, 0.95])?, &source));
        assert!(fit(&chip(1.6, [1.4, 1.6])?, &source).is_none());
        Ok(())
    }

    /// Designers' own lands for one package: different spans and land sizes
    /// identify the same chip; an 0603 and an 0805 never cross.
    #[test]
    fn own_land_variants_identify_the_chip_package_and_never_the_next_size() -> Fallible {
        let presets = loaded()?;
        let r0603 = lands_of(&presets, "chip/resistor-0603")?;
        let r0805 = lands_of(&presets, "chip/resistor-0805")?;
        let c0603 = lands_of(&presets, "chip/capacitor-0603")?;
        let c0805 = lands_of(&presets, "chip/capacitor-0805")?;
        for variant in [chip(1.5, [0.85, 0.95])?, chip(1.6, [0.8, 0.9])?] {
            assert!(accepted(&variant, &r0603) && accepted(&variant, &c0603));
            assert!(!accepted(&variant, &r0805) && !accepted(&variant, &c0805));
        }
        for variant in [chip(1.8, [1.0, 1.4])?, chip(1.9, [1.05, 1.5])?] {
            assert!(accepted(&variant, &r0805) && accepted(&variant, &c0805));
            assert!(!accepted(&variant, &r0603) && !accepted(&variant, &c0603));
        }
        assert!(!accepted(&r0603, &r0805) && !accepted(&r0805, &r0603));
        Ok(())
    }

    #[test]
    fn shipped_packages_create_real_models_by_prefix_and_refuse_ties_and_far_lands() -> Fallible {
        let mut presets = loaded()?;
        let runtime = crate::session::generators::fixture_runtime();
        let mut engine = Engine::demo()?;
        engine.set_generators(runtime);
        // Own variants pick their package by the reference prefix.
        for (pads, prefix, preset) in [
            (chip(1.5, [0.85, 0.95])?, "R", "chip/resistor-0603"),
            (chip(1.6, [0.8, 0.9])?, "C", "chip/capacitor-0603"),
            (chip(1.9, [1.05, 1.5])?, "R", "chip/resistor-0805"),
            (chip(1.65, [0.8, 0.95])?, "RFB", "chip/resistor-0603"),
            (chip(1.65, [0.8, 0.95])?, "FB", "chip/ferrite-0603"),
        ] {
            let choice = presets
                .identify(&engine, &pads, prefix, &Facts::default(), None, None)?
                .map_err(|miss| format!("{preset}: {miss}"))?;
            assert!(choice.name.contains(preset), "{}", choice.name);
        }
        // A prefix no fitting preset declares keeps the placeholder: a
        // crystal's (Y) lands of a 1210 chip's size get no resistor body.
        let r0603 = lands_of(&presets, "chip/resistor-0603")?;
        assert!(matches!(
            presets.identify(&engine, &r0603, "?", &Facts::default(), None, None)?,
            Err(Miss::PrefixMismatch { .. })
        ));
        let mut crystal = chip(2.45, [1.0, 3.0])?;
        for pad in &mut crystal {
            let [x, y] = pad.position.to_mm_f64();
            pad.position = PointNm::from_mm_f64_rounded([y, x])?;
            pad.shape = PadShape::round_rect_mm([3.0, 1.0], 0.25, None, CornerMask::ALL)?;
        }
        assert!(
            accepted(&crystal, &lands_of(&presets, "chip/resistor-1210")?),
            "the lands fit a 1210 chip"
        );
        match presets.identify(&engine, &crystal, "Y", &Facts::default(), None, None)? {
            // Nearest by centres is the XEL4030 (2.39 mm span), which declares L.
            Err(Miss::PrefixMismatch { nearest }) => {
                assert_eq!(nearest, "power-inductor/power-inductor-xel4030");
            }
            other => return Err(format!("a Y part got {:?}", other.map(|c| c.name)).into()),
        }
        // The power-inductor family declares L: an inductor on its lands
        // gets its body, not the placeholder.
        let xel4030 = lands_of(&presets, "power-inductor/power-inductor-xel4030")?;
        let choice = presets
            .identify(&engine, &xel4030, "L", &Facts::default(), None, None)?
            .map_err(|miss| format!("XEL4030 under L: {miss}"))?;
        assert!(
            choice
                .name
                .contains("power-inductor/power-inductor-xel4030"),
            "{}",
            choice.name
        );
        // A multi-pad package keeps its body under an unusual designator.
        let sot = lands_of(&presets, "tabbed/tabbed-sot-23-6")?;
        let choice = presets
            .identify(&engine, &sot, "XQ", &Facts::default(), None, None)?
            .map_err(|miss| format!("SOT-23-6 under XQ: {miss}"))?;
        assert!(choice.name.contains("tabbed/tabbed-sot-23-6"));
        for name in [
            "tabbed/tabbed-sot-23-3",
            "gull-wing/gull-wing-soic-8-3.9",
            "no-lead/no-lead-qfn-12-3x3-0.5",
        ] {
            let pads = lands_of(&presets, name)?;
            let choice = presets
                .identify(&engine, &pads, "U", &Facts::default(), None, None)?
                .map_err(|miss| format!("{name}: {miss}"))?;
            assert!(choice.name.contains(name));
            let repeated = presets
                .identify(&engine, &pads, "U", &Facts::default(), None, None)?
                .map_err(|miss| miss.to_string())?;
            assert_eq!(choice.index, repeated.index);
            // Identifying makes nothing.
            assert!(engine.project().library.models.is_empty());
            // One pad moved a millimetre: another package, not this one.
            let mut far = pads.clone();
            let [x, y] = far[0].position.to_mm_f64();
            far[0].position = PointNm::from_mm_f64_rounded([x - 1.0, y])?;
            assert!(
                presets
                    .identify(&engine, &far, "U", &Facts::default(), None, None)?
                    .is_err(),
                "far lands accepted for {name}"
            );
        }
        Ok(())
    }

    fn named(name: &str) -> Facts {
        Facts {
            name: name.into(),
            ..Facts::default()
        }
    }
    fn renamed(pads: &[Pad], names: &[(&str, &str)]) -> Vec<Pad> {
        pads.iter()
            .map(|p| {
                let mut p = p.clone();
                if let Some((_, to)) = names.iter().find(|(from, _)| *from == p.number) {
                    p.number = (*to).into();
                }
                p
            })
            .collect()
    }
    fn quarter_turned(pads: &[Pad]) -> Result<Vec<Pad>, sparksmith_core::Error> {
        pads.iter()
            .map(|p| {
                let mut p = p.clone();
                let [x, y] = p.position.to_mm_f64();
                p.position = PointNm::from_mm_f64_rounded([-y, x])?;
                p.rotation_mdeg =
                    Angle::from_degrees_f64_rounded(p.rotation_mdeg.to_degrees_f64() + 90.0)?;
                Ok(p)
            })
            .collect()
    }
    fn setup() -> Result<(Presets, Engine), Box<dyn std::error::Error>> {
        let presets = loaded()?;
        let mut engine = Engine::demo()?;
        engine.set_generators(crate::session::generators::fixture_runtime());
        Ok((presets, engine))
    }

    /// Electrolytic size codes share their lands: the footprint's name
    /// chooses, a name that runs on into another digit does not, and no
    /// name is a tie that chooses none.
    #[test]
    fn footprint_names_choose_among_identical_lands_and_otherwise_a_tie_chooses_none() -> Fallible {
        let (mut presets, engine) = setup()?;
        let lands = lands_of(&presets, "electrolytic/electrolytic-panasonic-d")?;
        for (name, preset) in [
            ("CAPAE660X550N", "electrolytic/electrolytic-6.3x5.4"),
            ("CP_Elec_6.3x7.7", "electrolytic/electrolytic-panasonic-d8"),
        ] {
            let choice = presets
                .identify(&engine, &lands, "C", &named(name), None, None)?
                .map_err(|miss| format!("{name}: {miss}"))?;
            assert!(choice.name.contains(preset), "{}", choice.name);
            assert!(
                choice
                    .notes
                    .join(" ")
                    .contains("Named by the footprint's name")
            );
        }
        for name in ["CP_Elec_16.3x7.7", "CP_Own", ""] {
            match presets.identify(&engine, &lands, "C", &named(name), None, None)? {
                Err(Miss::Tie { presets: tied }) => {
                    for preset in [
                        "electrolytic/electrolytic-6.3x5.4",
                        "electrolytic/electrolytic-panasonic-d",
                        "electrolytic/electrolytic-panasonic-d8",
                    ] {
                        assert!(tied.iter().any(|t| t == preset), "{name}: {tied:?}");
                    }
                    let miss = Miss::Tie { presets: tied }.to_string();
                    assert!(miss.starts_with("tie: "), "{miss}");
                }
                other => {
                    let got = other.map(|c| c.name);
                    return Err(format!("{name}: {got:?}").into());
                }
            }
        }
        Ok(())
    }

    /// Among equally near presets the footprint's body outline chooses one
    /// whose body it is near, when no other is about as near.
    #[test]
    fn a_body_outline_tells_equally_near_presets_apart_or_leaves_a_tie() -> Fallible {
        let mut presets = loaded()?;
        let lands = lands_of(&presets, "electrolytic/electrolytic-panasonic-d")?;
        let mut all = presets.candidates.take().ok_or("No presets")?;
        let mut take = |name: &str| {
            let at = all.iter().position(|c| c.name == name);
            at.map(|at| all.swap_remove(at))
                .ok_or_else(|| format!("No {name}"))
        };
        let mut two = vec![
            take("electrolytic/electrolytic-panasonic-d")?,
            take("electrolytic/electrolytic-panasonic-d8")?,
        ];
        let body = two[0].shape.body_mm;
        let courtyard = two[0].shape.courtyard_mm.ok_or("No courtyard")?;
        two[1].shape.body_mm = body.map(|v| 1.25 * v);
        two[1].shape.courtyard_mm = Some(courtyard.map(|v| 1.25 * v));
        let imported = Lands::new(&lands, Polarity::of);
        let fitting = || {
            two.iter()
                .enumerate()
                .filter_map(|(i, c)| Some((i, lands::fit(&imported, &c.lands, c.tolerance_nm)?)))
                .collect::<Vec<_>>()
        };
        assert_eq!(fitting().len(), 2);
        let nm = |v: [f64; 2]| -> Result<[Nm; 2], sparksmith_core::Error> {
            Ok([
                Nm::from_mm_f64_rounded(v[0])?,
                Nm::from_mm_f64_rounded(v[1])?,
            ])
        };
        let fab = |scale: f64| -> Result<Facts, sparksmith_core::Error> {
            Ok(Facts {
                fab_extent_nm: Some(nm(body.map(|v| scale * v))?),
                ..Facts::default()
            })
        };
        let found = choose(&two, fitting(), "C", &fab(1.0)?, None).map_err(|m| m.to_string())?;
        assert_eq!(found.index, 0);
        assert!(
            found
                .notes
                .iter()
                .any(|n| n.contains("fabrication outline"))
        );
        let found = choose(&two, fitting(), "C", &fab(1.24)?, None).map_err(|m| m.to_string())?;
        assert_eq!(found.index, 1);
        // Near misses: an outline between the two (12% and 10.4% off) and
        // one far from both are ties.
        for scale in [1.12, 1.6] {
            assert!(
                matches!(
                    choose(&two, fitting(), "C", &fab(scale)?, None),
                    Err(Miss::Tie { .. })
                ),
                "{scale}"
            );
        }
        // Without a fabrication outline, the courtyard against the preset's.
        let by_courtyard = Facts {
            courtyard_extent_nm: Some(nm(courtyard)?),
            ..Facts::default()
        };
        let found = choose(&two, fitting(), "C", &by_courtyard, None).map_err(|m| m.to_string())?;
        assert_eq!(found.index, 0);
        assert!(found.notes.iter().any(|n| n.contains("courtyard")));
        Ok(())
    }

    /// A standoff's land drawn as one plated pad: the preset named in the
    /// footprint's name fits; unnamed, a plated mounting hole has the same
    /// lands, so it keeps the placeholder.
    #[test]
    fn a_plated_standoff_land_needs_the_footprint_name() -> Fallible {
        let (mut presets, engine) = setup()?;
        let preset = lands_of(&presets, "standoff/standoff-wurth-9774100360r")?;
        let land = preset.iter().find(|p| p.number == "1").ok_or("No land")?;
        let plated = |drill: f64| -> Result<Vec<Pad>, sparksmith_core::Error> {
            let mut pad = land.clone();
            pad.kind = sparksmith_core::library::PadKind::PlatedThrough;
            pad.hole = Some(sparksmith_core::library::Hole {
                shape: sparksmith_core::library::HoleShape::round_mm(drill)?,
                plated: true,
                offset: PointNm::from_mm_f64_rounded([0.0, 0.0])?,
            });
            Ok(vec![pad])
        };
        let choice = presets
            .identify(
                &engine,
                &plated(4.4)?,
                "U",
                &named("Own9774100360R"),
                None,
                None,
            )?
            .map_err(|miss| miss.to_string())?;
        assert!(choice.name.contains("standoff/standoff-wurth-9774100360r"));
        for (drill, name, prefix) in [
            (4.4, "", "H"),
            (4.4, "Own_M3_Spacer", "U"),
            (3.2, "Own9774100360R", "U"),
        ] {
            let got =
                presets.identify(&engine, &plated(drill)?, prefix, &named(name), None, None)?;
            assert!(got.is_err(), "{drill} {name:?}: {:?}", got.map(|c| c.name));
        }
        assert!(matches!(
            presets.identify(&engine, &plated(4.4)?, "H", &Facts::default(), None, None)?,
            Err(Miss::Unnamed { .. })
        ));
        Ok(())
    }

    /// A buzzer's lands named P and N, positive at the right, and a side
    /// entry header turned a quarter with its tabs named S1 and S2.
    #[test]
    fn polar_names_and_mechanical_tabs_identify_shipped_presets() -> Fallible {
        let (mut presets, engine) = setup()?;
        let buzzer = lands_of(&presets, "buzzer/buzzer-cmi-9653s-smt")?;
        let polar = renamed(&buzzer, &[("1", "N"), ("2", "P")]);
        let choice = presets
            .identify(
                &engine,
                &polar,
                "LS",
                &named("Own_CMI-9653S-SMT"),
                None,
                None,
            )?
            .map_err(|miss| miss.to_string())?;
        assert!(
            choice.notes.join(" ").contains("P→1 (+)"),
            "{:?}",
            choice.notes
        );
        assert_eq!(choice.placement.rotation_deg()[2], 180.0);
        assert!(matches!(
            presets.identify(&engine, &polar, "LS", &Facts::default(), None, None)?,
            Err(Miss::PrefixMismatch { .. })
        ));
        let header = lands_of(&presets, "wire-to-board/wtb-sh-side-4")?;
        let tabs = quarter_turned(&renamed(
            &header,
            &[("MP1", "S1"), ("MP2", "S2"), ("1", "01")],
        ))?;
        let choice = presets
            .identify(&engine, &tabs, "J", &Facts::default(), None, None)?
            .map_err(|miss| miss.to_string())?;
        assert!(
            choice.name.contains("wire-to-board/wtb-sh-side-4"),
            "{}",
            choice.name
        );
        assert_eq!(choice.placement.rotation_deg()[2], 90.0);
        let one_tab: Vec<Pad> = tabs.iter().filter(|p| p.number != "S2").cloned().collect();
        assert!(
            presets
                .identify(&engine, &one_tab, "J", &Facts::default(), None, None)?
                .is_err()
        );
        Ok(())
    }

    /// The body's leads must land, not only its land centres fit: every
    /// matchable shipped preset's leads land on its own lands, at every
    /// quarter turn,
    /// and a land moved off its lead is refused by the board check's rule.
    #[test]
    fn a_preset_whose_leads_miss_the_lands_is_refused() -> Fallible {
        let presets = loaded()?;
        for candidate in candidates(&presets)? {
            // Lands the matcher never takes (custom shapes, repeated
            // numbers) choose no body.
            let own = candidate.shape.pads.clone();
            if candidate.shape.leads.is_empty() || fit(&own, &own).is_none() {
                continue;
            }
            for quarter in 0..4 {
                let angle = f64::from(quarter * 90);
                let (c, s) = sparksmith_core::geometry::cos_sin(angle);
                let mut turned = own.clone();
                for pad in &mut turned {
                    let [x, y] = pad.position.to_mm_f64();
                    pad.position = PointNm::from_mm_f64_rounded([c * x - s * y, s * x + c * y])?;
                    let r = pad.rotation_mdeg.millidegrees() + quarter * 90_000;
                    pad.rotation_mdeg = Angle::normalized(i64::from(r));
                }
                let pose = fit(&turned, &own).ok_or("own lands fit")?;
                assert_eq!(
                    lead_off_land(&turned, candidate, &pose.placement),
                    None,
                    "{} at {angle}°",
                    candidate.name
                );
            }
        }
        let sot = candidates(&presets)?
            .iter()
            .find(|c| c.name == "tabbed/tabbed-sot-23-6")
            .ok_or("SOT-23-6 preset")?;
        let mut moved = sot.shape.pads.clone();
        let [x, y] = moved[0].position.to_mm_f64();
        moved[0].position = PointNm::from_mm_f64_rounded([x + 0.8, y])?;
        let (lead, miss) = lead_off_land(&moved, sot, &ModelPlacement::default())
            .ok_or("a land moved off its lead")?;
        assert_eq!(lead, "1");
        assert!(miss > 0.0);
        Ok(())
    }

    #[test]
    fn a_large_catalog_resumes_at_the_interrupted_preset_and_rebuilds_on_revision() -> Fallible {
        use sparksmith_generators::abi::{Failure, Generated};
        use sparksmith_io::generator_bundle::{FORMAT, MANIFEST, Manifest, ManifestFile};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CatalogRuntime {
            desc: v1::Description,
            result: Generated,
            calls: AtomicUsize,
        }
        impl GeneratorRuntime for CatalogRuntime {
            fn describe(&self, module: &[u8]) -> Result<v1::Description, Failure> {
                let mut desc = self.desc.clone();
                if module == [64] {
                    for cap in &mut desc.capabilities {
                        cap.presets.truncate(1);
                    }
                }
                Ok(desc)
            }
            fn generate(&self, _: &[u8], _: &v1::Request) -> Result<Generated, Failure> {
                if self.calls.fetch_add(1, Ordering::Relaxed) == 18 {
                    return Err(Failure::one("generator.cancelled", "Cancelled.".into()));
                }
                Ok(self.result.clone())
            }
        }

        let fixture = crate::session::generators::fixture_runtime();
        let chip = ShippedLibrary::locate()?.generator("chip")?;
        let mut desc = fixture.describe(&chip.module).map_err(|e| e.to_string())?;
        let first = desc.presets().first().ok_or("chip preset")?.clone();
        let request = generated::complete(&desc, v1::Scope::Package, &first.params)
            .map_err(|e| e.to_string())?;
        let result = fixture
            .generate(&chip.module, &request)
            .map_err(|e| e.to_string())?;
        let part = desc
            .capabilities
            .iter_mut()
            .find(|c| c.name == v1::GENERATE_PART)
            .ok_or("part capability")?;
        part.presets = (0..8)
            .map(|n| v1::Preset {
                key: format!("p{n}"),
                ..first.clone()
            })
            .collect();
        let runtime = CatalogRuntime {
            desc,
            result,
            calls: AtomicUsize::new(0),
        };
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join(sparksmith_io::shipped::MARKER), "{}")?;
        let library = ShippedLibrary::at(dir.path())?;
        let bundle = |n: u8, module: u8| -> Fallible {
            let name = format!("family-{n:02}");
            let folder = dir.path().join("generators").join(&name);
            std::fs::create_dir_all(&folder)?;
            std::fs::write(folder.join("module.wasm"), [module])?;
            let manifest = Manifest {
                format: FORMAT,
                name,
                version: None,
                module: ManifestFile {
                    file: "module.wasm".into(),
                    sha256: sparksmith_core::library::bundle::asset_hash(&[module]),
                },
                parts: vec![],
            };
            std::fs::write(folder.join(MANIFEST), serde_json::to_vec(&manifest)?)?;
            Ok(())
        };
        for n in 0..65 {
            bundle(n, n)?;
        }
        let mut presets = Presets::default();
        let error = presets
            .load_from(&library, &runtime)
            .err()
            .ok_or("cancelled after 18 presets")?;
        assert!(
            error.contains("18 presets") && error.contains("incomplete"),
            "{error}"
        );
        assert!(
            presets.candidate(0).is_none(),
            "partial search cannot identify a unique match"
        );
        let cancel = sparksmith_generators::cancel::Cancel::default();
        cancel.set();
        let stopped = cancel
            .scope(|| presets.load_from(&library, &runtime))
            .err()
            .ok_or("cancelled")?;
        assert!(stopped.contains("cancelled"), "{stopped}");
        assert_eq!(runtime.calls.load(Ordering::Relaxed), 19);
        presets.load_from(&library, &runtime)?;
        assert_eq!(
            runtime.calls.load(Ordering::Relaxed),
            514,
            "only the interrupted generation is repeated"
        );
        assert_eq!(
            presets.candidate(512).map(|c| c.name.as_str()),
            Some("family-64/p0")
        );
        assert!(presets.candidate(513).is_none());

        // Same folder names, different manifest revision. The last generator
        // now exposes eight presets and the previous complete index is stale.
        bundle(64, 65)?;
        presets.load_from(&library, &runtime)?;
        assert_eq!(
            presets.candidate(519).map(|c| c.name.as_str()),
            Some("family-64/p7")
        );
        Ok(())
    }

    #[test]
    fn an_interrupted_runtime_refuses_without_caching_partial_candidates_or_publishing() -> Fallible
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Interrupted {
            runtime: Arc<dyn GeneratorRuntime + Send + Sync>,
            generations: AtomicUsize,
        }
        impl GeneratorRuntime for Interrupted {
            fn describe(
                &self,
                module: &[u8],
            ) -> Result<v1::Description, sparksmith_generators::abi::Failure> {
                self.runtime.describe(module)
            }
            fn generate(
                &self,
                module: &[u8],
                request: &v1::Request,
            ) -> Result<sparksmith_generators::abi::Generated, sparksmith_generators::abi::Failure>
            {
                if self.generations.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.runtime.generate(module, request)
                } else {
                    Err(sparksmith_generators::abi::Failure::one(
                        "generator.cancelled",
                        "Synthetic generator cancelled after one successful preset".into(),
                    ))
                }
            }
        }
        let mut presets = Presets {
            live_only: true,
            ..Presets::default()
        };
        let mut engine = Engine::demo()?;
        let runtime = Arc::new(Interrupted {
            runtime: crate::session::generators::fixture_runtime(),
            generations: AtomicUsize::new(0),
        });
        engine.set_generators(runtime.clone());
        let revision = engine.revision();
        let error = presets
            .identify(
                &engine,
                &chip(1.6, [0.7, 0.8])?,
                "R",
                &Facts::default(),
                None,
                None,
            )
            .err()
            .ok_or("an interrupted runtime was converted into a placeholder")?;
        assert!(error.contains("cancelled"), "{error}");
        assert_eq!(runtime.generations.load(Ordering::Relaxed), 2);
        assert!(presets.candidates.is_none());
        assert!(presets.matches.is_empty());
        assert_eq!(engine.revision(), revision);
        assert!(engine.project().library.models.is_empty());
        Ok(())
    }

    /// Set to write each shipped generator's preset index
    /// (`cargo xtask generators build --ship` does).
    const UPDATE_INDEX: &str = "SPARKSMITH_UPDATE_PRESET_INDEX";

    /// Each shipped generator's preset index is the one its bundle
    /// generates: written with [`UPDATE_INDEX`] set, compared otherwise
    /// (`cargo xtask generators check`).
    #[test]
    fn the_shipped_preset_indexes_are_their_bundles_own() -> Fallible {
        let library = ShippedLibrary::locate()?;
        let runtime = crate::session::generators::fixture_runtime();
        let update = std::env::var_os(UPDATE_INDEX).is_some();
        let mut stale = Vec::new();
        for name in library.generators()? {
            let bundle = Arc::new(library.generator(&name)?);
            let index = Presets::live_index(&name, &bundle, runtime.as_ref())?;
            let mut text = serde_json::to_string(&index)?;
            text.push('\n');
            let path = library
                .shelf(Shelf::Generators)
                .join(&name)
                .join(INDEX_FILE);
            if update {
                std::fs::write(&path, &text)?;
            } else if std::fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
                stale.push(name);
            }
        }
        if stale.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "the preset index of {} is stale; run `cargo xtask generators build --ship`",
                stale.join(", ")
            )
            .into())
        }
    }

    /// A generator's bundle copied from the shipped library into a library
    /// at `root`, without its index.
    fn copied(root: &Path, name: &str) -> Result<ShippedLibrary, Box<dyn std::error::Error>> {
        let shipped = ShippedLibrary::locate()?;
        // The marker that makes a folder a shipped library.
        std::fs::create_dir_all(root)?;
        for entry in std::fs::read_dir(shipped.root())? {
            let path = entry?.path();
            if path.is_file() {
                std::fs::copy(&path, root.join(path.file_name().ok_or("a file name")?))?;
            }
        }
        let from = shipped.shelf(Shelf::Generators).join(name);
        let to = root.join(Shelf::Generators.dir_name()).join(name);
        let mut stack = vec![(from, to)];
        while let Some((from, to)) = stack.pop() {
            std::fs::create_dir_all(&to)?;
            for entry in std::fs::read_dir(&from)? {
                let path = entry?.path();
                let into = to.join(path.file_name().ok_or("a file name")?);
                if path.is_dir() {
                    stack.push((path, into));
                } else if path.file_name().is_some_and(|n| n != INDEX_FILE) {
                    std::fs::copy(&path, &into)?;
                }
            }
        }
        Ok(ShippedLibrary::at(root)?)
    }

    /// A runtime that describes but generates nothing: presets it
    /// indexes come from a stored index or not at all.
    struct NoGeneration(Arc<dyn GeneratorRuntime + Send + Sync>);
    impl GeneratorRuntime for NoGeneration {
        fn describe(
            &self,
            module: &[u8],
        ) -> Result<v1::Description, sparksmith_generators::abi::Failure> {
            self.0.describe(module)
        }
        fn generate(
            &self,
            _: &[u8],
            _: &v1::Request,
        ) -> Result<sparksmith_generators::abi::Generated, sparksmith_generators::abi::Failure>
        {
            Err(sparksmith_generators::abi::Failure::one(
                "generator.refused",
                "this runtime generates nothing".into(),
            ))
        }
    }

    /// An index built from another bundle is not used: the presets are
    /// generated live instead, as that bundle generates them, and kept in
    /// the cache by the bundle's hash, so the next session reads them
    /// there without generating any.
    #[test]
    fn a_stale_index_is_ignored_and_the_presets_are_generated_and_kept() -> Fallible {
        let dir = tempfile::tempdir()?;
        let library = copied(&dir.path().join("library"), "chip")?;
        let fixture = crate::session::generators::fixture_runtime();
        let bundle = Arc::new(library.generator("chip")?);
        let truth = Presets::live_index("chip", &bundle, fixture.as_ref())?;
        // Built from another bundle: a preset that bundle does not have.
        let mut stale = Presets::live_index("chip", &bundle, fixture.as_ref())?;
        stale.bundle = ContentHash([9; 32]);
        if let Some(first) = stale.presets.first_mut() {
            first.key = "from-another-bundle".into();
        }
        std::fs::write(
            library
                .shelf(Shelf::Generators)
                .join("chip")
                .join(INDEX_FILE),
            serde_json::to_vec(&stale)?,
        )?;
        let cache = dir.path().join("cache");
        let names = |presets: &Presets| -> Vec<String> {
            presets
                .candidates
                .iter()
                .flatten()
                .map(|c| c.preset.clone())
                .collect()
        };
        let truth_names: Vec<String> = truth.presets.iter().map(|p| p.key.clone()).collect();

        // Nothing generates: the stale index is refused, so no preset is.
        let mut refused = Presets {
            cache: Some(None),
            ..Presets::default()
        };
        assert!(
            refused
                .load_from(&library, &NoGeneration(fixture.clone()))
                .is_err()
        );

        // Generated live, as the bundle makes them, and kept.
        let mut live = Presets {
            cache: Some(Some(cache.clone())),
            ..Presets::default()
        };
        live.load_from(&library, fixture.as_ref())?;
        assert_eq!(names(&live), truth_names);
        let kept = cache_file(&cache, "chip", bundle.hash);
        assert!(kept.is_file(), "kept by the bundle's hash");

        // The next session reads the kept index: nothing is generated.
        let mut next = Presets {
            cache: Some(Some(cache)),
            ..Presets::default()
        };
        next.load_from(&library, &NoGeneration(fixture))?;
        assert_eq!(names(&next), truth_names);
        Ok(())
    }
    /// A single-row male header footprint with long oval lands is a female
    /// socket's lands too: without evidence the male header is chosen; the
    /// socket only when the part number, the footprint's name, the value or
    /// the description says so. Original synthetic footprints.
    #[test]
    fn a_socket_needs_evidence_and_otherwise_the_male_header_is_chosen() -> Fallible {
        let (mut presets, engine) = setup()?;
        let oval = lands_of(&presets, "header/socket-1x4-2.54")?;
        let round = lands_of(&presets, "header/header-1x4-2.54")?;
        let facts = |name: &str, value: &str, description: &str| Facts {
            name: name.into(),
            value: value.into(),
            description: description.into(),
            ..Facts::default()
        };
        let none = facts(
            "Own_Conn_4_Oval",
            "Conn_4",
            "four-way connector, oval lands",
        );
        for (lands, what) in [(&oval, "oval"), (&round, "round")] {
            let choice = presets
                .identify(&engine, lands, "J", &none, None, None)?
                .map_err(|miss| format!("{what}: {miss}"))?;
            assert_eq!(
                choice.name, "header/header-1x4-2.54",
                "{what}: {:?}",
                choice.notes
            );
        }
        for (evidence, mpn) in [
            (facts("Own_Socket_4_Oval", "", ""), None),
            (facts("Own_4", "Conn_01x04_Socket", ""), None),
            (
                facts("Own_4", "Conn_4", "female socket strip, 4 ways"),
                None,
            ),
            (facts("Own_4", "", ""), Some("61300411821")),
        ] {
            let choice = presets
                .identify(&engine, &oval, "J", &evidence, mpn, None)?
                .map_err(|miss| format!("{evidence:?}: {miss}"))?;
            assert_eq!(
                choice.name, "header/socket-1x4-2.54",
                "{evidence:?} {mpn:?}: {:?}",
                choice.notes
            );
        }
        Ok(())
    }

    #[test]
    fn lqfp48_plain_code_matches_lqfp_not_tssop_and_params_filter_sides() -> Fallible {
        let (mut presets, engine) = setup()?;

        // 1. Plain alphanumeric code "LQFP48" with 48 pins and 0.5 mm pitch
        // must match gull-wing-lqfp-48-7x7-0.5 (not tssop-48).
        let (rows, chosen) = presets.assess(
            &engine,
            &Ask {
                terminals: Some(48),
                pitch_mm: Some(0.5),
                package: Some("LQFP48"),
                ..Ask::default()
            },
        )?;
        assert_eq!(
            chosen.as_deref(),
            Ok("gull-wing/gull-wing-lqfp-48-7x7-0.5"),
            "LQFP48 should choose gull-wing-lqfp-48-7x7-0.5, got {chosen:?}"
        );
        let lqfp = rows
            .iter()
            .find(|r| r.preset == "gull-wing-lqfp-48-7x7-0.5")
            .ok_or("missing lqfp-48 row")?;
        assert!(lqfp.fits, "expected lqfp-48 to fit: {}", lqfp.why);
        assert!(
            lqfp.why.contains("named LQFP48"),
            "expected lqfp-48 to be a named match: {}",
            lqfp.why
        );
        let tssop = rows
            .iter()
            .find(|r| r.preset == "gull-wing-tssop-48-6.1")
            .ok_or("missing tssop-48 row")?;
        assert!(
            !tssop.fits,
            "tssop-48 must not fit when LQFP48 is requested: {}",
            tssop.why
        );

        // 2. Explicit params constraint `sides = "four"` strictly excludes
        // two-sided gull-wing-tssop-48-6.1.
        let mut sides_four = BTreeMap::new();
        sides_four.insert("sides".to_owned(), "four".to_owned());
        let (rows, _) = presets.assess(
            &engine,
            &Ask {
                terminals: Some(48),
                pitch_mm: Some(0.5),
                params: Some(&sides_four),
                ..Ask::default()
            },
        )?;
        let tssop = rows
            .iter()
            .find(|r| r.preset == "gull-wing-tssop-48-6.1")
            .ok_or("missing tssop-48 row")?;
        assert!(
            !tssop.fits && tssop.misses.contains(&"params"),
            "expected sides=four to exclude tssop-48: {tssop:?}"
        );
        let lqfp = rows
            .iter()
            .find(|r| r.preset == "gull-wing-lqfp-48-7x7-0.5")
            .ok_or("missing lqfp-48 row")?;
        assert!(lqfp.fits, "expected sides=four to keep lqfp-48: {lqfp:?}");

        // 3. Guard: "SO-8" matches "SO-8" and still NEVER matches "SO-80".
        let mut synthetic = loaded()?;
        let base = synthetic
            .candidates
            .as_ref()
            .and_then(|all| all.iter().find(|c| c.preset == "gull-wing-soic-8-3.9"))
            .ok_or("soic-8 preset")?;
        let make_so = |preset: &str, plain_alias: &str, spelled_alias: &str| Candidate {
            bundle: base.bundle.clone(),
            shape: base.shape.clone(),
            generator: base.generator.clone(),
            preset: preset.into(),
            scope: base.scope,
            params: base.params.clone(),
            lands: Lands::new(&base.shape.pads, |label| {
                base.shape.polarity.get(label).copied()
            }),
            tolerance_nm: base.tolerance_nm,
            name: format!("gull-wing/{preset}"),
            names: vec![plain(preset), plain_alias.into()],
            spelled: vec![spell(preset), spelled_alias.into()],
            departures: Vec::new(),
        };
        let so8_clone = make_so("gull-wing-so-8", "SO8", "SO-8");
        let so80_clone = make_so("gull-wing-so-80", "SO80", "SO-80");
        if let Some(cands) = synthetic.candidates.as_mut() {
            cands.push(so8_clone);
            cands.push(so80_clone);
        }
        let (rows, chosen) = synthetic.assess(
            &engine,
            &Ask {
                terminals: Some(8),
                package: Some("SO-8"),
                ..Ask::default()
            },
        )?;
        assert_eq!(chosen.as_deref(), Ok("gull-wing/gull-wing-so-8"));
        let so8_row = rows
            .iter()
            .find(|r| r.preset == "gull-wing-so-8")
            .ok_or("missing synthetic so-8 row")?;
        assert!(
            so8_row.fits && so8_row.why.contains("named SO-8"),
            "SO-8 must match SO-8: {so8_row:?}"
        );
        let so80_row = rows
            .iter()
            .find(|r| r.preset == "gull-wing-so-80")
            .ok_or("missing synthetic so-80 row")?;
        assert!(
            !so80_row.fits && so80_row.why.contains("not named SO-8"),
            "SO-8 must never match SO-80: {so80_row:?}"
        );
        Ok(())
    }
}

#[cfg(test)]
mod code_name_tests {
    use super::code_names;

    #[test]
    fn a_code_stands_for_its_printed_parts_and_nothing_made_up() {
        let names = code_names("SOT-23 (DBV)");
        assert_eq!(names, ["DBV", "SOT-23", "SOT-23-DBV"]);
        // No pin-count suffix is run on; short names are left out.
        assert_eq!(code_names("SOT-23-5"), ["SOT-23-5"]);
        assert!(code_names("(A)").is_empty());
    }

    #[test]
    fn mounting_style_ignores_npth_locating_holes_on_smt_parts()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{Candidate, MountingStyle, Shape};
        use crate::kicad_models::lands::{Lands, Polarity};
        use sparksmith_core::ids::{PackageTerminalId, PadId};
        use sparksmith_core::library::{
            Hole, HoleShape, MaskRule, Pad, PadKind, PadShape, PadSide, PasteRule,
        };
        use sparksmith_core::units::{Angle, Nm, PointNm};
        use sparksmith_generators::abi::v1;
        use sparksmith_io::generator_bundle::{GeneratorBundle, Manifest, ManifestFile};
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let one_mm = Nm::new(1_000_000)?;
        let half_mm = Nm::new(500_000)?;
        let make_pad = |id: u32, kind: PadKind, term: Option<u32>, plated: Option<bool>| Pad {
            id: PadId(id),
            kind,
            fiducial_role: None,
            terminal: term.map(PackageTerminalId),
            number: id.to_string(),
            position: PointNm::ORIGIN,
            rotation_mdeg: Angle::ZERO,
            side: PadSide::Top,
            shape: PadShape::Rect {
                size: PointNm::new(one_mm, one_mm),
            },
            hole: plated.map(|p| Hole {
                shape: HoleShape::Round {
                    diameter_nm: half_mm,
                },
                plated: p,
                offset: PointNm::ORIGIN,
            }),
            mask: MaskRule::Inherit,
            paste: PasteRule::Inherit,
            vias: Vec::new(),
        };

        let make_candidate = |pads: Vec<Pad>, terminals: Vec<String>| Candidate {
            bundle: Arc::new(GeneratorBundle {
                manifest: Manifest {
                    format: 1,
                    name: "test".into(),
                    version: None,
                    module: ManifestFile {
                        file: "test.wasm".into(),
                        sha256: sparksmith_core::ids::ContentHash([0; 32]),
                    },
                    parts: Vec::new(),
                },
                hash: sparksmith_core::ids::ContentHash([0; 32]),
                module: Vec::new(),
                parts: Vec::new(),
            }),
            lands: Lands::new(&pads, Polarity::of),
            shape: Shape {
                pads,
                terminals,
                binding: Vec::new(),
                prefix: None,
                leads: Vec::new(),
                polarity: BTreeMap::new(),
                body_mm: [2.0, 2.0],
                courtyard_mm: None,
            },
            generator: "test".into(),
            preset: "test".into(),
            scope: v1::Scope::Component,
            params: v1::Params::default(),
            tolerance_nm: 150_000.0,
            name: "test/test".into(),
            names: Vec::new(),
            spelled: Vec::new(),
            departures: Vec::new(),
        };

        // SMT + NPTH locating peg must remain SurfaceMount.
        let smt_with_peg = make_candidate(
            vec![
                make_pad(1, PadKind::Smd, Some(1), None),
                make_pad(2, PadKind::ExposedThermal, Some(2), None),
                make_pad(3, PadKind::NonPlatedHole, None, Some(false)),
            ],
            vec!["1".into(), "2".into(), String::new()],
        );
        assert_eq!(
            smt_with_peg.mounting_style(),
            Some(MountingStyle::SurfaceMount)
        );

        // Pure PTH is ThroughHole.
        let tht = make_candidate(
            vec![make_pad(1, PadKind::PlatedThrough, Some(1), Some(true))],
            vec!["1".into()],
        );
        assert_eq!(tht.mounting_style(), Some(MountingStyle::ThroughHole));

        // Electrical SMD + electrical PTH is Mixed.
        let mixed = make_candidate(
            vec![
                make_pad(1, PadKind::Smd, Some(1), None),
                make_pad(2, PadKind::PlatedThrough, Some(2), Some(true)),
            ],
            vec!["1".into(), "2".into()],
        );
        assert_eq!(mixed.mounting_style(), Some(MountingStyle::Mixed));

        // Fallback when shape.terminals is empty: NPTH + fiducial still ignored.
        let fallback_smt = make_candidate(
            vec![
                make_pad(1, PadKind::Smd, None, None),
                make_pad(2, PadKind::NonPlatedHole, None, Some(false)),
                make_pad(3, PadKind::Fiducial, None, None),
            ],
            Vec::new(),
        );
        assert_eq!(
            fallback_smt.mounting_style(),
            Some(MountingStyle::SurfaceMount)
        );

        // Mechanical-only / fiducial-only yields None.
        let fid_only = make_candidate(
            vec![make_pad(1, PadKind::Fiducial, None, None)],
            Vec::new(),
        );
        assert_eq!(fid_only.mounting_style(), None);
        Ok(())
    }
}
