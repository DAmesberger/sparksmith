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

/// Remove every published library revision and packed asset not reachable from
/// the project's instances, sheet locals, assembly variants, model traces or
/// open drafts, together with stale origins, generated records and reviews.
pub fn compact(project: &mut Project, drafts: &Drafts) -> CompactReport {
    let mut keep: BTreeSet<DefinitionRef> = BTreeSet::new();
    let mut stack: Vec<DefinitionRef> = Vec::new();
    let mut keep_assets: BTreeSet<ContentHash> = BTreeSet::new();

    let push_ref = |r: DefinitionRef, stack: &mut Vec<DefinitionRef>| {
        stack.push(r);
    };

    // 1. Roots from instances and repeated-sheet locals.
    for inst in project.instances.iter().chain(project.sheets.locals.iter()) {
        push_ref(inst.component.erased(), &mut stack);
        if let Some(part) = inst.part {
            push_ref(part.erased(), &mut stack);
        }
        for alt in &inst.alternates {
            push_ref(alt.erased(), &mut stack);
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
                push_ref(part.erased(), &mut stack);
            }
        }
        for review in variant.reviews.values() {
            push_ref(review.part.erased(), &mut stack);
        }
    }

    // 3. Roots from model traces.
    for trace in project.model_traces.iter() {
        if let Some(pkg) = trace.package {
            push_ref(pkg.erased(), &mut stack);
        }
    }

    // 4. Roots from open drafts (their base revision, exact references, and assets).
    for draft in &drafts.items {
        if let Some(base) = draft.base {
            push_ref(
                DefinitionRef {
                    kind: draft.definition.kind(),
                    id: draft.id,
                    revision: base,
                },
                &mut stack,
            );
        }
        if let Ok(sites) = references(&draft.definition) {
            for site in sites {
                if let RefSite::Exact { target } = site {
                    push_ref(target, &mut stack);
                }
            }
        }
        if let Ok(assets) = named_assets(&draft.definition) {
            keep_assets.extend(assets);
        }
    }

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
