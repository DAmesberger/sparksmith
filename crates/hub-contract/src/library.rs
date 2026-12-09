//! The library id of the parts a registry publishes.
//!
//! Every part published to one registry, public, link or private, is in
//! one library: [`registry_library`] of the registry's host. A submission's
//! bundle carries it (a server refuses another), and the shard of the
//! registry's published parts and every account's private shard
//! (`GET /v1/account/shard`) list their versions under it. So a part keeps
//! its library, and every copy placed from it its origin, when its
//! visibility changes, and a client checks a bundle against the shard that
//! lists it whichever of the two that is. Folder libraries a registry also
//! serves keep their own ids.
use crate::hash::bytes_hash;
use crate::ids::LibraryId;

/// What the id is derived from: the authority of the registry's base URL,
/// lower-case, without user information, the scheme's default port, a
/// path or a trailing slash (`https://Parts.Example:443/` gives
/// `parts.example`). `None` without `http://` or `https://` and a host.
pub fn registry_host(base_url: &str) -> Option<String> {
    let lower = base_url.trim().to_ascii_lowercase();
    let (rest, default_port) = if let Some(rest) = lower.strip_prefix("https://") {
        (rest, ":443")
    } else {
        (lower.strip_prefix("http://")?, ":80")
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return None;
    }
    let host = authority.strip_suffix(default_port).unwrap_or(authority);
    (!host.is_empty() && !host.starts_with(':')).then(|| host.to_owned())
}

/// The library of every part published to the registry at `base_url`:
/// the first 16 bytes of the SHA-256 of `sparksmith registry library`, a
/// line feed and [`registry_host`].
pub fn registry_library(base_url: &str) -> Option<LibraryId> {
    let host = registry_host(base_url)?;
    let digest = bytes_hash(format!("sparksmith registry library\n{host}").as_bytes());
    let mut first = [0u8; 16];
    first.copy_from_slice(&digest.0[..16]);
    Some(LibraryId::from_bytes(first))
}
