//! Update now on temporary folders: a release served from files, a package
//! whose command line is a script that reports its version.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use super::*;
use crate::release::parse_list;
use crate::unpack::tests::tar_xz;
use crate::verify::tests as fixtures;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

const OLD: &str = "0.1.0-alpha.2";
const NEW: &str = "0.1.0-alpha.3";

/// The files of a release of `version` (a package, its checksum list and
/// GitHub's answer naming them) in `dir`. `reports` is what the package's
/// command line prints; `hash` overrides the listed hash.
fn release_files(
    dir: &Path,
    version: &str,
    reports: &str,
    hash: Option<&str>,
) -> Fallible<Release> {
    let top = top_folder(version).ok_or("no platform")?;
    let name = asset_name(version).ok_or("no platform")?;
    let cli = format!("#!/bin/sh\necho '{reports}'\n");
    let desktop_file =
        "[Desktop Entry]\nName=Sparksmith\nExec=sparksmith-desktop %u\nType=Application\n";
    let file = tar::EntryType::Regular;
    let entries: Vec<(String, tar::EntryType, Vec<u8>, u32)> = vec![
        (
            format!("{top}/bin/sparksmith"),
            file,
            cli.into_bytes(),
            0o755,
        ),
        (
            format!("{top}/bin/sparksmith-desktop"),
            file,
            b"new desktop".to_vec(),
            0o755,
        ),
        (
            format!("{top}/install.sh"),
            file,
            b"#!/bin/sh\n".to_vec(),
            0o755,
        ),
        (
            format!("{top}/share/sparksmith/library/new.json"),
            file,
            b"{}".to_vec(),
            0o644,
        ),
        (
            format!("{top}/share/doc/sparksmith/LICENSE-MIT"),
            file,
            b"new licence".to_vec(),
            0o644,
        ),
        (
            format!("{top}/{DESKTOP_FILE}"),
            file,
            desktop_file.as_bytes().to_vec(),
            0o644,
        ),
        (
            format!("{top}/{MIME_FILE}"),
            file,
            b"<mime-info/>".to_vec(),
            0o644,
        ),
        (
            format!("{top}/{ICON_FILE}"),
            file,
            b"<svg/>".to_vec(),
            0o644,
        ),
    ];
    let borrowed: Vec<(&str, tar::EntryType, &[u8], u32)> = entries
        .iter()
        .map(|(n, k, d, m)| (n.as_str(), *k, d.as_slice(), *m))
        .collect();
    tar_xz(&dir.join(&name), &borrowed)?;
    let actual = sha256_file(&dir.join(&name))?;
    std::fs::write(
        dir.join(SUMS),
        format!("{}  {name}\n", hash.unwrap_or(&actual)),
    )?;
    let size = std::fs::metadata(dir.join(&name))?.len();
    answer(dir, version, &[(name.as_str(), size), (SUMS, 100)])
}

/// GitHub's answer naming `assets` of the release of `version`, written to
/// `dir`, and the release as read back.
fn answer(dir: &Path, version: &str, assets: &[(&str, u64)]) -> Fallible<Release> {
    let tag = format!("v{version}");
    let listed: Vec<serde_json::Value> = assets
        .iter()
        .map(|(name, size)| {
            serde_json::json!({"name": name, "size": size,
                "browser_download_url": format!("{}{tag}/{name}", crate::DOWNLOAD_PREFIX)})
        })
        .collect();
    let answer = serde_json::json!([{
        "tag_name": tag, "name": "", "prerelease": true, "draft": false, "body": "",
        "html_url": format!("{}/tag/{tag}", crate::RELEASES_PAGE),
        "assets": listed
    }]);
    std::fs::write(dir.join("releases.json"), serde_json::to_vec(&answer)?)?;
    let list = parse_list(&std::fs::read(dir.join("releases.json"))?)?;
    Ok(list.into_iter().next().ok_or("no release")?)
}

/// An unpacked older package at `parent/<its folder>`.
fn old_folder_install(parent: &Path) -> Fallible<PathBuf> {
    let dir = parent.join(top_folder(OLD).ok_or("no platform")?);
    std::fs::create_dir_all(dir.join("bin"))?;
    std::fs::create_dir_all(dir.join("share/sparksmith/library"))?;
    std::fs::write(dir.join("bin/sparksmith-desktop"), "old desktop")?;
    std::fs::write(dir.join("bin/sparksmith"), "old cli")?;
    std::fs::write(dir.join("install.sh"), "#!/bin/sh\n")?;
    std::fs::write(dir.join("share/sparksmith/library/old.json"), "{}")?;
    Ok(dir)
}

/// An older copy installed into `prefix` the way install.sh puts it.
fn old_prefix_install(prefix: &Path) -> Fallible {
    std::fs::create_dir_all(prefix.join("bin"))?;
    std::fs::create_dir_all(prefix.join("share/sparksmith/library"))?;
    std::fs::create_dir_all(prefix.join("share/doc/sparksmith"))?;
    std::fs::create_dir_all(prefix.join("share/applications"))?;
    std::fs::write(prefix.join("bin/sparksmith-desktop"), "old desktop")?;
    std::fs::write(prefix.join("bin/sparksmith"), "old cli")?;
    std::fs::write(prefix.join("bin/other-tool"), "not ours")?;
    std::fs::write(prefix.join("share/sparksmith/library/old.json"), "{}")?;
    std::fs::write(
        prefix.join("share/doc/sparksmith/LICENSE-MIT"),
        "old licence",
    )?;
    std::fs::write(
        prefix.join(DESKTOP_FILE),
        "[Desktop Entry]\nExec=\"/old/place\" %f\n",
    )?;
    Ok(())
}

/// The prefix is the old copy, whole, with nothing left in its folders.
fn prefix_unchanged(p: &Path, what: &str) -> Fallible {
    assert_eq!(
        std::fs::read_to_string(p.join("bin/sparksmith-desktop"))?,
        "old desktop",
        "{what}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("bin/sparksmith"))?,
        "old cli",
        "{what}"
    );
    assert!(
        p.join("share/sparksmith/library/old.json").exists(),
        "{what}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("share/doc/sparksmith/LICENSE-MIT"))?,
        "old licence",
        "{what}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join(DESKTOP_FILE))?,
        "[Desktop Entry]\nExec=\"/old/place\" %f\n",
        "{what}"
    );
    assert!(!p.join(MIME_FILE).exists(), "{what}");
    for folder in ["bin", "share"] {
        let left: Vec<String> = std::fs::read_dir(p.join(folder))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with('.') && n != lock::LOCK_FILE)
            .collect();
        assert!(left.is_empty(), "{what}: {folder} holds {left:?}");
    }
    Ok(())
}

fn net(dir: &Path) -> Net {
    let (get, download) = crate::net::files(dir);
    Net { get, download }
}

fn reports(version: &str) -> String {
    format!("Sparksmith {version} (1a2b3c4d5e)")
}

/// The installation is exactly as it was, and nothing but the lock file is
/// left beside the folder.
fn unchanged(place: &Path, dir: &Path) -> Fallible {
    assert_eq!(
        std::fs::read_to_string(dir.join("bin/sparksmith-desktop"))?,
        "old desktop"
    );
    assert!(dir.join("share/sparksmith/library/old.json").exists());
    let staged: Vec<String> = std::fs::read_dir(place)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with('.') && n != lock::LOCK_FILE)
        .collect();
    assert!(staged.is_empty(), "left beside the folder: {staged:?}");
    Ok(())
}

fn run_folder(
    release: &Release,
    feed: &Path,
    dir: &Path,
    hooks: &Hooks<'_>,
) -> Result<Installed, Error> {
    run_with(
        release,
        OLD,
        &Shape::Folder(dir.to_path_buf()),
        &net(feed),
        &Progress::default(),
        hooks,
    )
}

#[test]
fn a_folder_is_swapped_in_one_step_and_the_old_copy_waits_beside_it() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    // The running program has its file open: it keeps reading the old one.
    let mut running = std::fs::File::open(dir.join("bin/sparksmith-desktop"))?;
    let shape = detect(&dir.join("bin/sparksmith-desktop"));
    assert_eq!(shape, Shape::Folder(dir.clone()));
    let installed = run(
        &release,
        OLD,
        &shape,
        &net(feed.path()),
        &Progress::default(),
    )?;
    let outcome = &installed.outcome;
    assert_eq!(outcome.version, NEW);
    assert_eq!(outcome.program, dir.join("bin/sparksmith-desktop"));
    assert_eq!(
        std::fs::read_to_string(dir.join("bin/sparksmith-desktop"))?,
        "new desktop"
    );
    assert!(dir.join("share/sparksmith/library/new.json").exists());
    assert!(!dir.join("share/sparksmith/library/old.json").exists());
    let mut text = String::new();
    std::io::Read::read_to_string(&mut running, &mut text)?;
    assert_eq!(text, "old desktop", "the open file is the old one");
    // The session's library is the old copy's, beside the folder.
    assert!(outcome.old_library.join("old.json").exists(), "{outcome:?}");
    let old = old_folder(&dir)?;
    assert!(old.join(OLD_MARKER).is_file(), "marked as the updater's");
    // While the session holds the lock, another window's start tidies
    // nothing: the old copy is its library.
    clean_up(&shape, NEW);
    assert!(old.exists(), "kept while the lock is held");
    drop(installed);
    // At the next start, only what the update left goes.
    std::fs::write(place.path().join("someone-else.txt"), "kept")?;
    clean_up(&shape, NEW);
    assert!(!old.exists());
    let mut left: Vec<String> = std::fs::read_dir(place.path())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n != lock::LOCK_FILE)
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "someone-else.txt".to_string(),
            top_folder(OLD).ok_or("no platform")?
        ]
    );
    Ok(())
}

#[test]
fn a_download_that_does_not_match_the_list_is_deleted_and_nothing_changes() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), Some(&"0".repeat(64)))?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let result = run_folder(&release, feed.path(), &dir, &Hooks::default());
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("doesn't match")),
        "{result:?}"
    );
    unchanged(place.path(), &dir)
}

#[test]
fn a_package_whose_program_reports_another_version_is_refused() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports("0.1.0-alpha.1"), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let result = run_folder(&release, feed.path(), &dir, &Hooks::default());
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("not 0.1.0-alpha.3")),
        "{result:?}"
    );
    unchanged(place.path(), &dir)
}

#[test]
fn a_release_without_its_package_or_list_is_refused() -> Fallible {
    let feed = tempfile::tempdir()?;
    let mut release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    // GitHub's answer can't be read again: the release shown is used.
    std::fs::remove_file(feed.path().join("releases.json"))?;
    let mut without_list = release.clone();
    without_list.assets.retain(|a| a.name != SUMS);
    let result = run_folder(&without_list, feed.path(), &dir, &Hooks::default());
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("has no SHA256SUMS.txt")),
        "{result:?}"
    );
    release.assets.retain(|a| a.name == SUMS);
    let result = run_folder(&release, feed.path(), &dir, &Hooks::default());
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("has no package")),
        "{result:?}"
    );
    unchanged(place.path(), &dir)
}

#[test]
fn with_a_release_key_the_list_must_carry_a_signature_naming_the_release() -> Fallible {
    let feed = tempfile::tempdir()?;
    release_files(feed.path(), NEW, &reports(NEW), None)?;
    // The fixture list, signed with the fixture key for v0.1.0-alpha.3,
    // lists another hash than this package's.
    std::fs::write(feed.path().join(SUMS), fixtures::LIST)?;
    let name = asset_name(NEW).ok_or("no platform")?;
    let size = std::fs::metadata(feed.path().join(&name))?.len();
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let hooks = Hooks {
        key: Some(fixtures::KEY),
        ..Hooks::default()
    };
    // No signature: refused before any download.
    let unsigned = answer(feed.path(), NEW, &[(name.as_str(), size), (SUMS, 100)])?;
    let result = run_folder(&unsigned, feed.path(), &dir, &hooks);
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("isn't signed")),
        "{result:?}"
    );
    let signed = answer(
        feed.path(),
        NEW,
        &[(name.as_str(), size), (SUMS, 100), (SUMS_SIG, 300)],
    )?;
    // A signature for an older release: refused.
    std::fs::write(feed.path().join(SUMS_SIG), fixtures::SIGNED_FOR_ALPHA_2)?;
    let result = run_folder(&signed, feed.path(), &dir, &hooks);
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("not v0.1.0-alpha.3")),
        "{result:?}"
    );
    // Another key's: refused.
    let other = Hooks {
        key: Some(fixtures::OTHER_KEY),
        ..Hooks::default()
    };
    std::fs::write(feed.path().join(SUMS_SIG), fixtures::SIGNED)?;
    let result = run_folder(&signed, feed.path(), &dir, &other);
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("isn't signed by")),
        "{result:?}"
    );
    // The right signature: the list is trusted, and the package is held to
    // it (here it doesn't match, so nothing changes).
    let result = run_folder(&signed, feed.path(), &dir, &hooks);
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("doesn't match")),
        "{result:?}"
    );
    unchanged(place.path(), &dir)
}

#[test]
fn a_folder_that_is_not_writable_is_refused_before_any_download() -> Fallible {
    use std::os::unix::fs::PermissionsExt;
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    // The lock file exists before the folder is made read-only.
    drop(lock::try_lock(place.path())?);
    std::fs::set_permissions(place.path(), std::fs::Permissions::from_mode(0o555))?;
    // As root nothing is refused: there is nothing to test.
    if writable(place.path()).is_ok() {
        std::fs::set_permissions(place.path(), std::fs::Permissions::from_mode(0o755))?;
        return Ok(());
    }
    let downloads = Arc::new(AtomicUsize::new(0));
    let (get, download) = crate::net::files(feed.path());
    let counted = Arc::clone(&downloads);
    let net = Net {
        get,
        download: Arc::new(
            move |url: &str, to: &Path, progress: &dyn Fn(u64, Option<u64>) -> bool| {
                counted.fetch_add(1, Ordering::Relaxed);
                download(url, to, progress)
            },
        ),
    };
    let result = run_with(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net,
        &Progress::default(),
        &Hooks::default(),
    );
    std::fs::set_permissions(place.path(), std::fs::Permissions::from_mode(0o755))?;
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("isn't writable")),
        "{result:?}"
    );
    assert_eq!(downloads.load(Ordering::Relaxed), 0, "nothing was fetched");
    unchanged(place.path(), &dir)
}

#[test]
fn too_little_room_is_refused_before_any_download() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let hooks = Hooks {
        free: &|_| Some(1_000),
        ..Hooks::default()
    };
    let result = run_folder(&release, feed.path(), &dir, &hooks);
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("MB free")),
        "{result:?}"
    );
    unchanged(place.path(), &dir)
}

#[test]
fn cancel_before_or_during_the_download_changes_nothing() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let progress = Progress::default();
    progress.cancel.store(true, Ordering::Relaxed);
    let result = run_with(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net(feed.path()),
        &progress,
        &Hooks::default(),
    );
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    unchanged(place.path(), &dir)?;
    // Cancel pressed while the package is coming.
    let progress = Arc::new(Progress::default());
    let (get, download) = crate::net::files(feed.path());
    let pressed = Arc::clone(&progress);
    let net = Net {
        get,
        download: Arc::new(
            move |url: &str, to: &Path, report: &dyn Fn(u64, Option<u64>) -> bool| {
                pressed.cancel.store(true, Ordering::Relaxed);
                download(url, to, report)
            },
        ),
    };
    let result = run_with(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net,
        &progress,
        &Hooks::default(),
    );
    assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
    unchanged(place.path(), &dir)
}

#[test]
fn a_second_update_of_the_same_copy_waits_for_the_first() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let held = lock::try_lock(place.path())?;
    let result = run_folder(&release, feed.path(), &dir, &Hooks::default());
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("another Sparksmith")),
        "{result:?}"
    );
    // Nor does a start tidy anything while it is held.
    let staging = place.path().join(format!("{STAGING_PREFIX}{NEW}-1"));
    make_staging(&staging, NEW)?;
    clean_up(&Shape::Folder(dir.clone()), OLD);
    assert!(staging.exists());
    drop(held);
    clean_up(&Shape::Folder(dir.clone()), OLD);
    assert!(
        !staging.exists(),
        "an unjournaled staging goes once the lock is free"
    );
    unchanged(place.path(), &dir)
}

#[test]
fn only_folders_the_updater_marked_are_ever_deleted() -> Fallible {
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    // A person's folders that merely look like the updater's.
    let theirs = place.path().join(format!("{STAGING_PREFIX}mine"));
    std::fs::create_dir_all(&theirs)?;
    std::fs::write(theirs.join("notes.txt"), "mine")?;
    let old = old_folder(&dir)?;
    std::fs::create_dir_all(old.join("bin"))?;
    std::fs::write(old.join("bin/sparksmith-desktop"), "a copy of theirs")?;
    std::fs::write(
        dir.join("bin/sparksmith"),
        format!("#!/bin/sh\necho '{}'\n", reports(OLD)),
    )?;
    set_executable(&dir.join("bin/sparksmith"))?;
    clean_up(&Shape::Folder(dir.clone()), OLD);
    assert!(theirs.join("notes.txt").exists());
    assert!(old.join("bin/sparksmith-desktop").exists());
    Ok(())
}

#[test]
fn an_installed_copy_is_replaced_where_install_sh_put_it() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let prefix = tempfile::tempdir()?;
    old_prefix_install(prefix.path())?;
    let shape = detect(&prefix.path().join("bin/sparksmith-desktop"));
    assert_eq!(shape, Shape::Installed(prefix.path().to_path_buf()));
    let installed = run(
        &release,
        OLD,
        &shape,
        &net(feed.path()),
        &Progress::default(),
    )?;
    let p = prefix.path();
    assert_eq!(
        std::fs::read_to_string(p.join("bin/sparksmith-desktop"))?,
        "new desktop"
    );
    assert!(std::fs::read_to_string(p.join("bin/sparksmith"))?.contains(NEW));
    assert_eq!(
        std::fs::read_to_string(p.join("bin/.sparksmith-desktop.old"))?,
        "old desktop"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("bin/other-tool"))?,
        "not ours"
    );
    assert!(p.join("share/sparksmith/library/new.json").exists());
    assert!(!p.join("share/sparksmith/library/old.json").exists());
    assert_eq!(
        std::fs::read_to_string(p.join("share/doc/sparksmith/LICENSE-MIT"))?,
        "new licence"
    );
    // The menu entry starts the program where it is, as install.sh writes it,
    // using %u so x-scheme-handler/sparksmith deep links reach the app.
    let entry = std::fs::read_to_string(p.join(DESKTOP_FILE))?;
    assert!(
        entry.contains(&format!(
            "Exec=\"{}\" %u",
            p.join("bin/sparksmith-desktop").display()
        )),
        "{entry}"
    );
    assert!(p.join(MIME_FILE).exists() && p.join(ICON_FILE).exists());
    assert!(
        installed.outcome.old_library.join("old.json").exists(),
        "{installed:?}"
    );
    drop(installed);
    // The next start (the new version) removes the old programs and the
    // staging.
    clean_up(&shape, NEW);
    assert!(!p.join("bin/.sparksmith-desktop.old").exists());
    let staged = std::fs::read_dir(p.join("share"))?
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(STAGING_PREFIX));
    assert!(!staged);
    assert_eq!(
        std::fs::read_to_string(p.join("bin/other-tool"))?,
        "not ours"
    );
    Ok(())
}

/// The installed shape's steps, by the names `before` sees.
const STEPS: [&str; 7] = [
    "share/sparksmith",
    "share/doc/sparksmith",
    "sparksmith",
    "sparksmith-desktop",
    DESKTOP_FILE,
    MIME_FILE,
    ICON_FILE,
];

#[test]
fn a_failure_partway_through_an_installed_copy_undoes_every_step() -> Fallible {
    for failing in STEPS {
        let feed = tempfile::tempdir()?;
        let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
        let prefix = tempfile::tempdir()?;
        old_prefix_install(prefix.path())?;
        let shape = Shape::Installed(prefix.path().to_path_buf());
        let hooks = Hooks {
            before: &|step| {
                if step == failing {
                    Err(Halt::Fail(format!("{step} failed")))
                } else {
                    Ok(())
                }
            },
            ..Hooks::default()
        };
        let result = run_with(
            &release,
            OLD,
            &shape,
            &net(feed.path()),
            &Progress::default(),
            &hooks,
        );
        assert!(result.is_err(), "{failing}");
        prefix_unchanged(prefix.path(), failing)?;
    }
    Ok(())
}

#[test]
fn a_crash_at_any_step_of_an_installed_copy_is_rolled_back_at_the_next_start() -> Fallible {
    for crashing in STEPS {
        let feed = tempfile::tempdir()?;
        let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
        let prefix = tempfile::tempdir()?;
        old_prefix_install(prefix.path())?;
        let shape = Shape::Installed(prefix.path().to_path_buf());
        let hooks = Hooks {
            before: &|step| {
                if step == crashing {
                    Err(Halt::Crash)
                } else {
                    Ok(())
                }
            },
            ..Hooks::default()
        };
        let result = run_with(
            &release,
            OLD,
            &shape,
            &net(feed.path()),
            &Progress::default(),
            &hooks,
        );
        assert!(result.is_err(), "{crashing}");
        // The process died: the next start (the old version, which is what
        // the menu still starts) puts everything back first.
        clean_up(&shape, OLD);
        prefix_unchanged(prefix.path(), crashing)?;
    }
    Ok(())
}

#[test]
fn a_crash_in_the_folder_swap_is_rolled_back_at_the_next_start() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    // After the exchange, before the old copy is moved aside.
    let hooks = Hooks {
        before: &|step| {
            if step == "old" {
                Err(Halt::Crash)
            } else {
                Ok(())
            }
        },
        ..Hooks::default()
    };
    let result = run_folder(&release, feed.path(), &dir, &hooks);
    assert!(result.is_err());
    assert_eq!(
        std::fs::read_to_string(dir.join("bin/sparksmith-desktop"))?,
        "new desktop",
        "exchanged"
    );
    clean_up(&Shape::Folder(dir.clone()), NEW);
    unchanged(place.path(), &dir)
}

#[test]
fn only_the_package_s_layouts_update_in_place() -> Fallible {
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    assert!(matches!(
        detect(&dir.join("bin/sparksmith-desktop")),
        Shape::Folder(_)
    ));
    // Not the desktop program, not in a bin folder, no library: no update.
    assert_eq!(detect(&dir.join("bin/sparksmith")), Shape::Other);
    assert_eq!(
        detect(&place.path().join("sparksmith-desktop")),
        Shape::Other
    );
    std::fs::remove_dir_all(dir.join("share"))?;
    assert_eq!(detect(&dir.join("bin/sparksmith-desktop")), Shape::Other);
    assert!(!Shape::Other.updates_in_place());
    Ok(())
}

#[test]
fn folders_exchange_in_one_step() -> Fallible {
    let place = tempfile::tempdir()?;
    let (a, b) = (place.path().join("a"), place.path().join("b"));
    std::fs::create_dir_all(&a)?;
    std::fs::create_dir_all(&b)?;
    std::fs::write(a.join("f"), "a")?;
    exchange(&a, &b)?;
    assert!(b.join("f").exists() && !a.join("f").exists());
    assert_eq!(exchanges(place.path()), Ok(()));
    assert!(exchange(&a, &place.path().join("missing")).is_err());
    Ok(())
}

#[test]
fn the_menu_entry_starts_the_program_where_it_is() {
    let entry =
        "[Desktop Entry]\nName=Sparksmith\nExec=sparksmith-desktop %u\nIcon=io.sparksmith.app\n";
    assert_eq!(
        with_exec(entry, Path::new("/opt/a b/bin/sparksmith-desktop")),
        "[Desktop Entry]\nName=Sparksmith\nExec=\"/opt/a b/bin/sparksmith-desktop\" %u\nIcon=io.sparksmith.app\n"
    );
    // Legacy `%f` templates are also upgraded to `%u` for `sparksmith://` URI support.
    assert_eq!(
        with_exec(
            "[Desktop Entry]\nExec=sparksmith-desktop %f\n",
            Path::new("/opt/bin/sparksmith-desktop")
        ),
        "[Desktop Entry]\nExec=\"/opt/bin/sparksmith-desktop\" %u\n"
    );
    assert!(with_exec("[Desktop Entry]\n", Path::new("/p")).contains("Exec=\"/p\" %u"));
    // Quoted as the desktop entry specification asks.
    assert_eq!(
        with_exec("Exec=x\n", Path::new("/a\"b$c`d%e\\f/s")),
        "Exec=\"/a\\\\\"b\\\\$c\\\\`d%%e\\\\\\\\f/s\" %u\n"
    );
}

const WINDOWS: Platform = Platform::WindowsX86_64;

/// The files of a Windows release of `version`, as [`release_files`].
fn windows_release_files(dir: &Path, version: &str, reports: &str) -> Fallible<Release> {
    use crate::unpack::tests::{Zipped, zip_file};
    let top = WINDOWS.top_folder(version);
    let name = WINDOWS.asset_name(version);
    let cli = format!("#!/bin/sh\necho '{reports}'\n");
    let entries: Vec<(String, Zipped, Vec<u8>)> = vec![
        (
            format!("{top}/sparksmith.exe"),
            Zipped::File(0o755),
            cli.into_bytes(),
        ),
        (
            format!("{top}/sparksmith-desktop.exe"),
            Zipped::File(0o755),
            b"new desktop".to_vec(),
        ),
        (
            format!("{top}/library/new.json"),
            Zipped::File(0o644),
            b"{}".to_vec(),
        ),
        (
            format!("{top}/licences/LICENSE-MIT"),
            Zipped::File(0o644),
            b"new licence".to_vec(),
        ),
        (
            format!("{top}/file-type.ps1"),
            Zipped::File(0o644),
            b"# new".to_vec(),
        ),
        (
            format!("{top}/README.txt"),
            Zipped::File(0o644),
            b"new readme".to_vec(),
        ),
    ];
    let borrowed: Vec<(&str, Zipped, &[u8])> = entries
        .iter()
        .map(|(n, k, d)| (n.as_str(), *k, d.as_slice()))
        .collect();
    zip_file(&dir.join(&name), &borrowed)?;
    let actual = sha256_file(&dir.join(&name))?;
    std::fs::write(dir.join(SUMS), format!("{actual}  {name}\n"))?;
    let size = std::fs::metadata(dir.join(&name))?.len();
    answer(dir, version, &[(name.as_str(), size), (SUMS, 100)])
}

/// An unpacked older Windows package at `parent/<its folder>`, with a file
/// of the person's beside the programs.
fn old_windows_install(parent: &Path) -> Fallible<PathBuf> {
    let dir = parent.join(WINDOWS.top_folder(OLD));
    std::fs::create_dir_all(dir.join("library"))?;
    std::fs::create_dir_all(dir.join("licences"))?;
    std::fs::write(dir.join("sparksmith-desktop.exe"), "old desktop")?;
    std::fs::write(dir.join("sparksmith.exe"), "old cli")?;
    std::fs::write(dir.join("file-type.ps1"), "# old")?;
    std::fs::write(dir.join("README.txt"), "old readme")?;
    std::fs::write(dir.join("library/old.json"), "{}")?;
    std::fs::write(dir.join("licences/LICENSE-MIT"), "old licence")?;
    std::fs::write(dir.join("board.sparksmith"), "the person's")?;
    Ok(dir)
}

/// The Windows folder is the old copy, the person's file is there, and the
/// update left nothing but its lock file.
fn windows_unchanged(dir: &Path, what: &str) -> Fallible {
    for (file, text) in [
        ("sparksmith-desktop.exe", "old desktop"),
        ("sparksmith.exe", "old cli"),
        ("file-type.ps1", "# old"),
        ("README.txt", "old readme"),
        ("licences/LICENSE-MIT", "old licence"),
        ("board.sparksmith", "the person's"),
    ] {
        assert_eq!(
            std::fs::read_to_string(dir.join(file))?,
            text,
            "{what}: {file}"
        );
    }
    assert!(dir.join("library/old.json").exists(), "{what}");
    assert!(!dir.join("library/new.json").exists(), "{what}");
    let mut left: Vec<String> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            lock::LOCK_FILE,
            "README.txt",
            "board.sparksmith",
            "file-type.ps1",
            "library",
            "licences",
            "sparksmith-desktop.exe",
            "sparksmith.exe"
        ],
        "{what}"
    );
    Ok(())
}

fn run_windows(
    release: &Release,
    feed: &Path,
    dir: &Path,
    hooks: &Hooks<'_>,
) -> Result<Installed, Error> {
    run_with(
        release,
        OLD,
        &Shape::WindowsFolder(dir.to_path_buf()),
        &net(feed),
        &Progress::default(),
        hooks,
    )
}

/// The steps of a Windows update, in their order: one per part.
const WINDOWS_STEPS: [&str; 6] = [
    "README.txt",
    "file-type.ps1",
    "library",
    "licences",
    "sparksmith.exe",
    "sparksmith-desktop.exe",
];

#[test]
fn a_windows_folder_has_its_parts_replaced_and_the_old_ones_wait_inside() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = windows_release_files(feed.path(), NEW, &reports(NEW))?;
    let place = tempfile::tempdir()?;
    let dir = old_windows_install(place.path())?;
    let order = std::sync::Mutex::new(Vec::new());
    let hooks = Hooks {
        before: &|step| {
            if let Ok(mut order) = order.lock() {
                order.push(step.to_string());
            }
            Ok(())
        },
        ..Hooks::default()
    };
    let installed = run_windows(&release, feed.path(), &dir, &hooks)?;
    assert_eq!(
        order.lock().map_err(|e| e.to_string())?.as_slice(),
        WINDOWS_STEPS,
        "the programs go last"
    );
    let outcome = &installed.outcome;
    assert_eq!(outcome.version, NEW);
    assert_eq!(outcome.program, dir.join("sparksmith-desktop.exe"));
    assert_eq!(
        std::fs::read_to_string(dir.join("sparksmith-desktop.exe"))?,
        "new desktop"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("README.txt"))?,
        "new readme"
    );
    assert!(dir.join("library/new.json").exists());
    assert!(!dir.join("library/old.json").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("board.sparksmith"))?,
        "the person's",
        "what isn't the package's stays"
    );
    // The session's library is the old one, inside the staging folder.
    assert!(outcome.old_library.join("old.json").exists(), "{outcome:?}");
    let shape = Shape::WindowsFolder(dir.clone());
    clean_up(&shape, NEW);
    assert!(outcome.old_library.exists(), "kept while the lock is held");
    let old_library = outcome.old_library.clone();
    drop(installed);
    // The next start is the new version: what the update left goes.
    clean_up(&shape, NEW);
    assert!(!old_library.exists());
    let mut left: Vec<String> = std::fs::read_dir(&dir)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            lock::LOCK_FILE,
            "README.txt",
            "board.sparksmith",
            "file-type.ps1",
            "library",
            "licences",
            "sparksmith-desktop.exe",
            "sparksmith.exe"
        ]
    );
    Ok(())
}

#[test]
fn a_failure_partway_through_a_windows_folder_undoes_every_step() -> Fallible {
    for failing in WINDOWS_STEPS {
        let feed = tempfile::tempdir()?;
        let release = windows_release_files(feed.path(), NEW, &reports(NEW))?;
        let place = tempfile::tempdir()?;
        let dir = old_windows_install(place.path())?;
        let hooks = Hooks {
            before: &|step| {
                if step == failing {
                    Err(Halt::Fail(format!("{step} failed")))
                } else {
                    Ok(())
                }
            },
            ..Hooks::default()
        };
        let result = run_windows(&release, feed.path(), &dir, &hooks);
        assert!(
            matches!(&result, Err(Error::Failed(why)) if why.contains(failing)),
            "{failing}: {:?}",
            result.as_ref().err()
        );
        windows_unchanged(&dir, failing)?;
    }
    Ok(())
}

#[test]
fn a_crash_at_any_step_of_a_windows_folder_is_rolled_back_at_the_next_start() -> Fallible {
    for crashing in WINDOWS_STEPS {
        let feed = tempfile::tempdir()?;
        let release = windows_release_files(feed.path(), NEW, &reports(NEW))?;
        let place = tempfile::tempdir()?;
        let dir = old_windows_install(place.path())?;
        let hooks = Hooks {
            before: &|step| {
                if step == crashing {
                    Err(Halt::Crash)
                } else {
                    Ok(())
                }
            },
            ..Hooks::default()
        };
        assert!(run_windows(&release, feed.path(), &dir, &hooks).is_err());
        // The old version starts (its program is still in place) and puts
        // everything back first.
        clean_up(&Shape::WindowsFolder(dir.clone()), OLD);
        windows_unchanged(&dir, crashing)?;
    }
    Ok(())
}

#[test]
fn a_windows_package_that_reports_another_version_is_refused() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = windows_release_files(feed.path(), NEW, &reports(OLD))?;
    let place = tempfile::tempdir()?;
    let dir = old_windows_install(place.path())?;
    let result = run_windows(&release, feed.path(), &dir, &Hooks::default());
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("reports")),
        "{:?}",
        result.as_ref().err()
    );
    windows_unchanged(&dir, "wrong version")
}

#[test]
fn only_the_windows_package_s_folder_updates_in_place() -> Fallible {
    let place = tempfile::tempdir()?;
    let dir = old_windows_install(place.path())?;
    assert_eq!(
        detect_on(WINDOWS, &dir.join("sparksmith-desktop.exe")),
        Shape::WindowsFolder(dir.clone())
    );
    assert_eq!(
        detect_on(WINDOWS, &dir.join("Sparksmith-Desktop.EXE")),
        Shape::WindowsFolder(dir.clone()),
        "Windows names ignore case"
    );
    assert_eq!(
        detect_on(WINDOWS, &dir.join("sparksmith.exe")),
        Shape::Other
    );
    std::fs::remove_file(dir.join("sparksmith.exe"))?;
    assert_eq!(
        detect_on(WINDOWS, &dir.join("sparksmith-desktop.exe")),
        Shape::Other
    );
    std::fs::write(dir.join("sparksmith.exe"), "old cli")?;
    std::fs::remove_dir_all(dir.join("library"))?;
    assert_eq!(
        detect_on(WINDOWS, &dir.join("sparksmith-desktop.exe")),
        Shape::Other
    );
    assert_eq!(
        WINDOWS.asset_name("0.1.0-alpha.3"),
        "sparksmith-0.1.0-alpha.3-windows-x86_64.zip"
    );
    Ok(())
}

const MACOS: Platform = Platform::MacosArm64;

/// The files of a macOS arm64 release of `version`, packed with `Sparksmith.app`
/// at the top of `sparksmith-<version>-macos-arm64.app.zip`.
fn macos_release_files(
    dir: &Path,
    version: &str,
    reports: &str,
    include_plist: bool,
) -> Fallible<Release> {
    use crate::unpack::tests::{Zipped, zip_file};
    let top = MACOS.top_folder(version);
    let name = MACOS.asset_name(version);
    let cli = format!("#!/bin/sh\necho '{reports}'\n");
    let mut entries: Vec<(String, Zipped, Vec<u8>)> = vec![
        (
            format!("{top}/Contents/MacOS/sparksmith"),
            Zipped::File(0o755),
            cli.into_bytes(),
        ),
        (
            format!("{top}/Contents/MacOS/sparksmith-desktop"),
            Zipped::File(0o755),
            b"new macos desktop".to_vec(),
        ),
        (
            format!("{top}/Contents/Resources/library/new.json"),
            Zipped::File(0o644),
            b"{}".to_vec(),
        ),
        (
            format!("{top}/Contents/_CodeSignature/CodeResources"),
            Zipped::File(0o644),
            b"<plist>new sig</plist>".to_vec(),
        ),
        // AppleDouble sidecar metadata emitted by `ditto -c -k --keepParent`.
        (
            format!("__MACOSX/{top}/Contents/._Info.plist"),
            Zipped::File(0o644),
            b"appledouble".to_vec(),
        ),
    ];
    if include_plist {
        entries.push((
            format!("{top}/Contents/Info.plist"),
            Zipped::File(0o644),
            format!("<plist>{version}</plist>").into_bytes(),
        ));
    }
    let borrowed: Vec<(&str, Zipped, &[u8])> = entries
        .iter()
        .map(|(n, k, d)| (n.as_str(), *k, d.as_slice()))
        .collect();
    zip_file(&dir.join(&name), &borrowed)?;
    let actual = sha256_file(&dir.join(&name))?;
    std::fs::write(dir.join(SUMS), format!("{actual}  {name}\n"))?;
    let size = std::fs::metadata(dir.join(&name))?.len();
    answer(dir, version, &[(name.as_str(), size), (SUMS, 100)])
}

/// An older `Sparksmith.app` bundle inside `parent` (e.g. `/Applications`).
fn old_macos_install(parent: &Path) -> Fallible<PathBuf> {
    let app = parent.join(MACOS.top_folder(OLD));
    std::fs::create_dir_all(app.join("Contents/MacOS"))?;
    std::fs::create_dir_all(app.join("Contents/Resources/library"))?;
    std::fs::create_dir_all(app.join("Contents/_CodeSignature"))?;
    std::fs::write(
        app.join("Contents/MacOS/sparksmith-desktop"),
        "old macos desktop",
    )?;
    std::fs::write(
        app.join("Contents/MacOS/sparksmith"),
        format!("#!/bin/sh\necho '{}'\n", reports(OLD)),
    )?;
    set_executable(&app.join("Contents/MacOS/sparksmith"))?;
    std::fs::write(
        app.join("Contents/Info.plist"),
        format!("<plist>{OLD}</plist>"),
    )?;
    std::fs::write(app.join("Contents/Resources/library/old.json"), "{}")?;
    std::fs::write(
        app.join("Contents/_CodeSignature/CodeResources"),
        "<plist>old sig</plist>",
    )?;
    Ok(app)
}

/// The macOS bundle is the old copy, untouched (no marker written inside),
/// and nothing but the lock file is left beside it.
fn macos_unchanged(place: &Path, app: &Path, what: &str) -> Fallible {
    assert_eq!(
        std::fs::read_to_string(app.join("Contents/MacOS/sparksmith-desktop"))?,
        "old macos desktop",
        "{what}"
    );
    assert_eq!(
        std::fs::read_to_string(app.join("Contents/Info.plist"))?,
        format!("<plist>{OLD}</plist>"),
        "{what}"
    );
    assert!(
        app.join("Contents/Resources/library/old.json").exists(),
        "{what}"
    );
    assert!(
        !app.join("Contents/Resources/library/new.json").exists(),
        "{what}"
    );
    assert!(
        !app.join(OLD_MARKER).exists(),
        "{what}: old marker must not touch a live .app bundle"
    );
    let staged: Vec<String> = std::fs::read_dir(place)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with('.') && n != lock::LOCK_FILE)
        .collect();
    assert!(staged.is_empty(), "{what}: left beside bundle: {staged:?}");
    Ok(())
}

fn run_macos(
    release: &Release,
    feed: &Path,
    app: &Path,
    hooks: &Hooks<'_>,
) -> Result<Installed, Error> {
    run_with(
        release,
        OLD,
        &Shape::MacosApp(app.to_path_buf()),
        &net(feed),
        &Progress::default(),
        hooks,
    )
}

#[test]
fn a_macos_app_bundle_is_swapped_atomically_and_cleaned_up_on_next_start() -> Fallible {
    use std::os::unix::fs::PermissionsExt;
    let feed = tempfile::tempdir()?;
    let release = macos_release_files(feed.path(), NEW, &reports(NEW), true)?;
    let place = tempfile::tempdir()?;
    let app = old_macos_install(place.path())?;
    let mut running = std::fs::File::open(app.join("Contents/MacOS/sparksmith-desktop"))?;
    let shape = detect_on(MACOS, &app.join("Contents/MacOS/sparksmith-desktop"));
    assert_eq!(shape, Shape::MacosApp(app.clone()));
    assert!(shape.updates_in_place());

    let installed = run_macos(&release, feed.path(), &app, &Hooks::default())?;
    let outcome = &installed.outcome;
    assert_eq!(outcome.version, NEW);
    assert_eq!(
        outcome.program,
        app.join("Contents/MacOS/sparksmith-desktop")
    );
    assert_eq!(
        std::fs::read_to_string(app.join("Contents/MacOS/sparksmith-desktop"))?,
        "new macos desktop"
    );
    assert_eq!(
        std::fs::read_to_string(app.join("Contents/Info.plist"))?,
        format!("<plist>{NEW}</plist>")
    );
    assert!(app.join("Contents/Resources/library/new.json").exists());
    assert!(!app.join("Contents/Resources/library/old.json").exists());
    assert!(
        !app.join(OLD_MARKER).exists(),
        "new .app bundle must stay untouched for code signing"
    );
    for bin in [
        "Contents/MacOS/sparksmith-desktop",
        "Contents/MacOS/sparksmith",
    ] {
        let mode = std::fs::metadata(app.join(bin))?.permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "{bin} must remain executable");
    }

    // The running binary still reads its old contents via the open descriptor.
    let mut text = String::new();
    std::io::Read::read_to_string(&mut running, &mut text)?;
    assert_eq!(text, "old macos desktop");

    // The old bundle waits beside it as `.Sparksmith.app.old`, marked as ours.
    let old = old_folder(&app)?;
    assert_eq!(old, place.path().join(".Sparksmith.app.old"));
    assert!(old.join(OLD_MARKER).is_file());
    assert_eq!(outcome.old_library, old.join("Contents/Resources/library"));
    assert!(outcome.old_library.join("old.json").exists());

    // While the session holds the lock, another window's clean_up leaves `.old` intact.
    clean_up(&shape, NEW);
    assert!(old.exists(), "kept while lock is held");

    // Once the updated session exits and the new version starts, `.old` and staging go.
    drop(installed);
    std::fs::write(place.path().join("OtherApp.app"), "kept")?;
    clean_up(&shape, NEW);
    assert!(!old.exists(), "old bundle removed on next start");
    let mut left: Vec<String> = std::fs::read_dir(place.path())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n != lock::LOCK_FILE)
        .collect();
    left.sort();
    assert_eq!(left, ["OtherApp.app", "Sparksmith.app"]);
    Ok(())
}

#[test]
fn a_failure_or_crash_in_macos_app_swap_rolls_back_cleanly() -> Fallible {
    for step_name in ["exchange", "old"] {
        // Explicit failure rolls back immediately.
        let feed = tempfile::tempdir()?;
        let release = macos_release_files(feed.path(), NEW, &reports(NEW), true)?;
        let place = tempfile::tempdir()?;
        let app = old_macos_install(place.path())?;
        let hooks = Hooks {
            before: &|step| {
                if step == step_name {
                    Err(Halt::Fail(format!("{step} failed")))
                } else {
                    Ok(())
                }
            },
            ..Hooks::default()
        };
        let result = run_macos(&release, feed.path(), &app, &hooks);
        assert!(result.is_err(), "fail at {step_name}");
        macos_unchanged(place.path(), &app, &format!("fail at {step_name}"))?;

        // Crash leaves the journal; next start's clean_up rolls back completely.
        let feed = tempfile::tempdir()?;
        let release = macos_release_files(feed.path(), NEW, &reports(NEW), true)?;
        let place = tempfile::tempdir()?;
        let app = old_macos_install(place.path())?;
        let hooks = Hooks {
            before: &|step| {
                if step == step_name {
                    Err(Halt::Crash)
                } else {
                    Ok(())
                }
            },
            ..Hooks::default()
        };
        let result = run_macos(&release, feed.path(), &app, &hooks);
        assert!(result.is_err(), "crash at {step_name}");
        clean_up(&Shape::MacosApp(app.clone()), OLD);
        macos_unchanged(place.path(), &app, &format!("crash at {step_name}"))?;
    }
    Ok(())
}

#[test]
fn a_macos_app_package_without_plist_or_on_readonly_parent_is_refused() -> Fallible {
    use std::os::unix::fs::PermissionsExt;
    // Missing Info.plist in the downloaded zip.
    let feed = tempfile::tempdir()?;
    let release = macos_release_files(feed.path(), NEW, &reports(NEW), false)?;
    let place = tempfile::tempdir()?;
    let app = old_macos_install(place.path())?;
    let result = run_macos(&release, feed.path(), &app, &Hooks::default());
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("Info.plist")),
        "{result:?}"
    );
    macos_unchanged(place.path(), &app, "missing Info.plist")?;

    // Unwritable parent folder (e.g. mounted read-only DMG or App Translocation).
    let feed = tempfile::tempdir()?;
    let release = macos_release_files(feed.path(), NEW, &reports(NEW), true)?;
    let place = tempfile::tempdir()?;
    let app = old_macos_install(place.path())?;
    drop(lock::try_lock(place.path())?);
    std::fs::set_permissions(place.path(), std::fs::Permissions::from_mode(0o555))?;
    if writable(place.path()).is_ok() {
        std::fs::set_permissions(place.path(), std::fs::Permissions::from_mode(0o755))?;
        return Ok(());
    }
    let result = run_macos(&release, feed.path(), &app, &Hooks::default());
    std::fs::set_permissions(place.path(), std::fs::Permissions::from_mode(0o755))?;
    assert!(
        matches!(&result, Err(Error::Failed(why)) if why.contains("isn't writable")),
        "{result:?}"
    );
    macos_unchanged(place.path(), &app, "read-only parent")
}

#[test]
fn only_a_valid_macos_app_bundle_updates_in_place() -> Fallible {
    let place = tempfile::tempdir()?;
    let app = old_macos_install(place.path())?;
    let desktop = app.join("Contents/MacOS/sparksmith-desktop");
    assert_eq!(detect_on(MACOS, &desktop), Shape::MacosApp(app.clone()));
    assert_eq!(MACOS.top_folder("0.1.0-alpha.3"), "Sparksmith.app");
    assert_eq!(
        MACOS.asset_name("0.1.0-alpha.3"),
        "sparksmith-0.1.0-alpha.3-macos-arm64.app.zip"
    );

    // Wrong binary name (CLI instead of desktop).
    assert_eq!(
        detect_on(MACOS, &app.join("Contents/MacOS/sparksmith")),
        Shape::Other
    );
    // Missing Info.plist.
    std::fs::remove_file(app.join("Contents/Info.plist"))?;
    assert_eq!(detect_on(MACOS, &desktop), Shape::Other);
    std::fs::write(app.join("Contents/Info.plist"), "<plist/>")?;
    // Missing CLI binary.
    std::fs::remove_file(app.join("Contents/MacOS/sparksmith"))?;
    assert_eq!(detect_on(MACOS, &desktop), Shape::Other);
    std::fs::write(app.join("Contents/MacOS/sparksmith"), "cli")?;
    // Missing library directory.
    std::fs::remove_dir_all(app.join("Contents/Resources/library"))?;
    assert_eq!(detect_on(MACOS, &desktop), Shape::Other);
    std::fs::create_dir_all(app.join("Contents/Resources/library"))?;
    assert_eq!(detect_on(MACOS, &desktop), Shape::MacosApp(app.clone()));

    // Renamed bundle still ending in `.app` is accepted; non-`.app` folder is not.
    let renamed = place.path().join("Sparksmith Beta.app");
    std::fs::rename(&app, &renamed)?;
    assert_eq!(
        detect_on(MACOS, &renamed.join("Contents/MacOS/sparksmith-desktop")),
        Shape::MacosApp(renamed.clone())
    );
    let plain = place.path().join("Sparksmith");
    std::fs::rename(&renamed, &plain)?;
    assert_eq!(
        detect_on(MACOS, &plain.join("Contents/MacOS/sparksmith-desktop")),
        Shape::Other
    );
    let bare_ext = place.path().join(".app");
    std::fs::rename(&plain, &bare_ext)?;
    assert_eq!(
        detect_on(MACOS, &bare_ext.join("Contents/MacOS/sparksmith-desktop")),
        Shape::Other
    );
    Ok(())
}

#[test]
fn recheck_ignores_build_metadata_only_version_bump() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    // Overwrite releases.json so the re-check advertises `NEW+build.99` (same
    // SemVer precedence, different build metadata, no matching package file).
    let name = asset_name(&format!("{NEW}+build.99")).ok_or("no platform")?;
    let _ = answer(
        feed.path(),
        &format!("{NEW}+build.99"),
        &[(name.as_str(), 100), (SUMS, 100)],
    )?;

    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let installed = run_folder(&release, feed.path(), &dir, &Hooks::default())?;
    assert_eq!(
        installed.outcome.version, NEW,
        "build metadata alone must not supersede the selected release"
    );
    Ok(())
}
