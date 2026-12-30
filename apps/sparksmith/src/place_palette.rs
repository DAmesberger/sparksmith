//! The Schematic editor's Place palette: a searchable sheet over the
//! project's component lineages. Every result list comes from the engine's
//! `library.search` query and every preview from `library.inspect`; the
//! palette only returns what the user chose. The editor turns that into the
//! ordinary `component.place` operation.
//!
//! Rows from library folders (S3) follow the project's, each folder under
//! its own `LIBRARY · <name>` caption. Enter on one asks the app for
//! `library.place_from`; when the project holds another revision of that
//! lineage the sheet offers Keep both / Update project copy / Cancel
//! inline. Cmd+D marks the highlighted row a favourite; favourites and
//! recents rank after the match tier and are kept per user by the app.
//! Below every component, "From generator" lists the generator presets
//! the same text finds (`generators::find_presets`, slice D1); choosing one
//! asks the editor to make the component with its generator and arm its
//! placement. A text that reads as an on-demand generic part
//! (`generators::find_generic`) lists that part too: first when the
//! project holds it, else after the project's components, "not yet
//! created". Choosing one needs no form; one an older generator version
//! made opens the generator form, which says what making it again does. Library folder rows follow
//! everything the project can make itself.
//!
//! In *assign mode* the same search chooses a manufacturer part for one or
//! more instances, as the docked Choose part dialog
//! ([`PlacePalette::choose_dialog`], docs/sidebar-ia.md "Dialogs and
//! reviews"): it opens pre-filled with `kind:part` and the instances'
//! requirements, lists the fitting Parts, and Choose returns the Part,
//! which the editor turns into one `instance.assign_part`. A refusal comes
//! back to the dialog's refusal row; success closes it with a toast.
use crate::generator_gallery;
use crate::generators::{self, Found, Shelf};
use crate::kit::dialog::{DialogAction, DialogPanel};
use crate::kit::severity::Level;
use crate::kit::toast::ToastAction;
use crate::kit::{self, Tone};
use crate::library_sources::FolderPick;
use crate::refusal::{self, Origin};
use egui::{Rect, Ui, pos2};
use sparksmith_automation::part_files::{self, BuiltinPart};
use sparksmith_core::catalog::generic::generators::{GeneratorCandidate, PresetHit};
use sparksmith_core::catalog::{
    self, CatalogContext, CatalogEntry, EntryKey, Hit, ItemReport, MAX_CONTEXT, MAX_QUERY,
    MatchChip, MatchChipKind, SearchReport, Source, UpdateAvailable,
};
use sparksmith_core::ids::{LibraryId, SourceLineageId};
use sparksmith_core::issues::MAX_TITLE;
use sparksmith_core::library::generated::Standing;
use sparksmith_core::library::import::OtherRevision;
use sparksmith_core::library::names::readable_provenance;
use sparksmith_core::{
    ComponentRef, DefinitionId, DefinitionKind, Engine, Id, PartRef, Query, QueryResult, Revision,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::collections::BTreeMap;

/// Rows one search asks for.
const ROWS: usize = 40;
/// A search that found nothing: a bare value names no part until a package
/// or a type joins it.
const NO_MATCH: &str = "No component or generated part matches; add a package or type: 10k 0603";
/// Key names are spelled out: the bundled fonts have no ⏎ or ⇧ glyphs.
const KEYS: &str = if cfg!(target_os = "macos") {
    "↑↓ move   Enter place   Shift+Enter place & keep open   click pick   Cmd+D favourite   Esc close"
} else {
    "↑↓ move   Enter place   Shift+Enter place & keep open   click pick   Ctrl+D favourite   Esc close"
};
/// The footer on a library folder row: a click places it like Enter, and
/// a folder Part places its component with the Part assigned.
const KEYS_FOLDER: &str = if cfg!(target_os = "macos") {
    "↑↓ move   Enter place   Shift+Enter place & keep open   Cmd+D favourite   Esc close"
} else {
    "↑↓ move   Enter place   Shift+Enter place & keep open   Ctrl+D favourite   Esc close"
};
/// The footer on a template row.
const KEYS_TEMPLATE: &str = "↑↓ move   Enter create and place   click pick   Esc close";
/// The footer on a generic part that is not yet created, and on one that is.
const KEYS_GENERIC_NEW: &str = "↑↓ move   Enter create and place   click pick   Esc close";
const KEYS_GENERIC: &str = "↑↓ move   Enter place   click pick   Esc close";
/// The footer on a generic part an older generator version made.
const KEYS_GENERIC_UPDATE: &str = "↑↓ move   Enter review making it again   Esc close";
/// The heading of the generic parts not yet in the project.
const GENERIC_HEADING: &str = "Generic parts";
/// The heading of the shipped library's parts the text names: components,
/// package bodies and mechanical parts.
const BUILTIN_HEADING: &str = "Shipped parts";
/// The footer on a shipped mechanical part: it is placed on the board.
const KEYS_BUILTIN: &str = "↑↓ move   Enter place on the board   click pick   Esc close";
/// The footer on a shipped component: it is placed in the schematic.
const KEYS_BUILTIN_COMPONENT: &str = "↑↓ move   Enter place   click pick   Esc close";
/// The footer when PCB → Place highlights an electrical part (DD1).
const KEYS_PLACE_IN_SCHEMATIC: &str =
    "↑↓ move   Enter: Place in Schematic   click pick   Esc close";
/// The footer while the other-revision choice is open.
const KEYS_CHOICE: &str = "Enter update project copy   Esc cancel";
/// The footer while nothing can be placed.
const KEYS_IDLE: &str = "↑↓ move   Esc close";
/// The Choose part dialog's panel id: its refusals come back here.
pub const CHOOSE_DIALOG: &str = "choose-part";
/// The Choose part dialog's filter hint and its tooltip.
const CHOOSE_HINT: &str = "Filter by value: res=10k, tol<=1%, mpn:EX-";
const CHOOSE_TIP: &str = "Results are manufacturer parts of these instances' component. Field values filter by meaning: res=10k, V>=16, tol<=1%. mpn: matches part numbers only.";
/// The footer of Place mode on a Part row.
const KEYS_PART: &str =
    "↑↓ move   Parts are assigned, not placed: use Choose… on an instance   Esc close";
/// Why Enter on a Part row places nothing.
const PART_NOT_PLACED: &str =
    "Parts are assigned, not placed: place the component, then use Choose… on the instance.";

/// Why a part chosen from the PCB workspace was not placed: only parts
/// without pins (fiducials, mounting holes, logos) go on the board alone.
pub fn board_refusal(name: &str) -> String {
    format!("{name} has pins: place it on the schematic, then Update PCB.")
}

/// What the palette is choosing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// A component to place.
    #[default]
    Place,
    /// A manufacturer part for these instances.
    Assign { instances: Vec<Id> },
}

/// Unified placement decision for the currently highlighted row in
/// [`PlacePalette`], shared by footer text, click, and Enter across project
/// parts, built-ins, presets, generic candidates, and library folders (`DD1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacementEligibility {
    /// Places directly in the active workspace (Schematic when `!for_board`, or
    /// directly on the PCB as a board-only mechanical part when `for_board`).
    Direct,
    /// Opened from the PCB workspace (`for_board == true`), but this part is
    /// electrical (has pins) and transitions cleanly into Schematic placement
    /// while preserving query values and physical choice.
    PlaceInSchematic,
    /// Cannot be placed directly (e.g. a manufacturer Part row, a 3D package
    /// body file, an invalid generic, or a component with no symbol).
    Unavailable,
}

/// Target part requested by a `sparksmith://open/part/{folder}/{name}[?version={ver}]`
/// deep link (`HD2`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeepLinkPartTarget {
    pub folder: String,
    pub name: String,
    pub version: Option<String>,
}

/// Whether a shipped generator produces a board-only mechanical part with zero
/// electrical terminals (e.g. fiducials, mounting holes).
fn is_board_only_generator(generator: &str) -> bool {
    matches!(
        generator.to_ascii_lowercase().as_str(),
        "fiducial" | "mounting-hole" | "mounting_hole" | "hole" | "logo"
    )
}

/// Whether `component` in `project` has at least one schematic symbol unit to
/// place (used to classify electrical parts in PCB → Place).
fn has_schematic_symbol(project: &sparksmith_core::Project, component: ComponentRef) -> bool {
    let Some(comp) = project.library.component(component) else {
        return false;
    };
    comp.definition.representations.iter().any(|rep| {
        project
            .library
            .symbol(*rep)
            .is_some_and(|sym| !sym.definition.units.is_empty())
    })
}

/// Strict classification of a catalog row against a deep-link
/// [`DeepLinkPartTarget`] (`F7`).
///
/// Only [`Self::Exact`] may be confirmed as `"Selected <identity>@<version>"`.
/// Missing versions and similarly named rows are classified separately as
/// alternatives and never advertised as the requested selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatalogTargetMatch {
    /// Exact part identity (`folder/name`) AND exact requested version (when
    /// a version was requested).
    Exact,
    /// Exact part identity (`folder/name`), but a different revision/version
    /// than requested.
    OtherVersion,
    /// Related candidate (same publisher or matching/similar name), not the
    /// exact requested part.
    Alternative,
    /// Unrelated row.
    None,
}

fn format_target_label(target: &DeepLinkPartTarget) -> String {
    match target
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(ver) => format!("{}/{}@{ver}", target.folder, target.name),
        None => format!("{}/{}", target.folder, target.name),
    }
}

fn version_matches_exact(
    entry: &CatalogEntry,
    published_version: Option<&str>,
    requested: &str,
) -> bool {
    let trimmed = requested.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(published) = published_version.map(str::trim).filter(|v| !v.is_empty()) {
        return published.eq_ignore_ascii_case(trimmed);
    }
    if let Ok(wanted_rev) = trimmed.parse::<u32>() {
        return entry.revision.is_some_and(|r| r.0 == wanted_rev);
    }
    false
}

fn identity_matches_exact(online_id: Option<&str>, target: &DeepLinkPartTarget) -> bool {
    let folder = target.folder.trim();
    let name = target.name.trim();
    if folder.is_empty() || name.is_empty() {
        return false;
    }
    let Some(id) = online_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return false;
    };
    let full_id = format!("{folder}/{name}");
    id.eq_ignore_ascii_case(&full_id)
}

fn is_related_alternative(
    entry: &CatalogEntry,
    online_id: Option<&str>,
    rows: &RowContext,
    target: &DeepLinkPartTarget,
) -> bool {
    if let Some(id) = online_id
        && let Some((pub_slug, part_slug)) = id.split_once('/')
        && (pub_slug.eq_ignore_ascii_case(&target.folder)
            || part_slug
                .to_ascii_lowercase()
                .contains(&target.name.to_ascii_lowercase()))
    {
        return true;
    }
    let wanted_lower = target.name.to_ascii_lowercase();
    if entry.name.to_ascii_lowercase().contains(&wanted_lower)
        || entry
            .mpn
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains(&wanted_lower))
    {
        return true;
    }
    match entry.source {
        Source::Library(lib) | Source::Online(lib) => rows
            .names
            .get(&lib)
            .is_some_and(|n| n.eq_ignore_ascii_case(&target.folder)),
        Source::Project => entry
            .manufacturer
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case(&target.folder)),
    }
}

fn classify_catalog_target(
    entry: &CatalogEntry,
    online_id: Option<&str>,
    published_version: Option<&str>,
    rows: &RowContext,
    target: &DeepLinkPartTarget,
) -> CatalogTargetMatch {
    if identity_matches_exact(online_id, target) {
        match target
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            Some(ver) => {
                if version_matches_exact(entry, published_version, ver) {
                    CatalogTargetMatch::Exact
                } else {
                    CatalogTargetMatch::OtherVersion
                }
            }
            None => CatalogTargetMatch::Exact,
        }
    } else if is_related_alternative(entry, online_id, rows, target) {
        CatalogTargetMatch::Alternative
    } else {
        CatalogTargetMatch::None
    }
}

/// What the user chose in the palette.
#[derive(Clone, Debug, PartialEq)]
pub enum PaletteAction {
    /// Place this revision now; keep the palette open with Shift+Enter.
    Place {
        component: ComponentRef,
        /// Explicit package/footprint choice (required when the component
        /// offers more than one implementation/footprint).
        physical: Option<sparksmith_core::model::PhysicalChoice>,
        keep_open: bool,
    },
    /// Arm the Place tool with this revision; clicking the sheet places it.
    Pick {
        component: ComponentRef,
        physical: Option<sparksmith_core::model::PhysicalChoice>,
    },
    /// Assign mode: pin this Part on these instances.
    Assign { instances: Vec<Id>, part: PartRef },
    /// Assign mode: the Part is for a newer revision of the instances'
    /// component; review updating them to `target` with the Part assigned,
    /// as one transaction.
    UpdateAndAssign {
        instances: Vec<Id>,
        part: PartRef,
        target: ComponentRef,
    },
    /// A generator preset: make the component from it, then arm placement.
    /// `query` is the search that found it, for the form if it takes one.
    FromTemplate { hit: Box<PresetHit>, query: String },
    /// A generic part: arm its placement, creating it first if needed, and
    /// give each placed instance the values the text named.
    Generic(Box<GeneratorCandidate>),
    /// Opened from PCB → Place (`for_board == true`), but the chosen item is
    /// electrical: transition cleanly to Schematic and execute the wrapped
    /// placement action without mutating the board first (`DD1`).
    PlaceInSchematic(Box<PaletteAction>),
    /// Esc: the palette closed without a choice.
    Close,
}

/// What the palette leaves for the app, which owns settings, folders and
/// the engine (see [`PlacePalette::take_events`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteEvent {
    /// An entry was placed, picked or assigned: remember it as recent.
    Used(EntryKey),
    /// Cmd+D: mark or unmark a favourite.
    ToggleFavourite(EntryKey),
    /// Place a library folder entry through `library.place_from`.
    PlaceFrom {
        pick: FolderPick,
        other_revision: OtherRevision,
    },
    /// "Update project copy": import the folder revision, then review
    /// updating the project's instances to it.
    UpdateProjectCopy(FolderPick),
    /// Choose part on a folder Part: import it and assign it to these
    /// instances, as one undo step.
    AssignFrom {
        pick: FolderPick,
        instances: Vec<Id>,
    },
    /// Open the Library sources card.
    ManageSources,
    /// A shipped mechanical part file, by name: place it on the board
    /// (PCB Layout's Place 3D part… at that part).
    PlacePartFile(String),
}

/// What rows say about the project around them, rebuilt with the results:
/// how many instances pin each revision of a lineage, which revision of a
/// folder lineage the project holds, and the folders' names.
#[derive(Clone, Debug, Default)]
pub struct RowContext {
    usage: BTreeMap<DefinitionId, BTreeMap<Revision, usize>>,
    copies: BTreeMap<(LibraryId, SourceLineageId), Revision>,
    names: BTreeMap<LibraryId, String>,
}

impl RowContext {
    fn of(project: &sparksmith_core::Project, context: &CatalogContext) -> Self {
        let mut usage: BTreeMap<DefinitionId, BTreeMap<Revision, usize>> = BTreeMap::new();
        for instance in &project.instances {
            *usage
                .entry(instance.component.id)
                .or_default()
                .entry(instance.component.revision)
                .or_default() += 1;
            if let Some(part) = instance.part {
                *usage
                    .entry(part.id)
                    .or_default()
                    .entry(part.revision)
                    .or_default() += 1;
            }
        }
        let mut copies: BTreeMap<(LibraryId, SourceLineageId), Revision> = BTreeMap::new();
        for record in &project.library.origins {
            let slot = copies
                .entry((record.origin.library, record.origin.lineage))
                .or_insert(record.local.revision);
            *slot = (*slot).max(record.local.revision);
        }
        Self {
            usage,
            copies,
            names: context
                .sources
                .iter()
                .map(|s| (s.library, s.name.clone()))
                .collect(),
        }
    }

    fn name(&self, library: LibraryId) -> String {
        self.names
            .get(&library)
            .cloned()
            .unwrap_or_else(|| "a library".into())
    }
}

/// Results of one query text at one document revision.
struct Results {
    revision: u64,
    /// The app's and the palette's own context generations.
    context: (u64, u64),
    query: String,
    report: Result<SearchReport, String>,
    /// Place mode: the template rows below the components.
    templates: Found,
    /// Place mode: the generic parts the text reads as.
    generic: Vec<GeneratorCandidate>,
    /// Place mode: the shipped library's part files the text names.
    builtins: Vec<&'static BuiltinPart>,
    /// The rows the highlight moves over, top to bottom.
    order: Vec<Slot>,
    /// Place mode: terms dropped by relaxed fallback (`SearchReport::ignored`).
    ignored: Vec<String>,
    /// Place mode: typo-corrected query suggestion (`SearchReport::did_you_mean`).
    did_you_mean: Option<String>,
    /// Assign mode: compatible Parts that require updating instances to a newer component revision.
    assign_upgrades: Vec<(Hit, ComponentRef)>,
    /// Assign mode: Parts of the same component lineage that do NOT fit (e.g. wrong package/binding or spec), with exact reason.
    assign_mismatches: Vec<(Hit, String)>,
}

/// What one text finds: components, template rows and generic parts.
struct Lookup {
    report: Result<SearchReport, String>,
    templates: Found,
    generic: Vec<GeneratorCandidate>,
    builtins: Vec<&'static BuiltinPart>,
    assign_upgrades: Vec<(Hit, ComponentRef)>,
    assign_mismatches: Vec<(Hit, String)>,
}

impl Lookup {}

/// One row of the result list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Hit(usize),
    /// Assign mode: a compatible Part targeting a newer component revision (`Results::assign_upgrades`).
    Upgrade(usize),
    Generic(usize),
    Template(usize),
    /// A shipped part file (`Results::builtins`).
    Builtin(usize),
    /// An online registry row (`Online::reply`).
    Online(usize),
}

/// The captioned groups of the result list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Group {
    /// The project's (0) or the `i`th folder's (`i + 1`) entries.
    Entries(usize),
    Generic,
    Template,
    Builtin,
    Online,
}

/// The list's order: the project's parts (a generic part it holds first), the
/// generic parts it could make, the template rows, then library folders.
fn row_order(
    hits: &[Hit],
    generic: &[GeneratorCandidate],
    templates: &[PresetHit],
    builtins: usize,
    context: &CatalogContext,
) -> Vec<Slot> {
    let held = |c: &GeneratorCandidate| c.component().is_some();
    let in_project = |h: &&Hit| group_of(&h.entry, context) == 0;
    let index_of = |g: &[GeneratorCandidate], keep: &dyn Fn(&GeneratorCandidate) -> bool| {
        (0..g.len())
            .filter(|i| g.get(*i).is_some_and(keep))
            .map(Slot::Generic)
            .collect::<Vec<_>>()
    };
    let mut order = index_of(generic, &held);
    order.extend(
        hits.iter()
            .enumerate()
            .filter(|(_, h)| in_project(h))
            .map(|(i, _)| Slot::Hit(i)),
    );
    order.extend(index_of(generic, &|c| !held(c)));
    order.extend((0..templates.len()).map(Slot::Template));
    order.extend(
        hits.iter()
            .enumerate()
            .filter(|(_, h)| !in_project(h))
            .map(|(i, _)| Slot::Hit(i)),
    );
    order.extend((0..builtins).map(Slot::Builtin));
    order
}

/// The online registry's side of the palette: what was asked, as which
/// generation, and the newest reply (registry R0 §10).
#[derive(Default)]
struct Online {
    /// The registry's name while one is turned on.
    name: Option<String>,
    generation: u64,
    /// The text last asked.
    asked: Option<String>,
    /// Explicit "Search with AI" natural-language request queued for `app.rs`.
    nl_pending: Option<(u64, String)>,
    reply: Option<crate::online_library::OnlineSearch>,
}

impl Online {
    /// The reply's rows when it answers `text`.
    fn rows(&self, text: &str) -> &[sparksmith_automation::session::online::OnlineHit] {
        match &self.reply {
            Some(reply) if reply.text == text => {
                reply.result.as_ref().map_or(&[], |r| r.results.as_slice())
            }
            _ => &[],
        }
    }
    /// The registry's line under the list: searching, offline with the
    /// index date, or why it did not answer.
    fn status_line(&self, text: &str) -> Option<String> {
        let name = self.name.as_ref()?;
        if text.trim().is_empty() {
            return None;
        }
        if self.pending(text) {
            return Some(format!("Searching {name}…"));
        }
        match &self.reply.as_ref()?.result {
            Ok(report) => report
                .offline
                .as_ref()
                .map(|date| format!("{name} is offline: results from the {date}")),
            Err(error) => Some(format!("{name}: {error}")),
        }
    }

    /// Asked and not yet answered.
    fn pending(&self, text: &str) -> bool {
        self.name.is_some()
            && !text.trim().is_empty()
            && self.reply.as_ref().is_none_or(|r| r.text != text)
    }
}

/// Minimum cosine similarity for offline sparse-hit semantic fallback over
/// `library/help/model/`.
const SEMANTIC_MIN_COSINE: f32 = 0.42;

/// Lazily loaded offline static embedding model (`library/help/model/`) for
/// sparse-hit descriptive prose fallback.
fn semantic_model() -> Option<&'static sparksmith_help_search::Model> {
    static MODEL: std::sync::OnceLock<Option<sparksmith_help_search::Model>> =
        std::sync::OnceLock::new();
    MODEL
        .get_or_init(|| {
            if cfg!(test) {
                return None;
            }
            let library = sparksmith_io::shipped::ShippedLibrary::locate().ok()?;
            let files = sparksmith_io::help::model(&library).ok()??;
            sparksmith_help_search::Model::read(&files.tokenizer, &files.weights, &files.config)
                .ok()
        })
        .as_ref()
}

/// Whether `text` is a descriptive prose query eligible for offline sparse-hit
/// semantic fallback (at least two alphabetic words, no filter operators or
/// MPN-like alphanumeric part codes).
fn is_descriptive_prose(text: &str) -> bool {
    if text.contains([':', '<', '>', '=', '"']) {
        return false;
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() < 2 {
        return false;
    }
    let alpha_words = words
        .iter()
        .filter(|w| w.len() >= 3 && w.chars().all(|c| c.is_alphabetic() || c == '-'))
        .count();
    alpha_words >= 2
}

/// Cached offline semantic index over the current catalog entries, built
/// lazily on the first sparse descriptive prose query.
struct SemanticFallback {
    revision: u64,
    context_generation: u64,
    search: sparksmith_help_search::Search,
    entries: Vec<CatalogEntry>,
}

impl SemanticFallback {
    fn build(
        engine: &Engine,
        context: &CatalogContext,
        revision: u64,
        context_generation: u64,
        model: &sparksmith_help_search::Model,
    ) -> Option<Self> {
        let mut entries = catalog::entries(engine.project(), engine.drafts());
        for source in &context.sources {
            entries.extend(source.entries.iter().cloned());
        }
        entries.retain(|e| e.revision.is_some());
        if entries.is_empty() {
            return None;
        }
        let mut index = sparksmith_core::help::Index::new();
        for (i, entry) in entries.iter().enumerate() {
            let Ok(id) = format!("guide/part-{i}").parse::<sparksmith_core::help::HelpId>() else {
                continue;
            };
            let mut keywords = entry.packages.clone();
            if let Some(mfr) = &entry.manufacturer {
                keywords.push(mfr.clone());
            }
            for f in &entry.fields {
                keywords.push(format!("{} {}", f.label, f.text));
            }
            index.insert(
                id.clone(),
                sparksmith_core::help::HelpEntry {
                    id,
                    title: entry.name.clone(),
                    summary: entry.description.clone(),
                    since: String::new(),
                    facts: sparksmith_core::help::Facts::Guide,
                    body: Vec::new(),
                    related: Vec::new(),
                    keywords,
                },
            );
        }
        let search = sparksmith_help_search::Search::new(&index, Some(model)).ok()?;
        Some(Self {
            revision,
            context_generation,
            search,
            entries,
        })
    }

    fn query(&self, text: &str, limit: usize) -> Vec<CatalogEntry> {
        let Some(cosine) = self.search.closest(text) else {
            return Vec::new();
        };
        if cosine < SEMANTIC_MIN_COSINE {
            return Vec::new();
        }
        let found = self
            .search
            .search(text, sparksmith_help_search::Audience::People, &[], limit);
        found
            .hits
            .iter()
            .filter_map(|id| {
                let idx: usize = id.name().strip_prefix("part-")?.parse().ok()?;
                self.entries.get(idx).cloned()
            })
            .collect()
    }
}

#[derive(Default)]
pub struct PlacePalette {
    open: bool,
    query: String,
    highlighted: usize,
    focus: bool,
    /// The highlighted row changed: scroll it into view.
    scroll: bool,
    results: Option<Results>,
    preview: Option<(u64, ComponentRef, Result<ItemReport, String>)>,
    /// Favourites, recents and folder catalogs, set by the app.
    context: CatalogContext,
    context_generation: u64,
    /// The shipped generators (slice D1), and whether the last search saw
    /// them read.
    shelf: Shelf,
    shelf_seen: bool,
    /// Library folders are still being read: an empty result says
    /// "Searching…", not "No component matches".
    loading: bool,
    /// Bumped by this palette's own favourite and recent changes, so the
    /// ranking follows them before the app reports back.
    local_generation: u64,
    events: Vec<PaletteEvent>,
    /// `library.place_from` refused another project revision: the pick and
    /// the engine's message, while Keep both / Update / Cancel is offered.
    choice: Option<(FolderPick, String)>,
    /// Counts openings and query changes; it salts the result list so each
    /// starts scrolled to the top.
    generation: u64,
    /// Why the last Enter or click placed nothing, shown under the field.
    notice: Option<String>,
    mode: Mode,
    /// Assign mode: the component revisions of the target instances.
    targets: Vec<ComponentRef>,
    /// What the rows say about the project, rebuilt with the results.
    rows: RowContext,
    /// Choose part: the dialog was just opened; its body starts at the top.
    reset: bool,
    /// Choose part: the highlighted Part's details are folded away.
    folded: bool,
    /// Choose part: every fitting Part is listed, not the first eight.
    show_all: bool,
    /// Choose part: an assignment was returned at this document revision;
    /// the next frame closes on success or shows the refusal. The text is
    /// the success toast.
    submitted: Option<(u64, String)>,
    /// Choose part: the engine's refusal of the last Choose.
    refusal: Option<String>,
    /// The online registry's rows, merged after every local one.
    online: Online,
    /// The highlighted part's turning 3D body, footprint and symbol, read
    /// and rendered off the UI thread (`crate::part_preview`).
    previews: crate::part_preview::PartPreviews,
    /// Reads a folder's or the registry's bundle on the preview worker;
    /// set by the app with the sources it has.
    bundles: Option<(u64, BundleLoader)>,
    /// Opened from the PCB workspace (`pcb.place`): a choice goes on the
    /// board as a board-only part, so only parts without pins are placed;
    /// shipped components and library folder entries go through the
    /// schematic.
    board: bool,
    /// Lazy offline sparse-hit semantic fallback index over `library/help/model/`.
    semantic: Option<SemanticFallback>,
    /// Explicit package/footprint selection per published component revision
    /// (required when a component offers multiple distinct bindings/footprints).
    selected_physical: BTreeMap<ComponentRef, sparksmith_core::model::PhysicalChoice>,
    /// Target part from a `sparksmith://open/part/{folder}/{name}` deep link
    /// (`HD2`): automatically highlights the matching local/online row as
    /// results arrive.
    part_target: Option<DeepLinkPartTarget>,
}

/// Reads one library root's bundle (folder, shipped or registry); runs off
/// the UI thread.
pub type BundleLoader = std::sync::Arc<
    dyn Fn(FolderPick) -> Result<sparksmith_core::library::Bundle, String> + Send + Sync,
>;

/// What the Choose part dialog returned.
#[derive(Clone, Debug, PartialEq)]
pub enum ChooseAction {
    /// Pin this Part on these instances: one `instance.assign_part`.
    Assign { instances: Vec<Id>, part: PartRef },
    /// The Part is for a newer revision of the instances' component:
    /// review updating them to `target` with the Part assigned.
    UpdateAndAssign {
        instances: Vec<Id>,
        part: PartRef,
        target: ComponentRef,
    },
    /// New Part for these values…: the component lineage and its values.
    NewPart(crate::schematic_editor::NewPartRequest),
    /// Cancel, the header's close or Esc.
    Cancel,
}

impl PlacePalette {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Open with an empty query, ready for typing.
    pub fn open(&mut self) {
        self.mode = Mode::Place;
        self.board = false;
        self.part_target = None;
        self.reopen(String::new());
    }

    /// Open pre-filtered to `query` (e.g. from `sparksmith://library?q=...`).
    pub fn open_for_query(&mut self, query: String) {
        self.mode = Mode::Place;
        self.board = false;
        self.part_target = None;
        self.online.asked = None;
        self.online.reply = None;
        self.reopen(query);
    }

    /// Open pre-filtered to a Hub deep-link part target (`folder/name` and
    /// optional revision), triggering local + online lookup and automatically
    /// highlighting the matching row when results arrive (`HD2`).
    pub fn open_part_target(&mut self, folder: String, name: String, version: Option<String>) {
        self.mode = Mode::Place;
        self.board = false;
        self.online.asked = None;
        self.online.reply = None;
        self.reopen(name.clone());
        let target = DeepLinkPartTarget {
            folder,
            name,
            version,
        };
        let label = format_target_label(&target);
        self.notice = Some(format!("Looking up {label}…"));
        self.part_target = Some(target);
    }

    /// Active deep-link part target, if opened via [`Self::open_part_target`].
    #[cfg(test)]
    pub fn part_target(&self) -> Option<&DeepLinkPartTarget> {
        self.part_target.as_ref()
    }

    /// Current status notice shown at the top of the palette (tests).
    #[cfg(test)]
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// Refresh results immediately against `engine` (used on deep-link dispatch
    /// and in tests so selection updates before the next paint frame).
    pub fn refresh_now(&mut self, engine: &Engine) {
        self.refresh(engine);
    }

    /// Open from the PCB workspace: board-only mechanical parts place directly
    /// on the board, while electrical parts transition to Schematic (`DD1`).
    pub fn open_for_board(&mut self) {
        self.open();
        self.board = true;
    }

    /// Update whether the palette is targeting the PCB workspace.
    pub fn set_for_board(&mut self, board: bool) {
        self.board = board;
    }

    /// Whether the palette was opened from the PCB workspace.
    pub fn for_board(&self) -> bool {
        self.board
    }

    /// Open in assign mode for `instances`, with `query` (`kind:part` and
    /// their requirements) typed in.
    pub fn open_assign(&mut self, query: String, instances: Vec<Id>) {
        self.mode = Mode::Assign { instances };
        self.results = None;
        self.reopen(query);
        self.reset = true;
        self.folded = false;
        self.show_all = false;
        self.submitted = None;
        self.refusal = None;
    }

    /// Whether the Choose part dialog is open (assign mode).
    pub fn choosing(&self) -> bool {
        self.open && matches!(self.mode, Mode::Assign { .. })
    }

    #[cfg(test)]
    pub fn mode(&self) -> &Mode {
        &self.mode
    }

    /// The text typed.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The text searched. Assign mode reads a group's `implements:id/rev`
    /// as the whole lineage, so a Part for a newer revision stays listed:
    /// its row is flagged and offers the reviewed update-and-assign.
    fn search_text(&self) -> String {
        if !matches!(self.mode, Mode::Assign { .. }) {
            return self.query.clone();
        }
        self.query
            .split(' ')
            .map(|term| match term.split_once('/') {
                Some((lineage, _)) if lineage.starts_with("implements:") => lineage,
                _ => term,
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn reopen(&mut self, query: String) {
        self.open = true;
        self.query = query;
        self.focus = true;
        self.highlighted = 0;
        self.generation = self.generation.wrapping_add(1);
        self.scroll = true;
        self.notice = None;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.focus = false;
        self.choice = None;
        // Replies still on the way are for a closed sheet.
        self.online.generation = self.online.generation.wrapping_add(1);
        self.online.asked = None;
        self.online.reply = None;
    }

    /// Another document was opened: the palette closes and drops what it
    /// searched, chose and sent for the old one. The person's sources, the
    /// shipped generators and the previews already drawn stay; the counters
    /// go on, so an answer still on the way is never taken for a new one's.
    pub fn document_opened(&mut self) {
        let mut old = std::mem::take(self);
        old.previews.evict_project_entries();
        *self = Self {
            context: old.context,
            context_generation: old.context_generation,
            shelf: old.shelf,
            shelf_seen: old.shelf_seen,
            loading: old.loading,
            local_generation: old.local_generation,
            generation: old.generation.wrapping_add(1),
            online: Online {
                name: old.online.name,
                generation: old.online.generation.wrapping_add(1),
                ..Online::default()
            },
            previews: old.previews,
            bundles: old.bundles,
            ..Self::default()
        };
    }

    /// How the preview reads library bundles; `generation` changes with
    /// the sources, and `loader` is only built then.
    pub fn set_bundle_loader(&mut self, generation: u64, loader: impl FnOnce() -> BundleLoader) {
        if self.bundles.as_ref().is_none_or(|(g, _)| *g != generation) {
            self.bundles = Some((generation, loader()));
        }
    }

    /// Record an explicit package/footprint selection for `component`.
    pub fn set_selected_physical(
        &mut self,
        component: ComponentRef,
        choice: sparksmith_core::model::PhysicalChoice,
    ) {
        self.selected_physical.insert(component, choice);
        self.notice = None;
    }

    /// Resolve the physical choice to place for `component`:
    /// - 0 or 1 offered choices: unambiguous, returns `Some(first_or_none)`.
    /// - More than 1 offered choices: requires an explicit selection in
    ///   `self.selected_physical`; if none is selected yet, sets an inline
    ///   notice and returns `None`.
    fn resolve_physical_for_place(
        &mut self,
        project: &sparksmith_core::Project,
        component: ComponentRef,
    ) -> Option<Option<sparksmith_core::model::PhysicalChoice>> {
        let choices = physical_choices(project, component);
        if choices.len() <= 1 {
            return Some(choices.first().map(|(c, _)| *c));
        }
        if let Some(chosen) = self.selected_physical.get(&component).copied()
            && choices.iter().any(|(c, _)| *c == chosen)
        {
            self.notice = None;
            return Some(Some(chosen));
        }
        self.notice = Some(format!(
            "Choose a package / footprint ({} options available) before placing.",
            choices.len()
        ));
        None
    }

    /// The highlighted row's preview key, asking the worker for it the
    /// first time: a project component at this document revision, or a
    /// folder's or the registry's root revision. Held generic rows reuse
    /// their project component's preview.
    fn preview_key(&mut self, engine: &Engine) -> Option<crate::part_preview::PreviewKey> {
        use crate::part_preview::{PreviewKey, PreviewSource, PreviewState};
        if let Some(candidate) = self.highlighted_generic() {
            let component = candidate.component()?;
            let physical = self.selected_physical.get(&component).copied();
            let key = PreviewKey::Project {
                opening: engine.opening(),
                component,
                physical: physical.map(|p| (p.binding, p.footprint)),
                revision: engine.revision(),
            };
            if self.previews.state(&key) == PreviewState::Unknown {
                let source =
                    PreviewSource::from_project_physical(engine.project(), component, physical);
                self.previews.request(key, move || source);
            }
            return Some(key);
        }
        let entry = self.highlighted_hit()?.entry.clone();
        match entry.source {
            Source::Project => {
                let component = entry.component().or(entry.implements)?;
                let physical = if entry.kind == DefinitionKind::Part {
                    part_of(&entry)
                        .and_then(|p| engine.project().library.part(p))
                        .and_then(|p| {
                            let binding = engine.project().library.binding(p.definition.binding)?;
                            let fp = binding.definition.footprints.first()?;
                            Some(sparksmith_core::model::PhysicalChoice {
                                binding: p.definition.binding.id,
                                footprint: fp.id,
                            })
                        })
                } else {
                    self.selected_physical.get(&component).copied()
                };
                let key = PreviewKey::Project {
                    opening: engine.opening(),
                    component,
                    physical: physical.map(|p| (p.binding, p.footprint)),
                    revision: engine.revision(),
                };
                if self.previews.state(&key) == PreviewState::Unknown {
                    let source =
                        PreviewSource::from_project_physical(engine.project(), component, physical);
                    self.previews.request(key, move || source);
                }
                Some(key)
            }
            Source::Library(_) | Source::Online(_) => {
                let pick = FolderPick::of(&entry)?;
                // A source revision never changes: its identity is the key.
                let key = PreviewKey::Record(sparksmith_core::library::bundle::asset_hash(
                    format!("{}/{}/{}", pick.library, pick.lineage, pick.revision).as_bytes(),
                ));
                if self.previews.state(&key) == PreviewState::Unknown {
                    let loader = self.bundles.as_ref()?.1.clone();
                    self.previews.request(key, move || {
                        loader(pick).and_then(|bundle| PreviewSource::from_bundle(&bundle))
                    });
                }
                Some(key)
            }
        }
    }

    /// The turned-on online registry's name, or `None`; set every frame.
    pub fn set_online(&mut self, name: Option<String>) {
        if self.online.name != name {
            self.online = Online {
                name,
                generation: self.online.generation.wrapping_add(1),
                ..Online::default()
            };
            self.local_generation = self.local_generation.wrapping_add(1);
        }
    }

    /// The registry search the typed text needs, once per text: its
    /// generation and text. Place mode only; an empty text asks nothing.
    pub fn take_online_request(&mut self) -> Option<(u64, String)> {
        self.online.name.as_ref()?;
        if !self.open || !matches!(self.mode, Mode::Place) {
            return None;
        }
        let text = self.search_text();
        if text.trim().is_empty() {
            if self.online.asked.take().is_some() || self.online.reply.take().is_some() {
                self.local_generation = self.local_generation.wrapping_add(1);
            }
            return None;
        }
        if self.online.asked.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.online.generation = self.online.generation.wrapping_add(1);
        self.online.asked = Some(text.clone());
        Some((self.online.generation, text))
    }

    /// Take a queued explicit "Search with AI" natural-language request.
    pub fn take_online_nl_request(&mut self) -> Option<(u64, String)> {
        self.online.nl_pending.take()
    }

    /// The newest registry search generation asked.
    pub fn online_generation(&self) -> u64 {
        self.online.generation
    }

    /// A registry reply: kept only when it answers the newest search.
    pub fn set_online_reply(&mut self, search: crate::online_library::OnlineSearch) {
        if search.generation == self.online.generation && self.open {
            self.online.reply = Some(search);
            self.local_generation = self.local_generation.wrapping_add(1);
        }
    }

    /// Remember a placed, picked or assigned entry for ranking and tell the
    /// app to keep it: under its library identity when it has one (a
    /// folder entry, or a project copy of one), else as a project-only mark
    /// the app keeps for this project alone.
    fn used_entry(&mut self, entry: &CatalogEntry) {
        self.used_key(entry.user_key().unwrap_or_else(|| entry.key()));
    }

    /// Remember an entry for ranking and tell the app to keep it.
    fn used_key(&mut self, key: EntryKey) {
        self.context.recent.retain(|k| *k != key);
        self.context.recent.insert(0, key);
        self.context.recent.truncate(MAX_CONTEXT);
        self.local_generation = self.local_generation.wrapping_add(1);
        self.events.push(PaletteEvent::Used(key));
    }

    /// Cmd+D on an entry.
    fn toggle_favourite(&mut self, key: EntryKey) {
        if !self.context.favourites.remove(&key) {
            self.context.favourites.insert(key);
        }
        self.local_generation = self.local_generation.wrapping_add(1);
        self.events.push(PaletteEvent::ToggleFavourite(key));
    }

    /// The app's favourites, recents and folder catalogs; `generation`
    /// changes whenever they do, and `context` is only built then.
    /// The shipped generators whose presets and generic parts the palette
    /// lists.
    /// Whether the shipped generators have been read (tests).
    #[cfg(test)]
    pub(crate) fn shelf_ready(&self) -> bool {
        self.shelf.offers().is_some()
    }

    /// The listed rows' names, top to bottom (tests).
    #[cfg(test)]
    pub(crate) fn row_names(&self) -> Vec<String> {
        let Some(results) = &self.results else {
            return Vec::new();
        };
        let hits = results.report.as_ref().map_or(&[][..], |r| &r.results[..]);
        results
            .order
            .iter()
            .filter_map(|slot| match *slot {
                Slot::Hit(i) => hits.get(i).map(|h| h.entry.name.clone()),
                Slot::Upgrade(i) => results
                    .assign_upgrades
                    .get(i)
                    .map(|(h, _)| h.entry.name.clone()),
                Slot::Generic(i) => results.generic.get(i).map(|c| c.name.clone()),
                Slot::Template(i) => results.templates.hits.get(i).map(|h| h.name.clone()),
                Slot::Builtin(i) => results.builtins.get(i).map(|p| p.title.clone()),
                Slot::Online(_) => None,
            })
            .collect()
    }

    pub fn set_shelf(&mut self, shelf: &Shelf) {
        self.shelf = shelf.clone();
    }

    pub fn set_context(&mut self, generation: u64, context: impl FnOnce() -> CatalogContext) {
        if generation != self.context_generation {
            self.context = context();
            self.context_generation = generation;
        }
    }

    /// Whether library folders are still being read.
    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    /// What the palette left for the app since the last call.
    pub fn take_events(&mut self) -> Vec<PaletteEvent> {
        std::mem::take(&mut self.events)
    }

    /// `library.place_from` refused another project revision of `pick`:
    /// reopen on the inline Keep both / Update project copy / Cancel.
    pub fn offer_choice(&mut self, pick: FolderPick, message: String) {
        self.open = true;
        self.focus = false;
        self.notice = None;
        self.choice = Some((pick, message));
    }

    /// A folder placement failed: reopen with the reason.
    pub fn refuse(&mut self, notice: String) {
        self.open = true;
        self.choice = None;
        self.notice = Some(notice);
    }

    /// The folder caption and source name of an entry's group.
    fn group(&self, entry: &CatalogEntry) -> usize {
        group_of(entry, &self.context)
    }

    /// Run `library.search` when the text or the document changed.
    fn refresh(&mut self, engine: &Engine) {
        // The generators arrive off the UI thread: search again once they do.
        let ready = self.shelf.offers().is_some();
        if ready != self.shelf_seen {
            self.shelf_seen = ready;
            self.local_generation = self.local_generation.wrapping_add(1);
        }
        let generations = (self.context_generation, self.local_generation);
        let fresh = self.results.as_ref().is_some_and(|r| {
            r.revision == engine.revision() && r.context == generations && r.query == self.query
        });
        if fresh {
            return;
        }
        let kept = self.highlighted_hit().map(|h| h.entry.key());
        // A new text starts at the best match; a document or context
        // change keeps the highlighted entry where it still exists.
        let new_text = self.results.as_ref().is_none_or(|r| r.query != self.query);
        if new_text {
            self.highlighted = 0;
            self.generation = self.generation.wrapping_add(1);
            self.scroll = true;
            self.notice = None;
        }
        self.targets = match &self.mode {
            Mode::Assign { instances } => instances
                .iter()
                .filter_map(|id| engine.project().instance(*id))
                .map(|i| i.component)
                .collect(),
            Mode::Place => Vec::new(),
        };
        self.rows = RowContext::of(engine.project(), &self.context);
        let search_text = self.search_text();
        let mut found = self.lookup(engine, &search_text);
        // Optional Layer-2 offline sparse-hit semantic fallback (< 3 results,
        // descriptive prose query, cosine >= 0.42) using the shipped model2vec
        // weights without affecting primary MPN/parametric ranking.
        if matches!(self.mode, Mode::Place)
            && found.generic.is_empty()
            && found.builtins.is_empty()
            && is_descriptive_prose(&search_text)
            && let Ok(ref mut report) = found.report
            && report.results.len() < 3
            && let Some(model) = semantic_model()
        {
            let stale = self.semantic.as_ref().is_none_or(|s| {
                s.revision != engine.revision() || s.context_generation != self.context_generation
            });
            if stale {
                self.semantic = SemanticFallback::build(
                    engine,
                    &self.context,
                    engine.revision(),
                    self.context_generation,
                    model,
                );
            }
            if let Some(semantic) = &self.semantic {
                let existing: std::collections::BTreeSet<EntryKey> =
                    report.results.iter().map(|h| h.entry.key()).collect();
                for entry in semantic.query(&search_text, 5) {
                    if !existing.contains(&entry.key()) {
                        let favourite = entry.named_by(&self.context.favourites);
                        report.results.push(Hit {
                            entry,
                            tier: catalog::MatchTier::Substring,
                            favourite,
                            matched: vec![MatchChip {
                                label: "semantic ≈".into(),
                                kind: MatchChipKind::Fuzzy,
                            }],
                        });
                        report.total += 1;
                    }
                }
            }
        }
        let Lookup {
            report,
            mut templates,
            generic,
            mut builtins,
            assign_upgrades,
            assign_mismatches,
        } = found;
        let (mut ignored, did_you_mean) = match &report {
            Ok(r) => (r.ignored.clone(), r.did_you_mean.clone()),
            Err(_) => (Vec::new(), None),
        };
        // If catalog, generic, template and builtin lookups all returned empty,
        // relax unknown words over generator presets and shipped builtins only
        // (zero catalog index rebuilds).
        if matches!(self.mode, Mode::Place)
            && report
                .as_ref()
                .is_ok_and(|r| r.results.is_empty() && r.hidden.is_empty())
            && generic.is_empty()
            && templates.hits.is_empty()
            && builtins.is_empty()
            && let Some((dropped, rel_templates, rel_builtins)) =
                self.relax_presets(engine, &search_text)
        {
            ignored = dropped;
            templates = rel_templates;
            builtins = rel_builtins;
        }
        let hits = report.as_ref().map_or(&[][..], |r| &r.results[..]);
        let mut order = row_order(
            hits,
            &generic,
            &templates.hits,
            builtins.len(),
            &self.context,
        );
        if matches!(self.mode, Mode::Assign { .. }) {
            order.extend((0..assign_upgrades.len()).map(Slot::Upgrade));
        }
        // The registry's rows last (part-search §1.2), each once: a lineage
        // a folder or the project already lists is not repeated.
        if matches!(self.mode, Mode::Place) {
            let local: std::collections::BTreeSet<SourceLineageId> = hits
                .iter()
                .filter_map(|h| match h.entry.source {
                    Source::Project => h.entry.origin.map(|o| o.lineage),
                    _ => h.entry.source_lineage,
                })
                .collect();
            let held: std::collections::BTreeSet<SourceLineageId> = engine
                .project()
                .library
                .origins
                .iter()
                .map(|o| o.origin.lineage)
                .collect();
            order.extend(
                self.online
                    .rows(&self.search_text())
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        r.hit
                            .entry
                            .source_lineage
                            .is_some_and(|l| !local.contains(&l) && !held.contains(&l))
                    })
                    .map(|(i, _)| Slot::Online(i)),
            );
        }
        if let Some(target) = self.part_target.clone() {
            let search_text = self.search_text();
            let online_rows = self.online.rows(&search_text);
            let online_pending = self.online.name.is_some()
                && self
                    .online
                    .reply
                    .as_ref()
                    .is_none_or(|r| r.text != search_text);
            let mut exact_at: Option<usize> = None;
            let mut has_other_version = false;
            let mut has_alternative = false;
            for (idx, slot) in order.iter().enumerate() {
                let kind = match *slot {
                    Slot::Hit(i) => hits.get(i).map_or(CatalogTargetMatch::None, |h| {
                        classify_catalog_target(&h.entry, None, None, &self.rows, &target)
                    }),
                    Slot::Online(i) => online_rows.get(i).map_or(CatalogTargetMatch::None, |o| {
                        classify_catalog_target(
                            &o.hit.entry,
                            Some(o.id.as_str()),
                            o.published_version.as_deref(),
                            &self.rows,
                            &target,
                        )
                    }),
                    Slot::Generic(i) => generic
                        .get(i)
                        .filter(|c| {
                            c.name
                                .to_ascii_lowercase()
                                .contains(&target.name.to_ascii_lowercase())
                        })
                        .map_or(CatalogTargetMatch::None, |_| {
                            CatalogTargetMatch::Alternative
                        }),
                    Slot::Template(i) => templates
                        .hits
                        .get(i)
                        .filter(|t| {
                            t.name
                                .to_ascii_lowercase()
                                .contains(&target.name.to_ascii_lowercase())
                        })
                        .map_or(CatalogTargetMatch::None, |_| {
                            CatalogTargetMatch::Alternative
                        }),
                    Slot::Builtin(i) => builtins
                        .get(i)
                        .filter(|b| {
                            let w = target.name.to_ascii_lowercase();
                            b.title.to_ascii_lowercase().contains(&w)
                                || b.name.to_ascii_lowercase().contains(&w)
                        })
                        .map_or(CatalogTargetMatch::None, |_| {
                            CatalogTargetMatch::Alternative
                        }),
                    Slot::Upgrade(_) => CatalogTargetMatch::None,
                };
                match kind {
                    CatalogTargetMatch::Exact => {
                        if exact_at.is_none() {
                            exact_at = Some(idx);
                        }
                    }
                    CatalogTargetMatch::OtherVersion => has_other_version = true,
                    CatalogTargetMatch::Alternative => has_alternative = true,
                    CatalogTargetMatch::None => {}
                }
            }
            let target_label = format_target_label(&target);
            if let Some(at) = exact_at {
                self.highlighted = at;
                self.scroll = true;
                self.notice = Some(format!("Selected {target_label}"));
            } else if online_pending {
                self.notice = Some(format!("Looking up {target_label}…"));
            } else if has_other_version {
                self.notice = Some(format!(
                    "{target_label} was not found — showing other available version(s) below"
                ));
            } else if has_alternative {
                self.notice = Some(format!(
                    "{target_label} was not found — showing alternatives below"
                ));
            } else {
                self.notice = Some(format!("{target_label} was not found."));
            }
        } else if !new_text
            && let Some(key) = kept
            && let Some(at) = order.iter().position(|s| match *s {
                Slot::Hit(i) => hits.get(i).is_some_and(|h| h.entry.key() == key),
                Slot::Upgrade(i) => assign_upgrades
                    .get(i)
                    .is_some_and(|(h, _)| h.entry.key() == key),
                _ => false,
            })
        {
            self.highlighted = at;
        }
        self.results = Some(Results {
            revision: engine.revision(),
            context: generations,
            query: self.query.clone(),
            report,
            templates,
            generic,
            builtins,
            order,
            ignored,
            did_you_mean,
            assign_upgrades,
            assign_mismatches,
        });
    }

    /// The component search, template rows and generic parts for `text`.
    fn lookup(&self, engine: &Engine, text: &str) -> Lookup {
        let report = match engine.query_with(
            Query::Search {
                query: text.to_owned(),
                limit: Some(ROWS),
                include_drafts: false,
                filters: Vec::new(),
                natural_language: false,
            },
            &self.context,
        ) {
            Ok(QueryResult::Search(report)) => Ok(report),
            Ok(_) => Err("unexpected report".into()),
            Err(error) => Err(error.to_string()),
        };
        let mut assign_upgrades: Vec<(Hit, ComponentRef)> = Vec::new();
        let mut assign_mismatches: Vec<(Hit, String)> = Vec::new();
        let report = report.map(|mut report| {
            match &self.mode {
                // Only Parts genuinely compatible with every target instance's
                // component, binding/package, and requirements appear under
                // "Fitting parts". Revision upgrades and incompatible packages
                // are separated with explicit explanations.
                Mode::Assign { instances } => {
                    let project = engine.project();
                    let lineages: Vec<DefinitionId> = instances
                        .iter()
                        .filter_map(|id| project.instance(*id))
                        .map(|i| i.component.id)
                        .collect();
                    let raw = std::mem::take(&mut report.results);
                    let mut fitting = Vec::new();
                    for hit in raw {
                        let same_lineage = match hit.entry.source {
                            Source::Project => hit
                                .entry
                                .implements
                                .is_some_and(|c| lineages.contains(&c.id)),
                            _ => {
                                hit.entry.kind == DefinitionKind::Part
                                    && hit.entry.fits.iter().any(|c| lineages.contains(&c.id))
                            }
                        };
                        if !same_lineage {
                            continue;
                        }
                        match classify_assign_part(project, instances, &self.targets, &hit.entry) {
                            AssignFit::ExactFit => fitting.push(hit),
                            AssignFit::RevisionUpgrade { target } => {
                                assign_upgrades.push((hit, target));
                            }
                            AssignFit::Mismatch(reason) => {
                                assign_mismatches.push((hit, reason));
                            }
                        }
                    }
                    report.results = fitting;
                    report.total = report.results.len();
                }
                // The project's rows, then each folder's under its caption;
                // components first: Parts are assigned, not placed.
                Mode::Place => report.results.sort_by_key(|h| {
                    (
                        group_of(&h.entry, &self.context),
                        h.entry.kind == DefinitionKind::Part,
                    )
                }),
            }
            report
        });
        let (mut templates, generic, builtins) = match &self.mode {
            Mode::Place => (
                generators::find_presets(engine, &self.shelf, text, ROWS),
                generators::find_generic(engine, &self.shelf, text),
                // Read once per process; without a shipped library the
                // Place 3D part sheet says why.
                part_files::builtin_parts().map_or_else(|_| Vec::new(), |parts| parts.find(text)),
            ),
            Mode::Assign { .. } => (Found::default(), Vec::new(), Vec::new()),
        };
        generators::drop_covered(&mut templates, &generic);
        // A text this grammar reads need not be one the search can: "10 kΩ
        // 0603" still finds its generic part. A part the project holds lists
        // once, as that part.
        let report = report
            .or_else(|error| {
                if generic.is_empty() && builtins.is_empty() {
                    Err(error)
                } else {
                    Ok(SearchReport::default())
                }
            })
            .map(|mut report| {
                let before = report.results.len();
                report.results.retain(|h| {
                    h.entry.source != Source::Project
                        || !generic
                            .iter()
                            .any(|c| c.component().is_some_and(|r| r.id == h.entry.lineage))
                });
                report.total = report.total.saturating_sub(before - report.results.len());
                report
            });
        Lookup {
            report,
            templates,
            generic,
            builtins,
            assign_upgrades,
            assign_mismatches,
        }
    }

    /// Relax unknown words over generator presets and shipped part files only,
    /// without re-running or rebuilding the catalog index.
    fn relax_presets(
        &self,
        engine: &Engine,
        text: &str,
    ) -> Option<(Vec<String>, Found, Vec<&'static BuiltinPart>)> {
        let words: Vec<&str> = text.split_whitespace().collect();
        if words.len() < 2
            || words.len() > sparksmith_core::catalog::generic::MAX_WORDS
            || text.contains('"')
        {
            return None;
        }
        let has_hit = |w: &str| {
            !generators::find_presets(engine, &self.shelf, w, 1)
                .hits
                .is_empty()
                || part_files::builtin_parts().is_ok_and(|p| !p.find(w).is_empty())
        };
        let unknown: Vec<usize> = (0..words.len()).filter(|&i| !has_hit(words[i])).collect();
        if unknown.is_empty() || unknown.len() == words.len() {
            return None;
        }
        let tries = unknown
            .iter()
            .map(std::slice::from_ref)
            .chain((unknown.len() > 1).then_some(&unknown[..]));
        for dropped in tries {
            let remaining = words
                .iter()
                .enumerate()
                .filter(|(i, _)| !dropped.contains(i))
                .map(|(_, w)| *w)
                .collect::<Vec<_>>()
                .join(" ");
            if !remaining.chars().any(char::is_alphabetic) {
                continue;
            }
            let templates = generators::find_presets(engine, &self.shelf, &remaining, ROWS);
            let builtins = part_files::builtin_parts()
                .map_or_else(|_| Vec::new(), |parts| parts.find(&remaining));
            if !templates.hits.is_empty() || !builtins.is_empty() {
                let ignored = dropped.iter().map(|&i| words[i].to_owned()).collect();
                return Some((ignored, templates, builtins));
            }
        }
        None
    }

    /// The highlighted folder component, if the highlighted row is one.
    pub fn highlighted_folder(&self) -> Option<FolderPick> {
        self.highlighted_hit()
            .and_then(|h| FolderPick::of(&h.entry))
    }

    /// The highlighted row.
    fn slot(&self) -> Option<Slot> {
        self.results.as_ref()?.order.get(self.highlighted).copied()
    }

    /// The highlighted search result, if the highlight is on one.
    pub(crate) fn highlighted_hit(&self) -> Option<&Hit> {
        match self.slot()? {
            Slot::Hit(i) => self.hits().get(i),
            Slot::Upgrade(i) => self
                .results
                .as_ref()?
                .assign_upgrades
                .get(i)
                .map(|(h, _)| h),
            Slot::Online(i) => self
                .online
                .rows(&self.results.as_ref()?.query)
                .get(i)
                .map(|r| &r.hit),
            _ => None,
        }
    }

    /// The highlighted generic part, if the highlight is on one.
    fn highlighted_generic(&self) -> Option<&GeneratorCandidate> {
        match self.slot()? {
            Slot::Generic(i) => self.results.as_ref()?.generic.get(i),
            _ => None,
        }
    }

    /// The action of choosing the highlighted generic part; closes the sheet.
    /// One its family refuses, or a draft, stays with the reason.
    fn choose_generic(&mut self) -> Option<PaletteAction> {
        let candidate = self.highlighted_generic()?.clone();
        if let Some(reason) = candidate.refusal() {
            self.notice = Some(reason);
            return None;
        }
        self.close();
        Some(PaletteAction::Generic(Box::new(candidate)))
    }

    /// Assign mode: the revision a Part's component is newer than every
    /// target instance's, which they must be updated to first.
    fn newer_target(&self, entry: &CatalogEntry) -> Option<ComponentRef> {
        newer_than(entry, &self.targets)
    }

    fn hits(&self) -> &[Hit] {
        match self.results.as_ref().map(|r| &r.report) {
            Some(Ok(report)) => &report.results,
            _ => &[],
        }
    }

    /// The template rows below the components.
    fn templates(&self) -> &[PresetHit] {
        self.results.as_ref().map_or(&[], |r| &r.templates.hits)
    }

    /// Rows the highlight moves over.
    fn row_count(&self) -> usize {
        self.results.as_ref().map_or(0, |r| r.order.len())
    }

    /// The highlighted template row, if the highlight is on one.
    fn highlighted_template(&self) -> Option<&PresetHit> {
        match self.slot()? {
            Slot::Template(i) => self.templates().get(i),
            _ => None,
        }
    }

    /// The highlighted shipped part file, if the highlight is on one.
    fn highlighted_builtin(&self) -> Option<&'static BuiltinPart> {
        match self.slot()? {
            Slot::Builtin(i) => self.results.as_ref()?.builtins.get(i).copied(),
            _ => None,
        }
    }

    /// Unified placement eligibility for the currently highlighted row (`DD1`),
    /// shared by footer text, click, and Enter across project parts, built-ins,
    /// presets, generic candidates, and library folders.
    pub fn highlighted_eligibility(
        &self,
        engine: &Engine,
        placeable: &dyn Fn(ComponentRef) -> bool,
    ) -> PlacementEligibility {
        if let Some(part) = self.highlighted_builtin() {
            if part.component.is_some() {
                return if self.board {
                    PlacementEligibility::PlaceInSchematic
                } else {
                    PlacementEligibility::Direct
                };
            }
            return if part.mechanical {
                PlacementEligibility::Direct
            } else {
                PlacementEligibility::Unavailable
            };
        }
        if let Some(candidate) = self.highlighted_generic() {
            if candidate.refusal().is_some() {
                return PlacementEligibility::Unavailable;
            }
            if !self.board {
                return PlacementEligibility::Direct;
            }
            if let Some(component) = candidate.component() {
                return if placeable(component) {
                    PlacementEligibility::Direct
                } else if has_schematic_symbol(engine.project(), component) {
                    PlacementEligibility::PlaceInSchematic
                } else {
                    PlacementEligibility::Unavailable
                };
            }
            // All on-demand generic families (resistor, capacitor, inductor,
            // diode, LED, header, tie, etc.) are electrical parts with pins.
            return PlacementEligibility::PlaceInSchematic;
        }
        if let Some(preset) = self.highlighted_template() {
            if !self.board {
                return PlacementEligibility::Direct;
            }
            if let Some(component) =
                sparksmith_core::catalog::generic::generators::component_of(&preset.standing)
            {
                return if placeable(component) {
                    PlacementEligibility::Direct
                } else if has_schematic_symbol(engine.project(), component) {
                    PlacementEligibility::PlaceInSchematic
                } else {
                    PlacementEligibility::Unavailable
                };
            }
            return if is_board_only_generator(&preset.generator) {
                PlacementEligibility::Direct
            } else {
                PlacementEligibility::PlaceInSchematic
            };
        }
        if self.highlighted_folder().is_some() {
            return if self.board {
                PlacementEligibility::PlaceInSchematic
            } else {
                PlacementEligibility::Direct
            };
        }
        if let Some(hit) = self.highlighted_hit() {
            if hit.entry.kind == DefinitionKind::Part {
                return PlacementEligibility::Unavailable;
            }
            if let Some(component) = hit.entry.component() {
                if placeable(component) {
                    return PlacementEligibility::Direct;
                }
                if self.board && has_schematic_symbol(engine.project(), component) {
                    return PlacementEligibility::PlaceInSchematic;
                }
            }
        }
        PlacementEligibility::Unavailable
    }

    /// Footer text for the currently highlighted row, derived from the single
    /// [`Self::highlighted_eligibility`] helper (`DD1`).
    pub fn footer_text(
        &self,
        engine: &Engine,
        placeable: &dyn Fn(ComponentRef) -> bool,
    ) -> &'static str {
        if self.choice.is_some() {
            return KEYS_CHOICE;
        }
        let eligibility = self.highlighted_eligibility(engine, placeable);
        if eligibility == PlacementEligibility::PlaceInSchematic {
            return KEYS_PLACE_IN_SCHEMATIC;
        }
        let highlighted_entry = self.highlighted_hit().map(|h| &h.entry);
        if let Some(part) = self.highlighted_builtin() {
            if part.component.is_some() {
                KEYS_BUILTIN_COMPONENT
            } else if part.mechanical {
                KEYS_BUILTIN
            } else {
                KEYS_IDLE
            }
        } else if let Some(candidate) = self.highlighted_generic() {
            match candidate.standing {
                Standing::Held { .. } => KEYS_GENERIC,
                Standing::New => KEYS_GENERIC_NEW,
                Standing::Update { .. } => KEYS_GENERIC_UPDATE,
                _ => KEYS_IDLE,
            }
        } else if self.highlighted_template().is_some() {
            KEYS_TEMPLATE
        } else if self.highlighted_folder().is_some() {
            KEYS_FOLDER
        } else if eligibility == PlacementEligibility::Direct {
            KEYS
        } else if highlighted_entry.is_some_and(|e| e.kind == DefinitionKind::Part) {
            KEYS_PART
        } else {
            KEYS_IDLE
        }
    }

    /// Unified activation handler shared by Enter and row click (`DD1`).
    fn activate_highlighted(
        &mut self,
        engine: &Engine,
        placeable: &dyn Fn(ComponentRef) -> bool,
        keep_open: bool,
        is_click: bool,
    ) -> Option<PaletteAction> {
        let eligibility = self.highlighted_eligibility(engine, placeable);
        let to_schematic = eligibility == PlacementEligibility::PlaceInSchematic;
        let wrap = |action: Option<PaletteAction>| -> Option<PaletteAction> {
            match action {
                Some(inner) if to_schematic => {
                    Some(PaletteAction::PlaceInSchematic(Box::new(inner)))
                }
                other => other,
            }
        };
        if self.highlighted_builtin().is_some() {
            return wrap(self.choose_builtin(to_schematic));
        }
        if self.highlighted_generic().is_some() {
            return wrap(self.choose_generic());
        }
        if self.highlighted_template().is_some() {
            return wrap(self.choose_template());
        }
        if self.highlighted_folder().is_some() {
            return wrap(self.place_folder(keep_open && !to_schematic, to_schematic));
        }
        if to_schematic {
            let component = self.highlighted()?;
            let physical = self.resolve_physical_for_place(engine.project(), component)?;
            return wrap(Some(PaletteAction::Pick {
                component,
                physical,
            }));
        }
        let component = self.choose(placeable)?;
        let physical = self.resolve_physical_for_place(engine.project(), component)?;
        if is_click {
            Some(PaletteAction::Pick {
                component,
                physical,
            })
        } else {
            Some(PaletteAction::Place {
                component,
                physical,
                keep_open,
            })
        }
    }

    /// Choosing the highlighted shipped part file: a mechanical part asks
    /// the app to place it on the board (Place 3D part… at that part) and
    /// closes the sheet; a shipped component places in Schematic (transitioning
    /// from PCB when `to_schematic`); a package body stays with a notice.
    fn choose_builtin(&mut self, to_schematic: bool) -> Option<PaletteAction> {
        let part = self.highlighted_builtin()?;
        if self.board && !to_schematic && part.component.is_some() {
            self.notice = Some(board_refusal(&part.title));
            return None;
        }
        if let Some(bundle) = &part.component {
            // A shipped component: imported and placed in the schematic,
            // as a library folder's entry is.
            self.events.push(PaletteEvent::PlaceFrom {
                pick: FolderPick {
                    library: bundle.library,
                    lineage: bundle.root.lineage,
                    revision: bundle.root.revision,
                    name: part.title.clone(),
                },
                other_revision: OtherRevision::Refuse,
            });
            self.close();
            Some(PaletteAction::Close)
        } else if part.mechanical {
            self.events
                .push(PaletteEvent::PlacePartFile(part.name.clone()));
            self.close();
            Some(PaletteAction::Close)
        } else {
            self.notice = Some(format!(
                "{} is a package's 3D body: choose it in a component's 3D Body section.",
                part.title
            ));
            None
        }
    }

    /// The action of choosing the highlighted template row; closes the sheet.
    fn choose_template(&mut self) -> Option<PaletteAction> {
        let hit = Box::new(self.highlighted_template()?.clone());
        let query = self.query.clone();
        self.close();
        Some(PaletteAction::FromTemplate { hit, query })
    }

    /// The highlighted result's exact revision.
    pub fn highlighted(&self) -> Option<ComponentRef> {
        self.highlighted_hit()
            .filter(|h| h.entry.kind == DefinitionKind::Component)
            .and_then(|h| h.entry.component())
    }

    /// The highlighted result's exact Part revision.
    pub fn highlighted_part(&self) -> Option<PartRef> {
        self.highlighted_hit().and_then(|h| part_of(&h.entry))
    }

    /// Assign mode: the highlighted Part for the instances, or a notice.
    fn choose_part(&mut self) -> Option<PaletteAction> {
        let Mode::Assign { instances } = &self.mode else {
            return None;
        };
        let instances = instances.clone();
        let hit = self.highlighted_hit()?;
        let name = hit.entry.name.clone();
        if hit.entry.source != Source::Project
            && let Some(pick) = FolderPick::of(&hit.entry)
        {
            self.notice = None;
            self.events
                .push(PaletteEvent::AssignFrom { pick, instances });
            return Some(PaletteAction::Close);
        }
        let newer = self.newer_target(&hit.entry);
        match part_of(&hit.entry) {
            Some(part) => {
                self.notice = None;
                Some(match newer {
                    Some(target) => PaletteAction::UpdateAndAssign {
                        instances,
                        part,
                        target,
                    },
                    None => PaletteAction::Assign { instances, part },
                })
            }
            None => {
                self.notice = Some(format!("{name} is not a manufacturer part."));
                None
            }
        }
    }

    /// The highlighted revision if `placeable` accepts it; otherwise the
    /// reason is kept as the palette's notice and nothing is returned.
    fn choose(&mut self, placeable: &dyn Fn(ComponentRef) -> bool) -> Option<ComponentRef> {
        let hit = self.highlighted_hit()?;
        let name = hit.entry.name.clone();
        if hit.entry.kind == DefinitionKind::Part {
            self.notice = Some(PART_NOT_PLACED.into());
            return None;
        }
        if hit.entry.source != Source::Project {
            return None;
        }
        let component = hit.entry.component()?;
        if placeable(component) {
            self.notice = None;
            Some(component)
        } else if self.board {
            self.notice = Some(board_refusal(&name));
            None
        } else {
            self.notice = Some(format!("{name} has no symbol to place."));
            None
        }
    }

    /// The sheet at the top of `area`. Owns the navigation keys while open.
    /// `placeable` says whether a revision has a symbol unit to put down; a
    /// row without one keeps the palette open with a notice.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        area: Rect,
        engine: &Engine,
        placeable: &dyn Fn(ComponentRef) -> bool,
    ) -> Option<PaletteAction> {
        // Assign mode is the docked Choose part dialog, not this sheet.
        if !self.open || matches!(self.mode, Mode::Assign { .. }) {
            return None;
        }
        let ctx = ui.ctx().clone();
        let mut keys = kit::search_keys(&ctx);
        if keys.escape && self.choice.is_some() {
            // Esc cancels the other-revision choice, not the palette.
            self.choice = None;
            keys = kit::SearchKeys::default();
        } else if keys.escape {
            self.close();
            return Some(PaletteAction::Close);
        }
        let mut chosen = None;
        if let Some((pick, _)) = &self.choice {
            // Enter takes the default, Update project copy…; the others are
            // its buttons.
            if keys.enter {
                chosen = Some(Choice::Update(pick.clone()));
            }
            keys = kit::SearchKeys::default();
        }
        self.refresh(engine);
        if ctx.input_mut(|i| {
            i.consume_shortcut(&egui::KeyboardShortcut::new(
                egui::Modifiers::COMMAND,
                egui::Key::D,
            ))
        }) && let Some(key) = self
            .highlighted_hit()
            .map(|h| h.entry.user_key().unwrap_or_else(|| h.entry.key()))
        {
            self.toggle_favourite(key);
            self.refresh(engine);
        }
        let count = self.row_count();
        if keys.down && count > 0 {
            self.highlighted = (self.highlighted + 1).min(count - 1);
            self.scroll = true;
            self.notice = None;
        }
        if keys.up {
            self.highlighted = self.highlighted.saturating_sub(1);
            self.scroll = true;
            self.notice = None;
        }
        self.highlighted = self.highlighted.min(count.saturating_sub(1));
        let mut action = None;
        if keys.enter {
            action = self.activate_highlighted(engine, placeable, keys.keep, false);
        }
        let t = Tokens::get();
        // The preview pane sits beside the sheet when the canvas has room
        // for both; the sheet narrows first, down to one and a half cards.
        let preview = self.preview_key(engine);
        let pane = t.form_card_width;
        let room = area.width() - t.space_16;
        let full = t.form_card_width * 2.0 - t.space_8;
        let beside = preview.is_some() && room >= t.form_card_width * 1.5 + t.space_8 + pane;
        let width = if beside {
            full.min(room - t.space_8 - pane)
        } else {
            full.min(room)
        };
        let total = width + if beside { t.space_8 + pane } else { 0.0 };
        let top = pos2(area.center().x - total / 2.0, area.top() + t.space_12);
        let list_height = (area.height() - t.space_24 * 7.0).max(kit::search_row_height() * 2.0);
        // Focus is requested until the field holds it: a new sheet's first
        // frame only measures its size.
        let focus = self.focus;
        let scroll = std::mem::take(&mut self.scroll);
        let mut picked = None;
        let mut focused = false;
        let generation = self.generation;
        let footer = self.footer_text(engine, placeable);
        // Nothing matched, but the generators are not all there to match.
        let unread = self.shelf.status();
        let (hint, empty, heading) = (
            "Find a component: 10k 0603, res>=10k, tol<=1%",
            if self.loading {
                "Searching…"
            } else if self.query.trim().is_empty() {
                "Type to find a component or a part a generator makes"
            } else {
                unread.as_deref().unwrap_or(NO_MATCH)
            },
            "In this project",
        );
        let groups = self.group_names();
        let mut manage = false;
        let mut apply_suggestion: Option<String> = None;
        let mut ai_search_clicked = false;
        let mut picked_physical: Option<(ComponentRef, sparksmith_core::model::PhysicalChoice)> =
            None;
        let mut place_selected_now: Option<(ComponentRef, sparksmith_core::model::PhysicalChoice)> =
            None;
        let highlighted_multi_component = self.highlighted().and_then(|comp| {
            let choices = physical_choices(engine.project(), comp);
            (choices.len() > 1).then_some((comp, choices))
        });
        // The pane's footer says where the part comes from; the row names it.
        let preview_source = self.highlighted_hit().map(|h| match h.entry.source {
            Source::Project => "In this project".to_owned(),
            Source::Library(_) => self
                .group_names()
                .get(self.group(&h.entry).wrapping_sub(1))
                .map_or_else(|| "Library".to_owned(), |n| format!("Library · {n}")),
            Source::Online(_) => format!(
                "Online · {}",
                self.online.name.as_deref().unwrap_or_default()
            ),
        });
        let sheet = kit::search_sheet(&ctx, "place-palette", top, width, footer, |ui| {
            let invalid = matches!(self.results.as_ref().map(|r| &r.report), Some(Err(_)));
            let field = kit::search_field(
                ui,
                egui::Id::unique("place-palette-query"),
                &mut self.query,
                hint,
                invalid,
                focus,
                MAX_QUERY,
            );
            focused = field.has_focus();
            // Show the results of what was just typed in this frame.
            if field.changed() {
                self.part_target = None;
                self.refresh(engine);
            }
            if let Some(notice) = &self.notice {
                kit::search_message(ui, notice, true);
            }
            if let Some((pick, message)) = &self.choice
                && let Some(clicked) = choice(ui, pick, message)
            {
                chosen = Some(clicked);
            }
            match self.results.as_ref().map(|r| &r.report) {
                Some(Err(error)) => {
                    kit::search_message(ui, error, true);
                }
                Some(Ok(report)) => {
                    let hidden: Vec<String> = report
                        .hidden
                        .iter()
                        .map(|h| format!("{} hidden ({})", h.count, h.reason))
                        .collect();
                    kit::search_chips(ui, &report.chips, &hidden.join(", "));
                    if let Some(hit) = self.highlighted_hit()
                        && !hit.matched.is_empty()
                    {
                        render_match_chips(ui, &hit.matched);
                    }
                    if let Some(suggestion) =
                        self.results.as_ref().and_then(|r| r.did_you_mean.as_ref())
                    {
                        ui.horizontal(|ui| {
                            if ui_kit::button(
                                ui,
                                format!("Did you mean “{suggestion}”?"),
                                Button::Ghost,
                            )
                            .clicked()
                            {
                                apply_suggestion = Some(suggestion.clone());
                            }
                        });
                    }
                    if let Some(r) = self.results.as_ref().filter(|r| !r.ignored.is_empty()) {
                        kit::search_message(
                            ui,
                            &format!("Ignored: {}", r.ignored.join(", ")),
                            false,
                        );
                    }
                    let found = self.results.as_ref().map(|r| &r.templates);
                    let templates = found.map_or(&[][..], |f| &f.hits);
                    let more = found.map_or(0, |f| f.more);
                    let generic = self.results.as_ref().map_or(&[][..], |r| &r.generic[..]);
                    let builtins = self.results.as_ref().map_or(&[][..], |r| &r.builtins[..]);
                    let order = self.results.as_ref().map_or(&[][..], |r| &r.order[..]);
                    let online_rows = self.online.rows(&self.query);
                    let online_name = self.online.name.clone().unwrap_or_default();
                    let online_pending = self.online.pending(&self.query);
                    if order.is_empty() && online_pending {
                        kit::search_message(ui, &format!("Searching {online_name}…"), false);
                    } else if order.is_empty() {
                        kit::search_message(ui, empty, false);
                    } else {
                        // One caption per group; a lone project group keeps
                        // the report's full match count.
                        let group = |hit: &Hit| group_of(&hit.entry, &self.context);
                        let only_project = report.results.iter().all(|h| group(h) == 0);
                        egui::ScrollArea::vertical()
                            .id_salt(("place-palette-rows", generation))
                            .max_height(list_height)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                let held = generic.iter().filter(|c| c.component().is_some());
                                let held = held.count();
                                let mut shown = None;
                                for (at, slot) in order.iter().enumerate() {
                                    let lit = at == self.highlighted;
                                    let caption = match *slot {
                                        Slot::Hit(i) | Slot::Upgrade(i) => {
                                            report.results.get(i).map_or(Group::Entries(0), |h| {
                                                Group::Entries(group(h))
                                            })
                                        }
                                        Slot::Generic(i)
                                            if generic
                                                .get(i)
                                                .is_some_and(|c| c.component().is_some()) =>
                                        {
                                            Group::Entries(0)
                                        }
                                        Slot::Generic(_) => Group::Generic,
                                        Slot::Template(_) => Group::Template,
                                        Slot::Builtin(_) => Group::Builtin,
                                        Slot::Online(_) => Group::Online,
                                    };
                                    if shown != Some(caption) {
                                        shown = Some(caption);
                                        let (label, count) = match caption {
                                            Group::Entries(0) => (
                                                heading.to_owned(),
                                                held + if only_project {
                                                    report.total
                                                } else {
                                                    report
                                                        .results
                                                        .iter()
                                                        .filter(|h| group(h) == 0)
                                                        .count()
                                                },
                                            ),
                                            Group::Entries(g) => (
                                                groups.get(g - 1).map_or_else(
                                                    || "Library".to_owned(),
                                                    |name| format!("Library · {name}"),
                                                ),
                                                report
                                                    .results
                                                    .iter()
                                                    .filter(|h| group(h) == g)
                                                    .count(),
                                            ),
                                            Group::Generic => {
                                                (GENERIC_HEADING.to_owned(), generic.len() - held)
                                            }
                                            Group::Template => (
                                                generator_gallery::SEARCH_HEADING.to_owned(),
                                                templates.len() + more,
                                            ),
                                            Group::Builtin => {
                                                (BUILTIN_HEADING.to_owned(), builtins.len())
                                            }
                                            Group::Online => (
                                                format!("Online · {online_name}"),
                                                order
                                                    .iter()
                                                    .filter(|s| matches!(s, Slot::Online(_)))
                                                    .count(),
                                            ),
                                        };
                                        kit::search_heading(ui, &label, count);
                                    }
                                    let response = match *slot {
                                        Slot::Hit(i) => report.results.get(i).map(|hit| {
                                            let favourite =
                                                hit.entry.named_by(&self.context.favourites);
                                            row(
                                                ui,
                                                hit,
                                                &self.query,
                                                lit,
                                                &self.targets,
                                                favourite,
                                                &self.rows,
                                            )
                                        }),
                                        Slot::Upgrade(_) => None,
                                        Slot::Generic(i) => generic.get(i).map(|candidate| {
                                            generator_gallery::generic_row(
                                                ui,
                                                egui::Id::unique("place-palette-generic").with(i),
                                                candidate,
                                                &self.query,
                                                lit,
                                            )
                                        }),
                                        Slot::Template(i) => templates.get(i).map(|hit| {
                                            generator_gallery::preset_row(
                                                ui,
                                                egui::Id::unique("place-palette-template").with(i),
                                                hit,
                                                &self.query,
                                                lit,
                                            )
                                        }),
                                        Slot::Builtin(i) => builtins
                                            .get(i)
                                            .map(|part| builtin_row(ui, i, part, &self.query, lit)),
                                        Slot::Online(i) => online_rows.get(i).map(|online| {
                                            let favourite =
                                                online.hit.entry.named_by(&self.context.favourites);
                                            online_row(
                                                ui,
                                                online,
                                                &self.query,
                                                lit,
                                                favourite,
                                                &self.rows,
                                            )
                                        }),
                                    };
                                    if let Some(response) = response {
                                        if scroll && lit {
                                            response.scroll_to_me(None);
                                        }
                                        if response.clicked() {
                                            picked = Some(at);
                                        }
                                    }
                                    let last_template = matches!(slot, Slot::Template(_))
                                        && !matches!(order.get(at + 1), Some(Slot::Template(_)));
                                    if last_template && more > 0 {
                                        kit::note(ui, &format!("{more} more: narrow the search"));
                                    }
                                }
                            });
                    }
                    if let Some(line) = self.online.status_line(&self.query) {
                        kit::note(ui, &line);
                    }
                }
                None => {}
            }
            if let Some((comp, choices)) = &highlighted_multi_component {
                let current_choice = self.selected_physical.get(comp).copied();
                kit::note(
                    ui,
                    if current_choice.is_some() {
                        "Package / footprint:"
                    } else {
                        "Choose a package / footprint to place:"
                    },
                );
                ui.horizontal_wrapped(|ui| {
                    for (choice, label) in choices {
                        let style = if current_choice == Some(*choice) {
                            Button::SmallSelected
                        } else {
                            Button::Small
                        };
                        if ui_kit::button(ui, label, style).clicked() {
                            picked_physical = Some((*comp, *choice));
                        }
                    }
                });
                if let Some(chosen_phys) = current_choice
                    && placeable(*comp)
                {
                    let label = choices
                        .iter()
                        .find(|(c, _)| *c == chosen_phys)
                        .map(|(_, l)| format!("Place {l}"))
                        .unwrap_or_else(|| "Place selected package".into());
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, &label, Button::Primary).clicked() {
                            place_selected_now = Some((*comp, chosen_phys));
                        }
                    });
                }
            }
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Library sources…", Button::Ghost)
                    .on_hover_text("Add, rescan, turn on or off and remove library folders")
                    .clicked()
                {
                    manage = true;
                }
                if !self.query.trim().is_empty() {
                    let ai_tip = if self.online.name.is_some() {
                        "Ask the connected online registry to interpret this query in natural language (falls back cleanly if unsupported)"
                    } else {
                        "Offline mode — local smart parametric search is active; connect an online registry in Settings › Libraries for AI search"
                    };
                    if ui_kit::button(ui, "Search with AI", Button::Ghost)
                        .on_hover_text(ai_tip)
                        .clicked()
                    {
                        ai_search_clicked = true;
                    }
                }
            });
        });
        if let Some((comp, choice)) = picked_physical.take() {
            self.set_selected_physical(comp, choice);
            ctx.request_repaint();
        }
        let preview = self.preview_key(engine);
        let preview_footer = match (
            preview_source.as_deref(),
            highlighted_multi_component
                .as_ref()
                .and_then(|(comp, choices)| {
                    let active = self.selected_physical.get(comp).copied()?;
                    choices
                        .iter()
                        .find(|(c, _)| *c == active)
                        .map(|(_, label)| label.as_str())
                }),
        ) {
            (Some(src), Some(pkg)) if !src.is_empty() => format!("{src} · {pkg}"),
            (_, Some(pkg)) => pkg.to_owned(),
            (Some(src), None) => src.to_owned(),
            (None, None) => String::new(),
        };
        if beside && let Some(key) = preview {
            // Settings › Lists' reduced motion holds the body still.
            self.previews
                .set_motion(!kit::list::tokens::prefs(&ctx).reduced_motion);
            let inner = pane - t.space_6 * 2.0;
            let size = egui::vec2(inner, inner * 1.3);
            kit::search_sheet(
                &ctx,
                "place-palette-preview",
                pos2(sheet.right() + t.space_8, sheet.top()),
                pane,
                &preview_footer,
                |ui| {
                    self.previews.pane(ui, &key, size);
                },
            );
        }
        if let Some(suggestion) = apply_suggestion {
            self.query = suggestion;
            self.refresh(engine);
        }
        if ai_search_clicked {
            let text = self.search_text();
            if self.online.name.is_some() {
                if text.trim().is_empty() {
                    self.notice =
                        Some("Type a part description first, then click Search with AI.".into());
                } else {
                    self.online.generation = self.online.generation.wrapping_add(1);
                    self.online.asked = Some(text.clone());
                    self.online.reply = None;
                    self.online.nl_pending = Some((self.online.generation, text));
                    self.notice = None;
                    self.local_generation = self.local_generation.wrapping_add(1);
                }
            } else {
                self.notice = Some(
                    "Offline mode — smart parametric search is active locally; connect an online registry in Settings › Libraries for AI search."
                        .into(),
                );
            }
        }
        if manage {
            self.events.push(PaletteEvent::ManageSources);
        }
        if focused {
            self.focus = false;
        }
        if let Some((comp, choice)) = place_selected_now {
            self.set_selected_physical(comp, choice);
            action = Some(PaletteAction::Place {
                component: comp,
                physical: Some(choice),
                keep_open: false,
            });
        }
        if let Some(i) = picked
            && self.choice.is_none()
        {
            self.highlighted = i;
            action = self.activate_highlighted(engine, placeable, false, true);
        }
        match chosen {
            Some(Choice::KeepBoth(pick)) => {
                self.events.push(PaletteEvent::PlaceFrom {
                    pick,
                    other_revision: OtherRevision::KeepBoth,
                });
                self.close();
                action = Some(PaletteAction::Close);
            }
            Some(Choice::Update(pick)) => {
                self.events.push(PaletteEvent::UpdateProjectCopy(pick));
                self.close();
                action = Some(PaletteAction::Close);
            }
            Some(Choice::Cancel) => self.choice = None,
            None => {}
        }
        let entry = self.highlighted_hit().map(|h| h.entry.clone());
        match action {
            Some(PaletteAction::Place { keep_open, .. }) => {
                if let Some(entry) = &entry {
                    self.used_entry(entry);
                }
                if !keep_open {
                    self.close();
                }
            }
            Some(
                PaletteAction::Pick { .. }
                | PaletteAction::Assign { .. }
                | PaletteAction::UpdateAndAssign { .. }
                | PaletteAction::PlaceInSchematic(_),
            ) => {
                if let Some(entry) = &entry {
                    self.used_entry(entry);
                }
                self.close();
            }
            _ => {}
        }
        action
    }

    /// The docked Choose part dialog (assign mode), drawn in the subject
    /// slot `ui` offers: who gets the Part, the filter and its one hint
    /// line, the fitting Parts (the highlighted one expanded with its
    /// rated values and sources), then New Part for these values…. Choose
    /// returns the Part; the assignment's refusal comes back to the
    /// dialog's refusal row and success closes it with an Undo toast.
    pub fn choose_dialog(&mut self, ui: &mut Ui, engine: &Engine) -> Option<ChooseAction> {
        let Mode::Assign { instances } = &self.mode else {
            return None;
        };
        if !self.open {
            return None;
        }
        let instances = instances.clone();
        let ctx = ui.ctx().clone();
        let id = egui::Id::unique(CHOOSE_DIALOG);
        if let Some(refused) = refusal::claim(&ctx, Origin::Dialog(id)) {
            self.refusal = Some(refused);
            self.submitted = None;
        }
        if let Some((revision, done)) = self.submitted.take()
            && !engine.still_at(revision)
        {
            kit::toast::post(&ctx, Level::Ok, done, vec![ToastAction::Undo]);
            self.close();
            return None;
        }
        self.refresh(engine);
        let (up, down) = ctx.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
            )
        });
        let count = self.row_count();
        if down && count > 0 {
            self.highlighted = (self.highlighted + 1).min(count - 1);
            self.folded = false;
        }
        if up {
            self.highlighted = self.highlighted.saturating_sub(1);
            self.folded = false;
        }
        self.highlighted = self.highlighted.min(count.saturating_sub(1));
        let project = engine.project();
        let designators: Vec<String> = instances
            .iter()
            .filter_map(|id| project.instance(*id))
            .map(|i| i.designator.clone())
            .collect();
        let who = crate::resolve_parts::designator_summary(&designators);
        let hits: Vec<Hit> = self.hits().to_vec();
        let upgrades: Vec<(Hit, ComponentRef)> = self
            .results
            .as_ref()
            .map(|r| r.assign_upgrades.clone())
            .unwrap_or_default();
        let mismatches: Vec<(Hit, String)> = self
            .results
            .as_ref()
            .map(|r| r.assign_mismatches.clone())
            .unwrap_or_default();
        let total = hits.len();
        let invalid = match self.results.as_ref().map(|r| &r.report) {
            Some(Err(error)) => Some(error.clone()),
            _ => None,
        };
        let highlighted = self.highlighted;
        let hit = self.highlighted_hit().cloned();
        let part = self.highlighted_part();
        let newer = hit.as_ref().and_then(|h| self.newer_target(&h.entry));
        let primary = if newer.is_some() {
            "Review update…"
        } else {
            "Choose"
        };
        let folder = hit
            .as_ref()
            .is_some_and(|h| h.entry.source != Source::Project);
        let disabled = match (part, count) {
            (Some(_), _) => None,
            (None, _) if folder => None,
            (None, 0) => Some("No fitting part to choose"),
            (None, _) => Some("Select a manufacturer part first"),
        };
        let status = newer.map(|t| format!("Updates {who} to {} first", t.revision));
        let shown_refusal = self.refusal.clone();
        let panel = DialogPanel {
            id,
            icon: "library",
            title: "Choose part",
            kind: "Part",
            body_rows: 18.0,
            primary,
            primary_kind: kit::dialog::PrimaryKind::Normal,
            primary_disabled: disabled,
            refusal: shown_refusal.as_deref(),
            reset_scroll: std::mem::take(&mut self.reset),
            status: status.as_deref(),
        };
        let focus = std::mem::take(&mut self.focus);
        let folded = self.folded;
        let max_rows = if self.show_all {
            hits.len()
        } else {
            kit::LIST_MAX_ROWS
        };
        let targets = self.targets.clone();
        let mut changed = false;
        let mut picked = None;
        let mut toggled = None;
        let mut show_all = false;
        let mut new_part = false;
        let query = &mut self.query;
        let action = panel.show(ui, |ui| {
            let t = Tokens::get();
            kit::value_row(ui, "Assign to", &who);
            let field = id.with("query");
            if focus {
                ui.memory_mut(|m| m.request_focus(field));
            }
            let top = ui.cursor().min;
            let width = ui.available_width();
            // Hide structural scope tokens (`kind:part`, `implements:<id>/<rev>`) from the
            // user's visible filter box while preserving them in `query` for search/matching.
            let mut hidden_tokens: Vec<String> = Vec::new();
            let mut visible_tokens: Vec<String> = Vec::new();
            for tok in query.split_whitespace() {
                if tok == "kind:part" || tok.starts_with("implements:") {
                    hidden_tokens.push(tok.to_owned());
                } else {
                    visible_tokens.push(tok.to_owned());
                }
            }
            let mut visible_query = visible_tokens.join(" ");
            changed = kit::filter_field(
                ui,
                field,
                &mut visible_query,
                "Filter by MPN, manufacturer, or value…",
                invalid.is_some(),
                MAX_QUERY,
            )
            .changed;
            if changed {
                let mut combined = hidden_tokens;
                if !visible_query.trim().is_empty() {
                    combined.push(visible_query.trim().to_owned());
                }
                *query = combined.join(" ");
            }
            if let Some(message) = &invalid {
                let ring = ui.interact(
                    Rect::from_min_size(top, egui::vec2(width, t.control_height)),
                    id.with("ring"),
                    egui::Sense::hover(),
                );
                kit::field_error(ui, &ring, message, false);
            }
            kit::hint(ui, CHOOSE_HINT, CHOOSE_TIP);
            kit::section(
                ui,
                "choose-fitting",
                "Fitting parts",
                true,
                Some(total),
                |ui| {
                    if hits.is_empty() {
                        kit::status(
                            ui,
                            if !mismatches.is_empty() {
                                "No part matches this package and rating yet"
                            } else {
                                "No part of this component meets these values yet"
                            },
                            Tone::Dim,
                        );
                    }
                    let frame = kit::list_frame(ui, hits.len(), max_rows, |ui, index| {
                        let Some(hit) = hits.get(index) else {
                            return;
                        };
                        let selected = index == highlighted;
                        let open = selected && !folded;
                        let primary = choose_primary_label(&hit.entry);
                        let secondary = choose_secondary(&hit.entry, &targets);
                        let response = kit::tree_row(
                            ui,
                            egui::Id::unique(("choose-part-row", hit.entry.key())),
                            &kit::Row {
                                fold: Some(open),
                                icon: "library",
                                label: &primary,
                                secondary: &secondary,
                                selected,
                                ..Default::default()
                            },
                        );
                        if response.fold || (response.clicked && selected) {
                            toggled = Some(index);
                        } else if response.clicked {
                            picked = Some(index);
                        }
                        if open && let Some(part) = part_of(&hit.entry) {
                            part_details(ui, engine, part);
                        }
                    });
                    show_all = frame.show_all;
                    if total > hits.len() {
                        kit::hint(
                            ui,
                            &format!("Showing {} of {total}; narrow the filter", hits.len()),
                            "",
                        );
                    }
                },
            );
            if !upgrades.is_empty() {
                let base_idx = hits.len();
                kit::section(
                    ui,
                    "choose-upgrades",
                    "Revision upgrades",
                    true,
                    Some(upgrades.len()),
                    |ui| {
                        kit::list_frame(ui, upgrades.len(), max_rows, |ui, idx| {
                            let Some((hit, target)) = upgrades.get(idx) else {
                                return;
                            };
                            let slot_idx = base_idx + idx;
                            let selected = slot_idx == highlighted;
                            let open = selected && !folded;
                            let secondary = format!("needs {}", target.revision);
                            let response = kit::tree_row(
                                ui,
                                egui::Id::unique(("choose-upgrade-row", hit.entry.key())),
                                &kit::Row {
                                    fold: Some(open),
                                    icon: "library",
                                    label: &hit.entry.name,
                                    secondary: &secondary,
                                    selected,
                                    ..Default::default()
                                },
                            );
                            if response.fold || (response.clicked && selected) {
                                toggled = Some(slot_idx);
                            } else if response.clicked {
                                picked = Some(slot_idx);
                            }
                            if open && let Some(part) = part_of(&hit.entry) {
                                part_details(ui, engine, part);
                            }
                        });
                    },
                );
            }
            if !mismatches.is_empty() {
                kit::section(
                    ui,
                    "choose-incompatible",
                    "Other packages / incompatible",
                    true,
                    Some(mismatches.len()),
                    |ui| {
                        for (hit, reason) in &mismatches {
                            let primary = choose_primary_label(&hit.entry);
                            let sub = hit
                                .entry
                                .manufacturer
                                .as_deref()
                                .map(|m| format!("{primary} · {m}"))
                                .unwrap_or(primary);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = t.space_2;
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(sub)
                                            .font(sparksmith_ui::ui_kit::type_face::semibold(
                                                t.font_label,
                                            ))
                                            .color(t.form_ink),
                                    )
                                    .wrap(),
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(reason)
                                            .size(t.font_small)
                                            .color(t.form_dim),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(t.space_4);
                            });
                        }
                    },
                );
            }
            kit::actions(ui, |ui| {
                new_part = ui_kit::button(ui, "New Part for these values…", Button::Normal)
                    .on_hover_text(
                        "Open the component's Parts editor with a draft rated at these values",
                    )
                    .clicked();
            });
        });
        if changed {
            self.refresh(engine);
        }
        if let Some(index) = picked {
            self.highlighted = index;
            self.folded = false;
        }
        if let Some(index) = toggled {
            self.folded = !self.folded;
            self.highlighted = index;
        }
        if show_all {
            self.show_all = true;
        }
        if new_part && let Some(instance) = instances.first().and_then(|id| project.instance(*id)) {
            let values = sparksmith_core::instances::requirements(&project.library, instance)
                .map(|r| crate::resolve_parts::requirement_values(&r))
                .unwrap_or_default();
            self.close();
            return Some(ChooseAction::NewPart((instance.component.id, values)));
        }
        match action {
            Some(DialogAction::Cancel) => {
                self.close();
                Some(ChooseAction::Cancel)
            }
            Some(DialogAction::Primary) => {
                let entry = self.highlighted_hit().map(|h| h.entry.clone());
                let chosen = self.choose_part();
                if let (Some(entry), Some(_)) = (&entry, &chosen) {
                    self.used_entry(entry);
                }
                match chosen {
                    Some(PaletteAction::Assign { instances, part }) => {
                        refusal::mark(&ctx, Origin::Dialog(id));
                        self.refusal = None;
                        let name = entry.map_or_else(|| "the part".to_owned(), |e| e.name);
                        self.submitted = Some((
                            engine.revision(),
                            refusal::clip(&format!("Assigned {name} to {who}"), MAX_TITLE),
                        ));
                        Some(ChooseAction::Assign { instances, part })
                    }
                    // A folder Part: the app imports and assigns it.
                    Some(PaletteAction::Close) => {
                        self.close();
                        None
                    }
                    Some(PaletteAction::UpdateAndAssign {
                        instances,
                        part,
                        target,
                    }) => {
                        self.close();
                        Some(ChooseAction::UpdateAndAssign {
                            instances,
                            part,
                            target,
                        })
                    }
                    _ => None,
                }
            }
            None => None,
        }
    }

    /// Enter or a click on a folder component: ask the app for
    /// `library.place_from`. Without Shift the sheet closes; a refusal
    /// reopens it (see [`Self::offer_choice`]).
    fn place_folder(&mut self, keep_open: bool, to_schematic: bool) -> Option<PaletteAction> {
        let hit = self.highlighted_hit()?;
        if self.board && !to_schematic {
            self.notice = Some(board_refusal(&hit.entry.name));
            return None;
        }
        let key = hit.entry.key();
        let pick = FolderPick::of(&hit.entry)?;
        self.notice = None;
        self.events.push(PaletteEvent::PlaceFrom {
            pick,
            other_revision: OtherRevision::Refuse,
        });
        self.used_key(key);
        if keep_open {
            None
        } else {
            self.close();
            Some(PaletteAction::Close)
        }
    }

    /// Folder names in group order (group `i + 1` is `names[i]`).
    fn group_names(&self) -> Vec<String> {
        self.context
            .sources
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    /// The COMPONENT preview of the highlighted result in the properties
    /// card, from `library.inspect`. Assign mode has no preview: the Choose
    /// part dialog shows its Parts.
    pub fn preview(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
    ) -> Option<crate::schematic_editor::NewPartRequest> {
        if matches!(self.mode, Mode::Assign { .. }) {
            return None;
        }
        if let Some(candidate) = self.highlighted_generic() {
            generic_preview(ui, candidate);
            return None;
        }
        if let Some(hit) = self.highlighted_template() {
            template_preview(ui, hit);
            return None;
        }
        if let Some(hit) = self
            .highlighted_hit()
            .filter(|h| h.entry.source != Source::Project)
        {
            let source = match hit.entry.source {
                Source::Online(_) => self.online.name.as_ref().map(|n| format!("Online · {n}")),
                _ => self
                    .group_names()
                    .get(self.group(&hit.entry).wrapping_sub(1))
                    .cloned(),
            };
            folder_preview(ui, &hit.entry, source.as_deref().unwrap_or("Library"));
            return None;
        }
        let Some(component) = self.highlighted() else {
            kit::section(ui, "palette-component", "Component", true, None, |ui| {
                kit::hint(
                    ui,
                    "Type to find a component: 10k 0603, res>=10k, tol<=1%",
                    "Field values filter by meaning: res>=10k, tol<=1%, C:1n..100n. \
                     pkg: matches package names only.",
                );
            });
            return None;
        };
        let update = self
            .highlighted_hit()
            .and_then(|h| h.entry.update.clone().map(|u| (u, h.entry.name.clone())));
        self.component_preview(ui, engine, component, update);
        None
    }

    /// The COMPONENT preview of one published revision: the highlighted
    /// row, or the one the Place tool holds while the palette is closed.
    /// `update` is the Library row of a project copy whose source moved on;
    /// its Update… asks the app for the import-then-review.
    pub fn component_preview(
        &mut self,
        ui: &mut Ui,
        engine: &Engine,
        component: ComponentRef,
        update: Option<(UpdateAvailable, String)>,
    ) {
        let fresh = self
            .preview
            .as_ref()
            .is_some_and(|(revision, c, _)| *revision == engine.revision() && *c == component);
        if !fresh {
            let report = match engine.query(Query::InspectLineage {
                lineage: component.id,
                revision: Some(component.revision),
            }) {
                Ok(QueryResult::Lineage(report)) => Ok(*report),
                Ok(_) => Err("unexpected report".into()),
                Err(error) => Err(crate::refusal::shown_error(&error)),
            };
            self.preview = Some((engine.revision(), component, report));
        }
        let Some((_, _, report)) = &self.preview else {
            return;
        };
        let mut chosen_override: Option<sparksmith_core::model::PhysicalChoice> = None;
        let current_physical = self.selected_physical.get(&component).copied();
        match report {
            Ok(report) => {
                chosen_override = component_section(ui, report, current_physical);
            }
            Err(error) => {
                kit::section(ui, "palette-component", "Component", true, None, |ui| {
                    kit::refusal(ui, error);
                });
            }
        }
        if let Some(choice) = chosen_override {
            self.set_selected_physical(component, choice);
        }
        if let Some((update, name)) = update
            && let Some(pick) = library_row(ui, &update, &name)
        {
            self.events.push(PaletteEvent::UpdateProjectCopy(pick));
            self.close();
        }
    }
}

/// What choosing the highlighted generic part does.
fn generic_preview(ui: &mut Ui, candidate: &GeneratorCandidate) {
    kit::section(ui, "palette-generic", "Generic part", true, None, |ui| {
        kit::value_row(ui, "Part", &candidate.name);
        if let Some(reason) = candidate.refusal() {
            kit::refusal(ui, &reason);
            return;
        }
        for badge in &candidate.badges {
            kit::hint(ui, &badge.label, &badge.tip);
        }
        kit::value_row(ui, "Values", &candidate.detail);
        match candidate.standing {
            Standing::New => {
                kit::hint(
                    ui,
                    "Not a component yet: choosing it makes one with its generator, then you place it",
                    "It starts with no manufacturer part; choose one per instance when you know it.",
                );
            }
            Standing::Update {
                made_by, version, ..
            } => {
                kit::hint(
                    ui,
                    &format!(
                        "Made by version {made_by}; version {version} would make its next revision"
                    ),
                    "Choosing it opens the generator form; placed parts keep their revision until you update them.",
                );
            }
            _ => {}
        }
    });
}

/// What choosing the highlighted generator preset makes.
fn template_preview(ui: &mut Ui, hit: &PresetHit) {
    kit::section(ui, "palette-template", "From generator", true, None, |ui| {
        kit::value_row(ui, "Preset", &hit.name);
        kit::value_row(
            ui,
            "Generator",
            &format!("{} · version {}", hit.title, hit.version),
        );
        kit::value_row(ui, "Values", &hit.detail);
        if matches!(hit.standing, Standing::New) {
            kit::hint(
                ui,
                "Not a component yet: choosing it makes one with its generator, then you place it",
                "",
            );
        }
    });
}

/// Semantic hover description for every readiness and capability badge.
fn badge_tip(badge: catalog::Badge, present: bool) -> &'static str {
    match (badge, present) {
        (catalog::Badge::Symbol, true) => "Has schematic symbol",
        (catalog::Badge::Symbol, false) => "Missing schematic symbol",
        (catalog::Badge::Footprint, true) => "Has PCB footprint",
        (catalog::Badge::Footprint, false) => "Missing PCB footprint",
        (catalog::Badge::Model, true) => "Has 3D package model",
        (catalog::Badge::Model, false) => "Missing 3D package model",
        (catalog::Badge::Mpn, true) => "Orderable manufacturer part number",
        (catalog::Badge::Mpn, false) => "Generic component (no MPN assigned)",
        (catalog::Badge::Pinout, true) => "Has pinout metadata",
        (catalog::Badge::Pinout, false) => "No pinout metadata",
        (catalog::Badge::Blueprint, true) => "Has reference layout blueprint",
        (catalog::Badge::Blueprint, false) => "No reference layout blueprint",
        (catalog::Badge::PinRules, true) => "Has smart pin rules",
        (catalog::Badge::PinRules, false) => "No smart pin rules",
        (catalog::Badge::MatingPorts, true) => "Has 3D mating ports",
        (catalog::Badge::MatingPorts, false) => "No 3D mating ports",
        (catalog::Badge::Spice, true) => "Has SPICE simulation model",
        (catalog::Badge::Spice, false) => "No SPICE simulation model",
        (catalog::Badge::DigitalSim, true) => "Has digital / HDL simulation model",
        (catalog::Badge::DigitalSim, false) => "No digital / HDL simulation model",
        (catalog::Badge::Ibis, true) => "Has IBIS simulation model",
        (catalog::Badge::Ibis, false) => "No IBIS simulation model",
        (catalog::Badge::Touchstone, true) => "Has Touchstone S-parameter model",
        (catalog::Badge::Touchstone, false) => "No Touchstone S-parameter model",
        (catalog::Badge::Thermal, true) => "Has thermal ratings",
        (catalog::Badge::Thermal, false) => "No thermal ratings",
    }
}

/// The core readiness badges a row shows, always all four (with clear semantic tooltips).
fn badges(entry: &CatalogEntry) -> [kit::SearchBadge<'static>; 4] {
    catalog::Badge::CORE.map(|badge| {
        let present = entry.badges.get(badge);
        kit::SearchBadge {
            label: badge.label(),
            present,
            accent: false,
            tip: badge_tip(badge, present),
        }
    })
}

/// Active smart-part capability badges, rendered as subtle accent pills only when present.
fn capability_badges(entry: &CatalogEntry) -> Vec<kit::SearchBadge<'static>> {
    catalog::Badge::CAPABILITIES
        .into_iter()
        .filter(|badge| entry.badges.get(*badge))
        .map(|badge| kit::SearchBadge {
            label: badge.label(),
            present: true,
            accent: true,
            tip: badge_tip(badge, true),
        })
        .collect()
}

/// Badges displayed in the Place palette row list: active smart-part capability
/// pills followed by the compact core readiness row (omitting the absent `MPN`
/// chip on generic components so it never visually mimics an active orderable
/// MPN badge in Light mode).
fn visible_row_badges(entry: &CatalogEntry) -> Vec<kit::SearchBadge<'static>> {
    let mut out = capability_badges(entry);
    out.extend(
        badges(entry).into_iter().filter(|b| {
            !(b.label == "MPN" && !b.present && entry.kind == DefinitionKind::Component)
        }),
    );
    out
}

fn detail(entry: &CatalogEntry, rows: &RowContext) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.extend(entry.manufacturer.iter().cloned());
    parts.extend(entry.key_values().into_iter().take(4).map(str::to_owned));
    if let Some(revision) = entry.revision {
        parts.push(match entry.source {
            Source::Project => format!("project {revision}"),
            Source::Library(_) => format!("library {revision}"),
            Source::Online(_) => format!("online {revision}"),
        });
    }
    // The project row and the folder row of one lineage name each other.
    match (entry.source, entry.origin, entry.source_lineage) {
        (Source::Project, Some(origin), _) => {
            parts.push(format!("from {}", rows.name(origin.library)));
        }
        (Source::Library(library) | Source::Online(library), _, Some(lineage)) => {
            if let Some(copy) = rows.copies.get(&(library, lineage)) {
                parts.push(format!("in project {copy}"));
            }
        }
        _ => {}
    }
    match rows
        .usage
        .get(&entry.lineage)
        .filter(|_| entry.source == Source::Project)
    {
        Some(by_revision) if by_revision.len() == 1 => {
            if let Some((revision, count)) = by_revision.iter().next() {
                parts.push(format!("{revision} used {count}×"));
            }
        }
        Some(by_revision) => {
            let each: Vec<String> = by_revision
                .iter()
                .map(|(revision, count)| format!("{revision} ×{count}"))
                .collect();
            parts.push(format!("used {}", each.join(", ")));
        }
        None if entry.used > 0 && entry.source == Source::Project => {
            parts.push(format!("used {}×", entry.used));
        }
        None => {}
    }
    parts.join(" · ")
}

/// A project entry copied from a folder that has moved on, as a chip: the
/// newer revision, or the copied revisions whose records changed on disk.
fn update_chip(entry: &CatalogEntry) -> Option<(String, bool)> {
    let update = entry.update.as_ref()?;
    if let Some(advisory) = &update.advisory {
        let label = if advisory.yanked {
            "Yanked"
        } else if advisory.is_yanked_or_error() {
            "Error advisory"
        } else {
            "Advisory"
        };
        return Some((label.to_owned(), true));
    }
    if !update.modified.is_empty() {
        let revisions: Vec<String> = update.modified.iter().map(Revision::to_string).collect();
        return Some((format!("{} changed", revisions.join(", ")), true));
    }
    (update.latest > update.origin.revision).then(|| (format!("Update {}", update.latest), false))
}

/// The tip of [`update_chip`].
fn update_tip(entry: &CatalogEntry) -> Option<String> {
    let update = entry.update.as_ref()?;
    if let Some(advisory) = &update.advisory {
        let fixed = advisory
            .fixed_in
            .map(|v| format!(" Fixed in {v}."))
            .unwrap_or_default();
        return Some(format!("{}{fixed}", advisory.message.trim()));
    }
    Some(if update.modified.is_empty() {
        format!(
            "{} has {}; this project has {}.",
            update.source, update.latest, update.local.revision
        )
    } else {
        let revisions: Vec<String> = update.modified.iter().map(Revision::to_string).collect();
        format!(
            "{} of this lineage changed in {} after the project copied it; the project keeps its copy.",
            revisions.join(", "),
            update.source
        )
    })
}

/// 0 for the project's entries, `i + 1` for the `i`th folder's.
fn group_of(entry: &CatalogEntry, context: &CatalogContext) -> usize {
    match entry.source {
        Source::Project => 0,
        Source::Library(library) => context
            .sources
            .iter()
            .position(|s| s.library == library)
            .map_or(context.sources.len() + 1, |i| i + 1),
        // After every local source (part-search §1.2).
        Source::Online(_) => context.sources.len() + 2,
    }
}

/// The other-revision choice's buttons.
enum Choice {
    KeepBoth(FolderPick),
    Update(FolderPick),
    Cancel,
}

/// The inline Update project copy… / Keep both / Cancel choice under the
/// field, after `library.place_from` refused another project revision.
/// Updating is the default (Enter); keeping two revisions of one part is
/// the riskier choice and stays secondary.
fn choice(ui: &mut Ui, pick: &FolderPick, message: &str) -> Option<Choice> {
    kit::search_message(ui, message, false);
    let mut chosen = None;
    kit::actions(ui, |ui| {
        if kit::primary(ui, "Update project copy…", true)
            .on_hover_text(
                "Copy this revision into the project, then review which instances move to it (Enter)",
            )
            .clicked()
        {
            chosen = Some(Choice::Update(pick.clone()));
        }
        if ui_kit::button(ui, "Keep both", Button::Normal)
            .on_hover_text("Copy this revision beside the project's and place it; both stay in use")
            .clicked()
        {
            chosen = Some(Choice::KeepBoth(pick.clone()));
        }
        if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
            chosen = Some(Choice::Cancel);
        }
    });
    chosen
}

/// The present core readiness badges, then the missing ones: `"sym · fp · 3D · no MPN"`.
fn has_line(badges: &catalog::Badges) -> String {
    let present = catalog::Badge::CORE
        .iter()
        .filter(|b| badges.get(**b))
        .map(|b| b.label().to_owned());
    let missing = catalog::Badge::CORE
        .iter()
        .filter(|b| !badges.get(**b))
        .map(|b| format!("no {}", b.label()));
    present.chain(missing).collect::<Vec<_>>().join(" · ")
}

/// Active smart-part capability badges for the preview pane: e.g. `"Pinout · SPICE · Thermal"`.
fn capabilities_line(badges: &catalog::Badges) -> String {
    catalog::Badge::CAPABILITIES
        .iter()
        .filter(|b| badges.get(**b))
        .map(|b| b.label())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The field values a row shows, shown fields first: "10 kΩ · ±1%".
fn values_line(entry: &CatalogEntry) -> String {
    let shown = entry.fields.iter().filter(|f| f.shown);
    let rest = entry.fields.iter().filter(|f| !f.shown);
    shown
        .chain(rest)
        .map(|f| f.text.as_str())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The description as one hint line, its full text (and the provenance)
/// on hover.
fn description_hint(ui: &mut Ui, description: &str, provenance: &str) {
    let provenance: &str = &readable_provenance(provenance);
    let line = if description.is_empty() {
        provenance
    } else {
        description
    };
    if line.is_empty() {
        return;
    }
    let tip = [description, provenance]
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    kit::hint(ui, line, &tip);
}

/// The COMPONENT preview of a folder entry, from its catalog entry:
/// nothing of it is in the project until it is placed.
fn folder_preview(ui: &mut Ui, entry: &CatalogEntry, source: &str) {
    kit::section(ui, "palette-component", "Component", true, None, |ui| {
        let name = match entry.revision {
            Some(revision) => format!("{} · {revision} (latest)", entry.name),
            None => entry.name.clone(),
        };
        kit::value_row(ui, "Component", &name);
        kit::value_row(ui, "Source", &format!("Library · {source}"));
        let values = values_line(entry);
        if !values.is_empty() {
            kit::value_row(ui, "Values", &values);
        }
        if !entry.packages.is_empty() {
            kit::value_row(ui, "Package", &entry.packages.join(", "));
        }
        kit::value_row(ui, "Has", &has_line(&entry.badges));
        let capabilities = capabilities_line(&entry.badges);
        if !capabilities.is_empty() {
            kit::value_row(ui, "Capabilities", &capabilities);
        }
        kit::hint(
            ui,
            "Placing copies it into the project",
            "Placing copies this revision and what it needs into the project, \
             which then opens without the folder.",
        );
        description_hint(ui, &entry.description, "");
    });
}

/// The revision a Part entry's component is newer than every one of
/// `targets` (instances of the same lineage), if it is.
fn newer_than(entry: &CatalogEntry, targets: &[ComponentRef]) -> Option<ComponentRef> {
    // A folder entry's ids are catalog-local.
    let implements = entry
        .implements
        .filter(|_| entry.source == Source::Project)?;
    (!targets.is_empty()
        && targets
            .iter()
            .all(|t| t.id == implements.id && t.revision < implements.revision))
    .then_some(implements)
}

/// The exact Part revision of a Part entry.
fn part_of(entry: &CatalogEntry) -> Option<PartRef> {
    (entry.kind == DefinitionKind::Part && entry.source == Source::Project)
        .then_some(entry.revision)
        .flatten()
        .map(|r| PartRef::new(entry.lineage, r))
}

/// Primary label for a Part row in `Choose part`: show MPN first (or strip a
/// duplicated manufacturer prefix) so the MPN is never elided behind the maker.
fn choose_primary_label(entry: &CatalogEntry) -> String {
    if let Some(mpn) = entry
        .mpn
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return mpn.to_owned();
    }
    if let Some(maker) = entry
        .manufacturer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && let Some(rest) = entry.name.strip_prefix(maker)
    {
        let trimmed = rest.trim_start_matches([' ', '·', '-', '–', ':']);
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    entry.name.clone()
}

/// A fitting Part's dim trailing text: the revision it needs first, or
/// its maker and revision.
fn choose_secondary(entry: &CatalogEntry, targets: &[ComponentRef]) -> String {
    if let Some(newer) = newer_than(entry, targets) {
        return format!("needs {}", newer.revision);
    }
    let mut parts: Vec<String> = entry.manufacturer.iter().cloned().collect();
    parts.extend(entry.revision.map(|r| r.to_string()));
    parts.join(" · ")
}

/// The highlighted Part's details in its expanded row, as the project
/// library holds it: identity, what it implements, its rated values and
/// its sources.
fn part_details(ui: &mut Ui, engine: &Engine, r: PartRef) {
    let library = &engine.project().library;
    let Some(published) = library.part(r) else {
        kit::status(ui, "This revision is not in the project library", Tone::Dim);
        return;
    };
    let part = &published.definition;
    kit::value_row(ui, "Maker", &part.manufacturer);
    kit::value_row(ui, "MPN", &part.mpn);
    let component = library.component(part.component).map_or_else(
        || part.component.to_string(),
        |c| format!("{} · {}", c.meta.name, part.component.revision),
    );
    kit::value_row(ui, "Implements", &component);
    kit::value_row(
        ui,
        "Footprint",
        &sparksmith_core::instances::binding_name(library, part.binding),
    );
    for spec in &part.specs {
        let label = library
            .field_view(spec.field)
            .map_or_else(|| spec.field.to_string(), |v| v.field.meta.name.clone());
        kit::value_row(
            ui,
            &label,
            &format!(
                "{} · {}",
                crate::part_editor::spec_text(library, spec),
                crate::part_editor::meaning_label(spec.meaning)
            ),
        );
    }
    for reference in &part.references {
        let shown = reference
            .url
            .clone()
            .or_else(|| reference.asset.as_ref().map(|_| "attached copy".into()))
            .unwrap_or_default();
        kit::value_row(ui, &reference.title, &shown);
    }
    for offer in &part.offers {
        kit::value_row(ui, &offer.distributor, &offer.sku);
    }
}

/// A shipped part file's row: its title, and what it is for.
fn builtin_row(
    ui: &mut Ui,
    index: usize,
    part: &BuiltinPart,
    query: &str,
    highlighted: bool,
) -> egui::Response {
    let detail = if part.component.is_some() {
        "Shipped · component with symbol, footprint and 3D body"
    } else if part.mechanical {
        "Shipped · placed on the board in PCB Layout"
    } else {
        "Shipped · a package's 3D body"
    };
    kit::search_row(
        ui,
        egui::Id::unique("place-palette-builtin").with(index),
        &kit::SearchRow {
            icon: "component",
            label: &part.title,
            query,
            detail,
            badges: &[],
            highlighted,
        },
    )
}

fn row(
    ui: &mut Ui,
    hit: &Hit,
    query: &str,
    highlighted: bool,
    targets: &[ComponentRef],
    favourite: bool,
    rows: &RowContext,
) -> egui::Response {
    let entry = &hit.entry;
    let badges = visible_row_badges(entry);
    let mut detail = detail(entry, rows);
    if let Some(newer) = newer_than(entry, targets) {
        detail = format!("needs update to {} · {detail}", newer.revision);
    }
    let chip = update_chip(entry);
    let id = egui::Id::unique(("place-palette-row", entry.key()));
    let shown = kit::SearchRow {
        icon: if entry.kind == DefinitionKind::Part {
            "library"
        } else {
            "component"
        },
        label: &entry.name,
        query,
        detail: &detail,
        badges: &badges,
        highlighted,
    };
    let response = if favourite || chip.is_some() {
        kit::search_row_marked(
            ui,
            id,
            &shown,
            kit::RowMarks {
                star: favourite,
                chip: chip.as_ref().map(|(label, warning)| kit::RowChip {
                    label,
                    warning: *warning,
                }),
            },
        )
    } else {
        kit::search_row(ui, id, &shown)
    };
    match update_tip(entry) {
        Some(tip) => response.on_hover_text(tip),
        None => response,
    }
}

/// Render compact explainable match pills (`3.3 V ✓ · 600 mA ≥ 500 mA ✓ · SOT-23-5 ✓`)
/// for the highlighted search result.
fn render_match_chips(ui: &mut Ui, chips: &[MatchChip]) {
    let t = Tokens::get();
    let (r, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), t.space_24),
        egui::Sense::hover(),
    );
    let painter = ui.painter().with_clip_rect(r);
    let mut x = r.left() + t.space_4;
    let radius = t.radius_xl.saturating_sub(t.space_6 as u8);
    for chip in chips {
        let accent = matches!(
            chip.kind,
            MatchChipKind::Parametric
                | MatchChipKind::Package
                | MatchChipKind::Mpn
                | MatchChipKind::Pins
        );
        let ink = if accent { t.accent } else { t.form_dim };
        let fill = if accent {
            t.accent_soft
        } else {
            t.dialog_footer
        };
        let galley = painter.layout_no_wrap(
            chip.label.clone(),
            egui::FontId::proportional(t.font_small),
            ink,
        );
        let size = galley.size() + egui::vec2(t.space_12, t.space_4);
        if x + size.x > r.right() - t.space_4 {
            break;
        }
        let rect = Rect::from_min_size(pos2(x, r.center().y - size.y / 2.0), size);
        t.container_rect(&painter, rect, radius, fill, t.dialog_rule);
        painter.galley(rect.min + egui::vec2(t.space_6, t.space_2), galley, ink);
        x = rect.right() + t.space_4;
    }
}

/// An online registry row: a folder row with the registry's chip, its
/// review state in words ("online · not reviewed" stands out).
fn online_row(
    ui: &mut Ui,
    online: &sparksmith_automation::session::online::OnlineHit,
    query: &str,
    highlighted: bool,
    favourite: bool,
    rows: &RowContext,
) -> egui::Response {
    let entry = &online.hit.entry;
    let badges = visible_row_badges(entry);
    let detail = detail(entry, rows);
    let chip = format!("online · {}", online.review_label());
    let id = egui::Id::unique(("place-palette-online", entry.key()));
    let shown = kit::SearchRow {
        icon: if entry.kind == DefinitionKind::Part {
            "library"
        } else {
            "component"
        },
        label: &entry.name,
        query,
        detail: &detail,
        badges: &badges,
        highlighted,
    };
    kit::search_row_marked(
        ui,
        id,
        &shown,
        kit::RowMarks {
            star: favourite,
            chip: Some(kit::RowChip {
                label: &chip,
                warning: !online.reviewed(),
            }),
        },
    )
    .on_hover_text(if online.reviewed() {
        "From the online library; a person reviewed it. Placing it imports an exact copy."
    } else {
        "From the online library; nobody has reviewed it yet. Placing it imports an exact copy."
    })
}

/// The LIBRARY row of a project entry whose source moved on: the newer
/// revision with Update… (the same import-then-review as the
/// other-revision choice), and a hint when copied revisions changed there.
fn library_row(ui: &mut Ui, update: &UpdateAvailable, name: &str) -> Option<FolderPick> {
    let mut pick = None;
    kit::section(ui, "palette-library", "Library", true, None, |ui| {
        if update.advisory.is_some()
            && let Some(advisory_pick) = crate::issues::render_advisory_banner(ui, update, name)
        {
            pick = Some(advisory_pick);
        }
        if update.latest > update.origin.revision {
            let summary = format!("{} available from {}", update.latest, update.source);
            if kit::summary_row(ui, &summary, Some("Update…")) {
                pick = Some(FolderPick {
                    library: update.origin.library,
                    lineage: update.origin.lineage,
                    revision: update.latest,
                    name: name.to_owned(),
                });
            }
        } else {
            kit::value_row(ui, "Source", &update.source);
        }
        if !update.modified.is_empty() {
            let revisions: Vec<String> = update.modified.iter().map(Revision::to_string).collect();
            let revisions = revisions.join(", ");
            kit::hint(
                ui,
                &format!("{revisions} changed in {} since copied", update.source),
                &format!(
                    "{revisions} changed in {} after the project copied it. The project keeps its copy.",
                    update.source
                ),
            );
        }
    });
    pick
}

/// Every distinct `(binding, footprint)` physical choice offered by `component`,
/// with a human-readable package/footprint label.
pub fn physical_choices(
    project: &sparksmith_core::Project,
    component: ComponentRef,
) -> Vec<(sparksmith_core::model::PhysicalChoice, String)> {
    let library = &project.library;
    let Some(published) = library.component(component) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for &b_ref in &published.definition.implementations {
        let Some(binding) = library.binding(b_ref) else {
            continue;
        };
        let pkg_name = library
            .package(binding.definition.package)
            .map(|p| p.meta.name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| binding.meta.name.clone());
        let multiple_fps = binding.definition.footprints.len() > 1;
        for &fp_ref in &binding.definition.footprints {
            let fp_name = library
                .footprint(fp_ref)
                .map(|f| f.meta.name.clone())
                .unwrap_or_default();
            let label = if multiple_fps && !fp_name.is_empty() && fp_name != pkg_name {
                format!("{pkg_name} · {fp_name}")
            } else if !pkg_name.is_empty() {
                pkg_name.clone()
            } else {
                fp_name
            };
            out.push((
                sparksmith_core::model::PhysicalChoice {
                    binding: b_ref.id,
                    footprint: fp_ref.id,
                },
                label,
            ));
        }
    }
    out
}

enum AssignFit {
    ExactFit,
    RevisionUpgrade { target: ComponentRef },
    Mismatch(String),
}

/// Evaluate whether `entry` genuinely fits EVERY selected target instance using
/// `sparksmith-core`'s real binding, revision, and specification checks.
fn classify_assign_part(
    project: &sparksmith_core::Project,
    instances: &[Id],
    targets: &[ComponentRef],
    entry: &CatalogEntry,
) -> AssignFit {
    if entry.source != Source::Project {
        // Folder/online Part: check package names against target instances' bound packages
        // when both are known so mismatched packages aren't listed as fitting.
        if !entry.packages.is_empty() {
            for &id in instances {
                let Some(inst) = project.instance(id) else {
                    continue;
                };
                if let Some(bound_pkg) = instance_package_name(&project.library, inst)
                    && !entry
                        .packages
                        .iter()
                        .any(|p| p.eq_ignore_ascii_case(&bound_pkg))
                {
                    return AssignFit::Mismatch(format!(
                        "Package/binding mismatch: part uses {}, {} is bound to {bound_pkg}",
                        entry.packages.join(", "),
                        inst.designator,
                    ));
                }
            }
        }
        return AssignFit::ExactFit;
    }

    let Some(part_ref) = part_of(entry) else {
        return AssignFit::Mismatch("Not a manufacturer part".into());
    };
    let Some(published_part) = project.library.part(part_ref) else {
        return AssignFit::Mismatch("Part revision is missing from the project library".into());
    };
    let part_def = &published_part.definition;

    // Check revision-upgrade candidate first: every instance is on an older revision
    // of the Part's component lineage. Still verify binding lineage + rated specs!
    if let Some(target) = newer_than(entry, targets) {
        let mut mismatch_reasons = Vec::new();
        for &id in instances {
            let Some(inst) = project.instance(id) else {
                continue;
            };
            if let Some(phys) = inst.physical
                && phys.binding != part_def.binding.id
            {
                let part_pkg =
                    sparksmith_core::instances::binding_name(&project.library, part_def.binding);
                let inst_pkg = instance_binding_label(&project.library, inst);
                mismatch_reasons.push(format!(
                    "Package/binding mismatch: part uses {part_pkg}, {} is bound to {inst_pkg}",
                    inst.designator
                ));
                continue;
            }
            let mut probe = inst.clone();
            probe.part = Some(part_ref);
            let findings = sparksmith_core::instances::part_findings(&project.library, &probe);
            for f in findings {
                if f.code != "part.newer_component" {
                    mismatch_reasons.push(f.message);
                }
            }
        }
        return if mismatch_reasons.is_empty() {
            AssignFit::RevisionUpgrade { target }
        } else {
            AssignFit::Mismatch(mismatch_reasons.join(" "))
        };
    }

    // Same-revision (or non-upgrade) check: run core's exact `part_findings` for each target.
    let mut mismatch_reasons = Vec::new();
    for &id in instances {
        let Some(inst) = project.instance(id) else {
            continue;
        };
        let mut probe = inst.clone();
        probe.part = Some(part_ref);
        let findings = sparksmith_core::instances::part_findings(&project.library, &probe);
        for f in findings {
            if f.code == "part.binding_mismatch" {
                let part_pkg =
                    sparksmith_core::instances::binding_name(&project.library, part_def.binding);
                let inst_pkg = instance_binding_label(&project.library, inst);
                mismatch_reasons.push(format!(
                    "Package/binding mismatch: part uses {part_pkg}, {} is bound to {inst_pkg}",
                    inst.designator
                ));
            } else {
                mismatch_reasons.push(f.message);
            }
        }
    }
    if mismatch_reasons.is_empty() {
        AssignFit::ExactFit
    } else {
        AssignFit::Mismatch(mismatch_reasons.join(" "))
    }
}

fn instance_binding_label(
    library: &sparksmith_core::library::Library,
    inst: &sparksmith_core::model::ComponentInstance,
) -> String {
    let Some(phys) = inst.physical else {
        return "no physical package".into();
    };
    if let Some(comp) = library.component(inst.component)
        && let Some(b_ref) = comp.definition.implementation(phys.binding)
    {
        return sparksmith_core::instances::binding_name(library, b_ref);
    }
    format!("binding {}", phys.binding)
}

fn instance_package_name(
    library: &sparksmith_core::library::Library,
    inst: &sparksmith_core::model::ComponentInstance,
) -> Option<String> {
    let phys = inst.physical?;
    let comp = library.component(inst.component)?;
    let b_ref = comp.definition.implementation(phys.binding)?;
    let binding = library.binding(b_ref)?;
    let pkg = library.package(binding.definition.package)?;
    Some(pkg.meta.name.clone())
}

/// The COMPONENT preview of one inspected revision: name and revision,
/// key values, interactive package/footprint selector when multiple choices
/// exist (or read-only rows for 0–1 choice), what it has, and an Info line
/// for unpublished draft changes.
fn component_section(
    ui: &mut Ui,
    report: &ItemReport,
    selected_physical: Option<sparksmith_core::model::PhysicalChoice>,
) -> Option<sparksmith_core::model::PhysicalChoice> {
    let entry = &report.entry;
    let mut picked_physical = None;
    kit::section(ui, "palette-component", "Component", true, None, |ui| {
        let revision = entry.revision.map_or_else(
            || "draft".into(),
            |r| {
                if report.latest {
                    format!("{r} (latest)")
                } else {
                    r.to_string()
                }
            },
        );
        kit::value_row(ui, "Component", &format!("{} · {revision}", entry.name));
        let values = values_line(entry);
        if !values.is_empty() {
            kit::value_row(ui, "Values", &values);
        }
        let mut choices: Vec<(sparksmith_core::model::PhysicalChoice, String)> = Vec::new();
        for implementation in &report.implementations {
            let [l, w, h] = implementation.envelope;
            for footprint in &implementation.footprints {
                choices.push((
                    sparksmith_core::model::PhysicalChoice {
                        binding: implementation.binding.id,
                        footprint: footprint.footprint.id,
                    },
                    format!(
                        "{} · {} ({} × {} × {} mm · {})",
                        implementation.package_name,
                        footprint.name,
                        kit::number_text(l),
                        kit::number_text(w),
                        kit::number_text(h),
                        kit::counted(footprint.pads, "pad", "pads"),
                    ),
                ));
            }
        }
        if choices.len() > 1 {
            let mut current = selected_physical;
            let mut options: Vec<(Option<sparksmith_core::model::PhysicalChoice>, String)> =
                vec![(None, "Choose package / footprint…".to_owned())];
            options.extend(choices.iter().map(|(c, label)| (Some(*c), label.clone())));
            if kit::choice_row(ui, "Package", &mut current, &options)
                && let Some(chosen) = current
            {
                picked_physical = Some(chosen);
            }
            if let Some(active) = current
                && let Some(implementation) = report
                    .implementations
                    .iter()
                    .find(|imp| imp.binding.id == active.binding)
            {
                let [l, w, h] = implementation.envelope;
                kit::value_row(
                    ui,
                    "Dimensions",
                    &format!(
                        "{} · {} × {} × {} mm",
                        implementation.package_name,
                        kit::number_text(l),
                        kit::number_text(w),
                        kit::number_text(h)
                    ),
                );
                if let Some(footprint) = implementation
                    .footprints
                    .iter()
                    .find(|fp| fp.footprint.id == active.footprint)
                {
                    kit::value_row(
                        ui,
                        "Footprint",
                        &format!(
                            "{} · {}",
                            footprint.name,
                            kit::counted(footprint.pads, "pad", "pads")
                        ),
                    );
                }
            }
        } else {
            for implementation in &report.implementations {
                let [l, w, h] = implementation.envelope;
                kit::value_row(
                    ui,
                    "Package",
                    &format!(
                        "{} · {} × {} × {} mm",
                        implementation.package_name,
                        kit::number_text(l),
                        kit::number_text(w),
                        kit::number_text(h)
                    ),
                );
                for footprint in &implementation.footprints {
                    kit::value_row(
                        ui,
                        "Footprint",
                        &format!(
                            "{} · {}",
                            footprint.name,
                            kit::counted(footprint.pads, "pad", "pads")
                        ),
                    );
                }
            }
            if report.implementations.is_empty() {
                kit::value_row(ui, "Package", "None · schematic only");
            }
        }
        kit::value_row(ui, "Has", &has_line(&entry.badges));
        let capabilities = capabilities_line(&entry.badges);
        if !capabilities.is_empty() {
            kit::value_row(ui, "Capabilities", &capabilities);
        }
        if entry.draft {
            kit::hint(
                ui,
                "Unpublished draft changes are not placed",
                "This lineage has unpublished draft changes; the published revision is placed.",
            );
        }
        description_hint(ui, &entry.description, &report.provenance);
    });
    picked_physical
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::format::{EditorFile, FILE_VERSION};

    /// One frame of the Choose part dialog in a column-sized slot: its
    /// texts with their centres, and what it returned.
    fn run_dialog(
        ctx: &egui::Context,
        palette: &mut PlacePalette,
        engine: &Engine,
        events: Vec<egui::Event>,
    ) -> (Vec<(String, egui::Pos2)>, Option<ChooseAction>) {
        let mut action = None;
        let output = crate::test_frame::run(
            ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(340.0, 1000.0),
                )),
                events,
                ..Default::default()
            },
            |ui| action = palette.choose_dialog(ui, engine),
        );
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
        (out, action)
    }

    /// Press and release on the text `label`; returns the release frame's
    /// action.
    fn click_dialog(
        ctx: &egui::Context,
        palette: &mut PlacePalette,
        engine: &Engine,
        label: &str,
    ) -> Result<Option<ChooseAction>, Box<dyn std::error::Error>> {
        let (shown, _) = run_dialog(ctx, palette, engine, vec![]);
        let point = shown
            .iter()
            .find(|(t, _)| t == label)
            .map(|(_, p)| *p)
            .ok_or_else(|| format!("missing {label}: {shown:?}"))?;
        let press = |pressed| egui::Event::PointerButton {
            pos: point,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        run_dialog(
            ctx,
            palette,
            engine,
            vec![egui::Event::PointerMoved(point), press(true)],
        );
        Ok(run_dialog(ctx, palette, engine, vec![press(false)]).1)
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Choose part is a docked dialog: it names who gets the Part, keeps
    /// the query in its filter with one hint line and lists the fitting
    /// Parts, the highlighted one expanded. A component row cannot be
    /// chosen and the disabled primary says why; Choose on a Part returns
    /// it for the instances and the dialog waits for the engine. A refusal
    /// shows once on its refusal row and keeps the dialog open. The canvas
    /// sheet draws nothing in assign mode. The result list is set directly:
    /// which entries `library.search` returns is the catalog's concern.
    #[test]
    fn choose_part_is_a_docked_dialog_that_returns_the_highlighted_part()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut engine = Engine::demo()?;
        let part = crate::resolve_parts::demo_part(&mut engine, "EX-R0603-10K0-F")?;
        let QueryResult::Search(mut report) = engine.query(Query::Search {
            query: String::new(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("not a search".into());
        };
        let component = report.results.first().cloned().ok_or("no component")?;
        let mut part_hit = component.clone();
        part_hit.entry.kind = DefinitionKind::Part;
        part_hit.entry.lineage = part.id;
        part_hit.entry.revision = Some(part.revision);
        part_hit.entry.name = "EX-R0603-10K0-F".into();
        report.results = vec![part_hit, component];
        report.total = 2;
        let r1 = engine
            .project()
            .instance_by_designator("R1")
            .ok_or("R1")?
            .id;
        let r2 = engine
            .project()
            .instance_by_designator("R2")
            .ok_or("R2")?
            .id;
        let instances = vec![r1, r2];
        let mut palette = PlacePalette::default();
        palette.open_assign("kind:part res=10k".into(), instances.clone());
        assert!(palette.choosing());
        assert_eq!(palette.query(), "kind:part res=10k");
        palette.results = Some(Results {
            revision: engine.revision(),
            context: (0, 0),
            query: palette.query.clone(),
            generic: Vec::new(),
            builtins: Vec::new(),
            order: (0..report.results.len()).map(Slot::Hit).collect(),
            ignored: Vec::new(),
            did_you_mean: None,
            assign_upgrades: Vec::new(),
            assign_mismatches: Vec::new(),
            report: Ok(report),
            templates: Found::default(),
        });
        // The canvas sheet is not drawn in assign mode.
        let mut sheet = None;
        let output = crate::test_frame::run(&ctx, Default::default(), |ui| {
            let area = ui.max_rect();
            sheet = palette.show(ui, area, &engine, &|_| true);
        });
        assert_eq!(sheet, None);
        assert!(texts(&output).is_empty(), "{:?}", texts(&output));
        let (shown, action) = run_dialog(&ctx, &mut palette, &engine, vec![]);
        assert_eq!(action, None);
        let texts: Vec<&str> = shown.iter().map(|(t, _)| t.as_str()).collect();
        for expected in [
            "Choose part",
            "Assign to",
            "R1, R2",
            CHOOSE_HINT,
            "FITTING PARTS",
            "EX-R0603-10K0-F",
            "Maker",
            "ExampleCo",
            "New Part for these values…",
            "Cancel",
            "Choose",
        ] {
            assert!(texts.contains(&expected), "{expected} in {texts:?}");
        }
        assert_eq!(palette.highlighted_part(), Some(part));
        // The component row is not a Part: Choose does nothing.
        run_dialog(&ctx, &mut palette, &engine, vec![key(egui::Key::ArrowDown)]);
        assert_eq!(palette.highlighted_part(), None);
        assert_eq!(click_dialog(&ctx, &mut palette, &engine, "Choose")?, None);
        assert!(palette.is_open());
        run_dialog(&ctx, &mut palette, &engine, vec![key(egui::Key::ArrowUp)]);
        let action = click_dialog(&ctx, &mut palette, &engine, "Choose")?;
        assert_eq!(
            action,
            Some(ChooseAction::Assign {
                instances: instances.clone(),
                part
            })
        );
        assert!(palette.is_open(), "open until the engine answers");
        // The app refuses it: the refusal returns to the dialog's row.
        let id = egui::Id::unique(CHOOSE_DIALOG);
        crate::refusal::hand_back(
            &ctx,
            crate::refusal::Refused {
                origin: Origin::Dialog(id),
                error: sparksmith_core::Error::Invalid("The Part does not fit R2".into()),
            },
            false,
        );
        run_dialog(&ctx, &mut palette, &engine, vec![]);
        let (shown, _) = run_dialog(&ctx, &mut palette, &engine, vec![]);
        assert!(palette.is_open());
        assert!(
            shown.iter().any(|(t, _)| t == "The Part does not fit R2"),
            "{shown:?}"
        );
        // Cancel closes without a choice.
        assert_eq!(
            click_dialog(&ctx, &mut palette, &engine, "Cancel")?,
            Some(ChooseAction::Cancel)
        );
        assert!(!palette.is_open());
        // Opening for placement returns to Place mode with an empty query.
        palette.open();
        assert_eq!(palette.mode(), &Mode::Place);
        assert!(!palette.choosing());
        assert_eq!(palette.query(), "");
        Ok(())
    }

    /// Through the real engine: the fitting Part found by R1's own query
    /// is assigned in one undo step, the dialog closes and an Undo toast
    /// says what changed. New Part for these values… asks for a draft of
    /// the instance's component at its values.
    #[test]
    fn choose_assigns_through_the_engine_and_closes_with_a_toast()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut engine = Engine::demo()?;
        let part = crate::resolve_parts::demo_part(&mut engine, "EX-R0603-10K0-F")?;
        let r1 = engine
            .project()
            .instances
            .first()
            .ok_or("an instance")?
            .clone();
        let mut palette = PlacePalette::default();
        palette.open_assign(crate::resolve_parts::query_for(&engine, r1.id), vec![r1.id]);
        run_dialog(&ctx, &mut palette, &engine, vec![]);
        assert_eq!(palette.highlighted_part(), Some(part));
        let Some(ChooseAction::Assign {
            instances,
            part: chosen,
        }) = click_dialog(&ctx, &mut palette, &engine, "Choose")?
        else {
            return Err("Choose returned no assignment".into());
        };
        assert_eq!(chosen, part);
        engine.apply(
            engine.revision(),
            crate::resolve_parts::assign(instances, Some(chosen)),
        )?;
        assert_eq!(
            engine.project().instance(r1.id).and_then(|i| i.part),
            Some(part)
        );
        let _ = crate::kit::toast::take_posted(&ctx);
        run_dialog(&ctx, &mut palette, &engine, vec![]);
        assert!(!palette.is_open());
        let posted = crate::kit::toast::take_posted(&ctx);
        let toast = posted.first().ok_or("no toast")?;
        assert_eq!(toast.level, Level::Ok);
        assert_eq!(toast.actions, vec![ToastAction::Undo]);
        assert!(
            toast.text.starts_with("Assigned EX-R0603-10K0-F to "),
            "{toast:?}"
        );
        assert!(toast.text.chars().count() <= MAX_TITLE);
        engine.undo()?;
        assert_eq!(engine.project().instance(r1.id).and_then(|i| i.part), None);
        // New Part for these values…
        palette.open_assign(crate::resolve_parts::query_for(&engine, r1.id), vec![r1.id]);
        let Some(ChooseAction::NewPart((component, values))) =
            click_dialog(&ctx, &mut palette, &engine, "New Part for these values…")?
        else {
            return Err("no New Part request".into());
        };
        assert_eq!(component, r1.component.id);
        assert!(!values.is_empty());
        assert!(!palette.is_open());
        Ok(())
    }

    /// A group's query names its exact component revision, and assign mode
    /// still lists that lineage's Part for another revision, so the flagged
    /// row and its reviewed update stay reachable from Choose…. Place mode
    /// searches the text as typed.
    #[test]
    fn assign_mode_searches_a_groups_implements_as_its_lineage()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::demo()?;
        let part = crate::resolve_parts::demo_part(&mut engine, "EX-R0603-10K0-F")?;
        let body = engine.project().library.part(part).ok_or("the Part")?;
        let lineage = body.definition.component.id.0;
        let exact = format!("kind:part implements:{lineage}/99 \"two words\"");
        let mut palette = PlacePalette::default();
        palette.open_assign(exact.clone(), vec![]);
        assert_eq!(palette.query(), exact, "the group's text stays as written");
        assert_eq!(
            palette.search_text(),
            format!("kind:part implements:{lineage} \"two words\"")
        );
        let search = |query: String| match engine.query(Query::Search {
            query,
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        }) {
            Ok(QueryResult::Search(report)) => Ok(report.results.len()),
            other => Err(format!("{other:?}")),
        };
        let text = format!("kind:part implements:{lineage}/99");
        assert_eq!(search(text.clone())?, 0, "no Part pins that revision");
        palette.open_assign(text.clone(), vec![]);
        assert_eq!(search(palette.search_text())?, 1, "listed, then flagged");
        palette.open();
        palette.query = text.clone();
        assert_eq!(palette.search_text(), text, "Place mode is literal");
        Ok(())
    }

    /// A Part for a newer revision of the instances' component is flagged
    /// on its row; the primary becomes Review update… and asks for the
    /// reviewed update-and-assign, never a refused plain assignment. In
    /// Place mode, Enter on a Part row explains that Parts are assigned,
    /// not placed.
    #[test]
    fn a_part_for_a_newer_revision_reviews_an_update_and_parts_are_not_placed()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut engine = Engine::demo()?;
        let part = crate::resolve_parts::demo_part(&mut engine, "EX-R0603-10K0-F")?;
        let QueryResult::Search(mut report) = engine.query(Query::Search {
            query: "kind:part".into(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("not a search".into());
        };
        let hit = report.results.first_mut().ok_or("no Part")?;
        assert_eq!(part_of(&hit.entry), Some(part));
        let current = hit.entry.implements.ok_or("a Part implements")?;
        let newer = ComponentRef::new(
            current.id,
            sparksmith_core::Revision(current.revision.0 + 1),
        );
        hit.entry.implements = Some(newer);
        assert!(
            detail(&hit.entry, &RowContext::default()).starts_with("ExampleCo"),
            "the maker leads"
        );
        assert_eq!(
            choose_secondary(&hit.entry, &[current]),
            format!("needs {}", newer.revision)
        );
        let set = |palette: &mut PlacePalette, report: &SearchReport| {
            palette.results = Some(Results {
                revision: engine.revision(),
                context: (0, 0),
                query: palette.query.clone(),
                generic: Vec::new(),
                builtins: Vec::new(),
                order: (0..report.results.len()).map(Slot::Hit).collect(),
                ignored: Vec::new(),
                did_you_mean: None,
                assign_upgrades: Vec::new(),
                assign_mismatches: Vec::new(),
                report: Ok(report.clone()),
                templates: Found::default(),
            });
        };
        let instance = engine.project().instances.first().ok_or("an instance")?.id;
        let mut palette = PlacePalette::default();
        palette.open_assign("kind:part".into(), vec![instance]);
        set(&mut palette, &report);
        // The dialog's refresh rebuilds the targets from the project.
        run_dialog(&ctx, &mut palette, &engine, vec![]);
        palette.targets = vec![current];
        set(&mut palette, &report);
        let action = click_dialog(&ctx, &mut palette, &engine, "Review update…")?;
        assert_eq!(
            action,
            Some(ChooseAction::UpdateAndAssign {
                instances: vec![instance],
                part,
                target: newer
            })
        );
        assert!(!palette.is_open(), "the review takes over");
        // Place mode: a Part row is not placed.
        palette.open();
        set(&mut palette, &report);
        let run = |palette: &mut PlacePalette, events: Vec<egui::Event>| {
            let mut action = None;
            crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let area = ui.max_rect();
                    action = palette.show(ui, area, &engine, &|_| true);
                },
            );
            action
        };
        assert_eq!(run(&mut palette, vec![key(egui::Key::Enter)]), None);
        assert!(palette.is_open());
        assert_eq!(palette.notice.as_deref(), Some(PART_NOT_PLACED));
        Ok(())
    }

    /// Every drawn text of one frame.
    fn texts(output: &egui::FullOutput) -> Vec<String> {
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

    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// A folder catalog of `count` resistors made from the synthetic
    /// project's entries, renamed so they are told apart from the
    /// project's own, with catalog-local lineages.
    fn folder_catalog(
        library: sparksmith_core::ids::LibraryId,
        name: &str,
        count: usize,
    ) -> Result<catalog::SourceCatalog, Box<dyn std::error::Error>> {
        let engine = Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: catalog::synthetic::project(count, &sparksmith_core::NewBoard::fixture())?,
            drafts: Default::default(),
        })?;
        let QueryResult::Search(report) = engine.query(Query::Search {
            query: String::new(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("not a search".into());
        };
        let entries = report
            .results
            .into_iter()
            .take(count)
            .enumerate()
            .map(|(i, hit)| {
                let mut entry = hit.entry;
                entry.name = format!("FOLDER-{i}");
                entry.source = Source::Library(library);
                entry.lineage = DefinitionId(i as u64 + 1);
                entry.source_lineage = Some(sparksmith_core::ids::SourceLineageId(i as u128 + 100));
                entry.used = 0;
                entry
            })
            .collect();
        Ok(catalog::SourceCatalog {
            library,
            name: name.into(),
            entries,
            ..Default::default()
        })
    }

    /// GUI run 1, F19: the footers name this platform's command key.
    #[test]
    fn the_footers_name_this_platforms_command_key() {
        let key = if cfg!(target_os = "macos") {
            "Cmd+D"
        } else {
            "Ctrl+D"
        };
        assert!(KEYS.contains(key) && KEYS_FOLDER.contains(key));
    }

    /// The project's parts, then the generic parts it could make, then the
    /// template rows, and library folders last, whatever the search ranked.
    #[test]
    fn the_list_keeps_its_order() -> Result<(), Box<dyn std::error::Error>> {
        let mut engine = Engine::profiled()?;
        engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
        let shelf = generators::test_shelf();
        let found = generators::find_generic(&engine, &shelf, "resistor 0603");
        let mut request =
            generators::MakeRequest::of_candidate(found.first().ok_or("a generic part")?);
        // Another land gap makes it a part of its own, not the generic one.
        request.params.insert(
            "land_gap_min".into(),
            sparksmith_core::library::generated::ParamValue::Int(250_000),
        );
        request.name = Some("Resistor 0603 house".into());
        let own = generators::command(
            &engine,
            &request,
            generators::Into::Part(sparksmith_core::library::generated::GeneratorScope::Component),
        )?;
        engine.apply_hosted(
            engine.revision(),
            own,
            sparksmith_core::Evaluators::default(),
        )?;
        let library = sparksmith_core::ids::LibraryId(0xabc);
        let mut folder = folder_catalog(library, "Team parts", 1)?;
        for entry in &mut folder.entries {
            entry.name = "Resistor 0603 team".into();
        }
        let mut palette = PlacePalette::default();
        palette.set_shelf(&shelf);
        palette.set_context(1, || CatalogContext {
            sources: vec![std::sync::Arc::new(folder)],
            ..Default::default()
        });
        palette.open();
        palette.query = "resistor 0603".into();
        palette.refresh(&engine);
        let results = palette.results.as_ref().ok_or("results")?;
        let mut kinds: Vec<&str> = results
            .order
            .iter()
            .map(|slot| match slot {
                Slot::Hit(i) => {
                    match results.report.as_ref().ok().and_then(|r| r.results.get(*i)) {
                        Some(hit) if hit.entry.source == Source::Project => "project",
                        _ => "folder",
                    }
                }
                Slot::Upgrade(_) => "upgrade",
                Slot::Generic(_) => "generic",
                Slot::Template(_) => "template",
                Slot::Builtin(_) => "builtin",
                Slot::Online(_) => "online",
            })
            .collect();
        kinds.dedup();
        assert_eq!(kinds, ["project", "generic", "template", "folder"]);
        Ok(())
    }

    /// A word nothing knows does not empty the list: "ldo sot-23-5" lists
    /// what "sot-23-5" does and names the word it left out; a text every
    /// word of which finds something is searched as it is.
    #[test]
    fn an_unknown_word_is_ignored_and_named() -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::profiled()?;
        let mut palette = PlacePalette::default();
        palette.set_shelf(&generators::test_shelf());
        palette.open();
        let mut shown = |query: &str| -> Result<_, Box<dyn std::error::Error>> {
            palette.query = query.into();
            palette.refresh(&engine);
            let results = palette.results.as_ref().ok_or("results")?;
            let names: Vec<String> = results
                .templates
                .hits
                .iter()
                .map(|h| h.name.clone())
                .collect();
            Ok((names, results.ignored.clone()))
        };
        let (alone, ignored) = shown("sot-23-5")?;
        assert!(alone.iter().any(|n| n == "SOT-23-5"), "{alone:?}");
        assert!(ignored.is_empty());
        // "ldo" is no unknown word: the AP2112K preset is an LDO regulator.
        assert_eq!(
            shown("gizmo sot-23-5")?,
            (alone.clone(), vec!["gizmo".to_owned()])
        );
        assert_eq!(shown("sot-23-5 gizmo")?, (alone, vec!["gizmo".to_owned()]));
        let (_, ignored) = shown("gizmo zzqx")?;
        assert!(ignored.is_empty());
        Ok(())
    }

    /// Folder rows follow the project's under a `LIBRARY · <name>` caption;
    /// Enter on one asks the app for `library.place_from` (never a project
    /// `component.place`), remembers it as recent and closes; Cmd+D marks
    /// a favourite; another project revision reopens the sheet on the
    /// Keep both / Update project copy / Cancel choice, and Esc cancels
    /// only the choice.
    #[test]
    fn folder_rows_place_from_the_library_and_offer_the_other_revision_choice()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let engine = Engine::demo()?;
        let library = sparksmith_core::ids::LibraryId(0xabc);
        let folder = folder_catalog(library, "Team parts", 2)?;
        let mut palette = PlacePalette::default();
        palette.set_context(1, || CatalogContext {
            sources: vec![std::sync::Arc::new(folder)],
            ..Default::default()
        });
        palette.open();
        palette.query = "FOLDER".into();
        let run = |palette: &mut PlacePalette, events: Vec<egui::Event>| {
            let mut action = None;
            let output = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let area = ui.max_rect();
                    action = palette.show(ui, area, &engine, &|_| true);
                },
            );
            (action, texts(&output))
        };
        // A new sheet's first frame only measures its size.
        run(&mut palette, vec![]);
        let (_, shown) = run(&mut palette, vec![]);
        assert!(
            shown.iter().any(|t| t == "LIBRARY · TEAM PARTS  2"),
            "{shown:?}"
        );
        assert!(shown.iter().any(|t| t == "FOLDER-0"), "{shown:?}");
        let pick = palette.highlighted_folder().ok_or("a folder row")?;
        assert_eq!(pick.library, library);
        assert_eq!(palette.highlighted(), None, "not a project component");

        // Cmd+D: a favourite, shown on the row and left for the app.
        let (_, shown) = run(
            &mut palette,
            vec![key_event(egui::Key::D, egui::Modifiers::COMMAND)],
        );
        let key = EntryKey::Library {
            library,
            lineage: pick.lineage,
        };
        assert_eq!(palette.take_events(), [PaletteEvent::ToggleFavourite(key)]);
        run(&mut palette, vec![]);
        // The row draws a star for it; the detail line stays the entry's own.
        assert!(palette.context.favourites.contains(&key));
        assert!(
            !shown.iter().any(|t| t.starts_with("favourite · ")),
            "{shown:?}"
        );
        assert_eq!(
            palette.highlighted_folder().as_ref(),
            Some(&pick),
            "the favourite keeps its highlight"
        );

        // Enter: library.place_from, recorded as recent; the sheet closes.
        let (action, _) = run(
            &mut palette,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(action, Some(PaletteAction::Close));
        assert!(!palette.is_open());
        assert_eq!(
            palette.take_events(),
            [
                PaletteEvent::PlaceFrom {
                    pick: pick.clone(),
                    other_revision: OtherRevision::Refuse
                },
                PaletteEvent::Used(key)
            ]
        );

        // The app reports another project revision: the choice is inline.
        palette.offer_choice(
            pick.clone(),
            "library.other_revision: r1 is in the project".into(),
        );
        run(&mut palette, vec![]);
        let (_, shown) = run(&mut palette, vec![]);
        assert!(palette.is_open());
        for label in ["Update project copy…", "Keep both", "Cancel"] {
            assert!(shown.iter().any(|t| t == label), "{label}: {shown:?}");
        }
        // Esc cancels only the choice and keeps the sheet.
        let (action, shown) = run(
            &mut palette,
            vec![key_event(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert_eq!(action, None);
        assert!(palette.is_open());
        assert!(!shown.iter().any(|t| t == "Keep both"), "{shown:?}");
        assert!(palette.take_events().is_empty());
        // Enter takes the default, Update project copy…, never Keep both.
        palette.offer_choice(pick.clone(), "r1 is in the project".into());
        run(&mut palette, vec![]);
        let (action, _) = run(
            &mut palette,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(action, Some(PaletteAction::Close));
        assert_eq!(
            palette.take_events(),
            [PaletteEvent::UpdateProjectCopy(pick.clone())]
        );
        Ok(())
    }

    /// A project entry copied from a folder that moved on shows the newer
    /// revision; one whose copied record changed on disk says so.
    #[test]
    fn update_available_marks_lead_the_detail_line() -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_core::catalog::UpdateAvailable;
        use sparksmith_core::library::Origin;
        let engine = Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: catalog::synthetic::project(3, &sparksmith_core::NewBoard::fixture())?,
            drafts: Default::default(),
        })?;
        let QueryResult::Search(report) = engine.query(Query::Search {
            query: "EX-R".into(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("not a search".into());
        };
        let mut entry = report.results[0].entry.clone();
        let local = entry.component().ok_or("a component")?.erased();
        let mut update = UpdateAvailable {
            local,
            origin: Origin {
                library: sparksmith_core::ids::LibraryId(1),
                lineage: sparksmith_core::ids::SourceLineageId(2),
                revision: sparksmith_core::Revision(1),
                content_hash: sparksmith_core::ids::ContentHash([0; 32]),
            },
            source: "Team parts".into(),
            latest: sparksmith_core::Revision(2),
            modified: Vec::new(),
            advisory: None,
        };
        entry.update = Some(update.clone());
        assert_eq!(update_chip(&entry), Some(("Update r2".into(), false)));
        assert_eq!(
            update_tip(&entry).as_deref(),
            Some("Team parts has r2; this project has r1.")
        );
        // The chip names the revision whose record changed.
        update.modified = vec![sparksmith_core::Revision(1)];
        entry.update = Some(update);
        assert_eq!(update_chip(&entry), Some(("r1 changed".into(), true)));
        entry.update = None;
        assert_eq!(update_chip(&entry), None);
        Ok(())
    }

    /// Assign mode lists project Parts only: a folder entry's ids are
    /// catalog-local and can never name the instances' component.
    #[test]
    fn assign_mode_lists_a_folder_part_only_when_it_fits() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut engine = Engine::demo()?;
        let part = crate::resolve_parts::demo_part(&mut engine, "EX-R0603-10K0-F")?;
        let library = sparksmith_core::ids::LibraryId(7);
        let QueryResult::Search(report) = engine.query(Query::Search {
            query: "kind:part".into(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("not a search".into());
        };
        let mut folder_part = report.results.first().ok_or("a Part")?.entry.clone();
        folder_part.source = Source::Library(library);
        folder_part.source_lineage = Some(sparksmith_core::ids::SourceLineageId(9));
        folder_part.name = "FOLDER-PART".into();
        let instance = engine
            .project()
            .instances
            .iter()
            .find(|i| Some(i.component) == folder_part.implements)
            .map(|i| i.id)
            .ok_or("an instance of the Part's component")?;
        // A folder Part pinning the generic part the instance places.
        let component = engine
            .project()
            .instance(instance)
            .map(|i| i.component)
            .ok_or("the instance")?;
        let mut fitting = folder_part.clone();
        fitting.source_lineage = Some(sparksmith_core::ids::SourceLineageId(10));
        fitting.name = "FOLDER-FIT".into();
        fitting.fits = vec![component];
        let mut palette = PlacePalette::default();
        palette.set_context(1, || CatalogContext {
            sources: vec![std::sync::Arc::new(catalog::SourceCatalog {
                library,
                name: "Team".into(),
                entries: vec![folder_part.clone(), fitting.clone()],
                ..Default::default()
            })],
            ..Default::default()
        });
        palette.open_assign("kind:part".into(), vec![instance]);
        palette.refresh(&engine);
        let names: Vec<String> = palette
            .hits()
            .iter()
            .map(|h| h.entry.name.clone())
            .collect();
        assert!(!names.iter().any(|n| n == "FOLDER-PART"), "{names:?}");
        assert!(names.iter().any(|n| n == "FOLDER-FIT"), "{names:?}");
        let project = names
            .iter()
            .position(|n| *n != "FOLDER-FIT")
            .ok_or("the project Part")?;
        palette.highlighted = project;
        assert_eq!(palette.highlighted_part(), Some(part));
        // Choosing the folder Part asks the app to import and assign it.
        palette.highlighted = names
            .iter()
            .position(|n| *n == "FOLDER-FIT")
            .ok_or("the folder Part")?;
        assert_eq!(palette.highlighted_part(), None);
        assert_eq!(palette.choose_part(), Some(PaletteAction::Close));
        let pick = FolderPick::of(&fitting).ok_or("a pick")?;
        assert!(
            palette.take_events().contains(&PaletteEvent::AssignFrom {
                pick,
                instances: vec![instance]
            }),
            "the folder Part is imported and assigned"
        );
        Ok(())
    }

    #[test]
    fn rows_list_key_values_revision_and_all_four_badges() -> Result<(), Box<dyn std::error::Error>>
    {
        let engine = Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: catalog::synthetic::project(3, &sparksmith_core::NewBoard::fixture())?,
            drafts: Default::default(),
        })?;
        let QueryResult::Search(report) = engine.query(Query::Search {
            query: "EX-R".into(),
            limit: None,
            include_drafts: false,
            filters: Vec::new(),
            natural_language: false,
        })?
        else {
            return Err("not a search".into());
        };
        let entry = &report.results[0].entry;
        assert_eq!(
            detail(entry, &RowContext::default()),
            "10 kΩ · ±1% · 0603 · project r1"
        );
        let shown: Vec<(&str, bool)> = badges(entry).iter().map(|b| (b.label, b.present)).collect();
        assert_eq!(
            shown,
            [("sym", true), ("fp", true), ("3D", true), ("MPN", false)]
        );
        Ok(())
    }

    /// E2E run 6, finding 9: the shipped library's part files are found.
    /// "heatsink" lists the finned heatsink under its own caption, not "No
    /// component or template matches"; Enter asks the app to place it on
    /// the board and closes. "esp32" lists the module body, which stays
    /// and says where a package body is used.
    #[test]
    fn shipped_part_files_are_found_and_placed_on_the_board()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let engine = Engine::profiled()?;
        let mut palette = PlacePalette::default();
        let run = |palette: &mut PlacePalette, events: Vec<egui::Event>| {
            let mut action = None;
            let output = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let area = ui.max_rect();
                    action = palette.show(ui, area, &engine, &|_| true);
                },
            );
            (action, texts(&output))
        };
        let enter = || vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)];
        palette.open();
        palette.query = "heatsink".into();
        run(&mut palette, vec![]);
        let (_, shown) = run(&mut palette, vec![]);
        assert!(shown.iter().any(|t| t == "Finned heatsink"), "{shown:?}");
        assert!(
            shown.iter().any(|t| t.starts_with("SHIPPED PARTS")),
            "{shown:?}"
        );
        assert!(!shown.iter().any(|t| t == NO_MATCH), "{shown:?}");
        let (action, _) = run(&mut palette, enter());
        assert_eq!(action, Some(PaletteAction::Close));
        assert!(!palette.is_open());
        assert_eq!(
            palette.take_events(),
            [PaletteEvent::PlacePartFile("finned-heatsink".into())]
        );

        palette.open();
        palette.query = "esp32".into();
        run(&mut palette, vec![]);
        let (_, shown) = run(&mut palette, vec![]);
        assert!(
            shown.iter().any(|t| t == "ESP32-S31-WROOM-3 module body"),
            "{shown:?}"
        );
        let (action, _) = run(&mut palette, enter());
        assert_eq!(action, None);
        assert!(palette.is_open(), "a package body is not placed");
        assert!(palette.take_events().is_empty());
        let (_, shown) = run(&mut palette, vec![]);
        assert!(
            shown.iter().any(|t| t.contains("package's 3D body")),
            "{shown:?}"
        );

        // The shipped USB-C receptacle is a whole component: Enter places
        // it as a folder entry is placed (its records come with the
        // shipped library).
        palette.open();
        palette.query = "usb-c".into();
        run(&mut palette, vec![]);
        let (_, shown) = run(&mut palette, vec![]);
        assert!(
            shown.iter().any(|t| t.starts_with("USB-C receptacle")),
            "{shown:?}"
        );
        assert!(
            shown.iter().any(|t| t.contains("component with symbol")),
            "{shown:?}"
        );
        let (action, _) = run(&mut palette, enter());
        assert_eq!(action, Some(PaletteAction::Close));
        let bundle = part_files::builtin_parts()?
            .require("gct-usb4105")?
            .component
            .clone()
            .ok_or("a component part")?;
        let events = palette.take_events();
        let [
            PaletteEvent::PlaceFrom {
                pick,
                other_revision: OtherRevision::Refuse,
            },
        ] = events.as_slice()
        else {
            return Err(format!("{events:?}").into());
        };
        assert_eq!(
            (pick.library, pick.lineage, pick.revision),
            (bundle.library, bundle.root.lineage, bundle.root.revision)
        );
        Ok(())
    }

    /// An online search reply of `count` registry rows for `text`.
    fn online_reply(
        library: sparksmith_core::ids::LibraryId,
        generation: u64,
        text: &str,
        count: usize,
    ) -> Result<crate::online_library::OnlineSearch, Box<dyn std::error::Error>> {
        let catalog = folder_catalog(library, "Registry", count)?;
        let results = catalog
            .entries
            .into_iter()
            .enumerate()
            .map(|(i, mut entry)| {
                entry.name = format!("ONLINE-{i}");
                entry.source = Source::Online(library);
                entry.source_lineage = Some(sparksmith_core::ids::SourceLineageId(i as u128 + 900));
                sparksmith_automation::session::online::OnlineHit {
                    hit: Hit {
                        entry,
                        tier: catalog::MatchTier::Prefix,
                        favourite: false,
                        matched: Vec::new(),
                    },
                    id: format!("sparksmith/online-{i}"),
                    review: if i == 0 {
                        "reviewed".into()
                    } else {
                        "unreviewed".into()
                    },
                    published_version: None,
                }
            })
            .collect::<Vec<_>>();
        Ok(crate::online_library::OnlineSearch {
            generation,
            text: text.into(),
            result: Ok(sparksmith_automation::session::online::OnlineReport {
                source: "localhost:8787".into(),
                total: results.len(),
                results,
                ..Default::default()
            }),
        })
    }

    /// Online rows arrive after the local ones, at both window sizes: the
    /// sheet says it is searching, keeps only the newest reply, badges
    /// each row with its source and review, and places one like a folder
    /// row (the app fetches, checks and imports its bundle).
    #[test]
    fn online_rows_merge_after_local_ones_and_stale_replies_are_dropped()
    -> Result<(), Box<dyn std::error::Error>> {
        for size in [egui::vec2(1024.0, 640.0), egui::vec2(1920.0, 1080.0)] {
            let ctx = egui::Context::default();
            sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
            let engine = Engine::demo()?;
            let folder_library = sparksmith_core::ids::LibraryId(0xabc);
            let online_library = sparksmith_core::ids::LibraryId(0x0e1);
            let folder = folder_catalog(folder_library, "Team parts", 2)?;
            let mut palette = PlacePalette::default();
            palette.set_context(1, || CatalogContext {
                sources: vec![std::sync::Arc::new(folder)],
                ..Default::default()
            });
            palette.set_online(Some("localhost:8787".into()));
            palette.open();
            let run = |palette: &mut PlacePalette, events: Vec<egui::Event>| {
                let mut action = None;
                let output = crate::test_frame::run(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let area = ui.max_rect();
                        action = palette.show(ui, area, &engine, &|_| true);
                    },
                );
                (action, texts(&output))
            };
            run(&mut palette, vec![]);
            // An empty text asks the registry nothing.
            assert_eq!(palette.take_online_request(), None);
            palette.query = "FOLDER".into();
            let (first, text) = palette.take_online_request().ok_or("a request")?;
            assert_eq!(text, "FOLDER");
            assert_eq!(palette.take_online_request(), None, "asked once per text");
            let (_, shown) = run(&mut palette, vec![]);
            assert!(
                shown.iter().any(|t| t == "Searching localhost:8787…"),
                "{shown:?}"
            );
            // The text changes before the first reply lands: that reply is
            // dropped, the newest kept.
            palette.query = "FOLDER-".into();
            let (second, _) = palette.take_online_request().ok_or("a second request")?;
            assert!(second > first);
            palette.set_online_reply(online_reply(online_library, first, "FOLDER", 3)?);
            let (_, shown) = run(&mut palette, vec![]);
            assert!(
                !shown.iter().any(|t| t.starts_with("ONLINE-")),
                "stale: {shown:?}"
            );
            palette.set_online_reply(online_reply(online_library, second, "FOLDER-", 3)?);
            let (_, shown) = run(&mut palette, vec![]);
            assert!(
                shown.iter().any(|t| t == "ONLINE · LOCALHOST:8787  3"),
                "{size:?}: {shown:?}"
            );
            assert!(shown.iter().any(|t| t == "online · reviewed"), "{shown:?}");
            assert!(
                shown.iter().any(|t| t == "online · not reviewed"),
                "{shown:?}"
            );
            // Local rows come first: the folder's, then the registry's.
            let order: Vec<&str> = palette
                .results
                .as_ref()
                .ok_or("results")?
                .order
                .iter()
                .map(|slot| match slot {
                    Slot::Online(_) => "online",
                    _ => "local",
                })
                .collect();
            assert_eq!(order, ["local", "local", "online", "online", "online"]);
            // Down to the first online row; Enter places it like a folder row.
            for _ in 0..2 {
                run(
                    &mut palette,
                    vec![key_event(egui::Key::ArrowDown, egui::Modifiers::NONE)],
                );
            }
            let pick = palette.highlighted_folder().ok_or("an online row")?;
            assert_eq!(pick.library, online_library);
            assert_eq!(pick.name, "ONLINE-0");
            let (action, _) = run(
                &mut palette,
                vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            );
            assert_eq!(action, Some(PaletteAction::Close));
            let events = palette.take_events();
            assert!(
                matches!(events.first(), Some(PaletteEvent::PlaceFrom { pick: p, .. }) if *p == pick),
                "{events:?}"
            );
            // Closed: replies still on the way are not shown next time.
            let late = online_reply(online_library, second, "FOLDER-", 3)?;
            palette.set_online_reply(late);
            assert!(palette.online.reply.is_none());
        }
        Ok(())
    }

    /// The highlighted part's preview pane sits beside the sheet at both
    /// window sizes: pending first (a frame never waits for the worker),
    /// then its turning body, from the cache at once the next time.
    #[test]
    fn the_preview_pane_turns_the_highlighted_part_beside_the_sheet()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::part_preview::PreviewState;
        for size in [egui::vec2(1024.0, 640.0), egui::vec2(1920.0, 1080.0)] {
            let ctx = egui::Context::default();
            sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
            let engine = Engine::demo()?;
            let mut palette = PlacePalette::default();
            palette.open();
            let run = |palette: &mut PlacePalette| {
                let started = std::time::Instant::now();
                let output = crate::test_frame::run(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                        ..Default::default()
                    },
                    |ui| {
                        let area = ui.max_rect();
                        palette.show(ui, area, &engine, &|_| true);
                    },
                );
                (started.elapsed(), texts(&output))
            };
            run(&mut palette);
            // The first project component with a package.
            let at = palette
                .results
                .as_ref()
                .ok_or("results")?
                .order
                .iter()
                .position(|slot| {
                    matches!(slot, Slot::Hit(i) if palette.hits().get(*i).is_some_and(|h| {
                        h.entry.source == Source::Project && h.entry.badges.footprint
                    }))
                })
                .ok_or("a project component")?;
            palette.highlighted = at;
            let name = palette.highlighted_hit().ok_or("hit")?.entry.name.clone();
            let (spent, shown) = run(&mut palette);
            let key = palette.preview_key(&engine).ok_or("a preview key")?;
            assert!(shown.contains(&name), "{shown:?}");
            assert!(
                shown.iter().any(|t| t == "In this project"),
                "the preview footer says where it comes from: {shown:?}"
            );
            assert!(
                spent.as_millis() < 250,
                "a frame took {spent:?} while the preview was read"
            );
            let started = std::time::Instant::now();
            let stats = loop {
                run(&mut palette);
                match palette.previews.state(&key) {
                    PreviewState::Ready(stats) => break stats,
                    PreviewState::Failed(why) => return Err(why.into()),
                    _ if started.elapsed().as_secs() > 30 => return Err("no preview".into()),
                    _ => std::thread::sleep(std::time::Duration::from_millis(10)),
                }
            };
            assert!(
                stats.bodies >= 1 || stats.label.contains("Envelope"),
                "{stats:?}"
            );
            println!(
                "{size:?}: preview {} in {:.1} ms ({} bodies)",
                stats.label, stats.first_frame_ms, stats.bodies
            );
            // Shown again: from the cache, no worker round trip.
            let (spent, _) = run(&mut palette);
            assert!(palette.previews.has_frame(&key));
            assert!(
                spent.as_millis() < 150,
                "cached preview frame took {spent:?}"
            );
        }
        Ok(())
    }

    /// Regression test for multi-package component placement & Resolve > Choose:
    /// - A multi-package component (SOIC-8 + PDIP-8) requires explicit package
    ///   selection in Place palette (never silently picking the first binding).
    /// - Both packages can be explicitly placed (U1 = SOIC-8, U2 = PDIP-8) with
    ///   distinct preview keys matching the chosen package/footprint.
    /// - Resolve > Choose lists ONLY exact-compatible Parts under "Fitting parts"
    ///   and separates incompatible packages with an explicit mismatch explanation.
    /// - Both order codes assign cleanly and survive full `.sparksmith` save + reopen.
    #[test]
    fn multi_package_component_explicit_placement_choose_filter_and_roundtrip()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_core::ids::{BindingRef, FootprintRef, PackageRef, PartRef};
        use sparksmith_core::instances::NewInstance;
        use sparksmith_core::library::{DefinitionMeta, PartDefinition, Published};
        use sparksmith_core::model::PhysicalChoice;
        use sparksmith_core::{InstanceCommand, Operation};

        let mut engine = Engine::demo()?;
        let base_comp = engine
            .project()
            .library
            .components
            .iter()
            .find(|c| {
                !c.definition.implementations.is_empty() && !c.definition.representations.is_empty()
            })
            .cloned()
            .ok_or("demo project needs a component with symbol and implementation")?;
        let base_binding_ref = base_comp.definition.implementations[0];
        let base_binding = engine
            .project()
            .library
            .binding(base_binding_ref)
            .cloned()
            .ok_or("base binding")?;
        let base_pkg = engine
            .project()
            .library
            .package(base_binding.definition.package)
            .cloned()
            .ok_or("base package")?;
        let base_sym = engine
            .project()
            .library
            .symbol(base_comp.definition.representations[0])
            .cloned()
            .ok_or("base symbol")?;
        let base_fp = engine
            .project()
            .library
            .footprint(base_binding.definition.footprints[0])
            .cloned()
            .ok_or("base footprint")?;

        // Build a cloned project containing a multi-package NE555 component with
        // two distinct bindings/packages (SOIC-8 and PDIP-8) and two Parts
        // (NE555DR for SOIC-8, NE555P for PDIP-8).
        let mut proj = engine.project().clone();
        let alloc = |p: &mut sparksmith_core::Project| {
            let id = p.next_definition_id;
            p.next_definition_id += 1;
            sparksmith_core::ids::DefinitionId(id)
        };

        let comp_id = alloc(&mut proj);
        let comp_ref = ComponentRef::new(comp_id, Revision::FIRST);

        let sym_id = alloc(&mut proj);
        let mut sym = base_sym;
        sym.id = sym_id;
        sym.revision = Revision::FIRST;
        sym.meta.name = "NE555 symbol".into();
        sym.definition.component = comp_id;
        proj.library.symbols.push(sym);

        let pkg_soic_id = alloc(&mut proj);
        let mut pkg_soic = base_pkg.clone();
        pkg_soic.id = pkg_soic_id;
        pkg_soic.revision = Revision::FIRST;
        pkg_soic.meta.name = "SOIC-8".into();
        proj.library.packages.push(pkg_soic);

        let pkg_pdip_id = alloc(&mut proj);
        let mut pkg_pdip = base_pkg;
        pkg_pdip.id = pkg_pdip_id;
        pkg_pdip.revision = Revision::FIRST;
        pkg_pdip.meta.name = "PDIP-8".into();
        proj.library.packages.push(pkg_pdip);

        let fp_soic_id = alloc(&mut proj);
        let mut fp_soic = base_fp.clone();
        fp_soic.id = fp_soic_id;
        fp_soic.revision = Revision::FIRST;
        fp_soic.meta.name = "SOIC-8_3.9x4.9mm".into();
        fp_soic.definition.package = PackageRef::new(pkg_soic_id, Revision::FIRST);
        proj.library.footprints.push(fp_soic);

        let fp_pdip_id = alloc(&mut proj);
        let mut fp_pdip = base_fp;
        fp_pdip.id = fp_pdip_id;
        fp_pdip.revision = Revision::FIRST;
        fp_pdip.meta.name = "DIP-8_W7.62mm".into();
        fp_pdip.definition.package = PackageRef::new(pkg_pdip_id, Revision::FIRST);
        proj.library.footprints.push(fp_pdip);

        let bind_soic_id = alloc(&mut proj);
        let mut bind_soic = base_binding.clone();
        bind_soic.id = bind_soic_id;
        bind_soic.revision = Revision::FIRST;
        bind_soic.meta.name = "SOIC-8".into();
        bind_soic.definition.component = comp_id;
        bind_soic.definition.package = PackageRef::new(pkg_soic_id, Revision::FIRST);
        bind_soic.definition.footprints = vec![FootprintRef::new(fp_soic_id, Revision::FIRST)];
        proj.library.bindings.push(bind_soic);

        let bind_pdip_id = alloc(&mut proj);
        let mut bind_pdip = base_binding;
        bind_pdip.id = bind_pdip_id;
        bind_pdip.revision = Revision::FIRST;
        bind_pdip.meta.name = "PDIP-8".into();
        bind_pdip.definition.component = comp_id;
        bind_pdip.definition.package = PackageRef::new(pkg_pdip_id, Revision::FIRST);
        bind_pdip.definition.footprints = vec![FootprintRef::new(fp_pdip_id, Revision::FIRST)];
        proj.library.bindings.push(bind_pdip);

        let mut comp = base_comp;
        comp.id = comp_id;
        comp.revision = Revision::FIRST;
        comp.meta.name = "NE555 DualPkg".into();
        comp.definition.representations = vec![sparksmith_core::ids::SymbolRef::new(
            sym_id,
            Revision::FIRST,
        )];
        comp.definition.implementations = vec![
            BindingRef::new(bind_soic_id, Revision::FIRST),
            BindingRef::new(bind_pdip_id, Revision::FIRST),
        ];
        comp.definition.fields.clear();
        proj.library.components.push(comp);

        let part_soic_id = alloc(&mut proj);
        let part_soic_ref = PartRef::new(part_soic_id, Revision::FIRST);
        proj.library.parts.push(Published {
            id: part_soic_id,
            revision: Revision::FIRST,
            meta: DefinitionMeta {
                name: "NE555DR".into(),
                ..Default::default()
            },
            definition: PartDefinition {
                component: comp_ref,
                binding: BindingRef::new(bind_soic_id, Revision::FIRST),
                manufacturer: "TI".into(),
                mpn: "NE555DR".into(),
                specs: Vec::new(),
                references: Vec::new(),
                offers: Vec::new(),
                ..PartDefinition::default()
            },
        });

        let part_pdip_id = alloc(&mut proj);
        let part_pdip_ref = PartRef::new(part_pdip_id, Revision::FIRST);
        proj.library.parts.push(Published {
            id: part_pdip_id,
            revision: Revision::FIRST,
            meta: DefinitionMeta {
                name: "NE555P".into(),
                ..Default::default()
            },
            definition: PartDefinition {
                component: comp_ref,
                binding: BindingRef::new(bind_pdip_id, Revision::FIRST),
                manufacturer: "TI".into(),
                mpn: "NE555P".into(),
                specs: Vec::new(),
                references: Vec::new(),
                offers: Vec::new(),
                ..PartDefinition::default()
            },
        });

        engine = Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: proj,
            drafts: engine.drafts().clone(),
        })?;
        let choices = physical_choices(engine.project(), comp_ref);
        assert_eq!(choices.len(), 2, "expected SOIC-8 and PDIP-8 choices");
        let soic_choice = PhysicalChoice {
            binding: bind_soic_id,
            footprint: fp_soic_id,
        };
        let pdip_choice = PhysicalChoice {
            binding: bind_pdip_id,
            footprint: fp_pdip_id,
        };

        // 1. Place palette refuses silent first-choice placement when ambiguous,
        //    then honors explicit SOIC-8 and PDIP-8 selections with distinct preview keys.
        let ctx = egui::Context::default();
        let mut palette = PlacePalette::default();
        palette.open();
        palette.query = "NE555 DualPkg".into();
        palette.refresh(&engine);

        let enter_event = || {
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }]
        };
        let mut action_ambiguous = None;
        let _ = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                events: enter_event(),
                ..Default::default()
            },
            |ui| {
                action_ambiguous = palette.show(ui, ui.max_rect(), &engine, &|_| true);
            },
        );
        assert!(
            action_ambiguous.is_none(),
            "ambiguous multi-package component must NOT silently place first binding: {action_ambiguous:?}"
        );
        assert!(
            palette
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("package")),
            "expected package-choice notice, got {:?}",
            palette.notice
        );

        // Select SOIC-8 explicitly -> distinct preview key & places SOIC-8.
        palette.set_selected_physical(comp_ref, soic_choice);
        let key_soic = palette.preview_key(&engine);
        let mut action_soic = None;
        let _ = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                events: enter_event(),
                ..Default::default()
            },
            |ui| {
                action_soic = palette.show(ui, ui.max_rect(), &engine, &|_| true);
            },
        );
        assert_eq!(
            action_soic,
            Some(PaletteAction::Place {
                component: comp_ref,
                physical: Some(soic_choice),
                keep_open: false,
            })
        );

        // Select PDIP-8 explicitly -> distinct preview key & places PDIP-8.
        palette.open();
        palette.query = "NE555 DualPkg".into();
        palette.refresh(&engine);
        palette.set_selected_physical(comp_ref, pdip_choice);
        let key_pdip = palette.preview_key(&engine);
        assert_ne!(
            key_soic, key_pdip,
            "preview keys must differ between SOIC-8 and PDIP-8 selections"
        );
        let mut action_pdip = None;
        let _ = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                events: enter_event(),
                ..Default::default()
            },
            |ui| {
                action_pdip = palette.show(ui, ui.max_rect(), &engine, &|_| true);
            },
        );
        assert_eq!(
            action_pdip,
            Some(PaletteAction::Place {
                component: comp_ref,
                physical: Some(pdip_choice),
                keep_open: false,
            })
        );

        // Place U1 (SOIC-8) and U2 (PDIP-8) into the Engine.
        let before_ids: std::collections::BTreeSet<Id> =
            engine.project().instances.iter().map(|i| i.id).collect();
        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: comp_ref,
                designator: Some("U1".into()),
                properties: Vec::new(),
                representation: None,
                unit: None,
                position: None,
                physical: Some(soic_choice),
            })),
        )?;
        let u1_id = engine
            .project()
            .instances
            .iter()
            .find(|i| !before_ids.contains(&i.id))
            .ok_or("U1 placed")?
            .id;

        let rev = engine.revision();
        engine.apply(
            rev,
            Operation::Instance(InstanceCommand::Place(NewInstance {
                sheet: None,
                component: comp_ref,
                designator: Some("U2".into()),
                properties: Vec::new(),
                representation: None,
                unit: None,
                position: None,
                physical: Some(pdip_choice),
            })),
        )?;
        let u2_id = engine
            .project()
            .instances
            .iter()
            .find(|i| !before_ids.contains(&i.id) && i.id != u1_id)
            .ok_or("U2 placed")?
            .id;

        // 2. Resolve > Choose for U1 (SOIC-8): ONLY NE555DR in "Fitting parts";
        //    NE555P is in assign_mismatches with a real package/binding mismatch reason!
        palette.open_assign("kind:part".into(), vec![u1_id]);
        palette.refresh(&engine);
        let u1_fitting: Vec<String> = palette
            .hits()
            .iter()
            .map(|h| h.entry.name.clone())
            .collect();
        assert_eq!(u1_fitting, vec!["NE555DR".to_owned()]);
        let u1_mismatches = &palette.results.as_ref().ok_or("results")?.assign_mismatches;
        assert_eq!(u1_mismatches.len(), 1);
        assert_eq!(u1_mismatches[0].0.entry.name, "NE555P");
        assert!(
            u1_mismatches[0].1.contains("Package/binding mismatch"),
            "expected mismatch explanation, got {}",
            u1_mismatches[0].1
        );
        let (shown_u1, _) = run_dialog(&ctx, &mut palette, &engine, vec![]);
        let u1_texts: Vec<&str> = shown_u1.iter().map(|(t, _)| t.as_str()).collect();
        assert!(
            u1_texts
                .iter()
                .any(|t| t.contains("Package/binding mismatch")),
            "mismatch explanation must render in Choose dialog: {u1_texts:?}"
        );

        // 3. Resolve > Choose for U2 (PDIP-8): ONLY NE555P in "Fitting parts";
        //    NE555DR is in assign_mismatches!
        palette.open_assign("kind:part".into(), vec![u2_id]);
        palette.refresh(&engine);
        let u2_fitting: Vec<String> = palette
            .hits()
            .iter()
            .map(|h| h.entry.name.clone())
            .collect();
        assert_eq!(u2_fitting, vec!["NE555P".to_owned()]);
        let u2_mismatches = &palette.results.as_ref().ok_or("results")?.assign_mismatches;
        assert_eq!(u2_mismatches.len(), 1);
        assert_eq!(u2_mismatches[0].0.entry.name, "NE555DR");

        // 4. Verify refusal wording preserves real mismatch reason if wrong part is ever sent.
        let rev = engine.revision();
        let wrong_err = engine
            .apply(
                rev,
                crate::resolve_parts::assign(vec![u1_id], Some(part_pdip_ref)),
            )
            .err()
            .ok_or("core must reject mismatched binding")?;
        let shown_err = crate::refusal::shown_error(&wrong_err);
        assert_ne!(shown_err, "No Part was assigned");
        assert!(
            shown_err.contains("NE555P") && shown_err.contains("SOIC-8"),
            "refusal must surface the real mismatch reason: {shown_err}"
        );

        // 5. Assign both order codes cleanly and verify full `.sparksmith` save + reopen round-trip!
        let rev = engine.revision();
        engine.apply(
            rev,
            crate::resolve_parts::assign(vec![u1_id], Some(part_soic_ref)),
        )?;
        let rev = engine.revision();
        engine.apply(
            rev,
            crate::resolve_parts::assign(vec![u2_id], Some(part_pdip_ref)),
        )?;

        let tmp = tempfile::tempdir()?;
        let saved_path = tmp.path().join("dual-ne555.sparksmith");
        sparksmith_io::persistence::write_project(
            &saved_path,
            &EditorFile {
                version: FILE_VERSION,
                project: engine.project().clone(),
                drafts: engine.drafts().clone(),
            },
        )?;
        let reopened = sparksmith_io::persistence::read_project(&saved_path)?;
        let reopened_u1 = reopened
            .project
            .instances
            .iter()
            .find(|i| i.designator == "U1")
            .ok_or("reopened U1")?;
        let reopened_u2 = reopened
            .project
            .instances
            .iter()
            .find(|i| i.designator == "U2")
            .ok_or("reopened U2")?;
        assert_eq!(reopened_u1.physical, Some(soic_choice));
        assert_eq!(reopened_u1.part, Some(part_soic_ref));
        assert_eq!(reopened_u2.physical, Some(pdip_choice));
        assert_eq!(reopened_u2.part, Some(part_pdip_ref));
        Ok(())
    }

    /// Preview-Cache Scope Fix: two distinct project openings with overlapping
    /// local component IDs at revision 0 never share cached 3D previews, and
    /// `document_opened` evicts project-scoped preview entries while keeping
    /// content-addressed `PreviewKey::Record` entries.
    #[test]
    fn preview_cache_scopes_project_keys_by_opening_and_evicts_on_document_opened()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::part_preview::{PreviewKey, PreviewSource, PreviewState};
        use sparksmith_core::ids::ContentHash;

        let engine_a = Engine::demo()?;
        let engine_b = Engine::demo()?;
        assert_eq!(engine_a.revision(), engine_b.revision());
        assert_ne!(
            engine_a.opening(),
            engine_b.opening(),
            "two opened engines must have distinct opening tokens"
        );

        let mut palette = PlacePalette::default();
        // Seed a content-addressed library record entry that should survive document_opened.
        let record_key = PreviewKey::Record(ContentHash([0xAB; 32]));
        palette
            .previews
            .request(record_key, || Err("synthetic record".into()));
        assert_ne!(palette.previews.state(&record_key), PreviewState::Unknown);

        // Request preview for engine_a's first component.
        palette.open();
        palette.refresh(&engine_a);
        let key_a = palette
            .preview_key(&engine_a)
            .ok_or("expected project preview key for engine_a")?;
        let PreviewKey::Project {
            opening: open_a,
            component: comp_a,
            revision: rev_a,
            ..
        } = key_a
        else {
            return Err(format!("expected PreviewKey::Project, got {key_a:?}").into());
        };
        assert_eq!(open_a, engine_a.opening());
        assert_ne!(palette.previews.state(&key_a), PreviewState::Unknown);

        // Even before document_opened, engine_b's overlapping local component ID
        // at the same revision gets a distinct PreviewKey::Project (different opening).
        palette.refresh(&engine_b);
        let key_b = palette
            .preview_key(&engine_b)
            .ok_or("expected project preview key for engine_b")?;
        let PreviewKey::Project {
            opening: open_b,
            component: comp_b,
            revision: rev_b,
            ..
        } = key_b
        else {
            return Err(format!("expected PreviewKey::Project, got {key_b:?}").into());
        };
        assert_eq!(comp_a, comp_b, "both demo engines reuse local ComponentRef");
        assert_eq!(rev_a, rev_b, "both engines start at the same revision");
        assert_eq!(open_b, engine_b.opening());
        assert_ne!(
            key_a, key_b,
            "overlapping local IDs across openings must never share a cache key"
        );
        // Directly check PreviewSource doesn't collide across openings.
        let _ = PreviewSource::from_project_physical(engine_b.project(), comp_b, None);

        // document_opened evicts project-scoped preview entries but keeps Record entries.
        palette.document_opened();
        assert_eq!(
            palette.previews.state(&key_a),
            PreviewState::Unknown,
            "document_opened must evict project preview entries"
        );
        assert_eq!(
            palette.previews.state(&key_b),
            PreviewState::Unknown,
            "document_opened must evict project preview entries"
        );
        assert_ne!(
            palette.previews.state(&record_key),
            PreviewState::Unknown,
            "content-addressed Record previews must stay cached across documents"
        );
        Ok(())
    }

    /// DD1: Unified placement eligibility drives footer text, click, and Enter
    /// consistently in PCB → Place: `10k 0603` advertises `"Enter: Place in
    /// Schematic"` and returns `PlaceInSchematic(Generic(..))`, while `fiducial`
    /// stays `Direct` on PCB.
    #[test]
    fn dd1_pcb_place_footer_click_and_enter_agree_for_electrical_vs_mechanical()
    -> Result<(), Box<dyn std::error::Error>> {
        let _context = sparksmith_core::library::standards::Context::fixture().map(|c| c.enter());
        let mut engine = Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: sparksmith_core::Project::new(&sparksmith_core::NewBoard::fixture()),
            drafts: Default::default(),
        })?;
        engine.set_context(sparksmith_io::standards::shipped_context()?);
        let shelf = crate::generators::Shelf::load_sync();
        assert!(
            shelf.offers().is_some_and(|o| !o.is_empty()),
            "shipped generators must load"
        );

        let placeable =
            |c: ComponentRef| crate::pcb_editor::board_part(engine.project(), c, None).is_some();

        // 1. Electrical generic (`10k 0603`) in PCB mode -> PlaceInSchematic.
        let mut palette = PlacePalette::default();
        palette.set_shelf(&shelf);
        palette.open_for_board();
        palette.query = "10k 0603".into();
        palette.refresh(&engine);
        assert_eq!(
            palette.highlighted_eligibility(&engine, &placeable),
            PlacementEligibility::PlaceInSchematic
        );
        assert!(
            palette
                .footer_text(&engine, &placeable)
                .contains("Enter: Place in Schematic"),
            "footer must advertise Place in Schematic: {}",
            palette.footer_text(&engine, &placeable)
        );
        let enter_action = palette.activate_highlighted(&engine, &placeable, false, false);
        assert!(
            matches!(
                enter_action,
                Some(PaletteAction::PlaceInSchematic(ref inner))
                    if matches!(inner.as_ref(), PaletteAction::Generic(c) if !c.values.is_empty())
            ),
            "Enter must return PlaceInSchematic(Generic) preserving 10k values: {enter_action:?}"
        );

        // Same via click activation path.
        palette.open_for_board();
        palette.query = "10k 0603".into();
        palette.refresh(&engine);
        let click_action = palette.activate_highlighted(&engine, &placeable, false, true);
        assert!(
            matches!(
                click_action,
                Some(PaletteAction::PlaceInSchematic(ref inner))
                    if matches!(inner.as_ref(), PaletteAction::Generic(c) if !c.values.is_empty())
            ),
            "Click must return PlaceInSchematic(Generic) preserving 10k values: {click_action:?}"
        );

        // 2. Board-only mechanical (`fiducial`) in PCB mode -> Direct on PCB.
        palette.open_for_board();
        palette.query = "fiducial".into();
        palette.refresh(&engine);
        assert_eq!(
            palette.highlighted_eligibility(&engine, &placeable),
            PlacementEligibility::Direct
        );
        let fid_action = palette.activate_highlighted(&engine, &placeable, false, false);
        assert!(
            matches!(fid_action, Some(PaletteAction::FromTemplate { .. })),
            "fiducial must remain Direct (not PlaceInSchematic): {fid_action:?}"
        );
        Ok(())
    }

    #[test]
    fn capability_badges_render_only_when_present_and_cover_all_13_tips() {
        let mut entry = CatalogEntry {
            source: Source::Project,
            kind: DefinitionKind::Component,
            lineage: sparksmith_core::ids::DefinitionId(42),
            revision: Some(sparksmith_core::ids::Revision::FIRST),
            name: "Smart MCU".into(),
            description: String::new(),
            draft: false,
            fields: Vec::new(),
            packages: Vec::new(),
            badges: catalog::Badges {
                symbol: true,
                footprint: true,
                model: true,
                mpn: false,
                pinout: true,
                blueprint: true,
                pin_rules: true,
                mating_ports: false,
                spice: true,
                digital_sim: true,
                ibis: false,
                touchstone: false,
                thermal: true,
            },
            used: 0,
            manufacturer: None,
            mpn: None,
            implements: None,
            source_lineage: None,
            update: None,
            origin: None,
            shapes: Vec::new(),
            generated: None,
            takes: Vec::new(),
            recipe: None,
            fits: Vec::new(),
            reference_blocks: Vec::new(),
            advisory: None,
        };

        // Core row always stays 4 items (symbol, footprint, 3D, MPN).
        let core: Vec<(&str, bool, bool)> = badges(&entry)
            .iter()
            .map(|b| (b.label, b.present, b.accent))
            .collect();
        assert_eq!(
            core,
            [
                ("sym", true, false),
                ("fp", true, false),
                ("3D", true, false),
                ("MPN", false, false),
            ]
        );

        // Row badges include only active capabilities (as accent pills) + visible core badges.
        let visible: Vec<(&str, bool, bool)> = visible_row_badges(&entry)
            .iter()
            .map(|b| (b.label, b.present, b.accent))
            .collect();
        assert_eq!(
            visible,
            [
                ("Pinout", true, true),
                ("Blueprint", true, true),
                ("Pin rules", true, true),
                ("SPICE", true, true),
                ("Digital", true, true),
                ("Thermal", true, true),
                ("sym", true, false),
                ("fp", true, false),
                ("3D", true, false),
            ]
        );

        // `has_line` stays the compact core readiness summary; `capabilities_line`
        // lists active smart-part capabilities only.
        assert_eq!(has_line(&entry.badges), "sym · fp · 3D · no MPN");
        assert_eq!(
            capabilities_line(&entry.badges),
            "Pinout · Blueprint · Pin rules · SPICE · Digital · Thermal"
        );

        // A plain part with no capabilities shows only the compact core badges.
        entry.badges = catalog::Badges {
            symbol: true,
            footprint: true,
            model: false,
            mpn: false,
            ..catalog::Badges::default()
        };
        let plain: Vec<(&str, bool, bool)> = visible_row_badges(&entry)
            .iter()
            .map(|b| (b.label, b.present, b.accent))
            .collect();
        assert_eq!(
            plain,
            [
                ("sym", true, false),
                ("fp", true, false),
                ("3D", false, false),
            ]
        );
        assert_eq!(has_line(&entry.badges), "sym · fp · no 3D · no MPN");
        assert!(capabilities_line(&entry.badges).is_empty());

        // All 13 Badge variants have non-empty tips for both present and missing states.
        for badge in catalog::Badge::ALL {
            assert!(!badge_tip(badge, true).is_empty());
            assert!(!badge_tip(badge, false).is_empty());
        }
    }

    #[test]
    fn f7_versioned_part_target_requires_exact_identity_and_version()
    -> Result<(), Box<dyn std::error::Error>> {
        use sparksmith_automation::session::online::{OnlineHit, OnlineReport};
        use sparksmith_core::catalog::{CatalogEntry, Hit, MatchTier};
        use sparksmith_core::{DefinitionId, DefinitionKind, LibraryId, Revision, SourceLineageId};

        let make_online =
            |id: &str, name: &str, rev: u32, lineage: u128, published_version: Option<&str>| {
                OnlineHit {
                    id: id.to_owned(),
                    review: "reviewed".to_owned(),
                    published_version: published_version.map(ToOwned::to_owned),
                    hit: Hit {
                        tier: MatchTier::Exact,
                        favourite: false,
                        matched: Vec::new(),
                        entry: CatalogEntry {
                            source: Source::Online(LibraryId(9)),
                            kind: DefinitionKind::Component,
                            lineage: DefinitionId(lineage as u64),
                            revision: Some(Revision(rev)),
                            name: name.to_owned(),
                            description: String::new(),
                            draft: false,
                            fields: Vec::new(),
                            packages: vec!["0603".into()],
                            badges: Default::default(),
                            used: 0,
                            manufacturer: None,
                            mpn: None,
                            implements: None,
                            source_lineage: Some(SourceLineageId(lineage)),
                            update: None,
                            origin: None,
                            shapes: Vec::new(),
                            generated: None,
                            takes: Vec::new(),
                            recipe: None,
                            fits: Vec::new(),
                            reference_blocks: Vec::new(),
                            advisory: None,
                        },
                    },
                }
            };

        let engine = Engine::demo()?;
        let mut palette = PlacePalette::default();
        palette.set_online(Some("Sparksmith Hub".into()));

        // 1. Missing v2 with v1 present: MUST NOT confirm v1 as selected for a v2 request!
        palette.open_part_target("acme".into(), "buck-reg".into(), Some("2".into()));
        let gen1 = palette.online_generation();
        palette.set_online_reply(crate::online_library::OnlineSearch {
            generation: gen1,
            text: "buck-reg".into(),
            result: Ok(OnlineReport {
                source: "Sparksmith Hub".into(),
                total: 1,
                results: vec![make_online("acme/buck-reg", "buck-reg", 1, 201, None)],
                ..Default::default()
            }),
        });
        palette.refresh_now(&engine);
        let notice = palette.notice().unwrap_or_default();
        assert!(
            !notice.starts_with("Selected "),
            "missing v2 must NEVER advertise v1 as Selected: {notice:?}"
        );
        assert!(
            notice.contains("acme/buck-reg@2") && notice.contains("other available version"),
            "expected honest missing-version notice: {notice:?}"
        );

        // 2. Similar name from the same publisher: MUST NOT be confirmed as selected!
        palette.open_part_target("acme".into(), "buck-reg".into(), Some("2".into()));
        let gen2 = palette.online_generation();
        palette.set_online_reply(crate::online_library::OnlineSearch {
            generation: gen2,
            text: "buck-reg".into(),
            result: Ok(OnlineReport {
                source: "Sparksmith Hub".into(),
                total: 1,
                results: vec![make_online(
                    "acme/buck-reg-pro",
                    "buck-reg-pro",
                    2,
                    202,
                    None,
                )],
                ..Default::default()
            }),
        });
        palette.refresh_now(&engine);
        let notice = palette.notice().unwrap_or_default();
        assert!(
            !notice.starts_with("Selected "),
            "similar name from same publisher must NEVER be advertised as Selected: {notice:?}"
        );
        assert!(
            notice.contains("acme/buck-reg@2") && notice.contains("alternatives"),
            "expected honest alternatives notice: {notice:?}"
        );

        // 3. Exact identity + exact requested version succeeds and confirms Selected <identity>@<version>.
        palette.open_part_target("acme".into(), "buck-reg".into(), Some("2".into()));
        let gen3 = palette.online_generation();
        palette.set_online_reply(crate::online_library::OnlineSearch {
            generation: gen3,
            text: "buck-reg".into(),
            result: Ok(OnlineReport {
                source: "Sparksmith Hub".into(),
                total: 2,
                results: vec![
                    make_online("acme/buck-reg", "buck-reg", 1, 201, None),
                    make_online("acme/buck-reg", "buck-reg", 2, 203, None),
                ],
                ..Default::default()
            }),
        });
        palette.refresh_now(&engine);
        assert_eq!(palette.notice(), Some("Selected acme/buck-reg@2"));
        let picked = palette
            .highlighted_hit()
            .ok_or("expected exact match highlighted")?;
        assert_eq!(picked.entry.source_lineage, Some(SourceLineageId(203)));
        assert_eq!(picked.entry.revision, Some(Revision(2)));

        // 4. Direct classification checks covering all 5 cases from F7 recheck:
        //    Only rows with a verified matching Hub ID can return Exact or OtherVersion;
        //    local Library and Project rows without a Hub ID MUST return Alternative.
        let sensor_target = DeepLinkPartTarget {
            folder: "acme".into(),
            name: "sensor".into(),
            version: Some("2".into()),
        };
        let mut rows = RowContext::default();
        rows.names.insert(LibraryId(1), "Acme".into());
        let make_entry = |source: Source, rev: u32| CatalogEntry {
            source,
            kind: DefinitionKind::Part,
            lineage: DefinitionId(10),
            revision: Some(Revision(rev)),
            name: "different".into(),
            description: String::new(),
            draft: false,
            fields: Vec::new(),
            packages: vec!["0603".into()],
            badges: Default::default(),
            used: 0,
            manufacturer: Some("Acme".into()),
            mpn: Some("sensor".into()),
            implements: None,
            source_lineage: None,
            update: None,
            origin: None,
            shapes: Vec::new(),
            generated: None,
            takes: Vec::new(),
            recipe: None,
            fits: Vec::new(),
            reference_blocks: Vec::new(),
            advisory: None,
        };
        assert_eq!(
            classify_catalog_target(
                &make_entry(Source::Online(LibraryId(1)), 1),
                Some("acme/sensor"),
                None,
                &rows,
                &sensor_target,
            ),
            CatalogTargetMatch::OtherVersion
        );
        assert_eq!(
            classify_catalog_target(
                &make_entry(Source::Online(LibraryId(1)), 2),
                Some("acme/sensor"),
                None,
                &rows,
                &sensor_target,
            ),
            CatalogTargetMatch::Exact
        );
        assert_eq!(
            classify_catalog_target(
                &make_entry(Source::Online(LibraryId(1)), 2),
                Some("other/sensor"),
                None,
                &rows,
                &sensor_target,
            ),
            CatalogTargetMatch::Alternative
        );
        assert_eq!(
            classify_catalog_target(
                &make_entry(Source::Library(LibraryId(1)), 2),
                None,
                None,
                &rows,
                &sensor_target,
            ),
            CatalogTargetMatch::Alternative
        );
        assert_eq!(
            classify_catalog_target(
                &make_entry(Source::Project, 2),
                None,
                None,
                &rows,
                &sensor_target,
            ),
            CatalogTargetMatch::Alternative
        );

        // 5. F7 explicit published release version vs generic specification fields:
        //    A generic spec field ("version", "2.1.0") MUST NEVER confirm Exact when
        //    published_version is absent or differs; ONLY an explicit matching
        //    published_version ("2.1.0") confirms Exact.
        let semver_target = DeepLinkPartTarget {
            folder: "acme".into(),
            name: "sensor".into(),
            version: Some("2.1.0".into()),
        };
        let generic_version_field = || catalog::EntryField {
            field: DefinitionId(1),
            label: "version".into(),
            value: sparksmith_core::fields::FieldValue::Text("2.1.0".into()),
            text: "2.1.0".into(),
            shown: false,
            meaning: None,
            rated: None,
        };
        let mut with_generic_version = make_entry(Source::Online(LibraryId(1)), 2);
        with_generic_version.fields.push(generic_version_field());
        assert_eq!(
            classify_catalog_target(
                &with_generic_version,
                Some("acme/sensor"),
                None,
                &rows,
                &semver_target,
            ),
            CatalogTargetMatch::OtherVersion,
            "generic spec field version=2.1.0 with published_version=None must NOT match Exact"
        );
        assert_eq!(
            classify_catalog_target(
                &with_generic_version,
                Some("acme/sensor"),
                Some("2.0.0"),
                &rows,
                &semver_target,
            ),
            CatalogTargetMatch::OtherVersion,
            "generic spec field version=2.1.0 with published_version=2.0.0 must NOT match Exact"
        );
        assert_eq!(
            classify_catalog_target(
                &make_entry(Source::Online(LibraryId(1)), 2),
                Some("acme/sensor"),
                Some("2.1.0"),
                &rows,
                &semver_target,
            ),
            CatalogTargetMatch::Exact,
            "explicit published_version=2.1.0 must match Exact"
        );

        // End-to-end palette flow for semver release target `acme/sensor@2.1.0`:
        // row with only a generic spec field ("version", "2.1.0") -> honest OtherVersion notice;
        // row with explicit published_version = Some("2.1.0") -> Selected acme/sensor@2.1.0.
        let mut spoofed_row = make_online("acme/sensor", "sensor", 2, 204, None);
        spoofed_row.hit.entry.fields.push(generic_version_field());
        palette.open_part_target("acme".into(), "sensor".into(), Some("2.1.0".into()));
        let gen4 = palette.online_generation();
        palette.set_online_reply(crate::online_library::OnlineSearch {
            generation: gen4,
            text: "sensor".into(),
            result: Ok(OnlineReport {
                source: "Sparksmith Hub".into(),
                total: 1,
                results: vec![spoofed_row],
                ..Default::default()
            }),
        });
        palette.refresh_now(&engine);
        let notice = palette.notice().unwrap_or_default();
        assert!(
            !notice.starts_with("Selected ") && notice.contains("other available version"),
            "generic version field must not confirm Selected acme/sensor@2.1.0: {notice:?}"
        );

        palette.open_part_target("acme".into(), "sensor".into(), Some("2.1.0".into()));
        let gen5 = palette.online_generation();
        palette.set_online_reply(crate::online_library::OnlineSearch {
            generation: gen5,
            text: "sensor".into(),
            result: Ok(OnlineReport {
                source: "Sparksmith Hub".into(),
                total: 2,
                results: vec![
                    make_online("acme/sensor", "sensor", 1, 205, Some("2.0.0")),
                    make_online("acme/sensor", "sensor", 2, 206, Some("2.1.0")),
                ],
                ..Default::default()
            }),
        });
        palette.refresh_now(&engine);
        assert_eq!(palette.notice(), Some("Selected acme/sensor@2.1.0"));
        let picked_semver = palette
            .highlighted_hit()
            .ok_or("expected exact published_version match highlighted")?;
        assert_eq!(
            picked_semver.entry.source_lineage,
            Some(SourceLineageId(206))
        );
        Ok(())
    }
}
