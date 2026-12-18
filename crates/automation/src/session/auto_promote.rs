//! Automatic deduplicated promotion of newly designed custom / device-specific
//! parts into the user's default writable local library (`"My Local Library"`).
//!
//! Enforces three strict invariants:
//! 1. **Publish transaction boundary:** Unpublished drafts (draft-only lineages
//!    or lineages with pending unpublished edits in `Engine::drafts`) are NEVER
//!    auto-promoted.
//! 2. **Smart jellybean filter:** Generic passives (`0402`/`0603`/`0805`/`1206`
//!    R/C/L without a real manufacturer/MPN or bespoke datasheet provenance) and
//!    trivial board primitives (`fiducial`, `standoff`, `tie`) are skipped so
//!    they do not clutter the local library.
//! 3. **Deduplication:** Before writing, the target local library is checked by
//!    normalized `(manufacturer, mpn)` first, then generator `part_key`
//!    (`generator` + canonical parameters), then exact `name` (case-insensitive)
//!    and existing recorded origins — guaranteeing zero duplicate entries.
use super::{Session, hosted};
use sparksmith_core::catalog::SourceCatalog;
use sparksmith_core::ids::{
    ComponentRef, DefinitionId, DefinitionKind, DefinitionRef, LibraryId, PartRef, SourceLineageId,
};
use sparksmith_core::library::bundle::{Direction, SourceRevision};
use sparksmith_core::library::generated::{self, GeneratedPart};
use sparksmith_core::library::import::PromotePlan;
use sparksmith_core::library::{Drafts, Library};
use sparksmith_core::{Engine, LibraryCommand, Operation, Outcome, Query, QueryResult};
use sparksmith_io::library_folder::{self, Folder};

/// Summary returned when a part is auto-promoted to the default local library.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoPromoteReport {
    pub library: LibraryId,
    pub library_name: String,
    pub root: SourceRevision,
    pub written_records: usize,
}

/// Prepared bundle for background desktop auto-promotion (off the UI thread).
#[derive(Clone, Debug)]
pub struct PreparedAutoPromote {
    pub folder: Folder,
    pub root: DefinitionRef,
    pub library: LibraryId,
    pub library_name: String,
    pub plan: PromotePlan,
}

/// Generic passive / trivial primitive generators skipped unless customized.
const JELLYBEAN_PASSIVE_GENERATORS: &[&str] = &["chip", "molded", "electrolytic"];
const TRIVIAL_PRIMITIVE_GENERATORS: &[&str] = &["fiducial", "standoff", "tie"];

/// Normalized `(manufacturer, mpn)` pair for case-insensitive deduplication.
fn normalize_mpn_key(manufacturer: &str, mpn: &str) -> Option<(String, String)> {
    let mpn_norm = mpn.trim().to_ascii_lowercase();
    if mpn_norm.is_empty() {
        return None;
    }
    Some((manufacturer.trim().to_ascii_lowercase(), mpn_norm))
}

/// Whether `provenance` indicates bespoke datasheet / manual recreation work
/// (explicitly excluding boilerplate `"Made by the generator ..."` text, which
/// cites generic preset reference datasheets).
fn has_bespoke_provenance(provenance: &str) -> bool {
    let trimmed = provenance.trim();
    if trimmed.is_empty() || trimmed.starts_with("Made by the generator ") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("datasheet")
        || lower.contains(".pdf")
        || lower.contains("recreated from")
        || lower.contains("part-design")
}

/// Whether `token` is a generic passive descriptor, imperial/metric chip code,
/// or plain dimensional number (e.g. `0402`, `0603`, `r0805`, `1.6`, `mm`).
fn is_generic_passive_token(token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    if matches!(
        token,
        "chip"
            | "resistor"
            | "res"
            | "capacitor"
            | "cap"
            | "inductor"
            | "ind"
            | "ferrite"
            | "bead"
            | "fb"
            | "diode"
            | "led"
            | "molded"
            | "electrolytic"
            | "ceramic"
            | "mlcc"
            | "tantalum"
            | "smd"
            | "smt"
            | "tht"
            | "axial"
            | "radial"
            | "generic"
            | "passive"
            | "metric"
            | "imperial"
            | "mm"
            | "mil"
            | "x"
            | "r"
            | "c"
            | "l"
            | "d"
    ) {
        return true;
    }
    // Plain numbers / dimensions like "1.0", "0.5", "0402", "0603", "0805", "1206".
    if token
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | ','))
    {
        return true;
    }
    // Prefixed package codes like "r0402", "c0603", "l0805", "fb0603", "1.0mm".
    if let Some(rest) = token.strip_suffix("mm")
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        return true;
    }
    for prefix in ["fb", "r", "c", "l", "d"] {
        if let Some(rest) = token.strip_prefix(prefix)
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && matches!(
                rest,
                "01005"
                    | "0201"
                    | "0402"
                    | "0603"
                    | "0805"
                    | "1005"
                    | "1206"
                    | "1210"
                    | "1608"
                    | "1812"
                    | "2010"
                    | "2012"
                    | "2512"
                    | "3216"
            )
        {
            return true;
        }
    }
    // Common resistance/capacitance/inductance value tokens like "10k", "100nf", "4.7uh", "0r".
    for unit in [
        "ohm", "kohm", "mohm", "pf", "nf", "uf", "mf", "nh", "uh", "mh", "k", "m", "r", "f", "h",
        "v", "w",
    ] {
        if let Some(rest) = token.strip_suffix(unit)
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit() || c == '.')
        {
            return true;
        }
    }
    false
}

/// Whether `name` looks like a generic passive jellybean label rather than a
/// specific device or manufacturer part name.
pub fn is_generic_passive_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut saw_token = false;
    for raw in trimmed.split(|c: char| {
        c.is_whitespace() || matches!(c, '-' | '_' | '/' | '(' | ')' | ',' | '×' | 'Ω' | 'µ' | 'μ')
    }) {
        let token = raw.to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        saw_token = true;
        if !is_generic_passive_token(&token) {
            return false;
        }
    }
    saw_token
}

/// Resolve `root` (`DefinitionId`) to the latest published `Part` or `Component`
/// eligible for auto-promotion, strictly enforcing the publish transaction
/// boundary (never returning an unpublished draft or lineage with open draft
/// edits). If a published generated `Component` owns a sole orderable `Part`,
/// resolves to that `Part` so both the Part and its Component closure promote
/// together atomically.
pub fn resolve_published_root(
    library: &Library,
    drafts: &Drafts,
    root: DefinitionId,
) -> Option<DefinitionRef> {
    if drafts.get(root).is_some() {
        return None;
    }
    if let Some(part) = library.latest_parts().into_iter().find(|p| p.id == root) {
        if drafts.get(part.definition.component.id).is_some() {
            return None;
        }
        return Some(DefinitionRef {
            kind: DefinitionKind::Part,
            id: part.id,
            revision: part.revision,
        });
    }
    let comp = library
        .latest_components()
        .into_iter()
        .find(|c| c.id == root)?;
    let comp_ref = ComponentRef::new(comp.id, comp.revision);
    if let Some(part_ref) = generated::sole_orderable(library, comp_ref)
        && drafts.get(part_ref.id).is_none()
    {
        return Some(part_ref.erased());
    }
    Some(comp_ref.erased())
}

/// Smart filter deciding whether a published `Part` or `Component` should be
/// auto-saved into `"My Local Library"`.
pub fn should_auto_promote(library: &Library, drafts: &Drafts, root: DefinitionRef) -> bool {
    // Strict publish transaction boundary: never promote open/pending drafts.
    if drafts.get(root.id).is_some() {
        return false;
    }
    // Never re-promote an untouched revision that was imported from a library.
    if library
        .origins
        .iter()
        .any(|o| o.local == root && o.direction == Direction::Imported)
    {
        return false;
    }
    match root.kind {
        DefinitionKind::Part => {
            let Some(part) = library.part(PartRef::new(root.id, root.revision)) else {
                return false;
            };
            if drafts.get(part.definition.component.id).is_some() {
                return false;
            }
            !part.definition.mpn.trim().is_empty()
                || !part.definition.manufacturer.trim().is_empty()
                || !part.definition.references.is_empty()
        }
        DefinitionKind::Component => {
            let Some(comp) = library.component(ComponentRef::new(root.id, root.revision)) else {
                return false;
            };
            let comp_ref = ComponentRef::new(comp.id, comp.revision);
            // Any component pinned by a manufacturer Part with an MPN/maker is device-specific.
            let has_orderable_part = library.latest_parts().into_iter().any(|p| {
                p.definition.component == comp_ref
                    && (!p.definition.mpn.trim().is_empty()
                        || !p.definition.manufacturer.trim().is_empty())
            });
            if has_orderable_part {
                return true;
            }
            // Bespoke datasheet provenance or authored pin rules/constraints/resources.
            if !comp.definition.pin_rules.is_empty()
                || !comp.definition.constraints.is_empty()
                || !comp.definition.resources.is_empty()
                || has_bespoke_provenance(&comp.meta.provenance)
            {
                return true;
            }
            let is_two_pin_passive =
                matches!(comp.definition.designator_prefix.as_str(), "R" | "C" | "L")
                    && comp.definition.terminals.len() <= 2;

            if let Some(gen_part) = library.generated.iter().find(|g| g.root == root) {
                if !generated::declared_orderables(gen_part).is_empty() {
                    return true;
                }
                if TRIVIAL_PRIMITIVE_GENERATORS.contains(&gen_part.from.generator.as_str()) {
                    return false;
                }
                if JELLYBEAN_PASSIVE_GENERATORS.contains(&gen_part.from.generator.as_str()) {
                    return !is_generic_passive_name(&comp.meta.name);
                }
                if is_two_pin_passive && is_generic_passive_name(&comp.meta.name) {
                    return false;
                }
                // Non-trivial IC, connector, module, sensor, regulator, crystal, switch, etc.
                true
            } else {
                // Hand-authored (Part Editor / datasheet-to-component / part-design).
                !(is_two_pin_passive && is_generic_passive_name(&comp.meta.name))
            }
        }
        _ => false,
    }
}

/// Extract `(manufacturer, mpn)` identity keys for deduplication.
fn candidate_mpn_keys(library: &Library, root: DefinitionRef) -> Vec<(String, String)> {
    let mut keys = Vec::new();
    match root.kind {
        DefinitionKind::Part => {
            if let Some(part) = library.part(PartRef::new(root.id, root.revision))
                && let Some(key) =
                    normalize_mpn_key(&part.definition.manufacturer, &part.definition.mpn)
            {
                keys.push(key);
            }
        }
        DefinitionKind::Component => {
            let comp_ref = ComponentRef::new(root.id, root.revision);
            for part in library.latest_parts() {
                if part.definition.component == comp_ref
                    && let Some(key) =
                        normalize_mpn_key(&part.definition.manufacturer, &part.definition.mpn)
                {
                    keys.push(key);
                }
            }
            if let Some(gen_part) = library.generated.iter().find(|g| g.root == root) {
                for (maker, mpn) in generated::declared_orderables(gen_part) {
                    if let Some(key) = normalize_mpn_key(&maker, &mpn) {
                        keys.push(key);
                    }
                }
            }
        }
        _ => {}
    }
    keys
}

/// Candidate display name for exact-name deduplication.
fn candidate_name(library: &Library, root: DefinitionRef) -> Option<&str> {
    match root.kind {
        DefinitionKind::Part => library
            .part(PartRef::new(root.id, root.revision))
            .map(|p| p.meta.name.as_str()),
        DefinitionKind::Component => library
            .component(ComponentRef::new(root.id, root.revision))
            .map(|c| c.meta.name.as_str()),
        _ => None,
    }
}

/// Associated generator record for `part_key` deduplication.
fn candidate_generated(library: &Library, root: DefinitionRef) -> Option<&GeneratedPart> {
    match root.kind {
        DefinitionKind::Component => library.generated.iter().find(|g| g.root == root),
        DefinitionKind::Part => {
            let part = library.part(PartRef::new(root.id, root.revision))?;
            let comp_root = part.definition.component.erased();
            library.generated.iter().find(|g| g.root == comp_root)
        }
        _ => None,
    }
}

/// Whether `root` already exists in `folder`/`catalog` by origin, normalized
/// `(manufacturer, mpn)`, generator `part_key`, or exact `name`.
pub fn already_in_library(
    library: &Library,
    root: DefinitionRef,
    folder: &Folder,
    catalog: &SourceCatalog,
) -> bool {
    let target_lib = folder.manifest.library;
    // 1. Already promoted to or imported from this exact library revision.
    if library
        .origins
        .iter()
        .any(|o| o.local == root && o.origin.library == target_lib)
    {
        return true;
    }
    // 2. Normalized (manufacturer, mpn) deduplication first.
    let mpn_keys = candidate_mpn_keys(library, root);
    if !mpn_keys.is_empty() {
        for entry in &catalog.entries {
            let Some(entry_mpn) = entry.mpn.as_deref() else {
                continue;
            };
            let entry_maker = entry.manufacturer.as_deref().unwrap_or("");
            let Some((e_maker, e_mpn)) = normalize_mpn_key(entry_maker, entry_mpn) else {
                continue;
            };
            if mpn_keys.iter().any(|(c_maker, c_mpn)| {
                *c_mpn == e_mpn && (c_maker.is_empty() || e_maker.is_empty() || *c_maker == e_maker)
            }) {
                return true;
            }
        }
    }
    // 3. Generator part_key deduplication (same generator + params) for
    //    components without distinct manufacturer/MPN identity.
    if mpn_keys.is_empty()
        && let Some(gen_part) = candidate_generated(library, root)
    {
        let gen_id = gen_part.from.generator.as_str();
        let has_recipe_candidate = catalog.entries.iter().any(|e| {
            e.generated
                .as_ref()
                .is_some_and(|g| g.generator == gen_id)
                || e.recipe.is_some()
        });
        if has_recipe_candidate && let Ok(records) = library_folder::read_records(folder) {
            let target_kind = if root.kind == DefinitionKind::Part {
                DefinitionKind::Component
            } else {
                root.kind
            };
            if records.iter().any(|stored| {
                stored.record.kind == target_kind
                    && stored.record.generated.as_ref().is_some_and(|recipe| {
                        recipe.generator == gen_id && recipe.params == gen_part.from.params
                    })
            }) {
                return true;
            }
        }
    }
    // 4. Exact name match (case-insensitive, same kind) when no distinct MPN
    //    distinguishes the item.
    if mpn_keys.is_empty()
        && let Some(name) = candidate_name(library, root)
    {
        let trimmed = name.trim();
        if !trimmed.is_empty()
            && catalog
                .entries
                .iter()
                .any(|e| e.kind == root.kind && e.name.trim().eq_ignore_ascii_case(trimmed))
        {
            return true;
        }
    }
    false
}

/// Prepare a promote plan for `root` against `folder`/`catalog`, enforcing the
/// publish transaction boundary, smart filter, and deduplication. Shared by
/// both `Session` and the desktop Part Editor background writer.
pub fn prepare_auto_promote(
    engine: &Engine,
    root_id: DefinitionId,
    folder: &Folder,
    catalog: &SourceCatalog,
) -> Option<PreparedAutoPromote> {
    let library = &engine.project().library;
    let drafts = engine.drafts();
    let root = resolve_published_root(library, drafts, root_id)?;
    if !should_auto_promote(library, drafts, root) {
        return None;
    }
    if already_in_library(library, root, folder, catalog) {
        return None;
    }
    let members = sparksmith_core::library::bundle::closure(library, root).ok()?;
    let fresh: Vec<SourceLineageId> = (0..members.len())
        .map(|_| library_folder::new_lineage_id())
        .collect::<sparksmith_io::Result<Vec<_>>>()
        .ok()?;
    let target_lib = folder.manifest.library;
    let target_name = folder.manifest.name.clone();
    let QueryResult::Promote(plan) = engine
        .query(Query::PromotePreview {
            root,
            library: target_lib,
            name: target_name.clone(),
            fresh,
        })
        .ok()?
    else {
        return None;
    };
    Some(PreparedAutoPromote {
        folder: folder.clone(),
        root,
        library: target_lib,
        library_name: target_name,
        plan: *plan,
    })
}

/// Sort `DefinitionRef` candidates from a publish / body-replace outcome so
/// `Part` roots promote before their underlying `Component` roots (writing one
/// unified closure with zero duplicate passes).
pub fn ordered_roots(revisions: &[DefinitionRef]) -> Vec<DefinitionId> {
    let mut parts = Vec::new();
    let mut components = Vec::new();
    for rev in revisions {
        match rev.kind {
            DefinitionKind::Part if !parts.contains(&rev.id) => parts.push(rev.id),
            DefinitionKind::Component if !components.contains(&rev.id) => components.push(rev.id),
            _ => {}
        }
    }
    parts.extend(components);
    parts
}

impl Session {
    /// Automatically promote a published custom / device-specific `Component`
    /// or `Part` (`root`) into the user's default writable local library
    /// (`"My Local Library"`), if auto-save is enabled and the target library
    /// is configured and ready.
    ///
    /// Clean no-op when:
    /// - `auto_save_designed_parts` is disabled,
    /// - no writable `"My Local Library"` source is configured,
    /// - `root` is an unpublished draft or has pending draft changes,
    /// - `root` is a generic passive jellybean (`0402`/`0603`/`0805`/`1206` R/C/L),
    /// - an identical `(manufacturer, mpn)`, generator `part_key`, or exact `name`
    ///   already exists in `"My Local Library"`.
    pub fn promote_to_default_local_library(
        &mut self,
        root: DefinitionId,
    ) -> Option<AutoPromoteReport> {
        if !self.sources.auto_save_designed_parts() {
            return None;
        }
        let prepared = {
            let (folder, catalog) = self.sources.default_local_library()?;
            prepare_auto_promote(&self.engine, root, folder, catalog)?
        };
        let written = library_folder::write_bundle(&prepared.folder, &prepared.plan.bundle).ok()?;
        let rev = self.engine.revision();
        let operation = Operation::Library(LibraryCommand::Promote {
            root: prepared.root,
            library: prepared.library,
            name: prepared.library_name.clone(),
            fresh: prepared.plan.used.clone(),
        });
        if self.engine.apply_hosted(rev, operation, hosted()).is_ok() {
            // Fold origin bookkeeping into the preceding Generate/Publish undo step
            // so a single Undo still reverses the user's action cleanly.
            let _ = self.engine.join_last_step(rev);
        }
        self.sources.rescan();
        self.sources.wrote();
        Some(AutoPromoteReport {
            library: prepared.library,
            library_name: prepared.library_name,
            root: prepared.plan.bundle.root,
            written_records: written.written.len(),
        })
    }

    /// Trigger best-effort auto-promotion for any published custom/device-specific
    /// Parts or Components produced by `outcome`.
    pub(super) fn auto_promote_from_outcome(&mut self, outcome: &Outcome) {
        if !self.sources.auto_save_designed_parts() || self.sources.default_local_library().is_none()
        {
            return;
        }
        match outcome {
            Outcome::Generated { report } => {
                if report.root.kind == DefinitionKind::Component {
                    let _ = self.promote_to_default_local_library(report.root.id);
                }
            }
            Outcome::Published { revisions } => {
                for id in ordered_roots(revisions) {
                    let _ = self.promote_to_default_local_library(id);
                }
            }
            Outcome::BodyReplaced { report } => {
                for id in ordered_roots(&report.revisions) {
                    let _ = self.promote_to_default_local_library(id);
                }
            }
            _ => {}
        }
    }
}
