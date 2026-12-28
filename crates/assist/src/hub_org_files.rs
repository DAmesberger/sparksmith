//! Version-controlled Team Shared Folder HTTP client & local SHA-256-verified
//! cache (`sparksmith-hub-contract` 1.17).
//!
//! Offline-first & fail-closed invariants:
//! - [`OrgFilesClient::from_keychain_optional`] silently returns `None` when
//!   signed out or unconfigured.
//! - Every relative path is strictly validated with [`OrgFilePath`] before
//!   joining onto disk so zero path traversal outside
//!   `<cache_dir>/team-files/<org-slug>/` is possible.
//! - Every materialized blob is verified against its expected SHA-256 digest
//!   both before serving a local cache hit and after downloading from Hub.
use crate::hub_review::{HubError, HubTransport};
use crate::model::keys::Secret;
use sparksmith_hub_contract::hash::bytes_hash;
use sparksmith_hub_contract::limits::MAX_ORG_FILE_BYTES;
use sparksmith_hub_contract::route::Route;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub use sparksmith_hub_contract::ids::ContentHash;
pub use sparksmith_hub_contract::org::OrgSlug;
pub use sparksmith_hub_contract::org_files::{
    OrgFileDeleteQuery, OrgFileDownloadQuery, OrgFileEntry, OrgFileHistoryResponse, OrgFilePath,
    OrgFileRevertRequest, OrgFileRevision, OrgFileUploadQuery, OrgFilesListResponse,
    check_commit_message,
};

/// Optional environment override for the Team Shared Folder cache root.
pub const TEAM_FILES_CACHE_DIR_ENV: &str = "SPARKSMITH_TEAM_FILES_CACHE_DIR";

/// Synchronous authenticated HTTP client for `/v1/orgs/{slug}/files*`
/// (`sparksmith-hub-contract` 1.17).
#[derive(Clone)]
pub struct OrgFilesClient {
    transport: HubTransport,
}

impl OrgFilesClient {
    /// Construct a client using the OS keychain bearer token for `registry_url`.
    pub fn from_keychain(registry_url: &str) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::from_keychain(registry_url)?,
        })
    }

    /// Offline-first constructor: returns `None` silently when signed out or
    /// unconfigured.
    pub fn from_keychain_optional(registry_url: &str) -> Option<Self> {
        HubTransport::from_keychain_optional(registry_url).map(|transport| Self { transport })
    }

    /// Construct a client with an explicit bearer token (for CLI / tests).
    pub fn new(registry_url: &str, token: Secret) -> Result<Self, HubError> {
        Ok(Self {
            transport: HubTransport::new(registry_url, token)?,
        })
    }

    pub fn base_url(&self) -> &str {
        self.transport.base_url()
    }

    /// `GET /v1/orgs/{slug}/files` (supports `If-None-Match: "<manifest_sha256>"` -> `304`).
    ///
    /// Returns `Ok(None)` when the server answers `304 Not Modified`.
    pub fn list_files(
        &self,
        org_slug: &OrgSlug,
        if_none_match: Option<&str>,
    ) -> Result<Option<OrgFilesListResponse>, HubError> {
        let route = Route::OrgFiles(org_slug.clone());
        let quoted = if_none_match.map(format_etag);
        self.transport.json_conditional(&route, quoted.as_deref())
    }

    /// `GET /v1/orgs/{slug}/files/content?path=<rel>&rev=<opt>` (raw bytes).
    pub fn download_file(
        &self,
        org_slug: &OrgSlug,
        path: &OrgFilePath,
        rev: Option<u32>,
    ) -> Result<Vec<u8>, HubError> {
        if rev == Some(0) {
            return Err(HubError::Config(
                "revision number must be a positive integer".into(),
            ));
        }
        let route = Route::OrgFileDownload(
            org_slug.clone(),
            OrgFileDownloadQuery {
                path: path.clone(),
                rev,
            },
        );
        self.transport.request(&route, None, &[])
    }

    /// Download raw bytes and fail closed if the SHA-256 digest does not match
    /// `expected_sha256`.
    pub fn download_file_verified(
        &self,
        org_slug: &OrgSlug,
        path: &OrgFilePath,
        rev: Option<u32>,
        expected_sha256: ContentHash,
    ) -> Result<Vec<u8>, HubError> {
        let bytes = self.download_file(org_slug, path, rev)?;
        let actual = bytes_hash(&bytes);
        if actual != expected_sha256 {
            return Err(HubError::Http(format!(
                "SHA-256 mismatch for {}: expected {expected_sha256}, got {actual}",
                path.as_str()
            )));
        }
        Ok(bytes)
    }

    /// `PUT /v1/orgs/{slug}/files/content?path=<rel>&expected_rev=<opt>&message=<opt>&mime_type=<opt>`
    ///
    /// Uploads raw binary bytes (max 50 MiB). Compare-and-swap conflicts
    /// surface as `HubError::Api { status: 409, code: Some("org_files.conflict"), .. }`.
    pub fn upload_file(
        &self,
        org_slug: &OrgSlug,
        path: &OrgFilePath,
        bytes: &[u8],
        mime_type: Option<&str>,
        expected_rev: Option<u32>,
        message: Option<&str>,
    ) -> Result<OrgFileEntry, HubError> {
        if bytes.len() as u64 > MAX_ORG_FILE_BYTES {
            return Err(HubError::Config(format!(
                "file exceeds maximum allowed size of {} MiB",
                MAX_ORG_FILE_BYTES / (1024 * 1024)
            )));
        }
        let clean_msg = message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(msg) = &clean_msg {
            check_commit_message(msg).map_err(|e| HubError::Config(e.to_string()))?;
        }
        let clean_mime = mime_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let content_type = clean_mime.as_deref().unwrap_or("application/octet-stream");
        let route = Route::OrgFileUpload(
            org_slug.clone(),
            OrgFileUploadQuery {
                path: path.clone(),
                expected_rev,
                message: clean_msg,
                mime_type: clean_mime.clone(),
            },
        );
        let raw = self
            .transport
            .request(&route, Some((bytes, content_type)), &[])?;
        sparksmith_hub_contract::decode_reply(&route, &raw)
            .map_err(|e| HubError::Http(format!("invalid reply for {}: {e}", route.path())))
    }

    /// `GET /v1/orgs/{slug}/files/history?path=<rel>`
    pub fn history(
        &self,
        org_slug: &OrgSlug,
        path: &OrgFilePath,
    ) -> Result<OrgFileHistoryResponse, HubError> {
        let route = Route::OrgFileHistory(org_slug.clone(), path.clone());
        self.transport.json(&route, None)
    }

    /// `POST /v1/orgs/{slug}/files/revert`
    pub fn revert(
        &self,
        org_slug: &OrgSlug,
        req: &OrgFileRevertRequest,
    ) -> Result<OrgFileEntry, HubError> {
        req.check()
            .map_err(|e| HubError::Config(format!("invalid revert request: {e}")))?;
        let route = Route::OrgFileRevert(org_slug.clone());
        let body = serde_json::to_vec(req)
            .map_err(|e| HubError::Config(format!("cannot encode revert request: {e}")))?;
        self.transport.json(&route, Some(&body))
    }

    /// `DELETE /v1/orgs/{slug}/files/content?path=<rel>&expected_rev=<opt>&message=<opt>`
    pub fn delete_file(
        &self,
        org_slug: &OrgSlug,
        path: &OrgFilePath,
        expected_rev: Option<u32>,
        message: Option<&str>,
    ) -> Result<OrgFileRevision, HubError> {
        let clean_msg = message
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(msg) = &clean_msg {
            check_commit_message(msg).map_err(|e| HubError::Config(e.to_string()))?;
        }
        let route = Route::OrgFileDelete(
            org_slug.clone(),
            OrgFileDeleteQuery {
                path: path.clone(),
                expected_rev,
                message: clean_msg,
            },
        );
        self.transport.json(&route, None)
    }
}

/// Format an `If-None-Match` ETag header value as a quoted strong ETag.
fn format_etag(etag: &str) -> String {
    let trimmed = etag.trim();
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        trimmed.to_owned()
    } else {
        format!("\"{trimmed}\"")
    }
}

/// Kind of entry surfaced by [`TeamFilesCache::list_cached_entries`] for
/// `@team/...` autocompletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedTeamEntryKind {
    File,
    Folder,
}

/// One file or virtual folder entry from a locally cached org manifest, ready
/// for `@team/<path>` and `@<org-slug>/<path>` autocompletion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedTeamEntry {
    /// Normalized POSIX relative path inside the org folder.
    pub rel_path: String,
    /// Mention string under `@team/...` (trailing `/` for folders).
    pub team_mention: String,
    /// Mention string under `@<org-slug>/...` (trailing `/` for folders).
    pub org_mention: String,
    pub kind: CachedTeamEntryKind,
    /// Present for [`CachedTeamEntryKind::File`], `None` for virtual folders.
    pub entry: Option<OrgFileEntry>,
    /// Verified local disk path if the file blob is currently materialized.
    pub local_path: Option<PathBuf>,
}

/// Resolve the default per-user cache directory root (`<cache_dir>/team-files`)
/// matching [`sparksmith_io::supply_cache::default_cache_dir`].
pub fn default_team_files_cache_root() -> Option<PathBuf> {
    if let Some(override_dir) = std::env::var_os(TEAM_FILES_CACHE_DIR_ENV)
        && !override_dir.is_empty()
    {
        return Some(PathBuf::from(override_dir));
    }
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(target_os = "macos") {
        var("HOME")
            .filter(|p| p.is_absolute())?
            .join("Library/Caches/Sparksmith")
    } else if cfg!(target_os = "windows") {
        var("LOCALAPPDATA")?.join("Sparksmith/cache")
    } else {
        var("XDG_CACHE_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| {
                var("HOME")
                    .filter(|p| p.is_absolute())
                    .map(|h| h.join(".cache"))
            })?
            .join("sparksmith")
    };
    Some(base.join("team-files"))
}

/// Local SHA-256-verified cache of synced organization manifests and
/// on-demand materialized files under `<cache_dir>/team-files/<org-slug>/...`.
#[derive(Clone, Debug)]
pub struct TeamFilesCache {
    root: PathBuf,
}

impl TeamFilesCache {
    /// Create a cache rooted directly at `<team_files_root>` (where each org
    /// lives under `<team_files_root>/<org-slug>/`).
    pub fn new(team_files_root: PathBuf) -> Self {
        Self {
            root: team_files_root,
        }
    }

    /// Create a cache under `<cache_dir>/team-files`.
    pub fn from_cache_dir(cache_dir: &Path) -> Self {
        Self::new(cache_dir.join("team-files"))
    }

    /// Resolve the default platform cache directory (`<cache_dir>/team-files`).
    pub fn default_cache() -> Option<Self> {
        default_team_files_cache_root().map(Self::new)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Directory for one organization (`<root>/<org-slug>`).
    pub fn org_dir(&self, org_slug: &OrgSlug) -> PathBuf {
        self.root.join(org_slug.as_str())
    }

    /// Path to the cached manifest JSON for one organization.
    pub fn manifest_path(&self, org_slug: &OrgSlug) -> PathBuf {
        self.org_dir(org_slug).join(".manifest.json")
    }

    /// Compute the local blob path for a strictly validated [`OrgFilePath`],
    /// rejecting any non-normal path component so traversal outside
    /// `<root>/<org-slug>/files/` is impossible.
    pub fn safe_blob_path(
        &self,
        org_slug: &OrgSlug,
        path: &OrgFilePath,
    ) -> Result<PathBuf, HubError> {
        let base = self.org_dir(org_slug).join("files");
        let mut out = base.clone();
        for segment in path.segments() {
            let mut comps = Path::new(segment).components();
            match (comps.next(), comps.next()) {
                (Some(Component::Normal(os)), None) => out.push(os),
                _ => {
                    return Err(HubError::Config(format!(
                        "unsafe org file path segment in {}",
                        path.as_str()
                    )));
                }
            }
        }
        if !out.starts_with(&base) {
            return Err(HubError::Config(format!(
                "org file path escaped cache root: {}",
                path.as_str()
            )));
        }
        Ok(out)
    }

    /// Read the locally cached manifest for `org_slug`, if present and valid.
    pub fn load_manifest(&self, org_slug: &OrgSlug) -> Option<OrgFilesListResponse> {
        let raw = fs::read(self.manifest_path(org_slug)).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    /// Atomically persist a validated manifest to disk.
    pub fn save_manifest(
        &self,
        org_slug: &OrgSlug,
        manifest: &OrgFilesListResponse,
    ) -> Result<(), HubError> {
        for entry in &manifest.files {
            OrgFilePath::parse(&entry.path).map_err(|e| {
                HubError::Http(format!(
                    "server manifest contains invalid org file path {:?}: {e}",
                    entry.path
                ))
            })?;
        }
        let dest = self.manifest_path(org_slug);
        let bytes = serde_json::to_vec_pretty(manifest)
            .map_err(|e| HubError::Config(format!("cannot serialize manifest: {e}")))?;
        atomic_write(&dest, &bytes)
    }

    /// Sync the organization's file manifest using ETag (`If-None-Match`) so
    /// unchanged manifests return `304 Not Modified` and reuse the local cache.
    pub fn sync_manifest(
        &self,
        client: &OrgFilesClient,
        org_slug: &OrgSlug,
    ) -> Result<OrgFilesListResponse, HubError> {
        let cached = self.load_manifest(org_slug);
        let etag = cached.as_ref().map(|m| m.manifest_sha256.to_string());
        match client.list_files(org_slug, etag.as_deref())? {
            None => {
                if let Some(m) = cached {
                    Ok(m)
                } else {
                    // Defensive fallback: server returned 304 without a local manifest.
                    client.list_files(org_slug, None)?.ok_or_else(|| {
                        HubError::Http(
                            "Hub returned 304 Not Modified for unconditional manifest fetch".into(),
                        )
                    })
                }
            }
            Some(fresh) => {
                self.save_manifest(org_slug, &fresh)?;
                Ok(fresh)
            }
        }
    }

    /// Materialize `entry` to the local cache and return its verified disk path.
    ///
    /// - Validates `entry.path` strictly via [`OrgFilePath::parse`].
    /// - If the local file exists and its SHA-256 equals `entry.sha256`,
    ///   returns the cached path immediately without hitting the network.
    /// - Otherwise downloads `entry.latest_rev`, verifies SHA-256 against
    ///   `entry.sha256`, writes atomically, and returns the verified path.
    pub fn materialize_file(
        &self,
        client: &OrgFilesClient,
        org_slug: &OrgSlug,
        entry: &OrgFileEntry,
    ) -> Result<PathBuf, HubError> {
        let validated = OrgFilePath::parse(&entry.path).map_err(|e| {
            HubError::Config(format!("invalid org file path {:?}: {e}", entry.path))
        })?;
        let dest = self.safe_blob_path(org_slug, &validated)?;
        if let Ok(existing) = fs::read(&dest)
            && bytes_hash(&existing) == entry.sha256
        {
            return Ok(dest);
        }
        let bytes = client.download_file_verified(
            org_slug,
            &validated,
            Some(entry.latest_rev),
            entry.sha256,
        )?;
        atomic_write(&dest, &bytes)?;
        Ok(dest)
    }

    /// Return both virtual folder entries and file entries from the cached
    /// manifest for `@team/...` and `@<org-slug>/...` autocompletion.
    pub fn list_cached_entries(&self, org_slug: &OrgSlug) -> Vec<CachedTeamEntry> {
        let Some(manifest) = self.load_manifest(org_slug) else {
            return Vec::new();
        };
        let slug = org_slug.as_str();
        let mut folders = BTreeSet::new();
        let mut files = Vec::new();

        for entry in manifest.files {
            let Ok(validated) = OrgFilePath::parse(&entry.path) else {
                continue;
            };
            // Collect all ancestor virtual folders (e.g. "datasheets", "datasheets/mcu").
            let mut prefix = String::new();
            let segments: Vec<&str> = validated.segments().collect();
            for seg in segments.iter().take(segments.len().saturating_sub(1)) {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(seg);
                folders.insert(prefix.clone());
            }

            let local_path = self.safe_blob_path(org_slug, &validated).ok().filter(|p| {
                fs::read(p)
                    .map(|bytes| bytes_hash(&bytes) == entry.sha256)
                    .unwrap_or(false)
            });

            let rel = validated.as_str().to_owned();
            files.push(CachedTeamEntry {
                team_mention: format!("@team/{rel}"),
                org_mention: format!("@{slug}/{rel}"),
                rel_path: rel,
                kind: CachedTeamEntryKind::File,
                entry: Some(entry),
                local_path,
            });
        }

        files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

        let mut out: Vec<CachedTeamEntry> = folders
            .into_iter()
            .map(|folder| CachedTeamEntry {
                team_mention: format!("@team/{folder}/"),
                org_mention: format!("@{slug}/{folder}/"),
                rel_path: folder,
                kind: CachedTeamEntryKind::Folder,
                entry: None,
                local_path: None,
            })
            .collect();
        out.extend(files);
        out
    }
}

/// Write `bytes` to `dest` atomically (create parent dirs, write unique temp
/// sibling, rename into place).
fn atomic_write(dest: &Path, bytes: &[u8]) -> Result<(), HubError> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| HubError::Http(format!("cannot create cache dir: {e}")))?;
    }
    let file_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "blob".into());
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dest.with_file_name(format!(".{file_name}.{}.{nonce}.tmp", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| HubError::Http(format!("cannot write cache file: {e}")))?;
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(HubError::Http(format!(
            "cannot commit cache file {}: {err}",
            dest.display()
        )));
    }
    Ok(())
}

/// Best-effort MIME type guess for Desktop uploads by file extension.
pub fn guess_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("md" | "markdown") => "text/markdown",
        Some("txt" | "log") => "text/plain",
        Some("csv") => "text/csv",
        Some("json") => "application/json",
        Some("toml") => "application/toml",
        Some("yaml" | "yml") => "application/yaml",
        Some("xml") => "application/xml",
        Some("step" | "stp") => "model/step",
        Some("glb") => "model/gltf-binary",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::test_server::{WAIT, accept_within};
    use sparksmith_hub_contract::status::codes;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct CapturedRequest {
        request_line: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> std::io::Result<CapturedRequest> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break buf.len();
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or_default().to_owned();
        let mut headers = Vec::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k_low = k.trim().to_ascii_lowercase();
                let v_trim = v.trim().to_owned();
                if k_low == "content-length" {
                    content_len = v_trim.parse().unwrap_or(0);
                }
                headers.push((k_low, v_trim));
            }
        }
        let mut body = buf[header_end..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        Ok(CapturedRequest {
            request_line,
            headers,
            body,
        })
    }

    fn write_http_response(
        stream: &mut std::net::TcpStream,
        status: &str,
        content_type: &str,
        extra_headers: &[(&str, &str)],
        body: &[u8],
    ) -> std::io::Result<()> {
        let mut head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in extra_headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes())?;
        stream.write_all(body)?;
        stream.flush()
    }

    #[test]
    fn org_files_client_mock_http_roundtrips() -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        let org = OrgSlug::parse("acme-hw").ok_or("org slug")?;
        let rel = OrgFilePath::parse("datasheets/stm32.pdf")?;
        let pdf_bytes = b"%PDF-1.7 test datasheet content".to_vec();
        let pdf_hash = bytes_hash(&pdf_bytes);
        let manifest_hash = bytes_hash(b"manifest-v1");

        let entry_v1 = OrgFileEntry {
            path: rel.as_str().to_owned(),
            latest_rev: 1,
            sha256: pdf_hash,
            size_bytes: pdf_bytes.len() as u64,
            mime_type: "application/pdf".into(),
            updated_by: "alice@acme.example".into(),
            updated_at: "2026-12-18T14:00:00Z".into(),
            message: Some("Initial upload".into()),
        };
        let list_reply = OrgFilesListResponse {
            org_slug: "acme-hw".into(),
            manifest_sha256: manifest_hash,
            total_bytes: pdf_bytes.len() as u64,
            quota_bytes: 1_073_741_824,
            files: vec![entry_v1.clone()],
        };
        let history_reply = OrgFileHistoryResponse {
            org_slug: "acme-hw".into(),
            path: rel.as_str().to_owned(),
            revisions: vec![OrgFileRevision {
                rev: 1,
                sha256: pdf_hash,
                size_bytes: pdf_bytes.len() as u64,
                mime_type: "application/pdf".into(),
                created_by: "alice@acme.example".into(),
                created_at: "2026-12-18T14:00:00Z".into(),
                message: Some("Initial upload".into()),
                deleted: false,
            }],
        };
        let deleted_rev = OrgFileRevision {
            rev: 2,
            sha256: bytes_hash(&[]),
            size_bytes: 0,
            mime_type: "application/octet-stream".into(),
            created_by: "alice@acme.example".into(),
            created_at: "2026-12-18T14:10:00Z".into(),
            message: Some("Obsolete".into()),
            deleted: true,
        };

        let server_list = list_reply.clone();
        let server_entry = entry_v1.clone();
        let server_history = history_reply.clone();
        let server_deleted = deleted_rev.clone();
        let server_pdf = pdf_bytes.clone();

        // 8 sequential HTTP exchanges covering list 200, list 304, upload 200,
        // upload CAS 409, download 200, history 200, revert 200, delete 200.
        let handle = std::thread::spawn(move || -> Result<(), String> {
            for step in 0..8 {
                let Some(mut stream) = accept_within(&listener, WAIT) else {
                    return Err(format!("timed out waiting for step {step}"));
                };
                let req = read_http_request(&mut stream).map_err(|e| e.to_string())?;
                match step {
                    0 => {
                        if req.request_line != "GET /v1/orgs/acme-hw/files HTTP/1.1" {
                            return Err(format!("unexpected step 0 line: {}", req.request_line));
                        }
                        let body = serde_json::to_vec(&server_list).map_err(|e| e.to_string())?;
                        let etag = format!("\"{manifest_hash}\"");
                        write_http_response(
                            &mut stream,
                            "200 OK",
                            "application/json",
                            &[("ETag", &etag)],
                            &body,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    1 => {
                        let inm = req
                            .headers
                            .iter()
                            .find(|(k, _)| k == "if-none-match")
                            .map(|(_, v)| v.as_str());
                        let expected_etag = format!("\"{manifest_hash}\"");
                        if inm != Some(expected_etag.as_str()) {
                            return Err(format!("missing or bad If-None-Match: {inm:?}"));
                        }
                        write_http_response(
                            &mut stream,
                            "304 Not Modified",
                            "application/json",
                            &[],
                            &[],
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    2 => {
                        if !req.request_line.starts_with(
                            "PUT /v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf&expected_rev=0&message=Initial%20upload&mime_type=application%2Fpdf ",
                        ) {
                            return Err(format!("unexpected upload line: {}", req.request_line));
                        }
                        if req.body != server_pdf {
                            return Err("upload body mismatch".into());
                        }
                        let body = serde_json::to_vec(&server_entry).map_err(|e| e.to_string())?;
                        write_http_response(&mut stream, "200 OK", "application/json", &[], &body)
                            .map_err(|e| e.to_string())?;
                    }
                    3 => {
                        let err_body =
                            serde_json::to_vec(&sparksmith_hub_contract::status::ErrorBody::new(
                                codes::ORG_FILES_CONFLICT,
                                "expected rev 0 does not match latest rev 1",
                            ))
                            .map_err(|e| e.to_string())?;
                        write_http_response(
                            &mut stream,
                            "409 Conflict",
                            "application/json",
                            &[],
                            &err_body,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    4 => {
                        if req.request_line
                            != "GET /v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf&rev=1 HTTP/1.1"
                        {
                            return Err(format!("unexpected download line: {}", req.request_line));
                        }
                        let etag = format!("\"{pdf_hash}\"");
                        write_http_response(
                            &mut stream,
                            "200 OK",
                            "application/octet-stream",
                            &[("ETag", &etag)],
                            &server_pdf,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    5 => {
                        if req.request_line
                            != "GET /v1/orgs/acme-hw/files/history?path=datasheets%2Fstm32.pdf HTTP/1.1"
                        {
                            return Err(format!("unexpected history line: {}", req.request_line));
                        }
                        let body =
                            serde_json::to_vec(&server_history).map_err(|e| e.to_string())?;
                        write_http_response(&mut stream, "200 OK", "application/json", &[], &body)
                            .map_err(|e| e.to_string())?;
                    }
                    6 => {
                        if req.request_line != "POST /v1/orgs/acme-hw/files/revert HTTP/1.1" {
                            return Err(format!("unexpected revert line: {}", req.request_line));
                        }
                        let decoded: OrgFileRevertRequest =
                            serde_json::from_slice(&req.body).map_err(|e| e.to_string())?;
                        if decoded.target_rev != 1 || decoded.expected_rev != Some(2) {
                            return Err("unexpected revert payload".into());
                        }
                        let mut reverted = server_entry.clone();
                        reverted.latest_rev = 3;
                        let body = serde_json::to_vec(&reverted).map_err(|e| e.to_string())?;
                        write_http_response(&mut stream, "200 OK", "application/json", &[], &body)
                            .map_err(|e| e.to_string())?;
                    }
                    7 => {
                        if req.request_line
                            != "DELETE /v1/orgs/acme-hw/files/content?path=datasheets%2Fstm32.pdf&expected_rev=3&message=Obsolete HTTP/1.1"
                        {
                            return Err(format!("unexpected delete line: {}", req.request_line));
                        }
                        let body =
                            serde_json::to_vec(&server_deleted).map_err(|e| e.to_string())?;
                        write_http_response(&mut stream, "200 OK", "application/json", &[], &body)
                            .map_err(|e| e.to_string())?;
                    }
                    _ => {}
                }
            }
            Ok(())
        });

        let client =
            OrgFilesClient::new(&base_url, Secret::new("test-token").ok_or("test token")?)?;

        // Step 0: list 200
        let listed = client.list_files(&org, None)?;
        assert_eq!(listed, Some(list_reply));

        // Step 1: list 304 Not Modified
        let not_modified = client.list_files(&org, Some(&manifest_hash.to_string()))?;
        assert_eq!(not_modified, None);

        // Step 2: upload 200
        let uploaded = client.upload_file(
            &org,
            &rel,
            &pdf_bytes,
            Some("application/pdf"),
            Some(0),
            Some("Initial upload"),
        )?;
        assert_eq!(uploaded, entry_v1);

        // Step 3: upload CAS 409 conflict
        let conflict = client.upload_file(
            &org,
            &rel,
            &pdf_bytes,
            Some("application/pdf"),
            Some(0),
            None,
        );
        let err = conflict.err().ok_or("expected CAS 409 error")?;
        assert!(
            err.is_org_files_conflict(),
            "expected conflict, got {err:?}"
        );

        // Step 4: download verified
        let downloaded = client.download_file_verified(&org, &rel, Some(1), pdf_hash)?;
        assert_eq!(downloaded, pdf_bytes);

        // Step 5: history
        let hist = client.history(&org, &rel)?;
        assert_eq!(hist, history_reply);

        // Step 6: revert
        let reverted = client.revert(
            &org,
            &OrgFileRevertRequest {
                path: rel.as_str().to_owned(),
                target_rev: 1,
                expected_rev: Some(2),
                message: Some("Restore rev 1".into()),
            },
        )?;
        assert_eq!(reverted.latest_rev, 3);

        // Step 7: delete
        let del = client.delete_file(&org, &rel, Some(3), Some("Obsolete"))?;
        assert!(del.deleted);
        assert_eq!(del, deleted_rev);

        handle.join().map_err(|_| "server thread panicked")??;
        Ok(())
    }

    #[test]
    fn team_files_cache_sync_materialize_sha256_and_mentions() -> TestResult {
        let tmp = tempfile::tempdir()?;
        let cache = TeamFilesCache::from_cache_dir(tmp.path());
        let org = OrgSlug::parse("acme-hw").ok_or("org slug")?;

        let blob_bytes = b"STM32H743 reference spec v2".to_vec();
        let blob_hash = bytes_hash(&blob_bytes);
        let manifest_hash = bytes_hash(b"manifest-hash");

        let entry = OrgFileEntry {
            path: "datasheets/mcu/stm32h743.pdf".into(),
            latest_rev: 2,
            sha256: blob_hash,
            size_bytes: blob_bytes.len() as u64,
            mime_type: "application/pdf".into(),
            updated_by: "alice@acme.example".into(),
            updated_at: "2026-12-18T14:00:00Z".into(),
            message: Some("Rev 2".into()),
        };
        let manifest = OrgFilesListResponse {
            org_slug: "acme-hw".into(),
            manifest_sha256: manifest_hash,
            total_bytes: blob_bytes.len() as u64,
            quota_bytes: 1024 * 1024 * 1024,
            files: vec![entry.clone()],
        };

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        let download_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&download_hits);
        let server_manifest = manifest.clone();
        let server_blob = blob_bytes.clone();

        // 4 requests:
        // 0: GET /files -> 200 manifest
        // 1: GET /files (If-None-Match) -> 304 Not Modified
        // 2: GET /files/content -> 200 valid bytes (initial materialize)
        // 3: GET /files/content -> 200 TAMPERED bytes (after local corruption -> must fail closed!)
        let handle = std::thread::spawn(move || -> Result<(), String> {
            for step in 0..4 {
                let Some(mut stream) = accept_within(&listener, WAIT) else {
                    return Err(format!("timeout at step {step}"));
                };
                let _req = read_http_request(&mut stream).map_err(|e| e.to_string())?;
                match step {
                    0 => {
                        let body =
                            serde_json::to_vec(&server_manifest).map_err(|e| e.to_string())?;
                        write_http_response(&mut stream, "200 OK", "application/json", &[], &body)
                            .map_err(|e| e.to_string())?;
                    }
                    1 => {
                        write_http_response(
                            &mut stream,
                            "304 Not Modified",
                            "application/json",
                            &[],
                            &[],
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    2 => {
                        hits_clone.fetch_add(1, Ordering::SeqCst);
                        write_http_response(
                            &mut stream,
                            "200 OK",
                            "application/octet-stream",
                            &[],
                            &server_blob,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    3 => {
                        hits_clone.fetch_add(1, Ordering::SeqCst);
                        write_http_response(
                            &mut stream,
                            "200 OK",
                            "application/octet-stream",
                            &[],
                            b"TAMPERED BYTES",
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    _ => {}
                }
            }
            Ok(())
        });

        let client = OrgFilesClient::new(&base_url, Secret::new("tok").ok_or("test token")?)?;

        // 1. First sync fetches and saves manifest.
        let synced1 = cache.sync_manifest(&client, &org)?;
        assert_eq!(synced1, manifest);

        // 2. Second sync gets 304 Not Modified and returns cached manifest.
        let synced2 = cache.sync_manifest(&client, &org)?;
        assert_eq!(synced2, manifest);

        // 3. list_cached_entries emits virtual folders AND file entry (not materialized yet).
        let entries_before = cache.list_cached_entries(&org);
        assert_eq!(entries_before.len(), 3);
        assert_eq!(entries_before[0].kind, CachedTeamEntryKind::Folder);
        assert_eq!(entries_before[0].rel_path, "datasheets");
        assert_eq!(entries_before[0].team_mention, "@team/datasheets/");
        assert_eq!(entries_before[0].org_mention, "@acme-hw/datasheets/");
        assert_eq!(entries_before[1].kind, CachedTeamEntryKind::Folder);
        assert_eq!(entries_before[1].rel_path, "datasheets/mcu");
        assert_eq!(entries_before[2].kind, CachedTeamEntryKind::File);
        assert_eq!(
            entries_before[2].team_mention,
            "@team/datasheets/mcu/stm32h743.pdf"
        );
        assert_eq!(entries_before[2].local_path, None);

        // 4. First materialize downloads and verifies SHA-256.
        let local_path = cache.materialize_file(&client, &org, &entry)?;
        assert!(local_path.starts_with(tmp.path().join("team-files/acme-hw/files")));
        assert_eq!(fs::read(&local_path)?, blob_bytes);
        assert_eq!(download_hits.load(Ordering::SeqCst), 1);

        // 5. Second materialize is an instant verified cache hit (ZERO HTTP calls!).
        let local_path_2 = cache.materialize_file(&client, &org, &entry)?;
        assert_eq!(local_path_2, local_path);
        assert_eq!(download_hits.load(Ordering::SeqCst), 1);

        // list_cached_entries now reports local_path!
        let entries_after = cache.list_cached_entries(&org);
        assert_eq!(entries_after[2].local_path.as_ref(), Some(&local_path));

        // 6. Corrupt the local file -> cache detects hash mismatch, re-fetches,
        //    and rejects tampered server bytes fail-closed!
        fs::write(&local_path, b"corrupted-local")?;
        let tampered = cache.materialize_file(&client, &org, &entry);
        assert!(
            tampered.is_err(),
            "tampered download must fail SHA-256 check"
        );
        assert_eq!(download_hits.load(Ordering::SeqCst), 2);

        // 7. Path traversal entries are strictly refused before touching disk.
        let mut evil = entry;
        evil.path = "../../etc/passwd".into();
        assert!(cache.materialize_file(&client, &org, &evil).is_err());

        let mut evil_manifest = manifest;
        evil_manifest.files = vec![evil];
        assert!(cache.save_manifest(&org, &evil_manifest).is_err());

        handle.join().map_err(|_| "server thread panicked")??;
        Ok(())
    }
}
