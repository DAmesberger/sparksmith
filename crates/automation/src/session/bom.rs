//! BOM supply-chain status (`bom.supply_status`) and fork-verified alternate
//! part recommendations (`bom.suggest_alternates`).
//!
//! Offline-first: both commands work with zero network access when no
//! [`SupplySource`] is installed or configured. Strict D9: volatile quotes are
//! never written into the project document.
use super::Session;
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sparksmith_core::bom::supply::{
    AlternateCandidate, AlternatesReport, Currency, LifecycleStatus, SupplyLookupResult,
    SupplyQuery, SupplySource, SwapActionKind, attach_candidate_offers, bom_supply_queries,
    compute_bom_supply, part_display_value, sort_alternate_candidates, verify_candidate_fit,
};
use sparksmith_core::catalog::Source;
use sparksmith_core::completeness;
use sparksmith_core::ids::{DefinitionKind, Id, PartRef};
use sparksmith_core::instances::variants::VariantCommand;
use sparksmith_core::{InstanceCommand, LibraryCommand, Operation, Outcome, Query, QueryResult};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Maximum verified alternate candidates returned by `bom.suggest_alternates`.
const MAX_ALTERNATES_LIMIT: usize = 100;
/// Default verified alternate candidates returned when `limit` is omitted.
const DEFAULT_ALTERNATES_LIMIT: usize = 20;

/// Parameters for `bom.supply_status`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SupplyStatusParams {
    /// Currency for cost rollup totals (defaults to USD).
    #[serde(default)]
    pub currency: Currency,
    /// Build quantities to roll up (defaults to `[1, 10, 100, 1000]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quantities: Vec<u32>,
}

/// Parameters for `bom.suggest_alternates`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuggestAlternatesParams {
    /// One instance id from the target BOM line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<Id>,
    /// A component designator such as `"R1"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub designator: Option<String>,
    /// A Part revision from the target BOM line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<PartRef>,
    /// Optional extra search text to narrow library candidates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// Maximum number of verified alternates to return (default 20, max 100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Target currency for optional live price quotes (defaults to USD).
    #[serde(default)]
    pub currency: Currency,
}

impl Session {
    /// Install (or remove) the host's [`SupplySource`] used by
    /// `bom.supply_status` and `bom.suggest_alternates`.
    pub fn set_supply(&mut self, supply: Option<Arc<dyn SupplySource>>) {
        self.supply = supply;
    }

    /// The installed [`SupplySource`], if any.
    pub fn supply_source(&self) -> Option<Arc<dyn SupplySource>> {
        self.supply.clone()
    }

    /// `bom.supply_status`: join current BOM lines with `SupplySource` (if
    /// present) and compute exact integer-micro cost rollups (`1/10/100/1000`),
    /// lifecycle warnings, stock shortfalls, and cache staleness.
    pub(super) fn bom_supply_status(&self, params: SupplyStatusParams) -> Result<Value> {
        let bom = completeness::bom(self.engine.project())?;
        let queries = bom_supply_queries(&bom);
        let (results, configured) = match &self.supply {
            Some(source) => (source.lookup(&queries), source.is_configured()),
            None => (Vec::new(), false),
        };
        let report = compute_bom_supply(
            &bom,
            &results,
            configured,
            params.currency,
            &params.quantities,
        );
        Ok(serde_json::to_value(report)?)
    }

    /// `bom.suggest_alternates`: gather candidate replacements from
    /// `library.search` and the project library, deterministically verify EVERY
    /// candidate through `Engine::fork()` + `substitute_fit()` +
    /// `fields::satisfies()`, and enrich accepted alternates with optional
    /// supply quotes.
    pub(super) fn bom_suggest_alternates(&self, params: SuggestAlternatesParams) -> Result<Value> {
        let target = self.resolve_alternate_target(&params)?;
        let limit = params
            .limit
            .unwrap_or(DEFAULT_ALTERNATES_LIMIT)
            .clamp(1, MAX_ALTERNATES_LIMIT);

        let mut verified: Vec<AlternateCandidate> = Vec::new();
        let mut rejected_count = 0usize;
        let mut seen_parts: BTreeSet<PartRef> = BTreeSet::new();
        if let Some(current) = target.current_part {
            seen_parts.insert(current);
        }

        // 1. Gather candidate Parts from `library.search` (project + local folder sources).
        let search_text = match params.query.as_deref().map(str::trim) {
            Some(extra) if !extra.is_empty() => format!("kind:part {extra}"),
            _ => "kind:part".to_owned(),
        };
        let mut project_candidates: Vec<PartRef> = Vec::new();
        let mut folder_candidates: Vec<(
            sparksmith_core::ids::LibraryId,
            sparksmith_core::ids::SourceLineageId,
        )> = Vec::new();

        if let Ok(QueryResult::Search(search)) = self.engine.query_using(
            Query::Search {
                query: search_text,
                limit: Some(200),
                include_drafts: false,
                filters: Vec::new(),
                natural_language: false,
            },
            &self.sources.context(),
            Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
        ) {
            for hit in search.results {
                if hit.entry.kind != DefinitionKind::Part {
                    continue;
                }
                match hit.entry.source {
                    Source::Project => {
                        if let Some(rev) = hit.entry.revision {
                            project_candidates.push(PartRef::new(hit.entry.lineage, rev));
                        }
                    }
                    Source::Library(library) => {
                        if let Some(source_lineage) = hit.entry.source_lineage {
                            folder_candidates.push((library, source_lineage));
                        }
                    }
                    Source::Online(_) => {}
                }
            }
        }

        // Also include every latest Part in the project library when no extra filter was given.
        if params
            .query
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            for part in self.engine.project().library.latest_parts() {
                project_candidates.push(PartRef::new(part.id, part.revision));
            }
        }

        // 2. Verify every project-library candidate through substitute_fit + satisfies + Engine::fork().
        for candidate_ref in project_candidates {
            if !seen_parts.insert(candidate_ref) {
                continue;
            }
            match verify_on_fork(&self.engine, &target.instances, candidate_ref) {
                Some(candidate) => verified.push(candidate),
                None => rejected_count += 1,
            }
        }

        // 3. Verify local library-folder candidates in isolated forks (never mutating self.engine).
        let mut seen_folder: BTreeSet<(
            sparksmith_core::ids::LibraryId,
            sparksmith_core::ids::SourceLineageId,
        )> = BTreeSet::new();
        for (library, lineage) in folder_candidates {
            if !seen_folder.insert((library, lineage)) {
                continue;
            }
            let Ok(bundle) = self.source_bundle(library, lineage, None) else {
                continue;
            };
            let mut fork = self.engine.fork();
            let rev = fork.revision();
            let Ok(Outcome::Imported { report }) = fork.apply(
                rev,
                Operation::Library(LibraryCommand::Import {
                    bundle: Box::new(bundle),
                }),
            ) else {
                rejected_count += 1;
                continue;
            };
            let imported_ref = PartRef::new(report.root.id, report.root.revision);
            if !seen_parts.insert(imported_ref) {
                continue;
            }
            match verify_on_fork(&fork, &target.instances, imported_ref) {
                Some(candidate) => verified.push(candidate),
                None => rejected_count += 1,
            }
        }

        // 4. Enrich verified alternates with live/cached supply quotes if a source is installed.
        let mut notices = Vec::new();
        let source_configured = if let Some(source) = &self.supply {
            let queries: Vec<SupplyQuery> = verified
                .iter()
                .map(|c| SupplyQuery {
                    mpn: c.mpn.clone(),
                    manufacturer: (!c.manufacturer.trim().is_empty())
                        .then(|| c.manufacturer.clone()),
                    quantity_needed: u32::try_from(target.instances.len()).ok(),
                })
                .collect();
            let results = if queries.is_empty() {
                Vec::new()
            } else {
                source.lookup(&queries)
            };
            let by_mpn: BTreeMap<String, &SupplyLookupResult> = results
                .iter()
                .map(|r| (r.query.normalized_mpn(), r))
                .collect();
            for res in &results {
                for note in &res.notices {
                    if !notices.contains(note) {
                        notices.push(note.clone());
                    }
                }
            }
            for candidate in &mut verified {
                let key = candidate.mpn.trim().to_ascii_uppercase();
                attach_candidate_offers(candidate, by_mpn.get(&key).copied(), params.currency);
            }
            source.is_configured()
        } else {
            false
        };

        sort_alternate_candidates(&mut verified);
        verified.truncate(limit);

        let report = AlternatesReport {
            instances: target.instances,
            designators: target.designators,
            current_part: target.current_part,
            current_mpn: target.current_mpn,
            candidates: verified,
            rejected_count,
            source_configured,
            notices,
        };
        Ok(serde_json::to_value(report)?)
    }

    fn resolve_alternate_target(&self, params: &SuggestAlternatesParams) -> Result<TargetLine> {
        let project = self.engine.project();
        let bom = completeness::bom(project)?;

        if let Some(id) = params.instance {
            let inst = project.instance(id).ok_or_else(|| {
                Error::Document(sparksmith_core::Error::NotFound(
                    "Unknown component instance.".into(),
                ))
            })?;
            if let Some(line) = bom.lines.iter().find(|l| l.instances.contains(&id)) {
                return Ok(TargetLine {
                    instances: line.instances.clone(),
                    designators: line.designators.clone(),
                    current_part: line.part.or(inst.part),
                    current_mpn: line.mpn.clone().or_else(|| {
                        inst.part
                            .and_then(|r| project.library.part(r))
                            .map(|p| p.definition.mpn.clone())
                    }),
                });
            }
            return Ok(TargetLine {
                instances: vec![inst.id],
                designators: vec![inst.designator.clone()],
                current_part: inst.part,
                current_mpn: inst
                    .part
                    .and_then(|r| project.library.part(r))
                    .map(|p| p.definition.mpn.clone()),
            });
        }

        if let Some(des) = params.designator.as_deref().map(str::trim)
            && !des.is_empty()
        {
            let inst = project
                .instances
                .iter()
                .find(|i| i.designator.eq_ignore_ascii_case(des))
                .ok_or_else(|| {
                    Error::Document(sparksmith_core::Error::NotFound(format!(
                        "No component instance has designator {des}."
                    )))
                })?;
            return self.resolve_alternate_target(&SuggestAlternatesParams {
                instance: Some(inst.id),
                ..Default::default()
            });
        }

        if let Some(part) = params.part {
            if let Some(line) = bom.lines.iter().find(|l| l.part == Some(part)) {
                return Ok(TargetLine {
                    instances: line.instances.clone(),
                    designators: line.designators.clone(),
                    current_part: line.part,
                    current_mpn: line.mpn.clone(),
                });
            }
            return Err(Error::Document(sparksmith_core::Error::NotFound(
                "No BOM line currently uses that Part.".into(),
            )));
        }

        Err(Error::Document(sparksmith_core::Error::Invalid(
            "Provide instance, designator, or part to suggest alternates.".into(),
        )))
    }
}

struct TargetLine {
    instances: Vec<Id>,
    designators: Vec<String>,
    current_part: Option<PartRef>,
    current_mpn: Option<String>,
}

/// Deterministically verify one candidate Part on an isolated `Engine::fork()`.
///
/// Checks:
/// 1. `verify_candidate_fit` (footprint/land pattern + pad grouping via
///    `substitute_fit`, plus all electrical requirements via `fields::satisfies`).
/// 2. Applying `instance.assign_part` (if same component revision & binding) or
///    `variant.set_part` on `engine.fork()`.
pub fn verify_on_fork(
    engine: &sparksmith_core::Engine,
    instances: &[Id],
    candidate: PartRef,
) -> Option<AlternateCandidate> {
    let primary_id = *instances.first()?;
    let project = engine.project();
    let primary = project.instance(primary_id)?;
    let part = project.library.part(candidate)?;

    // Step 1: verify physical footprint, pin grouping, and electrical specs for primary instance.
    let mut fit = verify_candidate_fit(project, primary, candidate).ok()?;

    // If multiple instances share this BOM line, verify electrical/physical fit on all of them
    // before considering a group `instance.assign_part`.
    let all_fit = instances.iter().all(|id| {
        project
            .instance(*id)
            .is_some_and(|inst| verify_candidate_fit(project, inst, candidate).is_ok())
    });

    // Step 2: verify actual command application on an isolated `Engine::fork()`.
    let mut recommended_action = None;
    if fit.same_component_revision && all_fit {
        let mut fork = engine.fork();
        let rev = fork.revision();
        if fork
            .apply(
                rev,
                Operation::Instance(InstanceCommand::AssignPart {
                    instances: instances.to_vec(),
                    part: Some(candidate),
                }),
            )
            .is_ok()
        {
            fit.fork_verified = true;
            recommended_action = Some(SwapActionKind::AssignPart);
        }
    }

    if recommended_action.is_none() {
        let mut fork = engine.fork();
        let variant_id = if let Some(existing) = fork
            .project()
            .variants
            .active
            .or_else(|| fork.project().variants.list.first().map(|v| v.id))
        {
            existing
        } else {
            let rev = fork.revision();
            match fork.apply(
                rev,
                Operation::Variant(VariantCommand::Add {
                    name: "__sparksmith_alt_check__".into(),
                    copy_of: None,
                }),
            ) {
                Ok(Outcome::VariantAdded { variant }) => variant,
                _ => return None,
            }
        };
        let rev = fork.revision();
        if fork
            .apply(
                rev,
                Operation::Variant(VariantCommand::SetPart {
                    instance: primary_id,
                    variant: variant_id,
                    part: Some(candidate),
                }),
            )
            .is_ok()
        {
            fit.fork_verified = true;
            recommended_action = Some(SwapActionKind::VariantSetPart);
        }
    }

    let recommended_action = recommended_action?;
    Some(AlternateCandidate {
        part: candidate,
        manufacturer: part.definition.manufacturer.clone(),
        mpn: part.definition.mpn.clone(),
        value: part_display_value(project, candidate),
        fit,
        recommended_action,
        lifecycle: LifecycleStatus::Unknown,
        total_stock: 0,
        unit_price_micros_1: None,
        unit_price_micros_100: None,
        currency: None,
        offers: Vec::new(),
        stale: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sparksmith_core::bom::supply::{
        BomSupplyReport, Currency, LifecycleStatus, OfferQuote, PriceBreak, SupplyLookupResult,
        SupplyQuery, SupplySource,
    };
    use sparksmith_core::fields::{FieldValue, RatedSpec, SpecMeaning, ValueType};
    use sparksmith_core::library::{Definition, DefinitionMeta, PartDefinition};
    use sparksmith_core::{Engine, LibraryCommand, Operation, Outcome, instances};

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    struct FakeSupply {
        offers: BTreeMap<String, Vec<OfferQuote>>,
        stale: bool,
    }

    impl SupplySource for FakeSupply {
        fn lookup(&self, queries: &[SupplyQuery]) -> Vec<SupplyLookupResult> {
            queries
                .iter()
                .map(|q| {
                    let key = q.normalized_mpn();
                    let offers = self.offers.get(&key).cloned().unwrap_or_default();
                    let fetched = offers.first().map(|o| o.fetched_at_unix);
                    SupplyLookupResult {
                        query: q.clone(),
                        offers,
                        stale: self.stale,
                        fetched_at_unix: fetched,
                        notices: Vec::new(),
                    }
                })
                .collect()
        }
    }

    fn publish_part_for(
        engine: &mut Engine,
        instance_designator: &str,
        mpn: &str,
        manufacturer: &str,
        binding_override: Option<sparksmith_core::ids::BindingRef>,
        specs_override: Option<Vec<RatedSpec>>,
    ) -> std::result::Result<PartRef, Box<dyn std::error::Error>> {
        let inst = engine
            .project()
            .instance_by_designator(instance_designator)
            .ok_or("missing instance")?
            .clone();
        let component = inst.component;
        let binding = match binding_override {
            Some(b) => b,
            None => engine
                .project()
                .library
                .component(component)
                .and_then(|c| {
                    inst.physical
                        .and_then(|p| c.definition.implementation(p.binding))
                        .or_else(|| c.definition.implementations.first().copied())
                })
                .ok_or("no binding")?,
        };
        let specs = match specs_override {
            Some(s) => s,
            None => instances::requirements(&engine.project().library, &inst)?
                .into_iter()
                .map(|r| RatedSpec {
                    meaning: match r.value_type {
                        ValueType::Tolerance { .. } => SpecMeaning::MaximumTolerance,
                        _ => SpecMeaning::ExactNominal,
                    },
                    field: r.field,
                    value: r.value,
                    kind: None,
                    conditions: Vec::new(),
                    citation: None,
                })
                .collect(),
        };
        let rev = engine.revision();
        let created = engine.apply(
            rev,
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: mpn.into(),
                    ..Default::default()
                },
                definition: Definition::Part(Box::new(PartDefinition {
                    manufacturer: manufacturer.into(),
                    mpn: mpn.into(),
                    component,
                    binding,
                    specs,
                    ..Default::default()
                })),
            }),
        )?;
        let Outcome::DraftCreated { id } = created else {
            return Err("expected DraftCreated".into());
        };
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![id],
                close: false,
            }),
        )?;
        Ok(PartRef::new(id, sparksmith_core::Revision::FIRST))
    }

    #[test]
    fn bom_supply_status_works_offline_and_with_injected_supply_source() -> TestResult {
        let mut engine = Engine::demo()?;
        let r1_id = engine
            .project()
            .instance_by_designator("R1")
            .ok_or("R1")?
            .id;
        let part = publish_part_for(&mut engine, "R1", "RC0603-10K-A", "Yageo", None, None)?;
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Instance(InstanceCommand::AssignPart {
                instances: vec![r1_id],
                part: Some(part),
            }),
        )?;

        let mut session = Session::fixture(engine);

        // 1. Offline mode (no SupplySource installed) must succeed cleanly!
        let offline = session.dispatch(json!({
            "command": "bom.supply_status",
            "params": {}
        }));
        assert_eq!(offline["ok"], true, "{offline}");
        let offline_report: BomSupplyReport = serde_json::from_value(offline["result"].clone())?;
        assert!(!offline_report.source_configured);
        assert!(offline_report.rollup.staleness.offline_only);
        assert_eq!(offline_report.rollup.quantities.len(), 4);

        // 2. With mock SupplySource -> computes exact 1/10/100/1000 integer-micro rollup
        let mut offers = BTreeMap::new();
        offers.insert(
            "RC0603-10K-A".into(),
            vec![OfferQuote {
                distributor: "DigiKey".into(),
                sku: "DK-10K".into(),
                mpn: "RC0603-10K-A".into(),
                stock: 50_000,
                moq: 1,
                lifecycle: LifecycleStatus::Active,
                breaks: vec![
                    PriceBreak {
                        min_qty: 1,
                        unit_price_micros: 100_000,
                        currency: Currency::Usd,
                    },
                    PriceBreak {
                        min_qty: 10,
                        unit_price_micros: 50_000,
                        currency: Currency::Usd,
                    },
                    PriceBreak {
                        min_qty: 100,
                        unit_price_micros: 15_000,
                        currency: Currency::Usd,
                    },
                    PriceBreak {
                        min_qty: 1000,
                        unit_price_micros: 5_000,
                        currency: Currency::Usd,
                    },
                ],
                fetched_at_unix: 1_700_000_000,
                stale: false,
                manufacturer: Some("Yageo".into()),
                product_url: None,
            }],
        );
        session.set_supply(Some(Arc::new(FakeSupply {
            offers,
            stale: false,
        })));

        let live = session.dispatch(json!({
            "command": "bom.supply_status",
            "params": { "currency": "usd" }
        }));
        assert_eq!(live["ok"], true, "{live}");
        let report: BomSupplyReport = serde_json::from_value(live["result"].clone())?;
        assert!(report.source_configured);
        assert!(!report.rollup.staleness.offline_only);
        assert_eq!(
            report.rollup.for_quantity(1).map(|q| q.total_micros),
            Some(100_000)
        );
        assert_eq!(
            report.rollup.for_quantity(10).map(|q| q.total_micros),
            Some(500_000)
        );
        assert_eq!(
            report.rollup.for_quantity(100).map(|q| q.total_micros),
            Some(1_500_000)
        );
        assert_eq!(
            report.rollup.for_quantity(1000).map(|q| q.total_micros),
            Some(5_000_000)
        );
        Ok(())
    }

    #[test]
    fn bom_suggest_alternates_accepts_verified_compat_and_rejects_mismatched_footprint_and_specs()
    -> TestResult {
        let mut engine = Engine::demo()?;
        let r1 = engine
            .project()
            .instance_by_designator("R1")
            .ok_or("R1")?
            .clone();

        // Assign primary part to R1
        let primary_part = publish_part_for(&mut engine, "R1", "PRIMARY-10K", "Yageo", None, None)?;
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Instance(InstanceCommand::AssignPart {
                instances: vec![r1.id],
                part: Some(primary_part),
            }),
        )?;

        // Candidate 1: Verified compatible alternate (same component, same footprint/pins, meets all specs)
        let good_alt = publish_part_for(&mut engine, "R1", "ALT-GOOD-10K", "Vishay", None, None)?;

        // Candidate 2: Spec-mismatched alternate (wrong resistance value: 999k instead of R1's value)
        let bad_specs: Vec<RatedSpec> = instances::requirements(&engine.project().library, &r1)?
            .into_iter()
            .map(|req| {
                let wrong_val = match &req.value {
                    FieldValue::Quantity { display_unit, .. } => FieldValue::Quantity {
                        si: sparksmith_core::quantity::Decimal::from_f64(999_000.0)
                            .unwrap_or_default(),
                        display_unit: display_unit.clone(),
                    },
                    other => other.clone(),
                };
                RatedSpec {
                    meaning: match req.value_type {
                        ValueType::Tolerance { .. } => SpecMeaning::MaximumTolerance,
                        _ => SpecMeaning::ExactNominal,
                    },
                    field: req.field,
                    value: wrong_val,
                    kind: None,
                    conditions: Vec::new(),
                    citation: None,
                }
            })
            .collect();
        let bad_spec_part = publish_part_for(
            &mut engine,
            "R1",
            "ALT-BAD-SPEC",
            "WrongOhmCo",
            None,
            Some(bad_specs),
        )?;

        // Candidate 3: Footprint-mismatched part (cloned footprint with shifted pads -> incompatible lands)
        let (mut bad_fp_def, mut bad_sym_def, mut bad_binding_def, mut bad_comp_def) = {
            let r1_resolved = instances::resolve(&engine.project().library, &r1)?;
            let r1_phys = r1_resolved.physical.ok_or("R1 physical")?;
            (
                r1_phys.footprint.definition.clone(),
                r1_resolved.symbol.definition.clone(),
                r1_phys.binding.definition.clone(),
                r1_resolved.component.definition.clone(),
            )
        };
        // Pad 1 moves 2 mm outward, away from pad 2: moved inward it would
        // lie on pad 2's copper, a short `footprint.pad_overlap` refuses.
        if let Some(first_pad) = bad_fp_def.pads.first_mut() {
            first_pad.position.x_nm =
                sparksmith_core::units::Nm::new(first_pad.position.x_nm.get() - 2_000_000)?;
        }
        let rev = engine.revision();
        let Outcome::DraftCreated { id: bad_fp_id } = engine.apply(
            rev,
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Wide-Mismatched-FP".into(),
                    ..Default::default()
                },
                definition: Definition::Footprint(bad_fp_def),
            }),
        )?
        else {
            return Err("expected DraftCreated for footprint".into());
        };
        let bad_fp_ref =
            sparksmith_core::ids::FootprintRef::new(bad_fp_id, sparksmith_core::Revision::FIRST);

        let rev = engine.revision();
        let Outcome::DraftCreated { id: bad_comp_id } = engine.apply(
            rev,
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Wide-Mismatched-Component".into(),
                    ..Default::default()
                },
                definition: Definition::Component(bad_comp_def.clone()),
            }),
        )?
        else {
            return Err("expected DraftCreated for component".into());
        };

        bad_sym_def.component = bad_comp_id;
        let rev = engine.revision();
        let Outcome::DraftCreated { id: bad_sym_id } = engine.apply(
            rev,
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Wide-Mismatched-Symbol".into(),
                    ..Default::default()
                },
                definition: Definition::Symbol(bad_sym_def),
            }),
        )?
        else {
            return Err("expected DraftCreated for symbol".into());
        };
        let bad_sym_ref =
            sparksmith_core::ids::SymbolRef::new(bad_sym_id, sparksmith_core::Revision::FIRST);

        bad_binding_def.component = bad_comp_id;
        bad_binding_def.footprints = vec![bad_fp_ref];
        let rev = engine.revision();
        let Outcome::DraftCreated { id: bad_binding_id } = engine.apply(
            rev,
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Wide-Mismatched-Binding".into(),
                    ..Default::default()
                },
                definition: Definition::Binding(bad_binding_def),
            }),
        )?
        else {
            return Err("expected DraftCreated for binding".into());
        };
        let bad_binding_ref =
            sparksmith_core::ids::BindingRef::new(bad_binding_id, sparksmith_core::Revision::FIRST);

        bad_comp_def.representations = vec![bad_sym_ref];
        bad_comp_def.implementations = vec![bad_binding_ref];
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Library(LibraryCommand::Edit {
                edits: vec![sparksmith_core::library::DraftEdit {
                    id: bad_comp_id,
                    meta: DefinitionMeta {
                        name: "Wide-Mismatched-Component".into(),
                        ..Default::default()
                    },
                    definition: Definition::Component(bad_comp_def),
                }],
            }),
        )?;
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![bad_fp_id, bad_sym_id, bad_binding_id, bad_comp_id],
                close: false,
            }),
        )?;
        let bad_comp_ref =
            sparksmith_core::ids::ComponentRef::new(bad_comp_id, sparksmith_core::Revision::FIRST);

        let good_specs: Vec<RatedSpec> = instances::requirements(&engine.project().library, &r1)?
            .into_iter()
            .map(|r| RatedSpec {
                meaning: match r.value_type {
                    ValueType::Tolerance { .. } => SpecMeaning::MaximumTolerance,
                    _ => SpecMeaning::ExactNominal,
                },
                field: r.field,
                value: r.value,
                kind: None,
                conditions: Vec::new(),
                citation: None,
            })
            .collect();
        let rev = engine.revision();
        let Outcome::DraftCreated { id: bad_fp_part_id } = engine.apply(
            rev,
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "ALT-WRONG-FOOTPRINT".into(),
                    ..Default::default()
                },
                definition: Definition::Part(Box::new(PartDefinition {
                    manufacturer: "WrongPkgCo".into(),
                    mpn: "ALT-WRONG-FOOTPRINT".into(),
                    component: bad_comp_ref,
                    binding: bad_binding_ref,
                    specs: good_specs,
                    ..Default::default()
                })),
            }),
        )?
        else {
            return Err("expected DraftCreated for bad_fp_part".into());
        };
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![bad_fp_part_id],
                close: false,
            }),
        )?;
        let bad_fp_part = PartRef::new(bad_fp_part_id, sparksmith_core::Revision::FIRST);

        let rev_before = engine.revision();
        let mut session = Session::fixture(engine);

        // Runs 100% offline without any SupplySource!
        let reply = session.dispatch(json!({
            "command": "bom.suggest_alternates",
            "params": { "designator": "R1" }
        }));
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(
            session.engine().revision(),
            rev_before,
            "fork verification must never mutate the live engine"
        );

        let report: AlternatesReport = serde_json::from_value(reply["result"].clone())?;
        assert!(!report.source_configured);
        assert!(report.designators.contains(&"R1".to_owned()));
        assert_eq!(report.current_part, Some(primary_part));

        let mpns: Vec<&str> = report.candidates.iter().map(|c| c.mpn.as_str()).collect();
        assert!(
            mpns.contains(&"ALT-GOOD-10K"),
            "verified compatible alternate must be accepted: {mpns:?}"
        );
        assert!(
            !mpns.contains(&"ALT-BAD-SPEC"),
            "electrically mismatched part must be rejected: {mpns:?}"
        );
        assert!(
            !mpns.contains(&"ALT-WRONG-FOOTPRINT"),
            "footprint/pin mismatched part must be rejected: {mpns:?}"
        );
        assert!(
            report.rejected_count >= 2,
            "expected at least 2 rejected candidates, got {}",
            report.rejected_count
        );
        assert_ne!(bad_spec_part, good_alt);
        assert_ne!(bad_fp_part, good_alt);

        let good = report
            .candidates
            .iter()
            .find(|c| c.mpn == "ALT-GOOD-10K")
            .ok_or("ALT-GOOD-10K")?;
        assert!(good.fit.footprint_compatible);
        assert!(good.fit.pin_grouping_compatible);
        assert!(good.fit.electrical_compatible);
        assert!(good.fit.fork_verified);
        assert_eq!(good.recommended_action, SwapActionKind::AssignPart);

        // One-click apply of the suggested alternate succeeds on the live session!
        let apply = session.dispatch(json!({
            "command": "project.apply",
            "params": {
                "expected_revision": session.engine().revision(),
                "operation": {
                    "editor": "Instance",
                    "operation": {
                        "command": "instance.assign_part",
                        "params": {
                            "instances": report.instances,
                            "part": good.part,
                        }
                    }
                }
            }
        }));
        assert_eq!(apply["ok"], true, "{apply}");
        Ok(())
    }
}
