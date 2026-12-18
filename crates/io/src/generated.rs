//! Generated parts on load (slice GP1, `docs/generator-plugins.md`): every
//! part a generator module made is made again from the module embedded in
//! the project and its recorded parameters, and must give the recorded
//! result hash and exactly the stored revisions. Each distinct module is
//! checked and compiled once; every call runs under the host's fuel and
//! memory limits, so a hostile module costs bounded work.
use crate::{Error, Result};
use sparksmith_core::format::EditorFile;
use sparksmith_core::ids::ContentHash;
use sparksmith_core::library::generated;
use sparksmith_generators::abi::{Failure, Generated};
use sparksmith_generators::{Limits, WasmiRuntime};
use std::collections::BTreeMap;

/// The embedded modules a project's generated parts run on: each distinct
/// module compiled once, every call under the host's limits.
fn modules(
    runtime: &WasmiRuntime,
) -> impl FnMut(
    &sparksmith_core::library::PackedAsset,
    &sparksmith_generators::abi::v1::Request,
) -> std::result::Result<Generated, Failure>
+ '_ {
    let mut loaded = BTreeMap::new();
    move |module, request| {
        let hash: ContentHash = module.hash;
        let compiled = match loaded.entry(hash) {
            std::collections::btree_map::Entry::Occupied(found) => found.into_mut(),
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(runtime.load(&module.data)?)
            }
        };
        compiled.generate(request)
    }
}

/// Check every generated part of `file` against its embedded module.
pub fn verify(file: &EditorFile) -> Result<()> {
    let library = &file.project.library;
    if library.generated.is_empty() {
        return Ok(());
    }
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let mut run = modules(&runtime);
    generated::verify(library, &mut run).map_err(Error::Document)
}

/// Check every generated part across every board of a multi-board project.
pub fn verify_multi_board(multi: &sparksmith_core::format::MultiBoardFile) -> Result<()> {
    if multi
        .boards
        .values()
        .all(|board| board.project.library.generated.is_empty())
    {
        return Ok(());
    }
    let runtime = WasmiRuntime::new(Limits::DEFAULT);
    let mut run = modules(&runtime);
    for board in multi.boards.values() {
        let library = &board.project.library;
        if !library.generated.is_empty() {
            generated::verify(library, &mut run).map_err(Error::Document)?;
        }
    }
    Ok(())
}

/// Rewrite the project at `path` with each generated part's stored
/// definitions as its embedded generator makes them now: the expected
/// side the load check holds them to ([`generated::expansion`]), nothing
/// else. What to run when a host change (such as reading the pin-1
/// polarity from the generation) leaves a stored part stale, so the file
/// no longer opens; the examples are refreshed through it
/// (`SPARKSMITH_WRITE_EXAMPLE=1`, `crates/io/tests/example_files.rs`).
///
/// Refused, the file untouched, when a part cannot be made again as
/// recorded (its module, result hash, model or key map changed: those are
/// not stale but changed), or when the rewritten file, read back with the
/// check on, differs from the one read anywhere but in those parts'
/// definitions. The file is always written again through the project
/// writer, so a format the writer now spells otherwise is refreshed too.
/// Returns the parts rewritten, in words.
pub fn regenerate(path: &std::path::Path) -> Result<Vec<String>> {
    let read = if crate::persistence::folder::is_folder(path) {
        crate::persistence::folder::read_unverified(path)?
    } else {
        crate::persistence::container::read_unverified(path)?
    };
    let mut file = read.clone();
    let mut rewritten = Vec::new();
    let mut changed = Vec::new();
    {
        let library = &read.project.library;
        let runtime = WasmiRuntime::new(Limits::DEFAULT);
        let mut run = modules(&runtime);
        for check in generated::checks(library).map_err(Error::Document)? {
            let made = run(check.module, &check.request)
                .map_err(|f| Error::Document(generated::failure(&f)))?;
            let part = generated::expansion(library, &check, &made).map_err(Error::Document)?;
            if part.stored != part.expected {
                rewritten.push(part.name);
                changed.extend(part.expected);
            }
        }
    }
    for (at, definition) in &changed {
        put(&mut file.project.library, *at, definition.clone())?;
    }
    // Written beside the file and read back with the check on before it
    // replaces it.
    let staged = path.with_extension("regenerating.sparksmith");
    crate::write_project(&staged, &file)?;
    let again = crate::read_project(&staged);
    let kept = again.and_then(|mut again| {
        // Anything but the rewritten definitions must read back as it was.
        for (at, _) in &changed {
            let (_, before) = read.project.library.definition(*at).ok_or_else(|| {
                Error::Invalid(format!("regenerate: {at:?} is not in the file read"))
            })?;
            put(&mut again.project.library, *at, before)?;
        }
        if again == read {
            Ok(())
        } else {
            Err(Error::Invalid(
                "regenerate: the rewritten file differs from the one read beyond its generated parts; it was not written".into(),
            ))
        }
    });
    match kept {
        Ok(()) => std::fs::rename(&staged, path)?,
        Err(e) => {
            let _ = std::fs::remove_file(&staged);
            return Err(e);
        }
    }
    Ok(rewritten)
}

/// Set the published revision `at` of `library` to `definition`, of its
/// kind. Only [`regenerate`] rewrites a published revision, and only a
/// generated part's, to what its generator makes.
fn put(
    library: &mut sparksmith_core::library::Library,
    at: sparksmith_core::ids::DefinitionRef,
    definition: sparksmith_core::library::Definition,
) -> Result<()> {
    use sparksmith_core::library::Definition as D;
    fn set<T>(
        items: &mut [sparksmith_core::library::Published<T>],
        at: sparksmith_core::ids::DefinitionRef,
        value: T,
    ) -> Result<()> {
        let item = items
            .iter_mut()
            .find(|p| p.id == at.id && p.revision == at.revision)
            .ok_or_else(|| Error::Invalid(format!("regenerate: {at:?} is not in the library")))?;
        item.definition = value;
        Ok(())
    }
    match definition {
        D::Component(d) => set(&mut library.components, at, d),
        D::Symbol(d) => set(&mut library.symbols, at, d),
        D::Package(d) => set(&mut library.packages, at, d),
        D::Footprint(d) => set(&mut library.footprints, at, d),
        D::Binding(d) => set(&mut library.bindings, at, d),
        other => Err(Error::Invalid(format!(
            "regenerate: a generated part holds no {:?}",
            std::mem::discriminant(&other)
        ))),
    }
}
