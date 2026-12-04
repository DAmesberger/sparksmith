//! The parts of the shared desktop/CLI importer. A source footprint whose
//! lands identify the package of a shipped generator preset becomes that
//! generator's part, made through `library.generate` with the source's lands
//! as its land pattern ([`parts`]), so it is generated exactly as a part from
//! the palette or the AI is, and the board's copper stays the source's. Any
//! other footprint becomes a project part of its lands, whose body comes
//! later from a recreation from datasheets. A vendor STEP the project holds is
//! never the body: it is recorded in the import report as a reference source
//! for that recreation.
mod lands;
mod library_part;
mod parts;
pub(crate) mod presets;
use sparksmith_core::Engine;
use sparksmith_core::library::bundle::AssetBytes;
use sparksmith_core::library::{ModelPlacement, Pad};
use sparksmith_io::project_models::{ProjectModels, library_reference};
use sparksmith_kicad::models::{Made, Outcome, PartRequest, Provider};
use sparksmith_kicad::report::{Case, Placeholder};
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) struct Models<'a> {
    files: ProjectModels,
    presets: &'a mut presets::Presets,
    /// Each project reference's resolved source ("path (sha256 …)"), or why
    /// it did not resolve.
    sources: BTreeMap<String, Result<String, String>>,
    /// How a build's caller chose to make parts, by part index.
    choices: crate::kicad_import::Choices,
    /// The open project's library, which a [`Choice::Library`] part is
    /// copied from.
    ///
    /// [`Choice::Library`]: crate::kicad_import::Choice::Library
    library: Option<std::sync::Arc<sparksmith_core::library::Library>>,
}
impl<'a> Models<'a> {
    /// The parts of the project at `root`, made by the generator workers
    /// `runtime` gives: a busy pool delays the import, until whoever waits
    /// for it cancels it.
    pub(crate) fn new(
        root: &Path,
        runtime: std::sync::Arc<
            dyn sparksmith_core::library::generated::GeneratorRuntime + Send + Sync,
        >,
        presets: &'a mut presets::Presets,
    ) -> Result<Self, String> {
        presets.start_import(runtime);
        Ok(Self {
            files: ProjectModels::new(root).map_err(|e| e.to_string())?,
            presets,
            sources: BTreeMap::new(),
            choices: Default::default(),
            library: None,
        })
    }
    /// These models copying library parts from `library`.
    pub(crate) fn with_library(
        mut self,
        library: Option<std::sync::Arc<sparksmith_core::library::Library>>,
    ) -> Self {
        self.library = library;
        self
    }
    /// These models making each part as `choices` say.
    pub(crate) fn with_choices(mut self, choices: crate::kicad_import::Choices) -> Self {
        self.choices = choices;
        self
    }
    /// The project file a reference names, for the report only; its bytes
    /// are hashed and dropped, never inspected or packed.
    fn source(&mut self, path: &str) -> Result<Result<String, String>, String> {
        if let Some(value) = self.sources.get(path) {
            return Ok(value.clone());
        }
        check_cancelled()?;
        let value = match self.files.resolve(path) {
            Ok(Some(found)) => Ok(format!(
                "{} (sha256 {})",
                found.source,
                AssetBytes::new(found.bytes).hash()
            )),
            Ok(None) => Err("not found in the project folder".to_owned()),
            Err(error) => Err(error.to_string()),
        };
        check_cancelled()?;
        self.sources.insert(path.into(), value.clone());
        Ok(value)
    }
}
impl Provider for Models<'_> {
    fn part(&mut self, engine: &mut Engine, request: &PartRequest<'_>) -> Result<Outcome, String> {
        check_cancelled()?;
        let runtime = self.presets.runtime(engine);
        if engine.generator_runtime().is_none() {
            engine.set_generators(runtime.clone());
        }
        let refs: Vec<_> = request.models.iter().filter(|r| !r.hidden).collect();
        let library = refs.iter().any(|r| library_reference(&r.path));
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for reference in refs.iter().filter(|r| !library_reference(&r.path)) {
            match self.source(&reference.path)? {
                Ok(source) => found.push(source),
                Err(why) => missing.push(format!("{}: {why}", reference.path)),
            }
        }
        let mut notes = Vec::new();
        if refs.is_empty() {
            notes.push(if request.models.is_empty() {
                "No model reference".to_owned()
            } else {
                "All model references hidden".to_owned()
            });
        }
        if library {
            notes.push("KiCad library reference is never resolved".to_owned());
        }
        if !found.is_empty() {
            notes.push(format!(
                "Vendor reference source for a recreation (never used as the body): {}",
                found.join("; ")
            ));
        }
        if !missing.is_empty() {
            notes.push(format!(
                "Vendor reference unresolved: {}",
                missing.join("; ")
            ));
        }
        let note = notes.join("; ");
        check_cancelled()?;
        let only = match self.choices.get(&request.part) {
            Some(crate::kicad_import::Choice::SourceLands) => {
                return Ok(Outcome {
                    made: Made::Source {
                        case: Case::SourcePart,
                        reason: format!("{note}; the source's own lands, as chosen"),
                        placeholder: Some(Placeholder::ChosenSourceLands),
                    },
                    contradiction: None,
                });
            }
            Some(crate::kicad_import::Choice::Preset(name)) => Some(name.as_str()),
            Some(crate::kicad_import::Choice::Library(component)) => {
                let component = *component;
                let Some(library) = self.library.clone() else {
                    return Err("a library part was chosen, but no library was given".into());
                };
                check_cancelled()?;
                let made = match library_part::place(engine, &library, component, request)? {
                    Ok(placed) => Made::Generated(Box::new(placed)),
                    Err(why) => Made::Source {
                        case: Case::SourcePart,
                        reason: format!(
                            "{note}; the chosen library part could not be placed: {why}"
                        ),
                        placeholder: Some(Placeholder::LibraryPartRefused),
                    },
                };
                return Ok(Outcome {
                    made,
                    contradiction: None,
                });
            }
            Some(crate::kicad_import::Choice::Auto) | None => None,
        };
        let identified = self
            .presets
            .identify(
                engine,
                request.pads,
                request.prefix,
                request.facts,
                request.mpn,
                only,
            )
            .map_err(|error| format!("{note}; presets unavailable: {error}"))?;
        let contradiction = request
            .mpn
            .and_then(|mpn| self.presets.contradiction(mpn, identified.as_ref().ok()));
        let source = |reason: String, placeholder: Placeholder| Made::Source {
            case: Case::SourcePart,
            reason,
            placeholder: Some(placeholder),
        };
        let fallback = if !found.is_empty() {
            Placeholder::VendorReferenceFound
        } else if !missing.is_empty() {
            Placeholder::VendorReferenceMissing
        } else if refs.is_empty() && !request.models.is_empty() {
            Placeholder::Hidden
        } else if library {
            Placeholder::KicadLibraryReferenceNoPreset
        } else {
            Placeholder::NoReferenceNoPreset
        };
        let made = match identified {
            Err(miss) => {
                let placeholder = match miss {
                    presets::Miss::PrefixMismatch { .. } => Placeholder::PrefixMismatch,
                    presets::Miss::NoLands => Placeholder::NoLands,
                    _ => fallback,
                };
                source(format!("{note}; {miss}"), placeholder)
            }
            Ok(identified) => {
                let candidate = self
                    .presets
                    .candidate(identified.index)
                    .ok_or("the identified preset is missing")?;
                check_cancelled()?;
                match parts::make(engine, candidate, &identified, request, runtime.as_ref())? {
                    Ok(mut generated) => {
                        generated.reason = format!("{note}; {}", generated.reason);
                        Made::Generated(Box::new(generated))
                    }
                    Err(why) => source(
                        format!("{note}; package {}, but {why}", identified.name),
                        Placeholder::GeneratorRefused,
                    ),
                }
            }
        };
        check_cancelled()?;
        Ok(Outcome {
            made,
            contradiction,
        })
    }
}

/// How a footprint's copper compares with a source footprint's.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Comparison {
    /// Every pad paired, at the same place (within a nanometre), with the
    /// same shape, kind, hole and turn.
    pub(crate) identical: bool,
    /// What differs, a sentence each.
    pub(crate) differences: Vec<String>,
}

/// A centre or an outline within this of the source's is the same place, nm.
const SAME_PLACE_NM: f64 = 1.0;
/// The chord tolerance the compared outlines are flattened at, mm (their
/// vertices lie on the true outline, which is what is compared).
const OUTLINE_TOLERANCE_MM: f64 = 0.001;

/// `footprint`'s pads against `source`'s: paired land by land (the pairing
/// package matching uses) in the frame that fits them best, then compared
/// pad by pad.
pub(crate) fn compare_copper(footprint: &[Pad], source: &[Pad]) -> Comparison {
    let theirs = lands::Lands::new(source, |_| None);
    let ours = lands::Lands::new(footprint, |_| None);
    let Some(fit) = lands::fit(&theirs, &ours, f64::MAX) else {
        return Comparison {
            identical: false,
            differences: vec!["the footprint's lands do not pair with the source's".to_owned()],
        };
    };
    let frame = fit.placement.transform();
    // The frame is rigid: its inverse is its turn's transpose about its origin.
    let origin = frame.apply([0.0; 3]);
    let (ex, ey) = (
        frame.apply_vector([1.0, 0.0, 0.0]),
        frame.apply_vector([0.0, 1.0, 0.0]),
    );
    let into_ours = |p: [f64; 2]| {
        let d = [p[0] - origin[0], p[1] - origin[1]];
        [d[0] * ex[0] + d[1] * ex[1], d[0] * ey[0] + d[1] * ey[1]]
    };
    let into_source = |p: [f64; 2]| {
        let q = frame.apply([p[0], p[1], 0.0]);
        [q[0], q[1]]
    };
    let outline = |pad: &Pad| {
        pad.shape
            .outline(sparksmith_core::library::PAD_ARC_TOLERANCE_MM)
            .transformed(&pad.frame())
    };
    // Every vertex of each outline on the other's boundary, within a
    // nanometre: the same copper, however each is turned or drawn.
    let on = |shape: &sparksmith_core::geometry::Shape, points: &[[f64; 2]]| {
        points
            .iter()
            .all(|p| shape.distance(*p, false).abs() <= SAME_PLACE_NM / 1e6)
    };
    let mut differences = Vec::new();
    let mut paired_source = std::collections::BTreeSet::new();
    let mut paired_ours = std::collections::BTreeSet::new();
    for &(s, o) in &fit.pads {
        let (Some(sp), Some(op)) = (source.get(s), footprint.get(o)) else {
            continue;
        };
        paired_source.insert(s);
        paired_ours.insert(o);
        let [x, y] = op.position.to_mm_f64();
        let at = frame.apply([x, y, 0.0]);
        let [sx, sy] = sp.position.to_mm_f64();
        let off_nm = (at[0] - sx).hypot(at[1] - sy) * 1e6;
        let name = if sp.number.is_empty() {
            "an unnumbered pad".to_owned()
        } else {
            format!("pad {}", sp.number)
        };
        if off_nm > SAME_PLACE_NM {
            differences.push(format!(
                "{name} is {:.6} mm from the source's",
                off_nm / 1e6
            ));
        }
        let (ours, theirs) = (outline(op), outline(sp));
        let flat = |s: &sparksmith_core::geometry::Shape| s.flatten(OUTLINE_TOLERANCE_MM);
        let ours_there: Vec<[f64; 2]> = flat(&ours).into_iter().map(into_source).collect();
        let theirs_here: Vec<[f64; 2]> = flat(&theirs).into_iter().map(into_ours).collect();
        if !on(&theirs, &ours_there) || !on(&ours, &theirs_here) {
            differences.push(format!("{name} has another outline (shape, size or turn)"));
        }
        if op.kind != sp.kind || op.hole != sp.hole {
            differences.push(format!("{name} has another kind or hole"));
        }
    }
    for (k, pad) in source.iter().enumerate() {
        if !paired_source.contains(&k)
            && !matches!(pad.kind, sparksmith_core::library::PadKind::NonPlatedHole)
        {
            differences.push(format!(
                "source pad {} has no pad of the footprint",
                pad.number
            ));
        }
    }
    for (k, pad) in footprint.iter().enumerate() {
        if !paired_ours.contains(&k)
            && !matches!(pad.kind, sparksmith_core::library::PadKind::NonPlatedHole)
        {
            differences.push(format!("footprint pad {} is not in the source", pad.number));
        }
    }
    // No copper on either side compares nothing: never identical.
    if source.is_empty() || footprint.is_empty() {
        differences.push("there are no lands to compare".to_owned());
    }
    Comparison {
        identical: differences.is_empty(),
        differences,
    }
}

/// Refused once whoever waits for the import cancelled it.
fn check_cancelled() -> Result<(), String> {
    if sparksmith_generators::cancel::requested() {
        Err("the import was cancelled; nothing was imported".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests;
