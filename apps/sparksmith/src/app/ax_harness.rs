//! The whole app, headless, driven through its accessibility tree.
//!
//! Each frame turns AccessKit on and keeps the tree egui hands the
//! platform. A test finds a widget by its role and accessible name, as a
//! screen reader or the VM driver does, and clicks it with real pointer
//! events at the centre of its bounds, so hit testing, layering and
//! enablement all take part. Keys and text go in as the window would send
//! them. No window, GPU or file dialog is involved.
use super::*;
use crate::commands::Registry;
use egui::accesskit::{NodeId, Role, Toggled, TreeUpdate};
use sparksmith_ui::fonts;
use std::collections::HashMap;

pub(crate) type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

/// The window size of every harness frame, in points.
pub(crate) const WINDOW: egui::Vec2 = egui::vec2(1380.0, 900.0);

/// Input time between frames: a click's press and release stay within
/// egui's click time, and separate clicks are never a double-click.
const FRAME_SECONDS: f64 = 0.25;

/// The outer bound of [`Ax::until`], in real time. A wait ends on its
/// condition, or as soon as the run it waits on has ended without it; this
/// bound only stops a test that hangs. A plugin run's steps each take a
/// frame of the whole app (its engine calls are lent to the UI thread), so
/// on a loaded machine a run takes minutes: the bound is far above that.
pub(crate) const PATIENCE: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// Frames [`Ax::until`] still draws after the run it waited on ended, so
/// what the run sent last is drawn before the wait gives up on it.
const AFTER_THE_RUN: usize = 120;

/// Frames [`Ax::click`] follows a widget that is still moving.
const MOVES: usize = 8;

/// One node of the last frame's accessibility tree.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub role: Role,
    /// The accessible name: the node's label, a label's text, or the name
    /// of the node it is labelled by.
    pub name: String,
    pub rect: egui::Rect,
    pub disabled: bool,
    pub toggled: Option<bool>,
}

impl Node {
    pub(crate) fn center(&self) -> egui::Pos2 {
        self.rect.center()
    }
}

/// The app and the frames it is driven through.
pub(crate) struct Ax {
    pub app: App,
    pub ctx: egui::Context,
    pub dir: tempfile::TempDir,
    frame: eframe::Frame,
    time: f64,
    /// The window size, [`WINDOW`] unless a test sets another.
    pub window: egui::Vec2,
    /// The last frame's nodes, in tree order.
    nodes: Vec<Node>,
    /// The texts the last frame painted, whole (a cut text's full text).
    pub texts: Vec<String>,
    /// Each painted text with the part of it its clip leaves visible.
    pub seen: Vec<(String, egui::Rect)>,
    /// Every text a frame handed to the platform's clipboard, oldest first.
    pub copied: Vec<String>,
    /// Files the next frame drops on the window.
    dropped: Vec<egui::DroppedFileHandle>,
    /// The system's light or dark theme the window follows; `None`: as
    /// egui starts (dark).
    pub theme: Option<egui::Theme>,
    /// Every texture the frames uploaded, and the last frame, for
    /// [`Ax::picture`].
    atlas: crate::kit::text::tests::Atlas,
    last: Option<egui::FullOutput>,
}

impl Ax {
    /// The demo project on `workspace`, saved as a project file in a
    /// temporary folder, settled for a few frames.
    pub(crate) fn new(workspace: Workspace) -> Fallible<Self> {
        Self::with_engine(Engine::demo()?, workspace)
    }

    pub(crate) fn with_engine(engine: Engine, workspace: Workspace) -> Fallible<Self> {
        Self::with_sources(engine, workspace, LibrarySources::new(None))
    }

    /// [`Ax::with_engine`] with the user settings and sources `sources`.
    pub(crate) fn with_sources(
        engine: Engine,
        workspace: Workspace,
        sources: LibrarySources,
    ) -> Fallible<Self> {
        Self::in_dir(tempfile::tempdir()?, engine, workspace, sources)
    }

    /// [`Ax::with_sources`] in `dir`, which is also the recovery folder:
    /// what earlier sessions left there is offered at startup.
    pub(crate) fn in_dir(
        dir: tempfile::TempDir,
        engine: Engine,
        workspace: Workspace,
        sources: LibrarySources,
    ) -> Fallible<Self> {
        // The window installs its own generator runtime (`App::with_parts`,
        // GeneratorWait): calls are held while their module runs, as people
        // get it; under test over an isolated pool.
        // The icons the window installs at startup (`App::new`), once per
        // process; without them a test's frames draw none.
        sparksmith_ui::icon_svg::install();
        // The lists' keys too: without them a test's lists take no key, or
        // take them only when an earlier test of the process installed
        // them.
        crate::kit::list::install();
        let ctx = egui::Context::default();
        fonts::setup_bundled_fonts(&ctx);
        let mut files = FileUi::with_directory(
            &ctx,
            rfd::AsyncFileDialog::new(),
            &engine,
            dir.path().to_path_buf(),
        );
        files.adopt(
            &engine,
            Some(dir.path().join("board.sparksmith")),
            None,
            false,
        )?;
        let mut app = App::with_parts(
            &ctx,
            viewport::Viewport::detached(),
            Parts {
                engine,
                files,
                sources,
                registry: Arc::new(Registry::standard()),
                keymap_problems: Vec::new(),
                messages: Messages::default(),
                browser_width: chrome::BROWSER_WIDTH,
                #[cfg(target_os = "macos")]
                native_menu: None,
            },
        );
        app.workspace = workspace;
        // Settings › AI reads and writes here, never the person's config.
        app.settings_window.ai = settings_ai::AiPage::at(dir.path().join("config"));
        // Plugin runs are kept here, never in the person's data folder.
        app.assistant.data_dir = Some(dir.path().join("data"));
        // The shipped workflows only, never the person's own; documents are
        // copied into the test's folder.
        app.workflow_cards = crate::workflow_cards::WorkflowCards::with(
            crate::workflow_cards::tests::shipped(),
            Some(dir.path().join("conversation")),
        );
        crate::keys::publish(&ctx, &app.registry);
        let mut ax = Self {
            app,
            ctx,
            dir,
            frame: eframe::Frame::_new_kittest(),
            time: 0.0,
            window: WINDOW,
            nodes: Vec::new(),
            texts: Vec::new(),
            seen: Vec::new(),
            copied: Vec::new(),
            dropped: Vec::new(),
            theme: None,
            atlas: Default::default(),
            last: None,
        };
        ax.settle();
        Ok(ax)
    }

    /// The project file the app saves to.
    pub(crate) fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("board.sparksmith")
    }

    /// One frame with `events`; keeps its accessibility tree.
    pub(crate) fn frame(&mut self, events: Vec<egui::Event>) {
        // Far enough apart that two clicks are never a double-click.
        self.time += FRAME_SECONDS;
        self.ctx.enable_accesskit();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.window)),
            time: Some(self.time),
            events,
            dropped_files: std::mem::take(&mut self.dropped),
            system_theme: self.theme,
            ..Default::default()
        };
        let Self {
            app,
            ctx,
            frame,
            atlas,
            ..
        } = self;
        let mut out = crate::test_frame::run_keeping(
            ctx,
            input,
            |ui| eframe::App::ui(app, ui, frame),
            |uploads| atlas.take(uploads),
        );
        let painted = crate::kit::text::tests::painted(&out);
        self.seen = painted
            .iter()
            .map(|(text, rect, _, clip)| (text.clone(), rect.intersect(*clip)))
            .filter(|(_, rect)| rect.is_positive())
            .collect();
        self.texts = painted.into_iter().map(|(text, ..)| text).collect();
        self.copied
            .extend(out.platform_output.commands.iter().filter_map(|c| match c {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            }));
        if let Some(update) = out.platform_output.accesskit_update.take() {
            self.nodes = nodes(&update);
        }
        self.last = Some(out);
    }

    /// Input that came while one frame ran long: all of it at the window's
    /// next frame, through the app's input hook.
    pub(crate) fn late(&mut self, events: Vec<egui::Event>) {
        let mut raw = egui::RawInput {
            events,
            ..Default::default()
        };
        loop {
            eframe::App::raw_input_hook(&mut self.app, &self.ctx, &mut raw);
            self.frame(std::mem::take(&mut raw.events));
            if !self.app.steps.more() {
                break;
            }
        }
    }

    /// Drop `files` on the window in one frame.
    pub(crate) fn drop_files(&mut self, files: Vec<egui::DroppedFileHandle>) {
        self.dropped = files;
        self.frame(vec![]);
    }

    /// Frames until animations and deferred work have had their turn.
    pub(crate) fn settle(&mut self) {
        for _ in 0..6 {
            self.frame(vec![]);
        }
    }

    /// With `SPARKSMITH_TEXT_PICTURES=<dir>`, the last frame as
    /// `<name>.png` there (the window at one pixel per point; a canvas
    /// drawn by the GPU is left empty).
    pub(crate) fn picture(&self, name: &str) -> Fallible {
        let (Some(dir), Some(out)) = (std::env::var_os("SPARKSMITH_TEXT_PICTURES"), &self.last)
        else {
            return Ok(());
        };
        let png = self.atlas.png(&self.ctx, out, self.window, 1.0)?;
        std::fs::write(std::path::Path::new(&dir).join(format!("{name}.png")), png)?;
        Ok(())
    }

    /// The tree as text, one node per line, for failure messages.
    pub(crate) fn dump(&self) -> String {
        self.nodes
            .iter()
            .filter(|n| !n.name.is_empty())
            .map(|n| {
                format!(
                    "{:?} {:?} @{:.0},{:.0}{}",
                    n.role,
                    n.name,
                    n.rect.center().x,
                    n.rect.center().y,
                    if n.disabled { " (disabled)" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Every node of `role` named exactly `name`.
    pub(crate) fn all(&self, role: Role, name: &str) -> Vec<&Node> {
        self.nodes
            .iter()
            .filter(|n| n.role == role && n.name == name)
            .collect()
    }

    /// Whether a node of `role` named `name` is shown.
    pub(crate) fn has(&self, role: Role, name: &str) -> bool {
        !self.all(role, name).is_empty()
    }

    /// The one node of `role` named `name`; an error lists the tree.
    pub(crate) fn find(&self, role: Role, name: &str) -> Fallible<Node> {
        match self.all(role, name).as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!("no {role:?} named {name:?} in:\n{}", self.dump()).into()),
            many => Err(format!("{} {role:?}s named {name:?}", many.len()).into()),
        }
    }

    /// Every node of `role` whose name starts with `prefix`.
    pub(crate) fn all_prefix(&self, role: Role, prefix: &str) -> Vec<&Node> {
        self.nodes
            .iter()
            .filter(|n| n.role == role && n.name.starts_with(prefix))
            .collect()
    }

    /// The first node of `role` whose name starts with `prefix`.
    pub(crate) fn find_prefix(&self, role: Role, prefix: &str) -> Fallible<Node> {
        self.nodes
            .iter()
            .find(|n| n.role == role && n.name.starts_with(prefix))
            .cloned()
            .ok_or_else(|| format!("no {role:?} named {prefix:?}… in:\n{}", self.dump()).into())
    }

    /// Move the pointer to `at` for a frame, so the widget there is hovered.
    pub(crate) fn hover(&mut self, at: egui::Pos2) {
        self.frame(vec![egui::Event::PointerMoved(at)]);
    }

    /// A press and a release of `button` at `at`, with `modifiers`, each
    /// in its own frame after the pointer moved there.
    pub(crate) fn click_at_with(
        &mut self,
        at: egui::Pos2,
        button: egui::PointerButton,
        modifiers: egui::Modifiers,
    ) {
        self.hover(at);
        self.press_release(at, button, modifiers);
    }

    /// The press and release of [`Ax::click_at_with`], the pointer already
    /// at `at`.
    fn press_release(
        &mut self,
        at: egui::Pos2,
        button: egui::PointerButton,
        modifiers: egui::Modifiers,
    ) {
        for pressed in [true, false] {
            self.frame(vec![egui::Event::PointerButton {
                pos: at,
                button,
                pressed,
                modifiers,
            }]);
        }
        // What the click opened (a menu, a review) is laid out and shown.
        self.frame(vec![]);
        self.frame(vec![]);
    }

    /// A primary-button drag from `from` to `to`: press, ten moves, release,
    /// each in its own frame.
    pub(crate) fn drag(&mut self, from: egui::Pos2, to: egui::Pos2) {
        let primary = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        self.hover(from);
        self.frame(vec![primary(from, true)]);
        for step in 1..=10u8 {
            self.frame(vec![egui::Event::PointerMoved(
                from.lerp(to, f32::from(step) / 10.0),
            )]);
        }
        self.frame(vec![primary(to, false)]);
        self.frame(vec![]);
    }

    pub(crate) fn click_at(&mut self, at: egui::Pos2) {
        self.click_at_with(at, egui::PointerButton::Primary, egui::Modifiers::NONE);
    }

    pub(crate) fn right_click_at(&mut self, at: egui::Pos2) {
        self.click_at_with(at, egui::PointerButton::Secondary, egui::Modifiers::NONE);
    }

    /// Click the one enabled node of `role` named `name`, where it is when
    /// the press goes in: content that just arrived can still move it (a
    /// list kept at its bottom scrolls a frame after it grows), so the
    /// pointer follows it until it stays put.
    pub(crate) fn click(&mut self, role: Role, name: &str) -> Fallible {
        let mut node = self.find(role, name)?;
        for _ in 0..MOVES {
            self.hover(node.center());
            let now = self.find(role, name)?;
            let still = now.rect == node.rect;
            node = now;
            if still {
                break;
            }
        }
        if node.disabled {
            return Err(format!("{role:?} {name:?} is disabled").into());
        }
        self.press_release(
            node.center(),
            egui::PointerButton::Primary,
            egui::Modifiers::NONE,
        );
        Ok(())
    }

    /// Click the button named `name`.
    pub(crate) fn button(&mut self, name: &str) -> Fallible {
        self.click(Role::Button, name)
    }

    /// Press the chat's button `name` as a person would: scroll the
    /// transcript with the wheel until the button shows whole in it, then
    /// click it. A waiting item comes into view at its top, so a tall
    /// one's buttons start below the transcript.
    pub(crate) fn chat_button(&mut self, name: &str) -> Fallible {
        self.chat_click(Role::Button, name)
    }

    /// [`Ax::chat_button`] for any node of the chat: a step's disclosure,
    /// a link.
    pub(crate) fn chat_click(&mut self, role: Role, name: &str) -> Fallible {
        for _ in 0..60 {
            let shown = self.app.assistant.transcript_rect;
            let button = self.find(role, name)?;
            if shown.contains_rect(button.rect) {
                self.click_at(button.center());
                return Ok(());
            }
            let dy = if button.rect.bottom() > shown.bottom() {
                -60.0
            } else {
                60.0
            };
            self.hover(shown.center());
            self.frame(vec![egui::Event::MouseWheel {
                source: egui::MouseWheelSource::Unknown,
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, dy),
                modifiers: egui::Modifiers::NONE,
                phase: egui::TouchPhase::Move,
            }]);
            self.settle();
        }
        let shown = self.app.assistant.transcript_rect;
        let last = self.find(role, name).ok().map(|b| b.rect);
        Err(
            format!("{name} does not come into the chat's view (shown={shown:?}, rect={last:?})")
                .into(),
        )
    }

    /// One key press and release with `modifiers`.
    pub(crate) fn key_with(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
        let event = |pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        self.frame(vec![event(true)]);
        self.frame(vec![event(false)]);
        self.frame(vec![]);
    }

    pub(crate) fn key(&mut self, key: egui::Key) {
        self.key_with(key, egui::Modifiers::NONE);
    }

    pub(crate) fn command_key(&mut self, key: egui::Key) {
        self.key_with(key, egui::Modifiers::COMMAND);
    }

    /// Text typed into whatever has the keyboard.
    pub(crate) fn type_text(&mut self, text: &str) {
        self.frame(vec![egui::Event::Text(text.into())]);
    }

    /// Frames until `done`. Background work (a run's steps, a model
    /// thread, a reader) goes at the machine's pace, so the wait is for the
    /// condition, not a time: it gives up early only when a run it saw
    /// going has ended without it (after [`AFTER_THE_RUN`] frames to draw
    /// what the run sent), and otherwise only at [`PATIENCE`], the bound
    /// for a hung test. Either error names `what` and the chat's state.
    pub(crate) fn until(&mut self, what: &str, mut done: impl FnMut(&Self) -> bool) -> Fallible {
        let started = std::time::Instant::now();
        let mut saw_run = false;
        let mut after_run = 0;
        loop {
            self.frame(vec![]);
            if done(self) {
                return Ok(());
            }
            if self.app.assistant.run.is_some() {
                saw_run = true;
                after_run = 0;
            } else if saw_run {
                after_run += 1;
                if after_run > AFTER_THE_RUN {
                    return Err(format!(
                        "{what} did not happen: the run ended without it; the chat is {:?}",
                        self.app.assistant.conversation.state
                    )
                    .into());
                }
            }
            if started.elapsed() > PATIENCE {
                return Err(format!(
                    "{what} did not happen in {} minutes, the bound for a hung test; the chat is {:?}, {}",
                    PATIENCE.as_secs() / 60,
                    self.app.assistant.conversation.state,
                    if self.app.assistant.run.is_some() {
                        "its run still going"
                    } else {
                        "no run going"
                    }
                )
                .into());
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

/// The nodes of `update` in tree order, each with its accessible name.
pub(crate) fn nodes(update: &TreeUpdate) -> Vec<Node> {
    let index: HashMap<NodeId, usize> = update
        .nodes
        .iter()
        .enumerate()
        .map(|(i, (id, _))| (*id, i))
        .collect();
    let own = |node: &egui::accesskit::Node| -> Option<String> {
        node.label()
            .or_else(|| (node.role() == Role::Label).then(|| node.value()).flatten())
            .map(str::to_owned)
    };
    let name = |node: &egui::accesskit::Node| -> String {
        own(node)
            .or_else(|| {
                let names: Vec<String> = node
                    .labelled_by()
                    .iter()
                    .filter_map(|id| index.get(id))
                    .filter_map(|i| own(&update.nodes[*i].1))
                    .collect();
                (!names.is_empty()).then(|| names.join(" "))
            })
            .unwrap_or_default()
    };
    // Tree order, from the root down.
    let mut order = Vec::new();
    let root = update.tree.as_ref().map(|t| t.root);
    let mut stack: Vec<NodeId> = root.into_iter().collect();
    while let Some(id) = stack.pop() {
        let Some(&i) = index.get(&id) else { continue };
        order.push(i);
        stack.extend(update.nodes[i].1.children().iter().rev().copied());
    }
    order
        .into_iter()
        .map(|i| {
            let node = &update.nodes[i].1;
            let rect = node.bounds().map_or(egui::Rect::NOTHING, |b| {
                egui::Rect::from_min_max(
                    egui::pos2(b.x0 as f32, b.y0 as f32),
                    egui::pos2(b.x1 as f32, b.y1 as f32),
                )
            });
            Node {
                role: node.role(),
                name: name(node),
                rect,
                disabled: node.is_disabled(),
                toggled: node.toggled().map(|t| t == Toggled::True),
            }
        })
        .collect()
}
