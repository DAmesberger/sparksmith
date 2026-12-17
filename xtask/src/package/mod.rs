//! `cargo xtask package [--out DIR] [--release] [--target TRIPLE]`: the download
//! for the host system or an explicit `--target` (for example
//! `x86_64-pc-windows-msvc` cross-compiled on Linux via `cargo-xwin`, or
//! `x86_64-unknown-linux-gnu.2.35` via `cargo-zigbuild`), named
//! `sparksmith-<version>-<system>`. `--release` (the release workflow) makes
//! the programs check for updates (`SPARKSMITH_RELEASE`); a package made
//! without it never checks.
//!
//! One archive with the app, the command line, the shipped library and every
//! notice: a tar.xz with a menu entry and a file type on Linux, a zip on
//! Windows, and on macOS Sparksmith.app in a disk image (for people) and in a
//! zip (for the updater), signed with a Developer ID and notarized when one is
//! configured, else ad hoc ([`signing`]). The programs are built with the
//! `dist` profile. Nothing is published. The licence gates run first. `docs/packages.md` has the rest.
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "macos", test))]
mod macos_dylibs;
mod notices;
#[cfg(any(target_os = "macos", test))]
mod signing;

use crate::{Result, brand_crates, cargo_metadata_target, licences, root};
use sparksmith_core::product;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The programs: their packages and their binaries.
const PROGRAMS: [(&str, &str); 2] = [
    ("sparksmith", "sparksmith-desktop"),
    ("sparksmith-cli", product::SHORT_NAME),
];
const PROFILE: &str = "dist";
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Licence files of the repository that every package holds.
const OWN_NOTICES: [&str; 7] = [
    "LICENSE",
    "LICENSE-AGPL-3.0",
    "COMMERCIAL-LICENSE.md",
    "LICENSE-MIT",
    "LICENSE-APACHE",
    "NOTICE",
    "ATTRIBUTION.md",
];
/// The file of the crates' licences and notices.
const THIRD_PARTY: &str = "THIRD-PARTY-NOTICES.txt";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetOs {
    Linux,
    Windows,
    Macos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BuildDriver {
    Cargo,
    CargoXwin,
    CargoZigbuild,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TargetSpec {
    /// Target passed to the build driver (may include a zigbuild glibc suffix).
    build_triple: String,
    /// Canonical rustc / `cargo metadata` target triple (no glibc suffix).
    rustc_triple: String,
    os: TargetOs,
    platform: &'static str,
    driver: BuildDriver,
    max_glibc: Option<(u32, u32)>,
}

impl TargetSpec {
    fn resolve(requested: Option<&str>, host_triple: &str, host_os: &str) -> Result<Self> {
        let raw = requested.unwrap_or(host_triple);
        if raw == "x86_64-pc-windows-msvc" {
            let driver = if host_os == "windows" {
                BuildDriver::Cargo
            } else {
                BuildDriver::CargoXwin
            };
            return Ok(Self {
                build_triple: raw.to_owned(),
                rustc_triple: raw.to_owned(),
                os: TargetOs::Windows,
                platform: "windows-x86_64",
                driver,
                max_glibc: None,
            });
        }
        if raw == "x86_64-unknown-linux-gnu" {
            if host_os != "linux" {
                return Err("Linux packages require a Linux host".into());
            }
            return Ok(Self {
                build_triple: raw.to_owned(),
                rustc_triple: raw.to_owned(),
                os: TargetOs::Linux,
                platform: "linux-x86_64",
                driver: BuildDriver::Cargo,
                max_glibc: None,
            });
        }
        if let Some(glibc_suffix) = raw.strip_prefix("x86_64-unknown-linux-gnu.") {
            if host_os != "linux" {
                return Err("Linux packages require a Linux host".into());
            }
            let max_glibc = parse_glibc_suffix(glibc_suffix).ok_or_else(|| {
                format!("invalid glibc version suffix in target `{raw}`; expected e.g. x86_64-unknown-linux-gnu.2.35")
            })?;
            return Ok(Self {
                build_triple: raw.to_owned(),
                rustc_triple: "x86_64-unknown-linux-gnu".to_owned(),
                os: TargetOs::Linux,
                platform: "linux-x86_64",
                driver: BuildDriver::CargoZigbuild,
                max_glibc: Some(max_glibc),
            });
        }
        if raw == "aarch64-apple-darwin" {
            if host_os != "macos" {
                return Err("macOS packages require a macOS host".into());
            }
            return Ok(Self {
                build_triple: raw.to_owned(),
                rustc_triple: raw.to_owned(),
                os: TargetOs::Macos,
                platform: "macos-arm64",
                driver: BuildDriver::Cargo,
                max_glibc: None,
            });
        }
        Err(format!(
            "unsupported package target `{raw}`; supported: \
             x86_64-unknown-linux-gnu, x86_64-unknown-linux-gnu.2.35, \
             x86_64-pc-windows-msvc, aarch64-apple-darwin"
        )
        .into())
    }

    fn exe(&self, name: &str) -> String {
        match self.os {
            TargetOs::Windows => format!("{name}.exe"),
            TargetOs::Linux | TargetOs::Macos => name.to_owned(),
        }
    }
}

fn parse_glibc_suffix(suffix: &str) -> Option<(u32, u32)> {
    let mut parts = suffix.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor))
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let usage = "usage: cargo xtask package [--out DIR] [--release] [--target TRIPLE]";
    let mut out = None;
    let mut release = false;
    let mut requested_target = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--out" => out = Some(PathBuf::from(rest.next().ok_or(usage)?)),
            "--release" => release = true,
            "--target" => requested_target = Some(rest.next().ok_or(usage)?.clone()),
            _ => return Err(usage.into()),
        }
    }
    let host_triple = host()?;
    let target = TargetSpec::resolve(
        requested_target.as_deref(),
        &host_triple,
        std::env::consts::OS,
    )?;
    licences::check()?;
    brand_crates::check()?;
    // Read before the long build: a release that asks for Developer ID and
    // lacks it stops here.
    #[cfg(target_os = "macos")]
    let signing = if target.os == TargetOs::Macos {
        signing::Signing::from(|name| std::env::var(name).ok())?
    } else {
        signing::Signing::from(|_| None)?
    };
    let root = root()?;
    let commit = commit(&root)?;
    let built = build(&root, &target, &commit, release)?;
    let out = match out {
        Some(dir) => dir,
        None => cargo_metadata_target()?.join("package"),
    };
    fs::create_dir_all(&out)?;
    let work = tempfile::tempdir_in(&out)?;
    let package = Package {
        root: &root,
        built: &built,
        target: &target,
        notices: notices::text(&target.rustc_triple)?,
        version: format!("{VERSION} ({commit})"),
        commit: &commit,
        #[cfg(target_os = "macos")]
        signing,
    };
    // A fixed name for each version and system: the updater looks for it
    // (`sparksmith_update::install::asset_name`). The commit is in the README
    // and in the programs' version.
    let name = format!("{}-{VERSION}-{}", product::SHORT_NAME, target.platform);
    let archives = package.make_for_target(&work.path().join(&name), &out, &name)?;
    for archive in &archives {
        println!(
            "{}: {} bytes",
            archive.display(),
            fs::metadata(archive)?.len()
        );
    }
    for (_, binary) in PROGRAMS {
        let file = built.join(target.exe(binary));
        println!("{binary}: {} bytes", fs::metadata(&file)?.len());
    }
    Ok(())
}

fn output(command: &mut Command) -> Result<String> {
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!("{command:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// The target triple of this machine's compiler.
fn host() -> Result<String> {
    let version = output(Command::new("rustc").arg("-vV"))?;
    version
        .lines()
        .find_map(|l| l.strip_prefix("host: "))
        .map(str::to_owned)
        .ok_or_else(|| "rustc names no host".into())
}

/// The commit packaged, with `-dirty` when the tree differs from it.
/// Honours a pre-set `SPARKSMITH_COMMIT` (for example on remote build-runner
/// snapshots that omit `.git`).
fn commit(root: &Path) -> Result<String> {
    if let Ok(explicit) = std::env::var("SPARKSMITH_COMMIT") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
    }
    let git = |args: &[&str]| output(Command::new("git").args(args).current_dir(root));
    let commit = git(&["rev-parse", "--short=10", "HEAD"])?;
    let changed = !git(&["status", "--porcelain"])?.is_empty();
    Ok(if changed {
        format!("{commit}-dirty")
    } else {
        commit
    })
}

/// Build the programs for `target`; the folder they are in.
fn build(root: &Path, target: &TargetSpec, commit: &str, release: bool) -> Result<PathBuf> {
    // No path of the machine that built it: panic messages would name them.
    let mut flags = vec![remap(root, ".")];
    for (variable, folder) in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")] {
        let home = std::env::var_os(variable).map(PathBuf::from).or_else(|| {
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
            Some(Path::new(&home).join(folder))
        });
        if let Some(home) = home {
            flags.push(remap(&home, folder));
        }
    }
    match target.os {
        TargetOs::Windows => {
            // No Visual C++ runtime to install first.
            flags.push("-Ctarget-feature=+crt-static".to_owned());
        }
        TargetOs::Linux => {
            // The loader of every distribution; a Nix compiler names its own.
            flags.push("-Clink-arg=-Wl,--dynamic-linker=/lib64/ld-linux-x86-64.so.2".to_owned());
        }
        TargetOs::Macos => {}
    }
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    match target.driver {
        BuildDriver::Cargo => {
            command.arg("build");
        }
        BuildDriver::CargoXwin => {
            command.args(["xwin", "build"]);
            command.env_remove("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER");
            if std::env::var_os("XWIN_ACCEPT_LICENSE").is_none() {
                command.env("XWIN_ACCEPT_LICENSE", "yes");
            }
        }
        BuildDriver::CargoZigbuild => {
            command.arg("zigbuild");
            // `cargo-zigbuild` only installs its glibc-versioned `zig cc`
            // wrapper when the target's linker env var is unset; clear any
            // host linker override (such as build-runner's default linker).
            command.env_remove("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER");
            command.env_remove("CC_x86_64_unknown_linux_gnu");
            command.env_remove("CXX_x86_64_unknown_linux_gnu");
            command.env_remove("AR_x86_64_unknown_linux_gnu");
        }
    }
    command
        .args([
            "--locked",
            "--profile",
            PROFILE,
            "--target",
            &target.build_triple,
        ])
        .env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"))
        .env("NIX_DONT_SET_RPATH", "1")
        .env("SPARKSMITH_COMMIT", commit)
        .env("SPARKSMITH_RELEASE", if release { "1" } else { "" })
        .env("NIX_LDFLAGS", without_rpath())
        .env("MACOSX_DEPLOYMENT_TARGET", "13.0")
        .current_dir(root);
    for (package, _) in PROGRAMS {
        command.args(["-p", package]);
    }
    if !command.status()?.success() {
        return Err("the programs do not build".into());
    }
    let built = cargo_metadata_target()?
        .join(&target.rustc_triple)
        .join(PROFILE);
    for (_, binary) in PROGRAMS {
        let program = fs::read(built.join(target.exe(binary)))?;
        let place = root.to_string_lossy();
        if program.windows(place.len()).any(|w| w == place.as_bytes()) {
            return Err(format!("{binary} names the folder it was built in, {place}").into());
        }
    }
    Ok(built)
}

/// What a Nix shell hands the linker, without the library paths it would
/// write into the programs; empty elsewhere.
fn without_rpath() -> String {
    let flags = std::env::var("NIX_LDFLAGS").unwrap_or_default();
    let mut kept = Vec::new();
    let mut words = flags.split_whitespace();
    while let Some(word) = words.next() {
        if word == "-rpath" {
            words.next();
        } else {
            kept.push(word);
        }
    }
    kept.join(" ")
}

fn remap(from: &Path, to: &str) -> String {
    format!("--remap-path-prefix={}={to}", from.display())
}

struct Package<'a> {
    root: &'a Path,
    built: &'a Path,
    target: &'a TargetSpec,
    notices: String,
    version: String,
    commit: &'a str,
    /// Developer ID and notarization, or ad hoc.
    #[cfg(target_os = "macos")]
    signing: signing::Signing,
}

impl Package<'_> {
    fn make_for_target(&self, dir: &Path, out: &Path, name: &str) -> Result<Vec<PathBuf>> {
        match self.target.os {
            TargetOs::Linux => self.make_linux(dir, out, name),
            TargetOs::Windows => self.make_windows(dir, out, name),
            TargetOs::Macos => {
                #[cfg(target_os = "macos")]
                {
                    self.make(dir, out, name)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    let _ = (dir, out, name);
                    Err("macOS packages require a macOS host".into())
                }
            }
        }
    }

    fn make_linux(&self, dir: &Path, out: &Path, name: &str) -> Result<Vec<PathBuf>> {
        let from = self.root.join("packaging/linux");
        let id = product::BUNDLE_ID;
        self.programs(&dir.join("bin"))?;
        let share = dir.join("share");
        self.library(&share.join(product::SHORT_NAME).join("library"))?;
        self.licences(&share.join("doc").join(product::SHORT_NAME))?;
        let place = |source: PathBuf, target: PathBuf| copy(&source, &target);
        place(
            from.join(format!("{id}.desktop")),
            share.join(format!("applications/{id}.desktop")),
        )?;
        place(
            from.join(format!("{id}.xml")),
            share.join(format!("mime/packages/{id}.xml")),
        )?;
        place(
            self.root.join("apps/sparksmith/macos/AppIcon.svg"),
            share.join(format!("icons/hicolor/scalable/apps/{id}.svg")),
        )?;
        place(from.join("install.sh"), dir.join("install.sh"))?;
        let glibc = PROGRAMS
            .iter()
            .filter_map(|(_, binary)| glibc(&fs::read(dir.join("bin").join(binary)).ok()?))
            .max()
            .ok_or("the programs name no glibc version")?;
        if let Some(max) = self.target.max_glibc
            && glibc > max
        {
            return Err(format!(
                "the programs require glibc {}.{}, exceeding the target cap {}.{}",
                glibc.0, glibc.1, max.0, max.1
            )
            .into());
        }
        fs::write(
            dir.join("README.txt"),
            self.readme(
                "Linux x86_64",
                "Unpack it anywhere and start bin/sparksmith-desktop [FILE.sparksmith].\n\
                 For a menu entry and the .sparksmith file type: sh install.sh [PREFIX]\n\
                 (PREFIX is ~/.local unless given). bin/sparksmith is the command line.",
                &format!(
                    "glibc {}.{} or newer; a Wayland or X11 desktop with libxkbcommon; a Vulkan\n\
                     driver (Mesa's, NVIDIA's) or OpenGL through EGL; for file dialogs\n\
                     xdg-desktop-portal with a backend (GTK, KDE or GNOME).",
                    glibc.0, glibc.1
                ),
                [
                    "$XDG_CONFIG_HOME/sparksmith, else ~/.config/sparksmith",
                    "$XDG_STATE_HOME/sparksmith/recovery, else ~/.local/state/sparksmith/recovery",
                    "$XDG_CACHE_HOME/sparksmith, else ~/.cache/sparksmith",
                ],
                "Delete the unpacked folder; if installed: sh install.sh --uninstall [PREFIX]",
                "The texts are in share/doc/sparksmith.",
            )?,
        )?;
        let archive = out.join(format!("{name}.tar.xz"));
        let parent = dir.parent().ok_or("no folder to pack")?;
        // The same names and modes whoever packs it.
        output(
            Command::new("tar")
                .env("XZ_OPT", "-6 -T0")
                .args([
                    "--sort=name",
                    "--owner=0",
                    "--group=0",
                    "--numeric-owner",
                    "-cJf",
                ])
                .arg(&archive)
                .arg("-C")
                .arg(parent)
                .arg(name),
        )?;
        Ok(vec![archive])
    }

    fn make_windows(&self, dir: &Path, out: &Path, name: &str) -> Result<Vec<PathBuf>> {
        self.programs(dir)?;
        self.library(&dir.join("library"))?;
        self.licences(&dir.join("licences"))?;
        copy(
            &self.root.join("packaging/windows/file-type.ps1"),
            &dir.join("file-type.ps1"),
        )?;
        let readme = self.readme(
            "Windows x86_64",
            "Unpack it anywhere and start sparksmith-desktop.exe [FILE.sparksmith].\n\
             For the .sparksmith file type (this user only):\n\
             powershell -ExecutionPolicy Bypass -File file-type.ps1\n\
             sparksmith.exe is the command line. The programs are not signed: Windows\n\
             SmartScreen may ask before the first start.",
            "Windows 10 or 11 with a Direct3D 12 or Vulkan driver.",
            [
                "%APPDATA%\\sparksmith",
                "%LOCALAPPDATA%\\Sparksmith\\Recovery",
                "%LOCALAPPDATA%\\sparksmith\\cache",
            ],
            "file-type.ps1 -Remove, if it was run; then delete the unpacked folder.",
            "The texts are in licences.",
        )?;
        fs::write(dir.join("README.txt"), readme.replace('\n', "\r\n"))?;
        Ok(vec![zip(dir, &out.join(format!("{name}.zip")))?])
    }

    fn programs(&self, dir: &Path) -> Result<()> {
        for (_, binary) in PROGRAMS {
            let file = self.target.exe(binary);
            copy(&self.built.join(&file), &dir.join(&file))?;
        }
        Ok(())
    }

    /// The shipped library as it is committed, without what else lies there.
    /// When `.git` is absent (for example on a remote build-runner snapshot),
    /// walks `library/` directly in sorted order.
    fn library(&self, dir: &Path) -> Result<()> {
        if self.root.join(".git").exists() {
            let files = output(
                Command::new("git")
                    .args(["-c", "core.quotepath=off", "ls-files", "library"])
                    .current_dir(self.root),
            )?;
            if files.is_empty() {
                return Err("git lists no library files".into());
            }
            for file in files.lines() {
                let inside = Path::new(file).strip_prefix("library")?;
                copy(&self.root.join(file), &dir.join(inside))?;
            }
            return Ok(());
        }
        let lib_root = self.root.join("library");
        let mut files = Vec::new();
        collect_files(&lib_root, &mut files)?;
        if files.is_empty() {
            return Err("library folder contains no files".into());
        }
        files.sort();
        for file in files {
            let inside = file.strip_prefix(&lib_root)?;
            copy(&file, &dir.join(inside))?;
        }
        Ok(())
    }

    fn licences(&self, dir: &Path) -> Result<()> {
        for file in OWN_NOTICES {
            copy(&self.root.join(file), &dir.join(file))?;
        }
        for entry in fs::read_dir(self.root.join("licenses"))? {
            let entry = entry?;
            // The standard texts are in the notices, where they are needed.
            if entry.file_type()?.is_file() {
                copy(&entry.path(), &dir.join("licenses").join(entry.file_name()))?;
            }
        }
        fs::write(dir.join(THIRD_PARTY), &self.notices)?;
        Ok(())
    }

    /// `packaging/README.txt` for `platform`; `folders` are the settings,
    /// recovery and cache folders.
    fn readme(
        &self,
        platform: &str,
        start: &str,
        needs: &str,
        folders: [&str; 3],
        remove: &str,
        licences: &str,
    ) -> Result<String> {
        let mut text = fs::read_to_string(self.root.join("packaging/README.txt"))?;
        let [settings, recovery, cache] = folders;
        for (field, value) in [
            ("@VERSION@", self.version.as_str()),
            ("@PLATFORM@", platform),
            ("@START@", start),
            ("@NEEDS@", needs),
            ("@SETTINGS@", settings),
            ("@RECOVERY@", recovery),
            ("@CACHE@", cache),
            ("@REMOVE@", remove),
            ("@LICENCES@", licences),
        ] {
            text = text.replace(field, value);
        }
        if text.contains(self.commit) && !text.contains('@') {
            Ok(text)
        } else {
            Err("packaging/README.txt has a field the package does not fill".into())
        }
    }
}

/// Copy `from` to `to`, its folders made.
fn copy(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(from, to).map_err(|e| format!("{}: {e}", from.display()))?;
    Ok(())
}

/// Collect regular files under `folder`, skipping hidden entries.
fn collect_files(folder: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_files(&path, out)?;
        } else if kind.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// The newest glibc a program asks for: the highest `GLIBC_2.x` it names.
fn glibc(program: &[u8]) -> Option<(u32, u32)> {
    const NAME: &[u8] = b"GLIBC_";
    program
        .windows(NAME.len())
        .enumerate()
        .filter(|(_, w)| *w == NAME)
        .filter_map(|(at, _)| {
            let rest = program.get(at + NAME.len()..)?;
            let end = rest
                .iter()
                .position(|b| !b.is_ascii_digit() && *b != b'.')?;
            let text = std::str::from_utf8(rest.get(..end)?).ok()?;
            let mut parts = text.split('.');
            Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
        })
        .max()
}

/// `plist` with the version and the build number.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn versioned(plist: &str, version: &str, build: &str) -> Result<String> {
    let mut out = plist.to_owned();
    for (key, value) in [
        ("CFBundleShortVersionString", version),
        ("CFBundleVersion", build),
    ] {
        let tag = format!("<key>{key}</key>");
        let at = out
            .find(&tag)
            .ok_or_else(|| format!("Info.plist has no {key}"))?;
        let open = at + out[at..].find("<string>").ok_or("a key without a string")? + 8;
        let close = open + out[open..].find("</string>").ok_or("an open string")?;
        out.replace_range(open..close, value);
    }
    Ok(out)
}

/// `dir` and what is in it as one deterministic zip (sorted entry order,
/// forward slashes, fixed timestamp and permissions).
fn zip(dir: &Path, archive: &Path) -> Result<PathBuf> {
    use std::io::Write;
    let mut zip = zip::ZipWriter::new(fs::File::create(archive)?);
    let parent = dir.parent().ok_or("no folder to pack")?;
    let mut files = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let name = path
                .strip_prefix(parent)?
                .to_string_lossy()
                .replace('\\', "/");
            files.push((name, path));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in files {
        let mode = if name.ends_with(".exe") { 0o755 } else { 0o644 };
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zip::DateTime::default())
            .unix_permissions(mode);
        zip.start_file(name, options)?;
        zip.write_all(&fs::read(&path)?)?;
    }
    zip.finish()?;
    Ok(archive.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_spec_resolves_host_and_cross_targets() -> Result<()> {
        let win_cross = TargetSpec::resolve(
            Some("x86_64-pc-windows-msvc"),
            "x86_64-unknown-linux-gnu",
            "linux",
        )?;
        assert_eq!(win_cross.os, TargetOs::Windows);
        assert_eq!(win_cross.platform, "windows-x86_64");
        assert_eq!(win_cross.driver, BuildDriver::CargoXwin);
        assert_eq!(win_cross.rustc_triple, "x86_64-pc-windows-msvc");
        assert_eq!(win_cross.exe("sparksmith"), "sparksmith.exe");

        let win_native = TargetSpec::resolve(None, "x86_64-pc-windows-msvc", "windows")?;
        assert_eq!(win_native.driver, BuildDriver::Cargo);

        let linux_zig = TargetSpec::resolve(
            Some("x86_64-unknown-linux-gnu.2.35"),
            "x86_64-unknown-linux-gnu",
            "linux",
        )?;
        assert_eq!(linux_zig.os, TargetOs::Linux);
        assert_eq!(linux_zig.platform, "linux-x86_64");
        assert_eq!(linux_zig.driver, BuildDriver::CargoZigbuild);
        assert_eq!(linux_zig.build_triple, "x86_64-unknown-linux-gnu.2.35");
        assert_eq!(linux_zig.rustc_triple, "x86_64-unknown-linux-gnu");
        assert_eq!(linux_zig.max_glibc, Some((2, 35)));
        assert_eq!(linux_zig.exe("sparksmith"), "sparksmith");

        let linux_native = TargetSpec::resolve(None, "x86_64-unknown-linux-gnu", "linux")?;
        assert_eq!(linux_native.driver, BuildDriver::Cargo);
        assert_eq!(linux_native.max_glibc, None);

        assert!(
            TargetSpec::resolve(
                Some("aarch64-apple-darwin"),
                "x86_64-unknown-linux-gnu",
                "linux"
            )
            .is_err()
        );
        assert!(
            TargetSpec::resolve(
                Some("x86_64-unknown-linux-gnu.bad"),
                "x86_64-unknown-linux-gnu",
                "linux"
            )
            .is_err()
        );
        assert!(
            TargetSpec::resolve(
                Some("riscv64gc-unknown-linux-gnu"),
                "x86_64-unknown-linux-gnu",
                "linux"
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn zip_packs_deterministically_with_sorted_entries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pkg = dir.path().join("sparksmith-test-windows-x86_64");
        fs::create_dir_all(pkg.join("licences"))?;
        fs::write(pkg.join("README.txt"), b"hello\r\n")?;
        fs::write(pkg.join("sparksmith.exe"), b"MZ")?;
        fs::write(pkg.join("licences/LICENSE"), b"AGPL")?;
        let a = zip(&pkg, &dir.path().join("a.zip"))?;
        let b = zip(&pkg, &dir.path().join("b.zip"))?;
        assert_eq!(fs::read(&a)?, fs::read(&b)?);
        let mut reader = zip::ZipArchive::new(fs::File::open(&a)?)?;
        let mut names = Vec::new();
        for i in 0..reader.len() {
            names.push(reader.by_index(i)?.name()?.into_owned());
        }
        assert_eq!(
            names,
            [
                "sparksmith-test-windows-x86_64/README.txt",
                "sparksmith-test-windows-x86_64/licences/LICENSE",
                "sparksmith-test-windows-x86_64/sparksmith.exe",
            ]
        );
        Ok(())
    }

    #[test]
    fn the_newest_glibc_is_read() {
        let program = b"\0GLIBC_2.2.5\0GLIBC_2.34\0GLIBC_2.9\0GLIBC_PRIVATE\0";
        assert_eq!(glibc(program), Some((2, 34)));
        assert_eq!(glibc(b"static"), None);
    }

    /// The bundle's own Info.plist takes the version and the build.
    #[test]
    fn the_plist_is_versioned() -> Result<()> {
        let plist = fs::read_to_string(root()?.join("apps/sparksmith/macos/Info.plist"))?;
        let out = versioned(&plist, "1.2.3", "456")?;
        for value in ["<string>1.2.3</string>", "<string>456</string>"] {
            assert!(out.contains(value), "{value}");
        }
        assert_eq!(out.matches("<key>").count(), plist.matches("<key>").count());
        Ok(())
    }

    /// The menu entry, the file type and the app agree on their names.
    #[test]
    fn the_linux_files_take_the_product_names() -> Result<()> {
        let id = product::BUNDLE_ID;
        let dir = root()?.join("packaging/linux");
        let entry = fs::read_to_string(dir.join(format!("{id}.desktop")))?;
        for line in [
            format!("Name={}", product::NAME),
            format!("Icon={id}"),
            format!("StartupWMClass={id}"),
            "MimeType=application/x-sparksmith;x-scheme-handler/sparksmith;".to_owned(),
        ] {
            assert!(entry.lines().any(|l| l == line), "{line}");
        }
        let types = fs::read_to_string(dir.join(format!("{id}.xml")))?;
        assert!(types.contains("type=\"application/x-sparksmith\""));
        assert!(types.contains("pattern=\"*.sparksmith\""));
        Ok(())
    }
}
