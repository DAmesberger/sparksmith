//! Native Mission-Control chat cards for phase-aware board design.
//!
//! Built strictly on [`crate::chat_cards`], [`crate::kit`], [`crate::severity`]
//! and [`crate::tokens::Tokens`] using borrowed view structs so every card works
//! identically offline, with BYO API keys, local Ollama, or `ai.sparksmith.io`.
//! Relay telemetry pills silently hide when absent (`None`).
use crate::chat_cards::{self, CardKey, CardRowTone, CardVariant, ChipTone, FooterButton, StepState};
use crate::kit::metrics::dimension;
use crate::kit::{Button, button, checkbox, type_face};
use crate::tokens::Tokens;
use egui::{RichText, Ui, vec2};

/// Status of one step in the Mission-Control checklist.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissionStepStatus {
    Pending,
    Active,
    Done,
    Warning,
}

impl From<MissionStepStatus> for StepState {
    fn from(status: MissionStepStatus) -> Self {
        match status {
            MissionStepStatus::Pending => Self::Pending,
            MissionStepStatus::Active => Self::Running,
            MissionStepStatus::Done => Self::Done,
            MissionStepStatus::Warning => Self::Check,
        }
    }
}

impl MissionStepStatus {
    /// Map this mission step status to the canonical [`StepState`].
    pub const fn step_state(self) -> StepState {
        match self {
            Self::Pending => StepState::Pending,
            Self::Active => StepState::Running,
            Self::Done => StepState::Done,
            Self::Warning => StepState::Check,
        }
    }
}

/// One step in the Mission-Control checklist (`1/6` .. `6/6`).
#[derive(Clone, Copy, Debug)]
pub struct MissionStepView<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub status: MissionStepStatus,
}

/// Three-way AI privacy routing mode shown when connected to `ai.sparksmith.io`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrivacyModeOption {
    EuSovereign,
    EuHybrid,
    Frontier,
}

impl PrivacyModeOption {
    pub const ALL: [Self; 3] = [Self::EuSovereign, Self::EuHybrid, Self::Frontier];

    pub const fn label(self) -> &'static str {
        match self {
            Self::EuSovereign => "EU Sovereign",
            Self::EuHybrid => "EU Hybrid",
            Self::Frontier => "Frontier",
        }
    }

    pub const fn wire(self) -> &'static str {
        match self {
            Self::EuSovereign => "eu-sovereign",
            Self::EuHybrid => "eu-hybrid",
            Self::Frontier => "frontier",
        }
    }
}

/// Borrowed view of public `x-sparksmith-*` telemetry returned by `ai.sparksmith.io`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RelayTelemetryView<'a> {
    pub mode: Option<&'a str>,
    pub phase: Option<&'a str>,
}

/// View for [`mission_header_bar`].
#[derive(Clone, Copy, Debug)]
pub struct MissionHeaderView<'a> {
    /// Active phase label ("Schematic", "Floorplan", "Placement", "Routing",
    /// "Visual Critique", "Fab", etc.).
    pub phase_label: &'a str,
    /// Ordered checklist steps; empty hides the progress counter.
    pub steps: &'a [MissionStepView<'a>],
    /// Optional `ai.sparksmith.io` telemetry; hidden cleanly when `None`.
    pub telemetry: Option<RelayTelemetryView<'a>>,
    /// Whether the chat is currently connected to `ai.sparksmith.io`.
    pub connected_relay: bool,
    /// Currently selected AI privacy mode (used when `connected_relay` is true).
    pub privacy_mode: PrivacyModeOption,
    /// True when the Hub project locks the privacy mode to `eu-sovereign`.
    pub locked_sovereign: bool,
    /// True when the account's plan locks AI routing to `eu-sovereign`.
    pub plan_locked_sovereign: bool,
    /// Optional explicit allow-list of mode slugs (`"eu-sovereign"`,
    /// `"eu-hybrid"`, `"frontier"`) permitted by the account's plan.
    pub allowed_modes: &'a [String],
}

/// User action emitted by [`mission_header_bar`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MissionHeaderAction {
    SelectPrivacyMode(PrivacyModeOption),
}

/// Compact Mission-Control header bar pinned above the chat transcript:
/// live design phase pill, step progress counter (`done/total`), optional
/// `ai.sparksmith.io` telemetry chips (silently omitted when `None`), and an
/// inline 3-way AI Privacy Mode selector when connected to `ai.sparksmith.io`.
pub fn mission_header_bar(ui: &mut Ui, view: &MissionHeaderView<'_>) -> Option<MissionHeaderAction> {
    let t = Tokens::get();
    let mut action = None;
    let has_active = view.steps.iter().any(|s| s.status == MissionStepStatus::Active);
    let variant = if has_active { CardVariant::Running } else { CardVariant::Decision };
    chat_cards::card_frame(ui, variant, |ui| {
        ui.spacing_mut().item_spacing.y = t.space_4;

        // Row 1: Phase pill + step progress checklist summary.
        ui.horizontal_wrapped(|ui| {
            if !view.phase_label.is_empty() {
                let _ = chat_cards::chip(ui, view.phase_label, ChipTone::Accent);
            }
            if !view.steps.is_empty() {
                let done = view.steps.iter().filter(|s| s.status == MissionStepStatus::Done).count();
                let total = view.steps.len();
                let progress_text = format!("{done}/{total} steps");
                let resp = chat_cards::chip(ui, &progress_text, ChipTone::Neutral);
                let tooltip = view.steps.iter().map(|s| format!("{} {}", s.status.step_state().glyph(), s.title)).collect::<Vec<_>>().join("\n");
                let _ = resp.on_hover_text(tooltip);

                // Compact step status marks beside the counter.
                for step in view.steps {
                    let dot_resp = chat_cards::render_step_mark_sized(ui, step.status.step_state(), t.space_8);
                    let _ = dot_resp.on_hover_text(step.title);
                }
            }
        });

        // Row 2: Optional public ai.sparksmith.io mode badge (silently hidden when None).
        if let Some(meta) = view.telemetry
            && let Some(mode) = meta.mode
        {
            ui.horizontal_wrapped(|ui| {
                let (label, tone) = match mode {
                    "eu-sovereign" => ("EU Sovereign (Locked)", ChipTone::Success),
                    "eu-hybrid" => ("EU Hybrid", ChipTone::Accent),
                    "frontier" => ("Frontier", ChipTone::Accent),
                    other => (other, ChipTone::Neutral),
                };
                let _ = chat_cards::chip(ui, label, tone);
            });
        }

        // Row 3: Inline 3-way AI Privacy Mode selector when connected to ai.sparksmith.io.
        if view.connected_relay {
            let plan_restricted = view.plan_locked_sovereign
                || (!view.allowed_modes.is_empty() && PrivacyModeOption::ALL.iter().any(|opt| !view.allowed_modes.iter().any(|m| m == opt.wire())));
            let heading = if view.locked_sovereign || view.plan_locked_sovereign { "Privacy (Locked)" } else { "Privacy mode" };
            ui.add(egui::Label::new(RichText::new(heading).size(t.font_small).color(t.form_dim)));
            ui.horizontal_wrapped(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                for option in PrivacyModeOption::ALL {
                    let allowed_by_plan = (!view.plan_locked_sovereign || option == PrivacyModeOption::EuSovereign)
                        && (view.allowed_modes.is_empty() || view.allowed_modes.iter().any(|m| m == option.wire()));
                    let active = if view.locked_sovereign || view.plan_locked_sovereign {
                        option == PrivacyModeOption::EuSovereign
                    } else {
                        option == view.privacy_mode
                    };
                    let enabled = !view.locked_sovereign && allowed_by_plan;
                    let style = match (enabled, active) {
                        (false, _) => Button::Enabled(false),
                        (true, true) => Button::SmallSelected,
                        (true, false) => Button::Small,
                    };
                    let resp = button(ui, option.label(), style);
                    let resp = if view.locked_sovereign {
                        resp.on_disabled_hover_text("Locked to EU Sovereign by Hub project policy.")
                    } else if !allowed_by_plan {
                        resp.on_disabled_hover_text("Requires Personal or Team — manage on hub.sparksmith.io")
                    } else {
                        resp
                    };
                    if enabled && !active && resp.clicked() {
                        action = Some(MissionHeaderAction::SelectPrivacyMode(option));
                    }
                }
            });
            if plan_restricted && !view.locked_sovereign {
                ui.horizontal_wrapped(|ui| {
                    ui.add(egui::Label::new(RichText::new("Requires Personal or Team — manage on").size(t.font_small).color(t.form_dim)));
                    ui.hyperlink_to(RichText::new("hub.sparksmith.io").size(t.font_small), "https://hub.sparksmith.io/account");
                });
            }
        }
    });
    action
}

/// One numbered stage card (`01`..`06`) rendered by [`mission_stage_stack`] in
/// the calm, high-signal visual language of `sparksmith.io`.
#[derive(Clone, Copy, Debug)]
pub struct MissionStageCard<'a> {
    /// Two-digit monospace index (`"01"`..`"06"`).
    pub index: &'a str,
    /// Stage title (`"Architecture & BOM"`, `"Multilayer Floorplan"`, etc.).
    pub title: &'a str,
    /// Crisp 1-line engineering readout (`"34/34 nets routed · 0 DRC"`).
    pub summary: &'a str,
    /// Right-aligned soft status pill (`"Approved"`, `"0 ERC"`, `"3 locked"`, etc.).
    pub badge: &'a str,
    pub status: MissionStepStatus,
}

/// Render the calm, numbered `01..06` stage card stack matching `sparksmith.io`'s
/// guided board workflow cards: monospace index on the left, bold title + muted
/// 1-line engineering readout in the middle, theme-aware status chip on the
/// right, generous inner padding, and zero horizontal clipping.
pub fn mission_stage_stack(ui: &mut Ui, stages: &[MissionStageCard<'_>]) {
    if stages.is_empty() {
        return;
    }
    let t = Tokens::get();
    let outer_w = dimension(ui.available_width());
    ui.vertical(|ui| {
        ui.set_width(outer_w);
        ui.set_max_width(outer_w);
        ui.spacing_mut().item_spacing.y = t.space_6;
        for stage in stages {
            let state = stage.status.step_state();
            let row_tone = match state {
                StepState::Running => CardRowTone::Accent,
                StepState::Check => CardRowTone::Warning,
                _ => CardRowTone::Neutral,
            };
            let _ = chat_cards::card_row(ui, row_tone, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_8;
                    ui.add(
                        egui::Label::new(RichText::new(stage.index).font(egui::FontId::monospace(t.font_small)).color(t.form_dim)).selectable(false),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !stage.badge.is_empty() {
                            let _ = chat_cards::chip(ui, stage.badge, state.tone());
                        }
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.spacing_mut().item_spacing.y = t.space_2;
                            ui.add(
                                egui::Label::new(RichText::new(stage.title).font(type_face::semibold(t.font_button)).color(t.form_ink)).truncate(),
                            );
                            if !stage.summary.is_empty() {
                                ui.add(egui::Label::new(RichText::new(stage.summary).size(t.font_small).color(t.form_dim)).wrap());
                            }
                        });
                    });
                });
            });
        }
    });
}

/// Kind of mechanical anchor in [`anchor_lock_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorKind {
    Connector,
    MountingHole,
    BoardEdge,
    Keepout,
}

impl AnchorKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Connector => "Connector",
            Self::MountingHole => "Mounting hole",
            Self::BoardEdge => "Board edge",
            Self::Keepout => "Keepout",
        }
    }
}

/// One candidate mechanical anchor listed in [`anchor_lock_card`].
#[derive(Clone, Copy, Debug)]
pub struct AnchorRow<'a> {
    pub id: &'a str,
    pub label: &'a str,
    pub kind: AnchorKind,
    pub detail: &'a str,
    pub already_locked: bool,
}

/// Borrowed view for [`anchor_lock_card`].
#[derive(Clone, Copy, Debug)]
pub struct AnchorLockView<'a> {
    pub title: &'a str,
    pub summary: &'a str,
    pub anchors: &'a [AnchorRow<'a>],
    /// Present once the checkpoint has been completed; renders compact read-only card.
    pub status_note: Option<&'a str>,
}

/// User action emitted by [`anchor_lock_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorLockAction {
    LockSelected,
    Skip,
}

/// Interactive Mechanical Anchor & Lock checkpoint card: lists connectors,
/// mounting holes, and fixed board edges with toggle checkboxes and a one-click
/// **"Lock selected & continue"** action (emitting `layout.lock_objects` +
/// `plan.edge_lock` intents).
pub fn anchor_lock_card(ui: &mut Ui, id: egui::Id, view: &AnchorLockView<'_>, selected: &mut Vec<String>, active: bool) -> Option<AnchorLockAction> {
    anchor_lock_card_expandable(ui, id, view, selected, active, false).0
}

/// Expandable variant of [`anchor_lock_card`] with a top-right Expand (`⤢`) button while active.
pub fn anchor_lock_card_expandable(
    ui: &mut Ui,
    id: egui::Id,
    view: &AnchorLockView<'_>,
    selected: &mut Vec<String>,
    active: bool,
    allow_expand: bool,
) -> (Option<AnchorLockAction>, bool) {
    let variant = if view.status_note.is_some() { CardVariant::Plain } else { CardVariant::Decision };
    let show_expand = allow_expand && view.status_note.is_none();
    chat_cards::card_with_expand(ui, variant, view.title, "Anchor Lock", show_expand, |ui| anchor_lock_body(ui, id, view, selected, active, false))
}

/// Body of [`anchor_lock_card`], shared by the inline card and the expanded desktop window.
pub fn anchor_lock_body(
    ui: &mut Ui,
    id: egui::Id,
    view: &AnchorLockView<'_>,
    selected: &mut Vec<String>,
    active: bool,
    wide: bool,
) -> Option<AnchorLockAction> {
    let t = Tokens::get();
    if let Some(status) = view.status_note {
        if !view.summary.is_empty() {
            chat_cards::note(ui, view.summary);
        }
        chat_cards::line(ui, status);
        return None;
    }
    if !view.summary.is_empty() {
        chat_cards::note(ui, view.summary);
    }
    if view.anchors.is_empty() {
        chat_cards::note(ui, "No unpinned mechanical anchors detected.");
    } else {
        let max_rows = if wide { 16usize } else { 8usize };
        let mut draw_rows = |ui: &mut Ui| {
            for anchor in view.anchors {
                let mut checked = selected.iter().any(|s| s == anchor.id);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_6;
                    let title = if anchor.already_locked { format!("{} (locked)", anchor.label) } else { anchor.label.to_owned() };
                    if checkbox(ui, &title, &mut checked).changed() {
                        if checked {
                            if !selected.iter().any(|s| s == anchor.id) {
                                selected.push(anchor.id.to_owned());
                            }
                        } else {
                            selected.retain(|s| s != anchor.id);
                        }
                    }
                    let kind_tag = match anchor.kind {
                        AnchorKind::Connector => "Connector",
                        AnchorKind::MountingHole => "Mounting hole",
                        AnchorKind::BoardEdge => "Edge",
                        AnchorKind::Keepout => "Keepout",
                    };
                    let detail = anchor.detail.trim();
                    let suffix = if detail.is_empty()
                        || detail.eq_ignore_ascii_case(kind_tag)
                        || detail.eq_ignore_ascii_case("board connector")
                        || detail.eq_ignore_ascii_case("floorplan outline edge")
                    {
                        format!("·  {kind_tag}")
                    } else {
                        format!("{detail}  ·  {kind_tag}")
                    };
                    ui.add(egui::Label::new(RichText::new(suffix).size(t.font_small).color(t.form_dim)).truncate());
                });
            }
        };
        if view.anchors.len() > max_rows {
            let height = max_rows as f32 * (t.form_checkbox_height + t.space_4);
            egui::ScrollArea::vertical().id_salt(id.with("anchors")).max_height(height).auto_shrink([false, true]).show(ui, draw_rows);
        } else {
            draw_rows(ui);
        }
    }
    let can_lock = view.anchors.is_empty() || !selected.is_empty();
    let why_not = if can_lock { "" } else { "Select at least one anchor to lock" };
    let buttons = [FooterButton::new("Skip"), FooterButton::primary("Lock selected & continue").unless(why_not)];
    let key = chat_cards::card_key(ui, active && !wide);
    match (chat_cards::footer(ui, &buttons), key) {
        (Some(1), _) | (None, Some(CardKey::Accept)) if can_lock => Some(AnchorLockAction::LockSelected),
        (Some(0), _) | (None, Some(CardKey::Decline)) => Some(AnchorLockAction::Skip),
        _ => None,
    }
}

/// One scored `L5` placement option (Option A / B / C) in [`placement_picker_card`].
#[derive(Clone, Copy, Debug)]
pub struct PlacementOptionView<'a> {
    /// Short identifier ("Option A", "Option B", "Option C").
    pub label: &'a str,
    /// Human title ("Compact power", "Thermal spread", etc.).
    pub title: &'a str,
    /// Half-perimeter wirelength in mm.
    pub hpwl_mm: f64,
    /// Airwire crossing count.
    pub airwire_crossings: u32,
    /// `L4` routability estimate (0..=100).
    pub routability_pct: u8,
    /// Count of `plan.notes` rows reading `short`.
    pub plan_notes_short: u32,
    /// Badge summary for `plan.notes` (e.g. "0 short", "2 short").
    pub plan_notes_label: &'a str,
    /// Concise engineering rationale.
    pub rationale: &'a str,
    pub recommended: bool,
}

/// Borrowed view for [`placement_picker_card`].
#[derive(Clone, Copy, Debug)]
pub struct PlacementPickerView<'a> {
    pub title: &'a str,
    pub summary: &'a str,
    pub options: &'a [PlacementOptionView<'a>],
    /// Present once an option has been applied; renders compact read-only card.
    pub status_note: Option<&'a str>,
}

/// User action emitted by [`placement_picker_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementPickerAction {
    /// Apply the candidate placement at this index (`0` = Option A, etc.).
    Apply(usize),
}

/// 3-option scored `L5` Placement & Floorplan picker (Option A/B/C):
/// shows HPWL, airwire crossings, `L4` routability %, `plan.notes` badge,
/// rationale, live hover preview index, and **"Apply Option A/B/C"** buttons.
pub fn placement_picker_card(ui: &mut Ui, view: &PlacementPickerView<'_>, active: bool) -> (Option<PlacementPickerAction>, Option<usize>) {
    let ((action, hovered), _) = placement_picker_card_expandable(ui, view, active, false);
    (action, hovered)
}

/// Expandable variant of [`placement_picker_card`] with a top-right Expand (`⤢`) button while active.
pub fn placement_picker_card_expandable(
    ui: &mut Ui,
    view: &PlacementPickerView<'_>,
    _active: bool,
    allow_expand: bool,
) -> ((Option<PlacementPickerAction>, Option<usize>), bool) {
    let variant = if view.status_note.is_some() { CardVariant::Plain } else { CardVariant::Decision };
    let show_expand = allow_expand && view.status_note.is_none();
    chat_cards::card_with_expand(ui, variant, view.title, "Placement Picker", show_expand, |ui| placement_picker_body(ui, view, false))
}

/// Body of [`placement_picker_card`], rendering candidates side-by-side when `wide` has room.
pub fn placement_picker_body(ui: &mut Ui, view: &PlacementPickerView<'_>, wide: bool) -> (Option<PlacementPickerAction>, Option<usize>) {
    let t = Tokens::get();
    let mut action = None;
    let mut hovered = None;
    if let Some(status) = view.status_note {
        if !view.summary.is_empty() {
            chat_cards::note(ui, view.summary);
        }
        chat_cards::line(ui, status);
        return (None, None);
    }
    if !view.summary.is_empty() {
        chat_cards::note(ui, view.summary);
    }
    let mut draw_option = |ui: &mut Ui, index: usize, opt: &PlacementOptionView<'_>| {
        let row_tone = if opt.recommended { CardRowTone::Accent } else { CardRowTone::Neutral };
        let scoped = chat_cards::card_row(ui, row_tone, |ui| {
            ui.spacing_mut().item_spacing.y = t.space_4;
            let heading = if opt.title.is_empty() { opt.label.to_owned() } else { format!("{} · {}", opt.label, opt.title) };
            ui.add(egui::Label::new(RichText::new(heading).font(type_face::semibold(t.font_label)).color(t.form_ink)).wrap());
            ui.horizontal_wrapped(|ui| {
                if opt.recommended {
                    let _ = chat_cards::chip(ui, "Recommended", ChipTone::Accent);
                }
                let notes_tone = if opt.plan_notes_short == 0 { ChipTone::Success } else { ChipTone::Warning };
                let notes_val =
                    if opt.plan_notes_label.is_empty() { format!("{} short", opt.plan_notes_short) } else { opt.plan_notes_label.to_owned() };
                let _ = chat_cards::metric_chip(ui, "plan.notes:", &notes_val, notes_tone);
            });
            let metrics_line = format!("HPWL {:.1} mm · {} crossings · {}% routable", opt.hpwl_mm, opt.airwire_crossings, opt.routability_pct);
            chat_cards::line(ui, &metrics_line);
            if !opt.rationale.is_empty() {
                chat_cards::note(ui, opt.rationale);
            }
            let btn_label = format!("Apply {}", opt.label);
            let style = if opt.recommended { Button::Primary } else { Button::Normal };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                if button(ui, &btn_label, style).clicked() {
                    action = Some(PlacementPickerAction::Apply(index));
                }
            });
        });
        if ui.rect_contains_pointer(scoped.response.rect) {
            hovered = Some(index);
        }
    };
    let avail = dimension(ui.available_width());
    if wide && view.options.len() >= 2 && avail >= 560.0 {
        let cols = view.options.len().min(3);
        let gap = t.space_8;
        let col_w = dimension((avail - gap * (cols as f32 - 1.0)) / cols as f32);
        for chunk_start in (0..view.options.len()).step_by(cols) {
            let chunk_end = (chunk_start + cols).min(view.options.len());
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for (offset, opt) in view.options[chunk_start..chunk_end].iter().enumerate() {
                    let index = chunk_start + offset;
                    ui.allocate_ui(vec2(col_w, 0.0), |ui| {
                        ui.set_width(col_w);
                        ui.set_max_width(col_w);
                        draw_option(ui, index, opt);
                    });
                }
            });
        }
    } else {
        for (index, opt) in view.options.iter().enumerate() {
            draw_option(ui, index, opt);
        }
    }
    (action, hovered)
}

/// One exact `A9` minimal UNSAT conflict core surfaced by `RouteDiagnostics`.
#[derive(Clone, Copy, Debug)]
pub struct ConflictCoreRow<'a> {
    pub id: &'a str,
    pub nets: &'a str,
    pub region: &'a str,
    pub detail: &'a str,
}

/// Borrowed view for [`autoroute_repair_card`].
#[derive(Clone, Copy, Debug)]
pub struct AutorouteRepairView<'a> {
    pub title: &'a str,
    pub open_nets: u32,
    pub portal_overflows: u32,
    pub return_path_breaks: u32,
    pub drc_errors: u32,
    pub conflict_cores: &'a [ConflictCoreRow<'a>],
    /// Summary of the staged repair proposal when ready.
    pub repair_summary: Option<&'a str>,
    /// True once a proposal is ready for one-click `plan.decide`.
    pub can_apply_repair: bool,
    /// When `Some(reason)`, disables the opt-in "Report Stuck Route…" action
    /// (e.g. `eu-sovereign` or NDA project lock is active).
    pub report_stuck_route_blocked: Option<&'a str>,
    pub status_note: Option<&'a str>,
}

/// User action emitted by [`autoroute_repair_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutorouteRepairAction {
    SuggestFixes,
    ApplyRepair,
    ReportStuckRoute,
}

/// Live autoroute/repair card surfacing `RouteDiagnostics` (open nets, portal
/// overflows, return-path breaks, exact `A9` minimal UNSAT conflict cores) with
/// one-click **"Suggest fixes"** (`plan.suggest`) and **"Apply repair"**
/// (`plan.decide`).
pub fn autoroute_repair_card(ui: &mut Ui, view: &AutorouteRepairView<'_>, active: bool) -> Option<AutorouteRepairAction> {
    autoroute_repair_card_expandable(ui, view, active, false).0
}

/// Expandable variant of [`autoroute_repair_card`] with a top-right Expand (`⤢`) button while active.
pub fn autoroute_repair_card_expandable(
    ui: &mut Ui,
    view: &AutorouteRepairView<'_>,
    active: bool,
    allow_expand: bool,
) -> (Option<AutorouteRepairAction>, bool) {
    let variant = if view.status_note.is_some() { CardVariant::Plain } else { CardVariant::Decision };
    let show_expand = allow_expand && view.status_note.is_none();
    chat_cards::card_with_expand(ui, variant, view.title, "Route Diagnostics", show_expand, |ui| autoroute_repair_body(ui, view, active, false))
}

/// Body of [`autoroute_repair_card`], shared by the inline card and expanded desktop window.
pub fn autoroute_repair_body(ui: &mut Ui, view: &AutorouteRepairView<'_>, active: bool, wide: bool) -> Option<AutorouteRepairAction> {
    let t = Tokens::get();
    if let Some(status) = view.status_note {
        chat_cards::line(ui, status);
        return None;
    }
    let ok_tone = |ok: bool| if ok { ChipTone::Success } else { ChipTone::Warning };
    if wide {
        ui.horizontal_wrapped(|ui| {
            let _ = chat_cards::metric_chip(ui, &view.open_nets.to_string(), "open nets", ok_tone(view.open_nets == 0));
            let _ = chat_cards::metric_chip(ui, &view.portal_overflows.to_string(), "portal overflows", ok_tone(view.portal_overflows == 0));
            let _ = chat_cards::metric_chip(ui, &view.return_path_breaks.to_string(), "return breaks", ok_tone(view.return_path_breaks == 0));
            let _ = chat_cards::metric_chip(ui, &view.drc_errors.to_string(), "DRC errors", ok_tone(view.drc_errors == 0));
        });
    } else {
        ui.horizontal(|ui| {
            let _ = chat_cards::metric_chip(ui, &view.open_nets.to_string(), "open nets", ok_tone(view.open_nets == 0));
            let _ = chat_cards::metric_chip(ui, &view.portal_overflows.to_string(), "portal overflows", ok_tone(view.portal_overflows == 0));
        });
        ui.horizontal(|ui| {
            let _ = chat_cards::metric_chip(ui, &view.return_path_breaks.to_string(), "return breaks", ok_tone(view.return_path_breaks == 0));
            let _ = chat_cards::metric_chip(ui, &view.drc_errors.to_string(), "DRC errors", ok_tone(view.drc_errors == 0));
        });
    }
    if !view.conflict_cores.is_empty() {
        ui.add(egui::Label::new(RichText::new("Conflict cores (A9)").font(type_face::medium(t.font_small)).color(t.form_dim)));
        let cap = if wide { view.conflict_cores.len() } else { 6 };
        for core in view.conflict_cores.iter().take(cap) {
            let _ = chat_cards::card_row(ui, CardRowTone::Neutral, |ui| {
                let header = if core.region.is_empty() {
                    format!("{} · {}", core.id, core.nets)
                } else {
                    format!("{} · {} ({})", core.id, core.nets, core.region)
                };
                chat_cards::line(ui, &header);
                if !core.detail.is_empty() {
                    chat_cards::note(ui, core.detail);
                }
            });
        }
        if view.conflict_cores.len() > cap {
            chat_cards::note(ui, &format!("{} more conflict cores", view.conflict_cores.len() - cap));
        }
    } else if view.open_nets == 0 && view.portal_overflows == 0 && view.return_path_breaks == 0 && view.drc_errors == 0 {
        chat_cards::note(ui, "All routed nets pass diagnostics with zero open cuts.");
    }
    if let Some(repair) = view.repair_summary
        && !repair.is_empty()
    {
        chat_cards::note(ui, &format!("Staged repair: {repair}"));
    }
    let mut reported = false;
    let is_incomplete = view.open_nets > 0 || view.portal_overflows > 0 || !view.conflict_cores.is_empty();
    if is_incomplete {
        let blocked = view.report_stuck_route_blocked;
        let btn = crate::ui_kit::button(ui, "Report Stuck Route…", crate::ui_kit::Button::Enabled(blocked.is_none()));
        let resp = if let Some(why) = blocked {
            btn.on_disabled_hover_text(why)
        } else {
            btn.on_hover_text("Preview and optionally send anonymized board geometry (no net names or designators)")
        };
        if blocked.is_none() && resp.clicked() {
            reported = true;
        }
    }
    let apply_why = if view.can_apply_repair { "" } else { "Run Suggest fixes first to stage a repair proposal" };
    let buttons = [FooterButton::new("Suggest fixes"), FooterButton::primary("Apply repair").unless(apply_why)];
    let key = chat_cards::card_key(ui, active && !wide);
    if reported {
        return Some(AutorouteRepairAction::ReportStuckRoute);
    }
    match (chat_cards::footer(ui, &buttons), key) {
        (Some(1), _) | (None, Some(CardKey::Accept)) if view.can_apply_repair => Some(AutorouteRepairAction::ApplyRepair),
        (Some(0), _) => Some(AutorouteRepairAction::SuggestFixes),
        _ => None,
    }
}

/// Status of one visual self-critique item in [`visual_critique_fab_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CritiqueStatus {
    Pass,
    Warn,
    Fixable,
}

impl CritiqueStatus {
    const fn step_state(self) -> StepState {
        match self {
            Self::Pass => StepState::Done,
            Self::Warn => StepState::Check,
            Self::Fixable => StepState::Running,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Pass => "Pass",
            Self::Warn => "Warn",
            Self::Fixable => "Fixable",
        }
    }
}

/// One structured item of visual self-critique.
#[derive(Clone, Copy, Debug)]
pub struct CritiqueItemRow<'a> {
    pub status: CritiqueStatus,
    pub title: &'a str,
    pub detail: &'a str,
}

/// Embedded snapshot image from `view.render_snapshot`.
#[derive(Clone, Copy, Debug)]
pub struct SnapshotPreview {
    pub texture: egui::TextureId,
    pub width: u32,
    pub height: u32,
}

/// Borrowed view for [`visual_critique_fab_card`].
#[derive(Clone, Copy, Debug)]
pub struct VisualCritiqueFabView<'a> {
    pub title: &'a str,
    pub snapshot: Option<SnapshotPreview>,
    pub snapshot_caption: &'a str,
    pub items: &'a [CritiqueItemRow<'a>],
    pub fab_summary: &'a str,
    pub blocking_count: u32,
    pub status_note: Option<&'a str>,
}

/// User action emitted by [`visual_critique_fab_card`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualCritiqueFabAction {
    RefreshSnapshot,
    GenerateFab,
}

/// Embedded snapshot preview (`view.render_snapshot`), structured visual
/// self-critique checklist items (pass/warn/fixable), and one-click
/// **"Generate Fab / ODB++ / Panel"** CTA.
pub fn visual_critique_fab_card(ui: &mut Ui, view: &VisualCritiqueFabView<'_>, active: bool) -> Option<VisualCritiqueFabAction> {
    let t = Tokens::get();
    let variant = if view.status_note.is_some() { CardVariant::Plain } else { CardVariant::Decision };
    chat_cards::card_with_variant(ui, variant, view.title, "Visual Critique & Fab", |ui| {
        if let Some(status) = view.status_note {
            chat_cards::line(ui, status);
            return None;
        }
        if let Some(preview) = view.snapshot
            && preview.width > 0
            && preview.height > 0
        {
            let _ = chat_cards::card_row(ui, CardRowTone::Neutral, |ui| {
                let max_w = dimension(ui.available_width());
                let aspect = (preview.height as f32) / (preview.width as f32);
                let draw_w = max_w.min(preview.width as f32);
                let draw_h = (draw_w * aspect).clamp(48.0, 220.0);
                ui.add(egui::Image::new(egui::load::SizedTexture::new(preview.texture, vec2(draw_w, draw_h))));
                if !view.snapshot_caption.is_empty() {
                    chat_cards::note(ui, view.snapshot_caption);
                }
            });
        } else if !view.snapshot_caption.is_empty() {
            chat_cards::note(ui, view.snapshot_caption);
        }

        for item in view.items {
            ui.horizontal(|ui| {
                let state = item.status.step_state();
                let _ = chat_cards::render_step_mark(ui, state);
                ui.add(egui::Label::new(RichText::new(item.title).font(type_face::medium(t.font_label)).color(t.form_ink)));
                let _ = chat_cards::chip(ui, item.status.label(), state.tone());
            });
            if !item.detail.is_empty() {
                chat_cards::note(ui, item.detail);
            }
        }

        if !view.fab_summary.is_empty() {
            chat_cards::line(ui, view.fab_summary);
        }

        let fab_why = if view.blocking_count > 0 { "Resolve blocking findings before generating fabrication outputs" } else { "" };
        let buttons = [FooterButton::new("Re-render snapshot"), FooterButton::primary("Generate Fab / ODB++ / Panel").unless(fab_why)];
        let key = chat_cards::card_key(ui, active);
        match (chat_cards::footer(ui, &buttons), key) {
            (Some(1), _) | (None, Some(CardKey::Accept)) if view.blocking_count == 0 => Some(VisualCritiqueFabAction::GenerateFab),
            (Some(0), _) => Some(VisualCritiqueFabAction::RefreshSnapshot),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::accesskit::{NodeId, Role, TreeUpdate};
    use std::cell::Cell;
    use std::collections::HashMap;

    const SIZES: [egui::Vec2; 2] = [egui::vec2(1024.0, 640.0), egui::vec2(1920.0, 1080.0)];
    const COLUMNS: [f32; 2] = [300.0, 560.0];

    #[derive(Clone, Debug)]
    struct Node {
        role: Role,
        name: String,
        rect: egui::Rect,
        disabled: bool,
    }

    struct Harness {
        ctx: egui::Context,
        size: egui::Vec2,
        column: f32,
        time: f64,
        nodes: Vec<Node>,
    }

    impl Harness {
        fn new(size: egui::Vec2, column: f32) -> Self {
            let ctx = egui::Context::default();
            crate::fonts::setup_bundled_fonts(&ctx);
            Self { ctx, size, column, time: 0.0, nodes: Vec::new() }
        }

        fn frame(&mut self, events: Vec<egui::Event>, draw: &mut dyn FnMut(&mut Ui)) {
            self.time += 0.25;
            self.ctx.enable_accesskit();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let column = egui::Rect::from_min_max(egui::pos2(self.size.x - self.column, 0.0), egui::pos2(self.size.x, self.size.y));
            let mut out = crate::test_frame::run(&self.ctx, input, |ui| {
                ui.scope_builder(egui::UiBuilder::new().max_rect(column.shrink(8.0)), |ui| draw(ui));
            });
            if let Some(update) = out.platform_output.accesskit_update.take() {
                self.nodes = collect_nodes(&update);
            }
        }

        fn settle(&mut self, draw: &mut dyn FnMut(&mut Ui)) {
            for _ in 0..3 {
                self.frame(vec![], draw);
            }
        }

        fn find(&self, role: Role, name: &str) -> Node {
            let found: Vec<&Node> = self.nodes.iter().filter(|n| n.role == role && n.name == name).collect();
            assert_eq!(found.len(), 1, "expected one {role:?} {name:?} in {:#?}", self.names());
            found[0].clone()
        }

        fn names(&self) -> Vec<(Role, String)> {
            self.nodes.iter().filter(|n| !n.name.is_empty()).map(|n| (n.role, n.name.clone())).collect()
        }

        fn click(&mut self, role: Role, name: &str, draw: &mut dyn FnMut(&mut Ui)) {
            let node = self.find(role, name);
            assert!(!node.disabled, "{name} is disabled");
            let at = node.rect.center();
            self.frame(vec![egui::Event::PointerMoved(at)], draw);
            for pressed in [true, false] {
                self.frame(
                    vec![egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE }],
                    draw,
                );
            }
        }

        fn buttons_fit(&self) {
            let window = egui::Rect::from_min_size(egui::Pos2::ZERO, self.size);
            let left = self.size.x - self.column;
            let buttons: Vec<&Node> = self.nodes.iter().filter(|n| n.role == Role::Button && !n.name.is_empty()).collect();
            assert!(!buttons.is_empty(), "no buttons in {:#?}", self.names());
            for b in &buttons {
                assert!(window.contains_rect(b.rect), "{} at {:?} leaves window {:?}", b.name, b.rect, self.size);
                assert!(b.rect.left() >= left - 0.5, "{} at {:?} leaves column at {left}", b.name, b.rect);
            }
            for (i, a) in buttons.iter().enumerate() {
                for b in &buttons[i + 1..] {
                    assert!(!a.rect.shrink(0.5).intersects(b.rect.shrink(0.5)), "{} and {} overlap", a.name, b.name);
                }
            }
        }
    }

    fn collect_nodes(update: &TreeUpdate) -> Vec<Node> {
        let index: HashMap<NodeId, usize> = update.nodes.iter().enumerate().map(|(i, (id, _))| (*id, i)).collect();
        let own = |node: &egui::accesskit::Node| -> Option<String> {
            node.label().or_else(|| (node.role() == Role::Label).then(|| node.value()).flatten()).map(str::to_owned)
        };
        update
            .nodes
            .iter()
            .map(|(_, node)| {
                let name = own(node)
                    .or_else(|| {
                        let names: Vec<String> =
                            node.labelled_by().iter().filter_map(|id| index.get(id)).filter_map(|i| own(&update.nodes[*i].1)).collect();
                        (!names.is_empty()).then(|| names.join(" "))
                    })
                    .unwrap_or_default();
                let rect = node.bounds().map_or(egui::Rect::NOTHING, |b| {
                    egui::Rect::from_min_max(egui::pos2(b.x0 as f32, b.y0 as f32), egui::pos2(b.x1 as f32, b.y1 as f32))
                });
                Node { role: node.role(), name, rect, disabled: node.is_disabled() }
            })
            .collect()
    }

    #[test]
    fn mission_header_hides_telemetry_offline_and_supports_privacy_modes() {
        let steps = [
            MissionStepView { id: "req", title: "Requirements", status: MissionStepStatus::Done },
            MissionStepView { id: "sch", title: "Schematic", status: MissionStepStatus::Done },
            MissionStepView { id: "fp", title: "Floorplan", status: MissionStepStatus::Active },
            MissionStepView { id: "place", title: "Placement", status: MissionStepStatus::Pending },
            MissionStepView { id: "route", title: "Routing", status: MissionStepStatus::Pending },
            MissionStepView { id: "fab", title: "Fab", status: MissionStepStatus::Pending },
        ];
        // Offline / BYO: no telemetry pills, no privacy buttons.
        let mut h = Harness::new(SIZES[0], COLUMNS[0]);
        let mut draw_offline = |ui: &mut Ui| {
            let view = MissionHeaderView {
                phase_label: "Floorplan",
                steps: &steps,
                telemetry: None,
                connected_relay: false,
                privacy_mode: PrivacyModeOption::EuHybrid,
                locked_sovereign: false,
                plan_locked_sovereign: false,
                allowed_modes: &[],
            };
            let _ = mission_header_bar(ui, &view);
        };
        h.settle(&mut draw_offline);
        assert!(h.nodes.iter().any(|n| n.name == "Floorplan"));
        assert!(h.nodes.iter().any(|n| n.name == "2/6 steps"));
        assert!(!h.nodes.iter().any(|n| n.name.contains("Cache")));
        assert!(!h.nodes.iter().any(|n| n.role == Role::Button));

        // Connected to ai.sparksmith.io: shows public mode pill & clickable privacy selector.
        let got = Cell::new(None);
        let mut draw_online = |ui: &mut Ui| {
            let view = MissionHeaderView {
                phase_label: "Routing",
                steps: &steps,
                telemetry: Some(RelayTelemetryView { mode: Some("eu-hybrid"), phase: Some("routing") }),
                connected_relay: true,
                privacy_mode: PrivacyModeOption::EuHybrid,
                locked_sovereign: false,
                plan_locked_sovereign: false,
                allowed_modes: &[],
            };
            if let Some(a) = mission_header_bar(ui, &view) {
                got.set(Some(a));
            }
        };
        h.settle(&mut draw_online);
        h.buttons_fit();
        assert!(h.nodes.iter().any(|n| n.name == "EU Hybrid"));
        h.click(Role::Button, "EU Sovereign", &mut draw_online);
        assert_eq!(got.take(), Some(MissionHeaderAction::SelectPrivacyMode(PrivacyModeOption::EuSovereign)));

        // Locked sovereign disables privacy mode buttons.
        let mut draw_locked = |ui: &mut Ui| {
            let view = MissionHeaderView {
                phase_label: "Routing",
                steps: &steps,
                telemetry: Some(RelayTelemetryView { mode: Some("eu-sovereign"), ..RelayTelemetryView::default() }),
                connected_relay: true,
                privacy_mode: PrivacyModeOption::EuSovereign,
                locked_sovereign: true,
                plan_locked_sovereign: false,
                allowed_modes: &[],
            };
            let _ = mission_header_bar(ui, &view);
        };
        h.settle(&mut draw_locked);
        assert!(h.find(Role::Button, "Frontier").disabled);
        assert!(h.find(Role::Button, "EU Hybrid").disabled);
    }

    #[test]
    fn mission_stage_stack_renders_numbered_cards_within_column_bounds() {
        let stages = [
            MissionStageCard {
                index: "01",
                title: "Architecture & BOM",
                summary: "ESP32-S31 + USB-C · 4-layer stackup",
                badge: "Approved",
                status: MissionStepStatus::Done,
            },
            MissionStageCard {
                index: "02",
                title: "Schematic & Buses",
                summary: "SPI1 harness, 45° bus entries · 0 ERC",
                badge: "0 ERC",
                status: MissionStepStatus::Done,
            },
            MissionStageCard {
                index: "03",
                title: "Multilayer Floorplan",
                summary: "USB-C & mounting holes locked",
                badge: "Active",
                status: MissionStepStatus::Active,
            },
        ];
        let mut h = Harness::new(SIZES[0], COLUMNS[0]);
        let mut draw = |ui: &mut Ui| {
            mission_stage_stack(ui, &stages);
        };
        h.settle(&mut draw);
        assert!(h.nodes.iter().any(|n| n.name == "01"));
        assert!(h.nodes.iter().any(|n| n.name == "Architecture & BOM"));
        assert!(h.nodes.iter().any(|n| n.name == "Approved"));
        assert!(h.nodes.iter().any(|n| n.name == "03"));
        assert!(h.nodes.iter().any(|n| n.name == "Multilayer Floorplan"));
    }

    #[test]
    fn anchor_lock_card_toggles_and_locks_selected_across_sizes() {
        let anchors = [
            AnchorRow { id: "J1", label: "J1 · USB-C", kind: AnchorKind::Connector, detail: "Bottom edge, centered", already_locked: false },
            AnchorRow {
                id: "H1",
                label: "H1 · M3 Mounting",
                kind: AnchorKind::MountingHole,
                detail: "Top-left corner (4, 4 mm)",
                already_locked: false,
            },
        ];
        for size in SIZES {
            for column in COLUMNS {
                let mut h = Harness::new(size, column);
                let mut selected = vec!["J1".to_owned()];
                let got = Cell::new(None);
                let mut draw = |ui: &mut Ui| {
                    let view = AnchorLockView {
                        title: "Lock mechanical anchors",
                        summary: "Confirm fixed connectors and holes before placement.",
                        anchors: &anchors,
                        status_note: None,
                    };
                    if let Some(a) = anchor_lock_card(ui, egui::Id::unique("anchor-test"), &view, &mut selected, true) {
                        got.set(Some(a));
                    }
                };
                h.settle(&mut draw);
                h.buttons_fit();
                h.click(Role::Button, "Lock selected & continue", &mut draw);
                assert_eq!(got.take(), Some(AnchorLockAction::LockSelected));
            }
        }
    }

    #[test]
    fn placement_picker_card_applies_options_and_reports_hover() {
        let options = [
            PlacementOptionView {
                label: "Option A",
                title: "Compact power",
                hpwl_mm: 142.5,
                airwire_crossings: 8,
                routability_pct: 97,
                plan_notes_short: 0,
                plan_notes_label: "0 short",
                rationale: "Shortens the switching loop and USB differential pair.",
                recommended: true,
            },
            PlacementOptionView {
                label: "Option B",
                title: "Thermal spread",
                hpwl_mm: 168.0,
                airwire_crossings: 14,
                routability_pct: 91,
                plan_notes_short: 1,
                plan_notes_label: "1 short",
                rationale: "Separates buck converter from analog front end.",
                recommended: false,
            },
            PlacementOptionView {
                label: "Option C",
                title: "Single-sided",
                hpwl_mm: 185.2,
                airwire_crossings: 19,
                routability_pct: 88,
                plan_notes_short: 2,
                plan_notes_label: "2 short",
                rationale: "Keeps all components on top side for single-pass reflow.",
                recommended: false,
            },
        ];
        let mut h = Harness::new(SIZES[0], COLUMNS[1]);
        let got = Cell::new(None);
        let hovered = Cell::new(None);
        let mut draw = |ui: &mut Ui| {
            let view = PlacementPickerView {
                title: "Choose a placement",
                summary: "Three scored candidates from the constraint placer.",
                options: &options,
                status_note: None,
            };
            let (action, hov) = placement_picker_card(ui, &view, true);
            if action.is_some() {
                got.set(action);
            }
            hovered.set(hov);
        };
        h.settle(&mut draw);
        h.buttons_fit();
        let opt_b = h.find(Role::Button, "Apply Option B");
        h.frame(vec![egui::Event::PointerMoved(opt_b.rect.center())], &mut draw);
        assert_eq!(hovered.get(), Some(1));
        h.click(Role::Button, "Apply Option B", &mut draw);
        assert_eq!(got.take(), Some(PlacementPickerAction::Apply(1)));
    }

    #[test]
    fn autoroute_repair_card_surfaces_conflict_cores_and_triggers_actions() {
        let cores = [ConflictCoreRow {
            id: "C1",
            nets: "USB_DP, USB_DM, VBUS",
            region: "Top · J1 neck",
            detail: "Portal capacity 2 < demand 3 under J1 keepout.",
        }];
        let mut h = Harness::new(SIZES[0], COLUMNS[0]);
        let got = Cell::new(None);
        let mut draw = |ui: &mut Ui| {
            let view = AutorouteRepairView {
                title: "Autoroute diagnostics",
                open_nets: 2,
                portal_overflows: 1,
                return_path_breaks: 1,
                drc_errors: 0,
                conflict_cores: &cores,
                repair_summary: Some("Widen USB corridor by 0.6 mm and rotate U2 90°"),
                can_apply_repair: true,
                report_stuck_route_blocked: None,
                status_note: None,
            };
            if let Some(a) = autoroute_repair_card(ui, &view, true) {
                got.set(Some(a));
            }
        };
        h.settle(&mut draw);
        h.buttons_fit();
        h.click(Role::Button, "Suggest fixes", &mut draw);
        assert_eq!(got.take(), Some(AutorouteRepairAction::SuggestFixes));
        h.click(Role::Button, "Apply repair", &mut draw);
        assert_eq!(got.take(), Some(AutorouteRepairAction::ApplyRepair));
        h.click(Role::Button, "Report Stuck Route…", &mut draw);
        assert_eq!(got.take(), Some(AutorouteRepairAction::ReportStuckRoute));
    }

    #[test]
    fn visual_critique_fab_card_renders_checklist_and_blocks_on_errors() {
        let items = [
            CritiqueItemRow { status: CritiqueStatus::Pass, title: "Silkscreen clearance", detail: "No legend overlaps exposed pads." },
            CritiqueItemRow { status: CritiqueStatus::Warn, title: "Thermal relief on U1", detail: "Check solderability of GND tab." },
            CritiqueItemRow { status: CritiqueStatus::Fixable, title: "Fiducials", detail: "Can add 3 global fiducials automatically." },
        ];
        let mut h = Harness::new(SIZES[0], COLUMNS[1]);
        let got = Cell::new(None);
        let mut draw = |ui: &mut Ui| {
            let view = VisualCritiqueFabView {
                title: "Visual critique & fabrication",
                snapshot: Some(SnapshotPreview { texture: egui::TextureId::Managed(0), width: 640, height: 360 }),
                snapshot_caption: "Top & 3D render · 640×360",
                items: &items,
                fab_summary: "4-layer FR4 · 2×2 panel · ODB++ v8.1 & Gerber X2",
                blocking_count: 0,
                status_note: None,
            };
            if let Some(a) = visual_critique_fab_card(ui, &view, true) {
                got.set(Some(a));
            }
        };
        h.settle(&mut draw);
        h.buttons_fit();
        h.click(Role::Button, "Generate Fab / ODB++ / Panel", &mut draw);
        assert_eq!(got.take(), Some(VisualCritiqueFabAction::GenerateFab));

        // Blocking issues disable the primary CTA.
        let mut draw_blocked = |ui: &mut Ui| {
            let view = VisualCritiqueFabView {
                title: "Visual critique & fabrication",
                snapshot: None,
                snapshot_caption: "No snapshot rendered yet",
                items: &items,
                fab_summary: "1 blocking DRC issue",
                blocking_count: 1,
                status_note: None,
            };
            let _ = visual_critique_fab_card(ui, &view, true);
        };
        h.settle(&mut draw_blocked);
        assert!(h.find(Role::Button, "Generate Fab / ODB++ / Panel").disabled);
    }
}
