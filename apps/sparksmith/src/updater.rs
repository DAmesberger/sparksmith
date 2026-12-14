//! Updates in the window (help topic `guide/updates`): the check at each
//! start and once a day, Help › Check for updates…, the Update pill in the
//! application bar, the Update window, and Settings › Updates.
//!
//! The check and the in-place update are `sparksmith-update`'s; this module
//! runs them off the window thread, keeps their bookkeeping in the user's
//! settings, and restarts through the same unsaved-work question as Quit
//! ([`Updater::restart`]): the app asks for the close, and starts the new
//! program as it exits ([`Updater::take_launch`]).

use crate::kit;
use sparksmith_io::settings::UpdateSettings;
use sparksmith_ui::chat_cards::{ChipTone, StepState, chip};
use sparksmith_ui::theme::{self, Tokens};
use sparksmith_ui::ui_kit::{
    self, Button, StageSegment, stage_progress_bar_with_states, type_face,
};
use sparksmith_update::install::{self, Outcome, Progress, Shape, Step};
use sparksmith_update::memo::{Memo, unix_now};
use sparksmith_update::net::{self, FetchError};
use sparksmith_update::release::{self, Release};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, TryRecvError};

/// Check now, pressed twice within this many seconds, checks once.
const MANUAL_COOLDOWN_S: f64 = 30.0;

/// The check's state, for the window.
#[derive(Clone, Debug, Default, PartialEq)]
enum Status {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Failed(String),
}

/// What the window asks of the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowAction {
    /// Restart now: close (asking about unsaved work), then start the new
    /// version.
    Restart,
}

type CheckResult = Result<Vec<Release>, FetchError>;
type InstallResult = Result<install::Installed, install::Error>;

/// The update check and Update now, for one window.
#[derive(Default)]
pub struct Updater {
    /// The Update window is open.
    pub open: bool,
    status: Status,
    /// The release this build is offered, as last found.
    release: Option<Release>,
    /// The check in flight, and whether Check now started it.
    check: Option<(Receiver<CheckResult>, bool)>,
    started: bool,
    /// An automatic check has run since the start (until then one is due).
    launch_checked: bool,
    /// `SPARKSMITH_UPDATE_CHECK=0`: no checks at all.
    off: bool,
    /// `SPARKSMITH_UPDATE_FEED`: a folder standing in for GitHub.
    feed: Option<PathBuf>,
    last_manual: f64,
    /// The installation, looked up once.
    shape: Option<Shape>,
    /// Update now in progress.
    job: Option<(Receiver<InstallResult>, Arc<Progress>)>,
    /// The last Update now's result.
    installed: Option<Result<Outcome, String>>,
    /// The installation's lock, kept from Update now until the session
    /// ends: no other window tidies away the old copy this one reads.
    held: Option<sparksmith_update::lock::Lock>,
    /// Restart now was pressed: the close is asked for.
    restarting: bool,
}

/// The settings' bookkeeping as the check's memo, and back.
fn memo_of(settings: &UpdateSettings) -> Memo {
    Memo {
        last_check: settings.last_check,
        next_check: settings.next_check,
        rate_limited_until: settings.rate_limited_until,
        skipped: settings.skipped.clone(),
        remind_after: settings.remind_after,
    }
}

fn store(memo: &Memo, settings: &mut UpdateSettings) {
    settings.last_check = memo.last_check;
    settings.next_check = memo.next_check;
    settings.rate_limited_until = memo.rate_limited_until;
    settings.skipped = memo.skipped.clone();
    settings.remind_after = memo.remind_after;
}

impl Updater {
    /// Checks may run: a release build, or a feed for tests.
    pub fn available(&self) -> bool {
        !self.off && (self.feed.is_some() || sparksmith_update::release_build())
    }

    fn net(&self) -> install::Net {
        let (get, download) = match &self.feed {
            Some(dir) => net::files(dir),
            None => net::github(),
        };
        install::Net { get, download }
    }

    fn shape(&mut self) -> &Shape {
        self.shape.get_or_insert_with(|| {
            std::env::current_exe()
                .and_then(|exe| exe.canonicalize())
                .map_or(Shape::Other, |exe| install::detect(&exe))
        })
    }

    /// Per frame: the first frame tidies what an earlier update left and
    /// starts an automatic check; the open app checks again once a day (an
    /// hour after a failure); finished work is collected. True when the
    /// settings changed.
    pub fn tick(&mut self, ctx: &egui::Context, settings: &mut UpdateSettings) -> bool {
        if !self.started {
            self.started = true;
            self.off = std::env::var(sparksmith_update::CHECK_ENV).is_ok_and(|v| v == "0");
            self.feed = std::env::var_os(sparksmith_update::FEED_ENV)
                .filter(|v| !v.is_empty() && sparksmith_update::feed_allowed())
                .map(PathBuf::from);
            if self.available() {
                let shape = self.shape().clone();
                std::thread::spawn(move || {
                    install::clean_up(&shape, sparksmith_update::current_version())
                });
            }
        }
        self.poll_install();
        let before = settings.clone();
        self.poll_check(settings);
        let memo = memo_of(settings);
        if self.check.is_none()
            && self.job.is_none()
            && settings.automatic
            && self.available()
            && memo.due(unix_now(), !self.launch_checked)
        {
            self.launch_checked = true;
            self.start_check(ctx, false);
        }
        *settings != before
    }

    /// Whether this running installation can replace itself in place.
    pub fn updates_in_place(&mut self) -> bool {
        self.shape().updates_in_place()
    }

    /// Whether the Update window is open.
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Close the Update window without cancelling an in-flight download.
    pub fn close(&mut self) {
        self.open = false;
    }

    /// Check now (Help, Settings): the window shows progress and the
    /// result, the daily interval aside, GitHub's limit not.
    pub fn check_now(&mut self, ctx: &egui::Context, settings: &UpdateSettings) {
        self.open = true;
        if self.job.is_some()
            || self.installed.as_ref().is_some_and(Result::is_ok)
            || !self.available()
        {
            return;
        }
        let now = unix_now();
        if let Some((_, manual)) = &mut self.check {
            *manual = true;
            self.last_manual = now;
            return;
        }
        if now - self.last_manual < MANUAL_COOLDOWN_S {
            return;
        }
        let memo = memo_of(settings);
        if memo.rate_limited(now) {
            let wait = (memo.rate_limited_until - now).max(0.0) as u64;
            self.status = Status::Failed(
                FetchError::RateLimited {
                    retry_after_s: wait,
                }
                .to_string(),
            );
            return;
        }
        self.last_manual = now;
        self.start_check(ctx, true);
    }

    fn start_check(&mut self, ctx: &egui::Context, manual: bool) {
        let (send, receive) = std::sync::mpsc::channel();
        let get = self.net().get;
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let result = get(sparksmith_update::RELEASES_API, release::MAX_LIST_BYTES)
                    .and_then(|body| release::parse_list(&body));
                let _ = send.send(result);
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => {
                self.status = Status::Checking;
                self.check = Some((receive, manual));
            }
            Err(error) if manual => self.status = Status::Failed(error.to_string()),
            Err(_) => {}
        }
    }

    fn poll_check(&mut self, settings: &mut UpdateSettings) {
        let Some((receive, manual)) = &self.check else {
            return;
        };
        let manual = *manual;
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(FetchError::Failed("the check stopped".into())),
        };
        self.check = None;
        let mut memo = memo_of(settings);
        memo.checked(unix_now(), &result);
        match result {
            Ok(list) => {
                let offered =
                    release::offered(&list, sparksmith_update::current_version()).cloned();
                self.status = if offered.is_some() {
                    Status::Idle
                } else {
                    Status::UpToDate
                };
                if manual && offered.is_some() {
                    memo.asked();
                }
                if self.job.is_none() {
                    self.release = offered;
                }
            }
            Err(error) => {
                self.status = if manual {
                    Status::Failed(error.to_string())
                } else {
                    Status::Idle
                };
            }
        }
        store(&memo, settings);
    }

    /// The release the pill offers now: newer, not skipped, not put off,
    /// and not installed already (Restart now is in the window then).
    pub fn offered(&self, settings: &UpdateSettings) -> Option<&Release> {
        if matches!(self.installed, Some(Ok(_))) {
            return None;
        }
        let release = self.release.as_ref()?;
        memo_of(settings)
            .offers(release, sparksmith_update::current_version(), unix_now())
            .then_some(release)
    }

    /// The application bar's pill, "Update to 0.1.0-alpha.3", while a
    /// release is offered: it opens and closes the window.
    pub fn pill(&mut self, ui: &mut egui::Ui, settings: &UpdateSettings) {
        let Some(version) = self.offered(settings).map(Release::version_text) else {
            return;
        };
        let label = format!("Update to {version}");
        let response = ui_kit::button(ui, &label, Button::Primary).on_hover_text(format!(
            "{} {version} is available",
            sparksmith_core::product::NAME
        ));
        if response.clicked() {
            self.open = !self.open;
        }
    }

    /// Update now: check again, then download, verify and swap in the
    /// newest release, off the window thread.
    fn start_install(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(release) = self.release.clone() else {
            return;
        };
        let shape = self.shape().clone();
        let net = self.net();
        let progress = Arc::new(Progress::default());
        let shared = Arc::clone(&progress);
        let (send, receive) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("update-install".into())
            .spawn(move || {
                let result = install::run(
                    &release,
                    sparksmith_update::current_version(),
                    &shape,
                    &net,
                    &shared,
                );
                let _ = send.send(result);
                ctx.request_repaint();
            });
        self.installed = None;
        match spawned {
            Ok(_) => self.job = Some((receive, progress)),
            Err(error) => self.installed = Some(Err(error.to_string())),
        }
    }

    fn poll_install(&mut self) {
        let Some((receive, _)) = &self.job else {
            return;
        };
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Err(install::Error::Failed("the update stopped".into()))
            }
        };
        self.job = None;
        self.installed = match result {
            Err(install::Error::Cancelled) => None,
            Err(install::Error::Failed(why)) => Some(Err(why)),
            Ok(installed) => {
                // The running version keeps reading its own library until it
                // restarts, and holds the lock while it does.
                sparksmith_io::shipped::pin_session(&installed.outcome.old_library);
                self.held = Some(installed.lock);
                Some(Ok(installed.outcome))
            }
        };
    }

    /// Restart now was pressed: the app asks for the close. False when
    /// there is nothing installed to restart into.
    pub fn restart(&mut self) -> bool {
        self.restarting = matches!(self.installed, Some(Ok(_)));
        self.restarting
    }

    /// The close was asked for (Restart now) and is still going on.
    pub fn restarting(&self) -> bool {
        self.restarting
    }

    /// The close was cancelled (the person chose Cancel at the
    /// unsaved-work question): no restart; the update stays installed.
    pub fn cancel_restart(&mut self) {
        self.restarting = false;
    }

    /// As the app exits after Restart now: the new program to start.
    pub fn take_launch(&mut self) -> Option<PathBuf> {
        if !std::mem::take(&mut self.restarting) {
            return None;
        }
        match &self.installed {
            Some(Ok(outcome)) => Some(outcome.program.clone()),
            _ => None,
        }
    }

    /// Where Download goes: the package that fits, else the release page.
    fn download_url(&self) -> String {
        let release = self.release.as_ref();
        release
            .and_then(|r| install::asset_name(&r.version_text()).and_then(|n| r.asset(&n)))
            .map(|a| a.url.clone())
            .or_else(|| release.map(|r| r.page.clone()))
            .unwrap_or_else(|| sparksmith_update::RELEASES_PAGE.to_string())
    }

    /// The Update window while open.
    pub fn window(
        &mut self,
        ctx: &egui::Context,
        settings: &mut UpdateSettings,
    ) -> Option<WindowAction> {
        if !self.open {
            return None;
        }
        let mut action = None;
        let mut pressed = None;
        let current = sparksmith_update::current_version();
        let name = sparksmith_core::product::NAME;
        let in_place = self.shape().updates_in_place();
        // Two cards wide: header, changelog, progress rail and actions fit cleanly.
        let closed = ui_kit::Window::new(egui::Id::unique("app-update"), "update", "Updates")
            .cards(2.0)
            .show_body(ctx, |ui| {
                let t = Tokens::get();
                if let Some((_, progress)) = &self.job {
                    let version = self
                        .release
                        .as_ref()
                        .map(Release::version_text)
                        .unwrap_or_default();
                    render_install_progress(ui, name, &version, progress);
                    ui.add_space(t.space_8);
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Cancel", Button::Enabled(true)).clicked() {
                            progress.cancel.store(true, Ordering::Relaxed);
                        }
                    });
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
                match &self.installed {
                    Some(Ok(outcome)) => {
                        render_installed_card(ui, name, outcome);
                        ui.add_space(t.space_8);
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Restart now", Button::Primary).clicked() {
                                pressed = Some("restart");
                            }
                            if ui_kit::button(ui, "Later", Button::Enabled(true)).clicked() {
                                pressed = Some("close");
                            }
                        });
                        return;
                    }
                    Some(Err(error)) => {
                        kit::refusal_wrapped(ui, error);
                        ui.add_space(t.space_8);
                        kit::actions(ui, |ui| {
                            let download_style = if in_place {
                                Button::Enabled(true)
                            } else {
                                Button::Primary
                            };
                            if in_place
                                && self.release.is_some()
                                && ui_kit::button(ui, "Try again", Button::Primary).clicked()
                            {
                                pressed = Some("update");
                            }
                            if ui_kit::button(ui, "Download", download_style).clicked() {
                                pressed = Some("download");
                            }
                        });
                        return;
                    }
                    None => {}
                }
                if !self.available() {
                    kit::note(
                        ui,
                        &format!(
                            "{name} {current} doesn't check for updates: only the packages on the release page do."
                        ),
                    );
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Open the release page", Button::Enabled(true))
                            .clicked()
                        {
                            pressed = Some("page");
                        }
                    });
                    return;
                }
                match (&self.status, self.release.as_ref()) {
                    (Status::Checking, _) => {
                        surface_card(ui, |ui| {
                            ui.label(
                                egui::RichText::new("Checking for updates…")
                                    .font(type_face::semibold(t.font_label))
                                    .color(t.form_ink),
                            );
                            ui.add_space(t.space_6);
                            render_progress_bar(ui, None);
                        });
                        ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    }
                    (Status::Failed(error), _) => {
                        kit::refusal_wrapped(ui, error);
                    }
                    (_, Some(release)) => {
                        if render_release_header(ui, name, current, release) {
                            pressed = Some("github");
                        }
                        ui.add_space(t.space_8);
                        render_changelog_card(ui, release);
                        ui.add_space(t.space_10);
                        kit::actions(ui, |ui| {
                            let download_style = if in_place {
                                Button::Enabled(true)
                            } else {
                                Button::Primary
                            };
                            if in_place
                                && ui_kit::button(ui, "Update now", Button::Primary).clicked()
                            {
                                pressed = Some("update");
                            }
                            if ui_kit::button(ui, "Download", download_style).clicked() {
                                pressed = Some("download");
                            }
                            if ui_kit::button(ui, "Skip this version", Button::Enabled(true))
                                .clicked()
                            {
                                pressed = Some("skip");
                            }
                            if ui_kit::button(ui, "Remind me later", Button::Enabled(true))
                                .clicked()
                            {
                                pressed = Some("later");
                            }
                        });
                        if !in_place {
                            ui.add_space(t.space_4);
                            kit::note(
                                ui,
                                "This copy can't replace itself: Download gets the package to unpack.",
                            );
                        }
                    }
                    (Status::UpToDate, None) => {
                        surface_card(ui, |ui| {
                            ui.horizontal(|ui| {
                                chip(ui, "Up to date", ChipTone::Success);
                                ui.add_space(t.space_4);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{name} is up to date ({current})."
                                    ))
                                    .font(type_face::semibold(t.font_label))
                                    .color(t.form_ink),
                                );
                            });
                        });
                    }
                    (Status::Idle, None) => {
                        kit::note(ui, "No update was found yet.");
                    }
                }
            });
        let mut memo = memo_of(settings);
        match pressed {
            Some("update") => self.start_install(ctx),
            Some("download") => {
                let url = self.download_url();
                if !crate::online_library::open_in_browser(&url) {
                    self.installed =
                        Some(Err(format!("Open {url} in your browser to download it.")));
                }
            }
            Some("github") => {
                let url = self
                    .release
                    .as_ref()
                    .map(|r| r.page.clone())
                    .unwrap_or_else(|| sparksmith_update::RELEASES_PAGE.to_string());
                let _ = crate::online_library::open_in_browser(&url);
            }
            Some("page") => {
                let _ = crate::online_library::open_in_browser(sparksmith_update::RELEASES_PAGE);
            }
            Some("skip") => {
                if let Some(release) = &self.release {
                    memo.skip(release);
                }
                self.open = false;
            }
            Some("later") => {
                memo.remind_later(unix_now());
                self.open = false;
            }
            Some("close") => {
                self.open = false;
            }
            Some("restart") => action = Some(WindowAction::Restart),
            _ => {}
        }
        store(&memo, settings);
        if closed {
            self.open = false;
        }
        action
    }

    /// Settings › Updates' status line: the last check, or why there is
    /// none.
    pub fn status_line(&self, settings: &UpdateSettings) -> String {
        if self.off {
            return format!("Checks are off ({}=0).", sparksmith_update::CHECK_ENV);
        }
        if !self.available() {
            return "This build doesn't check for updates.".into();
        }
        if settings.last_check <= 0.0 {
            return "Not checked yet.".into();
        }
        format!("Last checked {}.", ago(unix_now() - settings.last_check))
    }
}

/// Whether `version` is on the pre-release channel (has a SemVer pre-release tag).
pub(crate) fn is_prerelease_version(version: &str) -> bool {
    release::parse_version(version).is_some_and(|v| !v.pre.is_empty())
}

/// Human-readable relative "Last checked" timestamp for Settings › Updates
/// (`"Just now"`, `"12 min ago"`, `"3 hours ago"`, `"Never"`).
pub(crate) fn format_last_checked(last_check: f64, now: f64) -> String {
    if last_check <= 0.0 {
        return "Never".into();
    }
    let s = (now - last_check).max(0.0) as u64;
    match s {
        0..=59 => "Just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => {
            let hours = s / 3600;
            if hours == 1 {
                "1 hour ago".into()
            } else {
                format!("{hours} hours ago")
            }
        }
        _ => {
            let days = s / 86_400;
            if days == 1 {
                "1 day ago".into()
            } else {
                format!("{days} days ago")
            }
        }
    }
}

/// Relative "Last checked" timestamp against current wall clock.
pub(crate) fn relative_last_checked(last_check: f64) -> String {
    format_last_checked(last_check, unix_now())
}

/// Theme-aware surface card fill and border colours matching the Beta 3 chrome.
fn card_colors(t: &Tokens) -> (egui::Color32, egui::Color32) {
    if theme::is_dark() {
        (t.dialog_footer, t.dialog_rule)
    } else {
        (t.dialog_body, t.dialog_border)
    }
}

/// Subtle bordered card container with generous breathing room.
fn surface_card<R>(ui: &mut egui::Ui, body: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let t = Tokens::get();
    let (fill, border) = card_colors(&t);
    egui::Frame::NONE
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(t.radius_lg)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            body(ui)
        })
        .inner
}

/// Package size for this platform's asset on `release`, when known (> 0 bytes).
fn package_size_for_release(release: &Release) -> Option<u64> {
    install::asset_name(&release.version_text())
        .and_then(|name| release.asset(&name))
        .map(|asset| asset.size)
        .filter(|&size| size > 0)
}

/// Format a byte count for release metadata (`"42.6 MB"`, `"850 KB"`, `"512 B"`).
fn format_bytes_mb(bytes: u64) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.0} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

/// Format downloaded/total progress (`"12.4 / 80.0 MB"` or `"12.4 MB downloaded"`).
fn format_transfer_progress(done: u64, total: u64) -> String {
    if total > 0 {
        format!(
            "{:.1} / {:.1} MB",
            done as f64 / 1_000_000.0,
            total as f64 / 1_000_000.0
        )
    } else {
        format!("{:.1} MB downloaded", done as f64 / 1_000_000.0)
    }
}

/// Format transfer rate (`"14.2 MB/s"`, `"640 KB/s"`, `"512 B/s"`).
fn format_speed(bytes_per_sec: u64) -> String {
    if bytes_per_sec >= 1_000_000 {
        format!("{:.1} MB/s", bytes_per_sec as f64 / 1_000_000.0)
    } else if bytes_per_sec >= 1_000 {
        format!("{:.0} KB/s", bytes_per_sec as f64 / 1_000.0)
    } else {
        format!("{bytes_per_sec} B/s")
    }
}

/// Format remaining ETA (`"~18 s remaining"`, `"~2 min 10 s remaining"`, `"Finishing…"`).
fn format_eta(secs: u64) -> String {
    match secs {
        0 => "Finishing…".into(),
        1..=59 => format!("~{secs} s remaining"),
        60..=3599 => {
            let mins = secs / 60;
            let rem = secs % 60;
            if rem == 0 {
                format!("~{mins} min remaining")
            } else {
                format!("~{mins} min {rem} s remaining")
            }
        }
        _ => {
            let hours = secs / 3600;
            let mins = (secs % 3600) / 60;
            if mins == 0 {
                format!("~{hours} h remaining")
            } else {
                format!("~{hours} h {mins} min remaining")
            }
        }
    }
}

/// Map the active install [`Step`] onto the 4-step visual progress rail
/// (`Download → Verify → Unpack → Install`).
fn install_stage_segments(step: Step) -> [StageSegment<'static>; 4] {
    let active = match step {
        Step::Checking | Step::Downloading => 0,
        Step::Verifying => 1,
        Step::Unpacking => 2,
        Step::Installing => 3,
    };
    let labels = ["Download", "Verify", "Unpack", "Install"];
    std::array::from_fn(|index| {
        let state = if index < active {
            StepState::Done
        } else if index == active {
            StepState::Running
        } else {
            StepState::Pending
        };
        StageSegment {
            label: labels[index],
            state,
        }
    })
}

/// Release header card: version badge, Pre-release/Stable chip, Current → New
/// transition row, release date, package size, and "View on GitHub" link.
/// Returns `true` if "View on GitHub" was clicked.
fn render_release_header(ui: &mut egui::Ui, name: &str, current: &str, release: &Release) -> bool {
    let t = Tokens::get();
    let version = release.version_text();
    let mut open_github = false;
    surface_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_6;
            ui.label(
                egui::RichText::new(name)
                    .font(type_face::semibold(t.font_heading))
                    .color(t.form_ink),
            );
            chip(ui, &version, ChipTone::Accent);
            if release.prerelease {
                chip(ui, "Pre-release", ChipTone::Warning);
            } else {
                chip(ui, "Stable", ChipTone::Success);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let link = ui.add(
                    egui::Label::new(
                        egui::RichText::new("View on GitHub")
                            .size(t.font_small)
                            .color(t.form_primary)
                            .underline(),
                    )
                    .sense(egui::Sense::click()),
                );
                if link.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                if link.on_hover_text(&release.page).clicked() {
                    open_github = true;
                }
            });
        });

        ui.add_space(t.space_6);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_6;
            ui.label(
                egui::RichText::new(format!("{current} → {version}"))
                    .font(type_face::medium(t.font_small))
                    .color(t.form_ink),
            );
            if let Some(date) = release.published_at.as_deref() {
                ui.label(
                    egui::RichText::new(format!("· Released {date}"))
                        .size(t.font_small)
                        .color(t.form_dim),
                );
            }
            if let Some(size) = package_size_for_release(release) {
                ui.label(
                    egui::RichText::new(format!("· {}", format_bytes_mb(size)))
                        .size(t.font_small)
                        .color(t.form_dim),
                );
            }
        });
    });
    open_github
}

/// Structured Markdown changelog inside a subtle bordered scrollable card, with
/// a clean fallback when no notes were published.
fn render_changelog_card(ui: &mut egui::Ui, release: &Release) {
    let t = Tokens::get();
    ui.label(
        egui::RichText::new("Release notes")
            .font(type_face::semibold(t.font_small))
            .color(t.form_dim),
    );
    ui.add_space(t.space_4);
    let well_fill = if theme::is_dark() {
        t.panel
    } else {
        t.dialog_body
    };
    let border = if theme::is_dark() {
        t.dialog_rule
    } else {
        t.dialog_border
    };
    egui::Frame::NONE
        .fill(well_fill)
        .stroke(egui::Stroke::new(1.0, border))
        .corner_radius(t.radius_md)
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::vertical()
                .id_salt("update-changelog-scroll")
                .max_height(260.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if release.notes.trim().is_empty() {
                        ui.label(
                            egui::RichText::new(
                                "No release notes were published for this release.",
                            )
                            .size(t.font_label)
                            .color(t.form_dim),
                        );
                    } else {
                        crate::assistant::markdown(ui, &release.notes);
                    }
                });
        });
}

/// Crisp determinate (or indeterminate pulse) horizontal progress bar.
fn render_progress_bar(ui: &mut egui::Ui, fraction: Option<f32>) {
    let t = Tokens::get();
    let width = ui.available_width().max(60.0);
    let height = 8.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let radius = 4u8;
    ui.painter().rect(
        rect,
        radius,
        t.pref_well,
        egui::Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );
    match fraction {
        Some(frac) => {
            let clamped = frac.clamp(0.0, 1.0);
            if clamped > 0.0 {
                let fill_w = (rect.width() * clamped).max(6.0).min(rect.width());
                let fill_rect =
                    egui::Rect::from_min_size(rect.min, egui::vec2(fill_w, rect.height()));
                ui.painter().rect_filled(fill_rect, radius, t.form_primary);
            }
            let pct = (clamped * 100.0).round() as u32;
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, format!("{pct}%"))
            });
        }
        None => {
            // Smooth indeterminate sweeping pulse.
            let time = ui.input(|i| i.time);
            let cycle = ((time * 0.75) % 1.0) as f32;
            let bar_w = (rect.width() * 0.28).max(24.0);
            let travel = (rect.width() - bar_w).max(0.0);
            // Smooth ease in/out back-and-forth sweep.
            let wave = 0.5 - 0.5 * (cycle * std::f32::consts::TAU).cos();
            let left = rect.left() + travel * wave;
            let pulse = egui::Rect::from_min_size(
                egui::pos2(left, rect.top()),
                egui::vec2(bar_w, rect.height()),
            );
            ui.painter().rect_filled(pulse, radius, t.form_primary);
            resp.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::ProgressIndicator, true, "In progress")
            });
        }
    }
}

/// 4-step install progress card: `stage_progress_bar_with_states` rail,
/// determinate/indeterminate bar, MB progress, percentage, transfer speed, and ETA.
fn render_install_progress(ui: &mut egui::Ui, name: &str, version: &str, progress: &Progress) {
    let t = Tokens::get();
    let step = progress.step();
    let segments = install_stage_segments(step);

    surface_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_6;
            ui.label(
                egui::RichText::new(format!("Updating {name}"))
                    .font(type_face::semibold(t.font_heading))
                    .color(t.form_ink),
            );
            if !version.is_empty() {
                chip(ui, version, ChipTone::Accent);
            }
        });

        ui.add_space(t.space_10);
        let _ = stage_progress_bar_with_states(ui, &segments);
        ui.add_space(t.space_10);

        let bar_fraction = if step == Step::Downloading {
            progress.fraction()
        } else {
            None
        };
        render_progress_bar(ui, bar_fraction);
        ui.add_space(t.space_6);

        match step {
            Step::Downloading => {
                let done = progress.done.load(Ordering::Relaxed);
                let total = progress.total.load(Ordering::Relaxed);
                let transfer_text = format_transfer_progress(done, total);
                let pct_text = bar_fraction.map(|f| format!("{}%", (f * 100.0).round() as u32));
                let telemetry_right = match (progress.speed_bytes_per_sec(), progress.eta_secs()) {
                    (Some(bps), Some(eta)) => {
                        format!("{} · {}", format_speed(bps), format_eta(eta))
                    }
                    (Some(bps), None) => format_speed(bps),
                    (None, Some(eta)) => format_eta(eta),
                    (None, None) => String::new(),
                };

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = t.space_6;
                    ui.label(
                        egui::RichText::new(&transfer_text)
                            .font(type_face::medium(t.font_small))
                            .color(t.form_ink),
                    );
                    if let Some(pct) = &pct_text {
                        ui.label(
                            egui::RichText::new(pct)
                                .font(type_face::semibold(t.font_small))
                                .color(t.form_primary),
                        );
                    }
                    if !telemetry_right.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new(&telemetry_right)
                                    .size(t.font_small)
                                    .color(t.form_dim),
                            );
                        });
                    }
                });
            }
            Step::Checking => {
                ui.label(
                    egui::RichText::new(format!("Checking {name} {version}…"))
                        .size(t.font_small)
                        .color(t.form_dim),
                );
            }
            Step::Verifying => {
                ui.label(
                    egui::RichText::new(format!("Verifying {name} {version} checksum…"))
                        .size(t.font_small)
                        .color(t.form_dim),
                );
            }
            Step::Unpacking => {
                ui.label(
                    egui::RichText::new(format!("Unpacking {name} {version}…"))
                        .size(t.font_small)
                        .color(t.form_dim),
                );
            }
            Step::Installing => {
                ui.label(
                    egui::RichText::new(format!("Installing {name} {version}…"))
                        .size(t.font_small)
                        .color(t.form_dim),
                );
            }
        }
    });
}

/// Ready-to-restart confirmation card shown once in-place installation finishes.
fn render_installed_card(ui: &mut egui::Ui, name: &str, outcome: &Outcome) {
    let t = Tokens::get();
    surface_card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = t.space_6;
            chip(ui, "Ready to restart", ChipTone::Success);
            chip(ui, &outcome.version, ChipTone::Accent);
        });
        ui.add_space(t.space_8);
        ui.label(
            egui::RichText::new(format!(
                "{name} {} is installed. Restart to use it.",
                outcome.version
            ))
            .font(type_face::semibold(t.font_label))
            .color(t.form_ink),
        );
        ui.add_space(t.space_4);
        ui.label(
            egui::RichText::new(
                "Unsaved work will ask to save before Sparksmith closes and relaunches.",
            )
            .size(t.font_small)
            .color(t.form_dim),
        );
    });
}

/// A span of seconds as people say it: "just now", "5 minutes ago".
fn ago(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..=59 => "just now".into(),
        60..=3599 => plural(s / 60, "minute"),
        3600..=86_399 => plural(s / 3600, "hour"),
        _ => plural(s / 86_400, "day"),
    }
}

fn plural(n: u64, unit: &str) -> String {
    if n == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{n} {unit}s ago")
    }
}

#[cfg(test)]
#[path = "updater_tests.rs"]
mod tests;

#[cfg(test)]
impl Updater {
    /// An update in place, as Update now leaves it (flow tests).
    pub fn installed_for_test(&mut self, outcome: Outcome) {
        self.installed = Some(Ok(outcome));
        self.open = true;
    }

    /// Seed an offered release for UI / Settings tests.
    pub fn release_for_test(&mut self, release: Release) {
        self.started = true;
        self.feed = Some(PathBuf::from("/test-feed"));
        self.release = Some(release);
        self.open = true;
    }

    /// Seed an active install job with shared [`Progress`] for UI tests.
    /// Keep the returned sender alive while rendering frames so `poll_install`
    /// sees an in-flight job.
    pub fn install_job_for_test(
        &mut self,
        release: Release,
        progress: Arc<Progress>,
    ) -> std::sync::mpsc::Sender<InstallResult> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.started = true;
        self.feed = Some(PathBuf::from("/test-feed"));
        self.release = Some(release);
        self.job = Some((rx, progress));
        self.open = true;
        tx
    }

    /// Override the detected installation shape for UI tests.
    pub fn set_shape_for_test(&mut self, shape: Shape) {
        self.shape = Some(shape);
    }
}
