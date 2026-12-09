//! Slice A1: the Component workspace start page, shown whenever the
//! workspace has no subject: a catalog search (the same `library.search`
//! as the Place palette, project and every ready library source), Recent,
//! New from a generator, Create from datasheet… and Import pinout…. A search
//! also lists the generator presets it finds, below the components;
//! choosing one opens the generator form on it (slice D1). A text that
//! reads as an on-demand generic part lists that part as well: choosing it
//! opens the part the project holds, or makes it with its generator
//! (`library.generate`, off the UI thread) and opens that, with no form.
use super::PartEditor;
use super::Request;
#[cfg(test)]
use super::Template;
use super::identity::Subject;
use crate::generator_gallery;
use crate::generators::{self, MakeRequest, Making};
use crate::kit;
use crate::library_sources::FolderPick;
use crate::refusal::{self, Origin};
use egui::{RichText, Ui};
use sparksmith_core::catalog::generic::generators::{GeneratorCandidate, PresetHit};
use sparksmith_core::catalog::{CatalogEntry, Source};
use sparksmith_core::library::generated::{GeneratorScope, Standing};
use sparksmith_core::{DefinitionId, DefinitionKind, Engine, Operation, Query, QueryResult};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::type_face;
use sparksmith_ui::ui_kit::{self, Button};

/// Results shown before "Show all".
const SHOWN: usize = 8;
/// Results "Show all" lists.
const ALL: usize = 50;
/// The longest query, in bytes.
const MAX_QUERY: usize = 256;
/// Where a refused create from this page comes back.
const START_CREATE: &str = "component-start-create";

/// The page's state: the search text and its last answer.
#[derive(Default)]
pub struct StartPage {
    /// Focus the search field on the next frame.
    pub(super) focus: bool,
    query: String,
    all: bool,
    /// (query, engine revision, context generation, limit) → hits.
    results: Option<(Key, Answer)>,
    /// The generator presets of the same search, and how many more.
    presets: generators::Found,
    /// The generic parts the same search reads as.
    generic: Vec<GeneratorCandidate>,
    /// A generic part being made off the UI thread.
    making: Option<Making>,
    /// A create chosen here, for the app to apply.
    outgoing: Option<Operation>,
    /// A create was sent: the revision and components it started from.
    sent: Option<(u64, Vec<DefinitionId>)>,
    /// Why the last generic part chosen was not created.
    notice: Option<String>,
}

impl StartPage {
    /// The create this page chose, once.
    pub(super) fn take_outgoing(&mut self) -> Option<Operation> {
        self.outgoing.take()
    }
}

/// What a start page row asks for.
enum Chosen {
    Subject(Subject),
    Preset(Box<PresetHit>),
    Generic(Box<GeneratorCandidate>),
}

type Key = (String, u64, u64, usize);
/// The hits shown and how many matched, or why the search failed.
type Answer = Result<(Vec<CatalogEntry>, usize), String>;

impl PartEditor {
    /// Draw the start page when the workspace has no subject; `true` when
    /// it drew.
    pub(super) fn start_page(&mut self, ui: &mut Ui, engine: &Engine) -> bool {
        if self.lineage.is_some() || self.is_read_only() {
            return false;
        }
        self.settle_making(ui.ctx(), engine);
        if self.settle_create(ui.ctx(), engine) {
            return false;
        }
        let t = Tokens::get();
        let width = ui.available_width().min(t.form_card_width * 2.0);
        let side = ((ui.available_width() - width) / 2.0).max(0.0);
        let (open, new) = egui::ScrollArea::vertical()
            .id_salt("component-start")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(side);
                    ui.vertical(|ui| {
                        ui.set_width(width);
                        ui.add_space(t.space_24);
                        ui.label(
                            RichText::new("Open a component")
                                .font(type_face::semibold(t.font_heading))
                                .color(t.text),
                        );
                        kit::note(
                            ui,
                            "Search this project and every library source, or start a new one",
                        );
                        ui.add_space(t.space_8);
                        let found = self.start_search(ui, engine);
                        let recent = self.start_recents(ui, engine).map(Chosen::Subject);
                        ui.add_space(t.space_16);
                        let new = start_new(ui, &mut self.datasheet_requested, &mut self.request);
                        // The page scrolls clear of the canvas's floating
                        // navigation bar, so its last row is never under it.
                        ui.add_space(crate::navigation::bar_band());
                        (found.or(recent), new)
                    })
                    .inner
                })
                .inner
            })
            .inner;
        if let Some(chosen) = open {
            match chosen {
                Chosen::Subject(subject) => self.open_subject(subject, engine),
                Chosen::Preset(hit) => {
                    let query = self.start.query.clone();
                    self.gallery
                        .open_on(&MakeRequest::of_preset(&hit), query, false);
                }
                Chosen::Generic(candidate) => self.choose_generic(ui.ctx(), engine, &candidate),
            }
        } else if new {
            self.open_template_gallery();
        }
        true
    }

    /// A generic part chosen: open it, create it first, or say why not.
    fn choose_generic(
        &mut self,
        ctx: &egui::Context,
        engine: &Engine,
        candidate: &GeneratorCandidate,
    ) {
        self.start.notice = None;
        if let Some(reason) = candidate.refusal() {
            self.start.notice = Some(reason);
            return;
        }
        match (&candidate.standing, candidate.component()) {
            (Standing::Held { .. }, Some(component)) => self.open(component.id, engine),
            // An older version made it: the form says what making it
            // again does.
            (Standing::Update { .. }, _) => {
                let query = self.start.query.clone();
                self.gallery
                    .open_on(&MakeRequest::of_candidate(candidate), query, false);
            }
            _ => {
                if self.start.making.is_some() {
                    return;
                }
                self.start.making = generators::make(
                    ctx,
                    engine,
                    MakeRequest::of_candidate(candidate),
                    generators::Into::Part(GeneratorScope::Component),
                );
                if self.start.making.is_none() {
                    self.start.notice = Some("The part could not be made: no worker thread".into());
                }
            }
        }
    }

    /// The part being made for this page.
    pub fn making(&self) -> Option<&Making> {
        self.start.making.as_ref()
    }

    /// A generic part made off the UI thread: send its command, or say why
    /// it was not made.
    fn settle_making(&mut self, ctx: &egui::Context, engine: &Engine) {
        let Some(done) = self
            .start
            .making
            .as_mut()
            .and_then(|making| making.poll(engine))
        else {
            return;
        };
        self.start.making = None;
        match done {
            Ok(operation) => {
                refusal::mark(ctx, Origin::Dialog(egui::Id::unique(START_CREATE)));
                self.start.sent =
                    Some((engine.revision(), generators::published_components(engine)));
                self.start.outgoing = Some(operation);
            }
            Err(why) => self.start.notice = Some(why),
        }
    }

    /// The answer to a create sent from this page; `true` when it opened the
    /// part, so the page is not drawn.
    fn settle_create(&mut self, ctx: &egui::Context, engine: &Engine) -> bool {
        let Some((revision, before)) = &self.start.sent else {
            return false;
        };
        if let Some(why) = refusal::claim(ctx, Origin::Dialog(egui::Id::unique(START_CREATE))) {
            self.start.sent = None;
            self.start.notice = Some(why);
        } else if !engine.still_at(*revision) {
            let created = generators::new_component(engine, before);
            self.start.sent = None;
            if let Some(component) = created {
                self.open(component.id, engine);
                return true;
            }
        }
        false
    }

    /// Tests: start a new component from a sample `template` in new
    /// lineages; it opens once the app has created it. People start one
    /// from the New-from-template gallery.
    #[cfg(test)]
    pub(super) fn create_new(&mut self, template: Template) {
        self.identity.expect_new = true;
        self.request = Some(Request::Create(template));
    }

    /// The search field and its results; what a click chose.
    fn start_search(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Chosen> {
        let focus = std::mem::take(&mut self.start.focus);
        kit::search_field(
            ui,
            egui::Id::unique("component-start-search"),
            &mut self.start.query,
            "Search: name, 10k, pkg:0603…",
            false,
            focus,
            MAX_QUERY,
        );
        let limit = if self.start.all { ALL } else { SHOWN };
        let key = (
            self.start.query.clone(),
            engine.revision(),
            self.identity.context.0,
            limit,
        );
        if self.start.results.as_ref().is_none_or(|(k, _)| *k != key) {
            let context = &self.identity.context.1;
            let answer = search(engine, &self.start.query, limit, context);
            self.start.generic = generators::find_generic(engine, &self.shelf, &self.start.query);
            self.start.presets =
                generators::find_presets(engine, &self.shelf, &self.start.query, limit);
            generators::drop_covered(&mut self.start.presets, &self.start.generic);
            self.start.notice = None;
            // A text this grammar reads need not be one the search can. A
            // part the project holds lists once, as that part.
            let generic = &self.start.generic;
            let held = |entry: &CatalogEntry| {
                entry.source == Source::Project
                    && generic
                        .iter()
                        .any(|c| c.component().is_some_and(|r| r.id == entry.lineage))
            };
            let answer = match answer {
                Ok((mut entries, total)) => {
                    let before = entries.len();
                    entries.retain(|e| !held(e));
                    let total = total.saturating_sub(before - entries.len());
                    Ok((entries, total))
                }
                Err(_) if !generic.is_empty() => Ok((Vec::new(), 0)),
                Err(error) => Err(error),
            };
            self.start.results = Some((key, answer));
        }
        let mut open = None;
        let mut show_all = false;
        let names = |entry: &CatalogEntry| match entry.source {
            Source::Project => "This project".to_owned(),
            Source::Library(library) | Source::Online(library) => {
                self.identity.library_name(library)
            }
        };
        if let Some(notice) = &self.start.notice {
            kit::search_message(ui, notice, true);
        }
        match &self.start.results {
            Some((_, Ok((entries, total)))) => {
                let (presets, more) = (&self.start.presets.hits, &self.start.presets.more);
                let generic = &self.start.generic;
                let query = &self.start.query;
                let held = generic.iter().filter(|c| c.component().is_some());
                let held = held.count();
                let mut generic_row =
                    |ui: &mut Ui, (i, candidate): (usize, &GeneratorCandidate)| {
                        let id = egui::Id::unique("component-start-generic").with(i);
                        if generator_gallery::generic_row(ui, id, candidate, query, false).clicked()
                        {
                            open = Some(Chosen::Generic(Box::new(candidate.clone())));
                        }
                    };
                if !entries.is_empty() || held > 0 || (generic.is_empty() && presets.is_empty()) {
                    kit::search_heading(ui, "Components", *total + held);
                }
                if entries.is_empty() && presets.is_empty() && generic.is_empty() {
                    kit::search_message(ui, "Nothing matches; try fewer words", false);
                }
                generic
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.component().is_some())
                    .for_each(|row| generic_row(ui, row));
                let mut own: Vec<&CatalogEntry> = Vec::with_capacity(entries.len());
                own.extend(entries.iter().filter(|e| e.source == Source::Project));
                let others: Vec<&CatalogEntry> = entries
                    .iter()
                    .filter(|e| e.source != Source::Project)
                    .collect();
                let mut chosen_entry = None;
                let mut entry_row = |ui: &mut Ui, entry: &CatalogEntry| {
                    let revision = entry
                        .revision
                        .map_or_else(|| "draft only".to_owned(), |r| r.to_string());
                    let draft = if entry.draft { " · draft" } else { "" };
                    let detail = format!("{} · {revision}{draft}", names(entry));
                    let row = kit::SearchRow {
                        icon: "component",
                        label: &entry.name,
                        query: &self.start.query,
                        detail: &detail,
                        badges: &[],
                        highlighted: false,
                    };
                    let id = egui::Id::unique(("component-start-hit", entry.key()));
                    if kit::search_row(ui, id, &row).clicked() {
                        chosen_entry = subject_of(entry).map(Chosen::Subject);
                    }
                };
                own.iter().for_each(|entry| entry_row(ui, entry));
                if generic.len() > held {
                    kit::search_heading(ui, "Generic parts", generic.len() - held);
                }
                generic
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.component().is_none())
                    .for_each(|row| generic_row(ui, row));
                if !presets.is_empty() {
                    let count = presets.len() + more;
                    kit::search_heading(ui, generator_gallery::SEARCH_HEADING, count);
                }
                for (i, hit) in presets.iter().enumerate() {
                    let id = egui::Id::unique("component-start-preset").with(i);
                    let query = &self.start.query;
                    if generator_gallery::preset_row(ui, id, hit, query, false).clicked() {
                        open = Some(Chosen::Preset(Box::new(hit.clone())));
                    }
                }
                if *more > 0 {
                    if self.start.all {
                        kit::note(ui, &format!("{more} more: narrow the search"));
                    } else if kit::summary_row(
                        ui,
                        &format!("{} of {}", presets.len(), presets.len() + more),
                        Some("Show all \u{203a}"),
                    ) {
                        show_all = true;
                    }
                }
                others.iter().for_each(|entry| entry_row(ui, entry));
                if *total > entries.len()
                    && kit::summary_row(
                        ui,
                        &format!("{} of {total}", entries.len()),
                        Some("Show all \u{203a}"),
                    )
                {
                    show_all = true;
                }
                open = open.or(chosen_entry);
            }
            Some((_, Err(error))) => kit::search_message(ui, error, true),
            None => {}
        }
        if show_all {
            self.start.all = true;
        }
        open
    }

    /// Recent subjects, newest first.
    fn start_recents(&mut self, ui: &mut Ui, engine: &Engine) -> Option<Subject> {
        let recents = self.identity.recents();
        if recents.is_empty() {
            return None;
        }
        let rows: Vec<(Subject, String)> = recents
            .iter()
            .take(6)
            .map(|s| (s.clone(), self.subject_name(s, engine)))
            .collect();
        let t = Tokens::get();
        ui.add_space(t.space_16);
        kit::search_heading(ui, "Recent", rows.len());
        let mut open = None;
        for (subject, name) in rows {
            let detail = match &subject {
                Subject::Project(_) => "This project".to_owned(),
                Subject::Folder(pick) => format!("read-only · {}", pick.revision),
            };
            let row = kit::SearchRow {
                icon: "component",
                label: &name,
                query: "",
                detail: &detail,
                badges: &[],
                highlighted: false,
            };
            let id = egui::Id::unique(("component-start-recent", format!("{subject:?}")));
            if kit::search_row(ui, id, &row).clicked() {
                open = Some(subject);
            }
        }
        open
    }
}

/// New from generator… (the one searchable gallery of every generator's
/// presets and values), Blank component (empty drafts, which open:
/// `request` is set), Create from datasheet… (opens the assistant's chat on
/// the datasheet workflow's card: `datasheet` is set), and Import pinout….
fn start_new(ui: &mut Ui, datasheet: &mut bool, request: &mut Option<Request>) -> bool {
    kit::search_heading(ui, "New", 4);
    let mut chosen = false;
    ui.horizontal_wrapped(|ui| {
        chosen = ui_kit::button(ui, "New from generator…", Button::Normal)
            .on_hover_text("Make a part with a generator: chip, SOIC, QFN, SOT, BGA, header, module…")
            .clicked();
        if ui_kit::button(ui, "Blank component", Button::Normal)
            .on_hover_text("Start without a generator: add terminals, then draw the symbol and footprint")
            .clicked()
        {
            *request = Some(Request::Blank);
        }
        if ui_kit::button(ui, "Create from datasheet…", Button::Normal)
            .on_hover_text("Draft a part from its datasheets in the assistant, with the model set up in Settings › AI")
            .clicked()
        {
            *datasheet = true;
        }
        ui.add_enabled_ui(false, |ui| {
            ui_kit::button(ui, "Import pinout…", Button::Normal)
        })
        .inner
        .on_disabled_hover_text("Pinout import runs from the CLI or an agent for now");
    });
    chosen
}

/// What opening a catalog entry shows: a project lineage (a Part opens its
/// component), or a folder item read-only.
fn subject_of(entry: &CatalogEntry) -> Option<Subject> {
    match entry.source {
        Source::Project => match entry.kind {
            DefinitionKind::Component => Some(Subject::Project(entry.lineage)),
            DefinitionKind::Part => entry.implements.map(|c| Subject::Project(c.id)),
            _ => None,
        },
        Source::Library(_) | Source::Online(_) => FolderPick::of(entry).map(Subject::Folder),
    }
}

/// `library.search` with drafts listed, as the catalog shows them, one row
/// per component: a project part opens the component it implements, so a
/// part whose component is listed too is left out ([`one_per_component`]).
fn search(
    engine: &Engine,
    query: &str,
    limit: usize,
    context: &sparksmith_core::catalog::CatalogContext,
) -> Answer {
    match engine.query_with(
        Query::Search {
            query: query.to_owned(),
            // Every row "Show all" lists, so the count is of what is shown.
            limit: Some(limit.max(ALL)),
            include_drafts: true,
            filters: Vec::new(),
            natural_language: false,
        },
        context,
    ) {
        Ok(QueryResult::Search(report)) => {
            let mut entries: Vec<CatalogEntry> =
                report.results.into_iter().map(|h| h.entry).collect();
            let before = entries.len();
            one_per_component(&mut entries);
            let total = report.total.saturating_sub(before - entries.len());
            entries.truncate(limit);
            Ok((entries, total))
        }
        Ok(_) => Err("library.search returned an unexpected report".into()),
        Err(error) => Err(error.to_string()),
    }
}

/// Leave out each project part whose component is listed as well: both
/// open the same component (demo run 2, finding 8).
fn one_per_component(entries: &mut Vec<CatalogEntry>) {
    let components: std::collections::BTreeSet<DefinitionId> = entries
        .iter()
        .filter(|e| e.source == Source::Project && e.kind == DefinitionKind::Component)
        .map(|e| e.lineage)
        .collect();
    entries.retain(|e| {
        !(e.source == Source::Project
            && e.kind == DefinitionKind::Part
            && e.implements.is_some_and(|c| components.contains(&c.id)))
    });
}

#[cfg(test)]
mod generic_tests {
    use super::*;
    use crate::kit::text::tests::Screen;
    use egui::vec2;
    use sparksmith_core::Evaluators;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn apply(engine: &mut Engine, operation: Operation) -> TestResult {
        engine.apply_hosted(
            engine.revision(),
            operation,
            Evaluators {
                footprint: Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                board: None,
            },
        )?;
        Ok(())
    }

    /// Open lists the generic part; choosing it makes it with its
    /// generator (off the UI thread) and opens it with no form, and the
    /// same text then opens that part.
    #[test]
    fn open_makes_the_part_and_opens_it() -> TestResult {
        let mut engine = Engine::profiled()?;
        engine.set_generators(sparksmith_automation::session::generators::fixture_runtime());
        let mut editor = PartEditor::default();
        editor.set_shelf(&generators::test_shelf());
        let screen = Screen::new(vec2(1000.0, 700.0));
        editor.start.query = "header 1x4".to_owned();
        let drawn = screen.run(vec![], |ui| {
            editor.canvas(ui, &engine);
        });
        screen.picture("open-page-generic", &drawn, 1.0)?;
        assert_eq!(editor.start.generic.len(), 1);
        assert!(
            !editor
                .start
                .presets
                .hits
                .iter()
                .any(|h| h.name == "Pin header 1×4 2.54 mm"),
            "the preset is the same part: listed once"
        );

        let candidate = editor.start.generic[0].clone();
        editor.choose_generic(&screen.ctx, &engine, &candidate);
        let making = editor.start.making.as_mut().ok_or("being made")?;
        let operation = generators::wait(making, &engine)?;
        editor.start.making = None;
        assert!(matches!(
            operation,
            Operation::Library(sparksmith_core::LibraryCommand::Generate(_))
        ));
        editor.start.sent = Some((engine.revision(), generators::published_components(&engine)));
        apply(&mut engine, operation)?;
        screen.run(vec![], |ui| {
            editor.canvas(ui, &engine);
        });
        let component = engine
            .project()
            .library
            .latest_components()
            .first()
            .map(|c| c.id)
            .ok_or("published")?;
        assert_eq!(editor.lineage, Some(component), "it opened");

        let mut again = PartEditor::default();
        again.set_shelf(&generators::test_shelf());
        again.start.query = "header 1x4".to_owned();
        screen.run(vec![], |ui| {
            again.canvas(ui, &engine);
        });
        let found = again.start.generic.first().cloned().ok_or("the part")?;
        assert_eq!(found.component().map(|c| c.id), Some(component));
        again.choose_generic(&screen.ctx, &engine, &found);
        assert!(again.start.making.is_none(), "nothing to make");
        assert_eq!(again.lineage, Some(component));
        Ok(())
    }

    /// Blank component on the start page asks for one, with nothing made by
    /// the page itself.
    #[test]
    fn the_start_page_offers_a_blank_component() -> TestResult {
        let engine = Engine::default();
        let mut editor = PartEditor::default();
        let screen = Screen::new(vec2(1000.0, 700.0));
        fn label(shape: &egui::Shape, out: &mut Option<egui::Pos2>) {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == "Blank component" => {
                    *out = Some(t.pos + t.galley.size() * 0.5);
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| label(s, out)),
                _ => {}
            }
        }
        let mut at = None;
        // The first frame only measures the page.
        for _ in 0..2 {
            let drawn = screen.run(vec![], |ui| {
                editor.canvas(ui, &engine);
            });
            for shape in &drawn.shapes {
                label(&shape.shape, &mut at);
            }
        }
        let at = at.ok_or("the button")?;
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        screen.run(
            vec![egui::Event::PointerMoved(at), button(true), button(false)],
            |ui| {
                editor.canvas(ui, &engine);
            },
        );
        assert_eq!(editor.take_request(), Some(Request::Blank));
        Ok(())
    }

    /// A refused part says why on the page and makes nothing.
    #[test]
    fn open_says_why_a_part_is_refused() -> TestResult {
        let engine = Engine::default();
        let mut editor = PartEditor::default();
        editor.set_shelf(&generators::test_shelf());
        let screen = Screen::new(vec2(1000.0, 700.0));
        editor.start.query = "resistor 0604".to_owned();
        screen.run(vec![], |ui| {
            editor.canvas(ui, &engine);
        });
        let candidate = editor.start.generic.first().cloned().ok_or("the row")?;
        editor.choose_generic(&screen.ctx, &engine, &candidate);
        assert!(editor.start.making.is_none());
        assert!(
            editor
                .start
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("0604"))
        );
        assert_eq!(editor.lineage, None);
        Ok(())
    }
}
