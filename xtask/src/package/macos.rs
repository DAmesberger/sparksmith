//! The macOS package: Sparksmith.app in a disk image with a link to
//! Applications, for people, and the same app in a zip, for the updater's
//! in-place swap. Both are made with macOS's own tools (`codesign`,
//! `hdiutil`, `ditto`, `xcrun notarytool` and `stapler`).
//!
//! With a Developer ID ([`super::signing`]) the programs are signed first,
//! then the app, each with the hardened runtime and a secure timestamp; the
//! app is notarized and its ticket stapled; the disk image is made from the
//! stapled app, signed, notarized and stapled too. Without one, the programs
//! and the app are signed ad hoc, as every arm64 program must be, and nothing
//! is notarized.
use super::signing::{Notary, ProfileEntitlements, Signing};
use super::{Package, VERSION, copy, output};
use crate::Result;
use sparksmith_core::product;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

impl Package<'_> {
    pub(super) fn make(&self, dir: &Path, out: &Path, name: &str) -> Result<Vec<PathBuf>> {
        let app = dir.join(format!("{}.app", product::NAME));
        let contents = app.join("Contents");
        let macos_bin = contents.join("MacOS");
        self.programs(&macos_bin)?;
        for (_, binary) in super::PROGRAMS {
            super::macos_dylibs::sanitize_binary(&macos_bin.join(binary))?;
        }
        let resources = contents.join("Resources");
        self.library(&resources.join("library"))?;
        self.examples(&resources.join("examples"))?;
        self.licences(&resources.join("licences"))?;
        let macos = self.root.join("apps/sparksmith/macos");
        copy(&macos.join("AppIcon.icns"), &resources.join("AppIcon.icns"))?;
        let plist = fs::read_to_string(macos.join("Info.plist"))?;
        // Three numbers at most are allowed there: the commit is in About.
        let count = output(
            Command::new("git")
                .args(["rev-list", "--count", "HEAD"])
                .current_dir(self.root),
        )?;
        fs::write(
            contents.join("Info.plist"),
            super::versioned(&plist, VERSION, &count)?,
        )?;
        fs::write(contents.join("PkgInfo"), "APPL????")?;
        let start = if self.signing.notary.is_some() {
            "Open the disk image and drag Sparksmith to Applications, then open it there.\n\
             The command line is Sparksmith.app/Contents/MacOS/sparksmith."
        } else {
            "Open the disk image and drag Sparksmith to Applications, then open it there.\n\
             It is not notarised by Apple: the first time, macOS refuses it; allow it in\n\
             System Settings > Privacy & Security > Open Anyway. The command line is\n\
             Sparksmith.app/Contents/MacOS/sparksmith."
        };
        fs::write(
            dir.join("README.txt"),
            self.readme(
                "macOS arm64",
                start,
                "macOS 13 or newer on Apple silicon.",
                [
                    "~/Library/Application Support/sparksmith",
                    "~/Library/Application Support/Sparksmith/Recovery",
                    "~/Library/Caches/sparksmith",
                ],
                "Move Sparksmith.app to the Bin.",
                "The texts are in Sparksmith.app/Contents/Resources/licences.",
            )?,
        )?;
        let work_dir = dir.parent().ok_or("the package folder has no parent")?;
        let entitlements = if let Some(profile_path) = &self.signing.provisioning_profile {
            let profile_src = Path::new(profile_path);
            let profile_bytes =
                fs::read(profile_src).map_err(|e| format!("{}: {e}", profile_src.display()))?;
            let parsed = super::signing::extract_profile_entitlements(&profile_bytes)?;
            copy(profile_src, &contents.join("embedded.provisionprofile"))?;
            let plist_path = work_dir.join("entitlements.plist");
            fs::write(&plist_path, parsed.render_plist())?;
            Some((plist_path, parsed))
        } else {
            None
        };
        self.sign_app(&app, entitlements.as_ref())?;
        if let Some((plist_path, _)) = &entitlements {
            let _ = fs::remove_file(plist_path);
        }
        if let Some(notary) = &self.signing.notary {
            // The app's own ticket, so it opens offline once copied out of the
            // disk image or unpacked from the updater's zip.
            let submitted = work_dir.join("notarize.zip");
            zip_app(&app, &submitted)?;
            notarize(notary, &submitted, out)?;
            fs::remove_file(&submitted)?;
            staple(&app)?;
        }
        let app_zip = out.join(format!("{name}.app.zip"));
        zip_app(&app, &app_zip)?;
        let dmg = out.join(format!("{name}.dmg"));
        disk_image(dir, &dmg)?;
        if self.signing.developer_id() {
            sign(&self.signing, &dmg, false, None)?;
        }
        if let Some(notary) = &self.signing.notary {
            notarize(notary, &dmg, out)?;
            staple(&dmg)?;
        }
        Ok(vec![dmg, app_zip])
    }

    /// Sign the programs inside the app, then the app; check the result.
    fn sign_app(
        &self,
        app: &Path,
        entitlements: Option<&(PathBuf, ProfileEntitlements)>,
    ) -> Result<()> {
        let entitlements_path = entitlements
            .map(|(path, _)| path.to_str().ok_or("entitlements path is not UTF-8"))
            .transpose()?;
        if self
            .signing
            .rcodesign_args(true, entitlements_path)
            .is_some()
        {
            // `rcodesign sign --for-notarization` signs the bundle and every
            // nested Mach-O binary in `Contents/MacOS/` recursively with the
            // hardened runtime, Apple's RFC 3161 timestamp, and the Apple CA
            // intermediate chain.
            sign(&self.signing, app, true, entitlements_path)?;
        } else {
            let programs = app.join("Contents/MacOS");
            for (_, binary) in super::PROGRAMS {
                sign(
                    &self.signing,
                    &programs.join(binary),
                    true,
                    entitlements_path,
                )?;
            }
            sign(&self.signing, app, true, entitlements_path)?;
        }
        output(
            Command::new("codesign")
                .args(["--verify", "--deep", "--strict", "--verbose=2"])
                .arg(app),
        )?;
        if let Some((_, expected)) = entitlements {
            let xml = output(
                Command::new("codesign")
                    .args(["-d", "--entitlements", ":-"])
                    .arg(app),
            )?;
            super::signing::verify_entitlements_output(&xml, expected)?;
        }
        Ok(())
    }
}

/// Sign `path` as `signing` says (`runtime`: a program or the app).
fn sign(signing: &Signing, path: &Path, runtime: bool, entitlements: Option<&str>) -> Result<()> {
    if let Some((bin, args)) = signing.rcodesign_args(runtime, entitlements) {
        output(Command::new(bin).args(args).arg(path))?;
        return Ok(());
    }
    output(
        Command::new("codesign")
            .args(signing.codesign_args(runtime, entitlements))
            .arg(path),
    )
    .map_err(|err| super::signing::diagnose_codesign_error(&err.to_string()))?;
    Ok(())
}

/// `app` in a zip, as Apple's notary service and the updater take it: the
/// folder itself at the top, its signature and any staple kept.
fn zip_app(app: &Path, zip: &Path) -> Result<()> {
    output(
        Command::new("ditto")
            .args(["-c", "-k", "--keepParent"])
            .arg(app)
            .arg(zip),
    )?;
    Ok(())
}

/// A compressed disk image of what `dir` holds, with a link to
/// Applications to drag the app onto.
fn disk_image(dir: &Path, dmg: &Path) -> Result<()> {
    std::os::unix::fs::symlink("/Applications", dir.join("Applications"))?;
    output(
        Command::new("hdiutil")
            .args([
                "create",
                "-volname",
                product::NAME,
                "-fs",
                "HFS+",
                "-format",
                "UDZO",
                "-ov",
            ])
            .arg("-srcfolder")
            .arg(dir)
            .arg(dmg),
    )?;
    Ok(())
}

/// Submit `file` to Apple's notary service and wait. A refusal fetches the
/// service's log into `out` and names it.
fn notarize(notary: &Notary, file: &Path, out: &Path) -> Result<()> {
    let path = file.to_str().ok_or("a path that is not UTF-8")?;
    let answer = notarytool(notary.submit_args(path))?;
    let (id, verdict) = super::signing::verdict(&answer)?;
    let Err(status) = verdict else {
        println!("notarized {} ({id})", file.display());
        return Ok(());
    };
    let log = out.join("notarization-log.json");
    let log_path = log.to_str().ok_or("a path that is not UTF-8")?;
    let said = match notarytool(notary.log_args(&id, log_path)) {
        Ok(_) => format!("Apple's log is in {}", log.display()),
        Err(error) => format!("its log could not be fetched: {error}"),
    };
    Err(format!("notarization {id} of {}: {status}; {said}", file.display()).into())
}

/// `xcrun` with `args`: its standard output, whatever its exit status (a
/// refused submission still answers in JSON). Unlike [`output`], a failure
/// does not repeat the command line, which names the API key.
fn notarytool(args: Vec<String>) -> Result<String> {
    let ran = Command::new("xcrun").args(args).output()?;
    let stdout = String::from_utf8(ran.stdout)?.trim().to_owned();
    if stdout.is_empty() && !ran.status.success() {
        return Err(format!(
            "notarytool failed ({}): {}",
            ran.status,
            String::from_utf8_lossy(&ran.stderr).trim()
        )
        .into());
    }
    Ok(stdout)
}

/// Staple the notary service's ticket to `path` (an app or a disk image).
fn staple(path: &Path) -> Result<()> {
    output(Command::new("xcrun").args(["stapler", "staple"]).arg(path))?;
    Ok(())
}
