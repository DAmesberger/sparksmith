//! Per-user settings (S3): library sources, favourites and recents. Stored
//! as `settings.json` in the user config directory, never in a project.
//! Favourites and recents are keyed by `EntryKey::Library` (library id and
//! source lineage), never by path or name. A project lineage id names a
//! different item in every project, so per-user settings never hold
//! `EntryKey::Project`: a project copy of a library item is remembered by
//! its origin, and a project-only item only for the open project.
use crate::library_folder::{pretty, read_bounded};
use crate::persistence::atomic_write;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use sparksmith_core::catalog::EntryKey;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The settings file's format; any other version is refused.
pub const SETTINGS_FORMAT: u32 = 1;
pub const SETTINGS_FILE: &str = "settings.json";
/// Configured sources.
pub const MAX_SOURCES: usize = 64;
/// Favourites kept.
pub const MAX_FAVOURITES: usize = 256;
/// Recents kept, most recent first.
pub const MAX_RECENT: usize = 32;
/// Recent part files kept (the part-file chooser), most recent first.
pub const MAX_RECENT_PART_FILES: usize = 8;
/// Recent project files kept (File › Open Recent), most recent first: 10,
/// the default length of macOS's own Recent Items list.
pub const MAX_RECENT_PROJECTS: usize = 10;
/// Projects whose production folder is kept, most recent first.
pub const MAX_PRODUCTION_FOLDERS: usize = 32;
/// Bytes of the settings file.
pub const MAX_SETTINGS_BYTES: usize = 1024 * 1024;
/// The widest panel width kept, in points.
pub const MAX_PANEL_WIDTH: f32 = 4096.0;
/// Bytes of one configured path.
pub const MAX_PATH: usize = 4096;
/// Overrides the config directory (tests, sandboxes).
pub const CONFIG_VAR: &str = "SPARKSMITH_CONFIG_DIR";
/// Overrides the cache directory (tests, sandboxes).
pub const CACHE_VAR: &str = "SPARKSMITH_CACHE_DIR";
/// Overrides the recovery directory (tests, sandboxes).
pub const RECOVERY_VAR: &str = "SPARKSMITH_RECOVERY_DIR";
/// Overrides the data directory (tests, sandboxes).
pub const DATA_VAR: &str = "SPARKSMITH_DATA_DIR";
/// The per-user folder name (config, cache, Linux state): the product's
/// short name.
const APP_DIR: &str = sparksmith_core::product::SHORT_NAME;
/// The recovery folder's parent on macOS and Windows: the product name.
const APP_NAME: &str = sparksmith_core::product::NAME;

/// Online registries configured.
pub const MAX_REGISTRIES: usize = 4;
/// Bytes of a registry URL.
pub const MAX_REGISTRY_URL: usize = 256;
/// The registry URL Settings › Libraries offers: the hosted production
/// registry. A registry on this machine (development) is set there as the
/// URL, never shipped as the default.
pub const DEFAULT_REGISTRY_URL: &str = "https://hub.sparksmith.io";
/// Optional environment override for the Sparksmith Hub base URL (local
/// staging / automated test harnesses, e.g. `http://127.0.0.1:8080`).
pub const HUB_URL_ENV: &str = "SPARKSMITH_HUB_URL";
/// Optional environment flag disabling online registry connections
/// (`SPARKSMITH_OFFLINE=1` / `true` / `yes` / `on`).
pub const OFFLINE_ENV: &str = "SPARKSMITH_OFFLINE";
/// Subdirectory under the user data directory for the default writable local
/// library (`<data_dir>/local-library`).
pub const DEFAULT_LOCAL_LIBRARY_DIR: &str = "local-library";
/// Display name of the auto-provisioned default writable local library.
pub const DEFAULT_LOCAL_LIBRARY_NAME: &str = "My Local Library";

/// Validated `SPARKSMITH_HUB_URL` override when set outside unit tests.
pub fn hub_url_override() -> Option<String> {
    #[cfg(not(test))]
    if let Ok(raw) = std::env::var(HUB_URL_ENV) {
        let trimmed = raw.trim().trim_end_matches('/');
        if !trimmed.is_empty() && check_registry_url(trimmed).is_ok() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

/// Whether `SPARKSMITH_OFFLINE` disables online registry access.
pub fn is_offline_env() -> bool {
    is_offline_from_vars(|name| std::env::var_os(name))
}

/// [`is_offline_env`] over any variable lookup (tests).
pub fn is_offline_from_vars(var: impl Fn(&str) -> Option<OsString>) -> bool {
    var(OFFLINE_ENV)
        .and_then(|v| v.into_string().ok())
        .is_some_and(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

/// Effective online registry setting: `SPARKSMITH_HUB_URL` override when set,
/// else the first configured registry in `settings.registries`, else the
/// hosted production Hub ([`DEFAULT_REGISTRY_URL`]) enabled by default.
pub fn effective_registry_setting(settings: &UserSettings) -> RegistrySetting {
    if let Some(url) = hub_url_override() {
        return RegistrySetting { url, enabled: true };
    }
    settings
        .registries
        .first()
        .cloned()
        .unwrap_or_else(|| RegistrySetting {
            url: DEFAULT_REGISTRY_URL.to_owned(),
            enabled: true,
        })
}

/// Effective Hub registry base URL: honors `SPARKSMITH_HUB_URL` when set to a
/// valid registry URL, else `configured` (falling back to [`DEFAULT_REGISTRY_URL`]).
pub fn effective_registry_url(configured: &str) -> String {
    if let Some(env_url) = hub_url_override() {
        return env_url;
    }
    let trimmed = configured.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        DEFAULT_REGISTRY_URL.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// One online parts registry (part-search §6, registry R0 §10), searched
/// after every local source. Off unless the person turns it on.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegistrySetting {
    /// `http://` or `https://`, host and optional port, no path.
    pub url: String,
    pub enabled: bool,
}

impl RegistrySetting {
    /// The URL's shape: a scheme, a host, an optional port and nothing
    /// else, within [`MAX_REGISTRY_URL`].
    pub fn check(&self) -> Result<()> {
        check_registry_url(&self.url)
    }
}

/// [`RegistrySetting::check`] of a typed URL.
pub fn check_registry_url(url: &str) -> Result<()> {
    let bad = |why: &str| Err(Error::Invalid(format!("registry URL {url}: {why}")));
    if url.len() > MAX_REGISTRY_URL {
        return bad("too long");
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return bad("it starts with http:// or https://");
    };
    let host = rest.trim_end_matches('/');
    if host.is_empty() || host.contains(['/', '?', '#', '@', ' ']) {
        return bad("give the host and an optional port only, as hub.sparksmith.io");
    }
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
    {
        return bad("the host has a character a host name cannot have");
    }
    crate::registry_mirror::host_key(url).map(|_| ())
}

/// One configured library folder.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceSetting {
    pub path: PathBuf,
    /// Turned off sources stay listed with the reason "turned off".
    pub enabled: bool,
    /// Whether `library.promote` may write to it.
    pub writable: bool,
    /// The manifest's name when the folder was last read, so a source
    /// whose folder went missing is still listed by its library name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserSettings {
    pub format: u32,
    pub sources: Vec<SourceSetting>,
    pub favourites: Vec<EntryKey>,
    /// Most recent first.
    pub recent: Vec<EntryKey>,
    /// The Browser's width in points, as last dragged; `None` for the
    /// default. The app clamps it to what the window fits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_width: Option<f32>,
    /// The user's keymap and the key-reveal overlays.
    #[serde(default, skip_serializing_if = "KeyboardSettings::is_default")]
    pub keyboard: KeyboardSettings,
    /// Part files opened in the part-file chooser, most recent first:
    /// absolute paths, at most [`MAX_RECENT_PART_FILES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_files: Vec<PathBuf>,
    /// The app's waivers of pre-flight findings need a reason (off by
    /// default: a reason is optional).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_waiver_reason: bool,
    /// The folder each project's production files were last written to,
    /// by project file, most recent first: a machine's own paths, so kept
    /// per user and never in the (portable) project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub production_folders: Vec<ProductionFolder>,
    /// Project files last opened or saved (File › Open Recent), most recent
    /// first: absolute paths, at most [`MAX_RECENT_PROJECTS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<PathBuf>,
    /// The fab profile library id a new board starts with when none is
    /// chosen (Settings); `None`: the shipped default
    /// (`defaults/new-project.json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_rule_profile: Option<String>,
    /// How far routed impedance may stray from a net class's target, in
    /// percent, when the class states no tolerance (Settings › Rules);
    /// `None`: the shipped value ([`SettingsDefaults`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impedance_tolerance: Option<f64>,
    /// Which kinds the Layout and 3D selection may take (the selection
    /// filter), as last set; every kind by default.
    #[serde(default, skip_serializing_if = "SelectionFilter::is_default")]
    pub selection_filter: SelectionFilter,
    /// Row density, reduced motion and saved list filters.
    #[serde(default, skip_serializing_if = "ListSettings::is_default")]
    pub lists: ListSettings,
    /// The main window as last left; `None`: the default frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowState>,
    /// Learned routing prior for SparkRoute (Settings › Routing): off by
    /// default; a machine's own model folder, so kept per user.
    #[serde(default, skip_serializing_if = "RoutingPriorSetting::is_default")]
    pub routing_prior: RoutingPriorSetting,
    /// Online parts registries (Settings › Libraries); none by default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registries: Vec<RegistrySetting>,
    /// The update check (Settings › Updates): whether it runs by itself, and
    /// what it remembers.
    #[serde(default, skip_serializing_if = "UpdateSettings::is_default")]
    pub updates: UpdateSettings,
    /// Interface preferences (Settings › Interface): theme and linked-design auto-reload.
    #[serde(default, skip_serializing_if = "InterfaceSettings::is_default")]
    pub interface: InterfaceSettings,
    /// 3D studio viewport display preferences (Settings › Interface, 3D toolbar).
    #[serde(default, skip_serializing_if = "Viewport3dSettings::is_default")]
    pub viewport_3d: Viewport3dSettings,
    /// Local library preferences (Settings › Libraries): auto-saving designed
    /// parts and tracking whether the default `"My Local Library"` was dismissed.
    #[serde(default, skip_serializing_if = "LibrarySettings::is_default")]
    pub library: LibrarySettings,
}

fn default_true() -> bool {
    true
}

/// Local library preferences (Settings › Libraries).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LibrarySettings {
    /// Automatically promote newly designed custom / device-specific parts
    /// into the default writable local library (`"My Local Library"`).
    #[serde(default = "default_true")]
    pub auto_save_designed_parts: bool,
    /// Set when the user explicitly removes the auto-provisioned
    /// `"My Local Library"` source so it is not recreated on the next launch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default_local_library_dismissed: bool,
}

impl Default for LibrarySettings {
    fn default() -> Self {
        Self {
            auto_save_designed_parts: true,
            default_local_library_dismissed: false,
        }
    }
}

impl LibrarySettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// In-app UI theme preference (Settings › Interface).
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// Interface preferences (Settings › Interface).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct InterfaceSettings {
    /// Watch linked `.solidcraft` files on disk and reload geometry changes automatically.
    pub auto_reload_linked_design: bool,
    /// In-app UI theme preference (`system`, `light`, or `dark`).
    pub theme: ThemePreference,
}

impl Default for InterfaceSettings {
    fn default() -> Self {
        Self {
            auto_reload_linked_design: true,
            theme: ThemePreference::System,
        }
    }
}

impl InterfaceSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Default 3D studio viewport backdrop slug (`StudioBackdrop::StudioLight`).
pub const DEFAULT_VIEWPORT_3D_BACKDROP: &str = "studio_light";
/// Default 3D studio viewport IBL preset slug (`StudioPreset::MacroTent`).
pub const DEFAULT_VIEWPORT_3D_STUDIO_PRESET: &str = "macro_tent";
/// Bytes of a 3D viewport setting slug.
pub const MAX_VIEWPORT_3D_SLUG: usize = 64;

/// Persisted 3D studio viewport display preferences (Settings › Interface, 3D toolbar).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct Viewport3dSettings {
    /// Backdrop slug (`dark_cad`, `studio_light`, `studio_dark`).
    pub backdrop: String,
    /// Studio IBL lighting preset slug (`macro_tent`, `contrast`, `product`, `soft`).
    pub studio_preset: String,
}

impl Default for Viewport3dSettings {
    fn default() -> Self {
        Self {
            backdrop: DEFAULT_VIEWPORT_3D_BACKDROP.to_owned(),
            studio_preset: DEFAULT_VIEWPORT_3D_STUDIO_PRESET.to_owned(),
        }
    }
}

impl Viewport3dSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn check(&self) -> Result<()> {
        let valid_slug = |s: &str| {
            !s.is_empty()
                && s.len() <= MAX_VIEWPORT_3D_SLUG
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        };
        if !valid_slug(&self.backdrop) || !valid_slug(&self.studio_preset) {
            return Err(Error::Invalid(format!(
                "3D viewport slugs must be non-empty snake_case of at most {MAX_VIEWPORT_3D_SLUG} bytes"
            )));
        }
        Ok(())
    }
}

/// The update check's setting and bookkeeping (`sparksmith-update`'s
/// `Memo`, field for field). Times are Unix seconds.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields, default)]
pub struct UpdateSettings {
    /// Check for updates automatically: at each start and once a day (on
    /// by default).
    pub automatic: bool,
    pub last_check: f64,
    pub next_check: f64,
    pub rate_limited_until: f64,
    /// The version the person skipped.
    pub skipped: String,
    pub remind_after: f64,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            automatic: true,
            last_check: 0.0,
            next_check: 0.0,
            rate_limited_until: 0.0,
            skipped: String::new(),
            remind_after: 0.0,
        }
    }
}

/// Bytes of a skipped version.
pub const MAX_SKIPPED_VERSION: usize = 64;

impl UpdateSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn check(&self) -> Result<()> {
        let times = [
            self.last_check,
            self.next_check,
            self.rate_limited_until,
            self.remind_after,
        ];
        if times.iter().any(|t| !t.is_finite() || *t < 0.0) {
            return Err(Error::Invalid(
                "the update check's times must be finite and not negative".into(),
            ));
        }
        if self.skipped.len() > MAX_SKIPPED_VERSION
            || !self
                .skipped
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
        {
            return Err(Error::Invalid(format!(
                "the skipped version must be a version of at most {MAX_SKIPPED_VERSION} bytes"
            )));
        }
        Ok(())
    }
}

/// Saved list filters kept.
pub const MAX_SAVED_FILTERS: usize = 64;
/// Bytes of a saved filter's list name.
pub const MAX_FILTER_LIST: usize = 64;
/// Bytes of a saved filter's query: the catalog query's own bound.
pub const MAX_FILTER_QUERY: usize = sparksmith_core::catalog::MAX_QUERY;

/// How tall list rows are.
#[derive(
    Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ListDensity {
    #[default]
    Compact,
    /// Six points taller rows.
    Comfortable,
}

/// One saved filter of one list: a query the list's filter bar offers
/// as a named chip.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SavedFilter {
    /// The list's stable name (`pcb.parts`, `issues`).
    pub list: String,
    pub query: String,
}

/// The lists' settings (Settings › Lists).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListSettings {
    #[serde(default)]
    pub density: ListDensity,
    /// `None` follows the system's Reduce motion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduced_motion: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub saved_filters: Vec<SavedFilter>,
    /// The Browser lists components flat, not grouped by category
    /// (Settings › Browser; grouped by default).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flat_components: bool,
}

impl ListSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Bounds and duplicates.
    pub fn check(&self) -> Result<()> {
        if self.saved_filters.len() > MAX_SAVED_FILTERS {
            return Err(Error::Invalid(format!(
                "at most {MAX_SAVED_FILTERS} saved filters"
            )));
        }
        let mut seen = BTreeSet::new();
        for f in &self.saved_filters {
            let fits = |t: &str, max: usize| {
                !t.trim().is_empty() && t.len() <= max && !t.chars().any(char::is_control)
            };
            if !fits(&f.list, MAX_FILTER_LIST) || !fits(&f.query, MAX_FILTER_QUERY) {
                return Err(Error::Invalid(format!(
                    "a saved filter needs a list name of at most {MAX_FILTER_LIST} bytes and a \
                     query of at most {MAX_FILTER_QUERY}, printable"
                )));
            }
            if !seen.insert((&f.list, &f.query)) {
                return Err(Error::Invalid(format!(
                    "the saved filter ‘{}’ of {} is listed twice",
                    f.query, f.list
                )));
            }
        }
        Ok(())
    }

    /// Save `query` for `list`, at the end; refused past the bound. Saving
    /// one already saved changes nothing.
    pub fn save_filter(&mut self, list: &str, query: &str) -> Result<()> {
        let query = query.trim();
        if self
            .saved_filters
            .iter()
            .any(|f| f.list == list && f.query == query)
        {
            return Ok(());
        }
        let mut next = self.clone();
        next.saved_filters.push(SavedFilter {
            list: list.to_owned(),
            query: query.to_owned(),
        });
        next.check()?;
        *self = next;
        Ok(())
    }

    pub fn remove_filter(&mut self, list: &str, query: &str) {
        self.saved_filters
            .retain(|f| !(f.list == list && f.query == query));
    }
}

/// The board selection filter: whether a click, the rectangle and ⌘A may
/// take parts (with their pads), tracks, vias, fills and blocks. A file
/// naming any other kind is refused; one without blocks takes them.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectionFilter {
    pub parts: bool,
    pub tracks: bool,
    pub vias: bool,
    pub fills: bool,
    #[serde(default = "taken")]
    pub blocks: bool,
}

fn taken() -> bool {
    true
}

impl Default for SelectionFilter {
    fn default() -> Self {
        Self {
            parts: true,
            tracks: true,
            vias: true,
            fills: true,
            blocks: true,
        }
    }
}

impl SelectionFilter {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// Largest window coordinate or size kept, in points.
pub const MAX_WINDOW_POINTS: f32 = 65_536.0;

/// The main window as it was last left, restored on the next launch: full
/// screen, maximized, or its frame. The frame is the window's last one out
/// of full screen and maximized, so leaving either returns to it.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowState {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fullscreen: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub maximized: bool,
    /// The outer top-left corner on the desktop, in points, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<[f32; 2]>,
    /// The inner (content) size in points.
    pub size: [f32; 2],
}

impl WindowState {
    /// Finite, positive sizes and coordinates within [`MAX_WINDOW_POINTS`].
    pub fn check(&self) -> Result<()> {
        let within = |v: f32| v.is_finite() && v.abs() <= MAX_WINDOW_POINTS;
        let size = self.size.iter().all(|v| within(*v) && *v > 0.0);
        let position = self.position.is_none_or(|p| p.iter().all(|v| within(*v)));
        if size && position {
            Ok(())
        } else {
            Err(Error::Invalid(format!(
                "the window's size must be positive and its size and position at most {MAX_WINDOW_POINTS} points"
            )))
        }
    }
}

/// Where one project's production files go.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProductionFolder {
    /// The project file, absolute.
    pub project: PathBuf,
    /// The folder that holds its output folder, absolute.
    pub folder: PathBuf,
}

fn default_prior_strength() -> f32 {
    1.0
}

fn is_default_prior_strength(v: &f32) -> bool {
    (*v - 1.0).abs() < 1e-6
}

/// The learned routing prior (GPU) for SparkRoute.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RoutingPriorSetting {
    /// Use the prior when a model is installed (`Auto`); off otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
    /// The model folder; `None`: `$SPARKROUTE_PRIOR_DIR`, else
    /// `~/.config/sparksmith/models/routing-prior`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    /// Prior guidance strength (`0.0..=1.0`, default `1.0`).
    #[serde(
        default = "default_prior_strength",
        skip_serializing_if = "is_default_prior_strength"
    )]
    pub strength: f32,
}

impl Default for RoutingPriorSetting {
    fn default() -> Self {
        Self {
            enabled: false,
            folder: None,
            strength: default_prior_strength(),
        }
    }
}

impl RoutingPriorSetting {
    pub fn is_default(&self) -> bool {
        !self.enabled && self.folder.is_none() && is_default_prior_strength(&self.strength)
    }
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            format: SETTINGS_FORMAT,
            sources: Vec::new(),
            favourites: Vec::new(),
            recent: Vec::new(),
            browser_width: None,
            keyboard: KeyboardSettings::default(),
            part_files: Vec::new(),
            require_waiver_reason: false,
            production_folders: Vec::new(),
            projects: Vec::new(),
            default_rule_profile: None,
            impedance_tolerance: None,
            selection_filter: SelectionFilter::default(),
            lists: ListSettings::default(),
            window: None,
            routing_prior: RoutingPriorSetting::default(),
            registries: Vec::new(),
            updates: UpdateSettings::default(),
            interface: InterfaceSettings::default(),
            viewport_3d: Viewport3dSettings::default(),
            library: LibrarySettings::default(),
        }
    }
}

/// The keymap's own format, inside the settings and in an exported keymap
/// file; any other version is refused.
pub const KEYMAP_FORMAT: u32 = 1;
/// Changed keys kept.
pub const MAX_BINDINGS: usize = 1024;
/// Bytes of a command id or a chord name.
pub const MAX_BINDING_TEXT: usize = 128;
/// The hold-⌘ reveal's delay range, in milliseconds.
pub const HOLD_MS_RANGE: std::ops::RangeInclusive<u32> = 150..=3000;
/// The hold-⌘ reveal's default delay.
pub const HOLD_MS_DEFAULT: u32 = 500;

/// One changed key: the command's registry id and its chord as
/// Solidcraft's keymap names it (`Ctrl+Shift+S`), or `None` for no key.
/// Whether the id and chord mean something is the app's to say: an entry
/// it cannot apply is reported and kept, never dropped.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyBinding {
    pub command: String,
    pub chord: Option<String>,
}

/// Hold ⌘ to show key badges; tap ⌥ for key tips.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevealSettings {
    pub hold_badges: bool,
    pub hold_ms: u32,
    pub key_tips: bool,
}

impl Default for RevealSettings {
    fn default() -> Self {
        Self {
            hold_badges: true,
            hold_ms: HOLD_MS_DEFAULT,
            key_tips: true,
        }
    }
}

/// The keymap the user changed and the reveal overlays' settings.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyboardSettings {
    pub format: u32,
    /// Only the changed commands, in id order.
    #[serde(default)]
    pub bindings: Vec<KeyBinding>,
    #[serde(default)]
    pub reveal: RevealSettings,
}

impl Default for KeyboardSettings {
    fn default() -> Self {
        Self {
            format: KEYMAP_FORMAT,
            bindings: Vec::new(),
            reveal: RevealSettings::default(),
        }
    }
}

impl KeyboardSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The format, bounds and shape of every entry: printable text of at
    /// most [`MAX_BINDING_TEXT`] bytes, each command once.
    pub fn check(&self) -> Result<()> {
        if self.format != KEYMAP_FORMAT {
            return Err(Error::Document(sparksmith_core::Error::Unsupported(
                format!("unsupported keymap format {}", self.format),
            )));
        }
        if self.bindings.len() > MAX_BINDINGS {
            return Err(Error::TooLarge(format!(
                "at most {MAX_BINDINGS} changed keys"
            )));
        }
        if !HOLD_MS_RANGE.contains(&self.reveal.hold_ms) {
            return Err(Error::Invalid(format!(
                "the key reveal delay must be {} to {} ms",
                HOLD_MS_RANGE.start(),
                HOLD_MS_RANGE.end()
            )));
        }
        let text = |t: &str| {
            !t.is_empty() && t.len() <= MAX_BINDING_TEXT && !t.chars().any(char::is_control)
        };
        let mut seen = BTreeSet::new();
        for binding in &self.bindings {
            if !text(&binding.command) || binding.chord.as_deref().is_some_and(|c| !text(c)) {
                return Err(Error::Invalid(format!(
                    "a changed key has a blank, overlong or non-printable command or key: {}",
                    binding.command.chars().take(40).collect::<String>()
                )));
            }
            if !seen.insert(binding.command.as_str()) {
                return Err(Error::Invalid(format!(
                    "the key of {} is set twice",
                    binding.command
                )));
            }
        }
        Ok(())
    }
}

/// An exported keymap file: the changed keys alone.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KeymapFile {
    pub format: u32,
    pub bindings: Vec<KeyBinding>,
}

/// Read an exported keymap; its format and bounds are checked as in the
/// settings.
pub fn read_keymap(path: &Path) -> Result<Vec<KeyBinding>> {
    let file: KeymapFile = serde_json::from_slice(&read_bounded(path, MAX_SETTINGS_BYTES)?)?;
    KeyboardSettings {
        format: file.format,
        bindings: file.bindings.clone(),
        reveal: RevealSettings::default(),
    }
    .check()?;
    Ok(file.bindings)
}

/// Check and atomically write an exported keymap.
pub fn write_keymap(path: &Path, bindings: &[KeyBinding]) -> Result<()> {
    let file = KeymapFile {
        format: KEYMAP_FORMAT,
        bindings: bindings.to_vec(),
    };
    KeyboardSettings {
        format: file.format,
        bindings: file.bindings.clone(),
        reveal: RevealSettings::default(),
    }
    .check()?;
    atomic_write(path, &pretty(&file)?)
}

/// Where per-user files live: `SPARKSMITH_CONFIG_DIR` / `SPARKSMITH_CACHE_DIR`
/// when set (tests, sandboxes), else the platform's config and cache
/// directories under the product's short name (`sparksmith`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserDirs {
    pub config: PathBuf,
    pub cache: PathBuf,
}

impl UserDirs {
    /// `SPARKSMITH_CONFIG_DIR` / `SPARKSMITH_CACHE_DIR` when set, else the
    /// platform directories under the product's short name.
    pub fn from_env() -> Result<Self> {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// [`UserDirs::from_env`] over any variable lookup (tests). Every
    /// directory must be absolute.
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let set = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let pick = |variable: &str, kind: &str| -> Result<PathBuf> {
            let path = set(variable)
                .or_else(|| platform_dir(&var, kind, APP_DIR))
                .ok_or_else(|| {
                    Error::Invalid(format!(
                        "no {kind} directory: set {variable} or the platform's home directory"
                    ))
                })?;
            if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
                return Err(Error::Invalid(format!(
                    "the {kind} directory {} must be an absolute path of at most {MAX_PATH} bytes",
                    path.display()
                )));
            }
            Ok(path)
        };
        Ok(Self {
            config: pick(CONFIG_VAR, "config")?,
            cache: pick(CACHE_VAR, "cache")?,
        })
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config.join(SETTINGS_FILE)
    }

    /// The plugin approvals (`crate::plugin_approvals`), beside the
    /// settings.
    pub fn approvals_path(&self) -> PathBuf {
        self.config.join(crate::plugin_approvals::APPROVALS_FILE)
    }

    /// Default writable `"My Local Library"` folder (`<data_dir>/local-library`),
    /// falling back to `<config>/local-library` when the platform data directory
    /// cannot be resolved.
    pub fn default_local_library_dir(&self) -> PathBuf {
        Self::data_from_env()
            .unwrap_or_else(|_| self.config.clone())
            .join(DEFAULT_LOCAL_LIBRARY_DIR)
    }

    /// [`Self::default_local_library_dir`] over any variable lookup (tests).
    pub fn default_local_library_dir_from_vars(
        &self,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> PathBuf {
        Self::data_from_vars(var)
            .unwrap_or_else(|_| self.config.clone())
            .join(DEFAULT_LOCAL_LIBRARY_DIR)
    }

    /// Where the app keeps what it writes for the person and that is
    /// neither a setting nor a cache (the assistant's plugin runs, whose
    /// records hold model replies): `SPARKSMITH_DATA_DIR` when set, else
    /// the platform's data folder (`$XDG_DATA_HOME/sparksmith` or
    /// `~/.local/share/sparksmith`, `~/Library/Application Support/sparksmith`,
    /// `%LOCALAPPDATA%\sparksmith\data`). Never inside a project.
    pub fn data_from_env() -> Result<PathBuf> {
        Self::data_from_vars(|name| std::env::var_os(name))
    }

    /// [`UserDirs::data_from_env`] over any variable lookup (tests).
    pub fn data_from_vars(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
        let set = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let path = set(DATA_VAR)
            .or_else(|| platform_dir(&var, "data", APP_DIR))
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "no data directory: set {DATA_VAR} or the platform's home directory"
                ))
            })?;
        if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
            return Err(Error::Invalid(format!(
                "the data directory {} must be an absolute path of at most {MAX_PATH} bytes",
                path.display()
            )));
        }
        Ok(path)
    }

    /// Where crash-recovery snapshots live: `SPARKSMITH_RECOVERY_DIR` when
    /// set, else the platform's state directory (`~/Library/Application
    /// Support/Sparksmith/Recovery`, `%LOCALAPPDATA%\Sparksmith\Recovery`,
    /// `$XDG_STATE_HOME/sparksmith/recovery` or `~/.local/state/sparksmith/recovery`).
    /// Never a temporary or the current directory: without an absolute home
    /// this is an error, and the caller says recovery is unavailable.
    pub fn recovery_from_env() -> Result<PathBuf> {
        Self::recovery_from_vars(|name| std::env::var_os(name))
    }

    /// [`UserDirs::recovery_from_env`] over any variable lookup (tests).
    pub fn recovery_from_vars(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
        let set = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let path = set(RECOVERY_VAR).or_else(|| recovery_dir(&var, APP_NAME, APP_DIR));
        let path = path.ok_or_else(|| {
            Error::Invalid(format!(
                "no recovery directory: set {RECOVERY_VAR} or the platform's home directory"
            ))
        })?;
        if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
            return Err(Error::Invalid(format!(
                "the recovery directory {} must be an absolute path of at most {MAX_PATH} bytes",
                path.display()
            )));
        }
        Ok(path)
    }
}

/// The platform's config or cache folder named `app_dir`; `None` without
/// the home or platform variables it is built from.
fn platform_dir(
    var: &impl Fn(&str) -> Option<OsString>,
    kind: &str,
    app_dir: &str,
) -> Option<PathBuf> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = set("HOME");
    if cfg!(target_os = "macos") {
        let base = home.as_ref()?.join("Library");
        Some(match kind {
            "config" | "data" => base.join("Application Support").join(app_dir),
            _ => base.join("Caches").join(app_dir),
        })
    } else if cfg!(windows) {
        Some(match kind {
            "config" => set("APPDATA")?.join(app_dir),
            "data" => set("LOCALAPPDATA")?.join(app_dir).join("data"),
            _ => set("LOCALAPPDATA")?.join(app_dir).join("cache"),
        })
    } else {
        Some(match kind {
            "config" => set("XDG_CONFIG_HOME")
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(".config")))?
                .join(app_dir),
            "data" => set("XDG_DATA_HOME")
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(".local/share")))?
                .join(app_dir),
            _ => set("XDG_CACHE_HOME")
                .filter(|p| p.is_absolute())
                .or_else(|| home.as_ref().map(|h| h.join(".cache")))?
                .join(app_dir),
        })
    }
}

/// The platform's recovery folder for an app called `name` (`short` on
/// Linux); `None` without an absolute home or platform variable.
fn recovery_dir(
    var: &impl Fn(&str) -> Option<OsString>,
    name: &str,
    short: &str,
) -> Option<PathBuf> {
    let set = |v: &str| var(v).filter(|v| !v.is_empty()).map(PathBuf::from);
    let absolute = |p: PathBuf| Some(p).filter(|p| p.is_absolute());
    let home = || absolute(set("HOME")?);
    if cfg!(target_os = "macos") {
        Some(
            home()?
                .join("Library/Application Support")
                .join(name)
                .join("Recovery"),
        )
    } else if cfg!(windows) {
        Some(absolute(set("LOCALAPPDATA")?)?.join(name).join("Recovery"))
    } else {
        let state = set("XDG_STATE_HOME")
            .and_then(absolute)
            .or_else(|| Some(home()?.join(".local/state")))?;
        Some(state.join(short).join("recovery"))
    }
}

impl UserSettings {
    /// Put `key` first among the recents, dropping an older mention and
    /// the oldest beyond [`MAX_RECENT`].
    pub fn remember_recent(&mut self, key: EntryKey) {
        self.recent.retain(|k| *k != key);
        self.recent.insert(0, key);
        self.recent.truncate(MAX_RECENT);
    }

    /// Put the part file `path` first among the recent part files, dropping
    /// an older mention and the oldest beyond [`MAX_RECENT_PART_FILES`]. A
    /// path the settings would refuse (relative or overlong) is not kept.
    pub fn remember_part_file(&mut self, path: PathBuf) {
        if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
            return;
        }
        self.part_files.retain(|p| *p != path);
        self.part_files.insert(0, path);
        self.part_files.truncate(MAX_RECENT_PART_FILES);
    }

    /// Put the project file `path` first among the recent projects,
    /// dropping an older mention and the oldest beyond
    /// [`MAX_RECENT_PROJECTS`]. A path the settings would refuse (relative or
    /// overlong) is not kept.
    pub fn remember_project(&mut self, path: PathBuf) {
        if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
            return;
        }
        self.projects.retain(|p| *p != path);
        self.projects.insert(0, path);
        self.projects.truncate(MAX_RECENT_PROJECTS);
    }

    /// The production folder last chosen for the project file `project`.
    pub fn production_folder(&self, project: &Path) -> Option<&Path> {
        self.production_folders
            .iter()
            .find(|p| p.project == project)
            .map(|p| p.folder.as_path())
    }

    /// Keep `folder` as the production folder of the project file
    /// `project`, first, dropping the oldest beyond
    /// [`MAX_PRODUCTION_FOLDERS`]. Paths the settings would refuse
    /// (relative or overlong) are not kept.
    pub fn remember_production_folder(&mut self, project: PathBuf, folder: PathBuf) {
        let kept = |p: &Path| p.is_absolute() && p.as_os_str().len() <= MAX_PATH;
        if !kept(&project) || !kept(&folder) {
            return;
        }
        self.production_folders.retain(|p| p.project != project);
        self.production_folders
            .insert(0, ProductionFolder { project, folder });
        self.production_folders.truncate(MAX_PRODUCTION_FOLDERS);
    }

    /// Add or remove a favourite; returns whether it is now a favourite.
    /// Adding beyond [`MAX_FAVOURITES`] is refused.
    pub fn toggle_favourite(&mut self, key: EntryKey) -> Result<bool> {
        if let Some(at) = self.favourites.iter().position(|k| *k == key) {
            self.favourites.remove(at);
            return Ok(false);
        }
        if self.favourites.len() >= MAX_FAVOURITES {
            return Err(Error::TooLarge(format!(
                "at most {MAX_FAVOURITES} favourites"
            )));
        }
        self.favourites.push(key);
        Ok(true)
    }

    /// Bounds, path shapes and duplicates.
    pub fn check(&self) -> Result<()> {
        if self.format != SETTINGS_FORMAT {
            return Err(Error::Document(sparksmith_core::Error::Unsupported(
                format!("unsupported settings format {}", self.format),
            )));
        }
        if self.sources.len() > MAX_SOURCES
            || self.favourites.len() > MAX_FAVOURITES
            || self.recent.len() > MAX_RECENT
        {
            return Err(Error::TooLarge(
                "too many sources, favourites or recents".into(),
            ));
        }
        if self
            .browser_width
            .is_some_and(|w| !w.is_finite() || w <= 0.0 || w > MAX_PANEL_WIDTH)
        {
            return Err(Error::Invalid(format!(
                "the Browser width must be a positive number of at most {MAX_PANEL_WIDTH} points"
            )));
        }
        self.keyboard.check()?;
        if self.registries.len() > MAX_REGISTRIES {
            return Err(Error::TooLarge(format!(
                "at most {MAX_REGISTRIES} online registries"
            )));
        }
        for registry in &self.registries {
            registry.check()?;
        }
        if self.part_files.len() > MAX_RECENT_PART_FILES {
            return Err(Error::TooLarge(format!(
                "at most {MAX_RECENT_PART_FILES} recent part files"
            )));
        }
        for path in &self.part_files {
            if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
                return Err(Error::Invalid(format!(
                    "recent part file {} must be an absolute path of at most {MAX_PATH} bytes",
                    path.display()
                )));
            }
        }
        if self.part_files.iter().collect::<BTreeSet<_>>().len() != self.part_files.len() {
            return Err(Error::Invalid("a recent part file is listed twice".into()));
        }
        if self.projects.len() > MAX_RECENT_PROJECTS {
            return Err(Error::TooLarge(format!(
                "at most {MAX_RECENT_PROJECTS} recent projects"
            )));
        }
        for path in &self.projects {
            if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
                return Err(Error::Invalid(format!(
                    "recent project {} must be an absolute path of at most {MAX_PATH} bytes",
                    path.display()
                )));
            }
        }
        if self.projects.iter().collect::<BTreeSet<_>>().len() != self.projects.len() {
            return Err(Error::Invalid("a recent project is listed twice".into()));
        }
        if self
            .default_rule_profile
            .as_deref()
            .is_some_and(|id| !crate::rule_profiles::valid_id(id))
        {
            return Err(Error::Invalid(
                "the default fab profile must be a profile library id".into(),
            ));
        }
        sparksmith_core::layout::CheckSettings {
            impedance_tolerance: self.impedance_tolerance,
        }
        .check()?;
        if self.production_folders.len() > MAX_PRODUCTION_FOLDERS {
            return Err(Error::TooLarge(format!(
                "at most {MAX_PRODUCTION_FOLDERS} production folders"
            )));
        }
        for p in &self.production_folders {
            for path in [&p.project, &p.folder] {
                if !path.is_absolute() || path.as_os_str().len() > MAX_PATH {
                    return Err(Error::Invalid(format!(
                        "production folder path {} must be absolute and at most {MAX_PATH} bytes",
                        path.display()
                    )));
                }
            }
        }
        let projects: BTreeSet<_> = self.production_folders.iter().map(|p| &p.project).collect();
        if projects.len() != self.production_folders.len() {
            return Err(Error::Invalid(
                "a project's production folder is listed twice".into(),
            ));
        }
        let mut paths = BTreeSet::new();
        for source in &self.sources {
            if !source.path.is_absolute() || source.path.as_os_str().len() > MAX_PATH {
                return Err(Error::Invalid(format!(
                    "library source {} must be an absolute path of at most {MAX_PATH} bytes",
                    source.path.display()
                )));
            }
            if source
                .name
                .as_deref()
                .is_some_and(|n| !sparksmith_core::ids::printable(n))
            {
                return Err(Error::Invalid(format!(
                    "library source {} has a blank, overlong or non-printable name",
                    source.path.display()
                )));
            }
            if !paths.insert(&source.path) {
                return Err(Error::Invalid(format!(
                    "library source {} is listed twice",
                    source.path.display()
                )));
            }
        }
        if self
            .favourites
            .iter()
            .chain(&self.recent)
            .any(|k| matches!(k, EntryKey::Project { .. }))
        {
            return Err(Error::Invalid(
                "favourites and recents name library items; a project lineage id means something else in every project".into(),
            ));
        }
        let unique = |keys: &[EntryKey]| keys.iter().collect::<BTreeSet<_>>().len() == keys.len();
        if !unique(&self.favourites) || !unique(&self.recent) {
            return Err(Error::Invalid(
                "a favourite or recent entry is listed twice".into(),
            ));
        }
        if let Some(window) = &self.window {
            window.check()?;
        }
        self.updates.check()?;
        self.viewport_3d.check()?;
        self.lists.check()
    }
}

/// Read settings; only a file that is not there is the defaults. A file
/// that cannot be checked or read (a permission error, a bad byte, an
/// unsupported format, out-of-bounds content) is refused, so no caller
/// mistakes it for "no settings" and saves defaults over it.
pub fn read_settings(path: &Path) -> Result<UserSettings> {
    if !path.try_exists()? {
        return Ok(UserSettings::default());
    }
    let settings: UserSettings = serde_json::from_slice(&read_bounded(path, MAX_SETTINGS_BYTES)?)?;
    settings.check()?;
    Ok(settings)
}

/// Check and atomically replace the settings file.
pub fn write_settings(path: &Path, settings: &UserSettings) -> Result<()> {
    settings.check()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write(path, &pretty(settings)?)
}

/// The shipped Settings defaults file in the `defaults/` shelf.
pub const DEFAULTS_FILE: &str = "settings.json";
/// Bytes of the shipped Settings defaults file.
const MAX_DEFAULTS_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultsFile {
    format: u32,
    /// A note for people reading the file.
    #[serde(default, rename = "about")]
    _about: String,
    impedance_tolerance_pct: f64,
    /// Where each value comes from, for people reading the file.
    #[serde(default, rename = "sources")]
    _sources: serde_json::Map<String, serde_json::Value>,
}

/// The values Settings start with until the user sets their own, read
/// from the shipped library (`defaults/settings.json`): the code assumes
/// none of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SettingsDefaults {
    /// Impedance tolerance, percent, for a class that states none.
    pub impedance_tolerance: f64,
}

impl SettingsDefaults {
    /// Load the defaults from `shipped`; a missing, broken or
    /// out-of-bounds file is an error naming it.
    pub fn load(shipped: &crate::shipped::ShippedLibrary) -> Result<Self> {
        use crate::shipped::Shelf;
        let path = shipped.shelf(Shelf::Defaults).join(DEFAULTS_FILE);
        let invalid =
            |e: &dyn std::fmt::Display| Error::Invalid(format!("{}: {e}", path.display()));
        let bytes = shipped
            .read(Shelf::Defaults, DEFAULTS_FILE, MAX_DEFAULTS_BYTES)
            .map_err(|e| invalid(&e))?;
        let file: DefaultsFile = serde_json::from_slice(&bytes).map_err(|e| invalid(&e))?;
        if file.format != SETTINGS_FORMAT {
            return Err(Error::Document(sparksmith_core::Error::Unsupported(
                format!("{}: unsupported format {}", path.display(), file.format),
            )));
        }
        let defaults = Self {
            impedance_tolerance: file.impedance_tolerance_pct,
        };
        sparksmith_core::layout::CheckSettings {
            impedance_tolerance: Some(defaults.impedance_tolerance),
        }
        .check()
        .map_err(|e| invalid(&e))?;
        Ok(defaults)
    }

    /// [`Self::load`] from the located shipped library, once per process.
    pub fn shipped() -> Result<Self> {
        static LOADED: std::sync::OnceLock<std::result::Result<SettingsDefaults, String>> =
            std::sync::OnceLock::new();
        LOADED
            .get_or_init(|| {
                crate::shipped::ShippedLibrary::locate()
                    .and_then(|library| Self::load(&library))
                    .map_err(|e| e.to_string())
            })
            .clone()
            .map_err(Error::Invalid)
    }
}

impl UserSettings {
    /// The impedance tolerance the checks use: the user's own, else the
    /// shipped default.
    pub fn impedance_tolerance_or(&self, defaults: &SettingsDefaults) -> f64 {
        self.impedance_tolerance
            .unwrap_or(defaults.impedance_tolerance)
    }

    /// What the engine's checks take from these settings
    /// ([`sparksmith_core::Engine::set_check_settings`]), the unset values
    /// from the shipped defaults.
    pub fn check_settings(
        &self,
        defaults: &SettingsDefaults,
    ) -> sparksmith_core::layout::CheckSettings {
        sparksmith_core::layout::CheckSettings {
            impedance_tolerance: Some(self.impedance_tolerance_or(defaults)),
        }
    }
}

impl UserSettings {
    /// Set up `engine` as these settings ask, as every host does it (the
    /// desktop, CLI and MCP sessions): whether a waiver needs a reason, and
    /// what its checks take ([`Self::check_settings`]). The waiver setting
    /// is applied first, so it holds even when `defaults` cannot be read.
    pub fn configure(
        &self,
        engine: &mut sparksmith_core::Engine,
        defaults: impl FnOnce() -> Result<SettingsDefaults>,
    ) -> Result<()> {
        engine.require_waiver_reason(self.require_waiver_reason);
        engine.set_check_settings(self.check_settings(&defaults()?))?;
        Ok(())
    }
}

/// [`UserSettings::configure`] with the user's settings file and the
/// located shipped library, as every headless host (CLI, MCP) sets up its
/// engine. An unreadable settings file or a missing defaults file is an
/// error naming it.
pub fn configure_from_env(engine: &mut sparksmith_core::Engine) -> Result<()> {
    read_settings(&UserDirs::from_env()?.settings_path())?
        .configure(engine, SettingsDefaults::shipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::ids::{DefinitionId, LibraryId, SourceLineageId};

    /// `path` made absolute on this platform: Windows needs a drive, so
    /// `/work` becomes `C:/work` there.
    fn abs(path: &str) -> String {
        if cfg!(windows) {
            format!("C:{path}")
        } else {
            path.to_owned()
        }
    }

    /// Density, reduced motion and saved filters round-trip; saved filters
    /// are bounded, printable and unique, and saving one twice keeps one.
    #[test]
    fn list_settings_round_trip_and_bound_saved_filters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        let mut settings = UserSettings::default();
        settings.lists.density = ListDensity::Comfortable;
        settings.lists.reduced_motion = Some(true);
        settings
            .lists
            .save_filter("pcb.parts", "side:bottom pkg:0603")?;
        settings
            .lists
            .save_filter("pcb.parts", "side:bottom pkg:0603")?;
        settings.lists.save_filter("issues", "clearance")?;
        assert_eq!(settings.lists.saved_filters.len(), 2);
        write_settings(&path, &settings)?;
        assert_eq!(read_settings(&path)?, settings);
        settings.lists.remove_filter("issues", "clearance");
        assert_eq!(settings.lists.saved_filters.len(), 1);
        for (list, query) in [("", "x"), ("pcb.parts", " "), ("pcb.parts", "a\u{7}")] {
            let mut bad = settings.lists.clone();
            assert!(bad.save_filter(list, query).is_err(), "{list:?} {query:?}");
            assert_eq!(bad, settings.lists, "a refused save changes nothing");
        }
        let long = "x".repeat(MAX_FILTER_QUERY + 1);
        assert!(
            settings
                .lists
                .clone()
                .save_filter("pcb.parts", &long)
                .is_err()
        );
        let mut full = ListSettings::default();
        for i in 0..MAX_SAVED_FILTERS {
            full.save_filter("pcb.parts", &format!("x>{i}"))?;
        }
        assert!(full.save_filter("pcb.parts", "y>1").is_err());
        Ok(())
    }

    /// E2E run 11, finding 7: the window's state (full screen, maximized,
    /// its frame) round-trips; a size or position out of bounds is refused.
    #[test]
    fn the_window_state_round_trips_and_is_bounded() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        let settings = UserSettings {
            window: Some(WindowState {
                fullscreen: true,
                maximized: false,
                position: Some([-1200.0, 40.0]),
                size: [1380.0, 900.0],
            }),
            ..UserSettings::default()
        };
        write_settings(&path, &settings)?;
        assert_eq!(read_settings(&path)?, settings);
        for (position, size) in [
            (None, [0.0, 900.0]),
            (None, [f32::NAN, 900.0]),
            (Some([MAX_WINDOW_POINTS * 2.0, 0.0]), [800.0, 600.0]),
        ] {
            let bad = UserSettings {
                window: Some(WindowState {
                    fullscreen: false,
                    maximized: false,
                    position,
                    size,
                }),
                ..UserSettings::default()
            };
            assert!(bad.check().is_err(), "{position:?} {size:?}");
        }
        Ok(())
    }

    #[test]
    fn the_shipped_default_registry_is_the_production_one() -> Result<()> {
        assert_eq!(DEFAULT_REGISTRY_URL, "https://hub.sparksmith.io");
        check_registry_url(DEFAULT_REGISTRY_URL)
    }

    #[test]
    fn registries_are_off_by_default_round_trip_and_refuse_bad_urls() -> Result<()> {
        assert!(UserSettings::default().registries.is_empty());
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        let settings = UserSettings {
            registries: vec![RegistrySetting {
                url: DEFAULT_REGISTRY_URL.into(),
                enabled: true,
            }],
            ..UserSettings::default()
        };
        write_settings(&path, &settings)?;
        assert_eq!(read_settings(&path)?, settings);
        for url in [
            "hub.sparksmith.io",
            "http://",
            "http://host/path",
            "http://user@host",
            "ftp://hub.sparksmith.io",
        ] {
            assert!(check_registry_url(url).is_err(), "{url}");
        }
        for url in ["https://hub.sparksmith.io", "http://127.0.0.1:8787/"] {
            check_registry_url(url)?;
        }
        Ok(())
    }

    #[test]
    fn settings_round_trip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cfg").join(SETTINGS_FILE);
        assert_eq!(read_settings(&path)?, UserSettings::default());
        let settings = UserSettings {
            sources: vec![SourceSetting {
                path: abs("/libs/team").into(),
                enabled: true,
                writable: false,
                name: Some("Team".into()),
            }],
            favourites: vec![EntryKey::Library {
                library: LibraryId(1),
                lineage: SourceLineageId(2),
            }],
            recent: vec![EntryKey::Library {
                library: LibraryId(1),
                lineage: SourceLineageId(3),
            }],
            browser_width: Some(312.5),
            part_files: vec![abs("/parts/nut.solidcraft").into()],
            require_waiver_reason: true,
            ..UserSettings::default()
        };
        write_settings(&path, &settings)?;
        assert_eq!(read_settings(&path)?, settings);
        // Recent part files: absolute, unique, at most eight.
        let mut parts = settings.clone();
        for i in 0..12 {
            parts.remember_part_file(abs(&format!("/parts/p{i}.solidcraft")).into());
        }
        parts.remember_part_file("relative.solidcraft".into());
        parts.remember_part_file(abs("/parts/p5.solidcraft").into());
        assert_eq!(parts.part_files.len(), MAX_RECENT_PART_FILES);
        assert_eq!(
            parts.part_files[0],
            PathBuf::from(abs("/parts/p5.solidcraft"))
        );
        parts.check()?;
        let mut twice = parts.clone();
        twice.part_files[1] = twice.part_files[0].clone();
        assert!(twice.check().is_err(), "duplicate part file");
        // A width that is not a positive, bounded number is refused.
        for width in [f32::NAN, f32::INFINITY, 0.0, -1.0, MAX_PANEL_WIDTH + 1.0] {
            let mut wide = settings.clone();
            wide.browser_width = Some(width);
            assert!(write_settings(&path, &wide).is_err(), "{width}");
        }
        // Project lineage ids are per project: never kept per user.
        let mut project = settings.clone();
        project.recent.push(EntryKey::Project {
            lineage: DefinitionId(3),
        });
        assert!(write_settings(&path, &project).is_err());
        assert_eq!(
            read_settings(&path)?,
            settings,
            "the refused write changed nothing"
        );
        Ok(())
    }

    /// The selection filter round-trips, a default one is not written, and
    /// a file naming a kind the filter does not have is refused.
    #[test]
    fn the_selection_filter_round_trips_and_refuses_unknown_kinds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        let settings = UserSettings {
            selection_filter: SelectionFilter {
                tracks: false,
                fills: false,
                ..SelectionFilter::default()
            },
            ..UserSettings::default()
        };
        write_settings(&path, &settings)?;
        assert_eq!(read_settings(&path)?, settings);
        write_settings(&path, &UserSettings::default())?;
        assert!(!std::fs::read_to_string(&path)?.contains("selection_filter"));
        std::fs::write(
            &path,
            r#"{"format":1,"sources":[],"favourites":[],"recent":[],
            "selection_filter":{"parts":true,"tracks":true,"vias":true,"fills":true,"pads":false}}"#,
        )?;
        assert!(read_settings(&path).is_err(), "an unknown kind");
        Ok(())
    }

    /// The keymap round-trips with entries the app cannot apply (they are
    /// its to report); a bad shape, a bad format or a duplicate is refused
    /// and the file is left as it was. An exported keymap reads back.
    #[test]
    fn keyboard_settings_round_trip_and_refuse_bad_shapes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        let binding = |command: &str, chord: Option<&str>| KeyBinding {
            command: command.into(),
            chord: chord.map(str::to_owned),
        };
        let settings = UserSettings {
            keyboard: KeyboardSettings {
                bindings: vec![
                    binding("pcb.route", Some("R")),
                    binding("route.width-next", None),
                    binding("no.such.command", Some("Ctrl+Nope")),
                ],
                reveal: RevealSettings {
                    hold_badges: false,
                    hold_ms: 800,
                    key_tips: true,
                },
                ..KeyboardSettings::default()
            },
            ..UserSettings::default()
        };
        write_settings(&path, &settings)?;
        assert_eq!(read_settings(&path)?, settings);
        for bad in [
            binding("pcb.route", Some("")),
            binding("", Some("R")),
            binding("pcb.route", Some("R\u{7}")),
            binding(&"x".repeat(MAX_BINDING_TEXT + 1), None),
        ] {
            let mut wrong = settings.clone();
            wrong.keyboard.bindings.push(bad);
            assert!(write_settings(&path, &wrong).is_err());
        }
        let mut twice = settings.clone();
        twice
            .keyboard
            .bindings
            .push(binding("pcb.route", Some("X")));
        assert!(write_settings(&path, &twice).is_err(), "set twice");
        let mut slow = settings.clone();
        slow.keyboard.reveal.hold_ms = 10;
        assert!(write_settings(&path, &slow).is_err(), "delay out of range");
        let mut future = settings.clone();
        future.keyboard.format = 2;
        assert!(write_settings(&path, &future).is_err(), "keymap format");
        assert_eq!(read_settings(&path)?, settings, "refusals changed nothing");
        // Defaults are not written at all.
        write_settings(&path, &UserSettings::default())?;
        assert!(!std::fs::read_to_string(&path)?.contains("keyboard"));
        // Export and import.
        let file = dir.path().join("keys.json");
        write_keymap(&file, &settings.keyboard.bindings)?;
        assert_eq!(read_keymap(&file)?, settings.keyboard.bindings);
        std::fs::write(&file, "{\"format\":9,\"bindings\":[]}")?;
        assert!(read_keymap(&file).is_err());
        Ok(())
    }

    fn vars<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn user_dirs_honour_overrides_and_refuse_relative_paths() -> Result<()> {
        let (config, cache, c) = (abs("/sandbox/config"), abs("/sandbox/cache"), abs("/c"));
        let (appdata, local) = (abs("/appdata"), abs("/local"));
        let dirs = UserDirs::from_vars(vars(&[
            (CONFIG_VAR, &config),
            (CACHE_VAR, &cache),
            ("HOME", "/home/someone"),
        ]))?;
        assert_eq!(dirs.config, PathBuf::from(&config));
        assert_eq!(dirs.cache, PathBuf::from(&cache));
        assert_eq!(
            dirs.settings_path(),
            PathBuf::from(&config).join("settings.json")
        );
        assert!(UserDirs::from_vars(vars(&[(CONFIG_VAR, "relative"), (CACHE_VAR, &c)])).is_err());

        let platform = UserDirs::from_vars(vars(&[
            ("HOME", "/home/someone"),
            ("APPDATA", &appdata),
            ("LOCALAPPDATA", &local),
        ]))?;
        if cfg!(target_os = "macos") {
            assert_eq!(
                platform.config,
                PathBuf::from("/home/someone/Library/Application Support/sparksmith")
            );
            assert_eq!(
                platform.cache,
                PathBuf::from("/home/someone/Library/Caches/sparksmith")
            );
        } else if cfg!(unix) {
            assert_eq!(
                platform.config,
                PathBuf::from("/home/someone/.config/sparksmith")
            );
            assert_eq!(
                platform.cache,
                PathBuf::from("/home/someone/.cache/sparksmith")
            );
        } else if cfg!(windows) {
            assert_eq!(platform.config, PathBuf::from(&appdata).join("sparksmith"));
            assert_eq!(
                platform.cache,
                PathBuf::from(&local).join("sparksmith").join("cache")
            );
        }
        if !cfg!(windows) {
            assert!(
                UserDirs::from_vars(vars(&[])).is_err(),
                "no home, no override"
            );
        }
        Ok(())
    }

    #[test]
    fn recents_and_favourites_are_bounded_sets() -> Result<()> {
        let key = |n: u128| EntryKey::Library {
            library: LibraryId(1),
            lineage: SourceLineageId(n),
        };
        let mut settings = UserSettings::default();
        for n in 0..40 {
            settings.remember_recent(key(n));
        }
        settings.remember_recent(key(20));
        assert_eq!(settings.recent.len(), MAX_RECENT);
        assert_eq!(settings.recent.first(), Some(&key(20)));
        assert_eq!(settings.recent.get(1), Some(&key(39)));
        assert_eq!(settings.recent.iter().filter(|k| **k == key(20)).count(), 1);

        assert!(settings.toggle_favourite(key(5))?);
        assert!(!settings.toggle_favourite(key(5))?);
        assert!(settings.favourites.is_empty());
        for n in 0..MAX_FAVOURITES as u128 {
            settings.toggle_favourite(key(n))?;
        }
        assert!(settings.toggle_favourite(key(9999)).is_err());
        settings.check()
    }

    /// Run 3, finding 16: a project's production folder is kept per user
    /// by project file, survives a write and read, and stays bounded.
    #[test]
    fn production_folders_are_kept_per_project_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        let board = PathBuf::from(abs("/work/board.sparksmith"));
        let mut settings = UserSettings::default();
        settings.remember_production_folder(board.clone(), abs("/work/out").into());
        settings.remember_production_folder(board.clone(), abs("/work/fab").into());
        settings.remember_production_folder("relative.sparksmith".into(), abs("/x").into());
        settings.remember_production_folder(abs("/work/other.sparksmith").into(), "x".into());
        assert_eq!(settings.production_folders.len(), 1, "one per project");
        write_settings(&path, &settings)?;
        let read = read_settings(&path)?;
        assert_eq!(
            read.production_folder(&board),
            Some(Path::new(&abs("/work/fab")))
        );
        assert_eq!(
            read.production_folder(Path::new(&abs("/work/x.sparksmith"))),
            None
        );
        for n in 0..40 {
            settings.remember_production_folder(
                PathBuf::from(abs(&format!("/p/{n}.sparksmith"))),
                PathBuf::from(abs("/out")),
            );
        }
        assert_eq!(settings.production_folders.len(), MAX_PRODUCTION_FOLDERS);
        assert_eq!(settings.production_folder(&board), None, "oldest dropped");
        settings.check()?;
        settings.production_folders.pop();
        settings.production_folders.push(ProductionFolder {
            project: "relative".into(),
            folder: abs("/out").into(),
        });
        assert!(settings.check().is_err());
        Ok(())
    }

    /// Night finding N7: recent projects are newest first, each once,
    /// bounded, absolute, and survive a write and read.
    #[test]
    fn recent_projects_are_ordered_unique_and_persist() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        let mut settings = UserSettings::default();
        let project = |i: usize| PathBuf::from(abs(&format!("/work/p{i}.sparksmith")));
        for i in 0..12 {
            settings.remember_project(project(i));
        }
        settings.remember_project("relative.sparksmith".into());
        settings.remember_project(project(5));
        assert_eq!(settings.projects.len(), MAX_RECENT_PROJECTS);
        assert_eq!(settings.projects[0], project(5));
        assert_eq!(settings.projects[1], project(11));
        let p5 = project(5);
        assert_eq!(settings.projects.iter().filter(|p| **p == p5).count(), 1);
        assert!(!settings.projects.contains(&project(0)));
        write_settings(&path, &settings)?;
        assert_eq!(read_settings(&path)?, settings);
        let mut twice = settings.clone();
        twice.projects[1] = twice.projects[0].clone();
        assert!(write_settings(&path, &twice).is_err(), "duplicate");
        let mut relative = settings.clone();
        relative.projects[0] = "relative.sparksmith".into();
        assert!(write_settings(&path, &relative).is_err(), "relative");
        assert_eq!(read_settings(&path)?, settings, "refusals changed nothing");
        Ok(())
    }

    #[test]
    fn bad_settings_are_refused_never_rewritten() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);
        std::fs::write(
            &path,
            "{\"format\":2,\"sources\":[],\"favourites\":[],\"recent\":[]}",
        )?;
        assert_eq!(
            read_settings(&path).map(|_| ()).map_err(|e| e.code()),
            Err("unsupported")
        );
        std::fs::write(&path, "{\"format\":1")?;
        assert!(read_settings(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path)?, "{\"format\":1");

        let source = |p: &str| SourceSetting {
            path: p.into(),
            enabled: true,
            writable: true,
            name: None,
        };
        let mut settings = UserSettings {
            sources: vec![source(&abs("/libs/a")), source(&abs("/libs/a"))],
            ..UserSettings::default()
        };
        assert!(
            write_settings(&path, &settings).is_err(),
            "duplicate source"
        );
        settings.sources = vec![source("libs/relative")];
        assert!(write_settings(&path, &settings).is_err(), "relative source");
        settings.sources = vec![source(&abs("/libs/a"))];
        settings.recent = vec![
            EntryKey::Library {
                library: LibraryId(1),
                lineage: SourceLineageId(1),
            };
            2
        ];
        assert!(
            write_settings(&path, &settings).is_err(),
            "duplicate recent"
        );
        settings.recent.truncate(1);
        write_settings(&path, &settings)?;
        let text = std::fs::read_to_string(&path)?;
        assert!(text.ends_with('\n'));
        assert_eq!(read_settings(&path)?, settings);
        Ok(())
    }

    /// A settings file that exists but cannot be checked (its folder
    /// refuses access) is an error, never "no settings": defaults read
    /// from it would be saved over the user's keymap and sources.
    #[cfg(unix)]
    #[test]
    fn an_inaccessible_settings_file_is_not_read_as_defaults() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config");
        std::fs::create_dir(&config)?;
        let path = config.join(SETTINGS_FILE);
        let settings = UserSettings {
            browser_width: Some(300.0),
            ..UserSettings::default()
        };
        write_settings(&path, &settings)?;
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000))?;
        // A privileged user is not refused; there is nothing to test then.
        let refused = std::fs::metadata(&path).is_err();
        let read = read_settings(&path);
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700))?;
        if refused {
            assert!(read.is_err(), "read as {read:?}");
        }
        assert_eq!(read_settings(&path)?, settings);
        Ok(())
    }

    /// The recovery folder is explicit: the override or the platform's
    /// state folder under an absolute home, never a temporary or relative
    /// folder; without one it is an error the app reports.
    #[test]
    fn the_recovery_directory_is_explicit_or_an_error() -> Result<()> {
        let (r, local) = (abs("/r"), abs("/local"));
        assert_eq!(
            UserDirs::recovery_from_vars(vars(&[(RECOVERY_VAR, &r), ("HOME", "/h")]))?,
            PathBuf::from(&r)
        );
        assert!(UserDirs::recovery_from_vars(vars(&[(RECOVERY_VAR, "rel")])).is_err());
        assert!(UserDirs::recovery_from_vars(vars(&[])).is_err());
        assert!(UserDirs::recovery_from_vars(vars(&[("HOME", "relative")])).is_err());
        if cfg!(target_os = "macos") {
            assert_eq!(
                UserDirs::recovery_from_vars(vars(&[("HOME", "/h")]))?,
                PathBuf::from("/h/Library/Application Support/Sparksmith/Recovery")
            );
        } else if cfg!(windows) {
            assert_eq!(
                UserDirs::recovery_from_vars(vars(&[("LOCALAPPDATA", &local)]))?,
                PathBuf::from(&local).join("Sparksmith").join("Recovery")
            );
            assert!(UserDirs::recovery_from_vars(vars(&[("LOCALAPPDATA", "rel")])).is_err());
        } else {
            assert_eq!(
                UserDirs::recovery_from_vars(vars(&[("HOME", "/h")]))?,
                PathBuf::from("/h/.local/state/sparksmith/recovery")
            );
            assert_eq!(
                UserDirs::recovery_from_vars(vars(&[("HOME", "/h"), ("XDG_STATE_HOME", "s")]))?,
                PathBuf::from("/h/.local/state/sparksmith/recovery"),
                "a relative XDG_STATE_HOME is ignored"
            );
        }
        Ok(())
    }

    /// The data folder is the override or the platform's data folder,
    /// never relative; without a home it is an error.
    #[test]
    fn the_data_directory_is_the_override_or_the_platforms() -> Result<()> {
        let (d, local) = (abs("/d"), abs("/local"));
        assert_eq!(
            UserDirs::data_from_vars(vars(&[(DATA_VAR, &d), ("HOME", "/h")]))?,
            PathBuf::from(&d)
        );
        assert!(UserDirs::data_from_vars(vars(&[(DATA_VAR, "rel")])).is_err());
        assert!(UserDirs::data_from_vars(vars(&[])).is_err());
        if cfg!(target_os = "macos") {
            assert_eq!(
                UserDirs::data_from_vars(vars(&[("HOME", "/h")]))?,
                PathBuf::from("/h/Library/Application Support/sparksmith")
            );
        } else if cfg!(windows) {
            assert_eq!(
                UserDirs::data_from_vars(vars(&[("LOCALAPPDATA", &local)]))?,
                PathBuf::from(&local).join("sparksmith").join("data")
            );
        } else {
            assert_eq!(
                UserDirs::data_from_vars(vars(&[("HOME", "/h")]))?,
                PathBuf::from("/h/.local/share/sparksmith")
            );
            assert_eq!(
                UserDirs::data_from_vars(vars(&[("HOME", "/h"), ("XDG_DATA_HOME", &d)]))?,
                PathBuf::from(&d).join("sparksmith")
            );
        }
        let _ = local;
        Ok(())
    }

    /// The impedance tolerance is the user's own, else the shipped
    /// default; a value out of bounds is refused, and a missing defaults
    /// file is an error naming it.
    #[test]
    fn the_impedance_tolerance_is_the_users_else_the_shipped_default() -> Result<()> {
        let shipped = SettingsDefaults::load(&crate::shipped::ShippedLibrary::locate()?)?;
        let mut settings = UserSettings::default();
        assert_eq!(
            settings.check_settings(&shipped).impedance_tolerance,
            Some(shipped.impedance_tolerance)
        );
        settings.impedance_tolerance = Some(7.5);
        settings.check()?;
        assert_eq!(
            settings.check_settings(&shipped).impedance_tolerance,
            Some(7.5)
        );
        let json = serde_json::to_string(&settings)?;
        let read: UserSettings = serde_json::from_str(&json)?;
        assert_eq!(read.impedance_tolerance, Some(7.5));
        settings.impedance_tolerance = Some(0.0);
        assert!(settings.check().is_err());

        let temp = tempfile::tempdir()?;
        let root = temp.path().join("library");
        std::fs::create_dir_all(root.join("defaults"))?;
        std::fs::write(root.join(crate::shipped::MARKER), "{\"format\":1}")?;
        let library = crate::shipped::ShippedLibrary::at(&root)?;
        let missing = SettingsDefaults::load(&library).map_err(|e| e.to_string());
        assert!(
            missing.as_ref().is_err_and(|e| e.contains(DEFAULTS_FILE)),
            "{missing:?}"
        );
        std::fs::write(
            root.join("defaults").join(DEFAULTS_FILE),
            r#"{"format":1,"impedance_tolerance_pct":90}"#,
        )?;
        let out_of_bounds = SettingsDefaults::load(&library).map_err(|e| e.to_string());
        assert!(
            out_of_bounds
                .as_ref()
                .is_err_and(|e| e.contains(DEFAULTS_FILE)),
            "{out_of_bounds:?}"
        );
        Ok(())
    }

    #[test]
    fn interface_and_viewport_3d_settings_round_trip_and_omit_defaults() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);

        // Defaults match desktop expectations and are omitted when writing default UserSettings.
        let defaults = UserSettings::default();
        assert!(defaults.interface.auto_reload_linked_design);
        assert_eq!(defaults.interface.theme, ThemePreference::System);
        assert_eq!(defaults.viewport_3d.backdrop, DEFAULT_VIEWPORT_3D_BACKDROP);
        assert_eq!(
            defaults.viewport_3d.studio_preset,
            DEFAULT_VIEWPORT_3D_STUDIO_PRESET
        );
        assert!(defaults.interface.is_default());
        assert!(defaults.viewport_3d.is_default());
        write_settings(&path, &defaults)?;
        let raw_default = std::fs::read_to_string(&path)?;
        assert!(!raw_default.contains("interface"), "{raw_default}");
        assert!(!raw_default.contains("viewport_3d"), "{raw_default}");

        // Non-default values round-trip cleanly through settings.json.
        let custom = UserSettings {
            interface: InterfaceSettings {
                auto_reload_linked_design: false,
                theme: ThemePreference::Light,
            },
            viewport_3d: Viewport3dSettings {
                backdrop: "dark_cad".to_owned(),
                studio_preset: "contrast".to_owned(),
            },
            ..UserSettings::default()
        };
        write_settings(&path, &custom)?;
        assert_eq!(read_settings(&path)?, custom);

        // Partial objects apply per-struct defaults while rejecting unknown fields.
        std::fs::write(
            &path,
            r#"{"format":1,"sources":[],"favourites":[],"recent":[],
            "interface":{"theme":"dark"},"viewport_3d":{"backdrop":"studio_dark"}}"#,
        )?;
        let partial = read_settings(&path)?;
        assert!(partial.interface.auto_reload_linked_design);
        assert_eq!(partial.interface.theme, ThemePreference::Dark);
        assert_eq!(partial.viewport_3d.backdrop, "studio_dark");
        assert_eq!(
            partial.viewport_3d.studio_preset,
            DEFAULT_VIEWPORT_3D_STUDIO_PRESET
        );

        std::fs::write(
            &path,
            r#"{"format":1,"sources":[],"favourites":[],"recent":[],
            "interface":{"theme":"light","extra":true}}"#,
        )?;
        assert!(read_settings(&path).is_err(), "unknown interface field");

        std::fs::write(
            &path,
            r#"{"format":1,"sources":[],"favourites":[],"recent":[],
            "viewport_3d":{"backdrop":"studio_light","extra":"x"}}"#,
        )?;
        assert!(read_settings(&path).is_err(), "unknown viewport_3d field");

        // Invalid viewport_3d slugs are refused by check().
        for bad in [
            Viewport3dSettings {
                backdrop: String::new(),
                studio_preset: "macro_tent".to_owned(),
            },
            Viewport3dSettings {
                backdrop: "StudioLight".to_owned(),
                studio_preset: "macro_tent".to_owned(),
            },
            Viewport3dSettings {
                backdrop: "a".repeat(MAX_VIEWPORT_3D_SLUG + 1),
                studio_preset: "macro_tent".to_owned(),
            },
        ] {
            let settings = UserSettings {
                viewport_3d: bad,
                ..UserSettings::default()
            };
            assert!(settings.check().is_err());
        }
        Ok(())
    }

    #[test]
    fn library_settings_defaults_round_trip_and_default_local_library_dir() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(SETTINGS_FILE);

        // Default values omit the `library` key when serialized.
        let defaults = UserSettings::default();
        assert!(defaults.library.auto_save_designed_parts);
        assert!(!defaults.library.default_local_library_dismissed);
        write_settings(&path, &defaults)?;
        let raw_default = std::fs::read_to_string(&path)?;
        assert!(!raw_default.contains("\"library\""), "{raw_default}");

        // Non-default values round-trip cleanly.
        let custom = UserSettings {
            library: LibrarySettings {
                auto_save_designed_parts: false,
                default_local_library_dismissed: true,
            },
            ..UserSettings::default()
        };
        write_settings(&path, &custom)?;
        assert_eq!(read_settings(&path)?, custom);

        // Partial object applies `auto_save_designed_parts: true` by default.
        std::fs::write(
            &path,
            r#"{"format":1,"sources":[],"favourites":[],"recent":[],
            "library":{"default_local_library_dismissed":true}}"#,
        )?;
        let partial = read_settings(&path)?;
        assert!(partial.library.auto_save_designed_parts);
        assert!(partial.library.default_local_library_dismissed);

        // Unknown fields are rejected.
        std::fs::write(
            &path,
            r#"{"format":1,"sources":[],"favourites":[],"recent":[],
            "library":{"unknown":true}}"#,
        )?;
        assert!(read_settings(&path).is_err());

        // default_local_library_dir resolves `<data_dir>/local-library`.
        let dirs = UserDirs {
            config: PathBuf::from(abs("/cfg/sparksmith")),
            cache: PathBuf::from(abs("/cache/sparksmith")),
        };
        let data = abs("/data/sparksmith");
        let resolved = dirs.default_local_library_dir_from_vars(|name| {
            (name == DATA_VAR).then(|| OsString::from(&data))
        });
        assert_eq!(
            resolved,
            PathBuf::from(&data).join(DEFAULT_LOCAL_LIBRARY_DIR)
        );
        // Falls back to `<config>/local-library` when no data dir can be resolved.
        let fallback = dirs.default_local_library_dir_from_vars(|_| None);
        assert_eq!(fallback, dirs.config.join(DEFAULT_LOCAL_LIBRARY_DIR));

        // Offline env parsing.
        assert!(is_offline_from_vars(|k| {
            (k == OFFLINE_ENV).then(|| OsString::from("1"))
        }));
        assert!(is_offline_from_vars(|k| {
            (k == OFFLINE_ENV).then(|| OsString::from("true"))
        }));
        assert!(!is_offline_from_vars(|k| {
            (k == OFFLINE_ENV).then(|| OsString::from("0"))
        }));
        assert!(!is_offline_from_vars(|_| None));

        // Effective registry setting defaults to Hub enabled, respects explicit opt-out.
        let default_reg = effective_registry_setting(&UserSettings::default());
        assert_eq!(default_reg.url, DEFAULT_REGISTRY_URL);
        assert!(default_reg.enabled);
        let opted_out = UserSettings {
            registries: vec![RegistrySetting {
                url: DEFAULT_REGISTRY_URL.into(),
                enabled: false,
            }],
            ..UserSettings::default()
        };
        assert!(!effective_registry_setting(&opted_out).enabled);
        Ok(())
    }
}
