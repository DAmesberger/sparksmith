//! 1-Click PCB fabrication ordering contract (`GET /v1/fab-providers.json`, contract 1.13).
//!
//! Single source of truth shared by Sparksmith Desktop, CLI, and `sparksmith-hub`:
//! - Built-in default provider configurations ([`FabProvidersManifest::builtin_defaults`]) so
//!   offline/local-first Desktop installs work forever without any Hub dependency.
//! - Optional runtime manifest refresh from `GET /v1/fab-providers.json` with strict HTTPS
//!   domain allowlist validation so a compromised manifest or dynamic fab callback/redirect URL
//!   cannot exfiltrate design files or redirect users to non-fab domains.
//! - Pure URL builders for AISLER new/revision uploads and public-board 1-click order links.
use crate::limits::{
    MAX_FAB_FAILURE_SUMMARIES, MAX_FAB_PROVIDERS, MAX_FINDING_MESSAGE, MAX_NAME, MAX_TITLE,
};
use crate::publish::Text;
use crate::route::percent_encode;
use crate::{Error, Result as ContractResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

/// Route path for the public fab provider manifest (`GET /v1/fab-providers.json`).
pub const FAB_PROVIDERS_MANIFEST_PATH: &str = "/v1/fab-providers.json";

/// Schema version of [`FabProvidersManifest`].
pub const FAB_PROVIDERS_SCHEMA_VERSION: u32 = 1;

const MAX_PROVIDER_URL_LEN: usize = 2048;
const MAX_REF_CODE_LEN: usize = 64;
const MIN_AISLER_PROJECT_ID_LEN: usize = 4;
const MAX_AISLER_PROJECT_ID_LEN: usize = 32;

/// Supported 1-click PCB fabrication providers.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FabProviderId {
    /// AISLER (EU / Germany).
    Aisler,
    /// PCBWay (Global).
    #[serde(rename = "pcbway")]
    PcbWay,
    /// OSH Park (US).
    #[serde(rename = "oshpark")]
    OshPark,
}

impl FabProviderId {
    /// Every supported fab provider in canonical display order.
    pub const ALL: [Self; 3] = [Self::Aisler, Self::PcbWay, Self::OshPark];

    /// Stable wire/CLI identifier (`"aisler"`, `"pcbway"`, `"oshpark"`).
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Aisler => "aisler",
            Self::PcbWay => "pcbway",
            Self::OshPark => "oshpark",
        }
    }

    /// Parse a wire/CLI identifier.
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "aisler" => Some(Self::Aisler),
            "pcbway" => Some(Self::PcbWay),
            "oshpark" => Some(Self::OshPark),
            _ => None,
        }
    }

    /// Base domains allowlisted for this provider's endpoints and redirects.
    /// Exact host match or subdomain (`*.<domain>`) over HTTPS is permitted.
    pub const fn allowed_domains(&self) -> &'static [&'static str] {
        match self {
            Self::Aisler => &["aisler.net"],
            Self::PcbWay => &["pcbway.com"],
            Self::OshPark => &["oshpark.com"],
        }
    }
}

impl fmt::Display for FabProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FabProviderId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).ok_or_else(|| format!("unknown fab provider '{s}'"))
    }
}

/// Configuration for one 1-click PCB fabrication provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FabProviderConfig {
    pub id: FabProviderId,
    /// Fabricator slug matching `RuleProfile::fabricator` (e.g. `"aisler"`, `"pcbway"`, `"oshpark"`).
    pub fabricator_id: String,
    pub name: String,
    pub region: String,
    pub supports_direct_upload: bool,
    pub supports_public_url_import: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_project_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_upload_url_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_upload_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url_import_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_code: Option<String>,
    pub enabled: bool,
}

impl FabProviderConfig {
    /// Validate provider metadata, referral code, capability consistency, and
    /// strict HTTPS domain allowlist on every URL and URL template.
    pub fn check(&self) -> Result<(), String> {
        validate_fabricator_id(&self.fabricator_id)?;
        validate_display_field("name", &self.name)?;
        validate_display_field("region", &self.region)?;

        if let Some(code) = self.ref_code.as_deref() {
            validate_ref_code(code)?;
        }

        if let Some(url) = self.new_project_url.as_deref() {
            validate_provider_url(self.id, url)?;
        }

        if let Some(template) = self.revision_upload_url_template.as_deref() {
            validate_template_authority_has_no_placeholders(template)?;
            if !template.contains("{project_id}") {
                return Err(format!(
                    "provider '{}' revision_upload_url_template must contain {{project_id}}",
                    self.id
                ));
            }
            let sample = template.replace("{project_id}", "proj1234");
            validate_provider_url(self.id, &sample)?;
        }

        if let Some(url) = self.direct_upload_url.as_deref() {
            validate_provider_url(self.id, url)?;
        }

        if let Some(template) = self.public_url_import_template.as_deref() {
            validate_template_authority_has_no_placeholders(template)?;
            if !template.contains("{url}") {
                return Err(format!(
                    "provider '{}' public_url_import_template must contain {{url}}",
                    self.id
                ));
            }
            let sample = apply_public_order_template(
                template,
                "https://hub.sparksmith.io/v1/share/maker/blinky/fab.zip",
                Some("sparksmith"),
            )?;
            validate_provider_url(self.id, &sample)?;
        }

        if self.supports_public_url_import && self.public_url_import_template.is_none() {
            return Err(format!(
                "provider '{}' supports_public_url_import requires public_url_import_template",
                self.id
            ));
        }

        if self.supports_direct_upload
            && self.direct_upload_url.is_none()
            && (self.new_project_url.is_none() || self.revision_upload_url_template.is_none())
        {
            return Err(format!(
                "provider '{}' supports_direct_upload requires direct_upload_url or new_project_url + revision_upload_url_template",
                self.id
            ));
        }

        Ok(())
    }
}

/// Pre-built 1-click fab order link for a public, non-E2EE board's `fab.zip`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PublicFabOrderLink {
    pub provider: FabProviderId,
    pub name: String,
    pub region: String,
    pub url: String,
}

impl PublicFabOrderLink {
    /// Validate link labels and strict HTTPS provider domain allowlist.
    pub fn check(&self) -> Result<(), String> {
        validate_display_field("name", &self.name)?;
        validate_display_field("region", &self.region)?;
        validate_provider_url(self.provider, &self.url)
    }
}

/// Rich per-fabricator compatibility evaluation for a public, non-E2EE board
/// revision (contract 1.16).
///
/// Carried on [`crate::project::ProjectUpload`] and [`crate::project::RevisionInfo`]
/// (single source of truth; `SharePage` exposes it via `share.revision.fab_compatibility`).
/// Strictly forbidden on E2EE and non-public revisions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FabCompatibilityEntry {
    /// Fabricator slug matching `FabProviderConfig::fabricator_id` /
    /// `RuleProfile::fabricator` (e.g. `"aisler"`, `"pcbway"`, `"oshpark"`).
    pub provider: String,
    /// Matched `RuleProfile::id` (non-empty when `compatible == true`; empty
    /// permitted only when `!compatible`, e.g. `NoMatchingProfile`).
    #[serde(default)]
    pub profile_id: String,
    /// Human-readable matched `RuleProfile::name` (non-empty when
    /// `compatible == true`; empty permitted only when `!compatible`).
    #[serde(default)]
    pub profile_name: String,
    /// Whether the board passed all blocking preflight and process checks for
    /// this fabricator's matching-layer rule profile.
    pub compatible: bool,
    /// Whether the board passed both preflight AND 5 µm geometric readback
    /// verification (`build_public_hub_fab_zip`'s `readback::check`).
    /// Always implies `compatible == true`.
    #[serde(default)]
    pub readback_verified: bool,
    /// Total count of blocking violations (`0` when `compatible == true`,
    /// `>= 1` when `compatible == false`).
    #[serde(default)]
    pub failure_count: u32,
    /// Bounded sample of human-readable blocking violation summaries (empty
    /// when `compatible == true`, `<= failure_count`, and at most
    /// [`MAX_FAB_FAILURE_SUMMARIES`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_summaries: Vec<Text<MAX_FINDING_MESSAGE>>,
}

impl FabCompatibilityEntry {
    /// Validate provider slug, profile metadata, compatibility/readback
    /// consistency, and bounded failure summaries.
    pub fn check(&self) -> ContractResult<()> {
        validate_fabricator_id(&self.provider).map_err(Error::Invalid)?;
        if self.profile_id.chars().count() > MAX_NAME {
            return Err(Error::TooLarge(format!(
                "fab_compatibility profile_id exceeds {MAX_NAME} characters"
            )));
        }
        if self.profile_id.chars().any(char::is_control) {
            return Err(Error::Invalid(
                "fab_compatibility profile_id must not contain control characters".into(),
            ));
        }
        if !self.profile_id.is_empty() && self.profile_id.trim().is_empty() {
            return Err(Error::Invalid(
                "fab_compatibility profile_id must not be whitespace-only".into(),
            ));
        }
        if self.profile_name.chars().count() > MAX_TITLE {
            return Err(Error::TooLarge(format!(
                "fab_compatibility profile_name exceeds {MAX_TITLE} characters"
            )));
        }
        if self.profile_name.chars().any(char::is_control) {
            return Err(Error::Invalid(
                "fab_compatibility profile_name must not contain control characters".into(),
            ));
        }
        if !self.profile_name.is_empty() && self.profile_name.trim().is_empty() {
            return Err(Error::Invalid(
                "fab_compatibility profile_name must not be whitespace-only".into(),
            ));
        }

        if self.compatible {
            if self.profile_id.trim().is_empty() || self.profile_name.trim().is_empty() {
                return Err(Error::Invalid(format!(
                    "compatible fab_compatibility entry for '{}' requires non-empty profile_id and profile_name",
                    self.provider
                )));
            }
            if self.failure_count != 0 {
                return Err(Error::Invalid(format!(
                    "compatible fab_compatibility entry for '{}' must have failure_count == 0",
                    self.provider
                )));
            }
            if !self.failure_summaries.is_empty() {
                return Err(Error::Invalid(format!(
                    "compatible fab_compatibility entry for '{}' must have empty failure_summaries",
                    self.provider
                )));
            }
        } else {
            if self.readback_verified {
                return Err(Error::Invalid(format!(
                    "incompatible fab_compatibility entry for '{}' cannot have readback_verified == true",
                    self.provider
                )));
            }
            if self.failure_count == 0 {
                return Err(Error::Invalid(format!(
                    "incompatible fab_compatibility entry for '{}' must have failure_count >= 1",
                    self.provider
                )));
            }
            if self.failure_summaries.len() > MAX_FAB_FAILURE_SUMMARIES {
                return Err(Error::TooLarge(format!(
                    "fab_compatibility failure_summaries exceeds {MAX_FAB_FAILURE_SUMMARIES} entries"
                )));
            }
            if self.failure_summaries.len() > self.failure_count as usize {
                return Err(Error::Invalid(format!(
                    "fab_compatibility failure_summaries count ({}) exceeds failure_count ({}) for '{}'",
                    self.failure_summaries.len(),
                    self.failure_count,
                    self.provider
                )));
            }
            for summary in &self.failure_summaries {
                if summary.as_str().trim().is_empty() {
                    return Err(Error::Invalid(
                        "fab_compatibility failure_summaries entry must not be empty".into(),
                    ));
                }
                if summary.as_str().chars().any(char::is_control) {
                    return Err(Error::Invalid(
                        "fab_compatibility failure_summaries entry must not contain control characters"
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Validate a slice of [`FabCompatibilityEntry`] rows: bounded length
/// (`<= MAX_FAB_PROVIDERS`), unique `provider` slugs, and valid per-entry invariants.
pub fn check_fab_compatibility_list(entries: &[FabCompatibilityEntry]) -> ContractResult<()> {
    if entries.len() > MAX_FAB_PROVIDERS {
        return Err(Error::TooLarge(format!(
            "fab_compatibility lists at most {MAX_FAB_PROVIDERS} providers"
        )));
    }
    let mut seen = BTreeSet::new();
    for entry in entries {
        entry.check()?;
        if !seen.insert(entry.provider.as_str()) {
            return Err(Error::Invalid(format!(
                "duplicate fab provider '{}' in fab_compatibility",
                entry.provider
            )));
        }
    }
    Ok(())
}

/// Public fab providers manifest served at `GET /v1/fab-providers.json` and
/// compiled into Desktop/CLI as offline defaults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FabProvidersManifest {
    pub schema_version: u32,
    pub providers: Vec<FabProviderConfig>,
}

impl FabProvidersManifest {
    /// Compiled-in verified defaults matching `01-fab-ordering-desktop-vs-hub.md`.
    pub fn builtin_defaults() -> Self {
        Self {
            schema_version: FAB_PROVIDERS_SCHEMA_VERSION,
            providers: vec![
                FabProviderConfig {
                    id: FabProviderId::Aisler,
                    fabricator_id: "aisler".into(),
                    name: "AISLER".into(),
                    region: "EU".into(),
                    supports_direct_upload: true,
                    supports_public_url_import: true,
                    new_project_url: Some("https://aisler.net/p/new.json".into()),
                    revision_upload_url_template: Some(
                        "https://aisler.net/p/{project_id}/uploads.json".into(),
                    ),
                    direct_upload_url: None,
                    public_url_import_template: Some(
                        "https://aisler.net/p/new?url={url}&ref={ref}".into(),
                    ),
                    ref_code: Some("sparksmith".into()),
                    enabled: true,
                },
                FabProviderConfig {
                    id: FabProviderId::PcbWay,
                    fabricator_id: "pcbway".into(),
                    name: "PCBWay".into(),
                    region: "Global".into(),
                    supports_direct_upload: true,
                    supports_public_url_import: false,
                    new_project_url: None,
                    revision_upload_url_template: None,
                    direct_upload_url: Some("https://www.pcbway.com/Common/KiCadUpFile/".into()),
                    public_url_import_template: None,
                    ref_code: Some("sparksmith".into()),
                    enabled: true,
                },
                FabProviderConfig {
                    id: FabProviderId::OshPark,
                    fabricator_id: "oshpark".into(),
                    name: "OSH Park".into(),
                    region: "US".into(),
                    supports_direct_upload: true,
                    supports_public_url_import: true,
                    new_project_url: None,
                    revision_upload_url_template: None,
                    direct_upload_url: Some("https://oshpark.com/import.json".into()),
                    public_url_import_template: Some("https://oshpark.com/import?url={url}".into()),
                    ref_code: None,
                    enabled: true,
                },
            ],
        }
    }

    /// Look up one provider configuration by [`FabProviderId`].
    pub fn provider(&self, id: FabProviderId) -> Option<&FabProviderConfig> {
        self.providers.iter().find(|p| p.id == id)
    }

    /// Validate schema version, unique provider IDs, and every provider entry.
    pub fn check(&self) -> Result<(), String> {
        if self.schema_version != FAB_PROVIDERS_SCHEMA_VERSION {
            return Err(format!(
                "unsupported fab providers schema_version {} (expected {FAB_PROVIDERS_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.providers.len() > MAX_FAB_PROVIDERS {
            return Err(format!(
                "fab providers manifest lists at most {MAX_FAB_PROVIDERS} providers"
            ));
        }
        let mut seen = BTreeSet::new();
        for provider in &self.providers {
            if !seen.insert(provider.id) {
                return Err(format!("duplicate fab provider id '{}'", provider.id));
            }
            provider.check()?;
        }
        Ok(())
    }

    /// Build 1-click public order links for every enabled provider that supports
    /// public URL import.
    pub fn public_order_links(
        &self,
        public_zip_url: &str,
    ) -> Result<Vec<PublicFabOrderLink>, String> {
        let _ = parse_https_host(public_zip_url)?;
        let mut links = Vec::new();
        for provider in &self.providers {
            if provider.enabled && provider.supports_public_url_import {
                let url = build_public_order_url(provider, public_zip_url)?;
                links.push(PublicFabOrderLink {
                    provider: provider.id,
                    name: provider.name.clone(),
                    region: provider.region.clone(),
                    url,
                });
            }
        }
        Ok(links)
    }
}

/// Validate a concrete HTTPS URL (endpoint, dynamic callback, or browser redirect)
/// against the strict domain allowlist for `id`.
///
/// Rejects `http://`, userinfo (`@`), IP literals, non-443 ports, whitespace,
/// control characters, backslashes, unescaped template braces, `..` path
/// traversal segments, and any host outside `id.allowed_domains()`.
pub fn validate_provider_url(id: FabProviderId, url: &str) -> Result<(), String> {
    if url.contains('{') || url.contains('}') {
        return Err("provider URL must not contain unescaped template braces".into());
    }
    let host = parse_https_host(url)?;
    let allowed = id.allowed_domains().iter().any(|domain| {
        host == *domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    });
    if !allowed {
        return Err(format!(
            "host '{host}' is not allowlisted for fab provider '{}'",
            id.as_str()
        ));
    }
    Ok(())
}

/// Build the AISLER "create new project" URL, appending `?ref=<ref_code>` when set.
pub fn build_aisler_new_url(cfg: &FabProviderConfig) -> Result<String, String> {
    if cfg.id != FabProviderId::Aisler {
        return Err(format!(
            "build_aisler_new_url requires provider 'aisler', got '{}'",
            cfg.id
        ));
    }
    let base = cfg
        .new_project_url
        .as_deref()
        .ok_or_else(|| "AISLER config is missing new_project_url".to_owned())?;
    validate_provider_url(cfg.id, base)?;
    let url = match cfg.ref_code.as_deref() {
        Some(code) => {
            validate_ref_code(code)?;
            let sep = if base.contains('?') { '&' } else { '?' };
            format!("{base}{sep}ref={}", percent_encode(code))
        }
        None => base.to_owned(),
    };
    validate_provider_url(cfg.id, &url)?;
    Ok(url)
}

/// Build the AISLER revision upload URL for an existing `project_id`.
///
/// Validates that `project_id` is 4..=32 ASCII alphanumeric/dash/underscore
/// characters and verifies the resulting URL against the AISLER domain allowlist.
pub fn build_aisler_revision_url(
    cfg: &FabProviderConfig,
    project_id: &str,
) -> Result<String, String> {
    if cfg.id != FabProviderId::Aisler {
        return Err(format!(
            "build_aisler_revision_url requires provider 'aisler', got '{}'",
            cfg.id
        ));
    }
    validate_aisler_project_id(project_id)?;
    let template = cfg
        .revision_upload_url_template
        .as_deref()
        .ok_or_else(|| "AISLER config is missing revision_upload_url_template".to_owned())?;
    validate_template_authority_has_no_placeholders(template)?;
    if !template.contains("{project_id}") {
        return Err("AISLER revision_upload_url_template must contain {project_id}".into());
    }
    let url = template.replace("{project_id}", project_id);
    validate_provider_url(cfg.id, &url)?;
    Ok(url)
}

/// Build a 1-click public board order URL for a provider supporting public URL import.
///
/// Validates that `public_zip_url` is a safe HTTPS URL, percent-encodes `{url}`
/// and `{ref}`, and verifies the resulting URL against the provider's allowlist.
pub fn build_public_order_url(
    cfg: &FabProviderConfig,
    public_zip_url: &str,
) -> Result<String, String> {
    if !cfg.supports_public_url_import {
        return Err(format!(
            "fab provider '{}' does not support public URL import",
            cfg.id
        ));
    }
    let _ = parse_https_host(public_zip_url)?;
    let template = cfg.public_url_import_template.as_deref().ok_or_else(|| {
        format!(
            "fab provider '{}' is missing public_url_import_template",
            cfg.id
        )
    })?;
    validate_template_authority_has_no_placeholders(template)?;
    if !template.contains("{url}") {
        return Err(format!(
            "fab provider '{}' public_url_import_template must contain {{url}}",
            cfg.id
        ));
    }
    let url = apply_public_order_template(template, public_zip_url, cfg.ref_code.as_deref())?;
    validate_provider_url(cfg.id, &url)?;
    Ok(url)
}

fn apply_public_order_template(
    template: &str,
    public_zip_url: &str,
    ref_code: Option<&str>,
) -> Result<String, String> {
    let encoded_url = percent_encode(public_zip_url);
    let with_url = template.replace("{url}", &encoded_url);
    let url = match ref_code {
        Some(code) => {
            validate_ref_code(code)?;
            with_url.replace("{ref}", &percent_encode(code))
        }
        None => with_url
            .replace("&ref={ref}", "")
            .replace("?ref={ref}&", "?")
            .replace("?ref={ref}", "")
            .replace("{ref}", ""),
    };
    Ok(url)
}

fn validate_fabricator_id(id: &str) -> Result<(), String> {
    if id.is_empty()
        || id.len() > MAX_NAME
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || id.starts_with('-')
        || id.ends_with('-')
        || id.contains("--")
    {
        return Err(format!(
            "fabricator_id '{id}' must be a non-empty lowercase ASCII slug ([a-z0-9-]+, 1..={MAX_NAME})"
        ));
    }
    Ok(())
}

fn validate_display_field(label: &str, value: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("fab provider {label} must not be empty"));
    }
    if value.chars().count() > MAX_NAME {
        return Err(format!(
            "fab provider {label} exceeds {MAX_NAME} characters"
        ));
    }
    if value.chars().any(char::is_control) {
        return Err(format!(
            "fab provider {label} must not contain control characters"
        ));
    }
    Ok(())
}

fn validate_ref_code(code: &str) -> Result<(), String> {
    if code.is_empty() || code.len() > MAX_REF_CODE_LEN {
        return Err(format!(
            "ref_code must be 1..={MAX_REF_CODE_LEN} ASCII characters"
        ));
    }
    if !code
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("ref_code may only contain ASCII alphanumeric, '-', or '_'".into());
    }
    Ok(())
}

fn validate_aisler_project_id(project_id: &str) -> Result<(), String> {
    if !(MIN_AISLER_PROJECT_ID_LEN..=MAX_AISLER_PROJECT_ID_LEN).contains(&project_id.len()) {
        return Err(format!(
            "AISLER project_id must be {MIN_AISLER_PROJECT_ID_LEN}..={MAX_AISLER_PROJECT_ID_LEN} characters"
        ));
    }
    if !project_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("AISLER project_id may only contain ASCII alphanumeric, '-', or '_'".into());
    }
    Ok(())
}

fn validate_template_authority_has_no_placeholders(template: &str) -> Result<(), String> {
    let rest = template
        .strip_prefix("https://")
        .ok_or_else(|| "URL template must start with https://".to_owned())?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.contains('{') || authority.contains('}') {
        return Err("URL template authority must not contain placeholders".into());
    }
    Ok(())
}

fn parse_https_host(url: &str) -> Result<String, String> {
    if url.is_empty() || url.len() > MAX_PROVIDER_URL_LEN {
        return Err(format!("URL must be 1..={MAX_PROVIDER_URL_LEN} bytes long"));
    }
    if !url
        .bytes()
        .all(|b| (0x21..=0x7E).contains(&b) && b != b'\\')
    {
        return Err(
            "URL must contain only printable ASCII without whitespace, control chars, or '\\'"
                .into(),
        );
    }
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| "URL must use the https:// scheme".to_owned())?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err("URL must include a non-empty host".into());
    }
    if authority.contains('@') {
        return Err("URL must not contain userinfo (@)".into());
    }
    if authority.contains('[') || authority.contains(']') {
        return Err("URL must not use an IPv6 literal host".into());
    }
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port != "443" {
                return Err("URL must not specify a non-443 port".into());
            }
            h
        }
        None => authority,
    };
    validate_dns_host(host)?;

    // Reject dot-dot path traversal segments in the path component.
    let after_authority = &rest[authority_end..];
    if let Some(path_with_rest) = after_authority.strip_prefix('/') {
        let path_end = path_with_rest
            .find(['?', '#'])
            .unwrap_or(path_with_rest.len());
        let path = &path_with_rest[..path_end];
        if path.split('/').any(|seg| seg == "..") {
            return Err("URL path must not contain '..' traversal segments".into());
        }
    }

    Ok(host.to_ascii_lowercase())
}

fn validate_dns_host(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 || !host.contains('.') {
        return Err(format!("invalid DNS host '{host}'"));
    }
    let mut last_label = "";
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("invalid DNS host '{host}'"));
        }
        let bytes = label.as_bytes();
        if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
            return Err(format!("invalid DNS host '{host}'"));
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return Err(format!("invalid DNS host '{host}'"));
        }
        last_label = label;
    }
    // Reject IPv4 literals (and invalid numeric TLDs per RFC 3986 / WHATWG).
    if last_label.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("IP address host '{host}' is not allowed"));
    }
    Ok(())
}
