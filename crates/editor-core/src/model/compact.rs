//! Library snapshot garbage collection (`library.compact`): prune unreferenced
//! published revisions, origins, generated records, reviews and packed assets
//! that nothing in the project or its drafts reaches.
use super::Project;
use crate::ids::{ContentHash, DefinitionKind, DefinitionRef};
use crate::library::bundle::{RefSite, named_assets, references};
use crate::library::{Definition, Drafts, Library};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// What [`compact`] pruned from the project library snapshot.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CompactReport {
    pub removed_revisions: usize,
    pub removed_assets: usize,
    pub freed_asset_bytes: u64,
}

/// Collect all direct [`DefinitionRef`] roots and packed asset hashes reachable
/// from one board [`Project`] and its open [`Drafts`].
pub fn collect_project_roots(
    project: &Project,
    drafts: &Drafts,
    stack: &mut Vec<DefinitionRef>,
    keep_assets: &mut BTreeSet<ContentHash>,
) {
    // 1. Roots from instances and repeated-sheet locals.
    for inst in project.instances.iter().chain(project.sheets.locals.iter()) {
        stack.push(inst.component.erased());
        if let Some(part) = inst.part {
            stack.push(part.erased());
        }
        for alt in &inst.alternates {
            stack.push(alt.erased());
        }
        // Instance-level marking replacement artwork.
        if let Some(spec) = &inst.marking.replace {
            keep_assets.extend(spec.artwork());
        }
    }

    // 2. Roots from assembly variant overrides and reviews.
    for variant in &project.variants.list {
        for ov in variant.overrides.values() {
            if let Some(part) = ov.part {
                stack.push(part.erased());
            }
        }
        for review in variant.reviews.values() {
            stack.push(review.part.erased());
        }
    }

    // 3. Roots from model traces.
    for trace in project.model_traces.iter() {
        if let Some(pkg) = trace.package {
            stack.push(pkg.erased());
        }
    }

    // 4. Roots from open drafts (their base revision, exact references, and assets).
    for draft in &drafts.items {
        if let Some(base) = draft.base {
            stack.push(DefinitionRef {
                kind: draft.definition.kind(),
                id: draft.id,
                revision: base,
            });
        }
        if let Ok(sites) = references(&draft.definition) {
            for site in sites {
                if let RefSite::Exact { target } = site {
                    stack.push(target);
                }
            }
        }
        if let Ok(assets) = named_assets(&draft.definition) {
            keep_assets.extend(assets);
        }
    }
}

/// Remove every published library revision and packed asset not reachable from
/// the project's instances, sheet locals, assembly variants, model traces or
/// open drafts, together with stale origins, generated records and reviews.
pub fn compact(project: &mut Project, drafts: &Drafts) -> CompactReport {
    compact_with_extra_roots(project, drafts, [], [])
}

/// Remove every published library revision and packed asset not reachable from
/// `project`, `drafts`, `extra_roots` (for example sibling boards in a
/// multi-board container), or `extra_assets`, together with stale origins,
/// generated records and reviews.
pub fn compact_with_extra_roots(
    project: &mut Project,
    drafts: &Drafts,
    extra_roots: impl IntoIterator<Item = DefinitionRef>,
    extra_assets: impl IntoIterator<Item = ContentHash>,
) -> CompactReport {
    let mut keep: BTreeSet<DefinitionRef> = BTreeSet::new();
    let mut stack: Vec<DefinitionRef> = Vec::new();
    let mut keep_assets: BTreeSet<ContentHash> = BTreeSet::new();

    collect_project_roots(project, drafts, &mut stack, &mut keep_assets);
    stack.extend(extra_roots);
    keep_assets.extend(extra_assets);

    // 5. Transitive closure through published revisions.
    while let Some(r) = stack.pop() {
        if !keep.insert(r) {
            continue;
        }
        let Some((_, body)) = project.library.definition(r) else {
            continue;
        };
        if let Ok(sites) = references(&body) {
            for site in sites {
                if let RefSite::Exact { target } = site
                    && !keep.contains(&target)
                {
                    stack.push(target);
                }
            }
        }
        if let Ok(assets) = named_assets(&body) {
            keep_assets.extend(assets);
        }
    }

    // 6. Prune unreferenced revisions across all 10 definition kinds.
    let mut removed_revisions = 0usize;
    let lib: &mut Library = &mut project.library;

    macro_rules! prune_kind {
        ($field:ident, $kind:expr) => {{
            let before = lib.$field.len();
            lib.$field.retain(|p| {
                keep.contains(&DefinitionRef {
                    kind: $kind,
                    id: p.id,
                    revision: p.revision,
                })
            });
            removed_revisions += before - lib.$field.len();
        }};
    }

    prune_kind!(components, DefinitionKind::Component);
    prune_kind!(symbols, DefinitionKind::Symbol);
    prune_kind!(packages, DefinitionKind::Package);
    prune_kind!(footprints, DefinitionKind::Footprint);
    prune_kind!(bindings, DefinitionKind::Binding);
    prune_kind!(quantity_kinds, DefinitionKind::QuantityKind);
    prune_kind!(fields, DefinitionKind::Field);
    prune_kind!(parts, DefinitionKind::Part);
    prune_kind!(models, DefinitionKind::Model);
    prune_kind!(package_rows, DefinitionKind::PackageRow);

    // 7. Prune stale origins, generated records and reviews.
    lib.origins.retain(|o| keep.contains(&o.local));
    lib.generated
        .retain(|g| keep.contains(&g.root) && g.expansion.iter().all(|r| keep.contains(r)));
    lib.reviews.retain(|r| keep.contains(&r.component.erased()));

    // Keep any asset referenced by a surviving published revision (belt-and-suspenders
    // for revisions whose assets might be reached indirectly).
    for r in &keep {
        if let Some((_, body)) = lib.definition(*r)
            && let Ok(assets) = named_assets(&body)
        {
            keep_assets.extend(assets);
        }
    }

    // 8. Prune unreferenced packed assets.
    let mut removed_assets = 0usize;
    let mut freed_asset_bytes = 0u64;
    lib.assets.retain(|asset| {
        if keep_assets.contains(&asset.hash) {
            true
        } else {
            removed_assets += 1;
            freed_asset_bytes = freed_asset_bytes.saturating_add(asset.data.len() as u64);
            false
        }
    });

    // Sanity: also keep any Definition::Component / Part / Model refs checked via closure.
    let _ = Definition::empty;

    CompactReport {
        removed_revisions,
        removed_assets,
        freed_asset_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{LibraryCommand, Outcome};
    use crate::diagnostics::{Error, Result};
    use crate::fields::QuantityKind;
    use crate::library::DefinitionMeta;
    use crate::quantity::{UnitOfMeasure, UnitSet};
    use crate::{Engine, NewBoard, Operation};

    #[test]
    fn compact_with_extra_roots_preserves_sibling_board_closure_and_prunes_unused() -> Result<()> {
        let mut sibling_engine = Engine::demo()?;
        let draft_ids: Vec<_> = sibling_engine.drafts().items.iter().map(|d| d.id).collect();
        for id in draft_ids {
            sibling_engine.apply(
                sibling_engine.revision(),
                Operation::Library(LibraryCommand::DiscardDraft { id }),
            )?;
        }
        let unused_qk = match sibling_engine.apply(
            sibling_engine.revision(),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "UnusedMultiBoardKind".into(),
                    ..Default::default()
                },
                definition: Definition::QuantityKind(QuantityKind {
                    units: UnitSet {
                        dimension: [0, 0, -1, 0, 0, 0, 0],
                        units: vec![UnitOfMeasure {
                            symbol: "Hz".into(),
                            aliases: Vec::new(),
                            scale: 1.0,
                            offset: None,
                            si_prefixes: true,
                        }],
                    },
                    default_unit: "Hz".into(),
                }),
            }),
        )? {
            Outcome::DraftCreated { id } => id,
            other => return Err(Error::Invalid(format!("expected DraftCreated: {other:?}"))),
        };
        sibling_engine.apply(
            sibling_engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![unused_qk],
                close: true,
            }),
        )?;

        let mut sibling_project = sibling_engine.project().clone();
        assert!(
            !sibling_project.instances.is_empty(),
            "demo sibling board must have placed instances"
        );
        let sibling_components: BTreeSet<_> = sibling_project
            .instances
            .iter()
            .map(|inst| inst.component)
            .collect();

        // Active board has NO instances at all, sharing the same library.
        let mut active_project = Project::new(&NewBoard::fixture());
        active_project.name = sibling_project.name.clone();
        active_project.material_table = sibling_project.material_table;
        active_project.library = sibling_project.library.clone();
        active_project.next_definition_id = sibling_project.next_definition_id;
        let drafts = Drafts::default();

        let mut extra_roots = Vec::new();
        let mut extra_assets = BTreeSet::new();
        collect_project_roots(
            &sibling_project,
            &drafts,
            &mut extra_roots,
            &mut extra_assets,
        );

        let report =
            compact_with_extra_roots(&mut active_project, &drafts, extra_roots, extra_assets);
        assert_eq!(report.removed_revisions, 1);
        assert!(
            !active_project
                .library
                .quantity_kinds
                .iter()
                .any(|q| q.id == unused_qk),
            "truly unused definition must be pruned"
        );
        for comp in &sibling_components {
            assert!(
                active_project.library.component(*comp).is_some(),
                "component {comp:?} used only by sibling board must survive compact"
            );
        }
        // Sibling board must still validate cleanly against the compacted library.
        sibling_project.library = active_project.library.clone();
        crate::validate::document(&sibling_project, &drafts)?;
        Ok(())
    }
}
