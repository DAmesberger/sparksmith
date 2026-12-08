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
use sparksmith_ui::ui_kit::{self, Button};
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
        // Two cards wide: the four choices fit on one row.
        let closed = ui_kit::Window::new(egui::Id::unique("app-update"), "update", "Updates")
            .cards(2.0)
            .show_body(ctx, |ui| {
                if let Some((_, progress)) = &self.job {
                    let version = self.release.as_ref().map(Release::version_text).unwrap_or_default();
                    kit::note(ui, &progress_line(name, &version, progress));
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Cancel", Button::Enabled(true)).clicked() {
                            progress.cancel.store(true, Ordering::Relaxed);
                        }
                    });
                    ctx.request_repaint_after(std::time::Duration::from_millis(200));
                    return;
                }
                match &self.installed {
                    Some(Ok(outcome)) => {
                        kit::note(ui, &format!("{name} {} is installed. Restart to use it.", outcome.version));
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Restart now", Button::Primary).clicked() {
                                pressed = Some("restart");
                            }
                        });
                        return;
                    }
                    Some(Err(error)) => {
                        kit::refusal_wrapped(ui, error);
                        kit::actions(ui, |ui| {
                            if ui_kit::button(ui, "Download", Button::Enabled(true)).clicked() {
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
                        if ui_kit::button(ui, "Open the release page", Button::Enabled(true)).clicked() {
                            pressed = Some("page");
                        }
                    });
                    return;
                }
                match (&self.status, self.release.as_ref()) {
                    (Status::Checking, _) => {
                        kit::note(ui, "Checking for updates…");
                    }
                    (Status::Failed(error), _) => {
                        kit::refusal_wrapped(ui, error);
                    }
                    (_, Some(release)) => {
                        kit::section(ui, "update-release", &format!("{name} {}", release.version_text()), true, None, |ui| {
                            kit::value_row(ui, "This version", current);
                            if !release.notes.trim().is_empty() {
                                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                    crate::assistant::markdown(ui, &release.notes);
                                });
                            }
                        });
                        kit::actions(ui, |ui| {
                            if in_place && ui_kit::button(ui, "Update now", Button::Primary).clicked() {
                                pressed = Some("update");
                            }
                            if ui_kit::button(ui, "Download", Button::Enabled(true)).clicked() {
                                pressed = Some("download");
                            }
                            if ui_kit::button(ui, "Skip this version", Button::Enabled(true)).clicked() {
                                pressed = Some("skip");
                            }
                            if ui_kit::button(ui, "Remind me later", Button::Enabled(true)).clicked() {
                                pressed = Some("later");
                            }
                        });
                        if !in_place {
                            kit::note(ui, "This copy can't replace itself: Download gets the package to unpack.");
                        }
                    }
                    (Status::UpToDate, None) => {
                        kit::note(ui, &format!("{name} is up to date ({current})."));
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

/// "Downloading Sparksmith 0.1.0-alpha.3: 12 of 80 MB" and the like.
fn progress_line(name: &str, version: &str, progress: &Progress) -> String {
    let mb = |b: u64| b / 1_000_000;
    match progress.step() {
        Step::Checking => format!("Checking {name} {version}…"),
        Step::Downloading => format!(
            "Downloading {name} {version}: {} of {} MB",
            mb(progress.done.load(Ordering::Relaxed)),
            mb(progress.total.load(Ordering::Relaxed)).max(1)
        ),
        Step::Verifying => format!("Verifying {name} {version}…"),
        Step::Unpacking => format!("Unpacking {name} {version}…"),
        Step::Installing => format!("Installing {name} {version}…"),
    }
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
}
