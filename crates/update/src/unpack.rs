//! Unpacking a downloaded package, safely: only regular files and folders
//! under one top folder of the expected name. Absolute paths, `..`, links,
//! devices and anything past the bounds are refused, and a refusal leaves
//! nothing behind.

use std::io::{BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};

/// No package holds more entries than this.
pub const MAX_ENTRIES: usize = 20_000;
/// Nor more bytes, unpacked (its tar stream included).
pub const MAX_UNPACKED: u64 = 4 << 30;

/// Unpack the tar.xz `archive` into `into` (created; it must not exist),
/// which then holds exactly the folder `top`; its path. `cancelled` is asked
/// between entries.
pub fn unpack_tar_xz(
    archive: &Path,
    into: &Path,
    top: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    std::fs::create_dir(into).map_err(|e| format!("{}: {e}", into.display()))?;
    let result = unpack_inner(archive, into, top, cancelled);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(into);
    }
    result
}

/// Unpack the zip `archive` into `into`, as [`unpack_tar_xz`] does.
pub fn unpack_zip(
    archive: &Path,
    into: &Path,
    top: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    std::fs::create_dir(into).map_err(|e| format!("{}: {e}", into.display()))?;
    let result = read_zip(archive, into, top, cancelled).and_then(|()| {
        let folder = into.join(top);
        if folder.is_dir() {
            Ok(folder)
        } else {
            Err(format!("the package has no folder {top}"))
        }
    });
    if result.is_err() {
        let _ = std::fs::remove_dir_all(into);
    }
    result
}

fn read_zip(
    archive: &Path,
    into: &Path,
    top: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let file = std::fs::File::open(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file))
        .map_err(|e| format!("the package isn't a readable zip: {e}"))?;
    if zip.len() > MAX_ENTRIES {
        return Err(format!("the package has more than {MAX_ENTRIES} entries"));
    }
    let mut bytes = 0u64;
    for index in 0..zip.len() {
        if cancelled() {
            return Err("cancelled".into());
        }
        let mut entry = zip
            .by_index(index)
            .map_err(|e| format!("the package's zip: {e}"))?;
        let name = entry
            .name()
            .map_err(|e| format!("the package's zip: {e}"))?
            .into_owned();
        // Zip names separate with `/` only; a `\` or a drive would read
        // differently on Windows.
        if name.contains('\\') || name.contains(':') {
            return Err(format!("the package holds an unsafe path: {name}"));
        }
        // macOS `ditto -c -k --keepParent` writes AppleDouble extended-attribute
        // sidecars under `__MACOSX/` beside the app bundle; skip them without
        // writing anything outside `top`.
        if is_macos_metadata(&name) {
            continue;
        }
        let relative = checked_path(Path::new(&name), top)?;
        let target = into.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
            continue;
        }
        if entry.is_symlink() || !entry.is_file() {
            return Err(format!(
                "the package holds {name}, which is no file or folder"
            ));
        }
        let size = entry.size();
        bytes = bytes.saturating_add(size);
        if bytes > MAX_UNPACKED {
            return Err("the package unpacks to more than 4 GiB".into());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let executable = entry.unix_mode().is_some_and(|m| m & 0o111 != 0);
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| format!("{}: {e}", target.display()))?;
        // One byte past the stated size shows an entry that lies about it.
        let copied = std::io::copy(&mut (&mut entry).take(size.saturating_add(1)), &mut out)
            .map_err(|e| format!("{}: {e}", target.display()))?;
        if copied != size {
            return Err(format!("{name} isn't the size the package states"));
        }
        out.flush()
            .map_err(|e| format!("{}: {e}", target.display()))?;
        set_mode(&target, executable)?;
    }
    Ok(())
}

fn unpack_inner(
    archive: &Path,
    into: &Path,
    top: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<PathBuf, String> {
    // The xz stream is decompressed to a tar file beside it first (the
    // decoder takes the stream whole), counted against the bound and polled
    // for cancellation throughout decompression.
    let tar_path = into.with_extension("tar");
    let decompressed = decompress(archive, &tar_path, cancelled);
    let read = decompressed.and_then(|()| read_tar(&tar_path, into, top, cancelled));
    let _ = std::fs::remove_file(&tar_path);
    read?;
    let folder = into.join(top);
    if !folder.is_dir() {
        return Err(format!("the package has no folder {top}"));
    }
    Ok(folder)
}

/// A writer that fails past [`MAX_UNPACKED`] bytes or when cancelled.
struct Bounded<'a, W: Write> {
    inner: W,
    written: u64,
    cancelled: &'a dyn Fn() -> bool,
    was_cancelled: bool,
}

impl<W: Write> Write for Bounded<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if (self.cancelled)() {
            self.was_cancelled = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        self.written = self.written.saturating_add(buf.len() as u64);
        if self.written > MAX_UNPACKED {
            return Err(std::io::Error::other(
                "the package unpacks to more than 4 GiB",
            ));
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn decompress(archive: &Path, to: &Path, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    if cancelled() {
        return Err("cancelled".into());
    }
    let input = std::fs::File::open(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
    let output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .map_err(|e| format!("{}: {e}", to.display()))?;
    let mut bounded = Bounded {
        inner: std::io::BufWriter::new(output),
        written: 0,
        cancelled,
        was_cancelled: false,
    };
    if let Err(e) = lzma_rs::xz_decompress(&mut BufReader::new(input), &mut bounded) {
        if bounded.was_cancelled || cancelled() {
            return Err("cancelled".into());
        }
        return Err(format!("the package isn't a readable tar.xz: {e}"));
    }
    if cancelled() {
        return Err("cancelled".into());
    }
    bounded
        .flush()
        .map_err(|e| format!("{}: {e}", to.display()))
}

fn read_tar(
    tar_path: &Path,
    into: &Path,
    top: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let file = std::fs::File::open(tar_path).map_err(|e| format!("{}: {e}", tar_path.display()))?;
    let mut archive = tar::Archive::new(BufReader::new(file));
    let entries = archive
        .entries()
        .map_err(|e| format!("the package's tar: {e}"))?;
    let mut count = 0usize;
    let mut bytes = 0u64;
    for entry in entries {
        if cancelled() {
            return Err("cancelled".into());
        }
        let mut entry = entry.map_err(|e| format!("the package's tar: {e}"))?;
        count += 1;
        if count > MAX_ENTRIES {
            return Err(format!("the package has more than {MAX_ENTRIES} entries"));
        }
        let path = entry
            .path()
            .map_err(|e| format!("the package's tar: {e}"))?
            .into_owned();
        let relative = checked_path(&path, top)?;
        let target = into.join(&relative);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| format!("{}: {e}", target.display()))?;
            continue;
        }
        if !kind.is_file() {
            return Err(format!(
                "the package holds {}, which is no file or folder",
                path.display()
            ));
        }
        let size = entry
            .header()
            .size()
            .map_err(|e| format!("the package's tar: {e}"))?;
        bytes = bytes.saturating_add(size);
        if bytes > MAX_UNPACKED {
            return Err("the package unpacks to more than 4 GiB".into());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let executable = entry.header().mode().is_ok_and(|m| m & 0o111 != 0);
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| format!("{}: {e}", target.display()))?;
        let copied = std::io::copy(&mut (&mut entry).take(size), &mut out)
            .map_err(|e| format!("{}: {e}", target.display()))?;
        if copied != size {
            return Err(format!("{} is cut short in the package", path.display()));
        }
        out.flush()
            .map_err(|e| format!("{}: {e}", target.display()))?;
        set_mode(&target, executable)?;
    }
    Ok(())
}

/// AppleDouble metadata entries macOS `ditto -c -k` adds beside a bundle when
/// files carry extended attributes. Nothing under `__MACOSX/` is written.
fn is_macos_metadata(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(first)) if first == "__MACOSX")
        && components.all(|c| matches!(c, Component::Normal(_)))
}

/// The entry's path relative to the folder it unpacks into, when it is
/// `top` or inside it and has nothing but plain names (a leading `./` is
/// allowed).
fn checked_path(path: &Path, top: &str) -> Result<PathBuf, String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => parts.push(name.to_owned()),
            Component::CurDir if parts.is_empty() => {}
            _ => {
                return Err(format!(
                    "the package holds an unsafe path: {}",
                    path.display()
                ));
            }
        }
    }
    match parts.first() {
        Some(first) if first == top => Ok(parts.iter().collect()),
        _ => Err(format!(
            "the package holds {} outside its folder {top}",
            path.display()
        )),
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, executable: bool) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: bool) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A tar entry written by hand, so tests can make the unsafe ones the
    /// builder itself refuses.
    pub(crate) fn raw(out: &mut Vec<u8>, name: &str, kind: tar::EntryType, data: &[u8], mode: u32) {
        let mut header = tar::Header::new_gnu();
        let bytes = name.as_bytes();
        let field = &mut header.as_old_mut().name;
        let n = bytes.len().min(field.len());
        field[..n].copy_from_slice(&bytes[..n]);
        header.set_entry_type(kind);
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(data);
        let pad = (512 - data.len() % 512) % 512;
        out.extend(std::iter::repeat_n(0u8, pad));
    }

    /// The tar stream `entries` (name, kind, data, mode), as a tar.xz file.
    pub(crate) fn tar_xz(
        path: &Path,
        entries: &[(&str, tar::EntryType, &[u8], u32)],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut tar = Vec::new();
        for (name, kind, data, mode) in entries {
            raw(&mut tar, name, *kind, data, *mode);
        }
        tar.extend(std::iter::repeat_n(0u8, 1024));
        let mut xz = Vec::new();
        lzma_rs::xz_compress(&mut tar.as_slice(), &mut xz)?;
        std::fs::write(path, xz)?;
        Ok(())
    }

    const FILE: tar::EntryType = tar::EntryType::Regular;
    const DIR: tar::EntryType = tar::EntryType::Directory;

    #[test]
    fn a_package_unpacks_its_folder_with_modes() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("p.tar.xz");
        tar_xz(
            &archive,
            &[
                ("top/", DIR, b"", 0o755),
                ("top/bin/run", FILE, b"#!/bin/sh\n", 0o755),
                ("./top/share/note.txt", FILE, b"note", 0o644),
            ],
        )?;
        let into = dir.path().join("out");
        let folder = unpack_tar_xz(&archive, &into, "top", &|| false)?;
        assert_eq!(folder, into.join("top"));
        assert_eq!(std::fs::read(folder.join("share/note.txt"))?, b"note");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(folder.join("bin/run"))?
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
            let mode = std::fs::metadata(folder.join("share/note.txt"))?
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o644);
        }
        assert!(
            !into.with_extension("tar").exists(),
            "the tar stream is removed"
        );
        Ok(())
    }

    #[test]
    fn unsafe_entries_are_refused_and_leave_nothing() -> Result<(), Box<dyn std::error::Error>> {
        let cases: &[(&str, tar::EntryType, &str)] = &[
            ("top/../evil", FILE, "unsafe path"),
            ("/etc/evil", FILE, "unsafe path"),
            ("other/file", FILE, "outside its folder"),
            ("top/link", tar::EntryType::Symlink, "no file or folder"),
            ("top/hard", tar::EntryType::Link, "no file or folder"),
            ("top/dev", tar::EntryType::Char, "no file or folder"),
            ("top/fifo", tar::EntryType::Fifo, "no file or folder"),
        ];
        for (name, kind, why) in cases {
            let dir = tempfile::tempdir()?;
            let archive = dir.path().join("p.tar.xz");
            tar_xz(
                &archive,
                &[("top/ok", FILE, b"ok", 0o644), (name, *kind, b"x", 0o644)],
            )?;
            let into = dir.path().join("out");
            let result = unpack_tar_xz(&archive, &into, "top", &|| false);
            assert!(
                result.as_ref().is_err_and(|e| e.contains(why)),
                "{name}: {result:?}"
            );
            assert!(!into.exists(), "{name}: nothing is left");
            assert!(!dir.path().join("evil").exists());
        }
        Ok(())
    }

    #[test]
    fn a_package_without_its_folder_or_not_an_archive_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("p.tar.xz");
        tar_xz(&archive, &[("top/a", FILE, b"a", 0o644)])?;
        let result = unpack_tar_xz(&archive, &dir.path().join("out"), "elsewhere", &|| false);
        assert!(result.is_err_and(|e| e.contains("outside its folder")));
        std::fs::write(&archive, b"not xz")?;
        let result = unpack_tar_xz(&archive, &dir.path().join("out2"), "top", &|| false);
        assert!(result.is_err_and(|e| e.contains("readable tar.xz")));
        assert!(!dir.path().join("out2").exists());
        Ok(())
    }

    #[test]
    fn too_many_entries_or_a_cancel_stop_the_unpacking() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("p.tar.xz");
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("top/{i}")).collect();
        let entries: Vec<(&str, tar::EntryType, &[u8], u32)> = names
            .iter()
            .map(|n| (n.as_str(), DIR, &b""[..], 0o755))
            .collect();
        tar_xz(&archive, &entries)?;
        let result = unpack_tar_xz(&archive, &dir.path().join("out"), "top", &|| false);
        assert!(result.is_err_and(|e| e.contains("more than")));
        tar_xz(&archive, &[("top/a", FILE, b"a", 0o644)])?;
        let result = unpack_tar_xz(&archive, &dir.path().join("out"), "top", &|| true);
        assert_eq!(result, Err("cancelled".into()));
        assert!(!dir.path().join("out").exists());
        Ok(())
    }

    /// What a zip entry is.
    #[derive(Clone, Copy)]
    pub(crate) enum Zipped {
        File(u32),
        Dir,
        Link,
    }

    /// A zip of `entries` (name, kind, data) at `path`.
    pub(crate) fn zip_file(
        path: &Path,
        entries: &[(&str, Zipped, &[u8])],
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path)?);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, kind, data) in entries {
            match kind {
                Zipped::File(mode) => {
                    zip.start_file(*name, options.unix_permissions(*mode))?;
                    zip.write_all(data)?;
                }
                Zipped::Dir => zip.add_directory(*name, options)?,
                Zipped::Link => zip.add_symlink(*name, "/etc/passwd", options)?,
            }
        }
        zip.finish()?;
        Ok(())
    }

    #[test]
    fn a_zip_package_unpacks_its_folder() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("p.zip");
        zip_file(
            &archive,
            &[
                ("top/sparksmith.exe", Zipped::File(0o755), b"program"),
                ("top/library/note.txt", Zipped::File(0o644), b"note"),
                ("top/empty/", Zipped::Dir, b""),
            ],
        )?;
        let into = dir.path().join("out");
        let folder = unpack_zip(&archive, &into, "top", &|| false)?;
        assert_eq!(folder, into.join("top"));
        assert_eq!(std::fs::read(folder.join("library/note.txt"))?, b"note");
        assert_eq!(std::fs::read(folder.join("sparksmith.exe"))?, b"program");
        assert!(folder.join("empty").is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exec_mode = std::fs::metadata(folder.join("sparksmith.exe"))?
                .permissions()
                .mode();
            assert_eq!(exec_mode & 0o777, 0o755);
            let data_mode = std::fs::metadata(folder.join("library/note.txt"))?
                .permissions()
                .mode();
            assert_eq!(data_mode & 0o777, 0o644);
        }
        Ok(())
    }

    #[test]
    fn a_macos_app_zip_preserves_modes_and_ignores_appledouble_metadata()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("sparksmith-0.1.0-macos-arm64.app.zip");
        zip_file(
            &archive,
            &[
                ("Sparksmith.app/", Zipped::Dir, b""),
                (
                    "Sparksmith.app/Contents/MacOS/sparksmith-desktop",
                    Zipped::File(0o755),
                    b"desktop",
                ),
                (
                    "Sparksmith.app/Contents/MacOS/sparksmith",
                    Zipped::File(0o755),
                    b"cli",
                ),
                (
                    "Sparksmith.app/Contents/Info.plist",
                    Zipped::File(0o644),
                    b"<plist/>",
                ),
                ("__MACOSX/", Zipped::Dir, b""),
                (
                    "__MACOSX/Sparksmith.app/Contents/._Info.plist",
                    Zipped::File(0o644),
                    b"appledouble",
                ),
            ],
        )?;
        let into = dir.path().join("out");
        let bundle = unpack_zip(&archive, &into, "Sparksmith.app", &|| false)?;
        assert_eq!(bundle, into.join("Sparksmith.app"));
        assert!(!into.join("__MACOSX").exists(), "metadata is not extracted");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for bin in [
                "Contents/MacOS/sparksmith-desktop",
                "Contents/MacOS/sparksmith",
            ] {
                let mode = std::fs::metadata(bundle.join(bin))?.permissions().mode();
                assert_eq!(mode & 0o777, 0o755, "{bin}");
            }
            let plist_mode = std::fs::metadata(bundle.join("Contents/Info.plist"))?
                .permissions()
                .mode();
            assert_eq!(plist_mode & 0o777, 0o644);
        }
        Ok(())
    }

    #[test]
    fn unsafe_zip_entries_are_refused_and_leave_nothing() -> Result<(), Box<dyn std::error::Error>>
    {
        let cases: &[(&str, Zipped, &str)] = &[
            ("top/../evil", Zipped::File(0o644), "unsafe path"),
            ("/etc/evil", Zipped::File(0o644), "unsafe path"),
            ("top\\..\\evil", Zipped::File(0o644), "unsafe path"),
            ("C:/evil", Zipped::File(0o644), "unsafe path"),
            ("other/file", Zipped::File(0o644), "outside its folder"),
            ("__MACOSX/../evil", Zipped::File(0o644), "unsafe path"),
            (
                "__MACOSX_other/file",
                Zipped::File(0o644),
                "outside its folder",
            ),
            ("top/link", Zipped::Link, "no file or folder"),
        ];
        for (name, kind, why) in cases {
            let dir = tempfile::tempdir()?;
            let archive = dir.path().join("p.zip");
            zip_file(
                &archive,
                &[("top/ok", Zipped::File(0o644), b"ok"), (name, *kind, b"x")],
            )?;
            let into = dir.path().join("out");
            let result = unpack_zip(&archive, &into, "top", &|| false);
            assert!(
                result.as_ref().is_err_and(|e| e.contains(why)),
                "{name}: {result:?}"
            );
            assert!(!into.exists(), "{name}: nothing is left");
            assert!(!dir.path().join("evil").exists());
        }
        Ok(())
    }

    #[test]
    fn a_zip_without_its_folder_not_a_zip_or_cancelled_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("p.zip");
        zip_file(&archive, &[("top/a", Zipped::File(0o644), b"a")])?;
        let result = unpack_zip(&archive, &dir.path().join("out"), "elsewhere", &|| false);
        assert!(result.is_err_and(|e| e.contains("outside its folder")));
        let result = unpack_zip(&archive, &dir.path().join("out"), "top", &|| true);
        assert_eq!(result, Err("cancelled".into()));
        assert!(!dir.path().join("out").exists());
        std::fs::write(&archive, b"not a zip")?;
        let result = unpack_zip(&archive, &dir.path().join("out2"), "top", &|| false);
        assert!(result.is_err_and(|e| e.contains("readable zip")));
        assert!(!dir.path().join("out2").exists());
        Ok(())
    }

    #[test]
    fn xz_decompression_polls_cancellation_mid_stream_and_cleans_up()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir()?;
        let archive = dir.path().join("big.tar.xz");
        // A highly compressible 2 MiB payload forces multiple decompression writes.
        let payload = vec![b'A'; 2 * 1024 * 1024];
        tar_xz(&archive, &[("top/big.bin", FILE, &payload, 0o644)])?;

        let into = dir.path().join("out");
        let checks = AtomicUsize::new(0);
        // Allow entry into xz_decompress (call 1) and the first write (call 2),
        // then trigger cancellation on the next write inside the xz loop.
        let result = unpack_tar_xz(&archive, &into, "top", &|| {
            checks.fetch_add(1, Ordering::Relaxed) >= 2
        });
        assert_eq!(result, Err("cancelled".into()));
        assert!(
            checks.load(Ordering::Relaxed) >= 3,
            "cancellation must be polled inside xz decompression writes"
        );
        assert!(!into.exists(), "output folder must be cleaned up on cancel");
        assert!(
            !into.with_extension("tar").exists(),
            "intermediate tar file must be removed on cancel"
        );
        Ok(())
    }
}
