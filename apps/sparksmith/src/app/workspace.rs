//! Desktop multi-board [`ProjectWorkspace`] state, board lifecycle operations
//! (switch, add, rename, duplicate, remove with impact preview), shared library
//! propagation across sibling boards, and the `Cmd/Ctrl+Shift+B` quick board
//! switcher dialog.
//!
//! `sparksmith_core::Engine` stays strictly single-board: [`ProjectWorkspace`]
//! owns the project-wide manifest metadata (`order`, `boards`, `assemblies`,
//! `mechanical`, `extensions`, `extra_entries`) and parks every inactive board's
//! live [`Engine`] with its own undo/redo stacks, dirty bit, and preserved
//! [`BoardViewState`]. The active board's live [`Engine`] is checked out into
//! `App::engine` and swapped cleanly on board switches.
use crate::app::browser::{BoardRowInfo, WorkspaceSummary};
use crate::file_ui::dialog_body;
use crate::kit;
use crate::pcb_editor::PcbMode;
use crate::shell::Workspace;
use serde_json::Value;
use sparksmith_assembly::model::AssemblySpec;
use sparksmith_core::format::{
    AssemblyManifestEntry, BoardManifestEntry, DEFAULT_BOARD_ID, DEFAULT_BOARD_PREFIX,
    FILE_VERSION, MechanicalManifestEntry, MultiBoardFile, PreservedEntry, ProjectKind,
    validate_board_slug,
};
use sparksmith_core::model::production::{board_id_for, is_guid};
use sparksmith_core::{DefinitionId, Engine, FirstSave, Id, NewBoard, SheetId};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Per-board editor selection and view state preserved across board switches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BoardViewState {
    pub workspace: Workspace,
    pub schematic_instance: Option<Id>,
    pub schematic_net: Option<Id>,
    pub schematic_sheet: Option<SheetId>,
    pub pcb_instance: Option<Id>,
    pub pcb_track: Option<Id>,
    pub pcb_net: Option<Id>,
    pub pcb_mode: PcbMode,
    pub pcb_3d: bool,
    pub browser_component: Option<DefinitionId>,
}

impl Default for BoardViewState {
    fn default() -> Self {
        Self {
            workspace: Workspace::Schematic,
            schematic_instance: None,
            schematic_net: None,
            schematic_sheet: None,
            pcb_instance: None,
            pcb_track: None,
            pcb_net: None,
            pcb_mode: PcbMode::Layout,
            pcb_3d: false,
            browser_component: None,
        }
    }
}

/// Canonical snapshot of the project-wide shared library and project metadata
/// used to detect real shared-library mutations without overwriting unchanged
/// sibling undo/redo stacks on board switches.
#[derive(Clone)]
struct SharedLibraryState {
    library: sparksmith_core::library::Library,
    drafts: Arc<sparksmith_core::library::Drafts>,
    next_definition_id: Id,
    project_name: String,
    material_table: u16,
}

impl SharedLibraryState {
    fn from_engine(engine: &Engine) -> Self {
        let project = engine.project();
        Self {
            library: project.library.clone(),
            drafts: Arc::clone(&engine.document().drafts),
            next_definition_id: project.next_definition_id,
            project_name: project.name.clone(),
            material_table: project.material_table,
        }
    }

    fn matches(&self, engine: &Engine) -> bool {
        let project = engine.project();
        let drafts = &engine.document().drafts;
        (Arc::ptr_eq(&self.drafts, drafts) || *self.drafts == **drafts)
            && self.library == project.library
            && self.next_definition_id == project.next_definition_id
            && self.project_name == project.name
            && self.material_table == project.material_table
    }
}

/// One board slot held inside [`ProjectWorkspace`].
pub(crate) struct BoardSlot {
    pub id: String,
    pub name: String,
    pub path: String,
    /// Updated display title from [`ProjectWorkspace::rename_board`], applied to
    /// `project.properties.title` on serialization without mutating undo history.
    pub renamed_title: Option<String>,
    /// Parked single-board [`Engine`] holding its own undo/redo history and
    /// document state. `None` only while checked out as `App::engine`.
    pub engine: Option<Engine>,
    /// Engine content revision (ignoring derived fill-copper refills) at last
    /// open or save for per-board dirty tracking.
    pub saved_revision: Option<u64>,
    /// Document snapshot at last open or save (O(1) `Arc` handle) so undoing
    /// back to the saved state clears the dirty bit cleanly.
    pub saved_document: Option<sparksmith_core::Document>,
    /// Last observed content revision of this board's engine.
    pub current_revision: u64,
    /// Shared library generation this board's engine was last synchronized to.
    pub library_generation: u64,
    /// Preserved selection and viewport state while parked.
    pub view: BoardViewState,
}

impl BoardSlot {
    pub(crate) fn is_dirty(&self, live_engine: Option<&Engine>) -> bool {
        let engine = live_engine.or(self.engine.as_ref());
        let rev = engine.map_or(self.current_revision, Engine::content_revision);
        if self.saved_revision == Some(rev) {
            return false;
        }
        if let (Some(saved), Some(eng)) = (&self.saved_document, engine) {
            let cur = eng.document();
            if Arc::ptr_eq(&saved.project, &cur.project) && Arc::ptr_eq(&saved.drafts, &cur.drafts)
            {
                return false;
            }
        }
        true
    }
}

/// Impact preview computed before removing a board from the project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BoardRemovalImpact {
    pub board_id: String,
    pub board_name: String,
    pub affected_assemblies: Vec<String>,
    pub affected_mates: Vec<String>,
    pub affected_interconnects: Vec<String>,
    pub has_unsaved_edits: bool,
}

/// Modal or quick-switcher action produced by [`BoardDialog::show`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DialogAction {
    Switch(String),
    OpenAdd,
    Add {
        name: String,
        slug: String,
    },
    Rename {
        board_id: String,
        name: String,
        slug: String,
    },
    Duplicate {
        source_id: String,
        name: String,
        slug: String,
    },
    ConfirmRemove(String),
}

/// Interactive board-management dialog or quick switcher (`Cmd/Ctrl+Shift+B`).
#[derive(Clone, Debug)]
pub(crate) enum BoardDialog {
    QuickSwitcher {
        filter: String,
    },
    Add {
        name: String,
        board_id: String,
        error: Option<String>,
    },
    Rename {
        board_id: String,
        name: String,
        error: Option<String>,
    },
    Duplicate {
        source_id: String,
        name: String,
        board_id: String,
        error: Option<String>,
    },
    RemoveConfirm {
        impact: BoardRemovalImpact,
    },
}

/// Desktop multi-board project workspace hosting all boards of the open
/// `.sparksmith` container while keeping `sparksmith_core::Engine` single-board.
pub(crate) struct ProjectWorkspace {
    /// Manifest board order (`boards[0]`, `boards[1]`, …).
    pub order: Vec<String>,
    /// All boards keyed by board slug (`id`).
    pub boards: BTreeMap<String, BoardSlot>,
    /// Currently checked-out board slug (whose live `Engine` sits in `App::engine`).
    pub active_board: String,
    pub kind: ProjectKind,
    pub min_reader_version: u32,
    pub required_features: Vec<String>,
    pub assemblies: Vec<AssemblyManifestEntry>,
    pub mechanical: Vec<MechanicalManifestEntry>,
    pub extensions: BTreeMap<String, Value>,
    pub extra_entries: BTreeMap<String, PreservedEntry>,
    /// True when boards were added, renamed, duplicated, or removed since last save.
    pub structure_dirty: bool,
    /// Monotonic generation bumped on any workspace structural mutation or board switch.
    pub generation: u64,
    /// Monotonic generation bumped only when the shared library / drafts /
    /// project metadata actually changed on the active board.
    shared_library_generation: u64,
    /// Canonical snapshot of the latest shared library / drafts state.
    shared_library: SharedLibraryState,
    /// Optional open board dialog or quick switcher.
    pub dialog: Option<BoardDialog>,
}

impl ProjectWorkspace {
    /// Wrap a brand-new or single-board [`Engine`] into a 1-board workspace.
    pub(crate) fn single_from_engine(engine: &Engine) -> Self {
        let project = engine.project();
        let (
            active_id,
            active_name,
            active_path,
            kind,
            min_reader_version,
            required_features,
            assemblies,
            mechanical,
            extensions,
            extra_entries,
        ) = if let Some(c) = project.container_state() {
            let name = c
                .boards
                .iter()
                .find(|b| b.id == c.active_board_id)
                .map_or_else(|| project.name.clone(), |b| b.name.clone());
            let extra = c
                .preserved_entries
                .iter()
                .filter(|(p, _)| !p.starts_with("boards/") && !p.starts_with("assets/sha256/"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (
                c.active_board_id.clone(),
                name,
                c.active_board_path.clone(),
                c.kind,
                c.min_reader_version,
                c.required_features.clone(),
                c.assemblies.clone(),
                c.mechanical.clone(),
                c.extensions.clone(),
                extra,
            )
        } else {
            (
                DEFAULT_BOARD_ID.to_owned(),
                project.name.clone(),
                DEFAULT_BOARD_PREFIX.to_owned(),
                ProjectKind::Project,
                FILE_VERSION,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                BTreeMap::new(),
                BTreeMap::new(),
            )
        };
        let rev = engine.content_revision();
        let saved_doc = engine.document().clone();
        let mut boards = BTreeMap::new();
        boards.insert(
            active_id.clone(),
            BoardSlot {
                id: active_id.clone(),
                name: active_name,
                path: active_path,
                renamed_title: None,
                engine: None,
                saved_revision: Some(rev),
                saved_document: Some(saved_doc),
                current_revision: rev,
                library_generation: 0,
                view: BoardViewState::default(),
            },
        );
        Self {
            order: vec![active_id.clone()],
            boards,
            active_board: active_id,
            kind,
            min_reader_version,
            required_features,
            assemblies,
            mechanical,
            extensions,
            extra_entries,
            structure_dirty: false,
            generation: 0,
            shared_library_generation: 0,
            shared_library: SharedLibraryState::from_engine(engine),
            dialog: None,
        }
    }

    /// Construct a multi-board workspace and the active board's live [`Engine`]
    /// from a decoded [`MultiBoardFile`].
    pub(crate) fn from_multi_board(
        multi: MultiBoardFile,
        preferred_active: Option<&str>,
        recovered: bool,
        context: Option<Arc<sparksmith_core::library::standards::Context>>,
        dk_estimates: &sparksmith_core::model::GlassDk,
    ) -> sparksmith_core::Result<(Self, Engine)> {
        let active_id = preferred_active
            .filter(|id| multi.boards.contains_key(*id))
            .unwrap_or_else(|| multi.primary_board_id())
            .to_owned();

        let mut order = Vec::with_capacity(multi.board_entries.len());
        let mut slots = BTreeMap::new();
        let mut active_engine: Option<Engine> = None;

        for entry in multi.board_entries {
            let Some(file) = multi.boards.get(&entry.id).cloned() else {
                continue;
            };
            let mut engine = Engine::from_file_with(file, dk_estimates)?;
            if let Some(ctx) = context.as_ref() {
                engine.set_context(Arc::clone(ctx));
            }
            let rev = engine.content_revision();
            let saved_revision = (!recovered).then_some(rev);
            let saved_document = (!recovered).then(|| engine.document().clone());
            order.push(entry.id.clone());
            if entry.id == active_id {
                active_engine = Some(engine);
                slots.insert(
                    entry.id.clone(),
                    BoardSlot {
                        id: entry.id,
                        name: entry.name,
                        path: entry.path,
                        renamed_title: None,
                        engine: None,
                        saved_revision,
                        saved_document,
                        current_revision: rev,
                        library_generation: 0,
                        view: BoardViewState::default(),
                    },
                );
            } else {
                slots.insert(
                    entry.id.clone(),
                    BoardSlot {
                        id: entry.id,
                        name: entry.name,
                        path: entry.path,
                        renamed_title: None,
                        engine: Some(engine),
                        saved_revision,
                        saved_document,
                        current_revision: rev,
                        library_generation: 0,
                        view: BoardViewState::default(),
                    },
                );
            }
        }

        let Some(engine) = active_engine else {
            return Err(sparksmith_core::Error::Invalid(
                "Project container has no loadable boards.".into(),
            ));
        };

        let shared_library = SharedLibraryState::from_engine(&engine);
        Ok((
            Self {
                order,
                boards: slots,
                active_board: active_id,
                kind: multi.kind,
                min_reader_version: multi.min_reader_version,
                required_features: multi.required_features,
                assemblies: multi.assemblies,
                mechanical: multi.mechanical,
                extensions: multi.extensions,
                extra_entries: multi.extra_entries,
                structure_dirty: recovered,
                generation: 0,
                shared_library_generation: 0,
                shared_library,
                dialog: None,
            },
            engine,
        ))
    }

    /// Construct a multi-board workspace around an already-live active board
    /// [`Engine`] (used when a hosted session opens a multi-board `.sparksmith`
    /// file and returns `FileChange::Opened { multi_board: Some(..) }`),
    /// hydrating every sibling board into a parked [`BoardSlot`] while keeping
    /// `active_engine` (its revision, refilled copper, and any post-open edits)
    /// intact (`ASM-1`).
    pub(crate) fn from_multi_board_for_active_engine(
        multi: MultiBoardFile,
        active_engine: &Engine,
        clean_revision: u64,
        context: Option<Arc<sparksmith_core::library::standards::Context>>,
        dk_estimates: &sparksmith_core::model::GlassDk,
    ) -> sparksmith_core::Result<Self> {
        let active_id = active_engine
            .project()
            .container_state()
            .map(|c| c.active_board_id.as_str())
            .filter(|id| multi.boards.contains_key(*id))
            .unwrap_or_else(|| multi.primary_board_id())
            .to_owned();

        let mut order = Vec::with_capacity(multi.board_entries.len());
        let mut slots = BTreeMap::new();
        let active_clean = active_engine.revision() == clean_revision;

        for entry in multi.board_entries {
            if entry.id == active_id {
                let rev = active_engine.content_revision();
                let saved_revision = active_clean.then_some(rev);
                let saved_document = active_clean.then(|| active_engine.document().clone());
                order.push(entry.id.clone());
                slots.insert(
                    entry.id.clone(),
                    BoardSlot {
                        id: entry.id,
                        name: entry.name,
                        path: entry.path,
                        renamed_title: None,
                        engine: None,
                        saved_revision,
                        saved_document,
                        current_revision: rev,
                        library_generation: 0,
                        view: BoardViewState::default(),
                    },
                );
                continue;
            }
            let Some(file) = multi.boards.get(&entry.id).cloned() else {
                continue;
            };
            let mut engine = Engine::from_file_with(file, dk_estimates)?;
            if let Some(ctx) = context.as_ref() {
                engine.set_context(Arc::clone(ctx));
            }
            let rev = engine.content_revision();
            let saved_document = Some(engine.document().clone());
            order.push(entry.id.clone());
            slots.insert(
                entry.id.clone(),
                BoardSlot {
                    id: entry.id,
                    name: entry.name,
                    path: entry.path,
                    renamed_title: None,
                    engine: Some(engine),
                    saved_revision: Some(rev),
                    saved_document,
                    current_revision: rev,
                    library_generation: 0,
                    view: BoardViewState::default(),
                },
            );
        }

        if !slots.contains_key(&active_id) {
            return Err(sparksmith_core::Error::Invalid(
                "Project container has no loadable boards.".into(),
            ));
        }

        let baseline_library = SharedLibraryState {
            library: multi.library,
            drafts: Arc::new(multi.drafts),
            next_definition_id: multi.next_definition_id,
            project_name: multi.name,
            material_table: multi.material_table,
        };
        let mut ws = Self {
            order,
            boards: slots,
            active_board: active_id,
            kind: multi.kind,
            min_reader_version: multi.min_reader_version,
            required_features: multi.required_features,
            assemblies: multi.assemblies,
            mechanical: multi.mechanical,
            extensions: multi.extensions,
            extra_entries: multi.extra_entries,
            structure_dirty: false,
            generation: 0,
            shared_library_generation: 0,
            shared_library: baseline_library,
            dialog: None,
        };
        ws.propagate_shared_library(active_engine);
        Ok(ws)
    }

    pub(crate) fn active_board_id(&self) -> &str {
        &self.active_board
    }

    pub(crate) fn active_board_name(&self) -> &str {
        self.boards
            .get(&self.active_board)
            .map_or(self.active_board.as_str(), |s| s.name.as_str())
    }

    #[cfg(test)]
    pub(crate) fn board_count(&self) -> usize {
        self.order.len()
    }

    pub(crate) fn is_multi_board(&self) -> bool {
        self.order.len() > 1
    }

    /// True if any board in the workspace has unsaved edits or the board set
    /// itself changed (added/renamed/duplicated/removed) since last save.
    pub(crate) fn is_any_dirty(&self, active_engine: &Engine) -> bool {
        if self.structure_dirty {
            return true;
        }
        for (id, slot) in &self.boards {
            let live = (*id == self.active_board).then_some(active_engine);
            if slot.is_dirty(live) {
                return true;
            }
        }
        false
    }

    /// Whether this workspace requires multi-board serialization (pending
    /// structural edits, more than 1 board, non-default board slug, custom
    /// display name, or preserved assemblies/mechanical/extensions).
    pub(crate) fn needs_multi_board_io(&self, active_engine: &Engine) -> bool {
        if self.structure_dirty
            || self.order.len() != 1
            || self.active_board != DEFAULT_BOARD_ID
            || !self.assemblies.is_empty()
            || !self.mechanical.is_empty()
            || !self.extensions.is_empty()
            || !self.extra_entries.is_empty()
            || self.kind != ProjectKind::Project
            || self.min_reader_version != FILE_VERSION
            || !self.required_features.is_empty()
        {
            return true;
        }
        self.boards.get(&self.active_board).is_some_and(|slot| {
            slot.path != DEFAULT_BOARD_PREFIX
                || slot.renamed_title.is_some()
                || slot.name != active_engine.project().name
        })
    }

    /// Record the latest content revision of the active board's engine.
    pub(crate) fn observe_active(&mut self, active_engine: &Engine) {
        if let Some(slot) = self.boards.get_mut(&self.active_board) {
            let rev = active_engine.content_revision();
            if slot.current_revision != rev {
                slot.current_revision = rev;
                self.generation = self.generation.saturating_add(1);
            }
        }
    }

    /// Mark all boards saved at their current content revisions.
    pub(crate) fn mark_all_saved(&mut self, active_engine: &Engine) {
        let active_rev = active_engine.content_revision();
        let active_doc = active_engine.document().clone();
        let single_board = !self.is_multi_board();
        let prev_project_name = self.shared_library.project_name.clone();
        let next_project_name = active_engine.project().name.clone();
        for (id, slot) in &mut self.boards {
            if *id == self.active_board {
                if single_board
                    && slot.renamed_title.is_none()
                    && slot.name == prev_project_name
                    && !next_project_name.is_empty()
                {
                    slot.name = next_project_name.clone();
                    self.shared_library.project_name = next_project_name.clone();
                }
                slot.current_revision = active_rev;
                slot.saved_revision = Some(active_rev);
                slot.saved_document = Some(active_doc.clone());
            } else if let Some(eng) = slot.engine.as_ref() {
                let rev = eng.content_revision();
                slot.current_revision = rev;
                slot.saved_revision = Some(rev);
                slot.saved_document = Some(eng.document().clone());
            } else {
                slot.saved_revision = Some(slot.current_revision);
            }
        }
        self.structure_dirty = false;
    }

    /// Propagate `first_save` name and identity onto every parked board without
    /// overwriting any board's own display name.
    pub(crate) fn adopt_first_save(&mut self, given: &FirstSave, active_engine: &Engine) {
        let single_board = !self.is_multi_board();
        let prev_project_name = self.shared_library.project_name.clone();
        let next_project_name = active_engine.project().name.clone();
        if single_board
            && let Some(slot) = self.boards.get_mut(&self.active_board)
            && slot.renamed_title.is_none()
            && slot.name == prev_project_name
            && !next_project_name.is_empty()
        {
            slot.name = next_project_name;
        }
        for slot in self.boards.values_mut() {
            if let Some(engine) = slot.engine.as_mut() {
                engine.adopt_first_save(given);
            }
        }
        self.shared_library.project_name = active_engine.project().name.clone();
    }

    /// Propagate `Area::Component` library/draft mutations (and shared project
    /// name / material table / monotonic `next_definition_id`) from
    /// `active_engine` to every parked sibling board WITHOUT wiping any sibling
    /// board's per-board undo/redo stack, and WITHOUT rewriting parked boards'
    /// history when the active board did not change the shared library.
    pub(crate) fn propagate_shared_library(&mut self, active_engine: &Engine) {
        if self.boards.len() <= 1 {
            self.shared_library = SharedLibraryState::from_engine(active_engine);
            return;
        }
        let mut max_def = active_engine.project().next_definition_id;
        for slot in self.boards.values() {
            if let Some(engine) = slot.engine.as_ref() {
                max_def = max_def.max(engine.project().next_definition_id);
            }
        }
        let active_changed = !self.shared_library.matches(active_engine)
            || max_def > self.shared_library.next_definition_id;
        if active_changed {
            self.shared_library_generation = self.shared_library_generation.saturating_add(1);
            let mut next_state = SharedLibraryState::from_engine(active_engine);
            next_state.next_definition_id = next_state.next_definition_id.max(max_def);
            self.shared_library = next_state;
            if let Some(active_slot) = self.boards.get_mut(&self.active_board) {
                active_slot.library_generation = self.shared_library_generation;
            }
        } else {
            let any_behind = self.boards.iter().any(|(id, slot)| {
                *id != self.active_board && slot.library_generation < self.shared_library_generation
            });
            if !any_behind {
                return;
            }
        }

        let target_gen = self.shared_library_generation;
        let active_project = active_engine.project();
        let active_drafts = active_engine.drafts();
        let mut propagated = false;
        for (id, slot) in &mut self.boards {
            if *id == self.active_board || slot.library_generation == target_gen {
                continue;
            }
            if let Some(engine) = slot.engine.as_mut() {
                engine.adopt_shared_library(
                    &active_project.library,
                    active_drafts,
                    max_def,
                    &active_project.name,
                    active_project.material_table,
                );
                slot.library_generation = target_gen;
                propagated = true;
            }
        }
        if propagated {
            self.generation = self.generation.saturating_add(1);
        }
    }

    /// Garbage-collect unreferenced library revisions and packed assets across
    /// the entire workspace (the active board AND every live parked sibling
    /// board), validating every board against the compacted library before
    /// propagating it to all engines via `adopt_shared_library`.
    #[allow(dead_code)]
    pub(crate) fn compact_shared_library(
        &mut self,
        active_engine: &mut Engine,
    ) -> Result<sparksmith_core::model::CompactReport, String> {
        self.propagate_shared_library(active_engine);

        let mut extra_roots = Vec::new();
        let mut extra_assets = BTreeSet::new();

        for id in &self.order {
            if id == &self.active_board {
                continue;
            }
            let slot = self.boards.get(id).ok_or_else(|| {
                format!("Cannot compact shared library: board '{id}' is missing from workspace.")
            })?;
            let sibling_engine = slot.engine.as_ref().ok_or_else(|| {
                format!("Cannot compact shared library: board '{id}' engine is unavailable.")
            })?;
            sparksmith_core::model::compact::collect_project_roots(
                sibling_engine.project(),
                sibling_engine.drafts(),
                &mut extra_roots,
                &mut extra_assets,
            );
        }

        // Belt-and-suspenders: if this single-slot workspace wraps an unhydrated
        // multi-board container, also decode its preserved sibling boards and fail
        // closed if any sibling payload is missing or corrupt.
        let preserved_siblings = if self.order.len() == 1
            && active_engine
                .project()
                .container_state()
                .is_some_and(sparksmith_core::model::ContainerState::is_multi_board)
        {
            let decoded = sparksmith_core::format::tree::decode_preserved_sibling_boards(
                active_engine.project(),
            )
            .map_err(|e| {
                format!(
                    "Cannot compact shared library on multi-board project because sibling boards could not be decoded: {e}"
                )
            })?;
            let empty_drafts = sparksmith_core::library::Drafts::default();
            for (_, sibling) in &decoded {
                sparksmith_core::model::compact::collect_project_roots(
                    sibling,
                    &empty_drafts,
                    &mut extra_roots,
                    &mut extra_assets,
                );
            }
            decoded
        } else {
            Vec::new()
        };

        let mut candidate = active_engine.project().clone();
        let shared_drafts = active_engine.drafts().clone();
        let max_def = self
            .max_definition_id(active_engine)
            .max(candidate.next_definition_id);
        let report = sparksmith_core::model::compact::compact_with_extra_roots(
            &mut candidate,
            &shared_drafts,
            extra_roots,
            extra_assets,
        );
        candidate.next_definition_id = max_def;

        // Validate active board and every sibling board before adopting.
        sparksmith_core::validate::document(&candidate, &shared_drafts).map_err(|e| {
            format!(
                "Shared library compact refused: active board '{}' failed validation: {e}",
                self.active_board
            )
        })?;
        for id in &self.order {
            if id == &self.active_board {
                continue;
            }
            let sibling_engine = self
                .boards
                .get(id)
                .and_then(|s| s.engine.as_ref())
                .ok_or_else(|| {
                    format!("Cannot compact shared library: board '{id}' engine is unavailable.")
                })?;
            let mut sibling_candidate = sibling_engine.project().clone();
            sibling_candidate.library = candidate.library.clone();
            sibling_candidate.next_definition_id =
                sibling_candidate.next_definition_id.max(max_def);
            sparksmith_core::validate::document(&sibling_candidate, &shared_drafts).map_err(
                |e| {
                    format!(
                        "Shared library compact refused: sibling board '{id}' failed validation: {e}"
                    )
                },
            )?;
        }
        for (sibling_id, mut sibling) in preserved_siblings {
            sibling.library = candidate.library.clone();
            sibling.next_definition_id = sibling.next_definition_id.max(max_def);
            sparksmith_core::validate::document(&sibling, &shared_drafts).map_err(|e| {
                format!(
                    "Shared library compact refused: preserved sibling board '{sibling_id}' failed validation: {e}"
                )
            })?;
        }

        if report.removed_revisions > 0 || report.removed_assets > 0 {
            active_engine.adopt_shared_library(
                &candidate.library,
                &shared_drafts,
                max_def,
                &candidate.name,
                candidate.material_table,
            );
            self.propagate_shared_library(active_engine);
            self.structure_dirty = true;
            self.generation = self.generation.saturating_add(1);
        }
        Ok(report)
    }

    /// Switch the active board to `target_id`, parking `active_engine` with its
    /// undo/redo history and `outgoing_view`, and returning the target board's
    /// preserved [`BoardViewState`].
    pub(crate) fn switch_to(
        &mut self,
        target_id: &str,
        active_engine: &mut Engine,
        outgoing_view: BoardViewState,
    ) -> Result<BoardViewState, String> {
        if target_id == self.active_board {
            return Ok(outgoing_view);
        }
        if !self.boards.contains_key(target_id) {
            return Err(format!(
                "Board '{target_id}' does not exist in this project."
            ));
        }
        // Keep shared library / project metadata synchronized before swapping.
        self.propagate_shared_library(active_engine);

        let incoming_engine = self
            .boards
            .get_mut(target_id)
            .and_then(|s| s.engine.take())
            .ok_or_else(|| format!("Board '{target_id}' engine is unavailable."))?;
        let incoming_view = self
            .boards
            .get(target_id)
            .map(|s| s.view.clone())
            .unwrap_or_default();

        let outgoing_rev = active_engine.content_revision();
        let outgoing_engine = std::mem::replace(active_engine, incoming_engine);
        let old_id = std::mem::replace(&mut self.active_board, target_id.to_owned());

        if let Some(old_slot) = self.boards.get_mut(&old_id) {
            old_slot.current_revision = outgoing_rev;
            old_slot.view = outgoing_view;
            old_slot.engine = Some(outgoing_engine);
        }
        if let Some(new_slot) = self.boards.get_mut(&self.active_board) {
            new_slot.current_revision = active_engine.content_revision();
        }
        self.generation = self.generation.saturating_add(1);
        Ok(incoming_view)
    }

    /// Add a new blank board seeded with the project's shared library, drafts,
    /// name, and standards context, giving it a permanent immutable UUID
    /// (`Production::board_id` and `boards/<id>/`), and switch to it.
    pub(crate) fn add_board(
        &mut self,
        raw_name: &str,
        raw_slug: Option<&str>,
        active_engine: &mut Engine,
        outgoing_view: BoardViewState,
    ) -> Result<(String, BoardViewState), String> {
        self.propagate_shared_library(active_engine);
        let name = validate_board_display_name(raw_name)?;
        let board_id = self.resolve_new_board_id(&name, raw_slug)?;
        let board_guid = self.fabrication_guid_for_new_board(&board_id, &name, active_engine);
        let new_engine = build_blank_sibling_engine(active_engine, &name, board_guid)?;
        let rev = new_engine.content_revision();
        let path = format!("boards/{board_id}");

        self.order.push(board_id.clone());
        self.boards.insert(
            board_id.clone(),
            BoardSlot {
                id: board_id.clone(),
                name,
                path,
                renamed_title: None,
                engine: Some(new_engine),
                saved_revision: None,
                saved_document: None,
                current_revision: rev,
                library_generation: self.shared_library_generation,
                view: BoardViewState::default(),
            },
        );
        self.structure_dirty = true;
        let view = self.switch_to(&board_id, active_engine, outgoing_view)?;
        Ok((board_id, view))
    }

    /// Duplicate an existing board (including its schematic, PCB layout, rules,
    /// and board shape, with a fresh immutable UUID `board_id` and fabrication
    /// GUID) and switch to the copy.
    pub(crate) fn duplicate_board(
        &mut self,
        source_id: &str,
        raw_name: &str,
        raw_slug: Option<&str>,
        active_engine: &mut Engine,
        outgoing_view: BoardViewState,
    ) -> Result<(String, BoardViewState), String> {
        self.propagate_shared_library(active_engine);
        let name = validate_board_display_name(raw_name)?;
        let board_id = self.resolve_new_board_id(&name, raw_slug)?;
        let board_guid = self.fabrication_guid_for_new_board(&board_id, &name, active_engine);

        let mut copy_file = if source_id == self.active_board {
            active_engine.to_file()
        } else {
            self.boards
                .get(source_id)
                .and_then(|s| s.engine.as_ref())
                .ok_or_else(|| format!("Board '{source_id}' does not exist."))?
                .to_file()
        };
        copy_file.project.container = Default::default();
        copy_file.project.production.board_id = Some(board_guid);
        copy_file.project.properties.title = name.clone();
        copy_file.project.library = active_engine.project().library.clone();
        copy_file.drafts = active_engine.drafts().clone();
        copy_file.project.next_definition_id = self.max_definition_id(active_engine);

        let dk = &active_engine.project().stackup.dk_estimates.0;
        let mut dup_engine = Engine::from_file_with(copy_file, dk)
            .map_err(|e| format!("Could not duplicate board '{source_id}': {e}"))?;
        if let Some(ctx) = active_engine.context() {
            dup_engine.set_context(Arc::clone(ctx));
        }
        let rev = dup_engine.content_revision();

        let insert_at = self
            .order
            .iter()
            .position(|id| id == source_id)
            .map_or(self.order.len(), |idx| idx + 1);
        self.order.insert(insert_at, board_id.clone());
        self.boards.insert(
            board_id.clone(),
            BoardSlot {
                id: board_id.clone(),
                name,
                path: format!("boards/{board_id}"),
                renamed_title: None,
                engine: Some(dup_engine),
                saved_revision: None,
                saved_document: None,
                current_revision: rev,
                library_generation: self.shared_library_generation,
                view: BoardViewState::default(),
            },
        );
        self.structure_dirty = true;
        let view = self.switch_to(&board_id, active_engine, outgoing_view)?;
        Ok((board_id, view))
    }

    /// Rename a board's human display name (unrestricted UTF-8, duplicates
    /// allowed) without mutating its permanent immutable `board_id`,
    /// `boards/<id>/` path, assembly references, remote Hub history, or undo
    /// stack. Refuses attempts to change `board_id`.
    pub(crate) fn rename_board(
        &mut self,
        board_id: &str,
        raw_name: &str,
        raw_slug: Option<&str>,
    ) -> Result<String, String> {
        let name = validate_board_display_name(raw_name)?;
        if !self.boards.contains_key(board_id) {
            return Err(format!("Board '{board_id}' does not exist."));
        }
        if let Some(requested_slug) = raw_slug.map(str::trim).filter(|s| !s.is_empty())
            && requested_slug != board_id
        {
            return Err(
                "Board IDs are immutable and cannot be changed when renaming a board.".into(),
            );
        }

        if let Some(slot) = self.boards.get_mut(board_id) {
            slot.name = name.clone();
            slot.renamed_title = Some(name);
        }
        self.structure_dirty = true;
        self.generation = self.generation.saturating_add(1);
        Ok(board_id.to_owned())
    }

    /// Compute the impact of removing `board_id` using the typed
    /// [`AssemblySpec`] schema (listing affected assemblies, mates,
    /// interconnects, and whether the board has unsaved edits). Fails closed
    /// when a listed assembly cannot be read or parsed.
    pub(crate) fn removal_impact(
        &self,
        board_id: &str,
        active_engine: &Engine,
    ) -> Result<BoardRemovalImpact, String> {
        let Some(slot) = self.boards.get(board_id) else {
            return Err(format!("Board '{board_id}' does not exist."));
        };
        let live = (board_id == self.active_board).then_some(active_engine);
        let mut impact = BoardRemovalImpact {
            board_id: board_id.to_owned(),
            board_name: slot.name.clone(),
            affected_assemblies: Vec::new(),
            affected_mates: Vec::new(),
            affected_interconnects: Vec::new(),
            has_unsaved_edits: slot.is_dirty(live),
        };

        for asm in &self.assemblies {
            let Some(entry) = self.extra_entries.get(&asm.path) else {
                return Err(format!(
                    "Cannot verify removal impact: assembly '{}' ({}) is missing from the container.",
                    asm.name, asm.path
                ));
            };
            let spec: AssemblySpec = serde_json::from_slice(entry.as_slice()).map_err(|e| {
                format!(
                    "Cannot verify removal impact: assembly '{}' ({}) has invalid schema: {e}",
                    asm.name, asm.path
                )
            })?;
            spec.validate().map_err(|e| {
                format!(
                    "Cannot verify removal impact: assembly '{}' ({}) failed validation: {e}",
                    asm.name, asm.path
                )
            })?;

            let matching_occurrences: BTreeSet<&str> = spec
                .boards
                .iter()
                .filter(|b| b.board_id.as_deref() == Some(board_id))
                .map(|b| b.id.as_str())
                .collect();
            if matching_occurrences.is_empty() {
                continue;
            }

            impact.affected_assemblies.push(asm.name.clone());

            for mate in &spec.mates {
                let touches_a = mate
                    .port_a
                    .board_id()
                    .is_some_and(|b| matching_occurrences.contains(b));
                let touches_b = mate
                    .port_b
                    .board_id()
                    .is_some_and(|b| matching_occurrences.contains(b));
                if touches_a || touches_b {
                    impact.affected_mates.push(format!(
                        "{}: {} ({} ↔ {})",
                        asm.name,
                        mate.id,
                        mate.port_a.display_label(),
                        mate.port_b.display_label(),
                    ));
                }
            }

            for conn in &spec.connections {
                let touches = matching_occurrences
                    .iter()
                    .any(|occ| conn.references_board(occ));
                if touches {
                    impact
                        .affected_interconnects
                        .push(format!("{}: {}", asm.name, conn.id()));
                }
            }
        }
        Ok(impact)
    }

    /// Remove `board_id` from the workspace, switching to an adjacent board if
    /// `board_id` was active. Refuses removing the last remaining board.
    pub(crate) fn remove_board(
        &mut self,
        board_id: &str,
        active_engine: &mut Engine,
        outgoing_view: BoardViewState,
    ) -> Result<Option<BoardViewState>, String> {
        if self.order.len() <= 1 {
            return Err("Cannot remove the only board in the project.".into());
        }
        let Some(pos) = self.order.iter().position(|id| id == board_id) else {
            return Err(format!("Board '{board_id}' does not exist."));
        };

        let switched_view = if board_id == self.active_board {
            let next_id = if pos > 0 {
                self.order[pos - 1].clone()
            } else {
                self.order[1].clone()
            };
            Some(self.switch_to(&next_id, active_engine, outgoing_view)?)
        } else {
            None
        };

        self.order.retain(|id| id != board_id);
        self.boards.remove(board_id);
        self.structure_dirty = true;
        self.generation = self.generation.saturating_add(1);
        Ok(switched_view)
    }

    /// Build the complete [`MultiBoardFile`] snapshot for atomic ZIP, folder, or
    /// crash-recovery writes.
    pub(crate) fn to_multi_board_file(&self, active_engine: &Engine) -> MultiBoardFile {
        let active_project = active_engine.project();
        let shared_library = active_project.library.clone();
        let shared_drafts = active_engine.drafts().clone();
        let project_name = active_project.name.clone();
        let project_id = active_project.production.project_id.clone();
        let material_table = active_project.material_table;
        let next_definition_id = self.max_definition_id(active_engine);

        let mut board_entries = Vec::with_capacity(self.order.len());
        let mut boards = BTreeMap::new();

        for id in &self.order {
            let Some(slot) = self.boards.get(id) else {
                continue;
            };
            let mut file = if id == &self.active_board {
                active_engine.to_file()
            } else if let Some(engine) = slot.engine.as_ref() {
                engine.to_file()
            } else {
                continue;
            };
            file.project.name = project_name.clone();
            file.project.production.project_id = project_id.clone();
            if file.project.production.board_id.is_none() && is_guid(&slot.id) {
                file.project.production.board_id = Some(slot.id.clone());
            }
            if let Some(title) = &slot.renamed_title {
                file.project.properties.title = title.clone();
            }
            file.project.material_table = material_table;
            file.project.library = shared_library.clone();
            file.project.next_definition_id =
                file.project.next_definition_id.max(next_definition_id);
            file.project.container = Default::default();
            file.drafts = shared_drafts.clone();

            board_entries.push(BoardManifestEntry {
                id: slot.id.clone(),
                name: slot.name.clone(),
                path: slot.path.clone(),
            });
            boards.insert(slot.id.clone(), file);
        }

        MultiBoardFile {
            version: FILE_VERSION,
            kind: self.kind,
            name: project_name,
            project_id,
            min_reader_version: self.min_reader_version,
            required_features: self.required_features.clone(),
            material_table,
            next_definition_id,
            library: shared_library,
            drafts: shared_drafts,
            board_entries,
            boards,
            assemblies: self.assemblies.clone(),
            mechanical: self.mechanical.clone(),
            extensions: self.extensions.clone(),
            extra_entries: self.extra_entries.clone(),
        }
    }

    /// Build the ordered board rows for the Browser and quick switcher.
    pub(crate) fn board_rows(&self, active_engine: &Engine) -> Vec<BoardRowInfo> {
        let mut rows = Vec::with_capacity(self.order.len());
        for id in &self.order {
            let Some(slot) = self.boards.get(id) else {
                continue;
            };
            let active = id == &self.active_board;
            let project = if active {
                active_engine.project()
            } else if let Some(engine) = slot.engine.as_ref() {
                engine.project()
            } else {
                continue;
            };
            let [w, h] = project.board_size_mm();
            let layers = project.stackup.layers().len();
            let size_label = format!(
                "{} × {} mm · {layers}L",
                kit::number_text(w),
                kit::number_text(h)
            );
            let dirty = slot.is_dirty(active.then_some(active_engine));
            rows.push(BoardRowInfo {
                id: slot.id.clone(),
                name: slot.name.clone(),
                active,
                dirty,
                size_label,
            });
        }
        rows
    }

    pub(crate) fn browser_summary<'a>(&'a self, rows: &'a [BoardRowInfo]) -> WorkspaceSummary<'a> {
        WorkspaceSummary {
            boards: rows,
            assemblies: &self.assemblies,
            mechanical: &self.mechanical,
        }
    }

    pub(crate) fn open_quick_switcher(&mut self) {
        self.dialog = Some(BoardDialog::QuickSwitcher {
            filter: String::new(),
        });
    }

    pub(crate) fn open_add_dialog(&mut self) {
        let n = self.order.len() + 1;
        let name = format!("Board {n}");
        let board_id = self.allocate_board_uuid(&name);
        self.dialog = Some(BoardDialog::Add {
            name,
            board_id,
            error: None,
        });
    }

    pub(crate) fn open_rename_dialog(&mut self, board_id: &str) {
        if let Some(slot) = self.boards.get(board_id) {
            self.dialog = Some(BoardDialog::Rename {
                board_id: slot.id.clone(),
                name: slot.name.clone(),
                error: None,
            });
        }
    }

    pub(crate) fn open_duplicate_dialog(&mut self, source_id: &str) {
        if let Some(slot) = self.boards.get(source_id) {
            let name = format!("{} Copy", slot.name);
            let board_id = self.allocate_board_uuid(&name);
            self.dialog = Some(BoardDialog::Duplicate {
                source_id: slot.id.clone(),
                name,
                board_id,
                error: None,
            });
        }
    }

    pub(crate) fn open_remove_dialog(
        &mut self,
        board_id: &str,
        active_engine: &Engine,
    ) -> Result<(), String> {
        if self.order.len() <= 1 {
            return Err("Cannot remove the only board in the project.".into());
        }
        let impact = self.removal_impact(board_id, active_engine)?;
        self.dialog = Some(BoardDialog::RemoveConfirm { impact });
        Ok(())
    }

    /// Render the active board dialog or quick switcher (`Cmd/Ctrl+Shift+B`)
    /// using `ui_kit::Window` and `kit::*` controls.
    pub(crate) fn show_dialog(
        &mut self,
        ctx: &egui::Context,
        active_engine: &Engine,
    ) -> Option<DialogAction> {
        let mut dialog = self.dialog.take()?;
        let mut keep_open = true;
        let mut action: Option<DialogAction> = None;

        match &mut dialog {
            BoardDialog::QuickSwitcher { filter } => {
                let rows = self.board_rows(active_engine);
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-board-switcher"),
                    "list",
                    "Switch board",
                )
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        let _ = kit::filter_field(
                            ui,
                            egui::Id::unique("workspace-board-switcher-filter"),
                            filter,
                            "Filter boards by name or slug…",
                            false,
                            64,
                        );
                        ui.add_space(Tokens::get().space_8);
                        let needle = filter.trim().to_ascii_lowercase();
                        let mut shown = 0usize;
                        for row in &rows {
                            if !needle.is_empty()
                                && !row.name.to_ascii_lowercase().contains(&needle)
                                && !row.id.to_ascii_lowercase().contains(&needle)
                            {
                                continue;
                            }
                            shown += 1;
                            let secondary = if row.dirty {
                                format!("{} · {} · unsaved", row.id, row.size_label)
                            } else {
                                format!("{} · {}", row.id, row.size_label)
                            };
                            let resp = kit::tree_row(
                                ui,
                                egui::Id::unique(("board-switch-row", &row.id)),
                                &kit::Row {
                                    depth: 0,
                                    icon: "plane",
                                    label: &row.name,
                                    secondary: &secondary,
                                    selected: row.active,
                                    ..Default::default()
                                },
                            );
                            if resp.clicked {
                                action = Some(DialogAction::Switch(row.id.clone()));
                                keep_open = false;
                            }
                        }
                        if shown == 0 {
                            kit::note(ui, "No boards match this filter.");
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.horizontal(|ui| {
                            if ui_kit::button(ui, "Add board…", Button::Normal).clicked() {
                                action = Some(DialogAction::OpenAdd);
                                keep_open = false;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                                        keep_open = false;
                                    }
                                },
                            );
                        });
                    });
                });
                if closed {
                    keep_open = false;
                }
            }
            BoardDialog::Add {
                name,
                board_id,
                error,
            } => {
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-add-board"),
                    "add",
                    "Add board",
                )
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        let _ = kit::text_row(ui, "Board name", name);
                        kit::note(ui, &format!("Permanent board ID: {board_id}"));
                        if let Some(err) = error.as_deref() {
                            kit::refusal(ui, err);
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::button(ui, "Add board", Button::Primary).clicked() {
                                action = Some(DialogAction::Add {
                                    name: name.clone(),
                                    slug: board_id.clone(),
                                });
                            }
                            if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                keep_open = false;
                            }
                        });
                    });
                });
                if closed {
                    keep_open = false;
                }
            }
            BoardDialog::Rename {
                board_id,
                name,
                error,
            } => {
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-rename-board"),
                    "edit",
                    "Rename board",
                )
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        let _ = kit::text_row(ui, "Board name", name);
                        kit::note(ui, &format!("Permanent board ID: {board_id}"));
                        if let Some(err) = error.as_deref() {
                            kit::refusal(ui, err);
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::button(ui, "Rename", Button::Primary).clicked() {
                                action = Some(DialogAction::Rename {
                                    board_id: board_id.clone(),
                                    name: name.clone(),
                                    slug: String::new(),
                                });
                            }
                            if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                keep_open = false;
                            }
                        });
                    });
                });
                if closed {
                    keep_open = false;
                }
            }
            BoardDialog::Duplicate {
                source_id,
                name,
                board_id,
                error,
            } => {
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-duplicate-board"),
                    "copy",
                    "Duplicate board",
                )
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        let _ = kit::text_row(ui, "New name", name);
                        kit::note(ui, &format!("Permanent board ID: {board_id}"));
                        if let Some(err) = error.as_deref() {
                            kit::refusal(ui, err);
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::button(ui, "Duplicate", Button::Primary).clicked() {
                                action = Some(DialogAction::Duplicate {
                                    source_id: source_id.clone(),
                                    name: name.clone(),
                                    slug: board_id.clone(),
                                });
                            }
                            if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                keep_open = false;
                            }
                        });
                    });
                });
                if closed {
                    keep_open = false;
                }
            }
            BoardDialog::RemoveConfirm { impact } => {
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-remove-board"),
                    "delete",
                    "Remove board?",
                )
                .required()
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        kit::note(
                            ui,
                            &format!(
                                "Remove “{}” ({}) from this project?",
                                impact.board_name, impact.board_id
                            ),
                        );
                        if impact.has_unsaved_edits {
                            kit::warning_row(
                                ui,
                                "This board has unsaved changes that will be lost on save.",
                            );
                        }
                        if !impact.affected_assemblies.is_empty() {
                            kit::warning_row(
                                ui,
                                &format!(
                                    "Affected assemblies: {}",
                                    impact.affected_assemblies.join(", ")
                                ),
                            );
                        }
                        if !impact.affected_mates.is_empty() {
                            kit::warning_row(
                                ui,
                                &format!("Affected mates: {}", impact.affected_mates.join(", ")),
                            );
                        }
                        if !impact.affected_interconnects.is_empty() {
                            kit::warning_row(
                                ui,
                                &format!(
                                    "Affected interconnects: {}",
                                    impact.affected_interconnects.join(", ")
                                ),
                            );
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::button(ui, "Remove board", Button::DangerOutlined).clicked()
                            {
                                action = Some(DialogAction::ConfirmRemove(impact.board_id.clone()));
                                keep_open = false;
                            }
                            if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                                keep_open = false;
                            }
                        });
                    });
                });
                if closed {
                    keep_open = false;
                }
            }
        }

        if keep_open && action.is_none() {
            self.dialog = Some(dialog);
        } else if keep_open
            && matches!(
                dialog,
                BoardDialog::Add { .. }
                    | BoardDialog::Rename { .. }
                    | BoardDialog::Duplicate { .. }
            )
        {
            // Keep form dialog open until caller validates and closes it (or sets error).
            self.dialog = Some(dialog);
        }
        action
    }

    pub(crate) fn set_dialog_error(&mut self, msg: String) {
        if let Some(
            BoardDialog::Add { error, .. }
            | BoardDialog::Rename { error, .. }
            | BoardDialog::Duplicate { error, .. },
        ) = &mut self.dialog
        {
            *error = Some(msg);
        }
    }

    pub(crate) fn close_dialog(&mut self) {
        self.dialog = None;
    }

    fn max_definition_id(&self, active_engine: &Engine) -> Id {
        let mut max_def = active_engine.project().next_definition_id;
        for slot in self.boards.values() {
            if let Some(engine) = slot.engine.as_ref() {
                max_def = max_def.max(engine.project().next_definition_id);
            }
        }
        max_def
    }

    fn allocate_board_uuid(&self, name: &str) -> String {
        let mut attempt = 0u64;
        loop {
            let nonce = sparksmith_io::interface::random_hex().unwrap_or_default();
            let salt = format!("{nonce}\0{attempt}\0{}", self.boards.len());
            let candidate = board_id_for(&salt, name.as_bytes());
            if !self.boards.contains_key(&candidate) {
                return candidate;
            }
            attempt = attempt.saturating_add(1);
        }
    }

    fn resolve_new_board_id(&self, name: &str, raw_slug: Option<&str>) -> Result<String, String> {
        let id = match raw_slug.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => {
                validate_board_slug(explicit).map_err(|e| e.to_string())?;
                if self.boards.contains_key(explicit) {
                    return Err(format!("A board with ID '{explicit}' already exists."));
                }
                explicit.to_owned()
            }
            None => self.allocate_board_uuid(name),
        };
        validate_board_slug(&id).map_err(|e| e.to_string())?;
        Ok(id)
    }

    fn fabrication_guid_for_new_board(
        &self,
        board_id: &str,
        name: &str,
        active_engine: &Engine,
    ) -> String {
        let mut existing: BTreeSet<&str> = BTreeSet::new();
        if let Some(g) = active_engine.project().production.board_id.as_deref() {
            existing.insert(g);
        }
        for slot in self.boards.values() {
            if let Some(eng) = slot.engine.as_ref()
                && let Some(g) = eng.project().production.board_id.as_deref()
            {
                existing.insert(g);
            }
        }
        if is_guid(board_id) && !existing.contains(board_id) {
            return board_id.to_owned();
        }
        let mut attempt = 0u64;
        loop {
            let nonce = sparksmith_io::interface::random_hex().unwrap_or_default();
            let salt = format!("{nonce}\0{board_id}\0{attempt}");
            let candidate = board_id_for(&salt, name.as_bytes());
            if !existing.contains(candidate.as_str()) {
                return candidate;
            }
            attempt = attempt.saturating_add(1);
        }
    }
}

/// Maximum characters allowed for a human-readable board display name (matches Hub title limit).
const MAX_BOARD_DISPLAY_NAME_CHARS: usize = 200;

fn validate_board_display_name(raw_name: &str) -> Result<String, String> {
    let name = raw_name.trim();
    if name.is_empty() {
        return Err("Board name cannot be empty.".into());
    }
    if name.chars().count() > MAX_BOARD_DISPLAY_NAME_CHARS {
        return Err(format!(
            "Board name must be at most {MAX_BOARD_DISPLAY_NAME_CHARS} characters."
        ));
    }
    if name.chars().any(char::is_control) {
        return Err("Board name cannot contain control characters.".into());
    }
    Ok(name.to_owned())
}

fn build_blank_sibling_engine(
    active_engine: &Engine,
    board_name: &str,
    board_guid: String,
) -> Result<Engine, String> {
    let src = active_engine.project();
    let new_board = NewBoard {
        size: [60.0, 40.0],
        stackup: src.stackup.clone(),
    };
    let mut engine = Engine::new(&new_board);
    if let Some(ctx) = active_engine.context() {
        engine.set_context(Arc::clone(ctx));
    }
    let mut file = engine.to_file();
    file.project.name = src.name.clone();
    file.project.production.project_id = src.production.project_id.clone();
    file.project.production.board_id = Some(board_guid);
    file.project.properties.title = board_name.to_owned();
    file.project.material_table = src.material_table;
    file.project.library = src.library.clone();
    file.project.next_definition_id = src.next_definition_id;
    file.project.rules.profile = src.rules.profile.clone();
    file.project.stackup = src.stackup.clone();
    file.drafts = active_engine.drafts().clone();

    let dk = &src.stackup.dk_estimates.0;
    let mut built = Engine::from_file_with(file, dk)
        .map_err(|e| format!("Could not initialize board '{board_name}': {e}"))?;
    if let Some(ctx) = active_engine.context() {
        built.set_context(Arc::clone(ctx));
    }
    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::format::PreservedEntry;
    use sparksmith_core::layout::outline::BoardCommand;
    use sparksmith_core::library::{ComponentDefinition, Definition, DefinitionMeta};
    use sparksmith_core::{Area, LibraryCommand, Operation};

    type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn switch_preserves_dirty_edits_per_board_undo_and_view_state() -> Fallible {
        let mut engine = Engine::demo()?;
        let mut ws = ProjectWorkspace::single_from_engine(&engine);
        assert_eq!(ws.active_board_id(), "main");
        assert!(!ws.is_any_dirty(&engine));

        // Edit board `main` (1 undo step) and record selection/view state.
        let r0 = engine.revision();
        engine.apply(
            r0,
            Operation::Board(BoardCommand::SetRectangle { size: [80.0, 50.0] }),
        )?;
        ws.observe_active(&engine);
        assert!(ws.is_any_dirty(&engine));
        assert_eq!(engine.undo_len(), 1);

        let main_view = BoardViewState {
            workspace: Workspace::Pcb,
            pcb_instance: Some(42),
            pcb_3d: true,
            ..Default::default()
        };

        // Add sibling board `sensor` and switch to it.
        let (sensor_slug, sensor_view) =
            ws.add_board("Sensor", Some("sensor"), &mut engine, main_view.clone())?;
        assert_eq!(sensor_slug, "sensor");
        assert_eq!(ws.active_board_id(), "sensor");
        assert_eq!(ws.board_count(), 2);
        assert_eq!(sensor_view, BoardViewState::default());
        assert_eq!(engine.undo_len(), 0);

        // Make 2 edits on `sensor`.
        let sr0 = engine.revision();
        engine.apply(
            sr0,
            Operation::Board(BoardCommand::SetRectangle { size: [32.0, 24.0] }),
        )?;
        let sr1 = engine.revision();
        engine.apply(
            sr1,
            Operation::Board(BoardCommand::SetRectangle { size: [36.0, 28.0] }),
        )?;
        ws.observe_active(&engine);
        assert_eq!(engine.undo_len(), 2);

        let sensor_saved_view = BoardViewState {
            workspace: Workspace::Schematic,
            schematic_instance: Some(7),
            ..Default::default()
        };

        // Switch back to `main` -> preserves `main`'s 80x50mm edit, undo_len=1, and view!
        let restored_main = ws.switch_to("main", &mut engine, sensor_saved_view.clone())?;
        assert_eq!(restored_main, main_view);
        assert_eq!(engine.project().board_size_mm(), [80.0, 50.0]);
        assert_eq!(engine.undo_len(), 1);

        // Undo on `main` only affects `main`, NOT `sensor`!
        engine.undo()?;
        assert_eq!(engine.undo_len(), 0);

        // Switch back to `sensor` -> still has 36x28mm, undo_len=2, and view!
        let restored_sensor = ws.switch_to("sensor", &mut engine, main_view)?;
        assert_eq!(restored_sensor, sensor_saved_view);
        assert_eq!(engine.project().board_size_mm(), [36.0, 28.0]);
        assert_eq!(engine.undo_len(), 2);
        Ok(())
    }

    #[test]
    fn component_library_mutation_propagates_without_wiping_sibling_undo_stack() -> Fallible {
        let mut engine = Engine::demo()?;
        let mut ws = ProjectWorkspace::single_from_engine(&engine);

        // Edit `main` so it has 1 undo step.
        let r0 = engine.revision();
        engine.apply(
            r0,
            Operation::Board(BoardCommand::SetRectangle { size: [72.0, 42.0] }),
        )?;
        assert_eq!(engine.undo_len(), 1);

        // Add `sensor` and mutate shared library (`Area::Component`) on `sensor`.
        let (_, _) = ws.add_board(
            "Sensor",
            Some("sensor"),
            &mut engine,
            BoardViewState::default(),
        )?;
        let draft_count_before = engine.drafts().items.len();
        let sr = engine.revision();
        let op = Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: "Shared Sensor IC".into(),
                ..Default::default()
            },
            definition: Definition::Component(ComponentDefinition::default()),
        });
        assert_eq!(op.area(), Area::Component);
        engine.apply(sr, op)?;
        assert_eq!(engine.drafts().items.len(), draft_count_before + 1);
        ws.propagate_shared_library(&engine);

        // Switch back to `main`: sees the new shared draft AND still has its undo stack!
        let _ = ws.switch_to("main", &mut engine, BoardViewState::default())?;
        assert_eq!(engine.drafts().items.len(), draft_count_before + 1);
        assert_eq!(engine.undo_len(), 1);
        assert!(engine.can_undo());
        // Undoing `main`'s board resize keeps the shared library draft intact!
        engine.undo()?;
        assert_eq!(engine.drafts().items.len(), draft_count_before + 1);

        // D3: Switching back to `sensor` after an unchanged-library visit to `main`
        // preserves `sensor`'s Area::Component undo/redo stack!
        let _ = ws.switch_to("sensor", &mut engine, BoardViewState::default())?;
        assert_eq!(engine.drafts().items.len(), draft_count_before + 1);
        engine.undo()?;
        assert_eq!(
            engine.drafts().items.len(),
            draft_count_before,
            "undo on originator board must remove the draft after A -> B -> A switch"
        );
        ws.propagate_shared_library(&engine);
        engine.redo()?;
        assert_eq!(
            engine.drafts().items.len(),
            draft_count_before + 1,
            "redo on originator board must restore the draft"
        );
        ws.propagate_shared_library(&engine);

        // D3: A newer sibling library edit on `main` must propagate to `sensor`
        // and must NOT be silently clobbered if `sensor` subsequently undoes.
        let _ = ws.switch_to("main", &mut engine, BoardViewState::default())?;
        let mr = engine.revision();
        engine.apply(
            mr,
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "Main Newer IC".into(),
                    ..Default::default()
                },
                definition: Definition::Component(ComponentDefinition::default()),
            }),
        )?;
        assert_eq!(engine.drafts().items.len(), draft_count_before + 2);
        ws.propagate_shared_library(&engine);

        let _ = ws.switch_to("sensor", &mut engine, BoardViewState::default())?;
        assert_eq!(engine.drafts().items.len(), draft_count_before + 2);
        engine.undo()?;
        assert!(
            engine
                .drafts()
                .items
                .iter()
                .any(|d| d.meta.name == "Main Newer IC"),
            "undo on sensor must not silently clobber newer sibling library edit on main"
        );
        Ok(())
    }

    fn sample_typed_assembly(
        controller_id: &str,
        sensor_id: &str,
    ) -> Fallible<sparksmith_assembly::model::AssemblySpec> {
        use sparksmith_assembly::model::{
            ASSEMBLY_FORMAT, ASSEMBLY_FORMAT_VERSION, AssemblyConnection, AssemblyMate,
            AssemblySpec, BoardEntry, BoardSubstrate, MateKind, PinMapMode, PortRef, TransformSpec,
        };
        use sparksmith_core::units::{Angle, Nm};
        let nm = |v: i64| Nm::new(v);
        Ok(AssemblySpec {
            format: ASSEMBLY_FORMAT.into(),
            version: ASSEMBLY_FORMAT_VERSION,
            name: "Main System".into(),
            description: None,
            boards: vec![
                BoardEntry {
                    id: "b_ctrl".into(),
                    title: Some("Controller".into()),
                    prefix: Some("C1".into()),
                    board_id: Some(controller_id.into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "b_sensor_1".into(),
                    title: Some("Sensor 1".into()),
                    prefix: Some("S1".into()),
                    board_id: Some(sensor_id.into()),
                    project_path: None,
                    grounded: false,
                    initial_pose: TransformSpec::IDENTITY,
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
                BoardEntry {
                    id: "b_sensor_2".into(),
                    title: Some("Sensor 2".into()),
                    prefix: Some("S2".into()),
                    board_id: Some(sensor_id.into()),
                    project_path: None,
                    grounded: true,
                    initial_pose: TransformSpec::new(
                        [nm(50_000_000)?, Nm::ZERO, Nm::ZERO],
                        [Angle::ZERO; 3],
                    ),
                    thickness_override_nm: None,
                    substrate: BoardSubstrate::Rigid,
                    bend_angle_overrides_mdeg: BTreeMap::new(),
                },
            ],
            linked_mechanicals: Vec::new(),
            mates: vec![AssemblyMate {
                id: "mate_1".into(),
                port_a: PortRef::component("b_ctrl", "J1", "mating"),
                port_b: PortRef::component("b_sensor_1", "J1", "mating"),
                kind: MateKind::Rigid,
                clocking_mdeg: Angle::ZERO,
                offset_nm: nm(10_000_000)?,
                suppressed: false,
            }],
            connections: vec![AssemblyConnection::DirectMate {
                id: "b2b_spi".into(),
                port_a: PortRef::component("b_ctrl", "J1", "mating"),
                port_b: PortRef::component("b_sensor_1", "J1", "mating"),
                pin_map: PinMapMode::OneToOne,
                isolated: false,
            }],
            net_bridges: Vec::new(),
            min_clearance_nm: None,
            panel_defaults: None,
        })
    }

    #[test]
    fn add_rename_duplicate_remove_impact_preview_and_save_reopen_roundtrip() -> Fallible {
        let mut engine = Engine::demo()?;
        let mut ws = ProjectWorkspace::single_from_engine(&engine);

        // Invalid board slugs (underscores, double-hyphen, trailing hyphen) are refused!
        assert!(
            ws.add_board(
                "Bad",
                Some("sensor_aux"),
                &mut engine,
                BoardViewState::default()
            )
            .is_err()
        );
        assert!(
            ws.add_board("Bad", Some("a--b"), &mut engine, BoardViewState::default())
                .is_err()
        );
        assert!(
            ws.add_board("Bad", Some("a-"), &mut engine, BoardViewState::default())
                .is_err()
        );

        // Add `sensor` and duplicate it -> both get immutable UUIDs when slug omitted,
        // or explicit valid slug with fresh distinct fabrication GUIDs.
        let (sensor_id, _) =
            ws.add_board("Sensor", None, &mut engine, BoardViewState::default())?;
        assert!(is_guid(&sensor_id), "new board must allocate RFC 4122 UUID");
        assert!(validate_board_slug(&sensor_id).is_ok());

        let (dup_id, _) = ws.duplicate_board(
            &sensor_id,
            "Sensor Aux",
            None,
            &mut engine,
            BoardViewState::default(),
        )?;
        assert!(
            is_guid(&dup_id),
            "duplicated board must allocate RFC 4122 UUID"
        );
        assert_ne!(dup_id, sensor_id);

        // Attach a typed AssemblySpec referencing `sensor_id` with TWO placements + mate + interconnect.
        let asm_spec = sample_typed_assembly("main", &sensor_id)?;
        ws.assemblies.push(AssemblyManifestEntry {
            id: "sys".into(),
            name: "Main System".into(),
            path: "assemblies/system.json".into(),
        });
        ws.extra_entries.insert(
            "assemblies/system.json".into(),
            PreservedEntry::Text(Arc::from(serde_json::to_vec(&asm_spec)?.as_slice())),
        );

        // Attempting to mutate board_id via rename is REFUSED!
        assert!(
            ws.rename_board(&dup_id, "Power Board", Some("power"))
                .is_err()
        );

        // Renaming edits ONLY display name (unrestricted UTF-8), keeping permanent immutable ID.
        let kept_id = ws.rename_board(&dup_id, "Power Board / Rev B", None)?;
        assert_eq!(kept_id, dup_id);
        assert_eq!(ws.active_board_id(), dup_id);

        // Typed impact preview for removing `sensor_id` reports assembly, mate, and interconnect!
        let impact = ws.removal_impact(&sensor_id, &engine)?;
        assert_eq!(impact.affected_assemblies, vec!["Main System"]);
        assert_eq!(
            impact.affected_mates,
            vec!["Main System: mate_1 (b_ctrl:J1:mating ↔ b_sensor_1:J1:mating)"]
        );
        assert_eq!(impact.affected_interconnects, vec!["Main System: b2b_spi"]);

        // Save multi-board container to disk and reopen cleanly.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("workspace-roundtrip.sparksmith");
        let multi = ws.to_multi_board_file(&engine);
        sparksmith_io::write_multi_board_project(&path, &multi)?;
        ws.mark_all_saved(&engine);
        assert!(!ws.is_any_dirty(&engine));

        let (reopened, _) = sparksmith_io::open_multi_board_project(&path)?;
        assert_eq!(
            reopened.board_ids(),
            vec!["main", sensor_id.as_str(), dup_id.as_str()]
        );
        assert_eq!(reopened.assemblies.len(), 1);
        assert_eq!(
            reopened
                .board(&dup_id)
                .ok_or("dup board")?
                .project
                .properties
                .title,
            "Power Board / Rev B"
        );

        // Remove `sensor_id` and verify remaining boards save & reopen without resurrecting it.
        let _ = ws.remove_board(&sensor_id, &mut engine, BoardViewState::default())?;
        assert_eq!(ws.order, vec!["main", dup_id.as_str()]);
        let multi_after = ws.to_multi_board_file(&engine);
        sparksmith_io::write_multi_board_project(&path, &multi_after)?;
        let (reopened_after, _) = sparksmith_io::open_multi_board_project(&path)?;
        assert_eq!(reopened_after.board_ids(), vec!["main", dup_id.as_str()]);

        // Removing the last remaining board is refused.
        let _ = ws.remove_board(&dup_id, &mut engine, BoardViewState::default())?;
        assert!(
            ws.remove_board("main", &mut engine, BoardViewState::default())
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn board_identity_acceptance_invariant_distinct_uuids_utf8_duplicates_and_typed_impact()
    -> Fallible {
        let mut engine = Engine::demo()?;
        let mut ws = ProjectWorkspace::single_from_engine(&engine);

        // Rename lone main board to an arbitrary display name; serialization must NOT overwrite it with project.name.
        ws.rename_board("main", "Controller Rev A", None)?;
        let single_snap = ws.to_multi_board_file(&engine);
        assert_eq!(single_snap.board_entries[0].name, "Controller Rev A");

        // Create sensor board and duplicate it -> distinct immutable UUIDs & distinct fabrication GUIDs!
        let (sensor_id, _) =
            ws.add_board("Sensor", None, &mut engine, BoardViewState::default())?;
        let sensor_guid = engine
            .project()
            .production
            .board_id
            .clone()
            .ok_or("sensor board must carry explicit production.board_id")?;
        assert_eq!(sensor_guid, sensor_id);

        let (sensor_dup_id, _) = ws.duplicate_board(
            &sensor_id,
            "Sensor Copy",
            None,
            &mut engine,
            BoardViewState::default(),
        )?;
        let dup_guid = engine
            .project()
            .production
            .board_id
            .clone()
            .ok_or("duplicated board must carry explicit production.board_id")?;
        assert_eq!(dup_guid, sensor_dup_id);
        assert_ne!(sensor_id, sensor_dup_id);
        assert_ne!(sensor_guid, dup_guid);

        // Rename BOTH sensor and controller to the EXACT same UTF-8 display name "Sensor A / 温度".
        assert_eq!(
            ws.rename_board(&sensor_id, "Sensor A / 温度", None)?,
            sensor_id
        );
        assert_eq!(ws.rename_board("main", "Sensor A / 温度", None)?, "main");

        let multi = ws.to_multi_board_file(&engine);
        let ctrl_entry = multi
            .board_entries
            .iter()
            .find(|e| e.id == "main")
            .ok_or("main entry")?;
        let sens_entry = multi
            .board_entries
            .iter()
            .find(|e| e.id == sensor_id)
            .ok_or("sensor entry")?;
        assert_eq!(ctrl_entry.name, "Sensor A / 温度");
        assert_eq!(sens_entry.name, "Sensor A / 温度");
        assert_ne!(ctrl_entry.id, sens_entry.id);
        assert_ne!(ctrl_entry.path, sens_entry.path);
        assert_eq!(
            multi.board(&sensor_id).ok_or("s")?.project.properties.title,
            "Sensor A / 温度"
        );
        assert_eq!(
            multi.board("main").ok_or("m")?.project.properties.title,
            "Sensor A / 温度"
        );

        // Malformed assembly JSON fails closed in removal_impact instead of silently ignoring!
        ws.assemblies.push(AssemblyManifestEntry {
            id: "broken".into(),
            name: "Broken Assembly".into(),
            path: "assemblies/broken.json".into(),
        });
        ws.extra_entries.insert(
            "assemblies/broken.json".into(),
            PreservedEntry::Text(Arc::from(b"{not valid assembly json".as_slice())),
        );
        assert!(
            ws.removal_impact(&sensor_id, &engine).is_err(),
            "malformed assembly JSON must fail closed in removal_impact"
        );
        Ok(())
    }

    /// ASM-1: Hydrating `ProjectWorkspace` from a hosted multi-board open
    /// preserves every sibling board and embedded assembly so a subsequent
    /// edit and desktop Save never drops siblings.
    #[test]
    fn hosted_multiboard_open_hydrates_all_siblings_and_preserves_them_on_save() -> Fallible {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("system.sparksmith");

        // Build and save a 2-board project with an embedded assembly.
        let mut build_engine = Engine::demo()?;
        let mut build_ws = ProjectWorkspace::single_from_engine(&build_engine);
        let (sensor_id, _) = build_ws.add_board(
            "Sensor Board",
            None,
            &mut build_engine,
            BoardViewState::default(),
        )?;
        build_ws.assemblies.push(AssemblyManifestEntry {
            id: "system".into(),
            name: "Main + Sensor".into(),
            path: "assemblies/system.json".into(),
        });
        let asm_bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "format": "sparksmith/assembly",
            "version": 1,
            "name": "Main + Sensor",
            "boards": [
                { "id": "main", "board_id": "main", "grounded": true },
                { "id": sensor_id, "board_id": sensor_id, "grounded": true }
            ]
        }))?;
        build_ws.extra_entries.insert(
            "assemblies/system.json".into(),
            PreservedEntry::Text(Arc::from(asm_bytes)),
        );
        let original_multi = build_ws.to_multi_board_file(&build_engine);
        sparksmith_io::write_multi_board_project(&path, &original_multi)?;

        // Simulate hosted `Request::Open` returning the active Engine + decoded MultiBoardFile.
        let (active_file, _) = sparksmith_io::open_project(&path)?;
        let (decoded_multi, _) = sparksmith_io::open_multi_board_project(&path)?;
        let mut active_engine = Engine::from_file(active_file)?;
        let opened_rev = active_engine.revision();
        let dk_estimates = active_engine.project().stackup.dk_estimates.0.clone();

        let ws = ProjectWorkspace::from_multi_board_for_active_engine(
            decoded_multi,
            &active_engine,
            opened_rev,
            active_engine.context().cloned(),
            &dk_estimates,
        )?;
        assert_eq!(ws.board_count(), 2);
        assert!(ws.needs_multi_board_io(&active_engine));
        assert!(!ws.is_any_dirty(&active_engine));
        assert_eq!(ws.assemblies.len(), 1);
        assert!(ws.extra_entries.contains_key("assemblies/system.json"));

        // Edit active board and save through the workspace snapshot path.
        active_engine.apply(
            active_engine.revision(),
            sparksmith_core::Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::RenameProject {
                    name: "Edited System".into(),
                },
            ),
        )?;
        assert!(ws.is_any_dirty(&active_engine));
        let saved_multi = ws.to_multi_board_file(&active_engine);
        sparksmith_io::write_multi_board_project(&path, &saved_multi)?;

        // Reopen from disk: BOTH boards and the embedded assembly MUST survive!
        let (reloaded, _) = sparksmith_io::open_multi_board_project(&path)?;
        assert_eq!(reloaded.board_entries.len(), 2);
        assert!(reloaded.boards.contains_key("main"));
        assert!(reloaded.boards.contains_key(&sensor_id));
        assert_eq!(reloaded.name, "Edited System");
        assert_eq!(reloaded.assemblies.len(), 1);
        assert!(
            reloaded
                .extra_entries
                .contains_key("assemblies/system.json")
        );
        Ok(())
    }

    #[test]
    fn compact_shared_library_prunes_unused_and_preserves_sibling_only_definitions() -> Fallible {
        use sparksmith_core::fields::QuantityKind;
        use sparksmith_core::quantity::{UnitOfMeasure, UnitSet};

        let mut engine = Engine::demo()?;
        // Discard any open demo drafts so only placed instances hold roots.
        let draft_ids: Vec<_> = engine.drafts().items.iter().map(|d| d.id).collect();
        for id in draft_ids {
            engine.apply(
                engine.revision(),
                Operation::Library(LibraryCommand::DiscardDraft { id }),
            )?;
        }
        // Publish one truly unused definition used by neither board.
        let unused_qk = match engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "WorkspaceUnusedKind".into(),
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
            sparksmith_core::Outcome::DraftCreated { id } => id,
            other => return Err(format!("expected DraftCreated, got {other:?}").into()),
        };
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![unused_qk],
                close: true,
            }),
        )?;

        let main_components: BTreeSet<_> = engine
            .project()
            .instances
            .iter()
            .map(|inst| inst.component)
            .collect();
        assert!(!main_components.is_empty());

        let mut ws = ProjectWorkspace::single_from_engine(&engine);
        // Add a blank sibling board `sensor` and switch to it so `main` (with all
        // placed components) is parked while active `sensor` has 0 instances!
        let (sensor_id, _) = ws.add_board(
            "Sensor",
            Some("sensor"),
            &mut engine,
            BoardViewState::default(),
        )?;
        assert_eq!(ws.active_board_id(), sensor_id);
        assert!(engine.project().instances.is_empty());

        let report = ws.compact_shared_library(&mut engine)?;
        assert_eq!(report.removed_revisions, 1);

        // Active board (`sensor`) lost only the unused definition and kept every `main`-only component.
        assert!(
            !engine
                .project()
                .library
                .quantity_kinds
                .iter()
                .any(|q| q.id == unused_qk)
        );
        for comp in &main_components {
            assert!(
                engine.project().library.component(*comp).is_some(),
                "component {comp:?} used only by parked sibling 'main' must survive workspace compact"
            );
        }

        // Parked sibling (`main`) also received the compacted library via adopt_shared_library!
        let _ = ws.switch_to("main", &mut engine, BoardViewState::default())?;
        assert!(
            !engine
                .project()
                .library
                .quantity_kinds
                .iter()
                .any(|q| q.id == unused_qk),
            "compacted library must propagate to parked sibling 'main'"
        );
        for comp in &main_components {
            assert!(engine.project().library.component(*comp).is_some());
        }

        // Full multi-board save & reopen validates both boards cleanly.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("compacted-multiboard.sparksmith");
        let multi = ws.to_multi_board_file(&engine);
        sparksmith_io::write_multi_board_project(&path, &multi)?;
        let (reloaded, _) = sparksmith_io::open_multi_board_project(&path)?;
        assert_eq!(reloaded.boards.len(), 2);
        reloaded.validate()?;
        Ok(())
    }
}
