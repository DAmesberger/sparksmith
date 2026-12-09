//! Byte-reproducible ODB++ v8.1 `.tgz` archive I/O (`{stem}-odb.tgz`).
//!
//! Uses a deterministic POSIX ustar `.tar` + RFC 1952 gzip stream (`mtime = 0`,
//! `uid = 0`, `gid = 0`, sorted paths, fixed gzip header) so two consecutive
//! exports of the same design produce byte-identical archives with matching
//! SHA-256 digests, and an entire ODB++ tree counts as a single file inside
//! Folder or ZIP staging (respecting `fabrication::MAX_FILES = 128`).
use crate::{Error, Result};
use sha2::{Digest, Sha256};
use sparksmith_core::fabrication::odb::OdbTree;
use std::io::Write;
use std::path::Path;

/// Encode an [`OdbTree`] into deterministic `.tgz` archive bytes.
pub fn encode_tgz(tree: &OdbTree) -> Result<Vec<u8>> {
    Ok(tree.to_tgz()?)
}

/// Atomically write an [`OdbTree`] as a new `.tgz` file (refusing to overwrite
/// an existing file).
pub fn write_tgz_file(output: &Path, tree: &OdbTree) -> Result<Vec<u8>> {
    let bytes = encode_tgz(tree)?;
    let created = crate::persistence::atomic_create_with(output, |target| {
        target.write_all(&bytes)?;
        Ok(())
    });
    match created {
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::Invalid(format!(
                "fabrication.output: {} exists; choose a new file",
                output.display()
            )));
        }
        other => other?,
    }
    Ok(bytes)
}

/// Lower-case hex SHA-256 digest of archive bytes (for reproducibility checks).
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}
