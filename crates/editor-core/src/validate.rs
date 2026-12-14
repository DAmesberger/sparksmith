//! Whole-document invariants. This module aggregates the domain validators;
//! it restates none of their rules.
use crate::diagnostics::{Error, Result};
use crate::ids::Id;
use crate::instances;
use crate::library::{self, Drafts};
use crate::model::{Project, collections};
use crate::{layout, nets, schematic};
use std::collections::BTreeSet;

/// Accept the implicit identity binding in an original single-use hierarchy.
pub(crate) fn adopt_single_use_sheets(project: &mut Project) -> Result<()> {
    // The original single-use hierarchy had no path table. Its one physical
    // component per local is unambiguous. Repeated definitions require explicit bindings.
    if !project.sheet_symbols.is_empty()
        && project.sheets.definitions.is_empty()
        && project.sheets.uses.is_empty()
        && project.sheets.locals.is_empty()
    {
        let mut seen = std::collections::BTreeSet::new();
        if !project.sheet_symbols.iter().all(|s| seen.insert(s.child)) {
            return Err(Error::Invalid(
                "Repeated sheets require physical occurrence bindings.".into(),
            ));
        }
        let base = project.clone();
        schematic::hierarchy::reconcile(&base, project, false, || false)?;
    }
    Ok(())
}

/// Every project invariant, as checked on decode.
pub fn project(p: &Project) -> Result<()> {
    library::validate(&p.library)?;
    project_except_library(p)
}

/// [`project`] after an edit of an already valid `before`. The library
/// snapshot changes only on `library.publish`, so its full revalidation,
/// which reruns every revision's publish findings, is skipped while it is
/// unchanged.
pub fn edited(before: &Project, after: &Project) -> Result<()> {
    if before.library != after.library {
        library::validate(&after.library)?;
    }
    // An edit that left the schematic as it was (a board edit) skips its
    // instance, schematic and net rules, which read only the schematic.
    project_checks(after, !before.same_schematic(after))
}

fn project_except_library(p: &Project) -> Result<()> {
    project_checks(p, true)
}

fn project_checks(p: &Project, schematic: bool) -> Result<()> {
    if p.material_table != crate::materials::BUILTIN_REVISION {
        return Err(Error::Unsupported(format!(
            "material table revision {} is not this build's ({}); package looks would change",
            p.material_table,
            crate::materials::BUILTIN_REVISION
        )));
    }
    if p.name.trim().is_empty() || p.name.len() > 256 || p.name.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "project name is empty, too long or contains control characters".into(),
        ));
    }
    schematic::sheets::check_properties(&p.properties)?;
    // Every collection, from its one declaration (`model::collections`).
    // Board-local object IDs are allocated from `p.next_id`.
    let mut ids = BTreeSet::new();
    for id in collections::object_ids(p) {
        if id == 0 || id >= p.next_id || !ids.insert(id) {
            return Err(Error::Invalid("invalid global identity allocation".into()));
        }
    }
    // Shared library definition lineages are allocated from `p.next_definition_id`.
    for id in collections::lineages(p) {
        if id == 0 || id >= p.next_definition_id {
            return Err(Error::Invalid(
                "invalid definition identity allocation".into(),
            ));
        }
    }
    p.rules.validate()?;
    let live_nets: BTreeSet<Id> = p.nets.iter().map(|n| n.id).collect();
    p.rules.validate_nets(&live_nets)?;
    if !p.production.within_bounds() {
        return Err(Error::Invalid(
            "fabrication.waiver_bounds: waivers need unique keys and bounded, printable text"
                .into(),
        ));
    }
    crate::model::import_review::check(&p.net_disagreements)?;
    crate::model::import_review::check_refused(&p.refused_import_tracks)?;
    crate::interface::check_table(&p.interface)?;
    if p.assembly_links.len() > crate::model::assembly_link::MAX_ASSEMBLY_LINKS {
        return Err(Error::Limit(format!(
            "assembly.limit: at most {} assembly links",
            crate::model::assembly_link::MAX_ASSEMBLY_LINKS
        )));
    }
    let mut link_ids = BTreeSet::new();
    for link in p.assembly_links.iter() {
        if link.id.0 == 0 || link.id.0 >= p.next_assembly_link || !link_ids.insert(link.id) {
            return Err(Error::Invalid(
                "assembly.link: assembly link ids must be unique and allocated".into(),
            ));
        }
        crate::interface::assembly_link::check_link(link)?;
    }
    instances::variants::check(p)?;
    if schematic {
        instances::check_all(p)?;
        instances::check_designators(p)?;
        schematic::validate(p)?;
        nets::validate(p)?;
    }
    instances::blocks::check(p)?;
    layout::validate(p)?;
    crate::plan::validate(p)?;
    Ok(())
}

/// The project plus its drafts: bounds, kinds, bases and allocated lineages.
pub fn document(p: &Project, drafts: &Drafts) -> Result<()> {
    project(p)?;
    drafts_only(p, drafts)
}

/// [`document`] after an edit of an already valid `before`; see [`edited`].
pub fn edited_document(before: &Project, after: &Project, drafts: &Drafts) -> Result<()> {
    edited(before, after)?;
    drafts_only(after, drafts)
}

/// Draft invariants against an already valid project.
pub fn drafts_only(p: &Project, drafts: &Drafts) -> Result<()> {
    library::drafts::validate(drafts, &p.library)?;
    for draft in &drafts.items {
        if draft.id.0 == 0 || draft.id.0 >= p.next_definition_id {
            return Err(Error::Invalid(format!(
                "draft {} does not name an allocated definition lineage",
                draft.id
            )));
        }
    }
    Ok(())
}
