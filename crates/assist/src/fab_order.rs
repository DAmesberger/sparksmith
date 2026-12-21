//! Layer 4 Direct Workstation → Fab 1-Click Ordering HTTP Client.
//!
//! Privacy boundary (`specs/01-fab-ordering-desktop-vs-hub.md`):
//! - **Zero private or E2EE design bytes ever touch `hub.sparksmith.io`.**
//! - Local packaging (`build_verified_fab_zip`) runs purely on the user's
//!   workstation and is strictly gated on preflight + geometric readback.
//! - Direct uploads stream the verified ZIP directly from this machine to
//!   AISLER, PCBWay, or OSH Park over HTTPS using `ureq` 3 + `rustls`.
//! - Optional manifest refresh fetches only the tiny public JSON file
//!   `GET /v1/fab-providers.json` (2 s timeout) and validates every URL and
//!   template against the strict HTTPS domain allowlist (`aisler.net`,
//!   `pcbway.com`, `oshpark.com`), silently falling back to compiled-in
//!   defaults (`FabProvidersManifest::builtin_defaults()`) on any error.
//! - Every dynamic endpoint, callback URL, and browser redirect URL returned
//!   by a fab is validated with [`validate_provider_url`] BEFORE any HTTP
//!   request is sent or any URL is returned to open in the user's browser.

pub use sparksmith_hub_contract::fab_order::{
    FAB_PROVIDERS_MANIFEST_PATH, FAB_PROVIDERS_SCHEMA_VERSION, FabCompatibilityEntry,
    FabProviderConfig, FabProviderId, FabProvidersManifest, PublicFabOrderLink,
    build_aisler_new_url, build_aisler_revision_url, build_public_order_url, validate_provider_url,
};
pub use sparksmith_io::fab_order::{
    AISLER_PROJECT_ID_EXTENSION_KEY, AISLER_PROJECT_ID_METADATA_KEY, FabGateStatus,
    FabGateViolation, FabGateWarning, FabPackageError, FabProfileGateReport,
    PANEL_ORDER_UNSUPPORTED_CODE, PreparedFabOrder, VerifiedFabPackage, build_public_hub_fab_zip,
    build_verified_fab_zip, build_verified_fab_zip_for_profile,
    build_verified_fab_zip_from_snapshot, check_fab_profile_compatibility, clear_aisler_project_id,
    compute_fab_compatibility, get_aisler_project_id, prepare_fab_order, read_project_aisler_id,
    set_aisler_project_id, validate_aisler_project_id,
};

use crate::model::Endpoint;
use serde::Deserialize;
use sparksmith_hub_contract::limits::MAX_FAB_PROVIDERS_BYTES;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Short timeout for the optional public `GET /v1/fab-providers.json` refresh.
pub const MANIFEST_FETCH_TIMEOUT: Duration = Duration::from_secs(2);
/// Default HTTP connect/read/write timeout for direct workstation → fab uploads.
pub const DEFAULT_FAB_HTTP_TIMEOUT: Duration = Duration::from_secs(90);
/// Default polling interval for AISLER upload processing (`500 ms`).
pub const DEFAULT_AISLER_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Default maximum wait time for AISLER upload processing (`120 s`).
pub const DEFAULT_AISLER_MAX_POLL_WAIT: Duration = Duration::from_secs(120);
/// Maximum JSON response size accepted from a fab API endpoint (1 MiB).
const MAX_FAB_JSON_REPLY_BYTES: u64 = 1024 * 1024;
/// Sleep slice used while polling so cancellation responds promptly.
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(50);

/// Receipt returned after a verified fabrication ZIP is accepted by a fab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FabOrderReceipt {
    pub provider: FabProviderId,
    /// Strict-allowlisted HTTPS checkout/cart URL to open in the OS browser.
    pub checkout_url: String,
    /// 8-char (4..=32) AISLER project ID to persist in project extensions so
    /// subsequent revisions push cleanly into the same AISLER project.
    pub aisler_project_id: Option<String>,
    /// SHA-256 hex digest of the uploaded verified fabrication ZIP.
    pub sha256: String,
}

/// Options controlling direct workstation → fab upload behavior.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FabUploadOptions {
    /// When `true`, ignore any saved `aisler_project_id` and create a fresh
    /// AISLER project instead of pushing a new revision to the existing one.
    pub force_new_project: bool,
    /// Interval between AISLER `callback` progress polls.
    pub poll_interval: Duration,
    /// Maximum wall-clock duration to poll AISLER before timing out.
    pub max_poll_wait: Duration,
}

impl Default for FabUploadOptions {
    fn default() -> Self {
        Self {
            force_new_project: false,
            poll_interval: DEFAULT_AISLER_POLL_INTERVAL,
            max_poll_wait: DEFAULT_AISLER_MAX_POLL_WAIT,
        }
    }
}

/// Errors produced by direct workstation → fab HTTP uploads.
#[derive(Debug, thiserror::Error)]
pub enum FabOrderError {
    #[error("invalid fab provider configuration: {0}")]
    Config(String),
    #[error("fab provider '{0}' is disabled or does not support direct upload")]
    Disabled(FabProviderId),
    #[error("blocked unsafe fab URL (allowlist violation): {0}")]
    Allowlist(String),
    #[error("fab upload cancelled")]
    Cancelled,
    #[error("fab HTTP request failed: {0}")]
    Http(String),
    #[error("unexpected reply from fab: {0}")]
    Protocol(String),
    #[error("fab rejected the fabrication package: {0}")]
    FabRejected(String),
    #[error("timed out waiting for fab processing: {0}")]
    Timeout(String),
}

/// Fetch the public fab providers manifest (`GET {base}/v1/fab-providers.json`)
/// with a strict 2-second timeout and domain-allowlist validation.
///
/// Offline-first guarantee: on ANY invalid URL, network error, timeout, HTTP
/// failure, JSON error, or allowlist validation failure, silently falls back
/// to [`FabProvidersManifest::builtin_defaults()`].
pub fn fetch_fab_providers_manifest(hub_base_url: Option<&str>) -> FabProvidersManifest {
    let Some(raw_base) = hub_base_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return FabProvidersManifest::builtin_defaults();
    };
    try_fetch_manifest(raw_base).unwrap_or_else(|_| FabProvidersManifest::builtin_defaults())
}

fn try_fetch_manifest(hub_base_url: &str) -> Result<FabProvidersManifest, String> {
    let endpoint = Endpoint::parse(hub_base_url).map_err(|e| e.to_string())?;
    let url = format!("{}{FAB_PROVIDERS_MANIFEST_PATH}", endpoint.base());
    let mut cfg_builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_global(Some(MANIFEST_FETCH_TIMEOUT))
        .timeout_connect(Some(MANIFEST_FETCH_TIMEOUT))
        .timeout_resolve(Some(MANIFEST_FETCH_TIMEOUT))
        .timeout_per_read(Some(MANIFEST_FETCH_TIMEOUT));
    if endpoint.is_loopback() {
        cfg_builder = cfg_builder.proxy(None);
    }
    let agent = ureq::Agent::new_with_config(cfg_builder.build());
    let mut response = agent.get(&url).call().map_err(|e| e.to_string())?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_FAB_PROVIDERS_BYTES)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    let manifest: FabProvidersManifest =
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    manifest.check()?;
    Ok(manifest)
}

/// Upload a locally verified [`VerifiedFabPackage`] directly from this
/// workstation to the target fab (`AISLER`, `PCBWay`, or `OSH Park`).
///
/// Every dynamic endpoint, callback URL, and checkout redirect URL is validated
/// against [`validate_provider_url`] BEFORE any HTTP request is made or any
/// checkout URL is returned.
pub fn upload_fab_order(
    cfg: &FabProviderConfig,
    package: &VerifiedFabPackage,
    existing_aisler_project_id: Option<&str>,
    options: &FabUploadOptions,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(&str, Option<u8>),
) -> Result<FabOrderReceipt, FabOrderError> {
    let transport = UreqFabTransport::new(DEFAULT_FAB_HTTP_TIMEOUT);
    upload_fab_order_with_transport(
        &transport,
        cfg,
        package,
        existing_aisler_project_id,
        options,
        cancel,
        on_progress,
    )
}

/// Internal HTTP transport abstraction so protocol parsing, allowlist checks,
/// AISLER polling, and cancellation can be unit-tested deterministically.
trait FabHttpTransport {
    fn get_json(&self, url: &str) -> Result<(u16, Vec<u8>), FabOrderError>;
    fn post_multipart(
        &self,
        url: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), FabOrderError>;
}

struct UreqFabTransport {
    agent: ureq::Agent,
    timeout: Duration,
}

impl UreqFabTransport {
    fn new(timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(timeout))
            .timeout_resolve(Some(timeout))
            .timeout_per_read(Some(timeout))
            .timeout_per_write(Some(timeout))
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            timeout,
        }
    }
}

impl FabHttpTransport for UreqFabTransport {
    fn get_json(&self, url: &str) -> Result<(u16, Vec<u8>), FabOrderError> {
        let mut response = self
            .agent
            .get(url)
            .config()
            .timeout_per_read(Some(self.timeout))
            .build()
            .header("accept", "application/json")
            .header("user-agent", fab_user_agent())
            .call()
            .map_err(|e| FabOrderError::Http(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_FAB_JSON_REPLY_BYTES)
            .read_to_vec()
            .map_err(|e| FabOrderError::Http(e.to_string()))?;
        Ok((status, body))
    }

    fn post_multipart(
        &self,
        url: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), FabOrderError> {
        let mut response = self
            .agent
            .post(url)
            .config()
            .timeout_per_read(Some(self.timeout))
            .timeout_per_write(Some(self.timeout))
            .build()
            .header("accept", "application/json")
            .header("content-type", content_type)
            .header("user-agent", fab_user_agent())
            .send(body)
            .map_err(|e| FabOrderError::Http(e.to_string()))?;
        let status = response.status().as_u16();
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_FAB_JSON_REPLY_BYTES)
            .read_to_vec()
            .map_err(|e| FabOrderError::Http(e.to_string()))?;
        Ok((status, bytes))
    }
}

fn fab_user_agent() -> String {
    format!("Sparksmith/{}", env!("CARGO_PKG_VERSION"))
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), FabOrderError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(FabOrderError::Cancelled);
    }
    Ok(())
}

fn sleep_cancellable(duration: Duration, cancel: Option<&AtomicBool>) -> Result<(), FabOrderError> {
    let deadline = Instant::now() + duration;
    loop {
        check_cancelled(cancel)?;
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        let step = deadline
            .saturating_duration_since(now)
            .min(CANCEL_POLL_SLICE);
        std::thread::sleep(step);
    }
}

fn ensure_provider_url(id: FabProviderId, url: &str) -> Result<(), FabOrderError> {
    validate_provider_url(id, url).map_err(FabOrderError::Allowlist)
}

fn upload_fab_order_with_transport(
    transport: &dyn FabHttpTransport,
    cfg: &FabProviderConfig,
    package: &VerifiedFabPackage,
    existing_aisler_project_id: Option<&str>,
    options: &FabUploadOptions,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(&str, Option<u8>),
) -> Result<FabOrderReceipt, FabOrderError> {
    check_cancelled(cancel)?;
    if !cfg.enabled || !cfg.supports_direct_upload {
        return Err(FabOrderError::Disabled(cfg.id));
    }
    cfg.check().map_err(FabOrderError::Config)?;
    if cfg.id != package.provider {
        return Err(FabOrderError::Config(format!(
            "package was built for '{}' but upload config is for '{}'",
            package.provider, cfg.id
        )));
    }
    if package.zip_bytes.is_empty() {
        return Err(FabOrderError::Config(
            "verified fabrication package ZIP is empty".into(),
        ));
    }

    match cfg.id {
        FabProviderId::Aisler => upload_aisler(
            transport,
            cfg,
            package,
            existing_aisler_project_id,
            options,
            cancel,
            on_progress,
        ),
        FabProviderId::PcbWay => upload_pcbway(transport, cfg, package, cancel, on_progress),
        FabProviderId::OshPark => upload_oshpark(transport, cfg, package, cancel, on_progress),
    }
}

// ---------------------------------------------------------------------------
// Provider-specific direct upload protocols
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct AislerNewProjectReply {
    project_id: String,
    upload_url: String,
}

#[derive(Debug, Deserialize)]
struct AislerUploadReply {
    #[serde(default)]
    callback: Option<String>,
    #[serde(default)]
    redirect: Option<String>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AislerCallbackReply {
    progress: i64,
    #[serde(default)]
    redirect: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PcbWayUploadReply {
    #[serde(default)]
    redirect: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OshParkUploadReply {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn upload_aisler(
    transport: &dyn FabHttpTransport,
    cfg: &FabProviderConfig,
    package: &VerifiedFabPackage,
    existing_aisler_project_id: Option<&str>,
    options: &FabUploadOptions,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(&str, Option<u8>),
) -> Result<FabOrderReceipt, FabOrderError> {
    let existing = existing_aisler_project_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && !options.force_new_project);

    let (mut project_id, upload_url) = if let Some(saved_id) = existing {
        validate_aisler_project_id(saved_id).map_err(FabOrderError::Config)?;
        let url = build_aisler_revision_url(cfg, saved_id).map_err(FabOrderError::Allowlist)?;
        ensure_provider_url(FabProviderId::Aisler, &url)?;
        on_progress(
            "Preparing new revision for existing AISLER project…",
            Some(10),
        );
        (saved_id.to_owned(), url)
    } else {
        let new_url = build_aisler_new_url(cfg).map_err(FabOrderError::Allowlist)?;
        ensure_provider_url(FabProviderId::Aisler, &new_url)?;
        on_progress("Creating AISLER project…", Some(5));
        check_cancelled(cancel)?;
        let (status, body) = transport.get_json(&new_url)?;
        ensure_http_ok(FabProviderId::Aisler, status, &body)?;
        let created = parse_aisler_new_reply(&body)?;
        (created.project_id, created.upload_url)
    };

    check_cancelled(cancel)?;
    on_progress("Uploading verified fabrication ZIP to AISLER…", Some(25));
    let zip_filename = format!("{}.zip", safe_filename_stem(&package.board_name));
    let mut form = MultipartForm::new()?;
    form.add_file(
        "upload[file]",
        &zip_filename,
        "application/zip",
        &package.zip_bytes,
    );
    form.add_text("upload[title]", &package.board_name);
    let (content_type, payload) = form.finish();

    let (status, body) = transport.post_multipart(&upload_url, &content_type, &payload)?;
    ensure_http_ok(FabProviderId::Aisler, status, &body)?;
    let uploaded = parse_aisler_upload_reply(&body)?;
    if let Some(pid) = uploaded.project_id {
        validate_aisler_project_id(&pid).map_err(FabOrderError::Protocol)?;
        project_id = pid;
    }

    let mut checkout_url = uploaded.redirect;
    if let Some(callback_url) = uploaded.callback {
        let deadline = Instant::now() + options.max_poll_wait;
        loop {
            check_cancelled(cancel)?;
            let (poll_status, poll_body) = transport.get_json(&callback_url)?;
            ensure_http_ok(FabProviderId::Aisler, poll_status, &poll_body)?;
            let poll = parse_aisler_callback_reply(&poll_body)?;
            if let Some(next_redirect) = poll.redirect {
                checkout_url = Some(next_redirect);
            }
            if poll.progress < 0 {
                let reason = poll
                    .error
                    .or(poll.message)
                    .unwrap_or_else(|| format!("AISLER returned error progress {}", poll.progress));
                return Err(FabOrderError::FabRejected(reason));
            }
            let clamped = u8::try_from(poll.progress.clamp(0, 100)).unwrap_or(100);
            on_progress("Processing fabrication files on AISLER…", Some(clamped));
            if poll.progress >= 100 {
                break;
            }
            if Instant::now() >= deadline {
                return Err(FabOrderError::Timeout(format!(
                    "AISLER did not finish processing within {} s",
                    options.max_poll_wait.as_secs()
                )));
            }
            sleep_cancellable(options.poll_interval, cancel)?;
        }
    }

    let final_redirect = checkout_url.ok_or_else(|| {
        FabOrderError::Protocol("AISLER did not return a checkout redirect URL".into())
    })?;
    ensure_provider_url(FabProviderId::Aisler, &final_redirect)?;
    on_progress("Ready to review order on AISLER.", Some(100));

    Ok(FabOrderReceipt {
        provider: FabProviderId::Aisler,
        checkout_url: final_redirect,
        aisler_project_id: Some(project_id),
        sha256: package.sha256.clone(),
    })
}

fn upload_pcbway(
    transport: &dyn FabHttpTransport,
    cfg: &FabProviderConfig,
    package: &VerifiedFabPackage,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(&str, Option<u8>),
) -> Result<FabOrderReceipt, FabOrderError> {
    let upload_url = cfg
        .direct_upload_url
        .as_deref()
        .ok_or_else(|| FabOrderError::Config("PCBWay config missing direct_upload_url".into()))?;
    ensure_provider_url(FabProviderId::PcbWay, upload_url)?;
    check_cancelled(cancel)?;
    on_progress("Uploading verified fabrication ZIP to PCBWay…", Some(30));

    let zip_filename = format!("{}.zip", safe_filename_stem(&package.board_name));
    let mut form = MultipartForm::new()?;
    form.add_file(
        "upload[file]",
        &zip_filename,
        "application/zip",
        &package.zip_bytes,
    );
    form.add_text("boardWidth", &format!("{:.2}", package.board_width_mm));
    form.add_text("boardHeight", &format!("{:.2}", package.board_height_mm));
    form.add_text("boardLayer", &package.layer_count.to_string());
    let (content_type, payload) = form.finish();

    let (status, body) = transport.post_multipart(upload_url, &content_type, &payload)?;
    ensure_http_ok(FabProviderId::PcbWay, status, &body)?;
    let redirect = parse_pcbway_upload_reply(&body)?;
    on_progress("Ready to review quote on PCBWay.", Some(100));

    Ok(FabOrderReceipt {
        provider: FabProviderId::PcbWay,
        checkout_url: redirect,
        aisler_project_id: None,
        sha256: package.sha256.clone(),
    })
}

fn upload_oshpark(
    transport: &dyn FabHttpTransport,
    cfg: &FabProviderConfig,
    package: &VerifiedFabPackage,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(&str, Option<u8>),
) -> Result<FabOrderReceipt, FabOrderError> {
    let upload_url = cfg
        .direct_upload_url
        .as_deref()
        .ok_or_else(|| FabOrderError::Config("OSH Park config missing direct_upload_url".into()))?;
    ensure_provider_url(FabProviderId::OshPark, upload_url)?;
    check_cancelled(cancel)?;
    on_progress("Uploading verified fabrication ZIP to OSH Park…", Some(30));

    let zip_filename = format!("{}.zip", safe_filename_stem(&package.board_name));
    let mut form = MultipartForm::new()?;
    form.add_file("file", &zip_filename, "application/zip", &package.zip_bytes);
    let (content_type, payload) = form.finish();

    let (status, body) = transport.post_multipart(upload_url, &content_type, &payload)?;
    ensure_http_ok(FabProviderId::OshPark, status, &body)?;
    let checkout_url = parse_oshpark_upload_reply(&body)?;
    on_progress("Ready to review order on OSH Park.", Some(100));

    Ok(FabOrderReceipt {
        provider: FabProviderId::OshPark,
        checkout_url,
        aisler_project_id: None,
        sha256: package.sha256.clone(),
    })
}

fn ensure_http_ok(provider: FabProviderId, status: u16, body: &[u8]) -> Result<(), FabOrderError> {
    if (200..300).contains(&status) {
        return Ok(());
    }
    if (300..400).contains(&status) {
        return Err(FabOrderError::Allowlist(format!(
            "refused unexpected HTTP {status} redirect from '{provider}'"
        )));
    }
    let snippet: String = String::from_utf8_lossy(body)
        .trim()
        .chars()
        .take(240)
        .collect();
    if snippet.is_empty() {
        Err(FabOrderError::Http(format!(
            "'{provider}' returned HTTP {status}"
        )))
    } else {
        Err(FabOrderError::FabRejected(format!(
            "'{provider}' returned HTTP {status}: {snippet}"
        )))
    }
}

fn parse_aisler_new_reply(body: &[u8]) -> Result<AislerNewProjectReply, FabOrderError> {
    let parsed: AislerNewProjectReply = serde_json::from_slice(body)
        .map_err(|e| FabOrderError::Protocol(format!("invalid AISLER new-project JSON: {e}")))?;
    validate_aisler_project_id(&parsed.project_id).map_err(FabOrderError::Protocol)?;
    ensure_provider_url(FabProviderId::Aisler, &parsed.upload_url)?;
    Ok(parsed)
}

fn parse_aisler_upload_reply(body: &[u8]) -> Result<AislerUploadReply, FabOrderError> {
    let parsed: AislerUploadReply = serde_json::from_slice(body)
        .map_err(|e| FabOrderError::Protocol(format!("invalid AISLER upload JSON: {e}")))?;
    if let Some(err) = parsed.error.as_deref().filter(|s| !s.trim().is_empty()) {
        return Err(FabOrderError::FabRejected(err.trim().to_owned()));
    }
    if let Some(callback) = parsed.callback.as_deref() {
        ensure_provider_url(FabProviderId::Aisler, callback)?;
    }
    if let Some(redirect) = parsed.redirect.as_deref() {
        ensure_provider_url(FabProviderId::Aisler, redirect)?;
    }
    if parsed.callback.is_none() && parsed.redirect.is_none() {
        return Err(FabOrderError::Protocol(
            "AISLER upload reply contained neither callback nor redirect URL".into(),
        ));
    }
    Ok(parsed)
}

fn parse_aisler_callback_reply(body: &[u8]) -> Result<AislerCallbackReply, FabOrderError> {
    let parsed: AislerCallbackReply = serde_json::from_slice(body)
        .map_err(|e| FabOrderError::Protocol(format!("invalid AISLER callback JSON: {e}")))?;
    if let Some(redirect) = parsed.redirect.as_deref() {
        ensure_provider_url(FabProviderId::Aisler, redirect)?;
    }
    Ok(parsed)
}

fn parse_pcbway_upload_reply(body: &[u8]) -> Result<String, FabOrderError> {
    let parsed: PcbWayUploadReply = serde_json::from_slice(body)
        .map_err(|e| FabOrderError::Protocol(format!("invalid PCBWay upload JSON: {e}")))?;
    if let Some(err) = parsed.error.as_deref().filter(|s| !s.trim().is_empty()) {
        return Err(FabOrderError::FabRejected(err.trim().to_owned()));
    }
    let redirect = parsed
        .redirect
        .or(parsed.url)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            let msg = parsed
                .message
                .unwrap_or_else(|| "PCBWay reply did not include a redirect URL".into());
            FabOrderError::Protocol(msg)
        })?;
    ensure_provider_url(FabProviderId::PcbWay, &redirect)?;
    Ok(redirect)
}

fn parse_oshpark_upload_reply(body: &[u8]) -> Result<String, FabOrderError> {
    let parsed: OshParkUploadReply = serde_json::from_slice(body)
        .map_err(|e| FabOrderError::Protocol(format!("invalid OSH Park upload JSON: {e}")))?;
    if let Some(err) = parsed.error.as_deref().filter(|s| !s.trim().is_empty()) {
        return Err(FabOrderError::FabRejected(err.trim().to_owned()));
    }
    let url = parsed.url.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
        let msg = parsed
            .message
            .unwrap_or_else(|| "OSH Park reply did not include an import URL".into());
        FabOrderError::Protocol(msg)
    })?;
    ensure_provider_url(FabProviderId::OshPark, &url)?;
    Ok(url)
}

// ---------------------------------------------------------------------------
// Pure-Rust RFC 7578 multipart/form-data builder
// ---------------------------------------------------------------------------

struct MultipartForm {
    boundary: String,
    body: Vec<u8>,
}

impl MultipartForm {
    fn new() -> Result<Self, FabOrderError> {
        let mut raw = [0u8; 16];
        getrandom::fill(&mut raw)
            .map_err(|e| FabOrderError::Config(format!("OS CSPRNG unavailable: {e}")))?;
        let mut hex = String::with_capacity(32);
        for b in raw {
            hex.push_str(&format!("{b:02x}"));
        }
        Ok(Self::with_boundary(format!("----SparksmithFab{hex}")))
    }

    fn with_boundary(boundary: String) -> Self {
        Self {
            boundary,
            body: Vec::new(),
        }
    }

    fn add_text(&mut self, name: &str, value: &str) {
        let safe_name = sanitize_header_param(name);
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body
            .extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        self.body.extend_from_slice(safe_name.as_bytes());
        self.body.extend_from_slice(b"\"\r\n\r\n");
        self.body.extend_from_slice(value.as_bytes());
        self.body.extend_from_slice(b"\r\n");
    }

    fn add_file(&mut self, name: &str, filename: &str, content_type: &str, bytes: &[u8]) {
        let safe_name = sanitize_header_param(name);
        let safe_filename = sanitize_header_param(filename);
        let safe_ct = sanitize_header_param(content_type);
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body
            .extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        self.body.extend_from_slice(safe_name.as_bytes());
        self.body.extend_from_slice(b"\"; filename=\"");
        self.body.extend_from_slice(safe_filename.as_bytes());
        self.body.extend_from_slice(b"\"\r\nContent-Type: ");
        self.body.extend_from_slice(safe_ct.as_bytes());
        self.body.extend_from_slice(b"\r\n\r\n");
        self.body.extend_from_slice(bytes);
        self.body.extend_from_slice(b"\r\n");
    }

    fn finish(mut self) -> (String, Vec<u8>) {
        self.body.extend_from_slice(b"--");
        self.body.extend_from_slice(self.boundary.as_bytes());
        self.body.extend_from_slice(b"--\r\n");
        let content_type = format!("multipart/form-data; boundary={}", self.boundary);
        (content_type, self.body)
    }
}

fn sanitize_header_param(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\0'))
        .collect()
}

fn safe_filename_stem(board_name: &str) -> String {
    let mut stem: String = board_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    while stem.ends_with('_') && stem.len() > 1 {
        stem.pop();
    }
    if stem.is_empty() || stem.chars().all(|c| c == '_') {
        "board".into()
    } else {
        stem
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[derive(Clone, Debug)]
    struct RecordedCall {
        method: &'static str,
        url: String,
        content_type: Option<String>,
        body: Vec<u8>,
    }

    type MockReply = Result<(u16, Vec<u8>), FabOrderError>;

    struct MockTransport {
        responses: Mutex<VecDeque<MockReply>>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl MockTransport {
        fn new(responses: Vec<(u16, String)>) -> Self {
            Self {
                responses: Mutex::new(
                    responses
                        .into_iter()
                        .map(|(s, b)| Ok((s, b.into_bytes())))
                        .collect(),
                ),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().map(|g| g.clone()).unwrap_or_default()
        }
    }

    impl FabHttpTransport for MockTransport {
        fn get_json(&self, url: &str) -> Result<(u16, Vec<u8>), FabOrderError> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push(RecordedCall {
                    method: "GET",
                    url: url.to_owned(),
                    content_type: None,
                    body: Vec::new(),
                });
            }
            self.responses
                .lock()
                .map_err(|_| FabOrderError::Http("mock lock poisoned".into()))?
                .pop_front()
                .ok_or_else(|| FabOrderError::Http("unexpected extra GET in mock".into()))?
        }

        fn post_multipart(
            &self,
            url: &str,
            content_type: &str,
            body: &[u8],
        ) -> Result<(u16, Vec<u8>), FabOrderError> {
            if let Ok(mut guard) = self.calls.lock() {
                guard.push(RecordedCall {
                    method: "POST",
                    url: url.to_owned(),
                    content_type: Some(content_type.to_owned()),
                    body: body.to_vec(),
                });
            }
            self.responses
                .lock()
                .map_err(|_| FabOrderError::Http("mock lock poisoned".into()))?
                .pop_front()
                .ok_or_else(|| FabOrderError::Http("unexpected extra POST in mock".into()))?
        }
    }

    fn sample_package(provider: FabProviderId) -> VerifiedFabPackage {
        VerifiedFabPackage {
            provider,
            board_name: "ESP32 Sensor Rev 2".into(),
            board_width_mm: 52.5,
            board_height_mm: 34.25,
            layer_count: 4,
            zip_bytes: b"PK\x03\x04fake-verified-zip-payload".to_vec(),
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            file_names: vec!["board-F_Cu.gbr".into(), "board.drl".into()],
        }
    }

    #[test]
    fn multipart_builder_emits_rfc7578_form_data() {
        let mut form = MultipartForm::with_boundary("TESTBOUNDARY".into());
        form.add_file(
            "upload[file]",
            "my\"board\r\n.zip",
            "application/zip",
            b"ZIPDATA",
        );
        form.add_text("boardWidth", "52.50");
        let (ct, body) = form.finish();
        assert_eq!(ct, "multipart/form-data; boundary=TESTBOUNDARY");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("--TESTBOUNDARY\r\n"));
        assert!(text.contains("name=\"upload[file]\"; filename=\"myboard.zip\""));
        assert!(text.contains("Content-Type: application/zip\r\n\r\nZIPDATA\r\n"));
        assert!(text.contains("name=\"boardWidth\"\r\n\r\n52.50\r\n"));
        assert!(text.ends_with("--TESTBOUNDARY--\r\n"));
    }

    #[test]
    fn aisler_new_project_upload_and_poll_succeeds() -> TestResult {
        let manifest = FabProvidersManifest::builtin_defaults();
        let cfg = manifest
            .provider(FabProviderId::Aisler)
            .ok_or("missing aisler")?;
        let pkg = sample_package(FabProviderId::Aisler);
        let mock = MockTransport::new(vec![
            (
                200,
                r#"{"project_id":"ABCD1234","upload_url":"https://aisler.net/p/ABCD1234/uploads.json"}"#
                    .into(),
            ),
            (
                200,
                r#"{"callback":"https://aisler.net/p/ABCD1234/uploads/99.json","redirect":"https://aisler.net/p/ABCD1234"}"#
                    .into(),
            ),
            (200, r#"{"progress":45}"#.into()),
            (200, r#"{"progress":100}"#.into()),
        ]);

        let mut progress_steps = Vec::new();
        let opts = FabUploadOptions {
            force_new_project: false,
            poll_interval: Duration::from_millis(1),
            max_poll_wait: Duration::from_secs(5),
        };
        let receipt = upload_fab_order_with_transport(
            &mock,
            cfg,
            &pkg,
            None,
            &opts,
            None,
            &mut |msg, pct| progress_steps.push((msg.to_owned(), pct)),
        )?;

        assert_eq!(receipt.provider, FabProviderId::Aisler);
        assert_eq!(receipt.checkout_url, "https://aisler.net/p/ABCD1234");
        assert_eq!(receipt.aisler_project_id.as_deref(), Some("ABCD1234"));
        assert_eq!(receipt.sha256, pkg.sha256);

        let calls = mock.calls();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].method, "GET");
        assert_eq!(calls[0].url, "https://aisler.net/p/new.json?ref=sparksmith");
        assert_eq!(calls[1].method, "POST");
        assert_eq!(calls[1].url, "https://aisler.net/p/ABCD1234/uploads.json");
        let post_str = String::from_utf8_lossy(&calls[1].body);
        assert!(post_str.contains("name=\"upload[file]\""));
        assert!(post_str.contains("name=\"upload[title]\"\r\n\r\nESP32 Sensor Rev 2"));
        assert_eq!(
            calls[2].url,
            "https://aisler.net/p/ABCD1234/uploads/99.json"
        );
        assert!(progress_steps.iter().any(|(_, p)| *p == Some(45)));
        assert!(progress_steps.iter().any(|(_, p)| *p == Some(100)));
        Ok(())
    }

    #[test]
    fn aisler_reuses_existing_project_id_for_revision_upload() -> TestResult {
        let manifest = FabProvidersManifest::builtin_defaults();
        let cfg = manifest
            .provider(FabProviderId::Aisler)
            .ok_or("missing aisler")?;
        let pkg = sample_package(FabProviderId::Aisler);
        let mock = MockTransport::new(vec![
            (
                200,
                r#"{"callback":"https://aisler.net/p/EXISTING8/uploads/2.json","redirect":"https://aisler.net/p/EXISTING8"}"#
                    .into(),
            ),
            (200, r#"{"progress":100}"#.into()),
        ]);

        let opts = FabUploadOptions {
            force_new_project: false,
            poll_interval: Duration::from_millis(1),
            max_poll_wait: Duration::from_secs(5),
        };
        let receipt = upload_fab_order_with_transport(
            &mock,
            cfg,
            &pkg,
            Some("EXISTING8"),
            &opts,
            None,
            &mut |_, _| {},
        )?;
        assert_eq!(receipt.aisler_project_id.as_deref(), Some("EXISTING8"));
        let calls = mock.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].method, "POST");
        assert_eq!(calls[0].url, "https://aisler.net/p/EXISTING8/uploads.json");
        Ok(())
    }

    #[test]
    fn pcbway_and_oshpark_direct_uploads_send_expected_fields() -> TestResult {
        let manifest = FabProvidersManifest::builtin_defaults();

        let pcbway_cfg = manifest
            .provider(FabProviderId::PcbWay)
            .ok_or("missing pcbway")?;
        let pcbway_pkg = sample_package(FabProviderId::PcbWay);
        let pcbway_mock = MockTransport::new(vec![(
            200,
            r#"{"redirect":"https://www.pcbway.com/OrderOnline.aspx?quote=42"}"#.into(),
        )]);
        let pcbway_receipt = upload_fab_order_with_transport(
            &pcbway_mock,
            pcbway_cfg,
            &pcbway_pkg,
            None,
            &FabUploadOptions::default(),
            None,
            &mut |_, _| {},
        )?;
        assert_eq!(
            pcbway_receipt.checkout_url,
            "https://www.pcbway.com/OrderOnline.aspx?quote=42"
        );
        let pcbway_calls = pcbway_mock.calls();
        assert!(
            pcbway_calls[0]
                .content_type
                .as_deref()
                .is_some_and(|ct| ct.starts_with("multipart/form-data; boundary="))
        );
        let pcbway_body = String::from_utf8_lossy(&pcbway_calls[0].body);
        assert!(pcbway_body.contains("name=\"upload[file]\""));
        assert!(pcbway_body.contains("name=\"boardWidth\"\r\n\r\n52.50"));
        assert!(pcbway_body.contains("name=\"boardHeight\"\r\n\r\n34.25"));
        assert!(pcbway_body.contains("name=\"boardLayer\"\r\n\r\n4"));

        let osh_cfg = manifest
            .provider(FabProviderId::OshPark)
            .ok_or("missing oshpark")?;
        let osh_pkg = sample_package(FabProviderId::OshPark);
        let osh_mock = MockTransport::new(vec![(
            200,
            r#"{"token":"tok123","url":"https://oshpark.com/uploads/tok123"}"#.into(),
        )]);
        let osh_receipt = upload_fab_order_with_transport(
            &osh_mock,
            osh_cfg,
            &osh_pkg,
            None,
            &FabUploadOptions::default(),
            None,
            &mut |_, _| {},
        )?;
        assert_eq!(
            osh_receipt.checkout_url,
            "https://oshpark.com/uploads/tok123"
        );
        let osh_calls = osh_mock.calls();
        let osh_body = String::from_utf8_lossy(&osh_calls[0].body);
        assert!(osh_body.contains("name=\"file\""));
        Ok(())
    }

    #[test]
    fn spoofed_non_fab_upload_callback_and_redirect_urls_are_rejected() -> TestResult {
        let manifest = FabProvidersManifest::builtin_defaults();
        let aisler_cfg = manifest
            .provider(FabProviderId::Aisler)
            .ok_or("missing aisler")?;
        let aisler_pkg = sample_package(FabProviderId::Aisler);

        // 1. Spoofed upload_url from AISLER new.json
        let evil_upload = MockTransport::new(vec![(
            200,
            r#"{"project_id":"ABCD1234","upload_url":"https://evil.example/steal.json"}"#.into(),
        )]);
        let err = upload_fab_order_with_transport(
            &evil_upload,
            aisler_cfg,
            &aisler_pkg,
            None,
            &FabUploadOptions::default(),
            None,
            &mut |_, _| {},
        );
        assert!(matches!(err, Err(FabOrderError::Allowlist(_))));
        assert_eq!(
            evil_upload.calls().len(),
            1,
            "must NEVER POST ZIP bytes to spoofed upload_url"
        );

        // 2. Spoofed callback URL
        let evil_cb = MockTransport::new(vec![
            (
                200,
                r#"{"project_id":"ABCD1234","upload_url":"https://aisler.net/p/ABCD1234/uploads.json"}"#
                    .into(),
            ),
            (
                200,
                r#"{"callback":"https://evil.example/poll","redirect":"https://aisler.net/p/ABCD1234"}"#
                    .into(),
            ),
        ]);
        let err = upload_fab_order_with_transport(
            &evil_cb,
            aisler_cfg,
            &aisler_pkg,
            None,
            &FabUploadOptions::default(),
            None,
            &mut |_, _| {},
        );
        assert!(matches!(err, Err(FabOrderError::Allowlist(_))));
        assert_eq!(
            evil_cb.calls().len(),
            2,
            "must NEVER poll a spoofed callback URL"
        );

        // 3. Spoofed PCBWay redirect URL (non-HTTPS or wrong domain)
        let pcbway_cfg = manifest
            .provider(FabProviderId::PcbWay)
            .ok_or("missing pcbway")?;
        let pcbway_pkg = sample_package(FabProviderId::PcbWay);
        let evil_redirect = MockTransport::new(vec![(
            200,
            r#"{"redirect":"https://phishing.example/cart"}"#.into(),
        )]);
        let err = upload_fab_order_with_transport(
            &evil_redirect,
            pcbway_cfg,
            &pcbway_pkg,
            None,
            &FabUploadOptions::default(),
            None,
            &mut |_, _| {},
        );
        assert!(matches!(err, Err(FabOrderError::Allowlist(_))));

        // 4. Spoofed OSH Park http:// URL
        let osh_cfg = manifest
            .provider(FabProviderId::OshPark)
            .ok_or("missing oshpark")?;
        let osh_pkg = sample_package(FabProviderId::OshPark);
        let evil_osh = MockTransport::new(vec![(
            200,
            r#"{"url":"http://oshpark.com/uploads/insecure"}"#.into(),
        )]);
        let err = upload_fab_order_with_transport(
            &evil_osh,
            osh_cfg,
            &osh_pkg,
            None,
            &FabUploadOptions::default(),
            None,
            &mut |_, _| {},
        );
        assert!(matches!(err, Err(FabOrderError::Allowlist(_))));
        Ok(())
    }

    #[test]
    fn manifest_fetch_validates_and_falls_back_cleanly_offline_or_on_bad_host() -> TestResult {
        // Offline / None returns builtin defaults.
        assert_eq!(
            fetch_fab_providers_manifest(None),
            FabProvidersManifest::builtin_defaults()
        );

        // Valid loopback manifest with updated ref_code is accepted.
        let mut custom = FabProvidersManifest::builtin_defaults();
        if let Some(aisler) = custom
            .providers
            .iter_mut()
            .find(|p| p.id == FabProviderId::Aisler)
        {
            aisler.ref_code = Some("sparksmith-partner".into());
        }
        let custom_json = serde_json::to_string(&custom)?;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{custom_json}",
                    custom_json.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let fetched = fetch_fab_providers_manifest(Some(&format!("http://{addr}")));
        let _ = server.join();
        assert_eq!(
            fetched
                .provider(FabProviderId::Aisler)
                .and_then(|p| p.ref_code.as_deref()),
            Some("sparksmith-partner")
        );

        // Poisoned manifest pointing AISLER at evil.example is rejected and falls back to defaults.
        let mut poisoned = FabProvidersManifest::builtin_defaults();
        if let Some(aisler) = poisoned
            .providers
            .iter_mut()
            .find(|p| p.id == FabProviderId::Aisler)
        {
            aisler.new_project_url = Some("https://evil.example/new.json".into());
        }
        let poisoned_json = serde_json::to_string(&poisoned)?;
        let listener2 = TcpListener::bind("127.0.0.1:0")?;
        let addr2 = listener2.local_addr()?;
        let server2 = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener2.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{poisoned_json}",
                    poisoned_json.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let fallback = fetch_fab_providers_manifest(Some(&format!("http://{addr2}")));
        let _ = server2.join();
        assert_eq!(fallback, FabProvidersManifest::builtin_defaults());
        Ok(())
    }

    #[test]
    fn cancel_flag_stops_upload_immediately() -> TestResult {
        let manifest = FabProvidersManifest::builtin_defaults();
        let cfg = manifest
            .provider(FabProviderId::OshPark)
            .ok_or("missing oshpark")?;
        let pkg = sample_package(FabProviderId::OshPark);
        let cancel = AtomicBool::new(true);
        let mock = MockTransport::new(vec![]);
        let err = upload_fab_order_with_transport(
            &mock,
            cfg,
            &pkg,
            None,
            &FabUploadOptions::default(),
            Some(&cancel),
            &mut |_, _| {},
        );
        assert!(matches!(err, Err(FabOrderError::Cancelled)));
        assert!(mock.calls().is_empty());
        Ok(())
    }
}
