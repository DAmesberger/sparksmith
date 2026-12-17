//! Slice D1: the "New from generator" gallery sheet. One searchable sheet
//! (the kit search sheet: a field, one chip per shipped generator, the
//! presets on the left and the one generator form on the right) serves two
//! scopes:
//!
//! - **New component** (New component ▾ › From generator…, the start page,
//!   the Place palette): `library.generate` of a complete part, made off
//!   the UI thread with `library.generate_part`'s code
//!   ([`crate::generators::make`]); the created component opens, or with
//!   the Place palette is armed for placement.
//! - **Package** (the Footprint tab's From generator, the 3D tab's Change
//!   package…): `library.package_from_generator`, which makes the package
//!   with its generator and gives the open working set's package and
//!   footprint its content as one undo step, terminals matched by number;
//!   mappings are never guessed.
//!
//! Rows come from `library.generators` (the shelf): each generator's
//! custom values, then its presets, found by name, alias or description.
//! The form is built from the generator's description alone
//! (`generator_form`), with the regenerate rule (G15) shown as it applies:
//! a part the project holds is opened or placed as it is, one an older
//! version made is made again as its next revision, one a newer version
//! made is refused. Each submit waits for the engine's answer: a refusal
//! comes back to the sheet's refusal line, success closes the sheet.
use crate::document_version::DocumentVersion;
use crate::generator_form::{self, Values};
use crate::generators::{
    self, Checking, Deriving, Into, MakeRequest, Making, Offer, Preview, Shelf,
};
use crate::kit::severity::Level;
use crate::kit::toast::{ToastAction, post};
use crate::kit::{self, Tone};
use crate::refusal::{self, Origin};
use egui::{Align, Layout, Ui, pos2, vec2};
use sparksmith_core::catalog::MAX_QUERY;
use sparksmith_core::catalog::generic::generators::{
    GeneratorCandidate, PresetHit, metric_aliases,
};
use sparksmith_core::library::generated::{GeneratorScope, ParamProblem, Standing};
use sparksmith_core::library::{Definition, MAX_LABEL};
use sparksmith_core::{ComponentRef, DefinitionId, Engine, Operation};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};

/// The sheet's id (also its refusal origin).
pub const GALLERY: &str = "generator-gallery";
/// Rows one search lists.
pub const ROWS: usize = 200;
/// A search that found nothing.
const NO_MATCH: &str = "No generator makes this; try a package or size: qfn 16, sot-23, 0603";
/// Frames a submit waits for the engine's answer before the sheet is
/// usable again (the app may drop an operation while a file is busy).
const ANSWER_FRAMES: u64 = 3;
const KEYS_NEW: &str = "↑↓ move   Enter create   Esc close";
const KEYS_PLACE: &str = "↑↓ move   Enter create and place   Esc close";
/// Opened on the open component's package: Enter still makes a new
/// component, and says so (BUG-S5-10).
const KEYS_PACKAGE: &str = "↑↓ move   Enter create new component   Esc close";
const KEYS_REVIEW: &str = "esc close";
/// A search list's group of generator presets, below its real components.
pub const SEARCH_HEADING: &str = "From generator";

/// What the sheet was opened for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    /// A new component: `library.generate`.
    NewComponent,
    /// The open working set's package: `library.package_from_generator`.
    Package {
        /// The package draft.
        draft: DefinitionId,
        /// Pads the footprint holds now; a non-empty footprint is replaced
        /// in the same atomic step.
        pads: usize,
    },
}

/// What one of the sheet's buttons does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Make a component of its own (`library.generate`), or open or place
    /// the one the project already holds. Never touches the open component.
    Create,
    /// Show what taking the generator's package into the open component
    /// would overwrite, before anything is changed.
    ReviewPackage,
    /// Leave that review; nothing is changed.
    Back,
    /// Give the open component, whose footprint has no pads, the
    /// generator's package (`library.package_from_generator`), confirmed.
    UsePackage,
    /// Replace the open component's package, footprint pads and model
    /// (`library.package_from_generator` with `replace`), confirmed.
    ReplacePackage,
}

/// The sheet's primary and secondary buttons. The primary never changes
/// the open component: whatever the sheet was opened for, it makes a new
/// component. Taking the generator's package into the open component is
/// the secondary, and only after a review that names what it overwrites
/// (`reviewing`) does it become the primary.
pub fn buttons(scope: &Scope, reviewing: bool) -> (Action, Option<Action>) {
    match scope {
        Scope::NewComponent => (Action::Create, None),
        Scope::Package { .. } if !reviewing => (Action::Create, Some(Action::ReviewPackage)),
        Scope::Package { pads: 0, .. } => (Action::UsePackage, Some(Action::Back)),
        Scope::Package { .. } => (Action::ReplacePackage, Some(Action::Back)),
    }
}

/// What Enter (or a double click on a row) does: the primary, except in
/// the review of the open component's package, where only a click on its
/// named button confirms.
pub fn enter_action(scope: &Scope, reviewing: bool) -> Option<Action> {
    match buttons(scope, reviewing).0 {
        Action::Create => Some(Action::Create),
        _ => None,
    }
}

/// The generator scope the next action makes the part in: the open
/// component's package only while its review is shown.
fn target_scope(scope: &Scope, reviewing: bool) -> GeneratorScope {
    match scope {
        Scope::Package { .. } if reviewing => GeneratorScope::Package,
        _ => GeneratorScope::Component,
    }
}

/// The package draft's name, as the review names it.
fn package_name(engine: &Engine, package: DefinitionId) -> String {
    engine
        .drafts()
        .get(package)
        .map(|d| d.meta.name.trim().to_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "this component's package".to_owned())
}

/// Pads the reviewed footprint currently contributes to its package.
fn package_pads(engine: &Engine, package: DefinitionId, footprint: DefinitionId) -> Option<usize> {
    if !matches!(
        engine.drafts().get(package)?.definition,
        Definition::Package(_)
    ) {
        return None;
    }
    let draft = engine.drafts().get(footprint)?;
    match &draft.definition {
        Definition::Footprint(body) if body.package.id == package => Some(body.pads.len()),
        _ => None,
    }
}

/// One row of the list: a generator's custom values, or one of its
/// presets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub generator: String,
    pub preset: Option<String>,
    pub name: String,
    pub detail: String,
    /// The text's size code names the row only as its metric alias ("0603",
    /// the metric name of the 0201): ranked after the imperial code's rows.
    pub metric_only: bool,
}

/// The rows `query` finds among `offers`, restricted to `chip` (a
/// generator id) when one is chosen: each generator's custom row (when the
/// text names the generator or is empty), then the presets it names. A size
/// code reads as imperial ([`metric_aliases`]): the rows it names only as a
/// metric alias come last. At most [`ROWS`]; the cap shortens preset lists,
/// never drops a generator's custom row.
pub fn rows(offers: &[Offer], chip: Option<&str>, query: &str) -> Vec<Row> {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|w| w.to_lowercase().replace('×', "x"))
        .collect();
    let offers: Vec<(&Offer, String)> = offers
        .iter()
        .filter(|o| chip.is_none_or(|c| o.description.id == c))
        .map(|offer| {
            let title = format!(
                "{} {} {}",
                offer.summary.name,
                offer.description.id,
                offer.summary.families.join(" ")
            )
            .to_lowercase();
            (offer, title)
        })
        .collect();
    let named = |title: &str| words.iter().all(|w| title.contains(w.as_str()));
    let customs = offers.iter().filter(|(_, title)| named(title)).count();
    let metric = metric_aliases(query, &words);
    let metric_only = |text: &str| {
        metric.iter().any(|(k, alias)| {
            words
                .get(*k)
                .is_some_and(|w| !text.replace(alias.as_str(), "").contains(w.as_str()))
        })
    };
    let mut out = Vec::new();
    for (offer, title) in offers {
        if named(&title) {
            out.push(Row {
                generator: offer.description.id.clone(),
                preset: None,
                name: format!("{}: custom values", offer.summary.name),
                detail: format!("Generator {} version {}", offer.name, offer.summary.version),
                metric_only: false,
            });
        }
        for preset in &offer.summary.presets {
            let text = format!(
                "{} {} {} {}",
                preset.name,
                preset.aliases.join(" "),
                preset.description,
                title
            )
            .to_lowercase()
            .replace('×', "x");
            if words.iter().all(|w| text.contains(w.as_str())) {
                out.push(Row {
                    generator: offer.description.id.clone(),
                    preset: Some(preset.key.clone()),
                    name: preset.name.clone(),
                    detail: generator_form::basis_line(preset),
                    metric_only: metric_only(&text),
                });
            }
        }
    }
    out.sort_by_key(|row| row.metric_only);
    let mut customs_left = ROWS;
    let mut presets_left = ROWS.saturating_sub(customs);
    out.retain(|row| {
        let left = match row.preset {
            None => &mut customs_left,
            Some(_) => &mut presets_left,
        };
        let keep = *left > 0;
        *left = left.saturating_sub(1);
        keep
    });
    out
}

/// What a submit was.
#[derive(Clone, Debug, PartialEq)]
enum Sent {
    Create,
    CreateToPlace,
    Package,
}

/// A submitted operation waiting for the engine's answer.
#[derive(Clone, Debug)]
struct Submitted {
    sent: Sent,
    revision: u64,
    frame: u64,
    request: MakeRequest,
    update: bool,
}

/// The open sheet.
#[derive(Debug)]
struct Open {
    scope: Scope,
    /// The footprint and document version shown by the replacement preview.
    package_preview: Option<(DefinitionId, DocumentVersion)>,
    /// The open component's package name, for the review.
    package_name: String,
    /// The review of taking the generator's package into the open
    /// component is shown ([`Action::ReviewPackage`]).
    reviewing: bool,
    /// The Place palette opened it: the primary continues to placement.
    to_place: bool,
    query: String,
    chip: Option<String>,
    rows: Vec<Row>,
    /// The text and chip the rows are for.
    listed: Option<(String, Option<String>)>,
    highlighted: usize,
    /// The highlighted row's identity, so a new search keeps it.
    kept: Option<(String, Option<String>)>,
    /// A person chose the highlighted row (a click, an arrow key or a
    /// search that opened the sheet on it); otherwise it was the first.
    chosen: bool,
    /// Deferred `open_on` request waiting for the generator shelf to finish
    /// loading so its canonical generator id, preset and custom params apply
    /// on the first `refresh(offers)` pass.
    pending_request: Option<MakeRequest>,
    values: Option<Values>,
    name: String,
    named: bool,
    focus: bool,
    scroll: bool,
    making: Option<(Making, Sent, MakeRequest, bool)>,
    submitted: Option<Submitted>,
    refusal: Option<String>,
    /// The module checking the values being edited, off the UI thread.
    checking: Option<Checking>,
    /// The last values the module checked and its problems with them.
    checked: Option<(MakeRequest, Vec<ParamProblem>)>,
    /// The part the module last made from valid values, and those values:
    /// the live preview (kept while newer values are checked).
    preview: Option<(MakeRequest, Preview)>,
    /// The module's suggestions being made off the UI thread.
    deriving: Option<Deriving>,
    /// A value others derive from changed since suggestions were asked.
    derive_due: bool,
}

impl Open {
    fn new(scope: Scope, query: String) -> Self {
        Self {
            scope,
            package_preview: None,
            package_name: String::new(),
            reviewing: false,
            to_place: false,
            query,
            chip: None,
            rows: Vec::new(),
            listed: None,
            highlighted: 0,
            kept: None,
            chosen: false,
            pending_request: None,
            values: None,
            name: String::new(),
            named: false,
            focus: true,
            scroll: false,
            making: None,
            submitted: None,
            refusal: None,
            checking: None,
            checked: None,
            preview: None,
            deriving: None,
            derive_due: false,
        }
    }

    fn row(&self) -> Option<&Row> {
        self.rows.get(self.highlighted)
    }

    /// A new highlighted row: its own values and name.
    fn moved(&mut self, offers: &[Offer]) {
        self.refusal = None;
        self.deriving = None;
        self.derive_due = false;
        self.preview = None;
        self.scroll = true;
        let row = self.row().cloned();
        self.kept = row
            .as_ref()
            .map(|r| (r.generator.clone(), r.preset.clone()));
        self.values = row.as_ref().and_then(|r| {
            let offer = offers.iter().find(|o| o.description.id == r.generator)?;
            Some(Values::of(offer, r.preset.as_deref()))
        });
        if !self.named {
            self.name = row
                .filter(|r| r.preset.is_some())
                .map(|r| r.name)
                .unwrap_or_default();
        }
    }
}

/// The sheet's state; closed by default.
#[derive(Debug, Default)]
pub struct GeneratorGallery {
    open: Option<Open>,
    shelf: Shelf,
    /// The component a create made, for the host to open.
    created: Option<DefinitionId>,
    /// The component a create for placement made, with the values each
    /// placed instance takes.
    to_place: Option<ComponentRef>,
}

impl GeneratorGallery {
    /// The shipped generators the sheet offers.
    pub fn set_shelf(&mut self, shelf: &Shelf) {
        self.shelf = shelf.clone();
    }

    /// Open for a new component (New component ▾ › From generator…).
    pub fn open_new(&mut self) {
        self.open = Some(Open::new(Scope::NewComponent, String::new()));
    }

    /// Open on the package and footprint drafts of the current working set.
    pub fn open_package(
        &mut self,
        engine: &Engine,
        draft: DefinitionId,
        footprint: DefinitionId,
        query: String,
    ) {
        self.open = package_pads(engine, draft, footprint).map(|pads| {
            let mut open = Open::new(Scope::Package { draft, pads }, query);
            open.package_preview = Some((footprint, DocumentVersion::of(engine)));
            open.package_name = package_name(engine, draft);
            open
        });
    }

    /// An edit after the preview was shown withdraws the old replacement.
    /// Draw the current pad count before taking another confirmation.
    fn refresh_package(&mut self, ctx: &egui::Context, engine: &Engine) -> bool {
        let Some(open) = self.open.as_mut() else {
            return false;
        };
        let (Scope::Package { draft, pads }, Some((footprint, version))) =
            (&mut open.scope, &mut open.package_preview)
        else {
            return false;
        };
        if version.is_current(engine) || open.submitted.is_some() {
            return false;
        }
        let Some(current) = package_pads(engine, *draft, *footprint) else {
            self.open = None;
            post(
                ctx,
                Level::Info,
                "The package or footprint is no longer in this working set.",
                Vec::new(),
            );
            return true;
        };
        *pads = current;
        *version = DocumentVersion::of(engine);
        open.package_name = package_name(engine, *draft);
        open.making = None;
        open.checking = None;
        open.checked = None;
        open.deriving = None;
        open.refusal = Some("The project changed. Review the package replacement again.".into());
        true
    }

    /// Open for a new component on `request`, a part a search listed. With
    /// `to_place` the primary continues to placement.
    pub fn open_on(&mut self, request: &MakeRequest, query: String, to_place: bool) {
        let mut open = Open::new(Scope::NewComponent, query);
        open.to_place = to_place;
        if let Some(offer) = self.shelf.offer_by_id_or_name(&request.generator) {
            let mut canonical = request.clone();
            canonical.generator.clone_from(&offer.description.id);
            open.chip = Some(offer.description.id.clone());
            open.kept = Some((offer.description.id.clone(), canonical.preset.clone()));
            open.chosen = true;
            open.values = Some(Values::of_request(&offer, &canonical));
        } else {
            open.chip = Some(request.generator.clone());
            open.kept = Some((request.generator.clone(), request.preset.clone()));
            open.chosen = true;
            open.pending_request = Some(request.clone());
        }
        if let Some(name) = &request.name {
            open.name.clone_from(name);
            open.named = true;
        }
        open.scroll = true;
        // Keep the values handed in when the list first settles.
        open.listed = None;
        self.open = Some(open);
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    #[cfg(test)]
    pub fn current_chip(&self) -> Option<&str> {
        self.open.as_ref().and_then(|o| o.chip.as_deref())
    }

    #[cfg(test)]
    pub fn current_request(&self) -> Option<MakeRequest> {
        self.request()
    }

    /// The scope the open sheet serves.
    pub fn scope(&self) -> Option<&Scope> {
        self.open.as_ref().map(|o| &o.scope)
    }

    /// The component a create for placement made, once: the host arms
    /// placement of it.
    pub fn take_to_place(&mut self) -> Option<ComponentRef> {
        self.to_place.take()
    }

    /// The component lineage the last create made or chose, once: the host
    /// opens it in the Component workspace.
    pub fn take_created(&mut self) -> Option<DefinitionId> {
        self.created.take()
    }

    /// List the rows again when the text or the chip moved; keeps the
    /// highlighted row where it still exists.
    fn refresh(&mut self, offers: &[Offer]) {
        let Some(open) = &mut self.open else {
            return;
        };
        if let Some(pending) = open.pending_request.take()
            && let Some(offer) = offers
                .iter()
                .find(|o| o.description.id == pending.generator)
                .or_else(|| offers.iter().find(|o| o.name == pending.generator))
        {
            let mut canonical = pending;
            canonical.generator.clone_from(&offer.description.id);
            open.chip = Some(offer.description.id.clone());
            open.kept = Some((offer.description.id.clone(), canonical.preset.clone()));
            open.chosen = true;
            open.values = Some(Values::of_request(offer, &canonical));
            open.listed = None;
        }
        let key = (open.query.clone(), open.chip.clone());
        if open.listed.as_ref() == Some(&key) {
            return;
        }
        let first = open.listed.is_none();
        open.rows = rows(offers, open.chip.as_deref(), &open.query);
        open.listed = Some(key);
        let index = open.kept.as_ref().and_then(|(generator, preset)| {
            open.rows
                .iter()
                .position(|r| r.generator == *generator && r.preset == *preset)
        });
        // A row only the list put first does not stay chosen once the code
        // typed on reads as another size ("06" lists the 0201 first, "0603"
        // the 0603).
        let chosen = open.chosen;
        let index = index.filter(|i| chosen || !open.rows.get(*i).is_some_and(|r| r.metric_only));
        match index {
            Some(i) => {
                open.highlighted = i;
                // Values handed in (`open_on`) stay; a new list starts the
                // highlighted row's own.
                if !(first && open.values.is_some()) {
                    open.moved(offers);
                }
            }
            None => {
                open.highlighted = 0;
                open.chosen = false;
                open.moved(offers);
            }
        }
    }

    /// The request the form makes now.
    fn request(&self) -> Option<MakeRequest> {
        let open = self.open.as_ref()?;
        let values = open.values.as_ref()?;
        let name = open.name.trim();
        Some(values.request((!name.is_empty()).then(|| name.to_owned())))
    }

    /// Settle a part being made and a submitted operation.
    fn settle(&mut self, ctx: &egui::Context, engine: &Engine) -> Option<Operation> {
        let id = egui::Id::unique(GALLERY);
        let open = self.open.as_mut()?;
        if let Some((making, _, _, _)) = &mut open.making
            && let Some(done) = making.poll(engine)
        {
            let (_, sent, request, update) = open.making.take()?;
            match done {
                Ok(operation) => {
                    refusal::mark(ctx, Origin::Dialog(id));
                    open.submitted = Some(Submitted {
                        sent,
                        revision: engine.revision(),
                        frame: ctx.cumulative_frame_nr(),
                        request,
                        update,
                    });
                    return Some(operation);
                }
                Err(why) => open.refusal = Some(why),
            }
            return None;
        }
        let sent = open.submitted.as_ref()?;
        if let Some(why) = refusal::claim(ctx, Origin::Dialog(id)) {
            open.submitted = None;
            open.refusal = Some(why);
            return None;
        }
        if !engine.still_at(sent.revision) {
            let sent = sent.clone();
            let made = generators::made_component(engine, &self.shelf, &sent.request);
            let component = made.and_then(|c| engine.project().library.component(c));
            let name = component.map_or_else(|| "the part".to_owned(), |c| c.meta.name.clone());
            let landless = component.is_some_and(|c| landless(engine, &c.definition));
            match sent.sent {
                Sent::Create => {
                    self.created = made.map(|c| c.id);
                    post(
                        ctx,
                        Level::Ok,
                        made_text(&name, sent.update, landless),
                        vec![ToastAction::Undo],
                    );
                }
                Sent::CreateToPlace => self.to_place = made,
                Sent::Package => post(
                    ctx,
                    Level::Ok,
                    "Package, footprint and model taken from the generator",
                    vec![ToastAction::Undo],
                ),
            }
            self.open = None;
            return None;
        }
        if ctx.cumulative_frame_nr() > sent.frame.saturating_add(ANSWER_FRAMES) {
            open.submitted = None;
        }
        None
    }

    /// Show the sheet when open; the operation to apply when a part was
    /// made.
    pub fn show(&mut self, ctx: &egui::Context, engine: &Engine) -> Option<Operation> {
        self.open.as_ref()?;
        let changed = self.refresh_package(ctx, engine);
        if let Some(operation) = self.settle(ctx, engine) {
            return Some(operation);
        }
        let offers = self.shelf.offers().unwrap_or_default();
        self.refresh(&offers);
        self.check(ctx, engine);
        let query_id = egui::Id::unique(GALLERY).with("query");
        // The rows own ↑↓⏎ while the search field (or nothing) has focus; a
        // value being typed keeps its keys.
        let typing = ctx.memory(|m| m.focused().is_some_and(|f| f != query_id));
        let keys = if typing {
            let escape = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if escape {
                ctx.memory_mut(|m| m.request_focus(query_id));
            }
            kit::SearchKeys::default()
        } else {
            kit::search_keys(ctx)
        };
        let open = self.open.as_mut()?;
        if keys.escape {
            self.open = None;
            return None;
        }
        let count = open.rows.len();
        if keys.down && count > 0 {
            open.highlighted = (open.highlighted + 1).min(count - 1);
            open.chosen = true;
            open.moved(&offers);
        }
        if keys.up && open.highlighted > 0 {
            open.highlighted -= 1;
            open.chosen = true;
            open.moved(&offers);
        }
        let mut primary = if keys.enter {
            enter_action(&open.scope, open.reviewing)
        } else {
            None
        };
        let (closed, chosen) = self.sheet(ctx, engine, &offers, &mut primary);
        if closed {
            self.open = None;
            return None;
        }
        if let Some(i) = chosen
            && let Some(open) = self.open.as_mut()
        {
            open.chosen = true;
            if i != open.highlighted {
                open.highlighted = i;
                open.moved(&offers);
            }
        }
        match primary {
            Some(Action::ReviewPackage) => self.review(true),
            Some(Action::Back) => self.review(false),
            Some(action) if !changed => self.submit(ctx, engine, action),
            _ => {}
        }
        None
    }

    /// Show or leave the review of taking the generator's package into the
    /// open component. Nothing is changed either way.
    fn review(&mut self, reviewing: bool) {
        if let Some(open) = self.open.as_mut()
            && matches!(open.scope, Scope::Package { .. })
            && open.making.is_none()
            && open.submitted.is_none()
        {
            open.reviewing = reviewing;
            open.refusal = None;
            open.checking = None;
            open.checked = None;
        }
    }

    /// Have the module check the values being edited (D1: its refusal is
    /// marked on the field as the value is edited, not only on Create):
    /// one check at a time, off the UI thread, again whenever the values
    /// moved on.
    fn check(&mut self, ctx: &egui::Context, engine: &Engine) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        if let Some(checking) = &mut open.checking
            && let Some(checked) = checking.poll()
        {
            if let Some(preview) = checked.preview {
                open.preview = Some((checking.request.clone(), preview));
            }
            open.checked = Some((checking.request.clone(), checked.problems));
            open.checking = None;
        }
        let offer = open
            .values
            .as_ref()
            .and_then(|v| self.shelf.offer(&v.generator));
        // The module's suggestions apply while the values they were made
        // for still hold; a later change of those asks again.
        if let Some(deriving) = &mut open.deriving
            && let Some(suggested) = deriving.poll()
        {
            let drivers = std::mem::take(&mut deriving.drivers);
            open.deriving = None;
            if let (Some(values), Some(offer)) = (open.values.as_mut(), offer.as_ref())
                && values.drivers(offer) == drivers
                && values.apply_suggested(offer, &suggested)
            {
                open.refusal = None;
            }
        }
        if open.derive_due
            && open.deriving.is_none()
            && let (Some(values), Some(offer)) = (open.values.as_ref(), offer.as_ref())
        {
            open.derive_due = false;
            open.deriving =
                generators::derive(ctx, engine, values.request(None), values.drivers(offer));
        }
        let Some(request) = open.values.as_ref().map(|v| v.request(None)) else {
            return;
        };
        let current = open.checked.as_ref().is_some_and(|(r, _)| *r == request);
        if open.checking.is_none() && !current {
            let scope = target_scope(&open.scope, open.reviewing);
            open.checking = generators::check(ctx, engine, request, scope);
        }
    }

    /// The module's problems with the values being edited, once it has
    /// checked exactly these.
    fn refused(&self) -> Option<Vec<ParamProblem>> {
        let open = self.open.as_ref()?;
        let request = open.values.as_ref()?.request(None);
        open.checked
            .as_ref()
            .filter(|(r, problems)| *r == request && !problems.is_empty())
            .map(|(_, problems)| problems.clone())
    }

    /// Where the form's part stands, and why the primary cannot act, if it
    /// cannot. Values the module refused when it checked them stand as
    /// invalid, in its words.
    fn standing(&self, engine: &Engine) -> Option<(Standing, Option<String>)> {
        let open = self.open.as_ref()?;
        let request = self.request()?;
        let offer = self.shelf.offer(&request.generator)?;
        let target = target_scope(&open.scope, open.reviewing);
        let mut standing = generators::standing(engine, &offer, target, &request);
        if matches!(standing, Standing::New | Standing::Update { .. })
            && let Some(problems) = self.refused()
        {
            standing = Standing::Invalid { problems };
        }
        let blocked = if open.making.is_some() {
            Some("Making the part…".to_owned())
        } else if open.submitted.is_some() {
            Some("Waiting for the engine…".to_owned())
        } else if open.name.len() > MAX_LABEL {
            Some(format!("A name is at most {MAX_LABEL} bytes"))
        } else {
            match (target, &standing) {
                // A working set takes the package's content whatever the
                // project holds; only values the module refuses block it.
                (GeneratorScope::Package, Standing::Newer { .. }) => None,
                (_, Standing::Invalid { problems }) => Some(problems.first().map_or_else(
                    || "These values cannot be made".to_owned(),
                    |p| generator_form::problem_text(&offer, p),
                )),
                _ => sparksmith_core::catalog::generic::generators::refusal_of(&standing),
            }
        };
        Some((standing, blocked))
    }

    /// Take `action`: use the part the project holds, or make it as a new
    /// component, or (confirmed in the review) as the open component's
    /// package.
    fn submit(&mut self, ctx: &egui::Context, engine: &Engine, action: Action) {
        let Some((standing, blocked)) = self.standing(engine) else {
            return;
        };
        if blocked.is_some() {
            return;
        }
        let Some(request) = self.request() else {
            return;
        };
        let Some(open) = self.open.as_mut() else {
            return;
        };
        // Only the button the sheet shows now acts: a stale click or key
        // cannot reach the open component's package outside its review.
        let (shown, secondary) = buttons(&open.scope, open.reviewing);
        if action != shown && Some(action) != secondary {
            return;
        }
        open.refusal = None;
        let (sent, into) = match (action, &open.scope) {
            (Action::ReviewPackage | Action::Back, _) => return,
            (Action::Create, _) => {
                // A part the project holds, made by this version: nothing
                // to make.
                if let Standing::Held { .. } = standing
                    && let Some(component) =
                        sparksmith_core::catalog::generic::generators::component_of(&standing)
                {
                    if open.to_place {
                        self.to_place = Some(component);
                    } else {
                        self.created = Some(component.id);
                    }
                    self.open = None;
                    return;
                }
                let sent = if open.to_place {
                    Sent::CreateToPlace
                } else {
                    Sent::Create
                };
                (sent, Into::Part(GeneratorScope::Component))
            }
            (Action::UsePackage | Action::ReplacePackage, Scope::Package { draft, pads }) => {
                // The confirmed action must match the footprint as it is
                // now: Use never replaces pads, Replace names them.
                if (action == Action::ReplacePackage) != (*pads > 0) {
                    return;
                }
                (
                    Sent::Package,
                    Into::WorkingPackage {
                        draft: *draft,
                        replace: *pads > 0,
                    },
                )
            }
            (Action::UsePackage | Action::ReplacePackage, Scope::NewComponent) => return,
        };
        let update = matches!(standing, Standing::Update { .. });
        match generators::make(ctx, engine, request.clone(), into) {
            Some(making) => open.making = Some((making, sent, request, update)),
            None => open.refusal = Some("The part could not be made: no worker thread".into()),
        }
    }

    /// Draw the sheet. Returns whether the user closed it and the row a
    /// click chose; sets `primary` when it was clicked.
    fn sheet(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        offers: &[Offer],
        primary: &mut Option<Action>,
    ) -> (bool, Option<usize>) {
        let t = Tokens::get();
        let area = ctx.content_rect();
        let width = (t.form_card_width * 3.0)
            .min(area.width() - t.space_16)
            .max(t.form_card_width);
        let top = pos2(area.center().x - width / 2.0, area.top() + t.space_24 * 2.0);
        let list_height = (area.height() - t.space_24 * 9.0).max(kit::search_row_height() * 4.0);
        let standing = self.standing(engine);
        let status = self.shelf.status();
        let Some(open) = self.open.as_mut() else {
            return (true, None);
        };
        let footer = if open.to_place {
            KEYS_PLACE
        } else if open.reviewing {
            KEYS_REVIEW
        } else if matches!(open.scope, Scope::Package { .. }) {
            KEYS_PACKAGE
        } else {
            KEYS_NEW
        };
        let query_id = egui::Id::unique(GALLERY).with("query");
        let mut closed = false;
        let mut picked = None;
        let focus = std::mem::take(&mut open.focus);
        let scroll = std::mem::take(&mut open.scroll);
        kit::search_sheet(ctx, GALLERY, top, width, footer, |ui| {
            kit::search_field(
                ui,
                query_id,
                &mut open.query,
                "Find a part a generator makes: qfn 16, sot-23, header 2x5, 0603",
                false,
                focus,
                MAX_QUERY,
            );
            ui.add_space(t.space_4);
            ui.horizontal_wrapped(|ui| {
                let mut chips: Vec<(Option<String>, String)> = vec![(None, "All".to_owned())];
                chips.extend(
                    offers
                        .iter()
                        .map(|o| (Some(o.description.id.clone()), o.summary.name.clone())),
                );
                for (chip, label) in chips {
                    let style = if chip == open.chip {
                        Button::SmallSelected
                    } else {
                        Button::Small
                    };
                    if ui_kit::button(ui, &label, style).clicked() && chip != open.chip {
                        open.chip = chip;
                    }
                }
            });
            ui.add_space(t.space_4);
            let columns = ui.available_width();
            let left = (columns * 0.42).max(0.0);
            let right = (columns - left - t.space_12).max(0.0);
            ui.allocate_ui_with_layout(
                vec2(columns, list_height),
                Layout::left_to_right(Align::Min),
                |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(left, list_height),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(left);
                            if let Some(status) = &status {
                                kit::search_message(ui, status, false);
                            } else if open.rows.is_empty() {
                                kit::search_message(ui, NO_MATCH, false);
                            } else {
                                kit::search_heading(ui, "Generators", open.rows.len());
                                egui::ScrollArea::vertical()
                                    .id_salt(("generator-gallery-rows", open.chip.clone()))
                                    .max_height(list_height)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        for (i, row) in open.rows.iter().enumerate() {
                                            let response = kit::search_row(
                                                ui,
                                                egui::Id::unique(GALLERY).with(("row", i)),
                                                &kit::SearchRow {
                                                    icon: if row.preset.is_some() {
                                                        "component"
                                                    } else {
                                                        "new"
                                                    },
                                                    label: &row.name,
                                                    query: &open.query,
                                                    detail: &row.detail,
                                                    badges: &[],
                                                    highlighted: i == open.highlighted,
                                                },
                                            );
                                            if scroll && i == open.highlighted {
                                                response.scroll_to_me(None);
                                            }
                                            if response.clicked() {
                                                picked = Some(i);
                                            }
                                            if response.double_clicked() {
                                                *primary =
                                                    enter_action(&open.scope, open.reviewing);
                                            }
                                        }
                                    });
                            }
                        },
                    );
                    ui.add_space(t.space_12);
                    ui.allocate_ui_with_layout(
                        vec2(right, list_height),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(right);
                            egui::ScrollArea::vertical()
                                .id_salt("generator-gallery-form")
                                .max_height(list_height)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    closed =
                                        form_column(ui, open, offers, standing.as_ref(), primary);
                                });
                        },
                    );
                },
            );
        });
        (closed, picked)
    }
}

/// Height of the live preview's drawing, in control heights.
const PREVIEW_ROWS: f32 = 6.0;

/// The live 2D preview of the part the values make: its pads (pin 1
/// filled), drills, silkscreen and courtyard, fitted to the card (board
/// frame, y up), and its size and pad count. `stale` dims it while newer
/// values are checked or are refused.
fn preview_card(ui: &mut Ui, preview: &Preview, stale: bool) {
    let t = Tokens::get();
    let width = ui.available_width().max(t.control_height);
    let height = t.control_height * PREVIEW_ROWS;
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    t.container_rect(&painter, rect, t.radius_md, t.input_fill(), t.form_dim);
    let fade = |c: egui::Color32| if stale { c.gamma_multiply(0.45) } else { c };
    let inner = rect.shrink(t.space_8);
    let Some((min, max)) = preview_bounds(preview) else {
        return;
    };
    let span = [(max[0] - min[0]).max(0.1), (max[1] - min[1]).max(0.1)];
    let scale = (inner.width() / span[0]).min(inner.height() / span[1]);
    let centre = [(min[0] + max[0]) / 2.0, (min[1] + max[1]) / 2.0];
    let at = |p: [f32; 2]| {
        pos2(
            inner.center().x + (p[0] - centre[0]) * scale,
            inner.center().y - (p[1] - centre[1]) * scale,
        )
    };
    let thin = egui::Stroke::new(1.0, fade(t.form_dim));
    if preview.courtyard.len() > 2 {
        let mut points: Vec<egui::Pos2> = preview.courtyard.iter().map(|p| at(*p)).collect();
        if let Some(first) = points.first().copied() {
            points.push(first);
        }
        painter.add(egui::Shape::dashed_line(&points, thin, 4.0, 3.0));
    }
    for pad in &preview.pads {
        let (fill, stroke) = if pad.pin_one {
            (
                fade(t.form_primary),
                egui::Stroke::new(1.5, fade(t.form_ink)),
            )
        } else if pad.mechanical {
            (fade(t.form_dim.gamma_multiply(0.5)), thin)
        } else {
            (
                fade(t.form_primary_fill),
                egui::Stroke::new(1.0, fade(t.form_primary)),
            )
        };
        let turn = |p: [f32; 2]| {
            let (sin, cos) = pad.rotation.to_radians().sin_cos();
            at([
                pad.at[0] + p[0] * cos - p[1] * sin,
                pad.at[1] + p[0] * sin + p[1] * cos,
            ])
        };
        match &pad.shape {
            generators::PreviewShape::Circle { diameter } => {
                painter.circle(at(pad.at), diameter / 2.0 * scale, fill, stroke);
            }
            generators::PreviewShape::Rect { size, radius } => {
                let quarter = pad.rotation.rem_euclid(90.0).abs() < 0.01;
                if quarter {
                    let swap = (pad.rotation.rem_euclid(180.0) - 90.0).abs() < 0.01;
                    let [w, h] = if swap { [size[1], size[0]] } else { *size };
                    let r = egui::Rect::from_center_size(at(pad.at), vec2(w * scale, h * scale));
                    painter.rect(r, radius * scale, fill, stroke, egui::StrokeKind::Middle);
                } else {
                    let [w, h] = [size[0] / 2.0, size[1] / 2.0];
                    let corners = [[-w, -h], [w, -h], [w, h], [-w, h]].map(turn).to_vec();
                    painter.add(egui::Shape::convex_polygon(corners, fill, stroke));
                }
            }
            generators::PreviewShape::Polygon { points } => {
                let corners: Vec<egui::Pos2> = points.iter().map(|p| turn(*p)).collect();
                painter.add(egui::Shape::closed_line(corners.clone(), stroke));
                painter.add(egui::Shape::convex_polygon(
                    corners,
                    fill,
                    egui::Stroke::NONE,
                ));
            }
        }
        if let Some(drill) = pad.drill {
            painter.circle_filled(at(pad.at), drill / 2.0 * scale, t.input_fill());
        }
    }
    let silk = egui::Stroke::new(1.2, fade(t.form_ink));
    for line in &preview.silk {
        let points: Vec<egui::Pos2> = line.iter().map(|p| at(*p)).collect();
        painter.add(egui::Shape::line(points, silk));
    }
    let summary = preview.summary();
    painter.text(
        rect.left_bottom() + vec2(t.space_6, -t.space_4),
        egui::Align2::LEFT_BOTTOM,
        &summary,
        egui::FontId::proportional(t.font_small),
        fade(t.form_dim),
    );
    response.on_hover_text(if stale {
        format!("{summary} (the values shown last made this part)")
    } else {
        summary
    });
}

/// The extent of a preview's pads and courtyard, mm.
fn preview_bounds(preview: &Preview) -> Option<([f32; 2], [f32; 2])> {
    let reach = |p: &generators::PreviewPad| match &p.shape {
        generators::PreviewShape::Circle { diameter } => diameter / 2.0,
        generators::PreviewShape::Rect { size, .. } => (size[0].hypot(size[1])) / 2.0,
        generators::PreviewShape::Polygon { points } => {
            points.iter().map(|q| q[0].hypot(q[1])).fold(0.0, f32::max)
        }
    };
    let points = preview
        .pads
        .iter()
        .flat_map(|p| {
            let r = reach(p);
            [[p.at[0] - r, p.at[1] - r], [p.at[0] + r, p.at[1] + r]]
        })
        .chain(preview.courtyard.iter().copied())
        .filter(|p| p[0].is_finite() && p[1].is_finite());
    points.fold(None, |acc, p| {
        Some(match acc {
            None => (p, p),
            Some((lo, hi)) => (
                [f32::min(lo[0], p[0]), f32::min(lo[1], p[1])],
                [f32::max(hi[0], p[0]), f32::max(hi[1], p[1])],
            ),
        })
    })
}

/// Whether `component` is a tie whose every footprint is without pads: a
/// Kelvin tie, whose ends are anchored on other parts' pads.
fn landless(engine: &Engine, component: &sparksmith_core::library::ComponentDefinition) -> bool {
    let library = &engine.project().library;
    !component.ties.is_empty()
        && !component.implementations.is_empty()
        && component.implementations.iter().all(|b| {
            library.binding(*b).is_some_and(|b| {
                b.definition.footprints.iter().all(|f| {
                    library
                        .footprint(*f)
                        .is_some_and(|f| f.definition.pads.is_empty())
                })
            })
        })
}

/// The toast of a made part.
fn made_text(name: &str, update: bool, landless: bool) -> String {
    if update {
        format!("Made the next revision of {name}; placed parts keep theirs until you update them")
    } else if landless {
        format!(
            "Made {name}: it has no pads of its own; anchor its ends on another part's pads once it is placed"
        )
    } else {
        format!("Made {name}: component, symbol, package, footprint and 3D model")
    }
}

/// The form column: the generator's form, the name, where the part
/// stands, and the primary. Returns whether Cancel was clicked.
fn form_column(
    ui: &mut Ui,
    open: &mut Open,
    offers: &[Offer],
    standing: Option<&(Standing, Option<String>)>,
    primary: &mut Option<Action>,
) -> bool {
    let Some(generator) = open.values.as_ref().map(|v| v.generator.clone()) else {
        kit::note(ui, "Pick a row to see its values");
        return false;
    };
    let Some(offer) = offers.iter().find(|o| o.description.id == generator) else {
        kit::note(ui, "This generator is not shipped");
        return false;
    };
    kit::status(
        ui,
        &format!("{} · version {}", offer.summary.name, offer.summary.version),
        Tone::Note,
    );
    let current = open.values.as_ref().map(|v| v.request(None));
    if let Some((made, preview)) = &open.preview
        && made.generator == generator
    {
        preview_card(ui, preview, current.as_ref() != Some(made));
    }
    let problems = match standing {
        Some((Standing::Invalid { problems }, _)) => problems.clone(),
        _ => Vec::new(),
    };
    if !open.reviewing {
        let before = open.name.clone();
        let too_long = open.name.len() > MAX_LABEL;
        kit::checked_text_row(
            ui,
            "Name",
            &mut open.name,
            "the generator's own name",
            too_long,
        );
        if open.name != before {
            open.named = true;
        }
    }
    let (standing, blocked) = match standing {
        Some((s, b)) => (Some(s), b.clone()),
        None => (None, None),
    };
    if let Some(standing) = standing {
        let name = open.name.trim();
        let (line, _) =
            generator_form::standing_line(standing, if name.is_empty() { "It" } else { name });
        match standing {
            Standing::Newer { .. } | Standing::Invalid { .. } => {}
            _ => {
                kit::note(ui, &line);
            }
        }
    }
    if let Scope::Package { pads, .. } = open.scope {
        if open.reviewing && pads > 0 {
            kit::warning_row(ui, &review_text(&open.package_name, pads));
        } else if open.reviewing {
            kit::note(ui, &review_text(&open.package_name, pads));
        } else {
            kit::note(
                ui,
                "Makes a new component; the open component is not changed",
            );
        }
    }
    // Making the part is work in progress, not a refusal: a neutral busy
    // row, as the production check's.
    let busy = open.making.is_some() || open.submitted.is_some();
    match blocked.as_ref().or(open.refusal.as_ref()) {
        Some(why) if busy => {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(Tokens::get().font_small));
                kit::note(ui, why);
            });
        }
        Some(why) => {
            kit::refusal_wrapped(ui, why);
        }
        None => {}
    }
    let (first, second) = buttons(&open.scope, open.reviewing);
    let cancel = actions(
        ui,
        first,
        &label(first, &open.scope, standing, open.to_place),
        second.map(|a| (a, label(a, &open.scope, standing, open.to_place))),
        blocked.as_deref(),
        primary,
    );
    // The values below the primary, so it stays in view however many the
    // generator has.
    kit::rule(ui);
    let Some(values) = open.values.as_mut() else {
        return cancel;
    };
    let edited = generator_form::rows(ui, offer, values, &problems);
    if edited.derive {
        open.derive_due = true;
    }
    if edited.changed {
        open.refusal = None;
        if !open.named {
            open.name = values
                .preset
                .as_deref()
                .and_then(|k| offer.preset(k))
                .map(|p| p.name.clone())
                .unwrap_or_default();
        }
    }
    cancel
}

/// What the review says taking the generator's package into the open
/// component changes: the package by name and, when its footprint has
/// pads, that they and the model are overwritten.
pub fn review_text(package: &str, pads: usize) -> String {
    if pads > 0 {
        format!(
            "Overwrites {package}: the footprint's {}, its terminals and the 3D model become the generator's; terminals matched by number; one undo step",
            kit::counted(pads, "pad", "pads")
        )
    } else {
        format!(
            "Gives {package} the generator's terminals, footprint and 3D model; terminals matched by number; one undo step"
        )
    }
}

/// A button's label.
fn label(action: Action, scope: &Scope, standing: Option<&Standing>, to_place: bool) -> String {
    let pads = match scope {
        Scope::Package { pads, .. } => *pads,
        Scope::NewComponent => 0,
    };
    match (action, standing) {
        (Action::Create, Some(Standing::Held { .. })) if to_place => "Place".to_owned(),
        (Action::Create, Some(Standing::Held { .. })) => "Open component".to_owned(),
        (Action::Create, Some(Standing::Update { version, .. })) => {
            format!("Make again (version {version})")
        }
        (Action::Create, _) if to_place => "Create and place".to_owned(),
        (Action::Create, _) if matches!(scope, Scope::Package { .. }) => {
            "Create new component".to_owned()
        }
        (Action::Create, _) => "Create component".to_owned(),
        (Action::ReviewPackage, _) if pads > 0 => "Replace this package…".to_owned(),
        (Action::ReviewPackage, _) => "Use for this component…".to_owned(),
        (Action::Back, _) => "Back".to_owned(),
        (Action::UsePackage, _) => "Use package".to_owned(),
        (Action::ReplacePackage, _) => "Replace package".to_owned(),
    }
}

/// The primary, the secondary and Cancel; whether Cancel was clicked.
/// Replacing the open component's package is drawn as the destructive
/// variant.
fn actions(
    ui: &mut Ui,
    first: Action,
    label: &str,
    second: Option<(Action, String)>,
    blocked: Option<&str>,
    primary: &mut Option<Action>,
) -> bool {
    let mut cancel = false;
    // Right to left: the primary last in reading order sits rightmost.
    kit::actions(ui, |ui| {
        let response = if first == Action::ReplacePackage {
            ui_kit::button(
                ui,
                label,
                if blocked.is_none() {
                    Button::DangerOutlined
                } else {
                    Button::Enabled(false)
                },
            )
        } else {
            kit::primary(ui, label, blocked.is_none())
        };
        let response = match blocked {
            Some(why) => response.on_disabled_hover_text(why),
            None => response,
        };
        if response.clicked() {
            *primary = Some(first);
        }
        // The secondary only opens or leaves the review, which changes
        // nothing, so it is never blocked.
        if let Some((action, text)) = &second
            && ui_kit::button(ui, text, Button::Normal).clicked()
        {
            *primary = Some(*action);
        }
        if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
            cancel = true;
        }
    });
    cancel
}

/// The chip of a row by where its part stands.
fn standing_chip(standing: &Standing) -> Option<kit::RowChip<'static>> {
    match standing {
        Standing::Held { .. } => None,
        Standing::New => Some(kit::RowChip {
            label: "not yet created",
            warning: false,
        }),
        Standing::Update { .. } => Some(kit::RowChip {
            label: "newer version",
            warning: false,
        }),
        Standing::Newer { .. } | Standing::Invalid { .. } => Some(kit::RowChip {
            label: "cannot be made",
            warning: true,
        }),
    }
}

/// One generic part of a component search list: its name, its detail (or
/// why it cannot be made), badges saying how the text was read, and a chip
/// saying where it stands.
pub fn generic_row(
    ui: &mut Ui,
    id: egui::Id,
    candidate: &GeneratorCandidate,
    query: &str,
    highlighted: bool,
) -> egui::Response {
    let badges: Vec<kit::SearchBadge<'_>> = candidate
        .badges
        .iter()
        .map(|b| kit::SearchBadge {
            label: &b.label,
            present: true,
            accent: false,
            tip: &b.tip,
        })
        .collect();
    kit::search_row_marked(
        ui,
        id,
        &kit::SearchRow {
            icon: if candidate.component().is_some() {
                "component"
            } else {
                "new"
            },
            label: &candidate.name,
            query,
            detail: &candidate.detail,
            badges: &badges,
            highlighted,
        },
        kit::RowMarks {
            star: false,
            chip: standing_chip(&candidate.standing),
        },
    )
}

/// One preset of a component search list: its name, its source and where
/// its part stands.
pub fn preset_row(
    ui: &mut Ui,
    id: egui::Id,
    hit: &PresetHit,
    query: &str,
    highlighted: bool,
) -> egui::Response {
    kit::search_row_marked(
        ui,
        id,
        &kit::SearchRow {
            icon: if matches!(hit.standing, Standing::Held { .. }) {
                "component"
            } else {
                "new"
            },
            label: &hit.name,
            query,
            detail: &hit.detail,
            badges: &[],
            highlighted,
        },
        kit::RowMarks {
            star: false,
            chip: standing_chip(&hit.standing),
        },
    )
}

#[cfg(test)]
#[path = "generator_gallery_tests.rs"]
mod tests;
