//! Pre-Publish Visual Preview Modal for `part-design` (PD-1):
//!
//! When a `part-design` plugin run reaches its pre-Publish confirmation gate
//! (`part/publish`), this `ui_kit::Window` presents a visual inspection view of
//! the draft component before publishing:
//! - Part summary (Manufacturer, MPN, target library/folders, publish set)
//! - Visual previews of the draft's **Symbol**, **Footprint**, and **3D Package**
//!   using the shared `crate::part_preview` renderers (side-by-side or single-view)
//! - **Pin Table** (`Pin #`, `Name`, `Direction`, `Pad`) read directly from the
//!   engine's draft component, package, binding, and footprint
//! - **"Approve & Publish"** (primary), **"Decline"** (keep drafts), and
//!   **"Back to chat"** (close modal while keeping the gate open to re-open)
use super::App;
use crate::kit;
use crate::part_editor::WorkingSet;
use crate::part_preview::{
    FootprintDrawing, PartPreviews, PreviewKey, PreviewSource, PreviewState, drawing,
    paint_footprints, paint_symbols,
};
use egui::{Rect, Role, Sense, Stroke, Ui, WidgetInfo, vec2};
use sparksmith_core::Engine;
use sparksmith_core::functions::Direction;
use sparksmith_core::ids::DefinitionId;
use sparksmith_core::library::{Definition, TerminalClass};
use sparksmith_core::schematic::{self, DefinitionUnit, PlacedUnit};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};

/// Decision kind emitted by `part-design` for its pre-publish confirmation gate.
pub(crate) const KIND_PUBLISH: &str = "part.publish";

/// Which preview layout is active inside the modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PreviewTab {
    #[default]
    All,
    Symbol,
    Footprint,
    Package3d,
}

/// The waiting `part/publish` gate currently represented by the modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PublishTarget {
    pub block_key: u64,
    pub item_id: u32,
    pub question: String,
    pub publish_summary: String,
    pub recommended: String,
    pub warnings: Vec<String>,
}

/// One row of the modal's Pin Table (`Pin #`, `Name`, `Direction`, `Pad`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct PinRow {
    pin: String,
    name: String,
    direction: String,
    pad: String,
}

/// Resolved metadata and pinout snapshot for the draft about to be published.
struct PublishSnapshot {
    manufacturer: String,
    mpn: String,
    target_library: String,
    publish_summary: String,
    working_set: Option<WorkingSet>,
    pins: Vec<PinRow>,
}

/// State of the Pre-Publish Visual Preview Modal.
#[derive(Default)]
pub(super) struct PartPublishModal {
    open: bool,
    target: Option<PublishTarget>,
    /// The `(block_key, item_id)` already auto-opened once so closing the
    /// modal (or pressing Esc) does not re-open it automatically.
    auto_opened: Option<(u64, u32)>,
    view: PreviewTab,
    previews: PartPreviews,
}

impl PartPublishModal {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    /// Clear modal state when switching projects.
    pub(crate) fn reset(&mut self) {
        self.open = false;
        self.target = None;
        self.auto_opened = None;
        self.view = PreviewTab::All;
    }

    /// Open explicitly (e.g. from the chat card's `"Review & Publish…"` button).
    pub(crate) fn open_for(&mut self, target: PublishTarget) {
        self.auto_opened = Some((target.block_key, target.item_id));
        self.target = Some(target);
        self.open = true;
    }

    /// Open automatically once when a new `part/publish` gate arrives.
    pub(crate) fn maybe_auto_open(&mut self, target: PublishTarget) {
        let key = (target.block_key, target.item_id);
        if self.auto_opened == Some(key) {
            self.target = Some(target);
            return;
        }
        self.open_for(target);
    }

    /// Close when its waiting decision has been answered (from either the modal
    /// or the chat card).
    pub(crate) fn close_if_answered(&mut self, block_key: u64, item_id: u32) {
        if self
            .target
            .as_ref()
            .is_some_and(|t| t.block_key == block_key && t.item_id == item_id)
        {
            self.open = false;
            self.target = None;
        }
    }

    /// Close when the owning plugin run finishes or is stopped.
    pub(crate) fn close_if_block(&mut self, block_key: u64) {
        if self
            .target
            .as_ref()
            .is_some_and(|t| t.block_key == block_key)
        {
            self.open = false;
            self.target = None;
        }
    }
}

/// Human-readable label for a pin function direction.
fn direction_label(direction: Direction) -> &'static str {
    match direction {
        Direction::Input => "Input",
        Direction::Output => "Output",
        Direction::Bidirectional => "Bidirectional",
        Direction::Passive => "Passive",
        Direction::PowerInput => "Power in",
        Direction::PowerOutput => "Power out",
    }
}

/// Parse `"Publish <MPN> by <Manufacturer> to ..."` as a fallback when no Part
/// draft is open yet.
fn parse_question(question: &str) -> Option<(String, String)> {
    let rest = question.strip_prefix("Publish ")?;
    let (mpn, rest) = rest.split_once(" by ")?;
    let maker = rest
        .split_once(" to ")
        .map_or(rest.trim_end_matches('?'), |(m, _)| m);
    Some((mpn.trim().to_owned(), maker.trim().to_owned()))
}

/// Build the pin table rows directly from the draft component, package,
/// binding, and footprint.
fn pin_rows(set: &WorkingSet) -> Vec<PinRow> {
    if set.package.terminals.is_empty() {
        return set
            .component
            .terminals
            .iter()
            .enumerate()
            .map(|(idx, term)| PinRow {
                pin: (idx + 1).to_string(),
                name: term.name.clone(),
                direction: terminal_direction(&term.class),
                pad: "—".into(),
            })
            .collect();
    }
    set.package
        .terminals
        .iter()
        .map(|pkg_term| {
            let pads: Vec<&str> = set
                .footprint
                .pads
                .iter()
                .filter(|pad| pad.terminal == Some(pkg_term.id))
                .map(|pad| pad.number.as_str())
                .collect();
            let pad = if pads.is_empty() {
                "—".into()
            } else {
                pads.join(", ")
            };
            let (name, direction) = match set
                .binding
                .terminal_of(pkg_term.id)
                .and_then(|tid| set.component.terminal(tid))
            {
                Some(term) => (term.name.clone(), terminal_direction(&term.class)),
                None => ("—".into(), "Unmapped".into()),
            };
            PinRow {
                pin: pkg_term.designation.clone(),
                name,
                direction,
                pad,
            }
        })
        .collect()
}

fn terminal_direction(class: &TerminalClass) -> String {
    match class {
        TerminalClass::DeviceNc => "NC".into(),
        TerminalClass::Reserved => "Reserved".into(),
        TerminalClass::Electrical(tf) => {
            let mut dirs: Vec<&'static str> = Vec::new();
            for func in &tf.functions {
                let label = direction_label(func.direction);
                if !dirs.contains(&label) {
                    dirs.push(label);
                }
            }
            if dirs.is_empty() {
                "—".into()
            } else {
                dirs.join(" / ")
            }
        }
    }
}

/// Resolve the first schematic symbol unit for `set`.
fn first_symbol_unit(engine: &Engine, set: &WorkingSet) -> Option<PlacedUnit> {
    let unit = set.symbol.units.first()?.id;
    schematic::definition_unit(
        &engine.project().library,
        DefinitionUnit {
            symbol: &set.symbol,
            unit,
            component: &set.component,
            component_name: &set.metas.component.name,
            physical: Some((&set.binding, &set.package)),
        },
    )
    .ok()
}

/// Paint a preview well frame matching `part_preview`'s control fill and border.
fn preview_well(ui: &mut Ui, size: egui::Vec2, accessible_name: &str) -> (Rect, egui::Response) {
    let t = Tokens::get();
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, t.radius_md, t.control_fill);
    painter.rect_stroke(
        rect,
        t.radius_md,
        Stroke::new(1.0, t.control_border),
        egui::StrokeKind::Inside,
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Image, true, accessible_name));
    (rect, response)
}

fn draw_symbol_well(ui: &mut Ui, size: egui::Vec2, unit: Option<&PlacedUnit>) {
    let t = Tokens::get();
    let (rect, _) = preview_well(ui, size, "Symbol preview");
    let inner = rect.shrink(t.space_6);
    let drawn = unit.is_some_and(|u| paint_symbols(&ui.painter_at(inner), inner, &[(u, None)]));
    if !drawn {
        ui.painter_at(rect).text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No symbol draft",
            egui::FontId::proportional(t.font_small),
            t.form_dim,
        );
    }
}

fn draw_footprint_well(ui: &mut Ui, size: egui::Vec2, fp: Option<&FootprintDrawing>) {
    let t = Tokens::get();
    let (rect, _) = preview_well(ui, size, "Footprint preview");
    let inner = rect.shrink(t.space_6);
    let drawn = fp.is_some_and(|f| paint_footprints(&ui.painter_at(inner), inner, &[(f, None)]));
    if !drawn {
        ui.painter_at(rect).text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No footprint draft",
            egui::FontId::proportional(t.font_small),
            t.form_dim,
        );
    }
}

fn draw_3d_well(
    ui: &mut Ui,
    size: egui::Vec2,
    previews: &mut PartPreviews,
    key: Option<PreviewKey>,
) {
    let t = Tokens::get();
    if let Some(key) = key {
        let response = previews.pane(ui, &key, size);
        response.widget_info(|| WidgetInfo::labeled(Role::Image, true, "3D Package preview"));
    } else {
        let (rect, _) = preview_well(ui, size, "3D Package preview");
        ui.painter_at(rect).text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "No 3D package draft",
            egui::FontId::proportional(t.font_small),
            t.form_dim,
        );
    }
}

impl App {
    /// Gather part summary, target library info, working set, and pin table for
    /// the pending `part/publish` gate.
    fn publish_snapshot(&self, target: &PublishTarget) -> PublishSnapshot {
        let drafts = self.engine.drafts();
        let part_draft = drafts.items.iter().rev().find_map(|d| match &d.definition {
            Definition::Part(part) => Some(part),
            _ => None,
        });
        let component_id: Option<DefinitionId> = part_draft.map(|p| p.component.id);
        let working_set = component_id
            .and_then(|id| WorkingSet::of(drafts, id))
            .or_else(|| WorkingSet::find(drafts, None));
        let parsed = parse_question(&target.question);
        let mpn = part_draft
            .map(|p| p.mpn.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| parsed.as_ref().map(|(m, _)| m.clone()))
            .or_else(|| working_set.as_ref().map(|w| w.metas.component.name.clone()))
            .unwrap_or_else(|| "—".into());
        let manufacturer = part_draft
            .map(|p| p.manufacturer.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| parsed.as_ref().map(|(_, maker)| maker.clone()))
            .unwrap_or_else(|| "—".into());

        let writable_folders: Vec<String> = self
            .sources
            .mirrored()
            .1
            .sources
            .iter()
            .filter(|s| s.writable)
            .filter_map(|s| {
                s.name
                    .clone()
                    .or_else(|| s.path.file_name().map(|n| n.to_string_lossy().into_owned()))
            })
            .collect();
        let target_library = if writable_folders.is_empty() {
            "Project library".into()
        } else {
            format!(
                "Project library (writable folders: {})",
                writable_folders.join(", ")
            )
        };
        let pins = working_set.as_ref().map(pin_rows).unwrap_or_default();

        PublishSnapshot {
            manufacturer,
            mpn,
            target_library,
            publish_summary: target.publish_summary.clone(),
            working_set,
            pins,
        }
    }

    /// Draw the Pre-Publish Visual Preview Modal when open.
    pub(super) fn part_publish_window(&mut self, ctx: &egui::Context) {
        if !self.part_publish.open {
            return;
        }
        let Some(target) = self.part_publish.target.clone() else {
            self.part_publish.close();
            return;
        };

        let snapshot = self.publish_snapshot(&target);
        let symbol_unit = snapshot
            .working_set
            .as_ref()
            .and_then(|set| first_symbol_unit(&self.engine, set));
        let footprint_drawing = snapshot
            .working_set
            .as_ref()
            .map(|set| drawing(&set.footprint));

        let preview_key = snapshot.working_set.as_ref().map(|set| {
            let key = PreviewKey::Draft {
                component: set.ids.component,
                revision: self.engine.revision(),
            };
            self.part_publish
                .previews
                .set_motion(!crate::kit::list::tokens::prefs(ctx).reduced_motion);
            if self.part_publish.previews.state(&key) == PreviewState::Unknown {
                let source = PreviewSource::from_draft(
                    &self.engine.project().library,
                    &set.package,
                    Some(&set.footprint),
                    symbol_unit.clone(),
                );
                self.part_publish.previews.request(key, move || Ok(source));
            }
            key
        });

        let mut want_approve = false;
        let mut want_decline = false;
        let mut want_back = false;

        let closed = ui_kit::Window::new(
            egui::Id::unique("app-part-publish"),
            "component",
            "Review & Publish",
        )
        .cards(2.5)
        .show_body(ctx, |ui| {
            let t = Tokens::get();
            let has_warnings = !target.warnings.is_empty();
            if has_warnings {
                sparksmith_ui::chat_cards::warning_callout(
                    ui,
                    "Unresolved review warnings",
                    &target.warnings,
                );
                ui.add_space(t.space_6);
            }

            kit::section(ui, "publish-summary", "Part summary", true, None, |ui| {
                kit::value_row(ui, "Manufacturer", &snapshot.manufacturer);
                kit::value_row(ui, "MPN", &snapshot.mpn);
                kit::value_row(ui, "Target library", &snapshot.target_library);
                if !snapshot.publish_summary.is_empty() {
                    kit::note(ui, &snapshot.publish_summary);
                }
            });

            kit::section(ui, "publish-previews", "Visual preview", true, None, |ui| {
                ui.horizontal(|ui| {
                    for (tab, label) in [
                        (PreviewTab::All, "All views"),
                        (PreviewTab::Symbol, "Symbol"),
                        (PreviewTab::Footprint, "Footprint"),
                        (PreviewTab::Package3d, "3D Package"),
                    ] {
                        let style = if self.part_publish.view == tab {
                            Button::SmallSelected
                        } else {
                            Button::Small
                        };
                        if ui_kit::button(ui, label, style).clicked() {
                            self.part_publish.view = tab;
                        }
                    }
                });
                ui.add_space(t.space_4);

                let avail = ui.available_width().max(240.0);
                match self.part_publish.view {
                    PreviewTab::All => {
                        let gap = t.space_8;
                        let col_w = ((avail - 2.0 * gap) / 3.0).max(120.0);
                        let height = 180.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.vertical(|ui| {
                                ui.set_width(col_w);
                                kit::note_line(ui, "Symbol");
                                draw_symbol_well(ui, vec2(col_w, height), symbol_unit.as_ref());
                            });
                            ui.vertical(|ui| {
                                ui.set_width(col_w);
                                kit::note_line(ui, "Footprint");
                                draw_footprint_well(
                                    ui,
                                    vec2(col_w, height),
                                    footprint_drawing.as_ref(),
                                );
                            });
                            ui.vertical(|ui| {
                                ui.set_width(col_w);
                                kit::note_line(ui, "3D Package");
                                draw_3d_well(
                                    ui,
                                    vec2(col_w, height),
                                    &mut self.part_publish.previews,
                                    preview_key,
                                );
                            });
                        });
                    }
                    PreviewTab::Symbol => {
                        draw_symbol_well(ui, vec2(avail, 240.0), symbol_unit.as_ref());
                    }
                    PreviewTab::Footprint => {
                        draw_footprint_well(ui, vec2(avail, 240.0), footprint_drawing.as_ref());
                    }
                    PreviewTab::Package3d => {
                        draw_3d_well(
                            ui,
                            vec2(avail, 260.0),
                            &mut self.part_publish.previews,
                            preview_key,
                        );
                    }
                }
            });

            let pin_count = snapshot.pins.len();
            kit::section(
                ui,
                "publish-pins",
                "Pin table",
                true,
                Some(pin_count),
                |ui| {
                    if snapshot.pins.is_empty() {
                        kit::note(ui, "No pins defined on the draft component.");
                    } else {
                        const COLUMNS: [kit::TableColumn<'static>; 4] = [
                            kit::TableColumn {
                                title: "Pin #",
                                weight: 1.0,
                            },
                            kit::TableColumn {
                                title: "Name",
                                weight: 2.2,
                            },
                            kit::TableColumn {
                                title: "Direction",
                                weight: 2.0,
                            },
                            kit::TableColumn {
                                title: "Pad",
                                weight: 1.0,
                            },
                        ];
                        kit::table(
                            ui,
                            &COLUMNS,
                            snapshot.pins.len(),
                            |ui, row, col| {
                                let Some(pin) = snapshot.pins.get(row) else {
                                    return;
                                };
                                let cell = match col {
                                    0 => pin.pin.as_str(),
                                    1 => pin.name.as_str(),
                                    2 => pin.direction.as_str(),
                                    _ => pin.pad.as_str(),
                                };
                                kit::summary_row(ui, cell, None);
                            },
                            None,
                        );
                    }
                },
            );

            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Back to chat", Button::Normal).clicked() {
                    want_back = true;
                }
                if has_warnings {
                    if ui_kit::button(ui, "Approve & Publish", Button::DangerOutlined).clicked() {
                        want_approve = true;
                    }
                    if ui_kit::button(ui, "Decline", Button::Primary)
                        .on_hover_text("Recommended: keep drafts for review before publishing")
                        .clicked()
                    {
                        want_decline = true;
                    }
                } else {
                    if ui_kit::button(ui, "Decline", Button::Normal).clicked() {
                        want_decline = true;
                    }
                    if ui_kit::button(ui, "Approve & Publish", Button::Primary).clicked() {
                        want_approve = true;
                    }
                }
            });
        });

        if closed || want_back {
            self.part_publish.close();
        } else if want_approve {
            self.assistant
                .blocks
                .answer_decision(target.block_key, target.item_id, "publish");
            self.part_publish
                .close_if_answered(target.block_key, target.item_id);
        } else if want_decline {
            self.assistant
                .blocks
                .answer_decision(target.block_key, target.item_id, "keep");
            self.part_publish
                .close_if_answered(target.block_key, target.item_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Workspace;
    use crate::app::ax_harness::{Ax, Fallible};
    use crate::part_editor::WorkingSet;
    use crate::run_blocks::RunBlock;
    use egui::Key;
    use sparksmith_assist::engine::{StepRow, Waited};
    use sparksmith_core::library::{Definition, DefinitionMeta, PartDefinition, fixtures};
    use sparksmith_core::{
        BindingRef, ComponentRef, DefinitionKind, FootprintRef, LibraryCommand, Operation,
        PackageRef, Revision, SymbolRef,
    };
    use sparksmith_generator_abi::step::{Candidate, Decision, Event, Request, Status};

    /// Create a complete SOIC-8 draft component + Part draft and a waiting
    /// `part/publish` decision inside a live `RunBlock`.
    fn setup_publish_modal(ax: &mut Ax) -> Fallible<(u64, u32)> {
        let mut ids = Vec::new();
        for kind in [
            DefinitionKind::Component,
            DefinitionKind::Symbol,
            DefinitionKind::Package,
            DefinitionKind::Footprint,
            DefinitionKind::Binding,
        ] {
            if let sparksmith_core::Outcome::DraftCreated { id } = ax.app.engine.apply(
                ax.app.engine.revision(),
                Operation::Library(LibraryCommand::NewDraft {
                    meta: DefinitionMeta::default(),
                    definition: Definition::empty(kind),
                }),
            )? {
                ids.push(id);
            }
        }
        let [component, symbol, package, footprint, binding] = ids[..] else {
            return Err("draft reservation failed".into());
        };
        let first = Revision::FIRST;
        let edits = fixtures::preset(
            "SOIC-8",
            fixtures::SampleRefs {
                component,
                symbol: SymbolRef::new(symbol, first),
                package: PackageRef::new(package, first),
                footprint: FootprintRef::new(footprint, first),
                binding: BindingRef::new(binding, first),
            },
        )?;
        ax.app.engine.apply(
            ax.app.engine.revision(),
            Operation::Library(LibraryCommand::Edit { edits }),
        )?;
        let set = WorkingSet::of(ax.app.engine.drafts(), component)
            .ok_or("SOIC-8 working set not found")?;
        let part = PartDefinition {
            manufacturer: "Exemplar Devices".into(),
            mpn: "EXR-8SOIC".into(),
            component: ComponentRef::new(set.ids.component, Revision::FIRST),
            binding: BindingRef::new(set.ids.binding, Revision::FIRST),
            ..PartDefinition::default()
        };
        ax.app.engine.apply(
            ax.app.engine.revision(),
            Operation::Library(LibraryCommand::NewDraft {
                meta: DefinitionMeta {
                    name: "EXR-8SOIC".into(),
                    ..Default::default()
                },
                definition: Definition::Part(Box::new(part)),
            }),
        )?;

        let mut block = RunBlock::new("Part design");
        block.apply(&StepRow {
            record: "step".into(),
            n: 1,
            event: Event::Resume,
            state_sha256: String::new(),
            state_bytes: 0,
            requests: vec![Request::Decide {
                id: 7,
                decision: Decision {
                    id: "part/publish".into(),
                    kind: KIND_PUBLISH.into(),
                    question: "Publish EXR-8SOIC by Exemplar Devices to the project's library?"
                        .into(),
                    candidates: vec![
                        Candidate {
                            value: "publish".into(),
                            title: "Publish, the review accepted".into(),
                            evidence: Vec::new(),
                        },
                        Candidate {
                            value: "keep".into(),
                            title: "Keep it as drafts, unpublished".into(),
                            evidence: Vec::new(),
                        },
                    ],
                    answer: None,
                    status: Status::Person,
                },
                recommended: "publish".into(),
            }],
            fuel: 0,
            ms: 0.0,
        });
        block.set_waiting(&[7]);
        let key = ax.app.assistant.blocks.add(block);
        ax.app.part_publish.open_for(PublishTarget {
            block_key: key,
            item_id: 7,
            question: "Publish EXR-8SOIC by Exemplar Devices to the project's library?".into(),
            publish_summary: "publishable: 6 new revisions".into(),
            recommended: "publish".into(),
            warnings: Vec::new(),
        });
        Ok((key, 7))
    }

    #[test]
    fn part_publish_modal_renders_previews_pin_table_approve_and_closes_on_escape() -> Fallible {
        let mut ax = Ax::new(Workspace::Part)?;
        let (_key, _id) = setup_publish_modal(&mut ax)?;
        ax.settle();

        assert!(ax.app.part_publish.is_open());
        // Part summary metadata.
        assert!(
            ax.texts.iter().any(|t| t.contains("Exemplar Devices")),
            "manufacturer missing: {:?}",
            ax.texts
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("EXR-8SOIC")),
            "MPN missing: {:?}",
            ax.texts
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("Project library")),
            "target library missing: {:?}",
            ax.texts
        );

        // Symbol, Footprint, and 3D Package visual previews.
        ax.find(Role::Image, "Symbol preview")?;
        ax.find(Role::Image, "Footprint preview")?;
        ax.find(Role::Image, "3D Package preview")?;

        // Pin table columns and pins from the SOIC-8 draft.
        assert!(
            ax.texts.iter().any(|t| t.contains("PIN #")),
            "Pin # header missing: {:?}",
            ax.texts
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("DIRECTION")),
            "Direction header missing: {:?}",
            ax.texts
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("PAD")),
            "Pad header missing: {:?}",
            ax.texts
        );

        // Action buttons.
        ax.find(Role::Button, "Approve & Publish")?;
        ax.find(Role::Button, "Decline")?;
        ax.find(Role::Button, "Back to chat")?;

        // Escape closes the modal cleanly via system_windows.
        ax.key(Key::Escape);
        ax.settle();
        assert!(!ax.app.part_publish.is_open());
        Ok(())
    }

    #[test]
    fn part_publish_modal_approve_submits_publish_answer_through_run_blocks() -> Fallible {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;
        use std::sync::mpsc;

        let mut ax = Ax::new(Workspace::Part)?;
        let (key, id) = setup_publish_modal(&mut ax)?;
        let (_from_tx, from_rx) = mpsc::channel();
        let (answers_tx, _answers_rx) = mpsc::channel();
        let (waited_tx, waited_rx) = mpsc::channel();
        let (control, _worker_control) = sparksmith_assist::chat::loop_control();
        ax.app.assistant.run = Some(crate::assistant::worker::RunJob {
            rx: from_rx,
            answers: answers_tx,
            cancel: Arc::new(AtomicBool::new(false)),
            control,
            guided: Arc::new(AtomicBool::new(true)),
            run: Some(format!("plugin:{key}")),
            result_step: String::new(),
            waited: Some(waited_tx),
            started_opening: ax.app.engine.opening(),
            started_undo_len: ax.app.engine.undo_len(),
        });
        ax.settle();

        assert!(ax.app.part_publish.is_open());
        ax.button("Approve & Publish")?;
        ax.settle();

        assert!(
            !ax.app.part_publish.is_open(),
            "modal closes after approval"
        );
        assert_eq!(
            waited_rx.try_recv().ok(),
            Some(Waited::Did {
                id,
                action: "choose".into(),
                values: serde_json::json!({"value": "publish"}),
            }),
            "Approve & Publish must deliver the exact publish decision answer to the plugin worker"
        );
        assert!(
            ax.app
                .assistant
                .blocks
                .get(key)
                .and_then(|b| b.waiting_publish())
                .is_none(),
            "publish gate is no longer waiting once answered"
        );
        Ok(())
    }
}
