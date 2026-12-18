//! The Resolve parts window: a table of the `library.resolve_groups` groups
//! of instances that share requirements and footprint, each resolved by one
//! manufacturer part with one `instance.assign_part` (one undo step), and
//! the `project.bom` lines. Why a group is unresolved comes from
//! `project.issues`, in core's words. Everything shown comes from those
//! three engine queries; the window only returns what the user chose.
//!
//! It is a `ui_kit::Window`, like Library sources (docs/sidebar-ia.md, D10),
//! so the sheet stays usable: Select on sheet keeps it open, and Choose…
//! opens the docked Choose part dialog beside it.
use crate::kit::severity::{Level, severity_glyph};
use crate::kit::{self, Tone};
use egui::{Sense, Ui, vec2};
use sparksmith_assist::supply::CachedSupplySource;
use sparksmith_automation::session::bom::verify_on_fork;
use sparksmith_core::bom::supply::{
    AlternateCandidate, AlternatesReport, BomSupplyLine, BomSupplyReport, Currency,
    DEFAULT_BUILD_QUANTITIES, LifecycleStatus, SupplyLookupResult, SupplyQuery, SupplySource,
    attach_candidate_offers, bom_supply_queries, compute_bom_supply, format_micros,
    sort_alternate_candidates,
};
use sparksmith_core::completeness::{
    BomLine, BomReport, PurchasingState, ResolveGroup, ResolveReport,
};
use sparksmith_core::diagnostics::ObjectRef;
use sparksmith_core::fields::{self, FieldValue, Requirement};
use sparksmith_core::issues::{IssueReport, IssueScope};
use sparksmith_core::updates::{Change, PartAction, PartResolution, Resolutions};
use sparksmith_core::{
    ComponentRef, Engine, FieldRef, Id, InstanceCommand, Operation, PartRef, Project, Query,
    QueryResult,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Designators a group title lists before summarising the rest.
const TITLE_DESIGNATORS: usize = 6;

/// The query text Choose… starts from without a group: every Part.
pub const ANY_PART: &str = "kind:part";

/// The window's widest and narrowest width, in card widths.
const MAX_CARDS: f32 = 2.6;
const MIN_CARDS: f32 = 1.5;

/// What the user chose in the window.
#[derive(Clone, Debug, PartialEq)]
pub enum ResolveAction {
    /// Open the Choose part dialog for these instances.
    Choose {
        query: String,
        instances: Vec<Id>,
    },
    /// Select this instance on the sheet; the window stays open.
    Select(Id),
    /// Author a new Part of `component` rated at the group's values.
    NewPart {
        component: ComponentRef,
        values: Vec<(FieldRef, FieldValue)>,
    },
    Close,
}

/// A query result at one document revision; an error keeps its message.
type Cached<T> = Option<(u64, Result<T, String>)>;

/// Verified alternate candidates shown inside the inline swap popover.
#[derive(Clone, Debug)]
struct AlternatesPopover {
    instances: Vec<Id>,
    designators: String,
    report: AlternatesReport,
}

pub struct ResolveParts {
    open: bool,
    /// Show only unresolved groups (the default), or every BOM line too.
    unresolved_only: bool,
    /// The row whose details show under the table.
    expanded: Option<usize>,
    groups: Cached<ResolveReport>,
    bom: Cached<BomReport>,
    /// Core's issues per group, in group order.
    issues: Cached<Vec<GroupIssues>>,
    /// Selected build quantity for cost rollup (`1`, `10`, `100`, `1000`).
    build_qty: u32,
    /// Optional host/BYO supply quote source (offline local-only when `None`).
    supply_source: Option<Arc<dyn SupplySource>>,
    /// Supply-chain status report for the current document revision.
    supply: Cached<BomSupplyReport>,
    /// Open "Find alternate" verified swap popover, if any.
    alternates: Option<AlternatesPopover>,
    /// Pending direct swap operation prepared by clicking Swap in the popover.
    pending_swap: Option<Operation>,
}

impl Default for ResolveParts {
    fn default() -> Self {
        Self {
            open: false,
            unresolved_only: true,
            expanded: Some(0),
            groups: None,
            bom: None,
            issues: None,
            build_qty: 1,
            supply_source: None,
            supply: None,
            alternates: None,
            pending_swap: None,
        }
    }
}

/// One table row: an unresolved group, or a resolved BOM line.
#[derive(Clone, Debug, PartialEq)]
pub struct TableRow {
    pub designators: String,
    pub component: String,
    pub values: String,
    pub footprint: String,
    /// The current Part, or "None".
    pub part: String,
    /// The state of the Part cell: the worst issue, To do without a Part,
    /// Ok when resolved.
    pub level: Level,
    /// Core's issue titles for the row's instances, most severe first.
    pub issues: Vec<(Level, String)>,
    pub instances: Vec<Id>,
    pub query: String,
    /// The component and values New Part… starts from; `None` for a
    /// resolved line.
    pub new_part: Option<(ComponentRef, Vec<(FieldRef, FieldValue)>)>,
}

impl TableRow {
    pub fn resolved(&self) -> bool {
        self.level == Level::Ok
    }

    /// Why the Part cell has its mark: the most severe issue, else that no
    /// part is chosen yet; nothing for a resolved line (E2E run 6, finding
    /// 6: the red mark said nothing on hover).
    pub fn why(&self) -> String {
        match self.issues.first() {
            Some((_, title)) => match self.issues.len() {
                1 => title.clone(),
                n => format!("{title} · and {} more", n - 1),
            },
            None if self.resolved() => String::new(),
            None => "No part chosen yet".into(),
        }
    }
}

/// `library.resolve_groups`.
fn groups(engine: &Engine) -> Result<ResolveReport, String> {
    match engine.query(Query::ResolveGroups {}) {
        Ok(QueryResult::ResolveGroups(report)) => Ok(report),
        Ok(_) => Err("Unexpected answer from the engine".into()),
        Err(error) => Err(crate::refusal::shown_error(&error)),
    }
}

/// The text Choose… pre-fills for one instance: its group's query when it
/// is in one, otherwise every Part.
pub fn query_for(engine: &Engine, instance: Id) -> String {
    groups(engine)
        .ok()
        .and_then(|report| {
            report
                .groups
                .into_iter()
                .find(|g| g.instances.contains(&instance))
                .map(|g| g.query)
        })
        .unwrap_or_else(|| ANY_PART.into())
}

/// One `instance.assign_part`: one Part for all `instances`, or clear it.
pub fn assign(instances: Vec<Id>, part: Option<PartRef>) -> Operation {
    Operation::Instance(InstanceCommand::AssignPart { instances, part })
}

/// Update `instances` to the newer component revision `target` that `part`
/// is for, assigning the Part in the same reviewed update.
pub fn update_and_assign(instances: Vec<Id>, part: PartRef, target: ComponentRef) -> Change {
    Change::ComponentRevision {
        resolutions: Resolutions {
            parts: instances
                .iter()
                .map(|instance| PartResolution {
                    instance: *instance,
                    action: PartAction::Assign { part },
                })
                .collect(),
            ..Resolutions::default()
        },
        instances,
        target,
    }
}

/// The values a new Part for a group starts rated at.
pub fn requirement_values(requirements: &[Requirement]) -> Vec<(FieldRef, FieldValue)> {
    requirements
        .iter()
        .map(|r| (r.field, r.value.clone()))
        .collect()
}

/// The designators of a group, the first few then a count.
pub fn designator_summary(designators: &[String]) -> String {
    let shown = designators
        .iter()
        .take(TITLE_DESIGNATORS)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    match designators.len().checked_sub(TITLE_DESIGNATORS) {
        Some(rest) if rest > 0 => format!("{shown} +{rest}"),
        _ => shown,
    }
}

/// Whether an issue code is about purchasing: the Part chosen, or none.
fn purchasing_code(code: &str) -> bool {
    code.starts_with("part.") || code.starts_with("purchasing.")
}

/// Core's issue titles of one group, as glyph level and title.
pub type GroupIssues = Vec<(Level, String)>;

/// Core's purchasing issues of each group of instances, from one
/// `project.issues` query over the schematic (not one per group): a row
/// belongs to every group whose instance it names, most severe first as
/// the report orders them.
pub fn issues_by_group(engine: &Engine, groups: &[&[Id]]) -> Result<Vec<GroupIssues>, String> {
    let report: IssueReport = match engine.query(Query::Issues {
        scope: IssueScope::Area {
            area: sparksmith_core::issues::IssueArea::Schematic,
        },
    }) {
        Ok(QueryResult::Issues(report)) => report,
        Ok(_) => return Err("Unexpected answer from the engine".into()),
        Err(error) => return Err(crate::refusal::shown_error(&error)),
    };
    let rows: Vec<_> = report
        .rows
        .iter()
        .filter(|r| purchasing_code(&r.group.code))
        .collect();
    Ok(groups
        .iter()
        .map(|instances| {
            rows.iter()
                .filter(|r| {
                    // As the Selection scope does: an instance covers its
                    // pads, units, fields and terminals.
                    r.objects().any(|o| match o {
                        ObjectRef::Instance { id }
                        | ObjectRef::Pad { instance: id, .. }
                        | ObjectRef::Unit { instance: id, .. }
                        | ObjectRef::Property { instance: id, .. } => instances.contains(id),
                        ObjectRef::Terminal { endpoint } => instances.contains(&endpoint.instance),
                        _ => false,
                    })
                })
                .map(|r| (Level::from(r.severity), r.title.clone()))
                .collect()
        })
        .collect())
}

fn component_name(project: &Project, component: ComponentRef) -> String {
    project.library.component(component).map_or_else(
        || component.to_string(),
        |c| format!("{} · {}", c.meta.name, component.revision),
    )
}

fn footprint_name(project: &Project, footprint: Option<sparksmith_core::FootprintRef>) -> String {
    footprint.map_or_else(
        || "None".to_owned(),
        |f| {
            project
                .library
                .footprint(f)
                .map_or_else(|| f.to_string(), |p| p.meta.name.clone())
        },
    )
}

fn part_name(project: &Project, part: Option<PartRef>) -> String {
    match part {
        Some(r) => project.library.part(r).map_or_else(
            || r.to_string(),
            |p| {
                format!(
                    "{} {} · {}",
                    p.definition.manufacturer, p.definition.mpn, r.revision
                )
            },
        ),
        None => "None".to_owned(),
    }
}

fn group_row(project: &Project, group: &ResolveGroup, issues: GroupIssues) -> TableRow {
    let library = &project.library;
    let values = group
        .requirements
        .iter()
        .map(|r| {
            let kind = library
                .field_view(r.field)
                .and_then(|v| v.kind_body().cloned());
            fields::display(&r.value, &r.value_type, kind.as_ref())
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let part = group
        .instances
        .first()
        .and_then(|id| project.instance(*id))
        .and_then(|i| i.part);
    let level = issues
        .iter()
        .map(|(level, _)| *level)
        .min()
        .unwrap_or(Level::ToDo);
    TableRow {
        designators: designator_summary(&group.designators),
        component: component_name(project, group.component),
        values: if values.is_empty() {
            "None".into()
        } else {
            values
        },
        footprint: footprint_name(project, group.footprint),
        part: part_name(project, part),
        level,
        issues,
        instances: group.instances.clone(),
        query: group.query.clone(),
        new_part: Some((group.component, requirement_values(&group.requirements))),
    }
}

fn line_row(engine: &Engine, line: &BomLine) -> TableRow {
    let project = engine.project();
    let values = line
        .values
        .iter()
        .map(|v| v.text.clone())
        .collect::<Vec<_>>()
        .join(" · ");
    TableRow {
        designators: designator_summary(&line.designators),
        component: component_name(project, line.component),
        values: if values.is_empty() {
            "None".into()
        } else {
            values
        },
        footprint: footprint_name(project, line.footprint),
        part: part_name(project, line.part),
        level: Level::Ok,
        issues: Vec::new(),
        instances: line.instances.clone(),
        query: line
            .instances
            .first()
            .map_or_else(|| ANY_PART.into(), |id| query_for(engine, *id)),
        new_part: None,
    }
}

/// The table's rows: every unresolved group, then, unless
/// `unresolved_only`, each resolved BOM line. Nothing unresolved is ever
/// left out.
pub fn rows(
    engine: &Engine,
    groups: &ResolveReport,
    bom: Option<&BomReport>,
    issues: &[GroupIssues],
    unresolved_only: bool,
) -> Vec<TableRow> {
    let project = engine.project();
    let mut rows: Vec<TableRow> = groups
        .groups
        .iter()
        .enumerate()
        .map(|(i, g)| group_row(project, g, issues.get(i).cloned().unwrap_or_default()))
        .collect();
    if !unresolved_only && let Some(bom) = bom {
        rows.extend(
            bom.lines
                .iter()
                .filter(|l| l.state == PurchasingState::Resolved)
                .map(|l| line_row(engine, l)),
        );
    }
    rows
}

/// The window's first line: how many groups are unresolved, out of every
/// group and resolved line.
pub fn summary(groups: &ResolveReport, bom: Option<&BomReport>) -> String {
    let unresolved = groups.groups.len();
    let resolved = bom.map_or(0, |b| {
        b.lines
            .iter()
            .filter(|l| l.state == PurchasingState::Resolved)
            .count()
    });
    let total = unresolved + resolved;
    let noun = if total == 1 { "group" } else { "groups" };
    format!("{unresolved} of {total} {noun} unresolved")
}

/// The footer's BOM line.
pub fn bom_summary(bom: &BomReport) -> String {
    let lines = bom.lines.len();
    let noun = if lines == 1 { "line" } else { "lines" };
    format!("BOM: {lines} {noun} · {} unresolved", bom.unresolved)
}

/// The BOM as tab-separated text, one header row then one row per line,
/// for pasting into a spreadsheet.
pub fn bom_text(bom: &BomReport) -> String {
    let mut out = String::from("Quantity\tDesignators\tManufacturer\tMPN\tValues\tState\n");
    for line in &bom.lines {
        let values = line
            .values
            .iter()
            .map(|v| format!("{} {}", v.label, v.text))
            .collect::<Vec<_>>()
            .join(", ");
        let state = match line.state {
            PurchasingState::NoPart => "No part",
            PurchasingState::Unresolved => "Unresolved",
            PurchasingState::Resolved => "Resolved",
        };
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            line.quantity,
            line.designators.join(", "),
            line.manufacturer.as_deref().unwrap_or(""),
            line.mpn.as_deref().unwrap_or(""),
            values,
            state
        ));
    }
    out
}

/// The table's columns.
const COLUMNS: [kit::TableColumn<'static>; 7] = [
    kit::TableColumn {
        title: "Designators",
        weight: 1.1,
    },
    kit::TableColumn {
        title: "Component",
        weight: 1.2,
    },
    kit::TableColumn {
        title: "Values",
        weight: 1.2,
    },
    kit::TableColumn {
        title: "Footprint",
        weight: 0.9,
    },
    kit::TableColumn {
        title: "Part",
        weight: 1.4,
    },
    kit::TableColumn {
        title: "Supply",
        weight: 1.1,
    },
    kit::TableColumn {
        title: "",
        weight: 0.9,
    },
];

/// A severity glyph, then `text` clipped to the rest of the line. `why`,
/// when given, is the glyph's own hover: the reason for its severity.
fn glyph_line(ui: &mut Ui, level: Level, text: &str, why: &str) {
    let t = Tokens::get();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = t.space_4;
        let size = t.font_label;
        let (rect, glyph) = ui.allocate_exact_size(vec2(size, t.control_height), Sense::hover());
        severity_glyph(ui.painter(), rect.center(), size, level);
        if !why.is_empty() {
            glyph.on_hover_text(why);
        }
        kit::summary_row(ui, text, None);
    });
}

impl ResolveParts {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn open(&mut self) {
        self.open = true;
        self.expanded = Some(0);
    }

    pub fn close(&mut self) {
        self.open = false;
        self.alternates = None;
    }

    /// Install a [`SupplySource`] (e.g. `CachedSupplySource` or test mock) and
    /// invalidate the cached supply rollup so the next frame refreshes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set_supply_source(&mut self, source: Option<Arc<dyn SupplySource>>) {
        self.supply_source = source;
        self.supply = None;
    }

    /// Selected build quantity (`1`, `10`, `100`, or `1000`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub const fn build_qty(&self) -> u32 {
        self.build_qty
    }

    /// Direct `instance.assign_part` operation prepared by the verified swap
    /// popover, if any.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn take_swap_operation(&mut self) -> Option<Operation> {
        self.pending_swap.take()
    }

    fn refresh(&mut self, engine: &Engine) {
        let revision = engine.revision();
        if self.groups.as_ref().is_none_or(|(r, _)| *r != revision) {
            self.groups = Some((revision, groups(engine)));
        }
        if self.bom.as_ref().is_none_or(|(r, _)| *r != revision) {
            let bom = match engine.query(Query::Bom {}) {
                Ok(QueryResult::Bom(report)) => Ok(report),
                Ok(_) => Err("Unexpected answer from the engine".into()),
                Err(error) => Err(crate::refusal::shown_error(&error)),
            };
            self.bom = Some((revision, bom));
            self.supply = None;
            self.alternates = None;
        }
        if self.issues.as_ref().is_none_or(|(r, _)| *r != revision) {
            let issues = match self.groups.as_ref().map(|(_, g)| g) {
                Some(Ok(report)) => {
                    let groups: Vec<&[Id]> = report
                        .groups
                        .iter()
                        .map(|g| g.instances.as_slice())
                        .collect();
                    issues_by_group(engine, &groups)
                }
                _ => Ok(Vec::new()),
            };
            self.issues = Some((revision, issues));
        }
        if self.supply.as_ref().is_none_or(|(r, _)| *r != revision)
            && let Some((_, Ok(bom))) = &self.bom
        {
            let report = compute_supply_report(bom, self.supply_source.as_deref());
            self.supply = Some((revision, Ok(report)));
        }
    }

    /// The window, while open. Returns what the user chose; Close (the
    /// header's close, Esc or the footer's Close) closes it.
    pub fn window(&mut self, ctx: &egui::Context, engine: &Engine) -> Option<ResolveAction> {
        if !self.open {
            return None;
        }
        self.refresh(engine);
        let t = Tokens::get();
        let cards = ((ctx.content_rect().width() - t.space_24 * 2.0) / t.form_card_width.max(1.0))
            .clamp(MIN_CARDS, MAX_CARDS);
        let mut action = None;
        let closed = ui_kit::Window::new(
            egui::Id::unique("resolve-parts"),
            "component",
            "Resolve parts",
        )
        .cards(cards)
        .show_body(ctx, |ui| {
            kit::form(ui, |ui| action = self.body(ui, engine));
        });
        if closed {
            action = Some(ResolveAction::Close);
        }
        if action == Some(ResolveAction::Close) {
            self.open = false;
        }
        action
    }

    /// The summary, the table, the open row's details, then the BOM line
    /// and the window's actions.
    pub fn body(&mut self, ui: &mut Ui, engine: &Engine) -> Option<ResolveAction> {
        let project = engine.project();
        let mut action = None;
        // Owned copies: the table below borrows the window mutably.
        let bom_result = self.bom.as_ref().map(|(_, b)| b.clone());
        let bom = bom_result.as_ref().and_then(|b| b.as_ref().ok());
        let supply_report = self
            .supply
            .as_ref()
            .and_then(|(_, s)| s.as_ref().ok())
            .cloned();
        let issues = self.issues.as_ref().map(|(_, i)| i.clone());
        let groups = self.groups.as_ref().map(|(_, g)| g.clone());
        let mut refresh_live = false;
        let mut find_alternates_for: Option<(Vec<Id>, String)> = None;
        match &groups {
            Some(Ok(_)) if project.instances.is_empty() => {
                kit::hint(ui, "Place components on the sheet first", "");
            }
            Some(Ok(report)) => {
                if report.groups.is_empty() {
                    glyph_line(ui, Level::Ok, "Every instance has a part that fits", "");
                } else {
                    glyph_line(ui, Level::ToDo, &summary(report, bom), "");
                }
                if let Some(supply) = &supply_report {
                    refresh_live = self.supply_bar(ui, supply);
                }
                kit::check_row(ui, "Unresolved only", &mut self.unresolved_only);
                if let Some(Err(message)) = &issues {
                    kit::refusal(ui, message);
                }
                let issues = issues.and_then(Result::ok).unwrap_or_default();
                let rows = rows(engine, report, bom, &issues, self.unresolved_only);
                action = self.table(ui, &rows, supply_report.as_ref());
                if let Some(row) = self.expanded.and_then(|i| rows.get(i)) {
                    let line_supply = supply_report
                        .as_ref()
                        .and_then(|s| supply_line_for(s, &row.instances));
                    let (detail_action, want_alternates) =
                        details(ui, row, line_supply, self.build_qty);
                    action = action.or(detail_action);
                    if want_alternates {
                        find_alternates_for =
                            Some((row.instances.clone(), row.designators.clone()));
                    }
                }
                if let Some(alt_action) = self.alternates_popover(ui) {
                    action = action.or(Some(alt_action));
                }
            }
            Some(Err(message)) => {
                kit::refusal(ui, message);
            }
            None => {}
        }
        if refresh_live {
            if self.supply_source.is_none() {
                self.supply_source = Some(Arc::new(CachedSupplySource::from_default_environment()));
            }
            if let Some(bom) = bom {
                let updated = compute_supply_report(bom, self.supply_source.as_deref());
                self.supply = Some((engine.revision(), Ok(updated)));
            }
        }
        if let Some((instances, designators)) = find_alternates_for {
            let report =
                find_verified_alternates(engine, &instances, self.supply_source.as_deref());
            self.alternates = Some(AlternatesPopover {
                instances,
                designators,
                report,
            });
        }
        kit::rule(ui);
        let mut copy = false;
        if let Some(Err(message)) = &bom_result {
            kit::refusal(ui, message);
        }
        let bom_line = bom.map(bom_summary);
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                action = Some(ResolveAction::Close);
            }
            if bom_line.is_some() {
                copy = ui_kit::button(ui, "Copy BOM", Button::Normal)
                    .on_hover_text("Copy every BOM line as tab-separated text")
                    .clicked();
            }
            if let Some(line) = &bom_line {
                kit::summary_row(ui, line, None);
            }
        });
        if copy && let Some(bom) = bom {
            ui.ctx().copy_text(bom_text(bom));
        }
        action
    }

    /// Build-quantity toggle (`1 / 10 / 100 / 1000`), exact integer-micro cost
    /// rollup summary, and offline / stale status chip.
    fn supply_bar(&mut self, ui: &mut Ui, supply: &BomSupplyReport) -> bool {
        let mut refresh = false;
        let t = Tokens::get();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_4;
            for qty in DEFAULT_BUILD_QUANTITIES {
                let label = format!("{qty}×");
                let kind = if self.build_qty == qty {
                    Button::Primary
                } else {
                    Button::Normal
                };
                if ui_kit::button(ui, &label, kind)
                    .on_hover_text(format!("Roll up BOM cost for {qty} boards"))
                    .clicked()
                {
                    self.build_qty = qty;
                }
            }
            let summary_text = rollup_summary(supply, self.build_qty);
            ui.label(
                egui::RichText::new(&summary_text)
                    .font(egui::FontId::proportional(t.font_label))
                    .color(t.form_ink),
            );
            let (chip_level, chip_text) = supply_mode_chip(supply);
            kit::state_chip(ui, chip_level, &chip_text);
            if ui_kit::button(ui, "Refresh quotes", Button::Small)
                .on_hover_text("Check configured BYO supply providers or local cache")
                .clicked()
            {
                refresh = true;
            }
        });
        if supply.rollup.obsolete_lines > 0 || supply.rollup.nrnd_lines > 0 {
            let mut parts = Vec::new();
            if supply.rollup.obsolete_lines > 0 {
                parts.push(format!("{} obsolete", supply.rollup.obsolete_lines));
            }
            if supply.rollup.nrnd_lines > 0 {
                parts.push(format!("{} NRND", supply.rollup.nrnd_lines));
            }
            if supply.rollup.low_stock_lines > 0 {
                parts.push(format!("{} low stock", supply.rollup.low_stock_lines));
            }
            kit::warning_row(ui, &format!("Supply risks: {}", parts.join(" · ")));
        }
        refresh
    }

    /// Inline verified swap popover opened by "Find alternate…".
    fn alternates_popover(&mut self, ui: &mut Ui) -> Option<ResolveAction> {
        let popover = self.alternates.clone()?;
        let mut action = None;
        let mut close_popover = false;
        let heading = format!("Verified alternates · {}", popover.designators);
        kit::section(
            ui,
            "resolve-alternates",
            &heading,
            true,
            Some(popover.report.candidates.len()),
            |ui| {
                if popover.report.candidates.is_empty() {
                    let msg = if popover.report.rejected_count > 0 {
                        format!(
                            "No verified compatible alternates in local library ({} incompatible rejected)",
                            popover.report.rejected_count
                        )
                    } else {
                        "No alternate parts found in local library".into()
                    };
                    kit::hint(ui, &msg, "");
                } else {
                    let note = format!(
                        "{} verified (footprint, pins and specs checked; {} incompatible rejected)",
                        popover.report.candidates.len(),
                        popover.report.rejected_count
                    );
                    kit::status(ui, &note, Tone::Dim);
                    for candidate in &popover.report.candidates {
                        if let Some(chosen) =
                            alternate_candidate_row(ui, candidate, &popover.instances)
                        {
                            self.pending_swap =
                                Some(assign(popover.instances.clone(), Some(candidate.part)));
                            action = Some(chosen);
                            close_popover = true;
                        }
                    }
                }
                kit::actions(ui, |ui| {
                    if ui_kit::button(ui, "Close alternates", Button::Small).clicked() {
                        close_popover = true;
                    }
                });
            },
        );
        if close_popover {
            self.alternates = None;
        }
        action
    }

    /// The table of rows; a click on a row's designators opens its details.
    fn table(
        &mut self,
        ui: &mut Ui,
        rows: &[TableRow],
        supply: Option<&BomSupplyReport>,
    ) -> Option<ResolveAction> {
        if rows.is_empty() {
            return None;
        }
        let t = Tokens::get();
        let mut action = None;
        let mut toggle = None;
        let expanded = self.expanded;
        let build_qty = self.build_qty;
        kit::table(
            ui,
            &COLUMNS,
            rows.len(),
            |ui, index, column| {
                let Some(row) = rows.get(index) else {
                    return;
                };
                match column {
                    0 => {
                        let cell = ui.max_rect();
                        let click = ui
                            .interact(cell, ui.scope_id().with("fold"), Sense::click())
                            .on_hover_text("Show why and what to do");
                        if click.clicked() {
                            toggle = Some(index);
                        }
                        let (chevron, _) = ui.allocate_exact_size(
                            vec2(t.form_section_icon_size, t.control_height),
                            Sense::hover(),
                        );
                        kit::disclosure(
                            ui.painter(),
                            chevron.center(),
                            expanded == Some(index),
                            t.form_dim,
                        );
                        kit::summary_row(ui, &row.designators, None);
                    }
                    1 => {
                        kit::summary_row(ui, &row.component, None);
                    }
                    2 => {
                        kit::summary_row(ui, &row.values, None);
                    }
                    3 => {
                        kit::summary_row(ui, &row.footprint, None);
                    }
                    4 => glyph_line(ui, row.level, &row.part, &row.why()),
                    5 => {
                        let line = supply.and_then(|s| supply_line_for(s, &row.instances));
                        let (pill_level, pill_text, tip) = supply_cell_pill(line, build_qty);
                        glyph_line_opt(ui, pill_level, &pill_text, &tip);
                    }
                    _ => {
                        let label = if row.resolved() {
                            "Change…"
                        } else {
                            "Choose…"
                        };
                        if kit::summary_row(ui, "", Some(label)) {
                            action = Some(ResolveAction::Choose {
                                query: row.query.clone(),
                                instances: row.instances.clone(),
                            });
                        }
                    }
                }
            },
            None,
        );
        if let Some(index) = toggle {
            self.expanded = if self.expanded == Some(index) {
                None
            } else {
                Some(index)
            };
        }
        action
    }
}

/// Optional-level severity glyph followed by summary text.
fn glyph_line_opt(ui: &mut Ui, level: Option<Level>, text: &str, why: &str) {
    match level {
        Some(lvl) => glyph_line(ui, lvl, text, why),
        None => {
            kit::summary_row(ui, text, None);
        }
    }
}

/// Compute a `BomSupplyReport` for `bom` from an optional [`SupplySource`].
pub fn compute_supply_report(
    bom: &BomReport,
    source: Option<&dyn SupplySource>,
) -> BomSupplyReport {
    let queries = bom_supply_queries(bom);
    let (results, configured) = match source {
        Some(src) => (src.lookup(&queries), src.is_configured()),
        None => (Vec::new(), false),
    };
    compute_bom_supply(bom, &results, configured, Currency::Usd, &[])
}

/// Run deterministic fork-verified alternate part search for `instances`.
pub fn find_verified_alternates(
    engine: &Engine,
    instances: &[Id],
    source: Option<&dyn SupplySource>,
) -> AlternatesReport {
    let project = engine.project();
    let designators: Vec<String> = instances
        .iter()
        .filter_map(|id| project.instance(*id).map(|i| i.designator.clone()))
        .collect();
    let current_part = instances
        .first()
        .and_then(|id| project.instance(*id))
        .and_then(|i| i.part);
    let current_mpn = current_part
        .and_then(|r| project.library.part(r))
        .map(|p| p.definition.mpn.clone());

    let mut seen: BTreeSet<PartRef> = BTreeSet::new();
    if let Some(cur) = current_part {
        seen.insert(cur);
    }
    let mut candidates = Vec::new();
    let mut rejected_count = 0usize;
    for part in project.library.latest_parts() {
        let candidate_ref = PartRef::new(part.id, part.revision);
        if !seen.insert(candidate_ref) {
            continue;
        }
        match verify_on_fork(engine, instances, candidate_ref) {
            Some(candidate) => candidates.push(candidate),
            None => rejected_count += 1,
        }
    }

    let mut notices = Vec::new();
    let source_configured = if let Some(src) = source {
        let queries: Vec<SupplyQuery> = candidates
            .iter()
            .map(|c| SupplyQuery {
                mpn: c.mpn.clone(),
                manufacturer: (!c.manufacturer.trim().is_empty()).then(|| c.manufacturer.clone()),
                quantity_needed: u32::try_from(instances.len()).ok(),
            })
            .collect();
        let results = if queries.is_empty() {
            Vec::new()
        } else {
            src.lookup(&queries)
        };
        let by_mpn: BTreeMap<String, &SupplyLookupResult> = results
            .iter()
            .map(|r| (r.query.normalized_mpn(), r))
            .collect();
        for res in &results {
            for note in &res.notices {
                if !notices.contains(note) {
                    notices.push(note.clone());
                }
            }
        }
        for candidate in &mut candidates {
            let key = candidate.mpn.trim().to_ascii_uppercase();
            attach_candidate_offers(candidate, by_mpn.get(&key).copied(), Currency::Usd);
        }
        src.is_configured()
    } else {
        false
    };

    sort_alternate_candidates(&mut candidates);
    AlternatesReport {
        instances: instances.to_vec(),
        designators,
        current_part,
        current_mpn,
        candidates,
        rejected_count,
        source_configured,
        notices,
    }
}

fn supply_line_for<'a>(report: &'a BomSupplyReport, instances: &[Id]) -> Option<&'a BomSupplyLine> {
    let first = *instances.first()?;
    report
        .lines
        .iter()
        .find(|l| l.line.instances.contains(&first))
}

/// Format the rollup summary for the selected build quantity.
pub fn rollup_summary(report: &BomSupplyReport, build_qty: u32) -> String {
    let Some(qty) = report.rollup.for_quantity(build_qty) else {
        return "Local BOM only".into();
    };
    if qty.priced_lines == 0 {
        return format!(
            "{build_qty}× build: unpriced ({} lines)",
            qty.unpriced_lines
        );
    }
    let total = format_micros(qty.total_micros, qty.currency);
    let per_board = format_micros(qty.per_board_micros, qty.currency);
    let mut text = format!("{build_qty}× build: {total} ({per_board}/board)");
    if qty.unpriced_lines > 0 {
        text.push_str(&format!(" · {} unpriced", qty.unpriced_lines));
    }
    if qty.stock_shortfall_lines > 0 {
        text.push_str(&format!(" · {} short", qty.stock_shortfall_lines));
    }
    text
}

fn supply_mode_chip(report: &BomSupplyReport) -> (Option<Level>, String) {
    let stale = &report.rollup.staleness;
    if stale.stale_lines > 0 {
        return (Some(Level::Warning), "Stale cache".into());
    }
    if stale.fresh_lines > 0 {
        return (Some(Level::Ok), "Live quotes".into());
    }
    if stale.offline_only {
        (None, "Local only (offline)".into())
    } else {
        (None, "No quotes".into())
    }
}

fn supply_cell_pill(
    line: Option<&BomSupplyLine>,
    build_qty: u32,
) -> (Option<Level>, String, String) {
    let Some(line) = line else {
        return (None, "Local only".into(), String::new());
    };
    if line.offers.is_empty() {
        return (
            None,
            "Local only".into(),
            "No cached or live distributor quote".into(),
        );
    }
    let level = match line.lifecycle {
        LifecycleStatus::Obsolete => Some(Level::Error),
        LifecycleStatus::Nrnd => Some(Level::Warning),
        _ if line.total_stock == 0 => Some(Level::Error),
        _ if line.stale => Some(Level::Warning),
        LifecycleStatus::Active => Some(Level::Ok),
        LifecycleStatus::Unknown => None,
    };
    let stock_text = format_stock(line.total_stock);
    let price_part = line
        .pricing
        .iter()
        .find(|p| p.build_qty == build_qty)
        .map(|p| format!(" · {}", format_micros(p.unit_price_micros, p.currency)))
        .unwrap_or_default();
    let stale_tag = if line.stale { " (stale)" } else { "" };
    let label = format!(
        "{}{price_part} · {stock_text}{stale_tag}",
        line.lifecycle.label()
    );
    let tip = match line.fetched_at_unix {
        Some(ts) if line.stale => format!("Cached quote (stale, unix {ts})"),
        Some(ts) => format!("Cached quote (fresh, unix {ts})"),
        None => String::new(),
    };
    (level, label, tip)
}

fn format_stock(stock: u64) -> String {
    if stock == 0 {
        "Out of stock".into()
    } else if stock >= 1_000_000 {
        format!("{}M stk", stock / 1_000_000)
    } else if stock >= 1_000 {
        format!("{}k stk", stock / 1_000)
    } else {
        format!("{stock} stk")
    }
}

fn alternate_candidate_row(
    ui: &mut Ui,
    candidate: &AlternateCandidate,
    instances: &[Id],
) -> Option<ResolveAction> {
    let mut action = None;
    let value_part = candidate
        .value
        .as_deref()
        .map(|v| format!(" · {v}"))
        .unwrap_or_default();
    let price_part = candidate
        .unit_price_micros_100
        .or(candidate.unit_price_micros_1)
        .zip(candidate.currency)
        .map(|(m, c)| format!(" · {}", format_micros(m, c)))
        .unwrap_or_default();
    let stock_part = if !candidate.offers.is_empty() {
        format!(
            " · {} {}",
            candidate.lifecycle.label(),
            format_stock(candidate.total_stock)
        )
    } else {
        " · Local".into()
    };
    let summary = format!(
        "{} {}{value_part} ({}) · Footprint ✓ · Pins ✓ · Specs ✓{price_part}{stock_part}",
        candidate.manufacturer, candidate.mpn, candidate.fit.package
    );
    if kit::summary_row(ui, &summary, Some("Swap…")) {
        action = Some(ResolveAction::Choose {
            query: format!("kind:part mpn:\"{}\"", candidate.mpn),
            instances: instances.to_vec(),
        });
    }
    action
}

/// The open row's details: core's issue titles, supply pills, then Find
/// alternate…, New Part… and Select on sheet.
fn details(
    ui: &mut Ui,
    row: &TableRow,
    line_supply: Option<&BomSupplyLine>,
    build_qty: u32,
) -> (Option<ResolveAction>, bool) {
    let mut action = None;
    let mut find_alternates = false;
    kit::section(
        ui,
        "resolve-details",
        &row.designators,
        true,
        Some(row.issues.len()),
        |ui| {
            if row.issues.is_empty() {
                let text = if row.resolved() {
                    "Resolved: the part fits every instance"
                } else {
                    "No part chosen yet"
                };
                kit::status(ui, text, Tone::Dim);
            }
            if let Some(supply) = line_supply
                && !supply.offers.is_empty()
            {
                let (level, text, _) = supply_cell_pill(Some(supply), build_qty);
                kit::state_chip(ui, level, &text);
            }
            kit::list_frame(ui, row.issues.len(), row.issues.len(), |ui, index| {
                if let Some((level, title)) = row.issues.get(index) {
                    glyph_line(ui, *level, title, "");
                }
            });
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Find alternate…", Button::Normal)
                    .on_hover_text(
                        "Find footprint-, pin- and spec-verified alternate parts from the library",
                    )
                    .clicked()
                {
                    find_alternates = true;
                }
                if let Some((component, values)) = &row.new_part
                    && ui_kit::button(ui, "New Part…", Button::Normal)
                        .on_hover_text("Author a manufacturer part rated at these values")
                        .clicked()
                {
                    action = Some(ResolveAction::NewPart {
                        component: *component,
                        values: values.clone(),
                    });
                }
                if ui_kit::button(ui, "Select on sheet", Button::Normal)
                    .on_hover_text("Select the first of these instances; the window stays open")
                    .clicked()
                    && let Some(first) = row.instances.first()
                {
                    action = Some(ResolveAction::Select(*first));
                }
            });
        },
    );
    (action, find_alternates)
}

/// A published `ExampleCo` Part implementing the demo's R1, for tests.
#[cfg(test)]
pub fn demo_part(engine: &mut Engine, mpn: &str) -> sparksmith_core::Result<PartRef> {
    use sparksmith_core::library::{Definition, DefinitionMeta, PartDefinition};
    use sparksmith_core::{Error, LibraryCommand, Outcome, instances};
    let instance = engine
        .project()
        .instances
        .first()
        .ok_or_else(|| Error::NotFound("an instance".into()))?;
    let component = instance.component;
    // Rated at the instance's values: an unrated requirement never passes.
    let specs = instances::requirements(&engine.project().library, instance)?
        .into_iter()
        .map(|r| fields::RatedSpec {
            meaning: match r.value_type {
                fields::ValueType::Tolerance { .. } => fields::SpecMeaning::MaximumTolerance,
                _ => fields::SpecMeaning::ExactNominal,
            },
            field: r.field,
            value: r.value,
            kind: None,
            conditions: Vec::new(),
            citation: None,
        })
        .collect();
    let binding = engine
        .project()
        .library
        .component(component)
        .and_then(|c| c.definition.implementations.first().copied())
        .unwrap_or_default();
    let created = engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::NewDraft {
            meta: DefinitionMeta {
                name: mpn.into(),
                ..Default::default()
            },
            definition: Definition::Part(Box::new(PartDefinition {
                manufacturer: "ExampleCo".into(),
                mpn: mpn.into(),
                component,
                binding,
                specs,
                ..Default::default()
            })),
        }),
    )?;
    let Outcome::DraftCreated { id } = created else {
        return Err(Error::Invalid("no draft".into()));
    };
    engine.apply(
        engine.revision(),
        Operation::Library(LibraryCommand::Publish {
            drafts: vec![id],
            close: false,
        }),
    )?;
    Ok(PartRef::new(id, sparksmith_core::Revision::FIRST))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Error;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Every text drawn in one frame, with its centre.
    fn frame_texts(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.job.text.clone(), t.pos + t.galley.size() * 0.5))
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut out);
        }
        out
    }

    /// One frame of the window at the audit's narrow size.
    fn run(
        ctx: &egui::Context,
        card: &mut ResolveParts,
        engine: &Engine,
        events: Vec<egui::Event>,
    ) -> (Vec<(String, egui::Pos2)>, Option<ResolveAction>) {
        let mut action = None;
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(860.0, 1081.0),
                )),
                events,
                ..Default::default()
            },
            |ui| action = card.window(ui.ctx(), engine),
        );
        (frame_texts(&output), action)
    }

    fn click_at(point: egui::Pos2) -> [Vec<egui::Event>; 2] {
        let press = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        [
            vec![egui::Event::PointerMoved(point), press(true)],
            vec![press(false)],
        ]
    }

    /// Without a Part, the window lists the demo's groups as a table with
    /// Choose…, counts them unresolved and never claims resolution; the
    /// open row shows core's own issue titles, which follow the message
    /// style. Choose… returns that group's instances and query.
    #[test]
    fn the_window_tables_unresolved_groups_and_choose_returns_the_group() -> TestResult {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let engine = Engine::demo()?;
        let Ok(QueryResult::ResolveGroups(report)) = engine.query(Query::ResolveGroups {}) else {
            return Err(Box::new(Error::Invalid("library.resolve_groups".into())));
        };
        let first = report.groups.first().ok_or("the demo has a group")?.clone();
        let mut card = ResolveParts::default();
        card.open();
        let mut shown = Vec::new();
        for _ in 0..3 {
            let (texts, action) = run(&ctx, &mut card, &engine, vec![]);
            assert_eq!(action, None);
            shown = texts;
        }
        let texts: Vec<&str> = shown.iter().map(|(t, _)| t.as_str()).collect();
        assert!(texts.contains(&"Resolve parts"), "{texts:?}");
        assert!(texts.contains(&"DESIGNATORS"), "{texts:?}");
        assert!(texts.contains(&"Copy BOM"), "{texts:?}");
        let summary = summary(&report, None);
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with(&format!("{} of ", report.groups.len()))),
            "{summary} in {texts:?}"
        );
        assert!(!texts.iter().any(|t| t.contains("Every instance has")));
        // The open row's reasons are core's titles, one line each.
        let issues = card
            .issues
            .as_ref()
            .and_then(|(_, i)| i.clone().ok())
            .ok_or("issues")?;
        let rows = rows(&engine, &report, None, &issues, true);
        let row = rows.first().ok_or("a row")?;
        assert_eq!(row.level, Level::ToDo, "no part is To do, not an error");
        assert!(!row.issues.is_empty(), "the reason is shown");
        for (_, title) in &row.issues {
            assert!(texts.contains(&title.as_str()), "{title} in {texts:?}");
            assert!(
                sparksmith_core::issues::style::check(title).is_empty(),
                "{title}"
            );
        }
        let choose = shown
            .iter()
            .find(|(t, _)| t == "Choose…")
            .map(|(_, p)| *p)
            .ok_or("Choose…")?;
        let [press, release] = click_at(choose);
        run(&ctx, &mut card, &engine, press);
        let (_, action) = run(&ctx, &mut card, &engine, release);
        assert_eq!(
            action,
            Some(ResolveAction::Choose {
                query: first.query,
                instances: first.instances,
            })
        );
        assert!(card.is_open(), "Choose… keeps the table open");
        Ok(())
    }

    /// E2E run 6, finding 6: the mark in a row's Part cell says why on its
    /// own hover: the most severe issue of the row's instances, or that no
    /// part is chosen; a resolved line has nothing to explain.
    #[test]
    fn the_part_mark_says_why_on_hover() -> TestResult {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        // These frames carry no time: show a tooltip without its delay.
        ctx.global_style_mut(|s| s.interaction.tooltip_delay = 0.0);
        let engine = Engine::demo()?;
        let mut card = ResolveParts::default();
        card.open();
        card.expanded = None;
        let mut shown = Vec::new();
        for _ in 0..3 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        let issues = card
            .issues
            .as_ref()
            .and_then(|(_, i)| i.clone().ok())
            .ok_or("issues")?;
        let Ok(QueryResult::ResolveGroups(report)) = engine.query(Query::ResolveGroups {}) else {
            return Err("library.resolve_groups".into());
        };
        let rows = rows(&engine, &report, None, &issues, true);
        let row = rows.first().ok_or("a row")?;
        let why = row.why();
        assert!(
            why.starts_with(&row.issues.first().ok_or("an issue")?.1),
            "{why}"
        );
        assert!(!shown.iter().any(|(t, _)| *t == why), "only on hover");
        // The glyph is the Part cell's first thing, on the row of Choose….
        let header = shown
            .iter()
            .find(|(t, _)| t == "PART")
            .map(|(_, p)| *p)
            .ok_or("the Part column")?;
        let choose = shown
            .iter()
            .find(|(t, _)| t == "Choose…")
            .map(|(_, p)| *p)
            .ok_or("Choose…")?;
        let size = Tokens::get().font_label;
        let mut found = false;
        // The header text's left edge is not known here: try along it.
        for step in 0..40 {
            let at = egui::pos2(header.x - 40.0 + step as f32 * 2.0, choose.y);
            run(
                &ctx,
                &mut card,
                &engine,
                vec![egui::Event::PointerMoved(at)],
            );
            let mut texts = Vec::new();
            for _ in 0..4 {
                texts = run(&ctx, &mut card, &engine, vec![]).0;
            }
            if texts.iter().any(|(t, _)| *t == why) {
                found = true;
                break;
            }
        }
        assert!(found, "no hover saying {why:?} near the Part mark ({size})");
        let resolved = TableRow {
            level: Level::Ok,
            issues: Vec::new(),
            ..row.clone()
        };
        assert_eq!(resolved.why(), "");
        let unchosen = TableRow {
            level: Level::ToDo,
            issues: Vec::new(),
            ..row.clone()
        };
        assert_eq!(unchosen.why(), "No part chosen yet");
        Ok(())
    }

    /// Turning off "Unresolved only" adds the resolved BOM lines after
    /// every unresolved group, marked resolved; no unresolved group is
    /// ever left out.
    #[test]
    fn resolved_lines_join_the_table_only_on_request() -> TestResult {
        let mut engine = Engine::demo()?;
        let part = demo_part(&mut engine, "EX-R0603-10K0-F")?;
        let r1 = engine
            .project()
            .instance_by_designator("R1")
            .ok_or("R1")?
            .id;
        engine.apply(engine.revision(), assign(vec![r1], Some(part)))?;
        let Ok(QueryResult::ResolveGroups(groups)) = engine.query(Query::ResolveGroups {}) else {
            return Err("library.resolve_groups".into());
        };
        let Ok(QueryResult::Bom(bom)) = engine.query(Query::Bom {}) else {
            return Err("project.bom".into());
        };
        let only = rows(&engine, &groups, Some(&bom), &[], true);
        let all = rows(&engine, &groups, Some(&bom), &[], false);
        assert_eq!(only.len(), groups.groups.len());
        assert!(only.iter().all(|r| !r.resolved()));
        assert_eq!(&all[..only.len()], &only[..], "unresolved rows lead");
        let resolved: Vec<&TableRow> = all.iter().filter(|r| r.resolved()).collect();
        assert!(
            resolved
                .iter()
                .any(|r| r.instances.contains(&r1) && r.part.contains("EX-R0603-10K0-F")),
            "{all:?}"
        );
        assert!(resolved.iter().all(|r| r.new_part.is_none()));
        let total = groups.groups.len() + resolved.len();
        assert_eq!(
            summary(&groups, Some(&bom)),
            format!(
                "{} of {total} {} unresolved",
                groups.groups.len(),
                if total == 1 { "group" } else { "groups" }
            )
        );
        Ok(())
    }

    /// Copy BOM gives one header row and one tab-separated row per line;
    /// the footer counts lines and unresolved ones.
    #[test]
    fn the_bom_copies_as_tab_separated_rows() -> TestResult {
        let engine = Engine::demo()?;
        let Ok(QueryResult::Bom(bom)) = engine.query(Query::Bom {}) else {
            return Err("project.bom".into());
        };
        let text = bom_text(&bom);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), bom.lines.len() + 1);
        assert!(
            lines
                .first()
                .is_some_and(|l| l.starts_with("Quantity\tDesignators"))
        );
        assert!(lines.iter().skip(1).all(|l| l.split('\t').count() == 6));
        assert!(bom_summary(&bom).starts_with(&format!("BOM: {} ", bom.lines.len())));
        Ok(())
    }

    /// The header's close and the footer's Close both close the window.
    #[test]
    fn close_closes_the_window() -> TestResult {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let engine = Engine::demo()?;
        let mut card = ResolveParts::default();
        card.open();
        let mut shown = Vec::new();
        for _ in 0..3 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        let close = shown
            .iter()
            .find(|(t, _)| t == "Close")
            .map(|(_, p)| *p)
            .ok_or("Close")?;
        let [press, release] = click_at(close);
        run(&ctx, &mut card, &engine, press);
        let (_, action) = run(&ctx, &mut card, &engine, release);
        assert_eq!(action, Some(ResolveAction::Close));
        assert!(!card.is_open());
        Ok(())
    }

    #[test]
    fn one_assignment_is_one_command_for_the_whole_group() {
        let part = PartRef::new(
            sparksmith_core::DefinitionId(9),
            sparksmith_core::Revision::FIRST,
        );
        let operation = assign(vec![1, 2, 3], Some(part));
        assert!(matches!(
            operation,
            Operation::Instance(InstanceCommand::AssignPart { instances, part: Some(p) })
                if instances == [1, 2, 3] && p == part
        ));
    }

    #[test]
    fn group_titles_list_the_first_designators_then_a_count() {
        let designators: Vec<String> = (1..=8).map(|i| format!("R{i}")).collect();
        assert_eq!(
            designator_summary(&designators),
            "R1, R2, R3, R4, R5, R6 +2"
        );
        assert_eq!(designator_summary(&designators[..2]), "R1, R2");
    }

    struct MockSupplyUi {
        offers: BTreeMap<String, Vec<sparksmith_core::bom::supply::OfferQuote>>,
        stale: bool,
    }

    impl SupplySource for MockSupplyUi {
        fn lookup(&self, queries: &[SupplyQuery]) -> Vec<SupplyLookupResult> {
            queries
                .iter()
                .map(|q| {
                    let offers = self
                        .offers
                        .get(&q.normalized_mpn())
                        .cloned()
                        .unwrap_or_default();
                    let fetched = offers.first().map(|o| o.fetched_at_unix);
                    SupplyLookupResult {
                        query: q.clone(),
                        offers,
                        stale: self.stale,
                        fetched_at_unix: fetched,
                        notices: Vec::new(),
                    }
                })
                .collect()
        }
    }

    #[test]
    fn supply_bar_toggles_build_quantities_and_shows_offline_live_and_stale_states() -> TestResult {
        use sparksmith_core::bom::supply::{OfferQuote, PriceBreak};

        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut engine = Engine::demo()?;
        let part = demo_part(&mut engine, "EX-R0603-10K0-F")?;
        let r1 = engine
            .project()
            .instance_by_designator("R1")
            .ok_or("R1")?
            .id;
        engine.apply(engine.revision(), assign(vec![r1], Some(part)))?;

        // 1. Offline local-only mode shows graceful indicator without blocking.
        let mut card = ResolveParts::default();
        card.open();
        card.unresolved_only = false;
        let mut shown = Vec::new();
        for _ in 0..3 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        assert!(
            shown
                .iter()
                .any(|(t, _)| t.contains("Local only (offline)")),
            "expected local-only chip: {shown:?}"
        );

        // 2. Live mock SupplySource renders exact 1×/100× cost rollups and Live quotes chip.
        let mut offers = BTreeMap::new();
        offers.insert(
            "EX-R0603-10K0-F".into(),
            vec![OfferQuote {
                distributor: "DigiKey".into(),
                sku: "DK-10K".into(),
                mpn: "EX-R0603-10K0-F".into(),
                stock: 25_000,
                moq: 1,
                lifecycle: LifecycleStatus::Active,
                breaks: vec![
                    PriceBreak {
                        min_qty: 1,
                        unit_price_micros: 100_000,
                        currency: Currency::Usd,
                    },
                    PriceBreak {
                        min_qty: 10,
                        unit_price_micros: 50_000,
                        currency: Currency::Usd,
                    },
                    PriceBreak {
                        min_qty: 100,
                        unit_price_micros: 12_500,
                        currency: Currency::Usd,
                    },
                    PriceBreak {
                        min_qty: 1000,
                        unit_price_micros: 4_000,
                        currency: Currency::Usd,
                    },
                ],
                fetched_at_unix: 1_700_000_000,
                stale: false,
                manufacturer: Some("ExampleCo".into()),
                product_url: None,
            }],
        );
        card.set_supply_source(Some(Arc::new(MockSupplyUi {
            offers: offers.clone(),
            stale: false,
        })));
        for _ in 0..3 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        assert!(
            shown.iter().any(|(t, _)| t.contains("Live quotes")),
            "expected Live quotes chip: {shown:?}"
        );
        assert!(
            shown.iter().any(|(t, _)| t.contains("1× build: $0.10")),
            "expected 1x build rollup: {shown:?}"
        );

        // Click 100× build-quantity toggle button
        let q100 = shown
            .iter()
            .find(|(t, _)| t == "100×")
            .map(|(_, p)| *p)
            .ok_or("100× button")?;
        let [press, release] = click_at(q100);
        run(&ctx, &mut card, &engine, press);
        run(&ctx, &mut card, &engine, release);
        for _ in 0..2 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        assert_eq!(card.build_qty(), 100);
        assert!(
            shown.iter().any(|(t, _)| t.contains("100× build: $1.25")),
            "expected 100x build rollup ($1.25): {shown:?}"
        );

        // 3. Stale cache indicator appears explicitly when quotes are stale.
        card.set_supply_source(Some(Arc::new(MockSupplyUi {
            offers,
            stale: true,
        })));
        for _ in 0..3 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        assert!(
            shown.iter().any(|(t, _)| t.contains("Stale cache")),
            "expected Stale cache chip: {shown:?}"
        );
        Ok(())
    }

    #[test]
    fn find_alternate_popover_verifies_and_prepares_swap_offline() -> TestResult {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut engine = Engine::demo()?;
        let primary = demo_part(&mut engine, "EX-R0603-PRIMARY")?;
        let verified_alt = demo_part(&mut engine, "EX-R0603-ALT-OK")?;
        let r1 = engine
            .project()
            .instance_by_designator("R1")
            .ok_or("R1")?
            .id;
        engine.apply(engine.revision(), assign(vec![r1], Some(primary)))?;

        // Verified alternate discovery works 100% offline.
        let report = find_verified_alternates(&engine, &[r1], None);
        assert_eq!(report.candidates.len(), 1);
        assert_eq!(report.candidates[0].part, verified_alt);
        assert!(report.candidates[0].fit.fork_verified);
        assert!(report.candidates[0].fit.footprint_compatible);
        assert!(report.candidates[0].fit.electrical_compatible);

        // Open ResolveParts on all lines, expand the resolved R1 row, click Find alternate…, then Swap…
        let mut card = ResolveParts::default();
        card.open();
        card.unresolved_only = false;
        // Find the resolved R1 row index
        card.refresh(&engine);
        let groups_report = card
            .groups
            .as_ref()
            .and_then(|(_, r)| r.clone().ok())
            .ok_or("groups")?;
        let bom_report = card
            .bom
            .as_ref()
            .and_then(|(_, b)| b.clone().ok())
            .ok_or("bom")?;
        let all_rows = rows(&engine, &groups_report, Some(&bom_report), &[], false);
        let r1_idx = all_rows
            .iter()
            .position(|r| r.instances.contains(&r1))
            .ok_or("R1 row")?;
        card.expanded = Some(r1_idx);

        let mut shown = Vec::new();
        for _ in 0..3 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        let find_btn = shown
            .iter()
            .find(|(t, _)| t == "Find alternate…")
            .map(|(_, p)| *p)
            .ok_or("Find alternate… button")?;
        let [press, release] = click_at(find_btn);
        run(&ctx, &mut card, &engine, press);
        run(&ctx, &mut card, &engine, release);
        for _ in 0..3 {
            shown = run(&ctx, &mut card, &engine, vec![]).0;
        }
        assert!(
            shown.iter().any(|(t, _)| t.contains("EX-R0603-ALT-OK")),
            "verified alternate must appear in popover: {shown:?}"
        );
        let swap_btn = shown
            .iter()
            .find(|(t, _)| t == "Swap…")
            .map(|(_, p)| *p)
            .ok_or("Swap… button")?;
        let [press, release] = click_at(swap_btn);
        run(&ctx, &mut card, &engine, press);
        let (_, action) = run(&ctx, &mut card, &engine, release);
        assert!(
            matches!(action, Some(ResolveAction::Choose { ref query, ref instances }) if query.contains("EX-R0603-ALT-OK") && instances.contains(&r1)),
            "Swap… should return Choose action for verified alternate: {action:?}"
        );
        assert!(
            card.take_swap_operation().is_some(),
            "Swap… should also record direct Operation"
        );
        Ok(())
    }
}
