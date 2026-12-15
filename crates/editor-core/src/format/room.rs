//! Whether a document can still be saved (review finding 15): its saved
//! document, with the identity a first save gives it, within
//! [`CONTAINER_MAX_DOCUMENT_BYTES`], and its container within
//! [`CONTAINER_MAX_BYTES`]. Reading a container and committing an edit
//! both ask, so an accepted document always has a save and a recovery
//! snapshot, and a refused edit leaves the document and its history as
//! they were.
//!
//! An engine asks on every commit, so the measure is kept per
//! copy-on-write section ([`Room`]): an edit measures only the sections it
//! wrote and the small rest of the project, which bounds the document from
//! above. Only a bound past the limit measures the whole document exactly.
use super::{
    CONTAINER_MAX_BYTES, CONTAINER_MAX_DOCUMENT_BYTES, EditorFile, FILE_VERSION, MultiBoardFile,
    tree_document_len, tree_multi_board_document_len,
};
use crate::diagnostics::{Error, Result};
use crate::library::Drafts;
use crate::model::collections::collections;
use crate::model::{Document, Project};
use serde::Serialize;
use std::sync::Arc;

/// An identity of the shape a first save gives ([`crate::first_save`]):
/// every identity is this long, so a document measured with it is measured
/// as its first save writes it.
const PLACEHOLDER_ID: &str = "00000000-0000-4000-8000-000000000000";
/// Bytes a non-empty section's file header and envelope can take beyond its
/// compact JSON payload, in the upper bound.
const SECTION_SLACK: usize = 64;
/// Bytes an empty JSONL collection file's header line takes.
const EMPTY_SECTION_SLACK: usize = 48;
/// Bytes one published revision or draft file header adds beyond its compact
/// JSON payload.
const ITEM_FILE_SLACK: usize = 96;
/// Bytes one JSONL record line can add beyond its raw struct compact JSON
/// (enum tag wrapper such as `{"kind":"drawing",...}` plus newline).
const RECORD_LINE_SLACK: usize = 32;
/// Fixed tree overhead for manifest, properties, board, rules, and sheet
/// headers beyond the skeleton's compact JSON.
const TREE_HEADER_SLACK: usize = 512;
/// Bytes the identity a first save adds can take, in the bound.
pub(super) const IDENTITY_SLACK: usize = 128;

/// Refuse `file` when it could not be saved: [`check_saveable`] at the
/// format's own limits.
pub fn check_file(file: &EditorFile) -> Result<()> {
    check_saveable(file, CONTAINER_MAX_DOCUMENT_BYTES)
}

/// Refuse `file` when its saved document, with an identity when it has
/// none, would exceed `limit` bytes, or its container
/// [`CONTAINER_MAX_BYTES`].
pub fn check_saveable(file: &EditorFile, limit: usize) -> Result<()> {
    exact(file, limit).map(|_| ())
}

/// Refuse `multi` when its saved multi-board tree, with an identity when it has
/// none, would exceed `limit` bytes, or its container [`CONTAINER_MAX_BYTES`].
pub fn check_multi_board_saveable(multi: &MultiBoardFile, limit: usize) -> Result<()> {
    let identified;
    let multi = if multi.project_id.is_none() {
        let mut copy = multi.clone();
        copy.project_id = Some(PLACEHOLDER_ID.to_owned());
        identified = copy;
        &identified
    } else {
        multi
    };
    let document = tree_multi_board_document_len(multi, limit).map_err(|_| too_large(limit))?;
    let mut assets: u64 = multi
        .library
        .assets
        .iter()
        .map(|a| a.data.len() as u64)
        .sum();
    for entry in multi.extra_entries.values() {
        match entry {
            crate::model::PreservedEntry::Text(_) => {}
            crate::model::PreservedEntry::Binary(bytes) => {
                assets = assets.saturating_add(bytes.len() as u64);
            }
            crate::model::PreservedEntry::Asset(asset) => {
                assets = assets.saturating_add(asset.len() as u64);
            }
        }
    }
    if (document as u64).saturating_add(assets) > CONTAINER_MAX_BYTES {
        return Err(Error::Limit(format!(
            "the project could not be saved: its file would exceed {} MiB",
            CONTAINER_MAX_BYTES / (1024 * 1024)
        )));
    }
    Ok(())
}

/// The saved document's length as its first save writes it, refused past
/// `limit`, with the container total checked.
fn exact(file: &EditorFile, limit: usize) -> Result<usize> {
    let identified;
    let file = if file.project.production.project_id.is_none() {
        let mut copy = file.clone();
        copy.project.production.project_id = Some(PLACEHOLDER_ID.to_owned());
        identified = copy;
        &identified
    } else {
        file
    };
    let document = tree_document_len(file, limit).map_err(|_| too_large(limit))?;
    let assets = asset_bytes(&file.project);
    if (document as u64).saturating_add(assets) > CONTAINER_MAX_BYTES {
        return Err(Error::Limit(format!(
            "the project could not be saved: its file would exceed {} MiB",
            CONTAINER_MAX_BYTES / (1024 * 1024)
        )));
    }
    Ok(document)
}

fn too_large(limit: usize) -> Error {
    Error::Limit(format!(
        "the project could not be saved: its document would exceed {} MiB",
        limit / (1024 * 1024)
    ))
}

fn asset_bytes(project: &Project) -> u64 {
    let mut total: u64 = project
        .library
        .assets
        .iter()
        .map(|a| a.data.len() as u64)
        .sum();
    if let Some(container) = project.container_state() {
        for (path, entry) in &container.preserved_entries {
            match entry {
                crate::model::PreservedEntry::Text(_) => {}
                crate::model::PreservedEntry::Binary(bytes) => {
                    total = total.saturating_add(bytes.len() as u64);
                }
                crate::model::PreservedEntry::Asset(asset) => {
                    let in_library = path
                        .strip_prefix(super::files::ASSET_FOLDER)
                        .and_then(crate::ids::ContentHash::parse)
                        .is_some_and(|h| project.library.assets.iter().any(|a| a.hash == h));
                    if !in_library {
                        total = total.saturating_add(asset.len() as u64);
                    }
                }
            }
        }
    }
    total
}

fn preserved_text_bytes(project: &Project) -> usize {
    project
        .container_state()
        .map_or(0, crate::model::ContainerState::preserved_text_bytes)
}

/// Compact single-line JSON byte count of a value, matching the tree format's
/// single-line JSONL records and compact document values.
#[derive(Clone, Copy, Default)]
struct Count {
    bytes: usize,
}

impl Count {
    fn of(value: &impl Serialize) -> Result<Self> {
        struct Writer(usize);
        impl std::io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.saturating_add(bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = Writer(0);
        serde_json::to_writer(&mut writer, value)
            .map_err(|e| Error::Invalid(format!("the document cannot be written: {e}")))?;
        Ok(Self { bytes: writer.0 })
    }

    fn section(self, items: usize, per_item_file: bool) -> usize {
        if per_item_file && items == 0 {
            return 0;
        }
        let slack = if self.bytes <= 2 {
            EMPTY_SECTION_SLACK
        } else {
            SECTION_SLACK
        };
        let overhead = if per_item_file {
            items.saturating_mul(ITEM_FILE_SLACK)
        } else {
            items.saturating_mul(RECORD_LINE_SLACK)
        };
        self.bytes.saturating_add(overhead).saturating_add(slack)
    }
}

trait SectionItems {
    fn item_count(&self) -> usize;
}

impl<T> SectionItems for Vec<T> {
    fn item_count(&self) -> usize {
        self.len()
    }
}

impl SectionItems for crate::model::interface::InterfaceTable {
    fn item_count(&self) -> usize {
        self.datums.len()
    }
}

impl SectionItems for crate::model::floorplan::Floorplan {
    fn item_count(&self) -> usize {
        1
    }
}

macro_rules! count_sections {
    (@one _) => { 0 };
    (@one $depth:literal) => { 1 };
    ($(($($field:ident).+; $section:tt; $ids:tt; $order:tt)),* $(,)?) => {
        0 $(+ count_sections!(@one $section))*
    };
}
/// The sections measured on their own: the collections declared with the
/// depth their value is written at in the saved document (`project` is
/// depth 1, its fields' values 2, the library's 3), from their one
/// declaration ([`crate::model::collections`]).
const SECTIONS: usize = collections!(count_sections);

/// The last document an engine measured, its sections' lengths and the
/// rest of it, kept so the next commit measures only what changed.
#[derive(Clone)]
struct Measured {
    document: Document,
    sections: [usize; SECTIONS],
    assets: usize,
    drafts: usize,
    rest: usize,
}

/// An engine's measure of its document's saved size ([`Room::admit`]).
#[derive(Clone)]
pub struct Room {
    limit: usize,
    /// Off for an engine whose commits are steps of one batch, measured
    /// when the batch commits.
    checks: bool,
    measured: Option<Measured>,
}

impl Default for Room {
    fn default() -> Self {
        Self {
            limit: CONTAINER_MAX_DOCUMENT_BYTES,
            checks: true,
            measured: None,
        }
    }
}

impl Room {
    /// A room of `limit` document bytes, for tests that fill one quickly.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// A room that admits everything: a batch's scratch engine, whose end
    /// result the real engine measures.
    pub fn unchecked() -> Self {
        Self {
            checks: false,
            ..Self::default()
        }
    }

    /// Forget what was measured: a new document came in whole.
    pub fn forget(&mut self) {
        self.measured = None;
    }

    /// Refuse `candidate` when it could not be saved ([`check_saveable`]):
    /// the bound from the sections it changed first, the exact measure
    /// only when the bound passes the limit.
    pub fn admit(&mut self, candidate: &Document) -> Result<()> {
        if !self.checks {
            return Ok(());
        }
        let measured = self.measure(candidate)?;
        let mut bound = measured
            .sections
            .iter()
            .chain([&measured.assets, &measured.drafts, &measured.rest])
            .fold(0usize, |sum, n| sum.saturating_add(*n))
            .saturating_add(preserved_text_bytes(&candidate.project));
        if candidate.project.production.project_id.is_none() {
            bound = bound.saturating_add(IDENTITY_SLACK);
        }
        let assets = asset_bytes(&candidate.project);
        let fits =
            bound <= self.limit && (bound as u64).saturating_add(assets) <= CONTAINER_MAX_BYTES;
        if !fits {
            let file = EditorFile {
                version: FILE_VERSION,
                project: (*candidate.project).clone(),
                drafts: (*candidate.drafts).clone(),
            };
            exact(&file, self.limit).map_err(|error| {
                Error::Limit(format!(
                    "{error}. This change was not made, so the project stays one that saves; remove something first, or split the design"
                ))
            })?;
        }
        self.measured = Some(measured);
        Ok(())
    }

    fn measure(&self, candidate: &Document) -> Result<Measured> {
        let before = self.measured.as_ref();
        let new = &candidate.project;
        let mut sections = [0usize; SECTIONS];
        let mut skeleton = (**new).clone();
        let previous = before.map_or([0usize; SECTIONS], |b| b.sections);
        let mut slots = sections.iter_mut().zip(previous);
        macro_rules! measure_sections {
            (@one _; $($field:ident).+) => {};
            (@one 3; $($field:ident).+) => {
                    let (slot, kept) = slots
                        .next()
                        .ok_or_else(|| Error::Invalid("a section is not counted".into()))?;
                    let unchanged = before.is_some_and(|b| {
                        same_section(&*b.document.project.$($field).+, &*new.$($field).+)
                    });
                    *slot = if unchanged {
                        kept
                    } else {
                        Count::of(&new.$($field).+)?.section(new.$($field).+.len(), true)
                    };
                    skeleton.$($field).+ = Default::default();
            };
            (@one $depth:literal; $($field:ident).+) => {
                    let (slot, kept) = slots
                        .next()
                        .ok_or_else(|| Error::Invalid("a section is not counted".into()))?;
                    let unchanged = before.is_some_and(|b| {
                        same_section(&*b.document.project.$($field).+, &*new.$($field).+)
                    });
                    *slot = if unchanged {
                        kept
                    } else {
                        Count::of(&new.$($field).+)?.section((&*new.$($field).+).item_count(), false)
                    };
                    skeleton.$($field).+ = Default::default();
            };
            ($(($($field:ident).+; $section:tt; $ids:tt; $order:tt)),* $(,)?) => {
                $(measure_sections!(@one $section; $($field).+);)*
            };
        }
        collections!(measure_sections);
        let assets = match before {
            Some(before)
                if same_section(
                    &*before.document.project.library.assets,
                    &*new.library.assets,
                ) =>
            {
                before.assets
            }
            _ => {
                let stripped: Vec<_> = new
                    .library
                    .assets
                    .iter()
                    .map(|a| {
                        let mut a = a.clone();
                        a.data = Default::default();
                        a
                    })
                    .collect();
                Count::of(&stripped)?.section(0, false)
            }
        };
        skeleton.library.assets = Default::default();
        let drafts = match before {
            Some(before) if Arc::ptr_eq(&before.document.drafts, &candidate.drafts) => {
                before.drafts
            }
            _ => Count::of(candidate.drafts.as_ref())?.section(candidate.drafts.items.len(), true),
        };
        let rest = match before {
            Some(before) if Arc::ptr_eq(&before.document.project, &candidate.project) => {
                before.rest
            }
            _ => Count::of(&Skeleton {
                version: FILE_VERSION,
                project: &skeleton,
                drafts: &Drafts::default(),
            })?
            .bytes
            .saturating_add(TREE_HEADER_SLACK),
        };
        Ok(Measured {
            document: candidate.clone(),
            sections,
            assets,
            drafts,
            rest,
        })
    }
}

/// Whether two copy-on-write sections are one, unchanged: a section's
/// value lives in its one shared allocation.
fn same_section<T>(a: &T, b: &T) -> bool {
    std::ptr::eq(a, b)
}

/// The saved form's outline, with the sections measured on their own left
/// empty.
#[derive(Serialize)]
struct Skeleton<'a> {
    version: u32,
    project: &'a Project,
    drafts: &'a Drafts,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{SheetDrawing, SheetItem};

    /// The bound is never below the exact saved length, for a document
    /// with something in many sections, before and after an edit.
    #[test]
    fn the_bound_is_never_below_the_saved_length() -> Result<()> {
        let engine = crate::Engine::demo()?;
        let document = engine.document().clone();
        let mut room = Room::default();
        let measured = room.measure(&document)?;
        let bound: usize = measured.sections.iter().sum::<usize>()
            + measured.assets
            + measured.drafts
            + measured.rest
            + IDENTITY_SLACK;
        let exact = exact(&EditorFile::from_document(&document), usize::MAX)?;
        assert!(bound >= exact, "bound {bound} below {exact}");
        // Above it by the slack per section and the skeleton's empty
        // placeholders: a few KiB, nothing that grows with the document.
        assert!(
            bound - exact <= 4096,
            "bound {bound} exact {exact} sections {:?} assets {} drafts {} rest {}",
            measured.sections,
            measured.assets,
            measured.drafts,
            measured.rest
        );
        room.admit(&document)?;
        Ok(())
    }

    /// A refused candidate leaves the room measuring the document it had.
    #[test]
    fn a_note_past_the_limit_is_refused() -> Result<()> {
        let engine = crate::Engine::demo()?;
        let document = engine.document().clone();
        let exact = exact(&EditorFile::from_document(&document), usize::MAX)?;
        let mut room = Room::with_limit(exact + 1024);
        room.admit(&document)?;
        let mut bigger = document.clone();
        let project = Arc::make_mut(&mut bigger.project);
        let id = project.next_id;
        project.drawings.push(SheetDrawing {
            id,
            sheet: Default::default(),
            item: SheetItem::Text {
                at: Default::default(),
                text: "x".repeat(4096),
                height_nm: crate::units::Nm::new(2_000_000)?,
                rotation: Default::default(),
            },
        });
        let refused = room.admit(&bigger).err().map(|e| e.to_string());
        assert!(
            refused
                .as_deref()
                .is_some_and(|m| m.contains("could not be saved")),
            "{refused:?}"
        );
        Ok(())
    }
}
