//! Update now on temporary folders: a release served from files, a package
//! whose command line is a script that reports its version.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use super::*;
use crate::release::parse_list;
use crate::unpack::tests::tar_xz;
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
        "[Desktop Entry]\nName=Sparksmith\nExec=sparksmith-desktop %f\nType=Application\n";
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
    let tag = format!("v{version}");
    let url = |file: &str| format!("{}{tag}/{file}", crate::DOWNLOAD_PREFIX);
    let size = std::fs::metadata(dir.join(&name))?.len();
    let answer = serde_json::json!([{
        "tag_name": tag, "name": "", "prerelease": true, "draft": false, "body": "",
        "html_url": format!("{}/tag/{tag}", crate::RELEASES_PAGE),
        "assets": [
            {"name": name, "browser_download_url": url(&name), "size": size},
            {"name": SUMS, "browser_download_url": url(SUMS), "size": 100},
        ]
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

fn net(dir: &Path) -> Net {
    let (get, download) = crate::net::files(dir);
    Net { get, download }
}

fn reports(version: &str) -> String {
    format!("Sparksmith {version} (1a2b3c4d5e)")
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
    let outcome = run(
        &release,
        OLD,
        &shape,
        &net(feed.path()),
        &Progress::default(),
    )?;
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
    assert!(old.join("bin/sparksmith-desktop").exists());
    // At the next start, only what the update left goes.
    std::fs::write(place.path().join("someone-else.txt"), "kept")?;
    clean_up(&detect(&dir.join("bin/sparksmith-desktop")));
    assert!(!old.exists());
    let mut left: Vec<String> = std::fs::read_dir(place.path())?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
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
fn the_two_rename_swap_works_where_the_exchange_does_not() -> Fallible {
    let place = tempfile::tempdir()?;
    let (a, b) = (place.path().join("a"), place.path().join("b"));
    std::fs::create_dir_all(&a)?;
    std::fs::create_dir_all(&b)?;
    std::fs::write(a.join("f"), "a")?;
    std::fs::write(b.join("f"), "b")?;
    exchange_by_renames(&a, &b)?;
    assert_eq!(std::fs::read_to_string(a.join("f"))?, "b");
    assert_eq!(std::fs::read_to_string(b.join("f"))?, "a");
    exchange(&a, &b)?;
    assert_eq!(std::fs::read_to_string(a.join("f"))?, "a");
    // With nothing to swap with, the first rename is undone.
    assert!(exchange_by_renames(&a, &place.path().join("missing")).is_err());
    assert_eq!(std::fs::read_to_string(a.join("f"))?, "a");
    assert!(!place.path().join("a.swap").exists());
    Ok(())
}

/// The installation is exactly as it was, and no staging is left.
fn unchanged(place: &Path, dir: &Path) -> Fallible {
    assert_eq!(
        std::fs::read_to_string(dir.join("bin/sparksmith-desktop"))?,
        "old desktop"
    );
    assert!(dir.join("share/sparksmith/library/old.json").exists());
    let staged = std::fs::read_dir(place)?
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with('.'));
    assert!(!staged, "nothing is left beside the folder");
    Ok(())
}

#[test]
fn a_download_that_does_not_match_the_list_is_deleted_and_nothing_changes() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), Some(&"0".repeat(64)))?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let result = run(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net(feed.path()),
        &Progress::default(),
    );
    assert!(
        result.as_ref().is_err_and(|e| e.contains("doesn't match")),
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
    let result = run(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net(feed.path()),
        &Progress::default(),
    );
    assert!(
        result
            .as_ref()
            .is_err_and(|e| e.contains("not 0.1.0-alpha.3")),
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
    let result = run(
        &without_list,
        OLD,
        &Shape::Folder(dir.clone()),
        &net(feed.path()),
        &Progress::default(),
    );
    assert!(
        result
            .as_ref()
            .is_err_and(|e| e.contains("has no SHA256SUMS.txt")),
        "{result:?}"
    );
    release.assets.retain(|a| a.name == SUMS);
    let result = run(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net(feed.path()),
        &Progress::default(),
    );
    assert!(
        result.as_ref().is_err_and(|e| e.contains("has no package")),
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
    let result = run(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net,
        &Progress::default(),
    );
    std::fs::set_permissions(place.path(), std::fs::Permissions::from_mode(0o755))?;
    assert!(
        result.as_ref().is_err_and(|e| e.contains("isn't writable")),
        "{result:?}"
    );
    assert_eq!(downloads.load(Ordering::Relaxed), 0, "nothing was fetched");
    unchanged(place.path(), &dir)
}

#[test]
fn cancel_stops_the_update_and_changes_nothing() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let place = tempfile::tempdir()?;
    let dir = old_folder_install(place.path())?;
    let progress = Progress::default();
    progress.cancel.store(true, Ordering::Relaxed);
    let result = run(
        &release,
        OLD,
        &Shape::Folder(dir.clone()),
        &net(feed.path()),
        &progress,
    );
    assert_eq!(result, Err("cancelled".into()));
    unchanged(place.path(), &dir)
}

#[test]
fn an_installed_copy_is_replaced_where_install_sh_put_it() -> Fallible {
    let feed = tempfile::tempdir()?;
    let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
    let prefix = tempfile::tempdir()?;
    old_prefix_install(prefix.path())?;
    let shape = detect(&prefix.path().join("bin/sparksmith-desktop"));
    assert_eq!(shape, Shape::Installed(prefix.path().to_path_buf()));
    let outcome = run(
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
    // The menu entry starts the program where it is, as install.sh writes it.
    let entry = std::fs::read_to_string(p.join(DESKTOP_FILE))?;
    assert!(
        entry.contains(&format!(
            "Exec=\"{}\" %f",
            p.join("bin/sparksmith-desktop").display()
        )),
        "{entry}"
    );
    assert!(p.join(MIME_FILE).exists() && p.join(ICON_FILE).exists());
    assert!(outcome.old_library.join("old.json").exists(), "{outcome:?}");
    // The next start removes the old programs and the staging.
    clean_up(&shape);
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

#[test]
fn a_failure_partway_through_an_installed_copy_undoes_every_step() -> Fallible {
    for failing in ["share/doc/sparksmith", "sparksmith-desktop", MIME_FILE] {
        let feed = tempfile::tempdir()?;
        let release = release_files(feed.path(), NEW, &reports(NEW), None)?;
        let prefix = tempfile::tempdir()?;
        old_prefix_install(prefix.path())?;
        let p = prefix.path();
        let shape = Shape::Installed(p.to_path_buf());
        let result = run_with(
            &release,
            OLD,
            &shape,
            &net(feed.path()),
            &Progress::default(),
            &|step| {
                if step == failing {
                    Err(format!("{step} failed"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_err(), "{failing}");
        assert_eq!(
            std::fs::read_to_string(p.join("bin/sparksmith-desktop"))?,
            "old desktop",
            "{failing}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("bin/sparksmith"))?,
            "old cli",
            "{failing}"
        );
        assert!(
            p.join("share/sparksmith/library/old.json").exists(),
            "{failing}"
        );
        assert_eq!(
            std::fs::read_to_string(p.join("share/doc/sparksmith/LICENSE-MIT"))?,
            "old licence"
        );
        assert_eq!(
            std::fs::read_to_string(p.join(DESKTOP_FILE))?,
            "[Desktop Entry]\nExec=\"/old/place\" %f\n",
            "{failing}"
        );
        assert!(!p.join(MIME_FILE).exists(), "{failing}");
        let leftovers: Vec<String> = std::fs::read_dir(p.join("bin"))?
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(leftovers.is_empty(), "{failing}: {leftovers:?}");
    }
    Ok(())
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
fn the_menu_entry_starts_the_program_where_it_is() {
    let entry =
        "[Desktop Entry]\nName=Sparksmith\nExec=sparksmith-desktop %f\nIcon=io.sparksmith.app\n";
    assert_eq!(
        with_exec(entry, Path::new("/home/a b/.local/bin/sparksmith-desktop")),
        "[Desktop Entry]\nName=Sparksmith\nExec=\"/home/a b/.local/bin/sparksmith-desktop\" %f\nIcon=io.sparksmith.app\n"
    );
    assert!(with_exec("[Desktop Entry]\n", Path::new("/p")).contains("Exec=\"/p\" %f"));
}
