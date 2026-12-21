//! Update now: download the package that fits this installation, verify it,
//! unpack it beside the installation and swap it in by renames.
//!
//! Installations updated in place ([`Shape`]):
//! - **Folder** (Linux): run from the unpacked package `D`
//!   (`D/bin/sparksmith-desktop` beside `D/install.sh`). `D` and the unpacked
//!   new folder are exchanged in one step (`renameat2(RENAME_EXCHANGE)`); `D`
//!   keeps its name and the old copy waits beside it as `.<name>.old` until
//!   the next start. A file system that can't exchange in one step gets
//!   Download instead: two renames would leave no `D` between them.
//! - **Installed** (Linux): copied into a prefix `P` by `install.sh`
//!   (`P/bin/sparksmith-desktop`, `P/share/sparksmith/library`). Sparksmith's
//!   files in `P` are replaced where `install.sh` places them; the menu entry
//!   is written with `Exec` at `P/bin`.
//! - **WindowsFolder** (Windows): unpacked package folder; each part is
//!   renamed into place, old parts kept inside the staging folder until the
//!   next start.
//! - **MacosApp** (macOS arm64): an application bundle `Sparksmith.app`
//!   (`Contents/MacOS/sparksmith-desktop`). The bundle and the unpacked new
//!   bundle are exchanged in one step (`renameatx_np(RENAME_SWAP)` on APFS),
//!   leaving the new bundle untouched for code-signature verification and
//!   moving the old bundle aside as `.<name>.old` until the next start.
//!
//! Every step that changes the installation is written to a journal first
//! ([`crate::journal`]): a failure undoes the steps taken, and after a crash
//! the next start does ([`clean_up`]). One update runs at a time per
//! installation ([`crate::lock`]); the session that updated itself keeps the
//! lock, so no other window tidies away the old copy it still reads
//! ([`Installed::lock`]). Only folders the updater made, by their marker, are
//! ever deleted.
//!
//! The running program keeps its files either way (a rename leaves the open
//! file intact), and the session reads its own library from where the old
//! copy now is ([`Outcome::old_library`]) until it restarts.
//!
//! Before anything is fetched, the places to write must be writable, have
//! room and exchange in one step. The download must match `SHA256SUMS.txt`
//! (signed, once the project signs, [`crate::verify`]); a mismatch deletes it
//! and changes nothing. The unpacked package must hold the programs, and its
//! command line must report the release's version. The swap with rollback is
//! adapted from Solidcraft's updater (`update/install.rs`, revision
//! `f504c82216`, MIT option).

use crate::journal::{self, Entry, Journal, id};
use crate::lock::{self, Lock};
use crate::net::{Download, FetchError, Get};
use crate::release::{Release, comparable, offered, parse_list};
use crate::verify::{
    MAX_SUMS, PUBLIC_KEY, SUMS, SUMS_SIG, enforce_signature, expected_sha256, sha256_file,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::Duration;

/// No package is bigger than this.
pub const MAX_PACKAGE: u64 = 1 << 30;
/// Free room asked for, as a multiple of the package's size: the download,
/// its tar stream and the unpacked folder (the xz stream packs about four
/// to one).
pub const ROOM_FACTOR: u64 = 10;
/// The desktop program, whose path tells the installation.
pub const DESKTOP: &str = "sparksmith-desktop";
/// The command line, which reports the unpacked package's version.
pub const CLI: &str = "sparksmith";
/// The staging folders an update makes beside the installation.
const STAGING_PREFIX: &str = ".sparksmith-update-";
/// The file inside a staging folder that says the updater made it.
const STAGING_MARKER: &str = ".sparksmith-update.json";
/// The file inside a moved-aside old copy that says the updater moved it.
const OLD_MARKER: &str = ".sparksmith-update-old.json";
/// The menu entry, file type and icon `install.sh` places in a prefix.
const DESKTOP_FILE: &str = "share/applications/io.sparksmith.app.desktop";
const MIME_FILE: &str = "share/mime/packages/io.sparksmith.app.xml";
const ICON_FILE: &str = "share/icons/hicolor/scalable/apps/io.sparksmith.app.svg";

/// A system Sparksmith has a package for that updates in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    LinuxX86_64,
    WindowsX86_64,
    MacosArm64,
}

/// Whether a release asset is selected for first-time installation or for the
/// in-place desktop updater.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetUse {
    /// End-user download/installer (for example `.dmg` on macOS).
    Install,
    /// In-place self-updater archive (for example `.app.zip` on macOS).
    Update,
}

/// Where a package's parts are, relative to its folder.
struct Layout {
    desktop: &'static str,
    cli: &'static str,
    library: &'static str,
}

impl Platform {
    /// Resolve an explicit `(os, arch)` pair to a supported release platform.
    /// Uncertain or unsupported architectures (for example `"x86"` on Windows,
    /// `"x86_64"` on macOS, or `"arm64"` on Linux) return `None`.
    pub fn from_os_arch(os: &str, arch: &str) -> Option<Platform> {
        match (os, arch) {
            ("linux", "x86_64") => Some(Platform::LinuxX86_64),
            ("windows", "x86_64") => Some(Platform::WindowsX86_64),
            ("macos", "aarch64" | "arm64") => Some(Platform::MacosArm64),
            _ => None,
        }
    }

    /// This build's system, when it has such a package.
    pub fn this() -> Option<Platform> {
        Self::from_os_arch(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// The folder the package unpacks to.
    pub fn top_folder(self, version: &str) -> String {
        match self {
            Platform::LinuxX86_64 => format!(
                "{}-{version}-linux-x86_64",
                sparksmith_core::product::SHORT_NAME
            ),
            Platform::WindowsX86_64 => format!(
                "{}-{version}-windows-x86_64",
                sparksmith_core::product::SHORT_NAME
            ),
            Platform::MacosArm64 => format!("{}.app", sparksmith_core::product::NAME),
        }
    }

    /// The package a release carries for this system's in-place updater, by its fixed name.
    pub fn asset_name(self, version: &str) -> String {
        let short = sparksmith_core::product::SHORT_NAME;
        match self {
            Platform::LinuxX86_64 => format!("{short}-{version}-linux-x86_64.tar.xz"),
            Platform::WindowsX86_64 => format!("{short}-{version}-windows-x86_64.zip"),
            Platform::MacosArm64 => format!("{short}-{version}-macos-arm64.app.zip"),
        }
    }

    /// The package a release carries for first-time end-user installation on
    /// this system (`.dmg` on macOS, `.tar.xz` on Linux, `.zip` on Windows).
    pub fn installer_asset_name(self, version: &str) -> String {
        let short = sparksmith_core::product::SHORT_NAME;
        match self {
            Platform::LinuxX86_64 => format!("{short}-{version}-linux-x86_64.tar.xz"),
            Platform::WindowsX86_64 => format!("{short}-{version}-windows-x86_64.zip"),
            Platform::MacosArm64 => format!("{short}-{version}-macos-arm64.dmg"),
        }
    }

    /// The canonical release asset filename for `(self, version, use_kind)`.
    pub fn asset_name_for(self, version: &str, use_kind: AssetUse) -> String {
        match use_kind {
            AssetUse::Install => self.installer_asset_name(version),
            AssetUse::Update => self.asset_name(version),
        }
    }

    /// Whether `filename` is the exact expected asset for `(self, version, use_kind)`.
    pub fn matches_asset(self, version: &str, use_kind: AssetUse, filename: &str) -> bool {
        self.asset_name_for(version, use_kind) == filename
    }

    fn layout(self) -> Layout {
        match self {
            Platform::LinuxX86_64 => Layout {
                desktop: "bin/sparksmith-desktop",
                cli: "bin/sparksmith",
                library: "share/sparksmith/library",
            },
            Platform::WindowsX86_64 => Layout {
                desktop: "sparksmith-desktop.exe",
                cli: "sparksmith.exe",
                library: "library",
            },
            Platform::MacosArm64 => Layout {
                desktop: "Contents/MacOS/sparksmith-desktop",
                cli: "Contents/MacOS/sparksmith",
                library: "Contents/Resources/library",
            },
        }
    }

    fn unpack(
        self,
        archive: &Path,
        into: &Path,
        top: &str,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<PathBuf, String> {
        match self {
            Platform::LinuxX86_64 => crate::unpack::unpack_tar_xz(archive, into, top, cancelled),
            Platform::WindowsX86_64 | Platform::MacosArm64 => {
                crate::unpack::unpack_zip(archive, into, top, cancelled)
            }
        }
    }
}

/// How this copy is installed, which decides how it is updated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shape {
    /// The unpacked Linux package folder.
    Folder(PathBuf),
    /// A prefix `install.sh` copied it into.
    Installed(PathBuf),
    /// The unpacked Windows package folder.
    WindowsFolder(PathBuf),
    /// A macOS application bundle (`Sparksmith.app`).
    MacosApp(PathBuf),
    /// None of these (a build from source, another package): no Update now.
    Other,
}

impl Shape {
    /// Update now can replace this installation.
    pub fn updates_in_place(&self) -> bool {
        !matches!(self, Shape::Other)
    }

    /// The installation's root: the folder, bundle, or prefix.
    fn root(&self) -> Option<&Path> {
        match self {
            Shape::Folder(dir) | Shape::WindowsFolder(dir) | Shape::MacosApp(dir) => Some(dir),
            Shape::Installed(prefix) => Some(prefix),
            Shape::Other => None,
        }
    }

    /// The system whose package this installation takes.
    fn platform(&self) -> Option<Platform> {
        match self {
            Shape::Folder(_) | Shape::Installed(_) => Some(Platform::LinuxX86_64),
            Shape::WindowsFolder(_) => Some(Platform::WindowsX86_64),
            Shape::MacosApp(_) => Some(Platform::MacosArm64),
            Shape::Other => None,
        }
    }
}

/// The installation of the program at `exe` (its canonical path).
pub fn detect(exe: &Path) -> Shape {
    Platform::this().map_or(Shape::Other, |platform| detect_on(platform, exe))
}

/// The installation of the program at `exe` on `platform`.
pub(crate) fn detect_on(platform: Platform, exe: &Path) -> Shape {
    let Some(name) = exe.file_name() else {
        return Shape::Other;
    };
    match platform {
        Platform::LinuxX86_64 => {
            let Some(root) = exe
                .parent()
                .filter(|b| b.file_name().is_some_and(|n| n == "bin"))
                .and_then(Path::parent)
                .filter(|_| name == DESKTOP)
            else {
                return Shape::Other;
            };
            if !root.join(platform.layout().library).is_dir() {
                Shape::Other
            } else if root.join("install.sh").is_file() {
                Shape::Folder(root.to_path_buf())
            } else {
                Shape::Installed(root.to_path_buf())
            }
        }
        Platform::WindowsX86_64 => {
            let layout = platform.layout();
            match exe.parent() {
                Some(root)
                    if name.to_string_lossy().eq_ignore_ascii_case(layout.desktop)
                        && root.join(layout.library).is_dir()
                        && root.join(layout.cli).is_file() =>
                {
                    Shape::WindowsFolder(root.to_path_buf())
                }
                _ => Shape::Other,
            }
        }
        Platform::MacosArm64 => {
            let Some(bundle) = exe
                .parent()
                .filter(|p| p.file_name().is_some_and(|n| n == "MacOS"))
                .and_then(Path::parent)
                .filter(|p| p.file_name().is_some_and(|n| n == "Contents"))
                .and_then(Path::parent)
                .filter(|p| p.extension().is_some_and(|ext| ext == "app"))
                .filter(|_| name == DESKTOP)
            else {
                return Shape::Other;
            };
            let layout = platform.layout();
            if bundle.join(layout.library).is_dir()
                && bundle.join(layout.cli).is_file()
                && bundle.join("Contents/Info.plist").is_file()
            {
                Shape::MacosApp(bundle.to_path_buf())
            } else {
                Shape::Other
            }
        }
    }
}

/// The package a release carries for this system, by its fixed name.
pub fn asset_name(version: &str) -> Option<String> {
    Some(Platform::this()?.asset_name(version))
}

/// The folder the package unpacks to.
pub fn top_folder(version: &str) -> Option<String> {
    Some(Platform::this()?.top_folder(version))
}

/// The steps a person sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Step {
    Checking = 0,
    Downloading = 1,
    Verifying = 2,
    Unpacking = 3,
    Installing = 4,
}

/// Why an update did not happen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The person pressed Cancel.
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Cancelled => f.write_str("cancelled"),
            Error::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(why: String) -> Self {
        Error::Failed(why)
    }
}

impl From<&str> for Error {
    fn from(why: &str) -> Self {
        Error::Failed(why.into())
    }
}

/// Sentinel stored in [`Progress::eta_seconds`] when no estimate is available.
const NO_ETA: u64 = u64::MAX;

/// Minimum window between smoothed transfer-rate samples (milliseconds).
const RATE_SAMPLE_WINDOW_MS: u64 = 200;

/// A running update's progress, shared with the window.
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
    step: AtomicU8,
    /// Milliseconds elapsed since `Step::Downloading` began.
    elapsed_ms: AtomicU64,
    /// Smoothed transfer rate in bytes/sec during `Step::Downloading` (0 = unknown).
    bytes_per_sec: AtomicU64,
    /// Estimated remaining seconds during `Step::Downloading` (`NO_ETA` = unknown).
    eta_seconds: AtomicU64,
    /// Byte count at the last rate-smoothing sample.
    last_sample_done: AtomicU64,
    /// Elapsed milliseconds at the last rate-smoothing sample.
    last_sample_ms: AtomicU64,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            step: AtomicU8::new(Step::Checking as u8),
            elapsed_ms: AtomicU64::new(0),
            bytes_per_sec: AtomicU64::new(0),
            eta_seconds: AtomicU64::new(NO_ETA),
            last_sample_done: AtomicU64::new(0),
            last_sample_ms: AtomicU64::new(0),
        }
    }
}

impl Progress {
    pub fn step(&self) -> Step {
        match self.step.load(Ordering::Relaxed) {
            1 => Step::Downloading,
            2 => Step::Verifying,
            3 => Step::Unpacking,
            4 => Step::Installing,
            _ => Step::Checking,
        }
    }

    /// Set the current [`Step`] directly (resets download telemetry when entering
    /// [`Step::Downloading`]).
    pub fn set_step(&self, step: Step) {
        if step == Step::Downloading {
            self.elapsed_ms.store(0, Ordering::Relaxed);
            self.bytes_per_sec.store(0, Ordering::Relaxed);
            self.eta_seconds.store(NO_ETA, Ordering::Relaxed);
            self.last_sample_done.store(0, Ordering::Relaxed);
            self.last_sample_ms.store(0, Ordering::Relaxed);
        }
        self.step.store(step as u8, Ordering::Relaxed);
    }

    /// Elapsed milliseconds recorded during [`Step::Downloading`].
    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms.load(Ordering::Relaxed)
    }

    /// Completion fraction in `0.0..=1.0`, or `None` when total size is unknown (`0`).
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.load(Ordering::Relaxed);
        if total == 0 {
            return None;
        }
        let done = self.done.load(Ordering::Relaxed);
        Some((done as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    /// Smoothed transfer speed in bytes/second, or `None` when unknown / zero.
    pub fn speed_bytes_per_sec(&self) -> Option<u64> {
        let bps = self.bytes_per_sec.load(Ordering::Relaxed);
        (bps > 0).then_some(bps)
    }

    /// Estimated seconds remaining for the active download, or `None` when total
    /// size or transfer rate is unknown.
    pub fn eta_secs(&self) -> Option<u64> {
        let eta = self.eta_seconds.load(Ordering::Relaxed);
        if eta != NO_ETA {
            return Some(eta);
        }
        let total = self.total.load(Ordering::Relaxed);
        let done = self.done.load(Ordering::Relaxed);
        let bps = self.bytes_per_sec.load(Ordering::Relaxed);
        compute_eta_secs(done, total, bps)
    }

    /// Record a download progress sample, updating `done`, optional `total`,
    /// elapsed duration, smoothed transfer rate, and ETA lock-free.
    pub fn record_transfer(&self, done: u64, total: Option<u64>, elapsed: Duration) {
        self.done.store(done, Ordering::Relaxed);
        if let Some(total) = total {
            self.total.store(total, Ordering::Relaxed);
        }
        let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        self.elapsed_ms.store(ms, Ordering::Relaxed);
        let effective_total = self.total.load(Ordering::Relaxed);

        let prev_bps = self.bytes_per_sec.load(Ordering::Relaxed);
        let prev_ms = self.last_sample_ms.load(Ordering::Relaxed);
        let prev_done = self.last_sample_done.load(Ordering::Relaxed);

        let bps = if ms == 0 || done == 0 {
            0
        } else if prev_bps == 0 {
            let avg = (u128::from(done).saturating_mul(1000) / u128::from(ms)) as u64;
            self.last_sample_ms.store(ms, Ordering::Relaxed);
            self.last_sample_done.store(done, Ordering::Relaxed);
            avg
        } else if ms.saturating_sub(prev_ms) >= RATE_SAMPLE_WINDOW_MS && done >= prev_done {
            let dt = ms - prev_ms;
            let dd = done - prev_done;
            let inst = (u128::from(dd).saturating_mul(1000) / u128::from(dt)) as u64;
            let smoothed = ((u128::from(prev_bps) * 7 + u128::from(inst) * 3) / 10) as u64;
            self.last_sample_ms.store(ms, Ordering::Relaxed);
            self.last_sample_done.store(done, Ordering::Relaxed);
            smoothed
        } else {
            prev_bps
        };
        self.bytes_per_sec.store(bps, Ordering::Relaxed);

        let eta = compute_eta_secs(done, effective_total, bps);
        self.eta_seconds
            .store(eta.unwrap_or(NO_ETA), Ordering::Relaxed);
    }

    fn at(&self, step: Step) -> Result<(), Error> {
        self.set_step(step);
        if self.cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

fn compute_eta_secs(done: u64, total: u64, bytes_per_sec: u64) -> Option<u64> {
    if total == 0 || bytes_per_sec == 0 {
        return None;
    }
    let remaining = total.saturating_sub(done);
    if remaining == 0 {
        return Some(0);
    }
    Some(remaining.div_ceil(bytes_per_sec))
}

/// What the update needs from the host.
pub struct Net {
    pub get: Get,
    pub download: Download,
}

/// The update is in place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// The release installed.
    pub version: String,
    /// The new program, to start after Sparksmith closes.
    pub program: PathBuf,
    /// Where the old copy's library now is: the running session reads it
    /// until it restarts.
    pub old_library: PathBuf,
}

/// An update in place, and the installation's lock, which the session keeps
/// until it ends: no other window tidies away the old copy it reads.
#[derive(Debug)]
pub struct Installed {
    pub outcome: Outcome,
    pub lock: Lock,
}

/// Check the newest release again, then download, verify, unpack and swap
/// in the one this build at `current` is offered (or `release` when the
/// check fails). Runs on a background thread.
pub fn run(
    release: &Release,
    current: &str,
    shape: &Shape,
    net: &Net,
    progress: &Progress,
) -> Result<Installed, Error> {
    run_with(release, current, shape, net, progress, &Hooks::default())
}

/// Where a test steps into an update.
pub(crate) struct Hooks<'a> {
    /// The release key (production: [`PUBLIC_KEY`]).
    pub key: Option<&'a str>,
    /// Called before each installing step, by its name.
    pub before: &'a dyn Fn(&str) -> Result<(), Halt>,
    /// The free room of a folder.
    pub free: &'a dyn Fn(&Path) -> Option<u64>,
}

impl Default for Hooks<'_> {
    fn default() -> Self {
        Self {
            key: PUBLIC_KEY,
            before: &|_| Ok(()),
            free: &free_space,
        }
    }
}

/// How a test stops an installing step (only tests make one).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(test, target_os = "linux", target_arch = "x86_64")),
    expect(dead_code)
)]
pub(crate) enum Halt {
    /// The step fails: the steps taken are undone.
    Fail(String),
    /// The process dies here: nothing is undone or tidied.
    Crash,
}

/// How an installing step ended early.
enum Stop {
    Failed(String),
    Crashed,
}

impl From<String> for Stop {
    fn from(why: String) -> Self {
        Stop::Failed(why)
    }
}

pub(crate) fn run_with(
    release: &Release,
    current: &str,
    shape: &Shape,
    net: &Net,
    progress: &Progress,
    hooks: &Hooks<'_>,
) -> Result<Installed, Error> {
    progress.at(Step::Checking)?;
    if !shape.updates_in_place() {
        return Err("this installation can't replace itself; download the package instead".into());
    }
    let staging_parent = staging_parent(shape)?;
    let lock = lock::try_lock(&staging_parent)?
        .ok_or("another Sparksmith is updating this copy; try again when it has finished")?;
    let release = match (net.get)(crate::RELEASES_API, crate::release::MAX_LIST_BYTES)
        .and_then(|body| parse_list(&body))
    {
        Ok(list) => offered(&list, current)
            .filter(|newest| comparable(&newest.version) > comparable(&release.version))
            .cloned()
            .unwrap_or_else(|| release.clone()),
        Err(_) => release.clone(),
    };
    let version = release.version_text();
    let platform = shape
        .platform()
        .ok_or("there's no package of Sparksmith for this system")?;
    let name = platform.asset_name(&version);
    let top = platform.top_folder(&version);
    let asset = release
        .asset(&name)
        .ok_or_else(|| format!("{} has no package {name}", release.tag))?;
    if asset.size > MAX_PACKAGE {
        return Err(format!("{name} is too large ({} bytes)", asset.size).into());
    }
    preflight(shape, &staging_parent, asset.size, hooks.free)?;
    let sums_url = release
        .asset(SUMS)
        .map(|a| a.url.clone())
        .ok_or_else(|| format!("{} has no {SUMS}", release.tag))?;
    let sums = get(net, progress, &sums_url).map_err(|e| fetch_error(SUMS, e))?;
    let signature = if hooks.key.is_some() {
        match release.asset(SUMS_SIG) {
            Some(sig_asset) => {
                Some(get(net, progress, &sig_asset.url).map_err(|e| fetch_error(SUMS_SIG, e))?)
            }
            None => None,
        }
    } else {
        None
    };
    enforce_signature(&sums, signature.as_deref(), hooks.key, &release.tag)?;
    let expected = expected_sha256(&String::from_utf8_lossy(&sums), &name)?;

    let staging = staging_parent.join(format!(
        "{STAGING_PREFIX}{version}-{}-{}",
        std::process::id(),
        unique_nonce()
    ));
    make_staging(&staging, &version)?;
    let result = (|| -> Result<Outcome, Stop> {
        progress
            .at(Step::Downloading)
            .map_err(|e| Stop::Failed(e.to_string()))?;
        let package = staging.join(&name);
        progress.total.store(asset.size, Ordering::Relaxed);
        let download_started = std::time::Instant::now();
        let report = |done: u64, total: Option<u64>| {
            progress.record_transfer(done, total, download_started.elapsed());
            !progress.cancelled() && done <= MAX_PACKAGE
        };
        (net.download)(&asset.url, &package, &report)
            .map_err(|e| Stop::Failed(format!("{name}: {e}")))?;
        progress
            .at(Step::Verifying)
            .map_err(|e| Stop::Failed(e.to_string()))?;
        let actual = sha256_file(&package)?;
        if actual != expected {
            return Err(Stop::Failed(format!(
                "{name} doesn't match {SUMS} (got {actual}, expected {expected}); it was deleted"
            )));
        }
        progress
            .at(Step::Unpacking)
            .map_err(|e| Stop::Failed(e.to_string()))?;
        let unpacked = platform.unpack(&package, &staging.join("new"), &top, &|| {
            progress.cancelled()
        })?;
        let _ = std::fs::remove_file(&package);
        check_package(&unpacked, platform, &version)?;
        progress
            .at(Step::Installing)
            .map_err(|e| Stop::Failed(e.to_string()))?;
        match shape {
            Shape::Folder(dir) | Shape::MacosApp(dir) => {
                swap_folder(dir, &unpacked, &staging, platform, &version, hooks.before)
            }
            Shape::Installed(prefix) => {
                install_into(prefix, &unpacked, &staging, &version, hooks.before)
            }
            Shape::WindowsFolder(dir) => {
                replace_entries(dir, &unpacked, &staging, &version, hooks.before)
            }
            Shape::Other => Err(Stop::Failed(
                "this installation can't replace itself".into(),
            )),
        }
    })();
    match result {
        Ok(outcome) => Ok(Installed { outcome, lock }),
        Err(Stop::Crashed) => Err(Error::Failed("crashed".into())),
        Err(Stop::Failed(why)) => {
            remove_staging(&staging);
            if progress.cancelled() || why == "cancelled" || why.ends_with(": cancelled") {
                Err(Error::Cancelled)
            } else {
                Err(Error::Failed(why))
            }
        }
    }
}

fn fetch_error(what: &str, error: FetchError) -> Error {
    match error {
        FetchError::Failed(why) if why == "cancelled" => Error::Cancelled,
        error => Error::Failed(format!("{what}: {error}")),
    }
}

/// GET `url` unless Cancel was pressed, checking again after the answer.
fn get(net: &Net, progress: &Progress, url: &str) -> Result<Vec<u8>, FetchError> {
    if progress.cancelled() {
        return Err(FetchError::Failed("cancelled".into()));
    }
    let body = (net.get)(url, MAX_SUMS)?;
    if progress.cancelled() {
        return Err(FetchError::Failed("cancelled".into()));
    }
    Ok(body)
}

/// Where the staging folder goes: beside what it replaces, on the same file
/// system, so the swap is renames. In a Windows folder it goes inside, so
/// only that folder has to be writable.
fn staging_parent(shape: &Shape) -> Result<PathBuf, String> {
    match shape {
        Shape::Folder(dir) | Shape::MacosApp(dir) => dir
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| format!("{} has no folder around it", dir.display())),
        Shape::Installed(prefix) => Ok(prefix.join("share")),
        Shape::WindowsFolder(dir) => Ok(dir.clone()),
        Shape::Other => Err("this installation can't replace itself".into()),
    }
}

/// The places to write are writable, have room and (for the Linux and macOS
/// shapes) exchange folders in one step, before anything is fetched.
fn preflight(
    shape: &Shape,
    staging_parent: &Path,
    size: u64,
    free: &dyn Fn(&Path) -> Option<u64>,
) -> Result<(), String> {
    let mut places = vec![staging_parent.to_path_buf()];
    if let Shape::Installed(prefix) = shape {
        places.push(prefix.join("bin"));
        for file in [DESKTOP_FILE, MIME_FILE, ICON_FILE] {
            if let Some(parent) = prefix.join(file).parent().filter(|p| p.is_dir()) {
                places.push(parent.to_path_buf());
            }
        }
    }
    for place in &places {
        writable(place).map_err(|e| {
            format!(
                "Sparksmith can't replace itself: {} isn't writable ({e}). Download the package and unpack it yourself.",
                place.display()
            )
        })?;
    }
    let needed = size.saturating_mul(ROOM_FACTOR);
    if let Some(free) = free(staging_parent)
        && free < needed
    {
        return Err(format!(
            "Sparksmith can't replace itself: {} has {} MB free, and the update needs about {} MB.",
            staging_parent.display(),
            free / 1_000_000,
            needed / 1_000_000
        ));
    }
    if matches!(shape, Shape::WindowsFolder(_)) {
        // Each part is renamed aside and the new one renamed in: no swap.
        return Ok(());
    }
    exchanges(staging_parent).map_err(|e| {
        format!(
            "Sparksmith can't replace itself: the file system of {} can't swap two folders in one step ({e}). Download the package and unpack it yourself.",
            staging_parent.display()
        )
    })
}

/// Unpredictable hex suffix for temporary probe files and staging folders
/// (128 bits mixed from OS-seeded `RandomState`, wall time, PID, and a counter).
fn unique_nonce() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let mix = |salt: u64| {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(salt);
        h.write_u64(seq);
        h.write_u32(pid);
        h.write_u128(nanos);
        h.finish()
    };
    format!(
        "{:016x}{:016x}",
        mix(0x9e37_79b9_7f4a_7c15),
        mix(0xbf58_476d_1ce4_e5b9)
    )
}

/// Atomically create a brand-new probe file without following symlinks
/// (`O_CREAT | O_EXCL` on Unix, `CREATE_NEW` on Windows).
fn create_probe_file(path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map(|_| ())
}

fn writable(dir: &Path) -> std::io::Result<()> {
    for _ in 0..8 {
        let probe = dir.join(format!(
            "{STAGING_PREFIX}probe-{}-{}",
            std::process::id(),
            unique_nonce()
        ));
        match create_probe_file(&probe) {
            Ok(()) => return std::fs::remove_file(&probe),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique write probe",
    ))
}

/// Two folders in `dir` exchange in one step.
fn exchanges(dir: &Path) -> Result<(), String> {
    let tag = format!(
        "{STAGING_PREFIX}probe-{}-{}",
        std::process::id(),
        unique_nonce()
    );
    let a = dir.join(format!("{tag}-a"));
    let b = dir.join(format!("{tag}-b"));
    let made = std::fs::create_dir(&a).and_then(|()| std::fs::create_dir(&b));
    let result = made
        .map_err(|e| e.to_string())
        .and_then(|()| exchange(&a, &b));
    let _ = std::fs::remove_dir(&a);
    let _ = std::fs::remove_dir(&b);
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn free_space(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// The room on the disk that holds `dir` (unknown on a network share).
#[cfg(windows)]
fn free_space(dir: &Path) -> Option<u64> {
    // A canonical path is `\\?\C:\…`; the disks are named `C:\`.
    let text = dir.to_string_lossy();
    let dir = match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => dir.to_path_buf(),
    };
    let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
    disks
        .iter()
        .filter(|disk| dir.starts_with(disk.mount_point()))
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map(sysinfo::Disk::available_space)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn free_space(_: &Path) -> Option<u64> {
    None
}

/// The unpacked package holds the programs and the library, and its command
/// line reports `version`: a wrong or damaged package stops here.
fn check_package(folder: &Path, platform: Platform, version: &str) -> Result<(), String> {
    let layout = platform.layout();
    for part in [layout.desktop, layout.cli, layout.library] {
        if !folder.join(part).exists() {
            return Err(format!("the package has no {part}"));
        }
    }
    if platform == Platform::MacosArm64 && !folder.join("Contents/Info.plist").is_file() {
        return Err("the package has no Contents/Info.plist".into());
    }
    let first = reported_version(&folder.join(layout.cli))?;
    if !first.split_whitespace().any(|w| w == version) {
        return Err(format!(
            "the package's program reports “{first}”, not {version}"
        ));
    }
    Ok(())
}

/// The first line `program --version` prints.
fn reported_version(program: &Path) -> Result<String, String> {
    let out = run_for_output(program, &["--version"], Duration::from_secs(30))?;
    Ok(out.lines().next().unwrap_or_default().to_string())
}

/// Run `program args` and its standard output, given up after `limit`.
fn run_for_output(program: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    let spawn = || {
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
    };
    // A program just unpacked can be "busy" for a moment on Linux: another
    // thread of this process that forks before its exec briefly holds the
    // unpacking's write handle. That passes; anything else is an answer.
    let mut tries = 0;
    let mut child = loop {
        match spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 40 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            result => break result,
        }
    }
    .map_err(|e| format!("{} could not start: {e}", program.display()))?;
    // Drain stdout concurrently while waiting so a child writing more than the
    // OS pipe buffer (typically 64 KiB) never deadlocks before exiting.
    const MAX_CAPTURE_BYTES: usize = 64 * 1024;
    let stdout = child.stdout.take();
    let reader = std::thread::Builder::new()
        .name("sparksmith-update-stdout".into())
        .spawn(move || -> Vec<u8> {
            let mut captured = Vec::new();
            if let Some(mut pipe) = stdout {
                use std::io::Read;
                let mut buf = [0u8; 8192];
                loop {
                    match pipe.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let room = MAX_CAPTURE_BYTES.saturating_sub(captured.len());
                            if room > 0 {
                                let keep = n.min(room);
                                if let Some(slice) = buf.get(..keep) {
                                    captured.extend_from_slice(slice);
                                }
                            }
                        }
                    }
                }
            }
            captured
        })
        .map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            format!("{} could not read output: {e}", program.display())
        })?;
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} didn't answer", program.display()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{}: {e}", program.display()));
            }
        }
    }
    let bytes = reader
        .join()
        .map_err(|_| format!("{} output reader failed", program.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Exchange `a` and `b` (both exist) in one step.
pub(crate) fn exchange(a: &Path, b: &Path) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)
            .map_err(|e| format!("swapping {} and {}: {e}", a.display(), b.display()))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err(format!(
            "swapping {} and {} in one step isn't possible here",
            a.display(),
            b.display()
        ))
    }
}

/// `path` with `suffix` after its file name, in the same folder.
fn sibling(path: &Path, suffix: &str) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .ok_or_else(|| format!("{} has no name", path.display()))?;
    Ok(path.with_file_name(format!("{}{suffix}", name.to_string_lossy())))
}

/// The old copy of folder `dir`, kept beside it until the next start.
fn old_folder(dir: &Path) -> Result<PathBuf, String> {
    let name = dir
        .file_name()
        .ok_or_else(|| format!("{} has no name", dir.display()))?;
    Ok(dir.with_file_name(format!(".{}.old", name.to_string_lossy())))
}

/// The steps of one update, each written to the journal before it is taken.
struct Steps<'a> {
    staging: &'a Path,
    journal: Journal,
    before: &'a dyn Fn(&str) -> Result<(), Halt>,
    /// Files made beside their place before a step takes them there.
    made: Vec<PathBuf>,
}

impl Steps<'_> {
    /// Ask the test hook, then write `entry` down.
    fn record(&mut self, name: &str, entry: Entry) -> Result<(), Stop> {
        match (self.before)(name) {
            Ok(()) => {}
            Err(Halt::Fail(why)) => return Err(Stop::Failed(why)),
            Err(Halt::Crash) => return Err(Stop::Crashed),
        }
        self.journal.steps.push(entry);
        self.journal.write(self.staging)?;
        Ok(())
    }

    /// Exchange `target` and `other`.
    fn exchange(&mut self, name: &str, target: &Path, other: &Path) -> Result<(), Stop> {
        let new = id(other).ok_or_else(|| format!("{} can't be read", other.display()))?;
        self.record(
            name,
            Entry::Exchange {
                target: target.into(),
                other: other.into(),
                new,
            },
        )?;
        exchange(target, other)?;
        Ok(())
    }

    /// Rename `from` to `to` (which isn't there).
    fn rename(&mut self, name: &str, from: &Path, to: &Path) -> Result<(), Stop> {
        let new = id(from).ok_or_else(|| format!("{} can't be read", from.display()))?;
        self.record(
            name,
            Entry::Move {
                from: from.into(),
                to: to.into(),
                new,
            },
        )?;
        std::fs::rename(from, to).map_err(|e| format!("{}: {e}", to.display()))?;
        Ok(())
    }

    /// Put `placed` at `target`, the old `target` moved to `old`.
    fn replace(
        &mut self,
        name: &str,
        target: &Path,
        placed: &Path,
        old: &Path,
    ) -> Result<(), Stop> {
        let new = id(placed).ok_or_else(|| format!("{} can't be read", placed.display()))?;
        let had = target.exists();
        self.record(
            name,
            Entry::Replace {
                target: target.into(),
                placed: placed.into(),
                old: had.then(|| old.to_path_buf()),
                new,
            },
        )?;
        if had {
            let _ = std::fs::remove_file(old);
            std::fs::rename(target, old)
                .map_err(|e| format!("moving {} aside: {e}", target.display()))?;
        }
        std::fs::rename(placed, target)
            .map_err(|e| format!("putting the new {} in place: {e}", target.display()))?;
        Ok(())
    }

    /// Every step is taken.
    fn complete(&mut self) -> Result<(), Stop> {
        self.journal.complete = true;
        self.journal.write(self.staging)?;
        Ok(())
    }

    /// A step failed: undo the ones taken, as the next start would.
    fn undo(&self) {
        let _ = journal::roll_back(&self.journal.steps, &exchange);
        for file in &self.made {
            let _ = std::fs::remove_file(file);
        }
    }
}

fn steps<'a>(
    staging: &'a Path,
    version: &str,
    before: &'a dyn Fn(&str) -> Result<(), Halt>,
) -> Steps<'a> {
    Steps {
        staging,
        journal: Journal {
            version: version.to_string(),
            steps: Vec::new(),
            complete: false,
        },
        before,
        made: Vec::new(),
    }
}

/// Run `work` over `steps`; a failure undoes what was taken (a crash, as a
/// test makes it, leaves everything for the next start).
fn guarded(
    steps: &mut Steps<'_>,
    work: impl FnOnce(&mut Steps<'_>) -> Result<(), Stop>,
) -> Result<(), Stop> {
    match work(steps) {
        Ok(()) => steps.complete(),
        Err(Stop::Crashed) => Err(Stop::Crashed),
        Err(failed) => {
            steps.undo();
            Err(failed)
        }
    }
}

/// Folder or macOS `.app` bundle shape: exchange `dir` and the unpacked
/// package in one atomic step, then keep the old copy beside it.
fn swap_folder(
    dir: &Path,
    unpacked: &Path,
    staging: &Path,
    platform: Platform,
    version: &str,
    before: &dyn Fn(&str) -> Result<(), Halt>,
) -> Result<Outcome, Stop> {
    let layout = platform.layout();
    let old = old_folder(dir)?;
    if old.exists() {
        remove_if_ours(&old, layout.desktop);
    }
    if old.exists() {
        return Err(Stop::Failed(format!(
            "{} is in the way of the old copy; move it, then try again",
            old.display()
        )));
    }
    let mut steps = steps(staging, version, before);
    guarded(&mut steps, |steps| {
        steps.exchange("exchange", dir, unpacked)?;
        // `unpacked` now holds the old copy.
        steps.rename("old", unpacked, &old)?;
        Ok(())
    })?;
    let _ = write_marker(&old.join(OLD_MARKER), version);
    Ok(Outcome {
        version: version.to_string(),
        program: dir.join(layout.desktop),
        old_library: old.join(layout.library),
    })
}

/// Installed shape: put the unpacked package's files into `prefix` where
/// `install.sh` puts them.
fn install_into(
    prefix: &Path,
    unpacked: &Path,
    staging: &Path,
    version: &str,
    before: &dyn Fn(&str) -> Result<(), Halt>,
) -> Result<Outcome, Stop> {
    let mut steps = steps(staging, version, before);
    let backups = staging.join("old-files");
    std::fs::create_dir_all(&backups).map_err(|e| format!("{}: {e}", backups.display()))?;
    guarded(&mut steps, |steps| {
        // The library and the licences: exchanged whole.
        for part in ["share/sparksmith", "share/doc/sparksmith"] {
            let installed = prefix.join(part);
            let new = unpacked.join(part);
            if !new.exists() {
                continue;
            }
            if installed.exists() {
                steps.exchange(part, &installed, &new)?;
            } else {
                if let Some(parent) = installed.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("{}: {e}", parent.display()))?;
                }
                steps.rename(part, &new, &installed)?;
            }
        }
        // The two programs: the new one takes the name, the old one stays as
        // `.name.old` (the running program keeps its file).
        for program in [CLI, DESKTOP] {
            let target = prefix.join("bin").join(program);
            let placed = prefix.join("bin").join(format!(".{program}.update"));
            let new = unpacked.join("bin").join(program);
            let _ = std::fs::remove_file(&placed);
            steps.made.push(placed.clone());
            if std::fs::rename(&new, &placed).is_err() {
                // Another file system: copy, then rename.
                std::fs::copy(&new, &placed).map_err(|e| format!("{}: {e}", placed.display()))?;
            }
            set_executable(&placed)?;
            let old = prefix.join("bin").join(format!(".{program}.old"));
            steps.replace(program, &target, &placed, &old)?;
        }
        // The menu entry (Exec at this prefix, as install.sh writes it), the
        // file type and the icon.
        for (at, file) in [DESKTOP_FILE, MIME_FILE, ICON_FILE].iter().enumerate() {
            let Ok(mut content) = std::fs::read(unpacked.join(file)) else {
                continue;
            };
            if *file == DESKTOP_FILE {
                content = with_exec(
                    &String::from_utf8_lossy(&content),
                    &prefix.join("bin").join(DESKTOP),
                )
                .into_bytes();
            }
            let target = prefix.join(file);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            let placed = sibling(&target, ".update")?;
            steps.made.push(placed.clone());
            std::fs::write(&placed, &content).map_err(|e| format!("{}: {e}", placed.display()))?;
            steps.replace(file, &target, &placed, &backups.join(at.to_string()))?;
        }
        Ok(())
    })?;
    refresh_desktop_caches(prefix);
    Ok(Outcome {
        version: version.to_string(),
        program: prefix.join("bin").join(DESKTOP),
        // The exchange left the old library in the unpacked folder.
        old_library: unpacked.join("share/sparksmith/library"),
    })
}

/// Windows folder: each part of the unpacked package (the programs, the
/// library, the licences) takes the place of the part of that name in
/// `dir`, the old part moved into the staging folder. Windows lets a
/// running program be renamed, not deleted, so the old programs wait there
/// until the next start. The programs go last: a step that fails, or a
/// crash, undoes the parts before them, and the copy stays the old one.
fn replace_entries(
    dir: &Path,
    unpacked: &Path,
    staging: &Path,
    version: &str,
    before: &dyn Fn(&str) -> Result<(), Halt>,
) -> Result<Outcome, Stop> {
    let layout = Platform::WindowsX86_64.layout();
    let mut names: Vec<String> = std::fs::read_dir(unpacked)
        .map_err(|e| format!("{}: {e}", unpacked.display()))?
        .map(|entry| {
            entry
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .map_err(|e| format!("{}: {e}", unpacked.display()))
        })
        .collect::<Result<_, _>>()?;
    let rank = |name: &str| match name {
        n if n == layout.cli => 1,
        n if n == layout.desktop => 2,
        _ => 0,
    };
    names.sort_by(|a, b| rank(a).cmp(&rank(b)).then(a.cmp(b)));
    let old = staging.join("old");
    std::fs::create_dir(&old).map_err(|e| format!("{}: {e}", old.display()))?;
    let mut steps = steps(staging, version, before);
    guarded(&mut steps, |steps| {
        for name in &names {
            steps.replace(name, &dir.join(name), &unpacked.join(name), &old.join(name))?;
        }
        Ok(())
    })?;
    Ok(Outcome {
        version: version.to_string(),
        program: dir.join(layout.desktop),
        old_library: old.join(layout.library),
    })
}

/// The desktop file with its `Exec` line starting `program`, as `install.sh`
/// writes it, quoted as the desktop entry specification asks: inside the
/// double quotes `"`, `` ` ``, `$` and `\` are escaped, every backslash is
/// escaped again as a string value, and `%` is doubled.
pub fn with_exec(desktop: &str, program: &Path) -> String {
    let mut quoted = String::new();
    for c in program.display().to_string().chars() {
        match c {
            '"' | '`' | '$' => {
                quoted.push_str("\\\\");
                quoted.push(c);
            }
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    let exec = format!("Exec=\"{quoted}\" %u");
    let mut out: Vec<String> = desktop
        .lines()
        .map(|line| {
            if line.starts_with("Exec=") {
                exec.clone()
            } else {
                line.to_string()
            }
        })
        .collect();
    if !out.iter().any(|l| l.starts_with("Exec=")) {
        out.push(exec);
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

/// As `install.sh` does after placing them: each cache is optional.
fn refresh_desktop_caches(prefix: &Path) {
    for (program, folder) in [
        ("update-mime-database", prefix.join("share/mime")),
        ("update-desktop-database", prefix.join("share/applications")),
    ] {
        let _ = std::process::Command::new(program)
            .arg(&folder)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(not(unix))]
fn set_executable(_: &Path) -> Result<(), String> {
    Ok(())
}

fn write_marker(path: &Path, version: &str) -> Result<(), String> {
    use std::io::Write;
    let marker = serde_json::json!({ "version": version, "pid": std::process::id() });
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(marker.to_string().as_bytes())
        .and_then(|()| file.flush())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// A new staging folder, marked as the updater's.
fn make_staging(staging: &Path, version: &str) -> Result<(), String> {
    remove_staging(staging);
    std::fs::create_dir(staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    write_marker(&staging.join(STAGING_MARKER), version)
}

/// A staging folder the updater made: its name, and its marker inside
/// (never following symlinks).
fn is_staging(path: &Path) -> bool {
    let is_real_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    let has_real_marker =
        std::fs::symlink_metadata(path.join(STAGING_MARKER)).is_ok_and(|m| m.is_file());
    is_real_dir
        && has_real_marker
        && path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(STAGING_PREFIX))
}

/// Delete a staging folder the updater made, and nothing else.
fn remove_staging(staging: &Path) {
    if is_staging(staging) {
        let _ = std::fs::remove_dir_all(staging);
    }
}

/// Delete an old copy, only when the updater moved it aside (its marker and
/// the desktop program are there).
fn remove_if_ours(old: &Path, desktop: &str) {
    if old.join(OLD_MARKER).is_file() && old.join(desktop).exists() {
        let _ = std::fs::remove_dir_all(old);
    }
}

/// At start: what earlier updates left. A journal of steps not completed
/// (a crash) is rolled back first; a completed one is tidied (the old copy,
/// the staging, the old programs) once the installation's program reports
/// this build's version `current`. Only what the updater made goes; nothing
/// is done while another process holds the installation's lock.
pub fn clean_up(shape: &Shape, current: &str) {
    let (Ok(parent), Some(root), Some(platform)) =
        (staging_parent(shape), shape.root(), shape.platform())
    else {
        return;
    };
    let Ok(Some(_lock)) = lock::try_lock(&parent) else {
        return;
    };
    let stagings: Vec<PathBuf> = std::fs::read_dir(&parent)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| is_staging(p))
                .collect()
        })
        .unwrap_or_default();
    let olds = old_things(shape);
    if stagings.is_empty() && !olds.iter().any(|p| p.exists()) {
        return;
    }
    let mut in_doubt = false;
    for staging in &stagings {
        match Journal::read(staging) {
            Some(journal) if !journal.complete => {
                // A crash between steps: back to the copy before.
                if journal::roll_back(&journal.steps, &exchange).is_ok() {
                    remove_staging(staging);
                    remove_placed(shape);
                } else {
                    in_doubt = true;
                }
            }
            Some(_) => {}
            // Nothing was changed: only the download and unpacking were.
            None => {
                remove_staging(staging);
                remove_placed(shape);
            }
        }
    }
    if in_doubt {
        return;
    }
    let layout = platform.layout();
    let ours = reported_version(&root.join(layout.cli))
        .is_ok_and(|line| line.split_whitespace().any(|w| w == current));
    if !ours {
        return;
    }
    for staging in &stagings {
        remove_staging(staging);
    }
    for path in olds {
        if path.is_dir() {
            remove_if_ours(&path, layout.desktop);
        } else if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// The files an installing step makes beside their place before it takes
/// them there: left only by a crash, never the installation's own.
fn remove_placed(shape: &Shape) {
    let Shape::Installed(prefix) = shape else {
        return;
    };
    let programs = [CLI, DESKTOP].map(|p| prefix.join("bin").join(format!(".{p}.update")));
    let files = [DESKTOP_FILE, MIME_FILE, ICON_FILE].map(|f| prefix.join(format!("{f}.update")));
    for file in programs.iter().chain(&files) {
        let _ = std::fs::remove_file(file);
    }
}

/// The old copy or the old programs an update leaves (a Windows folder's
/// old parts are inside the staging folder).
fn old_things(shape: &Shape) -> Vec<PathBuf> {
    match shape {
        Shape::Folder(dir) | Shape::MacosApp(dir) => old_folder(dir).into_iter().collect(),
        Shape::Installed(prefix) => [CLI, DESKTOP]
            .iter()
            .flat_map(|p| [format!(".{p}.old"), format!(".{p}.update")])
            .map(|n| prefix.join("bin").join(n))
            .collect(),
        Shape::WindowsFolder(_) | Shape::Other => Vec::new(),
    }
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;

#[cfg(test)]
mod progress_tests {
    use super::*;

    #[test]
    fn default_progress_handles_zero_elapsed_and_unknown_total() {
        let p = Progress::default();
        assert_eq!(p.step(), Step::Checking);
        assert_eq!(p.elapsed_ms(), 0);
        assert_eq!(p.fraction(), None);
        assert_eq!(p.speed_bytes_per_sec(), None);
        assert_eq!(p.eta_secs(), None);

        // Zero elapsed time must not divide by zero or report bogus speed/ETA.
        p.set_step(Step::Downloading);
        p.record_transfer(4_000_000, Some(20_000_000), Duration::ZERO);
        assert_eq!(p.fraction(), Some(0.2));
        assert_eq!(p.speed_bytes_per_sec(), None);
        assert_eq!(p.eta_secs(), None);
    }

    #[test]
    fn download_telemetry_computes_fraction_speed_and_eta() {
        let p = Progress::default();
        p.set_step(Step::Downloading);
        // 10 MB in 2 s => 5 MB/s, 30 MB remaining => 6 s ETA.
        p.record_transfer(10_000_000, Some(40_000_000), Duration::from_secs(2));
        assert_eq!(p.elapsed_ms(), 2_000);
        assert_eq!(p.fraction(), Some(0.25));
        assert_eq!(p.speed_bytes_per_sec(), Some(5_000_000));
        assert_eq!(p.eta_secs(), Some(6));

        // 1 s later, 10 MB more (inst = 10 MB/s) => EMA: 0.7 * 5 + 0.3 * 10 = 6.5 MB/s.
        // Remaining = 20 MB => ceil(20 / 6.5) = 4 s.
        p.record_transfer(20_000_000, None, Duration::from_secs(3));
        assert_eq!(p.fraction(), Some(0.5));
        assert_eq!(p.speed_bytes_per_sec(), Some(6_500_000));
        assert_eq!(p.eta_secs(), Some(4));

        // Completion reports fraction = 1.0 and ETA = 0 s.
        p.record_transfer(40_000_000, None, Duration::from_secs(6));
        assert_eq!(p.fraction(), Some(1.0));
        assert_eq!(p.eta_secs(), Some(0));
    }

    #[test]
    fn unknown_total_reports_speed_but_none_for_fraction_and_eta() {
        let p = Progress::default();
        p.set_step(Step::Downloading);
        p.record_transfer(5_000_000, None, Duration::from_secs(1));
        assert_eq!(p.fraction(), None);
        assert_eq!(p.speed_bytes_per_sec(), Some(5_000_000));
        assert_eq!(p.eta_secs(), None);
    }

    #[test]
    fn over_total_clamps_fraction_to_one_and_zero_eta() {
        let p = Progress::default();
        p.set_step(Step::Downloading);
        p.record_transfer(12_000_000, Some(10_000_000), Duration::from_secs(2));
        assert_eq!(p.fraction(), Some(1.0));
        assert_eq!(p.speed_bytes_per_sec(), Some(6_000_000));
        assert_eq!(p.eta_secs(), Some(0));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn run_for_output_drains_over_64kib_without_deadlocking()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let script = dir.path().join("noisy.sh");
        // Emit >128 KiB to stdout (larger than the typical 64 KiB OS pipe buffer).
        // Without concurrent draining, waiting for exit before reading deadlocks.
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf 'Sparksmith 0.1.0-alpha.3\\n'\nhead -c 131072 /dev/zero | tr '\\0' 'x'\n",
        )?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;

        let out = run_for_output(&script, &[], Duration::from_secs(5))?;
        assert_eq!(out.lines().next(), Some("Sparksmith 0.1.0-alpha.3"));
        assert_eq!(
            out.len(),
            64 * 1024,
            "captured output must be bounded at 64 KiB"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn write_probe_and_staging_refuse_symlink_clobber() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, b"do not clobber")?;

        // 1. Pre-create a symlink at the old predictable probe name.
        let predictable = dir
            .path()
            .join(format!("{STAGING_PREFIX}probe-{}", std::process::id()));
        std::os::unix::fs::symlink(&victim, &predictable)?;

        // writable() uses an unpredictable name + O_EXCL and leaves victim untouched.
        writable(dir.path())?;
        assert_eq!(std::fs::read(&victim)?, b"do not clobber");
        assert!(
            std::fs::symlink_metadata(&predictable)?
                .file_type()
                .is_symlink()
        );

        // 2. Even if the exact path collides with a symlink, create_probe_file refuses
        // with AlreadyExists instead of following the symlink.
        let err = create_probe_file(&predictable)
            .err()
            .ok_or("create_probe_file must refuse existing symlink")?;
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&victim)?, b"do not clobber");

        // 3. Staging folder symlink pointing to a victim dir containing a fake marker
        // must not be treated as our staging dir or deleted/clobbered.
        let victim_dir = dir.path().join("victim_dir");
        std::fs::create_dir(&victim_dir)?;
        std::fs::write(victim_dir.join("important.txt"), b"keep")?;
        std::fs::write(victim_dir.join(STAGING_MARKER), b"{}")?;
        let symlink_stage = dir.path().join(format!("{STAGING_PREFIX}symlink-stage"));
        std::os::unix::fs::symlink(&victim_dir, &symlink_stage)?;
        assert!(!is_staging(&symlink_stage));
        assert!(make_staging(&symlink_stage, "0.2.0").is_err());
        assert_eq!(std::fs::read(victim_dir.join("important.txt"))?, b"keep");
        Ok(())
    }

    #[test]
    fn comparable_semver_ignores_build_metadata_during_recheck()
    -> Result<(), Box<dyn std::error::Error>> {
        let base = crate::release::parse_version("0.1.0-alpha.3").ok_or("base")?;
        let with_build = crate::release::parse_version("0.1.0-alpha.3+build.99").ok_or("build")?;
        let newer = crate::release::parse_version("0.1.0-alpha.4").ok_or("newer")?;

        // Demonstrate why raw semver::Version comparison was buggy (build metadata
        // makes `with_build > base` true in semver 1.x), while comparable() ignores it.
        assert!(with_build > base);
        assert!(comparable(&with_build) <= comparable(&base));
        assert!(comparable(&newer) > comparable(&with_build));
        Ok(())
    }

    #[test]
    fn with_exec_uses_percent_u_for_deep_links() {
        let entry = "[Desktop Entry]\nName=Sparksmith\nExec=sparksmith-desktop %f\nMimeType=x-scheme-handler/sparksmith;\n";
        let updated = with_exec(entry, Path::new("/opt/sparksmith/bin/sparksmith-desktop"));
        assert!(
            updated.contains("Exec=\"/opt/sparksmith/bin/sparksmith-desktop\" %u\n"),
            "desktop Exec line must use %u for sparksmith:// deep links, got:\n{updated}"
        );
        assert!(
            !updated.contains("%f"),
            "desktop Exec line must not retain %f:\n{updated}"
        );
    }
}
