//! Update now: download the package that fits this installation, verify it,
//! unpack it beside the installation and swap it in by renames.
//!
//! Two Linux installations are updated in place ([`Shape`]):
//! - **Folder**: run from the unpacked package `D` (`D/bin/sparksmith-desktop`
//!   beside `D/install.sh`). `D` and the unpacked new folder are exchanged in
//!   one step (`renameat2(RENAME_EXCHANGE)`, else two renames with
//!   rollback); `D` keeps its name and the old copy waits beside it as
//!   `.<name>.old` until the next start.
//! - **Installed**: copied into a prefix `P` by `install.sh`
//!   (`P/bin/sparksmith-desktop`, `P/share/sparksmith/library`). Sparksmith's
//!   files in `P` are replaced as `install.sh` places them, each step undone if
//!   a later one fails; the menu entry is written with `Exec` at `P/bin`.
//!
//! The running program keeps its files either way (a rename leaves the open
//! file intact), and the session reads its own library from where the old
//! copy now is ([`Outcome::old_library`]) until it restarts.
//!
//! Before anything is fetched, the places to write must be writable and have
//! room. The download must match `SHA256SUMS.txt` (signed, once the project
//! signs, [`crate::verify`]); a mismatch deletes it and changes nothing. The
//! unpacked package must hold the programs, and its command line must report
//! the release's version. The swap with rollback is adapted from Solidcraft's
//! updater (`update/install.rs`, revision `f504c82216`, MIT option).

use crate::net::{Download, FetchError, Get};
use crate::release::{Release, offered, parse_list};
use crate::verify::{
    MAX_SUMS, PUBLIC_KEY, SUMS, SUMS_SIG, expected_sha256, sha256_file, verify_signature,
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
/// The menu entry, file type and icon `install.sh` places in a prefix.
const DESKTOP_FILE: &str = "share/applications/io.sparksmith.app.desktop";
const MIME_FILE: &str = "share/mime/packages/io.sparksmith.app.xml";
const ICON_FILE: &str = "share/icons/hicolor/scalable/apps/io.sparksmith.app.svg";

/// How this copy is installed, which decides how it is updated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shape {
    /// The unpacked package folder.
    Folder(PathBuf),
    /// A prefix `install.sh` copied it into.
    Installed(PathBuf),
    /// Neither (a build from source, another package): no Update now.
    Other,
}

impl Shape {
    /// Update now can replace this installation.
    pub fn updates_in_place(&self) -> bool {
        !matches!(self, Shape::Other)
    }
}

/// The installation of the program at `exe` (its canonical path).
pub fn detect(exe: &Path) -> Shape {
    if !cfg!(target_os = "linux") || exe.file_name().is_none_or(|n| n != DESKTOP) {
        return Shape::Other;
    }
    let Some(root) = exe
        .parent()
        .filter(|b| b.file_name().is_some_and(|n| n == "bin"))
        .and_then(Path::parent)
    else {
        return Shape::Other;
    };
    if !root.join("share/sparksmith/library").is_dir() {
        return Shape::Other;
    }
    if root.join("install.sh").is_file() {
        Shape::Folder(root.to_path_buf())
    } else {
        Shape::Installed(root.to_path_buf())
    }
}

/// The package a release carries for this system, by its fixed name.
pub fn asset_name(version: &str) -> Option<String> {
    Some(format!("{}.tar.xz", top_folder(version)?))
}

/// The folder the package unpacks to.
pub fn top_folder(version: &str) -> Option<String> {
    let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-x86_64",
        _ => return None,
    };
    Some(format!(
        "{}-{version}-{platform}",
        sparksmith_core::product::SHORT_NAME
    ))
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

/// A running update's progress, shared with the window.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub cancel: AtomicBool,
    step: AtomicU8,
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

    fn at(&self, step: Step) -> Result<(), String> {
        self.step.store(step as u8, Ordering::Relaxed);
        if self.cancelled() {
            Err("cancelled".into())
        } else {
            Ok(())
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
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

/// Check the newest release again, then download, verify, unpack and swap
/// in the one this build at `current` is offered (or `release` when the
/// check fails). Runs on a background thread.
pub fn run(
    release: &Release,
    current: &str,
    shape: &Shape,
    net: &Net,
    progress: &Progress,
) -> Result<Outcome, String> {
    run_with(release, current, shape, net, progress, &|_| Ok(()))
}

/// [`run`], with `before(step)` called before each installing step; a test
/// makes it fail to see the rollback.
pub(crate) fn run_with(
    release: &Release,
    current: &str,
    shape: &Shape,
    net: &Net,
    progress: &Progress,
    before: &dyn Fn(&str) -> Result<(), String>,
) -> Result<Outcome, String> {
    progress.at(Step::Checking)?;
    if !shape.updates_in_place() {
        return Err("this installation can't replace itself; download the package instead".into());
    }
    let release = match (net.get)(crate::RELEASES_API, crate::release::MAX_LIST_BYTES)
        .and_then(|body| parse_list(&body))
    {
        Ok(list) => offered(&list, current)
            .filter(|newest| newest.version > release.version)
            .cloned()
            .unwrap_or_else(|| release.clone()),
        Err(_) => release.clone(),
    };
    let version = release.version_text();
    let name = asset_name(&version).ok_or("there's no package of Sparksmith for this system")?;
    let top = top_folder(&version).ok_or("there's no package of Sparksmith for this system")?;
    let asset = release
        .asset(&name)
        .ok_or_else(|| format!("{} has no package {name}", release.tag))?;
    if asset.size > MAX_PACKAGE {
        return Err(format!("{name} is too large ({} bytes)", asset.size));
    }
    let staging_parent = staging_parent(shape)?;
    preflight(shape, &staging_parent, asset.size)?;
    let sums_url = release
        .asset(SUMS)
        .map(|a| a.url.clone())
        .ok_or_else(|| format!("{} has no {SUMS}", release.tag))?;
    let sums = get(net, progress, &sums_url).map_err(|e| format!("{SUMS}: {e}"))?;
    if let Some(key) = PUBLIC_KEY {
        let sig_url = release
            .asset(SUMS_SIG)
            .map(|a| a.url.clone())
            .ok_or_else(|| format!("{} isn't signed (it has no {SUMS_SIG})", release.tag))?;
        let signature = get(net, progress, &sig_url).map_err(|e| format!("{SUMS_SIG}: {e}"))?;
        verify_signature(
            &sums,
            &String::from_utf8_lossy(&signature),
            key,
            &release.tag,
        )?;
    }
    let expected = expected_sha256(&String::from_utf8_lossy(&sums), &name)
        .ok_or_else(|| format!("{SUMS} doesn't list {name}"))?;

    let staging = staging_parent.join(format!("{STAGING_PREFIX}{version}"));
    remove_staging(&staging);
    std::fs::create_dir(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    let result = (|| {
        progress.at(Step::Downloading)?;
        let package = staging.join(&name);
        progress.total.store(asset.size, Ordering::Relaxed);
        let report = |done: u64, total: Option<u64>| {
            progress.done.store(done, Ordering::Relaxed);
            if let Some(total) = total {
                progress.total.store(total, Ordering::Relaxed);
            }
            !progress.cancelled() && done <= MAX_PACKAGE
        };
        (net.download)(&asset.url, &package, &report).map_err(|e| format!("{name}: {e}"))?;
        progress.at(Step::Verifying)?;
        let actual = sha256_file(&package)?;
        if actual != expected {
            return Err(format!(
                "{name} doesn't match {SUMS} (got {actual}, expected {expected}); it was deleted"
            ));
        }
        progress.at(Step::Unpacking)?;
        let unpacked = crate::unpack::unpack_tar_xz(&package, &staging.join("new"), &top, &|| {
            progress.cancelled()
        })?;
        let _ = std::fs::remove_file(&package);
        check_package(&unpacked, &version)?;
        progress.at(Step::Installing)?;
        match shape {
            Shape::Folder(dir) => swap_folder(dir, &unpacked, &staging, &version, before),
            Shape::Installed(prefix) => install_into(prefix, &unpacked, &staging, &version, before),
            Shape::Other => Err("this installation can't replace itself".into()),
        }
    })();
    if result.is_err() {
        remove_staging(&staging);
    }
    result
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
/// system, so the swap is renames.
fn staging_parent(shape: &Shape) -> Result<PathBuf, String> {
    match shape {
        Shape::Folder(dir) => dir
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| format!("{} has no folder around it", dir.display())),
        Shape::Installed(prefix) => Ok(prefix.join("share")),
        Shape::Other => Err("this installation can't replace itself".into()),
    }
}

/// The places to write are writable and have room, before anything is
/// fetched.
fn preflight(shape: &Shape, staging_parent: &Path, size: u64) -> Result<(), String> {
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
    if let Some(free) = free_space(staging_parent)
        && free < needed
    {
        return Err(format!(
            "Sparksmith can't replace itself: {} has {} MB free, and the update needs about {} MB.",
            staging_parent.display(),
            free / 1_000_000,
            needed / 1_000_000
        ));
    }
    Ok(())
}

fn writable(dir: &Path) -> std::io::Result<()> {
    let probe = dir.join(format!("{STAGING_PREFIX}probe-{}", std::process::id()));
    std::fs::File::create(&probe)?;
    std::fs::remove_file(&probe)
}

#[cfg(target_os = "linux")]
fn free_space(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(not(target_os = "linux"))]
fn free_space(_: &Path) -> Option<u64> {
    None
}

/// The unpacked package holds the programs and the library, and its command
/// line reports `version`: a wrong or damaged package stops here.
fn check_package(folder: &Path, version: &str) -> Result<(), String> {
    for part in [
        format!("bin/{DESKTOP}"),
        format!("bin/{CLI}"),
        "share/sparksmith/library".into(),
    ] {
        if !folder.join(&part).exists() {
            return Err(format!("the package has no {part}"));
        }
    }
    let reported = run_for_output(
        &folder.join("bin").join(CLI),
        &["--version"],
        Duration::from_secs(30),
    )?;
    let first = reported.lines().next().unwrap_or_default();
    if !first.split_whitespace().any(|w| w == version) {
        return Err(format!(
            "the package's program reports “{first}”, not {version}"
        ));
    }
    Ok(())
}

/// Run `program args` and its standard output, given up after `limit`.
fn run_for_output(program: &Path, args: &[&str], limit: Duration) -> Result<String, String> {
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("{} could not start: {e}", program.display()))?;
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
            Err(e) => return Err(format!("{}: {e}", program.display())),
        }
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        use std::io::Read;
        let _ = (&mut stdout).take(64 * 1024).read_to_string(&mut out);
    }
    Ok(out)
}

/// Exchange `a` and `b` (both exist) in one step; where the file system
/// can't, by two renames that are undone on failure.
pub(crate) fn exchange(a: &Path, b: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        match renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE) {
            Ok(()) => return Ok(()),
            Err(e)
                if e == rustix::io::Errno::INVAL
                    || e == rustix::io::Errno::NOSYS
                    || e == rustix::io::Errno::OPNOTSUPP => {}
            Err(e) => return Err(format!("swapping {} and {}: {e}", a.display(), b.display())),
        }
    }
    exchange_by_renames(a, b)
}

pub(crate) fn exchange_by_renames(a: &Path, b: &Path) -> Result<(), String> {
    let aside = sibling(a, ".swap")?;
    std::fs::rename(a, &aside).map_err(|e| format!("moving {} aside: {e}", a.display()))?;
    if let Err(e) = std::fs::rename(b, a) {
        let _ = std::fs::rename(&aside, a);
        return Err(format!("putting {} in place: {e}", a.display()));
    }
    if let Err(e) = std::fs::rename(&aside, b) {
        let _ = std::fs::rename(a, b);
        let _ = std::fs::rename(&aside, a);
        return Err(format!("moving the old {} away: {e}", a.display()));
    }
    Ok(())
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

/// Folder shape: exchange `dir` and the unpacked package, then keep the old
/// copy beside it.
fn swap_folder(
    dir: &Path,
    unpacked: &Path,
    staging: &Path,
    version: &str,
    before: &dyn Fn(&str) -> Result<(), String>,
) -> Result<Outcome, String> {
    let old = old_folder(dir)?;
    if old.exists() {
        remove_if_ours(&old);
    }
    before("exchange")?;
    exchange(dir, unpacked)?;
    // `unpacked` now holds the old copy.
    let kept = match std::fs::rename(unpacked, &old) {
        Ok(()) => old,
        Err(_) => unpacked.to_path_buf(),
    };
    if kept != unpacked {
        remove_staging(staging);
    }
    Ok(Outcome {
        version: version.to_string(),
        program: dir.join("bin").join(DESKTOP),
        old_library: kept.join("share/sparksmith/library"),
    })
}

/// One step of an installation into a prefix, and how to undo it.
enum Undo {
    Exchanged(PathBuf, PathBuf),
    Moved {
        from: PathBuf,
        to: PathBuf,
    },
    Program {
        target: PathBuf,
        old: Option<PathBuf>,
    },
    File {
        target: PathBuf,
        backup: Option<PathBuf>,
    },
}

fn undo(done: Vec<Undo>) {
    for step in done.into_iter().rev() {
        match step {
            Undo::Exchanged(a, b) => {
                let _ = exchange(&a, &b);
            }
            Undo::Moved { from, to } => {
                let _ = std::fs::rename(&to, &from);
            }
            Undo::Program { target, old } => match old {
                Some(old) => {
                    let _ = std::fs::rename(&old, &target);
                }
                None => {
                    let _ = std::fs::remove_file(&target);
                }
            },
            Undo::File { target, backup } => match backup {
                Some(backup) => {
                    let _ = std::fs::rename(&backup, &target);
                }
                None => {
                    let _ = std::fs::remove_file(&target);
                }
            },
        }
    }
}

/// Installed shape: put the unpacked package's files into `prefix` where
/// `install.sh` puts them, undoing every step if a later one fails.
fn install_into(
    prefix: &Path,
    unpacked: &Path,
    staging: &Path,
    version: &str,
    before: &dyn Fn(&str) -> Result<(), String>,
) -> Result<Outcome, String> {
    let mut done = Vec::new();
    let result = install_steps(prefix, unpacked, staging, before, &mut done);
    if let Err(e) = result {
        undo(done);
        return Err(e);
    }
    refresh_desktop_caches(prefix);
    Ok(Outcome {
        version: version.to_string(),
        program: prefix.join("bin").join(DESKTOP),
        // The exchange left the old library in the unpacked folder.
        old_library: unpacked.join("share/sparksmith/library"),
    })
}

fn install_steps(
    prefix: &Path,
    unpacked: &Path,
    staging: &Path,
    before: &dyn Fn(&str) -> Result<(), String>,
    done: &mut Vec<Undo>,
) -> Result<(), String> {
    // The library and the licences: exchanged whole.
    for part in ["share/sparksmith", "share/doc/sparksmith"] {
        before(part)?;
        let installed = prefix.join(part);
        let new = unpacked.join(part);
        if !new.exists() {
            continue;
        }
        if installed.exists() {
            exchange(&installed, &new)?;
            done.push(Undo::Exchanged(installed, new));
        } else {
            if let Some(parent) = installed.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            std::fs::rename(&new, &installed)
                .map_err(|e| format!("{}: {e}", installed.display()))?;
            done.push(Undo::Moved {
                from: new,
                to: installed,
            });
        }
    }
    // The two programs: the new one takes the name, the old one stays as
    // `.name.old` (the running program keeps its file).
    for program in [CLI, DESKTOP] {
        before(program)?;
        let target = prefix.join("bin").join(program);
        let placed = prefix.join("bin").join(format!(".{program}.update"));
        let new = unpacked.join("bin").join(program);
        if std::fs::rename(&new, &placed).is_err() {
            // Another file system: copy, then rename.
            std::fs::copy(&new, &placed).map_err(|e| format!("{}: {e}", placed.display()))?;
        }
        set_executable(&placed)?;
        let old = prefix.join("bin").join(format!(".{program}.old"));
        let had = target.exists();
        if had {
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&target, &old)
                .map_err(|e| format!("moving {} aside: {e}", target.display()))?;
        }
        if let Err(e) = std::fs::rename(&placed, &target) {
            if had {
                let _ = std::fs::rename(&old, &target);
            }
            let _ = std::fs::remove_file(&placed);
            return Err(format!(
                "putting the new {} in place: {e}",
                target.display()
            ));
        }
        done.push(Undo::Program {
            target,
            old: had.then_some(old),
        });
    }
    // The menu entry (Exec at this prefix, as install.sh writes it), the
    // file type and the icon.
    let backups = staging.join("old-files");
    std::fs::create_dir_all(&backups).map_err(|e| format!("{}: {e}", backups.display()))?;
    for (at, file) in [DESKTOP_FILE, MIME_FILE, ICON_FILE].iter().enumerate() {
        before(file)?;
        let from = unpacked.join(file);
        let Ok(mut content) = std::fs::read(&from) else {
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
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let temporary = sibling(&target, ".update")?;
        std::fs::write(&temporary, &content)
            .map_err(|e| format!("{}: {e}", temporary.display()))?;
        let backup = backups.join(at.to_string());
        let had = target.exists();
        if had {
            std::fs::rename(&target, &backup).map_err(|e| format!("{}: {e}", target.display()))?;
        }
        if let Err(e) = std::fs::rename(&temporary, &target) {
            if had {
                let _ = std::fs::rename(&backup, &target);
            }
            let _ = std::fs::remove_file(&temporary);
            return Err(format!("{}: {e}", target.display()));
        }
        done.push(Undo::File {
            target,
            backup: had.then_some(backup),
        });
    }
    Ok(())
}

/// The desktop file with its `Exec` line starting `program`, as `install.sh`
/// writes it (`Exec="<program>" %f`).
pub fn with_exec(desktop: &str, program: &Path) -> String {
    let exec = format!("Exec=\"{}\" %f", program.display());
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

/// Delete a staging folder an update made (only a folder with that name).
fn remove_staging(staging: &Path) {
    if staging
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with(STAGING_PREFIX))
        && staging.is_dir()
    {
        let _ = std::fs::remove_dir_all(staging);
    }
}

/// Delete an old copy, only when it is one (it holds the desktop program).
fn remove_if_ours(old: &Path) {
    if old.join("bin").join(DESKTOP).exists() {
        let _ = std::fs::remove_dir_all(old);
    }
}

/// At start: delete what an earlier update left (the old copy, staging
/// folders, the old programs), never anything else.
pub fn clean_up(shape: &Shape) {
    let (staging_parent, extra): (Option<PathBuf>, Vec<PathBuf>) = match shape {
        Shape::Folder(dir) => (
            dir.parent().map(Path::to_path_buf),
            old_folder(dir).into_iter().collect(),
        ),
        Shape::Installed(prefix) => (
            Some(prefix.join("share")),
            [CLI, DESKTOP]
                .iter()
                .flat_map(|p| [format!(".{p}.old"), format!(".{p}.update")])
                .map(|n| prefix.join("bin").join(n))
                .collect(),
        ),
        Shape::Other => return,
    };
    for path in extra {
        if path.is_dir() {
            remove_if_ours(&path);
        } else if path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Some(parent) = staging_parent
        && let Ok(entries) = std::fs::read_dir(&parent)
    {
        for entry in entries.flatten() {
            remove_staging(&entry.path());
        }
    }
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
