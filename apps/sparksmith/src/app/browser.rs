//! The project Browser: one tree over the whole design. Rows come from the
//! project and drafts; clicking a row opens its workspace and selects it
//! there. A component row only selects on a click; a double-click opens it
//! for editing (as Solidcraft's Browser does). The tree reads state only;
//! the app applies the returned [`Pick`] through the editors.
use crate::issues::{Badge, Badges};
use crate::kit::{self, Row};
use sparksmith_core::catalog::{MAX_QUERY, MAX_RESULTS, UpdateAvailable};
use sparksmith_core::format::{AssemblyManifestEntry, MechanicalManifestEntry};
use sparksmith_core::library::Definition;
use sparksmith_core::model::sheet::SheetPath;
use sparksmith_core::{DefinitionId, Engine, Id, Query, QueryResult, SheetId};
use std::collections::{BTreeMap, BTreeSet};

/// One board listed in the Browser's **Boards** section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardRowInfo {
    pub id: String,
    pub name: String,
    pub active: bool,
    pub dirty: bool,
    pub size_label: String,
}

/// Multi-board project summary supplied by [`super::workspace::ProjectWorkspace`]
/// to render **Boards**, **Assemblies**, and **Mechanical** in the Browser.
pub struct WorkspaceSummary<'a> {
    pub boards: &'a [BoardRowInfo],
    pub assemblies: &'a [AssemblyManifestEntry],
    pub mechanical: &'a [MechanicalManifestEntry],
}

/// What the Browser highlights: the active workspace's selection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lit {
    pub component: Option<DefinitionId>,
    pub instance: Option<Id>,
    pub placement: Option<Id>,
    pub net: Option<Id>,
    pub track: Option<Id>,
    pub block: Option<Id>,
    pub fill: Option<Id>,
    pub board: bool,
    /// The schematic's active sheet.
    pub sheet: Option<SheetId>,
    pub sheet_use: Option<usize>,
}

/// A row the user picked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    /// Select a component row; the workspace stays and nothing is drafted.
    Component(DefinitionId),
    /// Open a component in the Component workspace for editing.
    EditComponent(DefinitionId),
    Instance(Id),
    /// Select an instance and bring it into view on its sheet.
    Locate(Id),
    Net(Id),
    Placement(Id),
    Track(Id),
    /// A copper fill: select it in PCB.
    Fill(Id),
    /// A layout block: select it and bring it into view.
    Block(Id),
    Board,
    /// A schematic sheet: show it.
    Sheet(SheetId),
    SheetOccurrence(SheetId, SheetPath),
    /// Run a registry command, as the palette would (a folder's menu).
    Command(&'static str),
    /// Open the review that removes an instance, as its Delete… on the
    /// sheet does.
    Remove(Id),
    /// Switch the active board in the multi-board workspace.
    SelectBoard(String),
    /// Open the "+ Add Board…" dialog.
    AddBoard,
    /// Open the rename dialog for a board.
    RenameBoard(String),
    /// Open the duplicate dialog for a board.
    DuplicateBoard(String),
    /// Open the removal impact preview dialog for a board.
    RemoveBoard(String),
    /// Open the multi-board assembly inspector for an assembly entry.
    OpenAssembly(String),
}

/// What a Browser row's right-click menu is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuTarget {
    Component(DefinitionId),
    /// An instance row, with its component lineage.
    Instance(Id, DefinitionId),
    /// A board row in the multi-board project tree (slug, removable).
    Board {
        id: String,
        can_remove: bool,
    },
    /// A folder row, by its key.
    Folder(&'static str),
}

/// The rows of a Browser row's menu: each picks what the row's click or
/// double-click picks, locates as Issues does, or runs what the same
/// object's menu on the sheet runs. A folder offers the commands that add
/// to it; a folder with none has no menu.
pub fn menu_rows(ctx: &egui::Context, target: &MenuTarget) -> crate::context_menu::Rows<Pick> {
    use crate::context_menu::Entry;
    let command = |id: &'static str, label: &str| {
        let mut entry = Entry::command(ctx, id, label, true);
        entry.run = crate::context_menu::Run::Act(Pick::Command(id));
        Some(entry)
    };
    match target {
        MenuTarget::Component(id) => vec![Some(Entry::act(
            "Edit component",
            "component",
            Pick::EditComponent(*id),
            true,
        ))],
        MenuTarget::Instance(id, component) => vec![
            Some(Entry::act("Select", "select", Pick::Instance(*id), true)),
            Some(Entry::act("Locate", "zoom", Pick::Locate(*id), true)),
            None,
            Some(Entry::act(
                "Edit component",
                "component",
                Pick::EditComponent(*component),
                true,
            )),
            None,
            Some(
                Entry::act("Delete…", "delete", Pick::Remove(*id), true)
                    .key_of(ctx, "schematic.delete"),
            ),
        ],
        MenuTarget::Board { id, can_remove } => vec![
            Some(Entry::act(
                "Switch to board",
                "plane",
                Pick::SelectBoard(id.clone()),
                true,
            )),
            None,
            Some(Entry::act(
                "Rename board…",
                "edit",
                Pick::RenameBoard(id.clone()),
                true,
            )),
            Some(Entry::act(
                "Duplicate board…",
                "copy",
                Pick::DuplicateBoard(id.clone()),
                true,
            )),
            None,
            Some(Entry::act(
                "Remove board…",
                "delete",
                Pick::RemoveBoard(id.clone()),
                *can_remove,
            )),
        ],
        MenuTarget::Folder(key) => match *key {
            "boards" => vec![
                Some(Entry::act("Add board…", "add", Pick::AddBoard, true)),
                command("view.switch-board", "Switch board…"),
            ],
            "components" => vec![command("component.new", "New component…")],
            "schematic" => vec![
                command("schematic.place", "Place part"),
                command("schematic.add-sheet", "Add sheet"),
            ],
            "sheets" => vec![command("schematic.add-sheet", "Add sheet")],
            "instances" => vec![
                command("schematic.place", "Place part"),
                command("schematic.annotate", "Annotate"),
            ],
            "nets" => vec![
                command("schematic.wire", "Wire"),
                command("schematic.label", "Label"),
            ],
            "pcb" => vec![
                command("pcb.update", "Update PCB"),
                command("pcb.production", "Production files…"),
            ],
            "placements" => vec![command("pcb.update", "Update PCB")],
            "tracks" => vec![command("pcb.route", "Route")],
            "fills" => vec![command("pcb.fill", "Fill"), command("pcb.refill", "Refill")],
            _ => Vec::new(),
        },
    }
}

/// One component lineage as the Browser lists it.
struct ComponentRow {
    id: DefinitionId,
    name: String,
    revision: Option<u32>,
    draft: bool,
    /// The category path it is filed under (`categories.json`); empty
    /// when the engine has no standards to file it by.
    category: String,
    /// Its category's icon (`categories.json`), or the plain component
    /// icon when there are no standards.
    icon: String,
}

fn components(engine: &Engine) -> Vec<ComponentRow> {
    use sparksmith_core::library::categories;
    let library = &engine.project().library;
    let drafts = engine.drafts();
    let standards = engine.context().map(|c| c.standards());
    // A draft files by what it now says (a changed prefix moves it).
    let category = |published: Option<sparksmith_core::ComponentRef>, id: DefinitionId| {
        let draft = drafts.get(id).and_then(|d| match &d.definition {
            Definition::Component(c) => Some(c),
            _ => None,
        });
        let definition = draft.or_else(|| {
            published
                .and_then(|r| library.component(r))
                .map(|c| &c.definition)
        });
        match (standards, definition) {
            (Some(standards), Some(definition)) => {
                categories::file_component(library, standards, published, definition).to_owned()
            }
            _ => String::new(),
        }
    };
    let mut rows: Vec<ComponentRow> = library
        .latest_components()
        .into_iter()
        .map(|c| ComponentRow {
            id: c.id,
            name: drafts
                .get(c.id)
                .map_or_else(|| c.meta.name.clone(), |d| d.meta.name.clone()),
            revision: Some(c.revision.0),
            draft: crate::part_editor::WorkingSet::find(drafts, Some(c.id))
                .filter(|set| set.ids.component == c.id)
                .is_some_and(|set| set.unpublished(engine)),
            category: category(
                Some(sparksmith_core::ComponentRef::new(c.id, c.revision)),
                c.id,
            ),
            icon: String::new(),
        })
        .collect();
    let published: BTreeSet<DefinitionId> = rows.iter().map(|r| r.id).collect();
    for draft in &drafts.items {
        if matches!(draft.definition, Definition::Component(_)) && !published.contains(&draft.id) {
            rows.push(ComponentRow {
                id: draft.id,
                name: draft.meta.name.clone(),
                revision: None,
                draft: true,
                category: category(None, draft.id),
                icon: String::new(),
            });
        }
    }
    for row in &mut rows {
        row.icon = standards
            .and_then(|s| s.categories.icon(&row.category))
            .unwrap_or("component")
            .to_owned();
    }
    rows
}

/// Whether the Browser groups components by category (Settings ›
/// Browser), as the app publishes it each frame; on unless turned off.
const GROUPED: &str = "browser-group-components";

/// Publish the grouping setting for this frame's Browser.
pub(crate) fn publish_grouping(ctx: &egui::Context, grouped: bool) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::unique(GROUPED), grouped));
}

fn grouping(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(egui::Id::unique(GROUPED)))
        .unwrap_or(true)
}

/// The Components filter text, kept in egui memory.
const FILTER: &str = "browser-component-filter";

/// The lineages one filter text keeps, in rank order, and how many matched
/// in all (the list holds at most [`MAX_RESULTS`]).
#[derive(Clone, Debug, PartialEq)]
struct Matches {
    order: Vec<DefinitionId>,
    total: usize,
}

/// One filter result per document revision and text.
#[derive(Clone)]
struct Filtered {
    revision: u64,
    text: String,
    result: Result<Option<Matches>, String>,
}

/// The components of the parts whose designator is `text` (any case).
fn designated(engine: &Engine, text: &str) -> Vec<DefinitionId> {
    let text = text.trim();
    let mut out = Vec::new();
    for instance in &engine.project().instances {
        if instance.designator.eq_ignore_ascii_case(text) && !out.contains(&instance.component.id) {
            out.push(instance.component.id);
        }
    }
    out
}

/// The lineages a filter text keeps, ranked by the engine's
/// `library.search` (drafts included); `None` for an empty filter.
fn filtered(ctx: &egui::Context, engine: &Engine, text: &str) -> Result<Option<Matches>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let key = egui::Id::unique((FILTER, "result"));
    if let Some(cached) = ctx.data(|d| d.get_temp::<Filtered>(key))
        && cached.revision == engine.revision()
        && cached.text == text
    {
        return cached.result;
    }
    let result = match engine.query(Query::Search {
        query: text.into(),
        limit: Some(MAX_RESULTS),
        include_drafts: true,
        filters: Vec::new(),
        natural_language: false,
    }) {
        Ok(QueryResult::Search(report)) => {
            // A designator ("H1", "r5") finds the component its part is
            // placed from, first: the library search reads definitions,
            // never the project's parts (QA BUG-S3-11).
            let mut order: Vec<DefinitionId> = designated(engine, text);
            let named = order.len();
            for hit in &report.results {
                if !order.contains(&hit.entry.lineage) {
                    order.push(hit.entry.lineage);
                }
            }
            let total = report.total + named;
            Ok(Some(Matches { order, total }))
        }
        Ok(_) => Err("unexpected report".into()),
        Err(error) => Err(error.to_string()),
    };
    ctx.data_mut(|d| {
        d.insert_temp(
            key,
            Filtered {
                revision: engine.revision(),
                text: text.into(),
                result: result.clone(),
            },
        );
        // A text that fails to parse keeps the list of the last one that
        // did, so the rows do not jump while a predicate is typed.
        if let Ok(matches) = &result {
            d.insert_temp(
                egui::Id::unique((FILTER, "last-good")),
                (engine.revision(), matches.clone()),
            );
        }
    });
    result
}

/// The rows of the last filter text that parsed, at this revision.
fn last_good(ctx: &egui::Context, engine: &Engine) -> Option<Matches> {
    ctx.data(|d| d.get_temp::<(u64, Option<Matches>)>(egui::Id::unique((FILTER, "last-good"))))
        .filter(|(revision, _)| *revision == engine.revision())
        .and_then(|(_, matches)| matches)
}

/// Fold state, persisted in egui memory per row key.
fn folded(ui: &egui::Ui, key: &str, default_open: bool) -> bool {
    ui.ctx()
        .data_mut(|d| d.get_persisted::<bool>(egui::Id::unique(("browser-open", key))))
        .unwrap_or(default_open)
}

fn set_open(ui: &egui::Ui, key: &str, open: bool) {
    ui.ctx()
        .data_mut(|d| d.insert_persisted(egui::Id::unique(("browser-open", key)), open));
}

/// A folder row of the project tree; returns whether it is open after
/// this frame. A right-click opens its menu (when it has rows).
#[allow(clippy::too_many_arguments)]
fn folder(
    ui: &mut egui::Ui,
    menu: &mut crate::context_menu::State<MenuTarget>,
    key: &'static str,
    depth: usize,
    label: &str,
    count: &str,
    branch: bool,
    default_open: bool,
) -> bool {
    let (open, at) = folder_row(ui, key, depth, label, count, branch, default_open);
    if let Some(at) = at
        && !menu_rows(ui.ctx(), &MenuTarget::Folder(key)).is_empty()
    {
        menu.open(at, MenuTarget::Folder(key));
    }
    open
}

/// The Nets folder's count: every net, and how many of them reach one pin
/// or none ("22 · 8 single-pin"), so it agrees with the sheet card's
/// "Connected nets" (the rest).
fn nets_count(nets: &[sparksmith_core::Net]) -> String {
    let single = nets.iter().filter(|n| n.terminals.len() < 2).count();
    if single == 0 {
        nets.len().to_string()
    } else {
        format!("{} · {single} single-pin", nets.len())
    }
}

/// A folder row with its secondary text; returns whether it is open after
/// this frame.
pub(super) fn folder_labelled(
    ui: &mut egui::Ui,
    key: &str,
    depth: usize,
    label: &str,
    count: &str,
    branch: bool,
    default_open: bool,
) -> bool {
    folder_row(ui, key, depth, label, count, branch, default_open).0
}

/// A folder row: whether it is open after this frame, and where a
/// right-click asked for its menu.
fn folder_row(
    ui: &mut egui::Ui,
    key: &str,
    depth: usize,
    label: &str,
    count: &str,
    branch: bool,
    default_open: bool,
) -> (bool, Option<egui::Pos2>) {
    let open = folded(ui, key, default_open);
    let response = kit::tree_row(
        ui,
        egui::Id::unique(("browser", key)),
        &Row {
            depth,
            fold: Some(open),
            icon: "folder",
            label,
            secondary: count,
            branch,
            ..Default::default()
        },
    );
    if response.fold || response.clicked {
        set_open(ui, key, !open);
    }
    (folded(ui, key, default_open), response.menu)
}

/// What the component rows read.
struct Rows<'a> {
    engine: &'a Engine,
    lit: Lit,
    updates: &'a [UpdateAvailable],
    badges: &'a Badges,
}

/// What the component rows write: the row menu asked for and the pick.
struct Out<'a> {
    menu: &'a mut crate::context_menu::State<MenuTarget>,
    pick: Option<Pick>,
}

/// One component row at `depth`, with its manufacturer Parts under it.
fn component_row(
    ui: &mut egui::Ui,
    rows: &Rows<'_>,
    component: &ComponentRow,
    depth: usize,
    out: &mut Out<'_>,
) {
    let Rows {
        engine,
        lit,
        updates,
        badges,
    } = *rows;
    let project = engine.project();
    let menu = &mut *out.menu;
    let pick = &mut out.pick;
    let update = updates
        .iter()
        .find(|u| u.local.id == component.id && u.latest > u.origin.revision);
    let secondary = match (component.revision, update) {
        (Some(r), Some(u)) => format!("r{r} · {} available", u.latest),
        (Some(r), None) => format!("r{r}"),
        (None, _) => "draft".into(),
    };
    let update_tip = update.map(|u| {
        format!(
            "{} holds {}; this project has {}",
            u.source, u.latest, u.local.revision
        )
    });
    let (issue, tip) = issue_mark(
        badges.components.get(&component.id),
        match &update_tip {
            Some(tip) => tip,
            None if component.draft => "Unpublished draft changes",
            None => "Published revision",
        },
    );
    let response = kit::tree_row(
        ui,
        egui::Id::unique(("browser-component", component.id.0)),
        &Row {
            depth,
            icon: if update.is_some() {
                "update"
            } else {
                &component.icon
            },
            label: &component.name,
            secondary: &secondary,
            selected: lit.component == Some(component.id),
            modified: component.draft,
            issue,
            tip: &tip,
            ..Default::default()
        },
    );
    if let Some(row) = component_pick(&response, component.id) {
        *pick = Some(row);
    }
    if let Some(at) = response.menu {
        menu.open(at, MenuTarget::Component(component.id));
    }
    // The component's manufacturer Parts, opened in its Parts editor.
    for part in project.library.latest_parts() {
        if part.definition.component.id != component.id {
            continue;
        }
        let label = format!("{} {}", part.definition.manufacturer, part.definition.mpn);
        let secondary = part.revision.to_string();
        let response = kit::tree_row(
            ui,
            egui::Id::unique(("browser-part", part.id.0)),
            &Row {
                depth: depth + 1,
                icon: "library",
                label: &label,
                secondary: &secondary,
                tip: "Manufacturer part",
                ..Default::default()
            },
        );
        if let Some(row) = component_pick(&response, component.id) {
            *pick = Some(row);
        }
    }
}

/// The categories of `level` under `parent` that hold any of `shown`, each
/// with its count, its subcategories and then its own components. Folds
/// are remembered per category; while a filter is set every category that
/// holds a match opens (a fold then lasts until the text changes).
#[allow(clippy::too_many_arguments)]
fn category_rows(
    ui: &mut egui::Ui,
    level: &[sparksmith_core::library::categories::CategoryDef],
    parent: &str,
    depth: usize,
    shown: &[&ComponentRow],
    filter: Option<&str>,
    rows: &Rows<'_>,
    out: &mut Out<'_>,
) {
    for def in level {
        let path = if parent.is_empty() {
            def.id.clone()
        } else {
            format!("{parent}/{}", def.id)
        };
        let inside = |c: &ComponentRow| {
            c.category == path
                || c.category
                    .strip_prefix(path.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        };
        let count = shown.iter().filter(|c| inside(c)).count();
        if count == 0 {
            continue;
        }
        let branch = rows
            .lit
            .component
            .is_some_and(|id| shown.iter().any(|c| c.id == id && inside(c)));
        let icon = rows
            .engine
            .context()
            .and_then(|c| c.standards().categories.icon(&path).map(str::to_owned))
            .unwrap_or_else(|| "folder".to_owned());
        if !category_row(ui, &path, depth, &def.title, &icon, count, branch, filter) {
            continue;
        }
        category_rows(
            ui,
            &def.children,
            &path,
            depth + 1,
            shown,
            filter,
            rows,
            out,
        );
        for component in shown.iter().filter(|c| c.category == path) {
            component_row(ui, rows, component, depth + 1, out);
        }
    }
}

/// A category's folder row; whether it is open after this frame.
#[allow(clippy::too_many_arguments)]
fn category_row(
    ui: &mut egui::Ui,
    path: &str,
    depth: usize,
    title: &str,
    icon: &str,
    count: usize,
    branch: bool,
    filter: Option<&str>,
) -> bool {
    let key = format!("components/{path}");
    let filtered = filter.map(|text| egui::Id::unique(("browser-category-filtered", text, path)));
    let open = match filtered {
        Some(id) => ui.ctx().data(|d| d.get_temp::<bool>(id)).unwrap_or(true),
        None => folded(ui, &key, false),
    };
    let response = kit::tree_row(
        ui,
        egui::Id::unique(("browser-category", path)),
        &Row {
            depth,
            fold: Some(open),
            icon,
            label: title,
            secondary: &count.to_string(),
            branch,
            ..Default::default()
        },
    );
    if response.fold || response.clicked {
        match filtered {
            Some(id) => ui.ctx().data_mut(|d| {
                d.insert_temp(id, !open);
            }),
            None => set_open(ui, &key, !open),
        }
        return !open;
    }
    open
}

/// The Browser's one-line summary for its title band.
pub fn summary(engine: &Engine) -> String {
    let project = engine.project();
    let count = project.instances.len();
    format!("{count} instance{}", if count == 1 { "" } else { "s" })
}

/// The Browser's one-line summary in the Component workspace.
pub fn component_summary(engine: &Engine) -> String {
    let project = engine.project();
    let published: BTreeSet<DefinitionId> = project
        .library
        .latest_components()
        .into_iter()
        .map(|c| c.id)
        .collect();
    let draft_only = engine
        .drafts()
        .items
        .iter()
        .filter(|d| matches!(d.definition, Definition::Component(_)) && !published.contains(&d.id))
        .count();
    let count = published.len() + draft_only;
    // P2-11: Clarify that this header counts project components (distinct from
    // external library folders listed below).
    format!("{count} in project")
}

/// Whether an instance pins an older revision than the newest one it
/// could move to: a newer revision of its lineage in the project, or one a
/// library source offers. The text names that revision and where it is.
pub fn stale_text(
    library: &sparksmith_core::library::Library,
    component: sparksmith_core::ComponentRef,
    updates: &[UpdateAvailable],
) -> Option<String> {
    let in_project = library
        .latest(component.id)
        .map(|(_, r)| r)
        .filter(|r| *r > component.revision);
    let offered = updates
        .iter()
        .find(|u| u.local.id == component.id && u.latest > u.origin.revision);
    match (in_project, offered) {
        (Some(r), _) => Some(format!("{r} available")),
        (None, Some(u)) => Some(format!("{} in {}", u.latest, u.source)),
        (None, None) => None,
    }
}

/// The issue glyph and hover text of a row with `badge`, after `tip`.
fn issue_mark(badge: Option<&Badge>, tip: &str) -> (Option<kit::severity::Level>, String) {
    match badge {
        Some(badge) if tip.is_empty() => (Some(badge.level), badge.tip()),
        Some(badge) => (Some(badge.level), format!("{tip}\n{}", badge.tip())),
        None => (None, tip.to_owned()),
    }
}

/// A click on a component (or one of its Parts) selects it; a
/// double-click opens it for editing.
fn component_pick(response: &kit::RowResponse, id: DefinitionId) -> Option<Pick> {
    if response.double {
        Some(Pick::EditComponent(id))
    } else {
        response.clicked.then_some(Pick::Component(id))
    }
}

#[cfg(test)]
pub fn show(
    ui: &mut egui::Ui,
    engine: &Engine,
    lit: Lit,
    updates: &[UpdateAvailable],
    badges: &Badges,
    menu: &mut crate::context_menu::State<MenuTarget>,
) -> Option<Pick> {
    show_with_workspace(ui, engine, lit, updates, badges, menu, None)
}

/// Draw the project Browser with optional multi-board [`WorkspaceSummary`]
/// (**Boards**, **Assemblies**, and **Mechanical**).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub fn show_with_workspace(
    ui: &mut egui::Ui,
    engine: &Engine,
    lit: Lit,
    updates: &[UpdateAvailable],
    badges: &Badges,
    menu: &mut crate::context_menu::State<MenuTarget>,
    workspace: Option<&WorkspaceSummary<'_>>,
) -> Option<Pick> {
    show_with_workspace_and_assembly(ui, engine, lit, updates, badges, menu, workspace, None)
}

/// Draw the project Browser with multi-board [`WorkspaceSummary`] and optional
/// active workspace assembly ID highlighting.
#[allow(clippy::too_many_arguments)]
pub fn show_with_workspace_and_assembly(
    ui: &mut egui::Ui,
    engine: &Engine,
    lit: Lit,
    updates: &[UpdateAvailable],
    badges: &Badges,
    menu: &mut crate::context_menu::State<MenuTarget>,
    workspace: Option<&WorkspaceSummary<'_>>,
    active_assembly_id: Option<&str>,
) -> Option<Pick> {
    // Up and Down step through the rows after one was clicked (S1-04).
    kit::TreeNav::begin(ui.ctx(), egui::Id::unique("project-browser-tree"));
    let pick = tree(
        ui,
        engine,
        lit,
        updates,
        badges,
        menu,
        workspace,
        active_assembly_id,
    );
    kit::TreeNav::end(ui.ctx());
    // The open row menu; a row gone from the project closes it.
    let rows = match menu.target() {
        Some(MenuTarget::Component(id)) if !components(engine).iter().any(|c| c.id == *id) => {
            Vec::new()
        }
        Some(MenuTarget::Instance(id, _)) if engine.project().instance(*id).is_none() => Vec::new(),
        Some(MenuTarget::Board { id, .. })
            if workspace.is_none_or(|ws| !ws.boards.iter().any(|b| b.id == *id)) =>
        {
            Vec::new()
        }
        Some(target) => menu_rows(ui.ctx(), target),
        None => Vec::new(),
    };
    match menu.show(ui.ctx(), &rows) {
        Some(crate::context_menu::Run::Act(chosen)) => Some(chosen),
        _ => pick,
    }
}

/// The tree's rows; a right-click on a component, board, or instance row opens
/// its menu.
#[allow(clippy::too_many_arguments)]
fn tree(
    ui: &mut egui::Ui,
    engine: &Engine,
    lit: Lit,
    updates: &[UpdateAvailable],
    badges: &Badges,
    menu: &mut crate::context_menu::State<MenuTarget>,
    workspace: Option<&WorkspaceSummary<'_>>,
    active_assembly_id: Option<&str>,
) -> Option<Pick> {
    let project = engine.project();
    let mut pick = None;
    // A2: the Component workspace's catalog replaces the
    // tree once it draws.
    if super::browser_catalog::Catalog::default().show(ui, engine) {
        return pick;
    }
    ui.spacing_mut().item_spacing.y = 0.0;
    if !folder(ui, menu, "project", 0, &project.name, "", false, true) {
        return pick;
    }

    if let Some(ws) = workspace
        && !ws.boards.is_empty()
    {
        let multi = ws.boards.len() > 1;
        // Auto-expand Boards once a project becomes multi-board, while keeping
        // single-board projects collapsed and unobtrusive by default.
        let seen_multi_key = egui::Id::unique("browser-boards-seen-multi");
        let was_multi = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(seen_multi_key))
            .unwrap_or(false);
        if multi && !was_multi {
            set_open(ui, "boards", true);
        }
        ui.ctx().data_mut(|d| d.insert_temp(seen_multi_key, multi));

        let active_name = ws
            .boards
            .iter()
            .find(|b| b.active)
            .map(|b| b.name.as_str())
            .unwrap_or("");
        let boards_count = if multi {
            format!("{} · {active_name}", ws.boards.len())
        } else {
            ws.boards.len().to_string()
        };
        if folder(ui, menu, "boards", 1, "Boards", &boards_count, multi, multi) {
            let can_remove = ws.boards.len() > 1;
            for board in ws.boards {
                let secondary = if board.dirty {
                    format!("{} · unsaved", board.size_label)
                } else {
                    board.size_label.clone()
                };
                let tip = if board.active {
                    format!("Active board ({})", board.id)
                } else {
                    format!("Switch to board {} ({})", board.name, board.id)
                };
                let response = kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-workspace-board", &board.id)),
                    &Row {
                        depth: 2,
                        icon: "plane",
                        label: &board.name,
                        secondary: &secondary,
                        selected: board.active,
                        tip: &tip,
                        ..Default::default()
                    },
                );
                if response.clicked {
                    pick = Some(Pick::SelectBoard(board.id.clone()));
                }
                if let Some(at) = response.menu {
                    menu.open(
                        at,
                        MenuTarget::Board {
                            id: board.id.clone(),
                            can_remove,
                        },
                    );
                }
            }
            if kit::tree_row(
                ui,
                egui::Id::unique("browser-add-board"),
                &Row {
                    depth: 2,
                    icon: "add",
                    label: "+ Add Board…",
                    tip: "Add another PCB board to this project",
                    ..Default::default()
                },
            )
            .clicked
            {
                pick = Some(Pick::AddBoard);
            }
        }

        if !ws.assemblies.is_empty()
            && folder(
                ui,
                menu,
                "assemblies",
                1,
                "Assemblies",
                &ws.assemblies.len().to_string(),
                false,
                true,
            )
        {
            for asm in ws.assemblies {
                let selected = active_assembly_id == Some(asm.id.as_str());
                let resp = kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-assembly", &asm.id)),
                    &Row {
                        depth: 2,
                        icon: "component",
                        label: &asm.name,
                        secondary: &asm.id,
                        selected,
                        tip: &asm.path,
                        ..Default::default()
                    },
                );
                if resp.clicked {
                    pick = Some(Pick::OpenAssembly(asm.id.clone()));
                }
            }
        }

        if !ws.mechanical.is_empty()
            && folder(
                ui,
                menu,
                "mechanical",
                1,
                "Mechanical",
                &ws.mechanical.len().to_string(),
                false,
                false,
            )
        {
            for mech in ws.mechanical {
                let _ = kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-mechanical", &mech.id)),
                    &Row {
                        depth: 2,
                        icon: "plane",
                        label: &mech.id,
                        secondary: &mech.path,
                        tip: &mech.path,
                        ..Default::default()
                    },
                );
            }
        }
    }

    let all = components(engine);
    let mut filter = ui
        .ctx()
        .data(|d| d.get_temp::<String>(egui::Id::unique(FILTER)))
        .unwrap_or_default();
    let matched = filtered(ui.ctx(), engine, &filter);
    let shown_matches = match &matched {
        Ok(matches) => matches.clone(),
        Err(_) => last_good(ui.ctx(), engine),
    };
    let by_id: BTreeMap<DefinitionId, &ComponentRow> = all.iter().map(|c| (c.id, c)).collect();
    let components: Vec<&ComponentRow> = match &shown_matches {
        Some(matches) => matches
            .order
            .iter()
            .filter_map(|id| by_id.get(id).copied())
            .collect(),
        None => all.iter().collect(),
    };
    // While filtering, the count reads "shown of all" so an active filter
    // is visible from every workspace.
    let count = if shown_matches.is_some() {
        format!("{} of {}", components.len(), all.len())
    } else {
        all.len().to_string()
    };
    let (open, at) = folder_row(
        ui,
        "components",
        1,
        "Components",
        &count,
        lit.component.is_some(),
        true,
    );
    if let Some(at) = at {
        menu.open(at, MenuTarget::Folder("components"));
    }
    if open {
        ui.add_space(2.0);
        let field = kit::filter_field(
            ui,
            egui::Id::unique((FILTER, "field")),
            &mut filter,
            "Filter: name, 10k, res>=1k, pkg:0603",
            matched.is_err(),
            MAX_QUERY,
        );
        if field.changed {
            ui.ctx()
                .data_mut(|d| d.insert_temp(egui::Id::unique(FILTER), filter.clone()));
        }
        ui.add_space(2.0);
        match &matched {
            Err(error) => {
                kit::search_message(ui, error, true);
            }
            Ok(Some(matches)) if matches.order.is_empty() => {
                kit::search_message(ui, "No components match.", false);
            }
            Ok(Some(matches)) if matches.total > matches.order.len() => {
                kit::search_message(
                    ui,
                    &format!(
                        "Showing the best {} of {} matches; refine the filter.",
                        matches.order.len(),
                        matches.total
                    ),
                    false,
                );
            }
            _ => {}
        }
        let rows = Rows {
            engine,
            lit,
            updates,
            badges,
        };
        let standards = engine
            .context()
            .filter(|_| grouping(ui.ctx()))
            .map(|c| c.standards());
        let mut out = Out {
            menu: &mut *menu,
            pick: None,
        };
        match standards {
            Some(standards) => {
                let filter = shown_matches.as_ref().map(|_| filter.as_str());
                category_rows(
                    ui,
                    &standards.categories.categories,
                    "",
                    2,
                    &components,
                    filter,
                    &rows,
                    &mut out,
                );
            }
            None => {
                for component in components {
                    component_row(ui, &rows, component, 2, &mut out);
                }
            }
        }
        pick = out.pick.or(pick);
    }

    let schematic_lit = lit.instance.is_some() || lit.net.is_some();
    if folder(
        ui,
        menu,
        "schematic",
        1,
        "Schematic",
        "",
        schematic_lit,
        true,
    ) {
        if let Some(sheet) = sheets(ui, engine, lit, menu) {
            pick = Some(sheet);
        }
        if folder(
            ui,
            menu,
            "instances",
            2,
            "Instances",
            &project.instances.len().to_string(),
            lit.instance.is_some(),
            true,
        ) {
            for instance in &project.instances {
                let name = project
                    .library
                    .component(instance.component)
                    .map_or_else(String::new, |c| c.meta.name.clone());
                let stale = stale_text(&project.library, instance.component, updates);
                let stale_tip = stale.as_ref().map(|text| {
                    format!(
                        "Pinned to {}; {text}. Select it to review the update.",
                        instance.component.revision
                    )
                });
                let secondary = match &stale {
                    Some(text) => format!("{name} · {text}"),
                    None => name,
                };
                let (issue, tip) = issue_mark(
                    badges.instances.get(&instance.id),
                    stale_tip.as_deref().unwrap_or(""),
                );
                let response = kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-instance", instance.id)),
                    &Row {
                        depth: 3,
                        icon: if stale.is_some() {
                            "update"
                        } else {
                            "component"
                        },
                        label: &instance.designator,
                        secondary: &secondary,
                        selected: lit.instance == Some(instance.id),
                        issue,
                        tip: &tip,
                        ..Default::default()
                    },
                );
                if response.clicked {
                    pick = Some(Pick::Instance(instance.id));
                }
                if let Some(at) = response.menu {
                    menu.open(at, MenuTarget::Instance(instance.id, instance.component.id));
                }
            }
        }
        if folder(
            ui,
            menu,
            "nets",
            2,
            "Nets",
            &nets_count(&project.nets),
            lit.net.is_some(),
            false,
        ) {
            // Connected nets first, single-pin nets last, each in file order.
            let mut nets: Vec<_> = project.nets.iter().collect();
            nets.sort_by_key(|n| n.terminals.len() < 2);
            for net in nets {
                let members = match net.terminals.len() {
                    1 => "1 pin".to_owned(),
                    n => format!("{n} pins"),
                };
                let (issue, tip) = issue_mark(badges.nets.get(&net.id), "");
                let response = kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-net", net.id)),
                    &Row {
                        depth: 3,
                        icon: "line",
                        label: &net.name,
                        secondary: &members,
                        selected: lit.net == Some(net.id),
                        issue,
                        tip: &tip,
                        ..Default::default()
                    },
                );
                if response.clicked {
                    pick = Some(Pick::Net(net.id));
                }
            }
        }
    }

    let pcb_lit = lit.board
        || lit.track.is_some()
        || lit.placement.is_some()
        || lit.block.is_some()
        || lit.fill.is_some();
    if folder(ui, menu, "pcb", 1, "PCB", "", pcb_lit, true) {
        let [bw, bh] = project.board_size_mm();
        let size = format!("{} × {} mm", kit::number_text(bw), kit::number_text(bh));
        let (issue, tip) = issue_mark(badges.board.as_ref(), "");
        if kit::tree_row(
            ui,
            egui::Id::unique("browser-board"),
            &Row {
                depth: 2,
                icon: "plane",
                label: "Board",
                secondary: &size,
                selected: lit.board,
                issue,
                tip: &tip,
                ..Default::default()
            },
        )
        .clicked
        {
            pick = Some(Pick::Board);
        }
        if folder(
            ui,
            menu,
            "placements",
            2,
            "Placements",
            &project.placements.len().to_string(),
            lit.placement.is_some(),
            lit.placement.is_some(),
        ) {
            for placement in &project.placements {
                let label = project
                    .instance(placement.instance)
                    .map_or("Component", |i| i.designator.as_str());
                let side = match placement.layer {
                    sparksmith_core::Layer::Top => "Top",
                    sparksmith_core::Layer::Bottom => "Bottom",
                };
                let (issue, tip) = issue_mark(
                    badges.placements.get(&placement.instance),
                    if placement.locked { "Locked" } else { "" },
                );
                if kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-placement", placement.instance)),
                    &Row {
                        depth: 3,
                        icon: "component",
                        label,
                        secondary: side,
                        selected: lit.placement == Some(placement.instance),
                        dim: placement.locked,
                        issue,
                        tip: &tip,
                        ..Default::default()
                    },
                )
                .clicked
                {
                    pick = Some(Pick::Placement(placement.instance));
                }
            }
        }
        // Only a design with blocks has the folder.
        if !project.blocks.is_empty()
            && folder(
                ui,
                menu,
                "blocks",
                2,
                "Blocks",
                &project.blocks.len().to_string(),
                lit.block.is_some(),
                lit.block.is_some(),
            )
        {
            for block in project.blocks.iter() {
                let parts = match block.members.len() {
                    1 => "1 part".to_owned(),
                    n => format!("{n} parts"),
                };
                if kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-block", block.id)),
                    &Row {
                        depth: 3,
                        icon: "select",
                        label: &block.name,
                        secondary: &parts,
                        selected: lit.block == Some(block.id),
                        dim: block.locked,
                        tip: if block.locked { "Locked" } else { "" },
                        ..Default::default()
                    },
                )
                .clicked
                {
                    pick = Some(Pick::Block(block.id));
                }
            }
        }
        if folder(
            ui,
            menu,
            "tracks",
            2,
            "Tracks",
            &project.tracks.len().to_string(),
            lit.track.is_some(),
            lit.track.is_some(),
        ) {
            for track in &project.tracks {
                let label = format!("Track {}", track.id);
                let (issue, tip) = issue_mark(badges.tracks.get(&track.id), "");
                if kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-track", track.id)),
                    &Row {
                        depth: 3,
                        icon: "line",
                        label: &label,
                        secondary: project.net_name(track.net),
                        selected: lit.track == Some(track.id),
                        issue,
                        tip: &tip,
                        ..Default::default()
                    },
                )
                .clicked
                {
                    pick = Some(Pick::Track(track.id));
                }
            }
        }
        // Beta.2 QA (shard 4): fills were not listed. Only a design with
        // fills has the folder.
        if !project.fills.is_empty()
            && folder(
                ui,
                menu,
                "fills",
                2,
                "Fills",
                &project.fills.len().to_string(),
                lit.fill.is_some(),
                lit.fill.is_some(),
            )
        {
            for fill in &project.fills {
                let label = if fill.name.trim().is_empty() {
                    format!("Fill {}", fill.id)
                } else {
                    fill.name.clone()
                };
                let net = fill.net.map_or("No net", |n| project.net_name(n));
                let secondary = format!("{net} · {}", fill.layer.name());
                if kit::tree_row(
                    ui,
                    egui::Id::unique(("browser-fill", fill.id)),
                    &Row {
                        depth: 3,
                        icon: "plane",
                        label: &label,
                        secondary: &secondary,
                        selected: lit.fill == Some(fill.id),
                        dim: fill.locked,
                        tip: if fill.locked { "Locked" } else { "" },
                        ..Default::default()
                    },
                )
                .clicked
                {
                    pick = Some(Pick::Fill(fill.id));
                }
            }
        }
    }
    pick
}

/// A library-sources row the user picked: both open the sources card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourcePick {
    Source(usize),
    Manage,
}

/// The Library sources branch under the project (S3): every configured
/// folder, a disabled one dimmed with its reason instead of left out, and
/// a row to manage them.
pub fn show_sources(
    ui: &mut egui::Ui,
    sources: &[crate::library_sources::SourceView],
) -> Option<SourcePick> {
    let mut pick = None;
    // The catalog lists the sources with their items in the Component
    // workspace.
    if super::browser_catalog::active(ui.ctx()) {
        return pick;
    }
    ui.spacing_mut().item_spacing.y = 0.0;
    let ready = sources.iter().filter(|s| s.ready()).count();
    let count = if ready == sources.len() {
        sources.len().to_string()
    } else {
        format!("{ready} of {}", sources.len())
    };
    if !folder_labelled(
        ui,
        "library-sources",
        0,
        "Library sources",
        &count,
        false,
        true,
    ) {
        return pick;
    }
    for (at, source) in sources.iter().enumerate() {
        let secondary = source.short();
        let reason = source.reason();
        let tip = match &reason {
            Some(why) => format!("{} · disabled: {why}", source.setting.path.display()),
            None => source.setting.path.display().to_string(),
        };
        let response = kit::tree_row(
            ui,
            egui::Id::unique(("browser-source", at)),
            &Row {
                depth: 1,
                icon: if reason.is_some() {
                    "status_warning"
                } else {
                    "library"
                },
                label: &source.name,
                secondary: &secondary,
                dim: reason.is_some(),
                tip: &tip,
                ..Default::default()
            },
        );
        if response.clicked {
            pick = Some(SourcePick::Source(at));
        }
    }
    if kit::tree_row(
        ui,
        egui::Id::unique("browser-sources-manage"),
        &Row {
            depth: 1,
            icon: "folder",
            label: "Manage sources…",
            dim: true,
            tip: "Add a library folder, turn sources on or off, rescan",
            ..Default::default()
        },
    )
    .clicked
    {
        pick = Some(SourcePick::Manage);
    }
    pick
}

/// The Sheets folder: every sheet in page order, nested under the sheet
/// whose sheet symbol uses it (`schematic.sheets`). Returns the picked one.
fn sheets(
    ui: &mut egui::Ui,
    engine: &Engine,
    lit: Lit,
    menu: &mut crate::context_menu::State<MenuTarget>,
) -> Option<Pick> {
    let project = engine.project();
    let rows = project.sheet_pages();
    if !folder(
        ui,
        menu,
        "sheets",
        2,
        "Sheets",
        &rows.len().to_string(),
        false,
        true,
    ) {
        return None;
    }
    let mut pick = None;
    let page_numbers: BTreeMap<_, _> = project
        .printed_pages()
        .into_iter()
        .enumerate()
        .map(|(i, (s, p))| ((s.id, p), i + 1))
        .collect();
    for (sheet, path) in rows {
        let name = path.map_or_else(|| sheet.name.clone(), |p| p.display(project));
        let page = page_numbers
            .get(&(sheet.id, path))
            .copied()
            .unwrap_or_default();
        let secondary = if path.is_none() && project.sheets.definitions.contains(&sheet.id) {
            "Unused definition".into()
        } else {
            format!("page {page}")
        };
        let index = path.and_then(|p| project.sheets.uses.binary_search_by(|u| u.path.cmp(p)).ok());
        let response = kit::tree_row(
            ui,
            egui::Id::unique(("browser-sheet", sheet.id, path)),
            &Row {
                depth: 3 + path.map_or(0, |p| p.symbols.len().min(8)),
                icon: "sketch",
                label: &name,
                secondary: &secondary,
                selected: lit.sheet == Some(sheet.id) && lit.sheet_use == index,
                tip: "Show this sheet",
                ..Default::default()
            },
        );
        if response.clicked {
            pick = Some(path.map_or(Pick::Sheet(sheet.id), |p| {
                Pick::SheetOccurrence(sheet.id, p.clone())
            }));
        }
    }
    pick
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.job.text.clone()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut out);
        }
        out
    }

    fn frame(ctx: &egui::Context, engine: &Engine, events: Vec<egui::Event>) -> Vec<String> {
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(300.0, 1600.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                kit::form(ui, |ui| {
                    show(
                        ui,
                        engine,
                        Lit::default(),
                        &[],
                        &Badges::default(),
                        &mut Default::default(),
                    )
                });
            },
        );
        labels(&output)
    }

    #[test]
    fn the_components_filter_keeps_the_engines_matches_in_rank_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::from_file(sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: sparksmith_core::catalog::synthetic::project(
                24,
                &sparksmith_core::NewBoard::fixture(),
            )?,
            drafts: Default::default(),
        })?;
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        // Flat, so the rank order shows across categories.
        publish_grouping(&ctx, false);
        let all = frame(&ctx, &engine, vec![]);
        assert_eq!(all.iter().filter(|t| t.starts_with("EX-")).count(), 24);

        let set = |text: &str| {
            ctx.data_mut(|d| d.insert_temp(egui::Id::unique(FILTER), text.to_owned()));
        };
        set("res>=10k pkg:0603");
        let shown = frame(&ctx, &engine, vec![]);
        let rows: Vec<&String> = shown.iter().filter(|t| t.starts_with("EX-")).collect();
        assert_eq!(
            rows,
            ["EX-R0603-10K0-F", "EX-R0603-1M00-J", "EX-R0603-22K0-D"]
        );
        assert!(shown.iter().any(|t| t == "3 of 24"), "{shown:?}");
        // A text that does not parse shows its error and keeps the rows of
        // the last one that did; the count matches what is listed.
        set("V>=10k");
        let shown = frame(&ctx, &engine, vec![]);
        assert!(
            shown
                .iter()
                .any(|t| t == "V>=10k: 10 k has no unit of voltage")
        );
        assert_eq!(shown.iter().filter(|t| t.starts_with("EX-")).count(), 3);
        assert!(shown.iter().any(|t| t == "3 of 24"), "{shown:?}");
        set("nothing-like-this");
        let shown = frame(&ctx, &engine, vec![]);
        assert!(shown.iter().any(|t| t == "No components match."));
        assert_eq!(shown.iter().filter(|t| t.starts_with("EX-")).count(), 0);
        assert!(shown.iter().any(|t| t == "0 of 24"), "{shown:?}");
        Ok(())
    }

    /// Beta.2 QA BUG-S3-11: a part's designator, in any case, finds the
    /// component it is placed from (the library search alone reads only
    /// definitions, so "H1" found nothing).
    #[test]
    fn the_components_filter_finds_a_component_by_its_parts_designator()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::showcase()?;
        let project = engine.project();
        let instance = project.instances.first().ok_or("a part")?;
        let name = project
            .library
            .component(instance.component)
            .ok_or("its component")?
            .meta
            .name
            .clone();
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        publish_grouping(&ctx, false);
        let _ = frame(&ctx, &engine, vec![]);
        let text = instance.designator.to_lowercase();
        ctx.data_mut(|d| d.insert_temp(egui::Id::unique(FILTER), text.clone()));
        let shown = frame(&ctx, &engine, vec![]);
        assert!(
            !shown.iter().any(|t| t == "No components match."),
            "{text}: {shown:?}"
        );
        assert!(shown.contains(&name), "{name}: {shown:?}");
        Ok(())
    }

    /// Every configured source is listed; a disabled one keeps its row,
    /// dimmed with the reason, and Manage sources… is always offered.
    #[test]
    fn library_sources_are_listed_with_their_disabled_reason() {
        use crate::library_sources::{SourceView, Status};
        use sparksmith_io::library_folder::Disabled;
        use sparksmith_io::settings::SourceSetting;
        let view = |name: &str, status| SourceView {
            setting: SourceSetting {
                path: format!("/libs/{name}").into(),
                enabled: true,
                writable: false,
                name: None,
            },
            name: name.into(),
            status,
        };
        let sources = vec![
            view("Team parts", Status::Loading),
            view("Old", Status::Disabled(Disabled::UnsupportedFormat(7))),
            view("Gone", Status::Disabled(Disabled::PathMissing)),
            view(
                "Vendor",
                Status::Disabled(Disabled::Malformed("expected value".into())),
            ),
        ];
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut pick = None;
        let output = crate::test_frame::run(&ctx, Default::default(), |ui| {
            kit::form(ui, |ui| pick = show_sources(ui, &sources));
        });
        let shown = labels(&output);
        for text in [
            "Library sources",
            "0 of 4",
            "Team parts",
            "loading…",
            "Old",
            "unsupported format v7",
            "Vendor",
            "unreadable manifest",
            "Gone",
            "path missing",
            "Manage sources…",
        ] {
            assert!(shown.iter().any(|t| t == text), "{text}: {shown:?}");
        }
        assert_eq!(pick, None);
    }

    #[test]
    fn esc_and_the_clear_button_empty_the_filter() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::from_file(sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: sparksmith_core::catalog::synthetic::project(
                24,
                &sparksmith_core::NewBoard::fixture(),
            )?,
            drafts: Default::default(),
        })?;
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let text = || ctx.data(|d| d.get_temp::<String>(egui::Id::unique(FILTER)));
        let field = egui::Id::unique((FILTER, "field"));
        frame(&ctx, &engine, vec![]);
        ctx.memory_mut(|m| m.request_focus(field));
        frame(&ctx, &engine, vec![egui::Event::Text("hdr".into())]);
        assert_eq!(text().as_deref(), Some("hdr"));
        let shown = frame(&ctx, &engine, vec![]);
        assert!(shown.iter().any(|t| t == "8 of 24"), "{shown:?}");
        let esc = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&ctx, &engine, vec![esc]);
        assert_eq!(text().as_deref(), Some(""));
        let shown = frame(&ctx, &engine, vec![]);
        assert!(shown.iter().any(|t| t == "24"), "{shown:?}");
        Ok(())
    }

    /// A right-click on a component or instance row opens its menu and
    /// selects nothing; a row picks what the row's double-click picks, or
    /// locates.
    #[test]
    fn a_rows_right_click_menu_picks() -> Result<(), Box<dyn std::error::Error>> {
        use crate::context_menu::{Run, State};
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let engine = Engine::demo()?;
        let r1 = engine.project().instances[0].clone();
        let mut menu = State::default();
        let run = |events: Vec<egui::Event>, menu: &mut State<MenuTarget>| {
            let mut pick = None;
            let output = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 1200.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    pick = kit::form(ui, |ui| {
                        show(ui, &engine, Lit::default(), &[], &Badges::default(), menu)
                    });
                },
            );
            (crate::kit::text::tests::painted(&output), pick)
        };
        let (painted, _) = run(vec![], &mut menu);
        let row = painted
            .iter()
            .find(|(t, ..)| *t == r1.designator)
            .map(|(_, rect, ..)| rect.center())
            .ok_or("the instance row")?;
        let button = |at, which, pressed| egui::Event::PointerButton {
            pos: at,
            button: which,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        use egui::PointerButton::{Primary, Secondary};
        run(vec![egui::Event::PointerMoved(row)], &mut menu);
        assert_eq!(run(vec![button(row, Secondary, true)], &mut menu).1, None);
        assert_eq!(run(vec![button(row, Secondary, false)], &mut menu).1, None);
        assert_eq!(
            menu.target(),
            Some(&MenuTarget::Instance(r1.id, r1.component.id))
        );
        let (painted, _) = run(vec![], &mut menu);
        let locate = painted
            .iter()
            .find(|(t, ..)| t == "Locate")
            .map(|(_, rect, ..)| rect.center())
            .ok_or("the Locate row")?;
        run(vec![egui::Event::PointerMoved(locate)], &mut menu);
        run(vec![button(locate, Primary, true)], &mut menu);
        assert_eq!(
            run(vec![button(locate, Primary, false)], &mut menu).1,
            Some(Pick::Locate(r1.id))
        );
        assert!(!menu.is_open());
        // A component's row edits it.
        let edit = menu_rows(&ctx, &MenuTarget::Component(r1.component.id));
        let edit = edit.into_iter().flatten().next().ok_or("Edit component")?;
        assert_eq!(edit.label, "Edit component");
        assert_eq!(edit.run, Run::Act(Pick::EditComponent(r1.component.id)));
        // Run 3, finding 21: an instance row offers what its part's menu on
        // the sheet does: Edit component and Delete….
        let rows: Vec<_> = menu_rows(&ctx, &MenuTarget::Instance(r1.id, r1.component.id))
            .into_iter()
            .flatten()
            .map(|e| (e.label, e.run))
            .collect();
        assert!(rows.contains(&(
            "Edit component".into(),
            Run::Act(Pick::EditComponent(r1.component.id))
        )));
        assert!(rows.contains(&("Delete…".into(), Run::Act(Pick::Remove(r1.id)))));
        // A folder's right-click opens a menu of the commands that add to it.
        let (painted, _) = run(vec![], &mut menu);
        let instances = painted
            .iter()
            .find(|(t, ..)| t == "Instances")
            .map(|(_, rect, ..)| rect.center())
            .ok_or("the Instances folder")?;
        run(vec![egui::Event::PointerMoved(instances)], &mut menu);
        run(vec![button(instances, Secondary, true)], &mut menu);
        run(vec![button(instances, Secondary, false)], &mut menu);
        assert_eq!(menu.target(), Some(&MenuTarget::Folder("instances")));
        let (painted, _) = run(vec![], &mut menu);
        let place = painted
            .iter()
            .find(|(t, ..)| t == "Place part")
            .map(|(_, rect, ..)| rect.center())
            .ok_or("the Place part row")?;
        run(vec![egui::Event::PointerMoved(place)], &mut menu);
        run(vec![button(place, Primary, true)], &mut menu);
        assert_eq!(
            run(vec![button(place, Primary, false)], &mut menu).1,
            Some(Pick::Command("schematic.place"))
        );
        // Every folder with a menu names registry commands that exist.
        let registry = crate::commands::Registry::standard();
        for key in [
            "components",
            "schematic",
            "sheets",
            "instances",
            "nets",
            "pcb",
            "placements",
            "tracks",
        ] {
            let rows = menu_rows(&ctx, &MenuTarget::Folder(key));
            assert!(!rows.is_empty(), "{key}");
            for entry in rows.into_iter().flatten() {
                let Run::Act(Pick::Command(id)) = entry.run else {
                    return Err(format!("{key}: {entry:?}").into());
                };
                assert!(registry.get(id).is_some(), "{key}: {id}");
            }
        }
        Ok(())
    }

    /// Precision run finding 3, as in Solidcraft's Browser: a click on a
    /// component row selects it; only a double-click opens it for editing.
    /// The Nets folder counts every net and says how many reach one pin,
    /// and lists those last, so its count agrees with the sheet card's
    /// "Connected nets" (run 3, finding 20).
    #[test]
    fn the_nets_folder_counts_single_pin_nets_and_lists_them_last()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let first = engine.project().instances[0].clone();
        // An unwired resistor: each of its pins is a net of its own.
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Instance(sparksmith_core::InstanceCommand::Place(
                sparksmith_core::instances::NewInstance {
                    sheet: None,
                    component: first.component,
                    designator: Some("R3".into()),
                    properties: vec![],
                    representation: Some(first.representation),
                    unit: Some(sparksmith_core::UnitId(1)),
                    position: Some(crate::schematic_editor::pt([30.0, 0.0])),
                    physical: first.physical,
                },
            )),
        )?;
        let nets = &engine.project().nets;
        let single: Vec<&str> = nets
            .iter()
            .filter(|n| n.terminals.len() < 2)
            .map(|n| n.name.as_str())
            .collect();
        let connected: Vec<&str> = nets
            .iter()
            .filter(|n| n.terminals.len() >= 2)
            .map(|n| n.name.as_str())
            .collect();
        assert!(!single.is_empty() && !connected.is_empty(), "{nets:?}");
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        ctx.data_mut(|d| d.insert_persisted(egui::Id::unique(("browser-open", "nets")), true));
        let shown = frame(&ctx, &engine, vec![]);
        let count = format!("{} · {} single-pin", nets.len(), single.len());
        assert!(shown.contains(&count), "{count}: {shown:?}");
        let at = shown.iter().position(|t| t == "Nets").ok_or("no Nets")?;
        let listed: Vec<&str> = shown
            .iter()
            .skip(at)
            .map(String::as_str)
            .filter(|t| single.contains(t) || connected.contains(t))
            .take(nets.len())
            .collect();
        let expected: Vec<&str> = connected.iter().chain(&single).copied().collect();
        assert_eq!(listed, expected);
        Ok(())
    }

    #[test]
    fn a_click_selects_a_component_and_a_double_click_edits_it() {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let id = DefinitionId(7);
        let at = egui::pos2(60.0, 12.0);
        let mut picks = Vec::new();
        let mut time = 0.0;
        let mut row = |events: Vec<egui::Event>, picks: &mut Vec<Option<Pick>>| {
            time += 0.05;
            crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(300.0, 200.0),
                    )),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let response = kit::tree_row(
                        ui,
                        egui::Id::unique("component"),
                        &Row {
                            label: "Resistor",
                            ..Default::default()
                        },
                    );
                    picks.push(component_pick(&response, id));
                },
            );
        };
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        row(vec![egui::Event::PointerMoved(at)], &mut picks);
        row(vec![button(true)], &mut picks);
        row(vec![button(false)], &mut picks);
        row(vec![button(true)], &mut picks);
        row(vec![button(false)], &mut picks);
        let picked: Vec<Pick> = picks.into_iter().flatten().collect();
        assert_eq!(
            picked,
            vec![Pick::Component(id), Pick::EditComponent(id)],
            "click selects, the second click of a double-click edits"
        );
    }

    #[test]
    fn browser_boards_unobtrusive_on_single_and_expanded_on_multi_with_assemblies()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let single_rows = vec![BoardRowInfo {
            id: "main".into(),
            name: "Main".into(),
            active: true,
            dirty: false,
            size_label: "60 × 40 mm".into(),
        }];
        let single_ws = WorkspaceSummary {
            boards: &single_rows,
            assemblies: &[],
            mechanical: &[],
        };
        let ctx = egui::Context::default();
        let out_single = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 1400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let mut menu = crate::context_menu::State::default();
                kit::form(ui, |ui| {
                    let _ = show_with_workspace(
                        ui,
                        &engine,
                        Lit::default(),
                        &[],
                        &Badges::default(),
                        &mut menu,
                        Some(&single_ws),
                    );
                });
            },
        );
        let single_text = labels(&out_single);
        assert!(single_text.iter().any(|l| l == "Boards"));
        // Collapsed by default on 1-board projects so `+ Add Board…` stays unobtrusive.
        assert!(!single_text.iter().any(|l| l == "+ Add Board…"));

        // Multi-board project auto-expands Boards and renders Assemblies & Mechanical.
        let multi_rows = vec![
            BoardRowInfo {
                id: "main".into(),
                name: "Main".into(),
                active: true,
                dirty: true,
                size_label: "60 × 40 mm".into(),
            },
            BoardRowInfo {
                id: "sensor".into(),
                name: "Sensor".into(),
                active: false,
                dirty: false,
                size_label: "30 × 20 mm".into(),
            },
        ];
        let assemblies = vec![AssemblyManifestEntry {
            id: "sys".into(),
            name: "System Assembly".into(),
            path: "assemblies/system.json".into(),
        }];
        let mechanical = vec![MechanicalManifestEntry {
            id: "frame".into(),
            path: "mechanical/frame.sc".into(),
        }];
        let multi_ws = WorkspaceSummary {
            boards: &multi_rows,
            assemblies: &assemblies,
            mechanical: &mechanical,
        };
        let out_multi = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(320.0, 1400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let mut menu = crate::context_menu::State::default();
                kit::form(ui, |ui| {
                    let _ = show_with_workspace(
                        ui,
                        &engine,
                        Lit::default(),
                        &[],
                        &Badges::default(),
                        &mut menu,
                        Some(&multi_ws),
                    );
                });
            },
        );
        let multi_text = labels(&out_multi);
        assert!(multi_text.iter().any(|l| l == "Boards"));
        assert!(multi_text.iter().any(|l| l == "Main"));
        assert!(multi_text.iter().any(|l| l == "Sensor"));
        assert!(multi_text.iter().any(|l| l == "+ Add Board…"));
        assert!(multi_text.iter().any(|l| l == "Assemblies"));
        assert!(multi_text.iter().any(|l| l == "System Assembly"));
        assert!(multi_text.iter().any(|l| l == "Mechanical"));

        // Board right-click menu offers Switch, Rename, Duplicate, and Remove.
        let rows = menu_rows(
            &ctx,
            &MenuTarget::Board {
                id: "sensor".into(),
                can_remove: true,
            },
        );
        let menu_labels: Vec<&str> = rows
            .iter()
            .filter_map(|r| r.as_ref().map(|e| e.label.as_str()))
            .collect();
        assert_eq!(
            menu_labels,
            vec![
                "Switch to board",
                "Rename board…",
                "Duplicate board…",
                "Remove board…",
            ]
        );
        Ok(())
    }
}
