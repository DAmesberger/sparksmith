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
use sparksmith_core::format::{
    AssemblyManifestEntry, BoardManifestEntry, DEFAULT_BOARD_ID, DEFAULT_BOARD_PREFIX,
    FILE_VERSION, MechanicalManifestEntry, MultiBoardFile, PreservedEntry, ProjectKind,
    validate_board_slug,
};
use sparksmith_core::{DefinitionId, Engine, FirstSave, Id, NewBoard, SheetId};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;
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

/// One board slot held inside [`ProjectWorkspace`].
pub(crate) struct BoardSlot {
    pub id: String,
    pub name: String,
    pub path: String,
    /// Parked single-board [`Engine`] holding its own undo/redo history and
    /// document state. `None` only while checked out as `App::engine`.
    pub engine: Option<Engine>,
    /// Engine revision at last open or save for per-board dirty tracking.
    pub saved_revision: Option<u64>,
    /// Last observed revision of this board's engine.
    pub current_revision: u64,
    /// Preserved selection and viewport state while parked.
    pub view: BoardViewState,
}

impl BoardSlot {
    pub(crate) fn is_dirty(&self, live_revision: Option<u64>) -> bool {
        let rev = live_revision.unwrap_or(self.current_revision);
        self.saved_revision != Some(rev)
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
        slug: String,
        slug_edited: bool,
        error: Option<String>,
    },
    Rename {
        board_id: String,
        name: String,
        slug: String,
        slug_edited: bool,
        error: Option<String>,
    },
    Duplicate {
        source_id: String,
        name: String,
        slug: String,
        slug_edited: bool,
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
        let rev = engine.revision();
        let mut boards = BTreeMap::new();
        boards.insert(
            active_id.clone(),
            BoardSlot {
                id: active_id.clone(),
                name: active_name,
                path: active_path,
                engine: None,
                saved_revision: Some(rev),
                current_revision: rev,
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
            generation: 1,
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
            let rev = engine.revision();
            let saved_revision = (!recovered).then_some(rev);
            order.push(entry.id.clone());
            if entry.id == active_id {
                active_engine = Some(engine);
                slots.insert(
                    entry.id.clone(),
                    BoardSlot {
                        id: entry.id,
                        name: entry.name,
                        path: entry.path,
                        engine: None,
                        saved_revision,
                        current_revision: rev,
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
                        engine: Some(engine),
                        saved_revision,
                        current_revision: rev,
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
                generation: 1,
                dialog: None,
            },
            engine,
        ))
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
        let active_rev = active_engine.revision();
        for (id, slot) in &self.boards {
            let live = (*id == self.active_board).then_some(active_rev);
            if slot.is_dirty(live) {
                return true;
            }
        }
        false
    }

    /// Whether this workspace requires multi-board serialization (more than 1
    /// board, non-default board slug, or preserved assemblies/mechanical/extensions).
    pub(crate) fn needs_multi_board_io(&self, active_engine: &Engine) -> bool {
        if self.order.len() != 1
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
            slot.path != DEFAULT_BOARD_PREFIX || slot.name != active_engine.project().name
        })
    }

    /// Record the latest revision of the active board's engine.
    pub(crate) fn observe_active(&mut self, active_engine: &Engine) {
        if let Some(slot) = self.boards.get_mut(&self.active_board) {
            let rev = active_engine.revision();
            if slot.current_revision != rev {
                slot.current_revision = rev;
                self.generation = self.generation.saturating_add(1);
            }
        }
    }

    /// Mark all boards saved at their current revisions.
    pub(crate) fn mark_all_saved(&mut self, active_engine: &Engine) {
        let active_rev = active_engine.revision();
        for (id, slot) in &mut self.boards {
            if *id == self.active_board {
                slot.current_revision = active_rev;
                slot.saved_revision = Some(active_rev);
            } else {
                slot.saved_revision = Some(slot.current_revision);
            }
        }
        self.structure_dirty = false;
        self.generation = self.generation.saturating_add(1);
    }

    /// Propagate `first_save` name and identity onto every parked board and keep
    /// the default single-board manifest name aligned with `project.name`.
    pub(crate) fn adopt_first_save(&mut self, given: &FirstSave, active_engine: &Engine) {
        let is_single_default = self.order.len() == 1
            && self.active_board == DEFAULT_BOARD_ID
            && self
                .boards
                .get(DEFAULT_BOARD_ID)
                .is_some_and(|s| s.path == DEFAULT_BOARD_PREFIX);
        if is_single_default && let Some(slot) = self.boards.get_mut(DEFAULT_BOARD_ID) {
            slot.name = active_engine.project().name.clone();
        }
        for slot in self.boards.values_mut() {
            if let Some(engine) = slot.engine.as_mut() {
                engine.adopt_first_save(given);
            }
        }
        self.generation = self.generation.saturating_add(1);
    }

    /// Propagate `Area::Component` library/draft mutations (and shared project
    /// name / material table / monotonic `next_definition_id`) from
    /// `active_engine` to every parked sibling board WITHOUT wiping any sibling
    /// board's per-board undo/redo stack.
    pub(crate) fn propagate_shared_library(&mut self, active_engine: &Engine) {
        if self.boards.len() <= 1 {
            return;
        }
        let active_project = active_engine.project();
        let active_drafts = active_engine.drafts();
        let mut max_def = active_project.next_definition_id;
        for slot in self.boards.values() {
            if let Some(engine) = slot.engine.as_ref() {
                max_def = max_def.max(engine.project().next_definition_id);
            }
        }
        for slot in self.boards.values_mut() {
            if let Some(engine) = slot.engine.as_mut() {
                engine.adopt_shared_library(
                    &active_project.library,
                    active_drafts,
                    max_def,
                    &active_project.name,
                    active_project.material_table,
                );
            }
        }
        self.generation = self.generation.saturating_add(1);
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

        let outgoing_rev = active_engine.revision();
        let outgoing_engine = std::mem::replace(active_engine, incoming_engine);
        let old_id = std::mem::replace(&mut self.active_board, target_id.to_owned());

        if let Some(old_slot) = self.boards.get_mut(&old_id) {
            old_slot.current_revision = outgoing_rev;
            old_slot.view = outgoing_view;
            old_slot.engine = Some(outgoing_engine);
        }
        if let Some(new_slot) = self.boards.get_mut(&self.active_board) {
            new_slot.current_revision = active_engine.revision();
        }
        self.generation = self.generation.saturating_add(1);
        Ok(incoming_view)
    }

    /// Add a new blank board seeded with the project's shared library, drafts,
    /// name, and standards context, and switch to it.
    pub(crate) fn add_board(
        &mut self,
        raw_name: &str,
        raw_slug: Option<&str>,
        active_engine: &mut Engine,
        outgoing_view: BoardViewState,
    ) -> Result<(String, BoardViewState), String> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err("Board name cannot be empty.".into());
        }
        let slug = self.resolve_new_slug(name, raw_slug)?;
        let new_engine = build_blank_sibling_engine(active_engine, name)?;
        let rev = new_engine.revision();
        let path = format!("boards/{slug}");

        self.order.push(slug.clone());
        self.boards.insert(
            slug.clone(),
            BoardSlot {
                id: slug.clone(),
                name: name.to_owned(),
                path,
                engine: Some(new_engine),
                saved_revision: None,
                current_revision: rev,
                view: BoardViewState::default(),
            },
        );
        self.structure_dirty = true;
        let view = self.switch_to(&slug, active_engine, outgoing_view)?;
        Ok((slug, view))
    }

    /// Duplicate an existing board (including its schematic, PCB layout, rules,
    /// and board shape, with a fresh `board_id`) and switch to the copy.
    pub(crate) fn duplicate_board(
        &mut self,
        source_id: &str,
        raw_name: &str,
        raw_slug: Option<&str>,
        active_engine: &mut Engine,
        outgoing_view: BoardViewState,
    ) -> Result<(String, BoardViewState), String> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err("Board name cannot be empty.".into());
        }
        let slug = self.resolve_new_slug(name, raw_slug)?;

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
        copy_file.project.production.board_id = None;
        copy_file.project.properties.title = name.to_owned();
        copy_file.project.library = active_engine.project().library.clone();
        copy_file.drafts = active_engine.drafts().clone();
        copy_file.project.next_definition_id = self.max_definition_id(active_engine);

        let dk = &active_engine.project().stackup.dk_estimates.0;
        let mut dup_engine = Engine::from_file_with(copy_file, dk)
            .map_err(|e| format!("Could not duplicate board '{source_id}': {e}"))?;
        if let Some(ctx) = active_engine.context() {
            dup_engine.set_context(Arc::clone(ctx));
        }
        let rev = dup_engine.revision();

        let insert_at = self
            .order
            .iter()
            .position(|id| id == source_id)
            .map_or(self.order.len(), |idx| idx + 1);
        self.order.insert(insert_at, slug.clone());
        self.boards.insert(
            slug.clone(),
            BoardSlot {
                id: slug.clone(),
                name: name.to_owned(),
                path: format!("boards/{slug}"),
                engine: Some(dup_engine),
                saved_revision: None,
                current_revision: rev,
                view: BoardViewState::default(),
            },
        );
        self.structure_dirty = true;
        let view = self.switch_to(&slug, active_engine, outgoing_view)?;
        Ok((slug, view))
    }

    /// Rename a board's display name and optionally its slug (`boards/<slug>`)
    /// without disturbing its undo stack or document state.
    pub(crate) fn rename_board(
        &mut self,
        board_id: &str,
        raw_name: &str,
        raw_slug: Option<&str>,
    ) -> Result<String, String> {
        let name = raw_name.trim();
        if name.is_empty() {
            return Err("Board name cannot be empty.".into());
        }
        if !self.boards.contains_key(board_id) {
            return Err(format!("Board '{board_id}' does not exist."));
        }
        let target_slug = match raw_slug.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) if s != board_id => {
                validate_board_slug(s).map_err(|e| e.to_string())?;
                if self.boards.contains_key(s) {
                    return Err(format!("A board with slug '{s}' already exists."));
                }
                s.to_owned()
            }
            _ => board_id.to_owned(),
        };

        if target_slug == board_id {
            if let Some(slot) = self.boards.get_mut(board_id) {
                slot.name = name.to_owned();
            }
        } else if let Some(mut slot) = self.boards.remove(board_id) {
            slot.id = target_slug.clone();
            slot.name = name.to_owned();
            slot.path = format!("boards/{target_slug}");
            self.boards.insert(target_slug.clone(), slot);
            for id in &mut self.order {
                if id == board_id {
                    *id = target_slug.clone();
                }
            }
            if self.active_board == board_id {
                self.active_board = target_slug.clone();
            }
        }
        self.structure_dirty = true;
        self.generation = self.generation.saturating_add(1);
        Ok(target_slug)
    }

    /// Compute the impact of removing `board_id` (listing affected assemblies,
    /// mates, interconnects, and whether the board has unsaved edits).
    pub(crate) fn removal_impact(
        &self,
        board_id: &str,
        active_engine: &Engine,
    ) -> Result<BoardRemovalImpact, String> {
        let Some(slot) = self.boards.get(board_id) else {
            return Err(format!("Board '{board_id}' does not exist."));
        };
        let live_rev = (board_id == self.active_board).then_some(active_engine.revision());
        let mut impact = BoardRemovalImpact {
            board_id: board_id.to_owned(),
            board_name: slot.name.clone(),
            affected_assemblies: Vec::new(),
            affected_mates: Vec::new(),
            affected_interconnects: Vec::new(),
            has_unsaved_edits: slot.is_dirty(live_rev),
        };

        let board_path = &slot.path;
        for asm in &self.assemblies {
            let Some(entry) = self.extra_entries.get(&asm.path) else {
                continue;
            };
            let Ok(doc) = serde_json::from_slice::<Value>(entry.as_slice()) else {
                continue;
            };
            let mut asm_referenced = false;
            let mut matching_instance_ids: Vec<String> = Vec::new();
            if let Some(boards) = doc.get("boards").and_then(Value::as_array) {
                for b in boards {
                    let matches_slug = b.get("board_id").and_then(Value::as_str) == Some(board_id)
                        || b.get("slug").and_then(Value::as_str) == Some(board_id)
                        || b.get("id").and_then(Value::as_str) == Some(board_id)
                        || b.get("board").and_then(Value::as_str) == Some(board_id)
                        || b.get("path").and_then(Value::as_str) == Some(board_path.as_str())
                        || b.get("file")
                            .and_then(Value::as_str)
                            .is_some_and(|f| f == board_id || f.contains(board_path));
                    if matches_slug {
                        asm_referenced = true;
                        if let Some(inst) = b.get("id").and_then(Value::as_str) {
                            matching_instance_ids.push(inst.to_owned());
                        }
                    }
                }
            }
            if let Some(mates) = doc.get("mates").and_then(Value::as_array) {
                for (idx, mate) in mates.iter().enumerate() {
                    if json_references_board(mate, board_id, &matching_instance_ids) {
                        asm_referenced = true;
                        let label = mate
                            .get("name")
                            .or_else(|| mate.get("id"))
                            .and_then(Value::as_str)
                            .map_or_else(|| format!("mate #{}", idx + 1), str::to_owned);
                        impact.affected_mates.push(format!("{}: {label}", asm.name));
                    }
                }
            }
            if let Some(interconnects) = doc.get("interconnects").and_then(Value::as_array) {
                for (idx, ic) in interconnects.iter().enumerate() {
                    if json_references_board(ic, board_id, &matching_instance_ids) {
                        asm_referenced = true;
                        let label = ic
                            .get("name")
                            .or_else(|| ic.get("id"))
                            .and_then(Value::as_str)
                            .map_or_else(|| format!("interconnect #{}", idx + 1), str::to_owned);
                        impact
                            .affected_interconnects
                            .push(format!("{}: {label}", asm.name));
                    }
                }
            }
            if asm_referenced {
                impact.affected_assemblies.push(asm.name.clone());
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
            file.project.material_table = material_table;
            file.project.library = shared_library.clone();
            file.project.next_definition_id =
                file.project.next_definition_id.max(next_definition_id);
            file.project.container = Default::default();
            file.drafts = shared_drafts.clone();

            let entry_name = if self.order.len() == 1
                && slot.id == DEFAULT_BOARD_ID
                && slot.path == DEFAULT_BOARD_PREFIX
                && self.assemblies.is_empty()
                && self.mechanical.is_empty()
                && self.extensions.is_empty()
                && self.extra_entries.is_empty()
            {
                project_name.clone()
            } else {
                slot.name.clone()
            };
            board_entries.push(BoardManifestEntry {
                id: slot.id.clone(),
                name: entry_name,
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
        let active_rev = active_engine.revision();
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
            let dirty = slot.is_dirty(active.then_some(active_rev));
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
        let slug = self.unique_slug_for(&name);
        self.dialog = Some(BoardDialog::Add {
            name,
            slug,
            slug_edited: false,
            error: None,
        });
    }

    pub(crate) fn open_rename_dialog(&mut self, board_id: &str) {
        if let Some(slot) = self.boards.get(board_id) {
            self.dialog = Some(BoardDialog::Rename {
                board_id: slot.id.clone(),
                name: slot.name.clone(),
                slug: slot.id.clone(),
                slug_edited: true,
                error: None,
            });
        }
    }

    pub(crate) fn open_duplicate_dialog(&mut self, source_id: &str) {
        if let Some(slot) = self.boards.get(source_id) {
            let name = format!("{} Copy", slot.name);
            let slug = self.unique_slug_for(&name);
            self.dialog = Some(BoardDialog::Duplicate {
                source_id: slot.id.clone(),
                name,
                slug,
                slug_edited: false,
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
                slug,
                slug_edited,
                error,
            } => {
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-add-board"),
                    "add",
                    "Add board",
                )
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        if kit::text_row(ui, "Board name", name).changed() && !*slug_edited {
                            *slug = suggest_board_slug(name);
                        }
                        if kit::text_row(ui, "Board slug", slug).changed() {
                            *slug_edited = true;
                        }
                        kit::note(ui, &format!("Stored under boards/{}/", slug.trim()));
                        if let Some(err) = error.as_deref() {
                            kit::refusal(ui, err);
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::button(ui, "Add board", Button::Primary).clicked() {
                                action = Some(DialogAction::Add {
                                    name: name.clone(),
                                    slug: slug.clone(),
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
                slug,
                slug_edited,
                error,
            } => {
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-rename-board"),
                    "edit",
                    "Rename board",
                )
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        if kit::text_row(ui, "Board name", name).changed() && !*slug_edited {
                            *slug = suggest_board_slug(name);
                        }
                        if kit::text_row(ui, "Board slug", slug).changed() {
                            *slug_edited = true;
                        }
                        if let Some(err) = error.as_deref() {
                            kit::refusal(ui, err);
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::button(ui, "Rename", Button::Primary).clicked() {
                                action = Some(DialogAction::Rename {
                                    board_id: board_id.clone(),
                                    name: name.clone(),
                                    slug: slug.clone(),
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
                slug,
                slug_edited,
                error,
            } => {
                let closed = ui_kit::Window::new(
                    egui::Id::unique("workspace-duplicate-board"),
                    "copy",
                    "Duplicate board",
                )
                .show_body(ctx, |ui| {
                    dialog_body(ui, |ui| {
                        if kit::text_row(ui, "New name", name).changed() && !*slug_edited {
                            *slug = suggest_board_slug(name);
                        }
                        if kit::text_row(ui, "New slug", slug).changed() {
                            *slug_edited = true;
                        }
                        if let Some(err) = error.as_deref() {
                            kit::refusal(ui, err);
                        }
                        ui.add_space(Tokens::get().space_8);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui_kit::button(ui, "Duplicate", Button::Primary).clicked() {
                                action = Some(DialogAction::Duplicate {
                                    source_id: source_id.clone(),
                                    name: name.clone(),
                                    slug: slug.clone(),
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

    fn unique_slug_for(&self, name: &str) -> String {
        let base = suggest_board_slug(name);
        if !self.boards.contains_key(&base) {
            return base;
        }
        for n in 2..=999 {
            let candidate = format!("{base}-{n}");
            if !self.boards.contains_key(&candidate) {
                return candidate;
            }
        }
        format!("{base}-board")
    }

    fn resolve_new_slug(&self, name: &str, raw_slug: Option<&str>) -> Result<String, String> {
        let slug = match raw_slug.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => {
                validate_board_slug(explicit).map_err(|e| e.to_string())?;
                if self.boards.contains_key(explicit) {
                    return Err(format!("A board with slug '{explicit}' already exists."));
                }
                explicit.to_owned()
            }
            None => self.unique_slug_for(name),
        };
        validate_board_slug(&slug).map_err(|e| e.to_string())?;
        Ok(slug)
    }
}

/// Suggest a valid `[a-z0-9][a-z0-9_-]{0,63}` board slug from a human title.
pub(crate) fn suggest_board_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_sep = true;
    for ch in name.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            slug.push(lower);
            prev_sep = false;
        } else if (lower == '_' || lower == '-') && !prev_sep && slug.len() < 63 {
            slug.push(lower);
            prev_sep = true;
        } else if !prev_sep && slug.len() < 63 {
            slug.push('-');
            prev_sep = true;
        }
        if slug.len() >= 64 {
            break;
        }
    }
    while slug.ends_with('-') || slug.ends_with('_') {
        slug.pop();
    }
    if slug.is_empty() {
        "board".to_owned()
    } else {
        slug
    }
}

fn build_blank_sibling_engine(active_engine: &Engine, board_name: &str) -> Result<Engine, String> {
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
    file.project.production.board_id = None;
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

fn json_references_board(value: &Value, board_id: &str, instance_ids: &[String]) -> bool {
    match value {
        Value::String(s) => {
            s == board_id
                || instance_ids.iter().any(|id| id == s)
                || s.starts_with(&format!("{board_id}:"))
                || s.starts_with(&format!("boards/{board_id}"))
        }
        Value::Array(items) => items
            .iter()
            .any(|v| json_references_board(v, board_id, instance_ids)),
        Value::Object(map) => map
            .values()
            .any(|v| json_references_board(v, board_id, instance_ids)),
        _ => false,
    }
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
        Ok(())
    }

    #[test]
    fn add_rename_duplicate_remove_impact_preview_and_save_reopen_roundtrip() -> Fallible {
        let mut engine = Engine::demo()?;
        let mut ws = ProjectWorkspace::single_from_engine(&engine);

        // Attach an assembly referencing `sensor` in mates + interconnects.
        ws.assemblies.push(AssemblyManifestEntry {
            id: "sys".into(),
            name: "Main System".into(),
            path: "assemblies/system.json".into(),
        });
        ws.extra_entries.insert(
            "assemblies/system.json".into(),
            PreservedEntry::Text(Arc::from(
                br#"{"format":"sparksmith/assembly","version":1,"boards":[{"id":"b_main","board_id":"main"},{"id":"b_sensor","board_id":"sensor"}],"mates":[{"id":"mate_standoff","board_a":"b_main","board_b":"b_sensor"}],"interconnects":[{"id":"ffc_spi","from_board":"b_main","to_board":"b_sensor"}]}"#.as_slice(),
            )),
        );

        // Add `sensor`, duplicate it to `sensor-aux`, rename `sensor-aux` -> `power`.
        let (_, _) = ws.add_board(
            "Sensor",
            Some("sensor"),
            &mut engine,
            BoardViewState::default(),
        )?;
        let (dup_slug, _) = ws.duplicate_board(
            "sensor",
            "Sensor Aux",
            Some("sensor-aux"),
            &mut engine,
            BoardViewState::default(),
        )?;
        assert_eq!(dup_slug, "sensor-aux");
        let renamed = ws.rename_board("sensor-aux", "Power Board", Some("power"))?;
        assert_eq!(renamed, "power");
        assert_eq!(ws.active_board_id(), "power");

        // Impact preview for removing `sensor` reports assembly, mate, and interconnect!
        let impact = ws.removal_impact("sensor", &engine)?;
        assert_eq!(impact.affected_assemblies, vec!["Main System"]);
        assert_eq!(impact.affected_mates, vec!["Main System: mate_standoff"]);
        assert_eq!(impact.affected_interconnects, vec!["Main System: ffc_spi"]);

        // Save multi-board container to disk and reopen cleanly.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("workspace-roundtrip.sparksmith");
        let multi = ws.to_multi_board_file(&engine);
        sparksmith_io::write_multi_board_project(&path, &multi)?;
        ws.mark_all_saved(&engine);
        assert!(!ws.is_any_dirty(&engine));

        let (reopened, _) = sparksmith_io::open_multi_board_project(&path)?;
        assert_eq!(reopened.board_ids(), vec!["main", "sensor", "power"]);
        assert_eq!(reopened.assemblies.len(), 1);

        // Remove `sensor` and verify remaining boards save & reopen without resurrecting `sensor`.
        let _ = ws.remove_board("sensor", &mut engine, BoardViewState::default())?;
        assert_eq!(ws.order, vec!["main", "power"]);
        let multi_after = ws.to_multi_board_file(&engine);
        sparksmith_io::write_multi_board_project(&path, &multi_after)?;
        let (reopened_after, _) = sparksmith_io::open_multi_board_project(&path)?;
        assert_eq!(reopened_after.board_ids(), vec!["main", "power"]);

        // Removing the last remaining board is refused.
        let _ = ws.remove_board("power", &mut engine, BoardViewState::default())?;
        assert!(
            ws.remove_board("main", &mut engine, BoardViewState::default())
                .is_err()
        );
        Ok(())
    }
}
