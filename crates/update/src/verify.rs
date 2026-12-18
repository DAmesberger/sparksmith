//! What makes a download trustworthy: its SHA-256 matches the release's
//! `SHA256SUMS.txt`, fetched over HTTPS from the same release, and, once the
//! project signs its releases, that list carries a minisign signature by the
//! project's release key whose trusted comment names the release.
//!
//! Adapted from Solidcraft's updater (`update/install.rs`, revision
//! `f504c82216`, MIT option; ATTRIBUTION.md).

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// The minisign public key releases are signed with (the base64 line of
/// `sparksmith-update.pub`, starting `RW`), or None while the project has no
/// update signing key: then the SHA-256 check over HTTPS is what guards an
/// update. `docs/releasing.md`, "Update signing", says how the owner sets it.
pub const PUBLIC_KEY: Option<&str> = None;

/// The checksum list every release carries, and its signature.
pub const SUMS: &str = "SHA256SUMS.txt";
pub const SUMS_SIG: &str = "SHA256SUMS.txt.minisig";
/// The list and its signature are small; nothing larger is read.
pub const MAX_SUMS: usize = 256 * 1024;

/// The lowercase hex SHA-256 `SHA256SUMS.txt` gives for `name`
/// (`<hex>  <name>` or `<hex> *<name>`). A list that names the file twice is
/// refused: which line counts would be a guess.
pub fn expected_sha256(sums: &str, name: &str) -> Result<String, String> {
    let found: Vec<String> = sums
        .lines()
        .filter_map(|line| {
            let (hash, file) = line.trim().split_once(char::is_whitespace)?;
            let file = file.trim_start().trim_start_matches('*');
            (file == name && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| hash.to_ascii_lowercase())
        })
        .collect();
    match found.as_slice() {
        [hash] => Ok(hash.clone()),
        [] => Err(format!("{SUMS} doesn't list {name}")),
        _ => Err(format!("{SUMS} lists {name} more than once")),
    }
}

/// The SHA-256 of a file, in lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(buffer.get(..n).unwrap_or_default());
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// `sums` is signed by `key` (minisign, prehashed) with a trusted comment
/// naming `tag` as a word of its own, so an older release's signed list
/// can't stand in for this one's.
pub fn verify_signature(sums: &[u8], signature: &str, key: &str, tag: &str) -> Result<(), String> {
    let key = minisign_verify::PublicKey::from_base64(key.trim())
        .map_err(|e| format!("the update signing key: {e}"))?;
    let signature =
        minisign_verify::Signature::decode(signature).map_err(|e| format!("{SUMS_SIG}: {e}"))?;
    key.verify(sums, &signature, false)
        .map_err(|e| format!("{SUMS} isn't signed by Sparksmith's release key: {e}"))?;
    let comment = signature.trusted_comment();
    if !comment.split_whitespace().any(|w| w == tag) {
        return Err(format!("{SUMS_SIG} is for `{comment}`, not {tag}"));
    }
    Ok(())
}

/// Fail-closed signature enforcement helper used before any package download
/// or execution.
///
/// Whenever `key` is `Some(_)`, a non-empty valid minisign key and a matching
/// UTF-8 `SHA256SUMS.txt.minisig` signature naming `tag` are strictly required.
/// When `key` is `None` (before the offline release key is provisioned in
/// [`PUBLIC_KEY`]), this returns `Ok(())` so HTTPS + SHA-256 verification
/// remains active.
pub fn enforce_signature(
    sums: &[u8],
    signature: Option<&[u8]>,
    key: Option<&str>,
    tag: &str,
) -> Result<(), String> {
    let Some(key) = key else {
        return Ok(());
    };
    if key.trim().is_empty() {
        return Err("the update signing key is empty".into());
    }
    let sig_bytes =
        signature.ok_or_else(|| format!("{tag} isn't signed (it has no {SUMS_SIG})"))?;
    let sig_str =
        std::str::from_utf8(sig_bytes).map_err(|_| format!("{SUMS_SIG} is not valid UTF-8"))?;
    verify_signature(sums, sig_str, key, tag)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // A throwaway key pair made for these fixtures with minisign 0.12; its
    // secret key was deleted. Not the project's release key.
    pub(crate) const KEY: &str = "RWS5yxL//Ke+WyK95EMUP9LX41sOlPvYN1ZKqUhoTAHUY/c2mAV3FUv3";
    pub(crate) const OTHER_KEY: &str = "RWQC3jGvU7L1ERaWyq11xtCDkxMNYRhMGBmGFj2opAGKkNLGwKUrm0kQ";
    pub(crate) const LIST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  sparksmith-0.1.0-alpha.3-linux-x86_64.tar.xz\n";
    pub(crate) const SIGNED: &str = "untrusted comment: signature from minisign secret key
RUS5yxL//Ke+W9bSOqak5Cg2KsVFBpwR+si1jkE2JXj/5WDpw3GRcYro8MQL8b/UXXd9m9WSWVI9z/w72QBwsKt2qgFCfTqUMAc=
trusted comment: Sparksmith v0.1.0-alpha.3
cLkaEt8d2qYJw/46qfgvufnFb1rHo5rt/65i8C5nUYOVegPIR5dKuvLONfVdPLDpg23uPB9KY0PTP0J8Ix5JAg==\n";
    pub(crate) const SIGNED_FOR_ALPHA_2: &str =
        "untrusted comment: signature from minisign secret key
RUS5yxL//Ke+W9bSOqak5Cg2KsVFBpwR+si1jkE2JXj/5WDpw3GRcYro8MQL8b/UXXd9m9WSWVI9z/w72QBwsKt2qgFCfTqUMAc=
trusted comment: Sparksmith v0.1.0-alpha.2
uTkRX2RuiaakR6TCH8H5v2Z54NbyVT8+KE74fOrrTi73j3nKbIUcU/iBS0A9ege7QLDTgVMRIbBzc2Ys7vjWBw==\n";

    #[test]
    fn a_list_signed_for_this_release_verifies() {
        assert_eq!(
            verify_signature(LIST.as_bytes(), SIGNED, KEY, "v0.1.0-alpha.3"),
            Ok(())
        );
    }

    #[test]
    fn a_changed_list_another_key_another_release_or_garbage_is_refused() {
        let changed = LIST.replace('a', "b");
        assert!(
            verify_signature(changed.as_bytes(), SIGNED, KEY, "v0.1.0-alpha.3")
                .is_err_and(|e| e.contains("isn't signed"))
        );
        assert!(verify_signature(LIST.as_bytes(), SIGNED, OTHER_KEY, "v0.1.0-alpha.3").is_err());
        // A valid signature of an older release's list can't stand in.
        assert!(
            verify_signature(LIST.as_bytes(), SIGNED_FOR_ALPHA_2, KEY, "v0.1.0-alpha.3")
                .is_err_and(|e| e.contains("not v0.1.0-alpha.3"))
        );
        // The tag must be a whole word of the comment, not a part of one.
        assert!(verify_signature(LIST.as_bytes(), SIGNED, KEY, "v0.1.0-alpha").is_err());
        assert!(
            verify_signature(LIST.as_bytes(), "not a signature", KEY, "v0.1.0-alpha.3").is_err()
        );
        assert!(verify_signature(LIST.as_bytes(), SIGNED, "not a key", "v0.1.0-alpha.3").is_err());
    }

    #[test]
    fn the_list_gives_each_file_its_hash() {
        let sums = "            0123456789abcdef0123456789abcdef0123456789abcdef0123456789ABCDEF  a.tar.xz\n            1111111111111111111111111111111111111111111111111111111111111111 *b.zip\n            short  c.tar.xz\n";
        assert_eq!(
            expected_sha256(sums, "a.tar.xz").ok().as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert!(expected_sha256(sums, "b.zip").is_ok());
        assert!(expected_sha256(sums, "c.tar.xz").is_err_and(|e| e.contains("doesn't list")));
        assert!(expected_sha256(sums, "a.tar").is_err());
        let twice = format!("{sums}{}  a.tar.xz\n", "2".repeat(64));
        assert!(expected_sha256(&twice, "a.tar.xz").is_err_and(|e| e.contains("more than once")));
    }

    #[test]
    fn a_file_s_hash_is_its_sha256() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("abc");
        std::fs::write(&file, b"abc")?;
        assert_eq!(
            sha256_file(&file)?,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        Ok(())
    }

    #[test]
    fn enforce_signature_fails_closed_when_key_is_configured() {
        // Unprovisioned key (None) allows HTTPS+SHA256 path.
        assert_eq!(
            enforce_signature(LIST.as_bytes(), None, None, "v0.1.0-alpha.3"),
            Ok(())
        );
        // Configured key with valid signature passes.
        assert_eq!(
            enforce_signature(
                LIST.as_bytes(),
                Some(SIGNED.as_bytes()),
                Some(KEY),
                "v0.1.0-alpha.3"
            ),
            Ok(())
        );
        // Configured key with missing signature fails closed.
        assert!(
            enforce_signature(LIST.as_bytes(), None, Some(KEY), "v0.1.0-alpha.3")
                .is_err_and(|e| e.contains("isn't signed"))
        );
        // Configured blank key fails closed.
        assert!(
            enforce_signature(
                LIST.as_bytes(),
                Some(SIGNED.as_bytes()),
                Some("   "),
                "v0.1.0-alpha.3"
            )
            .is_err_and(|e| e.contains("empty"))
        );
        // Configured key with non-UTF-8 signature bytes fails closed.
        assert!(
            enforce_signature(
                LIST.as_bytes(),
                Some(&[0xFF, 0xFE, 0xFD]),
                Some(KEY),
                "v0.1.0-alpha.3"
            )
            .is_err_and(|e| e.contains("UTF-8"))
        );
        // Configured key with wrong tag or wrong key fails closed.
        assert!(
            enforce_signature(
                LIST.as_bytes(),
                Some(SIGNED_FOR_ALPHA_2.as_bytes()),
                Some(KEY),
                "v0.1.0-alpha.3"
            )
            .is_err_and(|e| e.contains("not v0.1.0-alpha.3"))
        );
        assert!(
            enforce_signature(
                LIST.as_bytes(),
                Some(SIGNED.as_bytes()),
                Some(OTHER_KEY),
                "v0.1.0-alpha.3"
            )
            .is_err_and(|e| e.contains("isn't signed by"))
        );
    }
}
